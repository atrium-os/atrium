//! The content of drafts.

use crate::chains::{next, Chain, Next};
use crate::desk::{Draft, Row};
use crate::directory::{Item, Spot};
use crate::layout::Format;
use crate::volume::{Fat, Node, State};
use columen_files::blocks::{Disk, BLOCK};
use columen_files::{damaged, Kind, Run, Volume, Wrong};

/// The bytes that a draft is copied and filled with at once.
const PART: usize = BLOCK;

/// What the end of a draft has to be for a reader.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Finished {
    /// It is still all that it began as, and has no clusters of its own.
    As(Item),
    /// This chain, with so many bytes that are not noughts.
    Own(Chain, u64),
}

impl<D: Disk> Fat<'_, D> {
    /// See [`Volume::drafts`].
    pub(crate) fn begins_draft(&mut self, file: Option<&Node>) -> Result<Draft, Wrong> {
        self.opens()?;
        let item = match file {
            None => None,
            Some(node) => {
                self.of(node)?;
                if self.facts(node).kind != Kind::File {
                    return Err(Wrong::NotThat);
                }
                Some(node.item)
            }
        };
        let desk = self.desk()?;
        let serial = desk.serial();
        let mut rows = desk.rows.iter_mut().enumerate();
        // If there is none, some may be of drafts that nobody has.
        let (row, place) = rows
            .find(|(_, place)| place.is_none())
            .ok_or(Wrong::NoBlocks)?;
        *place = Some(Row {
            serial,
            first: 0,
            last: 0,
            clusters: 0,
            size: item.map_or(0, |item| item.size),
            filled: 0,
            base: item.filter(|item| item.size != 0),
            began: item,
        });
        Ok(Draft { row, serial })
    }

    pub(super) fn row(&mut self, draft: &Draft) -> Result<&mut Row, Wrong> {
        self.desk()?.row(draft).ok_or(Wrong::Failed)
    }

    /// How many bytes a file can have here.
    fn most(state: &State) -> u64 {
        let layout = &state.layout;
        let room = u64::from(layout.clusters).saturating_mul(layout.cluster);
        match layout.format {
            Format::Ex => room,
            _ => room.min(u32::MAX.into()),
        }
    }

    /// See [`Volume::writes`].
    pub(crate) fn draws(&mut self, draft: &Draft, at: u64, bytes: &[u8]) -> Result<usize, Wrong> {
        let state = self.opens()?;
        let left = Self::most(&state).checked_sub(at);
        let left = left.filter(|left| *left != 0).ok_or(Wrong::NoRoom)?;
        let left = usize::try_from(left).unwrap_or(usize::MAX);
        let bytes = bytes.get(..left).unwrap_or(bytes);
        self.fills_to(&state, draft, at)?;
        let (mut done, mut at) = (0usize, at);
        while let Some(rest) = bytes.get(done..).filter(|rest| !rest.is_empty()) {
            let now = match self.lays(&state, draft, at, rest) {
                Ok(now) => now,
                Err(_) if done != 0 => break,
                Err(wrong) => return Err(wrong),
            };
            done = done.saturating_add(now);
            at = at.saturating_add(u64::try_from(now).unwrap_or(0));
        }
        Ok(done)
    }

    /// Put bytes into a draft that is filled up to there: as many as go into
    /// one block of the disk.
    fn lays(
        &mut self,
        state: &State,
        draft: &Draft,
        at: u64,
        bytes: &[u8],
    ) -> Result<usize, Wrong> {
        self.goes_on()?;
        let layout = &state.layout;
        let steps = at.checked_div(layout.cluster);
        let steps = steps.and_then(|steps| u32::try_from(steps).ok());
        let steps = steps.ok_or(Wrong::NoRoom)?;
        let within = at.checked_rem(layout.cluster).ok_or(Wrong::Failed)?;
        let row = *self.row(draft)?;
        if at > row.filled {
            return Err(Wrong::Failed);
        }
        let cluster = if steps >= row.clusters {
            self.adds(state, draft)?
        } else if steps.saturating_add(1) == row.clusters {
            row.last
        } else {
            let chain = Chain {
                first: row.first,
                flat: false,
            };
            let found = self.places.find(&mut self.blocks, layout, chain, steps)?;
            found.ok_or(damaged("a draft's chain", row.first.into()))?
        };
        let place = layout
            .at(cluster)
            .and_then(|begin| begin.checked_add(within));
        let place = place.ok_or(Wrong::Failed)?;
        let size = u64::try_from(BLOCK).map_err(|_| Wrong::Failed)?;
        let number = place.checked_div(size).ok_or(Wrong::Failed)?;
        let inside = place.checked_rem(size).ok_or(Wrong::Failed)?;
        let left = layout.cluster.saturating_sub(within);
        let there = left.min(size.saturating_sub(inside));
        let count = usize::try_from(there).map_err(|_| Wrong::Failed)?;
        let bytes = bytes.get(..count).unwrap_or(bytes);
        let end = at.saturating_add(u64::try_from(bytes.len()).unwrap_or(0));
        // Nobody needs what is in a block that is all this draft's, if the
        // draft has nothing behind these bytes.
        let block = if there == size && end >= row.filled {
            self.blocks.blank(number)?
        } else {
            self.blocks.change(number)?
        };
        let inside = usize::try_from(inside).map_err(|_| Wrong::Failed)?;
        let to = block
            .get_mut(inside..)
            .and_then(|to| to.get_mut(..bytes.len()));
        to.ok_or(Wrong::Failed)?.copy_from_slice(bytes);
        if self.have.is_some_and(|have| have.chain.first == row.first) {
            self.have = None;
        }
        let row = self.row(draft)?;
        row.filled = row.filled.max(end);
        row.size = row.size.max(end);
        Ok(bytes.len())
    }

    /// One cluster more for a draft.
    fn adds(&mut self, state: &State, draft: &Draft) -> Result<u32, Wrong> {
        let cluster = self.takes(state)?;
        let last = self.row(draft)?.last;
        if last != 0 {
            if let Err(wrong) = self.sets(&state.layout, last, Next::Is(cluster)) {
                let chain = Chain {
                    first: cluster,
                    flat: false,
                };
                self.desk()?.owes(chain, 1);
                return Err(wrong);
            }
        }
        let row = self.row(draft)?;
        if last == 0 {
            row.first = cluster;
        }
        row.last = cluster;
        row.clusters = row.clusters.saturating_add(1);
        Ok(cluster)
    }

    /// Have a draft's chain have all bytes up to there, which are its base's
    /// or noughts.
    fn fills_to(&mut self, state: &State, draft: &Draft, end: u64) -> Result<(), Wrong> {
        loop {
            let row = *self.row(draft)?;
            let left = end.saturating_sub(row.filled);
            if left == 0 {
                return Ok(());
            }
            self.goes_on()?;
            let mut part = [0u8; PART];
            let most = usize::try_from(left).unwrap_or(PART).min(PART);
            let mut count = most;
            if let Some(base) = row.base.filter(|base| row.filled < base.size) {
                let node = Node {
                    item: base,
                    ..crate::volume::root(&state.layout)
                };
                match self.read(&node, row.filled)? {
                    Run::Bytes(bytes) => {
                        count = most.min(bytes.len());
                        for (to, from) in part.iter_mut().zip(bytes) {
                            *to = *from;
                        }
                    }
                    Run::Noughts(there) => {
                        count = most.min(usize::try_from(there).unwrap_or(PART));
                    }
                }
            }
            let part = part.get(..count).ok_or(Wrong::Failed)?;
            self.lays(state, draft, row.filled, part)?;
        }
    }

    /// See [`Volume::cuts`].
    pub(crate) fn ends_at(&mut self, draft: &Draft, size: u64) -> Result<(), Wrong> {
        let state = self.opens()?;
        if size > Self::most(&state) {
            return Err(Wrong::NoRoom);
        }
        let row = self.row(draft)?;
        row.size = size;
        row.filled = row.filled.min(size);
        if let Some(base) = &mut row.base {
            base.size = base.size.min(size);
            base.written = base.written.min(size);
        }
        row.base = row.base.filter(|base| base.size != 0);
        Ok(())
    }

    /// Have a draft be a chain that has what the draft has and is as long as
    /// that takes; `copies` says that it is to be so also if it is still
    /// what it began as.
    pub(super) fn finishes(
        &mut self,
        state: &State,
        draft: &Draft,
        copies: bool,
    ) -> Result<Finished, Wrong> {
        let layout = &state.layout;
        let row = *self.row(draft)?;
        let is_as = |item: &Item| row.first == 0 && item.size == row.size;
        // A file with nothing in it is made anew: there is nothing to copy.
        let began = row.began.filter(|item| is_as(item) && item.size != 0);
        let whole = row.base.is_some_and(|base| base.size == row.size);
        if let Some(item) = began.filter(|_| whole && !copies) {
            return Ok(Finished::As(item));
        }
        let base = row.base.map_or(0, |base| base.size);
        // Only exFAT has a way to say that the rest is noughts.
        let is_ex = layout.format == Format::Ex;
        self.fills_to(state, draft, if is_ex { base } else { row.size })?;
        self.row(draft)?.base = None;
        let needs = row.size.div_ceil(layout.cluster);
        let needs = u32::try_from(needs).map_err(|_| Wrong::NoRoom)?;
        while self.row(draft)?.clusters < needs {
            self.goes_on()?;
            self.adds(state, draft)?;
        }
        self.trims(state, draft, needs)?;
        let row = *self.row(draft)?;
        let chain = Chain {
            first: row.first,
            flat: false,
        };
        Ok(Finished::Own(chain, row.filled))
    }

    /// Have a draft give up what clusters it has more than these.
    fn trims(&mut self, state: &State, draft: &Draft, needs: u32) -> Result<(), Wrong> {
        let row = *self.row(draft)?;
        if row.clusters <= needs {
            return Ok(());
        }
        if !self.desk()?.has_room() {
            return Err(Wrong::NoBlocks);
        }
        let chain = Chain {
            first: row.first,
            flat: false,
        };
        let more = row.clusters.saturating_sub(needs);
        self.have = None;
        let Some(steps) = needs.checked_sub(1) else {
            self.desk()?.owes(chain, more);
            let row = self.row(draft)?;
            (row.first, row.last, row.clusters) = (0, 0, 0);
            return Ok(());
        };
        let layout = &state.layout;
        let odd = damaged("a draft's chain", row.first.into());
        let last = self.places.find(&mut self.blocks, layout, chain, steps)?;
        let last = last.ok_or(odd)?;
        let Next::Is(first) = next(&mut self.blocks, layout, last)? else {
            return Err(odd);
        };
        self.sets(layout, last, Next::End)?;
        // Some of the places are behind the end now.
        self.places.drops(row.first);
        self.desk()?.owes(Chain { first, flat: false }, more);
        let row = self.row(draft)?;
        (row.last, row.clusters) = (last, needs);
        Ok(())
    }

    /// See [`Volume::rests`].
    pub(crate) fn reads_draft(&mut self, draft: &Draft) -> Result<Node, Wrong> {
        let state = self.opens()?;
        let size = self.row(draft)?.size;
        let item = match self.finishes(&state, draft, false)? {
            Finished::As(item) => item,
            Finished::Own(chain, written) => Item {
                says: 0,
                chain,
                size,
                written,
                changed: 0,
                short: [0; 11],
                spot: Spot::NONE,
            },
        };
        // Large pieces are read past the table of blocks.
        self.blocks.grants(256);
        self.blocks.settles()?;
        Ok(Node {
            item,
            is_root: false,
            ..crate::volume::root(&state.layout)
        })
    }
}
