//! Devices and the DMA domains they are attached to (hardware layer
//! design §5e, H5-7).
//!
//! A `Device` stands for one group of functions the machine cannot
//! tell apart. None is ever made from memory: the holder of the
//! IommuControl capability has the one for a group issued, by the
//! group's number, and there is one for a group at a time. A device
//! is attached to one DMA domain at most, and while it is attached
//! to none the IOMMU refuses everything it asks.
//!
//! - **Attaching needs both capabilities with the write right**: which
//!   device stands behind which domain is decided by whoever holds
//!   both.
//! - **A device and its domain let go of each other in one step,
//!   whichever goes first**: `detach`, the last capability to the
//!   device, or the last capability to the domain. A domain's devices
//!   are found by looking at the devices, of which there is a fixed
//!   number from boot; no list is kept.
//! - **Nothing here waits.** The time the IOMMU still remembers what
//!   a device was attached to belongs to the joined model, like the
//!   time a removed mapping lingers.

use crate::state::{Cap, Error, Kind, Obj, ObjId, Rights, SlotRef, State, EXEC_GRANT_BITS};

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// Give a freshly booted state `groups` devices, as the kernel
    /// finds them at boot: an object for each and its capability in
    /// the root CNode, in the free slots and objects furthest from
    /// the start.
    ///
    /// # Errors
    /// `BadArgument` if the tables have no room for them.
    pub fn with_groups(self, groups: usize) -> Result<Self, Error> {
        let mut s = self;
        for n in 0..groups {
            let id = (0..OBJS)
                .rev()
                .filter_map(|i| u16::try_from(i).ok().map(ObjId))
                .find(|id| s.obj(*id).is_ok_and(|o| o.kind.is_none()))
                .ok_or(Error::BadArgument)?;
            let slot = (0..CN)
                .rev()
                .filter_map(|i| u16::try_from(i).ok())
                .map(|index| SlotRef {
                    cnode: Self::ROOT_CNODE,
                    index,
                })
                .find(|slot| s.slot(*slot).is_ok_and(|x| x.cap.is_none()))
                .ok_or(Error::BadArgument)?;
            s.groups = s.groups.checked_add(1).ok_or(Error::BadArgument)?;
            let offset = u64::try_from(n)
                .ok()
                .and_then(|n| n.checked_shl(u32::from(EXEC_GRANT_BITS)))
                .ok_or(Error::BadArgument)?;
            *s.obj_mut(id)? = Obj {
                kind: Some(Kind::Device),
                base: (1u64 << 53) | offset,
                bits: EXEC_GRANT_BITS,
                caps: 1,
                zeroed: true,
                ..Obj::FREE
            };
            s.slot_mut(slot)?.cap = Some(Cap {
                obj: id,
                kind: Kind::Device,
                rights: Rights::ALL,
                badge: 0,
                bound: None,
                ticket: None,
            });
        }
        Ok(s)
    }

    /// The slot of the root CNode that holds the capability to device
    /// `n` of [`State::with_groups`], counted in the order they were
    /// made, for as long as nothing has moved it.
    pub fn group_slot(&self, n: usize) -> Option<SlotRef> {
        (0..CN)
            .rev()
            .filter_map(|i| u16::try_from(i).ok())
            .map(|index| SlotRef {
                cnode: Self::ROOT_CNODE,
                index,
            })
            .filter(|slot| {
                self.cap(*slot)
                    .ok()
                    .flatten()
                    .is_some_and(|c| c.kind == Kind::Device)
            })
            .nth(n)
    }

    /// A state whose machine has `groups` groups of devices and no
    /// `Device` issued yet.
    #[must_use]
    pub fn with_group_count(mut self, groups: u16) -> Self {
        self.groups = groups;
        self
    }

    /// The machine's doing, not a call: what stands between the
    /// devices of `group` and the others changed since boot (a
    /// device put in or taken out, a bridge set up anew), or is as
    /// it was again. The kernel learns of it only when it looks, at
    /// [`State::attach`].
    pub fn path_moved(&mut self, group: u16, moved: bool) {
        let bit = 1u64 << (group % 64);
        if let Some(word) = self.moved.get_mut(usize::from(group / 64)) {
            if moved {
                *word |= bit;
            } else {
                *word &= !bit;
            }
        }
    }

    /// Whether the path of `group` is not as it was at boot.
    #[must_use]
    pub fn path_has_moved(&self, group: u16) -> bool {
        self.moved
            .get(usize::from(group / 64))
            .is_some_and(|word| word & 1u64 << (group % 64) != 0)
    }

    /// Which group the object stands for, if it is a `Device`.
    pub fn group_of(&self, device: ObjId) -> Option<u16> {
        let o = self.obj(device).ok()?;
        if o.kind != Some(Kind::Device) {
            return None;
        }
        let offset = o.base.checked_sub(1u64 << 53)?;
        u16::try_from(offset.checked_shr(u32::from(EXEC_GRANT_BITS))?).ok()
    }

    /// Whether the capability in `control` may issue the `Device` of
    /// `group` now: the checks of [`State::issue_device`] that come
    /// before any of the slot it goes to.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights` for
    /// `control`; `BadArgument` for a group the machine does not
    /// have; `AlreadyMapped` while the group's device exists.
    pub fn may_issue(&self, control: SlotRef, group: u16) -> Result<(), Error> {
        self.written(control, Kind::IommuControl)?;
        if group >= self.groups {
            return Err(Error::BadArgument);
        }
        let issued = (0..OBJS)
            .filter_map(|i| u16::try_from(i).ok().map(ObjId))
            .any(|id| self.group_of(id) == Some(group));
        if issued {
            return Err(Error::AlreadyMapped);
        }
        Ok(())
    }

    /// `IommuControl.IssueDevice`: the `Device` of a group, into the
    /// empty slot `dst`. Needs the write right on the control
    /// capability. One for a group at a time: the next when the last
    /// capability to this one is gone.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights` for
    /// `control`; `BadArgument` for a group the machine does not
    /// have; `AlreadyMapped` while the group's device exists;
    /// `InvalidSlot`, `OccupiedSlot`, `RevokeInProgress` for `dst`;
    /// `NoObjects`.
    pub fn issue_device(
        &mut self,
        control: SlotRef,
        group: u16,
        dst: SlotRef,
    ) -> Result<(), Error> {
        self.may_issue(control, group)?;
        self.validate(dst)?;
        if self.slot(dst)?.cap.is_some() {
            return Err(Error::OccupiedSlot);
        }
        if self.blocked(dst.cnode)? {
            return Err(Error::RevokeInProgress);
        }
        let id = (0..OBJS)
            .filter_map(|i| u16::try_from(i).ok().map(ObjId))
            .find(|id| self.obj(*id).is_ok_and(|o| o.kind.is_none()))
            .ok_or(Error::NoObjects)?;
        let offset = u64::from(group)
            .checked_shl(u32::from(EXEC_GRANT_BITS))
            .ok_or(Error::Internal)?;
        let born = self.stamp()?;
        *self.obj_mut(id)? = Obj {
            kind: Some(Kind::Device),
            base: (1u64 << 53) | offset,
            bits: EXEC_GRANT_BITS,
            caps: 1,
            born,
            zeroed: true,
            ..Obj::FREE
        };
        let slot = self.slot_mut(dst)?;
        slot.cap = Some(Cap {
            obj: id,
            kind: Kind::Device,
            rights: Rights::ALL,
            badge: 0,
            bound: None,
            ticket: None,
        });
        slot.born = born;
        slot.depth = 0;
        Ok(())
    }

    /// `DmaDomain.Attach`: from now on what the device asks goes
    /// through the domain. Needs WRITE on both.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`;
    /// `AlreadyMapped` if the device is attached, to this domain or to
    /// another; then `PathChanged` if what stands between the
    /// device's group and the other devices is not as it was at boot
    /// ([`State::path_moved`]). Nothing changes on an error.
    pub fn attach(&mut self, domain: SlotRef, device: SlotRef) -> Result<(), Error> {
        let dcap = self.written(domain, Kind::DmaDomain)?;
        let vcap = self.written(device, Kind::Device)?;
        if self.obj(vcap.obj)?.attached.is_some() {
            return Err(Error::AlreadyMapped);
        }
        let group = self.group_of(vcap.obj).ok_or(Error::Internal)?;
        if self.path_has_moved(group) {
            return Err(Error::PathChanged);
        }
        let d = self.obj_mut(dcap.obj)?;
        d.devices = d.devices.checked_add(1).ok_or(Error::Internal)?;
        let born = d.born;
        self.obj_mut(vcap.obj)?.attached = Some((dcap.obj, born));
        Ok(())
    }

    /// `DmaDomain.Detach`: the device is blocked again. Needs WRITE on
    /// both.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`; `NotMapped`
    /// if the device is not attached to this domain.
    pub fn detach_from(&mut self, domain: SlotRef, device: SlotRef) -> Result<(), Error> {
        let dcap = self.written(domain, Kind::DmaDomain)?;
        let vcap = self.written(device, Kind::Device)?;
        let born = self.obj(dcap.obj)?.born;
        if self.obj(vcap.obj)?.attached != Some((dcap.obj, born)) {
            return Err(Error::NotMapped);
        }
        self.detach_device(vcap.obj)
    }

    /// The device lets go of its domain, if it has one, and the
    /// domain of it.
    pub(crate) fn detach_device(&mut self, device: ObjId) -> Result<(), Error> {
        let v = self.obj_mut(device)?;
        if v.kind != Some(Kind::Device) {
            return Err(Error::Internal);
        }
        let Some((domain, born)) = v.attached.take() else {
            return Ok(());
        };
        let d = self.obj_mut(domain)?;
        if d.kind != Some(Kind::DmaDomain) || d.born != born {
            return Err(Error::Internal);
        }
        d.devices = d.devices.checked_sub(1).ok_or(Error::Internal)?;
        Ok(())
    }

    /// The last capability to a domain is gone: every device attached
    /// to it is blocked again. One look at each object that can be a
    /// device, and there are as many as the machine has groups.
    pub(crate) fn detach_devices(&mut self, domain: ObjId) -> Result<(), Error> {
        let born = self.obj(domain)?.born;
        for i in 0..OBJS {
            let id = ObjId(u16::try_from(i).map_err(|_| Error::Internal)?);
            let o = self.obj(id)?;
            if o.kind == Some(Kind::Device) && o.attached == Some((domain, born)) {
                self.detach_device(id)?;
            }
        }
        if self.obj(domain)?.devices != 0 {
            return Err(Error::Internal);
        }
        Ok(())
    }

    /// The domain the device named by `device` is attached to.
    pub fn attached_to(&self, device: ObjId) -> Option<ObjId> {
        self.obj(device)
            .ok()
            .filter(|o| o.kind == Some(Kind::Device))
            .and_then(|o| o.attached)
            .map(|(domain, _)| domain)
    }

    /// How many devices are attached to the domain.
    pub fn devices_of(&self, domain: ObjId) -> Option<u32> {
        self.obj(domain)
            .ok()
            .filter(|o| o.kind == Some(Kind::DmaDomain))
            .map(|o| o.devices)
    }
}
