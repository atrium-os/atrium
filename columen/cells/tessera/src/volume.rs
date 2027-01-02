//! A Tessera volume as a file system that is read
//! (docs/spec/tessera-fs.md): the state of its last commit.

use crate::commit::Desk;
use crate::making::Making;
use crate::packs::{blob, Hash, Roots};
use crate::pens::{Draft, Pen};
use crate::tree::INODES;
use columen_files::blocks::{Blocks, Disk};
use columen_files::calls::END;
use columen_files::{damaged, Allowed, Facts, Held, How, Kind, Run, Time, Volume, Wrong};
use core::ops::Range;
use tessera_decode::codec::{superblock, superblock_layout};
use tessera_decode::le::{range, u16_at, u32_at, u64_at};
use tessera_decode::manifest::{
    dir_btree_node, Manifest, CHUNK_LIST, CHUNK_TREE, DIRECTORY, DIRECTORY_2L, DIRECTORY_BTREE,
    INLINE, SYMLINK,
};

/// The most levels of a directory.
pub(crate) const DEEPEST: usize = 8;
/// The most levels of a file, the list at the end being one.
const DEEPEST_FILE: usize = 6;

/// The inode of the directory that everything is in.
const ROOT: u64 = 2;

/// Where things are in the superblock (`tessera_superblock_t`).
pub(crate) mod superblock_at {
    pub const MAJOR: usize = 8;
    pub const FEATURES: usize = 16;
    pub const INCOMPATIBLE: usize = 20;
    pub const GENERATION: usize = 24;
    pub const VOLUME: usize = 32;
    pub const TOTAL: usize = 48;
    pub const BLOCK: usize = 56;
    pub const INODES: usize = 80;
    pub const PACKS: usize = 96;
    pub const FREE: usize = 112;
    pub const NEXT: usize = 144;
    pub const SNAPSHOTS: usize = 208;
    pub const QUOTAS: usize = 240;
    pub const CLEAN: usize = 2328;
    pub const HASH: usize = 2332;
    pub const BLOBS: usize = 2336;
    pub const DEAD: usize = 2352;
}

/// Its one incompatible feature that this knows: names are not SHA-256.
const OTHER_HASH: u32 = 1;

/// Where things are in an inode (`tessera_inode_record_t`).
pub(crate) mod inode_at {
    pub const NUMBER: usize = 0;
    pub const WRITTEN: usize = 4;
    pub const MODE: usize = 8;
    pub const PARENT: usize = 12;
    pub const OWNER: usize = 16;
    pub const SEEN: usize = 24;
    pub const CHANGED: usize = 32;
    pub const TOUCHED: usize = 40;
    pub const BORN: usize = 48;
    pub const SIZE: usize = 56;
    pub const LINKS: usize = 64;
    pub const FLAGS: usize = 68;
    pub const CONTENT: usize = 72;
    /// The name of a blob with attributes.
    pub const MORE: usize = 104;
    pub const DOMAIN: usize = 136;
}

/// A chunk that is all noughts and nowhere on the disk.
pub(crate) const HOLE: u32 = 1 << 2;

/// Something on the volume: an inode, as it was.
#[derive(Clone, Copy, Debug)]
pub struct Node {
    pub(crate) number: u64,
    /// The name of its content: noughts if it has none.
    pub(crate) content: Hash,
    pub(crate) facts: Facts,
}

/// A place for a blob, which keeps the last one.
pub struct Slot<'m> {
    name: Hash,
    length: usize,
    used: u64,
    bytes: &'m mut [u8],
}

impl<'m> Slot<'m> {
    /// With this room: that of the largest manifest
    /// ([`crate::packs::MOST_MANIFEST`]) or of the largest piece
    /// ([`crate::packs::MOST_BLOB`]).
    pub fn new(bytes: &'m mut [u8]) -> Slot<'m> {
        Slot {
            name: [0; 32],
            length: 0,
            used: 0,
            bytes,
        }
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        self.bytes.get(..self.length).unwrap_or(&[])
    }

    pub(crate) fn manifest(&self) -> Result<Manifest<'_>, Wrong> {
        Manifest::parse(self.bytes()).map_err(|_| self.odd())
    }

    /// What is wrong if this blob isn't what it has to be.
    pub(crate) fn odd(&self) -> Wrong {
        damaged("a manifest", short(&self.name))
    }
}

/// The first bytes of a hash, for the log.
fn short(name: &Hash) -> u64 {
    u64::from_be_bytes(*name.first_chunk().unwrap_or(&[0; 8]))
}

/// How many manifests are kept.
pub const MANIFESTS: usize = 3;

/// A volume.
pub struct Tessera<'m, D> {
    pub(crate) blocks: Blocks<'m, D>,
    /// What the superblock says, once it was read, and by which start of
    /// the disk's driver: nothing shows it to be wrong if that was.
    pub(crate) roots: Option<(u64, (Roots, u64))>,
    pub(crate) manifests: [Slot<'m>; MANIFESTS],
    pub(crate) content: Slot<'m>,
    /// What those have who are writing.
    pub(crate) pens: &'m mut [Pen],
    clock: u64,
    /// What it takes to write, if this may.
    pub(crate) desk: Option<&'m mut Desk>,
    /// Whether what is done now is to delete something.
    pub(crate) deletes: bool,
}

/// Where bytes are.
enum Found {
    /// In that manifest.
    Within(usize, Range<usize>),
    /// In the content that is kept.
    Content(Range<usize>),
    Noughts(u64),
}

/// Where the way through a directory goes on.
enum Way {
    Down(Hash),
    Is(u64),
    Nothing,
}

impl<'m, D: Disk> Tessera<'m, D> {
    /// The volume on this disk. What is on it is looked at when something
    /// is asked for.
    pub fn new(
        blocks: Blocks<'m, D>,
        manifests: [Slot<'m>; MANIFESTS],
        content: Slot<'m>,
    ) -> Tessera<'m, D> {
        Tessera {
            blocks,
            roots: None,
            manifests,
            content,
            pens: &mut [],
            clock: 0,
            desk: None,
            deletes: false,
        }
    }

    /// The same, to be written too.
    #[must_use]
    pub fn with_desk(mut self, desk: &'m mut Desk, pens: &'m mut [Pen]) -> Tessera<'m, D> {
        self.desk = Some(desk);
        self.pens = pens;
        self
    }

    /// What the newer superblock that is whole says, and which tree the
    /// inodes are in.
    pub(crate) fn roots(&mut self) -> Result<(Roots, u64), Wrong> {
        let is = self.blocks.is()?;
        if let Some((_, roots)) = self.roots.filter(|(of, _)| *of == is.epoch) {
            return Ok(roots);
        }
        let (roots, generation, _) = self.newest()?;
        self.roots = Some((is.epoch, roots));
        if let Some(desk) = self.desk.as_mut().filter(|desk| !desk.knows(generation)) {
            desk.forgets();
        }
        Ok(roots)
    }

    /// The newer superblock that is whole: what it says, its generation,
    /// and which of the two it is.
    pub(crate) fn newest(&mut self) -> Result<((Roots, u64), u64, u64), Wrong> {
        let is = self.blocks.is()?;
        let mut newest = None;
        for at in 0..2 {
            let bytes = self.blocks.block(at)?;
            if superblock(bytes).is_err() {
                continue;
            }
            let generation = u64_at(bytes, superblock_at::GENERATION);
            if newest.is_none_or(|(has, _)| generation > has) {
                newest = Some((generation, at));
            }
        }
        let (generation, at) = newest.ok_or(damaged("no Tessera volume", 0))?;
        let bytes = self.blocks.block(at)?;
        let bad = damaged("a superblock", at);
        let word = |at| u64_at(bytes, at).ok_or(bad);
        let half = |at| u32_at(bytes, at).ok_or(bad);
        let known = half(superblock_at::MAJOR)? == 1
            && half(superblock_at::BLOCK)? == 4096
            && half(superblock_at::INCOMPATIBLE)? & !OTHER_HASH == 0;
        if !known {
            return Err(damaged("a volume that is sealed or of another make", at));
        }
        let blake3 = match (
            half(superblock_at::HASH)?,
            half(superblock_at::INCOMPATIBLE)?,
        ) {
            (0, 0) => false,
            (1, OTHER_HASH) => true,
            _ => return Err(bad),
        };
        superblock_layout(bytes, is.sectors / 8).map_err(|_| bad)?;
        let roots = Roots {
            packs: word(superblock_at::PACKS)?,
            blobs: word(superblock_at::BLOBS)?,
            end: word(superblock_at::TOTAL)?,
            blake3,
        };
        let inodes = word(superblock_at::INODES)?;
        Ok(((roots, inodes), generation.ok_or(bad)?, at))
    }

    /// What this inode is.
    pub(crate) fn inode(&mut self, number: u64) -> Result<Node, Wrong> {
        let bad = damaged("an inode", number);
        let (_, inodes) = self.roots()?;
        let key = u32::try_from(number).map_err(|_| bad)?;
        let inode = INODES.get(&mut self.blocks, inodes, &key.to_be_bytes())?;
        let inode = inode.ok_or(damaged("a name of an inode that is gone", number))?;
        if u32_at(&inode, inode_at::NUMBER) != Some(key) {
            return Err(bad);
        }
        let mode = u32_at(&inode, inode_at::MODE).ok_or(bad)?;
        let kind = match mode & 0o170_000 {
            0o100_000 => Kind::File,
            0o040_000 => Kind::Directory,
            0o120_000 => Kind::Link,
            _ => Kind::Other,
        };
        let content = range(&inode, inode_at::CONTENT, 32);
        let content = content.and_then(|c| c.try_into().ok()).ok_or(bad)?;
        Ok(Node {
            number,
            content,
            facts: Facts {
                kind,
                size: u64_at(&inode, inode_at::SIZE).ok_or(bad)?,
                changed: u64_at(&inode, inode_at::CHANGED).ok_or(bad)?,
                runs: kind == Kind::File && mode & 0o111 != 0,
            },
        })
    }

    /// The manifest of this name: which slot it is in.
    pub(crate) fn manifest(&mut self, name: &Hash) -> Result<usize, Wrong> {
        self.blocks.step()?;
        self.clock = self.clock.saturating_add(1);
        let clock = self.clock;
        let has = |slot: &Slot<'_>| slot.length != 0 && slot.name == *name;
        let index = if let Some(index) = self.manifests.iter().position(has) {
            index
        } else {
            let mut oldest = (0, u64::MAX);
            for (index, slot) in self.manifests.iter().enumerate() {
                if slot.used < oldest.1 {
                    oldest = (index, slot.used);
                }
            }
            oldest.0
        };
        let (roots, _) = self.roots()?;
        let slot = self.manifests.get_mut(index).ok_or(Wrong::Failed)?;
        fill(&mut self.blocks, &roots, making(&self.desk), slot, name)?;
        slot.used = clock;
        Ok(index)
    }

    pub(crate) fn slot(&self, index: usize) -> Result<&Slot<'m>, Wrong> {
        self.manifests.get(index).ok_or(Wrong::Failed)
    }

    /// Where the bytes of a file are from this one on.
    fn finds(&mut self, file: &Node, from: u64) -> Result<Found, Wrong> {
        let ends = damaged("a file is shorter than its inode says", file.number);
        if file.content == [0; 32] {
            return Err(ends);
        }
        let mut name = file.content;
        for level in 0..DEEPEST_FILE {
            let index = self.manifest(&name)?;
            let slot = self.slot(index)?;
            let manifest = slot.manifest()?;
            match manifest.kind {
                // Not one that is part of a file.
                INLINE | SYMLINK if level == 0 => {
                    let all = slot.length;
                    let before = all.checked_sub(manifest.body.len()).ok_or(ends)?;
                    let from = usize::try_from(from).ok();
                    let from = from.and_then(|from| from.checked_add(before));
                    let from = from.filter(|from| *from < all).ok_or(ends)?;
                    return Ok(Found::Within(index, from..all));
                }
                CHUNK_LIST => {
                    let offset = |n| u64_at(manifest.chunk_at(n).ok()?, 32);
                    let last = last_before(manifest.entry_count, from, offset);
                    let last = last.map_err(|()| slot.odd())?.ok_or(ends)?;
                    let chunk = manifest.chunk_at(last).map_err(|_| slot.odd())?;
                    let odd = slot.odd();
                    let begin = u64_at(chunk, 32).ok_or(odd)?;
                    let size = u32_at(chunk, 40).ok_or(odd)?;
                    let inside = from.checked_sub(begin).ok_or(odd)?;
                    let left = u64::from(size).checked_sub(inside);
                    let left = left.filter(|left| *left != 0).ok_or(ends)?;
                    if u32_at(chunk, 44).ok_or(odd)? & HOLE != 0 {
                        return Ok(Found::Noughts(left));
                    }
                    let name = chunk.first_chunk().copied().ok_or(odd)?;
                    let (roots, _) = self.roots()?;
                    fill(
                        &mut self.blocks,
                        &roots,
                        making(&self.desk),
                        &mut self.content,
                        &name,
                    )?;
                    let end = usize::try_from(size).map_err(|_| odd)?;
                    if self.content.length < end {
                        return Err(damaged("a chunk is too short", short(&name)));
                    }
                    let inside = usize::try_from(inside).map_err(|_| odd)?;
                    return Ok(Found::Content(inside..end));
                }
                CHUNK_TREE => {
                    let offset = |n| u64_at(manifest.tree_at(n).ok()?, 32);
                    let last = last_before(manifest.entry_count, from, offset);
                    let last = last.map_err(|()| slot.odd())?.ok_or(ends)?;
                    let child = manifest.tree_at(last).map_err(|_| slot.odd())?;
                    name = child.first_chunk().copied().ok_or(slot.odd())?;
                }
                _ => return Err(slot.odd()),
            }
        }
        Err(damaged("a file is too deep", file.number))
    }

    /// The names of a flat directory in this slot, from one on.
    fn lists_flat(
        &self,
        index: usize,
        from: &mut u64,
        each: &mut impl FnMut(&[u8]) -> bool,
    ) -> Result<bool, Wrong> {
        let slot = self.slot(index)?;
        let manifest = slot.manifest()?;
        if manifest.kind != DIRECTORY {
            return Err(slot.odd());
        }
        for (at, entry) in (0u64..).zip(Entries::flat(manifest.body)) {
            let entry = entry.ok_or(slot.odd())?;
            if at == *from {
                if !each(entry.name) {
                    return Ok(false);
                }
                *from = from.saturating_add(1);
            }
        }
        Ok(true)
    }
}

/// The pack that is being written, if there is one.
pub(crate) fn making<'a>(desk: &'a Option<&mut Desk>) -> Option<&'a Making> {
    desk.as_ref().map(|desk| &desk.making)
}

/// Have the blob of this name in this slot.
pub(crate) fn fill<D: Disk>(
    blocks: &mut Blocks<'_, D>,
    roots: &Roots,
    making: Option<&Making>,
    slot: &mut Slot<'_>,
    name: &Hash,
) -> Result<(), Wrong> {
    if slot.length == 0 || slot.name != *name {
        slot.length = 0;
        slot.length = blob(blocks, roots, making, name, slot.bytes)?;
        slot.name = *name;
    }
    Ok(())
}

/// The last of so many that begins at this place or before it. They are in
/// order, or something is found all the same.
pub(crate) fn last_before(
    count: u32,
    at: u64,
    begins: impl Fn(u32) -> Option<u64>,
) -> Result<Option<u32>, ()> {
    let (mut low, mut high) = (0, count);
    while low < high {
        let middle = low.midpoint(high);
        if begins(middle).ok_or(())? <= at {
            low = middle.saturating_add(1);
        } else {
            high = middle;
        }
    }
    Ok(low.checked_sub(1))
}

/// An entry of a directory.
#[derive(Clone, Copy)]
pub(crate) struct Entry<'b> {
    /// The hash of its name, in a directory that is a tree.
    pub hash: u64,
    pub inode: u64,
    pub name: &'b [u8],
}

/// The entries of a directory that lie behind each other.
#[derive(Clone)]
pub(crate) struct Entries<'b> {
    rest: &'b [u8],
    hashed: bool,
    /// How many there are at most.
    left: u32,
}

impl<'b> Entries<'b> {
    /// `[inode][length][name]`.
    pub fn flat(rest: &'b [u8]) -> Entries<'b> {
        Entries {
            rest,
            hashed: false,
            left: u32::MAX,
        }
    }

    /// `[hash of the name][inode][length][name]`.
    pub fn hashed(rest: &'b [u8]) -> Entries<'b> {
        Entries {
            rest,
            hashed: true,
            left: u32::MAX,
        }
    }

    /// Only so many of them.
    pub fn of(mut self, count: u32) -> Entries<'b> {
        self.left = count;
        self
    }

    fn first(&self) -> Option<(Entry<'b>, &'b [u8])> {
        let (hash, rest) = if self.hashed {
            (u64_at(self.rest, 0)?, self.rest.get(8..)?)
        } else {
            (0, self.rest)
        };
        let inode = u64_at(rest, 0)?;
        let length = usize::from(u16_at(rest, 8)?);
        let (name, rest) = rest.get(10..)?.split_at_checked(length)?;
        Some((Entry { hash, inode, name }, rest))
    }
}

impl<'b> Iterator for Entries<'b> {
    /// Nothing if it is cut off.
    type Item = Option<Entry<'b>>;

    fn next(&mut self) -> Option<Option<Entry<'b>>> {
        if self.rest.is_empty() || self.left == 0 {
            return None;
        }
        self.left = self.left.saturating_sub(1);
        let first = self.first();
        self.rest = first.as_ref().map_or(&[], |(_, rest)| rest);
        Some(first.map(|(entry, _)| entry))
    }
}

/// The hash of a name by which directories are in order.
pub(crate) fn hash_of(name: &[u8]) -> u64 {
    short(&columen_sha256::Sha256::of(name))
}

/// Where the way to this name goes on from this manifest.
fn way(slot: &Slot<'_>, name: &[u8], hash: u64) -> Result<Way, Wrong> {
    let manifest = slot.manifest()?;
    let odd = slot.odd();
    let nothing = Ok(Way::Nothing);
    match manifest.kind {
        DIRECTORY => {
            for entry in Entries::flat(manifest.body) {
                let entry = entry.ok_or(odd)?;
                if entry.name == name {
                    return Ok(Way::Is(entry.inode));
                }
            }
            nothing
        }
        DIRECTORY_2L => {
            if manifest.entry_count == 0 {
                return nothing;
            }
            let begins = |n| u64_at(manifest.dir_bucket_at(n).ok()?, 0);
            let last = last_before(manifest.entry_count, hash, begins).map_err(|()| odd)?;
            // The first has also what is before it.
            let bucket = manifest.dir_bucket_at(last.unwrap_or(0));
            let bucket = bucket.map_err(|_| odd)?;
            range(bucket, 8, 32)
                .and_then(|name| name.try_into().ok())
                .map(Way::Down)
                .ok_or(odd)
        }
        DIRECTORY_BTREE => {
            let node = dir_btree_node(slot.bytes()).map_err(|_| odd)?;
            let count = usize::try_from(node.count).map_err(|_| odd)?;
            if node.leaf {
                for entry in Entries::hashed(node.entries).take(count) {
                    let entry = entry.ok_or(odd)?;
                    if entry.hash == hash && entry.name == name {
                        return Ok(Way::Is(entry.inode));
                    }
                }
                return nothing;
            }
            let child = child_with(node.entries, count, hash);
            Ok(child.map_or(Way::Nothing, |(_, _, name)| Way::Down(name)))
        }
        _ => Err(odd),
    }
}

/// The first child of a directory's inner node whose last hash is not
/// before this one: its number, that hash, its name.
pub(crate) fn child_with(entries: &[u8], count: usize, hash: u64) -> Option<(usize, u64, Hash)> {
    let children = entries.as_chunks::<40>().0;
    children
        .iter()
        .take(count)
        .enumerate()
        .find_map(|(n, child)| {
            let last = u64_at(child, 0)?;
            let name = range(child, 8, 32)?.try_into().ok()?;
            (last >= hash).then_some((n, last, name))
        })
}

impl<D: Disk> Volume for Tessera<'_, D> {
    type Node = Node;
    type Draft = Draft;

    fn begins(&mut self, allowed: Allowed) {
        self.blocks.begins(allowed);
    }

    fn reads(&self) -> u32 {
        self.blocks.reads()
    }

    /// What is kept by its hash is right, whoever has read it.
    fn doubts(&mut self) {
        self.blocks.forgets();
        self.roots = None;
    }

    fn root(&mut self) -> Result<Node, Wrong> {
        self.inode(ROOT)
    }

    fn facts(&self, node: &Node) -> Facts {
        node.facts
    }

    fn child(&mut self, directory: &Node, name: &[u8]) -> Result<Node, Wrong> {
        let hash = hash_of(name);
        let mut at = directory.content;
        if at == [0; 32] {
            return Err(Wrong::Nothing);
        }
        // Which kinds may be here: any one at the top.
        let mut below = None;
        for _ in 0..DEEPEST {
            let index = self.manifest(&at)?;
            let slot = self.slot(index)?;
            let kind = slot.manifest()?.kind;
            if below.is_some_and(|below| kind != below) {
                return Err(slot.odd());
            }
            // Below one of two levels are flat ones, and in a tree is
            // nothing but nodes of it.
            let is_tree = kind == DIRECTORY_BTREE;
            below = Some(if is_tree { DIRECTORY_BTREE } else { DIRECTORY });
            match way(slot, name, hash)? {
                Way::Down(next) => at = next,
                Way::Is(inode) => return self.inode(inode),
                Way::Nothing => return Err(Wrong::Nothing),
            }
        }
        Err(damaged("a directory is too deep", directory.number))
    }

    fn read(&mut self, file: &Node, from: u64) -> Result<Run<'_>, Wrong> {
        Ok(match self.finds(file, from)? {
            Found::Within(index, range) => {
                let bytes = self.slot(index)?.bytes().get(range);
                Run::Bytes(bytes.unwrap_or(&[]))
            }
            Found::Content(range) => Run::Bytes(self.content.bytes().get(range).unwrap_or(&[])),
            Found::Noughts(count) => Run::Noughts(count),
        })
    }

    /// Where to go on is, in a flat directory, the number of the entry; in
    /// one of two levels, those of the bucket and of the entry; in a tree,
    /// the hash of the name, and how many of the same hash were given.
    fn list(
        &mut self,
        directory: &Node,
        from: &mut [u64; 2],
        mut each: impl FnMut(&[u8]) -> bool,
    ) -> Result<(), Wrong> {
        if directory.content == [0; 32] {
            *from = END;
            return Ok(());
        }
        loop {
            let index = self.manifest(&directory.content)?;
            let slot = self.slot(index)?;
            let manifest = slot.manifest()?;
            let odd = slot.odd();
            match manifest.kind {
                DIRECTORY => {
                    let [first, _] = from;
                    if self.lists_flat(index, first, &mut each)? {
                        *from = END;
                    }
                    return Ok(());
                }
                DIRECTORY_2L => {
                    let [bucket, entry] = from;
                    let number = u32::try_from(*bucket).ok();
                    let number = number.filter(|n| *n < manifest.entry_count);
                    let Some(number) = number else {
                        *from = END;
                        return Ok(());
                    };
                    let name = manifest.dir_bucket_at(number).map_err(|_| odd)?;
                    let name = range(name, 8, 32).and_then(|name| name.try_into().ok());
                    let index = self.manifest(&name.ok_or(odd)?)?;
                    if !self.lists_flat(index, entry, &mut each)? {
                        return Ok(());
                    }
                    *from = [bucket.saturating_add(1), 0];
                }
                DIRECTORY_BTREE => {
                    if !self.lists_leaf(directory, from, &mut each)? {
                        return Ok(());
                    }
                    if *from == END {
                        return Ok(());
                    }
                }
                _ => return Err(odd),
            }
        }
    }

    fn is_same(&self, one: &Node, other: &Node) -> bool {
        one.number == other.number
    }

    fn pens(&self) -> usize {
        self.pens.len()
    }

    fn drafts(&mut self, file: Option<&Node>) -> Result<Draft, Wrong> {
        self.begins_draft(file)
    }

    fn writes(
        &mut self,
        pen: usize,
        draft: &mut Draft,
        at: u64,
        bytes: &[u8],
    ) -> Result<usize, Wrong> {
        self.draws(pen, draft, at, bytes)
    }

    fn cuts(&mut self, pen: usize, draft: &mut Draft, size: u64) -> Result<(), Wrong> {
        self.ends_at(pen, draft, size)
    }

    fn rests(&mut self, pen: usize, draft: &mut Draft) -> Result<Node, Wrong> {
        self.settles(pen, draft).map(|()| draft.node())
    }

    fn drops(&mut self, pen: usize) {
        if let Some(pen) = self.pens.get_mut(pen) {
            pen.clears();
        }
    }

    fn keeps(
        &mut self,
        pen: usize,
        draft: &mut Draft,
        name: (&Node, &[u8]),
        how: How,
        runs: bool,
        time: Time,
    ) -> Result<Facts, Wrong> {
        self.keeps_draft(pen, draft, name, how, runs, time)
    }

    fn makes_directory(&mut self, name: (&Node, &[u8]), time: Time) -> Result<(), Wrong> {
        self.adds_directory(name, time)
    }

    fn removes(&mut self, name: (&Node, &[u8]), time: Time) -> Result<(), Wrong> {
        self.takes_away(name, time)
    }

    fn moves(
        &mut self,
        name: (&Node, &[u8]),
        new: (&Node, &[u8]),
        how: How,
        time: Time,
    ) -> Result<(), Wrong> {
        self.renames_node(name, new, how, time)
    }

    fn tends<'a>(
        &mut self,
        held: impl Iterator<Item = Held<'a, Node, Draft>>,
    ) -> Result<bool, Wrong> {
        self.collects(held)
    }

    fn frees<'a>(
        &mut self,
        since: Option<u64>,
        held: impl Iterator<Item = Held<'a, Node, Draft>>,
    ) -> Result<Option<u64>, Wrong> {
        self.collects_for(since, held)
    }

    fn room(&self) -> u64 {
        self.desk.as_ref().map_or(0, |desk| desk.room())
    }
}

impl<D: Disk> Tessera<'_, D> {
    /// The names of the leaf where `from` is. Whether all that are left of
    /// it were taken; `from` is at what follows it then.
    fn lists_leaf(
        &mut self,
        directory: &Node,
        from: &mut [u64; 2],
        each: &mut impl FnMut(&[u8]) -> bool,
    ) -> Result<bool, Wrong> {
        let [begin, given] = *from;
        let mut at = directory.content;
        // The last hash that this way can have.
        let mut last = u64::MAX;
        for level in 0..=DEEPEST {
            if level == DEEPEST {
                return Err(damaged("a directory is too deep", directory.number));
            }
            let index = self.manifest(&at)?;
            let slot = self.slot(index)?;
            let odd = slot.odd();
            let node = dir_btree_node(slot.bytes()).map_err(|_| odd)?;
            let count = usize::try_from(node.count).map_err(|_| odd)?;
            if !node.leaf {
                let Some((_, most, child)) = child_with(node.entries, count, begin) else {
                    // Behind all that this node has. What its parent has
                    // more is looked for from there.
                    break;
                };
                last = last.min(most);
                at = child;
                continue;
            }
            // How many of this hash there were.
            let (mut hash, mut same) = (0, 0u64);
            for entry in Entries::hashed(node.entries).take(count) {
                let entry = entry.ok_or(odd)?;
                if entry.hash < hash {
                    return Err(damaged("a directory out of order", directory.number));
                }
                if entry.hash > hash {
                    (hash, same) = (entry.hash, 0);
                }
                let is_next = hash > begin || (hash == begin && same >= given);
                if is_next && !each(entry.name) {
                    *from = [hash, same];
                    return Ok(false);
                }
                same = same.saturating_add(1);
            }
            break;
        }
        *from = last.checked_add(1).map_or(END, |next| [next, 0]);
        Ok(true)
    }
}
