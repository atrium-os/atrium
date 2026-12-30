//! Blobs in packs: where one is, by its hash, and its bytes, which have to
//! have that hash.

use crate::tree::{BLOBS, PACKS};
use columen_files::blocks::{Blocks, Disk, BLOCK};
use columen_files::{damaged, Wrong};
use core::cmp::Ordering;
use tessera_decode::codec::{self, off, BLOB_DESCRIPTOR_SIZE, PACK_INDEX_ENTRY_SIZE, PEL_MAGIC};
use tessera_decode::crc::stored_matches;
use tessera_decode::le::{u32_at, u64_at};
use tessera_decode::pack::{geom_from_header, Geometry};

/// A hash.
pub type Hash = [u8; 32];

/// The largest blob: Tessera cuts files into chunks of this at most.
pub const MOST_BLOB: usize = 1 << 18;
/// The most lists of the pieces of one pack.
const MOST_LISTS: usize = 8;

/// What a pack's entry in the table says (`tessera_registry_entry_t`).
const START: usize = 16;
const LENGTH: usize = 24;
const FLAGS: usize = 60;
/// Its flag that it lies in pieces, and that it is sealed for some people.
const IN_PIECES: u32 = 1 << 2;
const FOR_A_GROUP: u32 = 1 << 3;

const SIZE: u64 = 4096;
const _: () = assert!(BLOCK == 4096);

/// What the superblock says of where blobs are.
#[derive(Clone, Copy, Debug)]
pub struct Roots {
    /// The table of packs.
    pub packs: u64,
    /// The table of blobs, or nought.
    pub blobs: u64,
    /// The first block that is not the volume's.
    pub end: u64,
    /// That names are BLAKE3 and not SHA-256.
    pub blake3: bool,
}

impl Roots {
    /// The hash by which a blob of this volume is known.
    #[must_use]
    pub fn hash(&self, bytes: &[u8]) -> Hash {
        if self.blake3 {
            columen_blake3::hash(bytes)
        } else {
            let mut sha = columen_sha256::Sha256::new();
            sha.take(bytes);
            sha.done()
        }
    }
}

/// A pack.
#[derive(Clone, Copy, Debug)]
struct Pack {
    /// Where it begins, or the list of its pieces.
    start: u64,
    /// How many blocks it has.
    length: u64,
    in_pieces: bool,
}

impl Pack {
    /// What its entry says. Nothing if it can't be read here.
    fn new(entry: &[u8; 64]) -> Option<Pack> {
        let flags = u32_at(entry, FLAGS)?;
        let pack = Pack {
            start: u64_at(entry, START)?,
            length: u64_at(entry, LENGTH)?,
            in_pieces: flags & IN_PIECES != 0,
        };
        (flags & FOR_A_GROUP == 0).then_some(pack)
    }

    /// Where on the volume this block of it is, and how many follow it
    /// there.
    fn place<D: Disk>(
        self,
        blocks: &mut Blocks<'_, D>,
        roots: &Roots,
        block: u64,
    ) -> Result<(u64, u64), Wrong> {
        let bad = damaged("a pack's place", self.start);
        let left = self.length.checked_sub(block).filter(|left| *left != 0);
        let left = left.ok_or(bad)?;
        let lies = |start: u64, inside: u64, left: u64| {
            let at = start.checked_add(inside)?;
            let end = at.checked_add(left)?;
            (end <= roots.end).then_some((at, left))
        };
        if !self.in_pieces {
            return lies(self.start, block, left).ok_or(bad);
        }
        let mut before = 0u64;
        let mut list = self.start;
        for _ in 0..MOST_LISTS {
            let bad = damaged("a list of a pack's pieces", list);
            if list == 0 || list >= roots.end {
                return Err(bad);
            }
            let bytes = blocks.block(list)?;
            let word = |at: usize| u64_at(bytes, at).ok_or(bad);
            // `pack_extent_list` wants a list to be the only one.
            if word(0)? != PEL_MAGIC || !stored_matches(bytes, off::PEL_CRC32) {
                return Err(bad);
            }
            let count = u32_at(bytes, off::PEL_EXTENT_COUNT).ok_or(bad)?;
            if count == 0 || count > codec::PEL_MAX_EXTENTS {
                return Err(bad);
            }
            let all = bytes.get(off::PEL_EXTENTS..).unwrap_or(&[]);
            let count = usize::try_from(count).map_err(|_| bad)?;
            for piece in all.as_chunks::<16>().0.iter().take(count) {
                let start = u64_at(piece, 0).ok_or(bad)?;
                let length = u64_at(piece, 8).ok_or(bad)?;
                let end = before.checked_add(length).filter(|_| length != 0);
                let end = end.ok_or(bad)?;
                if let (Some(inside), true) = (block.checked_sub(before), block < end) {
                    let here = length.saturating_sub(inside).min(left);
                    return lies(start, inside, here).ok_or(bad);
                }
                before = end;
            }
            list = word(24)?;
        }
        Err(bad)
    }

    /// Its bytes from this one on.
    fn bytes<D: Disk>(
        self,
        blocks: &mut Blocks<'_, D>,
        roots: &Roots,
        at: u64,
        into: &mut [u8],
    ) -> Result<(), Wrong> {
        let bad = damaged("a pack's place", self.start);
        let (mut at, mut rest) = (at, into);
        while !rest.is_empty() {
            let inside = at % SIZE;
            let (block, follow) = self.place(blocks, roots, at / SIZE)?;
            let here = follow.saturating_mul(SIZE).saturating_sub(inside);
            let now = usize::try_from(here).unwrap_or(usize::MAX).min(rest.len());
            let (to, later) = rest.split_at_mut(now);
            let from = block.checked_mul(SIZE).and_then(|b| b.checked_add(inside));
            blocks.bytes(from.ok_or(bad)?, to)?;
            let now = u64::try_from(now).map_err(|_| bad)?;
            at = at.checked_add(now).ok_or(bad)?;
            rest = later;
        }
        Ok(())
    }

    /// How it is laid out.
    fn geometry<D: Disk>(
        self,
        blocks: &mut Blocks<'_, D>,
        roots: &Roots,
    ) -> Result<Geometry, Wrong> {
        let bad = damaged("a pack's head", self.start);
        let bytes = self.length.checked_mul(SIZE).ok_or(bad)?;
        let (head, _) = self.place(blocks, roots, 0)?;
        let head = blocks.block(head)?;
        if u64_at(head, off::PH_TOTAL_PACK_BYTES) != Some(bytes) {
            return Err(bad);
        }
        geom_from_header(head, bytes).map_err(|_| bad)
    }

    /// Where in it the blob of this name is, and how long it is. Only what
    /// is on the way of the search is read of the index, which can be
    /// large.
    fn finds<D: Disk>(
        self,
        blocks: &mut Blocks<'_, D>,
        roots: &Roots,
        name: &Hash,
    ) -> Result<Option<(u64, u32)>, Wrong> {
        let bad = damaged("a pack's index", self.start);
        let all = self.geometry(blocks, roots)?;
        let (mut low, mut high) = (0u32, all.blob_count);
        while low < high {
            let middle = low.midpoint(high);
            let size = u64::try_from(PACK_INDEX_ENTRY_SIZE).map_err(|_| bad)?;
            let at = u64::from(middle).checked_mul(size);
            let at = at.and_then(|at| at.checked_add(all.index_off)).ok_or(bad)?;
            let mut entry = [0u8; PACK_INDEX_ENTRY_SIZE];
            self.bytes(blocks, roots, at, &mut entry)?;
            let has = entry.get(..name.len()).ok_or(bad)?;
            match has.cmp(&name[..]) {
                Ordering::Less => low = middle.saturating_add(1),
                Ordering::Greater => high = middle,
                Ordering::Equal => {
                    let from = u64_at(&entry, off::IE_DATA_OFFSET).ok_or(bad)?;
                    let length = u32_at(&entry, off::IE_DATA_SIZE).ok_or(bad)?;
                    let head = u64::try_from(BLOB_DESCRIPTOR_SIZE).map_err(|_| bad)?;
                    let begin = from.checked_add(head).ok_or(bad)?;
                    let end = begin.checked_add(u64::from(length)).ok_or(bad)?;
                    let at = begin.checked_add(all.data_off).ok_or(bad)?;
                    return (end <= all.data_len)
                        .then_some(Some((at, length)))
                        .ok_or(bad);
                }
            }
        }
        Ok(None)
    }
}

/// Read the blob of this name into `into`. The answer: how long it is.
///
/// # Errors
/// [`Wrong`]. No byte of `into` is good then.
pub fn blob<D: Disk>(
    blocks: &mut Blocks<'_, D>,
    roots: &Roots,
    name: &Hash,
    into: &mut [u8],
) -> Result<usize, Wrong> {
    let number = u64::from_be_bytes(*name.first_chunk().unwrap_or(&[0; 8]));
    let (pack, at, length) =
        finds(blocks, roots, name)?.ok_or(damaged("a blob is gone", number))?;
    let length = usize::try_from(length).ok();
    let to = length.and_then(|length| into.get_mut(..length));
    let to = to.ok_or(damaged("a blob is too long", number))?;
    pack.bytes(blocks, roots, at, to)?;
    if roots.hash(to) != *name {
        return Err(damaged("a blob is not what its name says", number));
    }
    Ok(to.len())
}

/// The pack with this blob, where in it, and how long it is. What is
/// damaged beside it is no matter, unless it is found nowhere.
fn finds<D: Disk>(
    blocks: &mut Blocks<'_, D>,
    roots: &Roots,
    name: &Hash,
) -> Result<Option<(Pack, u64, u32)>, Wrong> {
    let mut damage = None;
    // The table of blobs is a help that may be out of date.
    let mut looked = None;
    if roots.blobs != 0 {
        looked = beside(BLOBS.get(blocks, roots.blobs, name), &mut damage)?.flatten();
        if let Some(pack) = looked {
            let entry = beside(PACKS.get(blocks, roots.packs, &pack), &mut damage)?;
            if let Some(entry) = entry.flatten() {
                let found = beside(within(blocks, roots, name, &entry), &mut damage)?;
                if let Some(found) = found.flatten() {
                    return Ok(Some(found));
                }
            }
        }
    }
    let mut last = None;
    while let Some((pack, entry)) = PACKS.after(blocks, roots.packs, last.as_ref())? {
        if looked != Some(pack) {
            let found = beside(within(blocks, roots, name, &entry), &mut damage)?;
            if let Some(found) = found.flatten() {
                return Ok(Some(found));
            }
        }
        last = Some(pack);
    }
    damage.map_or(Ok(None), Err)
}

/// This, or nothing if it is damaged, which is kept if it is the first.
fn beside<T>(result: Result<T, Wrong>, damage: &mut Option<Wrong>) -> Result<Option<T>, Wrong> {
    match result {
        Ok(it) => Ok(Some(it)),
        Err(wrong @ Wrong::Damaged(_)) => {
            damage.get_or_insert(wrong);
            Ok(None)
        }
        Err(wrong) => Err(wrong),
    }
}

fn within<D: Disk>(
    blocks: &mut Blocks<'_, D>,
    roots: &Roots,
    name: &Hash,
    entry: &[u8; 64],
) -> Result<Option<(Pack, u64, u32)>, Wrong> {
    let Some(pack) = Pack::new(entry) else {
        return Ok(None);
    };
    let found = pack.finds(blocks, roots, name)?;
    Ok(found.map(|(at, length)| (pack, at, length)))
}
