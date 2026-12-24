//! The right to make memory executable (kernel spec §3.5; the model's
//! `frames.rs`).
//!
//! There is one ExecGrant object, made at boot, and three kinds of
//! capability to it. The unbound grant is the authority to vouch for
//! code: only its owner passes it on. A ticket is a child of it that
//! names one sealed frame, and runs that frame anywhere. A bound
//! capability is a child that names one address space, and runs there
//! what its holder could write. What a capability is, is written into
//! its slot when the slot is filled and is under the slot's check;
//! copies carry it, and nothing changes it afterwards.

use crate::handle::GrantFor;
use crate::kernel::{has, Kernel, SlotName, Stop};
use crate::mem::Mem;
use columen_abi::{Error, ObjectType, Rights};

impl<M: Mem> Kernel<M> {
    /// Vouch for a sealed frame: make, in the empty slot `dst`, a
    /// ticket for the frame named by the capability in `frame`, as a
    /// child of the unbound grant in `grant`.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`; `NoRights` without the
    /// read right on either, and for a grant that is bound or is itself
    /// a ticket; `NotSealed`; then as `copy`.
    pub fn endorse(&mut self, frame: SlotName, grant: SlotName, dst: SlotName) -> Result<(), Stop> {
        let fs = self.validate(frame)?;
        let fcap = self
            .cap(fs)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        let gs = self.validate(grant)?;
        let gcap = self
            .cap(gs)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        if fcap.kind != ObjectType::Frame || gcap.kind != ObjectType::ExecGrant {
            return Err(Error::WrongKind.into());
        }
        // A page the kernel publishes is never run, so nothing vouches
        // for it, whatever rights the capabilities have.
        if fcap.object.is_published(&self.mem)? {
            return Err(Error::WrongKind.into());
        }
        if !has(fcap.rights, Rights::READ)
            || !has(gcap.rights, Rights::READ)
            || gs.grant(&self.mem)?.is_some()
        {
            return Err(Error::NoRights.into());
        }
        let f = fcap.object;
        // What was checked is what will run: the frame can no longer
        // be written.
        // A device's memory never is: the device changes it.
        if fcap.device.is_some() || !f.is_sealed(&self.mem)? {
            return Err(Error::NotSealed.into());
        }
        let ticket = GrantFor::Frame {
            at: f.at().raw(),
            born: f.born(&self.mem)?,
        };
        self.derive(grant, dst, Rights::READ, None, Some(ticket))
    }

    /// Make, in the empty slot `dst`, a capability bound to the address
    /// space in `space`, as a child of the unbound grant in `grant`,
    /// which stays as it was. This is the owner's operation: a party
    /// that was handed a grant to use cannot turn it into the right to
    /// run code of its own making (review finding C4-2).
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`; `NoRights` without the
    /// write right and the owner's right on the grant, or the write
    /// right on the space; `BadArgument` for a grant that is bound or
    /// is a ticket; then as `copy`.
    pub fn bind_grant(
        &mut self,
        grant: SlotName,
        space: SlotName,
        dst: SlotName,
    ) -> Result<(), Stop> {
        let gs = self.validate(grant)?;
        let gcap = self
            .cap(gs)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        let ss = self.validate(space)?;
        let scap = self
            .cap(ss)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        if gcap.kind != ObjectType::ExecGrant || scap.kind != ObjectType::AddressSpace {
            return Err(Error::WrongKind.into());
        }
        if !has(gcap.rights, Rights::WRITE.union(Rights::REVOKE))
            || !has(scap.rights, Rights::WRITE)
        {
            return Err(Error::NoRights.into());
        }
        if gs.grant(&self.mem)?.is_some() {
            return Err(Error::BadArgument.into());
        }
        let bound = GrantFor::Space {
            at: scap.object.at().raw(),
            born: scap.object.born(&self.mem)?,
        };
        self.derive(grant, dst, Rights::READ, None, Some(bound))
    }
}
