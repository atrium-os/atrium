//! Types and storage of the model.

/// Size of a CNode object, as a power of two of abstract memory units.
pub const CNODE_BITS: u8 = 6;
/// Size of an Endpoint object, as a power of two: room for a slot of
/// its own, where its zombie is set aside (`tree.rs`, `park`), and for
/// the two ends of its queue. The kernel's endpoint is this size.
pub const ENDPOINT_BITS: u8 = 8;
/// Size of a Notification object, as a power of two.
pub const NOTIFICATION_BITS: u8 = 4;
/// Size of a Frame object, as a power of two.
pub const FRAME_BITS: u8 = 12;
/// The largest frame, and the most memory one `retype` call may turn
/// into objects: one large page, 2 MiB. Everything `retype` makes is
/// zeroed in that call, an exec mapping needs the instruction cache
/// cleaned over the frame, and a mapping writes one page-table entry per
/// 4 KiB or one for the whole large page; this bound keeps each of them
/// one bounded step (review findings C17-1, C17-5, C17-6).
pub const MAX_FRAME_BITS: u8 = 21;
/// The most levels of page tables below an address space or DMA domain
/// (four on x86-64 and arm64 with 48-bit addresses). A per-architecture
/// constant, like the frame sizes.
pub const MAX_TABLE_LEVELS: u8 = 4;
/// The most tables above a table: one fewer than the levels. The two
/// are changed together (review finding C52-2).
pub(crate) const ABOVE: usize = 3;
const _: () = assert!(ABOVE + 1 == 4 && MAX_TABLE_LEVELS == 4);
/// Size of an AddressSpace object, as a power of two. (Its top table
/// is a PageTable object, installed like any other.)
pub const ADDRESS_SPACE_BITS: u8 = 12;
/// Size of a PageTable object, as a power of two: two pages. The first
/// is the table the processor or the IOMMU reads; the second is the
/// kernel's, one word per entry, and says which table object is
/// installed there (design decision C-D4, `docs/spec/columen-core.md`).
pub const PAGE_TABLE_BITS: u8 = 13;
/// Size of a DmaDomain object (its root table), as a power of two.
pub const DMA_DOMAIN_BITS: u8 = 12;
/// Size of an ExecGrant object, as a power of two.
pub const EXEC_GRANT_BITS: u8 = 4;
/// log2 of the size of a thread: registers and floating-point state,
/// two pages.
pub const THREAD_BITS: u8 = 13;
/// An interrupt handler is 512 bytes: the kernel's own slot and its
/// two, as a thread has them.
pub const IRQ_HANDLER_BITS: u8 = 9;
/// log2 of the size of a SchedContext.
pub const SCHED_CONTEXT_BITS: u8 = 7;
/// Size of a Reply object, as a power of two.
pub const REPLY_BITS: u8 = 6;
/// Smallest untyped object that can be made by `retype`.
pub const MIN_UNTYPED_BITS: u8 = 4;
/// Size of an object's header, as a power of two: 64 bytes. The kernel
/// keeps what it knows of an object (kind, size, counts, birth stamp) in
/// a header beside the object, since a frame's memory is all the user's
/// and a page table's all the processor's. `Retype` takes the header
/// from the same untyped object as the object itself, from its far end
/// (`docs/spec/columen-core.md`, decision C-D1).
pub const HEADER_BITS: u8 = 6;

/// The most bytes one `Retype` zeroes with the lock held: a call that
/// needs more answers `Preempted` and is made again (kernel spec §3.4a).
pub const ZERO_STEP: u64 = 1 << 16;
/// Largest untyped object the model represents.
pub const MAX_UNTYPED_BITS: u8 = 40;
/// Most derivation steps between a capability and the one at the top of
/// its tree. A revoke deletes leaves first and finds the next leaf by
/// walking down from the revoked capability, so this bounds the length of
/// that walk, and with it the time of one step.
pub const MAX_DEPTH: u16 = 64;
/// Most objects one `retype` may create.
pub const MAX_RETYPE: usize = 8;

/// Index of an object in the model's object table.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct ObjId(pub u16);

/// The index that names an object's park slot. Larger than any CNode,
/// so no address a caller can give reaches it.
pub(crate) const PARK: u16 = u16::MAX;

/// A capability slot: a CNode and an index into it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct SlotRef {
    /// The CNode object that holds the slot.
    pub cnode: ObjId,
    /// Index of the slot inside that CNode.
    pub index: u16,
}

/// Kinds of object in this model.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Kind {
    /// A range of memory objects can be made from.
    Untyped,
    /// A table of capability slots.
    CNode,
    /// A rendezvous point for messages (a leaf here).
    Endpoint,
    /// A word of event bits (a leaf here).
    Notification,
    /// A page of memory.
    Frame,
    /// What a thread's memory accesses go through: frames are mapped into
    /// it, through the page table installed in it.
    AddressSpace,
    /// What one device's memory accesses go through (an IOMMU context).
    DmaDomain,
    /// One page of translation tables below the root of an address space
    /// or a DMA domain. The kernel has no memory of its own for these:
    /// each is made by `retype`, so it is zeroed and paid for by its
    /// owner. It is never a frame: nothing maps it, seals it or endorses
    /// it, or its holder could write its own translations (review finding
    /// C18-1). It is installed in one place at a time (`map_table`): in
    /// an address space or DMA domain, as its top table, or in such a top
    /// table, one level down. Its entries are mappings and, in a top
    /// table, lower tables. The model has two levels and no addresses: an
    /// address is the table its entry falls in, and "the table for this
    /// address is missing" is "nothing is installed there".
    PageTable,
    /// The right to map frames executable. A control object: made by the
    /// kernel at boot, never from untyped memory.
    ExecGrant,
    /// The right to make DMA domains. A control object, like `ExecGrant`.
    IommuControl,
    /// Something that runs: registers, an address space, at most one
    /// SchedContext, at most one revoke in progress. Made stopped.
    Thread,
    /// The right to run on a processor. Made from untyped memory with no
    /// time in it: only the holder of the `SchedControl` gives it any.
    SchedContext,
    /// The right to make interrupt handlers. A control object, like
    /// `ExecGrant` (review finding C14-1).
    IrqControl,
    /// The machine's I/O ports. A control object, like `ExecGrant`; the
    /// badge of a capability to it is a range of them (`ports.rs`).
    IoPorts,
    /// One interrupt of one group of devices, delivered to a
    /// notification. Made only by `IrqControl.IssueHandler`, from the
    /// caller's memory.
    IrqHandler,
    /// The right to hand out processor time. A control object, like
    /// `ExecGrant`: if memory could be made into time, every cell that
    /// holds memory could take the processor from every other.
    SchedControl,
    /// The right to answer one call. Made by a server from its own
    /// memory and named in its receive; holds the caller from the
    /// moment its message is delivered until it is answered.
    Reply,
    /// The functions of a machine that cannot be told apart by where
    /// their transfers come from: one group, attached to one DMA domain
    /// at most, and blocked while attached to none. A control object:
    /// made by the kernel at boot, one for each group it found, never
    /// from untyped memory, or whoever holds memory could name any
    /// device (the pattern of review finding C14-1).
    Device,
}

impl Kind {
    /// Size of a fixed-size object, or `None` for `Untyped`, whose size is
    /// chosen at `retype`. For a frame this is the smallest size; `retype`
    /// also makes larger ones, up to [`MAX_FRAME_BITS`].
    pub const fn fixed_bits(self) -> Option<u8> {
        match self {
            Kind::Untyped => None,
            Kind::CNode => Some(CNODE_BITS),
            Kind::Endpoint => Some(ENDPOINT_BITS),
            Kind::Notification => Some(NOTIFICATION_BITS),
            Kind::Frame => Some(FRAME_BITS),
            Kind::AddressSpace => Some(ADDRESS_SPACE_BITS),
            Kind::DmaDomain => Some(DMA_DOMAIN_BITS),
            Kind::PageTable => Some(PAGE_TABLE_BITS),
            Kind::ExecGrant
            | Kind::IommuControl
            | Kind::SchedControl
            | Kind::Device
            | Kind::IrqControl
            | Kind::IoPorts => Some(EXEC_GRANT_BITS),
            Kind::IrqHandler => Some(IRQ_HANDLER_BITS),
            Kind::Thread => Some(THREAD_BITS),
            Kind::SchedContext => Some(SCHED_CONTEXT_BITS),
            Kind::Reply => Some(REPLY_BITS),
        }
    }

    /// Whether the kernel makes objects of this kind only at boot. If any
    /// holder of untyped memory could make one, the authority it stands
    /// for would be everyone's (review finding C4-1).
    pub const fn is_control(self) -> bool {
        matches!(
            self,
            Kind::ExecGrant
                | Kind::IommuControl
                | Kind::SchedControl
                | Kind::Device
                | Kind::IrqControl
                | Kind::IoPorts
        )
    }

    /// Whether capabilities to this kind may carry a badge.
    pub const fn badgeable(self) -> bool {
        matches!(self, Kind::Endpoint | Kind::Notification | Kind::IoPorts)
    }
}

/// A set of rights. Copies can only remove rights.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Rights(u8);

impl Rights {
    /// No rights.
    pub const NONE: Rights = Rights(0);
    /// May read or receive.
    pub const READ: Rights = Rights(1);
    /// May write, send or retype.
    pub const WRITE: Rights = Rights(2);
    /// May pass capabilities through the object.
    pub const GRANT: Rights = Rights(4);
    /// The owner's right. May revoke what was derived from the capability,
    /// and, for untyped memory, make objects from it. A revoke stops all
    /// derivation from the object while it runs, so this is also the right
    /// to do that to the other holders. `mint` never passes it on.
    pub const REVOKE: Rights = Rights(8);
    /// Every right.
    pub const ALL: Rights = Rights(15);
    /// Every right except [`Rights::REVOKE`]: what to hand to another party.
    pub const SHARED: Rights = Rights(7);

    /// Rights from raw bits; bits outside [`Rights::ALL`] are dropped.
    pub const fn from_bits(bits: u8) -> Rights {
        Rights(bits & Rights::ALL.0)
    }
    /// The raw bits.
    pub const fn bits(self) -> u8 {
        self.0
    }
    /// The rights present in both sets.
    pub const fn intersect(self, other: Rights) -> Rights {
        Rights(self.0 & other.0)
    }
    /// The rights present in either set.
    pub const fn union(self, other: Rights) -> Rights {
        Rights(self.0 | other.0)
    }
    /// The rights in `self` that are not in `other`.
    pub const fn without(self, other: Rights) -> Rights {
        Rights(self.0 & !other.0)
    }
    /// Whether every right in `self` is also in `other`.
    pub const fn subset_of(self, other: Rights) -> bool {
        self.0 & !other.0 == 0
    }
    /// Whether every right in `other` is in `self`.
    pub const fn contains(self, other: Rights) -> bool {
        other.subset_of(self)
    }
}

/// A capability: which object, what may be done with it, and its badge.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Cap {
    /// The object named.
    pub obj: ObjId,
    /// The object's kind, repeated here as the kernel's capability does.
    pub kind: Kind,
    /// What the holder may do.
    pub rights: Rights,
    /// 0 for an unbadged capability; set once by `mint`.
    pub badge: u64,
    /// ExecGrant capabilities only: the one address space this capability
    /// is good for, with that object's birth stamp. Set when the
    /// capability is made by `bind_grant` and inherited by every copy; it
    /// is a property of the capability, so binding one never changes what
    /// another holder's capability allows (review finding C4-2).
    pub bound: Option<(ObjId, u64)>,
    /// ExecGrant capabilities only: the one sealed frame this capability
    /// vouches for, with that object's birth stamp. Such a capability is
    /// an *exec ticket*: made by `endorse` as a child of the verifier's
    /// grant, inherited by every copy, and gone when the grant is revoked
    /// (review finding C6-1). Never together with `bound`.
    pub ticket: Option<(ObjId, u64)>,
}

/// How a frame is mapped.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Access {
    /// Readable only.
    Read,
    /// Readable and writable.
    Write,
    /// Readable and executable.
    Exec,
}

/// A mapping of a frame, recorded in the capability it was made through.
/// One capability makes at most one mapping, so removing the capability
/// removes the mapping without any search.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Mapping {
    /// The address space or DMA domain mapped into.
    pub space: ObjId,
    /// That object's birth stamp. The mapping is live only while the table
    /// entry still holds the object with this stamp.
    pub(crate) space_born: u64,
    /// The access given.
    pub access: Access,
    /// Whether `space` is a DMA domain.
    pub dma: bool,
    /// The page table that holds the entry, with that object's birth
    /// stamp. Removing the mapping looks at this object and at nothing
    /// else: if it is gone, or was made anew from the same memory, only
    /// the record is cleared (kernel spec §3.6, review findings C19-2 and
    /// C19-5).
    pub table: ObjId,
    pub(crate) table_born: u64,
    /// The memory type of the entry: uncached for a device frame, the
    /// ordinary cached type for everything else. The kernel sets it from
    /// the frame and takes no argument for it: a cached alias of a
    /// device's registers can end in a machine check (review finding
    /// C30-3).
    pub uncached: bool,
    /// Executable mappings only: the slot of the ticket or bound grant
    /// that allowed it. That capability records this slot in turn, so
    /// that removing it removes the mapping (review finding C7-1).
    pub via: Option<SlotRef>,
}

/// Why an operation was refused. A refused operation changes nothing.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Error {
    /// The slot reference does not name a slot of a live CNode.
    InvalidSlot,
    /// The source slot holds no capability.
    EmptySlot,
    /// The destination slot already holds a capability.
    OccupiedSlot,
    /// The capability is of the wrong kind for the operation.
    WrongKind,
    /// The capability lacks a right the operation needs.
    NoRights,
    /// The untyped object has too little room left.
    NoMemory,
    /// The model's object table is full (a limit of the model, not the kernel).
    NoObjects,
    /// A size, count or badge argument is out of range.
    BadArgument,
    /// The capability is already badged, or its kind cannot be badged.
    NotBadgeable,
    /// A revoke is in progress on a capability to the object, or to an
    /// untyped object it was made from; nothing can be derived until it ends.
    RevokeInProgress,
    /// The capability already records a mapping; unmap it first.
    AlreadyMapped,
    /// The capability records no mapping.
    NotMapped,
    /// The object already has what the call would give it, for good:
    /// an address space its page of trap stubs.
    AlreadyBound,
    /// The frame is sealed: it can never be mapped writable again.
    Sealed,
    /// The frame is not sealed, and the operation needs it to be.
    NotSealed,
    /// The frame is mapped in a way that rules the request out: writable
    /// somewhere when asked to seal it or map it executable, or executable
    /// somewhere when asked to map it writable.
    MappingConflict,
    /// The address space or DMA domain has no page table where the
    /// mapping would go. `map` never makes one: install one with
    /// `map_table` and call again.
    NotConfigured,
    /// The page table still holds entries: unmap what is in it first.
    NotEmpty,
    /// The new capability would be more than [`MAX_DEPTH`] derivations
    /// from the top of its tree. Derivations whose capabilities have since
    /// been deleted still count; `move` does not add one.
    TooDeep,
    /// The receiver of a message does not accept a capability in it.
    NotAccepted,
    /// `Send` found no receiver waiting.
    NotReady,
    /// The wait's deadline passed before what it waited for came.
    TimedOut,
    /// The other side of a call or receive is gone: the endpoint or the
    /// Reply object was destroyed.
    PeerGone,
    /// The Reply object already holds a thread, or holds no caller.
    ReplyUsed,
    /// The wait was ended by suspending the thread.
    Cancelled,
    /// What stands between a device and the other devices is not as
    /// it was at boot.
    PathChanged,
    /// The core has no interrupt vector left to give.
    NoVector,
    /// The model found its own state inconsistent. Never returned when the
    /// invariants hold; the proofs exist to show this cannot be reached.
    Internal,
}

/// Outcome of an operation that did not fail.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Progress {
    /// The operation completed.
    Done,
    /// The step budget ran out. The state is consistent; call the same
    /// operation again to continue.
    Preempted,
}

/// Why an internal step sequence stopped early.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Halt {
    Preempted,
    Fault(Error),
}

impl From<Error> for Halt {
    fn from(e: Error) -> Halt {
        Halt::Fault(e)
    }
}

/// A count of steps an operation may still take.
pub(crate) struct Budget(u32);

impl Budget {
    pub(crate) fn new(steps: u32) -> Budget {
        Budget(steps)
    }
    /// Spend one step, or stop if none is left.
    pub(crate) fn tick(&mut self) -> Result<(), Halt> {
        match self.0.checked_sub(1) {
            Some(left) => {
                self.0 = left;
                Ok(())
            }
            None => Err(Halt::Preempted),
        }
    }
}

/// One entry of the object table.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct Obj {
    /// `None` when the entry is free.
    pub(crate) kind: Option<Kind>,
    /// Start of the object's memory.
    pub(crate) base: u64,
    /// Size of the object's memory, as a power of two.
    pub(crate) bits: u8,
    /// The untyped object this one was made from; `None` for boot objects.
    pub(crate) parent: Option<ObjId>,
    /// Number of capability slots that name this object.
    pub(crate) caps: u32,
    /// Untyped only: live objects made from it.
    pub(crate) children: u32,
    /// Untyped only: bytes handed out, measured from `base`.
    pub(crate) watermark: u64,
    /// Untyped only: every byte from the watermark up to here, measured
    /// from `base`, is zero. Never below the watermark; always 0 for
    /// device memory, which the kernel does not write. It belongs to
    /// the object, not to whoever asked for the zeroing.
    pub(crate) clean: u64,
    /// Untyped only: the units taken from the object's far end for the
    /// headers of what was made from it. They come back with the rest,
    /// when the last child is gone. Always 0 for device memory, where a
    /// header would be a write to the device.
    pub(crate) headers: u64,
    /// Frame, page table, address space and DMA domain: invalidation
    /// records that name the object and have not
    /// been answered by every core (and the IOMMU). While it is not zero
    /// some party may still reach the frame through a translation the
    /// kernel has taken out of the tables, so the object stays, and its
    /// memory with it, even when no capability names it any more. Always
    /// zero in the capability model on its own; the joined model counts.
    pub(crate) held: u32,
    /// Page table only: the address space or DMA domain it is installed
    /// in, with that object's birth stamp.
    pub(crate) installed: Option<(ObjId, u64)>,
    /// Page table: whether it has the kernel's half, the entries every
    /// top table of an address space has so that a core that walks
    /// from it reaches the kernel. Given when it becomes such a top
    /// table; kept when it comes out, since a core that has not
    /// answered yet may still walk from it; taken away when it next
    /// goes in anywhere else (review finding C-H-1).
    pub(crate) kernel_half: bool,
    /// Address space only: its page of trap stubs, once registered: the
    /// frame with its birth stamp, and whether a trap from elsewhere is
    /// sent to an entry in the page (trap dispatch) or is a fault.
    /// Never changed or cleared while the object lives (kernel spec
    /// §5.2; the address the page keeps is the kernel's matter, since
    /// the model has no addresses).
    pub(crate) trap: Option<(ObjId, u64, bool)>,
    /// Page table only: mappings recorded as entries of this table. A
    /// table that is not installed can still hold entries (its space was
    /// destroyed); it is installed again only when they are gone.
    pub(crate) entries: u32,
    /// Page table only: the tables installed in this one, a level down.
    pub(crate) tables: u32,
    /// Address space or DMA domain only: the page table installed in it,
    /// with that object's birth stamp.
    pub(crate) table: Option<(ObjId, u64)>,
    /// Number of slots naming this object whose revoke is in progress.
    /// While it is non-zero nothing can be derived from the object or from
    /// anything made from its memory.
    pub(crate) revokes: u32,
    /// CNode only: being destroyed. Its slots can no longer be named.
    pub(crate) dying: bool,
    /// Dying CNode: next slot to clear.
    pub(crate) scan: u16,
    /// Dying CNode that still has a capability: the slot holding it (a
    /// zombie). Such an object is the *root* of one destruction; whoever
    /// deletes or revokes through that slot does the work. `None` for a
    /// dying CNode that was found inside another dying CNode and joined
    /// that destruction as a *member*.
    pub(crate) zombie_slot: Option<SlotRef>,
    /// Root: first and last member still to be destroyed.
    pub(crate) head: Option<ObjId>,
    pub(crate) tail: Option<ObjId>,
    /// Member: the next member.
    pub(crate) next: Option<ObjId>,
    /// Root: the member CNode that holds the root's own zombie slot. It is
    /// emptied like any member but released only together with the root.
    pub(crate) husk: Option<ObjId>,
    /// Husk: emptied and taken off its root's list, waiting for the root.
    pub(crate) parked: bool,
    /// When the object was made (ghost clock). Tells a mapping record that
    /// its address space is gone even if the table entry was reused.
    pub(crate) born: u64,
    /// Frame: sealed. Permanent for the life of the object.
    pub(crate) sealed: bool,
    /// Frame: capabilities recording a writable mapping into an address
    /// space, a writable mapping into a DMA domain, and an executable
    /// mapping. These three counters are what the rules are checked
    /// against, in constant time; no walk over the capabilities is needed.
    pub(crate) cpu_writers: u32,
    pub(crate) dma_writers: u32,
    pub(crate) executors: u32,
    /// Frame, ghost: counts the stores made to it, and the count when it
    /// was sealed and when it was last made executable.
    pub(crate) version: u64,
    pub(crate) sealed_version: u64,
    pub(crate) exec_version: u64,
    /// Untyped and frame only: device memory. Set by the kernel at boot
    /// on the untyped objects that cover devices, and inherited by all
    /// that is made from them, which is frames and smaller untyped
    /// objects and nothing else (review finding C15-1).
    pub(crate) device: bool,
    /// Frame only: a page the kernel publishes (the rate page, kernel
    /// design §8.1; review finding C-T-10). Made at boot from the
    /// kernel's own memory and from no untyped object; the kernel
    /// alone writes it, and a capability to it maps it to be read and
    /// in no other way.
    pub(crate) published: bool,
    /// Ghost: the object's memory was zeroed when the object was made.
    /// Untyped memory is not zeroed, what is made from it is; so nothing
    /// a previous user of the memory left can be read through a new
    /// object (review finding C17-1).
    pub(crate) zeroed: bool,
    /// Untyped, ghost: a capability to it that had capabilities derived
    /// from it was dropped by a destruction from other memory, which
    /// handed them to the capability above (spec §3.3). Objects made
    /// from this memory may since hang below a capability to memory
    /// further up instead of one to this object. Cleared when the last
    /// object made from it is gone. The kernel does not need it; the
    /// invariant checker does, to tell that case from a broken tree.
    pub(crate) adrift: bool,
    /// Thread: its SchedContext. SchedContext: its thread. Each names the
    /// other, and both ends are cleared together.
    pub(crate) sched: Option<(ObjId, u64)>,
    /// Thread: resumed and not suspended since.
    pub(crate) started: bool,
    /// Thread: how many faults it has had that were reported or stopped
    /// it (kernel spec §4.3a).
    pub(crate) faults: u32,
    /// Its last receive was answered at once by the bits of its
    /// bound notification: the next takes a caller that waits first
    /// (kernel spec §6.3a, review finding C-N-3).
    pub(crate) heard: bool,
    /// Thread: how the answer of its last `ReplyRecv` went, told with
    /// the next answer delivered to it; `Whole` is nothing to tell
    /// (review findings C-IPC-5, C-IPC-8).
    pub(crate) untold: crate::wait::Answered,
    /// SchedContext: the `SchedControl` has put time in it.
    pub(crate) budget: bool,
    /// SchedContext: the core its time is on. The thread bound to it
    /// joins that core's queue of ready threads ([`State::make_ready`]).
    pub(crate) core: u8,
    /// Thread: the queue of ready threads it is in, by its core, and
    /// its turn there (smaller is earlier).
    pub(crate) queued: Option<(u8, u64)>,
    /// Thread: its level, which queue of its core it joins, and its
    /// most, the highest level its authority gives. SchedContext: the
    /// two that go to the thread with it (kernel spec §8.3).
    pub(crate) level: u8,
    pub(crate) most: u8,
    /// Thread: when something last happened that can make it able to
    /// run (a wait ended, resumed, time given, bound to time, taken
    /// off a core). Threads that join a queue at the end of one call
    /// join in this order.
    pub(crate) woken: u64,
    /// Thread: since when it can run and no core runs it: the time
    /// at the end of the call that made it so.
    pub(crate) ready_at: Option<u64>,
    /// Thread: the slot of its revoke in progress.
    pub(crate) revoking: Option<SlotRef>,
    /// Thread: what it is blocked in.
    pub(crate) wait: Option<crate::wait::Wait>,
    /// Thread: how its last wait ended.
    pub(crate) answer: Option<Result<u64, Error>>,
    /// Thread: the deadline of the wait it is in, if that has one,
    /// and the wait's number among all waits with a deadline
    /// (smaller began earlier). `None` whenever it does not wait.
    pub(crate) until: Option<(u64, u64)>,
    /// Thread: the core whose timer its deadline is on when it is
    /// bound to no SchedContext: the core of the last one it had.
    pub(crate) timed: u8,
    /// Of a SchedContext with time: its budget and its period, in
    /// counts (kernel spec §8.2). `None` for time without an end,
    /// which is never counted.
    pub(crate) slice: Option<(u64, u64)>,
    /// Of a SchedContext with a budget: how much of it is left. At
    /// nought the context is out of time, and `until` says when it
    /// is filled again.
    pub(crate) left: u64,
    /// Of a SchedContext with a budget: the budget the period that
    /// runs counts by. The words may have been changed since: a
    /// larger budget counts from the next period on, a smaller one at
    /// once (review finding C-B-10).
    pub(crate) whole: u64,
    /// What threads ran on it past the end of its budget, as far as
    /// it has not come off a later one.
    pub(crate) owes: u64,
    /// Of a SchedContext with a budget: the count at which the
    /// period ends that its thread is running in or last ran in.
    /// `None` when the next period starts as the thread next runs.
    pub(crate) period: Option<u64>,
    /// And then: the count at which the last one ended, before which
    /// the next one does not start (0 where there was none).
    pub(crate) ended: u64,
    /// How many counts threads have run on it since it was made, and
    /// how many times nothing was left of its budget.
    pub(crate) ran: u64,
    /// The counts run past its budgets that nobody owes.
    pub(crate) forgiven: u64,
    pub(crate) emptied: u64,
    /// SchedContext: how many turns of its level whoever has it has yet
    /// to give up, for budgets that ended while it was lent. Thread, as a caller that
    /// waits with the time it lent: how many that time will owe when
    /// it comes back.
    pub(crate) turns_owed: u8,
    /// Thread: the SchedContext a call was cut from that this server
    /// goes on with on its reserve, which owes what that costs
    /// (kernel spec §6.2e).
    pub(crate) cut_for: Option<(ObjId, u64)>,
    /// SchedContext: how much more reserves may charge it for calls
    /// cut from it, in parts of its budget ([`crate::clock`]).
    pub(crate) cut_left: u16,
    /// SchedContext: the number the holder of the SchedControl gave it
    /// (kernel spec §4.3c).
    pub(crate) number: u64,
    /// Thread: who called it, by the badge of the message it took last,
    /// and for whom; nought once it waits to receive the next.
    pub(crate) whom: (u64, u64),
    /// Thread: when the Reply object was made that it took that message
    /// with, and one, if there is an answer to give; all ones once it
    /// was given.
    pub(crate) took: u64,
    /// Reply: the thread it holds and when that was made: a receiver
    /// waiting with it, or a caller to be answered. Notification: the
    /// one thread waiting there.
    pub(crate) holds: Option<(ObjId, u64)>,
    /// SchedContext: the Reply object through which it reached the
    /// thread that has it. Reply: the SchedContext lent through it
    /// (kernel spec §6.2).
    pub(crate) lent: Option<(ObjId, u64)>,
    /// Reply: what the SchedContext lent through it named before.
    pub(crate) outer: Option<(ObjId, u64)>,
    /// Reply: how many callers it has come to hold, and how many of
    /// them were answered (kernel spec §6.2c).
    pub(crate) met: u64,
    pub(crate) answered: u64,
    /// Reply, while it holds a caller: the thread that took that
    /// caller in its receive, and when that thread was made (kernel
    /// spec §6.2d).
    pub(crate) taker: Option<(ObjId, u64)>,
    /// Frame: how many times the kernel has counted up the hint word
    /// of the message buffer this frame is (kernel spec §6.2d).
    pub(crate) hinted: u64,
    /// SchedContext: through how many Reply objects it is lent.
    pub(crate) depth: u8,
    /// A thread: the SchedContext that is its reserve. A
    /// SchedContext: the thread whose reserve it is (kernel spec
    /// §6.2b).
    pub(crate) reserve: Option<(ObjId, u64)>,
    /// SchedContext: the other of the pair it is in (kernel spec
    /// §8.4), whether it is the first of the two, and whether it
    /// rests while the other is current.
    pub(crate) second: Option<(ObjId, u64)>,
    pub(crate) is_first: bool,
    pub(crate) rests: bool,
    /// Notification: the bits signalled and not yet taken.
    pub(crate) signalled: u64,
    /// Device: the DMA domain it is attached to and when that was made.
    pub(crate) attached: Option<(ObjId, u64)>,
    /// DMA domain: how many devices are attached to it.
    pub(crate) devices: u32,
    /// IRQHandler: the interrupt it is bound to, for as long as it
    /// holds its copy of the device's capability.
    pub(crate) irq: Option<crate::irq::Irq>,
    /// IRQHandler: an arrival set the notification and the driver has
    /// not acknowledged since.
    pub(crate) pending: bool,
    /// IRQHandler: how many arrivals found `pending` set.
    pub(crate) arrivals: u8,
    /// IRQHandler: so many arrivals went unanswered that its entry
    /// was switched off, until the next acknowledgement.
    pub(crate) stormed: bool,
}

impl Obj {
    pub(crate) const FREE: Obj = Obj {
        kind: None,
        base: 0,
        bits: 0,
        parent: None,
        caps: 0,
        children: 0,
        watermark: 0,
        clean: 0,
        headers: 0,
        held: 0,
        installed: None,
        kernel_half: false,
        trap: None,
        entries: 0,
        tables: 0,
        table: None,
        revokes: 0,
        dying: false,
        scan: 0,
        zombie_slot: None,
        head: None,
        tail: None,
        next: None,
        husk: None,
        parked: false,
        born: 0,
        sealed: false,
        cpu_writers: 0,
        dma_writers: 0,
        executors: 0,
        version: 0,
        sealed_version: 0,
        exec_version: 0,
        device: false,
        published: false,
        zeroed: false,
        adrift: false,
        sched: None,
        started: false,
        faults: 0,
        heard: false,
        untold: crate::wait::Answered::Whole,
        budget: false,
        core: 0,
        queued: None,
        level: 0,
        most: 0,
        woken: 0,
        ready_at: None,
        revoking: None,
        wait: None,
        answer: None,
        until: None,
        timed: 0,
        slice: None,
        left: 0,
        whole: 0,
        owes: 0,
        period: None,
        ended: 0,
        ran: 0,
        forgiven: 0,
        emptied: 0,
        turns_owed: 0,
        cut_for: None,
        cut_left: 0,
        number: 0,
        whom: (0, 0),
        took: 0,
        holds: None,
        lent: None,
        outer: None,
        met: 0,
        answered: 0,
        taker: None,
        hinted: 0,
        depth: 0,
        reserve: None,
        second: None,
        is_first: false,
        rests: false,
        signalled: 0,
        attached: None,
        devices: 0,
        irq: None,
        pending: false,
        arrivals: 0,
        stormed: false,
    };
}

/// One capability slot with its links in the derivation tree.
///
/// `prev` is the previous sibling, or the parent when `prev_is_parent` is
/// set (the slot is then its parent's first child). `next` is the next
/// sibling, or the parent when `next_is_parent` is set (the slot is then
/// its parent's last child). A slot whose sibling list ends without
/// reaching a parent has none. Only the two ends of a list of children
/// know the parent, so moving a slot, and handing all of a slot's children
/// to its parent, each touch a constant number of slots.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct Slot {
    pub(crate) cap: Option<Cap>,
    pub(crate) first_child: Option<SlotRef>,
    pub(crate) last_child: Option<SlotRef>,
    pub(crate) next: Option<SlotRef>,
    pub(crate) next_is_parent: bool,
    pub(crate) prev: Option<SlotRef>,
    pub(crate) prev_is_parent: bool,
    /// Frame capability: the mapping made through it, if any.
    pub(crate) mapping: Option<Mapping>,
    /// ExecGrant capabilities only: the slot of the frame capability whose
    /// executable mapping this capability allowed. One mapping at a time
    /// per ticket or bound grant; copy it to map more.
    pub(crate) runs: Option<SlotRef>,
    /// An upper bound on the number of capabilities above this one in the
    /// tree: one more than its source's when it was made. It is not lowered
    /// when capabilities in between are deleted, which keeps every step
    /// constant-time; a child's is always greater than its parent's.
    pub(crate) depth: u16,
    /// A revoke of this slot has started and not finished.
    pub(crate) revoking: bool,
    /// The capability was the last one to a CNode, which is now being
    /// destroyed. The slot stays occupied, as a leaf of the tree, until the
    /// destruction is finished; the capability can no longer be used.
    pub(crate) zombie: bool,
    /// Ghost state for the completeness invariant: when the capability was
    /// put here by `retype`, `copy` or `mint` (a `move` keeps it), and when
    /// the revoke in progress began. The kernel does not need these.
    pub(crate) born: u64,
    pub(crate) mark: u64,
    /// The thread whose revoke in progress this is, if a thread began it.
    pub(crate) revoker: Option<(ObjId, u64)>,
}

impl Slot {
    pub(crate) const EMPTY: Slot = Slot {
        cap: None,
        first_child: None,
        last_child: None,
        next: None,
        next_is_parent: false,
        prev: None,
        prev_is_parent: false,
        mapping: None,
        runs: None,
        depth: 0,
        revoking: false,
        zombie: false,
        born: 0,
        mark: 0,
        revoker: None,
    };
}

/// The whole capability space: `OBJS` object-table entries, each of which
/// has room for a CNode of `CN` slots.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct State<const OBJS: usize, const CN: usize> {
    pub(crate) objs: [Obj; OBJS],
    pub(crate) slots: [[Slot; CN]; OBJS],
    /// One hidden slot for each object, its park slot, named by the
    /// index [`PARK`]. No address reaches it. It holds only the zombie
    /// of its own object, put there when a destruction from other
    /// memory would otherwise have had to finish this one (review
    /// finding C50-5). In the kernel it is the first slot of a CNode,
    /// which nobody can name, and a slot in the header of an endpoint
    /// or a thread.
    pub(crate) parks: [Slot; OBJS],
    /// Ghost clock for `Slot::born` and `Slot::mark`.
    pub(crate) clock: u64,
    /// The size of a CNode's memory as a power of two: [`CNODE_BITS`]
    /// unless the state was booted with [`State::boot_sized`], which the
    /// lockstep run uses to give the model the kernel's sizes.
    pub(crate) cnode_bits: u8,
    /// The most bytes one `retype_step` zeroes ([`ZERO_STEP`] unless a
    /// test asks for less).
    pub(crate) zero_step: u64,
    /// How many groups of devices the machine has: a `Device` is
    /// issued for a group below this number, and for no other.
    pub(crate) groups: u16,
    /// How many lines each of the first groups has.
    pub(crate) lines: [u8; crate::irq::LINED],
    /// The groups whose path is not as it was at boot, a bit each: a
    /// fact of the machine and not of the kernel, which reads it at
    /// `attach` and at no other time.
    pub(crate) moved: [u64; 4],
    /// How many interrupt vectors each core has for handlers.
    pub(crate) vectors: u8,
    /// For each core, the vector looked at first when the next is
    /// given out: they go round, so one given back is the last to be
    /// given again.
    pub(crate) vector_turn: [u8; crate::irq::MOST_CORES],
    /// How many cores there are for a handler's interrupts to arrive
    /// on.
    pub(crate) handler_cores: u8,
    /// The next turn to give out in a queue of ready threads.
    pub(crate) turn: u64,
    /// Whether the queues of ready threads are kept
    /// ([`State::with_ready_queues`]). Off, nothing of them is
    /// written, and states of worlds that never ask for them do not
    /// differ by them.
    pub(crate) queues: bool,
    /// How many threads one look at a queue passes over
    /// ([`State::pass_over`]).
    pub(crate) passes: usize,
    /// The count of the time counter ([`State::advance`]).
    pub(crate) time: u64,
    /// The next number to give a wait with a deadline.
    pub(crate) timed_waits: u64,
    /// The most counts one run past a budget is owed
    /// ([`State::owe_at_most`]), and the counts nobody owes.
    pub(crate) most_owed: u64,
    pub(crate) forgiven: u64,
}

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// The root CNode made at boot. It holds a capability to itself in
    /// [`State::ROOT_CNODE_SLOT`] and the boot untyped in
    /// [`State::BOOT_UNTYPED_SLOT`].
    pub const ROOT_CNODE: ObjId = ObjId(0);
    /// The untyped object made at boot.
    pub const BOOT_UNTYPED: ObjId = ObjId(1);
    /// Where the root CNode's capability to itself lives.
    pub const ROOT_CNODE_SLOT: SlotRef = SlotRef {
        cnode: ObjId(0),
        index: 0,
    };
    /// Where the boot untyped capability lives.
    pub const BOOT_UNTYPED_SLOT: SlotRef = SlotRef {
        cnode: ObjId(0),
        index: 1,
    };

    /// The same state with `bytes` as the most one `retype_step` zeroes,
    /// for a test that wants the steps of a small object.
    ///
    /// # Errors
    /// `BadArgument` for 0, with which no call would end.
    pub fn with_zero_step(mut self, bytes: u64) -> Result<Self, Error> {
        if bytes == 0 {
            return Err(Error::BadArgument);
        }
        self.zero_step = bytes;
        Ok(self)
    }

    /// [`State::boot`] with CNodes of `2^cnode_bits` units of memory
    /// each, the root CNode included. No rule of the model depends on
    /// the size; it decides only how much memory a CNode takes, so that
    /// the model can be run beside the kernel, whose CNode is as large
    /// as its slots.
    ///
    /// # Errors
    /// As `boot`, and `BadArgument` for a size no `retype` could make.
    pub fn boot_sized(untyped_bits: u8, cnode_bits: u8) -> Result<Self, Error> {
        if !(MIN_UNTYPED_BITS..=MAX_FRAME_BITS).contains(&cnode_bits) {
            return Err(Error::BadArgument);
        }
        let mut s = Self::boot(untyped_bits)?;
        s.cnode_bits = cnode_bits;
        s.obj_mut(Self::ROOT_CNODE)?.bits = cnode_bits;
        Ok(s)
    }

    /// The state after boot: a root CNode and one untyped object of
    /// `2^untyped_bits` units.
    ///
    /// # Errors
    /// `BadArgument` if the table sizes or `untyped_bits` are out of range.
    pub fn boot(untyped_bits: u8) -> Result<Self, Error> {
        if OBJS < 2
            || CN < 2
            || OBJS > usize::from(u16::MAX)
            || CN > usize::from(u16::MAX)
            || !(MIN_UNTYPED_BITS..=MAX_UNTYPED_BITS).contains(&untyped_bits)
        {
            return Err(Error::BadArgument);
        }
        let mut s = State {
            objs: [Obj::FREE; OBJS],
            slots: [[Slot::EMPTY; CN]; OBJS],
            parks: [Slot::EMPTY; OBJS],
            clock: 1,
            cnode_bits: CNODE_BITS,
            zero_step: ZERO_STEP,
            groups: 0,
            lines: [0; crate::irq::LINED],
            moved: [0; 4],
            vectors: crate::irq::VECTORS,
            vector_turn: [0; crate::irq::MOST_CORES],
            handler_cores: crate::irq::MOST_CORES_U8,
            turn: 0,
            queues: false,
            passes: crate::ready::MOST_PASSED,
            time: 0,
            timed_waits: 0,
            most_owed: u64::MAX,
            forgiven: 0,
        };
        *s.obj_mut(Self::ROOT_CNODE)? = Obj {
            kind: Some(Kind::CNode),
            base: 0,
            bits: CNODE_BITS,
            caps: 1,
            zeroed: true,
            ..Obj::FREE
        };
        *s.obj_mut(Self::BOOT_UNTYPED)? = Obj {
            kind: Some(Kind::Untyped),
            // Placed far from the root CNode so the two never overlap.
            base: 1u64 << 48,
            bits: untyped_bits,
            caps: 1,
            ..Obj::FREE
        };
        s.slot_mut(Self::ROOT_CNODE_SLOT)?.cap = Some(Cap {
            obj: Self::ROOT_CNODE,
            kind: Kind::CNode,
            rights: Rights::ALL,
            badge: 0,
            bound: None,
            ticket: None,
        });
        s.slot_mut(Self::BOOT_UNTYPED_SLOT)?.cap = Some(Cap {
            obj: Self::BOOT_UNTYPED,
            kind: Kind::Untyped,
            rights: Rights::ALL,
            badge: 0,
            bound: None,
            ticket: None,
        });
        Ok(s)
    }

    /// The slot of the root CNode where [`State::boot_full`] puts the
    /// ExecGrant capability: its last slot.
    pub fn exec_grant_slot() -> SlotRef {
        SlotRef {
            cnode: Self::ROOT_CNODE,
            index: u16::try_from(CN.saturating_sub(1)).unwrap_or(u16::MAX),
        }
    }

    /// The slot of the root CNode where [`State::boot_full`] puts the
    /// IommuControl capability: its last slot but one.
    pub fn iommu_control_slot() -> SlotRef {
        SlotRef {
            cnode: Self::ROOT_CNODE,
            index: u16::try_from(CN.saturating_sub(2)).unwrap_or(u16::MAX),
        }
    }

    /// The slot of the root CNode where [`State::boot_with_device`] puts
    /// the capability to the device untyped object: its last slot but two.
    pub fn device_untyped_slot() -> SlotRef {
        SlotRef {
            cnode: Self::ROOT_CNODE,
            index: u16::try_from(CN.saturating_sub(3)).unwrap_or(u16::MAX),
        }
    }

    /// The slot of the root CNode where [`State::boot_with_sched`] puts the
    /// SchedControl capability: its last slot but three.
    pub fn sched_control_slot() -> SlotRef {
        SlotRef {
            cnode: Self::ROOT_CNODE,
            index: u16::try_from(CN.saturating_sub(4)).unwrap_or(u16::MAX),
        }
    }

    /// Like [`State::boot_full`], and the root task also receives the
    /// SchedControl: the one object through which processor time is
    /// handed out. Made here and nowhere else.
    ///
    /// # Errors
    /// `BadArgument` as for `boot_full`, or if the tables have fewer than
    /// six objects or slots.
    pub fn boot_with_sched(untyped_bits: u8) -> Result<Self, Error> {
        Self::boot_full(untyped_bits)?.with_sched()
    }

    /// [`State::boot_with_sched`] with CNodes of `2^cnode_bits` units,
    /// as [`State::boot_sized`].
    ///
    /// # Errors
    /// As both.
    pub fn boot_with_sched_sized(untyped_bits: u8, cnode_bits: u8) -> Result<Self, Error> {
        Self::boot_full_sized(untyped_bits, cnode_bits)?.with_sched()
    }

    fn with_sched(self) -> Result<Self, Error> {
        if OBJS < 6 || CN < 6 {
            return Err(Error::BadArgument);
        }
        let mut s = self;
        let id = u16::try_from(OBJS.saturating_sub(4)).map_err(|_| Error::BadArgument)?;
        *s.obj_mut(ObjId(id))? = Obj {
            kind: Some(Kind::SchedControl),
            base: 1u64 << 52,
            bits: EXEC_GRANT_BITS,
            caps: 1,
            zeroed: true,
            ..Obj::FREE
        };
        s.slot_mut(Self::sched_control_slot())?.cap = Some(Cap {
            obj: ObjId(id),
            kind: Kind::SchedControl,
            rights: Rights::ALL,
            badge: 0,
            bound: None,
            ticket: None,
        });
        Ok(s)
    }

    /// Like [`State::boot_full`], and the root task also receives one
    /// untyped object of `2^device_bits` units that covers device memory.
    /// Which memory is a device's is decided here, at boot, and nowhere
    /// else; the ranges the kernel drives itself are in no untyped object
    /// at all.
    ///
    /// # Errors
    /// `BadArgument` as for `boot_full`, or if the tables have fewer than
    /// five objects or slots, or `device_bits` is out of range.
    pub fn boot_with_device(untyped_bits: u8, device_bits: u8) -> Result<Self, Error> {
        Self::boot_full(untyped_bits)?.with_device(device_bits)
    }

    /// Give a freshly booted state the device untyped object of
    /// [`State::boot_with_device`] as well, whatever else it was booted
    /// with.
    ///
    /// # Errors
    /// `BadArgument` as [`State::boot_with_device`].
    pub fn with_device(self, device_bits: u8) -> Result<Self, Error> {
        self.with_devices(&[device_bits])
    }

    /// The slot of the root CNode where [`State::with_devices`] puts the
    /// capability to the untyped object of range `n` of device memory:
    /// [`State::device_untyped_slot`] for the first, and for the others
    /// downwards from the slot before the SchedControl's.
    pub fn device_untyped_slot_of(n: usize) -> SlotRef {
        match n {
            0 => Self::device_untyped_slot(),
            n => SlotRef {
                cnode: Self::ROOT_CNODE,
                index: u16::try_from(CN.saturating_sub(4).saturating_sub(n)).unwrap_or(u16::MAX),
            },
        }
    }

    /// Give a freshly booted state device memory in several ranges, as
    /// a machine has it: one untyped object for each, of `2^bits`
    /// units, apart from each other and from everything else.
    ///
    /// # Errors
    /// `BadArgument` if the tables are too small for the ranges, or a
    /// size is out of range.
    pub fn with_devices(self, bits: &[u8]) -> Result<Self, Error> {
        let mut s = self;
        for (n, device_bits) in bits.iter().copied().enumerate() {
            let room = n.saturating_add(5);
            if OBJS < room
                || CN < room
                || !(MIN_UNTYPED_BITS..=MAX_UNTYPED_BITS).contains(&device_bits)
            {
                return Err(Error::BadArgument);
            }
            let back = if n == 0 { 3 } else { n.saturating_add(4) };
            let id = u16::try_from(OBJS.saturating_sub(back)).map_err(|_| Error::BadArgument)?;
            let slot = Self::device_untyped_slot_of(n);
            if s.obj(ObjId(id))?.kind.is_some() || s.slot(slot)?.cap.is_some() {
                return Err(Error::BadArgument);
            }
            let offset = u64::try_from(n)
                .ok()
                .and_then(|n| n.checked_shl(40))
                .ok_or(Error::BadArgument)?;
            *s.obj_mut(ObjId(id))? = Obj {
                kind: Some(Kind::Untyped),
                base: (1u64 << 51) | offset,
                bits: device_bits,
                caps: 1,
                device: true,
                ..Obj::FREE
            };
            s.slot_mut(slot)?.cap = Some(Cap {
                obj: ObjId(id),
                kind: Kind::Untyped,
                rights: Rights::ALL,
                badge: 0,
                bound: None,
                ticket: None,
            });
        }
        Ok(s)
    }

    /// The slot of the root CNode where [`State::with_memory`] puts the
    /// capability to the untyped object of further range `n` of
    /// memory: upwards from the slot after the boot untyped's.
    pub fn memory_untyped_slot_of(n: usize) -> SlotRef {
        SlotRef {
            cnode: Self::ROOT_CNODE,
            index: u16::try_from(n.saturating_add(2)).unwrap_or(u16::MAX),
        }
    }

    /// Give a freshly booted state more memory to make the system
    /// from, in further ranges as a machine has them: one untyped
    /// object for each, of `2^bits` units, like the boot untyped and
    /// apart from it, from each other and from everything else. Call
    /// it after [`State::with_devices`]: the ranges take the lowest
    /// free objects, and the slots below those given out from the end.
    ///
    /// # Errors
    /// `BadArgument` if the tables are too small for the ranges, or a
    /// size is out of range.
    pub fn with_memory(self, bits: &[u8]) -> Result<Self, Error> {
        let mut s = self;
        for (n, memory_bits) in bits.iter().copied().enumerate() {
            let slot = Self::memory_untyped_slot_of(n);
            let id = (2..OBJS)
                .find(|i| s.objs.get(*i).is_some_and(|o| o.kind.is_none()))
                .and_then(|i| u16::try_from(i).ok())
                .ok_or(Error::BadArgument)?;
            if !(MIN_UNTYPED_BITS..=MAX_UNTYPED_BITS).contains(&memory_bits)
                || usize::from(slot.index) >= CN.saturating_sub(4)
                || s.slot(slot)?.cap.is_some()
            {
                return Err(Error::BadArgument);
            }
            let offset = u64::try_from(n)
                .ok()
                .and_then(|n| n.checked_shl(42))
                .ok_or(Error::BadArgument)?;
            *s.obj_mut(ObjId(id))? = Obj {
                kind: Some(Kind::Untyped),
                // Beyond everything else made at boot.
                base: (1u64 << 53) | offset,
                bits: memory_bits,
                caps: 1,
                ..Obj::FREE
            };
            s.slot_mut(slot)?.cap = Some(Cap {
                obj: ObjId(id),
                kind: Kind::Untyped,
                rights: Rights::ALL,
                badge: 0,
                bound: None,
                ticket: None,
            });
        }
        Ok(s)
    }

    /// Like [`State::boot`], and the root task also receives the control
    /// capabilities: the ExecGrant and the IommuControl. These objects are
    /// made here and nowhere else.
    ///
    /// # Errors
    /// `BadArgument` as for `boot`, or if the tables have fewer than four
    /// objects or slots.
    pub fn boot_full(untyped_bits: u8) -> Result<Self, Error> {
        Self::boot(untyped_bits)?.with_controls()
    }

    /// [`State::boot_full`] with CNodes of `2^cnode_bits` units, as
    /// [`State::boot_sized`].
    ///
    /// # Errors
    /// As both.
    pub fn boot_full_sized(untyped_bits: u8, cnode_bits: u8) -> Result<Self, Error> {
        Self::boot_sized(untyped_bits, cnode_bits)?.with_controls()
    }

    fn with_controls(self) -> Result<Self, Error> {
        if OBJS < 4 || CN < 4 {
            return Err(Error::BadArgument);
        }
        let mut s = self;
        let last = u16::try_from(OBJS.saturating_sub(1)).map_err(|_| Error::BadArgument)?;
        let controls = [
            (
                ObjId(last),
                Kind::ExecGrant,
                1u64 << 49,
                Self::exec_grant_slot(),
            ),
            (
                ObjId(last.saturating_sub(1)),
                Kind::IommuControl,
                1u64 << 50,
                Self::iommu_control_slot(),
            ),
        ];
        for (id, kind, base, slot) in controls {
            *s.obj_mut(id)? = Obj {
                kind: Some(kind),
                base,
                bits: EXEC_GRANT_BITS,
                caps: 1,
                zeroed: true,
                ..Obj::FREE
            };
            s.slot_mut(slot)?.cap = Some(Cap {
                obj: id,
                kind,
                rights: Rights::ALL,
                badge: 0,
                bound: None,
                ticket: None,
            });
        }
        Ok(s)
    }

    pub(crate) fn obj(&self, id: ObjId) -> Result<&Obj, Error> {
        self.objs.get(usize::from(id.0)).ok_or(Error::Internal)
    }

    pub(crate) fn obj_mut(&mut self, id: ObjId) -> Result<&mut Obj, Error> {
        self.objs.get_mut(usize::from(id.0)).ok_or(Error::Internal)
    }

    pub(crate) fn slot(&self, r: SlotRef) -> Result<&Slot, Error> {
        if r.index == PARK {
            return self
                .parks
                .get(usize::from(r.cnode.0))
                .ok_or(Error::Internal);
        }
        self.slots
            .get(usize::from(r.cnode.0))
            .and_then(|row| row.get(usize::from(r.index)))
            .ok_or(Error::Internal)
    }

    pub(crate) fn slot_mut(&mut self, r: SlotRef) -> Result<&mut Slot, Error> {
        if r.index == PARK {
            return self
                .parks
                .get_mut(usize::from(r.cnode.0))
                .ok_or(Error::Internal);
        }
        self.slots
            .get_mut(usize::from(r.cnode.0))
            .and_then(|row| row.get_mut(usize::from(r.index)))
            .ok_or(Error::Internal)
    }

    /// Check that `r` names a slot a caller could reach: inside a CNode that
    /// is alive and not being destroyed.
    pub(crate) fn validate(&self, r: SlotRef) -> Result<(), Error> {
        let o = self
            .objs
            .get(usize::from(r.cnode.0))
            .ok_or(Error::InvalidSlot)?;
        if o.kind != Some(Kind::CNode) || o.dying || usize::from(r.index) >= CN {
            return Err(Error::InvalidSlot);
        }
        Ok(())
    }

    /// Like [`State::validate`], but also accepts a zombie slot inside a
    /// dying CNode, so that an interrupted `delete` can be called again.
    /// (In the kernel the caller of a restarted call still holds its way to
    /// the slot; the model names slots directly, so it has to allow this.)
    pub(crate) fn validate_resume(&self, r: SlotRef) -> Result<(), Error> {
        let o = self
            .objs
            .get(usize::from(r.cnode.0))
            .ok_or(Error::InvalidSlot)?;
        if o.kind != Some(Kind::CNode) || usize::from(r.index) >= CN {
            return Err(Error::InvalidSlot);
        }
        if o.dying && !self.slot(r)?.zombie {
            return Err(Error::InvalidSlot);
        }
        Ok(())
    }

    /// Advance the ghost clock and return its previous value.
    pub(crate) fn stamp(&mut self) -> Result<u64, Error> {
        let now = self.clock;
        self.clock = now.checked_add(1).ok_or(Error::Internal)?;
        Ok(now)
    }

    /// Whether derivation from `id` is stopped: a revoke is in progress on a
    /// capability to it, or to an untyped object it was made from. The walk
    /// follows the chain of untyped parents, whose length is bounded because
    /// each is strictly larger than the last.
    pub(crate) fn blocked(&self, id: ObjId) -> Result<bool, Error> {
        let mut at = id;
        for _ in 0..=usize::from(MAX_UNTYPED_BITS) {
            let o = self.obj(at)?;
            if o.revokes > 0 {
                return Ok(true);
            }
            match o.parent {
                Some(p) => at = p,
                None => return Ok(false),
            }
        }
        Err(Error::Internal)
    }

    /// Whether the slot holds a capability to an object from which nothing
    /// can be derived at the moment, because a revoke is in progress on it
    /// or on an untyped object it was made from.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`.
    pub fn is_blocked(&self, r: SlotRef) -> Result<bool, Error> {
        let cap = self.cap(r)?.ok_or(Error::EmptySlot)?;
        self.blocked(cap.obj)
    }

    /// The usable capability in a slot, if any. A zombie (a capability to a
    /// CNode that is being destroyed) is reported as absent.
    ///
    /// # Errors
    /// `InvalidSlot` if `r` does not name a slot of a live CNode.
    pub fn cap(&self, r: SlotRef) -> Result<Option<Cap>, Error> {
        self.validate(r)?;
        let s = self.slot(r)?;
        Ok(if s.zombie { None } else { s.cap })
    }

    /// Whether the slot holds a zombie: the last capability to a CNode whose
    /// destruction has started and not finished.
    ///
    /// # Errors
    /// `InvalidSlot` if `r` does not name a slot of a CNode.
    pub fn is_zombie(&self, r: SlotRef) -> Result<bool, Error> {
        self.validate_resume(r)?;
        Ok(self.slot(r)?.zombie)
    }

    /// Whether the slot physically holds a capability, usable or not: also
    /// true for a zombie and for a slot of a CNode that is being destroyed.
    /// For checkers; no caller of the kernel can ask this.
    pub fn holds(&self, r: SlotRef) -> bool {
        self.slot(r).is_ok_and(|s| s.cap.is_some())
    }

    /// The mapping recorded in a frame capability, if any.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`.
    pub fn mapping(&self, r: SlotRef) -> Result<Option<Mapping>, Error> {
        self.cap(r)?.ok_or(Error::EmptySlot)?;
        Ok(self.slot(r)?.mapping)
    }

    /// The mapping recorded in a slot and the frame it maps, whether or
    /// not the capability can still be named (it cannot in a CNode that is
    /// being destroyed, and the mapping is there all the same). For
    /// checkers; no caller of the kernel can ask this.
    pub fn recorded_mapping(&self, r: SlotRef) -> Option<(Mapping, ObjId)> {
        let s = self.slot(r).ok()?;
        Some((s.mapping?, s.cap?.obj))
    }

    /// Whether the object is device memory: an untyped object that covers
    /// a device, or a frame made from one.
    pub fn is_device(&self, id: ObjId) -> bool {
        self.objs
            .get(usize::from(id.0))
            .is_some_and(|o| o.kind.is_some() && o.device)
    }

    /// Whether the object is a sealed frame.
    pub fn is_sealed(&self, id: ObjId) -> bool {
        self.objs
            .get(usize::from(id.0))
            .is_some_and(|o| o.kind == Some(Kind::Frame) && o.sealed)
    }

    /// Ghost: how many stores have been made to a frame. `None` if the
    /// object is not a frame.
    pub fn frame_version(&self, id: ObjId) -> Option<u64> {
        self.objs
            .get(usize::from(id.0))
            .filter(|o| o.kind == Some(Kind::Frame))
            .map(|o| o.version)
    }

    /// How many writers a frame counts that are not devices: mappings
    /// to write, and threads whose message buffer it is. For checkers.
    #[must_use]
    pub fn frame_writers(&self, id: ObjId) -> Option<u32> {
        self.objs
            .get(usize::from(id.0))
            .filter(|o| o.kind == Some(Kind::Frame))
            .map(|o| o.cpu_writers)
    }

    /// Whether a mapping record still leads anywhere: the address space or
    /// DMA domain it names still exists, and the page table that holds the
    /// entry is still the one installed there.
    pub(crate) fn mapping_live(&self, m: &Mapping) -> bool {
        self.table_root(m.table, m.table_born)
            .is_some_and(|(space, _)| space == (m.space, m.space_born))
    }

    /// The tables above a page table, nearest first, as each one's record
    /// of where it is installed says, whatever has become of them: the
    /// walk stops at the first record that leads to no table any more,
    /// and that record is the last one given.
    pub(crate) fn tables_above(&self, table: ObjId, born: u64) -> [Option<(ObjId, u64)>; ABOVE] {
        let mut out = [None; ABOVE];
        let mut at = (table, born);
        for place in &mut out {
            let Some(o) = self
                .objs
                .get(usize::from(at.0 .0))
                .filter(|o| o.kind == Some(Kind::PageTable) && o.born == at.1)
            else {
                break;
            };
            let Some(up) = o.installed else { break };
            let is_table = self
                .objs
                .get(usize::from(up.0 .0))
                .is_none_or(|p| p.kind == Some(Kind::PageTable) || p.born != up.1);
            if !is_table {
                break;
            }
            *place = Some(up);
            at = up;
        }
        out
    }

    /// The address space or DMA domain a walk reaches the page table
    /// from, and how many levels down the table is (1 for a top table):
    /// every table on the way up still has a capability and is the
    /// object the record below it names, and the space names the top
    /// one back. At most [`MAX_TABLE_LEVELS`] steps.
    pub(crate) fn table_root(&self, table: ObjId, born: u64) -> Option<((ObjId, u64), u8)> {
        let mut at = (table, born);
        let mut depth = 1u8;
        for _ in 0..MAX_TABLE_LEVELS {
            let o = self
                .objs
                .get(usize::from(at.0 .0))
                .filter(|o| o.kind == Some(Kind::PageTable) && o.born == at.1 && o.caps != 0)?;
            let up = o.installed?;
            let p = self
                .objs
                .get(usize::from(up.0 .0))
                .filter(|p| p.kind.is_some() && p.born == up.1)?;
            if matches!(p.kind, Some(Kind::AddressSpace | Kind::DmaDomain)) {
                return (p.table == Some(at)).then_some((up, depth));
            }
            at = up;
            depth = depth.checked_add(1)?;
        }
        None
    }

    /// What a page table's record of where it is installed leads to, if
    /// that still exists as the object it was: `(object, whether a walk
    /// can still come through it)`. A lower table keeps its record when
    /// the table above it is destroyed, so that destroying a table never
    /// has to visit what is in it; the record then leads to an object
    /// that is gone, or that is only kept until every core has forgotten
    /// it, and counts as no place at all.
    pub(crate) fn table_place(&self, table: ObjId) -> Option<(ObjId, bool)> {
        let o = self.objs.get(usize::from(table.0))?;
        let (p, born) = o.installed.filter(|_| o.kind == Some(Kind::PageTable))?;
        let above = self
            .objs
            .get(usize::from(p.0))
            .filter(|a| a.kind.is_some() && a.born == born)?;
        Some((p, above.caps != 0))
    }

    /// Where a page table is installed: an address space, a DMA domain or
    /// another page table. `None` if it is not a table or is installed
    /// nowhere. For checkers.
    #[must_use]
    pub fn table_parent(&self, table: ObjId) -> Option<ObjId> {
        self.table_place(table)
            .and_then(|(p, there)| there.then_some(p))
    }

    /// How many tables are installed in a page table. For checkers.
    #[must_use]
    pub fn table_children(&self, table: ObjId) -> Option<u32> {
        let o = self.objs.get(usize::from(table.0))?;
        (o.kind == Some(Kind::PageTable)).then_some(o.tables)
    }

    /// The page table installed in an address space or DMA domain, if the
    /// object is one and has one.
    pub fn table_of(&self, space: ObjId) -> Option<ObjId> {
        let o = self.objs.get(usize::from(space.0))?;
        o.table.map(|(t, _)| t)
    }

    /// How many entries a page table holds. `None` if the object is not a
    /// page table.
    pub fn table_entries(&self, table: ObjId) -> Option<u32> {
        let o = self.objs.get(usize::from(table.0))?;
        (o.kind == Some(Kind::PageTable)).then_some(o.entries)
    }

    /// The kind of a live object, or `None` if the table entry is free or
    /// out of range.
    pub fn object_kind(&self, id: ObjId) -> Option<Kind> {
        self.objs.get(usize::from(id.0)).and_then(|o| o.kind)
    }

    /// Whether no object is being destroyed anywhere.
    pub fn is_quiescent(&self) -> bool {
        self.objs.iter().all(|o| !o.dying)
    }

    /// Whether the slot holds a capability whose revoke has started and not
    /// finished.
    ///
    /// # Errors
    /// `InvalidSlot` if `r` does not name a slot of a live CNode.
    pub fn is_revoking(&self, r: SlotRef) -> Result<bool, Error> {
        self.validate(r)?;
        Ok(self.slot(r)?.revoking)
    }

    /// The capability physically in a slot, usable or not: also a zombie
    /// and a capability in a CNode that is being destroyed. For checkers;
    /// no caller of the kernel can ask this.
    #[must_use]
    pub fn held_cap(&self, r: SlotRef) -> Option<Cap> {
        self.slot(r).ok().and_then(|s| s.cap)
    }

    /// Whether what is left of the object has been set aside in its own
    /// park slot: its destruction waits for a revoke of the memory it
    /// was made from. For checkers.
    #[must_use]
    pub fn is_set_aside(&self, id: ObjId) -> bool {
        self.obj(id)
            .is_ok_and(|o| o.dying && o.zombie_slot.is_some_and(|z| z.index == PARK))
    }

    /// How many capabilities name the object. For checkers.
    #[must_use]
    pub fn caps_to(&self, id: ObjId) -> u32 {
        self.obj(id).map_or(0, |o| o.caps)
    }

    /// The slots of a CNode that its destruction, begun or not, has still
    /// to look at: those from its scan position to its end. For checkers.
    #[must_use]
    pub fn slots_to_scan(&self, cnode: ObjId) -> usize {
        self.obj(cnode).map_or(0, |o| {
            // A thread is destroyed the same way, with its own few.
            let all = if o.kind == Some(Kind::Thread) {
                usize::from(crate::threads::THREAD_SLOTS)
            } else {
                CN
            };
            all.saturating_sub(usize::from(o.scan))
        })
    }

    /// Whether the slot holds a capability that has at least one child in
    /// the derivation tree.
    ///
    /// # Errors
    /// `InvalidSlot` if `r` does not name a slot of a live CNode.
    pub fn has_children(&self, r: SlotRef) -> Result<bool, Error> {
        self.validate(r)?;
        Ok(self.slot(r)?.first_child.is_some())
    }
}
