//! The capability operations of kernel spec §4.2 on real memory: boot,
//! `Retype`, copy, mint, move, delete and revoke.
//!
//! Every rule here is the model's (`columen-model`, `ops.rs` and
//! `tree.rs`), in the same order, so that the two can be run side by
//! side and compared after every call (`columen-lockstep`). What
//! differs is where things are: an object is its header, a slot is 128
//! bytes of a CNode's body, and a link is an address that is verified
//! each time it is followed.
//!
//! Frames and page tables are in `frames.rs` and `tables.rs`, threads
//! in `threads.rs`. Endpoints, notifications and replies come with
//! step K4, and `Retype` refuses them until then.

use crate::check::Keys;
use crate::cores::CoreMemory;
use crate::handle::{CapWord, DevicePlace, GrantFor, Header, NewHeader, SlotAt};
use crate::layout::{slot, ADDRESS, HEADER_BYTES, SLOT_BITS};
use crate::mem::{within, Fault, Mem, Phys};
use crate::pte::{Architecture, KERNEL_HALF};
use columen_abi::{Error, ObjectType, Rights, MAX_FRAME_BITS};

/// The most capabilities above any capability in the derivation tree.
pub const MAX_DEPTH: u16 = 64;

/// How many more times `clear_leaf` may be reached from itself. Once:
/// the last capability to a thread empties the thread's own slots,
/// and those hold an address space and a CNode, never a thread. The
/// functions of that circle (`clear_leaf`, `detach`, `detach_thread`)
/// pass the count on and stop as `Corrupt` when it is spent, so the
/// kernel's stack is bounded by the code and not by an argument about
/// it (`scripts/columen-frames.py` counts the circle twice).
pub(crate) const LEAF_ROUNDS: u8 = 1;

/// How many destructions a revoke may step into from inside another
/// step. Once: a step of a destruction names its root wherever it
/// revokes, and a revoke that is given a root finishes nobody else's
/// destruction (`revoke_step`, `destroy_step`, `slot_step`).
pub(crate) const STEP_ROUNDS: u8 = 1;
/// The most objects one `Retype` makes.
pub const MAX_RETYPE: usize = 8;
/// The smallest untyped object, as a power of two.
pub const MIN_UNTYPED_BITS: u8 = 4;
/// The largest untyped object, as a power of two.
pub const MAX_UNTYPED_BITS: u8 = 40;
/// The largest CNode, as a power of two of slots: with 128-byte slots
/// that is the 2 MiB one `Retype` may zero.
pub const MAX_CNODE_SLOT_BITS: u8 = 14;

const _: () = assert!(MAX_CNODE_SLOT_BITS + SLOT_BITS == MAX_FRAME_BITS);
const _: () = assert!(1u32 << MAX_CNODE_SLOT_BITS == columen_abi::MAX_CNODE_SLOTS);

/// One page, as a power of two: the smallest frame, and an address
/// space object.
pub const PAGE_BITS: u8 = 12;
/// A page table object, as a power of two: the table and the kernel's
/// page beside it (design decision C-D4).
pub const PAGE_TABLE_BITS: u8 = 13;

/// A thread object, as a power of two: its slots, its links,
/// and beyond them the two places below. Two pages: the extended
/// state of a processor alone can be most of one.
pub const THREAD_BITS: u8 = 13;
/// Where in a thread object the hardware layer keeps the thread's
/// general registers while it does not run: bytes from the start of
/// the object's body. The kernel zeroes them with the object and
/// never reads or writes them otherwise.
pub const THREAD_REGISTERS: u64 = 2048;
/// Where in a thread object the hardware layer keeps the thread's
/// floating-point and vector registers: bytes from the start of the
/// body, a page, at a multiple of 64 bytes as processors ask.
pub const THREAD_EXTENDED: u64 = 4096;
const _: () =
    assert!(THREAD_REGISTERS < THREAD_EXTENDED && THREAD_EXTENDED * 2 == 1 << THREAD_BITS);
/// A SchedContext object, as a power of two.
pub const SCHED_CONTEXT_BITS: u8 = 7;

/// An endpoint object, as a power of two: the kernel's own slot and
/// the two ends of its queue (design decision C-D5).
pub const ENDPOINT_BITS: u8 = 8;
/// A Reply object, as a power of two.
pub const REPLY_BITS: u8 = 6;
/// Size of a Notification object, as a power of two: its word of bits
/// and the thread waiting there.
pub const NOTIFICATION_BITS: u8 = 4;
/// Size of an interrupt handler, as a power of two: the kernel's own
/// slot and its two.
pub const IRQ_HANDLER_BITS: u8 = 9;

/// The most memory one `Retype` zeroes.
const MAX_RETYPE_BYTES: u64 = 1 << MAX_FRAME_BITS;

// What an untyped object's header keeps in one word (`core` spec §4p):
// its watermark, which is at most its size, and how far beyond it the
// memory is zero, which is less than the gap before an aligned object
// and the objects of one call, each under `MAX_RETYPE_BYTES`. A larger
// frame or a larger call has to widen the fields first; a value that
// does not fit is refused where it is stored (`Header::set_marks`).
const _: () = assert!(
    1u64 << MAX_UNTYPED_BITS < 1u64 << crate::layout::header::HANDED_OUT_BITS
        && 2 * MAX_RETYPE_BYTES <= 1 << crate::layout::header::CLEAN_AHEAD_BITS
);

/// Why a call did not do what was asked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stop {
    /// The answer to the caller. Nothing was changed.
    Refused(Error),
    /// The kernel's own memory is not what the kernel wrote. Not an
    /// answer to anyone: the kernel stops.
    Fault(Fault),
}

impl From<Fault> for Stop {
    fn from(f: Fault) -> Stop {
        Stop::Fault(f)
    }
}

impl From<Error> for Stop {
    fn from(e: Error) -> Stop {
        Stop::Refused(e)
    }
}

/// How far a call that works in steps got.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Progress {
    /// Finished.
    Done,
    /// The budget ran out. What was done stays done; the same call
    /// made again goes on.
    Preempted,
}

pub(crate) enum Halt {
    Preempted,
    Stop(Stop),
}

impl From<Fault> for Halt {
    fn from(f: Fault) -> Halt {
        Halt::Stop(Stop::Fault(f))
    }
}

impl From<Error> for Halt {
    fn from(e: Error) -> Halt {
        Halt::Stop(Stop::Refused(e))
    }
}

impl From<Stop> for Halt {
    fn from(s: Stop) -> Halt {
        Halt::Stop(s)
    }
}

pub(crate) fn finish(r: Result<(), Halt>) -> Result<Progress, Stop> {
    match r {
        Ok(()) => Ok(Progress::Done),
        Err(Halt::Preempted) => Ok(Progress::Preempted),
        Err(Halt::Stop(s)) => Err(s),
    }
}

pub(crate) struct Budget(pub(crate) u32);

impl Budget {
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

/// A slot as a call names it once the CNode has been looked up: the
/// CNode and an index in it. Index 0 is never a user's slot.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct SlotName {
    /// The CNode. It must be a live object: the caller got it from a
    /// capability in this same call.
    pub cnode: Header,
    /// The index in it.
    pub index: u32,
}

/// What the loader hands the kernel: where the two objects made at
/// boot are. None of the ranges may overlap another.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Boot<'a> {
    /// 64 bytes for the root CNode's header.
    pub root_header: Phys,
    /// The root CNode's slots.
    pub root_body: Phys,
    /// How many slots, as a power of two.
    pub root_slot_bits: u8,
    /// 64 bytes for the header of the untyped object.
    pub untyped_header: Phys,
    /// The memory the system is made from.
    pub untyped_base: Phys,
    /// Its size as a power of two. The base is a multiple of it.
    pub untyped_bits: u8,
    /// The rest of the memory the system is made from: a machine's
    /// memory comes in several ranges with holes between them, and each
    /// range is cut into pieces that are a power of two of bytes. One
    /// untyped object for each piece, like the first; the capability to
    /// piece `n` is at [`Boot::memory_index_of`]. Empty where the first
    /// is all there is.
    pub more: &'a [MoreMemory],
    /// 64 bytes for the ExecGrant object and 64 for the IommuControl
    /// object, in that order: the control objects, which are made here
    /// and nowhere else (kernel spec §3.2). `None` for a system without
    /// them, which then can run no code but the root task's and reach
    /// no device.
    pub controls: Option<[Phys; 2]>,
    /// 64 bytes for the SchedControl object, through which alone
    /// processor time is handed out (kernel spec §3.2). `None` for a
    /// system in which no thread but the root task's ever runs.
    pub sched_control: Option<Phys>,
    /// 64 bytes for the IrqControl object: the right to take vectors
    /// of cores for interrupt handlers, which a core has only so many
    /// of (kernel spec §3.2). Its capability is at
    /// [`Boot::irq_control_index`]. `None` for a system in which no
    /// device's interrupt reaches anyone.
    pub irq_control: Option<Phys>,
    /// 64 bytes for the IoPorts object: the machine's I/O ports. Its
    /// capability, whose badge is the range of all of them, goes into
    /// the slot [`Boot::io_ports_index`]. `None` on a machine that has
    /// none.
    pub io_ports: Option<Phys>,
    /// The page the kernel publishes (the rate page, kernel spec
    /// §8.1): a frame of one page of the kernel's own memory, of no
    /// untyped object, that programs map to be read and in no other
    /// way and the kernel alone writes ([`Kernel::publish`]). Its
    /// capability, with the rights to read and to revoke, is at
    /// [`Boot::published_index`]. `None` for a system that publishes
    /// nothing.
    pub published: Option<Published>,
    /// The memory of devices that drivers are to reach: for each
    /// range (one for each range of registers of each device, as the
    /// hardware layer found them) one untyped object that only frames
    /// are made from, and that the kernel never reads or writes. Which
    /// memory is a device's is decided here and nowhere else; the
    /// ranges the kernel drives itself are in no untyped object at all
    /// (kernel spec §3.2). Empty for a system with no device memory to
    /// hand out. No range may overlap another, or the memory the
    /// system is made from.
    pub devices: &'a [DeviceMemory],
    /// The devices that can be told apart behind the IOMMU, as the
    /// hardware layer grouped them: memory for one Device object for
    /// each group, which is made there and nowhere else when the
    /// holder of the IommuControl capability has it issued (kernel
    /// spec §3.2), and through which alone a DMA domain is put in
    /// front of the group. `None` for a system that hands no device to
    /// anyone.
    pub groups: Option<Groups>,
    /// The memory for the cores' blocks: [`CoreMemory::words`] words
    /// that lie in no untyped object. `None` for one core and no
    /// IOMMU: nothing then holds a translation the kernel has not
    /// itself removed, and no record is kept.
    pub cores: Option<CoreMemory>,
    /// 256 words that lie in no untyped object and no device's memory:
    /// the kernel's half of a top table, as the hardware layer made it
    /// at boot. They are copied into every page table that becomes the
    /// top table of an address space, and never change. `None` where
    /// nothing walks the tables but a test.
    pub kernel_half: Option<Phys>,
    /// Every other range of memory that is the kernel's own and that
    /// holds no object: its image, its stacks, the tables of its own
    /// half, the tables it gives the IOMMU, what the loader left for
    /// it. Boot refuses any of them that overlaps anything else named
    /// here, so that no capability ever leads into one, and the memory
    /// the kernel is run on refuses every access to them (see
    /// [`crate::mem::Fenced`]): nothing in this crate reads or writes
    /// them (review finding C-H0-1).
    pub owned: &'a [Owned],
}

/// A range of memory that is the kernel's own, for [`Boot`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Owned {
    /// Where it begins.
    pub base: Phys,
    /// How many bytes: more than none.
    pub bytes: u64,
}

/// The memory for the Device objects, for [`Boot`]: 128 bytes of
/// ordinary memory for each group, one after the other: the header of
/// the group's Device object, while there is one, and after it what
/// the kernel keeps of the group whether there is one or not. The
/// number of a group, which is what the hardware layer knows it by,
/// is its place in the row.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Groups {
    /// Where the first header is.
    pub base: Phys,
    /// How many groups: 1 to [`MOST_GROUPS`].
    pub count: u16,
}

/// The bytes of a group's place.
const GROUP_BYTES: u64 = 2 * HEADER_BYTES;
/// The words of a bit for each group.
const GROUP_WORDS: usize = 4;
/// A set of groups: bit `n % 64` of word `n / 64` for group `n`.
pub type GroupSet = [u64; GROUP_WORDS];
/// The most groups of devices a system has: a bit each in that many
/// words.
pub const MOST_GROUPS: u16 = 64 * 4;

impl Groups {
    fn bytes(&self) -> Option<u64> {
        u64::from(self.count).checked_mul(GROUP_BYTES)
    }

    /// Where the number of the record is that last told the IOMMU
    /// where group `n` stands; zero there if none has.
    pub(crate) fn told_of(&self, n: u16) -> Option<Phys> {
        self.header_of(n)?
            .raw()
            .checked_add(HEADER_BYTES)
            .and_then(Phys::new)
    }

    /// Where the name is of the handler for what the IOMMU refuses
    /// group `n`: a header's address and, in the word after it, that
    /// object's birth stamp. Nought for none.
    pub(crate) fn hears_of(&self, n: u16) -> Option<Phys> {
        self.told_of(n)?.word(1)
    }

    /// Where it says how many lines group `n` has.
    pub(crate) fn lines_of(&self, n: u16) -> Option<Phys> {
        self.told_of(n)?.word(3)
    }

    /// Where the header of group `n` is.
    pub(crate) fn header_of(&self, n: u16) -> Option<Phys> {
        within(u64::from(n), u64::from(self.count))?
            .checked_mul(GROUP_BYTES)
            .and_then(|offset| self.base.raw().checked_add(offset))
            .and_then(Phys::new)
    }

    /// Which group the header at `at` is of.
    pub(crate) fn group_of(&self, at: Phys) -> Option<u16> {
        let offset = at.raw().checked_sub(self.base.raw())?;
        if offset % GROUP_BYTES != 0 {
            return None;
        }
        u16::try_from(offset / GROUP_BYTES)
            .ok()
            .filter(|n| *n < self.count)
    }
}

/// A further range of the memory the system is made from, for
/// [`Boot`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MoreMemory {
    /// 64 bytes outside the range for the header of its untyped
    /// object.
    pub header: Phys,
    /// Where the range begins: a multiple of its size.
    pub base: Phys,
    /// Its size as a power of two.
    pub bits: u8,
}

/// A range of device memory, for [`Boot`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DeviceMemory {
    /// 64 bytes of ordinary memory for the header of its untyped
    /// object.
    pub header: Phys,
    /// Where the range begins: a multiple of its size.
    pub base: Phys,
    /// Its size as a power of two.
    pub bits: u8,
}

impl Boot<'_> {
    /// The index, in the root CNode, of the capability to the ExecGrant
    /// object: the last slot.
    #[must_use]
    pub fn exec_grant_index(&self) -> u32 {
        1u32.checked_shl(u32::from(self.root_slot_bits))
            .map_or(0, |n| n.saturating_sub(1))
    }

    /// The index, in the root CNode, of the capability to the
    /// IommuControl object: the slot before the last.
    #[must_use]
    pub fn iommu_control_index(&self) -> u32 {
        self.exec_grant_index().saturating_sub(1)
    }

    /// The index, in the root CNode, of the capability to the untyped
    /// object of the first range of device memory: two before the
    /// last.
    #[must_use]
    pub fn device_index(&self) -> u32 {
        self.exec_grant_index().saturating_sub(2)
    }

    /// The index, in the root CNode, of the capability to the untyped
    /// object of range `n` of device memory: [`Boot::device_index`] for
    /// the first, and for the others downwards from the slot before
    /// the SchedControl's.
    #[must_use]
    pub fn device_index_of(&self, n: u32) -> u32 {
        match n {
            0 => self.device_index(),
            n => self.sched_control_index().saturating_sub(n),
        }
    }

    /// The index, in the root CNode, of the capability to the untyped
    /// object of piece `n` of [`Boot::more`]: upwards from the slot
    /// after the first untyped object's. Boot refuses a list that
    /// reaches the slots given out from the end.
    #[must_use]
    pub fn memory_index_of(&self, n: u32) -> u32 {
        BOOT_UNTYPED_INDEX.saturating_add(1).saturating_add(n)
    }

    /// The index, in the root CNode, of the capability to the
    /// SchedControl object: three before the last.
    #[must_use]
    pub fn sched_control_index(&self) -> u32 {
        self.exec_grant_index().saturating_sub(3)
    }
}

impl Boot<'_> {
    /// The index, in the root CNode, of the capability to the
    /// IrqControl object: the slot before those of the device memory
    /// that lie before the SchedControl's.
    #[must_use]
    pub fn irq_control_index(&self) -> u32 {
        let ranges = u32::try_from(self.devices.len()).unwrap_or(u32::MAX);
        self.sched_control_index().saturating_sub(ranges.max(1))
    }
}

impl Boot<'_> {
    /// The index, in the root CNode, of the capability to the page
    /// the kernel publishes: the slot before the IrqControl's, or
    /// that slot where there is no IrqControl.
    #[must_use]
    pub fn published_index(&self) -> u32 {
        self.irq_control_index()
            .saturating_sub(u32::from(self.irq_control.is_some()))
    }

    /// The index, in the root CNode, of the capability to the I/O
    /// ports: the slot before the published page's, or that slot
    /// where no page is published.
    #[must_use]
    pub fn io_ports_index(&self) -> u32 {
        self.published_index()
            .saturating_sub(u32::from(self.published.is_some()))
    }
}

/// The memory of the page the kernel publishes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Published {
    /// 64 bytes for the frame's header.
    pub header: Phys,
    /// The page itself, aligned to a page.
    pub page: Phys,
}

/// How many bits of bytes the page the kernel publishes has.
pub const PUBLISHED_BITS: u8 = 12;

/// The index of the root CNode's capability to itself.
pub const ROOT_CNODE_INDEX: u32 = 1;
/// The index, in the root CNode, of the capability to the untyped
/// object made at boot.
pub const BOOT_UNTYPED_INDEX: u32 = 2;

/// The links of a slot in the derivation tree, for whoever checks the
/// kernel's memory from outside.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SlotLinks {
    /// The previous sibling, or the parent if the flag is set.
    pub prev: Option<(SlotAt, bool)>,
    /// The next sibling, or the parent if the flag is set.
    pub next: Option<(SlotAt, bool)>,
    /// The first capability derived from this one.
    pub first_child: Option<SlotAt>,
    /// The last.
    pub last_child: Option<SlotAt>,
    /// A bound on the number of capabilities above this one.
    pub depth: u16,
    /// When the revoke in progress on it began; 0 if none.
    pub mark: u64,
}

type Link = Option<(SlotAt, bool)>;

pub(crate) fn has(rights: Rights, wanted: Rights) -> bool {
    rights.intersect(wanted) == wanted
}

fn without(rights: Rights, taken: Rights) -> Rights {
    Rights::from_raw(rights.raw() & !taken.raw()).unwrap_or(Rights::NONE)
}

/// What `Kernel::derivable` found: the source, and what the new
/// capability and the count it is counted in will be.
pub(crate) struct Derived {
    s: SlotAt,
    cap: CapWord,
    depth: u16,
    badge: u64,
    minting: bool,
    is: Option<GrantFor>,
    count: u32,
}

/// The kernel's capability state: the memory, and the two things that
/// are not in it, the boot key and the clock that stamps births.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Kernel<M: Mem> {
    pub(crate) mem: M,
    pub(crate) keys: Keys,
    clock: u64,
    /// Slots emptied by the call in progress, while a call that has to
    /// know whether it removed anything is counting; `None` between
    /// such calls. Not state. One per kernel under the one lock; one
    /// per core when there are cores.
    pub(crate) emptied: Option<u64>,
    /// Where the cores' blocks are.
    pub(crate) cores: Option<CoreMemory>,
    /// The kernel's half of a top table, to copy.
    pub(crate) kernel_half: Option<Phys>,
    /// Records posted so far.
    pub(crate) posted: u64,
    /// The serial number of the newest record whose wait request went
    /// to the IOMMU.
    pub(crate) asked: u64,
    /// The core whose call is in progress. Not state: set and cleared
    /// by `run` under the lock.
    pub(crate) caller: Option<u32>,
    /// For checkers: the entries the record of the call in progress
    /// had when its last step began, and the most any step has added.
    pub(crate) step_from: u64,
    pub(crate) most: u64,
    /// Whether the right to build the first cell is still to be
    /// given out ([`crate::First`]).
    pub(crate) first: bool,
    /// Where the header of the page the kernel publishes is, until
    /// the page is found gone.
    pub(crate) published: Option<Phys>,
    /// Where the Device objects are.
    pub(crate) groups: Option<Groups>,
    /// The groups whose attachment the call in progress has changed:
    /// the IOMMU is told when the record is posted. Not state: empty
    /// between calls.
    pub(crate) changed: [u64; GROUP_WORDS],
    /// The cores whose queues of ready threads the step in progress
    /// has given something to look at, a bit each. Not state: empty
    /// between steps.
    pub(crate) gained: u64,
    /// The numbers of address spaces that are given out.
    pub(crate) numbers: crate::numbers::Numbers,
    /// The cores whose running thread the step in progress gave a
    /// lower level, a bit each. Not state: empty between steps.
    pub(crate) lowered: u64,
    /// For each core, how many threads joined its queue in the step
    /// in progress and are still in it; and the number of that step,
    /// which the threads that join are marked with. The first is
    /// not state: nought between steps.
    pub(crate) joined: [u8; 64],
    pub(crate) entry: u64,
    /// The core whose step is in progress and the SchedContext it
    /// ran on as the step began: the thread that has that time goes
    /// on with the core's turn ([`Kernel::requeue`]). None for a
    /// core that ran nothing, gave its turn up or whose budget has
    /// ended, and in the step of a device's interrupt, which hands
    /// nobody any time. Not state: nothing between steps.
    pub(crate) turn: Option<(u32, (u64, u64))>,
    /// The core whose step it is, and the levels at which it had ready
    /// threads when the step began.
    pub(crate) waited: Option<(u32, u64)>,
    /// The count of the time counter the kernel was last told.
    pub(crate) time: u64,
    /// By how much at most a count the kernel was told lay below
    /// one it was told before ([`Kernel::went_back`]). Not state
    /// the model has: what the machine's counters did.
    pub(crate) back: u64,
    /// How many callers met a receiver of a lower level than their
    /// own ([`Kernel::met_below`]). Not state the model has.
    pub(crate) below: u64,
    /// How many waits ever had a deadline.
    pub(crate) timed_waits: u64,
    /// The most counts one run past a budget is owed
    /// ([`Kernel::owe_at_most`]).
    pub(crate) most_owed: u64,
    /// Whether the kernel is handed what its cores run.
    /// For tests of memory too small for a real step: the most bytes
    /// one `retype` zeroes, in place of the ABI's.
    #[cfg(any(test, feature = "test-memory"))]
    zero_step: u64,
    #[cfg(any(test, feature = "free-dispatch"))]
    pub(crate) free: bool,
    /// How many threads one look passes over ([`Kernel::pass_over`]).
    #[cfg(any(test, feature = "free-dispatch"))]
    pub(crate) passes: usize,
}

impl<M: Mem> Kernel<M> {
    /// Make the root CNode and the first untyped object, and put a
    /// capability to each in the root CNode. Returns the kernel and the
    /// root CNode.
    ///
    /// # Errors
    /// `BadAddress` if a size or an alignment is out of range;
    /// `NoMemory` if a range is not memory.
    pub fn boot(mut mem: M, keys: Keys, b: Boot<'_>) -> Result<(Self, Header), Fault> {
        let bad = Fault::BadAddress(b.untyped_base.raw());
        if !(1..=MAX_CNODE_SLOT_BITS).contains(&b.root_slot_bits)
            || !(MIN_UNTYPED_BITS..=MAX_UNTYPED_BITS).contains(&b.untyped_bits)
            || !b.untyped_base.aligned(u32::from(b.untyped_bits))
            || !b.root_body.aligned(u32::from(SLOT_BITS))
        {
            return Err(bad);
        }
        let root_bits = b.root_slot_bits.checked_add(SLOT_BITS).ok_or(bad)?;
        let words = 1u64
            .checked_shl(u32::from(root_bits))
            .and_then(|bytes| bytes.checked_div(8))
            .ok_or(bad)?;
        mem.zero(b.root_body, words)?;
        let root = Header::create(
            &mut mem,
            keys,
            b.root_header,
            NewHeader {
                kind: ObjectType::CNode,
                body: b.root_body,
                bits: root_bits,
                parent: None,
                born: 0,
                device: false,
                zeroed: true,
            },
        )?;
        let untyped = Header::create(
            &mut mem,
            keys,
            b.untyped_header,
            NewHeader {
                kind: ObjectType::Untyped,
                body: b.untyped_base,
                bits: b.untyped_bits,
                parent: None,
                born: 0,
                device: false,
                zeroed: false,
            },
        )?;
        let mut made = [
            Some((ROOT_CNODE_INDEX, root, ObjectType::CNode)),
            Some((BOOT_UNTYPED_INDEX, untyped, ObjectType::Untyped)),
            None,
            None,
            None,
            None,
            None,
        ];
        // Whether two ranges, each a power of two of bytes, are apart.
        let apart = |a: Phys, a_bits: u8, c: Phys, c_bits: u8| {
            let a_end = 1u64
                .checked_shl(u32::from(a_bits))
                .and_then(|n| a.raw().checked_add(n));
            let c_end = 1u64
                .checked_shl(u32::from(c_bits))
                .and_then(|n| c.raw().checked_add(n));
            a_end
                .zip(c_end)
                .is_some_and(|(a_end, c_end)| a_end <= c.raw() || c_end <= a.raw())
        };
        for (n, d) in b.devices.iter().enumerate() {
            let n = u32::try_from(n).map_err(|_| bad)?;
            let index = b.device_index_of(n);
            let before = b.devices.iter().take(usize::try_from(n).map_err(|_| bad)?);
            if index <= BOOT_UNTYPED_INDEX
                || !(MIN_UNTYPED_BITS..=MAX_UNTYPED_BITS).contains(&d.bits)
                || !d.base.aligned(u32::from(d.bits))
                || !apart(d.base, d.bits, b.untyped_base, b.untyped_bits)
                || !before
                    .clone()
                    .all(|o| apart(d.base, d.bits, o.base, o.bits))
                || before.clone().any(|o| o.header == d.header)
            {
                return Err(bad);
            }
            // The header is ordinary memory; the range it names is not
            // touched, here or ever.
            let object = Header::create(
                &mut mem,
                keys,
                d.header,
                NewHeader {
                    kind: ObjectType::Untyped,
                    body: d.base,
                    bits: d.bits,
                    parent: None,
                    born: 0,
                    device: true,
                    zeroed: false,
                },
            )?;
            Self::boot_cap(&mut mem, keys, root, index, object, ObjectType::Untyped)?;
        }
        for (n, m) in b.more.iter().enumerate() {
            let index = b.memory_index_of(u32::try_from(n).map_err(|_| bad)?);
            // The slots from the SchedControl's on are given out from
            // the end; one below it that a device's range has taken is
            // found full.
            if index >= b.sched_control_index()
                || !(MIN_UNTYPED_BITS..=MAX_UNTYPED_BITS).contains(&m.bits)
                || !m.base.aligned(u32::from(m.bits))
            {
                return Err(Fault::BadAddress(m.base.raw()));
            }
            // Like the first: not zeroed here, and nothing of it read.
            let object = Header::create(
                &mut mem,
                keys,
                m.header,
                NewHeader {
                    kind: ObjectType::Untyped,
                    body: m.base,
                    bits: m.bits,
                    parent: None,
                    born: 0,
                    device: false,
                    zeroed: false,
                },
            )?;
            Self::boot_cap(&mut mem, keys, root, index, object, ObjectType::Untyped)?;
        }
        // A control object is its header: there is nothing else to
        // it, so the header names itself as the body.
        let mut control = |at: Phys, kind: ObjectType| {
            Header::create(
                &mut mem,
                keys,
                at,
                NewHeader {
                    kind,
                    body: at,
                    bits: columen_abi::OBJECT_HEADER_BITS,
                    parent: None,
                    born: 0,
                    device: false,
                    zeroed: true,
                },
            )
        };
        if let Some(at) = b.sched_control {
            let index = b.sched_control_index();
            if index <= BOOT_UNTYPED_INDEX || b.controls.is_some_and(|c| c.contains(&at)) {
                return Err(bad);
            }
            made[4] = Some((
                index,
                control(at, ObjectType::SchedControl)?,
                ObjectType::SchedControl,
            ));
        }
        if let Some([grant, iommu]) = b.controls {
            let (gi, ii) = (b.exec_grant_index(), b.iommu_control_index());
            if ii <= BOOT_UNTYPED_INDEX || grant == iommu {
                return Err(bad);
            }
            made = [
                made[0],
                made[1],
                Some((
                    gi,
                    control(grant, ObjectType::ExecGrant)?,
                    ObjectType::ExecGrant,
                )),
                Some((
                    ii,
                    control(iommu, ObjectType::IommuControl)?,
                    ObjectType::IommuControl,
                )),
                made[4],
                made[5],
                made[6],
            ];
        }
        if let Some(at) = b.irq_control {
            let index = b.irq_control_index();
            if index <= BOOT_UNTYPED_INDEX {
                return Err(bad);
            }
            made[5] = Some((
                index,
                control(at, ObjectType::IrqControl)?,
                ObjectType::IrqControl,
            ));
        }
        if let Some(at) = b.io_ports {
            let index = b.io_ports_index();
            if index <= BOOT_UNTYPED_INDEX {
                return Err(bad);
            }
            made[6] = Some((
                index,
                control(at, ObjectType::IoPorts)?,
                ObjectType::IoPorts,
            ));
        }
        // A processor whose kernel has a root of its own takes no half
        // of a top table for it.
        if b.kernel_half.is_some() && !M::Arch::KERNEL_HALF {
            return Err(bad);
        }
        // Everything named is apart from everything else named: what
        // a user can come to write (the memory the system is made
        // from, a device's) is not what the kernel keeps for itself
        // (the words every top table is made from, the cores' blocks,
        // the headers made here, what it owns besides), and no two of
        // the kernel's own are the same memory.
        let size = |bits: u8| 1u64.checked_shl(u32::from(bits));
        let root_bytes = words.checked_mul(8);
        let fixed = [
            Some((b.root_header, Some(HEADER_BYTES))),
            Some((b.root_body, root_bytes)),
            Some((b.untyped_header, Some(HEADER_BYTES))),
            Some((b.untyped_base, size(b.untyped_bits))),
            b.sched_control.map(|at| (at, Some(HEADER_BYTES))),
            b.irq_control.map(|at| (at, Some(HEADER_BYTES))),
            b.io_ports.map(|at| (at, Some(HEADER_BYTES))),
            b.published.map(|p| (p.header, Some(HEADER_BYTES))),
            b.published.map(|p| (p.page, size(PUBLISHED_BITS))),
            b.controls.map(|c| (c[0], Some(HEADER_BYTES))),
            b.controls.map(|c| (c[1], Some(HEADER_BYTES))),
            b.kernel_half.map(|at| (at, KERNEL_HALF.checked_mul(8))),
            b.cores.map(|c| (c.base, c.words().checked_mul(8))),
            b.groups.map(|g| (g.base, g.bytes())),
        ];
        let pieces = fixed
            .into_iter()
            .flatten()
            .chain(b.devices.iter().map(|d| (d.header, Some(HEADER_BYTES))))
            .chain(b.devices.iter().map(|d| (d.base, size(d.bits))))
            .chain(b.more.iter().map(|m| (m.header, Some(HEADER_BYTES))))
            .chain(b.more.iter().map(|m| (m.base, size(m.bits))))
            .chain(b.owned.iter().map(|o| (o.base, Some(o.bytes))));
        for (n, (from, bytes)) in pieces.clone().enumerate() {
            let end = bytes
                .filter(|bytes| *bytes != 0)
                .and_then(|bytes| from.raw().checked_add(bytes))
                .ok_or(Fault::BadAddress(from.raw()))?;
            for (other, other_bytes) in pieces.clone().skip(n.saturating_add(1)) {
                let other_end = other_bytes
                    .and_then(|bytes| other.raw().checked_add(bytes))
                    .ok_or(Fault::BadAddress(other.raw()))?;
                if end > other.raw() && other_end > from.raw() {
                    return Err(Fault::BadAddress(other.raw()));
                }
            }
        }
        if let Some(c) = b.cores {
            if !c.valid() {
                return Err(bad);
            }
            mem.zero(c.base, c.words())?;
        }
        for (index, object, kind) in made.into_iter().flatten() {
            Self::boot_cap(&mut mem, keys, root, index, object, kind)?;
        }
        // The page the kernel publishes: a frame with no untyped
        // object behind it, zero until the kernel writes it, and a
        // capability that reads and revokes and no more.
        if let Some(p) = b.published {
            let index = b.published_index();
            if index <= BOOT_UNTYPED_INDEX || !p.page.aligned(u32::from(PUBLISHED_BITS)) {
                return Err(Fault::BadAddress(p.page.raw()));
            }
            let words = 1u64
                .checked_shl(u32::from(PUBLISHED_BITS).saturating_sub(3))
                .ok_or(bad)?;
            mem.zero(p.page, words)?;
            let object = Header::create(
                &mut mem,
                keys,
                p.header,
                NewHeader {
                    kind: ObjectType::Frame,
                    body: p.page,
                    bits: PUBLISHED_BITS,
                    parent: None,
                    born: 0,
                    device: false,
                    zeroed: true,
                },
            )?;
            object.publish(&mut mem, keys)?;
            Self::boot_cap_with(
                &mut mem,
                keys,
                root,
                index,
                object,
                (ObjectType::Frame, Rights::READ.union(Rights::REVOKE)),
            )?;
        }
        // No Device object yet: one is issued for a group when the
        // holder of the IommuControl capability asks. Until then
        // nothing at a group's place reads as a header.
        if let Some(g) = b.groups {
            if !(1..=MOST_GROUPS).contains(&g.count)
                || !g.base.aligned(u32::from(columen_abi::OBJECT_HEADER_BITS))
            {
                return Err(bad);
            }
            mem.zero(
                g.base,
                u64::from(g.count).saturating_mul(2 * crate::layout::HEADER_WORDS),
            )?;
        }
        Ok((
            Kernel {
                mem,
                keys,
                clock: 1,
                emptied: None,
                cores: b.cores,
                kernel_half: b.kernel_half,
                posted: 0,
                asked: 0,
                caller: None,
                step_from: 0,
                most: 0,
                first: true,
                published: b.published.map(|p| p.header),
                groups: b.groups,
                changed: [0; GROUP_WORDS],
                gained: 0,
                numbers: [0; 4],
                lowered: 0,
                joined: [0; 64],
                entry: 1,
                turn: None,
                waited: None,
                time: 0,
                back: 0,
                below: 0,
                timed_waits: 0,
                most_owed: u64::MAX,
                #[cfg(any(test, feature = "test-memory"))]
                zero_step: columen_abi::ZERO_STEP,
                #[cfg(any(test, feature = "free-dispatch"))]
                free: false,
                #[cfg(any(test, feature = "free-dispatch"))]
                passes: crate::ready::MOST_PASSED,
            },
            root,
        ))
    }

    /// Put the capability to an object made at boot into the root
    /// CNode: the first and only one, with every right.
    fn boot_cap(
        mem: &mut M,
        keys: Keys,
        root: Header,
        index: u32,
        object: Header,
        kind: ObjectType,
    ) -> Result<(), Fault> {
        Self::boot_cap_with(mem, keys, root, index, object, (kind, Rights::ALL))
    }

    /// The same with the rights named.
    fn boot_cap_with(
        mem: &mut M,
        keys: Keys,
        root: Header,
        index: u32,
        object: Header,
        (kind, rights): (ObjectType, Rights),
    ) -> Result<(), Fault> {
        let s = SlotAt::in_cnode(mem, root, index)?.ok_or(Fault::BadAddress(root.at().raw()))?;
        if s.cap(mem, keys)?.is_some() {
            return Err(Fault::BadAddress(object.at().raw()));
        }
        object.set_caps(mem, 1)?;
        s.fill(
            mem,
            keys,
            CapWord {
                object,
                kind,
                rights,
                zombie: false,
                revoking: false,
                device: None,
            },
            crate::ports::boot_badge(kind),
            0,
        )
    }

    /// The memory, to read.
    pub fn mem(&self) -> &M {
        &self.mem
    }

    /// The memory, to write as a program does that has a frame mapped
    /// to write: for whoever checks the kernel from outside. Never in
    /// an image.
    #[cfg(feature = "test-memory")]
    pub fn mem_mut(&mut self) -> &mut M {
        &mut self.mem
    }

    /// Make the check of the header at `at`, or of the slot, go with
    /// the words as they are now, so that a word changed there is not
    /// found by its check but by what the rest of the state says. For
    /// the test of the sweep.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    #[cfg(feature = "test-memory")]
    pub fn recheck(&mut self, at: Phys, is_slot: bool) -> Result<(), Fault> {
        if is_slot {
            SlotAt::recheck(&mut self.mem, self.keys, at)
        } else {
            Header::recheck(&mut self.mem, self.keys, at)
        }
    }

    /// The stamp the next capability or object gets.
    pub fn clock(&self) -> u64 {
        self.clock
    }

    /// The capability in a slot, a zombie included.
    ///
    /// # Errors
    /// A `Fault` if the slot or its object does not verify.
    pub fn cap(&self, s: SlotAt) -> Result<Option<CapWord>, Fault> {
        s.cap(&self.mem, self.keys)
    }

    /// The kernel's own slot of a CNode, index 0, which no call names.
    ///
    /// # Errors
    /// `Corrupt` if `cnode` is not a CNode.
    pub fn park_slot(&self, cnode: Header) -> Result<SlotAt, Fault> {
        SlotAt::park(&self.mem, cnode)
    }

    /// The tree links of an occupied slot.
    ///
    /// # Errors
    /// A `Fault` if a link does not lead to an occupied slot.
    pub fn links(&self, s: SlotAt) -> Result<SlotLinks, Fault> {
        Ok(SlotLinks {
            prev: self.link(s, slot::PREV)?,
            next: self.link(s, slot::NEXT)?,
            first_child: self.first(s)?,
            last_child: self.last(s)?,
            depth: self.depth(s)?,
            mark: self.word(s, slot::MARK)?,
        })
    }

    // ---- words and links of a slot ----

    pub(crate) fn word(&self, s: SlotAt, n: u64) -> Result<u64, Fault> {
        self.mem
            .load(s.at().word(n).ok_or(Fault::BadAddress(s.at().raw()))?)
    }

    fn set_word(&mut self, s: SlotAt, n: u64, value: u64) -> Result<(), Fault> {
        self.mem.store(
            s.at().word(n).ok_or(Fault::BadAddress(s.at().raw()))?,
            value,
        )
    }

    pub(crate) fn link(&self, s: SlotAt, n: u64) -> Result<Link, Fault> {
        let w = self.word(s, n)?;
        let raw = ADDRESS.get(w);
        if raw == 0 {
            return Ok(None);
        }
        let to = SlotAt::from_link(&self.mem, self.keys, raw)?;
        Ok(Some((to, slot::IS_PARENT.get(w) != 0)))
    }

    fn set_link(&mut self, s: SlotAt, n: u64, link: Link) -> Result<(), Fault> {
        let w = match link {
            None => 0,
            Some((to, is_parent)) => ADDRESS
                .set(0, to.at().raw())
                .and_then(|w| slot::IS_PARENT.set(w, u64::from(is_parent)))
                .ok_or(Fault::Corrupt(s.at()))?,
        };
        self.set_word(s, n, w)
    }

    /// Point a link at another slot, keeping its flag.
    fn retarget(&mut self, s: SlotAt, n: u64, to: SlotAt) -> Result<(), Fault> {
        let w = ADDRESS
            .set(self.word(s, n)?, to.at().raw())
            .ok_or(Fault::Corrupt(s.at()))?;
        self.set_word(s, n, w)
    }

    pub(crate) fn first(&self, s: SlotAt) -> Result<Option<SlotAt>, Fault> {
        Ok(self.link(s, slot::FIRST_CHILD)?.map(|(to, _)| to))
    }

    pub(crate) fn last(&self, s: SlotAt) -> Result<Option<SlotAt>, Fault> {
        Ok(self.link(s, slot::LAST_CHILD)?.map(|(to, _)| to))
    }

    fn set_child(&mut self, s: SlotAt, n: u64, to: Option<SlotAt>) -> Result<(), Fault> {
        self.set_link(s, n, to.map(|t| (t, false)))
    }

    pub(crate) fn depth(&self, s: SlotAt) -> Result<u16, Fault> {
        u16::try_from(self.word(s, slot::DEPTH)?).map_err(|_| Fault::Corrupt(s.at()))
    }

    pub(crate) fn stamp(&mut self) -> Result<u64, Fault> {
        let now = self.clock;
        self.clock = now.checked_add(1).ok_or(Fault::BadAddress(now))?;
        Ok(now)
    }

    // ---- the derivation tree (model: tree.rs) ----

    /// Make `child` the first child of `parent`. `child` is unlinked.
    fn link_first_child(&mut self, parent: SlotAt, child: SlotAt) -> Result<(), Fault> {
        let old_first = self.first(parent)?;
        self.set_link(child, slot::PREV, Some((parent, true)))?;
        // An only child is also the last one, and points back up.
        self.set_link(
            child,
            slot::NEXT,
            Some((old_first.unwrap_or(parent), old_first.is_none())),
        )?;
        if let Some(f) = old_first {
            self.set_link(f, slot::PREV, Some((child, false)))?;
        } else {
            self.set_child(parent, slot::LAST_CHILD, Some(child))?;
        }
        self.set_child(parent, slot::FIRST_CHILD, Some(child))
    }

    /// Make `node` the next sibling of `after`. `node` is unlinked.
    fn link_after(&mut self, after: SlotAt, node: SlotAt) -> Result<(), Fault> {
        let old = self.link(after, slot::NEXT)?;
        self.set_link(node, slot::PREV, Some((after, false)))?;
        self.set_link(node, slot::NEXT, old)?;
        if let Some((x, to_parent)) = old {
            if to_parent {
                self.set_child(x, slot::LAST_CHILD, Some(node))?;
            } else {
                self.set_link(x, slot::PREV, Some((node, false)))?;
            }
        }
        self.set_link(after, slot::NEXT, Some((node, false)))
    }

    /// Take `node` out of its sibling list. Its children stay with it.
    fn unlink(&mut self, node: SlotAt) -> Result<(), Fault> {
        let prev = self.link(node, slot::PREV)?;
        let next = self.link(node, slot::NEXT)?;
        if let Some((p, prev_is_parent)) = prev {
            if prev_is_parent {
                let first = match next {
                    Some((x, false)) => Some(x),
                    _ => None,
                };
                self.set_child(p, slot::FIRST_CHILD, first)?;
            } else {
                self.set_link(p, slot::NEXT, next)?;
            }
        }
        if let Some((x, next_is_parent)) = next {
            if next_is_parent {
                let last = match prev {
                    Some((y, false)) => Some(y),
                    _ => None,
                };
                self.set_child(x, slot::LAST_CHILD, last)?;
            } else {
                self.set_link(x, slot::PREV, prev)?;
            }
        }
        self.set_link(node, slot::PREV, None)?;
        self.set_link(node, slot::NEXT, None)
    }

    /// Hand all of `node`'s children to its parent at once, right after
    /// `node` among its siblings.
    fn hoist_children(&mut self, node: SlotAt) -> Result<(), Fault> {
        let (Some(first), Some(last)) = (self.first(node)?, self.last(node)?) else {
            return Err(Fault::Corrupt(node.at()));
        };
        let next = self.link(node, slot::NEXT)?;
        self.set_link(first, slot::PREV, Some((node, false)))?;
        self.set_link(last, slot::NEXT, next)?;
        if let Some((x, next_is_parent)) = next {
            if next_is_parent {
                self.set_child(x, slot::LAST_CHILD, Some(last))?;
            } else {
                self.set_link(x, slot::PREV, Some((last, false)))?;
            }
        }
        self.set_link(node, slot::NEXT, Some((first, false)))?;
        self.set_child(node, slot::FIRST_CHILD, None)?;
        self.set_child(node, slot::LAST_CHILD, None)
    }

    /// End the revoke in progress on `node`, if there is one.
    pub(crate) fn end_revoke(&mut self, node: SlotAt) -> Result<(), Fault> {
        let Some(cap) = self.cap(node)? else {
            return Ok(());
        };
        if !cap.revoking {
            return Ok(());
        }
        // The thread whose revoke it was has none now.
        if let Some(thread) = node.revoker(&self.mem, self.keys)? {
            // The thread's end is read through the check of both ends.
            if !matches!(thread.revoking(&self.mem, self.keys), Ok(Some(at)) if at == node) {
                return Err(Fault::Corrupt(node.at()));
            }
            thread.set_revoking_slot(&mut self.mem, None)?;
            node.set_revoker(&mut self.mem, None)?;
        }
        node.set_revoking(&mut self.mem, false)?;
        self.set_word(node, slot::MARK, 0)?;
        let left = cap
            .object
            .revokes(&self.mem)?
            .checked_sub(1)
            .ok_or(Fault::Corrupt(cap.object.at()))?;
        cap.object.set_revokes(&mut self.mem, left)
    }

    /// Start a revoke on `node`: from now on nothing is derived from
    /// its object or from anything made from that object's memory.
    fn begin_revoke(&mut self, node: SlotAt) -> Result<(), Fault> {
        let cap = self.cap(node)?.ok_or(Fault::Corrupt(node.at()))?;
        if cap.revoking || cap.zombie {
            return Err(Fault::Corrupt(node.at()));
        }
        let mark = self.stamp()?;
        node.set_revoking(&mut self.mem, true)?;
        self.set_word(node, slot::MARK, mark)?;
        let more = cap
            .object
            .revokes(&self.mem)?
            .checked_add(1)
            .ok_or(Fault::Corrupt(cap.object.at()))?;
        cap.object.set_revokes(&mut self.mem, more)
    }

    /// Unlink a childless slot and take its capability out. The
    /// object's capability count is the caller's business.
    fn vacate(&mut self, node: SlotAt) -> Result<CapWord, Fault> {
        if self.first(node)?.is_some() {
            return Err(Fault::Corrupt(node.at()));
        }
        self.end_revoke(node)?;
        self.bereave(node)?;
        // A mapping goes with the capability it was made through, and
        // an executable one also with the ticket or grant that allowed
        // it.
        if node.mapping(&self.mem)?.is_none() {
            if let Some(frame) = node.peer(&self.mem, self.keys)? {
                self.drop_mapping(frame)?;
            }
        }
        self.drop_mapping(node)?;
        self.unlink(node)?;
        let cap = self.cap(node)?.ok_or(Fault::Corrupt(node.at()))?;
        node.clear(&mut self.mem)?;
        if let Some(n) = self.emptied.as_mut() {
            *n = n.wrapping_add(1);
        }
        Ok(cap)
    }

    /// Release an object nothing names any more: its header is zeroed,
    /// and its memory is its parent's again. An untyped object kept
    /// only because objects made from it were alive goes with the last
    /// of them, so this walks up the untyped parents, each smaller
    /// than the next.
    pub(crate) fn release(&mut self, h: Header) -> Result<(), Fault> {
        let mut at = h;
        for _ in 0..=MAX_UNTYPED_BITS {
            if at.caps(&self.mem)? != 0
                || at.children(&self.mem)? != 0
                || at.revokes(&self.mem)? != 0
                || at.is_dying(&self.mem)?
                || at.holds(&self.mem)? != 0
            {
                return Err(Fault::Corrupt(at.at()));
            }
            let parent = at.parent(&self.mem, self.keys)?;
            self.free_number(at)?;
            at.destroy(&mut self.mem)?;
            let Some(p) = parent else {
                return Ok(());
            };
            let left = p
                .children(&self.mem)?
                .checked_sub(1)
                .ok_or(Fault::Corrupt(p.at()))?;
            p.set_children(&mut self.mem, left)?;
            if left != 0 {
                return Ok(());
            }
            p.set_marks(&mut self.mem, (0, 0))?;
            p.set_header_bytes(&mut self.mem, 0)?;
            if p.caps(&self.mem)? != 0 {
                return Ok(());
            }
            at = p;
        }
        Err(Fault::Corrupt(h.at()))
    }

    /// Release an emptied member of a destruction.
    fn release_member(&mut self, h: Header) -> Result<(), Fault> {
        h.settle(&mut self.mem)?;
        // What a record names stays until the record is retired.
        if h.holds(&self.mem)? != 0 {
            return Ok(());
        }
        self.release(h)
    }

    /// Empty a slot that has no children and is not a zombie. If it
    /// held the last capability to its object the object goes: at
    /// once, or, for a CNode, for a thread whose root CNode takes
    /// steps to let go and for an endpoint with threads waiting, by
    /// turning the slot into a zombie.
    ///
    /// `rounds` is how many more times this may be reached from
    /// itself: emptying a thread's last slot empties the thread's own
    /// slots the same way. Whoever is not part of that circle
    /// passes [`LEAF_ROUNDS`]; the circle passes on what it was given.
    pub(crate) fn clear_leaf(&mut self, node: SlotAt, rounds: u8) -> Result<(), Fault> {
        let cap = self.cap(node)?.ok_or(Fault::Corrupt(node.at()))?;
        if self.first(node)?.is_some() || cap.zombie {
            return Err(Fault::Corrupt(node.at()));
        }
        let o = cap.object;
        let stays = cap.kind == ObjectType::Thread && self.thread_stays(o)?;
        let waited_at =
            cap.kind == ObjectType::Endpoint && o.queue(&self.mem, self.keys)?.is_some();
        if o.caps(&self.mem)? == 1 && (cap.kind == ObjectType::CNode || stays || waited_at) {
            // Stay in the slot and in the tree until the CNode is
            // empty, the thread's own slots have been dealt with, or
            // every thread waiting at the endpoint has been woken.
            self.end_revoke(node)?;
            node.set_zombie(&mut self.mem, true)?;
            o.set_dying(&mut self.mem, true)?;
            o.set_zombie_slot(&mut self.mem, Some(node))?;
            // A thread stops being one at once: only the slots that
            // take steps are left to empty.
            if stays {
                self.detach_thread(o, rounds)?;
            }
            // And if this was a thread's root CNode, the thread has
            // none.
            return self.bereave(node);
        }
        self.vacate(node)?;
        // A capability to a frame of device memory is one of what was
        // made from its device untyped object, which is `o`. With the
        // last of them the object is whole again, and goes if nothing
        // names it.
        if cap.device.is_some() {
            let left = o
                .children(&self.mem)?
                .checked_sub(1)
                .ok_or(Fault::Corrupt(o.at()))?;
            o.set_children(&mut self.mem, left)?;
            // Not while a record names one of its frames: a core may
            // still reach the device's registers there.
            if left == 0 && o.holds(&self.mem)? == 0 {
                o.set_marks(&mut self.mem, (0, 0))?;
                if o.caps(&self.mem)? == 0 {
                    self.release(o)?;
                }
            }
            return Ok(());
        }
        let left = o
            .caps(&self.mem)?
            .checked_sub(1)
            .ok_or(Fault::Corrupt(o.at()))?;
        o.set_caps(&mut self.mem, left)?;
        if left == 0 {
            self.note_thread(o)?;
        }
        // The last capability to a page table, an address space or a
        // DMA domain is gone: the table comes out as it is.
        if left == 0 {
            self.detach(o, rounds)?;
        }
        // An untyped object with live objects in it stays until they
        // go, and what a record names until the record is retired.
        if left == 0 && o.children(&self.mem)? == 0 && o.holds(&self.mem)? == 0 {
            self.release(o)?;
        }
        Ok(())
    }

    /// Fold the destruction rooted at the zombie in `at` into the one
    /// rooted at `root`.
    fn adopt(&mut self, root: Header, at: SlotAt) -> Result<(), Fault> {
        let corrupt = Fault::Corrupt(at.at());
        let other = self.cap(at)?.ok_or(corrupt)?.object;
        if other == root
            || !other.is_dying(&self.mem)?
            || other.zombie_slot(&self.mem, self.keys)? != Some(at)
        {
            return Err(corrupt);
        }
        let husk = other.husk(&self.mem, self.keys)?;
        let head = other.head(&self.mem, self.keys)?;
        let tail = other.tail(&self.mem, self.keys)?;
        self.vacate(at)?;
        // The other root's husk held only the slot just emptied. If it
        // is already off the list it can go; otherwise it is still a
        // member and is released when its turn comes.
        if let Some(h) = husk {
            if h.is_parked(&self.mem)? {
                self.release_member(h)?;
            }
        }
        let old_head = root.head(&self.mem, self.keys)?;
        if let Some(last) = tail {
            last.set_next_member(&mut self.mem, old_head)?;
        }
        other.set_caps(&mut self.mem, 0)?;
        self.note_thread(other)?;
        other.set_zombie_slot(&mut self.mem, None)?;
        other.set_husk(&mut self.mem, None)?;
        other.set_head(&mut self.mem, None)?;
        other.set_tail(&mut self.mem, None)?;
        other.set_next_member(&mut self.mem, if tail.is_some() { head } else { old_head })?;
        root.set_head(&mut self.mem, Some(other))?;
        if root.tail(&self.mem, self.keys)?.is_none() {
            root.set_tail(&mut self.mem, Some(tail.unwrap_or(other)))?;
        }
        Ok(())
    }

    /// Whether the untyped object `h` is the memory `memory` or was
    /// made from it. With no memory named, everything is.
    pub(crate) fn within(&self, h: Header, memory: Option<Header>) -> Result<bool, Fault> {
        let Some(memory) = memory else {
            return Ok(true);
        };
        let mut at = Some(h);
        for _ in 0..=MAX_UNTYPED_BITS {
            match at {
                Some(a) if a == memory => return Ok(true),
                Some(a) => at = a.parent(&self.mem, self.keys)?,
                None => return Ok(false),
            }
        }
        Err(Fault::Corrupt(h.at()))
    }

    /// Whether derivation from `h` is stopped: a revoke is in progress
    /// on a capability to it or to an untyped object it was made from.
    pub(crate) fn blocked(&self, h: Header) -> Result<bool, Fault> {
        self.blocked_but(h, None)
    }

    /// `blocked`, as it would be once the revoke in progress on one
    /// capability to `ended` had been given up.
    pub(crate) fn blocked_but(&self, h: Header, ended: Option<Header>) -> Result<bool, Fault> {
        let mut at = h;
        for _ in 0..=MAX_UNTYPED_BITS {
            let mine = u32::from(ended == Some(at));
            if at.revokes(&self.mem)? > mine {
                return Ok(true);
            }
            match at.parent(&self.mem, self.keys)? {
                Some(p) => at = p,
                None => return Ok(false),
            }
        }
        Err(Fault::Corrupt(h.at()))
    }

    /// Move the zombie in `at` to the first slot of its own CNode. Its
    /// place in the derivation tree stays, so a revoke above still
    /// finds it and finishes the destruction; nothing else can.
    fn park(&mut self, at: SlotAt) -> Result<(), Fault> {
        let corrupt = Fault::Corrupt(at.at());
        let cap = self.cap(at)?.ok_or(corrupt)?;
        let o = cap.object;
        let to = SlotAt::park(&self.mem, o)?;
        if !cap.zombie
            || cap.revoking
            || self.first(at)?.is_some()
            || !o.is_dying(&self.mem)?
            || o.zombie_slot(&self.mem, self.keys)? != Some(at)
            || o.husk(&self.mem, self.keys)?.is_some()
            || !to.is_empty(&self.mem)?
        {
            return Err(corrupt);
        }
        let prev = self.link(at, slot::PREV)?;
        let next = self.link(at, slot::NEXT)?;
        let held = at.holder(&self.mem, self.keys)?.is_some();
        at.move_to(&mut self.mem, self.keys, to)?;
        // If it came out of a thread's own slot it is no longer there.
        if held {
            to.set_holder(&mut self.mem, None)?;
        }
        if let Some((p, prev_is_parent)) = prev {
            let n = if prev_is_parent {
                slot::FIRST_CHILD
            } else {
                slot::NEXT
            };
            self.retarget(p, n, to)?;
        }
        if let Some((x, next_is_parent)) = next {
            let n = if next_is_parent {
                slot::LAST_CHILD
            } else {
                slot::PREV
            };
            self.retarget(x, n, to)?;
        }
        o.set_zombie_slot(&mut self.mem, Some(to))
    }

    /// One step of the destruction rooted at `root`. Returns whether it
    /// is finished, in which case the root's slot is empty.
    ///
    /// `rounds` is how many more destructions a revoke met on the way
    /// may step into ([`STEP_ROUNDS`] from outside the circle of
    /// `destroy_step`, `slot_step` and `revoke_step`).
    fn destroy_step(&mut self, root: Header, rounds: u8) -> Result<bool, Fault> {
        let corrupt = Fault::Corrupt(root.at());
        let root_slot = root.zombie_slot(&self.mem, self.keys)?.ok_or(corrupt)?;
        if !root.is_dying(&self.mem)? {
            return Err(corrupt);
        }
        let root_memory = root.parent(&self.mem, self.keys)?;
        // Members first, the root itself last.
        let cur = root.head(&self.mem, self.keys)?.unwrap_or(root);
        // An endpoint has no slots to empty: it has threads to wake,
        // one a step.
        if cur.kind(&self.mem)? == ObjectType::Endpoint {
            if let Some((thread, _)) = self.first_waiter(cur)? {
                self.cancel_wait(thread, Error::PeerGone)?;
                return Ok(false);
            }
        }
        let mut scan = cur.scan(&self.mem)?;
        // The slots a user could name: all but the first.
        let limit = cur.slots(&self.mem)?.checked_sub(1).ok_or(corrupt)?;
        // A thread's slots are passed in the step that finds them
        // empty: a thread with nothing left in it goes in one step,
        // as one that was never a zombie does.
        if cur.kind(&self.mem)? == ObjectType::Thread {
            for _ in 0..limit {
                let Some(next) = scan.checked_add(1).filter(|n| *n <= limit) else {
                    break;
                };
                let at = SlotAt::holding(&self.mem, cur, next)?.ok_or(corrupt)?;
                if !at.is_empty(&self.mem)? {
                    break;
                }
                scan = next;
            }
            cur.set_scan(&mut self.mem, scan)?;
        }
        let next_scan = scan.checked_add(1).ok_or(corrupt)?;
        if scan < limit {
            let at = SlotAt::holding(&self.mem, cur, next_scan)?.ok_or(corrupt)?;
            match self.cap(at)? {
                None => cur.set_scan(&mut self.mem, next_scan)?,
                Some(_) if at == root_slot => {
                    // The root's own zombie stays until the very end.
                    // If it sits in a member, that member is kept as a
                    // husk.
                    if cur != root {
                        root.set_husk(&mut self.mem, Some(cur))?;
                    }
                    cur.set_scan(&mut self.mem, next_scan)?;
                }
                // A destruction finishes only what was made from the
                // same memory as its root. Another object's unfinished
                // destruction is set aside in that object's own slot,
                // for whoever takes its memory back.
                Some(cap) if cap.zombie => {
                    if cap.object.parent(&self.mem, self.keys)? == root_memory {
                        self.adopt(root, at)?;
                    } else {
                        self.park(at)?;
                    }
                }
                // And it takes back what was made through an untyped
                // capability only for memory within its root's. For
                // other memory the capability is dropped like a copy.
                Some(cap)
                    if cap.kind == ObjectType::Untyped
                        && self.first(at)?.is_some()
                        && !self.within(cap.object, root_memory)? =>
                {
                    // Never the capability made at boot, which has
                    // nothing above it to hand them to.
                    if self.link(at, slot::PREV)?.is_none() {
                        return Err(Fault::Corrupt(at.at()));
                    }
                    self.hoist_children(at)?;
                    self.clear_leaf(at, LEAF_ROUNDS)?;
                }
                Some(_) => self.slot_step(at, Some(root), rounds)?,
            }
            return Ok(false);
        }
        if cur != root {
            // A member is empty: take it off the list and release it.
            let next = cur.next_member(&self.mem, self.keys)?;
            root.set_head(&mut self.mem, next)?;
            if next.is_none() {
                root.set_tail(&mut self.mem, None)?;
            }
            cur.set_next_member(&mut self.mem, None)?;
            if root.husk(&self.mem, self.keys)? == Some(cur) {
                cur.set_parked(&mut self.mem, true)?;
            } else {
                self.release_member(cur)?;
            }
            return Ok(false);
        }
        // Everything is empty: drop the zombie, the husk and the root.
        let husk = root.husk(&self.mem, self.keys)?;
        self.vacate(root_slot)?;
        if let Some(h) = husk {
            self.release_member(h)?;
        }
        root.set_caps(&mut self.mem, 0)?;
        self.note_thread(root)?;
        self.release_member(root)?;
        Ok(true)
    }

    /// One step of deleting the descendants of `node`, which has a
    /// child: remove one descendant that has no children of its own.
    /// Leaves go first and nothing changes place.
    fn revoke_step(
        &mut self,
        node: SlotAt,
        chain: Option<Header>,
        rounds: u8,
    ) -> Result<(), Fault> {
        let corrupt = Fault::Corrupt(node.at());
        let mut child = self.first(node)?.ok_or(corrupt)?;
        let mut links = 0u16;
        while let Some(deeper) = self.first(child)? {
            links = links.checked_add(1).ok_or(corrupt)?;
            if links > MAX_DEPTH {
                return Err(corrupt);
            }
            child = deeper;
        }
        let cap = self.cap(child)?.ok_or(corrupt)?;
        if !cap.zombie {
            return self.clear_leaf(child, LEAF_ROUNDS);
        }
        // The child is the root of a destruction.
        let other = cap.object;
        match chain {
            // Ours: it stays to the end, but `node` has to go. It moves
            // out beside `node`, below everything above `node`.
            Some(root) if root == other => {
                self.unlink(child)?;
                self.link_after(node, child)
            }
            // Someone else's, met while destroying: part of ours now.
            Some(root) => self.adopt(root, child),
            // Met by a revoke: the revoker finishes it. A step of that
            // destruction names its root wherever it revokes, so it
            // never comes here again; the count says so.
            None => {
                let fewer = rounds.checked_sub(1).ok_or(corrupt)?;
                self.destroy_step(other, fewer).map(|_| ())
            }
        }
    }

    /// One step towards emptying an occupied slot that is not a zombie.
    fn slot_step(&mut self, node: SlotAt, chain: Option<Header>, rounds: u8) -> Result<(), Fault> {
        let cap = self.cap(node)?.ok_or(Fault::Corrupt(node.at()))?;
        if cap.zombie {
            return Err(Fault::Corrupt(node.at()));
        }
        if self.first(node)?.is_none() {
            self.clear_leaf(node, LEAF_ROUNDS)
        } else if cap.kind == ObjectType::Untyped && has(cap.rights, Rights::REVOKE) {
            // What was made through an owner's untyped capability goes
            // with it.
            if !cap.revoking {
                self.begin_revoke(node)?;
            }
            self.revoke_step(node, chain, rounds)
        } else {
            // Both in one step, so that no capability is seen beside
            // one it was copied from while that one still exists.
            self.hoist_children(node)?;
            self.clear_leaf(node, LEAF_ROUNDS)
        }
    }

    pub(crate) fn remove_slot(&mut self, node: SlotAt, budget: &mut Budget) -> Result<(), Halt> {
        loop {
            let Some(cap) = self.cap(node)? else {
                return Ok(());
            };
            self.tick(budget)?;
            if cap.zombie {
                self.destroy_step(cap.object, STEP_ROUNDS)?;
            } else {
                self.slot_step(node, None, STEP_ROUNDS)?;
            }
        }
    }

    fn remove_descendants(&mut self, node: SlotAt, budget: &mut Budget) -> Result<(), Halt> {
        loop {
            let Some(cap) = self.cap(node)? else {
                return Ok(());
            };
            if cap.zombie || self.first(node)?.is_none() {
                return Ok(());
            }
            // Pay for a step before the mark goes up: stopping everyone
            // else's derivation is never free.
            self.tick(budget)?;
            if !cap.revoking {
                self.begin_revoke(node)?;
            }
            self.revoke_step(node, None, STEP_ROUNDS)?;
        }
    }

    // ---- the calls (model: ops.rs) ----

    /// The slot a name leads to, if it is a slot of a live CNode.
    pub(crate) fn validate(&self, name: SlotName) -> Result<SlotAt, Stop> {
        let cnode = Header::from_link(&self.mem, self.keys, name.cnode.at().raw())?;
        if cnode.kind(&self.mem)? != ObjectType::CNode || cnode.is_dying(&self.mem)? {
            return Err(Error::InvalidSlot.into());
        }
        SlotAt::in_cnode(&self.mem, cnode, name.index)?.ok_or(Error::InvalidSlot.into())
    }

    /// Like `validate`, and also the zombie's slot in a dying CNode, so
    /// that a delete that was preempted can be made again.
    fn validate_resume(&self, name: SlotName) -> Result<SlotAt, Stop> {
        let cnode = Header::from_link(&self.mem, self.keys, name.cnode.at().raw())?;
        if cnode.kind(&self.mem)? != ObjectType::CNode {
            return Err(Error::InvalidSlot.into());
        }
        let at = SlotAt::in_cnode(&self.mem, cnode, name.index)?.ok_or(Error::InvalidSlot)?;
        if cnode.is_dying(&self.mem)? && !self.cap(at)?.is_some_and(|c| c.zombie) {
            return Err(Error::InvalidSlot.into());
        }
        Ok(at)
    }

    /// The slot a name leads to, for reading from outside.
    ///
    /// # Errors
    /// `InvalidSlot` if it is not a slot of a live CNode.
    pub fn slot(&self, name: SlotName) -> Result<SlotAt, Stop> {
        self.validate(name)
    }

    /// Copy the capability in `src` to the empty slot `dst`, keeping
    /// only the rights also in `mask`, and never the owner's right.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `OccupiedSlot`, `RevokeInProgress`,
    /// `TooDeep`.
    pub fn copy(&mut self, src: SlotName, dst: SlotName, mask: Rights) -> Result<(), Stop> {
        self.derive(src, dst, without(mask, Rights::REVOKE), None, None)
    }

    /// Like [`Kernel::copy`], but the copy keeps the owner's right if
    /// the source has it and `mask` asks for it.
    ///
    /// # Errors
    /// As `copy`.
    pub fn copy_owner(&mut self, src: SlotName, dst: SlotName, mask: Rights) -> Result<(), Stop> {
        self.derive(src, dst, mask, None, None)
    }

    /// Like [`Kernel::copy`], and also set the badge.
    ///
    /// # Errors
    /// As `copy`, plus `NotBadgeable` and `BadArgument` (a zero badge).
    pub fn mint(
        &mut self,
        src: SlotName,
        dst: SlotName,
        mask: Rights,
        badge: u64,
    ) -> Result<(), Stop> {
        self.derive(src, dst, mask, Some(badge), None)
    }

    /// Make a child of the capability in `src` in the empty slot
    /// `dst`. `make` turns a child of the unbound ExecGrant into a
    /// bound capability or a ticket; the caller has checked that the
    /// source may be used so.
    pub(crate) fn derive(
        &mut self,
        src: SlotName,
        dst: SlotName,
        mask: Rights,
        badge: Option<u64>,
        make: Option<GrantFor>,
    ) -> Result<(), Stop> {
        let d = self.validate(dst)?;
        self.derive_into(src, d, dst.cnode, mask, badge, make)
    }

    /// Everything that can refuse `derive_into`, and what it would
    /// write. Reads only. `more` is how many capabilities the call in
    /// progress will already have added to the same count by the time
    /// this one is made: a message's items are all checked before any
    /// is moved.
    pub(crate) fn derivable(
        &self,
        src: SlotName,
        d: SlotAt,
        inside: Header,
        badge: Option<u64>,
        make: Option<GrantFor>,
        more: u32,
    ) -> Result<Derived, Stop> {
        let s = self.validate(src)?;
        let cap = self.cap(s)?.filter(|c| !c.zombie).ok_or(Error::EmptySlot)?;
        if !d.is_empty(&self.mem)? {
            return Err(Error::OccupiedSlot.into());
        }
        // Nothing is derived from an object under revoke, and nothing
        // is put into a CNode that a revoke is about to destroy.
        if self.blocked(cap.object)? || self.blocked(inside)? {
            return Err(Error::RevokeInProgress.into());
        }
        // The unbound ExecGrant is the authority to vouch for code.
        // Only its owner passes it on; whoever was handed it to use
        // cannot (review finding C5-1). Making a ticket or a bound
        // capability is using it.
        let is = s.grant(&self.mem)?;
        if cap.kind == ObjectType::ExecGrant
            && make.is_none()
            && is.is_none()
            && !has(cap.rights, Rights::REVOKE)
        {
            return Err(Error::NoRights.into());
        }
        let depth = self
            .depth(s)?
            .checked_add(1)
            .filter(|d| *d <= MAX_DEPTH)
            .ok_or(Error::TooDeep)?;
        let minting = badge.is_some();
        let old_badge = s.badge(&self.mem)?;
        let badge = match badge {
            None => old_badge,
            Some(0) => return Err(Error::BadArgument.into()),
            Some(b) => {
                crate::ports::may_badge(cap.kind, old_badge, b)?;
                b
            }
        };
        // The count of capabilities to one object is 32 bits. A machine
        // with room for more slots than that is refused the next one.
        // The capabilities to the frames of one device untyped object
        // are counted together, on that object, as what was made from
        // it: a frame of device memory has no header to count on.
        let count = if cap.device.is_some() {
            cap.object.children(&self.mem)?
        } else {
            cap.object.caps(&self.mem)?
        };
        let count = count
            .checked_add(more)
            .and_then(|c| c.checked_add(1))
            .ok_or(Error::NoMemory)?;
        Ok(Derived {
            s,
            cap,
            depth,
            badge,
            minting,
            is,
            count,
        })
    }

    /// `derive` into a slot the caller vouches for: a CNode's slot
    /// already found, or one of a thread's own, which no name a cell
    /// can give reaches. `inside` is the CNode or the thread.
    pub(crate) fn derive_into(
        &mut self,
        src: SlotName,
        d: SlotAt,
        inside: Header,
        mask: Rights,
        badge: Option<u64>,
        make: Option<GrantFor>,
    ) -> Result<(), Stop> {
        let Derived {
            s,
            cap,
            depth,
            badge,
            minting,
            is,
            count,
        } = self.derivable(src, d, inside, badge, make, 0)?;
        // Commit. Nothing below is refused.
        let born = self.stamp()?;
        if cap.device.is_some() {
            cap.object.set_children(&mut self.mem, count)?;
        } else {
            cap.object.set_caps(&mut self.mem, count)?;
        }
        let mut rights = cap.rights.intersect(mask);
        if minting {
            // A badged capability is one handed to someone else.
            rights = without(rights, Rights::REVOKE);
        }
        d.fill_grant(
            &mut self.mem,
            self.keys,
            CapWord {
                rights,
                zombie: false,
                revoking: false,
                ..cap
            },
            badge,
            born,
            // A copy of a bound capability is bound the same way, and
            // a copy of a ticket vouches for the same frame.
            make.or(is),
        )?;
        self.set_word(d, slot::DEPTH, u64::from(depth))?;
        if matches!(
            inside.kind(&self.mem)?,
            ObjectType::Thread | ObjectType::IrqHandler
        ) {
            d.set_holder(&mut self.mem, Some(inside))?;
        }
        self.link_first_child(s, d)?;
        Ok(())
    }

    /// Everything that can refuse `move_cap`: the two slots and the
    /// capability. Reads only.
    pub(crate) fn movable(
        &self,
        src: SlotName,
        dst: SlotName,
    ) -> Result<(SlotAt, SlotAt, CapWord), Stop> {
        let s = self.validate(src)?;
        let d = self.validate(dst)?;
        let cap = self.cap(s)?.filter(|c| !c.zombie).ok_or(Error::EmptySlot)?;
        if !d.is_empty(&self.mem)? {
            return Err(Error::OccupiedSlot.into());
        }
        // A capability to untyped memory with nothing above it in the
        // tree is one made at boot. It stays in a CNode made at boot
        // (review finding C-L1): in a CNode made from memory a
        // destruction from other memory could drop it and leave what
        // was made through it out of any revoke's reach.
        if self.link(s, slot::PREV)?.is_none()
            && cap.kind == ObjectType::Untyped
            && dst.cnode.parent(&self.mem, self.keys)?.is_some()
        {
            return Err(Error::BadArgument.into());
        }
        if cap.revoking || self.blocked(dst.cnode)? {
            return Err(Error::RevokeInProgress.into());
        }
        Ok((s, d, cap))
    }

    /// Move the capability in `src` to the empty slot `dst`, with its
    /// place in the derivation tree. A capability with a revoke in
    /// progress on it stays where it is.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `OccupiedSlot`, `RevokeInProgress`;
    /// `BadArgument` for a capability to untyped memory made at boot and
    /// a destination in a CNode that was not.
    pub fn move_cap(&mut self, src: SlotName, dst: SlotName) -> Result<(), Stop> {
        let (s, d, _) = self.movable(src, dst)?;
        let prev = self.link(s, slot::PREV)?;
        // At most four links point at `src`: from whatever is before
        // it, from whatever is after it, and from its first and last
        // child.
        let next = self.link(s, slot::NEXT)?;
        let first = self.first(s)?;
        let last = self.last(s)?;
        // And the two ends of an executable mapping name each other.
        let peer = s.peer(&self.mem, self.keys)?;
        s.move_to(&mut self.mem, self.keys, d)?;
        if let Some(p) = peer {
            p.set_peer(&mut self.mem, Some(d))?;
        }
        if let Some((p, prev_is_parent)) = prev {
            let n = if prev_is_parent {
                slot::FIRST_CHILD
            } else {
                slot::NEXT
            };
            self.retarget(p, n, d)?;
        }
        if let Some((x, next_is_parent)) = next {
            let n = if next_is_parent {
                slot::LAST_CHILD
            } else {
                slot::PREV
            };
            self.retarget(x, n, d)?;
        }
        if let Some(c) = first {
            self.retarget(c, slot::PREV, d)?;
        }
        if let Some(c) = last {
            self.retarget(c, slot::NEXT, d)?;
        }
        Ok(())
    }

    /// Remove the capability in `slot`, and what goes with it (kernel
    /// spec §3.3): copies made from it pass to its parent; what was
    /// made through an owner's untyped capability is deleted; the last
    /// capability to a CNode destroys the CNode, in steps paid by this
    /// caller. Deleting an empty slot succeeds.
    ///
    /// # Errors
    /// `InvalidSlot`.
    pub fn delete(&mut self, slot: SlotName, budget: u32) -> Result<Progress, Stop> {
        let at = self.validate_resume(slot)?;
        finish(self.remove_slot(at, &mut Budget(budget)))
    }

    /// Delete every capability derived from the one in `slot`, and
    /// destroy every object left without one.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, and `NoRights` without the owner's
    /// right.
    pub fn revoke(&mut self, slot: SlotName, budget: u32) -> Result<Progress, Stop> {
        let at = self.validate(slot)?;
        let cap = self
            .cap(at)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        if !has(cap.rights, Rights::REVOKE) {
            return Err(Error::NoRights.into());
        }
        let r = self.remove_descendants(at, &mut Budget(budget));
        if r.is_ok() {
            // The slot is gone if the revoke destroyed the CNode that
            // held it.
            if self.cap(at)?.is_some_and(|c| !c.zombie) {
                self.end_revoke(at)?;
            }
        }
        finish(r)
    }

    /// Make `dsts.len()` new objects of `kind` from the untyped object
    /// named by the capability in `untyped`, and put a full-rights
    /// capability to each in the empty slots `dsts`. `size_bits` is the
    /// size of each new untyped object, or the number of slots of each
    /// new CNode, as a power of two. Either every object is made or
    /// none is.
    ///
    /// One call zeroes at most [`ZERO_STEP`](columen_abi::ZERO_STEP)
    /// bytes. `Preempted` means that it zeroed that much of the untyped
    /// object and made nothing: no object, header or capability exists
    /// yet, and the same call made again, by anyone, goes on from
    /// there (kernel spec §3.4a).
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `OccupiedSlot`, `WrongKind`,
    /// `NoRights`, `RevokeInProgress`, `TooDeep`, `BadArgument`,
    /// `NoMemory`; `Busy` in place of `NoMemory` while a record holds
    /// something made from the same memory.
    pub fn retype(
        &mut self,
        untyped: SlotName,
        kind: ObjectType,
        size_bits: u8,
        dsts: &[SlotName],
    ) -> Result<Progress, Stop> {
        // The other kinds are made by a call of their own that asks for more than memory
        // (a DMA domain: `make_dma_domain`).
        if !matches!(
            kind,
            ObjectType::Untyped
                | ObjectType::CNode
                | ObjectType::Frame
                | ObjectType::AddressSpace
                | ObjectType::PageTable
                | ObjectType::Thread
                | ObjectType::SchedContext
                | ObjectType::Endpoint
                | ObjectType::Notification
                | ObjectType::Reply
        ) {
            return Err(Error::WrongKind.into());
        }
        self.make(untyped, kind, size_bits, dsts)
    }

    /// The most bytes one `retype` zeroes.
    #[cfg(not(any(test, feature = "test-memory")))]
    #[allow(clippy::unused_self)]
    const fn zero_step(&self) -> u64 {
        columen_abi::ZERO_STEP
    }

    /// The most bytes one `retype` zeroes.
    #[cfg(any(test, feature = "test-memory"))]
    const fn zero_step(&self) -> u64 {
        self.zero_step
    }

    /// For a test of memory too small for the ABI's step: zero `bytes`
    /// a call, a multiple of a word and not none.
    ///
    /// # Errors
    /// `BadArgument` for anything else.
    #[cfg(any(test, feature = "test-memory"))]
    pub fn zero_in_steps_of(&mut self, bytes: u64) -> Result<(), Stop> {
        if bytes == 0 || bytes.checked_rem(8) != Some(0) {
            return Err(Error::BadArgument.into());
        }
        self.zero_step = bytes;
        Ok(())
    }

    /// `make` of one object so small that one step zeroes all it can
    /// need, the gap before it and itself: it is made in this call,
    /// which every refusal precedes.
    pub(crate) fn make_small(
        &mut self,
        untyped: SlotName,
        kind: ObjectType,
        dst: SlotName,
    ) -> Result<(), Stop> {
        const _: () = assert!(
            2u64 << PAGE_BITS <= columen_abi::ZERO_STEP
                && 2u64 << IRQ_HANDLER_BITS <= columen_abi::ZERO_STEP
        );
        if !matches!(kind, ObjectType::DmaDomain | ObjectType::IrqHandler) {
            return Err(Error::WrongKind.into());
        }
        // One round, by the assertion above; a test's smaller step
        // takes a few.
        while self.make(untyped, kind, 0, &[dst])? == Progress::Preempted {}
        Ok(())
    }

    /// `retype` for any kind the kernel can make, the caller having
    /// decided that this caller may make this kind.
    pub(crate) fn make(
        &mut self,
        untyped: SlotName,
        kind: ObjectType,
        size_bits: u8,
        dsts: &[SlotName],
    ) -> Result<Progress, Stop> {
        let us = self.validate(untyped)?;
        let ucap = self
            .cap(us)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        if ucap.kind != ObjectType::Untyped {
            return Err(Error::WrongKind.into());
        }
        // Making objects is the owner's business.
        if !has(ucap.rights, Rights::WRITE.union(Rights::REVOKE)) {
            return Err(Error::NoRights.into());
        }
        let u = ucap.object;
        // Memory that is only waiting for a record to be answered is
        // about to come back: "busy", not "full" (review finding C24-1).
        let full = if u.held_within(&self.mem)? == 0 {
            Error::NoMemory
        } else {
            Error::Busy
        };
        if self.blocked(u)? {
            return Err(Error::RevokeInProgress.into());
        }
        let depth = self
            .depth(us)?
            .checked_add(1)
            .filter(|d| *d <= MAX_DEPTH)
            .ok_or(Error::TooDeep)?;
        let count = dsts.len();
        if count == 0 || count > MAX_RETYPE {
            return Err(Error::BadArgument.into());
        }
        let corrupt = Fault::Corrupt(u.at());
        let ubits = u.bits(&self.mem)?;
        let device = u.is_device(&self.mem)?;
        // Device memory becomes frames and nothing else. Anything else
        // would have the kernel keep its own state in a device's
        // registers: an object's content, or, for a smaller piece of
        // device memory, that piece's header (design review D-1).
        if device && kind != ObjectType::Frame {
            return Err(Error::WrongKind.into());
        }
        let bits = match kind {
            ObjectType::CNode if (1..=MAX_CNODE_SLOT_BITS).contains(&size_bits) => {
                size_bits.checked_add(SLOT_BITS).ok_or(corrupt)?
            }
            ObjectType::Untyped if size_bits >= MIN_UNTYPED_BITS && size_bits < ubits => size_bits,
            // A frame is any power of two from one page to one large
            // page; 0 asks for the smallest.
            ObjectType::Frame if (PAGE_BITS..=MAX_FRAME_BITS).contains(&size_bits) => size_bits,
            ObjectType::Frame | ObjectType::AddressSpace | ObjectType::DmaDomain
                if size_bits == 0 =>
            {
                PAGE_BITS
            }
            ObjectType::PageTable if size_bits == 0 => PAGE_TABLE_BITS,
            ObjectType::Thread if size_bits == 0 => THREAD_BITS,
            ObjectType::SchedContext if size_bits == 0 => SCHED_CONTEXT_BITS,
            ObjectType::Endpoint if size_bits == 0 => ENDPOINT_BITS,
            ObjectType::Reply if size_bits == 0 => REPLY_BITS,
            ObjectType::Notification if size_bits == 0 => NOTIFICATION_BITS,
            ObjectType::IrqHandler if size_bits == 0 => IRQ_HANDLER_BITS,
            _ => return Err(Error::BadArgument.into()),
        };
        if bits > ubits {
            return Err(full.into());
        }

        // Where the new objects go: the first position at or after
        // everything already handed out that is a multiple of their
        // size. The same arithmetic as the model's, which is proved in
        // `columen/proofs/untyped.rs`.
        let base = u.body(&self.mem)?.raw();
        let size = 1u64.checked_shl(u32::from(bits)).ok_or(corrupt)?;
        let limit = 1u64
            .checked_shl(u32::from(ubits))
            .and_then(|len| base.checked_add(len))
            .ok_or(corrupt)?;
        let used_end = base.checked_add(u.watermark(&self.mem)?).ok_or(corrupt)?;
        let rem = used_end.checked_rem(size).ok_or(corrupt)?;
        let start = if rem == 0 {
            used_end
        } else {
            used_end
                .checked_sub(rem)
                .and_then(|down| down.checked_add(size))
                .ok_or(full)?
        };
        let count_u64 = u64::try_from(count).map_err(|_| corrupt)?;
        let total = size.checked_mul(count_u64).ok_or(full)?;
        // Each new object's header comes from the far end of the same
        // untyped object, below the headers already there. A frame of
        // device memory has none: its capability says where it is.
        let old_headers = u.header_bytes(&self.mem)?;
        let header = if device { 0 } else { HEADER_BYTES };
        let headers = header
            .checked_mul(count_u64)
            .and_then(|new| old_headers.checked_add(new))
            .ok_or(corrupt)?;
        let Some(room) = limit.checked_sub(headers).filter(|r| *r >= base) else {
            return Err(full.into());
        };
        if start > room || total > room.checked_sub(start).ok_or(corrupt)? {
            return Err(full.into());
        }
        let end = start.checked_add(total).ok_or(corrupt)?;
        // One call makes at most one large page's worth of objects:
        // that bounds how far ahead of the watermark the zeroing goes.
        if kind != ObjectType::Untyped && total > MAX_RETYPE_BYTES {
            return Err(Error::BadArgument.into());
        }

        // Destinations: valid, empty and distinct.
        let mut slots = [us; MAX_RETYPE];
        for (i, (d, place)) in dsts.iter().zip(slots.iter_mut()).enumerate() {
            let at = self.validate(*d)?;
            if !at.is_empty(&self.mem)? {
                return Err(Error::OccupiedSlot.into());
            }
            if self.blocked(d.cnode)? {
                return Err(Error::RevokeInProgress.into());
            }
            if dsts.iter().take(i).any(|earlier| earlier == d) {
                return Err(Error::BadArgument.into());
            }
            *place = at;
        }

        // The count of objects made from one untyped object is 32 bits.
        let made = u32::try_from(count).map_err(|_| corrupt)?;
        let children = u.children(&self.mem)?.checked_add(made).ok_or(full)?;

        // Zeroing, one step of it. Every refusal came first. What is
        // zeroed here is the untyped object's, whoever asked: it stays
        // zero until an object is born there, since memory above the
        // watermark is in no object and so in no mapping. An untyped
        // object made here is not zeroed (nothing reads it until
        // something made from it is), and device memory never is.
        let zeroed = kind != ObjectType::Untyped;
        let end_at = end.checked_sub(base).ok_or(corrupt)?;
        let mut clean = u.clean(&self.mem)?;
        if zeroed && !device && clean < end_at {
            let reach = clean
                .checked_add(self.zero_step())
                .map_or(end_at, |r| r.min(end_at));
            let bytes = reach.checked_sub(clean).ok_or(corrupt)?;
            if bytes.checked_rem(8) != Some(0) {
                return Err(corrupt.into());
            }
            let from = base.checked_add(clean).ok_or(corrupt)?;
            self.mem.zero(
                Phys::new(from).ok_or(Fault::BadAddress(from))?,
                bytes.checked_div(8).ok_or(corrupt)?,
            )?;
            clean = reach;
            let watermark = u.watermark(&self.mem)?;
            u.set_marks(&mut self.mem, (watermark, clean))?;
            if clean < end_at {
                return Ok(Progress::Preempted);
            }
        }

        // Commit. Nothing below is refused.
        let born = self.stamp()?;
        let mut body = start;
        let mut header_end = limit.checked_sub(old_headers).ok_or(corrupt)?;
        for at in slots.iter().take(count) {
            if device {
                // Nothing of the device's is read or written: not its
                // memory, which is not zeroed, and no header in it.
                at.fill(
                    &mut self.mem,
                    self.keys,
                    CapWord {
                        object: u,
                        kind,
                        rights: Rights::ALL,
                        zombie: false,
                        revoking: false,
                        device: Some(DevicePlace {
                            offset: body.checked_sub(base).ok_or(corrupt)?,
                            bits,
                        }),
                    },
                    0,
                    born,
                )?;
                self.set_word(*at, slot::DEPTH, u64::from(depth))?;
                self.link_first_child(us, *at)?;
                body = body.checked_add(size).ok_or(corrupt)?;
                continue;
            }
            let header_at = header_end.checked_sub(HEADER_BYTES).ok_or(corrupt)?;
            let body_at = Phys::new(body).ok_or(Fault::BadAddress(body))?;
            let h = Header::create(
                &mut self.mem,
                self.keys,
                Phys::new(header_at).ok_or(Fault::BadAddress(header_at))?,
                NewHeader {
                    kind,
                    body: body_at,
                    bits,
                    parent: Some(u),
                    born,
                    device: false,
                    zeroed,
                },
            )?;
            h.set_caps(&mut self.mem, 1)?;
            if kind == ObjectType::AddressSpace {
                self.give_number(h)?;
            }
            at.fill(
                &mut self.mem,
                self.keys,
                CapWord {
                    object: h,
                    kind,
                    rights: Rights::ALL,
                    zombie: false,
                    revoking: false,
                    device: None,
                },
                0,
                born,
            )?;
            self.set_word(*at, slot::DEPTH, u64::from(depth))?;
            self.link_first_child(us, *at)?;
            body = body.checked_add(size).ok_or(corrupt)?;
            header_end = header_at;
        }
        u.set_children(&mut self.mem, children)?;
        // Nothing below the watermark counts as clean; device memory
        // has none.
        // Nor does anything where the new headers now are: memory
        // zeroed ahead for a larger object can reach up to there.
        let floor = room.checked_sub(base).ok_or(corrupt)?;
        let clean = if device {
            end_at
        } else {
            clean.min(floor).max(end_at)
        };
        u.set_marks(&mut self.mem, (end_at, clean))?;
        u.set_header_bytes(&mut self.mem, headers)?;
        Ok(Progress::Done)
    }
}
