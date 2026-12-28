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
    // The harness holds the model's states by value, and they are
    // large; the gate gives test threads the stack for it.
    clippy::large_unopt_stack_frames,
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
    ArrayMem, Boot, CoreMemory, Count, DeviceMemory, DevicePlace, Groups, Hardware, Header, Kernel,
    Keys, Mem, MoreMemory, Phys, Published, Ran, SlotAt, SlotName, Stop, Waiting,
    BOOT_UNTYPED_INDEX, HEADER_BYTES, HEADER_WORDS, ROOT_CNODE_INDEX, SLOT_BYTES, SLOT_WORDS,
};
use columen_model::{
    Accept, Access, Error, Give, JoinError, JoinOutcome, JoinRules, JoinStep, Joined, KernelCall,
    Kind, Kinds, Named, ObjId, Progress, Rights, SlotRef, State, Wait,
};
use std::cmp::Reverse;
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
/// The blocks of the cores, in a world that has cores: after
/// everything else, in no untyped object.
/// A second, smaller range of device memory, as a machine has one for
/// each range of registers of each device.
const DEVICE2_HEADER: u64 = DEVICE_HEADER + HEADER_BYTES;
const DEVICE2_BASE: u64 = DEVICE_BASE + (1 << 20);
const DEVICE2_BITS: u8 = 13;
/// The header of a second range of the memory the system is made
/// from, as a machine has its memory in several ranges. The range is
/// the end of the array, apart from the first by everything between.
const MEMORY2_HEADER: u64 = DEVICE2_HEADER + HEADER_BYTES;
const MEMORY2_BITS: u8 = 14;
const MEMORY2_BASE: u64 = ROOT_BODY + (1 << MEMORY2_BITS);
const CORE_BASE: u64 = MEMORY2_HEADER + HEADER_BYTES;
const CORES: usize = 3;
const VECTORS: u8 = 2;
/// Where in a core's block the entries of its record begin
/// (`FIRST_ENTRY` in `layout.rs`).
const CORE_FIRST_ENTRY: u64 = 167;
const CORE_WORDS: u64 = 3
    * (CORE_FIRST_ENTRY + 6 * (columen_model::RECORD_ROOM as u64) + 2 * 2 * 2 + 2 * VECTORS as u64);
/// The kernel's half of a top table as the hardware layer would have
/// made it at boot: 256 words after the cores' blocks, in no untyped
/// object, each unlike any other word in the world.
const KERNEL_HALF_BASE: u64 = CORE_BASE + CORE_WORDS * 8;
const KERNEL_HALF_WORDS: u64 = 256;
/// The Device objects of a world with the control objects: a header
/// for each group of devices, after the kernel's half.
const GROUP_HEADERS: u64 =
    (KERNEL_HALF_BASE + KERNEL_HALF_WORDS * 8).div_ceil(HEADER_BYTES) * HEADER_BYTES;
const GROUPS: usize = 2;
/// The IrqControl object's header, in a world that has one.
const IRQ_HEADER: u64 = GROUP_HEADERS + GROUPS as u64 * 2 * HEADER_BYTES;
const _: () = assert!(IRQ_HEADER + HEADER_BYTES <= MEMORY2_BASE);
/// The header and the page of what the kernel publishes, in a world
/// that has such a page.
const PUBLISHED_HEADER: u64 = IRQ_HEADER + HEADER_BYTES;
const PUBLISHED_PAGE: u64 = (PUBLISHED_HEADER + HEADER_BYTES + 0xfff) & !0xfff;
const _: () = assert!(PUBLISHED_PAGE + 0x1000 <= MEMORY2_BASE);
const WORDS: usize = ((MEMORY2_BASE + (1 << MEMORY2_BITS) - BASE) / 8) as usize;

/// Entry `i` of the kernel's half.
fn kernel_entry(i: u64) -> u64 {
    0x8000_0000_0000_0063 | (i + 1) << 12
}

type S = State<OBJS, CN>;
type K = Kernel<Memory>;

/// The memory, which counts the words that are read, written and
/// zeroed in it (review finding C-B-15).
#[derive(Clone, PartialEq, Eq, Debug)]
struct Memory(ArrayMem<WORDS>);

impl Memory {
    const fn new(base: Phys, fill: u64) -> Self {
        Memory(ArrayMem::new(base, fill))
    }
}

/// What [`World::damage`] did in this test's worlds.
struct Damage {
    rng: Rng,
    /// For each word of each kind of thing, how often a change of it was
    /// noticed, how often not, and of which bits.
    seen: std::collections::BTreeMap<(&'static str, u64), (u64, u64, u64)>,
    /// How often each rule was the one that noticed.
    rules: std::collections::BTreeMap<String, u64>,
}

/// How many words a core's block has.
const CORE_BLOCK: u64 = CORE_WORDS / 3;

fn header_name(kind: ObjectType) -> &'static str {
    match kind {
        ObjectType::Untyped => "untyped header",
        ObjectType::CNode => "cnode header",
        ObjectType::Frame => "frame header",
        ObjectType::PageTable => "table header",
        ObjectType::AddressSpace => "space header",
        ObjectType::Thread => "thread header",
        ObjectType::SchedContext => "context header",
        ObjectType::IrqHandler => "handler header",
        ObjectType::Device => "device header",
        ObjectType::DmaDomain => "domain header",
        _ => "other header",
    }
}

fn body_name(kind: ObjectType) -> &'static str {
    match kind {
        ObjectType::Thread => "thread",
        ObjectType::SchedContext => "context",
        ObjectType::Endpoint => "endpoint",
        ObjectType::Reply => "reply",
        ObjectType::Notification => "notification",
        ObjectType::AddressSpace => "space",
        ObjectType::IrqHandler => "handler",
        ObjectType::PageTable => "table",
        _ => "other",
    }
}

std::thread_local! {
    /// In how many steps a thread waited that has had its turn.
    static HAD_TURN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static DAMAGE: std::cell::RefCell<Option<Damage>> = const { std::cell::RefCell::new(None) };
    static WORK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The most work of one entry in this test's worlds, and which.
    static MOST_WORK: std::cell::Cell<(u64, &'static str)> = const { std::cell::Cell::new((0, "")) };
}

fn works(words: u64) {
    WORK.set(WORK.get() + words);
}

impl Mem for Memory {
    fn load(&self, at: Phys) -> Result<u64, columen_core::Fault> {
        works(1);
        self.0.load(at)
    }

    fn store(&mut self, at: Phys, word: u64) -> Result<(), columen_core::Fault> {
        works(1);
        self.0.store(at, word)
    }

    fn zero(&mut self, from: Phys, words: u64) -> Result<(), columen_core::Fault> {
        works(words);
        self.0.zero(from, words)
    }
}

/// What one entry may read, write and zero: a quarter of the words
/// that the bound on what a run past a budget costs stands for
/// (kernel spec §8.2, 3a), which is that many steps of zeroing.
const MOST_ENTRY_WORDS: u64 = columen_kernel::MOST_OWED_STEPS * columen_abi::ZERO_STEP / 8 / 4;

/// Makes one entry of the kernel, whose work is under the bound.
fn entry<T>(name: &'static str, make: impl FnOnce() -> T) -> T {
    let before = WORK.get();
    let made = make();
    let work = WORK.get() - before;
    assert!(work <= MOST_ENTRY_WORDS, "{name}: {work} words");
    if work > MOST_WORK.get().0 {
        MOST_WORK.set((work, name));
    }
    made
}

const KEYS: Keys = Keys::new(0x0123_4567_89ab_cdef, 0xfeed_face_0bad_beef);
/// What unwritten memory holds: nothing that reads as zero or as a link.
const JUNK: u64 = 0xa5a5_a5a5_a5a5_a5a5;

/// What a method that answers with one word is asked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Asked {
    /// `Reply.Meeting`.
    Meeting,
    /// `Reply.Lost`.
    Lost,
    /// `SchedControl.InterruptTime` of a core.
    Interrupts(u8),
}

/// What a method made by its trap must have answered with.
enum Said {
    Nothing,
    /// One word, in the first message register.
    Word(u64),
    /// Words in the caller's message buffer.
    Buffer(Vec<u64>),
    /// The registers the thread keeps, there; or those it was given
    /// are what it keeps.
    Kept(ObjId, Option<[u64; 20]>),
}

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
    /// The Device of the group with this number, by the control
    /// capability, into the last slot.
    IssueDevice(SlotRef, u16, SlotRef),
    /// The DMA domain in front of the device, and no longer.
    Attach(SlotRef, SlotRef),
    Detach(SlotRef, SlotRef),
    /// Not a call: the machine changes what stands between a group's
    /// devices and the others, or puts it back.
    PathMoved(u16, bool),
    Unmap(SlotRef),
    Seal(SlotRef),
    /// The page of trap stubs of the space: the frame, and whether a
    /// trap from elsewhere goes to the entry in it.
    SetTrapPage(SlotRef, SlotRef, bool),
    /// The thread runs in the space.
    SetSpace(SlotRef, SlotRef),
    /// The frame is the thread's message buffer.
    SetBuffer(SlotRef, SlotRef),
    /// Where the thread's faults are reported.
    SetFaultEndpoint(SlotRef, Option<SlotRef>, u32),
    /// The notification the thread listens to while it receives.
    BindNotification(SlotRef, Option<SlotRef>),
    /// The thread the core runs faults.
    Faulted,
    /// The thread's slot addresses start at the CNode.
    SetRoot(SlotRef, SlotRef, u32),
    /// The thread and the SchedContext.
    BindSched(SlotRef, SlotRef),
    SetReserve(SlotRef, Option<SlotRef>),
    /// The SchedContext names the other as its second, or none.
    SetSecond(SlotRef, SlotRef, Option<SlotRef>),
    /// The level of a thread, on the authority of another.
    SetPriority(SlotRef, u8, SlotRef),
    /// The level and the most that go with a SchedContext, by the
    /// SchedControl.
    SetSchedPriority(SlotRef, SlotRef, u8, u8),
    /// What the Reply object says of its caller: both questions.
    ReplyAsks(SlotRef),
    /// A method whose answer is one word: among cores only.
    Ask(Asked, SlotRef),
    UnbindSched(SlotRef),
    /// By the control capability, time into the SchedContext or out.
    Configure(SlotRef, SlotRef, bool),
    Resume(SlotRef),
    Suspend(SlotRef),
    /// `Thread.ReadRegisters`, `Thread.WriteRegisters` with the words
    /// given, and `Thread.ReadFaults`: among cores only.
    ReadRegisters(SlotRef),
    WriteRegisters(SlotRef, [u64; 20]),
    ReadFaults(SlotRef),
    /// `SchedContext.Consumed`: among cores only.
    Consumed(SlotRef),
    /// Not a call: the kernel stops a thread that has no address space.
    Fault(ObjId),
    /// A revoke as the call of this thread.
    RevokeAs(ObjId, SlotRef, u32),
    /// A call by this thread: its endpoint capability, what it offers,
    /// where it takes what comes with the answer, what it accepts.
    Call(ObjId, A, Vec<(A, Give)>, Vec<A>, Accept, u32),
    /// A receive by this thread: its endpoint capability, its Reply
    /// capability, where it takes capabilities, what it accepts.
    Recv(ObjId, A, A, Vec<A>, Accept, u32),
    /// An answer through the Reply capability in the slot.
    Reply(SlotRef, Vec<(SlotRef, Give)>),
    /// A send to a receiver that waits, or not at all.
    SendNow(SlotRef, Vec<(SlotRef, Give)>, u32),
    /// A signal through the notification capability in the slot.
    Signal(SlotRef),
    /// An interrupt handler by the control capability, from the
    /// memory, for the entries (first, how many) of the table of the
    /// device's group, on the core, into the last slot.
    IssueHandler {
        control: SlotRef,
        untyped: SlotRef,
        device: SlotRef,
        span: (u8, u8),
        core: u8,
        dst: SlotRef,
    },
    /// The handler signals the notification.
    SetNotification(SlotRef, SlotRef),
    /// The driver has seen to the handler's device.
    Ack(SlotRef),
    /// A wait by this thread at the notification its capability
    /// names, or only a look.
    Wait(ObjId, A, bool),
    /// The same by the thread its core runs, with a deadline: nought
    /// only looks.
    WaitUntil(A, u64),
    /// A call by the thread its core runs, with a deadline for the
    /// whole call and no capability.
    CallUntil(A, u64),
    /// A receive by the thread its core runs, at the endpoint and
    /// with the Reply object its capabilities name, with a deadline:
    /// nought only looks.
    RecvUntil(A, A, u64),
    /// The `ReplyRecv` trap by the thread its core runs: the answer
    /// through the Reply capability at the first address, then a
    /// receive at the endpoint with the same Reply object and a
    /// deadline.
    ReplyRecv(A, A, u64, Option<A>),
    /// Among cores, by the thread the core runs: the `Send` trap on
    /// the capability at the address.
    SendAt(A),
    /// Among cores, by the thread the core runs: the `Signal` trap
    /// on the capability at the address.
    SignalAt(A),
    /// `SchedControl.Configure` with a budget, a period and a core.
    ConfigureBudget(SlotRef, SlotRef, u64, u64, u8),
    /// A `Call` trap that is wrong on purpose ([`World::probe`]):
    /// the address of its capability, the word for its header, its
    /// words, and the error it must be refused with.
    Probe(A, u64, [u64; 6], &'static str),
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
/// The steps the trap code gives a method that is made in steps
/// (`STEPS` in `columen_kernel::call`).
const TRAP_STEPS: u32 = 32;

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

/// The size the kernel is given for one the model is given: a CNode
/// of the model has one size, its 0, and any other it is given is
/// one the kernel refuses too.
fn kernel_bits(kind: Kind, bits: u8) -> u8 {
    match kind {
        Kind::CNode if bits == 0 => SLOT_COUNT_BITS,
        Kind::CNode => 0,
        _ => bits,
    }
}

/// The kernel's address for one of the model's: every index one more.
fn addr(a: A) -> columen_abi::SlotAddr {
    let index = u32::from(a.index) + 1;
    match a.via {
        None => columen_abi::SlotAddr::root(index),
        Some(via) => columen_abi::SlotAddr::within(u32::from(via) + 1, index).unwrap(),
    }
}

const ALL_KINDS: [Kind; 15] = [
    Kind::Device,
    Kind::Untyped,
    Kind::CNode,
    Kind::Endpoint,
    Kind::Notification,
    Kind::Frame,
    Kind::AddressSpace,
    Kind::DmaDomain,
    Kind::PageTable,
    Kind::ExecGrant,
    Kind::IommuControl,
    Kind::Thread,
    Kind::SchedContext,
    Kind::SchedControl,
    Kind::Reply,
];

fn answered(a: columen_model::Answered) -> columen_core::Answered {
    match a {
        columen_model::Answered::Whole => columen_core::Answered::Whole,
        columen_model::Answered::WithoutCapabilities => columen_core::Answered::WithoutCapabilities,
        columen_model::Answered::Nobody => columen_core::Answered::Nobody,
    }
}

fn give(g: Give) -> columen_core::Give {
    match g {
        Give::Move => columen_core::Give::Move,
        Give::Copy(mask) => columen_core::Give::Copy(rights(mask)),
    }
}

/// The kernel's form of what a receiver accepts: the same kinds.
fn accepts(a: Accept) -> columen_core::Accept {
    let mut kinds = columen_core::Kinds::NONE;
    for kind in ALL_KINDS {
        if a.kinds.contains(kind) {
            kinds = kinds.with(kind_of(kind));
        }
    }
    columen_core::Accept {
        moved: a.moved,
        owner: a.owner,
        kinds,
    }
}

#[derive(Default, Debug)]
struct Seen {
    /// Devices issued, issued for a group that had one before,
    /// attached and taken away by a call.
    devices_issued: u64,
    /// How often the kernel asked whether a group's path stands, and
    /// how often an attach was refused because it does not.
    path_asked: u64,
    path_refused: u64,
    devices_again: u64,
    attached: u64,
    detached: u64,
    /// Waiting: states seen with a caller in a queue, a receiver in a
    /// queue, a caller held for its answer; with a thread whose wait
    /// was ended from outside, whose endpoint or Reply object went,
    /// that was sent away with an error of its own.
    callers_queued: u64,
    receivers_queued: u64,
    held_for_answer: u64,
    /// Threads seen waiting at a notification, signals that woke one,
    /// waits that began, and notifications seen with bits.
    notified: u64,
    signals_woke: u64,
    waits_begun: u64,
    bits_kept: u64,
    /// Steps after which a notification held a bit only a badge gives.
    badge_kept: u64,
    /// Signals that sent a waiter away, and waits that took the
    /// place of one that could no longer be served.
    signal_sent_away: u64,
    wait_took_place: u64,
    cancelled: u64,
    peer_gone: u64,
    sent_away: u64,
    /// Meetings: a call that found a receiver, a receive that found a
    /// caller, answers, sends; and those that carried capabilities.
    met_by_call: u64,
    met_by_recv: u64,
    answered: u64,
    /// The words of messages (review finding C-IPC-2): a thread found
    /// with the words of the caller or sender it met, with the words
    /// of its answer, a queued caller with its own, and a thread
    /// whose words went when its wait was ended.
    words_met: u64,
    words_answered: u64,
    /// Long messages whose words went from a buffer into a buffer:
    /// all, those of a caller that had waited in a queue, those of an
    /// answer, and those between two threads that share one frame.
    long_copied: u64,
    /// Receives a signal ended, and receives answered at once with
    /// bits that were there (kernel spec §6.3a).
    heard_signal: u64,
    heard_at_once: u64,
    /// States in which a SchedContext was lent, lent through more
    /// than one Reply object, and lent but bound to no thread.
    lent: u64,
    lent_deep: u64,
    lent_unheld: u64,
    lent_away: u64,
    asked: u64,
    asked_there: u64,
    asked_lost: u64,
    asked_refused: u64,
    lent_behind: u64,
    /// Threads seen to run on their reserve; and, of calls made by a
    /// thread on its reserve: a receive that waited (the reserve
    /// off), one that met a caller whose time took over, that on
    /// another core's time, and a call refused because a reserve
    /// is not lent.
    reserve_on: u64,
    reserve_did: [u64; 4],
    /// Of those a signal ended: the signaller's core was the
    /// receiver's own.
    heard_same_core: u64,
    /// Receives that met a caller while bits waited their turn at
    /// the bound notification (review finding C-N-3).
    heard_in_turn: u64,
    long_from_queue: u64,
    long_answered: u64,
    long_shared: u64,
    words_queued: u64,
    words_gone: u64,
    sent: u64,
    carried_by_call: u64,
    carried_by_recv: u64,
    carried_by_answer: u64,
    carried_by_send: u64,
    /// A message after which the capabilities to frames of device
    /// memory were not where they had been.
    device_in_message: u64,
    /// Endpoints seen being destroyed, and set aside in their own
    /// slot; queues that went from one kind of thread to the other.
    endpoint_zombies: u64,
    endpoints_set_aside: u64,
    queue_turns: u64,
    /// SchedContexts bound, threads that can run in a space, threads
    /// with a revoke, threads being destroyed, threads that are or
    /// have a husk, threads holding the last capability to their root,
    /// and to their fault endpoint with threads waiting there (alive,
    /// and being destroyed).
    sched_bound: u64,
    threads_ready: u64,
    thread_revokes: u64,
    thread_zombies: u64,
    thread_husks: u64,
    sole_roots: u64,
    sole_endpoints: [u64; 2],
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
    /// Pages of trap stubs registered, and steps after which such a
    /// page was seen mapped at its address.
    trap_pages: u64,
    trap_page_mapped: u64,
    /// Mappings whose first free place was over a trap page, and those
    /// of them the kernel was asked for and refused.
    trap_page_asked: u64,
    trap_page_kept: u64,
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
    /// Calls of `Retype` that zeroed a step and made nothing.
    zero_steps: u64,
    /// Words of clean memory read and found zero, over all the steps.
    clean_words: u64,
    /// Steps after which an untyped object had less clean memory than
    /// before, counted from its start: its reset, with some standing.
    clean_lost: u64,
    /// Steps after which clean memory ended where new headers begin,
    /// lower than it was.
    clean_to_headers: u64,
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
    /// Where the headers of the objects made at boot are, and which
    /// object the next sweep counts for.
    boot_headers: Vec<Phys>,
    sweeps: u32,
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
    /// Whether the generator makes calls that wait.
    ipc: bool,
    /// Whether the generator reads and writes threads' registers.
    registers: bool,
    /// The words each thread carries, as the harness has it from who
    /// met whom: the model has no words. And how many messages were
    /// made, which every message says of itself.
    carried: HashMap<u16, columen_core::Message>,
    messages: u64,
    /// Whether some messages are long: more words than registers
    /// hold, the rest written to the sender's message buffer before
    /// the call. Without cores, the thread that sends and answers
    /// where the call does not say. And every frame that is a
    /// thread's buffer as the harness has it from who met whom.
    longs: bool,
    sender: Option<ObjId>,
    shadow: HashMap<u16, Vec<u64>>,
    /// Each untyped object's watermark and clean memory after the last
    /// step, by where its header is.
    cleans: HashMap<u64, (u64, u64)>,
    /// For each of those frames, how many hints the model had
    /// counted there when the harness last looked (kernel spec
    /// §6.2d), and how many it has seen counted in all.
    hinted: HashMap<u16, u64>,
    hints: u64,
    /// Among cores: the thread the calling core ran when the step
    /// began, which is the caller or receiver of a thread's call.
    actor: Option<ObjId>,
    /// A slot that holds a capability to a thread with a right
    /// taken away, and the slot of the capability it was copied
    /// from: a call on the second is now and then made on the first
    /// where calls are made as traps.
    lesser: Option<(SlotRef, SlotRef)>,
    /// While a trap that is wrong on purpose is made
    /// ([`World::probe`]): none is made within it.
    probing: bool,
    /// Among cores: the core that makes the step's call.
    acting: Option<usize>,
    /// Each endpoint's queue as it was last read: the endpoint's birth
    /// stamp, whether receivers waited, and the threads.
    queues: HashMap<u16, (u64, bool, Vec<u16>)>,
    /// In a world with cores: the joined model and the hardware.
    cored: Option<Box<Cored>>,
    /// In a world with cores: the entries of each table (by object and
    /// birth stamp) that a frame was ever mapped at. No address is
    /// used twice, so that "forget this address" and the model's
    /// "forget this mapping" say the same.
    used: HashSet<(u16, u64, u64)>,
    /// In a world with cores: where a mapping through a capability (by
    /// its birth stamp) in a table (by object and birth stamp) was put.
    /// The joined model tells mappings apart by the capability, not by
    /// the address, so one capability is always mapped at the same
    /// place of one table with one access.
    place_of: HashMap<(u64, u16, u64, Access), u64>,
    /// The page of trap stubs each address space registered, as the
    /// kernel had it then, by the model's object and its birth stamp:
    /// it never changes.
    traps: HashMap<(u16, u64), columen_core::TrapPage>,
}

/// Where in its trap page an address space that asks for trap dispatch
/// has the entry.
const TRAP_ENTRY: u16 = 0x7c0;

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
        Kind::Endpoint => ObjectType::Endpoint,
        Kind::Reply => ObjectType::Reply,
        Kind::Notification => ObjectType::Notification,
        Kind::Device => ObjectType::Device,
        Kind::IrqControl => ObjectType::IrqControl,
        Kind::IrqHandler => ObjectType::IrqHandler,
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
        E::AlreadyBound => "AlreadyBound",
        E::NotMapped => "NotMapped",
        E::NotConfigured => "NotConfigured",
        E::NotEmpty => "NotEmpty",
        E::PathChanged => "PathChanged",
        E::NoVector => "NoVector",
        E::Sealed => "Sealed",
        E::MappingConflict => "MappingConflict",
        E::NotSealed => "NotSealed",
        E::NotReady => "NotReady",
        E::TimedOut => "TimedOut",
        E::PeerGone => "PeerGone",
        E::ReplyUsed => "ReplyUsed",
        E::NotAccepted => "NotAccepted",
        E::Cancelled => "Cancelled",
        E::Busy => "Busy",
        // To a trap that is wrong on purpose only.
        E::BadMethod => "BadMethod",
        E::Unsupported => "Unsupported",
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
        Error::AlreadyBound => "AlreadyBound",
        Error::NotMapped => "NotMapped",
        Error::NotConfigured => "NotConfigured",
        Error::NotEmpty => "NotEmpty",
        Error::PathChanged => "PathChanged",
        Error::NoVector => "NoVector",
        Error::Sealed => "Sealed",
        Error::MappingConflict => "MappingConflict",
        Error::NotSealed => "NotSealed",
        Error::NotReady => "NotReady",
        Error::TimedOut => "TimedOut",
        Error::PeerGone => "PeerGone",
        Error::ReplyUsed => "ReplyUsed",
        Error::NotAccepted => "NotAccepted",
        Error::Cancelled => "Cancelled",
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
    /// The machine changes a group's path, for the model and for
    /// what the kernel is told when it asks.
    fn path_moved(&mut self, group: u16, moved: bool) {
        self.model.path_moved(group, moved);
        if let Some(cored) = self.cored.as_deref_mut() {
            cored.joined.path_moved(group, moved);
            if moved {
                cored.hw.paths_moved.insert(group);
            } else {
                cored.hw.paths_moved.remove(&group);
            }
        }
    }

    /// What the machine says when the kernel asks whether a group's
    /// path stands: as things are now.
    fn paths(&self) -> impl Fn(u16) -> bool + 'static {
        let moved: Vec<bool> = (0..=GROUPS as u16)
            .map(|group| match self.cored.as_deref() {
                Some(cored) => cored.joined.path_has_moved(group),
                None => self.model.path_has_moved(group),
            })
            .collect();
        move |group| !moved[usize::from(group)]
    }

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
        World::boot_inner(untyped_bits, full, sched, device, false)
    }

    /// A world of the larger size with the control objects, run by
    /// `CORES` cores beside the joined model.
    fn boot_cores(device: bool) -> World {
        World::boot_inner(BIG_BITS, true, false, device, true)
    }

    fn boot_inner(untyped_bits: u8, full: bool, sched: bool, device: bool, cores: bool) -> World {
        World::boot_regions(untyped_bits, full, sched, usize::from(device), cores)
    }

    /// A small world whose memory is in two ranges, with nothing else.
    fn boot_two_ranges() -> World {
        World::boot_memory(UNTYPED_BITS, false, false, 0, false, true)
    }

    /// A world with `devices` ranges of device memory, none to two. The
    /// second takes the first free slot of the root CNode, so the
    /// prepared worlds, which begin there, have one.
    fn boot_regions(
        untyped_bits: u8,
        full: bool,
        sched: bool,
        devices: usize,
        cores: bool,
    ) -> World {
        World::boot_memory(untyped_bits, full, sched, devices, cores, false)
    }

    /// The same, and with `more` the memory the system is made from is
    /// in two ranges: the second has the slot after the first's, which
    /// a world with a SchedControl or two ranges of device memory has
    /// no room for.
    fn boot_memory(
        untyped_bits: u8,
        full: bool,
        sched: bool,
        devices: usize,
        cores: bool,
        more: bool,
    ) -> World {
        World::boot_whole(untyped_bits, full, sched, devices, cores, more, false)
    }

    /// A world with the control objects, three cores and the
    /// IrqControl object: interrupt handlers can be made in it.
    fn boot_handlers() -> World {
        World::boot_whole(BIG_BITS, true, false, 0, true, false, true)
    }

    /// With `irq` the world has the IrqControl object, which takes
    /// the slot a second range of memory or of device memory would.
    fn boot_whole(
        untyped_bits: u8,
        full: bool,
        sched: bool,
        devices: usize,
        cores: bool,
        more: bool,
        irq: bool,
    ) -> World {
        World::boot_made(
            (untyped_bits, full, sched, devices),
            (cores, more, irq),
            false,
        )
    }

    /// A world of the larger size with the control objects and the
    /// page the kernel publishes.
    fn boot_published() -> World {
        World::boot_made((BIG_BITS, true, false, 0), (false, false, false), true)
    }

    /// With `published` the world has the page the kernel publishes,
    /// whose capability takes the slot before the IrqControl's.
    fn boot_made(
        (untyped_bits, full, sched, devices): (u8, bool, bool, usize),
        (cores, more, irq): (bool, bool, bool),
        published: bool,
    ) -> World {
        let device = devices != 0;
        let model = if sched {
            S::boot_with_sched_sized(untyped_bits, CNODE_BITS).unwrap()
        } else if full {
            S::boot_full_sized(untyped_bits, CNODE_BITS).unwrap()
        } else {
            S::boot_sized(untyped_bits, CNODE_BITS).unwrap()
        };
        let model = if device {
            model
                .with_devices(&[DEVICE_BITS, DEVICE2_BITS][..devices])
                .unwrap()
        } else {
            model
        };
        let model = if more {
            model.with_memory(&[MEMORY2_BITS]).unwrap()
        } else {
            model
        };
        let model = if full {
            model.with_group_count(GROUPS as u16)
        } else {
            model
        };
        let model = if irq {
            model
                .with_irq_control()
                .unwrap()
                .with_vectors(VECTORS)
                .with_handler_cores(CORES as u8)
        } else {
            model
        };
        let model = if published {
            model.with_published().unwrap()
        } else {
            model
        };
        let mut mem = Memory::new(Phys::new(BASE).unwrap(), JUNK);
        let template = Phys::new(KERNEL_HALF_BASE).unwrap();
        for i in 0..KERNEL_HALF_WORDS {
            mem.store(template.word(i).unwrap(), kernel_entry(i))
                .unwrap();
        }
        let regions = [
            DeviceMemory {
                header: Phys::new(DEVICE_HEADER).unwrap(),
                base: Phys::new(DEVICE_BASE).unwrap(),
                bits: DEVICE_BITS,
            },
            DeviceMemory {
                header: Phys::new(DEVICE2_HEADER).unwrap(),
                base: Phys::new(DEVICE2_BASE).unwrap(),
                bits: DEVICE2_BITS,
            },
        ];
        let second = [MoreMemory {
            header: Phys::new(MEMORY2_HEADER).unwrap(),
            base: Phys::new(MEMORY2_BASE).unwrap(),
            bits: MEMORY2_BITS,
        }];
        let boot = Boot {
            kernel_half: Some(template),
            irq_control: irq.then(|| Phys::new(IRQ_HEADER).unwrap()),
            published: published.then(|| Published {
                header: Phys::new(PUBLISHED_HEADER).unwrap(),
                page: Phys::new(PUBLISHED_PAGE).unwrap(),
            }),
            groups: full.then(|| Groups {
                base: Phys::new(GROUP_HEADERS).unwrap(),
                count: GROUPS as u16,
            }),
            owned: &[],
            more: &second[..usize::from(more)],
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
            devices: &regions[..devices],
            cores: cores.then(|| CoreMemory {
                base: Phys::new(CORE_BASE).unwrap(),
                cores: CORES as u8,
                record_full: columen_model::RECORD_FULL as u8,
                vectors: VECTORS,
            }),
        };
        assert!(boot.cores.is_none_or(|c| c.words() == CORE_WORDS));
        let irq_index = boot.irq_control_index();
        let published_index = boot.published_index();
        let device_indexes = [boot.device_index_of(0), boot.device_index_of(1)];
        let (grant_index, iommu_index) = (boot.exec_grant_index(), boot.iommu_control_index());
        let sched_index = boot.sched_control_index();
        let memory_index = boot.memory_index_of(0);
        let boot_headers = boot.headers().collect();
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
            boot_headers,
            sweeps: 0,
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
            ipc: false,
            registers: false,
            queues: HashMap::new(),
            carried: HashMap::new(),
            messages: 0,
            longs: false,
            sender: None,
            shadow: HashMap::new(),
            cleans: HashMap::new(),
            hinted: HashMap::new(),
            hints: 0,
            actor: None,
            probing: false,
            lesser: None,
            acting: None,
            cored: None,
            used: HashSet::new(),
            place_of: HashMap::new(),
            traps: HashMap::new(),
        };
        if cores {
            // Handed what each core runs, until `keep_queues`.
            w.kernel.free_dispatch();
            w.cored = Some(Box::new(Cored {
                serve_first: false,
                ready: false,
                on: None,
                joined: J::new(w.model.clone(), JoinRules::SPEC),
                hw: Hw {
                    under: Some(Under::new()),
                    ..Hw::default()
                },
                seen: CoreSeen::default(),
                core: 0,
                log: Vec::new(),
                traps: false,
                trapped: [None; CORES],
                gone: false,
                by_trap: 0,
                methods_by_trap: 0,
                answers: [(0, 0); CORES],
                probe: Rng(0x5eed_0bad_0c0d_e5ed),
                said: columen_core::Answered::Whole,
                until: u64::MAX,
                unfound: 0,
            }));
            // Every core of these worlds runs.
            for core in 0..CORES {
                assert_eq!(w.kernel.start_core(core as u32), Ok(()));
            }
        }
        for (n, base) in [DEVICE_BASE, DEVICE2_BASE]
            .into_iter()
            .enumerate()
            .take(devices)
        {
            let slot = S::device_untyped_slot_of(n);
            assert_eq!(u32::from(slot.index) + 1, device_indexes[n]);
            let object = w.kernel.cap(w.slot_at(slot)).unwrap().unwrap().object;
            let id = w.model.slot_view(slot).unwrap().cap.unwrap().obj;
            assert!(object.is_device(w.kernel.mem()).unwrap());
            assert_eq!(object.body(w.kernel.mem()).unwrap().raw(), base);
            w.headers.insert(id.0, object);
        }
        if more {
            let slot = S::memory_untyped_slot_of(0);
            assert_eq!(u32::from(slot.index) + 1, memory_index);
            let object = w.kernel.cap(w.slot_at(slot)).unwrap().unwrap().object;
            let id = w.model.slot_view(slot).unwrap().cap.unwrap().obj;
            assert!(!object.is_device(w.kernel.mem()).unwrap());
            assert_eq!(object.body(w.kernel.mem()).unwrap().raw(), MEMORY2_BASE);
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
            if irq {
                controls.push((w.model.irq_control_slot().unwrap(), irq_index));
            }
            for (slot, index) in controls {
                assert_eq!(u32::from(slot.index) + 1, index);
                let at = w.slot_at(slot);
                let object = w.kernel.cap(at).unwrap().unwrap().object;
                let id = w.model.slot_view(slot).unwrap().cap.unwrap().obj;
                w.headers.insert(id.0, object);
            }
        }
        if published {
            // The published page's capability is where the model has
            // it, and its object is the header the kernel was given.
            let page = w.model.published().unwrap();
            let slot = (0..1u16 << SLOT_COUNT_BITS)
                .map(|index| SlotRef {
                    cnode: S::ROOT_CNODE,
                    index,
                })
                .find(|r| {
                    let cap = w.model.slot_view(*r).ok().and_then(|v| v.cap);
                    cap.is_some_and(|c| c.obj == page)
                })
                .unwrap();
            assert_eq!(u32::from(slot.index) + 1, published_index);
            let object = w.kernel.cap(w.slot_at(slot)).unwrap().unwrap().object;
            w.headers.insert(page.0, object);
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
        } else if cnode.kind(self.kernel.mem()).unwrap() == ObjectType::IrqHandler {
            self.kernel
                .handler_slot(cnode, u32::from(r.index) + 1)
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
    fn map_address(
        &self,
        frame: SlotRef,
        space: SlotRef,
        under: ObjId,
        access: Access,
    ) -> (ObjId, u64) {
        self.map_address_at(frame, space, under, access, true)
    }

    /// As `map_address`; with `keep_off` unset the page of trap stubs
    /// of the space is a place like any other, for a mapping the
    /// kernel is to refuse.
    fn map_address_at(
        &self,
        frame: SlotRef,
        space: SlotRef,
        under: ObjId,
        access: Access,
        keep_off: bool,
    ) -> (ObjId, u64) {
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
                let born = self.model.obj_view(under).unwrap().born;
                let made = self.model.slot_view(frame).map_or(0, |v| v.born);
                if let Some(first) = self.place_of.get(&(made, under.0, born, access)) {
                    return (under, address(*first));
                }
                let free = (0..512 / pages).map(|n| n * pages).find(|first| {
                    address(*first) >= lowest
                        && !(keep_off
                            && self.trap_page_in_the_way(
                                space,
                                frame,
                                address(*first),
                                bits,
                                access,
                            ))
                        && (0..pages).all(|k| {
                            h.entry(self.kernel.mem(), first + k).unwrap() == 0
                                && !self.used.contains(&(under.0, born, first + k))
                        })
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

    /// Whether a mapping of `2^bits` bytes at `vaddr` would lie over
    /// the page of trap stubs of the space and is not that page
    /// itself, to be run: the kernel refuses it, and the model, which
    /// has no addresses, knows nothing of it. The harness maps there
    /// only what the kernel takes.
    fn trap_page_in_the_way(
        &self,
        space: Option<ObjId>,
        frame: SlotRef,
        vaddr: u64,
        bits: u8,
        access: Access,
    ) -> bool {
        let Some(space) = space else {
            return false;
        };
        let view = self.model.obj_view(space).unwrap();
        let (Some((stubs, born, _)), Some(page)) =
            (view.trap, self.traps.get(&(space.0, view.born)))
        else {
            return false;
        };
        let over = vaddr < page.address + columen_core::TrapPage::BYTES
            && page.address < vaddr + (1u64 << bits);
        let itself = self
            .model
            .slot_view(frame)
            .ok()
            .and_then(|v| v.cap)
            .is_some_and(|c| c.obj == stubs && self.model.obj_view(stubs).unwrap().born == born);
        over && !(itself && access == Access::Exec)
    }

    /// The call registered the page of trap stubs of the space in
    /// `space`: the kernel has the frame the model has, at the address
    /// its capability maps it at.
    fn note_trap(&mut self, space: SlotRef, frame: SlotRef) {
        let obj = self.model.slot_view(space).unwrap().cap.unwrap().obj;
        let view = self.model.obj_view(obj).unwrap();
        let (stubs, _, dispatch) = view.trap.unwrap();
        let mem = self.kernel.mem();
        let page = self.headers[&obj.0].trap_page(mem).unwrap().unwrap();
        let h = self.headers[&stubs.0];
        assert_eq!(
            (page.frame, page.frame_born),
            (h.at().raw(), h.born(mem).unwrap())
        );
        assert_eq!(page.dispatch, dispatch.then_some(TRAP_ENTRY));
        let m = self.model.slot_view(frame).unwrap().mapping.unwrap();
        let record = self.slot_at(frame).mapping(mem).unwrap().unwrap();
        let (_, indexes) = self.path(m.table).unwrap();
        let address = indexes
            .iter()
            .chain([&record.index])
            .enumerate()
            .fold(0, |v, (n, x)| v | (x << (39 - 9 * n)));
        assert_eq!(page.address, address, "the trap page is where it is mapped");
        assert!(self.traps.insert((obj.0, view.born), page).is_none());
    }

    /// Both zero `bytes` a call from here on, so that memory as small
    /// as a test's takes several calls to zero.
    fn zero_in_steps_of(&mut self, bytes: u64) {
        self.model = self.model.clone().with_zero_step(bytes).unwrap();
        self.kernel.zero_in_steps_of(bytes).unwrap();
        if let Some(c) = self.cored.as_mut() {
            c.joined.zero_in_steps_of(bytes).unwrap();
        }
    }

    /// One run past a budget is owed `counts` at most, in both.
    fn owe_at_most(&mut self, counts: u64) {
        self.model.owe_at_most(counts);
        self.kernel.owe_at_most(counts);
        if let Some(c) = self.cored.as_mut() {
            c.joined.owe_at_most(counts);
        }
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
        // Born zero, every word, whatever the memory held before. (A
        // handler is seen here only after the call that made it has
        // put the device's capability in it.)
        if !matches!(k.kind, ObjectType::Untyped | ObjectType::IrqHandler) {
            let mem = self.kernel.mem();
            let body = h.body(mem).unwrap();
            for word in 0..(1u64 << h.bits(mem).unwrap()) / 8 {
                let at = body.word(word).unwrap();
                assert_eq!(
                    columen_core::Mem::load(mem, at),
                    Ok(0),
                    "word {word} of a new {:?}",
                    k.kind
                );
            }
        }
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
        if self.cored.is_some() {
            return self.apply_cored(op);
        }
        // The message a call, an answer or a send of this step
        // carries, made first: what a sender wrote to its buffer is
        // there whether the call is refused or not.
        let from = match op {
            Op::Call(t, ..) => u64::from(t.0),
            _ => u64::MAX,
        };
        let sender = match op {
            Op::Call(t, ..) => Some(*t),
            Op::SendNow(..) | Op::Reply(..) => self.sender,
            _ => None,
        };
        let (tag, long) = self.tag([from, 1, 2, 3], sender);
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
        // Callers in a queue with what they offer, and where the
        // capabilities to frames of device memory are.
        let offering: Vec<(ObjId, usize)> = self
            .threads()
            .into_iter()
            .filter_map(|t| match self.model.wait_of(t) {
                Some(Wait::Calling { items, .. }) => Some((t, items.iter().flatten().count())),
                _ => None,
            })
            .collect();
        let device_frames =
            |w: &World| w.slots_where(|c| c.is_some_and(|c| w.devices.contains_key(&c.obj.0)));
        let device_before = device_frames(self);
        // The message a call, an answer or a send of this step
        // carries: it says who sent it and which message it is, so
        // that words that reach anyone else are seen.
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
                // One call each: both zero a step, or both make.
                let m = self.model.retype_step(*untyped, *kind, model_bits, dsts);
                let k =
                    self.kernel
                        .retype(self.name(*untyped), kind_of(*kind), kernel_bits, &names);
                if m == Ok(Progress::Done) && k == Ok(columen_core::Progress::Done) {
                    for d in dsts {
                        self.note_made(*d);
                    }
                }
                self.seen.zero_steps += u64::from(k == Ok(columen_core::Progress::Preempted));
                (
                    from_model(m, |p| p == Progress::Done),
                    from_kernel(k, |p| p == columen_core::Progress::Done),
                )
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
            Op::Map(frame, space, under, access, grant) => 'map: {
                let kernel_access = match access {
                    Access::Read => columen_abi::Access::Read,
                    Access::Write => columen_abi::Access::Write,
                    Access::Exec => columen_abi::Access::Exec,
                };
                // Every other time the first free place is over the
                // page of trap stubs, the kernel is asked for it: it
                // refuses what the model, which has no addresses,
                // would take, and nothing changes.
                let (table, over) = self.map_address_at(*frame, *space, *under, *access, false);
                let space_obj = self
                    .model
                    .slot_view(*space)
                    .ok()
                    .and_then(|v| v.cap)
                    .map(|c| c.obj);
                let bits = self
                    .model
                    .slot_view(*frame)
                    .ok()
                    .and_then(|v| v.cap)
                    .filter(|c| c.kind == Kind::Frame)
                    .map_or(12, |c| self.model.obj_view(c.obj).unwrap().bits);
                if self.trap_page_in_the_way(space_obj, *frame, over, bits, *access) {
                    self.seen.trap_page_asked += 1;
                    if self.seen.trap_page_asked % 2 == 1 {
                        let m =
                            self.model
                                .clone()
                                .map_at(*frame, *space, Some(table), *access, *grant);
                        let k = self.kernel.map(
                            self.name(*frame),
                            self.name(*space),
                            over,
                            kernel_access,
                            grant.map(|g| self.name(g)),
                        );
                        let k = from_kernel(k, |()| true);
                        if m.is_ok() || k == Err("MappingConflict") {
                            assert_eq!(k, Err("MappingConflict"), "a mapping over the trap page");
                            self.seen.trap_page_kept += 1;
                            break 'map (Err("MappingConflict"), Err("MappingConflict"));
                        }
                        // Refused for something the model knows too.
                        let m = from_model(m, |()| true);
                        assert_eq!(m, k, "a mapping over the trap page");
                        break 'map (m, k);
                    }
                }
                let (table, vaddr) = self.map_address(*frame, *space, *under, *access);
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
            Op::IssueDevice(control, group, dst) => {
                let m = self.model.issue_device(*control, *group, *dst);
                let k = self
                    .kernel
                    .issue_device(self.name(*control), *group, self.name(*dst));
                if m.is_ok() && k.is_ok() {
                    let obj = self.model.slot_view(*dst).unwrap().cap.unwrap().obj;
                    let h = self.kernel.cap(self.slot_at(*dst)).unwrap().unwrap().object;
                    assert_eq!(self.kernel.group(*group).unwrap(), Some(h));
                    assert_eq!(self.kernel.group_of(h).unwrap(), *group);
                    assert_eq!(self.model.group_of(obj), Some(*group));
                    if self.old_headers.remove(&h.at().raw()) {
                        self.seen.devices_again += 1;
                    }
                    assert!(self.headers.insert(obj.0, h).is_none());
                    self.seen.devices_issued += 1;
                }
                (from_model(m, |()| true), from_kernel(k, |()| true))
            }
            Op::PathMoved(group, moved) => {
                self.path_moved(*group, *moved);
                (Ok(true), Ok(true))
            }
            Op::Attach(domain, device) => {
                let m = self.model.attach(*domain, *device);
                // The kernel asks the machine, once at most and for
                // the group of the device it was given.
                let stands = self.paths();
                let asked = std::cell::Cell::new(None);
                let k = self
                    .kernel
                    .attach(self.name(*domain), self.name(*device), |group| {
                        assert_eq!(asked.replace(Some(group)), None, "asked twice");
                        stands(group)
                    });
                if let Some(group) = asked.get() {
                    let device = self.model.cap(*device).unwrap().unwrap().obj;
                    assert_eq!(self.model.group_of(device), Some(group));
                    self.seen.path_asked += 1;
                }
                if m.is_ok() {
                    self.seen.attached += 1;
                }
                if m == Err(Error::PathChanged) {
                    self.seen.path_refused += 1;
                }
                (from_model(m, |()| true), from_kernel(k, |()| true))
            }
            Op::Detach(domain, device) => {
                let m = self.model.detach_from(*domain, *device);
                let k = self
                    .kernel
                    .detach_from(self.name(*domain), self.name(*device));
                if m.is_ok() {
                    self.seen.detached += 1;
                }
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
            Op::SetTrapPage(space, frame, dispatch) => {
                let m = self.model.set_trap_page(*space, *frame, *dispatch);
                let k = self.kernel.set_trap_page(
                    self.name(*space),
                    self.name(*frame),
                    dispatch.then_some(TRAP_ENTRY),
                );
                if m.is_ok() && k.is_ok() {
                    self.note_trap(*space, *frame);
                    self.seen.trap_pages += 1;
                }
                (from_model(m, |()| true), from_kernel(k, |()| true))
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
                        let m = self
                            .model
                            .retype_at_step(r, *untyped, *kind, model_bits, dsts);
                        let k = self.kernel.retype_at(
                            h,
                            addr(*untyped),
                            kind_of(*kind),
                            kernel_bits,
                            &kdsts,
                        );
                        if m == Ok(Progress::Done) && k == Ok(columen_core::Progress::Done) {
                            for d in dsts {
                                let d = self
                                    .model
                                    .resolve(r, *d, columen_model::Reach::Place)
                                    .unwrap();
                                self.note_made(d);
                            }
                        }
                        self.seen.zero_steps +=
                            u64::from(k == Ok(columen_core::Progress::Preempted));
                        (
                            from_model(m, |p| p == Progress::Done),
                            from_kernel(k, |p| p == columen_core::Progress::Done),
                        )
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
            Op::SetBuffer(t, f) => (
                from_model(self.model.set_buffer(*t, *f), |()| true),
                from_kernel(self.kernel.set_buffer(self.name(*t), self.name(*f)), |()| {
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
            Op::SetFaultEndpoint(t, e, budget) => (
                from_model(self.model.set_fault_endpoint(*t, *e, *budget), |p| {
                    p == Progress::Done
                }),
                from_kernel(
                    self.kernel
                        .set_fault_endpoint(self.name(*t), e.map(|e| self.name(e)), *budget),
                    |p| p == columen_core::Progress::Done,
                ),
            ),
            Op::BindNotification(t, n) => (
                from_model(self.model.bind_notification(*t, *n), |()| true),
                from_kernel(
                    self.kernel
                        .bind_notification(self.name(*t), n.map(|n| self.name(n))),
                    |()| true,
                ),
            ),
            Op::BindSched(t, sc) => (
                from_model(self.model.bind_sched(*t, *sc), |()| true),
                from_kernel(
                    self.kernel.bind_sched(self.name(*t), self.name(*sc)),
                    |()| true,
                ),
            ),
            Op::SetReserve(t, sc) => (
                from_model(self.model.set_reserve(*t, *sc), |()| true),
                from_kernel(
                    self.kernel
                        .set_reserve(self.name(*t), sc.map(|sc| self.name(sc))),
                    |()| true,
                ),
            ),
            Op::SetSecond(control, first, second) => (
                from_model(self.model.set_second(*control, *first, *second), |()| true),
                from_kernel(
                    self.kernel.set_second(
                        self.name(*control),
                        self.name(*first),
                        second.map(|s| self.name(s)),
                    ),
                    |()| true,
                ),
            ),
            Op::SetPriority(t, level, authority) => (
                from_model(self.model.set_priority(*t, *level, *authority), |()| true),
                from_kernel(
                    self.kernel
                        .set_priority(self.name(*t), *level, self.name(*authority)),
                    |()| true,
                ),
            ),
            Op::SetSchedPriority(control, sc, level, most) => (
                from_model(
                    self.model.set_sched_priority(*control, *sc, *level, *most),
                    |()| true,
                ),
                from_kernel(
                    self.kernel.set_sched_priority(
                        self.name(*control),
                        self.name(*sc),
                        *level,
                        *most,
                    ),
                    |()| true,
                ),
            ),
            Op::ReplyAsks(r) => {
                let name = self.name(*r);
                let m = self
                    .model
                    .reply_meeting(*r)
                    .and_then(|met| self.model.reply_lost(*r).map(|lost| (met, lost)));
                let k = self
                    .kernel
                    .reply_meeting(name)
                    .and_then(|met| self.kernel.reply_lost(name).map(|lost| (met, lost)));
                if let (Ok(m), Ok(k)) = (&m, &k) {
                    assert_eq!(m, k, "what {r:?} says of its caller");
                    self.seen.asked += 1;
                    self.seen.asked_there += u64::from(m.0 != 0);
                    self.seen.asked_lost += u64::from(m.1 != 0);
                } else if m.is_err() {
                    self.seen.asked_refused += 1;
                }
                (from_model(m, |_| true), from_kernel(k, |_| true))
            }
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
            Op::Call(t, via, items, into, accept, budget) => {
                let given: Vec<_> = items.iter().map(|(a, g)| (addr(*a), give(*g))).collect();
                let taking: Vec<_> = into.iter().map(|a| addr(*a)).collect();
                (
                    from_model(
                        self.model.call_with(
                            *t,
                            *via,
                            items,
                            (into, *accept),
                            *budget,
                            (columen_model::FOREVER, long),
                        ),
                        |p| p == Progress::Done,
                    ),
                    from_kernel(
                        self.kernel.call_until(
                            self.headers[&t.0],
                            addr(*via),
                            &given,
                            (&taking, accepts(*accept)),
                            *budget,
                            (columen_core::FOREVER, Some(tag)),
                        ),
                        |p| p == columen_core::Progress::Done,
                    ),
                )
            }
            Op::Recv(t, at, by, into, accept, budget) => {
                let taking: Vec<_> = into.iter().map(|a| addr(*a)).collect();
                (
                    from_model(
                        self.model.recv_at(*t, *at, *by, into, *accept, *budget),
                        |p| p == Progress::Done,
                    ),
                    from_kernel(
                        self.kernel.recv(
                            self.headers[&t.0],
                            addr(*at),
                            addr(*by),
                            &taking,
                            accepts(*accept),
                            *budget,
                        ),
                        |p| p == columen_core::Progress::Done,
                    ),
                )
            }
            Op::Reply(r, items) => {
                let given: Vec<_> = items
                    .iter()
                    .map(|(s, g)| (self.name(*s), give(*g)))
                    .collect();
                (
                    from_model(
                        self.model.reply_from(sender.filter(|_| long), *r, items),
                        |a| a == columen_model::Answered::Whole,
                    ),
                    from_kernel(
                        self.kernel.reply(
                            self.name(*r),
                            &given,
                            Some(tag),
                            sender.map(|t| self.headers[&t.0]),
                        ),
                        |a| a == columen_core::Answered::Whole,
                    ),
                )
            }
            Op::SendNow(via, items, budget) => {
                let given: Vec<_> = items
                    .iter()
                    .map(|(s, g)| (self.name(*s), give(*g)))
                    .collect();
                (
                    from_model(
                        self.model
                            .send_from(sender.filter(|_| long), *via, items, *budget),
                        |p| p == Progress::Done,
                    ),
                    from_kernel(
                        self.kernel.send_now(
                            self.name(*via),
                            &given,
                            *budget,
                            (Some(tag), sender.map(|t| self.headers[&t.0])),
                        ),
                        |p| p == columen_core::Progress::Done,
                    ),
                )
            }
            // The answer is whether a thread was woken; who was sent
            // away and what the word holds is compared after.
            Op::Signal(via) => (
                {
                    let how = self.model.signal(*via);
                    self.seen.signal_sent_away +=
                        u64::from(matches!(how, Ok(columen_model::Signalled::SentAway(_))));
                    from_model(how, |how| matches!(how, columen_model::Signalled::Woke(_)))
                },
                from_kernel(self.kernel.signal(self.name(*via)), |how| {
                    matches!(how, columen_core::Signalled::Woke(_))
                }),
            ),
            // A handler is bound to a core's vector: only a world
            // with cores has any.
            Op::IssueHandler { .. }
            | Op::SetNotification(..)
            | Op::Ack(..)
            | Op::WaitUntil(..)
            | Op::CallUntil(..)
            | Op::RecvUntil(..)
            | Op::ReplyRecv(..)
            | Op::SendAt(..)
            | Op::SignalAt(..)
            | Op::Faulted
            | Op::ReadRegisters(..)
            | Op::WriteRegisters(..)
            | Op::ReadFaults(..)
            | Op::Consumed(..)
            | Op::Ask(..)
            | Op::ConfigureBudget(..)
            | Op::Probe(..) => {
                unreachable!("{op:?} in a world without cores")
            }
            // The answer is whether the thread waits now.
            Op::Wait(t, at, block) => (
                if *block {
                    let notified = |w: &World| {
                        let waits =
                            |t: &ObjId| matches!(w.model.wait_of(*t), Some(Wait::Notified { .. }));
                        w.threads().iter().filter(|t| waits(t)).count()
                    };
                    let before = notified(self);
                    let how = self.model.wait_at(*t, *at);
                    // One more waits, and as many as before do: one
                    // was sent away for it.
                    self.seen.wait_took_place += u64::from(
                        how == Ok(columen_model::Waited::Waits) && notified(self) == before,
                    );
                    from_model(how, |how| how == columen_model::Waited::Waits)
                } else {
                    from_model(self.model.poll_at(*t, *at), |_| false)
                },
                from_kernel(
                    self.kernel.wait_on(self.headers[&t.0], addr(*at), *block),
                    |how| how == columen_core::Waited::Waits,
                ),
            ),
        };
        if m == Ok(true) {
            let answering =
                |w: &World, t: ObjId| matches!(w.model.wait_of(t), Some(Wait::Answering { .. }));
            let message = match op {
                Op::Call(t, _, items, ..) if answering(self, *t) => {
                    self.seen.met_by_call += 1;
                    self.seen.carried_by_call += u64::from(!items.is_empty());
                    true
                }
                Op::Recv(t, ..) if self.model.wait_of(*t).is_none() => {
                    self.seen.met_by_recv += 1;
                    self.seen.carried_by_recv +=
                        u64::from(offering.iter().any(|(c, n)| *n > 0 && answering(self, *c)));
                    true
                }
                Op::Reply(_, items) => {
                    self.seen.answered += 1;
                    self.seen.carried_by_answer += u64::from(!items.is_empty());
                    true
                }
                Op::SendNow(_, items, _) => {
                    self.seen.sent += 1;
                    self.seen.carried_by_send += u64::from(!items.is_empty());
                    true
                }
                Op::Signal(_) => {
                    self.seen.signals_woke += 1;
                    false
                }
                Op::Wait(..) | Op::WaitUntil(..) => {
                    self.seen.waits_begun += 1;
                    false
                }
                _ => false,
            };
            if message && device_frames(self) != device_before {
                self.seen.device_in_message += 1;
            }
        }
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
        self.carry(op, &model_before, tag);
        self.compare(&format!("{op:?}"));
        m
    }

    /// The words every thread carries after a step (review finding
    /// C-IPC-2), from who met whom in the model: a caller in a queue
    /// has its own; a receiver that was met has those of the caller
    /// or the sender; a caller that was answered has the answer's; a
    /// thread whose wait was ended in any other way has none, and
    /// neither has a caller once its message is delivered. Any other
    /// thread has what it had. The kernel's thread objects are read
    /// and must say the same.
    /// The message of this step: it says who sent it and which
    /// message it is, so that words that reach anyone else are seen.
    /// Every other one that a thread sends is long where the world has
    /// long messages: its words beyond the registers are written to
    /// the sender's buffer here, as the sender would have, each
    /// saying which message and which word it is.
    fn tag(&mut self, say: [u64; 4], sender: Option<ObjId>) -> (columen_core::Message, bool) {
        self.note_buffers();
        self.messages += 1;
        let n = self.messages;
        let long = self.longs && sender.is_some() && n.is_multiple_of(2);
        let words = if long { 7 + (n * 37) % 234 } else { n % 7 };
        let mut tag = columen_core::Message {
            info: (n & 0xffff) | (words << 16),
            words: [say[0], n, !n, say[1], say[2], say[3]],
        };
        // A trap carries the words its header counts and no more:
        // what the registers hold beyond is not the receiver's to
        // see. The thread sets every register all the same.
        if self.cored.as_deref().is_some_and(|c| c.traps) {
            for word in tag.words.iter_mut().skip(words as usize) {
                *word = 0;
            }
        }
        let frame = sender.and_then(|t| self.model.thread_buffer(t));
        if let (true, Some(frame)) = (long, frame) {
            let base = self.headers[&frame.0].body(self.kernel.mem()).unwrap();
            for i in 0..words - 6 {
                let word = (n << 16) | i;
                columen_core::Mem::store(self.kernel.mem_mut(), base.word(i).unwrap(), word)
                    .unwrap();
                self.shadow.get_mut(&frame.0).unwrap()[i as usize] = word;
            }
        }
        (tag, long)
    }

    /// The frames that are a thread's message buffer now.
    fn buffers(&self) -> HashSet<u16> {
        self.threads()
            .into_iter()
            .filter_map(|t| self.model.thread_buffer(t))
            .map(|f| f.0)
            .collect()
    }

    /// Before a step: what each message buffer holds is read once,
    /// when the frame becomes one, and followed from then on.
    fn note_buffers(&mut self) {
        let now = self.buffers();
        self.shadow.retain(|f, _| now.contains(f));
        self.hinted.retain(|f, _| now.contains(f));
        for f in now {
            if self.shadow.contains_key(&f) {
                continue;
            }
            self.hinted.insert(f, self.model.hinted(ObjId(f)));
            let mem = self.kernel.mem();
            let base = self.headers[&f].body(mem).unwrap();
            let words = (0..512)
                .map(|i| columen_core::Mem::load(mem, base.word(i).unwrap()).unwrap())
                .collect();
            self.shadow.insert(f, words);
        }
    }

    /// A message went from one thread to another: if it is long, so
    /// did its words beyond the registers, buffer to buffer, and no
    /// other word of the receiver's buffer changed.
    fn copy_long(
        &mut self,
        before: &S,
        from: Option<ObjId>,
        to: ObjId,
        tag: columen_core::Message,
    ) {
        let beyond = (((tag.info >> 16) & 0xff) as usize).saturating_sub(6);
        if beyond == 0 {
            return;
        }
        let source = before.thread_buffer(from.unwrap()).unwrap();
        let target = before.thread_buffer(to).unwrap();
        let words = self.shadow[&source.0][..beyond].to_vec();
        self.shadow.get_mut(&target.0).unwrap()[..beyond].copy_from_slice(&words);
        self.seen.long_copied += 1;
        self.seen.long_shared += u64::from(source == target);
    }

    /// After a step: the hint word of a buffer is as many more as the
    /// model counted hints there, and that is the only word the
    /// kernel writes in a buffer for no message.
    fn count_hints(&mut self) {
        // A frame that is no buffer any more is followed no longer:
        // its object may be gone and its place in the model another
        // object's. Should it be a buffer again it is read afresh.
        let now = self.buffers();
        self.shadow.retain(|f, _| now.contains(f));
        self.hinted.retain(|f, _| now.contains(f));
        let mut again = Vec::new();
        for (f, known) in &mut self.hinted {
            let counted = self.model.hinted(ObjId(*f));
            // Fewer than before: another frame under the same name.
            let Some(more) = counted.checked_sub(*known) else {
                again.push(*f);
                continue;
            };
            *known = counted;
            if let Some(words) = self.shadow.get_mut(f) {
                let at = usize::from(columen_abi::buffer::HINT);
                words[at] = words[at].wrapping_add(more);
            }
            self.hints += more;
        }
        for f in again {
            self.shadow.remove(&f);
            self.hinted.remove(&f);
        }
    }

    /// After a step: every message buffer holds what the harness says.
    fn compare_buffers(&self, op: &Op) {
        let mem = self.kernel.mem();
        let now = self.buffers();
        for (f, words) in self.shadow.iter().filter(|(f, _)| now.contains(f)) {
            let base = self.headers[f].body(mem).unwrap();
            for (i, want) in (0u64..).zip(words) {
                let has = columen_core::Mem::load(mem, base.word(i).unwrap()).unwrap();
                assert_eq!(has, *want, "word {i} of buffer frame {f} after {op:?}");
            }
        }
    }

    fn carry(&mut self, op: &Op, before: &S, tag: columen_core::Message) {
        let threads = self.threads();
        let cored = self.cored.is_some();
        let sender = match op {
            Op::Call(c, ..) if !cored => Some(*c),
            _ if cored => self.actor,
            _ => self.sender,
        };
        let mut due = Vec::new();
        let mut next = self.carried.clone();
        next.retain(|t, _| threads.iter().any(|x| x.0 == *t));
        // How a wait ended is the thread's answer; among cores a
        // thread that was put on a core in the same step has taken
        // it already, and the hardware saw which it was.
        let handed: HashMap<u64, bool> = self.cored.as_deref().map_or_else(HashMap::new, |c| {
            c.hw.delivered
                .iter()
                .map(|(at, well, _)| (*at, *well))
                .collect()
        });
        let well = |w: &World, t: ObjId| match w.model.answer(t) {
            Some(r) => r.is_ok(),
            None => w
                .headers
                .get(&t.0)
                .and_then(|h| handed.get(&h.at().raw()))
                .is_some_and(|well| *well),
        };
        // The caller a receive of this step met, if it met one.
        let met = threads.iter().copied().find(|t| {
            matches!(before.wait_of(*t), Some(Wait::Calling { .. }))
                && matches!(self.model.wait_of(*t), Some(Wait::Answering { .. }))
        });
        for t in threads.iter().copied() {
            let (b, a) = (before.wait_of(t), self.model.wait_of(t));
            if b == a {
                continue;
            }
            match (b, a) {
                (_, Some(Wait::Calling { .. })) => {
                    let by = match op {
                        Op::Call(c, ..) if !cored => Some(*c),
                        Op::Call(..) | Op::CallUntil(..) | Op::Faulted => self.actor,
                        _ => None,
                    };
                    assert_eq!(by, Some(t), "{op:?}");
                    next.insert(t.0, tag);
                    self.seen.words_queued += 1;
                }
                (_, Some(Wait::Answering { .. })) => {
                    next.remove(&t.0);
                }
                // A signal ended its receive: what it is to find in
                // its registers is the kernel's mark and no word.
                (Some(Wait::Receiving { also: Some(_), .. }), None)
                    if well(self, t)
                        && !matches!(
                            op,
                            Op::Call(..)
                                | Op::CallUntil(..)
                                | Op::SendNow(..)
                                | Op::SendAt(..)
                                | Op::Faulted
                        ) =>
                {
                    assert!(matches!(op, Op::Signal(..) | Op::SignalAt(..)), "{op:?}");
                    next.insert(t.0, columen_core::Message::NOTIFIED);
                    due.push(t);
                    self.seen.heard_signal += 1;
                    let home = self.model.home_of(t).map(usize::from);
                    self.seen.heard_same_core += u64::from(home.is_some() && home == self.acting);
                }
                (Some(Wait::Receiving { .. }), None) if well(self, t) => {
                    assert!(
                        matches!(
                            op,
                            Op::Call(..)
                                | Op::CallUntil(..)
                                | Op::SendNow(..)
                                | Op::SendAt(..)
                                | Op::Faulted
                        ),
                        "{op:?}"
                    );
                    next.insert(t.0, tag);
                    due.push(t);
                    self.seen.words_met += 1;
                    self.copy_long(before, sender, t, tag);
                }
                (Some(Wait::Answering { .. }), None) if well(self, t) => {
                    assert!(matches!(op, Op::Reply(..) | Op::ReplyRecv(..)), "{op:?}");
                    next.insert(t.0, tag);
                    due.push(t);
                    self.seen.words_answered += 1;
                    let had = self.seen.long_copied;
                    self.copy_long(before, sender, t, tag);
                    self.seen.long_answered += self.seen.long_copied - had;
                }
                (Some(was), None) => {
                    if next.remove(&t.0).is_some() {
                        self.seen.words_gone += 1;
                    }
                    // An answer to a fault report brings the thread
                    // no word: a long one leaves its buffer as it
                    // was, which the comparison of the buffers sees.
                    let beyond = ((tag.info >> 16) & 0xff) > 6;
                    let own = sender.and_then(|s| before.thread_buffer(s));
                    let other = before.thread_buffer(t).is_some_and(|b| Some(b) != own);
                    if matches!(was, Wait::Answering { fault: true, .. })
                        && matches!(op, Op::Reply(..) | Op::ReplyRecv(..))
                        && beyond
                        && other
                    {
                        LONG_TO_FAULT.set(LONG_TO_FAULT.get() + 1);
                    }
                }
                // It began to wait for something that brings words
                // or none: what it has stays until then.
                (_, Some(_)) | (None, None) => {}
            }
        }
        let receiver = match op {
            Op::Recv(t, ..) if !cored => Some(*t),
            Op::Recv(..) | Op::RecvUntil(..) | Op::ReplyRecv(..) => self.actor,
            _ => None,
        };
        if let (Some(t), Some(caller)) = (receiver.as_ref(), met) {
            if self.model.wait_of(*t).is_none() {
                let words = self.carried.get(&caller.0).copied();
                assert!(words.is_some(), "a queued caller without words: {op:?}");
                match words {
                    Some(words) => next.insert(t.0, words),
                    None => next.remove(&t.0),
                };
                due.push(*t);
                self.seen.words_met += 1;
                if let Some(words) = words {
                    let had = self.seen.long_copied;
                    self.copy_long(before, Some(caller), *t, words);
                    self.seen.long_from_queue += self.seen.long_copied - had;
                }
            }
        }
        // A receive that found bits at the notification its thread
        // is bound to was answered at once, the same way.
        if let (Some(t), None) = (receiver, met) {
            let taken = self
                .headers
                .keys()
                .any(|id| before.bits_of(ObjId(*id)) != 0 && self.model.bits_of(ObjId(*id)) == 0);
            let stood = before.wait_of(t).is_none() && self.model.wait_of(t).is_none();
            if taken && stood {
                next.insert(t.0, columen_core::Message::NOTIFIED);
                due.push(t);
                self.seen.heard_at_once += 1;
            }
        }
        // After such an answer a caller that waits has its turn,
        // whatever bits are there by then.
        if let (Some(t), Some(_)) = (receiver, met) {
            if before.heard_last(t) && before.wait_of(t).is_none() {
                self.seen.heard_in_turn += u64::from(before.bound_bits(t) != 0);
            }
        }
        self.carried = next;
        self.count_hints();
        self.compare_buffers(op);
        if cored {
            // Among cores a thread has its words in its registers
            // when its core takes it: the hardware is told what to
            // expect there, and of no thread that is gone.
            let alive: HashSet<u64> = threads
                .iter()
                .filter_map(|t| Some(self.headers.get(&t.0)?.at().raw()))
                .collect();
            let owed: Vec<_> = due
                .iter()
                .filter_map(|t| Some((self.headers[&t.0].at().raw(), self.carried.remove(&t.0)?)))
                .collect();
            let hw = &mut self.cored.as_deref_mut().unwrap().hw;
            hw.due.retain(|at, _| alive.contains(at));
            hw.due.extend(owed);
            return;
        }
        for t in threads {
            let has = self.headers[&t.0].message(self.kernel.mem()).unwrap();
            assert_eq!(
                has,
                self.carried.get(&t.0).copied(),
                "the words thread {} carries after {op:?}",
                t.0
            );
        }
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

    /// Every word of the kernel's memory that has in its address bits
    /// where the header of an object that is gone was, is at a place
    /// that keeps the object's birth stamp beside the name and
    /// compares it at each use ([`STAMPED`]; kernel spec §3.4b). All
    /// other links are cut when their object goes. So a link added
    /// later that is neither fails here (review finding C-MM-2).
    ///
    /// Left out: what is no link (the bodies of frames and of untyped
    /// objects, and a thread's saved registers), and the entries of
    /// page tables, which name bodies and which the machine's side of
    /// this harness walks. A place whose name leads to an object made
    /// since at the same address was looked at before that was made.
    fn names_of_the_dead(&self, after: &str) {
        let mem = self.kernel.mem();
        let live: HashSet<u64> = self.headers.values().map(|h| h.at().raw()).collect();
        let look = |place: &'static str, n: u64, at: Phys| {
            let named = mem.load(at).unwrap() & ((1 << 52) - 1);
            if live.contains(&named) || !self.old_headers.contains(&named) {
                return;
            }
            assert!(
                STAMPED.contains(&(place, n)),
                "word {n} of a {place} names an object that is gone after {after}"
            );
            NAMED_DEAD.with_borrow_mut(|seen| *seen.entry((place, n)).or_default() += 1);
        };
        for (id, h) in &self.headers {
            let kind = self.model.obj_view(ObjId(*id)).unwrap().kind.unwrap();
            let (header, place, slots) = match kind {
                Kind::PageTable => ("PageTable header", "", 0),
                Kind::Frame | Kind::Untyped => ("header", "", 0),
                Kind::CNode => ("header", "CNode", u64::MAX),
                Kind::Thread => ("header", "Thread", 6),
                Kind::IrqHandler => ("header", "IrqHandler", 2),
                Kind::AddressSpace => ("header", "AddressSpace", 0),
                Kind::Reply => ("header", "Reply", 0),
                _ => ("header", "other object", 0),
            };
            for n in 0..HEADER_WORDS {
                look(header, n, h.at().word(n).unwrap());
            }
            let body = h.body(mem).unwrap();
            if body == h.at() || place.is_empty() {
                continue;
            }
            let words = match kind {
                // Up to the words its registers are saved in.
                Kind::Thread => columen_core::THREAD_REGISTERS / 8,
                _ => 1 << (h.bits(mem).unwrap() - 3),
            };
            for n in 0..words {
                let at = body.word(n).unwrap();
                if n / 16 < slots {
                    look("slot", n % 16, at);
                } else {
                    look(place, n, at);
                }
            }
        }
        if self.cored.is_some() {
            let each = CORE_WORDS / CORES as u64;
            for n in 0..CORE_WORDS {
                let at = Phys::new(CORE_BASE).unwrap().word(n).unwrap();
                look("core's block", n % each, at);
            }
        }
    }

    fn words_are_zero(&self, from: Phys, words: u64) -> bool {
        (0..words).all(|n| self.kernel.mem().load(from.word(n).unwrap()).unwrap() == 0)
    }

    /// After any step, also one that carries no message: the hint
    /// word of every buffer the harness follows.
    fn compare_hints(&mut self, after: &str) {
        self.count_hints();
        let mem = self.kernel.mem();
        let now = self.buffers();
        let at = columen_abi::buffer::HINT;
        for (f, words) in self.shadow.iter().filter(|(f, _)| now.contains(f)) {
            let base = self.headers[f].body(mem).unwrap();
            let has = columen_core::Mem::load(mem, base.word(u64::from(at)).unwrap()).unwrap();
            assert_eq!(
                has,
                words[usize::from(at)],
                "the hint word of frame {f} after {after}"
            );
        }
    }

    /// The kernel's memory against the model's state.
    /// The checking build's own look at its state (core spec §4w)
    /// finds nothing, and as many objects as the model has. The
    /// counts that take a walk each are done for one object at a time.
    fn sweep(&mut self, after: &str) {
        let boot = self.boot_headers.iter().copied();
        let swept = match self.kernel.sweep(boot, Count::One(self.sweeps)) {
            Ok(swept) => swept,
            Err(broken) => {
                self.dump();
                panic!("the sweep found {broken:x?} after {after}");
            }
        };
        self.sweeps = (self.sweeps + 1) % swept.objects.max(1);
        let objects = (0..OBJS as u16)
            .map(|id| self.model.obj_view(ObjId(id)).unwrap())
            // A frame of device memory has no header in the kernel.
            .filter(|o| o.kind.is_some_and(|k| !o.device || k == Kind::Untyped))
            .count();
        assert_eq!(swept.objects as usize, objects, "objects after {after}");
        if DAMAGE.with_borrow(Option::is_some) {
            self.damage();
        }
    }

    /// Change one bit of one word of the kernel's state, have it swept,
    /// and put the word back: what the sweep is worth is what it
    /// notices.
    fn damage(&mut self) {
        let mut damage = DAMAGE.take().unwrap();
        let rng = &mut damage.rng;
        let mem = self.kernel.mem();
        // The map still has the objects that ended in this very step.
        let mut headers: Vec<Header> = self.headers.values().copied().collect();
        headers.retain(|h| h.kind(mem).is_ok());
        headers.sort_by_key(|h| h.at().raw());
        let (what, base, word) = if self.cored.is_some() && rng.chance(25) {
            let block = CORE_BASE + 8 * CORE_BLOCK * rng.below(CORES) as u64;
            ("core", block, rng.below(CORE_BLOCK as usize) as u64)
        } else {
            let Some(h) = rng.pick(&headers) else {
                DAMAGE.set(Some(damage));
                return;
            };
            let kind = h.kind(mem).unwrap();
            let body = h.body(mem).unwrap().raw();
            // The words of the body the kernel keeps something in.
            let (words, slots) = match kind {
                ObjectType::Thread => (140, true),
                ObjectType::SchedContext => (16, false),
                ObjectType::Endpoint => (19, true),
                ObjectType::Reply => (7, false),
                ObjectType::Notification => (2, false),
                ObjectType::AddressSpace => (3, false),
                ObjectType::IrqHandler => (3 * SLOT_WORDS as usize + 1, true),
                ObjectType::CNode => (SLOT_WORDS as usize * CN, true),
                ObjectType::PageTable => (1024, false),
                _ => (0, false),
            };
            let n = rng.below(words + 8) as u64;
            if n < 8 {
                (header_name(kind), h.at().raw(), n)
            } else if slots && (n - 8) / SLOT_WORDS < u64::from(h.slots(mem).unwrap()) {
                let slot = body + (n - 8) / SLOT_WORDS * SLOT_BYTES;
                let full = mem.load(Phys::new(slot).unwrap()).unwrap() != 0;
                let what = if full { "slot" } else { "empty slot" };
                (what, slot, (n - 8) % SLOT_WORDS)
            } else {
                (body_name(kind), body, n - 8)
            }
        };
        let at = Phys::new(base + 8 * word).unwrap();
        let was = mem.load(at).unwrap();
        // Mostly a bit that is set or one low in the word; the word's
        // end now and then.
        let bit = match rng.below(4) {
            0 if was != 0 => 63 - was.leading_zeros(),
            1 if was != 0 => was.trailing_zeros(),
            2 => rng.below(64) as u32,
            _ => rng.below(6) as u32,
        };
        let changed = was ^ (1 << bit);
        self.kernel.mem_mut().store(at, changed).unwrap();
        // Half of what a check covers, with the check made to go with
        // the change: then only the rest of the state tells.
        let is_slot = what == "slot";
        let check = (is_slot || what.ends_with("header")).then(|| {
            let last = if is_slot { SLOT_WORDS } else { 8 } - 1;
            Phys::new(base + 8 * last).unwrap()
        });
        let told = check.map(|c| self.kernel.mem().load(c).unwrap());
        let forged = check.is_some_and(|c| c != at) && damage.rng.chance(50);
        if forged {
            let base = Phys::new(base).unwrap();
            self.kernel.recheck(base, is_slot).unwrap();
        }
        let boot = self.boot_headers.iter().copied();
        let found = self.kernel.sweep(boot, Count::All);
        if let (Some(c), Some(told)) = (check, told) {
            self.kernel.mem_mut().store(c, told).unwrap();
        }
        self.kernel.mem_mut().store(at, was).unwrap();
        // The entries of a page table are all alike, but for the half
        // that is the kernel's own.
        let (what, word) = match (what, word / 256) {
            ("table", 0) => ("table entry", 0),
            ("table", 1) => ("table entry, upper half", 0),
            ("table", 2) => ("table below", 0),
            ("table", _) => ("table below, upper half", 0),
            _ => (what, word),
        };
        let tally = damage.seen.entry((what, word)).or_insert((0, 0, 0));
        match found {
            Ok(_) => {
                tally.1 += 1;
                tally.2 |= 1 << bit;
            }
            Err(broken) => {
                tally.0 += 1;
                *damage
                    .rules
                    .entry(format!("{:?}", broken.rule))
                    .or_insert(0) += 1;
            }
        }
        DAMAGE.set(Some(damage));
    }

    fn compare(&mut self, after: &str) {
        self.compare_hints(after);
        self.sweep(after);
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
        // The device untyped objects one of whose frames a record names.
        let mut device_held: HashSet<u16> = HashSet::new();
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
                // Without a capability only while a record names it.
                assert!((o.caps > 0 || o.held > 0) && !o.sealed);
                if o.held > 0 {
                    device_held.insert(parent);
                }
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
                Kind::ExecGrant
                    | Kind::IommuControl
                    | Kind::SchedControl
                    | Kind::Device
                    | Kind::IrqControl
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
            // Held by a record or not: the kernel counts one hold for
            // each record, the model one for each naming. A frame of
            // device memory is held through its untyped object.
            if !o.device {
                assert_eq!(h.holds(mem).unwrap() > 0, o.held > 0, "held: {ctx}");
            }
            if !o.device {
                assert_eq!(h.children(mem).unwrap(), o.children, "children: {ctx}");
            }
            assert_eq!(h.is_dying(mem).unwrap(), o.dying, "dying: {ctx}");
            assert_eq!(h.is_parked(mem).unwrap(), o.parked, "parked: {ctx}");
            assert_eq!(h.is_zeroed(mem).unwrap(), o.zeroed, "zeroed: {ctx}");
            assert_eq!(h.is_device(mem).unwrap(), o.device, "device: {ctx}");
            // What only one kind has is a fault to ask of another, and
            // nothing but a thread waits.
            if kind != Kind::Endpoint {
                assert!(h.queue(mem, KEYS).is_err(), "{ctx}");
            }
            if kind != Kind::Reply {
                assert!(h.held(mem, KEYS).is_err(), "{ctx}");
            }
            if kind != Kind::Notification {
                assert!(h.signalled(mem).is_err(), "{ctx}");
                assert!(h.waiter(mem, KEYS).is_err(), "{ctx}");
            }
            if kind != Kind::Thread {
                assert_eq!(h.wait(mem, KEYS).unwrap(), None, "{ctx}");
            }
            if kind == Kind::Frame {
                assert_eq!(h.is_sealed(mem).unwrap(), o.sealed, "sealed: {ctx}");
                assert_eq!(
                    h.is_published(mem).unwrap(),
                    o.published,
                    "published: {ctx}"
                );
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
                    // What is clean: the same in both, and zero in
                    // the kernel's memory, every word of it. Device
                    // memory has none.
                    let clean = h.clean(mem).unwrap();
                    if o.device {
                        assert_eq!((o.clean, clean), (0, o.watermark), "clean: {ctx}");
                    } else {
                        assert_eq!(clean, o.clean, "clean: {ctx}");
                        let body = h.body(mem).unwrap();
                        for word in o.watermark / 8..clean / 8 {
                            let at = body.word(word).unwrap();
                            assert_eq!(
                                columen_core::Mem::load(mem, at),
                                Ok(0),
                                "word {word} of the clean memory: {ctx}"
                            );
                        }
                        self.seen.clean_words += (clean - o.watermark) / 8;
                        // Nothing takes clean memory back but the
                        // object's own reset, which takes all of it,
                        // and new headers, which take what they cover.
                        let was = self.cleans.insert(h.at().raw(), (o.watermark, clean));
                        if let Some((mark, had)) = was.filter(|(_, had)| clean < *had) {
                            let floor = (1u64 << o.bits) - o.headers;
                            if clean == floor && o.watermark > 0 {
                                self.seen.clean_to_headers += 1;
                            } else {
                                assert_eq!((o.watermark, clean), (0, 0), "clean fell: {ctx}");
                                self.seen.clean_lost += u64::from(had > mark);
                            }
                        }
                    }
                    assert_eq!(h.header_bytes(mem).unwrap(), o.headers, "headers: {ctx}");
                    assert!(o.zombie_slot.is_none() && o.head.is_none() && o.husk.is_none());
                    if o.caps == 0 && o.children > 0 {
                        self.seen.capless_memory += 1;
                    }
                }
                Kind::CNode | Kind::Thread | Kind::Endpoint => {
                    let slots = match kind {
                        Kind::CNode => CN + 1,
                        Kind::Thread => 6,
                        _ => 1,
                    };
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
                    if kind == Kind::Endpoint {
                        let (receivers, threads) = self.compare_queue(ObjId(id), h, &ctx);
                        // Callers and receivers never wait together,
                        // so a queue that held one kind and holds the
                        // other was empty in between: no thread is in
                        // both.
                        if let Some((born, were, old)) = self.queues.get(&id) {
                            if *born == o.born && *were != receivers && !threads.is_empty() {
                                assert!(
                                    old.iter().all(|t| !threads.contains(t)),
                                    "the queue changed kind with a thread in it: {ctx}"
                                );
                                self.seen.queue_turns += 1;
                            }
                        }
                        if threads.is_empty() {
                            self.queues.remove(&id);
                        } else {
                            self.queues.insert(id, (o.born, receivers, threads));
                        }
                        if o.dying {
                            self.seen.endpoint_zombies += 1;
                        }
                        if o.zombie_slot.is_some_and(|z| z.index == S::PARK_INDEX) {
                            self.seen.endpoints_set_aside += 1;
                        }
                    }
                    if kind == Kind::Thread {
                        let (wait, answer) = self.compare_wait(ObjId(id), h, &ctx);
                        match wait {
                            Some(Waiting::Calling(_)) => self.seen.callers_queued += 1,
                            Some(Waiting::Receiving(..)) => self.seen.receivers_queued += 1,
                            Some(Waiting::Answering(_)) => self.seen.held_for_answer += 1,
                            Some(Waiting::Notified(_)) => self.seen.notified += 1,
                            None => {}
                        }
                        match answer {
                            Some(Err("Cancelled")) => self.seen.cancelled += 1,
                            Some(Err("PeerGone")) => self.seen.peer_gone += 1,
                            Some(Err(_)) => self.seen.sent_away += 1,
                            _ => {}
                        }
                        let [ready, revokes, zombie, husk, sole] =
                            self.compare_thread(ObjId(id), h, &ctx);
                        self.seen.threads_ready += ready;
                        self.seen.thread_revokes += revokes;
                        self.seen.thread_zombies += zombie;
                        self.seen.thread_husks += husk;
                        self.seen.sole_roots += sole;
                        if let Some(e) = self.model.fault_endpoint(ObjId(id)) {
                            let last = self.model.caps_to(e) == 1 && self.model.waiters(e) > 0;
                            self.seen.sole_endpoints[usize::from(o.dying)] += u64::from(last);
                        }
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
                Kind::Frame
                | Kind::ExecGrant
                | Kind::IommuControl
                | Kind::SchedControl
                | Kind::IrqControl => {}
                Kind::IrqHandler => {
                    assert_eq!(h.slots(mem).unwrap(), 3, "{ctx}");
                    self.compare_slots(ObjId(id), h, kind, &ctx);
                    let bound = self.model.irq_of(ObjId(id));
                    assert_eq!(
                        h.irq(mem)
                            .unwrap()
                            .map(|i| (i.group, i.index, i.count, i.core, i.vector)),
                        bound.map(|i| (i.group, i.index, i.count, i.core, i.vector)),
                        "bound to: {ctx}"
                    );
                    let state = h.irq_state(mem).unwrap();
                    assert_eq!(
                        Some((state.pending, state.arrivals, state.stormed)),
                        self.model.irq_state(ObjId(id)),
                        "arrivals: {ctx}"
                    );
                }
                Kind::Device => {
                    assert_eq!(
                        h.attached(mem, KEYS).unwrap(),
                        self.model
                            .attached_to(ObjId(id))
                            .map(|d| self.headers[&d.0]),
                        "domain: {ctx}"
                    );
                }
                Kind::Reply => {
                    assert_eq!(
                        h.held(mem, KEYS).unwrap(),
                        self.model.held_by(ObjId(id)).map(|t| self.headers[&t.0]),
                        "holds: {ctx}"
                    );
                    let lent = self.model.lent_through(ObjId(id));
                    assert_eq!(
                        h.lent(mem, KEYS).unwrap(),
                        lent.map(|(sched, _)| self.headers[&sched.0]),
                        "lent through: {ctx}"
                    );
                    assert_eq!(
                        h.lent_outer(mem, KEYS).unwrap(),
                        lent.and_then(|(_, outer)| outer)
                            .map(|r| self.headers[&r.0]),
                        "lent before: {ctx}"
                    );
                    // Who took the caller it holds: a thread that
                    // may be gone by now, and is named all the same.
                    let has = h.taker(mem).unwrap().map(|(at, _)| at);
                    let taker = self.model.taker_of(ObjId(id));
                    assert_eq!(has.is_some(), taker.is_some(), "taken: {ctx}");
                    if let Some(t) = taker.and_then(|t| self.headers.get(&t.0)) {
                        let named = self.model.obj_view(taker.unwrap()).unwrap();
                        if named.kind == Some(Kind::Thread) {
                            assert_eq!(has, Some(t.at().raw()), "taken by: {ctx}");
                        }
                    }
                    // Its meetings and its answers.
                    assert_eq!(
                        (h.counted(mem, false).ok(), h.counted(mem, true).ok()),
                        match self.model.met_of(ObjId(id)) {
                            Some((met, answered)) => (Some(met), Some(answered)),
                            None => (None, None),
                        },
                        "meetings: {ctx}"
                    );
                }
                Kind::Notification => {
                    let bits = self.model.bits_of(ObjId(id));
                    assert_eq!(h.signalled(mem).unwrap(), bits, "bits: {ctx}");
                    assert_eq!(
                        h.waiter(mem, KEYS).unwrap(),
                        self.model.waiter_of(ObjId(id)).map(|t| self.headers[&t.0]),
                        "waiter: {ctx}"
                    );
                    // A thread waits only at an empty word, and
                    // names the notification back.
                    if let Some(waiter) = h.waiter(mem, KEYS).unwrap() {
                        assert_eq!(bits, 0, "a waiter at a word with bits: {ctx}");
                        let names = match waiter.wait(mem, KEYS).unwrap() {
                            Some(Waiting::Notified(n)) => Some(n),
                            Some(Waiting::Receiving(..)) => waiter.listens(mem, KEYS).unwrap(),
                            _ => None,
                        };
                        assert_eq!(names, Some(h), "the waiter names another: {ctx}");
                    }
                    self.seen.bits_kept += u64::from(bits != 0);
                    self.seen.badge_kept += u64::from(bits >> 63 != 0);
                }
                Kind::SchedContext => {
                    assert_eq!(
                        h.sched(mem, KEYS).unwrap(),
                        o.sched.map(|t| self.headers[&t.0]),
                        "thread: {ctx}"
                    );
                    assert_eq!(h.has_time(mem).unwrap(), o.budget, "time: {ctx}");
                    // Whether it is lent, how deep, and through
                    // which Reply object it came to its thread.
                    let lent = self.model.lent_of(ObjId(id));
                    assert_eq!(
                        self.kernel.lent_of(h).unwrap(),
                        lent.map(|(depth, reply)| (u64::from(depth), self.headers[&reply.0])),
                        "lent: {ctx}"
                    );
                    if lent.is_none() {
                        assert_eq!(h.lent_depth(mem).unwrap(), 0, "depth: {ctx}");
                    }
                    // The thread it is the reserve of.
                    let of = (0..OBJS as u16)
                        .find(|t| self.model.reserve_of(ObjId(*t)) == Some(ObjId(id)));
                    assert_eq!(
                        self.kernel.reserve_of(h).unwrap(),
                        of.map(|t| self.headers[&t]),
                        "reserve of: {ctx}"
                    );
                    // The other of its pair, and which of the two is
                    // what.
                    let pair = self.model.second_of(ObjId(id));
                    assert_eq!(
                        self.kernel.second_of(h).unwrap(),
                        pair.map(|(s, first, current)| (self.headers[&s.0], first, current)),
                        "second: {ctx}"
                    );
                    if let Some((_, first, true)) = pair {
                        pairs_seen(usize::from(!first));
                        if self.model.filled_at(ObjId(id)).is_some() {
                            pairs_seen(2);
                        }
                        if let Some((depth, _)) = lent {
                            pairs_seen(if depth > 1 { 4 } else { 3 });
                        }
                    }
                    self.seen.lent += u64::from(lent.is_some());
                    self.seen.lent_deep += u64::from(lent.is_some_and(|(depth, _)| depth > 1));
                    self.seen.lent_unheld += u64::from(lent.is_some() && o.sched.is_none());
                    let reserved = o
                        .sched
                        .is_some_and(|t| self.model.reserve_of(t) == Some(ObjId(id)));
                    self.seen.reserve_on += u64::from(reserved);
                    // Lent to a thread whose registers another core
                    // still has: this core waits for them.
                    if let (Some(_), Some(holder), Some(c)) = (lent, o.sched, self.cored.as_deref())
                    {
                        let home = self.model.home_of(holder).map(usize::from);
                        let away = (0..CORES)
                            .any(|k| Some(k) != home && c.joined.registers(k) == Some(holder));
                        self.seen.lent_away += u64::from(away);
                        // The time was moved and its holder is only
                        // queued on the new core: the lender's
                        // deadline is still on the old one, and
                        // follows when the holder is next taken.
                        let lender = lent.and_then(|(_, reply)| self.model.held_by(reply));
                        let timed = lender.and_then(|l| self.model.timer_core(l));
                        let queued = (0..CORES).all(|k| c.joined.registers(k) != Some(holder))
                            && self.model.can_run(holder);
                        let behind = queued && timed.is_some() && timed.map(usize::from) != home;
                        self.seen.lent_behind += u64::from(behind);
                    }
                    assert_eq!(
                        Some(self.kernel.priority_of(h).unwrap()),
                        self.model.priority_of(ObjId(id)),
                        "the level and most it gives: {ctx}"
                    );
                    // Its budget and period, what is left of the
                    // budget, and until when it is out of time.
                    let id = ObjId(id);
                    assert_eq!(
                        self.kernel.slice_of(h).unwrap(),
                        self.model.slice_of(id),
                        "budget and period: {ctx}"
                    );
                    assert_eq!(
                        self.kernel.left_of(h).unwrap(),
                        self.model.left_of(id),
                        "left of the budget: {ctx}"
                    );
                    assert_eq!(
                        self.kernel.period_of(h).unwrap(),
                        self.model.period_of(id),
                        "period: {ctx}"
                    );
                    assert_eq!(
                        Some(self.kernel.ran_on(h).unwrap()),
                        self.model.ran_on(id),
                        "run on it, and emptied: {ctx}"
                    );
                    let owes = self.model.owes(id);
                    assert_eq!(self.kernel.owes(h).unwrap(), owes, "owed: {ctx}");
                    let on = self.kernel.forgiven_on(h).unwrap();
                    assert_eq!(Some(on), self.model.forgiven_on(id), "on it: {ctx}");
                    if self.cored.is_some() {
                        let gone = |core| self.kernel.forgiven(core).unwrap();
                        let gone = (0..CORES as u32).map(gone).sum::<u64>();
                        assert_eq!(gone, self.model.forgiven(), "forgiven: {ctx}");
                        FORGIVEN.set(FORGIVEN.get().max(gone));
                    }
                    if let (Some(owes @ 1..), Some((budget, _))) = (owes, self.model.slice_of(id)) {
                        let (some, more, passed) = OWED.get();
                        let whole = u64::from(owes >= budget);
                        OWED.set((some + 1 - whole, more + whole, passed));
                    }
                    assert_eq!(
                        self.kernel.filled_at(h).unwrap(),
                        self.model.filled_at(id),
                        "out of time until: {ctx}"
                    );
                    if o.sched.is_some() {
                        self.seen.sched_bound += 1;
                    }
                }
                Kind::AddressSpace | Kind::DmaDomain => {
                    assert_eq!(
                        h.devices(mem).unwrap(),
                        self.model.devices_of(ObjId(id)).unwrap_or(0),
                        "devices: {ctx}"
                    );
                    assert_eq!(
                        h.top(mem, KEYS).unwrap(),
                        self.model.table_of(ObjId(id)).map(|t| self.headers[&t.0]),
                        "top table: {ctx}"
                    );
                    // The page of trap stubs: registered exactly when
                    // the model says so, and as it was registered.
                    let page = h.trap_page(mem).unwrap();
                    assert_eq!(page.is_some(), o.trap.is_some(), "trap page: {ctx}");
                    assert_eq!(
                        page,
                        self.traps.get(&(id, o.born)).copied(),
                        "trap page changed: {ctx}"
                    );
                    if let (Some(page), Some((stubs, born, dispatch))) = (page, o.trap) {
                        assert_eq!(page.dispatch.is_some(), dispatch, "dispatch: {ctx}");
                        // Nothing else lies over its address: every
                        // mapping the walk from this space reaches
                        // there is the page itself, to be run.
                        for (slot, frame, m) in self.mappings() {
                            let Some((space, indexes)) = self.path(m.table) else {
                                continue;
                            };
                            if space != ObjId(id) || m.dma {
                                continue;
                            }
                            let record = self.slot_at(slot).mapping(mem).unwrap().unwrap();
                            let at = indexes
                                .iter()
                                .chain([&record.index])
                                .enumerate()
                                .fold(0, |v, (n, x)| v | (x << (39 - 9 * n)));
                            let size = 1u64 << self.model.obj_view(frame).unwrap().bits;
                            let over = at < page.address + columen_core::TrapPage::BYTES
                                && page.address < at + size;
                            let itself = frame == stubs
                                && self.model.obj_view(frame).unwrap().born == born
                                && m.access == Access::Exec;
                            assert!(!over || itself, "{slot:?} lies over the trap page: {ctx}");
                            self.seen.trap_page_mapped += u64::from(over);
                        }
                    }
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
                    // The kernel's half (review finding C-H-1): there,
                    // whole, exactly while the model says so; and a
                    // table without it that holds nothing has nothing
                    // in its upper half either.
                    let half = self.model.obj_view(me).unwrap().kernel_half;
                    let empty = h.entries(mem).unwrap() == 0 && tables == 0;
                    if half || empty {
                        assert_eq!(h.has_kernel_half(mem).unwrap(), half, "half: {ctx}");
                        for i in 0..KERNEL_HALF_WORDS {
                            assert_eq!(
                                h.entry(mem, 256 + i).unwrap(),
                                if half { kernel_entry(i) } else { 0 },
                                "kernel entry {i}: {ctx}"
                            );
                        }
                    }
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
                    // A table with no capability is here only because a
                    // record holds it: what it says no longer matters,
                    // only that its memory is not used again.
                    let dead = o.caps == 0;
                    assert!(dead || want.len() == tables as usize, "{ctx}");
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
                    if half {
                        for i in 0..KERNEL_HALF_WORDS {
                            let old = want.insert(256 + i, (kernel_entry(i), u64::from(i == 0)));
                            assert!(old.is_none(), "over the kernel's half: {ctx}");
                        }
                    }
                    for i in (0..columen_core::TABLE_ENTRIES).filter(|_| !dead) {
                        assert_eq!(
                            (h.entry(mem, i).unwrap(), h.below(mem, i).unwrap()),
                            want.get(&i).copied().unwrap_or((0, 0)),
                            "entry {i}: {ctx}"
                        );
                    }
                }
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
            let held = device_held.contains(&id);
            assert_eq!(h.holds(mem).unwrap() > 0, held, "held: device memory {id}");
            assert_eq!(
                o.children == 0,
                caps == 0 && !held,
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
        // What the IOMMU may remember of a group's entry leads only
        // to a domain and a top table that are still there: live, or
        // kept for a record the IOMMU has yet to answer.
        if let Some(cored) = self.cored.as_deref_mut() {
            let mut kept = 0;
            for (group, entry) in cored.hw.entries.iter().enumerate() {
                let Some((domain, top)) = entry else { continue };
                for (at, kind) in [(domain, Kind::DmaDomain), (top, Kind::PageTable)] {
                    let found = self.headers.iter().find_map(|(id, h)| {
                        let o = self.model.obj_view(ObjId(*id)).unwrap();
                        (h.at().raw() == *at && o.kind == Some(kind)).then_some(o.caps)
                    });
                    assert!(
                        found.is_some(),
                        "group {group}: the IOMMU's entry leads to {at:#x}, no {kind:?}, after {after}"
                    );
                    kept += u64::from(found == Some(0));
                }
            }
            cored.seen.entry_kept += kept;
            // What the IOMMU remembers of each group, with or
            // without its Device object, is the same domain in the
            // model and in the machine (review finding C-H5-12).
            for (group, entry) in cored.hw.entries.iter().enumerate() {
                let model = cored.joined.group_remembers(group as u16).map(|d| {
                    self.headers
                        .get(&d.0)
                        .map(|h| h.at().raw())
                        .unwrap_or_else(|| panic!("group {group} remembered behind {d:?}"))
                });
                assert_eq!(
                    model,
                    entry.map(|e| e.0),
                    "what the IOMMU remembers of group {group}"
                );
            }
        }
        self.names_of_the_dead(after);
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
        assert_eq!(
            self.kernel.deadline_of(h).unwrap(),
            self.model.deadline_of(id),
            "the deadline of its wait: {ctx}"
        );
        assert_eq!(
            self.kernel.timer_core(h).ok(),
            self.model.timer_core(id).map(u32::from),
            "the core its deadline is on: {ctx}"
        );
        let reserve = self.model.reserve_of(id);
        assert_eq!(
            self.kernel.reserve_of(h).unwrap(),
            reserve.map(|r| self.headers[&r.0]),
            "its reserve: {ctx}"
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

    /// An endpoint's queue: the threads the model has waiting there,
    /// the highest level first and of one level the longest, are the
    /// kernel's tree from its least to its greatest, each named by
    /// the one it hangs from. Returns whether they are receivers, and
    /// which they are.
    fn compare_queue(&self, id: ObjId, h: Header, ctx: &str) -> (bool, Vec<u16>) {
        let mem = self.kernel.mem();
        let born = self.model.obj_view(id).unwrap().born;
        let place = |t, since| (Reverse(self.model.priority_of(t).unwrap().0), since);
        let mut waiting: Vec<((Reverse<u8>, u64), u16, bool)> = self
            .threads()
            .into_iter()
            .filter_map(|t| match self.model.wait_of(t) {
                Some(Wait::Calling { ep, since, .. }) if ep == (id, born) => {
                    Some((place(t, since), t.0, false))
                }
                Some(Wait::Receiving { ep, since, .. }) if ep == (id, born) => {
                    Some((place(t, since), t.0, true))
                }
                _ => None,
            })
            .collect();
        waiting.sort_unstable();
        assert_eq!(self.model.waiters(id), waiting.len(), "{ctx}");
        let ends = h.queue(mem, KEYS).unwrap();
        let mut listed = Vec::new();
        // Those whose right side is to be gone through yet.
        let mut open = Vec::new();
        let mut at = ends.map(|(_, root, _)| (root, None));
        loop {
            while let Some((t, above)) = at {
                assert!(open.len() < OBJS, "the queue goes round: {ctx}");
                assert_eq!(self.kernel.above_in_line(t), Ok(above), "up: {ctx}");
                open.push(t);
                at = t
                    .queued_beside(mem, KEYS, false)
                    .unwrap()
                    .map(|n| (n, Some(t)));
            }
            let Some(t) = open.pop() else { break };
            assert!(listed.len() < OBJS, "the queue goes round: {ctx}");
            listed.push(t);
            at = t
                .queued_beside(mem, KEYS, true)
                .unwrap()
                .map(|n| (n, Some(t)));
        }
        let want: Vec<Header> = waiting.iter().map(|(_, t, _)| self.headers[t]).collect();
        assert_eq!(listed, want, "queue: {ctx}");
        assert_eq!(
            ends.map(|(first, _, _)| first),
            want.first().copied(),
            "{ctx}"
        );
        let receivers = ends.is_some_and(|(_, _, r)| r);
        assert!(
            waiting.iter().all(|(_, _, r)| *r == receivers),
            "callers and receivers in one queue: {ctx}"
        );
        assert_eq!(
            self.kernel.first_waiter(h).unwrap(),
            want.first().map(|t| (*t, receivers)),
            "{ctx}"
        );
        (receivers, waiting.iter().map(|(_, t, _)| *t).collect())
    }

    /// What a thread waits in, what it named for that, and how its
    /// last wait ended.
    #[allow(clippy::type_complexity)]
    fn compare_wait(
        &self,
        id: ObjId,
        h: Header,
        ctx: &str,
    ) -> (Option<Waiting>, Option<Result<u64, &'static str>>) {
        let mem = self.kernel.mem();
        let k = h.wait(mem, KEYS).unwrap();
        let names = self.kernel.wait_names(h).unwrap();
        let object = |(o, born): (ObjId, u64)| {
            let x = self.headers[&o.0];
            assert_eq!(x.born(mem).unwrap(), born, "{ctx}");
            x
        };
        // Every name of a wait starts from the one root kept with it.
        let named = |n: Named| {
            assert_eq!(
                names.root,
                (self.headers[&n.root.0].at().raw(), n.born),
                "root of a name: {ctx}"
            );
            addr(n.addr)
        };
        let nothing = columen_abi::SlotAddr::from_raw(0);
        let (via, by, items, into, accept) = match self.model.wait_of(id) {
            Some(Wait::Notified { notification, at }) => {
                assert_eq!(
                    k,
                    Some(Waiting::Notified(object(notification))),
                    "wait: {ctx}"
                );
                (named(at), nothing, [None; 3], [None; 3], None)
            }
            None => {
                assert_eq!(k, None, "wait: {ctx}");
                assert_eq!(names.root, (0, 0), "{ctx}");
                (nothing, nothing, [None; 3], [None; 3], None)
            }
            Some(Wait::Calling {
                ep,
                via,
                items,
                into,
                accept,
                ..
            }) => {
                assert_eq!(k, Some(Waiting::Calling(object(ep))), "wait: {ctx}");
                // A fault's report names nothing, no root either.
                assert!(via.is_some() || names.root == (0, 0), "{ctx}");
                (
                    via.map_or(nothing, named),
                    nothing,
                    items.map(|i| i.map(|(n, g)| (named(n), give(g)))),
                    into.map(|s| s.map(named)),
                    Some(accept),
                )
            }
            Some(Wait::Receiving {
                ep,
                at,
                by,
                reply,
                into,
                accept,
                ..
            }) => {
                assert_eq!(
                    k,
                    Some(Waiting::Receiving(object(ep), object(reply))),
                    "wait: {ctx}"
                );
                (
                    named(at),
                    named(by),
                    [None; 3],
                    into.map(|s| s.map(named)),
                    Some(accept),
                )
            }
            Some(Wait::Answering {
                reply,
                into,
                accept,
                fault,
            }) => {
                assert_eq!(k, Some(Waiting::Answering(object(reply))), "wait: {ctx}");
                // A caller held for its answer with no slot named
                // still has its root kept; one whose fault a handler
                // holds has none.
                let root = self.model.thread_root(id).filter(|_| !fault);
                let root = root.map_or(0, |r| self.headers[&r.0].at().raw());
                assert_eq!(names.root.0, root, "{ctx}");
                (
                    nothing,
                    nothing,
                    [None; 3],
                    into.map(|s| s.map(named)),
                    Some(accept),
                )
            }
        };
        assert_eq!((names.via, names.by), (via, by), "capabilities: {ctx}");
        assert_eq!(names.items, items, "items: {ctx}");
        assert_eq!(names.into, into, "slots: {ctx}");
        // By the kinds there are: a trap of a thread with no buffer
        // accepts "every kind" as the kernel writes it, bits of
        // kinds that do not exist among them.
        let mut kinds = columen_core::Kinds::NONE;
        for kind in ALL_KINDS.map(kind_of) {
            if names.accept.kinds.contains(kind) {
                kinds = kinds.with(kind);
            }
        }
        assert_eq!(
            columen_core::Accept {
                kinds,
                ..names.accept
            },
            accept.map_or(
                columen_core::Accept {
                    moved: false,
                    owner: false,
                    kinds: columen_core::Kinds::NONE,
                },
                accepts
            ),
            "accepts: {ctx}"
        );
        let answer = self.model.answer(id).map(|r| r.map_err(model_error_name));
        assert_eq!(
            h.answer(mem).unwrap().map(|r| r.map_err(error_name)),
            answer,
            "answer: {ctx}"
        );
        let untold = answered(self.model.untold_of(id));
        assert_eq!(h.untold(mem).unwrap(), untold, "untold: {ctx}");
        // The notification it is bound to, and the one it listens to
        // while it receives.
        assert_eq!(
            self.kernel.bound_of(h).unwrap(),
            self.model.bound_of(id).map(|n| self.headers[&n.0]),
            "bound: {ctx}"
        );
        assert_eq!(
            self.kernel.heard_last(h).unwrap(),
            self.model.heard_last(id),
            "heard last: {ctx}"
        );
        let listens = match self.model.wait_of(id) {
            Some(Wait::Receiving { also: Some(n), .. }) => Some(object(n)),
            _ => None,
        };
        assert_eq!(h.listens(mem, KEYS).unwrap(), listens, "listens: {ctx}");
        // Whether its faults go anywhere (where, its slots say), how
        // many it has had, and whether the wait it is in is a fault's.
        assert_eq!(
            Some(self.kernel.priority_of(h).unwrap()),
            self.model.priority_of(id),
            "level and most: {ctx}"
        );
        assert_eq!(
            self.kernel.faults_of(h).unwrap(),
            self.model.faults_of(id).unwrap(),
            "faults: {ctx}"
        );
        let fault = matches!(
            self.model.wait_of(id),
            Some(Wait::Calling { fault: true, .. } | Wait::Answering { fault: true, .. })
        );
        assert_eq!(
            self.kernel.fault_wait(h).unwrap(),
            fault,
            "fault wait: {ctx}"
        );
        // A thread that waits in nothing and is to be told nothing
        // carries no message: the words of an answer to its fault
        // never reach its registers.
        if self.model.wait_of(id).is_none() && answer.is_none() {
            assert_eq!(h.message(mem).unwrap(), None, "message: {ctx}");
        }
        (k, answer)
    }

    fn compare_slots(&self, id: ObjId, h: Header, kind: Kind, ctx: &str) {
        let mem = self.kernel.mem();
        let own = match kind {
            Kind::Thread => 5,
            Kind::IrqHandler => 2,
            Kind::Endpoint => 0,
            _ => CN as u16,
        };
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
            // the kernel's own slot of either say nothing. A frame
            // slot's bit for "a thread's message buffer" anywhere
            // but in that thread's buffer slot is a fault here and
            // fails the run (review of C-IPC-3): a path that copied
            // the slot's word whole into a CNode is found at once.
            assert_eq!(
                at.holder(mem, KEYS).unwrap(),
                (matches!(kind, Kind::Thread | Kind::IrqHandler) && index != S::PARK_INDEX)
                    .then_some(h),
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

// ---- the kernel on several cores, beside the joined model ----

type J = Joined<OBJS, CN, CORES>;
type CP = columen_core::Progress;
type KernelSide = Box<dyn FnOnce(&mut K, &mut Hw) -> Result<CP, Stop>>;

/// A translation a processor or the IOMMU holds: what it read from a
/// page table, and where.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Held {
    /// The header of the address space or DMA domain.
    space: u64,
    vaddr: u64,
    /// The entry as it was read.
    entry: u64,
    /// The header of the table it was read from.
    table: u64,
    /// For the IOMMU: the groups whose number it holds this under, a
    /// bit each. A unit keeps what it read by the number of the
    /// device that asked, not by the domain (review finding C-H5-17).
    numbers: u8,
}

/// A table pointer a processor or the IOMMU remembers: the table of
/// the last level it reached, for an address space.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Pointer {
    space: u64,
    table: u64,
    table_born: u64,
    /// The address the table's first entry stands for, and how far
    /// apart its entries are.
    base: u64,
    shift: u32,
}

#[derive(Clone, Copy, Debug)]
enum DeviceCommand {
    /// Forget these pages, or all, of what is held of the domain under
    /// the numbers of these groups. Under another number it stays.
    Pages(u64, u64, u8, u8),
    Domain(u64, u8),
    /// Read the group's entry in the device table again. Nothing held
    /// under the group's number is dropped by this.
    Entry(u16),
    /// Forget everything held under the group's number.
    Number(u16),
    /// Forget what was read of these entries (first, how many) of
    /// the group's interrupt table.
    Interrupts(u16, u8, u8),
    /// Report completion with this number.
    Wait(u64),
}

/// The hardware: what each processor and the IOMMU remember, and what
/// the kernel told them.
#[derive(Default, Debug)]
struct Hw {
    tlbs: [[Option<Held>; 2]; CORES],
    iotlb: [Option<Held>; 2],
    walks: [Option<Pointer>; CORES],
    iowalk: Option<Pointer>,
    /// The groups under whose numbers the IOMMU holds that pointer.
    iowalk_numbers: u8,
    /// A fault planted in the harness: a group's entry is changed and
    /// what is held under its number is not forgotten.
    plant_number_kept: bool,
    /// Commands the IOMMU has not completed.
    pending: Vec<DeviceCommand>,
    /// The device table, as the kernel had it written: the domain in
    /// front of each group and its top table, by header. And what the
    /// IOMMU has read of it and remembers.
    table: [Option<(u64, u64)>; GROUPS],
    entries: [Option<(u64, u64)>; GROUPS],
    device_sets: u64,
    /// The top table each core walks from, and the thread whose
    /// registers each has loaded, by header; as the kernel said.
    roots: [Option<u64>; CORES],
    registers: [Option<u64>; CORES],
    saved: u64,
    dropped: u64,
    interrupts: u64,
    /// The cores told to look at their queues and not yet woken by
    /// it, and how often any was told.
    told: [bool; CORES],
    wakes: u64,
    /// What each core's timer is set for, and the cores told to set
    /// theirs again that have yet to hear.
    armed: [Option<u64>; CORES],
    retime: [bool; CORES],
    /// Answers handed to a thread's registers as it was put on a core.
    answers: u64,
    /// The words that are to come with a thread's next answer, by the
    /// thread's header, as the harness has them from who met whom
    /// (review finding C-IPC-2, among cores), and how many answers
    /// came with words.
    due: HashMap<u64, columen_core::Message>,
    words: u64,
    /// `ReplyRecv` calls whose answer went and whose receive was
    /// then refused.
    late: u64,
    /// What `deliver` was asked to hand over since the last look: the
    /// thread, whether its answer was no error, and the words its
    /// object held for it. A thread that does not wait has its
    /// answer in the step that makes the call, before the harness
    /// has worked out what is due, so the two are compared after
    /// the step.
    delivered: Vec<(u64, bool, Option<columen_core::Message>)>,
    /// The threads handed an answer that says what an answer of
    /// their own carried was kept, since the last trap.
    told_answered: Vec<(u64, columen_core::Answered)>,
    /// What the registers a core last saved for a thread that came
    /// by a trap had where a call's status goes.
    status_saved: Option<u64>,
    forgets: u64,
    forgets_that_dropped: u64,
    space_forgets: u64,
    device_forgets: u64,
    /// The interrupt tables, as the kernel had them written: the
    /// core and the vector that an entry (by group and index) leads
    /// to. And what the IOMMU has read of them and remembers.
    irq_table: HashMap<(u16, u8), (u8, u8)>,
    irq_read: HashMap<(u16, u8), (u8, u8)>,
    /// The interrupts on their way to each core, a bit a vector.
    flying: [u8; CORES],
    irq_sets: u64,
    /// A fault planted in the harness: entries are switched off and
    /// the IOMMU is not told to forget them.
    plant_interrupts_kept: bool,
    /// The real hardware layer, told everything the kernel says here.
    under: Option<Under>,
    /// For an entry by the trap code (`columen_kernel::call`): the
    /// core that entered and the time it reads.
    entering: usize,
    now: u64,
    /// Interrupts the trap code said were handled.
    handled: u64,
    /// The groups whose devices' way to the others has changed, as
    /// the harness says, and how often a trap asked for one.
    paths_moved: std::collections::BTreeSet<u16>,
    paths_asked: u64,
    /// The steps the trap code may take in a message call, where the
    /// harness gives the call a budget of its own; nought is four.
    steps: u32,
}

/// What the hardware of one core is told in one entry, in order: for
/// the comparison of the short path with the general one. The clock
/// moves on each time it is read, so a path that reads it once more
/// or later is another.
#[derive(Clone, PartialEq, Debug)]
struct Heard {
    short: bool,
    now: std::cell::Cell<u64>,
    registers: Option<columen_hal::registers::Registers>,
    all: Vec<Tell>,
    went: Option<Result<String, columen_core::NotShort>>,
}

#[derive(Clone, PartialEq, Debug)]
enum Tell {
    Root(u32, Option<u64>),
    Load(u32, u64),
    Unload(u32, Option<u64>, Option<columen_hal::registers::Registers>),
    Deliver(
        (u32, u64),
        Result<u64, columen_abi::Error>,
        columen_core::Answered,
        Option<columen_core::Message>,
    ),
    Timer(u32, Option<u64>),
    Cores(&'static str, u64),
    /// What a call with nothing taken away never tells.
    Other(&'static str),
}

impl Hardware for Heard {
    fn interrupt(&mut self, cores: u64) {
        self.all.push(Tell::Cores("interrupt", cores));
    }
    fn forget<M: Mem>(&mut self, _: &M, _: u32, _: Header, _: u64, _: u8) {
        self.all.push(Tell::Other("forget"));
    }
    fn forget_space<M: Mem>(&mut self, _: &M, _: u32, _: Header) {
        self.all.push(Tell::Other("forget space"));
    }
    fn device_forget<M: Mem>(
        &mut self,
        _: &M,
        _: Header,
        _: &columen_core::GroupSet,
        _: u64,
        _: u8,
    ) {
        self.all.push(Tell::Other("device forget"));
    }
    fn device_forget_domain<M: Mem>(&mut self, _: &M, _: Header, _: &columen_core::GroupSet) {
        self.all.push(Tell::Other("device forget domain"));
    }
    fn device_set<M: Mem>(&mut self, _: &M, _: u16, _: Option<(Header, Header)>) {
        self.all.push(Tell::Other("device set"));
    }
    fn device_wait(&mut self, _: u64) {
        self.all.push(Tell::Other("device wait"));
    }
    fn load_root<M: Mem>(&mut self, _: &M, core: u32, root: Option<Header>) {
        self.all.push(Tell::Root(core, root.map(|r| r.at().raw())));
    }
    fn load_registers<M: Mem>(&mut self, _: &M, core: u32, thread: Header) {
        self.registers = None;
        self.all.push(Tell::Load(core, thread.at().raw()));
    }
    fn unload_registers<M: Mem>(&mut self, _: &M, core: u32, into: Option<Header>) {
        let general = self.registers.take();
        self.all
            .push(Tell::Unload(core, into.map(|t| t.at().raw()), general));
    }
    fn wake(&mut self, cores: u64) {
        self.all.push(Tell::Cores("wake", cores));
    }
    fn deliver<M: Mem>(
        &mut self,
        mem: &M,
        core: u32,
        thread: Header,
        answer: Result<u64, columen_abi::Error>,
    ) {
        self.all.push(Tell::Deliver(
            (core, thread.at().raw()),
            answer,
            thread.untold(mem).unwrap(),
            thread.message(mem).unwrap(),
        ));
    }
    fn timer(&mut self, core: u32, at: Option<u64>) {
        self.all.push(Tell::Timer(core, at));
    }
    fn retime(&mut self, cores: u64) {
        self.all.push(Tell::Cores("retime", cores));
    }
    fn registers_ok(_: &[u64]) -> bool {
        true
    }
    fn irq_set(&mut self, _: &columen_core::Irq, _: bool) {
        self.all.push(Tell::Other("irq set"));
    }
    fn irq_forget(&mut self, _: &columen_core::Irq) {
        self.all.push(Tell::Other("irq forget"));
    }
}

impl columen_kernel::call::Enters for Heard {
    fn time(&self) -> u64 {
        let now = self.now.get();
        self.now.set(now + 1);
        now
    }
    fn counter_stands(&mut self) -> bool {
        true
    }
    fn registers_mut(&mut self) -> Option<&mut columen_hal::registers::Registers> {
        self.registers.as_mut()
    }
    fn handled(&mut self) {
        self.all.push(Tell::Other("handled"));
    }
    fn path_stands(&mut self, _: u16) -> bool {
        true
    }
    fn answered(&self) -> u64 {
        0
    }
    fn steps(&self) -> u32 {
        4
    }
    fn short_paths(&self) -> bool {
        self.short
    }
    fn went_short(&mut self, went: Result<&columen_core::Short, columen_core::NotShort>) {
        self.went = Some(went.map(|c| format!("{c:?}")));
    }
}

/// How many forms of the short path the walks count.
const SHORT_FORMS: usize = 16;

/// How the traps that are a `Call` or a `ReplyRecv` went in this
/// thread's walks: made on the short path, by the forms it has; or
/// not, by why.
#[derive(Default, Debug, Clone)]
struct ShortSeen {
    forms: std::collections::BTreeMap<&'static str, u64>,
    not: [u64; columen_core::NotShort::COUNT],
}

std::thread_local! {
    static SHORT_SEEN: std::cell::RefCell<ShortSeen> = std::cell::RefCell::default();
}

/// The trap that `core` is about to make, made on two copies of the
/// kernel, one that may take the short path (core spec §4v) and one
/// that may not. Where the short path is taken the two are the same
/// after it in every word of the memory, in the kernel itself, in
/// what the hardware was told and in its order.
fn both_paths(kernel: &K, core: u32, registers: columen_hal::registers::Registers) {
    use columen_abi::{x86_64::TRAP, Trap};
    let trap = Trap::from_raw(registers.general[usize::from(TRAP.raw())]);
    let calls = match trap {
        Some(Trap::Call) => true,
        Some(Trap::ReplyRecv) => false,
        _ => return,
    };
    let made = |short: bool, instruction: u64| {
        let mut k = Box::new(kernel.clone());
        let mut told = Heard {
            short,
            // Some time went by since the kernel last looked.
            now: std::cell::Cell::new(kernel.now() + 3),
            registers: Some(columen_hal::registers::Registers {
                instruction,
                ..registers
            }),
            all: Vec::new(),
            went: None,
        };
        let went = columen_kernel::call::entered(
            &mut k,
            &mut told,
            core,
            CORES as u32,
            columen_kernel::trap::Entry::Call,
            |_, _| false,
        );
        (k, told, format!("{went:?}"))
    };
    let (one, told, went) = made(true, registers.instruction);
    let Some(how) = told.went.clone() else {
        return;
    };
    // The same registers, from a trap that did not end where the page
    // of trap stubs allows one to: never on the short path.
    if how.is_ok() {
        let (_, astray, _) = made(true, registers.instruction.wrapping_add(1 << 20));
        assert!(!matches!(astray.went, Some(Ok(_))), "a trap from elsewhere");
    }
    SHORT_SEEN.with_borrow_mut(|seen| match &how {
        Ok(form) => {
            // Lent more than once, before a call or after an answer.
            let depth = form
                .split("deep: ")
                .nth(1)
                .and_then(|d| d[..1].parse().ok());
            let deep = match depth.unwrap_or(0) {
                0 => false,
                1 => form.contains("lends: true"),
                _ => form.contains("lends: true") || form.contains("lent: true"),
            };
            let forms: [(&str, bool); SHORT_FORMS] = [
                ("a call", calls),
                ("a call that lends", form.contains("lends: true")),
                ("a call from above", form.contains("below: true")),
                (
                    "a call to a listener",
                    calls && form.contains("listens: Some"),
                ),
                ("an answer", !calls),
                ("an answer on lent time", form.contains("lent: true")),
                ("an answer with a reserve", form.contains("reserve: Some")),
                (
                    "an answer of a listener",
                    !calls && form.contains("listens: Some"),
                ),
                (
                    "slots named by who made it",
                    !form.contains("into: [None, None, None]"),
                ),
                ("slots named by the other", form.contains("named: true")),
                ("a revoke given up", form.contains("revokes: true")),
                (
                    "a wait with a deadline",
                    !form.contains(&format!("until: {}", u64::MAX)),
                ),
                ("the other's deadline ended", form.contains("timed: true")),
                ("time lent on", deep),
                ("time without an end", form.contains("counted: None")),
                ("time with an end", form.contains("counted: Some")),
            ];
            for (form, _) in forms.into_iter().filter(|(_, is)| *is) {
                *seen.forms.entry(form).or_default() += 1;
            }
        }
        Err(why) => {
            let place = columen_core::NotShort::ALL.iter().position(|w| w == why);
            seen.not[place.unwrap()] += 1;
        }
    });
    // What the short path takes for granted of a kernel whose state is
    // right, and asks all the same (core spec §4v).
    assert_ne!(how, Err(columen_core::NotShort::Odd), "{trap:?}");
    if how.is_err() {
        return;
    }
    let (other, mut plain, went_other) = made(false, registers.instruction);
    plain.went = told.went.clone();
    plain.short = told.short;
    // Another core whose timer is late was asked to set it before this
    // entry and has not come to it: the general path asks again at
    // every entry, the short one leaves it at that.
    let late = (0..CORES as u32).filter(|c| *c != core).fold(0, |all, c| {
        let (want, armed) = (kernel.wants(c).unwrap(), kernel.armed(c).unwrap());
        let late = want.is_some_and(|w| armed.is_none_or(|a| w < a));
        all | u64::from(late) << c
    });
    if plain.all.last() == Some(&Tell::Cores("retime", late)) && told.all.last() != plain.all.last()
    {
        plain.all.pop();
    }
    assert_eq!(went, went_other);
    assert_eq!(told, plain, "what the hardware is told, {trap:?}");
    if one != other {
        let base = Phys::new(BASE).unwrap();
        for n in 0..WORDS as u64 {
            let at = base.word(n).unwrap();
            let (a, b) = (one.mem().load(at), other.mem().load(at));
            if a != b {
                println!("{:#x}: short {a:x?}, general {b:x?}", at.raw());
            }
        }
        // And what the kernel holds beside its memory.
        let beside = |k: &K| {
            let all = format!("{k:?}");
            all[all.find(" keys: ").unwrap_or(0)..].to_owned()
        };
        println!("short {}", beside(&one));
        println!("general {}", beside(&other));
        panic!("the short path of {trap:?} leaves another kernel");
    }
}

/// What the trap code asks of a core's hardware. The registers of
/// the thread that entered are the hardware layer's own machine's,
/// which is told everything the kernel says here.
impl columen_kernel::call::Enters for Hw {
    fn time(&self) -> u64 {
        self.now
    }
    fn counter_stands(&mut self) -> bool {
        true
    }
    fn registers_mut(&mut self) -> Option<&mut columen_hal::registers::Registers> {
        self.under.as_mut()?.machines[self.entering].registers_mut()
    }
    fn handled(&mut self) {
        self.handled += 1;
    }
    fn path_stands(&mut self, group: u16) -> bool {
        self.paths_asked += 1;
        !self.paths_moved.contains(&group)
    }
    // Nothing new: what the IOMMU has answered the harness tells
    // the kernel itself.
    fn answered(&self) -> u64 {
        0
    }
    // As the calls the harness makes without the trap code.
    fn steps(&self) -> u32 {
        if self.steps == 0 {
            4
        } else {
            self.steps
        }
    }
}

/// What an x86-64 processor was told, as the hardware layer's
/// machine told it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Did {
    Root(u64),
    Page(u64),
    Msr(u32, u64),
    Save(u64, u64),
    Restore(u64, u64),
    Fill,
    Store(u64, u64),
}

/// A processor that writes down what it is told.
#[derive(Default, Debug)]
struct Told {
    did: Vec<Did>,
    /// The areas extended registers were saved into and that have not
    /// been made into something else since: what the processor's own
    /// mark in the area would say.
    saved: HashSet<u64>,
    /// The words the machine stored: a thread's general registers,
    /// where the thread keeps them.
    words: HashMap<u64, u64>,
}

impl columen_hal::x86_64::Cpu for Told {
    fn write_root(&mut self, table: columen_hal::x86_64::TopTable) {
        self.did.push(Did::Root(table.address()));
    }
    fn forget_page(&mut self, vaddr: u64) {
        self.did.push(Did::Page(vaddr));
    }
    fn write_msr(&mut self, msr: u32, value: u64) {
        self.did.push(Did::Msr(msr, value));
    }
    fn read_msr(&self, _: u32) -> u64 {
        0
    }
    fn time(&self) -> u64 {
        0
    }
    fn save(&mut self, area: u64, mask: u64) {
        self.did.push(Did::Save(area, mask));
    }
    fn restore(&mut self, area: u64, mask: u64) -> bool {
        self.did.push(Did::Restore(area, mask));
        true
    }
    fn fill_return_stack(&mut self) {
        self.did.push(Did::Fill);
    }
    fn load_word(&self, at: u64) -> u64 {
        match self.words.get(&at) {
            Some(word) => *word,
            None => u64::from(self.saved.contains(&at.wrapping_sub(520))),
        }
    }
    fn store_word(&mut self, at: u64, word: u64) {
        self.did.push(Did::Store(at, word));
        self.words.insert(at, word);
    }
    fn load_register(&self, unit: u64, offset: u64) -> u64 {
        self.load_word(unit + offset)
    }
    fn load_config(&self, at: u64) -> u32 {
        self.load_word(at) as u32
    }
    fn store_register(&mut self, unit: u64, offset: u64, word: u64) {
        self.store_word(unit + offset, word);
    }
}

const UNDER_KERNEL_ROOT: u64 = 0x7fff_0000;
const UNDER_FRESH: u64 = 0x7ffe_0000;
const UNDER_MASK: u64 = 0xe7;
const UNDER_IDS: [u32; CORES] = [0, 0x11, 0x2_0002];

/// The hardware layer's machines, one for each core, and what the
/// harness knows by itself of what they must have told the processor.
#[derive(Debug)]
struct Under {
    machines: Vec<columen_hal::x86_64::Machine<Told>>,
    /// The address each core's root register must hold.
    root: [u64; CORES],
    /// Threads whose registers were saved, by header and birth stamp,
    /// and where.
    saved: HashMap<(u64, u64), u64>,
    /// How often each core threw away what its predictors learned.
    barriers: [u64; CORES],
    /// The address space each core last ran a thread in.
    last_space: [Option<u64>; CORES],
    loads: u64,
    barriers_asked: u64,
    /// With queues: the count of each core's barriers when it last
    /// went into another address space.
    barriers_then: [u64; CORES],
    fresh: u64,
    restored: u64,
    by_page: u64,
    by_root: u64,
}

impl Under {
    fn new() -> Under {
        let machines = (0..CORES as u32)
            .map(|core| {
                columen_hal::x86_64::Machine::new(
                    Told::default(),
                    &columen_hal::x86_64::Setup {
                        core,
                        cores: &UNDER_IDS,
                        kernel_root: UNDER_KERNEL_ROOT,
                        mask: UNDER_MASK,
                        fresh: UNDER_FRESH,
                        saved_word: columen_hal::extended::FORMAT_WORD,
                        barrier: true,
                        units: &[],
                        functions: None,
                        watches: None,
                        interrupts: None,
                        once: None,
                    },
                )
                .unwrap()
            })
            .collect();
        Under {
            machines,
            root: [UNDER_KERNEL_ROOT; CORES],
            saved: HashMap::new(),
            barriers: [0; CORES],
            last_space: [None; CORES],
            loads: 0,
            barriers_asked: 0,
            barriers_then: [0; CORES],
            fresh: 0,
            restored: 0,
            by_page: 0,
            by_root: 0,
        }
    }

    /// What the machine of `core` told its processor in `ask`.
    fn told(
        &mut self,
        core: usize,
        ask: impl FnOnce(&mut columen_hal::x86_64::Machine<Told>),
    ) -> Vec<Did> {
        let m = &mut self.machines[core];
        ask(m);
        assert_eq!(m.broken(), None, "the machine of core {core} gave up");
        std::mem::take(&mut m.cpu_mut().did)
    }

    fn area<M: Mem>(mem: &M, thread: Header) -> u64 {
        thread.body(mem).unwrap().raw() + columen_core::THREAD_EXTENDED
    }
}

fn drop_pages(tlb: &mut [Option<Held>; 2], space: u64, vaddr: u64, bits: u8) -> bool {
    let mut any = false;
    for held in tlb.iter_mut() {
        if held.is_some_and(|h| h.space == space && h.vaddr >> bits == vaddr >> bits) {
            *held = None;
            any = true;
        }
    }
    any
}

fn drop_space(tlb: &mut [Option<Held>; 2], walk: &mut Option<Pointer>, space: u64) {
    for held in tlb.iter_mut() {
        if held.is_some_and(|h| h.space == space) {
            *held = None;
        }
    }
    if walk.is_some_and(|p| p.space == space) {
        *walk = None;
    }
}

/// The groups of a set, as the bits the IOMMU's side keeps.
fn numbers(groups: &columen_core::GroupSet) -> u8 {
    assert!(groups[1..].iter().all(|w| *w == 0) && groups[0] >> GROUPS == 0);
    groups[0] as u8
}

/// What the IOMMU drops of a domain when told to forget under some
/// numbers: an item held under no other number goes.
fn drop_numbered(tlb: &mut [Option<Held>; 2], numbers: u8, of: impl Fn(&Held) -> bool) {
    for held in tlb.iter_mut() {
        if let Some(h) = held {
            if of(h) {
                h.numbers &= !numbers;
                if h.numbers == 0 {
                    *held = None;
                }
            }
        }
    }
}

/// The IOMMU holds a translation: under one more number if it has it.
fn load_numbered(tlb: &mut [Option<Held>; 2], h: Held) {
    let same =
        |a: &Held| (a.space, a.vaddr, a.entry, a.table) == (h.space, h.vaddr, h.entry, h.table);
    if let Some(held) = tlb.iter_mut().flatten().find(|a| same(a)) {
        held.numbers |= h.numbers;
        return;
    }
    tlb.rotate_left(1);
    tlb[1] = Some(h);
}

fn load(tlb: &mut [Option<Held>; 2], h: Held) {
    if tlb.iter().flatten().any(|held| *held == h) {
        return;
    }
    tlb.rotate_left(1);
    tlb[1] = Some(h);
}

impl Hw {
    fn irq_set(&mut self, irq: &columen_core::Irq, on: bool) {
        self.irq_sets += 1;
        assert!(usize::from(irq.core) < CORES && irq.vector < VECTORS);
        for index in irq.index..irq.index + irq.count {
            if on {
                self.irq_table
                    .insert((irq.group, index), (irq.core, irq.vector));
            } else {
                self.irq_table.remove(&(irq.group, index));
            }
        }
    }

    fn irq_forget(&mut self, irq: &columen_core::Irq) {
        if !self.plant_interrupts_kept {
            self.pending
                .push(DeviceCommand::Interrupts(irq.group, irq.index, irq.count));
        }
    }

    /// The groups whose entry the IOMMU has read as leading to this
    /// domain: the numbers a device's access to it is held under.
    fn read_for(&self, domain: u64) -> u8 {
        let mut numbers = 0;
        for (group, entry) in self.entries.iter().enumerate() {
            if entry.is_some_and(|e| e.0 == domain) {
                numbers |= 1 << group;
            }
        }
        numbers
    }

    fn forget_pointer(&mut self, numbers: u8) {
        self.iowalk_numbers &= !numbers;
        if self.iowalk_numbers == 0 {
            self.iowalk = None;
        }
    }
}

impl Hardware for Hw {
    fn interrupt(&mut self, cores: u64) {
        assert!(cores != 0 && cores >> CORES == 0);
        self.interrupts += 1;
        if let Some(under) = &mut self.under {
            // The one core that is not asked is the one that asks.
            let from = (0..CORES).find(|c| cores >> c & 1 == 0).unwrap();
            let did = under.told(from, |m| m.interrupt(cores));
            let want: Vec<Did> = (0..CORES)
                .filter(|c| cores >> c & 1 == 1)
                .map(|c| Did::Msr(0x830, u64::from(UNDER_IDS[c]) << 32 | 0xf0))
                .collect();
            assert_eq!(did, want, "interrupts for {cores:#b}");
        }
    }

    fn forget<M: Mem>(&mut self, mem: &M, core: u32, space: Header, vaddr: u64, bits: u8) {
        self.forgets += 1;
        if let Some(under) = &mut self.under {
            let did = under.told(core as usize, |m| m.forget(mem, core, space, vaddr, bits));
            // Either every page of the range, or everything.
            if did == [Did::Root(under.root[core as usize])] {
                under.by_root += 1;
            } else {
                under.by_page += 1;
                let pages: Vec<Did> = (0..1u64 << (bits - 12))
                    .map(|i| Did::Page(vaddr + i * 4096))
                    .collect();
                assert_eq!(did, pages, "forgetting {bits} bits at {vaddr:#x}");
            }
        }
        if drop_pages(&mut self.tlbs[core as usize], space.at().raw(), vaddr, bits) {
            self.forgets_that_dropped += 1;
        }
    }

    fn forget_space<M: Mem>(&mut self, mem: &M, core: u32, space: Header) {
        self.space_forgets += 1;
        if let Some(under) = &mut self.under {
            let did = under.told(core as usize, |m| m.forget_space(mem, core, space));
            assert_eq!(did, [Did::Root(under.root[core as usize])]);
        }
        let core = core as usize;
        drop_space(
            &mut self.tlbs[core],
            &mut self.walks[core],
            space.at().raw(),
        );
    }

    fn device_forget<M: Mem>(
        &mut self,
        mem: &M,
        domain: Header,
        groups: &columen_core::GroupSet,
        vaddr: u64,
        bits: u8,
    ) {
        self.device_forgets += 1;
        if let Some(under) = &mut self.under {
            let did = under.told(0, |m| m.device_forget(mem, domain, groups, vaddr, bits));
            assert_eq!(did, []);
        }
        self.pending.push(DeviceCommand::Pages(
            domain.at().raw(),
            vaddr,
            bits,
            numbers(groups),
        ));
    }

    fn device_forget_domain<M: Mem>(
        &mut self,
        mem: &M,
        domain: Header,
        groups: &columen_core::GroupSet,
    ) {
        self.device_forgets += 1;
        if let Some(under) = &mut self.under {
            let did = under.told(0, |m| m.device_forget_domain(mem, domain, groups));
            assert_eq!(did, []);
        }
        self.pending
            .push(DeviceCommand::Domain(domain.at().raw(), numbers(groups)));
    }

    fn device_set<M: Mem>(&mut self, mem: &M, group: u16, to: Option<(Header, Header)>) {
        self.device_sets += 1;
        if let Some(under) = &mut self.under {
            let did = under.told(0, |m| m.device_set(mem, group, to));
            assert_eq!(did, []);
        }
        // Only a domain that still stands is put in front of a group,
        // with the top table it has.
        if let Some((domain, top)) = to {
            assert_eq!(domain.kind(mem).unwrap(), ObjectType::DmaDomain);
            assert_eq!(domain.top(mem, KEYS).unwrap(), Some(top));
        }
        self.table[usize::from(group)] = to.map(|(d, top)| (d.at().raw(), top.at().raw()));
        self.pending.push(DeviceCommand::Entry(group));
        // The call is "this entry, and nothing of the group's number
        // from before": the two are two commands to a unit.
        if !self.plant_number_kept {
            self.pending.push(DeviceCommand::Number(group));
        }
    }

    fn device_wait(&mut self, serial: u64) {
        assert!(self
            .pending
            .iter()
            .all(|c| !matches!(c, DeviceCommand::Wait(s) if *s >= serial)));
        self.pending.push(DeviceCommand::Wait(serial));
    }

    fn load_root<M: Mem>(&mut self, mem: &M, core: u32, root: Option<Header>) {
        let now = root.map(|r| r.at().raw());
        assert!(self.roots[core as usize] != now || now.is_some());
        self.roots[core as usize] = now;
        if let Some(under) = &mut self.under {
            let mut did = under.told(core as usize, |m| m.load_root(mem, core, root));
            // The table itself, or with none the kernel's own: the
            // last thing told, and told once.
            let table = match root {
                Some(r) => {
                    assert_eq!(r.has_kernel_half(mem), Ok(true));
                    r.body(mem).unwrap().raw()
                }
                None => UNDER_KERNEL_ROOT,
            };
            assert_eq!(did.pop(), Some(Did::Root(table)), "core {core}");
            under.root[core as usize] = table;
            under.loads += 1;
            // Before it nothing, or the predictors thrown away whole.
            if !did.is_empty() {
                assert!(root.is_some(), "a barrier before the kernel's own table");
                assert_eq!(did, [Did::Msr(0x49, 1), Did::Fill]);
                under.barriers[core as usize] += 1;
            }
        }
    }

    fn load_registers<M: Mem>(&mut self, mem: &M, core: u32, thread: Header) {
        let t = thread.at().raw();
        assert!(self.registers.iter().all(|r| *r != Some(t)));
        assert!(self.registers[core as usize].is_none());
        self.registers[core as usize] = Some(t);
        if let Some(under) = &mut self.under {
            let area = Under::area(mem, thread);
            let key = (t, thread.born(mem).unwrap());
            // Nothing of the kernel's writes a thread's registers: the
            // place is as the making of the thread left it, and only
            // the processor's own save ever marks it.
            for word in [0, 512, 520, 4088] {
                assert_eq!(mem.load(Phys::new(area + word).unwrap()), Ok(0));
            }
            // What was saved there for this thread and no earlier one
            // at the same place: memory made into a new thread is
            // zero, the processor's mark with it.
            let saved = under.saved.get(&key) == Some(&area);
            let did = under.told(core as usize, |m| {
                if saved {
                    m.cpu_mut().saved.insert(area);
                } else {
                    m.cpu_mut().saved.remove(&area);
                }
                m.load_registers(mem, core, thread);
            });
            let from = if saved { area } else { UNDER_FRESH };
            assert_eq!(did, [Did::Restore(from, UNDER_MASK)], "core {core}");
            if saved {
                under.restored += 1;
            } else {
                under.fresh += 1;
            }
        }
    }

    fn unload_registers<M: Mem>(&mut self, mem: &M, core: u32, into: Option<Header>) {
        let had = self.registers[core as usize].take();
        assert!(had.is_some(), "no registers to unload on core {core}");
        if let Some(under) = &mut self.under {
            let did = under.told(core as usize, |m| m.unload_registers(mem, core, into));
            match into {
                Some(thread) => {
                    let area = Under::area(mem, thread);
                    // The registers of a thread that entered by a
                    // trap go where the thread keeps them.
                    let kept = columen_hal::registers::area(mem, thread).unwrap().raw();
                    let (stores, did): (Vec<Did>, Vec<Did>) =
                        did.into_iter().partition(|d| matches!(d, Did::Store(..)));
                    assert!(stores.is_empty() || stores.len() == 20, "core {core}");
                    // The first of them is where a call's status is.
                    self.status_saved = match stores.first() {
                        Some(Did::Store(at, status)) if *at == kept => Some(*status),
                        _ => None,
                    };
                    for d in stores {
                        assert!(
                            matches!(d, Did::Store(at, _) if (kept..kept + 160).contains(&at)),
                            "core {core}: {d:?} for registers"
                        );
                    }
                    assert_eq!(did, [Did::Save(area, UNDER_MASK)], "core {core}");
                    let key = (thread.at().raw(), thread.born(mem).unwrap());
                    under.saved.insert(key, area);
                }
                None => assert_eq!(did, []),
            }
        }
        match into {
            Some(t) => {
                assert_eq!(had, Some(t.at().raw()), "saved into another thread");
                self.saved += 1;
            }
            None => self.dropped += 1,
        }
    }

    fn timer(&mut self, core: u32, at: Option<u64>) {
        self.armed[core as usize] = at;
    }

    fn retime(&mut self, cores: u64) {
        assert!(cores != 0 && cores >> CORES == 0);
        for core in (0..CORES).filter(|c| cores >> c & 1 == 1) {
            self.retime[core] = true;
        }
    }

    fn wake(&mut self, cores: u64) {
        assert!(cores != 0 && cores >> CORES == 0);
        self.wakes += 1;
        for core in (0..CORES).filter(|c| cores >> c & 1 == 1) {
            self.told[core] = true;
        }
    }

    fn deliver<M: Mem>(
        &mut self,
        mem: &M,
        core: u32,
        thread: Header,
        answer: Result<u64, columen_abi::Error>,
    ) {
        // To the thread the core was just given.
        assert_eq!(self.registers[core as usize], Some(thread.at().raw()));
        self.answers += 1;
        let has = thread.message(mem).unwrap();
        let untold = thread.untold(mem).unwrap();
        if untold != columen_core::Answered::Whole {
            self.told_answered.push((thread.at().raw(), untold));
            trap_seen(match untold {
                columen_core::Answered::Nobody => 34,
                _ => 28,
            });
        }
        self.delivered
            .push((thread.at().raw(), answer.is_ok(), has));
        if let Some(under) = &mut self.under {
            // Into the registers the machine has for the thread, or
            // where the thread keeps them: nowhere else.
            let kept = columen_hal::registers::area(mem, thread).unwrap().raw();
            let did = under.told(core as usize, |m| m.deliver(mem, core, thread, answer));
            for d in did {
                assert!(
                    matches!(d, Did::Store(at, _) if (kept..kept + 160).contains(&at)),
                    "core {core}: {d:?} for an answer"
                );
            }
        }
    }

    fn registers_ok(_: &[u64]) -> bool {
        true
    }

    fn irq_set(&mut self, irq: &columen_core::Irq, on: bool) {
        self.irq_set(irq, on);
    }

    fn irq_forget(&mut self, irq: &columen_core::Irq) {
        self.irq_forget(irq);
    }
}

/// What the run with cores saw.
#[derive(Default, Debug)]
struct CoreSeen {
    /// Calls that attached a device or took one away and waited for
    /// the IOMMU; a device refused though its mapping was there,
    /// because no group stood behind the domain; one let through for
    /// a group the kernel had already taken from the domain.
    attach_waited: u64,
    detach_waited: u64,
    /// A top table went into a domain with a device attached, and the
    /// call waited for the IOMMU.
    top_waited: u64,
    /// The IOMMU's entry of a group led to a domain or a top table
    /// with no capability left, kept for a record.
    entry_kept: u64,
    device_blocked: u64,
    device_late: u64,
    trap_calls: u64,
    trap_dispatches: u64,
    trap_faults: u64,
    trap_no_page: u64,
    dispatched: u64,
    yielded: u64,
    registers_saved: u64,
    stopped_at_entry: u64,
    /// Traps that waited and answered another core's record in the
    /// same entry.
    served_in_trap: u64,
    stopped_by_record: u64,
    threads_named: u64,
    threads_held_dead: u64,
    calls: u64,
    waited: u64,
    busy: HashMap<&'static str, u64>,
    loaded: u64,
    faulted: u64,
    loaded_by_pointer: u64,
    device_loaded: u64,
    served: u64,
    iommu_served: u64,
    retired: u64,
    retired_preempted: u64,
    still_waiting: u64,
    /// The largest record.
    largest: u8,
    /// Records that asked the IOMMU.
    asked_iommu: u64,
    /// States with an object that has no capability and is kept only
    /// because a record names it.
    kept_by_record: u64,
    /// Records posted for which this core's hardware was told nothing.
    nothing_told: u64,
    /// With queues: looks at a queue in a step of their own, halts,
    /// and halts ended by the interrupt for the queue.
    looked_again: u64,
    halted: u64,
    woken: u64,
    /// Interrupts to a core that ran a thread, for one of a higher
    /// level.
    told_higher: u64,
    /// Interrupts: read from a table and sent, refused by the table,
    /// sent by what the IOMMU remembered of an entry that no longer
    /// said so; and what became of those that arrived.
    fired: u64,
    fire_refused: u64,
    fired_stale: u64,
    arrived_nobodys: u64,
    arrived_unbound: u64,
    arrived_counted: u64,
    arrived_stormed: u64,
    arrived_delivered: u64,
    arrived_woke: u64,
    arrived_idle: u64,
    /// Time: timers that fired, those that ended a wait, that ended
    /// as many as one look may, that found nothing, that ended a
    /// halt; and cores that heard they were to set theirs again,
    /// which a deadline that moved to them had them told.
    expired: u64,
    timed_out: u64,
    expired_most: u64,
    expired_for_nothing: u64,
    /// Steps that left counts out of a budget's charge.
    uncounted: u64,
    expired_idle: u64,
    retimed: u64,
    /// Budgets a timer filled.
    filled: u64,
    handlers_made: u64,
    handlers_unbound: u64,
    acks_after_storm: u64,
}

struct Cored {
    /// Whether a core answers every record that waits for it before
    /// each thing it does under the lock, as the kernel's lock will
    /// make it (hardware layer design §6). Off, a core may also call
    /// first and answer later, which the model allows and the real
    /// kernel will not do.
    serve_first: bool,
    /// Whether the cores take what they run from queues of ready
    /// threads.
    ready: bool,
    /// The core the next `Configure` puts the time on, if it says.
    on: Option<u8>,
    joined: J,
    hw: Hw,
    seen: CoreSeen,
    /// The core `apply` calls as.
    core: usize,
    log: Vec<String>,
    /// Whether the message calls of this world are made as traps,
    /// by the kernel's own trap code.
    traps: bool,
    /// The trap of each core that waits: what the trap code keeps
    /// of it, the thread that made it and where.
    trapped: [Option<(columen_kernel::call::Pending, Header, u64)>; CORES],
    /// Whether the thread of the last trap was there as it trapped
    /// and is there no more: its own call took its last capability.
    gone: bool,
    by_trap: u64,
    /// How many of them were methods of an object, made by the
    /// `Call` trap with the method's label (review finding C-W-2).
    methods_by_trap: u64,
    /// The header and the first word each core's thread had after
    /// its last trap.
    answers: [(u64, u64); CORES],
    /// The generator of the traps that are wrong on purpose
    /// ([`World::probe`]): its own, so that the walks' calls are
    /// what they were without those.
    probe: Rng,
    /// Whether the last trap's status said that what the answer
    /// carried was kept.
    said: columen_core::Answered,
    /// The deadline of the next `Op::Call` or `Op::Recv` by the
    /// thread a core runs: all ones for none.
    until: u64,
    /// `Call` traps on a capability that was not found.
    unfound: u64,
}

impl Cored {
    fn say(&mut self, line: String) {
        if std::env::var_os("COLUMEN_SHOW_CALLS").is_some() {
            eprintln!("{line}");
        }
        self.log.push(line);
    }
}

/// What follows a call that was done, for the harness's own books.
enum Note {
    Nothing,
    Made(SlotRef),
    Domain(SlotRef),
    Table(SlotRef, u64, u8),
    Mapped(SlotRef),
    Trap(SlotRef, SlotRef),
}

fn outcome_name(o: JoinOutcome) -> Answer {
    match o {
        JoinOutcome::Done => Ok(true),
        JoinOutcome::Preempted | JoinOutcome::Waiting => Ok(false),
        JoinOutcome::Busy => Err("Busy"),
        JoinOutcome::Refused(e) => Err(model_error_name(e)),
        other => panic!("{other:?} from a call"),
    }
}

impl World {
    fn cored(&self) -> &Cored {
        self.cored.as_deref().expect("a world with cores")
    }

    fn cored_mut(&mut self) -> &mut Cored {
        self.cored.as_deref_mut().expect("a world with cores")
    }

    /// A slot whose capability names the object, to stand for it.
    fn slot_naming(&self, obj: ObjId) -> Option<SlotRef> {
        self.slots_where(|c| c.is_some_and(|c| c.obj == obj))
            .into_iter()
            .find(|r| self.model.cap(*r).is_ok_and(|c| c.is_some()))
    }

    /// The call as the joined model takes it and as the kernel does.
    /// `None` for what a world with cores does not do.
    fn prepare(
        &self,
        op: &Op,
        tag: (columen_core::Message, bool),
    ) -> Option<(KernelCall, KernelSide, Note)> {
        let (tag, long) = tag;
        let done = |r: Result<(), Stop>| r.map(|()| CP::Done);
        Some(match op.clone() {
            Op::Retype {
                untyped,
                kind,
                bits,
                dsts,
            } => {
                let [dst] = dsts[..] else { return None };
                let (model_bits, kernel_bits) = (bits, kernel_bits(kind, bits));
                let (u, d) = (self.name(untyped), self.name(dst));
                (
                    KernelCall::Retype {
                        untyped,
                        kind,
                        size_bits: model_bits,
                        dst,
                    },
                    Box::new(move |k: &mut K, _: &mut Hw| {
                        k.retype(u, kind_of(kind), kernel_bits, &[d])
                    }),
                    Note::Made(dst),
                )
            }
            Op::Copy(src, dst, mask) => {
                let (s, d) = (self.name(src), self.name(dst));
                (
                    KernelCall::Copy { src, dst, mask },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.copy(s, d, rights(mask)))),
                    Note::Nothing,
                )
            }
            Op::CopyOwner(src, dst, mask) => {
                let (s, d) = (self.name(src), self.name(dst));
                (
                    KernelCall::CopyOwner { src, dst, mask },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.copy_owner(s, d, rights(mask)))),
                    Note::Nothing,
                )
            }
            Op::Move(src, dst) => {
                let (s, d) = (self.name(src), self.name(dst));
                (
                    KernelCall::Move { src, dst },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.move_cap(s, d))),
                    Note::Nothing,
                )
            }
            Op::Delete(slot, budget) => {
                let s = self.name(slot);
                (
                    KernelCall::Delete { slot, budget },
                    Box::new(move |k: &mut K, _: &mut Hw| k.delete(s, budget)),
                    Note::Nothing,
                )
            }
            Op::Revoke(slot, budget) => {
                let s = self.name(slot);
                (
                    KernelCall::Revoke { slot, budget },
                    // A revoke belongs to the thread that makes it.
                    Box::new(move |k: &mut K, _: &mut Hw| match k.current()? {
                        Some(thread) => k.revoke_as(thread, s, budget),
                        None => k.revoke(s, budget),
                    }),
                    Note::Nothing,
                )
            }
            Op::SetSpace(thread, space) => {
                let (t, sp) = (self.name(thread), self.name(space));
                (
                    KernelCall::SetSpace { thread, space },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.set_space(t, sp))),
                    Note::Nothing,
                )
            }
            Op::SetBuffer(thread, frame) => {
                let (t, f) = (self.name(thread), self.name(frame));
                (
                    KernelCall::SetBuffer { thread, frame },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.set_buffer(t, f))),
                    Note::Nothing,
                )
            }
            Op::SetFaultEndpoint(thread, endpoint, budget) => {
                let (t, e) = (self.name(thread), endpoint.map(|e| self.name(e)));
                (
                    KernelCall::SetFaultEndpoint {
                        thread,
                        endpoint,
                        budget,
                    },
                    Box::new(move |k: &mut K, _: &mut Hw| k.set_fault_endpoint(t, e, budget)),
                    Note::Nothing,
                )
            }
            Op::BindNotification(thread, notification) => {
                let (t, n) = (self.name(thread), notification.map(|n| self.name(n)));
                (
                    KernelCall::BindNotification {
                        thread,
                        notification,
                    },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.bind_notification(t, n))),
                    Note::Nothing,
                )
            }
            Op::Faulted => (
                KernelCall::Faulted { budget: 4 },
                Box::new(move |k: &mut K, _: &mut Hw| {
                    let thread = k.current()?.ok_or(columen_abi::Error::NotConfigured)?;
                    // The kernel writes the count over the fifth
                    // word, whatever the entry code left there.
                    let mut said = tag;
                    said.words[4] = 0xbad;
                    k.faulted(thread, 4, said)
                }),
                Note::Nothing,
            ),
            Op::SetRoot(thread, cnode, budget) => {
                let (t, c) = (self.name(thread), self.name(cnode));
                (
                    KernelCall::SetRoot {
                        thread,
                        cnode,
                        budget,
                    },
                    Box::new(move |k: &mut K, _: &mut Hw| k.set_root(t, c, budget)),
                    Note::Nothing,
                )
            }
            Op::BindSched(thread, sched) => {
                let (t, sc) = (self.name(thread), self.name(sched));
                (
                    KernelCall::BindSched { thread, sched },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.bind_sched(t, sc))),
                    Note::Nothing,
                )
            }
            Op::SetReserve(thread, sched) => {
                let (t, sc) = (self.name(thread), sched.map(|sc| self.name(sc)));
                (
                    KernelCall::SetReserve { thread, sched },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.set_reserve(t, sc))),
                    Note::Nothing,
                )
            }
            Op::SetSecond(control, first, second) => {
                let (c, f) = (self.name(control), self.name(first));
                let to = second.map(|s| self.name(s));
                (
                    KernelCall::SetSecond {
                        control,
                        first,
                        second,
                    },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.set_second(c, f, to))),
                    Note::Nothing,
                )
            }
            Op::SetPriority(thread, level, authority) => {
                let (t, a) = (self.name(thread), self.name(authority));
                (
                    KernelCall::SetPriority {
                        thread,
                        level,
                        authority,
                    },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.set_priority(t, level, a))),
                    Note::Nothing,
                )
            }
            Op::SetSchedPriority(control, sched, level, most) => {
                let (c, sc) = (self.name(control), self.name(sched));
                (
                    KernelCall::SetSchedPriority {
                        control,
                        sched,
                        level,
                        most,
                    },
                    Box::new(move |k: &mut K, _: &mut Hw| {
                        done(k.set_sched_priority(c, sc, level, most))
                    }),
                    Note::Nothing,
                )
            }
            Op::UnbindSched(sched) => {
                let sc = self.name(sched);
                (
                    KernelCall::Unbind { sched },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.unbind_sched(sc))),
                    Note::Nothing,
                )
            }
            Op::Configure(control, sched, time) => {
                let (c, sc) = (self.name(control), self.name(sched));
                match self.cored().on {
                    Some(core) => (
                        KernelCall::ConfigureOn {
                            control,
                            sched,
                            time,
                            core,
                        },
                        Box::new(move |k: &mut K, _: &mut Hw| {
                            done(k.configure_sched_on(c, sc, time, u32::from(core)))
                        }),
                        Note::Nothing,
                    ),
                    None => (
                        KernelCall::Configure {
                            control,
                            sched,
                            time,
                        },
                        Box::new(move |k: &mut K, _: &mut Hw| done(k.configure_sched(c, sc, time))),
                        Note::Nothing,
                    ),
                }
            }
            Op::ConfigureBudget(control, sched, budget, period, core) => {
                let (c, sc) = (self.name(control), self.name(sched));
                (
                    KernelCall::ConfigureBudget {
                        control,
                        sched,
                        budget,
                        period,
                        core,
                    },
                    Box::new(move |k: &mut K, _: &mut Hw| {
                        done(k.configure_budget(c, sc, budget, period, u32::from(core)))
                    }),
                    Note::Nothing,
                )
            }
            Op::Resume(thread) => {
                let t = self.name(thread);
                (
                    KernelCall::ResumeThread { thread },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.resume(t))),
                    Note::Nothing,
                )
            }
            Op::Suspend(thread) => {
                let t = self.name(thread);
                (
                    KernelCall::Suspend { thread },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.suspend(t))),
                    Note::Nothing,
                )
            }
            Op::ReadRegisters(thread) => {
                let t = self.name(thread);
                (
                    KernelCall::ReadRegisters { thread },
                    Box::new(move |k: &mut K, hw: &mut Hw| {
                        let mut words = [0u64; 20];
                        k.read_registers(hw, t, &mut words)?;
                        registers_seen(0);
                        Ok(CP::Done)
                    }),
                    Note::Nothing,
                )
            }
            // As a caller's write is made: by the kernel's own code
            // for it, which makes the registers a thread's first. What
            // it must refuse, and what must be stored of the rest, the
            // harness says by itself: an address that is no user's in
            // the instruction pointer, the stack pointer or a base is
            // refused; of the flags a thread keeps those it may set,
            // and has the two that are always set.
            Op::WriteRegisters(thread, words) => {
                use columen_hal::registers as r;
                let t = self.name(thread);
                let given = r::from_words(&words).unwrap();
                let user = |n: usize| words[n] < 1 << 47;
                let ok = user(16) && user(r::STACK) && user(18) && user(19);
                let want = registers_made(words);
                let stopped = self.model.cap(thread).ok().flatten().map(|c| c.obj);
                let home = stopped.and_then(|o| self.headers.get(&o.0)).copied();
                (
                    KernelCall::WriteRegisters { thread, ok },
                    Box::new(move |k: &mut K, hw: &mut Hw| {
                        match columen_kernel::first::write_registers(k, hw, t, &given)? {
                            Ok(()) => assert!(ok, "{words:x?} were written"),
                            Err(refused) => {
                                assert!(!ok, "{words:x?} were refused: {refused:?}");
                                registers_seen(2);
                                return Err(columen_abi::Error::BadArgument.into());
                            }
                        }
                        // What the thread keeps now is what it was
                        // given, made a thread's: not what was given.
                        let area = k.registers_at(home.unwrap()).unwrap();
                        let stored: Vec<u64> = (0..20)
                            .map(|n| k.mem().load(area.word(n).unwrap()).unwrap())
                            .collect();
                        assert_eq!(stored, want, "what a write of registers stored");
                        registers_seen(1);
                        registers_seen(if want == words { 7 } else { 6 });
                        Ok(CP::Done)
                    }),
                    Note::Nothing,
                )
            }
            Op::Mint(src, dst, mask, badge) => {
                let (s, d) = (self.name(src), self.name(dst));
                (
                    KernelCall::Mint {
                        src,
                        dst,
                        mask,
                        badge,
                    },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.mint(s, d, rights(mask), badge))),
                    Note::Nothing,
                )
            }
            Op::Ask(what, on) => {
                let name = self.name(on);
                let want = self.word_said(what, on);
                (
                    match what {
                        Asked::Meeting => KernelCall::ReplyMeeting { reply: on },
                        Asked::Lost => KernelCall::ReplyLost { reply: on },
                        Asked::Interrupts(_) => KernelCall::InterruptTime { control: on },
                    },
                    Box::new(move |k: &mut K, _: &mut Hw| {
                        let said = match what {
                            Asked::Meeting => k.reply_meeting(name),
                            Asked::Lost => k.reply_lost(name),
                            Asked::Interrupts(core) => k.interrupt_time(name, core.into()),
                        }?;
                        assert_eq!(Some(said), want, "what {on:?} says of {what:?}");
                        Ok(CP::Done)
                    }),
                    Note::Nothing,
                )
            }
            Op::ReadFaults(thread) => {
                let t = self.name(thread);
                let want = self
                    .model
                    .cap(thread)
                    .ok()
                    .flatten()
                    .and_then(|c| self.model.faults_of(c.obj));
                (
                    KernelCall::ReadFaults { thread },
                    Box::new(move |k: &mut K, _: &mut Hw| {
                        let (heard, count) = k.read_faults(t)?;
                        let want = want.unwrap();
                        assert_eq!(heard, want.0, "whether a thread's faults are heard");
                        assert_eq!(count, want.1, "the faults a thread has had");
                        registers_seen(5);
                        Ok(CP::Done)
                    }),
                    Note::Nothing,
                )
            }
            Op::Consumed(sched) => {
                let s = self.name(sched);
                let held = self.model.cap(sched).ok().flatten();
                let want = held.and_then(|c| self.cored().joined.consumed(c.obj));
                let charged = held.and_then(|c| self.model.ran_on(c.obj));
                (
                    KernelCall::Consumed { sched },
                    Box::new(move |k: &mut K, _: &mut Hw| {
                        let said = k.consumed(s)?;
                        assert_eq!(Some(said), want, "the time a SchedContext was run on");
                        let (live, still) = CONSUMED.get();
                        let more = u64::from(charged.is_some_and(|c| said.0 > c.0));
                        CONSUMED.set((live + more, still + 1 - more));
                        if let Some(first) = said.4 {
                            pairs_seen(8 + usize::from(first));
                        }
                        Ok(CP::Done)
                    }),
                    Note::Nothing,
                )
            }
            // The calls of a thread: the caller is the thread the core
            // runs, which the kernel reads from the core and the model
            // from what it says the core runs. In the shapes the joined
            // model has: capabilities given away or copied with every
            // right a copy may have, anything accepted.
            Op::Call(_, via, items, into, accept, budget) => {
                let until = self.cored.as_deref().map_or(u64::MAX, |c| c.until);
                let [into] = into[..] else { return None };
                let plain = |g: &Give| matches!(g, Give::Move | Give::Copy(Rights::ALL));
                if items.len() > 3 || !items.iter().all(|(_, g)| plain(g)) {
                    return None;
                }
                let nth = |n: usize| items.get(n).map(|(a, g)| (*a, *g == Give::Move));
                let given: Vec<_> = items.iter().map(|(a, g)| (addr(*a), give(*g))).collect();
                (
                    KernelCall::Call {
                        via,
                        item: nth(0),
                        more: [nth(1), nth(2)],
                        into,
                        accept,
                        deadline: until,
                        budget,
                    },
                    Box::new(move |k: &mut K, _: &mut Hw| {
                        let caller = k.current()?.ok_or(columen_abi::Error::NotConfigured)?;
                        k.call_until(
                            caller,
                            addr(via),
                            &given,
                            (&[addr(into)], accepts(accept)),
                            budget,
                            (until, Some(tag)),
                        )
                    }),
                    Note::Nothing,
                )
            }
            Op::Recv(_, at, reply, slots, accept, budget) => {
                let until = self.cored.as_deref().map_or(u64::MAX, |c| c.until);
                let into = slots.first().copied()?;
                if slots.len() > 3 {
                    return None;
                }
                let taking: Vec<_> = slots.iter().map(|a| addr(*a)).collect();
                (
                    KernelCall::Recv {
                        at,
                        reply,
                        into,
                        more: [slots.get(1).copied(), slots.get(2).copied()],
                        accept,
                        deadline: until,
                        budget,
                    },
                    Box::new(move |k: &mut K, _: &mut Hw| {
                        let receiver = k.current()?.ok_or(columen_abi::Error::NotConfigured)?;
                        k.recv_until(
                            receiver,
                            (addr(at), addr(reply)),
                            (&taking, accepts(accept)),
                            budget,
                            until,
                        )
                    }),
                    Note::Nothing,
                )
            }
            Op::Reply(reply, items) => {
                let ([] | [(_, Give::Copy(Rights::ALL))]) = &items[..] else {
                    return None;
                };
                let item = items.first().map(|(s, _)| *s);
                let r = self.name(reply);
                let given: Vec<_> = items
                    .iter()
                    .map(|(s, g)| (self.name(*s), give(*g)))
                    .collect();
                (
                    KernelCall::Reply { reply, item, long },
                    Box::new(move |k: &mut K, _: &mut Hw| {
                        let from = k.current()?;
                        k.reply(r, &given, Some(tag), from).map(|_| CP::Done)
                    }),
                    Note::Nothing,
                )
            }
            Op::SendNow(via, items, budget) => {
                if !items.is_empty() {
                    return None;
                }
                let v = self.name(via);
                (
                    KernelCall::SendNow { via, budget, long },
                    Box::new(move |k: &mut K, _: &mut Hw| {
                        let from = k.current()?;
                        k.send_now(v, &[], budget, (Some(tag), from))
                    }),
                    Note::Nothing,
                )
            }
            Op::Signal(via) => {
                let v = self.name(via);
                (
                    KernelCall::Signal { via },
                    Box::new(move |k: &mut K, _: &mut Hw| k.signal(v).map(|_| CP::Done)),
                    Note::Nothing,
                )
            }
            // As the traps do it: the thread, its root, the capability.
            Op::SendAt(via) => (
                KernelCall::SendBy {
                    via,
                    budget: 4,
                    long,
                },
                Box::new(move |k: &mut K, _: &mut Hw| {
                    let thread = k.current()?.ok_or(columen_abi::Error::NotConfigured)?;
                    let root = k
                        .thread_root(thread)?
                        .ok_or(columen_abi::Error::NotConfigured)?;
                    let v = k.resolve(root, addr(via), columen_core::Reach::Use)?;
                    k.send_now(v, &[], 4, (Some(tag), Some(thread)))
                }),
                Note::Nothing,
            ),
            Op::SignalAt(at) => (
                KernelCall::SignalBy { at },
                Box::new(move |k: &mut K, _: &mut Hw| {
                    let thread = k.current()?.ok_or(columen_abi::Error::NotConfigured)?;
                    let root = k
                        .thread_root(thread)?
                        .ok_or(columen_abi::Error::NotConfigured)?;
                    let v = k.resolve(root, addr(at), columen_core::Reach::Use)?;
                    k.signal(v).map(|_| CP::Done)
                }),
                Note::Nothing,
            ),
            Op::CallUntil(via, deadline) => (
                KernelCall::CallUntil {
                    via,
                    deadline,
                    budget: 4,
                    long,
                },
                Box::new(move |k: &mut K, _: &mut Hw| {
                    let caller = k.current()?.ok_or(columen_abi::Error::NotConfigured)?;
                    k.call_until(
                        caller,
                        addr(via),
                        &[],
                        (&[], accepts(Accept::ANY)),
                        4,
                        (deadline, Some(tag)),
                    )
                }),
                Note::Nothing,
            ),
            // As the trap does it (`columen-kernel`'s `call.rs`): the
            // answer, whose `ReplyUsed` is not this thread's matter,
            // then the receive, whose outcome is the trap's.
            Op::ReplyRecv(by, at, deadline, item) => (
                KernelCall::ReplyRecv {
                    by,
                    at,
                    item,
                    deadline,
                    budget: 4,
                    long,
                },
                Box::new(move |k: &mut K, hw: &mut Hw| {
                    let thread = k.current()?.ok_or(columen_abi::Error::NotConfigured)?;
                    let root = k
                        .thread_root(thread)?
                        .ok_or(columen_abi::Error::NotConfigured)?;
                    let reply = k.resolve(root, addr(by), columen_core::Reach::Use)?;
                    let whole = give(Give::Copy(Rights::ALL));
                    let item = item
                        .map(|a| k.resolve_item(root, addr(a), whole).map(|s| (s, whole)))
                        .transpose()?;
                    let items = item.as_slice();
                    let whole = columen_core::Answered::Whole;
                    let nobody = columen_core::Answered::Nobody;
                    let answered = match k.reply(reply, items, Some(tag), Some(thread)) {
                        Ok(answered) => answered,
                        Err(columen_core::Stop::Refused(columen_abi::Error::ReplyUsed)) => nobody,
                        Err(e) => return Err(e),
                    };
                    // The server is told with how its receive ends
                    // (C-IPC-4, C-IPC-5, C-IPC-8).
                    if answered != whole {
                        k.tell_later(thread, answered)?;
                    }
                    let received = k.recv_until(
                        thread,
                        (addr(at), addr(by)),
                        (&[], accepts(Accept::ANY)),
                        4,
                        deadline,
                    );
                    if answered != whole && !matches!(received, Ok(CP::Done)) {
                        k.tell_later(thread, whole)?;
                    }
                    match received {
                        Err(columen_core::Stop::Refused(_)) if answered != nobody => {
                            hw.late += 1;
                            Ok(CP::Done)
                        }
                        other => other,
                    }
                }),
                Note::Nothing,
            ),
            Op::RecvUntil(at, reply, deadline) => (
                KernelCall::RecvUntil {
                    at,
                    reply,
                    deadline,
                    budget: 4,
                },
                Box::new(move |k: &mut K, _: &mut Hw| {
                    let receiver = k.current()?.ok_or(columen_abi::Error::NotConfigured)?;
                    k.recv_until(
                        receiver,
                        (addr(at), addr(reply)),
                        (&[], accepts(Accept::ANY)),
                        4,
                        deadline,
                    )
                }),
                Note::Nothing,
            ),
            Op::WaitUntil(at, deadline) => {
                if deadline == 0 {
                    return None;
                }
                (
                    KernelCall::WaitUntil { at, deadline },
                    Box::new(move |k: &mut K, _: &mut Hw| {
                        let waiter = k.current()?.ok_or(columen_abi::Error::NotConfigured)?;
                        k.wait_until(waiter, addr(at), deadline).map(|_| CP::Done)
                    }),
                    Note::Nothing,
                )
            }
            Op::Wait(_, at, block) => {
                if !block {
                    return None;
                }
                (
                    KernelCall::Wait { at },
                    Box::new(move |k: &mut K, _: &mut Hw| {
                        let waiter = k.current()?.ok_or(columen_abi::Error::NotConfigured)?;
                        k.wait_on(waiter, addr(at), true).map(|_| CP::Done)
                    }),
                    Note::Nothing,
                )
            }
            Op::MapTable(table, space, at) => {
                let (vaddr, level, index) = self.table_address(space, at);
                let call = match at {
                    TableAt::Top => KernelCall::MapTable { table, space },
                    TableAt::Lower => KernelCall::MapLowerTable { table, space },
                    TableAt::Under(t) => KernelCall::MapTableUnder {
                        table,
                        space,
                        under: self.slot_naming(t)?,
                    },
                };
                let (t, s) = (self.name(table), self.name(space));
                (
                    call,
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.map_table(t, s, vaddr, level))),
                    Note::Table(table, index, level),
                )
            }
            Op::UnmapTable(table) => {
                let t = self.name(table);
                (
                    KernelCall::UnmapTable { table },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.unmap_table(t))),
                    Note::Nothing,
                )
            }
            Op::Map(frame, space, under, access, grant) => {
                let (table, vaddr) = self.map_address(frame, space, under, access);
                let kernel_access = match access {
                    Access::Read => columen_abi::Access::Read,
                    Access::Write => columen_abi::Access::Write,
                    Access::Exec => columen_abi::Access::Exec,
                };
                let (f, s, g) = (
                    self.name(frame),
                    self.name(space),
                    grant.map(|g| self.name(g)),
                );
                (
                    KernelCall::MapIn {
                        frame,
                        space,
                        under: self.slot_naming(table)?,
                        access,
                        grant,
                    },
                    Box::new(move |k: &mut K, _: &mut Hw| {
                        done(k.map(f, s, vaddr, kernel_access, g))
                    }),
                    Note::Mapped(frame),
                )
            }
            Op::Endorse(frame, grant, dst) => {
                let (f, g, d) = (self.name(frame), self.name(grant), self.name(dst));
                (
                    KernelCall::Endorse { frame, grant, dst },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.endorse(f, g, d))),
                    Note::Nothing,
                )
            }
            Op::IssueHandler {
                control,
                untyped,
                device,
                span,
                core,
                dst,
            } => {
                let (c, u) = (self.name(control), self.name(untyped));
                let (v, d) = (self.name(device), self.name(dst));
                (
                    KernelCall::IssueHandler {
                        control,
                        untyped,
                        device,
                        span,
                        core,
                        dst,
                    },
                    Box::new(move |k: &mut K, _: &mut Hw| {
                        done(k.issue_handler(c, u, v, span, core, d))
                    }),
                    Note::Made(dst),
                )
            }
            Op::SetNotification(handler, notification) => {
                let (h, n) = (self.name(handler), self.name(notification));
                (
                    KernelCall::SetNotification {
                        handler,
                        notification,
                    },
                    Box::new(move |k: &mut K, hw: &mut Hw| done(k.set_notification(hw, h, n))),
                    Note::Nothing,
                )
            }
            Op::Ack(handler) => {
                let h = self.name(handler);
                (
                    KernelCall::Ack { handler },
                    Box::new(move |k: &mut K, hw: &mut Hw| k.ack(hw, h).map(|_| CP::Done)),
                    Note::Nothing,
                )
            }
            Op::IssueDevice(control, group, dst) => {
                let (c, d) = (self.name(control), self.name(dst));
                (
                    KernelCall::IssueDevice {
                        control,
                        group,
                        dst,
                    },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.issue_device(c, group, d))),
                    Note::Domain(dst),
                )
            }
            Op::Attach(domain, device) => {
                let (d, v) = (self.name(domain), self.name(device));
                let stands = self.paths();
                (
                    KernelCall::Attach { domain, device },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.attach(d, v, stands))),
                    Note::Nothing,
                )
            }
            Op::Detach(domain, device) => {
                let (d, v) = (self.name(domain), self.name(device));
                (
                    KernelCall::Detach { domain, device },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.detach_from(d, v))),
                    Note::Nothing,
                )
            }
            Op::MakeDomain(untyped, control, dst) => {
                let (u, c, d) = (self.name(untyped), self.name(control), self.name(dst));
                (
                    KernelCall::MakeDomain {
                        untyped,
                        control,
                        dst,
                    },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.make_dma_domain(u, c, d))),
                    Note::Domain(dst),
                )
            }
            Op::Bind(grant, space, dst) => {
                let (g, s, d) = (self.name(grant), self.name(space), self.name(dst));
                (
                    KernelCall::Bind { grant, space, dst },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.bind_grant(g, s, d))),
                    Note::Nothing,
                )
            }
            // In the model, any call that is refused stands for the
            // trap: one on a slot with nothing in it.
            Op::Probe(..) => {
                let frame = *self
                    .slots_where(|c| c.is_none_or(|c| c.kind != Kind::Frame))
                    .first()
                    .expect("a slot with no frame in it");
                (
                    KernelCall::Unmap { frame },
                    Box::new(move |_: &mut K, _: &mut Hw| {
                        panic!("a trap that is wrong on purpose is made by the trap code")
                    }),
                    Note::Nothing,
                )
            }
            Op::Unmap(frame) => {
                let f = self.name(frame);
                (
                    KernelCall::Unmap { frame },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.unmap(f))),
                    Note::Nothing,
                )
            }
            Op::SetTrapPage(space, frame, dispatch) => {
                let (s, f) = (self.name(space), self.name(frame));
                (
                    KernelCall::SetTrapPage {
                        space,
                        frame,
                        dispatch,
                    },
                    Box::new(move |k: &mut K, _: &mut Hw| {
                        done(k.set_trap_page(s, f, dispatch.then_some(TRAP_ENTRY)))
                    }),
                    Note::Trap(space, frame),
                )
            }
            Op::Seal(frame) => {
                let f = self.name(frame);
                (
                    KernelCall::Seal { frame },
                    Box::new(move |k: &mut K, _: &mut Hw| done(k.seal(f))),
                    Note::Nothing,
                )
            }
            _ => return None,
        })
    }

    /// One call by one core, in both. `None` if the core is waiting in
    /// the kernel (it makes no call) or the world does not do the call.
    /// A message call made as a trap: the registers as the ABI says
    /// a thread sets them, the trap from the thread's trap page, and
    /// the kernel's own trap code (`columen_kernel::call::entered`)
    /// over this harness's hardware. What it came to is read back
    /// from the thread's registers, as the thread would read it.
    fn trapped(&mut self, core: usize, op: &Op, tag: columen_core::Message) -> Result<Ran, Stop> {
        use columen_abi::x86_64::{CAPABILITY, INFO, SECOND, TIMEOUT, TRAP, WORDS};
        use columen_abi::Trap;
        let actor = self.actor.expect("a core that calls runs a thread");
        let thread = self.headers[&actor.0];
        assert_eq!(
            self.kernel.running(core as u32).unwrap().thread,
            Some(thread.at().raw())
        );
        let base = self.trap_base(core);
        let until = self.cored.as_deref().map_or(u64::MAX, |c| c.until);
        let mut r = columen_hal::registers::Registers {
            general: [0; 16],
            instruction: base + 2,
            flags: 2,
            fs_base: 0,
            gs_base: 0,
        };
        #[allow(clippy::type_complexity)]
        let mut named: Option<(Vec<(A, Give)>, Vec<A>, Accept, u32)> = None;
        let mut set = |which: columen_abi::x86_64::Register, word: u64| {
            r.general[usize::from(which.raw())] = word;
        };
        let message = |set: &mut dyn FnMut(columen_abi::x86_64::Register, u64)| {
            // Every register is set; those past the header's count
            // hold what is nobody's to see.
            set(INFO, tag.info);
            let counted = columen_abi::MessageInfo::from_raw(tag.info)
                .unwrap()
                .words();
            for (i, (which, word)) in WORDS.into_iter().zip(tag.words).enumerate() {
                let stale = 0x5eed_0000 + i as u64;
                set(
                    which,
                    if i < usize::from(counted) {
                        word
                    } else {
                        stale
                    },
                );
            }
        };
        match *op {
            Op::CallUntil(via, deadline) => {
                set(TRAP, Trap::Call.raw());
                set(CAPABILITY, addr(via).raw());
                set(TIMEOUT, deadline);
                message(&mut set);
            }
            Op::RecvUntil(at, reply, deadline) => {
                set(TRAP, Trap::Recv.raw());
                set(CAPABILITY, addr(at).raw());
                set(SECOND, addr(reply).raw());
                set(TIMEOUT, deadline);
            }
            Op::ReplyRecv(by, at, deadline, item) => {
                let whole = Give::Copy(Rights::ALL);
                let items = item.map(|a| (a, whole)).into_iter().collect();
                named = Some((items, Vec::new(), Accept::ANY, 0));
                set(TRAP, Trap::ReplyRecv.raw());
                set(CAPABILITY, addr(by).raw());
                set(SECOND, addr(at).raw());
                set(TIMEOUT, deadline);
                message(&mut set);
            }
            // With capabilities: those given are named in the
            // thread's message buffer, and so are the slots for
            // those that come.
            Op::Call(_, via, ref items, ref into, accept, budget) => {
                set(TRAP, Trap::Call.raw());
                set(CAPABILITY, addr(via).raw());
                set(TIMEOUT, until);
                message(&mut set);
                named = Some((items.clone(), into.clone(), accept, budget));
            }
            Op::Recv(_, at, reply, ref into, accept, budget) => {
                set(TRAP, Trap::Recv.raw());
                set(CAPABILITY, addr(at).raw());
                set(SECOND, addr(reply).raw());
                set(TIMEOUT, until);
                named = Some((Vec::new(), into.clone(), accept, budget));
            }
            Op::SendAt(via) => {
                set(TRAP, Trap::Send.raw());
                set(CAPABILITY, addr(via).raw());
                message(&mut set);
            }
            Op::SignalAt(at) => {
                set(TRAP, Trap::Signal.raw());
                set(CAPABILITY, addr(at).raw());
            }
            Op::WaitUntil(at, deadline) => {
                set(TRAP, Trap::Wait.raw());
                set(CAPABILITY, addr(at).raw());
                set(TIMEOUT, deadline);
            }
            Op::Probe(on, info, words, _) => {
                set(TRAP, Trap::Call.raw());
                set(CAPABILITY, addr(on).raw());
                set(TIMEOUT, until);
                set(INFO, info);
                for (which, word) in WORDS.into_iter().zip(words) {
                    set(which, word);
                }
            }
            // A method of an object: the `Call` trap on its
            // capability, the method as the label, and what it works
            // on in the words.
            ref other => {
                let (method, on, words) = self
                    .method_trap(other)
                    .unwrap_or_else(|| panic!("{other:?} has no trap here"));
                let info = columen_abi::MessageInfo::new(method.raw(), words.len() as u8, 0);
                set(TRAP, Trap::Call.raw());
                set(CAPABILITY, addr(on).raw());
                set(TIMEOUT, until);
                set(INFO, info.unwrap().raw());
                for (i, which) in WORDS.into_iter().enumerate() {
                    let stale = 0x5eed_0000 + i as u64;
                    set(which, words.get(i).copied().unwrap_or(stale));
                }
                self.cored.as_deref_mut().unwrap().methods_by_trap += 1;
                METHODS_SEEN.with_borrow_mut(|seen| *seen.entry(method.raw()).or_default() += 1);
            }
        }
        // A thread with a message buffer says there what it accepts
        // and into which slots: everything, into none, as the calls
        // the harness makes without the trap code say it.
        if let Some(frame) = self.model.thread_buffer(actor) {
            use columen_abi::buffer::{GIVEN, TAKEN, TAKING};
            let (items, into, accept, _) =
                named
                    .clone()
                    .unwrap_or((Vec::new(), Vec::new(), Accept::ANY, 0));
            // Every kind, those that do not exist among them, where
            // anything is accepted; the kinds named otherwise.
            let kinds = if accept.kinds == Kinds::ALL {
                (1 << 56) - 1
            } else {
                ALL_KINDS
                    .into_iter()
                    .filter(|k| accept.kinds.contains(*k))
                    .fold(0u64, |bits, k| bits | (1 << kind_of(k).raw()))
            };
            let taking =
                columen_abi::Taking::new(into.len() as u8, accept.moved, accept.owner, kinds);
            let mut words = vec![(TAKING, taking.unwrap().raw())];
            // The registers another thread is to have.
            if let Op::WriteRegisters(_, given) = op {
                words.extend((columen_abi::buffer::MESSAGE..).zip(*given));
            }
            for (i, (slot, give)) in items.iter().enumerate() {
                let how = match give {
                    Give::Move => columen_abi::Transfer::Give,
                    Give::Copy(mask) => columen_abi::Transfer::Copy(rights(*mask)),
                };
                words.push((GIVEN + 2 * i as u16, addr(*slot).raw()));
                words.push((GIVEN + 2 * i as u16 + 1, how.raw()));
            }
            for (i, slot) in into.iter().enumerate() {
                words.push((TAKEN + i as u16, addr(*slot).raw()));
            }
            let base = self.headers[&frame.0].body(self.kernel.mem()).unwrap();
            for (at, word) in words {
                let at = u64::from(at);
                columen_core::Mem::store(self.kernel.mem_mut(), base.word(at).unwrap(), word)
                    .unwrap();
                self.shadow.get_mut(&frame.0).unwrap()[at as usize] = word;
            }
        }
        let cored = self.cored.as_deref_mut().unwrap();
        cored.hw.steps = named.map_or(0, |(.., budget)| budget);
        for other in 0..CORES as u32 {
            assert!(self.kernel.has_started(other).unwrap(), "core {other}");
        }
        cored.hw.entering = core;
        cored.hw.now = self.kernel.now();
        cored.hw.under.as_mut().unwrap().machines[core].arrive(r);
        let was_there = thread.caps(self.kernel.mem()).unwrap() != 0;
        cored.by_trap += 1;
        cored.said = columen_core::Answered::Whole;
        cored.hw.told_answered.clear();
        trap_seen(0);
        both_paths(&self.kernel, core as u32, r);
        let went = entry("a trap", || {
            columen_kernel::call::entered(
                &mut self.kernel,
                &mut cored.hw,
                core as u32,
                CORES as u32,
                columen_kernel::trap::Entry::Call,
                |_, _| false,
            )
        })
        .map_err(Stop::Fault);
        cored.hw.steps = 0;
        let went = went?;
        self.went(core, went, (thread, base), was_there)
    }

    /// A `Call` trap that is wrong on purpose, by the thread `core`
    /// runs, before the call the walk has for it (review finding
    /// C-W-2): any capability address, any label, a method's or
    /// not, any count of words and any words. What the trap code
    /// must answer is worked out here from the model and the ABI's
    /// table of arguments, in the order the kernel's specification
    /// gives (§6.1.2, one order of errors): what is wrong with the
    /// capability's lookup, the slot empty, no method of that kind
    /// of object by that label, the shape of the message, a word
    /// that is no set of rights, the capability's own reach. A trap
    /// with none of those wrong is not made: what it would come to
    /// is the method's matter. One that is made is refused, with
    /// that error, and has changed nothing: the model is given a
    /// call that is refused in its place, and is compared with the
    /// kernel after it as after any step.
    fn probe(&mut self, core: usize) {
        use columen_abi::arguments::{layout, Reach as R, Word};
        use columen_abi::x86_64::WORDS;
        let actor = self.actor.expect("a thread makes the trap");
        let Some(root) = self.model.thread_root(actor) else {
            return;
        };
        let rng = &mut self.cored.as_deref_mut().unwrap().probe;
        if !rng.chance(30) {
            return;
        }
        let any = |rng: &mut Rng| A {
            via: rng.chance(25).then(|| rng.below(CN) as u16),
            index: rng.below(CN) as u16,
        };
        let mut on = any(rng);
        // Now and then a slot the thread can name that has nothing
        // in it, if there is one.
        if rng.chance(12) {
            let ways = std::iter::once(None).chain((0..CN as u16).map(Some));
            let named = ways.flat_map(|via| (0..CN as u16).map(move |index| A { via, index }));
            let empty: Vec<A> = named
                .filter(|a| {
                    let slot = self.model.resolve(root, *a, columen_model::Reach::Use);
                    slot.is_ok_and(|slot| self.model.cap(slot) == Ok(None))
                })
                .collect();
            if !empty.is_empty() {
                on = empty[rng.below(empty.len())];
            }
        }
        // And now and then a slot through a CNode capability that
        // has not every right, if the root holds one.
        if rng.chance(12) {
            let lesser: Vec<u16> = (0..CN as u16)
                .filter(|index| {
                    let held = self.model.slot_view(SlotRef {
                        cnode: root,
                        index: *index,
                    });
                    held.ok()
                        .and_then(|v| v.cap)
                        .is_some_and(|c| c.kind == Kind::CNode && c.rights != Rights::ALL)
                })
                .collect();
            if !lesser.is_empty() {
                on.via = Some(lesser[rng.below(lesser.len())]);
            }
        }
        // And of a thread without a message buffer, often one of the
        // methods that need it.
        use columen_abi::Method as M;
        let in_buffer = [
            M::ThreadReadRegisters,
            M::ThreadWriteRegisters,
            M::ThreadReadFaults,
            M::SchedContextConsumed,
        ];
        let bare = self.model.thread_buffer(actor).is_none();
        let asks = BARE_TOO.get() && bare && rng.chance(25);
        if asks {
            let has = |index: &u16| {
                let held = self.model.slot_view(SlotRef {
                    cnode: root,
                    index: *index,
                });
                held.ok()
                    .and_then(|v| v.cap)
                    .is_some_and(|c| matches!(c.kind, Kind::Thread | Kind::SchedContext))
            };
            let there: Vec<u16> = (0..CN as u16).filter(has).collect();
            if let Some(index) = rng.pick(&there) {
                on = A { via: None, index };
            }
        }
        // Mostly a method of the kind of object the capability is
        // of, with the count of words it takes: what is wrong is
        // then further in.
        let held = self
            .model
            .resolve(root, on, columen_model::Reach::Use)
            .ok()
            .and_then(|slot| self.model.cap(slot).ok().flatten())
            .map(|cap| kind_of(cap.kind));
        let own: Vec<columen_abi::Method> = columen_abi::Method::ALL
            .iter()
            .copied()
            .filter(|m| Some(m.object()) == held && (!asks || in_buffer.contains(m)))
            .collect();
        let method = match rng.below(10) {
            0..=5 if !own.is_empty() => Some(own[rng.below(own.len())]),
            6 | 7 => Some(columen_abi::Method::ALL[rng.below(columen_abi::Method::ALL.len())]),
            _ => None,
        };
        let label = method.map_or_else(|| rng.next() as u16 & 0x0fff, columen_abi::Method::raw);
        let fits = method
            .and_then(layout)
            .and_then(|row| (0..=WORDS.len() as u8).find(|count| row.takes(*count)));
        let count = match fits {
            Some(count) if rng.chance(70) => count,
            _ => rng.below(WORDS.len() + 1) as u8,
        };
        let caps = u8::from(rng.chance(25));
        let words: Vec<u64> = (0..WORDS.len())
            .map(|_| match rng.below(4) {
                0 | 1 => addr(any(rng)).raw(),
                2 => rng.below(16) as u64,
                _ => rng.next(),
            })
            .collect();
        let Some(info) = columen_abi::MessageInfo::new(label, count, caps) else {
            return;
        };
        // Now and then a word for the header with a bit turned, or
        // any word: no header if a reserved bit is set in it or a
        // count is over its limit, and then that is what is wrong
        // with the trap, before its capability is looked for.
        let raw = match rng.below(12) {
            0 => info.raw() ^ (1 << rng.below(64)),
            1 => rng.next(),
            _ => info.raw(),
        };
        let info = columen_abi::MessageInfo::from_raw(raw);
        let (label, count, caps) = info.map_or((0, 0, 0), |i| (i.label(), i.words(), i.caps()));
        let model_reach = |reach: R| match reach {
            R::Use => columen_model::Reach::Use,
            R::Place => columen_model::Reach::Place,
            R::Own => columen_model::Reach::Own,
            R::Remove => columen_model::Reach::Remove,
            R::Revoke => columen_model::Reach::Revoke,
            R::Take => columen_model::Reach::Take,
        };
        // What the trap must be refused for, or none.
        let expected: Option<&'static str> = (|| {
            let Some(info) = info else {
                return Some("BadArgument");
            };
            let slot = match self.model.resolve(root, on, columen_model::Reach::Use) {
                Ok(slot) => slot,
                Err(e) => return Some(model_error_name(e)),
            };
            let cap = match self.model.cap(slot) {
                Ok(Some(cap)) => cap,
                Ok(None) => return Some("EmptySlot"),
                Err(e) => return Some(model_error_name(e)),
            };
            // A capability whose object is being destroyed is none
            // to a caller; the model has no such capability in a
            // slot a thread can name, and the kernel is asked.
            let k = &self.kernel;
            let zombie = k
                .thread_root(self.headers[&actor.0])
                .ok()
                .flatten()
                .and_then(|root| k.resolve(root, addr(on), columen_core::Reach::Use).ok())
                .and_then(|name| k.slot(name).ok())
                .and_then(|at| k.cap(at).ok().flatten())
                .is_none_or(|c| c.zombie);
            if zombie {
                return Some("EmptySlot");
            }
            // A message call, and no method: not this probe's.
            if cap.kind == Kind::Endpoint {
                return None;
            }
            let Some(method) =
                columen_abi::Method::from_raw(label).filter(|m| m.object() == kind_of(cap.kind))
            else {
                return Some("BadMethod");
            };
            let Some(row) = layout(method).filter(|row| row.words.is_some()) else {
                return Some("Unsupported");
            };
            if caps != 0 || !row.takes(count) {
                return Some("BadArgument");
            }
            if !info.in_registers() {
                return Some("Unsupported");
            }
            for (i, word) in words.iter().enumerate().take(usize::from(count)) {
                let rights = u8::try_from(*word)
                    .ok()
                    .and_then(columen_abi::Rights::from_raw);
                if row.word(i) == Some(Word::Rights) && rights.is_none() {
                    return Some("BadArgument");
                }
            }
            if let Err(e) = self.model.resolve(root, on, model_reach(row.on)) {
                return Some(model_error_name(e));
            }
            // The methods that answer or are told in the caller's
            // message buffer, of a caller that has none.
            (bare && in_buffer.contains(&method)).then_some("NotConfigured")
        })();
        let Some(expected) = expected else {
            PROBES_SEEN.with_borrow_mut(|seen| *seen.entry("not made").or_default() += 1);
            return;
        };
        let words: [u64; 6] = words.try_into().expect("a word for each register");
        // Made as any call is, so that what an entry into the kernel
        // does beside the call (the core's timer, a thread that was
        // stopped before it trapped) is the model's too.
        let seen = TRAPS_SEEN.get();
        self.probing = true;
        let answer = self.call_on(core, &Op::Probe(on, raw, words, expected));
        self.probing = false;
        // The counts of what the walk's own traps came to are not
        // this trap's to raise.
        TRAPS_SEEN.set(seen);
        match answer {
            Some(JoinOutcome::Refused(_)) => {
                PROBES_SEEN.with_borrow_mut(|seen| *seen.entry(expected).or_default() += 1);
            }
            Some(JoinOutcome::Fault) | None => {
                PROBES_SEEN.with_borrow_mut(|seen| *seen.entry("not reached").or_default() += 1);
            }
            other => panic!("core {core}: a trap wrong on purpose came to {other:?}"),
        }
    }

    /// `op` on the capability with a right taken away, if it is on
    /// the thread that capability is of, some of the time.
    fn lesser(&mut self, op: &Op) -> Option<Op> {
        let (lesser, full) = self.lesser?;
        let swap = |t: SlotRef| (t == full).then_some(lesser);
        let op = match *op {
            Op::Resume(t) => Op::Resume(swap(t)?),
            Op::Suspend(t) => Op::Suspend(swap(t)?),
            Op::SetSpace(t, s) => Op::SetSpace(swap(t)?, s),
            Op::SetBuffer(t, f) => Op::SetBuffer(swap(t)?, f),
            Op::SetFaultEndpoint(t, e, budget) => Op::SetFaultEndpoint(swap(t)?, e, budget),
            Op::BindNotification(t, n) => Op::BindNotification(swap(t)?, n),
            Op::BindSched(t, s) => Op::BindSched(swap(t)?, s),
            Op::SetReserve(t, s) => Op::SetReserve(swap(t)?, s),
            Op::SetPriority(t, level, by) => Op::SetPriority(swap(t)?, level, by),
            _ => return None,
        };
        self.cored.as_deref_mut()?.probe.chance(50).then_some(op)
    }

    /// The method `op` is when the thread that makes it makes it by
    /// the `Call` trap, the address of the capability it is made on
    /// and the words of its message, as the ABI's table has them
    /// (`columen_abi::arguments`). None for an operation that is no
    /// such method here, or that names a slot the thread has no
    /// address for with the rights the method's row asks, or whose
    /// capability is not of the method's kind: those are made as
    /// before, without the trap code, since what the trap answers to
    /// them is the lookup's matter and not the method's.
    fn method_trap(&self, op: &Op) -> Option<(columen_abi::Method, A, Vec<u64>)> {
        use columen_abi::arguments::{Reach as R, Word, NO_SLOT};
        use columen_abi::Method as M;
        /// A word of the message as the operation gives it.
        enum Is {
            /// A slot, by an address.
            Slot(SlotRef),
            /// A slot of the CNode the call is made on, by its index.
            Within(SlotRef),
            /// Anything else.
            Word(u64),
        }
        use Is::{Slot, Within, Word as W};
        let actor = self.actor?;
        let root = self.model.thread_root(actor)?;
        let or_none = |s: &Option<SlotRef>| s.map_or(W(NO_SLOT), Slot);
        let buffered = self.model.thread_buffer(actor).is_some();
        let mask = |m: Rights| W(u64::from(rights(m).raw()));
        // `None` for the capability a call is made on: one to the
        // CNode the slot is in, by which the slot is reached.
        let (method, on, words): (M, Option<SlotRef>, Vec<Is>) = match *op {
            Op::Unmap(f) => (M::FrameUnmap, Some(f), vec![]),
            Op::Seal(f) => (M::FrameSeal, Some(f), vec![]),
            Op::UnmapTable(t) => (M::PageTableUnmap, Some(t), vec![]),
            Op::Resume(t) => (M::ThreadResume, Some(t), vec![]),
            Op::Suspend(t) => (M::ThreadSuspend, Some(t), vec![]),
            Op::UnbindSched(s) => (M::SchedContextUnbind, Some(s), vec![]),
            Op::SetSpace(t, s) => (M::ThreadSetSpace, Some(t), vec![Slot(s)]),
            Op::SetBuffer(t, f) => (M::ThreadSetIpcBuffer, Some(t), vec![Slot(f)]),
            Op::BindNotification(t, ref n) => {
                (M::ThreadBindNotification, Some(t), vec![or_none(n)])
            }
            Op::BindSched(t, s) => (M::ThreadBindSchedContext, Some(t), vec![Slot(s)]),
            Op::SetReserve(t, Some(s)) => (M::ThreadSetReserve, Some(t), vec![Slot(s)]),
            Op::SetPriority(t, level, by) => (
                M::ThreadSetPriority,
                Some(t),
                vec![W(level.into()), Slot(by)],
            ),
            // The trap code gives the call its own count of steps.
            Op::SetRoot(t, c, TRAP_STEPS) => (M::ThreadSetRoot, Some(t), vec![Slot(c)]),
            Op::SetFaultEndpoint(t, ref e, TRAP_STEPS) => {
                (M::ThreadSetFaultEndpoint, Some(t), vec![or_none(e)])
            }
            Op::Retype {
                untyped,
                kind,
                bits,
                ref dsts,
            } => {
                let words = [
                    W(u64::from(kind_of(kind).raw())),
                    W(kernel_bits(kind, bits).into()),
                ];
                let dsts = dsts.iter().map(|d| Slot(*d));
                let words = words.into_iter().chain(dsts).collect();
                (M::UntypedRetype, Some(untyped), words)
            }
            Op::Copy(from, to, m) => (M::CNodeCopy, None, vec![Slot(from), Within(to), mask(m)]),
            Op::CopyOwner(from, to, m) => (
                M::CNodeCopyOwner,
                None,
                vec![Slot(from), Within(to), mask(m)],
            ),
            Op::Mint(from, to, m, badge) => (
                M::CNodeMint,
                None,
                vec![Slot(from), Within(to), mask(m), W(badge)],
            ),
            Op::Move(from, to) => (M::CNodeMove, None, vec![Slot(from), Within(to)]),
            Op::Delete(s, TRAP_STEPS) => (M::CNodeDelete, None, vec![Within(s)]),
            Op::Revoke(s, TRAP_STEPS) => (M::CNodeRevoke, None, vec![Within(s)]),
            Op::MapTable(table, space, at) => {
                let (vaddr, level, _) = self.table_address(space, at);
                let of = self.model.slot_view(space).ok()?.cap?.kind;
                let method = if of == Kind::DmaDomain {
                    M::DmaDomainMapTable
                } else {
                    M::AddressSpaceMapTable
                };
                (
                    method,
                    Some(space),
                    vec![Slot(table), W(vaddr), W(level.into())],
                )
            }
            Op::Map(frame, space, under, access, ref grant) => {
                let (_, vaddr) = self.map_address(frame, space, under, access);
                let access = match access {
                    Access::Read => columen_abi::Access::Read,
                    Access::Write => columen_abi::Access::Write,
                    Access::Exec => columen_abi::Access::Exec,
                };
                let at = W(vaddr | u64::from(access.raw()));
                (
                    M::FrameMap,
                    Some(frame),
                    vec![Slot(space), at, or_none(grant)],
                )
            }
            Op::SetTrapPage(space, frame, dispatch) => {
                let entry = if dispatch {
                    TRAP_ENTRY.into()
                } else {
                    u64::MAX
                };
                (
                    M::AddressSpaceSetTrapPage,
                    Some(space),
                    vec![Slot(frame), W(entry)],
                )
            }
            Op::Endorse(frame, grant, dst) => (
                M::ExecGrantEndorse,
                Some(grant),
                vec![Slot(frame), Slot(dst)],
            ),
            Op::Bind(grant, space, dst) => {
                (M::ExecGrantBind, Some(grant), vec![Slot(space), Slot(dst)])
            }
            Op::MakeDomain(untyped, control, dst) => (
                M::IommuControlMakeDomain,
                Some(control),
                vec![Slot(untyped), Slot(dst)],
            ),
            Op::IssueDevice(control, group, dst) => (
                M::IommuControlIssueDevice,
                Some(control),
                vec![W(group.into()), Slot(dst)],
            ),
            Op::IssueHandler {
                control,
                untyped,
                device,
                span: (first, count),
                core,
                dst,
            } => {
                let span = [first, count, core].map(|n| W(n.into()));
                let words = [Slot(untyped), Slot(device)].into_iter().chain(span);
                let words = words.chain([Slot(dst)]).collect();
                (M::IrqControlIssueHandler, Some(control), words)
            }
            Op::SetNotification(h, n) => (M::IrqHandlerSetNotification, Some(h), vec![Slot(n)]),
            Op::Ack(h) => (M::IrqHandlerAck, Some(h), vec![]),
            Op::Attach(domain, device) => (M::DmaDomainAttach, Some(domain), vec![Slot(device)]),
            Op::Detach(domain, device) => (M::DmaDomainDetach, Some(domain), vec![Slot(device)]),
            // Time without an end, on the core the walk says.
            Op::Configure(control, sched, true) => {
                let core = self.cored().on?;
                let words = [columen_abi::ENDLESS, 0, core.into()].map(W);
                let words = std::iter::once(Slot(sched)).chain(words).collect();
                (M::SchedControlConfigure, Some(control), words)
            }
            Op::ConfigureBudget(control, sched, budget, period, core)
                if budget != columen_abi::ENDLESS =>
            {
                let words = [budget, period, core.into()].map(W);
                let words = std::iter::once(Slot(sched)).chain(words).collect();
                (M::SchedControlConfigure, Some(control), words)
            }
            Op::SetSecond(control, first, ref second) => (
                M::SchedControlSetSecond,
                Some(control),
                vec![Slot(first), or_none(second)],
            ),
            Op::SetSchedPriority(control, sched, level, most) => (
                M::SchedControlSetPriority,
                Some(control),
                vec![Slot(sched), W(level.into()), W(most.into())],
            ),
            Op::Ask(what, on) => {
                let (method, word) = match what {
                    Asked::Meeting => (M::ReplyMeeting, None),
                    Asked::Lost => (M::ReplyLost, None),
                    Asked::Interrupts(core) => (M::SchedControlInterruptTime, Some(core)),
                };
                let words = word.map(|core| W(core.into())).into_iter().collect();
                (method, Some(on), words)
            }
            // Those that use the caller's message buffer, of a
            // thread that has one.
            Op::ReadFaults(t) if buffered => (M::ThreadReadFaults, Some(t), vec![]),
            Op::Consumed(s) if buffered => (M::SchedContextConsumed, Some(s), vec![]),
            Op::ReadRegisters(t) if buffered => (M::ThreadReadRegisters, Some(t), vec![]),
            Op::WriteRegisters(t, _) if buffered => (M::ThreadWriteRegisters, Some(t), vec![]),
            _ => return None,
        };
        // An address the thread has for the slot, by which the model
        // lets it reach the slot as the method's row says: in its
        // root CNode, or through the first capability there that
        // leads to the slot's CNode and carries the rights. What
        // taking a capability out of its slot needs depends on the
        // capability too, so there the way has to carry every right.
        let every = |via: u16| {
            let held = self.model.slot_view(SlotRef {
                cnode: root,
                index: via,
            });
            held.is_ok_and(|v| v.cap.is_some_and(|c| c.rights == Rights::ALL))
        };
        let here = |s: SlotRef, reach: R| {
            let removes = matches!(reach, R::Remove | R::Revoke | R::Take);
            let reach = match reach {
                R::Use => columen_model::Reach::Use,
                R::Place => columen_model::Reach::Place,
                R::Own => columen_model::Reach::Own,
                R::Remove => columen_model::Reach::Remove,
                R::Revoke => columen_model::Reach::Revoke,
                R::Take => columen_model::Reach::Take,
            };
            let ways = std::iter::once(None).chain((0..CN as u16).map(Some));
            ways.filter(|via| !removes || via.is_none_or(every))
                .map(|via| A {
                    via,
                    index: s.index,
                })
                .find(|a| self.model.resolve(root, *a, reach) == Ok(s))
        };
        let layout = columen_abi::arguments::layout(method)?;
        let at = if let Some(on) = on {
            here(on, layout.on)?
        } else {
            // A capability in the thread's root to the CNode of the
            // slot the call changes.
            let slot = words.iter().find_map(|w| match w {
                Within(s) => Some(*s),
                _ => None,
            })?;
            let through = |via: &u16| {
                let way = A {
                    via: Some(*via),
                    index: slot.index,
                };
                every(*via) && self.model.resolve(root, way, columen_model::Reach::Take) == Ok(slot)
            };
            A {
                via: None,
                index: (0..CN as u16).find(through)?,
            }
        };
        let words: Option<Vec<u64>> = words
            .into_iter()
            .enumerate()
            .map(|(i, word)| match (word, layout.word(i)) {
                (Slot(s), Some(Word::Slot(r) | Word::SlotOrNone(r) | Word::Slots(r))) => {
                    here(s, r).map(|a| addr(a).raw())
                }
                (Within(s), Some(Word::Index(_))) => Some(u64::from(s.index) + 1),
                (W(word), Some(Word::Value | Word::Rights)) => Some(word),
                (W(NO_SLOT), Some(Word::SlotOrNone(_))) => Some(NO_SLOT),
                _ => panic!("{op:?} gives word {i} of {method:?} what the table has not"),
            })
            .collect();
        let words = words.filter(|w| w.len() <= columen_abi::x86_64::WORDS.len())?;
        let k = &self.kernel;
        let cap = k
            .thread_root(self.headers[&actor.0])
            .ok()
            .flatten()
            .and_then(|root| k.resolve(root, addr(at), columen_core::Reach::Use).ok())
            .and_then(|name| k.slot(name).ok())
            .and_then(|at| k.cap(at).ok().flatten())?;
        (!cap.zombie && cap.kind == method.object()).then_some((method, at, words))
    }

    /// `op` with the count of steps the trap code gives a call that
    /// is made in steps, where the thread can make it by its trap.
    fn as_a_trap(&self, op: &Op) -> Option<Op> {
        let op = match *op {
            Op::SetRoot(t, c, _) => Op::SetRoot(t, c, TRAP_STEPS),
            Op::SetFaultEndpoint(t, e, _) => Op::SetFaultEndpoint(t, e, TRAP_STEPS),
            Op::Delete(s, _) => Op::Delete(s, TRAP_STEPS),
            Op::Revoke(s, _) => Op::Revoke(s, TRAP_STEPS),
            _ => return None,
        };
        self.method_trap(&op).is_some().then_some(op)
    }

    /// The address of the trap page of the thread `core` runs.
    fn trap_base(&self, core: usize) -> u64 {
        self.trap_page_of(core)
            .expect("a thread that traps has a trap page")
    }

    /// The same, if it has one.
    fn trap_page_of(&self, core: usize) -> Option<u64> {
        let space = self.kernel.running(core as u32).unwrap().space;
        let space = self
            .headers
            .values()
            .find(|h| Some(h.at().raw()) == space)?;
        let page = space.trap_page(self.kernel.mem()).unwrap()?;
        Some(page.address)
    }

    /// Whether the calls of what `core` runs are made as traps: in a
    /// world of traps, those of a thread that has a trap page.
    fn by_traps(&self, core: usize) -> bool {
        self.cored().traps && self.actor.is_some() && self.trap_page_of(core).is_some()
    }

    /// A fault of the thread `core` runs, reported by the kernel's
    /// own code for it (`columen_kernel::call::faulted`): a page
    /// fault at `FAULT_AT`. Nothing is written to the thread's
    /// registers, so what the report came to is not the thread's to
    /// read: the model's outcome is taken, the comparison after the
    /// step holds the kernel to it, and what the trap code says of a
    /// thread nobody heard is held against the model here.
    fn fault_trapped(&mut self, core: usize, m: JoinOutcome) -> Result<Ran, Stop> {
        let actor = self.actor.expect("a core that faults runs a thread");
        let base = self.trap_base(core);
        let r = columen_hal::registers::Registers {
            general: [0; 16],
            instruction: base + FAULT_FROM,
            flags: 2,
            fs_base: 0,
            gs_base: 0,
        };
        let cored = self.cored.as_deref_mut().unwrap();
        cored.hw.entering = core;
        cored.hw.now = self.kernel.now();
        cored.hw.under.as_mut().unwrap().machines[core].arrive(r);
        trap_seen(12);
        let why = columen_kernel::call::Why::Processor {
            vector: 14,
            error: FAULT_ERROR,
            address: FAULT_AT,
        };
        let told = entry("a fault", || {
            columen_kernel::call::faulted(&mut self.kernel, &mut cored.hw, core as u32, why)
        })
        .map_err(Stop::Fault)?;
        use columen_kernel::call::Went;
        assert!(
            matches!(told.went, Went::Back | Went::Idle),
            "core {core}: the fault went {:?}",
            told.went
        );
        // Nobody heard it: it was done, and the thread does not wait
        // with its report.
        let waits = matches!(
            cored.joined.caps().wait_of(actor),
            Some(Wait::Calling { fault: true, .. } | Wait::Answering { fault: true, .. })
        );
        let unheard = m == JoinOutcome::Done && !waits;
        assert_eq!(
            told.unheard.map(|t| t.at().raw()),
            unheard.then(|| self.headers[&actor.0].at().raw()),
            "core {core}: a fault nobody heard"
        );
        trap_seen(if unheard { 13 } else { 14 });
        match m {
            JoinOutcome::Done => Ok(Ran::Done),
            JoinOutcome::Preempted => Ok(Ran::Preempted),
            JoinOutcome::Fault => Ok(Ran::Stopped),
            other => panic!("core {core}: the model says {other:?} of a fault"),
        }
    }

    /// What a trap came to, from where the trap code left the core
    /// and from the registers of the thread that made it.
    fn went(
        &mut self,
        core: usize,
        went: columen_kernel::call::Went,
        (thread, base): (Header, u64),
        was_there: bool,
    ) -> Result<Ran, Stop> {
        use columen_kernel::call::Went;
        let cored = self.cored.as_deref_mut().unwrap();
        cored.gone = false;
        match went {
            Went::Waiting(pending) => {
                cored.trapped[core] = Some((pending, thread, base));
                trap_seen(5);
                return Ok(Ran::Waiting);
            }
            Went::Back | Went::Idle => {}
            other => panic!("core {core}: the trap went {other:?}"),
        }
        // On the core still if the thread goes on; where the thread
        // keeps them otherwise.
        cored.hw.entering = core;
        let under = cored.hw.under.as_mut().unwrap();
        let r = match under.machines[core].registers_mut() {
            Some(r) => *r,
            // Another core took its last capability before the trap: it
            // is stopped, and its registers are nobody's.
            None if thread.caps(self.kernel.mem()).unwrap() == 0 => {
                cored.gone = was_there;
                trap_seen(if was_there { 35 } else { 4 });
                return Ok(Ran::Stopped);
            }
            None => {
                let kept = columen_hal::registers::area(self.kernel.mem(), thread).unwrap();
                let cpu = under.machines[core].cpu_mut();
                let words: Vec<u64> = (0..20u64)
                    .map(|i| {
                        let at = kept.raw() + i * 8;
                        *cpu.words.get(&at).expect("registers that were saved")
                    })
                    .collect();
                columen_hal::registers::from_words(&words).unwrap()
            }
        };
        // A thread that was stopped before its trap makes it again.
        if r.instruction == base {
            trap_seen(4);
            return Ok(Ran::Stopped);
        }
        assert_eq!(r.instruction, base + 2, "core {core}");
        let status = r.general[usize::from(columen_abi::x86_64::TRAP.raw())];
        cored.answers[core] = (
            r.general[usize::from(columen_abi::x86_64::INFO.raw())],
            r.general[usize::from(columen_abi::x86_64::WORDS[0].raw())],
        );
        // How the answer of a `ReplyRecv` went, said here beside the
        // error its receive ended with: whole, without what it
        // carried, or to nobody, and nothing else. With no error it
        // is the status of an answer the thread was handed in this
        // same entry, which the hardware saw.
        let marks = status & !0xffff_ffff;
        let status = status & 0xffff_ffff;
        let replied = marks & columen_abi::REPLIED != 0;
        let kept = columen_abi::REPLIED | columen_abi::CAPS_KEPT;
        let said = match marks {
            0 | columen_abi::REPLIED => columen_core::Answered::Whole,
            columen_abi::ANSWER_LOST => columen_core::Answered::Nobody,
            _ if marks == kept => columen_core::Answered::WithoutCapabilities,
            _ => panic!("core {core}: a status with the marks {marks:#x}"),
        };
        cored.said = columen_core::Answered::Whole;
        if status != 0 {
            cored.said = said;
            match said {
                columen_core::Answered::Whole => {}
                columen_core::Answered::WithoutCapabilities => trap_seen(27),
                columen_core::Answered::Nobody => trap_seen(33),
            }
        }
        let error = u16::try_from(status)
            .ok()
            .and_then(columen_abi::Error::from_raw);
        match (status, error) {
            (0, _) => {
                trap_seen(1);
                Ok(Ran::Done)
            }
            (_, Some(columen_abi::Error::Preempted)) => {
                trap_seen(3);
                Ok(Ran::Preempted)
            }
            // The answer went and the receive was refused: the call
            // was made.
            (_, Some(_)) if replied => {
                cored.hw.late += 1;
                trap_seen(7);
                Ok(Ran::Done)
            }
            (_, Some(e)) => {
                trap_seen(2);
                Err(Stop::Refused(e))
            }
            (_, None) => panic!("core {core}: status {status:#x}"),
        }
    }

    /// The one word the model, or for time the kernel's own count,
    /// says a method answers with.
    fn word_said(&self, what: Asked, on: SlotRef) -> Option<u64> {
        match what {
            Asked::Meeting => self.model.reply_meeting(on).ok(),
            Asked::Lost => self.model.reply_lost(on).ok(),
            Asked::Interrupts(core) => self.kernel.interrupts_spent(core.into()).ok(),
        }
    }

    /// What a method that was made by its trap must have answered
    /// with, from the model before it.
    fn words_said(&self, op: &Op) -> Said {
        let object = |s: SlotRef| self.model.cap(s).ok().flatten().map(|c| c.obj);
        match *op {
            Op::Ask(what, on) => self.word_said(what, on).map_or(Said::Nothing, Said::Word),
            Op::ReadFaults(t) => object(t)
                .and_then(|t| self.model.faults_of(t))
                .map_or(Said::Nothing, |(heard, count)| {
                    Said::Buffer(vec![count.into(), heard.into()])
                }),
            Op::Consumed(s) => object(s)
                .and_then(|s| self.cored().joined.consumed(s))
                .map_or(Said::Nothing, |(ran, left, emptied, forgiven, first)| {
                    let place = first.map_or(0, |first| if first { 1 } else { 2 });
                    Said::Buffer(vec![ran, left, emptied, forgiven, place])
                }),
            Op::ReadRegisters(t) => object(t).map_or(Said::Nothing, |t| Said::Kept(t, None)),
            Op::WriteRegisters(t, words) => object(t).map_or(Said::Nothing, |t| {
                Said::Kept(t, Some(registers_made(words)))
            }),
            _ => Said::Nothing,
        }
    }

    /// A method made by its trap is done: its answer is in the
    /// registers of the thread or in its message buffer, which is
    /// compared after the step as every buffer is.
    fn hear(&mut self, core: usize, op: &Op, said: Said) {
        let words = match said {
            Said::Nothing => return,
            Said::Word(want) => {
                let answer = self.cored().answers[core];
                let one = columen_abi::MessageInfo::new(0, 1, 0).unwrap().raw();
                assert_eq!(answer, (one, want), "the answer to {op:?} by core {core}");
                METHODS_ANSWERED.with(|n| n.set((n.get().0 + 1, n.get().1)));
                return;
            }
            Said::Buffer(words) => words,
            Said::Kept(thread, want) => {
                let area = self.kernel.registers_at(self.headers[&thread.0]).unwrap();
                let kept: Vec<u64> = (0..20)
                    .map(|n| self.kernel.mem().load(area.word(n).unwrap()).unwrap())
                    .collect();
                if let Some(want) = want {
                    assert_eq!(kept, want, "what a write of registers stored");
                    return;
                }
                kept
            }
        };
        let actor = self.actor.expect("a thread made the trap");
        let frame = self
            .model
            .thread_buffer(actor)
            .expect("a method that needs one");
        let from = usize::from(columen_abi::buffer::MESSAGE);
        self.shadow.get_mut(&frame.0).unwrap()[from..from + words.len()].copy_from_slice(&words);
        METHODS_ANSWERED.with(|n| n.set((n.get().0, n.get().1 + 1)));
    }

    /// The core looks again at a trap that waits.
    fn waited(
        &mut self,
        core: usize,
        (pending, thread, base): (columen_kernel::call::Pending, Header, u64),
    ) -> Result<Ran, Stop> {
        let cored = self.cored.as_deref_mut().unwrap();
        cored.hw.entering = core;
        cored.hw.now = self.kernel.now();
        trap_seen(6);
        let went = entry("a trap that waits", || {
            columen_kernel::call::waited(
                &mut self.kernel,
                &mut cored.hw,
                core as u32,
                CORES as u32,
                pending,
            )
        })
        .map_err(Stop::Fault)?;
        // It was there when it made the trap that waits.
        self.went(core, went, (thread, base), true)
    }

    /// [`World::call_on`], and for a call that reads or writes a
    /// thread's registers and is answered `Busy`: it is never so for
    /// good. Another core has them loaded and has been asked for
    /// them, by an interrupt; when the cores that were asked have
    /// served, the call is made again, and within as many rounds as
    /// a core can have records to answer first it is `Busy` no more.
    fn call_for_registers(&mut self, core: usize, op: &Op) -> Option<JoinOutcome> {
        let of_registers = matches!(op, Op::ReadRegisters(..) | Op::WriteRegisters(..));
        let asked = |w: &World| -> Vec<usize> {
            (0..CORES)
                .filter(|k| w.kernel.asked(*k as u32).unwrap())
                .collect()
        };
        let with_fault = match op {
            Op::ReadRegisters(t) | Op::WriteRegisters(t, _) => self
                .model
                .slot_view(*t)
                .ok()
                .and_then(|v| v.cap)
                .is_some_and(|c| {
                    matches!(
                        self.model.wait_of(c.obj),
                        Some(
                            Wait::Calling { fault: true, .. } | Wait::Answering { fault: true, .. }
                        )
                    )
                }),
            _ => false,
        };
        let mut before = (asked(self), self.cored().hw.interrupts);
        let mut answer = self.call_on(core, op);
        if !of_registers {
            return answer;
        }
        for _ in 0..=CORES {
            if answer != Some(JoinOutcome::Busy) {
                if with_fault && answer == Some(JoinOutcome::Done) {
                    registers_seen(9);
                }
                return answer;
            }
            let now = asked(self);
            assert!(
                now.iter().any(|k| *k != core),
                "{op:?} by core {core} is Busy and no core was asked"
            );
            // A core newly asked was interrupted for it.
            if now.iter().any(|k| !before.0.contains(k)) {
                assert!(self.cored().hw.interrupts > before.1, "asked and not told");
            }
            registers_seen(3);
            let mut in_a_call = false;
            for k in now {
                in_a_call |= self.cored().joined.is_waiting(k);
                assert!(self.serve(k), "core {k} was asked and had nothing to serve");
                assert!(!self.kernel.asked(k as u32).unwrap());
            }
            // A core that waits in a call of its own keeps what it
            // has loaded until that call is over: everyone answers,
            // and it is asked again.
            if in_a_call {
                registers_seen(8);
                self.settle();
            }
            before = (asked(self), self.cored().hw.interrupts);
            answer = self.call_on(core, op);
            if answer != Some(JoinOutcome::Busy) && answer.is_some() {
                registers_seen(4);
            }
        }
        panic!("{op:?} by core {core} stays Busy");
    }

    fn call_on(&mut self, core: usize, op: &Op) -> Option<JoinOutcome> {
        let again: Op;
        let mut op = op;
        // A core that waits makes no call, and neither does one that
        // has set its idle word.
        if self.cored().joined.is_waiting(core) || self.cored().joined.is_idle(core) {
            return None;
        }
        if let Op::PathMoved(group, moved) = op {
            self.path_moved(*group, *moved);
            return Some(JoinOutcome::Done);
        }
        self.serve_before(core);
        // Having answered, it may have found nothing to run.
        if self.cored().joined.is_idle(core) {
            return None;
        }
        self.actor = self.cored().joined.running(core);
        self.acting = Some(core);
        if self.by_traps(core) && !self.probing {
            self.probe(core);
            // The thread may have been stopped at that trap.
            if self.cored().joined.is_waiting(core) || self.cored().joined.is_idle(core) {
                return None;
            }
            self.actor = self.cored().joined.running(core);
            self.actor?;
            if let Some(lesser) = self.lesser(op) {
                self.probing = true;
                let answer = self.call_on(core, &lesser);
                self.probing = false;
                return answer;
            }
        }
        if self.by_traps(core) {
            if let Some(trap) = self.as_a_trap(op) {
                again = trap;
                op = &again;
            }
        }
        // Among cores the calls that may be long are those the
        // joined model can be told so of.
        let sender = match op {
            Op::CallUntil(..)
            | Op::SendNow(..)
            | Op::SendAt(..)
            | Op::Reply(..)
            | Op::ReplyRecv(..) => self.actor,
            _ => None,
        };
        let (mut tag, long) = self.tag([u64::MAX - 1, 4, 5, 6], sender);
        let traps = self.by_traps(core);
        let fault_by_trap = matches!(op, Op::Faulted) && traps;
        if matches!(op, Op::Faulted) {
            // A fault's message has the kernel's bit in its header
            // and the thread's count of faults as its fifth word.
            let had = self.actor.and_then(|t| self.model.faults_of(t));
            tag.info |= 1 << 32;
            tag.words[4] = u64::from(had.map_or(0, |(_, n)| n)) + 1;
            // Reported by the kernel's own code for it: the message
            // is the one that code writes for the fault the harness
            // gives it.
            if fault_by_trap {
                let info = columen_abi::MessageInfo::new(
                    columen_abi::Fault::Page.raw(),
                    columen_abi::fault::WORDS,
                    0,
                );
                tag.info = info.unwrap().raw() | columen_abi::FAULT_REPORT;
                let from = self.trap_base(core) + FAULT_FROM;
                tag.words = [from, FAULT_AT, FAULT_ERROR, 14, tag.words[4], 0];
            }
        }
        // A call or a receive with capabilities is a trap where the
        // thread has a message buffer to name them in; the header of
        // a call counts those it gives.
        let buffered = self.actor.and_then(|t| self.model.thread_buffer(t));
        let budgeted = matches!(op, Op::Call(.., budget) | Op::Recv(.., budget) if *budget > 0);
        let caps_by_trap = budgeted && traps && buffered.is_some();
        if let (true, Op::Call(_, _, items, ..)) = (caps_by_trap, op) {
            tag.info |= (items.len() as u64) << 24;
        }
        // An answer that carries a capability is a trap only of a
        // thread with a buffer to name it in.
        let carries = matches!(op, Op::ReplyRecv(.., Some(_)));
        let answer_by_trap = carries && traps && buffered.is_some();
        if answer_by_trap {
            tag.info |= 1 << 24;
        }
        let (call, kernel_side, note) = self.prepare(op, (tag, long))?;
        let on_reserve = self.actor.filter(|t| {
            let r = self.model.reserve_of(*t);
            r.is_some() && r == self.model.sched_of(*t)
        });
        let model_before = self.model.clone();
        let held_before = self.slots_where(|c| c.is_some());
        let empty_before = self.slots_where(|c| c.is_none());
        // How a `ReplyRecv`'s answer goes, asked of a copy of the
        // model: whole also where the trap is refused for it.
        let expected = match (op, self.actor) {
            (Op::ReplyRecv(by, _, _, item), Some(t)) => {
                let found = |a: A| {
                    let root = self.model.thread_root(t)?;
                    self.model.resolve(root, a, columen_model::Reach::Use).ok()
                };
                let whole = Give::Copy(Rights::ALL);
                let items: Option<Vec<_>> =
                    item.iter().map(|a| Some((found(*a)?, whole))).collect();
                match (found(*by), items) {
                    (Some(reply), Some(items)) => {
                        let mut copy = self.model.clone();
                        match copy.reply_from(long.then_some(t), reply, &items) {
                            Ok(a) => answered(a),
                            Err(Error::ReplyUsed) => columen_core::Answered::Nobody,
                            Err(_) => columen_core::Answered::Whole,
                        }
                    }
                    _ => columen_core::Answered::Whole,
                }
            }
            _ => columen_core::Answered::Whole,
        };
        let said = self.words_said(op);
        let kernel_before = self.kernel.clone();
        let registers_before = self.cored().joined.registers(core);
        let forgets_before = {
            let hw = &self.cored().hw;
            hw.forgets + hw.space_forgets + hw.device_forgets
        };
        let cored = self.cored.as_deref_mut().unwrap();
        cored.say(format!("core {core}: {op:?}"));
        let m = match cored.joined.step(JoinStep::Call { core, call }) {
            Ok(outcome) => outcome,
            Err(e) => panic!("the joined model: {e:?} on {op:?}"),
        };
        // A core that runs no thread has nothing that traps: the
        // call is refused as the harness makes it.
        // And the `Call` trap on a capability that is no endpoint is
        // a method of that object, by the label: no message call.
        // On one that is not found the trap refuses with what the
        // lookup found wrong, before anything the message call would
        // refuse for (a deadline of nought, say): there both must
        // refuse, and which error it is the model does not say.
        let mut unfound = false;
        let method = match (op, self.actor) {
            (Op::CallUntil(via, _) | Op::Call(_, via, ..), Some(actor)) => {
                let k = &self.kernel;
                let cap = k
                    .thread_root(self.headers[&actor.0])
                    .ok()
                    .flatten()
                    .and_then(|root| k.resolve(root, addr(*via), columen_core::Reach::Use).ok())
                    .and_then(|name| k.slot(name).ok())
                    .and_then(|at| k.cap(at).ok().flatten());
                unfound = cap.is_none_or(|c| c.zombie);
                cap.is_some_and(|c| !c.zombie && c.kind != ObjectType::Endpoint)
            }
            _ => false,
        };
        let method_by_trap = traps && self.method_trap(op).is_some();
        let cored = self.cored.as_deref_mut().unwrap();
        let by_trap = traps
            && !method
            && (!carries || answer_by_trap)
            && (caps_by_trap
                || method_by_trap
                || matches!(
                    op,
                    Op::Probe(..)
                        | Op::CallUntil(..)
                        | Op::RecvUntil(..)
                        | Op::ReplyRecv(..)
                        | Op::WaitUntil(..)
                        | Op::SendAt(..)
                        | Op::SignalAt(..)
                ));
        if by_trap {
            match op {
                Op::Call(_, _, items, ..) => trap_seen(if items.is_empty() { 18 } else { 16 }),
                Op::Recv(..) => trap_seen(17),
                Op::ReplyRecv(.., Some(_)) => trap_seen(26),
                Op::WaitUntil(..) => trap_seen(9),
                Op::SendAt(..) => trap_seen(10),
                Op::SignalAt(..) => trap_seen(11),
                _ => {}
            }
        }
        let k = if fault_by_trap {
            drop(kernel_side);
            self.fault_trapped(core, m)
        } else if by_trap {
            drop(kernel_side);
            self.trapped(core, op, tag)
        } else {
            entry("a call made directly", || {
                self.kernel
                    .run_with(core as u32, &mut cored.hw, kernel_side)
            })
        };
        let cored = self.cored.as_deref_mut().unwrap();
        // The trap code looks once at a call that waits before it
        // lets the lock go, and a core that looks answers the others
        // first (`retire`): in the model that is the core's serve,
        // right after its call.
        if by_trap && matches!(k, Ok(Ran::Waiting)) {
            match cored.joined.step(JoinStep::Serve { core }) {
                Ok(JoinOutcome::Stepped) => {
                    // An interrupt to look at its queue is spent
                    // here: it looks as it leaves the call.
                    cored.hw.told[core] = false;
                    cored.seen.served_in_trap += 1;
                    trap_seen(32);
                }
                Err(JoinError::NotEnabled) => {}
                other => panic!("{other:?} from the serve of a trap that waits"),
            }
        }
        // A call that took its own thread has no status anywhere:
        // what is left is the comparison after the step.
        let gone = by_trap && cored.gone;
        let k_answer: Result<JoinOutcome, &'static str> = match k {
            Ok(Ran::Stopped) if gone && matches!(m, JoinOutcome::Done | JoinOutcome::Preempted) => {
                Ok(m)
            }
            Ok(Ran::Done) => Ok(JoinOutcome::Done),
            Ok(Ran::Preempted) => Ok(JoinOutcome::Preempted),
            Ok(Ran::Waiting) => Ok(JoinOutcome::Waiting),
            Ok(Ran::Stopped) => Ok(JoinOutcome::Fault),
            Err(Stop::Refused(e)) => Err(error_name(e)),
            Err(Stop::Fault(f)) => panic!("the kernel stopped on {op:?} by core {core}: {f:?}"),
        };
        let m_answer: Result<JoinOutcome, &'static str> = match (m, op) {
            (JoinOutcome::Busy, _) => Err("Busy"),
            // The model was given a call that is refused in the
            // trap's place; what the trap is refused for was worked
            // out from the model before it.
            (JoinOutcome::Refused(_), Op::Probe(.., expected)) => Err(expected),
            (JoinOutcome::Refused(e), _) => Err(model_error_name(e)),
            (other, _) => Ok(other),
        };
        if let (true, Err(refused)) = (by_trap && method_by_trap, k_answer) {
            METHODS_REFUSED.with_borrow_mut(|seen| *seen.entry(refused).or_default() += 1);
        }
        // Also for a capability that is not found: the trap, the
        // kernel proper and the model have one order of errors
        // (C-L-13).
        assert_eq!(
            m_answer, k_answer,
            "model and kernel answer differently to {op:?} by core {core}"
        );
        // A `ReplyRecv` by trap says how its answer went exactly
        // when the model let the caller go with an error (C-IPC-4)
        // or held none (C-IPC-8): in the trap's status where the
        // receive ended there with an error, and else with the
        // answer the thread is handed, now or after its wait
        // (C-IPC-5). A trap refused for its answer says nothing. (Read
        // where the trap's status is there already: not after a call
        // that waited for other cores.)
        let ended = matches!(m, JoinOutcome::Done | JoinOutcome::Refused(_));
        if by_trap && matches!(op, Op::ReplyRecv(..)) && ended {
            let at = self.actor.and_then(|t| self.headers.get(&t.0)).copied();
            let told = at.map(|h| h.at().raw());
            let told = cored
                .hw
                .told_answered
                .iter()
                .filter(|(t, _)| Some(*t) == told)
                .map(|(_, a)| *a);
            let mut ways = vec![cored.said];
            ways.extend(at.map(|h| self.kernel.untold_of(h).unwrap()));
            ways.extend(told);
            ways.retain(|a| *a != columen_core::Answered::Whole);
            let want: Vec<_> = (expected != columen_core::Answered::Whole)
                .then_some(expected)
                .into_iter()
                .collect();
            assert_eq!(ways, want, "after {op:?} by core {core}");
        }
        // Capabilities that a trap moved or copied: the slots that
        // hold one are others after it.
        if by_trap && caps_by_trap {
            let held = cored.joined.caps().clone();
            let kept = held_before
                .iter()
                .filter(|s| held.slot_view(**s).is_ok_and(|v| v.cap.is_some()))
                .count();
            let count = |m: &S| {
                (0..OBJS as u16)
                    .filter_map(|o| m.obj_view(ObjId(o)).ok())
                    .map(|o| u64::from(o.caps))
                    .sum::<u64>()
            };
            let changed = kept < held_before.len() || count(&model_before) != count(&held);
            match op {
                Op::Call(..) if changed => trap_seen(19),
                Op::Recv(..) if changed => trap_seen(20),
                _ => {}
            }
            // With less than everything accepted: capabilities
            // taken all the same, and a call refused for it.
            let narrow = matches!(op, Op::Call(.., a, _) | Op::Recv(.., a, _) if *a != Accept::ANY);
            if narrow && changed {
                trap_seen(21);
            }
            // Two and three capabilities landed by one trap, and a
            // call with two or more that was refused.
            let landed = empty_before
                .iter()
                .filter(|s| held.slot_view(**s).is_ok_and(|v| v.cap.is_some()))
                .count();
            if landed >= 2 {
                trap_seen(landed.min(3) + 21);
            }
            if matches!(op, Op::Call(_, _, items, ..) if items.len() >= 2) && k_answer.is_err() {
                trap_seen(25);
            }
            if k_answer == Err("NotAccepted") {
                trap_seen(22);
            }
        }
        if let (true, Op::SendAt(..), Err(why)) = (by_trap, op, k_answer) {
            SENDS_REFUSED.with(|all| *all.borrow_mut().entry(why).or_default() += 1);
        }
        if by_trap && unfound {
            cored.unfound += 1;
            trap_seen(8);
        }
        cored.say(format!("  {m:?}"));
        cored.seen.calls += 1;
        if let Some(t) = on_reserve {
            let after = cored.joined.caps();
            let (now, reserve) = (after.sched_of(t), after.reserve_of(t));
            let receiving = matches!(after.wait_of(t), Some(Wait::Receiving { .. }));
            let moved = now.is_some() && now != reserve && reserve.is_some();
            let far = moved && after.home_of(t).map(usize::from) != Some(core);
            let refused = matches!(op, Op::CallUntil(..)) && m_answer == Err("NotConfigured");
            for (n, did) in [now.is_none() && receiving, moved, far, refused]
                .into_iter()
                .enumerate()
            {
                self.seen.reserve_did[n] += u64::from(did);
            }
        }
        if m == JoinOutcome::Waiting {
            match op {
                Op::Attach(..) => cored.seen.attach_waited += 1,
                Op::Detach(..) => cored.seen.detach_waited += 1,
                Op::MapTable(_, _, TableAt::Top) => cored.seen.top_waited += 1,
                _ => {}
            }
        }
        match m {
            JoinOutcome::Waiting => {
                cored.seen.waited += 1;
                let hw = &cored.hw;
                if hw.forgets + hw.space_forgets + hw.device_forgets == forgets_before {
                    cored.seen.nothing_told += 1;
                }
            }
            JoinOutcome::Busy => {
                let kind = match op {
                    Op::Seal(..) => "Seal",
                    Op::Map(_, _, _, Access::Exec, _) => "Map to run",
                    Op::Map(..) => "Map to write",
                    Op::MapTable(..) => "MapTable",
                    Op::SetBuffer(..) => "SetBuffer",
                    Op::Retype { .. } | Op::MakeDomain(..) => "Retype",
                    Op::IssueDevice(..) => "IssueDevice",
                    Op::IssueHandler { .. } => "IssueHandler",
                    Op::ReadRegisters(..) | Op::WriteRegisters(..) => "registers",
                    other => panic!("Busy from {other:?}"),
                };
                *cored.seen.busy.entry(kind).or_default() += 1;
            }
            _ => {}
        }
        // A refused call changed nothing, but for what a core does at
        // every exit: registers of a thread that is gone are dropped.
        // And a call for registers that another core has loaded
        // wrote that it asked for them.
        let asks =
            m == JoinOutcome::Busy && matches!(op, Op::ReadRegisters(..) | Op::WriteRegisters(..));
        let same = cored.joined.registers(core) == registers_before;
        if m_answer.is_err() && same && !cored.ready && !asks {
            assert!(
                self.kernel == kernel_before,
                "the kernel's memory changed on a refused {op:?}"
            );
        }
        cored.seen.stopped_at_entry += u64::from(m == JoinOutcome::Fault);
        self.model = self.cored().joined.caps().clone();
        self.seen.zero_steps +=
            u64::from(matches!(op, Op::Retype { .. }) && m == JoinOutcome::Preempted);
        if by_trap && m == JoinOutcome::Done {
            self.hear(core, op, said);
        }
        self.carry(op, &model_before, tag);
        // A call that only makes something waits too, when it finds a
        // thread on another core that can no longer run there: what it
        // made is made.
        if matches!(m, JoinOutcome::Done | JoinOutcome::Waiting) {
            match note {
                Note::Nothing => {}
                Note::Trap(space, frame) => self.note_trap(space, frame),
                Note::Made(d) => self.note_made(d),
                Note::Domain(d) => {
                    let obj = self.model.slot_view(d).unwrap().cap.unwrap().obj;
                    let h = self.kernel.cap(self.slot_at(d)).unwrap().unwrap().object;
                    self.old_headers.remove(&h.at().raw());
                    assert!(self.headers.insert(obj.0, h).is_none());
                }
                Note::Table(table, index, level) => {
                    let Op::MapTable(_, space, _) = op else {
                        unreachable!()
                    };
                    let obj = self.model.slot_view(table).unwrap().cap.unwrap().obj;
                    self.index_of.insert(obj.0, index);
                    let dma =
                        self.model.slot_view(*space).unwrap().cap.unwrap().kind == Kind::DmaDomain;
                    self.form_of.insert(obj.0, (dma, level));
                }
                Note::Mapped(frame) => {
                    let v = self.model.slot_view(frame).unwrap();
                    let (m, born) = (v.mapping.unwrap(), v.mapping_born.unwrap().1);
                    let bits = self.model.obj_view(v.cap.unwrap().obj).unwrap().bits;
                    let pages = if bits == 21 { 1 } else { 1u64 << (bits - 12) };
                    let record = self
                        .slot_at(frame)
                        .mapping(self.kernel.mem())
                        .unwrap()
                        .unwrap();
                    let again = self
                        .place_of
                        .insert((v.born, m.table.0, born, m.access), record.index)
                        .is_some_and(|old| old == record.index);
                    for k in 0..pages {
                        assert!(
                            self.used.insert((m.table.0, born, record.index + k)) != again,
                            "an address used twice"
                        );
                    }
                }
            }
        }
        self.history.push(op.clone());
        self.after_step(&format!("{op:?} by core {core}"));
        Some(m)
    }

    /// The checks after every step of a world with cores.
    fn after_step(&mut self, what: &str) {
        {
            let at_once = (0..CORES)
                .filter(|k| self.cored().joined.running(*k).is_some())
                .count();
            let (steps, two) = TOGETHER.get();
            TOGETHER.set((steps + 1, two + u64::from(at_once >= 2)));
        }
        // Every answer handed over came with the words of whoever
        // the thread met or was answered by, and of nobody else; an
        // error came with none.
        let hw = &mut self.cored.as_deref_mut().unwrap().hw;
        for (thread, well, has) in std::mem::take(&mut hw.delivered) {
            let due = hw.due.remove(&thread);
            if well {
                assert_eq!(has, due, "the words of an answer after {what}");
            } else {
                assert_eq!(has, None, "words with an error after {what}");
            }
            hw.words += u64::from(has.is_some());
        }
        if let Err(broken) = self.cored().joined.check() {
            self.dump();
            let why = self.cored().joined.caps().check();
            panic!("the joined model's invariants broke after {what}: {broken:?} ({why:?})");
        }
        self.model = self.cored().joined.caps().clone();
        self.compare_cores(what);
        self.compare(what);
        // With queues a core is given a thread at the end of whatever
        // it did. One that goes on in another address space than the
        // last it ran in has thrown away what its predictors learned
        // there (hardware layer design §3).
        if self.cored().ready {
            for core in 0..CORES {
                let space = self.kernel.running(core as u32).unwrap().space;
                let cored = self.cored.as_deref_mut().unwrap();
                let Some(under) = cored.hw.under.as_mut() else {
                    continue;
                };
                if space.is_none() || under.last_space[core] == space {
                    continue;
                }
                under.barriers_asked += 1;
                assert!(
                    under.barriers[core] > under.barriers_then[core],
                    "core {core} went into another address space with its predictors as they were"
                );
                under.barriers_then[core] = under.barriers[core];
                under.last_space[core] = space;
            }
        }
    }

    /// The entry the hardware reads for a translation of the model's.
    fn entry_for(&self, t: &columen_model::Translation) -> u64 {
        let mem = self.kernel.mem();
        let (fh, place) = self.object_of(t.frame);
        let body = fh.body(mem).unwrap().raw() + place.map_or(0, |p| p.offset);
        let mut flags = match (t.dma, t.access) {
            (false, Access::Read) => (1u64 << 63) | 5,
            (false, Access::Write) => (1u64 << 63) | 7,
            (false, Access::Exec) => 5,
            (true, Access::Read) => (1 << 61) | 1,
            (true, Access::Write) => (3 << 61) | 1,
            (true, Access::Exec) => panic!("a device runs nothing"),
        };
        if t.uncached {
            flags |= 0x18;
        }
        let bits = self.model.obj_view(t.frame).unwrap().bits;
        if bits == 21 && !t.dma {
            flags |= 0x80;
        }
        // The last page of the frame is the one the harness loads.
        let last = if bits == 21 { 0 } else { (1u64 << bits) - 4096 };
        (body + last) | flags
    }

    /// What the processors, the IOMMU and the kernel's records hold,
    /// against the joined model.
    fn compare_cores(&mut self, after: &str) {
        let cored = self.cored();
        let (j, hw) = (&cored.joined, &cored.hw);
        let same = |t: Option<columen_model::Translation>, h: Option<Held>, ctx: &str| match (t, h)
        {
            (None, None) => {}
            (Some(t), Some(h)) => {
                let entry = self.entry_for(&t);
                assert_eq!(
                    (h.space, h.table, h.entry),
                    (
                        self.headers[&t.space.0].at().raw(),
                        self.headers[&t.table().0].at().raw(),
                        entry
                    ),
                    "{ctx}: {t:?} against {h:?}"
                );
            }
            (t, h) => panic!("{ctx}: the model holds {t:?}, the hardware {h:?}"),
        };
        let pointer = |m: Option<(ObjId, ObjId)>, p: Option<Pointer>, ctx: &str| {
            assert_eq!(
                m.map(|(s, t)| (self.headers[&s.0].at().raw(), self.headers[&t.0].at().raw())),
                p.map(|p| (p.space, p.table)),
                "{ctx}"
            );
        };
        let mut largest = 0;
        let mut asked = 0;
        let (mut named, mut dead) = (0u64, 0u64);
        for core in 0..CORES {
            let ctx = format!("core {core} after {after}");
            for (t, h) in j.tlb(core).into_iter().zip(hw.tlbs[core]) {
                same(t, h, &ctx);
            }
            pointer(j.walk(Some(core)), hw.walks[core], &ctx);
            let r = self.kernel.record(core as u32).unwrap();
            assert_eq!(r.posted, j.is_waiting(core), "record: {ctx}");
            // Entry by entry: the same objects, named as the same
            // things. A frame of device memory is named by its region.
            let mut kernel_names: HashMap<columen_core::Named, usize> = HashMap::new();
            for i in 0..r.entries {
                *kernel_names
                    .entry(self.kernel.record_entry(core as u32, i).unwrap())
                    .or_default() += 1;
            }
            let mut model_names: HashMap<columen_core::Named, usize> = HashMap::new();
            for id in 0..OBJS as u16 {
                let (space, table, live, dead) = j.record_names(core, ObjId(id));
                let handler = j.record_unbinds(core, ObjId(id));
                if !(space || table || handler || live + dead > 0) {
                    continue;
                }
                let of = self.object_of(ObjId(id)).0.at().raw();
                if handler {
                    model_names.insert(columen_core::Named::Handler(of), 1);
                }
                if space {
                    model_names.insert(columen_core::Named::Space(of), 1);
                }
                if table {
                    model_names.insert(columen_core::Named::Table(of), 1);
                }
                for (placed, n) in [(true, live), (false, dead)] {
                    if n > 0 {
                        *model_names
                            .entry(columen_core::Named::Mapping { of, placed })
                            .or_default() += n;
                    }
                }
            }
            assert_eq!(kernel_names, model_names, "what the record names: {ctx}");
            assert_eq!(
                usize::from(r.entries),
                j.record_weight(core).unwrap_or(0),
                "how much the record names: {ctx}"
            );
            for party in 0..CORES {
                assert_eq!(
                    r.waiting >> party & 1 == 1,
                    j.waits_for(core, Some(party)),
                    "core {party} answered: {ctx}"
                );
            }
            assert_eq!(r.waiting >> CORES << CORES, r.waiting & (1 << 63), "{ctx}");
            assert_eq!(
                r.waiting >> 63 == 1,
                j.waits_for(core, None),
                "IOMMU: {ctx}"
            );
            largest = largest.max(r.entries);
            asked += r.waiting >> 63;
            // What the core runs, and the threads its record names.
            let raw = |o: Option<ObjId>| o.map(|o| self.object_of(o).0.at().raw());
            let run = self.kernel.running(core as u32).unwrap();
            assert_eq!(run.thread, raw(j.running(core)), "runs: {ctx}");
            assert_eq!(run.space, raw(j.root_of(core)), "runs in: {ctx}");
            assert_eq!(run.root, raw(j.loaded_root(core)), "walks from: {ctx}");
            assert_eq!(run.registers, raw(j.registers(core)), "registers: {ctx}");
            assert_eq!(hw.roots[core], run.root, "the root loaded: {ctx}");
            // What a core walks from reaches the kernel, whatever has
            // become of the table since the core loaded it.
            if let Some(root) = hw.roots[core] {
                let root = *self
                    .headers
                    .values()
                    .find(|h| h.at().raw() == root)
                    .unwrap();
                for i in 0..KERNEL_HALF_WORDS {
                    assert_eq!(
                        root.entry(self.kernel.mem(), 256 + i).unwrap(),
                        kernel_entry(i),
                        "kernel entry {i} of the loaded root: {ctx}"
                    );
                }
            }
            assert_eq!(hw.registers[core], run.registers, "loaded: {ctx}");
            // The core's queue of ready threads, in its order, its
            // idle word and the interrupt on its way to it.
            let mut queue = Vec::new();
            let mut next = self.kernel.ready_head(core as u32).unwrap();
            while let Some(t) = next {
                assert!(queue.len() < OBJS, "a queue with no end: {ctx}");
                queue.push(t.at().raw());
                next = self.kernel.ready_after(t).unwrap();
            }
            let mut wanted: Vec<_> = (0..OBJS as u16)
                .filter_map(|id| match j.caps().turn_of(ObjId(id)) {
                    Some((at, turn)) if usize::from(at) == core => {
                        let (level, _) = j.caps().priority_of(ObjId(id)).unwrap();
                        let first = (Reverse(level), turn);
                        Some((first, self.headers[&id].at().raw()))
                    }
                    _ => None,
                })
                .collect();
            wanted.sort_unstable();
            let wanted: Vec<u64> = wanted.into_iter().map(|(_, t)| t).collect();
            assert_eq!(queue, wanted, "the queue of ready threads: {ctx}");
            for id in (0..OBJS as u16).map(ObjId) {
                if j.caps().obj_view(id).unwrap().kind == Some(Kind::Thread) {
                    let had = j.caps().had_turn(id);
                    let kernels = self.kernel.had_turn(self.headers[&id.0]).unwrap();
                    assert_eq!(kernels, had, "{id:?} had its turn: {ctx}");
                    HAD_TURN.set(HAD_TURN.get() + u64::from(had));
                }
            }
            let level = |t: Option<ObjId>| t.and_then(|t| j.caps().priority_of(t)).map(|p| p.0);
            let head = j.caps().head_of(core as u8);
            if level(j.running(core)) > level(head) && head.is_some() {
                levels_seen(0);
            }
            if j.is_idle(core) && head.is_some() && !j.is_told(core) {
                levels_seen(1);
            }
            assert_eq!(
                self.kernel.is_idle(core as u32).unwrap(),
                j.is_idle(core),
                "idle: {ctx}"
            );
            assert_eq!(hw.told[core], j.is_told(core), "told: {ctx}");
            assert_eq!(
                self.kernel.asked(core as u32).unwrap(),
                j.is_asked(core),
                "asked for its registers: {ctx}"
            );
            // The timers: where each stands, what it is set for as
            // the kernel keeps it and as the hardware was told, and
            // who has been told to set it again.
            assert_eq!(
                self.kernel.timer_of(core as u32).unwrap(),
                j.caps().timer_of(core as u8),
                "the earliest deadline: {ctx}"
            );
            assert_eq!(
                self.kernel.wants(core as u32).unwrap(),
                j.wants(core),
                "what the timer is to be set for: {ctx}"
            );
            assert_eq!(
                self.kernel.uncounted(core as u32).unwrap(),
                j.uncounted(core),
                "the counts that are not the thread's: {ctx}"
            );
            assert_eq!(
                self.kernel.endless_on(core as u32).unwrap(),
                j.caps().endless_on(core as u8) as u64,
                "how many have time without an end there: {ctx}"
            );
            assert_eq!(
                self.kernel.armed(core as u32).unwrap(),
                j.armed(core),
                "the timer as the kernel keeps it: {ctx}"
            );
            assert_eq!(hw.armed[core], j.armed(core), "the timer: {ctx}");
            assert_eq!(hw.retime[core], j.is_retimed(core), "retime: {ctx}");
            // The handler each of the core's vectors is for, and the
            // interrupts on their way to it.
            for vector in 0..VECTORS {
                assert_eq!(
                    self.kernel
                        .vector_names(core as u32, vector)
                        .unwrap()
                        .map(|(at, _)| at),
                    raw(j.vector_names(core, vector)),
                    "vector {vector}: {ctx}"
                );
                assert_eq!(
                    hw.flying[core] >> vector & 1 == 1,
                    j.is_flying(core, vector),
                    "on its way to vector {vector}: {ctx}"
                );
            }
            let kernel_threads: HashSet<u64> = (0..r.threads)
                .map(|i| self.kernel.record_thread(core as u32, i).unwrap())
                .collect();
            assert_eq!(kernel_threads.len(), usize::from(r.threads), "{ctx}");
            let model_threads: HashSet<u64> = (0..OBJS as u16)
                .filter(|id| j.record_stops(core, ObjId(*id)))
                .map(|id| self.object_of(ObjId(id)).0.at().raw())
                .collect();
            let who = |raw: &u64| {
                let found = self.headers.iter().find(|(_, h)| h.at().raw() == *raw);
                found.map(|(id, _)| (*id, self.model.obj_view(ObjId(*id)).unwrap().caps))
            };
            assert_eq!(
                kernel_threads,
                model_threads,
                "threads named: {ctx}; the kernel's are {:?}, cores run {:?} with registers {:?}",
                kernel_threads.iter().map(who).collect::<Vec<_>>(),
                (0..CORES).map(|c| j.running(c)).collect::<Vec<_>>(),
                (0..CORES).map(|c| j.registers(c)).collect::<Vec<_>>(),
            );
            named += kernel_threads.len() as u64;
            dead += (0..OBJS as u16)
                .filter(|id| j.record_stops(core, ObjId(*id)))
                .filter(|id| self.model.obj_view(ObjId(*id)).is_ok_and(|o| o.caps == 0))
                .count() as u64;
        }
        let ctx = format!("the IOMMU after {after}");
        for (t, h) in j.device_tlb().into_iter().zip(hw.iotlb) {
            same(t, h, &ctx);
        }
        // The interrupt tables say what the handlers are bound to,
        // for those that deliver; and what the IOMMU remembers of an
        // entry that says otherwise now, it has been told to forget.
        for group in 0..GROUPS as u16 {
            for index in 0..columen_core::IRQ_ENTRIES {
                let wanted = j
                    .caps()
                    .handler_for(group, index)
                    .and_then(|h| j.caps().irq_of(h))
                    .map(|i| (i.core, i.vector));
                assert_eq!(
                    hw.irq_table.get(&(group, index)).copied(),
                    wanted,
                    "entry {index} of group {group}: {ctx}"
                );
            }
        }
        for ((group, index), to) in &hw.irq_read {
            let told = hw.pending.iter().any(|c| {
                matches!(c, DeviceCommand::Interrupts(g, i, n)
                    if g == group && (*i..*i + *n).contains(index))
            });
            assert!(
                hw.irq_table.get(&(*group, *index)) == Some(to) || told,
                "entry {index} of group {group} is remembered and nothing says to forget it: {ctx}"
            );
        }
        pointer(j.walk(None), hw.iowalk, &ctx);
        assert!(
            self.kernel.most_in_a_step() <= u64::from(columen_core::STEP_MOST),
            "one step named {} things after {after}",
            self.kernel.most_in_a_step()
        );
        let kept = (0..OBJS as u16)
            .filter(|id| {
                let o = self.model.obj_view(ObjId(*id)).unwrap();
                o.kind.is_some() && o.caps == 0 && o.held > 0
            })
            .count() as u64;
        let seen = &mut self.cored_mut().seen;
        seen.largest = seen.largest.max(largest);
        seen.asked_iommu += asked;
        seen.threads_named += named;
        seen.threads_held_dead += dead;
        seen.kept_by_record += kept;
    }

    /// The kernel's header at an address, if the model still has the
    /// object and it is the one born then.
    fn header_at(&self, raw: u64, born: u64) -> Option<Header> {
        let mem = self.kernel.mem();
        self.headers
            .values()
            .copied()
            .find(|h| h.at().raw() == raw && h.born(mem).unwrap() == born)
    }

    /// How many entries the mapping of the frame in the slot takes.
    fn pages_in(&self, slot: SlotRef) -> u64 {
        let frame = self.model.slot_view(slot).unwrap().cap.unwrap().obj;
        match self.model.obj_view(frame).unwrap().bits {
            21 => 1,
            bits => 1 << (bits - 12),
        }
    }

    /// The kernel's record of the mapping made through the capability
    /// in the slot, if it is a slot of a CNode and there is one.
    fn record_in(&self, slot: SlotRef) -> Option<columen_core::MapRecord> {
        let cnode = self.model.obj_view(slot.cnode).ok()?;
        if cnode.kind != Some(Kind::CNode) || usize::from(slot.index) >= CN {
            return None;
        }
        self.slot_at(slot).mapping(self.kernel.mem()).unwrap()
    }

    /// What the hardware finds when it looks for the mapping made
    /// through the capability in the slot: by the kernel's own records
    /// the address, and then by the entries, from the top table of the
    /// address space down, the translation.
    fn walk_to(&self, slot: SlotRef, device: bool) -> Option<(Held, Pointer)> {
        let mem = self.kernel.mem();
        let r = self.record_in(slot)?;
        if r.dma != device {
            return None;
        }
        // The address the entry stands for.
        let leaf = self.header_at(r.table, r.table_born)?;
        let place = leaf.place(mem).unwrap()?;
        let shift = 39 - 9 * (u32::from(place.level) - 1);
        let mut base = 0;
        let mut at = place;
        while at.level > 1 {
            base |= at.index << (39 - 9 * (u32::from(at.level) - 2));
            at = self
                .header_at(at.above, at.above_born)?
                .place(mem)
                .unwrap()?;
        }
        // Its last page: a forget that covers less than the whole
        // mapping leaves it (review finding C-K5a-7).
        let end = r.index + self.pages_in(slot) - 1;
        let vaddr = base | end << shift;
        // The walk a processor makes.
        let space = self.header_at(r.space, r.space_born)?;
        let tables: HashMap<u64, Header> = self
            .headers
            .values()
            .filter(|h| h.kind(mem).unwrap() == ObjectType::PageTable)
            .map(|h| (h.body(mem).unwrap().raw(), *h))
            .collect();
        let mut table = space.top(mem, KEYS).unwrap()?;
        for level in 1..=4u32 {
            let index = vaddr >> (39 - 9 * (level - 1)) & 511;
            let entry = table.entry(mem, index).unwrap();
            if entry == 0 {
                return None;
            }
            let last = if device {
                entry >> 9 & 7 == 0
            } else {
                level == 4 || entry & 0x80 != 0
            };
            if last {
                assert_eq!(
                    (table.at().raw(), index),
                    (r.table, end),
                    "the walk to {slot:?} ends elsewhere"
                );
                return Some((
                    Held {
                        space: r.space,
                        vaddr,
                        entry,
                        table: r.table,
                        numbers: 0,
                    },
                    Pointer {
                        space: r.space,
                        table: r.table,
                        table_born: r.table_born,
                        base,
                        shift,
                    },
                ));
            }
            table = *tables
                .get(&(entry & 0x000f_ffff_ffff_f000))
                .unwrap_or_else(|| panic!("an entry leads to no table on the way to {slot:?}"));
        }
        panic!("a walk of more than four levels to {slot:?}");
    }

    /// A processor in user mode reaches for the mapping made through
    /// the capability in the slot. Whether it got it; `None` if the
    /// core is in the kernel.
    fn touch(&mut self, core: usize, slot: SlotRef) -> Option<bool> {
        // A core that runs a thread walks from the root it loaded for
        // it: it reaches what is mapped in that address space only.
        let runs_in = self.kernel.running(core as u32).unwrap().space;
        let found = self
            .walk_to(slot, false)
            .filter(|(held, _)| runs_in.is_none_or(|space| space == held.space));
        let cored = self.cored.as_deref_mut().unwrap();
        let m = match cored.joined.step(JoinStep::Touch { core, slot }) {
            Err(JoinError::NotEnabled) => return None,
            Ok(JoinOutcome::Loaded) => true,
            Ok(JoinOutcome::Fault) => false,
            other => panic!("{other:?} from a touch"),
        };
        cored.say(format!("core {core} touches {slot:?}: {m}"));
        assert_eq!(m, found.is_some(), "core {core} touches {slot:?}");
        if let Some((held, pointer)) = found {
            cored.hw.walks[core] = Some(pointer);
            load(&mut cored.hw.tlbs[core], held);
            cored.seen.loaded += 1;
        } else {
            cored.seen.faulted += 1;
        }
        self.look_again(core);
        self.after_touch(&format!("core {core} touched {slot:?}"));
        Some(m)
    }

    /// A device reaches for the device mapping made through the
    /// capability in the slot.
    fn device_touch(&mut self, slot: SlotRef) -> bool {
        let found = self.walk_to(slot, true);
        let top_now = found.and_then(|(held, _)| {
            let mem = self.kernel.mem();
            let domain = self.headers.values().find(|h| h.at().raw() == held.space)?;
            domain.top(mem, KEYS).unwrap().map(|t| t.at().raw())
        });
        let cored = self.cored.as_deref_mut().unwrap();
        // The IOMMU reads the entry of each group the domain stands in
        // front of, and lets through a device it remembers the domain
        // for, whether or not it still stands there.
        let walked = found.is_some();
        let found = found.filter(|(held, _)| {
            let hw = &mut cored.hw;
            for (read, written) in hw.entries.iter_mut().zip(hw.table) {
                if let Some((domain, top)) = written {
                    if domain == held.space {
                        // The walk that found the mapping began at the
                        // domain's top table: the kernel has told the
                        // IOMMU of that one and of no other.
                        assert_eq!(Some(top), top_now, "the top table of {slot:?}");
                        *read = written;
                    }
                }
            }
            hw.entries.iter().flatten().any(|e| e.0 == held.space)
        });
        cored.seen.device_blocked += u64::from(walked && found.is_none());
        if let Some((held, _)) = found {
            let stands = cored.hw.table.iter().flatten().any(|e| e.0 == held.space);
            cored.seen.device_late += u64::from(!stands);
        }
        let m = match cored.joined.step(JoinStep::DeviceTouch { slot }) {
            Ok(JoinOutcome::Loaded) => true,
            Ok(JoinOutcome::Fault) => false,
            other => panic!("{other:?} from a device's touch"),
        };
        cored.say(format!("a device touches {slot:?}: {m}"));
        assert_eq!(m, found.is_some(), "a device touches {slot:?}");
        if let Some((mut held, pointer)) = found {
            held.numbers = cored.hw.read_for(held.space);
            if cored.hw.iowalk != Some(pointer) {
                cored.hw.iowalk_numbers = 0;
            }
            cored.hw.iowalk = Some(pointer);
            cored.hw.iowalk_numbers |= held.numbers;
            load_numbered(&mut cored.hw.iotlb, held);
            cored.seen.device_loaded += 1;
        }
        self.after_touch(&format!("a device touched {slot:?}"));
        m
    }

    /// A processor (or with none named the IOMMU) reads the entry of
    /// the mapping through the table pointer it remembers, without a
    /// walk from the top.
    fn cached_touch(&mut self, core: Option<usize>, slot: SlotRef) -> Option<bool> {
        let mem = self.kernel.mem();
        let hw = &self.cored().hw;
        let pointer = match core {
            Some(c) => hw.walks[c],
            None => hw.iowalk,
        };
        let record = self.record_in(slot);
        let found = match (pointer, record) {
            (Some(p), Some(r))
                if (r.table, r.table_born) == (p.table, p.table_born)
                    && r.dma == core.is_none() =>
            {
                // The table's memory, whatever the kernel thinks of
                // the table now.
                let table = self
                    .header_at(p.table, p.table_born)
                    .unwrap_or_else(|| panic!("a remembered pointer to a table that is gone"));
                let last = r.index + self.pages_in(slot) - 1;
                let entry = table.entry(mem, last).unwrap();
                assert!(entry != 0, "a recorded mapping with no entry");
                Some(Held {
                    space: p.space,
                    vaddr: p.base | last << p.shift,
                    entry,
                    table: p.table,
                    numbers: 0,
                })
            }
            _ => None,
        };
        // The IOMMU goes by its pointer only for a device whose
        // entry it has read and under whose number it holds it.
        let found =
            found.filter(|held| core.is_some() || hw.read_for(held.space) & hw.iowalk_numbers != 0);
        let cored = self.cored.as_deref_mut().unwrap();
        let m = match cored.joined.step(JoinStep::CachedTouch { core, slot }) {
            Err(JoinError::NotEnabled) => return None,
            Ok(JoinOutcome::Loaded) => true,
            Ok(JoinOutcome::Fault) => false,
            other => panic!("{other:?} from a touch"),
        };
        cored.say(format!("{core:?} reads {slot:?} by its pointer: {m}"));
        assert_eq!(m, found.is_some(), "{core:?} reads {slot:?} by its pointer");
        if let Some(mut held) = found {
            match core {
                Some(c) => load(&mut cored.hw.tlbs[c], held),
                None => {
                    held.numbers = cored.hw.read_for(held.space) & cored.hw.iowalk_numbers;
                    load_numbered(&mut cored.hw.iotlb, held)
                }
            }
            cored.seen.loaded_by_pointer += 1;
        }
        if let Some(core) = core {
            self.look_again(core);
        }
        self.after_touch(&format!("{core:?} read {slot:?} by its pointer"));
        Some(m)
    }

    fn after_touch(&mut self, what: &str) {
        if let Err(broken) = self.cored().joined.check() {
            self.dump();
            panic!("the joined model's invariants broke after {what}: {broken:?}");
        }
        self.compare_cores(what);
    }

    /// A core answers the records that wait for it. Whether any did.
    /// A device of the group raises the interrupt it names by the
    /// index: the IOMMU reads the entry and sends it, or refuses.
    /// Whether it was sent.
    fn fire(&mut self, group: u16, index: u8) -> bool {
        let cored = self.cored.as_deref_mut().unwrap();
        let target = cored.hw.irq_table.get(&(group, index)).copied();
        // The model's IOMMU remembers only so many entries.
        if !cored.joined.irq_room(group, index) {
            return false;
        }
        match cored.joined.step(JoinStep::Fire { group, index }) {
            Ok(JoinOutcome::Stepped) => {}
            Err(JoinError::NotEnabled) => {
                assert_eq!(
                    target, None,
                    "the table lets {index} of group {group} through"
                );
                cored.seen.fire_refused += 1;
                return false;
            }
            other => panic!("{other:?} from an interrupt"),
        }
        let (core, vector) =
            target.unwrap_or_else(|| panic!("the table refuses {index} of group {group}"));
        cored.hw.irq_read.insert((group, index), (core, vector));
        cored.hw.flying[usize::from(core)] |= 1 << vector;
        cored.seen.fired += 1;
        cored.say(format!(
            "interrupt {index} of group {group} to core {core} at {vector}"
        ));
        self.after_step(&format!("interrupt {index} of group {group}"));
        true
    }

    /// The same by what the IOMMU remembers of the entry, whatever
    /// the table says now.
    fn cached_fire(&mut self, group: u16, index: u8) -> bool {
        let cored = self.cored.as_deref_mut().unwrap();
        let Some((core, vector)) = cored.hw.irq_read.get(&(group, index)).copied() else {
            return false;
        };
        assert_eq!(
            cored.joined.irq_remembered(group, index),
            Some((core, vector)),
            "the IOMMU remembers entry {index} of group {group} and the model's does not"
        );
        match cored.joined.step(JoinStep::CachedFire { group, index }) {
            Ok(JoinOutcome::Stepped) => {}
            other => panic!("{other:?} from a remembered interrupt"),
        }
        let stale = cored.hw.irq_table.get(&(group, index)) != Some(&(core, vector));
        cored.seen.fired_stale += u64::from(stale);
        cored.hw.flying[usize::from(core)] |= 1 << vector;
        cored.say(format!(
            "remembered interrupt {index} of group {group} to core {core} at {vector}"
        ));
        self.after_step(&format!("remembered interrupt {index} of group {group}"));
        true
    }

    /// An interrupt on its way to the core's vector arrives. Whether
    /// one did.
    fn arrive(&mut self, core: usize, vector: u8) -> bool {
        self.serve_before(core);
        let cored = self.cored.as_deref_mut().unwrap();
        let idle = cored.joined.is_idle(core);
        match cored.joined.step(JoinStep::Arrive { core, vector }) {
            Ok(JoinOutcome::Stepped) => {}
            Err(JoinError::NotEnabled) => return false,
            other => panic!("{other:?} from an arrival"),
        }
        if idle {
            cored.seen.woken += u64::from(cored.hw.told[core]);
            cored.hw.told[core] = false;
            cored.seen.arrived_idle += 1;
        }
        cored.hw.flying[core] &= !(1 << vector);
        let arrived = self
            .kernel
            .arrive(core as u32, vector, &mut cored.hw)
            .unwrap();
        let seen = &mut cored.seen;
        match arrived {
            columen_core::Arrived::Nobodys => seen.arrived_nobodys += 1,
            columen_core::Arrived::Unbound => seen.arrived_unbound += 1,
            columen_core::Arrived::Counted(_) => seen.arrived_counted += 1,
            columen_core::Arrived::Stormed(_) => seen.arrived_stormed += 1,
            columen_core::Arrived::Delivered(_, how) => {
                seen.arrived_delivered += 1;
                seen.arrived_woke += u64::from(matches!(how, columen_core::Signalled::Woke(_)));
            }
        }
        cored.say(format!("core {core} takes vector {vector}: {arrived:?}"));
        self.after_step(&format!("core {core} took vector {vector}"));
        true
    }

    fn serve(&mut self, core: usize) -> bool {
        let cored = self.cored.as_deref_mut().unwrap();
        let idle = cored.joined.is_idle(core);
        let m = match cored.joined.step(JoinStep::Serve { core }) {
            Ok(JoinOutcome::Stepped) => true,
            // No interrupt reaches a core between its idle word and
            // its halt, and none comes to one that halts with nothing
            // on its way: the kernel is not entered.
            Err(JoinError::NotEnabled) if idle => return false,
            Err(JoinError::NotEnabled) => false,
            other => panic!("{other:?} from a serve"),
        };
        // The interrupt that told it to look at its queue has come: it
        // was idle, or ran a thread below one that waited.
        let told = std::mem::take(&mut cored.hw.told[core]);
        cored.seen.woken += u64::from(idle && told);
        cored.seen.told_higher += u64::from(!idle && told);
        if !idle && told {
            levels_seen(2);
        }
        let ran = self.kernel.running(core as u32).unwrap().thread;
        let k = entry("a request", || {
            self.kernel.serve(core as u32, &mut cored.hw).unwrap()
        });
        // With queues the core has taken the next thread already.
        let stopped = ran.is_some() && self.kernel.running(core as u32).unwrap().thread != ran;
        cored.seen.stopped_by_record += u64::from(stopped);
        cored.say(format!("core {core} serves: {m}"));
        // A core that comes back with another thread says that it
        // did something.
        assert!(k || !stopped, "core {core} serves and says nothing");
        // What it was told of may have gone since, or wait until the
        // core leaves its call.
        assert!(m == k || (told && !idle && m), "core {core} serves");
        cored.seen.served += u64::from(m);
        self.after_step(&format!("core {core} served"));
        m
    }

    /// The IOMMU completes its queue up to the next request to report,
    /// and reports. Whether there was one.
    fn iommu_serve_next(&mut self) -> bool {
        self.iommu_serve_some(false)
    }

    /// The IOMMU completes its queue up to the next request to report,
    /// or with `all` the whole queue, and reports once: the last
    /// request it came to.
    fn iommu_serve_some(&mut self, all: bool) -> bool {
        let cored = self.cored.as_deref_mut().unwrap();
        let hw = &mut cored.hw;
        let mut reported = None;
        while (all || reported.is_none()) && !hw.pending.is_empty() {
            match hw.pending.remove(0) {
                DeviceCommand::Pages(domain, vaddr, bits, numbers) => {
                    drop_numbered(&mut hw.iotlb, numbers, |h| {
                        h.space == domain && h.vaddr >> bits == vaddr >> bits
                    });
                }
                DeviceCommand::Domain(domain, numbers) => {
                    drop_numbered(&mut hw.iotlb, numbers, |h| h.space == domain);
                    if hw.iowalk.is_some_and(|p| p.space == domain) {
                        hw.forget_pointer(numbers);
                    }
                }
                DeviceCommand::Entry(group) => hw.entries[usize::from(group)] = None,
                DeviceCommand::Number(group) => {
                    let number = 1u8 << group;
                    drop_numbered(&mut hw.iotlb, number, |_| true);
                    hw.forget_pointer(number);
                }
                DeviceCommand::Interrupts(group, index, count) => {
                    hw.irq_read
                        .retain(|(g, i), _| !(*g == group && (index..index + count).contains(i)));
                }
                DeviceCommand::Wait(serial) => reported = Some(serial),
            }
        }
        let Some(serial) = reported else {
            // Nothing asked: no record waits for the IOMMU.
            assert_eq!(
                cored.joined.step(JoinStep::IommuServe),
                Err(JoinError::NotEnabled)
            );
            return false;
        };
        let m = match cored.joined.step(JoinStep::IommuServeTo { serial }) {
            Ok(JoinOutcome::Stepped) => true,
            Err(JoinError::NotEnabled) => false,
            other => panic!("{other:?} from the IOMMU"),
        };
        let k = self.kernel.iommu_answered(serial).unwrap();
        cored.say(format!("the IOMMU reports {serial}: {m}"));
        assert!(
            m && k,
            "the IOMMU reports {serial} and nothing waited for it"
        );
        cored.seen.iommu_served += 1;
        self.after_step(&format!("the IOMMU reported {serial}"));
        true
    }

    /// The IOMMU completes everything it was told. Whether any record
    /// waited.
    fn iommu_serve(&mut self) -> bool {
        self.iommu_serve_some(true)
    }

    /// A core that waits looks again: it answers the others, and if
    /// all have answered it, its call returns. `None` if it does not
    /// wait; `Some(Waiting)` if it must go on waiting.
    fn retire(&mut self, core: usize) -> Option<JoinOutcome> {
        if !self.cored().joined.is_waiting(core) {
            return None;
        }
        let cored = self.cored.as_deref_mut().unwrap();
        match cored.joined.step(JoinStep::Serve { core }) {
            Ok(JoinOutcome::Stepped) | Err(JoinError::NotEnabled) => {}
            other => panic!("{other:?} from a serve"),
        }
        // An interrupt to look at its queue is spent here: it looks
        // as it leaves the call.
        cored.hw.told[core] = false;
        let m = match cored.joined.step(JoinStep::Resume { core }) {
            Ok(o @ (JoinOutcome::Done | JoinOutcome::Preempted)) => o,
            Err(JoinError::NotEnabled) => JoinOutcome::Waiting,
            other => panic!("{other:?} from a resume"),
        };
        let ran = match cored.trapped[core].take() {
            Some(waits) => match self.waited(core, waits) {
                Ok(ran) => ran,
                Err(e) => panic!("core {core} looks again at its trap: {e:?}"),
            },
            None => self.kernel.retire(core as u32, &mut cored.hw).unwrap(),
        };
        let cored = self.cored.as_deref_mut().unwrap();
        let k = match ran {
            Ran::Done => JoinOutcome::Done,
            Ran::Preempted => JoinOutcome::Preempted,
            Ran::Waiting => JoinOutcome::Waiting,
            // Its own call took the thread, which has no status.
            Ran::Stopped if cored.gone && m != JoinOutcome::Waiting => m,
            Ran::Stopped => panic!("a core that waits made a call"),
        };
        cored.say(format!("core {core} looks again: {m:?}"));
        assert_eq!(m, k, "core {core} looks again");
        match m {
            JoinOutcome::Done => cored.seen.retired += 1,
            JoinOutcome::Preempted => cored.seen.retired_preempted += 1,
            _ => cored.seen.still_waiting += 1,
        }
        self.after_step(&format!("core {core} looked again"));
        Some(m)
    }

    /// With queues: whenever a core has done something, the model
    /// has it look at its queue if it runs nothing and has not set its
    /// idle word. Where the kernel was not entered for what the core
    /// did (it touched memory), it is entered for the look.
    fn look_again(&mut self, core: usize) {
        let cored = self.cored.as_deref_mut().unwrap();
        if cored.ready {
            self.kernel.look_again(core as u32, &mut cored.hw).unwrap();
        }
    }

    /// From here on the world is the kernel as an image has it: no
    /// core is handed a thread, each takes what it runs from its
    /// queue of ready threads. For a world that was built by calls
    /// no thread made: the threads that can run by now join their
    /// queues, and the first core looks at its own.
    fn keep_queues(&mut self) {
        let cored = self.cored.as_deref_mut().unwrap();
        assert!((0..CORES).all(|c| cored.joined.running(c).is_none()));
        cored.ready = true;
        cored.joined = cored.joined.clone().with_queues();
        let mut threads: Vec<(u16, Header)> = (0..OBJS as u16)
            .filter(|id| self.model.obj_view(ObjId(*id)).unwrap().kind == Some(Kind::Thread))
            .map(|id| (id, self.headers[&id]))
            .collect();
        threads.sort_unstable_by_key(|(id, _)| *id);
        let threads: Vec<Header> = threads.into_iter().map(|(_, h)| h).collect();
        self.kernel.keep_queues(&threads).unwrap();
        assert!(self.take(0));
    }

    /// With queues: a core that runs nothing and has not set its idle
    /// word looks at its queue. Whether it could.
    fn take(&mut self, core: usize) -> bool {
        let cored = self.cored.as_deref_mut().unwrap();
        let m = match cored.joined.step(JoinStep::Take { core }) {
            Ok(JoinOutcome::Stepped) => true,
            Err(JoinError::NotEnabled) => false,
            other => panic!("{other:?} from a look at the queue"),
        };
        let k = entry("a queue", || {
            self.kernel.look_again(core as u32, &mut cored.hw).unwrap()
        });
        cored.say(format!("core {core} looks at its queue: {m}"));
        assert_eq!(m, k, "core {core} looks at its queue");
        cored.seen.looked_again += u64::from(m);
        self.after_step(&format!("core {core} looked at its queue"));
        m
    }

    /// Time passes.
    fn advance(&mut self, by: u64) {
        let cored = self.cored.as_deref_mut().unwrap();
        let to = cored.joined.caps().now() + by;
        assert_eq!(
            cored.joined.step(JoinStep::Advance { to }),
            Ok(JoinOutcome::Stepped)
        );
        self.kernel.advance(to);
        assert_eq!(self.kernel.now(), to);
        cored.say(format!("the time is {to}"));
        self.after_step(&format!("the time came to {to}"));
    }

    /// With queues: the core's timer, whose time has come, interrupts
    /// it. Whether it did.
    fn expire(&mut self, core: usize) -> bool {
        self.serve_before(core);
        let cored = self.cored.as_deref_mut().unwrap();
        let idle = cored.joined.is_idle(core);
        let before: Vec<(ObjId, u64)> = (0..OBJS as u16)
            .map(ObjId)
            .filter(|t| cored.joined.caps().timer_core(*t) == Some(core as u8))
            .filter_map(|t| Some((t, cored.joined.caps().deadline_of(t)?)))
            .collect();
        let empty: Vec<(ObjId, u64)> = (0..OBJS as u16)
            .map(ObjId)
            .filter_map(|s| Some((s, cored.joined.caps().filled_at(s)?)))
            .collect();
        match cored.joined.step(JoinStep::Expire { core }) {
            Ok(JoinOutcome::Stepped) => {}
            Err(JoinError::NotEnabled) => return false,
            other => panic!("{other:?} from a timer"),
        }
        if idle {
            cored.seen.woken += u64::from(cored.hw.told[core]);
            cored.hw.told[core] = false;
            cored.seen.expired_idle += 1;
        }
        // A timer that has fired is set for nothing until it is set
        // again, and the core is in the kernel now, where it sets it.
        cored.hw.armed[core] = None;
        cored.hw.retime[core] = false;
        let ended = entry("a timer", || {
            self.kernel.expire(core as u32, &mut cored.hw).unwrap()
        });
        let gone = before
            .iter()
            .filter(|(t, _)| cored.joined.caps().deadline_of(*t).is_none())
            .count();
        let filled = empty
            .iter()
            .filter(|(s, until)| cored.joined.caps().filled_at(*s) != Some(*until))
            .count();
        // Filled, and all of it went to what was owed.
        let paid = empty
            .iter()
            .filter(|(s, _)| cored.joined.caps().filled_at(*s).is_some())
            .count();
        let (some, more, passed) = OWED.get();
        OWED.set((some, more, passed + (paid + filled - empty.len()) as u64));
        // (A pair that comes back to its first with the end of a call
        // is off the timer with no budget filled.)
        let (ended_or_filled, seen) = (gone + filled, usize::from(ended));
        assert!(
            seen == ended_or_filled || PAIRS_TOO.get() && seen >= gone && seen < ended_or_filled,
            "waits the timer ended and budgets it filled"
        );
        cored.seen.filled += filled as u64;
        let seen = &mut cored.seen;
        seen.expired += 1;
        seen.timed_out += u64::from(ended > 0);
        seen.expired_most += u64::from(ended == columen_core::MOST_EXPIRED);
        seen.expired_for_nothing += u64::from(ended == 0);
        cored.say(format!("core {core}'s timer fires: {ended} waits end"));
        self.after_step(&format!("core {core}'s timer fired"));
        true
    }

    /// With queues: the hardware layer leaves counts out of what a
    /// core next takes from its thread's budget.
    fn uncount(&mut self, core: usize, by: u64) {
        let cored = self.cored.as_deref_mut().unwrap();
        let before = cored.joined.uncounted(core);
        match cored.joined.step(JoinStep::Uncount { core, by }) {
            Ok(JoinOutcome::Stepped) => {}
            other => panic!("{other:?} from counts left out"),
        }
        cored.seen.uncounted += u64::from(cored.joined.uncounted(core) != before);
        self.kernel.uncount(core as u32, by).unwrap();
        cored.say(format!("core {core} leaves {by} counts out"));
        self.after_step(&format!("core {core} left {by} counts out"));
    }

    /// With queues: a core told to set its timer again hears.
    fn retime(&mut self, core: usize) -> bool {
        self.serve_before(core);
        let cored = self.cored.as_deref_mut().unwrap();
        let idle = cored.joined.is_idle(core);
        match cored.joined.step(JoinStep::Retime { core }) {
            Ok(JoinOutcome::Stepped) => {}
            Err(JoinError::NotEnabled) => return false,
            other => panic!("{other:?} from the interrupt for the timer"),
        }
        if idle {
            cored.seen.woken += u64::from(cored.hw.told[core]);
            cored.hw.told[core] = false;
        }
        cored.hw.retime[core] = false;
        self.kernel.retimed(core as u32, &mut cored.hw).unwrap();
        cored.seen.retimed += 1;
        cored.say(format!("core {core} sets its timer again"));
        self.after_step(&format!("core {core} set its timer again"));
        true
    }

    /// With queues: a core that has set its idle word halts. Nothing
    /// of the kernel's runs: the word is set already.
    fn halt(&mut self, core: usize) -> bool {
        let cored = self.cored.as_deref_mut().unwrap();
        let m = match cored.joined.step(JoinStep::Halt { core }) {
            Ok(JoinOutcome::Stepped) => true,
            Err(JoinError::NotEnabled) => false,
            other => panic!("{other:?} from a halt"),
        };
        cored.say(format!("core {core} halts: {m}"));
        cored.seen.halted += u64::from(m);
        self.after_step(&format!("core {core} halted"));
        m
    }

    /// The scheduler of a core picks the thread named by the
    /// capability in the slot. Whether the core runs it now.
    /// In a world whose cores answer first: this core does, now.
    fn serve_before(&mut self, core: usize) {
        if self.cored().serve_first {
            self.serve(core);
        }
    }

    fn dispatch(&mut self, core: usize, thread: SlotRef) -> bool {
        self.serve_before(core);
        let named = self.model.cap(thread).ok().flatten();
        let header = named
            .filter(|c| c.kind == Kind::Thread)
            .map(|c| self.headers[&c.obj.0]);
        let cored = self.cored.as_deref_mut().unwrap();
        let m = match cored.joined.step(JoinStep::Dispatch { core, thread }) {
            Ok(JoinOutcome::Stepped) => true,
            Err(JoinError::NotEnabled) => false,
            other => panic!("{other:?} from a dispatch"),
        };
        let barriers = cored.hw.under.as_ref().map(|u| u.barriers[core]);
        let k = match header {
            Some(h) => self.kernel.dispatch(core as u32, &mut cored.hw, h).unwrap(),
            None => false,
        };
        // A core that goes on in another address space than the last
        // it ran in has thrown away what its predictors learned there
        // (hardware layer design §3). Said here from what the kernel
        // runs, not from what the machine remembers.
        if let (true, Some(under)) = (k, cored.hw.under.as_mut()) {
            let space = self.kernel.running(core as u32).unwrap().space;
            assert!(space.is_some());
            if under.last_space[core] != space {
                under.barriers_asked += 1;
                assert!(
                    Some(under.barriers[core]) > barriers,
                    "core {core} went into another address space with its predictors as they were"
                );
            }
            under.last_space[core] = space;
        }
        cored.say(format!("core {core} is given {thread:?}: {m}"));
        assert_eq!(m, k, "core {core} is given the thread in {thread:?}");
        cored.seen.dispatched += u64::from(m);
        self.after_step(&format!("core {core} was given {thread:?}"));
        m
    }

    /// The thread a core runs makes a trap: from its trap page (`place`
    /// 0 to 2: the first stub, the last two bytes, somewhere between)
    /// or from elsewhere (3 to 7: one byte before the page, one byte
    /// after its last instruction, the pages beside it, far away). The
    /// kernel judges it as the model does.
    fn trap(&mut self, core: usize, place: usize) -> Option<JoinOutcome> {
        if self.cored().joined.is_waiting(core) {
            return None;
        }
        self.serve_before(core);
        let page = self
            .cored()
            .joined
            .root_of(core)
            .and_then(|space| self.headers[&space.0].trap_page(self.kernel.mem()).unwrap());
        let base = page.map_or(1 << 21, |p| p.address);
        let bytes = columen_core::TrapPage::BYTES;
        let (from_page, at) = match place {
            0 => (true, base),
            1 => (true, base + bytes - 2),
            2 => (true, base + 0x123),
            3 => (false, base - 1),
            4 => (false, base + bytes - 1),
            5 => (false, base - bytes),
            6 => (false, base + bytes),
            _ => (false, 1 << 40),
        };
        let cored = self.cored.as_deref_mut().unwrap();
        let m = match cored.joined.step(JoinStep::Trap { core, from_page }) {
            Ok(outcome) => outcome,
            Err(JoinError::NotEnabled) => return None,
            Err(e) => panic!("{e:?} from a trap"),
        };
        let mut judged = None;
        let ran = self
            .kernel
            .run(core as u32, &mut cored.hw, |k: &mut K| {
                judged = Some(k.judge_trap(at, 2)?);
                Ok(CP::Done)
            })
            .unwrap();
        use columen_core::Trapped;
        let k = match (ran, judged) {
            (Ran::Stopped, None) => JoinOutcome::Fault,
            (Ran::Done, Some(Trapped::Call)) => JoinOutcome::TrapCall,
            (Ran::Done, Some(Trapped::Dispatch(entry))) => {
                assert_eq!(entry, base + u64::from(TRAP_ENTRY));
                JoinOutcome::TrapDispatch
            }
            (Ran::Done, Some(Trapped::Fault)) => JoinOutcome::TrapFault,
            other => panic!("{other:?} from a trap"),
        };
        cored.say(format!("core {core} traps at {at:#x}: {m:?}"));
        assert_eq!(m, k, "core {core} traps at {at:#x} (page {page:?})");
        match m {
            JoinOutcome::TrapCall => cored.seen.trap_calls += 1,
            JoinOutcome::TrapDispatch => cored.seen.trap_dispatches += 1,
            JoinOutcome::TrapFault if page.is_some() => cored.seen.trap_faults += 1,
            JoinOutcome::TrapFault => cored.seen.trap_no_page += 1,
            _ => cored.seen.stopped_at_entry += 1,
        }
        self.model = self.cored().joined.caps().clone();
        self.after_step(&format!("core {core} trapped at {at:#x}"));
        Some(m)
    }

    /// A core stops running its thread of its own accord.
    fn yield_core(&mut self, core: usize) -> bool {
        self.serve_before(core);
        let cored = self.cored.as_deref_mut().unwrap();
        let m = match cored.joined.step(JoinStep::Yield { core }) {
            Ok(JoinOutcome::Stepped) => true,
            Err(JoinError::NotEnabled) => false,
            other => panic!("{other:?} from a yield"),
        };
        // As a trap where a thread can make one: what the trap
        // came to is not the thread's to read (its status is
        // nought either way), so the comparison after the step
        // holds the kernel to the model.
        let runs = self.kernel.running(core as u32).unwrap().thread.is_some();
        let k = if cored.traps && runs && m {
            let base = self.trap_base(core);
            let mut r = columen_hal::registers::Registers {
                general: [0; 16],
                instruction: base + 2,
                flags: 2,
                fs_base: 0,
                gs_base: 0,
            };
            r.general[usize::from(columen_abi::x86_64::TRAP.raw())] =
                columen_abi::Trap::Yield.raw();
            let cored = self.cored.as_deref_mut().unwrap();
            cored.hw.entering = core;
            cored.hw.now = self.kernel.now();
            cored.hw.under.as_mut().unwrap().machines[core].arrive(r);
            trap_seen(15);
            let went = entry("a trap", || {
                columen_kernel::call::entered(
                    &mut self.kernel,
                    &mut cored.hw,
                    core as u32,
                    CORES as u32,
                    columen_kernel::trap::Entry::Call,
                    |_, _| false,
                )
            })
            .unwrap();
            use columen_kernel::call::Went;
            assert!(
                matches!(went, Went::Back | Went::Idle),
                "core {core}: {went:?}"
            );
            m
        } else {
            self.kernel.yield_core(core as u32, &mut cored.hw).unwrap()
        };
        let cored = self.cored.as_deref_mut().unwrap();
        cored.say(format!("core {core} yields: {m}"));
        assert_eq!(m, k, "core {core} yields");
        cored.seen.yielded += u64::from(m);
        self.after_step(&format!("core {core} yielded"));
        m
    }

    /// A core saves the registers it has loaded.
    fn save_registers(&mut self, core: usize) -> bool {
        self.serve_before(core);
        let cored = self.cored.as_deref_mut().unwrap();
        let m = match cored.joined.step(JoinStep::SaveFpu { core }) {
            Ok(JoinOutcome::Stepped) => true,
            Err(JoinError::NotEnabled) => false,
            other => panic!("{other:?} from saving registers"),
        };
        let k = self
            .kernel
            .save_registers(core as u32, &mut cored.hw)
            .unwrap();
        cored.say(format!("core {core} saves registers: {m}"));
        assert_eq!(m, k, "core {core} saves registers");
        cored.seen.registers_saved += u64::from(m);
        self.after_step(&format!("core {core} saved registers"));
        m
    }

    /// A core answers, having halted first if it had set its idle
    /// word: no interrupt reaches it in between.
    fn serve_halted(&mut self, core: usize) {
        if self.cored().ready {
            self.halt(core);
        }
        self.serve(core);
    }

    /// Every party answers every record, and every core that waited
    /// returns from its call.
    fn settle(&mut self) {
        for core in 0..CORES {
            self.serve_halted(core);
        }
        self.iommu_serve();
        for core in 0..CORES {
            if let Some(o) = self.retire(core) {
                assert!(
                    o != JoinOutcome::Waiting,
                    "core {core} waits with all answered"
                );
            }
        }
        assert!(self.cored().joined.is_quiescent());
    }

    /// `apply` in a world with cores: the call by the world's current
    /// core, and if it has to wait, everyone answers at once. A call
    /// that makes several objects is made once for each.
    fn apply_cored(&mut self, op: &Op) -> Answer {
        if let Op::Retype {
            untyped,
            kind,
            bits,
            dsts,
        } = op
        {
            if dsts.len() != 1 {
                for d in dsts {
                    let one = Op::Retype {
                        untyped: *untyped,
                        kind: *kind,
                        bits: *bits,
                        dsts: vec![*d],
                    };
                    let answer = self.apply_cored(&one);
                    if answer != Ok(true) {
                        return answer;
                    }
                }
                return Ok(true);
            }
        }
        let core = self.cored().core;
        let outcome = self
            .call_on(core, op)
            .unwrap_or_else(|| panic!("core {core} cannot make the call {op:?}"));
        if outcome != JoinOutcome::Waiting {
            return outcome_name(outcome);
        }
        self.settle_one(core)
    }

    /// Everyone answers the record of `core`, which then returns.
    fn settle_one(&mut self, core: usize) -> Answer {
        for other in 0..CORES {
            self.serve_halted(other);
        }
        self.iommu_serve();
        let outcome = self.retire(core).unwrap();
        assert!(outcome != JoinOutcome::Waiting);
        outcome_name(outcome)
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
            | Op::SetTrapPage(..)
            | Op::Endorse(..)
            | Op::Bind(..)
            | Op::MakeDomain(..)
            | Op::IssueDevice(..)
            | Op::Attach(..)
            | Op::Detach(..)
            | Op::PathMoved(..)
            | Op::SetSpace(..)
            | Op::SetBuffer(..)
            | Op::SetFaultEndpoint(..)
            | Op::BindNotification(..)
            | Op::SetRoot(..)
            | Op::BindSched(..)
            | Op::SetReserve(..)
            | Op::SetSecond(..)
            | Op::SetPriority(..)
            | Op::SetSchedPriority(..)
            | Op::UnbindSched(..)
            | Op::Configure(..)
            | Op::ConfigureBudget(..)
            | Op::Resume(..)
            | Op::Suspend(..)
            | Op::Fault(..)
            | Op::RevokeAs(..)
            | Op::Call(..)
            | Op::Recv(..)
            | Op::Reply(..)
            | Op::SendNow(..)
            | Op::Signal(..)
            | Op::IssueHandler { .. }
            | Op::SetNotification(..)
            | Op::Ack(..)
            | Op::Wait(..)
            | Op::WaitUntil(..)
            | Op::CallUntil(..)
            | Op::RecvUntil(..)
            | Op::ReplyRecv(..)
            | Op::SendAt(..)
            | Op::SignalAt(..)
            | Op::ReplyAsks(..)
            | Op::ReadRegisters(..)
            | Op::WriteRegisters(..)
            | Op::ReadFaults(..)
            | Op::Consumed(..)
            | Op::Ask(..)
            | Op::Faulted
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
        | Op::SetTrapPage(..)
        | Op::Endorse(..)
        | Op::Bind(..)
        | Op::MakeDomain(..)
        | Op::IssueDevice(..)
        | Op::Attach(..)
        | Op::Detach(..)
        | Op::PathMoved(..)
        | Op::SetSpace(..)
        | Op::SetBuffer(..)
        | Op::SetFaultEndpoint(..)
        | Op::BindNotification(..)
        | Op::SetRoot(..)
        | Op::BindSched(..)
        | Op::SetReserve(..)
        | Op::SetSecond(..)
        | Op::SetPriority(..)
        | Op::SetSchedPriority(..)
        | Op::ReplyAsks(..)
        | Op::UnbindSched(..)
        | Op::Configure(..)
        | Op::ConfigureBudget(..)
        | Op::Probe(..)
        | Op::Resume(..)
        | Op::Suspend(..)
        | Op::Fault(..)
        | Op::RevokeAs(..)
        | Op::Call(..)
        | Op::Recv(..)
        | Op::Reply(..)
        | Op::SendNow(..)
        | Op::Signal(..)
        | Op::IssueHandler { .. }
        | Op::SetNotification(..)
        | Op::Ack(..)
        | Op::Wait(..)
        | Op::WaitUntil(..)
        | Op::CallUntil(..)
        | Op::RecvUntil(..)
        | Op::ReplyRecv(..)
        | Op::SendAt(..)
        | Op::SignalAt(..)
        | Op::ReadRegisters(..)
        | Op::WriteRegisters(..)
        | Op::ReadFaults(..)
        | Op::Consumed(..)
        | Op::Ask(..)
        | Op::Faulted => unreachable!(),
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
    if w.full && rng.chance(6) {
        let domain = slot_of(w, rng, Kind::DmaDomain);
        let device = slot_of(w, rng, Kind::Device);
        return match rng.below(10) {
            0..=3 => Op::IssueDevice(
                if rng.chance(85) {
                    slot_of(w, rng, Kind::IommuControl)
                } else {
                    full_slot(w, rng)
                },
                rng.below(GROUPS + 1) as u16,
                empty_slot(w, rng),
            ),
            4..=6 => Op::Attach(domain, device),
            7 => Op::PathMoved(rng.below(GROUPS) as u16, rng.chance(40)),
            _ => Op::Detach(domain, device),
        };
    }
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
            let frame = slot_of(w, rng, Kind::Frame);
            let access = if rng.chance(8) { Access::Exec } else { access };
            // A ticket or grant beside an access that is not
            // executable is refused whatever else is true: seldom,
            // so that the other mappings are made.
            let grant = grant.filter(|_| access == Access::Exec || rng.chance(5));
            Op::Map(frame, space, under, access, grant)
        }
        50..=55 => Op::Unmap(slot_of(w, rng, Kind::Frame)),
        56 => Op::Seal(slot_of(w, rng, Kind::Frame)),
        57 if rng.chance(50) => Op::Seal(slot_of(w, rng, Kind::Frame)),
        57 => {
            // Mostly a frame that is mapped to be run.
            let run: Vec<SlotRef> = w
                .mappings()
                .into_iter()
                .filter(|(_, _, m)| m.access == Access::Exec)
                .map(|(slot, ..)| slot)
                .collect();
            let frame = match rng.pick(&run) {
                Some(f) if rng.chance(80) => f,
                _ => slot_of(w, rng, Kind::Frame),
            };
            Op::SetTrapPage(slot_of(w, rng, Kind::AddressSpace), frame, rng.chance(50))
        }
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
        // In order: a world must run the same way each time.
        let mut any: Vec<ObjId> = w.headers.keys().copied().map(ObjId).collect();
        any.sort_unstable_by_key(|o| o.0);
        match rng.below(10) {
            0 => rng.pick(&any),
            1..=2 => rng.pick(&threads),
            _ => rng.pick(&ready).or(rng.pick(&threads)),
        }
        .unwrap_or(S::ROOT_CNODE)
    };
    // The registers of threads, where the walk is of them: read,
    // written (now and then with an address no thread may have), and
    // the count of faults read.
    if w.registers && rng.chance(30) {
        // Mostly of a thread that does not run, and so that there are
        // such threads, one that may is stopped now and then.
        let started = |c: columen_model::Cap| w.model.obj_view(c.obj).is_ok_and(|o| o.started);
        let of = |on: bool| {
            w.slots_where(|c| c.is_some_and(|c| c.kind == Kind::Thread && started(c) == on))
        };
        if rng.chance(20) {
            if let Some(runs) = rng.pick(&of(true)) {
                return Op::Suspend(runs);
            }
        }
        let t = match rng.pick(&of(false)) {
            Some(stopped) if rng.chance(75) => stopped,
            _ => thread(rng),
        };
        return match rng.below(10) {
            0..=3 => Op::ReadRegisters(t),
            4..=8 => {
                let mut words = [0u64; 20];
                for word in &mut words {
                    *word = rng.next() >> 17;
                }
                words[17] = rng.next();
                // Flags that are a thread's as they are given.
                if rng.chance(20) {
                    words[17] = words[17] & 0b1100_1101_0101 | 0b10_0000_0010;
                }
                if rng.chance(25) {
                    let which = [16, columen_hal::registers::STACK, 18, 19][rng.below(4)];
                    words[which] = if rng.chance(30) {
                        1 << 47
                    } else {
                        rng.next() | 1 << 47
                    };
                }
                Op::WriteRegisters(t, words)
            }
            _ => Op::ReadFaults(t),
        };
    }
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
        24..=33 => Op::SetRoot(thread(rng), slot_of(w, rng, Kind::CNode), any_budget(rng)),
        34..=35 => {
            let bell = rng.chance(80).then(|| slot_of(w, rng, Kind::Notification));
            Op::BindNotification(thread(rng), bell)
        }
        36..=37 => {
            let endpoint = rng.chance(80).then(|| slot_of(w, rng, Kind::Endpoint));
            Op::SetFaultEndpoint(thread(rng), endpoint, any_budget(rng))
        }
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

/// A slot like `want` that a thread with root CNode `root` can name:
/// in that CNode or in one the CNode holds a capability to.
fn near(
    w: &World,
    rng: &mut Rng,
    root: ObjId,
    want: impl Fn(Option<columen_model::Cap>) -> bool,
) -> SlotRef {
    let all = w.slots_where(&want);
    let reach: Vec<ObjId> = (0..CN as u16)
        .filter_map(|index| w.model.slot_view(SlotRef { cnode: root, index }).ok()?.cap)
        .filter(|c| c.kind == Kind::CNode)
        .map(|c| c.obj)
        .chain([root])
        .collect();
    let close: Vec<SlotRef> = all
        .iter()
        .copied()
        .filter(|r| reach.contains(&r.cnode))
        .collect();
    match (rng.pick(&close), rng.pick(&all)) {
        (Some(r), _) if rng.chance(85) => r,
        (_, Some(r)) if rng.chance(85) => r,
        _ => any_slot(w, rng),
    }
}

fn any_give(rng: &mut Rng) -> Give {
    if rng.chance(40) {
        Give::Move
    } else {
        Give::Copy(any_rights(rng))
    }
}

fn any_accept(rng: &mut Rng) -> Accept {
    match rng.below(5) {
        0..=2 => Accept::ANY,
        3 => Accept::COPIES,
        _ => Accept {
            moved: rng.chance(50),
            owner: rng.chance(50),
            kinds: Kinds::ALL
                .without(ALL_KINDS[rng.below(ALL_KINDS.len())])
                .without(ALL_KINDS[rng.below(ALL_KINDS.len())]),
        },
    }
}

/// A call that waits or ends a wait, for a world with threads that
/// can run.
fn wait_op(w: &World, rng: &mut Rng) -> Op {
    let threads = w.threads();
    let ready: Vec<ObjId> = threads
        .iter()
        .copied()
        .filter(|t| w.model.can_run(*t) && w.model.thread_space(*t).is_some())
        .collect();
    // In order: a world must run the same way each time.
    let mut any: Vec<ObjId> = w.headers.keys().copied().map(ObjId).collect();
    any.sort_unstable_by_key(|o| o.0);
    let thread = match rng.below(12) {
        0 => rng.pick(&any),
        1..=2 => rng.pick(&threads),
        _ => rng.pick(&ready).or(rng.pick(&threads)),
    }
    .unwrap_or(S::ROOT_CNODE);
    let root = w.model.thread_root(thread).unwrap_or(S::ROOT_CNODE);
    let count = |rng: &mut Rng| [0, 0, 0, 1, 1, 2, 3, 3, 4][rng.below(9)];
    let offered = |rng: &mut Rng| {
        let mut slots: Vec<SlotRef> = (0..count(rng))
            .map(|_| near(w, rng, root, |c| c.is_some()))
            .collect();
        if slots.len() > 1 && rng.chance(8) {
            slots[1] = slots[0];
        }
        slots
    };
    let taking = |rng: &mut Rng| {
        let mut slots: Vec<A> = Vec::new();
        for _ in 0..count(rng) {
            let slot = if rng.chance(95) {
                near(w, rng, root, |c| c.is_none())
            } else {
                full_slot(w, rng)
            };
            slots.push(address(w, rng, root, slot));
        }
        if slots.len() > 1 && rng.chance(8) {
            slots[1] = slots[0];
        }
        slots
    };
    // What would move things on: an endpoint where receivers wait, one
    // where callers wait, a Reply object that holds a caller.
    let mut with_receivers = Vec::new();
    let mut with_callers = Vec::new();
    let mut holding = Vec::new();
    for t in &threads {
        match w.model.wait_of(*t) {
            Some(Wait::Receiving { ep, .. }) => with_receivers.push(ep.0),
            Some(Wait::Calling { ep, .. }) => with_callers.push(ep.0),
            Some(Wait::Answering { reply, .. }) => holding.push(reply.0),
            Some(Wait::Notified { .. }) | None => {}
        }
    }
    let to = |o: Option<ObjId>| {
        move |c: Option<columen_model::Cap>| {
            c.is_some_and(|c| o.map_or(c.kind == Kind::Endpoint, |o| c.obj == o))
        }
    };
    // A thread waits at a notification through a capability that is
    // gone: more often than not the next call is the signal that
    // sends it away or the wait that takes its place (C-N-2).
    let broken: Vec<ObjId> = threads
        .iter()
        .filter_map(|t| match w.model.wait_of(*t) {
            Some(Wait::Notified { notification, at }) if at.addr.via.is_none() => {
                let slot = SlotRef {
                    cnode: at.root,
                    index: at.addr.index,
                };
                let there = w.model.slot_view(slot).ok().and_then(|s| s.cap);
                (!there.is_some_and(|c| c.obj == notification.0)).then_some(notification.0)
            }
            _ => None,
        })
        .collect();
    if let (Some(n), true) = (rng.pick(&broken), rng.chance(60)) {
        let to_it = |c: Option<columen_model::Cap>| c.is_some_and(|c| c.obj == n);
        if let (Some(slot), true) = (rng.pick(&w.slots_where(to_it)), rng.chance(50)) {
            return Op::Signal(slot);
        }
        let at = near(w, rng, root, to_it);
        return Op::Wait(thread, address(w, rng, root, at), true);
    }
    // Notifications: one is made now and then, signalled through any
    // capability to one, and waited at or looked at by a thread.
    if rng.chance(14) {
        let is = |c: Option<columen_model::Cap>| c.is_some_and(|c| c.kind == Kind::Notification);
        // The capability a thread waits through is taken away now and
        // then, so that a signal or the next thread to wait meets a
        // waiter that can no longer be served (review finding C-N-2).
        // Moved more often than deleted: it is mostly the only one,
        // and the notification would go with it.
        let named: Vec<SlotRef> = threads
            .iter()
            .filter_map(|t| match w.model.wait_of(*t) {
                Some(Wait::Notified { at, .. }) if at.addr.via.is_none() => Some(SlotRef {
                    cnode: at.root,
                    index: at.addr.index,
                }),
                _ => None,
            })
            .collect();
        if let (Some(slot), true) = (rng.pick(&named), rng.chance(40)) {
            return if rng.chance(75) {
                Op::Move(slot, empty_slot(w, rng))
            } else {
                Op::Delete(slot, 5)
            };
        }
        return match rng.below(10) {
            0 => Op::Retype {
                untyped: untyped_slot(w, rng),
                kind: Kind::Notification,
                bits: 0,
                dsts: vec![empty_slot(w, rng)],
            },
            1..=3 => Op::Signal(match rng.pick(&w.slots_where(is)) {
                Some(slot) => slot,
                None => slot_of(w, rng, Kind::Notification),
            }),
            // A capability with a badge, whose bits a signal through
            // it adds (review finding C-N-2).
            4 => Op::Mint(
                match rng.pick(&w.slots_where(is)) {
                    Some(slot) => slot,
                    None => slot_of(w, rng, Kind::Notification),
                },
                empty_slot(w, rng),
                any_rights(rng),
                [0, 1, 1 << 63][rng.below(3)],
            ),
            _ => {
                // Often at a notification where a thread waits
                // already: the place is refused or taken.
                let waited: Vec<ObjId> = threads
                    .iter()
                    .filter_map(|t| match w.model.wait_of(*t) {
                        Some(Wait::Notified { notification, .. }) => Some(notification.0),
                        _ => None,
                    })
                    .collect();
                let at = match rng.pick(&waited) {
                    Some(n) if rng.chance(50) => {
                        near(w, rng, root, |c| c.is_some_and(|c| c.obj == n))
                    }
                    _ => near(w, rng, root, is),
                };
                Op::Wait(thread, address(w, rng, root, at), rng.chance(85))
            }
        };
    }
    let roll = match rng.below(100) {
        // Nobody can run: end a wait from outside, or start a thread.
        _ if ready.is_empty() && rng.chance(40) => 96,
        r if !holding.is_empty() && rng.chance(30) => 65 + r % 15,
        r if !with_receivers.is_empty() && rng.chance(35) => {
            [8 + r % 30, 80 + r % 10][rng.below(2)]
        }
        r if !with_callers.is_empty() && rng.chance(35) => 38 + r % 27,
        r => r,
    };
    match roll {
        0..=7 => Op::Retype {
            untyped: untyped_slot(w, rng),
            kind: [Kind::Endpoint, Kind::Reply, Kind::Reply, Kind::Thread][rng.below(4)],
            bits: 0,
            dsts: vec![empty_slot(w, rng)],
        },
        8..=37 => {
            let ep = rng.pick(&with_receivers).filter(|_| rng.chance(80));
            let via = near(w, rng, root, to(ep));
            let items = offered(rng)
                .into_iter()
                .map(|s| (address(w, rng, root, s), any_give(rng)))
                .collect();
            Op::Call(
                thread,
                address(w, rng, root, via),
                items,
                taking(rng),
                any_accept(rng),
                any_budget(rng),
            )
        }
        38..=64 => {
            let ep = rng.pick(&with_callers).filter(|_| rng.chance(80));
            let at = near(w, rng, root, to(ep));
            let by = near(w, rng, root, |c| {
                c.is_some_and(|c| c.kind == Kind::Reply && w.model.held_by(c.obj).is_none())
            });
            Op::Recv(
                thread,
                address(w, rng, root, at),
                address(w, rng, root, by),
                taking(rng),
                any_accept(rng),
                any_budget(rng),
            )
        }
        65..=79 => {
            let held = rng.pick(&holding).filter(|_| rng.chance(85));
            let by = match rng.pick(&w.slots_where(|c| c.is_some_and(|c| Some(c.obj) == held))) {
                Some(slot) => slot,
                None => slot_of(w, rng, Kind::Reply),
            };
            // What the Reply object says of its caller, asked now
            // and then in place of the answer.
            if roll == 79 {
                return Op::ReplyAsks(by);
            }
            Op::Reply(
                by,
                offered(rng)
                    .into_iter()
                    .map(|s| (s, any_give(rng)))
                    .collect(),
            )
        }
        80..=89 => {
            let ep = rng.pick(&with_receivers).filter(|_| rng.chance(80));
            let via = match rng.pick(&w.slots_where(to(ep))) {
                Some(slot) => slot,
                None => slot_of(w, rng, Kind::Endpoint),
            };
            Op::SendNow(
                via,
                offered(rng)
                    .into_iter()
                    .map(|s| (s, any_give(rng)))
                    .collect(),
                any_budget(rng),
            )
        }
        96 => {
            let thread = slot_of(w, rng, Kind::Thread);
            if rng.chance(50) {
                Op::Suspend(thread)
            } else {
                Op::Resume(thread)
            }
        }
        _ => thread_op(w, rng),
    }
}

fn plain_op(w: &World, rng: &mut Rng) -> Op {
    if w.ipc && rng.chance(65) {
        return wait_op(w, rng);
    }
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
    random_calls(None);
}

/// The same calls where a `Retype` zeroes eight words a call:
/// most are made again and again, with whatever the walk does to the
/// memory between (another `Retype` of another size, a revoke, the
/// last object's end), and after every step the memory said to be
/// clean is read and is zero (kernel spec §3.4a).
#[test]
fn random_calls_with_zeroing_in_small_steps_leave_only_zeros_where_clean() {
    random_calls(Some(64));
}

fn random_calls(zero_step: Option<u64>) {
    const PER_WORLD: u64 = 250;
    let worlds = steps() / PER_WORLD / if zero_step.is_some() { 4 } else { 1 };
    let mut total = Seen::default();
    for seed in 1..=worlds {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        // Every third world has its memory in two ranges.
        let mut w = if seed % 3 == 0 {
            World::boot_two_ranges()
        } else {
            World::boot()
        };
        if let Some(bytes) = zero_step {
            w.zero_in_steps_of(bytes);
        }
        let mut again: Option<Op> = None;
        for _ in 0..PER_WORLD {
            let live = |c: &ObjId| !w.model.obj_view(*c).unwrap().dying;
            if !w.cnodes().iter().any(live) {
                // No CNode is left that a call can name a slot in.
                total.emptied += 1;
                break;
            }
            // A call that only zeroed is most often made again, as a
            // caller would, and sometimes not, so that the next call on
            // that memory is another's.
            let op = match again.take() {
                Some(op) if rng.chance(70) => op,
                _ => any_op(&w, &mut rng),
            };
            let zeroed = w.seen.zero_steps;
            let _ = w.apply(&op);
            if w.seen.zero_steps > zeroed {
                again = Some(op);
            }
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
        total.zero_steps += s.zero_steps;
        total.clean_words += s.clean_words;
        total.clean_lost += s.clean_lost;
        for (name, n) in s.refused {
            *total.refused.entry(name).or_default() += n;
        }
    }
    println!("{total:?}");
    if zero_step.is_some() {
        // Calls that only zeroed; objects made all the same, and memory
        // that came back and was made into objects again; clean memory
        // standing between steps, read; and a reset that found some.
        assert!(total.zero_steps > worlds, "{}", total.zero_steps);
        assert!(total.done > worlds * 10 && total.freed > 0 && total.reused_headers > 0);
        assert!(total.clean_words > worlds && total.clean_lost > 0);
        return;
    }
    assert_eq!(total.zero_steps, 0);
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
        w.kernel
            .retype(zero, ObjectType::CNode, 3, &[free])
            .map(|_| ()),
        refused
    );
    assert_eq!(
        w.kernel
            .retype(untyped, ObjectType::CNode, 3, &[zero])
            .map(|_| ()),
        refused
    );
    assert_eq!(
        w.kernel
            .retype(untyped, ObjectType::CNode, 3, &[free, zero])
            .map(|_| ()),
        refused
    );
    assert!(w.kernel == before);
    w.compare("calls on index 0");
}

/// Memory that held data is zero again in whatever is made there next,
/// by whatever way it comes back: as a frame from the same untyped
/// object after its reset, or through a smaller untyped object, which
/// is not zeroed and so starts with nothing clean (kernel spec §3.4a,
/// review finding C-Z-1). Zeroing goes a quarter of a page a call.
#[test]
fn memory_that_held_data_is_zeroed_again_step_by_step_in_what_is_made_there() {
    let mut w = World::boot();
    w.zero_in_steps_of(1024);
    let u = S::BOOT_UNTYPED_SLOT;
    let retype = |untyped, kind, bits, dst| Op::Retype {
        untyped,
        kind,
        bits,
        dsts: vec![dst],
    };
    // The call made until it makes: how often it only zeroed.
    let until_made = |w: &mut World, op: &Op| {
        let mut again = 0;
        while w.apply(op) == Ok(false) {
            again += 1;
            assert!(again < 100);
        }
        again
    };
    let marks = |w: &World, slot: SlotRef| {
        let h = w.kernel.cap(w.slot_at(slot)).unwrap().unwrap().object;
        let mem = w.kernel.mem();
        (h.watermark(mem).unwrap(), h.clean(mem).unwrap())
    };
    // Every word from `from` on of the memory the capability's untyped
    // object has, up to its headers, set to ones: what was there.
    let scribble = |w: &mut World, slot: SlotRef, from: u64| {
        let h = w.kernel.cap(w.slot_at(slot)).unwrap().unwrap().object;
        let mem = w.kernel.mem();
        let (body, bits) = (h.body(mem).unwrap(), h.bits(mem).unwrap());
        let end = (1u64 << bits) - h.header_bytes(mem).unwrap() - 8 * HEADER_BYTES;
        for word in from / 8..end / 8 {
            columen_core::Mem::store(w.kernel.mem_mut(), body.word(word).unwrap(), u64::MAX)
                .unwrap();
        }
    };
    scribble(&mut w, u, 0);
    let frame = retype(u, Kind::Frame, 0, root(2));
    assert_eq!(until_made(&mut w, &frame), 3);
    assert_eq!(marks(&w, u), (4096, 4096));
    // The frame's owner writes it full, and some zeroing is done ahead
    // for a frame that is never made.
    scribble(&mut w, u, 0);
    assert_eq!(w.apply(&retype(u, Kind::Frame, 0, root(3))), Ok(false));
    assert_eq!(marks(&w, u), (4096, 5120));
    w.compare("zeroed ahead");

    // The frame goes, and all of it is the untyped object's again,
    // none of it clean.
    assert_eq!(w.apply(&Op::Delete(root(2), 1000)), Ok(true));
    assert_eq!(marks(&w, u), (0, 0));
    // As a smaller untyped object: made at once, not zeroed, nothing
    // clean in it, and the frame's data still there.
    assert_eq!(
        until_made(&mut w, &retype(u, Kind::Untyped, 13, root(3))),
        0
    );
    assert_eq!(marks(&w, root(3)), (0, 0));
    assert_eq!(marks(&w, u), (8192, 8192));
    let child = w.kernel.cap(w.slot_at(root(3))).unwrap().unwrap().object;
    let first = child.body(w.kernel.mem()).unwrap().word(0).unwrap();
    assert_eq!(columen_core::Mem::load(w.kernel.mem(), first), Ok(u64::MAX));
    // A frame from it is zeroed in full, a step a call.
    let inner = retype(root(3), Kind::Frame, 0, root(4));
    assert_eq!(until_made(&mut w, &inner), 3);
    let made = w.kernel.cap(w.slot_at(root(4))).unwrap().unwrap().object;
    let body = made.body(w.kernel.mem()).unwrap();
    assert_eq!(body, child.body(w.kernel.mem()).unwrap());
    for word in 0..512 {
        let at = body.word(word).unwrap();
        assert_eq!(columen_core::Mem::load(w.kernel.mem(), at), Ok(0));
    }
    assert_eq!(marks(&w, root(3)), (4096, 4096));

    // The parent zeroes ahead; the child's last object goes. Only the
    // child's numbers return.
    assert_eq!(w.apply(&retype(u, Kind::Frame, 0, root(5))), Ok(false));
    assert_eq!(marks(&w, u), (8192, 9216));
    assert_eq!(w.apply(&Op::Delete(root(4), 1000)), Ok(true));
    assert_eq!(marks(&w, root(3)), (0, 0));
    assert_eq!(marks(&w, u), (8192, 9216));
    // Another caller's object of another size takes what is clean and
    // the first goes on from where the memory is.
    assert_eq!(
        until_made(&mut w, &retype(u, Kind::Endpoint, 0, root(6))),
        0
    );
    assert_eq!(marks(&w, u).1, 9216);
    // The frame now starts at the next page, 12,288, and ends at
    // 16,384, which the headers do not leave room for.
    assert_eq!(
        w.apply(&retype(u, Kind::Frame, 0, root(5))),
        Err("NoMemory")
    );
    assert_eq!(marks(&w, u).1, 9216);
    w.compare("the end");
    assert!(w.seen.zero_steps == 8 && w.seen.clean_words > 0);
}

/// The gap before an object that must start at a multiple of its size
/// is zeroed like the object, and before it: nothing is said to be
/// clean that has not been zeroed, at any step on the way.
#[test]
fn the_gap_before_an_aligned_object_is_zeroed_before_the_object() {
    let mut w = World::boot();
    w.zero_in_steps_of(1024);
    let u = S::BOOT_UNTYPED_SLOT;
    let retype = |kind, dst| Op::Retype {
        untyped: u,
        kind,
        bits: 0,
        dsts: vec![dst],
    };
    let marks = |w: &World| {
        let h = w.kernel.cap(w.slot_at(u)).unwrap().unwrap().object;
        let mem = w.kernel.mem();
        (h.watermark(mem).unwrap(), h.clean(mem).unwrap())
    };
    // All of the memory holds something.
    let h = w.kernel.cap(w.slot_at(u)).unwrap().unwrap().object;
    let body = h.body(w.kernel.mem()).unwrap();
    for word in 0..(1u64 << UNTYPED_BITS) / 8 - 64 {
        columen_core::Mem::store(w.kernel.mem_mut(), body.word(word).unwrap(), u64::MAX).unwrap();
    }
    assert_eq!(w.apply(&retype(Kind::Endpoint, root(2))), Ok(true));
    let (small, _) = marks(&w);
    assert!(small > 0 && small < 1024);
    // A frame starts at the next page. Its first call zeroes from the
    // watermark, not from the frame.
    let frame = retype(Kind::Frame, root(3));
    assert_eq!(w.apply(&frame), Ok(false));
    assert_eq!(marks(&w), (small, small + 1024));
    w.compare("one step into the gap");
    let mut again = 1;
    while w.apply(&frame) == Ok(false) {
        again += 1;
        assert_eq!(marks(&w), (small, small + again * 1024));
    }
    // 8,192 bytes less the endpoint, a kilobyte a call.
    assert_eq!(again, (8192 - small).div_ceil(1024) - 1);
    assert_eq!(marks(&w), (8192, 8192));
    w.compare("the frame made");
}

/// Headers come from the far end, and memory zeroed ahead for a larger
/// object can reach up to where the next ones go. A call that makes
/// more objects than the one the zeroing was for writes its headers
/// there: clean gives way to where they begin, in both, and what is
/// still called clean is still zero.
#[test]
fn clean_memory_gives_way_to_the_headers_of_what_is_made_below_it() {
    let mut w = World::boot();
    let u = S::BOOT_UNTYPED_SLOT;
    let retype = |kind, dsts: &[u16]| Op::Retype {
        untyped: u,
        kind,
        bits: 0,
        dsts: dsts.iter().map(|i| root(*i)).collect(),
    };
    let marks = |w: &World| {
        let h = w.kernel.cap(w.slot_at(u)).unwrap().unwrap().object;
        let mem = w.kernel.mem();
        (
            h.watermark(mem).unwrap(),
            h.clean(mem).unwrap(),
            h.header_bytes(mem).unwrap(),
        )
    };
    // An endpoint that stays, and small objects made and deleted until
    // a frame at 8,192 fits with not a byte to spare.
    assert_eq!(w.apply(&retype(Kind::Endpoint, &[2])), Ok(true));
    while marks(&w).2 < 4032 {
        assert_eq!(w.apply(&retype(Kind::Reply, &[3])), Ok(true));
        assert_eq!(w.apply(&Op::Delete(root(3), 1000)), Ok(true));
    }
    let (mark, _, taken) = marks(&w);
    assert!(mark > 4096 && mark <= 8192 && taken == 4032);
    // One call zeroes all of the frame but its last word.
    w.zero_in_steps_of(12288 - mark - 8);
    let frame = retype(Kind::Frame, &[3]);
    assert_eq!(w.apply(&frame), Ok(false));
    assert_eq!(marks(&w), (mark, 12280, taken));
    w.compare("zeroed to the frame's last word");
    // Two small objects below: one header more than the frame would
    // have had, where the frame's end would have been.
    assert_eq!(w.apply(&retype(Kind::Reply, &[4, 5])), Ok(true));
    assert_eq!(marks(&w), (mark + 128, 12288 - 64, taken + 128));
    w.compare("headers where clean memory was");
    // The frame no longer fits.
    assert_eq!(w.apply(&frame), Err("NoMemory"));
    assert_eq!(marks(&w).1, 12288 - 64);
}

/// The one way clean memory is taken back whole, met on purpose and
/// often (the walks meet it a few times a run): an untyped object's
/// last child goes while zeroing done ahead for an object never made
/// still stands. Each time all the memory is filled with ones, and
/// whatever is made next is read zero at its birth.
#[test]
fn memory_is_reset_with_clean_memory_standing_time_and_again() {
    let u = S::BOOT_UNTYPED_SLOT;
    let retype = |kind, dst: u16| Op::Retype {
        untyped: u,
        kind,
        bits: 0,
        dsts: vec![root(dst)],
    };
    let marks = |w: &World| {
        let h = w.kernel.cap(w.slot_at(u)).unwrap().unwrap().object;
        let mem = w.kernel.mem();
        (
            h.watermark(mem).unwrap(),
            h.clean(mem).unwrap(),
            h.header_bytes(mem).unwrap(),
        )
    };
    // Ones from `from` up to where the headers begin.
    let fill = |w: &mut World, from: u64| {
        let h = w.kernel.cap(w.slot_at(u)).unwrap().unwrap().object;
        let body = h.body(w.kernel.mem()).unwrap();
        let end = (1u64 << UNTYPED_BITS) - marks(w).2;
        for word in from / 8..end / 8 {
            columen_core::Mem::store(w.kernel.mem_mut(), body.word(word).unwrap(), u64::MAX)
                .unwrap();
        }
    };
    let (mut lost, mut steps) = (0, 0);
    for seed in 1..=60u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut w = World::boot();
        w.zero_in_steps_of([64, 256, 1024][rng.below(3)]);
        fill(&mut w, 0);
        for _ in 0..10 {
            // One or two objects, made however many calls it takes.
            let kinds = [Kind::Frame, Kind::Endpoint, Kind::Reply, Kind::Notification];
            for dst in [2, 3].into_iter().take(1 + rng.below(2)) {
                let op = retype(kinds[rng.below(4)], dst);
                while w.apply(&op) == Ok(false) {}
            }
            // Some zeroing ahead for a frame, most often never made.
            let ahead = retype(Kind::Frame, 4);
            for _ in 0..1 + rng.below(6) {
                if w.apply(&ahead) != Ok(false) {
                    break;
                }
            }
            let (mark, clean, _) = marks(&w);
            lost += u64::from(clean > mark);
            // What is neither an object nor clean holds anything.
            fill(&mut w, clean);
            w.compare("filled beyond what is clean");
            for slot in [2, 3, 4] {
                let _ = w.apply(&Op::Delete(root(slot), 1000));
            }
            assert_eq!(marks(&w), (0, 0, 0));
            fill(&mut w, 0);
        }
        assert_eq!(w.seen.clean_lost, lost - steps);
        steps = lost;
    }
    assert!(lost > 400, "{lost}");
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
    grant_world_in(Box::new(World::boot_full()))
}

fn grant_world_in(mut w: Box<World>) -> (Box<World>, ObjId, ObjId) {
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
        let (mut w, second, third) = grant_world();
        // In every other world the address space has its page of trap
        // stubs from the start: the sealed frame, run by its ticket.
        if seed % 2 == 0 {
            let (stubs, leaf) = (slot(second, 4), object(&w, slot(second, 3)));
            let run = Op::Map(stubs, root(2), leaf, Access::Exec, Some(slot(third, 0)));
            assert_eq!(w.apply(&run), Ok(true));
            let register = Op::SetTrapPage(root(2), stubs, seed % 4 == 0);
            assert_eq!(w.apply(&register), Ok(true));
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
        total.trap_pages += s.trap_pages;
        total.trap_page_mapped += s.trap_page_mapped;
        total.trap_page_asked += s.trap_page_asked;
        total.trap_page_kept += s.trap_page_kept;
        total.mapped += s.mapped;
        total.endorsed += s.endorsed;
        total.devices_issued += s.devices_issued;
        total.path_asked += s.path_asked;
        total.path_refused += s.path_refused;
        total.devices_again += s.devices_again;
        total.attached += s.attached;
        total.detached += s.detached;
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
    // Devices: issued, issued again for a group whose last one was
    // gone, attached and taken away.
    assert!(
        total.devices_issued > 0
            && total.path_asked > total.path_refused
            && total.path_refused > 0
            && total.devices_again > 0
            && total.attached > 0
            && total.detached > 0,
        "devices: {total:?}"
    );
    // Trap pages: registered beyond the ones each second world begins
    // with, seen mapped, and kept clear of a mapping that asked for
    // their address; and the page itself mapped there again.
    assert!(total.trap_pages > worlds / 2 && total.trap_page_mapped > worlds);
    assert!(total.trap_page_kept > 0 && total.trap_page_asked > total.trap_page_kept);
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
    named_dead(&[
        ("slot", 9),
        ("slot", 11),
        ("PageTable header", 4),
        ("AddressSpace", 1),
    ]);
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
    dma_world_in(Box::new(World::boot_full()))
}

fn dma_world_in(w: Box<World>) -> (Box<World>, ObjId, ObjId, ObjId) {
    let (mut w, second, third) = grant_world_in(w);
    let at = |cnode, index| SlotRef { cnode, index };
    let domain = at(third, 2);
    w.apply(&Op::MakeDomain(
        S::BOOT_UNTYPED_SLOT,
        S::iommu_control_slot(),
        domain,
    ))
    .unwrap();
    // The first group's device stands behind the domain.
    let device = at(third, 6);
    w.apply(&Op::IssueDevice(S::iommu_control_slot(), 0, device))
        .unwrap();
    w.apply(&Op::Attach(domain, device)).unwrap();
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
    // The next entry is the kernel's, as it was before.
    assert_eq!(top.entry(k.mem(), 256).unwrap(), kernel_entry(0));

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

/// Its fault endpoint and its bound notification are another matter:
/// losing one ends no revoke, so while the thread takes back the
/// memory of one it may not take that, whether it has another or not.
/// And the revoke goes on.
#[test]
fn no_thread_takes_an_endpoint_or_a_notification_that_its_own_revoke_takes_back() {
    let (mut w, a, b) = thread_world();
    let (thread, time, memory) = (slot(a, 0), slot(a, 2), slot(a, 6));
    let retype = |untyped, kind, bits, dst| Op::Retype {
        untyped,
        kind,
        bits,
        dsts: vec![dst],
    };
    let boot = S::BOOT_UNTYPED_SLOT;
    for op in [
        retype(boot, Kind::Untyped, 11, memory),
        retype(memory, Kind::Notification, 0, slot(b, 0)),
        retype(memory, Kind::Endpoint, 0, slot(b, 1)),
        Op::Copy(slot(b, 0), slot(b, 2), Rights::ALL),
        Op::Copy(slot(b, 1), slot(b, 3), Rights::ALL),
        retype(boot, Kind::Notification, 0, slot(b, 4)),
        retype(boot, Kind::Endpoint, 0, slot(b, 5)),
        Op::SetSpace(thread, slot(a, 4)),
        Op::BindSched(thread, time),
        Op::Configure(S::sched_control_slot(), time, true),
        Op::Resume(thread),
    ] {
        assert_eq!(w.apply(&op), Ok(true), "{op:?}");
    }
    let t = object(&w, thread);
    assert_eq!(w.apply(&Op::RevokeAs(t, memory, 1)), Ok(false));
    for has in [false, true] {
        if has {
            for op in [
                Op::BindNotification(thread, Some(slot(b, 4))),
                Op::SetFaultEndpoint(thread, Some(slot(b, 5)), 9),
            ] {
                assert_eq!(w.apply(&op), Ok(true), "{op:?}");
            }
        }
        let left = (0..4).map(|i| slot(b, i)).filter(|s| {
            let cap = w.model.slot_view(*s).unwrap().cap;
            cap.is_some()
        });
        let left: Vec<SlotRef> = left.collect();
        assert!(left.len() == 3, "{left:?}");
        for s in left {
            let op = match w.model.slot_view(s).unwrap().cap.unwrap().kind {
                Kind::Notification => Op::BindNotification(thread, Some(s)),
                _ => Op::SetFaultEndpoint(thread, Some(s), 9),
            };
            assert_eq!(w.apply(&op), Err("RevokeInProgress"), "{op:?}");
        }
        assert_eq!(w.model.revoker(memory), Some(t));
    }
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
    device_world_in(Box::new(World::boot_device()))
}

fn device_world_in(mut w: Box<World>) -> (Box<World>, ObjId, ObjId) {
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
    // With a second range of device memory, its capability is where
    // the address space otherwise goes: the space is then made last,
    // in the third CNode.
    let second_range = Some(S::device_untyped_slot_of(1)).filter(|s| {
        let cap = w.model.slot_view(*s).ok().and_then(|v| v.cap);
        cap.is_some_and(|c| w.model.is_device(c.obj))
    });
    if second_range.is_none() {
        make(&mut w, u, Kind::AddressSpace, 0, vec![root(2)]);
    }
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
    let space = if second_range.is_some() {
        make(&mut w, u, Kind::AddressSpace, 0, vec![at(third, 4)]);
        at(third, 4)
    } else {
        root(2)
    };
    let chain = [
        TableAt::Top,
        TableAt::Lower,
        TableAt::Under(object(&w, at(second, 1))),
        TableAt::Under(object(&w, at(second, 2))),
    ];
    for (i, place) in chain.into_iter().enumerate() {
        w.apply(&Op::MapTable(at(second, i as u16), space, place))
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
    if let Some(range) = second_range {
        make(&mut w, range, Kind::Frame, 0, vec![at(third, 5)]);
    }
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
            // In the order of the model's objects, not a hash map's: a
            // world must run the same way each time.
            let tables: Vec<ObjId> = (0..OBJS as u16)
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

/// A world with threads that can wait: three threads that can run,
/// all with the same root CNode, which holds an endpoint, three
/// capabilities to Reply objects and a capability to a third CNode;
/// that one holds things to put in a message, a frame of device
/// memory among them. Returns the CNode the threads and their
/// SchedContexts are in, the threads' root CNode and the third.
fn wait_world() -> (Box<World>, ObjId, ObjId, ObjId) {
    wait_world_in(Box::new(World::boot_all(BIG_BITS, true, true, true)))
}

fn wait_world_in(mut w: Box<World>) -> (Box<World>, ObjId, ObjId, ObjId) {
    w.ipc = true;
    let make = |w: &mut World, untyped, kind, bits, dsts: Vec<SlotRef>| {
        assert_eq!(
            w.apply(&Op::Retype {
                untyped,
                kind,
                bits,
                dsts,
            }),
            Ok(true)
        );
    };
    let u = S::BOOT_UNTYPED_SLOT;
    let at = |cnode, index| SlotRef { cnode, index };
    // The first free slot of the root CNode: the third, unless the
    // world has an IrqControl object there.
    let home = (2..CN as u16)
        .map(root)
        .find(|r| w.model.slot_view(*r).unwrap().cap.is_none())
        .unwrap();
    make(&mut w, u, Kind::CNode, 0, vec![home]);
    let a = object(&w, home);
    make(&mut w, u, Kind::CNode, 0, vec![at(a, 5), at(a, 6)]);
    let (b, c) = (object(&w, at(a, 5)), object(&w, at(a, 6)));
    make(
        &mut w,
        u,
        Kind::Thread,
        0,
        vec![at(a, 0), at(a, 1), at(c, 3)],
    );
    make(
        &mut w,
        u,
        Kind::SchedContext,
        0,
        vec![at(a, 2), at(a, 3), at(c, 4)],
    );
    make(&mut w, u, Kind::AddressSpace, 0, vec![at(a, 4)]);
    make(&mut w, u, Kind::Frame, 0, vec![at(c, 0)]);
    // A frame of device memory, where the world has any.
    let has_device = w
        .model
        .slot_view(S::device_untyped_slot())
        .ok()
        .and_then(|v| v.cap)
        .is_some_and(|c| w.model.is_device(c.obj));
    let region = if has_device {
        S::device_untyped_slot()
    } else {
        u
    };
    make(&mut w, region, Kind::Frame, 0, vec![at(c, 1)]);
    make(&mut w, u, Kind::Untyped, 11, vec![at(c, 2)]);
    make(&mut w, u, Kind::Endpoint, 0, vec![at(b, 0)]);
    make(
        &mut w,
        u,
        Kind::Reply,
        0,
        vec![at(b, 1), at(b, 2), at(b, 4)],
    );
    assert_eq!(
        w.apply(&Op::CopyOwner(at(a, 6), at(b, 3), Rights::ALL)),
        Ok(true)
    );
    for (thread, sched) in [
        (at(a, 0), at(a, 2)),
        (at(a, 1), at(a, 3)),
        (at(c, 3), at(c, 4)),
    ] {
        for op in [
            Op::SetSpace(thread, at(a, 4)),
            Op::SetRoot(thread, at(a, 5), 1000),
            Op::BindSched(thread, sched),
            Op::Configure(S::sched_control_slot(), sched, true),
            Op::Resume(thread),
        ] {
            assert_eq!(w.apply(&op), Ok(true), "{op:?}");
        }
    }
    (w, a, b, c)
}

/// Threads that call, receive, answer and send, with and without
/// capabilities in the message, beside every other call: after each
/// one the kernel's memory says what the model says, each endpoint's
/// queue thread by thread, each Reply object and the thread it holds,
/// and for each thread what it waits in, every name it gave for that,
/// and how its last wait ended.
#[test]
fn threads_wait_meet_and_answer_alike_in_both() {
    const PER_WORLD: u64 = 200;
    let worlds = (steps() / 2) / PER_WORLD;
    let mut total = Seen::default();
    for seed in 1..=worlds {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let (mut w, _, _, _) = wait_world();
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
        total.callers_queued += s.callers_queued;
        total.receivers_queued += s.receivers_queued;
        total.held_for_answer += s.held_for_answer;
        total.asked += s.asked;
        total.asked_there += s.asked_there;
        total.asked_lost += s.asked_lost;
        total.asked_refused += s.asked_refused;
        total.notified += s.notified;
        total.signals_woke += s.signals_woke;
        total.waits_begun += s.waits_begun;
        total.bits_kept += s.bits_kept;
        total.badge_kept += s.badge_kept;
        total.signal_sent_away += s.signal_sent_away;
        total.wait_took_place += s.wait_took_place;
        total.cancelled += s.cancelled;
        total.peer_gone += s.peer_gone;
        total.sent_away += s.sent_away;
        total.met_by_call += s.met_by_call;
        total.met_by_recv += s.met_by_recv;
        total.answered += s.answered;
        total.words_met += s.words_met;
        total.words_answered += s.words_answered;
        total.words_queued += s.words_queued;
        total.words_gone += s.words_gone;
        total.sent += s.sent;
        total.carried_by_call += s.carried_by_call;
        total.carried_by_recv += s.carried_by_recv;
        total.carried_by_answer += s.carried_by_answer;
        total.carried_by_send += s.carried_by_send;
        total.device_in_message += s.device_in_message;
        total.sole_endpoints[0] += s.sole_endpoints[0];
        total.sole_endpoints[1] += s.sole_endpoints[1];
        total.endpoint_zombies += s.endpoint_zombies;
        total.endpoints_set_aside += s.endpoints_set_aside;
        total.queue_turns += s.queue_turns;
        for (name, n) in s.refused {
            *total.refused.entry(name).or_default() += n;
        }
    }
    println!("{total:?}");
    for name in [
        "InvalidSlot",
        "EmptySlot",
        "OccupiedSlot",
        "WrongKind",
        "NoRights",
        "BadArgument",
        "RevokeInProgress",
        "NotConfigured",
        "NotReady",
        "ReplyUsed",
        "NotAccepted",
    ] {
        assert!(
            total.refused.contains_key(name),
            "never refused with {name}"
        );
    }
    assert!(total.callers_queued > worlds && total.receivers_queued > worlds);
    assert!(total.held_for_answer > worlds, "few calls were delivered");
    assert!(
        total.sole_endpoints[0] > 0,
        "no thread kept an endpoint others wait at alive"
    );
    // What a Reply object says of its caller was asked of one that
    // held a caller, of one that had lost one, and of what would not
    // say.
    assert!(
        total.asked_there > 0 && total.asked_lost > 0 && total.asked_refused > 0,
        "Reply objects asked {}: {} with a caller, {} that lost one, {} refused",
        total.asked,
        total.asked_there,
        total.asked_lost,
        total.asked_refused
    );
    assert!(
        total.notified > worlds / 4
            && total.waits_begun > worlds / 8
            && total.signals_woke > 0
            && total.bits_kept > worlds / 8
            && total.badge_kept > 0
            && total.signal_sent_away > 0
            && total.wait_took_place > 0,
        "notifications: {} seen waiting, {} waits, {} woken, {} with bits",
        total.notified,
        total.waits_begun,
        total.signals_woke,
        total.bits_kept
    );
    assert!(total.met_by_call > worlds / 4 && total.met_by_recv > worlds / 4);
    assert!(total.answered > worlds / 4 && total.sent > worlds / 8);
    assert!(
        total.words_met > worlds / 4
            && total.words_answered > worlds / 4
            && total.words_queued > worlds
            && total.words_gone > 0,
        "the words of messages: {} met, {} answered, {} queued, {} gone",
        total.words_met,
        total.words_answered,
        total.words_queued,
        total.words_gone
    );
    assert!(total.carried_by_call > 0 && total.carried_by_recv > 0);
    assert!(total.carried_by_answer > 0 && total.carried_by_send > 0);
    assert!(total.cancelled > 0, "no wait was ended from outside");
    assert!(
        total.peer_gone > 0,
        "no endpoint or Reply went under a thread"
    );
    assert!(total.sent_away > 0, "no thread was sent away");
    assert!(total.endpoint_zombies > 0, "no endpoint died in steps");
    assert!(total.queue_turns > 0, "no queue changed kind");
    assert!(total.device_in_message > 0, "no device frame was sent");
    assert!(total.preempted > 0);
}

/// Make a thread able to run and to name slots: an address space, a
/// root CNode, a SchedContext with time, and resumed.
fn start(w: &mut World, thread: SlotRef, sched: SlotRef, space: SlotRef, cnode: SlotRef) {
    for op in [
        Op::SetSpace(thread, space),
        Op::SetRoot(thread, cnode, 1000),
        Op::BindSched(thread, sched),
        Op::Configure(S::sched_control_slot(), sched, true),
        Op::Resume(thread),
    ] {
        assert_eq!(w.apply(&op), Ok(true), "{op:?}");
    }
}

fn here(index: u16) -> A {
    A { via: None, index }
}

fn through(via: u16, index: u16) -> A {
    A {
        via: Some(via),
        index,
    }
}

/// A reserve in the kernel as in the model (kernel spec §6.2b), a
/// step at a time: a thread whose time is taken goes on on its
/// reserve; a revoke it began there ends when the reserve is taken
/// away; and time that is lent, with nobody left who holds it, is
/// no thread's reserve.
#[test]
fn a_reserve_is_set_used_and_taken_alike_in_both() {
    let (mut w, a, b, c) = wait_world();
    let at = |cnode, index| SlotRef { cnode, index };
    let (first, second, third) = (at(a, 0), at(a, 1), at(c, 3));
    let (t1, t2) = (object(&w, first), object(&w, second));
    let spare = at(c, 5);
    let make = Op::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::SchedContext,
        bits: 0,
        dsts: vec![spare],
    };
    assert_eq!(w.apply(&make), Ok(true));
    let control = S::sched_control_slot();
    assert_eq!(w.apply(&Op::Configure(control, spare, true)), Ok(true));
    let reserve = object(&w, spare);
    let time = |w: &World, t: ObjId| w.model.sched_of(t);

    // A reserve has time in it (review finding C-L-16): none is set
    // without, and none has it taken, whether the thread runs on it or
    // not.
    let empty = Op::Configure(control, spare, false);
    assert_eq!(w.apply(&empty), Ok(true));
    let set = Op::SetReserve(first, Some(spare));
    assert_eq!(w.apply(&set), Err("NotConfigured"));
    assert_eq!(w.apply(&Op::Configure(control, spare, true)), Ok(true));

    // Set, it is used the moment the thread's own time is taken.
    assert_eq!(w.apply(&set), Ok(true));
    assert_eq!(w.apply(&empty), Err("AlreadyBound"));
    assert_eq!(w.apply(&Op::Configure(control, spare, true)), Ok(true));
    assert_eq!(time(&w, t1), Some(object(&w, at(a, 2))));
    assert_eq!(w.apply(&Op::UnbindSched(at(a, 2))), Ok(true));
    assert_eq!(time(&w, t1), Some(reserve));
    assert!(w.model.can_run(t1));
    assert_eq!(w.apply(&empty), Err("AlreadyBound"));
    // A revoke it begins on its reserve ends with the reserve.
    for to in [5, 6] {
        assert_eq!(
            w.apply(&Op::Copy(at(c, 0), at(b, to), Rights::ALL)),
            Ok(true)
        );
    }
    assert_eq!(w.apply(&Op::RevokeAs(t1, at(c, 0), 1)), Ok(false));
    assert_eq!(w.model.revoker(at(c, 0)), Some(t1));
    assert_eq!(w.apply(&Op::UnbindSched(spare)), Ok(true));
    assert_eq!(w.model.revoker(at(c, 0)), None);
    assert_eq!((time(&w, t1), w.model.reserve_of(t1)), (None, None));
    assert!(!w.model.can_run(t1));
    assert_eq!(w.apply(&Op::UnbindSched(spare)), Err("NotMapped"));
    assert_eq!(w.apply(&Op::SetReserve(first, None)), Err("NotMapped"));

    // The second thread serves with no time of its own and is
    // deleted while it holds its caller's: that time is lent still,
    // and refused as a reserve.
    assert_eq!(w.apply(&Op::BindSched(first, at(a, 2))), Ok(true));
    let recv = Op::Recv(t2, here(0), here(1), vec![], Accept::ANY, 5);
    assert_eq!(w.apply(&recv), Ok(true));
    assert_eq!(w.apply(&Op::UnbindSched(at(a, 3))), Ok(true));
    let call = Op::Call(t1, here(0), vec![], vec![], Accept::ANY, 5);
    assert_eq!(w.apply(&call), Ok(true));
    let lent = object(&w, at(a, 2));
    assert_eq!(time(&w, t2), Some(lent));
    assert_eq!(w.apply(&Op::Delete(second, 99)), Ok(true));
    assert!(w.model.lent_of(lent).is_some());
    assert_eq!(time(&w, t1), None);
    assert_eq!(
        w.apply(&Op::SetReserve(third, Some(at(a, 2)))),
        Err("AlreadyMapped")
    );
    assert_eq!(w.apply(&Op::SetReserve(third, Some(spare))), Ok(true));
}

/// A server on its caller's time calls on, waits in the queue, and is
/// sent away by another thread's receive because the capability it
/// called through has gone. It goes on on the lent time, which is
/// lent still, and its answer gives the time back.
#[test]
fn a_server_on_lent_time_sent_away_from_its_own_call_goes_on_alike_in_both() {
    let (mut w, a, b, c) = wait_world();
    let at = |cnode, index| SlotRef { cnode, index };
    let (first, third) = (at(a, 0), at(c, 3));
    let (t1, t2, t3) = (object(&w, first), object(&w, at(a, 1)), object(&w, third));
    let recv = Op::Recv(t2, here(0), here(1), vec![], Accept::ANY, 5);
    assert_eq!(w.apply(&recv), Ok(true));
    assert_eq!(w.apply(&Op::UnbindSched(at(a, 3))), Ok(true));
    let call = Op::Call(t1, here(0), vec![], vec![], Accept::ANY, 5);
    assert_eq!(w.apply(&call), Ok(true));
    let lent = object(&w, at(a, 2));
    assert_eq!(w.model.sched_of(t2), Some(lent));
    // Its own call, through a copy that then goes.
    assert_eq!(
        w.apply(&Op::Copy(at(b, 0), at(b, 5), Rights::ALL)),
        Ok(true)
    );
    let on = Op::Call(t2, here(5), vec![], vec![], Accept::ANY, 5);
    assert_eq!(w.apply(&on), Ok(true));
    assert!(matches!(w.model.wait_of(t2), Some(Wait::Calling { .. })));
    assert_eq!(w.apply(&Op::Delete(at(b, 5), 5)), Ok(true));
    // The third thread's receive sends it away and waits.
    let other = Op::Recv(t3, here(0), here(2), vec![], Accept::ANY, 5);
    assert_eq!(w.apply(&other), Ok(true));
    assert!(matches!(w.model.wait_of(t3), Some(Wait::Receiving { .. })));
    assert_eq!(w.model.wait_of(t2), None);
    assert_eq!(w.model.answer(t2), Some(Err(Error::EmptySlot)));
    assert!(w.model.can_run(t2));
    assert_eq!(w.model.sched_of(t2), Some(lent));
    assert!(w.model.lent_of(lent).is_some());
    assert!(matches!(w.model.wait_of(t1), Some(Wait::Answering { .. })));
    // Its answer gives the time back.
    assert_eq!(w.apply(&Op::Reply(at(b, 1), vec![])), Ok(true));
    assert_eq!(
        (w.model.sched_of(t1), w.model.sched_of(t2)),
        (Some(lent), None)
    );
    assert!(w.model.lent_of(lent).is_none());
}

/// The same among cores that take their threads from queues, with a
/// deadline on the lender's call and the lent time moved to another
/// core meanwhile (review findings C-L-5 and C-L-8). The server, sent
/// away from its own call, joins the queue of the core its lent time
/// is on now; the lender's deadline stays on the core the server last
/// ran on until the new core takes the server, and goes there with
/// it. The old core's timer then fires for nothing, and the new
/// core's ends the lender's call and takes the time from the server
/// it runs. Directly and with the threads' calls as traps.
/// A count below one the kernel was told before does not set its
/// time back, and the kernel keeps by how much at most one lay
/// below: what a core whose counter is behind another's shows
/// (review finding C-T-14).
#[test]
fn a_count_below_an_earlier_one_is_kept_account_of() {
    let (mut w, ..) = run_world();
    w.advance(50);
    let now = w.kernel.now();
    assert_eq!(w.kernel.went_back(), 0);
    w.kernel.advance(now - 30);
    assert_eq!((w.kernel.now(), w.kernel.went_back()), (now, 30));
    w.kernel.advance(now - 10);
    w.kernel.advance(now);
    assert_eq!((w.kernel.now(), w.kernel.went_back()), (now, 30));
    w.advance(5);
    assert_eq!(w.kernel.went_back(), 30);
}

#[test]
fn a_server_on_lent_time_sent_away_among_cores_takes_its_lenders_deadline_along() {
    for traps in [false, true] {
        BY_TRAPS.set(traps);
        let (mut w, a, b, c, d) = run_world();
        if traps {
            trap_page(&mut w, a, d, Some(false));
            w.cored_mut().traps = true;
        }
        let (client, server, third) = (slot(a, 0), slot(a, 1), slot(c, 3));
        let (t1, t2, t3) = (object(&w, client), object(&w, server), object(&w, third));
        let spare = (0..8)
            .map(|i| slot(b, i))
            .rfind(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
            .expect("an empty slot in the root");
        let control = S::sched_control_slot();
        // The slot of the capability to a thread's SchedContext.
        let time_of = |w: &World, t: ObjId| {
            let time = w.model.sched_of(t).expect("a thread with time");
            let holds = |s: &SlotRef| {
                w.model
                    .cap(*s)
                    .ok()
                    .flatten()
                    .is_some_and(|c| c.obj == time)
            };
            let all = [a, b, c]
                .into_iter()
                .flat_map(|n| (0..8).map(move |i| slot(n, i)));
            all.into_iter().find(holds).expect("its capability")
        };
        let (time1, time2, time3) = (time_of(&w, t1), time_of(&w, t2), time_of(&w, t3));
        let lent = w.model.sched_of(t1).unwrap();
        let put = |w: &mut World, by_core: usize, time: SlotRef, on: u8| {
            w.cored_mut().on = Some(on);
            assert_eq!(
                by(w, by_core, Op::Configure(control, time, true)),
                JoinOutcome::Done
            );
            w.cored_mut().on = None;
        };
        let runs = |w: &World| [0, 1, 2].map(|core| w.cored().joined.running(core));
        let armed = |w: &World| [0, 1, 2].map(|core| w.cored().joined.armed(core));
        // A core each: the client on 0, the server on 1, the third
        // thread on 2.
        w.keep_queues();
        put(&mut w, 0, time2, 1);
        put(&mut w, 0, time3, 2);
        assert!(w.take(1) && w.take(2));
        assert_eq!(runs(&w), [Some(t1), Some(t2), Some(t3)]);
        // The server waits and has its time taken; the client's call,
        // with a deadline, lends it the client's, whose core takes it.
        let forever = u64::MAX;
        assert_eq!(
            by(&mut w, 1, Op::RecvUntil(here(0), here(1), forever)),
            JoinOutcome::Done
        );
        assert_eq!(by(&mut w, 0, Op::UnbindSched(time2)), JoinOutcome::Done);
        let until = w.model.now() + 50;
        assert_eq!(
            by(&mut w, 0, Op::CallUntil(here(0), until)),
            JoinOutcome::Done
        );
        assert_eq!(runs(&w), [Some(t2), None, Some(t3)]);
        assert_eq!(w.model.sched_of(t2), Some(lent));
        assert_eq!(w.model.timer_core(t1), Some(0));
        assert_eq!(armed(&w), [Some(until), None, None]);
        // The lent time is put on core 1. The server runs on where
        // it runs, and the lender's deadline stays with it.
        put(&mut w, 2, time1, 1);
        assert_eq!(w.model.home_of(t2), Some(1));
        assert_eq!(runs(&w), [Some(t2), None, Some(t3)]);
        assert_eq!(w.model.timer_core(t1), Some(0));
        // Its own call, through a copy that then goes; the third
        // thread's receive sends it away and waits.
        assert_eq!(
            by(&mut w, 2, Op::Copy(slot(b, 0), spare, Rights::ALL)),
            JoinOutcome::Done
        );
        assert_eq!(
            by(&mut w, 0, Op::CallUntil(here(spare.index), forever)),
            JoinOutcome::Done
        );
        assert!(matches!(w.model.wait_of(t2), Some(Wait::Calling { .. })));
        assert_eq!(by(&mut w, 2, Op::Delete(spare, 5)), JoinOutcome::Done);
        assert_eq!(
            by(&mut w, 2, Op::RecvUntil(here(0), here(2), forever)),
            JoinOutcome::Done
        );
        assert!(matches!(w.model.wait_of(t3), Some(Wait::Receiving { .. })));
        assert_eq!(w.model.wait_of(t2), None);
        assert_eq!(w.model.answer(t2), Some(Err(Error::EmptySlot)));
        // It is in the queue of the core its time is on now, and no
        // core runs it: the deadline is where it last ran.
        assert_eq!(w.model.queued_on(t2), Some(1));
        assert_eq!(runs(&w), [None, None, None]);
        assert!(w.model.lent_of(lent).is_some());
        assert_eq!(w.model.timer_core(t1), Some(0));
        assert_eq!(armed(&w), [Some(until), None, None]);
        // Core 1 is woken and takes it: the deadline comes along,
        // and the core's timer is set for it.
        w.halt(1);
        assert!(w.serve(1));
        assert_eq!(runs(&w), [None, Some(t2), None]);
        assert_eq!(w.model.answer(t2), None);
        assert_eq!(w.model.timer_core(t1), Some(1));
        assert_eq!(armed(&w), [Some(until), Some(until), None]);
        // The time comes. The old core's timer fires for nothing.
        w.advance(50);
        let seen = |w: &World| (w.cored().seen.timed_out, w.cored().seen.expired_for_nothing);
        let before = seen(&w);
        assert!(w.halt(0) && w.expire(0));
        assert_eq!(seen(&w), (before.0, before.1 + 1));
        assert!(matches!(w.model.wait_of(t1), Some(Wait::Answering { .. })));
        assert_eq!(runs(&w), [None, Some(t2), None]);
        // The new core's ends the call: the client has its time back
        // and the core, the server has none and waits for nothing.
        assert!(w.expire(1));
        assert_eq!(seen(&w), (before.0 + 1, before.1 + 1));
        assert_eq!(w.model.wait_of(t1), None);
        assert_eq!(
            (w.model.sched_of(t1), w.model.sched_of(t2)),
            (Some(lent), None)
        );
        assert!(w.model.lent_of(lent).is_none());
        assert_eq!(runs(&w), [None, Some(t1), None]);
        assert!(!w.model.can_run(t2) && w.model.wait_of(t2).is_none());
        assert_eq!(armed(&w), [None, None, None]);
        w.settle();
    }
}

/// Two lenders in a chain (asked for in the review of that test): a
/// client calls a passive server, which calls a second one, each
/// with a deadline, and the second runs on the client's time. The
/// time is put on another core; the second server's own call, a
/// third deep, ends at its deadline on that core's timer (there is
/// no fourth thread to send it away), and that core takes it: both
/// lenders' deadlines come along in the one take and the timer is
/// set for the earlier. Each then ends its call there, the later
/// lender's first: the time goes back a step at a time.
#[test]
fn a_server_two_calls_deep_takes_both_lenders_deadlines_along() {
    for traps in [false, true] {
        BY_TRAPS.set(traps);
        let (mut w, a, b, c, d) = run_world();
        if traps {
            trap_page(&mut w, a, d, Some(false));
            w.cored_mut().traps = true;
        }
        let (first, second, last) = (slot(a, 0), slot(a, 1), slot(c, 3));
        let (t1, t2, t3) = (object(&w, first), object(&w, second), object(&w, last));
        // An endpoint for the second server and one where nobody
        // receives, in the third CNode.
        let far: Vec<SlotRef> = (0..8)
            .map(|i| slot(c, i))
            .filter(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
            .collect();
        for dst in [far[0], far[1]] {
            let make = Op::Retype {
                untyped: S::BOOT_UNTYPED_SLOT,
                kind: Kind::Endpoint,
                bits: 0,
                dsts: vec![dst],
            };
            assert_eq!(w.apply(&make), Ok(true));
        }
        let (inner, beyond) = (through(3, far[0].index), through(3, far[1].index));
        let control = S::sched_control_slot();
        let time_of = |w: &World, t: ObjId| {
            let time = w.model.sched_of(t).expect("a thread with time");
            let holds = |s: &SlotRef| {
                w.model
                    .cap(*s)
                    .ok()
                    .flatten()
                    .is_some_and(|c| c.obj == time)
            };
            let all = [a, b, c]
                .into_iter()
                .flat_map(|n| (0..8).map(move |i| slot(n, i)));
            all.into_iter().find(holds).expect("its capability")
        };
        let (time1, time2, time3) = (time_of(&w, t1), time_of(&w, t2), time_of(&w, t3));
        let lent = w.model.sched_of(t1).unwrap();
        let put = |w: &mut World, by_core: usize, time: SlotRef, on: u8| {
            w.cored_mut().on = Some(on);
            assert_eq!(
                by(w, by_core, Op::Configure(control, time, true)),
                JoinOutcome::Done
            );
            w.cored_mut().on = None;
        };
        let runs = |w: &World| [0, 1, 2].map(|core| w.cored().joined.running(core));
        let armed = |w: &World| [0, 1, 2].map(|core| w.cored().joined.armed(core));
        let timers = |w: &World| (w.model.timer_core(t1), w.model.timer_core(t2));
        let times = |w: &World| [t1, t2, t3].map(|t| w.model.sched_of(t));
        // A core each; both servers wait and have their time taken.
        w.keep_queues();
        put(&mut w, 0, time2, 1);
        put(&mut w, 0, time3, 2);
        assert!(w.take(1) && w.take(2));
        let forever = u64::MAX;
        for (core, at, reply) in [(1, here(0), here(1)), (2, inner, here(2))] {
            assert_eq!(
                by(&mut w, core, Op::RecvUntil(at, reply, forever)),
                JoinOutcome::Done
            );
        }
        for time in [time2, time3] {
            assert_eq!(by(&mut w, 0, Op::UnbindSched(time)), JoinOutcome::Done);
        }
        // The chain: the client's call, then the first server's, on
        // core 0, which takes each server in turn.
        let now = w.model.now();
        let (long, short, own) = (now + 50, now + 30, now + 10);
        assert_eq!(
            by(&mut w, 0, Op::CallUntil(here(0), long)),
            JoinOutcome::Done
        );
        assert_eq!(
            by(&mut w, 0, Op::CallUntil(inner, short)),
            JoinOutcome::Done
        );
        assert_eq!(runs(&w), [Some(t3), None, None]);
        assert_eq!(times(&w), [None, None, Some(lent)]);
        assert_eq!(timers(&w), (Some(0), Some(0)));
        assert_eq!(armed(&w), [Some(short), None, None]);
        // The time is put on core 1, and the second server's own
        // call waits where nobody receives: its deadline is on the
        // core its time is on, which is told and sets its timer.
        // The lenders' deadlines are where it last ran.
        put(&mut w, 0, time1, 1);
        assert_eq!(by(&mut w, 0, Op::CallUntil(beyond, own)), JoinOutcome::Done);
        assert_eq!(runs(&w), [None, None, None]);
        assert_eq!(w.model.timer_core(t3), Some(1));
        assert!(w.halt(1) && w.retime(1));
        assert_eq!(timers(&w), (Some(0), Some(0)));
        assert_eq!(armed(&w), [Some(short), Some(own), None]);
        // Its call ends there and core 1 takes it: both lenders'
        // deadlines are on core 1, whose timer is set for the
        // earlier.
        w.advance(10);
        assert!(w.halt(1) && w.expire(1));
        assert_eq!(runs(&w), [None, Some(t3), None]);
        assert_eq!(times(&w), [None, None, Some(lent)]);
        assert_eq!(timers(&w), (Some(1), Some(1)));
        assert_eq!(armed(&w), [Some(short), Some(short), None]);
        // The earlier comes. The old core's timer fires for nothing;
        // the new core's ends the first server's call, which has the
        // time again and the core, with the client's deadline.
        w.advance(20);
        let seen = |w: &World| (w.cored().seen.timed_out, w.cored().seen.expired_for_nothing);
        let before = seen(&w);
        assert!(w.halt(0) && w.expire(0));
        assert_eq!(seen(&w), (before.0, before.1 + 1));
        assert_eq!(runs(&w), [None, Some(t3), None]);
        assert!(w.expire(1));
        assert_eq!(seen(&w), (before.0 + 1, before.1 + 1));
        assert_eq!(runs(&w), [None, Some(t2), None]);
        assert_eq!(times(&w), [None, Some(lent), None]);
        assert_eq!(w.model.timer_core(t1), Some(1));
        assert_eq!(armed(&w), [None, Some(long), None]);
        assert!(!w.model.can_run(t3));
        // And the later: the client has its time and the core.
        w.advance(20);
        assert!(w.expire(1));
        assert_eq!(seen(&w), (before.0 + 2, before.1 + 1));
        assert_eq!(runs(&w), [None, Some(t1), None]);
        assert_eq!(times(&w), [Some(lent), None, None]);
        assert!(w.model.lent_of(lent).is_none());
        assert_eq!(armed(&w), [None, None, None]);
        w.settle();
    }
}

/// Three lenders in a chain (owed since the two): a client calls a
/// passive server, which calls a second, which calls a third, each
/// call with its deadline, the inner the earlier. The third server
/// runs on the client's time. That time is put on another core,
/// which takes the third server: all three lenders' deadlines come
/// along in the one take and the timer is set for the earliest.
/// Each call then ends there at its deadline, innermost first, and
/// the time goes back a step at a time. And with a reserve for the
/// third server: when its caller's deadline takes the lent time it
/// goes on with its reserve, and the two deadlines left stay with
/// the lent time. And with a budget on the lent time, on the reserve
/// or on both (review question C-B-8): the core that ends the call
/// counts the lent time up to that moment and not after, and the
/// reserve from then on. With no budget on either the server leaves
/// that core all the same (C-B-9).
#[test]
fn a_server_three_calls_deep_takes_all_three_lenders_deadlines_along() {
    let (no, yes) = (false, true);
    let runs = [
        (no, (no, no)),
        (no, (yes, no)),
        (yes, (no, no)),
        (yes, (no, yes)),
        (yes, (yes, no)),
        (yes, (yes, yes)),
    ];
    for (reserve, budgets) in runs {
        three_deep(reserve, budgets);
    }
}

/// `budgets`: whether the lent time has a budget, and the reserve.
fn three_deep(reserve: bool, budgets: (bool, bool)) {
    let (mut w, a, b, c, d) = run_world();
    let (first, second, third) = (slot(a, 0), slot(a, 1), slot(c, 3));
    let (t1, t2, t3) = (object(&w, first), object(&w, second), object(&w, third));
    let empty = |w: &World, cnode: ObjId| -> Vec<SlotRef> {
        (0..8)
            .map(|i| slot(cnode, i))
            .filter(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
            .collect()
    };
    let (far, own, near) = (empty(&w, c), empty(&w, d), empty(&w, b));
    let (fourth, time4) = (own[0], own[1]);
    let made = [
        (Kind::Endpoint, far[0]),
        (Kind::Endpoint, far[1]),
        (Kind::Reply, near[0]),
        (Kind::Thread, fourth),
        (Kind::SchedContext, time4),
    ];
    for (kind, dst) in made {
        let make = Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind,
            bits: 0,
            dsts: vec![dst],
        };
        assert_eq!(w.apply(&make), Ok(true), "{kind:?}");
    }
    let control = S::sched_control_slot();
    for op in [
        Op::SetSpace(fourth, slot(a, 4)),
        Op::SetRoot(fourth, slot(a, 5), 1000),
        Op::BindSched(fourth, time4),
        Op::Configure(control, time4, true),
        Op::Resume(fourth),
    ] {
        assert_eq!(w.apply(&op), Ok(true), "{op:?}");
    }
    let t4 = object(&w, fourth);
    let (inner, inmost) = (through(3, far[0].index), through(3, far[1].index));
    let reply3 = here(near[0].index);
    let (time1, time2, time3) = (slot(a, 2), slot(a, 3), slot(c, 4));
    let lent = w.model.sched_of(t1).unwrap();
    let put = |w: &mut World, by_core: usize, time: SlotRef, on: u8| {
        w.cored_mut().on = Some(on);
        let how = by(w, by_core, Op::Configure(control, time, true));
        w.cored_mut().on = None;
        how
    };
    let runs = |w: &World| [0, 1, 2].map(|core| w.cored().joined.running(core));
    let armed = |w: &World| [0, 1, 2].map(|core| w.cored().joined.armed(core));
    let timers = |w: &World| [t1, t2, t3].map(|t| w.model.timer_core(t));
    let times = |w: &World| [t1, t2, t3, t4].map(|t| w.model.sched_of(t));
    // The servers receive, each on a core of its own (the third and
    // the fourth thread in turn on core 2), and have their time
    // taken.
    w.keep_queues();
    assert_eq!(put(&mut w, 0, time2, 1), JoinOutcome::Done);
    assert_eq!(put(&mut w, 0, time3, 2), JoinOutcome::Done);
    assert_eq!(put(&mut w, 0, time4, 2), JoinOutcome::Done);
    assert!(w.take(1) && w.take(2));
    let forever = u64::MAX;
    let waits = [
        (1, t2, here(0), here(1)),
        (2, t3, inner, here(2)),
        (2, t4, inmost, reply3),
    ];
    for (core, thread, at, reply) in waits {
        w.take(core);
        assert_eq!(w.cored().joined.running(core), Some(thread));
        let receive = Op::RecvUntil(at, reply, forever);
        assert_eq!(by(&mut w, core, receive), JoinOutcome::Done);
    }
    for time in [time2, time3, time4] {
        assert_eq!(by(&mut w, 0, Op::UnbindSched(time)), JoinOutcome::Done);
    }
    if budgets.1 {
        let small = Op::ConfigureBudget(control, time4, 5, 1000, 2);
        assert_eq!(by(&mut w, 0, small), JoinOutcome::Done);
    }
    if reserve {
        let set = Op::SetReserve(fourth, Some(time4));
        assert_eq!(by(&mut w, 0, set), JoinOutcome::Done);
    }
    // The chain, on core 0, which takes each server in turn.
    let now = w.model.now();
    let deadlines = [now + 60, now + 40, now + 20];
    for (at, until) in [here(0), inner, inmost].into_iter().zip(deadlines) {
        assert_eq!(by(&mut w, 0, Op::CallUntil(at, until)), JoinOutcome::Done);
    }
    assert_eq!(runs(&w), [Some(t4), None, None]);
    assert_eq!(times(&w), [None, None, None, Some(lent)]);
    assert_eq!(timers(&w), [Some(0); 3]);
    assert_eq!(armed(&w), [Some(now + 20), None, None]);
    // The time is put on core 1, which takes the third server: all
    // three deadlines are there, and its timer is set for the
    // earliest.
    if budgets.0 {
        let large = Op::ConfigureBudget(control, time1, 200, 1000, 1);
        assert_eq!(by(&mut w, 0, large), JoinOutcome::Done);
    } else {
        assert_eq!(put(&mut w, 0, time1, 1), JoinOutcome::Done);
    }
    // (A budget's new words stop the thread; other words do not.)
    assert_eq!(w.yield_core(0), !budgets.0);
    assert_eq!(timers(&w), [Some(0); 3]);
    assert!(w.halt(1) && w.serve(1));
    assert_eq!(runs(&w), [None, Some(t4), None]);
    assert_eq!(timers(&w), [Some(1); 3]);
    assert_eq!(armed(&w), [Some(now + 20), Some(now + 20), None]);
    // Each deadline comes in turn. The old core's timer fires once
    // for nothing. On the new core the inmost call ends: the third
    // server has no time (or goes on with its reserve, on the core
    // that is on, and takes no lender's deadline there), the second
    // has the lent time and the core.
    let seen = |w: &World| (w.cored().seen.timed_out, w.cored().seen.expired_for_nothing);
    let before = seen(&w);
    w.advance(20);
    assert!(w.halt(0) && w.expire(0));
    assert_eq!(seen(&w), (before.0, before.1 + 1));
    assert!(w.expire(1));
    assert_eq!(seen(&w), (before.0 + 1, before.1 + 1));
    // The core counted the lent time up to here and no further,
    // whoever goes on.
    let left = |w: &World, sched: Option<ObjId>| sched.and_then(|s| w.model.left_of(s));
    assert_eq!(left(&w, Some(lent)), budgets.0.then_some(180));
    let kept = w.model.reserve_of(t4);
    if reserve {
        // Its time is another now, the reserve, with a budget or
        // without: the core stops running the thread at once (review
        // finding C-B-9), with the whole of the reserve's budget
        // left, and runs the second server. The core the reserve is
        // on takes the third, and sets its timer for that budget's
        // end only: no lender's deadline is the third server's to
        // keep.
        assert_eq!(runs(&w)[1], Some(t3));
        assert_eq!(w.model.sched_of(t4), kept);
        assert_eq!(w.model.turn_of(t4), Some((2, 0)));
        assert_eq!(left(&w, kept), budgets.1.then_some(5));
        assert!(w.halt(2) && w.serve(2));
        assert_eq!(runs(&w)[2], Some(t4));
        assert_eq!(armed(&w)[2], budgets.1.then_some(now + 25));
    } else {
        assert!(!w.model.can_run(t4));
    }
    assert_eq!(runs(&w)[1], Some(t3));
    assert_eq!(armed(&w)[1], Some(now + 40));
    assert_eq!(timers(&w)[..2], [Some(1); 2]);
    w.advance(20);
    if reserve && budgets.1 {
        // The reserve's budget ends where the third server runs.
        assert!(w.expire(2));
        assert_eq!(runs(&w)[2], None);
        assert!(w.model.turn_of(t4).is_none() && !w.model.can_run(t4));
        assert_eq!(left(&w, kept), Some(0));
    }
    assert!(w.expire(1));
    assert_eq!(runs(&w)[1], Some(t2));
    assert_eq!(armed(&w)[1], Some(now + 60));
    assert!(!w.model.can_run(t3));
    w.advance(20);
    assert!(w.expire(1));
    assert_eq!(seen(&w).0, before.0 + 3);
    assert_eq!(runs(&w)[1], Some(t1));
    assert_eq!(w.model.sched_of(t1), Some(lent));
    assert!(w.model.lent_of(lent).is_none());
    assert_eq!(armed(&w)[1], budgets.0.then_some(now + 200));
    assert_eq!(left(&w, Some(lent)), budgets.0.then_some(140));
    assert_eq!(times(&w)[1..3], [None; 2]);
    w.settle();
}

/// A thread on its reserve that receives and meets a queued caller
/// has the caller's time from then on and is taken by the core that
/// time is on, where the caller's deadline is and ends the call
/// (review findings C-L-14 and C-B-9: it once ran on where it was,
/// and the deadline was moved to it). And with a caller that itself
/// runs on lent time: both lenders' deadlines.
#[test]
fn a_thread_on_its_reserve_that_meets_a_caller_has_the_lenders_deadlines_on_its_core() {
    for deep in [false, true] {
        let (mut w, a, b, c, _) = run_world();
        let (first, second, last) = (slot(a, 0), slot(a, 1), slot(c, 3));
        let (t1, t2, t3) = (object(&w, first), object(&w, second), object(&w, last));
        let far: Vec<SlotRef> = (0..8)
            .map(|i| slot(c, i))
            .filter(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
            .collect();
        for (kind, dst) in [(Kind::Endpoint, far[0]), (Kind::SchedContext, far[1])] {
            let make = Op::Retype {
                untyped: S::BOOT_UNTYPED_SLOT,
                kind,
                bits: 0,
                dsts: vec![dst],
            };
            assert_eq!(w.apply(&make), Ok(true));
        }
        let (inner, spare) = (through(3, far[0].index), far[1]);
        let reserve = object(&w, spare);
        let control = S::sched_control_slot();
        let time_of = |w: &World, t: ObjId| {
            let time = w.model.sched_of(t).expect("a thread with time");
            let holds = |s: &SlotRef| {
                w.model
                    .cap(*s)
                    .ok()
                    .flatten()
                    .is_some_and(|c| c.obj == time)
            };
            let all = [a, b, c]
                .into_iter()
                .flat_map(|n| (0..8).map(move |i| slot(n, i)));
            all.into_iter().find(holds).expect("its capability")
        };
        let (time2, time3) = (time_of(&w, t2), time_of(&w, t3));
        let lent = w.model.sched_of(t1).unwrap();
        let put = |w: &mut World, time: SlotRef, on: u8| {
            w.cored_mut().on = Some(on);
            assert_eq!(
                by(w, 0, Op::Configure(control, time, true)),
                JoinOutcome::Done
            );
            w.cored_mut().on = None;
        };
        let timers = |w: &World| (w.model.timer_core(t1), w.model.timer_core(t2));
        let forever = u64::MAX;
        w.keep_queues();
        // Who receives on its reserve, and on which core.
        let (server, its_time, its, core) = if deep {
            (last, time3, t3, 2)
        } else {
            (second, time2, t2, 1)
        };
        if deep {
            // The first server waits to receive, with no time.
            put(&mut w, time2, 1);
            assert!(w.take(1));
            assert_eq!(
                by(&mut w, 1, Op::RecvUntil(here(0), here(1), forever)),
                JoinOutcome::Done
            );
            assert_eq!(by(&mut w, 0, Op::UnbindSched(time2)), JoinOutcome::Done);
        }
        put(&mut w, spare, u8::try_from(core).unwrap());
        for op in [
            Op::SetReserve(server, Some(spare)),
            Op::UnbindSched(its_time),
        ] {
            assert_eq!(by(&mut w, 0, op), JoinOutcome::Done);
        }
        assert!(w.take(core));
        assert_eq!(w.cored().joined.running(core), Some(its));
        assert_eq!(w.model.sched_of(its), Some(reserve));
        // The call that waits where nobody receives, with a deadline
        // on core 0, where its time is.
        let now = w.model.now();
        let (long, short) = (now + 50, now + 30);
        let (at, reply) = if deep {
            assert_eq!(
                by(&mut w, 0, Op::CallUntil(here(0), long)),
                JoinOutcome::Done
            );
            assert_eq!(
                by(&mut w, 0, Op::CallUntil(inner, short)),
                JoinOutcome::Done
            );
            assert_eq!(timers(&w), (Some(0), Some(0)));
            (inner, here(2))
        } else {
            assert_eq!(
                by(&mut w, 0, Op::CallUntil(here(0), short)),
                JoinOutcome::Done
            );
            assert_eq!(w.model.timer_core(t1), Some(0));
            (here(0), here(1))
        };
        // The receive meets it. Its time is the caller's now and no
        // longer the reserve: it leaves its core (review finding
        // C-B-9) and the core that time is on takes it, where every
        // lender's deadline is already.
        assert_eq!(
            by(&mut w, core, Op::RecvUntil(at, reply, forever)),
            JoinOutcome::Done
        );
        assert_eq!(w.cored().joined.running(core), None);
        assert_eq!(w.model.sched_of(its), Some(lent));
        assert_eq!(w.model.turn_of(its), Some((0, 0)));
        // (Core 0 runs the third thread meanwhile, or nothing.)
        if w.cored().joined.running(0).is_some() {
            assert!(w.yield_core(0));
        } else {
            assert!(w.take(0) || (w.halt(0) && w.serve(0)));
        }
        assert_eq!(w.cored().joined.running(0), Some(its));
        if deep {
            assert_eq!(timers(&w), (Some(0), Some(0)));
        } else {
            assert_eq!(w.model.timer_core(t1), Some(0));
        }
        // The deadline comes, on that core: the time goes back, the
        // thread is on its reserve again and leaves this core for
        // the one its reserve is on.
        w.advance(30);
        let timed_out = w.cored().seen.timed_out;
        assert!(w.expire(0));
        assert_eq!(w.cored().seen.timed_out, timed_out + 1);
        assert_eq!(w.model.sched_of(its), Some(reserve));
        assert_ne!(w.cored().joined.running(0), Some(its));
        assert_eq!(
            w.model.turn_of(its).map(|(on, _)| usize::from(on)),
            Some(core)
        );
        assert!(w.model.sched_of(if deep { t2 } else { t1 }) == Some(lent));
        w.settle();
    }
}

/// A server whose reserve is used up for this period, on a caller's
/// time, answers and receives in one call (review finding C-L-15):
/// the answer gives that time back and leaves it on the empty
/// reserve, and it waits to receive all the same, the reserve off.
/// The next caller is served at once and not a period later. Its time
/// is not taken from the reserve meanwhile (review finding C-L-16).
#[test]
fn a_server_whose_reserve_is_used_up_answers_and_waits_for_the_next_caller() {
    let (mut w, a, _, c, _) = run_world();
    let (first, second) = (slot(a, 0), slot(a, 1));
    let (t1, t2) = (object(&w, first), object(&w, second));
    let spare = (0..8)
        .map(|i| slot(c, i))
        .find(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
        .unwrap();
    let make = Op::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::SchedContext,
        bits: 0,
        dsts: vec![spare],
    };
    assert_eq!(w.apply(&make), Ok(true));
    let reserve = object(&w, spare);
    let lent = w.model.sched_of(t1).unwrap();
    let control = S::sched_control_slot();
    let forever = u64::MAX;
    w.keep_queues();
    for op in [
        Op::ConfigureBudget(control, spare, 5, 1000, 1),
        Op::SetReserve(second, Some(spare)),
        Op::UnbindSched(slot(a, 3)),
    ] {
        assert_eq!(by(&mut w, 0, op), JoinOutcome::Done);
    }
    assert!(w.take(1));
    assert_eq!(w.cored().joined.running(1), Some(t2));
    assert_eq!(w.model.sched_of(t2), Some(reserve));
    // A caller waits. The server comes to receive with the last
    // of its reserve, and has the caller's time.
    let call = Op::CallUntil(here(0), forever);
    assert_eq!(by(&mut w, 0, call.clone()), JoinOutcome::Done);
    w.advance(5);
    assert_eq!(
        by(&mut w, 1, Op::RecvUntil(here(0), here(1), forever)),
        JoinOutcome::Done
    );
    assert_eq!(w.model.sched_of(t2), Some(lent));
    assert_eq!(w.model.left_of(reserve), Some(0));
    let none = Op::Configure(control, spare, false);
    assert!(w.take(0) || w.cored().joined.running(0).is_some());
    let refused = JoinOutcome::Refused(Error::AlreadyBound);
    assert_eq!(by(&mut w, 0, none), refused);
    let none = Op::ConfigureBudget(control, spare, 0, 1000, 1);
    assert_eq!(by(&mut w, 0, none), refused);
    let on = |w: &mut World, t: ObjId| {
        for _ in 0..3 {
            if w.cored().joined.running(0) == Some(t) {
                return;
            }
            if w.cored().joined.running(0).is_some() {
                w.yield_core(0);
            } else {
                let _ = w.take(0) || (w.halt(0) && w.serve(0));
            }
        }
        panic!("core 0 never came to {t:?}");
    };
    for _ in 0..2 {
        // On the caller's time, on the core that time is on.
        on(&mut w, t2);
        let both = Op::ReplyRecv(here(1), here(0), forever, None);
        assert_eq!(by(&mut w, 0, both), JoinOutcome::Done);
        assert!(matches!(w.model.wait_of(t2), Some(Wait::Receiving { .. })));
        assert_eq!(w.model.sched_of(t2), None);
        assert_eq!(w.model.sched_of(t1), Some(lent));
        // The caller has its answer and calls again.
        on(&mut w, t1);
        assert_eq!(by(&mut w, 0, call.clone()), JoinOutcome::Done);
        assert_eq!(w.model.sched_of(t2), Some(lent));
    }
    w.settle();
}

/// An endpoint with threads waiting, whose last capability lies in a
/// CNode made from other memory. Destroying that CNode does not wake
/// the threads, which would have whoever destroys the CNode pay for
/// every thread at an endpoint that is not its own: the endpoint's
/// zombie is set aside in the endpoint's own slot, and the revoke of
/// the endpoint's memory wakes them, one a step.
#[test]
fn an_endpoint_left_by_its_cnode_keeps_its_waiters_for_its_own_memory() {
    let (mut w, a, b, c) = wait_world();
    let at = |cnode, index| SlotRef { cnode, index };
    let make = |w: &mut World, untyped, kind, dsts: Vec<SlotRef>| {
        let op = Op::Retype {
            untyped,
            kind,
            bits: 0,
            dsts,
        };
        assert_eq!(w.apply(&op), Ok(true));
    };
    // A CNode from the boot memory, and in it the only capability to
    // an endpoint made from the small untyped object.
    make(&mut w, S::BOOT_UNTYPED_SLOT, Kind::CNode, vec![at(c, 5)]);
    let x = object(&w, at(c, 5));
    make(&mut w, at(c, 2), Kind::Endpoint, vec![at(x, 0)]);
    let endpoint = object(&w, at(x, 0));
    // Two threads receive there through a copy, which then goes.
    assert_eq!(
        w.apply(&Op::Copy(at(x, 0), at(b, 5), Rights::ALL)),
        Ok(true)
    );
    let (t1, t2) = (object(&w, at(a, 0)), object(&w, at(a, 1)));
    for (thread, reply) in [(t1, 1), (t2, 2)] {
        let op = Op::Recv(thread, here(5), here(reply), vec![], Accept::ANY, 5);
        assert_eq!(w.apply(&op), Ok(true));
    }
    assert_eq!(w.apply(&Op::Delete(at(b, 5), 5)), Ok(true));
    assert_eq!(w.model.waiters(endpoint), 2);
    // The CNode goes, a step at a time. Its destruction turns the
    // endpoint's capability into a zombie and sets it aside.
    let mut steps = 0;
    while w.apply(&Op::Delete(at(c, 5), 1)) == Ok(false) {
        steps += 1;
        assert!(steps < 40);
    }
    assert!(w.model.obj_view(x).unwrap().kind.is_none());
    let e = w.model.obj_view(endpoint).unwrap();
    assert!(e.dying && e.zombie_slot.is_some_and(|z| z.index == S::PARK_INDEX));
    assert!(w.seen.endpoints_set_aside > 0);
    // Nobody was woken, and nobody new waits there or meets them.
    assert_eq!(w.model.waiters(endpoint), 2);
    assert!(matches!(w.model.wait_of(t1), Some(Wait::Receiving { .. })));
    // The revoke of the endpoint's memory finishes it: a step for
    // each thread, the one that waited longest first.
    assert_eq!(w.apply(&Op::Revoke(at(c, 2), 1)), Ok(false));
    assert_eq!(w.model.answer(t1), Some(Err(Error::PeerGone)));
    assert_eq!(w.model.waiters(endpoint), 1);
    assert_eq!(w.apply(&Op::Revoke(at(c, 2), 1)), Ok(false));
    assert_eq!(w.model.answer(t2), Some(Err(Error::PeerGone)));
    let mut steps = 0;
    while w.apply(&Op::Revoke(at(c, 2), 1)) == Ok(false) {
        steps += 1;
        assert!(steps < 10);
    }
    assert!(w.model.obj_view(endpoint).unwrap().kind.is_none());
    // Their Reply objects hold nothing, and both can wait again.
    for (thread, reply) in [(t1, 1), (t2, 2)] {
        assert_eq!(w.model.held_by(object(&w, at(b, reply))), None);
        let op = Op::Recv(thread, here(0), here(reply), vec![], Accept::ANY, 5);
        assert_eq!(w.apply(&op), Ok(true));
    }
}

/// A sealed frame mapped executable through its ticket, and both
/// capabilities given away in one message, in either order. The
/// mapping goes once: giving away the second finds nothing left to
/// take away, and both arrive unmapped. The ticket given away alone
/// takes the mapping with it too, and a page table that is installed
/// is not given away at all.
#[test]
fn a_frame_and_its_ticket_in_one_message_lose_their_mapping_once() {
    for (frame_first, both) in [(true, true), (false, true), (false, false)] {
        let mut w = Box::new(World::boot_all(BIG_BITS, true, true, false));
        let at = |cnode, index| SlotRef { cnode, index };
        let make = |w: &mut World, kind, dsts: Vec<SlotRef>| {
            let op = Op::Retype {
                untyped: S::BOOT_UNTYPED_SLOT,
                kind,
                bits: 0,
                dsts,
            };
            assert_eq!(w.apply(&op), Ok(true));
        };
        make(&mut w, Kind::CNode, vec![root(2), root(4)]);
        let (a, b) = (object(&w, root(2)), object(&w, root(4)));
        make(&mut w, Kind::PageTable, (0..4).map(|i| at(a, i)).collect());
        make(&mut w, Kind::Frame, vec![at(a, 4)]);
        make(&mut w, Kind::AddressSpace, vec![at(a, 5)]);
        make(&mut w, Kind::Thread, vec![at(b, 0), at(b, 1)]);
        make(&mut w, Kind::SchedContext, vec![at(b, 2), at(b, 3)]);
        make(&mut w, Kind::CNode, vec![at(b, 4)]);
        let r = object(&w, at(b, 4));
        make(&mut w, Kind::Endpoint, vec![at(r, 0)]);
        make(&mut w, Kind::Reply, vec![at(r, 1)]);
        let chain = [
            TableAt::Top,
            TableAt::Lower,
            TableAt::Under(object(&w, at(a, 1))),
            TableAt::Under(object(&w, at(a, 2))),
        ];
        for (i, place) in chain.into_iter().enumerate() {
            w.apply(&Op::MapTable(at(a, i as u16), at(a, 5), place))
                .unwrap();
        }
        let (frame, ticket) = (at(a, 4), at(a, 6));
        w.apply(&Op::Seal(frame)).unwrap();
        w.apply(&Op::Endorse(frame, S::exec_grant_slot(), ticket))
            .unwrap();
        let last = object(&w, at(a, 3));
        let run = Op::Map(frame, at(a, 5), last, Access::Exec, Some(ticket));
        assert_eq!(w.apply(&run), Ok(true));
        assert_eq!(w.running(), 1);
        // The threads' root CNode reaches the first CNode with every
        // right, which giving away an owner's capability needs.
        assert_eq!(
            w.apply(&Op::CopyOwner(root(2), at(r, 2), Rights::ALL)),
            Ok(true)
        );
        start(&mut w, at(b, 0), at(b, 2), at(a, 5), at(b, 4));
        start(&mut w, at(b, 1), at(b, 3), at(a, 5), at(b, 4));
        let (t1, t2) = (object(&w, at(b, 0)), object(&w, at(b, 1)));
        let recv = Op::Recv(t1, here(0), here(1), vec![here(3), here(4)], Accept::ANY, 5);
        assert_eq!(w.apply(&recv), Ok(true));
        // A table that is installed stays where it is.
        let table = vec![(through(2, 1), Give::Move)];
        let call = Op::Call(t2, here(0), table, vec![], Accept::ANY, 5);
        assert_eq!(w.apply(&call), Err("AlreadyMapped"));
        assert_eq!(w.running(), 1);
        let (first, second) = if frame_first { (4, 6) } else { (6, 4) };
        let mut items = vec![(through(2, first), Give::Move)];
        if both {
            items.push((through(2, second), Give::Move));
        }
        let call = Op::Call(t2, here(0), items, vec![], Accept::ANY, 5);
        assert_eq!(w.apply(&call), Ok(true));
        assert_eq!(w.seen.carried_by_call, 1);
        assert_eq!(w.running(), 0, "the mapping went with what was given");
        assert!(w.seen.withdrawn > 0);
        let arrived = |i| w.model.slot_view(at(r, i)).unwrap();
        let (f, t) = if frame_first { (3, 4) } else { (4, 3) };
        assert_eq!(arrived(t).cap.unwrap().kind, Kind::ExecGrant);
        assert!(arrived(t).runs.is_none());
        let f = if both {
            assert_eq!(arrived(f).cap.unwrap().kind, Kind::Frame);
            assert!(arrived(f).mapping.is_none());
            assert!(w.model.slot_view(frame).unwrap().cap.is_none());
            at(r, f)
        } else {
            // The frame stayed, unmapped.
            assert!(arrived(f).cap.is_none());
            assert!(w.model.slot_view(frame).unwrap().mapping.is_none());
            frame
        };
        // It runs again through the ticket where it is now.
        let again = Op::Map(f, at(a, 5), last, Access::Exec, Some(at(r, t)));
        assert_eq!(w.apply(&again), Ok(true));
        assert_eq!(w.apply(&Op::Reply(at(r, 1), vec![])), Ok(true));
        assert_eq!(w.model.answer(t2), Some(Ok(0)));
    }
}

/// Frames of device memory in a message: copies of capabilities to
/// two frames of one device region are counted together on the
/// region, a frame that is mapped arrives unmapped when it is given
/// away, and what the receiver does not accept stays where it was.
#[test]
fn device_frames_cross_in_a_message_counted_on_their_region() {
    let mut w = Box::new(World::boot_all(BIG_BITS, true, true, true));
    let at = |cnode, index| SlotRef { cnode, index };
    let make = |w: &mut World, untyped, kind, dsts: Vec<SlotRef>| {
        let op = Op::Retype {
            untyped,
            kind,
            bits: 0,
            dsts,
        };
        assert_eq!(w.apply(&op), Ok(true));
    };
    let u = S::BOOT_UNTYPED_SLOT;
    make(&mut w, u, Kind::CNode, vec![root(2)]);
    let a = object(&w, root(2));
    make(&mut w, u, Kind::Thread, vec![at(a, 0), at(a, 1)]);
    make(&mut w, u, Kind::SchedContext, vec![at(a, 2), at(a, 3)]);
    make(&mut w, u, Kind::AddressSpace, vec![at(a, 4)]);
    make(&mut w, u, Kind::CNode, vec![at(a, 5), at(a, 6)]);
    let (r, d) = (object(&w, at(a, 5)), object(&w, at(a, 6)));
    make(&mut w, u, Kind::Endpoint, vec![at(r, 0)]);
    make(&mut w, u, Kind::Reply, vec![at(r, 1)]);
    let dev = S::device_untyped_slot();
    make(&mut w, dev, Kind::Frame, (0..3).map(|i| at(d, i)).collect());
    make(
        &mut w,
        u,
        Kind::PageTable,
        (3..7).map(|i| at(d, i)).collect(),
    );
    let chain = [
        TableAt::Top,
        TableAt::Lower,
        TableAt::Under(object(&w, at(d, 4))),
        TableAt::Under(object(&w, at(d, 5))),
    ];
    for (i, place) in chain.into_iter().enumerate() {
        w.apply(&Op::MapTable(at(d, 3 + i as u16), at(a, 4), place))
            .unwrap();
    }
    let last = object(&w, at(d, 6));
    let map = Op::Map(at(d, 2), at(a, 4), last, Access::Write, None);
    assert_eq!(w.apply(&map), Ok(true));
    assert_eq!(
        w.apply(&Op::CopyOwner(at(a, 6), at(r, 2), Rights::ALL)),
        Ok(true)
    );
    start(&mut w, at(a, 0), at(a, 2), at(a, 4), at(a, 5));
    start(&mut w, at(a, 1), at(a, 3), at(a, 4), at(a, 5));
    let (t1, t2) = (object(&w, at(a, 0)), object(&w, at(a, 1)));
    let region = w.model.slot_view(dev).unwrap().cap.unwrap().obj;
    let counted = |w: &World| w.headers[&region.0].children(w.kernel.mem()).unwrap();
    assert_eq!(counted(&w), 3);

    // Copies only: the mapped frame, given away, is not accepted, and
    // nothing of the message arrives.
    let recv = |accept| {
        Op::Recv(
            t1,
            here(0),
            here(1),
            vec![here(3), here(4), here(5)],
            accept,
            5,
        )
    };
    let call = Op::Call(
        t2,
        here(0),
        vec![
            (through(2, 0), Give::Copy(Rights::ALL)),
            (through(2, 1), Give::Copy(Rights::READ)),
            (through(2, 2), Give::Move),
        ],
        vec![],
        Accept::ANY,
        5,
    );
    assert_eq!(w.apply(&recv(Accept::COPIES)), Ok(true));
    assert_eq!(w.apply(&call), Err("NotAccepted"));
    assert_eq!(counted(&w), 3);
    assert!(w.model.slot_view(at(d, 2)).unwrap().mapping.is_some());
    // The receiver still waits. Its wait is ended from outside, and
    // it receives again, accepting everything.
    assert_eq!(w.apply(&Op::Suspend(at(a, 0))), Ok(true));
    assert_eq!(w.apply(&Op::Resume(at(a, 0))), Ok(true));
    assert_eq!(w.apply(&recv(Accept::ANY)), Ok(true));
    assert_eq!(w.apply(&call), Ok(true));
    // Two more capabilities to frames of the region, and the third
    // moved: unmapped, the same frame.
    assert_eq!(counted(&w), 5);
    assert_eq!(w.seen.device_in_message, 1);
    assert!(w.model.slot_view(at(d, 2)).unwrap().cap.is_none());
    let moved = w.model.slot_view(at(r, 5)).unwrap();
    assert!(moved.cap.is_some() && moved.mapping.is_none());
    assert_eq!(
        w.model.slot_view(at(r, 4)).unwrap().cap.unwrap().rights,
        Rights::READ
    );
    assert_eq!(w.mappings().len(), 0);
    // It is registers still: mapped again where it is now.
    let map = Op::Map(at(r, 5), at(a, 4), last, Access::Write, None);
    assert_eq!(w.apply(&map), Ok(true));
    assert!(w.seen.registers_mapped > 0);
}

/// A thread that waits is judged again when it is met, by the
/// capability its address names then (C44-1, C45-2). While it waits,
/// the slot it named is emptied and filled with a weaker capability to
/// the same endpoint, or with a capability to another endpoint: the
/// thread is sent away with the error it would get for calling so now,
/// and the one that met it waits in its turn. Both for a receiver and
/// for a caller.
#[test]
fn a_waiter_whose_capability_was_exchanged_is_sent_away_when_met() {
    let (mut w, a, b, c) = wait_world();
    let at = |cnode, index| SlotRef { cnode, index };
    let (t1, t2) = (object(&w, at(a, 0)), object(&w, at(a, 1)));
    let endpoint = object(&w, at(b, 0));
    // A second endpoint, in the root CNode's slot 6.
    let other = Op::Retype {
        untyped: at(c, 2),
        kind: Kind::Endpoint,
        bits: 0,
        dsts: vec![at(b, 6)],
    };
    assert_eq!(w.apply(&other), Ok(true));
    let exchanges = [
        (Op::Copy(at(b, 0), at(b, 5), Rights::WRITE), Error::NoRights),
        (Op::Copy(at(b, 0), at(b, 5), Rights::READ), Error::NoRights),
        (
            Op::Copy(at(b, 6), at(b, 5), Rights::ALL),
            Error::BadArgument,
        ),
    ];
    for receiver_waits in [true, false] {
        for (exchange, error) in &exchanges {
            // The right taken away must be the one this side needs.
            let weak = matches!(exchange, Op::Copy(_, _, r) if *r != Rights::ALL);
            let keeps_its_own = matches!(exchange, Op::Copy(_, _, r)
                if *r == if receiver_waits { Rights::READ } else { Rights::WRITE });
            if weak && keeps_its_own {
                continue;
            }
            assert_eq!(
                w.apply(&Op::Copy(at(b, 0), at(b, 5), Rights::ALL)),
                Ok(true)
            );
            let recv = |t, via| Op::Recv(t, here(via), here(1), vec![], Accept::ANY, 5);
            let call = |t, via| Op::Call(t, here(via), vec![], vec![], Accept::ANY, 5);
            let (first, second) = if receiver_waits {
                (recv(t1, 5), call(t2, 0))
            } else {
                (call(t1, 5), recv(t2, 0))
            };
            assert_eq!(w.apply(&first), Ok(true));
            assert_eq!(w.model.waiters(endpoint), 1);
            assert_eq!(w.apply(&Op::Delete(at(b, 5), 5)), Ok(true));
            assert_eq!(w.model.waiters(endpoint), 1, "another capability is left");
            assert_eq!(w.apply(exchange), Ok(true));
            let sent_away = w.seen.sent_away;
            assert_eq!(w.apply(&second), Ok(true), "{exchange:?}");
            assert_eq!(w.model.answer(t1), Some(Err(*error)), "{exchange:?}");
            assert!(w.seen.sent_away > sent_away);
            // The second thread found nobody and waits itself.
            assert_eq!(w.model.waiters(endpoint), 1);
            assert!(w.model.wait_of(t2).is_some() && w.model.wait_of(t1).is_none());
            // It is taken out again, and the slot emptied.
            assert_eq!(w.apply(&Op::Suspend(at(a, 1))), Ok(true));
            assert_eq!(w.apply(&Op::Resume(at(a, 1))), Ok(true));
            assert_eq!(w.model.answer(t2), Some(Err(Error::Cancelled)));
            assert_eq!(w.model.waiters(endpoint), 0);
            assert_eq!(w.apply(&Op::Delete(at(b, 5), 5)), Ok(true));
        }
    }
}

/// `SetRoot` on a thread that waits and holds the last capability to
/// its root CNode ends the wait at once, also with no budget for the
/// destruction it has to begin: the names of the wait were given from
/// a root the thread is leaving (C47-1).
#[test]
fn set_root_ends_a_wait_before_it_has_budget_for_the_old_root() {
    let (mut w, a, b, _) = wait_world();
    let at = |cnode, index| SlotRef { cnode, index };
    let make = Op::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::CNode,
        bits: 0,
        dsts: vec![at(b, 5)],
    };
    assert_eq!(w.apply(&make), Ok(true));
    let x = object(&w, at(b, 5));
    assert_eq!(
        w.apply(&Op::Copy(at(b, 0), at(x, 0), Rights::ALL)),
        Ok(true)
    );
    assert_eq!(w.apply(&Op::Move(at(b, 4), at(x, 1))), Ok(true));
    assert_eq!(w.apply(&Op::SetRoot(at(a, 0), at(b, 5), 1000)), Ok(true));
    assert_eq!(w.apply(&Op::Delete(at(b, 5), 5)), Ok(true));
    let t1 = object(&w, at(a, 0));
    assert!(w.model.obj_view(x).unwrap().kind.is_some());
    let recv = Op::Recv(t1, here(0), here(1), vec![], Accept::ANY, 5);
    assert_eq!(w.apply(&recv), Ok(true));
    assert!(w.model.wait_of(t1).is_some());
    assert_eq!(w.apply(&Op::SetRoot(at(a, 0), at(a, 5), 0)), Ok(false));
    assert_eq!(w.model.wait_of(t1), None);
    assert_eq!(w.model.answer(t1), Some(Err(Error::Cancelled)));
    assert!(
        w.model.obj_view(x).unwrap().kind.is_some(),
        "nothing went yet"
    );
    let mut steps = 0;
    while w.apply(&Op::SetRoot(at(a, 0), at(a, 5), 1)) == Ok(false) {
        steps += 1;
        assert!(steps < 40);
    }
    assert!(w.model.obj_view(x).unwrap().kind.is_none());
    let recv = Op::Recv(t1, here(0), here(1), vec![], Accept::ANY, 5);
    assert_eq!(w.apply(&recv), Ok(true));
}

/// A thread that holds the last capability to its fault endpoint, with
/// threads waiting there (review finding C-F-5): another choice, the
/// thread's own deletion and a revoke of the endpoint's memory each wake
/// them a step at a time.
#[test]
fn the_last_capability_to_a_fault_endpoint_goes_in_steps_alike_in_both() {
    for end in 0..3 {
        let (mut w, a, b, c) = wait_world();
        let at = |cnode, index| SlotRef { cnode, index };
        // An endpoint from the smaller untyped memory, which the
        // callers and then the thread get.
        let make = Op::Retype {
            untyped: at(c, 2),
            kind: Kind::Endpoint,
            bits: 0,
            dsts: vec![at(b, 5)],
        };
        assert_eq!(w.apply(&make), Ok(true));
        let endpoint = object(&w, at(b, 5));
        let holder = at(a, 0);
        let callers = [object(&w, at(a, 1)), object(&w, at(c, 3))];
        assert_eq!(
            w.apply(&Op::SetFaultEndpoint(holder, Some(at(b, 5)), 0)),
            Ok(true)
        );
        for t in callers {
            let call = Op::Call(t, here(5), vec![], vec![], Accept::ANY, 5);
            assert_eq!(w.apply(&call), Ok(true));
        }
        assert_eq!(w.apply(&Op::Delete(at(b, 5), 5)), Ok(true));
        assert_eq!(w.model.caps_to(endpoint), 1);
        assert_eq!(w.model.waiters(endpoint), 2);
        let step = match end {
            0 => Op::SetFaultEndpoint(holder, None, 1),
            1 => Op::Delete(holder, 1),
            _ => Op::Revoke(at(c, 2), 1),
        };
        let mut turns = 0;
        while w.apply(&step) == Ok(false) {
            turns += 1;
            assert!(turns < 20, "end {end}");
        }
        assert!(turns > 1, "end {end}");
        // The thread is not of the endpoint's memory: deleted, it
        // sets the endpoint aside for whoever takes that memory back.
        let left = if end == 1 { 2 } else { 0 };
        assert_eq!(w.model.waiters(endpoint), left, "end {end}");
        while w.apply(&Op::Revoke(at(c, 2), 1)) == Ok(false) {}
        assert_eq!(w.model.waiters(endpoint), 0);
        assert!(callers.iter().all(|t| w.model.wait_of(*t).is_none()));
        assert!(w.model.obj_view(endpoint).unwrap().kind.is_none());
    }
}

/// What one waiting thread named is changed between its wait and the
/// meeting, one change at a time: its endpoint capability, its Reply
/// capability, what it offers, the slot it receives into, the CNode
/// capability its addresses pass through, its root. Each change is a
/// deletion, a move, an exchange for a weaker or another capability,
/// or a revoke. Then it is met. The random run seldom gets a change
/// in between (three planted faults there got past it), so every pair
/// is written out here; the kernel and the model must give the same
/// answers and hold the same state after each call, and the cases
/// must end in more than a few different ways.
#[test]
fn each_name_of_a_wait_is_followed_again_after_each_change() {
    use std::collections::BTreeMap;
    let at = |cnode, index| SlotRef { cnode, index };
    // Changes to the slots of the CNode the names pass through (c),
    // by index there, and to the way to it (the root CNode's slot 3,
    // the thread's root).
    #[derive(Clone, Copy, Debug)]
    enum Change {
        Nothing,
        Delete(u16),
        MoveAway(u16),
        Weaker(u16, Rights),
        Badged,
        OtherEndpoint,
        OtherReply,
        OtherItem,
        Fill,
        RevokeEndpoint,
        CutWay,
        NarrowWay(Rights),
        RevokeWay,
        NewRoot,
        Stop,
    }
    const VIA: u16 = 3;
    const BY: u16 = 4;
    const ITEM: u16 = 0;
    const INTO: u16 = 5;
    let mut changes = vec![Change::Nothing];
    for slot in [VIA, BY, ITEM, INTO] {
        changes.push(Change::Delete(slot));
        changes.push(Change::MoveAway(slot));
    }
    for rights in [Rights::READ, Rights::WRITE, Rights::NONE] {
        changes.push(Change::Weaker(VIA, rights));
        changes.push(Change::Weaker(ITEM, rights));
        changes.push(Change::NarrowWay(rights));
    }
    changes.extend([
        Change::NarrowWay(Rights::READ.union(Rights::WRITE)),
        Change::Badged,
        Change::OtherEndpoint,
        Change::OtherReply,
        Change::OtherItem,
        Change::Fill,
        Change::RevokeEndpoint,
        Change::CutWay,
        Change::RevokeWay,
        Change::NewRoot,
        Change::Stop,
    ]);
    let mut ends: BTreeMap<String, usize> = BTreeMap::new();
    let mut badge_seen = false;
    for receiver_waits in [true, false] {
        for give in [Give::Move, Give::Copy(Rights::READ)] {
            for change in &changes {
                for late in [false, true] {
                    // A change after the meeting matters only to a
                    // caller's answer.
                    if late && receiver_waits {
                        continue;
                    }
                    let (mut w, a, b, c) = wait_world();
                    let (t1, t2) = (object(&w, at(a, 0)), object(&w, at(a, 1)));
                    // Room in c: its thread and SchedContext go.
                    for op in [
                        Op::Delete(at(c, 3), 50),
                        Op::Delete(at(c, 4), 50),
                        Op::Copy(at(b, 0), at(c, VIA), Rights::ALL),
                        Op::Move(at(b, 4), at(c, BY)),
                        Op::Copy(at(c, ITEM), at(b, 6), Rights::ALL),
                    ] {
                        assert_eq!(w.apply(&op), Ok(true), "{op:?}");
                    }
                    let offered = vec![(through(3, ITEM), give)];
                    let wait = if receiver_waits {
                        Op::Recv(
                            t1,
                            through(3, VIA),
                            through(3, BY),
                            vec![through(3, INTO)],
                            Accept::ANY,
                            5,
                        )
                    } else {
                        Op::Call(
                            t1,
                            through(3, VIA),
                            offered,
                            vec![through(3, INTO)],
                            Accept::ANY,
                            5,
                        )
                    };
                    let meet = if receiver_waits {
                        let items = vec![(here(6), Give::Copy(Rights::ALL))];
                        Op::Call(t2, here(0), items, vec![], Accept::ANY, 5)
                    } else {
                        Op::Recv(t2, here(0), here(1), vec![here(5)], Accept::ANY, 5)
                    };
                    assert_eq!(w.apply(&wait), Ok(true), "{wait:?}");
                    let mut ops = Vec::new();
                    match *change {
                        Change::Nothing => {}
                        Change::Delete(i) => ops.push(Op::Delete(at(c, i), 50)),
                        Change::MoveAway(i) => ops.push(Op::Move(at(c, i), at(c, 6))),
                        Change::Weaker(i, rights) => {
                            let from = if i == VIA { at(b, 0) } else { at(b, 6) };
                            ops.push(Op::Delete(at(c, i), 50));
                            ops.push(Op::Copy(from, at(c, i), rights));
                        }
                        Change::Badged => {
                            ops.push(Op::Delete(at(c, VIA), 50));
                            ops.push(Op::Mint(at(b, 0), at(c, VIA), Rights::ALL, 7));
                        }
                        Change::OtherEndpoint => {
                            ops.push(Op::Delete(at(c, VIA), 50));
                            ops.push(Op::Retype {
                                untyped: at(c, 2),
                                kind: Kind::Endpoint,
                                bits: 0,
                                dsts: vec![at(c, VIA)],
                            });
                        }
                        Change::OtherReply => {
                            ops.push(Op::Delete(at(c, BY), 50));
                            ops.push(Op::Move(at(b, 2), at(c, BY)));
                        }
                        Change::OtherItem => {
                            ops.push(Op::Delete(at(c, ITEM), 50));
                            ops.push(Op::Copy(at(c, 1), at(c, ITEM), Rights::READ));
                        }
                        Change::Fill => ops.push(Op::Copy(at(b, 6), at(c, INTO), Rights::READ)),
                        Change::RevokeEndpoint => ops.push(Op::Revoke(at(b, 0), 50)),
                        Change::CutWay => ops.push(Op::Delete(at(b, 3), 50)),
                        Change::NarrowWay(rights) => {
                            ops.push(Op::Delete(at(b, 3), 50));
                            ops.push(Op::Copy(at(a, 6), at(b, 3), rights));
                        }
                        Change::RevokeWay => ops.push(Op::Revoke(at(a, 6), 50)),
                        Change::NewRoot => ops.push(Op::SetRoot(at(a, 0), at(a, 6), 50)),
                        Change::Stop => {
                            ops.push(Op::Suspend(at(a, 0)));
                            ops.push(Op::Resume(at(a, 0)));
                        }
                    }
                    if !late {
                        for op in &ops {
                            // Some changes are refused as they are
                            // (a slot already empty, a move of what
                            // is not there); both say so alike.
                            let _ = w.apply(op);
                        }
                    }
                    let met = w.apply(&meet);
                    if late {
                        for op in &ops {
                            let _ = w.apply(op);
                        }
                    }
                    // A caller that was heard gets its answer, with a
                    // capability for the slot it named.
                    let mut answered = None;
                    if !receiver_waits && w.model.held_by(object(&w, at(b, 1))) == Some(t1) {
                        let items = vec![(at(b, 6), Give::Copy(Rights::READ))];
                        let answer = w.apply(&Op::Reply(at(b, 1), items));
                        // Whatever the caller did to its own slots,
                        // the server is not refused and its Reply
                        // object is free: the caller has the error
                        // and the capability stayed (C-K4-1).
                        assert!(answer.is_ok(), "{change:?}: {answer:?}");
                        assert_eq!(w.model.held_by(object(&w, at(b, 1))), None);
                        assert!(w.model.wait_of(t1).is_none());
                        assert!(w.model.slot_view(at(b, 6)).unwrap().cap.is_some());
                        if answer == Ok(false) {
                            assert!(matches!(w.model.answer(t1), Some(Err(_))));
                            let free = Op::Recv(t2, here(0), here(1), vec![], Accept::ANY, 5);
                            assert_eq!(w.apply(&free), Ok(true), "the server serves on");
                        }
                        answered = Some(answer);
                    }
                    if matches!(change, Change::Badged) && !receiver_waits && !late {
                        assert_eq!(met, Ok(true));
                        assert_eq!(w.model.answer(t2), Some(Ok(7)), "the badge there now");
                        badge_seen = true;
                    }
                    let end = format!(
                        "{} {:?} / {:?} / {:?} / {:?}",
                        if receiver_waits { "recv" } else { "call" },
                        w.model.answer(t1),
                        w.model.wait_of(t1).is_some(),
                        met,
                        answered,
                    );
                    *ends.entry(end).or_default() += 1;
                }
            }
        }
    }
    assert!(badge_seen);
    for (end, n) in &ends {
        println!("{n:4} {end}");
    }
    let has = |part: &str| ends.keys().any(|k| k.contains(part));
    for part in [
        "NoRights",
        "BadArgument",
        "EmptySlot",
        "OccupiedSlot",
        "Cancelled",
        "PeerGone",
        "recv Some(Ok(",
        "call Some(Ok(",
        "Some(Ok(false))",
    ] {
        assert!(has(part), "no case ended with {part}");
    }
    assert!(ends.len() >= 12, "only {} different ends", ends.len());
}

/// Receivers that can no longer be served are sent away one for each
/// unit of the caller's budget, and a call out of budget has shortened
/// the queue by what it paid for and is to be made again (C44-3,
/// C49-1).
#[test]
fn a_call_sends_away_one_broken_receiver_for_each_unit_of_budget() {
    let (mut w, a, b, c) = wait_world();
    let at = |cnode, index| SlotRef { cnode, index };
    let (t1, t2, t3) = (
        object(&w, at(a, 0)),
        object(&w, at(a, 1)),
        object(&w, at(c, 3)),
    );
    let endpoint = object(&w, at(b, 0));
    for (thread, slot, reply) in [(t1, 5, 1), (t3, 6, 2)] {
        let copy = Op::Copy(at(b, 0), at(b, slot), Rights::ALL);
        assert_eq!(w.apply(&copy), Ok(true));
        let recv = Op::Recv(thread, here(slot), here(reply), vec![], Accept::ANY, 5);
        assert_eq!(w.apply(&recv), Ok(true));
        assert_eq!(w.apply(&Op::Delete(at(b, slot), 5)), Ok(true));
    }
    assert_eq!(w.model.waiters(endpoint), 2);
    let call = |budget| Op::Call(t2, here(0), vec![], vec![], Accept::ANY, budget);
    // Nothing paid, nothing done.
    assert_eq!(w.apply(&call(0)), Ok(false));
    assert_eq!(w.model.waiters(endpoint), 2);
    assert_eq!(w.model.answer(t1), None);
    // One unit: the receiver that waited longest goes, and the call
    // is to be made again.
    assert_eq!(w.apply(&call(1)), Ok(false));
    assert_eq!(w.model.waiters(endpoint), 1);
    assert_eq!(w.model.answer(t1), Some(Err(Error::EmptySlot)));
    assert_eq!(w.model.answer(t3), None);
    assert!(w.model.wait_of(t2).is_none());
    // The next unit sends the other away; with more the caller waits.
    assert_eq!(w.apply(&call(2)), Ok(true));
    assert_eq!(w.model.answer(t3), Some(Err(Error::EmptySlot)));
    assert_eq!(w.model.waiters(endpoint), 1);
    assert!(matches!(w.model.wait_of(t2), Some(Wait::Calling { .. })));
}

/// A thread waits at a notification through a capability that then
/// goes. A signal sends it away with the error and keeps its bits; a
/// capability with a badge adds the badge's bits to them, and the
/// next thread to wait takes the whole word at once. A thread that
/// wants the place of one that can no longer be served gets it
/// (review finding C-N-1).
#[test]
fn a_waiter_whose_capability_went_is_sent_away_and_the_bits_are_kept() {
    let (mut w, a, b, _) = wait_world();
    let at = |cnode, index| SlotRef { cnode, index };
    let (t1, t2) = (object(&w, at(a, 0)), object(&w, at(a, 1)));
    let (plain, badged) = (at(b, 5), at(b, 6));
    let make = Op::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::Notification,
        bits: 0,
        dsts: vec![plain],
    };
    assert_eq!(w.apply(&make), Ok(true));
    let n = object(&w, plain);
    let mint = Op::Mint(plain, badged, Rights::ALL, 0b1010);
    assert_eq!(w.apply(&mint), Ok(true));
    assert_eq!(w.apply(&Op::Wait(t1, here(6), true)), Ok(true));
    assert_eq!(w.model.waiter_of(n), Some(t1));
    assert_eq!(w.apply(&Op::Delete(badged, 5)), Ok(true));
    // Nobody is woken: the waiter goes with its error, the bit stays.
    assert_eq!(w.apply(&Op::Signal(plain)), Ok(false));
    assert_eq!(w.model.answer(t1), Some(Err(Error::EmptySlot)));
    assert_eq!(w.model.waiter_of(n), None);
    assert_eq!(w.model.bits_of(n), 1);
    assert_eq!(w.apply(&mint), Ok(true));
    assert_eq!(w.apply(&Op::Signal(badged)), Ok(false));
    assert_eq!(w.model.bits_of(n), 0b1011);
    // A look that does not wait takes the word; so would a wait.
    assert_eq!(w.apply(&Op::Wait(t2, here(6), false)), Ok(false));
    assert_eq!(w.model.answer(t2), Some(Ok(0b1011)));
    assert_eq!(w.model.bits_of(n), 0);
    assert_eq!(w.apply(&Op::Wait(t2, here(6), false)), Err("NotReady"));
    // One waits; a second is refused while the first can be served,
    // and takes the place once it cannot.
    assert_eq!(w.apply(&Op::Wait(t1, here(6), true)), Ok(true));
    assert_eq!(w.apply(&Op::Wait(t2, here(5), true)), Err("AlreadyBound"));
    assert_eq!(w.apply(&Op::Delete(badged, 5)), Ok(true));
    assert_eq!(w.apply(&Op::Wait(t2, here(5), true)), Ok(true));
    assert_eq!(w.model.answer(t1), Some(Err(Error::EmptySlot)));
    assert_eq!(w.model.waiter_of(n), Some(t2));
    // A signal with a badge wakes it with the badge's bits alone.
    assert_eq!(w.apply(&mint), Ok(true));
    assert_eq!(w.apply(&Op::Signal(badged)), Ok(true));
    assert_eq!(w.model.answer(t2), Some(Ok(0b1010)));
    assert_eq!(w.model.waiter_of(n), None);
}

/// An answer with capabilities the caller does not accept, or more of
/// them than it named slots for, lets the caller go with that error
/// and leaves the capabilities with the server, whose Reply object is
/// free again. The server's own mistakes are refused to the server
/// and the caller stays held (review finding C-K4-1).
#[test]
fn an_answer_the_caller_cannot_take_is_the_callers_loss() {
    let at = |cnode, index| SlotRef { cnode, index };
    for (items, error) in [
        (vec![(6, Give::Move)], Error::NotAccepted),
        (
            vec![(6, Give::Copy(Rights::READ)), (2, Give::Copy(Rights::ALL))],
            Error::OccupiedSlot,
        ),
    ] {
        let (mut w, a, b, c) = wait_world();
        let (t1, t2) = (object(&w, at(a, 0)), object(&w, at(a, 1)));
        let reply = object(&w, at(b, 1));
        assert_eq!(
            w.apply(&Op::Copy(at(c, 0), at(b, 6), Rights::ALL)),
            Ok(true)
        );
        let call = Op::Call(t1, here(0), vec![], vec![here(5)], Accept::COPIES, 5);
        assert_eq!(w.apply(&call), Ok(true));
        let recv = Op::Recv(t2, here(0), here(1), vec![], Accept::ANY, 5);
        assert_eq!(w.apply(&recv), Ok(true));
        assert_eq!(w.model.held_by(reply), Some(t1));
        // The server's own: a slot with nothing in it, one named twice.
        let empty = vec![(at(b, 5), Give::Copy(Rights::READ))];
        assert_eq!(w.apply(&Op::Reply(at(b, 1), empty)), Err("EmptySlot"));
        let twice = vec![(at(b, 6), Give::Copy(Rights::READ)); 2];
        assert_eq!(w.apply(&Op::Reply(at(b, 1), twice)), Err("BadArgument"));
        assert_eq!(w.model.held_by(reply), Some(t1));
        // Also the server's own: the capability to the boot memory
        // does not leave the boot-made CNode (C-L1). That the caller's
        // CNode is not that one is where the caller's slot lies, but
        // offering this capability is the server's act.
        if error == Error::OccupiedSlot {
            let any = Op::Call(t1, here(0), vec![], vec![here(5)], Accept::ANY, 5);
            let (mut w, ..) = wait_world();
            assert_eq!(w.apply(&any), Ok(true));
            assert_eq!(w.apply(&recv), Ok(true));
            let boot = vec![(S::BOOT_UNTYPED_SLOT, Give::Move)];
            let refused = w.apply(&Op::Reply(at(b, 1), boot));
            assert_eq!(refused, Err("BadArgument"));
            assert_eq!(w.model.held_by(reply), Some(t1));
            assert_eq!(w.model.answer(t1), None);
        }
        // The caller's.
        let items: Vec<_> = items.iter().map(|(i, g)| (at(b, *i), *g)).collect();
        assert_eq!(w.apply(&Op::Reply(at(b, 1), items)), Ok(false));
        assert_eq!(w.model.answer(t1), Some(Err(error)));
        assert_eq!(w.model.held_by(reply), None);
        assert!(w.model.slot_view(at(b, 6)).unwrap().cap.is_some());
        assert!(w.model.slot_view(at(b, 5)).unwrap().cap.is_none());
        assert_eq!(w.apply(&Op::Reply(at(b, 1), vec![])), Err("ReplyUsed"));
    }
}

/// A call a world with cores makes: one object at a time, no badges,
/// no calls by address.
fn core_op(w: &World, rng: &mut Rng) -> Op {
    let device = w
        .model
        .slot_view(S::device_untyped_slot())
        .ok()
        .and_then(|v| v.cap)
        .is_some_and(|c| w.model.is_device(c.obj));
    loop {
        let op = if device && rng.chance(35) {
            device_op(w, rng)
        } else {
            plain_op(w, rng)
        };
        match op {
            Op::Retype {
                untyped,
                kind,
                bits,
                mut dsts,
            } => {
                dsts.truncate(1);
                if dsts.is_empty() {
                    continue;
                }
                return Op::Retype {
                    untyped,
                    kind,
                    bits,
                    dsts,
                };
            }
            Op::Mint(..) | Op::At(..) | Op::Fault(..) => continue,
            // A thread's calls, in the shapes the joined model has: up
            // to three capabilities, given away or copied whole, one
            // slot for the answer's, anything accepted. The caller is
            // whatever thread the core runs.
            Op::RevokeAs(_, s, budget) => return Op::Revoke(s, budget),
            Op::Call(t, via, mut items, mut into, _, budget) => {
                items.truncate(3);
                for (_, g) in &mut items {
                    if *g != Give::Move {
                        *g = Give::Copy(Rights::ALL);
                    }
                }
                into.truncate(1);
                if into.is_empty() {
                    into.push(via);
                }
                return Op::Call(t, via, items, into, Accept::ANY, budget);
            }
            Op::Recv(t, at, reply, mut into, _, budget) => {
                into.truncate(3);
                if into.is_empty() {
                    into.push(at);
                }
                return Op::Recv(t, at, reply, into, Accept::ANY, budget);
            }
            Op::Reply(reply, mut items) => {
                items.truncate(1);
                for (_, g) in &mut items {
                    *g = Give::Copy(Rights::ALL);
                }
                return Op::Reply(reply, items);
            }
            Op::SendNow(via, _, budget) => return Op::SendNow(via, Vec::new(), budget),
            // What takes mappings away, more often than not with a
            // budget that the record's room cuts short.
            Op::Delete(s, _) if rng.chance(50) => return Op::Delete(s, 40),
            Op::Revoke(s, _) if rng.chance(50) => return Op::Revoke(s, 40),
            other => return other,
        }
    }
}

/// A call of one of the kinds that a record can hold back, aimed at
/// what a waiting core's record names: `Seal`, a mapping to write, a
/// mapping to run, `MapTable`, or `Retype` from memory that is held.
/// The kind is chosen evenly, so that none is met at another's cost;
/// left to chance each is met a few times in a million steps (finding
/// L-2). Where no record names anything for the kind chosen, the call
/// is the one that makes it so, or `None`.
fn held_back_op(w: &World, rng: &mut Rng) -> Option<Op> {
    let joined = &w.cored().joined;
    let waiting: Vec<usize> = (0..CORES).filter(|c| joined.is_waiting(*c)).collect();
    let as_frame = |o: ObjId| {
        waiting.iter().any(|c| {
            let (_, _, live, stale) = joined.record_names(*c, o);
            live + stale > 0
        })
    };
    let as_table = |o: ObjId| waiting.iter().any(|c| joined.record_names(*c, o).1);
    let frames = w.slots_where(|c| c.is_some_and(|c| c.kind == Kind::Frame && as_frame(c.obj)));
    let tables: Vec<ObjId> = (0..OBJS as u16)
        .map(ObjId)
        .filter(|t| w.model.obj_view(*t).unwrap().kind == Some(Kind::PageTable))
        .collect();
    let under = |rng: &mut Rng| rng.pick(&tables).unwrap_or(S::ROOT_CNODE);
    // Of those, the frames something still reaches to write or to
    // run: what holds back a seal and a mapping of the other kind.
    let reached = |access: Access| -> Vec<SlotRef> {
        frames
            .iter()
            .copied()
            .filter(|s| {
                let o = object(w, *s);
                (0..CORES).any(|c| joined.holds(c, o, access)) || joined.device_holds(o, access)
            })
            .collect()
    };
    // Where nothing of the kind is to be met yet, the step before:
    // a mapping that some processor remembers is taken away, which
    // leaves its core waiting and the frame reached.
    let unmap = |rng: &mut Rng, access: Access, often: u64| {
        let live: Vec<SlotRef> = w
            .mappings()
            .into_iter()
            .map(|(slot, ..)| slot)
            .filter(|s| {
                let o = object(w, *s);
                (0..CORES).any(|c| joined.holds(c, o, access)) || joined.device_holds(o, access)
            })
            .collect();
        // Seldom: most steps are left to every other kind of call.
        rng.pick(&live).filter(|_| rng.chance(often)).map(Op::Unmap)
    };
    match rng.below(5) {
        0 => match rng.pick(&reached(Access::Write)) {
            Some(frame) => Some(Op::Seal(frame)),
            None => unmap(rng, Access::Write, 35),
        },
        1 => {
            let Some(frame) = rng.pick(&reached(Access::Exec)) else {
                return unmap(rng, Access::Exec, 70);
            };
            Some(Op::Map(
                frame,
                space_slot(w, rng),
                under(rng),
                Access::Write,
                None,
            ))
        }
        2 => {
            let Some(frame) = rng.pick(&reached(Access::Write)) else {
                return unmap(rng, Access::Write, 35);
            };
            let grant = slot_of(w, rng, Kind::ExecGrant);
            Some(Op::Map(
                frame,
                space_slot(w, rng),
                under(rng),
                Access::Exec,
                Some(grant),
            ))
        }
        3 => {
            let held =
                w.slots_where(|c| c.is_some_and(|c| c.kind == Kind::PageTable && as_table(c.obj)));
            let at = if rng.chance(50) {
                TableAt::Top
            } else {
                TableAt::Lower
            };
            Some(Op::MapTable(rng.pick(&held)?, space_slot(w, rng), at))
        }
        _ => {
            // Memory with an object in it that a record still holds.
            let holding = |u: ObjId| {
                (0..OBJS as u16).any(|id| {
                    let o = w.model.obj_view(ObjId(id)).unwrap();
                    o.held != 0 && o.parent == Some(u)
                })
            };
            let from =
                w.slots_where(|c| c.is_some_and(|c| c.kind == Kind::Untyped && holding(c.obj)));
            Some(Op::Retype {
                untyped: rng.pick(&from)?,
                kind: Kind::Frame,
                bits: 0,
                dsts: vec![empty_slot(w, rng)],
            })
        }
    }
}

/// One thing that happens in a world with cores.
fn core_step(w: &mut World, rng: &mut Rng) {
    let core = rng.below(CORES);
    let mapped: Vec<SlotRef> = w.mappings().into_iter().map(|(slot, ..)| slot).collect();
    let slot = |w: &World, rng: &mut Rng| match rng.pick(&mapped) {
        Some(s) if rng.chance(90) => s,
        _ => any_slot(w, rng),
    };
    let ready = w.cored().ready;
    if ready {
        // Most often the time stays on the core it is on.
        w.cored_mut().on = rng.chance(70).then(|| rng.below(CORES) as u8);
    }
    if w.sched && rng.chance(22) {
        match rng.below(12) {
            0..=5 if ready => match rng.below(4) {
                0 => {
                    w.take(core);
                }
                1..=2 => {
                    w.halt(core);
                }
                _ => {
                    w.serve(core);
                }
            },
            0..=5 => {
                let thread = slot_of(w, rng, Kind::Thread);
                w.dispatch(core, thread);
            }
            6..=7 => {
                w.yield_core(core);
            }
            10..=11 => {
                w.trap(core, rng.below(8));
            }
            _ => {
                w.save_registers(core);
            }
        }
        return;
    }
    match rng.below(100) {
        0..=49 => {
            if w.cored().joined.is_waiting(core) {
                // In the kernel: it looks again, as a waiting core does.
                w.retire(core);
            } else if let Some(op) = held_back_op(w, rng).filter(|_| rng.chance(85)) {
                w.call_on(core, &op);
            } else {
                let op = core_op(w, rng);
                w.call_for_registers(core, &op);
            }
        }
        50..=64 => {
            let s = slot(w, rng);
            w.touch(core, s);
        }
        65..=72 => {
            let s = slot(w, rng);
            let by = (!rng.chance(25)).then_some(core);
            w.cached_touch(by, s);
        }
        73..=78 => {
            let s = slot(w, rng);
            w.device_touch(s);
        }
        79..=88 => {
            w.serve(core);
        }
        89..=92 => {
            if rng.chance(50) {
                w.iommu_serve();
            } else {
                w.iommu_serve_next();
            }
        }
        93..=98 => {
            w.retire(core);
        }
        _ => w.settle(),
    }
}

/// The kernel run by three cores beside the joined model: calls that
/// take mappings, tables and address spaces away write records; the
/// processors and the IOMMU hold translations read from the kernel's
/// real tables and forget exactly what the kernel tells them; the
/// records, the holds and every answer are the model's at each step.
#[test]
fn three_cores_remove_wait_and_answer_alike_in_both() {
    three_cores_remove(None);
    named_dead(&[("core's block", CORE_FIRST_ENTRY + 2)]);
}

/// The same among three cores where a `Retype` zeroes an eighth of a
/// page a call: between one core's calls on some memory the others
/// make theirs, take mappings away and answer, and after every step
/// what is said to be clean is read and is zero (kernel spec §3.4a).
#[test]
fn three_cores_zeroing_in_small_steps_leave_only_zeros_where_clean() {
    three_cores_remove(Some(512));
}

fn three_cores_remove(zero_step: Option<u64>) {
    const PER_WORLD: u64 = 300;
    let worlds = steps() / 8 / PER_WORLD / if zero_step.is_some() { 2 } else { 1 };
    let (mut zero_steps, mut clean_words, mut clean_lost) = (0, 0, 0);
    let mut total = CoreSeen::default();
    let (mut interrupts, mut forgets, mut dropped, mut spaces, mut devices) = (0, 0, 0, 0, 0);
    #[derive(Default, Debug)]
    struct TwoRanges {
        made_beside_held: u64,
        reset_beside_held: u64,
    }
    let mut two_ranges = TwoRanges::default();
    // One world alone, to look at a failure.
    let only: Option<u64> = std::env::var("COLUMEN_WORLD")
        .ok()
        .and_then(|s| s.parse().ok());
    for seed in (1..=worlds).filter(|s| only.is_none_or(|o| o == *s)) {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        if std::env::var_os("COLUMEN_SHOW_CALLS").is_some() {
            eprintln!("world {seed}");
        }
        let mut w = match seed % 3 {
            0 => grant_world_in(Box::new(World::boot_cores(false))).0,
            1 => dma_world_in(Box::new(World::boot_cores(false))).0,
            // Every other one with two ranges of device memory (review
            // finding C-H0-2).
            _ if seed % 2 == 0 => {
                device_world_in(Box::new(World::boot_regions(
                    BIG_BITS, true, false, 2, true,
                )))
                .0
            }
            _ => device_world_in(Box::new(World::boot_cores(true))).0,
        };
        if let Some(bytes) = zero_step {
            w.zero_in_steps_of(bytes);
        }
        let ranges: Vec<ObjId> = [0, 1]
            .into_iter()
            .filter_map(|n| w.model.slot_view(S::device_untyped_slot_of(n)).unwrap().cap)
            .filter(|c| w.model.is_device(c.obj))
            .map(|c| c.obj)
            .collect();
        // Where a range's next frame comes from, and whether a record
        // holds the range.
        let range = |w: &World, r: ObjId| {
            let mark = w
                .headers
                .get(&r.0)
                .map_or(0, |h| h.watermark(w.kernel.mem()).unwrap());
            // Held: a frame made from it is named by a record.
            let held = (0..OBJS as u16).any(|id| {
                let o = w.model.obj_view(ObjId(id)).unwrap();
                o.held != 0 && o.parent == Some(r)
            });
            (mark, held)
        };
        for _ in 0..PER_WORLD {
            // A world whose last CNode is gone has nothing to call with.
            if w.cnodes().is_empty() {
                break;
            }
            let before: Vec<(u64, bool)> = ranges.iter().map(|r| range(&w, *r)).collect();
            core_step(&mut w, &mut rng);
            if let [a, b] = before[..] {
                let after = [range(&w, ranges[0]), range(&w, ranges[1])];
                for (i, was) in [a, b].into_iter().enumerate() {
                    let (now, other) = (after[i], 1 - i);
                    let other_held = before[other].1 && after[other].1;
                    two_ranges.made_beside_held += u64::from(now.0 > was.0 && other_held);
                    two_ranges.reset_beside_held +=
                        u64::from(now.0 == 0 && was.0 != 0 && other_held);
                }
            }
        }
        w.settle();
        for id in 0..OBJS as u16 {
            assert_eq!(w.model.obj_view(ObjId(id)).unwrap().held, 0);
        }
        zero_steps += w.seen.zero_steps;
        clean_words += w.seen.clean_words;
        clean_lost += w.seen.clean_lost;
        let c = w.cored();
        let s = &c.seen;
        total.calls += s.calls;
        total.waited += s.waited;
        for (name, n) in &s.busy {
            *total.busy.entry(name).or_default() += n;
        }
        total.loaded += s.loaded;
        total.faulted += s.faulted;
        total.loaded_by_pointer += s.loaded_by_pointer;
        total.device_loaded += s.device_loaded;
        total.attach_waited += s.attach_waited;
        total.detach_waited += s.detach_waited;
        total.top_waited += s.top_waited;
        total.entry_kept += s.entry_kept;
        total.device_blocked += s.device_blocked;
        total.device_late += s.device_late;
        total.served += s.served;
        total.iommu_served += s.iommu_served;
        total.retired += s.retired;
        total.retired_preempted += s.retired_preempted;
        total.still_waiting += s.still_waiting;
        total.largest = total.largest.max(s.largest);
        total.asked_iommu += s.asked_iommu;
        total.kept_by_record += s.kept_by_record;
        total.nothing_told += s.nothing_told;
        interrupts += c.hw.interrupts;
        forgets += c.hw.forgets;
        dropped += c.hw.forgets_that_dropped;
        spaces += c.hw.space_forgets;
        devices += c.hw.device_forgets;
    }
    println!(
        "{total:?} interrupts {interrupts} forgets {forgets} (dropped {dropped}) spaces {spaces} devices {devices}"
    );
    println!("zero steps {zero_steps}, clean words read {clean_words}, clean lost {clean_lost}");
    if zero_step.is_some() {
        // Calls that only zeroed, clean memory standing while other
        // cores' steps went by, and a reset that found some; and the
        // removing calls still waited and were answered.
        assert!(zero_steps > worlds && clean_words > worlds);
        // Rare: a few in the default run.
        assert!(clean_lost > 0 || steps() < 400_000);
        assert!(total.waited > worlds && total.retired > worlds);
        return;
    }
    assert_eq!(zero_steps, 0);
    assert!(total.waited > worlds && total.retired > worlds);
    assert!(total.retired_preempted > 0 && total.still_waiting > 0);
    assert!(total.loaded > worlds && total.loaded_by_pointer > 0 && total.device_loaded > 0);
    // Devices came and went: calls waited for the IOMMU both ways, a
    // device was refused for want of a group behind its domain, and
    // one got through after the kernel had taken it away.
    assert!(
        total.attach_waited > 0
            && total.detach_waited > 0
            && total.top_waited > 0
            && total.entry_kept > 0
            && total.device_blocked > 0
            && total.device_late > 0,
        "{total:?}"
    );
    assert!(total.served > worlds && total.iommu_served > 0 && total.asked_iommu > 0);
    assert!(total.kept_by_record > 0 && total.nothing_told > 0);
    assert!(usize::from(total.largest) >= columen_model::RECORD_FULL);
    // Each kind of call that a record holds back, met often enough
    // that a change which moves the random stream cannot leave one
    // unmet without this failing (finding L-2): 10 for the gate's
    // 100,000 steps, where each is met 25 times or more.
    let least = (steps() / 10_000).max(1);
    for call in ["Seal", "Map to write", "Map to run", "MapTable", "Retype"] {
        assert!(
            total.busy.get(call).copied().unwrap_or(0) >= least,
            "{call} was held back fewer than {least} times: {:?}",
            total.busy
        );
    }
    assert!(interrupts > 0 && dropped > 0 && spaces > 0 && devices > 0);
    // With two ranges: a frame made from one, and one that starts
    // again from its beginning, while a record holds the other.
    // Both are rare in a short run and each has its written test
    // (`a_held_range_of_device_memory_does_not_hold_another`).
    println!("{two_ranges:?}");
    if steps() >= 4_000_000 {
        assert!(two_ranges.made_beside_held > 0 && two_ranges.reset_beside_held > 0);
    }
}

fn slot(cnode: ObjId, index: u16) -> SlotRef {
    SlotRef { cnode, index }
}

/// The call by the core, which must be able to make it.
fn by(w: &mut World, core: usize, op: Op) -> JoinOutcome {
    w.call_on(core, &op).expect("the core can make the call")
}

/// The other way round: a mapping that was run and is remembered
/// holds back a mapping to write of the same frame until every core
/// has answered.
#[test]
fn a_mapping_to_write_waits_while_a_processor_may_still_run_the_frame() {
    let (mut w, second, third) = grant_world_in(Box::new(World::boot_cores(false)));
    let (space, leaf) = (root(2), object(&w, slot(second, 3)));
    let frame = slot(second, 5);
    let bound = slot(third, 1);
    let run = Op::Map(frame, space, leaf, Access::Exec, Some(bound));
    assert_eq!(by(&mut w, 0, run), JoinOutcome::Done);
    assert_eq!(w.touch(1, frame), Some(true));
    assert_eq!(by(&mut w, 0, Op::Unmap(frame)), JoinOutcome::Waiting);
    assert!(w.cored().joined.holds(1, object(&w, frame), Access::Exec));
    let write = Op::Map(frame, space, leaf, Access::Write, None);
    assert_eq!(by(&mut w, 2, write.clone()), JoinOutcome::Busy);
    assert!(w.serve(1));
    assert!(w.serve(2));
    assert_eq!(by(&mut w, 2, write), JoinOutcome::Done);
    assert_eq!(w.retire(0), Some(JoinOutcome::Done));
    assert_eq!(*w.cored().seen.busy.get("Map to write").unwrap(), 1);
}

/// A frame mapped writable and held by another core's processor; the
/// call that takes the mapping away waits, and until every core has
/// answered, the frame is not sealed and not run. Each processor keeps
/// its translation until it is told, and is told once.
#[test]
fn seal_and_an_executable_mapping_wait_for_every_answer() {
    let (mut w, second, third) = grant_world_in(Box::new(World::boot_cores(false)));
    let (space, leaf) = (root(2), object(&w, slot(second, 3)));
    let frame = slot(second, 5);
    let bound = slot(third, 1);
    assert_eq!(
        by(&mut w, 0, Op::Map(frame, space, leaf, Access::Write, None)),
        JoinOutcome::Done
    );
    assert_eq!(w.touch(1, frame), Some(true));
    assert_eq!(w.touch(2, frame), Some(true));
    assert_eq!(by(&mut w, 0, Op::Unmap(frame)), JoinOutcome::Waiting);
    // The caller's core makes no call while it waits, in the kernel
    // as in the model: the kernel stops rather than run one.
    assert!(w.call_on(0, &Op::Seal(frame)).is_none());
    let mut kernel = w.kernel.clone();
    let mut hw = Hw::default();
    assert!(matches!(
        kernel.run(0, &mut hw, |_| Ok(CP::Done)),
        Err(Stop::Fault(_))
    ));
    // The others still reach the frame, and may write it.
    assert!(w.cored().joined.holds(1, object(&w, frame), Access::Write));
    assert_eq!(by(&mut w, 1, Op::Seal(frame)), JoinOutcome::Busy);
    let exec = Op::Map(frame, space, leaf, Access::Exec, Some(bound));
    assert_eq!(by(&mut w, 2, exec.clone()), JoinOutcome::Busy);
    // Readable is no conflict with a writer that lingers.
    assert!(w.serve(1));
    assert!(!w.cored().joined.holds(1, object(&w, frame), Access::Write));
    assert_eq!(by(&mut w, 1, Op::Seal(frame)), JoinOutcome::Busy);
    assert_eq!(w.retire(0), Some(JoinOutcome::Waiting));
    assert!(w.serve(2));
    assert!(!w.serve(2));
    // All have answered; the record stays until its core looks again,
    // but it holds nobody back.
    assert_eq!(by(&mut w, 1, Op::Seal(frame)), JoinOutcome::Done);
    assert_eq!(w.retire(0), Some(JoinOutcome::Done));
    assert_eq!(w.retire(0), None);
    // A core with no record has nothing to retire: the kernel stops.
    assert!(w.kernel.clone().retire(0, &mut hw).is_err());
    assert_eq!(w.cored().hw.forgets, 3);
    assert_eq!(w.cored().hw.forgets_that_dropped, 2);
    assert_eq!(w.cored().hw.interrupts, 1);
    // No refusal follows a removal: a call that has written an entry
    // and then refuses is the kernel's own fault, and it stops.
    assert_eq!(
        by(&mut w, 0, Op::Map(frame, space, leaf, Access::Read, None)),
        JoinOutcome::Done
    );
    let name = w.name(frame);
    let mut kernel = w.kernel.clone();
    let refused = kernel.run(1, &mut hw, |k| {
        k.unmap(name)?;
        Err(Stop::Refused(columen_abi::Error::Busy))
    });
    assert!(matches!(refused, Err(Stop::Fault(_))));
}

/// A page table taken out goes in nowhere, and neither does a table
/// that was beneath it, until every core has answered. A table beneath
/// it that is deleted meanwhile is named by the deleter's own record
/// and its memory stays; a mapping in it that is removed meanwhile is
/// named again, the frame is held, and the hardware is told nothing
/// for it.
#[test]
fn what_was_beneath_a_table_taken_out_stays_until_all_have_answered() {
    let (mut w, second, _) = grant_world_in(Box::new(World::boot_cores(false)));
    let space = root(2);
    let (lower, third_level, leaf) = (slot(second, 1), slot(second, 2), slot(second, 3));
    let leaf_obj = object(&w, leaf);
    let frame = slot(second, 5);
    let map = Op::Map(frame, space, leaf_obj, Access::Read, None);
    assert_eq!(by(&mut w, 0, map), JoinOutcome::Done);
    assert_eq!(w.touch(1, frame), Some(true));
    // `PageTable.Unmap` takes out only an empty table; one with tables
    // in it leaves with its last capability.
    assert_eq!(
        by(&mut w, 0, Op::UnmapTable(lower)),
        JoinOutcome::Refused(Error::NotEmpty)
    );
    assert_eq!(by(&mut w, 0, Op::Delete(lower, 10)), JoinOutcome::Waiting);
    // Core 1 has not answered: it reads the entry through the pointer
    // it remembers, and no walk from the top finds it.
    assert_eq!(w.touch(2, frame), Some(false));
    assert_eq!(w.cached_touch(Some(1), frame), Some(true));
    for table in [third_level, leaf] {
        assert_eq!(
            by(&mut w, 2, Op::MapTable(table, space, TableAt::Lower)),
            JoinOutcome::Busy
        );
    }
    // The mapping leads nowhere, and its removal is still a removal.
    let frame_obj = object(&w, frame);
    assert_eq!(by(&mut w, 2, Op::Unmap(frame)), JoinOutcome::Waiting);
    let named = w.kernel.record_entry(2, 0).unwrap();
    assert!(matches!(
        named,
        columen_core::Named::Mapping { placed: false, .. }
    ));
    assert_eq!(by(&mut w, 1, Op::Delete(frame, 10)), JoinOutcome::Done);
    let o = w.model.obj_view(frame_obj).unwrap();
    assert!(o.kind.is_some() && o.caps == 0 && o.held == 1);
    // The table beneath, deleted: named alone, and kept.
    assert_eq!(by(&mut w, 1, Op::Delete(leaf, 10)), JoinOutcome::Waiting);
    assert_eq!(
        w.kernel.record_entry(1, 0).unwrap(),
        columen_core::Named::Table(w.headers[&leaf_obj.0].at().raw())
    );
    assert!(w.model.obj_view(leaf_obj).unwrap().kind.is_some());
    assert_eq!(w.cored().seen.nothing_told, 2);
    w.settle();
    assert!(w.model.obj_view(leaf_obj).unwrap().kind.is_none());
    assert!(w.model.obj_view(frame_obj).unwrap().kind.is_none());
    assert_eq!(w.model.obj_view(object(&w, third_level)).unwrap().held, 0);
    assert_eq!(
        by(&mut w, 2, Op::MapTable(third_level, space, TableAt::Lower)),
        JoinOutcome::Done
    );
}

/// Memory whose only contents are held by a record is busy, not full:
/// the same `Retype` succeeds once the cores have answered.
#[test]
fn memory_that_a_record_holds_is_busy_and_then_free() {
    let (mut w, second, third) = grant_world_in(Box::new(World::boot_cores(false)));
    let (space, leaf) = (root(2), object(&w, slot(second, 3)));
    let (small, frame) = (slot(third, 2), slot(third, 3));
    let retype = |untyped, kind, bits, dst| Op::Retype {
        untyped,
        kind,
        bits,
        dsts: vec![dst],
    };
    // Memory for one frame and its header, and no second.
    assert_eq!(
        by(
            &mut w,
            0,
            retype(S::BOOT_UNTYPED_SLOT, Kind::Untyped, 13, small)
        ),
        JoinOutcome::Done
    );
    let make = retype(small, Kind::Frame, 0, frame);
    assert_eq!(by(&mut w, 0, make.clone()), JoinOutcome::Done);
    assert_eq!(
        by(&mut w, 0, Op::Map(frame, space, leaf, Access::Write, None)),
        JoinOutcome::Done
    );
    assert_eq!(w.touch(1, frame), Some(true));
    let first = object(&w, frame);
    assert_eq!(by(&mut w, 0, Op::Delete(frame, 10)), JoinOutcome::Waiting);
    // Gone for every capability, and still there.
    assert!(w.model.obj_view(first).unwrap().kind.is_some());
    assert_eq!(by(&mut w, 2, make.clone()), JoinOutcome::Busy);
    assert_eq!(w.retire(0), Some(JoinOutcome::Waiting));
    assert!(w.serve(1));
    assert!(w.serve(2));
    // Answered by all, but the record still holds the frame.
    assert_eq!(by(&mut w, 2, make.clone()), JoinOutcome::Busy);
    assert_eq!(w.retire(0), Some(JoinOutcome::Done));
    assert_eq!(by(&mut w, 2, make), JoinOutcome::Done);
    assert_eq!(*w.cored().seen.busy.get("Retype").unwrap(), 2);
}

/// A machine has a range of device memory for each range of registers
/// of each device: each is an untyped object of its own, with its own
/// count of frames and its own start, and a frame is of the range it
/// was made from. (After every call the harness compares each frame's
/// range, offset and size with the model's.)
#[test]
fn two_ranges_of_device_memory_are_two_objects() {
    let mut w = World::boot_regions(BIG_BITS, true, false, 2, false);
    let (first, second) = (S::device_untyped_slot_of(0), S::device_untyped_slot_of(1));
    assert_eq!(second, root(2));
    let make = |w: &mut World, untyped, kind, bits, dsts: Vec<SlotRef>| {
        w.apply(&Op::Retype {
            untyped,
            kind,
            bits,
            dsts,
        })
    };
    assert_eq!(
        make(&mut w, S::BOOT_UNTYPED_SLOT, Kind::CNode, 0, vec![root(3)]),
        Ok(true)
    );
    let c = object(&w, root(3));
    let frames: Vec<SlotRef> = (0..4).map(|i| slot(c, i)).collect();
    assert_eq!(
        make(&mut w, first, Kind::Frame, 12, frames[..2].to_vec()),
        Ok(true)
    );
    assert_eq!(
        make(&mut w, second, Kind::Frame, 12, frames[2..].to_vec()),
        Ok(true)
    );
    let regions = [object(&w, first), object(&w, second)];
    for (i, f) in frames.iter().enumerate() {
        let region = regions[i / 2];
        let (of, offset, bits) = w.devices[&object(&w, *f).0];
        assert_eq!((of, offset, bits), (region.0, (i as u64 % 2) << 12, 12));
        let cap = w.kernel.cap(w.slot_at(*f)).unwrap().unwrap();
        assert_eq!(cap.object, w.headers[&region.0]);
    }
    // The second range is two pages and both are out: no third.
    let spare = slot(c, 4);
    assert!(make(&mut w, second, Kind::Frame, 12, vec![spare]).is_err());
    assert_eq!(make(&mut w, first, Kind::Frame, 12, vec![spare]), Ok(true));
    // With its last frame a range starts again from its beginning,
    // and the other range knows nothing of it.
    let header = |w: &World, r: usize| w.headers[&regions[r].0];
    for f in &frames[2..] {
        assert_eq!(w.apply(&Op::Delete(*f, 10)), Ok(true));
    }
    assert_eq!(header(&w, 1).watermark(w.kernel.mem()), Ok(0));
    assert_eq!(header(&w, 0).watermark(w.kernel.mem()), Ok(3 << 12));
    assert_eq!(
        make(&mut w, second, Kind::Frame, DEVICE2_BITS, vec![frames[2]]),
        Ok(true)
    );
    assert_eq!(
        w.devices[&object(&w, frames[2]).0],
        (regions[1].0, 0, DEVICE2_BITS)
    );
    // A revoke of one range takes its frames and no others.
    assert_eq!(w.apply(&Op::Revoke(first, 100)), Ok(true));
    assert!(w.model.slot_view(frames[0]).unwrap().cap.is_none());
    assert!(w.model.slot_view(frames[2]).unwrap().cap.is_some());
}

/// The memory a system is made from, in two ranges as a machine has
/// it: two untyped objects, each handing out its own memory and none
/// of the other's, each taken back by itself (review finding C-H1-1).
#[test]
fn two_ranges_of_memory_are_two_objects() {
    let mut w = World::boot_two_ranges();
    let (first, second) = (S::BOOT_UNTYPED_SLOT, S::memory_untyped_slot_of(0));
    assert_eq!(second, root(2));
    let make = |w: &mut World, untyped, kind, bits, dsts: Vec<SlotRef>| {
        w.apply(&Op::Retype {
            untyped,
            kind,
            bits,
            dsts,
        })
    };
    assert_eq!(
        make(&mut w, first, Kind::CNode, 0, vec![root(3), root(4)]),
        Ok(true)
    );
    let (a, b) = (object(&w, root(3)), object(&w, root(4)));
    // From the second range: a CNode, and memory to make more from.
    assert_eq!(
        make(&mut w, second, Kind::CNode, 0, vec![slot(a, 0)]),
        Ok(true)
    );
    assert_eq!(
        make(&mut w, second, Kind::Untyped, 12, vec![slot(a, 1)]),
        Ok(true)
    );
    assert_eq!(
        make(&mut w, slot(a, 1), Kind::Untyped, 10, vec![slot(b, 0)]),
        Ok(true)
    );
    assert_eq!(
        make(&mut w, first, Kind::Untyped, 12, vec![slot(b, 1)]),
        Ok(true)
    );
    // Each object lies in the range it was made from, in the kernel's
    // memory as the model has it.
    let within = |w: &World, at: SlotRef, base: u64, bits: u8| {
        let header = w.headers[&object(w, at).0];
        let body = header.body(w.kernel.mem()).unwrap().raw();
        (base..base + (1u64 << bits)).contains(&body)
            && (base..base + (1u64 << bits)).contains(&header.at().raw())
    };
    for at in [slot(a, 0), slot(a, 1), slot(b, 0)] {
        assert!(within(&w, at, MEMORY2_BASE, MEMORY2_BITS), "{at:?}");
        assert!(!within(&w, at, BASE, UNTYPED_BITS), "{at:?}");
    }
    for at in [root(3), root(4), slot(b, 1)] {
        assert!(within(&w, at, BASE, UNTYPED_BITS), "{at:?}");
    }
    // A range that is used up says so, whatever the other has left.
    let mut made = 0u16;
    while make(&mut w, second, Kind::Untyped, 12, vec![slot(a, 2 + made)]) == Ok(true) {
        made += 1;
        assert!(made < 4);
    }
    assert_eq!(made, 1);
    assert_eq!(
        make(&mut w, second, Kind::Untyped, 12, vec![slot(a, 3)]),
        Err("NoMemory")
    );
    assert_eq!(
        make(&mut w, first, Kind::Untyped, 12, vec![slot(a, 3)]),
        Ok(true)
    );
    // A revoke of the second range takes what was made from it, where
    // ever the capabilities are, and nothing made from the first.
    let mut rounds = 0;
    while w.apply(&Op::Revoke(second, 3)) == Ok(false) {
        rounds += 1;
        assert!(rounds < 100);
    }
    for at in [slot(a, 0), slot(a, 1), slot(a, 2), slot(b, 0)] {
        assert!(w.model.slot_view(at).unwrap().cap.is_none(), "{at:?}");
    }
    for at in [root(3), root(4), slot(b, 1), slot(a, 3), first] {
        assert!(w.model.slot_view(at).unwrap().cap.is_some(), "{at:?}");
    }
    // And it begins again from its beginning, whole.
    let header = w.headers[&object(&w, second).0];
    assert_eq!(header.watermark(w.kernel.mem()), Ok(0));
    assert_eq!(
        make(&mut w, second, Kind::Untyped, 13, vec![slot(a, 0)]),
        Ok(true)
    );
    // The capability to a range is like the first: it can be deleted,
    // and then its memory is nobody's.
    assert_eq!(w.apply(&Op::Revoke(second, 100)), Ok(true));
    assert_eq!(w.apply(&Op::Delete(second, 100)), Ok(true));
    assert_eq!(
        make(&mut w, second, Kind::Untyped, 12, vec![slot(a, 0)]),
        Err("EmptySlot")
    );
    assert_eq!(
        make(&mut w, first, Kind::Untyped, 10, vec![slot(a, 0)]),
        Ok(true)
    );
}

/// Two ranges of memory beside three cores: a frame of the second
/// range that a record still names holds that range, which makes
/// nothing new meanwhile, and not the first.
#[test]
fn a_held_range_of_memory_does_not_hold_another() {
    let mut w = World::boot_memory(BIG_BITS, true, false, 0, true, true);
    let (first, second) = (S::BOOT_UNTYPED_SLOT, S::memory_untyped_slot_of(0));
    let make = |w: &mut World, untyped, kind, dsts: Vec<SlotRef>| {
        by(
            w,
            0,
            Op::Retype {
                untyped,
                kind,
                bits: 0,
                dsts,
            },
        )
    };
    let done = JoinOutcome::Done;
    assert_eq!(make(&mut w, first, Kind::AddressSpace, vec![root(3)]), done);
    assert_eq!(make(&mut w, first, Kind::CNode, vec![root(4)]), done);
    let c = object(&w, root(4));
    let tables: Vec<SlotRef> = (0..4).map(|i| slot(c, i)).collect();
    for table in &tables {
        assert_eq!(make(&mut w, first, Kind::PageTable, vec![*table]), done);
    }
    let chain = [
        TableAt::Top,
        TableAt::Lower,
        TableAt::Under(object(&w, tables[1])),
        TableAt::Under(object(&w, tables[2])),
    ];
    for (table, place) in tables.iter().zip(chain) {
        assert_eq!(by(&mut w, 0, Op::MapTable(*table, root(3), place)), done);
    }
    let frame = slot(c, 4);
    assert_eq!(make(&mut w, second, Kind::Frame, vec![frame]), done);
    let leaf = object(&w, tables[3]);
    assert_eq!(
        by(
            &mut w,
            0,
            Op::Map(frame, root(3), leaf, Access::Write, None)
        ),
        done
    );
    assert_eq!(w.touch(1, frame), Some(true));
    // The rest of the second range goes to frames that stay.
    let mut others = 0;
    for at in [slot(c, 5), slot(c, 6)] {
        let more = Op::Retype {
            untyped: second,
            kind: Kind::Frame,
            bits: 0,
            dsts: vec![at],
        };
        if w.call_on(0, &more) == Some(done) {
            others += 1;
        }
    }
    assert_eq!(others, 2);
    assert_eq!(
        w.call_on(
            0,
            &Op::Retype {
                untyped: second,
                kind: Kind::Frame,
                bits: 0,
                dsts: vec![root(2)],
            }
        ),
        Some(JoinOutcome::Refused(columen_model::Error::NoMemory))
    );
    // The frame goes; core 1 has not answered, so its memory is held.
    assert_eq!(by(&mut w, 0, Op::Delete(frame, 100)), JoinOutcome::Waiting);
    assert_eq!(
        by(
            &mut w,
            2,
            Op::Retype {
                untyped: second,
                kind: Kind::Frame,
                bits: 0,
                dsts: vec![frame],
            }
        ),
        JoinOutcome::Busy
    );
    // The first range knows nothing of it.
    assert_eq!(
        by(
            &mut w,
            2,
            Op::Retype {
                untyped: first,
                kind: Kind::Frame,
                bits: 0,
                dsts: vec![frame],
            }
        ),
        done
    );
    assert_eq!(by(&mut w, 2, Op::Delete(frame, 100)), done);
    assert!(w.serve(1));
    w.settle();
    // Answered: the range is no longer held, only full.
    let again = Op::Retype {
        untyped: second,
        kind: Kind::Frame,
        bits: 0,
        dsts: vec![frame],
    };
    assert_eq!(
        w.call_on(0, &again),
        Some(JoinOutcome::Refused(columen_model::Error::NoMemory))
    );
    assert_eq!(by(&mut w, 0, Op::Revoke(second, 100)), done);
    assert_eq!(by(&mut w, 0, again), done);
    let header = w.headers[&object(&w, frame).0];
    assert_eq!(
        header.body(w.kernel.mem()).unwrap().raw(),
        MEMORY2_BASE,
        "the range began again from its beginning"
    );
}

/// Two ranges of device memory beside three cores: a record that
/// holds a frame of one range holds that range and not the other,
/// which goes on handing out frames and starts again from its
/// beginning meanwhile (review finding C-H0-2).
#[test]
fn a_held_range_of_device_memory_does_not_hold_another() {
    let booted = Box::new(World::boot_regions(BIG_BITS, true, false, 2, true));
    let (mut w, second, third) = device_world_in(booted);
    let (space, leaf) = (slot(third, 4), object(&w, slot(second, 3)));
    let ranges = [S::device_untyped_slot_of(0), S::device_untyped_slot_of(1)];
    let (first, other) = (
        [slot(third, 1), slot(third, 2), slot(third, 3)],
        [slot(third, 5), slot(third, 6)],
    );
    let make = |untyped, bits, dst| Op::Retype {
        untyped,
        kind: Kind::Frame,
        bits,
        dsts: vec![dst],
    };
    let mark = |w: &World, r: usize| {
        w.headers[&object(w, ranges[r]).0]
            .watermark(w.kernel.mem())
            .unwrap()
    };
    // Each way round: a frame of range `held` is mapped, loaded by
    // core 1 and deleted, so that a record holds it.
    for (held, frame, rest, free, free_bits, spare) in [
        (0, first[0], &first[1..], 1, DEVICE2_BITS, other[1]),
        (1, other[0], &other[1..], 0, DEVICE_BITS, first[0]),
    ] {
        let map = Op::Map(frame, space, leaf, Access::Write, None);
        assert_eq!(by(&mut w, 0, map), JoinOutcome::Done);
        assert_eq!(w.touch(1, frame), Some(true));
        assert_eq!(by(&mut w, 0, Op::Delete(frame, 10)), JoinOutcome::Waiting);
        for f in rest {
            if w.model.slot_view(*f).unwrap().cap.is_some() {
                assert_eq!(by(&mut w, 2, Op::Delete(*f, 10)), JoinOutcome::Done);
            }
        }
        // The other range: one more frame, then all of them gone and
        // the whole range as one frame, from its beginning.
        let before = mark(&w, free);
        assert!(before > 0);
        assert_eq!(
            by(&mut w, 2, make(ranges[free], 12, spare)),
            JoinOutcome::Done
        );
        assert_eq!(mark(&w, free), before + (1 << 12));
        let theirs = if free == 1 { &other[..] } else { &first[..] };
        for f in theirs {
            if w.model.slot_view(*f).unwrap().cap.is_some() {
                assert_eq!(by(&mut w, 2, Op::Delete(*f, 10)), JoinOutcome::Done);
            }
        }
        assert_eq!(mark(&w, free), 0);
        let whole = make(ranges[free], free_bits, theirs[0]);
        assert_eq!(by(&mut w, 2, whole), JoinOutcome::Done);
        assert_eq!(w.devices[&object(&w, theirs[0]).0].1, 0);
        // The held range has no capability to a frame left and does
        // not start again until core 1 has answered.
        let held_bits = if held == 0 { DEVICE_BITS } else { DEVICE2_BITS };
        let again = make(ranges[held], held_bits, frame);
        assert!(mark(&w, held) > 0);
        assert_eq!(by(&mut w, 2, again.clone()), JoinOutcome::Busy);
        assert_eq!(w.settle_one(0), Ok(true));
        assert_eq!(mark(&w, held), 0);
        if held == 0 {
            // For the second round: the first range in pages again,
            // and one page of the second.
            assert_eq!(by(&mut w, 2, Op::Delete(theirs[0], 10)), JoinOutcome::Done);
            assert_eq!(
                by(&mut w, 2, make(ranges[1], 12, other[0])),
                JoinOutcome::Done
            );
            assert_eq!(
                by(&mut w, 2, make(ranges[0], 12, first[1])),
                JoinOutcome::Done
            );
        } else {
            assert_eq!(by(&mut w, 2, again), JoinOutcome::Done);
        }
    }
}

/// A frame of device memory named by a record holds its region: the
/// region does not start again from its beginning while a processor
/// may still reach the old frame (review finding C-K3d-2).
#[test]
fn device_memory_starts_again_only_when_its_frames_are_forgotten() {
    let (mut w, second, third) = device_world_in(Box::new(World::boot_cores(true)));
    let (space, leaf) = (slot(S::ROOT_CNODE, 2), object(&w, slot(second, 3)));
    let dev = S::device_untyped_slot();
    let frames = [slot(third, 1), slot(third, 2), slot(third, 3)];
    assert_eq!(
        by(
            &mut w,
            0,
            Op::Map(frames[0], space, leaf, Access::Write, None)
        ),
        JoinOutcome::Done
    );
    assert_eq!(w.touch(1, frames[0]), Some(true));
    assert!(w.cored().joined.holds_uncached(1, object(&w, frames[0])));
    assert_eq!(
        by(&mut w, 0, Op::Delete(frames[0], 10)),
        JoinOutcome::Waiting
    );
    for f in &frames[1..] {
        assert_eq!(by(&mut w, 2, Op::Delete(*f, 10)), JoinOutcome::Done);
    }
    // No capability to any frame of the region, and the whole region
    // is asked for: busy, while core 1 still holds the translation.
    let all = Op::Retype {
        untyped: dev,
        kind: Kind::Frame,
        bits: DEVICE_BITS,
        dsts: vec![frames[1]],
    };
    assert_eq!(by(&mut w, 2, all.clone()), JoinOutcome::Busy);
    let region = w.headers[&object(&w, dev).0];
    assert!(region.watermark(w.kernel.mem()).unwrap() > 0);
    assert_eq!(w.settle_one(0), Ok(true));
    assert_eq!(by(&mut w, 2, all), JoinOutcome::Done);
    assert_eq!(w.devices[&object(&w, frames[1]).0].1, 0);
}

/// A call that takes away more than a record names stops when the
/// record is full, with budget left, waits, and returns "preempted";
/// made again it goes on. No step adds more than the room allows for.
#[test]
fn a_revoke_stops_when_its_record_is_full_and_goes_on_when_made_again() {
    let (mut w, second, third) = grant_world_in(Box::new(World::boot_cores(false)));
    let (space, leaf) = (root(2), object(&w, slot(second, 3)));
    let frame = slot(second, 5);
    // Five copies of one frame capability, each with its own mapping.
    let copies: Vec<SlotRef> = (2..7).map(|i| slot(third, i)).collect();
    for c in &copies {
        assert_eq!(
            by(&mut w, 0, Op::Copy(frame, *c, Rights::ALL)),
            JoinOutcome::Done
        );
        assert_eq!(
            by(&mut w, 0, Op::Map(*c, space, leaf, Access::Read, None)),
            JoinOutcome::Done
        );
        assert_eq!(w.touch(1, *c), Some(true));
    }
    let mut rounds = 0;
    loop {
        rounds += 1;
        assert_eq!(by(&mut w, 0, Op::Revoke(frame, 1000)), JoinOutcome::Waiting);
        let r = w.kernel.record(0).unwrap();
        assert!(usize::from(r.entries) >= columen_model::RECORD_FULL || rounds == 3);
        assert!(usize::from(r.entries) <= columen_model::RECORD_ROOM);
        match w.settle_one(0) {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!(rounds, 3, "five mappings, two to a record");
    assert_eq!(w.cored().seen.retired_preempted, 2);
    assert!(w.mappings().is_empty());
}

/// The IOMMU remembers table pointers too. A table of a DMA domain
/// that was cut loose by a removal the IOMMU has yet to answer, and is
/// then deleted, stays until the IOMMU has answered: the deleter's
/// record waits for it, though nothing in that record is for a device.
/// (Found by the random run: the table was freed under the pointer.)
#[test]
fn a_table_under_the_iommus_pointer_waits_for_the_iommu() {
    let (mut w, second, third, fourth) = dma_world_in(Box::new(World::boot_cores(false)));
    let domain = slot(third, 2);
    let leaf = slot(fourth, 3);
    let leaf_obj = object(&w, leaf);
    let frame = slot(second, 5);
    assert_eq!(
        by(
            &mut w,
            0,
            Op::Map(frame, domain, leaf_obj, Access::Read, None)
        ),
        JoinOutcome::Done
    );
    assert!(w.device_touch(frame));
    // The domain goes: its record asks the IOMMU.
    assert_eq!(by(&mut w, 1, Op::Delete(domain, 10)), JoinOutcome::Waiting);
    assert!(w.cored().joined.waits_for(1, None));
    // The table the IOMMU points to goes: named alone, by core 0.
    assert_eq!(by(&mut w, 0, Op::Delete(leaf, 10)), JoinOutcome::Waiting);
    assert_eq!(
        w.kernel.record_entry(0, 0).unwrap(),
        columen_core::Named::Table(w.headers[&leaf_obj.0].at().raw())
    );
    assert!(w.kernel.record(0).unwrap().waiting >> 63 == 1);
    for core in 0..CORES {
        w.serve(core);
    }
    // Every core has answered both; the IOMMU neither.
    assert_eq!(w.retire(0), Some(JoinOutcome::Waiting));
    assert!(w.model.obj_view(leaf_obj).unwrap().kind.is_some());
    assert_eq!(w.cached_touch(None, frame), Some(true));
    assert!(w.iommu_serve());
    assert_eq!(w.retire(0), Some(JoinOutcome::Done));
    assert!(w.model.obj_view(leaf_obj).unwrap().kind.is_none());
    assert_eq!(w.retire(1), Some(JoinOutcome::Done));
}

/// The world of waiting threads run by cores, with what a thread needs
/// to be run: its address space has a top table and three more below
/// it, and a frame mapped at the bottom. Returns the CNodes of
/// `wait_world` and a fourth with the tables: the top one in slot 0,
/// the last in slot 3.
fn run_world() -> (Box<World>, ObjId, ObjId, ObjId, ObjId) {
    run_world_in(Box::new(World::boot_inner(
        BIG_BITS, true, true, true, true,
    )))
}

fn run_world_in(booted: Box<World>) -> (Box<World>, ObjId, ObjId, ObjId, ObjId) {
    let (mut w, a, b, c) = wait_world_in(booted);
    let at = |cnode, index| SlotRef { cnode, index };
    let make = |w: &mut World, kind, dsts: Vec<SlotRef>| {
        let op = Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind,
            bits: 0,
            dsts,
        };
        assert_eq!(w.apply(&op), Ok(true));
    };
    make(&mut w, Kind::CNode, vec![at(b, 5)]);
    let d = object(&w, at(b, 5));
    make(&mut w, Kind::PageTable, (0..4).map(|i| at(d, i)).collect());
    let space = at(a, 4);
    let chain = [
        TableAt::Top,
        TableAt::Lower,
        TableAt::Under(object(&w, at(d, 1))),
        TableAt::Under(object(&w, at(d, 2))),
    ];
    for (i, place) in chain.into_iter().enumerate() {
        let op = Op::MapTable(at(d, i as u16), space, place);
        assert_eq!(w.apply(&op), Ok(true), "{op:?}");
    }
    let leaf = object(&w, at(d, 3));
    let op = Op::Map(at(c, 0), space, leaf, Access::Write, None);
    assert_eq!(w.apply(&op), Ok(true));
    (w, a, b, c, d)
}

/// `run_world` with a page of trap stubs mapped in the threads'
/// address space: a sealed frame run by a ticket, in slots 4 and 5 of
/// the fourth CNode. Registered if `dispatch` says how a trap from
/// elsewhere is taken. Returns the first and the fourth CNode.
fn trap_world(dispatch: Option<bool>) -> (Box<World>, ObjId, ObjId) {
    let (mut w, a, _, _, d) = run_world();
    trap_page(&mut w, a, d, dispatch);
    (w, a, d)
}

/// The page of trap stubs of [`trap_world`], in a world made by
/// [`run_world`].
fn trap_page(w: &mut World, a: ObjId, d: ObjId, dispatch: Option<bool>) {
    let (space, stubs, ticket) = (slot(a, 4), slot(d, 4), slot(d, 5));
    let leaf = object(w, slot(d, 3));
    for op in [
        Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind: Kind::Frame,
            bits: 0,
            dsts: vec![stubs],
        },
        Op::Seal(stubs),
        Op::Endorse(stubs, S::exec_grant_slot(), ticket),
        Op::Map(stubs, space, leaf, Access::Exec, Some(ticket)),
    ] {
        assert_eq!(w.apply(&op), Ok(true), "{op:?}");
    }
    if let Some(dispatch) = dispatch {
        let op = Op::SetTrapPage(space, stubs, dispatch);
        assert_eq!(w.apply(&op), Ok(true), "{op:?}");
    }
}

/// The message calls made as traps (review finding C-L-12, half a):
/// the registers set as the ABI says, the kernel's own trap code
/// entered, and the model beside it as for every other call. A
/// client calls, the server answers and receives in one trap with
/// nobody to receive from, and the client has its answer.
#[test]
fn message_calls_made_as_traps_come_to_what_the_model_says() {
    let (mut w, a, b, c, d) = run_world();
    trap_page(&mut w, a, d, Some(false));
    w.cored_mut().traps = true;
    let free: Vec<SlotRef> = (0..8)
        .map(|i| slot(c, i))
        .filter(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
        .collect();
    let through = |s: SlotRef| A {
        via: Some(3),
        index: s.index,
    };
    for (kind, dst) in [(Kind::Endpoint, free[0]), (Kind::Reply, free[1])] {
        let make = Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind,
            bits: 0,
            dsts: vec![dst],
        };
        assert_eq!(w.apply(&make), Ok(true));
    }
    let (ep, reply) = (through(free[0]), through(free[1]));
    let (client, server) = (slot(a, 0), slot(a, 1));
    assert!(w.dispatch(1, server));
    assert_eq!(
        by(&mut w, 1, Op::RecvUntil(ep, reply, u64::MAX)),
        JoinOutcome::Done
    );
    assert!(w.dispatch(0, client));
    assert_eq!(
        by(&mut w, 0, Op::CallUntil(ep, u64::MAX)),
        JoinOutcome::Done
    );
    assert!(w.dispatch(1, server));
    assert_eq!(
        by(&mut w, 1, Op::ReplyRecv(reply, ep, 0, None)),
        JoinOutcome::Done
    );
    assert_eq!(w.cored().hw.late, 1);
    assert!(w.dispatch(0, client));
    // A send through a capability that may only receive is refused
    // for the right it lacks, by the trap as by the model.
    let near = (0..8)
        .map(|i| slot(b, i))
        .rfind(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
        .unwrap();
    assert_eq!(w.apply(&Op::Copy(free[0], near, Rights::READ)), Ok(true));
    let listening = A {
        via: None,
        index: near.index,
    };
    assert_eq!(
        by(&mut w, 0, Op::SendAt(listening)),
        JoinOutcome::Refused(Error::NoRights)
    );
    assert_eq!(
        SENDS_REFUSED.with(|all| all.borrow().get("NoRights").copied()),
        Some(1)
    );
    // Nobody receives: the client's next call waits in the queue.
    assert_eq!(
        by(&mut w, 0, Op::CallUntil(ep, u64::MAX)),
        JoinOutcome::Done
    );
    assert!(w.cored().by_trap >= 5);
}

/// A trap is a kernel call only when the whole trap instruction lies
/// in the page its address space registered (kernel spec §5.2, review
/// finding C-TP-1): one that begins a byte before the page or ends a
/// byte after it is not from the page, whoever mapped the neighbour.
/// From elsewhere it is a fault, or goes to the entry in the page if
/// the space asked for that; with no page, every trap is a fault; and
/// a thread that was stopped made no trap.
#[test]
fn a_trap_is_a_call_only_when_all_of_it_lies_in_the_trap_page() {
    use columen_core::Trapped;
    fn judge(w: &mut World, at: u64, length: u64) -> Trapped {
        let cored = w.cored.as_deref_mut().unwrap();
        let mut judged = None;
        let ran = w.kernel.run(1, &mut cored.hw, |k: &mut K| {
            judged = Some(k.judge_trap(at, length)?);
            Ok(CP::Done)
        });
        assert!(matches!(ran, Ok(Ran::Done)));
        judged.unwrap()
    }
    for dispatch in [None, Some(false), Some(true)] {
        let (mut w, a, _) = trap_world(dispatch);
        let thread = slot(a, 0);
        assert!(w.dispatch(1, thread));
        // A core that runs no thread has nothing that traps.
        assert_eq!(w.trap(0, 0), None);
        let elsewhere = match dispatch {
            Some(true) => JoinOutcome::TrapDispatch,
            _ => JoinOutcome::TrapFault,
        };
        for place in 0..8 {
            let from_page = dispatch.is_some() && place < 3;
            let expected = if from_page {
                JoinOutcome::TrapCall
            } else {
                elsewhere
            };
            assert_eq!(w.trap(1, place), Some(expected), "place {place}");
        }
        let space = object(&w, slot(a, 4));
        let page = w.headers[&space.0].trap_page(w.kernel.mem()).unwrap();
        assert_eq!(page.is_some(), dispatch.is_some());
        // Not outside a call: the check that the thread still runs
        // comes first, and that is made at the entry.
        assert!(w.kernel.judge_trap(1 << 21, 2).is_err());
        if let Some(page) = page {
            let (first, bytes) = (page.address, columen_core::TrapPage::BYTES);
            let other = match page.dispatch {
                Some(entry) => Trapped::Dispatch(first + u64::from(entry)),
                None => Trapped::Fault,
            };
            assert_eq!(page.dispatch.is_some(), dispatch == Some(true));
            for (at, length, call) in [
                (first, 1, true),
                (first, bytes, true),
                (first + bytes - 1, 1, true),
                (first + bytes - 4, 4, true),
                (first, bytes + 1, false),
                (first + bytes - 1, 2, false),
                (first + bytes - 3, 4, false),
                (first - 1, 2, false),
                (first - 1, 1, false),
                (first + bytes, 1, false),
                // No instruction at all, and one past the end of all
                // addresses.
                (first, 0, false),
                (first + 8, u64::MAX, false),
                (u64::MAX, 2, false),
            ] {
                let expected = if call { Trapped::Call } else { other };
                assert_eq!(judge(&mut w, at, length), expected, "{at:#x} {length}");
            }
        }
        // Stopped by a call that waits for this core: its trap is none.
        assert_eq!(by(&mut w, 0, Op::Suspend(thread)), JoinOutcome::Waiting);
        assert_eq!(w.trap(1, 0), Some(JoinOutcome::Fault));
        assert_eq!(w.kernel.running(1).unwrap().thread, None);
        assert_eq!(w.trap(1, 0), None);
    }
}

/// The page of trap stubs keeps its address (kernel spec §3.6, review
/// finding C-TP-1): registered once, by naming its mapping; and from
/// then on nothing is mapped over any part of it but the page itself,
/// to be run. Not another frame, not the page to be read, not a larger
/// frame around it, not a new frame made from the same memory.
#[test]
fn nothing_but_the_trap_page_is_ever_mapped_at_its_address() {
    use columen_abi::Access as KA;
    use columen_abi::Error as E;
    let (mut w, second, third) = grant_world();
    let (space, leaf) = (root(2), object(&w, slot(second, 3)));
    let (memory, stubs, ticket, copy) = (
        slot(third, 2),
        slot(third, 3),
        slot(third, 4),
        slot(third, 5),
    );
    let (other, others_ticket) = (slot(second, 4), slot(third, 0));
    let (filler, large) = (slot(second, 5), slot(second, 6));
    let make = |untyped, kind, bits, dst| Op::Retype {
        untyped,
        kind,
        bits,
        dsts: vec![dst],
    };
    let run = Op::Map(stubs, space, leaf, Access::Exec, Some(ticket));
    // The stubs are the only thing made from a piece of memory of
    // their own, so that the piece can be used again later.
    for op in [
        make(S::BOOT_UNTYPED_SLOT, Kind::Untyped, 14, memory),
        make(memory, Kind::Frame, 0, stubs),
        Op::Seal(stubs),
        Op::Endorse(stubs, S::exec_grant_slot(), ticket),
        Op::Map(filler, space, leaf, Access::Read, None),
        run.clone(),
    ] {
        assert_eq!(w.apply(&op), Ok(true), "{op:?}");
    }
    // An entry beyond the page is no entry.
    let (s, f) = (w.name(space), w.name(stubs));
    let before = w.kernel.clone();
    assert!(matches!(
        w.kernel.set_trap_page(s, f, Some(4096)),
        Err(Stop::Refused(E::BadArgument))
    ));
    assert!(w.kernel == before);
    // Mapped to be run in one address space, the frame is no trap page
    // of another.
    let elsewhere = slot(third, 6);
    let another = make(S::BOOT_UNTYPED_SLOT, Kind::AddressSpace, 0, elsewhere);
    assert_eq!(w.apply(&another), Ok(true));
    let wrong = Op::SetTrapPage(elsewhere, stubs, false);
    assert_eq!(w.apply(&wrong), Err("NotMapped"));
    let register = Op::SetTrapPage(space, stubs, true);
    assert_eq!(w.apply(&register), Ok(true));
    for dispatch in [false, true] {
        let again = Op::SetTrapPage(space, stubs, dispatch);
        assert_eq!(w.apply(&again), Err("AlreadyBound"));
    }
    let page = w.headers[&object(&w, space).0]
        .trap_page(w.kernel.mem())
        .unwrap()
        .unwrap();
    // After the filler, so that a frame of two pages can lie around
    // the page without beginning there.
    assert_eq!(page.address, 17 << 12);
    assert_eq!(page.dispatch, Some(TRAP_ENTRY));

    // The page is taken out. Its address stays its own.
    assert_eq!(w.apply(&Op::Unmap(stubs)), Ok(true));
    assert_eq!(w.apply(&Op::Copy(stubs, copy, Rights::READ)), Ok(true));
    let refused = |w: &mut World, frame, vaddr, access, grant: Option<SlotRef>| {
        let before = w.kernel.clone();
        let (f, s, g) = (w.name(frame), w.name(space), grant.map(|g| w.name(g)));
        let r = w.kernel.map(f, s, vaddr, access, g);
        assert!(w.kernel == before, "a refused mapping changed something");
        match r {
            Err(Stop::Refused(e)) => e,
            other => panic!("not refused: {other:?}"),
        }
    };
    for (frame, access, grant) in [
        // Another frame, even one that may be run.
        (other, KA::Read, None),
        (other, KA::Exec, Some(others_ticket)),
        // The page itself, to be read or written, by any capability.
        (copy, KA::Read, None),
        (stubs, KA::Read, None),
        (stubs, KA::Write, None),
    ] {
        assert_eq!(
            refused(&mut w, frame, page.address, access, grant),
            E::MappingConflict,
            "{frame:?} {access:?}"
        );
    }
    // The page itself, to be run: at its address again.
    assert_eq!(w.apply(&run), Ok(true));
    let record = w.slot_at(stubs).mapping(w.kernel.mem()).unwrap().unwrap();
    assert_eq!(record.index, 17);

    // A frame of two pages around it: it begins a page before.
    assert_eq!(w.apply(&Op::Unmap(stubs)), Ok(true));
    assert_eq!(w.apply(&Op::Unmap(filler)), Ok(true));
    assert_eq!(
        refused(&mut w, large, page.address - 4096, KA::Read, None),
        E::MappingConflict
    );
    // The same through the harness, which asks for the first free
    // place once and then keeps off.
    let around = Op::Map(large, space, leaf, Access::Read, None);
    assert_eq!(w.apply(&around), Err("MappingConflict"));
    assert_eq!(w.seen.trap_page_kept, 1);
    assert_eq!(w.apply(&around), Ok(true));
    let record = w.slot_at(large).mapping(w.kernel.mem()).unwrap().unwrap();
    assert_eq!(record.index, 18);

    // The frame goes, and a new one is made from the same memory, with
    // the same header: sealed and vouched for like the first, it is
    // not the page.
    for gone in [copy, ticket, stubs] {
        assert_eq!(w.apply(&Op::Delete(gone, 10)), Ok(true));
    }
    for op in [
        make(memory, Kind::Frame, 0, stubs),
        Op::Seal(stubs),
        Op::Endorse(stubs, S::exec_grant_slot(), ticket),
    ] {
        assert_eq!(w.apply(&op), Ok(true), "{op:?}");
    }
    let new = w.headers[&object(&w, stubs).0];
    assert_eq!(new.at().raw(), page.frame);
    assert_ne!(new.born(w.kernel.mem()).unwrap(), page.frame_born);
    assert_eq!(
        refused(&mut w, stubs, page.address, KA::Exec, Some(ticket)),
        E::MappingConflict
    );
    // Elsewhere it runs like any vouched-for frame; the address space
    // has no place to trap from any more.
    assert_eq!(w.apply(&run), Ok(true));
    let record = w.slot_at(stubs).mapping(w.kernel.mem()).unwrap().unwrap();
    assert_eq!(record.index, 16);
    assert_eq!(
        w.headers[&object(&w, space).0].trap_page(w.kernel.mem()),
        Ok(Some(page))
    );
}

/// Threads run by three cores: a core is given a thread, runs it,
/// yields; the thread's calls are made by the core that runs it; a
/// call that leaves a thread on another core unable to run there
/// names it in its record, and the thread stays, whatever becomes of
/// its capabilities, until that core has stopped. After every step
/// what each core runs, the top table it walks from, whose registers
/// it has loaded and the threads each record names are the model's.
#[test]
fn three_cores_run_threads_alike_in_both() {
    threads_on_cores(false, false);
}

/// The same with the kernel as an image has it: no core is handed a
/// thread. Each takes the head of its queue of ready threads when it
/// comes to run nothing, sets its idle word and halts when there is
/// none, and is told when there is. After every step each core's
/// queue, in its order, its idle word and the interrupt on its way
/// are the model's too (kernel code design §4d, note S-1).
#[test]
fn three_cores_take_threads_from_their_queues_alike_in_both() {
    threads_on_cores(false, true);
    ran_together(170);
}

#[test]
fn three_cores_that_answer_first_take_threads_from_their_queues_alike_in_both() {
    threads_on_cores(true, true);
    ran_together(190);
}

/// The same with cores that answer every record that waits for them
/// before each thing they do, which is how the kernel's lock will have
/// it (hardware layer design §6: a core serves each time it takes the
/// lock). Then a core never enters a call with a thread that another
/// core's call has stopped: it stopped running it when it answered.
#[test]
fn three_cores_that_answer_first_run_threads_alike_in_both() {
    threads_on_cores(true, false);
}

/// A thread at the head of a queue whose registers another core
/// still has loaded is not run there: the core sets its idle word,
/// and is told when the registers have left the other (review finding
/// C-S1-2). Got to by way of a core that stopped as many threads
/// with nowhere to run as one look at a queue may (C-S1-3): it stays
/// as it is, with the registers of the thread that ran there.
#[test]
fn a_thread_whose_registers_are_on_another_core_waits_in_its_queue_for_them() {
    let (mut w, a, b, c, d) = run_world();
    let t = slot(a, 0);
    let t_header = w.headers[&object(&w, t).0].at().raw();
    for other in [slot(a, 1), slot(c, 3)] {
        assert_eq!(w.apply(&Op::Suspend(other)), Ok(true));
    }
    // Three threads with time and no address space.
    let lost = [slot(d, 4), slot(d, 5), slot(d, 6)];
    let times = [slot(c, 5), slot(c, 6), slot(b, 6)];
    for (kind, dsts) in [(Kind::Thread, lost), (Kind::SchedContext, times)] {
        let make = Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind,
            bits: 0,
            dsts: dsts.to_vec(),
        };
        assert_eq!(w.apply(&make), Ok(true));
    }
    for (thread, sched) in lost.into_iter().zip(times) {
        for op in [
            Op::BindSched(thread, sched),
            Op::Configure(S::sched_control_slot(), sched, true),
            Op::Resume(thread),
        ] {
            assert_eq!(w.apply(&op), Ok(true), "{op:?}");
        }
    }
    w.keep_queues();
    let runs = |w: &World, core: u32| w.kernel.running(core).unwrap();
    assert_eq!(runs(&w, 0).thread, Some(t_header));
    // Time is put on a core there is, and on no other.
    let (control, time) = (w.name(S::sched_control_slot()), w.name(slot(a, 2)));
    let before = w.kernel.clone();
    assert_eq!(
        w.kernel
            .configure_sched_on(control, time, true, CORES as u32),
        Err(Stop::Refused(columen_abi::Error::BadArgument))
    );
    assert!(w.kernel == before);
    // Its time moves to the third core while it runs on the first:
    // it runs on, and the third core has nothing yet.
    w.cored_mut().on = Some(2);
    let moved = Op::Configure(S::sched_control_slot(), slot(a, 2), true);
    assert_eq!(by(&mut w, 0, moved), JoinOutcome::Done);
    w.cored_mut().on = None;
    assert_eq!(runs(&w, 0).thread, Some(t_header));
    assert!(w.take(2) && w.kernel.is_idle(2).unwrap());
    assert!(w.halt(2));
    // It yields: it joins the third core's queue, which is told. The
    // first core stops two of the three that have nowhere to run and
    // looks no further for now, with the registers still loaded.
    assert!(w.yield_core(0));
    assert_eq!(w.cored().hw.wakes, 1);
    let first = runs(&w, 0);
    assert!(first.thread.is_none() && first.registers == Some(t_header));
    assert!(!w.kernel.is_idle(0).unwrap());
    for (thread, stopped) in lost.into_iter().zip([true, true, false]) {
        assert_eq!(!w.model.can_run(object(&w, thread)), stopped);
    }
    // The third core wakes, finds the registers elsewhere, and sets
    // its idle word again: nothing is on its way to it but the first
    // core's letting go.
    assert!(w.serve(2));
    assert!(runs(&w, 2).thread.is_none() && w.kernel.is_idle(2).unwrap());
    assert!(w.halt(2));
    // The first core looks again: the last of the three is stopped,
    // the core has nothing to run, lets the registers go and says so.
    assert!(w.take(0));
    assert!(w.kernel.is_idle(0).unwrap() && runs(&w, 0).registers.is_none());
    assert_eq!(w.cored().hw.wakes, 2);
    assert!(w.serve(2));
    assert_eq!(runs(&w, 2).thread, Some(t_header));
    assert_eq!(w.cored().seen.looked_again, 3);
}

/// A thread that waits leaves its core, which takes the next of its
/// queue. A thread a message or a signal wakes joins its core's
/// queue, and the core is told if it had nothing to run. The answer
/// is in the thread's registers when it is put on a core, and is
/// kept no longer.
#[test]
fn threads_go_between_their_queue_and_what_they_wait_in() {
    let (mut w, a, _, c, _) = run_world();
    let ids = [slot(a, 0), slot(a, 1), slot(c, 3)].map(|t| object(&w, t));
    let headers = ids.map(|t| w.headers[&t.0].at().raw());
    // In the third CNode, which the threads reach through their root.
    let bell = slot(c, 5);
    let make = Op::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::Notification,
        bits: 0,
        dsts: vec![bell],
    };
    assert_eq!(w.apply(&make), Ok(true));
    w.keep_queues();
    let at = |index| A { via: None, index };
    let runs = |w: &World, core: u32| w.kernel.running(core).unwrap().thread;
    let queue = |w: &World| {
        let mut all = Vec::new();
        let mut next = w.kernel.ready_head(0).unwrap();
        while let Some(t) = next {
            all.push(t.at().raw());
            next = w.kernel.ready_after(t).unwrap();
        }
        all
    };
    assert_eq!(runs(&w, 0), Some(headers[0]));
    assert_eq!(queue(&w), [headers[1], headers[2]]);
    // The first waits at the endpoint, then the second: each leaves
    // the core, which takes the next.
    for (thread, reply) in [(0, 1), (1, 2)] {
        let recv = Op::Recv(ids[thread], at(0), at(reply), vec![at(6)], Accept::ANY, 10);
        assert_eq!(by(&mut w, 0, recv), JoinOutcome::Done);
        assert_eq!(runs(&w, 0), Some(headers[thread + 1]));
    }
    assert!(queue(&w).is_empty());
    // The third calls: the receiver that waited longest has the
    // message and is ready; the caller waits for the answer and
    // leaves the core, which takes the receiver.
    let call = Op::Call(ids[2], at(0), Vec::new(), vec![at(6)], Accept::ANY, 10);
    assert_eq!(by(&mut w, 0, call), JoinOutcome::Done);
    assert_eq!(runs(&w, 0), Some(headers[0]));
    assert_eq!(w.cored().hw.answers, 1);
    assert_eq!(w.model.answer(ids[0]), None);
    // It waits at the notification: the core has nothing to run.
    let there = A {
        via: Some(3),
        index: 5,
    };
    assert_eq!(
        by(&mut w, 0, Op::Wait(ids[0], there, true)),
        JoinOutcome::Done
    );
    assert!(runs(&w, 0).is_none() && w.kernel.is_idle(0).unwrap());
    assert!(w.halt(0));
    // A signal from another core: the thread is ready, and its core
    // is told.
    assert_eq!(by(&mut w, 1, Op::Signal(bell)), JoinOutcome::Done);
    assert_eq!(queue(&w), [headers[0]]);
    assert_eq!(w.cored().hw.wakes, 1);
    assert!(w.serve(0));
    assert_eq!(runs(&w, 0), Some(headers[0]));
    assert_eq!(w.cored().hw.answers, 2);
    // It waits again, its core halts, and another core suspends it:
    // its wait ends, but it is in no queue for a moment either, and
    // its core is told of nothing (found by the random runs when
    // time was added to them: the kernel ended the wait before it
    // stopped the thread, and woke the core for a thread that had
    // left its queue again by the end of the call).
    assert_eq!(
        by(&mut w, 0, Op::Wait(ids[0], there, true)),
        JoinOutcome::Done
    );
    assert!(w.halt(0));
    // (By the third core: the second set its idle word when its
    // signal left it with nothing to run.)
    assert_eq!(by(&mut w, 2, Op::Suspend(slot(a, 0))), JoinOutcome::Done);
    assert!(queue(&w).is_empty());
    assert_eq!(w.cored().hw.wakes, 1);
    assert!(!w.cored().hw.told[0]);
}

fn threads_on_cores(serve_first: bool, ready: bool) {
    threads_and_registers_on_cores(serve_first, ready, false);
}

/// The registers of threads that do not run, read and written from
/// any core (kernel spec §4.3b): the model says who may, of which
/// threads, and that a call which finds them loaded on another core
/// is `Busy` until that core, asked by an interrupt, has served. What
/// a write stored is compared with what the harness says a thread may
/// keep of what was given.
#[test]
fn the_registers_of_stopped_threads_are_read_and_written_among_cores() {
    for ready in [false, true] {
        threads_and_registers_on_cores(false, ready, true);
    }
    let seen = REGISTERS_SEEN.get();
    eprintln!("registers: {seen:?}");
    assert!(seen.iter().take(9).all(|n| *n > 0), "{seen:?}");
}

/// The registers of a thread that waits with a fault report are its
/// owner's to read and write though the thread is started (kernel
/// spec §4.3b): in the walk with faults. The cores there keep
/// queues, and a core that finds nothing to run holds no thread's
/// registers, so no call is `Busy` here: that is in the test
/// `the_registers_of_a_thread_in_a_faults_wait_come_home_from_the_core_it_faulted_on`.
#[test]
fn the_registers_of_threads_that_wait_with_a_fault_are_read_and_written_among_cores() {
    REGISTERS_TOO.set(true);
    deadline_walk(false, true, false, (false, false));
    let seen = REGISTERS_SEEN.get();
    eprintln!("registers: {seen:?}");
    assert!([0, 1, 9].iter().all(|n| seen[*n] > 0), "{seen:?}");
}

fn threads_and_registers_on_cores(serve_first: bool, ready: bool, registers: bool) {
    const PER_WORLD: u64 = 400;
    let worlds = steps() / 8 / PER_WORLD;
    let mut total = CoreSeen::default();
    let (mut saved, mut dropped) = (0, 0);
    let (mut wakes, mut answers) = (0, 0);
    // What the hardware layer's machines were seen to do.
    let mut under = [0u64; 6];
    let only: Option<u64> = std::env::var("COLUMEN_WORLD")
        .ok()
        .and_then(|s| s.parse().ok());
    for seed in (1..=worlds).filter(|s| only.is_none_or(|o| o == *s)) {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        if std::env::var_os("COLUMEN_SHOW_CALLS").is_some() {
            eprintln!("world {seed}");
        }
        // In one world of three no trap page is registered, in one a
        // trap from elsewhere is a fault, in one it goes to the entry
        // in the page.
        let mut w = trap_world((seed % 3 != 0).then_some(seed % 3 == 2)).0;
        w.cored.as_deref_mut().unwrap().serve_first = serve_first;
        w.registers = registers;
        if ready {
            w.keep_queues();
            if (seed / 2) % 2 == 0 {
                spread(&mut w);
            }
        }
        for _ in 0..PER_WORLD {
            if w.cnodes().is_empty() {
                break;
            }
            core_step(&mut w, &mut rng);
        }
        w.settle();
        let cored = w.cored.as_deref().unwrap();
        let s = &cored.seen;
        total.dispatched += s.dispatched;
        total.trap_calls += s.trap_calls;
        total.trap_dispatches += s.trap_dispatches;
        total.trap_faults += s.trap_faults;
        total.trap_no_page += s.trap_no_page;
        total.yielded += s.yielded;
        total.registers_saved += s.registers_saved;
        total.stopped_at_entry += s.stopped_at_entry;
        total.stopped_by_record += s.stopped_by_record;
        total.threads_named += s.threads_named;
        total.threads_held_dead += s.threads_held_dead;
        total.calls += s.calls;
        total.waited += s.waited;
        total.loaded += s.loaded;
        total.looked_again += s.looked_again;
        total.halted += s.halted;
        total.woken += s.woken;
        total.expired += s.expired;
        total.timed_out += s.timed_out;
        total.expired_most += s.expired_most;
        total.expired_for_nothing += s.expired_for_nothing;
        total.expired_idle += s.expired_idle;
        total.retimed += s.retimed;
        wakes += cored.hw.wakes;
        answers += cored.hw.answers;
        saved += cored.hw.saved;
        dropped += cored.hw.dropped;
        let u = cored.hw.under.as_ref().unwrap();
        let seen = [
            u.loads,
            u.barriers_asked,
            u.fresh,
            u.restored,
            u.by_page,
            u.by_root,
        ];
        for (sum, one) in under.iter_mut().zip(seen) {
            *sum += one;
        }
    }
    eprintln!("{total:?} saved {saved} dropped {dropped} wakes {wakes} answers {answers}");
    eprintln!("machines: loads, barriers asked, fresh, restored, by page, by root {under:?}");
    if only.is_none() {
        // The checks of the machines had something to check: tables
        // loaded, address spaces changed, registers given fresh and
        // given back, pages forgotten. (No frame of these worlds is
        // large enough to be forgotten by loading the root again;
        // that is the hardware layer's own test.)
        assert!(under[..5].iter().all(|n| *n > 0), "{under:?}");
        if ready {
            assert_eq!(total.dispatched, 0);
            assert!(total.looked_again > 0 && total.halted > 0 && total.woken > 0);
            assert!(wakes > 0 && answers > 0);
        } else {
            assert!(total.dispatched > worlds && wakes == 0 && answers == 0);
        }
        // An idle core holds no registers, so with queues there are
        // seldom any to save in a step of their own.
        assert!(total.yielded > 0 && (ready || total.registers_saved > 0));
        assert!(total.stopped_by_record > 0);
        assert!(total.stopped_at_entry == 0 || !serve_first);
        assert!(serve_first || ready || total.stopped_at_entry > 0);
        assert!(total.threads_named > 0 && (ready || total.threads_held_dead > 0));
        assert!(saved > 0 && dropped > 0 && total.loaded > 0);
        assert!(total.trap_calls > 0 && total.trap_dispatches > 0);
        assert!(total.trap_faults > 0 && total.trap_no_page > 0);
    }
}

/// The registers of a thread that does not run, where a core that
/// ran it still has them loaded (kernel spec §4.3b). A call on
/// another core that comes for them is `Busy`, and never for good:
/// it has that core asked, by an interrupt and once, and when the
/// core serves they go home and the call is made. The calling core's
/// own it saves there and then. What a write stores is the registers
/// made a thread's, and words no thread may have are refused.
#[test]
fn registers_loaded_on_another_core_come_home_when_that_core_serves() {
    let (mut w, a, ..) = run_world();
    let t = slot(a, 0);
    let header = w.headers[&object(&w, t).0].at().raw();
    let mut words = [0u64; 20];
    for (n, word) in (1u64..).zip(&mut words) {
        *word = n << 12;
    }
    // Every flag: a thread keeps few of them.
    words[17] = u64::MAX;
    let interrupts = |w: &World| w.cored().hw.interrupts;
    let registers = |w: &World, core: u32| w.kernel.running(core).unwrap().registers;
    assert!(w.dispatch(1, t));
    assert!(w.yield_core(1));
    assert_eq!(registers(&w, 1), Some(header));
    // Running, it has its registers: there are none to read.
    assert_eq!(
        by(&mut w, 0, Op::ReadRegisters(t)),
        JoinOutcome::Refused(Error::NotReady)
    );
    assert_eq!(by(&mut w, 0, Op::Suspend(t)), JoinOutcome::Done);
    let told = interrupts(&w);
    assert_eq!(by(&mut w, 0, Op::ReadRegisters(t)), JoinOutcome::Busy);
    assert!(w.kernel.asked(1).unwrap());
    assert_eq!(interrupts(&w), told + 1);
    // Asked once: a second call, from any core, is `Busy` and sends
    // nothing more.
    assert_eq!(
        by(&mut w, 2, Op::WriteRegisters(t, words)),
        JoinOutcome::Busy
    );
    assert_eq!(by(&mut w, 0, Op::ReadRegisters(t)), JoinOutcome::Busy);
    assert_eq!(interrupts(&w), told + 1);
    // Words no thread may have are refused before that is looked at.
    let mut bad = words;
    bad[16] = 1 << 47;
    assert_eq!(
        by(&mut w, 2, Op::WriteRegisters(t, bad)),
        JoinOutcome::Refused(Error::BadArgument)
    );
    let saved = w.cored().hw.saved;
    assert!(w.serve(1));
    assert_eq!(registers(&w, 1), None);
    assert!(!w.kernel.asked(1).unwrap());
    assert_eq!(w.cored().hw.saved, saved + 1);
    // Nothing more to serve there.
    assert!(!w.serve(1));
    assert_eq!(by(&mut w, 0, Op::ReadRegisters(t)), JoinOutcome::Done);
    // (The harness compares what was stored with the registers made
    // a thread's.)
    assert_eq!(
        by(&mut w, 2, Op::WriteRegisters(t, words)),
        JoinOutcome::Done
    );
    assert_eq!(interrupts(&w), told + 1);
    assert_eq!(by(&mut w, 0, Op::ReadFaults(t)), JoinOutcome::Done);

    // The calling core's own: saved by the call, with nobody asked.
    assert_eq!(by(&mut w, 0, Op::Resume(t)), JoinOutcome::Done);
    assert!(w.dispatch(2, t));
    assert!(w.yield_core(2));
    assert_eq!(by(&mut w, 2, Op::Suspend(t)), JoinOutcome::Done);
    assert_eq!(registers(&w, 2), Some(header));
    let saved = w.cored().hw.saved;
    assert_eq!(by(&mut w, 2, Op::ReadRegisters(t)), JoinOutcome::Done);
    assert_eq!(registers(&w, 2), None);
    assert_eq!(w.cored().hw.saved, saved + 1);
    assert_eq!(interrupts(&w), told + 1);
    assert!((0..3).all(|core| !w.kernel.asked(core).unwrap()));

    // A core that runs another thread by now is asked all the same,
    // and has nothing of the stopped thread's: it only says so.
    let (mut w, a, ..) = run_world();
    let (t, other) = (slot(a, 0), slot(a, 1));
    assert!(w.dispatch(1, t));
    assert!(w.yield_core(1));
    assert_eq!(by(&mut w, 0, Op::Suspend(t)), JoinOutcome::Done);
    assert_eq!(by(&mut w, 0, Op::ReadRegisters(t)), JoinOutcome::Busy);
    // Dispatching the other thread takes the registers off the core.
    assert!(w.dispatch(1, other));
    assert_eq!(by(&mut w, 0, Op::ReadRegisters(t)), JoinOutcome::Done);
    assert!(w.kernel.asked(1).unwrap());
    assert!(w.serve(1));
    assert!(!w.kernel.asked(1).unwrap());
    let other = w.headers[&object(&w, other).0].at().raw();
    assert_eq!(registers(&w, 1), Some(other));

    // Review finding C-R-3. A core that waits in a call of its own
    // keeps what it has loaded until the call is over: asked then, it
    // only says so, and is asked again.
    let (mut w, a, ..) = run_world();
    let (t, other) = (slot(a, 0), slot(a, 1));
    let header = w.headers[&object(&w, t).0].at().raw();
    assert!(w.dispatch(0, t));
    assert!(w.yield_core(0));
    assert!(w.dispatch(2, other));
    // Core 0's call stops what core 2 runs, and waits for it.
    assert_eq!(by(&mut w, 0, Op::Suspend(other)), JoinOutcome::Waiting);
    assert_eq!(by(&mut w, 1, Op::Suspend(t)), JoinOutcome::Done);
    let told = interrupts(&w);
    assert_eq!(by(&mut w, 1, Op::ReadRegisters(t)), JoinOutcome::Busy);
    assert!(w.serve(0));
    assert!(!w.kernel.asked(0).unwrap());
    assert_eq!(registers(&w, 0), Some(header));
    assert_eq!(by(&mut w, 1, Op::ReadRegisters(t)), JoinOutcome::Busy);
    assert_eq!(interrupts(&w), told + 2);
    assert!(w.serve(2) && w.serve(1));
    assert_eq!(w.retire(0), Some(JoinOutcome::Done));
    assert_eq!(registers(&w, 0), Some(header));
    assert!(!w.serve(0));
    assert_eq!(by(&mut w, 1, Op::ReadRegisters(t)), JoinOutcome::Busy);
    assert!(w.serve(0));
    assert_eq!(registers(&w, 0), None);
    assert_eq!(by(&mut w, 1, Op::ReadRegisters(t)), JoinOutcome::Done);
    assert_eq!(interrupts(&w), told + 3);
}

/// Review finding C-R-4. With queues, a core that has stood down as
/// many threads as one look may stays as it is: it runs nothing, has
/// not set its idle word and still has the registers of the thread
/// it ran last, with a ready thread at the head of its queue. Asked
/// for those registers there, it saves them and looks at its queue
/// in the same serve: the ready thread runs with no interrupt more.
#[test]
fn a_core_asked_for_registers_between_two_looks_takes_its_next_thread() {
    let (mut w, a, b, c, d) = run_world();
    let control = S::sched_control_slot();
    // Two threads with time and nowhere to run.
    let (lost, time) = ([slot(d, 4), slot(d, 5)], [slot(d, 6), slot(b, 6)]);
    for (kind, dsts) in [(Kind::Thread, lost), (Kind::SchedContext, time)] {
        let op = Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind,
            bits: 0,
            dsts: dsts.to_vec(),
        };
        assert_eq!(w.apply(&op), Ok(true));
    }
    for (thread, sched) in lost.into_iter().zip(time) {
        for op in [
            Op::BindSched(thread, sched),
            Op::Configure(control, sched, true),
            Op::Resume(thread),
        ] {
            assert_eq!(w.apply(&op), Ok(true), "{op:?}");
        }
    }
    let header = |w: &World, s: SlotRef| w.headers[&object(w, s).0].at().raw();
    let runs = |w: &World, core: u32| w.kernel.running(core).unwrap().thread;
    let (first, second, third) = (slot(a, 0), slot(a, 1), slot(c, 3));
    w.keep_queues();
    assert_eq!(runs(&w, 0), Some(header(&w, first)));
    // The third thread's time goes to core 1, which takes it.
    w.cored_mut().on = Some(1);
    assert_eq!(
        by(&mut w, 0, Op::Configure(control, slot(c, 4), true)),
        JoinOutcome::Done
    );
    assert!(w.take(1) || (w.halt(1) && w.serve(1)));
    assert_eq!(runs(&w, 1), Some(header(&w, third)));
    // The first gives up the core to the second; the second gives it
    // up, and the look stands the two down and stops there, with the
    // first at the head of the queue.
    assert!(w.yield_core(0));
    assert_eq!(runs(&w, 0), Some(header(&w, second)));
    assert!(w.yield_core(0));
    let on = w.kernel.running(0).unwrap();
    assert_eq!((on.thread, on.registers), (None, Some(header(&w, second))));
    assert!(!w.kernel.is_idle(0).unwrap());
    assert_eq!(
        w.kernel.ready_head(0).unwrap().map(|t| t.at().raw()),
        Some(header(&w, first))
    );
    // The second is stopped from core 1 and its registers asked for.
    assert_eq!(by(&mut w, 1, Op::Suspend(second)), JoinOutcome::Done);
    assert_eq!(by(&mut w, 1, Op::ReadRegisters(second)), JoinOutcome::Busy);
    assert!(w.kernel.asked(0).unwrap());
    let (interrupts, wakes) = (w.cored().hw.interrupts, w.cored().hw.wakes);
    assert!(w.serve(0));
    let on = w.kernel.running(0).unwrap();
    let first = Some(header(&w, first));
    assert_eq!((on.thread, on.registers), (first, first));
    assert_eq!(
        (w.cored().hw.interrupts, w.cored().hw.wakes),
        (interrupts, wakes)
    );
    assert_eq!(by(&mut w, 1, Op::ReadRegisters(second)), JoinOutcome::Done);
}

/// Review finding C41-1. A thread stopped by a call on another core
/// makes no call of its own before its core has answered: at the next
/// entry the core finds that it can no longer run and stops running
/// it, and the call (here, to start itself again) is not made.
#[test]
fn a_thread_stopped_from_another_core_makes_no_call_of_its_own() {
    let (mut w, a, b, ..) = run_world();
    let t = slot(a, 0);
    let header = w.headers[&object(&w, t).0].at().raw();
    assert!(w.dispatch(1, t));
    assert_eq!(by(&mut w, 0, Op::Suspend(t)), JoinOutcome::Waiting);
    assert_eq!(w.kernel.record(0).unwrap().threads, 1);
    assert_eq!(w.kernel.record_thread(0, 0).unwrap(), header);
    assert_eq!(w.kernel.running(1).unwrap().thread, Some(header));
    // Review finding C-K5b-4. Only the call that stopped it waits for
    // that core: a third core's call meanwhile has nothing to tell it,
    // posts no record and is done at once.
    let make = Op::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::Frame,
        bits: 0,
        dsts: vec![slot(b, 6)],
    };
    assert_eq!(by(&mut w, 2, make), JoinOutcome::Done);
    let none = w.kernel.record(2).unwrap();
    assert!(none.threads == 0 && none.waiting == 0);
    assert_eq!(by(&mut w, 1, Op::Resume(t)), JoinOutcome::Fault);
    let run = w.kernel.running(1).unwrap();
    assert_eq!(
        (run.thread, run.root, run.registers),
        (None, None, Some(header))
    );
    assert!(!w.model.can_run(object(&w, t)));
    // When it answers, the registers are saved into the thread.
    assert!(w.serve(1));
    assert_eq!(w.kernel.running(1).unwrap().registers, None);
    assert_eq!((w.cored().hw.saved, w.cored().hw.dropped), (1, 0));
    assert!(w.serve(2));
    assert_eq!(w.retire(0), Some(JoinOutcome::Done));
    // Stopped is stopped: nothing gives it to a core.
    assert!(!w.dispatch(1, t));

    // Its last capability taken by a third core in that window: the
    // record that stopped it holds it, and this call waits for nobody.
    let (mut w, a, ..) = run_world();
    let t = slot(a, 0);
    let t_obj = object(&w, t);
    assert!(w.dispatch(1, t));
    assert_eq!(by(&mut w, 0, Op::Suspend(t)), JoinOutcome::Waiting);
    assert_eq!(by(&mut w, 2, Op::Delete(t, 10)), JoinOutcome::Done);
    let o = w.model.obj_view(t_obj).unwrap();
    assert!(o.kind == Some(Kind::Thread) && o.caps == 0 && o.held == 1);
    assert!(w.serve(1) && w.serve(2));
    assert_eq!((w.cored().hw.saved, w.cored().hw.dropped), (0, 1));
    assert_eq!(w.retire(0), Some(JoinOutcome::Done));
    assert!(w.model.obj_view(t_obj).unwrap().kind.is_none());

    // A core that has answered was told for that time only. If it runs
    // the thread again while the old record is still there, the call
    // that stops it then names it again and waits.
    let (mut w, a, ..) = run_world();
    let t = slot(a, 0);
    assert!(w.dispatch(1, t));
    assert_eq!(by(&mut w, 0, Op::Suspend(t)), JoinOutcome::Waiting);
    assert!(w.serve(1) && w.serve(2));
    assert_eq!(by(&mut w, 1, Op::Resume(t)), JoinOutcome::Done);
    assert!(w.dispatch(1, t));
    assert_eq!(by(&mut w, 2, Op::Suspend(t)), JoinOutcome::Waiting);
    assert_eq!(w.kernel.record(2).unwrap().threads, 1);
    w.settle();
    assert!(w.kernel.running(1).unwrap().thread.is_none());
}

/// Review finding C-L-10. A `ReplyRecv` whose answer takes lent time
/// from a server that another core runs, and whose receive is then
/// refused, is not a refused call: the other core is told to stop
/// the server, and the core that made the call waits for it. (After
/// a refused call the kernel proper tells no core anything, and the
/// server would run on with no time until its core next came into
/// the kernel.)
#[test]
fn an_answer_that_stops_a_thread_elsewhere_stands_when_its_receive_is_refused() {
    answer_from_elsewhere();
    refusal_after_a_removal();
}

/// The same with every message call made as a trap: the trap that
/// answers waits for the core whose thread it stopped, the trap code
/// looks again when that core has answered, and the status says the
/// answer went and what the receive was refused for. With the trap's
/// rule gone (C-L-10) the refusal follows a removal, and the kernel
/// stops.
#[test]
fn an_answer_by_a_trap_that_stops_a_thread_elsewhere_stands_when_its_receive_is_refused() {
    BY_TRAPS.set(true);
    answer_from_elsewhere();
    let seen = TRAPS_SEEN.get();
    assert!(seen[5] == 1 && seen[6] > 0 && seen[7] == 1, "{seen:?}");
}

/// A third thread answers for a server that runs on lent time on
/// another core, and only looks for the next caller.
fn answer_from_elsewhere() {
    let (mut w, reply, ep, third, (client_id, server_id), lent) = lent_elsewhere();
    // A third thread answers for it and only looks for the next.
    assert!(w.dispatch(2, third));
    let late = w.cored().hw.late;
    assert_eq!(
        by(&mut w, 2, Op::ReplyRecv(reply, ep, 0, None)),
        JoinOutcome::Waiting
    );
    // A trap's status is the thread's to read when the trap is
    // over: after the core has looked again.
    assert_eq!(w.cored().hw.late, late + u64::from(!BY_TRAPS.get()));
    assert_eq!(w.kernel.record(2).unwrap().threads, 1);
    assert_eq!(w.model.sched_of(client_id), Some(lent));
    assert_eq!(w.model.sched_of(server_id), None);
    assert!(w.model.lent_of(lent).is_none());
    assert!(w.serve(1) && w.serve(0));
    assert_eq!(w.retire(2), Some(JoinOutcome::Done));
    assert_eq!(w.cored().hw.late, late + 1);
    assert!(w.kernel.running(1).unwrap().thread.is_none());
}

/// Review finding C-R-5. A thread that is stopped from another core
/// in the middle of a call of its own that waits: its core stops
/// running it and keeps its registers until that call is over. So no
/// core runs the thread past its trap before the call has its status
/// (started again, it is refused everywhere), a call for its
/// registers is `Busy` and waits for nobody, and when the call is
/// over the status is in the registers the core then saves. Directly
/// and with the call as a trap, where the saved image is read.
#[test]
fn a_thread_stopped_in_the_middle_of_its_call_has_the_calls_status_when_it_runs_again() {
    for traps in [false, true] {
        BY_TRAPS.set(traps);
        let (mut w, reply, ep, third, ..) = lent_elsewhere();
        let header = w.headers[&object(&w, third).0];
        let at = Some(header.at().raw());
        assert!(w.dispatch(2, third));
        // Its call stops the server on core 1, and waits for it.
        assert_eq!(
            by(&mut w, 2, Op::ReplyRecv(reply, ep, 0, None)),
            JoinOutcome::Waiting
        );
        // Stopped from core 0 meanwhile: core 2 answers that, runs it
        // no longer and has its registers still.
        assert_eq!(by(&mut w, 0, Op::Suspend(third)), JoinOutcome::Waiting);
        assert!(w.serve(2));
        let on = w.kernel.running(2).unwrap();
        assert_eq!((on.thread, on.registers), (None, at));
        assert!(w.serve(1));
        assert_eq!(w.retire(0), Some(JoinOutcome::Done));
        // Started again, no core takes it: its call is not over.
        assert_eq!(by(&mut w, 0, Op::Resume(third)), JoinOutcome::Done);
        assert!(!w.dispatch(0, third));
        assert_eq!(by(&mut w, 0, Op::Suspend(third)), JoinOutcome::Done);
        // Its registers are asked for: `Busy` at once, the core that
        // asks waits for nobody, and core 2 keeps them.
        assert_eq!(by(&mut w, 0, Op::ReadRegisters(third)), JoinOutcome::Busy);
        assert!(!w.cored().joined.is_waiting(0));
        assert!(w.serve(2));
        assert_eq!(w.kernel.running(2).unwrap().registers, at);
        // The call is over: its status goes to the registers, which
        // are on the core still, and the core saves them.
        assert_eq!(w.retire(2), Some(JoinOutcome::Done));
        assert_eq!(w.kernel.running(2).unwrap().registers, at);
        w.cored_mut().hw.status_saved = None;
        assert!(w.save_registers(2));
        if traps {
            // The trap's number is register 0: the image's first word.
            assert_eq!(columen_abi::x86_64::TRAP.raw(), 0);
            let want = columen_abi::REPLIED | u64::from(columen_abi::Error::NotReady.raw());
            assert_eq!(
                w.cored().hw.status_saved,
                Some(want),
                "the status of a call it was stopped in"
            );
        }
        assert_eq!(by(&mut w, 0, Op::ReadRegisters(third)), JoinOutcome::Done);
        assert_eq!(by(&mut w, 0, Op::Resume(third)), JoinOutcome::Done);
        assert!(w.dispatch(0, third));
    }
}

/// A world with queues for the tests of C-B-6: the first thread on
/// a budget of 5 in 30 on core 0 and run there, the second on core
/// 1 and the third on core 2, each run there, and a fourth thread
/// that is started and has no time. Returns the fourth thread's
/// slot.
#[allow(clippy::type_complexity)]
fn budget_moves_world() -> (Box<World>, ObjId, ObjId, SlotRef, (A, A)) {
    let (mut w, a, b, c, d) = run_world();
    let free: Vec<SlotRef> = [b, c, d]
        .into_iter()
        .flat_map(|cnode| (0..8).map(move |i| slot(cnode, i)))
        .filter(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
        .collect();
    let fourth = free[0];
    let make = Op::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::Thread,
        bits: 0,
        dsts: vec![fourth],
    };
    assert_eq!(w.apply(&make), Ok(true));
    // And an endpoint and a Reply object in the third thread's CNode.
    let far: Vec<SlotRef> = free.iter().copied().filter(|s| s.cnode == c).collect();
    for (kind, dst) in [(Kind::Endpoint, far[0]), (Kind::Reply, far[1])] {
        let make = Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind,
            bits: 0,
            dsts: vec![dst],
        };
        assert_eq!(w.apply(&make), Ok(true));
    }
    let through = |s: SlotRef| A {
        via: Some(3),
        index: s.index,
    };
    let doors = (through(far[0]), through(far[1]));
    for op in [
        Op::SetSpace(fourth, slot(a, 4)),
        Op::SetRoot(fourth, slot(a, 5), 1000),
        Op::Resume(fourth),
    ] {
        assert_eq!(w.apply(&op), Ok(true), "{op:?}");
    }
    w.keep_queues();
    let control = S::sched_control_slot();
    for (core, time) in [(1, slot(a, 3)), (2, slot(c, 4))] {
        w.cored_mut().on = Some(core);
        assert_eq!(w.apply(&Op::Configure(control, time, true)), Ok(true));
    }
    w.cored_mut().on = None;
    let budget = Op::ConfigureBudget(control, slot(a, 2), 5, 30, 0);
    assert_eq!(w.apply(&budget), Ok(true));
    for core in 0..CORES {
        w.take(core);
    }
    let runs = |core: usize| w.cored().joined.running(core);
    assert_eq!(runs(0), Some(object(&w, slot(a, 0))));
    assert_eq!(runs(1), Some(object(&w, slot(a, 1))));
    assert_eq!(runs(2), Some(object(&w, slot(c, 3))));
    (w, a, c, fourth, doors)
}

/// A core that stops running its thread while it waits in a call of
/// its own counts there and then (review finding C-B-6). Before, it
/// counted when its call was over, by the SchedContext it had taken
/// the thread with: the thread's budget was taken for the rest of a
/// call that was no longer its own, and if the SchedContext had gone
/// to another thread on another core meanwhile, that thread's budget
/// was.
#[test]
fn a_core_in_its_own_call_counts_when_it_stops_running_its_thread() {
    // Once with some of the budget left at that moment, once with
    // none: then the thread is in no queue, its SchedContext waits
    // on the timer for its period, and nothing is in two places.
    for all in [false, true] {
        let (mut w, a, c, fourth, _) = budget_moves_world();
        let (first, third, time) = (slot(a, 0), slot(c, 3), slot(a, 2));
        let s = object(&w, time);
        let control = S::sched_control_slot();
        // The first thread runs for three counts, one of them not its
        // own, and its call waits for core 2.
        w.advance(1);
        w.uncount(0, 1);
        assert_eq!(by(&mut w, 0, Op::Suspend(third)), JoinOutcome::Waiting);
        w.advance(if all { 6 } else { 2 });
        assert_eq!(w.model.left_of(s), Some(5));
        // Stopped from core 1: core 0 answers in its call, runs the
        // thread no longer, and has counted: two of the five are gone
        // and nothing is left out.
        assert_eq!(by(&mut w, 1, Op::Suspend(first)), JoinOutcome::Waiting);
        assert!(w.serve(0));
        assert_eq!(w.kernel.running(0).unwrap().thread, None);
        assert_eq!(w.model.left_of(s), Some(if all { 0 } else { 3 }));
        assert_eq!(w.kernel.uncounted(0), Ok(0));
        // After every step the harness reads each core's queue from
        // the kernel and compares it with the model's, where a
        // thread has one place at most (`turn_of`), and the timers
        // likewise. Here the model's side: out of time, the thread
        // is in no queue and its SchedContext is on the timer.
        let t = object(&w, first);
        assert_eq!(w.model.filled_at(s).is_some(), all);
        assert!(w.model.turn_of(t).is_none() && !w.model.can_run(t));
        assert!(w.serve(2));
        assert_eq!(w.retire(1), Some(JoinOutcome::Done));
        // The time goes to the fourth thread on core 1, which runs it
        // out there.
        for op in [
            Op::UnbindSched(time),
            Op::BindSched(fourth, time),
            // (Taken and given again: a period of its own.)
            Op::ConfigureBudget(control, time, 0, 30, 1),
            Op::ConfigureBudget(control, time, 5, 30, 1),
        ] {
            assert_eq!(by(&mut w, 1, op.clone()), JoinOutcome::Done, "{op:?}");
        }
        assert!(w.yield_core(1));
        assert_eq!(w.cored().joined.running(1), Some(object(&w, fourth)));
        w.advance(4);
        assert!(w.yield_core(1));
        assert_eq!(w.model.left_of(s), Some(1));
        // Core 0's call is over, counts later: nothing more is taken.
        w.advance(3);
        assert_eq!(w.retire(0), Some(JoinOutcome::Done));
        assert_eq!(w.model.left_of(s), Some(1));
        assert_eq!(w.model.filled_at(s), None);
        w.settle();
    }
}

/// The count at a stand down can end the budget of a thread that
/// would run otherwise: here its core, which waits in a call, is
/// asked to stop it because the top table of its address space is
/// taken out. The budget ends first and the thread leaves the core
/// second, so it goes to no queue: its SchedContext waits on the
/// timer for the period, and the thread is in one place. (After
/// every step the harness reads each core's queue from the kernel
/// and compares it with the model's, where a thread has one place at
/// most, and the timers likewise.)
#[test]
fn a_budget_that_ends_at_a_stand_down_leaves_the_thread_in_no_queue() {
    let (mut w, a, c, _, _) = budget_moves_world();
    let (first, third, time) = (slot(a, 0), slot(c, 3), slot(a, 2));
    let (t, s) = (object(&w, first), object(&w, time));
    let top = w
        .slots_where(|c| c.is_some_and(|c| c.kind == Kind::PageTable))
        .into_iter()
        .find(|slot| slot.index == 0)
        .expect("the top table");
    assert_eq!(by(&mut w, 0, Op::Suspend(third)), JoinOutcome::Waiting);
    w.advance(6);
    assert_eq!(by(&mut w, 1, Op::Delete(top, 10)), JoinOutcome::Waiting);
    assert!(w.serve(0));
    assert_eq!(w.kernel.running(0).unwrap().thread, None);
    assert_eq!(w.model.left_of(s), Some(0));
    assert!(w.model.filled_at(s).is_some());
    assert!(w.model.turn_of(t).is_none() && !w.model.can_run(t));
    w.serve(2);
    assert_eq!(w.retire(1), Some(JoinOutcome::Done));
    assert_eq!(w.retire(0), Some(JoinOutcome::Done));
    w.settle();
    assert!(w.model.turn_of(t).is_none() && w.model.filled_at(s).is_some());
}

/// The same at the end of a core's own call (review finding C-B-7):
/// a call that leaves a record open and its own thread unable to run
/// (here an answer that takes lent time from a thread another core
/// runs, and then a receive that waits) counts as the thread leaves
/// the core, not when the record is answered. Before, the wait for
/// the other core was taken from the thread's budget, and from
/// another thread's if the SchedContext had gone to it meanwhile.
#[test]
fn a_core_whose_call_leaves_its_thread_waiting_counts_as_the_thread_leaves() {
    let (mut w, a, c, fourth, (ep, reply)) = budget_moves_world();
    let (client, server, third) = (slot(a, 0), slot(a, 1), slot(c, 3));
    let time = slot(c, 4);
    let s = object(&w, time);
    let control = S::sched_control_slot();
    // The first thread's time has no end; the third's is 5 in 30.
    let through = |w: &mut World, core: usize, op: Op| {
        if by(w, core, op) == JoinOutcome::Waiting {
            for other in (0..CORES).filter(|c| *c != core) {
                w.serve(other);
            }
            assert_eq!(w.retire(core), Some(JoinOutcome::Done));
        }
        w.settle();
    };
    w.cored_mut().on = Some(0);
    through(&mut w, 1, Op::Configure(control, slot(a, 2), true));
    w.cored_mut().on = None;
    through(&mut w, 0, Op::ConfigureBudget(control, time, 5, 30, 2));
    for core in 0..CORES {
        w.take(core);
    }
    assert_eq!(w.cored().joined.running(2), Some(object(&w, third)));
    // The server receives and loses its time; the client calls, and
    // the server runs on the client's time, on core 0.
    assert_eq!(
        by(&mut w, 1, Op::RecvUntil(ep, reply, u64::MAX)),
        JoinOutcome::Done
    );
    assert_eq!(
        by(&mut w, 2, Op::UnbindSched(slot(a, 3))),
        JoinOutcome::Done
    );
    assert_eq!(
        by(&mut w, 0, Op::CallUntil(ep, u64::MAX)),
        JoinOutcome::Done
    );
    w.settle();
    assert_eq!(w.cored().joined.running(0), Some(object(&w, server)));
    // The third thread runs two counts, answers for the server and
    // receives: core 0 is asked to stop the server, the third thread
    // waits and leaves core 2, whose call is not over.
    w.advance(2);
    assert_eq!(
        by(&mut w, 2, Op::ReplyRecv(reply, ep, u64::MAX, None)),
        JoinOutcome::Waiting
    );
    assert_eq!(w.kernel.running(2).unwrap().thread, None);
    assert_eq!(w.model.left_of(s), Some(3));
    // Its time goes to the fourth thread on core 0, which runs it
    // out there, while core 2 still waits.
    assert!(w.serve(0));
    assert_eq!(w.cored().joined.running(0), Some(object(&w, client)));
    for op in [
        Op::UnbindSched(time),
        Op::BindSched(fourth, time),
        // (Taken and given again: a period of its own.)
        Op::ConfigureBudget(control, time, 0, 30, 0),
        Op::ConfigureBudget(control, time, 5, 30, 0),
    ] {
        assert_eq!(by(&mut w, 0, op.clone()), JoinOutcome::Done, "{op:?}");
    }
    assert!(w.yield_core(0));
    assert_eq!(w.cored().joined.running(0), Some(object(&w, fourth)));
    w.advance(4);
    assert!(w.yield_core(0));
    assert_eq!(w.model.left_of(s), Some(1));
    // Core 2's call is over, counts later: nothing more is taken.
    w.advance(3);
    w.serve(1);
    assert_eq!(w.retire(2), Some(JoinOutcome::Done));
    assert_eq!(w.model.left_of(s), Some(1));
    assert_eq!(w.model.filled_at(s), None);
    w.settle();
}

/// A core that is asked to stop a thread runs it until it answers,
/// and counts then. If the thread's SchedContext has gone to another
/// thread on another core by then and that thread has run it out,
/// the late count finds it out of time and leaves it where it is on
/// the timer (kernel spec §8.2).
#[test]
fn a_late_count_leaves_a_context_another_core_ran_out_on_its_timer() {
    let (mut w, a, _, fourth, _) = budget_moves_world();
    let time = slot(a, 2);
    let s = object(&w, time);
    let control = S::sched_control_slot();
    w.advance(1);
    // Core 1 takes the time from the first thread: core 0 is asked
    // and has not answered.
    assert_eq!(by(&mut w, 1, Op::UnbindSched(time)), JoinOutcome::Waiting);
    // Core 2 gives it to the fourth thread, on its own core, and
    // runs it out.
    for op in [
        Op::BindSched(fourth, time),
        Op::ConfigureBudget(control, time, 5, 30, 2),
    ] {
        assert_eq!(by(&mut w, 2, op.clone()), JoinOutcome::Done, "{op:?}");
    }
    assert!(w.yield_core(2));
    assert_eq!(w.cored().joined.running(2), Some(object(&w, fourth)));
    w.advance(6);
    assert!(w.yield_core(2));
    let out = w.model.filled_at(s);
    assert!(out.is_some() && w.model.left_of(s) == Some(0));
    // Core 0 answers and counts what the first thread ran.
    w.advance(1);
    assert!(w.serve(0));
    assert_eq!(w.model.filled_at(s), out);
    w.serve(2);
    assert_eq!(w.retire(1), Some(JoinOutcome::Done));
    assert_eq!(w.model.filled_at(s), out);
    w.settle();
}

/// The other side of C-R-5: no thread object is freed while a core
/// has its registers loaded, a core in a call of its own included.
/// Such a core keeps the registers of a thread that still has a
/// capability; of one that is being destroyed (here by a revoke of
/// the memory it was made from, and by the deletion of its last
/// capability) it lets go when it answers the record that names it,
/// though its own call is not over.
#[test]
fn a_core_in_its_own_call_lets_go_of_the_registers_of_a_thread_that_is_destroyed() {
    // By Delete of its last capability, by Revoke of the memory it
    // was made from, by Revoke of the memory of a CNode that holds
    // its only capability (the thread has a capability until the
    // dying CNode's slot is reached); and by the core's own call.
    for (end, own) in [(0, false), (1, false), (2, false), (0, true)] {
        let (mut w, a, b, c, d) = run_world();
        let free: Vec<SlotRef> = [b, c, d]
            .into_iter()
            .flat_map(|cnode| (0..8).map(move |i| slot(cnode, i)))
            .filter(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
            .collect();
        let (thread, time, memory) = (free[0], free[1], free[2]);
        let (other, table) = (free[3], free[4]);
        for dst in [memory, other] {
            let make = Op::Retype {
                untyped: S::BOOT_UNTYPED_SLOT,
                kind: Kind::Untyped,
                bits: 14,
                dsts: vec![dst],
            };
            assert_eq!(w.apply(&make), Ok(true));
        }
        for (kind, dst) in [(Kind::Thread, thread), (Kind::SchedContext, time)] {
            let make = Op::Retype {
                untyped: memory,
                kind,
                bits: 0,
                dsts: vec![dst],
            };
            assert_eq!(w.apply(&make), Ok(true));
        }
        for op in [
            Op::SetSpace(thread, slot(a, 4)),
            Op::SetRoot(thread, slot(a, 5), 1000),
            Op::BindSched(thread, time),
            Op::Configure(S::sched_control_slot(), time, true),
            Op::Resume(thread),
        ] {
            assert_eq!(w.apply(&op), Ok(true), "{op:?}");
        }
        let id = object(&w, thread);
        let at = Some(w.headers[&id.0].at().raw());
        let thread = if end == 2 {
            let make = Op::Retype {
                untyped: other,
                kind: Kind::CNode,
                bits: 0,
                dsts: vec![table],
            };
            assert_eq!(w.apply(&make), Ok(true));
            let inside = slot(object(&w, table), 0);
            assert_eq!(w.apply(&Op::Move(thread, inside)), Ok(true));
            inside
        } else {
            thread
        };
        // Core 0 ran it and has its registers; then it is in a call
        // of its own that waits for core 2.
        assert!(w.dispatch(0, thread));
        assert!(w.yield_core(0));
        if own {
            // The core's own call destroys it: the registers go
            // before the call waits for anybody.
            let dropped = w.cored().hw.dropped;
            let how = by(&mut w, 0, Op::Delete(thread, 1000));
            assert_eq!(w.kernel.running(0).unwrap().registers, None);
            assert_eq!(w.cored().hw.dropped, dropped + 1);
            if how == JoinOutcome::Waiting {
                w.serve(1);
                w.serve(2);
                assert_eq!(w.retire(0), Some(JoinOutcome::Done));
            } else {
                assert_eq!(how, JoinOutcome::Done);
            }
            assert_eq!(w.model.object_kind(id), None);
            w.settle();
            continue;
        }
        assert!(w.dispatch(2, slot(a, 1)));
        assert_eq!(by(&mut w, 0, Op::Suspend(slot(a, 1))), JoinOutcome::Waiting);
        assert_eq!(w.kernel.running(0).unwrap().registers, at);
        // The thread is destroyed from core 1: the call names it for
        // core 0 and waits.
        let end = match end {
            0 => Op::Delete(thread, 1000),
            1 => Op::Revoke(memory, 1000),
            _ => Op::Revoke(other, 1000),
        };
        assert_eq!(by(&mut w, 1, end), JoinOutcome::Waiting);
        assert_eq!(w.model.object_kind(id), Some(Kind::Thread));
        let dropped = w.cored().hw.dropped;
        assert!(w.serve(0));
        assert!(w.cored().joined.is_waiting(0));
        assert_eq!(w.kernel.running(0).unwrap().registers, None);
        assert_eq!(w.cored().hw.dropped, dropped + 1);
        assert!(w.serve(2));
        assert!(matches!(
            w.retire(1),
            Some(JoinOutcome::Done | JoinOutcome::Preempted)
        ));
        assert_eq!(w.model.object_kind(id), None);
        w.serve(1);
        assert_eq!(w.retire(0), Some(JoinOutcome::Done));
        w.settle();
    }
}

/// A thread that waits with a fault report is started, and its
/// registers are still its owner's (kernel spec §4.3b): while the
/// core it faulted on has them loaded the call is `Busy` and that
/// core is asked; when it has served, they are read and written.
#[test]
fn the_registers_of_a_thread_in_a_faults_wait_come_home_from_the_core_it_faulted_on() {
    let (mut w, a, _, c, _) = run_world();
    let far = (0..8)
        .map(|i| slot(c, i))
        .find(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
        .unwrap();
    let make = Op::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::Endpoint,
        bits: 0,
        dsts: vec![far],
    };
    assert_eq!(w.apply(&make), Ok(true));
    let faulter = slot(a, 0);
    let set = Op::SetFaultEndpoint(faulter, Some(far), 9);
    assert_eq!(w.apply(&set), Ok(true));
    let id = object(&w, faulter);
    let at = Some(w.headers[&id.0].at().raw());
    assert!(w.dispatch(0, faulter));
    assert_eq!(by(&mut w, 0, Op::Faulted), JoinOutcome::Done);
    assert!(matches!(
        w.model.wait_of(id),
        Some(Wait::Calling { fault: true, .. })
    ));
    // It waits and is started; the core it ran on has its registers.
    assert!(w.model.obj_view(id).unwrap().started);
    assert_eq!(w.kernel.running(0).unwrap().registers, at);
    assert!(w.dispatch(1, slot(a, 1)));
    let interrupts = w.cored().hw.interrupts;
    assert_eq!(by(&mut w, 1, Op::ReadRegisters(faulter)), JoinOutcome::Busy);
    assert!(w.kernel.asked(0).unwrap());
    assert!(!w.cored().joined.is_waiting(1));
    assert_eq!(w.cored().hw.interrupts, interrupts + 1);
    let saved = w.cored().hw.saved;
    assert!(w.serve(0));
    assert_eq!(w.cored().hw.saved, saved + 1);
    assert_eq!(w.kernel.running(0).unwrap().registers, None);
    assert_eq!(by(&mut w, 1, Op::ReadRegisters(faulter)), JoinOutcome::Done);
    let mut words = [7u64; 20];
    words[17] = 0b10_0000_0010;
    assert_eq!(
        by(&mut w, 1, Op::WriteRegisters(faulter, words)),
        JoinOutcome::Done
    );
    // It waits still: a write is no answer to its report.
    assert!(matches!(
        w.model.wait_of(id),
        Some(Wait::Calling { fault: true, .. })
    ));
    w.settle();
}

/// A fault report that waits in the queue is received by a handler
/// on its reserve (kernel spec §4.3a beside §6.2b): the faulter's
/// time takes over and the reserve rests, and the answer gives the
/// time back and lets the faulter go on with no answer. Directly
/// and with the receive and the answer as traps and the fault
/// through the kernel's own code for faults.
#[test]
fn a_queued_fault_report_is_received_by_a_handler_on_its_reserve() {
    for traps in [false, true] {
        BY_TRAPS.set(traps);
        let (mut w, a, b, c, d) = run_world();
        if traps {
            trap_page(&mut w, a, d, Some(false));
            w.cored_mut().traps = true;
        }
        let empty = |w: &World, cnode: ObjId| -> Vec<SlotRef> {
            (0..8)
                .map(|i| slot(cnode, i))
                .filter(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
                .collect()
        };
        let (far, near) = (empty(&w, c), empty(&w, b));
        let free = [far[0], far[1], near[near.len() - 1]];
        let through = |s: SlotRef| A {
            via: Some(3),
            index: s.index,
        };
        let kinds = [Kind::Endpoint, Kind::Reply, Kind::SchedContext];
        for (kind, dst) in kinds.into_iter().zip(&free) {
            let make = Op::Retype {
                untyped: S::BOOT_UNTYPED_SLOT,
                kind,
                bits: 0,
                dsts: vec![*dst],
            };
            assert_eq!(w.apply(&make), Ok(true));
        }
        let (ep, reply, spare) = (through(free[0]), through(free[1]), free[2]);
        let (faulter, handler) = (slot(a, 0), slot(a, 1));
        let (f, h) = (object(&w, faulter), object(&w, handler));
        let reserve = object(&w, spare);
        let control = S::sched_control_slot();
        for op in [
            Op::Configure(control, spare, true),
            Op::SetReserve(handler, Some(spare)),
            Op::SetFaultEndpoint(faulter, Some(free[0]), 9),
        ] {
            assert_eq!(w.apply(&op), Ok(true), "{op:?}");
        }
        // The fault is reported and waits: nobody receives.
        assert!(w.dispatch(0, faulter));
        assert_eq!(by(&mut w, 0, Op::Faulted), JoinOutcome::Done);
        assert!(matches!(
            w.model.wait_of(f),
            Some(Wait::Calling { fault: true, .. })
        ));
        let own = w.model.sched_of(f).expect("the faulter's time");
        // The handler loses its time and goes on on its reserve.
        assert_eq!(
            by(&mut w, 2, Op::UnbindSched(slot(a, 3))),
            JoinOutcome::Done
        );
        assert_eq!(w.model.sched_of(h), Some(reserve));
        // Its receive takes the report: the faulter's time takes
        // over, lent, and the reserve rests.
        assert!(w.dispatch(1, handler));
        assert_eq!(
            by(&mut w, 1, Op::RecvUntil(ep, reply, u64::MAX)),
            JoinOutcome::Done
        );
        assert!(matches!(
            w.model.wait_of(f),
            Some(Wait::Answering { fault: true, .. })
        ));
        assert_eq!(w.model.sched_of(h), Some(own));
        assert!(w.model.lent_of(own).is_some());
        assert_eq!(w.model.reserve_of(h), Some(reserve));
        // The answer gives the time back; the faulter goes on with
        // no answer, and the handler is on its reserve again.
        assert_eq!(
            by(&mut w, 1, Op::ReplyRecv(reply, ep, 0, None)),
            JoinOutcome::Done
        );
        w.settle();
        assert_eq!(w.model.wait_of(f), None);
        assert!(w.model.answer(f).is_none() && w.model.can_run(f));
        assert_eq!(w.model.sched_of(f), Some(own));
        assert!(w.model.lent_of(own).is_none());
        assert_eq!(w.model.sched_of(h), Some(reserve));
    }
}

/// The structure behind it (C-L-11): a call that took from a thread
/// on another core and is then refused all the same is the kernel's
/// own fault, and stops the machine instead of leaving that thread
/// to run on untold.
fn refusal_after_a_removal() {
    let (mut w, reply, _, third, _, _) = lent_elsewhere();
    assert!(w.dispatch(2, third));
    let name = w.name(SlotRef {
        cnode: third.cnode,
        index: reply.index,
    });
    let cored = w.cored.as_deref_mut().unwrap();
    let ran = w.kernel.run_with(2, &mut cored.hw, |k, _| {
        k.reply(name, &[], None, None)?;
        Err(columen_core::Stop::Refused(columen_abi::Error::NotReady))
    });
    assert!(
        matches!(
            ran,
            Err(columen_core::Stop::Fault(columen_core::Fault::Corrupt(_)))
        ),
        "a refusal after an answer that stopped a thread elsewhere"
    );
}

/// A server on core 1 that runs on the time of a client it has not
/// answered; the Reply capability, the endpoint, a third thread, the
/// two threads and the lent SchedContext.
#[allow(clippy::type_complexity)]
fn lent_elsewhere() -> (Box<World>, A, A, SlotRef, (ObjId, ObjId), ObjId) {
    let (mut w, a, _, c, d) = run_world();
    if BY_TRAPS.get() {
        trap_page(&mut w, a, d, Some(false));
        w.cored_mut().traps = true;
    }
    let free: Vec<SlotRef> = (0..8)
        .map(|i| slot(c, i))
        .filter(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
        .collect();
    let through = |s: SlotRef| A {
        via: Some(3),
        index: s.index,
    };
    for (kind, dst) in [(Kind::Endpoint, free[0]), (Kind::Reply, free[1])] {
        let make = Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind,
            bits: 0,
            dsts: vec![dst],
        };
        assert_eq!(w.apply(&make), Ok(true));
    }
    let (ep, reply) = (through(free[0]), through(free[1]));
    let (client, server, third) = (slot(a, 0), slot(a, 1), slot(c, 3));
    let (client_id, server_id) = (object(&w, client), object(&w, server));
    // The server waits to receive and has its time taken; the client
    // calls, and the server runs on the client's time on core 1.
    assert!(w.dispatch(1, server));
    assert_eq!(
        by(&mut w, 1, Op::RecvUntil(ep, reply, u64::MAX)),
        JoinOutcome::Done
    );
    assert_eq!(
        by(&mut w, 2, Op::UnbindSched(slot(a, 3))),
        JoinOutcome::Done
    );
    assert!(w.dispatch(0, client));
    assert_eq!(
        by(&mut w, 0, Op::CallUntil(ep, u64::MAX)),
        JoinOutcome::Done
    );
    let lent = w.model.sched_of(server_id).expect("the client's time");
    assert!(w.model.lent_of(lent).is_some());
    assert!(w.dispatch(1, server));
    (w, reply, ep, third, (client_id, server_id), lent)
}

/// A thread whose last capability goes while another core runs it is
/// named in the record of the call and stays, object and memory, until
/// that core has stopped running it and dropped its registers: the
/// core would otherwise save them into memory that is something else
/// by then.
#[test]
fn a_thread_destroyed_while_another_core_runs_it_stays_until_that_core_stops() {
    let (mut w, a, ..) = run_world();
    let t = slot(a, 0);
    let t_obj = object(&w, t);
    let header = w.headers[&t_obj.0].at().raw();
    assert!(w.dispatch(1, t));
    assert_eq!(by(&mut w, 0, Op::Delete(t, 10)), JoinOutcome::Waiting);
    let o = w.model.obj_view(t_obj).unwrap();
    assert!(o.kind == Some(Kind::Thread) && o.caps == 0 && o.held == 1);
    assert_eq!(w.kernel.record_thread(0, 0).unwrap(), header);
    assert_eq!(w.kernel.running(1).unwrap().thread, Some(header));
    // The other core has answered; the one that runs it has not.
    assert!(w.serve(2));
    assert_eq!(w.retire(0), Some(JoinOutcome::Waiting));
    assert!(w.model.obj_view(t_obj).unwrap().kind.is_some());
    // Memory that the thread takes up is not free meanwhile.
    assert!(w.serve(1));
    let run = w.kernel.running(1).unwrap();
    assert_eq!((run.thread, run.registers), (None, None));
    assert_eq!((w.cored().hw.saved, w.cored().hw.dropped), (0, 1));
    assert_eq!(w.retire(0), Some(JoinOutcome::Done));
    assert!(w.model.obj_view(t_obj).unwrap().kind.is_none());
}

/// A thread that is destroyed in steps (its own slot holds the last
/// capability to its root CNode) and becomes part of another
/// destruction has no capability from then on. If a core still has its
/// registers loaded it is named and held; when that record is retired
/// the thread is still part of the destruction, and goes when its turn
/// there comes, not before. (Found by the random run in the model,
/// which released it at the record's retirement: finding C-K5b-1.)
#[test]
fn a_thread_named_while_part_of_a_destruction_goes_when_its_turn_comes() {
    let (mut w, a, b, ..) = run_world();
    let t = slot(a, 0);
    let t_obj = object(&w, t);
    let own = slot(b, 6);
    let make = Op::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::CNode,
        bits: 0,
        dsts: vec![own],
    };
    assert_eq!(w.apply(&make), Ok(true));
    assert_eq!(w.apply(&Op::SetRoot(t, own, 10)), Ok(true));
    assert_eq!(w.apply(&Op::Delete(own, 10)), Ok(true));
    // Core 1 ran it and has its registers still.
    assert!(w.dispatch(1, t));
    assert!(w.yield_core(1));
    // Its destruction begins and stops: the root CNode is to do.
    assert_eq!(by(&mut w, 0, Op::Delete(t, 1)), JoinOutcome::Preempted);
    let o = w.model.obj_view(t_obj).unwrap();
    assert!(o.dying && o.caps == 1 && o.held == 0, "{o:?}");
    // The CNode its capability is in goes, a step at a time.
    let mut held_as_member = false;
    for _ in 0..60 {
        match by(&mut w, 0, Op::Delete(root(2), 1)) {
            JoinOutcome::Done => break,
            JoinOutcome::Preempted => {}
            JoinOutcome::Waiting => {
                let o = w.model.obj_view(t_obj).unwrap();
                let member = o.kind.is_some() && o.caps == 0 && o.dying && o.held == 1;
                let ended = w.settle_one(0);
                if member {
                    // Its record is retired; its turn has not come.
                    let o = w.model.obj_view(t_obj).unwrap();
                    assert!(o.kind.is_some() && o.dying && o.held == 0);
                    assert_eq!(w.kernel.running(1).unwrap().registers, None);
                    held_as_member = true;
                }
                if ended == Ok(true) {
                    break;
                }
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(held_as_member);
    assert!(w.model.obj_view(t_obj).unwrap().kind.is_none());

    // The same in one call each: the thread's turn comes in the call
    // that takes its last capability (first the other destruction's,
    // then its own), and it is named and held there, not released.
    for own_end in [false, true] {
        let (mut w, a, b, ..) = run_world();
        let t = slot(a, 0);
        let t_obj = object(&w, t);
        let own = slot(b, 6);
        let make = Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind: Kind::CNode,
            bits: 0,
            dsts: vec![own],
        };
        assert_eq!(w.apply(&make), Ok(true));
        assert_eq!(w.apply(&Op::SetRoot(t, own, 10)), Ok(true));
        assert_eq!(w.apply(&Op::Delete(own, 10)), Ok(true));
        assert!(w.dispatch(1, t));
        assert!(w.yield_core(1));
        assert_eq!(by(&mut w, 0, Op::Delete(t, 1)), JoinOutcome::Preempted);
        let end = if own_end { t } else { root(2) };
        assert_eq!(by(&mut w, 0, Op::Delete(end, 1000)), JoinOutcome::Waiting);
        let o = w.model.obj_view(t_obj).unwrap();
        assert!(o.kind == Some(Kind::Thread) && o.caps == 0 && o.held == 1);
        assert_eq!(w.kernel.record(0).unwrap().threads, 1);
        assert!(w.kernel.running(1).unwrap().registers.is_some());
        w.settle();
        assert_eq!(w.kernel.running(1).unwrap().registers, None);
        assert!(w.model.obj_view(t_obj).unwrap().kind.is_none(), "{own_end}");
    }
}

/// A thread that waits leaves its core in the call that makes it wait,
/// with no record: nothing has to be told to anyone. Its registers
/// stay loaded where it ran, so when it can run again it starts there,
/// or elsewhere once that core has saved them.
#[test]
fn a_thread_that_waits_leaves_its_core_and_its_registers_stay() {
    let (mut w, a, ..) = run_world();
    let (first, second) = (slot(a, 0), slot(a, 1));
    let (f, s) = (object(&w, first), object(&w, second));
    let at = |index| A { via: None, index };
    assert!(w.dispatch(1, first));
    let recv = Op::Recv(f, at(0), at(1), vec![at(6)], Accept::ANY, 10);
    assert_eq!(by(&mut w, 1, recv), JoinOutcome::Done);
    let run = w.kernel.running(1).unwrap();
    assert!(run.thread.is_none() && run.registers.is_some());
    assert_eq!(w.kernel.record(1).unwrap().entries, 0);
    // A caller on another core meets it, and waits for the answer.
    assert!(w.dispatch(2, second));
    let call = Op::Call(s, at(0), Vec::new(), vec![at(6)], Accept::ANY, 10);
    assert_eq!(by(&mut w, 2, call), JoinOutcome::Done);
    assert!(w.kernel.running(2).unwrap().thread.is_none());
    // The receiver can run again: where its registers are, or
    // elsewhere once they are saved.
    assert!(!w.dispatch(0, first));
    assert!(w.save_registers(1));
    assert!(w.dispatch(0, first));
    let reply = slot(object(&w, slot(a, 5)), 1);
    assert_eq!(
        by(&mut w, 0, Op::Reply(reply, Vec::new())),
        JoinOutcome::Done
    );
    assert!(w.dispatch(2, second));
    assert_eq!((w.cored().hw.saved, w.cored().hw.dropped), (1, 0));
    // A core given another thread saves the registers it has into the
    // thread they are of; nothing is dropped while that thread lives.
    assert!(w.yield_core(2) && w.yield_core(0));
    assert!(w.save_registers(2));
    assert!(w.dispatch(0, second));
    assert_eq!((w.cored().hw.saved, w.cored().hw.dropped), (3, 0));
    assert!(w.dispatch(1, first));
}

/// Review finding C-K5-3: the most one step names is counted. A
/// message that gives away three mapped capabilities takes three
/// mappings away in the one step of the meeting; that is `STEP_MOST`,
/// reached here and never exceeded anywhere (`compare_cores` checks
/// the kernel's count after every step of every world).
#[test]
fn a_message_names_three_mappings_in_one_step_and_no_step_names_more() {
    let (mut w, a, _, c, d) = run_world();
    let (receiver, sender) = (slot(a, 0), slot(a, 1));
    let (r, s) = (object(&w, receiver), object(&w, sender));
    let leaf = object(&w, slot(d, 3));
    let make = Op::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::Frame,
        bits: 0,
        dsts: vec![slot(c, 5), slot(c, 6)],
    };
    assert_eq!(w.apply(&make), Ok(true));
    for frame in [slot(c, 5), slot(c, 6)] {
        let map = Op::Map(frame, slot(a, 4), leaf, Access::Read, None);
        assert_eq!(w.apply(&map), Ok(true));
    }
    let at = |via, index| A { via, index };
    // The receiver waits with three slots to take capabilities in.
    assert!(w.dispatch(1, receiver));
    let into = vec![at(None, 6), at(Some(5), 4), at(Some(5), 5)];
    let recv = Op::Recv(r, at(None, 0), at(None, 1), into, Accept::ANY, 10);
    assert_eq!(by(&mut w, 1, recv), JoinOutcome::Done);
    // Another core holds translations of all three frames.
    for frame in [slot(c, 0), slot(c, 5), slot(c, 6)] {
        assert_eq!(w.touch(2, frame), Some(true));
    }
    assert!(w.dispatch(0, sender));
    let gifts = [0, 5, 6].map(|i| (at(Some(3), i), Give::Move)).to_vec();
    let call = Op::Call(s, at(None, 0), gifts, vec![at(Some(5), 6)], Accept::ANY, 10);
    assert_eq!(by(&mut w, 0, call), JoinOutcome::Waiting);
    assert_eq!(w.kernel.record(0).unwrap().entries, 3);
    assert_eq!(
        w.kernel.most_in_a_step(),
        u64::from(columen_core::STEP_MOST)
    );
    // The caller waits for the answer: it has left its core, and the
    // core waits in the kernel for the other cores all the same.
    assert_eq!(w.kernel.running(0).unwrap().thread, None);
    for frame in [slot(c, 0), slot(c, 5), slot(c, 6)] {
        assert!(w.model.slot_view(frame).unwrap().cap.is_none());
    }
    w.settle();
    assert_eq!(w.touch(2, slot(c, 0)), Some(false));
}

/// A core runs a thread from the top table the address space had when
/// it was given the thread. When that table is taken out, the record
/// names it and the space: the core stops running the thread when it
/// answers, or at its next entry if that comes first, and the table
/// stays until then.
#[test]
fn a_core_stops_a_thread_whose_top_table_was_taken_out() {
    for case in 0..3 {
        let answers_first = case == 0;
        let (mut w, a, b, c, d) = run_world();
        let (t, top, frame) = (slot(a, 0), slot(d, 0), slot(c, 0));
        let top_obj = object(&w, top);
        let fresh = slot(b, 6);
        let make = Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind: Kind::PageTable,
            bits: 0,
            dsts: vec![fresh],
        };
        assert_eq!(w.apply(&make), Ok(true));
        assert!(w.dispatch(1, t));
        assert_eq!(w.touch(1, frame), Some(true));
        assert_eq!(by(&mut w, 0, Op::Delete(top, 10)), JoinOutcome::Waiting);
        assert!(w.kernel.running(1).unwrap().root.is_some());
        if case == 2 {
            // A new top table before the core enters: the space can
            // be run in again, but not from the table this core has.
            let install = Op::MapTable(fresh, slot(a, 4), TableAt::Top);
            // The core that runs the thread was told to stop it by the
            // call that took the table out; this call adds nothing.
            assert_eq!(by(&mut w, 2, install), JoinOutcome::Done);
        }
        if answers_first {
            assert!(w.serve(1));
        } else {
            assert_eq!(by(&mut w, 1, Op::Suspend(slot(a, 1))), JoinOutcome::Fault);
            assert!(w.model.can_run(object(&w, slot(a, 1))));
        }
        let run = w.kernel.running(1).unwrap();
        assert_eq!((run.thread, run.root), (None, None));
        assert!(w.model.obj_view(top_obj).unwrap().kind.is_some());
        w.settle();
        assert!(w.model.obj_view(top_obj).unwrap().kind.is_none());
        if case == 2 {
            // It runs again, from the new table.
            let fresh = w.headers[&object(&w, fresh).0].at().raw();
            assert!(w.dispatch(1, t));
            assert_eq!(w.kernel.running(1).unwrap().root, Some(fresh));
        } else {
            // No top table: nothing runs in the space.
            assert!(!w.dispatch(1, t));
        }
    }
}

/// Review finding C-H-1. The top table of an address space has the
/// kernel's half, and keeps it when it comes out: a core that has not
/// answered yet still walks from it, and its next interrupt must find
/// the kernel there. The half goes when the table goes in somewhere
/// below a top, which it cannot while any core has yet to answer.
/// (After every step of every world the harness also checks that
/// whatever a core has loaded has the kernel's half, entry by entry.)
#[test]
fn a_top_table_keeps_the_kernels_half_until_it_goes_in_elsewhere() {
    let (mut w, a, b, _, d) = run_world();
    let (t, space, top, fresh) = (slot(a, 0), slot(a, 4), slot(d, 0), slot(b, 6));
    let make = Op::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::PageTable,
        bits: 0,
        dsts: vec![fresh],
    };
    assert_eq!(w.apply(&make), Ok(true));
    let top_obj = object(&w, top);
    let h = w.headers[&top_obj.0];
    let half = |w: &World| {
        let kernel = h.has_kernel_half(w.kernel.mem()).unwrap();
        assert_eq!(kernel, w.model.obj_view(top_obj).unwrap().kernel_half);
        kernel
    };
    assert!(half(&w));
    // Emptied, then taken out while core 1 runs a thread from it.
    assert_eq!(w.apply(&Op::Delete(slot(d, 1), 10)), Ok(true));
    assert!(w.dispatch(1, t));
    assert_eq!(by(&mut w, 0, Op::UnmapTable(top)), JoinOutcome::Waiting);
    let loaded = w.kernel.running(1).unwrap().root;
    assert_eq!(loaded, Some(h.at().raw()));
    assert!(half(&w));
    // It goes in nowhere while core 1 has yet to answer.
    let lower = Op::MapTable(top, space, TableAt::Lower);
    assert_eq!(
        by(&mut w, 2, Op::MapTable(fresh, space, TableAt::Top)),
        JoinOutcome::Done
    );
    assert_eq!(by(&mut w, 2, lower.clone()), JoinOutcome::Busy);
    assert!(half(&w));
    w.settle();
    assert_eq!(w.kernel.running(1).unwrap().root, None);
    // Out and answered for, it still has it; in below the new top, not.
    assert!(half(&w));
    assert_eq!(w.apply(&lower), Ok(true));
    assert!(!half(&w));
    for i in 256..512 {
        assert_eq!(h.entry(w.kernel.mem(), i).unwrap(), 0);
    }
    // And as a top table again it gets it again.
    assert_eq!(w.apply(&Op::UnmapTable(top)), Ok(true));
    assert_eq!(w.apply(&Op::UnmapTable(fresh)), Ok(true));
    assert_eq!(w.apply(&Op::MapTable(top, space, TableAt::Top)), Ok(true));
    assert!(half(&w));
}

/// The hardware layer's machine loads a top table only if it has the
/// kernel's half: asked to load one that has not, it loads the
/// kernel's own and gives up (hardware layer design §2, C-H-5). The
/// kernel never asks; this asks in its place.
#[test]
fn the_machine_never_loads_a_table_without_the_kernels_half() {
    let (mut w, _, b, _, d) = run_world();
    let fresh = slot(b, 6);
    let make = Op::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::PageTable,
        bits: 0,
        dsts: vec![fresh],
    };
    assert_eq!(w.apply(&make), Ok(true));
    let never_installed = w.headers[&object(&w, fresh).0];
    let top = w.headers[&object(&w, slot(d, 0)).0];
    let mem = w.kernel.mem();
    assert_eq!(never_installed.has_kernel_half(mem), Ok(false));
    assert_eq!(top.has_kernel_half(mem), Ok(true));
    let mut under = Under::new();
    let m = &mut under.machines[1];
    m.load_root(mem, 1, Some(top));
    assert_eq!(m.broken(), None);
    let did = std::mem::take(&mut m.cpu_mut().did);
    assert_eq!(did.last(), Some(&Did::Root(top.body(mem).unwrap().raw())));
    m.load_root(mem, 1, Some(never_installed));
    assert_eq!(m.broken(), Some(columen_hal::x86_64::Broken::NoKernelHalf));
    assert_eq!(m.cpu().did, [Did::Root(UNDER_KERNEL_ROOT)]);
}

/// A table can leave one address space and become the top table of
/// another. A core that ran in the first and is then given a thread
/// of the second loads the same table again, and must not take it for
/// the same address space: what its predictors learned in the first
/// is thrown away (hardware layer design §3, §10b). The check is the
/// one in `dispatch`; this is the sequence that needs it.
#[test]
fn a_table_that_moves_to_another_address_space_is_not_the_same_place_to_a_core() {
    let (mut w, a, b, _, d) = run_world();
    let (first, second, top) = (slot(a, 0), slot(a, 1), slot(d, 0));
    let other = slot(b, 6);
    let make = Op::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::AddressSpace,
        bits: 0,
        dsts: vec![other],
    };
    assert_eq!(w.apply(&make), Ok(true));
    let barriers = |w: &World| w.cored().hw.under.as_ref().unwrap().barriers[1];
    assert!(w.dispatch(1, first));
    assert_eq!(barriers(&w), 1);
    assert!(w.yield_core(1));
    // Back into the same address space: nothing to throw away.
    assert!(w.dispatch(1, first));
    assert_eq!(barriers(&w), 1);
    assert!(w.yield_core(1));
    // The table is emptied, comes out, and goes in as the top table
    // of the other address space, in which the second thread is put.
    assert_eq!(w.apply(&Op::Delete(slot(d, 1), 10)), Ok(true));
    assert_eq!(w.apply(&Op::UnmapTable(top)), Ok(true));
    assert_eq!(w.apply(&Op::MapTable(top, other, TableAt::Top)), Ok(true));
    assert_eq!(w.apply(&Op::SetSpace(second, other)), Ok(true));
    let table = w.headers[&object(&w, top).0].at().raw();
    assert!(w.dispatch(1, second));
    assert_eq!(w.kernel.running(1).unwrap().root, Some(table));
    assert_eq!(barriers(&w), 2);
}

/// Review finding C-K5a-6. The IOMMU reports by the serial number of a
/// record: that answers the record and the older ones. A newer record,
/// whose commands may not have run, goes on waiting for the IOMMU.
#[test]
fn the_iommus_report_answers_no_record_newer_than_it_names() {
    let (mut w, second, third, fourth) = dma_world_in(Box::new(World::boot_cores(false)));
    let domain = slot(third, 2);
    let leaf = slot(fourth, 3);
    let leaf_obj = object(&w, leaf);
    let frame = slot(second, 5);
    assert_eq!(
        by(
            &mut w,
            0,
            Op::Map(frame, domain, leaf_obj, Access::Read, None)
        ),
        JoinOutcome::Done
    );
    assert!(w.device_touch(frame));
    assert_eq!(by(&mut w, 1, Op::Delete(domain, 10)), JoinOutcome::Waiting);
    assert_eq!(by(&mut w, 0, Op::Delete(leaf, 10)), JoinOutcome::Waiting);
    let (older, newer) = (w.kernel.record(1).unwrap(), w.kernel.record(0).unwrap());
    assert!(older.serial < newer.serial);
    for core in 0..CORES {
        w.serve(core);
    }
    // The older record's commands are done; the newer one's are not.
    assert!(w.iommu_serve_next());
    assert!(w.kernel.record(1).unwrap().waiting >> 63 == 0);
    assert!(w.kernel.record(0).unwrap().waiting >> 63 == 1);
    assert_eq!(w.retire(1), Some(JoinOutcome::Done));
    assert_eq!(w.retire(0), Some(JoinOutcome::Waiting));
    assert!(w.model.obj_view(leaf_obj).unwrap().kind.is_some());
    // The same report again answers nothing.
    assert!(!w.kernel.iommu_answered(older.serial).unwrap());
    // A report of a record the IOMMU was never asked about is a fault
    // and answers nothing, the newer record least of all.
    assert!(w.kernel.iommu_answered(newer.serial + 1).is_err());
    assert!(w.kernel.record(0).unwrap().waiting >> 63 == 1);
    assert!(w.iommu_serve_next());
    assert_eq!(w.retire(0), Some(JoinOutcome::Done));
    assert!(w.model.obj_view(leaf_obj).unwrap().kind.is_none());

    // One report of the newer record answers both.
    let (mut w, second, third, fourth) = dma_world_in(Box::new(World::boot_cores(false)));
    let (domain, leaf, frame) = (slot(third, 2), slot(fourth, 3), slot(second, 5));
    let leaf_obj = object(&w, leaf);
    assert_eq!(
        by(
            &mut w,
            0,
            Op::Map(frame, domain, leaf_obj, Access::Read, None)
        ),
        JoinOutcome::Done
    );
    assert_eq!(by(&mut w, 1, Op::Delete(domain, 10)), JoinOutcome::Waiting);
    assert_eq!(by(&mut w, 0, Op::Delete(leaf, 10)), JoinOutcome::Waiting);
    assert!(w.iommu_serve());
    for core in 0..2 {
        assert!(w.kernel.record(core).unwrap().waiting >> 63 == 0);
    }
}

/// Review finding C-K5a-8. A core that serves a record walks nothing:
/// the entry says what to forget. So a mapping's address space may be
/// destroyed, by another core, between the record's posting and a
/// core's answer to it, and the answer is the same.
#[test]
fn a_space_destroyed_before_a_core_answers_changes_nothing_in_the_answer() {
    let (mut w, second, _) = grant_world_in(Box::new(World::boot_cores(false)));
    let space = root(2);
    let space_obj = object(&w, space);
    let leaf = object(&w, slot(second, 3));
    let frame = slot(second, 5);
    assert_eq!(
        by(&mut w, 0, Op::Map(frame, space, leaf, Access::Read, None)),
        JoinOutcome::Done
    );
    assert_eq!(w.touch(2, frame), Some(true));
    assert_eq!(by(&mut w, 0, Op::Unmap(frame)), JoinOutcome::Waiting);
    assert!(matches!(
        w.kernel.record_entry(0, 0).unwrap(),
        columen_core::Named::Mapping { placed: true, .. }
    ));
    // The space goes before core 2 has answered for the mapping.
    assert_eq!(by(&mut w, 1, Op::Delete(space, 10)), JoinOutcome::Waiting);
    assert_eq!(w.model.obj_view(space_obj).unwrap().caps, 0);
    w.serve(2);
    assert_eq!(w.touch(2, frame), Some(false));
    w.serve(1);
    assert_eq!(w.retire(0), Some(JoinOutcome::Done));
    w.settle();
    assert!(w.model.obj_view(space_obj).unwrap().kind.is_none());
}

/// An address space whose last capability goes while an older record
/// holds it (a table left it) is named again by the call that destroys
/// it: a core that answered the older record may have loaded
/// translations of it since. (Found by the random run in the model,
/// which named a space only when its object went.)
#[test]
fn a_space_destroyed_while_held_is_named_by_its_destroyer() {
    let (mut w, second, _) = grant_world_in(Box::new(World::boot_cores(false)));
    let space = root(2);
    let space_obj = object(&w, space);
    let (lower, leaf) = (slot(second, 1), object(&w, slot(second, 3)));
    let frame = slot(second, 5);
    assert_eq!(
        by(&mut w, 0, Op::Map(frame, space, leaf, Access::Read, None)),
        JoinOutcome::Done
    );
    assert_eq!(w.touch(2, frame), Some(true));
    // A table leaves: the record names the space and holds it.
    assert_eq!(by(&mut w, 0, Op::Delete(lower, 10)), JoinOutcome::Waiting);
    assert_eq!(w.cored().joined.caps().obj_view(space_obj).unwrap().held, 1);
    // The space is destroyed by core 1 while core 0's record holds it.
    assert_eq!(by(&mut w, 1, Op::Delete(space, 10)), JoinOutcome::Waiting);
    assert_eq!(
        w.kernel.record_entry(1, 0).unwrap(),
        columen_core::Named::Space(w.headers[&space_obj.0].at().raw())
    );
    let o = w.model.obj_view(space_obj).unwrap();
    assert!(o.kind.is_some() && o.caps == 0 && o.held == 2);
    w.settle();
    assert!(w.model.obj_view(space_obj).unwrap().kind.is_none());
}

/// A mapping whose table was cut loose long ago, with that removal
/// answered by everyone, is named again when it is removed while the
/// record of its address space's destruction is unanswered: the rule
/// is "told of by a record that counts", and that record tells of
/// every mapping in the space. Nothing can still reach it, so nothing
/// is told to the hardware; the frame is held all the same, as in the
/// model.
#[test]
fn a_mapping_of_a_destroyed_space_is_named_though_its_table_left_before() {
    let (mut w, second, _) = grant_world_in(Box::new(World::boot_cores(false)));
    let space = root(2);
    let (lower, leaf) = (slot(second, 1), object(&w, slot(second, 3)));
    let frame = slot(second, 5);
    assert_eq!(
        by(&mut w, 0, Op::Map(frame, space, leaf, Access::Read, None)),
        JoinOutcome::Done
    );
    assert_eq!(by(&mut w, 0, Op::Delete(lower, 10)), JoinOutcome::Waiting);
    assert_eq!(w.settle_one(0), Ok(true));
    // Stale, and no record about it: removing and mapping it again
    // would leave no trace. Here the space goes first.
    assert_eq!(by(&mut w, 0, Op::Delete(space, 10)), JoinOutcome::Waiting);
    assert_eq!(by(&mut w, 1, Op::Unmap(frame)), JoinOutcome::Waiting);
    assert!(matches!(
        w.kernel.record_entry(1, 0).unwrap(),
        columen_core::Named::Mapping { placed: false, .. }
    ));
    assert_eq!(w.model.obj_view(object(&w, frame)).unwrap().held, 1);
    w.settle();
}

/// A device whose group's path changed since boot is not put behind a
/// domain, in the model and the kernel alike: the kernel asks the
/// machine once, for that group, the call is refused, nothing is told
/// to the IOMMU and the device reaches nothing. With the path as it
/// was the same call goes through (hardware layer design H5-14).
#[test]
fn a_device_whose_path_changed_is_not_put_behind_a_domain() {
    let (mut w, second, third, fourth) = dma_world_in(Box::new(World::boot_cores(false)));
    let (domain, device) = (slot(third, 2), slot(third, 6));
    let leaf_obj = object(&w, slot(fourth, 3));
    let frame = slot(second, 5);
    let map = Op::Map(frame, domain, leaf_obj, Access::Read, None);
    assert_eq!(by(&mut w, 0, map), JoinOutcome::Done);
    assert!(w.device_touch(frame));
    // Attached already: its path changing takes nothing away.
    assert_eq!(by(&mut w, 0, Op::PathMoved(0, true)), JoinOutcome::Done);
    assert!(w.device_touch(frame));
    assert_eq!(
        by(&mut w, 1, Op::Attach(domain, device)),
        JoinOutcome::Refused(Error::AlreadyMapped)
    );
    assert_eq!(
        by(&mut w, 1, Op::Detach(domain, device)),
        JoinOutcome::Waiting
    );
    assert_eq!(w.settle_one(1), Ok(true));
    assert!(!w.device_touch(frame));
    // Not attached again while the path is not as it was.
    let sets = w.cored().hw.device_sets;
    let kernel = w.kernel.clone();
    for core in [0, 2] {
        assert_eq!(
            by(&mut w, core, Op::Attach(domain, device)),
            JoinOutcome::Refused(Error::PathChanged)
        );
    }
    assert_eq!(w.cored().hw.device_sets, sets);
    assert_eq!(w.cored().hw.table[0], None);
    assert!(w.kernel == kernel, "a refusal changes nothing");
    assert!(!w.device_touch(frame));
    // Another group's path is another group's.
    assert_eq!(by(&mut w, 0, Op::PathMoved(1, true)), JoinOutcome::Done);
    assert_eq!(by(&mut w, 0, Op::PathMoved(0, false)), JoinOutcome::Done);
    assert_eq!(
        by(&mut w, 2, Op::Attach(domain, device)),
        JoinOutcome::Waiting
    );
    assert_eq!(w.settle_one(2), Ok(true));
    assert!(w.device_touch(frame));
}

/// A device gets through to a domain only while the IOMMU has it that
/// the device's group stands behind the domain. The calls that change
/// that return when the IOMMU has taken the change in, and until then
/// the IOMMU may go by what it read before: a device taken away still
/// gets through, in the model and on the hardware alike.
#[test]
fn a_device_gets_through_while_the_iommu_has_its_group_behind_the_domain() {
    let (mut w, second, third, fourth) = dma_world_in(Box::new(World::boot_cores(false)));
    let (domain, device) = (slot(third, 2), slot(third, 6));
    let leaf_obj = object(&w, slot(fourth, 3));
    let frame = slot(second, 5);
    let map = Op::Map(frame, domain, leaf_obj, Access::Read, None);
    assert_eq!(by(&mut w, 0, map), JoinOutcome::Done);
    assert!(w.device_touch(frame));
    let sets = w.cored().hw.device_sets;

    // What is refused changes nothing and tells the IOMMU nothing.
    let control = S::iommu_control_slot();
    for (op, error) in [
        (Op::Attach(domain, device), Error::AlreadyMapped),
        (
            Op::IssueDevice(control, 0, slot(fourth, 6)),
            Error::AlreadyMapped,
        ),
        (
            Op::IssueDevice(control, GROUPS as u16, slot(fourth, 6)),
            Error::BadArgument,
        ),
        (Op::IssueDevice(control, 1, device), Error::OccupiedSlot),
        (
            Op::IssueDevice(domain, 1, slot(fourth, 6)),
            Error::WrongKind,
        ),
        (Op::Attach(device, domain), Error::WrongKind),
        (Op::Detach(domain, frame), Error::WrongKind),
    ] {
        assert_eq!(by(&mut w, 2, op), JoinOutcome::Refused(error));
    }
    assert_eq!(w.cored().hw.device_sets, sets);

    // Taken away: the call waits for the IOMMU and for nobody else's
    // sake, and the device gets through until the IOMMU has answered.
    assert_eq!(
        by(&mut w, 1, Op::Detach(domain, device)),
        JoinOutcome::Waiting
    );
    assert_eq!(w.cored().hw.device_sets, sets + 1);
    assert_eq!(w.cored().hw.table[0], None);
    assert!(w.kernel.record(1).unwrap().waiting >> 63 == 1);
    for core in 0..CORES {
        w.serve(core);
    }
    assert_eq!(w.retire(1), Some(JoinOutcome::Waiting));
    assert!(w.device_touch(frame));
    assert_eq!(w.cached_touch(None, frame), Some(true));
    assert!(w.iommu_serve());
    assert_eq!(w.retire(1), Some(JoinOutcome::Done));
    assert!(!w.device_touch(frame));
    assert_eq!(w.cached_touch(None, frame), Some(false));
    assert_eq!(
        by(&mut w, 0, Op::Detach(domain, device)),
        JoinOutcome::Refused(Error::NotMapped)
    );

    // Attached again: the same wait, and then it gets through. The
    // mapping was there all along.
    assert_eq!(
        by(&mut w, 2, Op::Attach(domain, device)),
        JoinOutcome::Waiting
    );
    let domain_at = w.headers[&object(&w, domain).0].at().raw();
    assert_eq!(w.cored().hw.table[0].map(|e| e.0), Some(domain_at));
    assert_eq!(w.settle_one(2), Ok(true));
    assert!(w.device_touch(frame));

    // The device's last capability goes: the same as taking it away,
    // and the group can be issued again, attached to nothing.
    assert_eq!(by(&mut w, 0, Op::Delete(device, 10)), JoinOutcome::Waiting);
    assert_eq!(w.cored().hw.table[0], None);
    assert!(w.device_touch(frame));
    assert_eq!(w.settle_one(0), Ok(true));
    assert!(!w.device_touch(frame));
    assert_eq!(
        by(&mut w, 1, Op::IssueDevice(control, 0, device)),
        JoinOutcome::Done
    );
    assert!(!w.device_touch(frame));
    assert_eq!(
        by(&mut w, 1, Op::Attach(domain, device)),
        JoinOutcome::Waiting
    );
    assert_eq!(w.settle_one(1), Ok(true));
    assert!(w.device_touch(frame));

    // The domain's top table goes under the device: the IOMMU is told
    // that the group is blocked, since what it read of the group leads
    // to that table; and told again when a top table goes in, by a
    // call that waits for it though it takes nothing away.
    let top = slot(fourth, 0);
    let table = |top| Op::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::PageTable,
        bits: 0,
        dsts: vec![top],
    };
    let sets = w.cored().hw.device_sets;
    assert_eq!(by(&mut w, 1, Op::Delete(top, 10)), JoinOutcome::Waiting);
    assert_eq!(w.cored().hw.device_sets, sets + 1);
    assert_eq!(w.cored().hw.table[0], None);
    assert_eq!(w.settle_one(1), Ok(true));
    assert!(!w.device_touch(frame));
    assert_eq!(by(&mut w, 0, table(top)), JoinOutcome::Done);
    assert_eq!(
        by(&mut w, 0, Op::MapTable(top, domain, TableAt::Top)),
        JoinOutcome::Waiting
    );
    let top_at = w.headers[&object(&w, top).0].at().raw();
    assert_eq!(w.cored().hw.table[0], Some((domain_at, top_at)));
    assert_eq!(w.settle_one(0), Ok(true));
    // In a domain with no device attached the same calls tell the
    // IOMMU nothing about any group.
    assert_eq!(
        by(&mut w, 2, Op::Detach(domain, device)),
        JoinOutcome::Waiting
    );
    assert_eq!(w.settle_one(2), Ok(true));
    let sets = w.cored().hw.device_sets;
    assert_eq!(by(&mut w, 1, Op::Delete(top, 10)), JoinOutcome::Waiting);
    assert_eq!(w.settle_one(1), Ok(true));
    assert_eq!(by(&mut w, 0, table(top)), JoinOutcome::Done);
    assert_eq!(
        by(&mut w, 0, Op::MapTable(top, domain, TableAt::Top)),
        JoinOutcome::Done
    );
    assert_eq!(w.cored().hw.device_sets, sets);
    assert_eq!(
        by(&mut w, 2, Op::Attach(domain, device)),
        JoinOutcome::Waiting
    );
    assert_eq!(w.settle_one(2), Ok(true));
    let top_at = w.headers[&object(&w, top).0].at().raw();
    assert_eq!(w.cored().hw.table[0], Some((domain_at, top_at)));

    // The domain's last capability goes: its device is blocked, the
    // IOMMU is told so before it is told to forget the domain, and
    // the device object stays, to stand behind another domain.
    assert_eq!(by(&mut w, 2, Op::Delete(domain, 10)), JoinOutcome::Waiting);
    assert_eq!(w.cored().hw.table[0], None);
    let pending = &w.cored().hw.pending;
    let entry = pending
        .iter()
        .position(|c| matches!(c, DeviceCommand::Entry(0)))
        .unwrap();
    let forgot = pending
        .iter()
        .position(|c| matches!(c, DeviceCommand::Domain(d, _) if *d == domain_at))
        .unwrap();
    assert!(entry < forgot, "{pending:?}");
    assert_eq!(w.settle_one(2), Ok(true));
    assert_eq!(w.model.attached_to(object(&w, device)), None);
    assert_eq!(w.cored().hw.entries, [None; GROUPS]);
}

/// The last capability to an attached device goes: that is a detach,
/// and until the IOMMU has answered it the group is not issued again,
/// since the IOMMU may still let the group through to where the last
/// device stood (review finding C-H5-10). Another group is not in its
/// way, and a caller with no right to issue learns nothing of it.
#[test]
fn a_group_is_issued_again_only_when_the_iommu_has_answered() {
    let (mut w, second, third, fourth) = dma_world_in(Box::new(World::boot_cores(false)));
    let (domain, device) = (slot(third, 2), slot(third, 6));
    let leaf_obj = object(&w, slot(fourth, 3));
    let frame = slot(second, 5);
    let map = Op::Map(frame, domain, leaf_obj, Access::Read, None);
    assert_eq!(by(&mut w, 0, map), JoinOutcome::Done);
    assert!(w.device_touch(frame));
    let control = S::iommu_control_slot();
    let again = Op::IssueDevice(control, 0, device);

    assert_eq!(by(&mut w, 1, Op::Delete(device, 10)), JoinOutcome::Waiting);
    assert_eq!(w.cored().hw.table[0], None);
    assert_eq!(by(&mut w, 2, again.clone()), JoinOutcome::Busy);
    assert_eq!(
        by(&mut w, 2, Op::IssueDevice(domain, 0, device)),
        JoinOutcome::Refused(Error::WrongKind)
    );
    assert_eq!(
        by(&mut w, 2, Op::IssueDevice(control, 1, slot(fourth, 6))),
        JoinOutcome::Done
    );
    for core in 0..CORES {
        w.serve(core);
    }
    assert_eq!(w.retire(1), Some(JoinOutcome::Waiting));
    // Every core has answered and the IOMMU has not: the group still
    // gets through, and is still not issued.
    assert!(w.device_touch(frame));
    assert_eq!(by(&mut w, 2, again.clone()), JoinOutcome::Busy);
    assert!(w.iommu_serve());
    assert_eq!(w.retire(1), Some(JoinOutcome::Done));
    assert!(!w.device_touch(frame));
    assert_eq!(by(&mut w, 2, again), JoinOutcome::Done);
    assert_eq!(
        by(&mut w, 2, Op::Attach(domain, device)),
        JoinOutcome::Waiting
    );
    assert_eq!(w.settle_one(2), Ok(true));
    assert!(w.device_touch(frame));
    assert_eq!(*w.cored().seen.busy.get("IssueDevice").unwrap(), 2);
}

/// A unit that is told to read a group's entry again keeps what it
/// held under the group's number: only "forget this number" drops it.
/// The harness tells the two apart (review finding C-H5-17): with the
/// second left out, a device taken from its domain still reaches the
/// domain's page by what the IOMMU held, and the comparison with the
/// model says so.
#[test]
fn an_entry_read_again_is_not_a_forget_and_the_harness_tells_them_apart() {
    let run = |plant: bool| {
        let (mut w, second, third, fourth) = dma_world_in(Box::new(World::boot_cores(false)));
        let (domain, device) = (slot(third, 2), slot(third, 6));
        let leaf_obj = object(&w, slot(fourth, 3));
        let frame = slot(second, 5);
        let map = Op::Map(frame, domain, leaf_obj, Access::Read, None);
        assert_eq!(by(&mut w, 0, map), JoinOutcome::Done);
        assert!(w.device_touch(frame));
        assert_eq!(w.cored().hw.iotlb.iter().flatten().count(), 1);
        assert!(w.cored().hw.iotlb.iter().flatten().all(|h| h.numbers == 1));
        w.cored.as_deref_mut().unwrap().hw.plant_number_kept = plant;
        assert_eq!(
            by(&mut w, 1, Op::Detach(domain, device)),
            JoinOutcome::Waiting
        );
        let pending = w.cored().hw.pending.clone();
        let numbered = pending
            .iter()
            .any(|c| matches!(c, DeviceCommand::Number(0)));
        assert_eq!(numbered, !plant, "{pending:?}");
        // The domain is left with no device: the forget that names it
        // names no number, and by itself drops nothing a unit holds.
        assert!(pending
            .iter()
            .all(|c| !matches!(c, DeviceCommand::Domain(_, n) | DeviceCommand::Pages(_, _, _, n) if *n != 0)));
        for core in 0..CORES {
            w.serve(core);
        }
        assert!(w.iommu_serve());
        assert_eq!(w.retire(1), Some(JoinOutcome::Done));
        assert_eq!(w.cored().hw.iotlb, [None; 2]);
        assert!(!w.device_touch(frame));
    };
    run(false);
    let planted = std::panic::catch_unwind(|| run(true));
    assert!(
        planted.is_err(),
        "a number that is not forgotten went unseen"
    );
}

/// A device is taken from its domain on one core, and before the
/// IOMMU has answered the domain and its top table are deleted on
/// others. What the IOMMU remembers of the group's entry still leads
/// to both, so both stay until it has answered.
#[test]
fn a_domain_deleted_after_its_device_left_stays_until_the_iommu_has_answered() {
    let (mut w, second, third, fourth) = dma_world_in(Box::new(World::boot_cores(false)));
    let (domain, device) = (slot(third, 2), slot(third, 6));
    let leaf_obj = object(&w, slot(fourth, 3));
    let (frame, top) = (slot(second, 5), slot(fourth, 0));
    let map = Op::Map(frame, domain, leaf_obj, Access::Read, None);
    assert_eq!(by(&mut w, 0, map), JoinOutcome::Done);
    assert!(w.device_touch(frame));
    let (domain_obj, top_obj) = (object(&w, domain), object(&w, top));
    let domain_at = w.headers[&domain_obj.0].at().raw();
    let top_at = w.headers[&top_obj.0].at().raw();
    assert_eq!(w.cored().hw.entries[0], Some((domain_at, top_at)));

    assert_eq!(
        by(&mut w, 1, Op::Detach(domain, device)),
        JoinOutcome::Waiting
    );
    assert_eq!(by(&mut w, 2, Op::Delete(domain, 10)), JoinOutcome::Waiting);
    // The table went out with the domain, by the domain's record.
    assert_eq!(by(&mut w, 0, Op::Delete(top, 10)), JoinOutcome::Done);
    // The IOMMU has not been asked to forget the entry it read.
    assert_eq!(w.cored().hw.entries[0], Some((domain_at, top_at)));
    for id in [domain_obj, top_obj] {
        let o = w.model.obj_view(id).unwrap();
        assert!(o.kind.is_some() && o.caps == 0 && o.held > 0, "{o:?}");
        let h = w.headers[&id.0];
        assert!(h.holds(w.kernel.mem()).unwrap() > 0);
    }
    assert!(w.cored().seen.entry_kept > 0);
    for core in 0..CORES {
        w.serve(core);
    }
    // The cores have answered; the IOMMU has not, and both stay.
    for core in [1, 2] {
        assert_eq!(w.retire(core), Some(JoinOutcome::Waiting));
    }
    for id in [domain_obj, top_obj] {
        assert!(w.model.obj_view(id).unwrap().kind.is_some());
    }
    assert!(w.iommu_serve());
    for core in [1, 2] {
        assert_eq!(w.retire(core), Some(JoinOutcome::Done));
    }
    assert_eq!(w.cored().hw.entries, [None; GROUPS]);
    for id in [domain_obj, top_obj] {
        assert!(w.model.obj_view(id).unwrap().kind.is_none());
    }
}

/// Whoever issues a device keeps the capability it was issued and
/// hands a copy to the driver: the copy is taken back by a revoke, and
/// the device from its domain by deleting what was kept, with no
/// capability to the driver's domain (review finding C-H5-13).
#[test]
fn a_device_handed_to_a_driver_is_taken_back_by_whoever_issued_it() {
    let (mut w, _, third, fourth) = dma_world();
    let (domain, device) = (slot(third, 2), slot(third, 6));
    let control = S::iommu_control_slot();
    let (kept, handed) = (slot(fourth, 6), device);
    assert_eq!(w.apply(&Op::Detach(domain, device)), Ok(true));
    assert_eq!(w.apply(&Op::Delete(device, 10)), Ok(true));
    assert_eq!(w.apply(&Op::IssueDevice(control, 0, kept)), Ok(true));
    assert_eq!(w.apply(&Op::Copy(kept, handed, Rights::ALL)), Ok(true));
    assert_eq!(w.apply(&Op::Attach(domain, handed)), Ok(true));
    let v = object(&w, kept);
    // The copy goes; the device stands where the driver put it.
    assert_eq!(w.apply(&Op::Revoke(kept, 10)), Ok(true));
    assert!(w.model.slot_view(handed).unwrap().cap.is_none());
    assert_eq!(w.model.attached_to(v), Some(object(&w, domain)));
    // What was kept goes, and with it the attachment.
    assert_eq!(w.apply(&Op::Delete(kept, 10)), Ok(true));
    assert_eq!(w.model.devices_of(object(&w, domain)), Some(0));
    assert_eq!(w.apply(&Op::IssueDevice(control, 0, kept)), Ok(true));
}

/// With one core and no record kept, the same calls change the same
/// things and wait for nothing.
#[test]
fn devices_are_issued_attached_and_taken_away_alike_in_both() {
    let (mut w, _, third, fourth) = dma_world();
    let (domain, device) = (slot(third, 2), slot(third, 6));
    let control = S::iommu_control_slot();
    let other = slot(fourth, 6);
    assert_eq!(w.apply(&Op::Attach(domain, device)), Err("AlreadyMapped"));
    assert_eq!(
        w.apply(&Op::IssueDevice(control, 0, other)),
        Err("AlreadyMapped")
    );
    assert_eq!(w.apply(&Op::IssueDevice(control, 1, other)), Ok(true));
    assert_eq!(
        w.apply(&Op::IssueDevice(control, 2, other)),
        Err("BadArgument")
    );
    assert_eq!(w.apply(&Op::Detach(domain, other)), Err("NotMapped"));
    assert_eq!(w.apply(&Op::Attach(domain, other)), Ok(true));
    assert_eq!(w.model.devices_of(object(&w, domain)), Some(2));
    // A copy without the write right attaches and detaches nothing.
    assert_eq!(w.apply(&Op::Detach(domain, device)), Ok(true));
    assert_eq!(w.apply(&Op::Delete(device, 10)), Ok(true));
    assert_eq!(w.apply(&Op::Copy(other, device, Rights::READ)), Ok(true));
    assert_eq!(w.apply(&Op::Detach(domain, device)), Err("NoRights"));
    assert_eq!(w.apply(&Op::Attach(domain, device)), Err("NoRights"));
    // The domain goes, and its device is attached to nothing; the
    // device goes when both capabilities have, and comes again.
    assert_eq!(w.apply(&Op::Delete(domain, 10)), Ok(true));
    assert_eq!(w.model.attached_to(object(&w, other)), None);
    assert_eq!(w.apply(&Op::Delete(other, 10)), Ok(true));
    assert_eq!(
        w.apply(&Op::IssueDevice(control, 1, other)),
        Err("AlreadyMapped")
    );
    assert_eq!(w.apply(&Op::Delete(device, 10)), Ok(true));
    assert_eq!(w.apply(&Op::IssueDevice(control, 1, other)), Ok(true));
    assert!(w.seen.devices_again > 0);
}

/// A world with cores in which the interrupts of the first group's
/// device reach a notification: two CNodes in the root CNode's free
/// slots; in the first the group's Device capability, a DMA domain
/// the device is attached to, a notification, and a handler for the
/// first entry of the group's table on core 1 that signals it.
fn irq_world() -> (Box<World>, ObjId, ObjId) {
    let mut w = Box::new(World::boot_handlers());
    let make = |w: &mut World, kind, dsts: Vec<SlotRef>| {
        w.apply(&Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind,
            bits: 0,
            dsts,
        })
        .unwrap();
    };
    make(&mut w, Kind::CNode, vec![root(3), root(4)]);
    let (first, second) = (object(&w, root(3)), object(&w, root(4)));
    let (device, bell, handler, domain) = (
        slot(first, 0),
        slot(first, 1),
        slot(first, 2),
        slot(first, 3),
    );
    w.apply(&Op::IssueDevice(S::iommu_control_slot(), 0, device))
        .unwrap();
    make(&mut w, Kind::Notification, vec![bell]);
    w.apply(&Op::MakeDomain(
        S::BOOT_UNTYPED_SLOT,
        S::iommu_control_slot(),
        domain,
    ))
    .unwrap();
    w.apply(&Op::Attach(domain, device)).unwrap();
    let control = w.model.irq_control_slot().unwrap();
    w.apply(&Op::IssueHandler {
        control,
        untyped: S::BOOT_UNTYPED_SLOT,
        device,
        span: (0, 1),
        core: 1,
        dst: handler,
    })
    .unwrap();
    w.apply(&Op::SetNotification(handler, bell)).unwrap();
    (w, first, second)
}

/// A call about interrupt handlers, or one that takes from a handler
/// what it holds.
fn irq_op(w: &World, rng: &mut Rng) -> Op {
    let handler = slot_of(w, rng, Kind::IrqHandler);
    match rng.below(22) {
        0..=5 => Op::IssueHandler {
            control: if rng.chance(90) {
                slot_of(w, rng, Kind::IrqControl)
            } else {
                full_slot(w, rng)
            },
            untyped: untyped_slot(w, rng),
            device: slot_of(w, rng, Kind::Device),
            span: (
                [0, 0, 1, 2, 4, 8, 3, 32, 60, 62][rng.below(10)],
                [1, 1, 1, 2, 2, 4, 3, 32, 64][rng.below(9)],
            ),
            core: rng.below(CORES + 1) as u8,
            dst: empty_slot(w, rng),
        },
        6..=8 => Op::SetNotification(handler, slot_of(w, rng, Kind::Notification)),
        9..=12 => Op::Ack(handler),
        13 => Op::Revoke(slot_of(w, rng, Kind::Device), any_budget(rng)),
        14 => Op::Revoke(slot_of(w, rng, Kind::Notification), any_budget(rng)),
        15 => Op::Delete(handler, any_budget(rng)),
        16 => Op::Delete(slot_of(w, rng, Kind::Device), any_budget(rng)),
        17 => Op::Retype {
            untyped: untyped_slot(w, rng),
            kind: Kind::Notification,
            bits: 0,
            dsts: vec![empty_slot(w, rng)],
        },
        18 => {
            let kind = [Kind::Device, Kind::IrqHandler, Kind::Notification][rng.below(3)];
            Op::Copy(slot_of(w, rng, kind), empty_slot(w, rng), any_rights(rng))
        }
        19 => Op::Detach(
            slot_of(w, rng, Kind::DmaDomain),
            slot_of(w, rng, Kind::Device),
        ),
        20 => Op::Attach(
            slot_of(w, rng, Kind::DmaDomain),
            slot_of(w, rng, Kind::Device),
        ),
        _ => Op::IssueDevice(
            slot_of(w, rng, Kind::IommuControl),
            rng.below(GROUPS) as u16,
            empty_slot(w, rng),
        ),
    }
}

/// One step of a world with interrupt handlers: a call about them, a
/// device's interrupt, one sent by what the IOMMU remembers, an
/// arrival, or any other step of a world with cores.
fn irq_step(w: &mut World, rng: &mut Rng) {
    let core = rng.below(CORES);
    match rng.below(100) {
        0..=24 => {
            if w.cored().joined.is_waiting(core) {
                w.retire(core);
                return;
            }
            let op = irq_op(w, rng);
            let stormed = match op {
                Op::Ack(h) => w
                    .model
                    .slot_view(h)
                    .ok()
                    .and_then(|v| v.cap)
                    .and_then(|c| w.model.irq_state(c.obj))
                    .is_some_and(|(_, _, stormed)| stormed),
                _ => false,
            };
            let bound = |w: &World| {
                (0..OBJS as u16)
                    .filter(|id| w.model.irq_of(ObjId(*id)).is_some())
                    .count() as u64
            };
            let before = bound(w);
            let outcome = w.call_on(core, &op);
            let after = bound(w);
            let seen = &mut w.cored_mut().seen;
            if matches!(outcome, Some(JoinOutcome::Done)) {
                seen.acks_after_storm += u64::from(stormed);
            }
            seen.handlers_made += after.saturating_sub(before);
            seen.handlers_unbound += before.saturating_sub(after);
        }
        25..=44 => {
            let bound: Vec<(u16, u8, u8)> = (0..OBJS as u16)
                .filter_map(|id| w.model.irq_of(ObjId(id)))
                .map(|i| (i.group, i.index, i.count))
                .collect();
            let (group, index) = match rng.pick(&bound) {
                Some((g, i, n)) if rng.chance(85) => (g, i + rng.below(usize::from(n)) as u8),
                _ => (rng.below(GROUPS) as u16, rng.below(64) as u8),
            };
            w.fire(group, index);
        }
        45..=54 => {
            let mut read: Vec<(u16, u8)> = w.cored().hw.irq_read.keys().copied().collect();
            read.sort_unstable();
            if let Some((group, index)) = rng.pick(&read) {
                w.cached_fire(group, index);
            }
        }
        55..=74 => {
            let flying: Vec<(usize, u8)> = (0..CORES)
                .flat_map(|c| (0..VECTORS).map(move |v| (c, v)))
                .filter(|(c, v)| w.cored().hw.flying[*c] >> v & 1 == 1)
                .collect();
            match rng.pick(&flying) {
                Some((c, v)) if rng.chance(85) => w.arrive(c, v),
                _ => w.arrive(core, rng.below(usize::from(VECTORS)) as u8),
            };
        }
        _ => core_step(w, rng),
    }
}

/// Interrupts in the random run: handlers are made, given their
/// notifications, acknowledged and unbound, by calls of three cores;
/// devices raise interrupts that the IOMMU sends by its tables or by
/// what it remembers of them; they arrive, signal, are counted, and
/// switch a handler's entries off. The handlers, the cores' vectors,
/// the tables and every answer are the model's at each step.
#[test]
fn interrupts_reach_their_handlers_alike_in_both() {
    const PER_WORLD: u64 = 300;
    let worlds = steps() / 8 / PER_WORLD;
    let mut total = CoreSeen::default();
    let mut sets = 0;
    let only: Option<u64> = std::env::var("COLUMEN_WORLD")
        .ok()
        .and_then(|s| s.parse().ok());
    for seed in (1..=worlds).filter(|s| only.is_none_or(|o| o == *s)) {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        if std::env::var_os("COLUMEN_SHOW_CALLS").is_some() {
            eprintln!("world {seed}");
        }
        let mut w = irq_world().0;
        w.cored_mut().serve_first = seed % 2 == 0;
        for _ in 0..PER_WORLD {
            if w.cnodes().is_empty() {
                break;
            }
            irq_step(&mut w, &mut rng);
        }
        w.settle();
        let c = w.cored();
        let s = &c.seen;
        total.fired += s.fired;
        total.fire_refused += s.fire_refused;
        total.fired_stale += s.fired_stale;
        total.arrived_nobodys += s.arrived_nobodys;
        total.arrived_unbound += s.arrived_unbound;
        total.arrived_counted += s.arrived_counted;
        total.arrived_stormed += s.arrived_stormed;
        total.arrived_delivered += s.arrived_delivered;
        total.handlers_made += s.handlers_made;
        total.handlers_unbound += s.handlers_unbound;
        total.acks_after_storm += s.acks_after_storm;
        total.waited += s.waited;
        total.retired += s.retired;
        for (name, n) in &s.busy {
            *total.busy.entry(name).or_default() += n;
        }
        sets += c.hw.irq_sets;
    }
    println!("{total:?} table writes {sets}");
    if only.is_none() {
        assert!(total.fired > worlds && total.fire_refused > 0 && total.fired_stale > 0);
        assert!(total.arrived_delivered > worlds && total.arrived_counted > 0);
        assert!(total.arrived_stormed > 0 && total.acks_after_storm > 0);
        assert!(total.arrived_nobodys > 0 && total.arrived_unbound > 0);
        assert!(total.handlers_made > 0 && total.handlers_unbound > 0);
        assert!(
            total.busy.get("IssueHandler").copied().unwrap_or(0) > 0,
            "{:?}",
            total.busy
        );
        assert!(sets > 0);
    }
}

/// A handler that loses its device's capability is bound to nothing
/// at once, and the machine goes on by what it remembers until each
/// party has answered: the IOMMU still sends by the entry it read,
/// the handler's core takes that for nobody's, and neither the entry
/// nor the vector is another handler's until the record is retired.
#[test]
fn an_unbound_handler_keeps_its_entry_and_its_vector_until_all_have_answered() {
    let (mut w, first, second) = irq_world();
    let (device, bell, handler) = (slot(first, 0), slot(first, 1), slot(first, 2));
    let control = w.model.irq_control_slot().unwrap();
    let bell_object = object(&w, bell);
    assert!(w.fire(0, 0));
    assert!(w.arrive(1, 0));
    assert_eq!(w.model.bits_of(bell_object), 1);
    assert_eq!(w.cored().seen.arrived_delivered, 1);
    // Whoever issued the Device capability takes back what was made
    // from it: the handler's copy.
    assert_eq!(by(&mut w, 0, Op::Revoke(device, 100)), JoinOutcome::Waiting);
    let h = object(&w, handler);
    assert_eq!(w.model.irq_of(h), None);
    assert!(!w.fire(0, 0));
    assert!(w.cached_fire(0, 0));
    assert!(w.arrive(1, 0));
    assert_eq!(w.cored().seen.arrived_unbound, 1);
    let again = |dst| Op::IssueHandler {
        control,
        untyped: S::BOOT_UNTYPED_SLOT,
        device,
        span: (0, 1),
        core: 1,
        dst,
    };
    assert_eq!(by(&mut w, 2, again(slot(second, 0))), JoinOutcome::Busy);
    // Another entry of the same group, and another group's on the
    // same vector, wait as well; another core's vector does not help
    // the first.
    let elsewhere = Op::IssueHandler {
        control,
        untyped: S::BOOT_UNTYPED_SLOT,
        device,
        span: (8, 1),
        core: 2,
        dst: slot(second, 0),
    };
    assert_eq!(by(&mut w, 2, elsewhere), JoinOutcome::Busy);
    // Another group's handler takes the core's other vector, and the
    // next would get the one the unbound handler had: not before the
    // record is retired, though the core has answered by then and
    // names nothing at the vector, because the IOMMU may still send
    // the first group's interrupt there.
    let other = slot(second, 1);
    let issue = Op::IssueDevice(S::iommu_control_slot(), 1, other);
    assert_eq!(by(&mut w, 2, issue), JoinOutcome::Done);
    let others = |index, dst| Op::IssueHandler {
        control,
        untyped: S::BOOT_UNTYPED_SLOT,
        device: other,
        span: (index, 1),
        core: 1,
        dst,
    };
    assert_eq!(by(&mut w, 2, others(0, slot(second, 2))), JoinOutcome::Done);
    assert_eq!(by(&mut w, 2, others(1, slot(second, 3))), JoinOutcome::Busy);
    assert!(w.serve(1));
    assert!(w.serve(2));
    assert_eq!(by(&mut w, 2, others(1, slot(second, 3))), JoinOutcome::Busy);
    assert_eq!(by(&mut w, 2, again(slot(second, 0))), JoinOutcome::Busy);
    assert!(w.iommu_serve());
    assert!(!w.cached_fire(0, 0));
    assert_eq!(by(&mut w, 2, again(slot(second, 0))), JoinOutcome::Busy);
    assert_eq!(by(&mut w, 2, others(1, slot(second, 3))), JoinOutcome::Busy);
    assert_eq!(w.retire(0), Some(JoinOutcome::Done));
    assert_eq!(by(&mut w, 2, again(slot(second, 0))), JoinOutcome::Done);
    assert_eq!(
        by(&mut w, 2, others(1, slot(second, 3))),
        JoinOutcome::Refused(Error::NoVector)
    );
    // The handler that was unbound stays so, whatever is asked of it.
    assert_eq!(
        by(&mut w, 2, Op::Ack(handler)),
        JoinOutcome::Refused(Error::NotMapped)
    );
    assert_eq!(
        by(&mut w, 2, Op::SetNotification(handler, bell)),
        JoinOutcome::Refused(Error::NotMapped)
    );
}

/// What arrives before `Ack` is counted, and at the limit the
/// handler's entries are switched off: the table refuses, what the
/// IOMMU had read still comes and counts no further, and `Ack` puts
/// the entries back.
#[test]
fn unanswered_arrivals_switch_a_handlers_entries_off_until_ack() {
    let (mut w, first, _) = irq_world();
    let (bell, handler) = (slot(first, 1), slot(first, 2));
    let (h, bell_object) = (object(&w, handler), object(&w, bell));
    for n in 0..=columen_core::MOST_UNANSWERED {
        assert!(w.fire(0, 0), "interrupt {n}");
        assert!(w.arrive(1, 0));
    }
    assert_eq!(
        w.model.irq_state(h),
        Some((true, columen_core::MOST_UNANSWERED, true))
    );
    assert_eq!(w.model.bits_of(bell_object), 1);
    let seen = &w.cored().seen;
    assert_eq!(
        (
            seen.arrived_delivered,
            seen.arrived_counted,
            seen.arrived_stormed
        ),
        (1, u64::from(columen_core::MOST_UNANSWERED) - 1, 1)
    );
    assert!(!w.fire(0, 0));
    assert!(w.cached_fire(0, 0));
    assert!(w.arrive(1, 0));
    assert_eq!(
        w.model.irq_state(h),
        Some((true, columen_core::MOST_UNANSWERED, true))
    );
    // The IOMMU forgets when it comes to it; nothing waits for that.
    assert!(!w.iommu_serve());
    assert!(!w.cached_fire(0, 0));
    assert_eq!(by(&mut w, 2, Op::Ack(handler)), JoinOutcome::Done);
    assert_eq!(w.model.irq_state(h), Some((false, 0, false)));
    assert!(w.fire(0, 0));
    assert!(w.arrive(1, 0));
    assert_eq!(w.cored().seen.arrived_delivered, 2);
}

/// A driver's thread waits at its notification and its core halts
/// with nothing to run. The device's interrupt arrives on another
/// core: the thread is ready, and its core is told. Or it arrives on
/// the halted core itself: that ends the halt, and the core takes
/// the thread at once. Either way the thread goes on with the bits.
#[test]
fn an_interrupt_wakes_the_thread_that_waits_for_it() {
    let (mut w, a, c) = driver_world();
    let ids = [slot(a, 0), slot(a, 1), slot(c, 3)].map(|t| object(&w, t));
    let headers = ids.map(|t| w.headers[&t.0].at().raw());
    w.keep_queues();
    let at = |index| A { via: None, index };
    let runs = |w: &World, core: u32| w.kernel.running(core).unwrap().thread;
    // The other two threads wait at the endpoint for good.
    assert_eq!(runs(&w, 0), Some(headers[0]));
    let there = A {
        via: Some(3),
        index: 5,
    };
    let wait = Op::Wait(ids[0], there, true);
    assert_eq!(by(&mut w, 0, wait.clone()), JoinOutcome::Done);
    for (thread, reply) in [(1, 2), (2, 2)] {
        assert_eq!(runs(&w, 0), Some(headers[thread]));
        let recv = Op::Recv(ids[thread], at(0), at(reply), vec![at(6)], Accept::ANY, 10);
        let outcome = by(&mut w, 0, recv);
        assert!(
            matches!(outcome, JoinOutcome::Done | JoinOutcome::Refused(_)),
            "{outcome:?}"
        );
        if runs(&w, 0) == Some(headers[thread]) {
            // Its receive was refused: it stops another way.
            let stop = Op::Suspend(slot_of_thread(&w, ids[thread]));
            assert_eq!(by(&mut w, 1, stop), JoinOutcome::Waiting);
            w.settle();
        }
    }
    assert!(runs(&w, 0).is_none() && w.kernel.is_idle(0).unwrap());
    assert!(w.halt(0));
    // On another core, which had halted as well.
    assert!(w.halt(1));
    assert!(w.fire(0, 0));
    assert!(w.arrive(1, 0));
    assert_eq!(w.cored().seen.arrived_woke, 1);
    assert_eq!(w.cored().hw.wakes, 1);
    assert!(w.serve(0));
    assert_eq!(runs(&w, 0), Some(headers[0]));
    let answers = w.cored().hw.answers;
    // On the core that halted.
    assert_eq!(by(&mut w, 0, wait), JoinOutcome::Done);
    assert!(runs(&w, 0).is_none() && w.kernel.is_idle(0).unwrap());
    assert!(w.halt(0));
    assert!(w.fire(0, 1));
    assert!(w.arrive(0, 0));
    assert_eq!(w.cored().seen.arrived_woke, 2);
    assert_eq!(w.cored().seen.arrived_idle, 2);
    assert_eq!(w.cored().hw.wakes, 1);
    assert_eq!(runs(&w, 0), Some(headers[0]));
    assert_eq!(w.cored().hw.answers, answers + 1);
}

/// A slot of a live CNode with a capability to the thread.
fn slot_of_thread(w: &World, thread: ObjId) -> SlotRef {
    w.slots_where(|c| c.is_some_and(|c| c.obj == thread))
        .into_iter()
        .next()
        .unwrap()
}

/// `run_world` without device memory and with the IrqControl object:
/// three threads that can run, a notification in slot 5 of the third
/// CNode, the first group's Device capability in slot 4 of the
/// fourth, and two handlers that signal the notification: for entry
/// 0 on core 1, for entry 1 on core 0. Returns the first and the
/// third CNode.
fn driver_world() -> (Box<World>, ObjId, ObjId) {
    let booted = Box::new(World::boot_whole(
        BIG_BITS, true, true, 0, true, false, true,
    ));
    let (mut w, a, _, c, d) = run_world_in(booted);
    let (bell, device) = (slot(c, 5), slot(d, 4));
    let make = Op::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::Notification,
        bits: 0,
        dsts: vec![bell],
    };
    assert_eq!(w.apply(&make), Ok(true));
    let issue = Op::IssueDevice(S::iommu_control_slot(), 0, device);
    assert_eq!(w.apply(&issue), Ok(true));
    let control = w.model.irq_control_slot().unwrap();
    // One handler on a core that runs nothing of the driver's, one on
    // the core its thread runs on.
    for (index, core, dst) in [(0, 1, slot(d, 5)), (1, 0, slot(d, 6))] {
        let handler = Op::IssueHandler {
            control,
            untyped: S::BOOT_UNTYPED_SLOT,
            device,
            span: (index, 1),
            core,
            dst,
        };
        assert_eq!(w.apply(&handler), Ok(true));
        assert_eq!(w.apply(&Op::SetNotification(dst, bell)), Ok(true));
    }
    (w, a, c)
}

/// Interrupts beside threads that run from their cores' queues, wait
/// and are woken: an arrival wakes a thread on its own core or on
/// another, ends a core's halt, and meets a core between its idle
/// word and its halt not at all.
#[test]
fn interrupts_and_threads_on_queues_go_alike_in_both() {
    const PER_WORLD: u64 = 300;
    let worlds = steps() / 16 / PER_WORLD;
    let mut total = CoreSeen::default();
    let only: Option<u64> = std::env::var("COLUMEN_WORLD")
        .ok()
        .and_then(|s| s.parse().ok());
    for seed in (1..=worlds).filter(|s| only.is_none_or(|o| o == *s)) {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        if std::env::var_os("COLUMEN_SHOW_CALLS").is_some() {
            eprintln!("world {seed}");
        }
        let mut w = driver_world().0;
        w.cored_mut().serve_first = seed % 2 == 0;
        w.keep_queues();
        if (seed / 2) % 2 == 0 {
            spread(&mut w);
        }
        for _ in 0..PER_WORLD {
            if w.cnodes().is_empty() {
                break;
            }
            irq_step(&mut w, &mut rng);
        }
        w.settle();
        let s = &w.cored().seen;
        total.arrived_delivered += s.arrived_delivered;
        total.arrived_woke += s.arrived_woke;
        total.arrived_idle += s.arrived_idle;
        total.arrived_counted += s.arrived_counted;
        total.halted += s.halted;
        total.woken += s.woken;
    }
    println!("{total:?}");
    if only.is_none() {
        assert!(total.arrived_delivered > worlds && total.arrived_idle > 0);
        assert!(total.halted > 0 && total.woken > 0);
        if steps() >= 400_000 {
            assert!(total.arrived_woke > 0, "{total:?}");
        }
    }
    ran_together(200);
}

/// What a thread, or whoever holds its capabilities, does about time:
/// waits with deadlines at three notifications, signals, and the calls
/// that move a waiting thread's time, take it or stop the thread.
fn clock_op(w: &World, rng: &mut Rng, bells: &[(SlotRef, A); 3]) -> Op {
    let now = w.model.now();
    let there = |rng: &mut Rng| bells[rng.below(3)].1;
    let sched = |w: &World, rng: &mut Rng| slot_of(w, rng, Kind::SchedContext);
    match rng.below(22) {
        // The present count (which is too late) or a little ahead.
        0..=8 => Op::WaitUntil(there(rng), (now + rng.below(6) as u64).max(1)),
        9 => Op::WaitUntil(there(rng), [0, u64::MAX][rng.below(2)]),
        10..=12 => Op::Signal(bells[rng.below(3)].0),
        13 => Op::Suspend(slot_of(w, rng, Kind::Thread)),
        14..=15 => Op::Resume(slot_of(w, rng, Kind::Thread)),
        16 => Op::UnbindSched(sched(w, rng)),
        17..=18 => Op::BindSched(slot_of(w, rng, Kind::Thread), sched(w, rng)),
        19..=20 => Op::Configure(S::sched_control_slot(), sched(w, rng), rng.chance(85)),
        _ => {
            let kind = [Kind::Notification, Kind::Thread, Kind::SchedContext][rng.below(3)];
            if rng.chance(30) {
                Op::Delete(slot_of(w, rng, kind), any_budget(rng))
            } else {
                Op::Signal(bells[rng.below(3)].0)
            }
        }
    }
}

/// The world of threads that run, with three notifications, so that
/// three threads can wait on one core at once: two in the third
/// CNode, which the threads reach through slot 3 of their root, and
/// one in the root. Returns them, each with its address from a
/// thread's root, and the first and the third CNode.
fn clock_world() -> (Box<World>, [(SlotRef, A); 3], ObjId, ObjId) {
    let (mut w, a, b, c, _) = run_world();
    let free = |w: &World, cnode: ObjId| -> Vec<SlotRef> {
        (0..8)
            .map(|i| slot(cnode, i))
            .filter(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
            .collect()
    };
    let (far, near) = (free(&w, c), free(&w, b));
    let through = |s: SlotRef| A {
        via: Some(3),
        index: s.index,
    };
    let last = near[near.len() - 1];
    let direct = A {
        via: None,
        index: last.index,
    };
    let bells = [
        (far[0], through(far[0])),
        (far[1], through(far[1])),
        (last, direct),
    ];
    let make = Op::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::Notification,
        bits: 0,
        dsts: bells.iter().map(|(s, _)| *s).collect(),
    };
    assert_eq!(w.apply(&make), Ok(true));
    (w, bells, a, c)
}

/// Three waits with one deadline on one core: the look ends two, and
/// the timer, which has fired, is set again for the count it was set
/// for before, where the third still stands; the next look ends
/// that.
#[test]
fn a_timer_that_fired_is_set_again_for_what_is_left() {
    let (mut w, bells, ..) = clock_world();
    w.keep_queues();
    for (_, there) in bells {
        assert_eq!(by(&mut w, 0, Op::WaitUntil(there, 5)), JoinOutcome::Done);
    }
    assert!(w.kernel.is_idle(0).unwrap());
    assert_eq!(w.cored().hw.armed, [Some(5), None, None]);
    assert!(w.halt(0));
    w.advance(4);
    assert!(!w.expire(0));
    w.advance(1);
    assert!(w.expire(0));
    assert_eq!(w.cored().seen.expired_most, 1);
    assert_eq!(w.cored().hw.armed[0], Some(5));
    assert_eq!(w.kernel.timer_of(0), Ok(Some(5)));
    assert!(w.expire(0));
    assert_eq!(w.cored().hw.armed[0], None);
    assert_eq!(w.kernel.timer_of(0), Ok(None));
    assert_eq!(w.cored().seen.timed_out, 2);
    assert!(!w.expire(0));
}

/// A core that waits in a call for the others does not set its
/// timer at each look: it sets it when the call is over and it
/// leaves the kernel. The deadline it gains meanwhile (a waiting
/// thread's time is moved to it) is kept from then on.
#[test]
fn a_core_that_waits_in_a_call_sets_its_timer_when_it_leaves() {
    let (mut w, bells, a, c) = clock_world();
    w.keep_queues();
    let control = S::sched_control_slot();
    // The second thread's time goes to core 1 and the third's to
    // core 2, and each core takes its thread.
    for (sched, core) in [(slot(a, 3), 1u8), (slot(c, 4), 2)] {
        w.cored_mut().on = Some(core);
        let moved = Op::Configure(control, sched, true);
        assert_eq!(by(&mut w, 0, moved), JoinOutcome::Done);
        w.serve(usize::from(core));
        w.take(usize::from(core));
        assert!(w.kernel.running(u32::from(core)).unwrap().thread.is_some());
    }
    // The first waits with a deadline: core 0 keeps it.
    assert_eq!(
        by(&mut w, 0, Op::WaitUntil(bells[0].1, 9)),
        JoinOutcome::Done
    );
    assert_eq!(w.cored().hw.armed, [Some(9), None, None]);
    // Core 1 takes a mapping away and waits for the others.
    assert_eq!(by(&mut w, 1, Op::Unmap(slot(c, 0))), JoinOutcome::Waiting);
    // Meanwhile the waiting thread's time is moved to core 1.
    w.cored_mut().on = Some(1);
    let moved = Op::Configure(control, slot(a, 2), true);
    assert_eq!(by(&mut w, 2, moved), JoinOutcome::Done);
    assert_eq!(w.kernel.timer_of(1), Ok(Some(9)));
    // It is in the kernel and need not be told.
    assert!(!w.cored().hw.retime[1]);
    // It looks again and still waits: its timer is as it was.
    assert_eq!(w.retire(1), Some(JoinOutcome::Waiting));
    assert_eq!(w.kernel.armed(1), Ok(None));
    assert_eq!(w.cored().hw.armed[1], None);
    // Core 0 has set its idle word: it answers when it has halted
    // and the interrupt ends the halt.
    assert!(w.halt(0));
    assert!(w.serve(0));
    assert!(w.serve(2));
    assert_eq!(w.retire(1), Some(JoinOutcome::Done));
    assert_eq!(w.kernel.armed(1), Ok(Some(9)));
    assert_eq!(w.cored().hw.armed[1], Some(9));
    w.advance(9);
    assert!(w.expire(1));
    assert_eq!(w.kernel.timer_of(1), Ok(None));
}

/// One step of a world with time: a call about it, time passing, a
/// timer firing (most often one whose time has come), a core hearing
/// that it is to set its timer again, a core idling, or a step of
/// any world with cores.
fn clock_step(w: &mut World, rng: &mut Rng, bells: &[(SlotRef, A); 3]) {
    let core = rng.below(CORES);
    match rng.below(100) {
        0..=44 => {
            if w.cored().joined.is_waiting(core) {
                w.retire(core);
                return;
            }
            // Time is put on another core as often as not.
            w.cored_mut().on = rng.chance(60).then(|| rng.below(CORES) as u8);
            let op = clock_op(w, rng, bells);
            w.call_on(core, &op);
        }
        45..=59 => w.advance(1 + rng.below(3) as u64),
        60..=74 => {
            let now = w.model.now();
            let due: Vec<usize> = (0..CORES)
                .filter(|c| w.cored().joined.armed(*c).is_some_and(|a| a <= now))
                .collect();
            match rng.pick(&due) {
                Some(c) if rng.chance(85) => w.expire(c),
                _ => w.expire(core),
            };
        }
        75..=80 => {
            let told: Vec<usize> = (0..CORES)
                .filter(|c| w.cored().joined.is_retimed(*c))
                .collect();
            w.retime(rng.pick(&told).unwrap_or(core));
        }
        81..=88 => {
            match rng.below(3) {
                0 => w.take(core),
                1 => w.halt(core),
                _ => w.serve(core),
            };
        }
        _ => core_step(w, rng),
    }
}

/// Time beside threads that run from their cores' queues (kernel
/// spec §8.1): waits with deadlines begin and end, by a signal, by
/// their timer or by the thread being stopped; a timer ends as many
/// waits as one look may and fires again; a core that halts is woken
/// by its timer; a waiting thread's time is moved to another core
/// and that core is told; and after every step each core's tree of
/// deadlines, its earliest, what its timer is set for and who has
/// been told are the model's.
#[test]
fn time_and_threads_on_queues_go_alike_in_both() {
    const PER_WORLD: u64 = 300;
    let worlds = steps() / 16 / PER_WORLD;
    let mut total = CoreSeen::default();
    let only: Option<u64> = std::env::var("COLUMEN_WORLD")
        .ok()
        .and_then(|s| s.parse().ok());
    for seed in (1..=worlds).filter(|s| only.is_none_or(|o| o == *s)) {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        if std::env::var_os("COLUMEN_SHOW_CALLS").is_some() {
            eprintln!("world {seed}");
        }
        let (mut w, bells, _, _) = clock_world();
        w.cored_mut().serve_first = seed % 2 == 0;
        w.keep_queues();
        if (seed / 2) % 2 == 0 {
            spread(&mut w);
        }
        for _ in 0..PER_WORLD {
            if w.cnodes().is_empty() {
                break;
            }
            clock_step(&mut w, &mut rng, &bells);
        }
        w.settle();
        let s = &w.cored().seen;
        total.expired += s.expired;
        total.timed_out += s.timed_out;
        total.expired_most += s.expired_most;
        total.expired_for_nothing += s.expired_for_nothing;
        total.expired_idle += s.expired_idle;
        total.retimed += s.retimed;
        total.halted += s.halted;
        total.woken += s.woken;
    }
    println!("{total:?}");
    if only.is_none() {
        assert!(
            total.timed_out > worlds && total.expired_most > 0,
            "{total:?}"
        );
        assert!(
            total.expired_for_nothing > 0 && total.expired_idle > 0,
            "{total:?}"
        );
        assert!(total.retimed > 0 && total.halted > 0, "{total:?}");
    }
    ran_together(30);
}

/// Calls and receives with deadlines beside time and threads that
/// run from their cores' queues (kernel spec §8.1): a caller's
/// deadline is kept through its meeting with a receiver, a receive
/// that only asks does not wait, a timer ends a call in the queue, a
/// call a server holds and a receive alike, an answer after that
/// finds nobody, and after every step each core's tree of deadlines
/// and what its timer is set for are the model's.
#[test]
fn calls_and_receives_with_deadlines_go_alike_in_both() {
    deadline_walk(false, false, false, (false, false));
}

/// The same with long messages (kernel spec §6.1.3): each thread has
/// a message buffer, two of them the same frame (in one world in
/// four the third has none), and every other message that a thread
/// sends has words beyond the registers. After
/// every step every buffer holds what the harness says from who met
/// whom: the words of the message at the meeting, in the receiver's
/// buffer and nowhere else. A send is among the calls.
#[test]
fn long_messages_among_three_cores_go_from_buffer_to_buffer_alike_in_both() {
    deadline_walk(true, false, false, (false, false));
}

/// The same with faults (kernel spec §4.3a): two threads report
/// theirs at the endpoint and the third, world by world, there too,
/// nowhere, or at a capability that is no endpoint. A thread that
/// faults waits as a caller with the message the kernel wrote, its
/// count of faults in the fifth word; a receive that meets it has
/// those words; whatever ends the wait, the thread is told nothing
/// and nothing is written to its registers; with nowhere to report
/// it the thread stops until it is resumed.
#[test]
fn faults_among_three_cores_are_reported_or_stop_the_thread_alike_in_both() {
    deadline_walk(false, true, false, (false, false));
}

/// The same with threads bound to a notification (kernel spec
/// §6.3a): two of the three are, and are bound and unbound as the
/// walk goes. A receive finds bits and is answered with them under
/// the kernel's mark, before a caller that waits; a receiver that
/// waits has the notification's one place, and a signal, a caller, a
/// timer, a suspension, a new root or the notification's end each
/// free it; a thread unbound while it waits goes on receiving. After
/// every step the two ends name each other in the kernel's memory as
/// in the model.
#[test]
fn receivers_bound_to_a_notification_among_three_cores_go_alike_in_both() {
    deadline_walk(false, false, true, (false, false));
}

/// Servers that have no SchedContext run on their callers' (kernel
/// spec §6.2), among three cores: threads that wait to receive have
/// their time taken and given back while the walk's calls, answers
/// and deadlines go on, so that a call lends, an answer or any other
/// end of the call returns, and the thread that had the time may be
/// running on another core when it goes. The kernel and the model
/// agree after every step on which thread each SchedContext is
/// bound to, through which Reply object it is lent and how deep.
#[test]
fn passive_servers_among_three_cores_go_alike_in_both() {
    deadline_walk(false, false, false, (true, false));
}

/// The same walk with reserves (kernel spec §6.2b): threads are
/// given a free SchedContext as their reserve, and rarely lose it.
/// A thread left with work and no time goes on on its reserve; the
/// walk must see such a thread come to wait in a receive (the
/// reserve off), meet a caller whose time takes over, that caller's
/// time being on another core, and have a call refused because a
/// reserve is not lent.
#[test]
fn reserves_among_three_cores_go_alike_in_both() {
    deadline_walk(false, false, false, (true, true));
}

/// What the trap code asks of a core's hardware, as the hardware
/// layer's own machine gives it (the harness's hardware gives the
/// registers through that machine, and the rest by itself): the
/// processor's time, the end of an interrupt told to the interrupt
/// controller, nothing to read for a machine given no IOMMU and no
/// watched words, and the kernel's own count of steps.
#[test]
fn the_machine_gives_the_trap_code_what_it_asks() {
    use columen_kernel::call::Enters;
    let mut under = Under::new();
    let m = &mut under.machines[1];
    assert_eq!(Enters::time(m), 0);
    assert!(Enters::registers_mut(m).is_none());
    let r = columen_hal::registers::Registers {
        general: [7; 16],
        instruction: 0x1000,
        flags: 2,
        fs_base: 0,
        gs_base: 0,
    };
    m.arrive(r);
    assert_eq!(Enters::registers_mut(m).copied(), Some(r));
    assert_eq!(Enters::answered(m), 0);
    assert!(!Enters::path_stands(m, 0));
    assert_eq!(Enters::steps(m), 32);
    m.cpu_mut().did.clear();
    Enters::handled(m);
    assert_eq!(m.cpu_mut().did, [Did::Msr(columen_hal::apic::msr::END, 0)]);
}

/// The walk with long messages, by traps: the header counts words
/// beyond the registers, which go from the sender's buffer to the
/// receiver's, and each thread's buffer says what it accepts. The
/// sends are traps too.
#[test]
fn long_messages_made_as_traps_go_alike_in_both() {
    BY_TRAPS.set(true);
    deadline_walk(true, false, false, (false, false));
    let seen = TRAPS_SEEN.get();
    assert!([0, 1, 2, 7, 10].iter().all(|n| seen[*n] > 0), "{seen:?}");
    // The refusals of a `Send` trap that the walk reaches (the right
    // it lacks is in the directed test: every capability here has
    // every right).
    let refused = SENDS_REFUSED.with(|all| all.borrow().clone());
    for why in ["NotReady", "EmptySlot", "WrongKind", "NotConfigured"] {
        assert!(refused.get(why).is_some_and(|n| *n > 0), "{refused:?}");
    }
}

/// Faults where time is lent (kernel spec §4.3a beside §6.2a): the
/// walk with passive servers, whose threads also fault and report
/// at the endpoint the servers receive from. A report lends the
/// faulter's time as a call does; a thread on lent time faults, and
/// the deadline of the thread that lent it is on the faulter's core
/// then, never on another.
#[test]
fn faults_of_threads_on_lent_time_go_alike_in_both() {
    deadline_walk(false, true, false, (true, false));
}

/// The same with reserves: a report met by a handler on its reserve.
#[test]
fn faults_met_by_handlers_on_their_reserve_go_alike_in_both() {
    deadline_walk(false, true, false, (true, true));
}

/// Both, with every call a trap and every fault through the
/// kernel's own code for faults.
#[test]
fn faults_where_time_is_lent_made_as_traps_go_alike_in_both() {
    BY_TRAPS.set(true);
    deadline_walk(false, true, false, (true, false));
    deadline_walk(false, true, false, (true, true));
    let seen = TRAPS_SEEN.get();
    assert!(
        [0, 1, 12, 13, 14, 32].iter().all(|n| seen[*n] > 0),
        "{seen:?}"
    );
}

/// Capabilities in messages, by traps (kernel spec §6.1.3): the
/// walk with message buffers, with the calls and receives of any
/// core among it that give and take capabilities. Where the thread
/// has a buffer those are traps: the capabilities given and the
/// slots for those that come are named in the buffer, and the
/// header counts those given.
/// The world keeps three slots free, so that one message lands two
/// capabilities and three, copies and gifts mixed; a call that
/// names one source twice, or whose second or third capability is
/// not accepted or cannot be handed over, is refused and nothing of
/// it has gone.
#[test]
fn capabilities_in_messages_made_as_traps_go_alike_in_both() {
    BY_TRAPS.set(true);
    CAPS_TOO.set(true);
    deadline_walk(true, false, false, (false, false));
    let seen = TRAPS_SEEN.get();
    assert!(
        [0, 1, 2, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31]
            .iter()
            .all(|n| seen[*n] > 0),
        "{seen:?}"
    );
}

/// The walk with reserves, by traps.
#[test]
fn reserves_whose_calls_are_made_as_traps_go_alike_in_both() {
    BY_TRAPS.set(true);
    deadline_walk(false, false, false, (true, true));
    let seen = TRAPS_SEEN.get();
    assert!(
        [0, 1, 2, 3, 4, 7, 8].iter().all(|n| seen[*n] > 0),
        "{seen:?}"
    );
}

/// The short path beside the general one (core spec §4v): walks whose
/// calls are mostly the usual ones, in every world the walks know.
/// Every form the short path has is taken, and each reason not to
/// take it is met; `both_paths` compares the two.
#[test]
fn usual_calls_made_as_traps_go_alike_on_both_paths() {
    // Long messages, a bound notification, lent time, reserves.
    let plain = [
        (false, false, false, false),
        (true, false, false, false),
        (false, true, false, false),
        (false, false, true, false),
        (false, false, true, true),
    ];
    // With levels a caller may stand above its server, and a thread
    // may be ready before the one a call would go on with. And slots
    // are named for capabilities that may come, with some calls made
    // by a thread in the middle of a revoke.
    let walks = plain.map(|on| (on, false, false)).into_iter().chain([
        ((false, false, true, false), true, false),
        ((true, false, false, false), false, true),
    ]);
    let walks = walks.map(|((longs, bound, passive, reserves), levels, caps)| {
        std::thread::spawn(move || {
            BY_TRAPS.set(true);
            USUAL.set(true);
            LEVELS_TOO.set(levels);
            CAPS_TOO.set(caps);
            deadline_walk(longs, false, bound, (passive, reserves));
            SHORT_SEEN.with_borrow(Clone::clone)
        })
    });
    let mut seen = ShortSeen::default();
    for walk in walks.collect::<Vec<_>>() {
        let one = walk.join().unwrap();
        for (form, n) in one.forms {
            *seen.forms.entry(form).or_default() += n;
        }
        for (sum, n) in seen.not.iter_mut().zip(one.not) {
            *sum += n;
        }
    }
    println!("short {seen:?}");
    if std::env::var_os("COLUMEN_WORLD").is_none() {
        assert_eq!(seen.forms.len(), SHORT_FORMS, "a form is not met");
        // The last is a kernel whose own state is wrong.
        let (odd, not) = seen.not.split_last().unwrap();
        assert!(not.iter().all(|n| *n > 0) && *odd == 0, "{seen:?}");
    }
}

/// What the walks hardly come to: between a receive and the call that
/// would meet it, a name the receiver waits by comes to be another's.
/// The short path sees that and leaves the call to the general one. It
/// leaves one as well whose maker was stopped or changed by another
/// core that this one has not heard yet. It
/// makes the call if nothing changed, if the caller's time got other
/// words while it ran and some of the run is not counted, and if the time it lends, with a deadline, is on
/// another core than the caller's was before. (That a trap from elsewhere is not one it makes,
/// `both_paths` asks at every trap.)
#[test]
fn the_short_path_sees_what_changed_since_the_receive() {
    use columen_core::NotShort;
    BY_TRAPS.set(true);
    for (what, why) in [
        ("nothing", None),
        ("the endpoint's name", Some(NotShort::Name)),
        ("the Reply object's name", Some(NotShort::Name)),
        ("the caller's time", None),
        ("the core of time that is lent", None),
        ("the caller, stopped by another core", Some(NotShort::Core)),
        ("the caller's time, by another core", Some(NotShort::Core)),
        ("the caller's space, by another core", Some(NotShort::Core)),
    ] {
        SHORT_SEEN.take();
        let (mut w, a, b, c, d) = run_world();
        trap_page(&mut w, a, d, Some(false));
        w.cored_mut().traps = true;
        let spare = (0..8)
            .map(|i| slot(b, i))
            .rfind(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
            .expect("an empty slot in the root");
        // The server receives by a copy, and by the first Reply object.
        // The third thread is out of the way, or on another core.
        let another = what.ends_with("by another core");
        if another {
            w.cored_mut().on = Some(1);
            let op = Op::Configure(S::sched_control_slot(), slot(c, 4), true);
            assert_eq!(w.apply(&op), Ok(true));
            w.cored_mut().on = None;
        } else {
            assert_eq!(w.apply(&Op::Suspend(slot(c, 3))), Ok(true));
        }
        assert_eq!(w.apply(&Op::Copy(slot(b, 0), spare, Rights::ALL)), Ok(true));
        let lends = what == "the core of time that is lent";
        let core = usize::from(lends);
        if lends {
            w.cored_mut().on = Some(1);
            let op = Op::Configure(S::sched_control_slot(), slot(a, 3), true);
            assert_eq!(w.apply(&op), Ok(true));
            w.cored_mut().on = None;
        }
        w.keep_queues();
        let recv = Op::RecvUntil(here(spare.index), here(1), u64::MAX);
        assert_eq!(by(&mut w, 0, recv), JoinOutcome::Done);
        if lends {
            w.take(0);
            w.take(1);
            let took = by(&mut w, 1, Op::UnbindSched(slot(a, 2)));
            assert_eq!(took, JoinOutcome::Done);
        }
        let client = w.cored().joined.running(core).expect("the other thread");
        assert_eq!(client, object(&w, slot(a, 1)));
        let other = |w: &mut World, kind, at: SlotRef| {
            let make = Op::Retype {
                untyped: S::BOOT_UNTYPED_SLOT,
                kind,
                bits: 0,
                dsts: vec![at],
            };
            for op in [Op::Delete(at, 64), make] {
                assert_eq!(w.apply(&op), Ok(true), "{op:?}");
            }
        };
        match what {
            "the endpoint's name" => other(&mut w, Kind::Endpoint, spare),
            "the Reply object's name" => {
                // It lives on by another name.
                let (reply, second) = (slot(b, 1), slot(b, 2));
                for op in [Op::Delete(second, 64), Op::Move(reply, second)] {
                    assert_eq!(w.apply(&op), Ok(true), "{op:?}");
                }
                let make = Op::Retype {
                    untyped: S::BOOT_UNTYPED_SLOT,
                    kind: Kind::Reply,
                    bits: 0,
                    dsts: vec![reply],
                };
                assert_eq!(w.apply(&make), Ok(true));
            }
            "the caller's time" => {
                let time = slot(a, 3);
                let op = Op::ConfigureBudget(S::sched_control_slot(), time, 500, 3000, 0);
                assert_eq!(w.apply(&op), Ok(true));
                // And some of what goes by is not to be counted.
                w.advance(9);
                w.uncount(0, 4);
            }
            // The core that runs the caller has not heard of these yet.
            _ if another => {
                w.take(1);
                let client = slot(a, 1);
                let op = match what {
                    "the caller, stopped by another core" => Op::Suspend(client),
                    "the caller's time, by another core" => {
                        Op::ConfigureBudget(S::sched_control_slot(), slot(a, 3), 500, 3000, 0)
                    }
                    _ => {
                        let other = slot(b, 2);
                        for op in [
                            Op::Delete(other, 64),
                            Op::Retype {
                                untyped: S::BOOT_UNTYPED_SLOT,
                                kind: Kind::AddressSpace,
                                bits: 0,
                                dsts: vec![other],
                            },
                        ] {
                            assert_eq!(w.apply(&op), Ok(true), "{op:?}");
                        }
                        Op::SetSpace(client, other)
                    }
                };
                assert_eq!(by(&mut w, 1, op), JoinOutcome::Waiting);
            }
            _ => {}
        }
        let until = if lends {
            w.kernel.now() + 1000
        } else {
            u64::MAX
        };
        if what == "the caller's space, by another core" {
            // The new space has no trap page, so the harness makes no
            // trap there; the thread is in the old one still.
            use columen_abi::x86_64::{CAPABILITY, INFO, TIMEOUT, TRAP};
            let mut r = columen_hal::registers::Registers {
                general: [0; 16],
                instruction: w.trap_base(0) + 2,
                flags: 2,
                fs_base: 0,
                gs_base: 0,
            };
            for (which, word) in [
                (TRAP, columen_abi::Trap::Call.raw()),
                (CAPABILITY, addr(here(0)).raw()),
                (INFO, 0),
                (TIMEOUT, until),
            ] {
                r.general[usize::from(which.raw())] = word;
            }
            both_paths(&w.kernel, 0, r);
        } else {
            by(&mut w, core, Op::CallUntil(here(0), until));
        }
        let seen = SHORT_SEEN.take();
        println!("{what}: {seen:?}");
        let short = seen.forms.get("a call").copied().unwrap_or(0);
        assert_eq!(short, u64::from(why.is_none()), "{what}");
        let lent = seen.forms.get("a call that lends").copied().unwrap_or(0);
        assert_eq!(lent, u64::from(lends), "{what}");
        if let Some(why) = why {
            let place = NotShort::ALL.iter().position(|w| *w == why).unwrap();
            assert_eq!(seen.not[place], 1, "{what}: {seen:?}");
        }
    }
}

/// A core that may have halted is interrupted, and looks at its queue.
fn rouse(w: &mut World, core: usize) {
    w.halt(core);
    w.serve(core);
    w.take(core);
}

/// A world with queues in which the second thread, with its time on
/// `core`, has called the first, which has no time of its own and so
/// runs there on the second's. The call has a deadline. The third
/// thread's time is on `third`, which runs it.
fn lent_among_queues(core: u8, third: u8) -> (Box<World>, [SlotRef; 3], SlotRef) {
    let (mut w, a, _, c, d) = run_world();
    trap_page(&mut w, a, d, Some(false));
    w.cored_mut().traps = true;
    let times = [slot(a, 2), slot(a, 3), slot(c, 4)];
    for (time, on) in [(times[1], core), (times[2], third)] {
        w.cored_mut().on = Some(on);
        let op = Op::Configure(S::sched_control_slot(), time, true);
        assert_eq!(w.apply(&op), Ok(true));
    }
    w.cored_mut().on = None;
    w.keep_queues();
    let recv = Op::RecvUntil(here(0), here(1), u64::MAX);
    assert_eq!(by(&mut w, 0, recv), JoinOutcome::Done);
    let core = usize::from(core);
    for looks in [0, core, usize::from(third)] {
        w.take(looks);
    }
    assert_eq!(
        by(&mut w, core, Op::UnbindSched(times[0])),
        JoinOutcome::Done
    );
    let until = w.kernel.now() + 1000;
    let call = Op::CallUntil(here(0), until);
    assert_eq!(by(&mut w, core, call), JoinOutcome::Done);
    let server = object(&w, slot(a, 0));
    assert_eq!(w.cored().joined.running(core), Some(server));
    (w, times, slot(c, 3))
}

/// A caller whose budget ends while the server runs on it has had its
/// turn: when the answer comes it joins behind the others of its
/// level, or one that calls without a pause would keep the core. One
/// whose budget goes on goes on with its turn (kernel spec §8.3).
#[test]
fn a_budget_that_ends_while_it_is_lent_ends_the_callers_turn() {
    for traps in [false, true] {
        BY_TRAPS.set(traps);
        for (runs, ended) in [(5, false), (10, true), (25, true)] {
            let (mut w, times, third) = lent_among_queues(0, 0);
            let a = times[0].cnode;
            let (server, caller) = (object(&w, slot(a, 0)), object(&w, slot(a, 1)));
            let third = object(&w, third);
            let on = |w: &mut World, t: ObjId| {
                for _ in 0..4 {
                    match w.cored().joined.running(0) {
                        Some(it) if it == t => return,
                        Some(_) => assert!(w.yield_core(0)),
                        None => assert!(w.take(0)),
                    }
                }
                panic!("core 0 never came to the thread");
            };
            let words = Op::ConfigureBudget(S::sched_control_slot(), times[1], 10, 10, 0);
            assert_eq!(by(&mut w, 0, words), JoinOutcome::Done);
            on(&mut w, server);
            for _ in 0..runs / 5 {
                w.advance(5);
                w.expire(0);
                on(&mut w, server);
            }
            assert_eq!(w.model.had_turn(caller), ended, "after {runs}");
            let answer = Op::ReplyRecv(here(1), here(0), u64::MAX, None);
            assert_eq!(by(&mut w, 0, answer), JoinOutcome::Done);
            if w.cored().joined.running(0).is_none() {
                assert!(w.take(0));
            }
            let next = if ended { third } else { caller };
            assert_eq!(w.cored().joined.running(0), Some(next), "after {runs}");
            on(&mut w, caller);
            assert!(!w.model.had_turn(caller));
            w.settle();
        }
    }
}

/// An answer on the short path to a thread that runs on time lent to
/// it, which was put on this core since that thread last ran: the
/// deadline of who lent it comes along, off the timer of the core
/// where it was.
#[test]
fn a_short_answer_takes_the_deadlines_of_the_lenders_along() {
    BY_TRAPS.set(true);
    let (mut w, times, _) = lent_among_queues(0, 1);
    // The third thread serves the first, on time of its own.
    let recv = Op::RecvUntil(here(0), here(2), u64::MAX);
    assert_eq!(by(&mut w, 1, recv), JoinOutcome::Done);
    let call = Op::CallUntil(here(0), u64::MAX);
    assert_eq!(by(&mut w, 0, call), JoinOutcome::Done);
    rouse(&mut w, 1);
    w.cored_mut().on = Some(1);
    let op = Op::Configure(S::sched_control_slot(), times[1], true);
    assert_eq!(by(&mut w, 1, op), JoinOutcome::Done);
    w.cored_mut().on = None;
    assert!(w.kernel.timer_of(0).unwrap().is_some());
    assert_eq!(w.kernel.timer_of(1), Ok(None));
    SHORT_SEEN.take();
    let answer = Op::ReplyRecv(here(2), here(0), u64::MAX, None);
    assert_eq!(by(&mut w, 1, answer), JoinOutcome::Done);
    let seen = SHORT_SEEN.take();
    assert_eq!(seen.forms.get("an answer"), Some(&1), "{seen:?}");
    assert_eq!(w.kernel.timer_of(0), Ok(None));
    assert!(w.kernel.timer_of(1).unwrap().is_some());
}

/// Two threads that only call and answer each other, all on the short
/// path, so that nothing on the core goes the general way for as long
/// as they like (review finding C-D9-2). The core's timer is set at
/// every step for the end of what the one that goes on has left, and
/// it stops the first of the two to use its budget up, no later than
/// one step past the end.
#[test]
fn a_pair_that_only_takes_the_short_path_is_stopped_at_the_end_of_its_budget() {
    // (`both_paths` looks three counts later: with these there is
    // more left than that at every trap.)
    const BUDGET: u64 = 54;
    const STEP: u64 = 7;
    BY_TRAPS.set(true);
    let (mut w, a, _, c, d) = run_world();
    trap_page(&mut w, a, d, Some(false));
    w.cored_mut().traps = true;
    let times = [slot(a, 2), slot(a, 3)];
    for time in times {
        let op = Op::ConfigureBudget(S::sched_control_slot(), time, BUDGET, 3000, 0);
        assert_eq!(w.apply(&op), Ok(true));
    }
    assert_eq!(w.apply(&Op::Suspend(slot(c, 3))), Ok(true));
    w.keep_queues();
    let recv = Op::RecvUntil(here(0), here(1), u64::MAX);
    assert_eq!(by(&mut w, 0, recv), JoinOutcome::Done);
    let client = object(&w, slot(a, 1));
    let times = times.map(|time| w.headers[&object(&w, time).0]);
    let left = |w: &World| times.map(|s| w.kernel.left_of(s).unwrap().unwrap());
    SHORT_SEEN.take();
    let mut made = 0;
    loop {
        // Never set for later than the end of what is left.
        let runner = usize::from(w.cored().joined.running(0) == Some(client));
        let end = w.kernel.now() + left(&w)[runner];
        assert_eq!(w.kernel.armed(0), Ok(Some(end)));
        w.advance(STEP);
        if w.kernel.now() >= end {
            assert!(w.expire(0));
            assert!(w.kernel.running(0).unwrap().thread.is_none());
            assert_eq!(left(&w)[runner], 0);
            break;
        }
        let op = match runner {
            1 => Op::CallUntil(here(0), u64::MAX),
            _ => Op::ReplyRecv(here(1), here(0), u64::MAX, None),
        };
        assert_eq!(by(&mut w, 0, op), JoinOutcome::Done);
        made += 1;
        assert!(made < 2 * BUDGET / STEP + 2, "nothing stops them");
    }
    let seen = SHORT_SEEN.take();
    // The harness tries calls with a header that is none beside these.
    for (why, n) in columen_core::NotShort::ALL.iter().zip(seen.not) {
        assert!(n == 0 || *why == columen_core::NotShort::Message, "{why:?}");
    }
    assert_eq!(seen.forms["a call"] + seen.forms["an answer"], made);
    assert!(made >= 2 * (BUDGET / STEP - 1));
}

/// A thread whose own trap waits for another core still has its
/// registers on the core that made the trap, though it is in the line
/// of an endpoint already. A call that would hand it this core is
/// left to the general path, which waits until they are home.
#[test]
fn a_receiver_whose_registers_are_on_another_core_is_not_gone_on_with() {
    BY_TRAPS.set(true);
    let (mut w, times, third) = lent_among_queues(1, 2);
    // The third thread answers for the server that runs on core 1.
    let answer = Op::ReplyRecv(here(1), here(0), u64::MAX, None);
    assert_eq!(by(&mut w, 2, answer), JoinOutcome::Waiting);
    assert!(w.serve(1));
    w.take(1);
    assert_eq!(by(&mut w, 1, Op::UnbindSched(times[2])), JoinOutcome::Done);
    SHORT_SEEN.take();
    let call = Op::CallUntil(here(0), u64::MAX);
    assert_eq!(by(&mut w, 1, call), JoinOutcome::Done);
    let seen = SHORT_SEEN.take();
    let partner = columen_core::NotShort::ALL
        .iter()
        .position(|w| *w == columen_core::NotShort::Partner);
    assert_eq!(seen.not[partner.unwrap()], 1, "{seen:?}");
    // They are home when that trap is over, and this core goes on
    // with it then.
    rouse(&mut w, 0);
    assert_eq!(w.retire(2), Some(JoinOutcome::Done));
    rouse(&mut w, 1);
    let third = object(&w, third);
    assert_eq!(w.cored().joined.running(1), Some(third));
}

/// The walk with receivers bound to a notification, by traps: the
/// receives, the waits and the signals are traps.
#[test]
fn bound_receivers_whose_calls_are_made_as_traps_go_alike_in_both() {
    BY_TRAPS.set(true);
    deadline_walk(false, false, true, (false, false));
    let seen = TRAPS_SEEN.get();
    assert!([0, 1, 2, 7, 9, 11].iter().all(|n| seen[*n] > 0), "{seen:?}");
}

/// The walk with faults, by traps: the calls, receives and answers
/// beside the faults are traps, and each fault is reported by the
/// kernel's own code for faults, with the message that code writes.
#[test]
fn faults_beside_calls_made_as_traps_go_alike_in_both() {
    BY_TRAPS.set(true);
    deadline_walk(false, true, false, (false, false));
    let seen = TRAPS_SEEN.get();
    assert!(
        [0, 1, 2, 7, 12, 13, 14].iter().all(|n| seen[*n] > 0),
        "{seen:?}"
    );
}

/// The places in the kernel's memory where the name of an object may
/// outlive it, by what holds the word and which it is there: each has
/// the object's birth stamp in a word of its own (`layout.rs` in
/// `columen-core`). A capability's own entries and what it is a grant
/// for (`MAP_TABLE`, `GRANT`; `MAP_SPACE`); what a page table is
/// installed in (`PLACE`); a space's trap page (`FRAME`); who took a
/// Reply object's caller (`TAKER`); and of a core, whose time it
/// counts and whose it ran on (`COUNT_SCHED`, `RUN_SCHED`) and the
/// spaces of the mappings its last record had (`IN_SPACE`).
const STAMPED: &[(&str, u64)] = &[
    ("slot", 9),
    ("slot", 11),
    ("PageTable header", 4),
    ("AddressSpace", 1),
    ("Reply", 5),
    ("core's block", 19),
    ("core's block", 35),
    ("core's block", CORE_FIRST_ENTRY + 2),
    ("core's block", CORE_FIRST_ENTRY + 8),
    ("core's block", CORE_FIRST_ENTRY + 14),
];

/// Names that outlived their object were there to be looked at.
fn named_dead(places: &[(&'static str, u64)]) {
    let dead = NAMED_DEAD.with_borrow(Clone::clone);
    for place in places {
        assert!(dead.contains_key(place), "{place:?} in {dead:?}");
    }
}

std::thread_local! {
    /// How often a step of this test left the name of an object that
    /// is gone at each of those places.
    static NAMED_DEAD: std::cell::RefCell<std::collections::BTreeMap<(&'static str, u64), u64>> =
        const { std::cell::RefCell::new(std::collections::BTreeMap::new()) };
}

std::thread_local! {
    /// Whether the walk of this test makes its message calls as
    /// traps.
    static BY_TRAPS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// What the traps of this test's worlds came to: made at all,
    /// done, refused, preempted, not made because the thread had
    /// been stopped, waited for another core, looked at again by
    /// the trap code, done with the receive refused after the
    /// answer went, on a capability that was not found, and the
    /// `Wait`, `Send` and `Signal` traps among them; then faults
    /// reported by the kernel's code for them, those nobody heard,
    /// those somebody may, and `Yield` traps; then calls that name
    /// capabilities to give, receives that name slots, calls that
    /// name only a slot for the answer's, and calls and receives
    /// after which other slots hold capabilities than before; of
    /// those the ones that accepted less than everything, and
    /// calls refused because what they carry is not accepted; traps
    /// after which two more slots hold a capability, and three; and
    /// calls with two capabilities or more that were refused.
    /// (27) status words that say a `ReplyRecv`'s answer went
    /// without what it carried, beside its receive's error, and (28)
    /// threads told so with a later answer; (35) traps whose thread
    /// was gone after them, by its own call; (32) traps that waited
    /// and answered another core's record in the same entry; and
    /// (33, 34) as 27 and 28, of answers that found nobody.
    static TRAPS_SEEN: std::cell::Cell<[u64; 36]> = const { std::cell::Cell::new([0; 36]) };
}

std::thread_local! {
    /// What `Send` traps were refused with, and how often.
    static SENDS_REFUSED: std::cell::RefCell<HashMap<&'static str, u64>> =
        std::cell::RefCell::new(HashMap::new());
}

/// The fault the harness gives the kernel's code for faults: a page
/// fault, where in the thread's trap page it happened, its address
/// and the processor's error code.
const FAULT_FROM: u64 = 0x40;
const FAULT_AT: u64 = 0x1234_5000;
const FAULT_ERROR: u64 = 4;

thread_local! {
    /// Whether the walk's calls are mostly the usual ones, which the
    /// short path makes: by names in the root CNode, with no deadline.
    static USUAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether the walk with long messages also makes the calls that
    /// carry capabilities.
    static CAPS_TOO: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// What the calls for threads' registers came to: read, written
    /// (and what was stored compared), refused for the words, `Busy`
    /// with a core asked, made after that core served, the faults
    /// read, written with flags that had to be cut, with flags that
    /// had not, and an asked core that was in a call of its own; and
    /// of a thread that waits with a fault report, a call made.
    static REGISTERS_SEEN: std::cell::Cell<[u64; 10]> = const { std::cell::Cell::new([0; 10]) };
    /// Whether the walk with faults also reads and writes the
    /// registers of threads that wait with a fault report.
    static REGISTERS_TOO: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// Whether the walks also set the levels of threads and what goes
    /// with their time (kernel spec §8.3).
    static LEVELS_TOO: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// States in which a core runs a thread of a higher level than
    /// the first in its queue; in which an idle core waits for the
    /// registers of all it has ready; interrupts to a core that ran
    /// a thread below one that had become ready; and calls: the level
    /// of a thread set, and refused, of a SchedContext set, and
    /// refused, of one that was lent.
    static LEVELS_SEEN: std::cell::Cell<[u64; 8]> = const { std::cell::Cell::new([0; 8]) };
}

fn levels_seen(which: usize) {
    LEVELS_SEEN.with(|seen| {
        let mut all = seen.get();
        all[which] += 1;
        seen.set(all);
    });
}

std::thread_local! {
    /// Whether the walk of this test makes pairs of SchedContexts
    /// (kernel spec §8.4).
    static PAIRS_TOO: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// States with a pair on its first, on its second, held with
    /// nothing left of either, and lent once or deeper; and calls
    /// that made a link, that ended one, and that were refused; and
    /// answers that a context is a second, and that it is a first.
    static PAIRS_SEEN: std::cell::Cell<[u64; 10]> = const { std::cell::Cell::new([0; 10]) };
}

fn pairs_seen(what: usize) {
    let mut seen = PAIRS_SEEN.get();
    seen[what] += 1;
    PAIRS_SEEN.set(seen);
}

/// A step of a walk with pairs: towards a link of two SchedContexts,
/// one of which has to be nobody's and both on one core with a
/// budget; the link; its end; or any call to make one.
fn pairs_step(w: &mut World, rng: &mut Rng) -> bool {
    if !PAIRS_TOO.get() || !rng.chance(14) {
        return false;
    }
    // A core that runs a thread, which makes the call.
    let able: Vec<usize> = (0..CORES)
        .filter(|c| w.cored().joined.running(*c).is_some() && !w.cored().joined.is_waiting(*c))
        .collect();
    let Some(core) = rng.pick(&able) else {
        return false;
    };
    let control = S::sched_control_slot();
    let (first, second) = (
        slot_of(w, rng, Kind::SchedContext),
        slot_of(w, rng, Kind::SchedContext),
    );
    let of = |s: SlotRef| w.model.slot_view(s).ok().and_then(|v| v.cap);
    let bound = |s: SlotRef| {
        of(s).is_some_and(|c| w.model.obj_view(c.obj).is_ok_and(|o| o.sched.is_some()))
    };
    let small = [1, 2, 3, 5][rng.below(4)];
    let words = (small, small + [2, 5, 9, 25][rng.below(4)]);
    let on = w.model.now() as u8 % CORES as u8;
    let op = match rng.below(20) {
        0 => Op::SetSecond(control, first, None),
        1..=4 => Op::SetSecond(control, first, Some(second)),
        5..=7 => Op::ConfigureBudget(control, first, words.0, words.1, on),
        8..=10 => Op::ConfigureBudget(control, second, words.0, words.1, on),
        11..=13 if bound(second) => Op::UnbindSched(second),
        // One of the kind that can be: found, not waited for.
        _ => {
            let times = w.slots_where(|c| c.is_some_and(|c| c.kind == Kind::SchedContext));
            let mut fit = Vec::new();
            for f in &times {
                for s in &times {
                    let (Some(x), Some(y)) = (of(*f), of(*s)) else {
                        continue;
                    };
                    let mut after = w.model.clone();
                    if x.obj != y.obj && after.set_second(control, *f, Some(*s)).is_ok() {
                        fit.push((*f, *s));
                    }
                }
            }
            match rng.pick(&fit) {
                Some((f, s)) => Op::SetSecond(control, f, Some(s)),
                None => Op::ConfigureBudget(control, second, words.0, words.1, on),
            }
        }
    };
    let went = w.call_on(core, &op);
    match (op, went) {
        (Op::SetSecond(_, first, to), Some(JoinOutcome::Done)) => {
            pairs_seen(if to.is_some() { 5 } else { 6 });
            // Each says which of the two it is now.
            for sched in [Some(first), to].into_iter().flatten() {
                if !w.cored().joined.is_waiting(core) {
                    w.call_on(core, &Op::Consumed(sched));
                }
            }
        }
        (Op::SetSecond(..), _) => pairs_seen(7),
        _ => {}
    }
    true
}

/// With [`LEVELS_TOO`], now and then: a core sets the level of a
/// thread, or the level and the most that go with a SchedContext.
/// Few levels, so that threads share them as well.
fn levels_step(w: &mut World, rng: &mut Rng) -> bool {
    if !LEVELS_TOO.get() || !rng.chance(15) {
        return false;
    }
    let core = rng.below(CORES);
    if w.cored().joined.is_waiting(core) {
        return false;
    }
    let some = |rng: &mut Rng| [0, 1, 2, 63, 1, 2, 64][rng.below(7)];
    let mut lent = false;
    let op = if rng.chance(50) {
        let level = some(rng);
        Op::SetPriority(
            slot_of(w, rng, Kind::Thread),
            level,
            slot_of(w, rng, Kind::Thread),
        )
    } else {
        let sched = slot_of(w, rng, Kind::SchedContext);
        let cap = w.model.slot_view(sched).ok().and_then(|v| v.cap);
        lent = cap.is_some_and(|c| w.model.lent_of(c.obj).is_some());
        let level = some(rng);
        let most = [63, 63, 2, level][rng.below(4)];
        Op::SetSchedPriority(S::sched_control_slot(), sched, level, most)
    };
    let thread = matches!(op, Op::SetPriority(..));
    let went = w.call_on(core, &op);
    let base = if thread { 3 } else { 5 };
    levels_seen(base + usize::from(went != Some(JoinOutcome::Done)));
    if lent && went == Some(JoinOutcome::Done) {
        levels_seen(7);
    }
    true
}

/// The walk's levels were set and did something.
fn levels_were_seen() {
    let seen = LEVELS_SEEN.get();
    println!("levels (a lower one waits, all registers elsewhere, told of a higher, thread set, refused, time set, refused, lent time set): {seen:?}");
    assert!([0, 2, 3, 4, 5, 6].iter().all(|n| seen[*n] > 0), "{seen:?}");
}

/// The walks among three cores again, with levels set at random:
/// the order of every queue, who runs, who is told and every
/// thread's level and most after each step are the model's (kernel
/// spec §8.3).
#[test]
fn levels_among_three_cores_go_alike_in_both() {
    LEVELS_TOO.set(true);
    deadline_walk(false, false, false, (false, false));
    levels_were_seen();
}

/// A higher thread is ready on a core and cannot run there yet,
/// because its registers are still on another core, which waits in a
/// call. The next in the queue is of the level of the thread that
/// runs, which keeps the core: an equal one takes no turn from it.
#[test]
fn an_equal_behind_a_higher_one_that_cannot_run_takes_no_core_alike_in_both() {
    let (mut w, a, _, c, _) = run_world();
    let control = S::sched_control_slot();
    let (first, second, third) = (slot(a, 0), slot(a, 1), slot(c, 3));
    let on = |w: &mut World, time, core| {
        w.cored_mut().on = Some(core);
        Op::Configure(control, time, true)
    };
    for (time, core) in [(slot(a, 3), 1), (slot(c, 4), 2)] {
        let op = on(&mut w, time, core);
        assert_eq!(w.apply(&op), Ok(true));
    }
    w.keep_queues();
    let runs = |w: &World| (0..CORES).map(|n| w.cored().joined.running(n)).collect();
    let ids = [first, second, third].map(|t| Some(object(&w, t)));
    for core in 1..CORES {
        assert!(w.take(core));
    }
    let all: Vec<_> = runs(&w);
    assert_eq!(all, ids);
    // The first gets the higher level, and its time goes to core 1.
    let raise = Op::SetSchedPriority(control, slot(a, 2), 2, 63);
    assert_eq!(by(&mut w, 2, raise), JoinOutcome::Done);
    let moved = on(&mut w, slot(a, 2), 1);
    assert_eq!(by(&mut w, 0, moved), JoinOutcome::Done);
    // It waits in a call, is stopped in it and started again.
    let unmap = Op::Unmap(slot(c, 0));
    assert_eq!(by(&mut w, 0, unmap), JoinOutcome::Waiting);
    assert_eq!(by(&mut w, 2, Op::Suspend(first)), JoinOutcome::Waiting);
    for core in 0..CORES {
        w.serve(core);
    }
    assert_eq!(w.retire(2), Some(JoinOutcome::Done));
    assert_eq!(by(&mut w, 2, Op::Resume(first)), JoinOutcome::Done);
    w.serve(1);
    assert_eq!(w.cored().joined.running(1), ids[1]);
    // The third joins behind it.
    let moved = on(&mut w, slot(c, 4), 1);
    assert_eq!(by(&mut w, 2, moved), JoinOutcome::Done);
    assert!(w.yield_core(2));
    w.serve(1);
    let all: Vec<_> = runs(&w);
    assert_eq!(all, [None, ids[1], None]);
    // The call is over: the first takes core 1 at once.
    assert!(w.retire(0).is_some());
    w.serve(1);
    let all: Vec<_> = runs(&w);
    assert_eq!(all, [None, ids[0], None]);
}

/// The line at an endpoint grows long, of callers and then of
/// receivers, while the levels of those in it change, some are taken
/// out of its middle and the first are served: whoever is first is
/// the same, and so is everyone's place (kernel spec §8.3, step 2).
#[test]
fn many_wait_at_an_endpoint_in_the_order_of_their_levels_alike_in_both() {
    const THREADS: u16 = 7;
    let worlds = steps() / 4000;
    let (mut longest, mut moved, mut met) = (0, 0u64, 0u64);
    for seed in 1..=worlds {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut w = Box::new(World::boot_all(BIG_BITS, true, true, true));
        w.ipc = true;
        let home = (2..CN as u16)
            .map(root)
            .find(|r| w.model.slot_view(*r).unwrap().cap.is_none())
            .unwrap();
        let make = |w: &mut World, kind, dsts: Vec<SlotRef>| {
            let op = Op::Retype {
                untyped: S::BOOT_UNTYPED_SLOT,
                kind,
                bits: 0,
                dsts,
            };
            assert_eq!(w.apply(&op), Ok(true));
        };
        make(&mut w, Kind::CNode, vec![home]);
        let h = object(&w, home);
        make(&mut w, Kind::Endpoint, vec![slot(h, 0)]);
        make(&mut w, Kind::CNode, (1..4).map(|i| slot(h, i)).collect());
        make(&mut w, Kind::AddressSpace, vec![slot(h, 4)]);
        let [threads, times, replies] = [1, 2, 3].map(|i| object(&w, slot(h, i)));
        let each = |c| (0..THREADS).map(|i| slot(c, i)).collect::<Vec<_>>();
        make(&mut w, Kind::Thread, each(threads));
        make(&mut w, Kind::SchedContext, each(times));
        make(&mut w, Kind::Reply, each(replies));
        for i in 0..THREADS {
            let (t, s) = (slot(threads, i), slot(times, i));
            for op in [
                Op::SetSpace(t, slot(h, 4)),
                Op::SetRoot(t, home, 1000),
                Op::BindSched(t, s),
                Op::Configure(S::sched_control_slot(), s, true),
                Op::Resume(t),
            ] {
                assert_eq!(w.apply(&op), Ok(true), "{op:?}");
            }
        }
        let endpoint = A {
            via: None,
            index: 0,
        };
        let mut calls = true;
        for _ in 0..400 {
            let i = rng.below(usize::from(THREADS)) as u16;
            let (t, s) = (slot(threads, i), slot(times, i));
            let who = object(&w, t);
            let before = w.model.waiters(object(&w, slot(h, 0)));
            longest = longest.max(before);
            if before == 0 {
                calls = rng.chance(50);
            }
            let reply = slot(replies, i);
            let waits = matches!(
                w.model.wait_of(who),
                Some(Wait::Calling { .. } | Wait::Receiving { .. })
            );
            let level = [0, 1, 2, 3, 63][rng.below(5)];
            let op = match rng.below(20) {
                0..=8 if calls == rng.chance(95) => {
                    Op::Call(who, endpoint, vec![], vec![], Accept::ANY, 9)
                }
                0..=8 => {
                    let by = A {
                        via: Some(3),
                        index: i,
                    };
                    Op::Recv(who, endpoint, by, vec![], Accept::ANY, 9)
                }
                9..=11 => Op::SetSchedPriority(S::sched_control_slot(), s, level, 63),
                12 | 13 => Op::SetPriority(t, level, t),
                14 => Op::Suspend(t),
                15 => Op::Resume(t),
                16 => Op::UnbindSched(s),
                17 => Op::BindSched(t, s),
                18 => Op::SendNow(slot(h, 0), vec![], 9),
                _ => Op::Reply(reply, vec![]),
            };
            let rank = w.model.priority_of(who);
            let done = w.apply(&op).is_ok();
            let after = w.model.waiters(object(&w, slot(h, 0)));
            let alters = !matches!(op, Op::Suspend(_));
            moved += u64::from(waits && alters && before > 2 && w.model.priority_of(who) != rank);
            met += u64::from(done && before > 2 && after < before && alters);
        }
    }
    println!("longest {longest}, moved {moved}, met {met}");
    assert!(longest >= 6 && moved > worlds && met > worlds);
}

/// A budget ends on a core that still counted on it, after it was
/// given to another thread that waits its turn on another core: that
/// thread has had no turn there that could end, and keeps its place.
#[test]
fn a_budget_another_core_used_up_moves_nobody_in_a_queue_alike_in_both() {
    time_that_two_cores_count_on(false);
}

/// Two cores count on one budget and both run past its end: the bound
/// is on what each of the two adds to what is owed, not on the sum.
#[test]
fn what_two_cores_ran_past_one_budget_is_owed_for_each_alike_in_both() {
    time_that_two_cores_count_on(true);
}

fn time_that_two_cores_count_on(both: bool) {
    let (mut w, a, _, c, d) = run_world();
    let control = S::sched_control_slot();
    let (fourth, fifth) = (slot(d, 4), slot(d, 5));
    let last = slot(d, 6);
    for (kind, dsts) in [
        (Kind::Thread, vec![fourth, fifth]),
        (Kind::SchedContext, vec![last]),
    ] {
        let op = Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind,
            bits: 0,
            dsts,
        };
        assert_eq!(w.apply(&op), Ok(true));
    }
    for op in [
        Op::SetSpace(fourth, slot(a, 4)),
        Op::SetRoot(fourth, slot(a, 5), 1000),
        Op::Resume(fourth),
        Op::SetSpace(fifth, slot(a, 4)),
        Op::SetRoot(fifth, slot(a, 5), 1000),
        Op::BindSched(fifth, last),
    ] {
        assert_eq!(w.apply(&op), Ok(true), "{op:?}");
    }
    let given = slot(a, 3);
    let period = if both { 60 } else { 5 };
    let words = |w: &mut World, time, budget, core| {
        w.cored_mut().on = Some(core);
        match budget {
            0 => Op::Configure(control, time, true),
            _ => Op::ConfigureBudget(control, time, budget, period, core),
        }
    };
    for (time, budget, core) in [(given, 4, 1), (slot(c, 4), 0, 2), (last, 0, 2)] {
        let op = words(&mut w, time, budget, core);
        assert_eq!(w.apply(&op), Ok(true));
    }
    w.keep_queues();
    assert!(w.take(1) && w.take(2));
    let runs = |w: &World, core| w.cored().joined.running(core);
    let id = |w: &World, r| Some(object(w, r));
    assert_eq!(runs(&w, 1), id(&w, slot(a, 1)));
    assert_eq!(runs(&w, 2), id(&w, slot(c, 3)));
    // Its time goes to another thread, on core 2 and behind nobody,
    // and core 1 has yet to hear.
    let unbind = Op::UnbindSched(given);
    assert_eq!(by(&mut w, 0, unbind), JoinOutcome::Waiting);
    assert_eq!(
        by(&mut w, 2, Op::BindSched(fourth, given)),
        JoinOutcome::Done
    );
    let moved = words(&mut w, given, 4, 2);
    assert_eq!(by(&mut w, 2, moved), JoinOutcome::Done);
    assert_eq!(by(&mut w, 2, Op::Resume(fifth)), JoinOutcome::Done);
    let line = |w: &World| [fourth, fifth].map(|t| w.model.turn_of(object(w, t)).unwrap());
    let before = line(&w);
    assert!(before[0] < before[1] && before.map(|t| t.0) == [2, 2]);
    if both {
        w.owe_at_most(3);
        // Core 2's thread goes, and the one with the time runs.
        let gone = by(&mut w, 2, Op::Suspend(slot(c, 3)));
        assert_eq!(gone, JoinOutcome::Done);
        let _ = w.take(2);
        assert_eq!(runs(&w, 2), id(&w, fourth));
        w.advance(20);
        assert!(w.serve(1));
        let time = object(&w, given);
        assert_eq!(w.model.owes(time), Some(3));
        w.serve(2);
        assert_eq!(w.model.owes(time), Some(6));
        assert!(w.model.forgiven() > 6);
        // All of it was run on this one, and it says so.
        assert_eq!(w.model.forgiven_on(time), Some(w.model.forgiven()));
        let said = w.cored().joined.consumed(time).unwrap();
        assert_eq!(said.3, w.model.forgiven());
        assert_eq!(by(&mut w, 2, Op::Consumed(given)), JoinOutcome::Done);
        return;
    }
    // Core 1 ran on it for all of its period, and says so as it stops.
    w.advance(5);
    assert!(w.serve(1));
    assert_eq!(w.model.left_of(object(&w, given)), Some(3));
    assert_eq!(line(&w), before);
}

/// What was run on a context is read from another core while its thread
/// runs. An interrupt on that core is in the first answer and has come
/// off by the second, which is less by that much; and that is what the
/// context is charged in the end.
#[test]
fn time_read_while_it_runs_is_less_by_an_interrupt_and_no_more() {
    let (mut w, a, _, c, _) = run_world();
    let given = slot(a, 3);
    let budget = Op::ConfigureBudget(S::sched_control_slot(), given, 40, 50, 1);
    w.cored_mut().on = Some(1);
    assert_eq!(w.apply(&budget), Ok(true));
    // The reader's core has a thread too, whose time has no end.
    w.cored_mut().on = Some(2);
    let endless = Op::Configure(S::sched_control_slot(), slot(c, 4), true);
    assert_eq!(w.apply(&endless), Ok(true));
    w.keep_queues();
    assert!(w.take(1) && w.take(2));
    let s = object(&w, given);
    let read = |w: &mut World| {
        // The step compares the kernel's answer with the model's.
        assert_eq!(by(w, 2, Op::Consumed(given)), JoinOutcome::Done);
        w.cored().joined.consumed(s).unwrap()
    };
    assert_eq!(read(&mut w), (0, 40, 0, 0, None));
    w.advance(10);
    assert_eq!(read(&mut w), (10, 30, 0, 0, None));
    w.uncount(1, 3);
    assert_eq!(read(&mut w), (7, 33, 0, 0, None));
    assert_eq!(w.model.ran_on(s), Some((0, 0)));
    // The thread is stopped, and its core says what it ran.
    assert_eq!(by(&mut w, 2, Op::UnbindSched(given)), JoinOutcome::Waiting);
    assert!(w.serve(1));
    assert_eq!(w.model.ran_on(s), Some((7, 0)));
}

/// The same where servers run on their callers' time and on
/// reserves: a lend changes no level, and the time that is handed on
/// keeps its turn.
#[test]
fn levels_of_passive_servers_go_alike_in_both() {
    LEVELS_TOO.set(true);
    deadline_walk(false, false, false, (true, true));
    levels_were_seen();
    assert!(LEVELS_SEEN.get()[7] > 0, "{:?}", LEVELS_SEEN.get());
}

/// The same with budgets that end: a turn ends with its budget, and
/// not when a higher thread takes the core.
#[test]
fn levels_and_budgets_go_alike_in_both() {
    LEVELS_TOO.set(true);
    budget_walk();
    levels_were_seen();
}

/// The registers a thread has when it is given these: of the flags
/// it keeps those it may set, and has the two that are always set.
fn registers_made(mut words: [u64; 20]) -> [u64; 20] {
    words[17] = words[17] & 0b1100_1101_0101 | 0b10_0000_0010;
    words
}

fn registers_seen(which: usize) {
    REGISTERS_SEEN.with(|seen| {
        let mut all = seen.get();
        all[which] += 1;
        seen.set(all);
    });
}

thread_local! {
    /// How often each method of an object was made by its trap in
    /// this thread's walks, by the method's number.
    static METHODS_SEEN: std::cell::RefCell<std::collections::BTreeMap<u16, u64>> =
        const { std::cell::RefCell::new(std::collections::BTreeMap::new()) };
    /// How often a trap that was wrong on purpose was refused for
    /// each error, by the error's name, and how often none was made
    /// because nothing the probe judges was wrong.
    static PROBES_SEEN: std::cell::RefCell<std::collections::BTreeMap<&'static str, u64>> =
        const { std::cell::RefCell::new(std::collections::BTreeMap::new()) };
    /// How often a method made by its trap was refused, by the
    /// error's name.
    static METHODS_REFUSED: std::cell::RefCell<std::collections::BTreeMap<&'static str, u64>> =
        const { std::cell::RefCell::new(std::collections::BTreeMap::new()) };
    /// Whether threads without a message buffer ask for answers that
    /// go there ([`World::probe`]).
    static BARE_TOO: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// How many methods made by their traps answered with a word, and
    /// how many in the caller's message buffer, as the model says.
    static METHODS_ANSWERED: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

fn trap_seen(which: usize) {
    TRAPS_SEEN.with(|seen| {
        let mut all = seen.get();
        all[which] += 1;
        seen.set(all);
    });
}

/// The walk with deadlines again, its calls, receives and answers
/// made as traps (review finding C-L-12, half a): the registers set
/// as the ABI says, the kernel's own trap code entered from the
/// threads' trap page, and the model beside it step by step.
#[test]
fn calls_and_receives_made_as_traps_go_alike_in_both() {
    BY_TRAPS.set(true);
    deadline_walk(false, false, false, (false, false));
    let seen = TRAPS_SEEN.get();
    // Methods of objects went by their trap too, each by its own
    // label (review finding C-W-2): mappings taken away, threads
    // stopped and started, time bound and taken back.
    let methods = METHODS_SEEN.with_borrow(Clone::clone);
    // Traps wrong on purpose were refused for a capability that is
    // not found, for a label that is no method of the object, and
    // for the shape of the message.
    let probes = PROBES_SEEN.with_borrow(Clone::clone);
    for refused in [
        "WrongKind",
        "BadMethod",
        "BadArgument",
        "EmptySlot",
        "NoRights",
    ] {
        assert!(probes.get(refused).is_some_and(|n| *n > 0), "{probes:?}");
    }
    // And methods made by their trap on a capability with a right
    // missing were refused for it, as the model says.
    let refused = METHODS_REFUSED.with_borrow(Clone::clone);
    assert!(
        refused.get("NoRights").is_some_and(|n| *n > 0),
        "{refused:?}"
    );
    for method in [
        columen_abi::Method::FrameUnmap,
        columen_abi::Method::ThreadBindSchedContext,
        columen_abi::Method::ThreadResume,
        columen_abi::Method::ThreadSuspend,
        columen_abi::Method::SchedContextUnbind,
    ] {
        assert!(
            methods.get(&method.raw()).is_some_and(|n| *n > 0),
            "{method:?} in {methods:x?}"
        );
    }
    assert!(
        [0, 1, 2, 3, 7, 8, 9, 15, 33, 34]
            .iter()
            .all(|n| seen[*n] > 0),
        "{seen:?}"
    );
}

/// A method of some object, aimed at an object of its kind: those a
/// walk of anything a core can do makes seldom or never.
fn method_op(w: &World, rng: &mut Rng, answers: bool) -> Op {
    let thread = slot_of(w, rng, Kind::Thread);
    let sched = slot_of(w, rng, Kind::SchedContext);
    let control = S::sched_control_slot();
    match rng.below(if answers { 28 } else { 20 }) {
        20 => Op::ReadFaults(thread),
        21 => Op::Consumed(sched),
        22 => Op::Ask(Asked::Interrupts(rng.below(CORES) as u8), control),
        // Mostly of a Reply object that has something to say.
        23 | 24 => {
            let says = w.slots_where(|c| c.is_some_and(|c| c.kind == Kind::Reply));
            let says: Vec<SlotRef> = says
                .into_iter()
                .filter(|s| {
                    let (met, lost) = (w.model.reply_meeting(*s), w.model.reply_lost(*s));
                    met != lost && met.is_ok()
                })
                .collect();
            let reply = rng.pick(&says);
            let reply = reply.unwrap_or_else(|| slot_of(w, rng, Kind::Reply));
            let what = [Asked::Meeting, Asked::Lost][rng.below(2)];
            Op::Ask(what, reply)
        }
        25 => Op::Mint(
            slot_of(w, rng, Kind::Endpoint),
            empty_slot(w, rng),
            any_rights(rng),
            rng.next(),
        ),
        26 | 27 => {
            let stopped = w.slots_where(|c| {
                c.is_some_and(|c| {
                    c.kind == Kind::Thread && w.model.obj_view(c.obj).is_ok_and(|o| !o.started)
                })
            });
            let thread = rng.pick(&stopped).unwrap_or(thread);
            if rng.chance(50) {
                Op::ReadRegisters(thread)
            } else {
                let mut words = [0u64; 20];
                for word in &mut words {
                    *word = rng.next() >> 17;
                }
                if rng.chance(20) {
                    words[16] |= 1 << 47;
                }
                Op::WriteRegisters(thread, words)
            }
        }
        0 | 1 => Op::SetBuffer(thread, slot_of(w, rng, Kind::Frame)),
        2 => Op::SetReserve(thread, Some(sched)),
        3 => Op::SetPriority(
            thread,
            [0, 1, 2, 63, 64][rng.below(5)],
            slot_of(w, rng, Kind::Thread),
        ),
        4 => Op::SetSchedPriority(
            control,
            sched,
            [0, 1, 2, 63, 64][rng.below(5)],
            [63, 63, 2][rng.below(3)],
        ),
        5 | 6 => Op::ConfigureBudget(
            control,
            sched,
            [0, 1, 1000, 3000][rng.below(4)],
            [0, 1000, 4000][rng.below(3)],
            rng.below(CORES) as u8,
        ),
        7 => Op::SetSecond(control, sched, Some(slot_of(w, rng, Kind::SchedContext))),
        8 => Op::MakeDomain(
            untyped_slot(w, rng),
            S::iommu_control_slot(),
            empty_slot(w, rng),
        ),
        9 | 10 => Op::IssueDevice(
            S::iommu_control_slot(),
            rng.below(GROUPS) as u16,
            empty_slot(w, rng),
        ),
        11 => Op::Attach(
            slot_of(w, rng, Kind::DmaDomain),
            slot_of(w, rng, Kind::Device),
        ),
        12 => Op::Detach(
            slot_of(w, rng, Kind::DmaDomain),
            slot_of(w, rng, Kind::Device),
        ),
        13 => Op::Bind(
            slot_of(w, rng, Kind::ExecGrant),
            slot_of(w, rng, Kind::AddressSpace),
            empty_slot(w, rng),
        ),
        14 => Op::BindNotification(
            thread,
            rng.chance(70).then(|| slot_of(w, rng, Kind::Notification)),
        ),
        // Most often a frame that is run, as a page of stubs is.
        16 => {
            let run = w.slots_where(|c| {
                c.is_some_and(|c| {
                    w.mappings()
                        .iter()
                        .any(|(s, _, m)| m.access == Access::Exec && object(w, *s) == c.obj)
                })
            });
            let frame = match rng.pick(&run) {
                Some(frame) if rng.chance(80) => frame,
                _ => slot_of(w, rng, Kind::Frame),
            };
            Op::SetTrapPage(slot_of(w, rng, Kind::AddressSpace), frame, rng.chance(50))
        }
        // A table that is in no space yet put into one, below its
        // first; one made where there is none.
        17 | 18 => {
            let table = |c: columen_model::Cap| c.kind == Kind::PageTable;
            let tables = w.slots_where(|c| c.is_some_and(table));
            let (free, there): (Vec<SlotRef>, Vec<SlotRef>) = tables
                .iter()
                .partition(|s| w.path(object(w, **s)).is_none());
            let at = match rng.pick(&there) {
                Some(t) if rng.chance(50) => TableAt::Under(object(w, t)),
                _ => TableAt::Lower,
            };
            match rng.pick(&free) {
                Some(t) => Op::MapTable(t, slot_of(w, rng, Kind::AddressSpace), at),
                None => Op::Retype {
                    untyped: S::BOOT_UNTYPED_SLOT,
                    kind: Kind::PageTable,
                    bits: 0,
                    dsts: vec![empty_slot(w, rng)],
                },
            }
        }
        15 => Op::PathMoved(rng.below(GROUPS) as u16, rng.chance(60)),
        _ => table_op(w, rng),
    }
}

/// Every method the trap code can make, by its trap (review finding
/// C-W-2): the walk of anything a core can do, in worlds whose
/// threads reach what the world holds. One thread's root is the
/// first CNode, with the control objects and all memory in it, one's
/// the CNode the threads are in, and one's their usual one.
#[test]
fn the_methods_of_every_object_made_by_their_traps_go_alike_in_both() {
    methods_by_their_traps(false);
}

/// The same walk with the methods that answer with words: one word,
/// in the caller's registers, or some in its message buffer. Each says
/// what the model says, to whoever asked and nowhere else.
#[test]
fn what_methods_made_by_their_traps_answer_is_what_the_model_says() {
    PAIRS_TOO.set(true);
    BARE_TOO.set(true);
    methods_by_their_traps(true);
}

fn methods_by_their_traps(answers: bool) {
    const PER_WORLD: u64 = 200;
    let worlds = steps() / 4 / PER_WORLD;
    let only: Option<u64> = std::env::var("COLUMEN_WORLD")
        .ok()
        .and_then(|s| s.parse().ok());
    for seed in (1..=worlds).filter(|s| only.is_none_or(|o| o == *s)) {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        if std::env::var_os("COLUMEN_SHOW_CALLS").is_some() {
            eprintln!("world {seed}");
        }
        // In every other world interrupt handlers can be made, in the
        // rest there is device memory.
        let irq = seed % 2 == 0;
        let booted = World::boot_whole(BIG_BITS, true, true, (!irq).into(), true, false, irq);
        let (mut w, a, _, c, d) = run_world_in(Box::new(booted));
        trap_page(&mut w, a, d, Some(false));
        // The page of stubs where a thread can name it that can name
        // the address space.
        let stubs = Op::Copy(slot(d, 4), slot(c, 5), Rights::ALL);
        assert_eq!(w.apply(&stubs), Ok(true));
        // The capability to the CNode the threads are in.
        let home = w.slot_naming(a).unwrap();
        for (thread, root) in [(slot(a, 0), S::ROOT_CNODE_SLOT), (slot(a, 1), home)] {
            let op = Op::SetRoot(thread, root, 1000);
            assert_eq!(w.apply(&op), Ok(true));
        }
        // Each core has had interrupts of its own.
        if answers {
            for core in 0..CORES as u32 {
                let cost = w.kernel.interrupt_cost(core, None, 7 * u64::from(core) + 5);
                cost.unwrap();
            }
        }
        // Some worlds begin with a message buffer for two threads, so
        // that the methods that answer there have one.
        if answers && seed % 3 == 0 {
            let page = empty_slot(&w, &mut rng);
            let made = Op::Retype {
                untyped: S::BOOT_UNTYPED_SLOT,
                kind: Kind::Frame,
                bits: 0,
                dsts: vec![page],
            };
            if w.apply(&made) == Ok(true) {
                for thread in [slot(a, 0), slot(a, 1)] {
                    assert_eq!(w.apply(&Op::SetBuffer(thread, page)), Ok(true));
                }
            }
        }
        w.cored_mut().traps = true;
        w.cored_mut().serve_first = seed % 2 == 0;
        w.keep_queues();
        if (seed / 2) % 2 == 0 {
            spread(&mut w);
        }
        for _ in 0..PER_WORLD {
            if w.cnodes().is_empty() {
                break;
            }
            let core = rng.below(CORES);
            if rng.chance(55) || w.cored().joined.is_waiting(core) {
                core_step(&mut w, &mut rng);
                continue;
            }
            let op = if irq && rng.chance(50) {
                irq_op(&w, &mut rng)
            } else {
                method_op(&w, &mut rng, answers)
            };
            w.cored_mut().on = Some(rng.below(CORES) as u8);
            w.call_on(core, &op);
        }
        w.settle();
    }
    use columen_abi::Method as M;
    let methods = METHODS_SEEN.with_borrow(Clone::clone);
    let refused = METHODS_REFUSED.with_borrow(Clone::clone);
    eprintln!("{methods:x?} {refused:?}");
    if only.is_some() {
        return;
    }
    // Every method is made by its trap in one walk or the other.
    let with_words = [
        M::ThreadReadRegisters,
        M::ThreadWriteRegisters,
        M::ThreadReadFaults,
        M::SchedContextConsumed,
        M::SchedControlInterruptTime,
        M::ReplyMeeting,
        M::ReplyLost,
        M::CNodeMint,
    ];
    if answers {
        // Asked too by threads that have no buffer for the answer.
        let bare = PROBES_SEEN.with_borrow(|seen| seen.get("NotConfigured").copied());
        eprintln!("asked without a buffer: {bare:?}");
        assert!(bare > Some(10), "{bare:?}");
        let answered = METHODS_ANSWERED.get();
        eprintln!("answered with a word, and in the buffer: {answered:?}");
        assert!(answered.0.min(answered.1) > 100, "{answered:?}");
        for method in with_words {
            assert!(methods.contains_key(&method.raw()), "{method:?}");
        }
        return;
    }
    for method in M::ALL {
        let row = columen_abi::arguments::layout(*method);
        if row.is_some_and(|row| row.words.is_some()) {
            let made = methods.contains_key(&method.raw());
            assert_eq!(made, !with_words.contains(method), "{method:?}");
        }
    }
    // Refused for what only the method itself can find wrong, a
    // device's path that has changed among it; and a thread that
    // took its own last capability by a trap.
    for error in ["Busy", "NoRights", "PathChanged", "RevokeInProgress"] {
        assert!(refused.contains_key(error), "{error} in {refused:?}");
    }
    assert!(TRAPS_SEEN.get()[35] > 0);
}

/// An address space's page of trap stubs registered by the trap
/// (review finding C-W-4). A page is registered once for good and the
/// thread that calls has one, so each world has a second address
/// space for it, and the page has the entry that was asked for, or
/// none.
#[test]
fn a_page_of_trap_stubs_registered_by_its_trap_has_the_entry_asked_for() {
    for dispatch in [false, true] {
        let booted = World::boot_whole(BIG_BITS, true, true, 0, true, true, false);
        let (mut w, a, _, c, d) = run_world_in(Box::new(booted));
        trap_page(&mut w, a, d, Some(false));
        // The first range of memory has room for three tables more if
        // nothing small is made before them.
        let (first, second) = (S::BOOT_UNTYPED_SLOT, S::memory_untyped_slot_of(0));
        let small = slot(c, 2);
        let make = |w: &mut World, untyped, kind, dst| {
            let op = Op::Retype {
                untyped,
                kind,
                bits: 0,
                dsts: vec![dst],
            };
            assert_eq!(w.apply(&op), Ok(true), "{op:?}");
        };
        let home = w.slots_where(|c| c.is_none())[0];
        make(&mut w, small, Kind::CNode, home);
        let e = object(&w, home);
        let at = |i| slot(e, i);
        for i in 0..4 {
            let from = if i == 3 { second } else { first };
            make(&mut w, from, Kind::PageTable, at(i));
        }
        make(&mut w, second, Kind::AddressSpace, at(4));
        let mut place = TableAt::Top;
        for i in 0..4 {
            assert_eq!(w.apply(&Op::MapTable(at(i), at(4), place)), Ok(true));
            place = match i {
                0 => TableAt::Lower,
                _ => TableAt::Under(object(&w, at(i))),
            };
        }
        let leaf = object(&w, at(3));
        for op in [
            // The same page of stubs, run in both spaces.
            Op::Copy(slot(d, 4), at(5), Rights::ALL),
            Op::Endorse(at(5), S::exec_grant_slot(), at(6)),
            Op::Map(at(5), at(4), leaf, Access::Exec, Some(at(6))),
            Op::SetRoot(slot(a, 0), home, 1000),
        ] {
            assert_eq!(w.apply(&op), Ok(true), "{op:?}");
        }
        let space = object(&w, at(4));
        let page = |w: &World| w.headers[&space.0].trap_page(w.kernel.mem()).unwrap();
        assert_eq!(page(&w), None);
        w.cored_mut().traps = true;
        assert!(w.dispatch(0, slot(a, 0)));
        let by_trap = w.cored().by_trap;
        let op = Op::SetTrapPage(at(4), at(5), dispatch);
        assert_eq!(by(&mut w, 0, op), JoinOutcome::Done);
        assert_eq!(w.cored().by_trap, by_trap + 1);
        let entry = page(&w).map(|p| p.dispatch);
        assert_eq!(entry, Some(dispatch.then_some(TRAP_ENTRY)));
    }
}

/// The same with servers that run on their callers' time (kernel
/// spec §6.2b): here an answer takes lent time from a thread that
/// another core runs, so a trap waits for that core, the trap code
/// looks again, and a thread stopped meanwhile does not make its
/// trap.
#[test]
fn passive_servers_whose_calls_are_made_as_traps_go_alike_in_both() {
    BY_TRAPS.set(true);
    deadline_walk(false, false, false, (true, false));
    let seen = TRAPS_SEEN.get();
    named_dead(&[("Reply", 5)]);
    assert!(seen.iter().take(9).all(|n| *n > 0), "{seen:?}");
}

fn deadline_walk(longs: bool, faults: bool, bound: bool, (passive, reserves): (bool, bool)) {
    const PER_WORLD: u64 = 300;
    // Four times the worlds for the walks that lend time: what is
    // rare there (lent time called back to a lender that loses it in
    // the same call) is not met in fewer; nor is a receiver that is
    // unbound while it listens. Eight times for the walk with
    // reserves, where a call refused on a reserve is as rare.
    let worlds = steps() / 16 / PER_WORLD
        * match (reserves && !faults, passive || bound || CAPS_TOO.get()) {
            (true, _) => 8,
            (_, true) => 4,
            _ => 1,
        }
        * if PAIRS_TOO.get() { 4 } else { 1 };
    let only: Option<u64> = std::env::var("COLUMEN_WORLD")
        .ok()
        .and_then(|s| s.parse().ok());
    let (mut timed_out, mut held_timed, mut receiving_timed, mut queued_timed) = (0u64, 0, 0, 0);
    let mut words = 0u64;
    let mut long = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let mut hints = 0u64;
    // Faults: reported from the queue, held by a handler, gone on
    // with nothing told, stopped the thread.
    let mut fault = (0u64, 0u64, 0u64, 0u64);
    // And those that stopped a thread in the middle of a revoke,
    // which ends with it.
    let mut gave_up = 0u64;
    // And the revokes that left a thread's faults unheard.
    let mut forgot = 0u64;
    let mut moved = 0u64;
    let mut away = 0u64;
    let mut behind = 0u64;
    // Receives that only looked, sent callers away and so were
    // preempted and not refused.
    let mut looked = 0u64;
    // `ReplyRecv` that was done: at all, with an answer that went,
    // by a server on lent time that then waits with none, and by one
    // that met its next caller in the same entry and runs on.
    let mut both = (0u64, 0u64, 0u64, 0u64);
    let mut reserve = (0u64, [0u64; 4]);
    let mut forgot_pages = 0u64;
    // Receivers that listened: woken by a signal, answered with bits
    // that were there, met by a caller, unbound while they waited,
    // let go as their notification or their Reply object went,
    // ended by a timer.
    let mut heard = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let mut turns = (0u64, 0u64);
    // States in which a SchedContext was lent to a server without
    // one: at all, through two Reply objects or more, and bound to
    // no thread meanwhile.
    let mut lent = (0u64, 0u64, 0u64);
    // Faults where time is lent: by a thread on lent time, a report
    // that lent the faulter's time to its handler, a report met by a
    // handler on its reserve, a fault while the deadline of the
    // faulter's lender is armed on another core (never: the deadline
    // follows the lent time to the core its holder runs on, C-L-5)
    // and on the faulter's own; and a lender whose deadline ended its
    // call while a thread on its time waited with a fault report.
    let mut fault_lent = [0u64; 6];
    // Answers that carried a capability to a caller that waited for
    // one: at all, after which another slot held a capability, and
    // those that let the caller go with an error.
    let mut answered_with = [0u64; 3];
    // Where calls are made as traps, worlds more in which a
    // capability has one right fewer: the others are as they were
    // before there were these.
    let more = if BY_TRAPS.get() {
        (worlds / 3).max(9)
    } else {
        0
    };
    // Where time is lent, worlds more in which it has budgets that are
    // run out and run past, on lent time and on reserves as well.
    let budgets = if passive || USUAL.get() {
        (worlds / 3).max(9)
    } else {
        0
    };
    for seed in (1..=worlds + more + budgets).filter(|s| only.is_none_or(|o| o == *s)) {
        let less = seed > worlds && seed <= worlds + more;
        let budgeted = seed > worlds + more || PAIRS_TOO.get();
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        // The world of threads that run, with an endpoint and two
        // Reply objects where the walk with time has its
        // notifications: two in the third CNode, which the threads
        // reach through slot 3 of their root, and one in the root.
        // The walk's waits and signals find no notification there,
        // alike in both.
        let (mut w, a, b, c, d) = run_world();
        if BY_TRAPS.get() {
            trap_page(&mut w, a, d, Some(false));
            w.cored_mut().traps = true;
        }
        // One right fewer: each right alone is the one missing in
        // some world.
        let fewer = [Rights::READ, Rights::WRITE, Rights::REVOKE][(seed / 3 % 3) as usize];
        let fewer = Rights::from_bits(Rights::ALL.bits() & !fewer.bits());
        // On the capability to the fourth CNode in the threads' root
        // (a copy put where the first was): what the threads reach
        // through it they reach with less.
        if less && seed % 3 == 0 {
            let (through, room) = (slot(b, 5), slot(c, 5));
            for op in [
                Op::Copy(through, room, fewer),
                Op::Delete(through, 64),
                Op::Move(room, through),
            ] {
                assert_eq!(w.apply(&op), Ok(true), "{op:?}");
            }
        }
        let empty = |w: &World, cnode: ObjId| -> Vec<SlotRef> {
            (0..8)
                .map(|i| slot(cnode, i))
                .filter(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
                .collect()
        };
        let (far, near) = (empty(&w, c), empty(&w, b));
        // Where capabilities travel the walk makes nothing: it uses
        // the endpoint and a Reply object the world has in its root
        // CNode, and the three slots stay free for what travels.
        let caps = CAPS_TOO.get();
        let usual = USUAL.get();
        let free = if caps || usual {
            [slot(b, 0), slot(b, 1), near[near.len() - 1]]
        } else {
            [far[0], far[1], near[near.len() - 1]]
        };
        let rooms = [near[near.len() - 1], far[0], far[1]];
        let through = |s: SlotRef| A {
            via: (s.cnode == c).then_some(3),
            index: s.index,
        };
        let mut bells = free.map(|s| (s, through(s)));
        let mut made = vec![
            (Kind::Endpoint, vec![free[0]]),
            (Kind::Reply, vec![free[1], free[2]]),
        ];
        // With a notification there is room for one Reply object.
        if bound {
            made[1].1.pop();
        }
        if caps {
            made.clear();
        }
        // The usual calls use the endpoint and the Reply object of the
        // world's root as well, and a Reply object that is made.
        if usual {
            made = vec![(Kind::Reply, vec![free[2]])];
            if bound {
                made.clear();
            }
        }
        // One notification, which the walk's waits and signals then
        // do find, most of the time.
        let bell = (free[2], through(free[2]));
        if bound {
            made.push((Kind::Notification, vec![bell.0]));
            bells = [bell, bell, bells[2]];
        }
        for (kind, dsts) in made {
            let make = Op::Retype {
                untyped: S::BOOT_UNTYPED_SLOT,
                kind,
                bits: 0,
                dsts,
            };
            assert_eq!(w.apply(&make), Ok(true));
        }
        let second = if bound || caps { free[1] } else { free[2] };
        let (ep, replies) = (through(free[0]), [free[1], second]);
        // Where the endpoint's capability is put now and then while
        // callers wait: they called through a slot that is empty
        // then, and the receive that comes by the other slot can
        // meet none of them. The world has no slot to spare, so the
        // second Reply object makes room and is made again after:
        // 0 as made, 1 the slot empty, 2 the endpoint there, 3 the
        // endpoint back.
        let spare = free[2];
        let mut hidden = 0u8;
        let mut owned = None;
        if longs {
            // Two threads share the frame the world has mapped; the
            // third has one of its own.
            let own = empty(&w, d)[0];
            let make = Op::Retype {
                untyped: S::BOOT_UNTYPED_SLOT,
                kind: Kind::Frame,
                bits: 0,
                dsts: vec![own],
            };
            assert_eq!(w.apply(&make), Ok(true));
            owned = Some(own);
            let third = (seed % 4 != 0).then_some((slot(c, 3), own));
            let both = [(slot(a, 0), slot(c, 0)), (slot(a, 1), slot(c, 0))];
            for (thread, frame) in both.into_iter().chain(third) {
                assert_eq!(w.apply(&Op::SetBuffer(thread, frame)), Ok(true));
            }
            w.longs = true;
        }
        let threads = [slot(a, 0), slot(a, 1), slot(c, 3)];
        if faults {
            let third = (seed % 3 == 0).then_some(free[0]);
            for (thread, at) in threads
                .into_iter()
                .zip([Some(free[0]), Some(free[0]), third])
            {
                assert_eq!(w.apply(&Op::SetFaultEndpoint(thread, at, 9)), Ok(true));
            }
        }
        if bound {
            for thread in [threads[0], threads[2]] {
                assert_eq!(
                    w.apply(&Op::BindNotification(thread, Some(bell.0))),
                    Ok(true)
                );
            }
        }
        // And on a second capability to one of the two threads that
        // the others' root does not hold, in the slot the fourth
        // CNode has left where the walk has not used it.
        if less && seed % 3 != 0 {
            let (full, room) = (slot(a, (seed % 3 - 1) as u16), slot(d, 6));
            if w.model.slot_view(room).is_ok_and(|v| v.cap.is_none()) {
                assert_eq!(w.apply(&Op::Copy(full, room, fewer)), Ok(true));
                w.lesser = Some((room, full));
            }
        }
        w.cored_mut().serve_first = seed % 2 == 0;
        w.keep_queues();
        // In half the worlds each thread's time is on a core of its
        // own, so that three cores run threads at once (review
        // finding C-W-1); in the rest all time is on core 0 as the
        // world is made, and threads meet on one core.
        if (seed / 2) % 2 == 0 {
            for (k, time) in [slot(a, 2), slot(a, 3), slot(c, 4)].into_iter().enumerate() {
                w.cored_mut().on = u8::try_from(k).ok();
                let op = Op::Configure(S::sched_control_slot(), time, true);
                assert_eq!(w.apply(&op), Ok(true));
            }
            w.cored_mut().on = None;
        }
        if budgeted {
            // What is run past a budget is owed up to a few counts.
            w.owe_at_most(seed % 4);
            for (k, time) in (0u8..).zip([slot(a, 2), slot(a, 3), slot(c, 4)]) {
                let core = if (seed / 2) % 2 == 0 { k } else { 0 };
                let op = Op::ConfigureBudget(S::sched_control_slot(), time, 5, 30, core);
                assert_eq!(w.apply(&op), Ok(true));
            }
        }
        for _ in 0..PER_WORLD {
            if w.cnodes().is_empty() {
                break;
            }
            if levels_step(&mut w, &mut rng) || pairs_step(&mut w, &mut rng) {
                continue;
            }
            let core = rng.below(CORES);
            // One step of a revoke that has more to do: of a frame
            // that three copies are made from, in the slots that are
            // for what travels. The thread that made it calls
            // next, where somebody receives.
            let receives = |t: &ObjId| matches!(w.model.wait_of(*t), Some(Wait::Receiving { .. }));
            if usual
                && caps
                && w.threads().iter().any(receives)
                && w.cored().joined.running(core).is_some()
                && !w.cored().joined.is_waiting(core)
                && rng.chance(12)
            {
                let first = owned.expect("the walk has long messages");
                let [second, third, fourth] = rooms;
                for op in [
                    Op::Delete(second, 1000),
                    Op::Delete(third, 1000),
                    Op::Delete(fourth, 1000),
                    Op::Copy(first, second, Rights::ALL),
                    Op::Copy(first, third, Rights::ALL),
                    Op::Copy(first, fourth, Rights::ALL),
                ] {
                    if !w.cored().joined.is_waiting(core) {
                        w.call_on(core, &op);
                    }
                }
                if !w.cored().joined.is_waiting(core) {
                    // Not as a trap, which has the kernel's own steps
                    // and would do it all.
                    w.cored_mut().traps = false;
                    w.call_on(core, &Op::Revoke(first, 1));
                    w.cored_mut().traps = true;
                    w.call_on(core, &Op::CallUntil(ep, u64::MAX));
                }
                continue;
            }
            let waits_before: Vec<(ObjId, Option<Wait>, bool)> = w
                .threads()
                .into_iter()
                .map(|t| (t, w.model.wait_of(t), w.model.can_run(t)))
                .collect();
            let queued = waits_before
                .iter()
                .any(|(_, was, _)| matches!(was, Some(Wait::Calling { .. })));
            let revoking =
                |w: &World, t: ObjId| w.model.obj_view(t).is_ok_and(|o| o.revoking.is_some());
            let revokers: Vec<ObjId> = w
                .threads()
                .into_iter()
                .filter(|t| revoking(&w, *t))
                .collect();
            let there = |w: &World| w.model.slot_view(bell.0).is_ok_and(|v| v.cap.is_some());
            let counts = |w: &World, t: ObjId| w.model.faults_of(t).map(|(_, n)| n);
            let had: Vec<Option<u32>> = revokers.iter().map(|t| counts(&w, *t)).collect();
            let runner = w.cored().joined.running(core);
            // The time each thread has lent that its deadline may
            // call back, and whether a thread in a fault wait is on
            // that time or has lent it on.
            let lender_of = |w: &World, l: ObjId| match w.model.wait_of(l) {
                Some(Wait::Answering { reply, .. }) => {
                    w.model.lent_through(reply.0).map(|(sc, _)| sc)
                }
                _ => None,
            };
            let fault_waits = |w: &World, f: ObjId| {
                matches!(
                    w.model.wait_of(f),
                    Some(Wait::Calling { fault: true, .. } | Wait::Answering { fault: true, .. })
                )
            };
            let timed_lenders: Vec<ObjId> = w
                .threads()
                .into_iter()
                .filter(|l| {
                    let Some(sc) = lender_of(&w, *l) else {
                        return false;
                    };
                    let on_it = |f: &ObjId| {
                        fault_waits(&w, *f)
                            && (w.model.sched_of(*f) == Some(sc) || lender_of(&w, *f) == Some(sc))
                    };
                    w.model.timer_core(*l).is_some()
                        && !fault_waits(&w, *l)
                        && w.threads().iter().any(on_it)
                })
                .collect();
            let timed_before = w.cored().seen.timed_out;
            let on_reserve = |w: &World, t: ObjId| {
                let sc = w.model.sched_of(t);
                sc.is_some() && sc == w.model.reserve_of(t)
            };
            // A thread on its reserve that receives leaves it as it
            // meets a report, so it is asked before the step.
            let reserved = runner.filter(|t| on_reserve(&w, *t));
            // Where time is lent, a thread on lent time faults more
            // often than the rest: that is what the walk is for.
            let on_lent = runner.is_some_and(|t| {
                let sc = w.model.sched_of(t);
                sc.is_some_and(|sc| w.model.lent_of(sc).is_some())
            });
            let fault_chance = match (passive, on_lent) {
                (true, true) => 45,
                (true, false) => 10,
                _ => 25,
            };
            let reported: Vec<SlotRef> = threads
                .iter()
                .copied()
                .filter(|s| {
                    let t = w.model.slot_view(*s).ok().and_then(|v| v.cap);
                    t.is_some_and(|c| fault_waits(&w, c.obj))
                })
                .collect();
            if REGISTERS_TOO.get()
                && !reported.is_empty()
                && !w.cored().joined.is_waiting(core)
                && rng.chance(12)
            {
                let t = reported[rng.below(reported.len())];
                let op = if rng.chance(50) {
                    Op::ReadRegisters(t)
                } else {
                    let mut words = [0u64; 20];
                    for word in &mut words {
                        *word = rng.next() >> 17;
                    }
                    words[17] = words[17] & 0b1100_1101_0101 | 0b10_0000_0010;
                    Op::WriteRegisters(t, words)
                };
                w.call_for_registers(core, &op);
            } else if faults && rng.chance(fault_chance) && !w.cored().joined.is_waiting(core) {
                let op = match rng.below(40) {
                    _ if passive && on_lent && rng.chance(80) => Op::Faulted,
                    // A revoke of all the memory, a step at a time:
                    // the thread that began it finds no endpoint to
                    // report a fault at.
                    39 => Op::Revoke(S::BOOT_UNTYPED_SLOT, 1),
                    // Its root CNode again, which its faults do not
                    // depend on; and the handler's endpoint revoked:
                    // nobody hears of them from then on (C-F-5).
                    37 => Op::SetRoot(threads[rng.below(3)], slot(a, 5), 1000),
                    38 => Op::Revoke(free[0], 1000),
                    n => match n % 8 {
                        0..=4 => Op::Faulted,
                        5 | 6 => Op::Resume(threads[rng.below(3)]),
                        _ => Op::SetFaultEndpoint(
                            threads[rng.below(3)],
                            [Some(free[0]), None][rng.below(2)],
                            [TRAP_STEPS, 9][rng.below(2)],
                        ),
                    },
                };
                w.cored_mut().on = rng.chance(60).then(|| rng.below(CORES) as u8);
                let heard = |w: &World| {
                    let threads = w.threads().into_iter();
                    let heard = threads.filter(|t| w.model.fault_endpoint(*t).is_some());
                    heard.count()
                };
                let had = heard(&w);
                if let (Op::Faulted, Some(t), true) = (&op, runner, on_lent) {
                    fault_lent[0] += 1;
                    // Who lent it, and where their deadlines are.
                    let sc = w.model.sched_of(t);
                    let timers: Vec<usize> = w
                        .threads()
                        .into_iter()
                        .filter(|l| lender_of(&w, *l) == sc)
                        .filter_map(|l| w.model.timer_core(l).map(usize::from))
                        .collect();
                    fault_lent[3] += u64::from(timers.iter().any(|k| *k != core));
                    fault_lent[4] += u64::from(timers.contains(&core));
                }
                let went = w.call_on(core, &op);
                // A fault's entry waits for no other core: so there
                // is no time in which the faulting core, with queues,
                // has the thread's registers and is not in the
                // kernel under the lock.
                if matches!(op, Op::Faulted) {
                    assert_ne!(went, Some(JoinOutcome::Waiting), "a fault waits");
                    assert!(!w.cored().joined.is_waiting(core), "a fault waits");
                }
                forgot += u64::from(matches!(op, Op::Revoke(..)) && heard(&w) < had);
            } else if passive && rng.chance(4) {
                // Anything else a core may do, mappings made and
                // removed in the servers' address space among it.
                core_step(&mut w, &mut rng);
            } else if passive && rng.chance(26) && !w.cored().joined.is_waiting(core) {
                // Time taken from a thread, most often one that
                // waits to receive, or given to one that has none.
                let is = |kind: Kind| {
                    move |c: Option<columen_model::Cap>| c.is_some_and(|c| c.kind == kind)
                };
                let times = w.slots_where(is(Kind::SchedContext));
                let all = w.slots_where(is(Kind::Thread));
                let waits = |w: &World, s: &SlotRef| {
                    let t = w
                        .model
                        .slot_view(*s)
                        .ok()
                        .and_then(|v| v.cap)
                        .map(|c| c.obj);
                    t.is_some_and(|t| matches!(w.model.wait_of(t), Some(Wait::Receiving { .. })))
                };
                let of = |w: &World, s: &SlotRef| {
                    let t = w
                        .model
                        .slot_view(*s)
                        .ok()
                        .and_then(|v| v.cap)
                        .map(|c| c.obj);
                    let sc = t.and_then(|t| w.model.sched_of(t));
                    times.iter().copied().find(|x| {
                        w.model
                            .slot_view(*x)
                            .ok()
                            .and_then(|v| v.cap)
                            .map(|c| c.obj)
                            == sc
                    })
                };
                let receivers: Vec<SlotRef> =
                    all.iter().copied().filter(|s| waits(&w, s)).collect();
                let theirs = rng.pick(&receivers).and_then(|r| of(&w, &r));
                let out: Vec<SlotRef> = times
                    .iter()
                    .copied()
                    .filter(|x| {
                        let sc = w
                            .model
                            .slot_view(*x)
                            .ok()
                            .and_then(|v| v.cap)
                            .map(|c| c.obj);
                        sc.is_some_and(|sc| w.model.lent_of(sc).is_some())
                    })
                    .collect();
                // A thread that has time lent to it.
                let holder = all.iter().copied().find(|x| {
                    let t = w
                        .model
                        .slot_view(*x)
                        .ok()
                        .and_then(|v| v.cap)
                        .map(|c| c.obj);
                    let sc = t.and_then(|t| w.model.sched_of(t));
                    sc.is_some_and(|sc| w.model.lent_of(sc).is_some())
                });
                let op = match (rng.below(10), theirs, rng.pick(&all), rng.pick(&times)) {
                    // The holder of lent time deleted: the time is
                    // nobody's until its lender's call ends.
                    (8, ..) if holder.is_some() && rng.chance(30) => {
                        Op::Delete(holder.unwrap_or(threads[0]), 1_000_000)
                    }
                    // A reserve given to a thread (any SchedContext
                    // that is free will do), and rarely taken away.
                    (2..=6, _, Some(t), Some(s)) if reserves && rng.chance(95) => {
                        Op::SetReserve(t, Some(s))
                    }
                    (7, _, Some(t), _) if reserves && rng.chance(15) => Op::SetReserve(t, None),
                    // Lent time is nobody's reserve.
                    (1, _, Some(t), _) if reserves && !out.is_empty() => {
                        Op::SetReserve(t, rng.pick(&out))
                    }
                    // Lent time moved to another core: its lenders'
                    // deadlines go with it.
                    (9, ..) if !out.is_empty() => {
                        moved += 1;
                        Op::Configure(S::sched_control_slot(), out[0], true)
                    }
                    (0..=4, Some(s), ..) => Op::UnbindSched(s),
                    (0..=6, _, Some(t), Some(s)) => Op::BindSched(t, s),
                    // Time moved to another core, lent or not.
                    (7 | 8, _, _, Some(s)) => Op::Configure(S::sched_control_slot(), s, true),
                    (_, _, _, Some(s)) => Op::UnbindSched(s),
                    _ => Op::BindNotification(threads[0], None),
                };
                w.cored_mut().on = Some(rng.below(CORES) as u8);
                // A deletion is made by whichever core has a thread
                // to make it.
                let cores = if matches!(op, Op::Delete(..)) {
                    0..CORES
                } else {
                    core..core + 1
                };
                for core in cores {
                    if w.call_on(core, &op).is_some() {
                        break;
                    }
                }
            } else if bound && rng.chance(12) && !w.cored().joined.is_waiting(core) {
                // A signaller that is busy: bits are there before
                // most receives.
                w.cored_mut().on = rng.chance(60).then(|| rng.below(CORES) as u8);
                let signal = if BY_TRAPS.get() {
                    Op::SignalAt(bell.1)
                } else {
                    Op::Signal(bell.0)
                };
                w.call_on(core, &signal);
            } else if bound && rng.chance(12) && !w.cored().joined.is_waiting(core) {
                // Bound to the notification, to a capability that is
                // not one's, or to nothing; now and then a new root,
                // which leaves it.
                let thread = threads[rng.below(3)];
                let op = match rng.below(10) {
                    0..=4 => Op::BindNotification(thread, Some(bell.0)),
                    5 => Op::BindNotification(thread, Some(free[0])),
                    6 => Op::SetRoot(thread, slot(a, 5), 1000),
                    // The notification is taken back from the threads,
                    // or goes from its slot, and the walk makes one
                    // there again when it next comes here.
                    7 if there(&w) => match rng.below(3) {
                        0 => Op::Delete(bell.0, 1000),
                        _ => Op::Revoke(bell.0, 1000),
                    },
                    7 => Op::Retype {
                        untyped: S::BOOT_UNTYPED_SLOT,
                        kind: Kind::Notification,
                        bits: 0,
                        dsts: vec![bell.0],
                    },
                    _ => Op::BindNotification(thread, None),
                };
                w.cored_mut().on = rng.chance(60).then(|| rng.below(CORES) as u8);
                w.call_on(core, &op);
            } else if caps && rng.chance(35) && !w.cored().joined.is_waiting(core) {
                // Capabilities in messages: a call that gives up
                // to three, copies and gifts mixed and now and then
                // the same slot twice; a receive that names up to
                // three of the free slots for those that come; and
                // a free slot emptied for the next.
                let room = rooms.map(through);
                let whole = Give::Copy(Rights::ALL);
                let root = |index| A { via: None, index };
                let pool = [
                    (ep, whole),
                    (through(free[1]), whole),
                    (through(slot(c, 0)), whole),
                    (root(2), Give::Move),
                    (root(4), Give::Move),
                    (root(2), whole),
                    (room[0], Give::Move),
                    (room[1], Give::Move),
                    (room[2], Give::Move),
                    (room[1], whole),
                    // A page table that is installed is not given
                    // away: the refusal comes after the receiver
                    // was asked what it accepts, from the checks of
                    // the handing over itself.
                    (
                        A {
                            via: Some(5),
                            index: 0,
                        },
                        Give::Move,
                    ),
                ];
                let budget = [1, 2, 4, 4, 1000][rng.below(5)];
                // (Among cores the caller is the thread the core runs.)
                let anyone = ObjId(0);
                let full =
                    |w: &World, s: SlotRef| w.model.slot_view(s).is_ok_and(|v| v.cap.is_some());
                let op = match rng.below(13) {
                    0..=3 => {
                        let items = (0..[0, 1, 2, 2, 3, 3][rng.below(6)])
                            .map(|_| pool[rng.below(pool.len())])
                            .collect();
                        let into = vec![room[rng.below(3)]];
                        Op::Call(anyone, ep, items, into, any_accept(&mut rng), budget)
                    }
                    4..=7 => {
                        // The one Reply object is answered through
                        // first if it holds a caller, and the slots
                        // made room in as often as not.
                        let reply = w.model.slot_view(free[1]).ok().and_then(|v| v.cap);
                        if reply.is_some_and(|c| w.model.held_by(c.obj).is_some()) {
                            w.call_on(core, &Op::Reply(free[1], Vec::new()));
                        }
                        for s in rooms {
                            if full(&w, s) && rng.chance(75) {
                                w.call_on(core, &Op::Delete(s, 1000));
                            }
                        }
                        // Three slots, each once, from any of them
                        // on; now and then one of them twice.
                        let first = rng.below(3);
                        let mut into: Vec<A> = (0..[1, 2, 3, 3][rng.below(4)])
                            .map(|i| room[(first + i) % 3])
                            .collect();
                        if rng.chance(8) {
                            into.push(room[first]);
                            into.truncate(3);
                        }
                        Op::Recv(
                            anyone,
                            ep,
                            through(free[1]),
                            into,
                            any_accept(&mut rng),
                            budget,
                        )
                    }
                    8 | 9 => Op::Delete(rooms[rng.below(3)], 1000),
                    // An answer that carries a capability, and the
                    // receive after it.
                    _ => {
                        let item = pool[rng.below(pool.len())].0;
                        let until = [0, u64::MAX, w.model.now() + 3][rng.below(3)];
                        Op::ReplyRecv(through(free[1]), ep, until, Some(item))
                    }
                };
                w.cored_mut().on = rng.chance(60).then(|| rng.below(CORES) as u8);
                // A deadline on the call or the receive: none as
                // often as not, soon, and now and then nought, which
                // no call may have and with which a receive only
                // looks.
                let soon = w.model.now() + rng.below(6) as u64;
                w.cored_mut().until = [
                    u64::MAX,
                    u64::MAX,
                    u64::MAX,
                    u64::MAX,
                    u64::MAX,
                    soon,
                    soon,
                    0,
                ][rng.below(8)];
                // Whom an answer with a capability is for, and what
                // slots hold one.
                let reply = w.model.slot_view(free[1]).ok().and_then(|v| v.cap);
                let caller = reply.and_then(|c| w.model.held_by(c.obj));
                let caller =
                    caller.filter(|c| matches!(w.model.wait_of(*c), Some(Wait::Answering { .. })));
                let had = rooms.map(|s| full(&w, s));
                let went = w.call_on(core, &op);
                w.cored_mut().until = u64::MAX;
                if let (Op::ReplyRecv(.., Some(_)), Some(c), Some(_)) = (&op, caller, went) {
                    if w.model.wait_of(c).is_none() {
                        answered_with[0] += 1;
                        let landed = had != rooms.map(|s| full(&w, s));
                        answered_with[1] += u64::from(landed);
                        // The caller could not take it and is let
                        // go with the error (C-K4-1).
                        let refused = matches!(w.model.answer(c), Some(Err(_)));
                        answered_with[2] += u64::from(refused);
                    }
                }
            } else if !bound
                && !caps
                && (hidden != 0 || queued)
                && rng.chance(match hidden {
                    0 => 3,
                    2 => 25,
                    _ => 40,
                })
                && !w.cored().joined.is_waiting(core)
            {
                let op = match hidden {
                    0 => Op::Delete(spare, 1000),
                    1 => Op::Move(free[0], spare),
                    2 => Op::Move(spare, free[0]),
                    _ => Op::Retype {
                        untyped: S::BOOT_UNTYPED_SLOT,
                        kind: Kind::Reply,
                        bits: 0,
                        dsts: vec![spare],
                    },
                };
                w.cored_mut().on = Some(rng.below(CORES) as u8);
                if w.call_on(core, &op) == Some(JoinOutcome::Done) {
                    hidden = (hidden + 1) % 4;
                }
            } else if rng.chance(45) && !w.cored().joined.is_waiting(core) {
                let now = w.model.now();
                let soon = |rng: &mut Rng| match rng.below(10) {
                    _ if usual && rng.chance(85) => u64::MAX,
                    0 => 0,
                    1 => u64::MAX,
                    _ => now + rng.below(6) as u64,
                };
                // Where callers wait, a receive only looks more often
                // than not: one that cannot be met is sent away by a
                // receive that then has nobody.
                // A server that has a caller most often answers and
                // receives in one, where the calls are the usual ones.
                let serves = usual
                    && w.cored().joined.running(core).is_some_and(|t| {
                        let time = w.model.sched_of(t);
                        time.is_some_and(|sc| w.model.lent_of(sc).is_some())
                    });
                let roll = match rng.below(10) {
                    _ if serves && rng.chance(60) => 8,
                    n => n,
                };
                let op = match roll {
                    0..=3 if hidden != 2 => Op::CallUntil(ep, soon(&mut rng)),
                    0..=7 => {
                        let reply = through(replies[rng.below(2)]);
                        let until = soon(&mut rng);
                        let at = if hidden == 2 { through(spare) } else { ep };
                        let reply = if hidden == 2 {
                            through(replies[0])
                        } else {
                            reply
                        };
                        Op::RecvUntil(at, reply, if queued && until % 2 == 0 { 0 } else { until })
                    }
                    8 if longs && BY_TRAPS.get() => Op::SendAt(ep),
                    8 if longs => Op::SendNow(free[0], Vec::new(), 4),
                    // The answer and the next receive in one entry,
                    // as a server makes them.
                    // Mostly through a Reply object that holds a
                    // caller, where there is one.
                    8 | 9 if passive || usual || rng.chance(50) => {
                        let holds = |r: &&SlotRef| {
                            let cap = w.model.slot_view(**r).ok().and_then(|v| v.cap);
                            cap.is_some_and(|c| w.model.held_by(c.obj).is_some())
                        };
                        let any = replies[rng.below(2)];
                        let by = match replies.iter().find(holds) {
                            Some(r) if rng.chance(70) => *r,
                            _ => any,
                        };
                        // As often as not it only looks, and is
                        // refused when nobody waits.
                        let until = soon(&mut rng);
                        Op::ReplyRecv(
                            through(by),
                            ep,
                            if until % 2 == 0 { 0 } else { until },
                            None,
                        )
                    }
                    _ => Op::Reply(replies[rng.below(2)], Vec::new()),
                };
                w.cored_mut().on = rng.chance(60).then(|| rng.below(CORES) as u8);
                // What a `ReplyRecv` finds: the Reply object holding
                // a caller, and the server on that caller's time.
                let server = w.cored().joined.running(core);
                let serving = match (&op, server) {
                    (Op::ReplyRecv(by, ..), Some(t)) => {
                        let slot = replies.iter().find(|r| through(**r) == *by);
                        let reply = slot.and_then(|r| w.model.slot_view(*r).ok()?.cap);
                        let held = reply.and_then(|c| w.model.held_by(c.obj));
                        let lent = w.model.sched_of(t).and_then(|sc| w.model.lent_of(sc));
                        Some((t, held, lent.is_some()))
                    }
                    _ => None,
                };
                let only_looks = matches!(op, Op::RecvUntil(_, _, until) if until <= now);
                match w.call_on(core, &op) {
                    Some(JoinOutcome::Preempted) if only_looks => looked += 1,
                    Some(JoinOutcome::Done) if serving.is_some() => {
                        let Some((t, held, on_lent)) = serving else {
                            unreachable!()
                        };
                        both.0 += 1;
                        // The answer went, and the receive was made.
                        let answered = held.is_some_and(|c| {
                            !matches!(w.model.wait_of(c), Some(Wait::Answering { .. }))
                        });
                        both.1 += u64::from(answered);
                        // A server that gave its caller's time back
                        // waits for the next with none, or has met
                        // the next and runs on that one's.
                        let waits = matches!(w.model.wait_of(t), Some(Wait::Receiving { .. }));
                        let timeless = w.model.sched_of(t).is_none();
                        both.2 += u64::from(answered && on_lent && waits && timeless);
                        both.3 += u64::from(answered && on_lent && !waits && !timeless);
                    }
                    Some(JoinOutcome::Refused(Error::NotAccepted)) => long.4 += 1,
                    Some(JoinOutcome::Refused(Error::NotConfigured)) => long.5 += 1,
                    _ => {}
                }
            } else {
                clock_step(&mut w, &mut rng, &bells);
            }
            for (t, was, _) in waits_before.iter().filter(|_| bound) {
                let Some(Wait::Receiving {
                    reply,
                    also: Some(_),
                    ..
                }) = was
                else {
                    continue;
                };
                match (w.model.wait_of(*t), w.model.answer(*t)) {
                    // Still receiving: unbound, if it listens no more.
                    (Some(Wait::Receiving { also, .. }), _) => heard.3 += u64::from(also.is_none()),
                    // Met by a caller, whom the Reply object holds.
                    (None, _) if w.model.held_by(reply.0).is_some() => heard.2 += 1,
                    (None, Some(Err(Error::TimedOut))) => heard.5 += 1,
                    // The notification's capabilities were taken back,
                    // the thread's own with them.
                    (None, Some(Err(Error::PeerGone))) if w.model.bound_of(*t).is_none() => {
                        heard.4 += 1;
                    }
                    _ => {}
                }
            }
            // Deadlines that ended a wait with capabilities in it: a
            // caller in the queue with what it offered, which is in
            // its slots still (the slots are compared after every
            // step); a caller a server had met; a receiver that
            // named slots.
            for (t, was, _) in waits_before.iter().filter(|_| caps) {
                let timed = w.model.wait_of(*t).is_none()
                    && w.model.answer(*t) == Some(Err(Error::TimedOut));
                match was {
                    Some(Wait::Calling { items, fault, .. }) if timed && !fault => {
                        trap_seen(if items.iter().any(Option::is_some) {
                            29
                        } else {
                            32
                        });
                    }
                    Some(Wait::Answering { fault, .. }) if timed && !fault => trap_seen(30),
                    Some(Wait::Receiving { into, .. }) if timed => {
                        trap_seen(if into.iter().any(Option::is_some) {
                            31
                        } else {
                            32
                        });
                    }
                    _ => {}
                }
            }
            if w.cored().seen.timed_out > timed_before {
                let ended = |l: &&ObjId| w.model.wait_of(**l).is_none();
                fault_lent[5] += timed_lenders.iter().filter(ended).count() as u64;
            }
            for (t, was, ran) in waits_before {
                let is = |x: Option<Wait>, held: bool| match x {
                    Some(Wait::Calling { fault, .. }) => fault && !held,
                    Some(Wait::Answering { fault, .. }) => fault && held,
                    _ => false,
                };
                let now = w.model.wait_of(t);
                let (queued, held) = (is(was, false), is(was, true));
                if queued && is(now, true) {
                    fault.0 += 1;
                }
                if !held && is(now, true) {
                    let Some(Wait::Answering { reply, .. }) = now else {
                        unreachable!()
                    };
                    fault_lent[1] += u64::from(w.model.lent_through(reply.0).is_some());
                    // Its handler was on its reserve: the thread
                    // whose receive this step was (one that waits
                    // to receive is on no reserve).
                    fault_lent[2] += u64::from(queued && reserved.is_some_and(|h| h != t));
                }
                if !held && !queued && is(now, true) {
                    fault.1 += 1;
                }
                if (queued || held) && now.is_none() && w.model.answer(t).is_none() {
                    fault.2 += u64::from(w.model.can_run(t));
                }
                if ran && was.is_none() && now.is_none() && !w.model.can_run(t) {
                    fault.3 += u64::from(w.model.faults_of(t).is_some_and(|(_, n)| n > 0));
                }
            }
            for (t, had) in revokers.into_iter().zip(had) {
                let stopped = !revoking(&w, t) && !w.model.can_run(t);
                gave_up += u64::from(stopped && counts(&w, t) != had);
            }
            for id in w.headers.keys().copied().collect::<Vec<_>>() {
                let id = ObjId(id);
                let timed = w.model.deadline_of(id).is_some();
                match w.model.wait_of(id) {
                    Some(Wait::Answering { .. }) if timed => held_timed += 1,
                    Some(Wait::Receiving { .. }) if timed => receiving_timed += 1,
                    Some(Wait::Calling { .. }) if timed => queued_timed += 1,
                    _ => {}
                }
            }
        }
        w.settle();
        timed_out += w.cored().seen.timed_out;
        words += w.cored().hw.words;
        long.0 += w.seen.long_copied;
        hints += w.hints;
        long.1 += w.seen.long_from_queue;
        long.2 += w.seen.long_answered;
        long.3 += w.seen.long_shared;
        heard.0 += w.seen.heard_signal;
        heard.1 += w.seen.heard_at_once;
        lent.0 += w.seen.lent;
        lent.1 += w.seen.lent_deep;
        lent.2 += w.seen.lent_unheld;
        away += w.seen.lent_away;
        behind += w.seen.lent_behind;
        reserve.0 += w.seen.reserve_on;
        for (sum, one) in reserve.1.iter_mut().zip(w.seen.reserve_did) {
            *sum += one;
        }
        forgot_pages += {
            let hw = &w.cored().hw;
            hw.forgets + hw.space_forgets
        };
        turns.0 += w.seen.heard_same_core;
        turns.1 += w.seen.heard_in_turn;
    }
    println!("timed out {timed_out}, held {held_timed}, receiving {receiving_timed}, queued {queued_timed}, answers with words {words}");
    println!("long messages (copied, from a queue, answers, in a shared frame, not accepted, no buffer to send from): {long:?}");
    println!("hints to ask, counted in message buffers: {hints}");
    println!("faults (met from the queue, met at once, gone on untold, stopped): {fault:?}, of a revoker {gave_up}");
    println!("faults where time is lent (on lent time, lent to the handler, handler on its reserve, lender's deadline on another core, on the faulter's, a lender timed out over a fault wait): {fault_lent:?}");
    println!("answers with a capability (to a caller that waited, landed, caller let go with an error): {answered_with:?}");
    println!("receivers that listened (signalled, had bits, met, unbound, peer gone, timed out): {heard:?}");
    println!("of those (signalled from the receiver's own core, a caller met while bits waited): {turns:?}");
    println!("states with a SchedContext lent (at all, two deep or more, bound to nobody): {lent:?}, lent time moved {moved}, lent to a thread whose registers were on another core {away}, a queued holder whose lender's deadline was on another core still {behind}, translations forgotten {forgot_pages}");
    println!("threads on their reserve; calls by such a thread (a receive that waited, one that met a caller with time, that on another core, a call refused): {reserve:?}");
    // The walk is among cores (review finding C-W-1).
    if only.is_none() {
        ran_together(25);
    }
    // What the walk of the usual calls is to meet its test says.
    let whole = only.is_none() && !USUAL.get();
    if only.is_none() && passive && !reserves {
        assert!(
            lent.0 > 0
                && lent.1 > 0
                && lent.2 > 0
                && moved > 0
                && away > 0
                && (behind > 0 || faults)
                && forgot_pages > 0,
            "{lent:?}, moved {moved}, away {away}, behind {behind}, forgotten {forgot_pages}"
        );
    }
    // (With faults the walk spends its steps on those.)
    if whole && reserves && !faults {
        assert!(
            reserve.0 > 0 && reserve.1.iter().all(|n| *n > 0) && lent.0 > 0,
            "{reserve:?} {lent:?}"
        );
    }
    if whole && bound {
        assert!(turns.0 > 0 && turns.1 > 0, "{turns:?}");
        assert!(heard.0 > 0 && heard.1 > 0 && heard.2 > 0, "{heard:?}");
        assert!(heard.3 > 0 && heard.4 > 0 && heard.5 > 0, "{heard:?}");
    }
    if whole && faults && passive {
        let [on_lent, lent_on, reserved, elsewhere, here, timed] = fault_lent;
        assert!(on_lent > 0 && lent_on > 0 && here > 0, "{fault_lent:?}");
        assert!(!reserves || reserved > 0, "{fault_lent:?}");
        assert_eq!(elsewhere, 0, "{fault_lent:?}");
        assert!(reserves || timed > 0, "{fault_lent:?}");
    }
    if whole && faults {
        assert!(fault.0 > 0 && fault.1 > 0 && fault.2 > 0 && fault.3 > 0);
        assert!(gave_up > 0 && forgot > 0, "{gave_up} {forgot}");
    }
    if whole && CAPS_TOO.get() {
        assert!(answered_with.iter().all(|n| *n > 0), "{answered_with:?}");
    }
    // (With capabilities the walk spends its steps on those.)
    if whole && longs && !CAPS_TOO.get() {
        assert!(2 * long.0 > worlds && long.1 > 0 && long.2 > 0, "{long:?}");
        assert!(long.3 > 0 && long.0 > long.3, "{long:?}");
        assert!(long.4 > 0 && long.5 > 0, "{long:?}");
        // Callers with deadlines leave servers that have buffers.
        assert!(hints > 20, "{hints}");
    }
    // Every walk answers and receives in one; with passive servers one
    // of them then waits with no time of its own.
    if whole {
        assert!(both.0 > 0 && both.1 > 0, "{both:?}");
        // (The walk with faults spends its steps on those.)
        assert!(!passive || faults || both.2 > 0, "{both:?}");
    }
    // (The walk with a notification has no Reply object to spare.)
    // (Nor does the walk with faults come to it every time.)
    if whole && !bound && !faults && !CAPS_TOO.get() {
        assert!(looked > 0, "no receive that only looked sent a caller away");
    }
    // (The walk with faults spends its steps on those: the two
    // walks before it are held to these counts.)
    if whole && !faults && !bound && !passive && !CAPS_TOO.get() {
        // Answers reached registers with the words of the caller met
        // or of the answer, checked one by one (C-IPC-2 among cores).
        assert!(words > worlds, "{words}");
        assert!(timed_out > worlds, "{timed_out}");
        assert!(held_timed > 0 && receiving_timed > 0 && queued_timed > 0);
    }
}

thread_local! {
    /// The walk with budgets: the words last given to each context
    /// by `SchedControl.Configure`, and how often such words were
    /// given again to a context that had spent some of that budget.
    static SAME_WORDS: std::cell::RefCell<Vec<(SlotRef, u64, u64, u8)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static SAME_AGAIN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// And how often other words went on with what was used of a
    /// budget: with some of it left, and with none.
    static WENT_ON: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
    /// States in which a SchedContext owed less than a budget, and
    /// more; and periods that went by to pay for it.
    static FORGIVEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static OWED: std::cell::Cell<(u64, u64, u64)> = const { std::cell::Cell::new((0, 0, 0)) };
    /// `SchedContext.Consumed` of one that a core runs a thread on and
    /// has yet to count, and of others.
    static CONSUMED: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

/// A step of the walk with budgets: `SchedControl.Configure` with
/// small budgets and periods on any core, a thread that gives up its
/// core, or a step of the walk with time.
fn budget_step(w: &mut World, rng: &mut Rng, bells: &[(SlotRef, A); 3]) -> Option<JoinOutcome> {
    match rng.below(100) {
        // A SchedContext goes, as often as not while it is out of
        // time and on a timer.
        0..=2 => {
            let core = rng.below(CORES);
            let out = w.slots_where(|c| {
                c.is_some_and(|c| {
                    c.kind == Kind::SchedContext && w.model.filled_at(c.obj).is_some()
                })
            });
            let op = match rng.pick(&out) {
                Some(s) => Op::Delete(s, any_budget(rng)),
                None => Op::Delete(slot_of(w, rng, Kind::SchedContext), any_budget(rng)),
            };
            w.call_on(core, &op);
            None
        }
        roll @ 3..=21 => {
            let core = rng.below(CORES);
            if w.cored().joined.is_waiting(core) {
                w.retire(core);
                return None;
            }
            let budget = rng.below(5) as u64;
            let period = budget + rng.below(6) as u64;
            let mut words = (
                slot_of(w, rng, Kind::SchedContext),
                budget,
                period,
                rng.below(CORES) as u8,
            );
            // The same words again, now and then, for a context that
            // has spent some of its budget: they change nothing.
            let spent = SAME_WORDS.with_borrow(|given| {
                given.iter().copied().find(|last| {
                    let cap = w.model.slot_view(last.0).ok().and_then(|v| v.cap);
                    cap.is_some_and(|c| {
                        w.model.slice_of(c.obj) == Some((last.1, last.2))
                            && w.model.left_of(c.obj).is_some_and(|left| left < last.1)
                    })
                })
            });
            // And as often other words, which go on with what is left.
            match (roll, spent) {
                (3..=7, Some(last)) => {
                    words = last;
                    SAME_AGAIN.set(SAME_AGAIN.get() + 1);
                }
                (8..=12, Some(last)) => {
                    words = (last.0, budget.max(1), period.max(1), words.3);
                }
                _ => {}
            }
            SAME_WORDS.with_borrow_mut(|given| {
                given.retain(|last| last.0 != words.0);
                given.push(words);
            });
            let (sched, budget, period, on) = words;
            let op = Op::ConfigureBudget(S::sched_control_slot(), sched, budget, period, on);
            let time = w.model.slot_view(sched).ok().and_then(|v| v.cap);
            let had = time.and_then(|c| w.model.slice_of(c.obj));
            let outcome = w.call_on(core, &op);
            if let Some(time) = time.filter(|_| had != Some((budget, period))) {
                if w.model.slice_of(time.obj) == Some((budget, period)) {
                    let (some, none) = WENT_ON.get();
                    WENT_ON.set(match w.model.left_of(time.obj) {
                        Some(0) if budget != 0 => (some, none + 1),
                        Some(left) if left < budget => (some + 1, none),
                        _ => (some, none),
                    });
                }
            }
            outcome
        }
        22..=28 => {
            w.yield_core(rng.below(CORES));
            None
        }
        29..=31 => {
            w.uncount(rng.below(CORES), 1 + rng.below(2) as u64);
            None
        }
        32..=45 => {
            w.advance(1 + rng.below(2) as u64);
            None
        }
        // A timer whose count has come, most often.
        46..=62 => {
            let now = w.model.now();
            let due: Vec<usize> = (0..CORES)
                .filter(|c| w.cored().joined.armed(*c).is_some_and(|a| a <= now))
                .collect();
            match rng.pick(&due) {
                Some(c) => w.expire(c),
                None => w.halt(rng.below(CORES)),
            };
            None
        }
        _ => {
            clock_step(w, rng, bells);
            None
        }
    }
}

/// `Configure` that leaves a thread none of its budget puts it out of
/// time as the end of that budget would: it gives its revoke up
/// (review findings C-B-3 and C-B-10).
#[test]
fn a_budget_made_less_than_was_used_ends_the_threads_revoke() {
    let (mut w, a, b, c, _) = run_world();
    let free: Vec<SlotRef> = (0..8)
        .flat_map(|i| [slot(c, i), slot(b, i)])
        .filter(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
        .collect();
    let (time, held) = (slot(a, 2), free[0]);
    let control = S::sched_control_slot();
    for op in [
        Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind: Kind::Notification,
            bits: 0,
            dsts: vec![held],
        },
        Op::Copy(held, free[1], Rights::ALL),
        Op::Copy(held, free[2], Rights::ALL),
    ] {
        assert_eq!(w.apply(&op), Ok(true), "{op:?}");
    }
    w.keep_queues();
    let words = |budget| Op::ConfigureBudget(control, time, budget, 1000, 0);
    let t = object(&w, slot(a, 0));
    let on = |w: &mut World| {
        for _ in 0..4 {
            match w.cored().joined.running(0) {
                Some(it) if it == t => return,
                Some(_) => assert!(w.yield_core(0)),
                None => assert!(w.take(0)),
            }
        }
        panic!("core 0 never came to the thread");
    };
    // The thread sets its own time, and is taken again by the new
    // words.
    on(&mut w);
    assert_eq!(by(&mut w, 0, words(9)), JoinOutcome::Done);
    on(&mut w);
    w.advance(5);
    assert_eq!(by(&mut w, 0, Op::Revoke(held, 1)), JoinOutcome::Preempted);
    assert_eq!(w.model.revoker(held), Some(t));
    // Less than there was, and more than was used: the revoke stays.
    assert_eq!(by(&mut w, 0, words(7)), JoinOutcome::Done);
    assert_eq!(w.model.left_of(object(&w, time)), Some(2));
    assert_eq!(w.model.revoker(held), Some(t));
    on(&mut w);
    assert_eq!(by(&mut w, 0, words(3)), JoinOutcome::Done);
    assert_eq!(w.model.left_of(object(&w, time)), Some(0));
    assert_eq!(w.model.revoker(held), None);
    w.settle();
}

/// A thread that goes on on its second SchedContext keeps its revoke;
/// one that is held, since there is nothing in either, gives it up
/// (kernel spec §8.4).
#[test]
fn a_revoke_goes_on_on_the_second_budget_and_ends_with_it() {
    let (mut w, a, b, c, d) = run_world();
    let free: Vec<SlotRef> = (0..8)
        .flat_map(|i| [slot(c, i), slot(b, i)])
        .filter(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
        .collect();
    let (first, held, second) = (slot(a, 2), free[0], slot(d, 4));
    let control = S::sched_control_slot();
    let make = |kind, dst| Op::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind,
        bits: 0,
        dsts: vec![dst],
    };
    for op in [
        make(Kind::Notification, held),
        Op::Copy(held, free[1], Rights::ALL),
        Op::Copy(held, free[2], Rights::ALL),
        make(Kind::SchedContext, second),
    ] {
        assert_eq!(w.apply(&op), Ok(true), "{op:?}");
    }
    w.keep_queues();
    let t = object(&w, slot(a, 0));
    let on = |w: &mut World| {
        for _ in 0..4 {
            match w.cored().joined.running(0) {
                Some(it) if it == t => return,
                Some(_) => assert!(w.yield_core(0)),
                None => assert!(w.take(0)),
            }
        }
        panic!("core 0 never came to the thread");
    };
    for op in [
        Op::ConfigureBudget(control, first, 9, 1000, 0),
        Op::ConfigureBudget(control, second, 3, 1000, 0),
        Op::SetSecond(control, first, Some(second)),
    ] {
        on(&mut w);
        assert_eq!(by(&mut w, 0, op), JoinOutcome::Done);
    }
    on(&mut w);
    w.advance(5);
    assert_eq!(by(&mut w, 0, Op::Revoke(held, 1)), JoinOutcome::Preempted);
    let left = |w: &World, s| w.model.left_of(object(w, s));
    on(&mut w);
    w.advance(4);
    assert!(w.expire(0));
    assert_eq!((left(&w, first), left(&w, second)), (Some(0), Some(3)));
    assert_eq!(w.model.revoker(held), Some(t));
    on(&mut w);
    w.advance(3);
    assert!(w.expire(0));
    assert_eq!((left(&w, first), left(&w, second)), (Some(0), Some(0)));
    assert_eq!(w.model.revoker(held), None);
    w.settle();
}

/// What a thread's own call kept its core waiting for the others is
/// owed in full where its budget ends in that wait, and what a pause
/// of the machine took is not (review finding C-SC-14): with the
/// thread that goes on at the end of its call, and with one that is
/// stopped in the middle of it.
#[test]
fn a_wait_in_a_threads_own_call_is_owed_in_full() {
    for stopped in [false, true] {
        let (mut w, a, _, c, _) = run_world();
        w.keep_queues();
        let time = slot(a, 2);
        let t = object(&w, slot(a, 0));
        let words = Op::ConfigureBudget(S::sched_control_slot(), time, 10, 1000, 0);
        let on = |w: &mut World| {
            for _ in 0..6 {
                match w.cored().joined.running(0) {
                    Some(it) if it == t => return,
                    Some(_) => assert!(w.yield_core(0)),
                    None => assert!(w.take(0)),
                }
            }
            panic!("core 0 never came to the thread");
        };
        // A thread of the first world's other time runs on core 2.
        w.cored_mut().on = Some(2);
        let moved = Op::Configure(S::sched_control_slot(), slot(c, 4), true);
        assert_eq!(by(&mut w, 0, moved), JoinOutcome::Done);
        assert!(w.take(2));
        let next = slot(a, 3);
        let control = S::sched_control_slot();
        let others = Op::ConfigureBudget(control, next, 10, 1000, 0);
        for op in [others, words] {
            on(&mut w);
            assert_eq!(by(&mut w, 0, op), JoinOutcome::Done);
        }
        w.owe_at_most(3);
        on(&mut w);
        w.advance(4);
        assert_eq!(by(&mut w, 0, Op::Unmap(slot(c, 0))), JoinOutcome::Waiting);
        w.advance(30);
        if stopped {
            let stop = Op::Suspend(slot(a, 0));
            assert_eq!(by(&mut w, 2, stop), JoinOutcome::Waiting);
            // Core 0 answers in the middle of its call, and its
            // timer has nothing to say while it waits.
            assert!(w.serve(0));
            assert_eq!(w.model.owes(object(&w, time)), Some(24));
            assert_eq!(w.retire(0), Some(JoinOutcome::Waiting));
            w.advance(70);
        }
        assert!(w.serve(1) && w.serve(2));
        assert_eq!(w.retire(0), Some(JoinOutcome::Done));
        assert_eq!(w.model.owes(object(&w, time)), Some(24));
        assert_eq!(w.model.forgiven(), 0);
        if stopped {
            assert_eq!(w.retire(2), Some(JoinOutcome::Done));
        }
        // The next thread there pays for nothing of it: a pause while
        // it runs costs it the bound.
        let other = Some(object(&w, slot(a, 1)));
        if w.cored().joined.running(0) != other {
            assert!(w.take(0));
        }
        assert_eq!(w.cored().joined.running(0), other);
        w.advance(50);
        assert!(w.expire(0));
        assert_eq!(w.model.owes(object(&w, next)), Some(3));
        assert_eq!(w.model.owes(object(&w, time)), Some(24));
        w.settle();
    }
}

/// A pair by single steps (kernel spec §8.4): a server that is lent it
/// goes on with the caller's turn, on whichever of the two it has;
/// answered when the first has a period again, the caller is back on
/// that; and neither of the two can be a reserve.
#[test]
fn a_turn_is_the_pairs_and_an_answer_brings_the_first_back() {
    let (mut w, a, _, c, d) = run_world();
    let free: Vec<SlotRef> = (0..8)
        .map(|i| slot(c, i))
        .filter(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
        .collect();
    let through = |s: SlotRef| A {
        via: Some(3),
        index: s.index,
    };
    let (first, second) = (slot(a, 2), slot(d, 4));
    for (kind, dst) in [
        (Kind::Endpoint, free[0]),
        (Kind::Reply, free[1]),
        (Kind::SchedContext, second),
    ] {
        let make = Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind,
            bits: 0,
            dsts: vec![dst],
        };
        assert_eq!(w.apply(&make), Ok(true));
    }
    w.keep_queues();
    let (ep, reply) = (through(free[0]), through(free[1]));
    let (client, server) = (object(&w, slot(a, 0)), object(&w, slot(a, 1)));
    let on = |w: &mut World, t: ObjId| {
        for _ in 0..6 {
            match w.cored().joined.running(0) {
                Some(it) if it == t => return,
                Some(_) => assert!(w.yield_core(0)),
                None => assert!(w.take(0)),
            }
        }
        panic!("core 0 never came to the thread");
    };
    let control = S::sched_control_slot();
    let first_words = |budget| Op::ConfigureBudget(control, first, budget, 20, 0);
    for op in [
        first_words(9),
        Op::ConfigureBudget(control, second, 100, 1000, 0),
        Op::SetSecond(control, first, Some(second)),
    ] {
        on(&mut w, client);
        assert_eq!(by(&mut w, 0, op), JoinOutcome::Done);
    }
    for one in [first, second] {
        on(&mut w, server);
        assert_eq!(
            by(&mut w, 0, Op::SetReserve(slot(c, 3), Some(one))),
            JoinOutcome::Refused(columen_model::Error::AlreadyMapped)
        );
    }
    let time = |w: &World, t| w.model.sched_of(t);
    let (one, two) = (object(&w, first), object(&w, second));
    on(&mut w, client);
    w.advance(5);
    assert_eq!(by(&mut w, 0, first_words(5)), JoinOutcome::Done);
    assert_eq!(time(&w, client), Some(two));
    on(&mut w, server);
    let op = Op::RecvUntil(ep, reply, u64::MAX);
    assert_eq!(by(&mut w, 0, op), JoinOutcome::Done);
    on(&mut w, client);
    let op = Op::UnbindSched(slot(a, 3));
    assert_eq!(by(&mut w, 0, op), JoinOutcome::Done);
    // The first has a period again: the server has the pair with it,
    // and runs before the third thread, which was ready first.
    w.advance(20);
    let call = Op::CallUntil(ep, u64::MAX);
    assert_eq!(by(&mut w, 0, call), JoinOutcome::Done);
    assert_eq!(time(&w, server), Some(one));
    if w.cored().joined.running(0).is_none() {
        assert!(w.take(0));
    }
    assert_eq!(w.cored().joined.running(0), Some(server));
    // It uses the first up, and answers when that has a period again.
    w.advance(5);
    assert!(w.expire(0));
    assert_eq!(time(&w, server), Some(two));
    on(&mut w, server);
    w.advance(20);
    let answer = Op::Reply(free[1], vec![]);
    assert_eq!(by(&mut w, 0, answer), JoinOutcome::Done);
    assert_eq!(time(&w, client), Some(one));
    // The link ended, a reserve is linked with neither: the word of
    // the link is the reserve's too (review finding C-SC-13).
    let kept = slot(a, 3);
    for op in [
        Op::SetSecond(control, first, None),
        Op::SetReserve(slot(c, 3), Some(kept)),
    ] {
        on(&mut w, client);
        assert_eq!(by(&mut w, 0, op), JoinOutcome::Done);
    }
    for (one, other) in [(kept, second), (first, kept)] {
        on(&mut w, client);
        assert_eq!(
            by(&mut w, 0, Op::SetSecond(control, one, Some(other))),
            JoinOutcome::Refused(columen_model::Error::AlreadyMapped)
        );
    }
    on(&mut w, client);
    // Nor does the end of a link it is not in take the reserve away.
    let end = Op::SetSecond(control, kept, None);
    assert_eq!(by(&mut w, 0, end), JoinOutcome::Done);
    assert_eq!(
        w.model.reserve_of(object(&w, slot(c, 3))),
        Some(object(&w, kept))
    );
    w.settle();
}

/// A budget raised, lowered and raised again while its period runs:
/// what is left is never above the budget the period began with less
/// what was used, and the last words count whole from the next period
/// (review finding C-B-10).
#[test]
fn a_budget_raised_lowered_and_raised_in_one_period_gives_no_more_alike_in_both() {
    let (mut w, a, ..) = run_world();
    w.keep_queues();
    let time = slot(a, 2);
    let words = |budget| Op::ConfigureBudget(S::sched_control_slot(), time, budget, 1000, 0);
    let t = object(&w, slot(a, 0));
    let on = |w: &mut World| {
        for _ in 0..4 {
            match w.cored().joined.running(0) {
                Some(it) if it == t => return,
                Some(_) => assert!(w.yield_core(0)),
                None => assert!(w.take(0)),
            }
        }
        panic!("core 0 never came to the thread");
    };
    on(&mut w);
    assert_eq!(by(&mut w, 0, words(20)), JoinOutcome::Done);
    on(&mut w);
    let left = |w: &World| w.model.left_of(object(w, time)).unwrap();
    // Each count is one more used of the 20 the period began with.
    let mut used = 0;
    for (budget, leaves) in [(500, 19), (18, 16), (600, 15), (6, 2), (900, 1)] {
        on(&mut w);
        w.advance(1);
        used += 1;
        assert_eq!(by(&mut w, 0, words(budget)), JoinOutcome::Done);
        assert_eq!(left(&w), leaves, "{budget}");
        assert!(left(&w) <= 20 - used);
    }
    on(&mut w);
    w.advance(1);
    assert!(w.expire(0));
    assert_eq!(left(&w), 0);
    w.advance(1000);
    assert!(w.expire(0));
    assert_eq!(left(&w), 900);
    w.settle();
}

/// Budgets beside threads that run from their cores' queues (kernel
/// spec §8.2): contexts are given budgets, periods and cores while
/// their threads run, wait and are stopped; cores charge what their
/// threads ran; budgets end at a timer and at other entries, with
/// the period and before it; contexts out of time are filled by the
/// timer; and after every step each context's budget, what is left
/// of it and until when it is out of time, each core's earliest
/// count, what its timer is to be set for and is set for, and who
/// runs and who is ready are the model's.
#[test]
fn budgets_and_threads_on_queues_go_alike_in_both() {
    budget_walk();
}

/// The same where SchedContexts are linked in pairs, and threads go
/// on on the second as the first is used up (kernel spec §8.4).
#[test]
fn pairs_of_budgets_go_alike_in_both() {
    PAIRS_TOO.set(true);
    LEVELS_TOO.set(true);
    budget_walk();
    let seen = PAIRS_SEEN.get();
    println!("pairs: {seen:?}");
    assert!(
        [0, 1, 2, 5, 6, 7, 8, 9].iter().all(|n| seen[*n] > 100),
        "{seen:?}"
    );
}

/// And where the pairs are lent to servers without time.
#[test]
fn pairs_lent_among_three_cores_go_alike_in_both() {
    PAIRS_TOO.set(true);
    LEVELS_TOO.set(true);
    deadline_walk(false, false, false, (true, false));
    let seen = PAIRS_SEEN.get();
    println!("pairs: {seen:?}, had their turn: {}", HAD_TURN.get());
    assert!(seen.iter().all(|n| *n > 5), "{seen:?}");
    assert!(HAD_TURN.get() > 100, "{}", HAD_TURN.get());
}

fn budget_walk() {
    const PER_WORLD: u64 = 300;
    let worlds = steps() / 8 / PER_WORLD * if PAIRS_TOO.get() { 4 } else { 1 };
    let mut total = CoreSeen::default();
    let (mut out, mut told, mut ran_on_budget) = (0u64, 0u64, 0u64);
    let only: Option<u64> = std::env::var("COLUMEN_WORLD")
        .ok()
        .and_then(|s| s.parse().ok());
    for seed in (1..=worlds).filter(|s| only.is_none_or(|o| o == *s)) {
        let mut rng = Rng(seed.wrapping_mul(0xa24b_aed4_963e_e407) | 1);
        if std::env::var_os("COLUMEN_SHOW_CALLS").is_some() {
            eprintln!("world {seed}");
        }
        let (mut w, bells, _, _) = clock_world();
        w.cored_mut().serve_first = seed % 2 == 0;
        SAME_WORDS.with_borrow_mut(Vec::clear);
        // Every third world owes little of one run past a budget.
        if seed % 3 == 0 {
            w.owe_at_most(seed / 3 % 4);
        }
        w.keep_queues();
        if (seed / 2) % 2 == 0 {
            spread(&mut w);
        }
        for n in 0..PER_WORLD as usize {
            if w.cnodes().is_empty() {
                break;
            }
            if n % 8 == 0 {
                let times = w.slots_where(|c| c.is_some_and(|c| c.kind == Kind::SchedContext));
                let core = n / 8 % CORES;
                if !times.is_empty() && !w.cored().joined.is_waiting(core) {
                    let _ = w.call_on(core, &Op::Consumed(times[n / 24 % times.len()]));
                }
            }
            let empty = |w: &World| -> Vec<bool> {
                (0..OBJS as u16)
                    .map(|s| w.model.filled_at(ObjId(s)).is_some())
                    .collect()
            };
            let before = empty(&w);
            let outcome = if levels_step(&mut w, &mut rng) || pairs_step(&mut w, &mut rng) {
                None
            } else {
                budget_step(&mut w, &mut rng, &bells)
            };
            told += u64::from(outcome == Some(JoinOutcome::Waiting));
            let after = empty(&w);
            out += before
                .iter()
                .zip(&after)
                .filter(|(b, a)| !**b && **a)
                .count() as u64;
            let j = &w.cored().joined;
            ran_on_budget += (0..CORES)
                .filter(|c| j.running(*c).is_some() && j.wants(*c) != j.caps().timer_of(*c as u8))
                .count() as u64;
        }
        w.settle();
        let s = &w.cored().seen;
        total.expired += s.expired;
        total.timed_out += s.timed_out;
        total.filled += s.filled;
        total.expired_idle += s.expired_idle;
        total.retimed += s.retimed;
        total.halted += s.halted;
        total.uncounted += s.uncounted;
    }
    println!(
        "{total:?}; out of time {out}, told {told}, steps with a budget running {ran_on_budget}"
    );
    if only.is_none() {
        assert!(total.filled * 2 > worlds && out > worlds, "{total:?} {out}");
        assert!(told > 0 && ran_on_budget > worlds, "{told} {ran_on_budget}");
        assert!(total.timed_out > 0 && total.expired_idle > 0, "{total:?}");
        // Counts were left out of a budget's charge.
        // (With levels fewer steps are left for it.)
        let least = if LEVELS_TOO.get() { 0 } else { worlds / 10 };
        assert!(total.uncounted > least, "{total:?}");
    }
    ran_together(35);
    let again = SAME_AGAIN.get();
    println!("the same words again for a budget partly spent: {again}");
    assert!(only.is_some() || again > worlds / 4, "{again}");
    let (some, none) = WENT_ON.get();
    println!("other words for a budget partly used, with some left: {some}, with none: {none}");
    assert!(only.is_some() || (some > worlds / 8 && none > worlds / 8));
    let (live, still) = CONSUMED.get();
    println!("time read of a context a core runs on: {live}, of others: {still}");
    assert!(only.is_some() || live.min(still) > worlds / 8);
    let (part, whole, passed) = OWED.get();
    println!("owed less than a budget: {part}, more: {whole}, periods gone by for it: {passed}");
    assert!(only.is_some() || (part.min(whole) > worlds / 8 && passed > worlds / 8));
    let gone = FORGIVEN.get();
    println!("run past budgets and owed by nobody, at most in one world: {gone}");
    assert!(only.is_some() || gone > 0);
    named_dead(&[("core's block", 35)]);
}

/// The walk of every call among three cores with queues, and time in
/// it at a low rate: the calls that remove, wait for the other cores
/// and answer meet waits with deadlines and timers that fire (review
/// of the clock in the kernel code, point 5).
#[test]
fn every_call_among_three_cores_meets_deadlines_alike_in_both() {
    const PER_WORLD: u64 = 400;
    let worlds = steps() / 16 / PER_WORLD;
    let mut total = CoreSeen::default();
    for seed in 1..=worlds {
        let mut rng = Rng(seed.wrapping_mul(0xd1b5_4a32_d192_ed03) | 1);
        let (mut w, bells, _, _) = clock_world();
        w.cored_mut().serve_first = seed % 2 == 0;
        w.keep_queues();
        if (seed / 2) % 2 == 0 {
            spread(&mut w);
        }
        for _ in 0..PER_WORLD {
            if w.cnodes().is_empty() {
                break;
            }
            if rng.chance(12) {
                clock_step(&mut w, &mut rng, &bells);
            } else {
                core_step(&mut w, &mut rng);
            }
        }
        w.settle();
        let s = &w.cored().seen;
        total.expired += s.expired;
        total.timed_out += s.timed_out;
        total.retimed += s.retimed;
    }
    println!("{total:?}");
    assert!(total.timed_out > 0 && total.expired > 0, "{total:?}");
    ran_together(120);
}

/// A Device taken back with a handler on every vector of every core:
/// the handlers count against the record's room like mappings, so the
/// revoke is made in pieces, each answered by every core and the
/// IOMMU before the next, and in the end no handler is bound, no
/// vector names one and the table has no entry.
#[test]
fn a_device_revoked_with_many_handlers_unbinds_them_a_record_at_a_time() {
    let (mut w, first, second) = irq_world();
    let (device, bell) = (slot(first, 0), slot(first, 1));
    let control = w.model.irq_control_slot().unwrap();
    // The world has one, entry 0 on core 1.
    let mut handlers = vec![slot(first, 2)];
    for (index, core) in [(1, 1), (2, 0), (3, 0), (4, 2), (5, 2)] {
        let dst = slot(second, u16::from(index));
        let issue = Op::IssueHandler {
            control,
            untyped: S::BOOT_UNTYPED_SLOT,
            device,
            span: (index, 1),
            core,
            dst,
        };
        assert_eq!(by(&mut w, 0, issue), JoinOutcome::Done);
        assert_eq!(
            by(&mut w, 0, Op::SetNotification(dst, bell)),
            JoinOutcome::Done
        );
        handlers.push(dst);
    }
    // Every vector is taken.
    let one_more = Op::IssueHandler {
        control,
        untyped: S::BOOT_UNTYPED_SLOT,
        device,
        span: (6, 1),
        core: 1,
        dst: slot(second, 6),
    };
    assert_eq!(
        by(&mut w, 0, one_more),
        JoinOutcome::Refused(Error::NoVector)
    );
    // As many on their way as the machine holds at once.
    let mut flying = 0;
    for index in 0..6 {
        flying += u32::from(w.fire(0, index));
    }
    assert!(flying >= 2);
    let mut rounds = 0;
    loop {
        rounds += 1;
        assert!(rounds <= 6);
        assert_eq!(
            by(&mut w, 0, Op::Revoke(device, 1000)),
            JoinOutcome::Waiting
        );
        let r = w.kernel.record(0).unwrap();
        assert!(usize::from(r.entries) <= columen_model::RECORD_ROOM);
        match w.settle_one(0) {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!(rounds, 3, "six handlers, two to a record");
    assert_eq!(w.cored().seen.retired_preempted, 2);
    for h in handlers {
        assert_eq!(w.model.irq_of(object(&w, h)), None);
    }
    for index in 0..6 {
        assert!(!w.fire(0, index) && !w.cached_fire(0, index));
    }
    // The interrupts that were on their way arrive at nobody's vector
    // or an unbound handler, never at the notification again.
    let before = w.cored().seen.arrived_delivered;
    for core in 0..CORES {
        for vector in 0..VECTORS {
            w.arrive(core, vector);
        }
    }
    assert_eq!(w.cored().seen.arrived_delivered, before);
}

/// The handler's copy as the last capability to its Device: whoever
/// issued the Device deletes its own capability, and the copy is the
/// only one left (no other handler can be bound then, each holds a
/// copy). Deleting the handler ends the Device in the same call,
/// which only takes it out of its domain: one record, the group
/// issued again when the IOMMU has answered.
#[test]
fn a_handlers_copy_that_is_the_last_capability_takes_the_device_with_it() {
    let (mut w, first, second) = irq_world();
    let (device, handler) = (slot(first, 0), slot(first, 2));
    let device_object = object(&w, device);
    assert_eq!(by(&mut w, 0, Op::Delete(device, 100)), JoinOutcome::Done);
    assert!(w.headers.contains_key(&device_object.0));
    assert!(w.fire(0, 0));
    assert_eq!(
        by(&mut w, 0, Op::Delete(handler, 100)),
        JoinOutcome::Waiting
    );
    assert!(!w.headers.contains_key(&device_object.0));
    assert!(!w.fire(0, 0));
    let again = Op::IssueDevice(S::iommu_control_slot(), 0, slot(second, 0));
    assert_eq!(by(&mut w, 1, again.clone()), JoinOutcome::Busy);
    assert!(w.settle_one(0).unwrap());
    assert_eq!(by(&mut w, 1, again), JoinOutcome::Done);
    assert!(w.arrive(1, 0));
    assert_eq!(w.cored().seen.arrived_delivered, 0);
}

/// The page the kernel publishes (review finding C-T-10): in the
/// kernel's memory as in the model it is read by whoever holds a
/// capability to it and written, run, sealed or reached by a device
/// by nobody; revoked, its copies go and it stays; with its last
/// capability it goes, and no untyped object gains its memory.
#[test]
fn a_published_page_is_read_and_nothing_else_in_both() {
    let mut w = Box::new(World::boot_published());
    let at = |cnode, index| SlotRef { cnode, index };
    // The page's capability has the root CNode's last free slot but
    // one: an address space with its four tables, a DMA domain with
    // its top table and the CNodes they are in go into the other.
    let u = S::BOOT_UNTYPED_SLOT;
    let make = |w: &mut World, kind, dsts: Vec<SlotRef>| {
        w.apply(&Op::Retype {
            untyped: u,
            kind,
            bits: 0,
            dsts,
        })
        .unwrap();
    };
    let free = (0..1u16 << SLOT_COUNT_BITS)
        .map(root)
        .find(|r| w.model.slot_view(*r).is_ok_and(|v| v.cap.is_none()))
        .unwrap();
    make(&mut w, Kind::CNode, vec![free]);
    let second = object(&w, free);
    make(
        &mut w,
        Kind::PageTable,
        (0..4).map(|i| at(second, i)).collect(),
    );
    make(&mut w, Kind::CNode, vec![at(second, 4)]);
    let third = object(&w, at(second, 4));
    make(&mut w, Kind::AddressSpace, vec![at(third, 4)]);
    let space = at(third, 4);
    let chain = [
        TableAt::Top,
        TableAt::Lower,
        TableAt::Under(object(&w, at(second, 1))),
        TableAt::Under(object(&w, at(second, 2))),
    ];
    for (i, place) in chain.into_iter().enumerate() {
        w.apply(&Op::MapTable(at(second, i as u16), space, place))
            .unwrap();
    }
    w.apply(&Op::MakeDomain(u, S::iommu_control_slot(), at(second, 5)))
        .unwrap();
    make(&mut w, Kind::PageTable, vec![at(second, 6)]);
    w.apply(&Op::MapTable(at(second, 6), at(second, 5), TableAt::Top))
        .unwrap();
    let page = w.model.published().unwrap();
    let slot = (0..1u16 << SLOT_COUNT_BITS)
        .map(root)
        .find(|r| {
            let cap = w.model.slot_view(*r).ok().and_then(|v| v.cap);
            cap.is_some_and(|c| c.obj == page)
        })
        .unwrap();
    let domain = at(second, 5);
    let last = object(&w, at(second, 3));
    let header = w.kernel.cap(w.slot_at(slot)).unwrap().unwrap().object;
    assert_eq!(header.at().raw(), PUBLISHED_HEADER);
    assert_eq!(header.is_published(w.kernel.mem()), Ok(true));
    assert_eq!(header.parent(w.kernel.mem(), KEYS), Ok(None));
    assert_eq!(header.body(w.kernel.mem()).unwrap().raw(), PUBLISHED_PAGE);

    // Written, run, sealed, a device's, the page of trap stubs: none.
    let grant = S::exec_grant_slot();
    assert_eq!(
        w.apply(&Op::Map(slot, space, last, Access::Write, None)),
        Err("WrongKind")
    );
    assert_eq!(
        w.apply(&Op::Map(slot, space, last, Access::Exec, Some(grant))),
        Err("WrongKind")
    );
    assert_eq!(w.apply(&Op::Seal(slot)), Err("WrongKind"));
    assert_eq!(
        w.apply(&Op::SetTrapPage(space, slot, false)),
        Err("WrongKind")
    );
    assert_eq!(
        w.apply(&Op::Endorse(slot, grant, at(third, 7))),
        Err("WrongKind")
    );
    let domain_last = object(&w, at(second, 6));
    assert_eq!(
        w.apply(&Op::Map(slot, domain, domain_last, Access::Read, None)),
        Err("WrongKind")
    );
    // Nothing is made of it.
    assert_eq!(
        w.apply(&Op::Retype {
            untyped: slot,
            kind: Kind::Frame,
            bits: 0,
            dsts: vec![at(third, 6)],
        }),
        Err("WrongKind")
    );

    // Read, through the capability and through a copy of it.
    assert_eq!(
        w.apply(&Op::Map(slot, space, last, Access::Read, None)),
        Ok(true)
    );
    let copy = at(third, 6);
    assert_eq!(w.apply(&Op::Copy(slot, copy, Rights::READ)), Ok(true));
    assert_eq!(
        w.apply(&Op::Map(copy, space, last, Access::Read, None)),
        Ok(true)
    );

    // The kernel writes it: the version is odd for no reader, two
    // more each time, and the words are where a reader looks.
    let word = |w: &World, n: u64| {
        let at = Phys::new(PUBLISHED_PAGE).unwrap().word(n).unwrap();
        w.kernel.mem().load(at).unwrap()
    };
    assert_eq!((word(&w, 0), word(&w, 1)), (0, 0));
    w.kernel.publish(&[7, 8, 9]).unwrap();
    w.model.publish().unwrap();
    assert_eq!(
        [
            word(&w, 0),
            word(&w, 1),
            word(&w, 2),
            word(&w, 3),
            word(&w, 4)
        ],
        [2, 7, 8, 9, 0]
    );
    w.kernel.publish(&[1]).unwrap();
    w.model.publish().unwrap();
    assert_eq!([word(&w, 0), word(&w, 1), word(&w, 2)], [4, 1, 8]);
    // More words than the page has after the first are refused, and
    // nothing is written.
    assert!(w.kernel.publish(&[0; 512]).is_err());
    assert_eq!(word(&w, 0), 4);

    // Revoked, the copy and its mapping go and the page stays.
    assert_eq!(w.apply(&Op::Revoke(slot, 100)), Ok(true));
    assert_eq!(w.model.published(), Some(page));
    assert_eq!(header.is_published(w.kernel.mem()), Ok(true));
    // With the last capability it goes; the kernel then publishes
    // nothing, and the page's memory is as it was left.
    assert_eq!(w.apply(&Op::Delete(slot, 100)), Ok(true));
    assert_eq!(w.model.published(), None);
    assert_eq!(w.model.publish(), Err(Error::NotConfigured));
    assert!(w.kernel.publish(&[5]).is_err());
    assert_eq!(w.kernel.published(), Ok(None));
    assert_eq!([word(&w, 0), word(&w, 1)], [4, 1]);
}

/// A thread's message buffer (kernel spec §6.1.3) by hand: set, set
/// again, refused for what is no buffer, counted as a writer of the
/// frame so that nothing seals it, and given back by a revoke from
/// above and by the thread's end. After each call the thread's third
/// slot and the frame's counts are the model's.
#[test]
fn a_message_buffer_is_set_kept_and_lost_alike_in_both() {
    let (mut w, a, _, c, d) = run_world_in(Box::new(World::boot_inner(
        BIG_BITS, true, true, true, false,
    )));
    let at = |cnode, index| SlotRef { cnode, index };
    let (thread, frame) = (at(a, 0), at(c, 0));
    let (t, f) = (object(&w, thread), object(&w, frame));
    let free: Vec<SlotRef> = [c, d]
        .into_iter()
        .flat_map(|cnode| (0..CN as u16).map(move |i| at(cnode, i)))
        .filter(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
        .collect();
    assert!(free.len() >= 4, "{free:?}");
    let writers = |w: &World| w.model.frame_writers(f).unwrap();
    // The world maps the frame to write already.
    assert_eq!(writers(&w), 1);
    assert_eq!(w.apply(&Op::SetBuffer(thread, frame)), Ok(true));
    assert_eq!((w.model.thread_buffer(t), writers(&w)), (Some(f), 2));
    assert_eq!(w.apply(&Op::Seal(frame)), Err("MappingConflict"));
    assert_eq!(w.apply(&Op::SetBuffer(thread, frame)), Ok(true));
    assert_eq!(writers(&w), 2);
    // Not through a capability that only reads, nor one that only
    // writes; not an address space; not a thread that is none.
    for (n, rights) in [Rights::READ, Rights::WRITE].into_iter().enumerate() {
        assert_eq!(w.apply(&Op::Copy(frame, free[n], rights)), Ok(true));
        assert_eq!(w.apply(&Op::SetBuffer(thread, free[n])), Err("NoRights"));
    }
    assert_eq!(w.apply(&Op::SetBuffer(thread, at(a, 4))), Err("WrongKind"));
    assert_eq!(w.apply(&Op::SetBuffer(frame, frame)), Err("WrongKind"));
    assert_eq!(w.apply(&Op::SetBuffer(thread, free[2])), Err("EmptySlot"));
    // A larger frame is none, and a sealed one.
    for (bits, dst) in [(13, free[2]), (0, free[3])] {
        let make = Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind: Kind::Frame,
            bits,
            dsts: vec![dst],
        };
        assert_eq!(w.apply(&make), Ok(true));
    }
    assert_eq!(w.apply(&Op::SetBuffer(thread, free[2])), Err("WrongKind"));
    assert_eq!(w.apply(&Op::Seal(free[3])), Ok(true));
    assert_eq!(w.apply(&Op::SetBuffer(thread, free[3])), Err("Sealed"));
    assert_eq!((w.model.thread_buffer(t), writers(&w)), (Some(f), 2));
    // A revoke from above takes the thread's copy with the others.
    assert_eq!(w.apply(&Op::Revoke(frame, 99)), Ok(true));
    assert_eq!((w.model.thread_buffer(t), writers(&w)), (None, 1));
    // Set through a copy, it outlives the copy and goes with the
    // thread.
    assert_eq!(w.apply(&Op::Copy(frame, free[0], Rights::ALL)), Ok(true));
    assert_eq!(w.apply(&Op::SetBuffer(thread, free[0])), Ok(true));
    assert_eq!(w.apply(&Op::Delete(free[0], 9)), Ok(true));
    assert_eq!((w.model.thread_buffer(t), writers(&w)), (Some(f), 2));
    assert_eq!(w.apply(&Op::Unmap(frame)), Ok(true));
    assert_eq!(w.apply(&Op::Seal(frame)), Err("MappingConflict"));
    let mut left = 50;
    while w.model.obj_view(t).unwrap().kind.is_some() {
        left -= 1;
        assert!(left > 0, "the thread does not end");
        w.apply(&Op::Delete(thread, 9)).unwrap();
    }
    assert_eq!(writers(&w), 0);
    assert_eq!(w.apply(&Op::Seal(frame)), Ok(true));
}

/// What the buffer walks count.
#[derive(Default, Debug)]
struct Buffers {
    set: u64,
    replaced: u64,
    lost: u64,
    refused: std::collections::BTreeMap<&'static str, u64>,
    sealed_refused: u64,
}

impl Buffers {
    fn note(&mut self, had: bool, has: bool, answer: Option<Answer>) {
        match answer {
            Some(Ok(_)) => {
                self.set += 1;
                self.replaced += u64::from(had);
            }
            Some(Err(e)) => *self.refused.entry(e).or_default() += 1,
            None => self.lost += u64::from(had && !has),
        }
    }
}

fn buffers_of(w: &World) -> Vec<(ObjId, Option<ObjId>)> {
    w.threads()
        .into_iter()
        .map(|t| (t, w.model.thread_buffer(t)))
        .collect()
}

/// Message buffers set at random among every other call, without
/// cores: threads and frames made and destroyed, frames mapped,
/// sealed and revoked. After each call each thread's third slot and
/// each frame's count of writers are the model's.
#[test]
fn message_buffers_come_and_go_alike_in_both() {
    const PER_WORLD: u64 = 300;
    let worlds = steps() / 8 / PER_WORLD;
    let mut seen = Buffers::default();
    for seed in 1..=worlds {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let (mut w, ..) = run_world_in(Box::new(World::boot_inner(
            BIG_BITS, true, true, true, false,
        )));
        for _ in 0..PER_WORLD {
            if w.cnodes().is_empty() {
                break;
            }
            let before = buffers_of(&w);
            let had = |t: ObjId| before.iter().any(|(b, f)| *b == t && f.is_some());
            if rng.chance(25) {
                let thread = slot_of(&w, &mut rng, Kind::Thread);
                let frame = slot_of(&w, &mut rng, Kind::Frame);
                let t = w
                    .model
                    .slot_view(thread)
                    .ok()
                    .and_then(|v| v.cap)
                    .map(|c| c.obj);
                let answer = w.apply(&Op::SetBuffer(thread, frame));
                seen.note(t.is_some_and(had), true, Some(answer));
            } else {
                let op = plain_op(&w, &mut rng);
                let answer = w.apply(&op);
                if matches!(op, Op::Seal(s) if answer == Err("MappingConflict")
                && w.model.slot_view(s).ok().and_then(|v| v.cap).is_some_and(|c| {
                    before.iter().any(|(_, f)| *f == Some(c.obj))
                })) {
                    seen.sealed_refused += 1;
                }
                for (t, f) in buffers_of(&w) {
                    seen.note(had(t), f.is_some(), None);
                }
                // A thread that is gone lost its buffer with itself.
                let now = buffers_of(&w);
                for (t, f) in &before {
                    if f.is_some() && !now.iter().any(|(n, _)| n == t) {
                        seen.lost += 1;
                    }
                }
            }
        }
    }
    eprintln!("{worlds} worlds: {seen:?}");
    if steps() >= 400_000 {
        assert!(
            seen.set > worlds && seen.replaced > 0 && seen.lost > 0,
            "{seen:?}"
        );
        for e in ["NoRights", "WrongKind", "RevokeInProgress"] {
            assert!(
                seen.refused.contains_key(e),
                "never refused with {e}: {seen:?}"
            );
        }
    }
}

/// The same among three cores beside the joined model: a buffer set
/// while records of removed mappings are unanswered, and lost to a
/// revoke another core works on.
#[test]
fn three_cores_set_message_buffers_alike_in_both() {
    const PER_WORLD: u64 = 300;
    let worlds = steps() / 16 / PER_WORLD;
    let mut seen = Buffers::default();
    let mut busy = 0u64;
    for seed in 1..=worlds {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        // Every other world has a sealed page that is run.
        let mut w = if seed % 2 == 0 {
            trap_world(Some(true)).0
        } else {
            run_world().0
        };
        for _ in 0..PER_WORLD {
            if w.cnodes().is_empty() {
                break;
            }
            let before = buffers_of(&w);
            let had = |t: ObjId| before.iter().any(|(b, f)| *b == t && f.is_some());
            let core = rng.below(CORES);
            if rng.chance(25) && !w.cored().joined.is_waiting(core) {
                let thread = slot_of(&w, &mut rng, Kind::Thread);
                let frame = slot_of(&w, &mut rng, Kind::Frame);
                let t = w
                    .model
                    .slot_view(thread)
                    .ok()
                    .and_then(|v| v.cap)
                    .map(|c| c.obj);
                match w.call_on(core, &Op::SetBuffer(thread, frame)) {
                    Some(JoinOutcome::Done) => seen.note(t.is_some_and(had), true, Some(Ok(true))),
                    Some(JoinOutcome::Refused(e)) => {
                        seen.note(false, false, Some(Err(model_error_name(e))));
                    }
                    Some(JoinOutcome::Busy) => busy += 1,
                    _ => {}
                }
            } else {
                core_step(&mut w, &mut rng);
                for (t, f) in buffers_of(&w) {
                    seen.note(had(t), f.is_some(), None);
                }
            }
        }
        w.settle();
    }
    eprintln!("{worlds} worlds: {seen:?}, busy {busy}");
    if steps() >= 400_000 {
        assert!(seen.set > worlds && seen.lost > 0, "{seen:?}");
        assert!(seen.refused.contains_key("Sealed"), "{seen:?}");
        assert!(
            busy > 0,
            "no buffer set while a removed mapping to run lingered"
        );
    }
}

/// Long messages without cores, among every other call (kernel spec
/// §6.1.3): threads call, receive, answer and send as in
/// `threads_wait_meet_and_answer_alike_in_both`, each with a message
/// buffer at first, two of them the same frame, and buffers are set
/// again and lost to deletes and revokes on the way. Every other
/// message a thread sends has words beyond the registers. After each
/// call every buffer holds what the harness says from who met whom.
#[test]
fn long_messages_go_from_buffer_to_buffer_alike_in_both() {
    const PER_WORLD: u64 = 200;
    let worlds = (steps() / 4) / PER_WORLD;
    let mut long = (0u64, 0u64, 0u64, 0u64);
    let mut refused: HashMap<&'static str, u64> = HashMap::new();
    for seed in 1..=worlds {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let (mut w, a, b, c) = wait_world();
        let own = [c, b, a]
            .into_iter()
            .flat_map(|cnode| (0..CN as u16).map(move |i| slot(cnode, i)))
            .find(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
            .unwrap();
        let make = Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind: Kind::Frame,
            bits: 0,
            dsts: vec![own],
        };
        assert_eq!(w.apply(&make), Ok(true));
        for (thread, frame) in [
            (slot(a, 0), slot(c, 0)),
            (slot(a, 1), slot(c, 0)),
            (slot(c, 3), own),
        ] {
            assert_eq!(w.apply(&Op::SetBuffer(thread, frame)), Ok(true));
        }
        w.longs = true;
        for _ in 0..PER_WORLD {
            let live = |c: &ObjId| !w.model.obj_view(*c).unwrap().dying;
            if !w.cnodes().iter().any(live) {
                break;
            }
            // Who sends and answers where the call does not say.
            w.sender = rng.pick(&w.threads());
            let op = if rng.chance(4) {
                Op::SetBuffer(
                    slot_of(&w, &mut rng, Kind::Thread),
                    slot_of(&w, &mut rng, Kind::Frame),
                )
            } else {
                any_op(&w, &mut rng)
            };
            let sends = matches!(
                op,
                Op::Call(..) | Op::SendNow(..) | Op::SendAt(..) | Op::Reply(..)
            );
            if let (true, Err(e)) = (sends, w.apply(&op)) {
                *refused.entry(e).or_default() += 1;
            }
        }
        long.0 += w.seen.long_copied;
        long.1 += w.seen.long_from_queue;
        long.2 += w.seen.long_answered;
        long.3 += w.seen.long_shared;
    }
    println!("long messages (copied, from a queue, answers, in a shared frame): {long:?}; refused {refused:?}");
    if steps() >= 400_000 {
        assert!(long.0 > worlds / 4 && long.1 > 0 && long.2 > 0, "{long:?}");
        assert!(long.3 > 0 && long.0 > long.3, "{long:?}");
        for name in ["NotAccepted", "NotConfigured"] {
            assert!(refused.contains_key(name), "never refused with {name}");
        }
    }
}

thread_local! {
    /// Long answers to fault reports, where the thread that faulted
    /// has a buffer that is not the answerer's.
    static LONG_TO_FAULT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// An answer to a fault report with more words than the registers
/// hold reaches no buffer: the thread that faulted finds its
/// registers and its buffer as they were, and goes on with no answer
/// (kernel spec §4.3a). The handler answers every report, and every
/// other answer is long; after each step the buffers hold what the
/// harness says, which for the faulter's is what it held before.
#[test]
fn a_long_answer_to_a_fault_report_leaves_the_faulters_buffer_as_it_was() {
    let (mut w, a, _, c, d) = run_world();
    let empty = |w: &World, cnode: ObjId| -> Vec<SlotRef> {
        (0..8)
            .map(|i| slot(cnode, i))
            .filter(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
            .collect()
    };
    let (far, own) = (empty(&w, c), empty(&w, d));
    let free = [far[0], far[1], own[0], own[1]];
    let through = |s: SlotRef| A {
        via: Some(3),
        index: s.index,
    };
    let kinds = [Kind::Endpoint, Kind::Reply, Kind::Frame, Kind::Frame];
    for (kind, dst) in kinds.into_iter().zip(&free) {
        let make = Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind,
            bits: 0,
            dsts: vec![*dst],
        };
        assert_eq!(w.apply(&make), Ok(true));
    }
    let (ep, reply) = (through(free[0]), through(free[1]));
    let (faulter, handler) = (slot(a, 0), slot(a, 1));
    let f = object(&w, faulter);
    for op in [
        Op::SetBuffer(faulter, free[2]),
        Op::SetBuffer(handler, free[3]),
        Op::SetFaultEndpoint(faulter, Some(free[0]), 9),
    ] {
        assert_eq!(w.apply(&op), Ok(true), "{op:?}");
    }
    w.longs = true;
    LONG_TO_FAULT.set(0);
    assert!(w.dispatch(1, handler));
    assert_eq!(
        by(&mut w, 1, Op::RecvUntil(ep, reply, u64::MAX)),
        JoinOutcome::Done
    );
    for round in 0..6 {
        if w.cored().joined.running(0).is_none() {
            assert!(w.dispatch(0, faulter), "round {round}");
        }
        assert_eq!(by(&mut w, 0, Op::Faulted), JoinOutcome::Done);
        w.settle();
        assert!(
            matches!(
                w.model.wait_of(f),
                Some(Wait::Answering { fault: true, .. })
            ),
            "round {round}: {:?} {:?}",
            w.model.wait_of(f),
            w.model.wait_of(object(&w, handler))
        );
        if w.cored().joined.running(1).is_none() {
            assert!(w.dispatch(1, handler), "round {round}");
        }
        // The harness makes every other message long: here every
        // other answer is.
        if round % 2 == 0 {
            w.messages |= 1;
        }
        by(&mut w, 1, Op::ReplyRecv(reply, ep, u64::MAX, None));
        w.settle();
        assert_eq!(w.model.wait_of(f), None, "round {round}");
        assert!(w.model.answer(f).is_none() && w.model.can_run(f));
    }
    let long = LONG_TO_FAULT.get();
    println!("long answers to fault reports: {long}");
    assert!(long >= 2, "{long}");
}

/// The hint that says "ask now" (kernel spec §6.2d). A server with a
/// message buffer, and time of its own, takes a caller whose deadline
/// then comes: the hint word of its buffer is one more. An answered
/// caller counts nothing. And where the server has another buffer by
/// the time its caller leaves, the hint goes to that one and the
/// memory of the old, which is another thread's buffer by then, a
/// frame made anew in the same place, is left as it was (review
/// finding C-IPC-7): the kernel finds the buffer
/// when it writes and remembers no frame from the meeting.
#[test]
fn a_caller_that_leaves_unanswered_counts_in_the_buffer_its_server_has_then() {
    let (mut w, a, _, c, d) = run_world();
    let empty = |w: &World, cnode: ObjId| -> Vec<SlotRef> {
        (0..8)
            .map(|i| slot(cnode, i))
            .filter(|s| w.model.slot_view(*s).is_ok_and(|v| v.cap.is_none()))
            .collect()
    };
    let (far, own) = (empty(&w, c), empty(&w, d));
    // The old buffer is the only object of a small untyped object
    // of its own, so that its memory can be made into another frame.
    let (small, old, new) = (far[0], far[1], own[0]);
    let boot = S::BOOT_UNTYPED_SLOT;
    for (untyped, kind, bits, dst) in [
        (boot, Kind::Untyped, 13, small),
        (small, Kind::Frame, 0, old),
        (boot, Kind::Frame, 0, new),
    ] {
        let make = Op::Retype {
            untyped,
            kind,
            bits,
            dsts: vec![dst],
        };
        assert_eq!(w.apply(&make), Ok(true), "{kind:?}");
    }
    let (client, server) = (slot(a, 0), slot(a, 1));
    let (t1, t2) = (object(&w, client), object(&w, server));
    assert_eq!(w.apply(&Op::SetBuffer(server, old)), Ok(true));
    let (first, second) = (object(&w, old), object(&w, new));
    let hint = u64::from(columen_abi::buffer::HINT);
    let place = |w: &World, frame: ObjId| {
        let body = w.headers[&frame.0].body(w.kernel.mem()).unwrap();
        body.word(hint).unwrap()
    };
    let word = |w: &World, at: Phys| columen_core::Mem::load(w.kernel.mem(), at).unwrap();
    let (at_first, at_second) = (place(&w, first), place(&w, second));
    let control = S::sched_control_slot();
    let reply = slot(object(&w, slot(a, 5)), 1);
    w.keep_queues();
    w.cored_mut().on = Some(1);
    let put = Op::Configure(control, slot(a, 3), true);
    assert_eq!(by(&mut w, 0, put), JoinOutcome::Done);
    w.cored_mut().on = None;
    assert!(w.take(1));
    assert_eq!(w.cored().joined.running(1), Some(t2));
    // The core comes to run the thread, which is in its queue or
    // will be: whatever it runs yields, and a core that found
    // nothing is woken.
    let bring = |w: &mut World, core: usize, thread: ObjId| {
        for _ in 0..4 {
            match w.cored().joined.running(core) {
                Some(t) if t == thread => return,
                Some(_) => assert!(w.yield_core(core)),
                None => assert!(w.take(core) || (w.halt(core) && w.serve(core))),
            }
        }
        panic!("core {core} never ran the thread");
    };
    // The server receives and the client's call meets it; the
    // server is on its core again.
    let meet = |w: &mut World, until: u64| {
        let receive = Op::RecvUntil(here(0), here(1), u64::MAX);
        assert_eq!(by(w, 1, receive), JoinOutcome::Done);
        bring(w, 0, t1);
        assert_eq!(by(w, 0, Op::CallUntil(here(0), until)), JoinOutcome::Done);
        assert_eq!(w.model.taker_of(object(w, reply)), Some(t2));
        bring(w, 1, t2);
    };
    // 1. The deadline comes: one hint.
    assert_eq!(word(&w, at_first), 0);
    let now = w.model.now();
    meet(&mut w, now + 10);
    w.advance(10);
    assert!(w.expire(0) || (w.halt(0) && w.expire(0)));
    assert_eq!(w.model.wait_of(t1), None);
    assert_eq!((word(&w, at_first), w.model.hinted(first)), (1, 1));
    // 2. An answer: none.
    let now = w.model.now();
    meet(&mut w, now + 10);
    assert_eq!(
        by(&mut w, 1, Op::Reply(reply, Vec::new())),
        JoinOutcome::Done
    );
    assert_eq!((word(&w, at_first), w.model.hinted(first)), (1, 1));
    // 3. Another buffer between the meeting and the departure, and
    //    the old frame gone: the new one has the hint, and the
    //    memory where the old one was is not written.
    let now = w.model.now();
    meet(&mut w, now + 10);
    assert_eq!(by(&mut w, 1, Op::SetBuffer(server, new)), JoinOutcome::Done);
    assert_eq!(by(&mut w, 1, Op::Delete(old, 100)), JoinOutcome::Done);
    assert!(w.model.obj_view(first).unwrap().kind.is_none());
    // The old memory is a frame again, another object in the same
    // place, and the third thread's message buffer.
    let again = Op::Retype {
        untyped: small,
        kind: Kind::Frame,
        bits: 0,
        dsts: vec![old],
    };
    assert_eq!(by(&mut w, 1, again), JoinOutcome::Done);
    let other = slot(c, 3);
    assert_eq!(by(&mut w, 1, Op::SetBuffer(other, old)), JoinOutcome::Done);
    let theirs = object(&w, old);
    assert_eq!(w.model.thread_buffer(object(&w, other)), Some(theirs));
    assert_eq!(place(&w, theirs), at_first);
    let was = word(&w, at_first);
    assert_eq!(was, 0);
    w.advance(10);
    assert!(w.expire(0) || (w.halt(0) && w.expire(0)));
    assert_eq!(w.model.wait_of(t1), None);
    assert_eq!(word(&w, at_first), was, "the new owner's memory");
    assert_eq!(w.model.hinted(theirs), 0);
    assert_eq!((word(&w, at_second), w.model.hinted(second)), (1, 1));
    w.settle();
}

thread_local! {
    /// Steps of this test's worlds with cores, and those after which
    /// two cores or more ran threads (review finding C-W-1).
    static TOGETHER: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

/// Every SchedContext's time on a core of its own, in turn, so that
/// the cores run threads at once (review finding C-W-1). The walks
/// with queues do it in half their worlds; in the rest all time is
/// where the world put it, and threads meet on one core.
fn spread(w: &mut World) {
    let times = w.slots_where(|c| c.is_some_and(|c| c.kind == Kind::SchedContext));
    for (k, time) in times.into_iter().enumerate() {
        w.cored_mut().on = u8::try_from(k % CORES).ok();
        let op = Op::Configure(S::sched_control_slot(), time, true);
        assert_eq!(w.apply(&op), Ok(true), "{op:?}");
    }
    w.cored_mut().on = None;
}

/// The walk was among cores: after more than `floor` in a thousand
/// of its steps two cores or more ran threads.
fn ran_together(floor: u64) {
    let (steps, two) = TOGETHER.get();
    println!("steps after which two cores or more ran threads: {two} of {steps}");
    assert!(two * 1000 > steps * floor, "{two} of {steps}");
    let (most, which) = MOST_WORK.get();
    println!("the most work of an entry: {most} words, {which}, of {MOST_ENTRY_WORDS}");
    assert!(most > 100, "{most}");
}

/// Memory lent and taken back: every object made from `chunk` goes
/// with one revoke of it, whatever outside still names one, and the
/// range is whole at once: half of it and half of the rest can be
/// handed out. `spare` are two empty slots.
fn taken_back(w: &mut World, chunk: SlotRef, bits: u8, spare: [SlotRef; 2]) {
    let mut rounds = 0;
    while w.apply(&Op::Revoke(chunk, 3)) == Ok(false) {
        rounds += 1;
        assert!(rounds < 200, "the revoke does not end");
    }
    for (into, less) in spare.into_iter().zip([1, 2]) {
        let part = Op::Retype {
            untyped: chunk,
            kind: Kind::Untyped,
            bits: bits - less,
            dsts: vec![into],
        };
        assert_eq!(w.apply(&part), Ok(true), "the range is not whole");
    }
    assert_eq!(w.apply(&Op::Revoke(chunk, 100)), Ok(true));
}

/// One object of the kind, from the memory in the slot.
fn made_from(w: &mut World, untyped: SlotRef, kind: Kind, dst: SlotRef) {
    let op = Op::Retype {
        untyped,
        kind,
        bits: 0,
        dsts: vec![dst],
    };
    assert_eq!(w.apply(&op), Ok(true), "{op:?}");
}

/// Where an object's header is, and when it was made.
fn place_and_birth(w: &World, at: SlotRef) -> (u64, u64) {
    let id = object(w, at);
    (
        w.headers[&id.0].at().raw(),
        w.model.obj_view(id).unwrap().born,
    )
}

/// How big the lent range of the tests below is.
const LENT_BITS: u8 = 14;

/// What outside a lent range names an object in it, for everything a
/// thread, an endpoint or a Reply object can name (kernel spec
/// §3.4b): each link is made, the range is taken back with one
/// revoke, the link is gone, and an object of the same kind made in
/// the same place is not what the old link led to.
#[test]
#[allow(clippy::too_many_lines)]
fn no_thread_keeps_a_name_into_memory_that_was_taken_back() {
    // Three threads outside, `a` and `c` with what they are made of,
    // `b` their root; the lent range in `c5`, and what is made from
    // it in `b5`, where the threads can name it.
    let world = || {
        let (mut w, a, b, c) = wait_world();
        let chunk = slot(c, 5);
        let op = Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind: Kind::Untyped,
            bits: LENT_BITS,
            dsts: vec![chunk],
        };
        assert_eq!(w.apply(&op), Ok(true));
        (w, a, b, c, chunk)
    };
    let direct = |index| A { via: None, index };
    let end = |w: &mut World, b, c| taken_back(w, slot(c, 5), LENT_BITS, [slot(b, 5), slot(c, 6)]);
    let recv = |t, ep, reply| Op::Recv(t, direct(ep), direct(reply), vec![], Accept::ANY, 9);
    let call = |t, ep| Op::Call(t, direct(ep), vec![], vec![], Accept::ANY, 9);

    // An endpoint: a caller and a receiver that wait there.
    for calls in [true, false] {
        let (mut w, a, b, c, chunk) = world();
        let (ep, t) = (slot(b, 5), object(&w, slot(a, 0)));
        made_from(&mut w, chunk, Kind::Endpoint, ep);
        let was = place_and_birth(&w, ep);
        let op = if calls { call(t, 5) } else { recv(t, 5, 1) };
        w.apply(&op).unwrap();
        assert!(w.model.wait_of(t).is_some());
        end(&mut w, b, c);
        assert_eq!(w.model.wait_of(t), None);
        made_from(&mut w, chunk, Kind::Endpoint, ep);
        let now = place_and_birth(&w, ep);
        assert!(was.0 == now.0 && was.1 != now.1);
        // Nobody waits at the new one.
        let other = object(&w, slot(a, 1));
        assert_eq!(w.apply(&Op::SendNow(ep, vec![], 9)), Err("NotReady"));
        w.apply(&recv(other, 5, 1)).unwrap();
        assert!(matches!(
            w.model.wait_of(other),
            Some(Wait::Receiving { .. })
        ));
    }

    // A Reply object that holds a caller: the call ends. One that a
    // receiver named when it began to wait: no caller is given to it.
    {
        let (mut w, a, b, c, chunk) = world();
        let (server, client) = (object(&w, slot(a, 0)), object(&w, slot(a, 1)));
        made_from(&mut w, chunk, Kind::Reply, slot(b, 5));
        let was = place_and_birth(&w, slot(b, 5));
        w.apply(&recv(server, 0, 5)).unwrap();
        w.apply(&call(client, 0)).unwrap();
        assert!(matches!(
            w.model.wait_of(client),
            Some(Wait::Answering { .. })
        ));
        end(&mut w, b, c);
        assert_eq!(w.model.wait_of(client), None);
        made_from(&mut w, chunk, Kind::Reply, slot(b, 5));
        assert_eq!(was.0, place_and_birth(&w, slot(b, 5)).0);
        assert_eq!(w.model.held_by(object(&w, slot(b, 5))), None);
        assert_eq!(
            w.apply(&Op::Reply(slot(b, 5), vec![])),
            Err("ReplyUsed"),
            "an answer went to a caller of the Reply object before"
        );
    }
    {
        let (mut w, a, b, c, chunk) = world();
        let (server, client) = (object(&w, slot(a, 0)), object(&w, slot(a, 1)));
        made_from(&mut w, chunk, Kind::Reply, slot(b, 5));
        w.apply(&recv(server, 0, 5)).unwrap();
        end(&mut w, b, c);
        // Whether or not the receiver waits on, it takes no caller
        // with the object that is gone.
        w.apply(&call(client, 0)).unwrap();
        assert!(matches!(
            w.model.wait_of(client),
            Some(Wait::Calling { .. })
        ));
    }

    // A notification: a thread that waits at it, and one that is
    // bound to it and listens there in a receive.
    {
        let (mut w, a, b, c, chunk) = world();
        let (bell, t) = (slot(b, 5), object(&w, slot(a, 0)));
        made_from(&mut w, chunk, Kind::Notification, bell);
        w.apply(&Op::Wait(t, direct(5), true)).unwrap();
        assert!(w.model.wait_of(t).is_some());
        end(&mut w, b, c);
        assert_eq!(w.model.wait_of(t), None);
        made_from(&mut w, chunk, Kind::Notification, bell);
        // The answer is whether the signal woke a waiter.
        assert_eq!(w.apply(&Op::Signal(bell)), Ok(false));
        assert_eq!(w.model.bits_of(object(&w, bell)), 1, "a waiter took it");
    }
    {
        let (mut w, a, b, c, chunk) = world();
        let (bell, thread) = (slot(b, 5), slot(a, 0));
        let t = object(&w, thread);
        made_from(&mut w, chunk, Kind::Notification, bell);
        assert_eq!(w.apply(&Op::BindNotification(thread, Some(bell))), Ok(true));
        w.apply(&recv(t, 0, 1)).unwrap();
        assert_eq!(w.model.waiter_of(object(&w, bell)), Some(t));
        end(&mut w, b, c);
        // The thread's own went with it, and the receive is told.
        assert_eq!((w.model.wait_of(t), w.model.bound_of(t)), (None, None));
        made_from(&mut w, chunk, Kind::Notification, bell);
        w.apply(&recv(t, 0, 1)).unwrap();
        assert_eq!(w.apply(&Op::Signal(bell)), Ok(false));
        assert_eq!(w.model.bits_of(object(&w, bell)), 1, "a receiver took it");
    }

    // Time: bound to a thread, kept as its reserve, and lent on by a
    // caller to a server that has none.
    {
        let (mut w, a, b, c, chunk) = world();
        let (time, thread) = (slot(b, 5), slot(a, 0));
        let t = object(&w, thread);
        made_from(&mut w, chunk, Kind::SchedContext, time);
        assert_eq!(w.apply(&Op::UnbindSched(slot(a, 2))), Ok(true));
        assert_eq!(w.apply(&Op::BindSched(thread, time)), Ok(true));
        end(&mut w, b, c);
        assert_eq!(w.model.sched_of(t), None);
        made_from(&mut w, chunk, Kind::SchedContext, time);
        assert_eq!(w.model.sched_of(t), None);
        assert_eq!(w.apply(&Op::BindSched(thread, slot(a, 2))), Ok(true));
    }
    {
        let (mut w, a, b, c, chunk) = world();
        let (time, thread) = (slot(b, 5), slot(a, 0));
        let t = object(&w, thread);
        made_from(&mut w, chunk, Kind::SchedContext, time);
        let control = S::sched_control_slot();
        assert_eq!(w.apply(&Op::Configure(control, time, true)), Ok(true));
        assert_eq!(w.apply(&Op::SetReserve(thread, Some(time))), Ok(true));
        assert!(w.model.reserve_of(t).is_some());
        end(&mut w, b, c);
        assert_eq!(w.model.reserve_of(t), None);
        made_from(&mut w, chunk, Kind::SchedContext, time);
        assert_eq!(w.model.reserve_of(t), None);
        assert_eq!(w.apply(&Op::Configure(control, time, true)), Ok(true));
        assert_eq!(w.apply(&Op::SetReserve(thread, Some(time))), Ok(true));
    }
    {
        let (mut w, a, b, c, chunk) = world();
        let time = slot(b, 5);
        let (server, client) = (object(&w, slot(a, 0)), object(&w, slot(a, 1)));
        made_from(&mut w, chunk, Kind::SchedContext, time);
        let control = S::sched_control_slot();
        assert_eq!(w.apply(&Op::Configure(control, time, true)), Ok(true));
        assert_eq!(w.apply(&Op::UnbindSched(slot(a, 3))), Ok(true));
        assert_eq!(w.apply(&Op::BindSched(slot(a, 1), time)), Ok(true));
        w.apply(&recv(server, 0, 1)).unwrap();
        assert_eq!(w.apply(&Op::UnbindSched(slot(a, 2))), Ok(true));
        w.apply(&call(client, 0)).unwrap();
        assert_eq!(w.model.sched_of(server), Some(object(&w, time)));
        end(&mut w, b, c);
        // The call ends, and neither has the time.
        assert_eq!(w.model.wait_of(client), None);
        assert_eq!(w.model.sched_of(server), None);
        assert_eq!(w.model.sched_of(client), None);
        assert_eq!(w.model.lent_through(object(&w, slot(b, 1))), None);
    }

    // What a thread runs in, looks its addresses up in, and has its
    // long messages in.
    for kind in [Kind::AddressSpace, Kind::CNode, Kind::Frame] {
        let (mut w, a, b, c, chunk) = world();
        let (it, thread) = (slot(b, 5), slot(a, 0));
        let t = object(&w, thread);
        made_from(&mut w, chunk, kind, it);
        let was = place_and_birth(&w, it);
        let has = |w: &World| match kind {
            Kind::AddressSpace => w.model.thread_space(t),
            Kind::CNode => w.model.thread_root(t),
            _ => w.model.thread_buffer(t),
        };
        let set = match kind {
            Kind::AddressSpace => Op::SetSpace(thread, it),
            Kind::CNode => Op::SetRoot(thread, it, 100),
            _ => Op::SetBuffer(thread, it),
        };
        assert_eq!(w.apply(&set), Ok(true));
        assert_eq!(has(&w), Some(object(&w, it)));
        end(&mut w, b, c);
        assert_eq!(has(&w), None, "{kind:?}");
        // Without a root it runs on and names nothing.
        if kind == Kind::CNode {
            assert_eq!(w.apply(&call(t, 0)), Err("NotConfigured"));
        }
        made_from(&mut w, chunk, kind, it);
        let now = place_and_birth(&w, it);
        assert!(was.0 == now.0 && was.1 != now.1);
        assert_eq!(has(&w), None, "{kind:?}");
        // Without a space it is stopped when a core would run it.
        if kind == Kind::AddressSpace {
            w.apply(&Op::Fault(t)).unwrap();
            assert!(!w.model.can_run(t));
        }
    }

    // And a thread that was in the range itself: held by a Reply
    // object outside, or waiting at an endpoint outside, on time from
    // outside.
    for held in [true, false] {
        let (mut w, a, b, c, chunk) = world();
        let (inside, server) = (slot(b, 5), object(&w, slot(a, 0)));
        made_from(&mut w, chunk, Kind::Thread, inside);
        let t = object(&w, inside);
        assert_eq!(w.apply(&Op::UnbindSched(slot(a, 3))), Ok(true));
        for op in [
            Op::SetSpace(inside, slot(a, 4)),
            Op::SetRoot(inside, slot(a, 5), 100),
            Op::BindSched(inside, slot(a, 3)),
            Op::Resume(inside),
        ] {
            assert_eq!(w.apply(&op), Ok(true), "{op:?}");
        }
        if held {
            w.apply(&recv(server, 0, 1)).unwrap();
        }
        w.apply(&call(t, 0)).unwrap();
        let reply = object(&w, slot(b, 1));
        assert_eq!(w.model.held_by(reply).is_some(), held);
        end(&mut w, b, c);
        assert_eq!(w.model.held_by(reply), None);
        // The receiver finds nobody, with the same Reply object.
        w.apply(&recv(server, 0, 1)).unwrap();
        assert!(matches!(
            w.model.wait_of(server),
            Some(Wait::Receiving { .. })
        ));
        // Its time is free again.
        assert_eq!(w.apply(&Op::BindSched(slot(a, 1), slot(a, 3))), Ok(true));
    }
}

/// The same for what names memory: tickets and bound capabilities,
/// mappings by processors and by devices, tables installed from
/// outside or from the range, a domain with a device behind it, and
/// the page of trap stubs.
#[test]
#[allow(clippy::too_many_lines)]
fn no_mapping_or_grant_keeps_a_name_into_memory_that_was_taken_back() {
    // The range in `fourth4`, what is made from it in `fourth5` and
    // `fourth6`.
    let world = || {
        let (mut w, second, third, fourth) = dma_world();
        let chunk = slot(fourth, 4);
        let op = Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind: Kind::Untyped,
            bits: LENT_BITS,
            dsts: vec![chunk],
        };
        assert_eq!(w.apply(&op), Ok(true));
        (w, second, third, chunk, slot(fourth, 5), slot(fourth, 6))
    };
    let end = |w: &mut World, chunk, x, y| taken_back(w, chunk, LENT_BITS, [x, y]);
    let grant = S::exec_grant_slot();

    // A frame: a ticket for it that lies outside, and its mapping run
    // through that ticket.
    {
        let (mut w, second, third, chunk, frame, spare) = world();
        let (ticket, space) = (slot(third, 4), root(2));
        let leaf = object(&w, slot(second, 3));
        made_from(&mut w, chunk, Kind::Frame, frame);
        let was = place_and_birth(&w, frame);
        let run = Op::Map(frame, space, leaf, Access::Exec, Some(ticket));
        for op in [
            Op::Seal(frame),
            Op::Endorse(frame, grant, ticket),
            run.clone(),
        ] {
            assert_eq!(w.apply(&op), Ok(true), "{op:?}");
        }
        assert_eq!(w.running(), 1);
        end(&mut w, chunk, frame, spare);
        assert_eq!(w.running(), 0);
        assert!(w.model.slot_view(ticket).unwrap().cap.is_some());
        made_from(&mut w, chunk, Kind::Frame, frame);
        let now = place_and_birth(&w, frame);
        assert!(was.0 == now.0 && was.1 != now.1);
        assert_eq!(w.apply(&Op::Seal(frame)), Ok(true));
        assert_eq!(w.apply(&run), Err("NoRights"), "the old ticket ran it");
    }

    // An address space: a capability bound to it that lies outside.
    {
        let (mut w, second, third, chunk, space, spare) = world();
        let bound = slot(third, 4);
        made_from(&mut w, chunk, Kind::AddressSpace, space);
        let was = place_and_birth(&w, space);
        assert_eq!(w.apply(&Op::Bind(grant, space, bound)), Ok(true));
        end(&mut w, chunk, space, spare);
        made_from(&mut w, chunk, Kind::AddressSpace, space);
        let now = place_and_birth(&w, space);
        assert!(was.0 == now.0 && was.1 != now.1);
        // The outside tables come out of their space and go into this
        // one, so that only the capability can be what is wrong.
        for index in (0..4).rev() {
            assert_eq!(w.apply(&Op::UnmapTable(slot(second, index))), Ok(true));
        }
        let chain = [
            TableAt::Top,
            TableAt::Lower,
            TableAt::Under(object(&w, slot(second, 1))),
            TableAt::Under(object(&w, slot(second, 2))),
        ];
        for (i, place) in chain.into_iter().enumerate() {
            let op = Op::MapTable(slot(second, i as u16), space, place);
            assert_eq!(w.apply(&op), Ok(true), "{op:?}");
        }
        let leaf = object(&w, slot(second, 3));
        let run = |by| Op::Map(slot(second, 5), space, leaf, Access::Exec, Some(by));
        assert_eq!(w.apply(&run(bound)), Err("NoRights"));
        let again = slot(third, 5);
        assert_eq!(w.apply(&Op::Bind(grant, space, again)), Ok(true));
        assert_eq!(w.apply(&run(again)), Ok(true));
    }

    // A frame mapped for a processor or for a device, in tables that
    // stay.
    for dma in [false, true] {
        let (mut w, second, third, chunk, frame, spare) = world();
        let (into, leaf) = if dma {
            (slot(third, 2), slot(chunk.cnode, 3))
        } else {
            (root(2), slot(second, 3))
        };
        let leaf = object(&w, leaf);
        made_from(&mut w, chunk, Kind::Frame, frame);
        let map = Op::Map(frame, into, leaf, Access::Write, None);
        assert_eq!(w.apply(&map), Ok(true));
        end(&mut w, chunk, frame, spare);
        assert!(w.mappings().is_empty());
        // The place in the table is free: a frame from outside.
        let map = Op::Map(slot(second, 5), into, leaf, Access::Write, None);
        assert_eq!(w.apply(&map), Ok(true));
    }

    // A table of the range in a space outside, with a frame from
    // outside mapped in it.
    {
        let (mut w, second, _, chunk, table, spare) = world();
        let (space, above) = (root(2), object(&w, slot(second, 2)));
        let own = slot(second, 3);
        assert_eq!(w.apply(&Op::UnmapTable(own)), Ok(true));
        made_from(&mut w, chunk, Kind::PageTable, table);
        let put = Op::MapTable(table, space, TableAt::Under(above));
        assert_eq!(w.apply(&put), Ok(true));
        let (leaf, frame) = (object(&w, table), slot(second, 5));
        let map = Op::Map(frame, space, leaf, Access::Write, None);
        assert_eq!(w.apply(&map), Ok(true));
        end(&mut w, chunk, table, spare);
        // The place takes another table, and the frame is mapped
        // there as if it had been nowhere.
        let put = Op::MapTable(own, space, TableAt::Under(above));
        assert_eq!(w.apply(&put), Ok(true));
        let leaf = object(&w, own);
        w.apply(&Op::Unmap(frame)).ok();
        let map = Op::Map(frame, space, leaf, Access::Write, None);
        assert_eq!(w.apply(&map), Ok(true));
    }

    // A domain with a device behind it.
    {
        let (mut w, _, third, chunk, domain, spare) = world();
        let device = slot(third, 6);
        let v = object(&w, device);
        assert_eq!(w.apply(&Op::Detach(slot(third, 2), device)), Ok(true));
        let make = Op::MakeDomain(chunk, S::iommu_control_slot(), domain);
        assert_eq!(w.apply(&make), Ok(true));
        assert_eq!(w.apply(&Op::Attach(domain, device)), Ok(true));
        end(&mut w, chunk, domain, spare);
        assert_eq!(w.model.attached_to(v), None);
        assert_eq!(w.apply(&make), Ok(true));
        assert_eq!(w.model.attached_to(v), None);
        assert_eq!(w.model.devices_of(object(&w, domain)), Some(0));
        assert_eq!(w.apply(&Op::Attach(domain, device)), Ok(true));
    }

    // The page of trap stubs of a space outside: the space keeps the
    // name for ever, and it is the name of a frame that is no more.
    // No other frame is registered or mapped there, not one in the
    // same place either.
    {
        let (mut w, second, third, chunk, stubs, spare) = world();
        let (ticket, space) = (slot(third, 4), root(2));
        let leaf = object(&w, slot(second, 3));
        let ready = [
            Op::Seal(stubs),
            Op::Endorse(stubs, grant, ticket),
            Op::Map(stubs, space, leaf, Access::Exec, Some(ticket)),
        ];
        made_from(&mut w, chunk, Kind::Frame, stubs);
        for op in &ready {
            assert_eq!(w.apply(op), Ok(true), "{op:?}");
        }
        let register = Op::SetTrapPage(space, stubs, false);
        assert_eq!(w.apply(&register), Ok(true));
        end(&mut w, chunk, stubs, spare);
        made_from(&mut w, chunk, Kind::Frame, stubs);
        assert_eq!(w.apply(&Op::Delete(ticket, 9)), Ok(true));
        assert_eq!(w.apply(&ready[0]), Ok(true));
        assert_eq!(w.apply(&ready[1]), Ok(true));
        assert_eq!(w.apply(&ready[2]), Err("MappingConflict"));
    }
}

/// And for interrupts: a notification of the range that a handler
/// outside signals (the handler ends with it), and a handler made from the range for a device
/// outside.
#[test]
fn no_interrupt_reaches_memory_that_was_taken_back() {
    for handler_inside in [false, true] {
        let (mut w, first, second) = irq_world();
        let (device, bell, handler) = (slot(first, 0), slot(first, 1), slot(first, 2));
        let (chunk, made) = (slot(second, 0), slot(second, 1));
        let done = |w: &mut World, op: Op| {
            let r = w.apply(&op);
            assert_eq!(r, Ok(true), "{op:?}");
        };
        let lend = Op::Retype {
            untyped: S::BOOT_UNTYPED_SLOT,
            kind: Kind::Untyped,
            bits: LENT_BITS,
            dsts: vec![chunk],
        };
        done(&mut w, lend);
        let control = w.model.irq_control_slot().unwrap();
        let issue = |untyped, dst| Op::IssueHandler {
            control,
            untyped,
            device,
            span: (0, 1),
            core: 1,
            dst,
        };
        done(&mut w, Op::Delete(handler, 100));
        if handler_inside {
            done(&mut w, issue(chunk, made));
            done(&mut w, Op::SetNotification(made, bell));
        } else {
            done(&mut w, issue(S::BOOT_UNTYPED_SLOT, handler));
            made_from(&mut w, chunk, Kind::Notification, made);
            done(&mut w, Op::SetNotification(handler, made));
        }
        taken_back(&mut w, chunk, LENT_BITS, [slot(second, 1), slot(second, 2)]);
        if handler_inside {
            // The entry and its vector are free: nothing arrives, and
            // the next handler has them.
            assert!(!w.fire(0, 0));
            assert_eq!(w.model.bits_of(object(&w, bell)), 0);
            done(&mut w, issue(chunk, made));
        } else {
            // The handler is bound to nothing, for good: a
            // notification in the same place hears nothing, the old
            // handler takes no other, and the entry is free.
            made_from(&mut w, chunk, Kind::Notification, made);
            assert!(!w.fire(0, 0));
            assert_eq!(w.model.bits_of(object(&w, made)), 0);
            let set = Op::SetNotification(handler, bell);
            assert_eq!(w.apply(&set), Err("NotMapped"));
            done(&mut w, issue(S::BOOT_UNTYPED_SLOT, slot(second, 2)));
        }
    }
}

/// Among cores the revoke does not return before every core and the
/// IOMMU have forgotten what it took. Until then the range answers
/// `Busy` to whoever would make something in it, and then it is whole,
/// with nothing asked of a thread: cores answer an interrupt, the
/// IOMMU a command.
#[test]
fn a_range_taken_back_among_cores_is_busy_until_all_have_answered_and_then_whole() {
    let (mut w, second, third, fourth) = dma_world_in(Box::new(World::boot_cores(false)));
    let (chunk, cpu, dma) = (slot(fourth, 4), slot(fourth, 5), slot(fourth, 6));
    let lend = Op::Retype {
        untyped: S::BOOT_UNTYPED_SLOT,
        kind: Kind::Untyped,
        bits: LENT_BITS,
        dsts: vec![chunk],
    };
    assert_eq!(by(&mut w, 0, lend), JoinOutcome::Done);
    let make = |kind, bits, dst| Op::Retype {
        untyped: chunk,
        kind,
        bits,
        dsts: vec![dst],
    };
    for dst in [cpu, dma] {
        assert_eq!(by(&mut w, 0, make(Kind::Frame, 0, dst)), JoinOutcome::Done);
    }
    let leaves = [slot(second, 3), slot(fourth, 3)].map(|at| object(&w, at));
    for (frame, into, leaf) in [(cpu, root(2), leaves[0]), (dma, slot(third, 2), leaves[1])] {
        let map = Op::Map(frame, into, leaf, Access::Write, None);
        assert_eq!(by(&mut w, 0, map), JoinOutcome::Done);
    }
    assert!(w.device_touch(dma));
    let whole = make(Kind::Untyped, LENT_BITS - 1, cpu);
    let mut finished = false;
    for _ in 0..20 {
        match by(&mut w, 0, Op::Revoke(chunk, 100)) {
            JoinOutcome::Done => finished = true,
            JoinOutcome::Waiting => {
                assert_eq!(by(&mut w, 1, whole.clone()), JoinOutcome::Busy);
                assert!(w.serve(1));
                assert!(w.serve(2));
                // The cores have answered and the IOMMU has not.
                if w.retire(0) == Some(JoinOutcome::Waiting) {
                    assert_eq!(by(&mut w, 1, whole.clone()), JoinOutcome::Busy);
                    assert!(w.iommu_serve());
                    finished = w.retire(0) == Some(JoinOutcome::Done);
                }
            }
            other => panic!("{other:?}"),
        }
        if finished {
            break;
        }
    }
    assert!(finished, "the revoke does not end");
    assert_eq!(by(&mut w, 1, whole), JoinOutcome::Done);
    let rest = make(Kind::Untyped, LENT_BITS - 2, dma);
    assert_eq!(by(&mut w, 1, rest), JoinOutcome::Done);
}

/// The sweep is worth what it notices: in the worlds of the walks
/// below one word at a time is changed by one bit and the whole state
/// swept. Each rule is the one that notices something, and the words it
/// is blind to are the ones the design names (core spec §4w).
#[test]
fn a_changed_word_of_the_state_is_noticed_by_the_sweep() {
    DAMAGE.set(Some(Damage {
        rng: Rng(0x5eed_0c10_d10d_a5a5),
        seen: std::collections::BTreeMap::new(),
        rules: std::collections::BTreeMap::new(),
    }));
    deadline_walk(false, true, false, (true, true));
    pairs_of_budgets_go_alike_in_both();
    interrupts_reach_their_handlers_alike_in_both();
    executable_mappings_come_and_go_alike_in_both();
    page_tables_go_in_and_come_out_alike_in_both();
    destructions_with_husks_members_and_parked_zombies_step_alike();
    let damage = DAMAGE.take().unwrap();
    for ((what, word), (noticed, missed, bits)) in &damage.seen {
        println!("{what} {word}: {noticed}/{missed} {bits:x}");
    }
    println!("{:?}", damage.rules);
}
