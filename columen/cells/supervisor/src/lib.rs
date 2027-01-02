//! Columen's supervisor, the part that decides (design:
//! `docs/spec/columen-supervisor.md`).
//!
//! It starts what its [`plan`] names, hands each cell the endpoints
//! that its entry names and nothing else, hears when one stops, and
//! starts it again.
//!
//! **A number is given once.** Each start of an entry is an instance
//! with a number of its own, which is the badge of all it is handed.
//! What is heard or kept of an instance that is gone is so never taken
//! for the next one's.
//!
//! **An end goes in one order** (note §5): its device is taken from it, if
//! it has one; the loader ends the cell, so
//! that no thread of it is left; every way it was handed is taken back,
//! with the copies it handed on; then the scheduler ends its times,
//! which nobody can ask for anew by then. Only after all of it does the
//! next instance start: there is one receiver on an endpoint at most.
//!
//! **One step at a time.** What there is to do is in the rows, each with
//! the time it is due at. [`Supervisor::step`] does one bounded thing,
//! and between two of them the endpoint is looked at. The supervisor
//! waits for none of the cells it starts but whoever manages the
//! devices, which it asks two things ([`devices`]), each with a deadline:
//! without an answer that one is ended.
//!
//! A step whose outcome is not known, or that failed, ends the instance
//! it was for. An end is made again until it is done: it asks for what
//! is gone already without harm.
#![no_std]

pub mod calls;
pub mod client;
pub mod devices;
pub mod events;
pub mod fetch;
pub mod manage;
pub mod places;
pub mod plan;
#[cfg(test)]
mod plan_tests;
#[cfg(test)]
mod tests;
pub mod trial;

use calls::{DONE, HEARD, NEXT, READY, REFUSED};
use columen_abi::{Error as Status, Rights, SlotAddr, FOREVER, NO_WAIT};
use columen_loader::calls::MOST_PART;
use columen_loader::client::{Asker as Loader, New, No as NotStarted, PART};
use columen_rt::badge::{InstanceBadge, ENTRY_BITS};
use columen_rt::cap::{CNode, Cap, Endpoint, Kernel, Reply};
use columen_rt::ipc::{self, Heard, Message, Nobody};
use columen_rt::record::Given;
use columen_rt::secret::Secret;
use columen_rt::start::{service_number, shared_number, With};
use columen_rt::{again, Error, Gate};
use columen_scheduler::client::{No as NoTime, Way};
use columen_scheduler::{words as scheduler_words, Asker, Class, Manifest, LAST_NUMBER};
use devices::{Above, Description, Devices, Expected, HAD_IT, INTERRUPTS, REACHES, STOPS_IT};
use events::{Events, What, Wrong};
use fetch::{Fetch, NoFile, Waits};
use plan::{bit, Again, Entry, Plan, Region, BELL, MOST_ENTRIES, MOST_USES, TO_SCHEDULER};

/// How many failures there can be within a minute that the cell ran, of
/// which each is followed by another start.
const FREE: usize = 5;
/// How often a service can stop for one entry's calls within a minute
/// that the service ran before that is cut off from it.
const HARMS: usize = 3;
/// Through how many callers it can stop at work for another within that
/// time before that one is cut off as well.
const CALLERS: usize = 2;
/// Milliseconds: the time those are counted in.
const MINUTE: u64 = 60_000;
/// Before the second start that follows a failure within a minute. It
/// doubles for each after that; the first is at once.
const BACK_OFF: u64 = 100;
/// How long a cell has to say that it is ready.
const PATIENCE: u64 = 5_000;
/// When something is asked for again that there was no room for.
const NO_ROOM: u64 = 100;
/// When a step of an end that failed is made again.
const ONCE_MORE: u64 = 10;
/// How long a call to the loader or the scheduler can take: longer than
/// either takes on the slowest machine seen (4.6 s, two software machines
/// on one), since a start is lost when it is over. Without the two nothing
/// is started anyway.
const CALL: u64 = 10_000;
/// How long the one who manages the devices has for an answer. It is ended
/// when it gives none. Whoever started this has as long, and is asked again.
const ASK: u64 = 1_000;
/// How often a call to the kernel is made again within one step.
const TRIES: u32 = 4;
/// The bits of an instance's number that say its entry.
const _: () = assert!(MOST_ENTRIES == 1 << ENTRY_BITS);
/// The last start there can be.
const LAST_START: u64 = LAST_NUMBER >> ENTRY_BITS;
/// The least number an instance can have.
pub const FIRST_NUMBER: u64 = 1 << ENTRY_BITS;
/// How many starts one supervisor can make, as a power of two: the next
/// one counts on from the next multiple, since nobody knows how many
/// the last one made ([`Own::starts`]).
pub const STARTS_BITS: u32 = 24;
const _: () = assert!(1 << STARTS_BITS < LAST_START);

/// What an instance is handed, each under a copy of the supervisor's
/// with the owner's right, so that all that was made of it can be taken
/// back: where it receives, its way to the supervisor, its way to the
/// scheduler, and the names it uses.
const SERVES: u32 = 0;
const PARENT: u32 = 1;
const SCHEDULER: u32 = 2;
const USES: u32 = 3;
const WAYS: u32 = 11;
const _: () = assert!(MOST_USES == 8 && USES + 8 == WAYS);
/// Where its time is, behind the ways and what has the badge of each.
const TIME: u32 = 2 * WAYS;
/// Where that is which it has until it is ready, if the other is a
/// reserve.
const EARLY: u32 = TIME + 1;
/// The slice of that, in microseconds.
const EARLY_SLICE: u32 = 4_000;
/// How many milliseconds it keeps that once it is ready, for its way to
/// its first receive: if it is not there by then, it goes on by its
/// reserve.
const EARLY_LEFT: u64 = 100;
/// The number of the time that an instance asks for by its own badge:
/// what it runs on from the start.
const FIRST_TIME: u64 = 1;
/// How many slots there are for each entry.
pub const SLOTS_EACH: u32 = 24;
const _: () = assert!(EARLY < SLOTS_EACH);
/// How many there are for each piece of what cells share: the frame, and
/// for each of the two the copy that all it has is made from.
pub const SLOTS_EACH_REGION: u32 = 3;

/// What the supervisor works with.
#[derive(Clone, Copy)]
pub struct Own<'a> {
    /// Its root CNode, to be read and written.
    pub root: Cap<CNode>,
    /// Its way to the root task.
    pub above: Above,
    /// Its way to the loader.
    pub loader: Loader,
    /// The scheduler's endpoint, without a badge and with the owner's
    /// right.
    pub scheduler: Way,
    /// Its own endpoint, likewise.
    pub endpoint: Cap<Endpoint>,
    /// The first of as many slots as there are entries, each with the
    /// endpoint that the entry serves, likewise, or empty.
    pub names: u32,
    /// The first of two more Reply objects than there are entries: a cell
    /// that stopped is held until it is ended, and one that manages until
    /// it is its turn.
    pub replies: u32,
    /// Its way to whoever manages the devices, if the plan has one.
    pub devices: Option<Devices>,
    /// The first of [`SLOTS_EACH_REGION`] for each of [`Plan::regions`], of
    /// which the first has its frame or its notification, with the owner's
    /// right, and the others are empty. They were made before any cell and
    /// are never taken back while one runs.
    pub regions: u32,
    /// Where nobody is heard, to answer without a wait.
    pub nobody: &'a Nobody,
    /// The first of [`SLOTS_EACH`] empty slots for each entry.
    pub first: u32,
    /// How many starts there were before at most, those of a supervisor
    /// before this one included: a multiple of `2^`[`STARTS_BITS`].
    pub starts: u64,
    /// How many counts of the time counter a second has.
    pub hz: u64,
    /// What the entries' secrets are made of.
    pub secret: Secret,
    /// The time counter.
    pub now: &'a dyn Fn() -> u64,
}

/// What is next before a cell runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Part {
    /// The supervisor's copy of what this way is made from.
    Above(u32),
    /// The way itself, with the badge.
    Way(u32),
    /// Its time.
    Time,
    /// Whoever manages the devices is told which is its.
    Device,
    /// The loader is told of it.
    Begin,
    /// Its file, from here on: the plan's bytes, or what is fetched.
    File(usize),
    /// Memory of its own.
    Memory,
    /// Where it receives.
    Serves,
    /// Its way to the scheduler.
    Scheduler,
    /// The names it uses, from this one on.
    Uses(usize),
    /// What it shares with others, from this piece of the plan's on.
    Shares(usize),
    /// Its own address space, for whoever maps something itself.
    Space,
    /// The device box, likewise.
    Box,
    /// The first or the second half of its secret.
    Secret(bool),
    /// It is to be started.
    Start,
    /// It is being started.
    Step,
}

/// What is next of an end.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Left {
    /// Its device, or the device box: before its memory can be anybody
    /// else's (docs/spec/columen-devices.md §5).
    Device,
    /// The cell.
    Cell,
    /// What it was handed, from this way on.
    Way(u32),
    /// What it shares with others, this piece of the plan's: the memory
    /// stays, and nobody has it any more because this one had it.
    Shares(usize),
    /// Its times, which it asked for by its badge.
    Times,
    /// Its reserve, if it is not started again, and the slot of its
    /// time.
    Time,
}

/// Why nothing of an entry runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Why {
    /// It said that it had nothing more to do.
    Done,
    /// It stopped, and is not to be started again, or did too often.
    Failed,
    /// Whoever may manage said so.
    Stopped,
    /// The device it drives is not there, or can't be given to anybody.
    Absent,
}

/// What comes after an end.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Then {
    /// Another start, at that time.
    Again(u64),
    /// Nothing.
    Down(Why),
}

/// How far an entry is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    /// An instance is being started.
    Starting(Part),
    /// It runs, and is to say that it is ready by then.
    Waiting(u64),
    /// It said so.
    Ready,
    /// It is being ended.
    Ending(Left, Then),
    /// Nothing is there, and nothing is to be done.
    Down(Why),
}

/// Whether there is a reserve.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Reserve {
    No,
    /// It was asked for, and there was no answer that says.
    Unsure,
    Yes,
}

/// The last few times something happened, the newest first; nought is
/// none.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Times<const N: usize>([u64; N]);

impl<const N: usize> Times<N> {
    const NONE: Times<N> = Times([0; N]);

    /// How many of them were less than `within` ago.
    fn since(&self, now: u64, within: u64) -> usize {
        let recent = |at: &&u64| **at != 0 && now.saturating_sub(**at) < within;
        self.0.iter().filter(recent).count()
    }

    fn add(&mut self, now: u64) {
        self.0.rotate_right(1);
        if let Some(first) = self.0.first_mut() {
            *first = now.max(1);
        }
    }
}

/// How often something failed of late, and so how long to wait before it
/// is started again (note §5). The root task goes by it for the
/// supervisor, as that does for its cells.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Failures(Times<FREE>);

impl Failures {
    /// None yet.
    pub const NONE: Failures = Failures(Times::NONE);

    /// One more, after it `ran` so long since the first start ([`Ran`]):
    /// how long to wait, or nothing if it is to stay down. All in counts
    /// of the time counter, of which there are `hz` in a second.
    pub fn one_more(&mut self, ran: u64, hz: u64) -> Option<u64> {
        let millis = |n: u64| hz.checked_div(1000).unwrap_or(0).saturating_mul(n);
        let step = millis(BACK_OFF);
        let before = self.0.since(ran, millis(MINUTE));
        self.0.add(ran);
        let twice = |n: u32| step.saturating_mul(1u64.checked_shl(n).unwrap_or(u64::MAX));
        let wait = u32::try_from(before).ok()?.checked_sub(1).map_or(0, twice);
        (before < FREE).then_some(wait)
    }
}

/// How long something ran, all its instances together, each from where it
/// said that it is ready to its end, by the time counter: not what it had
/// of a core. Failures and harms are counted by that clock and not by
/// the time of day: what a start takes is the supervisor's and the
/// loader's, and where it takes ten seconds or more there are never six
/// failures within a minute, and one that fails each time would be
/// started for ever.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ran {
    before: u64,
    since: Option<u64>,
}

impl Ran {
    /// Not at all yet.
    pub const NEVER: Ran = Ran {
        before: 0,
        since: None,
    };

    /// It is ready now.
    pub fn starts(&mut self, now: u64) {
        self.ends(now);
        self.since = Some(now);
    }

    /// It is stopped now, if it ran.
    pub fn ends(&mut self, now: u64) {
        self.before = self.until(now);
        self.since = None;
    }

    /// How long until now.
    #[must_use]
    pub fn until(&self, now: u64) -> u64 {
        let this = self.since.map_or(0, |since| now.saturating_sub(since));
        self.before.saturating_add(this)
    }
}

/// Through whom a service stopped at work for one: the last callers,
/// each once, with when that was last.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Through([(u64, usize); CALLERS]);

impl Through {
    const NONE: Through = Through([(0, 0); CALLERS]);

    /// How many of them it was within that time.
    fn since(&self, now: u64, within: u64) -> usize {
        let recent = |(at, _): &&(u64, usize)| *at != 0 && now.saturating_sub(*at) < within;
        self.0.iter().filter(recent).count()
    }

    fn add(&mut self, caller: usize, now: u64) {
        let known = self.0.iter_mut().find(|(at, of)| *at != 0 && *of == caller);
        let oldest = match known {
            Some(place) => Some(place),
            None => self.0.iter_mut().min_by_key(|(at, _)| *at),
        };
        if let Some(place) = oldest {
            *place = (now.max(1), caller);
        }
    }
}

/// An entry's row.
#[derive(Clone, Copy, Debug)]
pub struct Row {
    stage: Stage,
    /// When its next step is due.
    due: u64,
    /// The instance's number, or nought before the first.
    number: u64,
    /// How manieth it is.
    epoch: u64,
    /// The number of its account, as the loader told it.
    account: u64,
    /// Which device it had, if it had one: it gets no other, and nobody
    /// else gets that.
    had: Option<u64>,
    /// Whether it was ever told which device that is, or that there is none.
    told: bool,
    reserve: Reserve,
    /// The Reply object that holds its thread.
    held: Option<u32>,
    /// The names it uses that are to be taken from it: a bit for each.
    cut: u32,
    /// Those that were taken from the instance that runs, or are to be.
    lost: u32,
    /// The time it had until it was ready is to be ended.
    early: bool,
    /// How it waits for its file.
    waits: Waits,
    ran: Ran,
    /// By how long it ran.
    failures: Failures,
    /// When one stopped at a call of this one's, by how long that ran.
    harms: [Times<HARMS>; MOST_ENTRIES],
    /// Through whom one stopped at work that was for this one, the same.
    through: [Through; MOST_ENTRIES],
}

impl Row {
    /// Of an entry that was not started. What a supervisor before this
    /// one had of it is ended first.
    pub const NEW: Row = Row {
        stage: Stage::Ending(Left::Cell, Then::Again(0)),
        due: 0,
        number: 0,
        epoch: 0,
        account: 0,
        had: None,
        told: false,
        reserve: Reserve::Unsure,
        held: None,
        cut: 0,
        lost: 0,
        early: false,
        waits: Waits::NOT,
        ran: Ran::NEVER,
        failures: Failures::NONE,
        harms: [Times::NONE; MOST_ENTRIES],
        through: [Through::NONE; MOST_ENTRIES],
    };

    /// When it is next to be looked at, or never.
    fn due(&self) -> u64 {
        match self.stage {
            Stage::Down(_) => FOREVER,
            Stage::Waiting(_) | Stage::Ready if self.cut != 0 || self.early => self.due,
            Stage::Waiting(until) => until,
            Stage::Ready => FOREVER,
            Stage::Starting(_) | Stage::Ending(..) => self.due,
        }
    }
}

/// A client that was cut off from a service (note §5a).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CutOff {
    /// When.
    pub at: u64,
    /// The instance that lost its ways there.
    pub client: u64,
    /// The instance that stopped.
    pub server: u64,
    /// Which of the names that the client uses lead there: a bit for
    /// each.
    pub ways: u32,
    /// How the server stopped the last time.
    pub fault: Fault,
}

/// What is known of a fault.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Fault {
    /// Where it was.
    pub instruction: u64,
    /// The instance whose call the thread was at work for in the first
    /// place, or nought: if A calls X, and X calls Y, and Y stops, A.
    pub whom: u64,
    /// The instance that made the last call it took, or nought: X.
    pub caller: u64,
}

/// How many of those are kept.
pub const KEPT: usize = 16;

/// What was heard from a cell.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Said<'w> {
    /// A call, with its label and how many words and capabilities it
    /// has.
    Call(u16, u8, u8),
    /// [`calls::PART`], with its words.
    Part(&'w [u64]),
    /// [`calls::NONE`].
    NoFile(NoFile),
    /// Its fault.
    Fault(u64),
}

impl Said<'_> {
    /// The label it came with, or nought for a fault.
    fn label(&self) -> u16 {
        match self {
            Said::Call(label, ..) => *label,
            Said::Part(_) => calls::PART,
            Said::NoFile(_) => calls::NONE,
            Said::Fault(_) => 0,
        }
    }
}

/// What is done with whoever was heard.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Do {
    /// Answer with this label and word. (A thread that faulted runs
    /// its instruction again by it.)
    Answer(u16, u64),
    /// Answer whoever manages.
    Tell(manage::Told),
    /// Nothing: it is held until it is gone.
    Hold,
}

/// Why a step did not come to its end.
enum No {
    /// There is no room now. It is no failure of anybody's.
    Room,
    /// The kernel was not ready. The step can be made again as it was.
    Again,
    /// The loader or the scheduler gave no answer in time. Whether it did
    /// what it was asked is not known.
    Unanswered,
    /// The scheduler gives no such time.
    Refused,
    /// All else.
    Failed,
}

impl From<Error> for No {
    fn from(e: Error) -> No {
        match e {
            Error::Spent(_) | Error::Kernel(Status::RevokeInProgress) => No::Again,
            _ => No::Failed,
        }
    }
}

impl From<NotStarted> for No {
    fn from(e: NotStarted) -> No {
        match e {
            NotStarted::Call(Error::Kernel(Status::TimedOut)) => No::Unanswered,
            _ => No::Failed,
        }
    }
}

/// The supervisor.
pub struct Supervisor<'a, G: Gate> {
    k: Kernel<'a, G>,
    own: Own<'a>,
    plan: &'a Plan,
    rows: &'a mut [Row],
    starts: u64,
    /// Which Reply object holds nobody, and is received with.
    reply: u32,
    cut_off: [Option<CutOff>; KEPT],
    events: Events<'a>,
    /// When the last requests to manage were done, and one that waits.
    managed: Times<{ manage::RATE }>,
    /// The longest one step took, with what it called and waited for.
    longest: u64,
    waits: Option<manage::Waits>,
    fetch: Fetch,
}

impl<'a, G: Gate> Supervisor<'a, G> {
    /// One that starts everything. `rows` has a row for each entry of
    /// the plan, and `events` a ring, or there is none.
    pub fn over(
        k: Kernel<'a, G>,
        own: Own<'a>,
        plan: &'a Plan,
        rows: &'a mut [Row],
        events: &'a mut [events::Ring],
    ) -> Option<Self> {
        let entries = plan.entries().len();
        ((rows.len(), events.len()) == (entries, entries)).then_some(Supervisor {
            k,
            own,
            plan,
            rows,
            starts: own.starts,
            reply: 0,
            cut_off: [None; KEPT],
            events: Events::after(own.starts, events),
            managed: Times::NONE,
            longest: 0,
            waits: None,
            fetch: Fetch::NEW,
        })
    }

    /// Whom it cut off, the latest first.
    pub fn cut_off(&self) -> impl Iterator<Item = &CutOff> {
        self.cut_off.iter().flatten()
    }

    /// This happened now to the last instance of entry `n`.
    fn note(&mut self, n: usize, what: What) {
        let entry = u64::try_from(n).unwrap_or(u64::MAX);
        let number = self.rows.get(n).map_or(0, |row| row.number.max(entry));
        self.events.add(n, (self.own.now)(), number, what);
    }

    fn millis(&self, n: u64) -> u64 {
        self.own.hz.checked_div(1000).unwrap_or(0).saturating_mul(n)
    }

    /// The deadline of a call to the loader or the scheduler that is made
    /// now.
    fn soon(&self) -> u64 {
        (self.own.now)().saturating_add(self.millis(CALL))
    }

    /// The same of one to whoever manages the devices, or to whoever
    /// started this.
    fn sooner(&self) -> u64 {
        (self.own.now)().saturating_add(self.millis(ASK))
    }

    /// It was at one thing since `from`. Whoever said meanwhile that it is
    /// ready, or what it fetched, was not heard: what that took longer than
    /// a second is not on them.
    ///
    /// They are ended in the end all the same: time went on by all it took,
    /// and their deadlines by a second less, so each is nearer by a second
    /// for each long thing, and by all it took for a short one. One who
    /// keeps this busy only slows that down, by its own requests.
    ///
    /// One message is heard after each step, so one that was sent in the
    /// meantime is heard before its sender is late, unless that had less
    /// than a second left for each message before its own.
    ///
    /// No other deadline here ends a cell. `due` says when this looks at an
    /// entry next, and what a cell starts on is taken back late rather than
    /// early.
    fn was_held_up(&mut self, from: u64) {
        let took = (self.own.now)().saturating_sub(from);
        self.longest = self.longest.max(took);
        let more = took.saturating_sub(self.millis(ASK));
        for row in &mut *self.rows {
            if let Stage::Waiting(until) = &mut row.stage {
                *until = until.saturating_add(more);
            }
        }
        self.fetch.more_time(more);
    }

    /// Do the one thing that is due first, if it is due. When the next
    /// is: the deadline of the receive before it.
    pub fn step(&mut self) -> u64 {
        let first = |rows: &[Row]| {
            let rows = rows.iter().enumerate();
            rows.map(|(n, row)| (row.due(), n)).min()
        };
        let now = (self.own.now)();
        self.wake(now);
        self.is_silent(now);
        let is_due = |(due, _): &(u64, usize)| *due <= now && *due != FOREVER;
        if let Some((_, n)) = first(self.rows).filter(is_due) {
            self.work(n, now);
            self.was_held_up(now);
        }
        let due = first(self.rows).map_or(FOREVER, |(due, _)| due);
        let due = due.min(self.waits.map_or(FOREVER, |waits| waits.until));
        let due = due.min(self.fetch.until());
        if due <= (self.own.now)() {
            NO_WAIT
        } else {
            due
        }
    }

    fn work(&mut self, n: usize, now: u64) {
        let Some(row) = self.rows.get(n).copied() else {
            return;
        };
        let was = row.stage;
        let (next, wait) = match was {
            Stage::Starting(part) => match self.start(n, &row, part) {
                Ok(next) => (next, 0),
                Err(No::Room) => (row.stage, NO_ROOM),
                Err(No::Again) => (row.stage, 0),
                Err(No::Unanswered) => return self.wrong(n, Wrong::Unanswered, now),
                Err(No::Refused) => return self.wrong(n, Wrong::Time, now),
                Err(No::Failed) => return self.wrong(n, Wrong::Start, now),
            },
            Stage::Ending(left, then) => match self.end(n, &row, left, then) {
                Ok(next) => (next, 0),
                Err(No::Again) => (row.stage, 0),
                Err(_) => (row.stage, ONCE_MORE),
            },
            Stage::Waiting(_) | Stage::Ready if row.cut != 0 => {
                let way = row.cut.trailing_zeros();
                let done = self.take_back(n, USES.saturating_add(way));
                if let (Ok(()), Some(row)) = (&done, self.rows.get_mut(n)) {
                    row.cut &= !bit(usize::try_from(way).unwrap_or(MOST_USES));
                }
                let wait = match done {
                    Err(No::Unanswered | No::Refused | No::Failed | No::Room) => ONCE_MORE,
                    _ => 0,
                };
                (row.stage, wait)
            }
            Stage::Ready if row.early => {
                let way = Way(Cap::at(self.way(n, SCHEDULER)));
                let done = match way.end_step(&self.k, FIRST_TIME, self.soon()) {
                    // There is none: it ended it itself.
                    Err(NoTime::Refused) => Ok(0),
                    done => done,
                };
                if let (Ok(0), Some(row)) = (&done, self.rows.get_mut(n)) {
                    row.early = false;
                }
                (row.stage, if done.is_ok() { 0 } else { ONCE_MORE })
            }
            Stage::Waiting(_) => return self.wrong(n, Wrong::Late, now),
            Stage::Ready | Stage::Down(_) => return,
        };
        let wait = self.millis(wait);
        let fetched = |e: &Entry| e.file.bytes.is_none();
        let wants = match next {
            Stage::Starting(Part::File(_)) if self.plan.entries().get(n).is_some_and(fetched) => {
                // It was just told of, or whoever fetches comes for it.
                (next == was).then(|| self.wants_until(n, now))
            }
            _ => None,
        };
        let Some(row) = self.rows.get_mut(n) else {
            return;
        };
        row.stage = next;
        // Behind all that is due by now, so that everybody's turn comes.
        row.due = match next {
            Stage::Starting(Part::Above(0)) => row.due.max(now),
            _ if wants.is_some() => wants.unwrap_or(FOREVER),
            _ => now.saturating_add(wait).max(1),
        };
        match next {
            // It goes on as it was.
            _ if core::mem::discriminant(&next) == core::mem::discriminant(&was) => {}
            Stage::Waiting(_) => self.cut_from_down(n),
            Stage::Down(why) => {
                self.note(n, What::Down(why));
                self.cut_all_from(n);
                if self.plan.fetcher() == Some(n) {
                    self.look_again(now);
                }
            }
            _ => {}
        }
    }

    /// The slot `at` of entry `n`'s.
    fn slot(&self, n: usize, at: u32) -> u32 {
        let n = u32::try_from(n).unwrap_or(u32::MAX);
        n.saturating_mul(SLOTS_EACH)
            .saturating_add(self.own.first)
            .saturating_add(at)
    }

    /// The slot of the way itself, with the badge.
    fn way(&self, n: usize, way: u32) -> SlotAddr {
        SlotAddr::root(self.slot(n, WAYS.saturating_add(way)))
    }

    /// The number of an entry with the loader, and of its reserve with
    /// the scheduler. The next supervisor finds them by it.
    fn name(n: usize) -> u64 {
        u64::try_from(n).unwrap_or(u64::MAX).saturating_add(1)
    }

    /// A call of the kernel's that is over at once or to be made again.
    fn at_once(&self, call: impl FnMut() -> Result<(), Error>) -> Result<(), No> {
        Ok(again(TRIES, call, || ipc::yield_now(&self.k))?)
    }

    /// The frame of this piece of what the plan's cells share.
    fn region(&self, at: usize) -> u32 {
        let at = u32::try_from(at).unwrap_or(u32::MAX);
        let each = at.saturating_mul(SLOTS_EACH_REGION);
        self.own.regions.saturating_add(each)
    }

    /// The copy of it that entry `n`'s is made from, which is one of the
    /// two that share it.
    fn share(&self, n: usize, at: usize) -> Option<u32> {
        let region = self.plan.regions().nth(at)?;
        let side = if region.client == n { 1 } else { 2 };
        Some(self.region(at).saturating_add(side))
    }

    /// The first piece from this one on that entry `n` shares.
    fn region_from(&self, n: usize, from: usize) -> Option<(usize, &'a Region)> {
        let mut regions = self.plan.regions().enumerate().skip(from);
        regions.find(|(_, r)| r.client == n || r.server == n)
    }

    /// What of an end comes from there on.
    fn shares_from(&self, n: usize, from: usize) -> Left {
        let next = self.region_from(n, from);
        next.map_or(Left::Times, |(at, _)| Left::Shares(at))
    }

    /// With whom entry `n` shares that, which is one of the two.
    fn shared_with(&self, n: usize, region: &Region) -> Option<With> {
        if region.client == n {
            let uses = self.plan.entries().get(n)?.uses.get(region.uses)?;
            return Some(With::Service(uses.number));
        }
        u32::try_from(region.client).ok().map(With::Client)
    }

    /// Take back all that was made of this way.
    fn take_back(&self, n: usize, way: u32) -> Result<(), No> {
        self.take_all_of(self.slot(n, way))
    }

    /// Take back all that was made of what is in this slot.
    fn take_all_of(&self, above: u32) -> Result<(), No> {
        match again(
            TRIES,
            || self.own.root.revoke(&self.k, above),
            || ipc::yield_now(&self.k),
        ) {
            // It has none, or the start did not come so far.
            Err(Error::Kernel(Status::EmptySlot)) => Ok(()),
            other => Ok(other?),
        }
    }

    /// What a way of entry `n` is made from, if it has it.
    fn source(&self, n: usize, entry: &Entry, way: u32) -> Option<SlotAddr> {
        let name = |n: usize| {
            let n = u32::try_from(n).ok()?;
            Some(SlotAddr::root(self.own.names.checked_add(n)?))
        };
        match way {
            SERVES => entry.serves.and_then(|_| name(n)),
            PARENT => Some(self.own.endpoint.slot()),
            // With a reserve and no more it never asks for a time.
            SCHEDULER => Some(self.own.scheduler.0.slot()),
            way => {
                let i = usize::try_from(way.checked_sub(USES)?).ok()?;
                name(self.plan.server(n, i)?)
            }
        }
    }

    /// The next way after this one that entry `n` has: a step is not
    /// spent on what is not there.
    fn way_after(&self, n: usize, entry: &Entry, way: u32) -> Option<u32> {
        let mut ways = way.saturating_add(1)..WAYS;
        ways.find(|way| self.source(n, entry, *way).is_some())
    }

    /// The badge that the instance has at the scheduler.
    fn asker(entry: &Entry, number: u64) -> u64 {
        // One that has a reserve has another time by it at its start,
        // also if it gets no way there itself.
        let most = entry.asks.most.max(1);
        let asks = Manifest { most, ..entry.asks };
        Asker::of_cell(number, asks).badge()
    }

    /// What the entry may do at the service that this way leads to.
    fn rights(entry: &Entry, way: u32) -> u32 {
        let i = way.checked_sub(USES).and_then(|i| usize::try_from(i).ok());
        let uses = i.and_then(|i| entry.uses.get(i));
        uses.map_or(0, |uses| uses.rights)
    }

    /// One step of a start: what comes after it.
    fn start(&mut self, n: usize, row: &Row, part: Part) -> Result<Stage, No> {
        let k = self.k;
        let root = self.own.root;
        let entry = self.plan.entries().get(n).ok_or(No::Failed)?;
        let (loader, name) = (self.own.loader, Self::name(n));
        let next = match part {
            Part::Above(way) => {
                if way == 0 {
                    self.begin(n)?;
                }
                if let Some(from) = self.source(n, entry, way) {
                    let to = self.slot(n, way);
                    let copy = || root.copy_owner(&k, from, to, Rights::ALL);
                    match again(TRIES, copy, || ipc::yield_now(&k)) {
                        // From an instance before: nothing else is ever
                        // put there.
                        Err(Error::Kernel(Status::OccupiedSlot)) => {}
                        other => other?,
                    }
                }
                let next = self.way_after(n, entry, way);
                next.map_or(Part::Way(PARENT), Part::Above)
            }
            Part::Way(way) => {
                if self.source(n, entry, way).is_some() {
                    // To send a capability along needs the right to.
                    let (rights, badge) = match way {
                        PARENT => (Rights::WRITE, row.number),
                        SCHEDULER => (
                            Rights::WRITE.union(Rights::GRANT),
                            Self::asker(entry, row.number),
                        ),
                        way => {
                            let rights = Self::rights(entry, way);
                            let badge = InstanceBadge::new(row.number, rights);
                            let badge = badge.ok_or(No::Failed)?.raw();
                            (Rights::WRITE.union(Rights::GRANT), badge)
                        }
                    };
                    let from = SlotAddr::root(self.slot(n, way));
                    let to = self.way(n, way).index();
                    self.at_once(|| root.mint(&k, from, to, rights, badge))?;
                }
                let next = self.way_after(n, entry, way);
                next.map_or(Part::Time, Part::Way)
            }
            Part::Time => {
                self.time(n, row, entry)?;
                Part::Device
            }
            Part::Device => {
                if let plan::Devices::Drives(device) = entry.devices {
                    if let Some(end) = self.expect(n, *row, (device, entry))? {
                        return Ok(end);
                    }
                }
                Part::Begin
            }
            Part::Begin => {
                if entry.file.bytes.is_none() {
                    if let Some(end) = self.can_fetch(n)? {
                        return Ok(end);
                    }
                }
                let new = New {
                    limit: u64::from(entry.limit),
                    slot_bits: entry.slot_bits,
                    stack_bits: entry.stack_bits,
                    account: entry.account,
                };
                let (account, _) = loader.begin(&k, name, &entry.file.named, &new, self.soon())?;
                if let Some(row) = self.rows.get_mut(n) {
                    row.account = account;
                }
                Part::File(0)
            }
            Part::File(from) => {
                let Some(bytes) = entry.file.bytes else {
                    return self.wants(n, Stage::Starting(part));
                };
                let rest = bytes.get(from..).unwrap_or(&[]);
                let piece = rest.get(..PART).unwrap_or(rest);
                let before = u64::try_from(from).map_err(|_| No::Failed)?;
                match loader.part(&k, name, before, piece, self.soon())? {
                    0 => Part::Memory,
                    _ => Part::File(from.saturating_add(piece.len())),
                }
            }
            Part::Memory => {
                if entry.memory {
                    loader.memory(&k, name, self.soon())?;
                }
                Part::Serves
            }
            Part::Serves => {
                if let Some(serves) = entry.serves {
                    let from = SlotAddr::root(self.slot(n, SERVES));
                    let what = (Given::Serves, serves.takes.raw());
                    // To hear, and no way to call there: a server is no
                    // client of its own.
                    let give = (from, Rights::READ);
                    loader.give(&k, name, what, give, self.soon())?;
                }
                Part::Scheduler
            }
            Part::Scheduler => {
                if entry.has_scheduler() {
                    let what = (Given::Service, u64::from(TO_SCHEDULER));
                    let give = (self.way(n, SCHEDULER), Rights::WRITE.union(Rights::GRANT));
                    loader.give(&k, name, what, give, self.soon())?;
                }
                Part::Uses(0)
            }
            Part::Uses(i) => match (entry.uses.get(i), u32::try_from(i)) {
                (Some(uses), Ok(way)) => {
                    let server = self.plan.server(n, i).ok_or(No::Failed)?;
                    let server = self.plan.entries().get(server);
                    let patience = server.and_then(|e| e.serves).ok_or(No::Failed)?.patience;
                    let patience = self.millis(u64::from(patience));
                    let number = service_number(uses.number, patience);
                    let from = self.way(n, USES.saturating_add(way));
                    let give = (from, Rights::WRITE.union(Rights::GRANT));
                    loader.give(&k, name, (Given::Service, number), give, self.soon())?;
                    Part::Uses(i.saturating_add(1))
                }
                _ => Part::Shares(0),
            },
            Part::Shares(from) => {
                match self.region_from(n, from) {
                    Some((at, region)) => {
                        let whole = SlotAddr::root(self.region(at));
                        let own = self.share(n, at).ok_or(No::Failed)?;
                        let copy = || root.copy_owner(&k, whole, own, Rights::ALL);
                        match again(TRIES, copy, || ipc::yield_now(&k)) {
                            // From an instance before, as above.
                            Err(Error::Kernel(Status::OccupiedSlot)) => {}
                            other => other?,
                        }
                        let with = self.shared_with(n, region).ok_or(No::Failed)?;
                        let both = Rights::READ.union(Rights::WRITE);
                        let (what, number, rights) = match (region.bits, with) {
                            (BELL, With::Service(n)) => (Given::Listens, n.into(), Rights::READ),
                            (BELL, With::Client(n)) => (Given::Rings, n.into(), both),
                            (bits, _) => (Given::Shared, shared_number(with, bits), both),
                        };
                        // As a copy, without the owner's right: whoever has
                        // it can neither take it back nor seal it.
                        let give = (SlotAddr::root(own), rights);
                        loader.give(&k, name, (what, number), give, self.soon())?;
                        Part::Shares(at.saturating_add(1))
                    }
                    None if self.plan.has_space(n) => Part::Space,
                    None => Part::Secret(false),
                }
            }
            Part::Space => {
                loader.space(&k, name, self.soon())?;
                match entry.devices {
                    plan::Devices::Manages => Part::Box,
                    _ => Part::Secret(false),
                }
            }
            Part::Box => {
                let what = (name, row.account);
                match self.own.above.give_box(&k, what, self.sooner()) {
                    // It is at something else. Asked again it gives the
                    // same.
                    Err(Error::Kernel(Status::TimedOut)) => return Err(No::Room),
                    given => given?,
                }
                Part::Secret(false)
            }
            Part::Secret(second) => {
                if entry.secret {
                    let Secret([first, last]) = self.own.secret.for_one(name);
                    let half = if second { last } else { first };
                    loader.secret(&k, (name, half), self.soon())?;
                }
                if second || !entry.secret {
                    Part::Start
                } else {
                    Part::Secret(true)
                }
            }
            Part::Start => {
                let slot = match entry.time.class {
                    Class::Reserve => EARLY,
                    _ => TIME,
                };
                // It is no reserve: that comes when it is ready.
                let time = (Cap::at(SlotAddr::root(self.slot(n, slot))), false);
                let parent = Cap::at(self.way(n, PARENT));
                match loader.first(&k, name, time, parent, self.soon())? {
                    0 => return Ok(self.runs()),
                    _ => Part::Step,
                }
            }
            Part::Step => match loader.step(&k, name, self.soon())? {
                0 => return Ok(self.runs()),
                _ => Part::Step,
            },
        };
        Ok(Stage::Starting(next))
    }

    /// Say which device is the instance `number`'s. If there is none, how
    /// that ends; nothing if it is said.
    fn expect(
        &mut self,
        n: usize,
        row: Row,
        (device, entry): (Description, &plan::Entry),
    ) -> Result<Option<Stage>, No> {
        let down = |why| Ok(Some(Stage::Ending(Left::Device, Then::Down(why))));
        let (Some(m), Some(devices)) = (self.plan.manager(), self.own.devices) else {
            return Err(No::Failed);
        };
        match self.rows.get(m).map(|row| row.stage) {
            Some(Stage::Ready) => {}
            // It is given up, and so is whoever can't do without it.
            Some(Stage::Down(Why::Done | Why::Failed | Why::Absent)) | None => {
                return down(Why::Failed);
            }
            // It will be there, or whoever stopped it will start it.
            Some(_) => return Err(No::Room),
        }
        // One before it in the plan may lead to the same device, and then
        // it is that one's, whichever is quicker.
        let before = self.plan.entries().iter().zip(self.rows.iter()).take(n);
        let mut before =
            before.filter(|(_, row)| !row.told && !matches!(row.stage, Stage::Down(_)));
        if before.any(|(other, _)| other.devices.may_be(device)) {
            return Err(No::Room);
        }
        let stops = if entry.stops { STOPS_IT } else { 0 };
        let transfers = if entry.transfers { REACHES } else { 0 };
        let most = u64::from(entry.interrupts) << INTERRUPTS | transfers;
        let had = |place: &u64| Some(*place) == row.had;
        // Which it is this can't know before it is told, but it had one.
        let before = if row.had.is_some() { HAD_IT } else { 0 };
        let answer = devices.expect(
            &self.k,
            row.number,
            (device, before | stops | most),
            self.sooner(),
        );
        if let (Ok(Expected::Done(_) | Expected::Absent), Some(row)) =
            (&answer, self.rows.get_mut(n))
        {
            row.told = true;
        }
        match answer {
            Ok(Expected::Done(place)) if had(&place) => Ok(None),
            Ok(Expected::Done(place)) => {
                // It is only for whoever had it first: a reset does not
                // take everything from a device that was left there.
                let theirs = self.rows.iter().any(|row| row.had == Some(place));
                if theirs || row.had.is_some() {
                    return down(Why::Absent);
                }
                if let Some(row) = self.rows.get_mut(n) {
                    row.had = Some(place);
                }
                Ok(None)
            }
            Ok(Expected::Later) => Err(No::Room),
            Ok(Expected::Absent) => down(Why::Absent),
            Err(_) => {
                self.silent(m);
                Err(No::Room)
            }
        }
    }

    /// Whoever manages the devices gave no answer, or one that it had not
    /// to give: it is ended, which takes all devices back.
    fn silent(&mut self, m: usize) {
        let now = (self.own.now)();
        self.wrong(m, Wrong::Silent, now);
    }

    /// The first step of an end: whether nothing is left to the instance
    /// `number` of what the box is for.
    fn leaves(&mut self, entry: &Entry, number: u64) -> bool {
        let (k, soon) = (self.k, self.sooner());
        match entry.devices {
            plan::Devices::None => true,
            plan::Devices::Manages => self.own.above.take_box(&k, soon).is_ok(),
            plan::Devices::Drives(_) => {
                let (Some(m), Some(devices)) = (self.plan.manager(), self.own.devices) else {
                    return true;
                };
                match self.rows.get(m).map(|row| row.stage) {
                    Some(Stage::Ready) => {
                        let left = devices.leave(&k, number, soon);
                        match left {
                            Ok([0, _]) => {}
                            Ok([count, address]) => {
                                let n = InstanceBadge::from_raw(number).entry();
                                self.note(n, What::Strayed(count, address));
                            }
                            Err(_) => self.silent(m),
                        }
                        left.is_ok()
                    }
                    // The box is not back yet.
                    Some(Stage::Ending(Left::Device, _)) => false,
                    // It is, and whoever comes next knows of nobody.
                    _ => true,
                }
            }
        }
    }

    /// It runs from now on.
    fn runs(&self) -> Stage {
        let now = (self.own.now)();
        Stage::Waiting(now.saturating_add(self.millis(PATIENCE)))
    }

    /// A new instance: its number.
    fn begin(&mut self, n: usize) -> Result<(), No> {
        let last = self.own.starts | ((1 << STARTS_BITS) - 1);
        let start = self.starts.checked_add(1);
        let start = start.filter(|s| *s <= last.min(LAST_START));
        let start = start.ok_or(No::Failed)?;
        let entry = u64::try_from(n).map_err(|_| No::Failed)?;
        let row = self.rows.get_mut(n).ok_or(No::Failed)?;
        self.starts = start;
        row.number = start << ENTRY_BITS | entry;
        row.epoch = row.epoch.saturating_add(1);
        Ok(())
    }

    /// The time it starts on. A reserve is asked for once and stays
    /// with its entry, so that there is room for it at every start; any
    /// other is asked for by the instance's own badge, and goes with it.
    fn time(&mut self, n: usize, row: &Row, entry: &Entry) -> Result<(), No> {
        let k = self.k;
        let hz = self.own.hz;
        let of = |budget: u32, period: u32| scheduler_words(hz, (budget.into(), period.into()));
        let words = of(entry.time.budget, entry.time.period);
        let into = [TIME, EARLY].map(|slot| SlotAddr::root(self.slot(n, slot)));
        let [into, early] = into;
        let own = Way(Cap::at(self.way(n, SCHEDULER)));
        let no = |answer| match answer {
            NoTime::Limit => No::Room,
            NoTime::Refused => No::Refused,
            NoTime::Call(Error::Kernel(Status::TimedOut)) => No::Unanswered,
            _ => No::Failed,
        };
        if entry.time.class != Class::Reserve {
            let what = (FIRST_TIME, entry.time.class);
            let answer = own.time(&k, what, words, None, into, self.soon());
            return answer.map(|_| ()).map_err(no);
        }
        match row.reserve {
            Reserve::Yes => {}
            Reserve::No => {
                self.set_reserve(n, Reserve::Unsure);
                let (way, what) = (self.own.scheduler, (Self::name(n), Class::Reserve));
                let answer = way.time(&k, what, words, None, into, self.soon());
                match answer {
                    Ok(_) => self.set_reserve(n, Reserve::Yes),
                    Err(NoTime::Limit | NoTime::Refused) => self.set_reserve(n, Reserve::No),
                    Err(_) => {}
                }
                answer.map_err(no)?;
            }
            // An end makes it sure.
            Reserve::Unsure => return Err(No::Failed),
        }
        let (what, words) = ((FIRST_TIME, Class::Shared), of(EARLY_SLICE, EARLY_SLICE));
        let answer = own.time(&k, what, words, None, early, self.soon());
        answer.map(|_| ()).map_err(no)
    }

    /// The Reply object of an instance whose thread and ways are gone
    /// holds nobody. But if the instance had handed its way to the
    /// supervisor on, it was another's thread that spoke in its name:
    /// that is let go, or nothing could be received with it again.
    fn let_go(&mut self, n: usize, row: &Row) {
        let Some(reply) = row.held else {
            return;
        };
        let reply = Cap::at(SlotAddr::root(self.own.replies.saturating_add(reply)));
        // An error says that it holds nobody, as it is to be.
        let _ = ipc::hand_over(
            &self.k,
            reply,
            self.own.nobody,
            &Message::empty(REFUSED),
            &mut 0,
        );
        if let Some(row) = self.rows.get_mut(n) {
            row.held = None;
        }
    }

    fn set_reserve(&mut self, n: usize, reserve: Reserve) {
        if let Some(row) = self.rows.get_mut(n) {
            row.reserve = reserve;
        }
    }

    /// One step of an end: what comes after it.
    fn end(&mut self, n: usize, row: &Row, left: Left, then: Then) -> Result<Stage, No> {
        let k = self.k;
        let entry = self.plan.entries().get(n).ok_or(No::Failed)?;
        let next = match left {
            Left::Device => {
                if !self.leaves(entry, row.number) {
                    return Err(No::Failed);
                }
                // Most have none, and a step is not spent on that.
                return self.end(n, row, Left::Cell, then);
            }
            Left::Cell => {
                let loader = self.own.loader;
                if loader.end_step(&k, Self::name(n), self.soon())? != 0 {
                    return Ok(row.stage);
                }
                Left::Way(0)
            }
            Left::Way(way) => {
                self.take_back(n, way)?;
                let next = self.way_after(n, entry, way);
                next.map_or_else(|| self.shares_from(n, 0), Left::Way)
            }
            Left::Shares(at) => {
                self.take_all_of(self.share(n, at).ok_or(No::Failed)?)?;
                self.shares_from(n, at.saturating_add(1))
            }
            Left::Times => {
                self.let_go(n, row);
                let (scheduler, soon) = (self.own.scheduler, self.soon());
                let before = self.own.starts;
                let left = if row.number != 0 {
                    let badge = Self::asker(entry, row.number);
                    Some(scheduler.leave_step(&k, badge, soon))
                } else if before != 0 {
                    // Of a supervisor before this one: which it started
                    // last is not known, so of all of them.
                    let last = (before << ENTRY_BITS).saturating_add(bit_mask(ENTRY_BITS));
                    Some(scheduler.leave_all_step(&k, (FIRST_NUMBER, last), soon))
                } else {
                    None
                };
                if let Some(left) = left {
                    if left.map_err(|_| No::Failed)? != 0 {
                        return Ok(row.stage);
                    }
                }
                Left::Time
            }
            Left::Time => {
                let keeps = row.reserve == Reserve::Yes && matches!(then, Then::Again(_));
                if !keeps {
                    if entry.time.class == Class::Reserve {
                        // Whatever is asked for meanwhile: from the first
                        // call on it is none to start another with.
                        self.set_reserve(n, Reserve::Unsure);
                        let way = self.own.scheduler;
                        match way.end_step(&k, Self::name(n), self.soon()) {
                            // There is none.
                            Ok(0) | Err(NoTime::Refused) => {}
                            Ok(_) => return Ok(row.stage),
                            Err(_) => return Err(No::Failed),
                        }
                    }
                    let slot = self.slot(n, TIME);
                    self.at_once(|| self.own.root.delete(&k, slot))?;
                    self.set_reserve(n, Reserve::No);
                }
                return Ok(match then {
                    Then::Again(at) => {
                        if let Some(row) = self.rows.get_mut(n) {
                            row.due = at;
                        }
                        Stage::Starting(Part::Above(0))
                    }
                    Then::Down(why) => Stage::Down(why),
                });
            }
        };
        Ok(Stage::Ending(next, then))
    }

    /// End the instance of entry `n`, and then that.
    fn stop(&mut self, n: usize, then: Then, now: u64) {
        if self.plan.manager() == Some(n) {
            self.stop_drivers(now);
        }
        if self.plan.fetcher() == Some(n) {
            self.fetch = Fetch::NEW;
        }
        if let Some(row) = self.rows.get_mut(n) {
            row.waits = Waits::NOT;
            row.ran.ends(now);
            row.stage = Stage::Ending(Left::Device, then);
            row.due = now;
            row.cut = 0;
            row.lost = 0;
            row.early = false;
        }
    }

    /// Whoever manages the devices stops: every driver loses its own, and
    /// is started again when there is somebody to ask. That is no failure
    /// of theirs.
    fn stop_drivers(&mut self, now: u64) {
        for n in 0..self.rows.len() {
            let entry = self.plan.entries().get(n);
            let drives = entry.is_some_and(|e| matches!(e.devices, plan::Devices::Drives(_)));
            let has = self.rows.get(n).is_some_and(|row| match row.stage {
                // It was not told yet which is its.
                Stage::Starting(Part::Above(_) | Part::Way(_) | Part::Time | Part::Device) => false,
                Stage::Starting(_) | Stage::Waiting(_) | Stage::Ready => true,
                Stage::Ending(..) | Stage::Down(_) => false,
            });
            if drives && has {
                self.stop(n, Then::Again(now), now);
            }
        }
    }

    /// It is ended for this, which it did itself.
    fn wrong(&mut self, n: usize, wrong: Wrong, now: u64) {
        self.note(n, What::Wrong(wrong));
        self.failed(n, now);
    }

    fn again(&self, n: usize) -> Again {
        let entry = self.plan.entries().get(n);
        entry.map_or(Again::Never, |entry| entry.again)
    }

    /// It stopped, and it was nobody else's doing.
    fn failed(&mut self, n: usize, now: u64) {
        let again = self.again(n);
        let hz = self.own.hz;
        let Some(row) = self.rows.get_mut(n) else {
            return;
        };
        let then = match row.failures.one_more(row.ran.until(now), hz) {
            Some(wait) if again != Again::Never => Then::Again(now.saturating_add(wait)),
            None if again == Again::Always => {
                row.failures = Failures::NONE;
                let minute = hz.checked_div(1000).unwrap_or(0).saturating_mul(MINUTE);
                Then::Again(now.saturating_add(minute))
            }
            _ => Then::Down(Why::Failed),
        };
        self.stop(n, then, now);
    }

    /// At whose work entry `n` stopped, which the kernel knows and the
    /// loader asks it for. A call that was answered is over: what comes
    /// after it is the service's own doing. And nobody is blamed for what
    /// could not be found out.
    fn at_work(&mut self, n: usize, instruction: u64) -> Fault {
        let at_work = self.own.loader.at_work(&self.k, Self::name(n), self.soon());
        let (caller, whom) = match at_work {
            // The badge it had here, of which its rights are no part of
            // who it is; and the number of whoever's time it was.
            Ok(at_work) if !at_work.answered => {
                let caller = InstanceBadge::from_raw(at_work.caller);
                (caller.number(), at_work.whom)
            }
            Ok(_) => (0, 0),
            Err(_) => {
                self.note(n, What::Unknown);
                (0, 0)
            }
        };
        Fault {
            instruction,
            whom,
            caller,
        }
    }

    /// Entry `n` stopped at work for others. Whether it is put down to
    /// one of them, and not to itself (note §5a).
    ///
    /// It counts against whoever made the call. For whom that one says
    /// it was may be another who asked for nothing of the kind, so that
    /// one is cut off only when it was so through several, who would
    /// all have to lie.
    fn blame(&mut self, n: usize, fault: &Fault, now: u64) -> bool {
        let minute = self.millis(MINUTE);
        // By how long the service ran: while it is down nobody harms it,
        // and a slow machine's starts would hide who does each time.
        let ran = self.rows.get(n).map_or(0, |row| row.ran.until(now));
        let Some(caller) = self.asked(fault.caller, n) else {
            return false;
        };
        let row = self.rows.get_mut(caller);
        let harms = row.and_then(|row| row.harms.get_mut(n));
        let often = harms.is_some_and(|harms| {
            harms.add(ran);
            harms.since(ran, minute) >= HARMS
        });
        if often {
            self.cut_off_from(caller, n, fault, now);
        }
        let whom = self.asked(fault.whom, n).filter(|whom| *whom != caller);
        if let Some(whom) = whom {
            let row = self.rows.get_mut(whom);
            let through = row.and_then(|row| row.through.get_mut(n));
            let several = through.is_some_and(|through| {
                through.add(caller, ran);
                through.since(ran, minute) >= CALLERS
            });
            if several {
                self.cut_off_from(whom, n, fault, now);
            }
        }
        true
    }

    /// The entry of an instance, if its calls can lead to entry `n`. Of
    /// whichever instance: one that has gone since is started again with
    /// the same program.
    fn asked(&self, number: u64, n: usize) -> Option<usize> {
        let entry = usize::try_from(number & bit_mask(ENTRY_BITS)).ok()?;
        let one = number >> ENTRY_BITS != 0 && number >> ENTRY_BITS <= self.starts;
        (one && self.plan.ways(entry, n) != 0).then_some(entry)
    }

    /// Take from entry `client` every way that leads to entry `n`.
    /// Nothing for an instance that is not the one that asked.
    fn cut_off_from(&mut self, client: usize, n: usize, fault: &Fault, now: u64) {
        let ways = self.plan.ways(client, n);
        let server = self.rows.get(n).map_or(0, |row| row.number);
        let Some(row) = self.rows.get_mut(client) else {
            return;
        };
        let runs = matches!(row.stage, Stage::Waiting(_) | Stage::Ready);
        if !runs || ![fault.whom, fault.caller].contains(&row.number) {
            return;
        }
        row.cut |= ways;
        row.lost |= ways;
        row.due = now;
        let number = row.number;
        let what = What::CutOff(server, ways);
        self.events.add(client, now, number, what);
        self.cut_off.rotate_right(1);
        if let Some(place) = self.cut_off.first_mut() {
            *place = Some(CutOff {
                at: now,
                client: number,
                server,
                ways,
                fault: *fault,
            });
        }
    }

    /// Entry `n` is down: whoever uses its name has an error from now
    /// on, and does not stand in a queue that nobody serves.
    fn cut_all_from(&mut self, n: usize) {
        for client in 0..self.rows.len() {
            self.cut(client, |server| server == n);
        }
    }

    /// The same for one that was just started, and those that are down.
    fn cut_from_down(&mut self, n: usize) {
        let mut down = 0;
        for (server, row) in self.rows.iter().enumerate() {
            if matches!(row.stage, Stage::Down(_)) {
                down |= bit(server);
            }
        }
        self.cut(n, |server| down & bit(server) != 0);
    }

    fn cut(&mut self, client: usize, whose: impl Fn(usize) -> bool) {
        let used = |i: &usize| self.plan.server(client, *i).is_some_and(&whose);
        let ways = (0..MOST_USES).filter(used).fold(0, |ways, i| ways | bit(i));
        let now = (self.own.now)();
        let Some(row) = self.rows.get_mut(client).filter(|_| ways != 0) else {
            return;
        };
        if matches!(row.stage, Stage::Waiting(_) | Stage::Ready) {
            row.cut |= ways;
            row.lost |= ways;
            row.due = now;
        }
    }

    /// Something was heard, by the badge it came with.
    pub fn hear(&mut self, badge: u64, said: Said<'_>) -> Do {
        let now = (self.own.now)();
        let done = self.heard(badge, said, now);
        self.was_held_up(now);
        done
    }

    fn heard(&mut self, badge: u64, said: Said<'_>, now: u64) -> Do {
        let n = usize::try_from(badge & bit_mask(ENTRY_BITS)).unwrap_or(usize::MAX);
        let Some(row) = self.rows.get_mut(n) else {
            return Do::Answer(REFUSED, 0);
        };
        if row.number != badge || badge == 0 {
            return Do::Answer(REFUSED, 0);
        }
        match (row.stage, said) {
            (Stage::Waiting(_), Said::Call(READY, 0, 0)) => {
                let epoch = row.epoch;
                if self.is_ready(n, now) {
                    self.note(n, What::Runs(epoch));
                    return Do::Answer(HEARD, epoch);
                }
                self.wrong(n, Wrong::Start, now);
            }
            (Stage::Waiting(_) | Stage::Ready, Said::Call(DONE, 0, 0)) => {
                // Whoever is to be there always has not done with it.
                if self.again(n) != Again::Never {
                    self.wrong(n, Wrong::Said(DONE), now);
                } else {
                    self.stop(n, Then::Down(Why::Done), now);
                }
            }
            (Stage::Ready, Said::Call(NEXT, 0, 0) | Said::Part(_) | Said::NoFile(_))
                if self.plan.fetcher() == Some(n) && row.held.is_none() =>
            {
                if let Some(done) = self.fetched(n, said, now) {
                    return done;
                }
                self.wrong(n, Wrong::Said(said.label()), now);
            }
            (
                Stage::Waiting(_) | Stage::Ready,
                Said::Call(..) | Said::Part(_) | Said::NoFile(_),
            ) => {
                self.wrong(n, Wrong::Said(said.label()), now);
            }
            (Stage::Waiting(_) | Stage::Ready, Said::Fault(instruction)) => {
                let fault = self.at_work(n, instruction);
                self.note(n, What::Fault(instruction, fault.caller));
                if self.blame(n, &fault, now) {
                    self.stop(n, Then::Again(now), now);
                } else {
                    self.failed(n, now);
                }
            }
            // It is being ended, and has another thread, or its start
            // is not known to have been its start.
            _ => {}
        }
        self.hold(n)
    }

    /// Entry `n` says that it is ready. If it is to have a reserve, that
    /// comes beside what it ran on, which is ended a moment later. Whether
    /// it could be given.
    fn is_ready(&mut self, n: usize, now: u64) -> bool {
        let entries = self.plan.entries();
        let passive = entries.get(n).map(|e| e.time.class) == Some(Class::Reserve);
        if passive {
            let reserve = Cap::at(SlotAddr::root(self.slot(n, TIME)));
            let (loader, time) = (self.own.loader, (reserve, Some(true)));
            let given = loader.retime(&self.k, Self::name(n), time, self.soon());
            if given.is_err() {
                return false;
            }
        }
        let left = now.saturating_add(self.millis(EARLY_LEFT));
        if let Some(row) = self.rows.get_mut(n) {
            row.stage = Stage::Ready;
            row.ran.starts(now);
            if passive {
                row.early = true;
                row.due = left;
            }
        }
        true
    }

    /// Keep the thread that was heard where it is, until the cell is
    /// ended. One of a cell is held; if there are more they are let go
    /// on, and end with it.
    fn hold(&mut self, n: usize) -> Do {
        let reply = self.reply;
        let Some(row) = self.rows.get_mut(n).filter(|row| row.held.is_none()) else {
            return Do::Answer(REFUSED, 0);
        };
        row.held = Some(reply);
        self.other_reply();
        Do::Hold
    }

    /// The one to receive with holds somebody now: take another.
    fn other_reply(&mut self) {
        let waits = self.waits.map(|waits| waits.reply);
        let used = |reply: &u32| {
            waits == Some(*reply) || self.rows.iter().any(|row| row.held == Some(*reply))
        };
        // There are two more than there are rows.
        let all = u32::try_from(self.rows.len()).unwrap_or(0);
        let free = (0..=all.saturating_add(1)).find(|reply| !used(reply));
        self.reply = free.unwrap_or(self.reply);
    }

    /// Serve for ever. Back only with an error that stays.
    pub fn serve(&mut self) -> Error {
        let mut failed = 0u32;
        loop {
            match self.turn() {
                Ok(()) | Err(Error::Kernel(Status::NotReady | Status::TimedOut)) => failed = 0,
                Err(e) => {
                    failed = failed.saturating_add(1);
                    if failed >= SERVE_TRIES {
                        return e;
                    }
                    ipc::yield_now(&self.k);
                }
            }
        }
    }

    /// One step, and then whatever is heard before the next is due, which
    /// is answered at once: the next step may call the very one that waits
    /// for that answer.
    fn turn(&mut self) -> Result<(), Error> {
        let until = self.step();
        let k = self.k;
        let reply: Cap<Reply> =
            Cap::at(SlotAddr::root(self.own.replies.saturating_add(self.reply)));
        let done = match ipc::recv(&k, self.own.endpoint, reply, until).heard? {
            Heard::Message(m) if m.badge == calls::MANAGER => {
                let [first, ..] = m.first;
                self.manage(manage::Request {
                    label: m.label,
                    words: m.words,
                    caps: m.caps,
                    first,
                })
            }
            Heard::Message(m) => {
                // What the loader is told next is written over it.
                let mut words = [0; MOST_PART];
                let count = usize::from(m.words);
                for (n, word) in words.iter_mut().enumerate().take(count) {
                    *word = m.word(&k, n).unwrap_or(0);
                }
                let said = words.get(..count);
                let said = said.and_then(|words| Self::of_file(m.label, words, m.caps));
                let call = Said::Call(m.label, m.words, m.caps);
                self.hear(m.badge, said.unwrap_or(call))
            }
            Heard::Fault(report) => self.hear(report.badge, Said::Fault(report.instruction)),
            // Its own thread listens to no notification.
            Heard::Notified(_) => Do::Hold,
        };
        let told = match done {
            Do::Tell(told) => told,
            Do::Answer(HEARD, epoch) => manage::Told {
                label: HEARD,
                words: [epoch, self.own.hz, 0, 0, 0, 0],
            },
            Do::Answer(label, word) => told_one(label, word),
            Do::Hold => return Ok(()),
        };
        let message = Message {
            label: told.label,
            words: &told.words,
            caps: &[],
        };
        ipc::hand_over(&k, reply, self.own.nobody, &message, &mut 0).map(|_| ())
    }
}

/// An answer of one word.
fn told_one(label: u16, word: u64) -> manage::Told {
    manage::Told {
        label,
        words: [word, 0, 0, 0, 0, 0],
    }
}

/// How often its own receive may fail, one time after the other, before
/// that is its end.
const SERVE_TRIES: u32 = 10_000;

/// So many ones.
fn bit_mask(bits: u32) -> u64 {
    1u64.checked_shl(bits).unwrap_or(0).saturating_sub(1)
}
