//! A virtio block device as a [`Drive`].

use crate::block::Requests;
use crate::pci::{Device, Is, Registers};
use crate::queue::Shared;
use crate::{Data, Do, Drive, Wrong};

/// The machine's part in it.
pub trait Machine {
    /// What was written before is there for the device before what is
    /// written after, and the same for what is read.
    fn order(&self);
    /// A request begins: it has so long, and no longer.
    fn begins(&mut self);
    /// Wait for the device's interrupt, or whatever else may have come:
    /// that is a hint. `false` once the request had its time.
    fn waits(&mut self) -> bool;
}

/// The disk.
#[derive(Debug)]
pub struct Disk<R, S, M> {
    /// The device.
    pub device: Device<R>,
    /// Its requests.
    pub requests: Requests<S>,
    /// What it is.
    pub is: Is,
    /// Whatever it runs on.
    pub machine: M,
    /// A flush has failed. See [`Drive::does`].
    pub refused: bool,
}

impl<R: Registers, S: Shared, M: Machine> Drive for Disk<R, S, M> {
    fn sectors(&self) -> u64 {
        self.is.sectors
    }

    fn is_read_only(&self) -> bool {
        self.is.read_only
    }

    fn does(&mut self, what: Do, sector: u64, mut data: Data<'_>) -> Result<(), Wrong> {
        if what == Do::Flush && !self.is.keeps {
            return Ok(());
        }
        if what == Do::Flush {
            if self.refused {
                return Err(Wrong::Failed);
            }
            // Until it is done.
            self.refused = true;
        }
        self.machine.begins();
        let Disk {
            requests, machine, ..
        } = self;
        requests.start(&|| machine.order(), (what, sector), &data)?;
        self.device.ring().ok_or(Wrong::Broken)?;
        loop {
            // It is looked at once more when the time is over.
            let more = self.machine.waits();
            let machine = &self.machine;
            if self.requests.finish(&|| machine.order(), what, &mut data)? {
                if what == Do::Flush {
                    self.refused = false;
                }
                return Ok(());
            }
            if !self.device.goes() {
                return Err(Wrong::Lost);
            }
            if !more {
                return Err(Wrong::Late);
            }
        }
    }
}
