//! The machine's I/O ports (kernel spec §7.4): one object, made at
//! boot, whose capabilities each have a range of ports for a badge.
//!
//! It is the one badge the kernel reads, and the one that may be set
//! more than once, each time to a range inside the one before. What
//! that asks is said here, for `derivable`, which is the one place
//! where a capability gets a badge, and for the sweep. The access
//! itself is the trap code's to make: which ports the kernel keeps for
//! itself is the hardware layer's to know.

use crate::kernel::{Kernel, SlotName, Stop};
use crate::mem::Mem;
use columen_abi::ports::{Ports, Width};
use columen_abi::{Error, ObjectType, Rights};

/// The badge of a capability made at boot: every port, for the
/// capability to the ports, and none for every other.
pub(crate) fn boot_badge(kind: ObjectType) -> u64 {
    match kind {
        ObjectType::IoPorts => Ports::ALL.raw(),
        _ => 0,
    }
}

/// Whether a capability of this kind with the badge `old` may be
/// minted one with the badge `new`, which is not nought.
///
/// # Errors
/// `BadArgument` for a range of ports that is none or not inside the
/// old one; `NotBadgeable` for a kind that has no badges, and for a
/// badge already set.
pub(crate) fn may_badge(kind: ObjectType, old: u64, new: u64) -> Result<(), Error> {
    match kind {
        ObjectType::IoPorts => match (Ports::from_raw(old), Ports::from_raw(new)) {
            (Some(old), Some(new)) if old.holds(new) => Ok(()),
            _ => Err(Error::BadArgument),
        },
        ObjectType::Endpoint | ObjectType::Notification if old == 0 => Ok(()),
        _ => Err(Error::NotBadgeable),
    }
}

/// Whether a capability of this kind can have this badge at all.
#[cfg(any(test, feature = "checking"))]
pub(crate) fn badge_stands(kind: ObjectType, badge: u64) -> bool {
    match kind {
        ObjectType::IoPorts => Ports::from_raw(badge).is_some(),
        ObjectType::Endpoint | ObjectType::Notification => true,
        _ => badge == 0,
    }
}

/// Whether a copy with the badge `below` can lie under one with the
/// badge `above`.
#[cfg(any(test, feature = "checking"))]
pub(crate) fn badge_follows(kind: ObjectType, above: u64, below: u64) -> bool {
    match kind {
        ObjectType::IoPorts => {
            above == below || (below != 0 && may_badge(kind, above, below).is_ok())
        }
        _ => above == 0 || above == below,
    }
}

impl<M: Mem> Kernel<M> {
    /// The access of `width` bytes at `port`, if the capability in
    /// `ports` lets it be made: every port it touches is in the range,
    /// and the capability has the read right, or the write right for
    /// an access that writes.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`;
    /// `BadArgument` for a width that is none, and for a port outside
    /// the range or past the last.
    pub fn may_reach_ports(
        &self,
        ports: SlotName,
        (port, width): (u64, u64),
        writes: bool,
    ) -> Result<(u16, Width), Stop> {
        let right = if writes { Rights::WRITE } else { Rights::READ };
        self.held(ports, ObjectType::IoPorts, right)?;
        let badge = self.validate(ports)?.badge(&self.mem)?;
        let range = Ports::from_raw(badge).ok_or(Error::BadArgument)?;
        let port = u16::try_from(port).map_err(|_| Error::BadArgument)?;
        let width = u8::try_from(width)
            .ok()
            .and_then(Width::from_raw)
            .ok_or(Error::BadArgument)?;
        match width.at(port) {
            Some(touched) if range.holds(touched) => Ok((port, width)),
            _ => Err(Error::BadArgument.into()),
        }
    }
}
