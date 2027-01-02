//! What whoever may manage asks for (note §6): what there is, how each
//! of it is, whom it cut off, and that an entry stop or start.
//!
//! A request is bounded, and what it sets going goes on in the rows,
//! like all else. A second has room for [`RATE`] of them: one more waits
//! for its answer, so that whoever asks without a pause can't use up the
//! time that new starts need.
use crate::calls::{CUT_OFFS, DONE_SO, EVENTS, LIST, REFUSED, RESTART, START, STATE, STOP};
use crate::events::What;
use crate::{
    bit, Do, Failures, Part, Row, Stage, Supervisor, Then, Through, Times, Why, MINUTE,
    MOST_ENTRIES,
};
use columen_abi::SlotAddr;
use columen_rt::cap::{Cap, Reply};
use columen_rt::ipc::{self, Message};
use columen_rt::Gate;

/// How many requests are done in a second.
pub const RATE: usize = 20;
/// The most bytes of a name that are told.
pub const MOST_NAME: usize = 32;

/// A request, as it came.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Request {
    /// Its label.
    pub label: u16,
    /// How many words it has.
    pub words: u8,
    /// How many capabilities.
    pub caps: u8,
    /// Its first word, if it has any.
    pub first: u64,
}

/// An answer to one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Told {
    /// Its label.
    pub label: u16,
    /// Its words.
    pub words: [u64; 6],
}

/// One that waits for its answer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Waits {
    request: Request,
    /// The Reply object that holds whoever asked.
    pub(crate) reply: u32,
    /// When it is done.
    pub(crate) until: u64,
}

/// How an entry is, by the number [`STATE`] tells.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum How {
    /// It is being started, or did not say yet that it is ready.
    Starts,
    /// It runs.
    Runs,
    /// It is being ended; it may be started again after that.
    Ends,
    /// It is down: it had nothing more to do.
    Done,
    /// It is down: it stopped too often.
    Failed,
    /// It is down because somebody said so.
    Stopped,
    /// It is down: the device it drives is not there.
    Absent,
}

impl How {
    /// All of them.
    pub const ALL: [How; 7] = [
        How::Starts,
        How::Runs,
        How::Ends,
        How::Done,
        How::Failed,
        How::Stopped,
        How::Absent,
    ];

    /// The number.
    #[must_use]
    pub const fn raw(self) -> u64 {
        match self {
            How::Starts => 1,
            How::Runs => 2,
            How::Ends => 3,
            How::Done => 4,
            How::Failed => 5,
            How::Stopped => 6,
            How::Absent => 7,
        }
    }

    fn of(stage: Stage) -> How {
        match stage {
            Stage::Starting(_) | Stage::Waiting(_) => How::Starts,
            Stage::Ready => How::Runs,
            Stage::Ending(..) => How::Ends,
            Stage::Down(Why::Done) => How::Done,
            Stage::Down(Why::Failed) => How::Failed,
            Stage::Down(Why::Stopped) => How::Stopped,
            Stage::Down(Why::Absent) => How::Absent,
        }
    }
}

impl<G: Gate> Supervisor<'_, G> {
    /// A request of whoever may manage.
    pub fn manage(&mut self, request: Request) -> Do {
        let now = (self.own.now)();
        let second = self.millis(1000);
        if self.managed.since(now, second) < RATE {
            self.managed.add(now);
            return Do::Tell(self.done(&request, now));
        }
        // One waits. Another meanwhile is another thread's, and hears no.
        if self.waits.is_some() {
            return Do::Answer(REFUSED, 0);
        }
        let first = self.managed.0.last().copied().unwrap_or(now);
        self.waits = Some(Waits {
            request,
            reply: self.reply,
            until: first.saturating_add(second),
        });
        self.other_reply();
        Do::Hold
    }

    /// Do the one that waits, if it is time.
    pub(crate) fn wake(&mut self, now: u64) {
        let Some(waits) = self.waits.filter(|waits| waits.until <= now) else {
            return;
        };
        self.managed.add(now);
        let told = self.done(&waits.request, now);
        let at = self.own.replies.saturating_add(waits.reply);
        let reply: Cap<Reply> = Cap::at(SlotAddr::root(at));
        let message = Message {
            label: told.label,
            words: &told.words,
            caps: &[],
        };
        // An error says that whoever asked has gone.
        let _ = ipc::hand_over(&self.k, reply, self.own.nobody, &message, &mut 0);
        self.waits = None;
    }

    fn done(&mut self, request: &Request, now: u64) -> Told {
        let refused = Told {
            label: REFUSED,
            words: [0; 6],
        };
        let from = request.first;
        let Ok(n) = usize::try_from(from) else {
            return refused;
        };
        let one = (request.words, request.caps) == (1, 0);
        let words = match request.label {
            _ if !one => None,
            LIST => self.list(n),
            STATE => self.state(n, now),
            CUT_OFFS => self.told_cut_off(n),
            STOP => self.say_stop(n, now),
            START => self.say_start(n, now),
            RESTART => self.say_restart(n, now),
            EVENTS => self.told_event(from),
            _ => None,
        };
        words.map_or(refused, |words| Told {
            label: DONE_SO,
            words,
        })
    }

    fn list(&self, n: usize) -> Option<[u64; 6]> {
        let entries = self.plan.entries();
        let name = entries.get(n)?.name.as_bytes();
        let mut bytes = [0u8; MOST_NAME];
        for (to, from) in bytes.iter_mut().zip(name) {
            *to = *from;
        }
        let mut words = [0u64; 6];
        let (head, tail) = words.split_at_mut_checked(2)?;
        head.copy_from_slice(&[
            u64::try_from(entries.len()).ok()?,
            u64::try_from(name.len().min(MOST_NAME)).ok()?,
        ]);
        let (parts, _) = bytes.as_chunks::<8>();
        for (to, from) in tail.iter_mut().zip(parts) {
            *to = u64::from_le_bytes(*from);
        }
        Some(words)
    }

    fn state(&self, n: usize, now: u64) -> Option<[u64; 6]> {
        let row = self.rows.get(n)?;
        let failures = row
            .failures
            .0
            .since(row.ran.until(now), self.millis(MINUTE));
        Some([
            How::of(row.stage).raw(),
            row.epoch,
            row.number,
            u64::try_from(failures).ok()?,
            row.waits.since,
            self.longest,
        ])
    }

    fn told_cut_off(&self, n: usize) -> Option<[u64; 6]> {
        let cut = self.cut_off().nth(n)?;
        Some([
            cut.client,
            cut.server,
            u64::from(cut.ways),
            cut.fault.caller,
            cut.fault.whom,
            cut.at,
        ])
    }

    fn told_event(&self, from: u64) -> Option<[u64; 6]> {
        let event = self.events.from(from)?;
        let [which, first, second] = event.what.raw();
        Some([event.number, event.at, event.instance, which, first, second])
    }

    /// It is ended and stays down. Whoever uses its name has an error, as
    /// for any that is down.
    fn say_stop(&mut self, n: usize, now: u64) -> Option<[u64; 6]> {
        let row = self.rows.get(n)?;
        let down = Then::Down(Why::Stopped);
        let stage = row.stage;
        let is_told = matches!(stage, Stage::Ending(_, then) if then == down);
        if !is_told && !matches!(stage, Stage::Down(_)) {
            self.note(n, What::ToStop);
        }
        let row = self.rows.get_mut(n)?;
        match stage {
            Stage::Down(_) => {}
            // It goes on where it is.
            Stage::Ending(left, _) => row.stage = Stage::Ending(left, down),
            _ => self.stop(n, down, now),
        }
        Some([0; 6])
    }

    /// One that is down is started, and what it did before is forgotten.
    /// Nothing for one that runs or will.
    fn say_start(&mut self, n: usize, now: u64) -> Option<[u64; 6]> {
        let row = self.rows.get_mut(n)?;
        row.stage = match row.stage {
            // It is due since it went down.
            Stage::Down(_) => Stage::Starting(Part::Above(0)),
            Stage::Ending(left, Then::Down(_)) => Stage::Ending(left, Then::Again(now)),
            _ => return Some(self.without(n)),
        };
        row.forget();
        self.note(n, What::ToStart);
        Some(self.without(n))
    }

    /// Both at once, so that it is never down in between: whoever uses its
    /// name keeps its way. One that is being started goes on, with what is
    /// held against it: this costs its clients nothing, and would be a way
    /// around the wait and the end that come with failures.
    fn say_restart(&mut self, n: usize, now: u64) -> Option<[u64; 6]> {
        if self.rows.get(n)?.stage == Stage::Ready {
            self.say_stop(n, now)?;
        }
        self.say_start(n, now)
    }

    /// Who runs and has lost its way to entry `n`: a bit for each entry.
    /// Only its next start has one again, and that is for whoever manages
    /// to say, since a cell loses with its end what it had in memory.
    fn without(&self, n: usize) -> [u64; 6] {
        let rows = self.rows.iter().enumerate();
        let lost = |(client, row): &(usize, &Row)| row.lost & self.plan.ways(*client, n) != 0;
        let clients = rows.filter(lost);
        let bits = clients.fold(0, |bits, (client, _)| bits | bit(client));
        [u64::from(bits), 0, 0, 0, 0, 0]
    }
}

impl Row {
    fn forget(&mut self) {
        self.failures = Failures::NONE;
        self.harms = [Times::NONE; MOST_ENTRIES];
        self.through = [Through::NONE; MOST_ENTRIES];
    }
}
