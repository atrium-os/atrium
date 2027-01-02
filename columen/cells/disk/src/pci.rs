//! How a virtio block device on PCI is begun.

use crate::queue::Queue;
use crate::SECTOR;
use columen_virtio::long;
use columen_virtio::pci;
pub use columen_virtio::pci::{Lacks, Places, Registers};

/// The features.
const READ_ONLY: u64 = 1 << 5;
const BLOCK_SIZE: u64 = 1 << 6;
const FLUSH: u64 = 1 << 9;

/// What the device is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Is {
    /// How many sectors it has.
    pub sectors: u64,
    /// It can't be written.
    pub read_only: bool,
    /// It may keep what was written for a while, until it is flushed.
    pub keeps: bool,
}

/// A device that goes.
#[derive(Debug)]
pub struct Device<R>(pci::Device<R>);

impl<R: Registers> Device<R> {
    /// Begin the device, which is at rest, with one queue whose parts it
    /// reaches at the places that `reaches` says, and its interrupt 0.
    ///
    /// # Errors
    /// What it lacks. It does nothing then.
    pub fn begin(
        registers: R,
        places: Places,
        reaches: [u64; 3],
    ) -> Result<(Device<R>, Queue, Is), Lacks> {
        let begun = pci::Device::begin(registers, places, |begins| {
            let has = begins.offers();
            begins.agree(READ_ONLY | BLOCK_SIZE | FLUSH)?;
            let (sectors, block) = begins.own(|own| {
                let block = match has & BLOCK_SIZE {
                    0 => 0,
                    _ => own.read32(20)?,
                };
                Ok((long([own.read32(0)?, own.read32(4)?]), block))
            })?;
            let most = u32::try_from(SECTOR).map_err(|_| Lacks::Blocks)?;
            if block > most {
                return Err(Lacks::Blocks);
            }
            let is = Is {
                sectors,
                read_only: has & READ_ONLY != 0,
                keeps: has & FLUSH != 0,
            };
            Ok((Queue(begins.queue(0, reaches, false)?), is))
        });
        let (device, (queue, is)) = begun?;
        Ok((Device(device), queue, is))
    }

    /// There is something in the queue.
    #[must_use]
    pub fn ring(&self) -> Option<()> {
        self.0.ring(0)
    }

    /// Whether it goes on.
    #[must_use]
    pub fn goes(&self) -> bool {
        self.0.goes()
    }
}
