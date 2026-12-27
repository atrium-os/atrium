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
//! **What is given back is not free at once.** The kernel fills a
//! budget whenever its words change. An asker that changed or ended
//! its time and asked again would have a whole budget each time, and
//! with it the core. So what a time had of a core stays taken until
//! its period has gone by.
//!
//! In its root CNode the scheduler has one slot for each row of its
//! books, with the context in it.
#![no_std]

pub mod calls;
pub mod client;
#[cfg(test)]
mod tests;

use calls::{ANY, ASK, CHANGE, DONE, END, FAILED, LIMIT, REFUSED, STATE};
use columen_abi::{Error as Status, Rights, SlotAddr, Taking, Transfer, FOREVER};
use columen_rt::cap::{CNode, Cap, Endpoint, Kernel, Reply, Sched, SchedControl};
use columen_rt::ipc::{self, Heard, Incoming, Message};
use columen_rt::memory::BUSY_TRIES;
use columen_rt::{again, Error, Gate};

/// How many parts a core has.
pub const WHOLE: u32 = 100;
/// The most parts of a core that go to deadlines, as in Laminar.
pub const MOST_DEADLINE: u32 = 75;
/// How many times there are at most, of all askers.
pub const TIMES: usize = 64;
/// How many cores there are at most.
pub const CORES: usize = 64;
/// How many words a request has at most.
pub const WORDS: usize = 5;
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
}

impl Class {
    /// All of them.
    pub const ALL: [Class; 3] = [Class::Deadline, Class::Shared, Class::Background];

    /// The class with this number in a message.
    #[must_use]
    pub const fn from_raw(raw: u64) -> Option<Class> {
        match raw {
            0 => Some(Class::Deadline),
            1 => Some(Class::Shared),
            2 => Some(Class::Background),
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
        }
    }

    /// Its bit in a badge.
    const fn bit(self) -> u8 {
        match self {
            Class::Deadline => 1,
            Class::Shared => 2,
            Class::Background => 4,
        }
    }
}

/// Who asks, and what for at most. All of it is in the badge, so
/// whoever hands out the way to the scheduler decides it, and the
/// scheduler has no second list to keep.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Asker {
    /// Which one, from one on. Two badges with the same number are two
    /// askers all the same.
    pub number: u32,
    classes: u8,
    /// How many times it has at most, in all classes and on all cores.
    pub most: u8,
    /// How many parts of any one core it has at most for deadlines.
    pub parts: u8,
}

impl Asker {
    /// An asker that may ask for these classes.
    #[must_use]
    pub fn new(number: u32, classes: &[Class], most: u8, parts: u8) -> Asker {
        Asker {
            number,
            classes: classes.iter().fold(0, |all, class| all | class.bit()),
            most,
            parts,
        }
    }

    /// The badge that says so: the classes in the bits 0 to 2, the
    /// most from bit 8 on, the parts from bit 16 on and the number in
    /// the upper half. The rest is nought.
    #[must_use]
    pub const fn badge(self) -> u64 {
        let n = self.number.to_le_bytes();
        u64::from_le_bytes([
            self.classes,
            self.most,
            self.parts,
            0,
            n[0],
            n[1],
            n[2],
            n[3],
        ])
    }

    /// The asker with this badge, or none.
    #[must_use]
    pub const fn from_badge(badge: u64) -> Option<Asker> {
        let [classes, most, parts, rest, a, b, c, d] = badge.to_le_bytes();
        let number = u32::from_le_bytes([a, b, c, d]);
        if number == 0 || classes & !7 != 0 || rest != 0 {
            return None;
        }
        Some(Asker {
            number,
            classes,
            most,
            parts,
        })
    }

    /// Whether it may ask for this class.
    #[must_use]
    pub const fn may(self, class: Class) -> bool {
        self.classes & class.bit() != 0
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
}

impl Bounds {
    /// The ones there are, for a time counter of so many counts a
    /// second: no budget under 20 microseconds, no period of a
    /// deadline over 100 milliseconds, and slices of 10 milliseconds
    /// at most, or 2 in the background.
    #[must_use]
    pub fn of(counts_in_a_second: u64) -> Bounds {
        let micros = |n: u64| {
            let counts = u128::from(counts_in_a_second).saturating_mul(u128::from(n));
            u64::try_from(counts.div_ceil(1_000_000)).unwrap_or(u64::MAX)
        };
        Bounds {
            least: micros(20),
            deadline: micros(100_000),
            shared: micros(10_000),
            background: micros(2_000),
        }
    }

    /// Whether these are words for the class.
    fn hold(&self, class: Class, budget: u64, period: u64) -> bool {
        let (longest, whole) = match class {
            Class::Deadline => (self.deadline, false),
            Class::Shared => (self.shared, true),
            Class::Background => (self.background, true),
        };
        budget != 0
            && budget >= self.least
            && budget <= period
            && period <= longest
            && (budget == period || !whole)
    }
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
    /// Ended, and its context is nobody's again. What it had of the
    /// core is still taken, until `Row::until`.
    Resting,
}

/// One time: a row of the books, and the context that goes with it.
#[derive(Clone, Copy, Debug)]
pub struct Row {
    stage: Stage,
    /// Whose, and the number that one gave it.
    badge: u64,
    name: u64,
    class: Class,
    core: u32,
    /// What it has of the core, if it is a deadline.
    parts: u32,
    period: u64,
    /// The same before its last change. It counts until `until`.
    old_parts: u32,
    old_period: u64,
    until: u64,
}

impl Row {
    /// Nobody's.
    pub const EMPTY: Row = Row {
        stage: Stage::Free,
        badge: 0,
        name: 0,
        class: Class::Background,
        core: 0,
        parts: 0,
        period: 0,
        old_parts: 0,
        old_period: 0,
        until: 0,
    };

    /// What it takes of its core at `now`.
    fn taken(&self, now: u64) -> u32 {
        let old = if self.changed(now) { self.old_parts } else { 0 };
        self.parts.saturating_add(old)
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

/// The scheduler.
pub struct Scheduler<'a, G: Gate> {
    k: Kernel<'a, G>,
    own: Own<'a>,
    rows: &'a mut [Row],
}

impl<'a, G: Gate> Scheduler<'a, G> {
    /// With a row for each time there can be, all [`Row::EMPTY`].
    #[must_use]
    pub fn over(k: Kernel<'a, G>, own: Own<'a>, rows: &'a mut [Row]) -> Scheduler<'a, G> {
        Scheduler { k, own, rows }
    }

    /// Do what is asked, and say what to answer.
    pub fn handle(&mut self, request: &Request) -> Answer {
        let now = (self.own.now)();
        for row in self.rows.iter_mut() {
            if row.stage == Stage::Resting && row.until <= now {
                *row = Row::EMPTY;
            }
        }
        let done = match Asker::from_badge(request.badge) {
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
        let Own {
            endpoint, reply, ..
        } = self.own;
        // Nobody has a capability to send it.
        let nothing = Taking::new(0, false, false, 0).ok_or(Error::NoSlot)?;
        k.buffer.ok_or(Error::NoBuffer)?.take_into(&[], nothing)?;
        let served = match answer {
            None => ipc::recv(&k, endpoint, reply, FOREVER),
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
                ipc::reply_recv(&k, reply, endpoint, &message, FOREVER)?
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
        let badge = request.badge;
        let [first, second, third, fourth, fifth] = request.words;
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
            _ => Err(Why::Refused),
        }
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
    /// are the asker's.
    fn taken(&self, core: u32, badge: u64, now: u64) -> (u32, u32) {
        let mut taken = (0u32, 0u32);
        let here = |row: &&Row| row.stage != Stage::Free && row.core == core;
        for row in self.rows.iter().filter(here) {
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
        let spoken = self.own.spoken.get(usize::try_from(core).ok()?)?;
        if *spoken >= WHOLE {
            return None;
        }
        Some(WHOLE.saturating_sub(*spoken).min(MOST_DEADLINE))
    }

    /// Whether `more` parts of `core` are there for the asker: how
    /// many are free after it.
    fn room(&self, asker: Asker, core: u32, more: u32, now: u64) -> Option<u32> {
        let (all, own) = self.taken(core, asker.badge(), now);
        if own.saturating_add(more) > u32::from(asker.parts) {
            return None;
        }
        self.most(core)?.checked_sub(all.saturating_add(more))
    }

    /// The core for a time that can be on any: for a deadline the one
    /// with the most room, for others the one with the fewest of their
    /// class.
    fn choose(&self, asker: Asker, class: Class, more: u32, now: u64) -> Option<u32> {
        let cores = u32::try_from(self.own.spoken.len()).unwrap_or(u32::MAX);
        if class == Class::Deadline {
            let rooms = (0..cores).filter_map(|c| Some((self.room(asker, c, more, now)?, c)));
            // The first of those with as much.
            return rooms
                .min_by_key(|(room, _)| WHOLE.saturating_sub(*room))
                .map(|(_, c)| c);
        }
        let here = |core| {
            let same = |row: &&Row| {
                let out = matches!(row.stage, Stage::Live | Stage::Ending);
                out && (row.core, row.class) == (core, class)
            };
            self.rows.iter().filter(same).count()
        };
        let there = (0..cores).filter(|core| self.most(*core).is_some());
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
        let has = self.rows.iter().filter(|row| is_of(row, badge)).count();
        if has >= usize::from(asker.most) {
            return Err(Why::Limit);
        }
        let more = match class {
            Class::Deadline => parts(budget, period),
            Class::Shared | Class::Background => 0,
        };
        let core = if core == ANY {
            self.choose(asker, class, more, now).ok_or(Why::Limit)?
        } else {
            let core = u32::try_from(core).map_err(|_| Why::Refused)?;
            self.most(core).ok_or(Why::Refused)?;
            if class == Class::Deadline {
                self.room(asker, core, more, now).ok_or(Why::Limit)?;
            }
            core
        };
        let free = |row: &Row| row.stage == Stage::Free;
        let n = self.rows.iter().position(free).ok_or(Why::Limit)?;
        // In the books before it is out.
        *self.row(n)? = Row {
            stage: Stage::Live,
            badge,
            name,
            class,
            core,
            parts: more,
            period,
            ..Row::EMPTY
        };
        self.configure(n, budget, period)?;
        let mut answer = Answer::new(DONE, &[u64::from(core), 0]);
        answer.gift = Some(SlotAddr::root(self.slot(n)?));
        Ok(answer)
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
        if row.stage != Stage::Live || !bounds.hold(row.class, budget, period) {
            return Err(Why::Refused);
        }
        if row.class == Class::Deadline {
            // Only one old one is kept.
            if row.changed(now) {
                return Err(Why::Limit);
            }
            let more = parts(budget, period);
            self.room(asker, row.core, more, now).ok_or(Why::Limit)?;
            // Both count, from before the kernel is told.
            *self.row(n)? = Row {
                parts: more,
                period,
                old_parts: row.parts,
                old_period: row.period,
                until: u64::MAX,
                ..row
            };
        }
        self.configure(n, budget, period)?;
        let after = (self.own.now)().saturating_add(row.period);
        let changed = self.row(n)?;
        if changed.class == Class::Deadline {
            changed.until = after;
        }
        Ok(Answer::new(DONE, &[0]))
    }

    /// Take back what row `n` has out: how much is left at least.
    fn end(&mut self, n: usize) -> Result<u64, Why> {
        self.row(n)?.stage = Stage::Ending;
        // First the time: a thread that runs on it stops now.
        self.configure(n, 0, 0)?;
        let slot = self.slot(n)?;
        let (k, root) = (self.k, self.own.root);
        let revoked = again(REVOKE_TRIES, || root.revoke(&k, slot), || {});
        match revoked {
            Ok(()) => {}
            Err(Error::Spent(_)) => return Ok(1),
            Err(e) => return Err(e.into()),
        }
        // No copy is left to bind it with again. The thread it was
        // bound to may still be there.
        let context: Cap<Sched> = Cap::at(SlotAddr::root(slot));
        let mut free = false;
        for _ in 0..UNBIND_TRIES {
            match again(BUSY_TRIES, || context.unbind(&k), || ipc::yield_now(&k)) {
                Ok(()) => {}
                Err(Error::Kernel(Status::NotMapped)) => {
                    free = true;
                    break;
                }
                Err(e) => return Err(e.into()),
            }
        }
        if !free {
            return Ok(1);
        }
        let now = (self.own.now)();
        let row = self.row(n)?;
        if row.class == Class::Deadline {
            // From here on it is nobody's, and still taken.
            let old = if row.changed(now) { row.old_period } else { 0 };
            row.parts = row.taken(now);
            row.old_parts = 0;
            row.until = now.saturating_add(row.period.max(old));
            row.stage = Stage::Resting;
        } else {
            *row = Row::EMPTY;
        }
        Ok(0)
    }

    fn state(&self, asker: Asker, core: u64, now: u64) -> Result<Answer, Why> {
        let core = u32::try_from(core).map_err(|_| Why::Refused)?;
        let most = self.most(core).ok_or(Why::Refused)?;
        let badge = asker.badge();
        let (all, own) = self.taken(core, badge, now);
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
            ],
        ))
    }

    fn row(&mut self, n: usize) -> Result<&mut Row, Error> {
        self.rows.get_mut(n).ok_or(Error::NoSlot)
    }

    /// Tell the kernel what the context of row `n` has. If that fails,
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
            self.row(n)?.stage = Stage::Ending;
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
