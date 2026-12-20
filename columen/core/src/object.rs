//! What a header records beyond the fields every kind has: the counts
//! of an untyped object, and the state of a CNode that is being
//! destroyed. Each accessor checks the kind first, because the same
//! words mean different things for different kinds.

use crate::check::Keys;
use crate::handle::{Header, SlotAt};
use crate::layout::{header, slot, thread, Field, ADDRESS, SLOT_BITS};
use crate::mem::{Fault, Mem, Phys};
use crate::pte::TABLE_ENTRIES;
use columen_abi::{ObjectType, OBJECT_HEADER_BITS};

fn get<M: Mem>(m: &M, h: Header, n: u64) -> Result<u64, Fault> {
    m.load(h.at().word(n).ok_or(Fault::BadAddress(h.at().raw()))?)
}

fn put<M: Mem>(m: &mut M, h: Header, n: u64, value: u64) -> Result<(), Fault> {
    m.store(
        h.at().word(n).ok_or(Fault::BadAddress(h.at().raw()))?,
        value,
    )
}

fn get_field<M: Mem>(m: &M, h: Header, n: u64, f: Field) -> Result<u64, Fault> {
    Ok(f.get(get(m, h, n)?))
}

fn put_field<M: Mem>(m: &mut M, h: Header, n: u64, f: Field, value: u64) -> Result<(), Fault> {
    let w = f.set(get(m, h, n)?, value).ok_or(Fault::Corrupt(h.at()))?;
    put(m, h, n, w)
}

fn small(h: Header, value: u64) -> Result<u32, Fault> {
    u32::try_from(value).map_err(|_| Fault::Corrupt(h.at()))
}

impl Header {
    fn expect<M: Mem>(self, m: &M, kind: ObjectType) -> Result<(), Fault> {
        if self.kind(m)? == kind {
            Ok(())
        } else {
            Err(Fault::Corrupt(self.at()))
        }
    }

    /// Capabilities to the object with a revoke in progress.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub fn revokes<M: Mem>(self, m: &M) -> Result<u32, Fault> {
        small(self, get_field(m, self, header::COUNTS, header::REVOKES)?)
    }

    pub(crate) fn set_revokes<M: Mem>(self, m: &mut M, n: u32) -> Result<(), Fault> {
        put_field(m, self, header::COUNTS, header::REVOKES, u64::from(n))
    }

    /// The kinds that have slots and are destroyed in steps: a CNode
    /// and a thread.
    fn expect_slots<M: Mem>(self, m: &M) -> Result<(), Fault> {
        match self.kind(m)? {
            ObjectType::CNode | ObjectType::Thread => Ok(()),
            _ => Err(Fault::Corrupt(self.at())),
        }
    }

    /// Whether the object is being destroyed.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub fn is_dying<M: Mem>(self, m: &M) -> Result<bool, Fault> {
        Ok(get_field(m, self, header::PARENT, header::DYING)? != 0)
    }

    pub(crate) fn set_dying<M: Mem>(self, m: &mut M, on: bool) -> Result<(), Fault> {
        put_field(m, self, header::PARENT, header::DYING, u64::from(on))
    }

    /// Whether the object, a member of a destruction that holds the
    /// root's zombie, has been emptied and waits for the root.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub fn is_parked<M: Mem>(self, m: &M) -> Result<bool, Fault> {
        Ok(get_field(m, self, header::PARENT, header::PARKED)? != 0)
    }

    pub(crate) fn set_parked<M: Mem>(self, m: &mut M, on: bool) -> Result<(), Fault> {
        put_field(m, self, header::PARENT, header::PARKED, u64::from(on))
    }

    /// Untyped: bytes handed out from its start.
    ///
    /// # Errors
    /// `Corrupt` if the object is not untyped; `NoMemory`.
    pub fn watermark<M: Mem>(self, m: &M) -> Result<u64, Fault> {
        self.expect(m, ObjectType::Untyped)?;
        get(m, self, header::WATERMARK)
    }

    pub(crate) fn set_watermark<M: Mem>(self, m: &mut M, bytes: u64) -> Result<(), Fault> {
        self.expect(m, ObjectType::Untyped)?;
        put(m, self, header::WATERMARK, bytes)
    }

    /// Untyped: bytes taken from its end for the headers of what was
    /// made from it.
    ///
    /// # Errors
    /// `Corrupt` if the object is not untyped; `NoMemory`.
    pub fn header_bytes<M: Mem>(self, m: &M) -> Result<u64, Fault> {
        self.expect(m, ObjectType::Untyped)?;
        get(m, self, header::HEADERS)
    }

    pub(crate) fn set_header_bytes<M: Mem>(self, m: &mut M, bytes: u64) -> Result<(), Fault> {
        self.expect(m, ObjectType::Untyped)?;
        put(m, self, header::HEADERS, bytes)
    }

    /// Live objects made from this one; 0 for anything but untyped
    /// memory, from which alone objects are made.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub fn children<M: Mem>(self, m: &M) -> Result<u32, Fault> {
        if self.kind(m)? != ObjectType::Untyped {
            return Ok(0);
        }
        small(
            self,
            get_field(m, self, header::CHILDREN_WORD, header::CHILDREN)?,
        )
    }

    pub(crate) fn set_children<M: Mem>(self, m: &mut M, n: u32) -> Result<(), Fault> {
        self.expect(m, ObjectType::Untyped)?;
        put_field(
            m,
            self,
            header::CHILDREN_WORD,
            header::CHILDREN,
            u64::from(n),
        )
    }

    /// CNode or thread: how many slots it has, the kernel's own first
    /// slot included.
    ///
    /// # Errors
    /// `Corrupt` if the object is neither or its size makes no sense;
    /// `NoMemory`.
    pub fn slots<M: Mem>(self, m: &M) -> Result<u32, Fault> {
        if self.kind(m)? == ObjectType::Thread {
            return Ok(thread::SLOTS);
        }
        self.expect(m, ObjectType::CNode)?;
        self.bits(m)?
            .checked_sub(SLOT_BITS)
            .and_then(|b| 1u32.checked_shl(u32::from(b)))
            .ok_or(Fault::Corrupt(self.at()))
    }

    /// Dying CNode: how many of its slots, counted from the first a
    /// user can name, have been looked at.
    ///
    /// # Errors
    /// `Corrupt` if the object is not a CNode; `NoMemory`.
    pub fn scan<M: Mem>(self, m: &M) -> Result<u32, Fault> {
        self.expect_slots(m)?;
        small(self, get_field(m, self, header::SCAN_WORD, header::SCAN)?)
    }

    pub(crate) fn set_scan<M: Mem>(self, m: &mut M, n: u32) -> Result<(), Fault> {
        self.expect_slots(m)?;
        put_field(m, self, header::SCAN_WORD, header::SCAN, u64::from(n))
    }

    /// Root of a destruction: the slot that holds its zombie.
    ///
    /// # Errors
    /// `Corrupt` if the object is not a CNode; `NotAnObject` if the
    /// link does not lead to an occupied slot; `NoMemory`.
    pub fn zombie_slot<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<SlotAt>, Fault> {
        self.expect_slots(m)?;
        let w = get(m, self, header::LINK)?;
        if header::ROOT.get(w) == 0 {
            return Ok(None);
        }
        SlotAt::from_link(m, keys, ADDRESS.get(w)).map(Some)
    }

    pub(crate) fn set_zombie_slot<M: Mem>(
        self,
        m: &mut M,
        slot: Option<SlotAt>,
    ) -> Result<(), Fault> {
        self.expect_slots(m)?;
        let w = match slot {
            None => 0,
            Some(s) => ADDRESS
                .set(0, s.at().raw())
                .and_then(|w| header::ROOT.set(w, 1))
                .ok_or(Fault::Corrupt(self.at()))?,
        };
        put(m, self, header::LINK, w)
    }

    /// Member of a destruction: the next member.
    ///
    /// # Errors
    /// As [`Header::zombie_slot`].
    pub fn next_member<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<Header>, Fault> {
        self.expect_slots(m)?;
        let w = get(m, self, header::LINK)?;
        if header::ROOT.get(w) != 0 || w == 0 {
            return Ok(None);
        }
        Header::from_link(m, keys, ADDRESS.get(w)).map(Some)
    }

    /// Only for an object that is not a root: the word is the root's
    /// zombie slot otherwise.
    pub(crate) fn set_next_member<M: Mem>(
        self,
        m: &mut M,
        next: Option<Header>,
    ) -> Result<(), Fault> {
        self.expect_slots(m)?;
        if header::ROOT.get(get(m, self, header::LINK)?) != 0 {
            return Err(Fault::Corrupt(self.at()));
        }
        put(m, self, header::LINK, next.map_or(0, |h| h.at().raw()))
    }

    /// Root of a destruction: the first member still to be destroyed.
    ///
    /// # Errors
    /// As [`Header::zombie_slot`].
    pub fn head<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<Header>, Fault> {
        self.expect_slots(m)?;
        let short = get_field(m, self, header::SCAN_WORD, header::HEAD)?;
        if short == 0 {
            return Ok(None);
        }
        let raw = short
            .checked_shl(u32::from(OBJECT_HEADER_BITS))
            .ok_or(Fault::Corrupt(self.at()))?;
        Header::from_link(m, keys, raw).map(Some)
    }

    pub(crate) fn set_head<M: Mem>(self, m: &mut M, head: Option<Header>) -> Result<(), Fault> {
        self.expect_slots(m)?;
        let short = head
            .map_or(Some(0), |h| {
                h.at().raw().checked_shr(u32::from(OBJECT_HEADER_BITS))
            })
            .ok_or(Fault::Corrupt(self.at()))?;
        put_field(m, self, header::SCAN_WORD, header::HEAD, short)
    }

    /// Root of a destruction: the last member.
    ///
    /// # Errors
    /// As [`Header::zombie_slot`].
    pub fn tail<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<Header>, Fault> {
        self.expect_slots(m)?;
        let raw = get(m, self, header::TAIL)?;
        if raw == 0 {
            return Ok(None);
        }
        Header::from_link(m, keys, raw).map(Some)
    }

    pub(crate) fn set_tail<M: Mem>(self, m: &mut M, tail: Option<Header>) -> Result<(), Fault> {
        self.expect_slots(m)?;
        put(m, self, header::TAIL, tail.map_or(0, |h| h.at().raw()))
    }

    fn husk_word<M: Mem>(self, m: &M) -> Result<crate::mem::Phys, Fault> {
        SlotAt::park(m, self)?
            .at()
            .word(slot::HUSK)
            .ok_or(Fault::Corrupt(self.at()))
    }

    /// Root of a destruction: the member that holds the root's zombie,
    /// which is emptied like any member and released only with the
    /// root. Kept in the CNode's own first slot, which is empty
    /// whenever there is a husk: a root has a husk only when its zombie
    /// sits in one of its own members, and a member has no capability,
    /// so no other destruction scans it; a zombie is put in the first
    /// slot only by a destruction that finds it while scanning.
    ///
    /// # Errors
    /// As [`Header::zombie_slot`].
    pub fn husk<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<Header>, Fault> {
        if !SlotAt::park(m, self)?.is_empty(m)? {
            return Ok(None);
        }
        let raw = m.load(self.husk_word(m)?)?;
        if raw == 0 {
            return Ok(None);
        }
        Header::from_link(m, keys, raw).map(Some)
    }

    /// # Errors
    /// `Corrupt` if the CNode's own slot is occupied: the two never
    /// happen together.
    pub(crate) fn set_husk<M: Mem>(self, m: &mut M, husk: Option<Header>) -> Result<(), Fault> {
        if husk.is_some() && !SlotAt::park(m, self)?.is_empty(m)? {
            return Err(Fault::Corrupt(self.at()));
        }
        let at = self.husk_word(m)?;
        m.store(at, husk.map_or(0, |h| h.at().raw()))
    }

    /// Clear everything a destruction wrote in the header.
    pub(crate) fn settle<M: Mem>(self, m: &mut M) -> Result<(), Fault> {
        self.expect_slots(m)?;
        self.set_dying(m, false)?;
        self.set_parked(m, false)?;
        put(m, self, header::LINK, 0)?;
        put(m, self, header::SCAN_WORD, 0)?;
        put(m, self, header::TAIL, 0)?;
        if SlotAt::park(m, self)?.is_empty(m)? {
            let at = self.husk_word(m)?;
            m.store(at, 0)?;
        }
        Ok(())
    }

    fn expect_space<M: Mem>(self, m: &M) -> Result<(), Fault> {
        match self.kind(m)? {
            ObjectType::AddressSpace | ObjectType::DmaDomain => Ok(()),
            _ => Err(Fault::Corrupt(self.at())),
        }
    }

    /// Address space or DMA domain: its top table. `None` for any other
    /// kind.
    ///
    /// # Errors
    /// `Corrupt` if the link does not lead to the table it was written
    /// for: both ends of this link are cleared together.
    pub fn top<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<Header>, Fault> {
        if self.expect_space(m).is_err() {
            return Ok(None);
        }
        match ADDRESS.get(get(m, self, header::TOP)?) {
            0 => Ok(None),
            raw => Header::lookup(m, keys, raw, get(m, self, header::TOP_BORN)?)?
                .ok_or(Fault::Corrupt(self.at()))
                .map(Some),
        }
    }

    pub(crate) fn set_top<M: Mem>(
        self,
        m: &mut M,
        top: Option<(Header, u64)>,
    ) -> Result<(), Fault> {
        self.expect_space(m)?;
        let (raw, born) = top.map_or((0, 0), |(t, born)| (t.at().raw(), born));
        put(m, self, header::TOP, raw)?;
        put(m, self, header::TOP_BORN, born)
    }

    /// Page table: the record of where it is installed, as written.
    /// What it names may be gone ([`Place`]). `None` for a table that is
    /// installed nowhere and for any other kind.
    ///
    /// # Errors
    /// `Corrupt` if a field is out of range; `NoMemory`.
    pub fn place<M: Mem>(self, m: &M) -> Result<Option<Place>, Fault> {
        if self.kind(m)? != ObjectType::PageTable {
            return Ok(None);
        }
        let w = get(m, self, header::PLACE)?;
        let corrupt = Fault::Corrupt(self.at());
        let level = u8::try_from(header::LEVEL.get(w)).map_err(|_| corrupt)?;
        if level == 0 {
            return Ok(None);
        }
        Ok(Some(Place {
            above: ADDRESS.get(w),
            above_born: get(m, self, header::ABOVE_BORN)?,
            level,
            index: header::INDEX.get(w),
        }))
    }

    pub(crate) fn set_place<M: Mem>(self, m: &mut M, place: Option<Place>) -> Result<(), Fault> {
        self.expect(m, ObjectType::PageTable)?;
        let corrupt = Fault::Corrupt(self.at());
        let (w, born) = match place {
            None => (0, 0),
            Some(p) => (
                ADDRESS
                    .set(0, p.above)
                    .and_then(|w| header::LEVEL.set(w, u64::from(p.level)))
                    .and_then(|w| header::INDEX.set(w, p.index))
                    .ok_or(corrupt)?,
                p.above_born,
            ),
        };
        put(m, self, header::PLACE, w)?;
        put(m, self, header::ABOVE_BORN, born)
    }

    /// Page table: mappings entered in it. 0 for any other kind.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub fn entries<M: Mem>(self, m: &M) -> Result<u32, Fault> {
        if self.kind(m)? != ObjectType::PageTable {
            return Ok(0);
        }
        small(
            self,
            get_field(m, self, header::TABLE_COUNTS, header::ENTRIES)?,
        )
    }

    /// Page table: tables installed in it. 0 for any other kind.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub fn tables<M: Mem>(self, m: &M) -> Result<u32, Fault> {
        if self.kind(m)? != ObjectType::PageTable {
            return Ok(0);
        }
        small(
            self,
            get_field(m, self, header::TABLE_COUNTS, header::TABLES)?,
        )
    }

    pub(crate) fn set_tables<M: Mem>(self, m: &mut M, n: u32) -> Result<(), Fault> {
        self.expect(m, ObjectType::PageTable)?;
        put_field(m, self, header::TABLE_COUNTS, header::TABLES, u64::from(n))
    }

    pub(crate) fn set_entries<M: Mem>(self, m: &mut M, n: u32) -> Result<(), Fault> {
        self.expect(m, ObjectType::PageTable)?;
        put_field(m, self, header::TABLE_COUNTS, header::ENTRIES, u64::from(n))
    }

    fn frame_count<M: Mem>(self, m: &M, n: u64, f: Field) -> Result<u32, Fault> {
        // Loud for any other kind: a device frame's capability names
        // an untyped object, whose words here are its watermarks.
        self.expect(m, ObjectType::Frame)?;
        small(self, get_field(m, self, n, f)?)
    }

    fn set_frame_count<M: Mem>(self, m: &mut M, n: u64, f: Field, v: u32) -> Result<(), Fault> {
        self.expect(m, ObjectType::Frame)?;
        put_field(m, self, n, f, u64::from(v))
    }

    /// Frame: capabilities that record a writable mapping into an
    /// address space.
    ///
    /// # Errors
    /// `Corrupt` for any other kind; `NoMemory` from the memory.
    pub fn cpu_writers<M: Mem>(self, m: &M) -> Result<u32, Fault> {
        self.frame_count(m, header::WRITERS, header::CPU_WRITERS)
    }

    /// Frame: capabilities that record a writable mapping into a DMA
    /// domain.
    ///
    /// # Errors
    /// `Corrupt` for any other kind; `NoMemory` from the memory.
    pub fn dma_writers<M: Mem>(self, m: &M) -> Result<u32, Fault> {
        self.frame_count(m, header::WRITERS, header::DMA_WRITERS)
    }

    /// Frame: capabilities that record an executable mapping.
    ///
    /// # Errors
    /// `Corrupt` for any other kind; `NoMemory` from the memory.
    pub fn executors<M: Mem>(self, m: &M) -> Result<u32, Fault> {
        self.frame_count(m, header::EXECUTORS_WORD, header::EXECUTORS)
    }

    pub(crate) fn set_cpu_writers<M: Mem>(self, m: &mut M, n: u32) -> Result<(), Fault> {
        self.set_frame_count(m, header::WRITERS, header::CPU_WRITERS, n)
    }

    pub(crate) fn set_dma_writers<M: Mem>(self, m: &mut M, n: u32) -> Result<(), Fault> {
        self.set_frame_count(m, header::WRITERS, header::DMA_WRITERS, n)
    }

    pub(crate) fn set_executors<M: Mem>(self, m: &mut M, n: u32) -> Result<(), Fault> {
        self.set_frame_count(m, header::EXECUTORS_WORD, header::EXECUTORS, n)
    }

    fn table_word<M: Mem>(self, m: &M, half: u64, index: u64) -> Result<Phys, Fault> {
        self.expect(m, ObjectType::PageTable)?;
        let corrupt = Fault::Corrupt(self.at());
        if index >= TABLE_ENTRIES {
            return Err(corrupt);
        }
        let n = half
            .checked_mul(TABLE_ENTRIES)
            .and_then(|w| w.checked_add(index))
            .ok_or(corrupt)?;
        self.body(m)?.word(n).ok_or(corrupt)
    }

    /// Page table: entry `index` as the processor reads it.
    ///
    /// # Errors
    /// `Corrupt` if the object is not a page table or `index` is not in
    /// it; `NoMemory`.
    pub fn entry<M: Mem>(self, m: &M, index: u64) -> Result<u64, Fault> {
        m.load(self.table_word(m, 0, index)?)
    }

    /// Page table: the header of the table installed at `index`, as the
    /// kernel's own page records it; 0 if none.
    ///
    /// # Errors
    /// As [`Header::entry`].
    pub fn below<M: Mem>(self, m: &M, index: u64) -> Result<u64, Fault> {
        m.load(self.table_word(m, 1, index)?)
    }

    /// Write entry `index` and the kernel's word beside it.
    pub(crate) fn set_entry<M: Mem>(
        self,
        m: &mut M,
        index: u64,
        entry: u64,
        below: u64,
    ) -> Result<(), Fault> {
        let at = self.table_word(m, 0, index)?;
        let beside = self.table_word(m, 1, index)?;
        m.store(at, entry)?;
        m.store(beside, below)
    }
}

impl Header {
    fn thread_word<M: Mem>(self, m: &M, n: u64) -> Result<Phys, Fault> {
        self.expect(m, ObjectType::Thread)?;
        self.body(m)?.word(n).ok_or(Fault::Corrupt(self.at()))
    }

    /// Thread: its SchedContext. SchedContext: its thread. `None` for
    /// any other kind. Each names the other and both ends are written
    /// together, so a link whose other end does not name this object
    /// is not the kernel's.
    ///
    /// # Errors
    /// `Corrupt` if the two ends disagree; `NotAnObject`, `NoMemory`.
    pub fn sched<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<Header>, Fault> {
        let corrupt = Fault::Corrupt(self.at());
        let (raw, wanted) = match self.kind(m)? {
            ObjectType::Thread => (
                m.load(self.thread_word(m, thread::SCHED)?)?,
                ObjectType::SchedContext,
            ),
            ObjectType::SchedContext => (
                ADDRESS.get(get(m, self, header::BOUND_THREAD)?),
                ObjectType::Thread,
            ),
            _ => return Ok(None),
        };
        if raw == 0 {
            return Ok(None);
        }
        let other = Header::from_link(m, keys, raw)?;
        if other.kind(m)? != wanted {
            return Err(corrupt);
        }
        let back = match wanted {
            ObjectType::Thread => m.load(other.thread_word(m, thread::SCHED)?)?,
            _ => ADDRESS.get(get(m, other, header::BOUND_THREAD)?),
        };
        if back != self.at().raw() {
            return Err(corrupt);
        }
        Ok(Some(other))
    }

    /// Write one end of the link between a thread and a SchedContext.
    pub(crate) fn set_sched<M: Mem>(self, m: &mut M, other: Option<Header>) -> Result<(), Fault> {
        let raw = other.map_or(0, |o| o.at().raw());
        match self.kind(m)? {
            ObjectType::Thread => {
                let at = self.thread_word(m, thread::SCHED)?;
                m.store(at, raw)
            }
            ObjectType::SchedContext => put_field(m, self, header::BOUND_THREAD, ADDRESS, raw),
            _ => Err(Fault::Corrupt(self.at())),
        }
    }

    /// SchedContext: whether the SchedControl has put time in it.
    /// `false` for any other kind.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub fn has_time<M: Mem>(self, m: &M) -> Result<bool, Fault> {
        if self.kind(m)? != ObjectType::SchedContext {
            return Ok(false);
        }
        Ok(get_field(m, self, header::BOUND_THREAD, header::HAS_TIME)? != 0)
    }

    pub(crate) fn set_time<M: Mem>(self, m: &mut M, on: bool) -> Result<(), Fault> {
        self.expect(m, ObjectType::SchedContext)?;
        put_field(
            m,
            self,
            header::BOUND_THREAD,
            header::HAS_TIME,
            u64::from(on),
        )
    }

    /// Thread: whether it has been resumed and not suspended since.
    /// `false` for any other kind.
    ///
    /// # Errors
    /// `Corrupt` if the word is neither 0 nor 1; `NoMemory`.
    pub fn is_started<M: Mem>(self, m: &M) -> Result<bool, Fault> {
        if self.kind(m)? != ObjectType::Thread {
            return Ok(false);
        }
        match m.load(self.thread_word(m, thread::STARTED)?)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Fault::Corrupt(self.at())),
        }
    }

    pub(crate) fn set_started<M: Mem>(self, m: &mut M, on: bool) -> Result<(), Fault> {
        let at = self.thread_word(m, thread::STARTED)?;
        m.store(at, u64::from(on))
    }

    /// Thread: the slot of its revoke in progress. `None` for any
    /// other kind. Both ends are checked: the slot is occupied and
    /// names this thread as its revoker.
    ///
    /// # Errors
    /// `Corrupt` if the slot does not name this thread; `NotAnObject`,
    /// `NoMemory`.
    pub fn revoking<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<SlotAt>, Fault> {
        if self.kind(m)? != ObjectType::Thread {
            return Ok(None);
        }
        let raw = m.load(self.thread_word(m, thread::REVOKING)?)?;
        if raw == 0 {
            return Ok(None);
        }
        let at = SlotAt::from_link(m, keys, raw)?;
        if at.revoker(m, keys)? != Some(self) {
            return Err(Fault::Corrupt(self.at()));
        }
        Ok(Some(at))
    }

    pub(crate) fn set_revoking_slot<M: Mem>(
        self,
        m: &mut M,
        at: Option<SlotAt>,
    ) -> Result<(), Fault> {
        let word = self.thread_word(m, thread::REVOKING)?;
        m.store(word, at.map_or(0, |s| s.at().raw()))
    }
}

/// A page table's record of where it is installed. It is kept when
/// the table above is destroyed, so that destroying a table never
/// visits what is in it; whoever reads it looks the object up by its
/// birth stamp first.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Place {
    /// The address of the header of what is above: a table, an address
    /// space or a DMA domain.
    pub above: u64,
    /// That object's birth stamp.
    pub above_born: u64,
    /// The table's own level, 1 for a top table.
    pub level: u8,
    /// The index of its entry in the table above; 0 for a top table.
    pub index: u64,
}
