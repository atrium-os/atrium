//! The manager against a small kernel that keeps what the design note
//! says of the real one (§2): blocks that begin anew only when
//! nothing made from them is left, frames that are held for a while
//! after they are gone, capabilities that hang under what they were
//! made from, one mapping of an address. Many clients ask at random,
//! some of them nonsense, and after every request the books are held
//! against that kernel.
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
use columen_abi::boot::{Contents, Header, Info, Memory};
use columen_abi::{MessageInfo, Method, Trap};
use columen_rt::record::{self, Given, Places, Record};
use columen_rt::Registers;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::vec;
use std::vec::Vec;

type Id = usize;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
struct Place {
    cnode: Id,
    index: u32,
}

#[derive(Clone, Debug)]
struct Capability {
    object: Id,
    badge: u64,
    owner: bool,
    parent: Option<Place>,
    /// The mapping made through it.
    mapped: Option<(Id, u64)>,
}

#[derive(Clone, Debug)]
struct Object {
    kind: ObjectType,
    bits: u8,
    /// Physical, for what is memory.
    base: u64,
    from: Option<Id>,
    /// Of untyped memory: bytes used at its start, and headers.
    mark: u64,
    headers: u64,
    /// Things made from it, and frames of them still held.
    children: usize,
    /// Of a page: whether something was written since it was made.
    written: bool,
    /// Of an address space: tables and pages.
    tables: BTreeMap<(u64, u64), Id>,
    pages: BTreeMap<u64, Id>,
}

struct Small {
    objects: RefCell<BTreeMap<Id, Object>>,
    caps: RefCell<BTreeMap<Place, Capability>>,
    held: RefCell<Vec<(Id, u32)>>,
    next: Cell<Id>,
    random: Cell<u64>,
    /// How often in 64 the kernel puts something off; a frame is held
    /// this many calls.
    trouble: Cell<u64>,
    hold: Cell<u32>,
    /// After so many steps of a revoke, so many are cut short before
    /// they did anything.
    slow: Cell<(u32, u32)>,
    /// The slot of the revoke that is not finished. A thread has one
    /// at most.
    revoking: Cell<Option<Place>>,
    /// After so many deletes, so many are put off.
    undeleted: Cell<(u32, u32)>,
    /// The caller has gone, after so many questions.
    caller_leaves: Cell<Option<u32>>,
    /// Refuse the mapping after so many more, with this.
    refuse_map: Cell<Option<(u32, Status)>>,
    /// Refuse to make untyped memory from a chunk, for no reason.
    refuse_half: Cell<bool>,
    /// The root CNode of whoever makes the call.
    root: Cell<Id>,
}

const ROOT: Id = 1;
/// The clients' CNodes.
const CLIENTS: Id = 2;
const REVOKE_STEP: usize = 32;

fn object(kind: ObjectType, bits: u8, base: u64, from: Option<Id>) -> Object {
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
    }
}

impl Small {
    fn new(seed: u64) -> Small {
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
        };
        for id in [ROOT, CLIENTS] {
            let cnode = object(ObjectType::CNode, 14, 0, None);
            small.objects.borrow_mut().insert(id, cnode);
        }
        small
    }

    fn random(&self, below: u64) -> u64 {
        let mut x = self.random.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.random.set(x);
        (x >> 8) % below
    }

    /// Something that was there before the manager.
    fn put(&self, index: u32, kind: ObjectType, bits: u8, base: u64) -> SlotAddr {
        let id = self.fresh(object(kind, bits, base, None));
        self.hang(place(ROOT, index), id, 0, true, None);
        SlotAddr::root(index)
    }

    fn fresh(&self, object: Object) -> Id {
        let id = self.next.get();
        self.next.set(id + 1);
        self.objects.borrow_mut().insert(id, object);
        id
    }

    fn hang(&self, at: Place, object: Id, badge: u64, owner: bool, parent: Option<Place>) {
        let cap = Capability {
            object,
            badge,
            owner,
            parent,
            mapped: None,
        };
        let before = self.caps.borrow_mut().insert(at, cap);
        assert!(before.is_none(), "a full slot was filled");
    }

    fn resolve(&self, raw: u64) -> Result<Place, Status> {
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

    fn cap(&self, at: Place) -> Result<Capability, Status> {
        self.caps
            .borrow()
            .get(&at)
            .cloned()
            .ok_or(Status::EmptySlot)
    }

    fn of_kind(&self, at: Place, kind: ObjectType) -> Result<Capability, Status> {
        let cap = self.cap(at)?;
        if self.objects.borrow()[&cap.object].kind == kind {
            Ok(cap)
        } else {
            Err(Status::WrongKind)
        }
    }

    /// Frames that are held come nearer to being forgotten.
    fn tick(&self) {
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
    fn remove(&self, at: Place) {
        let cap = self.caps.borrow_mut().remove(&at).unwrap();
        if self.revoking.get() == Some(at) {
            self.revoking.set(None);
        }
        if let Some((space, address)) = cap.mapped {
            if let Some(space) = self.objects.borrow_mut().get_mut(&space) {
                // Not there if the table it was in went before it.
                space.pages.remove(&address);
            }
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

    fn revoke(&self, at: Place) -> Result<(), Status> {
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
    fn strip(&self, at: Place) -> Result<(), Status> {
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
    fn blocked(&self, object: Id) -> Result<(), Status> {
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

    fn retype(&self, at: Place, r: &Registers) -> Result<(), Status> {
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
            ObjectType::Untyped | ObjectType::Frame => 1u64 << bits,
            ObjectType::CNode => 128u64 << bits,
            ObjectType::PageTable => 4096,
            _ => 64,
        };
        let held = self.held.borrow().iter().any(|(id, _)| *id == cap.object);
        let mut objects = self.objects.borrow_mut();
        let memory = objects.get_mut(&cap.object).unwrap();
        let refuse = bits < CHUNK_BITS && self.refuse_half.get() && self.root.get() == ROOT;
        if kind == ObjectType::Untyped && (bits >= memory.bits || refuse) {
            return Err(Status::BadArgument);
        }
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
        let made = object(kind, bits, memory.base + from, Some(cap.object));
        drop(objects);
        let id = self.fresh(made);
        self.hang(to, id, 0, true, Some(at));
        Ok(())
    }

    fn map(&self, at: Place, r: &Registers) -> Result<(), Status> {
        let frame = self.of_kind(at, ObjectType::Frame)?;
        let space = self.of_kind(self.resolve(r.words[0])?, ObjectType::AddressSpace)?;
        let address = r.words[1] & !0xfff;
        assert_eq!(r.words[1] & 0xfff, u64::from(Access::Write.raw()));
        if let Some((left, status)) = self.refuse_map.get() {
            self.refuse_map.set((left != 0).then(|| (left - 1, status)));
            if left == 0 {
                return Err(status);
            }
        }
        let bits = self.objects.borrow()[&frame.object].bits;
        assert_eq!(address % (1 << bits), 0);
        let mut objects = self.objects.borrow_mut();
        let there = objects.get_mut(&space.object).unwrap();
        if !there.tables.contains_key(&(4, address >> 21 << 21)) {
            return Err(Status::NotConfigured);
        }
        let end = address + (1 << bits);
        assert!(there.pages.range(address..end).next().is_none());
        assert!(frame.mapped.is_none());
        there.pages.insert(address, frame.object);
        drop(objects);
        self.caps.borrow_mut().get_mut(&at).unwrap().mapped = Some((space.object, address));
        Ok(())
    }

    fn map_table(&self, at: Place, r: &Registers) -> Result<(), Status> {
        let space = self.of_kind(at, ObjectType::AddressSpace)?;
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

    fn method(&self, method: Method, at: Place, r: &Registers) -> Result<(), Status> {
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
                let mut objects = self.objects.borrow_mut();
                objects.get_mut(&space).unwrap().pages.remove(&address);
                Ok(())
            }
            Method::AddressSpaceMapTable => self.map_table(at, r),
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
            Method::CNodeMint | Method::CNodeCopyOwner => {
                let to = slot(r.words[1])?;
                let from = self.resolve(r.words[0])?;
                let cap = self.cap(from)?;
                if self.caps.borrow().contains_key(&to) {
                    return Err(Status::OccupiedSlot);
                }
                self.blocked(cap.object)?;
                assert!(cap.badge == 0, "a second badge");
                let owner = method == Method::CNodeCopyOwner;
                assert!(cap.owner || !owner);
                let kept = Rights::from_raw(r.words[2] as u8).unwrap();
                let owner = owner && kept.contains(Rights::REVOKE);
                let badge = if method == Method::CNodeCopyOwner {
                    cap.badge
                } else {
                    r.words[3]
                };
                self.hang(to, cap.object, badge, owner, Some(from));
                Ok(())
            }
            Method::CNodeMove => {
                let to = slot(r.words[1])?;
                let from = self.resolve(r.words[0])?;
                self.moved(from, to)
            }
            other => panic!("{}", other.name()),
        }
    }

    fn moved(&self, from: Place, to: Place) -> Result<(), Status> {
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

fn place(cnode: Id, index: u32) -> Place {
    Place { cnode, index }
}

impl Gate for Small {
    fn enter(&self, r: &mut Registers) {
        self.tick();
        if r.trap == Trap::Yield.raw() {
            r.trap = 0;
            return;
        }
        assert_eq!(r.trap, Trap::Call.raw());
        // The manager calls nobody: whoever it waited for could wait
        // for it.
        if let Ok(to) = self.resolve(r.capability).and_then(|at| self.cap(at)) {
            let kind = self.objects.borrow()[&to.object].kind;
            assert_ne!(kind, ObjectType::Endpoint, "it calls somebody");
        }
        let method = Method::from_raw(MessageInfo::from_raw(r.info).unwrap().label()).unwrap();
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
        r.info = MessageInfo::new(0, 0, 0).unwrap().raw();
    }
}

// ---- a manager over it -------------------------------------------------

const CHUNK_CNODE: u32 = 10;
const HELD_CNODE: u32 = 11;
const ENDPOINT: u32 = 12;
const REPLY: u32 = 13;
const OWN_ROOT: u32 = 14;
const LANDING: u32 = 15;
const FIRST_FREE: u32 = 100;
const END_FREE: u32 = 16000;

fn boot(blocks: &[u8]) -> Vec<u64> {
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

/// What a client believes of one account.
#[derive(Default, Debug)]
struct Client {
    number: u64,
    opener: u64,
    limit: u64,
    space: Option<Id>,
    /// What it got: address and pages.
    got: BTreeMap<u64, u64>,
    allowed: u32,
    closing: bool,
}

struct Bench<'a> {
    gate: &'a Small,
    /// The slots of the root CNode it began with.
    free: u32,
    manager: Manager<'a, Small>,
    clients: Vec<Client>,
    next_slot: u32,
    /// How often each label was answered with each, and a few things
    /// more: a run that never came to something shows nothing of it.
    came: BTreeMap<(u16, u16), u32>,
}

/// In `came`: a part of what was asked for; two page chunks at once;
/// a chunk that is going; an opener that never heard; one refused.
const PART: (u16, u16) = (99, 0);
const TWO: (u16, u16) = (99, 1);
const GOING: (u16, u16) = (99, 2);
const UNHEARD: (u16, u16) = (99, 3);
const NOT_TAKEN: (u16, u16) = (99, 4);

const OPENERS: [u64; 3] = [MASTER, OPENER | 2, OPENER | 3];

/// Everything a manager borrows.
struct Stage {
    gate: Small,
    rows: Vec<Chunk>,
    accounts: Vec<Account>,
    blocks: Vec<u8>,
}

impl Stage {
    fn new(seed: u64, blocks: &[u8], rows: usize) -> Stage {
        Stage {
            gate: Small::new(seed),
            rows: vec![Chunk::EMPTY; rows],
            accounts: vec![Account::EMPTY; MOST_ACCOUNTS],
            blocks: blocks.to_vec(),
        }
    }

    fn bench(&mut self) -> (Bench<'_>, u64) {
        let gate = &self.gate;
        let words = boot(&self.blocks);
        let info = Info::read(&words).unwrap();
        for block in info.entries::<Memory>() {
            gate.put(block.slot, ObjectType::Untyped, block.bits, block.base);
        }
        gate.put(CHUNK_CNODE, ObjectType::CNode, CHUNKS_BITS, 0);
        gate.put(HELD_CNODE, ObjectType::CNode, HELD_BITS, 0);
        gate.put(ENDPOINT, ObjectType::Endpoint, 0, 0);
        gate.put(REPLY, ObjectType::Reply, 0, 0);
        gate.hang(place(ROOT, OWN_ROOT), ROOT, 0, false, None);
        let own = Own {
            root: Cap::at(SlotAddr::root(OWN_ROOT)),
            chunks: Cap::at(SlotAddr::root(CHUNK_CNODE)),
            held: Cap::at(SlotAddr::root(HELD_CNODE)),
            endpoint: Cap::at(SlotAddr::root(ENDPOINT)),
            reply: Cap::at(SlotAddr::root(REPLY)),
            landing: LANDING,
        };
        let (manager, beyond) = Manager::over(
            Kernel::new(gate),
            own,
            Slots::of_boot(&info).unwrap(),
            &Untypeds::of_boot(&info).unwrap(),
            &mut self.rows,
            &mut self.accounts,
        );
        let bench = Bench {
            gate,
            free: manager.slots.free(),
            manager,
            clients: Vec::new(),
            next_slot: 1,
            came: BTreeMap::new(),
        };
        (bench, beyond)
    }

    /// As the program begins it: from a start record, with what
    /// [`Needs`] says and no more.
    fn begun(&mut self) -> (Bench<'_>, u64) {
        const OWN: u32 = 3;
        const FIRST: u32 = 5;
        let gate = &self.gate;
        let needs = Needs::of(self.blocks.iter().copied());
        gate.hang(place(ROOT, 2), ROOT, 0, false, None);
        gate.put(OWN, ObjectType::Untyped, needs.own_bits, 1 << 40);
        gate.put(4, ObjectType::Endpoint, 0, 0);
        let mut given = vec![
            (Given::Memory, OWN, u64::from(needs.own_bits)),
            (Given::Serves, 4, 0),
        ];
        let mut base = 0u64;
        for (slot, bits) in (FIRST..).zip(&self.blocks) {
            base = base.next_multiple_of(1 << bits);
            gate.put(slot, ObjectType::Untyped, *bits, base);
            given.push((Given::Block, slot, u64::from(*bits)));
            base += 1 << bits;
        }
        let free = FIRST + self.blocks.len() as u32;
        given.push((Given::Free, free, 1 << needs.slot_bits));
        let places = Places {
            trap_page: 0x4000,
            buffer: 0x6000,
            stack: 0x8000,
            stack_end: 0xc000,
        };
        let page = record::write(&places, &given).unwrap();
        let words: Vec<u64> = page
            .chunks(8)
            .map(|w| u64::from_le_bytes(w.try_into().unwrap()))
            .collect();
        let record = Record::read(&words).unwrap();
        let (manager, _, beyond) = Manager::begin(
            Kernel::new(gate),
            Cap::at(SlotAddr::root(2)),
            Cap::at(SlotAddr::root(4)),
            &Untypeds::of_record(&record, Given::Memory).unwrap(),
            Slots::of_record(&record).unwrap(),
            &Untypeds::of_record(&record, Given::Block).unwrap(),
            &mut self.rows,
            &mut self.accounts,
        )
        .unwrap();
        let bench = Bench {
            gate,
            free: manager.slots.free(),
            manager,
            clients: Vec::new(),
            next_slot: 1,
            came: BTreeMap::new(),
        };
        (bench, beyond)
    }
}

impl Bench<'_> {
    fn ask(&mut self, badge: u64, label: u16, words: &[u64]) -> Answer {
        let request = Request {
            badge,
            label,
            count: words.len() as u8,
            word: words.first().copied().unwrap_or(0),
            took: self
                .gate
                .caps
                .borrow()
                .contains_key(&place(ROOT, self.manager.own.landing)),
        };
        let answer = self.manager.handle(&request);
        self.count((label, answer.label));
        answer
    }

    fn count(&mut self, what: (u16, u16)) {
        *self.came.entry(what).or_default() += 1;
    }

    /// An address space as a cell's builder has it: with its top
    /// table. Its copy is on its way with the next request.
    fn send_space(&mut self) -> Id {
        let mut space = object(ObjectType::AddressSpace, 0, 0, None);
        space.tables.insert((1, 0), 0);
        let id = self.gate.fresh(space);
        let own = self.slot();
        self.gate.hang(own, id, 0, true, None);
        self.gate.hang(
            place(ROOT, self.manager.own.landing),
            id,
            0,
            false,
            Some(own),
        );
        id
    }

    fn slot(&mut self) -> Place {
        self.next_slot += 1;
        place(CLIENTS, self.next_slot)
    }

    fn open(&mut self, opener: u64, limit: u64, taken: bool) -> Option<usize> {
        let answer = self.ask(opener, OPEN, &[limit]);
        if answer.label != DONE {
            return None;
        }
        let number = answer.words()[0];
        self.gift(&answer, taken);
        if !taken {
            return None;
        }
        self.clients.push(Client {
            number,
            opener,
            limit,
            ..Client::default()
        });
        Some(self.clients.len() - 1)
    }

    /// Hand over what the answer names, as the server's loop does:
    /// where it is now.
    fn gift(&mut self, answer: &Answer, taken: bool) -> Option<Place> {
        let mut to = None;
        if taken {
            let held = self
                .gate
                .cap(place(ROOT, self.manager.own.held.slot().index()))
                .unwrap()
                .object;
            let slot = self.slot();
            self.gate.moved(place(held, HANDOUT), slot).unwrap();
            if let Some(Gift::Account(_)) = answer.gift {
                let cap = self.gate.cap(slot).unwrap();
                assert_eq!((cap.badge, cap.owner), (answer.words()[0], false));
            }
            to = Some(slot);
        }
        // What the kernel puts off is asked for until it is done.
        for _ in 0..100 {
            if self.manager.settle(answer, taken).is_ok() {
                self.count(if taken { (0, 0) } else { NOT_TAKEN });
                return to;
            }
            self.count(UNHEARD);
        }
        panic!("not settled");
    }

    fn give_space(&mut self, c: usize) -> Answer {
        let id = self.send_space();
        let (opener, number) = (self.clients[c].opener, self.clients[c].number);
        let answer = self.ask(opener, SPACE, &[number]);
        if answer.label == DONE {
            assert!(self.clients[c].space.is_none());
            self.clients[c].space = Some(id);
        }
        answer
    }

    fn get(&mut self, c: usize, pages: u64) -> Answer {
        let answer = self.ask(self.clients[c].number, GET, &[pages]);
        if answer.label == DONE && !answer.words().is_empty() {
            let (at, done) = (answer.words()[0], answer.words()[1]);
            assert!(done != 0 && done <= pages);
            if done < pages {
                self.count(PART);
            }
            // All of it is there, and nobody has written to it.
            let space = self.clients[c].space.unwrap();
            let mut next = at;
            while next < at + done * 4096 {
                let frame = self.gate.objects.borrow()[&space].pages[&next];
                let mut objects = self.gate.objects.borrow_mut();
                let frame = objects.get_mut(&frame).unwrap();
                assert!(!frame.written);
                frame.written = true;
                next += 1 << frame.bits;
            }
            assert_eq!(next, at + done * 4096);
            assert!(self.clients[c].got.insert(at, done).is_none());
        }
        answer
    }

    fn let_go(&mut self, c: usize, at: u64) -> Answer {
        let answer = self.ask(self.clients[c].number, LET_GO, &[at]);
        match answer.label {
            DONE => assert!(self.clients[c].got.remove(&at).is_some()),
            REFUSED => assert!(!self.clients[c].got.contains_key(&at)),
            _ => {}
        }
        answer
    }

    /// Close to the end: how often it was asked.
    fn close(&mut self, c: usize) -> usize {
        for n in 1..100_000 {
            if self.close_step(c) {
                return n;
            }
        }
        panic!("never closed");
    }

    fn close_step(&mut self, c: usize) -> bool {
        let (opener, number) = (self.clients[c].opener, self.clients[c].number);
        self.clients[c].closing = true;
        let answer = self.ask(opener, CLOSE, &[number]);
        assert_eq!(answer.label, DONE);
        if answer.words() == [0] {
            self.clients.swap_remove(c);
            return true;
        }
        false
    }

    /// The books, held against the kernel and what the clients think.
    fn check(&self) {
        let m = &self.manager;
        let mut seen = BTreeSet::new();
        let (mut held, mut promised) = (0, 0);
        for (a, account) in m.accounts.iter().enumerate() {
            if account.number == 0 {
                assert_eq!(account.first, NONE);
                continue;
            }
            promised += account.limit;
            held += account.held;
            assert!(account.held <= account.limit);
            let (mut n, mut before, mut count, mut pages) = (account.first, NONE, 0, 0);
            while n != NONE {
                assert!(seen.insert(n), "chunk {n} is in two lists");
                let chunk = &m.chunks[usize::from(n)];
                assert_eq!((chunk.prev, usize::from(chunk.account)), (before, a));
                assert!(matches!(chunk.kind, Kind::Allowance | Kind::Pages));
                pages += u32::from(chunk.kind == Kind::Pages);
                count += 1;
                (before, n) = (n, chunk.next);
            }
            assert_eq!((count, pages), (account.held, account.pages));
            assert_eq!(account.home == NONE, pages == 0);
            let client = self.clients.iter().find(|c| c.number == account.number);
            let client = client.expect("an account of nobody's");
            assert_eq!(client.closing, account.closing);
            assert_eq!(client.space.is_some(), account.space);
            if account.closing {
                continue;
            }
            // Its allowance is the chunks it took.
            assert_eq!(account.held - account.pages, client.allowed);
            // Its pages are what it got, and no more.
            if let Some(space) = client.space {
                let mut want = 0;
                for pages in client.got.values() {
                    want += pages;
                }
                let objects = self.gate.objects.borrow();
                let there: u64 = objects[&space]
                    .pages
                    .values()
                    .map(|f| 1u64 << (objects[f].bits - 12))
                    .sum();
                assert_eq!(there, want, "account {a}");
            }
        }
        assert_eq!((held, promised), (m.in_accounts, m.promised));
        assert!(m.promised <= m.all);
        // The rest: came back, not cut yet, or lost.
        let (mut n, last) = m.returned;
        while n != NONE {
            assert!(seen.insert(n), "chunk {n} is in two lists");
            assert_eq!(m.chunks[usize::from(n)].kind, Kind::Returned);
            if m.chunks[usize::from(n)].next == NONE {
                assert_eq!(n, last);
            }
            n = m.chunks[usize::from(n)].next;
        }
        let of = |kind| m.chunks.iter().filter(|c| c.kind == kind).count();
        let made: usize = m.blocks.iter().flatten().map(|b| b.made).sum();
        let count: usize = m.blocks.iter().flatten().map(|b| b.count).sum();
        assert_eq!((m.lost, m.stuck), (of(Kind::Lost) as u32, 0));
        assert_eq!(seen.len() + of(Kind::Lost), made);
        assert_eq!(m.all as usize, count - of(Kind::Lost));
        // A slot of the root CNode for each page chunk.
        let free = self.free - of(Kind::Pages) as u32;
        assert_eq!(m.slots.free(), free);
        // No two frames share memory: the kernel would not let them,
        // so this is a check of the one here.
        let objects = self.gate.objects.borrow();
        let mut frames: Vec<(u64, u64)> = objects
            .values()
            .filter(|o| o.kind == ObjectType::Frame)
            .map(|o| (o.base, o.base + (1 << o.bits)))
            .collect();
        frames.sort_unstable();
        assert!(frames.windows(2).all(|w| w[0].1 <= w[1].0));
    }
}

/// What a random client does next.
fn step(b: &mut Bench<'_>, most: usize) {
    let g = b.gate;
    if g.random(40) == 0 {
        g.trouble.set([0, 0, 3, 20][g.random(4) as usize]);
        g.hold.set([0, 0, 5, 300][g.random(4) as usize]);
    }
    if g.random(25) == 0 {
        g.slow
            .set((g.random(4) as u32, TRIES + g.random(100) as u32));
    }
    g.caller_leaves
        .set((g.random(12) == 0).then(|| g.random(6) as u32));
    let errors = [Status::Busy, Status::NoMemory, Status::BadArgument];
    g.refuse_map
        .set((g.random(15) == 0).then(|| (g.random(20) as u32, errors[g.random(3) as usize])));
    let opener = OPENERS[1 + g.random(2) as usize];
    if b.clients.is_empty() || (b.clients.len() < most && g.random(10) == 0) {
        b.open(opener, 1 + g.random(5), g.random(5) != 0);
        return;
    }
    let c = g.random(b.clients.len() as u64) as usize;
    let number = b.clients[c].number;
    if b.clients[c].closing {
        b.close_step(c);
        return;
    }
    // One with a chunk that is going lets go of more now and then.
    let going = b.manager.accounts.iter();
    let going = going.filter(|a| a.going != NONE).map(|a| a.number);
    for number in going.collect::<Vec<u64>>() {
        let of = b
            .clients
            .iter()
            .position(|c| c.number == number && !c.closing);
        let Some(c) = of.filter(|_| g.random(3) == 0) else {
            continue;
        };
        if let Some(at) = b.clients[c].got.keys().next().copied() {
            b.let_go(c, at);
            return;
        }
    }
    let pages = [1, 2, 15, 16, 17, 100, 255, 256][g.random(8) as usize];
    match g.random(20) {
        0..=6 => {
            b.get(c, pages);
        }
        7..=12 => {
            let some = b.clients[c].got.keys().copied();
            let some: Vec<u64> = some.collect();
            if !some.is_empty() {
                b.let_go(c, some[g.random(some.len() as u64) as usize]);
            }
        }
        13 => {
            b.give_space(c);
        }
        14 | 15 => {
            let answer = b.ask(b.clients[c].opener, ALLOW, &[number]);
            if answer.label == DONE {
                let took = g.random(4) != 0;
                if let Some(at) = b.gift(&answer, took) {
                    b.clients[c].allowed += 1;
                    use_allowance(b, at);
                }
            }
        }
        16 => {
            b.close_step(c);
        }
        17 => {
            // Another's address, one inside something, none at all.
            let any: Vec<u64> = b
                .clients
                .iter()
                .flat_map(|c| c.got.keys().copied())
                .collect();
            let at = match g.random(4) {
                0 => g.random(u64::MAX),
                1 => REGION + g.random(1 << 26),
                _ if any.is_empty() => 0,
                n => any[g.random(any.len() as u64) as usize] + (n - 2) * 4096,
            };
            if !b.clients[c].got.contains_key(&at) {
                // Put off, if a chunk is still going, where a `GET`
                // ended early or was let go: no frame is there either.
                let label = b.let_go(c, at).label;
                let mut accounts = b.manager.accounts.iter();
                let going = accounts.any(|a| a.number == number && a.going != NONE);
                assert!(label == REFUSED || (label == LATER && going), "{at:#x}");
            }
        }
        18 => {
            // What only an opener may, asked by a cell; what is of
            // another opener's; labels and counts of no call.
            let other = OPENERS[1..].iter().find(|o| **o != b.clients[c].opener);
            for (badge, label, words) in [
                (number, CLOSE, &[number][..]),
                (number, ALLOW, &[number]),
                (number, OPEN, &[1]),
                (number, STATE, &[]),
                (*other.unwrap(), CLOSE, &[number]),
                (*other.unwrap(), ALLOW, &[number]),
                (*other.unwrap(), SPACE, &[number]),
                (b.clients[c].opener, GET, &[1]),
                (0, HELD, &[]),
                (number + 100_000, HELD, &[]),
                (opener, CLOSE, &[0]),
                (opener, OPEN, &[0]),
                (opener, OPEN, &[1 << 32]),
                (opener, OPEN, &[1, 1]),
                (number, GET, &[]),
                (number, GET, &[0]),
                (number, GET, &[1, 1]),
                (number, LET_GO, &[]),
                (number, GET, &[257]),
                (number, GET, &[65537]),
                (number, HELD, &[1]),
                (number, g.random(1 << 16) as u16 | 64, &[1]),
            ] {
                // With an address space nobody asked for, at times.
                if g.random(4) == 0 {
                    b.send_space();
                }
                let answer = b.ask(badge, label, words);
                assert_eq!(answer.label, REFUSED, "{badge:#x} {label} {words:?}");
            }
        }
        _ => {
            let answer = b.ask(number, HELD, &[]);
            assert_eq!(answer.label, DONE);
            assert_eq!(answer.words()[1], b.clients[c].limit);
        }
    }
}

/// A cell makes what it likes from a chunk: memory within memory, a
/// CNode, frames, more of them than one step of a revoke takes.
fn use_allowance(b: &mut Bench<'_>, chunk: Place) {
    let g = b.gate;
    g.root.set(CLIENTS);
    let make = |b: &mut Bench<'_>, from: Place, kind: ObjectType, bits: u8| {
        let to = b.slot();
        let r = Registers {
            words: [
                u64::from(kind.raw()),
                u64::from(bits),
                SlotAddr::root(to.index).raw(),
                0,
                0,
                0,
            ],
            ..Registers::of(Trap::Call)
        };
        g.retype(from, &r).map(|()| to)
    };
    // The chunk is whole: half of it can be had at once.
    let half = make(b, chunk, ObjectType::Untyped, CHUNK_BITS - 1).expect("not a whole chunk");
    for _ in 0..g.random(60) {
        let _ = make(b, half, ObjectType::Frame, 12);
    }
    let _ = make(b, chunk, ObjectType::CNode, 4);
    g.root.set(ROOT);
}

type Came = BTreeMap<(u16, u16), u32>;

fn random_run(seed: u64, steps: usize, blocks: &[u8], most: usize) -> Came {
    let mut stage = Stage::new(seed, blocks, 100);
    let (mut b, _) = stage.bench();
    let all = b.manager.state().all;
    for _ in 0..steps {
        step(&mut b, most);
        b.check();
        let accounts = b.manager.accounts.iter();
        let (mut two, mut going) = (false, false);
        for account in accounts {
            two |= account.pages > 1;
            going |= account.going != NONE;
        }
        for (what, is) in [(TWO, two), (GOING, going)] {
            if is {
                b.count(what);
            }
        }
    }
    b.gate.trouble.set(0);
    b.gate.hold.set(0);
    b.gate.slow.set((0, 0));
    b.gate.caller_leaves.set(None);
    while !b.clients.is_empty() {
        b.close(0);
    }
    b.check();
    // Everything is there again, and can all be had by one.
    let state = b.manager.state();
    assert_eq!((state.free, state.promised), (state.all, 0));
    assert_eq!(state.all, all, "a chunk was lost");
    let one = b.open(OPENERS[1], u64::from(all), true).unwrap();
    for _ in 0..all {
        let number = b.clients[one].number;
        let mut answer = b.ask(OPENERS[1], ALLOW, &[number]);
        for _ in 0..1000 {
            if answer.label != LATER {
                break;
            }
            answer = b.ask(OPENERS[1], ALLOW, &[number]);
        }
        assert_eq!(answer.label, DONE);
        let at = b.gift(&answer, true).unwrap();
        b.clients[one].allowed += 1;
        use_allowance(&mut b, at);
    }
    b.check();
    b.came
}

fn seeds() -> u64 {
    std::env::var("COLUMEN_MEMORY_SEEDS").map_or(48, |s| s.parse().unwrap())
}

#[test]
fn whatever_is_asked_the_books_are_right() {
    let lane = |lane: u64| {
        let mut all = Came::new();
        for seed in (0..seeds()).filter(|n| n % 4 == lane) {
            let blocks: &[u8] = [&[24, 25][..], &[12, 21, 23, 24]][(seed / 4 % 2) as usize];
            for (what, n) in random_run(0x9e37_79b9 * (seed + 1), 3000, blocks, 6) {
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
        (OPEN, DONE),
        (OPEN, LIMIT),
        (OPEN, LATER),
        (SPACE, DONE),
        (SPACE, REFUSED),
        (ALLOW, DONE),
        (ALLOW, LIMIT),
        (ALLOW, LATER),
        (CLOSE, DONE),
        (GET, DONE),
        (GET, LIMIT),
        (GET, LATER),
        (GET, FAILED),
        (LET_GO, DONE),
        (LET_GO, REFUSED),
        (LET_GO, LATER),
        PART,
        TWO,
        GOING,
        UNHEARD,
        NOT_TAKEN,
    ] {
        assert!(
            came.get(&what).is_some_and(|n| *n >= 5),
            "{what:?} {:?}",
            came.get(&what)
        );
    }
}

/// The room of each CNode it begins with, against what goes in.
#[test]
fn what_it_is_to_be_given_is_enough() {
    let many = [30; MOST_GIVEN - 5];
    let most = [35, 24];
    for (blocks, chunks) in [
        (&[22][..], 1),
        (&[24, 22], 8),
        (&[29], 255),
        (&[29, 22], 256),
        (&[30, 26], 511 + 31),
        (&[34], 8191),
        (&[34, 22], 8192),
        (&many, MOST_CHUNKS),
        (&most, MOST_CHUNKS),
    ] {
        let needs = Needs::of(blocks.iter().copied());
        let mut stage = Stage::new(1, blocks, chunks);
        let (mut b, beyond) = stage.begun();
        let all = usize::try_from(b.manager.state().all).unwrap();
        assert_eq!(all, chunks, "{blocks:?}");
        assert_eq!(beyond > 0, chunks == MOST_CHUNKS, "{blocks:?}");
        let room = |cap: Cap<CNode>| {
            let at = place(ROOT, cap.slot().index());
            let object = b.gate.cap(at).unwrap().object;
            1usize << b.gate.objects.borrow()[&object].bits
        };
        // Slot nought is no slot, and each chunk has one.
        assert!(room(b.manager.own.chunks) > all);
        assert_eq!(room(b.manager.own.held), 1 << HELD_BITS);
        // Every chunk can have its CNode's slot in the root CNode, at
        // once, beside what was given and what was made.
        let mut slots = 0;
        while b.manager.slots.take().is_some() {
            slots += 1;
        }
        assert!(slots >= all, "{blocks:?}: {slots} slots for {all}");
        assert!(1 << needs.slot_bits <= columen_abi::MAX_CNODE_SLOTS);
    }
}

/// It serves with what it began with, whatever is asked.
#[test]
fn begun_from_a_record_it_serves() {
    let mut stage = Stage::new(7, &[24, 23], 64);
    let (mut b, beyond) = stage.begun();
    assert_eq!((b.manager.state().all, beyond), (10, 0));
    let c = b.open(MASTER, 2, true).unwrap();
    assert_eq!(b.give_space(c).label, DONE);
    assert_eq!(b.get(c, 256).label, DONE);
    b.check();
}

#[test]
fn the_chunks_of_the_blocks_are_counted() {
    // One is lost to headers in each; none in a block of one chunk.
    let mut stage = Stage::new(1, &[12, 21, 22, 24, 25], 100);
    let (b, beyond) = stage.bench();
    assert_eq!((b.manager.state().all, beyond), (1 + 7 + 15, 0));
    let mut stage = Stage::new(1, &[24, 25], 10);
    let (b, beyond) = stage.bench();
    assert_eq!((b.manager.state().all, beyond), (10, 12));
}

#[test]
fn a_limit_is_met_and_more_than_there_is_is_not_promised() {
    let mut stage = Stage::new(1, &[24], 100);
    let (mut b, _) = stage.bench();
    let c = b.open(OPENERS[1], 2, true).unwrap();
    assert_eq!(b.ask(OPENERS[1], OPEN, &[6]).label, LIMIT);
    assert!(b.open(OPENERS[2], 5, true).is_some());
    assert_eq!(b.ask(MASTER, OPEN, &[1]).label, LIMIT);
    assert_eq!(b.ask(MASTER, STATE, &[]).words(), [7, 7, 7, 21, 0, 0]);

    // No address space, no pages; only one, and once.
    assert_eq!(b.get(c, 1).label, REFUSED);
    assert_eq!(b.give_space(c).label, DONE);
    assert_eq!(b.give_space(c).label, REFUSED);
    let mut pages = 0;
    let last = loop {
        let answer = b.get(c, 16);
        if answer.label != DONE {
            break answer;
        }
        assert_eq!(answer.words()[1], 16);
        pages += 16;
    };
    // Two chunks, the CNode and the tables of each less, and what is
    // kept for tables in the first.
    assert_eq!(last.label, LIMIT);
    assert_eq!(pages, 448 + 480);
    assert_eq!(b.ask(b.clients[c].number, HELD, &[]).words(), [2, 2, 21]);
    let answer = b.ask(OPENERS[1], ALLOW, &[b.clients[c].number]);
    assert_eq!(answer.label, LIMIT);
    // The other is not touched by it.
    assert_eq!(b.give_space(1).label, DONE);
    assert_eq!(b.get(1, 256).label, DONE);
    b.check();

    // Whoever opened the second, the master ends it.
    let number = b.clients[1].number;
    b.clients[1].opener = MASTER;
    assert!(b.close(1) >= 3);
    assert_eq!(b.ask(number, HELD, &[]).label, REFUSED);
    b.check();
}

/// What is let go in a chunk that keeps something does not come back
/// (finding C-MM-2): the limit is met after so many rounds, and the
/// chunk is whole again once its last page went.
#[test]
fn letting_go_frees_a_chunk_and_nothing_less() {
    let mut stage = Stage::new(1, &[24], 100);
    let (mut b, _) = stage.bench();
    let c = b.open(MASTER, 1, true).unwrap();
    b.give_space(c);
    let kept = b.get(c, 1).words()[0];
    let mut rounds = 0;
    while rounds < 1000 {
        let answer = b.get(c, 8);
        if answer.label == LIMIT {
            break;
        }
        assert_eq!(b.let_go(c, answer.words()[0]).label, DONE);
        rounds += 1;
    }
    // 504 pages less 16 and 3 tables, 31 kept for more, and the one.
    assert_eq!(rounds, (504 - 16 - 3 - 31 - 1) / 8);
    assert_eq!(b.let_go(c, kept).label, DONE);
    assert_eq!(b.ask(b.clients[c].number, HELD, &[]).words()[0], 0);
    for _ in 0..200 {
        let at = b.get(c, 256).words()[0];
        assert_eq!(b.let_go(c, at).label, DONE);
        assert_eq!(b.let_go(c, at).label, REFUSED);
    }
    b.check();
}

/// What was let go in part is still the caller's, and goes the rest of
/// the way when it is asked again.
#[test]
fn letting_go_in_part_is_not_letting_go() {
    let mut stage = Stage::new(1, &[24], 100);
    let (mut b, _) = stage.bench();
    let c = b.open(MASTER, 1, true).unwrap();
    b.give_space(c);
    let at = b.get(c, 200).words()[0];
    let other = b.get(c, 1).words()[0];
    b.gate.undeleted.set((3, TRIES));
    assert_eq!(b.let_go(c, at).label, LATER);
    assert_eq!(b.let_go(c, at).label, DONE);
    assert_eq!(b.let_go(c, at).label, REFUSED);
    let space = b.clients[c].space.unwrap();
    assert_eq!(b.gate.objects.borrow()[&space].pages.len(), 1);
    assert_eq!(b.let_go(c, other).label, DONE);
    assert_eq!(b.manager.state().free, b.manager.state().all);
    b.check();
}

/// An account that reaches into another GiB gets a page table out of
/// its first chunk, right behind pages it had before. Those end where
/// they did (finding C-MM-3).
#[test]
fn a_table_ends_what_is_before_it() {
    let mut stage = Stage::new(1, &[30, 25], 600);
    let (mut b, _) = stage.bench();
    // Chunk 511 is the last of the first GiB.
    let other = b.open(MASTER, 511, true).unwrap();
    let number = b.clients[other].number;
    for _ in 0..511 {
        let answer = b.ask(MASTER, ALLOW, &[number]);
        assert_eq!(answer.label, DONE);
        b.gift(&answer, true).unwrap();
        b.clients[other].allowed += 1;
    }
    let c = b.open(MASTER, 3, true).unwrap();
    b.give_space(c);
    b.get(c, 1);
    let three = b.get(c, 3).words()[0];
    // A multiple of four pages: one more, and it would be one frame.
    assert_eq!((three & 0x3fff, three >> 30), (0, REGION >> 30));
    let far: Vec<u64> = (0..2).map(|_| b.get(c, 256).words()[0]).collect();
    assert_eq!(far[1] >> 30, (REGION >> 30) + 1);
    let last = b.get(c, 2).words()[0];
    b.check();
    // The table itself is nobody's to let go.
    let at = far[0] + 256 * 4096;
    assert_eq!(b.let_go(c, at).label, REFUSED);
    for at in [three, far[1], last, far[0]] {
        assert_eq!(b.let_go(c, at).label, DONE);
        b.check();
    }
}

/// A chunk the kernel will not have made anything from is out of use,
/// and that is said.
#[test]
fn a_lost_chunk_is_said() {
    let mut stage = Stage::new(1, &[24], 100);
    let (mut b, _) = stage.bench();
    let c = b.open(MASTER, 1, true).unwrap();
    b.give_space(c);
    let at = b.get(c, 1).words()[0];
    b.let_go(c, at);
    b.gate.refuse_half.set(true);
    assert_eq!(b.get(c, 1).label, DONE);
    assert_eq!(b.ask(MASTER, STATE, &[]).words(), [6, 5, 1, 21, 1, 0]);
    b.check();
}

/// The first chunk has the tables above the others': it stays while
/// they do, empty, and goes with the last.
#[test]
fn the_first_chunk_goes_last() {
    let mut stage = Stage::new(1, &[24], 100);
    let (mut b, _) = stage.bench();
    let c = b.open(MASTER, 3, true).unwrap();
    b.give_space(c);
    let got: Vec<u64> = (0..3).map(|_| b.get(c, 256).words()[0]).collect();
    let number = b.clients[c].number;
    for (at, held) in got.into_iter().zip([3, 2, 0]) {
        assert_eq!(b.let_go(c, at).label, DONE);
        assert_eq!(b.ask(number, HELD, &[]).words()[0], held);
        b.check();
    }
}

/// An account that is being closed is nobody's to use any more.
#[test]
fn nothing_is_asked_of_what_is_closing() {
    let mut stage = Stage::new(1, &[24], 100);
    let (mut b, _) = stage.bench();
    let c = b.open(OPENERS[1], 3, true).unwrap();
    let number = b.clients[c].number;
    // No address space came with it.
    assert_eq!(b.ask(OPENERS[1], SPACE, &[number]).label, REFUSED);
    b.give_space(c);
    let at = b.get(c, 1).words()[0];
    assert!(!b.close_step(c));
    for (badge, label, words) in [
        (number, GET, &[1][..]),
        (number, LET_GO, &[at]),
        (number, HELD, &[]),
        (OPENERS[1], ALLOW, &[number]),
        (OPENERS[1], SPACE, &[number]),
    ] {
        assert_eq!(b.ask(badge, label, words).label, REFUSED, "{label}");
    }
    b.close(c);
    b.check();
}

/// The caller goes while its pages are made: nobody has them.
#[test]
fn what_is_made_for_a_caller_that_has_gone_is_let_go() {
    let mut stage = Stage::new(1, &[24], 100);
    let (mut b, _) = stage.bench();
    let c = b.open(MASTER, 3, true).unwrap();
    b.give_space(c);
    for after in 0..16 {
        b.gate.caller_leaves.set(Some(after));
        let answer = b.ask(b.clients[c].number, GET, &[256]);
        assert_eq!((answer.label, answer.words().len()), (DONE, 0));
        b.check();
        assert_eq!(b.manager.state().free, b.manager.state().all);
    }
}

/// A mapping the kernel refuses in the middle ends the piece there.
#[test]
fn a_part_is_said_to_be_a_part() {
    let mut stage = Stage::new(1, &[24], 100);
    let (mut b, _) = stage.bench();
    let c = b.open(MASTER, 3, true).unwrap();
    b.give_space(c);
    b.gate.refuse_map.set(Some((2, Status::BadArgument)));
    let answer = b.get(c, 100);
    assert_eq!(answer.label, DONE);
    let (at, part) = (answer.words()[0], answer.words()[1]);
    assert!(part < 100);
    b.check();
    // What was spoiled behind it is nobody's.
    assert_eq!(b.let_go(c, at + part * 4096).label, REFUSED);
    let more = b.get(c, 100);
    assert_eq!(more.words()[1], 100);
    // Refused at once: said so, and with what.
    b.gate.refuse_map.set(Some((0, Status::BadArgument)));
    let answer = b.get(c, 1);
    assert_eq!(answer.label, FAILED);
    assert_eq!(answer.words(), [u64::from(Status::BadArgument.raw())]);
    assert_eq!(b.let_go(c, at).label, DONE);
    assert_eq!(b.let_go(c, more.words()[0]).label, DONE);
    assert_eq!(b.manager.state().free, b.manager.state().all);
    b.check();
}

/// A chunk whose frames the machine has not forgotten is not given to
/// the next, however long that takes.
#[test]
fn a_chunk_that_is_still_held_is_not_given_again() {
    let mut stage = Stage::new(1, &[22], 100);
    let (mut b, _) = stage.bench();
    let c = b.open(MASTER, 1, true).unwrap();
    b.give_space(c);
    b.gate.hold.set(20_000);
    b.get(c, 256);
    b.close(c);
    let c = b.open(MASTER, 1, true).unwrap();
    b.give_space(c);
    let mut later = 0;
    while b.get(c, 256).label == LATER {
        later += 1;
        // Said once it lasts, and until it is over.
        let stuck = u32::from(later >= STUCK);
        assert_eq!(b.manager.state().stuck, stuck);
        assert!(later < 5000);
    }
    assert!(later > STUCK);
    assert_eq!(b.manager.state().stuck, 0);
    assert_eq!(b.clients[c].got.values().sum::<u64>(), 256);
    b.check();
    // How often it was tried is no account of what is in it.
    let at = *b.clients[c].got.keys().next().unwrap();
    assert_eq!(b.let_go(c, at).label, DONE);
    assert_eq!(b.manager.state().free, 1);
}

#[test]
fn a_thousand_accounts_leave_nothing() {
    let mut stage = Stage::new(7, &[24], 100);
    let (mut b, _) = stage.bench();
    let caps = b.gate.caps.borrow().len();
    for n in 1..=1000 {
        let c = b.open(OPENERS[1], 2, true).unwrap();
        assert_eq!(b.clients[c].number, n);
        b.give_space(c);
        b.get(c, 100);
        b.close(c);
    }
    b.check();
    // The chunk they all had in turn, and the clients' own: each an
    // address space.
    let one_chunk = 7;
    assert!(b.gate.caps.borrow().len() <= caps + 1000 + one_chunk);
    assert_eq!(b.manager.state().free, 7);
}
