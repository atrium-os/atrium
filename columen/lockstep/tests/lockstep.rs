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
    ArrayMem, Boot, DeviceMemory, DevicePlace, Header, Kernel, Keys, Mem, Phys, SlotAt, SlotName,
    Stop, BOOT_UNTYPED_INDEX, HEADER_BYTES, HEADER_WORDS, ROOT_CNODE_INDEX, SLOT_BYTES, SLOT_WORDS,
};
use columen_model::{Access, Error, Kind, ObjId, Progress, Rights, SlotRef, State};
use std::collections::{HashMap, HashSet};

/// Slots a user can name in each CNode; the kernel's CNode has one more.
const CN: usize = 7;
const SLOT_COUNT_BITS: u8 = 3;
const CNODE_BITS: u8 = 10;
const OBJS: usize = 64;
const UNTYPED_BITS: u8 = 14;
/// The memory of a world with page tables in it, which are two pages
/// each. The array is this large for every world.
const BIG_BITS: u8 = 17;

/// The array: the untyped object first, then the root CNode's slots,
/// then the two headers made at boot.
const BASE: u64 = 0x2_0000;
const UNTYPED_BYTES: u64 = 1 << BIG_BITS;
const ROOT_BODY: u64 = BASE + UNTYPED_BYTES;
const ROOT_HEADER: u64 = ROOT_BODY + (1 << CNODE_BITS);
const UNTYPED_HEADER: u64 = ROOT_HEADER + HEADER_BYTES;
/// The two control objects of a world that has them: a header each.
const GRANT_HEADER: u64 = UNTYPED_HEADER + HEADER_BYTES;
const IOMMU_HEADER: u64 = GRANT_HEADER + HEADER_BYTES;
const SCHED_HEADER: u64 = IOMMU_HEADER + HEADER_BYTES;
/// The header of the untyped object that covers device memory, in a
/// world that has some. The device memory itself is far outside the
/// array: a kernel that read or wrote one word of it would fault.
const DEVICE_HEADER: u64 = SCHED_HEADER + HEADER_BYTES;
const DEVICE_BASE: u64 = 1 << 32;
const DEVICE_BITS: u8 = 15;
const WORDS: usize = ((DEVICE_HEADER + HEADER_BYTES - BASE) / 8) as usize;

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
    /// Install the table in the first slot in the space in the second.
    /// The model is told which table the address falls in; the kernel
    /// gets an address and a level that mean the same (`table_address`).
    MapTable(SlotRef, SlotRef, TableAt),
    UnmapTable(SlotRef),
    /// Map the frame in the first slot in the space in the second, at
    /// an address that falls in the table named (`map_address`); an
    /// executable mapping through the ticket or grant in the last slot.
    Map(SlotRef, SlotRef, ObjId, Access, Option<SlotRef>),
    /// A ticket for the frame, from the grant, into the third slot.
    Endorse(SlotRef, SlotRef, SlotRef),
    /// A capability bound to the space, from the grant, into the third.
    Bind(SlotRef, SlotRef, SlotRef),
    /// A DMA domain from the memory, by the control capability, into
    /// the third slot.
    MakeDomain(SlotRef, SlotRef, SlotRef),
    Unmap(SlotRef),
    Seal(SlotRef),
    /// The thread runs in the space.
    SetSpace(SlotRef, SlotRef),
    /// The thread's slot addresses start at the CNode.
    SetRoot(SlotRef, SlotRef, u32),
    /// The thread and the SchedContext.
    BindSched(SlotRef, SlotRef),
    UnbindSched(SlotRef),
    /// By the control capability, time into the SchedContext or out.
    Configure(SlotRef, SlotRef, bool),
    Resume(SlotRef),
    Suspend(SlotRef),
    /// Not a call: the kernel stops a thread that has no address space.
    Fault(ObjId),
    /// A revoke as the call of this thread.
    RevokeAs(ObjId, SlotRef, u32),
}

#[derive(Clone, Copy, Debug)]
enum TableAt {
    /// As the top table.
    Top,
    /// In the top table.
    Lower,
    /// In this table.
    Under(ObjId),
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
    /// SchedContexts bound, threads that can run in a space, threads
    /// with a revoke, threads being destroyed, threads that are or
    /// have a husk, threads holding the last capability to their root.
    sched_bound: u64,
    threads_ready: u64,
    thread_revokes: u64,
    thread_zombies: u64,
    thread_husks: u64,
    sole_roots: u64,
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
    /// Page tables: installed as a top table, below one, at the last
    /// level; seen with tables in them; seen with a record that leads
    /// to a table that is gone; taken out with `Unmap`.
    tops: u64,
    lowers: u64,
    last_level: u64,
    holding_tables: u64,
    cut_loose: u64,
    taken_out: u64,
    /// Frames: mapped, of more than one page, writable; unmapped by the
    /// call; a capability seen with a mapping whose table is gone;
    /// sealed frames seen; a mapped capability moved.
    mapped: u64,
    mapped_pages: u64,
    mapped_writable: u64,
    unmapped: u64,
    orphan_mappings: u64,
    sealed: u64,
    seals: u64,
    /// Executable memory: tickets made, capabilities bound, mappings
    /// through each; states with a mapping running; a call other than
    /// `Unmap` that took an executable mapping away (the ticket or
    /// grant went, or the frame capability did); a capability at
    /// either end of a running mapping moved.
    endorsed: u64,
    bound: u64,
    ran_by_ticket: u64,
    ran_by_grant: u64,
    running: u64,
    withdrawn: u64,
    moved_running: u64,
    /// Devices: domains made, tables installed in one, frames mapped
    /// in one, writable; states with a frame a device can write.
    domains: u64,
    domain_tables: u64,
    device_mapped: u64,
    device_writable: u64,
    device_writers: u64,
    /// Frames made from device memory, and how many of those began at
    /// the start of it once it had all come back.
    device_frames: u64,
    device_memory_again: u64,
    device_frames_gone: u64,
    /// Checks made while a device frame was mapped, and while a revoke
    /// of a device frame's capability was counted on its region.
    registers_mapped: u64,
    region_revokes: u64,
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
    untyped_bits: u8,
    /// The index at which each table was last installed below another.
    index_of: HashMap<u16, u64>,
    /// For each table last installed below another: whether that was
    /// in a DMA domain, and at which level. It says what the entry
    /// that points to the table looks like.
    form_of: HashMap<u16, (bool, u8)>,
    /// Whether boot made the control objects.
    full: bool,
    /// Whether boot made the SchedControl too.
    sched: bool,
    /// The model's frames of device memory, which have no header in
    /// the kernel: the device untyped object each is part of, its
    /// offset there and its size.
    devices: HashMap<u16, (u16, u64, u8)>,
}

fn rights(r: Rights) -> columen_abi::Rights {
    columen_abi::Rights::from_raw(r.bits()).unwrap()
}

fn is_space(k: Kind) -> bool {
    matches!(k, Kind::AddressSpace | Kind::DmaDomain)
}

fn kind_of(k: Kind) -> ObjectType {
    match k {
        Kind::Untyped => ObjectType::Untyped,
        Kind::CNode => ObjectType::CNode,
        Kind::Frame => ObjectType::Frame,
        Kind::AddressSpace => ObjectType::AddressSpace,
        Kind::PageTable => ObjectType::PageTable,
        Kind::ExecGrant => ObjectType::ExecGrant,
        Kind::IommuControl => ObjectType::IommuControl,
        Kind::DmaDomain => ObjectType::DmaDomain,
        Kind::Thread => ObjectType::Thread,
        Kind::SchedContext => ObjectType::SchedContext,
        Kind::SchedControl => ObjectType::SchedControl,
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
        E::AlreadyMapped => "AlreadyMapped",
        E::NotMapped => "NotMapped",
        E::NotConfigured => "NotConfigured",
        E::NotEmpty => "NotEmpty",
        E::Sealed => "Sealed",
        E::MappingConflict => "MappingConflict",
        E::NotSealed => "NotSealed",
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
        Error::AlreadyMapped => "AlreadyMapped",
        Error::NotMapped => "NotMapped",
        Error::NotConfigured => "NotConfigured",
        Error::NotEmpty => "NotEmpty",
        Error::Sealed => "Sealed",
        Error::MappingConflict => "MappingConflict",
        Error::NotSealed => "NotSealed",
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
        World::boot_with(UNTYPED_BITS)
    }

    fn boot_with(untyped_bits: u8) -> World {
        World::boot_as(untyped_bits, false)
    }

    /// A world of the larger size with the control objects.
    fn boot_full() -> World {
        World::boot_as(BIG_BITS, true)
    }

    /// A world of the larger size with the control objects and the
    /// SchedControl.
    fn boot_sched() -> World {
        World::boot_all(BIG_BITS, true, true, false)
    }

    fn boot_as(untyped_bits: u8, full: bool) -> World {
        World::boot_all(untyped_bits, full, false, false)
    }

    /// A world of the larger size with the control objects and device
    /// memory.
    fn boot_device() -> World {
        World::boot_all(BIG_BITS, true, false, true)
    }

    fn boot_all(untyped_bits: u8, full: bool, sched: bool, device: bool) -> World {
        let model = if sched {
            S::boot_with_sched_sized(untyped_bits, CNODE_BITS).unwrap()
        } else if full {
            S::boot_full_sized(untyped_bits, CNODE_BITS).unwrap()
        } else {
            S::boot_sized(untyped_bits, CNODE_BITS).unwrap()
        };
        let model = if device {
            model.with_device(DEVICE_BITS).unwrap()
        } else {
            model
        };
        let mem = Memory::new(Phys::new(BASE).unwrap(), JUNK);
        let boot = Boot {
            root_header: Phys::new(ROOT_HEADER).unwrap(),
            root_body: Phys::new(ROOT_BODY).unwrap(),
            root_slot_bits: SLOT_COUNT_BITS,
            untyped_header: Phys::new(UNTYPED_HEADER).unwrap(),
            untyped_base: Phys::new(BASE).unwrap(),
            untyped_bits,
            controls: full.then(|| {
                [
                    Phys::new(GRANT_HEADER).unwrap(),
                    Phys::new(IOMMU_HEADER).unwrap(),
                ]
            }),
            sched_control: sched.then(|| Phys::new(SCHED_HEADER).unwrap()),
            device: device.then(|| DeviceMemory {
                header: Phys::new(DEVICE_HEADER).unwrap(),
                base: Phys::new(DEVICE_BASE).unwrap(),
                bits: DEVICE_BITS,
            }),
        };
        let device_index = boot.device_index();
        let (grant_index, iommu_index) = (boot.exec_grant_index(), boot.iommu_control_index());
        let sched_index = boot.sched_control_index();
        let (kernel, root) = K::boot(mem, KEYS, boot).unwrap();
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
            untyped_bits,
            index_of: HashMap::new(),
            form_of: HashMap::new(),
            full,
            sched,
            devices: HashMap::new(),
        };
        if device {
            let slot = S::device_untyped_slot();
            assert_eq!(u32::from(slot.index) + 1, device_index);
            let object = w.kernel.cap(w.slot_at(slot)).unwrap().unwrap().object;
            let id = w.model.slot_view(slot).unwrap().cap.unwrap().obj;
            assert!(object.is_device(w.kernel.mem()).unwrap());
            assert_eq!(object.body(w.kernel.mem()).unwrap().raw(), DEVICE_BASE);
            w.headers.insert(id.0, object);
        }
        if full {
            // The control capabilities are where the model has them:
            // the last slot and the one before, and the SchedControl
            // three before the last.
            let mut controls = vec![
                (S::exec_grant_slot(), grant_index),
                (S::iommu_control_slot(), iommu_index),
            ];
            if sched {
                controls.push((S::sched_control_slot(), sched_index));
            }
            for (slot, index) in controls {
                assert_eq!(u32::from(slot.index) + 1, index);
                let at = w.slot_at(slot);
                let object = w.kernel.cap(at).unwrap().unwrap().object;
                let id = w.model.slot_view(slot).unwrap().cap.unwrap().obj;
                w.headers.insert(id.0, object);
            }
        }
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
        } else if cnode.kind(self.kernel.mem()).unwrap() == ObjectType::Thread {
            self.kernel
                .thread_slot(cnode, u32::from(r.index) + 1)
                .unwrap()
        } else {
            SlotAt::in_cnode(self.kernel.mem(), cnode, u32::from(r.index) + 1)
                .unwrap()
                .unwrap()
        }
    }

    /// The first free entry in the user's half of a table.
    fn free_index(&self, table: ObjId) -> u64 {
        let h = self.headers[&table.0];
        (0..256)
            .find(|i| h.entry(self.kernel.mem(), *i).unwrap() == 0)
            .unwrap()
    }

    /// The address space a walk reaches the table from, and the indexes
    /// on the way down to it, by the model's records.
    fn path(&self, table: ObjId) -> Option<(ObjId, Vec<u64>)> {
        let mut indexes = Vec::new();
        let mut at = table;
        for _ in 0..5 {
            if self.model.obj_view(at).ok()?.kind != Some(Kind::PageTable) {
                return None;
            }
            let above = self.model.table_parent(at)?;
            match self.model.obj_view(above).unwrap().kind {
                Some(Kind::AddressSpace | Kind::DmaDomain) => {
                    indexes.reverse();
                    return (self.model.table_of(above) == Some(at)).then_some((above, indexes));
                }
                Some(Kind::PageTable) => {
                    indexes.push(self.index_of[&at.0]);
                    at = above;
                }
                _ => return None,
            }
        }
        None
    }

    /// What the kernel is told where the model is told `at`: an
    /// address, a level, and the index the table will have.
    fn table_address(&self, space: SlotRef, at: TableAt) -> (u64, u8, u64) {
        let space = self
            .model
            .slot_view(space)
            .ok()
            .and_then(|v| v.cap)
            .filter(|c| is_space(c.kind))
            .map(|c| c.obj);
        let top = space.and_then(|s| self.model.table_of(s));
        match at {
            TableAt::Top => (0, 1, 0),
            TableAt::Lower => match top {
                Some(t) => {
                    let i = self.free_index(t);
                    (i << 39, 2, i)
                }
                None => (0, 2, 0),
            },
            TableAt::Under(t) => match self.path(t) {
                Some((s, indexes)) if Some(s) == space => {
                    let level = indexes.len() as u8 + 1;
                    if level >= 4 {
                        // Nothing goes below the last level.
                        return (0, 5, 0);
                    }
                    let i = self.free_index(t);
                    let vaddr = indexes
                        .iter()
                        .chain([&i])
                        .enumerate()
                        .fold(0, |v, (n, x)| v | (x << (39 - 9 * n)));
                    (vaddr, level + 1, i)
                }
                // Not a table of this space: an address no table of
                // the space covers.
                _ => (top.map_or(0, |t| self.free_index(t) << 39), 3, 0),
            },
        }
    }

    /// What the model and the kernel are told where a frame is to go
    /// "in table `under`": for the model a table, for the kernel an
    /// address. The kernel puts a frame only where an entry is its
    /// size, so a table of another level, or of another space, becomes
    /// for both a place where no table is.
    fn map_address(&self, frame: SlotRef, space: SlotRef, under: ObjId) -> (ObjId, u64) {
        let view = |r: SlotRef| self.model.slot_view(r).ok().and_then(|v| v.cap);
        let bits = view(frame)
            .filter(|c| c.kind == Kind::Frame)
            .map_or(12, |c| self.model.obj_view(c.obj).unwrap().bits);
        let level = if bits == 21 { 3 } else { 4 };
        let pages = if bits == 21 { 1 } else { 1u64 << (bits - 12) };
        let space_cap = view(space).filter(|c| is_space(c.kind));
        // A device's addresses begin at 0; an address space's first
        // 64 KiB hold nothing.
        let lowest = match space_cap {
            Some(c) if c.kind == Kind::DmaDomain => 0,
            _ => columen_core::MIN_USER_ADDRESS,
        };
        let space = space_cap.map(|c| c.obj);
        let top = space.and_then(|s| self.model.table_of(s));
        if let Some((s, indexes)) = self.path(under) {
            if Some(s) == space && indexes.len() + 1 == level {
                let h = self.headers[&under.0];
                let address = |first: u64| {
                    indexes
                        .iter()
                        .chain([&first])
                        .enumerate()
                        .fold(0, |v, (n, x)| v | (x << (39 - 9 * n)))
                };
                // The first free run of entries, past the 64 KiB at the
                // bottom that the kernel maps nothing in.
                let free = (0..512 / pages).map(|n| n * pages).find(|first| {
                    address(*first) >= lowest
                        && (0..pages).all(|k| h.entry(self.kernel.mem(), first + k).unwrap() == 0)
                });
                if let Some(first) = free {
                    return (under, address(first));
                }
            }
        }
        // No such table: an address under a free entry of the top table.
        (
            S::ROOT_CNODE,
            top.map_or(1 << 30, |t| self.free_index(t) << 39 | 1 << 30),
        )
    }

    /// Retype put a new object's capability in `d`: remember the
    /// kernel's header for the model's object, or, for a frame of
    /// device memory, which has none, where the kernel says it is.
    fn note_made(&mut self, d: SlotRef) {
        let obj = self.model.slot_view(d).unwrap().cap.unwrap().obj;
        let k = self.kernel.cap(self.slot_at(d)).unwrap().unwrap();
        if let Some(place) = k.device {
            let parent = self.model.obj_view(obj).unwrap().parent.unwrap();
            assert_eq!(k.object, self.headers[&parent.0]);
            assert!(
                self.devices
                    .insert(obj.0, (parent.0, place.offset, place.bits))
                    .is_none(),
                "the model reused {obj:?} while the kernel still has it"
            );
            self.seen.device_frames += 1;
            if place.offset == 0 && self.seen.device_frames > 1 {
                self.seen.device_memory_again += 1;
            }
            return;
        }
        let h = k.object;
        if self.old_headers.remove(&h.at().raw()) {
            self.seen.reused_headers += 1;
        }
        assert!(
            self.headers.insert(obj.0, h).is_none(),
            "the model reused {obj:?} while the kernel still has it"
        );
    }

    /// The kernel's object for a capability to the model's object: its
    /// header, or for a frame of device memory the header of the
    /// device untyped object and the frame's place in it.
    fn object_of(&self, obj: ObjId) -> (Header, Option<DevicePlace>) {
        match self.devices.get(&obj.0) {
            None => (self.headers[&obj.0], None),
            Some((parent, offset, bits)) => (
                self.headers[parent],
                Some(DevicePlace {
                    offset: *offset,
                    bits: *bits,
                }),
            ),
        }
    }

    fn apply(&mut self, op: &Op) -> Answer {
        if std::env::var_os("COLUMEN_SHOW_CALLS").is_some() {
            eprintln!("{op:?}");
        }
        let model_before = self.model.clone();
        let kernel_before = self.kernel.clone();
        let running_before = self.running();
        if let Op::Move(src, _) = op {
            if self
                .model
                .slot_view(*src)
                .is_ok_and(|v| v.runs.is_some() || v.mapping.is_some_and(|m| m.via.is_some()))
            {
                self.seen.moved_running += 1;
            }
        }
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
                        self.note_made(*d);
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
            Op::MapTable(table, space, at) => {
                let (vaddr, level, index) = self.table_address(*space, *at);
                let m = match at {
                    TableAt::Top => self.model.map_table(*table, *space),
                    TableAt::Lower => self.model.map_lower_table(*table, *space),
                    TableAt::Under(t) => self.model.map_table_under(*table, *space, *t),
                };
                let k = self
                    .kernel
                    .map_table(self.name(*table), self.name(*space), vaddr, level);
                if m.is_ok() {
                    let obj = self.model.slot_view(*table).unwrap().cap.unwrap().obj;
                    self.index_of.insert(obj.0, index);
                    let dma =
                        self.model.slot_view(*space).unwrap().cap.unwrap().kind == Kind::DmaDomain;
                    self.form_of.insert(obj.0, (dma, level));
                    if dma {
                        self.seen.domain_tables += 1;
                    }
                    match level {
                        1 => self.seen.tops += 1,
                        4 => self.seen.last_level += 1,
                        _ => self.seen.lowers += 1,
                    }
                }
                (from_model(m, |()| true), from_kernel(k, |()| true))
            }
            Op::UnmapTable(table) => {
                let m = self.model.unmap_table(*table);
                if m.is_ok() {
                    self.seen.taken_out += 1;
                }
                (
                    from_model(m, |()| true),
                    from_kernel(self.kernel.unmap_table(self.name(*table)), |()| true),
                )
            }
            Op::Map(frame, space, under, access, grant) => {
                let (table, vaddr) = self.map_address(*frame, *space, *under);
                let m = self
                    .model
                    .map_at(*frame, *space, Some(table), *access, *grant);
                let kernel_access = match access {
                    Access::Read => columen_abi::Access::Read,
                    Access::Write => columen_abi::Access::Write,
                    Access::Exec => columen_abi::Access::Exec,
                };
                let k = self.kernel.map(
                    self.name(*frame),
                    self.name(*space),
                    vaddr,
                    kernel_access,
                    grant.map(|g| self.name(g)),
                );
                if m.is_ok() {
                    self.seen.mapped += 1;
                    if *access == Access::Write {
                        self.seen.mapped_writable += 1;
                    }
                    if self.model.slot_view(*frame).unwrap().mapping.unwrap().dma {
                        self.seen.device_mapped += 1;
                        if *access == Access::Write {
                            self.seen.device_writable += 1;
                        }
                    }
                    if let (Access::Exec, Some(g)) = (access, grant) {
                        let cap = self.model.slot_view(*g).unwrap().cap.unwrap();
                        if cap.ticket.is_some() {
                            self.seen.ran_by_ticket += 1;
                        } else {
                            self.seen.ran_by_grant += 1;
                        }
                    }
                }
                (from_model(m, |()| true), from_kernel(k, |()| true))
            }
            Op::Endorse(frame, grant, dst) => {
                let m = self.model.endorse(*frame, *grant, *dst);
                if m.is_ok() {
                    self.seen.endorsed += 1;
                }
                let k = self
                    .kernel
                    .endorse(self.name(*frame), self.name(*grant), self.name(*dst));
                (from_model(m, |()| true), from_kernel(k, |()| true))
            }
            Op::MakeDomain(untyped, control, dst) => {
                let m = self.model.make_dma_domain(*untyped, *control, *dst);
                let k = self.kernel.make_dma_domain(
                    self.name(*untyped),
                    self.name(*control),
                    self.name(*dst),
                );
                if m.is_ok() && k.is_ok() {
                    let obj = self.model.slot_view(*dst).unwrap().cap.unwrap().obj;
                    let h = self.kernel.cap(self.slot_at(*dst)).unwrap().unwrap().object;
                    if self.old_headers.remove(&h.at().raw()) {
                        self.seen.reused_headers += 1;
                    }
                    assert!(self.headers.insert(obj.0, h).is_none());
                    self.seen.domains += 1;
                }
                (from_model(m, |()| true), from_kernel(k, |()| true))
            }
            Op::Bind(grant, space, dst) => {
                let m = self.model.bind_grant(*grant, *space, *dst);
                if m.is_ok() {
                    self.seen.bound += 1;
                }
                let k =
                    self.kernel
                        .bind_grant(self.name(*grant), self.name(*space), self.name(*dst));
                (from_model(m, |()| true), from_kernel(k, |()| true))
            }
            Op::Unmap(frame) => {
                let m = self.model.unmap(*frame);
                if m.is_ok() {
                    self.seen.unmapped += 1;
                }
                (
                    from_model(m, |()| true),
                    from_kernel(self.kernel.unmap(self.name(*frame)), |()| true),
                )
            }
            Op::Seal(frame) => {
                let m = self.model.seal(*frame);
                if m.is_ok() {
                    self.seen.seals += 1;
                }
                (
                    from_model(m, |()| true),
                    from_kernel(self.kernel.seal(self.name(*frame)), |()| true),
                )
            }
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
                                self.note_made(d);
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
            Op::SetSpace(t, sp) => (
                from_model(self.model.set_space(*t, *sp), |()| true),
                from_kernel(self.kernel.set_space(self.name(*t), self.name(*sp)), |()| {
                    true
                }),
            ),
            Op::SetRoot(t, c, budget) => (
                from_model(self.model.set_root(*t, *c, *budget), |p| {
                    p == Progress::Done
                }),
                from_kernel(
                    self.kernel.set_root(self.name(*t), self.name(*c), *budget),
                    |p| p == columen_core::Progress::Done,
                ),
            ),
            Op::BindSched(t, sc) => (
                from_model(self.model.bind_sched(*t, *sc), |()| true),
                from_kernel(
                    self.kernel.bind_sched(self.name(*t), self.name(*sc)),
                    |()| true,
                ),
            ),
            Op::UnbindSched(sc) => (
                from_model(self.model.unbind_sched(*sc), |()| true),
                from_kernel(self.kernel.unbind_sched(self.name(*sc)), |()| true),
            ),
            Op::Configure(control, sc, time) => (
                from_model(self.model.configure_sched(*control, *sc, *time), |()| true),
                from_kernel(
                    self.kernel
                        .configure_sched(self.name(*control), self.name(*sc), *time),
                    |()| true,
                ),
            ),
            Op::Resume(t) => (
                from_model(self.model.resume(*t), |()| true),
                from_kernel(self.kernel.resume(self.name(*t)), |()| true),
            ),
            Op::Suspend(t) => (
                from_model(self.model.suspend(*t), |()| true),
                from_kernel(self.kernel.suspend(self.name(*t)), |()| true),
            ),
            Op::Fault(t) => (
                from_model(self.model.fault(*t), |()| true),
                from_kernel(self.kernel.fault(self.headers[&t.0]), |()| true),
            ),
            Op::RevokeAs(t, s, budget) => (
                from_model(self.model.revoke_as(*t, *s, *budget), |p| {
                    p == Progress::Done
                }),
                from_kernel(
                    self.kernel
                        .revoke_as(self.headers[&t.0], self.name(*s), *budget),
                    |p| p == columen_core::Progress::Done,
                ),
            ),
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
        if !matches!(op, Op::Unmap(..)) && self.running() < running_before {
            self.seen.withdrawn += 1;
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
        for cnode in self.cnodes().into_iter().chain(self.threads()) {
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

        let gone: Vec<u16> = self
            .devices
            .keys()
            .copied()
            .filter(|id| self.model.obj_view(ObjId(*id)).unwrap().kind.is_none())
            .collect();
        for id in gone {
            self.devices.remove(&id);
            self.seen.device_frames_gone += 1;
        }

        let mut header_addresses = HashSet::new();
        // For each device untyped object, the capabilities to all its
        // frames: the kernel counts them together, on the object.
        let mut device_caps: HashMap<u16, u32> = HashMap::new();
        for id in 0..OBJS as u16 {
            let o = self.model.obj_view(ObjId(id)).unwrap();
            let Some(kind) = o.kind else {
                assert!(!self.headers.contains_key(&id) && !self.devices.contains_key(&id));
                continue;
            };
            if o.device && kind == Kind::Untyped {
                device_caps.entry(id).or_default();
            }
            if o.device && kind == Kind::Frame {
                // A frame of device memory has no header. What the
                // kernel has of it is in the capabilities to it, which
                // `compare_slots` reads; here, that they say where the
                // model put it, inside what was handed out.
                let ctx = format!("device frame {id} after {after}");
                assert!(!self.headers.contains_key(&id), "{ctx}");
                let (parent, offset, bits) = *self
                    .devices
                    .get(&id)
                    .unwrap_or_else(|| panic!("nothing known of {ctx}"));
                assert_eq!(o.parent, Some(ObjId(parent)), "{ctx}");
                let mp = self.model.obj_view(ObjId(parent)).unwrap();
                assert_eq!((offset, bits), (o.base - mp.base, o.bits), "place: {ctx}");
                let ph = self.headers[&parent];
                assert!(
                    offset + (1u64 << bits) <= ph.watermark(mem).unwrap(),
                    "above the watermark: {ctx}"
                );
                assert!(o.caps > 0 && !o.sealed);
                assert!(o.executors == 0 && o.dma_writers == 0 && o.cpu_writers == 0);
                *device_caps.entry(parent).or_default() += o.caps;
                continue;
            }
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
            if matches!(
                kind,
                Kind::ExecGrant | Kind::IommuControl | Kind::SchedControl
            ) {
                // A control object is its header and nothing else; the
                // model gives it a size only to have one.
                assert_eq!(h.body(mem).unwrap(), h.at(), "{ctx}");
                assert_eq!(h.bits(mem).unwrap(), 6, "{ctx}");
            } else {
                assert_eq!(h.bits(mem).unwrap(), o.bits, "bits: {ctx}");
            }
            assert_eq!(h.born(mem).unwrap(), o.born, "born: {ctx}");
            assert_eq!(h.caps(mem).unwrap(), o.caps, "caps: {ctx}");
            assert_eq!(h.revokes(mem).unwrap(), o.revokes, "revokes: {ctx}");
            if !o.device {
                assert_eq!(h.children(mem).unwrap(), o.children, "children: {ctx}");
            }
            assert_eq!(h.is_dying(mem).unwrap(), o.dying, "dying: {ctx}");
            assert_eq!(h.is_parked(mem).unwrap(), o.parked, "parked: {ctx}");
            assert_eq!(h.is_zeroed(mem).unwrap(), o.zeroed, "zeroed: {ctx}");
            assert_eq!(h.is_device(mem).unwrap(), o.device, "device: {ctx}");
            if kind == Kind::Frame {
                assert_eq!(h.is_sealed(mem).unwrap(), o.sealed, "sealed: {ctx}");
                assert_eq!(h.cpu_writers(mem).unwrap(), o.cpu_writers, "{ctx}");
                assert_eq!(h.dma_writers(mem).unwrap(), o.dma_writers, "{ctx}");
                assert_eq!(h.executors(mem).unwrap(), o.executors, "{ctx}");
            } else {
                // Only a frame has these, in the model and in the
                // kernel, where asking another kind is a fault.
                assert!(!o.sealed && o.cpu_writers == 0 && o.dma_writers == 0 && o.executors == 0);
                assert!(
                    h.is_sealed(mem).is_err() && h.cpu_writers(mem).is_err(),
                    "{ctx}"
                );
            }
            if o.sealed {
                self.seen.sealed += 1;
            }
            if o.dma_writers > 0 {
                self.seen.device_writers += 1;
            }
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
                Kind::CNode | Kind::Thread => {
                    let slots = if kind == Kind::CNode { CN + 1 } else { 3 };
                    assert_eq!(h.slots(mem).unwrap() as usize, slots, "{ctx}");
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
                    self.compare_slots(ObjId(id), h, kind, &ctx);
                    if kind == Kind::Thread {
                        let [ready, revokes, zombie, husk, sole] =
                            self.compare_thread(ObjId(id), h, &ctx);
                        self.seen.threads_ready += ready;
                        self.seen.thread_revokes += revokes;
                        self.seen.thread_zombies += zombie;
                        self.seen.thread_husks += husk;
                        self.seen.sole_roots += sole;
                    }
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
                Kind::Frame | Kind::ExecGrant | Kind::IommuControl | Kind::SchedControl => {}
                Kind::SchedContext => {
                    assert_eq!(
                        h.sched(mem, KEYS).unwrap(),
                        o.sched.map(|t| self.headers[&t.0]),
                        "thread: {ctx}"
                    );
                    assert_eq!(h.has_time(mem).unwrap(), o.budget, "time: {ctx}");
                    if o.sched.is_some() {
                        self.seen.sched_bound += 1;
                    }
                }
                Kind::AddressSpace | Kind::DmaDomain => {
                    assert_eq!(
                        h.top(mem, KEYS).unwrap(),
                        self.model.table_of(ObjId(id)).map(|t| self.headers[&t.0]),
                        "top table: {ctx}"
                    );
                }
                Kind::PageTable => {
                    let me = ObjId(id);
                    let place = self.kernel.table_place(h).unwrap();
                    assert_eq!(
                        place.map(|(above, _)| above),
                        self.model.table_parent(me).map(|p| self.headers[&p.0]),
                        "installed in: {ctx}"
                    );
                    assert_eq!(
                        h.entries(mem).unwrap(),
                        self.model.table_entries(me).unwrap(),
                        "entries: {ctx}"
                    );
                    let tables = self.model.table_children(me).unwrap();
                    assert_eq!(h.tables(mem).unwrap(), tables, "tables: {ctx}");
                    if let Some((above, p)) = place {
                        if above.kind(mem).unwrap() == ObjectType::PageTable {
                            assert!((2..=4).contains(&p.level), "level: {ctx}");
                            assert_eq!(p.index, self.index_of[&id], "index: {ctx}");
                        } else {
                            assert_eq!((p.level, p.index), (1, 0), "top: {ctx}");
                        }
                    } else if let Some(left) = h.place(mem).unwrap() {
                        // A record that leads nowhere is a lower
                        // table's. A top table and its space are cut
                        // apart at both ends.
                        assert_ne!(left.level, 1, "a top table's record dangles: {ctx}");
                        self.seen.cut_loose += 1;
                    }
                    if tables > 0 {
                        self.seen.holding_tables += 1;
                    }
                    // The table as the processor reads it, and the
                    // kernel's page beside it: an entry for each table
                    // the model has installed here, at the index it
                    // was put, and zeros everywhere else.
                    let mut want: HashMap<u64, (u64, u64)> = HashMap::new();
                    for (other, oh) in &self.headers {
                        if self.model.obj_view(ObjId(*other)).unwrap().kind == Some(Kind::PageTable)
                            && self.model.table_parent(ObjId(*other)) == Some(me)
                        {
                            // As a processor reads it, or as the
                            // IOMMU does: present, readable, writable
                            // and the number of levels below.
                            let entry = oh.body(mem).unwrap().raw()
                                | match self.form_of[other] {
                                    (false, _) => 7,
                                    (true, level) => (3 << 61) | (u64::from(5 - level) << 9) | 1,
                                };
                            let old = want.insert(self.index_of[other], (entry, oh.at().raw()));
                            assert!(old.is_none(), "two tables at one index: {ctx}");
                        }
                    }
                    assert_eq!(want.len(), tables as usize, "{ctx}");
                    // And the entries of each mapping the model has
                    // recorded in this table: the pages of the frame in
                    // order, from the index the kernel's record names,
                    // with the access and nothing more.
                    for (slot, frame, mapping) in self.mappings() {
                        if mapping.table != me
                            || self.model.slot_view(slot).unwrap().mapping_born.unwrap().1 != o.born
                        {
                            continue;
                        }
                        let record = self.slot_at(slot).mapping(mem).unwrap().unwrap();
                        let f = self.model.obj_view(frame).unwrap();
                        let (fh, place) = self.object_of(frame);
                        let body = fh.body(mem).unwrap().raw() + place.map_or(0, |p| p.offset);
                        assert_eq!(mapping.uncached, place.is_some(), "{ctx}");
                        let mut flags = match (mapping.dma, mapping.access) {
                            (false, Access::Read) => (1u64 << 63) | 5,
                            (false, Access::Write) => (1u64 << 63) | 7,
                            (false, Access::Exec) => 5,
                            (true, Access::Read) => (1 << 61) | 1,
                            (true, Access::Write) => (3 << 61) | 1,
                            (true, Access::Exec) => panic!("a device runs nothing: {ctx}"),
                        };
                        if mapping.uncached {
                            // The memory type of a device's registers.
                            assert!(!mapping.dma, "{ctx}");
                            flags |= 0x18;
                        }
                        let pages = if f.bits == 21 {
                            if !mapping.dma {
                                flags |= 0x80;
                            }
                            1
                        } else {
                            1u64 << (f.bits - 12)
                        };
                        if pages > 1 {
                            self.seen.mapped_pages += 1;
                        }
                        for k in 0..pages {
                            let entry = (body + k * 4096) | flags;
                            let old = want.insert(record.index + k, (entry, 0));
                            assert!(old.is_none(), "two things at one index: {ctx}");
                        }
                    }
                    for i in 0..columen_core::TABLE_ENTRIES {
                        assert_eq!(
                            (h.entry(mem, i).unwrap(), h.below(mem, i).unwrap()),
                            want.get(&i).copied().unwrap_or((0, 0)),
                            "entry {i}: {ctx}"
                        );
                    }
                }
                other => panic!("{other:?} in the world"),
            }
        }
        for (id, caps) in device_caps {
            let h = self.headers[&id];
            let o = self.model.obj_view(ObjId(id)).unwrap();
            assert_eq!(o.kind, Some(Kind::Untyped));
            assert_eq!(
                h.children(mem).unwrap(),
                caps,
                "capabilities to the frames of device memory {id} after {after}"
            );
            assert_eq!(
                o.children == 0,
                caps == 0,
                "device memory {id} after {after}"
            );
            assert_eq!(h.header_bytes(mem).unwrap(), 0);
            // A revoke through a capability to one of its frames is
            // counted on the device untyped object (the header's count
            // was compared with the model's above).
            let framed = self.slots_where(|c| {
                c.is_some_and(|c| self.devices.get(&c.obj.0).is_some_and(|d| d.0 == id))
            });
            if framed
                .iter()
                .any(|r| self.model.slot_view(*r).unwrap().revoking)
            {
                assert!(h.revokes(mem).unwrap() > 0);
                self.seen.region_revokes += 1;
            }
        }
        self.seen.running += self.running() as u64;
        for (slot, _, m) in self.mappings() {
            if m.uncached {
                self.seen.registers_mapped += 1;
            }
            let born = self.model.slot_view(slot).unwrap().mapping_born.unwrap().1;
            let table = self.model.obj_view(m.table).unwrap();
            if table.kind.is_none() || table.born != born {
                self.seen.orphan_mappings += 1;
            }
        }
    }

    /// What a thread is beyond its slots: both sides say the same of
    /// its SchedContext, whether it was resumed, its revoke, and what
    /// follows from them.
    fn compare_thread(&self, id: ObjId, h: Header, ctx: &str) -> [u64; 5] {
        let mem = self.kernel.mem();
        let o = self.model.obj_view(id).unwrap();
        assert_eq!(
            h.sched(mem, KEYS).unwrap(),
            o.sched.map(|s| self.headers[&s.0]),
            "sched context: {ctx}"
        );
        assert_eq!(h.is_started(mem).unwrap(), o.started, "started: {ctx}");
        assert_eq!(
            h.revoking(mem, KEYS).unwrap(),
            o.revoking.map(|r| self.slot_at(r)),
            "its revoke: {ctx}"
        );
        let runs = self.model.can_run(id);
        assert_eq!(self.kernel.can_run(h).unwrap(), runs, "can run: {ctx}");
        let space = self.model.thread_space(id);
        assert_eq!(
            self.kernel.thread_space(h).unwrap(),
            space.map(|s| self.headers[&s.0]),
            "space: {ctx}"
        );
        let root = self.model.thread_root(id);
        assert_eq!(
            self.kernel.thread_root(h).unwrap(),
            root.map(|c| self.headers[&c.0]),
            "root: {ctx}"
        );
        [
            u64::from(runs && space.is_some()),
            u64::from(o.revoking.is_some()),
            u64::from(o.dying),
            u64::from(o.husk.is_some() || o.parked),
            u64::from(root.is_some_and(|c| self.model.obj_view(c).unwrap().caps == 1)),
        ]
    }

    fn compare_slots(&self, id: ObjId, h: Header, kind: Kind, ctx: &str) {
        let mem = self.kernel.mem();
        let own = if kind == Kind::Thread { 2 } else { CN as u16 };
        let indexes = (0..own).chain([S::PARK_INDEX]);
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
            assert_eq!(
                (k.object, k.device),
                self.object_of(cap.obj),
                "object: {ctx}"
            );
            assert_eq!(k.kind, kind_of(cap.kind), "kind: {ctx}");
            assert_eq!(k.rights, rights(cap.rights), "rights: {ctx}");
            assert_eq!(at.badge(mem).unwrap(), cap.badge, "badge: {ctx}");
            assert_eq!(at.born(mem).unwrap(), s.born, "born: {ctx}");
            assert_eq!(k.zombie, s.zombie, "zombie: {ctx}");
            // A thread's own slot says whose it is, a CNode's slot and
            // the kernel's own slot of either say nothing.
            assert_eq!(
                at.holder(mem, KEYS).unwrap(),
                (kind == Kind::Thread && index != S::PARK_INDEX).then_some(h),
                "holder: {ctx}"
            );
            assert_eq!(
                at.revoker(mem, KEYS).unwrap(),
                s.revoker.map(|t| self.headers[&t.0]),
                "revoker: {ctx}"
            );
            // The mapping made through it, field by field. The table
            // and the space are compared by address only while the
            // model still has the objects the record was written for.
            let record = at.mapping(mem).unwrap();
            assert_eq!(record.is_some(), s.mapping.is_some(), "mapped: {ctx}");
            if let (Some(r), Some(m), Some((space_born, table_born))) =
                (record, s.mapping, s.mapping_born)
            {
                let access = match m.access {
                    Access::Read => columen_abi::Access::Read,
                    Access::Write => columen_abi::Access::Write,
                    Access::Exec => columen_abi::Access::Exec,
                };
                assert_eq!(r.access, access, "access: {ctx}");
                assert_eq!((r.dma, r.uncached), (m.dma, m.uncached), "{ctx}");
                assert_eq!(
                    (r.space_born, r.table_born),
                    (space_born, table_born),
                    "stamps: {ctx}"
                );
                let still = |id: ObjId, born: u64| {
                    let o = self.model.obj_view(id).unwrap();
                    (o.kind.is_some() && o.born == born).then(|| self.headers[&id.0].at().raw())
                };
                if let Some(table) = still(m.table, table_born) {
                    assert_eq!(r.table, table, "table: {ctx}");
                }
                if let Some(space) = still(m.space, space_born) {
                    assert_eq!(r.space, space, "space: {ctx}");
                }
            }
            // What an ExecGrant capability is: unbound, bound to a
            // space, or a ticket for a frame. And the two ends of an
            // executable mapping name each other.
            let alive = |(id, born): (ObjId, u64)| {
                let o = self.model.obj_view(id).unwrap();
                (o.kind.is_some() && o.born == born).then(|| self.headers[&id.0].at().raw())
            };
            match (at.grant(mem).unwrap(), cap.bound, cap.ticket) {
                (None, None, None) => {}
                (Some(columen_core::GrantFor::Space { at: a, born }), Some(b), None) => {
                    assert_eq!(born, b.1, "bound stamp: {ctx}");
                    if let Some(space) = alive(b) {
                        assert_eq!(a, space, "bound to: {ctx}");
                    }
                }
                (Some(columen_core::GrantFor::Frame { at: a, born }), None, Some(t)) => {
                    assert_eq!(born, t.1, "ticket stamp: {ctx}");
                    if let Some(frame) = alive(t) {
                        assert_eq!(a, frame, "ticket for: {ctx}");
                    }
                }
                other => panic!("grant: {other:?}: {ctx}"),
            }
            let other_end = s.runs.or(s.mapping.and_then(|m| m.via));
            assert_eq!(
                at.peer(mem, KEYS).unwrap(),
                other_end.map(|x| self.slot_at(x)),
                "other end: {ctx}"
            );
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

    fn threads(&self) -> Vec<ObjId> {
        (0..OBJS as u16)
            .map(ObjId)
            .filter(|id| self.model.obj_view(*id).unwrap().kind == Some(Kind::Thread))
            .collect()
    }

    fn cnodes(&self) -> Vec<ObjId> {
        (0..OBJS as u16)
            .map(ObjId)
            .filter(|id| self.model.obj_view(*id).unwrap().kind == Some(Kind::CNode))
            .collect()
    }

    /// Slots of CNodes that are not being destroyed, by what they hold.
    /// Every mapping the model records: the slot, the frame, the record.
    /// Those in CNodes being destroyed too.
    fn mappings(&self) -> Vec<(SlotRef, ObjId, columen_model::Mapping)> {
        let mut out = Vec::new();
        for cnode in self.cnodes() {
            for index in 0..CN as u16 {
                let r = SlotRef { cnode, index };
                let v = self.model.slot_view(r).unwrap();
                if let (Some(cap), Some(m)) = (v.cap, v.mapping) {
                    out.push((r, cap.obj, m));
                }
            }
        }
        out
    }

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

    /// How many executable mappings there are.
    fn running(&self) -> usize {
        self.mappings()
            .iter()
            .filter(|(_, _, m)| m.access == Access::Exec)
            .count()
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
    let by_slot_only = matches!(
        op,
        Op::MapTable(..)
            | Op::UnmapTable(..)
            | Op::Map(..)
            | Op::Unmap(..)
            | Op::Seal(..)
            | Op::Endorse(..)
            | Op::Bind(..)
            | Op::MakeDomain(..)
            | Op::SetSpace(..)
            | Op::SetRoot(..)
            | Op::BindSched(..)
            | Op::UnbindSched(..)
            | Op::Configure(..)
            | Op::Resume(..)
            | Op::Suspend(..)
            | Op::Fault(..)
            | Op::RevokeAs(..)
    );
    if by_slot_only || !rng.chance(40) {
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
        Op::At(..)
        | Op::MapTable(..)
        | Op::UnmapTable(..)
        | Op::Map(..)
        | Op::Unmap(..)
        | Op::Seal(..)
        | Op::Endorse(..)
        | Op::Bind(..)
        | Op::MakeDomain(..)
        | Op::SetSpace(..)
        | Op::SetRoot(..)
        | Op::BindSched(..)
        | Op::UnbindSched(..)
        | Op::Configure(..)
        | Op::Resume(..)
        | Op::Suspend(..)
        | Op::Fault(..)
        | Op::RevokeAs(..) => unreachable!(),
    };
    Op::At(root, at)
}

fn slot_of(w: &World, rng: &mut Rng, kind: Kind) -> SlotRef {
    if rng.chance(90) {
        if let Some(r) = rng.pick(&w.slots_where(|c| c.is_some_and(|c| c.kind == kind))) {
            return r;
        }
    }
    full_slot(w, rng)
}

/// A slot with an address space, or often a DMA domain if there is one.
fn space_slot(w: &World, rng: &mut Rng) -> SlotRef {
    let domains = w.slots_where(|c| c.is_some_and(|c| c.kind == Kind::DmaDomain));
    match rng.pick(&domains) {
        Some(d) if rng.chance(60) => d,
        _ => slot_of(w, rng, Kind::AddressSpace),
    }
}

/// A call about page tables, for a world that has memory for them.
fn table_op(w: &World, rng: &mut Rng) -> Op {
    if w.full && rng.chance(3) {
        return Op::MakeDomain(
            untyped_slot(w, rng),
            if rng.chance(85) {
                slot_of(w, rng, Kind::IommuControl)
            } else {
                full_slot(w, rng)
            },
            empty_slot(w, rng),
        );
    }
    if w.full && rng.chance(12) {
        return if rng.chance(60) {
            Op::Endorse(
                slot_of(w, rng, Kind::Frame),
                slot_of(w, rng, Kind::ExecGrant),
                empty_slot(w, rng),
            )
        } else {
            Op::Bind(
                slot_of(w, rng, Kind::ExecGrant),
                space_slot(w, rng),
                empty_slot(w, rng),
            )
        };
    }
    match rng.below(100) {
        0..=19 => {
            let (kind, bits) = match rng.below(12) {
                0..=3 => (Kind::PageTable, 0),
                4 => (Kind::AddressSpace, 0),
                5..=7 => (Kind::Frame, 0),
                8 => (Kind::Frame, 14),
                9 => (Kind::Frame, 13),
                // Sizes these kinds do not have.
                10 => (Kind::PageTable, 12),
                _ => (Kind::Frame, 22),
            };
            let count = [1, 1, 2, 3][rng.below(4)];
            Op::Retype {
                untyped: untyped_slot(w, rng),
                kind,
                bits,
                dsts: (0..count).map(|_| empty_slot(w, rng)).collect(),
            }
        }
        20..=49 => {
            let tables: Vec<ObjId> = (0..OBJS as u16)
                .map(ObjId)
                .filter(|t| w.model.obj_view(*t).unwrap().kind == Some(Kind::PageTable))
                .collect();
            // Mostly a table of the last level, where a frame fits.
            let last: Vec<ObjId> = tables
                .iter()
                .copied()
                .filter(|t| w.path(*t).is_some_and(|(_, indexes)| indexes.len() == 3))
                .collect();
            // Mostly one of the space the frame is to go into.
            let space = space_slot(w, rng);
            let space_obj = w
                .model
                .slot_view(space)
                .ok()
                .and_then(|v| v.cap)
                .map(|c| c.obj);
            let own: Vec<ObjId> = last
                .iter()
                .copied()
                .filter(|t| w.path(*t).map(|(s, _)| s) == space_obj)
                .collect();
            let under = if rng.chance(70) && !own.is_empty() {
                rng.pick(&own)
            } else if rng.chance(85) && !last.is_empty() {
                rng.pick(&last)
            } else {
                rng.pick(&tables)
            };
            let access = [Access::Read, Access::Write, Access::Write, Access::Exec][rng.below(4)];
            let under = under.unwrap_or(S::ROOT_CNODE);
            let grants = w.slots_where(|c| c.is_some_and(|c| c.kind == Kind::ExecGrant));
            // In a world with grants, often an executable mapping that
            // can succeed: a ticket with a capability to its frame, or
            // any frame with a bound capability.
            if let (true, Some(g)) = (w.full && rng.chance(60), rng.pick(&grants)) {
                let cap = w.model.slot_view(g).unwrap().cap.unwrap();
                let frames = w.slots_where(|c| {
                    c.is_some_and(|c| {
                        c.kind == Kind::Frame && cap.ticket.is_none_or(|t| t.0 == c.obj)
                    })
                });
                if let Some(frame) = rng.pick(&frames) {
                    return Op::Map(
                        frame,
                        space,
                        under,
                        if rng.chance(90) { Access::Exec } else { access },
                        Some(g),
                    );
                }
            }
            let grant = match rng.below(10) {
                0..=5 => None,
                6..=8 => Some(slot_of(w, rng, Kind::ExecGrant)),
                _ => Some(any_slot(w, rng)),
            };
            Op::Map(
                slot_of(w, rng, Kind::Frame),
                space,
                under,
                if rng.chance(8) { Access::Exec } else { access },
                grant,
            )
        }
        50..=55 => Op::Unmap(slot_of(w, rng, Kind::Frame)),
        56..=57 => Op::Seal(slot_of(w, rng, Kind::Frame)),
        58..=90 => {
            let at = match rng.below(10) {
                0..=2 => TableAt::Top,
                3..=5 => TableAt::Lower,
                _ => {
                    let tables: Vec<ObjId> = (0..OBJS as u16)
                        .map(ObjId)
                        .filter(|t| w.model.obj_view(*t).unwrap().kind == Some(Kind::PageTable))
                        .collect();
                    // Mostly one that is installed, so that tables get
                    // deep; now and then an object that is no table.
                    let placed: Vec<ObjId> = tables
                        .iter()
                        .copied()
                        .filter(|t| w.model.table_parent(*t).is_some())
                        .collect();
                    let from = if rng.chance(75) && !placed.is_empty() {
                        &placed
                    } else {
                        &tables
                    };
                    TableAt::Under(
                        rng.pick(from)
                            .filter(|_| !rng.chance(3))
                            .unwrap_or(S::ROOT_CNODE),
                    )
                }
            };
            Op::MapTable(slot_of(w, rng, Kind::PageTable), space_slot(w, rng), at)
        }
        _ => Op::UnmapTable(slot_of(w, rng, Kind::PageTable)),
    }
}

/// A call about threads, for a world booted with the SchedControl.
fn thread_op(w: &World, rng: &mut Rng) -> Op {
    let thread = |rng: &mut Rng| slot_of(w, rng, Kind::Thread);
    let sched = |rng: &mut Rng| slot_of(w, rng, Kind::SchedContext);
    // A thread as the kernel names it: mostly one that can run.
    let caller = |rng: &mut Rng| {
        let threads = w.threads();
        let ready: Vec<ObjId> = threads
            .iter()
            .copied()
            .filter(|t| w.model.can_run(*t) && w.model.thread_space(*t).is_some())
            .collect();
        let any: Vec<ObjId> = w.headers.keys().copied().map(ObjId).collect();
        match rng.below(10) {
            0 => rng.pick(&any),
            1..=2 => rng.pick(&threads),
            _ => rng.pick(&ready).or(rng.pick(&threads)),
        }
        .unwrap_or(S::ROOT_CNODE)
    };
    match rng.below(100) {
        0..=11 => {
            let kind = [
                Kind::Thread,
                Kind::Thread,
                Kind::SchedContext,
                Kind::SchedContext,
                Kind::AddressSpace,
                Kind::CNode,
            ][rng.below(6)];
            Op::Retype {
                untyped: untyped_slot(w, rng),
                kind,
                bits: 0,
                dsts: vec![empty_slot(w, rng)],
            }
        }
        12..=23 => Op::SetSpace(thread(rng), slot_of(w, rng, Kind::AddressSpace)),
        24..=37 => Op::SetRoot(thread(rng), slot_of(w, rng, Kind::CNode), any_budget(rng)),
        38..=47 => Op::BindSched(thread(rng), sched(rng)),
        48..=51 => Op::UnbindSched(sched(rng)),
        52..=63 => Op::Configure(
            slot_of(w, rng, Kind::SchedControl),
            sched(rng),
            rng.chance(80),
        ),
        64..=75 => Op::Resume(thread(rng)),
        76..=79 => Op::Suspend(thread(rng)),
        80..=82 => Op::Fault(caller(rng)),
        _ => Op::RevokeAs(caller(rng), full_slot(w, rng), any_budget(rng)),
    }
}

fn plain_op(w: &World, rng: &mut Rng) -> Op {
    if w.sched && rng.chance(55) {
        return thread_op(w, rng);
    }
    if w.untyped_bits == BIG_BITS && rng.chance(if w.sched { 15 } else { 75 }) {
        return table_op(w, rng);
    }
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
                18 => (Kind::Untyped, w.untyped_bits),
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

/// Page tables, in worlds with memory for them: installed as top
/// tables and below others down to the last level, taken out, cut
/// loose by the last capability to them or to what is above them, in
/// between all the other calls. After every call the table objects'
/// records agree with the model's, and every entry of every table, with
/// the kernel's word beside it, is what those records say and nothing
/// else.
#[test]
fn page_tables_go_in_and_come_out_alike_in_both() {
    const PER_WORLD: u64 = 200;
    let worlds = steps() / 4 / PER_WORLD;
    let mut total = Seen::default();
    for seed in 1..=worlds {
        let mut rng = Rng(seed.wrapping_mul(0x2545_f491_4f6c_dd1d) | 1);
        let mut w = World::boot_with(BIG_BITS);
        for (kind, dsts) in [
            (Kind::AddressSpace, vec![root(2)]),
            (Kind::PageTable, vec![root(3), root(4), root(5)]),
            (Kind::CNode, vec![root(6)]),
        ] {
            w.apply(&Op::Retype {
                untyped: S::BOOT_UNTYPED_SLOT,
                kind,
                bits: 0,
                dsts,
            })
            .unwrap();
        }
        let second = w.model.slot_view(root(6)).unwrap().cap.unwrap().obj;
        let in_second = |index| SlotRef {
            cnode: second,
            index,
        };
        w.apply(&Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind: Kind::PageTable,
            bits: 0,
            dsts: (0..3).map(in_second).collect(),
        })
        .unwrap();
        // Two worlds in three begin with four levels of tables and
        // three frames, one of them of two pages: mappings need a table
        // of the last level, and random calls rarely build one.
        if seed % 3 != 0 {
            let table = |w: &World, r: SlotRef| w.model.slot_view(r).unwrap().cap.unwrap().obj;
            let chain = [
                (root(3), TableAt::Top),
                (root(4), TableAt::Lower),
                (root(5), TableAt::Under(table(&w, root(4)))),
                (in_second(0), TableAt::Under(table(&w, root(5)))),
            ];
            for (slot, at) in chain {
                w.apply(&Op::MapTable(slot, root(2), at)).unwrap();
            }
            for (bits, dsts) in [
                (0, vec![in_second(3), in_second(4)]),
                (13, vec![in_second(5)]),
            ] {
                w.apply(&Op::Retype {
                    untyped: S::BOOT_UNTYPED_SLOT,
                    kind: Kind::Frame,
                    bits,
                    dsts,
                })
                .unwrap();
            }
        }
        for _ in 0..PER_WORLD {
            let live = |c: &ObjId| !w.model.obj_view(*c).unwrap().dying;
            if !w.cnodes().iter().any(live) {
                break;
            }
            let op = any_op(&w, &mut rng);
            let _ = w.apply(&op);
        }
        let s = std::mem::take(&mut w.seen);
        total.done += s.done;
        total.tops += s.tops;
        total.lowers += s.lowers;
        total.last_level += s.last_level;
        total.holding_tables += s.holding_tables;
        total.cut_loose += s.cut_loose;
        total.taken_out += s.taken_out;
        total.freed += s.freed;
        total.mapped += s.mapped;
        total.mapped_pages += s.mapped_pages;
        total.mapped_writable += s.mapped_writable;
        total.unmapped += s.unmapped;
        total.orphan_mappings += s.orphan_mappings;
        total.sealed += s.sealed;
        total.seals += s.seals;
        for (name, n) in s.refused {
            *total.refused.entry(name).or_default() += n;
        }
    }
    println!("{total:?}");
    assert!(total.tops > 0 && total.lowers > 0, "no table went in");
    assert!(
        total.last_level >= 10,
        "tables rarely reached the last level"
    );
    assert!(total.holding_tables > 0 && total.taken_out > 0);
    assert!(total.cut_loose > 0, "no table outlived the table above it");
    assert!(total.freed > 0);
    assert!(
        total.mapped > worlds && total.mapped_writable > 0 && total.unmapped > 0,
        "frames were rarely mapped"
    );
    assert!(
        total.mapped_pages > 0,
        "no frame of several pages was mapped"
    );
    assert!(total.orphan_mappings > 0, "no mapping outlived its table");
    assert!(total.seals > 0 && total.sealed > 0, "no frame was sealed");
    for name in [
        "WrongKind",
        "NoRights",
        "BadArgument",
        "AlreadyMapped",
        "NotMapped",
        "NotConfigured",
        "NotEmpty",
        "Sealed",
        "MappingConflict",
    ] {
        assert!(
            total.refused.contains_key(name),
            "never refused with {name}"
        );
    }
}

/// A world with the control objects, four levels of tables, three
/// frames (one sealed, with a ticket) and a capability bound to the
/// address space, in three CNodes. Returns the second and third CNode.
fn grant_world() -> (Box<World>, ObjId, ObjId) {
    // Boxed: a world is large, and these worlds are built in steps.
    let mut w = Box::new(World::boot_full());
    let make = |w: &mut World, kind, bits, dsts: Vec<SlotRef>| {
        w.apply(&Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind,
            bits,
            dsts,
        })
        .unwrap();
    };
    make(&mut w, Kind::AddressSpace, 0, vec![root(2)]);
    make(&mut w, Kind::CNode, 0, vec![root(3), root(4)]);
    let object = |w: &World, r: SlotRef| w.model.slot_view(r).unwrap().cap.unwrap().obj;
    let (second, third) = (object(&w, root(3)), object(&w, root(4)));
    let at = |cnode, index| SlotRef { cnode, index };
    make(
        &mut w,
        Kind::PageTable,
        0,
        (0..3).map(|i| at(second, i)).collect(),
    );
    make(&mut w, Kind::PageTable, 0, vec![at(second, 3)]);
    make(&mut w, Kind::Frame, 0, vec![at(second, 4), at(second, 5)]);
    make(&mut w, Kind::Frame, 13, vec![at(second, 6)]);
    let chain = [
        TableAt::Top,
        TableAt::Lower,
        TableAt::Under(object(&w, at(second, 1))),
        TableAt::Under(object(&w, at(second, 2))),
    ];
    for (i, place) in chain.into_iter().enumerate() {
        w.apply(&Op::MapTable(at(second, i as u16), root(2), place))
            .unwrap();
    }
    w.apply(&Op::Seal(at(second, 4))).unwrap();
    w.apply(&Op::Endorse(
        at(second, 4),
        S::exec_grant_slot(),
        at(third, 0),
    ))
    .unwrap();
    w.apply(&Op::Bind(S::exec_grant_slot(), root(2), at(third, 1)))
        .unwrap();
    (w, second, third)
}

/// Executable memory in the random run: tickets, bound capabilities,
/// mappings through each, and what takes them away.
#[test]
fn executable_mappings_come_and_go_alike_in_both() {
    const PER_WORLD: u64 = 200;
    let worlds = steps() / 4 / PER_WORLD;
    let mut total = Seen::default();
    for seed in 1..=worlds {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let (mut w, _, _) = grant_world();
        for _ in 0..PER_WORLD {
            let live = |c: &ObjId| !w.model.obj_view(*c).unwrap().dying;
            if !w.cnodes().iter().any(live) {
                break;
            }
            let op = any_op(&w, &mut rng);
            let _ = w.apply(&op);
        }
        let s = std::mem::take(&mut w.seen);
        total.done += s.done;
        total.mapped += s.mapped;
        total.endorsed += s.endorsed;
        total.bound += s.bound;
        total.ran_by_ticket += s.ran_by_ticket;
        total.ran_by_grant += s.ran_by_grant;
        total.running += s.running;
        total.withdrawn += s.withdrawn;
        total.moved_running += s.moved_running;
        total.seals += s.seals;
        for (name, n) in s.refused {
            *total.refused.entry(name).or_default() += n;
        }
    }
    println!("{total:?}");
    assert!(
        total.endorsed > worlds && total.bound > worlds,
        "tickets and bound capabilities were rarely made beyond the first"
    );
    assert!(
        total.ran_by_ticket > worlds / 4 && total.ran_by_grant > worlds / 4,
        "executable mappings were rare"
    );
    assert!(total.running > 0 && total.withdrawn > worlds / 8);
    assert!(
        total.moved_running > 0,
        "no end of a running mapping was moved"
    );
    for name in [
        "WrongKind",
        "NoRights",
        "BadArgument",
        "AlreadyMapped",
        "NotSealed",
        "Sealed",
        "MappingConflict",
    ] {
        assert!(
            total.refused.contains_key(name),
            "never refused with {name}"
        );
    }
}

/// One executable mapping per ticket or bound capability, and it goes
/// with either end: written out, so that each refusal and each way of
/// taking it away is met whatever the random run does.
#[test]
fn an_executable_mapping_goes_with_its_ticket_and_with_its_frame() {
    let (mut w, second, third) = grant_world();
    let at = |cnode, index| SlotRef { cnode, index };
    let space = root(2);
    let last = w.model.slot_view(at(second, 3)).unwrap().cap.unwrap().obj;
    let (sealed, plain, big) = (at(second, 4), at(second, 5), at(second, 6));
    let (ticket, bound) = (at(third, 0), at(third, 1));
    let exec = |frame, grant| Op::Map(frame, space, last, Access::Exec, Some(grant));
    let read = Rights::READ;

    // The ticket runs its frame, once, and no other frame.
    assert_eq!(w.apply(&exec(plain, ticket)), Err("NoRights"));
    assert_eq!(w.apply(&exec(sealed, ticket)), Ok(true));
    w.apply(&Op::Copy(sealed, at(third, 2), read)).unwrap();
    assert_eq!(w.apply(&exec(at(third, 2), ticket)), Err("AlreadyMapped"));
    // A copy of the ticket runs it again, through a read share.
    w.apply(&Op::Copy(ticket, at(third, 3), read)).unwrap();
    assert_eq!(w.apply(&exec(at(third, 2), at(third, 3))), Ok(true));
    assert_eq!(w.running(), 2);
    // The unbound grant runs nothing by itself.
    assert_eq!(w.apply(&exec(big, S::exec_grant_slot())), Err("NoRights"));
    // And nothing runs without a grant, or through what is no grant.
    assert_eq!(
        w.apply(&Op::Map(big, space, last, Access::Exec, None)),
        Err("NoRights")
    );
    assert_eq!(w.apply(&exec(big, plain)), Err("WrongKind"));

    // The ticket moves and the mapping stays; the ticket goes and the
    // mapping goes with it, in that call.
    w.apply(&Op::Move(ticket, at(third, 4))).unwrap();
    assert_eq!(w.running(), 2);
    assert_eq!(w.apply(&Op::Delete(at(third, 4), 100)), Ok(true));
    assert_eq!(w.running(), 1);
    assert!(w.model.slot_view(sealed).unwrap().mapping.is_none());
    // The frame capability moves and the mapping stays; unmapped, its
    // ticket runs again.
    w.apply(&Op::Move(at(third, 2), at(third, 0))).unwrap();
    assert_eq!(w.running(), 1);
    assert_eq!(w.apply(&Op::Unmap(at(third, 0))), Ok(true));
    assert_eq!(w.apply(&exec(sealed, at(third, 3))), Ok(true));

    // The bound capability runs what its holder could write, sealed or
    // not, and then nobody writes it.
    w.apply(&Op::Copy(plain, at(third, 2), read)).unwrap();
    assert_eq!(w.apply(&exec(at(third, 2), bound)), Err("NoRights"));
    assert_eq!(w.apply(&exec(plain, bound)), Ok(true));
    assert_eq!(
        w.apply(&Op::Map(at(third, 2), space, last, Access::Read, None)),
        Ok(true)
    );
    w.apply(&Op::Copy(plain, at(third, 4), Rights::ALL))
        .unwrap();
    assert_eq!(
        w.apply(&Op::Map(at(third, 4), space, last, Access::Write, None)),
        Err("MappingConflict")
    );
    // Written first, it does not run.
    assert_eq!(
        w.apply(&Op::Map(big, space, last, Access::Write, None)),
        Ok(true)
    );
    w.apply(&Op::Copy(bound, at(third, 5), read)).unwrap();
    w.apply(&Op::Copy(big, at(third, 6), Rights::ALL)).unwrap();
    assert_eq!(
        w.apply(&exec(at(third, 6), at(third, 5))),
        Err("MappingConflict")
    );
    // A bound capability is not bound again and vouches for nothing.
    assert_eq!(
        w.apply(&Op::Bind(bound, space, at(third, 4))),
        Err("NoRights")
    );
    w.apply(&Op::Delete(at(third, 4), 100)).unwrap();
    assert_eq!(
        w.apply(&Op::Endorse(sealed, bound, at(third, 4))),
        Err("NoRights")
    );
    assert_eq!(
        w.apply(&Op::Endorse(plain, S::exec_grant_slot(), at(third, 4))),
        Err("NotSealed")
    );

    // Revoking the grant takes every ticket, every bound capability and
    // every executable mapping; what was run can be written again.
    assert_eq!(w.running(), 2);
    assert_eq!(w.apply(&Op::Revoke(S::exec_grant_slot(), 100)), Ok(true));
    assert_eq!(w.running(), 0);
    for index in [1, 3, 5] {
        assert!(w.model.slot_view(at(third, index)).unwrap().cap.is_none());
    }
    assert_eq!(
        w.apply(&Op::Map(at(third, 4), space, last, Access::Write, None)),
        Err("EmptySlot")
    );
    w.apply(&Op::Copy(plain, at(third, 4), Rights::ALL))
        .unwrap();
    assert_eq!(
        w.apply(&Op::Map(at(third, 4), space, last, Access::Write, None)),
        Ok(true)
    );
}

/// A ticket names a frame by its header and its birth. When that
/// frame is gone and another is made in the same place, header and
/// all, the old ticket does not run the new one.
#[test]
fn a_ticket_does_not_outlive_its_frame_into_the_next_one() {
    let (mut w, second, third) = grant_world();
    let at = |cnode, index| SlotRef { cnode, index };
    let last = w.model.slot_view(at(second, 3)).unwrap().cap.unwrap().obj;
    let (memory, frame, old, new) = (at(third, 2), at(third, 3), at(third, 4), at(third, 5));
    let make = |w: &mut World, untyped, kind, bits, dst| {
        w.apply(&Op::Retype {
            untyped,
            kind,
            bits,
            dsts: vec![dst],
        })
        .unwrap();
    };
    // Memory for exactly one page and its header, so that the next
    // frame made from it lies where the first did.
    make(&mut w, S::BOOT_UNTYPED_SLOT, Kind::Untyped, 13, memory);
    make(&mut w, memory, Kind::Frame, 0, frame);
    let header = |w: &World| {
        let id = w.model.slot_view(frame).unwrap().cap.unwrap().obj;
        (w.headers[&id.0].at(), w.model.obj_view(id).unwrap().born)
    };
    let first = header(&w);
    w.apply(&Op::Seal(frame)).unwrap();
    w.apply(&Op::Endorse(frame, S::exec_grant_slot(), old))
        .unwrap();
    assert_eq!(w.apply(&Op::Delete(frame, 100)), Ok(true));
    make(&mut w, memory, Kind::Frame, 0, frame);
    let second_frame = header(&w);
    assert_eq!(first.0, second_frame.0, "the header was not used again");
    assert_ne!(first.1, second_frame.1);
    w.apply(&Op::Seal(frame)).unwrap();
    let exec = |grant| Op::Map(frame, root(2), last, Access::Exec, Some(grant));
    assert_eq!(w.apply(&exec(old)), Err("NoRights"));
    w.apply(&Op::Endorse(frame, S::exec_grant_slot(), new))
        .unwrap();
    assert_eq!(w.apply(&exec(new)), Ok(true));
}

/// `grant_world` with a DMA domain in the third CNode and a fourth
/// CNode holding the domain's four levels of tables, installed.
fn dma_world() -> (Box<World>, ObjId, ObjId, ObjId) {
    let (mut w, second, third) = grant_world();
    let at = |cnode, index| SlotRef { cnode, index };
    let domain = at(third, 2);
    w.apply(&Op::MakeDomain(
        S::BOOT_UNTYPED_SLOT,
        S::iommu_control_slot(),
        domain,
    ))
    .unwrap();
    let make = |w: &mut World, kind, dsts: Vec<SlotRef>| {
        w.apply(&Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind,
            bits: 0,
            dsts,
        })
        .unwrap();
    };
    make(&mut w, Kind::CNode, vec![at(third, 3)]);
    let object = |w: &World, r: SlotRef| w.model.slot_view(r).unwrap().cap.unwrap().obj;
    let fourth = object(&w, at(third, 3));
    make(
        &mut w,
        Kind::PageTable,
        (0..3).map(|i| at(fourth, i)).collect(),
    );
    make(&mut w, Kind::PageTable, vec![at(fourth, 3)]);
    let chain = [
        TableAt::Top,
        TableAt::Lower,
        TableAt::Under(object(&w, at(fourth, 1))),
        TableAt::Under(object(&w, at(fourth, 2))),
    ];
    for (i, place) in chain.into_iter().enumerate() {
        w.apply(&Op::MapTable(at(fourth, i as u16), domain, place))
            .unwrap();
    }
    (w, second, third, fourth)
}

/// Devices in the random run: domains, their tables, frames a device
/// reads and writes beside the mappings of processors.
#[test]
fn device_mappings_come_and_go_alike_in_both() {
    const PER_WORLD: u64 = 200;
    let worlds = steps() / 4 / PER_WORLD;
    let mut total = Seen::default();
    for seed in 1..=worlds {
        let mut rng = Rng(seed.wrapping_mul(0xd6e8_feb8_6659_fd93) | 1);
        let (mut w, _, _, _) = dma_world();
        for _ in 0..PER_WORLD {
            let live = |c: &ObjId| !w.model.obj_view(*c).unwrap().dying;
            if !w.cnodes().iter().any(live) {
                break;
            }
            let op = any_op(&w, &mut rng);
            let _ = w.apply(&op);
        }
        let s = std::mem::take(&mut w.seen);
        total.done += s.done;
        total.mapped += s.mapped;
        total.domains += s.domains;
        total.domain_tables += s.domain_tables;
        total.device_mapped += s.device_mapped;
        total.device_writable += s.device_writable;
        total.device_writers += s.device_writers;
        total.orphan_mappings += s.orphan_mappings;
        total.ran_by_ticket += s.ran_by_ticket;
        total.ran_by_grant += s.ran_by_grant;
        total.seals += s.seals;
        for (name, n) in s.refused {
            *total.refused.entry(name).or_default() += n;
        }
    }
    println!("{total:?}");
    assert!(total.domains > worlds, "no domain beyond the first");
    assert!(
        total.domain_tables > 4 * worlds,
        "no table went into a domain beyond the first four"
    );
    assert!(
        total.device_mapped > worlds / 2 && total.device_writable > worlds / 5,
        "frames were rarely mapped for a device"
    );
    assert!(total.device_writers > 0 && total.orphan_mappings > 0);
    assert!(total.ran_by_ticket + total.ran_by_grant > 0);
    for name in [
        "WrongKind",
        "NoRights",
        "BadArgument",
        "AlreadyMapped",
        "NotConfigured",
        "Sealed",
        "MappingConflict",
    ] {
        assert!(
            total.refused.contains_key(name),
            "never refused with {name}"
        );
    }
}

/// A device's write counts like a processor's: against sealing and
/// against running. Written out.
#[test]
fn a_device_writes_only_what_is_neither_sealed_nor_run() {
    let (mut w, second, third, fourth) = dma_world();
    let at = |cnode, index| SlotRef { cnode, index };
    let object = |w: &World, r: SlotRef| w.model.slot_view(r).unwrap().cap.unwrap().obj;
    let (space, domain) = (root(2), at(third, 2));
    let last = object(&w, at(second, 3));
    let device_last = object(&w, at(fourth, 3));
    let (sealed, plain, big) = (at(second, 4), at(second, 5), at(second, 6));
    let bound = at(third, 1);
    let to_device = |frame, access| Op::Map(frame, domain, device_last, access, None);

    // Only the IommuControl capability makes a domain, with the write
    // right; memory alone does not.
    assert_eq!(
        w.apply(&Op::MakeDomain(
            S::BOOT_UNTYPED_SLOT,
            S::exec_grant_slot(),
            at(fourth, 4)
        )),
        Err("WrongKind")
    );
    w.apply(&Op::Copy(
        S::iommu_control_slot(),
        at(fourth, 5),
        Rights::READ,
    ))
    .unwrap();
    assert_eq!(
        w.apply(&Op::MakeDomain(
            S::BOOT_UNTYPED_SLOT,
            at(fourth, 5),
            at(fourth, 4)
        )),
        Err("NoRights")
    );
    assert_eq!(
        w.apply(&Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind: Kind::DmaDomain,
            bits: 0,
            dsts: vec![at(fourth, 4)],
        }),
        Err("WrongKind")
    );
    w.apply(&Op::Delete(at(fourth, 5), 100)).unwrap();

    // What a device can write is not sealed and does not run.
    assert_eq!(w.apply(&to_device(plain, Access::Write)), Ok(true));
    assert_eq!(w.apply(&Op::Seal(plain)), Err("MappingConflict"));
    w.apply(&Op::Copy(plain, at(fourth, 4), Rights::ALL))
        .unwrap();
    assert_eq!(
        w.apply(&Op::Map(
            at(fourth, 4),
            space,
            last,
            Access::Exec,
            Some(bound)
        )),
        Err("MappingConflict")
    );
    // What is sealed a device reads and does not write.
    w.apply(&Op::Copy(sealed, at(fourth, 5), Rights::ALL))
        .unwrap();
    assert_eq!(
        w.apply(&to_device(at(fourth, 5), Access::Write)),
        Err("Sealed")
    );
    assert_eq!(w.apply(&to_device(at(fourth, 5), Access::Read)), Ok(true));
    // A device runs nothing, grant or no grant.
    assert_eq!(
        w.apply(&Op::Map(
            big,
            domain,
            device_last,
            Access::Exec,
            Some(bound)
        )),
        Err("BadArgument")
    );
    // What runs, a device does not write.
    assert_eq!(
        w.apply(&Op::Map(at(fourth, 4), space, last, Access::Read, None)),
        Ok(true)
    );
    assert_eq!(w.apply(&Op::Unmap(plain)), Ok(true));
    assert_eq!(
        w.apply(&Op::Map(plain, space, last, Access::Exec, Some(bound))),
        Ok(true)
    );
    w.apply(&Op::Copy(plain, at(fourth, 6), Rights::ALL))
        .unwrap();
    assert_eq!(
        w.apply(&to_device(at(fourth, 6), Access::Write)),
        Err("MappingConflict")
    );
    assert_eq!(w.apply(&to_device(at(fourth, 6), Access::Read)), Ok(true));
    // A grant is bound to an address space, never to a domain.
    w.apply(&Op::Delete(at(fourth, 6), 100)).unwrap();
    assert_eq!(
        w.apply(&Op::Bind(S::exec_grant_slot(), domain, at(fourth, 6))),
        Err("WrongKind")
    );
    // The domain goes; what was mapped in it is unmapped by its
    // capability like any mapping whose table is cut loose.
    assert_eq!(w.apply(&Op::Delete(domain, 100)), Ok(true));
    assert_eq!(w.apply(&Op::Unmap(at(fourth, 5))), Ok(true));
}

/// What the model cannot ask, having no addresses: a table goes in only
/// at a level that exists, at a user address that is the first of an
/// entry, and where nothing is. Each refusal leaves the memory as it
/// was.
#[test]
fn a_table_goes_in_only_at_a_free_user_address_that_starts_an_entry() {
    use columen_abi::Error as E;
    let mut w = World::boot_with(BIG_BITS);
    for (kind, dsts) in [
        (Kind::AddressSpace, vec![root(2)]),
        (Kind::PageTable, vec![root(3), root(4), root(5)]),
    ] {
        w.apply(&Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind,
            bits: 0,
            dsts,
        })
        .unwrap();
    }
    let space = w.name(root(2));
    let refused = |w: &World, table: u16, vaddr: u64, level: u8| {
        let mut k = w.kernel.clone();
        let r = k.map_table(w.name(root(table)), space, vaddr, level);
        assert!(k == w.kernel, "a refused call changed the memory");
        match r {
            Err(Stop::Refused(e)) => e,
            other => panic!("not refused: {other:?}"),
        }
    };
    assert_eq!(refused(&w, 3, 0, 0), E::BadArgument);
    assert_eq!(refused(&w, 3, 0, 5), E::BadArgument);
    // The top table has no address.
    assert_eq!(refused(&w, 3, 1 << 39, 1), E::BadArgument);
    // Below a top table that is not there.
    assert_eq!(refused(&w, 3, 0, 2), E::NotConfigured);
    w.apply(&Op::MapTable(root(3), root(2), TableAt::Top))
        .unwrap();
    // In the middle of an entry of the top table; with bits of a page
    // offset; in the kernel's half; beyond 48 bits.
    assert_eq!(refused(&w, 4, 1 << 38, 2), E::BadArgument);
    assert_eq!(refused(&w, 4, (1 << 39) | (1 << 12), 2), E::BadArgument);
    assert_eq!(refused(&w, 4, 256 << 39, 2), E::BadArgument);
    assert_eq!(refused(&w, 4, u64::MAX << 47, 2), E::BadArgument);
    assert_eq!(refused(&w, 4, 1 << 60, 2), E::BadArgument);
    // Two levels down where there is nothing one level down.
    assert_eq!(refused(&w, 4, 1 << 39, 3), E::NotConfigured);
    // The first free entry is entry 0; then it is taken.
    w.apply(&Op::MapTable(root(4), root(2), TableAt::Lower))
        .unwrap();
    assert_eq!(refused(&w, 5, 0, 2), E::AlreadyMapped);
    // The last entry of the user's half is as good as any.
    let mut k = w.kernel.clone();
    k.map_table(w.name(root(5)), space, 255 << 39, 2).unwrap();
    let top = w.headers[&w.model.slot_view(root(3)).unwrap().cap.unwrap().obj.0];
    let last = w.headers[&w.model.slot_view(root(5)).unwrap().cap.unwrap().obj.0];
    assert_eq!(
        top.entry(k.mem(), 255).unwrap(),
        last.body(k.mem()).unwrap().raw() | 7
    );
    assert_eq!(top.entry(k.mem(), 256).unwrap(), 0);

    // Four levels, in the model and in the kernel; then the table of
    // the second level goes with its only capability. The two below it
    // are installed nowhere a walk comes from. The lowest still comes
    // out of the one above it; that one has nothing to come out of,
    // and goes in again somewhere else.
    let obj = |w: &World, index: u16| w.model.slot_view(root(index)).unwrap().cap.unwrap().obj;
    w.apply(&Op::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::PageTable,
        bits: 0,
        dsts: vec![root(6)],
    })
    .unwrap();
    let (second, third, fourth) = (obj(&w, 4), obj(&w, 5), obj(&w, 6));
    w.apply(&Op::MapTable(root(5), root(2), TableAt::Under(second)))
        .unwrap();
    w.apply(&Op::MapTable(root(6), root(2), TableAt::Under(third)))
        .unwrap();
    assert_eq!(w.seen.last_level, 1);
    let place = |w: &World, t: ObjId| w.kernel.table_place(w.headers[&t.0]).unwrap();
    assert_eq!(place(&w, fourth).unwrap().1.level, 4);
    assert_eq!(
        w.apply(&Op::UnmapTable(root(5))),
        Err("NotEmpty"),
        "a table with a table in it came out"
    );
    assert_eq!(w.apply(&Op::Delete(root(4), 9)), Ok(true));
    assert!(place(&w, third).is_none() && place(&w, fourth).is_some());
    assert_eq!(w.apply(&Op::UnmapTable(root(5))), Err("NotMapped"));
    assert_eq!(
        w.apply(&Op::MapTable(root(5), root(2), TableAt::Lower)),
        Err("NotEmpty")
    );
    assert_eq!(w.apply(&Op::UnmapTable(root(6))), Ok(true));
    assert_eq!(
        w.apply(&Op::MapTable(root(5), root(2), TableAt::Lower)),
        Ok(true)
    );
    assert_eq!(place(&w, third).unwrap().1.level, 2);
}

/// A world with the SchedControl and something of everything a thread
/// needs. Returns it with the two CNodes made in the root CNode.
fn thread_world() -> (Box<World>, ObjId, ObjId) {
    let mut w = Box::new(World::boot_sched());
    assert_eq!(
        w.apply(&Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind: Kind::CNode,
            bits: 0,
            dsts: vec![root(2), root(4)],
        }),
        Ok(true)
    );
    let cnode = |w: &World, at: SlotRef| w.model.slot_view(at).unwrap().cap.unwrap().obj;
    let (a, b) = (cnode(&w, root(2)), cnode(&w, root(4)));
    let in_a = |index| SlotRef { cnode: a, index };
    for (kind, dsts) in [
        (Kind::Thread, vec![in_a(0), in_a(1)]),
        (Kind::SchedContext, vec![in_a(2), in_a(3)]),
        (Kind::AddressSpace, vec![in_a(4)]),
        (Kind::CNode, vec![in_a(5)]),
    ] {
        assert_eq!(
            w.apply(&Op::Retype {
                untyped: S::BOOT_UNTYPED_SLOT,
                kind,
                bits: 0,
                dsts,
            }),
            Ok(true)
        );
    }
    (w, a, b)
}

/// Threads made, given a space, a root and time, started, stopped and
/// destroyed, and revokes begun as a thread's call, by random calls
/// mixed with all the others: after each one the kernel's memory says
/// what the model says, the links between a thread, its SchedContext,
/// its two slots and its revoke included.
#[test]
fn threads_come_and_go_alike_in_both() {
    const PER_WORLD: u64 = 200;
    let worlds = (steps() / 4) / PER_WORLD;
    let mut total = Seen::default();
    for seed in 1..=worlds {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let (mut w, _, _) = thread_world();
        for _ in 0..PER_WORLD {
            let live = |c: &ObjId| !w.model.obj_view(*c).unwrap().dying;
            if !w.cnodes().iter().any(live) {
                break;
            }
            let op = any_op(&w, &mut rng);
            let _ = w.apply(&op);
        }
        let s = std::mem::take(&mut w.seen);
        total.done += s.done;
        total.preempted += s.preempted;
        total.sched_bound += s.sched_bound;
        total.threads_ready += s.threads_ready;
        total.thread_revokes += s.thread_revokes;
        total.thread_zombies += s.thread_zombies;
        total.thread_husks += s.thread_husks;
        total.sole_roots += s.sole_roots;
        total.set_aside += s.set_aside;
        for (name, n) in s.refused {
            *total.refused.entry(name).or_default() += n;
        }
    }
    println!("{total:?}");
    for name in [
        "WrongKind",
        "NoRights",
        "AlreadyMapped",
        "NotMapped",
        "NotConfigured",
        "RevokeInProgress",
        "BadArgument",
    ] {
        assert!(
            total.refused.contains_key(name),
            "never refused with {name}"
        );
    }
    assert!(total.sched_bound > worlds, "few SchedContexts were bound");
    assert!(total.threads_ready > worlds, "few threads could run");
    assert!(total.thread_revokes > 0, "no thread ever had a revoke");
    assert!(total.sole_roots > 0, "no thread ever kept its root alive");
    assert!(total.thread_zombies > 0, "no thread was destroyed in steps");
    assert!(total.thread_husks > 0, "no thread was ever a husk");
}

fn object(w: &World, at: SlotRef) -> ObjId {
    w.model.slot_view(at).unwrap().cap.unwrap().obj
}

/// A thread whose own copy is the last capability to its root CNode,
/// while that CNode holds the last capability to the thread: nothing
/// names either. Whoever takes the memory back destroys both, a step
/// at a time, the thread as a member of the CNode's destruction or the
/// other way round, and each step leaves the kernel's memory saying
/// what the model says.
#[test]
fn a_thread_and_its_root_cnode_that_hold_each_other_go_step_by_step() {
    let (mut w, a, _) = thread_world();
    let in_a = |index| SlotRef { cnode: a, index };
    let (t, c) = (object(&w, in_a(0)), object(&w, in_a(5)));
    assert_eq!(w.apply(&Op::SetRoot(in_a(0), in_a(5), 0)), Ok(true));
    let inside = SlotRef { cnode: c, index: 0 };
    assert_eq!(w.apply(&Op::Move(in_a(0), inside)), Ok(true));
    assert_eq!(w.apply(&Op::Delete(in_a(5), 9)), Ok(true));
    assert_eq!(w.model.thread_root(t), Some(c));
    assert_eq!((w.model.caps_to(t), w.model.caps_to(c)), (1, 1));
    let mut rounds = 0;
    while w.apply(&Op::Revoke(S::BOOT_UNTYPED_SLOT, 1)) == Ok(false) {
        rounds += 1;
        assert!(rounds < 200);
    }
    assert!(w.model.obj_view(t).unwrap().kind.is_none());
    assert!(w.model.obj_view(c).unwrap().kind.is_none());
    assert!(w.seen.thread_zombies > 0, "the thread went in one step");
    assert!(w.seen.thread_husks > 0, "the thread never held the zombie");
}

/// The same pair made from different memory. Taking back the CNode's
/// memory destroys the CNode and sets what is left of the thread aside
/// in the thread's own first slot, for whoever takes back the memory
/// the thread was made from.
#[test]
fn a_thread_left_by_its_root_cnode_is_set_aside_in_its_own_slot() {
    let (mut w, a, b) = thread_world();
    let in_a = |index| SlotRef { cnode: a, index };
    let in_b = |index| SlotRef { cnode: b, index };
    let retype = |untyped, kind, bits, dst| Op::Retype {
        untyped,
        kind,
        bits,
        dsts: vec![dst],
    };
    assert_eq!(
        w.apply(&retype(S::BOOT_UNTYPED_SLOT, Kind::Untyped, 11, in_a(6))),
        Ok(true)
    );
    assert_eq!(w.apply(&retype(in_a(6), Kind::CNode, 0, in_b(0))), Ok(true));
    let (t, c) = (object(&w, in_a(1)), object(&w, in_b(0)));
    assert_eq!(w.apply(&Op::SetRoot(in_a(1), in_b(0), 0)), Ok(true));
    let inside = SlotRef { cnode: c, index: 3 };
    assert_eq!(w.apply(&Op::Move(in_a(1), inside)), Ok(true));
    assert_eq!(w.apply(&Op::Delete(in_b(0), 9)), Ok(true));
    let mut rounds = 0;
    while w.apply(&Op::Revoke(in_a(6), 1)) == Ok(false) {
        rounds += 1;
        assert!(rounds < 200);
    }
    assert!(w.model.obj_view(c).unwrap().kind.is_none());
    assert!(w.model.is_set_aside(t), "the thread was not set aside");
    assert!(!w.model.can_run(t) && w.model.thread_root(t).is_none());
    // Its zombie is in the first slot of its own body, and nowhere
    // a name reaches.
    let park = w.slot_at(SlotRef {
        cnode: t,
        index: S::PARK_INDEX,
    });
    assert_eq!(
        park.at(),
        w.headers[&t.0].body(w.kernel.mem()).unwrap(),
        "where the zombie is"
    );
    assert!(w.kernel.cap(park).unwrap().unwrap().zombie);
    while w.apply(&Op::Revoke(S::BOOT_UNTYPED_SLOT, 1)) == Ok(false) {
        rounds += 1;
        assert!(rounds < 400);
    }
    assert!(w.model.obj_view(t).unwrap().kind.is_none());
}

/// `SetRoot` over a root that is the last capability to its CNode
/// destroys that CNode first and says `Preempted` until the call that
/// finds the slot empty; a call refused in between changes nothing
/// (`apply` checks that for every refusal).
#[test]
fn set_root_destroys_the_earlier_root_and_then_sets_the_next() {
    let (mut w, a, _) = thread_world();
    let in_a = |index| SlotRef { cnode: a, index };
    let (t, c) = (object(&w, in_a(0)), object(&w, in_a(5)));
    assert_eq!(w.apply(&Op::SetRoot(in_a(0), in_a(5), 0)), Ok(true));
    for index in 0..3 {
        let into = SlotRef { cnode: c, index };
        assert_eq!(w.apply(&Op::Copy(in_a(4), into, Rights::ALL)), Ok(true));
    }
    // A root that other capabilities name is replaced in one call, and
    // put back.
    assert_eq!(w.apply(&Op::SetRoot(in_a(0), root(2), 0)), Ok(true));
    assert_eq!(w.model.thread_root(t), Some(a));
    assert_eq!(w.apply(&Op::SetRoot(in_a(0), in_a(5), 0)), Ok(true));
    assert_eq!(w.apply(&Op::Delete(in_a(5), 9)), Ok(true));
    assert_eq!(w.model.caps_to(c), 1);
    // Nothing is paid for, so nothing is done.
    assert_eq!(w.apply(&Op::SetRoot(in_a(0), root(2), 0)), Ok(false));
    assert_eq!(w.model.thread_root(t), Some(c));
    assert_eq!(w.apply(&Op::SetRoot(in_a(0), root(2), 1)), Ok(false));
    assert_eq!(
        w.model.thread_root(t),
        None,
        "a root that is being destroyed"
    );
    assert_eq!(w.apply(&Op::SetRoot(in_a(0), in_a(4), 1)), Err("WrongKind"));
    assert_eq!(
        w.apply(&Op::SetRoot(in_a(0), SlotRef { cnode: a, index: 6 }, 1)),
        Err("EmptySlot")
    );
    let mut rounds = 0;
    while w.apply(&Op::SetRoot(in_a(0), root(2), 1)) == Ok(false) {
        rounds += 1;
        assert!(rounds < 50);
    }
    assert!(rounds >= 3, "{rounds}");
    assert!(w.model.obj_view(c).unwrap().kind.is_none());
    assert_eq!(w.model.thread_root(t), Some(a));
    // The address space the three copies named is as it was.
    assert_eq!(w.model.caps_to(object(&w, in_a(4))), 1);
}

/// A revoke belongs to the thread that works on it, and ends when that
/// thread can no longer be relied on to finish it: both ends of the
/// link are written together in the kernel as in the model.
#[test]
fn a_revoke_is_a_threads_while_the_thread_can_finish_it() {
    let (mut w, a, b) = thread_world();
    let in_a = |index| SlotRef { cnode: a, index };
    let in_b = |index| SlotRef { cnode: b, index };
    let (t1, t2) = (object(&w, in_a(0)), object(&w, in_a(1)));
    let control = S::sched_control_slot();
    // No thread that cannot run in a space makes a call.
    assert_eq!(w.apply(&Op::RevokeAs(t1, in_a(5), 1)), Err("NotConfigured"));
    for (thread, sched) in [(in_a(0), in_a(2)), (in_a(1), in_a(3))] {
        assert_eq!(w.apply(&Op::SetSpace(thread, in_a(4))), Ok(true));
        assert_eq!(w.apply(&Op::BindSched(thread, sched)), Ok(true));
        assert_eq!(w.apply(&Op::BindSched(thread, sched)), Err("AlreadyMapped"));
        assert_eq!(w.apply(&Op::Resume(thread)), Ok(true));
        assert!(!w.model.can_run(object(&w, thread)), "it has no time yet");
        assert_eq!(w.apply(&Op::Configure(control, sched, true)), Ok(true));
        assert!(w.model.can_run(object(&w, thread)));
    }
    // Five capabilities below the one to be revoked.
    assert_eq!(w.apply(&Op::Copy(in_a(5), in_a(6), Rights::ALL)), Ok(true));
    assert_eq!(
        w.apply(&Op::CopyOwner(in_a(5), in_b(0), Rights::ALL)),
        Ok(true)
    );
    assert_eq!(w.apply(&Op::Copy(in_b(0), in_b(1), Rights::ALL)), Ok(true));
    assert_eq!(w.apply(&Op::Copy(in_a(5), in_b(2), Rights::ALL)), Ok(true));
    assert_eq!(w.apply(&Op::Copy(in_a(5), in_b(3), Rights::ALL)), Ok(true));
    let revoker = |w: &World| w.model.revoker(in_a(5));
    let revoke_of = |w: &World, t: ObjId| w.model.obj_view(t).unwrap().revoking;
    assert_eq!(w.apply(&Op::RevokeAs(t1, in_a(5), 1)), Ok(false));
    assert_eq!(revoker(&w), Some(t1));
    // A call that does no work takes nothing over; one that works does.
    assert_eq!(w.apply(&Op::RevokeAs(t2, in_a(5), 0)), Ok(false));
    assert_eq!(revoker(&w), Some(t1));
    assert_eq!(w.apply(&Op::RevokeAs(t2, in_a(5), 1)), Ok(false));
    assert_eq!(revoker(&w), Some(t2));
    assert_eq!(
        (revoke_of(&w, t1), revoke_of(&w, t2)),
        (None, Some(in_a(5)))
    );
    // A thread has one revoke: beginning another gives the first up.
    assert_eq!(w.apply(&Op::Copy(in_a(3), in_b(4), Rights::ALL)), Ok(true));
    assert_eq!(w.apply(&Op::Copy(in_a(3), in_b(5), Rights::ALL)), Ok(true));
    assert_eq!(w.apply(&Op::RevokeAs(t2, in_a(3), 1)), Ok(false));
    assert_eq!(revoke_of(&w, t2), Some(in_a(3)));
    assert!(!w.model.slot_view(in_a(5)).unwrap().revoking);
    // Suspended, it gives up the one it has.
    assert_eq!(w.apply(&Op::Suspend(in_a(1))), Ok(true));
    assert_eq!(revoke_of(&w, t2), None);
    assert!(!w.model.slot_view(in_a(3)).unwrap().revoking);
    // So does a thread whose time is taken, and one whose
    // SchedContext is.
    assert_eq!(w.apply(&Op::RevokeAs(t1, in_a(5), 1)), Ok(false));
    assert_eq!(w.apply(&Op::Configure(control, in_a(2), false)), Ok(true));
    assert_eq!(revoker(&w), None);
    assert_eq!(w.apply(&Op::Configure(control, in_a(2), true)), Ok(true));
    assert_eq!(w.apply(&Op::RevokeAs(t1, in_a(3), 0)), Ok(false));
    assert_eq!(revoke_of(&w, t1), None, "a revoke that never began");
    assert_eq!(w.apply(&Op::RevokeAs(t1, in_a(5), 1)), Ok(false));
    assert_eq!(revoker(&w), Some(t1));
    assert_eq!(w.apply(&Op::UnbindSched(in_a(2))), Ok(true));
    assert_eq!(revoker(&w), None);
    assert_eq!(w.apply(&Op::UnbindSched(in_a(2))), Err("NotMapped"));
    assert_eq!(w.apply(&Op::BindSched(in_a(0), in_a(2))), Ok(true));
    // And one that loses the address space it runs in: here to a
    // revoke of the capability its own copy was made from.
    assert_eq!(w.apply(&Op::Copy(in_a(3), in_b(6), Rights::ALL)), Ok(true));
    assert_eq!(w.apply(&Op::RevokeAs(t1, in_a(3), 1)), Ok(false));
    assert_eq!(revoke_of(&w, t1), Some(in_a(3)));
    assert_eq!(w.apply(&Op::Revoke(in_a(4), 9)), Ok(true));
    assert_eq!(w.model.thread_space(t1), None);
    assert_eq!(revoke_of(&w, t1), None);
    assert!(!w.model.slot_view(in_a(3)).unwrap().revoking);
    assert_eq!(w.apply(&Op::RevokeAs(t1, in_a(3), 1)), Err("NotConfigured"));
    // The kernel stops it when it is next about to run.
    assert_eq!(w.apply(&Op::Fault(t1)), Ok(true));
    assert!(!w.model.obj_view(t1).unwrap().started);
    assert_eq!(w.apply(&Op::Fault(t2)), Ok(true));
    assert_eq!(w.apply(&Op::Fault(a)), Err("WrongKind"));
}

/// The copy a thread gets is one more capability below the one it was
/// given: at the depth limit `SetSpace` is refused like a copy, and the
/// thread keeps the space it had.
#[test]
fn a_threads_own_copy_counts_against_the_depth_limit() {
    let (mut w, a, _) = thread_world();
    let in_a = |index| SlotRef { cnode: a, index };
    let t = object(&w, in_a(0));
    assert_eq!(w.apply(&Op::SetSpace(in_a(0), in_a(4))), Ok(true));
    let first = w.model.thread_space(t);
    let free = |w: &World| w.slots_where(|c| c.is_none());
    let mut from = in_a(4);
    loop {
        if free(&w).len() < 2 {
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
            Ok(_) => from = to,
            Err(name) => {
                assert_eq!(name, "TooDeep");
                break;
            }
        }
    }
    assert_eq!(
        w.model.slot_view(from).unwrap().depth,
        columen_model::MAX_DEPTH
    );
    assert_eq!(w.apply(&Op::SetSpace(in_a(0), from)), Err("TooDeep"));
    assert_eq!(w.apply(&Op::SetSpace(in_a(1), from)), Err("TooDeep"));
    assert_eq!(w.model.thread_space(t), first);
    // One above the limit is taken.
    let above = w.model.slot_view(from).unwrap().prev.unwrap();
    assert_eq!(w.apply(&Op::SetSpace(in_a(1), above)), Ok(true));
}

/// A thread whose root CNode begins to be destroyed under it, by a
/// revoke of that CNode's memory, has no root from that step on and
/// gives up its revoke in the same step, while it is still a thread
/// that could run.
#[test]
fn a_thread_whose_root_is_being_destroyed_gives_up_its_revoke() {
    let (mut w, a, b) = thread_world();
    let in_a = |index| SlotRef { cnode: a, index };
    let in_b = |index| SlotRef { cnode: b, index };
    let retype = |untyped, kind, bits, dst| Op::Retype {
        untyped,
        kind,
        bits,
        dsts: vec![dst],
    };
    assert_eq!(
        w.apply(&retype(S::BOOT_UNTYPED_SLOT, Kind::Untyped, 11, in_a(6))),
        Ok(true)
    );
    assert_eq!(w.apply(&retype(in_a(6), Kind::CNode, 0, in_b(0))), Ok(true));
    let t = object(&w, in_a(0));
    assert_eq!(w.apply(&Op::SetRoot(in_a(0), in_b(0), 0)), Ok(true));
    assert_eq!(w.apply(&Op::Delete(in_b(0), 9)), Ok(true));
    assert_eq!(w.apply(&Op::SetSpace(in_a(0), in_a(4))), Ok(true));
    assert_eq!(w.apply(&Op::BindSched(in_a(0), in_a(2))), Ok(true));
    let control = S::sched_control_slot();
    assert_eq!(w.apply(&Op::Configure(control, in_a(2), true)), Ok(true));
    assert_eq!(w.apply(&Op::Resume(in_a(0))), Ok(true));
    assert_eq!(w.apply(&Op::Copy(in_a(3), in_b(1), Rights::ALL)), Ok(true));
    assert_eq!(w.apply(&Op::Copy(in_a(3), in_b(2), Rights::ALL)), Ok(true));
    assert_eq!(w.apply(&Op::RevokeAs(t, in_a(3), 1)), Ok(false));
    assert_eq!(w.model.obj_view(t).unwrap().revoking, Some(in_a(3)));
    assert!(w.model.thread_root(t).is_some());
    // The first step of the revoke turns the thread's copy, the last
    // capability to the CNode, into a zombie.
    assert_eq!(w.apply(&Op::Revoke(in_a(6), 1)), Ok(false));
    assert_eq!(w.model.thread_root(t), None);
    assert_eq!(w.model.obj_view(t).unwrap().revoking, None);
    assert!(!w.model.slot_view(in_a(3)).unwrap().revoking);
    assert!(w.model.can_run(t) && w.model.thread_space(t).is_some());
    let mut rounds = 0;
    while w.apply(&Op::Revoke(in_a(6), 1)) == Ok(false) {
        rounds += 1;
        assert!(rounds < 100);
    }
    assert!(w.model.can_run(t));
}

/// What stops a copy is judged as things will be once the thread's
/// earlier capability is gone. A thread that is revoking the memory a
/// CNode was made from may take that CNode as its root: replacing the
/// root it has gives up the revoke, which was the only thing in the
/// way. Another thread may not.
#[test]
fn a_thread_may_take_a_root_that_only_its_own_revoke_stops() {
    let (mut w, a, b) = thread_world();
    let in_a = |index| SlotRef { cnode: a, index };
    let in_b = |index| SlotRef { cnode: b, index };
    let retype = |untyped, kind, bits, dst| Op::Retype {
        untyped,
        kind,
        bits,
        dsts: vec![dst],
    };
    assert_eq!(
        w.apply(&retype(S::BOOT_UNTYPED_SLOT, Kind::Untyped, 11, in_a(6))),
        Ok(true)
    );
    assert_eq!(w.apply(&retype(in_a(6), Kind::CNode, 0, in_b(0))), Ok(true));
    let (t1, c) = (object(&w, in_a(0)), object(&w, in_b(0)));
    assert_eq!(w.apply(&Op::Copy(in_b(0), in_b(1), Rights::ALL)), Ok(true));
    assert_eq!(w.apply(&Op::Copy(in_b(0), in_b(2), Rights::ALL)), Ok(true));
    assert_eq!(w.apply(&Op::SetSpace(in_a(0), in_a(4))), Ok(true));
    assert_eq!(w.apply(&Op::BindSched(in_a(0), in_a(2))), Ok(true));
    let control = S::sched_control_slot();
    assert_eq!(w.apply(&Op::Configure(control, in_a(2), true)), Ok(true));
    assert_eq!(w.apply(&Op::Resume(in_a(0))), Ok(true));
    assert_eq!(w.apply(&Op::SetRoot(in_a(0), root(2), 0)), Ok(true));
    // The revoke is on the untyped object, two levels above what the
    // CNode's capability names.
    assert_eq!(w.apply(&Op::RevokeAs(t1, in_a(6), 1)), Ok(false));
    assert_eq!(w.model.revoker(in_a(6)), Some(t1));
    assert!(w.model.slot_view(in_b(0)).unwrap().cap.is_some());
    assert_eq!(
        w.apply(&Op::SetRoot(in_a(1), in_b(0), 0)),
        Err("RevokeInProgress")
    );
    assert_eq!(
        w.apply(&Op::Copy(in_b(0), in_b(3), Rights::ALL)),
        Err("RevokeInProgress")
    );
    assert_eq!(w.apply(&Op::SetRoot(in_a(0), in_b(0), 0)), Ok(true));
    assert_eq!(w.model.thread_root(t1), Some(c));
    assert_eq!(w.model.obj_view(t1).unwrap().revoking, None);
    assert!(!w.model.slot_view(in_a(6)).unwrap().revoking);
    // With no earlier root to give up, its own revoke stops it like
    // anyone's.
    let t2 = object(&w, in_a(1));
    assert_eq!(w.apply(&Op::SetSpace(in_a(1), in_a(4))), Ok(true));
    assert_eq!(w.apply(&Op::BindSched(in_a(1), in_a(3))), Ok(true));
    assert_eq!(w.apply(&Op::Configure(control, in_a(3), true)), Ok(true));
    assert_eq!(w.apply(&Op::Resume(in_a(1))), Ok(true));
    assert_eq!(w.apply(&Op::RevokeAs(t2, in_a(6), 1)), Ok(false));
    assert_eq!(w.model.revoker(in_a(6)), Some(t2));
    assert_eq!(
        w.apply(&Op::SetRoot(in_a(1), in_b(0), 0)),
        Err("RevokeInProgress")
    );
}

/// A world with device memory: an address space with its four tables,
/// a DMA domain with its top table, a frame of ordinary memory, and
/// three frames made from the device untyped object, one of them two
/// pages. Returns the two CNodes made.
fn device_world() -> (Box<World>, ObjId, ObjId) {
    let mut w = Box::new(World::boot_device());
    let make = |w: &mut World, untyped, kind, bits, dsts: Vec<SlotRef>| {
        w.apply(&Op::Retype {
            untyped,
            kind,
            bits,
            dsts,
        })
        .unwrap();
    };
    let u = S::BOOT_UNTYPED_SLOT;
    let dev = S::device_untyped_slot();
    let at = |cnode, index| SlotRef { cnode, index };
    make(&mut w, u, Kind::AddressSpace, 0, vec![root(2)]);
    make(&mut w, u, Kind::CNode, 0, vec![root(3)]);
    let second = object(&w, root(3));
    make(
        &mut w,
        u,
        Kind::PageTable,
        0,
        (0..3).map(|i| at(second, i)).collect(),
    );
    make(&mut w, u, Kind::PageTable, 0, vec![at(second, 3)]);
    make(&mut w, u, Kind::CNode, 0, vec![at(second, 4)]);
    let third = object(&w, at(second, 4));
    let chain = [
        TableAt::Top,
        TableAt::Lower,
        TableAt::Under(object(&w, at(second, 1))),
        TableAt::Under(object(&w, at(second, 2))),
    ];
    for (i, place) in chain.into_iter().enumerate() {
        w.apply(&Op::MapTable(at(second, i as u16), root(2), place))
            .unwrap();
    }
    w.apply(&Op::MakeDomain(u, S::iommu_control_slot(), at(second, 5)))
        .unwrap();
    make(&mut w, u, Kind::PageTable, 0, vec![at(second, 6)]);
    w.apply(&Op::MapTable(at(second, 6), at(second, 5), TableAt::Top))
        .unwrap();
    make(&mut w, u, Kind::Frame, 0, vec![at(third, 0)]);
    make(
        &mut w,
        dev,
        Kind::Frame,
        0,
        vec![at(third, 1), at(third, 2)],
    );
    make(&mut w, dev, Kind::Frame, 13, vec![at(third, 3)]);
    (w, second, third)
}

/// Device memory in the random run: frames made from it and given
/// back, mapped as registers, copied and revoked, beside everything
/// else. The device memory lies outside the array, so one read or
/// write of it by the kernel is a fault, which fails the run.
#[test]
fn device_memory_comes_and_goes_alike_in_both() {
    const PER_WORLD: u64 = 200;
    let worlds = steps() / 4 / PER_WORLD;
    let mut total = Seen::default();
    for seed in 1..=worlds {
        let mut rng = Rng(seed.wrapping_mul(0x9fb2_1c65_1e98_df25) | 1);
        let (mut w, _, _) = device_world();
        for _ in 0..PER_WORLD {
            let live = |c: &ObjId| !w.model.obj_view(*c).unwrap().dying;
            if !w.cnodes().iter().any(live) {
                break;
            }
            let op = if rng.chance(25) {
                device_op(&w, &mut rng)
            } else {
                any_op(&w, &mut rng)
            };
            let _ = w.apply(&op);
        }
        let s = std::mem::take(&mut w.seen);
        total.done += s.done;
        total.device_frames += s.device_frames;
        total.device_memory_again += s.device_memory_again;
        total.device_frames_gone += s.device_frames_gone;
        total.registers_mapped += s.registers_mapped;
        total.region_revokes += s.region_revokes;
        total.capless_memory += s.capless_memory;
        total.mapped += s.mapped;
        total.unmapped += s.unmapped;
        for (name, n) in s.refused {
            *total.refused.entry(name).or_default() += n;
        }
    }
    println!("{total:?}");
    assert!(
        total.device_frames > 4 * worlds,
        "few frames made of device memory beyond the first three"
    );
    assert!(total.device_frames_gone > worlds, "device frames rarely go");
    assert!(
        total.device_memory_again > 0,
        "device memory never came back whole and was used again"
    );
    assert!(
        total.registers_mapped > worlds,
        "device frames rarely mapped"
    );
    assert!(
        total.region_revokes > 0,
        "no revoke of a device frame was left unfinished"
    );
    for name in [
        "WrongKind",
        "NoRights",
        "NoMemory",
        "RevokeInProgress",
        "NotSealed",
        "AlreadyMapped",
    ] {
        assert!(
            total.refused.contains_key(name),
            "never refused with {name}"
        );
    }
}

/// A call that leans on device memory.
fn device_op(w: &World, rng: &mut Rng) -> Op {
    let frames = w.slots_where(|c| c.is_some_and(|c| w.devices.contains_key(&c.obj.0)));
    let frame = |rng: &mut Rng| rng.pick(&frames).unwrap_or(S::device_untyped_slot());
    let regions =
        w.slots_where(|c| c.is_some_and(|c| c.kind == Kind::Untyped && w.model.is_device(c.obj)));
    let region = |rng: &mut Rng| rng.pick(&regions).unwrap_or(S::device_untyped_slot());
    match rng.below(100) {
        0..=24 => {
            let (kind, bits) = match rng.below(10) {
                0..=4 => (Kind::Frame, 0),
                5 => (Kind::Frame, 13),
                6 => (Kind::Frame, 14),
                7 => (Kind::Untyped, 12),
                8 => (Kind::CNode, 0),
                _ => (Kind::PageTable, 0),
            };
            let count = [1, 1, 2, 3][rng.below(4)];
            Op::Retype {
                untyped: region(rng),
                kind,
                bits,
                dsts: (0..count).map(|_| empty_slot(w, rng)).collect(),
            }
        }
        25..=49 => {
            let space = space_slot(w, rng);
            let tables: Vec<ObjId> = w
                .headers
                .keys()
                .copied()
                .map(ObjId)
                .filter(|t| w.model.obj_view(*t).unwrap().kind == Some(Kind::PageTable))
                .collect();
            let under = rng.pick(&tables).unwrap_or(S::ROOT_CNODE);
            let access = [Access::Read, Access::Write, Access::Write, Access::Exec][rng.below(4)];
            let grant = (access == Access::Exec).then(|| slot_of(w, rng, Kind::ExecGrant));
            Op::Map(frame(rng), space, under, access, grant)
        }
        50..=57 => Op::Unmap(frame(rng)),
        58..=62 => Op::Seal(frame(rng)),
        63..=66 => Op::Endorse(
            frame(rng),
            slot_of(w, rng, Kind::ExecGrant),
            empty_slot(w, rng),
        ),
        67..=79 => Op::Copy(frame(rng), empty_slot(w, rng), any_rights(rng)),
        80..=84 => Op::CopyOwner(frame(rng), empty_slot(w, rng), any_rights(rng)),
        85..=89 => Op::Move(frame(rng), empty_slot(w, rng)),
        90..=94 => Op::Delete(frame(rng), any_budget(rng)),
        _ => Op::Revoke(
            if rng.chance(70) {
                frame(rng)
            } else {
                region(rng)
            },
            any_budget(rng),
        ),
    }
}

/// What a frame of device memory is and is not. Written out: mapped
/// for data with the uncached memory type, at the address the device
/// is at; never sealed, vouched for, run, or reached by another
/// device; one of several made without a byte between them; and with
/// the last capability to the last of them the region is whole again.
#[test]
fn a_device_frame_is_registers_and_nothing_else() {
    let (mut w, second, third) = device_world();
    let at = |cnode, index| SlotRef { cnode, index };
    let u = S::BOOT_UNTYPED_SLOT;
    let dev = S::device_untyped_slot();
    let (space, domain) = (root(2), at(second, 5));
    let last = object(&w, at(second, 3));
    let (plain, first, next, pair) = (at(third, 0), at(third, 1), at(third, 2), at(third, 3));
    let frames = |w: &mut World, dsts: Vec<SlotRef>| {
        w.apply(&Op::Retype {
            untyped: dev,
            kind: Kind::Frame,
            bits: 0,
            dsts,
        })
    };

    // No header, so no byte between them: the pair of pages begins at
    // the first multiple of its size after the two single pages.
    let place = |w: &World, r: SlotRef| w.kernel.cap(w.slot_at(r)).unwrap().unwrap().device;
    let is = |offset, bits| Some(DevicePlace { offset, bits });
    assert_eq!(place(&w, plain), None);
    assert_eq!(place(&w, first), is(0, 12));
    assert_eq!(place(&w, next), is(0x1000, 12));
    assert_eq!(place(&w, pair), is(0x2000, 13));

    // A device does not reach another's registers. The domain gets
    // its three tables below the top one first, so that the refusal
    // is for the frame and not for a missing table.
    w.apply(&Op::Retype {
        untyped: u,
        kind: Kind::PageTable,
        bits: 0,
        dsts: (4..7).map(|i| at(third, i)).collect(),
    })
    .unwrap();
    let chain = [
        TableAt::Lower,
        TableAt::Under(object(&w, at(third, 4))),
        TableAt::Under(object(&w, at(third, 5))),
    ];
    for (i, into) in chain.into_iter().enumerate() {
        w.apply(&Op::MapTable(at(third, 4 + i as u16), domain, into))
            .unwrap();
    }
    let device_last = object(&w, at(third, 6));
    for access in [Access::Read, Access::Write] {
        assert_eq!(
            w.apply(&Op::Map(first, domain, device_last, access, None)),
            Err("WrongKind")
        );
    }
    assert_eq!(
        w.apply(&Op::Map(plain, domain, device_last, Access::Write, None)),
        Ok(true)
    );
    for i in (4..7).rev() {
        assert_eq!(w.apply(&Op::Delete(at(third, i), 100)), Ok(true));
    }

    // Registers: readable and writable, uncached, where the device is.
    assert_eq!(
        w.apply(&Op::Map(first, space, last, Access::Write, None)),
        Ok(true)
    );
    assert_eq!(
        w.apply(&Op::Map(pair, space, last, Access::Read, None)),
        Ok(true)
    );
    let mem = w.kernel.mem();
    let table = w.headers[&last.0];
    let entry = |r: SlotRef, k: u64| {
        let record = w.slot_at(r).mapping(mem).unwrap().unwrap();
        assert!(record.uncached && !record.dma);
        table.entry(mem, record.index + k).unwrap()
    };
    let nx = 1u64 << 63;
    assert_eq!(entry(first, 0), nx | DEVICE_BASE | 0x18 | 7);
    assert_eq!(entry(pair, 0), nx | (DEVICE_BASE + 0x2000) | 0x18 | 5);
    assert_eq!(entry(pair, 1), nx | (DEVICE_BASE + 0x3000) | 0x18 | 5);

    // Never sealed, so never vouched for; and not run through a grant
    // bound to the space either.
    assert_eq!(w.apply(&Op::Seal(first)), Err("WrongKind"));
    assert_eq!(
        w.apply(&Op::Endorse(first, S::exec_grant_slot(), at(third, 4))),
        Err("NotSealed")
    );
    w.apply(&Op::Bind(S::exec_grant_slot(), space, at(third, 4)))
        .unwrap();
    assert_eq!(
        w.apply(&Op::Map(
            next,
            space,
            last,
            Access::Exec,
            Some(at(third, 4))
        )),
        Err("WrongKind")
    );
    assert_eq!(w.apply(&Op::Delete(at(third, 4), 100)), Ok(true));

    // A capability moved keeps its place and its mapping, and a copy
    // names the same registers.
    w.apply(&Op::Move(first, at(third, 4))).unwrap();
    let first = at(third, 4);
    assert_eq!(place(&w, first), is(0, 12));
    w.apply(&Op::Copy(first, at(third, 5), Rights::READ))
        .unwrap();
    w.apply(&Op::Copy(first, at(third, 6), Rights::READ))
        .unwrap();
    assert_eq!(place(&w, at(third, 6)), is(0, 12));

    // A revoke left unfinished on one device frame stops the whole
    // region: no copy of another frame of it, and no new frame.
    assert_eq!(w.apply(&Op::Revoke(first, 1)), Ok(false));
    assert_eq!(
        w.apply(&Op::Copy(next, at(third, 6), Rights::READ)),
        Err("RevokeInProgress")
    );
    assert_eq!(frames(&mut w, vec![at(third, 6)]), Err("RevokeInProgress"));
    assert_eq!(
        w.apply(&Op::Copy(plain, at(third, 6), Rights::READ)),
        Ok(true)
    );
    assert_eq!(w.apply(&Op::Delete(at(third, 6), 100)), Ok(true));
    assert_eq!(w.apply(&Op::Revoke(first, 100)), Ok(true));
    assert_eq!(frames(&mut w, vec![at(third, 5)]), Ok(true));
    assert_eq!(place(&w, at(third, 5)), is(0x4000, 12));

    // Eight pages, and no header takes any of them: three more single
    // pages fill it, and the next is refused.
    assert_eq!(
        frames(&mut w, vec![at(third, 6), at(third, 1), root(5)]),
        Err("OccupiedSlot")
    );
    assert_eq!(frames(&mut w, vec![at(third, 6), at(third, 1)]), Ok(true));
    w.apply(&Op::Delete(plain, 100)).unwrap();
    assert_eq!(frames(&mut w, vec![plain]), Ok(true));
    assert_eq!(place(&w, plain), is(0x7000, 12));
    w.apply(&Op::Delete(plain, 100)).unwrap();
    assert_eq!(frames(&mut w, vec![plain]), Err("NoMemory"));

    // The mapped frame goes with its capability; with the last
    // capability to the last frame the region is whole again.
    let region = w.headers[&object(&w, dev).0];
    assert_eq!(w.apply(&Op::Revoke(dev, 2)), Ok(false));
    assert!(region.watermark(w.kernel.mem()).unwrap() > 0);
    assert_eq!(w.apply(&Op::Revoke(dev, 100)), Ok(true));
    assert_eq!(region.watermark(w.kernel.mem()).unwrap(), 0);
    assert_eq!(region.children(w.kernel.mem()).unwrap(), 0);
    assert_eq!(table.entries(w.kernel.mem()).unwrap(), 0);
    assert_eq!(frames(&mut w, vec![plain]), Ok(true));
    assert_eq!(place(&w, plain), is(0, 12));
    assert!(w.seen.region_revokes > 0 && w.seen.device_memory_again > 0);

    // And the region goes with its last capability, frames first.
    assert_eq!(w.apply(&Op::Delete(dev, 100)), Ok(true));
    assert!(w.devices.is_empty());
    assert!(!w.headers.contains_key(&(OBJS as u16 - 3)));
    let _ = second;
}
