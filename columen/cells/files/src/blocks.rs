//! Reading a disk whose driver is not trusted: what it reads comes into
//! memory that is shared with it, and is copied from there before anybody
//! looks at it. A table keeps the blocks that were used last. Each call has
//! a limit on what it may cost.
//!
//! What is written goes the other way, and is on the disk for certain only
//! after a flush that the same start of the driver has done as every write
//! before it (docs/spec/columen-store-writing.md §5).

use crate::{damaged, Allowed, Wrong};

/// The bytes of a block of the table.
pub const BLOCK: usize = 4096;
/// The bytes of a sector, in which a driver counts.
pub const SECTOR: usize = 512;
/// How many steps from block to block a call may take, whether or not they
/// are in the table.
pub const MOST_STEPS: u32 = 1 << 14;

const SECTORS: u64 = 8;
static NOUGHTS: [u8; BLOCK] = [0; BLOCK];
const _: () = assert!(BLOCK == 8 * SECTOR);

/// What a disk is, by its driver.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Is {
    /// How many sectors it has.
    pub sectors: u64,
    /// Which start of the driver says so.
    pub epoch: u64,
    /// Whether it can be written.
    pub writes: bool,
}

/// A disk, and memory that is shared with its driver.
pub trait Disk {
    /// Ask the driver what the disk is. Nothing if it doesn't say. Once it
    /// has answered it is not at work any more for a read before this.
    fn asks(&mut self) -> Option<Is>;
    /// How many bytes the memory has: some blocks.
    fn room(&self) -> usize;
    /// Read so many sectors from this one on to the beginning of the
    /// memory, once. Which start of the driver has done it, if it was done;
    /// if not, it may be at work still.
    fn read(&mut self, first: u64, count: u64) -> Option<u64>;
    /// Copy what is in the memory from this byte on. Whether all of that is
    /// in it.
    fn copy(&self, at: usize, into: &mut [u8]) -> bool;
    /// Copy this into the memory, from this byte of it on. Whether there
    /// was room.
    fn put(&mut self, at: usize, from: &[u8]) -> bool;
    /// Write so many sectors from this one on from the beginning of the
    /// memory, once. Which start of the driver has done it, if it was done;
    /// if not, some may be written and some not, and it may be at work
    /// still.
    fn write(&mut self, first: u64, count: u64) -> Option<u64>;
    /// Have on the disk for certain what was written before this, once.
    fn flush(&mut self) -> Flushed;
    /// The time counter.
    fn now(&self) -> u64;
}

/// What came of a flush.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Flushed {
    /// This start of the driver has done it.
    By(u64),
    /// The driver says that the disk could not, and says so from then on to
    /// everybody, until it is started again.
    Refused,
    /// Nobody knows: there was no answer in time. The driver may be at work
    /// still, and says at the next flush if this one was refused.
    Unheard,
}

/// A row of the table.
#[derive(Clone, Copy)]
pub struct Held {
    /// Which block, if any.
    number: Option<u64>,
    /// When it was used last, in steps.
    used: u64,
    /// That the disk doesn't have it so yet.
    changed: bool,
    bytes: [u8; BLOCK],
}

impl Held {
    /// A row with nothing in it.
    pub const NONE: Held = Held {
        number: None,
        used: 0,
        changed: false,
        bytes: [0; BLOCK],
    };
}

/// A disk with its table.
pub struct Blocks<'m, D> {
    pub(crate) disk: D,
    /// What it is, until that has to be asked again.
    is: Option<Is>,
    /// When it has to be, whatever happens.
    asked_until: u64,
    /// The start of the driver that all in the table is from.
    epoch: Option<u64>,
    held: &'m mut [Held],
    clock: u64,
    allowed: Allowed,
    reads: u32,
    steps: u32,
    /// For so many steps more the call has no limit.
    granted: u32,
    /// Something was written, or is to be, since the last flush.
    open: bool,
    /// Something of that was perhaps not written, or is gone.
    lost: bool,
    /// See [`Self::refused`].
    refused: bool,
}

impl<'m, D: Disk> Blocks<'m, D> {
    /// This disk, with these rows for its table. Nothing may be read before
    /// [`Self::begins`].
    pub fn new(disk: D, held: &'m mut [Held]) -> Blocks<'m, D> {
        Blocks {
            disk,
            is: None,
            asked_until: 0,
            epoch: None,
            held,
            clock: 0,
            allowed: Allowed { reads: 0, until: 0 },
            reads: 0,
            steps: 0,
            granted: 0,
            open: false,
            lost: false,
            refused: false,
        }
    }

    /// What the disk is. It is asked before the first read, and again after
    /// each that failed: only an answer says that the driver writes no more
    /// into the memory for that one. And it is asked now and then, so that a
    /// driver that was started again is noticed though all that is wanted
    /// is in the table. What came from another start of it is forgotten:
    /// not everything on a disk has a hash that would show it to be wrong.
    ///
    /// # Errors
    /// [`Wrong::Failed`].
    pub fn is(&mut self) -> Result<Is, Wrong> {
        if let Some(is) = self.is {
            return Ok(is);
        }
        // The first time may only show that the driver was started again.
        let is = (0..2).find_map(|_| self.disk.asks()).ok_or(Wrong::Failed)?;
        if self.epoch != Some(is.epoch) {
            self.forgets();
            self.lost |= self.open;
            self.epoch = Some(is.epoch);
        }
        self.is = Some(is);
        self.asked_until = self.allowed.until;
        Ok(is)
    }

    /// Have nothing in the table, not even what was changed there.
    pub fn forgets(&mut self) {
        for held in self.held.iter_mut() {
            held.number = None;
            held.changed = false;
        }
    }

    /// A call begins, which may cost no more than this. What the disk is
    /// was asked within the time that one call has, or is asked again.
    pub fn begins(&mut self, allowed: Allowed) {
        if self.disk.now() >= self.asked_until {
            self.is = None;
        }
        self.allowed = allowed;
        self.reads = 0;
        self.steps = 0;
        self.granted = 0;
    }

    /// What this call has begun has to be finished: for so many steps it has
    /// no limit.
    pub fn grants(&mut self, steps: u32) {
        self.granted = self.granted.max(steps);
    }

    /// Whether the time of the call is over.
    #[must_use]
    pub fn is_late(&self) -> bool {
        self.disk.now() >= self.allowed.until
    }

    /// How often the disk was read or written since then.
    #[must_use]
    pub const fn reads(&self) -> u32 {
        self.reads
    }

    /// Whether more than this part of what the call may cost is left.
    #[must_use]
    pub fn has_left(&self, part: u32) -> bool {
        let left =
            |most: u32, used: u32| most.saturating_sub(used) > most.checked_div(part).unwrap_or(0);
        left(self.allowed.reads, self.reads) && left(MOST_STEPS, self.steps)
    }

    /// Count a step of this call.
    ///
    /// # Errors
    /// [`Wrong::TooMuch`].
    pub fn step(&mut self) -> Result<(), Wrong> {
        self.steps = self.steps.saturating_add(1);
        self.clock = self.clock.saturating_add(1);
        if let Some(left) = self.granted.checked_sub(1) {
            self.granted = left;
            return Ok(());
        }
        let late = self.disk.now() >= self.allowed.until;
        if late || self.steps > MOST_STEPS {
            return Err(Wrong::TooMuch);
        }
        Ok(())
    }

    /// Have the disk read into the memory, if this call may. Twice at most:
    /// a driver that was started again has lost nothing that matters to
    /// whoever only reads.
    fn fetch(&mut self, first: u64, count: u64) -> Result<(), Wrong> {
        for _ in 0..2 {
            let is = self.is()?;
            let end = first.checked_add(count);
            if end.is_none_or(|end| end > is.sectors) {
                return Err(damaged("a place beyond the disk", first));
            }
            self.allows()?;
            if self.disk.read(first, count) == Some(is.epoch) {
                return Ok(());
            }
            self.is = None;
        }
        Err(Wrong::Failed)
    }

    /// How many of these sectors the disk has: a disk's last block may be
    /// one of fewer. If it has not even the first, that is for whoever
    /// reads them to say.
    fn inside(&mut self, first: u64, count: u64) -> Result<u64, Wrong> {
        let left = self.is()?.sectors.saturating_sub(first);
        Ok(if left == 0 { count } else { count.min(left) })
    }

    /// The block of this number. What of it the disk doesn't have, being at
    /// an end, is nought.
    ///
    /// # Errors
    /// [`Wrong`].
    pub fn block(&mut self, number: u64) -> Result<&[u8; BLOCK], Wrong> {
        self.step()?;
        self.is()?;
        if !self.held.iter().any(|held| held.number == Some(number)) {
            let row = self.empties()?;
            let first = number.saturating_mul(SECTORS);
            let count = self.inside(first, SECTORS)?;
            self.fetch(first, count)?;
            let row = self.held.get_mut(row).ok_or(Wrong::Failed)?;
            let bytes = usize::try_from(count).map_or(0, |count| count.saturating_mul(SECTOR));
            let (there, beyond) = row.bytes.split_at_mut_checked(bytes).ok_or(Wrong::Failed)?;
            if !self.disk.copy(0, there) {
                return Err(Wrong::Failed);
            }
            beyond.fill(0);
            row.number = Some(number);
        }
        Ok(&self.row(number)?.bytes)
    }

    /// The row with this block, which is used now.
    fn row(&mut self, number: u64) -> Result<&mut Held, Wrong> {
        let row = self.held.iter_mut();
        let row = row.into_iter().find(|held| held.number == Some(number));
        let row = row.ok_or(Wrong::Failed)?;
        row.used = self.clock;
        Ok(row)
    }

    /// Which row has nothing in it now. One that had nothing goes first,
    /// then what was used least lately, which is written if it has to be.
    fn empties(&mut self) -> Result<usize, Wrong> {
        let age = |(_, held): &(usize, &Held)| held.number.map(|_| held.used);
        let oldest = self.held.iter().enumerate().min_by_key(age);
        let (index, held) = oldest.ok_or(Wrong::Failed)?;
        if let (Some(number), true) = (held.number, held.changed) {
            self.sends(number)?;
        }
        let row = self.held.get_mut(index).ok_or(Wrong::Failed)?;
        row.number = None;
        Ok(index)
    }

    /// The block of this number, to be changed.
    ///
    /// # Errors
    /// [`Wrong`].
    pub fn change(&mut self, number: u64) -> Result<&mut [u8; BLOCK], Wrong> {
        self.block(number)?;
        self.changed(number)
    }

    /// The block of this number, whatever was in it before: all noughts,
    /// to be written.
    ///
    /// # Errors
    /// [`Wrong`].
    pub fn blank(&mut self, number: u64) -> Result<&mut [u8; BLOCK], Wrong> {
        self.step()?;
        self.is()?;
        if !self.held.iter().any(|held| held.number == Some(number)) {
            let row = self.empties()?;
            let row = self.held.get_mut(row).ok_or(Wrong::Failed)?;
            row.number = Some(number);
        }
        let bytes = self.changed(number)?;
        bytes.fill(0);
        Ok(bytes)
    }

    fn changed(&mut self, number: u64) -> Result<&mut [u8; BLOCK], Wrong> {
        if self.lost {
            return Err(Wrong::Failed);
        }
        self.open = true;
        let row = self.row(number)?;
        row.changed = true;
        Ok(&mut row.bytes)
    }

    /// Nobody needs what this block has, so it isn't to be written.
    pub fn drops(&mut self, number: u64) {
        for held in self.held.iter_mut() {
            if held.number == Some(number) {
                held.number = None;
                held.changed = false;
            }
        }
    }

    /// Write this block of the table, and those that follow it and have to
    /// be written too.
    fn sends(&mut self, first: u64) -> Result<(), Wrong> {
        // Until it has said what it is, the driver may be at work in the
        // memory.
        self.is()?;
        let most = self.disk.room() / BLOCK;
        let mut count = 0usize;
        while count < most {
            let number = u64::try_from(count).ok().and_then(|n| first.checked_add(n));
            let is = |held: &&Held| held.changed && held.number == number && number.is_some();
            let Some(held) = self.held.iter().find(is) else {
                break;
            };
            if !self.disk.put(count.saturating_mul(BLOCK), &held.bytes) {
                return Err(Wrong::Failed);
            }
            count = count.saturating_add(1);
        }
        let blocks = u64::try_from(count).map_err(|_| Wrong::Failed)?;
        self.allows()?;
        self.stores(first, blocks)?;
        let end = first.saturating_add(blocks);
        for held in self.held.iter_mut() {
            if held
                .number
                .is_some_and(|number| (first..end).contains(&number))
            {
                held.changed = false;
            }
        }
        Ok(())
    }

    /// Whether the call may use the disk once more, which it does.
    fn allows(&mut self) -> Result<(), Wrong> {
        if self.reads >= self.allowed.reads && self.granted == 0 {
            return Err(Wrong::TooMuch);
        }
        self.reads = self.reads.saturating_add(1);
        Ok(())
    }

    /// Have the disk write so many blocks from the memory, once: what a
    /// driver that was started again has lost of the writes before this one
    /// can't be told, so all of them are lost then.
    fn stores(&mut self, first: u64, blocks: u64) -> Result<(), Wrong> {
        let is = self.is()?;
        if self.lost || blocks == 0 {
            return Err(Wrong::Failed);
        }
        let first = first.checked_mul(SECTORS);
        let count = blocks.checked_mul(SECTORS);
        // The last block of a disk may have fewer: of that it has all that
        // was ever read.
        let left = first.and_then(|first| is.sectors.checked_sub(first));
        let short = |count: &u64| {
            left.is_some_and(|left| (1..SECTORS).contains(&count.saturating_sub(left)))
        };
        let count = if count.as_ref().is_some_and(short) {
            left
        } else {
            count
        };
        let end = first
            .zip(count)
            .and_then(|(first, count)| first.checked_add(count));
        let (Some(first), Some(count), Some(end)) = (first, count, end) else {
            return Err(Wrong::Failed);
        };
        if end > is.sectors {
            return Err(damaged("a place beyond the disk", first));
        }
        self.open = true;
        if self.disk.write(first, count) != Some(is.epoch) {
            self.is = None;
            self.lost = true;
            return Err(Wrong::Failed);
        }
        Ok(())
    }

    /// Write these bytes to whole blocks from this one on, now. What there
    /// is behind the last of them in its block is noughts.
    ///
    /// # Errors
    /// [`Wrong`].
    pub fn writes(&mut self, first: u64, bytes: &[u8]) -> Result<(), Wrong> {
        let mut at = first;
        let room = self.disk.room() / BLOCK;
        if room == 0 {
            return Err(Wrong::Failed);
        }
        for part in bytes.chunks(room.saturating_mul(BLOCK)) {
            self.step()?;
            self.allows()?;
            at = self.writes_part(at, part)?;
        }
        Ok(())
    }

    /// As much of it as there is room for in the memory. The answer: the
    /// block behind it.
    fn writes_part(&mut self, first: u64, part: &[u8]) -> Result<u64, Wrong> {
        self.is()?;
        let blocks = part.len().div_ceil(BLOCK);
        let all = blocks.saturating_mul(BLOCK);
        let rest = all.saturating_sub(part.len());
        let there = self.disk.put(0, part)
            && self
                .disk
                .put(part.len(), NOUGHTS.get(..rest).unwrap_or(&[]));
        if !there {
            return Err(Wrong::Failed);
        }
        let blocks = u64::try_from(blocks).map_err(|_| Wrong::Failed)?;
        let end = first.saturating_add(blocks);
        for number in first..end {
            self.drops(number);
        }
        self.stores(first, blocks)?;
        Ok(end)
    }

    /// Write one block whatever the call has cost: the step that makes a
    /// new state out of what was written must not end for want of time.
    ///
    /// # Errors
    /// [`Wrong`]; nobody knows what the block has then.
    pub fn writes_last(&mut self, number: u64, bytes: &[u8; BLOCK]) -> Result<(), Wrong> {
        self.reads = self.reads.saturating_add(1);
        self.writes_part(number, bytes).map(drop)
    }

    /// Write all that was changed in the table.
    ///
    /// # Errors
    /// [`Wrong`].
    pub fn settles(&mut self) -> Result<(), Wrong> {
        for _ in 0..self.held.len() {
            self.step()?;
            let changed = self.held.iter().filter(|held| held.changed);
            let Some(first) = changed.filter_map(|held| held.number).min() else {
                return Ok(());
            };
            self.sends(first)?;
        }
        Ok(())
    }

    /// Have on the disk for certain all that was written, whatever the call
    /// has cost.
    ///
    /// # Errors
    /// [`Wrong::Failed`]: some of it may not be.
    pub fn flushes(&mut self) -> Result<(), Wrong> {
        let is = self.is()?;
        if self.lost || self.held.iter().any(|held| held.changed) {
            return Err(Wrong::Failed);
        }
        self.reads = self.reads.saturating_add(1);
        let flushed = self.disk.flush();
        if flushed == Flushed::By(is.epoch) {
            self.open = false;
            return Ok(());
        }
        // Only the driver's own word is a refusal. One that was busy for
        // too long has perhaps done it, and is asked again later.
        self.refused |= flushed == Flushed::Refused;
        self.lost = true;
        self.is = None;
        Err(Wrong::Failed)
    }

    /// Whether something that was written since the last flush is lost, or
    /// may be.
    #[must_use]
    pub const fn lost(&self) -> bool {
        self.lost
    }

    /// Whether a driver has ever refused a flush and gone on. What was
    /// written before it may be forgotten, whatever it says later.
    #[must_use]
    pub const fn refused(&self) -> bool {
        self.refused
    }

    /// Whoever wrote since the last flush has given up what is changed in
    /// the table, and all else too unless it is still `needed`.
    pub fn gives_up(&mut self, needed: bool) {
        for held in self.held.iter_mut().filter(|held| held.changed) {
            held.number = None;
            held.changed = false;
        }
        self.open = needed;
        self.lost = false;
    }

    /// The bytes of the disk from this one on. If they are few they go
    /// through the table.
    ///
    /// # Errors
    /// [`Wrong`]; nobody knows what is in `into` then.
    pub fn bytes(&mut self, at: u64, into: &mut [u8]) -> Result<(), Wrong> {
        let few = into.len() <= BLOCK;
        let size = u64::try_from(if few { BLOCK } else { SECTOR }).unwrap_or(u64::MAX);
        let mut number = at.checked_div(size).ok_or(Wrong::Failed)?;
        let inside = at.checked_rem(size).and_then(|n| usize::try_from(n).ok());
        let mut inside = inside.ok_or(Wrong::Failed)?;
        let mut rest = into;
        while !rest.is_empty() {
            let need = inside.saturating_add(rest.len());
            let (units, here) = if few {
                (1, BLOCK)
            } else {
                let units = need.div_ceil(SECTOR).min(self.disk.room() / SECTOR);
                (units, units.saturating_mul(SECTOR))
            };
            let now = here.saturating_sub(inside).min(rest.len());
            if now == 0 {
                return Err(Wrong::Failed);
            }
            let (to, later) = rest.split_at_mut(now);
            let units = u64::try_from(units).map_err(|_| Wrong::Failed)?;
            if few {
                let block = self.block(number)?;
                for (to, from) in to.iter_mut().zip(block.iter().skip(inside)) {
                    *to = *from;
                }
            } else {
                self.step()?;
                self.fetch(number, units)?;
                if !self.disk.copy(inside, to) {
                    return Err(Wrong::Failed);
                }
            }
            number = number.checked_add(units).ok_or(Wrong::Failed)?;
            inside = 0;
            rest = later;
        }
        Ok(())
    }
}
