//! The capability model run by several cores (kernel spec §5.5 with
//! §3.3 and §3.6): the join of [`State`] and the rules that
//! [`Machine`](crate::Machine) enumerates.
//!
//! [`State`] treats the removal of a mapping as instant, and an object as
//! gone the moment its last capability is. With more than one core
//! neither is true: a core may hold the translation of a removed mapping
//! until it has been told to forget it. Here every operation of the
//! capability model is a kernel call made by a core, and each core has a
//! TLB. The rules are the ones of §5.5, applied to the real operations:
//!
//! - **A call that removes mappings does its work on the capabilities in
//!   the same locked section**, takes the mappings out of the tables,
//!   leaves a record naming them for the other cores, and waits for the
//!   answers. The capabilities are gone at once, so nobody can map
//!   through them again while the caller waits: a revoke cannot be made
//!   to go round for ever by a cell that maps again each time (review
//!   finding C23-1).
//! - **A frame named by a record is held.** Its object, and so its
//!   memory, stays until the record is retired, even when no capability
//!   names it any more. So memory is never handed out again while a core
//!   or a device can still reach it.
//! - **A record names a bounded number of mappings.** A call that would
//!   remove more stops after the step that fills its record, returns
//!   "preempted" after the wait, and is made again.
//! - **`Seal` and a writable or executable `Map` return "busy" while a
//!   record names a mapping of the frame that would have ruled them
//!   out.**
//! - **Destroying an address space or a DMA domain is one record for the
//!   whole of it.** A mapping into a destroyed one that is removed while
//!   that record is unanswered is named again in the remover's own
//!   record, like a live mapping, and its frame is held. The remover is
//!   never told to come back later.
//! - **The IOMMU is a party.** A record that names a device mapping, or
//!   a destroyed DMA domain, also waits for the IOMMU to answer.
//! - **A destroyed address space is held too.** Its root table is part
//!   of the object, and a core that has not answered may still be
//!   walking from it; a DMA domain likewise for the IOMMU. The object,
//!   with no capability left, stays until the record is retired, so its
//!   memory is not made into something a cell can write.
//! - **A pointer to a page table is a translation too** (§5.5 rule 8).
//!   Each core, and the IOMMU, remembers the table it last walked
//!   through. Taking a table out of its address space, by
//!   `PageTable.Unmap` or by deleting its last capability, is one record
//!   for the whole address space, whether or not the table was empty.
//!   The table object is held until the record is retired: its memory is
//!   not made into anything else, and it is not installed anywhere
//!   (`MapTable` returns "busy"), while a core may still walk through
//!   it. What was mapped beneath a deleted table is removed like a live
//!   mapping while that record is unanswered (review findings C19-1,
//!   C20-1 and C25-1).
//! - **A lower table cut loose is held by the record that cut it loose,
//!   and only when asked.** The record of a top table's removal does not
//!   name the tables below; they are not visited. While that record is
//!   unanswered a core may still remember a pointer to one of them. So
//!   such a table is installed nowhere ("busy"), and if its last
//!   capability goes, the capability is gone at once and the call that
//!   removed it names the table in its own record, like a mapping that
//!   already leads nowhere: the table is held until every party has
//!   answered that record, and an answer forgets every pointer to a
//!   table named (review finding C37-3; no core writes another core's
//!   record).
//! - **A thread that another core is running is stopped the same way.**
//!   A call that leaves it unable to run where it runs (suspended,
//!   destroyed, without time, out of its address space) names it in the
//!   caller's record and returns when that core has stopped running it.
//!   The thread object is held meanwhile: the core saves the registers
//!   there. A thread so stopped makes no call of its own before its core
//!   has answered. A core also keeps the floating-point registers of the
//!   last thread it ran: a thread destroyed under them is named and held
//!   the same way, and is not started elsewhere until they are saved
//!   (reviews of change sets 29, 40 and 41).
//! - **A core walks from the root it loaded.** What a core runs has a
//!   root: the top table of the thread's address space when the core
//!   picked the thread. Taking that table out names the threads other
//!   cores run there; a core that answers a record naming the address
//!   space or the table stops running the thread, and a dispatch needs
//!   a top table and reads it then. So no core goes on walking from a
//!   table that has been let go (review finding C-K2a-1).
//!
//! - **A thread that blocks leaves its core in the same locked
//!   section.** `Call` and `Recv` are calls of the thread the core
//!   runs. A thread that waits cannot run, so the core runs nothing
//!   when the call returns; no other core has to be told, because no
//!   other core runs it. Its floating-point registers stay loaded
//!   there, and the thread, once woken, is started on another core only
//!   after they are saved. Waking is a change of the thread object
//!   under the lock and involves no core: the thread runs again when a
//!   scheduler picks it. A capability moved in a message arrives
//!   unmapped, so a meeting can be a removal with a record like any
//!   other: the call that made the meeting waits for the answers. A
//!   thread destroyed in steps (spec §3.3) that another core still runs
//!   is named and held like any stopped thread, whichever core finishes
//!   the destruction; its memory goes when the last record lets go.
//!
//! One locked section is one step here. How the lock is taken and how a
//! core waits is [`Machine`](crate::Machine)'s subject and is not
//! repeated. Also left out: addresses (each mapping is told from the
//! others by the capability it was made through; an address is the table
//! an entry falls in, at two levels). A core of which the model does not
//! say what it runs may load any live mapping; one that runs a thread
//! reaches that thread's address space only.

use crate::ipc::{Accept, Give};
use crate::irq::MOST_CORES;
use crate::state::{Access, Error, Kind, ObjId, Progress, Rights, SlotRef, State, ABOVE};
use crate::wait::Answered;
use crate::{Reach, SlotAddr};

/// Translations a core can hold.
const TLB: usize = 2;
/// Translations a core can hold. For checkers.
pub const TLB_SIZE: usize = TLB;
/// A record is full when it names this many things: mappings removed,
/// page tables taken out, address spaces and DMA domains. A call with
/// more to remove stops after the step that fills its record, waits,
/// and is made again.
const FULL: usize = 2;
/// The most one step of a call, or a call that is not made in steps,
/// adds to its record: a message gives away three mapped capabilities.
const STEP_MOST: usize = 3;
/// What a record has room for, so that the step that fills it fits.
const ROOM: usize = FULL + STEP_MOST - 1;
/// How many things a record names when it is full: mappings removed,
/// page tables taken out, address spaces and DMA domains. For checkers.
pub const RECORD_FULL: usize = FULL;
/// What a record has room for: the step that fills it may add more.
pub const RECORD_ROOM: usize = ROOM;
/// The most steps of a `Delete`, `Revoke`, `SetRoot` or
/// `SetFaultEndpoint` that the model follows one by one. A call with a larger budget that has not ended
/// by then is more than the model says anything about (`Internal`):
/// taking the rest as one step would run past the step that fills the
/// record, where the kernel stops.
const MAX_SEARCH: u32 = 4096;

/// A translation: a frame reachable in an address space with an access.
/// The birth stamps tell an object from a later one in the same place.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Translation {
    /// The frame object.
    pub frame: ObjId,
    frame_born: u64,
    /// The address space.
    pub space: ObjId,
    space_born: u64,
    /// The access.
    pub access: Access,
    /// Whether this is a device's translation, in a DMA domain.
    pub dma: bool,
    /// The memory type the entry gives: uncached, for device memory.
    pub uncached: bool,
    /// The birth stamp of the capability the mapping was made through.
    /// It stands for the address: two mappings of one frame in one
    /// address space are two translations (review finding C23-2).
    made: u64,
    /// The page table the entry was read from, with its birth stamp.
    table: ObjId,
    table_born: u64,
    /// The tables above that one when the entry was read, nearest
    /// first, if it was a lower table: a walk to the entry came through
    /// each (review finding C38-2).
    above: [Option<(ObjId, u64)>; ABOVE],
}

impl Translation {
    /// The page table the entry was read from. For checkers.
    #[must_use]
    pub const fn table(&self) -> ObjId {
        self.table
    }
}

/// A table pointer a core or the IOMMU remembers: this table is where
/// the translations of that address space are.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Walk {
    space: ObjId,
    space_born: u64,
    table: ObjId,
    table_born: u64,
}

/// What a core is running: a thread, in the address space whose root the
/// core has loaded.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Run {
    thread: ObjId,
    thread_born: u64,
    space: ObjId,
    space_born: u64,
    /// The top table of that address space when the core loaded it: the
    /// root the processor walks from until the core loads another. It is
    /// not read from the address space again at each access (review
    /// finding C-K2a-1).
    root: (ObjId, u64),
    /// The SchedContext whose budget the thread runs on, with the
    /// budget, the period and the core the core read there when it
    /// took the thread. `None` for time without an end, which no
    /// core counts.
    time: Option<(ObjId, u64, (u64, u64), u8)>,
    /// The SchedContext the thread was bound to when the core took
    /// it from its queue, with a budget or without. `None` where a
    /// core was handed the thread (a world without queues).
    sched: Option<(ObjId, u64)>,
}

/// A kernel call: an operation of the capability model.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[allow(missing_docs)]
pub enum KernelCall {
    /// `Retype` of one object.
    Retype {
        untyped: SlotRef,
        kind: Kind,
        size_bits: u8,
        dst: SlotRef,
    },
    /// `Copy`.
    Copy {
        src: SlotRef,
        dst: SlotRef,
        mask: Rights,
    },
    /// `Copy` with a badge.
    Mint {
        src: SlotRef,
        dst: SlotRef,
        mask: Rights,
        badge: u64,
    },
    /// `Copy` that keeps the owner's right if the mask asks for it.
    CopyOwner {
        src: SlotRef,
        dst: SlotRef,
        mask: Rights,
    },
    /// `IommuControl.MakeDomain`.
    MakeDomain {
        untyped: SlotRef,
        control: SlotRef,
        dst: SlotRef,
    },
    /// `IommuControl.IssueDevice`.
    IssueDevice {
        control: SlotRef,
        group: u16,
        dst: SlotRef,
    },
    /// `DMADomain.Attach`.
    Attach {
        domain: SlotRef,
        device: SlotRef,
    },
    /// `DMADomain.Detach`.
    Detach {
        domain: SlotRef,
        device: SlotRef,
    },
    /// `IrqControl.IssueHandler`.
    IssueHandler {
        control: SlotRef,
        untyped: SlotRef,
        device: SlotRef,
        /// The first index of the group's table and how many.
        span: (u8, u8),
        core: u8,
        dst: SlotRef,
    },
    /// `IRQHandler.SetNotification`.
    SetNotification {
        handler: SlotRef,
        notification: SlotRef,
    },
    /// `IRQHandler.Ack`.
    Ack {
        handler: SlotRef,
    },
    /// `ExecGrant.Bind`.
    Bind {
        grant: SlotRef,
        space: SlotRef,
        dst: SlotRef,
    },
    /// `Move`.
    Move {
        src: SlotRef,
        dst: SlotRef,
    },
    /// `Delete`, with a step budget.
    Delete {
        slot: SlotRef,
        budget: u32,
    },
    /// `Revoke`, with a step budget.
    Revoke {
        slot: SlotRef,
        budget: u32,
    },
    /// `Frame.Map`.
    Map {
        frame: SlotRef,
        space: SlotRef,
        access: Access,
        grant: Option<SlotRef>,
    },
    /// `Frame.Unmap`.
    Unmap {
        frame: SlotRef,
    },
    /// `Frame.Seal`.
    Seal {
        frame: SlotRef,
    },
    /// `AddressSpace.SetTrapPage`.
    SetTrapPage {
        space: SlotRef,
        frame: SlotRef,
        dispatch: bool,
    },
    /// `ExecGrant.Endorse`.
    Endorse {
        frame: SlotRef,
        grant: SlotRef,
        dst: SlotRef,
    },
    /// `AddressSpace.MapTable` or `DMADomain.MapTable`.
    MapTable {
        table: SlotRef,
        space: SlotRef,
    },
    /// `PageTable.Unmap`.
    UnmapTable {
        table: SlotRef,
    },
    /// `AddressSpace.MapTable` or `DMADomain.MapTable` at the lower
    /// level: into the top table of the space.
    MapLowerTable {
        table: SlotRef,
        space: SlotRef,
    },
    /// The same at any level below: into the table that the capability
    /// in `under` names, which stands for the address.
    MapTableUnder {
        table: SlotRef,
        space: SlotRef,
        under: SlotRef,
    },
    /// `Frame.Map`, writable, at an address one level down. The
    /// capability in `under` names the lower table the address falls in;
    /// the kernel call takes the address and needs no such capability.
    MapUnder {
        frame: SlotRef,
        space: SlotRef,
        under: SlotRef,
    },
    /// `Frame.Map` with any access at an address in the table that the
    /// capability in `under` names, at whatever level that table is.
    MapIn {
        frame: SlotRef,
        space: SlotRef,
        under: SlotRef,
        access: Access,
        grant: Option<SlotRef>,
    },
    /// A send through an endpoint to a waiting receiver, with one
    /// capability: moved, or copied with all the rights a copy may have.
    Send {
        via: SlotRef,
        src: SlotRef,
        moved: bool,
        at: SlotRef,
        dst: SlotRef,
    },
    /// The `Call` trap, by the thread the core runs: through the
    /// endpoint capability at `via`, with at most one capability (moved,
    /// or copied with all the rights a copy may have), the answer's
    /// capability into `into`. Slots are addresses from the thread's
    /// root CNode.
    /// Up to two more capabilities go in `more`.
    Call {
        via: SlotAddr,
        item: Option<(SlotAddr, bool)>,
        more: [Option<(SlotAddr, bool)>; 2],
        into: SlotAddr,
        /// What it accepts of the capabilities in the answer.
        accept: Accept,
        /// The deadline of the whole call (kernel spec §8.1): all
        /// ones for none. A caller it ends in the queue has what it
        /// offered in its own slots still.
        deadline: u64,
        budget: u32,
    },
    /// The `Recv` trap, by the thread the core runs: capabilities
    /// arrive in `into` and then in the slots of `more`.
    Recv {
        at: SlotAddr,
        reply: SlotAddr,
        into: SlotAddr,
        more: [Option<SlotAddr>; 2],
        /// What it accepts of the capabilities in a message.
        accept: Accept,
        /// The deadline of the wait: nought only looks, all ones is
        /// none.
        deadline: u64,
        budget: u32,
    },
    /// The answer through a Reply object, with at most one capability,
    /// copied.
    Reply {
        reply: SlotRef,
        item: Option<SlotRef>,
        /// Whether the answer has more words than registers hold.
        long: bool,
    },
    /// The `Send` trap as the kernel has it: to a receiver that waits,
    /// or not at all.
    SendNow {
        via: SlotRef,
        budget: u32,
        long: bool,
    },
    /// The `Signal` trap: the capability's bits to its notification,
    /// and the thread waiting there woken. One step, never put off.
    Signal {
        via: SlotRef,
    },
    /// The `Send` trap by the thread the core runs: the capability is
    /// named by an address and looked up in that thread's root
    /// CNode, as the trap does it.
    SendBy {
        via: SlotAddr,
        budget: u32,
        long: bool,
    },
    /// The `Signal` trap by the thread the core runs, its capability
    /// named by an address in that thread's root CNode. Not the
    /// signal of an interrupt, which names no capability and looks
    /// nothing up (`signal_object`).
    SignalBy {
        at: SlotAddr,
    },
    /// The `Wait` trap, by the thread the core runs: take the
    /// notification's bits or wait for them.
    Wait {
        at: SlotAddr,
    },
    /// The `Wait` trap with a deadline (kernel spec §8.1): nought
    /// only looks, [`crate::FOREVER`] waits without one.
    WaitUntil {
        at: SlotAddr,
        deadline: u64,
    },
    /// The `Call` trap with a deadline for the whole call, by the
    /// thread the core runs, carrying no capability.
    CallUntil {
        via: SlotAddr,
        deadline: u64,
        budget: u32,
        long: bool,
    },
    /// The `Recv` trap with a deadline, by the thread the core runs,
    /// taking no capability: nought only looks.
    RecvUntil {
        at: SlotAddr,
        reply: SlotAddr,
        deadline: u64,
        budget: u32,
    },
    /// The `ReplyRecv` trap, by the thread the core runs (kernel spec
    /// §6.1.2): the answer through the Reply capability at `by`, with
    /// no capability, then the receive at `at`
    /// with the same Reply object. One entry into the kernel: no
    /// other core's step comes between the halves. An error of the
    /// answer other than `ReplyUsed` refuses the whole. After an
    /// answer that found nobody the outcome is the receive's. After
    /// one that went the call is done, or preempted in its receive,
    /// and never refused: the trap's status word says what the
    /// receive was refused for, which this model does not carry.
    ReplyRecv {
        by: SlotAddr,
        at: SlotAddr,
        /// A capability the answer carries, copied whole: its
        /// address in the thread's root CNode, looked up after the
        /// Reply capability's and before anything is done.
        item: Option<SlotAddr>,
        deadline: u64,
        budget: u32,
        long: bool,
    },
    /// `Thread.SetRoot`.
    SetRoot {
        thread: SlotRef,
        cnode: SlotRef,
        budget: u32,
    },
    /// `Thread.Suspend`.
    Suspend {
        thread: SlotRef,
    },
    /// `Thread.ReadRegisters` (kernel spec §4.3b).
    ReadRegisters {
        thread: SlotRef,
    },
    /// `Thread.WriteRegisters`; `ok` is whether the machine lets a
    /// thread have the words given, which is said before anything
    /// else is looked at.
    WriteRegisters {
        thread: SlotRef,
        ok: bool,
    },
    /// `Thread.ReadFaults` (kernel spec §4.3a).
    ReadFaults {
        thread: SlotRef,
    },
    /// `SchedContext.Consumed` (kernel spec §8.3).
    Consumed {
        sched: SlotRef,
    },
    /// `Reply.Meeting` (kernel spec §6.2c).
    ReplyMeeting {
        reply: SlotRef,
    },
    /// `Reply.Lost`.
    ReplyLost {
        reply: SlotRef,
    },
    /// `SchedControl.InterruptTime` of a core there is.
    InterruptTime {
        control: SlotRef,
    },
    /// `Thread.Resume`.
    ResumeThread {
        thread: SlotRef,
    },
    /// `Thread.SetSpace`.
    SetSpace {
        thread: SlotRef,
        space: SlotRef,
    },
    /// `Thread.SetIPCBuffer`.
    SetBuffer {
        thread: SlotRef,
        frame: SlotRef,
    },
    /// `Thread.SetFaultEndpoint` (kernel spec §4.3a).
    SetFaultEndpoint {
        thread: SlotRef,
        endpoint: Option<SlotRef>,
        budget: u32,
    },
    /// `Thread.BindNotification` (kernel spec §6.3a).
    BindNotification {
        thread: SlotRef,
        notification: Option<SlotRef>,
    },
    /// No call: the thread the core runs has faulted, and the kernel
    /// reports it or stops the thread.
    Faulted {
        budget: u32,
    },
    /// `SchedContext.Unbind`.
    Unbind {
        sched: SlotRef,
    },
    BindSched {
        thread: SlotRef,
        sched: SlotRef,
    },
    /// `SchedControl.SetSecond` (kernel spec §8.4).
    SetSecond {
        /// The SchedControl capability.
        control: SlotRef,
        /// The SchedContext that names the other.
        first: SlotRef,
        /// The one it names from now on, or none.
        second: Option<SlotRef>,
    },
    /// `SchedControl.SetNumber` (kernel spec §4.3c).
    SetNumber {
        /// The SchedControl capability.
        control: SlotRef,
        sched: SlotRef,
        number: u64,
    },
    /// Set (`Some`) or clear a thread's reserve.
    SetReserve {
        thread: SlotRef,
        sched: Option<SlotRef>,
    },
    /// `Thread.SetPriority`.
    SetPriority {
        thread: SlotRef,
        level: u8,
        authority: SlotRef,
    },
    /// `SchedControl.SetPriority`.
    SetSchedPriority {
        control: SlotRef,
        sched: SlotRef,
        level: u8,
        most: u8,
    },
    /// `SchedControl.Configure`.
    Configure {
        control: SlotRef,
        sched: SlotRef,
        time: bool,
    },
    /// `SchedControl.Configure`, naming the core the time is on.
    ConfigureOn {
        control: SlotRef,
        sched: SlotRef,
        time: bool,
        core: u8,
    },
    /// `SchedControl.Configure` with a budget and a period (kernel
    /// spec §8.2).
    ConfigureBudget {
        control: SlotRef,
        sched: SlotRef,
        budget: u64,
        period: u64,
        core: u8,
    },
}

impl KernelCall {
    /// The frame and the access, if the call maps a frame.
    fn maps(self) -> Option<(SlotRef, Access)> {
        match self {
            KernelCall::Map { frame, access, .. } | KernelCall::MapIn { frame, access, .. } => {
                Some((frame, access))
            }
            KernelCall::MapUnder { frame, .. } => Some((frame, Access::Write)),
            _ => None,
        }
    }

    /// The table, if the call installs one.
    fn installs(self) -> Option<SlotRef> {
        match self {
            KernelCall::MapTable { table, .. }
            | KernelCall::MapLowerTable { table, .. }
            | KernelCall::MapTableUnder { table, .. } => Some(table),
            _ => None,
        }
    }
}

/// One thing that happens. Steps of different cores interleave freely.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum JoinStep {
    /// A core that is not waiting makes a kernel call: the whole locked
    /// section.
    Call {
        /// The core.
        core: usize,
        /// The call.
        call: KernelCall,
    },
    /// A core in user mode misses in its TLB and the hardware loads the
    /// mapping made through the capability in `slot`, if it is live.
    Touch {
        /// The core.
        core: usize,
        /// The frame capability whose mapping is loaded.
        slot: SlotRef,
    },
    /// A device reaches a frame through the device mapping made through
    /// the capability in `slot`, and the IOMMU caches the translation.
    DeviceTouch {
        /// The frame capability whose device mapping is loaded.
        slot: SlotRef,
    },
    /// A core (or, with no core named, the IOMMU for a device) does not
    /// walk from the root: it reads the entry of the mapping made through
    /// the capability in `slot` through the table pointer it remembers,
    /// whatever has become of that table since.
    CachedTouch {
        /// The core, or `None` for the IOMMU.
        core: Option<usize>,
        /// The frame capability whose mapping is an entry of the table.
        slot: SlotRef,
    },
    /// A device of the group raises the interrupt it names by
    /// `index`, and the IOMMU looks it up in the group's table: with
    /// an entry there that is switched on, it remembers the entry and
    /// the interrupt is on its way to the entry's core.
    Fire {
        /// The group.
        group: u16,
        /// The index the device names.
        index: u8,
    },
    /// The same, and the IOMMU does not read the table: it goes by the
    /// entry it remembers, whatever has become of the table since.
    CachedFire {
        /// The group.
        group: u16,
        /// The index the device names.
        index: u8,
    },
    /// A core that is not in the kernel takes an interrupt that was
    /// on its way to it at one of the vectors open to handlers. If
    /// the handler its page names for the vector has an arrival the
    /// driver has not answered, it counts this one without the
    /// kernel's lock; otherwise it takes the lock and sets the
    /// handler's notification.
    Arrive {
        /// The core.
        core: usize,
        /// The vector, counted from the first that is open.
        vector: u8,
    },
    /// A core that is not in the kernel takes the IOMMU's own
    /// interrupt, and the kernel finds in the log that accesses of
    /// these groups were refused. Whose they are is asked now: a
    /// handler for a group's refused accesses that has gone since is
    /// told nothing (kernel spec §7.5).
    Refused {
        /// The core.
        core: usize,
        /// A bit for each group.
        groups: u64,
    },
    /// A core serves the invalidation requests it has.
    Serve {
        /// The core.
        core: usize,
    },
    /// The IOMMU completes the invalidations asked of it.
    IommuServe,
    /// The IOMMU completes what it was asked up to the record with this
    /// serial number, and no further: its queue is served in order, and
    /// a completion says how far it has come (review finding C-K5a-6).
    IommuServeTo {
        /// The serial number of the newest record answered.
        serial: u64,
    },
    /// A core that was waiting for answers has them all, retires its
    /// record and returns to user mode: with the call complete, or with
    /// "preempted" if there is more of it to do.
    Resume {
        /// The core.
        core: usize,
    },
    /// The scheduler of a core that runs nothing picks a thread that can
    /// run, and loads the root of its address space.
    Dispatch {
        /// The core.
        core: usize,
        /// A capability to the thread, to name it.
        thread: SlotRef,
    },
    /// With queues of ready threads: a core that runs nothing, waits
    /// for nothing and has not set its idle word looks at its queue.
    /// It runs the head; or, with none it can run, saves the
    /// registers it has loaded and sets its idle word. Every step in
    /// which a core comes to run nothing ends with this, so it is a
    /// step of its own only for a core that has never run anything.
    Take {
        /// The core.
        core: usize,
    },
    /// With queues: a core that has set its idle word lets interrupts
    /// on and halts.
    Halt {
        /// The core.
        core: usize,
    },
    /// A core stops running its thread of its own accord: preempted, or
    /// nothing more to do. The thread's floating-point registers stay
    /// loaded on the core.
    Yield {
        /// The core.
        core: usize,
    },
    /// A core saves the floating-point registers it has loaded into the
    /// thread they belong to.
    SaveFpu {
        /// The core.
        core: usize,
    },
    /// The thread a core runs executes a trap instruction, and the
    /// kernel judges where it came from (kernel spec §5.2). The model
    /// has no addresses: whether the instruction lies wholly in the
    /// page the thread's address space registered is given.
    Trap {
        /// The core.
        core: usize,
        /// Whether the instruction lies in the registered page. With
        /// no page registered there is no such place, and the answer
        /// is the same either way.
        from_page: bool,
    },
    /// Time passes: the counter every core reads comes to `to`
    /// (kernel spec §8.1). No core does anything.
    Advance {
        /// What the counter reads from now on.
        to: u64,
    },
    /// With queues: a core's timer, whose time has come, interrupts
    /// it. Under the lock the core ends the waits whose deadlines
    /// have passed, at most [`crate::MOST_EXPIRED`] of them, and sets
    /// its timer again.
    Expire {
        /// The core.
        core: usize,
    },
    /// With queues: an interrupt of the core's timer that comes
    /// before the count the timer is set for, or with none set: it
    /// was on its way as the timer was set again. The core does what
    /// it does at any.
    Stray {
        /// The core.
        core: usize,
    },
    /// With queues: the interrupt that tells a core to set its timer
    /// again reaches it.
    Retime {
        /// The core.
        core: usize,
    },
    /// With queues: the hardware layer's doing as a core goes back
    /// to its thread from an interrupt. The `by` counts the kernel
    /// spent on the interrupt are not the thread's: they are taken
    /// out of what the core next counts against the budget it took
    /// the thread with (kernel spec §8.2). Never more than the time
    /// since the core last counted, and nothing on a core that
    /// counts for no budget or waits in a call. The timer stays as
    /// it is: it fires where the budget would have ended, the core
    /// finds some of it left, and sets it for that.
    Uncount {
        /// The core.
        core: usize,
        /// The counts.
        by: u64,
    },
}

/// What a step did.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum JoinOutcome {
    /// The call is complete.
    Done,
    /// The capability model refused the call; nothing changed.
    Refused(Error),
    /// A record is in the way of `Seal`, `Map` or `Unmap`; nothing
    /// changed and the caller may call again.
    Busy,
    /// The call cannot go on yet (a record names what it would destroy or
    /// let go of), or it has done part of its work; the same call made
    /// again continues.
    Preempted,
    /// Mappings were removed; the core waits for the other cores.
    Waiting,
    /// The translation is now in the core's TLB.
    Loaded,
    /// There is no live mapping to load.
    Fault,
    /// The step happened.
    Stepped,
    /// The trap came from the trap page: it is a kernel call.
    TrapCall,
    /// The trap came from elsewhere and the address space asked for
    /// trap dispatch: the thread goes on at the entry in its trap page.
    TrapDispatch,
    /// The trap came from elsewhere, or the address space has no trap
    /// page: a fault of the thread's.
    TrapFault,
}

/// The rules, each of which can be switched off to show what it is for.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct JoinRules {
    /// Removed mappings are told to the other cores and waited for
    /// before the call does anything else.
    pub shoot_down: bool,
    /// `Seal` and conflicting `Map` are held back by a record that names
    /// the frame.
    pub linger_blocks: bool,
    /// A frame object named by a record is held until the record is
    /// retired.
    pub hold_frames: bool,
    /// A mapping that leads nowhere any more (its address space was
    /// destroyed or its page table taken out) is treated as a live one
    /// when it is removed while that record is unanswered: named in the
    /// remover's record, its frame held.
    pub dead_waits: bool,
    /// A record that names a device mapping waits for the IOMMU.
    pub iommu_answers: bool,
    /// Taking a page table out of an address space that stays is told to
    /// the other cores and waited for, like the removal of a mapping.
    pub table_shoot_down: bool,
    /// A page table that was taken out is held, and installed nowhere,
    /// until the record is retired.
    pub hold_tables: bool,
    /// An address space or DMA domain named by a record is held until
    /// the record is retired: its root table is part of the object.
    pub hold_spaces: bool,
    /// A call that leaves a thread unable to run where another core is
    /// running it (suspended, destroyed, without time, or out of its
    /// address space) names the thread in its record and returns when
    /// that core has stopped running it.
    pub stop_threads: bool,
    /// A thread named by a record is held until the record is retired:
    /// the core that runs it saves its registers there when it stops.
    pub hold_threads: bool,
    /// A core that answers a record naming the address space it runs a
    /// thread in stops running it, and so loads no root again without
    /// reading it from the address space under the lock; and a call
    /// that changes the top table of an address space names the threads
    /// other cores run there.
    pub reload_roots: bool,
    /// A party answers the records that wait for it oldest first (here:
    /// all in one step), and a core retires its own record only when it
    /// has answered every other. A table cut loose is named by a later
    /// record than the table above it, and a walk cache may lead from
    /// the upper table into the lower one: whoever has answered for the
    /// lower table must have answered for the upper (review finding
    /// C-K5-4). Off, a party answers only the newest record.
    pub answer_in_order: bool,
    /// Taking a device from a domain that stays is told to the IOMMU
    /// and waited for, like the removal of a mapping; and with the
    /// domain's last device everything the IOMMU holds of the domain
    /// goes.
    pub detach_waits: bool,
    /// With queues of ready threads ([`Joined::with_queues`]): a
    /// thread that joins the queue of a core whose idle word is set
    /// has that core told, by the interrupt it also serves records
    /// at.
    pub tell_idle: bool,
    /// With queues: a core lets interrupts on and halts as one pair,
    /// so that one sent since it set its idle word ends the halt
    /// (review finding C-S1-1). Off, such an interrupt is taken
    /// before the halt, and the core halts all the same.
    pub halt_pair: bool,
    /// With queues: one look at a queue stops at most
    /// [`MOST_STOOD_DOWN`] threads that have nowhere to run; the core
    /// looks again in a step of its own (review finding C-S1-3).
    pub bounded_take: bool,
    /// A handler that is unbound (with its device's capability, or
    /// with its own last one) is named in the call's record: every
    /// core takes it out of its own page of vectors when it answers,
    /// the IOMMU forgets its entries, and the handler's memory stays
    /// until the record is retired.
    pub irq_waits: bool,
    /// The vector of a handler a record names is given to no other
    /// handler until the record is retired: until then the IOMMU may
    /// send the old handler's interrupts to it.
    pub vector_waits: bool,
    /// No handler is made for a group while a record that took one
    /// out of the group's table is not retired, or one that changed
    /// where the group stands is unanswered by the IOMMU: what the
    /// IOMMU remembers of an index would stand for the new handler.
    pub entry_waits: bool,
    /// With queues: a core that has been in the kernel leaves with
    /// its timer set to the earliest deadline among the waits it
    /// keeps the time of (kernel spec §8.1).
    pub arm_own: bool,
    /// With queues: a core whose earliest deadline another core's
    /// call made earlier (the time of a thread that waits was moved
    /// to it) is told to set its timer again.
    pub tell_timer: bool,
    /// With queues: a core that runs a thread below one that has
    /// joined its queue is told to look (kernel spec §8.3).
    pub tell_higher: bool,
}

impl JoinRules {
    /// The rules of the kernel spec.
    pub const SPEC: JoinRules = JoinRules {
        shoot_down: true,
        linger_blocks: true,
        hold_frames: true,
        dead_waits: true,
        iommu_answers: true,
        table_shoot_down: true,
        hold_tables: true,
        hold_spaces: true,
        stop_threads: true,
        hold_threads: true,
        reload_roots: true,
        answer_in_order: true,
        detach_waits: true,
        tell_idle: true,
        halt_pair: true,
        bounded_take: true,
        irq_waits: true,
        vector_waits: true,
        entry_waits: true,
        arm_own: true,
        tell_timer: true,
        tell_higher: true,
    };
}

/// A broken invariant of the joined model.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum JoinBroken {
    /// The capability model's own invariants do not hold.
    Capabilities,
    /// A core holds a translation that is neither a live mapping nor
    /// named by a record that still waits for that core.
    StaleEntry,
    /// A core holds a translation to a frame object that no longer
    /// exists: its memory may be anything now.
    FreedFrame,
    /// A core or the IOMMU holds a translation, or remembers a table
    /// pointer, of an address space or DMA domain whose object no longer
    /// exists: the root it walks from may be anything now.
    FreedSpace,
    /// A core runs a thread whose object no longer exists: it would save
    /// the registers into whatever the memory is now.
    FreedThread,
    /// A core runs a thread on lent time, and a caller that lent it
    /// has its deadline on another core: that timer would take the
    /// time from a thread its core does not run (review findings
    /// C-L-1 and C-L-14).
    LenderElsewhere,
    /// A core runs a thread that cannot run, or runs it in an address
    /// space the thread has no capability to, and no record that still
    /// waits for that core says so. Or two cores run one thread.
    RunsStopped,
    /// A core remembers a pointer to a page table that no longer exists:
    /// it would walk whatever the memory holds now.
    FreedTable,
    /// A core runs a thread with a root table loaded that is no longer
    /// the top table of the thread's address space, and no record that
    /// still waits for that core says so.
    StaleRoot,
    /// A core has a top table loaded that does not have the kernel's
    /// half: its next interrupt or trap would find no kernel (review
    /// finding C-H-1).
    NoKernelHalf,
    /// A core remembers a pointer to a page table that is not where the
    /// core thinks it is, and no record that still waits for that core
    /// says so; or the table is already installed somewhere else.
    StaleWalk,
    /// A core can write a sealed frame.
    SealedWritable,
    /// A frame can be written by one party and run by another, at least
    /// one of them through a TLB.
    WritableAndExecutable,
    /// A core reaches device memory through a cached translation, or
    /// ordinary memory through an uncached one.
    MemoryType,
    /// The IOMMU remembers a domain for a device that is not attached
    /// to it, and no record the IOMMU has yet to answer says so: the
    /// device goes on reaching what the domain maps after the call
    /// that took it away has returned.
    StaleDevice,
    /// The IOMMU holds a translation, or a table pointer, of a domain
    /// that no device is attached to and that no record it has yet to
    /// answer names. The hardware layer sends nothing to a unit for
    /// such a domain (H5-6), so nothing would ever take it out.
    UnattachedEntry,
    /// A core's page names, for a vector, a handler whose object no
    /// longer exists: an arrival would count in whatever the memory
    /// is now.
    FreedHandler,
    /// A core's page names, for a vector, a handler that is not
    /// bound to that vector, and no record that still waits for the
    /// core says so.
    StaleVector,
    /// The IOMMU remembers an entry that is not a bound handler's, and
    /// no record it has yet to answer says so: a device goes on
    /// interrupting after the call that took the interrupt away has
    /// returned.
    StaleInterrupt,
    /// The IOMMU remembers an entry of a handler that is gone, and the
    /// entry's vector is another handler's now (a device fires a
    /// handler that was never its group's to fire), or its index is.
    CrossedInterrupt,
    /// Records, requests and the cores' states disagree.
    Requests,
    /// A party has answered a record while it has yet to answer an
    /// older one. A table cut loose is named by a later record than the
    /// table above it, through which a walk cache may still lead into
    /// it.
    AnswerOrder,
    /// With queues: a thread that can run is neither running nor in
    /// its core's queue, or one that cannot is in a queue.
    Unqueued,
    /// With queues: a core has set its idle word, a thread is in its
    /// queue, and nothing is on its way to tell the core.
    LostWakeUp,
    /// With queues: a core whose idle word is set runs a thread or
    /// has registers loaded.
    IdleBusy,
    /// With queues: one step stopped more threads with nowhere to
    /// run than [`MOST_STOOD_DOWN`].
    LongTake,
    /// With queues: a wait has a deadline that its core's timer is
    /// not set for (it is set for a later time, or not at all), the
    /// core is not in the kernel, where it would set it as it
    /// leaves, and nothing is on its way to have the core set it.
    LostDeadline,
    /// A core runs a thread by a budget, period or core that are its
    /// SchedContext's no longer, and has not been told.
    StaleBudget,
    /// With queues: a core that is not in the kernel runs a thread,
    /// one of a higher level that it could take is in its queue, and
    /// nothing is on its way to tell the core.
    Outranked,
}

/// How many threads with nowhere to run one look at a queue stops:
/// each is work under the kernel's lock that a program can line up.
pub const MOST_STOOD_DOWN: u8 = 2;

/// Why a step could not happen.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum JoinError {
    /// The step is not possible in this state; nothing changed.
    NotEnabled,
    /// The model itself is broken.
    Internal,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Record<const O: usize, const K: usize> {
    /// The mappings removed.
    mappings: [Option<Translation>; ROOM],
    /// For each, whether it was live when it was removed: the kernel
    /// then knows its address and tells the hardware to forget it. One
    /// that already led nowhere is told of by an older record, which
    /// every party answers first.
    placed: [bool; ROOM],
    /// The address spaces destroyed, or that a page table was taken out
    /// of, by object, with their birth stamps.
    spaces: [Option<u64>; O],
    /// The page tables taken out, by object, with their birth stamps:
    /// held until the record is retired.
    tables: [Option<u64>; O],
    /// Threads that other cores were running and that must stop, by
    /// object, with the birth stamp.
    threads: [Option<u64>; O],
    /// The devices taken from a domain that stays, by object: the
    /// IOMMU forgets which domain it remembered for each.
    devices: [bool; O],
    /// The groups of those devices, a bit each: a device named may be
    /// gone, and its group issued again, before the record is
    /// answered.
    groups: u64,
    /// The groups whose interrupt table a handler unbound here had
    /// entries of, a bit each.
    irq_groups: u64,
    /// The interrupt handlers unbound, by object, with their birth
    /// stamps: held until the record is retired.
    handlers: [Option<u64>; O],
    /// The vectors those handlers had, a bit each for each core:
    /// given to nobody until the record is retired.
    vectors: [u8; MOST_CORES],
    /// The cores that have not answered yet.
    waiting: [bool; K],
    /// Whether the IOMMU has yet to answer.
    iommu: bool,
    /// Whether the IOMMU was asked at all.
    asked_iommu: bool,
    /// What the call returns when the wait is over.
    then: Progress,
    /// The count from which on its core's wait has yet to be counted:
    /// the one at which it was posted, or the last count since.
    at: u64,
    /// Which record this is, of all that were ever posted.
    serial: u64,
}

impl<const O: usize, const K: usize> Record<O, K> {
    fn active(&self) -> bool {
        self.iommu || self.waiting.iter().any(|w| *w)
    }

    fn names_space(&self, space: ObjId, born: u64) -> bool {
        self.spaces.get(usize::from(space.0)).copied().flatten() == Some(born)
    }

    fn names_thread(&self, thread: ObjId, born: u64) -> bool {
        self.threads.get(usize::from(thread.0)).copied().flatten() == Some(born)
    }

    fn names_table(&self, table: ObjId, born: u64) -> bool {
        self.tables.get(usize::from(table.0)).copied().flatten() == Some(born)
    }

    fn names_handler(&self, handler: ObjId, born: u64) -> bool {
        self.handlers.get(usize::from(handler.0)).copied().flatten() == Some(born)
    }

    fn keeps_vector(&self, core: u8, vector: u8) -> bool {
        self.vectors
            .get(usize::from(core))
            .and_then(|bits| bits.checked_shr(u32::from(vector)))
            .is_some_and(|bits| bits & 1 == 1)
    }

    /// Whether the record unbound a handler of the group.
    fn unbinds_in(&self, group: usize) -> bool {
        u32::try_from(group)
            .ok()
            .and_then(|g| self.irq_groups.checked_shr(g))
            .is_some_and(|bits| bits & 1 == 1)
    }

    fn names_group(&self, group: usize) -> bool {
        u32::try_from(group)
            .ok()
            .and_then(|g| self.groups.checked_shr(g))
            .is_some_and(|bits| bits & 1 == 1)
    }

    /// Whether this record is the one that tells of the translation's
    /// removal: it names the mapping, or the table the entry was in, or
    /// it destroyed the address space. A record that names the address
    /// space because another table left it says nothing about this
    /// translation, however many of them follow one another (review
    /// finding C25-1).
    fn tells_of(&self, t: &Translation, space_gone: bool) -> bool {
        tells(&self.mappings, &self.spaces, &self.tables, t, space_gone)
    }

    /// What a party forgets when it answers: what the kernel tells the
    /// hardware to forget. The whole of every address space named, and
    /// each mapping that was live when it was removed. Nothing for a
    /// mapping that already led nowhere, and nothing for a table with
    /// no address space named beside it: such a table was cut loose by
    /// an older record, which names the address space and which every
    /// party answers before this one (`answer_in_order`).
    fn covers(&self, t: &Translation) -> bool {
        let live = self.mappings.iter().zip(self.placed.iter());
        live.filter(|(_, placed)| **placed)
            .any(|(m, _)| m.as_ref() == Some(t))
            || self.names_space(t.space, t.space_born)
    }

    /// Whether a party that answers forgets this table pointer: the
    /// record names the address space.
    fn forgets(&self, w: &Walk) -> bool {
        self.names_space(w.space, w.space_born)
    }
}

/// What a call's record will name.
struct Naming<const O: usize> {
    mappings: [Option<Translation>; ROOM],
    placed: [bool; ROOM],
    spaces: [Option<u64>; O],
    tables: [Option<u64>; O],
    threads: [Option<u64>; O],
    devices: [bool; O],
    groups: u64,
    irq_groups: u64,
    handlers: [Option<u64>; O],
    vectors: [u8; MOST_CORES],
    device: bool,
    /// What counts against the record's room: mappings, tables,
    /// spaces and handlers. Threads do not: a core runs one.
    weight: usize,
}

/// Whether what is named tells of the translation's removal: it names
/// the mapping, or the table the entry was in or one above it, or it
/// destroyed the address space. Naming the address space because
/// another table left it says nothing about this translation, however
/// many such namings follow one another (review finding C25-1).
fn tells<const O: usize>(
    mappings: &[Option<Translation>; ROOM],
    spaces: &[Option<u64>; O],
    tables: &[Option<u64>; O],
    t: &Translation,
    space_gone: bool,
) -> bool {
    let names = |list: &[Option<u64>; O], id: ObjId, born: u64| {
        list.get(usize::from(id.0)).copied().flatten() == Some(born)
    };
    mappings.iter().flatten().any(|m| m == t)
        || names(tables, t.table, t.table_born)
        || t.above
            .iter()
            .flatten()
            .any(|(a, born)| names(tables, *a, *born))
        || (space_gone && names(spaces, t.space, t.space_born))
}

impl<const O: usize> Naming<O> {
    const EMPTY: Self = Self {
        mappings: [None; ROOM],
        placed: [false; ROOM],
        spaces: [None; O],
        tables: [None; O],
        threads: [None; O],
        devices: [false; O],
        groups: 0,
        irq_groups: 0,
        handlers: [None; O],
        vectors: [0; MOST_CORES],
        device: false,
        weight: 0,
    };

    fn names_table(&self, table: ObjId, born: u64) -> bool {
        self.tables.get(usize::from(table.0)).copied().flatten() == Some(born)
    }

    /// Add what one more step of the same call names.
    fn add(&mut self, step: &Self) -> Result<(), JoinError> {
        for (m, placed) in step.mappings.iter().zip(step.placed.iter()) {
            let Some(m) = m else { continue };
            if self.mappings.iter().flatten().any(|have| have == m) {
                continue;
            }
            let places = self.mappings.iter_mut().zip(self.placed.iter_mut());
            let (free, live) = places
                .into_iter()
                .find(|(p, _)| p.is_none())
                .ok_or(JoinError::Internal)?;
            *free = Some(*m);
            *live = *placed;
        }
        let lists = [
            (&mut self.spaces, &step.spaces),
            (&mut self.tables, &step.tables),
            (&mut self.threads, &step.threads),
            (&mut self.handlers, &step.handlers),
        ];
        for (mine, more) in lists {
            for (have, new) in mine.iter_mut().zip(more.iter()) {
                if new.is_some() {
                    *have = *new;
                }
            }
        }
        for (have, new) in self.devices.iter_mut().zip(step.devices.iter()) {
            *have |= *new;
        }
        self.groups |= step.groups;
        self.irq_groups |= step.irq_groups;
        for (have, new) in self.vectors.iter_mut().zip(step.vectors.iter()) {
            *have |= *new;
        }
        self.device |= step.device;
        // A device takes no room in a record: which groups a call
        // changed is kept beside it, a bit for each group there is.
        let count = |list: &[Option<u64>; O]| list.iter().flatten().count();
        self.weight = count(&self.spaces)
            .saturating_add(count(&self.tables))
            .saturating_add(count(&self.handlers))
            .saturating_add(self.mappings.iter().flatten().count());
        Ok(())
    }
}

/// `K` cores running the capability model `State<O, CN>`.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Joined<const O: usize, const CN: usize, const K: usize> {
    caps: State<O, CN>,
    rules: JoinRules,
    tlbs: [[Option<Translation>; TLB]; K],
    /// The translations the IOMMU caches for devices.
    iotlb: [Option<Translation>; TLB],
    /// The table pointer each core remembers, and the IOMMU's.
    walks: [Option<Walk>; K],
    iowalk: Option<Walk>,
    /// The domain the IOMMU remembers for each device, by the
    /// device's object: what it read from the device's entry when the
    /// device last asked for something, with the domain's birth stamp.
    iodev: [Option<(ObjId, u64)>; O],
    /// The interrupt entries the IOMMU remembers: what it read from a
    /// group's table when a device last raised that index.
    ioirq: [Option<Entry>; IRQ_ROOM],
    /// Each core's own page of vectors: the handler each vector is
    /// for. Read by that core without the lock when an interrupt
    /// arrives.
    slots: [[Option<(ObjId, u64)>; VECTORS]; K],
    /// The interrupts on their way to each core, a bit for each
    /// vector.
    flying: [u8; K],
    /// What each core is running, if the model says (a core of which it
    /// says nothing stands for one running some thread or other).
    running: [Option<Run>; K],
    /// The thread whose floating-point registers each core has loaded:
    /// the one it runs, or the last one it ran. Read and written without
    /// the lock, like the TLB.
    fpu: [Option<(ObjId, u64)>; K],
    /// Each core's record; a core with a record is waiting in the kernel.
    records: [Option<Record<O, K>>; K],
    /// Said of the next call from outside, since the model has no
    /// addresses ([`Joined::place_was_taken_from`]).
    place_taken_from: bool,
    /// Records posted so far.
    posted: u64,
    /// Whether the cores take what they run from the queues of ready
    /// threads ([`Joined::with_queues`]) or run whatever thread they
    /// are told to (`Dispatch`).
    queues: bool,
    /// With queues: how far each core is into idling.
    idle: [Idle; K],
    /// With queues: the interrupt that tells a core to look at its
    /// queue is on its way to it.
    told: [bool; K],
    /// The cores asked for the registers they have loaded of a
    /// thread they do not run, by a call on another core that came
    /// for them: each saves them when it next serves.
    asked: [bool; K],
    /// With queues: what each core's timer is set to; none is a
    /// timer that will not fire.
    armed: [Option<u64>; K],
    /// With queues: the interrupt that tells a core to set its timer
    /// again is on its way to it.
    retime: [bool; K],
    /// The count from which each core has yet to take what its
    /// thread ran from that thread's budget.
    since: [u64; K],
    /// Of the time since then, the counts that are not the thread's.
    uncounted: [u64; K],
    /// And of the time since then, the counts for which the core
    /// waited for the others in calls that are over (review finding
    /// C-SC-14).
    waited: [u64; K],
    /// For each core, the SchedContext with a budget that it read
    /// when it took the thread it runs, by object and birth stamp:
    /// what it charges. Kept until the core has counted after it
    /// stopped running the thread.
    counting: [Option<(ObjId, u64)>; K],
    /// And the time that owes what the core charges there, if that is
    /// the reserve of a server that goes on with a call cut from it
    /// (kernel spec §6.2e): as the thread's words said when the
    /// core last counted.
    cut_for: [Option<(ObjId, u64)>; K],
    /// With queues: how many threads the last step stopped for having
    /// nowhere to run.
    stood_down: u8,
}

/// An entry of a group's interrupt table as the IOMMU remembers it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Entry {
    group: u16,
    index: u8,
    handler: (ObjId, u64),
    core: u8,
    vector: u8,
}

/// How many interrupt entries the IOMMU remembers here.
const IRQ_ROOM: usize = 3;
/// How many vectors of a core this model keeps a slot for.
const VECTORS: usize = 4;

/// How far a core is into idling.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Idle {
    /// Not at all: it runs a thread, or is in the kernel.
    Awake,
    /// Its idle word is set and it has looked at its queue, with
    /// interrupts off; it has not halted yet.
    Set,
    /// It has halted, with interrupts on.
    Halted,
}

fn permits(held: Access, wanted: Access) -> bool {
    held == wanted || wanted == Access::Read
}

impl<const O: usize, const CN: usize, const K: usize> Joined<O, CN, K> {
    /// `K` cores with empty TLBs on a capability state.
    #[must_use]
    pub const fn new(caps: State<O, CN>, rules: JoinRules) -> Self {
        Self {
            caps,
            rules,
            tlbs: [[None; TLB]; K],
            iotlb: [None; TLB],
            walks: [None; K],
            iowalk: None,
            iodev: [None; O],
            ioirq: [None; IRQ_ROOM],
            slots: [[None; VECTORS]; K],
            flying: [0; K],
            running: [None; K],
            fpu: [None; K],
            records: [None; K],
            place_taken_from: false,
            posted: 0,
            queues: false,
            idle: [Idle::Awake; K],
            told: [false; K],
            asked: [false; K],
            armed: [None; K],
            retime: [false; K],
            since: [0; K],
            waited: [0; K],
            uncounted: [0; K],
            counting: [None; K],
            cut_for: [None; K],
            stood_down: 0,
        }
    }

    /// Whether the next `Map` or `MapTable` goes to a place from which
    /// an unanswered record took something that has to be forgotten
    /// first (kernel spec §5.5 rule 9). The model has no addresses, so
    /// whoever makes the call says so; the call then is `Busy`, unless
    /// it is refused.
    pub fn place_was_taken_from(&mut self, taken: bool) {
        self.place_taken_from = taken;
    }

    /// The same cores, taking what they run from the queues of ready
    /// threads from now on: `Dispatch` is no step of theirs any more,
    /// and `Take` and `Halt` are.
    #[must_use]
    pub const fn with_queues(mut self) -> Self {
        self.queues = true;
        self.caps.queues = true;
        self
    }

    /// Whether the core has halted with nothing to run.
    #[must_use]
    pub fn is_halted(&self, core: usize) -> bool {
        self.idle.get(core).is_some_and(|i| *i == Idle::Halted)
    }

    /// Whether the core has set its idle word.
    #[must_use]
    pub fn is_idle(&self, core: usize) -> bool {
        self.idle.get(core).is_some_and(|i| *i != Idle::Awake)
    }

    /// What the core's timer is set to.
    #[must_use]
    pub fn armed(&self, core: usize) -> Option<u64> {
        self.armed.get(core).copied().flatten()
    }

    /// Whether the core has been told to set its timer again and has
    /// yet to.
    #[must_use]
    pub fn is_retimed(&self, core: usize) -> bool {
        self.retime.get(core).copied().unwrap_or(false)
    }

    /// Whether the core has been asked for the registers it has
    /// loaded and has yet to serve.
    #[must_use]
    pub fn is_asked(&self, core: usize) -> bool {
        self.asked.get(core).copied().unwrap_or(false)
    }

    /// Whether the interrupt that tells the core to look at its queue
    /// is on its way.
    #[must_use]
    pub fn is_told(&self, core: usize) -> bool {
        self.told.get(core).copied().unwrap_or(false)
    }

    /// In how many steps of its own a core that was told to look has
    /// looked: it goes to sleep if it was about to, and takes the
    /// interrupt. Nought for one that was not told; `None` if it can
    /// make neither step, or has them behind it and is still told: a
    /// core that never hears, which [`Joined::check`] excuses for as
    /// long as it is told.
    #[must_use]
    pub fn hears_in(&self, core: usize) -> Option<usize> {
        let mut m = self.clone();
        for steps in 0..=2 {
            if !m.is_told(core) {
                return Some(steps);
            }
            let next = if m.is_idle(core) && !m.is_halted(core) {
                JoinStep::Halt { core }
            } else {
                JoinStep::Serve { core }
            };
            m.step(next).ok()?;
        }
        None
    }

    /// From here on one `Retype` zeroes at most `bytes`, as
    /// [`State::with_zero_step`] has it for a state alone.
    ///
    /// # Errors
    /// `BadArgument` for 0.
    pub fn zero_in_steps_of(&mut self, bytes: u64) -> Result<(), Error> {
        if bytes == 0 {
            return Err(Error::BadArgument);
        }
        self.caps.zero_step = bytes;
        Ok(())
    }

    /// [`State::owe_at_most`] of the state.
    pub const fn owe_at_most(&mut self, counts: u64) {
        self.caps.owe_at_most(counts);
    }

    /// The capability state.
    #[must_use]
    pub const fn caps(&self) -> &State<O, CN> {
        &self.caps
    }

    /// Whether a core holds a translation of the frame with an access
    /// that allows `wanted`.
    #[must_use]
    pub fn holds(&self, core: usize, frame: ObjId, wanted: Access) -> bool {
        self.tlbs.get(core).is_some_and(|tlb| {
            tlb.iter()
                .flatten()
                .any(|t| t.frame == frame && permits(t.access, wanted))
        })
    }

    /// Whether a core holds a translation of the frame that gives the
    /// uncached memory type.
    #[must_use]
    pub fn holds_uncached(&self, core: usize, frame: ObjId) -> bool {
        self.tlbs
            .get(core)
            .is_some_and(|tlb| tlb.iter().flatten().any(|t| t.frame == frame && t.uncached))
    }

    /// Whether a device can reach the frame with an access that allows
    /// `wanted`, through a translation the IOMMU caches.
    #[must_use]
    pub fn device_holds(&self, frame: ObjId, wanted: Access) -> bool {
        self.iotlb
            .iter()
            .flatten()
            .any(|t| t.frame == frame && permits(t.access, wanted))
    }

    /// The domain the IOMMU remembers for the device, if any. For
    /// checkers.
    #[must_use]
    pub fn device_remembers(&self, device: ObjId) -> Option<ObjId> {
        self.group_remembers(self.caps.group_of(device)?)
    }

    /// The machine's doing: the path of `group` changed since boot,
    /// or is as it was again ([`State::path_moved`]).
    pub fn path_moved(&mut self, group: u16, moved: bool) {
        self.caps.path_moved(group, moved);
    }

    /// Whether the path of `group` is not as it was at boot.
    #[must_use]
    pub fn path_has_moved(&self, group: u16) -> bool {
        self.caps.path_has_moved(group)
    }

    /// The domain the IOMMU remembers for a group of devices, whether
    /// or not the group has a `Device` object now.
    pub fn group_remembers(&self, group: u16) -> Option<ObjId> {
        self.iodev
            .get(usize::from(group))
            .copied()
            .flatten()
            .map(|(domain, _)| domain)
    }

    /// The handler the core's own page names for the vector. For
    /// checkers.
    #[must_use]
    pub fn vector_names(&self, core: usize, vector: u8) -> Option<ObjId> {
        let row = self.slots.get(core)?;
        row.get(usize::from(vector)).copied().flatten().map(|s| s.0)
    }

    /// The core and vector the IOMMU remembers for an index of a
    /// group's table. For checkers.
    #[must_use]
    pub fn irq_remembered(&self, group: u16, index: u8) -> Option<(u8, u8)> {
        let mut entries = self.ioirq.iter().flatten();
        entries
            .find(|e| e.group == group && e.index == index)
            .map(|e| (e.core, e.vector))
    }

    /// Whether an interrupt is on its way to the core at the vector.
    /// For checkers.
    #[must_use]
    pub fn is_flying(&self, core: usize, vector: u8) -> bool {
        self.flying
            .get(core)
            .and_then(|bits| bits.checked_shr(u32::from(vector)))
            .is_some_and(|bits| bits & 1 == 1)
    }

    /// The thread the core is running, if the model says.
    #[must_use]
    pub fn running(&self, core: usize) -> Option<ObjId> {
        self.running.get(core).copied().flatten().map(|r| r.thread)
    }

    /// The address space whose root the core has loaded for the thread
    /// it is running.
    #[must_use]
    pub fn root_of(&self, core: usize) -> Option<ObjId> {
        self.running.get(core).copied().flatten().map(|r| r.space)
    }

    /// The top table the core loaded for the thread it is running.
    /// For checkers.
    #[must_use]
    pub fn loaded_root(&self, core: usize) -> Option<ObjId> {
        self.running.get(core).copied().flatten().map(|r| r.root.0)
    }

    /// The thread whose floating-point registers the core has loaded.
    /// For checkers.
    #[must_use]
    pub fn registers(&self, core: usize) -> Option<ObjId> {
        self.fpu.get(core).copied().flatten().map(|(t, _)| t)
    }

    /// Whether the core's record names the handler as unbound. For
    /// checkers.
    #[must_use]
    pub fn record_unbinds(&self, core: usize, handler: ObjId) -> bool {
        self.records
            .get(core)
            .and_then(Option::as_ref)
            .is_some_and(|r| {
                r.handlers
                    .get(usize::from(handler.0))
                    .copied()
                    .flatten()
                    .is_some()
            })
    }

    /// Whether the IOMMU remembers the entry or has room to: this
    /// model's IOMMU remembers only so many. For checkers.
    #[must_use]
    pub fn irq_room(&self, group: u16, index: u8) -> bool {
        self.irq_remembered(group, index).is_some() || self.ioirq.iter().any(Option::is_none)
    }

    /// Whether the core's record names the thread, to be stopped or
    /// its registers let go wherever they are. For checkers.
    #[must_use]
    pub fn record_stops(&self, core: usize, thread: ObjId) -> bool {
        self.records
            .get(core)
            .and_then(Option::as_ref)
            .is_some_and(|r| {
                r.threads
                    .get(usize::from(thread.0))
                    .copied()
                    .flatten()
                    .is_some()
            })
    }

    /// Whether a core is waiting in the kernel for answers.
    #[must_use]
    pub fn is_waiting(&self, core: usize) -> bool {
        self.records.get(core).is_some_and(Option::is_some)
    }

    /// How much the core's record names of what counts against its
    /// room: mappings, page tables and address spaces. For checkers.
    #[must_use]
    pub fn record_weight(&self, core: usize) -> Option<usize> {
        let r = self.records.get(core)?.as_ref()?;
        let count = |list: &[Option<u64>; O]| list.iter().flatten().count();
        Some(
            r.mappings
                .iter()
                .flatten()
                .count()
                .saturating_add(count(&r.spaces))
                .saturating_add(count(&r.tables))
                .saturating_add(count(&r.handlers)),
        )
    }

    /// What the core's record names of one object: whether it names it
    /// as an address space or DMA domain, whether as a page table, and
    /// how many mappings of it as a frame, first those that were live
    /// when they were removed and then those that led nowhere. For
    /// checkers.
    #[must_use]
    pub fn record_names(&self, core: usize, object: ObjId) -> (bool, bool, usize, usize) {
        let Some(r) = self.records.get(core).and_then(Option::as_ref) else {
            return (false, false, 0, 0);
        };
        let at = usize::from(object.0);
        let named = |list: &[Option<u64>; O]| list.get(at).copied().flatten().is_some();
        let of = |live: bool| {
            let all = r.mappings.iter().zip(r.placed.iter());
            all.filter(|(m, placed)| m.is_some_and(|m| m.frame == object) && **placed == live)
                .count()
        };
        (named(&r.spaces), named(&r.tables), of(true), of(false))
    }

    /// The translations a core holds, the one loaded longest ago
    /// first. For checkers.
    #[must_use]
    pub fn tlb(&self, core: usize) -> [Option<Translation>; TLB_SIZE] {
        self.tlbs.get(core).copied().unwrap_or([None; TLB])
    }

    /// The translations the IOMMU caches. For checkers.
    #[must_use]
    pub const fn device_tlb(&self) -> [Option<Translation>; TLB_SIZE] {
        self.iotlb
    }

    /// The table pointer a core remembers (or, with no core named, the
    /// IOMMU): the address space it was remembered for, and the table.
    /// For checkers.
    #[must_use]
    pub fn walk(&self, core: Option<usize>) -> Option<(ObjId, ObjId)> {
        let w = match core {
            Some(c) => self.walks.get(c).copied().flatten(),
            None => self.iowalk,
        };
        w.map(|w| (w.space, w.table))
    }

    /// Whether the record of `owner` still waits for an answer from
    /// the core named, or with none named from the IOMMU. For checkers.
    #[must_use]
    pub fn waits_for(&self, owner: usize, party: Option<usize>) -> bool {
        self.records
            .get(owner)
            .and_then(Option::as_ref)
            .is_some_and(|r| match party {
                Some(core) => r.waiting.get(core).copied() == Some(true),
                None => r.iommu,
            })
    }

    /// The serial number of the core's record, if it has one. For
    /// checkers.
    #[must_use]
    pub fn serial_of(&self, core: usize) -> Option<u64> {
        self.records.get(core)?.as_ref().map(|r| r.serial)
    }

    /// Whether no core waits and no request is unserved.
    #[must_use]
    pub fn is_quiescent(&self) -> bool {
        self.records.iter().all(Option::is_none)
    }

    /// The translation a mapping record stands for, and whether the
    /// address space or DMA domain it names still exists. `None` for an
    /// empty slot and a capability without a mapping.
    fn translation(caps: &State<O, CN>, slot: SlotRef) -> Option<(Translation, bool)> {
        Self::entry(caps, slot).map(|(t, live, _)| (t, live))
    }

    /// The same, with the table pointer a walk to the entry goes through.
    fn entry(caps: &State<O, CN>, slot: SlotRef) -> Option<(Translation, bool, Walk)> {
        let (m, frame) = caps.recorded_mapping(slot)?;
        let frame_born = caps.objs.get(usize::from(frame.0))?.born;
        let made = caps
            .slots
            .get(usize::from(slot.cnode.0))?
            .get(usize::from(slot.index))?
            .born;
        Some((
            Translation {
                frame,
                frame_born,
                space: m.space,
                space_born: m.space_born,
                access: m.access,
                dma: m.dma,
                uncached: m.uncached,
                made,
                table: m.table,
                table_born: m.table_born,
                // The records the tables keep of the tables above them,
                // whatever has become of those.
                above: caps.tables_above(m.table, m.table_born),
            },
            caps.mapping_live(&m),
            Walk {
                space: m.space,
                space_born: m.space_born,
                table: m.table,
                table_born: m.table_born,
            },
        ))
    }

    /// Every slot of every CNode, live or dying.
    fn slots() -> impl Iterator<Item = SlotRef> {
        (0..O).flat_map(|o| {
            (0..CN).filter_map(move |i| {
                Some(SlotRef {
                    cnode: ObjId(u16::try_from(o).ok()?),
                    index: u16::try_from(i).ok()?,
                })
            })
        })
    }

    fn recorded(caps: &State<O, CN>) -> impl Iterator<Item = (SlotRef, Translation, bool)> + '_ {
        Self::slots().filter_map(|s| Self::translation(caps, s).map(|(t, live)| (s, t, live)))
    }

    fn is_mapped(caps: &State<O, CN>, t: &Translation) -> bool {
        Self::recorded(caps).any(|(_, other, live)| live && other == *t)
    }

    fn active(&self) -> impl Iterator<Item = &Record<O, K>> {
        self.records.iter().flatten().filter(|r| r.active())
    }

    fn frame_of(&self, slot: SlotRef) -> Option<(ObjId, u64)> {
        let cap = self.caps.cap(slot).ok().flatten()?;
        if cap.kind != Kind::Frame {
            return None;
        }
        Some((cap.obj, self.caps.objs.get(usize::from(cap.obj.0))?.born))
    }

    /// Whether an unanswered record names a removed mapping of the frame
    /// with the access given.
    fn lingers(&self, frame: (ObjId, u64), access: Access) -> bool {
        self.active().any(|r| {
            r.mappings
                .iter()
                .flatten()
                .any(|m| m.frame == frame.0 && m.frame_born == frame.1 && m.access == access)
        })
    }

    fn apply(
        caps: &mut State<O, CN>,
        call: KernelCall,
        by: Option<ObjId>,
    ) -> Result<Progress, Error> {
        let done = |r: Result<(), Error>| r.map(|()| Progress::Done);
        match call {
            KernelCall::Retype {
                untyped,
                kind,
                size_bits,
                dst,
            } => caps.retype_step(untyped, kind, size_bits, &[dst]),
            KernelCall::Copy { src, dst, mask } => done(caps.copy(src, dst, mask)),
            KernelCall::Mint {
                src,
                dst,
                mask,
                badge,
            } => done(caps.mint(src, dst, mask, badge)),
            KernelCall::CopyOwner { src, dst, mask } => done(caps.copy_owner(src, dst, mask)),
            KernelCall::MakeDomain {
                untyped,
                control,
                dst,
            } => done(caps.make_dma_domain(untyped, control, dst)),
            KernelCall::IssueDevice {
                control,
                group,
                dst,
            } => done(caps.issue_device(control, group, dst)),
            KernelCall::Attach { domain, device } => done(caps.attach(domain, device)),
            KernelCall::Detach { domain, device } => done(caps.detach_from(domain, device)),
            KernelCall::IssueHandler {
                control,
                untyped,
                device,
                span,
                core,
                dst,
            } => done(caps.issue_handler(control, untyped, device, span, core, dst)),
            KernelCall::SetNotification {
                handler,
                notification,
            } => done(caps.set_notification(handler, notification)),
            KernelCall::Ack { handler } => caps.ack(handler).map(|_| Progress::Done),
            KernelCall::Bind { grant, space, dst } => done(caps.bind_grant(grant, space, dst)),
            KernelCall::Move { src, dst } => done(caps.move_cap(src, dst)),
            KernelCall::Delete { slot, budget } => caps.delete(slot, budget),
            // A revoke belongs to the thread that makes the call, where
            // the model says which thread that is.
            KernelCall::Revoke { slot, budget } => match by {
                Some(thread) => caps.revoke_as(thread, slot, budget),
                None => caps.revoke(slot, budget),
            },
            KernelCall::Map {
                frame,
                space,
                access,
                grant,
            } => done(caps.map(frame, space, access, grant)),
            KernelCall::Unmap { frame } => done(caps.unmap(frame)),
            KernelCall::Seal { frame } => done(caps.seal(frame)),
            KernelCall::SetTrapPage {
                space,
                frame,
                dispatch,
            } => done(caps.set_trap_page(space, frame, dispatch)),
            KernelCall::Endorse { frame, grant, dst } => done(caps.endorse(frame, grant, dst)),
            KernelCall::MapTable { table, space } => done(caps.map_table(table, space)),
            KernelCall::UnmapTable { table } => done(caps.unmap_table(table)),
            KernelCall::MapLowerTable { table, space } => done(caps.map_lower_table(table, space)),
            KernelCall::MapTableUnder {
                table,
                space,
                under,
            } => {
                let under = caps.cap(under)?.ok_or(Error::EmptySlot)?.obj;
                done(caps.map_table_under(table, space, under))
            }
            KernelCall::MapUnder {
                frame,
                space,
                under,
            } => {
                let under = caps.cap(under)?.ok_or(Error::EmptySlot)?.obj;
                done(caps.map_at(frame, space, Some(under), Access::Write, None))
            }
            KernelCall::MapIn {
                frame,
                space,
                under,
                access,
                grant,
            } => {
                let under = caps.cap(under)?.ok_or(Error::EmptySlot)?.obj;
                done(caps.map_at(frame, space, Some(under), access, grant))
            }
            KernelCall::Send {
                via,
                src,
                moved,
                at,
                dst,
            } => {
                let give = if moved {
                    Give::Move
                } else {
                    Give::Copy(Rights::ALL)
                };
                done(
                    caps.send(via, &[(src, give)], at, &[dst], Accept::ANY)
                        .map(|_| ()),
                )
            }
            KernelCall::Call {
                via,
                item,
                more: [second, third],
                into,
                accept,
                deadline,
                budget,
            } => {
                // Only a thread calls: a core of which the model does
                // not say what it runs makes no such call.
                let caller = by.ok_or(Error::NotConfigured)?;
                let give = |moved| {
                    if moved {
                        Give::Move
                    } else {
                        Give::Copy(Rights::ALL)
                    }
                };
                let mut items = [(via, Give::Move); 3];
                let mut count = 0usize;
                let given = [item, second, third].into_iter().flatten();
                for (place, (slot, moved)) in items.iter_mut().zip(given) {
                    *place = (slot, give(moved));
                    count = count.saturating_add(1);
                }
                let items = items.get(..count).ok_or(Error::Internal)?;
                let taking: (&[SlotAddr], Accept) = (&[into], accept);
                caps.call_with(caller, via, items, taking, budget, (deadline, false))
            }
            KernelCall::Recv {
                at,
                reply,
                into,
                more: [second, third],
                accept,
                deadline,
                budget,
            } => {
                let receiver = by.ok_or(Error::NotConfigured)?;
                let mut slots = [into; 3];
                let mut count = 1usize;
                let further = [second, third].into_iter().flatten();
                for (place, slot) in slots.iter_mut().skip(1).zip(further) {
                    *place = slot;
                    count = count.saturating_add(1);
                }
                let slots = slots.get(..count).ok_or(Error::Internal)?;
                caps.recv_until(receiver, (at, reply), (slots, accept), budget, deadline)
            }
            KernelCall::Reply { reply, item, long } => {
                let item = item.map(|slot| (slot, Give::Copy(Rights::ALL)));
                // A long answer is a thread's: it comes from a buffer.
                let from = long.then(|| by.ok_or(Error::NotConfigured)).transpose()?;
                done(caps.reply_from(from, reply, item.as_slice()).map(|_| ()))
            }
            KernelCall::SendNow { via, budget, long } => {
                if long && by.is_none() {
                    return Err(Error::NotConfigured);
                }
                caps.send_from((by, long), via, &[], budget)
            }
            KernelCall::Signal { via } => done(caps.signal(via).map(|_| ())),
            // The thread's own state, then the capability it names
            // (kernel spec §6.1.2, the order of errors).
            KernelCall::SendBy { via, budget, long } => {
                let sender = by.ok_or(Error::NotConfigured)?;
                let root = caps.thread_root(sender).ok_or(Error::NotConfigured)?;
                let via = caps.resolve(root, via, Reach::Use)?;
                caps.send_from((Some(sender), long), via, &[], budget)
            }
            KernelCall::SignalBy { at } => {
                let signaller = by.ok_or(Error::NotConfigured)?;
                let root = caps.thread_root(signaller).ok_or(Error::NotConfigured)?;
                let via = caps.resolve(root, at, Reach::Use)?;
                done(caps.signal(via).map(|_| ()))
            }
            KernelCall::Wait { at } => {
                let waiter = by.ok_or(Error::NotConfigured)?;
                done(caps.wait_at(waiter, at).map(|_| ()))
            }
            KernelCall::WaitUntil { at, deadline } => {
                let waiter = by.ok_or(Error::NotConfigured)?;
                done(caps.wait_until(waiter, at, deadline).map(|_| ()))
            }
            KernelCall::CallUntil {
                via,
                deadline,
                budget,
                long,
            } => {
                let caller = by.ok_or(Error::NotConfigured)?;
                let sent = (deadline, long);
                caps.call_with(caller, via, &[], (&[], Accept::ANY), budget, sent)
            }
            KernelCall::RecvUntil {
                at,
                reply,
                deadline,
                budget,
            } => {
                let receiver = by.ok_or(Error::NotConfigured)?;
                caps.recv_until(receiver, (at, reply), (&[], Accept::ANY), budget, deadline)
            }
            KernelCall::SetRoot {
                thread,
                cnode,
                budget,
            } => caps.set_root(thread, cnode, budget),
            KernelCall::Suspend { thread } => done(caps.suspend(thread)),
            KernelCall::ReadRegisters { thread } => done(caps.read_registers(thread).map(|_| ())),
            KernelCall::WriteRegisters { thread, .. } => {
                done(caps.write_registers(thread).map(|_| ()))
            }
            KernelCall::ReadFaults { thread } => done(caps.read_faults(thread).map(|_| ())),
            KernelCall::Consumed { sched } => done(caps.consumed(sched).map(|_| ())),
            KernelCall::ReplyMeeting { reply } => done(caps.reply_meeting(reply).map(|_| ())),
            KernelCall::ReplyLost { reply } => done(caps.reply_lost(reply).map(|_| ())),
            KernelCall::InterruptTime { control } => done(caps.may_ask_interrupts(control)),
            KernelCall::ResumeThread { thread } => done(caps.resume(thread)),
            KernelCall::SetSpace { thread, space } => done(caps.set_space(thread, space)),
            KernelCall::SetBuffer { thread, frame } => done(caps.set_buffer(thread, frame)),
            KernelCall::SetFaultEndpoint {
                thread,
                endpoint,
                budget,
            } => caps.set_fault_endpoint(thread, endpoint, budget),
            KernelCall::BindNotification {
                thread,
                notification,
            } => done(caps.bind_notification(thread, notification)),
            KernelCall::Faulted { budget } => {
                let thread = by.ok_or(Error::NotConfigured)?;
                caps.faulted(thread, budget)
            }
            // Made as its two halves by `call`.
            KernelCall::ReplyRecv { .. } => Err(Error::Internal),
            KernelCall::Unbind { sched } => done(caps.unbind_sched(sched)),
            KernelCall::BindSched { thread, sched } => done(caps.bind_sched(thread, sched)),
            KernelCall::SetReserve { thread, sched } => done(caps.set_reserve(thread, sched)),
            KernelCall::SetSecond {
                control,
                first,
                second,
            } => done(caps.set_second(control, first, second)),
            KernelCall::SetNumber {
                control,
                sched,
                number,
            } => done(caps.set_number(control, sched, number)),
            KernelCall::SetPriority {
                thread,
                level,
                authority,
            } => done(caps.set_priority(thread, level, authority)),
            KernelCall::SetSchedPriority {
                control,
                sched,
                level,
                most,
            } => done(caps.set_sched_priority(control, sched, level, most)),
            KernelCall::Configure {
                control,
                sched,
                time,
            } => done(caps.configure_sched(control, sched, time)),
            KernelCall::ConfigureOn {
                control,
                sched,
                time,
                core,
            } => done(caps.configure_sched_on(control, sched, time, core)),
            KernelCall::ConfigureBudget {
                control,
                sched,
                budget,
                period,
                core,
            } => done(caps.configure_budget(control, sched, budget, period, core)),
        }
    }

    /// Take one step.
    ///
    /// # Errors
    /// `NotEnabled` if the step cannot happen in this state (nothing has
    /// changed then), `Internal` if the model is broken.
    pub fn step(&mut self, step: JoinStep) -> Result<JoinOutcome, JoinError> {
        if !self.queues {
            return self.step_as_told(step);
        }
        let idle = |m: &Self, core: usize| m.idle.get(core).copied().ok_or(JoinError::NotEnabled);
        let fpu = self.fpu;
        let ran = self.running;
        self.stood_down = 0;
        let (core, outcome) = match step {
            JoinStep::Dispatch { .. } => return Err(JoinError::NotEnabled),
            JoinStep::Take { core } => {
                let runs = self.running.get(core).is_some_and(Option::is_some);
                if idle(self, core)? != Idle::Awake || runs || self.is_waiting(core) {
                    return Err(JoinError::NotEnabled);
                }
                (Some(core), JoinOutcome::Stepped)
            }
            JoinStep::Halt { core } => {
                if idle(self, core)? != Idle::Set {
                    return Err(JoinError::NotEnabled);
                }
                *self.idle.get_mut(core).ok_or(JoinError::Internal)? = Idle::Halted;
                if !self.rules.halt_pair {
                    *self.told.get_mut(core).ok_or(JoinError::Internal)? = false;
                }
                return Ok(JoinOutcome::Stepped);
            }
            // The interrupt ends the halt, whether it came for a
            // record or for the queue; the core looks at both.
            JoinStep::Serve { core } => match idle(self, core)? {
                Idle::Set => return Err(JoinError::NotEnabled),
                Idle::Awake => {
                    let served = self.step_as_told(step);
                    let told = self.told.get_mut(core).ok_or(JoinError::Internal)?;
                    let told = core::mem::take(told);
                    if served.is_err() {
                        if !told {
                            return served;
                        }
                        // It came for a thread that has gone since,
                        // or that the core has taken already.
                        if !self.outranked(core) {
                            return Ok(JoinOutcome::Stepped);
                        }
                    }
                    (Some(core), JoinOutcome::Stepped)
                }
                Idle::Halted => {
                    let served = self.step_as_told(step);
                    if served.is_err() && !self.is_told(core) {
                        return served;
                    }
                    *self.idle.get_mut(core).ok_or(JoinError::Internal)? = Idle::Awake;
                    *self.told.get_mut(core).ok_or(JoinError::Internal)? = false;
                    (Some(core), JoinOutcome::Stepped)
                }
            },
            // A device's interrupt ends a halt as well, and the core
            // looks at its queue when it has seen to it.
            JoinStep::Arrive { core, .. } | JoinStep::Refused { core, .. } => {
                match idle(self, core)? {
                    Idle::Set => return Err(JoinError::NotEnabled),
                    Idle::Awake => (Some(core), self.step_as_told(step)?),
                    Idle::Halted => {
                        let arrived = self.step_as_told(step)?;
                        *self.idle.get_mut(core).ok_or(JoinError::Internal)? = Idle::Awake;
                        *self.told.get_mut(core).ok_or(JoinError::Internal)? = false;
                        (Some(core), arrived)
                    }
                }
            }
            JoinStep::Call { core, .. }
            | JoinStep::Touch { core, .. }
            | JoinStep::Resume { core }
            | JoinStep::Yield { core }
            | JoinStep::SaveFpu { core }
            | JoinStep::Trap { core, .. }
            | JoinStep::CachedTouch {
                core: Some(core), ..
            } => {
                if idle(self, core)? != Idle::Awake {
                    return Err(JoinError::NotEnabled);
                }
                (Some(core), self.step_as_told(step)?)
            }
            // The timer's interrupt, and the one that has the timer
            // set again, end a halt like any other; neither is taken
            // between the idle word and the halt.
            JoinStep::Expire { core } | JoinStep::Stray { core } | JoinStep::Retime { core } => {
                let at = idle(self, core)?;
                let due = match step {
                    JoinStep::Expire { .. } => {
                        self.armed(core).is_some_and(|a| a <= self.caps.now())
                    }
                    JoinStep::Stray { .. } => {
                        core < K && self.armed(core).is_none_or(|a| a > self.caps.now())
                    }
                    _ => self.is_retimed(core),
                };
                if at == Idle::Set || !due || self.is_waiting(core) {
                    return Err(JoinError::NotEnabled);
                }
                if matches!(step, JoinStep::Expire { .. } | JoinStep::Stray { .. }) {
                    let mine = u8::try_from(core).map_err(|_| JoinError::Internal)?;
                    self.caps.expire(mine).map_err(|_| JoinError::Internal)?;
                    // It has fired: it fires again only when set.
                    *self.armed.get_mut(core).ok_or(JoinError::Internal)? = None;
                    // A call that ended took back the time it had
                    // lent: the thread that ran on it runs on this
                    // core, where the lender's deadline is kept, and
                    // the core stops running it there and then
                    // (kernel spec §6.2, review finding C-L-1). So does
                    // a thread whose top table was taken, as at a call
                    // of its own (C-FW-3).
                    let reload = self.rules.reload_roots;
                    let run = self.running.get_mut(core).ok_or(JoinError::Internal)?;
                    if run.is_some_and(|r| {
                        !Self::runs(&self.caps, r) || (reload && !Self::rooted(&self.caps, r))
                    }) {
                        *run = None;
                    }
                }
                *self.retime.get_mut(core).ok_or(JoinError::Internal)? = false;
                if at == Idle::Halted {
                    *self.idle.get_mut(core).ok_or(JoinError::Internal)? = Idle::Awake;
                    *self.told.get_mut(core).ok_or(JoinError::Internal)? = false;
                }
                (Some(core), JoinOutcome::Stepped)
            }
            step => (None, self.step_as_told(step)?),
        };
        // The core was in the kernel and leaves it: what the thread
        // it took has run since the core last counted is taken from
        // the budget the core took it with (kernel spec §8.2),
        // whether the thread still runs there, and whatever it is
        // bound to by now. A thread whose budget has ended leaves
        // the core as by `Yield`. A touch of memory is no entry, and
        // a core that waits in a call counts when it leaves.
        let entered = !matches!(step, JoinStep::Touch { .. } | JoinStep::CachedTouch { .. });
        let mut ended_on = None;
        // A core in a call of its own that stopped running its
        // thread in this step counts here too: the rest of its call
        // is no thread's time (review finding C-B-6).
        let stood_down = |c: usize| {
            ran.get(c).copied().flatten().is_some()
                && self.running.get(c).copied().flatten().is_none()
        };
        // The time the core ran on: whoever has it at the end of the
        // step goes on with the core's turn (kernel spec §8.3), but
        // for a thread that gave its turn up or whose budget ended.
        let yields = matches!(step, JoinStep::Yield { .. }) && outcome == JoinOutcome::Stepped;
        let mut turn = core
            .filter(|_| !yields)
            .and_then(|c| ran.get(c).copied().flatten()?.sched);
        if let Some(core) = core.filter(|c| entered && (!self.is_waiting(*c) || stood_down(*c))) {
            let counting = self.counting.get(core).copied().flatten();
            if let Some((sched, born)) = counting {
                let now = self.caps.now();
                let since = self.since.get_mut(core).ok_or(JoinError::Internal)?;
                let spent = self.uncounted.get_mut(core).ok_or(JoinError::Internal)?;
                let used = now.saturating_sub(*since).saturating_sub(*spent);
                *since = now;
                *spent = 0;
                // What the call waited is the thread's own doing, also
                // what it has waited by now of a wait that goes on.
                let waited = self.waited.get_mut(core).ok_or(JoinError::Internal)?;
                let record = self.records.get_mut(core).and_then(Option::as_mut);
                let still = record.map_or(0, |r| {
                    let more = now.saturating_sub(r.at);
                    r.at = now;
                    more
                });
                let own = waited.saturating_add(still);
                *waited = 0;
                let ended = self
                    .caps
                    .charge_context(sched, born, (used, own))
                    .map_err(|_| JoinError::Internal)?;
                if let Some(owner) = self.cut_for.get(core).copied().flatten() {
                    self.caps
                        .owes_for_cut(owner, (sched, born), used)
                        .map_err(|_| JoinError::Internal)?;
                }
                let run = self.running.get_mut(core).ok_or(JoinError::Internal)?;
                if ended {
                    *run = None;
                    turn = None;
                    ended_on = Some((sched, born));
                }
                let goes_on = run.and_then(|r| self.caps.cut_for(r.thread, (sched, born)));
                *self.cut_for.get_mut(core).ok_or(JoinError::Internal)? = goes_on;
                if run.is_none() {
                    *self.counting.get_mut(core).ok_or(JoinError::Internal)? = None;
                }
            }
        }
        // A thread a core stopped running joins behind whatever the
        // step made ready, if it does not go on with the turn.
        for (core, was) in ran.iter().enumerate() {
            let Some(was) = was else { continue };
            let still = self.running.get(core).copied().flatten();
            if still.is_none_or(|now| now.thread != was.thread) {
                let there = self.caps.objs.get(usize::from(was.thread.0));
                if there.is_some_and(|o| o.born == was.thread_born) {
                    self.caps
                        .left_core(was.thread)
                        .map_err(|_| JoinError::Internal)?;
                }
            }
        }
        // The same for the thread that has the time whose budget
        // ended, where that is another by now.
        if let Some(t) = ended_on.and_then(|on| self.caps.holder_of(on)) {
            self.caps.left_core(t).map_err(|_| JoinError::Internal)?;
        }
        self.settle(core, &fpu, entered, turn)?;
        Ok(outcome)
    }

    /// With queues, the end of every step: the threads that became
    /// ready join their queues, the core that acted takes its queue's
    /// head if it has come to run nothing, and the cores that have
    /// something new to look at are told.
    fn settle(
        &mut self,
        actor: Option<usize>,
        before: &[Option<(ObjId, u64)>; K],
        entered: bool,
        turn: Option<(ObjId, u64)>,
    ) -> Result<(), JoinError> {
        let turn = actor.zip(turn);
        let mut gained = self.make_ready(turn)?;
        // Whether the core was in the kernel: for what it did, or to
        // look at its queue after touching memory with nothing to
        // run.
        let mut entered = entered;
        if let Some(core) = actor {
            let awake = self.idle.get(core).is_some_and(|i| *i == Idle::Awake);
            // One of a higher level takes the core at once. The thread
            // that is put off has not ended its turn.
            if awake && entered && !self.is_waiting(core) && self.outranked(core) {
                let run = self.running.get_mut(core).ok_or(JoinError::Internal)?;
                let run = run.take().ok_or(JoinError::Internal)?;
                *self.counting.get_mut(core).ok_or(JoinError::Internal)? = None;
                *self.cut_for.get_mut(core).ok_or(JoinError::Internal)? = None;
                self.caps
                    .left_core(run.thread)
                    .map_err(|_| JoinError::Internal)?;
                self.make_ready(run.sched.map(|on| (core, on)))?;
            }
            let runs = self.running.get(core).is_some_and(Option::is_some);
            if awake && !runs && !self.is_waiting(core) {
                self.take(core)?;
                entered = true;
            }
            // A call that did not have to wait left its answer with
            // the thread that made it, which is on the core: it goes
            // to its registers now, and is kept no longer.
            if let Some(run) = self.running.get(core).copied().flatten() {
                self.caps
                    .deliver(run.thread)
                    .map_err(|_| JoinError::Internal)?;
            }
        }
        // Registers that left a core: the thread may be at the head
        // of another core's queue, which could not run it until now
        // (review finding C-S1-2).
        for (core, was) in before.iter().enumerate() {
            let Some((t, _)) = was.filter(|was| self.fpu.get(core) != Some(&Some(*was))) else {
                continue;
            };
            if let Some(home) = self.caps.queued_on(t).filter(|h| usize::from(*h) != core) {
                gained |= 1u64.checked_shl(u32::from(home)).unwrap_or(0);
            }
        }
        for core in 0..K {
            let bit = u32::try_from(core).ok().and_then(|c| 1u64.checked_shl(c));
            let has = bit.is_some_and(|bit| gained & bit != 0);
            // A core that waits in a call looks when it leaves it.
            let higher = self.rules.tell_higher && self.outranked(core) && !self.is_waiting(core);
            if (has && self.rules.tell_idle && self.is_idle(core)) || higher {
                *self.told.get_mut(core).ok_or(JoinError::Internal)? = true;
            }
        }
        // The timers. The core that was in the kernel sets its own
        // before it leaves (a touch of memory by a thread is no
        // entry, and sets nothing) (one that stays, waiting in its call for
        // the others, sets it when that is over); another whose
        // earliest deadline this step made earlier is told, and sets
        // its own when it hears, unless it waits in a call as well.
        for core in 0..K {
            let want = self.wants(core);
            let stays = self.is_waiting(core);
            let armed = self.armed.get_mut(core).ok_or(JoinError::Internal)?;
            if actor == Some(core) && entered {
                if self.rules.arm_own && !stays {
                    *armed = want;
                }
            } else if want.is_some_and(|w| armed.is_none_or(|a| w < a))
                && !stays
                && self.rules.tell_timer
            {
                *self.retime.get_mut(core).ok_or(JoinError::Internal)? = true;
            }
        }
        Ok(())
    }

    /// The threads that can run and that no core runs join their
    /// queues; the one that has the time of a core's `turn` at the front
    /// of its level, if it is that core's queue. Returns the cores
    /// whose queues gained one, a bit each.
    fn make_ready(&mut self, turn: Option<(usize, (ObjId, u64))>) -> Result<u64, JoinError> {
        let running = self.running;
        let runs = |t: ObjId| running.iter().flatten().any(|r| r.thread == t);
        let keeps =
            turn.and_then(|(core, on)| Some((u8::try_from(core).ok()?, self.caps.holder_of(on)?)));
        self.caps
            .make_ready(runs, keeps)
            .map_err(|_| JoinError::Internal)
    }

    /// The thread the core takes next: the first of its queue, passing
    /// over one whose registers are still on the core it last ran on,
    /// which tells this one when it has saved them.
    fn next_of(&self, core: usize) -> Option<ObjId> {
        let mine = u8::try_from(core).ok()?;
        self.caps.first_of(mine, |t| {
            let mut elsewhere = self.fpu.iter().enumerate().filter(|(k, _)| *k != core);
            !elsewhere.any(|(_, f)| f.is_some_and(|(owner, _)| owner == t))
        })
    }

    /// Whether the core runs a thread below the one it would take.
    fn outranked(&self, core: usize) -> bool {
        let level = |t: ObjId| self.caps.priority_of(t).map(|(level, _)| level);
        let run = self.running.get(core).copied().flatten();
        run.zip(self.next_of(core))
            .is_some_and(|(r, next)| level(r.thread) < level(next))
    }

    /// A core that runs nothing looks at its queue.
    fn take(&mut self, core: usize) -> Result<(), JoinError> {
        // A thread with nowhere to run (no address space, or one with
        // no top table) is stopped where it would have run; the next
        // is looked at. Each look takes one thread out of the queue.
        for _ in 0..=O {
            let Some(t) = self.next_of(core) else {
                break;
            };
            // Enough for one hold of the lock: the core stays as it
            // is, running nothing, and looks again (`Take`).
            if self.rules.bounded_take && self.stood_down >= MOST_STOOD_DOWN {
                return Ok(());
            }
            // One that owes turns of its level lets the others there
            // go first.
            let fpu = self.fpu;
            let may = |t: ObjId| {
                let mut elsewhere = fpu.iter().enumerate().filter(|(k, _)| *k != core);
                !elsewhere.any(|(_, f)| f.is_some_and(|(owner, _)| owner == t))
            };
            let whose = self.caps.whose_turn(t, may);
            let whose = whose.map_err(|_| JoinError::Internal)?;
            self.make_ready(None)?;
            let Some(t) = whose else {
                return Ok(());
            };
            let root = self
                .caps
                .thread_space(t)
                .and_then(|space| self.caps.objs.get(usize::from(space.0)))
                .and_then(|o| o.table);
            if root.is_none() {
                self.caps.stand_down(t).map_err(|_| JoinError::Internal)?;
                self.stood_down = self.stood_down.saturating_add(1);
                self.make_ready(None)?;
                continue;
            }
            self.run_thread(core, t)?;
            // How its last wait ended is in its registers now, which
            // are this core's: it is delivered once.
            self.caps.deliver(t).map_err(|_| JoinError::Internal)?;
            self.make_ready(None)?;
            return Ok(());
        }
        *self.fpu.get_mut(core).ok_or(JoinError::Internal)? = None;
        *self.idle.get_mut(core).ok_or(JoinError::Internal)? = Idle::Set;
        Ok(())
    }

    /// The core runs the thread from now on: the root of its address
    /// space and its registers are loaded.
    fn run_thread(&mut self, core: usize, t: ObjId) -> Result<(), JoinError> {
        let space = self.caps.thread_space(t).ok_or(JoinError::NotEnabled)?;
        // Nothing runs in an address space with no top table:
        // there is no root to load.
        let root = self
            .caps
            .objs
            .get(usize::from(space.0))
            .and_then(|o| o.table)
            .ok_or(JoinError::NotEnabled)?;
        // Not while another core still has its floating-point
        // registers loaded, which a core that runs it has.
        let elsewhere = self.fpu.iter().enumerate();
        let loaded = elsewhere
            .filter(|(k, _)| *k != core)
            .any(|(_, f)| f.is_some_and(|(owner, _)| owner == t));
        let idle = self.running.get(core).is_some_and(Option::is_none);
        if !self.caps.can_run(t) || loaded || !idle {
            return Err(JoinError::NotEnabled);
        }
        let born = |id: ObjId| self.caps.objs.get(usize::from(id.0)).map(|o| o.born);
        let run = Run {
            thread: t,
            thread_born: born(t).ok_or(JoinError::Internal)?,
            space,
            space_born: born(space).ok_or(JoinError::Internal)?,
            root,
            time: Self::counted(&self.caps, t),
            sched: if self.queues {
                self.caps.objs.get(usize::from(t.0)).and_then(|o| o.sched)
            } else {
                None
            },
        };
        // A period of its budget starts, if none runs, and the core
        // counts from now.
        self.caps.begins(t).map_err(|_| JoinError::Internal)?;
        // Time that is lent: its lenders' deadlines are kept on the
        // core that runs the thread that has it (kernel spec §6.2a).
        if let Some(sched) = self.caps.sched_of(t) {
            let on = u8::try_from(core).map_err(|_| JoinError::Internal)?;
            self.caps
                .lenders_follow(sched, on)
                .map_err(|_| JoinError::Internal)?;
        }
        *self.since.get_mut(core).ok_or(JoinError::Internal)? = self.caps.now();
        *self.uncounted.get_mut(core).ok_or(JoinError::Internal)? = 0;
        *self.waited.get_mut(core).ok_or(JoinError::Internal)? = 0;
        *self.counting.get_mut(core).ok_or(JoinError::Internal)? =
            run.time.map(|(sched, born, ..)| (sched, born));
        *self.cut_for.get_mut(core).ok_or(JoinError::Internal)? = run
            .time
            .and_then(|(sched, born, ..)| self.caps.cut_for(t, (sched, born)));
        *self.running.get_mut(core).ok_or(JoinError::Internal)? = Some(run);
        // The registers of whatever ran here before are saved to
        // its thread, and this thread's are loaded.
        *self.fpu.get_mut(core).ok_or(JoinError::Internal)? = Some((t, run.thread_born));
        Ok(())
    }

    /// A step of the cores as they are told what to run.
    fn step_as_told(&mut self, step: JoinStep) -> Result<JoinOutcome, JoinError> {
        match step {
            JoinStep::Take { .. }
            | JoinStep::Halt { .. }
            | JoinStep::Expire { .. }
            | JoinStep::Stray { .. }
            | JoinStep::Retime { .. } => Err(JoinError::NotEnabled),
            JoinStep::Advance { to } => {
                self.caps.advance(to).map_err(|_| JoinError::NotEnabled)?;
                Ok(JoinOutcome::Stepped)
            }
            JoinStep::Uncount { core, by } => {
                if core >= K || !self.queues {
                    return Err(JoinError::NotEnabled);
                }
                let counts = self.counting.get(core).copied().flatten().is_some();
                if counts && !self.is_waiting(core) {
                    let since = self.since.get(core).copied().ok_or(JoinError::Internal)?;
                    let most = self.caps.now().saturating_sub(since);
                    let spent = self.uncounted.get_mut(core).ok_or(JoinError::Internal)?;
                    *spent = spent.saturating_add(by).min(most);
                }
                Ok(JoinOutcome::Stepped)
            }
            JoinStep::Call { core, call } => {
                if core >= K || self.is_waiting(core) {
                    return Err(JoinError::NotEnabled);
                }
                // At kernel entry, under the lock: a thread that a call
                // already made has stopped makes no call of its own. The
                // core stops running it, which is what it was asked to do
                // (review finding C41-1: otherwise a suspended thread
                // could resume itself before its core answered).
                let reload = self.rules.reload_roots;
                let run = self.running.get_mut(core).ok_or(JoinError::Internal)?;
                if run.is_some_and(|r| {
                    !Self::runs(&self.caps, r) || (reload && !Self::rooted(&self.caps, r))
                }) {
                    *run = None;
                    return Ok(JoinOutcome::Fault);
                }
                let outcome = self.call(core, call);
                // The caller is in the kernel: if its own thread can no
                // longer run, it stops running it there and then, and
                // drops the floating-point state of a thread that is gone.
                let run = self.running.get_mut(core).ok_or(JoinError::Internal)?;
                if run.is_some_and(|r| {
                    !Self::runs(&self.caps, r) || (reload && !Self::rooted(&self.caps, r))
                }) {
                    *run = None;
                }
                let fpu = self.fpu.get_mut(core).ok_or(JoinError::Internal)?;
                if fpu.is_some_and(|(t, born)| !Self::named(&self.caps, t, born)) {
                    *fpu = None;
                }
                outcome
            }
            JoinStep::Trap { core, from_page } => {
                if core >= K || self.is_waiting(core) {
                    return Err(JoinError::NotEnabled);
                }
                let reload = self.rules.reload_roots;
                let run = self.running.get_mut(core).ok_or(JoinError::Internal)?;
                let Some(r) = *run else {
                    return Err(JoinError::NotEnabled);
                };
                // The stopped check comes first, as for a call: a thread
                // that was stopped made no trap that counts, and makes
                // it again when it next runs (review finding C41-1).
                if !Self::runs(&self.caps, r) || (reload && !Self::rooted(&self.caps, r)) {
                    *run = None;
                    return Ok(JoinOutcome::Fault);
                }
                let space = self.caps.obj(r.space).map_err(|_| JoinError::Internal)?;
                Ok(match space.trap {
                    Some(_) if from_page => JoinOutcome::TrapCall,
                    Some((_, _, true)) => JoinOutcome::TrapDispatch,
                    _ => JoinOutcome::TrapFault,
                })
            }
            JoinStep::SaveFpu { core } => {
                if core >= K || self.is_waiting(core) {
                    return Err(JoinError::NotEnabled);
                }
                // Not those of the thread it is running: they are in use.
                if self.running.get(core).is_some_and(Option::is_some) {
                    return Err(JoinError::NotEnabled);
                }
                match self.fpu.get_mut(core).and_then(Option::take) {
                    Some(_) => Ok(JoinOutcome::Stepped),
                    None => Err(JoinError::NotEnabled),
                }
            }
            JoinStep::Dispatch { core, thread } => {
                if core >= K || self.is_waiting(core) {
                    return Err(JoinError::NotEnabled);
                }
                let found = self.caps.cap(thread).ok().flatten();
                let Some(t) = found.filter(|c| c.kind == Kind::Thread).map(|c| c.obj) else {
                    return Err(JoinError::NotEnabled);
                };
                self.run_thread(core, t)?;
                Ok(JoinOutcome::Stepped)
            }
            JoinStep::Yield { core } => {
                if core >= K || self.is_waiting(core) {
                    return Err(JoinError::NotEnabled);
                }
                let run = self.running.get_mut(core).and_then(Option::take);
                let r = run.ok_or(JoinError::NotEnabled)?;
                // A thread that was stopped yielded nothing, as it
                // made no call: it goes from the core for having been
                // stopped, its turn still its own, and yields when it
                // next runs (review finding C-FW-1).
                let stopped = !Self::runs(&self.caps, r)
                    || (self.rules.reload_roots && !Self::rooted(&self.caps, r));
                Ok(if stopped {
                    JoinOutcome::Fault
                } else {
                    JoinOutcome::Stepped
                })
            }
            JoinStep::Touch { core, slot } => {
                if core >= K || self.is_waiting(core) {
                    return Err(JoinError::NotEnabled);
                }
                let Some((t, true, w)) = Self::entry(&self.caps, slot) else {
                    return Ok(JoinOutcome::Fault);
                };
                if t.dma {
                    return Ok(JoinOutcome::Fault);
                }
                // A core that runs a thread reaches what is mapped in
                // that thread's address space and nothing else.
                let run = self.running.get(core).copied().flatten();
                if run.is_some_and(|r| (r.space, r.space_born) != (t.space, t.space_born)) {
                    return Ok(JoinOutcome::Fault);
                }
                *self.walks.get_mut(core).ok_or(JoinError::Internal)? = Some(w);
                Self::load(self.tlbs.get_mut(core).ok_or(JoinError::Internal)?, t)
            }
            JoinStep::DeviceTouch { slot } => {
                let Some((t, true, w)) = Self::entry(&self.caps, slot) else {
                    return Ok(JoinOutcome::Fault);
                };
                if !t.dma {
                    return Ok(JoinOutcome::Fault);
                }
                // A device asks: the IOMMU reads the device's entry,
                // unless it remembers one. The step stands for any
                // device that can get through to this domain, so every
                // device attached to it is read; one the IOMMU still
                // remembers this domain for, attached or not, gets
                // through as well.
                let domain = (t.space, t.space_born);
                for id in 0..O {
                    let id = ObjId(u16::try_from(id).map_err(|_| JoinError::Internal)?);
                    let Some(group) = self.caps.group_of(id) else {
                        continue;
                    };
                    if self.caps.obj(id).is_ok_and(|o| o.attached == Some(domain)) {
                        *self
                            .iodev
                            .get_mut(usize::from(group))
                            .ok_or(JoinError::Internal)? = Some(domain);
                    }
                }
                if !self.iodev.iter().flatten().any(|d| *d == domain) {
                    return Ok(JoinOutcome::Fault);
                }
                self.iowalk = Some(w);
                Self::load(&mut self.iotlb, t)
            }
            JoinStep::CachedTouch { core, slot } => {
                if core.is_some_and(|c| c >= K || self.is_waiting(c)) {
                    return Err(JoinError::NotEnabled);
                }
                let cached = match core {
                    Some(c) => self.walks.get(c).copied().flatten(),
                    None => self.iowalk,
                };
                let (Some(c), Some((t, _, w))) = (cached, Self::entry(&self.caps, slot)) else {
                    return Ok(JoinOutcome::Fault);
                };
                // The entry is read where the pointer leads: in this
                // table, if the mapping is still written there.
                if (c.table, c.table_born) != (w.table, w.table_born) || t.dma != core.is_none() {
                    return Ok(JoinOutcome::Fault);
                }
                // The IOMMU walks for a device it remembers that
                // domain for, and for no other.
                let domain = (c.space, c.space_born);
                if core.is_none() && !self.iodev.iter().flatten().any(|d| *d == domain) {
                    return Ok(JoinOutcome::Fault);
                }
                // It is a translation of the address space the pointer
                // was remembered for, whatever the kernel thinks now.
                let t = Translation {
                    space: c.space,
                    space_born: c.space_born,
                    ..t
                };
                match core {
                    Some(c) => Self::load(self.tlbs.get_mut(c).ok_or(JoinError::Internal)?, t),
                    None => Self::load(&mut self.iotlb, t),
                }
            }
            JoinStep::Fire { group, index } => {
                // A device can name no index beyond its table; and it
                // raises a line that is its own.
                let line = self.caps.is_line(group, index);
                let named = Some(index).filter(|i| line || *i < crate::irq::ENTRIES);
                let Some(handler) = named.and_then(|i| self.caps.handler_for(group, i)) else {
                    return Err(JoinError::NotEnabled);
                };
                let irq = self.caps.irq_of(handler).ok_or(JoinError::Internal)?;
                // The controller goes by what a line is set to now:
                // the IOMMU has no part in it.
                if line {
                    return self.fly(irq.core, irq.vector);
                }
                let born = self
                    .caps
                    .objs
                    .get(usize::from(handler.0))
                    .ok_or(JoinError::Internal)?
                    .born;
                let entry = Entry {
                    group,
                    index,
                    handler: (handler, born),
                    core: irq.core,
                    vector: irq.vector,
                };
                let same =
                    |e: &Option<Entry>| e.is_some_and(|e| e.group == group && e.index == index);
                let at = self
                    .ioirq
                    .iter()
                    .position(same)
                    .or_else(|| self.ioirq.iter().position(Option::is_none))
                    .unwrap_or(0);
                *self.ioirq.get_mut(at).ok_or(JoinError::Internal)? = Some(entry);
                self.fly(irq.core, irq.vector)
            }
            JoinStep::CachedFire { group, index } => {
                let mut entries = self.ioirq.iter().flatten();
                let Some(e) = entries.find(|e| e.group == group && e.index == index) else {
                    return Err(JoinError::NotEnabled);
                };
                self.fly(e.core, e.vector)
            }
            JoinStep::Arrive { core, vector } => {
                if core >= K || self.is_waiting(core) || !self.is_flying(core, vector) {
                    return Err(JoinError::NotEnabled);
                }
                let bit = 1u8
                    .checked_shl(u32::from(vector))
                    .ok_or(JoinError::Internal)?;
                *self.flying.get_mut(core).ok_or(JoinError::Internal)? &= !bit;
                let row = self.slots.get(core).ok_or(JoinError::Internal)?;
                let Some((handler, born)) = row.get(usize::from(vector)).copied().flatten() else {
                    // Nobody's: counted and acknowledged.
                    return Ok(JoinOutcome::Stepped);
                };
                let o = self
                    .caps
                    .objs
                    .get(usize::from(handler.0))
                    .ok_or(JoinError::Internal)?;
                if o.kind != Some(Kind::IrqHandler) || o.born != born {
                    return Err(JoinError::Internal);
                }
                // Under the lock, the kernel finds whether the handler
                // is still bound here and has somewhere to deliver.
                let bound = o
                    .irq
                    .is_some_and(|i| usize::from(i.core) == core && i.vector == vector);
                let delivers = self.caps.handler_delivers(handler);
                if bound && delivers {
                    self.caps.arrive(handler).map_err(|_| JoinError::Internal)?;
                }
                Ok(JoinOutcome::Stepped)
            }
            JoinStep::Refused { core, groups } => {
                if core >= K || self.is_waiting(core) {
                    return Err(JoinError::NotEnabled);
                }
                for group in 0..64u16 {
                    if groups & 1u64 << group != 0 {
                        self.caps.refused(group).map_err(|_| JoinError::Internal)?;
                    }
                }
                Ok(JoinOutcome::Stepped)
            }
            JoinStep::IommuServe => self.iommu_serve(None),
            JoinStep::IommuServeTo { serial } => self.iommu_serve(Some(serial)),
            JoinStep::Serve { core } => {
                let newest = self.newest(Some(core));
                let tlb = self.tlbs.get_mut(core).ok_or(JoinError::NotEnabled)?;
                let walk = self.walks.get_mut(core).ok_or(JoinError::NotEnabled)?;
                let run = self.running.get_mut(core).ok_or(JoinError::NotEnabled)?;
                let fpu = self.fpu.get_mut(core).ok_or(JoinError::NotEnabled)?;
                let slots = self.slots.get_mut(core).ok_or(JoinError::NotEnabled)?;
                let mut any = false;
                // Whether the core is in a call of its own.
                let waits_here = self.records.get(core).is_some_and(Option::is_some);
                for record in self.records.iter_mut().flatten() {
                    let serial = record.serial;
                    let Some(flag) = record.waiting.get_mut(core) else {
                        return Err(JoinError::Internal);
                    };
                    if !*flag || newest.is_some_and(|n| n != serial) {
                        continue;
                    }
                    *flag = false;
                    any = true;
                    for held in tlb.iter_mut() {
                        if held.is_some_and(|t| record.covers(&t)) {
                            *held = None;
                        }
                    }
                    if walk.is_some_and(|w| record.forgets(&w)) {
                        *walk = None;
                    }
                    // Its vectors are no longer for a handler the
                    // record names.
                    for slot in slots.iter_mut() {
                        if slot.is_some_and(|(h, born)| record.names_handler(h, born)) {
                            *slot = None;
                        }
                    }
                    // It stops running a thread the record names, and
                    // any thread in an address space that is gone.
                    // The root it had loaded is not loaded again: the next
                    // dispatch reads the top table from the address space.
                    // (Without the rule, only a thread whose address
                    // space is gone stops.)
                    let reload = self.rules.reload_roots;
                    let caps = &self.caps;
                    if run.is_some_and(|r| {
                        record.names_thread(r.thread, r.thread_born)
                            || (record.names_space(r.space, r.space_born)
                                && (reload || caps.caps_to(r.space) == 0))
                            || (reload && record.names_table(r.root.0, r.root.1))
                    }) {
                        *run = None;
                    }
                    // And saves or drops the registers of a named
                    // thread: but a core that waits in a call of its
                    // own keeps those of a thread that still has a
                    // capability until the call is over, so that the
                    // call's status reaches them and nobody runs the
                    // thread past its trap meanwhile (review finding
                    // C-R-5).
                    let kept = |t, born| waits_here && Self::named(caps, t, born);
                    if fpu.is_some_and(|(t, born)| record.names_thread(t, born) && !kept(t, born)) {
                        *fpu = None;
                    }
                }
                // Asked for the registers it has loaded: if it runs
                // no thread they are in no thread's use, and go home.
                // Not while it waits in a call of its own, whose
                // answer goes where the registers are (review finding
                // C-R-3): whoever asked asks again.
                let asked = self.asked.get_mut(core).ok_or(JoinError::NotEnabled)?;
                if core::mem::take(asked) {
                    any = true;
                    if run.is_none() && !waits_here {
                        *fpu = None;
                    }
                }
                if any {
                    Ok(JoinOutcome::Stepped)
                } else {
                    Err(JoinError::NotEnabled)
                }
            }
            JoinStep::Resume { core } => {
                // Its own record goes last: first it answers the others'.
                let owes = self
                    .records
                    .iter()
                    .flatten()
                    .any(|r| r.waiting.get(core).copied() == Some(true));
                if owes && self.rules.answer_in_order {
                    return Err(JoinError::NotEnabled);
                }
                let place = self.records.get_mut(core).ok_or(JoinError::NotEnabled)?;
                let Some(record) = place.filter(|r| !r.active()) else {
                    return Err(JoinError::NotEnabled);
                };
                *place = None;
                let now = self.caps.now();
                let waited = self.waited.get_mut(core).ok_or(JoinError::Internal)?;
                *waited = waited.saturating_add(now.saturating_sub(record.at));
                if self.rules.hold_frames {
                    for m in record.mappings.iter().flatten() {
                        self.caps.let_go(m.frame).map_err(|_| JoinError::Internal)?;
                    }
                }
                let held = record
                    .tables
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.is_some());
                for (id, _) in held.filter(|_| self.rules.hold_tables) {
                    let id = u16::try_from(id).map_err(|_| JoinError::Internal)?;
                    self.caps
                        .let_go(ObjId(id))
                        .map_err(|_| JoinError::Internal)?;
                }
                let named = record
                    .spaces
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.is_some());
                for (id, _) in named.filter(|_| self.rules.hold_spaces) {
                    let id = u16::try_from(id).map_err(|_| JoinError::Internal)?;
                    self.caps
                        .let_go(ObjId(id))
                        .map_err(|_| JoinError::Internal)?;
                }
                let stopped = record
                    .threads
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.is_some());
                for (id, _) in stopped.filter(|_| self.rules.hold_threads) {
                    let id = u16::try_from(id).map_err(|_| JoinError::Internal)?;
                    self.caps
                        .let_go(ObjId(id))
                        .map_err(|_| JoinError::Internal)?;
                }
                let unbound = record.handlers.iter().enumerate();
                for (id, _) in unbound.filter(|(_, h)| h.is_some()) {
                    let id = u16::try_from(id).map_err(|_| JoinError::Internal)?;
                    self.caps
                        .let_go(ObjId(id))
                        .map_err(|_| JoinError::Internal)?;
                }
                Ok(match record.then {
                    Progress::Done => JoinOutcome::Done,
                    Progress::Preempted => JoinOutcome::Preempted,
                })
            }
        }
    }

    /// An interrupt is on its way to the core at the vector.
    fn fly(&mut self, core: u8, vector: u8) -> Result<JoinOutcome, JoinError> {
        let bit = 1u8
            .checked_shl(u32::from(vector))
            .ok_or(JoinError::Internal)?;
        // A core this machine does not have: the interrupt goes
        // nowhere.
        if let Some(flying) = self.flying.get_mut(usize::from(core)) {
            *flying |= bit;
        }
        Ok(JoinOutcome::Stepped)
    }

    /// Each bound handler is the one its core's page names for its
    /// vector: written under the lock by the call that made it.
    fn bind_slots(&mut self) -> Result<(), JoinError> {
        for (id, o) in self.caps.objs.iter().enumerate() {
            let Some(irq) = o.irq.filter(|_| o.kind == Some(Kind::IrqHandler)) else {
                continue;
            };
            // One for refused accesses has no vector.
            if irq.of_refusals() {
                continue;
            }
            let id = ObjId(u16::try_from(id).map_err(|_| JoinError::Internal)?);
            let Some(row) = self.slots.get_mut(usize::from(irq.core)) else {
                continue;
            };
            let slot = row
                .get_mut(usize::from(irq.vector))
                .ok_or(JoinError::Internal)?;
            *slot = Some((id, o.born));
        }
        Ok(())
    }

    /// The IOMMU answers: every record that waits for it, or with a
    /// serial number given those up to it. With the rule of order off,
    /// a serial number answers that one record alone, and with none
    /// given the newest alone.
    fn iommu_serve(&mut self, to: Option<u64>) -> Result<JoinOutcome, JoinError> {
        let mut any = false;
        let in_order = self.rules.answer_in_order;
        let newest = self.newest(None);
        for record in self.records.iter_mut().flatten() {
            let chosen = match to {
                Some(serial) if in_order => record.serial <= serial,
                Some(serial) => record.serial == serial,
                None => newest.is_none_or(|n| n == record.serial),
            };
            if !record.iommu || !chosen {
                continue;
            }
            record.iommu = false;
            any = true;
            for held in &mut self.iotlb {
                if held.is_some_and(|t| record.covers(&t)) {
                    *held = None;
                }
            }
            if self.iowalk.is_some_and(|w| record.forgets(&w)) {
                self.iowalk = None;
            }
            for entry in &mut self.ioirq {
                if entry.is_some_and(|e| record.names_handler(e.handler.0, e.handler.1)) {
                    *entry = None;
                }
            }
            // The entry of each device named, and of every device the
            // IOMMU remembered a domain for that the record names
            // because it is gone.
            for (group, remembered) in self.iodev.iter_mut().enumerate() {
                let gone = remembered.is_some_and(|(domain, born)| {
                    record.names_space(domain, born)
                        && !self.caps.objs.get(usize::from(domain.0)).is_some_and(|o| {
                            o.kind == Some(Kind::DmaDomain) && o.born == born && o.caps != 0
                        })
                });
                if record.names_group(group) || gone {
                    *remembered = None;
                }
            }
        }
        if any {
            Ok(JoinOutcome::Stepped)
        } else {
            Err(JoinError::NotEnabled)
        }
    }

    /// With the rule on, `None`: a party answers every record. With it
    /// off, the newest record that waits for the party (a core, or the
    /// IOMMU), which is then the only one it answers.
    fn newest(&self, core: Option<usize>) -> Option<u64> {
        if self.rules.answer_in_order {
            return None;
        }
        self.records
            .iter()
            .flatten()
            .filter(|r| match core {
                Some(c) => r.waiting.get(c).copied() == Some(true),
                None => r.iommu,
            })
            .map(|r| r.serial)
            .max()
    }

    fn load(
        tlb: &mut [Option<Translation>; TLB],
        t: Translation,
    ) -> Result<JoinOutcome, JoinError> {
        // The same entry of the same table is one translation to the
        // hardware, whatever has become of the tables above since it
        // was first read: the one held stays, with the way it came.
        let entry = |t: Translation| Translation {
            above: [None; ABOVE],
            ..t
        };
        if tlb.iter().flatten().any(|held| entry(*held) == entry(t)) {
            return Ok(JoinOutcome::Loaded);
        }
        // Into a free place, or over the oldest.
        tlb.rotate_left(1);
        *tlb.last_mut().ok_or(JoinError::Internal)? = Some(t);
        Ok(JoinOutcome::Loaded)
    }

    /// The mappings the call takes away that some party may still hold a
    /// translation of, up to a record's worth, and how many there are in
    /// all: the live ones, and those that already lead nowhere (their
    /// table or address space is gone) while the record that says so is
    /// unanswered. The second kind is named again by this call's own
    /// record, so the call does its work now and the frame is held, and
    /// nothing the other side does afterwards can hold the call back
    /// (review finding C25-1 and its follow-up).
    fn removed(
        &self,
        before: &State<O, CN>,
        after: &State<O, CN>,
        own: &Naming<O>,
    ) -> ([Option<Translation>; ROOM], [bool; ROOM], usize) {
        let mut out = [None; ROOM];
        let mut placed = [false; ROOM];
        let mut count: usize = 0;
        for (_, t, live) in Self::recorded(before) {
            // A mapping is taken away with its capability and in no other
            // way. A table that goes, at whatever level, takes no mapping
            // out of the capabilities: the record that names the table
            // tells of everything in it, and each mapping is named when
            // its own capability goes (a table of the last level has 512
            // entries, and the kernel cannot name them in one step).
            let entry = |t: Translation| Translation {
                above: [None; ABOVE],
                ..t
            };
            if Self::recorded(after).any(|(_, other, _)| entry(other) == entry(t)) {
                continue;
            }
            // Told of by a record some party has yet to answer, or by
            // what this same call has named in its earlier steps.
            let gone = Self::space_gone_in(before, &t);
            let told = self.active().any(|r| r.tells_of(&t, gone))
                || tells(&own.mappings, &own.spaces, &own.tables, &t, gone);
            let reachable = live || (self.rules.dead_waits && told);
            if !reachable {
                continue;
            }
            let places = out.iter_mut().zip(placed.iter_mut());
            if let Some((free, was_live)) = places.into_iter().find(|(r, _)| r.is_none()) {
                *free = Some(t);
                *was_live = live;
            }
            count = count.saturating_add(1);
        }
        (out, placed, count)
    }

    /// Run the call on a copy, a step at a time, and write the record
    /// as the kernel does (columen-core.md §4c): each step adds what it
    /// takes away, what the call has named so far counts like a record
    /// some party has yet to answer, and a `Delete`, `Revoke`,
    /// `SetRoot` or `SetFaultEndpoint` stops after the step that fills
    /// the record. Any other
    /// call is one step and must fit.
    fn attempt(
        &self,
        core: usize,
        call: KernelCall,
        by: Option<ObjId>,
    ) -> Result<(KernelCall, State<O, CN>, Progress, Naming<O>), Error> {
        let with = |b: u32| match call {
            KernelCall::Delete { slot, .. } => Some(KernelCall::Delete { slot, budget: b }),
            KernelCall::Revoke { slot, .. } => Some(KernelCall::Revoke { slot, budget: b }),
            KernelCall::SetRoot { thread, cnode, .. } => Some(KernelCall::SetRoot {
                thread,
                cnode,
                budget: b,
            }),
            KernelCall::SetFaultEndpoint {
                thread, endpoint, ..
            } => Some(KernelCall::SetFaultEndpoint {
                thread,
                endpoint,
                budget: b,
            }),
            _ => None,
        };
        let budget = match call {
            KernelCall::Delete { budget, .. }
            | KernelCall::Revoke { budget, .. }
            | KernelCall::SetRoot { budget, .. }
            | KernelCall::SetFaultEndpoint { budget, .. } => budget,
            _ => 0,
        };
        let mut named = Naming::EMPTY;
        let mut before = self.caps.clone();
        for b in 1..budget.min(MAX_SEARCH) {
            let Some(cut_call) = with(b) else { break };
            let mut cut = self.caps.clone();
            let progress = Self::apply(&mut cut, cut_call, by)?;
            let step = self
                .naming(core, &before, &cut, &named)
                .map_err(|_| Error::Internal)?;
            named.add(&step).map_err(|_| Error::Internal)?;
            if named.weight >= FULL || progress == Progress::Done {
                return Ok((cut_call, cut, progress, named));
            }
            before = cut;
        }
        if budget > MAX_SEARCH {
            return Err(Error::Internal);
        }
        // The last step of the budget, or the whole of a call that is
        // not made in steps.
        let mut after = self.caps.clone();
        let progress = Self::apply(&mut after, call, by)?;
        let step = self
            .naming(core, &before, &after, &named)
            .map_err(|_| Error::Internal)?;
        named.add(&step).map_err(|_| Error::Internal)?;
        if named.weight > ROOM {
            return Err(Error::Internal);
        }
        Ok((call, after, progress, named))
    }

    fn call(&mut self, core: usize, call: KernelCall) -> Result<JoinOutcome, JoinError> {
        let outcome = match call {
            // Two calls in one entry. The thread that made the trap
            // makes the receive whatever the answer did to it: a
            // server that ran on its caller's time has none after
            // the answer, and waits all the same.
            KernelCall::ReplyRecv {
                by,
                at,
                item,
                deadline,
                budget,
                long,
            } => {
                let root = self
                    .running(core)
                    .and_then(|t| self.caps.thread_root(t))
                    .ok_or(Error::NotConfigured);
                let found = root.and_then(|root| {
                    let reply = self.caps.resolve(root, by, Reach::Use)?;
                    let item = item
                        .map(|item| self.caps.resolve(root, item, Reach::Use))
                        .transpose()?;
                    Ok((reply, item))
                });
                let (reply, item) = match found {
                    Ok(found) => found,
                    Err(Error::Internal) => return Err(JoinError::Internal),
                    Err(e) => return Ok(JoinOutcome::Refused(e)),
                };
                let answer = KernelCall::Reply { reply, item, long };
                // How the answer goes, asked of a copy: whole,
                // without what it carries, or to nobody.
                let server = self.running(core);
                let from = if long { server } else { None };
                let carried = item.map(|slot| (slot, Give::Copy(Rights::ALL)));
                let answered = match self
                    .caps
                    .clone()
                    .reply_from(from, reply, carried.as_slice())
                {
                    Err(Error::ReplyUsed) => Answered::Nobody,
                    other => other.unwrap_or(Answered::Whole),
                };
                let first = self.call_as_made(core, answer)?;
                let went = matches!(first, JoinOutcome::Done | JoinOutcome::Waiting);
                if !went && first != JoinOutcome::Refused(Error::ReplyUsed) {
                    return Ok(first);
                }
                // A caller that could not take the answer as sent was
                // let go with the reason. The receive is made all the
                // same, as after an answer that found nobody, and the
                // server is told with how it ends: with the answer it
                // is handed, or, of a receive that is refused or
                // preempted here, in the trap's status, which this
                // model does not carry (C-IPC-4, C-IPC-5, C-IPC-8).
                let tells = server.filter(|_| answered != Answered::Whole);
                if let Some(server) = tells {
                    let said = self.caps.tell_later(server, answered);
                    said.map_err(|_| JoinError::Internal)?;
                }
                let receive = KernelCall::RecvUntil {
                    at,
                    reply: by,
                    deadline,
                    budget,
                };
                // After an answer that went, a refused receive does
                // not refuse the call: what the answer took from the
                // threads other cores run is told to those cores.
                // The receive itself takes nothing from them, so the
                // record, if there is one, is the answer's, and says
                // how the whole call ended.
                let second = self.call_as_made(core, receive)?;
                if let Some(server) = tells {
                    if !matches!(second, JoinOutcome::Done | JoinOutcome::Waiting) {
                        let said = self.caps.tell_later(server, Answered::Whole);
                        said.map_err(|_| JoinError::Internal)?;
                    }
                }
                match (first, second) {
                    (JoinOutcome::Waiting, JoinOutcome::Waiting) => {
                        return Err(JoinError::Internal)
                    }
                    (JoinOutcome::Waiting, second) => {
                        if second == JoinOutcome::Preempted {
                            let record = self.records.get_mut(core).and_then(Option::as_mut);
                            record.ok_or(JoinError::Internal)?.then = Progress::Preempted;
                        }
                        JoinOutcome::Waiting
                    }
                    (JoinOutcome::Done, JoinOutcome::Refused(_) | JoinOutcome::Busy) => {
                        JoinOutcome::Done
                    }
                    (_, second) => second,
                }
            }
            _ => self.call_as_made(core, call)?,
        };
        self.bind_slots()?;
        Ok(outcome)
    }

    fn call_as_made(&mut self, core: usize, call: KernelCall) -> Result<JoinOutcome, JoinError> {
        // Rule 4: a removed mapping still counts until it is forgotten.
        if self.rules.linger_blocks {
            let in_the_way = match (call, call.maps()) {
                (KernelCall::Seal { frame }, _) => self
                    .frame_of(frame)
                    .is_some_and(|f| self.lingers(f, Access::Write)),
                // The kernel writes a message buffer.
                (KernelCall::SetBuffer { frame, .. }, _) | (_, Some((frame, Access::Write))) => {
                    self.frame_of(frame)
                        .is_some_and(|f| self.lingers(f, Access::Exec))
                }
                (_, Some((frame, Access::Exec))) => self
                    .frame_of(frame)
                    .is_some_and(|f| self.lingers(f, Access::Write)),
                _ => false,
            };
            if in_the_way {
                return Ok(JoinOutcome::Busy);
            }
        }
        // Rule 8: a table that was taken out goes in nowhere while a core
        // may still walk through it.
        if let Some(table) = call.installs() {
            let held = self
                .caps
                .cap(table)
                .ok()
                .flatten()
                .and_then(|c| self.caps.objs.get(usize::from(c.obj.0)))
                .is_some_and(|o| o.kind == Some(Kind::PageTable) && o.held > 0);
            let cut_loose = self.rules.hold_tables
                && self
                    .records
                    .iter()
                    .flatten()
                    .any(|r| r.active() && self.was_under(table, r));
            if held || cut_loose {
                return Ok(JoinOutcome::Busy);
            }
        }
        // A group is issued again only when the IOMMU has answered
        // every record that changed where the group stands: until
        // then it may let the group through to where the last device
        // was attached (review finding C-H5-10).
        if let KernelCall::IssueDevice { control, group, .. } = call {
            let told = self
                .records
                .iter()
                .flatten()
                .any(|r| r.iommu && r.names_group(usize::from(group)));
            if told && self.caps.may_issue(control, group).is_ok() {
                return Ok(JoinOutcome::Busy);
            }
        }
        // The registers of a thread that does not run are read and
        // written where the thread keeps them. A core that ran it may
        // still have them loaded: the calling core saves its own; one
        // on another core is that core's to save, which is asked to
        // (once), and until it has served the answer is `Busy` (kernel
        // spec §4.3b; it is never `Busy` for good).
        if let KernelCall::ReadRegisters { thread } | KernelCall::WriteRegisters { thread, .. } =
            call
        {
            if matches!(call, KernelCall::WriteRegisters { ok: false, .. }) {
                return Ok(JoinOutcome::Refused(Error::BadArgument));
            }
            let found = match call {
                KernelCall::ReadRegisters { .. } => self.caps.read_registers(thread),
                _ => self.caps.clone().write_registers(thread),
            };
            let t = match found {
                Ok(t) => t,
                Err(Error::Internal) => return Err(JoinError::Internal),
                Err(e) => return Ok(JoinOutcome::Refused(e)),
            };
            for (k, loaded) in self.fpu.iter_mut().enumerate() {
                if loaded.is_none_or(|(o, _)| o != t) {
                    continue;
                }
                if k != core {
                    *self.asked.get_mut(k).ok_or(JoinError::Internal)? = true;
                    return Ok(JoinOutcome::Busy);
                }
                *loaded = None;
            }
        }
        let by = self.running(core);
        // A handler is made only when the IOMMU has answered every
        // record that changed where its group stands, when every
        // record that took a handler out of the group's table is
        // retired, and its vector is one that no record keeps: until
        // a record is retired the IOMMU may send to the vector what
        // was the old handler's.
        if let KernelCall::IssueHandler {
            control,
            device,
            span,
            core: on,
            ..
        } = call
        {
            // Said before the memory and the slot are looked at.
            if let Ok(irq) = self.caps.may_issue_handler(control, device, span, on) {
                let mut records = self.records.iter().flatten();
                let waits = self.rules.vector_waits;
                let entry = self.rules.entry_waits;
                if records.any(|r| {
                    let group = usize::from(irq.group);
                    (entry && ((r.iommu && r.names_group(group)) || r.unbinds_in(group)))
                        || (waits && !irq.of_refusals() && r.keeps_vector(irq.core, irq.vector))
                }) {
                    return Ok(JoinOutcome::Busy);
                }
            }
        }
        let (call, after, progress, named) = match self.attempt(core, call, by) {
            Ok(found) => found,
            Err(Error::Internal) => return Err(JoinError::Internal),
            // Memory that only held frames take up is about to be free:
            // "busy", not "full" (review finding C24-1).
            Err(Error::NoMemory) if self.held_in(call) => return Ok(JoinOutcome::Busy),
            Err(e) => return Ok(JoinOutcome::Refused(e)),
        };
        // Rule 9: what was at the place is forgotten first.
        if self.place_taken_from && (call.maps().is_some() || call.installs().is_some()) {
            return Ok(JoinOutcome::Busy);
        }
        let outcome = match progress {
            Progress::Done => JoinOutcome::Done,
            Progress::Preempted => JoinOutcome::Preempted,
        };
        if !self.rules.shoot_down {
            self.caps = after;
            return Ok(outcome);
        }
        let Naming {
            mappings,
            placed,
            spaces,
            tables,
            threads,
            devices,
            groups,
            irq_groups,
            handlers,
            vectors,
            device,
            ..
        } = named;
        let own = mappings.iter().any(Option::is_some)
            || handlers.iter().any(Option::is_some)
            || spaces.iter().any(Option::is_some)
            || tables.iter().any(Option::is_some)
            || threads.iter().any(Option::is_some)
            || devices.iter().any(|d| *d);
        if !own {
            let again = Self::apply(&mut self.caps, call, by).map_err(|_| JoinError::Internal)?;
            if again != progress {
                return Err(JoinError::Internal);
            }
            self.follow_here(core)?;
            return Ok(outcome);
        }
        // The frames and tables stay until every party has answered,
        // whatever happens to their capabilities in this call or later.
        if self.rules.hold_frames {
            for m in mappings.iter().flatten() {
                self.caps.hold(m.frame).map_err(|_| JoinError::Internal)?;
            }
        }
        let out = tables.iter().enumerate().filter(|(_, t)| t.is_some());
        for (id, _) in out.filter(|_| self.rules.hold_tables) {
            let id = u16::try_from(id).map_err(|_| JoinError::Internal)?;
            self.caps.hold(ObjId(id)).map_err(|_| JoinError::Internal)?;
        }
        let named = spaces.iter().enumerate().filter(|(_, s)| s.is_some());
        for (id, _) in named.filter(|_| self.rules.hold_spaces) {
            let id = u16::try_from(id).map_err(|_| JoinError::Internal)?;
            self.caps.hold(ObjId(id)).map_err(|_| JoinError::Internal)?;
        }
        let stopped = threads.iter().enumerate().filter(|(_, t)| t.is_some());
        for (id, _) in stopped.filter(|_| self.rules.hold_threads) {
            let id = u16::try_from(id).map_err(|_| JoinError::Internal)?;
            self.caps.hold(ObjId(id)).map_err(|_| JoinError::Internal)?;
        }
        let unbound = handlers.iter().enumerate().filter(|(_, h)| h.is_some());
        for (id, _) in unbound {
            let id = u16::try_from(id).map_err(|_| JoinError::Internal)?;
            self.caps.hold(ObjId(id)).map_err(|_| JoinError::Internal)?;
        }
        // The same call again, on the real state, now that they are held.
        let again = Self::apply(&mut self.caps, call, by).map_err(|_| JoinError::Internal)?;
        if again != progress {
            return Err(JoinError::Internal);
        }
        self.follow_here(core)?;
        self.post(
            core,
            (mappings, placed),
            ([spaces, tables, threads], devices, groups),
            (handlers, vectors, irq_groups),
            device,
            progress,
        )
    }

    /// A thread that runs on after its own call may have time lent
    /// to it in that call (a passive server that answers and meets
    /// its next caller in the same entry): no core takes it, so the
    /// lenders' deadlines follow here as they do when a core takes
    /// a thread (review finding C-L-14). Else such a deadline fires
    /// on the lender's core and takes the time from a thread that
    /// another core runs, which nobody tells.
    fn follow_here(&mut self, core: usize) -> Result<(), JoinError> {
        let Some(r) = self.running.get(core).copied().flatten() else {
            return Ok(());
        };
        if !Self::runs(&self.caps, r) {
            return Ok(());
        }
        if let Some(sched) = self.caps.sched_of(r.thread) {
            let on = u8::try_from(core).map_err(|_| JoinError::Internal)?;
            self.caps
                .lenders_follow(sched, on)
                .map_err(|_| JoinError::Internal)?;
        }
        Ok(())
    }

    /// What the call's record names, given the state the call leaves:
    /// the mappings removed, the address spaces and DMA domains destroyed
    /// or that a table was taken out of, the tables taken out, and the
    /// threads other cores must stop running.
    fn naming(
        &self,
        core: usize,
        before: &State<O, CN>,
        after: &State<O, CN>,
        own: &Naming<O>,
    ) -> Result<Naming<O>, JoinError> {
        let caps = before;
        let (mappings, placed, removed) = self.removed(before, after, own);
        // Address spaces and DMA domains the call destroys.
        let mut spaces = [None; O];
        let mut device = mappings.iter().flatten().any(|m| m.dma);
        for ((before, now), gone) in caps
            .objs
            .iter()
            .zip(after.objs.iter())
            .zip(spaces.iter_mut())
        {
            // Destroyed: its last capability went in this step. The
            // object may stay, held by an older record that names it
            // because a table left it; a party that has answered that
            // record may hold translations of it again.
            let destroyed = now.kind.is_none()
                || now.born != before.born
                || (before.caps != 0 && now.caps == 0);
            match before.kind {
                Some(Kind::AddressSpace) if destroyed => *gone = Some(before.born),
                Some(Kind::DmaDomain) if destroyed => {
                    *gone = Some(before.born);
                    device = true;
                }
                _ => {}
            }
        }
        // Page tables the call takes out of where they were: by
        // `PageTable.Unmap`, with their last capability, or with their
        // address space. Where the address space stays, the removal of
        // the pointer is an invalidation of the whole of it.
        let mut tables = [None; O];
        for (id, ((before, now), out)) in caps
            .objs
            .iter()
            .zip(after.objs.iter())
            .zip(tables.iter_mut())
            .enumerate()
        {
            if before.kind != Some(Kind::PageTable) || before.installed.is_none() {
                continue;
            }
            if now.kind.is_some() && now.born == before.born && now.installed == before.installed {
                continue;
            }
            let id = ObjId(u16::try_from(id).map_err(|_| JoinError::Internal)?);
            // The space a walk came to this table from, through every
            // table above it. If there is none, a table above was taken
            // out before: nobody can come through here any more, but a
            // core that has not answered that removal may remember a
            // pointer to this table (review findings C37-3 and C38-2).
            // So the call that removes it names it in its own record,
            // like a mapping that already leads nowhere: no core writes
            // another core's record.
            let Some((space, _)) = caps.table_root(id, before.born) else {
                if self.rules.hold_tables {
                    let above = caps.tables_above(id, before.born);
                    let mut above = above.iter().flatten();
                    let mut remembered = false;
                    for (up, born) in &mut above {
                        let named = self.active().filter(|r| r.names_table(*up, *born));
                        for r in named {
                            remembered = true;
                            // The IOMMU remembers pointers too: if it
                            // has yet to answer that removal, this
                            // record waits for it as well (found by
                            // the lockstep run: the table was freed
                            // under the IOMMU's pointer).
                            device |= r.iommu;
                        }
                        if own.names_table(*up, *born) {
                            remembered = true;
                            device |= own.device;
                        }
                    }
                    if remembered {
                        *out = Some(before.born);
                    }
                }
                continue;
            };
            let place = spaces
                .get_mut(usize::from(space.0 .0))
                .ok_or(JoinError::Internal)?;
            if place.is_none() && self.rules.table_shoot_down {
                *place = Some(space.1);
                device |= caps.object_kind(space.0) == Some(Kind::DmaDomain);
            }
            if place.is_some() {
                *out = Some(before.born);
            }
        }
        // Threads that other cores are running and that this call leaves
        // unable to run there: each is told to stop, like a translation
        // that is told to go (review of change set 40).
        let mut threads = [None; O];
        if self.rules.stop_threads {
            // A core that an earlier record has told to stop the thread,
            // and that has yet to answer it, is told nothing again: that
            // record holds the thread until the core has stopped (review
            // finding C-K5b-4). So a call waits only for what it changed.
            let told = |k: usize, thread: ObjId, born: u64| {
                let waits = |r: &&Record<O, K>| r.waiting.get(k).copied().unwrap_or(false);
                let mut records = self.records.iter().flatten().filter(waits);
                records.any(|r| r.names_thread(thread, born))
            };
            let others = self.running.iter().enumerate().filter(|(k, _)| *k != core);
            for (k, r) in others {
                let reload = self.rules.reload_roots;
                let Some(r) =
                    r.filter(|r| !Self::runs(after, *r) || (reload && !Self::rooted(after, *r)))
                else {
                    continue;
                };
                if told(k, r.thread, r.thread_born) {
                    continue;
                }
                *threads
                    .get_mut(usize::from(r.thread.0))
                    .ok_or(JoinError::Internal)? = Some(r.thread_born);
            }
            // A thread that is destroyed while another core still has its
            // floating-point registers loaded: that core would save them
            // into the thread's memory later.
            let loaded = self.fpu.iter().enumerate().filter(|(k, _)| *k != core);
            for (k, (t, born)) in loaded.filter_map(|(k, f)| f.map(|f| (k, f))) {
                if !Self::named(after, t, born) && !told(k, t, born) {
                    *threads
                        .get_mut(usize::from(t.0))
                        .ok_or(JoinError::Internal)? = Some(born);
                }
            }
        }
        // Devices whose attachment the call changes. One taken from a
        // domain that stays (by `Detach`, or with the device's last
        // capability): the IOMMU may remember the domain for it, and
        // is told to forget it. One attached: the IOMMU may remember
        // that it is blocked, and the call is over only when the
        // device gets through. (A domain that goes is named itself,
        // and with it everything the IOMMU remembers of it.) A domain
        // left with no device is named as well: all the IOMMU holds of
        // it goes now, because nothing is sent to a unit for a domain
        // no device is attached to (H5-6), so nothing could take it
        // out later.
        let mut devices = [false; O];
        let mut gone_groups = 0u64;
        if self.rules.detach_waits {
            let pairs = caps.objs.iter().zip(after.objs.iter());
            for (id, ((before, now), named)) in pairs.zip(devices.iter_mut()).enumerate() {
                let was = before
                    .attached
                    .filter(|_| before.kind == Some(Kind::Device));
                let is = now.attached.filter(|_| now.kind == Some(Kind::Device));
                if was == is {
                    // The device stays where it is and its domain's
                    // top table is another, or none: what the IOMMU
                    // read of the device's entry leads to the old one.
                    let moved = is
                        .is_some_and(|(domain, _)| caps.table_of(domain) != after.table_of(domain));
                    if moved {
                        *named = true;
                        device = true;
                    }
                    continue;
                }
                let Some((domain, born)) = was else {
                    *named = true;
                    device = true;
                    continue;
                };
                let Some(left) = after.objs.get(usize::from(domain.0)) else {
                    return Err(JoinError::Internal);
                };
                let stays =
                    left.kind == Some(Kind::DmaDomain) && left.born == born && left.caps != 0;
                if !stays && is.is_none() {
                    // The device goes with its domain, which is named
                    // itself. The group is told of all the same: its
                    // next device is issued only when the IOMMU has
                    // answered this.
                    let id = ObjId(u16::try_from(id).map_err(|_| JoinError::Internal)?);
                    if let Some(group) = caps.group_of(id) {
                        gone_groups |= 1u64
                            .checked_shl(u32::from(group))
                            .ok_or(JoinError::Internal)?;
                        device = true;
                    }
                    continue;
                }
                *named = true;
                device = true;
                if stays && left.devices == 0 {
                    *spaces
                        .get_mut(usize::from(domain.0))
                        .ok_or(JoinError::Internal)? = Some(born);
                }
            }
        }
        // Handlers the call unbinds: with the capability of their
        // device that they held, or with their own last capability.
        // The IOMMU may remember their entries, unless they are lines,
        // and each core's page names them for a vector.
        let mut handlers = [None; O];
        let mut vectors = [0u8; MOST_CORES];
        let mut groups = gone_groups;
        let mut irq_groups = 0u64;
        if self.rules.irq_waits {
            let pairs = caps.objs.iter().zip(after.objs.iter());
            for ((before, now), named) in pairs.zip(handlers.iter_mut()) {
                let Some(irq) = before.irq.filter(|_| before.kind == Some(Kind::IrqHandler)) else {
                    continue;
                };
                let stays = now.kind == Some(Kind::IrqHandler)
                    && now.born == before.born
                    && now.irq == Some(irq);
                if stays {
                    continue;
                }
                *named = Some(before.born);
                // Of a line the IOMMU knows nothing.
                device |= !irq.of_line();
                irq_groups |= 1u64
                    .checked_shl(u32::from(irq.group))
                    .ok_or(JoinError::Internal)?;
                if irq.of_refusals() {
                    continue;
                }
                if let Some(bits) = vectors.get_mut(usize::from(irq.core)) {
                    *bits |= 1u8
                        .checked_shl(u32::from(irq.vector))
                        .ok_or(JoinError::Internal)?;
                }
            }
        }
        let count = |list: &[Option<u64>; O]| list.iter().flatten().count();
        let weight = count(&spaces).saturating_add(count(&tables));
        let weight = weight.saturating_add(count(&handlers));
        let weight = weight.saturating_add(mappings.iter().flatten().count());
        if removed > ROOM {
            return Err(JoinError::Internal);
        }
        // The group of each device named: read where the device still
        // is, before the call or after it.
        for (id, _) in devices.iter().enumerate().filter(|(_, named)| **named) {
            let id = ObjId(u16::try_from(id).map_err(|_| JoinError::Internal)?);
            let group = caps
                .group_of(id)
                .or_else(|| after.group_of(id))
                .ok_or(JoinError::Internal)?;
            groups |= 1u64
                .checked_shl(u32::from(group))
                .ok_or(JoinError::Internal)?;
        }
        Ok(Naming {
            mappings,
            placed,
            spaces,
            tables,
            threads,
            devices,
            groups,
            irq_groups,
            handlers,
            vectors,
            device,
            weight,
        })
    }

    /// The rules of the queues of ready threads.
    fn check_queues(&self) -> Result<(), JoinBroken> {
        let runs = |t: ObjId| self.running.iter().flatten().any(|r| r.thread == t);
        if !self.caps.queues_settled(runs) {
            return Err(JoinBroken::Unqueued);
        }
        if self.stood_down > MOST_STOOD_DOWN {
            return Err(JoinBroken::LongTake);
        }
        for core in 0..K {
            if !self.is_idle(core) {
                continue;
            }
            let runs = self.running.get(core).is_some_and(Option::is_some);
            if runs || self.fpu.get(core).is_some_and(Option::is_some) {
                return Err(JoinBroken::IdleBusy);
            }
            if self.next_of(core).is_none() {
                continue;
            }
            // Something is on its way to end the halt: the interrupt
            // for the queue or the one for a record.
            let record = self
                .records
                .iter()
                .flatten()
                .any(|r| r.waiting.get(core).copied() == Some(true));
            if !self.is_told(core) && !record {
                return Err(JoinBroken::LostWakeUp);
            }
        }
        // Outside the kernel no core runs a thread below one it could
        // take instead, unless it is about to hear.
        for core in 0..K {
            if self.outranked(core) && !self.is_told(core) && !self.is_waiting(core) {
                return Err(JoinBroken::Outranked);
            }
        }
        // A timer that is set early only costs an interrupt; one set
        // late, with nothing on its way to the core, is a deadline
        // nobody keeps. A core that waits in a call is in the kernel
        // and sets its timer when it leaves.
        for core in 0..K {
            let want = self.wants(core);
            let late = want.is_some_and(|w| self.armed(core).is_none_or(|a| w < a));
            if late && !self.is_retimed(core) && !self.is_waiting(core) {
                return Err(JoinBroken::LostDeadline);
            }
        }
        Ok(())
    }

    /// The SchedContext the thread runs on, if it has a budget, as
    /// a core reads it when it takes the thread.
    fn counted(caps: &State<O, CN>, thread: ObjId) -> Option<(ObjId, u64, (u64, u64), u8)> {
        let (sched, born) = caps.objs.get(usize::from(thread.0))?.sched?;
        let slice = caps.slice_of(sched)?;
        let core = caps.objs.get(usize::from(sched.0))?.core;
        Some((sched, born, slice, core))
    }

    /// What `SchedContext.Consumed` says of this SchedContext now
    /// ([`State::consumed`]): with what the threads that cores run on
    /// it have used since those cores last counted.
    #[must_use]
    pub fn consumed(&self, sched: ObjId) -> Option<(u64, u64, u64, u64, Option<bool>)> {
        let born = self.caps.objs.get(usize::from(sched.0))?.born;
        let (ran, emptied) = self.caps.ran_on(sched)?;
        let since: u64 = (0..K)
            .filter(|c| self.counting.get(*c).copied().flatten() == Some((sched, born)))
            .map(|c| {
                let since = self.since.get(c).copied().unwrap_or(0);
                let time = self.caps.now().saturating_sub(since);
                time.saturating_sub(self.uncounted(c))
            })
            .sum();
        let left = self.caps.left_of(sched).unwrap_or(0);
        Some((
            ran.saturating_add(since),
            left.saturating_sub(since),
            emptied,
            self.caps.forgiven_on(sched)?,
            self.caps.second_of(sched).map(|(_, first, _)| first),
        ))
    }

    /// Of the time since the core last counted, the counts that are
    /// not its thread's ([`JoinStep::Uncount`]).
    #[must_use]
    pub fn uncounted(&self, core: usize) -> u64 {
        self.uncounted.get(core).copied().unwrap_or(0)
    }

    /// What the core's timer is to be set for: the earliest of the
    /// deadlines it keeps and the count at which the budget of the
    /// thread it runs ends. `None` for neither.
    #[must_use]
    pub fn wants(&self, core: usize) -> Option<u64> {
        let kept = u8::try_from(core).ok().and_then(|c| self.caps.timer_of(c));
        let run = self.running.get(core).copied().flatten();
        let ends = run.and_then(|r| {
            let (sched, ..) = r
                .time
                .filter(|t| Self::counted(&self.caps, r.thread) == Some(*t))?;
            let left = self.caps.left_of(sched)?;
            Some(self.since.get(core)?.saturating_add(left))
        });
        match (kept, ends) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Whether this thread object still has a capability.
    fn named(caps: &State<O, CN>, thread: ObjId, born: u64) -> bool {
        caps.objs
            .get(usize::from(thread.0))
            .is_some_and(|o| o.kind == Some(Kind::Thread) && o.born == born && o.caps != 0)
    }

    /// Whether the thread can still run where the core runs it: the same
    /// thread object, able to run, with a capability to that address
    /// space.
    fn runs(caps: &State<O, CN>, r: Run) -> bool {
        let same = |id: ObjId, born: u64| {
            caps.objs
                .get(usize::from(id.0))
                .is_some_and(|o| o.kind.is_some() && o.born == born)
        };
        // Its budget is the one the core read: other words (another
        // budget, period or core, or another SchedContext) are told
        // to the core like a stop, so that it counts and sets its
        // timer by them (review finding C-T-5).
        // A budget of which nothing is left is no stop: the core
        // that runs the thread finds that when it counts, and its
        // timer, which stands at the end of the budget, has it count.
        same(r.thread, r.thread_born)
            && same(r.space, r.space_born)
            && caps.runs_in_time(r.thread)
            && caps.thread_space(r.thread) == Some(r.space)
            && Self::counted(caps, r.thread) == r.time
            // And its time is the SchedContext the core took it
            // with, budget or none (review finding C-B-9).
            && r.sched.is_none_or(|s| {
                caps.objs.get(usize::from(r.thread.0)).and_then(|o| o.sched) == Some(s)
            })
    }

    /// Whether the root the core loaded for the thread is still the top
    /// table of the thread's address space.
    fn rooted(caps: &State<O, CN>, r: Run) -> bool {
        caps.objs
            .get(usize::from(r.space.0))
            .is_some_and(|o| o.born == r.space_born && o.table == Some(r.root))
    }

    /// Whether the table named by the capability in `table` was installed
    /// in a table that the record took out: it is cut loose, and a core
    /// that has not answered may still remember a pointer to it.
    fn was_under(&self, table: SlotRef, r: &Record<O, K>) -> bool {
        self.caps
            .cap(table)
            .ok()
            .flatten()
            .filter(|c| c.kind == Kind::PageTable)
            .and_then(|c| Some((c.obj, self.caps.objs.get(usize::from(c.obj.0))?.born)))
            .is_some_and(|(t, born)| {
                self.caps
                    .tables_above(t, born)
                    .iter()
                    .flatten()
                    .any(|(up, born)| r.names_table(*up, *born))
            })
    }

    /// The records that hold the call back, were it made now: for each
    /// core, the serial number of its record if that record is a reason
    /// for the call to return "busy" or "preempted" without doing
    /// anything. Only `Seal`, `Map` and `MapTable` are ever held back; a
    /// call that takes something away never is. For checkers.
    #[must_use]
    pub fn held_back_by(&self, call: KernelCall) -> [Option<u64>; K] {
        let mut out = [None; K];
        for (record, slot) in self.records.iter().zip(out.iter_mut()) {
            let Some(r) = record.as_ref().filter(|r| r.active()) else {
                continue;
            };
            let names = |frame: Option<(ObjId, u64)>, access: Access| {
                frame.is_some_and(|f| {
                    r.mappings
                        .iter()
                        .flatten()
                        .any(|m| m.frame == f.0 && m.frame_born == f.1 && m.access == access)
                })
            };
            let lingers = self.rules.linger_blocks
                && match (call, call.maps()) {
                    (KernelCall::Seal { frame }, _) => names(self.frame_of(frame), Access::Write),
                    (_, Some((frame, Access::Write))) => names(self.frame_of(frame), Access::Exec),
                    (_, Some((frame, Access::Exec))) => names(self.frame_of(frame), Access::Write),
                    _ => false,
                };
            let table = self.rules.hold_tables
                && call.installs().is_some_and(|table| {
                    self.caps
                        .cap(table)
                        .ok()
                        .flatten()
                        .filter(|c| c.kind == Kind::PageTable)
                        .and_then(|c| Some((c.obj, self.caps.objs.get(usize::from(c.obj.0))?.born)))
                        .is_some_and(|(t, born)| r.names_table(t, born))
                        || self.was_under(table, r)
                });
            if lingers || table {
                *slot = Some(r.serial);
            }
        }
        out
    }

    /// Whether the translation's address space has been destroyed: no
    /// capability names it, though the object may still be held.
    fn space_gone(&self, t: &Translation) -> bool {
        Self::space_gone_in(&self.caps, t)
    }

    fn space_gone_in(caps: &State<O, CN>, t: &Translation) -> bool {
        !caps
            .objs
            .get(usize::from(t.space.0))
            .is_some_and(|o| o.kind.is_some() && o.born == t.space_born && o.caps != 0)
    }

    /// Whether the object of an address space or DMA domain still exists.
    fn space_there(&self, space: ObjId, born: u64) -> bool {
        self.caps.objs.get(usize::from(space.0)).is_some_and(|o| {
            matches!(o.kind, Some(Kind::AddressSpace | Kind::DmaDomain)) && o.born == born
        })
    }

    /// Whether the call makes an object (`Retype`, `MakeDomain`) from
    /// untyped memory in which a held object lies, directly or in an
    /// untyped object made from it.
    fn held_in(&self, call: KernelCall) -> bool {
        let (KernelCall::Retype { untyped, .. } | KernelCall::MakeDomain { untyped, .. }) = call
        else {
            return false;
        };
        let Some(source) = self.caps.cap(untyped).ok().flatten().map(|c| c.obj) else {
            return false;
        };
        self.caps.objs.iter().filter(|o| o.held > 0).any(|o| {
            let mut at = o.parent;
            // The chain of untyped parents is bounded by the object count.
            for _ in 0..O {
                match at {
                    Some(p) if p == source => return true,
                    Some(p) => at = self.caps.objs.get(usize::from(p.0)).and_then(|o| o.parent),
                    None => return false,
                }
            }
            false
        })
    }

    /// Leave a record for the other cores, forget what it names on this
    /// core, and wait.
    fn post(
        &mut self,
        core: usize,
        mappings: ([Option<Translation>; ROOM], [bool; ROOM]),
        objects: ([[Option<u64>; O]; 3], [bool; O], u64),
        irq: ([Option<u64>; O], [u8; MOST_CORES], u64),
        device: bool,
        then: Progress,
    ) -> Result<JoinOutcome, JoinError> {
        let ([spaces, tables, threads], devices, groups) = objects;
        let (handlers, vectors, irq_groups) = irq;
        let mut waiting = [true; K];
        *waiting.get_mut(core).ok_or(JoinError::Internal)? = false;
        self.posted = self.posted.checked_add(1).ok_or(JoinError::Internal)?;
        let (mappings, placed) = mappings;
        let record = Record {
            mappings,
            placed,
            spaces,
            tables,
            threads,
            devices,
            groups,
            irq_groups,
            handlers,
            vectors,
            waiting,
            iommu: device && self.rules.iommu_answers,
            asked_iommu: device && self.rules.iommu_answers,
            then,
            at: self.caps.now(),
            serial: self.posted,
        };
        for held in self.tlbs.get_mut(core).ok_or(JoinError::Internal)? {
            if held.is_some_and(|t| record.covers(&t)) {
                *held = None;
            }
        }
        let walk = self.walks.get_mut(core).ok_or(JoinError::Internal)?;
        if walk.is_some_and(|w| record.forgets(&w)) {
            *walk = None;
        }
        for slot in self.slots.get_mut(core).ok_or(JoinError::Internal)? {
            if slot.is_some_and(|(h, born)| record.names_handler(h, born)) {
                *slot = None;
            }
        }
        let place = self.records.get_mut(core).ok_or(JoinError::Internal)?;
        if place.is_some() {
            return Err(JoinError::Internal);
        }
        *place = Some(record);
        Ok(JoinOutcome::Waiting)
    }

    /// What the cores' pages and the IOMMU hold of interrupt handlers
    /// is what is bound, or a record they have yet to answer says
    /// that it is not.
    fn check_interrupts(&self) -> Result<(), JoinBroken> {
        let object = |h: ObjId, born: u64| {
            let o = self.caps.objs.get(usize::from(h.0));
            o.filter(|o| o.kind == Some(Kind::IrqHandler) && o.born == born)
        };
        for (core, row) in self.slots.iter().enumerate() {
            for (vector, slot) in row.iter().enumerate() {
                let Some((h, born)) = *slot else { continue };
                let Some(o) = object(h, born) else {
                    return Err(JoinBroken::FreedHandler);
                };
                let bound = o.irq.is_some_and(|i| {
                    usize::from(i.core) == core && usize::from(i.vector) == vector
                });
                let named = self.records.iter().flatten().any(|r| {
                    r.waiting.get(core).copied() == Some(true) && r.names_handler(h, born)
                });
                if !bound && !named {
                    return Err(JoinBroken::StaleVector);
                }
            }
        }
        for (id, o) in self.caps.objs.iter().enumerate() {
            let Some(irq) = o.irq.filter(|_| o.kind == Some(Kind::IrqHandler)) else {
                continue;
            };
            if irq.of_refusals() {
                continue;
            }
            let Some(row) = self.slots.get(usize::from(irq.core)) else {
                continue;
            };
            let names = row.get(usize::from(irq.vector)).copied().flatten();
            if names.map(|(h, born)| (usize::from(h.0), born)) != Some((id, o.born)) {
                return Err(JoinBroken::Requests);
            }
        }
        for e in self.ioirq.iter().flatten() {
            let (h, born) = e.handler;
            let same = object(h, born).and_then(|o| o.irq).is_some_and(|i| {
                i.spans(e.group, e.index) && i.core == e.core && i.vector == e.vector
            });
            if same {
                continue;
            }
            let mut records = self.records.iter().flatten();
            if !records.any(|r| r.iommu && r.names_handler(h, born)) {
                return Err(JoinBroken::StaleInterrupt);
            }
            let now = self
                .slots
                .get(usize::from(e.core))
                .and_then(|row| row.get(usize::from(e.vector)))
                .copied()
                .flatten();
            // Nor is the entry's place in the table another
            // handler's already: what the IOMMU remembers of the
            // index would go on standing for the new one.
            let again = self.caps.objs.iter().any(|o| {
                o.kind == Some(Kind::IrqHandler) && o.irq.is_some_and(|i| i.spans(e.group, e.index))
            });
            if again || now.is_some_and(|other| other != e.handler) {
                return Err(JoinBroken::CrossedInterrupt);
            }
        }
        Ok(())
    }

    /// Check every invariant.
    ///
    /// # Errors
    /// The first broken invariant found.
    pub fn check(&self) -> Result<(), JoinBroken> {
        self.caps.check().map_err(|_| JoinBroken::Capabilities)?;
        if self.queues {
            self.check_queues()?;
        }
        // Answers come in the order the records were posted: no party
        // has answered a record while it has yet to answer an older one.
        // (The owner of the newer record is not asked to answer it; it
        // answers the older one before it retires its own.)
        for (owner, newer) in self.records.iter().enumerate() {
            let Some(newer) = newer else { continue };
            let older = self.records.iter().flatten();
            for older in older.filter(|r| r.serial < newer.serial) {
                let cores = older.waiting.iter().zip(newer.waiting.iter()).enumerate();
                let early = cores
                    .filter(|(k, _)| *k != owner)
                    .any(|(_, (old, new))| *old && !*new);
                if early || (older.iommu && newer.asked_iommu && !newer.iommu) {
                    return Err(JoinBroken::AnswerOrder);
                }
            }
        }
        for (core, record) in self.records.iter().enumerate() {
            let Some(r) = record else { continue };
            // A core does not wait for itself, and a record says something.
            if r.waiting.get(core).copied() != Some(false)
                || (r.mappings.iter().all(Option::is_none)
                    && r.spaces.iter().all(Option::is_none)
                    && r.tables.iter().all(Option::is_none)
                    && r.threads.iter().all(Option::is_none)
                    && r.handlers.iter().all(Option::is_none)
                    && r.devices.iter().all(|d| !*d))
            {
                return Err(JoinBroken::Requests);
            }
        }
        // Each frame is held once for every record entry that names it,
        // and each page table once for every record that took it out.
        for (id, o) in self.caps.objs.iter().enumerate() {
            let named = self
                .records
                .iter()
                .flatten()
                .flat_map(|r| r.mappings.iter().flatten())
                .filter(|m| usize::from(m.frame.0) == id)
                .count();
            let frames = if self.rules.hold_frames { named } else { 0 };
            let tables = self
                .records
                .iter()
                .flatten()
                .filter(|r| self.rules.hold_tables && r.tables.get(id).is_some_and(Option::is_some))
                .count();
            let spaces = self
                .records
                .iter()
                .flatten()
                .filter(|r| self.rules.hold_spaces && r.spaces.get(id).is_some_and(Option::is_some))
                .count();
            let threads = self
                .records
                .iter()
                .flatten()
                .filter(|r| {
                    self.rules.hold_threads && r.threads.get(id).is_some_and(Option::is_some)
                })
                .count();
            let handlers = self
                .records
                .iter()
                .flatten()
                .filter(|r| r.handlers.get(id).is_some_and(Option::is_some))
                .count();
            let expected = frames
                .checked_add(tables)
                .and_then(|n| n.checked_add(spaces))
                .and_then(|n| n.checked_add(threads))
                .and_then(|n| n.checked_add(handlers));
            if usize::try_from(o.held).ok() != expected {
                return Err(JoinBroken::Requests);
            }
        }
        // What the cores run.
        for (core, run) in self.running.iter().enumerate() {
            let Some(r) = run else { continue };
            let thread = self.caps.objs.get(usize::from(r.thread.0));
            if !thread.is_some_and(|o| o.kind == Some(Kind::Thread) && o.born == r.thread_born) {
                return Err(JoinBroken::FreedThread);
            }
            if !self.space_there(r.space, r.space_born) {
                return Err(JoinBroken::FreedSpace);
            }
            let told = self.records.iter().flatten().any(|rec| {
                rec.waiting.get(core).copied() == Some(true)
                    && (rec.names_thread(r.thread, r.thread_born)
                        || rec.names_space(r.space, r.space_born))
            });
            // Its registers are loaded here and nowhere else.
            let here = (r.thread, r.thread_born);
            let others = self.fpu.iter().enumerate().filter(|(k, _)| *k != core);
            if self.fpu.get(core).copied().flatten() != Some(here)
                || others.filter_map(|(_, f)| *f).any(|(t, _)| t == r.thread)
            {
                return Err(JoinBroken::RunsStopped);
            }
            let twice = self
                .running
                .iter()
                .flatten()
                .filter(|x| x.thread == r.thread);
            if (!Self::runs(&self.caps, *r) && !told) || twice.count() != 1 {
                return Err(JoinBroken::RunsStopped);
            }
            if let (Some(sched), Ok(on)) = (self.caps.sched_of(r.thread), u8::try_from(core)) {
                if self.caps.lender_elsewhere(sched, on) {
                    return Err(JoinBroken::LenderElsewhere);
                }
            }
            // A core that runs a thread by words that are its
            // SchedContext's no longer neither counts by them nor
            // sets its timer for them ([`Joined::wants`] leaves such
            // a run out): it has been told, always (review finding
            // C-B-1).
            if Self::counted(&self.caps, r.thread) != r.time && !told {
                return Err(JoinBroken::StaleBudget);
            }
            // And one whose budget another core ran out (the context
            // was bound to a thread there before) is on its way into
            // the kernel to count: its timer stands at a count that
            // has come, or it has been told to set it.
            let late = self.armed(core).is_some_and(|a| a <= self.caps.now());
            if !self.caps.can_run(r.thread)
                && self.caps.runs_in_time(r.thread)
                && !(told || late || self.is_retimed(core) || self.is_waiting(core))
            {
                return Err(JoinBroken::StaleBudget);
            }
            // The root it has loaded is a table that exists, and is the
            // top table of the address space unless the core is about
            // to be told otherwise.
            let root = self.caps.objs.get(usize::from(r.root.0 .0));
            if !root.is_some_and(|o| o.kind == Some(Kind::PageTable) && o.born == r.root.1) {
                return Err(JoinBroken::FreedTable);
            }
            let told = told
                || self.records.iter().flatten().any(|rec| {
                    rec.waiting.get(core).copied() == Some(true)
                        && rec.names_table(r.root.0, r.root.1)
                });
            if !Self::rooted(&self.caps, *r) && !told {
                return Err(JoinBroken::StaleRoot);
            }
        }
        // Floating-point registers are those of a thread that exists.
        for (t, born) in self.fpu.iter().filter_map(|f| *f) {
            let thread = self.caps.objs.get(usize::from(t.0));
            if !thread.is_some_and(|o| o.kind == Some(Kind::Thread) && o.born == born) {
                return Err(JoinBroken::FreedThread);
            }
        }
        // The table pointers the cores and the IOMMU remember.
        let pointers = self
            .walks
            .iter()
            .enumerate()
            .map(|(core, w)| (Some(core), w))
            .chain(core::iter::once((None, &self.iowalk)));
        for (party, walk) in pointers {
            let Some(w) = walk else { continue };
            if !self.space_there(w.space, w.space_born) {
                return Err(JoinBroken::FreedSpace);
            }
            let table = self
                .caps
                .objs
                .get(usize::from(w.table.0))
                .filter(|o| o.kind == Some(Kind::PageTable) && o.born == w.table_born);
            let Some(table) = table else {
                return Err(JoinBroken::FreedTable);
            };
            let told = self.records.iter().flatten().any(|r| {
                r.names_space(w.space, w.space_born)
                    && match party {
                        Some(core) => r.waiting.get(core).copied() == Some(true),
                        None => r.iommu,
                    }
            });
            // The space a walk reaches this table from now, if any.
            let reached = self
                .caps
                .table_root(w.table, table.born)
                .map(|(space, _)| space);
            let there = reached == Some((w.space, w.space_born));
            if !there && !(told && reached.is_none()) {
                return Err(JoinBroken::StaleWalk);
            }
        }
        // What a core walks from reaches the kernel too, whatever has
        // become of the table since the core loaded it.
        for r in self.running.iter().flatten() {
            let root = self.caps.objs.get(usize::from(r.root.0 .0));
            let whole = root.is_some_and(|o| {
                o.kind == Some(Kind::PageTable) && o.born == r.root.1 && o.kernel_half
            });
            if !whole {
                return Err(JoinBroken::NoKernelHalf);
            }
        }
        // What the IOMMU remembers of each device is where the device
        // is attached, or a record it has yet to answer says that it
        // is not: one that names the device, or the domain as gone.
        let waited_for = |domain: ObjId, born: u64| {
            let mut records = self.records.iter().flatten();
            records.any(|r| r.iommu && r.names_space(domain, born))
        };
        for (group, remembered) in self.iodev.iter().enumerate() {
            let Some((domain, born)) = *remembered else {
                continue;
            };
            let attached = (0..O).any(|id| {
                u16::try_from(id).is_ok_and(|id| {
                    self.caps.group_of(ObjId(id)).map(usize::from) == Some(group)
                        && self
                            .caps
                            .obj(ObjId(id))
                            .is_ok_and(|o| o.attached == Some((domain, born)))
                })
            });
            let named = self
                .records
                .iter()
                .flatten()
                .any(|r| r.iommu && r.names_group(group));
            if !attached && !named && !waited_for(domain, born) {
                return Err(JoinBroken::StaleDevice);
            }
        }
        self.check_interrupts()?;
        // And it holds nothing of a domain no device is attached to,
        // unless a record it has yet to answer names the domain.
        let domains = self
            .iotlb
            .iter()
            .flatten()
            .map(|t| (t.space, t.space_born))
            .chain(self.iowalk.iter().map(|w| (w.space, w.space_born)));
        for (domain, born) in domains {
            let attached = self.caps.objs.get(usize::from(domain.0)).is_some_and(|o| {
                o.kind == Some(Kind::DmaDomain) && o.born == born && o.devices != 0
            });
            if !attached && !waited_for(domain, born) {
                return Err(JoinBroken::UnattachedEntry);
            }
        }
        // The cores, and the IOMMU as one more holder of translations.
        let parties = self
            .tlbs
            .iter()
            .enumerate()
            .map(|(core, tlb)| (Some(core), tlb))
            .chain(core::iter::once((None, &self.iotlb)));
        for (party, tlb) in parties {
            for t in tlb.iter().flatten() {
                let frame = self.caps.objs.get(usize::from(t.frame.0));
                let alive =
                    frame.is_some_and(|o| o.kind == Some(Kind::Frame) && o.born == t.frame_born);
                if !alive {
                    return Err(JoinBroken::FreedFrame);
                }
                if !self.space_there(t.space, t.space_born) {
                    return Err(JoinBroken::FreedSpace);
                }
                let known = self.records.iter().flatten().any(|r| {
                    r.tells_of(t, self.space_gone(t))
                        && match party {
                            Some(core) => r.waiting.get(core).copied() == Some(true),
                            None => r.iommu,
                        }
                });
                if !Self::is_mapped(&self.caps, t) && !known {
                    return Err(JoinBroken::StaleEntry);
                }
                if t.access == Access::Write && self.caps.is_sealed(t.frame) {
                    return Err(JoinBroken::SealedWritable);
                }
                if frame.is_some_and(|o| o.device != t.uncached) {
                    return Err(JoinBroken::MemoryType);
                }
                // Writable here, executable anywhere else; or the reverse.
                let other = match t.access {
                    Access::Write => Access::Exec,
                    Access::Exec => Access::Write,
                    Access::Read => continue,
                };
                let same = |o: &Translation| {
                    o.frame == t.frame && o.frame_born == t.frame_born && o.access == other
                };
                let in_a_tlb = self.tlbs.iter().flatten().flatten().any(same)
                    || self.iotlb.iter().flatten().any(same);
                let in_a_table = Self::recorded(&self.caps).any(|(_, o, _)| same(&o));
                if in_a_tlb || in_a_table {
                    return Err(JoinBroken::WritableAndExecutable);
                }
            }
        }
        Ok(())
    }
}
