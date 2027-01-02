//! What nobody needs any more, and only that, is freed here
//! (docs/spec/columen-store-writing.md §4): all that the volume had at one
//! moment is walked and the packs marked in which it is; the packs of that
//! moment that have no mark go. What was made since is in none of them.
//!
//! It goes in steps, and others may change the volume between two. Whatever
//! goes wrong on the way, nothing is freed for it.

use crate::packs::{holds, Hash, Pack, Roots};
use crate::pens::{Draft, HELD_BY_PENS};
use crate::tree::{Entry, BLOBS, INODES, PACKS, SNAPSHOTS};
use crate::volume::{inode_at, making, superblock_at, Node, Tessera, DEEPEST, HOLE};
use columen_files::blocks::Disk;
use columen_files::{damaged, Held, Wrong};
use tessera_decode::le::{range, u32_at, u64_at};
use tessera_decode::manifest::{
    CHUNK_LIST, CHUNK_TREE, DIRECTORY, DIRECTORY_2L, DIRECTORY_BTREE, INLINE, SYMLINK,
};

/// How many marks there are. Two packs may have the same one: then one that
/// nobody needs is kept until the next round, where they have others.
const MARKS: usize = 1 << 20;
/// How many files and drafts clients may have together.
const MOST_HELD: usize = 512;
/// The kind of a content that names others to be kept, as inode 1 may have.
const PINNED: u8 = 7;
/// How many blobs' names one step takes out of their table at most.
const NAMES_A_STEP: u32 = 64;

/// How far it is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    /// There is no round.
    Rests,
    /// It has all blobs in their table, so that each is found at once: at
    /// this blob of the pack behind that one.
    Names(Option<[u8; 16]>, u32),
    /// At this one of what clients have.
    Held(usize),
    /// In the tree of inodes.
    Inodes,
    /// In the one of the snapshot behind this.
    Snapshots(Option<[u8; 8]>),
    /// It frees: at this blob of the pack behind that one.
    Frees(Option<[u8; 16]>, u32),
}

impl Stage {
    /// The pack that it is behind.
    const fn last(self) -> Option<[u8; 16]> {
        match self {
            Stage::Frees(last, _) => last,
            _ => None,
        }
    }
}

/// A blob on the way to where a walk is, and which of those that it names
/// is next. Nothing if it wasn't looked for itself yet.
type Step = (Hash, Option<u32>);

/// What a round knows.
pub(crate) struct Collector {
    stage: Stage,
    marks: [u64; MARKS / 64],
    /// What the marks are chosen by, besides the pack.
    salt: u64,
    /// The tables of the moment at which it began.
    packs: u64,
    blobs: u64,
    inodes: u64,
    /// What clients had then, and whether that is a piece of a file.
    held: [(Hash, bool); MOST_HELD + HELD_BY_PENS],
    count: usize,
    /// The way in a tree of inodes.
    way: [(u64, u32); DEEPEST],
    deep: usize,
    /// The way in a content.
    content: [Step; DEEPEST],
    down: usize,
    /// It is let go if fewer nodes are free than this.
    least: u64,
    /// The table of blobs lacks some, and they take too long to find.
    lacks: bool,
    /// It was made whole before this round.
    whole: bool,
    /// Free one pack in a step: several were too much for one.
    single: bool,
    /// In which life clients had what they had
    /// ([`crate::commit::Desk::life`]).
    life: u64,
    /// The step at hand has come further.
    moved: bool,
    /// The number of the round that was begun last, and of the last one
    /// that came to its end.
    begun: u64,
    swept: u64,
}

/// For whoever waits for a round: it has ended, and what it freed can be
/// used.
const ENDED: u64 = u64::MAX;
/// How many rounds may begin and be broken off, for whatever others do,
/// before who waits for one is told that there is no room.
const BROKEN_OFF: u64 = 4;

impl Collector {
    pub(crate) const NONE: Collector = Collector {
        stage: Stage::Rests,
        marks: [0; MARKS / 64],
        salt: 0,
        packs: 0,
        blobs: 0,
        inodes: 0,
        held: [([0; 32], false); MOST_HELD + HELD_BY_PENS],
        count: 0,
        way: [(0, 0); DEEPEST],
        deep: 0,
        content: [([0; 32], None); DEEPEST],
        down: 0,
        least: 0,
        lacks: false,
        whole: false,
        single: false,
        life: 0,
        moved: false,
        begun: 0,
        swept: 0,
    };

    /// There is no round any more.
    pub(crate) fn stops(&mut self) {
        self.stage = Stage::Rests;
        self.deep = 0;
        self.down = 0;
        self.count = 0;
        self.single = false;
    }

    #[cfg(test)]
    pub(crate) const fn begun(&self) -> u64 {
        self.begun
    }

    #[cfg(test)]
    pub(crate) const fn has_least(&mut self, least: u64) {
        self.least = least;
    }

    /// Whether the state that it began with is needed.
    pub(crate) const fn is_at_it(&self) -> bool {
        !matches!(self.stage, Stage::Rests | Stage::Names(..))
    }

    fn mark(&self, pack: &[u8; 16]) -> (usize, u64) {
        let mut says = [0; 24];
        let (name, salt) = says.split_at_mut(16);
        name.copy_from_slice(pack);
        salt.copy_from_slice(&self.salt.to_le_bytes());
        let hash = columen_blake3::hash(&says);
        let word = u64_at(&hash, 0).unwrap_or(0);
        let mark = usize::try_from(word % (1 << 20)).unwrap_or(0);
        (mark / 64, 1 << (mark % 64))
    }

    fn marks(&mut self, pack: &[u8; 16]) {
        let (word, bit) = self.mark(pack);
        if let Some(word) = self.marks.get_mut(word) {
            *word |= bit;
        }
    }

    fn is_marked(&self, pack: &[u8; 16]) -> bool {
        let (word, bit) = self.mark(pack);
        self.marks.get(word).is_none_or(|word| word & bit != 0)
    }

    fn holds(&mut self, name: Hash, piece: bool) -> Result<(), Wrong> {
        if name == [0; 32] {
            return Ok(());
        }
        let place = self.held.get_mut(self.count).ok_or(Wrong::NoRoom)?;
        *place = (name, piece);
        self.count = self.count.saturating_add(1);
        Ok(())
    }

    /// Walk this content next.
    fn enters(&mut self, name: Hash) -> Result<(), Wrong> {
        if name == [0; 32] {
            return Ok(());
        }
        let place = self.content.get_mut(self.down);
        *place.ok_or(damaged("a file is too deep", 0))? = (name, None);
        self.down = self.down.saturating_add(1);
        Ok(())
    }

    /// Walk this tree of inodes next.
    fn climbs(&mut self, root: u64) {
        self.way = [(root, 0); DEEPEST];
        self.deep = usize::from(root != 0);
    }
}

/// What a content names at one place.
enum Names {
    /// Nothing there or behind it.
    No,
    /// Nothing there.
    Hole,
    Piece(Hash),
    Content(Hash),
}

impl<D: Disk> Tessera<'_, D> {
    fn collector(&mut self) -> Result<&mut Collector, Wrong> {
        let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
        Ok(&mut desk.collector)
    }

    /// Nothing comes of this round, and the state that it began with is
    /// needed no more.
    pub(crate) fn stops_collecting(&mut self) {
        if let Some(desk) = self.desk.as_mut() {
            if desk.collector.is_at_it() {
                desk.nodes.lets_go();
            }
            desk.collector.stops();
        }
    }

    /// If the state that is kept takes too much of the room for nodes, those
    /// who change files need that more. Whether the round is over for it.
    pub(crate) fn makes_way(&mut self) -> bool {
        let Some(desk) = self.desk.as_ref() else {
            return false;
        };
        let is_over = desk.collector.is_at_it() && desk.nodes.free() < desk.collector.least;
        if is_over {
            self.stops_collecting();
        }
        is_over
    }

    /// Go on for one step. Whether there is more to do at once.
    ///
    /// # Errors
    /// [`Wrong`]. The round is over then, unless it was [`Wrong::Failed`]
    /// or [`Wrong::Later`].
    pub(crate) fn collects<'a>(
        &mut self,
        held: impl Iterator<Item = Held<'a, Node, Draft>>,
    ) -> Result<bool, Wrong> {
        self.prepares()?;
        self.collector()?.moved = false;
        match self.goes_on(held) {
            Ok(more) => Ok(more),
            Err(Wrong::TooMuch) => {
                let is = self.collector()?;
                if is.moved {
                    return Ok(true);
                }
                // One blob alone has cost too much.
                let first = !is.whole && is.is_at_it();
                self.stops_collecting();
                let is = self.collector()?;
                (is.lacks, is.whole) = (first, false);
                first.then_some(true).ok_or(Wrong::TooMuch)
            }
            Err(wrong @ (Wrong::Failed | Wrong::Unsure(_))) => Err(wrong),
            Err(wrong) => {
                self.stops_collecting();
                Err(wrong)
            }
        }
    }

    /// Go on for one step for somebody who found no room. `since` is what
    /// this gave them last. The answer: nothing if a whole round has ended
    /// that began after they first asked, and they have asked again since.
    ///
    /// # Errors
    /// [`Wrong`].
    pub(crate) fn collects_for<'a>(
        &mut self,
        since: Option<u64>,
        held: impl Iterator<Item = Held<'a, Node, Draft>>,
    ) -> Result<Option<u64>, Wrong> {
        if since == Some(ENDED) {
            return Ok(None);
        }
        // A round that is under way may have passed what is not needed
        // any more by now.
        let since = match since {
            Some(since) => since,
            None => self.collector()?.begun,
        };
        match self.collects(held) {
            Ok(_) => {}
            Err(wrong @ (Wrong::Failed | Wrong::Unsure(_) | Wrong::TooMuch | Wrong::Later)) => {
                return Err(wrong)
            }
            // Nothing is ever freed on this volume, or there is no room
            // even for that.
            Err(_) => return Ok(None),
        }
        let is = self.collector()?;
        if is.swept <= since {
            let is_over = is.begun > since.saturating_add(BROKEN_OFF);
            return Ok((!is_over).then_some(since));
        }
        // What a commit gives up can be used after the next.
        if self.desk.as_ref().is_some_and(|desk| desk.gave_up()) {
            self.commits(true, |_| Ok(()))?;
        }
        Ok(Some(ENDED))
    }

    fn goes_on<'a>(
        &mut self,
        held: impl Iterator<Item = Held<'a, Node, Draft>>,
    ) -> Result<bool, Wrong> {
        if self.makes_way() {
            return Ok(false);
        }
        let is = self.collector()?;
        if is.stage == Stage::Rests {
            if is.lacks {
                is.stage = Stage::Names(None, 0);
            } else {
                self.begins_round(held)?;
            }
        }
        loop {
            let is = self.collector()?;
            match is.stage {
                Stage::Rests => return Ok(false),
                Stage::Names(last, from) => return self.adds_names(last, from),
                Stage::Held(n) => {
                    if is.down != 0 {
                        self.walks_content()?;
                        continue;
                    }
                    let Some((name, piece)) = is.held.get(..is.count).and_then(|h| h.get(n)) else {
                        let root = is.inodes;
                        is.climbs(root);
                        is.stage = Stage::Inodes;
                        continue;
                    };
                    let (name, piece) = (*name, *piece);
                    if piece {
                        self.keeps_pack_of(&name)?;
                    } else {
                        is.enters(name)?;
                    }
                    let is = self.collector()?;
                    is.stage = Stage::Held(n.saturating_add(1));
                    is.moved = true;
                }
                Stage::Inodes => {
                    self.walks_inodes()?;
                    self.collector()?.stage = Stage::Snapshots(None);
                }
                Stage::Snapshots(last) => {
                    self.walks_inodes()?;
                    let desk = self.desk.as_ref().ok_or(Wrong::Failed)?;
                    let next = match desk.word(superblock_at::SNAPSHOTS) {
                        0 => None,
                        root => SNAPSHOTS.after(&mut self.blocks, root, last.as_ref())?,
                    };
                    let is = self.collector()?;
                    is.moved = true;
                    if let Some((key, value)) = next {
                        is.climbs(u64_at(&value, 16).unwrap_or(0));
                        is.stage = Stage::Snapshots(Some(key));
                    } else {
                        is.stage = Stage::Frees(None, 0);
                    }
                }
                Stage::Frees(last, from) => return self.frees(last, from),
            }
        }
    }

    /// Begin a round with all that there is now.
    fn begins_round<'a>(
        &mut self,
        held: impl Iterator<Item = Held<'a, Node, Draft>>,
    ) -> Result<(), Wrong> {
        let pens = &*self.pens;
        let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
        let life = desk.life;
        let is = &mut desk.collector;
        is.count = 0;
        is.life = life;
        for one in held {
            match one {
                Held::Node(node) => is.holds(node.content, false)?,
                // One of which something is lost can't be kept any more.
                Held::Draft(draft) if !draft.is_of(life) => {}
                Held::Draft(draft) => is.holds(draft.node().content, false)?,
            }
        }
        // The pieces of drafts that their contents don't name yet.
        for name in pens.iter().flat_map(|pen| pen.pieces(life)) {
            is.holds(*name, true)?;
        }
        is.marks.fill(0);
        is.salt = is.salt.wrapping_add(1);
        (is.packs, is.blobs, is.inodes) = (desk.last.packs, desk.last.blobs, desk.last.inodes);
        is.down = 0;
        is.deep = 0;
        is.least = desk.nodes.free() / 2;
        is.stage = Stage::Held(0);
        is.begun = is.begun.saturating_add(1);
        desk.nodes.keeps();
        Ok(())
    }

    /// The tables of the moment at which the round began.
    fn roots_then(&mut self) -> Result<Roots, Wrong> {
        let (roots, _) = self.roots()?;
        let is = self.collector()?;
        Ok(Roots {
            packs: is.packs,
            blobs: is.blobs,
            ..roots
        })
    }

    /// The pack in which this blob is found is needed.
    fn keeps_pack_of(&mut self, name: &Hash) -> Result<(), Wrong> {
        let then = self.roots_then()?;
        if let Some(pack) = holds(&mut self.blocks, &then, name)? {
            self.collector()?.marks(&pack);
            return Ok(());
        }
        // It may have been made since: then its pack is not one of those
        // that this round frees.
        let is_new = making(&self.desk).is_some_and(|making| making.names().any(|n| n == name));
        let (now, _) = self.roots()?;
        if is_new || holds(&mut self.blocks, &now, name)?.is_some() {
            return Ok(());
        }
        let desk = self.desk.as_ref().ok_or(Wrong::Failed)?;
        let is = &desk.collector;
        if matches!(is.stage, Stage::Held(_)) && is.life != desk.life {
            // It is a draft's that was lost since.
            self.stops_collecting();
            return Err(Wrong::Failed);
        }
        let number = u64::from_be_bytes(*name.first_chunk().unwrap_or(&[0; 8]));
        Err(damaged("a blob is gone", number))
    }

    /// What a content names at this place.
    fn names_at(&mut self, name: &Hash, at: u32) -> Result<Names, Wrong> {
        let index = self.manifest(name)?;
        let slot = self.slot(index)?;
        let (manifest, odd) = (slot.manifest()?, slot.odd());
        let hash = |bytes: &[u8], at| {
            let hash = range(bytes, at, 32).and_then(|hash| hash.try_into().ok());
            hash.ok_or(odd)
        };
        let is_end = at >= manifest.entry_count;
        Ok(match manifest.kind {
            INLINE | SYMLINK | DIRECTORY => Names::No,
            CHUNK_LIST | CHUNK_TREE | DIRECTORY_2L if is_end => Names::No,
            CHUNK_LIST => {
                let piece = manifest.chunk_at(at).map_err(|_| odd)?;
                let name = hash(piece, 0)?;
                if name == [0; 32] || u32_at(piece, 44).ok_or(odd)? & HOLE != 0 {
                    Names::Hole
                } else {
                    Names::Piece(name)
                }
            }
            CHUNK_TREE => {
                let list = manifest.tree_at(at).map_err(|_| odd)?;
                Names::Content(hash(list, 0)?)
            }
            DIRECTORY_2L => {
                let bucket = manifest.dir_bucket_at(at).map_err(|_| odd)?;
                Names::Content(hash(bucket, 8)?)
            }
            DIRECTORY_BTREE => match manifest.dir_btree_is_leaf() {
                Some(true) => Names::No,
                Some(false) if is_end => Names::No,
                Some(false) => {
                    let child = manifest.dir_btree_inner_at(at).map_err(|_| odd)?;
                    Names::Content(hash(child, 0)?)
                }
                None => return Err(odd),
            },
            // It has no names of its own to be known here.
            PINNED if manifest.body.is_empty() => Names::No,
            PINNED => return Err(Wrong::Fixed),
            _ => return Err(odd),
        })
    }

    /// Mark all that the content at hand names, and it.
    fn walks_content(&mut self) -> Result<(), Wrong> {
        loop {
            self.blocks.step()?;
            let is = self.collector()?;
            let Some(top) = is.down.checked_sub(1) else {
                return Ok(());
            };
            let (name, at) = is.content.get(top).copied().ok_or(Wrong::Failed)?;
            let next = match at {
                None => {
                    self.keeps_pack_of(&name)?;
                    Some(0)
                }
                Some(at) => {
                    let next = Some(at.saturating_add(1));
                    match self.names_at(&name, at)? {
                        Names::No => {
                            let is = self.collector()?;
                            is.down = top;
                            is.moved = true;
                            continue;
                        }
                        Names::Hole => next,
                        Names::Piece(name) => {
                            self.keeps_pack_of(&name)?;
                            next
                        }
                        Names::Content(name) => {
                            self.collector()?.enters(name)?;
                            next
                        }
                    }
                }
            };
            let is = self.collector()?;
            is.content.get_mut(top).ok_or(Wrong::Failed)?.1 = next;
            is.moved = true;
        }
    }

    /// Mark all that the inodes of the tree at hand name.
    fn walks_inodes(&mut self) -> Result<(), Wrong> {
        loop {
            self.walks_content()?;
            let is = self.collector()?;
            let Some(top) = is.deep.checked_sub(1) else {
                return Ok(());
            };
            let (block, index) = is.way.get(top).copied().ok_or(Wrong::Failed)?;
            let bad = INODES.wrong(block);
            // Snapshots have most nodes in common. One is known when all of
            // it was walked.
            let nodes = self.desk.as_mut().map(|desk| &mut desk.nodes);
            let nodes = nodes.ok_or(Wrong::Failed)?;
            let known = index == 0 && nodes.is_known(block);
            let node = INODES.node(&mut self.blocks, block)?;
            if index >= node.count || known {
                nodes.knows(block);
                let is = self.collector()?;
                is.deep = top;
                is.moved = true;
                continue;
            }
            let next = (block, index.saturating_add(1));
            if node.leaf {
                let (key, record) = node.entry(index).ok_or(bad)?;
                self.walks_inode(u32::from_be_bytes(key), &record)?;
            } else {
                let child = node.child(index).ok_or(bad)?;
                let is = self.collector()?;
                *is.way.get_mut(is.deep).ok_or(bad)? = (child, 0);
                is.deep = is.deep.saturating_add(1);
            }
            let is = self.collector()?;
            *is.way.get_mut(top).ok_or(Wrong::Failed)? = next;
            is.moved = true;
        }
    }

    fn walks_inode(&mut self, number: u32, record: &[u8; 144]) -> Result<(), Wrong> {
        let hash = |at| {
            let hash = range(record, at, 32).and_then(|hash| hash.try_into().ok());
            hash.ok_or(INODES.wrong(number.into()))
        };
        let (content, more): (Hash, Hash) = (hash(inode_at::CONTENT)?, hash(inode_at::MORE)?);
        if more != [0; 32] {
            self.keeps_pack_of(&more)?;
        }
        self.collector()?.enters(content)
    }

    /// Have the next names of blobs in their table, as many as one step
    /// may.
    fn adds_names(&mut self, last: Option<[u8; 16]>, from: u32) -> Result<bool, Wrong> {
        let (mut last, mut from) = (last, from);
        let mut is_end = false;
        self.commits(true, |this| {
            let mut added = 0u32;
            while added < NAMES_A_STEP && this.blocks.has_left(2) {
                let (roots, _) = this.roots()?;
                let Some((name, entry)) =
                    PACKS.after(&mut this.blocks, roots.packs, last.as_ref())?
                else {
                    is_end = true;
                    break;
                };
                let blob = match Pack::new(&entry) {
                    Some(pack) => pack.name_of(&mut this.blocks, &roots, from)?,
                    None => None,
                };
                let Some(blob) = blob else {
                    (last, from) = (Some(name), 0);
                    continue;
                };
                from = from.saturating_add(1);
                let has = this.trees(|trees, next| match next.blobs {
                    0 => Ok(None),
                    root => BLOBS.get(trees.blocks, root, &blob),
                })?;
                let is_there = match has {
                    Some(pack) => PACKS.get(&mut this.blocks, roots.packs, &pack)?.is_some(),
                    None => false,
                };
                if !is_there {
                    this.trees(|trees, next| trees.puts(BLOBS, &mut next.blobs, &blob, &name))?;
                    added = added.saturating_add(1);
                }
            }
            Ok(())
        })?;
        let is = self.collector()?;
        is.moved = true;
        is.stage = if is_end {
            (is.lacks, is.whole) = (false, true);
            Stage::Rests
        } else {
            Stage::Names(last, from)
        };
        Ok(true)
    }

    /// The first pack behind this one that nobody needs. None is looked for
    /// when less than `part` of what the step may cost is left.
    fn next_dead(
        &mut self,
        last: Option<[u8; 16]>,
        part: u32,
    ) -> Result<Option<Entry<16, 64>>, Wrong> {
        let mut last = last;
        let root = self.collector()?.packs;
        loop {
            if !self.blocks.has_left(part) {
                return Err(Wrong::TooMuch);
            }
            self.blocks.step()?;
            let next = PACKS.after(&mut self.blocks, root, last.as_ref())?;
            let Some((name, entry)) = next else {
                return Ok(None);
            };
            // Those of a group with a key of its own are a kernel's to
            // free: what is in them can't be found here.
            let is = self.collector()?;
            if Pack::new(&entry).is_some() && !is.is_marked(&name) {
                return Ok(Some((name, entry)));
            }
            last = Some(name);
            // The first behind this one is the same.
            if let Stage::Frees(at, _) = &mut is.stage {
                *at = last;
            }
            is.moved = true;
        }
    }

    /// Free packs that have no mark, as many as one step may.
    fn frees(&mut self, last: Option<[u8; 16]>, from: u32) -> Result<bool, Wrong> {
        let Some(first) = self.next_dead(last, u32::MAX)? else {
            self.stops_collecting();
            let is = self.collector()?;
            is.whole = false;
            is.swept = is.begun;
            return Ok(false);
        };
        let is = self.collector()?;
        let (before, single) = (is.stage, is.single);
        let (mut last, mut from) = (last, from);
        let done = self.commits(true, |this| {
            let (mut next, mut names) = (Some(first), 0u32);
            while let Some((name, entry)) = next {
                // First its blobs leave their table, unless that says that
                // they are in another pack.
                let (roots, _) = this.roots()?;
                let pack = Pack::new(&entry).ok_or(Wrong::Failed)?;
                loop {
                    if names >= NAMES_A_STEP || !this.blocks.has_left(2) {
                        return Ok(());
                    }
                    let blob = match pack.name_of(&mut this.blocks, &roots, from) {
                        // Its table is a help, and it is not in it.
                        Err(Wrong::Damaged(_)) => None,
                        blob => blob?,
                    };
                    let Some(blob) = blob else {
                        break;
                    };
                    names = names.saturating_add(1);
                    this.trees(|trees, next| {
                        if next.blobs == 0 {
                            return Ok(());
                        }
                        let has = BLOBS.get(trees.blocks, next.blobs, &blob)?;
                        if has == Some(name) {
                            trees.removes(BLOBS, &mut next.blobs, &blob)?;
                        }
                        Ok(())
                    })?;
                    from = from.saturating_add(1);
                }
                this.frees_pack(&name, &entry)?;
                (last, from) = (Some(name), 0);
                if single {
                    return Ok(());
                }
                next = match this.next_dead(last, 2) {
                    Err(Wrong::TooMuch) => return Ok(()),
                    dead => dead?,
                };
            }
            Ok(())
        });
        let is = self.collector()?;
        match done {
            Ok(()) => {
                is.stage = Stage::Frees(last, from);
                is.single = false;
                is.moved = true;
                Ok(true)
            }
            Err(Wrong::TooMuch) if !single && last != before.last() => {
                is.stage = before;
                is.single = true;
                is.moved = true;
                Ok(true)
            }
            Err(Wrong::TooMuch) => {
                // This one has too many pieces for a step.
                is.stage = Stage::Frees(Some(first.0), 0);
                is.single = false;
                is.moved = true;
                Ok(true)
            }
            Err(wrong) => {
                // Unless the volume is not known any more.
                if is.stage != Stage::Rests {
                    is.stage = before;
                }
                Err(wrong)
            }
        }
    }
}
