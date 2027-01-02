//! Chains of clusters: the table that says for each cluster which one
//! follows it.

use crate::layout::{Format, Layout};
use columen_files::blocks::{Blocks, Disk, BLOCK};
use columen_files::{damaged, Wrong};

/// How many places are remembered.
pub const PLACES: usize = 64;
/// How many entries a block of the table has at most.
const IN_BLOCK: u32 = 2048;
const SIZE: u64 = 4096;
const _: () = assert!(BLOCK == 4096);

/// What the table says of a cluster.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Next {
    /// Nobody has it.
    Free,
    /// This one follows.
    Is(u32),
    /// It is the last one.
    End,
    /// Nothing that a chain can go on with.
    Odd,
}

/// The byte at which the table begins to say something of this cluster.
#[must_use]
pub fn place(layout: &Layout, cluster: u32) -> u64 {
    let n = u64::from(cluster);
    // The places are small beside the disk: a table has 2^34 bytes at most.
    let offset = match layout.format {
        Format::Twelve => n.saturating_add(n / 2),
        Format::Sixteen => n.saturating_mul(2),
        Format::ThirtyTwo | Format::Ex => n.saturating_mul(4),
    };
    layout.table.saturating_add(offset)
}

/// Look in the table.
///
/// # Errors
/// [`Wrong`].
pub fn next<D: Disk>(
    blocks: &mut Blocks<'_, D>,
    layout: &Layout,
    cluster: u32,
) -> Result<Next, Wrong> {
    if !layout.has(cluster) {
        return Ok(Next::Odd);
    }
    let mut bytes = [0; 4];
    let bytes_of = bytes.get_mut(..width(layout.format)).ok_or(Wrong::Failed)?;
    blocks.bytes(place(layout, cluster), bytes_of)?;
    Ok(says(layout, cluster, bytes))
}

/// How many bytes say something of a cluster.
const fn width(format: Format) -> usize {
    match format {
        Format::Twelve | Format::Sixteen => 2,
        Format::ThirtyTwo | Format::Ex => 4,
    }
}

/// What the bytes at the place of this cluster say.
fn says(layout: &Layout, cluster: u32, bytes: [u8; 4]) -> Next {
    let value = u32::from_le_bytes(bytes);
    let (value, end) = match layout.format {
        Format::Twelve if cluster & 1 != 0 => (value >> 4 & 0xfff, 0xff8),
        Format::Twelve => (value & 0xfff, 0xff8),
        Format::Sixteen => (value & 0xffff, 0xfff8),
        Format::ThirtyTwo => (value & 0x0fff_ffff, 0x0fff_fff8),
        Format::Ex => (value, 0xffff_fff8),
    };
    match value {
        0 => Next::Free,
        value if value >= end => Next::End,
        value if layout.has(value) => Next::Is(value),
        _ => Next::Odd,
    }
}

/// Go on from this cluster, so many steps at most, as long as the table
/// says of each what follows it and all that is said lies in one of its
/// blocks. Where that came to, and how many steps it was: none if
/// [`next`] is to say more.
fn goes<D: Disk>(
    blocks: &mut Blocks<'_, D>,
    layout: &Layout,
    from: u32,
    most: u32,
) -> Result<(u32, u32), Wrong> {
    // Of a table with twelve bits one entry may lie in two blocks. It is a
    // small one.
    if layout.format == Format::Twelve || !layout.has(from) {
        return Ok((from, 0));
    }
    let number = place(layout, from) / SIZE;
    let block = blocks.block(number)?;
    let (mut cluster, mut steps) = (from, 0u32);
    // Of a circle in one block that is the end of it too.
    while steps < most.min(IN_BLOCK) {
        let at = place(layout, cluster);
        if at / SIZE != number {
            break;
        }
        let begins = usize::try_from(at % SIZE).map_err(|_| Wrong::Failed)?;
        let end = begins.saturating_add(width(layout.format));
        let Some(there) = block.get(begins..end) else {
            break;
        };
        let mut bytes = [0; 4];
        for (to, byte) in bytes.iter_mut().zip(there) {
            *to = *byte;
        }
        let Next::Is(next) = says(layout, cluster, bytes) else {
            break;
        };
        (cluster, steps) = (next, steps.saturating_add(1));
    }
    Ok((cluster, steps))
}

/// A chain, or clusters that follow each other without one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Chain {
    /// Its first cluster. Nought if it has none.
    pub first: u32,
    /// The clusters follow each other, and the table says nothing of them.
    pub flat: bool,
}

/// Where a chain was at.
#[derive(Clone, Copy, Debug)]
struct Place {
    /// The chain, by its first cluster.
    first: u32,
    /// So many clusters after that.
    steps: u32,
    cluster: u32,
    used: u64,
}

/// The places that were met last, so that whoever goes on reading does not
/// begin at the beginning.
#[derive(Clone, Copy, Debug)]
pub struct Places {
    all: [Option<Place>; PLACES],
    clock: u64,
}

impl Places {
    /// None.
    pub const NONE: Places = Places {
        all: [None; PLACES],
        clock: 0,
    };

    /// The nearest known place of a chain that is not behind so many steps,
    /// and its row.
    fn nearest(&self, first: u32, steps: u32) -> Option<(usize, Place)> {
        let all = self.all.iter().enumerate();
        let known = all.filter_map(|(row, place)| Some((row, (*place)?)));
        let before = known.filter(|(_, place)| place.first == first && place.steps <= steps);
        before.max_by_key(|(_, place)| place.steps)
    }

    /// Remember this one: in the row where its chain was a little before,
    /// or else in that of which nobody has heard for longest.
    fn keeps(&mut self, row: Option<usize>, place: Place) {
        self.clock = self.clock.saturating_add(1);
        let used = self.clock;
        let row = row.and_then(|row| self.all.get_mut(row));
        if let Some(row) = row {
            *row = Some(Place { used, ..place });
            return;
        }
        let age = |row: &&mut Option<Place>| row.map(|place| place.used);
        if let Some(row) = self.all.iter_mut().min_by_key(age) {
            *row = Some(Place { used, ..place });
        }
    }

    /// The cluster that comes so many steps after the first one of a chain.
    /// Nothing if the chain ends before.
    ///
    /// # Errors
    /// [`Wrong`]. What it found on its way is remembered, so that whoever
    /// asks again after [`Wrong::TooMuch`] is further on.
    pub fn find<D: Disk>(
        &mut self,
        blocks: &mut Blocks<'_, D>,
        layout: &Layout,
        chain: Chain,
        steps: u32,
    ) -> Result<Option<u32>, Wrong> {
        if !layout.has(chain.first) {
            return Err(damaged("a chain begins nowhere", chain.first.into()));
        }
        if chain.flat {
            let cluster = chain.first.checked_add(steps);
            return Ok(cluster.filter(|cluster| layout.has(*cluster)));
        }
        let known = self.nearest(chain.first, steps);
        let row = known.map(|(row, _)| row);
        let mut place = known.map_or(
            Place {
                first: chain.first,
                steps: 0,
                cluster: chain.first,
                used: 0,
            },
            |(_, place)| place,
        );
        // No chain has more clusters than there are. Whoever asks for so
        // many steps has a size that can be, so it ends.
        let result = loop {
            if place.steps >= steps {
                break Ok(Some(place.cluster));
            }
            let left = steps.saturating_sub(place.steps);
            match goes(blocks, layout, place.cluster, left) {
                Ok((_, 0)) => {}
                Ok((cluster, went)) => {
                    place.cluster = cluster;
                    place.steps = place.steps.saturating_add(went);
                    continue;
                }
                Err(wrong) => break Err(wrong),
            }
            match next(blocks, layout, place.cluster) {
                Ok(Next::Is(cluster)) => {
                    place.cluster = cluster;
                    place.steps = place.steps.saturating_add(1);
                }
                Ok(Next::End) => break Ok(None),
                Ok(Next::Free | Next::Odd) => {
                    break Err(damaged("a chain leads nowhere", place.cluster.into()));
                }
                Err(wrong) => break Err(wrong),
            }
        };
        // A reader of the beginning is not to take the place of one that is
        // far on: only a step or two is the same reader.
        let near = known.filter(|(_, was)| place.steps.saturating_sub(was.steps) <= 32);
        let row = row.filter(|_| near.is_some());
        self.keeps(row, place);
        result
    }

    /// Forget those of the chain that begins with this cluster.
    pub fn drops(&mut self, first: u32) {
        for place in &mut self.all {
            if place.is_some_and(|place| place.first == first) {
                *place = None;
            }
        }
    }

    /// Forget all.
    pub fn forgets(&mut self) {
        self.all = [None; PLACES];
    }
}
