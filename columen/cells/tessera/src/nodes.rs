//! Which blocks of the zone for nodes are free
//! (docs/spec/columen-store-writing.md §3). Nothing on the disk says it: a
//! block is free if no tree reaches it. So all trees are walked once, and
//! from then on it is known here.

use columen_files::Wrong;
use core::ops::Range;

/// How many blocks of the zone it knows. Those behind are never used.
pub const KNOWN: usize = 1 << 18;
/// How many are kept back, so that there is always room to delete.
pub const KEPT: u64 = 256;
const WORDS: usize = KNOWN / 64;

/// One bit for each block.
type Map = [u64; WORDS];

/// The blocks for nodes.
pub struct Nodes {
    /// The first block of the zone, and how many of it are known here.
    first: u64,
    count: u64,
    /// Those that may not be used.
    taken: Map,
    /// Those of them that were taken since the last commit, which nothing
    /// on the disk names.
    fresh: Map,
    /// Those that the last commit has and the next one has not.
    given_up: Map,
    /// Those that the older superblock has and the last commit has not.
    older: Map,
    /// Those that a snapshot has.
    snapshots: Map,
    /// Those that nobody needs but the collector, which has the state that
    /// it began with.
    kept: Map,
    keeps: bool,
    /// Those that the collector has walked.
    known: Map,
    /// How many are not taken.
    free: u64,
    /// Where to look for a free one.
    from: usize,
    /// One behind the last one that was ever taken.
    end: u64,
}

fn bit(number: usize) -> (usize, u64) {
    (number / 64, 1 << (number % 64))
}

fn has(map: &Map, number: usize) -> bool {
    let (word, bit) = bit(number);
    map.get(word).is_some_and(|word| word & bit != 0)
}

fn set(map: &mut Map, number: usize) {
    let (word, bit) = bit(number);
    if let Some(word) = map.get_mut(word) {
        *word |= bit;
    }
}

fn clear(map: &mut Map, number: usize) {
    let (word, bit) = bit(number);
    if let Some(word) = map.get_mut(word) {
        *word &= !bit;
    }
}

impl Nodes {
    /// Of no volume.
    pub const NONE: Nodes = Nodes {
        first: 0,
        count: 0,
        taken: [0; WORDS],
        fresh: [0; WORDS],
        given_up: [0; WORDS],
        older: [0; WORDS],
        snapshots: [0; WORDS],
        kept: [0; WORDS],
        keeps: false,
        known: [0; WORDS],
        free: 0,
        from: 0,
        end: 0,
    };

    /// A volume whose zone for nodes this is; none of it is taken yet.
    /// Behind `end` none ever was.
    pub fn begins(&mut self, zone: &Range<u64>, end: u64) {
        let known = u64::try_from(KNOWN).unwrap_or(0);
        self.first = zone.start;
        self.count = zone.end.saturating_sub(zone.start).min(known);
        for map in [
            &mut self.taken,
            &mut self.fresh,
            &mut self.given_up,
            &mut self.older,
            &mut self.snapshots,
            &mut self.kept,
        ] {
            map.fill(0);
        }
        self.keeps = false;
        self.free = self.count;
        self.from = 0;
        self.end = end;
    }

    /// As if only so many were free. The answer: how many were.
    #[cfg(test)]
    pub(crate) const fn has_free(&mut self, free: u64) -> u64 {
        core::mem::replace(&mut self.free, free)
    }

    /// Which of those that are known this is.
    fn number(&self, block: u64) -> Option<usize> {
        let number = block.checked_sub(self.first)?;
        let number = (number < self.count).then_some(number)?;
        usize::try_from(number).ok()
    }

    /// A tree of the last commit has this block. Whether it is the first
    /// that has it.
    pub fn reached(&mut self, block: u64) -> bool {
        let Some(number) = self.number(block) else {
            return true;
        };
        if has(&self.taken, number) {
            return false;
        }
        set(&mut self.taken, number);
        self.free = self.free.saturating_sub(1);
        true
    }

    /// A tree of a snapshot has this block. Whether it is the first
    /// snapshot that has it.
    pub fn reached_by_snapshot(&mut self, block: u64) -> bool {
        let Some(number) = self.number(block) else {
            return true;
        };
        if has(&self.snapshots, number) {
            return false;
        }
        set(&mut self.snapshots, number);
        self.reached(block);
        true
    }

    /// Whether this block was taken since the last commit: then it can be
    /// changed where it is.
    #[must_use]
    pub fn is_fresh(&self, block: u64) -> bool {
        self.number(block).is_some_and(|n| has(&self.fresh, n))
    }

    /// How many are free.
    #[must_use]
    pub const fn free(&self) -> u64 {
        self.free
    }

    /// How many there are.
    #[must_use]
    pub const fn count(&self) -> u64 {
        self.count
    }

    /// One behind the last that was ever taken.
    #[must_use]
    pub const fn end(&self) -> u64 {
        self.end
    }

    /// A free block. Of those that are kept back only if it is to delete
    /// something.
    ///
    /// # Errors
    /// [`Wrong::NoBlocks`].
    pub fn takes(&mut self, deletes: bool) -> Result<u64, Wrong> {
        let kept = if deletes { 0 } else { KEPT };
        if self.free <= kept {
            return Err(Wrong::NoBlocks);
        }
        let words = usize::try_from(self.count.div_ceil(64)).unwrap_or(0);
        let words = words.min(WORDS);
        for word in (self.from..words).chain(0..self.from.min(words)) {
            let free = self.taken.get(word).map_or(0, |word| !word);
            if free == 0 {
                continue;
            }
            let number = word.saturating_mul(64);
            let bit = usize::try_from(free.trailing_zeros()).unwrap_or(64);
            let number = number.saturating_add(bit);
            let block = u64::try_from(number).ok();
            let block = block.and_then(|n| n.checked_add(self.first));
            let Some(block) = block.filter(|b| self.number(*b).is_some()) else {
                continue;
            };
            set(&mut self.taken, number);
            set(&mut self.fresh, number);
            self.free = self.free.saturating_sub(1);
            self.from = word;
            self.end = self.end.max(block.saturating_add(1));
            return Ok(block);
        }
        Err(Wrong::NoBlocks)
    }

    /// The next commit doesn't have this block any more.
    pub fn gives(&mut self, block: u64) {
        let Some(number) = self.number(block) else {
            return;
        };
        if has(&self.fresh, number) {
            clear(&mut self.fresh, number);
            clear(&mut self.taken, number);
            self.free = self.free.saturating_add(1);
        } else {
            set(&mut self.given_up, number);
        }
    }

    /// The next commit is on the disk. What only the older superblock had
    /// is free, since that is written over: unless a snapshot has it, or
    /// the collector.
    pub fn commits(&mut self) {
        for word in 0..WORDS {
            let at = |map: &Map| map.get(word).copied().unwrap_or(0);
            let free = at(&self.older) & !at(&self.snapshots);
            let given_up = at(&self.given_up);
            let put = |map: &mut Map, what| {
                if let Some(word) = map.get_mut(word) {
                    *word = what;
                }
            };
            if self.keeps {
                let kept = at(&self.kept) | free;
                put(&mut self.kept, kept);
            } else {
                let taken = at(&self.taken) & !free;
                put(&mut self.taken, taken);
                self.free = self.free.saturating_add(u64::from(free.count_ones()));
            }
            put(&mut self.older, given_up);
            put(&mut self.given_up, 0);
            put(&mut self.fresh, 0);
        }
        self.from = 0;
    }

    /// There is no next commit: all is as it was after the last one.
    pub fn undoes(&mut self) {
        for (taken, fresh) in self.taken.iter_mut().zip(self.fresh.iter_mut()) {
            *taken &= !*fresh;
            self.free = self.free.saturating_add(u64::from(fresh.count_ones()));
            *fresh = 0;
        }
        self.given_up.fill(0);
    }

    /// The state of the last commit is needed until [`Self::lets_go`].
    pub fn keeps(&mut self) {
        self.keeps = true;
        self.known.fill(0);
    }

    /// Whether all that this node leads to was walked since then.
    #[must_use]
    pub fn is_known(&self, block: u64) -> bool {
        self.number(block).is_some_and(|n| has(&self.known, n))
    }

    /// It was.
    pub fn knows(&mut self, block: u64) {
        if let Some(number) = self.number(block) {
            set(&mut self.known, number);
        }
    }

    /// See [`Self::keeps`].
    pub fn lets_go(&mut self) {
        self.keeps = false;
        for (taken, kept) in self.taken.iter_mut().zip(self.kept.iter_mut()) {
            *taken &= !*kept;
            self.free = self.free.saturating_add(u64::from(kept.count_ones()));
            *kept = 0;
        }
    }
}
