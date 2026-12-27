//! Memory of a program's own that is not in its address space all the
//! time: frames of one size, one after the other, that are written and
//! read a piece at a time.
//!
//! For what is large, comes and goes, and belongs to somebody else's
//! account: taking the memory back takes the sheets with it, and no
//! address of the program's was ever one of theirs for longer than a
//! copy takes.

use crate::cap::{CNode, Cap, Frame, Kernel};
use crate::memory::Untypeds;
use crate::{Error, Gate};
use columen_abi::SlotAddr;

/// A sheet's size as a power of two of bytes: the window's.
pub const SHEET_BITS: u8 = 16;
/// A sheet's size in bytes.
pub const SHEET: usize = 1 << SHEET_BITS;

/// Sheets, in a CNode made for them alone.
#[derive(Clone, Copy, Debug)]
pub struct Sheets {
    /// The slot of that CNode's capability in the root CNode.
    cnode: u32,
    /// How many there can be, and how many there are.
    most: u32,
    count: u32,
}

impl Sheets {
    /// Room for up to `2^bits - 1` sheets: a CNode made from `memory`,
    /// its capability in the empty slot `cnode` of the root CNode.
    ///
    /// # Errors
    /// As [`Untypeds::make`].
    pub fn begin<G: Gate, const N: usize>(
        k: &Kernel<'_, G>,
        memory: &Untypeds<N>,
        cnode: u32,
        bits: u8,
    ) -> Result<Sheets, Error> {
        let slots = 1u32.checked_shl(u32::from(bits)).ok_or(Error::NoSlot)?;
        memory.make_at::<CNode, G>(k, SlotAddr::root(cnode), bits)?;
        Ok(Sheets {
            cnode,
            most: slots.saturating_sub(1),
            count: 0,
        })
    }

    /// One more, made from `memory`, behind the last. It is nought.
    ///
    /// # Errors
    /// [`Error::NoSlot`] when there is no room for it; as
    /// [`Untypeds::make`].
    pub fn add<G: Gate, const N: usize>(
        &mut self,
        k: &Kernel<'_, G>,
        memory: &Untypeds<N>,
    ) -> Result<(), Error> {
        if self.count >= self.most {
            return Err(Error::NoSlot);
        }
        let slot = self.slot(self.count).ok_or(Error::NoSlot)?;
        memory.make_at::<Frame, G>(k, slot, SHEET_BITS)?;
        self.count = self.count.saturating_add(1);
        Ok(())
    }

    /// The kernel's own slot is the first.
    fn slot(&self, n: u32) -> Option<SlotAddr> {
        SlotAddr::within(self.cnode, n.checked_add(1)?)
    }

    /// How many bytes they are.
    #[must_use]
    pub fn bytes(&self) -> usize {
        usize::try_from(self.count).map_or(0, |n| n.saturating_mul(SHEET))
    }

    /// Sheet `n`, for the window alone to name to the kernel: whoever
    /// else had the capability could give it to somebody who writes
    /// there after what is in it was checked.
    pub(crate) fn frame(&self, n: usize) -> Option<Cap<Frame>> {
        let n = u32::try_from(n).ok().filter(|n| *n < self.count)?;
        self.slot(n).map(Cap::at)
    }

    /// The same for a test on a host, which has a window of its own.
    /// No cell can be built with it.
    #[cfg(not(target_os = "none"))]
    #[must_use]
    pub fn frame_on_a_host(&self, n: usize) -> Option<Cap<Frame>> {
        self.frame(n)
    }
}

/// Whoever can write and read sheets.
pub trait Paper {
    /// Put `bytes` at `at`, counted from the first sheet's start.
    ///
    /// # Errors
    /// `BadArgument`, before any trap, for more than there are sheets
    /// for; the kernel's, with a part of it written.
    fn write(&mut self, sheets: &Sheets, at: u64, bytes: &[u8]) -> Result<(), Error>;

    /// Fill `into` with what is at `at`.
    ///
    /// # Errors
    /// As [`Paper::write`].
    fn read(&mut self, sheets: &Sheets, at: u64, into: &mut [u8]) -> Result<(), Error>;
}
