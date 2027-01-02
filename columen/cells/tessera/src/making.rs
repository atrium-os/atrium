//! The one pack that is being written
//! (docs/spec/columen-store-writing.md §3). Blobs go to the disk as they
//! come; what is in front of them, and names them, is written last. Nothing
//! on the disk names the pack before the commit that ends it.

use crate::packs::{Hash, MOST_BLOB};
use crate::runs::Run;
use columen_files::blocks::{Blocks, Disk, BLOCK};
use columen_files::Wrong;
use tessera_decode::codec::{
    off, BLOB_DESCRIPTOR_SIZE, MAGIC_BLOB, MAGIC_PACK, MAGIC_PACK_END, PACK_INDEX_ENTRY_SIZE,
};
use tessera_decode::crc;

/// How many blobs a pack has room for: two blocks of its index.
pub const MOST_BLOBS: usize = 2 * BLOCK / PACK_INDEX_ENTRY_SIZE;
/// The blocks before its blobs: the first one, the index, the filter.
const FRONT: u64 = 4;
/// And with the one behind them.
const AROUND: u64 = FRONT + 1;
/// The most blocks of a pack.
pub const MOST_BLOCKS: u64 = 1024;
/// Blobs begin at multiples of this.
const ALIGN: usize = 64;
/// The bytes of the filter that says which blobs aren't in it.
const FILTER: usize = 256;
/// How much is held before it is written.
const TAIL: usize = 1 << 16;

const _: () = assert!(TAIL.is_multiple_of(BLOCK) && MOST_BLOB <= 256 * BLOCK);

/// What a blob is, in a pack's index.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum What {
    /// It says where the bytes of a file are, or names, or has them.
    Manifest = 1,
    /// It is a piece of a file.
    Piece = 2,
}

/// A blob of the pack.
#[derive(Clone, Copy, Debug)]
struct Blob {
    name: Hash,
    /// Where it begins behind [`FRONT`]: what is before its bytes.
    at: u32,
    length: u32,
    what: u32,
}

/// The pack.
pub struct Making {
    /// The run of free blocks that it is at the beginning of. Nothing if
    /// there is no pack.
    run: Option<Run>,
    blobs: [Blob; MOST_BLOBS],
    count: usize,
    /// How many bytes there are behind [`FRONT`].
    length: usize,
    /// How many of them are written. The rest is in `tail`.
    written: usize,
    /// The checksum of what is written.
    sum: u32,
    /// It was ended, though perhaps for no commit: nothing more goes into
    /// it.
    ended: bool,
    tail: [u8; TAIL],
    /// How it was when [`Self::marks`] was called, and what of `tail` had
    /// something in it.
    mark: Mark,
    before: [u8; TAIL],
    /// For what is in front.
    front: [u8; FRONT_BYTES],
}

const FRONT_BYTES: usize = 4 * BLOCK;

/// How far a pack was.
#[derive(Clone, Copy)]
struct Mark {
    run: Option<Run>,
    ended: bool,
    length: usize,
    written: usize,
    sum: u32,
}

/// A pack that has been ended.
#[derive(Clone, Copy, Debug)]
pub struct Made {
    /// Its name.
    pub name: [u8; 16],
    /// The free run that it was put into.
    pub run: Run,
    /// How many blocks it has, from the first one of that on.
    pub blocks: u64,
    /// How many blobs.
    pub blobs: u32,
}

fn copy(to: &mut [u8], at: usize, from: &[u8]) -> Option<()> {
    let to = to.get_mut(at..at.checked_add(from.len())?)?;
    to.copy_from_slice(from);
    Some(())
}

impl Making {
    /// No pack.
    pub const NONE: Making = Making {
        run: None,
        blobs: [Blob {
            name: [0; 32],
            at: 0,
            length: 0,
            what: 0,
        }; MOST_BLOBS],
        count: 0,
        length: 0,
        written: 0,
        sum: 0,
        ended: false,
        tail: [0; TAIL],
        mark: Mark {
            run: None,
            ended: false,
            length: 0,
            written: 0,
            sum: 0,
        },
        before: [0; TAIL],
        front: [0; FRONT_BYTES],
    };

    /// Begin one at the beginning of this run.
    pub fn begins(&mut self, run: Run) {
        self.run = Some(run);
        self.ended = false;
        self.count = 0;
        self.length = 0;
        self.written = 0;
        self.sum = u32::MAX;
    }

    /// There is none any more. The run that it was in.
    pub fn gives_up(&mut self) -> Option<Run> {
        self.count = 0;
        self.run.take()
    }

    /// Remember how it is now, for [`Self::goes_back`].
    pub fn marks(&mut self) {
        self.mark = Mark {
            run: self.run,
            ended: self.ended,
            length: self.length,
            written: self.written,
            sum: self.sum,
        };
        let held = self.length.saturating_sub(self.written);
        let both = self.before.get_mut(..held).zip(self.tail.get(..held));
        if let Some((to, from)) = both {
            to.copy_from_slice(from);
        }
    }

    /// Nothing that was put into it since the mark is wanted: if it is still
    /// the same pack it is as it was then, and if it was begun since there
    /// is none. What has been written of it meanwhile is written over.
    pub fn goes_back(&mut self) {
        let mark = self.mark;
        let Some(run) = self.run else {
            return;
        };
        if mark.run.is_none_or(|was| was.start != run.start) || self.length < mark.length {
            self.gives_up();
            return;
        }
        self.ended = mark.ended;
        self.length = mark.length;
        self.written = mark.written;
        self.sum = mark.sum;
        let held = mark.length.saturating_sub(mark.written);
        let both = self.tail.get_mut(..held).zip(self.before.get(..held));
        if let Some((to, from)) = both {
            to.copy_from_slice(from);
        }
        // They may have been sorted by their names since.
        let mut count = 0;
        for at in 0..self.count {
            let blob = self.blobs.get(at).copied();
            let is_older = |blob: &Blob| usize::try_from(blob.at).is_ok_and(|at| at < mark.length);
            if let Some(blob) = blob.filter(is_older) {
                if let Some(place) = self.blobs.get_mut(count) {
                    *place = blob;
                    count = count.saturating_add(1);
                }
            }
        }
        self.count = count;
    }

    /// Whether one was begun.
    #[must_use]
    pub const fn begun(&self) -> bool {
        self.run.is_some()
    }

    /// Whether there is anything in it.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The names of what is in it.
    pub fn names(&self) -> impl Iterator<Item = &Hash> {
        self.blobs.iter().take(self.count).map(|blob| &blob.name)
    }

    /// Whether a blob of so many bytes fits, if it may have no more than
    /// this many blocks.
    #[must_use]
    pub fn has_room(&self, bytes: usize, most: u64) -> bool {
        let Some(run) = self.run.filter(|_| !self.ended) else {
            return false;
        };
        let most = most.min(run.length).min(MOST_BLOCKS);
        let room = usize::try_from(most.saturating_sub(AROUND)).unwrap_or(0);
        let need = bytes.saturating_add(BLOB_DESCRIPTOR_SIZE + ALIGN);
        self.count < MOST_BLOBS && self.length.saturating_add(need) <= room.saturating_mul(BLOCK)
    }

    /// How many bytes of it are not written yet, and whether it is ended.
    #[cfg(test)]
    pub(crate) const fn at_hand(&self) -> (usize, bool) {
        (self.length.saturating_sub(self.written), self.ended)
    }

    /// How many blocks it would take if it were ended now.
    #[must_use]
    pub fn blocks(&self) -> u64 {
        if self.run.is_none() {
            return 0;
        }
        let data = u64::try_from(self.length.div_ceil(BLOCK)).unwrap_or(u64::MAX);
        data.saturating_add(AROUND)
    }

    /// The run that it is in.
    #[must_use]
    pub const fn run(&self) -> Option<Run> {
        self.run
    }

    /// Put a blob into it, for which there is room.
    ///
    /// # Errors
    /// [`Wrong`]. The pack has to be given up then.
    pub fn puts<D: Disk>(
        &mut self,
        blocks: &mut Blocks<'_, D>,
        name: &Hash,
        what: What,
        bytes: &[u8],
    ) -> Result<(), Wrong> {
        if !self.has_room(bytes.len(), u64::MAX) {
            return Err(Wrong::Failed);
        }
        let at = u32::try_from(self.length).map_err(|_| Wrong::Failed)?;
        let length = u32::try_from(bytes.len()).map_err(|_| Wrong::Failed)?;
        let mut head = [0; BLOB_DESCRIPTOR_SIZE];
        copy(&mut head, 0, MAGIC_BLOB).ok_or(Wrong::Failed)?;
        copy(&mut head, 4, &length.to_le_bytes()).ok_or(Wrong::Failed)?;
        self.appends(blocks, &head)?;
        self.appends(blocks, bytes)?;
        let rest = self.length.wrapping_neg() % ALIGN;
        self.appends(blocks, [0; ALIGN].get(..rest).unwrap_or(&[]))?;
        // The same blob twice, as two people may have it, is named once.
        if self.names().any(|has| has == name) {
            return Ok(());
        }
        let place = self.blobs.get_mut(self.count).ok_or(Wrong::Failed)?;
        *place = Blob {
            name: *name,
            at,
            length,
            what: match what {
                What::Manifest => 1,
                What::Piece => 2,
            },
        };
        self.count = self.count.saturating_add(1);
        Ok(())
    }

    fn appends<D: Disk>(&mut self, blocks: &mut Blocks<'_, D>, bytes: &[u8]) -> Result<(), Wrong> {
        let mut rest = bytes;
        while !rest.is_empty() {
            let held = self.length.saturating_sub(self.written);
            let now = rest.len().min(TAIL.saturating_sub(held));
            let (here, later) = rest.split_at(now);
            copy(&mut self.tail, held, here).ok_or(Wrong::Failed)?;
            self.length = self.length.saturating_add(now);
            rest = later;
            if held.saturating_add(now) == TAIL {
                self.sends(blocks)?;
            }
        }
        Ok(())
    }

    /// Write what is held.
    fn sends<D: Disk>(&mut self, blocks: &mut Blocks<'_, D>) -> Result<(), Wrong> {
        let held = self.length.saturating_sub(self.written);
        let bytes = self.tail.get(..held).ok_or(Wrong::Failed)?;
        if bytes.is_empty() {
            return Ok(());
        }
        let block = u64::try_from(self.written / BLOCK).ok();
        let block = block.and_then(|n| n.checked_add(FRONT));
        let start = self.run.ok_or(Wrong::Failed)?.start;
        let block = block.and_then(|n| n.checked_add(start));
        blocks.writes(block.ok_or(Wrong::Failed)?, bytes)?;
        self.sum = crc::update(self.sum, bytes);
        self.written = self.length;
        Ok(())
    }

    /// Read a blob that is in it into `into`: how long it is. Nothing if it
    /// isn't in it.
    ///
    /// # Errors
    /// [`Wrong`].
    pub fn reads<D: Disk>(
        &self,
        blocks: &mut Blocks<'_, D>,
        name: &Hash,
        into: &mut [u8],
    ) -> Result<Option<usize>, Wrong> {
        let blob = self.blobs.iter().take(self.count);
        let mut blob = blob.filter(|blob| blob.name == *name);
        let (Some(blob), Some(run)) = (blob.next(), self.run) else {
            return Ok(None);
        };
        let size = |n: u32| usize::try_from(n).map_err(|_| Wrong::Failed);
        let length = size(blob.length)?;
        let at = size(blob.at)?.saturating_add(BLOB_DESCRIPTOR_SIZE);
        let to = into.get_mut(..length).ok_or(Wrong::Failed)?;
        // Some of it may be on the disk, and the rest is here.
        let there = self.written.saturating_sub(at).min(length);
        let (from_disk, from_here) = to.split_at_mut(there);
        if !from_disk.is_empty() {
            let first = run.start.saturating_add(FRONT);
            let size = u64::try_from(BLOCK).map_err(|_| Wrong::Failed)?;
            let first = first.checked_mul(size);
            let at = u64::try_from(at).ok();
            let at = first.zip(at).and_then(|(first, at)| first.checked_add(at));
            blocks.bytes(at.ok_or(Wrong::Failed)?, from_disk)?;
        }
        let inside = at.saturating_add(there).saturating_sub(self.written);
        let here = inside.checked_add(from_here.len());
        let here = here.and_then(|end| self.tail.get(inside..end));
        from_here.copy_from_slice(here.ok_or(Wrong::Failed)?);
        Ok(Some(length))
    }

    /// Write the rest of it. It is in no table yet.
    ///
    /// # Errors
    /// [`Wrong`].
    pub fn ends<D: Disk>(
        &mut self,
        blocks: &mut Blocks<'_, D>,
        volume: &[u8; 16],
        generation: u64,
    ) -> Result<Made, Wrong> {
        let run = self.run.ok_or(Wrong::Failed)?;
        // Nothing is added from here on, so this can be done once more
        // after something else has failed.
        self.ended = true;
        let data = self.written_all(blocks)?;
        let end = FRONT.saturating_add(data);
        let count = u32::try_from(self.count).map_err(|_| Wrong::Failed)?;
        let mut last = [0u8; 16];
        copy(&mut last, 0, MAGIC_PACK_END).ok_or(Wrong::Failed)?;
        copy(&mut last, off::PF_BLOB_COUNT_CHECK, &count.to_le_bytes()).ok_or(Wrong::Failed)?;
        copy(&mut last, off::PF_CRC32_PACK, &(!self.sum).to_le_bytes()).ok_or(Wrong::Failed)?;
        blocks.writes(run.start.saturating_add(end), &last)?;

        let name = self
            .fronts(volume, generation, run, end)
            .ok_or(Wrong::Failed)?;
        blocks.writes(run.start, &self.front)?;
        Ok(Made {
            name,
            run,
            blocks: end.saturating_add(1),
            blobs: count,
        })
    }

    /// Have all its blobs written. How many blocks they are.
    fn written_all<D: Disk>(&mut self, blocks: &mut Blocks<'_, D>) -> Result<u64, Wrong> {
        self.sends(blocks)?;
        u64::try_from(self.length.div_ceil(BLOCK)).map_err(|_| Wrong::Failed)
    }

    /// What is before the blobs, and the pack's name: no other has it,
    /// since no other of this volume has this generation and place.
    fn fronts(
        &mut self,
        volume: &[u8; 16],
        generation: u64,
        run: Run,
        end: u64,
    ) -> Option<[u8; 16]> {
        let blobs = self.blobs.get_mut(..self.count)?;
        blobs.sort_unstable_by_key(|blob| blob.name);
        let front = &mut self.front;
        front.fill(0);
        let mut says = [0; 32];
        copy(&mut says, 0, volume)?;
        copy(&mut says, 16, &generation.to_le_bytes())?;
        copy(&mut says, 24, &run.start.to_le_bytes())?;
        let name: [u8; 16] = *columen_blake3::hash(&says).first_chunk()?;

        let count = u32::try_from(blobs.len()).ok()?;
        let bits = u32::try_from(FILTER.checked_mul(8)?).ok()?;
        // As many probes as leave half of the bits nought (ln 2).
        let probes = bits.checked_div(count.max(1))?.checked_mul(693)?;
        let probes = (probes / 1000).clamp(1, 16);
        let filter = 3 * BLOCK;
        for (at, blob) in (BLOCK..).step_by(PACK_INDEX_ENTRY_SIZE).zip(blobs.iter()) {
            let mut entry = [0; PACK_INDEX_ENTRY_SIZE];
            copy(&mut entry, 0, &blob.name)?;
            copy(
                &mut entry,
                off::IE_DATA_OFFSET,
                &u64::from(blob.at).to_le_bytes(),
            )?;
            copy(&mut entry, off::IE_DATA_SIZE, &blob.length.to_le_bytes())?;
            copy(&mut entry, 44, &blob.what.to_le_bytes())?;
            copy(front, at, &entry)?;
            let (first, second) = blob.name.split_first_chunk::<8>()?;
            let first = u64::from_le_bytes(*first);
            let second = u64::from_le_bytes(*second.first_chunk()?).max(1);
            for probe in 0..probes {
                let bit = u64::from(probe).wrapping_mul(second).wrapping_add(first);
                let bit = usize::try_from(bit.checked_rem(u64::from(bits))?).ok()?;
                let place = front.get_mut(filter.checked_add(bit / 8)?)?;
                *place |= 1u8.checked_shl(u32::try_from(bit % 8).ok()?)?;
            }
        }

        let bytes = |blocks: u64| blocks.checked_mul(u64::try_from(BLOCK).ok()?);
        let length = u64::try_from(self.length).ok()?;
        copy(front, 0, MAGIC_PACK)?;
        copy(front, 8, &1u32.to_le_bytes())?;
        copy(front, 12, &2u32.to_le_bytes())?;
        copy(front, off::PH_PACK_ID, &name)?;
        copy(front, 40, &generation.to_le_bytes())?;
        copy(front, off::PH_BLOB_COUNT, &count.to_le_bytes())?;
        copy(front, off::PH_INDEX_BLOCKS, &2u32.to_le_bytes())?;
        let filter = u32::try_from(FILTER).ok()?;
        copy(front, off::PH_BLOOM_BYTES, &filter.to_le_bytes())?;
        copy(front, off::PH_BLOOM_HASH_COUNT, &probes.to_le_bytes())?;
        copy(front, off::PH_DATA_OFFSET, &bytes(FRONT)?.to_le_bytes())?;
        copy(front, off::PH_DATA_LENGTH, &length.to_le_bytes())?;
        let all = bytes(end.checked_add(1)?)?;
        copy(front, off::PH_TOTAL_PACK_BYTES, &all.to_le_bytes())?;
        let sum = crc::crc32(front.get(..off::PH_CRC32)?);
        copy(front, off::PH_CRC32, &sum.to_le_bytes())?;
        Some(name)
    }
}
