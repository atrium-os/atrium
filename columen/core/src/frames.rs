//! Frames and how they are mapped (kernel spec §3.6; the model's
//! `frames.rs`, with the addresses the model leaves out).
//!
//! A mapping is made through a frame capability and recorded in it,
//! one per capability: the table that holds the entries, by header and
//! birth stamp, the index of the first one, the access. It goes when
//! the capability goes, by looking at that table and nowhere else.
//!
//! A frame is mapped whole, where an entry is its size: a frame of one
//! large page is one entry one level above the last, and a smaller
//! frame of `2^b` bytes is `2^(b-12)` entries of one table of the last
//! level, at an address that is a multiple of its size. The level is
//! taken from the frame, never from the caller, so a small frame cannot
//! become a large translation (review finding C37-2).
//!
//! The frame counts what can write it and what can run it. A writable
//! mapping is refused while it is executable anywhere, and a sealed
//! frame is never mapped writable again.
//!
//! An executable mapping needs a ticket for the frame or a grant bound
//! to the address space (`grants.rs`), and each of those runs one
//! mapping: the two slots name each other, and when either capability
//! goes the mapping goes in the same step (review finding C7-1).

use crate::handle::{GrantFor, Header, MapRecord, SlotAt};
use crate::kernel::{has, Kernel, SlotName, Stop, PAGE_BITS};
use crate::mem::{Fault, Mem, Order, Phys, Whose};
use crate::object::TrapPage;
use crate::pte;
use columen_abi::{Access, Error, ObjectType, Rights, MAX_FRAME_BITS, MAX_TABLE_LEVELS};

/// Where a frame of `2^bits` bytes goes: the level of its entries and
/// how many there are.
pub(crate) fn shape(bits: u8) -> Option<(u8, u64)> {
    if bits == MAX_FRAME_BITS {
        return Some((pte::LARGE_LEVEL, 1));
    }
    let pages = 1u64.checked_shl(u32::from(bits.checked_sub(PAGE_BITS)?))?;
    (bits < MAX_FRAME_BITS).then_some((MAX_TABLE_LEVELS, pages))
}

impl<M: Mem> Kernel<M> {
    /// Map the frame named by the capability in `frame` at `vaddr` in
    /// the address space named by the capability in `space`. The table
    /// the entries go into must be there: `map` installs none.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`; `NoRights` without the
    /// read right on the frame (and the write right, for a writable
    /// mapping) or the write right on the space, and for an executable
    /// mapping without a ticket for this frame or a grant bound to
    /// this space (which also needs the frame sealed or the write right
    /// on it); `AlreadyMapped` if the capability records a mapping, if
    /// an entry is taken, if a large page covers the address, or if
    /// the ticket or grant already runs a mapping; `NotConfigured`
    /// where a table is missing; `BadArgument` for an address that is
    /// not the user's, not a multiple of the frame's size or below
    /// 64 KiB, and for an executable mapping in a DMA domain; `Sealed`; `MappingConflict`;
    /// `Busy` while a record that some core has yet to answer names a
    /// removed mapping of the frame that would have been in the way, or
    /// says that a table was taken from where a large frame is to go;
    /// in a DMA domain, that anything was taken from there.
    pub fn map(
        &mut self,
        frame: SlotName,
        space: SlotName,
        vaddr: u64,
        access: Access,
        grant: Option<SlotName>,
    ) -> Result<(), Stop> {
        let fs = self.validate(frame)?;
        let fcap = self
            .cap(fs)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        // A mapping that was removed counts until every core has
        // forgotten it (kernel spec §5.5 rule 4).
        let in_the_way = match access {
            Access::Read => false,
            Access::Write => fcap.kind == ObjectType::Frame && self.lingers(&fcap, Access::Exec)?,
            Access::Exec => fcap.kind == ObjectType::Frame && self.lingers(&fcap, Access::Write)?,
        };
        if in_the_way {
            return Err(Error::Busy.into());
        }
        let ss = self.validate(space)?;
        let scap = self
            .cap(ss)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        let dma = match scap.kind {
            ObjectType::AddressSpace => false,
            ObjectType::DmaDomain => true,
            _ => return Err(Error::WrongKind.into()),
        };
        if fcap.kind != ObjectType::Frame {
            return Err(Error::WrongKind.into());
        }
        // A ticket or grant vouches for an executable mapping and
        // goes with no other: one given beside another access is a
        // call that says two things.
        if grant.is_some() && access != Access::Exec {
            return Err(Error::BadArgument.into());
        }
        // A page the kernel publishes is read by programs and by
        // nothing else: not written, not run, not a device's to
        // reach, whatever rights the capability has (review finding
        // C-T-10).
        if fcap.object.is_published(&self.mem)? && (dma || access != Access::Read) {
            return Err(Error::WrongKind.into());
        }
        let needed = match access {
            Access::Write => Rights::READ.union(Rights::WRITE),
            Access::Read | Access::Exec => Rights::READ,
        };
        if !has(fcap.rights, needed) || !has(scap.rights, Rights::WRITE) {
            return Err(Error::NoRights.into());
        }
        if fs.mapping(&self.mem)?.is_some() {
            return Err(Error::AlreadyMapped.into());
        }
        let s = scap.object;
        let top = s.top(&self.mem, self.keys)?.ok_or(Error::NotConfigured)?;
        let corrupt = Fault::Corrupt(fcap.object.at());
        // A frame of device memory has no header: its size and where
        // it is come from the capability, and nothing is counted on
        // it, since it is never sealed, run or reached by a device.
        let (f, bits, body) = match fcap.device {
            None => {
                let f = fcap.object;
                (Some(f), f.bits(&self.mem)?, f.body(&self.mem)?.raw())
            }
            Some(place) => (
                None,
                place.bits,
                fcap.object
                    .body(&self.mem)?
                    .raw()
                    .checked_add(place.offset)
                    .ok_or(corrupt)?,
            ),
        };
        let (level, pages) = shape(bits).ok_or(corrupt)?;
        // The address: one this kind of space has, a multiple of the
        // frame's size, and not where nothing is mapped (the first
        // 64 KiB of an address space, the ranges an IOMMU does not
        // translate).
        let size = 1u64.checked_shl(u32::from(bits)).ok_or(corrupt)?;
        let format = pte::Format::of(dma);
        if !format.starts_entry::<M::Arch>(vaddr, MAX_TABLE_LEVELS)
            || vaddr & size.wrapping_sub(1) != 0
            || !format.may_hold(vaddr, size)
        {
            return Err(Error::BadArgument.into());
        }
        let table = self.walk(top, vaddr, level)?;
        let index = pte::index(vaddr, level).ok_or(corrupt)?;
        for k in 0..pages {
            let i = index.checked_add(k).ok_or(corrupt)?;
            if table.entry(&self.mem, i)? != 0 {
                return Err(Error::AlreadyMapped.into());
            }
        }
        // The page of trap stubs keeps its address: nothing else is
        // ever mapped over any part of it, and the page itself only to
        // be run. An overlap of ranges, so that a larger frame around
        // the page is refused too (kernel spec §3.6, review finding
        // C-TP-1). The kernel then judges a trap by its address alone.
        if let Some(t) = s.trap_page(&self.mem)? {
            let end = vaddr.checked_add(size).ok_or(corrupt)?;
            let page_end = t.address.checked_add(TrapPage::BYTES).ok_or(corrupt)?;
            if vaddr < page_end && t.address < end {
                let the_page = match f {
                    Some(f) => f.at().raw() == t.frame && f.born(&self.mem)? == t.frame_born,
                    None => false,
                };
                if !the_page || access != Access::Exec {
                    return Err(Error::MappingConflict.into());
                }
            }
        }
        let device = f.is_none();
        // One device does not reach another's registers.
        if dma && device {
            return Err(Error::WrongKind.into());
        }
        let sealed = match f {
            Some(f) => f.is_sealed(&self.mem)?,
            None => false,
        };
        let space_born = s.born(&self.mem)?;
        let mut through = None;
        match access {
            Access::Read => {}
            Access::Write => {
                if sealed {
                    return Err(Error::Sealed.into());
                }
                if let Some(f) = f {
                    if f.executors(&self.mem)? != 0 {
                        return Err(Error::MappingConflict.into());
                    }
                }
            }
            Access::Exec => {
                // Nor is a device's memory run, or anything run by a
                // device.
                if dma {
                    return Err(Error::BadArgument.into());
                }
                let Some(f) = f else {
                    return Err(Error::WrongKind.into());
                };
                let gs = self.validate(grant.ok_or(Error::NoRights)?)?;
                let gcap = self
                    .cap(gs)?
                    .filter(|c| !c.zombie)
                    .ok_or(Error::EmptySlot)?;
                if gcap.kind != ObjectType::ExecGrant {
                    return Err(Error::WrongKind.into());
                }
                // Two ways. A ticket for this very frame, which is
                // sealed and was vouched for. Or a grant bound to this
                // address space: generated code, which the caller must
                // itself be able to write unless it is sealed, so that
                // a reader cannot keep the frame's writer out by
                // running it (review finding C5-2). The unbound grant
                // allows nothing by itself.
                let allowed = match gs.grant(&self.mem)? {
                    Some(GrantFor::Frame { at, born }) => {
                        at == f.at().raw() && born == f.born(&self.mem)?
                    }
                    Some(GrantFor::Space { at, born }) => {
                        at == s.at().raw()
                            && born == space_born
                            && (sealed || has(fcap.rights, Rights::WRITE))
                    }
                    None => false,
                };
                if !allowed || !has(gcap.rights, Rights::READ) {
                    return Err(Error::NoRights.into());
                }
                if f.cpu_writers(&self.mem)? != 0 || f.dma_writers(&self.mem)? != 0 {
                    return Err(Error::MappingConflict.into());
                }
                // One executable mapping per ticket or bound grant, so
                // that taking it away takes the mapping away in one
                // step.
                if gs.peer(&self.mem, self.keys)?.is_some() {
                    return Err(Error::AlreadyMapped.into());
                }
                through = Some(gs);
            }
        }
        let write = access == Access::Write;
        let exec = access == Access::Exec;
        let counts = match f {
            None => None,
            Some(f) => {
                let writers = if dma {
                    f.dma_writers(&self.mem)?
                } else {
                    f.cpu_writers(&self.mem)?
                };
                let writers = writers
                    .checked_add(u32::from(write))
                    .ok_or(Error::NoMemory)?;
                let executors = f
                    .executors(&self.mem)?
                    .checked_add(u32::from(exec))
                    .ok_or(Error::NoMemory)?;
                Some((f, writers, executors))
            }
        };
        let entries = table
            .entries(&self.mem)?
            .checked_add(1)
            .ok_or(Fault::Corrupt(table.at()))?;
        let record = MapRecord {
            table: table.at().raw(),
            table_born: table.born(&self.mem)?,
            index,
            access,
            space: s.at().raw(),
            space_born,
            dma,
            uncached: device,
        };

        // What was here is forgotten first, where that matters.
        if self.place_waits(s, dma, false, (vaddr, bits))? {
            return Err(Error::Busy.into());
        }

        // Commit. Nothing below is refused.
        if let Some((f, writers, executors)) = counts {
            if dma {
                f.set_dma_writers(&mut self.mem, writers)?;
            } else {
                f.set_cpu_writers(&mut self.mem, writers)?;
            }
            f.set_executors(&mut self.mem, executors)?;
        }
        if let Some(gs) = through {
            gs.set_peer(&mut self.mem, Some(fs))?;
            fs.set_peer(&mut self.mem, Some(gs))?;
        }
        fs.set_mapping(&mut self.mem, Some(record))?;
        table.set_entries(&mut self.mem, entries)?;
        let at = table.entry_place(&self.mem, index)?;
        if exec {
            // Each time, not once: a frame that is not sealed may
            // have been written again since it was run last.
            let from = Phys::new(body).ok_or(corrupt)?;
            self.mem.order(Order::Code {
                at: from,
                bytes: size,
            });
        }
        self.mem.order(Order::BeforeEntries);
        for k in 0..pages {
            let i = index.checked_add(k).ok_or(corrupt)?;
            let page = k
                .checked_shl(u32::from(PAGE_BITS))
                .and_then(|offset| body.checked_add(offset))
                .ok_or(corrupt)?;
            table.set_entry(
                &mut self.mem,
                i,
                format.leaf_entry::<M::Arch>(page, level, write, exec, device),
                0,
            )?;
        }
        self.mem.order(Order::Stored { at, count: pages });
        Ok(())
    }

    /// `AddressSpace.SetTrapPage`: register the page of trap stubs of
    /// the address space named by the capability in `space`, once and
    /// for good (kernel spec §5.2). The page is named by a mapping and
    /// not by an address: `frame` is a capability to a frame of one
    /// page that is sealed and that this capability maps executable
    /// into the space now; the address is where it is mapped. With
    /// `dispatch`, a trap from elsewhere goes on at that offset in the
    /// page; without, it is a fault.
    ///
    /// Nothing takes a registration back, so it is the owner's call:
    /// it needs the write right and the owner's right on the space,
    /// and the read right on the frame.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`; `WrongKind` (not an address space
    /// and a frame; a device frame); `NoRights`; `BadArgument` (an
    /// offset beyond the page; a larger frame); `AlreadyBound` (a page
    /// is registered, whichever); `NotSealed`; `NotMapped` (the
    /// capability has no live executable mapping into this space).
    pub fn set_trap_page(
        &mut self,
        space: SlotName,
        frame: SlotName,
        dispatch: Option<u16>,
    ) -> Result<(), Stop> {
        let ss = self.validate(space)?;
        let scap = self
            .cap(ss)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        let fs = self.validate(frame)?;
        let fcap = self
            .cap(fs)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        if scap.kind != ObjectType::AddressSpace
            || fcap.kind != ObjectType::Frame
            || fcap.device.is_some()
            || fcap.object.is_published(&self.mem)?
        {
            return Err(Error::WrongKind.into());
        }
        if !has(scap.rights, Rights::WRITE.union(Rights::REVOKE)) || !has(fcap.rights, Rights::READ)
        {
            return Err(Error::NoRights.into());
        }
        if dispatch.is_some_and(|offset| u64::from(offset) >= TrapPage::BYTES) {
            return Err(Error::BadArgument.into());
        }
        let (s, f) = (scap.object, fcap.object);
        if s.trap_page(&self.mem)?.is_some() {
            return Err(Error::AlreadyBound.into());
        }
        if 1u64.checked_shl(u32::from(f.bits(&self.mem)?)) != Some(TrapPage::BYTES) {
            return Err(Error::BadArgument.into());
        }
        if !f.is_sealed(&self.mem)? {
            return Err(Error::NotSealed.into());
        }
        // Where this capability maps the frame, if the walk from the
        // space still reaches the entry.
        let here = match fs.mapping(&self.mem)? {
            Some(r)
                if r.space == s.at().raw()
                    && r.space_born == s.born(&self.mem)?
                    && !r.dma
                    && r.access == Access::Exec =>
            {
                self.mapping_live(&r)?
            }
            _ => None,
        };
        let address = here.ok_or(Error::NotMapped)?;
        let frame_born = f.born(&self.mem)?;
        Ok(s.set_trap_page(
            &mut self.mem,
            TrapPage {
                address,
                frame: f.at().raw(),
                frame_born,
                dispatch,
            },
        )?)
    }

    /// Remove the mapping made through the capability in `frame`.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `NotMapped`.
    pub fn unmap(&mut self, frame: SlotName) -> Result<(), Stop> {
        let fs = self.validate(frame)?;
        self.cap(fs)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        if fs.mapping(&self.mem)?.is_none() {
            return Err(Error::NotMapped.into());
        }
        Ok(self.drop_mapping(fs)?)
    }

    /// Forget the mapping recorded in a slot, if any: clear its entries
    /// in the table that holds them, if that table still exists, and
    /// take it off the frame's counts. Called whenever the capability
    /// leaves its slot for good.
    pub(crate) fn drop_mapping(&mut self, node: SlotAt) -> Result<(), Fault> {
        let Some(r) = node.mapping(&self.mem)? else {
            return Ok(());
        };
        let corrupt = Fault::Corrupt(node.at());
        let cap = self.cap(node)?.ok_or(corrupt)?;
        let f = cap.object;
        let bits = match cap.device {
            None => f.bits(&self.mem)?,
            Some(place) => place.bits,
        };
        let (_, pages) = shape(bits).ok_or(corrupt)?;
        // Before anything changes: whoever may still hold the
        // translation is told, and the frame stays until they answer.
        let live = self.note_mapping(&cap, &r, bits)?;
        // Without cores nobody is told, but the place is what it is.
        let reached = match live {
            None if self.cores.is_none() => self.mapping_live(&r)?,
            live => live,
        };
        let whose = match reached {
            Some(_) => self.whose(Some(
                Header::lookup(&self.mem, self.keys, r.space, r.space_born)?.ok_or(corrupt)?,
            ))?,
            None => Whose::Nobody,
        };
        node.set_mapping(&mut self.mem, None)?;
        if let Some(through) = node.peer(&self.mem, self.keys)? {
            through.set_peer(&mut self.mem, None)?;
            node.set_peer(&mut self.mem, None)?;
        }
        // The entries are the ones this capability wrote: an entry is
        // written only into an empty place and cleared only through
        // the record of what was put there.
        if let Some(t) = Header::lookup(&self.mem, self.keys, r.table, r.table_born)? {
            let left = t
                .entries(&self.mem)?
                .checked_sub(1)
                .ok_or(Fault::Corrupt(t.at()))?;
            t.set_entries(&mut self.mem, left)?;
            for k in 0..pages {
                let i = r.index.checked_add(k).ok_or(corrupt)?;
                if t.entry(&self.mem, i)? == 0 {
                    return Err(Fault::Corrupt(t.at()));
                }
                t.set_entry(&mut self.mem, i, 0, 0)?;
            }
            let at = t.entry_place(&self.mem, r.index)?;
            self.mem.order(Order::Cleared {
                at,
                count: pages,
                range: reached.map(|vaddr| (vaddr, bits)),
                whose,
            });
        }
        // Nothing is counted on a frame of device memory, which is
        // mapped for data into an address space and in no other way.
        if cap.device.is_some() {
            return if r.dma || r.access == Access::Exec {
                Err(corrupt)
            } else {
                Ok(())
            };
        }
        let gone = |n: u32| n.checked_sub(1).ok_or(Fault::Corrupt(f.at()));
        match (r.access, r.dma) {
            (Access::Read, _) => Ok(()),
            (Access::Write, false) => {
                let n = gone(f.cpu_writers(&self.mem)?)?;
                f.set_cpu_writers(&mut self.mem, n)
            }
            (Access::Write, true) => {
                let n = gone(f.dma_writers(&self.mem)?)?;
                f.set_dma_writers(&mut self.mem, n)
            }
            (Access::Exec, _) => {
                let n = gone(f.executors(&self.mem)?)?;
                f.set_executors(&mut self.mem, n)
            }
        }
    }

    /// Seal the frame named by the capability in `frame`: for as long
    /// as the frame object exists it cannot be mapped writable through
    /// any capability. Sealing a sealed frame succeeds.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`; `WrongKind` (also for a device
    /// frame); `NoRights` without the write right and the owner's
    /// right; `MappingConflict` while anything can write the frame;
    /// `Busy` while a core has yet to forget a writable mapping.
    pub fn seal(&mut self, frame: SlotName) -> Result<(), Stop> {
        let fs = self.validate(frame)?;
        let cap = self
            .cap(fs)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        if cap.kind != ObjectType::Frame {
            return Err(Error::WrongKind.into());
        }
        // A page the kernel writes again is never "never written
        // again", whatever rights the capability has.
        if cap.object.is_published(&self.mem)? {
            return Err(Error::WrongKind.into());
        }
        // A writable mapping that was removed counts until every core
        // has forgotten it.
        if self.lingers(&cap, Access::Write)? {
            return Err(Error::Busy.into());
        }
        // Sealing changes the frame for every holder, for good: it is
        // the owner's decision.
        if !has(cap.rights, Rights::WRITE.union(Rights::REVOKE)) {
            return Err(Error::NoRights.into());
        }
        let f = cap.object;
        // A device changes its own memory.
        if cap.device.is_some() {
            return Err(Error::WrongKind.into());
        }
        if f.is_sealed(&self.mem)? {
            return Ok(());
        }
        if f.cpu_writers(&self.mem)? != 0 || f.dma_writers(&self.mem)? != 0 {
            return Err(Error::MappingConflict.into());
        }
        Ok(f.seal(&mut self.mem, self.keys)?)
    }

    /// The page the kernel publishes, while it exists: its header.
    ///
    /// # Errors
    /// `Fault`s only.
    pub fn published(&mut self) -> Result<Option<Header>, Fault> {
        let Some(at) = self.published else {
            return Ok(None);
        };
        let found = Header::found(&self.mem, self.keys, at)?;
        if found.is_none() {
            // Its last capability was deleted: nothing is published
            // after that, and the memory is nobody's.
            self.published = None;
        }
        Ok(found)
    }

    /// Write the page the kernel publishes: `words` from its second
    /// word on. The first is the version, which is odd while the
    /// words are written and two more than it was when they are, so
    /// that a reader that saw the same even version before and after
    /// its reading read words of one writing (kernel spec §8.1). Not
    /// a call of any program's: the kernel writes when what it
    /// publishes has changed, under its lock.
    ///
    /// # Errors
    /// `NotConfigured` if there is no such page (any more);
    /// `BadArgument` for more words than the page has after the
    /// first.
    pub fn publish(&mut self, words: &[u64]) -> Result<(), Stop> {
        self.publish_from(1, words)
    }

    /// [`Kernel::publish`] of the words from word `from` on, which is
    /// not the first; the others stay as they are.
    ///
    /// # Errors
    /// As [`Kernel::publish`]; `BadArgument` for the version's word
    /// too.
    pub fn publish_from(&mut self, from: u64, words: &[u64]) -> Result<(), Stop> {
        let f = self.published()?.ok_or(Error::NotConfigured)?;
        let corrupt = Fault::Corrupt(f.at());
        if !f.is_published(&self.mem)? {
            return Err(corrupt.into());
        }
        let page = f.body(&self.mem)?;
        let room = 1u64
            .checked_shl(u32::from(f.bits(&self.mem)?).saturating_sub(3))
            .ok_or(corrupt)?;
        let count = u64::try_from(words.len()).map_err(|_| Error::BadArgument)?;
        if from == 0 || from.checked_add(count).is_none_or(|end| end > room) {
            return Err(Error::BadArgument.into());
        }
        let first = page.word(0).ok_or(corrupt)?;
        let odd = self.mem.load(first)? | 1;
        self.mem.store(first, odd)?;
        // No word of the new before the version that says "wait", and
        // no version that says "whole" before the words. The reader's
        // side of it is in `columen_abi::rate`.
        self.mem.order(Order::InTurn);
        for (n, word) in (from..room).zip(words) {
            self.mem.store(page.word(n).ok_or(corrupt)?, *word)?;
        }
        self.mem.order(Order::InTurn);
        self.mem.store(first, odd.wrapping_add(1))?;
        Ok(())
    }
}
