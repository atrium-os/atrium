//! A virtio queue (virtio 1.x, "Split Virtqueues") with one or more
//! requests under way.
//!
//! The device reads the orders and can't write there; it writes the
//! answers, and nothing it writes is believed: each request has a place of
//! its own among the descriptors, and what is done must be a place that is
//! under way.

use crate::{halves, of_device, shorts};
use columen_rt::start::Mapped;

/// Memory that is shared with a device, in words of four bytes.
pub trait Shared {
    /// The word at `at`, as it is now. Nothing beyond the end, or if `at`
    /// is no multiple of four.
    fn read(&self, at: usize) -> Option<u32>;
    /// Write it. Nothing as for [`Shared::read`].
    fn write(&self, at: usize, word: u32) -> Option<()>;
}

impl Shared for Mapped {
    fn read(&self, at: usize) -> Option<u32> {
        self.read32(at)
    }

    fn write(&self, at: usize, word: u32) -> Option<()> {
        self.write32(at, word)
    }
}

/// A descriptor: another one follows.
const FOLLOWED: u32 = 1;
/// A descriptor: the device writes there.
const WRITES: u32 = 2;

/// A part of a request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Part {
    /// Where it is for the device.
    pub at: u64,
    /// How many bytes, not nought.
    pub bytes: u32,
    /// Whether the device writes it, or else reads it.
    pub writes: bool,
}

/// It said what it can't say.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Broken;

/// A request that is done.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Done {
    /// The place that [`Ring::offer`] gave it, which is free again.
    pub place: u16,
    /// How many bytes the device says that it wrote.
    pub bytes: u32,
}

/// The queue, of at most `MOST` entries, a power of two, in places of
/// `PARTS` entries each. There are 128 places at most.
#[derive(Debug)]
pub struct Ring<const MOST: usize, const PARTS: usize> {
    size: u16,
    /// Whether the device goes by the number that [`Ring::listens`] says.
    events: bool,
    /// How many requests were written down, how many of them the device
    /// was told of, and how many it did, all beginning anew after 65535.
    offered: u16,
    told: u16,
    did: u16,
    /// A bit for each place with a request under way.
    under_way: u128,
}

/// The offers' flag: no interrupt is wanted.
const QUIET: u16 = 1;

impl<const MOST: usize, const PARTS: usize> Ring<MOST, PARTS> {
    /// Where the offers are among the orders: after the most descriptors.
    const OFFERS: usize = MOST.saturating_mul(16);
    /// How many bytes at the start of the orders, and of the answers, are
    /// at most the queue's.
    pub const TAKES: usize = Self::OFFERS.saturating_add(MOST.saturating_mul(2).saturating_add(6));

    /// With as many entries as a device that can have so many gets, one
    /// place at least. The answers have to be nought: from there on what is
    /// done is counted. `events` is whether that feature was agreed on.
    #[must_use]
    pub fn new(most: u16, events: bool) -> Option<Self> {
        let sizes = core::iter::successors(Some(MOST), |size| size.checked_div(2));
        let mut sizes = sizes.take_while(|size| *size >= PARTS.max(1));
        let size = sizes.find(|size| *size <= usize::from(most))?;
        Some(Ring {
            size: u16::try_from(size).ok()?,
            events,
            offered: 0,
            told: 0,
            did: 0,
            under_way: 0,
        })
    }

    /// How many entries.
    #[must_use]
    pub const fn size(&self) -> u16 {
        self.size
    }

    /// How many places.
    #[must_use]
    pub fn places(&self) -> u16 {
        let places = usize::from(self.size).checked_div(PARTS).unwrap_or(0);
        u16::try_from(places.min(128)).unwrap_or(0)
    }

    /// How many requests are under way.
    #[must_use]
    pub const fn under_way(&self) -> u32 {
        self.under_way.count_ones()
    }

    /// Whether nothing is under way.
    #[must_use]
    pub const fn is_free(&self) -> bool {
        self.under_way == 0
    }

    /// Where the descriptors, the offers and what was done are, for a
    /// device that has the orders and the answers at these places.
    #[must_use]
    pub fn parts(orders: u64, answers: u64) -> Option<[u64; 3]> {
        let offers = u64::try_from(Self::OFFERS).ok()?;
        Some([orders, orders.checked_add(offers)?, answers])
    }

    /// Whether a request is under way in this place.
    #[must_use]
    pub fn has(&self, place: usize) -> bool {
        let bit = u32::try_from(place).ok();
        let bit = bit.and_then(|place| 1u128.checked_shl(place));
        bit.is_some_and(|bit| self.under_way & bit != 0)
    }

    /// The place that the next request gets, if one is free.
    #[must_use]
    pub fn next(&self) -> Option<u16> {
        let place = u16::try_from(self.under_way.trailing_ones()).ok()?;
        (place < self.places()).then_some(place)
    }

    /// Write down a request of these parts, those that the device reads
    /// first. Its place, or nothing if none is free or it has too many
    /// parts. The device is told by [`Ring::tells`].
    pub fn offer(&mut self, orders: &impl Shared, parts: &[Part]) -> Option<u16> {
        let place = self.next()?;
        let last = parts.len().checked_sub(1)?;
        if parts.len() > PARTS {
            return None;
        }
        let first = place.checked_mul(u16::try_from(PARTS).ok()?)?;
        for (n, part) in (first..).zip(parts) {
            let at = usize::from(n).checked_mul(16)?;
            let is_last = usize::from(n.checked_sub(first)?) == last;
            let follows = match is_last {
                true => 0,
                false => FOLLOWED | u32::from(n.checked_add(1)?) << 16,
            };
            let writes = if part.writes { WRITES } else { 0 };
            let [low, high] = halves(part.at);
            let words = [low, high, part.bytes, follows | writes];
            for (at, word) in (at..).step_by(4).zip(words) {
                orders.write(at, of_device(word))?;
            }
        }
        // Two entries are in a word. The device reads the other one at most.
        let entry = usize::from(self.offered.checked_rem(self.size)?);
        let at = Self::OFFERS
            .checked_add(4)?
            .checked_add((entry / 2).checked_mul(4)?)?;
        let [low, high] = shorts(of_device(orders.read(at)?));
        let [low, high] = match entry % 2 {
            0 => [first, high],
            _ => [low, first],
        };
        let word = u32::from(low) | u32::from(high) << 16;
        orders.write(at, of_device(word))?;
        self.offered = self.offered.wrapping_add(1);
        self.under_way |= 1u128.checked_shl(place.into())?;
        Some(place)
    }

    /// Tell the device of all that was written down. `order` is between
    /// what is written before it and after it. Whether there was anything.
    pub fn tells(&mut self, orders: &impl Shared, order: &impl Fn()) -> Option<bool> {
        let more = self.told != self.offered;
        if more {
            order();
            self.told = self.offered;
            self.count(orders, if self.events { 0 } else { self.flags(orders)? })?;
            order();
        }
        Some(more)
    }

    /// The flags as they are.
    fn flags(&self, orders: &impl Shared) -> Option<u16> {
        let [flags, _] = shorts(of_device(orders.read(Self::OFFERS)?));
        Some(flags & QUIET)
    }

    fn count(&self, orders: &impl Shared, flags: u16) -> Option<()> {
        let word = u32::from(self.told) << 16 | u32::from(flags);
        orders.write(Self::OFFERS, of_device(word))
    }

    /// Whether the device is to ring for the next request that it does
    /// after those that [`Ring::done`] gave back. It may have done that one
    /// before it sees this, and then doesn't ring: so whoever wants to be
    /// rung takes all that is done, says it here, and looks again, until
    /// there is nothing. It may ring without being asked to.
    pub fn listens(&self, orders: &impl Shared, order: &impl Fn(), wanted: bool) -> Option<()> {
        if self.events {
            // It rings when it comes past that number, which for the one
            // before is not until they have all been used.
            let past = self.did.wrapping_sub(u16::from(!wanted));
            let entries = usize::from(self.size).checked_mul(2)?;
            let at = Self::OFFERS.checked_add(4)?.checked_add(entries)?;
            orders.write(at, of_device(past.into()))?;
        } else {
            self.count(orders, if wanted { 0 } else { QUIET })?;
        }
        order();
        Some(())
    }

    /// The next request that is done, if there is one.
    ///
    /// # Errors
    /// [`Broken`], from then on.
    pub fn done(
        &mut self,
        answers: &impl Shared,
        order: &impl Fn(),
    ) -> Result<Option<Done>, Broken> {
        let read = |at| answers.read(at).map(of_device).ok_or(Broken);
        let [_, count] = shorts(read(0)?);
        let more = count.wrapping_sub(self.did);
        if more == 0 {
            return Ok(None);
        }
        if u32::from(more) > self.under_way.count_ones() {
            return Err(Broken);
        }
        order();
        let n = self.did.checked_rem(self.size).ok_or(Broken)?;
        let at = usize::from(n).saturating_mul(8).saturating_add(4);
        let (which, bytes) = (read(at)?, read(at.saturating_add(4))?);
        let which = usize::try_from(which).map_err(|_| Broken)?;
        let place = which.checked_div(PARTS).ok_or(Broken)?;
        let place = u16::try_from(place).map_err(|_| Broken)?;
        let bit = 1u128.checked_shl(place.into()).ok_or(Broken)?;
        if which.checked_rem(PARTS) != Some(0) || self.under_way & bit == 0 {
            return Err(Broken);
        }
        self.under_way &= !bit;
        self.did = self.did.wrapping_add(1);
        Ok(Some(Done { place, bytes }))
    }
}
