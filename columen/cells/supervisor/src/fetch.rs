//! Files that come from the store (docs/spec/columen-store-programs.md §5
//! and §6). The supervisor waits for nobody here: whoever fetches asks what
//! is wanted, brings a part of it and asks again. What it brings goes to the
//! loader in the same turn, and the loader takes only the very file that was
//! named to it.
use crate::calls::{NONE, PART, WANTED};
use crate::events::{What, Wrong};
use crate::manage::Told;
use crate::{Do, No, Part, Said, Stage, Supervisor, Then, Why};
use columen_abi::{Error as Status, SlotAddr, FOREVER};
use columen_loader::calls::MOST_PART;
use columen_loader::client::No as NotStarted;
use columen_rt::cap::{Cap, Reply};
use columen_rt::ipc::{self, Message};
use columen_rt::{Error, Gate};

/// How long whoever fetches may take from one part to the next, in
/// milliseconds: longer than it tries to have an answer of the store.
const SILENT: u64 = 30_000;
/// How long an entry waits for its file before that is an event.
const LONG: u64 = 30_000;
/// When something is asked for again that the store could not say just then.
const LATER: u64 = 1_000;

/// Why a file is not there to start a cell from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NoFile {
    /// There is none by that name.
    Absent,
    /// The store says that it is damaged.
    Damaged,
    /// It is not as long as the plan says.
    Length,
    /// Nobody can be asked any more: the store is down.
    Gone,
    /// The store gives no answer now. It is asked again, and nothing has
    /// failed.
    Later,
    /// All of it came, and it is another. The loader says so, and nobody
    /// who fetches.
    Changed,
}

impl NoFile {
    /// All that whoever fetches can say.
    pub const SAID: [NoFile; 5] = [
        NoFile::Absent,
        NoFile::Damaged,
        NoFile::Length,
        NoFile::Gone,
        NoFile::Later,
    ];

    /// The number.
    #[must_use]
    pub const fn raw(self) -> u64 {
        match self {
            NoFile::Absent => 1,
            NoFile::Damaged => 2,
            NoFile::Length => 3,
            NoFile::Gone => 4,
            NoFile::Later => 5,
            NoFile::Changed => 6,
        }
    }

    /// Which this is, or nothing if it is none.
    #[must_use]
    pub fn from_raw(raw: u64) -> Option<NoFile> {
        let mut all = Self::SAID.into_iter().chain([NoFile::Changed]);
        all.find(|not| not.raw() == raw)
    }
}

/// What whoever fetches was told last.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Asked {
    /// For which entry, and which instance of it.
    entry: usize,
    number: u64,
    /// Until when it is to say something.
    until: u64,
}

/// How it stands with whoever fetches.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Fetch {
    /// It is at that, or it is held, or never asked.
    asked: Option<Asked>,
    /// Which entry's turn it is: that of the one it was told of last, to the
    /// end of its file, and then of those behind it.
    turn: usize,
}

impl Fetch {
    pub(crate) const NEW: Fetch = Fetch {
        asked: None,
        turn: 0,
    };

    /// When it has been silent for too long.
    pub(crate) fn until(&self) -> u64 {
        self.asked.map_or(FOREVER, |asked| asked.until)
    }

    /// Whoever fetches has so much longer.
    pub(crate) fn more_time(&mut self, more: u64) {
        if let Some(asked) = &mut self.asked {
            asked.until = asked.until.saturating_add(more);
        }
    }
}

/// Whether there is somebody who fetches.
enum There {
    Yes,
    /// It will be, or whoever stopped it will start it.
    NotNow,
    Never,
}

/// How an entry waits for its file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Waits {
    /// Since when, or nought.
    pub(crate) since: u64,
    /// That was told.
    told: bool,
    /// It is not wanted before that.
    not_before: u64,
}

impl Waits {
    /// It does not.
    pub(crate) const NOT: Waits = Waits {
        since: 0,
        told: false,
        not_before: 0,
    };
}

impl<G: Gate> Supervisor<'_, G> {
    fn fetcher(&self) -> There {
        let row = self.plan.fetcher().and_then(|f| self.rows.get(f));
        match row.map(|row| row.stage) {
            Some(Stage::Ready) => There::Yes,
            Some(Stage::Down(Why::Done | Why::Failed | Why::Absent)) | None => There::Never,
            Some(_) => There::NotNow,
        }
    }

    /// Whether entry `n`'s start can go on up to its file, which is in the
    /// store: how it ends if not.
    pub(crate) fn can_fetch(&mut self, n: usize) -> Result<Option<Stage>, No> {
        match self.fetcher() {
            There::Yes => Ok(None),
            There::NotNow => {
                self.waits(n);
                Err(No::Room)
            }
            // Whoever can't do without it is given up with it.
            There::Never => {
                if let Some(row) = self.rows.get_mut(n) {
                    row.waits = Waits::NOT;
                }
                let then = Then::Down(Why::Failed);
                Ok(Some(Stage::Ending(crate::Left::Device, then)))
            }
        }
    }

    /// Entry `n` waits for its file. That is told once, after a while.
    fn waits(&mut self, n: usize) {
        let (now, long) = ((self.own.now)(), self.millis(LONG));
        let Some(row) = self.rows.get_mut(n) else {
            return;
        };
        if row.waits.since == 0 {
            row.waits.since = now.max(1);
        }
        if !row.waits.told && row.waits.since.saturating_add(long) <= now {
            row.waits.told = true;
            self.note(n, What::Waits);
        }
    }

    /// What is to be done for entry `n`, which waits for a part of its file,
    /// when it is due: its next stage.
    pub(crate) fn wants(&mut self, n: usize, stage: Stage) -> Result<Stage, No> {
        if let There::Never = self.fetcher() {
            return self.can_fetch(n).map(|end| end.unwrap_or(stage));
        }
        self.waits(n);
        self.offer();
        Ok(stage)
    }

    /// When an entry that waits for its file is next to be looked at.
    pub(crate) fn wants_until(&self, n: usize, now: u64) -> u64 {
        let Some(waits) = self.rows.get(n).map(|row| row.waits) else {
            return FOREVER;
        };
        if waits.not_before > now {
            waits.not_before
        } else if waits.told {
            FOREVER
        } else {
            waits.since.saturating_add(self.millis(LONG))
        }
    }

    /// Everybody who waits for a file looks again whether there is somebody
    /// who fetches.
    pub(crate) fn look_again(&mut self, now: u64) {
        for row in self.rows.iter_mut() {
            if let Stage::Starting(Part::File(_)) = row.stage {
                row.due = row.due.min(now);
            }
        }
    }

    /// From which byte on entry `n` wants its file, if it does so now.
    fn from(&self, n: usize, now: u64) -> Option<(usize, u64)> {
        let entry = self.plan.entries().get(n)?;
        let row = self.rows.get(n)?;
        match row.stage {
            Stage::Starting(Part::File(from))
                if entry.file.bytes.is_none() && row.waits.not_before <= now =>
            {
                Some((from, row.number))
            }
            _ => None,
        }
    }

    /// What is wanted next, for whoever fetches, who is told so now.
    fn next(&mut self) -> Option<Told> {
        let now = (self.own.now)();
        let all = self.rows.len();
        let turns = (self.fetch.turn..all).chain(0..self.fetch.turn.min(all));
        let (n, from, number) = turns.into_iter().find_map(|n| {
            let (from, number) = self.from(n, now)?;
            Some((n, from, number))
        })?;
        let named = self.plan.entries().get(n)?.file.named;
        let mut words = [0; 6];
        let (head, hash) = words.split_at_mut_checked(2)?;
        head.copy_from_slice(&[u64::try_from(from).ok()?, u64::try_from(named.length).ok()?]);
        for (word, bytes) in hash.iter_mut().zip(named.hash.as_chunks::<8>().0) {
            *word = u64::from_le_bytes(*bytes);
        }
        self.fetch.turn = n;
        self.fetch.asked = Some(Asked {
            entry: n,
            number,
            until: now.saturating_add(self.millis(SILENT)),
        });
        Some(Told {
            label: WANTED,
            words,
        })
    }

    /// Something is wanted: whoever fetches is told, if it is held because
    /// there was nothing.
    fn offer(&mut self) {
        let Some(f) = self.plan.fetcher() else {
            return;
        };
        let row = self.rows.get(f).filter(|row| row.stage == Stage::Ready);
        let Some(held) = row.and_then(|row| row.held) else {
            return;
        };
        let Some(told) = self.next() else {
            return;
        };
        let reply: Cap<Reply> = Cap::at(SlotAddr::root(self.own.replies.saturating_add(held)));
        let message = Message {
            label: told.label,
            words: &told.words,
            caps: &[],
        };
        // An error says that it is gone, which is heard or, if not, is
        // silence.
        let _ = ipc::hand_over(&self.k, reply, self.own.nobody, &message, &mut 0);
        if let Some(row) = self.rows.get_mut(f) {
            row.held = None;
        }
    }

    /// Entry `f`, whose work it is, says this of a file. What it is told, or
    /// nothing if that was not for it to say.
    pub(crate) fn fetched(&mut self, f: usize, said: Said<'_>, now: u64) -> Option<Do> {
        match self.fetch.asked.take() {
            // It says for the first time that it is there.
            None => {
                if said != Said::Call(crate::calls::NEXT, 0, 0) {
                    return None;
                }
            }
            // For an instance that is no more: nothing of it is the next
            // one's, though that may want the same byte.
            Some(asked) => {
                let wants = self.from(asked.entry, now);
                let from = wants.filter(|(_, number)| *number == asked.number);
                match (said, from) {
                    (Said::Part(part), Some((from, _))) => {
                        self.part(asked.entry, from, part, now)?;
                    }
                    (Said::NoFile(not), Some(_)) => self.no_file(asked.entry, not, now),
                    (Said::Part(_) | Said::NoFile(_), None) => {}
                    _ => return None,
                }
            }
        }
        Some(match self.next() {
            Some(told) => Do::Tell(told),
            None => self.hold(f),
        })
    }

    /// The next part of entry `n`'s file, from byte `from` on. Nothing if it
    /// is not as long as it has to be.
    fn part(&mut self, n: usize, from: usize, part: &[u64], now: u64) -> Option<()> {
        let length = self.plan.entries().get(n)?.file.named.length;
        let left = length.saturating_sub(from);
        if part.len() != left.div_ceil(8).min(MOST_PART) {
            return None;
        }
        let before = u64::try_from(from).ok()?;
        let loader = self.own.loader;
        let answer = loader.words(&self.k, Self::name(n), before, part, self.soon());
        let next = match answer {
            Ok(0) => Part::Memory,
            Ok(_) => Part::File(from.saturating_add(part.len().saturating_mul(8))),
            Err(not) => {
                self.wrong(
                    n,
                    match not {
                        NotStarted::NotAllowed => Wrong::File(NoFile::Changed),
                        NotStarted::Call(Error::Kernel(Status::TimedOut)) => Wrong::Unanswered,
                        _ => Wrong::Start,
                    },
                    now,
                );
                return Some(());
            }
        };
        if let Some(row) = self.rows.get_mut(n) {
            row.stage = Stage::Starting(next);
            if next == Part::Memory {
                row.due = now;
                row.waits = Waits::NOT;
            }
        }
        Some(())
    }

    /// Entry `n`'s file can't be had.
    fn no_file(&mut self, n: usize, not: NoFile, now: u64) {
        if not != NoFile::Later {
            return self.wrong(n, Wrong::File(not), now);
        }
        let later = now.saturating_add(self.millis(LATER));
        if let Some(row) = self.rows.get_mut(n) {
            row.waits.not_before = later;
            row.due = row.due.min(later);
        }
    }

    /// Whoever fetches was told what is wanted, and has said nothing for too
    /// long: it is ended, and the next one goes on.
    pub(crate) fn is_silent(&mut self, now: u64) {
        if self.fetch.until() > now {
            return;
        }
        if let Some(f) = self.plan.fetcher() {
            self.wrong(f, Wrong::Silent, now);
        }
    }

    /// What was said about a file, if this is that and nothing beside.
    pub(crate) fn of_file<'w>(label: u16, words: &'w [u64], caps: u8) -> Option<Said<'w>> {
        match (label, words, caps) {
            (PART, [_, ..], 0) => Some(Said::Part(words)),
            (NONE, [why], 0) => {
                let not = NoFile::from_raw(*why)?;
                NoFile::SAID.contains(&not).then_some(Said::NoFile(not))
            }
            _ => None,
        }
    }
}
