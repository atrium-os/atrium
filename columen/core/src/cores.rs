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
//! The per-core blocks lie in memory boot is given for them and for
//! nothing else. Nothing links into a block; a block names objects by
//! address and birth stamp, and follows them with `Header::lookup`.
//!
//! Each of `run`, `serve`, `resume` and `iommu_answered` is one
//! section under the kernel lock. Clearing a bit and retiring a record
//! without the lock (kernel spec §5.5 rule 6) comes with the
//! architecture layer, where the lock is.

use crate::handle::{CapWord, Header, MapRecord};
use crate::kernel::{Budget, Halt, Kernel, Progress, Stop};
use crate::layout::{core_block as cb, slot, ADDRESS, MAX_CORES};
use crate::mem::{Fault, Mem, Phys};
use crate::pte;
use columen_abi::{Access, ObjectType, MAX_TABLE_LEVELS};

/// The most entries one step of a call, or a call that is not made in
/// steps, adds to its record: a message gives away three mapped
/// capabilities. Counted by the lockstep run, not argued (review
/// finding C-K5-3).
pub const STEP_MOST: u8 = 3;
/// The number of entries at which a record is full, unless boot says
/// otherwise.
pub const RECORD_FULL: u8 = 16;

/// The memory for the cores' blocks, for [`Boot`](crate::Boot).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CoreMemory {
    /// Where it begins. It lies in no untyped object.
    pub base: Phys,
    /// How many cores there are: 1 to 63.
    pub cores: u8,
    /// How many entries make a record full: at least 1.
    pub record_full: u8,
}

impl CoreMemory {
    /// How many entries a record has room for.
    #[must_use]
    pub fn room(&self) -> u64 {
        u64::from(self.record_full)
            .saturating_add(u64::from(STEP_MOST))
            .saturating_sub(1)
    }

    fn block_words(&self) -> u64 {
        cb::FIRST_ENTRY.saturating_add(self.room().saturating_mul(cb::ENTRY_WORDS))
    }

    /// How many words the blocks of all the cores take.
    #[must_use]
    pub fn words(&self) -> u64 {
        self.block_words().saturating_mul(u64::from(self.cores))
    }

    pub(crate) fn valid(&self) -> bool {
        (1..=MAX_CORES).contains(&self.cores) && self.record_full >= 1 && self.room() < 256
    }
    /// Whether the blocks lie wholly outside `bytes` bytes from `from`.
    pub(crate) fn apart(&self, from: Phys, bytes: u64) -> bool {
        let start = self.base.raw();
        let ends = self
            .words()
            .checked_mul(8)
            .and_then(|b| start.checked_add(b))
            .zip(from.raw().checked_add(bytes));
        ends.is_some_and(|(end, other)| end <= from.raw() || other <= start)
    }
}

/// What the kernel asks of the hardware when translations must go.
/// Passed to each call that needs it and kept nowhere.
pub trait Hardware {
    /// Interrupt each core whose bit is set, so that it serves.
    fn interrupt(&mut self, cores: u64);
    /// On this core, forget the translations of `2^bits` bytes from
    /// `vaddr` in the address space.
    fn forget(&mut self, core: u32, space: Header, vaddr: u64, bits: u8);
    /// On this core, forget every translation of the address space,
    /// and every remembered pointer to a table of it.
    fn forget_space(&mut self, core: u32, space: Header);
    /// Tell the IOMMU to forget the translations of `2^bits` bytes
    /// from `vaddr` in the DMA domain. It has when it says so, which
    /// the architecture layer passes on with
    /// [`Kernel::iommu_answered`].
    fn device_forget(&mut self, domain: Header, vaddr: u64, bits: u8);
    /// Tell the IOMMU to forget everything of the DMA domain.
    fn device_forget_domain(&mut self, domain: Header);
    /// Queue, behind everything asked of the IOMMU so far, a request to
    /// report completion with this number: the serial number of the
    /// record that waits. The report comes back as
    /// [`Kernel::iommu_answered`] with the same number.
    fn device_wait(&mut self, serial: u64);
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
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum What {
    Mapping,
    Table,
    Space,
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

    fn block(&self, core: u32) -> Result<Phys, Fault> {
        let bad = Fault::BadAddress(u64::from(core));
        let config = self.cores.ok_or(bad)?;
        if core >= u32::from(config.cores) {
            return Err(bad);
        }
        config
            .block_words()
            .checked_mul(u64::from(core))
            .and_then(|words| config.base.word(words))
            .ok_or(bad)
    }

    fn block_word(&self, block: Phys, n: u64) -> Result<u64, Fault> {
        self.mem
            .load(block.word(n).ok_or(Fault::BadAddress(block.raw()))?)
    }

    fn set_block_word(&mut self, block: Phys, n: u64, value: u64) -> Result<(), Fault> {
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
    fn telling(&self) -> impl Iterator<Item = u32> {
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
                h.set_watermark(&mut self.mem, 0)?;
                if h.caps(&self.mem)? == 0 {
                    self.release(h)?;
                }
            }
            return Ok(());
        }
        if h.caps(&self.mem)? == 0 {
            self.release(h)?;
        }
        Ok(())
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
    fn mapping_live(&self, r: &MapRecord) -> Result<Option<u64>, Fault> {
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
    /// does the work now and is never told to come back).
    pub(crate) fn note_mapping(
        &mut self,
        cap: &CapWord,
        r: &MapRecord,
        bits: u8,
    ) -> Result<(), Fault> {
        if self.cores.is_none() {
            return Ok(());
        }
        let live = self.mapping_live(r)?;
        if live.is_none() && !self.told(r)? {
            return Ok(());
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
        })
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

    /// A page table is about to be taken out of where it is installed
    /// (the caller has not yet changed its record of the place). If a
    /// walk from an address space still reaches it, name the space and
    /// the table. If not, a table above it went earlier: name the
    /// table alone if the record of that removal is unanswered, since
    /// a core may still remember a pointer to it; otherwise nobody
    /// can.
    pub(crate) fn note_table(&mut self, table: Header) -> Result<(), Fault> {
        if self.cores.is_none() {
            return Ok(());
        }
        let Some(first) = table.place(&self.mem)? else {
            return Ok(());
        };
        let born = table.born(&self.mem)?;
        let mut at = table;
        let mut place = first;
        let mut root = None;
        for _ in 0..MAX_TABLE_LEVELS {
            let Some(above) = Header::lookup(&self.mem, self.keys, place.above, place.above_born)?
            else {
                break;
            };
            if place.level == 1 {
                if above.top(&self.mem, self.keys)? == Some(at) {
                    root = Some(above);
                }
                break;
            }
            if above.kind(&self.mem)? != ObjectType::PageTable || above.caps(&self.mem)? == 0 {
                break;
            }
            let Some(next) = above.place(&self.mem)? else {
                break;
            };
            at = above;
            place = next;
        }
        match (root, self.above_named(table)?) {
            (Some(space), _) => {
                self.note_space(space)?;
                self.name(Self::bare(What::Table, table, born, false))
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
        })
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
        let block = self.block(core)?;
        if self.block_word(block, cb::STATE)? != 0 || self.block_word(block, cb::WAITING)? != 0 {
            return Err(Fault::Corrupt(block).into());
        }
        self.caller = Some(core);
        self.step_from = 0;
        let result = call(self);
        self.caller = None;
        let entries = self.entries(block)?;
        self.count_step(entries);
        self.step_from = 0;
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
        let then = match progress {
            Progress::Done => cb::THEN_DONE,
            Progress::Preempted => cb::THEN_PREEMPTED,
        };
        self.set_block_word(block, cb::STATE, cb::THEN.set(state, then).ok_or(corrupt)?)?;
        self.posted = self.posted.checked_add(1).ok_or(corrupt)?;
        self.set_block_word(block, cb::SERIAL, self.posted)?;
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
        if others != 0 {
            hw.interrupt(others);
        }
        Ok(())
    }

    /// Have `core` forget what the record in `block` names; with
    /// `devices`, tell the IOMMU instead of nothing for what is a
    /// device's.
    fn forget_all<H: Hardware>(
        &self,
        core: u32,
        block: Phys,
        hw: &mut H,
        devices: bool,
    ) -> Result<(), Fault> {
        for i in 0..self.entries(block)? {
            let e = self.entry(block, i)?;
            // A table's removal is told by the entry for its address
            // space. A table with no such entry was cut loose earlier:
            // whoever answers this record has answered that removal.
            // The same holds for a mapping that led nowhere.
            let (space, born) = match e.what {
                What::Table => continue,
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
                (What::Space, false) => hw.forget_space(core, space),
                (What::Space, true) if devices => hw.device_forget_domain(space),
                (_, false) => hw.forget(core, space, e.vaddr, e.bits),
                (_, true) if devices => hw.device_forget(space, e.vaddr, e.bits),
                (_, true) => {}
            }
        }
        Ok(())
    }

    /// Answer every record that waits for `core`: forget what each
    /// names and clear the core's bit. What a core does when it is
    /// interrupted, and while it waits. All of them in one section, so
    /// that answers come in the order of posting (review finding
    /// C-K5-4). Returns whether there was any.
    ///
    /// # Errors
    /// A fault if there is no such core or a record is not what the
    /// kernel wrote.
    pub fn serve<H: Hardware>(&mut self, core: u32, hw: &mut H) -> Result<bool, Fault> {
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
        let block = self.block(core)?;
        let corrupt = Fault::Corrupt(block);
        let state = self.block_word(block, cb::STATE)?;
        let ran = match cb::THEN.get(state) {
            cb::THEN_DONE => Ran::Done,
            cb::THEN_PREEMPTED => Ran::Preempted,
            _ => return Err(corrupt),
        };
        self.serve(core, hw)?;
        if self.block_word(block, cb::WAITING)? != 0 {
            return Ok(Ran::Waiting);
        }
        // No scan reads this record any more: no party is waited for
        // and no call is writing it.
        for i in 0..self.entries(block)? {
            let e = self.entry(block, i)?;
            if e.holds {
                let h = Header::lookup(&self.mem, self.keys, e.object, e.born)?.ok_or(corrupt)?;
                self.let_go(h)?;
            }
        }
        let words = self.cores.ok_or(corrupt)?.block_words();
        self.mem.zero(block, words)?;
        Ok(ran)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::arithmetic_side_effects)]
mod tests {
    use super::CoreMemory;
    use crate::check::Keys;
    use crate::kernel::{Boot, DeviceMemory, Kernel};
    use crate::mem::{ArrayMem, Phys};

    /// The cores' blocks lie in no memory that an object is, or can be
    /// made of: boot refuses a region that overlaps the untyped
    /// memory, device memory, the root CNode or a header handed over.
    #[test]
    fn boot_refuses_blocks_that_overlap_anything() {
        const BASE: u64 = 0x10_0000;
        let at = |offset: u64| Phys::new(BASE + offset).unwrap();
        let boot = |cores: u64| Boot {
            root_header: at(0x8800),
            root_body: at(0x8000),
            root_slot_bits: 4,
            untyped_header: at(0x8840),
            untyped_base: at(0),
            untyped_bits: 15,
            controls: None,
            sched_control: Some(at(0x8880)),
            device: Some(DeviceMemory {
                header: at(0x88c0),
                base: at(0x10000),
                bits: 14,
            }),
            cores: Some(CoreMemory {
                base: at(cores),
                cores: 2,
                record_full: 2,
            }),
        };
        let keys = Keys::new(1, 2);
        let try_at =
            |cores: u64| Kernel::boot(ArrayMem::<5000>::new(at(0), 0), keys, boot(cores)).is_ok();
        assert!(try_at(0x8900));
        // In the untyped memory, at its end, in the root CNode, on each
        // header, on the last word before the device memory and in it.
        for inside in [0, 0x7ff8, 0x8000, 0x87f8, 0x8800, 0x8840, 0x8880, 0x88c0] {
            assert!(!try_at(inside), "{inside:#x}");
        }
        let words = boot(0).cores.unwrap().words();
        assert!(!try_at(0x10000 - 8 * words + 8));
        assert!(!try_at(0x10000));
    }
}
