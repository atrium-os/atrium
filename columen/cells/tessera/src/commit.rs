//! One new state of the volume out of the last one, whole or not at all
//! (docs/spec/columen-store-writing.md §3 and §5).
//!
//! Nothing is written over that either superblock names. When all of the
//! new state is on the disk for certain, the older superblock is written
//! over with it.

use crate::collector::Collector;
use crate::making::{Made, Making, What, MOST_BLOCKS};
use crate::names::Sorting;
use crate::nodes::Nodes;
use crate::packs::{Hash, Pack};
use crate::press::Press;
use crate::runs::{Run, Runs, HELD, KEPT};
use crate::tree::{
    Entry, Kind, Trees, BLOBS, DEAD, DEEPEST, FREE, INODES, PACKS, QUOTAS, SNAPSHOTS,
};
use crate::volume::{superblock_at as at, Tessera};
use columen_files::blocks::{Blocks, Disk, BLOCK};
use columen_files::{damaged, Damage, Wrong};
use core::ops::Range;
use tessera_decode::codec::{journal_header, off};
use tessera_decode::crc::crc32;
use tessera_decode::le::u64_at;

/// How many runs one commit gives up, or the one before it.
const GIVEN_UP: usize = 1024;
/// How many pairs of free runs become one in a commit.
const JOINED: usize = 4;
/// A volume that is meant to be a backup of others.
const BACKUP: u32 = 1 << 4;

/// What a blob is made of.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    /// The manifest in `Desk::press`.
    Press,
    /// The piece of a file that this pen has.
    Pen(usize),
}

/// What a commit changes in the superblock.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct State {
    /// The root of the tree of inodes.
    pub inodes: u64,
    /// Of packs.
    pub packs: u64,
    /// Of free blocks.
    pub free: u64,
    /// Of which pack a blob is in, or nought.
    pub blobs: u64,
    /// The number of the next inode.
    pub next: u64,
}

/// How far the volume is looked through before the first change.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    /// Not at all.
    Nothing,
    /// At this tree of [`ORDER`].
    Tree(usize),
    /// At the snapshots, behind this one; and at which of its trees.
    Snapshots(Option<[u8; 8]>, [u64; 3], usize),
    /// All is known, and the older superblock is as the newer.
    Ready,
}

/// The trees, in the order in which they are walked: what is free first,
/// since the packs are held against that.
const ORDER: [usize; 7] = [
    at::FREE,
    at::PACKS,
    at::DEAD,
    at::INODES,
    at::BLOBS,
    at::SNAPSHOTS,
    at::QUOTAS,
];

/// The memory that writing takes.
pub struct Desk {
    pub(crate) nodes: Nodes,
    pub(crate) runs: Runs<HELD>,
    /// The runs that the next commit gives up.
    given_up: Runs<GIVEN_UP>,
    /// The runs that only the older superblock's state has.
    older: Runs<GIVEN_UP>,
    pub(crate) making: Making,
    /// There was no room in it, and it was not empty.
    full: bool,
    /// Whether a commit is being made, which ends on the disk or goes back.
    within: bool,
    /// Where manifests are made.
    pub(crate) press: Press,
    pub(crate) sorting: Sorting,
    halves: [[u8; BLOCK]; 2],
    /// The newer superblock, and which of the two it is.
    superblock: [u8; BLOCK],
    place: u64,
    /// What it says, and what the next one will.
    pub(crate) last: State,
    pub(crate) next: State,
    stage: Stage,
    /// The way to where the walk is, and how long it is.
    way: [(u64, u32); DEEPEST],
    depth: usize,
    pub(crate) collector: Collector,
    /// Pairs of runs that the next commit makes one.
    joined: [Option<(Run, Run)>; JOINED],
    made: Option<Made>,
    /// Why nothing is written on this volume.
    pub(crate) closed: Option<Damage>,
    /// Is another one each time when what was written for no commit yet is
    /// lost.
    pub(crate) life: u64,
    zone_of_packs: Range<u64>,
    zone_of_nodes: Range<u64>,
}

impl Desk {
    /// Of no volume.
    pub const NONE: Desk = Desk {
        nodes: Nodes::NONE,
        runs: Runs::NONE,
        given_up: Runs::NONE,
        older: Runs::NONE,
        making: Making::NONE,
        full: false,
        within: false,
        press: Press::NONE,
        sorting: Sorting::NONE,
        halves: [[0; BLOCK]; 2],
        superblock: [0; BLOCK],
        place: 0,
        last: State {
            inodes: 0,
            packs: 0,
            free: 0,
            blobs: 0,
            next: 0,
        },
        next: State {
            inodes: 0,
            packs: 0,
            free: 0,
            blobs: 0,
            next: 0,
        },
        stage: Stage::Nothing,
        way: [(0, 0); DEEPEST],
        depth: 0,
        collector: Collector::NONE,
        joined: [None; JOINED],
        made: None,
        closed: None,
        life: 0,
        zone_of_packs: 0..0,
        zone_of_nodes: 0..0,
    };

    /// Whether anything of the volume may be written but a superblock.
    /// Before both of them name the last state nobody knows what the older
    /// one needs, so nothing is taken for free.
    fn may(&self) -> Result<(), Wrong> {
        (self.stage == Stage::Ready)
            .then_some(())
            .ok_or(Wrong::Failed)
    }

    /// The generation of the last commit.
    fn generation(&self) -> u64 {
        u64_at(&self.superblock, at::GENERATION).unwrap_or(0)
    }

    /// The name of the volume.
    fn volume(&self) -> [u8; 16] {
        let name = self.superblock.get(at::VOLUME..);
        name.and_then(|name| name.first_chunk())
            .copied()
            .unwrap_or([0; 16])
    }

    pub(crate) fn word(&self, at: usize) -> u64 {
        u64_at(&self.superblock, at).unwrap_or(0)
    }

    /// Whether this is what is known here of the volume.
    pub(crate) fn knows(&self, generation: u64) -> bool {
        self.stage == Stage::Nothing || self.generation() == generation
    }

    /// Whether the next commit makes blocks free that the last one gave up.
    pub(crate) fn gave_up(&self) -> bool {
        self.older.blocks() != 0
    }

    /// Whether blobs of so many bytes together find room without anything
    /// being freed before, whatever becomes of the pack at hand.
    pub(crate) fn fits(&self, bytes: usize) -> bool {
        let data = u64::try_from(bytes.div_ceil(BLOCK)).unwrap_or(u64::MAX);
        // In two packs at most, and a bit is lost behind each blob.
        let need = data.saturating_add(2 * PACK_MORE);
        let used = self.making.blocks();
        let kept = self.runs.blocks().saturating_sub(KEPT);
        if kept.saturating_sub(used) < need {
            return false;
        }
        let of = self.making.run().map(|run| run.start);
        let left = |run: &Run| match of == Some(run.start) {
            true => run.length.saturating_sub(used),
            false => run.length,
        };
        self.runs.all().iter().any(|run| left(run) >= need)
    }

    /// How many bytes of packs can be written now, if nothing is freed
    /// before.
    pub(crate) fn room(&self) -> u64 {
        let blocks = self.runs.blocks().saturating_sub(KEPT);
        blocks.saturating_mul(u64::try_from(BLOCK).unwrap_or(0))
    }

    /// The volume is not as it is known here: all of that is forgotten.
    pub(crate) fn forgets(&mut self) {
        self.stage = Stage::Nothing;
        self.collector.stops();
        self.loses();
    }

    /// The pack that was being written is lost.
    fn loses(&mut self) {
        if self.making.gives_up().is_some() {
            self.life = self.life.wrapping_add(1);
        }
    }

    /// The superblock that the next commit has.
    fn next_superblock(&self) -> Option<[u8; BLOCK]> {
        let mut new = self.superblock;
        let mut put = |at: usize, what: &[u8]| {
            let to = new.get_mut(at..at.checked_add(what.len())?)?;
            to.copy_from_slice(what);
            Some(())
        };
        let (last, next) = (&self.last, &self.next);
        for (at, was, is) in [
            (at::INODES, last.inodes, next.inodes),
            (at::PACKS, last.packs, next.packs),
            (at::FREE, last.free, next.free),
            (at::BLOBS, last.blobs, next.blobs),
        ] {
            put(at, &is.to_le_bytes())?;
            // Behind each root is how often it was another.
            let count = at.checked_add(8)?;
            let more = u64::from(was != is);
            let changes = self.word(count).checked_add(more)?;
            put(count, &changes.to_le_bytes())?;
        }
        put(at::NEXT, &next.next.to_le_bytes())?;
        let end = self.word(off::SB_META_RESERVE_BUMP).max(self.nodes.end());
        put(off::SB_META_RESERVE_BUMP, &end.to_le_bytes())?;
        let generation = self.generation().checked_add(1)?;
        put(at::GENERATION, &generation.to_le_bytes())?;
        put(at::CLEAN, &1u32.to_le_bytes())?;
        let sum = crc32(new.get(..off::SB_CRC32)?);
        let to = new.get_mut(off::SB_CRC32..)?.first_chunk_mut()?;
        *to = sum.to_le_bytes();
        Some(new)
    }

    fn push(&mut self, block: u64) -> Option<()> {
        *self.way.get_mut(self.depth)? = (block, 0);
        self.depth = self.depth.checked_add(1)?;
        Some(())
    }

    /// A node is at this block, by what is on the disk. Whether it is to be
    /// looked at.
    fn reaches(&mut self, block: u64, snapshot: bool, wrong: Wrong) -> Result<bool, Wrong> {
        if !self.zone_of_nodes.contains(&block) {
            return Err(wrong);
        }
        let inside = block.saturating_sub(self.zone_of_nodes.start);
        if inside >= self.nodes.count() {
            return Err(closed("more nodes than are known here", block));
        }
        if snapshot {
            return Ok(self.nodes.reached_by_snapshot(block));
        }
        if self.nodes.reached(block) {
            Ok(true)
        } else {
            Err(damaged("a node of two trees", block))
        }
    }

    /// Whether these blocks can be somebody's while others are free.
    fn may_have(&self, run: Run) -> Result<(), Wrong> {
        let inside = run.start >= self.zone_of_packs.start && run.end() <= self.zone_of_packs.end;
        if !inside || self.runs.meets(run).is_some() {
            return Err(damaged("a pack in free blocks", run.start));
        }
        Ok(())
    }
}

/// It can't be changed, for this.
fn closed(what: &'static str, at: u64) -> Wrong {
    Wrong::ReadOnly(Damage { what, at })
}

/// A state in which nobody finds anything changed may be there or not: what
/// was asked for is not done, for certain.
fn certain(wrong: Wrong) -> Wrong {
    match wrong {
        Wrong::Unsure(_) => Wrong::Failed,
        wrong => wrong,
    }
}

/// What is done with an entry on a walk.
type Each<'m, const K: usize, const V: usize, D> =
    fn(&mut Blocks<'m, D>, &mut Desk, &Entry<K, V>) -> Result<(), Wrong>;

/// Go on with a walk through a tree and give `each` its values. What was
/// given is not given again when it goes on after an error.
fn walks<'m, const K: usize, const V: usize, D: Disk>(
    blocks: &mut Blocks<'m, D>,
    desk: &mut Desk,
    kind: Kind<K, V>,
    snapshot: bool,
    each: Option<Each<'m, K, V, D>>,
) -> Result<(), Wrong> {
    while let Some(top) = desk.depth.checked_sub(1) {
        let (block, index) = desk.way.get(top).copied().ok_or(Wrong::Failed)?;
        let bad = kind.wrong(block);
        let node = kind.node(blocks, block)?;
        if index >= node.count || (node.leaf && each.is_none()) {
            desk.depth = top;
            continue;
        }
        let next = (block, index.saturating_add(1));
        if node.leaf {
            let entry = node.entry(index).ok_or(bad)?;
            if let Some(each) = each {
                each(blocks, desk, &entry)?;
            }
            *desk.way.get_mut(top).ok_or(Wrong::Failed)? = next;
        } else {
            let child = node.child(index).ok_or(bad)?;
            let looks = desk.reaches(child, snapshot, bad)?;
            *desk.way.get_mut(top).ok_or(Wrong::Failed)? = next;
            if looks {
                desk.push(child).ok_or(bad)?;
            }
        }
    }
    Ok(())
}

impl<D: Disk> Tessera<'_, D> {
    /// Have all known that has to be before the first change.
    ///
    /// # Errors
    /// [`Wrong::Later`] if it isn't done yet; [`Wrong::ReadOnly`] if this
    /// volume isn't changed here.
    pub(crate) fn prepares(&mut self) -> Result<(), Wrong> {
        let closed = self.desk.as_ref().ok_or(Wrong::Failed)?.closed;
        if let Some(why) = closed {
            return Err(Wrong::ReadOnly(why));
        }
        match self.looks_through() {
            Err(Wrong::TooMuch) => Err(Wrong::Later),
            Err(wrong @ (Wrong::Damaged(_) | Wrong::ReadOnly(_))) => {
                if let Some(desk) = self.desk.as_mut() {
                    desk.forgets();
                    if let Wrong::ReadOnly(why) = wrong {
                        // It is not looked through again and again.
                        desk.closed = Some(why);
                    }
                }
                Err(wrong)
            }
            other => other,
        }
    }

    fn looks_through(&mut self) -> Result<(), Wrong> {
        // This finds out if the volume is another than was known.
        self.roots()?;
        self.heals()?;
        if self.blocks.refused() {
            return Err(closed("the disk could not keep what was written", 0));
        }
        let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
        if desk.stage == Stage::Ready {
            return Ok(());
        }
        if desk.stage == Stage::Nothing {
            self.begins()?;
        }
        let (blocks, Some(desk)) = (&mut self.blocks, self.desk.as_mut()) else {
            return Err(Wrong::Failed);
        };
        loop {
            match desk.stage {
                Stage::Tree(number) => {
                    let Some(which) = ORDER.get(number).copied() else {
                        desk.stage = Stage::Snapshots(None, [0; 3], 3);
                        continue;
                    };
                    walks_tree(blocks, desk, which)?;
                    let next = number.saturating_add(1);
                    let root = ORDER.get(next).map_or(0, |which| desk.word(*which));
                    if root != 0 {
                        desk.reaches(root, false, damaged("a root", root))?;
                        desk.push(root).ok_or(Wrong::Failed)?;
                    }
                    desk.stage = Stage::Tree(next);
                }
                Stage::Snapshots(last, roots, which) => {
                    match which {
                        0 => walks(blocks, desk, INODES, true, None)?,
                        1 => walks(blocks, desk, PACKS, true, None)?,
                        2 => walks(blocks, desk, FREE, true, None)?,
                        _ => {
                            let root = desk.word(at::SNAPSHOTS);
                            let next = match root {
                                0 => None,
                                root => SNAPSHOTS.after(blocks, root, last.as_ref())?,
                            };
                            let Some((key, value)) = next else {
                                break;
                            };
                            let bad = damaged("a snapshot", u64::from_be_bytes(key));
                            let root = |at| u64_at(&value, at).ok_or(bad);
                            let roots = [root(16)?, root(24)?, root(32)?];
                            desk.stage = Stage::Snapshots(Some(key), roots, 0);
                            snapshot_root(desk, roots[0])?;
                            continue;
                        }
                    }
                    let next = which.saturating_add(1);
                    if let Some(root) = roots.get(next) {
                        snapshot_root(desk, *root)?;
                    }
                    desk.stage = Stage::Snapshots(last, roots, next);
                }
                Stage::Nothing | Stage::Ready => return Err(Wrong::Failed),
            }
        }
        // Now both superblocks are to name this state, so that nothing but
        // it is needed. Until that is on the disk nothing else is written.
        self.lands().map_err(certain)?;
        if let Some(desk) = self.desk.as_mut() {
            desk.stage = Stage::Ready;
        }
        Ok(())
    }

    /// If something that was written for no commit yet is lost, with the
    /// disk's driver, nobody is to look for it any more.
    ///
    /// # Errors
    /// [`Wrong::Failed`].
    pub(crate) fn heals(&mut self) -> Result<(), Wrong> {
        self.blocks.is()?;
        if self.blocks.lost() {
            self.undoes();
        }
        Ok(())
    }

    /// Begin to look through the volume.
    fn begins(&mut self) -> Result<(), Wrong> {
        let is = self.blocks.is()?;
        if !is.writes {
            return Err(closed("a disk that can't be written", 0));
        }
        // Whoever wrote before may have left what no flush has kept.
        self.blocks.flushes()?;
        let (_, _, place) = self.newest()?;
        let superblock = *self.blocks.block(place)?;
        let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
        desk.loses();
        desk.superblock = superblock;
        desk.place = place;
        let word = |at| u64_at(&superblock, at).ok_or(damaged("a superblock", place));
        let zone = |at: usize| {
            let start = word(at)?;
            let end = start.checked_add(word(at.saturating_add(8))?);
            Ok(start..end.ok_or(damaged("a superblock", place))?)
        };
        desk.zone_of_nodes = zone(off::SB_META_RESERVE_START)?;
        desk.zone_of_packs = zone(off::SB_PACK_ZONE_START)?;
        let features = word(at::FEATURES)? & 0xffff_ffff;
        if features & u64::from(BACKUP) != 0 {
            return Err(closed("a backup of others", place));
        }
        let journal = word(off::SB_JOURNAL_START)?;
        let last = State {
            inodes: word(at::INODES)?,
            packs: word(at::PACKS)?,
            free: word(at::FREE)?,
            blobs: word(at::BLOBS)?,
            next: word(at::NEXT)?,
        };
        if last.free == 0 {
            return Err(closed("no table of free blocks", place));
        }
        desk.last = last;
        desk.next = last;
        desk.nodes.begins(
            &desk.zone_of_nodes.clone(),
            word(off::SB_META_RESERVE_BUMP)?,
        );
        desk.runs.clear();
        desk.older.clear();
        desk.given_up.clear();
        desk.joined = [None; JOINED];
        desk.made = None;
        desk.depth = 0;

        // What a kernel has in its journal it would put over what is
        // written here.
        let bytes = self.blocks.block(journal)?;
        let same = |a, b| u64_at(bytes, a).is_some_and(|a| Some(a) == u64_at(bytes, b));
        let empty = same(off::JH_HEAD_BLOCK, off::JH_TAIL_BLOCK) && same(16, 24);
        if journal_header(bytes).is_err() || !empty {
            return Err(closed("a volume that was not closed properly", journal));
        }
        let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
        desk.reaches(last.free, false, damaged("a root", last.free))?;
        desk.push(last.free).ok_or(Wrong::Failed)?;
        desk.stage = Stage::Tree(0);
        Ok(())
    }

    /// Make one new state: `change` says how it differs, and either all of
    /// that is on the disk when this is done, or nothing.
    ///
    /// # Errors
    /// [`Wrong`]. After [`Wrong::Unsure`] alone it isn't certain that
    /// nothing was changed.
    pub(crate) fn commits<T>(
        &mut self,
        deletes: bool,
        change: impl FnOnce(&mut Self) -> Result<T, Wrong>,
    ) -> Result<T, Wrong> {
        self.prepares()?;
        self.makes_way();
        self.deletes = deletes;
        if let Some(desk) = self.desk.as_mut() {
            desk.full = false;
            desk.within = true;
            desk.making.marks();
        }
        let done = change(self).and_then(|done| self.gathers().map(|()| done));
        if let Some(desk) = self.desk.as_mut() {
            desk.within = false;
        }
        match done {
            Ok(done) => self.lands().map(|()| done),
            Err(wrong) => {
                // The next state's own nodes are no damage of the volume if
                // they are gone with the disk's driver.
                let lost = self.blocks.lost();
                if let Some(desk) = self.desk.as_mut().filter(|_| !lost) {
                    // Whoever asks again and again is not to fill the pack
                    // with what nobody has.
                    desk.making.goes_back();
                }
                self.undoes();
                Err(if lost { Wrong::Failed } else { wrong })
            }
        }
    }

    /// Change trees of the next state. Whoever reads finds that state from
    /// then on, so this is for [`Self::commits`] alone, which puts it on the
    /// disk or goes back.
    ///
    /// # Errors
    /// [`Wrong`] of `change`; [`Wrong::Failed`] when no commit is being made.
    pub(crate) fn trees<T>(
        &mut self,
        change: impl FnOnce(&mut Trees<'_, '_, D>, &mut State) -> Result<T, Wrong>,
    ) -> Result<T, Wrong> {
        let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
        desk.may()?;
        if !desk.within {
            return Err(Wrong::Failed);
        }
        let mut trees = Trees {
            blocks: &mut self.blocks,
            nodes: &mut desk.nodes,
            halves: &mut desk.halves,
            deletes: self.deletes,
        };
        let done = change(&mut trees, &mut desk.next)?;
        let next = desk.next;
        self.shows(next);
        Ok(done)
    }

    /// Whoever reads finds this state.
    fn shows(&mut self, state: State) {
        if let Some((_, (roots, inodes))) = self.roots.as_mut() {
            roots.packs = state.packs;
            roots.blobs = state.blobs;
            *inodes = state.inodes;
        }
    }

    /// Make one new state as [`Self::commits`] does. If the pack that is
    /// being written is full on the way, it is ended by a commit of its
    /// own, and `change` is made once more, from its beginning.
    ///
    /// # Errors
    /// [`Wrong`].
    pub(crate) fn changes<T>(
        &mut self,
        deletes: bool,
        mut change: impl FnMut(&mut Self) -> Result<T, Wrong>,
    ) -> Result<T, Wrong> {
        match self.commits(deletes, &mut change) {
            Err(Wrong::NoBlocks) if self.is_full() => {
                self.commits(true, |_| Ok(())).map_err(certain)?;
                self.commits(deletes, change)
            }
            other => other,
        }
    }

    /// Whether there was no room only since the pack that is being written
    /// is full.
    fn is_full(&mut self) -> bool {
        let full = self.desk.as_mut().map(|desk| &mut desk.full);
        full.is_some_and(core::mem::take)
    }

    /// Put a blob into that pack, for whatever names it later. The answer:
    /// its name.
    ///
    /// # Errors
    /// [`Wrong`].
    pub(crate) fn keeps_blob(&mut self, what: What, bytes: Source) -> Result<Hash, Wrong> {
        self.prepares()?;
        self.deletes = false;
        match self.puts_blob(what, bytes) {
            Err(Wrong::NoBlocks) if self.is_full() => {
                self.commits(true, |_| Ok(())).map_err(certain)?;
                self.deletes = false;
                self.puts_blob(what, bytes)
            }
            other => other,
        }
    }

    /// Put a blob into that pack, within a change or for a later one. If
    /// there is no room but would be in another pack, that is noted.
    ///
    /// # Errors
    /// [`Wrong`].
    pub(crate) fn puts_blob(&mut self, what: What, bytes: Source) -> Result<Hash, Wrong> {
        let (roots, _) = self.roots()?;
        let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
        desk.may()?;
        let bytes = match bytes {
            Source::Press => desk.press.bytes(),
            Source::Pen(pen) => self.pens.get(pen).ok_or(Wrong::Failed)?.bytes(),
        };
        let kept = if self.deletes { 0 } else { KEPT };
        let most = desk.runs.blocks().saturating_sub(kept);
        if !desk.making.has_room(bytes.len(), most) {
            if !desk.making.is_empty() {
                desk.full = true;
                return Err(Wrong::NoBlocks);
            }
            let run = desk.runs.best(MOST_BLOCKS).ok_or(Wrong::NoBlocks)?;
            desk.making.begins(run);
            if !desk.making.has_room(bytes.len(), most) {
                desk.making.gives_up();
                return Err(Wrong::NoBlocks);
            }
        }
        let name = roots.hash(bytes);
        let done = desk.making.puts(&mut self.blocks, &name, what, bytes);
        if done.is_err() {
            // Part of it is there: nobody knows how much.
            desk.loses();
        }
        done.map(|()| name)
    }

    /// All that the next state has goes to the disk, where nothing names it
    /// yet.
    fn gathers(&mut self) -> Result<(), Wrong> {
        let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
        desk.may()?;
        let (volume, next_one) = (desk.volume(), desk.generation().saturating_add(1));
        let mut trees = Trees {
            blocks: &mut self.blocks,
            nodes: &mut desk.nodes,
            halves: &mut desk.halves,
            deletes: self.deletes,
        };
        let next = &mut desk.next;
        desk.made = None;
        if !desk.making.is_empty() {
            let made = desk.making.ends(trees.blocks, &volume, next_one)?;
            let entry = Pack::entry(&made).ok_or(Wrong::Failed)?;
            trees.puts(PACKS, &mut next.packs, &made.name, &entry)?;
            // If the volume has no index of blobs it gets one, as from
            // Atrium's kernel: without it each pack may have to be asked.
            for name in desk.making.names() {
                trees.puts(BLOBS, &mut next.blobs, name, &made.name)?;
            }
            if !trees.removes(FREE, &mut next.free, &made.run.start.to_le_bytes())? {
                return Err(damaged("free blocks that are gone", made.run.start));
            }
            let rest = rest(&made);
            if rest.length != 0 {
                let (start, length) = (rest.start.to_le_bytes(), rest.length.to_le_bytes());
                trees.puts(FREE, &mut next.free, &start, &length)?;
            }
            desk.made = Some(made);
        }
        for run in desk.given_up.all() {
            let (start, length) = (run.start.to_le_bytes(), run.length.to_le_bytes());
            trees.puts(FREE, &mut next.free, &start, &length)?;
        }
        // Runs that lie side by side become one, a few each time.
        let mut from = 0;
        for joined in &mut desk.joined {
            *joined = None;
            if trees.nodes.free() < 2 * crate::nodes::KEPT {
                continue;
            }
            let Some((a, b)) = desk.runs.joins(from) else {
                continue;
            };
            from = b.end();
            let of_pack = |run: Run| desk.making.run().is_some_and(|has| has.start == run.start);
            if of_pack(a) || of_pack(b) {
                continue;
            }
            let length = a.length.saturating_add(b.length).to_le_bytes();
            trees.removes(FREE, &mut next.free, &b.start.to_le_bytes())?;
            trees.puts(FREE, &mut next.free, &a.start.to_le_bytes(), &length)?;
            *joined = Some((a, b));
        }
        self.blocks.settles()
    }

    /// Nothing of the next state is wanted.
    pub(crate) fn undoes(&mut self) {
        let Some(desk) = self.desk.as_mut() else {
            return;
        };
        if self.blocks.lost() {
            desk.loses();
        }
        self.blocks
            .gives_up(desk.making.begun() && !desk.making.is_empty());
        desk.nodes.undoes();
        desk.given_up.clear();
        desk.next = desk.last;
        let last = desk.last;
        self.shows(last);
    }

    /// The new state is made the volume's.
    fn lands(&mut self) -> Result<(), Wrong> {
        let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
        let new = desk.next_superblock();
        let place = desk.place ^ 1;
        let before = self.blocks.flushes();
        let (Some(new), Ok(())) = (new, before) else {
            self.undoes();
            return Err(Wrong::Failed);
        };
        let written = self.blocks.writes_last(place, &new);
        let done = written.and_then(|()| self.blocks.flushes());
        if done.is_err() && !self.has_landed(place, &new)? {
            self.undoes();
            return Err(Wrong::Failed);
        }
        let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
        desk.superblock = new;
        desk.place = place;
        desk.last = desk.next;
        desk.nodes.commits();
        if let Some(made) = desk.made.take() {
            desk.making.gives_up();
            desk.runs.takes(made.run.start);
            desk.runs.puts(rest(&made));
        }
        for (a, b) in desk.joined.iter_mut().filter_map(Option::take) {
            desk.runs.takes(a.start);
            desk.runs.takes(b.start);
            desk.runs.puts(Run {
                start: a.start,
                length: a.length.saturating_add(b.length),
            });
        }
        for run in desk.older.all() {
            desk.runs.puts(*run);
        }
        desk.older.clear();
        for run in desk.given_up.all() {
            desk.older.puts(*run);
        }
        desk.given_up.clear();
        let last = desk.last;
        self.shows(last);
        Ok(())
    }

    /// The disk has failed while the superblock was written, or after it:
    /// whether it has the new one. If that can't be found out, all is
    /// forgotten: the next change begins with what the disk has then.
    fn has_landed(&mut self, place: u64, new: &[u8; BLOCK]) -> Result<bool, Wrong> {
        self.blocks.gives_up(false);
        self.blocks.forgets();
        // Only what the driver has kept that is there now is asked.
        let is = self
            .blocks
            .flushes()
            .and_then(|()| self.blocks.block(place).map(|is| is == new));
        match is {
            Ok(is) if !self.blocks.refused() => Ok(is),
            _ => {
                if let Some(desk) = self.desk.as_mut() {
                    desk.forgets();
                }
                self.undoes();
                self.roots = None;
                Err(Wrong::Unsure(Damage {
                    what: "nobody knows if the last change is on the disk",
                    at: place,
                }))
            }
        }
    }

    /// A pack is in no table of the next state, whose entry is this: its
    /// blocks are free then.
    ///
    /// # Errors
    /// [`Wrong`].
    pub(crate) fn frees_pack(&mut self, name: &[u8; 16], entry: &[u8; 64]) -> Result<(), Wrong> {
        let bad = damaged("a pack's place", u64_at(entry, 16).unwrap_or(0));
        let pack = Pack::lies(entry).ok_or(bad)?;
        let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
        let end = desk.zone_of_packs.end;
        let given_up = &mut desk.given_up;
        pack.runs(&mut self.blocks, end, |run| {
            if given_up.is_full() {
                return Err(Wrong::TooMuch);
            }
            given_up.puts(run);
            Ok(())
        })?;
        self.trees(|trees, next| trees.removes(PACKS, &mut next.packs, name).map(drop))
    }
}

/// More than a pack has besides its blobs.
const PACK_MORE: u64 = 8;

/// What is left of the free run that a pack was put into.
fn rest(made: &Made) -> Run {
    Run {
        start: made.run.start.saturating_add(made.blocks),
        length: made.run.length.saturating_sub(made.blocks),
    }
}

fn snapshot_root(desk: &mut Desk, root: u64) -> Result<(), Wrong> {
    if root != 0 && desk.reaches(root, true, damaged("a root of a snapshot", root))? {
        desk.push(root).ok_or(Wrong::Failed)?;
    }
    Ok(())
}

/// Go on with the walk through this tree of the volume.
fn walks_tree<D: Disk>(
    blocks: &mut Blocks<'_, D>,
    desk: &mut Desk,
    which: usize,
) -> Result<(), Wrong> {
    match which {
        at::FREE => walks(
            blocks,
            desk,
            FREE,
            false,
            Some(|_, desk, (key, value)| {
                let run = Run {
                    start: u64::from_le_bytes(*key),
                    length: u64::from_le_bytes(*value),
                };
                desk.may_have(run)
                    .map_err(|_| damaged("free blocks", run.start))?;
                desk.runs.puts(run);
                Ok(())
            }),
        ),
        at::PACKS => walks(
            blocks,
            desk,
            PACKS,
            false,
            Some(|blocks, desk, (_, entry)| {
                let end = desk.zone_of_packs.end;
                let pack = Pack::lies(entry).ok_or(Wrong::Failed)?;
                pack.runs(blocks, end, |run| desk.may_have(run))
            }),
        ),
        at::DEAD => walks(
            blocks,
            desk,
            DEAD,
            false,
            Some(|blocks, desk, (key, value)| {
                let end = desk.zone_of_packs.end;
                let pack = Pack::dead(key, value).ok_or(Wrong::Failed)?;
                pack.runs(blocks, end, |run| desk.may_have(run))
            }),
        ),
        at::INODES => walks(blocks, desk, INODES, false, None),
        at::BLOBS => walks(blocks, desk, BLOBS, false, None),
        at::SNAPSHOTS => walks(blocks, desk, SNAPSHOTS, false, None),
        at::QUOTAS => walks(blocks, desk, QUOTAS, false, None),
        _ => Ok(()),
    }
}
