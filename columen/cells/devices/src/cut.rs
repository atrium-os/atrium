//! How a range of registers comes in pieces: each a frame of its own, and
//! none with anything in it that a driver may not have.

use crate::pci::Interrupts;
use crate::PAGE_BITS;

/// The largest frame, as a power of two.
const MOST_BITS: u8 = 21;

/// A piece of a range.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cut {
    /// From which byte of the range.
    pub from: u64,
    /// How many bytes, as a power of two.
    pub bits: u8,
    /// Whether a driver may have it.
    pub free: bool,
}

/// The pieces of the `range`th range, of `2^bits` bytes, from its first
/// byte to its last: each as large as can be. None of one that is less
/// than a page.
pub fn cuts(interrupts: Interrupts, range: u8, bits: u8) -> impl Iterator<Item = Cut> {
    let size = 1u64.checked_shl(bits.into()).unwrap_or(0);
    let mut from = 0u64;
    core::iter::from_fn(move || {
        let fits = |bits: &u8| {
            let bytes = 1u64.checked_shl((*bits).into()).unwrap_or(0);
            let end = from.checked_add(bytes);
            bytes != 0
                && from.checked_rem(bytes) == Some(0)
                && end.is_some_and(|end| end <= size)
                && !interrupts.withholds(range, (from, bytes))
        };
        let page = 1u64 << PAGE_BITS;
        if size < page || from >= size {
            return None;
        }
        let free = (PAGE_BITS..=MOST_BITS).rev().find(fits);
        let cut = Cut {
            from,
            bits: free.unwrap_or(PAGE_BITS),
            free: free.is_some(),
        };
        from = from.checked_add(1u64.checked_shl(cut.bits.into())?)?;
        Some(cut)
    })
}
