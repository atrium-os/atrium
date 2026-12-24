//! Frames and how they are mapped (kernel spec §3.5, §3.6).
//!
//! Three rules, each checked in constant time against three counters kept
//! in the frame:
//!
//! - **A frame mapped executable anywhere is mapped writable nowhere**, by
//!   a processor or by a device.
//! - **A sealed frame is never writable again.** Sealing succeeds only when
//!   nothing can write the frame, and afterwards no writable mapping can be
//!   made through any capability, whatever rights it carries. Sealing is a
//!   state of the frame object and lasts as long as the object does.
//! - **A mapping goes when its capability goes.** A mapping is recorded in
//!   the capability it was made through, one per capability, so deleting or
//!   revoking the capability removes the mapping with no search.
//!
//! A mapping is "this capability maps its frame into that address space
//! with this access", and it is an entry in the page table installed in
//! that address space. The kernel never makes a table: `map` refuses
//! where none is installed. Two levels of tables and no addresses (an
//! address is the table its entry falls in); the rules that matter here
//! are who may install a table, that only an empty one is installed, in
//! one place, that a table comes out with everything below it when what
//! is above it goes, and that a mapping is removed by
//! looking at the table object that holds it and never by a walk from the
//! root (kernel spec §3.6).
//!
//! The window in which another core's TLB still holds an entry that was
//! just removed is not here: it belongs to the joined model
//! (`joined.rs`), and on its own this model must be read as counting a
//! mapping until its shootdown has completed.

use crate::state::{
    Access, Error, Kind, Mapping, ObjId, Rights, SlotRef, State, FRAME_BITS, MAX_TABLE_LEVELS,
};

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// Forget the mapping recorded in a slot, if any. Called whenever the
    /// capability leaves its slot for good.
    pub(crate) fn drop_mapping(&mut self, slot: SlotRef) -> Result<(), Error> {
        let s = self.slot_mut(slot)?;
        let Some(m) = s.mapping.take() else {
            return Ok(());
        };
        let frame = s.cap.ok_or(Error::Internal)?.obj;
        if let Some(g) = m.via {
            self.slot_mut(g)?.runs = None;
        }
        // The entry is cleared in the table that holds it, if that table
        // still exists; installed or not makes no difference.
        let t = self.obj_mut(m.table)?;
        if t.kind == Some(Kind::PageTable) && t.born == m.table_born {
            t.entries = t.entries.checked_sub(1).ok_or(Error::Internal)?;
        }
        let o = self.obj_mut(frame)?;
        // Nothing was counted on a frame of device memory.
        if o.device {
            return Ok(());
        }
        let counter = match (m.access, m.dma) {
            (Access::Read, _) => return Ok(()),
            (Access::Write, false) => &mut o.cpu_writers,
            (Access::Write, true) => &mut o.dma_writers,
            (Access::Exec, _) => &mut o.executors,
        };
        *counter = counter.checked_sub(1).ok_or(Error::Internal)?;
        Ok(())
    }

    /// Map the frame named by the capability in `frame` into the address
    /// space or DMA domain named by the capability in `space`.
    ///
    /// An executable mapping needs `grant`, a capability to an ExecGrant.
    /// A sealed frame may be mapped executable with any grant that is not
    /// bound elsewhere (code that was checked before it was sealed). A
    /// frame that is not sealed needs a grant bound to this address space
    /// (generated code, kept inside the one cell allowed to generate it).
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`, `AlreadyMapped`,
    /// `Sealed` (writable mapping of a sealed frame), `MappingConflict`
    /// (writable while executable somewhere, or the reverse), `BadArgument`
    /// (executable in a DMA domain), `NotConfigured` (no page table is
    /// installed in the space).
    pub fn map(
        &mut self,
        frame: SlotRef,
        space: SlotRef,
        access: Access,
        grant: Option<SlotRef>,
    ) -> Result<(), Error> {
        self.map_at(frame, space, None, access, grant)
    }

    /// [`State::map`] at an address one level down: the entry goes into
    /// the table `under`, which stands for the address and must be
    /// installed in the space's top table. `None` is an address whose
    /// entry is in the top table itself. The caller needs no capability
    /// to `under`: the kernel finds the table by walking from the space,
    /// as it does for any address.
    ///
    /// # Errors
    /// As `map`; `NotConfigured` also if `under` is not a table installed
    /// in the top table of this space.
    pub fn map_at(
        &mut self,
        frame: SlotRef,
        space: SlotRef,
        under: Option<ObjId>,
        access: Access,
        grant: Option<SlotRef>,
    ) -> Result<(), Error> {
        let fcap = self.cap(frame)?.ok_or(Error::EmptySlot)?;
        let scap = self.cap(space)?.ok_or(Error::EmptySlot)?;
        let dma = match scap.kind {
            Kind::AddressSpace => false,
            Kind::DmaDomain => true,
            _ => return Err(Error::WrongKind),
        };
        if fcap.kind != Kind::Frame {
            return Err(Error::WrongKind);
        }
        // A ticket or grant goes with an executable mapping and with
        // no other.
        if grant.is_some() && access != Access::Exec {
            return Err(Error::BadArgument);
        }
        // A page the kernel publishes is read by programs and by
        // nothing else: not written, not run, not a device's to reach,
        // whatever rights the capability has (review finding C-T-10).
        if self.obj(fcap.obj)?.published && (dma || access != Access::Read) {
            return Err(Error::WrongKind);
        }
        let needed = match access {
            Access::Write => Rights::READ.union(Rights::WRITE),
            Access::Read | Access::Exec => Rights::READ,
        };
        if !fcap.rights.contains(needed) || !scap.rights.contains(Rights::WRITE) {
            return Err(Error::NoRights);
        }
        if self.slot(frame)?.mapping.is_some() {
            return Err(Error::AlreadyMapped);
        }
        let so = *self.obj(scap.obj)?;
        let space_born = so.born;
        let top = so.table.ok_or(Error::NotConfigured)?;
        let (table, table_born) = match under {
            None => top,
            // (The top table is `None`; naming it is no address below.)
            Some(t) => self
                .table_in(t, (scap.obj, space_born))
                .filter(|(_, depth)| *depth > 1)
                .map(|(born, _)| (t, born))
                .ok_or(Error::NotConfigured)?,
        };
        let fo = *self.obj(fcap.obj)?;
        // One device does not reach another's registers: that would go
        // round the second device's driver, and without access control
        // on the bus between them not even through the IOMMU.
        if dma && fo.device {
            return Err(Error::WrongKind);
        }
        match access {
            Access::Read => {}
            Access::Write => {
                if fo.sealed {
                    return Err(Error::Sealed);
                }
                if fo.executors != 0 {
                    return Err(Error::MappingConflict);
                }
                // Nothing is counted on a frame of device memory: it
                // is never sealed or run, so there is nothing its
                // writers must be kept apart from, and the kernel has
                // no header to count them in (review finding C-K3d-3).
                if !fo.device {
                    let o = self.obj_mut(fcap.obj)?;
                    let counter = if dma {
                        &mut o.dma_writers
                    } else {
                        &mut o.cpu_writers
                    };
                    *counter = counter.checked_add(1).ok_or(Error::Internal)?;
                }
            }
            Access::Exec => {
                // Nor is a device's memory run: what it holds is not
                // the kernel's or any verifier's to vouch for.
                if dma {
                    return Err(Error::BadArgument);
                }
                if fo.device {
                    return Err(Error::WrongKind);
                }
                self.check_grant(
                    grant,
                    (scap.obj, space_born),
                    (fcap.obj, fo.born),
                    fo.sealed || fcap.rights.contains(Rights::WRITE),
                )?;
                if fo.cpu_writers != 0 || fo.dma_writers != 0 {
                    return Err(Error::MappingConflict);
                }
                // One executable mapping per ticket or bound grant, so
                // that taking it away takes the mapping away in one step.
                let g = grant.ok_or(Error::Internal)?;
                if self.slot(g)?.runs.is_some() {
                    return Err(Error::AlreadyMapped);
                }
                self.slot_mut(g)?.runs = Some(frame);
                let o = self.obj_mut(fcap.obj)?;
                if o.executors == 0 {
                    o.exec_version = o.version;
                }
                o.executors = o.executors.checked_add(1).ok_or(Error::Internal)?;
            }
        }
        self.slot_mut(frame)?.mapping = Some(Mapping {
            space: scap.obj,
            space_born,
            access,
            dma,
            table,
            table_born,
            uncached: fo.device,
            via: if access == Access::Exec { grant } else { None },
        });
        let t = self.obj_mut(table)?;
        t.entries = t.entries.checked_add(1).ok_or(Error::Internal)?;
        Ok(())
    }

    /// Install the page table named by the capability in `table` as the
    /// top table of the address space or DMA domain named by the
    /// capability in `space`. Only an empty table is installed, and in
    /// one place: otherwise the entries it holds would become
    /// translations of the new space without any `map`, or one table
    /// would serve two spaces.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights` (needs the
    /// write right on both), `AlreadyMapped` (the table is installed
    /// somewhere, or the space already has a top table), `NotEmpty`.
    pub fn map_table(&mut self, table: SlotRef, space: SlotRef) -> Result<(), Error> {
        self.install(table, space, None)
    }

    /// Install the page table named by the capability in `table` one
    /// level down in the space named by the capability in `space`: in
    /// its top table. The authority is the same as for the top table,
    /// write on the table and on the space; the kernel reaches the top
    /// table by walking from the space, and no capability to it is
    /// needed. Two levels and no more: nothing is installed in a lower
    /// table but mappings.
    ///
    /// # Errors
    /// As `map_table`, without the second case of `AlreadyMapped`;
    /// `NotConfigured` if the space has no top table.
    pub fn map_lower_table(&mut self, table: SlotRef, space: SlotRef) -> Result<(), Error> {
        self.install(table, space, Some(None))
    }

    /// Install the page table named by the capability in `table` in the
    /// table `under`, which stands for the address and must be reached
    /// by a walk from the space named by the capability in `space`, at
    /// any level but the last. The authority is the same again: write
    /// on the table and on the space, and no capability to any table on
    /// the way.
    ///
    /// # Errors
    /// As `map_lower_table`; `NotConfigured` also if `under` is not a
    /// table of this space; `BadArgument` if `under` is at the last
    /// level ([`MAX_TABLE_LEVELS`]).
    pub fn map_table_under(
        &mut self,
        table: SlotRef,
        space: SlotRef,
        under: ObjId,
    ) -> Result<(), Error> {
        self.install(table, space, Some(Some(under)))
    }

    /// The birth stamp and level of the table `t` if a walk from the
    /// space reaches it.
    fn table_in(&self, t: ObjId, space: (ObjId, u64)) -> Option<(u64, u8)> {
        let born = self
            .objs
            .get(usize::from(t.0))
            .filter(|o| o.kind == Some(Kind::PageTable))?
            .born;
        let (root, depth) = self.table_root(t, born)?;
        (root == space).then_some((born, depth))
    }

    /// `at`: `None` for the top table of the space, `Some(None)` for
    /// a table in the top table, `Some(Some(t))` for a table in `t`.
    fn install(
        &mut self,
        table: SlotRef,
        space: SlotRef,
        at: Option<Option<ObjId>>,
    ) -> Result<(), Error> {
        let lower = at.is_some();
        let tcap = self.cap(table)?.ok_or(Error::EmptySlot)?;
        let scap = self.cap(space)?.ok_or(Error::EmptySlot)?;
        if tcap.kind != Kind::PageTable
            || !matches!(scap.kind, Kind::AddressSpace | Kind::DmaDomain)
        {
            return Err(Error::WrongKind);
        }
        if !tcap.rights.contains(Rights::WRITE) || !scap.rights.contains(Rights::WRITE) {
            return Err(Error::NoRights);
        }
        let to = *self.obj(tcap.obj)?;
        let so = *self.obj(scap.obj)?;
        let place = self.table_place(tcap.obj);
        if place.is_some_and(|(_, there)| there) || (!lower && so.table.is_some()) {
            return Err(Error::AlreadyMapped);
        }
        if to.entries != 0 || to.tables != 0 {
            return Err(Error::NotEmpty);
        }
        // Where it goes, before anything is changed: a refused call
        // changes nothing.
        let above = if lower {
            let top = so.table.ok_or(Error::NotConfigured)?;
            Some(match at.flatten() {
                None => top,
                Some(t) => {
                    let (born, depth) = self
                        .table_in(t, (scap.obj, so.born))
                        .ok_or(Error::NotConfigured)?;
                    // The last level holds mappings only.
                    if depth >= MAX_TABLE_LEVELS {
                        return Err(Error::BadArgument);
                    }
                    (t, born)
                }
            })
        } else {
            None
        };
        // A record left over from a table above that is gone, or going.
        self.forget_place(tcap.obj)?;
        // The kernel's half: only the top table of an address space has
        // it, and a table keeps it from the time it comes out until it
        // goes in somewhere else.
        self.obj_mut(tcap.obj)?.kernel_half = !lower && scap.kind == Kind::AddressSpace;
        if let Some((above, above_born)) = above {
            self.obj_mut(tcap.obj)?.installed = Some((above, above_born));
            let p = self.obj_mut(above)?;
            p.tables = p.tables.checked_add(1).ok_or(Error::Internal)?;
        } else {
            self.obj_mut(tcap.obj)?.installed = Some((scap.obj, so.born));
            self.obj_mut(scap.obj)?.table = Some((tcap.obj, to.born));
        }
        Ok(())
    }

    /// Take the page table named by the capability in `table` out of
    /// where it is installed. It must be empty, of mappings and of lower
    /// tables; afterwards it can be installed again.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights` (needs the
    /// write right), `NotMapped` (it is not installed), `NotEmpty`.
    pub fn unmap_table(&mut self, table: SlotRef) -> Result<(), Error> {
        let tcap = self.cap(table)?.ok_or(Error::EmptySlot)?;
        if tcap.kind != Kind::PageTable {
            return Err(Error::WrongKind);
        }
        if !tcap.rights.contains(Rights::WRITE) {
            return Err(Error::NoRights);
        }
        let to = *self.obj(tcap.obj)?;
        if !self.table_place(tcap.obj).is_some_and(|(_, there)| there) {
            return Err(Error::NotMapped);
        }
        if to.entries != 0 || to.tables != 0 {
            return Err(Error::NotEmpty);
        }
        self.detach(tcap.obj)
    }

    /// Clear a page table's record of where it is installed, and the
    /// count of the table above it if that still exists.
    fn forget_place(&mut self, id: ObjId) -> Result<(), Error> {
        let Some((above, born)) = self.obj_mut(id)?.installed.take() else {
            return Ok(());
        };
        let p = self.obj_mut(above)?;
        if p.kind == Some(Kind::PageTable) && p.born == born {
            p.tables = p.tables.checked_sub(1).ok_or(Error::Internal)?;
        }
        Ok(())
    }

    /// Cut a page table loose from where it is installed, or an address
    /// space from its top table, from either end. What is mapped through
    /// a table stays recorded in the frame capabilities, and counted,
    /// until each is unmapped. The tables installed in a table are not
    /// visited: each keeps its record of the table above, which from
    /// then on leads nowhere a walk can come from (`table_place`).
    pub(crate) fn detach(&mut self, id: ObjId) -> Result<(), Error> {
        let o = self.obj_mut(id)?;
        let born = o.born;
        match o.kind {
            Some(kind @ (Kind::AddressSpace | Kind::DmaDomain)) => {
                if let Some((top, top_born)) = o.table.take() {
                    let t = self.obj_mut(top)?;
                    if t.kind != Some(Kind::PageTable) || t.born != top_born {
                        return Err(Error::Internal);
                    }
                    t.installed = None;
                }
                if kind == Kind::DmaDomain {
                    self.detach_devices(id)?;
                }
                Ok(())
            }
            Some(Kind::Device) => self.detach_device(id),
            Some(Kind::IrqHandler) => self.detach_handler(id),
            Some(Kind::PageTable) => {
                let Some((above, _)) = o.installed else {
                    return Ok(());
                };
                let p = self.obj_mut(above)?;
                if matches!(p.kind, Some(Kind::AddressSpace | Kind::DmaDomain))
                    && p.table == Some((id, born))
                {
                    p.table = None;
                    self.obj_mut(id)?.installed = None;
                    Ok(())
                } else {
                    self.forget_place(id)
                }
            }
            Some(Kind::Thread | Kind::SchedContext) => self.detach_thread(id),
            Some(Kind::Reply) => self.detach_reply(id),
            Some(Kind::Notification) => self.detach_notification(id),
            _ => Ok(()),
        }
    }

    /// Whether `grant` allows mapping `frame` executable into `space`.
    /// Two ways. A ticket for this very frame: the frame is sealed and a
    /// holder of the unbound grant vouched for it, and it runs anywhere.
    /// Or a grant bound to this address space: generated code, which the
    /// caller must itself be able to write unless it is sealed
    /// (`may_generate`), so that a reader cannot keep the frame's writer
    /// out by running it (review finding C5-2). An unbound grant allows
    /// nothing by itself.
    fn check_grant(
        &self,
        grant: Option<SlotRef>,
        space: (ObjId, u64),
        frame: (ObjId, u64),
        may_generate: bool,
    ) -> Result<(), Error> {
        let gcap = self
            .cap(grant.ok_or(Error::NoRights)?)?
            .ok_or(Error::EmptySlot)?;
        if gcap.kind != Kind::ExecGrant {
            return Err(Error::WrongKind);
        }
        let allowed = gcap.rights.contains(Rights::READ)
            && (gcap.ticket == Some(frame) || (gcap.bound == Some(space) && may_generate));
        if allowed {
            Ok(())
        } else {
            Err(Error::NoRights)
        }
    }

    /// Vouch for a sealed frame: make, in the empty slot `dst`, an *exec
    /// ticket* for the frame named by the capability in `frame`. The
    /// ticket is a child of `grant`, which must be an unbound ExecGrant
    /// capability with the read right (the verifier's). With the ticket,
    /// any read capability to that frame maps executable in any address
    /// space.
    ///
    /// The frame is sealed, so what was checked is what will run. A
    /// ticket and its copies vouch for that one frame and nothing else,
    /// which is why they may be copied freely while the grant may not.
    /// Revoking the grant removes every ticket made with it; a capability
    /// to the frame alone runs nothing, so a read share stays data.
    ///
    /// # Errors
    /// As `copy`, plus `WrongKind`, `NoRights` (also for a bound grant or
    /// a ticket), `NotSealed`.
    pub fn endorse(&mut self, frame: SlotRef, grant: SlotRef, dst: SlotRef) -> Result<(), Error> {
        let fcap = self.cap(frame)?.ok_or(Error::EmptySlot)?;
        let gcap = self.cap(grant)?.ok_or(Error::EmptySlot)?;
        if fcap.kind != Kind::Frame || gcap.kind != Kind::ExecGrant {
            return Err(Error::WrongKind);
        }
        // A page the kernel publishes is never run, so nothing vouches
        // for it, whatever rights the capabilities have.
        if self.obj(fcap.obj)?.published {
            return Err(Error::WrongKind);
        }
        if !fcap.rights.contains(Rights::READ)
            || !gcap.rights.contains(Rights::READ)
            || gcap.bound.is_some()
            || gcap.ticket.is_some()
        {
            return Err(Error::NoRights);
        }
        let fo = self.obj(fcap.obj)?;
        if !fo.sealed {
            return Err(Error::NotSealed);
        }
        let ticket = (fcap.obj, fo.born);
        self.derive(grant, dst, Rights::READ, None, None, Some(ticket))
    }

    /// Remove the mapping made through the capability in `frame`.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `NotMapped`.
    pub fn unmap(&mut self, frame: SlotRef) -> Result<(), Error> {
        self.cap(frame)?.ok_or(Error::EmptySlot)?;
        if self.slot(frame)?.mapping.is_none() {
            return Err(Error::NotMapped);
        }
        self.drop_mapping(frame)
    }

    /// Seal the frame named by the capability in `frame`: from now on, for
    /// as long as the frame object exists, it cannot be mapped writable
    /// through any capability. Sealing an already sealed frame succeeds.
    ///
    /// Refused while anything can write the frame. A writable mapping whose
    /// address space has been destroyed still counts until its capability
    /// is unmapped or deleted: the count errs on the side of refusing.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind` (also a device frame), `NoRights`
    /// (needs the write right a device frame), `MappingConflict`.
    pub fn seal(&mut self, frame: SlotRef) -> Result<(), Error> {
        let cap = self.cap(frame)?.ok_or(Error::EmptySlot)?;
        if cap.kind != Kind::Frame {
            return Err(Error::WrongKind);
        }
        // A page the kernel writes again is never "never written
        // again", whatever rights the capability has.
        if self.obj(cap.obj)?.published {
            return Err(Error::WrongKind);
        }
        // Sealing changes the frame for every holder, for good: it is the
        // owner's decision, not that of anyone the frame was shared with
        // for writing (review finding C4-3).
        if !cap.rights.contains(Rights::WRITE.union(Rights::REVOKE)) {
            return Err(Error::NoRights);
        }
        let o = self.obj_mut(cap.obj)?;
        // A device changes its own memory: "never written again" cannot
        // be promised for it.
        if o.device {
            return Err(Error::WrongKind);
        }
        if o.sealed {
            return Ok(());
        }
        if o.cpu_writers != 0 || o.dma_writers != 0 {
            return Err(Error::MappingConflict);
        }
        o.sealed = true;
        o.sealed_version = o.version;
        Ok(())
    }

    /// `AddressSpace.SetTrapPage`: register the page of trap stubs of
    /// an address space, once and for good (kernel spec §5.2). The page
    /// is named by a mapping, not by an address: `frame` is a
    /// capability to a frame of the smallest size that is sealed and
    /// that this capability maps executable into the space now. With
    /// `dispatch`, a trap from elsewhere is sent to an entry in the
    /// page; without, it is a fault.
    ///
    /// Nothing takes a registration back, so it is the owner's call:
    /// it needs the write right and the owner's right on the space,
    /// and the read right on the frame.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind` (not an address space
    /// and a frame; a device frame), `NoRights`, `AlreadyBound` (a
    /// page is registered already, whichever), `NotSealed`,
    /// `BadArgument` (a larger frame), `NotMapped` (the capability has
    /// no live executable mapping into this space).
    pub fn set_trap_page(
        &mut self,
        space: SlotRef,
        frame: SlotRef,
        dispatch: bool,
    ) -> Result<(), Error> {
        let scap = self.cap(space)?.ok_or(Error::EmptySlot)?;
        let fcap = self.cap(frame)?.ok_or(Error::EmptySlot)?;
        if scap.kind != Kind::AddressSpace || fcap.kind != Kind::Frame {
            return Err(Error::WrongKind);
        }
        let fo = *self.obj(fcap.obj)?;
        if fo.device || fo.published {
            return Err(Error::WrongKind);
        }
        if !scap.rights.contains(Rights::WRITE.union(Rights::REVOKE))
            || !fcap.rights.contains(Rights::READ)
        {
            return Err(Error::NoRights);
        }
        let so = *self.obj(scap.obj)?;
        if so.trap.is_some() {
            return Err(Error::AlreadyBound);
        }
        if fo.bits != FRAME_BITS {
            return Err(Error::BadArgument);
        }
        if !fo.sealed {
            return Err(Error::NotSealed);
        }
        let here = self.slot(frame)?.mapping.is_some_and(|m| {
            (m.space, m.space_born) == (scap.obj, so.born)
                && !m.dma
                && m.access == Access::Exec
                && self.mapping_live(&m)
        });
        if !here {
            return Err(Error::NotMapped);
        }
        self.obj_mut(scap.obj)?.trap = Some((fcap.obj, fo.born, dispatch));
        Ok(())
    }

    /// Make, in the empty slot `dst`, an ExecGrant capability bound to the
    /// address space in `space`. It is a child of `grant`, allows
    /// executable mappings only into that address space, and there also of
    /// frames that are not sealed. `grant` itself is unchanged, and so is
    /// every other capability to the grant. Every copy of the new
    /// capability is bound the same way, and none can be bound again.
    ///
    /// This is the owner's operation: it needs the write right and the
    /// owner's right on `grant`, which a plain copy never has. So a party
    /// that was handed a grant to use cannot turn it into the right to run
    /// code of its own making.
    ///
    /// # Errors
    /// As `copy`, plus `WrongKind`, `NoRights`, and `BadArgument` (`grant`
    /// is already bound).
    pub fn bind_grant(
        &mut self,
        grant: SlotRef,
        space: SlotRef,
        dst: SlotRef,
    ) -> Result<(), Error> {
        let gcap = self.cap(grant)?.ok_or(Error::EmptySlot)?;
        let scap = self.cap(space)?.ok_or(Error::EmptySlot)?;
        if gcap.kind != Kind::ExecGrant || scap.kind != Kind::AddressSpace {
            return Err(Error::WrongKind);
        }
        if !gcap.rights.contains(Rights::WRITE.union(Rights::REVOKE))
            || !scap.rights.contains(Rights::WRITE)
        {
            return Err(Error::NoRights);
        }
        if gcap.bound.is_some() || gcap.ticket.is_some() {
            return Err(Error::BadArgument);
        }
        let space_born = self.obj(scap.obj)?.born;
        self.derive(
            grant,
            dst,
            Rights::READ,
            None,
            Some((scap.obj, space_born)),
            None,
        )
    }

    /// Make a DMA domain from untyped memory. Needs the IommuControl
    /// capability with the write right: which device a domain stands in
    /// front of is the root task's to decide.
    ///
    /// # Errors
    /// As `retype`, plus `WrongKind` and `NoRights` for `control`.
    pub fn make_dma_domain(
        &mut self,
        untyped: SlotRef,
        control: SlotRef,
        dst: SlotRef,
    ) -> Result<(), Error> {
        let ccap = self.cap(control)?.ok_or(Error::EmptySlot)?;
        if ccap.kind != Kind::IommuControl {
            return Err(Error::WrongKind);
        }
        if !ccap.rights.contains(Rights::WRITE) {
            return Err(Error::NoRights);
        }
        self.retype_inner(untyped, Kind::DmaDomain, 0, &[dst])
    }

    /// Not a kernel operation: a thread or a device stores to the frame
    /// through the mapping recorded in `slot`. It stands for what hardware
    /// does without asking the kernel, so it looks only at the mapping, not
    /// at whether the capability can still be named (a mapping made through
    /// a capability in a CNode that is being destroyed is there until that
    /// slot is cleared). The model counts the stores, so that the tests and
    /// invariants can say "this frame's content has not changed".
    ///
    /// # Errors
    /// `InvalidSlot`, `NotMapped` (no mapping, or its address space is
    /// gone), `NoRights` (the mapping is not writable).
    pub fn store(&mut self, slot: SlotRef) -> Result<(), Error> {
        let s = *self.slot(slot).map_err(|_| Error::InvalidSlot)?;
        let (Some(cap), Some(m)) = (s.cap, s.mapping) else {
            return Err(Error::NotMapped);
        };
        if !self.mapping_live(&m) {
            return Err(Error::NotMapped);
        }
        if m.access != Access::Write {
            return Err(Error::NoRights);
        }
        let o = self.obj_mut(cap.obj)?;
        o.version = o.version.checked_add(1).ok_or(Error::Internal)?;
        Ok(())
    }

    /// A state that also has the page the kernel publishes (the rate
    /// page): a frame of one page from no untyped object, its
    /// capability, with the rights to read and to revoke, in the free
    /// slot of the root CNode furthest from the start among those
    /// before the SchedControl's, the object in the free place
    /// furthest from the start.
    ///
    /// # Errors
    /// `BadArgument` if the tables have no room.
    pub fn with_published(self) -> Result<Self, Error> {
        let mut s = self;
        let id = (0..OBJS)
            .rev()
            .filter_map(|i| u16::try_from(i).ok().map(ObjId))
            .find(|id| s.obj(*id).is_ok_and(|o| o.kind.is_none()))
            .ok_or(Error::BadArgument)?;
        let slot = (0..usize::from(Self::sched_control_slot().index))
            .rev()
            .filter_map(|i| u16::try_from(i).ok())
            .map(|index| SlotRef {
                cnode: Self::ROOT_CNODE,
                index,
            })
            .find(|slot| s.slot(*slot).is_ok_and(|x| x.cap.is_none()))
            .ok_or(Error::BadArgument)?;
        *s.obj_mut(id)? = crate::state::Obj {
            kind: Some(Kind::Frame),
            base: (1u64 << 54) | (2u64 << 20),
            bits: crate::state::FRAME_BITS,
            caps: 1,
            zeroed: true,
            published: true,
            ..crate::state::Obj::FREE
        };
        s.slot_mut(slot)?.cap = Some(crate::state::Cap {
            obj: id,
            kind: Kind::Frame,
            rights: Rights::READ.union(Rights::REVOKE),
            badge: 0,
            bound: None,
            ticket: None,
        });
        Ok(s)
    }

    /// The published page, if this state has one that still exists.
    #[must_use]
    pub fn published(&self) -> Option<ObjId> {
        (0..OBJS)
            .filter_map(|i| u16::try_from(i).ok().map(ObjId))
            .find(|id| self.obj(*id).is_ok_and(|o| o.kind.is_some() && o.published))
    }

    /// The kernel writes the page it publishes again (as when the
    /// time counter has jumped): not a call of any program's.
    ///
    /// # Errors
    /// `NotConfigured` if there is no such page any more.
    pub fn publish(&mut self) -> Result<(), Error> {
        let id = self.published().ok_or(Error::NotConfigured)?;
        let o = self.obj_mut(id)?;
        o.version = o.version.checked_add(1).ok_or(Error::Internal)?;
        Ok(())
    }
}
