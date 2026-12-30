//! What the supervisor and the device manager say to each other
//! (docs/spec/columen-devices.md §3, §5): which device belongs to which
//! instance. The manager believes nobody else about that.

use crate::calls::{BOX_DONE, GIVE_BOX, TAKE_BOX};
use columen_abi::Taking;
use columen_rt::cap::{Cap, Endpoint, Kernel};
use columen_rt::ipc::{self, Message};
use columen_rt::{Error, Gate};

/// The badge the supervisor asks with. No instance's number is as small.
pub const SUPERVISOR: u64 = 1;

/// The instance of this number is to have that device. Words: the number,
/// the device's vendor and number as [`Description::ids`] has them, and
/// which of several.
pub const EXPECT: u16 = 0x100;
/// That instance is to be ended: nothing is left to it. Word: its number.
/// Done too if it had nothing.
pub const LEAVE: u16 = 0x101;

/// The answer: done.
pub const DONE: u16 = 0;
/// The answer to what is no request, or if the device is another's still.
pub const REFUSED: u16 = 1;
/// The answer if there is no such device, or none that can be given to
/// anybody.
pub const ABSENT: u16 = 2;

/// Which device an entry of the plan is a driver of.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Description {
    /// Its vendor, and above bit 16 the vendor's number for it.
    pub ids: u32,
    /// Which of those that are the same, by where they are: from nought.
    pub which: u32,
}

/// What the manager said.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Expected {
    /// The instance can ask for it.
    Done,
    /// See [`ABSENT`].
    Absent,
}

/// The supervisor's way to the device manager.
#[derive(Clone, Copy, Debug)]
pub struct Devices(pub Cap<Endpoint>);

/// The supervisor's way to the root task, which has the device box.
#[derive(Clone, Copy, Debug)]
pub struct Above(pub Cap<Endpoint>);

impl Above {
    /// The supervisor's cell `cell` is to have the box. `account` is what
    /// the loader said of it when it was begun.
    ///
    /// # Errors
    /// The call's; [`Error::BadAnswer`] with any other answer.
    pub fn give_box<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        (cell, account): (u64, u64),
        deadline: u64,
    ) -> Result<(), Error> {
        self.ask(k, GIVE_BOX, &[cell, account], deadline)
    }

    /// Nobody is to have it.
    ///
    /// # Errors
    /// As [`Above::give_box`].
    pub fn take_box<G: Gate>(self, k: &Kernel<'_, G>, deadline: u64) -> Result<(), Error> {
        self.ask(k, TAKE_BOX, &[], deadline)
    }

    fn ask<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        label: u16,
        words: &[u64],
        deadline: u64,
    ) -> Result<(), Error> {
        match ask(k, self.0, (label, words), deadline)? {
            BOX_DONE => Ok(()),
            other => Err(Error::BadAnswer(other.into())),
        }
    }
}

impl Devices {
    /// This instance is to have that device.
    ///
    /// # Errors
    /// The call's; [`Error::BadAnswer`] with any other answer.
    pub fn expect<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        number: u64,
        device: Description,
        deadline: u64,
    ) -> Result<Expected, Error> {
        let words = [number, device.ids.into(), device.which.into()];
        match ask(k, self.0, (EXPECT, &words), deadline)? {
            DONE => Ok(Expected::Done),
            ABSENT => Ok(Expected::Absent),
            other => Err(Error::BadAnswer(other.into())),
        }
    }

    /// It is to have nothing any more.
    ///
    /// # Errors
    /// As [`Devices::expect`].
    pub fn leave<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        number: u64,
        deadline: u64,
    ) -> Result<(), Error> {
        match ask(k, self.0, (LEAVE, &[number]), deadline)? {
            DONE => Ok(()),
            other => Err(Error::BadAnswer(other.into())),
        }
    }
}

/// A call whose answer is its label.
fn ask<G: Gate>(
    k: &Kernel<'_, G>,
    to: Cap<Endpoint>,
    (label, words): (u16, &[u64]),
    deadline: u64,
) -> Result<u16, Error> {
    // No answer brings a capability.
    let buffer = k.buffer.ok_or(Error::NoBuffer)?;
    let nothing = Taking::new(0, false, false, 0).ok_or(Error::TooLong)?;
    buffer.take_into(&[], nothing)?;
    let caps = &[];
    let message = Message { label, words, caps };
    ipc::call(k, to, &message, deadline).map(|answer| answer.label)
}
