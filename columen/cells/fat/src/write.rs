//! Changing a volume (docs/spec/columen-fat.md §5): each change is made in
//! an order in which what is on the disk is good at any moment, and is
//! answered when it is there for certain.

mod clusters;
mod drafts;
mod entries;

use crate::desk::Desk;
use crate::directory::Entry;
use crate::layout::Format;
use crate::volume::{Fat, State};
use columen_files::blocks::{Disk, BLOCK};
use columen_files::{damaged, Damage, Wrong};

/// How many steps a change that has begun may take, whatever the call has
/// cost: it is a few sectors, and the table of blocks written twice.
const TO_THE_END: u32 = 1024;

const LOST: Damage = Damage {
    what: "the disk did not say whether a change is on it",
    at: 0,
};

const fn read_only(what: &'static str) -> Wrong {
    Wrong::ReadOnly(Damage { what, at: 0 })
}

impl<D: Disk> Fat<'_, D> {
    pub(crate) fn desk(&mut self) -> Result<&mut Desk, Wrong> {
        let none = read_only("a volume that is only read here");
        self.desk.as_deref_mut().ok_or(none)
    }

    /// The volume, if it can be changed, which it says of itself from then
    /// on.
    fn opens(&mut self) -> Result<State, Wrong> {
        self.desk()?;
        let state = self.state()?;
        if self.blocks.lost() {
            self.loses();
        }
        if self.blocks.refused() {
            return Err(read_only("the disk could not keep what was written"));
        }
        if !self.blocks.is()?.writes {
            return Err(read_only("a disk that is only read here"));
        }
        if state.layout.copies == 0 {
            return Err(read_only("a volume with a table that is not in use"));
        }
        if state.layout.format == Format::Ex && state.map.is_none() {
            return Err(read_only("a volume without a map of its clusters"));
        }
        if self.desk()?.open.is_none() {
            let was_open = self.says_open(&state, true)?;
            self.barrier()?;
            self.desk()?.open = Some(was_open);
            if was_open {
                self.not_closed.is_so();
            }
        }
        Ok(state)
    }

    /// Have the volume say that it is in use, or not. Whether it did before.
    fn says_open(&mut self, state: &State, open: bool) -> Result<bool, Wrong> {
        let layout = &state.layout;
        // Which bit says so, at which byte, and whether it is set then.
        let mut marks: [Option<(u64, u8, bool)>; 5] = [None; 5];
        let table = |copy: u64| {
            layout
                .table
                .saturating_add(copy.saturating_mul(layout.apart))
        };
        match layout.format {
            Format::Ex => marks[0] = Some((106, 2, true)),
            Format::Twelve => marks[0] = Some((37, 1, true)),
            Format::Sixteen | Format::ThirtyTwo => {
                let is_16 = layout.format == Format::Sixteen;
                let (at, bit) = if is_16 { (3, 0x80) } else { (7, 0x08) };
                marks[0] = Some((if is_16 { 37 } else { 65 }, 1, true));
                for (mark, copy) in marks.iter_mut().skip(1).zip(0..layout.copies) {
                    *mark = Some((table(copy).saturating_add(at), bit, false));
                }
            }
        }
        let mut before = false;
        for (at, bit, when_set) in marks.into_iter().flatten() {
            let mut byte = [0];
            self.blocks.bytes(at, &mut byte)?;
            let [was] = byte;
            before |= (was & bit != 0) == when_set;
            let now = if open == when_set {
                was | bit
            } else {
                was & !bit
            };
            if now != was {
                self.puts(at, &[now])?;
            }
        }
        if open {
            self.counts_no_more(state)?;
        }
        Ok(before)
    }

    /// Have the volume say that it doesn't know how many clusters are free.
    fn counts_no_more(&mut self, state: &State) -> Result<(), Wrong> {
        match state.layout.format {
            Format::Ex => self.puts(112, &[0xff]),
            Format::ThirtyTwo => {
                let mut where_it_is = [0; 2];
                self.blocks.bytes(48, &mut where_it_is)?;
                let at = u64::from(u16::from_le_bytes(where_it_is)).saturating_mul(512);
                let mut sector = [0; 512];
                if at == 0 || at >= state.layout.table {
                    return Ok(());
                }
                self.blocks.bytes(at, &mut sector)?;
                let is_it = sector.starts_with(b"RRaA") && sector.get(484..488) == Some(b"rrAa");
                if is_it {
                    self.puts(at.saturating_add(488), &[0xff; 8])?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Nothing is owed any more: the volume says that it is not in use, if
    /// that is so for whoever reads it next.
    fn closes(&mut self) -> Result<(), Wrong> {
        let desk = self.desk()?;
        if desk.open != Some(false) || desk.leaks {
            return Ok(());
        }
        let state = self.state()?;
        self.barrier()?;
        self.says_open(&state, false)?;
        self.barrier()?;
        self.desk()?.open = None;
        Ok(())
    }

    /// Have on the disk for certain what was written until now.
    fn barrier(&mut self) -> Result<(), Wrong> {
        self.blocks.grants(TO_THE_END);
        let done = self.blocks.settles().and_then(|()| self.blocks.flushes());
        if done.is_err() {
            self.loses();
        }
        done.map_err(|_| Wrong::Failed)
    }

    /// Make a change that counts, once all that it needs is on the disk.
    /// Whatever fails from there on, nobody knows how much of it is done.
    fn commits(
        &mut self,
        change: impl FnOnce(&mut Self) -> Result<(), Wrong>,
    ) -> Result<(), Wrong> {
        self.barrier()?;
        self.blocks.grants(TO_THE_END);
        let done = change(self).and_then(|()| self.barrier());
        done.map_err(|_| {
            self.loses();
            Wrong::Unsure(LOST)
        })
    }

    /// What was written since the last flush is perhaps not on the disk:
    /// what is there is read again, and drafts are lost.
    fn loses(&mut self) {
        self.blocks.gives_up(false);
        self.blocks.forgets();
        self.places.forgets();
        self.have = None;
        if let Some(desk) = self.desk.as_deref_mut() {
            desk.loses();
        }
    }

    /// Whether the call may go on with something that can be gone on with
    /// in the next one.
    fn goes_on(&self) -> Result<(), Wrong> {
        let goes_on = self.blocks.has_left(8) && !self.blocks.is_late();
        goes_on.then_some(()).ok_or(Wrong::Later)
    }

    /// Change these bytes of the disk.
    fn puts(&mut self, at: u64, bytes: &[u8]) -> Result<(), Wrong> {
        let size = u64::try_from(BLOCK).map_err(|_| Wrong::Failed)?;
        let (mut at, mut bytes) = (at, bytes);
        while !bytes.is_empty() {
            let number = at.checked_div(size).ok_or(Wrong::Failed)?;
            let inside = at.checked_rem(size).and_then(|n| usize::try_from(n).ok());
            let inside = inside.ok_or(Wrong::Failed)?;
            let now = bytes.len().min(BLOCK.saturating_sub(inside));
            let (part, rest) = bytes.split_at_checked(now).ok_or(Wrong::Failed)?;
            let block = self.blocks.change(number)?;
            let to = block.get_mut(inside..).and_then(|to| to.get_mut(..now));
            to.ok_or(Wrong::Failed)?.copy_from_slice(part);
            at = at.saturating_add(u64::try_from(now).unwrap_or(0));
            bytes = rest;
        }
        Ok(())
    }

    fn entry_at(&mut self, at: u64) -> Result<Entry, Wrong> {
        let mut entry = [0; 32];
        self.blocks.bytes(at, &mut entry)?;
        Ok(entry)
    }
}

/// Something that was found in a directory is not as it was read a moment
/// ago.
fn odd(at: u64) -> Wrong {
    damaged("an entry that changes by itself", at)
}
