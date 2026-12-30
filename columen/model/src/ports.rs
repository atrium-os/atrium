//! The machine's I/O ports: a control object whose capabilities each
//! have a range of ports for a badge (kernel spec §7.4).
//!
//! A range is written here as the kernel's callers write it, the first
//! port in 16 bits and how many above them, and read without the ABI's
//! own code, which the kernel proper reads it with.

use crate::state::{Cap, Error, Kind, Obj, ObjId, Rights, SlotRef, State, EXEC_GRANT_BITS};

/// How many ports a machine has.
const PORTS: u64 = 65_536;

/// The badge of the capability made at boot: from port 0, all of them.
pub const EVERY_PORT: u64 = PORTS << 16;

/// The first port of the range a badge says and the first after it, or
/// nothing for a badge that says none.
pub(crate) fn range(badge: u64) -> Option<(u64, u64)> {
    let (first, count) = (badge % 65_536, badge / 65_536);
    let end = first.checked_add(count)?;
    (count >= 1 && end <= PORTS).then_some((first, end))
}

/// Whether both are ranges and every port of the second is one of the
/// first's.
pub(crate) fn narrower(wide: u64, narrow: u64) -> bool {
    match (range(wide), range(narrow)) {
        (Some((from, to)), Some((first, end))) => from <= first && end <= to,
        _ => false,
    }
}

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// Give a freshly booted state the I/O ports: the capability goes
    /// where the kernel puts it, into the free slot of the root CNode
    /// furthest from the start among those before the SchedControl's,
    /// the object into the free place furthest from the start.
    ///
    /// # Errors
    /// `BadArgument` if the tables have no room.
    pub fn with_io_ports(self) -> Result<Self, Error> {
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
        *s.obj_mut(id)? = Obj {
            kind: Some(Kind::IoPorts),
            base: (1u64 << 54) | (3u64 << 20),
            bits: EXEC_GRANT_BITS,
            caps: 1,
            zeroed: true,
            ..Obj::FREE
        };
        s.slot_mut(slot)?.cap = Some(Cap {
            obj: id,
            kind: Kind::IoPorts,
            rights: Rights::ALL,
            badge: EVERY_PORT,
            bound: None,
            ticket: None,
        });
        Ok(s)
    }

    /// The first slot of the root CNode with a capability to the ports.
    #[must_use]
    pub fn io_ports_slot(&self) -> Option<SlotRef> {
        (0..CN)
            .filter_map(|i| u16::try_from(i).ok())
            .map(|index| SlotRef {
                cnode: Self::ROOT_CNODE,
                index,
            })
            .find(|slot| {
                let cap = self.cap(*slot).ok().flatten();
                cap.is_some_and(|c| c.kind == Kind::IoPorts)
            })
    }

    /// Whether the capability in `ports` lets `width` bytes be read, or
    /// written, at the ports from `port` on.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`;
    /// `BadArgument` for a width that is none of 1, 2 and 4, and for a
    /// port outside the range.
    pub fn may_reach_ports(
        &self,
        ports: SlotRef,
        (port, width): (u64, u64),
        writes: bool,
    ) -> Result<(), Error> {
        let cap = self.cap(ports)?.ok_or(Error::EmptySlot)?;
        if cap.kind != Kind::IoPorts {
            return Err(Error::WrongKind);
        }
        let needs = if writes { Rights::WRITE } else { Rights::READ };
        if !cap.rights.contains(needs) {
            return Err(Error::NoRights);
        }
        let (first, end) = range(cap.badge).ok_or(Error::Internal)?;
        let after = port.checked_add(width).ok_or(Error::BadArgument)?;
        if !matches!(width, 1 | 2 | 4) || port < first || after > end {
            return Err(Error::BadArgument);
        }
        Ok(())
    }
}
