//! A driver's side of the calls.

use crate::calls::{CLAIM, CONFIG, DONE};
use columen_abi::Taking;
use columen_rt::cap::Kernel;
use columen_rt::ipc::{self, Message};
use columen_rt::start::Service;
use columen_rt::{Error, Gate};

/// Why the driver has no answer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum No {
    /// The call itself failed.
    Call(Error),
    /// [`crate::calls::REFUSED`], or an answer this does not know.
    Refused,
}

/// What a driver's device says it is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Device {
    /// Its vendor, and above bit 16 the vendor's number for it.
    pub ids: u64,
    /// Its revision, and above bit 8 its class.
    pub class: u64,
    /// A bit for each of its ranges of registers.
    pub ranges: u64,
    /// How many interrupts it can send.
    pub interrupts: u64,
}

/// A driver's way to the device manager.
#[derive(Clone, Copy, Debug)]
pub struct Devices(pub Service);

impl Devices {
    fn ask<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        label: u16,
        words: &[u64],
        now: u64,
    ) -> Result<[u64; 6], No> {
        // No answer brings a capability.
        let buffer = k.buffer.ok_or(No::Call(Error::NoBuffer))?;
        let nothing = Taking::new(0, false, false, 0).ok_or(No::Call(Error::TooLong))?;
        buffer.take_into(&[], nothing).map_err(No::Call)?;
        let message = Message {
            label,
            words,
            caps: &[],
        };
        let until = now.saturating_add(self.0.patience);
        let answer = ipc::call(k, self.0.way, &message, until).map_err(No::Call)?;
        (answer.label == DONE)
            .then_some(answer.first)
            .ok_or(No::Refused)
    }

    /// The driver's own device.
    ///
    /// # Errors
    /// [`No::Refused`] if it has none.
    pub fn claim<G: Gate>(self, k: &Kernel<'_, G>, now: u64) -> Result<Device, No> {
        let [ids, class, ranges, interrupts, ..] = self.ask(k, CLAIM, &[], now)?;
        Ok(Device {
            ids,
            class,
            ranges,
            interrupts,
        })
    }

    /// Four bytes of its configuration space.
    ///
    /// # Errors
    /// [`No::Refused`] if it has none, or `at` is no multiple of four in
    /// it.
    pub fn config<G: Gate>(self, k: &Kernel<'_, G>, at: u16, now: u64) -> Result<u32, No> {
        let [word, ..] = self.ask(k, CONFIG, &[at.into()], now)?;
        u32::try_from(word).map_err(|_| No::Refused)
    }
}
