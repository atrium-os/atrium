//! A virtio queue (virtio 1.x, "Split Virtqueues") for one request at a
//! time.
//!
//! The device reads the orders and can't write there; it writes the
//! answers, and nothing it writes is believed: with one request at a time
//! there is one thing that each can be.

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

/// The most entries. A request takes three at most.
pub const MOST: u16 = 8;
/// The fewest: a request must fit.
pub const LEAST: u16 = 4;
/// How many bytes at the start of the orders and of the answers are the
/// queue's. The rest is for the requests.
pub const TAKES: usize = 0x800;

/// Where the offers are among the orders: after the most descriptors.
const OFFERS: usize = 16 * 8;

/// How many words its entries take, two in each.
const OFFERS_WORDS: usize = 4;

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

/// The queue.
#[derive(Debug)]
pub struct Queue {
    size: u16,
    /// How many requests it was given, and how many it did, both beginning
    /// anew after 65535.
    offered: u16,
    did: u16,
}

impl Queue {
    /// With as many entries as a device that can have so many gets. The
    /// answers have to be nought: from there on what is done is counted.
    #[must_use]
    pub fn new(most: u16) -> Option<Queue> {
        let size = [MOST, LEAST].into_iter().find(|size| *size <= most)?;
        Some(Queue {
            size,
            offered: 0,
            did: 0,
        })
    }

    /// How many entries.
    #[must_use]
    pub const fn size(&self) -> u16 {
        self.size
    }

    /// Whether nothing is under way.
    #[must_use]
    pub const fn is_free(&self) -> bool {
        self.offered == self.did
    }

    /// Where the descriptors, the offers and what was done are, for a
    /// device that has the orders and the answers at these places.
    #[must_use]
    pub fn places(orders: u64, answers: u64) -> Option<[u64; 3]> {
        let offers = u64::try_from(OFFERS).ok()?;
        Some([orders, orders.checked_add(offers)?, answers])
    }

    /// Offer a request of these parts, those that the device reads first.
    /// Nothing if one is still under way, or it has too many parts. `order`
    /// is between what is written before it and after it.
    pub fn offer(&mut self, orders: &impl Shared, order: &impl Fn(), parts: &[Part]) -> Option<()> {
        if !self.is_free() || parts.is_empty() || parts.len() > usize::from(LEAST) {
            return None;
        }
        let last = parts.len().checked_sub(1)?;
        for (n, part) in parts.iter().enumerate() {
            let at = n.checked_mul(16)?;
            let next = u32::try_from(n).ok()?.checked_add(1)?;
            let follows = if n == last { 0 } else { FOLLOWED | next << 16 };
            let writes = if part.writes { WRITES } else { 0 };
            let [low, high] = halves(part.at);
            let words = [low, high, part.bytes, follows | writes];
            for (at, word) in (at..).step_by(4).zip(words) {
                orders.write(at, of_device(word))?;
            }
        }
        // Each offer is of the descriptors from the first one on, and that
        // is all that is ever in this ring. Its count is above its flags, of
        // which there are none.
        for at in (OFFERS..).step_by(4).skip(1).take(OFFERS_WORDS) {
            orders.write(at, 0)?;
        }
        order();
        let offered = self.offered.wrapping_add(1);
        orders.write(OFFERS, of_device(u32::from(offered) << 16))?;
        self.offered = offered;
        order();
        Some(())
    }

    /// Whether the request that was offered is done, and how many bytes the
    /// device says that it wrote.
    ///
    /// # Errors
    /// [`Broken`], from then on.
    pub fn done(
        &mut self,
        answers: &impl Shared,
        order: &impl Fn(),
    ) -> Result<Option<u32>, Broken> {
        let read = |at| answers.read(at).map(of_device).ok_or(Broken);
        let [_, count] = shorts(read(0)?);
        if count == self.did {
            return Ok(None);
        }
        if count != self.did.wrapping_add(1) || count != self.offered {
            return Err(Broken);
        }
        order();
        let n = self.did.checked_rem(self.size).ok_or(Broken)?;
        let at = usize::from(n).saturating_mul(8).saturating_add(4);
        let (which, bytes) = (read(at)?, read(at.saturating_add(4))?);
        if which != 0 {
            return Err(Broken);
        }
        self.did = count;
        Ok(Some(bytes))
    }
}
