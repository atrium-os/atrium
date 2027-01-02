//! A small kernel for the tests of cells: it keeps what the design
//! notes say of the real one. Blocks begin anew only when nothing made
//! from them is left, frames are held for a while after they are gone,
//! capabilities hang under what they were made from, an address has
//! one mapping, a sealed frame is never written and only a sealed one
//! is run, with its ticket.
//!
//! What a cell must never ask for is an assertion here and not an
//! error: a test that comes to one has found a fault. For tests
//! alone; no program is built with it.
#![allow(
    missing_docs,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::missing_panics_doc,
    clippy::missing_errors_doc,
    clippy::must_use_candidate
)]

use columen_abi::arguments::NO_SLOT;
use columen_abi::boot::{Contents, Header, Memory};
use columen_abi::{
    pair, Access, Error as Status, MessageInfo, Method, ObjectType, Rights, SlotAddr, Trap,
};
use columen_rt::buffer::{Buffer, WORDS};
use columen_rt::{Gate, Registers};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicU64;

/// An object's number.
pub type Id = usize;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Place {
    pub cnode: Id,
    pub index: u32,
}

#[derive(Clone, Debug)]
pub struct Capability {
    pub object: Id,
    pub badge: u64,
    pub owner: bool,
    pub parent: Option<Place>,
    /// The mapping made through it, or with it if it is a ticket.
    pub mapped: Option<(Id, u64)>,
    /// Of an exec ticket, which is a capability to the grant: the
    /// frame it is for.
    pub ticket: Option<Id>,
}

#[derive(Clone, Debug)]
pub struct Object {
    pub kind: ObjectType,
    pub bits: u8,
    /// Physical, for what is memory.
    pub base: u64,
    pub from: Option<Id>,
    /// Of untyped memory: bytes used at its start, and headers.
    pub mark: u64,
    pub headers: u64,
    /// Things made from it, and frames of them still held.
    pub children: usize,
    /// Of a page: whether something was written since it was made.
    pub written: bool,
    /// Of an address space: tables and pages.
    pub tables: BTreeMap<(u64, u64), Id>,
    pub pages: BTreeMap<u64, Id>,
    /// Of an address space: the registered trap page's address.
    pub trap_page: Option<u64>,
    /// Of a frame.
    pub sealed: bool,
    /// Of a frame: what may be done where it is mapped.
    pub mappings: Vec<(Id, u64, Access)>,
    /// Of a thread.
    pub thread: Thread,
    /// Of a `SchedContext`.
    pub time: Time,
    /// Of a device, or of a handler of one's interrupts.
    pub device: Device,
}

/// What there is of a device's group.
#[derive(Clone, Default, Debug)]
pub struct Device {
    /// Which group, of a device; which entry, of a handler.
    pub number: u64,
    /// Of a device: the domain it is behind.
    pub domain: Option<Id>,
    /// Of a device: how many accesses were refused, and where the last
    /// was.
    pub refused: (u32, u64),
    /// Of a handler: whose device it is for, and what it rings.
    pub of: Option<Id>,
    /// See `of`.
    pub rings: Option<Id>,
    /// Of a handler: how often it rang and nobody answered.
    pub rang: u32,
}

/// What a `SchedContext` was told.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Time {
    /// The counts of every period, and the period.
    pub budget: u64,
    /// See `budget`.
    pub period: u64,
    /// The core they are on.
    pub core: u32,
    /// The level it gives a thread, and the highest that one may have.
    pub level: u8,
    /// See `level`.
    pub most: u8,
    /// From how many threads it is still to be taken.
    pub bound: u32,
}

/// What a thread was told.
#[derive(Clone, Default, Debug)]
pub struct Thread {
    /// Its address space and root CNode.
    pub space: Option<Id>,
    /// See `space`.
    pub root: Option<Id>,
    /// Its message buffer.
    pub buffer: Option<Id>,
    /// Its fault endpoint, and the badge its faults are told with.
    pub faults: Option<(Id, u64)>,
    /// Its time, and its reserve.
    pub time: Option<Id>,
    /// See `time`.
    pub reserve: Option<Id>,
    /// The notification that it listens to.
    pub bound: Option<Id>,
    /// Whether it has registers.
    pub registers: bool,
    /// Whether it was resumed.
    pub runs: bool,
    /// What a test says it was at: who called it last, for whom that was,
    /// and whether it has answered.
    pub at_work: (u64, u64, bool),
}

pub struct Small {
    pub objects: RefCell<BTreeMap<Id, Object>>,
    pub caps: RefCell<BTreeMap<Place, Capability>>,
    pub held: RefCell<Vec<(Id, u32)>>,
    pub next: Cell<Id>,
    pub random: Cell<u64>,
    /// How often in 64 the kernel puts something off; a frame is held
    /// this many calls.
    pub trouble: Cell<u64>,
    pub hold: Cell<u32>,
    /// After so many steps of a revoke, so many are cut short before
    /// they did anything.
    pub slow: Cell<(u32, u32)>,
    /// The slot of the revoke that is not finished. A thread has one
    /// at most.
    pub revoking: Cell<Option<Place>>,
    /// After so many deletes, so many are put off.
    pub undeleted: Cell<(u32, u32)>,
    /// The caller has gone, after so many questions.
    pub caller_leaves: Cell<Option<u32>>,
    /// Refuse the mapping after so many more, with this.
    pub refuse_map: Cell<Option<(u32, Status)>>,
    /// Refuse to make untyped memory from a chunk, for no reason.
    pub refuse_half: Cell<bool>,
    /// The root CNode of whoever makes the call.
    pub root: Cell<Id>,
    /// Whoever is called through an endpoint, if anybody may be.
    pub server: RefCell<Option<Server>>,
    /// What whoever is served is told by a method, after so many.
    pub fails: Cell<Option<(u32, Status)>>,
    /// The method that was told so last.
    pub failed: Cell<Option<Method>>,
    /// How many methods whoever is served called.
    pub traps: Cell<u32>,
    /// How many traps there were in all.
    pub made: Cell<u32>,
    /// Which SchedContext goes on on which (kernel spec §8.4).
    pub pairs: RefCell<BTreeMap<Id, Id>>,
    /// For whom threads work on a context of their own, as was said.
    pub numbers: RefCell<BTreeMap<Id, u64>>,
    /// How many of those were ended by a call that says so.
    pub parted: Cell<u32>,
    /// The caller's message buffer, for what `SchedContext.Consumed`
    /// says: of its words only what was run, and the last, its place in
    /// a pair.
    pub words: [AtomicU64; WORDS],
    /// Another one, for what `Thread.ReadFaults` says.
    pub reader: Cell<Option<&'static [AtomicU64; WORDS]>>,
    /// What threads ran on each SchedContext.
    pub ran: RefCell<BTreeMap<Id, u64>>,
    /// Every time a context was told, in the order of the calls, and
    /// how many calls there had been.
    pub told: RefCell<Vec<(Id, Time, u32)>>,
    /// The word that a method answers with.
    pub word: Cell<Option<u64>>,
}

/// Whoever answers a `Call` through an endpoint, of which the badge is
/// told: the registers are the call's, and then the answer's.
pub type Server = Box<dyn FnMut(&Small, u64, &mut Registers)>;

pub const ROOT: Id = 1;
/// The clients' CNodes.
pub const CLIENTS: Id = 2;
pub const REVOKE_STEP: usize = 32;

pub fn object(kind: ObjectType, bits: u8, base: u64, from: Option<Id>) -> Object {
    Object {
        kind,
        bits,
        base,
        from,
        mark: 0,
        headers: 0,
        children: 0,
        written: false,
        tables: BTreeMap::new(),
        pages: BTreeMap::new(),
        trap_page: None,
        sealed: false,
        mappings: Vec::new(),
        thread: Thread::default(),
        time: Time::default(),
        device: Device::default(),
    }
}

impl Small {
    pub fn new(seed: u64) -> Small {
        let small = Small {
            objects: RefCell::default(),
            caps: RefCell::default(),
            held: RefCell::default(),
            next: Cell::new(100),
            random: Cell::new(seed | 1),
            trouble: Cell::new(0),
            hold: Cell::new(0),
            slow: Cell::new((0, 0)),
            revoking: Cell::new(None),
            undeleted: Cell::new((0, 0)),
            caller_leaves: Cell::new(None),
            refuse_map: Cell::new(None),
            refuse_half: Cell::new(false),
            root: Cell::new(ROOT),
            server: RefCell::default(),
            fails: Cell::new(None),
            failed: Cell::new(None),
            traps: Cell::new(0),
            made: Cell::new(0),
            pairs: RefCell::default(),
            numbers: RefCell::default(),
            parted: Cell::new(0),
            ran: RefCell::default(),
            words: [const { AtomicU64::new(0) }; WORDS],
            reader: Cell::new(None),
            told: RefCell::default(),
            word: Cell::new(None),
        };
        for id in [ROOT, CLIENTS] {
            let cnode = object(ObjectType::CNode, 14, 0, None);
            small.objects.borrow_mut().insert(id, cnode);
        }
        small
    }

    pub fn random(&self, below: u64) -> u64 {
        let mut x = self.random.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.random.set(x);
        (x >> 8) % below
    }

    /// Something that was there before the manager.
    pub fn put(&self, index: u32, kind: ObjectType, bits: u8, base: u64) -> SlotAddr {
        let id = self.fresh(object(kind, bits, base, None));
        self.hang(place(ROOT, index), id, 0, true, None);
        SlotAddr::root(index)
    }

    pub fn fresh(&self, object: Object) -> Id {
        let id = self.next.get();
        self.next.set(id + 1);
        self.objects.borrow_mut().insert(id, object);
        id
    }

    pub fn hang(&self, at: Place, object: Id, badge: u64, owner: bool, parent: Option<Place>) {
        let cap = Capability {
            object,
            badge,
            owner,
            parent,
            mapped: None,
            ticket: None,
        };
        let before = self.caps.borrow_mut().insert(at, cap);
        assert!(before.is_none(), "a full slot was filled");
    }

    pub fn resolve(&self, raw: u64) -> Result<Place, Status> {
        let at = SlotAddr::from_raw(raw);
        let root = self.root.get();
        match at.cnode() {
            None => Ok(place(root, at.index())),
            Some(cnode) => {
                let caps = self.caps.borrow();
                let cap = caps.get(&place(root, cnode)).ok_or(Status::InvalidSlot)?;
                let objects = self.objects.borrow();
                let object = &objects[&cap.object];
                if object.kind != ObjectType::CNode || at.index() >= 1 << object.bits {
                    return Err(Status::InvalidSlot);
                }
                Ok(place(cap.object, at.index()))
            }
        }
    }

    pub fn cap(&self, at: Place) -> Result<Capability, Status> {
        self.caps
            .borrow()
            .get(&at)
            .cloned()
            .ok_or(Status::EmptySlot)
    }

    pub fn of_kind(&self, at: Place, kind: ObjectType) -> Result<Capability, Status> {
        let cap = self.cap(at)?;
        if self.objects.borrow()[&cap.object].kind == kind {
            Ok(cap)
        } else {
            Err(Status::WrongKind)
        }
    }

    /// Frames that are held come nearer to being forgotten.
    pub fn tick(&self) {
        let mut done = Vec::new();
        self.held.borrow_mut().retain_mut(|(id, left)| {
            *left = left.saturating_sub(1);
            if *left == 0 {
                done.push(*id);
            }
            *left != 0
        });
        for untyped in done {
            self.objects
                .borrow_mut()
                .get_mut(&untyped)
                .unwrap()
                .children -= 1;
        }
    }

    /// Remove the capability at `at`, which has nothing beneath it.
    pub fn remove(&self, at: Place) {
        let cap = self.caps.borrow_mut().remove(&at).unwrap();
        if self.revoking.get() == Some(at) {
            self.revoking.set(None);
        }
        if let Some((space, address)) = cap.mapped {
            self.unmapped(cap.ticket.unwrap_or(cap.object), space, address);
        }
        // What hung beneath hangs above now.
        for other in self.caps.borrow_mut().values_mut() {
            if other.parent == Some(at) {
                other.parent = cap.parent;
            }
        }
        if self.caps.borrow().values().any(|c| c.object == cap.object) {
            return;
        }
        // The last to its object.
        let gone = self.objects.borrow_mut().remove(&cap.object).unwrap();
        for other in self.objects.borrow_mut().values_mut() {
            let device = &mut other.device;
            for has in [&mut device.domain, &mut device.of, &mut device.rings] {
                has.take_if(|id| *id == cap.object);
            }
        }
        let within: Vec<Place> = self
            .caps
            .borrow()
            .keys()
            .filter(|p| p.cnode == cap.object)
            .copied()
            .collect();
        for inner in within {
            if self.caps.borrow().contains_key(&inner) {
                self.remove(inner);
            }
        }
        for space in self.objects.borrow_mut().values_mut() {
            let lost: Vec<(u64, u64)> = space
                .tables
                .iter()
                .filter(|(_, id)| **id == cap.object)
                .map(|(k, _)| *k)
                .collect();
            for (level, from) in lost {
                space.tables.remove(&(level, from));
                // What was beneath it is reached no more.
                let size = 1u64 << [0, 48, 39, 30, 21][level as usize];
                space
                    .tables
                    .retain(|(l, a), _| *l < level || !(from..from + size).contains(a));
                space.pages.retain(|a, _| !(from..from + size).contains(a));
            }
        }
        if let Some(from) = gone.from {
            // What is still held of it is held of what it was in.
            for (of, _) in self.held.borrow_mut().iter_mut() {
                if *of == cap.object {
                    *of = from;
                    self.objects.borrow_mut().get_mut(&from).unwrap().children += 1;
                }
            }
            if gone.kind == ObjectType::Frame && self.hold.get() != 0 {
                self.held.borrow_mut().push((from, self.hold.get()));
            } else {
                self.objects.borrow_mut().get_mut(&from).unwrap().children -= 1;
            }
        }
    }

    /// The frame is mapped there no more.
    fn unmapped(&self, frame: Id, space: Id, address: u64) {
        let mut objects = self.objects.borrow_mut();
        if let Some(space) = objects.get_mut(&space) {
            // Not there if the table it was in went before it.
            if space.pages.get(&address) == Some(&frame) {
                space.pages.remove(&address);
            }
        }
        if let Some(frame) = objects.get_mut(&frame) {
            let here = |m: &(Id, u64, Access)| (m.0, m.1) == (space, address);
            frame.mappings.retain(|m| !here(m));
        }
    }

    pub fn revoke(&self, at: Place) -> Result<(), Status> {
        if !self.cap(at)?.owner {
            return Err(Status::NoRights);
        }
        self.revoking.set(Some(at));
        match self.slow.get() {
            (0, 0) => {}
            (0, left) => {
                self.slow.set((0, left - 1));
                return Err(Status::Preempted);
            }
            (after, left) => self.slow.set((after - 1, left)),
        }
        self.strip(at)?;
        self.revoking.set(None);
        Ok(())
    }

    /// Remove what hangs under the capability at `at`.
    pub fn strip(&self, at: Place) -> Result<(), Status> {
        for _ in 0..REVOKE_STEP {
            // A leaf beneath it.
            let caps = self.caps.borrow();
            let beneath = |p: &Place| {
                let mut up = caps.get(p).and_then(|c| c.parent);
                while let Some(above) = up {
                    if above == at {
                        return true;
                    }
                    up = caps.get(&above).and_then(|c| c.parent);
                }
                false
            };
            let parents: BTreeSet<Place> = caps.values().filter_map(|c| c.parent).collect();
            let leaf = caps
                .keys()
                .find(|p| !parents.contains(p) && beneath(p))
                .copied();
            drop(caps);
            match leaf {
                Some(leaf) => self.remove(leaf),
                None => return Ok(()),
            }
        }
        Err(Status::Preempted)
    }

    /// Nothing can be made from the object or copied while a
    /// capability to it, or to memory it is of, is being revoked.
    pub fn blocked(&self, object: Id) -> Result<(), Status> {
        let Some(at) = self.revoking.get() else {
            return Ok(());
        };
        let revoked = self.caps.borrow()[&at].object;
        let objects = self.objects.borrow();
        let mut of = Some(object);
        while let Some(object) = of {
            if object == revoked {
                return Err(Status::RevokeInProgress);
            }
            of = objects.get(&object).and_then(|o| o.from);
        }
        Ok(())
    }

    pub fn retype(&self, at: Place, r: &Registers) -> Result<(), Status> {
        let cap = self.of_kind(at, ObjectType::Untyped)?;
        assert!(cap.owner);
        self.blocked(cap.object)?;
        let kind = ObjectType::from_raw(r.words[0] as u8).unwrap();
        let bits = r.words[1] as u8;
        let to = self.resolve(r.words[2])?;
        if self.caps.borrow().contains_key(&to) {
            return Err(Status::OccupiedSlot);
        }
        let size = match kind {
            ObjectType::Notification => 1 << 6,
            ObjectType::Untyped | ObjectType::Frame => 1u64 << bits,
            ObjectType::CNode => 128u64 << bits,
            ObjectType::Thread | ObjectType::PageTable => 1 << 13,
            ObjectType::AddressSpace => 1 << 12,
            ObjectType::Endpoint => 1 << 8,
            ObjectType::SchedContext => 1 << 7,
            ObjectType::Reply => 1 << 6,
            other => panic!("{other:?} of what size?"),
        };
        let mut objects = self.objects.borrow_mut();
        let memory = objects.get_mut(&cap.object).unwrap();
        let refuse = bits < 21 && self.refuse_half.get() && self.root.get() == ROOT;
        if kind == ObjectType::Untyped && (bits >= memory.bits || refuse) {
            return Err(Status::BadArgument);
        }
        drop(objects);
        self.make(at, (kind, bits, size), to)?;
        Ok(())
    }

    /// Something new of that size, from the memory at `at`.
    fn make(
        &self,
        at: Place,
        (kind, bits, size): (ObjectType, u8, u64),
        to: Place,
    ) -> Result<Id, Status> {
        let cap = self.of_kind(at, ObjectType::Untyped)?;
        let held = self.held.borrow().iter().any(|(id, _)| *id == cap.object);
        let mut objects = self.objects.borrow_mut();
        let memory = objects.get_mut(&cap.object).unwrap();
        if memory.children == 0 {
            memory.mark = 0;
            memory.headers = 0;
        }
        let from = memory.mark.next_multiple_of(size);
        if from + size + memory.headers + 64 > 1 << memory.bits {
            return Err(if held { Status::Busy } else { Status::NoMemory });
        }
        memory.mark = from + size;
        memory.headers += 64;
        memory.children += 1;
        let mut made = object(kind, bits, memory.base + from, Some(cap.object));
        if [ObjectType::AddressSpace, ObjectType::DmaDomain].contains(&kind) {
            // Its top table is there.
            made.tables.insert((1, 0), 0);
        }
        drop(objects);
        let id = self.fresh(made);
        self.hang(to, id, 0, true, Some(at));
        Ok(id)
    }

    /// An address space, or a domain.
    fn space(&self, at: Place) -> Result<(Capability, bool), Status> {
        let domain = self.of_kind(at, ObjectType::DmaDomain).map(|d| (d, true));
        domain.or_else(|_| Ok((self.of_kind(at, ObjectType::AddressSpace)?, false)))
    }

    /// The empty slot that a word names.
    fn empty(&self, word: u64) -> Result<Place, Status> {
        let to = self.resolve(word)?;
        if self.caps.borrow().contains_key(&to) {
            return Err(Status::OccupiedSlot);
        }
        Ok(to)
    }

    /// What has to do with devices.
    fn device(&self, method: Method, at: Place, r: &Registers) -> Result<(), Status> {
        let named = |n: usize, kind| self.of_kind(self.resolve(r.words[n])?, kind);
        match method {
            Method::IommuControlIssueDevice => {
                self.of_kind(at, ObjectType::IommuControl)?;
                let to = self.empty(r.words[1])?;
                let is = |o: &Object| o.kind == ObjectType::Device && o.device.number == r.words[0];
                if self.objects.borrow().values().any(is) {
                    return Err(Status::AlreadyBound);
                }
                let mut made = object(ObjectType::Device, 0, 0, None);
                made.device.number = r.words[0];
                let id = self.fresh(made);
                self.hang(to, id, 0, true, Some(at));
            }
            Method::IommuControlMakeDomain => {
                self.of_kind(at, ObjectType::IommuControl)?;
                let to = self.empty(r.words[1])?;
                let memory = self.resolve(r.words[0])?;
                self.make(memory, (ObjectType::DmaDomain, 0, 1 << 13), to)?;
            }
            Method::IrqControlIssueHandler => {
                self.of_kind(at, ObjectType::IrqControl)?;
                let device = named(1, ObjectType::Device)?.object;
                // As many words as there are registers: the last is `to`.
                let [memory, _, first, count, core, to] = r.words;
                assert_eq!((count, core), (1, 0));
                assert!(first <= 64);
                let to = self.empty(to)?;
                let is = |o: &Object| o.device.of == Some(device) && o.device.number == first;
                if self.objects.borrow().values().any(is) {
                    return Err(Status::AlreadyBound);
                }
                let memory = self.resolve(memory)?;
                let id = self.make(memory, (ObjectType::IrqHandler, 0, 512), to)?;
                let mut objects = self.objects.borrow_mut();
                let handler = &mut objects.get_mut(&id).unwrap().device;
                (handler.number, handler.of) = (first, Some(device));
            }
            Method::IrqHandlerSetNotification => {
                let handler = self.of_kind(at, ObjectType::IrqHandler)?.object;
                let bell = named(0, ObjectType::Notification)?.object;
                let mut objects = self.objects.borrow_mut();
                let handler = &mut objects.get_mut(&handler).unwrap().device;
                handler.of.ok_or(Status::NotMapped)?;
                if handler.rings.is_some() {
                    return Err(Status::AlreadyBound);
                }
                handler.rings = Some(bell);
            }
            Method::IrqHandlerAck => {
                let handler = self.of_kind(at, ObjectType::IrqHandler)?.object;
                let mut objects = self.objects.borrow_mut();
                let handler = &mut objects.get_mut(&handler).unwrap().device;
                handler.of.ok_or(Status::NotMapped)?;
                self.word.set(Some(handler.rang.into()));
                handler.rang = 0;
            }
            Method::DmaDomainAttach => {
                let domain = self.of_kind(at, ObjectType::DmaDomain)?.object;
                let device = named(0, ObjectType::Device)?.object;
                let mut objects = self.objects.borrow_mut();
                let device = &mut objects.get_mut(&device).unwrap().device;
                if device.domain.is_some() {
                    return Err(Status::AlreadyMapped);
                }
                device.domain = Some(domain);
            }
            Method::DeviceRefused => {
                let device = self.of_kind(at, ObjectType::Device)?.object;
                let mut objects = self.objects.borrow_mut();
                let refused = &mut objects.get_mut(&device).unwrap().device.refused;
                self.word.set(Some(refused.0.into()));
                refused.0 = 0;
            }
            Method::DeviceRefusedAddress => {
                let device = self.of_kind(at, ObjectType::Device)?.object;
                let address = self.objects.borrow()[&device].device.refused.1;
                self.word.set(Some(address));
            }
            other => panic!("{}", other.name()),
        }
        Ok(())
    }

    /// The device of this group wanted to reach what it may not: noted
    /// only while there is somebody to tell, and three times at most.
    pub fn stray(&self, group: u64, address: u64) {
        let mut objects = self.objects.borrow_mut();
        let is = |o: &&Object| o.kind == ObjectType::Device && o.device.number == group;
        let device = objects.iter().find(|(_, o)| is(o)).map(|(id, _)| *id);
        let hears = |o: &&mut Object| {
            let d = &o.device;
            d.of.is_some() && d.of == device && d.number == 64 && d.rings.is_some()
        };
        let Some(handler) = objects.values_mut().find(hears) else {
            return;
        };
        if handler.device.rang < 3 {
            handler.device.rang += 1;
            let refused = &mut objects.get_mut(&device.unwrap()).unwrap().device.refused;
            *refused = (refused.0 + 1, address);
        }
    }

    pub fn map(&self, at: Place, r: &Registers) -> Result<(), Status> {
        let frame = self.of_kind(at, ObjectType::Frame)?;
        let (space, device) = self.space(self.resolve(r.words[0])?)?;
        let address = r.words[1] & !0xfff;
        let access = Access::from_raw((r.words[1] & 0xfff) as u8).unwrap();
        if let Some((left, status)) = self.refuse_map.get() {
            self.refuse_map.set((left != 0).then(|| (left - 1, status)));
            if left == 0 {
                return Err(status);
            }
        }
        let (bits, sealed) = {
            let objects = self.objects.borrow();
            (objects[&frame.object].bits, objects[&frame.object].sealed)
        };
        assert_eq!(address % (1 << bits), 0);
        assert!(!device || access != Access::Exec && !sealed);
        assert!(!device || address >= 1 << 16);
        let ticket = match access {
            Access::Write => {
                assert!(!sealed, "a sealed frame is to be written");
                None
            }
            Access::Read => None,
            Access::Exec => {
                assert!(sealed, "what is not sealed is to be run");
                let at = self.resolve(r.words[2])?;
                let ticket = self.cap(at)?;
                assert_eq!(ticket.ticket, Some(frame.object), "another frame's ticket");
                assert!(ticket.mapped.is_none(), "a ticket is used twice");
                Some(at)
            }
        };
        let mut objects = self.objects.borrow_mut();
        let there = objects.get_mut(&space.object).unwrap();
        if !there.tables.contains_key(&(4, address >> 21 << 21)) {
            return Err(Status::NotConfigured);
        }
        let end = address + (1 << bits);
        assert!(there.pages.range(address..end).next().is_none());
        assert!(frame.mapped.is_none());
        there.pages.insert(address, frame.object);
        let of = objects.get_mut(&frame.object).unwrap();
        of.mappings.push((space.object, address, access));
        drop(objects);
        let mut caps = self.caps.borrow_mut();
        caps.get_mut(&at).unwrap().mapped = Some((space.object, address));
        if access == Access::Exec {
            caps.get_mut(&ticket.unwrap()).unwrap().mapped = Some((space.object, address));
        }
        Ok(())
    }

    pub fn map_table(&self, at: Place, r: &Registers) -> Result<(), Status> {
        let (space, _) = self.space(at)?;
        let table = self.of_kind(self.resolve(r.words[0])?, ObjectType::PageTable)?;
        let (from, level) = (r.words[1], r.words[2]);
        let mut objects = self.objects.borrow_mut();
        let there = objects.get_mut(&space.object).unwrap();
        if there.tables.contains_key(&(level, from)) {
            return Err(Status::AlreadyMapped);
        }
        let above = match level {
            2 => 0,
            3 => from >> 39 << 39,
            4 => from >> 30 << 30,
            _ => panic!("level {level}"),
        };
        if !there.tables.contains_key(&(level - 1, above)) {
            return Err(Status::NotConfigured);
        }
        there.tables.insert((level, from), table.object);
        Ok(())
    }

    pub fn method(&self, method: Method, at: Place, r: &Registers) -> Result<(), Status> {
        let slot = |index: u64| -> Result<Place, Status> {
            let cnode = self.of_kind(at, ObjectType::CNode)?;
            Ok(place(cnode.object, index as u32))
        };
        match method {
            Method::UntypedRetype => self.retype(at, r),
            Method::FrameMap => self.map(at, r),
            Method::FrameUnmap => {
                self.of_kind(at, ObjectType::Frame)?;
                let mapped = self.caps.borrow_mut().get_mut(&at).unwrap().mapped.take();
                let (space, address) = mapped.ok_or(Status::NotMapped)?;
                self.unmapped(self.cap(at)?.object, space, address);
                Ok(())
            }
            Method::SchedControlConfigure => {
                self.of_kind(at, ObjectType::SchedControl)?;
                let sched = self.of_kind(self.resolve(r.words[0])?, ObjectType::SchedContext)?;
                let (budget, period) = (r.words[1], r.words[2]);
                if budget > period {
                    return Err(Status::BadArgument);
                }
                let (id, core) = (sched.object, r.words[3] as u32);
                let mut objects = self.objects.borrow_mut();
                // A pair with no time in one of them is none, and
                // neither is one whose first nobody has.
                let is_in = |(a, z): (&Id, &Id)| *a == id || *z == id;
                let bound = objects.values().any(|o| o.thread.time == Some(id));
                let time = &mut objects.get_mut(&id).unwrap().time;
                let mut pairs = self.pairs.borrow_mut();
                let unheld = pairs.contains_key(&id) && time.bound == 0 && !bound;
                if budget == 0 || unheld {
                    pairs.retain(|a, z| !is_in((a, z)));
                } else if pairs.iter().any(is_in) && time.core != core {
                    return Err(Status::AlreadyMapped);
                }
                (time.budget, time.period) = (budget, period);
                time.core = core;
                self.told.borrow_mut().push((id, *time, self.traps.get()));
                Ok(())
            }
            Method::SchedControlSetPriority => {
                self.of_kind(at, ObjectType::SchedControl)?;
                let sched = self.of_kind(self.resolve(r.words[0])?, ObjectType::SchedContext)?;
                let (level, most) = (r.words[1], r.words[2]);
                if level > 63 || most > 63 {
                    return Err(Status::BadArgument);
                }
                let mut objects = self.objects.borrow_mut();
                let time = &mut objects.get_mut(&sched.object).unwrap().time;
                (time.level, time.most) = (level as u8, most as u8);
                let told = (sched.object, *time, self.traps.get());
                self.told.borrow_mut().push(told);
                Ok(())
            }
            Method::SchedControlSetNumber => {
                self.of_kind(at, ObjectType::SchedControl)?;
                let sched = self.of_kind(self.resolve(r.words[0])?, ObjectType::SchedContext)?;
                self.numbers.borrow_mut().insert(sched.object, r.words[1]);
                Ok(())
            }
            Method::ThreadReadFaults => {
                let thread = self.of_kind(at, ObjectType::Thread)?;
                let buffer = Buffer::over(self.reader.get().unwrap_or(&self.words));
                let (caller, whom, answered) = self.objects.borrow()[&thread.object].thread.at_work;
                for (n, word) in [1, 1, caller, whom, u64::from(answered)].iter().enumerate() {
                    buffer.put_word(n, *word).unwrap();
                }
                Ok(())
            }
            Method::SchedControlSetSecond => {
                self.of_kind(at, ObjectType::SchedControl)?;
                let context = |word| self.of_kind(self.resolve(word)?, ObjectType::SchedContext);
                let first = context(r.words[0])?.object;
                let mut pairs = self.pairs.borrow_mut();
                if r.words[1] == NO_SLOT {
                    if pairs.values().any(|z| *z == first) {
                        return Err(Status::BadArgument);
                    }
                    if pairs.remove(&first).is_some() {
                        self.parted.set(self.parted.get() + 1);
                    }
                    return Ok(());
                }
                let second = context(r.words[1])?.object;
                let time = |id| self.objects.borrow()[&id].time;
                let (a, z) = (time(first), time(second));
                if first == second || a.core != z.core {
                    return Err(Status::BadArgument);
                }
                let taken = |id| pairs.iter().any(|(a, z)| *a == id || *z == id);
                let objects = self.objects.borrow();
                let kept = |id| objects.values().any(|o| o.thread.reserve == Some(id));
                if taken(first) || taken(second) || z.bound != 0 || kept(first) || kept(second) {
                    return Err(Status::AlreadyMapped);
                }
                if a.budget == 0 || z.budget == 0 {
                    return Err(Status::NotConfigured);
                }
                pairs.insert(first, second);
                Ok(())
            }
            Method::SchedContextConsumed => {
                let sched = self.of_kind(at, ObjectType::SchedContext)?.object;
                let pairs = self.pairs.borrow();
                let place = if pairs.contains_key(&sched) {
                    pair::FIRST
                } else if pairs.values().any(|z| *z == sched) {
                    pair::SECOND
                } else {
                    pair::NONE
                };
                let buffer = Buffer::over(&self.words);
                let ran = self.ran.borrow().get(&sched).copied();
                buffer.put_word(0, ran.unwrap_or(0)).unwrap();
                buffer.put_word(4, place).unwrap();
                Ok(())
            }
            Method::SchedContextUnbind => {
                let sched = self.of_kind(at, ObjectType::SchedContext)?.object;
                self.pairs.borrow_mut().remove(&sched);
                let mut objects = self.objects.borrow_mut();
                let has = |o: &&mut Object| {
                    o.thread.time == Some(sched) || o.thread.reserve == Some(sched)
                };
                if let Some(of) = objects.values_mut().find(has) {
                    of.thread.time = of.thread.time.filter(|t| *t != sched);
                    of.thread.reserve = of.thread.reserve.filter(|t| *t != sched);
                    return Ok(());
                }
                let time = &mut objects.get_mut(&sched).unwrap().time;
                time.bound = time.bound.checked_sub(1).ok_or(Status::NotMapped)?;
                Ok(())
            }
            Method::FrameSeal => {
                let frame = self.of_kind(at, ObjectType::Frame)?;
                let mut objects = self.objects.borrow_mut();
                let frame = objects.get_mut(&frame.object).unwrap();
                let written = frame.mappings.iter().any(|m| m.2 == Access::Write);
                assert!(!written, "sealed where it is written");
                frame.sealed = true;
                Ok(())
            }
            Method::ExecGrantEndorse => {
                let grant = self.of_kind(at, ObjectType::ExecGrant)?;
                let frame = self.of_kind(self.resolve(r.words[0])?, ObjectType::Frame)?;
                let to = self.resolve(r.words[1])?;
                if self.caps.borrow().contains_key(&to) {
                    return Err(Status::OccupiedSlot);
                }
                if !self.objects.borrow()[&frame.object].sealed {
                    return Err(Status::NotSealed);
                }
                self.hang(to, grant.object, 0, false, Some(at));
                self.caps.borrow_mut().get_mut(&to).unwrap().ticket = Some(frame.object);
                Ok(())
            }
            Method::AddressSpaceSetTrapPage => {
                let space = self.of_kind(at, ObjectType::AddressSpace)?.object;
                let frame = self.cap(self.resolve(r.words[0])?)?.object;
                let mut objects = self.objects.borrow_mut();
                let run = |m: &&(Id, u64, Access)| m.0 == space && m.2 == Access::Exec;
                let there = objects[&frame].mappings.iter().find(run).map(|m| m.1);
                let there = there.expect("a trap page that is not run there");
                objects.get_mut(&space).unwrap().trap_page = Some(there);
                Ok(())
            }
            Method::ThreadSetSpace
            | Method::ThreadSetRoot
            | Method::ThreadSetIpcBuffer
            | Method::ThreadSetFaultEndpoint
            | Method::ThreadBindNotification
            | Method::ThreadBindSchedContext
            | Method::ThreadSetReserve
            | Method::ThreadWriteRegisters
            | Method::ThreadResume => self.thread(method, at, r),
            Method::AddressSpaceMapTable | Method::DmaDomainMapTable => self.map_table(at, r),
            Method::CNodeRevoke => {
                assert!(r.capability >> 32 == SlotAddr::root(0).raw() >> 32 || at.cnode == ROOT);
                self.revoke(slot(r.words[0])?)
            }
            Method::CNodeDelete => {
                let at = slot(r.words[0])?;
                let Ok(cap) = self.cap(at) else {
                    return Ok(());
                };
                let kind = self.objects.borrow()[&cap.object].kind;
                if kind == ObjectType::Untyped && cap.owner {
                    self.strip(at)?;
                }
                self.remove(at);
                Ok(())
            }
            Method::CNodeMint | Method::CNodeCopyOwner | Method::CNodeCopy => {
                let to = slot(r.words[1])?;
                let from = self.resolve(r.words[0])?;
                let cap = self.cap(from)?;
                if self.caps.borrow().contains_key(&to) {
                    return Err(Status::OccupiedSlot);
                }
                self.blocked(cap.object)?;
                assert!(cap.ticket.is_none(), "a ticket is copied");
                assert!(
                    cap.badge == 0 || method != Method::CNodeMint,
                    "a second badge"
                );
                let owner = method == Method::CNodeCopyOwner;
                assert!(cap.owner || !owner);
                let kept = Rights::from_raw(r.words[2] as u8).unwrap();
                let owner = owner && kept.contains(Rights::REVOKE);
                let badge = if method == Method::CNodeMint {
                    r.words[3]
                } else {
                    cap.badge
                };
                self.hang(to, cap.object, badge, owner, Some(from));
                Ok(())
            }
            Method::CNodeMove => {
                let to = slot(r.words[1])?;
                let from = self.resolve(r.words[0])?;
                self.moved(from, to)
            }
            other => self.device(other, at, r),
        }
    }

    /// What a thread is told.
    fn thread(&self, method: Method, at: Place, r: &Registers) -> Result<(), Status> {
        let id = self.of_kind(at, ObjectType::Thread)?.object;
        let named = |kind| -> Result<Option<Id>, Status> {
            Ok(Some(self.of_kind(self.resolve(r.words[0])?, kind)?.object))
        };
        let mut thread = self.objects.borrow()[&id].thread.clone();
        match method {
            Method::ThreadSetSpace => thread.space = named(ObjectType::AddressSpace)?,
            Method::ThreadSetRoot => thread.root = named(ObjectType::CNode)?,
            Method::ThreadSetIpcBuffer => thread.buffer = named(ObjectType::Frame)?,
            Method::ThreadSetFaultEndpoint => {
                let cap = self.of_kind(self.resolve(r.words[0])?, ObjectType::Endpoint)?;
                thread.faults = Some((cap.object, cap.badge));
            }
            Method::ThreadBindSchedContext | Method::ThreadSetReserve => {
                let sched = named(ObjectType::SchedContext)?;
                let objects = self.objects.borrow();
                let mut threads = objects.values().map(|o| &o.thread);
                let place = if method == Method::ThreadSetReserve {
                    &mut thread.reserve
                } else {
                    &mut thread.time
                };
                if place.is_some() || threads.any(|t| t.time == sched || t.reserve == sched) {
                    return Err(Status::AlreadyMapped);
                }
                *place = sched;
            }
            Method::ThreadBindNotification => thread.bound = named(ObjectType::Notification)?,
            Method::ThreadWriteRegisters => thread.registers = true,
            _ => {
                assert!(thread.space.is_some() && thread.root.is_some());
                assert!(thread.buffer.is_some() && thread.registers);
                assert!(!thread.runs, "resumed twice");
                thread.runs = true;
            }
        }
        self.objects.borrow_mut().get_mut(&id).unwrap().thread = thread;
        Ok(())
    }

    /// The registers of an answer: a status, a label, words.
    pub fn answer(r: &mut Registers, status: Option<Status>, label: u16, words: &[u64], caps: u8) {
        r.trap = status.map_or(0, |e| u64::from(e.raw()));
        r.info = MessageInfo::new(label, words.len() as u8, caps)
            .unwrap()
            .raw();
        r.words = [0; 6];
        r.words[..words.len()].copy_from_slice(words);
    }

    pub fn moved(&self, from: Place, to: Place) -> Result<(), Status> {
        let cap = self.cap(from)?;
        if self.caps.borrow().contains_key(&to) {
            return Err(Status::OccupiedSlot);
        }
        if self.revoking.get() == Some(from) {
            return Err(Status::RevokeInProgress);
        }
        let mut caps = self.caps.borrow_mut();
        caps.remove(&from);
        caps.insert(to, cap);
        for other in caps.values_mut() {
            if other.parent == Some(from) {
                other.parent = Some(to);
            }
        }
        Ok(())
    }
}

pub fn place(cnode: Id, index: u32) -> Place {
    Place { cnode, index }
}

impl Gate for Small {
    fn enter(&self, r: &mut Registers) {
        self.made.set(self.made.get().wrapping_add(1));
        self.tick();
        if r.trap == Trap::Yield.raw() {
            r.trap = 0;
            return;
        }
        assert_eq!(r.trap, Trap::Call.raw());
        // Whoever serves calls nobody: whoever it waited for could
        // wait for it.
        if let Ok(to) = self.resolve(r.capability).and_then(|at| self.cap(at)) {
            let kind = self.objects.borrow()[&to.object].kind;
            if kind == ObjectType::Endpoint {
                let server = self.server.borrow_mut().take();
                let mut server = server.expect("it calls somebody");
                server(self, to.badge, r);
                *self.server.borrow_mut() = Some(server);
                return;
            }
        }
        let method = Method::from_raw(MessageInfo::from_raw(r.info).unwrap().label()).unwrap();
        if self.root.get() != ROOT {
            self.traps.set(self.traps.get() + 1);
            if let Some((left, status)) = self.fails.get() {
                self.fails.set((left != 0).then(|| (left - 1, status)));
                if left == 0 {
                    self.failed.set(Some(method));
                    Small::answer(r, Some(status), 0, &[], 0);
                    return;
                }
            }
        }
        if method == Method::ReplyMeeting {
            let gone = match self.caller_leaves.get() {
                Some(0) => true,
                Some(n) => {
                    self.caller_leaves.set(Some(n - 1));
                    false
                }
                None => false,
            };
            r.trap = 0;
            r.info = MessageInfo::new(0, 1, 0).unwrap().raw();
            r.words = [u64::from(!gone), 0, 0, 0, 0, 0];
            return;
        }
        let put_off = matches!(
            method,
            Method::UntypedRetype
                | Method::FrameMap
                | Method::AddressSpaceMapTable
                | Method::DmaDomainMapTable
                | Method::DmaDomainAttach
                | Method::IommuControlMakeDomain
                | Method::IrqControlIssueHandler
                | Method::CNodeRevoke
                | Method::CNodeDelete
        ) && self.random(64) < self.trouble.get();
        let put_off = put_off
            || method == Method::CNodeDelete
                && match self.undeleted.get() {
                    (0, 0) => false,
                    (0, n) => {
                        self.undeleted.set((0, n - 1));
                        true
                    }
                    (after, n) => {
                        self.undeleted.set((after - 1, n));
                        false
                    }
                };
        let done = if put_off {
            Err([Status::Busy, Status::Preempted][self.random(2) as usize])
        } else {
            self.resolve(r.capability)
                .and_then(|at| self.method(method, at, r))
        };
        r.trap = done.err().map_or(0, |e| u64::from(e.raw()));
        let word = self.word.take().filter(|_| done.is_ok());
        r.info = MessageInfo::new(0, word.is_some().into(), 0).unwrap().raw();
        if let Some(word) = word {
            r.words[0] = word;
        }
    }
}

pub const FIRST_FREE: u32 = 100;
pub const END_FREE: u32 = 16000;

/// The boot information of a machine with these blocks, the first in
/// slot 20.
pub fn boot(blocks: &[u8]) -> Vec<u64> {
    let mut base = 0u64;
    let memory: Vec<Memory> = blocks
        .iter()
        .enumerate()
        .map(|(n, bits)| {
            base = base.next_multiple_of(1 << bits);
            let block = Memory {
                base,
                bits: *bits,
                slot: 20 + n as u32,
            };
            base += 1 << bits;
            block
        })
        .collect();
    let contents = Contents {
        header: Header {
            root_slot_bits: 14,
            boot_core: 0,
            free_first: FIRST_FREE,
            free_end: END_FREE,
            time_hz: 0,
            lost: 0,
        },
        memory: &memory,
        devices: &[],
        config: &[],
        processors: &[],
        taken: &[],
        objects: &[],
        firmware: &[],
        functions: &[],
        groups: &[],
    };
    let mut words = vec![0u64; contents.words().unwrap() as usize];
    contents
        .write(|at, word| {
            words[at as usize] = word;
            Some(())
        })
        .unwrap();
    words
}
