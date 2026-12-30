//! What a group of devices has while a driver has one of them: the
//! `Device`, handlers for its interrupts, the domain it reaches memory
//! through, and the handler that hears what it was refused.
//!
//! All of it is made from a block of the group's own, so that it goes at
//! once. Whatever fails half way is gone on with at the next call.

use crate::calls::{LOST, SILENT, WROTE};
use crate::{Strays, MOST_MESSAGES};
use columen_abi::{Error as Status, SlotAddr};
use columen_rt::cap::{CNode, Cap, Device, DmaDomain, Handler, IommuControl, IrqControl};
use columen_rt::cap::{IrqHandler, Kernel, Kind, Notification, Untyped};
use columen_rt::ipc::yield_now;
use columen_rt::memory::Untypeds;
use columen_rt::slots::Slots;
use columen_rt::{again, Error, Gate};

/// The memory for a group's handlers and its domain, as a power of two.
const BLOCK_BITS: u8 = 15;
/// What a handler takes of it, its header with it: one for each interrupt,
/// and the one for refusals.
const HANDLER: u32 = 512 + 64;
/// A domain with its header, the gap before it, and a notification.
const DOMAIN: u32 = 4 * 4096;
const _: () = assert!(MOST_MESSAGES == 16 && (16 + 1) * HANDLER + DOMAIN <= 1 << BLOCK_BITS);
/// The entry of a group's table that is none: it rings when the group is
/// refused something (kernel spec §7.5).
const REFUSALS: u64 = 64;
/// The core that the interrupts come to: the kernel's first.
const CORE: u32 = 0;
/// How often the kernel may put something off.
const TRIES: u32 = 10_000;

/// A group's.
#[derive(Clone, Copy, Debug)]
pub struct Group {
    /// Which it is.
    group: u16,
    /// The memory for what it has: it stays when that goes.
    block: u32,
    /// Whether anything may be left of it: else the row is free.
    used: bool,
    /// Its device.
    device: Option<u32>,
    /// Its domain, which its devices are behind once `reaches`; with a
    /// notification that nobody listens to and the handler that rings it,
    /// since the kernel counts refusals only while there is one.
    domain: Option<u32>,
    bell: Option<u32>,
    strays: Option<u32>,
    reaches: bool,
}

/// A handler: of which group, which one, and where.
#[derive(Clone, Copy, Debug)]
pub struct Bell {
    group: u16,
    n: u8,
    slot: u32,
}

/// What it is made with: slots for it are in a CNode in the program's
/// root one, where alone something can be taken back.
pub struct With<'w, 'k, G: Gate, const N: usize, const S: usize> {
    /// The way to the kernel.
    pub k: Kernel<'k, G>,
    /// The memory for the blocks.
    pub memory: &'w Untypeds<N>,
    /// The CNode, and its free slots.
    pub cnode: Cap<CNode>,
    /// See `cnode`.
    pub inside: &'w mut Slots<S>,
    /// Whatever hands out groups and domains, and handlers.
    pub iommu: Cap<IommuControl>,
    /// See `iommu`.
    pub irq: Cap<IrqControl>,
}

impl<G: Gate, const N: usize, const S: usize> With<'_, '_, G, N, S> {
    fn at(&self, slot: u32) -> Option<SlotAddr> {
        SlotAddr::within(self.cnode.slot().index(), slot)
    }

    /// What is in this slot, or else what `make` puts into one that is
    /// empty, if it does.
    fn one<K: Kind>(
        &mut self,
        slot: &mut Option<u32>,
        make: impl Fn(&Kernel<'_, G>, SlotAddr) -> Result<(), Error>,
    ) -> Option<Cap<K>> {
        if let Some(slot) = *slot {
            return Some(Cap::at(self.at(slot)?));
        }
        let (index, at) = self.inside.take()?;
        let k = &self.k;
        if again(TRIES, || make(k, at), || yield_now(k)).is_err() {
            self.inside.give_back(index);
            return None;
        }
        *slot = Some(index);
        Some(Cap::at(at))
    }

    /// Nothing is left below this one.
    fn revoke(&self, slot: u32) -> Option<()> {
        let k = &self.k;
        again(TRIES, || self.cnode.revoke(k, slot), || yield_now(k)).ok()
    }
}

/// The groups that have something, and all their handlers.
#[derive(Debug)]
pub struct Groups<'r> {
    /// A row for each group that has something at a time.
    pub groups: &'r mut [Option<Group>],
    /// A row for each handler.
    pub bells: &'r mut [Option<Bell>],
}

/// Done, or it was so before: from a call whose answer was not good.
fn once(done: Result<(), Error>, was: Status) -> Option<()> {
    let is = done.is_ok() || done == Err(Error::Kernel(was));
    is.then_some(())
}

impl Groups<'_> {
    /// The row of a group, with the memory for it and its device.
    fn group<G: Gate, const N: usize, const S: usize>(
        &mut self,
        with: &mut With<'_, '_, G, N, S>,
        group: u16,
    ) -> Option<(&mut Group, Cap<Untyped>, Cap<Device>)> {
        let is = |row: &Option<Group>| row.is_some_and(|row| row.used && row.group == group);
        let free = |row: &Option<Group>| row.is_none_or(|row| !row.used);
        let mut rows = self.groups.iter();
        let n = rows.position(is);
        let n = n.or_else(|| self.groups.iter().position(free))?;
        let place = self.groups.get_mut(n)?;
        let block = if let Some(row) = place {
            row.block
        } else {
            let made = with.memory.make(&with.k, with.inside, BLOCK_BITS);
            let made: Cap<Untyped> = made.ok()?;
            made.slot().index()
        };
        // Of a row that is not used all of these are none.
        let new = Group {
            group,
            block,
            used: true,
            device: None,
            domain: None,
            bell: None,
            strays: None,
            reaches: false,
        };
        let row = place.insert(place.filter(|row| row.used).unwrap_or(new));
        let iommu = with.iommu;
        let issue = |k: &Kernel<'_, G>, at| iommu.issue_device(k, group, at).map(drop);
        let device = with.one(&mut row.device, issue)?;
        Some((row, Cap::at(with.at(block)?), device))
    }

    /// Handler `n` of a group, in which slot it is. Asked for again, the
    /// same.
    pub fn handler<G: Gate, const N: usize, const S: usize>(
        &mut self,
        with: &mut With<'_, '_, G, N, S>,
        group: u16,
        n: u8,
    ) -> Option<u32> {
        let is = |bell: &&Bell| bell.group == group && bell.n == n;
        if let Some(bell) = self.bells.iter().flatten().find(is) {
            return Some(bell.slot);
        }
        let room = self.bells.iter().position(Option::is_none)?;
        let (_, memory, device) = self.group(with, group)?;
        let what = Handler {
            memory,
            device,
            first: n.into(),
            count: 1,
            core: CORE,
        };
        let irq = with.irq;
        let mut slot = None;
        let issue = |k: &Kernel<'_, G>, at| irq.issue_handler(k, what, at).map(drop);
        let _: Cap<IrqHandler> = with.one(&mut slot, issue)?;
        let slot = slot?;
        *self.bells.get_mut(room)? = Some(Bell { group, n, slot });
        Some(slot)
    }

    /// The domain of a group, in which slot it is, with its devices behind
    /// it. Asked for again, the same.
    pub fn domain<G: Gate, const N: usize, const S: usize>(
        &mut self,
        with: &mut With<'_, '_, G, N, S>,
        group: u16,
    ) -> Option<u32> {
        let (row, memory, device) = self.group(with, group)?;
        let (iommu, irq) = (with.iommu, with.irq);
        let make = |k: &Kernel<'_, G>, at| iommu.make_domain(k, memory, at).map(drop);
        let domain: Cap<DmaDomain> = with.one(&mut row.domain, make)?;
        if row.reaches {
            return row.domain;
        }
        let make = |k: &Kernel<'_, G>, at| {
            let from = Untypeds::of(memory, BLOCK_BITS);
            from.make_at::<Notification, _>(k, at, 0).map(drop)
        };
        let bell: Cap<Notification> = with.one(&mut row.bell, make)?;
        let what = Handler {
            memory,
            device,
            first: REFUSALS,
            count: 1,
            core: CORE,
        };
        let issue = |k: &Kernel<'_, G>, at| irq.issue_handler(k, what, at).map(drop);
        let strays: Cap<IrqHandler> = with.one(&mut row.strays, issue)?;
        // Neither is ever told of anything but these.
        let k = &with.k;
        let done = again(TRIES, || strays.set_notification(k, bell), || yield_now(k));
        once(done, Status::AlreadyBound)?;
        let done = again(TRIES, || domain.attach(k, device), || yield_now(k));
        once(done, Status::AlreadyMapped)?;
        row.reaches = true;
        row.domain
    }

    /// What a group was refused since this was last asked. Nothing if it
    /// has no domain.
    pub fn strays<G: Gate, const N: usize, const S: usize>(
        &mut self,
        with: &With<'_, '_, G, N, S>,
        group: u16,
    ) -> Option<Strays> {
        let is = |row: &&Group| row.used && row.group == group && row.reaches;
        let row = self.groups.iter().flatten().find(is)?;
        let device: Cap<Device> = Cap::at(with.at(row.device?)?);
        let said = device.refusals(&with.k).ok()?;
        // After a few that nobody acknowledged it says no more. If this
        // can't be done, what is asked next has not all there was.
        let strays: Cap<IrqHandler> = Cap::at(with.at(row.strays?)?);
        let lost = said.lost || strays.ack(&with.k).is_err();
        let bit = |is: bool, bit: u64| if is { bit } else { 0 };
        Some(Strays {
            count: said.count.into(),
            address: said.address,
            how: bit(said.write, WROTE) | bit(lost, LOST) | bit(said.silent, SILENT),
        })
    }

    /// A group has nothing any more: not the capabilities that a driver
    /// has either. To be asked again if that can't be done.
    pub fn silence<G: Gate, const N: usize, const S: usize>(
        &mut self,
        with: &mut With<'_, '_, G, N, S>,
        group: u16,
    ) -> Option<()> {
        let is = |row: &&mut Group| row.used && row.group == group;
        let Some(row) = self.groups.iter_mut().flatten().find(is) else {
            return Some(());
        };
        // First the device: with it the IOMMU lets go of the domain, and
        // its table says nothing for the group any more. A second try
        // finds what the first left.
        if let Some(slot) = row.device {
            with.revoke(slot)?;
            let k = &with.k;
            again(TRIES, || with.cnode.delete(k, slot), || yield_now(k)).ok()?;
            with.inside.give_back(slot);
            row.device = None;
        }
        // Then what was made for it, with every copy that a driver has.
        with.revoke(row.block)?;
        for bell in self.bells.iter_mut() {
            if let Some(bell) = bell.take_if(|bell| bell.group == group) {
                with.inside.give_back(bell.slot);
            }
        }
        for slot in [&mut row.domain, &mut row.bell, &mut row.strays] {
            if let Some(slot) = slot.take() {
                with.inside.give_back(slot);
            }
        }
        row.used = false;
        Some(())
    }
}

#[cfg(test)]
#[path = "groups_tests.rs"]
mod tests;
