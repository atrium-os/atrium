//! Translation tables as objects (kernel spec §3.6; the model's
//! `frames.rs`, with the addresses the model leaves out).
//!
//! The kernel never makes a table. A `PageTable` object is installed
//! empty, in one place, by whoever holds the write right on it and on
//! the address space: as the top table, or at an address one level
//! below a table that is already there. It comes out empty, by
//! `PageTable.Unmap`, or as it is when the last capability to it or to
//! what is above it goes.
//!
//! A table records where it is installed (the object above, that
//! object's birth stamp, its own level and index), and removal looks
//! only there, never along a path from the root. The record is kept
//! when the table above is destroyed: nothing visits the tables below
//! a table that goes, and a record that leads to nothing counts as no
//! place at all.

use crate::handle::Header;
use crate::kernel::{has, Kernel, SlotName, Stop, LEAF_ROUNDS};
use crate::mem::{Fault, Mem, Order, Whose};
use crate::object::Place;
use crate::pte;
use columen_abi::{Error, ObjectType, Rights, MAX_TABLE_LEVELS};

fn is_space(kind: ObjectType) -> bool {
    matches!(kind, ObjectType::AddressSpace | ObjectType::DmaDomain)
}

impl<M: Mem> Kernel<M> {
    /// What a table's record of its place leads to, if that is still
    /// the object it was written for.
    pub(crate) fn above(&self, table: Header) -> Result<Option<(Header, Place)>, Fault> {
        let Some(place) = table.place(&self.mem)? else {
            return Ok(None);
        };
        Ok(
            Header::lookup(&self.mem, self.keys, place.above, place.above_born)?
                .map(|h| (h, place)),
        )
    }

    /// The table, address space or DMA domain a page table is installed
    /// in, with its level and index there; `None` for a table that is
    /// installed nowhere, and for one whose record leads to an object
    /// that is gone.
    ///
    /// # Errors
    /// `Corrupt`, `NotAnObject` or `NoMemory` if the kernel's memory is
    /// not what it wrote.
    pub fn table_place(&self, table: Header) -> Result<Option<(Header, Place)>, Fault> {
        let Some((above, place)) = self.above(table)? else {
            return Ok(None);
        };
        Ok((above.caps(&self.mem)? != 0).then_some((above, place)))
    }

    /// Install the page table named by the capability in `table` in
    /// the address space or DMA domain named by the capability in
    /// `space`, as a table of `level` for the addresses from `vaddr`:
    /// level 1 is the top table (`vaddr` 0), and a table of level
    /// `n + 1` goes into the entry for `vaddr` of the table of level
    /// `n` that a walk from the space reaches. No capability to any
    /// table on the way is needed.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`; `NoRights` without the
    /// write right on both; `AlreadyMapped` if the table is installed
    /// somewhere, the space has a top table already, or the entry is
    /// taken; `NotEmpty`; `BadArgument` for a level that does not
    /// exist and for a `vaddr` that is not a user address or not the
    /// first of an entry; `NotConfigured` where a table on the way is
    /// missing (`AlreadyMapped` where a large page is there instead);
    /// `Busy` for a table that a record some core has yet to answer
    /// names or cut loose, and while such a record says that another
    /// table or a large page was taken from where this one is to go.
    pub fn map_table(
        &mut self,
        table: SlotName,
        space: SlotName,
        vaddr: u64,
        level: u8,
    ) -> Result<(), Stop> {
        let ts = self.validate(table)?;
        let tcap = self
            .cap(ts)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        // A table that a record names, or that was beneath one, goes in
        // nowhere while a core may still walk through it (kernel spec
        // §5.5 rule 8).
        if tcap.kind == ObjectType::PageTable
            && (tcap.object.holds(&self.mem)? != 0 || self.above_named(tcap.object)?.is_some())
        {
            return Err(Error::Busy.into());
        }
        let ss = self.validate(space)?;
        let scap = self
            .cap(ss)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        if tcap.kind != ObjectType::PageTable || !is_space(scap.kind) {
            return Err(Error::WrongKind.into());
        }
        if !has(tcap.rights, Rights::WRITE) || !has(scap.rights, Rights::WRITE) {
            return Err(Error::NoRights.into());
        }
        let (t, s) = (tcap.object, scap.object);
        let top = s.top(&self.mem, self.keys)?;
        if self.table_place(t)?.is_some() || (level == 1 && top.is_some()) {
            return Err(Error::AlreadyMapped.into());
        }
        if t.entries(&self.mem)? != 0 || t.tables(&self.mem)? != 0 {
            return Err(Error::NotEmpty.into());
        }
        if level == 0 || level > MAX_TABLE_LEVELS {
            return Err(Error::BadArgument.into());
        }
        let corrupt = Fault::Corrupt(t.at());
        let born = t.born(&self.mem)?;
        // The kernel's half. A table that was the top table of an
        // address space keeps it when it comes out: a core that has
        // not answered yet may still walk from it, and without the
        // kernel's entries its next interrupt would find no kernel
        // (review finding C-H-1). It is taken away here and nowhere
        // else, when the table goes in somewhere below a top: no
        // record names it any more (it would be `Busy` above), so no
        // core has it loaded.
        let has_half = t.has_kernel_half(&self.mem)?;
        if level == 1 {
            if vaddr != 0 {
                return Err(Error::BadArgument.into());
            }
            let above_born = s.born(&self.mem)?;
            if self.table_waits(s, scap.kind, vaddr, level)? {
                return Err(Error::Busy.into());
            }
            // Commit.
            if scap.kind == ObjectType::AddressSpace {
                // A table that kept the half is not written again:
                // right only because what boot gave never changes.
                if !has_half {
                    t.set_kernel_half(&mut self.mem, Some(self.kernel_half))?;
                }
            } else if has_half {
                t.set_kernel_half(&mut self.mem, None)?;
            }
            self.forget_place(t)?;
            t.set_place(
                &mut self.mem,
                Some(Place {
                    above: s.at().raw(),
                    above_born,
                    level,
                    index: 0,
                }),
            )?;
            // Processors walk from it from now on.
            self.mem.order(Order::BeforeEntries);
            s.set_top(&mut self.mem, Some((t, born)))?;
            self.top_changed(s)?;
            return Ok(());
        }
        let upper = level.checked_sub(1).ok_or(corrupt)?;
        // A DMA domain's tables are the IOMMU's: another range of
        // addresses and another entry.
        let format = pte::Format::of(scap.kind == ObjectType::DmaDomain);
        if !format.starts_entry::<M::Arch>(vaddr, upper) {
            return Err(Error::BadArgument.into());
        }
        // Walk to the table of the level above, by the kernel's own
        // record of what is installed where.
        let at = self.walk(top.ok_or(Error::NotConfigured)?, vaddr, upper)?;
        let index = pte::index(vaddr, upper).ok_or(corrupt)?;
        if at.entry(&self.mem, index)? != 0 {
            return Err(Error::AlreadyMapped.into());
        }
        let tables = at
            .tables(&self.mem)?
            .checked_add(1)
            .ok_or(Fault::Corrupt(at.at()))?;
        let above_born = at.born(&self.mem)?;
        let entry = format
            .table_entry::<M::Arch>(t.body(&self.mem)?, level)
            .ok_or(corrupt)?;
        if self.table_waits(s, scap.kind, vaddr, level)? {
            return Err(Error::Busy.into());
        }
        // Commit.
        if has_half {
            t.set_kernel_half(&mut self.mem, None)?;
        }
        self.forget_place(t)?;
        t.set_place(
            &mut self.mem,
            Some(Place {
                above: at.at().raw(),
                above_born,
                level,
                index,
            }),
        )?;
        at.set_tables(&mut self.mem, tables)?;
        let place = at.entry_place(&self.mem, index)?;
        self.mem.order(Order::BeforeEntries);
        at.set_entry(&mut self.mem, index, entry, t.at().raw())?;
        self.mem.order(Order::Stored {
            at: place,
            count: 1,
        });
        Ok(())
    }

    /// Whether a table of this level has to wait for what was there
    /// ([`Kernel::place_waits`]).
    fn table_waits(
        &self,
        space: Header,
        kind: ObjectType,
        vaddr: u64,
        level: u8,
    ) -> Result<bool, Fault> {
        let bits = pte::table_bits(level).ok_or(Fault::Corrupt(space.at()))?;
        self.place_waits(space, kind == ObjectType::DmaDomain, true, (vaddr, bits))
    }

    /// The table of `level` that `vaddr` falls in, walking down from
    /// the top table by the kernel's record of what is installed where.
    ///
    /// # Errors
    /// `NotConfigured` where a table on the way is missing;
    /// `AlreadyMapped` where a large page is in the way.
    pub(crate) fn walk(&self, top: Header, vaddr: u64, level: u8) -> Result<Header, Stop> {
        let mut at = top;
        for l in 1..level {
            let i = pte::index(vaddr, l).ok_or(Fault::Corrupt(top.at()))?;
            at = match at.below(&self.mem, i)? {
                0 if at.entry(&self.mem, i)? == 0 => return Err(Error::NotConfigured.into()),
                0 => return Err(Error::AlreadyMapped.into()),
                raw => Header::from_link(&self.mem, self.keys, raw)?,
            };
        }
        Ok(at)
    }

    /// Take the page table named by the capability in `table` out of
    /// where it is installed. It must hold neither mappings nor
    /// tables; afterwards it can be installed again.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights` (needs the
    /// write right), `NotMapped`, `NotEmpty`.
    pub fn unmap_table(&mut self, table: SlotName) -> Result<(), Stop> {
        let ts = self.validate(table)?;
        let tcap = self
            .cap(ts)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        if tcap.kind != ObjectType::PageTable {
            return Err(Error::WrongKind.into());
        }
        if !has(tcap.rights, Rights::WRITE) {
            return Err(Error::NoRights.into());
        }
        let t = tcap.object;
        if self.table_place(t)?.is_none() {
            return Err(Error::NotMapped.into());
        }
        if t.entries(&self.mem)? != 0 || t.tables(&self.mem)? != 0 {
            return Err(Error::NotEmpty.into());
        }
        Ok(self.detach(t, LEAF_ROUNDS)?)
    }

    /// Clear a page table's record of where it is installed and, if
    /// the table above still exists, the entry there and its count.
    fn forget_place(&mut self, t: Header) -> Result<(), Fault> {
        let above = self.above(t)?;
        let root = self.reached_from(t)?;
        let whose = self.whose(root.map(|r| r.space))?;
        if t.place(&self.mem)?.is_some() {
            t.set_place(&mut self.mem, None)?;
        }
        let Some((p, place)) = above else {
            return Ok(());
        };
        if p.kind(&self.mem)? != ObjectType::PageTable {
            return Ok(());
        }
        // The entry is the one this table was installed by: an entry is
        // written only into an empty place and cleared only through the
        // record of what was put there.
        if p.below(&self.mem, place.index)? != t.at().raw() {
            return Err(Fault::Corrupt(p.at()));
        }
        let left = p
            .tables(&self.mem)?
            .checked_sub(1)
            .ok_or(Fault::Corrupt(p.at()))?;
        p.set_tables(&mut self.mem, left)?;
        p.set_entry(&mut self.mem, place.index, 0, 0)?;
        // The table may hold mappings still, which go with it.
        let at = p.entry_place(&self.mem, place.index)?;
        self.mem.order(Order::Cleared {
            at,
            count: 1,
            range: None,
            whose,
        });
        Ok(())
    }

    /// Whose translations go through the tables of `space`, or of
    /// none ([`Order::Cleared`]).
    pub(crate) fn whose(&self, space: Option<Header>) -> Result<Whose, Fault> {
        let Some(space) = space else {
            return Ok(Whose::Nobody);
        };
        if space.kind(&self.mem)? == ObjectType::DmaDomain {
            return Ok(Whose::Device);
        }
        Ok(Whose::Space(space.space_number(&self.mem)?))
    }

    /// Cut a page table loose from where it is installed, or an
    /// address space or DMA domain from its top table. What a table
    /// holds stays in it; the tables installed in it are not visited.
    /// Any other kind of object has nothing to cut.
    pub(crate) fn detach(&mut self, h: Header, rounds: u8) -> Result<(), Fault> {
        let kind = h.kind(&self.mem)?;
        if is_space(kind) {
            // Destroyed: every core forgets all of it, and its
            // identifier and root stay until then, whether or not
            // anything was in it.
            self.note_space(h)?;
            if kind == ObjectType::DmaDomain {
                self.detach_devices(h)?;
            }
            if let Some(top) = h.top(&self.mem, self.keys)? {
                self.note_table(top)?;
                top.set_place(&mut self.mem, None)?;
                h.set_top(&mut self.mem, None)?;
            }
            return Ok(());
        }
        if matches!(kind, ObjectType::Thread | ObjectType::SchedContext) {
            // A SchedContext that goes while it is out of time leaves
            // nothing on its core's timer.
            // And one whose time had no end is no longer counted on
            // its core.
            if kind == ObjectType::SchedContext {
                self.timer_remove(h)?;
                let was = self.endless_of(h)?;
                h.set_time(&mut self.mem, false)?;
                self.endless_moved(h, was)?;
            }
            return self.detach_thread(h, rounds);
        }
        if kind == ObjectType::Reply {
            return self.detach_reply(h);
        }
        if kind == ObjectType::Notification {
            return self.detach_notification(h);
        }
        if kind == ObjectType::Device {
            return self.detach_device(h, true);
        }
        if kind == ObjectType::IrqHandler {
            return self.detach_handler(h, rounds);
        }
        if kind != ObjectType::PageTable {
            return Ok(());
        }
        self.note_table(h)?;
        if let Some((p, _)) = self.above(h)? {
            if is_space(p.kind(&self.mem)?) {
                if p.top(&self.mem, self.keys)? != Some(h) {
                    return Err(Fault::Corrupt(p.at()));
                }
                p.set_top(&mut self.mem, None)?;
                self.top_changed(p)?;
                return h.set_place(&mut self.mem, None);
            }
        }
        self.forget_place(h)
    }
}
