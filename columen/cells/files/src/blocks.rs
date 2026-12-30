//! Reading a disk whose driver is not trusted: what it reads comes into
//! memory that is shared with it, and is copied from there before anybody
//! looks at it. A table keeps the blocks that were used last. Each call has
//! a limit on what it may cost.

use crate::{damaged, Allowed, Wrong};

/// The bytes of a block of the table.
pub const BLOCK: usize = 4096;
/// The bytes of a sector, in which a driver counts.
pub const SECTOR: usize = 512;
/// How many steps from block to block a call may take, whether or not they
/// are in the table.
pub const MOST_STEPS: u32 = 1 << 14;

const SECTORS: u64 = 8;
const _: () = assert!(BLOCK == 8 * SECTOR);

/// A disk, and memory that is shared with its driver.
pub trait Disk {
    /// How many sectors it has. Nothing if there is no disk now.
    fn sectors(&mut self) -> Option<u64>;
    /// How many bytes the memory has: some blocks.
    fn room(&self) -> usize;
    /// Read so many sectors from this one on to the beginning of the
    /// memory. Whether it was done.
    fn read(&mut self, first: u64, count: u64) -> bool;
    /// Copy what is in the memory from this byte on. Whether all of that is
    /// in it.
    fn copy(&self, at: usize, into: &mut [u8]) -> bool;
    /// The time counter.
    fn now(&self) -> u64;
}

/// A row of the table.
#[derive(Clone, Copy)]
pub struct Held {
    /// Which block, if any.
    number: Option<u64>,
    /// When it was used last, in steps.
    used: u64,
    bytes: [u8; BLOCK],
}

impl Held {
    /// A row with nothing in it.
    pub const NONE: Held = Held {
        number: None,
        used: 0,
        bytes: [0; BLOCK],
    };
}

/// A disk with its table.
pub struct Blocks<'m, D> {
    disk: D,
    held: &'m mut [Held],
    clock: u64,
    allowed: Allowed,
    reads: u32,
    steps: u32,
}

impl<'m, D: Disk> Blocks<'m, D> {
    /// This disk, with these rows for its table. Nothing may be read before
    /// [`Self::begins`].
    pub fn new(disk: D, held: &'m mut [Held]) -> Blocks<'m, D> {
        Blocks {
            disk,
            held,
            clock: 0,
            allowed: Allowed { reads: 0, until: 0 },
            reads: 0,
            steps: 0,
        }
    }

    /// How many blocks the disk has.
    ///
    /// # Errors
    /// [`Wrong::Failed`].
    pub fn count(&mut self) -> Result<u64, Wrong> {
        let sectors = self.disk.sectors().ok_or(Wrong::Failed)?;
        Ok(sectors / SECTORS)
    }

    /// A call begins, which may cost no more than this.
    pub fn begins(&mut self, allowed: Allowed) {
        self.allowed = allowed;
        self.reads = 0;
        self.steps = 0;
    }

    /// How often the disk was read since then.
    #[must_use]
    pub const fn reads(&self) -> u32 {
        self.reads
    }

    /// Count a step of this call.
    ///
    /// # Errors
    /// [`Wrong::TooMuch`].
    pub fn step(&mut self) -> Result<(), Wrong> {
        self.steps = self.steps.saturating_add(1);
        self.clock = self.clock.saturating_add(1);
        let late = self.disk.now() >= self.allowed.until;
        if late || self.steps > MOST_STEPS {
            return Err(Wrong::TooMuch);
        }
        Ok(())
    }

    /// Have the disk read into the memory, if this call may.
    fn fetch(&mut self, first: u64, count: u64) -> Result<(), Wrong> {
        let end = first.checked_add(count);
        let sectors = self.disk.sectors().ok_or(Wrong::Failed)?;
        if end.is_none_or(|end| end > sectors) {
            return Err(damaged("a place beyond the disk", first));
        }
        if self.reads >= self.allowed.reads {
            return Err(Wrong::TooMuch);
        }
        self.reads = self.reads.saturating_add(1);
        self.disk
            .read(first, count)
            .then_some(())
            .ok_or(Wrong::Failed)
    }

    /// The block of this number.
    ///
    /// # Errors
    /// [`Wrong`].
    pub fn block(&mut self, number: u64) -> Result<&[u8; BLOCK], Wrong> {
        self.step()?;
        let clock = self.clock;
        let has = |held: &Held| held.number == Some(number);
        if !self.held.iter().any(has) {
            let first = number.checked_mul(SECTORS);
            self.fetch(first.unwrap_or(u64::MAX), SECTORS)?;
            // A row that has nothing goes first, then what was used least
            // lately.
            let age = |held: &&mut Held| held.number.map(|_| held.used);
            let oldest = self.held.iter_mut().min_by_key(age);
            let row = oldest.ok_or(Wrong::Failed)?;
            row.number = None;
            if !self.disk.copy(0, &mut row.bytes) {
                return Err(Wrong::Failed);
            }
            row.number = Some(number);
        }
        let row = self.held.iter_mut().find(|held| has(held));
        let row = row.ok_or(Wrong::Failed)?;
        row.used = clock;
        Ok(&row.bytes)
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
