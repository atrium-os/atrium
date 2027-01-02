//! Which blocks of the zone for packs are free, in runs
//! (docs/spec/columen-store-writing.md §3). The disk has them in a tree
//! that isn't in their order, so they are all read once and held here.

/// So many blocks from this one on.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Run {
    /// The first.
    pub start: u64,
    /// How many: one at least.
    pub length: u64,
}

impl Run {
    /// One behind its last block.
    #[must_use]
    pub const fn end(&self) -> u64 {
        self.start.saturating_add(self.length)
    }

    /// Whether they have a block in common.
    #[must_use]
    pub const fn meets(&self, other: Run) -> bool {
        self.start < other.end() && other.start < self.end()
    }
}

/// Up to `N` runs in the order of the disk.
pub struct Runs<const N: usize> {
    runs: [Run; N],
    count: usize,
}

impl<const N: usize> Runs<N> {
    /// None.
    pub const NONE: Runs<N> = Runs {
        runs: [Run {
            start: 0,
            length: 0,
        }; N],
        count: 0,
    };

    /// All of them.
    #[must_use]
    pub fn all(&self) -> &[Run] {
        self.runs.get(..self.count).unwrap_or(&[])
    }

    /// Have none.
    pub fn clear(&mut self) {
        self.count = 0;
    }

    /// Whether there is no room for more.
    #[must_use]
    pub const fn is_full(&self) -> bool {
        self.count >= N
    }

    /// How many begin before this block.
    fn before(&self, start: u64) -> usize {
        self.all().partition_point(|run| run.start < start)
    }

    /// The first that has a block in common with this one.
    #[must_use]
    pub fn meets(&self, run: Run) -> Option<Run> {
        let at = self.before(run.start);
        // They have none in common with each other: so it is the one
        // before, or this one.
        let from = at.saturating_sub(1);
        let near = self.all().iter().skip(from).take(2);
        near.copied().find(|has| has.meets(run))
    }

    /// Have this one too. If there is no room, the shortest is left out:
    /// that is not used then, but the disk has it still.
    pub fn puts(&mut self, run: Run) {
        if run.length == 0 {
            return;
        }
        if self.is_full() {
            let shortest = self
                .all()
                .iter()
                .enumerate()
                .min_by_key(|(_, has)| has.length);
            match shortest {
                Some((at, has)) if has.length < run.length => self.removes(at),
                _ => return,
            }
        }
        let at = self.before(run.start);
        let end = self.count;
        if let Some(from) = self.runs.get_mut(at..=end) {
            from.rotate_right(1);
            if let Some(place) = from.first_mut() {
                *place = run;
                self.count = end.saturating_add(1);
            }
        }
    }

    fn removes(&mut self, at: usize) {
        if let Some(from) = self.runs.get_mut(at..self.count) {
            if !from.is_empty() {
                from.rotate_left(1);
                self.count = self.count.saturating_sub(1);
            }
        }
    }

    /// Have the one that begins here no more.
    pub fn takes(&mut self, start: u64) -> Option<Run> {
        let at = self.before(start);
        let run = self.all().get(at).copied()?;
        if run.start != start {
            return None;
        }
        self.removes(at);
        Some(run)
    }

    /// The first run with so many blocks, or the longest there is.
    #[must_use]
    pub fn best(&self, most: u64) -> Option<Run> {
        let first = self.all().iter().find(|run| run.length >= most);
        let best = first.or_else(|| self.all().iter().max_by_key(|run| run.length));
        best.copied()
    }

    /// The first two of which the second begins where the first ends, from
    /// this one on.
    #[must_use]
    pub fn joins(&self, from: u64) -> Option<(Run, Run)> {
        let at = self.before(from);
        let pairs = self.all().get(at..)?.array_windows();
        pairs
            .into_iter()
            .find(|[a, b]| a.end() == b.start)
            .map(|[a, b]| (*a, *b))
    }

    /// How many blocks they have.
    #[must_use]
    pub fn blocks(&self) -> u64 {
        self.all()
            .iter()
            .fold(0, |all, run| all.saturating_add(run.length))
    }
}

/// How many runs of free blocks are held.
pub const HELD: usize = 4096;
/// How many blocks are kept back, so that there is always room to delete.
pub const KEPT: u64 = 256;
