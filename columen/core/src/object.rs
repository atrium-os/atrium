//! What a header records beyond the fields every kind has: the counts
//! of an untyped object, and the state of a CNode that is being
//! destroyed. Each accessor checks the kind first, because the same
//! words mean different things for different kinds.

use crate::check::Keys;
use crate::handle::{Header, SlotAt};
use crate::layout::{
    endpoint, header, notification, reply, sched, slot, space, thread, Field, ADDRESS, SLOT_BITS,
};
use crate::mem::{within, Fault, Mem, Phys};
use crate::pte::{Architecture, KERNEL_HALF, KERNEL_HALF_MARK, TABLE_ENTRIES};
use crate::wait::{Answered, Message, MESSAGE_WORDS};
use columen_abi::{Error, ObjectType, OBJECT_HEADER_BITS};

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
    pub(crate) fn expect<M: Mem>(self, m: &M, kind: ObjectType) -> Result<(), Fault> {
        if self.kind(m)? == kind {
            Ok(())
        } else {
            Err(Fault::Corrupt(self.at()))
        }
    }

    /// Where the body is of an object that has to be of this kind:
    /// the kind and the address are in one word, read once.
    pub(crate) fn body_of<M: Mem>(self, m: &M, kind: ObjectType) -> Result<Phys, Fault> {
        let word = get(m, self, header::BODY)?;
        if header::KIND.get(word) != u64::from(kind.raw()) {
            return Err(Fault::Corrupt(self.at()));
        }
        Phys::new(ADDRESS.get(word)).ok_or(Fault::Corrupt(self.at()))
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

    /// The kinds that are destroyed in steps: a CNode and a thread,
    /// which have slots to empty, and an endpoint, which has threads
    /// to wake.
    fn expect_slots<M: Mem>(self, m: &M) -> Result<(), Fault> {
        match self.kind(m)? {
            ObjectType::CNode | ObjectType::Thread | ObjectType::Endpoint => Ok(()),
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
        Ok(header::HANDED_OUT.get(get(m, self, header::WATERMARK)?))
    }

    /// Untyped: how far up from its start its memory is known to be
    /// zero. Every byte from the watermark to here is zero, and this is
    /// never below the watermark.
    ///
    /// # Errors
    /// `Corrupt` if the object is not untyped; `NoMemory`.
    pub fn clean<M: Mem>(self, m: &M) -> Result<u64, Fault> {
        self.expect(m, ObjectType::Untyped)?;
        let word = get(m, self, header::WATERMARK)?;
        header::HANDED_OUT
            .get(word)
            .checked_add(header::CLEAN_AHEAD.get(word))
            .ok_or(Fault::Corrupt(self.at()))
    }

    /// Untyped: the watermark and the end of the zeroed memory, written
    /// together. `(0, 0)` is the reset, when the last object made from
    /// it is gone: what was handed out held objects, so none of it is
    /// clean, and there is no way to move one number back without the
    /// other.
    pub(crate) fn set_marks<M: Mem>(
        self,
        m: &mut M,
        (watermark, clean): (u64, u64),
    ) -> Result<(), Fault> {
        self.expect(m, ObjectType::Untyped)?;
        let corrupt = Fault::Corrupt(self.at());
        let ahead = clean.checked_sub(watermark).ok_or(corrupt)?;
        let word = header::HANDED_OUT
            .set(0, watermark)
            .and_then(|w| header::CLEAN_AHEAD.set(w, ahead))
            .ok_or(corrupt)?;
        put(m, self, header::WATERMARK, word)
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

    /// How many records name the object and so hold it.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub fn holds<M: Mem>(self, m: &M) -> Result<u32, Fault> {
        small(self, get_field(m, self, header::PARENT, header::HOLDS)?)
    }

    pub(crate) fn set_holds<M: Mem>(self, m: &mut M, n: u32) -> Result<(), Fault> {
        put_field(m, self, header::PARENT, header::HOLDS, u64::from(n))
    }

    /// Untyped: holds on what was made from it, at whatever remove,
    /// and on itself if it is device memory.
    ///
    /// # Errors
    /// `Corrupt` if the object is not untyped; `NoMemory`.
    pub fn held_within<M: Mem>(self, m: &M) -> Result<u32, Fault> {
        self.expect(m, ObjectType::Untyped)?;
        small(
            self,
            get_field(m, self, header::CHILDREN_WORD, header::HELD_WITHIN)?,
        )
    }

    pub(crate) fn set_held_within<M: Mem>(self, m: &mut M, n: u32) -> Result<(), Fault> {
        self.expect(m, ObjectType::Untyped)?;
        put_field(
            m,
            self,
            header::CHILDREN_WORD,
            header::HELD_WITHIN,
            u64::from(n),
        )
    }

    /// CNode, thread or endpoint: how many slots it has, the kernel's
    /// own first slot included.
    ///
    /// # Errors
    /// `Corrupt` if the object is neither or its size makes no sense;
    /// `NoMemory`.
    pub fn slots<M: Mem>(self, m: &M) -> Result<u32, Fault> {
        match self.kind(m)? {
            ObjectType::Thread => return Ok(thread::SLOTS),
            ObjectType::IrqHandler => return Ok(crate::layout::handler::SLOTS),
            // The kernel's own slot and no other.
            ObjectType::Endpoint => return Ok(1),
            _ => {}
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

    /// Device: the DMA domain it is attached to. `None` for one that
    /// is attached to none, and for any other kind.
    ///
    /// # Errors
    /// `Corrupt` if the link does not lead to the domain it was
    /// written for: a domain that goes lets go of its devices first.
    pub fn attached<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<Header>, Fault> {
        if self.kind(m)? != ObjectType::Device {
            return Ok(None);
        }
        let corrupt = Fault::Corrupt(self.at());
        match ADDRESS.get(get(m, self, header::ATTACHED)?) {
            0 => Ok(None),
            raw => {
                let born = get(m, self, header::ATTACHED_BORN)?;
                let domain = Header::lookup(m, keys, raw, born)?.ok_or(corrupt)?;
                if domain.kind(m)? != ObjectType::DmaDomain {
                    return Err(corrupt);
                }
                Ok(Some(domain))
            }
        }
    }

    /// Device: write the link to its domain, or clear it.
    pub(crate) fn set_attached<M: Mem>(
        self,
        m: &mut M,
        domain: Option<Header>,
    ) -> Result<(), Fault> {
        self.expect(m, ObjectType::Device)?;
        let (raw, born) = match domain {
            Some(d) => (d.at().raw(), d.born(m)?),
            None => (0, 0),
        };
        put_field(m, self, header::ATTACHED, ADDRESS, raw)?;
        put(m, self, header::ATTACHED_BORN, born)
    }

    /// DMA domain: how many devices are attached to it. 0 for any
    /// other kind.
    ///
    /// # Errors
    /// `Corrupt` if the word is not a count; `NoMemory`.
    pub fn devices<M: Mem>(self, m: &M) -> Result<u32, Fault> {
        if self.kind(m)? != ObjectType::DmaDomain {
            return Ok(0);
        }
        small(self, get(m, self, header::ATTACHED_DEVICES)?)
    }

    pub(crate) fn set_devices<M: Mem>(self, m: &mut M, n: u32) -> Result<(), Fault> {
        self.expect(m, ObjectType::DmaDomain)?;
        put(m, self, header::ATTACHED_DEVICES, u64::from(n))
    }

    /// Address space: its page of trap stubs, once registered. `None`
    /// before, and for any other kind.
    ///
    /// # Errors
    /// `Corrupt` if the words are not ones the kernel writes;
    /// `NoMemory`.
    pub fn trap_page<M: Mem>(self, m: &M) -> Result<Option<TrapPage>, Fault> {
        if self.kind(m)? != ObjectType::AddressSpace {
            return Ok(None);
        }
        let corrupt = Fault::Corrupt(self.at());
        let body = self.body(m)?;
        let word = |n: u64| m.load(body.word(n).ok_or(corrupt)?);
        let (w, frame, frame_born) = (
            word(space::TRAP)?,
            word(space::FRAME)?,
            word(space::FRAME_BORN)?,
        );
        if space::SET.get(w) == 0 {
            return if (w, frame, frame_born) == (0, 0, 0) {
                Ok(None)
            } else {
                Err(corrupt)
            };
        }
        let dispatch = if space::DISPATCH.get(w) == 0 {
            if space::OFFSET.get(w) != 0 {
                return Err(corrupt);
            }
            None
        } else {
            Some(u16::try_from(space::OFFSET.get(w)).map_err(|_| corrupt)?)
        };
        let address = space::PAGE
            .get(w)
            .checked_shl(space::PAGE.lo())
            .ok_or(corrupt)?;
        // Nothing is written outside the fields.
        let again = TrapPage {
            address,
            frame,
            frame_born,
            dispatch,
        };
        if again.word() != Some(w) || frame == 0 {
            return Err(corrupt);
        }
        Ok(Some(again))
    }

    /// Register the page: once, when there is none.
    pub(crate) fn set_trap_page<M: Mem>(self, m: &mut M, t: TrapPage) -> Result<(), Fault> {
        let corrupt = Fault::Corrupt(self.at());
        if self.kind(m)? != ObjectType::AddressSpace || self.trap_page(m)?.is_some() {
            return Err(corrupt);
        }
        let body = self.body(m)?;
        m.store(body.word(space::FRAME).ok_or(corrupt)?, t.frame)?;
        m.store(body.word(space::FRAME_BORN).ok_or(corrupt)?, t.frame_born)?;
        m.store(
            body.word(space::TRAP).ok_or(corrupt)?,
            t.word().ok_or(corrupt)?,
        )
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
        let index = within(index, TABLE_ENTRIES).ok_or(corrupt)?;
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

    /// Page table: whether the upper half of its first page holds the
    /// kernel's entries, which a top table of an address space has so
    /// that a core that walks from it reaches the kernel too. Said by
    /// the kernel's own word beside the first of them, which is used
    /// for nothing else: a table that has the kernel's half is the top
    /// table of a space or is installed nowhere.
    ///
    /// # Errors
    /// As [`Header::entry`]; `Corrupt` for a word that is neither.
    pub fn has_kernel_half<M: Mem>(self, m: &M) -> Result<bool, Fault> {
        // Where the kernel has a root of its own, that word is one like
        // the others.
        if !M::Arch::KERNEL_HALF {
            self.expect(m, ObjectType::PageTable)?;
            return Ok(false);
        }
        match self.below(m, KERNEL_HALF)? {
            0 => Ok(false),
            KERNEL_HALF_MARK => Ok(true),
            _ => Err(Fault::Corrupt(self.at())),
        }
    }

    /// Give the table the kernel's half, copied from `from` (256 words
    /// the hardware layer made at boot; with none, the entries stay as
    /// they are, which is empty), or with `None` take it away.
    pub(crate) fn set_kernel_half<M: Mem>(
        self,
        m: &mut M,
        from: Option<Option<Phys>>,
    ) -> Result<(), Fault> {
        if !M::Arch::KERNEL_HALF {
            return Ok(());
        }
        let corrupt = Fault::Corrupt(self.at());
        for i in 0..KERNEL_HALF {
            let index = KERNEL_HALF.checked_add(i).ok_or(corrupt)?;
            let entry = match from {
                None => 0,
                Some(None) => continue,
                Some(Some(template)) => m.load(template.word(i).ok_or(corrupt)?)?,
            };
            let at = self.table_word(m, 0, index)?;
            m.store(at, entry)?;
        }
        let beside = self.table_word(m, 1, KERNEL_HALF)?;
        m.store(beside, if from.is_some() { KERNEL_HALF_MARK } else { 0 })
    }

    /// Where entry `index` lies, for [`crate::Order`].
    pub(crate) fn entry_place<M: Mem>(self, m: &M, index: u64) -> Result<Phys, Fault> {
        self.table_word(m, 0, index)
    }

    /// Write entry `index` and the kernel's word beside it. The caller
    /// says what comes before and after ([`crate::Order`]).
    ///
    /// An entry in use never becomes another: it is taken out first,
    /// and what the processors keep of it with it. So no right of a
    /// mapping is ever widened in place, and a fault for want of a right
    /// is never one an older entry gave (arm64 relies on it: review of
    /// be9afe21c). The callers look before; this is the one place where
    /// entries of a program or a device are written, and it looks again.
    ///
    /// # Errors
    /// `Corrupt`: an entry in use would have become another.
    pub(crate) fn set_entry<M: Mem>(
        self,
        m: &mut M,
        index: u64,
        entry: u64,
        below: u64,
    ) -> Result<(), Fault> {
        let at = self.table_word(m, 0, index)?;
        let beside = self.table_word(m, 1, index)?;
        if entry != 0 && m.load(at)? != 0 {
            return Err(Fault::Corrupt(self.at()));
        }
        m.store(at, entry)?;
        m.store(beside, below)
    }
}

impl Header {
    pub(crate) fn thread_word<M: Mem>(self, m: &M, n: u64) -> Result<Phys, Fault> {
        self.body_of(m, ObjectType::Thread)?
            .word(n)
            .ok_or(Fault::Corrupt(self.at()))
    }

    /// Where word `n` of a SchedContext's body is.
    pub(crate) fn sched_word<M: Mem>(self, m: &M, n: u64) -> Result<Phys, Fault> {
        self.body_of(m, ObjectType::SchedContext)?
            .word(n)
            .ok_or(Fault::Corrupt(self.at()))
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

    /// SchedContext: the core its time is on.
    ///
    /// # Errors
    /// `Corrupt` if the object is not a SchedContext; `NotAnObject`,
    /// `NoMemory`.
    pub fn sched_core<M: Mem>(self, m: &M) -> Result<u32, Fault> {
        self.expect(m, ObjectType::SchedContext)?;
        small(
            self,
            get_field(m, self, header::BOUND_THREAD, header::SCHED_CORE)?,
        )
    }

    pub(crate) fn set_sched_core<M: Mem>(self, m: &mut M, core: u32) -> Result<(), Fault> {
        self.expect(m, ObjectType::SchedContext)?;
        put_field(
            m,
            self,
            header::BOUND_THREAD,
            header::SCHED_CORE,
            u64::from(core),
        )
    }

    /// SchedContext: the number its threads work for (kernel spec
    /// §4.3c).
    ///
    /// # Errors
    /// `Corrupt` if the object is not a SchedContext; `NotAnObject`,
    /// `NoMemory`.
    pub fn number<M: Mem>(self, m: &M) -> Result<u64, Fault> {
        self.expect(m, ObjectType::SchedContext)?;
        get(m, self, header::SCHED_NUMBER)
    }

    pub(crate) fn set_number<M: Mem>(self, m: &mut M, number: u64) -> Result<(), Fault> {
        self.expect(m, ObjectType::SchedContext)?;
        put(m, self, header::SCHED_NUMBER, number)
    }

    /// Thread: the core in whose queue of ready threads it is.
    ///
    /// # Errors
    /// `Corrupt` if the object is not a thread or the word is not
    /// what the kernel writes; `NotAnObject`, `NoMemory`.
    pub fn ready_on<M: Mem>(self, m: &M) -> Result<Option<u32>, Fault> {
        let w = m.load(self.thread_word(m, thread::READY)?)?;
        if w == 0 {
            return Ok(None);
        }
        let core = thread::READY_CORE.get(w);
        if thread::READY_CORE
            .set(0, core)
            .and_then(|x| thread::QUEUED.set(x, 1))
            != Some(w)
        {
            return Err(Fault::Corrupt(self.at()));
        }
        small(self, core).map(Some)
    }

    pub(crate) fn set_ready_on<M: Mem>(self, m: &mut M, core: Option<u32>) -> Result<(), Fault> {
        let w = match core {
            None => 0,
            Some(core) => thread::READY_CORE
                .set(0, u64::from(core))
                .and_then(|x| thread::QUEUED.set(x, 1))
                .ok_or(Fault::Corrupt(self.at()))?,
        };
        let at = self.thread_word(m, thread::READY)?;
        m.store(at, w)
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

/// What a thread is blocked in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Waiting {
    /// In a call, in the queue of this endpoint: no receiver has met
    /// it yet.
    Calling(Header),
    /// In a receive, in the queue of the endpoint, held by the Reply
    /// object it brought.
    Receiving(Header, Header),
    /// In a call that was delivered: held by the receiver's Reply
    /// object until the answer.
    Answering(Header),
    /// At a notification with no bits, which names the thread back.
    Notified(Header),
}

impl Header {
    /// Thread: what it is blocked in. `None` for any other kind.
    ///
    /// The Reply object that holds a thread names it, and that end is
    /// read too; the endpoint's queue is the tree's business
    /// (`Kernel::first_waiter` and what takes a thread out).
    ///
    /// # Errors
    /// `Corrupt` if the words say no one thing or the Reply object
    /// does not name this thread; `NotAnObject`, `NoMemory`.
    pub fn wait<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<Waiting>, Fault> {
        let corrupt = Fault::Corrupt(self.at());
        if self.kind(m)? != ObjectType::Thread {
            return Ok(None);
        }
        let w = m.load(self.thread_word(m, thread::WAIT)?)?;
        let held = m.load(self.thread_word(m, thread::REPLY)?)?;
        let state = thread::WAIT_STATE.get(w);
        let at = ADDRESS.get(w);
        if ADDRESS
            .set(0, at)
            .and_then(|x| thread::WAIT_STATE.set(x, state))
            != Some(w)
        {
            return Err(corrupt);
        }
        let ep = |raw: u64| {
            let e = Header::from_link(m, keys, raw)?;
            e.expect(m, ObjectType::Endpoint)?;
            Ok::<Header, Fault>(e)
        };
        let holder = |raw: u64| {
            let r = Header::from_link(m, keys, raw)?;
            r.expect(m, ObjectType::Reply)?;
            if ADDRESS.get(m.load(r.body(m)?.word(reply::HOLDS).ok_or(corrupt)?)?)
                != self.at().raw()
            {
                return Err(corrupt);
            }
            Ok::<Header, Fault>(r)
        };
        let notified = |raw: u64| {
            let n = Header::from_link(m, keys, raw)?;
            n.expect(m, ObjectType::Notification)?;
            if m.load(n.body(m)?.word(notification::HOLDS).ok_or(corrupt)?)? != self.at().raw() {
                return Err(corrupt);
            }
            Ok::<Header, Fault>(n)
        };
        match (state, at, held) {
            (0, 0, 0) => Ok(None),
            (thread::NOTIFIED, n, 0) if n != 0 => Ok(Some(Waiting::Notified(notified(n)?))),
            (thread::CALLING, e, 0) if e != 0 => Ok(Some(Waiting::Calling(ep(e)?))),
            (thread::RECEIVING, e, r) if e != 0 && r != 0 => {
                Ok(Some(Waiting::Receiving(ep(e)?, holder(r)?)))
            }
            (thread::ANSWERING, 0, r) if r != 0 => Ok(Some(Waiting::Answering(holder(r)?))),
            _ => Err(corrupt),
        }
    }

    /// Write the thread's end of what it waits in.
    pub(crate) fn set_wait<M: Mem>(self, m: &mut M, wait: Option<Waiting>) -> Result<(), Fault> {
        let (state, ep, held) = match wait {
            None => (0, None, None),
            Some(Waiting::Calling(e)) => (thread::CALLING, Some(e), None),
            Some(Waiting::Receiving(e, r)) => (thread::RECEIVING, Some(e), Some(r)),
            Some(Waiting::Answering(r)) => (thread::ANSWERING, None, Some(r)),
            Some(Waiting::Notified(n)) => (thread::NOTIFIED, Some(n), None),
        };
        let w = ADDRESS
            .set(0, ep.map_or(0, |e| e.at().raw()))
            .and_then(|w| thread::WAIT_STATE.set(w, state))
            .ok_or(Fault::Corrupt(self.at()))?;
        let at = self.thread_word(m, thread::WAIT)?;
        m.store(at, w)?;
        let at = self.thread_word(m, thread::REPLY)?;
        m.store(at, held.map_or(0, |r| r.at().raw()))
    }

    /// Reply object: the thread it holds, a receiver waiting with it
    /// or a caller to be answered. Both ends are read: the thread
    /// names this object back.
    ///
    /// # Errors
    /// `Corrupt` if the object is not a Reply object or the thread
    /// does not name it; `NotAnObject`, `NoMemory`.
    pub fn held<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<Header>, Fault> {
        let corrupt = Fault::Corrupt(self.at());
        self.expect(m, ObjectType::Reply)?;
        let raw = m.load(self.body(m)?.word(reply::HOLDS).ok_or(corrupt)?)?;
        if raw == 0 {
            return Ok(None);
        }
        let t = Header::from_link(m, keys, raw)?;
        match t.wait(m, keys)? {
            Some(Waiting::Receiving(_, r) | Waiting::Answering(r)) if r == self => Ok(Some(t)),
            _ => Err(corrupt),
        }
    }

    fn reserve_word<M: Mem>(self, m: &M) -> Result<Phys, Fault> {
        match self.kind(m)? {
            ObjectType::Thread => self.thread_word(m, thread::RESERVE),
            ObjectType::SchedContext => self
                .body(m)?
                .word(sched::RESERVE)
                .ok_or(Fault::Corrupt(self.at())),
            _ => Err(Fault::Corrupt(self.at())),
        }
    }

    /// Thread: the SchedContext that is its reserve. SchedContext:
    /// the thread whose reserve it is. Both ends are read: each
    /// names the other.
    ///
    /// # Errors
    /// `Corrupt` if the object is neither or the two ends disagree;
    /// `NotAnObject`, `NoMemory`.
    pub fn reserve<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<Header>, Fault> {
        let corrupt = Fault::Corrupt(self.at());
        let raw = m.load(self.reserve_word(m)?)?;
        if raw == 0 {
            return Ok(None);
        }
        let other = Header::from_link(m, keys, raw)?;
        let pair = match (self.kind(m)?, other.kind(m)?) {
            // The other of a pair (`Header::second`), and no reserve.
            (ObjectType::SchedContext, ObjectType::SchedContext) => return Ok(None),
            (ObjectType::Thread, ObjectType::SchedContext)
            | (ObjectType::SchedContext, ObjectType::Thread) => true,
            _ => false,
        };
        if !pair || m.load(other.reserve_word(m)?)? != self.at().raw() {
            return Err(corrupt);
        }
        Ok(Some(other))
    }

    pub(crate) fn set_reserve<M: Mem>(self, m: &mut M, other: Option<Header>) -> Result<(), Fault> {
        let at = self.reserve_word(m)?;
        m.store(at, other.map_or(0, |o| o.at().raw()))
    }

    /// SchedContext: the other of the pair it is in (kernel spec
    /// §8.4). Both ends are read: each names the other. The word is
    /// that of the thread whose reserve it is, which one in a pair is
    /// not.
    ///
    /// # Errors
    /// `Corrupt` if the object is no SchedContext or the two ends
    /// disagree; `NotAnObject`, `NoMemory`.
    pub fn second<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<Header>, Fault> {
        self.expect(m, ObjectType::SchedContext)?;
        let raw = m.load(self.reserve_word(m)?)?;
        if raw == 0 {
            return Ok(None);
        }
        let other = Header::from_link(m, keys, raw)?;
        if other.kind(m)? != ObjectType::SchedContext {
            return Ok(None);
        }
        if other == self || m.load(other.reserve_word(m)?)? != self.at().raw() {
            return Err(Fault::Corrupt(self.at()));
        }
        Ok(Some(other))
    }

    /// Reply: its count of meetings (`answered` false) or of
    /// answers.
    ///
    /// # Errors
    /// `Corrupt` for a header that is no Reply object's.
    pub fn counted<M: Mem>(self, m: &M, answered: bool) -> Result<u64, Fault> {
        m.load(self.count_word(m, answered)?)
    }

    /// Reply: one more meeting, or one more answer.
    pub(crate) fn count_one<M: Mem>(self, m: &mut M, answered: bool) -> Result<(), Fault> {
        let at = self.count_word(m, answered)?;
        let n = m.load(at)?;
        m.store(at, n.checked_add(1).ok_or(Fault::Corrupt(self.at()))?)
    }

    fn count_word<M: Mem>(self, m: &M, answered: bool) -> Result<Phys, Fault> {
        self.expect(m, ObjectType::Reply)?;
        let n = if answered {
            reply::ANSWERED
        } else {
            reply::MET
        };
        self.body(m)?.word(n).ok_or(Fault::Corrupt(self.at()))
    }

    fn lend_word<M: Mem>(self, m: &M, outer: bool) -> Result<Phys, Fault> {
        let n = match (self.kind(m)?, outer) {
            (ObjectType::SchedContext, false) => sched::LENT,
            (ObjectType::SchedContext, true) => sched::DEPTH,
            (ObjectType::Reply, false) => reply::LENT,
            (ObjectType::Reply, true) => reply::OUTER,
            _ => return Err(Fault::Corrupt(self.at())),
        };
        self.body(m)?.word(n).ok_or(Fault::Corrupt(self.at()))
    }

    /// SchedContext: the Reply object through which it reached the
    /// thread that has it. Reply: the SchedContext lent through it.
    /// The other end is read too: a Reply object the SchedContext
    /// names must name it back, and a SchedContext a Reply object
    /// names must be one.
    ///
    /// # Errors
    /// `Corrupt` if the object is neither or the other end does not
    /// fit; `NotAnObject`, `NoMemory`.
    pub fn lent<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<Header>, Fault> {
        let corrupt = Fault::Corrupt(self.at());
        let raw = m.load(self.lend_word(m, false)?)?;
        if raw == 0 {
            return Ok(None);
        }
        let other = Header::from_link(m, keys, raw)?;
        let fits = match (self.kind(m)?, other.kind(m)?) {
            (ObjectType::SchedContext, ObjectType::Reply) => {
                m.load(other.lend_word(m, false)?)? == self.at().raw()
            }
            (ObjectType::Reply, ObjectType::SchedContext) => true,
            _ => false,
        };
        if !fits {
            return Err(corrupt);
        }
        Ok(Some(other))
    }

    pub(crate) fn set_lent<M: Mem>(self, m: &mut M, other: Option<Header>) -> Result<(), Fault> {
        let at = self.lend_word(m, false)?;
        m.store(at, other.map_or(0, |o| o.at().raw()))
    }

    /// Reply: the Reply object its SchedContext named before it.
    ///
    /// # Errors
    /// `Corrupt` if this is no Reply object or that is none;
    /// `NotAnObject`, `NoMemory`.
    pub fn lent_outer<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<Header>, Fault> {
        self.expect(m, ObjectType::Reply)?;
        let raw = m.load(self.lend_word(m, true)?)?;
        if raw == 0 {
            return Ok(None);
        }
        let other = Header::from_link(m, keys, raw)?;
        other.expect(m, ObjectType::Reply)?;
        Ok(Some(other))
    }

    pub(crate) fn set_lent_outer<M: Mem>(
        self,
        m: &mut M,
        other: Option<Header>,
    ) -> Result<(), Fault> {
        self.expect(m, ObjectType::Reply)?;
        let at = self.lend_word(m, true)?;
        m.store(at, other.map_or(0, |o| o.at().raw()))
    }

    /// SchedContext: through how many Reply objects it is lent.
    ///
    /// # Errors
    /// `Corrupt` if the object is not a SchedContext; `NotAnObject`,
    /// `NoMemory`.
    pub fn lent_depth<M: Mem>(self, m: &M) -> Result<u64, Fault> {
        self.expect(m, ObjectType::SchedContext)?;
        Ok(sched::THROUGH.get(m.load(self.lend_word(m, true)?)?))
    }

    pub(crate) fn set_lent_depth<M: Mem>(self, m: &mut M, depth: u64) -> Result<(), Fault> {
        self.expect(m, ObjectType::SchedContext)?;
        let at = self.lend_word(m, true)?;
        let word = sched::THROUGH.set(m.load(at)?, depth);
        m.store(at, word.ok_or(Fault::Corrupt(self.at()))?)
    }

    /// Write the Reply object's end.
    /// Reply: the thread that took the caller it holds, by address
    /// and birth stamp. A link that may dangle.
    ///
    /// # Errors
    /// `Corrupt` for a header that is no Reply object's.
    pub fn taker<M: Mem>(self, m: &M) -> Result<Option<(u64, u64)>, Fault> {
        self.expect(m, ObjectType::Reply)?;
        let corrupt = Fault::Corrupt(self.at());
        let body = self.body(m)?;
        let at = m.load(body.word(reply::TAKER).ok_or(corrupt)?)?;
        let born = m.load(body.word(reply::TAKER_BORN).ok_or(corrupt)?)?;
        Ok((at != 0).then_some((at, born)))
    }

    pub(crate) fn set_taker<M: Mem>(
        self,
        m: &mut M,
        thread: Option<(u64, u64)>,
    ) -> Result<(), Fault> {
        self.expect(m, ObjectType::Reply)?;
        let corrupt = Fault::Corrupt(self.at());
        let body = self.body(m)?;
        let (at, born) = thread.unwrap_or((0, 0));
        m.store(body.word(reply::TAKER).ok_or(corrupt)?, at)?;
        m.store(body.word(reply::TAKER_BORN).ok_or(corrupt)?, born)
    }

    pub(crate) fn set_held<M: Mem>(self, m: &mut M, thread: Option<Header>) -> Result<(), Fault> {
        self.expect(m, ObjectType::Reply)?;
        let at = self
            .body(m)?
            .word(reply::HOLDS)
            .ok_or(Fault::Corrupt(self.at()))?;
        m.store(at, thread.map_or(0, |t| t.at().raw()))
    }

    fn notification_word<M: Mem>(self, m: &M, n: u64) -> Result<Phys, Fault> {
        self.body_of(m, ObjectType::Notification)?
            .word(n)
            .ok_or(Fault::Corrupt(self.at()))
    }

    /// Notification: the bits signalled and not yet taken.
    ///
    /// # Errors
    /// `Corrupt` if the object is not a notification; `NotAnObject`,
    /// `NoMemory`.
    pub fn signalled<M: Mem>(self, m: &M) -> Result<u64, Fault> {
        m.load(self.notification_word(m, notification::SIGNALLED)?)
    }

    pub(crate) fn set_signalled<M: Mem>(self, m: &mut M, bits: u64) -> Result<(), Fault> {
        let at = self.notification_word(m, notification::SIGNALLED)?;
        m.store(at, bits)
    }

    /// Notification: the one thread waiting there. Both ends are read:
    /// the thread names this object back.
    ///
    /// # Errors
    /// `Corrupt` if the object is not a notification or the thread
    /// does not name it; `NotAnObject`, `NoMemory`.
    pub fn waiter<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<Header>, Fault> {
        let raw = m.load(self.notification_word(m, notification::HOLDS)?)?;
        if raw == 0 {
            return Ok(None);
        }
        let t = Header::from_link(m, keys, raw)?;
        match t.wait(m, keys)? {
            Some(Waiting::Notified(n)) if n == self => Ok(Some(t)),
            Some(Waiting::Receiving(..)) if t.listens(m, keys)? == Some(self) => Ok(Some(t)),
            _ => Err(Fault::Corrupt(self.at())),
        }
    }

    /// Thread: the notification it listens to while it waits to
    /// receive (kernel spec §6.3a). Both ends are read: the
    /// notification names the thread as its waiter.
    ///
    /// # Errors
    /// `Corrupt` if what is named is no notification or does not name
    /// the thread back; `NotAnObject`, `NoMemory`.
    pub fn listens<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<Header>, Fault> {
        let raw = m.load(self.thread_word(m, thread::LISTENS)?)?;
        if raw == 0 {
            return Ok(None);
        }
        let n = Header::from_link(m, keys, raw)?;
        if m.load(n.notification_word(m, notification::HOLDS)?)? != self.at().raw() {
            return Err(Fault::Corrupt(self.at()));
        }
        Ok(Some(n))
    }

    /// Write the thread's end of that.
    pub(crate) fn set_listens<M: Mem>(self, m: &mut M, to: Option<Header>) -> Result<(), Fault> {
        let at = self.thread_word(m, thread::LISTENS)?;
        m.store(at, to.map_or(0, |n| n.at().raw()))
    }

    /// Write the notification's end.
    pub(crate) fn set_waiter<M: Mem>(self, m: &mut M, thread: Option<Header>) -> Result<(), Fault> {
        let at = self.notification_word(m, notification::HOLDS)?;
        m.store(at, thread.map_or(0, |t| t.at().raw()))
    }

    pub(crate) fn endpoint_word<M: Mem>(self, m: &M, n: u64) -> Result<Phys, Fault> {
        self.body_of(m, ObjectType::Endpoint)?
            .word(n)
            .ok_or(Fault::Corrupt(self.at()))
    }

    /// Endpoint: the thread to be served first and the root of the
    /// tree of those that wait, and whether
    /// the threads waiting are receivers; `None` when none waits.
    ///
    /// # Errors
    /// `Corrupt` if the object is not an endpoint or the two words do
    /// not agree; `NotAnObject`, `NoMemory`.
    pub fn queue<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<(Header, Header, bool)>, Fault> {
        let corrupt = Fault::Corrupt(self.at());
        let head = m.load(self.endpoint_word(m, endpoint::HEAD)?)?;
        let root = m.load(self.endpoint_word(m, endpoint::ROOT)?)?;
        if head == 0 && root == 0 {
            return Ok(None);
        }
        let first = ADDRESS.get(head);
        let receivers = endpoint::RECEIVERS.get(head);
        if first == 0
            || root == 0
            || ADDRESS
                .set(0, first)
                .and_then(|w| endpoint::RECEIVERS.set(w, receivers))
                != Some(head)
        {
            return Err(corrupt);
        }
        let first = Header::from_link(m, keys, first)?;
        let root = Header::from_link(m, keys, root)?;
        first.expect(m, ObjectType::Thread)?;
        root.expect(m, ObjectType::Thread)?;
        Ok(Some((first, root, receivers != 0)))
    }

    /// Write which thread is to be served first, and whether the
    /// threads that wait are receivers.
    pub(crate) fn set_first<M: Mem>(
        self,
        m: &mut M,
        first: Option<(Header, bool)>,
    ) -> Result<(), Fault> {
        let head = match first {
            None => 0,
            Some((first, receivers)) => ADDRESS
                .set(0, first.at().raw())
                .and_then(|w| endpoint::RECEIVERS.set(w, u64::from(receivers)))
                .ok_or(Fault::Corrupt(self.at()))?,
        };
        let at = self.endpoint_word(m, endpoint::HEAD)?;
        m.store(at, head)
    }

    /// Thread: the thread before it (`after` false) or after it in the
    /// queue of ready threads it is in; in an endpoint's queue the one
    /// to its left or to its right. Whoever follows the link checks
    /// the other end.
    ///
    /// # Errors
    /// `Corrupt` if the object is not a thread or the link leads to
    /// something else; `NotAnObject`, `NoMemory`.
    pub fn queued_beside<M: Mem>(
        self,
        m: &M,
        keys: Keys,
        after: bool,
    ) -> Result<Option<Header>, Fault> {
        let n = if after {
            thread::QUEUE_NEXT
        } else {
            thread::QUEUE_PREV
        };
        let raw = m.load(self.thread_word(m, n)?)?;
        if raw == 0 {
            return Ok(None);
        }
        let t = Header::from_link(m, keys, raw)?;
        t.expect(m, ObjectType::Thread)?;
        Ok(Some(t))
    }

    pub(crate) fn set_queued_beside<M: Mem>(
        self,
        m: &mut M,
        after: bool,
        other: Option<Header>,
    ) -> Result<(), Fault> {
        let n = if after {
            thread::QUEUE_NEXT
        } else {
            thread::QUEUE_PREV
        };
        let at = self.thread_word(m, n)?;
        m.store(at, other.map_or(0, |t| t.at().raw()))
    }

    /// Thread: how its last wait ended. `None` while it waits and
    /// before its first wait; the badge of a message received, 0 for
    /// an answer; or why the wait was ended for it.
    ///
    /// # Errors
    /// `Corrupt` if the object is not a thread or the words say no
    /// such thing; `NoMemory`.
    pub fn answer<M: Mem>(self, m: &M) -> Result<Option<Result<u64, Error>>, Fault> {
        let corrupt = Fault::Corrupt(self.at());
        let w = m.load(self.thread_word(m, thread::ANSWER)?)?;
        let badge = m.load(self.thread_word(m, thread::ANSWER_BADGE)?)?;
        let code = thread::ANSWER_CODE.get(w);
        match thread::ANSWER_STATE.get(w) {
            0 if w == 0 && badge == 0 => Ok(None),
            thread::ANSWER_OK if code == 0 => Ok(Some(Ok(badge))),
            thread::ANSWER_ERROR if badge == 0 => u16::try_from(code)
                .ok()
                .and_then(Error::from_raw)
                .map(|e| Some(Err(e)))
                .ok_or(corrupt),
            _ => Err(corrupt),
        }
    }

    /// Thread: how the answer of its last `ReplyRecv` went, where it
    /// has yet to be told: `Whole` is nothing to tell. The hardware
    /// layer says it with the answer it delivers
    /// ([`Answered::marks`]).
    ///
    /// # Errors
    /// `Corrupt` if the object is not a thread or says none of them;
    /// `NoMemory`.
    pub fn untold<M: Mem>(self, m: &M) -> Result<Answered, Fault> {
        let word = m.load(self.thread_word(m, thread::FAULTS)?)?;
        match thread::UNTOLD.get(word) {
            0 => Ok(Answered::Whole),
            1 => Ok(Answered::WithoutCapabilities),
            2 => Ok(Answered::Nobody),
            _ => Err(Fault::Corrupt(self.at())),
        }
    }

    pub(crate) fn set_untold<M: Mem>(self, m: &mut M, answered: Answered) -> Result<(), Fault> {
        let at = self.thread_word(m, thread::FAULTS)?;
        let said = match answered {
            Answered::Whole => 0,
            Answered::WithoutCapabilities => 1,
            Answered::Nobody => 2,
        };
        let word = thread::UNTOLD
            .set(m.load(at)?, said)
            .ok_or(Fault::Corrupt(self.at()))?;
        m.store(at, word)
    }

    /// Thread: the message it carries, if it has one: the header and
    /// the words that travel in registers. Of a thread a message or
    /// an answer was delivered to it is what goes to its registers
    /// with the answer.
    ///
    /// # Errors
    /// `Corrupt` if the object is not a thread; `NoMemory`.
    pub fn message<M: Mem>(self, m: &M) -> Result<Option<Message>, Fault> {
        let info = m.load(self.thread_word(m, thread::MESSAGE_INFO)?)?;
        if thread::MESSAGE_THERE.get(info) == 0 {
            return Ok(None);
        }
        let mut words = [0; MESSAGE_WORDS];
        for (n, word) in (0u64..).zip(words.iter_mut()) {
            let at = thread::MESSAGE
                .checked_add(n)
                .ok_or(Fault::Corrupt(self.at()))?;
            *word = m.load(self.thread_word(m, at)?)?;
        }
        Ok(Some(Message {
            info: thread::MESSAGE_THERE
                .set(info, 0)
                .ok_or(Fault::Corrupt(self.at()))?,
            words,
        }))
    }

    pub(crate) fn set_message<M: Mem>(
        self,
        m: &mut M,
        message: Option<Message>,
    ) -> Result<(), Fault> {
        let corrupt = Fault::Corrupt(self.at());
        let message = message.map(|g| (thread::MESSAGE_THERE.set(g.info, 1), g.words));
        let (info, words) = match message {
            Some((info, words)) => (info.ok_or(corrupt)?, words),
            None => (0, [0; MESSAGE_WORDS]),
        };
        m.store(self.thread_word(m, thread::MESSAGE_INFO)?, info)?;
        for (n, word) in (0u64..).zip(words) {
            let at = thread::MESSAGE.checked_add(n).ok_or(corrupt)?;
            m.store(self.thread_word(m, at)?, word)?;
        }
        Ok(())
    }

    pub(crate) fn set_answer<M: Mem>(
        self,
        m: &mut M,
        answer: Option<Result<u64, Error>>,
    ) -> Result<(), Fault> {
        let (w, badge) = match answer {
            None => (Some(0), 0),
            Some(Ok(badge)) => (thread::ANSWER_STATE.set(0, thread::ANSWER_OK), badge),
            Some(Err(e)) => (
                thread::ANSWER_STATE
                    .set(0, thread::ANSWER_ERROR)
                    .and_then(|w| thread::ANSWER_CODE.set(w, u64::from(e.raw()))),
                0,
            ),
        };
        let at = self.thread_word(m, thread::ANSWER)?;
        m.store(at, w.ok_or(Fault::Corrupt(self.at()))?)?;
        let at = self.thread_word(m, thread::ANSWER_BADGE)?;
        m.store(at, badge)
    }
}

/// The page of trap stubs an address space registered (kernel spec
/// §5.2).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TrapPage {
    /// The address of the page in the address space.
    pub address: u64,
    /// The header of the frame that is the page: for the life of the
    /// address space nothing else is mapped at the address.
    pub frame: u64,
    /// That frame's birth stamp.
    pub frame_born: u64,
    /// Where in the page a trap from elsewhere goes on, if the address
    /// space asked for that; otherwise such a trap is a fault.
    pub dispatch: Option<u16>,
}

/// What an interrupt handler is bound to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Irq {
    /// The group of devices.
    pub group: u16,
    /// The first entry of the group's interrupt table.
    pub index: u8,
    /// How many entries: a power of two.
    pub count: u8,
    /// The core its interrupts arrive on.
    pub core: u8,
    /// Which of that core's vectors for handlers they arrive at.
    pub vector: u8,
}

impl Irq {
    /// Whether it is for what the IOMMU refuses the group, and so for
    /// no entry of its table and no vector (kernel spec §7.5).
    #[must_use]
    pub fn of_refusals(&self) -> bool {
        self.index == crate::irq::REFUSED
    }

    /// Whether it is for one of the group's lines: no entry of its
    /// table, and nothing the IOMMU remembers.
    #[must_use]
    pub fn of_line(&self) -> bool {
        self.index >= crate::irq::FIRST_LINE
    }

    /// The word a handler's header and a record's entry keep it in.
    pub(crate) fn word(&self) -> Option<u64> {
        header::IRQ_BOUND
            .set(0, 1)
            .and_then(|w| header::IRQ_GROUP.set(w, u64::from(self.group)))
            .and_then(|w| header::IRQ_INDEX.set(w, u64::from(self.index)))
            .and_then(|w| header::IRQ_COUNT.set(w, u64::from(self.count)))
            .and_then(|w| header::IRQ_CORE.set(w, u64::from(self.core)))
            .and_then(|w| header::IRQ_VECTOR.set(w, u64::from(self.vector)))
    }

    /// What the word says: `None` for 0, which is "bound to nothing".
    ///
    /// # Errors
    /// The word is none this code wrote.
    pub(crate) fn of_word(w: u64) -> Result<Option<Irq>, ()> {
        if w == 0 {
            return Ok(None);
        }
        let irq = Irq {
            group: u16::try_from(header::IRQ_GROUP.get(w)).map_err(|_| ())?,
            index: u8::try_from(header::IRQ_INDEX.get(w)).map_err(|_| ())?,
            count: u8::try_from(header::IRQ_COUNT.get(w)).map_err(|_| ())?,
            core: u8::try_from(header::IRQ_CORE.get(w)).map_err(|_| ())?,
            vector: u8::try_from(header::IRQ_VECTOR.get(w)).map_err(|_| ())?,
        };
        if irq.word() == Some(w) {
            Ok(Some(irq))
        } else {
            Err(())
        }
    }

    /// Whether the two have an entry of one group's table in common.
    pub(crate) fn meets(&self, other: &Irq) -> bool {
        let end = |i: &Irq| u16::from(i.index).saturating_add(u16::from(i.count));
        self.group == other.group
            && u16::from(self.index) < end(other)
            && u16::from(other.index) < end(self)
    }
}

/// An interrupt handler's arrivals: whether one is unacknowledged,
/// how many more came since, and whether its entries are switched off
/// for that.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct IrqState {
    /// An arrival signalled and `Ack` has not been called since.
    pub pending: bool,
    /// How many more arrived since.
    pub arrivals: u8,
    /// The entries are switched off until `Ack`.
    pub stormed: bool,
}

impl Header {
    /// Interrupt handler: what it is bound to. `None` for one that is
    /// bound to nothing, and for any other kind.
    ///
    /// # Errors
    /// `Corrupt` if the word is none the kernel wrote; `NoMemory`.
    pub fn irq<M: Mem>(self, m: &M) -> Result<Option<Irq>, Fault> {
        if self.kind(m)? != ObjectType::IrqHandler {
            return Ok(None);
        }
        Irq::of_word(get(m, self, header::IRQ)?).map_err(|()| Fault::Corrupt(self.at()))
    }

    pub(crate) fn set_irq<M: Mem>(self, m: &mut M, irq: Option<Irq>) -> Result<(), Fault> {
        self.expect(m, ObjectType::IrqHandler)?;
        let w = match irq {
            Some(irq) => irq.word().ok_or(Fault::Corrupt(self.at()))?,
            None => 0,
        };
        put(m, self, header::IRQ, w)
    }

    /// Interrupt handler: its arrivals. Nothing for any other kind.
    ///
    /// # Errors
    /// `Corrupt` if the word is none the kernel wrote; `NoMemory`.
    pub fn irq_state<M: Mem>(self, m: &M) -> Result<IrqState, Fault> {
        if self.kind(m)? != ObjectType::IrqHandler {
            return Ok(IrqState::default());
        }
        let w = get(m, self, header::IRQ_STATE)?;
        let state = IrqState {
            pending: header::IRQ_PENDING.get(w) != 0,
            arrivals: u8::try_from(header::IRQ_ARRIVALS.get(w))
                .map_err(|_| Fault::Corrupt(self.at()))?,
            stormed: header::IRQ_STORMED.get(w) != 0,
        };
        if Self::irq_state_word(state) != Some(w) {
            return Err(Fault::Corrupt(self.at()));
        }
        Ok(state)
    }

    /// Handler: the counts the kernel has spent on its interrupts.
    ///
    /// # Errors
    /// `Corrupt` if the object is not a handler; `NoMemory`.
    pub fn irq_spent<M: Mem>(self, m: &M) -> Result<u64, Fault> {
        self.expect(m, ObjectType::IrqHandler)?;
        m.load(
            self.body(m)?
                .word(crate::layout::handler::SPENT)
                .ok_or(Fault::Corrupt(self.at()))?,
        )
    }

    pub(crate) fn add_irq_spent<M: Mem>(self, m: &mut M, counts: u64) -> Result<(), Fault> {
        let spent = self.irq_spent(m)?.wrapping_add(counts);
        let at = self
            .body(m)?
            .word(crate::layout::handler::SPENT)
            .ok_or(Fault::Corrupt(self.at()))?;
        m.store(at, spent)
    }

    fn irq_state_word(state: IrqState) -> Option<u64> {
        header::IRQ_PENDING
            .set(0, u64::from(state.pending))
            .and_then(|w| header::IRQ_STORMED.set(w, u64::from(state.stormed)))
            .and_then(|w| header::IRQ_ARRIVALS.set(w, u64::from(state.arrivals)))
    }

    pub(crate) fn set_irq_state<M: Mem>(self, m: &mut M, state: IrqState) -> Result<(), Fault> {
        self.expect(m, ObjectType::IrqHandler)?;
        let w = Self::irq_state_word(state).ok_or(Fault::Corrupt(self.at()))?;
        put(m, self, header::IRQ_STATE, w)
    }
}

impl TrapPage {
    /// The bytes of the page.
    pub const BYTES: u64 = 1 << space::PAGE.lo();

    /// The first word as it is kept. `None` for an address that is not
    /// a page's or not a user's, or an offset beyond the page.
    fn word(&self) -> Option<u64> {
        let page = self.address.checked_shr(space::PAGE.lo())?;
        if page.checked_shl(space::PAGE.lo()) != Some(self.address) {
            return None;
        }
        let w = space::SET.set(0, 1)?;
        let w = space::PAGE.set(w, page)?;
        match self.dispatch {
            None => Some(w),
            Some(offset) => {
                let w = space::DISPATCH.set(w, 1)?;
                space::OFFSET.set(w, u64::from(offset))
            }
        }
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
