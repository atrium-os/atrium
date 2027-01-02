//! The disk's queue: one request at a time, in the first of the places that
//! a [`Ring`] has.

pub use columen_virtio::ring::Part;
use columen_virtio::ring::Ring;
pub use columen_virtio::ring::{Broken, Shared};

/// How many bytes at the start of the orders and of the answers are the
/// queue's. The rest is for the requests.
pub const TAKES: usize = 0x800;
const _: () = assert!(Of::TAKES <= TAKES);

/// Of eight entries, or four if the device has no more: a request takes
/// three at most.
type Of = Ring<8, 4>;

/// The queue.
#[derive(Debug)]
pub struct Queue(pub(crate) Of);

impl Queue {
    /// Whether nothing is under way.
    #[must_use]
    pub const fn is_free(&self) -> bool {
        self.0.is_free()
    }

    /// As [`Ring::parts`].
    #[must_use]
    pub fn places(orders: u64, answers: u64) -> Option<[u64; 3]> {
        Of::parts(orders, answers)
    }

    /// Offer a request of these parts, those that the device reads first.
    /// Nothing if one is still under way, or it has too many parts. `order`
    /// is between what is written before it and after it.
    pub fn offer(&mut self, orders: &impl Shared, order: &impl Fn(), parts: &[Part]) -> Option<()> {
        if !self.is_free() {
            return None;
        }
        self.0.offer(orders, parts)?;
        self.0.tells(orders, order)?.then_some(())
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
        Ok(self.0.done(answers, order)?.map(|done| done.bytes))
    }
}
