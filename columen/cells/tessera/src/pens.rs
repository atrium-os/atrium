//! Drafts: files that have no name yet, while they are written
//! (docs/spec/columen-store-writing.md §3).
//!
//! What a draft is, is the name of its content, as for any file. A pen
//! holds what was written since that content was made: one piece of it, and
//! the names of the other new pieces of one list. The files that come of it
//! are laid out as Atrium's kernel lays out its own: pieces of one size,
//! 256 in a list, and above more than one list one tree of them.

use crate::commit::Source;
use crate::making::What;
use crate::packs::{blob, Hash, MOST_BLOB, MOST_MANIFEST};
use crate::volume::{making, Node, Tessera, HOLE};
use columen_files::blocks::{Disk, BLOCK};
use columen_files::{damaged, Facts, Kind, Wrong};
use core::num::NonZeroU64;
use tessera_decode::codec::MANIFEST_HEADER_SIZE;
use tessera_decode::le::{u32_at, u64_at};
use tessera_decode::manifest::{
    CHUNK_LIST, CHUNK_RECORD_SIZE, CHUNK_TREE, INLINE, TREE_RECORD_SIZE,
};

/// The size of the pieces of a new file.
#[allow(clippy::unwrap_used)] // At compile time.
pub const PIECE: NonZeroU64 = NonZeroU64::new(1 << 16).unwrap();
/// How many pieces a list has.
const LIST: usize = 256;
const LIST_64: u64 = 256;
/// How many pieces four pens may have that no content names yet.
pub(crate) const HELD_BY_PENS: usize = 4 * LIST;
/// How many lists a file may have: as many as one tree names.
const LISTS: u64 = 6500;
const _: () = assert!(6500 * TREE_RECORD_SIZE + MANIFEST_HEADER_SIZE < MOST_MANIFEST);
/// The largest file that is all in its manifest.
pub const MOST_INLINE: u64 = 2048;
/// How far behind the end of a file one call may go.
pub const MOST_GAP: u64 = 1 << 28;

/// A draft.
#[derive(Clone, Copy, Debug)]
pub struct Draft {
    content: Hash,
    size: u64,
    /// The size of its pieces.
    piece: NonZeroU64,
    /// The content has all its bytes and no pieces.
    leaf: bool,
    /// The content that it began with.
    pub(crate) began: Hash,
    /// Something of it was put into a pack that perhaps no commit has
    /// ended, in this life ([`crate::commit::Desk::life`]).
    life: Option<u64>,
}

impl Draft {
    /// The same as a file that is read.
    #[must_use]
    pub const fn node(&self) -> Node {
        Node {
            number: 0,
            content: self.content,
            facts: Facts {
                kind: Kind::File,
                size: self.size,
                changed: 0,
                runs: false,
            },
        }
    }

    /// Its content, its size, and whether that is all in its manifest.
    pub(crate) const fn is(&self) -> (Hash, u64, bool) {
        (self.content, self.size, self.leaf)
    }

    /// Whether all that was written of it is there in this life.
    pub(crate) fn is_of(&self, life: u64) -> bool {
        self.life.is_none_or(|of| of == life)
    }

    /// It is one of the file that it was kept as.
    pub(crate) fn kept(&mut self) {
        self.began = self.content;
        self.life = None;
    }

    fn pieces(&self) -> u64 {
        self.size.div_ceil(self.piece.get())
    }
}

/// What is known of a piece.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Piece {
    /// It is as the content has it.
    Same,
    /// It has nothing but noughts.
    Hole,
    Is(Hash),
}

/// What one writer has in hand.
pub struct Pen {
    bytes: [u8; MOST_BLOB],
    /// Which piece that is, and how many bytes it has.
    at: Option<u64>,
    have: usize,
    changed: bool,
    /// How many bytes the draft has now.
    size: u64,
    /// It is in use: the draft isn't what its content says.
    used: bool,
    /// Which list `new` is about, if it has anything.
    list: Option<u64>,
    new: [Piece; LIST],
    /// The life in which they were put somewhere, as [`Draft`] has it.
    life: Option<u64>,
}

impl Pen {
    /// Of no draft.
    pub const NONE: Pen = Pen {
        bytes: [0; MOST_BLOB],
        at: None,
        have: 0,
        changed: false,
        size: 0,
        used: false,
        list: None,
        new: [Piece::Same; LIST],
        life: None,
    };

    pub(crate) fn bytes(&self) -> &[u8] {
        self.bytes.get(..self.have).unwrap_or(&[])
    }

    /// The pieces that it has put somewhere and no content names yet, if
    /// they are there in this life.
    pub(crate) fn pieces(&self, life: u64) -> impl Iterator<Item = &Hash> {
        let there = self.life == Some(life);
        self.new
            .iter()
            .filter(move |_| there)
            .filter_map(|is| match is {
                Piece::Is(name) => Some(name),
                _ => None,
            })
    }

    /// Have nothing.
    pub fn clears(&mut self) {
        self.at = None;
        self.changed = false;
        self.used = false;
        self.folded();
    }

    fn folded(&mut self) {
        self.list = None;
        self.new.fill(Piece::Same);
        self.life = None;
    }

    /// This piece is that now.
    fn says(&mut self, number: u64, is: Piece) {
        self.list = Some(number / LIST_64);
        if let Some(place) = within(number).and_then(|n| self.new.get_mut(n)) {
            *place = is;
        }
    }

    fn piece(&self, number: u64) -> Piece {
        let mine = self.list == Some(number / LIST_64);
        let is = within(number).filter(|_| mine);
        let is = is.and_then(|n| self.new.get(n)).copied();
        is.unwrap_or(Piece::Same)
    }
}

/// Which one of its list a piece is.
fn within(number: u64) -> Option<usize> {
    usize::try_from(number % LIST_64).ok()
}

/// It is in pieces that are not made here.
const ODD: Wrong = Wrong::Fixed;

impl<D: Disk> Tessera<'_, D> {
    fn pen(&mut self, pen: usize) -> Result<&mut Pen, Wrong> {
        self.pens.get_mut(pen).ok_or(Wrong::Failed)
    }

    /// A draft that begins as this file, or with nothing.
    ///
    /// # Errors
    /// [`Wrong::Fixed`] if the file is laid out in a way of its own.
    pub(crate) fn begins_draft(&mut self, file: Option<&Node>) -> Result<Draft, Wrong> {
        self.prepares()?;
        let mut draft = Draft {
            content: [0; 32],
            size: 0,
            piece: PIECE,
            leaf: false,
            began: [0; 32],
            life: None,
        };
        let Some(file) = file else {
            return Ok(draft);
        };
        if file.facts.kind != Kind::File {
            return Err(Wrong::NotThat);
        }
        draft.began = file.content;
        draft.size = file.facts.size;
        if draft.size == 0 {
            return Ok(draft);
        }
        draft.content = file.content;
        let mut list = file.content;
        let index = self.manifest(&list)?;
        let slot = self.slot(index)?;
        let manifest = slot.manifest()?;
        let mut second = None;
        match manifest.kind {
            INLINE => {
                draft.leaf = true;
                return Ok(draft);
            }
            CHUNK_LIST => {}
            CHUNK_TREE => {
                let first = manifest.tree_at(0).map_err(|_| ODD)?;
                list = first.first_chunk().copied().ok_or(ODD)?;
                second = manifest.tree_at(1).ok().and_then(|t| u64_at(t, 32));
            }
            _ => return Err(slot.odd()),
        }
        let index = self.manifest(&list)?;
        let manifest = self.slot(index)?.manifest()?;
        let first = manifest.chunk_at(0).map_err(|_| ODD)?;
        let size = u64::from(u32_at(first, 40).ok_or(ODD)?);
        let piece = if draft.size <= size {
            // It has one, which may be shorter than others would be.
            size.checked_next_power_of_two()
                .ok_or(ODD)?
                .max(PIECE.get())
        } else {
            size
        };
        let most = u64::try_from(MOST_BLOB).unwrap_or(0);
        let good = piece.is_power_of_two()
            && (4096..=most).contains(&piece)
            && second.is_none_or(|second| second == piece.saturating_mul(LIST_64));
        draft.piece = NonZeroU64::new(piece).ok_or(ODD)?;
        good.then_some(draft).ok_or(ODD)
    }

    /// Whether all that was written of it is still there.
    fn lives(&mut self, draft: &Draft) -> Result<(), Wrong> {
        self.prepares()?;
        let life = self.desk.as_ref().ok_or(Wrong::Failed)?.life;
        match draft.life {
            Some(of) if of != life => Err(Wrong::Failed),
            _ => Ok(()),
        }
    }

    /// Something of it was put into the pack that is being written.
    fn has_put(&mut self, draft: &mut Draft) -> Result<(), Wrong> {
        let life = self.desk.as_ref().ok_or(Wrong::Failed)?.life;
        if draft.life.is_some_and(|of| of != life) {
            return Err(Wrong::Failed);
        }
        draft.life = Some(life);
        Ok(())
    }

    /// Have the draft in this pen, which has it already or nothing.
    fn takes(&mut self, pen: usize, draft: &mut Draft) -> Result<(), Wrong> {
        self.lives(draft)?;
        let has = self.pen(pen)?;
        if has.used {
            // It was made shorter, but not to the end.
            if has.size < draft.size {
                self.lays(pen, draft)?;
                self.folds(pen, draft)?;
            }
            return Ok(());
        }
        has.clears();
        has.size = draft.size;
        if draft.leaf {
            let before = *draft;
            if let Err(wrong) = self.parts(pen, draft) {
                *draft = before;
                self.pen(pen)?.clears();
                return Err(wrong);
            }
        }
        self.pen(pen)?.used = true;
        Ok(())
    }

    /// Its content is all in its manifest: make pieces of that.
    fn parts(&mut self, pen: usize, draft: &mut Draft) -> Result<(), Wrong> {
        let content = draft.content;
        let index = self.manifest(&content)?;
        let size = draft.size;
        let body = self.slot(index)?.manifest()?.body.len();
        if u64::try_from(body).ok() != Some(size) {
            return Err(damaged("a file is not as long as its inode says", 0));
        }
        draft.content = [0; 32];
        draft.leaf = false;
        draft.size = 0;
        self.pen(pen)?.size = 0;
        for number in 0..size.div_ceil(PIECE.get()) {
            self.turns(pen, draft, number, true)?;
            let slot = self.manifests.get(index).ok_or(Wrong::Failed)?;
            let has = self.pens.get_mut(pen).ok_or(Wrong::Failed)?;
            let from = number.saturating_mul(PIECE.get());
            let end = from.saturating_add(PIECE.get()).min(size);
            let range = usize::try_from(from).ok().zip(usize::try_from(end).ok());
            let bytes = range.and_then(|(from, end)| slot.manifest().ok()?.body.get(from..end));
            let bytes = bytes.ok_or(Wrong::Failed)?;
            let to = has.bytes.get_mut(..bytes.len()).ok_or(Wrong::Failed)?;
            to.copy_from_slice(bytes);
            has.have = bytes.len();
            has.changed = true;
            has.size = end;
        }
        Ok(())
    }

    /// Have this piece in the pen: with what is in it, unless all of that
    /// is to be written over.
    fn turns(
        &mut self,
        pen: usize,
        draft: &mut Draft,
        number: u64,
        whole: bool,
    ) -> Result<(), Wrong> {
        if self.pen(pen)?.at == Some(number) {
            return Ok(());
        }
        if number / LIST_64 >= LISTS {
            return Err(Wrong::NoRoom);
        }
        self.leaves(pen, draft, number / LIST_64)?;
        let has = self.pen(pen)?;
        let begin = number.saturating_mul(draft.piece.get());
        let have = has.size.saturating_sub(begin).min(draft.piece.get());
        let have = usize::try_from(have).map_err(|_| Wrong::Failed)?;
        has.at = None;
        has.changed = false;
        has.have = have;
        if have != 0 && !whole {
            let is = match has.piece(number) {
                Piece::Same => self.finds_piece(draft, number, have)?,
                is => is,
            };
            let (roots, _) = self.roots()?;
            let has = self.pens.get_mut(pen).ok_or(Wrong::Failed)?;
            if let Piece::Is(name) = is {
                let making = making(&self.desk);
                let length = blob(&mut self.blocks, &roots, making, &name, &mut has.bytes)?;
                if length < have {
                    return Err(damaged("a piece is too short", begin));
                }
            } else {
                has.bytes.get_mut(..have).ok_or(Wrong::Failed)?.fill(0);
            }
        }
        self.pen(pen)?.at = Some(number);
        Ok(())
    }

    /// Whatever the pen has is noted, so that another piece, which is in
    /// this list, can be next.
    fn leaves(&mut self, pen: usize, draft: &mut Draft, list: u64) -> Result<(), Wrong> {
        self.lays(pen, draft)?;
        if self.pen(pen)?.list.is_some_and(|has| has != list) {
            self.folds(pen, draft)?;
        }
        Ok(())
    }

    /// The list that is this one of the content, if it has so many.
    fn list_of(&mut self, draft: &Draft, list: u64) -> Result<Option<Hash>, Wrong> {
        if draft.pieces().div_ceil(LIST_64) <= list {
            return Ok(None);
        }
        let index = self.manifest(&draft.content)?;
        let slot = self.slot(index)?;
        let manifest = slot.manifest()?;
        if manifest.kind == CHUNK_LIST && list == 0 {
            return Ok(Some(draft.content));
        }
        let number = u32::try_from(list).map_err(|_| Wrong::NoRoom)?;
        let child = manifest.tree_at(number).map_err(|_| ODD)?;
        let begins = list
            .saturating_mul(LIST_64)
            .saturating_mul(draft.piece.get());
        if u64_at(child, 32) != Some(begins) {
            return Err(ODD);
        }
        Ok(child.first_chunk().copied())
    }

    /// What the content has for this piece, which has so many bytes.
    fn finds_piece(&mut self, draft: &Draft, number: u64, have: usize) -> Result<Piece, Wrong> {
        let list = self.list_of(draft, number / LIST_64)?;
        let index = self.manifest(&list.ok_or(Wrong::Failed)?)?;
        let slot = self.slot(index)?;
        let n = u32::try_from(number % LIST_64).map_err(|_| Wrong::Failed)?;
        let record = slot.manifest()?.chunk_at(n).map_err(|_| ODD)?;
        let begin = number.saturating_mul(draft.piece.get());
        let have = u32::try_from(have).ok();
        if u64_at(record, 32) != Some(begin) || u32_at(record, 40) != have {
            return Err(ODD);
        }
        if u32_at(record, 44).unwrap_or(0) & HOLE != 0 {
            return Ok(Piece::Hole);
        }
        let name = record.first_chunk().copied();
        name.map(Piece::Is).ok_or(Wrong::Failed)
    }

    /// Put the piece that the pen has into the pack, if it was changed.
    fn lays(&mut self, pen: usize, draft: &mut Draft) -> Result<(), Wrong> {
        let has = self.pen(pen)?;
        let Some(number) = has.at.filter(|_| has.changed) else {
            return Ok(());
        };
        let is = if has.bytes().iter().all(|byte| *byte == 0) {
            Piece::Hole
        } else {
            let name = self.keeps_blob(What::Piece, Source::Pen(pen))?;
            self.has_put(draft)?;
            Piece::Is(name)
        };
        let has = self.pen(pen)?;
        has.says(number, is);
        has.life = draft.life;
        has.changed = false;
        Ok(())
    }

    /// Make a content of the last one and of what is new in one list.
    fn folds(&mut self, pen: usize, draft: &mut Draft) -> Result<(), Wrong> {
        let has = self.pen(pen)?;
        let size = has.size;
        let Some(list) = has.list else {
            return Ok(());
        };
        let pieces = size.div_ceil(draft.piece.get());
        let lists = pieces.div_ceil(LIST_64);
        let first = list.saturating_mul(LIST_64);
        let count = pieces.saturating_sub(first).min(LIST_64);
        if count == 0 || lists > LISTS {
            return Err(Wrong::Failed);
        }
        if lists > 1 {
            // The list alone is of no use, and whoever asks again would
            // have one more of it on the disk each time.
            let records = count
                .saturating_mul(48)
                .saturating_add(lists.saturating_mul(40));
            let bytes = usize::try_from(records).map_err(|_| Wrong::Failed)?;
            let desk = self.desk.as_ref().ok_or(Wrong::Failed)?;
            if !desk.fits(bytes.saturating_add(BLOCK)) {
                return Err(Wrong::NoBlocks);
            }
        }
        let old = self.list_of(draft, list)?;
        let old = match old {
            Some(name) => Some(self.manifest(&name)?),
            None => None,
        };
        let has = self.pens.get(pen).ok_or(Wrong::Failed)?;
        let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
        desk.press.begins(CHUNK_LIST);
        for (n, number) in (0u32..).zip(first..first.saturating_add(count)) {
            let begin = number.saturating_mul(draft.piece.get());
            let length = size.saturating_sub(begin).min(draft.piece.get());
            let length = u32::try_from(length).map_err(|_| Wrong::Failed)?;
            let mut record = [0u8; CHUNK_RECORD_SIZE];
            let (name, flags) = match has.piece(number) {
                Piece::Hole => ([0; 32], HOLE),
                Piece::Is(name) => (name, 0),
                Piece::Same => {
                    let slot = old.and_then(|old| self.manifests.get(old));
                    let slot = slot.ok_or(Wrong::Failed)?;
                    let was = slot.manifest()?.chunk_at(n).map_err(|_| ODD)?;
                    if u64_at(was, 32) != Some(begin) || u32_at(was, 40) != Some(length) {
                        return Err(ODD);
                    }
                    let name = was.first_chunk().copied().ok_or(Wrong::Failed)?;
                    (name, u32_at(was, 44).unwrap_or(0))
                }
            };
            let what = [
                &name[..],
                &begin.to_le_bytes(),
                &length.to_le_bytes(),
                &flags.to_le_bytes(),
            ];
            let bytes = what.into_iter().flatten();
            for (to, from) in record.iter_mut().zip(bytes) {
                *to = *from;
            }
            desk.press.puts(&record)?;
            desk.press.counts(1);
        }
        let end = first
            .saturating_add(count)
            .saturating_mul(draft.piece.get());
        let mut content = self.keeps_press(draft, end.min(size))?;
        if lists > 1 {
            content = self.lists(draft, list, content, lists, size)?;
        }
        draft.content = content;
        draft.size = size;
        self.pen(pen)?.folded();
        Ok(())
    }

    /// Make the tree that has this list at its place and is otherwise as
    /// it was, with so many of them.
    fn lists(
        &mut self,
        draft: &mut Draft,
        list: u64,
        new: Hash,
        lists: u64,
        size: u64,
    ) -> Result<Hash, Wrong> {
        let old = if draft.size == 0 {
            None
        } else {
            Some(self.manifest(&draft.content)?)
        };
        let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
        desk.press.begins(CHUNK_TREE);
        for (n, number) in (0u32..).zip(0..lists) {
            let begin = number.saturating_mul(LIST_64);
            let begin = begin.saturating_mul(draft.piece.get());
            let name = if number == list {
                new
            } else {
                let slot = old.and_then(|old| self.manifests.get(old));
                let manifest = slot.ok_or(Wrong::Failed)?.manifest()?;
                if manifest.kind == CHUNK_LIST && number == 0 {
                    // It was the only one until now.
                    draft.content
                } else {
                    let child = manifest.tree_at(n).map_err(|_| ODD)?;
                    if u64_at(child, 32) != Some(begin) {
                        return Err(ODD);
                    }
                    child.first_chunk().copied().ok_or(Wrong::Failed)?
                }
            };
            desk.press.puts(&name)?;
            desk.press.puts(&begin.to_le_bytes())?;
            desk.press.counts(1);
        }
        self.keeps_press(draft, size)
    }

    fn keeps_press(&mut self, draft: &mut Draft, size: u64) -> Result<Hash, Wrong> {
        self.desk.as_mut().ok_or(Wrong::Failed)?.press.ends(size);
        let name = self.keeps_blob(What::Manifest, Source::Press)?;
        self.has_put(draft)?;
        Ok(name)
    }

    /// Write these bytes into the draft from this one on. What there is
    /// between its end and them is noughts then. The answer: how many were
    /// written, some at least.
    ///
    /// # Errors
    /// [`Wrong`].
    pub(crate) fn draws(
        &mut self,
        pen: usize,
        draft: &mut Draft,
        at: u64,
        bytes: &[u8],
    ) -> Result<usize, Wrong> {
        self.takes(pen, draft)?;
        if at.checked_add(MOST_GAP).is_none() {
            return Err(Wrong::NoRoom);
        }
        if at > self.pen(pen)?.size {
            self.lengthens(pen, draft, at)?;
        }
        let (mut at, mut rest) = (at, bytes);
        while !rest.is_empty() {
            let number = at / draft.piece;
            let inside = usize::try_from(at % draft.piece).map_err(|_| Wrong::Failed)?;
            let room = usize::try_from(draft.piece.get()).map_err(|_| Wrong::Failed)?;
            let now = room.saturating_sub(inside).min(rest.len());
            let (here, later) = rest.split_at(now);
            let size = self.pen(pen)?.size;
            let end = at.saturating_add(u64::try_from(now).unwrap_or(0));
            let whole = inside == 0 && (now == room || end >= size);
            if let Err(wrong) = self.turns(pen, draft, number, whole) {
                let done = bytes.len().saturating_sub(rest.len());
                return if done == 0 { Err(wrong) } else { Ok(done) };
            }
            let has = self.pen(pen)?;
            let until = inside.saturating_add(now);
            let to = has.bytes.get_mut(inside..until).ok_or(Wrong::Failed)?;
            to.copy_from_slice(here);
            has.have = has.have.max(until);
            has.changed = true;
            has.size = has.size.max(end);
            at = end;
            rest = later;
        }
        Ok(bytes.len())
    }

    /// Have it end here.
    ///
    /// # Errors
    /// [`Wrong`].
    pub(crate) fn ends_at(
        &mut self,
        pen: usize,
        draft: &mut Draft,
        size: u64,
    ) -> Result<(), Wrong> {
        self.takes(pen, draft)?;
        let has = self.pen(pen)?;
        if size >= has.size {
            return self.lengthens(pen, draft, size);
        }
        if size == 0 {
            has.clears();
            has.used = true;
            has.size = 0;
            (draft.content, draft.size) = ([0; 32], 0);
            return Ok(());
        }
        // The piece that is the last one then.
        let last = size.saturating_sub(1) / draft.piece;
        if has.at.is_some_and(|at| at > last) {
            has.changed = false;
            has.at = None;
        }
        self.turns(pen, draft, last, false)?;
        let inside = size.saturating_sub(last.saturating_mul(draft.piece.get()));
        let has = self.pen(pen)?;
        has.have = usize::try_from(inside).map_err(|_| Wrong::Failed)?;
        has.changed = true;
        has.size = size;
        // What was new behind it is not in the way of what comes there.
        let behind = within(last).map_or(LIST, |n| n.saturating_add(1));
        for is in has.new.iter_mut().skip(behind) {
            *is = Piece::Same;
        }
        self.lays(pen, draft)?;
        self.folds(pen, draft)
    }

    /// Have noughts behind its end up to this byte.
    fn lengthens(&mut self, pen: usize, draft: &mut Draft, size: u64) -> Result<(), Wrong> {
        let has = self.pen(pen)?;
        if size.saturating_sub(has.size) > MOST_GAP {
            return Err(Wrong::TooMuch);
        }
        if size.div_ceil(draft.piece.get()).div_ceil(LIST_64) > LISTS {
            return Err(Wrong::NoRoom);
        }
        let begun = has.size % draft.piece;
        if begun != 0 && size > has.size {
            let last = has.size / draft.piece;
            self.turns(pen, draft, last, false)?;
            let begin = last.saturating_mul(draft.piece.get());
            let have = size.saturating_sub(begin).min(draft.piece.get());
            let has = self.pen(pen)?;
            let was = has.have;
            has.have = usize::try_from(have).map_err(|_| Wrong::Failed)?;
            let new = has.bytes.get_mut(was..has.have).ok_or(Wrong::Failed)?;
            new.fill(0);
            has.changed = true;
            has.size = begin.saturating_add(have);
        }
        while self.pen(pen)?.size < size {
            let number = self.pen(pen)?.size / draft.piece;
            self.leaves(pen, draft, number / LIST_64)?;
            let has = self.pen(pen)?;
            has.at = None;
            has.says(number, Piece::Hole);
            let end = number.saturating_add(1).saturating_mul(draft.piece.get());
            has.size = end.min(size);
        }
        Ok(())
    }

    /// Have all of the draft in its content, and nothing in the pen.
    ///
    /// # Errors
    /// [`Wrong`]. The pen still has what it had then.
    pub(crate) fn settles(&mut self, pen: usize, draft: &mut Draft) -> Result<(), Wrong> {
        if !self.pen(pen)?.used {
            return Ok(());
        }
        self.takes(pen, draft)?;
        let size = self.pen(pen)?.size;
        if size == 0 {
            draft.content = [0; 32];
            draft.size = 0;
        } else if size <= MOST_INLINE {
            self.turns(pen, draft, 0, false)?;
            let has = self.pens.get(pen).ok_or(Wrong::Failed)?;
            let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
            desk.press.begins(INLINE);
            desk.press.puts(has.bytes())?;
            desk.press.counts(u32::try_from(size).unwrap_or(0));
            draft.content = self.keeps_press(draft, size)?;
            draft.size = size;
            draft.leaf = true;
        } else {
            self.lays(pen, draft)?;
            self.folds(pen, draft)?;
        }
        self.pen(pen)?.clears();
        Ok(())
    }

    /// The draft as it is to be kept: whole, and in packs that are there.
    ///
    /// # Errors
    /// [`Wrong`].
    pub(crate) fn ready(&mut self, pen: usize, draft: &mut Draft) -> Result<(), Wrong> {
        self.settles(pen, draft)?;
        self.lives(draft)
    }
}

const _: () = assert!(BLOCK <= MOST_BLOB && LIST * CHUNK_RECORD_SIZE < MOST_MANIFEST);
