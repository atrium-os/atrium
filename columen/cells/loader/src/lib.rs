//! Columen's loader, the part that decides (design:
//! `docs/spec/columen-loader.md`).
//!
//! It is handed a program file and starts it as a new cell. It reads
//! what comes from outside, and it vouches for code; it has neither
//! time to give nor memory of a cell's but through that cell's
//! account.
//!
//! **What it holds of a cell hangs on two accounts** with the memory
//! manager: the cell's own, which everything of it is made from, and
//! one for the copy of its file, which is closed before the cell
//! runs. To end a cell is to close them. The kernel takes everything
//! made from them away then, the loader's own names for it too, so
//! there is no second list of what to undo, and a cell that is half
//! made ends as one that runs.
//!
//! **The file comes in messages**, and never through memory of the
//! asker's: that could be taken back while it is read, and the fault
//! would be the loader's.
//!
//! In its root CNode the loader has [`SLOTS_EACH`] slots for each
//! cell, all of them empty when there is no cell.
#![no_std]

pub mod calls;
pub mod client;
#[cfg(test)]
mod tests;

use calls::{
    ABOVE, AT_WORK, BEGIN, DONE, END, FAILED, FILE, GIVE, LIMIT, MOST_PART, NOT_ALLOWED, OPEN,
    REFUSED, RETIME, START, STATE, STEP,
};
use columen_abi::{
    Access, Error as Status, ObjectType, Rights, SlotAddr, Taking, Transfer, FOREVER, PAGE_SIZE,
};
use columen_elf::{self as elf, Use};
use columen_memory::client::{patiently, No, Opener};
use columen_memory::CHUNK_BITS;
use columen_place::making::{Making, Program, Ready, Shares, PARENT, ROOM};
use columen_place::{Image, Into, Piece};
use columen_rt::cap::{CNode, Cap, Endpoint, ExecGrant, Frame, Kernel, Reply, Sched, Ticket};
use columen_rt::ipc::{self, Heard, Incoming, Message, Served};
use columen_rt::memory::{Untypeds, BUSY_TRIES};
use columen_rt::record::{Entry, Given};
use columen_rt::sheets::{Paper, Sheets, SHEET};
use columen_rt::slots::Slots;
use columen_rt::window::Fill;
use columen_rt::{again, Error, Gate};
use columen_sha256::{Sha256, LENGTH};

/// The longest file, in bytes.
pub const MOST_FILE: u64 = 16 << 20;
/// The most chunks a program and what is beside it are made from.
pub const MOST_CHUNKS: usize = 16;
/// The most a start record names here.
pub const MOST_ENTRIES: usize = 16;
/// The slots a cell can have, as powers of two: with the largest, its
/// CNode is half a chunk.
pub const CELL_SLOT_BITS: core::ops::RangeInclusive<u64> = 4..=13;
/// The stacks there are, as powers of two of bytes.
pub const STACK_BITS: core::ops::RangeInclusive<u64> = 12..=16;

/// The slots for a cell's parts, as a power of two.
const PARTS_BITS: u8 = 10;
/// The words of the bitmap for them.
const PARTS_WORDS: usize = 16;
const _: () = assert!(PARTS_WORDS * 64 == 1 << PARTS_BITS);

/// The sheets of the longest file.
const MOST_SHEETS: usize = 256;
const _: () = assert!(MOST_SHEETS * SHEET == 16 << 20);
/// How many sheets, or a CNode for them, surely fit in a chunk: with
/// every object's header, the last does not.
const SHEETS_IN_CHUNK: usize = (1 << CHUNK_BITS) / SHEET - 1;
/// The most chunks a file's copy is in: its CNode is no larger than a
/// sheet.
const COPY_CHUNKS: usize = (MOST_SHEETS + 1).div_ceil(SHEETS_IN_CHUNK);

/// Where, among a cell's slots in the loader's root CNode, things are.
/// Its CNode.
const OWN: u32 = 0;
/// The CNode of its parts.
const PARTS: u32 = 1;
/// The CNode of its file's copy.
const COPY: u32 = 2;
/// A way to an account, on its way.
const WAY: u32 = 3;
/// The first chunk of its account.
const CHUNK: u32 = 4;
/// The chunks of its file's copy.
const COPY_CHUNK: u32 = 5;
/// How many slots there are for each cell.
pub const SLOTS_EACH: u32 = 16;
const _: () = assert!(COPY_CHUNKS == 9 && COPY_CHUNK + 9 <= SLOTS_EACH);
/// The first slot of a cell's CNode that is not its way to its parent.
const FIRST: u32 = PARENT + 1;

/// The machine whose programs it loads: the one it is built for. The file
/// of another has instructions that mean something else here.
pub const MACHINE: elf::Machine = if cfg!(target_arch = "aarch64") {
    elf::Machine::Aarch64
} else {
    elf::Machine::X86_64
};

/// How many capabilities a message to the loader has at most.
const LANDINGS: u32 = 2;
/// The bytes placed in one call, at most a frame more.
const PLACED_IN_CALL: u64 = 256 << 10;
/// What a call to the memory manager or a step of an end is counted
/// as.
const CALL_COST: u64 = 32 << 10;
/// The part of a file its headers have to be in.
const HEAD: usize = 4096;
/// The room there is to be for a piece of a program: the largest
/// frame a window writes.
pub const ROOM_FOR_PIECE: usize = 1 << columen_rt::window::WINDOW_BITS;

/// What the loader works with.
#[derive(Clone, Copy)]
pub struct Own<'a> {
    /// Its root CNode, to be read and written.
    pub root: Cap<CNode>,
    /// Its way to the memory manager.
    pub manager: Opener,
    /// A copy of the `ExecGrant`: it endorses, and no more.
    pub exec: Cap<ExecGrant>,
    /// The trap page every cell gets, to be read.
    pub trap_page: Cap<Frame>,
    /// Where it is asked.
    pub endpoint: Cap<Endpoint>,
    /// What holds the asker.
    pub reply: Cap<Reply>,
    /// Two empty slots of the root CNode, one after the other, for
    /// what comes with a message.
    pub landing: u32,
    /// The first of [`SLOTS_EACH`] empty slots for each cell.
    pub first: u32,
    /// The hashes of the files it starts.
    pub allowed: &'a [[u8; LENGTH]],
    /// The deadline of a call to the memory manager that is made now.
    pub until: &'a dyn Fn() -> u64,
}

/// How far a cell is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    /// There is no cell.
    Free,
    /// Its file is coming.
    Filling,
    /// Its file is there and allowed.
    Whole,
    /// Its program is being placed: segment, and the address.
    Placing(usize, u64),
    /// What is beside the program is next.
    Beside,
    /// The file's copy is on its way out.
    Clearing,
    /// It runs.
    Running,
    /// Something failed: it can be ended.
    Broken,
    /// It is being ended.
    Ending,
}

type Parts = Making<MOST_CHUNKS, PARTS_WORDS>;

/// A cell, or room for one.
pub struct Row {
    stage: Stage,
    asker: u64,
    name: u64,
    /// The accounts, or nought: the cell's and its file's copy's.
    account: u64,
    copy: u64,
    /// The chunks of its account that are to be in `making` before
    /// the program is placed, and those that are.
    needs: usize,
    chunks: usize,
    making: Option<Parts>,
    copy_memory: Untypeds<COPY_CHUNKS>,
    sheets: Option<Sheets>,
    /// The file's length and how much of it came.
    length: u64,
    have: u64,
    /// The hash it must have, which is on the list.
    wanted: [u8; LENGTH],
    hash: Sha256,
    program: Option<elf::Image>,
    stack_bits: u8,
    given: [Entry; MOST_ENTRIES],
    count: usize,
    /// The first slot of its CNode that is empty, and the end.
    next: u32,
    end: u32,
    /// Its time, and whether it is a reserve.
    time: Option<(Cap<Sched>, bool)>,
}

impl Row {
    /// Room for a cell.
    pub const EMPTY: Row = Row {
        stage: Stage::Free,
        asker: 0,
        name: 0,
        account: 0,
        copy: 0,
        needs: 0,
        chunks: 0,
        making: None,
        copy_memory: Untypeds::none(),
        sheets: None,
        length: 0,
        have: 0,
        wanted: [0; LENGTH],
        hash: Sha256::new(),
        program: None,
        stack_bits: 0,
        given: [(Given::Free, 0, 0); MOST_ENTRIES],
        count: 0,
        next: FIRST,
        end: FIRST,
        time: None,
    };

    /// Whether it can only be ended.
    fn failed(&self) -> bool {
        matches!(self.stage, Stage::Broken | Stage::Ending)
    }

    /// Whether one more thing can be given to it. Two entries are the
    /// loader's own: what is empty, and one for the way to the parent,
    /// which the record begins with.
    fn has_room(&self) -> bool {
        self.count < MOST_ENTRIES - 2 && self.next < self.end
    }

    /// Whether it was given something for this.
    fn has(&self, what: Given) -> bool {
        let given = self.given.get(..self.count).unwrap_or(&[]);
        given.iter().any(|(is, ..)| *is == what)
    }

    /// One more for the start record. Whether there was room.
    fn name(&mut self, entry: Entry) -> Option<()> {
        *self.given.get_mut(self.count)? = entry;
        self.count = self.count.saturating_add(1);
        Some(())
    }
}

/// Why something was not done.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Why {
    /// Not now, or never: nothing changed.
    Refused,
    /// [`LIMIT`].
    Limit,
    /// [`NOT_ALLOWED`].
    NotAllowed,
    /// [`FAILED`], with this.
    Failed(u64),
}

impl From<Error> for Why {
    fn from(e: Error) -> Why {
        Why::Failed(e.word())
    }
}

impl From<No> for Why {
    fn from(no: No) -> Why {
        match no {
            No::Limit => Why::Limit,
            No::Call(e) => e.into(),
            No::Failed(word) => Why::Failed(word),
            No::Later => Error::Spent(Status::Busy).into(),
            // It knows the loader's accounts, unless whoever is above
            // the loader ended one.
            No::Refused | No::Answer(_) => Error::Kernel(Status::PeerGone).into(),
        }
    }
}

/// What a message to the loader says.
#[derive(Clone, Debug)]
pub struct Request {
    /// Who asks.
    pub badge: u64,
    /// What.
    pub label: u16,
    /// How many words there are.
    pub count: usize,
    /// The words.
    pub words: [u64; WORDS],
    /// How many capabilities came with it, into the landing.
    pub caps: u8,
}

/// For how many cells the loader's program has room.
pub const CELLS: usize = 64;

/// The most words of a message.
pub const WORDS: usize = MOST_PART + 2;

/// What the loader answers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Answer {
    /// [`DONE`] or why not.
    pub label: u16,
    words: [u64; 3],
    count: usize,
    /// The CNode that a copy of goes with it, to be written to.
    way: Option<Cap<CNode>>,
}

impl Answer {
    fn of(done: Result<[u64; 3], Why>, count: usize) -> Answer {
        let (label, words, count) = match done {
            Ok(words) => (DONE, words, count),
            Err(Why::Refused) => (REFUSED, [0; 3], 0),
            Err(Why::Limit) => (LIMIT, [0; 3], 0),
            Err(Why::NotAllowed) => (NOT_ALLOWED, [0; 3], 0),
            Err(Why::Failed(word)) => (FAILED, [word, 0, 0], 1),
        };
        Answer {
            label,
            words,
            count,
            way: None,
        }
    }

    /// Its words.
    #[must_use]
    pub fn words(&self) -> &[u64] {
        self.words.get(..self.count).unwrap_or(&[])
    }

    /// The capability that goes with it, and how.
    #[must_use]
    pub fn gives(&self) -> Option<(SlotAddr, Transfer)> {
        let copy = Transfer::Copy(Rights::WRITE);
        self.way.map(|way| (way.slot(), copy))
    }
}

/// The loader.
pub struct Loader<'a, G: Gate, W: Fill + Paper> {
    k: Kernel<'a, G>,
    own: Own<'a>,
    window: W,
    rows: &'a mut [Row],
    piece: &'a mut [u8; ROOM_FOR_PIECE],
    /// How many of the landing slots may be full.
    landed: u32,
}

impl<'a, G: Gate, W: Fill + Paper> Loader<'a, G, W> {
    /// One that has started nothing.
    pub fn over(
        k: Kernel<'a, G>,
        own: Own<'a>,
        window: W,
        rows: &'a mut [Row],
        piece: &'a mut [u8; ROOM_FOR_PIECE],
    ) -> Self {
        Loader {
            k,
            own,
            window,
            rows,
            piece,
            landed: 0,
        }
    }

    /// Do what is asked.
    pub fn handle(&mut self, request: &Request) -> Answer {
        self.landed = self.landed.max(u32::from(request.caps));
        let answer = self.decide(request);
        if self.landed != 0 {
            // It was not asked for, or not used.
            let _ = self.empty_landing();
        }
        answer
    }

    /// Delete what is still in the landing.
    ///
    /// # Errors
    /// The kernel's: a later message brings nothing until it is done.
    fn empty_landing(&mut self) -> Result<(), Error> {
        let (k, own) = (self.k, self.own);
        for n in 0..LANDINGS {
            let slot = own.landing.saturating_add(n);
            again(
                BUSY_TRIES,
                || own.root.delete(&k, slot),
                || ipc::yield_now(&k),
            )?;
        }
        self.landed = 0;
        Ok(())
    }

    fn decide(&mut self, request: &Request) -> Answer {
        let asker = request.badge;
        let refused = Answer::of(Err(Why::Refused), 0);
        let words = request.words.get(..request.count).unwrap_or(&[]);
        if asker == 0 {
            return refused;
        }
        self.tidy(asker, words.first().copied());
        if (request.label, words) == (STATE, &[]) {
            let free = |r: &&Row| r.stage == Stage::Free;
            let of = |r: &&Row| !free(r) && r.asker == asker;
            let count = |n: usize| u64::try_from(n).unwrap_or(0);
            let theirs = count(self.rows.iter().filter(of).count());
            let more = count(self.rows.iter().filter(free).count());
            let half = |r: &&Row| of(r) && r.failed();
            let half = count(self.rows.iter().filter(half).count());
            return Answer::of(Ok([theirs, more, half]), 3);
        }
        if let (OPEN, ABOVE) = (request.label, asker) {
            return self.open(words);
        }
        let Some((name, rest)) = words.split_first() else {
            return refused;
        };
        let theirs = |r: &Row| r.stage != Stage::Free && (r.asker, r.name) == (asker, *name);
        let row = self.rows.iter().position(theirs);
        if request.label == BEGIN {
            let free = self.rows.iter().position(|r| r.stage == Stage::Free);
            return match (row, free, rest) {
                (None, Some(n), [length, limit, slot_bits, stack_bits, account, a, b, c, d]) => {
                    let asked = [*length, *limit, *slot_bits, *stack_bits, *account];
                    let wanted = hash_of([*a, *b, *c, *d]);
                    if !self.own.allowed.contains(&wanted) {
                        return Answer::of(Err(Why::NotAllowed), 0);
                    }
                    let mut answer = self.on(n, 0, |own, at, row| {
                        own.begin(at, row, (asker, *name), asked, wanted)
                            .map(|()| 0)
                    });
                    if let (DONE, Some(row)) = (answer.label, self.rows.get(n)) {
                        answer.words = [row.account, row.copy, 0];
                        answer.count = 2;
                    }
                    answer
                }
                _ => refused,
            };
        }
        let Some(n) = row else {
            return match (request.label, rest) {
                (END, []) => Answer::of(Ok([0; 3]), 1),
                _ => refused,
            };
        };
        match (request.label, rest) {
            (FILE, [before, part @ ..]) => {
                self.on(n, 1, |own, _, row| own.file(row, *before, part))
            }
            (GIVE, [what, number]) => self.on(n, 0, |own, at, row| {
                own.give(at, row, *what, *number, request.caps).map(|()| 0)
            }),
            (START, [reserve @ 0..=1]) => self.on(n, 1, |own, at, row| {
                own.start(at, row, *reserve == 1, request.caps)
            }),
            (STEP, []) => self.on(n, 1, |own, at, row| own.step(at, row)),
            (END, []) => self.on(n, 1, |own, _, row| own.end(row)),
            (AT_WORK, []) => {
                let mut at_work = [0; 3];
                let mut answer = self.on(n, 0, |own, _, row| {
                    let making = row.making.as_ref().ok_or(Why::Refused)?;
                    if row.stage != Stage::Running {
                        return Err(Why::Refused);
                    }
                    let says = making.thread.read_faults(&own.k)?;
                    at_work = [says.called_by, says.works_for, u64::from(says.answered)];
                    Ok(0)
                });
                if answer.label == DONE {
                    answer.words = at_work;
                    answer.count = 3;
                }
                answer
            }
            (RETIME, reserve @ ([] | [0..=1])) => self.on(n, 0, |own, at, row| {
                let reserve = reserve.first().map(|reserve| *reserve == 1);
                own.retime(at, row, reserve, request.caps).map(|()| 0)
            }),
            _ => refused,
        }
    }

    /// [`OPEN`]. The file is the one that was hashed here and that the cell
    /// is made of: nobody else ever had a way to that copy.
    fn open(&mut self, words: &[u64]) -> Answer {
        let refused = Answer::of(Err(Why::Refused), 0);
        let [asker, name, account, what, hash @ ..] = words else {
            return refused;
        };
        let theirs = |r: &Row| {
            let is = (r.asker, r.name, r.account) == (*asker, *name, *account);
            is && r.stage == Stage::Whole
        };
        let what = u32::try_from(*what).ok().and_then(Given::from_raw);
        let (Some(n), Some(what)) = (self.rows.iter().position(theirs), what) else {
            return refused;
        };
        let mut way = None;
        let mut answer = self.on(n, 1, |_, at, row| {
            let is = row.hash.clone().done();
            let is = is.as_chunks::<8>().0.iter().map(|w| u64::from_le_bytes(*w));
            if !is.eq(hash.iter().copied()) {
                return Err(Why::Refused);
            }
            way = Some(Cap::at(SlotAddr::root(at.saturating_add(OWN))));
            let given = row.given.get(..row.count).unwrap_or(&[]);
            if let Some((_, slot, _)) = given.iter().find(|(is, ..)| *is == what) {
                return Ok(u64::from(*slot));
            }
            if !row.has_room() {
                return Err(Why::Refused);
            }
            let slot = row.next;
            row.name((what, slot, 0)).ok_or(Why::Refused)?;
            row.next = row.next.saturating_add(1);
            Ok(u64::from(slot))
        });
        answer.way = way.filter(|_| answer.label == DONE);
        answer
    }

    /// One step of the end of a cell of the asker's that failed, on
    /// the asker's time, unless it is the one `named`. So whoever had
    /// its time taken in the middle of a call, and does not know what
    /// came of it, has nothing left over once it has gone on for a
    /// while.
    fn tidy(&mut self, asker: u64, named: Option<u64>) {
        let half = |r: &Row| r.failed() && r.asker == asker && Some(r.name) != named;
        if let Some(n) = self.rows.iter().position(half) {
            // What fails is as it was: the next call tries again.
            let _ = self.on(n, 1, |own, _, row| own.end(row));
        }
    }

    /// Do something to row `n`. What fails leaves a cell that can only
    /// be ended, unless it runs already.
    fn on(
        &mut self,
        n: usize,
        words: usize,
        what: impl FnOnce(&mut Work<'_, 'a, G, W>, u32, &mut Row) -> Result<u64, Why>,
    ) -> Answer {
        let at = u32::try_from(n)
            .ok()
            .and_then(|n| n.checked_mul(SLOTS_EACH)?.checked_add(self.own.first));
        let (Some(at), Some(row)) = (at, self.rows.get_mut(n)) else {
            return Answer::of(Err(Why::Refused), 0);
        };
        let mut work = Work {
            k: self.k,
            own: &self.own,
            window: &mut self.window,
            piece: self.piece,
        };
        let done = what(&mut work, at, row);
        if !matches!(done, Ok(_) | Err(Why::Refused))
            && !matches!(row.stage, Stage::Ending | Stage::Running)
        {
            row.stage = Stage::Broken;
        }
        Answer::of(done.map(|left| [left, 0, 0]), words)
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
            endpoint,
            reply,
            landing,
            ..
        } = self.own;
        let buffer = k.buffer.ok_or(Error::NoBuffer)?;
        let into = [landing, landing.saturating_add(1)].map(SlotAddr::root);
        match TAKEN.filter(|_| self.landed == 0) {
            Some(taking) => buffer.take_into(&into, taking)?,
            None => buffer.take_into(&[], Taking::new(0, false, false, 0).ok_or(Error::NoSlot)?)?,
        }
        let served: Served = match answer {
            None => ipc::recv(&k, endpoint, reply, FOREVER),
            Some(answer) => {
                let gives = answer.gives();
                let message = Message {
                    label: answer.label,
                    words: answer.words(),
                    caps: gives.as_slice(),
                };
                // Whether a way into a cell arrived is for who asked for
                // it to know: a copy, it leaves nothing here.
                ipc::reply_recv(&k, reply, endpoint, &message, FOREVER)?
            }
        };
        match served.heard? {
            Heard::Message(message) => Ok(Some(request(&k, &message))),
            // Its endpoint is nobody's for faults and its thread
            // listens to no notification.
            Heard::Fault(_) | Heard::Notified(_) => Ok(None),
        }
    }
}

/// How often the server's own receive may fail, one time after the
/// other, before that is its end.
const SERVE_TRIES: u32 = 10_000;

/// What the loader takes from an asker: two capabilities at most, of
/// kinds that are deleted in one step whatever is made of them, and
/// none that anything could hang under.
const TAKEN: Option<Taking> = Taking::new(
    2,
    true,
    false,
    1 << ObjectType::Endpoint.raw()
        | 1 << ObjectType::Notification.raw()
        | 1 << ObjectType::Frame.raw()
        | 1 << ObjectType::SchedContext.raw(),
);
const _: () = assert!(TAKEN.is_some() && LANDINGS == 2);

/// The hash that these words are, the first byte the lowest.
fn hash_of(words: [u64; 4]) -> [u8; LENGTH] {
    let mut hash = [0; LENGTH];
    for (to, word) in hash.as_chunks_mut::<8>().0.iter_mut().zip(words) {
        *to = word.to_le_bytes();
    }
    hash
}

/// The request a message is, out of the buffer: what is said to the
/// memory manager next writes over it there.
fn request<G: Gate>(k: &Kernel<'_, G>, message: &Incoming) -> Request {
    let mut words = [0u64; WORDS];
    let count = usize::from(message.words).min(WORDS);
    for (n, word) in words.iter_mut().enumerate().take(count) {
        *word = message.word(k, n).unwrap_or(0);
    }
    Request {
        badge: message.badge,
        label: message.label,
        count,
        words,
        caps: message.caps,
    }
}

/// How a cell gets its trap page and its tickets: in the CNode of its
/// parts, so that they go with it.
struct FromParts {
    exec: Cap<ExecGrant>,
    parts: Cap<CNode>,
}

impl<G: Gate> Shares<G> for FromParts {
    fn share<const S: usize>(
        &mut self,
        k: &Kernel<'_, G>,
        parts: &mut Slots<S>,
        frame: Cap<Frame>,
    ) -> Result<Cap<Frame>, Error> {
        let (index, slot) = parts.take().ok_or(Error::NoSlot)?;
        self.parts.copy(k, frame.slot(), index, Rights::READ)?;
        Ok(Cap::at(slot))
    }

    fn vouch<const S: usize>(
        &mut self,
        k: &Kernel<'_, G>,
        parts: &mut Slots<S>,
        frame: Cap<Frame>,
    ) -> Result<Ticket, Error> {
        let (_, slot) = parts.take().ok_or(Error::NoSlot)?;
        self.exec.endorse(k, frame, slot)
    }
}

/// The loader but for its rows: what works on one of them.
struct Work<'w, 'a, G: Gate, W: Fill + Paper> {
    k: Kernel<'a, G>,
    own: &'w Own<'a>,
    window: &'w mut W,
    piece: &'w mut [u8; ROOM_FOR_PIECE],
}

impl<G: Gate, W: Fill + Paper> Work<'_, '_, G, W> {
    /// A chunk of account `account` into the empty slot `into`.
    fn chunk(&self, account: u64, into: SlotAddr) -> Result<u8, Why> {
        let (k, own) = (&self.k, self.own);
        let bits = patiently(k, || own.manager.allow(k, account, into, (own.until)()))?;
        u8::try_from(bits).map_err(|_| Error::BadAnswer(bits).into())
    }

    /// An account of at most `limit` chunks, its way in the slot
    /// `way`.
    fn account(&self, limit: u64, way: u32) -> Result<u64, Why> {
        let (k, own) = (&self.k, self.own);
        let into = SlotAddr::root(way);
        let open = || own.manager.open(k, limit, into, (own.until)());
        Ok(patiently(k, open)?)
    }

    fn begin(
        &mut self,
        at: u32,
        row: &mut Row,
        (asker, name): (u64, u64),
        [length, limit, slot_bits, stack_bits, account]: [u64; 5],
        wanted: [u8; LENGTH],
    ) -> Result<(), Why> {
        if length == 0
            || length > MOST_FILE
            || limit == 0
            || !CELL_SLOT_BITS.contains(&slot_bits)
            || !STACK_BITS.contains(&stack_bits)
            || account > 1
        {
            return Err(Why::Refused);
        }
        let small = |n: u64| u8::try_from(n).map_err(|_| Why::Refused);
        let (slot_bits, stack_bits) = (small(slot_bits)?, small(stack_bits)?);
        *row = Row {
            // Until all of it is there.
            stage: Stage::Broken,
            asker,
            name,
            length,
            wanted,
            stack_bits,
            end: 1u32.checked_shl(u32::from(slot_bits)).ok_or(Why::Refused)?,
            ..Row::EMPTY
        };
        let (k, own) = (self.k, self.own);
        let slot = |n: u32| at.saturating_add(n);
        let way = slot(WAY);

        row.account = self.account(limit, way)?;
        let mut memory = Untypeds::none();
        let first = SlotAddr::root(slot(CHUNK));
        let bits = self.chunk(row.account, first)?;
        memory.add(Cap::at(first), bits);
        row.chunks = 1;
        let parts = (slot(PARTS), PARTS_BITS);
        let making = Making::begin(&k, memory, parts, (slot(OWN), slot_bits))?;
        if account == 1 {
            let space = making.space.cap();
            own.manager.space(&k, row.account, space, (own.until)())?;
            making.cnode.move_in(&k, SlotAddr::root(way), row.next)?;
            row.name((Given::Account, row.next, 0))
                .ok_or(Error::NoSlot)?;
            row.next = row.next.saturating_add(1);
        } else {
            self.drop_way(way)?;
        }
        row.making = Some(making);

        // The copy of the file, in an account beside it.
        let length = usize::try_from(length).map_err(|_| Why::Refused)?;
        let sheets = length.div_ceil(SHEET).saturating_add(1);
        let chunks = sheets.div_ceil(SHEETS_IN_CHUNK);
        let limit = u64::try_from(chunks).map_err(|_| Why::Refused)?;
        // The way to it stays where it is, and goes with it.
        row.copy = self.account(limit, way)?;
        for (_, n) in (0..chunks).zip(COPY_CHUNK..) {
            let into = SlotAddr::root(slot(n));
            let bits = self.chunk(row.copy, into)?;
            if !row.copy_memory.add(Cap::at(into), bits) {
                return Err(Error::NoSlot.into());
            }
        }
        let bits = sheets.next_power_of_two().trailing_zeros();
        let bits = u8::try_from(bits).map_err(|_| Error::NoSlot)?;
        let sheets = Sheets::begin(&k, &row.copy_memory, slot(COPY), bits)?;
        row.sheets = Some(sheets);
        row.stage = Stage::Filling;
        Ok(())
    }

    /// The way to an account that nobody is to have.
    fn drop_way(&self, way: u32) -> Result<(), Error> {
        let (k, root) = (&self.k, self.own.root);
        again(BUSY_TRIES, || root.delete(k, way), || ipc::yield_now(k))
    }

    fn file(&mut self, row: &mut Row, before: u64, part: &[u64]) -> Result<u64, Why> {
        let left = row.length.saturating_sub(row.have);
        let words = u64::try_from(part.len()).map_err(|_| Why::Refused)?;
        if row.stage != Stage::Filling
            || before != row.have
            || words == 0
            || words > left.div_ceil(8)
        {
            return Err(Why::Refused);
        }
        let sheets = row.sheets.as_mut().ok_or(Why::Refused)?;
        let mut bytes = [0u8; WORDS * 8];
        for (to, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(part) {
            *to = word.to_le_bytes();
        }
        let here = words.saturating_mul(8).min(left);
        let count = usize::try_from(here).map_err(|_| Why::Refused)?;
        let bytes = bytes.get(..count).ok_or(Why::Refused)?;
        let have = row.have.saturating_add(here);
        // One more at most: a part is shorter than a sheet.
        if u64::try_from(sheets.bytes()).map_err(|_| Why::Refused)? < have {
            sheets.add(&self.k, &row.copy_memory)?;
        }
        self.window.write(sheets, row.have, bytes)?;
        row.hash.take(bytes);
        row.have = have;
        if row.have == row.length {
            self.look_up(row)?;
        }
        Ok(row.length.saturating_sub(row.have))
    }

    /// The file is there: whether it is the one that was named, and what
    /// it is. That it is on the list was seen before the first of it.
    fn look_up(&mut self, row: &mut Row) -> Result<(), Why> {
        if row.hash.clone().done() != row.wanted {
            return Err(Why::NotAllowed);
        }
        let sheets = row.sheets.as_ref().ok_or(Why::Refused)?;
        let length = usize::try_from(row.length).map_err(|_| Why::Refused)?;
        let mut head = [0u8; HEAD];
        let there = head.get_mut(..length.min(HEAD)).ok_or(Why::Refused)?;
        self.window.read(sheets, 0, there)?;
        let file = Head {
            bytes: there,
            length,
        };
        let (low, high) = ROOM;
        let program =
            elf::Image::read_for(MACHINE, &file, low, high).map_err(|_| Why::NotAllowed)?;
        let slots = 128u64
            .checked_mul(u64::from(row.end))
            .ok_or(Why::NotAllowed)?;
        let needs = Needs::of(&program, slots, row.stack_bits, MOST_CHUNKS).ok_or(Why::Limit)?;
        row.needs = needs.chunks;
        row.program = Some(program);
        row.stage = Stage::Whole;
        Ok(())
    }

    fn give(
        &mut self,
        at: u32,
        row: &mut Row,
        what: u64,
        number: u64,
        caps: u8,
    ) -> Result<(), Why> {
        let what = u32::try_from(what).ok().and_then(Given::from_raw);
        let what = what.ok_or(Why::Refused)?;
        if !matches!(row.stage, Stage::Filling | Stage::Whole) || !row.has_room() {
            return Err(Why::Refused);
        }
        let own: Cap<CNode> = Cap::at(SlotAddr::root(at.saturating_add(OWN)));
        let number = match (what, caps) {
            (Given::Serves | Given::Service | Given::Shared | Given::Rings, 1) => {
                let landing = SlotAddr::root(self.own.landing);
                own.move_in(&self.k, landing, row.next)?;
                number
            }
            (Given::Listens, 1) if !row.has(Given::Listens) => {
                let making = row.making.as_ref().ok_or(Why::Refused)?;
                let landing = SlotAddr::root(self.own.landing);
                let thread = making.thread;
                thread.bind_notification(&self.k, Some(Cap::at(landing)))?;
                own.move_in(&self.k, landing, row.next)?;
                number
            }
            (Given::Memory, 0) => {
                let into = SlotAddr::within(at.saturating_add(OWN), row.next);
                u64::from(self.chunk(row.account, into.ok_or(Error::NoSlot)?)?)
            }
            // One of the two maps there, and not both.
            (Given::Space, 0) if !row.has(Given::Account) && !row.has(Given::Space) => {
                let making = row.making.as_ref().ok_or(Why::Refused)?;
                let change = Rights::READ.union(Rights::WRITE);
                own.copy(&self.k, making.space.cap().slot(), row.next, change)?;
                0
            }
            // Its slot stays empty.
            (Given::Secret, 0) => number,
            _ => return Err(Why::Refused),
        };
        row.name((what, row.next, number)).ok_or(Error::NoSlot)?;
        row.next = row.next.saturating_add(1);
        Ok(())
    }

    fn start(&mut self, at: u32, row: &mut Row, reserve: bool, caps: u8) -> Result<u64, Why> {
        if row.stage != Stage::Whole || u32::from(caps) != LANDINGS {
            return Err(Why::Refused);
        }
        let (k, landing) = (self.k, self.own.landing);
        let making = row.making.as_mut().ok_or(Why::Refused)?;
        let parts: Cap<CNode> = Cap::at(SlotAddr::root(at.saturating_add(PARTS)));
        let (index, slot) = making.slots.take().ok_or(Error::NoSlot)?;
        parts.move_in(&k, SlotAddr::root(landing), index)?;
        row.time = Some((Cap::at(slot), reserve));
        let parent = SlotAddr::root(landing.saturating_add(1));
        making.cnode.move_in(&k, parent, PARENT)?;
        if row.next < row.end {
            row.name((Given::Free, row.next, u64::from(row.end)))
                .ok_or(Error::NoSlot)?;
        }
        row.stage = Stage::Placing(0, 0);
        Ok(left(row))
    }

    /// Other time for a cell that runs. What it had may be gone, and
    /// where this fails it may have none: it can be made again. A reserve
    /// goes beside a time of its own that it runs on, which whoever gave
    /// it ends.
    fn retime(
        &mut self,
        at: u32,
        row: &mut Row,
        reserve: Option<bool>,
        caps: u8,
    ) -> Result<(), Why> {
        if row.stage != Stage::Running || caps != 1 {
            return Err(Why::Refused);
        }
        let k = &self.k;
        let (sched, was) = row.time.ok_or(Why::Refused)?;
        let reserve = reserve.unwrap_or(was);
        let thread = row.making.as_ref().ok_or(Why::Refused)?.thread;
        let beside = reserve && !was;
        match if beside { Ok(()) } else { sched.unbind(k) } {
            // Whoever gave it took it back, or it was moved on.
            Ok(()) | Err(Error::Kernel(Status::EmptySlot | Status::NotMapped)) => {}
            Err(e) => return Err(e.into()),
        }
        let parts: Cap<CNode> = Cap::at(SlotAddr::root(at.saturating_add(PARTS)));
        let index = sched.slot().index();
        again(BUSY_TRIES, || parts.delete(k, index), || ipc::yield_now(k))?;
        parts.move_in(k, SlotAddr::root(self.own.landing), index)?;
        row.time = Some((sched, reserve));
        if reserve {
            thread.set_reserve(k, sched)?;
        } else {
            thread.bind_sched(k, sched)?;
        }
        Ok(())
    }

    fn step(&mut self, at: u32, row: &mut Row) -> Result<u64, Why> {
        let mut cost = 0u64;
        while cost < PLACED_IN_CALL {
            cost = cost.saturating_add(match row.stage {
                Stage::Running => break,
                Stage::Placing(..) if row.chunks < row.needs => self.more(row)?,
                Stage::Placing(segment, from) => self.place(at, row, segment, from)?,
                Stage::Beside => self.beside(at, row)?,
                Stage::Clearing => self.clear(row)?,
                _ => return Err(Why::Refused),
            });
        }
        Ok(left(row))
    }

    /// One more chunk to make the cell from.
    fn more(&mut self, row: &mut Row) -> Result<u64, Why> {
        let making = row.making.as_mut().ok_or(Why::Refused)?;
        let (_, slot) = making.slots.take().ok_or(Error::NoSlot)?;
        let bits = self.chunk(row.account, slot)?;
        if !making.memory.add(Cap::at(slot), bits) {
            return Err(Error::NoSlot.into());
        }
        row.chunks = row.chunks.saturating_add(1);
        Ok(CALL_COST)
    }

    /// One more frame of the program.
    fn place(&mut self, at: u32, row: &mut Row, n: usize, from: u64) -> Result<u64, Why> {
        let bad = Error::Kernel(Status::BadArgument);
        let making = row.making.as_mut().ok_or(Why::Refused)?;
        let program = row.program.as_ref().ok_or(Why::Refused)?;
        let sheets = row.sheets.as_ref().ok_or(Why::Refused)?;
        let Some(segment) = program.segments().nth(n) else {
            row.stage = Stage::Beside;
            return Ok(0);
        };
        let from = from.max(segment.at);
        let end = segment.pages().saturating_mul(PAGE_SIZE);
        let end = segment.at.checked_add(end).ok_or(bad)?;
        let Some(piece) = Piece::next(from, end, access(segment.to)) else {
            row.stage = Stage::Placing(n.saturating_add(1), 0);
            return Ok(0);
        };
        // The part of the file that goes there, if any.
        let filled = u64::try_from(segment.filled).map_err(|_| bad)?;
        let skip = from.saturating_sub(segment.at);
        let count = filled.saturating_sub(skip).min(piece.length());
        let count = usize::try_from(count).map_err(|_| bad)?;
        let offset = u64::try_from(segment.offset).map_err(|_| bad)?;
        let offset = offset.checked_add(skip).ok_or(bad)?;
        let bytes = self.piece.get_mut(..count).ok_or(bad)?;
        if !bytes.is_empty() {
            self.window.read(sheets, offset, bytes)?;
        }
        let mut shares = FromParts {
            exec: self.own.exec,
            parts: Cap::at(SlotAddr::root(at.saturating_add(PARTS))),
        };
        let mut into = Into {
            memory: &making.memory,
            slots: &mut making.slots,
            space: &mut making.space,
        };
        let k = &self.k;
        piece.put(k, bytes, &mut into, self.window, |slots, frame| {
            shares.vouch(k, slots, frame)
        })?;
        row.stage = Stage::Placing(n, from.saturating_add(piece.length()));
        Ok(piece.length())
    }

    /// The start record, what is beside the program, and the thread,
    /// which does not run yet.
    fn beside(&mut self, at: u32, row: &mut Row) -> Result<u64, Why> {
        let making = row.making.as_mut().ok_or(Why::Refused)?;
        let entry = row.program.as_ref().ok_or(Why::Refused)?.entry;
        let (sched, reserve) = row.time.ok_or(Why::Refused)?;
        // Every segment is there already.
        let image = Image {
            entry,
            segments: &[],
        };
        let program = Program {
            image: &image,
            stack_bits: row.stack_bits,
            number: row.name,
            given: row.given.get(..row.count).ok_or(Why::Refused)?,
        };
        let mut shares = FromParts {
            exec: self.own.exec,
            parts: Cap::at(SlotAddr::root(at.saturating_add(PARTS))),
        };
        let k = &self.k;
        making.images(k, &mut shares, self.window, &program)?;
        let ready: Ready = making.beside(k, &mut shares, self.own.trap_page, &program)?;
        making.thread(k, &ready, sched, reserve)?;
        row.stage = Stage::Clearing;
        Ok(PLACED_IN_CALL / 2)
    }

    /// Give the memory of the file's copy back, and then let the cell
    /// run: whatever fails, fails before.
    fn clear(&mut self, row: &mut Row) -> Result<u64, Why> {
        if row.copy != 0 {
            row.sheets = None;
            self.close(&mut row.copy)?;
            return Ok(CALL_COST);
        }
        let making = row.making.as_ref().ok_or(Why::Refused)?;
        making.thread.resume(&self.k)?;
        row.stage = Stage::Running;
        Ok(0)
    }

    /// One step of closing an account, which is nought when it is
    /// closed. How many steps are left at least.
    fn close(&self, account: &mut u64) -> Result<u64, Why> {
        let own = self.own;
        let left = match own.manager.close(&self.k, *account, (own.until)()) {
            Ok(left) => left,
            // Whoever is above the loader closed it.
            Err(No::Refused) => 0,
            Err(No::Later) => 1,
            Err(no) => return Err(no.into()),
        };
        if left == 0 {
            *account = 0;
        }
        Ok(left)
    }

    /// Some steps of the cell's end.
    fn end(&mut self, row: &mut Row) -> Result<u64, Why> {
        row.stage = Stage::Ending;
        let mut left = 0;
        let mut cost = 0u64;
        while cost < PLACED_IN_CALL {
            // The cell's first: it runs until then.
            left = if row.account != 0 {
                self.close(&mut row.account)?.saturating_add(1)
            } else if row.copy != 0 {
                self.close(&mut row.copy)?.saturating_add(1)
            } else {
                *row = Row::EMPTY;
                return Ok(0);
            };
            cost = cost.saturating_add(CALL_COST);
        }
        Ok(left)
    }
}

/// How much there is to do at least before the cell runs, in pages to
/// place and calls to make.
fn left(row: &Row) -> u64 {
    let pages = |from: usize| {
        let segments = row.program.iter().flat_map(elf::Image::segments);
        let pages = segments.skip(from).map(|s| s.pages());
        pages.fold(0u64, u64::saturating_add)
    };
    let chunks = u64::try_from(row.needs.saturating_sub(row.chunks)).unwrap_or(0);
    match row.stage {
        Stage::Placing(n, _) => pages(n.saturating_add(1))
            .saturating_add(chunks)
            .saturating_add(2),
        Stage::Running => 0,
        Stage::Beside => 2,
        _ => 1,
    }
}

/// What may be done with a segment, as the kernel has it.
const fn access(to: Use) -> Access {
    match to {
        Use::Read => Access::Read,
        Use::Write => Access::Write,
        Use::Run => Access::Exec,
    }
}

/// A file of which only the first [`HEAD`] bytes are at hand: its
/// headers have to be there.
struct Head<'a> {
    bytes: &'a [u8],
    length: usize,
}

impl elf::File for Head<'_> {
    fn bytes(&self) -> usize {
        self.length
    }
    fn read(&self, at: usize, into: &mut [u8]) -> Option<()> {
        self.bytes.read(at, into)
    }
}

/// What a program takes when it is placed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Needs {
    /// Chunks, all that is made at the beginning included.
    chunks: usize,
}

impl Needs {
    /// For this program in a cell with a CNode of `cnode` bytes and a
    /// stack of `2^stack_bits`. Nothing if that is more than `most`
    /// chunks, or more parts than there are slots for.
    fn of(program: &elf::Image, cnode: u64, stack_bits: u8, most: usize) -> Option<Needs> {
        const LARGEST: u64 = 1 << columen_rt::window::WINDOW_BITS;
        // Everything of a small size that is made for a cell of any
        // kind, its thread, tables and record among them; the CNode of
        // its parts; its stack, to be at a multiple of its size.
        const REST: u64 = LARGEST + (128 << PARTS_BITS);
        /// The bytes of a page table, and of the gap that it can leave
        /// before the frame behind it.
        const TABLE: u64 = (1 << 13) + LARGEST;
        let mut bytes = cnode.checked_add(REST)?;
        bytes = bytes.checked_add(2u64.checked_shl(u32::from(stack_bits))?)?;
        // What the kernel, the sched context, the trap page, record
        // and buffer take, and the tables for them.
        let mut slots = 32u64;
        for segment in program.segments() {
            let size = segment.pages().checked_mul(PAGE_SIZE)?;
            // At its start frames grow to the largest, each at a
            // multiple of its size, and at its end they shrink.
            bytes = bytes.checked_add(size)?.checked_add(2 * LARGEST)?;
            let tables = size.div_ceil(1 << 21).checked_add(1)?;
            bytes = bytes.checked_add(tables.checked_mul(TABLE)?)?;
            let frames = size.div_ceil(LARGEST).checked_add(8)?;
            // A ticket for each frame of code.
            let each = if segment.to == Use::Run { 2 } else { 1 };
            slots = slots
                .checked_add(tables)?
                .checked_add(frames.checked_mul(each)?)?;
        }
        // The end of a chunk goes to what the kernel keeps of each
        // object, and what does not fit any more.
        const HEADERS: u64 = 64 << 9;
        const USED: u64 = (1 << CHUNK_BITS) - 2 * LARGEST - HEADERS;
        let chunks = usize::try_from(bytes.div_ceil(USED)).ok()?;
        slots = slots.checked_add(u64::try_from(chunks).ok()?)?;
        (chunks <= most && slots < 1 << PARTS_BITS).then_some(Needs { chunks })
    }
}
