//! A read-only view of the model's state, field by field, for the
//! lockstep run (`columen-lockstep`), which compares the kernel's memory
//! with it after every call. Nothing here changes the state, and nothing
//! in the model reads these types.

use crate::state::{Cap, Error, Kind, Mapping, ObjId, SlotRef, State, PARK};

/// What the model records of one object, as far as the kernel keeps the
/// same in an object's header.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ObjView {
    /// `None` for a free entry of the object table.
    pub kind: Option<Kind>,
    /// Where the object's memory starts.
    pub base: u64,
    /// Its size as a power of two.
    pub bits: u8,
    /// The untyped object it was made from.
    pub parent: Option<ObjId>,
    /// Capabilities that name it.
    pub caps: u32,
    /// Untyped: live objects made from it.
    pub children: u32,
    /// Untyped: units handed out from its start.
    pub watermark: u64,
    /// Untyped only: how far up from its start the memory is zero.
    pub clean: u64,
    /// Untyped: units taken from its end for headers.
    pub headers: u64,
    /// Capabilities to it with a revoke in progress.
    pub revokes: u32,
    /// Being destroyed.
    pub dying: bool,
    /// Being destroyed: the next slot to look at.
    pub scan: u16,
    /// Root of a destruction: the slot of its zombie.
    pub zombie_slot: Option<SlotRef>,
    /// Root of a destruction: the first and last member.
    pub head: Option<ObjId>,
    /// See `head`.
    pub tail: Option<ObjId>,
    /// Member of a destruction: the next member.
    pub next: Option<ObjId>,
    /// Root of a destruction: the member that holds the root's zombie.
    pub husk: Option<ObjId>,
    /// Husk: emptied, waiting for its root.
    pub parked: bool,
    /// When it was made.
    pub born: u64,
    /// Zeroed when it was made.
    pub zeroed: bool,
    /// Device memory.
    pub device: bool,
    /// Frame: a page the kernel publishes.
    pub published: bool,
    /// Frame: sealed.
    pub sealed: bool,
    /// Frame: writable mappings into address spaces, writable mappings
    /// into DMA domains, executable mappings.
    pub cpu_writers: u32,
    /// See `cpu_writers`.
    pub dma_writers: u32,
    /// See `cpu_writers`.
    pub executors: u32,
    /// Thread: its SchedContext. SchedContext: its thread.
    pub sched: Option<ObjId>,
    /// Thread: resumed and not suspended since.
    pub started: bool,
    /// SchedContext: it has time in it.
    pub budget: bool,
    /// Thread: the slot of its revoke in progress.
    pub revoking: Option<SlotRef>,
    /// Records of the joined model that name it and so hold it.
    pub held: u32,
    /// Page table: whether it has the kernel's half of a top table.
    pub kernel_half: bool,
    /// Address space: the frame registered as its trap page, with that
    /// frame's birth stamp, and whether trap dispatch is on.
    pub trap: Option<(ObjId, u64, bool)>,
}

/// What the model records of one capability slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SlotView {
    /// The capability, a zombie included.
    pub cap: Option<Cap>,
    /// First and last capability derived from this one.
    pub first_child: Option<SlotRef>,
    /// See `first_child`.
    pub last_child: Option<SlotRef>,
    /// The next sibling, or the parent if `next_is_parent`.
    pub next: Option<SlotRef>,
    /// See `next`.
    pub next_is_parent: bool,
    /// The previous sibling, or the parent if `prev_is_parent`.
    pub prev: Option<SlotRef>,
    /// See `prev`.
    pub prev_is_parent: bool,
    /// Bound on the number of capabilities above this one.
    pub depth: u16,
    /// A revoke of this slot is in progress.
    pub revoking: bool,
    /// The capability is a zombie.
    pub zombie: bool,
    /// When the capability was made.
    pub born: u64,
    /// When the revoke in progress began.
    pub mark: u64,
    /// Frame capability: the mapping made through it.
    pub mapping: Option<Mapping>,
    /// The birth stamps that mapping records: of the address space and
    /// of the table.
    pub mapping_born: Option<(u64, u64)>,
    /// For a ticket or bound grant: the frame capability it runs.
    pub runs: Option<SlotRef>,
    /// The thread whose revoke is in progress here.
    pub revoker: Option<ObjId>,
}

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// The index that names an object's park slot in a [`SlotRef`].
    pub const PARK_INDEX: u16 = PARK;

    /// The model's record of object `id`.
    ///
    /// # Errors
    /// `Internal` if `id` is outside the object table.
    pub fn obj_view(&self, id: ObjId) -> Result<ObjView, Error> {
        let o = self.obj(id)?;
        Ok(ObjView {
            kind: o.kind,
            base: o.base,
            bits: o.bits,
            parent: o.parent,
            caps: o.caps,
            children: o.children,
            watermark: o.watermark,
            clean: o.clean,
            headers: o.headers,
            revokes: o.revokes,
            dying: o.dying,
            scan: o.scan,
            zombie_slot: o.zombie_slot,
            head: o.head,
            tail: o.tail,
            next: o.next,
            husk: o.husk,
            parked: o.parked,
            born: o.born,
            zeroed: o.zeroed,
            device: o.device,
            published: o.published,
            sealed: o.sealed,
            cpu_writers: o.cpu_writers,
            dma_writers: o.dma_writers,
            executors: o.executors,
            sched: o.sched.map(|(other, _)| other),
            started: o.started,
            budget: o.budget,
            revoking: o.revoking,
            held: o.held,
            kernel_half: o.kernel_half,
            trap: o.trap,
        })
    }

    /// The model's record of slot `r`, which may be a park slot.
    ///
    /// # Errors
    /// `Internal` if `r` names no slot of the table.
    pub fn slot_view(&self, r: SlotRef) -> Result<SlotView, Error> {
        let s = self.slot(r)?;
        Ok(SlotView {
            cap: s.cap,
            first_child: s.first_child,
            last_child: s.last_child,
            next: s.next,
            next_is_parent: s.next_is_parent,
            prev: s.prev,
            prev_is_parent: s.prev_is_parent,
            depth: s.depth,
            revoking: s.revoking,
            zombie: s.zombie,
            born: s.born,
            mark: s.mark,
            mapping: s.mapping,
            mapping_born: s.mapping.map(|m| (m.space_born, m.table_born)),
            runs: s.runs,
            revoker: s.revoker.map(|(thread, _)| thread),
        })
    }

    /// The model's clock: the stamp the next capability or object gets.
    pub fn clock(&self) -> u64 {
        self.clock
    }
}
