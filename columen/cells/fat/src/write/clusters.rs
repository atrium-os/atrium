//! Which clusters are used, and freeing them.

use crate::chains::{next, place, Chain, Next};
use crate::desk::{Draft, Owed, Spare, DRAFTS, OWED};
use crate::layout::{Format, Layout, FIRST};
use crate::volume::{Fat, Node, State};
use columen_files::blocks::{Disk, BLOCK};
use columen_files::{damaged, Held, Wrong};

impl<D: Disk> Fat<'_, D> {
    /// Have the table say what follows this cluster. It is done in all of
    /// its copies, or [`Wrong::TooMuch`] says that it isn't begun.
    pub(super) fn sets(&mut self, layout: &Layout, cluster: u32, to: Next) -> Result<(), Wrong> {
        if !layout.has(cluster) {
            return Err(Wrong::Failed);
        }
        let end = match layout.format {
            Format::Twelve => 0xfff,
            Format::Sixteen => 0xffff,
            Format::ThirtyTwo => 0x0fff_ffff,
            Format::Ex => u32::MAX,
        };
        let value = match to {
            Next::Free => 0,
            Next::Is(next) if layout.has(next) => next,
            Next::End => end,
            Next::Is(_) | Next::Odd => return Err(Wrong::Failed),
        };
        let begin = place(layout, cluster);
        let count = match layout.format {
            Format::Twelve | Format::Sixteen => 2,
            Format::ThirtyTwo | Format::Ex => 4,
        };
        let at = |copy: u64| begin.saturating_add(copy.saturating_mul(layout.apart));
        let mut was = [0; 4];
        let part = was.get_mut(..count).ok_or(Wrong::Failed)?;
        // Each is in the table of blocks then, so that changing them needs
        // no more of the disk than writing others.
        for copy in (0..layout.copies).rev() {
            self.blocks.bytes(at(copy), part)?;
        }
        let was = u32::from_le_bytes(was);
        let now = match layout.format {
            Format::Twelve if cluster & 1 != 0 => was & 0xf | value << 4,
            Format::Twelve => was & 0xf000 | value,
            Format::ThirtyTwo => was & 0xf000_0000 | value,
            Format::Sixteen | Format::Ex => value,
        };
        let now = now.to_le_bytes();
        self.blocks.grants(16);
        for copy in 0..layout.copies {
            self.puts(at(copy), now.get(..count).ok_or(Wrong::Failed)?)?;
        }
        Ok(())
    }

    /// The byte of an exFAT volume's map with this cluster's bit, and the
    /// bit.
    fn bit(&mut self, state: &State, cluster: u32) -> Result<(u64, u8), Wrong> {
        let layout = &state.layout;
        let map = state.map.ok_or(Wrong::Failed)?;
        let n = cluster.checked_sub(FIRST).ok_or(Wrong::Failed)?;
        let byte = u64::from(n / 8);
        let steps = byte.checked_div(layout.cluster);
        let steps = steps.and_then(|steps| u32::try_from(steps).ok());
        let steps = steps.ok_or(Wrong::Failed)?;
        let within = byte.checked_rem(layout.cluster).ok_or(Wrong::Failed)?;
        let found = self.places.find(&mut self.blocks, layout, map, steps)?;
        let at = found.and_then(|cluster| layout.at(cluster)?.checked_add(within));
        let short = damaged("the map of an exFAT volume", map.first.into());
        Ok((at.ok_or(short)?, 1 << (n % 8)))
    }

    /// Have the map say whether this cluster is used. Whether it said so
    /// before.
    fn marks(&mut self, state: &State, cluster: u32, used: bool) -> Result<bool, Wrong> {
        let (at, bit) = self.bit(state, cluster)?;
        let mut byte = [0];
        self.blocks.bytes(at, &mut byte)?;
        let [was] = byte;
        let now = if used { was | bit } else { was & !bit };
        if now != was {
            self.blocks.grants(2);
            self.puts(at, &[now])?;
        }
        Ok(was & bit != 0)
    }

    /// A free cluster, which is a chain of its own from then on.
    ///
    /// # Errors
    /// [`Wrong::NoBlocks`] if there is none. After [`Wrong::Later`] the next
    /// call looks on from where this one was.
    pub(super) fn takes(&mut self, state: &State) -> Result<u32, Wrong> {
        let layout = state.layout;
        loop {
            self.goes_on()?;
            let desk = self.desk()?;
            desk.left = desk.left.min(layout.clusters);
            if !layout.has(desk.at) {
                desk.at = FIRST;
            }
            let (from, left) = (desk.at, desk.left);
            if left == 0 {
                return Err(Wrong::NoBlocks);
            }
            let (looked, free) = self.looks(state, from)?;
            let looked = looked.max(1);
            let desk = self.desk()?;
            desk.at = from.saturating_add(looked);
            desk.left = left.saturating_sub(looked);
            let Some(cluster) = free else {
                continue;
            };
            let done = self.sets(&layout, cluster, Next::End);
            let done = done.and_then(|()| match layout.format {
                Format::Ex => self.marks(state, cluster, true).map(|_| ()),
                _ => Ok(()),
            });
            if let Err(wrong) = done {
                // It is free still: of the table nobody asks in exFAT.
                let desk = self.desk()?;
                (desk.at, desk.left) = (cluster, left);
                return Err(wrong);
            }
            return Ok(cluster);
        }
    }

    /// Look at some clusters from this one on for one that is free: how many
    /// that were, up to that one.
    fn looks(&mut self, state: &State, from: u32) -> Result<(u32, Option<u32>), Wrong> {
        let layout = &state.layout;
        let end = layout.clusters.saturating_add(FIRST);
        let size = u64::try_from(BLOCK).map_err(|_| Wrong::Failed)?;
        let (at, bits) = match layout.format {
            Format::Twelve => {
                let is_free = next(&mut self.blocks, layout, from)? == Next::Free;
                return Ok((1, is_free.then_some(from)));
            }
            Format::Sixteen => (place(layout, from), 16),
            Format::ThirtyTwo => (place(layout, from), 32),
            Format::Ex => (self.bit(state, from)?.0, 1),
        };
        let number = at.checked_div(size).ok_or(Wrong::Failed)?;
        let inside = at.checked_rem(size).and_then(|n| usize::try_from(n).ok());
        let block = self.blocks.block(number)?;
        let mut rest = inside.and_then(|n| block.get(n..)).ok_or(Wrong::Failed)?;
        let mut cluster = from;
        let looked = |cluster: u32| cluster.saturating_sub(from);
        if bits == 1 {
            // The map may go on elsewhere behind the end of its cluster.
            let byte = u64::from(from.saturating_sub(FIRST) / 8);
            let there = byte.checked_rem(layout.cluster).ok_or(Wrong::Failed)?;
            let there = layout.cluster.saturating_sub(there);
            let there = usize::try_from(there).unwrap_or(usize::MAX);
            rest = rest.get(..there.min(rest.len())).unwrap_or(rest);
            let mut bit = from.saturating_sub(FIRST) % 8;
            for byte in rest {
                while bit < 8 && cluster < end {
                    if byte >> bit & 1 == 0 {
                        return Ok((looked(cluster).saturating_add(1), Some(cluster)));
                    }
                    bit = bit.saturating_add(1);
                    cluster = cluster.saturating_add(1);
                }
                bit = 0;
            }
            return Ok((looked(cluster), None));
        }
        let mut parts = rest.chunks_exact(if bits == 16 { 2 } else { 4 });
        while let Some(part) = parts.next().filter(|_| cluster < end) {
            let is_free = match part {
                [a, b] => (*a, *b) == (0, 0),
                [a, b, c, d] => (*a, *b, *c, *d & 0xf) == (0, 0, 0, 0),
                _ => false,
            };
            if is_free {
                return Ok((looked(cluster).saturating_add(1), Some(cluster)));
            }
            cluster = cluster.saturating_add(1);
        }
        Ok((looked(cluster), None))
    }

    /// A cluster that is all noughts, for a directory: it is
    /// [`Desk::spare`](crate::desk::Desk) until somebody uses it.
    pub(super) fn blank(&mut self, state: &State) -> Result<u32, Wrong> {
        let layout = &state.layout;
        let mut spare = match self.desk()?.spare {
            Some(spare) => spare,
            None => Spare {
                cluster: self.takes(state)?,
                done: 0,
            },
        };
        self.desk()?.spare = Some(spare);
        let begin = layout.at(spare.cluster).ok_or(Wrong::Failed)?;
        while spare.done < layout.cluster {
            self.goes_on()?;
            let at = begin.saturating_add(spare.done);
            let left = layout.cluster.saturating_sub(spare.done);
            let block = u64::try_from(BLOCK).map_err(|_| Wrong::Failed)?;
            let inside = at.checked_rem(block).ok_or(Wrong::Failed)?;
            let now = block.saturating_sub(inside).min(left);
            if now == block {
                self.blocks
                    .blank(at.checked_div(block).ok_or(Wrong::Failed)?)?;
            } else {
                let count = usize::try_from(now).map_err(|_| Wrong::Failed)?;
                self.puts(at, [0; BLOCK].get(..count).ok_or(Wrong::Failed)?)?;
            }
            spare.done = spare.done.saturating_add(now);
            self.desk()?.spare = Some(spare);
        }
        Ok(spare.cluster)
    }

    /// Go on with freeing one chain. Whether that is done.
    fn frees_some(&mut self, state: &State, owed: &mut Owed) -> Result<bool, Wrong> {
        let layout = &state.layout;
        if !owed.begun {
            // From now on its first cluster may be another chain's.
            self.places.drops(owed.chain.first);
            self.have = None;
            owed.begun = true;
        }
        while self.goes_on().is_ok() {
            let cluster = owed.chain.first;
            let after = if owed.chain.flat {
                owed.clusters = owed.clusters.saturating_sub(1);
                let after = cluster.saturating_add(1);
                (owed.clusters != 0).then_some(after)
            } else {
                match next(&mut self.blocks, layout, cluster)? {
                    Next::Is(after) => Some(after),
                    Next::End => None,
                    // Somebody else has freed it, or it is no chain.
                    Next::Free | Next::Odd => return Ok(true),
                }
            };
            if layout.format == Format::Ex {
                if !layout.has(cluster) || !self.marks(state, cluster, false)? {
                    return Ok(true);
                }
            } else {
                self.sets(layout, cluster, Next::Free)?;
            }
            // It is worth looking for free ones again.
            self.desk()?.left = u32::MAX;
            match after {
                Some(after) => owed.chain.first = after,
                None => return Ok(true),
            }
        }
        Ok(false)
    }

    /// Find out which drafts nobody has any more, and which of the chains
    /// that are owed somebody still reads.
    fn sorts<'a>(
        &mut self,
        held: impl Iterator<Item = Held<'a, Node, Draft>>,
    ) -> Result<[bool; OWED], Wrong> {
        let desk = self.desk()?;
        let (mut used, mut busy) = ([false; DRAFTS], [false; OWED]);
        let mut needs = |desk: &crate::desk::Desk, first: u32| {
            for (busy, owed) in busy.iter_mut().zip(&desk.owed) {
                *busy |= owed.is_some_and(|owed| !owed.begun && owed.chain.first == first);
            }
        };
        for one in held {
            match one {
                Held::Node(node) => needs(desk, node.item.chain.first),
                Held::Draft(draft) => {
                    let Some(row) = desk.row(draft).copied() else {
                        continue;
                    };
                    if let Some(used) = used.get_mut(draft.row) {
                        *used = true;
                    }
                    for item in [row.base, row.began].into_iter().flatten() {
                        needs(desk, item.chain.first);
                    }
                }
            }
        }
        for index in 0..DRAFTS {
            let is_used = used.get(index).copied().unwrap_or(true);
            let row = desk.rows.get(index).copied().flatten();
            let Some(row) = row.filter(|_| !is_used && desk.has_room()) else {
                continue;
            };
            let chain = Chain {
                first: row.first,
                flat: false,
            };
            desk.owes(chain, row.clusters);
            if let Some(place) = desk.rows.get_mut(index) {
                *place = None;
            }
        }
        Ok(busy)
    }

    /// One step of freeing the first chain that was owed by then and that
    /// nobody has. Whether there was one.
    fn frees_one(&mut self, busy: &[bool; OWED], until: u64) -> Result<bool, Wrong> {
        let state = self.opens()?;
        let all = self.desk()?.owed.iter().zip(busy).enumerate();
        let free = all.filter(|(_, (_, busy))| !**busy);
        let mut free = free.filter_map(|(index, (owed, _))| Some((index, (*owed)?)));
        let Some((index, mut owed)) = free.find(|(_, owed)| owed.serial <= until) else {
            return Ok(false);
        };
        let done = self.frees_some(&state, &mut owed);
        let desk = self.desk()?;
        if let Some(place) = desk.owed.get_mut(index).filter(|place| place.is_some()) {
            *place = match done {
                Ok(true) => None,
                Err(Wrong::Damaged(_)) => {
                    desk.leaks = true;
                    None
                }
                _ => Some(owed),
            };
        }
        match done {
            // The next step goes on.
            Err(Wrong::TooMuch | Wrong::Later) => Ok(true),
            done => done.map(|_| true),
        }
    }

    /// See [`Volume::tends`](columen_files::Volume::tends).
    pub(crate) fn tidies<'a>(
        &mut self,
        held: impl Iterator<Item = Held<'a, Node, Draft>>,
    ) -> Result<bool, Wrong> {
        if self.desk()?.open.is_none() {
            // Nothing was changed yet.
            return Ok(false);
        }
        self.state()?;
        let busy = self.sorts(held)?;
        if self.frees_one(&busy, u64::MAX)? {
            return Ok(true);
        }
        let desk = self.desk()?;
        if desk.rows.iter().any(Option::is_some) || desk.owed.iter().any(Option::is_some) {
            return Ok(false);
        }
        if let Some(spare) = desk.spare.take() {
            let chain = Chain {
                first: spare.cluster,
                flat: false,
            };
            desk.owes(chain, 1);
            return Ok(true);
        }
        self.closes()?;
        Ok(false)
    }

    /// See [`Volume::frees`](columen_files::Volume::frees).
    pub(crate) fn frees_for<'a>(
        &mut self,
        since: Option<u64>,
        held: impl Iterator<Item = Held<'a, Node, Draft>>,
    ) -> Result<Option<u64>, Wrong> {
        let rows = |desk: &crate::desk::Desk| desk.rows.iter().flatten().count();
        let before = rows(self.desk()?);
        let busy = self.sorts(held)?;
        let desk = self.desk()?;
        // A place for a draft may be all that was wanted.
        let fewer = rows(desk) < before;
        let until = since.unwrap_or(desk.last());
        let freed = self.frees_one(&busy, until)?;
        Ok((freed || fewer).then_some(until))
    }
}
