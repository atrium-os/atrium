//! The loader with the real memory manager behind it, both over the
//! small kernel (`columen-small`). Askers ask at random, some of it
//! nonsense; every trap is made to fail once; and what runs in the end
//! is held against the file, byte for byte and slot for slot.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]
extern crate std;

use super::*;
use columen_abi::boot::{Info, Memory};
use columen_abi::{buffer as at, MessageInfo, Method};
use columen_memory as memory;
use columen_memory::calls::OPENER;
use columen_place::making::{STACK, TRAP_PAGE};
use columen_rt::buffer::{Buffer, WORDS as BUFFER_WORDS};
use columen_rt::record::Record;
use columen_rt::start::WINDOW_AT;
use columen_rt::start::{shared_number, Shared as Region, With};
use columen_small::*;
use core::sync::atomic::{AtomicU64, Ordering};
use std::boxed::Box;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::vec;
use std::vec::Vec;

type Bytes = Rc<RefCell<BTreeMap<Id, Vec<u8>>>>;

/// The window: what is written is kept by the frame it went to.
struct Page {
    gate: &'static Small,
    bytes: Bytes,
}

impl Page {
    fn of(&self, frame: Cap<Frame>) -> Id {
        let at = self.gate.resolve(frame.slot().raw()).unwrap();
        let id = self.gate.cap(at).unwrap().object;
        let objects = self.gate.objects.borrow();
        assert!(objects[&id].mappings.is_empty() && !objects[&id].sealed);
        id
    }

    fn pieces(sheets: &Sheets, at: u64, length: usize) -> impl Iterator<Item = (usize, usize)> {
        assert!(at as usize + length <= sheets.bytes(), "beyond the sheets");
        (at as usize..at as usize + length).map(|n| (n / SHEET, n % SHEET))
    }
}

impl Fill for Page {
    fn frame<const N: usize, const S: usize>(
        &mut self,
        memory: &Untypeds<N>,
        slots: &mut Slots<S>,
        bits: u8,
        bytes: &[u8],
    ) -> Result<Cap<Frame>, Error> {
        let frame = memory.make(&Kernel::new(self.gate), slots, bits)?;
        let mut all = bytes.to_vec();
        assert!(all.len() <= 1 << bits);
        all.resize(1 << bits, 0);
        self.bytes.borrow_mut().insert(self.of(frame), all);
        Ok(frame)
    }
}

impl Paper for Page {
    fn write(&mut self, sheets: &Sheets, at: u64, bytes: &[u8]) -> Result<(), Error> {
        for ((n, within), byte) in Page::pieces(sheets, at, bytes.len()).zip(bytes) {
            let id = self.of(sheets.frame_on_a_host(n).unwrap());
            let mut all = self.bytes.borrow_mut();
            all.entry(id).or_insert_with(|| vec![0; SHEET])[within] = *byte;
        }
        Ok(())
    }

    fn read(&mut self, sheets: &Sheets, at: u64, into: &mut [u8]) -> Result<(), Error> {
        let length = into.len();
        for ((n, within), byte) in Page::pieces(sheets, at, length).zip(into) {
            let id = self.of(sheets.frame_on_a_host(n).unwrap());
            *byte = self.bytes.borrow()[&id][within];
        }
        Ok(())
    }
}

// ---- files --------------------------------------------------------------

/// Flags, address, bytes in the file, bytes in memory.
type Part = (u32, u64, usize, u64);

const CODE: u32 = 5;
const CONSTANT: u32 = 4;
const DATA: u32 = 6;

/// A file with these segments, and bytes with no pattern in them.
fn file(parts: &[Part]) -> Vec<u8> {
    let mut f = vec![0u8; 64 + 56 * parts.len()];
    f[..7].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1]);
    f[16] = 2;
    f[18] = if cfg!(target_arch = "aarch64") {
        183
    } else {
        62
    };
    let code = parts.iter().find(|p| p.0 == CODE).map_or(0, |p| p.1);
    f[24..32].copy_from_slice(&code.to_le_bytes());
    f[32] = 64;
    f[54] = 56;
    f[56] = parts.len() as u8;
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    for (n, (flags, address, filled, size)) in parts.iter().enumerate() {
        let (h, offset) = (64 + 56 * n, f.len() as u64);
        f[h] = 1;
        f[h + 4] = *flags as u8;
        for (to, word) in [
            (8, offset),
            (16, *address),
            (32, *filled as u64),
            (40, *size),
        ] {
            f[h + to..h + to + 8].copy_from_slice(&word.to_le_bytes());
        }
        f.extend((0..*filled).map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        }));
    }
    f
}

const LOW: u64 = ROOM.0;

fn small_file() -> Vec<u8> {
    file(&[
        (CODE, LOW, 0x1234, 0x1234),
        (CONSTANT, LOW + 0x2000, 0x800, 0x800),
        (DATA, LOW + 0x3000, 0x10, 0x5000),
    ])
}

/// Several frames of each size, a segment longer in memory than one
/// call places, and more of the file than one sheet.
fn large_file() -> Vec<u8> {
    file(&[
        (CODE, LOW + 0x3000, 0x4_1234, 0x4_1234),
        (CONSTANT, LOW + 0x4_7000, 0x1_9001, 0x1_9001),
        (DATA, LOW + 0x1f_f000, 0x1_0000, 0x28_0000),
    ])
}

fn files() -> Vec<Vec<u8>> {
    vec![small_file(), large_file(), file(&[(CODE, LOW, 1, 1)])]
}

// ---- the machine ----------------------------------------------------------

const MANAGER_BLOCKS: [u8; 2] = [25, 27];
const HERE: u32 = 1;
const TO_MANAGER: u32 = 2;
const EXEC: u32 = 3;
const TRAP: u32 = 4;
const SERVES: u32 = 5;
const REPLY: u32 = 6;
const LANDING: u32 = 7;
const ROWS: u32 = 16;
/// The askers' own things, where no slot of the loader's is.
const THEIRS: u32 = 10_000;

/// What becomes of the call to the memory manager after so many: not
/// heard, or done with the answer lost.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Lost {
    Call,
    Answer,
}

struct Shared {
    buffer: [AtomicU64; BUFFER_WORDS],
    lose: Cell<Option<(u32, Lost)>>,
    calls: Cell<u32>,
    state: Cell<memory::State>,
}

struct Bench {
    gate: &'static Small,
    shared: &'static Shared,
    loader: Loader<'static, Small, Page>,
    bytes: Bytes,
    next: u32,
    trap_page: Id,
    /// What came with the last answer.
    gave: Option<(SlotAddr, Transfer)>,
}

fn leak<T>(t: T) -> &'static mut T {
    Box::leak(Box::new(t))
}

impl Bench {
    /// A loader of so many cells that starts these files.
    fn new(seed: u64, rows: usize, files: &[Vec<u8>]) -> Bench {
        let gate: &'static Small = leak(Small::new(seed));
        let words = leak(boot(&MANAGER_BLOCKS));
        let info = Info::read(words).unwrap();
        for block in info.entries::<Memory>() {
            gate.put(block.slot, ObjectType::Untyped, block.bits, block.base);
        }
        let [chunks, held, endpoint, reply, root] = [10, 11, 12, 13, 14];
        gate.put(chunks, ObjectType::CNode, memory::CHUNKS_BITS, 0);
        gate.put(held, ObjectType::CNode, memory::HELD_BITS, 0);
        gate.put(endpoint, ObjectType::Endpoint, 0, 0);
        gate.put(reply, ObjectType::Reply, 0, 0);
        gate.hang(place(ROOT, root), ROOT, 0, false, None);
        let own = memory::Own {
            root: Cap::at(SlotAddr::root(root)),
            chunks: Cap::at(SlotAddr::root(chunks)),
            held: Cap::at(SlotAddr::root(held)),
            endpoint: Cap::at(SlotAddr::root(endpoint)),
            reply: Cap::at(SlotAddr::root(reply)),
            landing: 15,
        };
        let (manager, _) = memory::Manager::over(
            Kernel::new(gate),
            own,
            Slots::of_boot(&info).unwrap(),
            &Untypeds::of_boot(&info).unwrap(),
            leak(vec![memory::Chunk::EMPTY; 100]),
            leak(vec![memory::Account::EMPTY; memory::MOST_ACCOUNTS]),
        );
        let shared: &'static Shared = leak(Shared {
            buffer: [const { AtomicU64::new(0) }; BUFFER_WORDS],
            lose: Cell::new(None),
            calls: Cell::new(0),
            state: Cell::new(manager.state()),
        });
        *gate.server.borrow_mut() = Some(carry(shared, manager));

        gate.reader.set(Some(&shared.buffer));
        let here = |n| place(CLIENTS, n);
        gate.hang(here(HERE), CLIENTS, 0, false, None);
        let id = gate.cap(place(ROOT, endpoint)).unwrap().object;
        let above = Some(place(ROOT, endpoint));
        gate.hang(here(TO_MANAGER), id, OPENER | 2, false, above);
        for (slot, kind) in [
            (EXEC, ObjectType::ExecGrant),
            (TRAP, ObjectType::Frame),
            (SERVES, ObjectType::Endpoint),
            (REPLY, ObjectType::Reply),
        ] {
            let mut thing = object(kind, 12, 1 << 50, None);
            thing.sealed = true;
            let id = gate.fresh(thing);
            gate.hang(here(slot), id, 0, false, None);
        }
        let trap_page = gate.cap(here(TRAP)).unwrap().object;
        gate.root.set(CLIENTS);
        let bytes = Bytes::default();
        let hashes: Vec<[u8; LENGTH]> = files.iter().map(|f| Sha256::of(f)).collect();
        let own = Own {
            root: Cap::at(SlotAddr::root(HERE)),
            manager: Opener(Cap::at(SlotAddr::root(TO_MANAGER))),
            exec: Cap::at(SlotAddr::root(EXEC)),
            trap_page: Cap::at(SlotAddr::root(TRAP)),
            endpoint: Cap::at(SlotAddr::root(SERVES)),
            reply: Cap::at(SlotAddr::root(REPLY)),
            landing: LANDING,
            first: ROWS,
            allowed: leak(hashes),
            until: &|| 7,
        };
        let page = Page {
            gate,
            bytes: bytes.clone(),
        };
        let loader = Loader::over(
            Kernel::new(gate).with(Buffer::over(&shared.buffer)),
            own,
            page,
            leak((0..rows).map(|_| Row::EMPTY).collect::<Vec<Row>>()),
            leak([0; ROOM_FOR_PIECE]),
        );
        Bench {
            gave: None,
            gate,
            shared,
            loader,
            bytes,
            next: THEIRS,
            trap_page,
        }
    }

    fn ask(&mut self, badge: u64, label: u16, words: &[u64], caps: &[Id]) -> (u16, Vec<u64>) {
        for (n, id) in (0..).zip(caps) {
            let slot = place(CLIENTS, LANDING + n);
            self.gate.hang(slot, *id, 77, false, None);
        }
        let mut all = [0u64; WORDS];
        all[..words.len()].copy_from_slice(words);
        let answer = self.loader.handle(&Request {
            badge,
            label,
            count: words.len(),
            words: all,
            caps: caps.len() as u8,
        });
        // What came with it is gone or went where it was to, or the
        // next message could bring nothing.
        if self.gate.fails.get().is_none() && self.gate.failed.get().is_none() {
            assert_eq!(self.loader.landed, 0);
        }
        self.gave = answer.gives();
        assert!(self.gave.is_none() || (label, answer.label) == (OPEN, DONE));
        // What failed can only be ended, unless it runs.
        if (label, answer.label) == (BEGIN, NOT_ALLOWED) {
            let theirs = |r: &Row| r.stage != Stage::Free && (r.asker, r.name) == (badge, words[0]);
            assert!(!self.loader.rows.iter().any(theirs));
        } else if let (LIMIT | NOT_ALLOWED | FAILED, Some(name)) = (answer.label, words.first()) {
            let row = self.row(badge, *name);
            let runs = matches!(label, RETIME | AT_WORK) && row.stage == Stage::Running;
            assert!(row.failed() || runs, "{:?}", row.stage);
        }
        (answer.label, answer.words().to_vec())
    }

    /// Something of an asker's, which keeps a capability to it.
    fn thing(&mut self, kind: ObjectType) -> Id {
        self.next += 1;
        let id = self.gate.fresh(object(kind, 0, 0, None));
        self.gate.hang(place(CLIENTS, self.next), id, 0, true, None);
        id
    }

    fn begin(&mut self, badge: u64, name: u64, file: &[u8], limit: u64, account: u64) -> u16 {
        self.begin_as(badge, name, (file.len(), file), (limit, account))
    }

    /// So many bytes, that are said to be this file.
    fn begin_as(
        &mut self,
        badge: u64,
        name: u64,
        (length, file): (usize, &[u8]),
        (limit, account): (u64, u64),
    ) -> u16 {
        let mut words = vec![name, length as u64, limit, 6, 14, account];
        words.extend(hash_words(file));
        let (label, words) = self.ask(badge, BEGIN, &words, &[]);
        if label == DONE {
            let row = self.row(badge, name);
            assert_eq!(words, [row.account, row.copy]);
            assert!(row.account != 0 && row.copy != 0 && row.account != row.copy);
        }
        label
    }

    /// The part of the file from `sent` on, of at most so many words.
    fn part(name: u64, file: &[u8], sent: usize, words: usize) -> Vec<u64> {
        let mut message = vec![name, sent as u64];
        for piece in file[sent..].chunks(8).take(words) {
            // What is beyond the end is anything.
            let mut word = [0xee; 8];
            word[..piece.len()].copy_from_slice(piece);
            message.push(u64::from_le_bytes(word));
        }
        message
    }

    /// The whole file: what the first answer said that was not that it
    /// was done, or the last.
    fn send(&mut self, badge: u64, name: u64, file: &[u8]) -> u16 {
        let mut sent = 0;
        while sent < file.len() {
            let part = Bench::part(name, file, sent, MOST_PART);
            let answer = self.ask(badge, FILE, &part, &[]);
            if answer.0 != DONE {
                return answer.0;
            }
            sent += (8 * (part.len() - 2)).min(file.len() - sent);
            assert_eq!(answer.1, [(file.len() - sent) as u64]);
        }
        DONE
    }

    /// Start it and go on to the end: the last label.
    fn run(&mut self, badge: u64, name: u64, reserve: u64, time: Id, parent: Id) -> u16 {
        let mut answer = self.ask(badge, START, &[name, reserve], &[time, parent]);
        for _ in 0..2000 {
            if answer.0 != DONE || answer.1 == [0] {
                return answer.0;
            }
            answer = self.ask(badge, STEP, &[name], &[]);
        }
        panic!("it never runs");
    }

    fn end(&mut self, badge: u64, name: u64) {
        for _ in 0..1000 {
            let (label, words) = self.ask(badge, END, &[name], &[]);
            assert!(label == DONE || label == FAILED);
            if (label, &words[..]) == (DONE, &[0]) {
                return;
            }
        }
        panic!("it never ends");
    }

    fn row(&self, badge: u64, name: u64) -> &Row {
        let row = |r: &&Row| (r.asker, r.name) == (badge, name) && r.stage != Stage::Free;
        self.loader.rows.iter().find(row).expect("a cell")
    }

    /// The start record of a cell that runs, its slots, and its space.
    fn record(&self, badge: u64, name: u64) -> (Vec<u64>, BTreeMap<u32, Capability>, Id) {
        let making = self.row(badge, name).making.as_ref().unwrap();
        let at = self.gate.resolve(making.thread.slot().raw()).unwrap();
        let id = self.gate.cap(at).unwrap().object;
        let objects = self.gate.objects.borrow();
        let thread = &objects[&id].thread;
        let space = thread.space.unwrap();
        let frame = objects[&space].pages[&columen_place::making::RECORD];
        let bytes = self.bytes.borrow();
        let words = bytes[&frame][..1024].chunks(8);
        let words: Vec<u64> = words
            .map(|w| u64::from_le_bytes(w.try_into().unwrap()))
            .collect();
        (words, self.within(thread.root.unwrap()), space)
    }

    /// What is in a CNode, by slot.
    fn within(&self, cnode: Id) -> BTreeMap<u32, Capability> {
        let caps = self.gate.caps.borrow();
        let within = caps.range(place(cnode, 0)..place(cnode + 1, 0));
        within.map(|(p, c)| (p.index, c.clone())).collect()
    }

    /// What holds after every request.
    fn check(&self) {
        let theirs = self.within(CLIENTS);
        let mut expected = 0;
        for (n, row) in (0..).zip(self.loader.rows.iter()) {
            expected += u32::from(row.account != 0) + u32::from(row.copy != 0);
            if row.stage == Stage::Free {
                let first = ROWS + n * SLOTS_EACH;
                let left = theirs.range(first..first + SLOTS_EACH).next();
                assert!(left.is_none(), "{left:?} is left of a cell");
            }
            if row.stage == Stage::Running {
                assert_eq!(row.copy, 0, "it runs beside its file");
            }
        }
        for n in 0..LANDINGS {
            assert!(
                self.loader.landed != 0 || !theirs.contains_key(&(LANDING + n)),
                "something is in the landing"
            );
        }
        // One that is closing has no way to it any more.
        let closing = |r: &Row| matches!(r.stage, Stage::Ending | Stage::Clearing);
        if self.shared.lose.get().is_none() && !self.loader.rows.iter().any(closing) {
            assert_eq!(self.accounts(), expected);
        }
    }

    /// How many accounts the manager has open.
    fn accounts(&self) -> u32 {
        let held = place(ROOT, 11);
        let held = self.gate.cap(held).unwrap().object;
        let calls = 1..1 + memory::MOST_ACCOUNTS as u32;
        self.within(held).range(calls).count() as u32
    }

    /// Nothing is left of any cell.
    fn nothing_left(&self, before: &memory::State) {
        assert!(self.loader.rows.iter().all(|r| r.stage == Stage::Free));
        self.check();
        assert_eq!(self.accounts(), 0);
        assert_eq!(self.shared.state.get(), *before);
    }

    /// The cell runs, and what it finds is what it was to be: `given`
    /// besides its account and what is empty.
    fn runs(&self, badge: u64, name: u64, file: &[u8], cell: &Cell_) {
        let g = self.gate;
        let row = self.row(badge, name);
        assert_eq!(row.stage, Stage::Running);
        let making = row.making.as_ref().unwrap();
        let at = g.resolve(making.thread.slot().raw()).unwrap();
        let id = g.cap(at).unwrap().object;
        let objects = g.objects.borrow();
        let thread = &objects[&id].thread;
        assert!(thread.runs);
        assert_eq!(thread.faults, Some((cell.parent, 77)));
        let (time, reserve) = if cell.reserve {
            (cell.early, Some(cell.time))
        } else {
            (Some(cell.time), None)
        };
        assert_eq!((thread.time, thread.reserve), (time, reserve));

        // Its pages.
        let space = thread.space.unwrap();
        let bytes = self.bytes.borrow();
        let mut pages: BTreeMap<u64, (Access, Option<Vec<u8>>)> = BTreeMap::new();
        for (address, frame) in &objects[&space].pages {
            let of = &objects[frame];
            let access = of.mappings.iter().find(|m| (m.0, m.1) == (space, *address));
            let access = access.unwrap().2;
            assert_eq!(of.sealed, access != Access::Write);
            if *frame != self.trap_page {
                assert_eq!(of.mappings.len(), 1, "it is mapped elsewhere too");
            }
            let bytes = bytes.get(frame);
            for (n, page) in (0..1usize << (of.bits - 12)).zip((*address..).step_by(4096)) {
                let bytes = bytes.map(|b| b[n * 4096..][..4096].to_vec());
                assert!(pages.insert(page, (access, bytes)).is_none());
            }
        }
        let image = elf::Image::read_for(MACHINE, file, ROOM.0, ROOM.1).unwrap();
        for s in image.segments() {
            let mut there = file[s.offset..][..s.filled].to_vec();
            there.resize(s.pages() as usize * 4096, 0);
            for (page, want) in (s.at..).step_by(4096).zip(there.chunks(4096)) {
                let (is, found) = pages.remove(&page).expect("a page is missing");
                let want_access = match s.to {
                    Use::Read => Access::Read,
                    Use::Write => Access::Write,
                    Use::Run => Access::Exec,
                };
                assert_eq!(is, want_access);
                let found = found.unwrap_or_else(|| vec![0; 4096]);
                assert!(found == want, "other bytes at {page:#x}");
            }
        }
        use columen_place::making::{BUFFER, RECORD};
        assert_eq!(objects[&space].trap_page, Some(TRAP_PAGE));
        assert_eq!(pages.remove(&TRAP_PAGE).unwrap().0, Access::Exec);
        assert_eq!(pages.remove(&BUFFER).unwrap().0, Access::Write);
        for page in 0..4 {
            let stack = pages.remove(&(STACK + page * 4096)).unwrap();
            assert_eq!(stack.0, Access::Write);
        }
        let (is, record) = pages.remove(&RECORD).unwrap();
        assert_eq!(is, Access::Read);
        assert!(pages.is_empty(), "more is mapped: {:#x?}", pages.keys());

        // Its slots: what the record names, and nothing else.
        let words: Vec<u64> = record.unwrap()[..1024]
            .chunks(8)
            .map(|w| u64::from_le_bytes(w.try_into().unwrap()))
            .collect();
        let record = Record::read(&words).unwrap();
        let mut slots = self.within(thread.root.unwrap());
        assert_eq!(
            record.given(Given::Parent),
            Some((SlotAddr::root(PARENT), name))
        );
        let parent = slots.remove(&PARENT).unwrap();
        assert_eq!((parent.object, parent.badge), (cell.parent, 77));
        let mut next = FIRST;
        if cell.account {
            assert_eq!(
                record.given(Given::Account),
                Some((SlotAddr::root(next), 0))
            );
            let way = slots.remove(&next).unwrap();
            assert_eq!((way.badge, way.owner), (row.account, false));
            next += 1;
        } else {
            assert!(record.given(Given::Account).is_none());
        }
        for (what, thing, number) in &cell.given {
            let named = record.all(*what).find(|(slot, _)| slot.index() == next);
            assert_eq!(named, Some((SlotAddr::root(next), *number)));
            let cap = slots.remove(&next).unwrap();
            match thing {
                Some(thing) => assert_eq!((cap.object, cap.badge), (*thing, 77)),
                None => {
                    let memory = &objects[&cap.object];
                    assert!(cap.owner && memory.children == 0);
                    assert_eq!((memory.kind, memory.bits), (ObjectType::Untyped, 21));
                }
            }
            next += 1;
        }
        assert_eq!(
            record.given(Given::Free),
            Some((SlotAddr::root(next), 64)),
            "what is empty"
        );
        assert!(slots.is_empty(), "it has more: {slots:?}");
    }
}

/// The memory manager as whoever calls it meets it.
fn carry(shared: &'static Shared, mut manager: memory::Manager<'static, Small>) -> Server {
    Box::new(move |g, badge, r| {
        let info = MessageInfo::from_raw(r.info).unwrap();
        let word = |n: u16| shared.buffer[usize::from(n)].load(Ordering::Relaxed);
        assert_eq!(r.timeout, 7, "without its deadline");
        shared.calls.set(shared.calls.get() + 1);
        let lost = match shared.lose.get() {
            Some((0, how)) => {
                shared.lose.set(None);
                Some(how)
            }
            Some((n, how)) => {
                shared.lose.set(Some((n - 1, how)));
                None
            }
            None => None,
        };
        if lost == Some(Lost::Call) {
            Small::answer(r, Some(Status::TimedOut), 0, &[], 0);
            return;
        }
        if info.caps() != 0 {
            let from = g.resolve(word(at::GIVEN)).unwrap();
            let id = g.cap(from).unwrap().object;
            g.hang(place(ROOT, 15), id, 0, false, Some(from));
        }
        let into = (word(at::TAKING) & 3 != 0).then(|| g.resolve(word(at::TAKEN)).unwrap());
        g.root.set(ROOT);
        let answer = manager.handle(&memory::Request {
            badge,
            label: info.label(),
            count: info.words(),
            word: r.words[0],
            took: info.caps() != 0,
        });
        let gives = answer.gives();
        if gives {
            let taken = lost.is_none();
            if taken {
                let held = g.cap(place(ROOT, 11)).unwrap().object;
                let into = into.expect("nowhere to put what is given");
                g.moved(place(held, memory::HANDOUT), into).unwrap();
            }
            for n in 0.. {
                if manager.settle(&answer, taken).is_ok() {
                    break;
                }
                assert!(n < 100, "not settled");
            }
        }
        shared.state.set(manager.state());
        g.root.set(CLIENTS);
        match lost {
            Some(_) => Small::answer(r, Some(Status::TimedOut), 0, &[], 0),
            None => Small::answer(r, None, answer.label, answer.words(), u8::from(gives)),
        }
    })
}

/// What an asker believes of a cell of its.
#[derive(Clone, Debug)]
struct Cell_ {
    badge: u64,
    name: u64,
    file: usize,
    sent: usize,
    account: bool,
    reserve: bool,
    /// What it ran on when it got its reserve, until somebody ends that.
    early: Option<Id>,
    given: Vec<(Given, Option<Id>, u64)>,
    time: Id,
    parent: Id,
    how: How,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum How {
    Filling,
    Whole,
    Placing,
    Running,
    Broken,
    Ending,
}

type Came = BTreeMap<(u16, u16), u32>;

/// The context is bound to nobody.
fn unbound(g: &Small, sched: Id) {
    for o in g.objects.borrow_mut().values_mut() {
        for time in [&mut o.thread.time, &mut o.thread.reserve] {
            *time = time.filter(|t| *t != sched);
        }
    }
}

/// Everything but what the askers have of their own.
fn everything(b: &Bench) -> Vec<(Place, Id)> {
    let caps = b.gate.caps.borrow();
    let theirs = |p: &Place| p.cnode == CLIENTS && p.index > THEIRS;
    let caps = caps.iter().filter(|(p, _)| !theirs(p));
    caps.map(|(p, c)| (*p, c.object)).collect()
}

/// What makes no sense, or not now.
fn nonsense(b: &mut Bench, cell: &Cell_, file: &[u8]) {
    let (badge, name) = (cell.badge, cell.name);
    // Another asker, which has no cell of this name.
    let mut rows = b.loader.rows.iter();
    let both = rows.any(|r| (r.asker, r.name) == (3 - badge, name) && r.stage != Stage::Free);
    let other = if both { 3 } else { 3 - badge };
    let length = file.len() as u64;
    let next = Bench::part(name, file, cell.sent.min(file.len() - 1), 1);
    let begin = |name: u64, rest: &[u64]| {
        let mut words = vec![name];
        words.extend(rest);
        words.extend(hash_words(file));
        words
    };
    let mut asked = vec![
        (0, STATE, vec![]),
        (0, END, vec![name]),
        (badge, STATE, vec![name, 1]),
        (badge, END, vec![name, 0]),
        (other, STEP, vec![name]),
        (badge, OPEN, vec![badge, name, 1, 16, 0, 0, 0, 0]),
        (other, FILE, next.clone()),
        (badge, 99, vec![name]),
        (badge, 0, vec![name]),
        // The same cell again.
        (badge, BEGIN, begin(name, &[length, 9, 5, 14, 0])),
        // Too few words for a hash, and one too many.
        (badge, BEGIN, vec![name + 1000, length, 9, 5, 14, 0]),
        (badge, BEGIN, begin(name + 1000, &[length, 9, 5, 14])),
        (badge, BEGIN, begin(name + 1000, &[length, 9, 5, 14, 0, 0])),
        (badge, START, vec![name, 2]),
        (badge, FILE, vec![name]),
        (badge, FILE, vec![name, cell.sent as u64]),
    ];
    for bad in [
        [0, 9, 5, 14, 0],
        [MOST_FILE + 1, 9, 5, 14, 0],
        [u64::MAX, 9, 5, 14, 0],
        [length, 0, 5, 14, 0],
        [length, 9, 3, 14, 0],
        [length, 9, 14, 14, 0],
        [length, 9, 5, 11, 0],
        [length, 9, 5, 17, 0],
        [length, 9, 5 + (1 << 32), 14, 0],
        [length, 9, 5, 14, 2],
    ] {
        asked.push((badge, BEGIN, begin(name + 1000, &bad)));
    }
    if cell.how != How::Filling {
        asked.push((badge, FILE, next));
    } else {
        // Not the next part, or more than there is.
        for before in [cell.sent as u64 + 8, u64::MAX] {
            asked.push((badge, FILE, vec![name, before, 1]));
        }
        let left = (file.len() - cell.sent).div_ceil(8);
        if left < MOST_PART {
            let mut words = vec![name, cell.sent as u64];
            words.resize(left + 3, 0);
            asked.push((badge, FILE, words));
        }
    }
    if cell.how != How::Placing && cell.how != How::Running {
        asked.push((badge, STEP, vec![name]));
    }
    if cell.how != How::Filling && cell.how != How::Whole {
        let memory = u64::from(Given::Memory.raw());
        asked.push((badge, GIVE, vec![name, memory, 0]));
    }
    // What is not to be given, or not like this.
    for what in [0, 1, 2, 4, 5, 6, 7, 8, 16, 3 + (1 << 32)] {
        asked.push((badge, GIVE, vec![name, what, 0]));
    }
    if cell.account {
        asked.push((badge, GIVE, vec![name, Given::Space.raw().into(), 0]));
    }
    let before = everything(b);
    for (badge, label, words) in asked {
        let (label_, _) = b.ask(badge, label, &words, &[]);
        assert_eq!(label_, REFUSED, "{label} {words:x?} in {:?}", cell.how);
    }
    let (time, parent) = (
        b.thing(ObjectType::SchedContext),
        b.thing(ObjectType::Endpoint),
    );
    let memory = u64::from(Given::Memory.raw());
    let mut asked = vec![
        (badge, START, vec![name, 0], vec![time]),
        (badge, GIVE, vec![name, memory, 0], vec![parent]),
        (badge, GIVE, vec![name, 2, 0], vec![parent]),
        (badge, GIVE, vec![name, 8, 0], vec![parent, parent]),
        (badge, STATE, vec![name], vec![time, parent]),
        (badge, AT_WORK, vec![name, 0], vec![]),
        (other, AT_WORK, vec![name], vec![]),
        (badge, RETIME, vec![name], vec![]),
        (badge, RETIME, vec![name], vec![time, parent]),
        (badge, RETIME, vec![name, 2], vec![time]),
        (badge, RETIME, vec![name, 0, 0], vec![time]),
        (other, RETIME, vec![name], vec![time]),
    ];
    if cell.how != How::Running {
        asked.push((badge, RETIME, vec![name], vec![time]));
        asked.push((badge, AT_WORK, vec![name], vec![]));
    }
    if cell.how != How::Whole {
        asked.push((badge, START, vec![name, 0], vec![time, parent]));
    }
    for (badge, label, words, caps) in asked {
        let (label_, _) = b.ask(badge, label, &words, &caps);
        assert_eq!(label_, REFUSED, "{label} {words:x?} in {:?}", cell.how);
        for _ in 0..100 {
            if b.loader.landed == 0 {
                break;
            }
            let _ = b.loader.empty_landing();
        }
    }
    // A cell that is not there is ended.
    if other != 3 - badge || !both {
        assert_eq!(b.ask(other, END, &[name], &[]), (DONE, vec![0]));
    }
    // One that failed goes step by step, with every call for another.
    let goes = matches!(cell.how, How::Broken | How::Ending);
    assert!(
        goes || everything(b) == before,
        "nonsense changed something"
    );
}

fn random_run(seed: u64, steps: usize, files: &[Vec<u8>]) -> Came {
    let mut b = Bench::new(seed, 4, files);
    let g = b.gate;
    let before = b.shared.state.get();
    let mut came = Came::new();
    let mut cells: Vec<Cell_> = Vec::new();
    let mut names = 0;
    let swept = RefCell::new(0u32);
    // What failed goes with any of its asker's calls.
    // Whoever says `End` for it then, another thread of the asker's
    // perhaps, hears that it is ended.
    let sync = |b: &mut Bench, cells: &mut Vec<Cell_>| {
        let mut gone = Vec::new();
        cells.retain(|c| {
            let mut rows = b.loader.rows.iter();
            let there =
                rows.any(|r| (r.asker, r.name) == (c.badge, c.name) && r.stage != Stage::Free);
            let stays = there || !matches!(c.how, How::Broken | How::Ending);
            if !stays {
                gone.push((c.badge, c.name));
            }
            stays
        });
        for (badge, name) in gone {
            assert_eq!(b.ask(badge, END, &[name], &[]), (DONE, vec![0]));
            *swept.borrow_mut() += 1;
        }
    };
    for _ in 0..steps {
        sync(&mut b, &mut cells);
        if g.random(30) == 0 {
            g.trouble.set([0, 0, 3, 20][g.random(4) as usize]);
            g.hold.set([0, 0, 5, 100][g.random(4) as usize]);
        }
        if cells.is_empty() || g.random(12) == 0 {
            names += 1;
            let badge = 1 + g.random(2);
            // The same name for both askers now and then.
            let taken = |n: u64| cells.iter().any(|c| (c.badge, c.name) == (badge, n));
            let other = cells.iter().find(|c| c.badge != badge && !taken(c.name));
            let name = other.map_or(names, |c| c.name);
            let file = g.random(files.len() as u64) as usize;
            let limit = [1, 2, 5, 9, 1000][g.random(5) as usize];
            let account = g.random(2);
            let label = b.begin(badge, name, &files[file], limit, account);
            *came.entry((BEGIN, label)).or_default() += 1;
            sync(&mut b, &mut cells);
            if cells.len() == 4 {
                assert_eq!(label, REFUSED);
            } else {
                assert!(label == DONE || label == LIMIT, "{label}");
                cells.push(Cell_ {
                    badge,
                    name,
                    file,
                    sent: 0,
                    account: account == 1,
                    reserve: false,
                    early: None,
                    given: Vec::new(),
                    time: 0,
                    parent: 0,
                    how: if label == DONE {
                        How::Filling
                    } else {
                        How::Broken
                    },
                });
            }
            b.check();
            continue;
        }
        let n = g.random(cells.len() as u64) as usize;
        let mut cell = cells[n].clone();
        let (badge, name) = (cell.badge, cell.name);
        let all = &files[cell.file];
        let what = g.random(40);
        let asked = match (what, cell.how) {
            (0, _) => {
                // Any call ends a step of what failed: not here.
                let half = |c: &Cell_| matches!(c.how, How::Broken | How::Ending);
                let others = cells.iter().filter(|c| (c.badge, c.name) != (badge, name));
                for c in others.filter(|c| half(c)) {
                    b.end(c.badge, c.name);
                }
                nonsense(&mut b, &cell, all);
                None
            }
            (1, _) => {
                let half = |c: &&Cell_| matches!(c.how, How::Broken | How::Ending);
                let (label, said) = b.ask(badge, STATE, &[], &[]);
                assert_eq!(
                    (label, said[0] + said[1]),
                    (DONE, {
                        let others = b.loader.rows.iter();
                        let others = others.filter(|r| r.stage != Stage::Free && r.asker != badge);
                        4 - others.count() as u64
                    })
                );
                // One of those that failed may be gone by it, and no
                // other cell is.
                let theirs = cells.iter().filter(|c| c.badge == badge);
                let whole = theirs.clone().filter(|c| !half(c)).count() as u64;
                let failed = theirs.filter(half).count() as u64;
                assert_eq!(said[0] - said[2], whole);
                assert!(said[2] <= failed);
                None
            }
            (2, _) | (_, How::Broken | How::Ending) => {
                let (label, words) = b.ask(badge, END, &[name], &[]);
                assert_eq!(label, DONE);
                cell.how = How::Ending;
                if words == [0] {
                    cells.swap_remove(n);
                    b.check();
                    *came.entry((END, DONE)).or_default() += 1;
                    continue;
                }
                None
            }
            (3..=6, How::Filling | How::Whole) => {
                let number = g.random(1000);
                let what = [Given::Memory, Given::Serves, Given::Service][g.random(3) as usize];
                let kinds = [ObjectType::Endpoint, ObjectType::Notification];
                let thing = (what != Given::Memory).then(|| b.thing(kinds[g.random(2) as usize]));
                let words = [name, u64::from(what.raw()), number];
                let caps: Vec<Id> = thing.into_iter().collect();
                let (label, _) = b.ask(badge, GIVE, &words, &caps);
                // The start record has room for so many.
                let full = cell.given.len() + usize::from(cell.account) >= MOST_ENTRIES - 2;
                match label {
                    DONE => {
                        assert!(!full);
                        let number = if thing.is_none() { 21 } else { number };
                        cell.given.push((what, thing, number));
                    }
                    REFUSED => assert!(full, "refused"),
                    _ => {
                        assert_eq!((label, what), (LIMIT, Given::Memory));
                        cell.how = How::Broken;
                    }
                }
                Some((GIVE, label))
            }
            (_, How::Filling) => {
                // Some more of it at once, or a run would be nothing
                // else.
                let mut label = DONE;
                for _ in 0..40 {
                    if cell.sent == all.len() || label != DONE {
                        break;
                    }
                    let words = [1, 7, MOST_PART, MOST_PART][g.random(4) as usize];
                    let part = Bench::part(name, all, cell.sent, words);
                    label = b.ask(badge, FILE, &part, &[]).0;
                    cell.sent = (cell.sent + 8 * (part.len() - 2)).min(all.len());
                }
                assert_eq!(label, DONE);
                if cell.sent == all.len() {
                    cell.how = How::Whole;
                }
                Some((FILE, label))
            }
            (_, How::Whole) => {
                cell.time = b.thing(ObjectType::SchedContext);
                cell.parent = b.thing(ObjectType::Endpoint);
                cell.reserve = g.random(2) == 0;
                let words = [name, u64::from(cell.reserve)];
                let (label, left) = b.ask(badge, START, &words, &[cell.time, cell.parent]);
                assert_eq!(label, DONE);
                assert_ne!(left, [0]);
                cell.how = How::Placing;
                Some((START, label))
            }
            (3..=9, How::Running) => {
                // What it had is there still, is nobody's, or is gone.
                let (old, was) = (cell.time, cell.reserve);
                if let Some(early) = cell.early.take() {
                    unbound(g, early);
                }
                let how = g.random(3);
                match how {
                    0 => {}
                    1 => unbound(g, old),
                    _ => {
                        unbound(g, old);
                        let row = b.row(badge, name);
                        let slot = row.time.unwrap().0.slot().raw();
                        g.remove(g.resolve(slot).unwrap());
                    }
                }
                cell.time = b.thing(ObjectType::SchedContext);
                // What it was, or as is said.
                let mut words = vec![name];
                if g.random(2) == 0 {
                    cell.reserve = g.random(2) == 0;
                    words.push(u64::from(cell.reserve));
                }
                // A reserve goes beside what it runs on.
                cell.early = (how == 0 && cell.reserve && !was).then_some(old);
                let (label, _) = b.ask(badge, RETIME, &words, &[cell.time]);
                assert_eq!(label, DONE);
                b.runs(badge, name, all, &cell);
                Some((RETIME, label))
            }
            (_, How::Placing | How::Running) => {
                let (label, left) = b.ask(badge, STEP, &[name], &[]);
                match label {
                    DONE if left == [0] => {
                        cell.how = How::Running;
                        b.runs(badge, name, all, &cell);
                    }
                    DONE => assert_eq!(cell.how, How::Placing),
                    _ => {
                        assert_eq!(label, LIMIT);
                        cell.how = How::Broken;
                    }
                }
                Some((STEP, label))
            }
        };
        if let Some(asked) = asked {
            *came.entry(asked).or_default() += 1;
        }
        if cell.how == How::Running {
            *came.entry((99, 0)).or_default() += 1;
        }
        cells[n] = cell;
        b.check();
    }
    *came.entry((98, 0)).or_default() += swept.take();
    g.trouble.set(0);
    g.hold.set(0);
    // The ones that run are as they were.
    for cell in &cells {
        if cell.how == How::Running {
            b.runs(cell.badge, cell.name, &files[cell.file], cell);
        }
    }
    for cell in cells {
        b.end(cell.badge, cell.name);
    }
    b.nothing_left(&before);
    came
}

#[test]
fn whatever_is_asked_a_cell_is_what_its_file_says_or_nothing() {
    let files = files();
    let lane = |lane: u64| {
        let mut all = Came::new();
        for seed in (0..24).filter(|n| n % 4 == lane) {
            for (what, n) in random_run(0x51_7cc1 * (seed + 1), 700, &files) {
                *all.entry(what).or_default() += n;
            }
        }
        all
    };
    let mut came = Came::new();
    std::thread::scope(|s| {
        let lanes: Vec<_> = (0..4).map(|n| s.spawn(move || lane(n))).collect();
        for all in lanes {
            for (what, n) in all.join().unwrap() {
                *came.entry(what).or_default() += n;
            }
        }
    });
    for what in [
        (BEGIN, DONE),
        (BEGIN, REFUSED),
        (BEGIN, LIMIT),
        (FILE, DONE),
        (GIVE, DONE),
        (GIVE, LIMIT),
        (START, DONE),
        (STEP, DONE),
        (STEP, LIMIT),
        (END, DONE),
        (RETIME, DONE),
        (98, 0),
        (99, 0),
    ] {
        assert!(
            came.get(&what).is_some_and(|n| *n >= 5),
            "{what:?} {came:?}"
        );
    }
}

/// One cell from its beginning on, as far as it comes. Whether it
/// runs.
fn whole_life(b: &mut Bench, file: &[u8]) -> bool {
    let (endpoint, time) = (
        b.thing(ObjectType::Endpoint),
        b.thing(ObjectType::SchedContext),
    );
    let service = b.thing(ObjectType::Notification);
    if b.begin(1, 5, file, 40, 1) != DONE || b.send(1, 5, file) != DONE {
        return false;
    }
    for (what, caps) in [(Given::Service, &[service][..]), (Given::Memory, &[])] {
        let words = [5, u64::from(what.raw()), 9];
        if b.ask(1, GIVE, &words, caps).0 != DONE {
            return false;
        }
    }
    if b.run(1, 5, 0, time, endpoint) != DONE {
        return false;
    }
    let cell = Cell_ {
        badge: 1,
        name: 5,
        file: 0,
        sent: 0,
        account: true,
        reserve: false,
        early: None,
        given: vec![
            (Given::Service, Some(service), 9),
            (Given::Memory, None, 21),
        ],
        time,
        parent: endpoint,
        how: How::Running,
    };
    b.runs(1, 5, file, &cell);
    true
}

/// Each trap it makes on the way fails once, each call to the memory
/// manager is not heard once and heard without an answer once. The
/// cell runs all the same or can be ended, and nothing is left.
#[test]
fn wherever_it_fails_the_end_leaves_nothing() {
    let file = small_file();
    let files = [file.clone()];
    let mut b = Bench::new(1, 2, &files);
    let before = b.shared.state.get();
    let (traps, calls) = (b.gate.traps.get(), b.shared.calls.get());
    assert!(whole_life(&mut b, &file));
    let traps = b.gate.traps.get() - traps;
    let calls = b.shared.calls.get() - calls;
    assert!(traps > 50 && calls > 8, "{traps} {calls}");
    b.end(1, 5);
    b.nothing_left(&before);
    let mut not_run = 0;
    for n in 0..traps {
        for status in [Status::BadArgument, Status::Busy, Status::NoMemory] {
            b.gate.fails.set(Some((n, status)));
            let runs = whole_life(&mut b, &file);
            not_run += u32::from(!runs);
            // It has failed: the end is not to be spared by this.
            b.gate.fails.set(None);
            // What the kernel may put off is made again.
            let method = b.gate.failed.take().expect("nothing failed");
            let put_off = matches!(
                method,
                Method::UntypedRetype
                    | Method::FrameMap
                    | Method::FrameSeal
                    | Method::AddressSpaceMapTable
                    | Method::ThreadSetRoot
                    | Method::CNodeDelete
            );
            assert!(runs || !put_off || status != Status::Busy, "{method:?}");
            if b.loader.landed != 0 {
                b.loader.empty_landing().unwrap();
            }
            b.end(1, 5);
            b.nothing_left(&before);
        }
    }
    // All but the few after which it can go on.
    assert!(not_run > traps * 2 * 3 / 4, "{not_run} of {traps}");
    for n in 0..calls {
        for how in [Lost::Call, Lost::Answer] {
            b.shared.lose.set(Some((n, how)));
            assert!(
                !whole_life(&mut b, &file),
                "call {n} {how:?} was not missed"
            );
            assert_eq!(b.shared.lose.get(), None);
            b.end(1, 5);
            b.nothing_left(&before);
        }
    }
    // The end itself fails, at each of its calls.
    for n in 0..4 {
        for how in [Lost::Call, Lost::Answer] {
            assert!(whole_life(&mut b, &file));
            b.shared.lose.set(Some((n, how)));
            b.end(1, 5);
            b.shared.lose.set(None);
            b.nothing_left(&before);
        }
    }
}

/// An asker loses its time in the middle of cell after cell, never
/// says `End` and takes a new number each time: its next calls take
/// back what is left, and nobody else's cell or running cell goes.
#[test]
fn what_failed_is_taken_back_by_the_next_calls() {
    let file = small_file();
    let files = [file.clone()];
    let mut b = Bench::new(3, 4, &files);
    let before = b.shared.state.get();
    // One that failed as well, and is another asker's.
    b.shared.lose.set(Some((1, Lost::Call)));
    assert_eq!(b.begin(2, 2, &file, 9, 0), FAILED);
    for (n, name) in (0..30).zip(10..) {
        b.shared.lose.set(Some((n % 3, Lost::Call)));
        let _ = b.begin(1, name, &file, 9, 0);
        b.shared.lose.set(None);
        let mut left = 1;
        for _ in 0..100 {
            if left == 0 {
                break;
            }
            let (label, said) = b.ask(1, STATE, &[], &[]);
            assert_eq!(label, DONE);
            left = said[2];
        }
        assert_eq!(left, 0, "it is there still");
        // What did not fail is not touched.
        b.end(1, name);
    }
    assert_eq!(b.ask(1, STATE, &[], &[]), (DONE, vec![0, 3, 0]));
    // Any call of the asker's does it, but none for the cell named.
    for _ in 0..100 {
        b.ask(2, STEP, &[2], &[]);
    }
    assert!(b.row(2, 2).failed());
    b.ask(2, STEP, &[3], &[]);
    b.ask(2, STATE, &[], &[]);
    assert!(b.loader.rows.iter().all(|r| r.stage == Stage::Free));
    b.nothing_left(&before);
}

/// Other time for a cell that runs fails at each of its traps: the
/// cell is there still, and gets it when it is asked for again.
#[test]
fn a_cell_gets_other_time_or_is_asked_again() {
    let file = small_file();
    let files = [file.clone()];
    let mut b = Bench::new(4, 2, &files);
    let before = b.shared.state.get();
    assert!(whole_life(&mut b, &file));
    for n in 0..5 {
        let time = b.thing(ObjectType::SchedContext);
        b.gate.fails.set(Some((n, Status::BadArgument)));
        let (label, _) = b.ask(1, RETIME, &[5], &[time]);
        b.gate.fails.set(None);
        let failed = b.gate.failed.take();
        assert_eq!(label == FAILED, n < 4, "{n} {failed:?}");
        if b.loader.landed != 0 {
            b.loader.empty_landing().unwrap();
        }
        // It did not fail by that, and no other call ends it.
        for _ in 0..3 {
            assert_eq!(b.row(1, 5).stage, Stage::Running);
            b.ask(1, STEP, &[6], &[]);
            assert_eq!(b.ask(1, STATE, &[], &[]), (DONE, vec![1, 1, 0]));
        }
        let time = b.thing(ObjectType::SchedContext);
        assert_eq!(b.ask(1, RETIME, &[5], &[time]).0, DONE);
        let making = b.row(1, 5).making.as_ref().unwrap();
        let at = b.gate.resolve(making.thread.slot().raw()).unwrap();
        let id = b.gate.cap(at).unwrap().object;
        assert_eq!(b.gate.objects.borrow()[&id].thread.time, Some(time));
    }
    b.end(1, 5);
    b.nothing_left(&before);
}

/// Whoever asks hears what the kernel says of that cell's thread.
#[test]
fn a_cell_that_stopped_says_at_whose_work() {
    let file = small_file();
    let files = [file.clone()];
    let mut b = Bench::new(5, 2, &files);
    let before = b.shared.state.get();
    assert!(whole_life(&mut b, &file));
    assert_eq!(b.ask(1, AT_WORK, &[5], &[]), (DONE, vec![0, 0, 0]));
    let making = b.row(1, 5).making.as_ref().unwrap();
    let at = b.gate.resolve(making.thread.slot().raw()).unwrap();
    let id = b.gate.cap(at).unwrap().object;
    for (at_work, says) in [
        ((0x1_0000_0021, 0x63, false), vec![0x1_0000_0021, 0x63, 0]),
        ((7, 0, true), vec![7, 0, 1]),
    ] {
        let mut objects = b.gate.objects.borrow_mut();
        objects.get_mut(&id).unwrap().thread.at_work = at_work;
        drop(objects);
        assert_eq!(b.ask(1, AT_WORK, &[5], &[]), (DONE, says));
        assert_eq!(b.ask(2, AT_WORK, &[5], &[]), (REFUSED, vec![]));
    }
    // It runs on whatever became of the question.
    b.gate.fails.set(Some((0, Status::BadArgument)));
    assert_eq!(b.ask(1, AT_WORK, &[5], &[]).0, FAILED);
    b.gate.fails.set(None);
    b.gate.failed.take();
    assert_eq!(b.row(1, 5).stage, Stage::Running);
    b.end(1, 5);
    b.nothing_left(&before);
}

/// `Begin` until there is no more room; then one ends, and there is
/// room for one.
#[test]
fn when_it_is_full_one_ends_and_one_more_begins() {
    let file = file(&[(CODE, LOW, 1, 1)]);
    let mut b = Bench::new(3, 24, core::slice::from_ref(&file));
    let before = b.shared.state.get();
    for name in 0..24 {
        assert_eq!(b.begin(1, name, &file, 1, 0), DONE);
    }
    assert_eq!(b.begin(2, 1, &file, 1, 0), REFUSED);
    b.check();
    b.end(1, 11);
    assert_eq!(b.begin(2, 1, &file, 1, 0), DONE);
    assert_eq!(b.begin(1, 11, &file, 1, 0), REFUSED);
    b.end(2, 1);
    for name in (0..24).filter(|n| *n != 11) {
        b.end(1, name);
    }
    b.nothing_left(&before);
}

/// It is given things until there is no more room for their names; the
/// next is refused, changes nothing, and the cell runs.
#[test]
fn what_there_is_no_room_to_name_is_not_taken() {
    let file = small_file();
    let mut b = Bench::new(4, 2, core::slice::from_ref(&file));
    let before = b.shared.state.get();
    let bell = b.thing(ObjectType::Notification);
    let (parent, time) = (
        b.thing(ObjectType::Endpoint),
        b.thing(ObjectType::SchedContext),
    );
    assert_eq!(b.begin(1, 1, &file, 40, 0), DONE);
    assert_eq!(b.send(1, 1, &file), DONE);
    let words = [1, u64::from(Given::Service.raw()), 3];
    for _ in 0..MOST_ENTRIES - 2 {
        assert_eq!(b.ask(1, GIVE, &words, &[bell]).0, DONE);
    }
    assert_eq!(b.ask(1, GIVE, &words, &[bell]).0, REFUSED);
    assert_eq!(b.run(1, 1, 0, time, parent), DONE);
    let cell = Cell_ {
        badge: 1,
        name: 1,
        file: 0,
        sent: 0,
        account: false,
        reserve: false,
        early: None,
        given: vec![(Given::Service, Some(bell), 3); MOST_ENTRIES - 2],
        time,
        parent,
        how: How::Running,
    };
    b.runs(1, 1, &file, &cell);
    b.end(1, 1);
    b.nothing_left(&before);
}

/// A file with one bit changed is not on the list, wherever the bit
/// is; and a file on the list that is no program is not placed.
#[test]
fn only_what_is_on_the_list_and_a_program_is_started() {
    let good = small_file();
    let mut bad: Vec<Vec<u8>> = Vec::new();
    // Every field of the headers at its edges.
    for (from, size) in [(0, 8), (16, 2), (18, 2), (24, 8), (32, 8), (54, 2), (56, 2)]
        .into_iter()
        .chain((0..3).flat_map(|n| [4, 8, 16, 32, 40].map(|f| (64 + 56 * n + f, 8))))
    {
        for value in [0, 1, u64::from(u16::MAX), 1 << 47, u64::MAX] {
            let mut file = good.clone();
            file[from..from + size].copy_from_slice(&value.to_le_bytes()[..size]);
            bad.push(file);
        }
    }
    // Cut short: in the headers, and in what they name.
    for length in (1..232).chain([233, 0x1000, good.len() - 1]) {
        bad.push(good[..length].to_vec());
    }
    // Headers beyond the first page.
    let mut late = good.clone();
    late.resize(0x4000, 0);
    late[32..40].copy_from_slice(&0x2000u64.to_le_bytes());
    late.copy_within(64..232, 0x2000);
    bad.push(late);
    // More than a cell can be made of; written and run.
    bad.push(file(&[(CODE, LOW, 1, 1), (DATA, LOW + 0x1000, 1, 1 << 25)]));
    bad.push(file(&[(7, LOW, 9, 9)]));
    // Where a cell has its stack, its trap page or its window, or over
    // all of them.
    for (at, size) in [
        (STACK, 1),
        (TRAP_PAGE, 1),
        (WINDOW_AT, 1),
        (ROOM.1 - 4096, 1 << 30),
    ] {
        bad.push(file(&[(CODE, LOW, 1, 1), (DATA, at, 1, size)]));
    }

    // What the reader takes all the same is a program: a field that
    // says less than it might, and the like.
    let read = |f: &Vec<u8>| elf::Image::read_for(MACHINE, f.as_slice(), ROOM.0, ROOM.1).is_ok();
    let first = bad.len() - 7;
    let kept: Vec<Vec<u8>> = (bad.iter().enumerate())
        .filter(|(n, f)| *n == first || *n == first + 1 || !read(f))
        .map(|(_, f)| f.clone())
        .collect();
    assert!(kept.len() > 250, "{}", kept.len());
    let mut all = kept.clone();
    all.push(good.clone());
    let mut b = Bench::new(5, 2, &all);
    let before = b.shared.state.get();
    for (n, file) in kept.iter().enumerate() {
        assert_eq!(b.begin(1, 1, file, 40, 0), DONE);
        let label = b.send(1, 1, file);
        let large = n == kept.len() - 6;
        assert_eq!(label, if large { LIMIT } else { NOT_ALLOWED }, "file {n}");
        assert_eq!(b.ask(1, STEP, &[1], &[]).0, REFUSED);
        b.end(1, 1);
        b.nothing_left(&before);
    }
    for bit in (0..good.len() * 8).step_by(4099) {
        let mut file = good.clone();
        file[bit / 8] ^= 1 << (bit % 8);
        assert_eq!(b.begin(1, 1, &file, 40, 0), NOT_ALLOWED);
        let named = (file.len(), &good[..]);
        assert_eq!(b.begin_as(1, 1, named, (40, 0)), DONE);
        assert_eq!(b.send(1, 1, &file), NOT_ALLOWED, "bit {bit}");
        b.end(1, 1);
    }
    b.nothing_left(&before);
}

/// The chunks that are asked for are enough whatever the segments
/// are, and what does not fit is said before anything is placed.
#[test]
fn what_it_takes_for_a_program_is_enough() {
    let mut most = 0;
    for seed in 0..60 {
        let random = Small::new(0x1234_5677 * (seed + 1));
        let count = 1 + random.random(7);
        let mut address = LOW + 4096 * random.random(600);
        let mut parts = Vec::new();
        for n in 0..count {
            let most = [0x3000, 0x2_0000, 0x40_0000, 0x90_0000][random.random(4) as usize];
            let size = 1 + random.random(most);
            let filled = random.random(size.min(0x3000)) as usize + 1;
            let flags = if n == 0 {
                CODE
            } else {
                [CODE, CONSTANT, DATA][random.random(3) as usize]
            };
            parts.push((flags, address, filled.min(size as usize), size));
            address = (address + size).next_multiple_of(4096) + 4096 * random.random(40);
        }
        let file = file(&parts);
        let mut b = Bench::new(seed, 1, core::slice::from_ref(&file));
        let before = b.shared.state.get();
        assert_eq!(b.begin(1, 1, &file, 40, 0), DONE);
        match b.send(1, 1, &file) {
            LIMIT => {}
            DONE => {
                let (time, parent) = (
                    b.thing(ObjectType::SchedContext),
                    b.thing(ObjectType::Endpoint),
                );
                assert_eq!(b.run(1, 1, 1, time, parent), DONE, "seed {seed}");
                most = most.max(b.row(1, 1).chunks);
                let cell = Cell_ {
                    badge: 1,
                    name: 1,
                    file: 0,
                    sent: 0,
                    account: false,
                    reserve: true,
                    early: None,
                    given: vec![],
                    time,
                    parent,
                    how: How::Running,
                };
                b.runs(1, 1, &file, &cell);
            }
            other => panic!("{other}"),
        }
        b.end(1, 1);
        b.nothing_left(&before);
    }
    assert!(most >= 8, "only {most} chunks at most");
}

/// The slots there are for parts are a limit of their own. With no
/// more chunks than a cell can have it is never the first to be met;
/// it is held to where there could be more.
#[test]
fn more_parts_than_slots_are_refused_whatever_the_chunks() {
    let of = |size: u64, most| {
        let file = file(&[(CODE, LOW, 1, 1), (CONSTANT, LOW + 0x1_0000, 1, size)]);
        let program = elf::Image::read_for(MACHINE, file.as_slice(), ROOM.0, ROOM.1).unwrap();
        Needs::of(&program, 128 << 4, 16, most).map(|needs| needs.chunks)
    };
    // 640 frames of the largest size, and 1024.
    let many = of(40 << 20, usize::MAX);
    assert!(many.is_some_and(|chunks| chunks > MOST_CHUNKS), "{many:?}");
    assert_eq!(of(64 << 20, usize::MAX), None);
    assert_eq!(of(40 << 20, MOST_CHUNKS), None);
}

/// The longest file there can be, and a program that nearly fills the
/// slots there are for parts.
#[test]
fn the_longest_file_is_started() {
    let length = (MOST_FILE as usize) - 64 - 56;
    let file = file(&[(CODE, LOW, length, length as u64)]);
    assert_eq!(file.len() as u64, MOST_FILE);
    let mut b = Bench::new(9, 1, core::slice::from_ref(&file));
    let before = b.shared.state.get();
    assert!(whole_life(&mut b, &file));
    b.end(1, 5);
    b.nothing_left(&before);
}

/// The words of an [`OPEN`]: a cell of asker `asker`'s, of this file.
fn open(asker: u64, name: u64, account: u64, file: &[u8]) -> Vec<u64> {
    let mut words = vec![asker, name, account, Given::DeviceBox.raw().into()];
    words.extend(hash_words(file));
    words
}

/// The hash of a file, as it is said.
fn hash_words(file: &[u8]) -> Vec<u64> {
    let hash = Sha256::of(file);
    let words = hash.chunks(8);
    words
        .map(|w| u64::from_le_bytes(w.try_into().unwrap()))
        .collect()
}

/// A cell is made of the file that was named for it: another one of the
/// list, whole and good, is refused in its place, and so are its first
/// bytes and it with one more. What is not on the list is refused before a
/// byte of it comes, and takes nothing.
#[test]
fn a_cell_is_made_of_the_file_that_was_named() {
    let files = [small_file(), large_file()];
    let mut b = Bench::new(81, 3, &files);
    let before = b.shared.state.get();
    let asked = b.shared.calls.get();
    let mut longer = files[0].clone();
    longer.push(0);
    assert_eq!(b.begin(1, 1, &longer, 40, 0), NOT_ALLOWED);
    assert_eq!(b.shared.calls.get(), asked);
    b.nothing_left(&before);
    let shorter = &files[0][..files[0].len() - 1];
    for (wanted, sent) in [
        (&files[0], &files[1][..]),
        (&files[1], &files[0][..]),
        (&files[0], &longer[..]),
        (&files[0], shorter),
    ] {
        assert_eq!(b.begin_as(1, 1, (sent.len(), wanted), (40, 0)), DONE);
        assert_eq!(b.send(1, 1, sent), NOT_ALLOWED);
        assert_eq!(b.ask(1, STEP, &[1], &[]).0, REFUSED);
        b.end(1, 1);
        b.nothing_left(&before);
    }
    assert!(whole_life(&mut b, &files[1]));
}

/// Whoever started the loader gets a way into a cell of another asker's:
/// into that very one, of that very file, all of it, and before it runs.
#[test]
fn a_way_into_a_cell_is_for_the_very_file() {
    let files = [small_file(), large_file()];
    let mut b = Bench::new(80, 3, &files);
    let before = b.shared.state.get();
    let file = &files[0];
    assert_eq!(b.begin(4, 7, file, 10, 0), DONE);
    let account = b.row(4, 7).account;
    let good = open(4, 7, account, file);
    let refused = |b: &mut Bench, badge, words: &[u64]| {
        let state = (b.row(4, 7).count, b.row(4, 7).next, everything(b));
        assert_eq!(b.ask(badge, OPEN, words, &[]).0, REFUSED, "{words:x?}");
        let row = b.row(4, 7);
        assert_eq!((row.count, row.next), (state.0, state.1));
        assert_eq!(everything(b), state.2);
    };
    // Not all of the file is there.
    refused(&mut b, ABOVE, &good);
    assert_eq!(b.send(4, 7, file), DONE);
    // Another of the same asker's with another file, and one of another
    // asker's with the same name.
    assert_eq!(b.begin(4, 8, &files[1], 10, 0), DONE);
    assert_eq!(b.send(4, 8, &files[1]), DONE);
    let others = b.row(4, 8).account;
    assert_eq!(b.begin(5, 7, &files[1], 10, 0), DONE);
    assert_eq!(b.send(5, 7, &files[1]), DONE);
    for badge in [4, 5, 0, u64::MAX] {
        refused(&mut b, badge, &good);
    }
    for (n, word) in [
        (0, 5),
        (0, ABOVE),
        (1, 8),
        (1, 9),
        (2, others),
        (2, 0),
        (3, 99),
        (3, good[3] | 1 << 32),
        (4, good[4] ^ 1),
        (7, good[7] ^ 1 << 63),
    ] {
        let mut words = good.clone();
        words[n] = word;
        refused(&mut b, ABOVE, &words);
    }
    refused(&mut b, ABOVE, &good[..7]);
    refused(&mut b, ABOVE, &[&good[..], &[0]].concat());
    refused(&mut b, ABOVE, &open(4, 8, others, file));
    let words = open(5, 7, b.row(5, 7).account, file);
    refused(&mut b, ABOVE, &words);

    // The space, which is not for one with a way to its account.
    let space = [7, Given::Space.raw().into(), 0];
    assert_eq!(b.ask(4, GIVE, &space, &[]).0, DONE);
    assert_eq!(b.ask(4, GIVE, &space, &[]).0, REFUSED);
    // The same way again to who asks again.
    let first = b.row(4, 7).next;
    let mut ways = Vec::new();
    for _ in 0..2 {
        assert_eq!(b.ask(ABOVE, OPEN, &good, &[]), (DONE, vec![first.into()]));
        let (slot, how) = b.gave.unwrap();
        assert_eq!(how, Transfer::Copy(Rights::WRITE));
        let at = b.gate.resolve(slot.raw()).unwrap();
        let cnode = b.gate.cap(at).unwrap().object;
        ways.push(cnode);
    }
    assert_eq!(ways[0], ways[1]);
    // The root task puts it there itself.
    let thing = b.gate.fresh(object(ObjectType::CNode, 7, 0, None));
    b.gate.hang(place(ways[0], first), thing, 77, false, None);
    assert_eq!(b.row(4, 7).next, first + 1);

    let (time, parent) = (
        b.thing(ObjectType::SchedContext),
        b.thing(ObjectType::Endpoint),
    );
    assert_eq!(b.run(4, 7, 0, time, parent), DONE);
    refused(&mut b, ABOVE, &good);
    let (words, slots, cells) = b.record(4, 7);
    let record = Record::read(&words).unwrap();
    assert_eq!(
        record.given(Given::DeviceBox),
        Some((SlotAddr::root(first), 0))
    );
    let (at, _) = record.given(Given::Space).unwrap();
    assert_eq!(slots[&at.index()].object, cells);
    assert!(!slots[&at.index()].owner);
    for (badge, name) in [(4, 7), (4, 8), (5, 7)] {
        b.end(badge, name);
    }
    b.nothing_left(&before);
}

#[test]
fn whoever_has_a_way_to_its_account_has_no_space() {
    let file = small_file();
    let mut b = Bench::new(81, 1, core::slice::from_ref(&file));
    assert_eq!(b.begin(1, 1, &file, 40, 1), DONE);
    let space = [1, Given::Space.raw().into(), 0];
    assert_eq!(b.ask(1, GIVE, &space, &[]).0, REFUSED);
}

/// Nor is what its own slots have no room for, however much its record has.
#[test]
fn what_there_is_no_slot_for_is_not_taken() {
    let file = small_file();
    let mut b = Bench::new(84, 1, core::slice::from_ref(&file));
    let bell = b.thing(ObjectType::Notification);
    let mut words = vec![1, file.len() as u64, 40, 4, 14, 0];
    words.extend(hash_words(&file));
    assert_eq!(b.ask(1, BEGIN, &words, &[]).0, DONE);
    assert_eq!(b.send(1, 1, &file), DONE);
    // Sixteen, without the kernel's and the way to its parent.
    let words = [1, u64::from(Given::Service.raw()), 3];
    for _ in 0..14 {
        assert_eq!(b.ask(1, GIVE, &words, &[bell]).0, DONE);
    }
    assert_eq!(b.ask(1, GIVE, &words, &[bell]).0, REFUSED);
}

/// One more than there is room for is refused to the root task too.
#[test]
fn a_full_cell_has_no_way_in() {
    let file = small_file();
    let mut b = Bench::new(82, 1, core::slice::from_ref(&file));
    let bell = b.thing(ObjectType::Notification);
    assert_eq!(b.begin(1, 1, &file, 40, 0), DONE);
    assert_eq!(b.send(1, 1, &file), DONE);
    for _ in 0..MOST_ENTRIES - 2 {
        let words = [1, u64::from(Given::Service.raw()), 3];
        assert_eq!(b.ask(1, GIVE, &words, &[bell]).0, DONE);
    }
    let words = open(1, 1, b.row(1, 1).account, &file);
    assert_eq!(b.ask(ABOVE, OPEN, &words, &[]).0, REFUSED);
}

/// What a cell shares with another it is given as a frame, which outlives it.
#[test]
fn what_is_shared_is_a_frame_that_stays() {
    let file = small_file();
    let mut b = Bench::new(83, 1, core::slice::from_ref(&file));
    let frame = b.thing(ObjectType::Frame);
    assert_eq!(b.begin(1, 1, &file, 40, 0), DONE);
    assert_eq!(b.send(1, 1, &file), DONE);
    let number = shared_number(With::Client(3), 16);
    let give = [1, Given::Shared.raw().into(), number];
    assert_eq!(b.ask(1, GIVE, &give, &[]).0, REFUSED);
    assert_eq!(b.ask(1, GIVE, &give, &[frame]).0, DONE);
    let (time, parent) = (
        b.thing(ObjectType::SchedContext),
        b.thing(ObjectType::Endpoint),
    );
    assert_eq!(b.run(1, 1, 0, time, parent), DONE);
    let (words, slots, _) = b.record(1, 1);
    let record = Record::read(&words).unwrap();
    let shared = Region::of_record(&record, With::Client(3)).unwrap();
    assert_eq!(shared.bits, 16);
    let has = &slots[&shared.frame.slot().index()];
    assert_eq!((has.object, has.owner), (frame, false));
    // By nobody else's number, nor the same one of a service.
    for with in [With::Client(2), With::Service(3)] {
        assert_eq!(Region::of_record(&record, with), None);
    }
    let all: Vec<_> = Region::with_clients(&record).collect();
    assert_eq!(all, [(3, shared)]);
    b.end(1, 1);
    assert!(b.gate.objects.borrow().contains_key(&frame));
}

/// Its thread is bound to what it listens to before it runs, and to one; a
/// secret has no capability.
#[test]
fn a_cell_listens_from_its_start() {
    let file = small_file();
    let mut b = Bench::new(84, 1, core::slice::from_ref(&file));
    let [bell, other] = [(); 2].map(|()| b.thing(ObjectType::Notification));
    let give = |what: Given, number| [1, u64::from(what.raw()), number];
    assert_eq!(b.begin(1, 1, &file, 40, 0), DONE);
    assert_eq!(b.send(1, 1, &file), DONE);
    let listens = give(Given::Listens, 3);
    assert_eq!(b.ask(1, GIVE, &listens, &[]).0, REFUSED);
    assert_eq!(b.ask(1, GIVE, &listens, &[bell]).0, DONE);
    assert_eq!(b.ask(1, GIVE, &listens, &[other]).0, REFUSED);
    assert_eq!(b.ask(1, GIVE, &give(Given::Rings, 4), &[other]).0, DONE);
    assert_eq!(b.ask(1, GIVE, &give(Given::Secret, 5), &[other]).0, REFUSED);
    for half in [5, 6] {
        assert_eq!(b.ask(1, GIVE, &give(Given::Secret, half), &[]).0, DONE);
    }
    let making = b.row(1, 1).making.as_ref().unwrap();
    let thread = b.gate.resolve(making.thread.slot().raw()).unwrap();
    let thread = b.gate.cap(thread).unwrap().object;
    let (time, parent) = (
        b.thing(ObjectType::SchedContext),
        b.thing(ObjectType::Endpoint),
    );
    assert_eq!(b.run(1, 1, 0, time, parent), DONE);
    assert_eq!(b.gate.objects.borrow()[&thread].thread.bound, Some(bell));
    let (words, slots, _) = b.record(1, 1);
    let record = Record::read(&words).unwrap();
    for (what, number, is) in [(Given::Listens, 3, bell), (Given::Rings, 4, other)] {
        let (slot, with) = record.given(what).unwrap();
        let has = &slots[&slot.index()];
        assert_eq!((with, has.object, has.owner), (number, is, false));
    }
    let secret = columen_rt::secret::Secret::of_record(&record).unwrap();
    assert_eq!(secret.0, [5, 6]);
    b.end(1, 1);
    assert!(b.gate.objects.borrow().contains_key(&bell));
}
