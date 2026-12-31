//! The device box (docs/spec/columen-devices.md §2): a CNode with
//! everything the kernel gave the root task for devices, which the
//! supervisor has put into the cell that manages them, and which it never
//! has in its own hands.
//!
//! The manager gets a capability to the box that only lets it use what is
//! inside. What it makes of that hangs below the box's own capabilities,
//! so that the root task takes everything back by them, whatever the
//! manager did and whether or not it runs.

use crate::grants::remove;
use crate::supervisor::ASKER;
use columen_abi::boot::{Config, Device, Function, Group, Identity, Info};
use columen_abi::{Error as Status, Rights, SlotAddr};
use columen_devices::contents;
use columen_loader::client::{Asker, No};
use columen_rt::cap::{CNode, Cap, Frame, IommuControl, IrqControl, Kernel};
use columen_rt::memory::Untypeds;
use columen_rt::record::Given;
use columen_rt::slots::Slots;
use columen_rt::window::Fill;
use columen_rt::{Error, Gate};

include!(concat!(env!("OUT_DIR"), "/DEVICES_HASH.rs"));

/// The box.
#[derive(Clone, Copy, Debug)]
pub struct DeviceBox {
    /// The root task's CNode.
    root: Cap<CNode>,
    /// The slot of the box in it.
    index: u32,
    /// An empty slot in it, for a way into the cell that gets the box.
    hand: u32,
    /// How many of the box's slots are in use, the kernel's own with them.
    used: u32,
    /// Whether the machine has more devices than there is room for. There
    /// is nothing but the pages in the box then, which say so.
    pub too_many: bool,
    /// Whether somebody may have it.
    out: bool,
    /// The way to the loader, once that is started.
    pub loader: Option<Asker>,
    /// Which file a cell must be made of to get it. Without one, none
    /// gets it.
    pub file: Option<[u8; 32]>,
}

/// An error of the loader's client as one of the runtime's.
fn no(e: No) -> Error {
    match e {
        No::Call(e) => e,
        No::Limit => Error::Kernel(Status::NoMemory),
        No::Refused => Error::BadAnswer(columen_loader::calls::REFUSED.into()),
        _ => Error::BadAnswer(columen_loader::calls::FAILED.into()),
    }
}

impl DeviceBox {
    /// None, for a test of something else.
    #[cfg(test)]
    pub(crate) const fn nowhere() -> DeviceBox {
        DeviceBox {
            root: Cap::at(SlotAddr::root(0)),
            index: 0,
            hand: 0,
            used: 0,
            too_many: false,
            out: false,
            loader: None,
            file: None,
        }
    }

    /// Make it, in the first of these two empty slots, and put a copy of each thing the kernel gave for devices
    /// in it. What the kernel has mapped for itself, or for nobody's
    /// function, stays outside.
    ///
    /// # Errors
    /// [`Error::NoSlot`]; the kernel's.
    pub fn pack<G: Gate, const N: usize>(
        k: &Kernel<'_, G>,
        (root, iommu, irq): (Cap<CNode>, Cap<IommuControl>, Cap<IrqControl>),
        (info, hz): (&Info<'_>, u64),
        (index, hand): (u32, u32),
        (memory, fill): (&Untypeds<N>, &mut impl Fill),
    ) -> Result<DeviceBox, Error> {
        let functions = || info.entries::<Function>();
        let configs = || info.entries::<Config>();
        let is = |d: &Device| matches!(d.of, Identity::Pci { .. });
        let devices = || info.entries::<Device>().filter(is);

        let words = contents::write(
            hz,
            functions(),
            info.entries::<Group>(),
            configs(),
            devices(),
        );
        let mut bytes = [0u8; contents::WORDS * 8];
        for (to, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(words) {
            *to = word.to_le_bytes();
        }
        let with = |used| DeviceBox {
            root,
            index,
            hand,
            used,
            too_many: false,
            out: false,
            loader: None,
            file: DEVICES_HASH,
        };
        let cnode: Cap<CNode> = memory.make_at(k, SlotAddr::root(index), contents::SLOT_BITS)?;
        // The pages come into the first slot there is.
        let slots = Slots::<2>::of_cnode(index, contents::SLOT_BITS);
        let mut slots = slots.ok_or(Error::NoSlot)?;
        let pages = fill.frame(memory, &mut slots, contents::PAGES_BITS, &bytes)?;
        if SlotAddr::within(index, contents::CONTENTS) != Some(pages.slot()) {
            return Err(Error::NoSlot);
        }
        pages.seal(k)?;

        if !contents::is_all(&words) {
            return Ok(DeviceBox {
                too_many: true,
                ..with(contents::IOMMU)
            });
        }
        cnode.copy_owner(k, iommu.slot(), contents::IOMMU, Rights::ALL)?;
        cnode.copy_owner(k, irq.slot(), contents::IRQ, Rights::ALL)?;
        cnode.copy_owner(k, pages.slot(), contents::FRESH, Rights::ALL)?;
        // In the order that the pages have them in.
        let all = configs()
            .map(|c| c.slot)
            .chain(devices().map(|d| d.slot))
            .take(contents::MOST_RANGES);
        let mut used = contents::RANGES;
        for from in all {
            cnode.copy_owner(k, SlotAddr::root(from), used, Rights::ALL)?;
            used = used.saturating_add(1);
        }
        Ok(with(used))
    }

    /// Put it into the supervisor's cell `cell`, if that has this account
    /// and is made of the right file. Nobody else has it then. The same
    /// again if that is done already.
    ///
    /// # Errors
    /// [`Error::BadAnswer`] if it is not such a cell; the calls'. Nobody
    /// has it then, but for the errors of [`DeviceBox::take`].
    pub fn give<G: Gate>(
        &mut self,
        k: &Kernel<'_, G>,
        (cell, account): (u64, u64),
        deadline: u64,
    ) -> Result<(), Error> {
        self.take(k)?;
        let refused = Error::BadAnswer(columen_loader::calls::REFUSED.into());
        let (loader, file) = (self.loader.ok_or(refused)?, self.file.ok_or(refused)?);
        // An answer that came too late may have left something.
        self.empty_hand(k)?;
        let into = SlotAddr::root(self.hand);
        let what = (Given::DeviceBox, &file);
        let opened = loader.open(k, (ASKER, cell, account), what, into, deadline);
        let put = opened.map_err(no).and_then(|slot| {
            self.out = true;
            let theirs: Cap<CNode> = Cap::at(into);
            theirs.copy(k, SlotAddr::root(self.index), slot, Rights::READ)
        });
        // The way into that cell goes, whatever came of it.
        self.empty_hand(k)?;
        put
    }

    fn empty_hand<G: Gate>(&self, k: &Kernel<'_, G>) -> Result<(), Error> {
        match remove(k, || self.root.delete(k, self.hand)) {
            Err(Error::Kernel(Status::EmptySlot)) => Ok(()),
            other => other,
        }
    }

    /// Take it back, with everything that was made of what is in it.
    ///
    /// # Errors
    /// The kernel's. It can be tried again, and is before anybody else
    /// gets it.
    pub fn take<G: Gate>(&mut self, k: &Kernel<'_, G>) -> Result<(), Error> {
        if !self.out {
            return Ok(());
        }
        // First nobody reaches into it, so that nothing new is made.
        remove(k, || self.root.revoke(k, self.index))?;
        let cnode: Cap<CNode> = Cap::at(SlotAddr::root(self.index));
        for slot in contents::CONTENTS..self.used {
            match remove(k, || cnode.revoke(k, slot)) {
                // It went with the pages it is a copy of: from now on a
                // device may have had a driver.
                Err(Error::Kernel(Status::EmptySlot)) if slot == contents::FRESH => {}
                other => other?,
            }
        }
        // It was mapped by the box's own capability.
        let pages = SlotAddr::within(self.index, contents::CONTENTS).ok_or(Error::NoSlot)?;
        let pages: Cap<Frame> = Cap::at(pages);
        match remove(k, || pages.unmap(k)) {
            Ok(()) | Err(Error::Kernel(Status::NotMapped)) => {}
            Err(e) => return Err(e),
        }
        self.out = false;
        Ok(())
    }
}
