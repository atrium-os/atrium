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
//! Page tables are not modelled: a mapping is "this capability maps its
//! frame into that address space with this access". Nor is the window in
//! which another core's TLB still holds an entry that was just removed;
//! that belongs to the model of locking and shootdown (review finding
//! C1-9), and until it exists the counters here must be read as counting a
//! mapping until its shootdown has completed.

use crate::state::{Access, Error, Kind, Mapping, ObjId, Rights, SlotRef, State};

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// Forget the mapping recorded in a slot, if any. Called whenever the
    /// capability leaves its slot for good.
    pub(crate) fn drop_mapping(&mut self, slot: SlotRef) -> Result<(), Error> {
        let s = self.slot_mut(slot)?;
        let Some(m) = s.mapping.take() else {
            return Ok(());
        };
        let frame = s.cap.ok_or(Error::Internal)?.obj;
        let o = self.obj_mut(frame)?;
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
    /// (executable in a DMA domain).
    pub fn map(
        &mut self,
        frame: SlotRef,
        space: SlotRef,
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
        let space_born = self.obj(scap.obj)?.born;
        let fo = *self.obj(fcap.obj)?;
        match access {
            Access::Read => {}
            Access::Write => {
                if fo.sealed {
                    return Err(Error::Sealed);
                }
                if fo.executors != 0 {
                    return Err(Error::MappingConflict);
                }
                let o = self.obj_mut(fcap.obj)?;
                let counter = if dma {
                    &mut o.dma_writers
                } else {
                    &mut o.cpu_writers
                };
                *counter = counter.checked_add(1).ok_or(Error::Internal)?;
            }
            Access::Exec => {
                if dma {
                    return Err(Error::BadArgument);
                }
                self.check_grant(grant, (scap.obj, space_born), fo.sealed)?;
                if fo.cpu_writers != 0 || fo.dma_writers != 0 {
                    return Err(Error::MappingConflict);
                }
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
        });
        Ok(())
    }

    /// Whether `grant` allows an executable mapping into `space`.
    fn check_grant(
        &self,
        grant: Option<SlotRef>,
        space: (ObjId, u64),
        sealed: bool,
    ) -> Result<(), Error> {
        let gcap = self
            .cap(grant.ok_or(Error::NoRights)?)?
            .ok_or(Error::EmptySlot)?;
        if gcap.kind != Kind::ExecGrant {
            return Err(Error::WrongKind);
        }
        if !gcap.rights.contains(Rights::READ) {
            return Err(Error::NoRights);
        }
        match self.obj(gcap.obj)?.bound {
            Some(bound) if bound == space => Ok(()),
            // Unbound: only for code that was sealed, and so could be
            // checked, before it runs.
            None if sealed => Ok(()),
            _ => Err(Error::NoRights),
        }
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
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights` (needs the write
    /// right), `MappingConflict`.
    pub fn seal(&mut self, frame: SlotRef) -> Result<(), Error> {
        let cap = self.cap(frame)?.ok_or(Error::EmptySlot)?;
        if cap.kind != Kind::Frame {
            return Err(Error::WrongKind);
        }
        if !cap.rights.contains(Rights::WRITE) {
            return Err(Error::NoRights);
        }
        let o = self.obj_mut(cap.obj)?;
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

    /// Bind an ExecGrant to one address space, once. Afterwards it allows
    /// executable mappings only there, and there also of frames that are
    /// not sealed.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights` (needs the write
    /// right on both), `BadArgument` (already bound).
    pub fn bind_grant(&mut self, grant: SlotRef, space: SlotRef) -> Result<(), Error> {
        let gcap = self.cap(grant)?.ok_or(Error::EmptySlot)?;
        let scap = self.cap(space)?.ok_or(Error::EmptySlot)?;
        if gcap.kind != Kind::ExecGrant || scap.kind != Kind::AddressSpace {
            return Err(Error::WrongKind);
        }
        if !gcap.rights.contains(Rights::WRITE) || !scap.rights.contains(Rights::WRITE) {
            return Err(Error::NoRights);
        }
        let space_born = self.obj(scap.obj)?.born;
        let g = self.obj_mut(gcap.obj)?;
        if g.bound.is_some() {
            return Err(Error::BadArgument);
        }
        g.bound = Some((scap.obj, space_born));
        Ok(())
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
}
