//! Which slots of a CNode are free (design note §3.6).
//!
//! A cell's own account of the slots it may fill. The kernel has the
//! truth: a slot this says is free and the kernel says is occupied is
//! the kernel's `OccupiedSlot`, passed on.

use crate::record::{Given, Record};
use columen_abi::boot::Info;
use columen_abi::{SlotAddr, MAX_CNODE_SLOTS, NO_INDEX, PARK_INDEX};

/// Words of the bitmap unless a cell says otherwise: a bit for each
/// of 512 slots, which is what the root CNode of the first cell has.
/// One for the largest CNode there can be takes 256.
pub const WORDS: usize = 8;
const _: () = assert!(PARK_INDEX == 0);

/// The free slots of one CNode, between two indices, the last below
/// `64 * N`.
pub struct Slots<const N: usize = WORDS> {
    /// Where the CNode's own capability is in the root CNode, or none
    /// for the root CNode itself.
    cnode: Option<u32>,
    first: u32,
    end: u32,
    /// A set bit is a slot handed out.
    used: [u64; N],
    /// No index below this is free.
    low: u32,
}

impl<const N: usize> Slots<N> {
    /// The slots of the root task's own CNode that the kernel says
    /// are empty. Nothing if what it says is no range of slots,
    /// or one beyond what this can account for: no slot is left out
    /// unsaid.
    #[must_use]
    pub fn of_boot(info: &Info<'_>) -> Option<Slots<N>> {
        let header = info.header();
        let slots = 1u32.checked_shl(u32::from(header.root_slot_bits))?;
        if header.free_end > slots {
            return None;
        }
        Slots::new(None, header.free_first, header.free_end)
    }

    /// The slots of a CNode just made with `2^bits` slots, whose
    /// capability is at `cnode` in the root CNode: all of them but
    /// the kernel's own.
    #[must_use]
    pub fn of_cnode(cnode: u32, bits: u8) -> Option<Slots<N>> {
        let end = 1u32.checked_shl(u32::from(bits))?;
        Slots::new(Some(cnode), PARK_INDEX.saturating_add(1), end)
    }

    /// The slots of a cell's own root CNode that its start record says
    /// are empty.
    #[must_use]
    pub fn of_record(record: &Record<'_>) -> Option<Slots<N>> {
        let (first, end) = record.given(Given::Free)?;
        Slots::new(None, first.index(), u32::try_from(end).ok()?)
    }

    /// The slots from `first` up to, not including, `end`, all free.
    /// Private: a range is what the kernel said or what a CNode was
    /// made with, never a number a caller has.
    fn new(cnode: Option<u32>, first: u32, end: u32) -> Option<Slots<N>> {
        if first >= end
            || end > MAX_CNODE_SLOTS
            || usize::try_from(end).ok()?.div_ceil(64) > N
            || first == PARK_INDEX
            || cnode == Some(NO_INDEX)
        {
            return None;
        }
        Some(Slots {
            cnode,
            first,
            end,
            used: [0; N],
            low: first,
        })
    }

    fn place(index: u32) -> Option<(usize, u64)> {
        let word = usize::try_from(index.checked_div(64)?).ok()?;
        let bit = 1u64.checked_shl(index.checked_rem(64)?)?;
        Some((word, bit))
    }

    /// The address of slot `index`.
    #[must_use]
    pub fn address(&self, index: u32) -> Option<SlotAddr> {
        match self.cnode {
            None => Some(SlotAddr::root(index)),
            Some(cnode) => SlotAddr::within(cnode, index),
        }
    }

    /// A free slot, which is free no longer: its index in the CNode
    /// and its address. Nothing when none is left.
    pub fn take(&mut self) -> Option<(u32, SlotAddr)> {
        for index in self.low..self.end {
            let (word, bit) = Self::place(index)?;
            let used = self.used.get_mut(word)?;
            if *used & bit == 0 {
                *used |= bit;
                self.low = index.saturating_add(1);
                return Some((index, self.address(index)?));
            }
        }
        self.low = self.end;
        None
    }

    /// Give slot `index` back, once the capability in it is deleted.
    /// `false`, and nothing changes, for an index that was not handed
    /// out.
    pub fn give_back(&mut self, index: u32) -> bool {
        if index < self.first || index >= self.end {
            return false;
        }
        let Some((word, bit)) = Self::place(index) else {
            return false;
        };
        let Some(used) = self.used.get_mut(word) else {
            return false;
        };
        if *used & bit == 0 {
            return false;
        }
        *used &= !bit;
        self.low = self.low.min(index);
        true
    }

    /// How many slots are free.
    #[must_use]
    pub fn free(&self) -> u32 {
        let taken: u32 = self.used.iter().map(|w| w.count_ones()).sum();
        self.end.saturating_sub(self.first).saturating_sub(taken)
    }
}
