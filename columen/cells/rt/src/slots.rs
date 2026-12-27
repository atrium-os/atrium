//! Which slots of a CNode are free (design note §3.6).
//!
//! A cell's own account of the slots it may fill. The kernel has the
//! truth: a slot this says is free and the kernel says is occupied is
//! the kernel's `OccupiedSlot`, passed on.

use columen_abi::{SlotAddr, MAX_CNODE_SLOTS, NO_INDEX, PARK_INDEX};

/// Words of the bitmap: a bit for each slot the largest CNode has.
const WORDS: usize = 256;
const _: () = assert!(MAX_CNODE_SLOTS == 1 << 14 && WORDS * 64 == 1 << 14 && PARK_INDEX == 0);

/// The free slots of one CNode, between two indices.
pub struct Slots {
    /// Where the CNode's own capability is in the root CNode, or none
    /// for the root CNode itself.
    cnode: Option<u32>,
    first: u32,
    end: u32,
    /// A set bit is a slot handed out.
    used: [u64; WORDS],
    /// No index below this is free.
    low: u32,
}

impl Slots {
    /// The slots from `first` up to, not including, `end` of the CNode
    /// whose capability is at `cnode` in the root CNode (`None`: the
    /// root CNode), all free. Nothing if the range is empty, reaches
    /// beyond what a CNode has, or holds the kernel's own slot
    /// ([`PARK_INDEX`]); `cnode` cannot be [`NO_INDEX`].
    #[must_use]
    pub fn new(cnode: Option<u32>, first: u32, end: u32) -> Option<Slots> {
        if first >= end || end > MAX_CNODE_SLOTS || first == PARK_INDEX || cnode == Some(NO_INDEX) {
            return None;
        }
        Some(Slots {
            cnode,
            first,
            end,
            used: [0; WORDS],
            low: first,
        })
    }

    fn place(index: u32) -> Option<(usize, u64)> {
        let word = usize::try_from(index.checked_div(64)?).ok()?;
        let bit = 1u64.checked_shl(index.checked_rem(64)?)?;
        Some((word, bit))
    }

    fn address(&self, index: u32) -> Option<SlotAddr> {
        match self.cnode {
            None => Some(SlotAddr::root(index)),
            Some(cnode) => SlotAddr::within(cnode, index),
        }
    }

    /// A free slot, which is free no longer: its index in the CNode
    /// and its address. Nothing when none is left.
    pub fn take(&mut self) -> Option<(u32, SlotAddr)> {
        for index in self.low..self.end {
            let (word, bit) = Slots::place(index)?;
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
        let Some((word, bit)) = Slots::place(index) else {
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
