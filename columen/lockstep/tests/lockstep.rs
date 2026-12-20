//! The kernel's capability operations beside the model's, call by call.
//!
//! Every call is made to both. The answers must be equal, the kernel
//! must never report a fault, and after the call the kernel's memory
//! must describe the same world as the model's state: every object's
//! header, every slot of every CNode, every link of the derivation
//! tree and every step of a destruction in progress. A refused call
//! must leave both exactly as they were.
//!
//! The calls come from a seeded generator that leans towards slots
//! that make the call interesting, and from a few written-out
//! sequences for the paths the generator reaches rarely. The run
//! counts what it saw and fails if a path named in `Seen` was never
//! taken, so a change to the generator cannot quietly stop covering
//! one.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::as_conversions,
    clippy::unreachable
)]

use columen_abi::ObjectType;
use columen_core::{
    ArrayMem, Boot, Header, Kernel, Keys, Mem, Phys, SlotAt, SlotName, Stop, BOOT_UNTYPED_INDEX,
    HEADER_BYTES, HEADER_WORDS, ROOT_CNODE_INDEX, SLOT_BYTES, SLOT_WORDS,
};
use columen_model::{Error, Kind, ObjId, Progress, Rights, SlotRef, State};
use std::collections::{HashMap, HashSet};

/// Slots a user can name in each CNode; the kernel's CNode has one more.
const CN: usize = 7;
const SLOT_COUNT_BITS: u8 = 3;
const CNODE_BITS: u8 = 10;
const OBJS: usize = 64;
const UNTYPED_BITS: u8 = 14;

/// The array: the untyped object first, then the root CNode's slots,
/// then the two headers made at boot.
const BASE: u64 = 0x4000;
const UNTYPED_BYTES: u64 = 1 << UNTYPED_BITS;
const ROOT_BODY: u64 = BASE + UNTYPED_BYTES;
const ROOT_HEADER: u64 = ROOT_BODY + (1 << CNODE_BITS);
const UNTYPED_HEADER: u64 = ROOT_HEADER + HEADER_BYTES;
const WORDS: usize = ((UNTYPED_HEADER + HEADER_BYTES - BASE) / 8) as usize;

type S = State<OBJS, CN>;
type Memory = ArrayMem<WORDS>;
type K = Kernel<Memory>;

const KEYS: Keys = Keys::new(0x0123_4567_89ab_cdef, 0xfeed_face_0bad_beef);
/// What unwritten memory holds: nothing that reads as zero or as a link.
const JUNK: u64 = 0xa5a5_a5a5_a5a5_a5a5;

#[derive(Clone, Debug)]
enum Op {
    Retype {
        untyped: SlotRef,
        kind: Kind,
        bits: u8,
        dsts: Vec<SlotRef>,
    },
    Copy(SlotRef, SlotRef, Rights),
    CopyOwner(SlotRef, SlotRef, Rights),
    Mint(SlotRef, SlotRef, Rights, u64),
    Move(SlotRef, SlotRef),
    Delete(SlotRef, u32),
    Revoke(SlotRef, u32),
    /// A call as a caller makes it: by slot addresses, from a root CNode.
    At(ObjId, AtOp),
}

type A = columen_model::SlotAddr;

#[derive(Clone, Debug)]
enum AtOp {
    Retype {
        untyped: A,
        kind: Kind,
        bits: u8,
        dsts: Vec<A>,
    },
    Copy(A, A, Rights),
    CopyOwner(A, A, Rights),
    Mint(A, A, Rights, u64),
    Move(A, A),
    Delete(A, u32),
    Revoke(A, u32),
}

/// The kernel's address for one of the model's: every index one more.
fn addr(a: A) -> columen_abi::SlotAddr {
    let index = u32::from(a.index) + 1;
    match a.via {
        None => columen_abi::SlotAddr::root(index),
        Some(via) => columen_abi::SlotAddr::within(u32::from(via) + 1, index).unwrap(),
    }
}

#[derive(Default, Debug)]
struct Seen {
    done: u64,
    preempted: u64,
    refused: HashMap<&'static str, u64>,
    dying: u64,
    members: u64,
    husks: u64,
    parked_husks: u64,
    set_aside: u64,
    revoking: u64,
    freed: u64,
    reused_headers: u64,
    deepest: u16,
    emptied: u64,
    /// Untyped objects alive with no capability, kept by what was made
    /// from them.
    capless_memory: u64,
    /// Calls by address: done, and refused for the rights on the
    /// capability to the second CNode.
    by_address: u64,
    by_address_no_rights: u64,
    through_a_cnode: u64,
}

struct World {
    model: S,
    kernel: K,
    /// The kernel's header for each of the model's objects.
    headers: HashMap<u16, Header>,
    /// Header addresses that held an object which is gone.
    old_headers: HashSet<u64>,
    seen: Seen,
    /// The calls made so far, to print when something fails.
    history: Vec<Op>,
}

fn rights(r: Rights) -> columen_abi::Rights {
    columen_abi::Rights::from_raw(r.bits()).unwrap()
}

fn kind_of(k: Kind) -> ObjectType {
    match k {
        Kind::Untyped => ObjectType::Untyped,
        Kind::CNode => ObjectType::CNode,
        other => panic!("kind {other:?} is not built in the kernel yet"),
    }
}

fn error_name(e: columen_abi::Error) -> &'static str {
    use columen_abi::Error as E;
    match e {
        E::InvalidSlot => "InvalidSlot",
        E::EmptySlot => "EmptySlot",
        E::OccupiedSlot => "OccupiedSlot",
        E::WrongKind => "WrongKind",
        E::NoRights => "NoRights",
        E::NoMemory => "NoMemory",
        E::BadArgument => "BadArgument",
        E::NotBadgeable => "NotBadgeable",
        E::RevokeInProgress => "RevokeInProgress",
        E::TooDeep => "TooDeep",
        other => panic!("the kernel answered {other:?}, which no call here can"),
    }
}

fn model_error_name(e: Error) -> &'static str {
    match e {
        Error::InvalidSlot => "InvalidSlot",
        Error::EmptySlot => "EmptySlot",
        Error::OccupiedSlot => "OccupiedSlot",
        Error::WrongKind => "WrongKind",
        Error::NoRights => "NoRights",
        Error::NoMemory => "NoMemory",
        Error::BadArgument => "BadArgument",
        Error::NotBadgeable => "NotBadgeable",
        Error::RevokeInProgress => "RevokeInProgress",
        Error::TooDeep => "TooDeep",
        // The model's table of objects is a thing of the model. The
        // world is sized so that memory runs out first.
        other => panic!("the model answered {other:?}: the world is too small or the model broke"),
    }
}

/// One answer for both sides: `Ok(true)` done, `Ok(false)` preempted.
type Answer = Result<bool, &'static str>;

fn from_model<T>(r: Result<T, Error>, done: impl Fn(T) -> bool) -> Answer {
    r.map(done).map_err(model_error_name)
}

fn from_kernel<T>(r: Result<T, Stop>, done: impl Fn(T) -> bool) -> Answer {
    match r {
        Ok(t) => Ok(done(t)),
        Err(Stop::Refused(e)) => Err(error_name(e)),
        Err(Stop::Fault(f)) => panic!("the kernel faulted: {f:?}"),
    }
}

impl World {
    fn boot() -> World {
        let model = S::boot_sized(UNTYPED_BITS, CNODE_BITS).unwrap();
        let mem = Memory::new(Phys::new(BASE).unwrap(), JUNK);
        let (kernel, root) = K::boot(
            mem,
            KEYS,
            Boot {
                root_header: Phys::new(ROOT_HEADER).unwrap(),
                root_body: Phys::new(ROOT_BODY).unwrap(),
                root_slot_bits: SLOT_COUNT_BITS,
                untyped_header: Phys::new(UNTYPED_HEADER).unwrap(),
                untyped_base: Phys::new(BASE).unwrap(),
                untyped_bits: UNTYPED_BITS,
            },
        )
        .unwrap();
        let root_slot = kernel
            .slot(SlotName {
                cnode: root,
                index: ROOT_CNODE_INDEX,
            })
            .unwrap();
        assert_eq!(kernel.cap(root_slot).unwrap().unwrap().object, root);
        let untyped_slot = kernel
            .slot(SlotName {
                cnode: root,
                index: BOOT_UNTYPED_INDEX,
            })
            .unwrap();
        let untyped = kernel.cap(untyped_slot).unwrap().unwrap().object;
        let mut w = World {
            model,
            kernel,
            headers: HashMap::from([(S::ROOT_CNODE.0, root), (S::BOOT_UNTYPED.0, untyped)]),
            old_headers: HashSet::new(),
            seen: Seen::default(),
            history: Vec::new(),
        };
        w.compare("boot");
        w
    }

    /// The kernel's name for one of the model's slots. The model's
    /// index n is the kernel's n + 1: the kernel keeps index 0.
    fn name(&self, r: SlotRef) -> SlotName {
        SlotName {
            cnode: *self
                .headers
                .get(&r.cnode.0)
                .unwrap_or_else(|| panic!("{r:?} names no object the kernel has")),
            index: u32::from(r.index) + 1,
        }
    }

    /// The kernel's slot for one of the model's, a park slot included.
    fn slot_at(&self, r: SlotRef) -> SlotAt {
        let cnode = self.headers[&r.cnode.0];
        if r.index == S::PARK_INDEX {
            self.kernel.park_slot(cnode).unwrap()
        } else {
            SlotAt::in_cnode(self.kernel.mem(), cnode, u32::from(r.index) + 1)
                .unwrap()
                .unwrap()
        }
    }

    fn apply(&mut self, op: &Op) -> Answer {
        let model_before = self.model.clone();
        let kernel_before = self.kernel.clone();
        let (m, k) = match op {
            Op::Retype {
                untyped,
                kind,
                bits,
                dsts,
            } => {
                let names: Vec<SlotName> = dsts.iter().map(|d| self.name(*d)).collect();
                // The model's CNode has one size; the kernel is told
                // the number of slots.
                let (model_bits, kernel_bits) = match kind {
                    Kind::CNode if *bits == 0 => (0, SLOT_COUNT_BITS),
                    Kind::CNode => (*bits, 0),
                    _ => (*bits, *bits),
                };
                let m = self.model.retype(*untyped, *kind, model_bits, dsts);
                let k =
                    self.kernel
                        .retype(self.name(*untyped), kind_of(*kind), kernel_bits, &names);
                if m.is_ok() && k.is_ok() {
                    for d in dsts {
                        let obj = self.model.slot_view(*d).unwrap().cap.unwrap().obj;
                        let h = self.kernel.cap(self.slot_at(*d)).unwrap().unwrap().object;
                        if self.old_headers.remove(&h.at().raw()) {
                            self.seen.reused_headers += 1;
                        }
                        assert!(
                            self.headers.insert(obj.0, h).is_none(),
                            "the model reused {obj:?} while the kernel still has it"
                        );
                    }
                }
                (from_model(m, |()| true), from_kernel(k, |()| true))
            }
            Op::Copy(s, d, mask) => (
                from_model(self.model.copy(*s, *d, *mask), |()| true),
                from_kernel(
                    self.kernel
                        .copy(self.name(*s), self.name(*d), rights(*mask)),
                    |()| true,
                ),
            ),
            Op::CopyOwner(s, d, mask) => (
                from_model(self.model.copy_owner(*s, *d, *mask), |()| true),
                from_kernel(
                    self.kernel
                        .copy_owner(self.name(*s), self.name(*d), rights(*mask)),
                    |()| true,
                ),
            ),
            Op::Mint(s, d, mask, badge) => (
                from_model(self.model.mint(*s, *d, *mask, *badge), |()| true),
                from_kernel(
                    self.kernel
                        .mint(self.name(*s), self.name(*d), rights(*mask), *badge),
                    |()| true,
                ),
            ),
            Op::Move(s, d) => (
                from_model(self.model.move_cap(*s, *d), |()| true),
                from_kernel(self.kernel.move_cap(self.name(*s), self.name(*d)), |()| {
                    true
                }),
            ),
            Op::Delete(s, budget) => (
                from_model(self.model.delete(*s, *budget), |p| p == Progress::Done),
                from_kernel(self.kernel.delete(self.name(*s), *budget), |p| {
                    p == columen_core::Progress::Done
                }),
            ),
            Op::Revoke(s, budget) => (
                from_model(self.model.revoke(*s, *budget), |p| p == Progress::Done),
                from_kernel(self.kernel.revoke(self.name(*s), *budget), |p| {
                    p == columen_core::Progress::Done
                }),
            ),
            Op::At(root, at) => {
                let r = *root;
                let h = self.headers[&r.0];
                let done = |p: Progress| p == Progress::Done;
                let kdone = |p: columen_core::Progress| p == columen_core::Progress::Done;
                match at {
                    AtOp::Retype {
                        untyped,
                        kind,
                        bits,
                        dsts,
                    } => {
                        let (model_bits, kernel_bits) = match kind {
                            Kind::CNode if *bits == 0 => (0, SLOT_COUNT_BITS),
                            Kind::CNode => (*bits, 0),
                            _ => (*bits, *bits),
                        };
                        let kdsts: Vec<_> = dsts.iter().map(|d| addr(*d)).collect();
                        let m = self.model.retype_at(r, *untyped, *kind, model_bits, dsts);
                        let k = self.kernel.retype_at(
                            h,
                            addr(*untyped),
                            kind_of(*kind),
                            kernel_bits,
                            &kdsts,
                        );
                        if m.is_ok() && k.is_ok() {
                            for d in dsts {
                                let d = self
                                    .model
                                    .resolve(r, *d, columen_model::Reach::Place)
                                    .unwrap();
                                let obj = self.model.slot_view(d).unwrap().cap.unwrap().obj;
                                let new = self.kernel.cap(self.slot_at(d)).unwrap().unwrap().object;
                                if self.old_headers.remove(&new.at().raw()) {
                                    self.seen.reused_headers += 1;
                                }
                                assert!(self.headers.insert(obj.0, new).is_none());
                            }
                        }
                        (from_model(m, |()| true), from_kernel(k, |()| true))
                    }
                    AtOp::Copy(s, d, mask) => (
                        from_model(self.model.copy_at(r, *s, *d, *mask), |()| true),
                        from_kernel(
                            self.kernel.copy_at(h, addr(*s), addr(*d), rights(*mask)),
                            |()| true,
                        ),
                    ),
                    AtOp::CopyOwner(s, d, mask) => (
                        from_model(self.model.copy_owner_at(r, *s, *d, *mask), |()| true),
                        from_kernel(
                            self.kernel
                                .copy_owner_at(h, addr(*s), addr(*d), rights(*mask)),
                            |()| true,
                        ),
                    ),
                    AtOp::Mint(s, d, mask, badge) => (
                        from_model(self.model.mint_at(r, *s, *d, *mask, *badge), |()| true),
                        from_kernel(
                            self.kernel
                                .mint_at(h, addr(*s), addr(*d), rights(*mask), *badge),
                            |()| true,
                        ),
                    ),
                    AtOp::Move(s, d) => (
                        from_model(self.model.move_at(r, *s, *d), |()| true),
                        from_kernel(self.kernel.move_at(h, addr(*s), addr(*d)), |()| true),
                    ),
                    AtOp::Delete(s, budget) => (
                        from_model(self.model.delete_at(r, *s, *budget), done),
                        from_kernel(self.kernel.delete_at(h, addr(*s), *budget), kdone),
                    ),
                    AtOp::Revoke(s, budget) => (
                        from_model(self.model.revoke_at(r, *s, *budget), done),
                        from_kernel(self.kernel.revoke_at(h, addr(*s), *budget), kdone),
                    ),
                }
            }
        };
        if let Op::At(_, at) = op {
            let through = format!("{at:?}").contains("via: Some");
            match m {
                Ok(_) => {
                    self.seen.by_address += 1;
                    if through {
                        self.seen.through_a_cnode += 1;
                    }
                }
                Err("NoRights") if through => self.seen.by_address_no_rights += 1,
                Err(_) => {}
            }
        }
        assert_eq!(m, k, "model and kernel answer differently to {op:?}");
        match m {
            Ok(true) => self.seen.done += 1,
            Ok(false) => self.seen.preempted += 1,
            Err(name) => {
                *self.seen.refused.entry(name).or_default() += 1;
                // An error means nothing changed.
                assert!(
                    self.model == model_before,
                    "the model changed on {name}: {op:?}"
                );
                assert!(
                    self.kernel == kernel_before,
                    "the kernel's memory changed on {name}: {op:?}"
                );
            }
        }
        self.history.push(op.clone());
        if let Err(v) = self.model.check() {
            self.dump();
            panic!("the model's invariants broke after {op:?}: {v:?}");
        }
        self.compare(&format!("{op:?}"));
        m
    }

    /// Everything needed to replay and read a failure.
    fn dump(&self) {
        for (n, op) in self.history.iter().enumerate() {
            println!("{n}: {op:?}");
        }
        for id in 0..OBJS as u16 {
            let o = self.model.obj_view(ObjId(id)).unwrap();
            if o.kind.is_some() {
                println!("object {id}: {o:?}");
            }
        }
        for cnode in self.cnodes() {
            for index in (0..CN as u16).chain([S::PARK_INDEX]) {
                let s = self.model.slot_view(SlotRef { cnode, index }).unwrap();
                if s.cap.is_some() {
                    println!("slot {}/{index}: {s:?}", cnode.0);
                }
            }
        }
    }

    fn words_are_zero(&self, from: Phys, words: u64) -> bool {
        (0..words).all(|n| self.kernel.mem().load(from.word(n).unwrap()).unwrap() == 0)
    }

    /// The kernel's memory against the model's state.
    fn compare(&mut self, after: &str) {
        let mem = self.kernel.mem();
        assert_eq!(
            self.kernel.clock(),
            self.model.clock(),
            "clock after {after}"
        );

        // Objects that are gone: the header is all zero, so that no
        // link to it verifies, and the model has forgotten it too.
        let gone: Vec<u16> = self
            .headers
            .keys()
            .copied()
            .filter(|id| self.model.obj_view(ObjId(*id)).unwrap().kind.is_none())
            .collect();
        for id in gone {
            let h = self.headers.remove(&id).unwrap();
            assert!(
                self.words_are_zero(h.at(), HEADER_WORDS),
                "object {id} is gone in the model and its header is not zero after {after}"
            );
            self.old_headers.insert(h.at().raw());
            self.seen.freed += 1;
        }

        let mut header_addresses = HashSet::new();
        for id in 0..OBJS as u16 {
            let o = self.model.obj_view(ObjId(id)).unwrap();
            let Some(kind) = o.kind else {
                assert!(!self.headers.contains_key(&id));
                continue;
            };
            let h = *self
                .headers
                .get(&id)
                .unwrap_or_else(|| panic!("no header for object {id} after {after}"));
            let ctx = format!("object {id} ({kind:?}) after {after}");
            assert!(
                header_addresses.insert(h.at().raw()),
                "two objects, one header: {ctx}"
            );
            assert_eq!(h.kind(mem).unwrap(), kind_of(kind), "{ctx}");
            assert_eq!(h.bits(mem).unwrap(), o.bits, "bits: {ctx}");
            assert_eq!(h.born(mem).unwrap(), o.born, "born: {ctx}");
            assert_eq!(h.caps(mem).unwrap(), o.caps, "caps: {ctx}");
            assert_eq!(h.revokes(mem).unwrap(), o.revokes, "revokes: {ctx}");
            assert_eq!(h.children(mem).unwrap(), o.children, "children: {ctx}");
            assert_eq!(h.is_dying(mem).unwrap(), o.dying, "dying: {ctx}");
            assert_eq!(h.is_parked(mem).unwrap(), o.parked, "parked: {ctx}");
            assert_eq!(h.is_zeroed(mem).unwrap(), o.zeroed, "zeroed: {ctx}");
            assert_eq!(h.is_device(mem).unwrap(), o.device, "device: {ctx}");
            assert!(!h.is_sealed(mem).unwrap(), "sealed: {ctx}");
            let parent = h.parent(mem, KEYS).unwrap();
            assert_eq!(
                parent,
                o.parent.map(|p| self.headers[&p.0]),
                "parent: {ctx}"
            );
            let body = h.body(mem).unwrap().raw();
            if let (Some(p), Some(mp)) = (parent, o.parent) {
                // Where it is, measured from its untyped object's
                // start, is where the model put it.
                let mp = self.model.obj_view(mp).unwrap();
                let pbase = p.body(mem).unwrap().raw();
                assert_eq!(body - pbase, o.base - mp.base, "place: {ctx}");
                // The body lies below the parent's watermark, the
                // header in the parent's header range, and neither
                // reaches the other.
                let plimit = pbase + (1u64 << p.bits(mem).unwrap());
                let headers_from = plimit - p.header_bytes(mem).unwrap();
                assert!(
                    body + (1u64 << o.bits) <= pbase + p.watermark(mem).unwrap(),
                    "body above the watermark: {ctx}"
                );
                assert!(
                    h.at().raw() >= headers_from && h.at().raw() + HEADER_BYTES <= plimit,
                    "header outside the header range: {ctx}"
                );
                assert!(pbase + p.watermark(mem).unwrap() <= headers_from, "{ctx}");
            }
            match kind {
                Kind::Untyped => {
                    assert_eq!(h.watermark(mem).unwrap(), o.watermark, "watermark: {ctx}");
                    assert_eq!(h.header_bytes(mem).unwrap(), o.headers, "headers: {ctx}");
                    assert!(o.zombie_slot.is_none() && o.head.is_none() && o.husk.is_none());
                    if o.caps == 0 && o.children > 0 {
                        self.seen.capless_memory += 1;
                    }
                }
                Kind::CNode => {
                    assert_eq!(h.slots(mem).unwrap() as usize, CN + 1, "{ctx}");
                    assert_eq!(h.scan(mem).unwrap(), u32::from(o.scan), "scan: {ctx}");
                    assert_eq!(
                        h.zombie_slot(mem, KEYS).unwrap(),
                        o.zombie_slot.map(|r| self.slot_at(r)),
                        "zombie slot: {ctx}"
                    );
                    let object = |x: Option<ObjId>| x.map(|x| self.headers[&x.0]);
                    assert_eq!(h.head(mem, KEYS).unwrap(), object(o.head), "head: {ctx}");
                    assert_eq!(h.tail(mem, KEYS).unwrap(), object(o.tail), "tail: {ctx}");
                    assert_eq!(
                        h.next_member(mem, KEYS).unwrap(),
                        object(o.next),
                        "next: {ctx}"
                    );
                    assert_eq!(h.husk(mem, KEYS).unwrap(), object(o.husk), "husk: {ctx}");
                    self.compare_slots(ObjId(id), h, &ctx);
                    if o.dying {
                        self.seen.dying += 1;
                    }
                    if o.head.is_some() {
                        self.seen.members += 1;
                    }
                    if o.husk.is_some() {
                        self.seen.husks += 1;
                    }
                    if o.parked {
                        self.seen.parked_husks += 1;
                    }
                    if o.zombie_slot.is_some_and(|z| z.index == S::PARK_INDEX) {
                        self.seen.set_aside += 1;
                    }
                }
                other => panic!("{other:?} in the world"),
            }
        }
    }

    fn compare_slots(&self, id: ObjId, h: Header, ctx: &str) {
        let mem = self.kernel.mem();
        let indexes = (0..CN as u16).chain([S::PARK_INDEX]);
        for index in indexes {
            let r = SlotRef { cnode: id, index };
            let s = self.model.slot_view(r).unwrap();
            let at = self.slot_at(r);
            let ctx = format!("slot {index} of {ctx}");
            assert_eq!(
                at.at().raw() - h.body(mem).unwrap().raw(),
                if index == S::PARK_INDEX {
                    0
                } else {
                    (u64::from(index) + 1) * SLOT_BYTES
                }
            );
            let Some(cap) = s.cap else {
                // An empty slot is all zero, but for the one word of
                // the kernel's own slot that names a husk.
                for n in 0..SLOT_WORDS {
                    let w = mem.load(at.at().word(n).unwrap()).unwrap();
                    let husk_word = index == S::PARK_INDEX && n == 14;
                    assert!(w == 0 || husk_word, "word {n} of empty {ctx} is {w:#x}");
                }
                continue;
            };
            let k = self
                .kernel
                .cap(at)
                .unwrap()
                .unwrap_or_else(|| panic!("the kernel has nothing in {ctx}"));
            assert_eq!(k.object, self.headers[&cap.obj.0], "object: {ctx}");
            assert_eq!(k.kind, kind_of(cap.kind), "kind: {ctx}");
            assert_eq!(k.rights, rights(cap.rights), "rights: {ctx}");
            assert_eq!(at.badge(mem).unwrap(), cap.badge, "badge: {ctx}");
            assert_eq!(at.born(mem).unwrap(), s.born, "born: {ctx}");
            assert_eq!(k.zombie, s.zombie, "zombie: {ctx}");
            assert_eq!(k.revoking, s.revoking, "revoking: {ctx}");
            let l = self.kernel.links(at).unwrap();
            let to = |x: Option<SlotRef>| x.map(|x| self.slot_at(x));
            assert_eq!(l.depth, s.depth, "depth: {ctx}");
            assert_eq!(l.mark, s.mark, "mark: {ctx}");
            assert_eq!(l.first_child, to(s.first_child), "first child: {ctx}");
            assert_eq!(l.last_child, to(s.last_child), "last child: {ctx}");
            assert_eq!(
                l.prev,
                to(s.prev).map(|p| (p, s.prev_is_parent)),
                "prev: {ctx}"
            );
            assert_eq!(
                l.next,
                to(s.next).map(|n| (n, s.next_is_parent)),
                "next: {ctx}"
            );
        }
    }

    fn cnodes(&self) -> Vec<ObjId> {
        (0..OBJS as u16)
            .map(ObjId)
            .filter(|id| self.model.obj_view(*id).unwrap().kind == Some(Kind::CNode))
            .collect()
    }

    /// Slots of CNodes that are not being destroyed, by what they hold.
    fn slots_where(&self, want: impl Fn(Option<columen_model::Cap>) -> bool) -> Vec<SlotRef> {
        let mut out = Vec::new();
        for cnode in self.cnodes() {
            if self.model.obj_view(cnode).unwrap().dying {
                continue;
            }
            for index in 0..CN as u16 {
                let r = SlotRef { cnode, index };
                if want(self.model.slot_view(r).unwrap().cap) {
                    out.push(r);
                }
            }
        }
        out
    }

    fn note_depths(&mut self) {
        for r in self.slots_where(|c| c.is_some()) {
            let s = self.model.slot_view(r).unwrap();
            self.seen.deepest = self.seen.deepest.max(s.depth);
            if s.revoking {
                self.seen.revoking += 1;
            }
        }
    }
}

/// xorshift64*: small, seeded, the same on every machine.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
    fn pick<T: Copy>(&mut self, from: &[T]) -> Option<T> {
        if from.is_empty() {
            None
        } else {
            Some(from[self.below(from.len())])
        }
    }
}

fn any_slot(w: &World, rng: &mut Rng) -> SlotRef {
    // The caller has made sure there is a CNode left. Mostly one that
    // is not being destroyed, since every call on the others is refused.
    let all = w.cnodes();
    let live: Vec<ObjId> = all
        .iter()
        .copied()
        .filter(|c| !w.model.obj_view(*c).unwrap().dying)
        .collect();
    let cnodes = if live.is_empty() || rng.chance(4) {
        all
    } else {
        live
    };
    let cnode = if rng.chance(50) && cnodes.contains(&S::ROOT_CNODE) {
        S::ROOT_CNODE
    } else {
        rng.pick(&cnodes).unwrap()
    };
    // Now and then an index past the end.
    let index = if rng.chance(2) {
        CN as u16
    } else {
        rng.below(CN) as u16
    };
    SlotRef { cnode, index }
}

fn full_slot(w: &World, rng: &mut Rng) -> SlotRef {
    if rng.chance(85) {
        if let Some(r) = rng.pick(&w.slots_where(|c| c.is_some())) {
            return r;
        }
    }
    any_slot(w, rng)
}

fn empty_slot(w: &World, rng: &mut Rng) -> SlotRef {
    if rng.chance(85) {
        if let Some(r) = rng.pick(&w.slots_where(|c| c.is_none())) {
            return r;
        }
    }
    any_slot(w, rng)
}

fn untyped_slot(w: &World, rng: &mut Rng) -> SlotRef {
    if rng.chance(85) {
        if let Some(r) = rng.pick(&w.slots_where(|c| c.is_some_and(|c| c.kind == Kind::Untyped))) {
            return r;
        }
    }
    any_slot(w, rng)
}

/// An address as a caller with root CNode `root` would give it for a
/// slot like `want`: directly if the slot is in the root CNode, through
/// a capability to its CNode if the root CNode holds one, and now and
/// then something else.
fn address(w: &World, rng: &mut Rng, root: ObjId, want: SlotRef) -> A {
    if want.cnode == root && rng.chance(90) {
        return A {
            via: None,
            index: want.index,
        };
    }
    let ways: Vec<u16> = (0..CN as u16)
        .filter(|i| {
            let s = w
                .model
                .slot_view(SlotRef {
                    cnode: root,
                    index: *i,
                })
                .unwrap();
            s.cap.is_some_and(|c| {
                c.kind == Kind::CNode && (c.obj == want.cnode || want.cnode == root)
            })
        })
        .collect();
    match rng.pick(&ways) {
        Some(via) if rng.chance(90) => A {
            via: Some(via),
            index: want.index,
        },
        _ => A {
            via: if rng.chance(50) {
                Some(rng.below(CN) as u16)
            } else {
                None
            },
            index: want.index,
        },
    }
}

fn any_rights(rng: &mut Rng) -> Rights {
    if rng.chance(50) {
        Rights::ALL
    } else {
        Rights::from_bits((rng.next() % 16) as u8)
    }
}

fn any_budget(rng: &mut Rng) -> u32 {
    [0, 1, 1, 1, 2, 3, 5, 1000][rng.below(8)]
}

fn any_op(w: &World, rng: &mut Rng) -> Op {
    let op = plain_op(w, rng);
    if !rng.chance(40) {
        return op;
    }
    // The same call by addresses, from the root CNode or another.
    let live: Vec<ObjId> = w
        .cnodes()
        .into_iter()
        .filter(|c| !w.model.obj_view(*c).unwrap().dying)
        .collect();
    let root = if live.contains(&S::ROOT_CNODE) && rng.chance(70) {
        S::ROOT_CNODE
    } else {
        rng.pick(&live).unwrap()
    };
    let mut a = |r: SlotRef| address(w, rng, root, r);
    let at = match op {
        Op::Retype {
            untyped,
            kind,
            bits,
            dsts,
        } => AtOp::Retype {
            untyped: a(untyped),
            kind,
            bits,
            dsts: dsts.into_iter().map(&mut a).collect(),
        },
        Op::Copy(s, d, m) => AtOp::Copy(a(s), a(d), m),
        Op::CopyOwner(s, d, m) => AtOp::CopyOwner(a(s), a(d), m),
        Op::Mint(s, d, m, b) => AtOp::Mint(a(s), a(d), m, b),
        Op::Move(s, d) => AtOp::Move(a(s), a(d)),
        Op::Delete(s, b) => AtOp::Delete(a(s), b),
        Op::Revoke(s, b) => AtOp::Revoke(a(s), b),
        Op::At(..) => unreachable!(),
    };
    Op::At(root, at)
}

fn plain_op(w: &World, rng: &mut Rng) -> Op {
    match rng.below(100) {
        0..=27 => {
            let (kind, bits) = match rng.below(20) {
                0..=8 => (Kind::CNode, 0),
                // A size the model's CNode does not have, and for the
                // kernel a number of slots it does not allow.
                9 => (Kind::CNode, 5),
                10..=12 => (Kind::Untyped, 11),
                13..=14 => (Kind::Untyped, 12),
                15..=16 => (Kind::Untyped, 13),
                17 => (Kind::Untyped, 10),
                18 => (Kind::Untyped, UNTYPED_BITS),
                _ => (Kind::Untyped, 3),
            };
            let count = [1, 1, 1, 2, 2, 3, 0, 9][rng.below(8)];
            let mut dsts: Vec<SlotRef> = (0..count).map(|_| empty_slot(w, rng)).collect();
            if count == 2 && rng.chance(10) {
                dsts[1] = dsts[0];
            }
            Op::Retype {
                untyped: untyped_slot(w, rng),
                kind,
                bits,
                dsts,
            }
        }
        28..=47 => Op::Copy(full_slot(w, rng), empty_slot(w, rng), any_rights(rng)),
        48..=57 => Op::CopyOwner(full_slot(w, rng), empty_slot(w, rng), any_rights(rng)),
        58..=60 => Op::Mint(
            full_slot(w, rng),
            empty_slot(w, rng),
            any_rights(rng),
            rng.next() % 3,
        ),
        61..=70 => Op::Move(full_slot(w, rng), empty_slot(w, rng)),
        71..=86 => {
            let mut at = full_slot(w, rng);
            // Deleting the root CNode's capability to itself ends most
            // of what a world can do; do it rarely.
            if at == S::ROOT_CNODE_SLOT && rng.chance(90) {
                at = full_slot(w, rng);
            }
            Op::Delete(at, any_budget(rng))
        }
        _ => Op::Revoke(full_slot(w, rng), any_budget(rng)),
    }
}

fn root(index: u16) -> SlotRef {
    SlotRef {
        cnode: S::ROOT_CNODE,
        index,
    }
}

fn steps() -> u64 {
    std::env::var("COLUMEN_FUZZ_STEPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(400_000)
}

#[test]
fn random_calls_leave_the_kernels_memory_saying_what_the_model_says() {
    const PER_WORLD: u64 = 250;
    let worlds = steps() / PER_WORLD;
    let mut total = Seen::default();
    for seed in 1..=worlds {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut w = World::boot();
        for _ in 0..PER_WORLD {
            let live = |c: &ObjId| !w.model.obj_view(*c).unwrap().dying;
            if !w.cnodes().iter().any(live) {
                // No CNode is left that a call can name a slot in.
                total.emptied += 1;
                break;
            }
            let op = any_op(&w, &mut rng);
            let _ = w.apply(&op);
            w.note_depths();
        }
        let s = std::mem::take(&mut w.seen);
        total.done += s.done;
        total.preempted += s.preempted;
        total.dying += s.dying;
        total.members += s.members;
        total.husks += s.husks;
        total.parked_husks += s.parked_husks;
        total.set_aside += s.set_aside;
        total.revoking += s.revoking;
        total.freed += s.freed;
        total.reused_headers += s.reused_headers;
        total.capless_memory += s.capless_memory;
        total.by_address += s.by_address;
        total.by_address_no_rights += s.by_address_no_rights;
        total.through_a_cnode += s.through_a_cnode;
        total.deepest = total.deepest.max(s.deepest);
        for (name, n) in s.refused {
            *total.refused.entry(name).or_default() += n;
        }
    }
    println!("{total:?}");
    // Every path the comparison is there for was taken.
    assert!(total.done > worlds * 20 && total.preempted > 0);
    for name in [
        "InvalidSlot",
        "EmptySlot",
        "OccupiedSlot",
        "WrongKind",
        "NoRights",
        "NoMemory",
        "BadArgument",
        "NotBadgeable",
        "RevokeInProgress",
    ] {
        assert!(
            total.refused.contains_key(name),
            "never refused with {name}"
        );
    }
    assert!(total.dying > 0, "no CNode was ever seen dying");
    assert!(total.members > 0, "no destruction ever had a member");
    assert!(total.husks > 0, "no destruction ever had a husk");
    assert!(total.parked_husks > 0, "no husk was ever seen emptied");
    assert!(total.set_aside > 0, "no zombie was ever set aside");
    assert!(total.revoking > 0, "no revoke was ever seen under way");
    assert!(total.freed > 0 && total.reused_headers > 0);
    assert!(
        total.capless_memory > 0,
        "no memory ever outlived its capabilities"
    );
    assert!(total.deepest >= 4);
}

/// The model's rule and the kernel's for a chain of copies that
/// reaches the depth limit, which the random run does not reach.
#[test]
fn a_chain_of_copies_ends_at_the_same_depth_in_both() {
    let mut w = World::boot();
    let mut made = 0u32;
    // Copy the untyped capability back and forth between two slots'
    // worth of chain: each copy is a child of the one before.
    let mut from = S::BOOT_UNTYPED_SLOT;
    let free = |w: &World| w.slots_where(|c| c.is_none());
    loop {
        if free(&w).len() < 2 {
            // Make room: a new CNode in a free slot, reached by name.
            let dst = free(&w)[0];
            assert_eq!(
                w.apply(&Op::Retype {
                    untyped: S::BOOT_UNTYPED_SLOT,
                    kind: Kind::CNode,
                    bits: 0,
                    dsts: vec![dst],
                }),
                Ok(true)
            );
        }
        let to = *free(&w).last().unwrap();
        match w.apply(&Op::CopyOwner(from, to, Rights::ALL)) {
            Ok(_) => {
                made += 1;
                from = to;
            }
            Err(name) => {
                assert_eq!(name, "TooDeep");
                break;
            }
        }
    }
    assert_eq!(made, u32::from(columen_model::MAX_DEPTH));
    assert_eq!(columen_core::MAX_DEPTH, columen_model::MAX_DEPTH);
    // And all of it goes again, one step at a time.
    let mut rounds = 0;
    while w.apply(&Op::Revoke(S::BOOT_UNTYPED_SLOT, 1)) == Ok(false) {
        rounds += 1;
        assert!(rounds < 10_000);
    }
    assert!(rounds >= 64);
}

/// A CNode that holds the last capability to itself, a CNode inside a
/// CNode from other memory, and the root CNode itself, each destroyed
/// one step at a time.
#[test]
fn destructions_with_husks_members_and_parked_zombies_step_alike() {
    let mut w = World::boot();
    let retype = |w: &mut World, untyped: SlotRef, kind: Kind, bits: u8, dst: SlotRef| {
        assert_eq!(
            w.apply(&Op::Retype {
                untyped,
                kind,
                bits,
                dsts: vec![dst],
            }),
            Ok(true),
            "{untyped:?} {kind:?} {dst:?}"
        );
        w.model.slot_view(dst).unwrap().cap.unwrap().obj
    };
    // Two pieces of memory, and a CNode from each.
    let ua = root(2);
    let ub = root(3);
    retype(&mut w, S::BOOT_UNTYPED_SLOT, Kind::Untyped, 12, ua);
    retype(&mut w, S::BOOT_UNTYPED_SLOT, Kind::Untyped, 12, ub);
    let a = retype(&mut w, ua, Kind::CNode, 0, root(4));
    let b = retype(&mut w, ub, Kind::CNode, 0, root(5));
    let in_a = |index| SlotRef { cnode: a, index };
    let in_b = |index| SlotRef { cnode: b, index };
    // The capability to the memory made at boot does not go into a
    // CNode made from memory; an owner's copy does.
    assert_eq!(
        w.apply(&Op::Move(S::BOOT_UNTYPED_SLOT, in_a(6))),
        Err("BadArgument")
    );
    assert_eq!(
        w.apply(&Op::CopyOwner(S::BOOT_UNTYPED_SLOT, in_a(6), Rights::ALL)),
        Ok(true)
    );
    assert_eq!(w.apply(&Op::Delete(in_a(6), 9)), Ok(true));
    // B's only capability goes into A, with a copy of A's memory
    // capability beside it and something in B.
    assert_eq!(
        w.apply(&Op::Copy(S::BOOT_UNTYPED_SLOT, in_b(0), Rights::ALL)),
        Ok(true)
    );
    assert_eq!(w.apply(&Op::Move(root(5), in_a(1))), Ok(true));
    // A's only capability goes into A itself.
    assert_eq!(w.apply(&Op::Move(root(4), in_a(3))), Ok(true));
    // Delete it there, a step at a time: A is the root of its own
    // destruction and its own husk is not needed; B is from other
    // memory and is set aside.
    let mut steps = 0;
    while w.apply(&Op::Delete(in_a(3), 1)) == Ok(false) {
        steps += 1;
        assert!(steps < 100);
    }
    assert!(steps > CN as u32 / 2);
    assert!(w.seen.set_aside > 0, "B was not set aside");
    // B is still there, dying, reachable by nobody but a revoke of its
    // memory, which finishes it.
    assert!(w.model.obj_view(b).unwrap().dying);
    let mut steps = 0;
    while w.apply(&Op::Revoke(ub, 1)) == Ok(false) {
        steps += 1;
        assert!(steps < 100);
    }
    assert!(w.model.obj_view(b).unwrap().kind.is_none());
    assert!(w.model.obj_view(a).unwrap().kind.is_none());

    // A CNode in a CNode from the same memory: the inner one joins the
    // outer one's destruction as a member; the outer one's zombie sits
    // in the inner one, which is kept as the husk.
    let outer = retype(&mut w, ua, Kind::CNode, 0, root(4));
    let inner = retype(&mut w, ua, Kind::CNode, 0, root(5));
    let in_outer = |index| SlotRef {
        cnode: outer,
        index,
    };
    let in_inner = |index| SlotRef {
        cnode: inner,
        index,
    };
    assert_eq!(w.apply(&Op::Move(root(5), in_outer(2))), Ok(true));
    assert_eq!(w.apply(&Op::Move(root(4), in_inner(6))), Ok(true));
    let before = (w.seen.members, w.seen.husks, w.seen.parked_husks);
    let mut steps = 0;
    while w.apply(&Op::Delete(in_inner(6), 1)) == Ok(false) {
        steps += 1;
        assert!(steps < 100);
    }
    assert!(w.seen.members > before.0, "no member");
    assert!(w.seen.husks > before.1, "no husk");
    assert!(
        w.seen.parked_husks > before.2,
        "the husk was never seen emptied"
    );
    assert!(w.model.obj_view(outer).unwrap().kind.is_none());
    assert!(w.model.obj_view(inner).unwrap().kind.is_none());

    // And the root CNode, through its capability to itself.
    let mut steps = 0;
    while w.apply(&Op::Delete(S::ROOT_CNODE_SLOT, 2)) == Ok(false) {
        steps += 1;
        assert!(steps < 100);
    }
    assert!(w.model.obj_view(S::ROOT_CNODE).unwrap().kind.is_none());
    assert!(w.headers.is_empty() || w.headers.len() == 1);
}

/// What the model cannot be asked: the kernel's own slot of a CNode.
#[test]
fn index_zero_names_no_slot_in_any_call() {
    let mut w = World::boot();
    let root_cnode = w.headers[&S::ROOT_CNODE.0];
    let zero = SlotName {
        cnode: root_cnode,
        index: 0,
    };
    let untyped = w.name(S::BOOT_UNTYPED_SLOT);
    let free = w.name(root(4));
    let before = w.kernel.clone();
    let refused = Err(Stop::Refused(columen_abi::Error::InvalidSlot));
    let all = columen_abi::Rights::ALL;
    assert_eq!(w.kernel.copy(untyped, zero, all), refused);
    assert_eq!(w.kernel.copy(zero, free, all), refused);
    assert_eq!(w.kernel.copy_owner(untyped, zero, all), refused);
    assert_eq!(w.kernel.mint(untyped, zero, all, 1), refused);
    assert_eq!(w.kernel.move_cap(untyped, zero), refused);
    assert_eq!(w.kernel.move_cap(zero, free), refused);
    assert_eq!(w.kernel.delete(zero, 10).map(|_| ()), refused);
    assert_eq!(w.kernel.revoke(zero, 10).map(|_| ()), refused);
    assert_eq!(
        w.kernel.retype(zero, ObjectType::CNode, 3, &[free]),
        refused
    );
    assert_eq!(
        w.kernel.retype(untyped, ObjectType::CNode, 3, &[zero]),
        refused
    );
    assert_eq!(
        w.kernel
            .retype(untyped, ObjectType::CNode, 3, &[free, zero]),
        refused
    );
    assert!(w.kernel == before);
    w.compare("calls on index 0");
}

/// What `Retype` makes is zeroed, whatever the memory held, and a move
/// leaves nothing behind.
#[test]
fn new_cnodes_are_zero_and_a_moved_capability_leaves_zeros() {
    let mut w = World::boot();
    assert_eq!(
        w.apply(&Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind: Kind::CNode,
            bits: 0,
            dsts: vec![root(2), root(3)],
        }),
        Ok(true)
    );
    for index in [2, 3] {
        let at = w.slot_at(root(index));
        let cnode = w.kernel.cap(at).unwrap().unwrap().object;
        let body = cnode.body(w.kernel.mem()).unwrap();
        assert!(w.words_are_zero(body, (CN as u64 + 1) * SLOT_WORDS));
        assert!(cnode.is_zeroed(w.kernel.mem()).unwrap());
    }
    // The untyped memory around them still holds what it held.
    let beyond = Phys::new(BASE + 2 * (1 << CNODE_BITS)).unwrap();
    assert_eq!(w.kernel.mem().load(beyond).unwrap(), JUNK);
    let from = w.slot_at(root(2));
    assert_eq!(w.apply(&Op::Move(root(2), root(6))), Ok(true));
    assert!(w.words_are_zero(from.at(), SLOT_WORDS));
    assert!(w.kernel.cap(w.slot_at(root(6))).unwrap().is_some());
}
