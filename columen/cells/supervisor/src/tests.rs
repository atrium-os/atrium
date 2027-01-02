//! The supervisor with the real loader, memory manager and scheduler
//! behind it, all over the small kernel (`columen-small`). The cells
//! it starts are played: they say what they should, or anything. What
//! each one holds is held against the plan, slot by slot, after every
//! step.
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
use crate::calls::{CUT_OFFS, DONE_SO, EVENTS, LIST, RESTART, START, STATE, STOP};
use crate::events::Event;
use crate::manage::{How, Request, MOST_NAME, RATE};
use crate::plan::{Again, Machine, Program, Serves, Time, Uses, EVERYBODY, MOST_USES};
use columen_abi::boot::{Info, Memory};
use columen_abi::{buffer as at, MessageInfo, ObjectType, Taking, Transfer, Trap, REPLIED};
use columen_loader as loader;
use columen_loader::client::Named;
use columen_memory as memory;
use columen_memory::calls::OPENER;
use columen_memory::client::Opener;
use columen_rt::badge::ALL_RIGHTS;
use columen_rt::buffer::{Buffer, WORDS as BUFFER_WORDS};
use columen_rt::cap::Frame;
use columen_rt::memory::Untypeds;
use columen_rt::sheets::{Paper, Sheets, SHEET};
use columen_rt::slots::Slots;
use columen_rt::window::Fill;
use columen_rt::Registers;
use columen_scheduler as scheduler;
use columen_scheduler::calls::ANY;
use columen_scheduler::{Bounds, Manifest};
use columen_sha256::Sha256;
use columen_small::*;
use core::sync::atomic::{AtomicU64, Ordering};
use std::boxed::Box;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::vec::Vec;
use std::{assert, assert_eq, vec};

/// Counts of the time counter in a second.
const HZ: u64 = 1_000_000;
const MILLI: u64 = HZ / 1000;
/// How long a server keeps the time of its start beside its reserve.
const LEFT: u64 = 100 * MILLI;

fn leak<T>(t: T) -> &'static mut T {
    Box::leak(Box::new(t))
}

// ---- the window -----------------------------------------------------------

type Bytes = Rc<RefCell<BTreeMap<Id, Vec<u8>>>>;

/// The loader's window: what is written is kept by the frame it went to.
struct Page {
    gate: &'static Small,
    bytes: Bytes,
}

impl Page {
    fn of(&self, frame: Cap<Frame>) -> Id {
        let at = self.gate.resolve(frame.slot().raw()).unwrap();
        self.gate.cap(at).unwrap().object
    }
}

impl Fill for Page {
    fn frame<const N: usize, const S: usize>(
        &mut self,
        memory: &Untypeds<N>,
        slots: &mut Slots<S>,
        bits: u8,
        _: &[u8],
    ) -> Result<Cap<Frame>, Error> {
        memory.make(&Kernel::new(self.gate), slots, bits)
    }
}

impl Paper for Page {
    fn write(&mut self, sheets: &Sheets, at: u64, bytes: &[u8]) -> Result<(), Error> {
        for (n, byte) in (at as usize..).zip(bytes) {
            let id = self.of(sheets.frame_on_a_host(n / SHEET).unwrap());
            let mut all = self.bytes.borrow_mut();
            all.entry(id).or_insert_with(|| vec![0; SHEET])[n % SHEET] = *byte;
        }
        Ok(())
    }

    fn read(&mut self, sheets: &Sheets, at: u64, into: &mut [u8]) -> Result<(), Error> {
        for (n, byte) in (at as usize..).zip(into) {
            let id = self.of(sheets.frame_on_a_host(n / SHEET).unwrap());
            *byte = self.bytes.borrow()[&id][n % SHEET];
        }
        Ok(())
    }
}

// ---- the machine ----------------------------------------------------------

/// The loader's root CNode is [`CLIENTS`]; in it:
const HERE: u32 = 1;
const TO_MANAGER: u32 = 2;
const EXEC: u32 = 3;
const TRAP: u32 = 4;
const LANDING: u32 = 7;
/// The supervisor's:
const TO_LOADER: u32 = 2;
const TO_SCHEDULER_: u32 = 3;
const HEARS: u32 = 4;
const SPARE: u32 = 5;
const MEMORY: u32 = 6;
/// To the root task, and to whoever manages the devices.
const ABOVE: u32 = 7;
const TO_DEVICES: u32 = 8;
const NAMES: u32 = 10;
const REPLIES: u32 = 50;
const REGIONS: u32 = 90;
const ROWS_AT: u32 = 100;
/// The supervisor's number with the loader.
const BADGE: u64 = 4;

/// What goes wrong with one of the supervisor's own traps.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Trouble {
    /// It is not done.
    Not,
    /// It is done, and a call's answer does not come. (A method's always
    /// does.)
    Lost,
}

struct World {
    small: &'static Small,
    loader: RefCell<loader::Loader<'static, Small, Page>>,
    scheduler: RefCell<scheduler::Scheduler<'static, Small>>,
    /// The supervisor's message buffer.
    buffer: [AtomicU64; BUFFER_WORDS],
    now: &'static Cell<u64>,
    /// After so many traps, this.
    trouble: Cell<Option<(u32, Trouble)>>,
    /// Whether a lost answer is waited for until the deadline.
    waits_out: Cell<bool>,
    /// How many there were, and whether that came to pass.
    traps: Cell<u32>,
    /// Who is held by which Reply object: a thread, or somebody else.
    held: RefCell<BTreeMap<Id, Id>>,
    /// Who says next that it is ready: a thread and its badge.
    says: Cell<Option<(Id, u64)>>,
    /// What was asked of the loader but for files: the label and words.
    asked: RefCell<Vec<(u16, Vec<u64>)>>,
    /// Who was held and told which file is wanted.
    wanted: Cell<Option<(Id, [u64; 6])>>,
    /// Who was answered that waited: the label and words.
    late: RefCell<Vec<(Id, u16, [u64; 6])>>,
    /// The root CNodes.
    supervisor: Id,
    schedulers: Id,
    /// The endpoints.
    to_loader: Id,
    to_scheduler: Id,
    to_supervisor: Id,
    names: Vec<Id>,
    /// The root task and whoever manages the devices.
    others: device_tests::Others,
}

impl World {
    fn word(&self, n: u16) -> u64 {
        self.buffer[usize::from(n)].load(Ordering::Relaxed)
    }

    /// The capabilities of a message, as they travel.
    fn sent(&self, info: MessageInfo) -> Vec<(Place, Capability, Rights)> {
        let one = |n: u16| {
            let from = self.small.resolve(self.word(at::GIVEN + 2 * n)).unwrap();
            let how = Transfer::from_raw(self.word(at::GIVEN + 2 * n + 1)).unwrap();
            let Transfer::Copy(rights) = how else {
                panic!("the supervisor gives nothing away");
            };
            (from, self.small.cap(from).unwrap(), rights)
        };
        (0..u16::from(info.caps())).map(one).collect()
    }

    fn call_loader(&self, badge: u64, r: &mut Registers) {
        let info = MessageInfo::from_raw(r.info).unwrap();
        for (n, (from, cap, rights)) in (0..).zip(self.sent(info)) {
            if cap.object == self.to_supervisor {
                assert_eq!(rights, Rights::WRITE);
                assert_ne!(cap.badge, 0);
            } else if self.names.contains(&cap.object) && cap.badge == 0 {
                assert_eq!(rights, Rights::READ, "a server that can call itself");
            } else if self.small.objects.borrow()[&cap.object].kind == ObjectType::Frame {
                assert_eq!(rights, Rights::READ.union(Rights::WRITE));
                assert!((REGIONS..ROWS_AT).contains(&from.index));
            } else if self.small.objects.borrow()[&cap.object].kind == ObjectType::Endpoint {
                assert_eq!(rights, Rights::WRITE.union(Rights::GRANT));
                assert_ne!(cap.badge, 0, "a way to the scheduler itself");
            }
            let to = place(CLIENTS, LANDING + n);
            self.small
                .hang(to, cap.object, cap.badge, false, Some(from));
        }
        let mut words = [0; loader::WORDS];
        for (n, word) in words.iter_mut().enumerate().take(info.words().into()) {
            *word = match n.checked_sub(6) {
                None => r.words[n],
                Some(beyond) => self.word(beyond as u16),
            };
        }
        if info.label() != loader::calls::FILE {
            let said = words[..usize::from(info.words())].to_vec();
            self.asked.borrow_mut().push((info.label(), said));
        }
        self.others.see(info.label(), words[0]);
        self.small.root.set(CLIENTS);
        let answer = self.loader.borrow_mut().handle(&loader::Request {
            badge,
            label: info.label(),
            count: info.words().into(),
            words,
            caps: info.caps(),
        });
        self.small.root.set(self.supervisor);
        self.others.begun(info.label(), words[0], &answer);
        Small::answer(r, None, answer.label, answer.words(), 0);
    }

    fn call_scheduler(&self, badge: u64, r: &mut Registers) -> scheduler::Answer {
        let info = MessageInfo::from_raw(r.info).unwrap();
        self.small.root.set(self.schedulers);
        let answer = self.scheduler.borrow_mut().handle(&scheduler::Request {
            badge,
            label: info.label(),
            count: info.words().into(),
            words: r.words,
        });
        self.small.root.set(self.supervisor);
        let caps = u8::from(answer.gift.is_some());
        Small::answer(r, None, answer.label, answer.words(), caps);
        answer
    }

    /// A question to the scheduler that is nobody's in the test.
    fn times(&self, badge: u64) -> u64 {
        let mut r = Registers::of(Trap::Call);
        r.info = MessageInfo::new(scheduler::calls::STATE, 1, 0)
            .unwrap()
            .raw();
        let answer = self.call_scheduler(badge, &mut r);
        assert_eq!(answer.label, scheduler::calls::DONE);
        answer.words()[2]
    }
}

impl Gate for World {
    fn enter(&self, r: &mut Registers) {
        self.small.root.set(self.supervisor);
        self.now.set(self.now.get() + 3);
        let trouble = match self.trouble.get() {
            Some((0, how)) => {
                self.trouble.set(None);
                Some(how)
            }
            other => {
                self.trouble.set(other.map(|(n, how)| (n - 1, how)));
                None
            }
        };
        self.traps.set(self.traps.get() + 1);
        let there = |raw| {
            let at = self.small.resolve(raw);
            at.and_then(|at| self.small.cap(at))
        };
        if r.trap == Trap::Recv.raw() {
            let reply = there(r.second).unwrap().object;
            // Somebody speaks at the last moment, just when something else
            // is due.
            let now = self.now.get();
            let last = r.timeout.min(now + 100 * MILLI);
            let Some((who, badge)) = self.says.take() else {
                self.now.set(now.max(last.min(now + MILLI)));
                r.trap = u64::from(Status::TimedOut.raw());
                return;
            };
            let before = self.held.borrow_mut().insert(reply, who);
            assert_eq!(before, None, "it cannot receive with that");
            self.now.set(now.max(last));
            Small::answer(r, None, READY, &[], 0);
            r.capability = badge;
            return;
        }
        if r.trap == Trap::ReplyRecv.raw() {
            let reply = there(r.capability).unwrap().object;
            let there = self.held.borrow_mut().remove(&reply);
            self.others.answered(there);
            if let Some(who) = there.filter(|who| *who >= MANAGES) {
                let label = MessageInfo::from_raw(r.info).unwrap().label();
                self.late.borrow_mut().push((who, label, r.words));
            }
            let label = MessageInfo::from_raw(r.info).unwrap().label();
            if let Some(who) = there.filter(|_| label == crate::calls::WANTED) {
                self.wanted.set(Some((who, r.words)));
            }
            r.trap = match there {
                Some(_) => u64::from(Status::NotReady.raw()) | REPLIED,
                None => u64::from(Status::ReplyUsed.raw()),
            };
            return;
        }
        let to = there(r.capability).ok();
        let to = to.filter(|c| self.small.objects.borrow()[&c.object].kind == ObjectType::Endpoint);
        let Some(to) = to.filter(|_| r.trap == Trap::Call.raw()) else {
            if trouble == Some(Trouble::Not) && r.trap == Trap::Call.raw() {
                Small::answer(r, Some(Status::NoMemory), 0, &[], 0);
                return;
            }
            return self.small.enter(r);
        };
        let now = self.now.get();
        // Whoever starts cells has longer than one of them: a start is
        // lost when that is over.
        let theirs = to.object == self.to_loader || to.object == self.to_scheduler;
        let most = if theirs { 10 * HZ } else { HZ };
        assert!(r.timeout > now && r.timeout <= now + most, "no deadline");
        assert!(!theirs || r.timeout > now + 5 * HZ, "no time to answer");
        if trouble == Some(Trouble::Not) {
            Small::answer(r, Some(Status::TimedOut), 0, &[], 0);
            return;
        }
        if to.object == self.to_loader {
            self.call_loader(to.badge, r);
        } else if !self.others.are_asked(&to, r) {
            assert_eq!(to.object, self.to_scheduler, "it calls a cell");
            let taking = Taking::from_raw(self.word(at::TAKING)).unwrap();
            let into = self.word(at::TAKEN);
            let answer = self.call_scheduler(to.badge, r);
            if let Some(gift) = answer.gift.filter(|_| trouble.is_none()) {
                assert!(taking.slots() == 1 && taking.kind(ObjectType::SchedContext));
                let from = place(self.schedulers, gift.index());
                let context = self.small.cap(from).unwrap().object;
                let into = self.small.resolve(into).unwrap();
                self.small.hang(into, context, 0, false, Some(from));
            }
        }
        if trouble == Some(Trouble::Lost) {
            if self.waits_out.get() {
                self.now.set(r.timeout);
            }
            Small::answer(r, Some(Status::TimedOut), 0, &[], 0);
        }
    }
}

/// The memory manager as the loader meets it.
fn manager(small: &'static Small, buffer: &'static [AtomicU64; BUFFER_WORDS]) -> Id {
    let words = leak(boot(&[25, 27]));
    let info = Info::read(words).unwrap();
    for block in info.entries::<Memory>() {
        small.put(block.slot, ObjectType::Untyped, block.bits, block.base);
    }
    let [chunks, held, endpoint, reply, root] = [10, 11, 12, 13, 14];
    small.put(chunks, ObjectType::CNode, memory::CHUNKS_BITS, 0);
    small.put(held, ObjectType::CNode, memory::HELD_BITS, 0);
    small.put(endpoint, ObjectType::Endpoint, 0, 0);
    small.put(reply, ObjectType::Reply, 0, 0);
    small.hang(place(ROOT, root), ROOT, 0, false, None);
    let own = memory::Own {
        root: Cap::at(SlotAddr::root(root)),
        chunks: Cap::at(SlotAddr::root(chunks)),
        held: Cap::at(SlotAddr::root(held)),
        endpoint: Cap::at(SlotAddr::root(endpoint)),
        reply: Cap::at(SlotAddr::root(reply)),
        landing: 15,
    };
    let (mut manager, _) = memory::Manager::over(
        Kernel::new(small),
        own,
        Slots::of_boot(&info).unwrap(),
        &Untypeds::of_boot(&info).unwrap(),
        leak(vec![memory::Chunk::EMPTY; 100]),
        leak(vec![memory::Account::EMPTY; memory::MOST_ACCOUNTS]),
    );
    let word = |n: u16| buffer[usize::from(n)].load(Ordering::Relaxed);
    *small.server.borrow_mut() = Some(Box::new(move |g, badge, r| {
        let info = MessageInfo::from_raw(r.info).unwrap();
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
            let held = g.cap(place(ROOT, 11)).unwrap().object;
            g.moved(place(held, memory::HANDOUT), into.unwrap())
                .unwrap();
            while manager.settle(&answer, true).is_err() {}
        }
        g.root.set(CLIENTS);
        Small::answer(r, None, answer.label, answer.words(), u8::from(gives));
    }));
    let id = small.cap(place(ROOT, endpoint)).unwrap().object;
    let above = Some(place(ROOT, endpoint));
    small.hang(place(CLIENTS, TO_MANAGER), id, OPENER | 2, false, above);
    id
}

/// A program of one page, of which no two are the same.
fn file(n: u8, length: usize) -> Program {
    let mut f = vec![0u8; 120];
    f[..7].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1]);
    f[16] = 2;
    f[18] = if cfg!(target_arch = "aarch64") {
        183
    } else {
        62
    };
    let low = columen_place::making::ROOM.0;
    f[24..32].copy_from_slice(&low.to_le_bytes());
    f[32] = 64;
    f[54] = 56;
    f[56] = 1;
    f[64] = 1;
    f[68] = 5;
    for (to, word) in [
        (72, 120),
        (80, low),
        (96, length as u64),
        (104, length as u64),
    ] {
        f[to..to + 8].copy_from_slice(&u64::to_le_bytes(word));
    }
    f.extend((0..length).map(|i| (i as u8).wrapping_mul(7).wrapping_add(n)));
    let named = Named {
        length: f.len(),
        hash: Sha256::of(&f),
    };
    Program {
        named,
        bytes: Some(f.leak()),
    }
}

// ---- the plan -------------------------------------------------------------

const STORE: usize = 3;
const NAMER: usize = 2;
const ODD: usize = 4;

/// An app that uses both services, one that uses the store alone, a
/// namer that uses the store, the store, and one that is not started
/// again. The clients come first.
fn plan() -> &'static Plan {
    // With rights and without: nothing here goes by them but the badge.
    let uses = |names: &[(&'static str, u32, u8)]| -> &'static [Uses] {
        let one = |(n, (name, rights, shares)): (usize, &(&'static str, u32, u8))| Uses {
            name,
            number: n as u32 + 1,
            rights: *rights,
            // Whoever has room to map it shares some with each service.
            shares: *shares,
        };
        names.iter().enumerate().map(one).collect::<Vec<_>>().leak()
    };
    let serves = |name| {
        Some(Serves {
            name,
            takes: Taking::new(1, false, false, 1 << ObjectType::Frame.raw()).unwrap(),
            patience: 700,
            most: EVERYBODY,
        })
    };
    let shared = Time {
        class: Class::Shared,
        budget: 4_000,
        period: 4_000,
    };
    let reserve = Time {
        class: Class::Reserve,
        budget: 1_000,
        period: 20_000,
    };
    let app = Entry {
        name: "app",
        file: file(0, 3000),
        limit: 4,
        slot_bits: 5,
        stack_bits: 14,
        account: true,
        memory: false,
        time: shared,
        asks: Manifest {
            window: true,
            deadlines: 10,
            most: 5,
        },
        serves: None,
        uses: uses(&[("namer", 0, 0), ("store", ALL_RIGHTS, 0)]),
        again: Again::Mostly,
        fetches: false,
        devices: plan::Devices::None,
        stops: false,
        interrupts: 0,
        transfers: false,
        listens: None,
        secret: false,
    };
    let server = Entry {
        time: reserve,
        asks: Manifest::default(),
        account: false,
        memory: true,
        ..app
    };
    let entries = [
        app,
        Entry {
            name: "honest",
            file: file(1, 2500),
            account: false,
            memory: true,
            uses: uses(&[("store", 1 << 7, 12)]),
            ..app
        },
        Entry {
            name: "namer",
            file: file(2, 5000),
            serves: serves("namer"),
            uses: uses(&[("store", 0, 14)]),
            ..server
        },
        Entry {
            name: "store",
            file: file(3, 1),
            serves: serves("store"),
            uses: &[],
            ..server
        },
        Entry {
            name: "odd",
            file: file(4, 10),
            time: Time {
                class: Class::Deadline,
                budget: 1_000,
                period: 20_000,
            },
            asks: Manifest {
                window: false,
                deadlines: 6,
                most: 1,
            },
            uses: &[],
            again: Again::Never,
            ..app
        },
    ];
    let machine = Machine { spoken: &[23, 17] };
    leak(Plan::new(leak(entries), &machine).unwrap())
}

// ---- the bench ------------------------------------------------------------

/// A cell that runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Runs {
    thread: Id,
    root: Id,
    number: u64,
    /// Its entry.
    n: usize,
}

struct Bench {
    world: &'static World,
    small: &'static Small,
    plan: &'static Plan,
    supervisor: Supervisor<'static, World>,
    nobody: &'static Nobody,
    /// Copies that cells handed on: the slot in [`Bench::stash`] and the
    /// instance.
    handed: BTreeMap<u32, u64>,
    stash: Id,
    /// Every thread there was, with its number.
    seen: BTreeMap<Id, u64>,
    /// Which instance ran while which entry was down.
    without: BTreeSet<(u64, usize)>,
    /// The number of the last event looked at, and the last thing that
    /// happened to each entry.
    event: u64,
    last: BTreeMap<usize, Event>,
    free: u32,
}

fn supervisor(
    world: &'static World,
    plan: &'static Plan,
    nobody: &'static Nobody,
    starts: u64,
) -> Supervisor<'static, World> {
    let own = Own {
        root: Cap::at(SlotAddr::root(HERE)),
        above: Above(Cap::at(SlotAddr::root(ABOVE))),
        devices: plan
            .manager()
            .map(|_| Devices(Cap::at(SlotAddr::root(TO_DEVICES)))),
        loader: Loader(Cap::at(SlotAddr::root(TO_LOADER))),
        scheduler: Way(Cap::at(SlotAddr::root(TO_SCHEDULER_))),
        endpoint: Cap::at(SlotAddr::root(HEARS)),
        names: NAMES,
        replies: REPLIES,
        regions: REGIONS,
        nobody,
        first: ROWS_AT,
        starts,
        hz: HZ,
        secret: SECRET,
        now: leak(|| world.now.get()),
    };
    let k = Kernel::new(world).with(Buffer::over(&world.buffer));
    let rows = leak(vec![Row::NEW; plan.entries().len()]);
    let events = leak(vec![events::Ring::NEW; plan.entries().len()]);
    Supervisor::over(k, own, plan, rows, events).unwrap()
}

/// What a supervisor is told once more when it is started again.
const SECRET: Secret = Secret([11, 12]);

/// What the plan's cells share is made, by a supervisor that begins.
fn regions(small: &'static Small, root: Id, plan: &'static Plan) {
    for (at, region) in (REGIONS..ROWS_AT).step_by(3).zip(plan.regions()) {
        let (kind, bits) = match region.bits {
            plan::BELL => (ObjectType::Notification, 0),
            bits => (ObjectType::Frame, bits),
        };
        let one = small.fresh(object(kind, bits, 1 << 41, None));
        small.hang(place(root, at), one, 0, true, None);
    }
}

impl Bench {
    fn new(seed: u64) -> Bench {
        Bench::with(seed, plan())
    }

    fn with(seed: u64, plan: &'static Plan) -> Bench {
        Bench::at(seed, plan, Bounds::of(HZ))
    }

    /// With a scheduler that gives what is within these bounds.
    fn at(seed: u64, plan: &'static Plan, bounds: Bounds) -> Bench {
        let small: &'static Small = leak(Small::new(seed));
        let words: &'static [AtomicU64; BUFFER_WORDS] =
            leak([const { AtomicU64::new(0) }; BUFFER_WORDS]);
        manager(small, words);
        small.reader.set(Some(words));

        // The loader.
        let here = |n| place(CLIENTS, n);
        small.hang(here(HERE), CLIENTS, 0, false, None);
        for (slot, kind) in [(EXEC, ObjectType::ExecGrant), (TRAP, ObjectType::Frame)] {
            let mut thing = object(kind, 12, 1 << 50, None);
            thing.sealed = true;
            let id = small.fresh(thing);
            small.hang(here(slot), id, 0, false, None);
        }
        let hashes = plan.entries().iter().map(|e| e.file.named.hash);
        let own = loader::Own {
            root: Cap::at(SlotAddr::root(HERE)),
            manager: Opener(Cap::at(SlotAddr::root(TO_MANAGER))),
            exec: Cap::at(SlotAddr::root(EXEC)),
            trap_page: Cap::at(SlotAddr::root(TRAP)),
            endpoint: Cap::at(SlotAddr::root(5)),
            reply: Cap::at(SlotAddr::root(6)),
            landing: LANDING,
            first: 16,
            allowed: leak(hashes.collect::<Vec<_>>()),
            until: &|| 7,
        };
        let page = Page {
            gate: small,
            bytes: Bytes::default(),
        };
        let loader = loader::Loader::over(
            Kernel::new(small).with(Buffer::over(words)),
            own,
            page,
            leak((0..8).map(|_| loader::Row::EMPTY).collect::<Vec<_>>()),
            leak([0; loader::ROOM_FOR_PIECE]),
        );

        // The scheduler.
        let root = |bits| small.fresh(object(ObjectType::CNode, bits, 0, None));
        let schedulers = root(14);
        small.hang(place(schedulers, HERE), schedulers, 0, false, None);
        let control = small.fresh(object(ObjectType::SchedControl, 0, 0, None));
        small.hang(place(schedulers, 2), control, 0, false, None);
        for n in 0..40 {
            let id = small.fresh(object(ObjectType::SchedContext, 0, 0, None));
            small.hang(place(schedulers, 10 + n), id, 0, true, None);
        }
        let now: &'static Cell<u64> = leak(Cell::new(HZ));
        let own = scheduler::Own {
            root: Cap::at(SlotAddr::root(HERE)),
            control: Cap::at(SlotAddr::root(2)),
            endpoint: Cap::at(SlotAddr::root(3)),
            reply: Cap::at(SlotAddr::root(4)),
            first: 10,
            spoken: &[13, 7],
            front: &[10, 10],
            bounds,
            now: leak(|| now.get()),
        };
        let scheduler = scheduler::Scheduler::over(
            Kernel::new(small).with(Buffer::over(&small.words)),
            own,
            leak(vec![scheduler::Row::EMPTY; 40]),
            leak(vec![scheduler::shares::Share::EMPTY; 40]),
        );

        // The supervisor.
        let supervisor_root = root(14);
        let here = |n| place(supervisor_root, n);
        small.hang(here(HERE), supervisor_root, 0, false, None);
        let endpoint = || small.fresh(object(ObjectType::Endpoint, 0, 0, None));
        let [to_loader, to_scheduler, to_supervisor] = [endpoint(), endpoint(), endpoint()];
        small.hang(here(TO_LOADER), to_loader, BADGE, false, None);
        small.hang(here(TO_SCHEDULER_), to_scheduler, 0, true, None);
        small.hang(here(HEARS), to_supervisor, 0, true, None);
        let mut names = Vec::new();
        for (n, entry) in (0..).zip(plan.entries()) {
            let id = endpoint();
            names.push(id);
            if entry.serves.is_some() {
                small.hang(here(NAMES + n), id, 0, true, None);
            }
        }
        for n in 0..plan.entries().len() as u32 + 2 {
            let id = small.fresh(object(ObjectType::Reply, 0, 0, None));
            small.hang(here(REPLIES + n), id, 0, true, None);
        }
        let above = endpoint();
        small.hang(here(ABOVE), above, 1, false, None);
        if let Some(m) = plan.manager() {
            small.hang(here(TO_DEVICES), names[m], devices::SUPERVISOR, false, None);
        }
        regions(small, supervisor_root, plan);
        let spare = root(4);
        small.hang(here(SPARE), spare, 0, true, None);
        let block = small.fresh(object(ObjectType::Untyped, 20, 1 << 40, None));
        small.hang(here(MEMORY), block, 0, true, None);
        let world: &'static World = leak(World {
            small,
            loader: RefCell::new(loader),
            scheduler: RefCell::new(scheduler),
            buffer: [const { AtomicU64::new(0) }; BUFFER_WORDS],
            now,
            trouble: Cell::new(None),
            waits_out: Cell::new(false),
            traps: Cell::new(0),
            held: RefCell::default(),
            says: Cell::new(None),
            asked: RefCell::default(),
            late: RefCell::default(),
            wanted: Cell::new(None),
            supervisor: supervisor_root,
            schedulers,
            to_loader,
            to_scheduler,
            to_supervisor,
            others: device_tests::Others::new(above, plan, &names),
            names,
        });
        let mut memory: Untypeds<1> = Untypeds::none();
        memory.add(Cap::at(SlotAddr::root(MEMORY)), 20);
        let mut slots: Slots<1> = Slots::of_cnode(SPARE, 4).unwrap();
        let nobody = Nobody::make(&Kernel::new(world), &memory, &mut slots).unwrap();
        let nobody: &'static Nobody = leak(nobody);
        Bench {
            world,
            small,
            plan,
            supervisor: supervisor(world, plan, nobody, 0),
            nobody,
            handed: BTreeMap::new(),
            stash: root(14),
            seen: BTreeMap::new(),
            without: BTreeSet::new(),
            event: 0,
            last: BTreeMap::new(),
            free: 1,
        }
    }

    fn now(&self) -> u64 {
        self.world.now.get()
    }

    fn cells(&self) -> Vec<Runs> {
        let objects = self.small.objects.borrow();
        let threads = objects.iter().filter(|(_, o)| o.thread.runs);
        let runs = threads.map(|(id, o)| {
            let (to, number) = o.thread.faults.unwrap();
            assert_eq!(to, self.world.to_supervisor);
            Runs {
                thread: *id,
                root: o.thread.root.unwrap(),
                number,
                n: (number % 32) as usize,
            }
        });
        runs.collect()
    }

    fn cell(&self, n: usize) -> Option<Runs> {
        self.cells().into_iter().find(|c| c.n == n)
    }

    fn within(&self, cnode: Id) -> BTreeMap<u32, Capability> {
        let caps = self.small.caps.borrow();
        let within = caps.range(place(cnode, 0)..place(cnode + 1, 0));
        within.map(|(p, c)| (p.index, c.clone())).collect()
    }

    /// One step: until when the supervisor would listen.
    fn step(&mut self) -> u64 {
        let until = self.supervisor.step();
        self.look();
        until
    }

    /// Steps until nothing is due.
    fn settle(&mut self) -> u64 {
        for _ in 0..5_000 {
            let until = self.step();
            if until != NO_WAIT {
                let early = self.supervisor.rows.iter().any(|row| row.early);
                assert!(!early || until != FOREVER, "it never ends that time");
                return until;
            }
        }
        panic!("it always has something to do");
    }

    /// The thread, or somebody else, says something with this badge.
    fn say(&mut self, who: Id, badge: u64, said: Said) -> Do {
        let reply = self.supervisor.own.replies + self.supervisor.reply;
        let reply = self.small.cap(place(self.world.supervisor, reply)).unwrap();
        self.threads_gone();
        let mut held = self.world.held.borrow_mut();
        assert!(
            !held.contains_key(&reply.object),
            "it cannot receive with that"
        );
        assert!(!held.values().any(|w| *w == who), "who is held speaks");
        let done = self.supervisor.hear(badge, said);
        if done == Do::Hold {
            held.insert(reply.object, who);
        }
        drop(held);
        self.look();
        done
    }

    /// A Reply object lets go of a thread that is gone.
    fn threads_gone(&self) {
        let objects = self.small.objects.borrow();
        let mut held = self.world.held.borrow_mut();
        held.retain(|_, who| *who >= STRANGER || objects.contains_key(who));
    }

    /// Whoever may manage asks.
    fn manage(&mut self, who: Id, label: u16, first: u64) -> Do {
        let reply = self.supervisor.own.replies + self.supervisor.reply;
        let reply = self.small.cap(place(self.world.supervisor, reply)).unwrap();
        self.threads_gone();
        assert!(!self.world.held.borrow().contains_key(&reply.object));
        let done = self.supervisor.manage(Request {
            label,
            words: 1,
            caps: 0,
            first,
        });
        if done == Do::Hold {
            let before = self.world.held.borrow_mut().insert(reply.object, who);
            assert_eq!(before, None);
        }
        self.look();
        done
    }

    /// The same, a second after everything before: its words.
    fn managed(&mut self, label: u16, n: usize) -> Option<[u64; 6]> {
        self.world.now.set(self.now() + 1000 * MILLI);
        match self.manage(MANAGES, label, n as u64) {
            Do::Tell(told) if told.label == DONE_SO => Some(told.words),
            Do::Tell(told) => {
                assert_eq!((told.label, told.words), (REFUSED, [0; 6]));
                None
            }
            other => panic!("{other:?}"),
        }
    }

    fn says(&mut self, n: usize, said: Said) -> Do {
        let cell = self.cell(n).expect("it runs");
        self.say(cell.thread, cell.number, said)
    }

    /// Everybody that runs says that it is ready.
    fn all_ready(&mut self) {
        for cell in self.cells() {
            if matches!(self.supervisor.rows[cell.n].stage, Stage::Waiting(_)) {
                let epoch = self.supervisor.rows[cell.n].epoch;
                let whole = self.world.trouble.get().is_none();
                let said = self.says(cell.n, Said::Call(READY, 0, 0));
                // Only one that has a reserve needs others for it: if
                // it can't have that, it is started once more.
                let entry = &self.plan.entries()[cell.n];
                if whole || entry.time.class != Class::Reserve || said != Do::Hold {
                    assert_eq!(said, Do::Answer(HEARD, epoch));
                }
            }
        }
    }

    /// Up to where all that can run runs, is ready, and has no more than
    /// it is to have.
    fn all_up(&mut self) {
        for _ in 0..100 {
            self.settle();
            self.all_ready();
            let is = |row: &Row| matches!(row.stage, Stage::Ready | Stage::Down(_));
            let up = |row: &Row| is(row) && !row.early;
            if self.supervisor.rows.iter().all(up) {
                return;
            }
            let until = self.settle();
            if until != FOREVER {
                self.world.now.set(self.now().max(until));
            }
        }
        panic!("they never run: {:?}", self.supervisor.rows);
    }

    fn fault(&mut self, n: usize, first: Option<u64>) -> Do {
        let whom = first.unwrap_or(0);
        self.fault_by(n, whom, whom)
    }

    fn fault_by(&mut self, n: usize, whom: u64, caller: u64) -> Do {
        self.fault_at(n, (caller, whom, false))
    }

    /// It stops at this work, which the kernel says of its thread.
    fn fault_at(&mut self, n: usize, (caller, whom, answered): (u64, u64, bool)) -> Do {
        // The kernel says the badge that one came with.
        let entry = self.plan.entries().get((caller % 32) as usize);
        let name = self.plan.entries()[n].serves.map(|s| s.name);
        let uses = entry.and_then(|e| e.uses.iter().find(|uses| Some(uses.name) == name));
        let badge = InstanceBadge::new(caller, uses.map_or(0, |uses| uses.rights));
        let at_work = (badge.unwrap().raw(), whom, answered);
        let thread = self.cell(n).expect("it runs").thread;
        let mut objects = self.small.objects.borrow_mut();
        objects.get_mut(&thread).unwrap().thread.at_work = at_work;
        drop(objects);
        self.says(n, Said::Fault(0x1234))
    }

    /// A copy of something a cell has goes where the supervisor can't
    /// see it.
    fn hand_on(&mut self, cell: Runs, slot: u32) {
        let from = place(cell.root, slot);
        let Ok(cap) = self.small.cap(from) else {
            return;
        };
        self.small.hang(
            place(self.stash, self.free),
            cap.object,
            cap.badge,
            false,
            Some(from),
        );
        self.handed.insert(self.free, cell.number);
        self.free += 1;
    }

    fn badge(&self, n: usize, number: u64) -> u64 {
        // One that has a reserve has one time by it while it starts.
        let mut asks = self.plan.entries()[n].asks;
        asks.most = asks.most.max(1);
        Asker::of_cell(number, asks).badge()
    }

    /// The cell asks for a time of its own.
    fn asks(&mut self, cell: Runs, name: u64) -> bool {
        let badge = self.badge(cell.n, cell.number);
        let words = [name, Class::Shared.raw(), 4_000, 4_000, ANY];
        self.schedule(badge, scheduler::calls::ASK, &words)
    }

    /// Somebody else's call to the scheduler: whether it was done.
    fn schedule(&self, badge: u64, label: u16, words: &[u64]) -> bool {
        let mut r = Registers::of(Trap::Call);
        r.words[..words.len()].copy_from_slice(words);
        r.info = MessageInfo::new(label, words.len() as u8, 0).unwrap().raw();
        self.world.call_scheduler(badge, &mut r).label == scheduler::calls::DONE
    }

    /// Every event has the next number, and says of each entry how it is.
    fn events(&mut self) {
        while let Some(event) = self.supervisor.events.from(self.event + 1) {
            assert!(self.event == 0 || event.number == self.event + 1);
            assert!(event.at <= self.now());
            self.event = event.number;
            // To be cut off changes nothing of it.
            if !matches!(event.what, What::CutOff(..)) {
                self.last.insert((event.instance % 32) as usize, event);
            }
        }
        for (n, row) in self.supervisor.rows.iter().enumerate() {
            let last = self.last.get(&n).map(|e| (e.instance, e.what));
            match row.stage {
                Stage::Ready => assert_eq!(last, Some((row.number, What::Runs(row.epoch)))),
                Stage::Down(why) => {
                    // Before its first start it is said by its entry.
                    let number = row.number.max(n as u64);
                    assert_eq!(last, Some((number, What::Down(why))));
                }
                _ => assert!(last.is_none_or(|(_, what)| !matches!(what, What::Down(_)))),
            }
        }
    }

    /// What holds after every step.
    fn look(&mut self) {
        self.events();
        let cells = self.cells();
        let world = self.world;
        let mut entries = BTreeSet::new();
        for (server, row) in self.supervisor.rows.iter().enumerate() {
            if matches!(row.stage, Stage::Down(_)) {
                self.without
                    .extend(cells.iter().map(|cell| (cell.number, server)));
            }
        }
        for cell in &cells {
            assert!(entries.insert(cell.n), "two of {}", cell.n);
            // A number is one thread's, and grows.
            let before = self.seen.insert(cell.thread, cell.number);
            let others = self.seen.iter().filter(|(id, _)| **id != cell.thread);
            assert!(others.into_iter().all(|(_, n)| *n != cell.number));
            assert!(before.is_none_or(|n| n == cell.number));
            // Nothing else of an end begins before its thread is gone.
            let stage = self.supervisor.rows[cell.n].stage;
            let there = matches!(
                stage,
                Stage::Ready | Stage::Waiting(_) | Stage::Ending(Left::Device | Left::Cell, _)
            );
            assert!(there, "it runs still: {stage:?}");
            self.holds(cell);
        }
        // Whatever was handed on is of nobody that is gone, once the
        // next one is there.
        let stash = self.within(self.stash);
        self.handed.retain(|slot, _| stash.contains_key(slot));
        for number in self.handed.values() {
            let of = |cell: &&Runs| cell.n == (*number % 32) as usize;
            if let Some(cell) = cells.iter().find(of) {
                assert_eq!(cell.number, *number, "a dead one's way lives");
            }
        }
        // Whoever stopped has no time once its end is over. (The odd
        // one's is a deadline, which rests for a while.)
        for number in self.seen.values() {
            let n = (*number % 32) as usize;
            let row = &self.supervisor.rows[n];
            let over = row.number != *number || matches!(row.stage, Stage::Down(_));
            if over && n != ODD {
                assert_eq!(world.times(self.badge(n, *number)), 0, "times are left");
            }
        }
    }

    /// What a cell has is what its entry says, and nothing else.
    fn holds(&self, cell: &Runs) {
        let world = self.world;
        let entry = &self.plan.entries()[cell.n];
        let row = &self.supervisor.rows[cell.n];
        assert_eq!(row.number, cell.number);
        let mut slots: Vec<Capability> = self.within(cell.root).into_values().collect();
        if matches!(row.stage, Stage::Ending(..)) {
            // It may have lost its account by now, and has nothing new.
            return;
        }
        let mut take = |object: Id, badge: u64| {
            let one = slots
                .iter()
                .position(|c| (c.object, c.badge) == (object, badge));
            one.map(|n| slots.remove(n)).is_some_and(|c| !c.owner)
        };
        assert!(take(world.to_supervisor, cell.number), "no way back");
        let serves = take(world.names[cell.n], 0);
        assert_eq!(serves, entry.serves.is_some());
        let asks = take(world.to_scheduler, self.badge(cell.n, cell.number));
        assert_eq!(asks, entry.asks.most > 1);
        for (i, uses) in entry.uses.iter().enumerate() {
            let mut server = self.plan.entries().iter();
            let server = server.position(|e| e.serves.is_some_and(|s| s.name == uses.name));
            let server = server.unwrap();
            let badge = InstanceBadge::new(cell.number, uses.rights).unwrap();
            let has = take(world.names[server], badge.raw());
            let down = matches!(self.supervisor.rows[server].stage, Stage::Down(_));
            let cut = self.supervisor.cut_off();
            let cut = cut
                .filter(|c| c.client == cell.number)
                .any(|c| c.ways & 1 << i != 0);
            let due = row.cut & 1 << i != 0;
            // A way that was taken does not come back when the service
            // is started by hand: only the client's next start has it.
            let down = down || self.without.contains(&(cell.number, server));
            assert!(has || down || cut, "{} has lost {}", entry.name, uses.name);
            assert!(!has || due || !(down || cut), "it has {} still", uses.name);
        }
        self.world.others.holds(self, cell, row);
        // The box is nothing that is kept here.
        let mut bell = None;
        for (at, region) in (REGIONS..).step_by(3).zip(self.plan.regions()) {
            if region.client == cell.n || region.server == cell.n {
                let whole = self.small.cap(place(world.supervisor, at)).unwrap();
                assert!(take(whole.object, 0), "{region:?} is not there");
                if (region.bits, region.client) == (plan::BELL, cell.n) {
                    bell = Some(whole.object);
                }
            }
        }
        let own = [entry.account, entry.memory, self.plan.has_space(cell.n)];
        let own = own.into_iter().filter(|has| *has).count();
        assert_eq!(slots.len(), own, "{slots:?}");

        let objects = self.small.objects.borrow();
        let thread = &objects[&cell.thread].thread;
        assert_eq!(thread.bound, bell, "what it listens to");
        let (time, reserve) = (thread.time, thread.reserve);
        // Until it is ready it has a time to run on instead.
        let is_ready = matches!(row.stage, Stage::Ready);
        let is_reserve = entry.time.class == Class::Reserve && is_ready;
        // And that is beside its reserve for a moment more.
        let left = is_reserve && row.early && thread.time.is_some();
        assert_eq!(
            (time.is_none(), reserve.is_some()),
            (is_reserve && !left, is_reserve)
        );
        assert!(!row.early || row.due <= self.now() + LEFT);
        let time = objects[&time.or(reserve).unwrap()].time;
        // It has nothing while the scheduler ends that time.
        assert!(time.budget != 0 || left);
        if entry.time.class == Class::Reserve && entry.asks.most == 0 && !row.early {
            assert!(!is_ready || thread.time.is_none(), "it keeps that time");
            let has = self.world.times(self.badge(cell.n, cell.number));
            assert_eq!(has, u64::from(!is_ready), "the time of its start");
        }
        // At most one receives.
        let caps = self.small.caps.borrow();
        let receives = caps.iter().filter(|(p, c)| {
            (c.object, c.badge) == (world.names[cell.n], 0)
                && ![world.supervisor, self.stash].contains(&p.cnode)
        });
        assert_eq!(receives.count(), usize::from(entry.serves.is_some()));
    }

    /// The supervisor is gone, and the next one is there.
    fn next_supervisor(&mut self) {
        let starts = self.supervisor.starts;
        // Whoever is above takes away what it had made for itself: every
        // way goes with it.
        let small = self.small;
        for slot in self.within(self.world.supervisor).range(REGIONS..) {
            let at = place(self.world.supervisor, *slot.0);
            while small.strip(at).is_err() {}
            if small.cap(at).is_ok() {
                small.remove(at);
            }
        }
        regions(small, self.world.supervisor, self.plan);
        self.supervisor = supervisor(self.world, self.plan, self.nobody, starts);
        (self.event, self.last) = (0, BTreeMap::new());
        self.handed.clear();
    }

    /// End everything, for good.
    fn down(&mut self) {
        for n in 0..self.supervisor.rows.len() {
            let now = self.now();
            if !matches!(self.supervisor.rows[n].stage, Stage::Down(_)) {
                self.supervisor.stop(n, Then::Down(Why::Done), now);
            }
        }
        for _ in 0..100 {
            let until = self.settle();
            if until == FOREVER {
                break;
            }
            self.world.now.set(self.now().max(until));
        }
        self.nothing_left();
    }

    /// Nothing of any cell is left with any of the three, nor a way of
    /// one anywhere.
    fn nothing_left(&mut self) {
        assert_eq!(self.cells(), []);
        assert!(self.within(self.stash).is_empty());
        self.world.now.set(self.now() + HZ);
        for number in self.seen.values() {
            let n = (*number % 32) as usize;
            assert_eq!(self.world.times(self.badge(n, *number)), 0);
        }
        // The manager's accounts.
        let held = self.small.cap(place(ROOT, 11)).unwrap().object;
        let calls = 1..1 + memory::MOST_ACCOUNTS as u32;
        assert_eq!(self.within(held).range(calls).count(), 0);
        // The reserves: every context is as it was once they rested.
        for n in 0..40 {
            let context = self.small.cap(place(self.world.schedulers, 10 + n));
            let time = self.small.objects.borrow()[&context.unwrap().object].time;
            assert_eq!((time.budget, time.bound), (0, 0));
        }
        // Its own slots: what the ways are made from, and no way.
        let slots = self.within(self.world.supervisor);
        for (slot, cap) in slots.range(ROWS_AT..) {
            assert!((slot - ROWS_AT) % SLOTS_EACH < WAYS, "{cap:?} at {slot}");
        }
    }
}

/// Whoever manages, one number for each request.
const MANAGES: Id = 1 << 41;

/// From here on it is no thread of a cell's that speaks.
const STRANGER: Id = 1 << 40;

// ---- the tests ------------------------------------------------------------

#[test]
fn everybody_gets_what_the_plan_says() {
    let mut b = Bench::new(1);
    assert_eq!(b.cells(), []);
    b.all_up();
    let mut cells: Vec<usize> = b.cells().iter().map(|c| c.n).collect();
    cells.sort_unstable();
    assert_eq!(cells, [0, 1, 2, 3, 4]);
    assert_eq!(b.settle(), FOREVER);
    assert!(b.supervisor.rows.iter().all(|r| r.epoch == 1));
    // The app is told the numbers it knows its ways by, and how long it
    // waits for an answer; a server, what it takes: its start record has
    // that from the loader.
    let asked = b.world.asked.borrow();
    let of = |name: u64| -> Vec<(u16, Vec<u64>)> {
        let its = asked.iter().filter(|(l, w)| w[0] == name && *l < 5);
        its.cloned().collect()
    };
    use loader::calls::{BEGIN, GIVE, START};
    // 700 milliseconds are 10.7 times 2^16 counts.
    let service = u64::from(Given::Service.raw());
    let shared = u64::from(Given::Shared.raw());
    let begin = |n: usize, rest: [u64; 4]| {
        let named = b.plan.entries()[n].file.named;
        let mut words = vec![n as u64 + 1, named.length as u64];
        words.extend(rest);
        let hash = named.hash.as_chunks::<8>().0;
        words.extend(hash.iter().map(|w| u64::from_le_bytes(*w)));
        (BEGIN, words)
    };
    assert_eq!(
        of(1),
        [
            begin(0, [4, 5, 14, 1]),
            (GIVE, vec![1, service, 0]),
            (GIVE, vec![1, service, 11 << 32 | 1]),
            (GIVE, vec![1, service, 11 << 32 | 2]),
            (START, vec![1, 0]),
        ]
    );
    let takes = 1 | 256 << ObjectType::Frame.raw();
    assert_eq!(
        of(4),
        [
            begin(STORE, [4, 5, 14, 0]),
            (GIVE, vec![4, u64::from(Given::Memory.raw()), 0]),
            (GIVE, vec![4, u64::from(Given::Serves.raw()), takes]),
            // The namer's and the honest one's, by their entries.
            (GIVE, vec![4, shared, 1 << 40 | 14 << 32 | 2]),
            (GIVE, vec![4, shared, 1 << 40 | 12 << 32 | 1]),
            (GIVE, vec![4, u64::from(Given::Space.raw()), 0]),
            (START, vec![4, 0]),
        ]
    );
    // They know it by the number that they have for the store.
    let shares = |name| of(name).into_iter().filter(|(_, w)| w[1] == shared);
    let mine: Vec<_> = shares(2).chain(shares(3)).collect();
    assert_eq!(
        mine,
        [
            (GIVE, vec![2, shared, 12 << 32 | 1]),
            (GIVE, vec![3, shared, 14 << 32 | 1]),
        ]
    );
    drop(asked);
    b.down();
}

#[test]
fn whoever_stops_is_there_again() {
    let mut b = Bench::new(2);
    b.all_up();
    let before = b.cell(STORE).unwrap();
    let others: Vec<Runs> = b.cells().into_iter().filter(|c| c.n != STORE).collect();
    let reserve = |b: &Bench, c: Runs| b.small.objects.borrow()[&c.thread].thread.reserve;
    let was = reserve(&b, before);
    // All it was handed is handed on.
    for slot in 1..32 {
        b.hand_on(before, slot);
    }
    // Where it receives, its way back, its memory, its address space, and
    // what it shares with two.
    assert_eq!(b.handed.len(), 6);
    let at = b.now();
    assert_eq!(b.fault(STORE, None), Do::Hold);
    b.all_up();
    let after = b.cell(STORE).unwrap();
    assert!(after.number > before.number);
    assert!(b.now() - at < LEFT + 50 * MILLI, "the first is at once");
    assert_eq!(b.supervisor.rows[STORE].epoch, 2);
    assert_eq!(reserve(&b, after), was, "its reserve stays");
    assert!(b.within(b.stash).is_empty());
    // Nobody else noticed.
    let same: Vec<Runs> = b.cells().into_iter().filter(|c| c.n != STORE).collect();
    assert_eq!(same, others);
    b.down();
}

#[test]
fn a_dead_ones_times_end_with_it() {
    let mut b = Bench::new(3);
    b.all_up();
    let app = b.cell(0).unwrap();
    // Five in all, with the one it started on.
    let asked = (10..20).filter(|n| b.asks(app, *n)).count();
    assert_eq!(asked, 4);
    let badge = b.badge(0, app.number);
    assert_eq!(b.world.times(badge), 5);
    for slot in 1..32 {
        b.hand_on(app, slot);
    }
    b.fault(0, None);
    b.all_up();
    assert_eq!(b.world.times(badge), 0);
    let next = b.cell(0).unwrap();
    assert_eq!(b.world.times(b.badge(0, next.number)), 1);
    b.down();
}

#[test]
fn it_backs_off_and_gives_up_at_the_sixth() {
    let mut b = Bench::new(4);
    b.all_up();
    let waits = [(); 5].map(|()| {
        let at = b.now();
        b.fault(STORE, None);
        b.all_up();
        (b.now() - at) / (50 * MILLI)
    });
    // In fifties of milliseconds, with the two that it keeps the time of
    // its start.
    assert_eq!(waits.map(|n| n - 2), [0, 2, 4, 8, 16]);
    b.fault(STORE, None);
    b.all_up();
    assert_eq!(b.supervisor.rows[STORE].stage, Stage::Down(Why::Failed));
    assert!(b.cell(STORE).is_none());
    // Its clients live, and have no way there; the others stand. (What
    // they have, `holds` looks at.)
    assert_eq!(b.cells().len(), 4);
    assert_eq!(b.settle(), FOREVER);
    // One that starts now has none either.
    b.fault(1, None);
    b.all_up();
    let honest = b.cell(1).unwrap();
    let ways = b.within(honest.root).into_values();
    assert_eq!(ways.filter(|c| c.object == b.world.names[STORE]).count(), 0);
    b.down();
}

/// Whoever the plan never gives up waits for a minute after the sixth, and
/// then counts anew; and what ends of itself is down as any other.
#[test]
fn one_that_is_never_given_up_waits_for_a_minute() {
    let mut entries = plan().entries().to_vec();
    entries[STORE].again = Again::Always;
    let machine = Machine { spoken: &[23, 17] };
    let always = leak(Plan::new(leak(entries), &machine).unwrap());
    let mut b = Bench::with(4, always);
    b.all_up();
    for _ in 0..2 {
        let waits = [(); 6].map(|()| {
            let at = b.now();
            b.fault(STORE, None);
            b.all_up();
            (b.now() - at) / (50 * MILLI)
        });
        assert_eq!(waits.map(|n| n - 2), [0, 2, 4, 8, 16, 1200]);
        assert_eq!(b.supervisor.rows[STORE].stage, Stage::Ready);
    }
    b.down();
}

#[test]
fn an_old_failure_is_forgotten() {
    let mut b = Bench::new(5);
    b.all_up();
    for _ in 0..20 {
        let at = b.now();
        b.fault(STORE, None);
        b.all_up();
        // Five within any minute that it runs.
        assert!(b.now() - at < LEFT + 900 * MILLI);
        b.world.now.set(b.now() + 12_001 * MILLI);
    }
    assert_eq!(b.supervisor.rows[STORE].epoch, 21);
    b.down();
}

/// However long a start takes: that is not the time in which one that
/// fails each time fails.
#[test]
fn who_fails_each_time_is_given_up_on_a_slow_machine() {
    let mut b = Bench::new(70);
    b.all_up();
    for _ in 0..5 {
        b.fault(STORE, None);
        b.world.now.set(b.now() + 30 * HZ);
        b.all_up();
        assert_eq!(b.supervisor.rows[STORE].stage, Stage::Ready);
    }
    let [.., failures, _, _] = b.managed(STATE, STORE).unwrap();
    assert_eq!(failures, 5);
    b.fault(STORE, None);
    b.all_up();
    assert_eq!(b.supervisor.rows[STORE].stage, Stage::Down(Why::Failed));
    b.down();
}

#[test]
fn who_is_never_ready_has_failed() {
    let mut b = Bench::new(6);
    b.settle();
    let (at, first) = (b.now(), b.cell(0).unwrap());
    for cell in b.cells().iter().filter(|c| c.n != 0) {
        b.says(cell.n, Said::Call(READY, 0, 0));
    }
    // The others give back what they started on.
    assert!(b.settle() <= b.now() + LEFT);
    b.world.now.set(b.now() + LEFT);
    let until = b.settle();
    assert!(until > at + LEFT && until <= at + 5_000 * MILLI);
    b.world.now.set(until - 1);
    assert_eq!(b.settle(), until);
    assert_eq!(b.cell(0), Some(first));
    b.world.now.set(until);
    b.settle();
    assert_ne!(b.cell(0), Some(first));
    let row = &b.supervisor.rows[0];
    assert_eq!(row.failures.0.since(row.ran.until(b.now()), HZ), 1);
    b.all_up();
    b.down();
}

#[test]
fn a_cell_has_one_or_two_things_to_say() {
    let mut b = Bench::new(7);
    b.settle();
    for n in 1..5 {
        b.says(n, Said::Call(READY, 0, 0));
    }
    for said in [
        Said::Call(READY, 1, 0),
        Said::Call(READY, 0, 1),
        Said::Call(0, 0, 0),
        Said::Call(77, 0, 0),
    ] {
        let (at, before) = (b.now(), b.cell(0).unwrap());
        assert_eq!(b.says(0, said), Do::Hold);
        b.settle();
        b.world.now.set(at + 1_000 * MILLI);
        b.settle();
        assert_ne!(b.cell(0).unwrap(), before);
    }
    b.world.now.set(b.now() + 61_000 * MILLI);
    b.all_up();
    // Not twice.
    assert_eq!(b.says(1, Said::Call(READY, 0, 0)), Do::Hold);
    // Whoever is to be there always is not done; the other is.
    assert_eq!(b.says(ODD, Said::Call(DONE, 0, 0)), Do::Hold);
    assert_eq!(b.says(NAMER, Said::Call(DONE, 0, 0)), Do::Hold);
    b.all_up();
    assert_eq!(b.supervisor.rows[ODD].stage, Stage::Down(Why::Done));
    assert_eq!(b.supervisor.rows[NAMER].epoch, 2);
    b.down();
}

#[test]
fn one_that_is_not_to_be_started_again_stays_down() {
    let mut b = Bench::new(8);
    b.all_up();
    b.fault(ODD, None);
    b.all_up();
    assert_eq!(b.supervisor.rows[ODD].stage, Stage::Down(Why::Failed));
    assert_eq!(b.settle(), FOREVER);
    b.down();
}

#[test]
fn nobody_that_runs_is_heard() {
    let mut b = Bench::new(9);
    b.all_up();
    let cells = b.cells();
    let old = b.cell(0).unwrap();
    b.fault(0, None);
    b.all_up();
    for badge in [0, 1, old.number, old.number + 5, 31, u64::MAX, 60 << 5] {
        for said in [
            Said::Call(READY, 0, 0),
            Said::Call(DONE, 0, 0),
            Said::Fault(0),
        ] {
            assert_eq!(b.say(STRANGER, badge, said), Do::Answer(REFUSED, 0));
        }
    }
    assert_eq!(b.settle(), FOREVER);
    assert_eq!(b.cells().len(), cells.len());
    b.down();
}

#[test]
fn who_makes_a_service_stop_is_cut_off() {
    let mut b = Bench::new(10);
    b.all_up();
    let (app, honest) = (b.cell(0).unwrap(), b.cell(1).unwrap());
    for n in 1..=3 {
        let at = b.now();
        // The app asked first, maybe through the namer.
        b.fault(STORE, Some(app.number));
        b.all_up();
        assert!(
            b.now() - at < LEFT + 50 * MILLI,
            "it waits for another's fault"
        );
        assert_eq!(b.supervisor.cut_off().count(), usize::from(n == 3));
        assert_eq!(b.supervisor.rows[STORE].epoch, n + 1);
    }
    let cut = *b.supervisor.cut_off().next().unwrap();
    assert_eq!((cut.client, cut.ways), (app.number, 0b11));
    assert_eq!(cut.fault.instruction, 0x1234);
    // It lives, without its ways; the honest one has its own, and
    // nothing was held against the store.
    assert_eq!(b.cell(0), Some(app));
    assert_eq!(b.cell(1), Some(honest));
    let count = |b: &Bench, c: Runs| {
        let slots = b.within(c.root).into_values();
        slots.filter(|c| b.world.names.contains(&c.object)).count()
    };
    assert_eq!((count(&b, app), count(&b, honest)), (0, 1));
    assert_eq!(b.supervisor.rows[STORE].failures, Failures::NONE);
    // Started again it has them.
    b.fault(0, None);
    b.all_up();
    let next = b.cell(0).unwrap();
    assert_eq!(count(&b, next), 2);
    // Once more within the minute is once too often.
    b.fault(STORE, Some(next.number));
    b.all_up();
    assert_eq!(count(&b, next), 0);
    b.down();
}

#[test]
fn only_those_who_can_have_asked_are_blamed() {
    let mut b = Bench::new(11);
    b.all_up();
    let number = |b: &Bench, n: usize| b.cell(n).unwrap().number;
    // No call of theirs leads there: the store's own, one that uses
    // nothing, nobody, and a client of the namer that is none.
    let odd = number(&b, ODD);
    for (server, first) in [
        (STORE, number(&b, STORE)),
        (STORE, odd),
        (STORE, 0x7fff_ffe0),
        (STORE, 1),
        (NAMER, number(&b, 1)),
    ] {
        let before = b.supervisor.rows[server].failures;
        b.fault(server, Some(first));
        assert_ne!(b.supervisor.rows[server].failures, before);
        b.all_up();
    }
    // One that has gone is its entry's still.
    let old = number(&b, 0);
    b.fault(0, None);
    b.all_up();
    let before = b.supervisor.rows[NAMER].failures;
    for _ in 0..3 {
        b.fault(NAMER, Some(old));
        b.all_up();
    }
    assert_eq!(b.supervisor.rows[NAMER].failures, before);
    // What is there now did not ask for it.
    assert_eq!(b.supervisor.cut_off().count(), 0);
    let now = number(&b, 0);
    b.fault(NAMER, Some(now));
    b.all_up();
    let cut = b.supervisor.cut_off().next().unwrap();
    // The way to the namer, and not the one to the store.
    assert_eq!((cut.client, cut.ways), (now, 0b01));
    b.down();
}

/// Whoever stands between can't have others cut off by what it does with
/// their calls in hand: it is itself.
#[test]
fn who_harms_in_others_names_is_cut_off() {
    let mut b = Bench::new(17);
    b.all_up();
    let number = |b: &Bench, n: usize| b.cell(n).unwrap().number;
    let (app, honest, namer) = (number(&b, 0), number(&b, 1), number(&b, NAMER));
    let cut = |b: &Bench| -> Vec<u64> { b.supervisor.cut_off().map(|c| c.client).collect() };
    for n in 1..=3 {
        b.fault_by(STORE, app, namer);
        b.all_up();
        assert_eq!(cut(&b).len(), usize::from(n == 3));
    }
    assert_eq!(cut(&b), [namer]);
    // Nor one that it did it to once, and that called itself once.
    b.fault_by(STORE, honest, namer);
    b.all_up();
    b.fault_by(STORE, honest, honest);
    b.all_up();
    assert!(!cut(&b).contains(&honest));
    assert_eq!(b.supervisor.rows[STORE].failures, Failures::NONE);
    b.down();
}

/// One whose work makes a service stop whoever does it asked for that.
#[test]
fn who_harms_through_several_is_cut_off() {
    let mut b = Bench::new(18);
    b.all_up();
    let number = |b: &Bench, n: usize| b.cell(n).unwrap().number;
    let (app, honest, namer) = (number(&b, 0), number(&b, 1), number(&b, NAMER));
    b.fault_by(STORE, app, namer);
    b.all_up();
    b.fault_by(STORE, app, namer);
    b.all_up();
    assert_eq!(b.supervisor.cut_off().count(), 0);
    b.fault_by(STORE, app, honest);
    b.all_up();
    let cut: Vec<_> = b.supervisor.cut_off().map(|c| (c.client, c.ways)).collect();
    // Its way to the namer leads there as well.
    assert_eq!(cut, [(app, 0b11)]);
    b.down();
}

/// A fault at the work of somebody who can't have called counts for the
/// service, whoever that is said to be for.
#[test]
fn without_a_caller_nobody_is_blamed() {
    let mut b = Bench::new(19);
    b.all_up();
    let app = b.cell(0).unwrap().number;
    let store = b.cell(STORE).unwrap().number;
    for caller in [0, store] {
        let before = b.supervisor.rows[STORE].failures;
        b.fault_by(STORE, app, caller);
        b.all_up();
        assert_ne!(b.supervisor.rows[STORE].failures, before);
    }
    assert_eq!(b.supervisor.cut_off().count(), 0);
    b.down();
}

/// If it can't be asked at whose work it stopped, nobody is blamed, and
/// that is told.
#[test]
fn who_could_not_be_asked_is_told() {
    for how in [Trouble::Not, Trouble::Lost] {
        let mut b = Bench::new(67);
        b.all_up();
        let app = b.cell(0).unwrap().number;
        let store = b.cell(STORE).unwrap().number;
        for _ in 0..HARMS {
            b.world.trouble.set(Some((0, how)));
            b.fault(STORE, Some(app));
            assert!(b.world.trouble.get().is_none());
            b.all_up();
        }
        assert_eq!(b.supervisor.cut_off().count(), 0);
        let is = [
            (store, What::Runs(1)),
            (store, What::Unknown),
            (store, What::Fault(0x1234, 0)),
        ];
        assert_eq!(story(&mut b, STORE)[..3], is);
        b.down();
    }
}

/// A start that is lost since the loader or the scheduler gave no answer
/// says so, and the next one goes well.
#[test]
fn a_start_without_an_answer_is_told_as_that() {
    let mut told = 0;
    for n in (0..200).step_by(3) {
        let mut b = Bench::new(68);
        b.world.trouble.set(Some((n, Trouble::Lost)));
        b.world.waits_out.set(true);
        b.all_up();
        for entry in 0..4 {
            assert_eq!(b.supervisor.rows[entry].stage, Stage::Ready);
            for (_, what) in story(&mut b, entry) {
                match what {
                    What::Wrong(wrong) => {
                        assert_eq!(wrong, Wrong::Unanswered);
                        told += 1;
                        // How long that held it up is told with any state.
                        let [.., longest] = b.managed(STATE, 0).unwrap();
                        assert!((10 * HZ..11 * HZ).contains(&longest), "{longest}");
                    }
                    What::Runs(_) => {}
                    other => panic!("{other:?}"),
                }
            }
        }
        b.down();
    }
    assert!(told > 10, "{told}");
}

/// Others say that they are ready while the supervisor waits for an answer
/// longer than they have: each is heard, one after each step, also behind
/// what somebody else said. One that says nothing is late all the same.
#[test]
fn who_is_ready_during_a_long_step_is_heard() {
    let mut b = Bench::new(69);
    b.settle();
    let waits = |b: &Bench, n: usize| matches!(b.supervisor.rows[n].stage, Stage::Waiting(_));
    assert!((0..4).all(|n| waits(&b, n)));
    b.world.now.set(b.now() + HZ);
    b.world.trouble.set(Some((0, Trouble::Lost)));
    b.world.waits_out.set(true);
    let before = b.now();
    b.fault(NAMER, None);
    for _ in 0..20 {
        if b.world.trouble.get().is_none() {
            break;
        }
        b.supervisor.step();
    }
    assert!(b.now() >= before + 10 * HZ, "nothing took long");
    let others: Vec<usize> = (0..4).filter(|n| *n != NAMER).collect();
    let [quiet, ready @ ..] = &others[..] else {
        panic!()
    };
    // Behind what others said, who are nobody.
    for _ in 0..4 {
        b.supervisor.step();
        let said = b.supervisor.hear(0, Said::Call(READY, 0, 0));
        assert_eq!(said, Do::Answer(REFUSED, 0));
    }
    for n in ready {
        b.supervisor.step();
        let epoch = b.supervisor.rows[*n].epoch;
        let said = b.says(*n, Said::Call(READY, 0, 0));
        assert_eq!(said, Do::Answer(HEARD, epoch));
        b.world.now.set(b.now() + HZ / 2);
    }
    b.world.now.set(b.now() + 5 * HZ);
    b.settle();
    let late = |(_, what): &(u64, What)| *what == What::Wrong(Wrong::Late);
    assert!(story(&mut b, *quiet).iter().any(late));
    b.all_up();
    b.down();
}

/// What a service does after it has answered is its own doing, and
/// neither its last caller's nor anybody's that one worked for.
#[test]
fn after_the_answer_nobody_is_blamed() {
    let mut b = Bench::new(20);
    b.all_up();
    let app = b.cell(0).unwrap().number;
    let namer = b.cell(NAMER).unwrap().number;
    for n in 1..=4 {
        b.fault_at(STORE, (namer, app, true));
        b.all_up();
        let row = &b.supervisor.rows[STORE];
        assert_eq!(row.failures.0.since(b.now(), 10 * HZ), n);
    }
    assert_eq!(b.supervisor.cut_off().count(), 0);
    let whole = |row: &Row| row.harms == [Times::NONE; MOST_ENTRIES];
    assert!(b.supervisor.rows.iter().all(whole));
    b.down();
}

#[test]
fn whom_it_was_through_is_counted_once_each() {
    let mut through = Through::NONE;
    for (at, caller, are) in [
        (1, 7, 1),
        (2, 7, 1),
        (3, 0, 2),
        (4, 7, 2),
        // The one of 3 goes.
        (5, 9, 2),
        (103, 9, 2),
        (104, 9, 1),
        (300, 7, 1),
    ] {
        through.add(caller, at);
        assert_eq!(through.since(at, 100), are, "at {at}");
    }
}

#[test]
fn harms_are_counted_within_a_minute() {
    let mut b = Bench::new(12);
    b.all_up();
    let app = b.cell(0).unwrap();
    for _ in 0..10 {
        b.fault(STORE, Some(app.number));
        b.all_up();
        b.world.now.set(b.now() + 30_000 * MILLI);
    }
    assert_eq!(b.supervisor.cut_off().count(), 0);
    assert_eq!(b.cell(0), Some(app));
    b.down();
}

/// Whoever stops a service each time is cut off however long the service
/// takes to come back, itself or in others' names.
#[test]
fn who_harms_is_cut_off_on_a_slow_machine() {
    for through in [false, true] {
        let mut b = Bench::new(71);
        b.all_up();
        let app = b.cell(0).unwrap();
        for n in 1..=3 {
            assert_eq!(b.supervisor.cut_off().count(), 0, "before the {n}. time");
            if through {
                // For the app, through another at each time.
                let by = b.cell([1, NAMER, 1][n - 1]).unwrap().number;
                b.fault_by(STORE, app.number, by);
            } else {
                b.fault(STORE, Some(app.number));
            }
            b.world.now.set(b.now() + 30 * HZ);
            b.all_up();
            if b.supervisor.cut_off().count() == 1 {
                assert_eq!(n, if through { 2 } else { 3 });
                break;
            }
        }
        let cut: Vec<u64> = b.supervisor.cut_off().map(|cut| cut.client).collect();
        assert_eq!(cut, [app.number]);
        assert_eq!(b.supervisor.rows[STORE].failures, Failures::NONE);
        b.down();
    }
}

#[test]
fn a_stranger_in_its_name_is_let_go() {
    let mut b = Bench::new(13);
    b.all_up();
    // As often as there are Reply objects, and more.
    for n in 0..12 {
        let honest = b.cell(1).unwrap();
        b.hand_on(honest, 1);
        assert_eq!(
            b.say(STRANGER + n, honest.number, Said::Call(READY, 0, 0)),
            Do::Hold
        );
        b.all_up();
        assert!(b.world.held.borrow().is_empty());
        b.world.now.set(b.now() + 61_000 * MILLI);
    }
    b.down();
}

#[test]
fn a_second_thread_is_let_go_on() {
    let mut b = Bench::new(14);
    b.all_up();
    let app = b.cell(0).unwrap();
    assert_eq!(b.fault(0, None), Do::Hold);
    let more = b.say(STRANGER, app.number, Said::Fault(0));
    assert_eq!(more, Do::Answer(REFUSED, 0));
    b.all_up();
    b.down();
}

/// An end that takes the loader many calls is heard out.
#[test]
fn a_long_end_is_made_to_its_end() {
    let mut b = Bench::new(18);
    b.all_up();
    b.fault(STORE, None);
    b.small.slow.set((0, 100_000));
    for _ in 0..50 {
        assert_eq!(b.step(), NO_WAIT);
    }
    assert!(b.cell(STORE).is_some());
    b.small.slow.set((0, 0));
    b.all_up();
    b.down();
}

/// Whoever finds no room for its time waits for it, and has not failed.
#[test]
fn a_full_machine_is_nobodys_failure() {
    let mut b = Bench::new(19);
    for name in [90, 91] {
        let words = [name, Class::Reserve.raw(), 5_000, 10_000, ANY];
        assert!(b.schedule(0, scheduler::calls::ASK, &words));
    }
    for _ in 0..200 {
        let until = b.settle();
        b.all_ready();
        b.world
            .now
            .set(b.now().max(until.min(b.now() + 200 * MILLI)));
    }
    // Room for one: of 75 there are 13 and 7 out, 10 for the front and
    // now 50 on each.
    let up: Vec<usize> = b.cells().iter().map(|c| c.n).collect();
    let apps = [0, 1].iter().all(|n| up.contains(n));
    assert!(up.len() < 5 && apps, "{up:?}");
    let none = |r: &Row| r.failures == Failures::NONE;
    assert!(b.supervisor.rows.iter().all(none));
    for name in [90, 91] {
        assert!(b.schedule(0, scheduler::calls::END, &[name]));
    }
    b.all_up();
    assert_eq!(b.cells().len(), 5);
    b.down();
}

/// Every trap of the supervisor's fails once, and every call of its is
/// done once with nobody to hear the answer: at the start, and while a
/// server is ended and started again.
fn once(how: Trouble, part: u32) {
    let whole = {
        let mut b = Bench::new(15);
        b.all_up();
        b.fault(STORE, None);
        b.fault(0, None);
        b.all_up();
        b.world.traps.get()
    };
    assert!(whole > 100, "{whole}");
    for n in (0..whole).filter(|n| n % 4 == part) {
        let mut b = Bench::new(15);
        b.world.trouble.set(Some((n, how)));
        b.all_up();
        let two = [STORE, 0].map(|n| b.supervisor.rows[n].epoch);
        b.fault(STORE, None);
        b.fault(0, None);
        b.all_up();
        for (n, before) in [STORE, 0].into_iter().zip(two) {
            assert!(b.supervisor.rows[n].epoch > before);
        }
        // All that are to be there are.
        let up = |n: &usize| b.supervisor.rows[*n].stage == Stage::Ready;
        assert_eq!((0..4).filter(up).count(), 4, "{how:?} at {n}");
        b.down();
    }
}

#[test]
fn one_trap_fails_part_0() {
    once(Trouble::Not, 0);
}
#[test]
fn one_trap_fails_part_1() {
    once(Trouble::Not, 1);
}
#[test]
fn one_trap_fails_part_2() {
    once(Trouble::Not, 2);
}
#[test]
fn one_trap_fails_part_3() {
    once(Trouble::Not, 3);
}
#[test]
fn one_answer_is_lost_part_0() {
    once(Trouble::Lost, 0);
}
#[test]
fn one_answer_is_lost_part_1() {
    once(Trouble::Lost, 1);
}
#[test]
fn one_answer_is_lost_part_2() {
    once(Trouble::Lost, 2);
}
#[test]
fn one_answer_is_lost_part_3() {
    once(Trouble::Lost, 3);
}

#[test]
fn the_next_supervisor_ends_what_the_last_one_had() {
    for steps in (0..200).step_by(7) {
        let mut b = Bench::new(16);
        for _ in 0..steps {
            b.step();
        }
        let before = b.cells();
        let starts = b.supervisor.starts;
        b.next_supervisor();
        // What they share is gone, so whoever touches it stops, at work for
        // another or not. That is nobody's failure.
        for old in &before {
            for whom in &before {
                let mut objects = b.small.objects.borrow_mut();
                let thread = &mut objects.get_mut(&old.thread).unwrap().thread;
                thread.at_work = (whom.number, whom.number, false);
                drop(objects);
                let said = b.supervisor.hear(old.number, Said::Fault(0x1234));
                assert_eq!(said, Do::Answer(REFUSED, 0));
            }
        }
        for _ in 0..5_000 {
            // Not `look`: the cells that run are the last one's still.
            if b.supervisor.step() != NO_WAIT {
                break;
            }
            let left = b.cells();
            for old in left.iter().filter(|c| before.contains(c)) {
                let stage = b.supervisor.rows[old.n].stage;
                assert!(matches!(stage, Stage::Ending(Left::Cell, _)), "{stage:?}");
            }
        }
        assert!(b.cells().iter().all(|c| !before.contains(c)));
        b.all_up();
        // What it tells of has numbers behind all that the last one told.
        let first = b.supervisor.events.from(0).unwrap().number;
        assert_eq!(first, starts + 1);
        assert_eq!(b.cells().len(), 5);
        assert_eq!(b.supervisor.cut_off().count(), 0);
        for row in b.supervisor.rows.iter() {
            assert_eq!((row.failures, row.epoch), (Failures::NONE, 1));
            assert!(row.harms.iter().all(|times| *times == Times::NONE));
        }
        b.down();
    }
}

/// Anything at any time.
#[test]
fn whoever_manages_is_told_what_there_is() {
    let mut b = Bench::new(60);
    let entries = b.plan.entries().len();
    for (n, entry) in b.plan.entries().iter().enumerate() {
        let [all, length, name @ ..] = b.managed(LIST, n).unwrap();
        assert_eq!(all, entries as u64);
        let name: Vec<u8> = name.iter().flat_map(|w| w.to_le_bytes()).collect();
        let whole = entry.name.as_bytes();
        assert_eq!(length as usize, whole.len().min(MOST_NAME));
        assert_eq!(&name[..length as usize], &whole[..length as usize]);
        assert!(name[length as usize..].iter().all(|byte| *byte == 0));
        assert_eq!(b.managed(STATE, n).unwrap()[..2], [How::Ends.raw(), 0]);
    }
    b.all_up();
    b.fault(STORE, None);
    assert_eq!(b.managed(STATE, STORE).unwrap()[..2], [How::Ends.raw(), 1]);
    b.all_up();
    let number = b.cell(STORE).unwrap().number;
    let state = b.managed(STATE, STORE).unwrap();
    assert_eq!(state[..5], [How::Runs.raw(), 2, number, 1, 0]);
    // Nothing that is not there, and nothing that is no request.
    for label in [LIST, STATE, STOP, START, RESTART] {
        assert_eq!(b.managed(label, entries), None);
        assert_eq!(b.managed(label, usize::MAX), None);
        for (words, caps) in [(0, 0), (2, 0), (1, 1)] {
            b.world.now.set(b.now() + 1000 * MILLI);
            let request = Request {
                label,
                words,
                caps,
                first: 0,
            };
            let told = b.supervisor.manage(request);
            assert!(matches!(told, Do::Tell(told) if told.label == REFUSED));
        }
    }
    for label in [0, 8, 9, u16::MAX] {
        assert_eq!(b.managed(label, 0), None);
    }
    b.down();
}

#[test]
fn whoever_manages_is_told_who_was_cut_off() {
    let mut b = Bench::new(61);
    b.all_up();
    assert_eq!(b.managed(CUT_OFFS, 0), None);
    let mut at = 0;
    for _ in 0..HARMS {
        let first = b.cell(1).unwrap().number;
        at = b.now();
        b.fault(STORE, Some(first));
        b.all_up();
    }
    let cut = b.supervisor.cut_off().next().copied().unwrap();
    let told = b.managed(CUT_OFFS, 0).unwrap();
    let client = b.cell(1).unwrap().number;
    let ways = u64::from(cut.ways);
    assert_eq!(told, [client, cut.server, ways, client, client, cut.at]);
    assert!(ways != 0 && cut.at >= at && cut.server % 32 == STORE as u64);
    assert_eq!(b.managed(CUT_OFFS, 1), None);
    // It has its way back when it is started again.
    assert_eq!(b.managed(START, STORE).unwrap()[0], 1 << 1);
    b.managed(STOP, 1).unwrap();
    b.managed(START, 1).unwrap();
    assert_eq!(b.managed(START, STORE).unwrap()[0], 0);
    b.down();
}

/// Who uses a service keeps its way to it over a restart. With a stop and
/// then a start it is down in between if the second comes late, as it does
/// when it is the twentieth request of a second, and they lose it.
#[test]
fn a_restart_takes_nobodys_way() {
    let mut b = Bench::new(62);
    b.all_up();
    let users: u64 = (0..b.plan.entries().len())
        .filter(|n| b.plan.ways(*n, STORE) != 0)
        .filter(|n| matches!(b.supervisor.rows[*n].stage, Stage::Ready))
        .fold(0, |bits, n| bits | 1 << n);
    assert_ne!(users, 0);
    let first = b.cell(STORE).unwrap().number;
    assert_eq!(b.managed(RESTART, STORE).unwrap()[0], 0);
    b.all_up();
    let next = b.cell(STORE).unwrap().number;
    assert!(next > first);
    assert_eq!(b.managed(START, STORE).unwrap()[0], 0);
    let state = b.managed(STATE, STORE).unwrap();
    assert_eq!(state[..4], [How::Runs.raw(), 2, next, 0]);
    let story: Vec<What> = story(&mut b, STORE).into_iter().map(|(_, w)| w).collect();
    let told = [What::ToStop, What::ToStart];
    assert!(story.windows(2).any(|two| two == told));

    // As two requests, with what is due between them done.
    b.managed(STOP, STORE).unwrap();
    b.all_up();
    assert_eq!(b.managed(START, STORE).unwrap()[0], users);
    // One that is down is started.
    b.managed(STOP, STORE).unwrap();
    b.all_up();
    b.managed(RESTART, STORE).unwrap();
    b.all_up();
    assert!(b.cell(STORE).unwrap().number > next);
    b.down();
}

/// A restart costs the clients nothing, so it forgives nothing: one that
/// failed and is being started again goes on as it was.
#[test]
fn a_restart_does_not_hide_a_failure() {
    let mut b = Bench::new(63);
    b.all_up();
    // Once at the call of a client, which is held against that one.
    let client = b.cell(1).unwrap().number;
    b.fault(STORE, Some(client));
    b.all_up();
    let harms = b.supervisor.rows[1].harms;
    assert!(harms != [Times::NONE; MOST_ENTRIES]);
    let mut waited = 0u32;
    // Fewer than it is given up after.
    for failed in 1..=4 {
        b.fault(STORE, None);
        // At each step of its end and its start, the wait among them.
        for _ in 0..200 {
            let row = |b: &Bench| {
                let row = &b.supervisor.rows[STORE];
                (row.stage, row.due, row.failures, row.ran)
            };
            let before = row(&b);
            waited += u32::from(before.1 > b.now());
            // A request takes a second here: every other time the end goes
            // by without one, so that there is a wait left to keep.
            if failed % 2 == 0 && matches!(before.0, Stage::Ending(..)) {
                b.supervisor.step();
                continue;
            }
            b.managed(RESTART, STORE).unwrap();
            assert!(row(&b) == before, "{failed}: {:?}", before.0);
            assert!(b.supervisor.rows[1].harms == harms);
            if matches!(before.0, Stage::Waiting(_)) {
                break;
            }
            b.supervisor.step();
        }
        b.all_up();
        let state = b.managed(STATE, STORE).unwrap();
        assert_eq!(state[3], failed);
    }
    assert_ne!(waited, 0);
    b.down();
}

/// The story of an entry: what happened to it, in order.
fn story(b: &mut Bench, n: usize) -> Vec<(u64, What)> {
    let (mut from, mut story) = (0, Vec::new());
    while let Some([number, _, instance, what @ ..]) = b.managed(EVENTS, from) {
        from = number as usize + 1;
        if instance % 32 == n as u64 {
            story.push((instance, What::from_raw(what).unwrap()));
        }
    }
    story
}

#[test]
fn whoever_manages_is_told_what_happened() {
    let mut b = Bench::new(66);
    assert_eq!(b.managed(EVENTS, 0), None);
    b.all_up();
    let first = b.cell(1).unwrap().number;
    let mut is = vec![];
    let mut stores = vec![];
    for n in 1..=HARMS as u64 {
        let store = b.cell(STORE).unwrap().number;
        stores.push(store);
        is.extend([(store, What::Runs(n)), (store, What::Fault(0x1234, first))]);
        b.fault(STORE, Some(first));
        b.all_up();
    }
    let ways = b.supervisor.cut_off().next().unwrap().ways;
    let cut = What::CutOff(stores[HARMS - 1], ways);
    assert_eq!(story(&mut b, 1), [(first, What::Runs(1)), (first, cut)]);
    let store = b.cell(STORE).unwrap().number;
    is.push((store, What::Runs(HARMS as u64 + 1)));
    // What it did itself: it says something, it stops, it is not ready.
    b.says(STORE, Said::Call(77, 0, 0));
    is.push((store, What::Wrong(Wrong::Said(77))));
    b.settle();
    let store = b.cell(STORE).unwrap().number;
    b.world.now.set(b.now() + 5_000 * MILLI);
    b.settle();
    is.push((store, What::Wrong(Wrong::Late)));
    b.world.now.set(b.now() + 100 * MILLI);
    b.all_up();
    let store = b.cell(STORE).unwrap().number;
    is.push((store, What::Runs(HARMS as u64 + 3)));
    for _ in 0..2 {
        b.managed(STOP, STORE).unwrap();
    }
    is.extend([(store, What::ToStop), (store, What::Down(Why::Stopped))]);
    b.all_up();
    b.managed(STOP, STORE).unwrap();
    for _ in 0..2 {
        b.managed(START, STORE).unwrap();
    }
    b.all_up();
    is.push((store, What::ToStart));
    let store = b.cell(STORE).unwrap().number;
    is.push((store, What::Runs(HARMS as u64 + 4)));
    b.says(STORE, Said::Call(DONE, 0, 0));
    is.push((store, What::Wrong(Wrong::Said(DONE))));
    b.all_up();
    let store = b.cell(STORE).unwrap().number;
    is.push((store, What::Runs(HARMS as u64 + 5)));
    assert_eq!(story(&mut b, STORE), is);
    b.down();
}

/// The least reserve of a plan is given whatever the counter's rate is, and
/// one the scheduler does not give is told as that.
#[test]
fn a_time_that_is_not_given_is_told_as_that() {
    let mut entries = plan().entries().to_vec();
    entries[STORE].time.budget = 380;
    let machine = Machine { spoken: &[23, 17] };
    let plan = leak(Plan::new(leak(entries), &machine).unwrap());
    // 380 microseconds are 378.9 counts there, and 190 are 189.4.
    let hz = 997_000;
    let mut b = Bench::at(68, plan, Bounds::of(hz));
    b.supervisor.own.hz = hz;
    b.all_up();
    assert!(b.cell(STORE).is_some());
    b.down();
    // Of a counter twice as fast: a reserve is half the least one.
    let mut b = Bench::at(69, plan, Bounds::of(2 * HZ));
    b.settle();
    let its = story(&mut b, STORE);
    assert!(!its.is_empty());
    for (_, what) in its {
        assert!(
            matches!(what, What::Wrong(Wrong::Time) | What::Down(Why::Failed)),
            "{what:?}"
        );
    }
}

/// What each did last is there, whatever another does.
#[test]
fn only_the_last_events_of_each_are_kept() {
    let rings = leak([events::Ring::NEW; 3]);
    let mut events = Events::after(7, rings);
    assert_eq!(events.from(0), None);
    let mut all = Vec::new();
    for n in 0..400u64 {
        // The second is quiet but now and then, the third always.
        let entry = usize::from(n % 90 == 5);
        events.add(entry, n * 3, n << 5, What::Runs(n));
        all.push((entry, 8 + n));
        let last = |entry| {
            let its = all.iter().rev().filter(move |(e, _)| *e == entry);
            its.take(events::EVENTS).map(|(_, number)| *number)
        };
        let mut is: Vec<u64> = last(0).chain(last(1)).collect();
        is.sort_unstable();
        let (mut from, mut told) = (0, Vec::new());
        while let Some(event) = events.from(from) {
            assert_eq!(event.at, (event.number - 8) * 3);
            told.push(event.number);
            from = event.number + 1;
        }
        assert_eq!(told, is);
    }
    // Nobody's.
    events.add(3, 0, 0, What::ToStop);
    assert_eq!(events.from(8 + 400), None);
    let all = [
        What::Runs(u64::MAX),
        What::Fault(1, u64::MAX),
        What::Wrong(Wrong::Start),
        What::Wrong(Wrong::Late),
        What::Wrong(Wrong::Said(u16::MAX)),
        What::Wrong(Wrong::Silent),
        What::Wrong(Wrong::Unanswered),
        What::Wrong(Wrong::Time),
        What::CutOff(3, u32::MAX),
        What::Down(Why::Done),
        What::Down(Why::Failed),
        What::Down(Why::Stopped),
        What::Down(Why::Absent),
        What::ToStop,
        What::ToStart,
        What::Unknown,
        What::Strayed(1, 0),
        What::Strayed(u64::MAX, u64::MAX),
    ];
    let raw: BTreeSet<_> = all.iter().map(|what| what.raw()).collect();
    assert_eq!(raw.len(), all.len());
    for what in all {
        assert_eq!(What::from_raw(what.raw()), Some(what));
    }
    for raw in [
        [0; 3],
        [9, 0, 0],
        [1, 0, 1],
        [3, 5, 0],
        [3, 4, 1],
        [3, 3, 1 << 16],
        [5, 0, 0],
        [5, 5, 0],
    ] {
        assert_eq!(What::from_raw(raw), None);
    }
}

#[test]
fn who_is_stopped_stays_down_until_it_is_started() {
    let mut b = Bench::new(62);
    b.all_up();
    let others =
        |b: &Bench| -> Vec<Runs> { b.cells().into_iter().filter(|c| c.n != STORE).collect() };
    let (before, cell) = (others(&b), b.cell(STORE).unwrap());
    assert_eq!(b.managed(STOP, STORE), Some([0; 6]));
    b.all_up();
    let state = b.managed(STATE, STORE).unwrap();
    assert_eq!(state[..5], [How::Stopped.raw(), 1, cell.number, 0, 0]);
    assert_eq!((b.settle(), b.cell(STORE)), (FOREVER, None));
    // Once more is nothing more.
    b.managed(STOP, STORE).unwrap();
    assert_eq!((b.settle(), others(&b)), (FOREVER, before.clone()));
    b.managed(START, STORE).unwrap();
    b.all_up();
    let next = b.cell(STORE).unwrap().number;
    assert!(next > cell.number);
    let state = b.managed(STATE, STORE).unwrap();
    assert_eq!(state[..5], [How::Runs.raw(), 2, next, 0, 0]);
    // One that runs goes on.
    b.managed(START, STORE).unwrap();
    b.all_up();
    assert_eq!((b.cell(STORE).unwrap().number, others(&b)), (next, before));
    b.down();
}

#[test]
fn a_stop_and_a_start_are_heard_at_any_step() {
    for steps in 0..60 {
        let mut b = Bench::new(63);
        for _ in 0..steps {
            b.step();
        }
        b.managed(STOP, STORE).unwrap();
        b.all_up();
        assert_eq!(b.supervisor.rows[STORE].stage, Stage::Down(Why::Stopped));
        // While it ends for another reason, that it is not to come back
        // holds, and that it is.
        for (label, runs) in [(START, true), (STOP, false)] {
            b.managed(START, STORE).unwrap();
            b.all_up();
            b.fault(STORE, None);
            for _ in 0..steps % 12 {
                b.step();
            }
            b.managed(STOP, STORE).unwrap();
            b.managed(label, STORE).unwrap();
            b.all_up();
            assert_eq!(b.cell(STORE).is_some(), runs);
        }
        b.down();
    }
}

#[test]
fn a_start_does_not_go_on_with_half_a_reserve() {
    for after in 0..12 {
        for steps in 1..16 {
            let mut b = Bench::new(64);
            b.all_up();
            b.managed(STOP, STORE).unwrap();
            // What is taken back takes several calls.
            b.small.slow.set((after, 12));
            for _ in 0..steps {
                b.step();
            }
            b.managed(START, STORE).unwrap();
            // Whoever runs has time: that is looked at in every step.
            b.all_up();
            assert!(b.cell(STORE).is_some());
            b.down();
        }
    }
}

#[test]
fn a_stop_at_any_step_is_nobodys_failure() {
    // Up to where a start is over, and an end.
    for from_running in [false, true] {
        let mut steps = 0;
        loop {
            let mut b = Bench::new(67);
            if from_running {
                b.all_up();
                b.managed(STOP, STORE).unwrap();
            }
            for _ in 0..steps {
                b.step();
            }
            let done = matches!(
                (from_running, b.supervisor.rows[STORE].stage),
                (false, Stage::Waiting(_)) | (true, Stage::Down(_))
            );
            // `look` holds every step against one that receives and no
            // time of one that is gone.
            for label in [START, STOP, START, STOP, STOP, START] {
                b.managed(label, STORE).unwrap();
                b.step();
            }
            b.all_up();
            let [how, _, _, failures, ..] = b.managed(STATE, STORE).unwrap();
            assert_eq!((how, failures), (How::Runs.raw(), 0), "after {steps}");
            assert_eq!(b.supervisor.cut_off().count(), 0);
            for row in b.supervisor.rows.iter() {
                assert!(row.harms.iter().all(|t| *t == Times::NONE));
            }
            b.down();
            if done {
                break;
            }
            steps += 1;
            assert!(steps < 500);
        }
        assert!(steps > 5);
    }
}

#[test]
fn a_start_says_who_has_no_way_there() {
    let mut b = Bench::new(68);
    b.all_up();
    let uses = |n: usize| (0..MOST_USES).any(|i| b.plan.server(n, i) == Some(STORE));
    let clients = (0..b.plan.entries().len()).filter(|n| uses(*n));
    let clients: Vec<usize> = clients.collect();
    assert!(clients.len() > 1);
    // One that was never down is missed by nobody.
    assert_eq!(b.managed(START, STORE), Some([0; 6]));
    b.managed(STOP, STORE).unwrap();
    b.all_up();
    let mut without: u64 = clients.iter().map(|n| 1 << n).sum();
    assert_eq!(b.managed(START, STORE), Some([without, 0, 0, 0, 0, 0]));
    b.all_up();
    // Nobody has lost its way to another.
    for n in (0..b.plan.entries().len()).filter(|n| *n != STORE) {
        assert_eq!(b.managed(START, n), Some([0; 6]));
    }
    // Each has it again when it is started again.
    for n in clients {
        assert_eq!(b.managed(START, STORE).unwrap()[0], without);
        b.managed(STOP, n).unwrap();
        b.managed(START, n).unwrap();
        b.all_up();
        let root = b.cell(n).unwrap().root;
        let mut ways = b.within(root).into_values();
        assert!(ways.any(|c| c.object == b.world.names[STORE]));
        without &= !(1 << n);
    }
    assert_eq!(b.managed(START, STORE), Some([0; 6]));
    b.down();
}

#[test]
fn a_start_forgets_what_was_before() {
    let mut b = Bench::new(64);
    b.all_up();
    for _ in 0..2 {
        for _ in 0..6 {
            assert!(b.cell(STORE).is_some());
            b.fault(STORE, None);
            b.all_up();
        }
        assert_eq!(b.supervisor.rows[STORE].stage, Stage::Down(Why::Failed));
        let state = b.managed(STATE, STORE).unwrap();
        assert_eq!((state[0], state[3]), (How::Failed.raw(), 5));
        // It stopped by itself, whatever is said later.
        b.managed(STOP, STORE).unwrap();
        b.all_up();
        assert_eq!(b.managed(STATE, STORE).unwrap(), state);
        b.managed(START, STORE).unwrap();
        b.all_up();
    }
    b.down();
}

#[test]
fn a_start_forgets_whom_it_harmed() {
    let mut b = Bench::new(66);
    b.all_up();
    for _ in 0..3 {
        for _ in 1..HARMS {
            let first = b.cell(1).unwrap().number;
            b.fault(STORE, Some(first));
            b.all_up();
        }
        // The store's own books are not what is asked here.
        for n in [1, STORE] {
            b.managed(STOP, n).unwrap();
            b.all_up();
            b.managed(START, n).unwrap();
            b.all_up();
        }
    }
    assert_eq!(b.supervisor.cut_off().count(), 0);
    b.down();
}

#[test]
fn so_many_requests_are_done_in_a_second() {
    let mut b = Bench::new(65);
    b.all_up();
    b.world.now.set(b.now() + 1000 * MILLI);
    let ask = |b: &mut Bench, n: usize| b.manage(MANAGES + n as Id, LIST, 0);
    let first = b.now();
    for n in 0..RATE {
        assert!(matches!(ask(&mut b, n), Do::Tell(_)));
        b.world.now.set(b.now() + MILLI);
    }
    // One waits, and another meanwhile hears no.
    assert_eq!(ask(&mut b, RATE), Do::Hold);
    assert_eq!(ask(&mut b, RATE + 1), Do::Answer(REFUSED, 0));
    // Every cell is held beside it, and one more can still be heard.
    for n in 0..b.plan.entries().len() {
        b.fault(n, None);
    }
    assert_eq!(ask(&mut b, RATE + 1), Do::Answer(REFUSED, 0));
    b.all_up();
    assert!(b.world.late.borrow().is_empty());
    let until = b.settle();
    assert_eq!(until, first + 1000 * MILLI);
    b.world.now.set(until);
    b.settle();
    let late = b.world.late.borrow().clone();
    let [(who, label, words)] = late[..] else {
        panic!("{late:?}");
    };
    assert_eq!((who, label), (MANAGES + RATE as Id, DONE_SO));
    assert_eq!(words[0], b.plan.entries().len() as u64);
    // The second is not over for the ones after the first.
    b.world.now.set(first + 1000 * MILLI + MILLI / 2);
    assert_eq!(ask(&mut b, RATE + 2), Do::Hold);
    b.down();
}

fn random(seed: u64) {
    let up = random_on(Bench::new(seed));
    assert!(up > 500, "hardly anything ran: {up}");
}

/// How many cells ran, over all the steps.
fn random_on(mut b: Bench) -> usize {
    let small = b.small;
    let (mut up, mut strangers, mut managers) = (0, 0, 0);
    for _ in 0..3_000 {
        let cells = b.cells();
        let dice = small.random(100);
        let some = (!cells.is_empty()).then(|| cells[small.random(cells.len() as u64) as usize]);
        let some = some.filter(|c| !b.world.held.borrow().values().any(|w| *w == c.thread));
        match (dice, some) {
            (0..60, _) => {
                b.step();
            }
            (60..75, Some(cell)) => {
                if matches!(b.supervisor.rows[cell.n].stage, Stage::Waiting(_)) {
                    b.says(cell.n, Said::Call(READY, 0, 0));
                }
            }
            (75, Some(cell)) => {
                let first = match small.random(3) {
                    0 => None,
                    1 => Some(small.random(1 << 12)),
                    _ => Some(cells[small.random(cells.len() as u64) as usize].number),
                };
                let caller = cells[small.random(cells.len() as u64) as usize].number;
                let answered = small.random(4) == 0;
                b.fault_at(cell.n, (caller, first.unwrap_or(0), answered));
            }
            (76, Some(cell)) if small.random(4) == 0 => {
                let label = small.random(4) as u16;
                b.say(cell.thread, cell.number, Said::Call(label, 0, 0));
            }
            // One with a reserve and no more has no way there.
            (79..84, Some(cell)) if b.plan.entries()[cell.n].asks.most > 0 => {
                b.asks(cell, small.random(8));
            }
            (84..90, Some(cell)) => {
                let slot = small.random(8) as u32;
                b.hand_on(cell, slot);
            }
            (90, Some(cell))
                if small.random(4) == 0 && b.handed.values().any(|n| *n == cell.number) =>
            {
                strangers += 1;
                b.say(STRANGER + strangers, cell.number, Said::Call(9, 0, 0));
            }
            (90, _) => {
                managers += 1;
                let label = small.random(8) as u16;
                let what = small.random(b.plan.entries().len() as u64 + 1);
                b.manage(MANAGES + managers, label, what);
            }
            (91..94, _) => b.world.now.set(b.now() + small.random(200 * MILLI)),
            (94, _) if small.random(8) == 0 => {
                b.world.now.set(b.now() + small.random(30_000 * MILLI))
            }
            (95..97, _) => {
                let how = [Trouble::Not, Trouble::Lost][small.random(2) as usize];
                b.world.trouble.set(Some((small.random(50) as u32, how)));
            }
            (97, _) => small
                .slow
                .set((small.random(20) as u32, small.random(60) as u32)),
            (98, _) => small
                .undeleted
                .set((small.random(9) as u32, small.random(6) as u32)),
            (99, _) => small.trouble.set([0, 0, 4][small.random(3) as usize]),
            _ => {}
        }
        b.threads_gone();
        up += b.cells().len();
    }
    b.world.trouble.set(None);
    small.trouble.set(0);
    b.down();
    up
}

#[test]
fn anything_at_any_time_a() {
    (100..110).for_each(random);
}
#[test]
fn anything_at_any_time_b() {
    (200..210).for_each(random);
}
#[test]
fn anything_at_any_time_c() {
    (300..310).for_each(random);
}
#[test]
fn anything_at_any_time_d() {
    (400..410).for_each(random);
}

#[path = "fetch_tests.rs"]
mod fetch_tests;

#[path = "device_tests.rs"]
mod device_tests;

const _: () = assert!(MOST_USES == 8);
