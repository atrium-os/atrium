//! A virtio device on PCI (virtio 1.x, "Virtio Over PCI Bus"): where its
//! registers are, and how it is begun.

use crate::ring::Ring;
use crate::shorts;

/// The registers of a device, by the range and the place in it. Each is
/// reached by its own size, as the specification asks. Nothing where the
/// driver has none.
pub trait Registers {
    /// One byte.
    fn read8(&self, range: u8, at: u32) -> Option<u8>;
    /// Two bytes, at a multiple of two.
    fn read16(&self, range: u8, at: u32) -> Option<u16>;
    /// Four bytes, at a multiple of four.
    fn read32(&self, range: u8, at: u32) -> Option<u32>;
    /// See [`Registers::read8`].
    fn write8(&self, range: u8, at: u32, value: u8) -> Option<()>;
    /// See [`Registers::read16`].
    fn write16(&self, range: u8, at: u32, value: u16) -> Option<()>;
    /// See [`Registers::read32`].
    fn write32(&self, range: u8, at: u32, value: u32) -> Option<()>;
}

/// What keeps the device from being used.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lacks {
    /// Its configuration space does not say where its registers are, or
    /// they are where the driver has none.
    Registers,
    /// It does not come to its beginning.
    Reset,
    /// It is not of this version of virtio.
    Version,
    /// What it reaches would not go through the IOMMU.
    Guard,
    /// It does not take the features.
    Features,
    /// It has no queue that is large enough.
    Queue,
    /// It takes no interrupt.
    Interrupt,
    /// Its blocks are larger than the driver can do.
    Blocks,
    /// It has no address on the network, or none that one card can have.
    Address,
    /// The frames that it can send are too short.
    Frames,
    /// It says one thing and then another.
    Changes,
}

/// Where one structure is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct At {
    range: u8,
    from: u32,
    long: u32,
}

impl At {
    /// The place `at` in it, if so many bytes from there on are in it.
    fn place(self, at: u32, bytes: u32) -> Option<u32> {
        let end = at.checked_add(bytes)?;
        (end <= self.long).then(|| self.from.checked_add(at))?
    }
}

/// Where the registers are.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Places {
    common: At,
    notify: At,
    /// What the queue's number for that is multiplied with.
    each: u32,
    own: At,
}

/// The capability that a vendor may say anything in, and the kinds of
/// virtio's.
const VENDORS: u8 = 9;
const COMMON: u8 = 1;
const NOTIFY: u8 = 2;
const OWN: u8 = 4;
/// Capabilities are in the first 256 bytes, behind the header, and take
/// at least four.
const END: u32 = 0x100;
const FIRST: u32 = 0x40;
const MOST: usize = 48;

impl Places {
    /// Whether registers of this range are needed.
    #[must_use]
    pub const fn needs(&self, range: u8) -> bool {
        self.common.range == range || self.notify.range == range || self.own.range == range
    }

    /// By the configuration space, whose word at `at` is `word(at)`. The
    /// first of each kind is the one a driver is to take, if it can.
    #[must_use]
    pub fn find(word: impl Fn(u16) -> Option<u32>) -> Option<Places> {
        let word = |at: u32| word(u16::try_from(at).ok()?);
        let [_, status] = shorts(word(0x04)?);
        if status & 0x10 == 0 {
            return None;
        }
        let [mut at, ..] = word(0x34)?.to_le_bytes();
        let (mut common, mut notify, mut own) = (None, None, None);
        for _ in 0..MOST {
            let here = u32::from(at & !3);
            if here < FIRST {
                break;
            }
            let [id, next, bytes, kind] = word(here)?.to_le_bytes();
            at = next;
            let bytes = u32::from(bytes);
            let fits = here.checked_add(bytes).is_some_and(|end| end <= END);
            let least = if kind == NOTIFY { 20 } else { 16 };
            if id != VENDORS || !fits || bytes < least {
                continue;
            }
            let more = |n: u32| word(here.checked_add(n)?);
            let [range, ..] = more(4)?.to_le_bytes();
            let is = At {
                range,
                from: more(8)?,
                long: more(12)?,
            };
            // Others are for later versions, to be passed over.
            if range > 5 || !is.from.is_multiple_of(4) {
                continue;
            }
            match kind {
                COMMON => common = common.or(Some(is)),
                NOTIFY if notify.is_none() => notify = Some((is, more(16)?)),
                OWN => own = own.or(Some(is)),
                _ => {}
            }
        }
        let (notify, each) = notify?;
        Some(Places {
            common: common?,
            notify,
            each,
            own: own?,
        })
    }
}

/// The registers of the common structure.
mod common {
    pub const OFFERS_WHICH: u32 = 0x00;
    pub const OFFERS: u32 = 0x04;
    pub const TAKES_WHICH: u32 = 0x08;
    pub const TAKES: u32 = 0x0c;
    pub const CHANGES_RING: u32 = 0x10;
    pub const STATUS: u32 = 0x14;
    pub const GENERATION: u32 = 0x15;
    pub const QUEUE: u32 = 0x16;
    pub const SIZE: u32 = 0x18;
    pub const RINGS: u32 = 0x1a;
    pub const ON: u32 = 0x1c;
    pub const NOTIFY: u32 = 0x1e;
    /// Descriptors, offers and what is done: eight bytes each.
    pub const PLACES: u32 = 0x20;
}

/// Its status: seen, one that can drive it, the features are agreed on,
/// it goes.
const SEEN: u8 = 1;
const DRIVEN: u8 = 2;
const GOES: u8 = 4;
const AGREED: u8 = 8;
/// Its status: it needs a reset, or was given up.
const LOST: u8 = 0x40 | 0x80;
/// No interrupt.
const NONE: u16 = 0xffff;

/// The features that every device must have here: this version of virtio,
/// and that what it reaches goes through the IOMMU.
pub const VERSION_1: u64 = 1 << 32;
/// See [`VERSION_1`].
pub const GUARDED: u64 = 1 << 33;
/// The feature that [`Ring::listens`] goes by a number.
pub const EVENTS: u64 = 1 << 29;
/// The most queues that a driver uses here.
pub const QUEUES: usize = 2;

/// How often it is asked whether it has come to its beginning: it did
/// that before the driver had it.
const LOOKS: u32 = 10_000;

/// A device that goes.
#[derive(Debug)]
pub struct Device<R> {
    registers: R,
    places: Places,
    /// Where each queue's bell is.
    bells: [Option<u32>; QUEUES],
}

/// A way to the registers of one structure.
struct In<'r, R>(&'r R, At);

impl<R: Registers> In<'_, R> {
    fn read8(&self, at: u32) -> Result<u8, Lacks> {
        let read = |at| self.0.read8(self.1.range, at);
        self.1.place(at, 1).and_then(read).ok_or(Lacks::Registers)
    }

    fn read16(&self, at: u32) -> Result<u16, Lacks> {
        let read = |at| self.0.read16(self.1.range, at);
        self.1.place(at, 2).and_then(read).ok_or(Lacks::Registers)
    }

    fn read32(&self, at: u32) -> Result<u32, Lacks> {
        let read = |at| self.0.read32(self.1.range, at);
        self.1.place(at, 4).and_then(read).ok_or(Lacks::Registers)
    }

    fn write8(&self, at: u32, value: u8) -> Result<(), Lacks> {
        let write = |at| self.0.write8(self.1.range, at, value);
        self.1.place(at, 1).and_then(write).ok_or(Lacks::Registers)
    }

    fn write16(&self, at: u32, value: u16) -> Result<(), Lacks> {
        let write = |at| self.0.write16(self.1.range, at, value);
        self.1.place(at, 2).and_then(write).ok_or(Lacks::Registers)
    }

    fn write32(&self, at: u32, value: u32) -> Result<(), Lacks> {
        let write = |at| self.0.write32(self.1.range, at, value);
        self.1.place(at, 4).and_then(write).ok_or(Lacks::Registers)
    }
}

/// A device that is being begun.
pub struct Begins<'r, R> {
    registers: &'r R,
    places: Places,
    offers: u64,
    bells: [Option<u32>; QUEUES],
}

impl<R: Registers> Begins<'_, R> {
    fn all(&self) -> In<'_, R> {
        In(self.registers, self.places.common)
    }

    /// The features that it offers.
    #[must_use]
    pub const fn offers(&self) -> u64 {
        self.offers
    }

    /// Agree on these features of those that it offers, and the two that
    /// each must have.
    ///
    /// # Errors
    /// What it lacks.
    pub fn agree(&self, takes: u64) -> Result<(), Lacks> {
        let all = self.all();
        if self.offers & VERSION_1 == 0 {
            return Err(Lacks::Version);
        }
        if self.offers & GUARDED == 0 {
            return Err(Lacks::Guard);
        }
        let takes = self.offers & takes | VERSION_1 | GUARDED;
        for (which, takes) in (0..).zip(crate::halves(takes)) {
            all.write32(common::TAKES_WHICH, which)?;
            all.write32(common::TAKES, takes)?;
        }
        let agreed = SEEN | DRIVEN | AGREED;
        all.write8(common::STATUS, agreed)?;
        match all.read8(common::STATUS)? == agreed {
            true => Ok(()),
            false => Err(Lacks::Features),
        }
    }

    /// What `reads` finds in the device's own registers, all of it from
    /// between two changes.
    ///
    /// # Errors
    /// What it lacks, and as `reads`.
    pub fn own<T>(&self, reads: impl Fn(&Own<'_, R>) -> Result<T, Lacks>) -> Result<T, Lacks> {
        own(self.registers, self.places, reads)
    }

    /// The `n`th queue, whose parts are at these places for the device
    /// ([`Ring::parts`]), and which rings with interrupt 0. Once the
    /// features are agreed on.
    ///
    /// # Errors
    /// What it lacks.
    pub fn queue<const MOST: usize, const PARTS: usize>(
        &mut self,
        n: u16,
        reaches: [u64; 3],
        events: bool,
    ) -> Result<Ring<MOST, PARTS>, Lacks> {
        let all = self.all();
        all.write16(common::CHANGES_RING, NONE)?;
        all.write16(common::QUEUE, n)?;
        let ring = Ring::new(all.read16(common::SIZE)?, events).ok_or(Lacks::Queue)?;
        all.write16(common::SIZE, ring.size())?;
        all.write16(common::RINGS, 0)?;
        if all.read16(common::RINGS)? != 0 {
            return Err(Lacks::Interrupt);
        }
        for (at, place) in (common::PLACES..).step_by(8).zip(reaches) {
            let [low, high] = crate::halves(place);
            all.write32(at, low)?;
            all.write32(at.saturating_add(4), high)?;
        }
        let bell = u32::from(all.read16(common::NOTIFY)?);
        let bell = bell.checked_mul(self.places.each);
        let bell = bell.and_then(|at| self.places.notify.place(at, 2));
        let bell = bell.filter(|at| at.is_multiple_of(2));
        all.write16(common::ON, 1)?;
        let keeps = self.bells.get_mut(usize::from(n)).ok_or(Lacks::Queue)?;
        *keeps = Some(bell.ok_or(Lacks::Registers)?);
        Ok(ring)
    }
}

/// A way to the device's own registers.
pub struct Own<'r, R>(In<'r, R>);

impl<R: Registers> Own<'_, R> {
    /// The byte at `at`.
    ///
    /// # Errors
    /// [`Lacks::Registers`] if there is none.
    pub fn read8(&self, at: u32) -> Result<u8, Lacks> {
        self.0.read8(at)
    }

    /// The two bytes there. As [`Own::read8`].
    ///
    /// # Errors
    /// As there.
    pub fn read16(&self, at: u32) -> Result<u16, Lacks> {
        self.0.read16(at)
    }

    /// The four bytes there. As [`Own::read8`].
    ///
    /// # Errors
    /// As there.
    pub fn read32(&self, at: u32) -> Result<u32, Lacks> {
        self.0.read32(at)
    }
}

fn own<R: Registers, T>(
    registers: &R,
    places: Places,
    reads: impl Fn(&Own<'_, R>) -> Result<T, Lacks>,
) -> Result<T, Lacks> {
    let all = In(registers, places.common);
    for _ in 0..8 {
        let before = all.read8(common::GENERATION)?;
        let read = reads(&Own(In(registers, places.own)));
        if all.read8(common::GENERATION)? == before {
            return read;
        }
    }
    Err(Lacks::Changes)
}

impl<R: Registers> Device<R> {
    /// Begin the device, which is at rest: `with` agrees on the features,
    /// reads what the device says of itself and makes the queues. It goes
    /// once that is done.
    ///
    /// # Errors
    /// What it lacks. It does nothing then.
    pub fn begin<T>(
        registers: R,
        places: Places,
        with: impl FnOnce(&mut Begins<'_, R>) -> Result<T, Lacks>,
    ) -> Result<(Device<R>, T), Lacks> {
        let all = In(&registers, places.common);
        all.write8(common::STATUS, 0)?;
        let mut looks = 0u32;
        while all.read8(common::STATUS)? != 0 {
            looks = looks.checked_add(1).ok_or(Lacks::Reset)?;
            if looks > LOOKS {
                return Err(Lacks::Reset);
            }
        }
        all.write8(common::STATUS, SEEN)?;
        all.write8(common::STATUS, SEEN | DRIVEN)?;
        let begun = Self::goes_with(&registers, places, with);
        let (made, bells) = begun.inspect_err(|_| {
            // It is to be left alone.
            let _ = all.write8(common::STATUS, 0);
        })?;
        let device = Device {
            registers,
            places,
            bells,
        };
        Ok((device, made))
    }

    fn goes_with<T>(
        registers: &R,
        places: Places,
        with: impl FnOnce(&mut Begins<'_, R>) -> Result<T, Lacks>,
    ) -> Result<(T, [Option<u32>; QUEUES]), Lacks> {
        let all = In(registers, places.common);
        let offers = |which| {
            all.write32(common::OFFERS_WHICH, which)?;
            all.read32(common::OFFERS)
        };
        let mut begins = Begins {
            registers,
            places,
            offers: crate::long([offers(0)?, offers(1)?]),
            bells: [None; QUEUES],
        };
        let made = with(&mut begins)?;
        all.write8(common::STATUS, SEEN | DRIVEN | AGREED | GOES)?;
        if all.read8(common::STATUS)? & LOST != 0 {
            return Err(Lacks::Queue);
        }
        Ok((made, begins.bells))
    }

    /// There is something in the `n`th queue.
    #[must_use]
    pub fn ring(&self, n: u16) -> Option<()> {
        let bell = (*self.bells.get(usize::from(n))?)?;
        self.registers.write16(self.places.notify.range, bell, n)
    }

    /// Whether it goes on.
    #[must_use]
    pub fn goes(&self) -> bool {
        let status = In(&self.registers, self.places.common).read8(common::STATUS);
        status.is_ok_and(|status| status & LOST == 0)
    }

    /// As [`Begins::own`].
    ///
    /// # Errors
    /// As there.
    pub fn own<T>(&self, reads: impl Fn(&Own<'_, R>) -> Result<T, Lacks>) -> Result<T, Lacks> {
        own(&self.registers, self.places, reads)
    }
}
