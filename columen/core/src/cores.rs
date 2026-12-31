//! Cores, records and holds (design decision C-D6; kernel spec §5.5;
//! the model's `joined.rs`).
//!
//! With more than one core a mapping is not gone when its entry is
//! cleared: another core, or the IOMMU, may still hold the translation.
//! So a call that takes something away writes down what, in the record
//! of the core that makes it, as it works: each mapping removed, each
//! page table taken out of where it was, each address space or DMA
//! domain destroyed or that a table was taken out of. What a record
//! names is held: the object stays, and its memory with it, whatever
//! becomes of its capabilities, until every other core and, for
//! something of a device, the IOMMU has answered the record and the
//! record is retired.
//!
//! - A record has room for a fixed number of entries. A call that
//!   works in steps stops, "preempted", after the step that fills its
//!   record; one step adds at most [`STEP_MOST`] entries, and the room
//!   is that much more than "full", so a record never overflows.
//! - A call that has written an entry is never refused afterwards
//!   (review finding C-K5-2): [`Kernel::run`] turns such a refusal
//!   into a fault.
//! - A core has one record. While it has one it makes no call: it
//!   waits, answers the records of the others, and retires its own
//!   when every party has answered ([`Kernel::retire`]).
//! - Nothing that takes away is ever answered "busy" because of a
//!   record. `Seal`, a writable or executable `Map`, `MapTable` and a
//!   `Retype` that finds no room are, while a record that names what
//!   is in their way is unanswered.
//!
//! A core's block also says what the core runs: a thread, the address
//! space it runs it in, the top table it loaded for that, and the
//! thread whose floating-point registers are loaded there.
//!
//! - A call that leaves a thread on another core unable to run where
//!   that core runs it names the thread in its record, like a mapping
//!   taken away; the thread stays, whatever becomes of its
//!   capabilities, until that core has stopped running it and let go
//!   of its registers.
//! - A core whose thread can no longer run there makes no call for
//!   it: at entry it stops running the thread instead (review finding
//!   C41-1).
//! - The caller's own thread, if the call left it unable to run (it
//!   waits), leaves the core at exit, with no record.
//!
//! The per-core blocks lie in memory boot is given for them and for
//! nothing else. Nothing links into a block; a block names objects by
//! address and birth stamp, and follows them with `Header::lookup`.
//!
//! Each of `run`, `serve`, `retire`, `iommu_answered`, `dispatch`,
//! `yield_core` and `save_registers` is one section under the kernel
//! lock. Clearing a bit and retiring a record
//! without the lock (kernel spec §5.5 rule 6) comes with the
//! architecture layer, where the lock is.

use crate::handle::{CapWord, Header, MapRecord};
use crate::kernel::{Budget, GroupSet, Halt, Kernel, Progress, Stop};
use crate::layout::{core_block as cb, slot, ADDRESS, MAX_CORES};
use crate::mem::{within, Fault, Mem, Phys};
use crate::object::Irq;
use crate::object::TrapPage;
use crate::pte::{self, Architecture};
use columen_abi::{Access, ObjectType, MAX_FRAME_BITS, MAX_TABLE_LEVELS};

mod stand;
#[cfg(any(test, feature = "checking"))]
mod sweep;

/// The most entries one step of a call, or a call that is not made in
/// steps, adds to its record: a message gives away three mapped
/// capabilities. Counted by the lockstep run, not argued (review
/// finding C-K5-3).
pub const STEP_MOST: u8 = 3;
/// The number of entries at which a record is full, unless boot says
/// otherwise.
pub const RECORD_FULL: u8 = 16;
/// The most vectors a core has for interrupt handlers.
pub const MOST_VECTORS: u8 = 128;

/// The memory for the cores' blocks, for [`Boot`](crate::Boot).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CoreMemory {
    /// Where it begins. It lies in no untyped object.
    pub base: Phys,
    /// How many cores there are: 1 to 63.
    pub cores: u8,
    /// How many entries make a record full: at least 1.
    pub record_full: u8,
    /// How many vectors each core has for interrupt handlers: up to
    /// [`MOST_VECTORS`], and 0 where no device's interrupt reaches
    /// anyone.
    pub vectors: u8,
}

impl CoreMemory {
    /// How many entries a record has room for.
    #[must_use]
    pub fn room(&self) -> u64 {
        u64::from(self.record_full)
            .saturating_add(u64::from(STEP_MOST))
            .saturating_sub(1)
    }

    /// How many threads a record has room to name: for each other
    /// core the thread it runs and the thread whose registers it has
    /// loaded.
    fn names(&self) -> u64 {
        u64::from(self.cores).saturating_sub(1).saturating_mul(2)
    }

    /// Where in a block the names of threads begin.
    fn first_name(&self) -> u64 {
        cb::FIRST_ENTRY.saturating_add(self.room().saturating_mul(cb::ENTRY_WORDS))
    }

    /// Where in a block the words of the core's vectors begin: the
    /// record ends here.
    fn first_vector(&self) -> u64 {
        self.first_name()
            .saturating_add(self.names().saturating_mul(cb::NAME_WORDS))
    }

    fn block_words(&self) -> u64 {
        self.first_vector()
            .saturating_add(u64::from(self.vectors).saturating_mul(cb::VECTOR_WORDS))
    }

    /// How many words the blocks of all the cores take.
    #[must_use]
    pub fn words(&self) -> u64 {
        self.block_words().saturating_mul(u64::from(self.cores))
    }

    pub(crate) fn valid(&self) -> bool {
        (1..=MAX_CORES).contains(&self.cores)
            && self.record_full >= 1
            && self.room() < 256
            && self.vectors <= MOST_VECTORS
    }
}

/// What the kernel asks of the hardware when translations must go.
/// Passed to each call that needs it and kept nowhere.
///
/// A method that is given an object is given the kernel's memory to
/// read it by (where its table is, where its registers are kept),
/// for the length of the call: the hardware layer keeps no memory of
/// the kernel's objects and needs no way of its own to them.
pub trait Hardware {
    /// Interrupt each core whose bit is set, so that it serves.
    fn interrupt(&mut self, cores: u64);
    /// On this core, forget the translations of `2^bits` bytes from
    /// `vaddr` in the address space.
    fn forget<M: Mem>(&mut self, mem: &M, core: u32, space: Header, vaddr: u64, bits: u8);
    /// On this core, forget every translation of the address space,
    /// and every remembered pointer to a table of it.
    fn forget_space<M: Mem>(&mut self, mem: &M, core: u32, space: Header);
    /// Tell the IOMMU to forget the translations of `2^bits` bytes
    /// from `vaddr` in the DMA domain. It has when it says so, which
    /// the architecture layer passes on with
    /// [`Kernel::iommu_answered`].
    /// `groups` are the groups of devices attached to the domain
    /// now, a bit each: a group taken from it by the same call was
    /// told of first ([`Hardware::device_set`]).
    fn device_forget<M: Mem>(
        &mut self,
        mem: &M,
        domain: Header,
        groups: &GroupSet,
        vaddr: u64,
        bits: u8,
    );
    /// Tell the IOMMU to forget everything of the DMA domain.
    fn device_forget_domain<M: Mem>(&mut self, mem: &M, domain: Header, groups: &GroupSet);
    /// Tell the IOMMU that what the devices of this group ask goes
    /// through the DMA domain from now on, walked from the domain's
    /// top table, which is the second; or with none (the group is
    /// attached to no domain, or to one that has no top table) that
    /// all of it is refused. And to forget what it had read of the
    /// group before.
    fn device_set<M: Mem>(&mut self, mem: &M, group: u16, to: Option<(Header, Header)>);
    /// Queue, behind everything asked of the IOMMU so far, a request to
    /// report completion with this number: the serial number of the
    /// record that waits. The report comes back as
    /// [`Kernel::iommu_answered`] with the same number.
    fn device_wait(&mut self, serial: u64);
    /// Have the core walk from this top table from now on, or with
    /// none from the kernel's own, which maps nothing of any cell. The
    /// table's address space comes with it, before it. What the core
    /// remembers of other spaces may stay, by their numbers
    /// ([`Header::space_number`]): but of number 0, which spaces share, it
    /// forgets everything at each load of such a space.
    fn load_root<M: Mem>(&mut self, mem: &M, core: u32, root: Option<(Header, Header)>);
    /// The core runs this thread now: its floating-point registers
    /// are loaded there (at once or when it first uses them).
    fn load_registers<M: Mem>(&mut self, mem: &M, core: u32, thread: Header);
    /// The registers loaded on the core are no longer to be there:
    /// save them into the thread given, or with none drop them (their
    /// thread is gone).
    fn unload_registers<M: Mem>(&mut self, mem: &M, core: u32, into: Option<Header>);
    /// Interrupt each core whose bit is set, so that it looks at its
    /// queues of ready threads: one has gained a thread, or the
    /// registers of a thread in one have left another core, and the
    /// core has set its idle word or runs a thread of a lower level.
    fn wake(&mut self, cores: u64);
    /// The thread is put on the core with the answer to the call it
    /// waited in: a badge or a word of bits, or the error the wait
    /// ended with. It goes to the thread's registers, as the answer
    /// of a call that did not wait does, and the kernel keeps it no
    /// longer.
    fn deliver<M: Mem>(
        &mut self,
        mem: &M,
        core: u32,
        thread: Header,
        answer: Result<u64, columen_abi::Error>,
    );
    /// Set the core's timer to interrupt it when the time counter
    /// reaches this count, or with none so that it does not fire.
    /// Called on the core itself, before it leaves the kernel. For a
    /// count that has passed, or will have as the core leaves, it is
    /// set a little later: whatever thread the core leaves for is to
    /// run before the interrupt (review finding C-B-16). The interrupt comes back as
    /// [`Kernel::expire`].
    fn timer(&mut self, core: u32, at: Option<u64>);
    /// Interrupt each core whose bit is set, so that it sets its
    /// timer again: a call of another core has given it a deadline
    /// earlier than its timer is set for. It comes back as
    /// [`Kernel::retimed`].
    fn retime(&mut self, cores: u64);
    /// Whether a thread may be given these registers: whether the
    /// machine can leave for a thread that has them without a fault
    /// of the kernel's. The kernel proper keeps the words and does
    /// not know what they mean; it asks here before it keeps any
    /// (`Thread.WriteRegisters`), whoever makes the call.
    fn registers_ok(words: &[u64]) -> bool;
    /// From now on what a device of the group asks for by the entries
    /// `irq.index` and the `irq.count - 1` after it of the group's
    /// interrupt table arrives at `irq.vector` of core `irq.core`
    /// (`on`), or is refused (not `on`). Written to the table at
    /// once. What the IOMMU has read of the entries before, it may go
    /// by until it is told to forget ([`Hardware::irq_forget`]).
    /// For one of the group's lines ([`crate::FIRST_LINE`]) it is the
    /// line that is on, to that vector, or off; off, it holds as this
    /// returns: the line may still be up. On, an edge of before is
    /// not told unless it came since the line was last switched off.
    /// A line goes off in an arrival, and then it is the one this core
    /// is taking, or in a call that unbinds, and then it takes none.
    fn irq_set(&mut self, irq: &Irq, on: bool);
    /// Tell the IOMMU to forget what it has read of these entries of
    /// the group's interrupt table. It has when it says so, as for
    /// [`Hardware::device_forget`]. Never for a line.
    fn irq_forget(&mut self, irq: &Irq);
}

/// The hardware of a core that has not started: there is nothing to
/// tell it.
pub(crate) struct Never;

impl Hardware for Never {
    fn interrupt(&mut self, _: u64) {}
    fn forget<M: Mem>(&mut self, _: &M, _: u32, _: Header, _: u64, _: u8) {}
    fn forget_space<M: Mem>(&mut self, _: &M, _: u32, _: Header) {}
    fn device_forget<M: Mem>(&mut self, _: &M, _: Header, _: &GroupSet, _: u64, _: u8) {}
    fn device_forget_domain<M: Mem>(&mut self, _: &M, _: Header, _: &GroupSet) {}
    fn device_set<M: Mem>(&mut self, _: &M, _: u16, _: Option<(Header, Header)>) {}
    fn device_wait(&mut self, _: u64) {}
    fn load_root<M: Mem>(&mut self, _: &M, _: u32, _: Option<(Header, Header)>) {}
    fn load_registers<M: Mem>(&mut self, _: &M, _: u32, _: Header) {}
    fn unload_registers<M: Mem>(&mut self, _: &M, _: u32, _: Option<Header>) {}
    fn wake(&mut self, _: u64) {}
    fn timer(&mut self, _: u32, _: Option<u64>) {}
    fn retime(&mut self, _: u64) {}
    fn deliver<M: Mem>(&mut self, _: &M, _: u32, _: Header, _: Result<u64, columen_abi::Error>) {}
    fn registers_ok(_: &[u64]) -> bool {
        false
    }
    fn irq_set(&mut self, _: &Irq, _: bool) {}
    fn irq_forget(&mut self, _: &Irq) {}
}

/// How a call made by a core ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ran {
    /// Finished.
    Done,
    /// Part done; the same call made again goes on.
    Preempted,
    /// The call took something away: its record is posted and the core
    /// waits for the answers. [`Kernel::retire`] says how it ended.
    Waiting,
    /// The call was not made: the thread the core ran can no longer
    /// run there (another core's call stopped it, or took its address
    /// space or the top table the core had loaded), and the core has
    /// stopped running it.
    Stopped,
}

/// What a core runs: a thread, in an address space, from the top
/// table that space had when the core loaded it; each by header and
/// birth stamp.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Run {
    pub(crate) thread: (u64, u64),
    pub(crate) space: (u64, u64),
    pub(crate) root: (u64, u64),
    /// The SchedContext the thread was bound to when the core took
    /// it.
    pub(crate) sched: Option<(u64, u64)>,
}

/// Where a page table is, or was when it was taken out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Reach {
    /// The address space or DMA domain a walk to it begins at.
    pub(crate) space: Header,
    /// The first address that goes through it.
    pub(crate) vaddr: u64,
    /// How many: `2^bits`. All of them (48 bits) for a top table.
    pub(crate) bits: u8,
}

/// A core's record, for whoever checks the kernel from outside.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RecordView {
    /// The parties that have yet to answer: a bit for each core, and
    /// bit 63 for the IOMMU.
    pub waiting: u64,
    /// How many entries it has.
    pub entries: u8,
    /// Whether it is posted: the core waits.
    pub posted: bool,
    /// Which record it is, of all that were ever posted.
    pub serial: u64,
    /// How many threads it names.
    pub threads: u8,
}

/// What a core runs, for whoever checks the kernel from outside: each
/// the address of a header, `None` for nothing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RunView {
    /// The thread the core runs.
    pub thread: Option<u64>,
    /// The address space it runs it in.
    pub space: Option<u64>,
    /// The top table the core loaded for that.
    pub root: Option<u64>,
    /// The thread whose floating-point registers are loaded on the
    /// core.
    pub registers: Option<u64>,
}

/// What a trap of a thread is, by where its instruction lies
/// ([`Kernel::judge_trap`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Trapped {
    /// From the page of trap stubs: a kernel call.
    Call,
    /// From elsewhere, in an address space that asked for trap
    /// dispatch: the thread goes on at this address, in its trap page.
    Dispatch(u64),
    /// From elsewhere, or the address space has no trap page: the
    /// thread's fault (`TrapOutsideTrapPage`).
    Fault,
}

/// What one entry of a record names, for whoever checks the kernel
/// from outside: a mapping taken away (of the object whose header is
/// given; for a frame of device memory that is its device untyped
/// object), and whether the hardware was told to forget it; a page
/// table taken out; an address space or DMA domain.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[allow(missing_docs)]
pub enum Named {
    Mapping { of: u64, placed: bool },
    Table(u64),
    Space(u64),
    Handler(u64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum What {
    Mapping,
    Table,
    Space,
    /// An interrupt handler that was unbound: `vaddr` is what it was
    /// bound to, as its header said it.
    Handler,
}

/// One entry of a record.
#[derive(Clone, Copy)]
struct Entry {
    what: What,
    /// The header of the object held, and its birth stamp.
    object: u64,
    born: u64,
    access: Access,
    dma: bool,
    placed: bool,
    holds: bool,
    space: u64,
    space_born: u64,
    bits: u8,
    vaddr: u64,
    device: u64,
}

fn device_word(cap: &CapWord) -> Option<u64> {
    match cap.device {
        None => Some(0),
        Some(place) => ADDRESS
            .set(0, place.offset)
            .and_then(|w| slot::DEVICE_SIZE.set(w, u64::from(place.bits)))
            .and_then(|w| slot::DEVICE_FRAME.set(w, 1)),
    }
}

impl<M: Mem> Kernel<M> {
    // ---- a block's words ----

    pub(crate) fn block(&self, core: u32) -> Result<Phys, Fault> {
        let bad = Fault::BadAddress(u64::from(core));
        let config = self.cores.ok_or(bad)?;
        let core = within(u64::from(core), u64::from(config.cores)).ok_or(bad)?;
        config
            .block_words()
            .checked_mul(core)
            .and_then(|words| config.base.word(words))
            .ok_or(bad)
    }

    pub(crate) fn block_word(&self, block: Phys, n: u64) -> Result<u64, Fault> {
        self.mem
            .load(block.word(n).ok_or(Fault::BadAddress(block.raw()))?)
    }

    pub(crate) fn set_block_word(&mut self, block: Phys, n: u64, value: u64) -> Result<(), Fault> {
        self.mem
            .store(block.word(n).ok_or(Fault::BadAddress(block.raw()))?, value)
    }

    fn entries(&self, block: Phys) -> Result<u64, Fault> {
        Ok(cb::ENTRIES.get(self.block_word(block, cb::STATE)?))
    }

    fn entry_at(block: Phys, i: u64) -> Result<Phys, Fault> {
        i.checked_mul(cb::ENTRY_WORDS)
            .and_then(|n| n.checked_add(cb::FIRST_ENTRY))
            .and_then(|n| block.word(n))
            .ok_or(Fault::BadAddress(block.raw()))
    }

    fn entry(&self, block: Phys, i: u64) -> Result<Entry, Fault> {
        let at = Self::entry_at(block, i)?;
        let corrupt = Fault::Corrupt(at);
        let w = self.block_word(at, cb::OBJECT)?;
        let what = match cb::WHAT.get(w) {
            cb::MAPPING => What::Mapping,
            cb::TABLE => What::Table,
            cb::SPACE => What::Space,
            cb::HANDLER => What::Handler,
            _ => return Err(corrupt),
        };
        let space = self.block_word(at, cb::IN_SPACE)?;
        Ok(Entry {
            what,
            object: ADDRESS.get(w),
            born: self.block_word(at, cb::BORN)?,
            access: u8::try_from(cb::ACCESS.get(w))
                .ok()
                .and_then(Access::from_raw)
                .ok_or(corrupt)?,
            dma: cb::DMA.get(w) != 0,
            placed: cb::PLACED.get(w) != 0,
            holds: cb::HOLDS.get(w) != 0,
            space: ADDRESS.get(space),
            space_born: self.block_word(at, cb::IN_SPACE_BORN)?,
            bits: u8::try_from(cb::SIZE_BITS.get(space)).map_err(|_| corrupt)?,
            vaddr: self.block_word(at, cb::VADDR)?,
            device: self.block_word(at, cb::DEVICE_PLACE)?,
        })
    }

    fn write_entry(&mut self, block: Phys, i: u64, e: Entry) -> Result<(), Fault> {
        let at = Self::entry_at(block, i)?;
        let corrupt = Fault::Corrupt(at);
        let what = match e.what {
            What::Mapping => cb::MAPPING,
            What::Table => cb::TABLE,
            What::Space => cb::SPACE,
            What::Handler => cb::HANDLER,
        };
        let w = ADDRESS
            .set(0, e.object)
            .and_then(|w| cb::WHAT.set(w, what))
            .and_then(|w| cb::ACCESS.set(w, u64::from(e.access.raw())))
            .and_then(|w| cb::DMA.set(w, u64::from(e.dma)))
            .and_then(|w| cb::PLACED.set(w, u64::from(e.placed)))
            .and_then(|w| cb::HOLDS.set(w, u64::from(e.holds)))
            .ok_or(corrupt)?;
        let space = ADDRESS
            .set(0, e.space)
            .and_then(|w| cb::SIZE_BITS.set(w, u64::from(e.bits)))
            .ok_or(corrupt)?;
        self.set_block_word(at, cb::OBJECT, w)?;
        self.set_block_word(at, cb::BORN, e.born)?;
        self.set_block_word(at, cb::IN_SPACE, space)?;
        self.set_block_word(at, cb::IN_SPACE_BORN, e.space_born)?;
        self.set_block_word(at, cb::VADDR, e.vaddr)?;
        self.set_block_word(at, cb::DEVICE_PLACE, e.device)
    }

    /// Whether some entry of the block is of this kind for this object.
    fn names(&self, block: Phys, what: What, object: u64, born: u64) -> Result<bool, Fault> {
        for i in 0..self.entries(block)? {
            let e = self.entry(block, i)?;
            if e.what == what && e.object == object && e.born == born {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The blocks whose records count: each one some party has yet to
    /// answer, and the one the call in progress is writing.
    pub(crate) fn telling(&self) -> impl Iterator<Item = u32> {
        let cores = self.cores.map_or(0, |c| u32::from(c.cores));
        0..cores
    }

    fn tells(&self, core: u32) -> Result<Option<Phys>, Fault> {
        let block = self.block(core)?;
        let waited_for = self.block_word(block, cb::WAITING)? != 0;
        Ok((waited_for || self.caller == Some(core)).then_some(block))
    }

    /// Whether a record that counts names the page table; if one does,
    /// whether such a record has yet to be answered by the IOMMU (or,
    /// for the record being written, will ask it).
    fn table_named(&self, table: u64, born: u64) -> Result<Option<bool>, Fault> {
        let mut found = None;
        for core in self.telling() {
            if let Some(block) = self.tells(core)? {
                if self.names(block, What::Table, table, born)? {
                    let asked = cb::IOMMU.get(self.block_word(block, cb::WAITING)?) != 0
                        || (self.caller == Some(core)
                            && cb::DEVICE.get(self.block_word(block, cb::STATE)?) != 0);
                    found = Some(found == Some(true) || asked);
                }
            }
        }
        Ok(found)
    }

    /// Whether a record that counts names a table above this one, by
    /// the record each table keeps of where it was installed, whatever
    /// has become of the tables since. Such a table was cut loose by a
    /// removal that some party has yet to answer: a core may still
    /// remember a pointer to it. If so, whether the IOMMU is one of
    /// those parties: it remembers pointers too, and a record that
    /// names this table must wait for it as well.
    pub(crate) fn above_named(&self, table: Header) -> Result<Option<bool>, Fault> {
        let mut at = table;
        let mut found = None;
        for _ in 0..MAX_TABLE_LEVELS {
            let Some(place) = at.place(&self.mem)? else {
                break;
            };
            // Level 1 is a top table: what is above it is no table.
            if place.level <= 1 {
                break;
            }
            if let Some(asked) = self.table_named(place.above, place.above_born)? {
                found = Some(found == Some(true) || asked);
            }
            match Header::lookup(&self.mem, self.keys, place.above, place.above_born)? {
                Some(up) if up.kind(&self.mem)? == ObjectType::PageTable => at = up,
                _ => break,
            }
        }
        Ok(found)
    }

    // ---- holds ----

    /// Count a hold on the object, or take one off, in every untyped
    /// object it was made from, and in itself if it is device memory.
    fn count_within(&mut self, h: Header, more: bool) -> Result<(), Fault> {
        let mut at = if h.kind(&self.mem)? == ObjectType::Untyped {
            Some(h)
        } else {
            h.parent(&self.mem, self.keys)?
        };
        for _ in 0..=crate::kernel::MAX_UNTYPED_BITS {
            let Some(u) = at else {
                return Ok(());
            };
            let n = u.held_within(&self.mem)?;
            let n = if more {
                n.checked_add(1)
            } else {
                n.checked_sub(1)
            };
            u.set_held_within(&mut self.mem, n.ok_or(Fault::Corrupt(u.at()))?)?;
            at = u.parent(&self.mem, self.keys)?;
        }
        Err(Fault::Corrupt(h.at()))
    }

    fn hold(&mut self, h: Header) -> Result<(), Fault> {
        let n = h
            .holds(&self.mem)?
            .checked_add(1)
            .ok_or(Fault::Corrupt(h.at()))?;
        h.set_holds(&mut self.mem, n)?;
        self.count_within(h, true)
    }

    /// A record that named the object is retired. With the last of
    /// them an object that no capability names goes, and a device
    /// untyped object none of whose frames is left is whole again.
    fn let_go(&mut self, h: Header) -> Result<(), Fault> {
        let left = h
            .holds(&self.mem)?
            .checked_sub(1)
            .ok_or(Fault::Corrupt(h.at()))?;
        h.set_holds(&mut self.mem, left)?;
        self.count_within(h, false)?;
        if left != 0 {
            return Ok(());
        }
        if h.kind(&self.mem)? == ObjectType::Untyped {
            if h.children(&self.mem)? == 0 {
                h.set_marks(&mut self.mem, (0, 0))?;
                if h.caps(&self.mem)? == 0 {
                    self.release(h)?;
                }
            }
            return Ok(());
        }
        // A thread whose destruction is still at work in steps goes
        // when that is done.
        if h.caps(&self.mem)? == 0 && !h.is_dying(&self.mem)? {
            self.release(h)?;
        }
        Ok(())
    }

    // ---- a core's vectors ----

    /// The vector the core's next interrupt handler is looked for
    /// from, to read from outside.
    ///
    /// # Errors
    /// `BadAddress` if there is no such core.
    pub fn vector_turn(&self, core: u32) -> Result<u64, Fault> {
        let block = self.block(core)?;
        self.block_word(block, cb::VECTOR_TURN)
    }

    fn vector_at(&self, core: u32, vector: u8) -> Result<Phys, Fault> {
        let block = self.block(core)?;
        let bad = Fault::BadAddress(u64::from(vector));
        let config = self.cores.ok_or(bad)?;
        within(u64::from(vector), u64::from(config.vectors))
            .ok_or(bad)?
            .checked_mul(cb::VECTOR_WORDS)
            .and_then(|n| n.checked_add(config.first_vector()))
            .and_then(|n| block.word(n))
            .ok_or(bad)
    }

    /// How many vectors each core has for handlers: none on a
    /// machine where no device's interrupt is delivered.
    #[must_use]
    pub fn handler_vectors(&self) -> u8 {
        self.cores.map_or(0, |c| c.vectors)
    }

    /// The handler that interrupts arriving at the core's vector are
    /// for, as the core's block names it: by header and birth stamp.
    ///
    /// # Errors
    /// `BadAddress` if there is no such core or vector.
    pub fn vector_names(&self, core: u32, vector: u8) -> Result<Option<(u64, u64)>, Fault> {
        let at = self.vector_at(core, vector)?;
        let h = self.mem.load(at)?;
        let born = self.block_word(at, 1)?;
        Ok((h != 0).then_some((h, born)))
    }

    pub(crate) fn set_vector(
        &mut self,
        core: u32,
        vector: u8,
        to: Option<Header>,
    ) -> Result<(), Fault> {
        let at = self.vector_at(core, vector)?;
        let (h, born) = match to {
            Some(h) => (h.at().raw(), h.born(&self.mem)?),
            None => (0, 0),
        };
        self.mem.store(at, h)?;
        self.set_block_word(at, 1, born)
    }

    /// A handler is unbound: the IOMMU may remember its entries, and
    /// its core takes what arrives at its vector for its, until each
    /// has answered. The handler stays until then. Of a line the IOMMU
    /// knows nothing and is not asked; every core is. That holds where
    /// a line goes past the IOMMU, as to a GIC. On x86-64 an I/O APIC's
    /// pin goes through the group's interrupt table: were lines given
    /// there, the IOMMU would have to be asked (C-LN-10).
    pub(crate) fn note_handler(&mut self, h: Header, irq: &Irq) -> Result<(), Fault> {
        if self.cores.is_none() {
            return Ok(());
        }
        let born = h.born(&self.mem)?;
        let mut e = Self::bare(What::Handler, h, born, !irq.of_line());
        e.vaddr = irq.word().ok_or(Fault::Corrupt(h.at()))?;
        self.name(e)
    }

    /// Whether a record that is not yet retired keeps the core's
    /// vector, or an entry of the group's interrupt table: it names a
    /// handler that was bound to it.
    pub(crate) fn irq_kept(&self, irq: &Irq) -> Result<bool, Fault> {
        for core in self.telling() {
            let block = self.block(core)?;
            if !self.has_record(block)? {
                continue;
            }
            for i in 0..self.entries(block)? {
                let e = self.entry(block, i)?;
                if e.what != What::Handler {
                    continue;
                }
                let was = Irq::of_word(e.vaddr)
                    .ok()
                    .flatten()
                    .ok_or(Fault::Corrupt(block))?;
                let vector = was.core == irq.core && was.vector == irq.vector;
                if was.group == irq.group || (vector && !irq.of_refusals()) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    // ---- writing the record ----

    /// Add an entry to the record of the core whose call this is, and
    /// hold its object, once for the record.
    fn name(&mut self, mut e: Entry) -> Result<(), Fault> {
        let Some(config) = self.cores else {
            return Ok(());
        };
        // Every call is made by a core.
        let core = self.caller.ok_or(Fault::Corrupt(config.base))?;
        let block = self.block(core)?;
        let n = self.entries(block)?;
        let mut held = false;
        for i in 0..n {
            let have = self.entry(block, i)?;
            let same = have.object == e.object && have.born == e.born;
            // A table and a space are named once.
            if same && have.what == e.what && e.what != What::Mapping {
                return Ok(());
            }
            held |= same && have.holds;
        }
        // One step adds at most `STEP_MOST`, and a call stops once the
        // record is full, so there is room. If not, the bound is wrong.
        if n >= config.room() {
            return Err(Fault::Corrupt(block));
        }
        e.holds = !held;
        if e.holds {
            let h = Header::lookup(&self.mem, self.keys, e.object, e.born)?
                .ok_or(Fault::Corrupt(block))?;
            self.hold(h)?;
        }
        self.write_entry(block, n, e)?;
        let state = self.block_word(block, cb::STATE)?;
        let state = n
            .checked_add(1)
            .and_then(|n| cb::ENTRIES.set(state, n))
            .and_then(|w| cb::DEVICE.set(w, u64::from(cb::DEVICE.get(w) != 0 || e.dma)))
            .ok_or(Fault::Corrupt(block))?;
        self.set_block_word(block, cb::STATE, state)
    }

    /// Where a mapping record leads, if it still leads anywhere: the
    /// table that holds the entries has a capability and is reached,
    /// through tables that each have one, from the top table of the
    /// address space or DMA domain the record names. Gives the address
    /// of the first entry.
    pub(crate) fn mapping_live(&self, r: &MapRecord) -> Result<Option<u64>, Fault> {
        let Some(table) = Header::lookup(&self.mem, self.keys, r.table, r.table_born)? else {
            return Ok(None);
        };
        let mut at = table;
        let mut vaddr = 0u64;
        let mut index = r.index;
        for _ in 0..MAX_TABLE_LEVELS {
            if at.kind(&self.mem)? != ObjectType::PageTable || at.caps(&self.mem)? == 0 {
                return Ok(None);
            }
            let Some(place) = at.place(&self.mem)? else {
                return Ok(None);
            };
            let corrupt = Fault::Corrupt(at.at());
            let part = pte::span_bits(place.level)
                .and_then(|shift| index.checked_shl(shift))
                .ok_or(corrupt)?;
            vaddr |= part;
            let Some(above) = Header::lookup(&self.mem, self.keys, place.above, place.above_born)?
            else {
                return Ok(None);
            };
            if place.level == 1 {
                let whole = above.at().raw() == r.space
                    && above.born(&self.mem)? == r.space_born
                    && above.top(&self.mem, self.keys)? == Some(at);
                return Ok(whole.then_some(vaddr));
            }
            index = place.index;
            at = above;
        }
        Ok(None)
    }

    /// Whether a record that counts tells of the removal of a mapping
    /// that leads nowhere any more: it names the table the entries
    /// were in, or a table above that one, or it destroyed the address
    /// space. Naming the space because some other table left it says
    /// nothing of this mapping (review finding C25-1).
    fn told(&self, r: &MapRecord) -> Result<bool, Fault> {
        if self.table_named(r.table, r.table_born)?.is_some() {
            return Ok(true);
        }
        if let Some(table) = Header::lookup(&self.mem, self.keys, r.table, r.table_born)? {
            if table.kind(&self.mem)? == ObjectType::PageTable && self.above_named(table)?.is_some()
            {
                return Ok(true);
            }
        }
        let there = match Header::lookup(&self.mem, self.keys, r.space, r.space_born)? {
            Some(space) => space.caps(&self.mem)? != 0,
            None => false,
        };
        if there {
            return Ok(false);
        }
        for core in self.telling() {
            if let Some(block) = self.tells(core)? {
                if self.names(block, What::Space, r.space, r.space_born)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// A mapping is about to be taken out of the capability that
    /// records it. If any party may still hold its translation, name
    /// it and hold the frame: a live mapping always, and one that
    /// leads nowhere any more while the record that says so is
    /// unanswered (review findings C25-1 and C26-1: whoever removes it
    /// does the work now and is never told to come back). Returns the
    /// address of a live mapping, if it was looked for.
    pub(crate) fn note_mapping(
        &mut self,
        cap: &CapWord,
        r: &MapRecord,
        bits: u8,
    ) -> Result<Option<u64>, Fault> {
        if self.cores.is_none() {
            return Ok(None);
        }
        let live = self.mapping_live(r)?;
        if live.is_none() && !self.told(r)? {
            return Ok(None);
        }
        self.name(Entry {
            what: What::Mapping,
            object: cap.object.at().raw(),
            born: cap.object.born(&self.mem)?,
            access: r.access,
            dma: r.dma,
            placed: live.is_some(),
            holds: false,
            space: r.space,
            space_born: r.space_born,
            bits,
            vaddr: live.unwrap_or(0),
            device: device_word(cap).ok_or(Fault::Corrupt(cap.object.at()))?,
        })?;
        Ok(live)
    }

    fn bare(what: What, h: Header, born: u64, dma: bool) -> Entry {
        Entry {
            what,
            object: h.at().raw(),
            born,
            access: Access::Read,
            dma,
            placed: false,
            holds: false,
            space: 0,
            space_born: 0,
            bits: 0,
            vaddr: 0,
            device: 0,
        }
    }

    /// An address space or DMA domain is destroyed, or a page table is
    /// about to be taken out of it: every translation of it is to be
    /// forgotten, and its identifier and its root stay until then.
    pub(crate) fn note_space(&mut self, space: Header) -> Result<(), Fault> {
        if self.cores.is_none() {
            return Ok(());
        }
        let dma = space.kind(&self.mem)? == ObjectType::DmaDomain;
        let born = space.born(&self.mem)?;
        self.name(Self::bare(What::Space, space, born, dma))
    }

    /// Where a walk still reaches this table, by the kernel's record of
    /// what is installed where: from which address space or DMA domain,
    /// and which addresses go through it.
    pub(crate) fn reached_from(&self, table: Header) -> Result<Option<Reach>, Fault> {
        let Some(first) = table.place(&self.mem)? else {
            return Ok(None);
        };
        let corrupt = Fault::Corrupt(table.at());
        let bits = pte::table_bits(first.level).ok_or(corrupt)?;
        let mut vaddr = 0u64;
        let mut at = table;
        let mut place = first;
        for _ in 0..MAX_TABLE_LEVELS {
            let Some(above) = Header::lookup(&self.mem, self.keys, place.above, place.above_born)?
            else {
                break;
            };
            if place.level == 1 {
                let top = above.top(&self.mem, self.keys)?;
                return Ok((top == Some(at)).then_some(Reach {
                    space: above,
                    vaddr,
                    bits,
                }));
            }
            if above.kind(&self.mem)? != ObjectType::PageTable || above.caps(&self.mem)? == 0 {
                break;
            }
            vaddr |= pte::table_bits(place.level)
                .and_then(|shift| place.index.checked_shl(u32::from(shift)))
                .ok_or(corrupt)?;
            let Some(next) = above.place(&self.mem)? else {
                break;
            };
            at = above;
            place = next;
        }
        Ok(None)
    }

    /// Whether what is to be written for these addresses (`2^bits` from
    /// `vaddr` on) in this address space or DMA domain has to wait: an
    /// unanswered record took something out of the same place, and a
    /// processor that has not answered would have the old and the new
    /// there together (kernel spec §5.5 rule 9, review finding
    /// C-PS-1). For a processor that matters where the size changes:
    /// some stop with a machine check. So a table waits for a table
    /// and for a large page that were there, a large page for a table,
    /// and a small one for nothing. An IOMMU answers in its own time
    /// and may take no two entries for an address at all: there
    /// everything waits for everything.
    ///
    /// Only the place counts. Whoever removes elsewhere in the space,
    /// however often, holds nobody back; and a new record of the same
    /// place is made only by whoever put something there first, which
    /// is in the way just as well.
    pub(crate) fn place_waits(
        &self,
        space: Header,
        dma: bool,
        table: bool,
        (vaddr, bits): (u64, u8),
    ) -> Result<bool, Fault> {
        let large = |bits| bits == MAX_FRAME_BITS;
        if !dma && !table && !large(bits) {
            return Ok(false);
        }
        let (at, born) = (space.at().raw(), space.born(&self.mem)?);
        for core in self.telling() {
            let block = self.block(core)?;
            if self.block_word(block, cb::WAITING)? == 0 {
                continue;
            }
            for i in 0..self.entries(block)? {
                let e = self.entry(block, i)?;
                let counts = match e.what {
                    What::Table => true,
                    What::Mapping => e.placed && (dma || (table && large(e.bits))),
                    What::Space | What::Handler => false,
                };
                // (An entry of no place names no space.)
                if !counts || (e.space, e.space_born) != (at, born) {
                    continue;
                }
                let both = u32::from(bits.max(e.bits));
                if (vaddr ^ e.vaddr).checked_shr(both).unwrap_or(0) == 0 {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// A page table is about to be taken out of where it is installed
    /// (the caller has not yet changed its record of the place). If a
    /// walk from an address space still reaches it, name the space and
    /// the table. If not, a table above it went earlier: name the
    /// table alone if the record of that removal is unanswered, since
    /// a core may still remember a pointer to it; otherwise nobody
    /// can.
    pub(crate) fn note_table(&mut self, table: Header) -> Result<(), Fault> {
        if self.cores.is_none() || table.place(&self.mem)?.is_none() {
            return Ok(());
        }
        let born = table.born(&self.mem)?;
        let root = self.reached_from(table)?;
        match (root, self.above_named(table)?) {
            // The place it leaves goes into the record: the addresses
            // it stood for, which for a top table is all there are.
            (Some(from), _) => {
                self.note_space(from.space)?;
                let mut e = Self::bare(What::Table, table, born, false);
                e.space = from.space.at().raw();
                e.space_born = from.space.born(&self.mem)?;
                (e.vaddr, e.bits) = (from.vaddr, from.bits);
                self.name(e)
            }
            // The record waits for the IOMMU if the one that cut the
            // table loose does: nothing tells it to forget for this
            // entry, but the table stays until it has forgotten.
            (None, Some(asked)) => self.name(Self::bare(What::Table, table, born, asked)),
            (None, None) => Ok(()),
        }
    }

    /// Whether an unanswered record names a removed mapping of this
    /// frame with this access: until it is answered the mapping still
    /// counts (kernel spec §5.5 rule 4).
    pub(crate) fn lingers(&self, cap: &CapWord, access: Access) -> Result<bool, Fault> {
        let object = cap.object.at().raw();
        let born = cap.object.born(&self.mem)?;
        let device = device_word(cap).ok_or(Fault::Corrupt(cap.object.at()))?;
        for core in self.telling() {
            let block = self.block(core)?;
            if self.block_word(block, cb::WAITING)? == 0 {
                continue;
            }
            for i in 0..self.entries(block)? {
                let e = self.entry(block, i)?;
                if e.what == What::Mapping
                    && e.object == object
                    && e.born == born
                    && e.device == device
                    && e.access == access
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Take a unit of the budget for a step, unless the record of the
    /// call is full: then the call stops here, as if the budget had
    /// run out, and goes on when it is made again.
    pub(crate) fn tick(&mut self, budget: &mut Budget) -> Result<(), Halt> {
        if let (Some(config), Some(core)) = (self.cores, self.caller) {
            let n = self.entries(self.block(core)?)?;
            self.count_step(n);
            if n >= u64::from(config.record_full) {
                return Err(Halt::Preempted);
            }
        }
        budget.tick()
    }

    fn count_step(&mut self, entries: u64) {
        let added = entries.saturating_sub(self.step_from);
        self.most = self.most.max(added);
        self.step_from = entries;
    }

    /// The most entries one step has added to a record so far. For
    /// checkers: it must not exceed [`STEP_MOST`].
    pub fn most_in_a_step(&self) -> u64 {
        self.most
    }

    /// A core's record, to read from outside.
    ///
    /// # Errors
    /// `BadAddress` if there is no such core.
    pub fn record(&self, core: u32) -> Result<RecordView, Fault> {
        let block = self.block(core)?;
        let state = self.block_word(block, cb::STATE)?;
        Ok(RecordView {
            waiting: self.block_word(block, cb::WAITING)?,
            entries: u8::try_from(cb::ENTRIES.get(state)).map_err(|_| Fault::Corrupt(block))?,
            posted: cb::THEN.get(state) != 0,
            threads: u8::try_from(cb::THREADS.get(state)).map_err(|_| Fault::Corrupt(block))?,
            serial: self.block_word(block, cb::SERIAL)?,
        })
    }

    /// Entry `i` of a core's record, to read from outside.
    ///
    /// # Errors
    /// `BadAddress` if there is no such core; `Corrupt` if there is no
    /// such entry or it is not one the kernel wrote.
    pub fn record_entry(&self, core: u32, i: u8) -> Result<Named, Fault> {
        let block = self.block(core)?;
        if u64::from(i) >= self.entries(block)? {
            return Err(Fault::Corrupt(block));
        }
        let e = self.entry(block, u64::from(i))?;
        Ok(match e.what {
            What::Mapping => Named::Mapping {
                of: e.object,
                placed: e.placed,
            },
            What::Table => Named::Table(e.object),
            What::Space => Named::Space(e.object),
            What::Handler => Named::Handler(e.object),
        })
    }

    // ---- what a core runs ----

    pub(crate) fn pair(&self, block: Phys, n: u64) -> Result<Option<(u64, u64)>, Fault> {
        let bad = Fault::BadAddress(block.raw());
        let at = self.block_word(block, n)?;
        let born = self.block_word(block, n.checked_add(1).ok_or(bad)?)?;
        Ok((at != 0).then_some((at, born)))
    }

    pub(crate) fn set_pair(
        &mut self,
        block: Phys,
        n: u64,
        to: Option<(u64, u64)>,
    ) -> Result<(), Fault> {
        let bad = Fault::BadAddress(block.raw());
        let (at, born) = to.unwrap_or((0, 0));
        self.set_block_word(block, n, at)?;
        self.set_block_word(block, n.checked_add(1).ok_or(bad)?, born)
    }

    /// The thread of what [`Kernel::run_of`] says, by itself.
    pub(crate) fn run_thread(&self, block: Phys) -> Result<Option<(u64, u64)>, Fault> {
        self.pair(block, cb::RUN_THREAD)
    }

    pub(crate) fn run_of(&self, block: Phys) -> Result<Option<Run>, Fault> {
        let Some(thread) = self.pair(block, cb::RUN_THREAD)? else {
            return Ok(None);
        };
        let corrupt = Fault::Corrupt(block);
        Ok(Some(Run {
            thread,
            space: self.pair(block, cb::RUN_SPACE)?.ok_or(corrupt)?,
            root: self.pair(block, cb::RUN_ROOT)?.ok_or(corrupt)?,
            sched: self.pair(block, cb::RUN_SCHED)?,
        }))
    }

    /// The core runs this thread from now on. There is no way to
    /// say "none" here: a core stops running a thread in
    /// [`Kernel::stand_down`] alone.
    pub(crate) fn set_run(&mut self, block: Phys, run: Run) -> Result<(), Fault> {
        self.set_pair(block, cb::RUN_THREAD, Some(run.thread))?;
        self.set_pair(block, cb::RUN_SPACE, Some(run.space))?;
        self.set_pair(block, cb::RUN_ROOT, Some(run.root))?;
        self.set_pair(block, cb::RUN_SCHED, run.sched)
    }

    pub(crate) fn registers_of(&self, block: Phys) -> Result<Option<(u64, u64)>, Fault> {
        self.pair(block, cb::REGISTERS)
    }

    pub(crate) fn set_registers(
        &mut self,
        block: Phys,
        to: Option<(u64, u64)>,
    ) -> Result<(), Fault> {
        self.set_pair(block, cb::REGISTERS, to)
    }

    /// An object's address and the stamp it was made with: what
    /// names it for as long as it is that object.
    ///
    /// # Errors
    /// A fault if the object does not verify.
    pub fn stamped(&self, h: Header) -> Result<(u64, u64), Fault> {
        Ok((h.at().raw(), h.born(&self.mem)?))
    }

    /// The thread, if its object is still the one named and a
    /// capability still names it.
    ///
    /// # Errors
    /// A fault if a link does not verify.
    pub fn thread_named(&self, thread: u64, born: u64) -> Result<Option<Header>, Fault> {
        let Some(h) = Header::lookup(&self.mem, self.keys, thread, born)? else {
            return Ok(None);
        };
        let named = h.kind(&self.mem)? == ObjectType::Thread && h.caps(&self.mem)? != 0;
        Ok(named.then_some(h))
    }

    /// The SchedContext the thread is bound to, by header and birth
    /// stamp.
    pub(crate) fn bound_to(&self, t: Header) -> Result<Option<(u64, u64)>, Fault> {
        match t.sched(&self.mem, self.keys)? {
            Some(s) => Ok(Some(self.stamped(s)?)),
            None => Ok(None),
        }
    }

    /// Whether the thread can still run where the core runs it: the
    /// same thread object, able to run, with a capability to that
    /// address space, whose top table is still the one the core
    /// loaded.
    fn still_runs(&self, core: u32, r: Run) -> Result<bool, Fault> {
        let thread = Header::lookup(&self.mem, self.keys, r.thread.0, r.thread.1)?;
        let space = Header::lookup(&self.mem, self.keys, r.space.0, r.space.1)?;
        let (Some(t), Some(s)) = (thread, space) else {
            return Ok(false);
        };
        // A budget of which nothing is left is no stop: the core
        // finds that when it counts, and its timer has it count.
        if !self.runs_in_time(t)? || self.thread_space(t)? != Some(s) {
            return Ok(false);
        }
        // Its budget is the one the core read: other words (another
        // budget, period or core, or another SchedContext) are told
        // to the core like a stop, so that it counts and sets its
        // timer by them (review finding C-T-5).
        if self.queues() && self.counted(t)? != self.count_of(core, self.block(core)?)? {
            return Ok(false);
        }
        // And its time is the SchedContext the core took it with,
        // budget or none: a thread whose time became another (lent
        // time taken back from a server that goes on with its
        // reserve, or lent to one that ran on its reserve) goes
        // through a take, on the core that time is on (review
        // finding C-B-9). The same SchedContext put on another core
        // by its owner is no stop (C-S1-2).
        if self.queues() && self.bound_to(t)? != r.sched {
            return Ok(false);
        }
        match s.top(&self.mem, self.keys)? {
            Some(top) => Ok(self.stamped(top)? == r.root),
            None => Ok(false),
        }
    }

    fn name_at(&self, block: Phys, i: u64) -> Result<Phys, Fault> {
        let bad = Fault::BadAddress(block.raw());
        let config = self.cores.ok_or(bad)?;
        i.checked_mul(cb::NAME_WORDS)
            .and_then(|n| n.checked_add(config.first_name()))
            .and_then(|n| block.word(n))
            .ok_or(bad)
    }

    fn thread_name(&self, block: Phys, i: u64) -> Result<(u64, u64), Fault> {
        let at = self.name_at(block, i)?;
        Ok((self.block_word(at, 0)?, self.block_word(at, 1)?))
    }

    /// Whether the record in the block names the thread.
    fn names_thread(&self, block: Phys, thread: (u64, u64)) -> Result<bool, Fault> {
        let n = cb::THREADS.get(self.block_word(block, cb::STATE)?);
        for i in 0..n {
            if self.thread_name(block, i)? == thread {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Name a thread in the record of the core whose call this is, and
    /// hold it: the cores that run it, or have its registers loaded,
    /// are to stop and to let them go, and the thread's memory stays
    /// until they have.
    fn name_thread(&mut self, t: Header) -> Result<(), Fault> {
        let corrupt = Fault::Corrupt(t.at());
        let config = self.cores.ok_or(corrupt)?;
        let core = self.caller.ok_or(corrupt)?;
        let block = self.block(core)?;
        let me = self.stamped(t)?;
        if self.names_thread(block, me)? {
            return Ok(());
        }
        let state = self.block_word(block, cb::STATE)?;
        let n = cb::THREADS.get(state);
        // Two for each other core, and each is named once.
        if n >= config.names() {
            return Err(Fault::Corrupt(block));
        }
        self.hold(t)?;
        let at = self.name_at(block, n)?;
        self.set_block_word(at, 0, me.0)?;
        self.set_block_word(at, 1, me.1)?;
        let state = n
            .checked_add(1)
            .and_then(|n| cb::THREADS.set(state, n))
            .ok_or(Fault::Corrupt(block))?;
        self.set_block_word(block, cb::STATE, state)
    }

    /// Whether `core` has already been told to stop this thread: a
    /// record it has yet to answer names the thread. That record holds
    /// the thread until the core has answered, and the core stops
    /// running it and lets its registers go when it does, so no later
    /// call has anything to add or to wait for.
    fn told_to_stop(&self, core: u32, thread: (u64, u64)) -> Result<bool, Fault> {
        let bit = 1u64
            .checked_shl(core)
            .ok_or(Fault::BadAddress(u64::from(core)))?;
        for other in self.telling() {
            let block = self.block(other)?;
            if self.block_word(block, cb::WAITING)? & bit != 0
                && self.names_thread(block, thread)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// An object has just lost its last capability (the last slot
    /// that named it was emptied, or it became a member of another
    /// destruction). If it is a thread and another core runs it or has
    /// its registers loaded, that core would write them into the
    /// thread's memory later: the thread is named, and so held, before
    /// anything can release it.
    pub(crate) fn note_thread(&mut self, t: Header) -> Result<(), Fault> {
        if self.cores.is_none() || t.kind(&self.mem)? != ObjectType::Thread {
            return Ok(());
        }
        let caller = self.caller.ok_or(Fault::Corrupt(t.at()))?;
        let me = self.stamped(t)?;
        for core in self.telling() {
            if core == caller {
                continue;
            }
            let block = self.block(core)?;
            let runs = self.run_of(block)?.is_some_and(|r| r.thread == me);
            if (runs || self.registers_of(block)? == Some(me)) && !self.told_to_stop(core, me)? {
                return self.name_thread(t);
            }
        }
        Ok(())
    }

    /// After a call by `caller` that was not refused: every thread
    /// another core runs that can no longer run there, and every
    /// thread with no capability left whose registers another core
    /// has loaded, is named in the caller's record, unless that core
    /// has been told already. So a call waits only for the threads it
    /// stopped itself (review finding C-K5b-4).
    /// The core's own thread leaves it, with no record, if it can no
    /// longer run there: at the end of a timer's interrupt that
    /// ended a call, when the time that call had lent was the time
    /// this thread ran on. The lender's deadline is kept on the core
    /// the lent time is on, so this is the core that runs it (kernel
    /// spec §6.2, review finding C-L-1).
    pub(crate) fn own_stops<H: Hardware>(&mut self, core: u32, hw: &mut H) -> Result<(), Fault> {
        let block = self.block(core)?;
        if let Some(r) = self.run_of(block)? {
            if !self.still_runs(core, r)? {
                self.stand_down(core, hw, r)?;
            }
        }
        Ok(())
    }

    fn stop_others(&mut self, caller: u32) -> Result<(), Fault> {
        for core in self.telling() {
            if core == caller {
                continue;
            }
            let block = self.block(core)?;
            let corrupt = Fault::Corrupt(block);
            if let Some(r) = self.run_of(block)? {
                if !self.still_runs(core, r)? && !self.told_to_stop(core, r.thread)? {
                    // What a core runs is held until it has stopped.
                    let t = Header::lookup(&self.mem, self.keys, r.thread.0, r.thread.1)?
                        .ok_or(corrupt)?;
                    self.name_thread(t)?;
                }
            }
            if let Some((t, born)) = self.registers_of(block)? {
                if self.thread_named(t, born)?.is_none() && !self.told_to_stop(core, (t, born))? {
                    let t = Header::lookup(&self.mem, self.keys, t, born)?.ok_or(corrupt)?;
                    self.name_thread(t)?;
                }
            }
        }
        Ok(())
    }

    /// `core` answers the record in `block` for what it runs: it stops
    /// running a thread the record names, a thread in an address space
    /// the record names (the space is gone or a table left it: what
    /// the core loaded is not loaded again), and a thread whose loaded
    /// top table the record names; and it saves or drops the registers
    /// of a thread the record names, unless it is in a call of its own
    /// and the thread still exists.
    fn stop_for<H: Hardware>(&mut self, core: u32, block: Phys, hw: &mut H) -> Result<(), Fault> {
        let mine = self.block(core)?;
        if let Some(r) = self.run_of(mine)? {
            if self.names_thread(block, r.thread)?
                || self.names(block, What::Space, r.space.0, r.space.1)?
                || self.names(block, What::Table, r.root.0, r.root.1)?
            {
                self.stand_down(core, hw, r)?;
            }
        }
        // Not from a core that waits in a call of its own, while the
        // thread still has a capability: the status of that call goes
        // where the registers are, and no core runs the thread while
        // they are here, so it cannot run past its trap before the
        // call is over (review finding C-R-5). A thread with no
        // capability left is owed nothing, and its memory is not
        // released before this core has let go of it.
        if let Some(owner) = self.registers_of(mine)? {
            let kept = self.has_record(mine)? && self.thread_named(owner.0, owner.1)?.is_some();
            if self.names_thread(block, owner)? && !kept {
                self.set_registers(mine, None)?;
                hw.unload_registers(&self.mem, core, self.thread_named(owner.0, owner.1)?);
                self.registers_left(core, owner)?;
            }
        }
        Ok(())
    }

    /// The core's wait for the others in a call of its thread begins.
    /// It waits in one call at a time.
    fn wait_begins(&mut self, block: Phys) -> Result<(), Fault> {
        if self.block_word(block, cb::WAITS_FROM)? != 0 {
            return Err(Fault::Corrupt(block));
        }
        let from = self.time.saturating_add(1);
        self.set_block_word(block, cb::WAITS_FROM, from)
    }

    /// The wait that runs is counted as far as it has come, and goes on
    /// from here if it does.
    pub(crate) fn count_wait(&mut self, block: Phys, goes_on: bool) -> Result<(), Fault> {
        let corrupt = Fault::Corrupt(block);
        let from = self.block_word(block, cb::WAITS_FROM)?;
        let from = from.checked_sub(1).ok_or(corrupt)?;
        let more = self.time.checked_sub(from).ok_or(corrupt)?;
        let waited = self.block_word(block, cb::WAITED)?.saturating_add(more);
        self.set_block_word(block, cb::WAITED, waited)?;
        let next = if goes_on {
            self.time.saturating_add(1)
        } else {
            0
        };
        self.set_block_word(block, cb::WAITS_FROM, next)
    }

    pub(crate) fn has_record(&self, block: Phys) -> Result<bool, Fault> {
        Ok(self.block_word(block, cb::STATE)? != 0 || self.block_word(block, cb::WAITING)? != 0)
    }

    /// The scheduler of a core that runs nothing has picked this
    /// thread: the core runs it from now on, in its address space,
    /// from the top table that space has now. Returns `false`, with
    /// nothing changed, if the core waits or runs a thread, if the
    /// thread cannot run or has no address space with a top table, or
    /// if another core still has its registers loaded.
    ///
    /// # Errors
    /// A fault if there is no such core or a link does not verify.
    #[cfg(any(test, feature = "free-dispatch"))]
    pub fn dispatch<H: Hardware>(
        &mut self,
        core: u32,
        hw: &mut H,
        thread: Header,
    ) -> Result<bool, Fault> {
        let block = self.block(core)?;
        self.started(block)?;
        if self.queues()
            || self.has_record(block)?
            || self.run_of(block)?.is_some()
            || !self.can_run(thread)?
        {
            return Ok(false);
        }
        let Some(space) = self.thread_space(thread)? else {
            return Ok(false);
        };
        let Some(root) = space.top(&self.mem, self.keys)? else {
            return Ok(false);
        };
        let me = self.stamped(thread)?;
        for other in self.telling() {
            if other != core && self.registers_of(self.block(other)?)? == Some(me) {
                return Ok(false);
            }
        }
        let run = Run {
            thread: me,
            space: self.stamped(space)?,
            root: self.stamped(root)?,
            sched: self.bound_to(thread)?,
        };
        self.set_run(block, run)?;
        // Lenders' deadlines follow the thread that has their time.
        if let Some(s) = thread.sched(&self.mem, self.keys)? {
            self.lenders_follow(s, core)?;
        }
        // The registers of whatever ran here before are saved to its
        // thread, and this thread's are loaded.
        match self.registers_of(block)? {
            Some(before) if before != me => {
                hw.unload_registers(&self.mem, core, self.thread_named(before.0, before.1)?);
                hw.load_registers(&self.mem, core, thread);
            }
            Some(_) => {}
            None => hw.load_registers(&self.mem, core, thread),
        }
        self.set_registers(block, Some(me))?;
        hw.load_root(&self.mem, core, Some((space, root)));
        Ok(true)
    }

    /// The core stops running its thread of its own accord. The
    /// thread's registers stay loaded on the core. Returns `false` if
    /// the core waits or runs nothing.
    ///
    /// # Errors
    /// A fault if there is no such core.
    pub fn yield_core<H: Hardware>(&mut self, core: u32, hw: &mut H) -> Result<bool, Fault> {
        let block = self.block(core)?;
        self.started(block)?;
        if self.has_record(block)? {
            return Ok(false);
        }
        let Some(r) = self.run_of(block)? else {
            return Ok(false);
        };
        // It gives its turn up: to the tail of its level's queue. The
        // head runs, which may be the same thread.
        self.turn = None;
        self.stand_down(core, hw, r)?;
        self.settle(Some(core), hw)?;
        Ok(true)
    }

    /// The core saves the registers it has loaded into the thread they
    /// belong to. Returns `false` if the core waits, runs a thread
    /// (they are in use) or has none loaded.
    ///
    /// # Errors
    /// A fault if there is no such core.
    pub fn save_registers<H: Hardware>(&mut self, core: u32, hw: &mut H) -> Result<bool, Fault> {
        let block = self.block(core)?;
        self.started(block)?;
        if self.has_record(block)? || self.run_of(block)?.is_some() {
            return Ok(false);
        }
        let Some((t, born)) = self.registers_of(block)? else {
            return Ok(false);
        };
        self.set_registers(block, None)?;
        hw.unload_registers(&self.mem, core, self.thread_named(t, born)?);
        self.registers_left(core, (t, born))?;
        self.settle(Some(core), hw)?;
        Ok(true)
    }

    /// Before a thread's saved registers are read or written: if a
    /// core still has them loaded from when it last ran the thread,
    /// what is saved is old, and what is written there would be
    /// written over when that core saves (review finding C-H3d-8).
    /// The calling core saves its own now; registers on another core
    /// are that core's to save: it is asked to, by an interrupt, and
    /// until it has served that the answer is `Busy`.
    ///
    /// # Errors
    /// `Busy`; a fault if a core's block does not read.
    pub(crate) fn bring_home<H: Hardware>(
        &mut self,
        hw: &mut H,
        thread: Header,
    ) -> Result<(), Stop> {
        let me = self.stamped(thread)?;
        for core in self.telling() {
            let block = self.block(core)?;
            if self.registers_of(block)? != Some(me) {
                continue;
            }
            if self.caller != Some(core) {
                // That core is asked for them, once: the interrupt
                // has it serve, and it saves them then.
                if self.block_word(block, cb::ASKED)? == 0 {
                    self.set_block_word(block, cb::ASKED, 1)?;
                    hw.interrupt(Self::bit(core)?);
                }
                return Err(columen_abi::Error::Busy.into());
            }
            self.set_registers(block, None)?;
            hw.unload_registers(&self.mem, core, Some(thread));
            self.registers_left(core, me)?;
        }
        Ok(())
    }

    /// Whether the core has been asked for the registers it has
    /// loaded and has yet to serve. For checkers.
    ///
    /// # Errors
    /// A fault if there is no such core.
    pub fn asked(&self, core: u32) -> Result<bool, Fault> {
        Ok(self.block_word(self.block(core)?, cb::ASKED)? != 0)
    }

    /// The thread whose call this is: the one the calling core runs.
    /// `None` outside [`Kernel::run`] and for a core that runs none.
    ///
    /// # Errors
    /// A fault if what the core runs is not an object any more.
    pub fn current(&self) -> Result<Option<Header>, Fault> {
        let Some(core) = self.caller else {
            return Ok(None);
        };
        let block = self.block(core)?;
        match self.run_of(block)? {
            Some(r) => Ok(Some(
                Header::lookup(&self.mem, self.keys, r.thread.0, r.thread.1)?
                    .ok_or(Fault::Corrupt(block))?,
            )),
            None => Ok(None),
        }
    }

    /// The thread a core runs, if it runs one.
    ///
    /// # Errors
    /// A fault if there is no such core or what it runs is not an
    /// object any more.
    pub fn thread_on(&self, core: u32) -> Result<Option<Header>, Fault> {
        let block = self.block(core)?;
        match self.run_of(block)? {
            Some(r) => Ok(Some(
                Header::lookup(&self.mem, self.keys, r.thread.0, r.thread.1)?
                    .ok_or(Fault::Corrupt(block))?,
            )),
            None => Ok(None),
        }
    }

    /// What a core runs, to read from outside.
    ///
    /// # Errors
    /// `BadAddress` if there is no such core.
    pub fn running(&self, core: u32) -> Result<RunView, Fault> {
        let block = self.block(core)?;
        let run = self.run_of(block)?;
        Ok(RunView {
            thread: run.map(|r| r.thread.0),
            space: run.map(|r| r.space.0),
            root: run.map(|r| r.root.0),
            registers: self.registers_of(block)?.map(|(t, _)| t),
        })
    }

    /// Where the top table is that a core loaded for what it runs,
    /// to read from outside; none where it runs nothing.
    ///
    /// # Errors
    /// `BadAddress` if there is no such core, `Corrupt` if the table is
    /// no longer the one it was.
    pub fn loaded_root(&self, core: u32) -> Result<Option<Phys>, Fault> {
        let block = self.block(core)?;
        let Some(run) = self.run_of(block)? else {
            return Ok(None);
        };
        Header::lookup(&self.mem, self.keys, run.root.0, run.root.1)?
            .ok_or(Fault::Corrupt(block))?
            .body_of(&self.mem, ObjectType::PageTable)
            .map(Some)
    }

    /// The header of thread `i` of those a core's record names, to
    /// read from outside.
    ///
    /// # Errors
    /// `BadAddress` if there is no such core, `Corrupt` if no such
    /// name.
    pub fn record_thread(&self, core: u32, i: u8) -> Result<u64, Fault> {
        let block = self.block(core)?;
        if u64::from(i) >= cb::THREADS.get(self.block_word(block, cb::STATE)?) {
            return Err(Fault::Corrupt(block));
        }
        Ok(self.thread_name(block, u64::from(i))?.0)
    }

    /// Judge a trap of the thread the calling core runs: `length`
    /// bytes of trap instruction at `at` (kernel spec §5.2). It is a
    /// kernel call only if the whole instruction lies in the page of
    /// trap stubs the address space registered: an instruction that
    /// begins before the page or ends after it is not from the page,
    /// since whoever made it controls the neighbouring page (review
    /// finding C-TP-1). Addresses are compared and nothing is walked:
    /// nothing else is ever mapped at the page's address.
    ///
    /// For use inside [`Kernel::run`], which has already found that the
    /// thread still runs: a thread that was stopped made no trap.
    ///
    /// # Errors
    /// A fault outside a call, and for a core that runs no thread.
    pub fn judge_trap(&self, at: u64, length: u64) -> Result<Trapped, Fault> {
        let core = self.caller.ok_or(Fault::BadAddress(at))?;
        let block = self.block(core)?;
        let corrupt = Fault::Corrupt(block);
        let run = self.run_of(block)?.ok_or(corrupt)?;
        let space =
            Header::lookup(&self.mem, self.keys, run.space.0, run.space.1)?.ok_or(corrupt)?;
        self.trapped(space, at, length)
    }

    /// The same for a program that runs in `space`.
    pub(crate) fn trapped(&self, space: Header, at: u64, length: u64) -> Result<Trapped, Fault> {
        let Some(page) = space.trap_page(&self.mem)? else {
            return Ok(Trapped::Fault);
        };
        let inside = match (
            at.checked_add(length),
            page.address.checked_add(TrapPage::BYTES),
        ) {
            (Some(end), Some(page_end)) => length != 0 && page.address <= at && end <= page_end,
            _ => false,
        };
        Ok(match (inside, page.dispatch) {
            (true, _) => Trapped::Call,
            (false, Some(offset)) => Trapped::Dispatch(page.address | u64::from(offset)),
            (false, None) => Trapped::Fault,
        })
    }

    /// Whether the tables of the address space the thread of `core`
    /// runs in let the program do `access` at `address` now.
    ///
    /// For the fault of an architecture on which another core may
    /// still find nothing where an entry was just written (arm64
    /// without `FEAT_ETS2`; review finding A64-9). There a fault for
    /// want of an entry says nothing yet: if this says yes, the
    /// program runs its instruction again and nobody is told. A
    /// program that faults like this for ever spends its own time.
    /// Asked by the core that took the fault, with the kernel's lock:
    /// what it answers is what the tables say then.
    ///
    /// # Errors
    /// The core runs no thread, or the kernel found its own memory
    /// wrong.
    pub fn reaches_now(&self, core: u32, address: u64, access: Access) -> Result<bool, Fault> {
        let block = self.block(core)?;
        let corrupt = Fault::Corrupt(block);
        let run = self.run_of(block)?.ok_or(corrupt)?;
        let space =
            Header::lookup(&self.mem, self.keys, run.space.0, run.space.1)?.ok_or(corrupt)?;
        self.reached(space, address, access)
    }

    /// The same for a program that runs in `space`.
    pub(crate) fn reached(
        &self,
        space: Header,
        address: u64,
        access: Access,
    ) -> Result<bool, Fault> {
        // Not the kernel's half, whose entries are no program's.
        if address >> M::Arch::USER_BITS != 0 {
            return Ok(false);
        }
        let Some(mut table) = space.top(&self.mem, self.keys)? else {
            return Ok(false);
        };
        for level in 1..=MAX_TABLE_LEVELS {
            let index = pte::index(address, level).ok_or(Fault::Corrupt(table.at()))?;
            table = match table.below(&self.mem, index)? {
                // No table hangs here: a page, or nothing.
                0 => return Ok(M::Arch::allows(table.entry(&self.mem, index)?, access)),
                raw => Header::from_link(&self.mem, self.keys, raw)?,
            };
        }
        // A table beneath the last level.
        Err(Fault::Corrupt(table.at()))
    }

    // ---- the calls of a core ----

    /// Make a call as `core`. If the call takes anything away, its
    /// record is posted: this core forgets what the record names, the
    /// other cores are interrupted, the IOMMU is told, and the answer
    /// is `Waiting`.
    ///
    /// # Errors
    /// What the call refuses with. A fault if the core has a record
    /// already (a core that waits makes no call), and if the call
    /// refuses after it has written an entry.
    pub fn run<H: Hardware>(
        &mut self,
        core: u32,
        hw: &mut H,
        call: impl FnOnce(&mut Self) -> Result<Progress, Stop>,
    ) -> Result<Ran, Stop> {
        self.run_with(core, hw, |k, _| call(k))
    }

    /// [`Kernel::run`] for a call that itself tells the core's
    /// hardware something, as one that reads or writes a thread's
    /// registers does when this core still has them loaded.
    ///
    /// # Errors
    /// As [`Kernel::run`].
    pub fn run_with<H: Hardware>(
        &mut self,
        core: u32,
        hw: &mut H,
        call: impl FnOnce(&mut Self, &mut H) -> Result<Progress, Stop>,
    ) -> Result<Ran, Stop> {
        let ran = self.run_unsettled(core, hw, call);
        // Also after a refused call: a core that runs nothing looks
        // at its queue whenever it has been in the kernel.
        if !matches!(ran, Err(Stop::Fault(_))) {
            self.settle(Some(core), hw)?;
        }
        ran
    }

    /// [`Kernel::run_with`] without its last step, for a caller that
    /// has something to do in between: the answer of the call is
    /// written to the registers of the thread that made it while
    /// they are still on the core. The caller then calls
    /// [`Kernel::settle_core`], whatever the call returned but a
    /// fault: only then does the core look at its queue of ready
    /// threads, and only then are the cores with something new to
    /// run told.
    ///
    /// # Errors
    /// As [`Kernel::run`].
    pub fn run_unsettled<H: Hardware>(
        &mut self,
        core: u32,
        hw: &mut H,
        call: impl FnOnce(&mut Self, &mut H) -> Result<Progress, Stop>,
    ) -> Result<Ran, Stop> {
        let block = self.block(core)?;
        self.started(block)?;
        // A core that waits makes no call, and neither does one that
        // has set its idle word: an interrupt ends that first.
        if self.has_record(block)? || self.block_word(block, cb::IDLE)? != 0 {
            return Err(Fault::Corrupt(block).into());
        }
        self.turn_begins(core, block)?;
        // At entry: a thread that a call already made has stopped
        // makes no call of its own. The core stops running it, which
        // is what it was asked to do (review finding C41-1).
        if let Some(r) = self.run_of(block)? {
            if !self.still_runs(core, r)? {
                self.stand_down(core, hw, r)?;
                return Ok(Ran::Stopped);
            }
        }
        self.caller = Some(core);
        self.step_from = 0;
        let result = call(self, hw);
        // Threads that other cores run and that this call leaves
        // unable to run there are told to stop. They are looked for
        // after a refused call as well: a refused call has changed
        // nothing, so it finds none, and one that did find some is
        // the kernel's own fault, caught below ("no refusal follows
        // a removal") and not left as a thread that runs on untold
        // (review findings C-L-10, C-L-11).
        let result = match (result, self.stop_others(core)) {
            (Err(Stop::Fault(fault)), _) | (_, Err(fault)) => Err(Stop::Fault(fault)),
            (result, Ok(())) => result,
        };
        self.caller = None;
        if matches!(result, Err(Stop::Fault(_))) {
            return result.map(|_| Ran::Done);
        }
        // At exit: the caller's own thread, if it can no longer run
        // (it waits, it stopped itself), leaves the core here, with no
        // record; registers of a thread that is gone are dropped.
        if let Some(r) = self.run_of(block)? {
            if !self.still_runs(core, r)? {
                self.stand_down(core, hw, r)?;
            } else if let Some(t) = self.thread_named(r.thread.0, r.thread.1)? {
                // It runs on. Where a core was handed its thread
                // (no queues), it may have had time lent to it in
                // this call and no core takes it: the lenders'
                // deadlines follow here (review finding C-L-14).
                // With queues such a thread has left the core above
                // (its SchedContext is another, C-B-9) and the take
                // moves them, so this finds nothing to move there.
                // It is not dead code: direct dispatch reaches it,
                // and the model's `LenderElsewhere` tells its loss.
                if let Some(s) = t.sched(&self.mem, self.keys)? {
                    self.lenders_follow(s, core)?;
                }
            }
        }
        // Also after a refused call: this is the core's own hardware
        // state, no capability state, and it writes no entry, so "no
        // refusal after an entry" below is not touched by it.
        if let Some((t, born)) = self.registers_of(block)? {
            if self.thread_named(t, born)?.is_none() {
                self.set_registers(block, None)?;
                hw.unload_registers(&self.mem, core, None);
            }
        }
        let state = self.block_word(block, cb::STATE)?;
        let entries = cb::ENTRIES.get(state);
        self.count_step(entries);
        self.step_from = 0;
        let entries = entries.saturating_add(cb::THREADS.get(state));
        // A device attached or taken away is told like a removal.
        let entries = entries.saturating_add(u64::from(self.any_changed()));
        let progress = match result {
            // No refusal follows a removal.
            Err(Stop::Refused(_)) if entries != 0 => return Err(Fault::Corrupt(block).into()),
            Err(stop) => return Err(stop),
            Ok(progress) => progress,
        };
        if entries == 0 {
            return Ok(match progress {
                Progress::Done => Ran::Done,
                Progress::Preempted => Ran::Preempted,
            });
        }
        self.post(core, block, hw, progress)?;
        Ok(Ran::Waiting)
    }

    fn post<H: Hardware>(
        &mut self,
        core: u32,
        block: Phys,
        hw: &mut H,
        progress: Progress,
    ) -> Result<(), Fault> {
        let corrupt = Fault::Corrupt(block);
        let config = self.cores.ok_or(corrupt)?;
        let state = self.block_word(block, cb::STATE)?;
        // A device attached or taken away is the IOMMU's to answer.
        let state = cb::DEVICE
            .set(
                state,
                u64::from(cb::DEVICE.get(state) != 0 || self.any_changed()),
            )
            .ok_or(corrupt)?;
        let then = match progress {
            Progress::Done => cb::THEN_DONE,
            Progress::Preempted => cb::THEN_PREEMPTED,
        };
        self.set_block_word(block, cb::STATE, cb::THEN.set(state, then).ok_or(corrupt)?)?;
        self.posted = self.posted.checked_add(1).ok_or(corrupt)?;
        self.set_block_word(block, cb::SERIAL, self.posted)?;
        self.wait_begins(block)?;
        // What each group whose attachment the call changed is
        // attached to now, before anything of a domain is forgotten:
        // a device that is blocked first brings nothing back.
        if self.any_changed() {
            self.tell_groups(hw)?;
        }
        // This core forgets at once; the IOMMU is told now and answers
        // in its own time.
        self.forget_all(core, block, hw, true)?;
        let all = 1u64
            .checked_shl(u32::from(config.cores))
            .and_then(|top| top.checked_sub(1))
            .ok_or(corrupt)?;
        let own = 1u64.checked_shl(core).ok_or(corrupt)?;
        let others = all & !own;
        let waiting = cb::IOMMU
            .set(others, cb::DEVICE.get(state))
            .ok_or(corrupt)?;
        self.set_block_word(block, cb::WAITING, waiting)?;
        // Always when the IOMMU is asked, also for a record with no
        // command of its own (a table cut loose): it waits for what
        // was queued before, and this is what tells it so.
        if cb::IOMMU.get(waiting) != 0 {
            self.asked = self.posted;
            hw.device_wait(self.posted);
        }
        // Only a core that has started is told: one that has not
        // takes no interrupt yet, and is answered for
        // ([`Kernel::serve_for_unstarted`]).
        let mut running = 0u64;
        for other in 0..u32::from(config.cores) {
            let theirs = self.block(other)?;
            if other != core && self.block_word(theirs, cb::STARTED)? != 0 {
                running |= 1u64.checked_shl(other).ok_or(corrupt)?;
            }
        }
        if running != 0 {
            hw.interrupt(running);
        }
        Ok(())
    }

    /// Whether the IOMMU has yet to answer the record that last told
    /// it where group `n` stands: until it has, it may let the group
    /// through to where it stood before.
    pub(crate) fn told_waits(&self, n: u16) -> Result<bool, Fault> {
        let Some(at) = self.groups.and_then(|g| g.told_of(n)) else {
            return Ok(false);
        };
        let told = self.mem.load(at)?;
        if told == 0 {
            return Ok(false);
        }
        for core in self.telling() {
            let block = self.block(core)?;
            if self.block_word(block, cb::SERIAL)? == told
                && cb::IOMMU.get(self.block_word(block, cb::WAITING)?) != 0
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Tell the IOMMU where each group stands whose attachment the
    /// call changed. A group whose Device object is gone is attached
    /// to nothing.
    fn tell_groups<H: Hardware>(&mut self, hw: &mut H) -> Result<(), Fault> {
        let count = self.groups.map_or(0, |g| g.count);
        for n in 0..count {
            if !self.is_changed(n) {
                continue;
            }
            let domain = match self.group(n)? {
                Some(device) => device.attached(&self.mem, self.keys)?,
                None => None,
            };
            let to = match domain {
                Some(d) => d.top(&self.mem, self.keys)?.map(|top| (d, top)),
                None => None,
            };
            hw.device_set(&self.mem, n, to);
            let told = self
                .groups
                .and_then(|g| g.told_of(n))
                .ok_or(Fault::BadAddress(0))?;
            self.mem.store(told, self.posted)?;
        }
        self.changed = Default::default();
        Ok(())
    }

    /// Have `core` forget what the record in `block` names; with
    /// `devices`, tell the IOMMU instead of nothing for what is a
    /// device's.
    fn forget_all<H: Hardware>(
        &mut self,
        core: u32,
        block: Phys,
        hw: &mut H,
        devices: bool,
    ) -> Result<(), Fault> {
        for i in 0..self.entries(block)? {
            let e = self.entry(block, i)?;
            if e.what == What::Handler {
                let irq = Irq::of_word(e.vaddr)
                    .ok()
                    .flatten()
                    .ok_or(Fault::Corrupt(block))?;
                // The core the handler's interrupts arrived on no
                // longer takes what arrives at the vector for the
                // handler's.
                if u32::from(irq.core) == core
                    && !irq.of_refusals()
                    && self.vector_names(core, irq.vector)? == Some((e.object, e.born))
                {
                    self.set_vector(core, irq.vector, None)?;
                }
                if devices {
                    hw.irq_set(&irq, false);
                    if !irq.of_line() {
                        hw.irq_forget(&irq);
                    }
                }
                continue;
            }
            // A table's removal is told by the entry for its address
            // space. A table with no such entry was cut loose earlier:
            // whoever answers this record has answered that removal.
            // The same holds for a mapping that led nowhere.
            let (space, born) = match e.what {
                What::Table | What::Handler => continue,
                What::Space => (e.object, e.born),
                What::Mapping if !e.placed => continue,
                What::Mapping => (e.space, e.space_born),
            };
            // The space is there: held by this record, or, for a placed
            // mapping whose space was destroyed since, by the record of
            // whoever destroyed it. That record is newer, a party
            // answers records in the order of posting, all that wait
            // for it in one section (review finding C-K5-4), and the
            // destroyer retires only after it has answered this one.
            // Without that order the lookup below would find nothing.
            let space =
                Header::lookup(&self.mem, self.keys, space, born)?.ok_or(Fault::Corrupt(block))?;
            match (e.what, e.dma) {
                (What::Space, false) => hw.forget_space(&self.mem, core, space),
                (What::Space, true) if devices => {
                    let groups = self.groups_of(space)?;
                    hw.device_forget_domain(&self.mem, space, &groups);
                }
                (_, false) => hw.forget(&self.mem, core, space, e.vaddr, e.bits),
                (_, true) if devices => {
                    let groups = self.groups_of(space)?;
                    hw.device_forget(&self.mem, space, &groups, e.vaddr, e.bits);
                }
                (_, true) => {}
            }
        }
        Ok(())
    }

    /// Answer every record that waits for `core`: forget what each
    /// names and clear the core's bit. What a core does when it is
    /// interrupted, and while it waits. All of them in one section, so
    /// that answers come in the order of posting (review finding
    /// C-K5-4). Returns whether there was any, or the core had set
    /// its idle word, which the interrupt ends.
    ///
    /// # Errors
    /// A fault if there is no such core or a record is not what the
    /// kernel wrote.
    pub fn serve<H: Hardware>(&mut self, core: u32, hw: &mut H) -> Result<bool, Fault> {
        let (answered, woken) = self.serve_saying(core, hw)?;
        Ok(answered || woken)
    }

    /// [`Kernel::serve`], saying the two things apart: whether there
    /// was a record to answer or registers were asked for, and whether
    /// the core looked at its queues of ready threads: it had set its
    /// idle word, or one of a higher level waited than the one it ran.
    ///
    /// # Errors
    /// As [`Kernel::serve`].
    pub fn serve_saying<H: Hardware>(
        &mut self,
        core: u32,
        hw: &mut H,
    ) -> Result<(bool, bool), Fault> {
        let own = self.block(core)?;
        self.started(own)?;
        // The interrupt ends the halt of a core that had set its idle
        // word, whether it came for a record or for the queue: the
        // core looks at both.
        let idle = self.queues() && self.block_word(own, cb::IDLE)? != 0;
        if idle {
            self.set_block_word(own, cb::IDLE, 0)?;
        }
        self.turn_begins(core, own)?;
        let any = self.answer(core, hw)?;
        // Another core's call asked for the registers this one has
        // loaded: if it runs no thread they are no thread's in use,
        // and they go home. Not from a core that is in a call of its
        // own and waits there: what that call has yet to write for
        // the thread it was made by goes where the registers are, and
        // they stay where they were when it began (review finding
        // C-R-3). Whoever asked asks again.
        let asked = self.block_word(own, cb::ASKED)? != 0;
        if asked {
            self.set_block_word(own, cb::ASKED, 0)?;
            if self.run_of(own)?.is_none() && !self.has_record(own)? {
                if let Some((t, born)) = self.registers_of(own)? {
                    self.set_registers(own, None)?;
                    hw.unload_registers(&self.mem, core, self.thread_named(t, born)?);
                    self.registers_left(core, (t, born))?;
                }
            }
        }
        // Or it came because a thread of a higher level than the one
        // the core runs has joined the core's queue.
        let higher = self.queues() && !self.has_record(own)? && self.outranked(core, own)?;
        if any || idle || asked || higher {
            self.settle(Some(core), hw)?;
        }
        Ok((any || asked, idle || higher))
    }

    /// Hand the kernel what its cores run from now on
    /// ([`Kernel::dispatch`]): it keeps no queues of ready threads.
    /// For the comparison with the model's wider world, in which any
    /// thread that can run may be put on any core.
    #[cfg(any(test, feature = "free-dispatch"))]
    pub fn free_dispatch(&mut self) {
        self.free = true;
    }

    /// The end of [`Kernel::free_dispatch`], for a world that was
    /// built while no core ran anything: the queues are kept from
    /// now on, and each of these threads that can run joins its own,
    /// in this order.
    ///
    /// # Errors
    /// A fault if a thread does not verify.
    #[cfg(any(test, feature = "free-dispatch"))]
    pub fn keep_queues(&mut self, threads: &[Header]) -> Result<(), Fault> {
        self.free = false;
        for t in threads {
            self.requeue(*t)?;
        }
        Ok(())
    }

    /// Answer the records of the others for a core that has never
    /// acted: it has loaded no table and run no thread, so nothing
    /// is told to any hardware. While only some cores have been
    /// started, one that runs answers for the rest this way (review
    /// finding C-H3d-6).
    ///
    /// # Errors
    /// `Corrupt` with the core's block if the core has started:
    /// what it may still have loaded is then for itself to forget. A
    /// fault if there is no such core.
    pub fn serve_for_unstarted(&mut self, core: u32) -> Result<bool, Fault> {
        let own = self.block(core)?;
        if self.block_word(own, cb::STARTED)? != 0 {
            return Err(Fault::Corrupt(own));
        }
        self.answer(core, &mut Never)
    }

    /// Whether a core has started ([`Kernel::start_core`]).
    ///
    /// # Errors
    /// A fault if there is no such core.
    pub fn has_started(&self, core: u32) -> Result<bool, Fault> {
        let block = self.block(core)?;
        Ok(self.block_word(block, cb::STARTED)? != 0)
    }

    /// A core starts: from now on it answers for itself and nobody
    /// answers for it. The first thing a core does, once.
    ///
    /// # Errors
    /// `Corrupt` with the core's block if it has started before. A
    /// fault if there is no such core.
    pub fn start_core(&mut self, core: u32) -> Result<(), Fault> {
        let block = self.block(core)?;
        if self.block_word(block, cb::STARTED)? != 0 {
            return Err(Fault::Corrupt(block));
        }
        self.set_block_word(block, cb::STARTED, 1)
    }

    /// Nothing is done by a core that has not started.
    pub(crate) fn started(&self, block: Phys) -> Result<(), Fault> {
        if self.block_word(block, cb::STARTED)? == 0 {
            return Err(Fault::Corrupt(block));
        }
        Ok(())
    }

    /// Whether a record of any core waits for `core` to answer: what
    /// an interrupt that asks a core is for, unless it only wakes it.
    ///
    /// # Errors
    /// A fault if there is no such core.
    pub fn is_asked(&self, core: u32) -> Result<bool, Fault> {
        self.block(core)?;
        let bit = 1u64
            .checked_shl(core)
            .ok_or(Fault::BadAddress(u64::from(core)))?;
        for other in self.telling() {
            let block = self.block(other)?;
            if self.block_word(block, cb::WAITING)? & bit != 0 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn answer<H: Hardware>(&mut self, core: u32, hw: &mut H) -> Result<bool, Fault> {
        self.block(core)?;
        let bit = 1u64
            .checked_shl(core)
            .ok_or(Fault::BadAddress(u64::from(core)))?;
        let mut any = false;
        for other in self.telling() {
            let block = self.block(other)?;
            let waiting = self.block_word(block, cb::WAITING)?;
            if waiting & bit == 0 {
                continue;
            }
            self.forget_all(core, block, hw, false)?;
            self.stop_for(core, block, hw)?;
            self.set_block_word(block, cb::WAITING, waiting & !bit)?;
            any = true;
        }
        Ok(any)
    }

    /// The IOMMU reports that it has completed everything queued up to
    /// the wait request of the record with this serial number: clear
    /// its bit in that record and in every older one, and in no newer
    /// one, whose commands lie behind in the queue (review finding
    /// C-K5a-6). Returns whether any record was answered: none is when
    /// an earlier report of a newer record has answered them already.
    ///
    /// # Errors
    /// `BadAddress` with the number for a serial number newer than any
    /// wait request the IOMMU was given: the hardware or the code that
    /// reads it is wrong, and no record is answered. A fault if a block
    /// is not memory.
    pub fn iommu_answered(&mut self, serial: u64) -> Result<bool, Fault> {
        if serial > self.asked {
            return Err(Fault::BadAddress(serial));
        }
        let mut any = false;
        for core in self.telling() {
            let block = self.block(core)?;
            let waiting = self.block_word(block, cb::WAITING)?;
            if cb::IOMMU.get(waiting) == 0 || self.block_word(block, cb::SERIAL)? > serial {
                continue;
            }
            let cleared = cb::IOMMU.set(waiting, 0).ok_or(Fault::Corrupt(block))?;
            self.set_block_word(block, cb::WAITING, cleared)?;
            any = true;
        }
        Ok(any)
    }

    /// What a core that waits does when it looks again: answer the
    /// records of the others, then, if every party has answered its
    /// own, retire it: let go of what it held and return how the call
    /// ended. `Waiting` if some party has yet to answer.
    ///
    /// # Errors
    /// A fault if the core has no record.
    pub fn retire<H: Hardware>(&mut self, core: u32, hw: &mut H) -> Result<Ran, Fault> {
        let ran = self.retire_unsettled(core, hw)?;
        self.settle(Some(core), hw)?;
        Ok(ran)
    }

    /// [`Kernel::retire`] without its last step, as
    /// [`Kernel::run_unsettled`] is to [`Kernel::run_with`].
    ///
    /// # Errors
    /// As [`Kernel::retire`].
    pub fn retire_unsettled<H: Hardware>(&mut self, core: u32, hw: &mut H) -> Result<Ran, Fault> {
        let block = self.block(core)?;
        self.started(block)?;
        let corrupt = Fault::Corrupt(block);
        let state = self.block_word(block, cb::STATE)?;
        let ran = match cb::THEN.get(state) {
            cb::THEN_DONE => Ran::Done,
            cb::THEN_PREEMPTED => Ran::Preempted,
            _ => return Err(corrupt),
        };
        self.serve(core, hw)?;
        self.turn_begins(core, block)?;
        if self.block_word(block, cb::WAITING)? != 0 {
            return Ok(Ran::Waiting);
        }
        self.count_wait(block, false)?;
        // No scan reads this record any more: no party is waited for
        // and no call is writing it.
        for i in 0..self.entries(block)? {
            let e = self.entry(block, i)?;
            if e.holds {
                let h = Header::lookup(&self.mem, self.keys, e.object, e.born)?.ok_or(corrupt)?;
                self.let_go(h)?;
            }
        }
        let config = self.cores.ok_or(corrupt)?;
        for i in 0..cb::THREADS.get(state) {
            let (t, born) = self.thread_name(block, i)?;
            let h = Header::lookup(&self.mem, self.keys, t, born)?.ok_or(corrupt)?;
            self.let_go(h)?;
        }
        // The record goes; that the core has acted and what it runs
        // stay.
        self.mem.zero(block, cb::STARTED)?;
        let first = block.word(cb::FIRST_ENTRY).ok_or(corrupt)?;
        let rest = config
            .first_vector()
            .checked_sub(cb::FIRST_ENTRY)
            .ok_or(corrupt)?;
        self.mem.zero(first, rest)?;
        Ok(ran)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::arithmetic_side_effects)]
mod tests {
    use super::{cb, CoreMemory};
    use crate::check::Keys;
    use crate::kernel::{Boot, DeviceMemory, Kernel};
    use crate::mem::{ArrayMem, Phys};

    const BASE: u64 = 0x10_0000;

    fn at(offset: u64) -> Phys {
        Phys::new(BASE + offset).unwrap()
    }

    fn devices() -> [DeviceMemory; 1] {
        [DeviceMemory {
            header: at(0x88c0),
            base: at(0x10000),
            bits: 14,
        }]
    }

    fn boot(devices: &[DeviceMemory], cores: u64) -> Boot<'_> {
        Boot {
            root_header: at(0x8800),
            root_body: at(0x8000),
            root_slot_bits: 4,
            untyped_header: at(0x8840),
            untyped_base: at(0),
            untyped_bits: 15,
            controls: None,
            sched_control: Some(at(0x8880)),
            devices,
            cores: Some(CoreMemory {
                base: at(cores),
                cores: 2,
                record_full: 2,
                vectors: 2,
            }),
            kernel_half: None,
            irq_control: None,
            io_ports: None,
            published: None,
            groups: None,
            owned: &[],
            more: &[],
        }
    }

    /// The cores' blocks lie in no memory that an object is, or can be
    /// made of: boot refuses a region that overlaps the untyped
    /// memory, device memory, the root CNode or a header handed over.
    #[test]
    fn boot_refuses_blocks_that_overlap_anything() {
        let devices = devices();
        let keys = Keys::new(1, 2);
        let try_at = |cores: u64| {
            Kernel::boot(ArrayMem::<5000>::new(at(0), 0), keys, boot(&devices, cores)).is_ok()
        };
        assert!(try_at(0x8900));
        // In the untyped memory, at its end, in the root CNode, on each
        // header, on the last word before the device memory and in it.
        for inside in [0, 0x7ff8, 0x8000, 0x87f8, 0x8800, 0x8840, 0x8880, 0x88c0] {
            assert!(!try_at(inside), "{inside:#x}");
        }
        let words = boot(&devices, 0).cores.unwrap().words();
        assert!(!try_at(0x10000 - 8 * words + 8));
        assert!(!try_at(0x10000));
    }

    /// What a core waited in a call is counted once, however often the
    /// wait is looked at; a wait begins once and ends once, also at the
    /// count nought; and one that would be longer than what is counted
    /// with it is no debt but a fault (review finding C-SC-15).
    #[test]
    fn a_wait_is_counted_once_however_often_it_is_looked_at() {
        let devices = devices();
        let boot = boot(&devices, 0x8900);
        let mem = ArrayMem::<5000>::new(at(0), 0);
        let (mut k, _) = Kernel::boot(mem, Keys::new(1, 2), boot).unwrap();
        let block = k.block(0).unwrap();
        let waited = |k: &Kernel<_>| k.block_word(block, cb::WAITED).unwrap();
        assert!(k.count_wait(block, false).is_err());
        k.wait_begins(block).unwrap();
        assert!(k.wait_begins(block).is_err());
        for (now, sum) in [(0, 0), (30, 30), (30, 30), (70, 70)] {
            k.advance(now);
            k.count_wait(block, true).unwrap();
            assert_eq!(waited(&k), sum);
        }
        k.advance(75);
        k.count_wait(block, false).unwrap();
        assert_eq!(waited(&k), 75);
        assert!(k.count_wait(block, false).is_err());
    }
}
