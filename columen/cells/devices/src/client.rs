//! A driver's side of the calls.

use crate::calls::{CLAIM, CONFIG, DONE, INTERRUPT, REGISTERS, STRAYS, TRANSFERS};
use crate::Strays;
use columen_abi::{ObjectType, SlotAddr, Taking};
use columen_rt::cap::{Cap, DmaDomain, Frame, IrqHandler, Kernel};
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
    /// Where it is ([`columen_supervisor::devices::place_of`]).
    pub place: u64,
}

/// A piece of its registers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Piece {
    /// Which of its ranges it is of.
    pub range: u64,
    /// From which byte of that.
    pub from: u64,
    /// How many bytes, as a power of two.
    pub bits: u8,
    /// The frame, to be mapped.
    pub frame: Cap<Frame>,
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
        into: Option<(SlotAddr, ObjectType)>,
        now: u64,
    ) -> Result<[u64; 6], No> {
        let buffer = k.buffer.ok_or(No::Call(Error::NoBuffer))?;
        // Nothing but what was asked for.
        let (slots, kinds) = into.map_or((0, 0), |(_, kind)| (1, 1 << kind.raw()));
        let into = into.map(|(slot, _)| slot);
        let into = into.as_slice();
        let taking = Taking::new(slots, false, false, kinds);
        let taking = taking.ok_or(No::Call(Error::TooLong))?;
        buffer.take_into(into, taking).map_err(No::Call)?;
        let message = Message {
            label,
            words,
            caps: &[],
        };
        let until = now.saturating_add(self.0.patience);
        let answer = ipc::call(k, self.0.way, &message, until);
        // The slot is full now, or another's to use: no later message is
        // to name it.
        let nothing = Taking::new(0, false, false, 0).ok_or(No::Call(Error::TooLong))?;
        buffer.take_into(&[], nothing).map_err(No::Call)?;
        let answer = answer.map_err(No::Call)?;
        (answer.label == DONE)
            .then_some(answer.first)
            .ok_or(No::Refused)
    }

    /// The driver's own device.
    ///
    /// # Errors
    /// [`No::Refused`] if it has none.
    pub fn claim<G: Gate>(self, k: &Kernel<'_, G>, now: u64) -> Result<Device, No> {
        let [ids, class, ranges, interrupts, place, ..] = self.ask(k, CLAIM, &[], None, now)?;
        Ok(Device {
            ids,
            class,
            ranges,
            interrupts,
            place,
        })
    }

    /// Four bytes of its configuration space.
    ///
    /// # Errors
    /// [`No::Refused`] if it has none, or `at` is no multiple of four in
    /// it.
    pub fn config<G: Gate>(self, k: &Kernel<'_, G>, at: u16, now: u64) -> Result<u32, No> {
        let [word, ..] = self.ask(k, CONFIG, &[at.into()], None, now)?;
        u32::try_from(word).map_err(|_| No::Refused)
    }

    /// The `n`th piece of its registers, whose frame comes into the empty
    /// slot `into`.
    ///
    /// # Errors
    /// [`No::Refused`] if it has none, or not so many.
    pub fn registers<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        n: u64,
        into: SlotAddr,
        now: u64,
    ) -> Result<Piece, No> {
        let [range, from, bits, ..] =
            self.ask(k, REGISTERS, &[n], Some((into, ObjectType::Frame)), now)?;
        Ok(Piece {
            range,
            from,
            bits: u8::try_from(bits).map_err(|_| No::Refused)?,
            frame: Cap::at(into),
        })
    }

    /// The `n`th interrupt of it, whose handler comes into the empty slot
    /// `into`: a notification has to be set before it is any use, and each
    /// arrival has to be answered.
    ///
    /// # Errors
    /// [`No::Refused`] if it has none, or not so many, or the plan allows
    /// it fewer.
    pub fn interrupt<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        n: u8,
        into: SlotAddr,
        now: u64,
    ) -> Result<Cap<IrqHandler>, No> {
        let kind = (into, ObjectType::IrqHandler);
        let _ = self.ask(k, INTERRUPT, &[n.into()], Some(kind), now)?;
        Ok(Cap::at(into))
    }

    /// The domain that its device reaches memory through from now on, into
    /// the empty slot `into`: for [`crate::reach::Reach`]. The device has
    /// to be at rest, or stopped by the driver.
    ///
    /// # Errors
    /// [`No::Refused`] if it has none, or the plan does not say that its
    /// device may.
    pub fn transfers<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        into: SlotAddr,
        now: u64,
    ) -> Result<Cap<DmaDomain>, No> {
        let kind = (into, ObjectType::DmaDomain);
        let _ = self.ask(k, TRANSFERS, &[], Some(kind), now)?;
        Ok(Cap::at(into))
    }

    /// What its device wanted to reach and may not, since the last time
    /// this was asked.
    ///
    /// # Errors
    /// [`No::Refused`] if it has no [`Self::transfers`].
    pub fn strays<G: Gate>(self, k: &Kernel<'_, G>, now: u64) -> Result<Strays, No> {
        let [count, address, how, ..] = self.ask(k, STRAYS, &[], None, now)?;
        Ok(Strays {
            count,
            address,
            how,
        })
    }
}
