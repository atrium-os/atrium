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
/// the device as [`Description::raw`] says it, and [`HAD_IT`] and
/// [`STOPS_IT`]. Answer: which device that is ([`place_of`]).
pub const EXPECT: u16 = 0x100;
/// That instance is to be ended: nothing is left to it. Word: its number.
/// Done too if it had nothing. Answer: how many times at least its device
/// was refused what it wanted to reach, and the last address.
pub const LEAVE: u16 = 0x101;

/// The number by which the manager knows the log, if it is to say what it
/// found.
pub const TO_LOG: u32 = 1;

/// The right a driver's badge has to have at the manager, to be told of
/// its device and be given what is of it.
pub const MAY_CLAIM: u32 = 1;

/// The answer: done.
pub const DONE: u16 = 0;
/// The answer to what is no request, or if the device is another's still.
pub const REFUSED: u16 = 1;
/// The answer if there is no such device, or none that can be given to
/// anybody.
pub const ABSENT: u16 = 2;
/// The answer if the device is being brought to rest: to be asked again.
pub const LATER: u16 = 3;

/// The entry had that very device last.
pub const HAD_IT: u64 = 1;
/// Its driver begins by stopping whatever the device still does, through
/// its registers.
pub const STOPS_IT: u64 = 2;
/// It may have its device reach memory.
pub const REACHES: u64 = 4;
/// From this bit on: how many interrupts the plan lets it have at most, as
/// eight bits.
pub const INTERRUPTS: u32 = 8;

/// A function of the PCI as a word: its segment, and in the lowest two
/// bytes its bus, device and function.
#[must_use]
pub fn place_of(segment: u16, number: u16) -> u64 {
    u64::from(segment) << 16 | u64::from(number)
}

/// Which device an entry of the plan is a driver of.
///
/// By how the machine names it: a machine may have devices that are on no
/// bus of this kind, which will be another way here.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Description {
    /// A function of the PCI, on whatever machine has that.
    Pci {
        /// Its vendor.
        vendor: u16,
        /// The vendor's number for it.
        device: u16,
        /// Which of those that are the same, by where they are: from
        /// nought.
        which: u32,
    },
    /// The function of the PCI at that place, if it is of this kind: for a
    /// machine whose devices are always at the same one. What a device
    /// says it is, it says itself; where it is, it can't choose.
    PciAt {
        /// Its vendor.
        vendor: u16,
        /// The vendor's number for it.
        device: u16,
        /// The segment.
        segment: u16,
        /// Its bus, device and function, as eight, five and three bits.
        number: u16,
    },
}

impl Description {
    /// As it is said in a message: which of these it is, and two words.
    #[must_use]
    pub fn raw(self) -> [u64; 3] {
        let ids = |vendor: u16, device: u16| u64::from(device) << 16 | u64::from(vendor);
        match self {
            Description::Pci {
                vendor,
                device,
                which,
            } => [PCI, ids(vendor, device), which.into()],
            Description::PciAt {
                vendor,
                device,
                segment,
                number,
            } => [PCI_AT, ids(vendor, device), place_of(segment, number)],
        }
    }

    /// Whether both may lead to one device: they have the same numbers.
    #[must_use]
    pub const fn may_be(self, other: Description) -> bool {
        const fn ids(of: Description) -> (u16, u16) {
            match of {
                Description::Pci { vendor, device, .. }
                | Description::PciAt { vendor, device, .. } => (vendor, device),
            }
        }
        let ((vendor, device), (v, d)) = (ids(self), ids(other));
        vendor == v && device == d
    }

    /// Whether they are the same. Two that are not may still lead to one
    /// device, which only the machine can tell.
    #[must_use]
    pub const fn is(self, other: Description) -> bool {
        match (self, other) {
            (
                Description::Pci {
                    vendor,
                    device,
                    which,
                },
                Description::Pci {
                    vendor: v,
                    device: d,
                    which: w,
                },
            ) => vendor == v && device == d && which == w,
            (
                Description::PciAt {
                    segment, number, ..
                },
                Description::PciAt {
                    segment: s,
                    number: n,
                    ..
                },
            ) => segment == s && number == n,
            _ => false,
        }
    }
}

/// The first word of a [`Description`] of a function of the PCI; the next
/// is its vendor and, above bit 16, the vendor's number for it, as its
/// configuration space has them.
pub const PCI: u64 = 1;
/// The first word of a [`Description::PciAt`]; the last is [`place_of`].
pub const PCI_AT: u64 = 2;

/// What the manager said.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Expected {
    /// The instance can ask for it: it is the one at this place.
    Done(u64),
    /// See [`LATER`].
    Later,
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
            (BOX_DONE, _) => Ok(()),
            (other, _) => Err(Error::BadAnswer(other.into())),
        }
    }
}

impl Devices {
    /// This instance is to have that device. `had`: [`HAD_IT`] and
    /// [`STOPS_IT`].
    ///
    /// # Errors
    /// The call's; [`Error::BadAnswer`] with any other answer.
    pub fn expect<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        number: u64,
        (device, had): (Description, u64),
        deadline: u64,
    ) -> Result<Expected, Error> {
        let [kind, what, which] = device.raw();
        let words = [number, kind, what, which, had];
        match ask(k, self.0, (EXPECT, &words), deadline)? {
            (DONE, [place, _]) => Ok(Expected::Done(place)),
            (ABSENT, _) => Ok(Expected::Absent),
            (LATER, _) => Ok(Expected::Later),
            (other, _) => Err(Error::BadAnswer(other.into())),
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
    ) -> Result<[u64; 2], Error> {
        match ask(k, self.0, (LEAVE, &[number]), deadline)? {
            (DONE, strays) => Ok(strays),
            (other, _) => Err(Error::BadAnswer(other.into())),
        }
    }
}

/// A call whose answer is its label and two words.
fn ask<G: Gate>(
    k: &Kernel<'_, G>,
    to: Cap<Endpoint>,
    (label, words): (u16, &[u64]),
    deadline: u64,
) -> Result<(u16, [u64; 2]), Error> {
    // No answer brings a capability.
    let buffer = k.buffer.ok_or(Error::NoBuffer)?;
    let nothing = Taking::new(0, false, false, 0).ok_or(Error::TooLong)?;
    buffer.take_into(&[], nothing)?;
    let caps = &[];
    let message = Message { label, words, caps };
    let answer = ipc::call(k, to, &message, deadline)?;
    let [one, two, ..] = answer.first;
    Ok((answer.label, [one, two]))
}
