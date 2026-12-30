//! DMA domains (kernel spec §3.2, §3.6): what a device may reach.
//!
//! A DMA domain is an address space for a device: tables installed in
//! it with `MapTable`, frames mapped in it with `Map`, the same calls
//! and the same counts. Three things differ. Its tables are in the
//! IOMMU's format (`pte.rs`). A device's write counts against sealing
//! and execution like a processor's, in a count of its own. And nobody
//! makes a domain from memory alone: which device a domain stands in
//! front of is the root task's to decide, so making one needs the
//! IommuControl capability.

//!
//! Which devices a domain stands in front of is said with
//! `DmaDomain.Attach` and a capability to a Device object: one for
//! each group of devices the IOMMU can tell apart, issued by the
//! group's number to whoever holds the IommuControl capability. A
//! device is attached to one domain or to none, and to none it is
//! blocked. The IOMMU is told when the call's record is posted, and
//! the call is over when the IOMMU has answered.

use crate::handle::{CapWord, Header, NewHeader};
use crate::kernel::{has, GroupSet, Kernel, SlotName, Stop};
use crate::mem::{Fault, Mem};
use columen_abi::{Error, ObjectType, Rights};

impl<M: Mem> Kernel<M> {
    /// Make a DMA domain from the untyped memory named by the
    /// capability in `untyped`, in the empty slot `dst`.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind` and `NoRights` (needs
    /// the write right) for `control`; then as `retype`.
    pub fn make_dma_domain(
        &mut self,
        untyped: SlotName,
        control: SlotName,
        dst: SlotName,
    ) -> Result<(), Stop> {
        let cs = self.validate(control)?;
        let ccap = self
            .cap(cs)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        if ccap.kind != ObjectType::IommuControl {
            return Err(Error::WrongKind.into());
        }
        if !has(ccap.rights, Rights::WRITE) {
            return Err(Error::NoRights.into());
        }
        self.make_small(untyped, ObjectType::DmaDomain, dst)
    }

    /// `IommuControl.IssueDevice`: make the Device object of a group,
    /// and put the capability to it in the empty slot `dst`. One for
    /// a group at a time: the next when the last capability to this
    /// one is gone.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind` and `NoRights` (needs
    /// the write right) for `control`; `BadArgument` for a group the
    /// machine does not have; `AlreadyMapped` while the group's Device
    /// object exists; `Busy` while the IOMMU has yet to answer the last
    /// change of where the group stands; `InvalidSlot`, `OccupiedSlot` and
    /// `RevokeInProgress` for `dst`.
    pub fn issue_device(
        &mut self,
        control: SlotName,
        group: u16,
        dst: SlotName,
    ) -> Result<(), Stop> {
        self.written(control, ObjectType::IommuControl)?;
        let at = self
            .groups
            .and_then(|g| g.header_of(group))
            .ok_or(Error::BadArgument)?;
        if self.group(group)?.is_some() {
            return Err(Error::AlreadyMapped.into());
        }
        // The group's last device may be gone and the IOMMU not yet
        // have answered that: it would let the next one through to
        // where the last was attached (review finding C-H5-10).
        if self.told_waits(group)? {
            return Err(Error::Busy.into());
        }
        let slot = self.validate(dst)?;
        if !slot.is_empty(&self.mem)? {
            return Err(Error::OccupiedSlot.into());
        }
        if self.blocked(dst.cnode)? {
            return Err(Error::RevokeInProgress.into());
        }
        // Commit. Nothing below is refused. A Device object is its
        // header: there is nothing else to it.
        let born = self.stamp()?;
        let v = Header::create(
            &mut self.mem,
            self.keys,
            at,
            NewHeader {
                kind: ObjectType::Device,
                body: at,
                bits: columen_abi::OBJECT_HEADER_BITS,
                parent: None,
                born,
                device: false,
                zeroed: true,
            },
        )?;
        v.set_caps(&mut self.mem, 1)?;
        slot.fill(
            &mut self.mem,
            self.keys,
            CapWord {
                object: v,
                kind: ObjectType::Device,
                rights: Rights::ALL,
                zombie: false,
                revoking: false,
                device: None,
            },
            0,
            born,
        )?;
        Ok(())
    }

    /// `DmaDomain.Attach`: from now on what the device asks goes
    /// through the domain. Needs the write right on both.
    ///
    /// # Errors
    ///
    /// `stands` is asked, for the device's group, whether what stands
    /// between its devices and the others is still as it was found
    /// at boot (hardware layer design §5e, H5-14): the hardware layer
    /// reads that from the devices themselves. It is asked once, when
    /// nothing else refuses the call and before anything is changed,
    /// in the one step the call is.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`;
    /// `AlreadyMapped` if the device is attached, to this domain or to
    /// another; then `PathChanged` if `stands` says no. Nothing is
    /// changed on an error.
    pub fn attach(
        &mut self,
        domain: SlotName,
        device: SlotName,
        stands: impl FnOnce(u16) -> bool,
    ) -> Result<(), Stop> {
        let d = self.written(domain, ObjectType::DmaDomain)?.object;
        let v = self.written(device, ObjectType::Device)?.object;
        if v.attached(&self.mem, self.keys)?.is_some() {
            return Err(Error::AlreadyMapped.into());
        }
        let group = self.group_of(v)?;
        if !stands(group) {
            return Err(Error::PathChanged.into());
        }
        let n = d
            .devices(&self.mem)?
            .checked_add(1)
            .ok_or(Fault::Corrupt(d.at()))?;
        d.set_devices(&mut self.mem, n)?;
        v.set_attached(&mut self.mem, Some(d))?;
        self.change(v)?;
        Ok(())
    }

    /// `DmaDomain.Detach`: the device is blocked again. Needs the
    /// write right on both.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`; `NotMapped`
    /// if the device is not attached to this domain.
    pub fn detach_from(&mut self, domain: SlotName, device: SlotName) -> Result<(), Stop> {
        let d = self.written(domain, ObjectType::DmaDomain)?.object;
        let v = self.written(device, ObjectType::Device)?.object;
        if v.attached(&self.mem, self.keys)? != Some(d) {
            return Err(Error::NotMapped.into());
        }
        self.detach_device(v, true)?;
        Ok(())
    }

    /// The device lets go of its domain, if it has one, and the domain
    /// of it. A domain that `stays` and is left with no device is
    /// named in the record: the IOMMU forgets all of it now, because
    /// it is told nothing of a domain that stands in front of no
    /// device.
    pub(crate) fn detach_device(&mut self, v: Header, stays: bool) -> Result<(), Fault> {
        let Some(d) = v.attached(&self.mem, self.keys)? else {
            return Ok(());
        };
        let left = d
            .devices(&self.mem)?
            .checked_sub(1)
            .ok_or(Fault::Corrupt(d.at()))?;
        d.set_devices(&mut self.mem, left)?;
        v.set_attached(&mut self.mem, None)?;
        self.change(v)?;
        if stays && left == 0 {
            self.note_space(d)?;
        }
        Ok(())
    }

    /// The last capability to a domain is gone: every device attached
    /// to it is blocked again. One look at each group.
    pub(crate) fn detach_devices(&mut self, d: Header) -> Result<(), Fault> {
        let count = self.groups.map_or(0, |g| g.count);
        for n in 0..count {
            if let Some(v) = self.group(n)? {
                if v.attached(&self.mem, self.keys)? == Some(d) {
                    self.detach_device(v, false)?;
                }
            }
        }
        if d.devices(&self.mem)? != 0 {
            return Err(Fault::Corrupt(d.at()));
        }
        Ok(())
    }

    /// The top table of an address space or DMA domain is another, or
    /// none: for a domain, the IOMMU is told where each group attached
    /// to it stands now. One look at each group.
    pub(crate) fn top_changed(&mut self, d: Header) -> Result<(), Fault> {
        if d.devices(&self.mem)? == 0 {
            return Ok(());
        }
        let count = self.groups.map_or(0, |g| g.count);
        for n in 0..count {
            if let Some(v) = self.group(n)? {
                if v.attached(&self.mem, self.keys)? == Some(d) {
                    self.change(v)?;
                }
            }
        }
        Ok(())
    }

    /// The groups of devices attached to the domain, a bit each. One
    /// look at each group, and none for a domain with no device.
    pub(crate) fn groups_of(&self, d: Header) -> Result<GroupSet, Fault> {
        let mut set = GroupSet::default();
        if d.devices(&self.mem)? == 0 {
            return Ok(set);
        }
        let count = self.groups.map_or(0, |g| g.count);
        for n in 0..count {
            let Some(v) = self.group(n)? else { continue };
            if v.attached(&self.mem, self.keys)? == Some(d) {
                let bit = 1u64
                    .checked_shl(u32::from(n % 64))
                    .ok_or(Fault::Corrupt(d.at()))?;
                let word = set
                    .get_mut(usize::from(n / 64))
                    .ok_or(Fault::Corrupt(d.at()))?;
                *word |= bit;
            }
        }
        Ok(set)
    }

    /// The Device object of group `n`, while there is one.
    ///
    /// # Errors
    /// A fault if what is there is no Device object.
    pub fn group(&self, n: u16) -> Result<Option<Header>, Fault> {
        let Some(at) = self.groups.and_then(|g| g.header_of(n)) else {
            return Ok(None);
        };
        let Some(v) = Header::find(&self.mem, self.keys, at)? else {
            return Ok(None);
        };
        if v.kind(&self.mem)? != ObjectType::Device {
            return Err(Fault::Corrupt(at));
        }
        Ok(Some(v))
    }

    /// The group of the Device whose capability is named: for the
    /// questions its holder may ask of it (kernel spec §7.5). Needs
    /// the write right: the answer begins a count anew.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`.
    pub fn device_group(&self, device: SlotName) -> Result<u16, Stop> {
        let v = self.written(device, ObjectType::Device)?.object;
        Ok(self.group_of(v)?)
    }

    /// Which group a Device object is of.
    ///
    /// # Errors
    /// `Corrupt` if it is not at a group's place.
    pub fn group_of(&self, v: Header) -> Result<u16, Fault> {
        self.groups
            .and_then(|g| g.group_of(v.at()))
            .ok_or(Fault::Corrupt(v.at()))
    }

    /// Note that the call in progress changed what the device is
    /// attached to. Where no record is kept there is no IOMMU to tell.
    fn change(&mut self, v: Header) -> Result<(), Fault> {
        let n = self.group_of(v)?;
        if self.cores.is_none() {
            return Ok(());
        }
        let bit = 1u64
            .checked_shl(u32::from(n % 64))
            .ok_or(Fault::Corrupt(v.at()))?;
        let word = self
            .changed
            .get_mut(usize::from(n / 64))
            .ok_or(Fault::Corrupt(v.at()))?;
        *word |= bit;
        Ok(())
    }

    pub(crate) fn is_changed(&self, n: u16) -> bool {
        self.changed
            .get(usize::from(n / 64))
            .is_some_and(|w| w.checked_shr(u32::from(n % 64)).unwrap_or(0) & 1 == 1)
    }

    pub(crate) fn any_changed(&self) -> bool {
        self.changed.iter().any(|w| *w != 0)
    }
}
