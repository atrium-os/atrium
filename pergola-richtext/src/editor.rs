//! The editing core: a document, a caret and selection over it, motions,
//! typing, formatting and undo, and the geometry that maps positions to pages
//! and back. It holds no pixels; [`crate::view`] draws it.
//!
//! Positions are (block, byte) on a grapheme boundary. Every change goes
//! through `officina_core::history` as `TextOp`s; the ops note which blocks
//! they touched, and the editor hands that to the paginator, which repaginates
//! from the edit's page until breaks line up again (officina.md §7.4).

use std::rc::Rc;
use std::time::Duration;

use officina_core::history::History;
use officina_text::fields;
use officina_text::find::{count, Counts, Matcher, Query, WordCounter};
use officina_text::layout::{Fonts, LayoutCache, Line, ParaLayout};
use officina_text::lists::Numbering;
use officina_text::model::{BibSource, BibStyle, IndexEntry, SourceId, MAX_BIB_SOURCES, MAX_INDEX_ENTRIES, Bookmark, bookmark_name_ok, LINK_COLOR, MAX_BOOKMARKS, MAX_LIST_START, NoteOptions, TocOptions, CaptionKind, builtin_table_styles, CellPad, TableLook, VAlign, Border, ParaBorders, DropCap, ListDef, ListLevel, LineNumbering, LineSpacing, ParaFormat, Settings, TabStop, TabAlign, Leader, MAX_TABS, LIST_INDENT, Caps, VertAlign, MAX_SPACING, SCALE_RANGE, EFFECTS, Float, HAlign, Rel, Wrap, Section, SectionStart, MAX_COLUMNS, Field, Align, AttrId, Block, CellRef, CharAttrs, CharFormat, Comment, CommentId, ImageData, NoteId, NoteKind, Para, MAX_CELLS, ListKind, ListRef, ObjectRef, ParaProps, StyleId, TextDoc, MAX_LIST_LEVEL, MAX_OBJECT_TWIPS, OBJECT_CHAR};
use officina_text::ops::{Fragment, TextOp};
use officina_text::paginate::{COLUMN_BREAK, PAGE_BREAK};
use officina_text::model::{RevId, Revision};
use officina_text::track::{Change, ChangeKind, Edit, Resolve};
use officina_text::paginate::Paginator;
use unicode_segmentation::UnicodeSegmentation;

/// A place in the text: a block and a byte offset in its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Hash)]
pub struct Pos {
    pub block: usize,
    pub at: u32,
}

impl Pos {
    pub const fn new(block: usize, at: u32) -> Pos {
        Pos { block, at }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Motion {
    Left,
    Right,
    WordLeft,
    WordRight,
    LineStart,
    LineEnd,
    Up,
    Down,
    /// About a page's height up or down.
    PageUp,
    PageDown,
    DocStart,
    DocEnd,
}

/// What a key did, for the view to act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The text changed.
    Edited,
    /// Only the caret or selection moved.
    Moved,
    /// Put this on the clipboard (for cut, the text is already gone).
    Copy(String),
    /// Ask the clipboard for text, then call [`Editor::insert`].
    Paste,
    /// Ctrl+F: the app opens its find bar.
    Find,
    /// Ctrl+D: the app opens its Font… bar.
    Font,
    /// Ctrl+K: the app opens its Hyperlink… bar.
    Hyperlink,
    /// Alt+=: the app opens its Equation… bar.
    Equation,
    Ignored,
}

/// What clicking a link, TOC entry, or cross-reference resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Follow {
    /// Jumped the caret to a heading or caption block from a TOC/list entry.
    Toc(usize),
    /// Jumped the caret to a named bookmark inside this document.
    Bookmark(String),
    /// Jumped the caret to a cross-reference target block (heading, bookmark, caption, list item, or note anchor).
    Xref(usize),
    /// Jumped the caret to a marked index entry's paragraph from a generated index entry.
    Index(usize),
    /// Jumped the caret to a bibliography entry from an inline citation.
    Bibliography(usize),
    /// Clicked an external URL (http/https/mailto/etc.).
    External(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Typing,
    Deleting,
    Other,
}

/// Time spent repaginating after an edit before handing back (the rest runs
/// in later frames).
pub const SETTLE: Duration = Duration::from_millis(4);

/// How far beside a text column a click still lands in it (half the usual
/// gap between columns, layout units).
const COL_SLOP: i64 = officina_text::LU * 18;

/// Where a position is drawn: the page, and its x, top and height in layout
/// units from the page's content box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spot {
    pub page: usize,
    pub x: i64,
    pub y: i64,
    pub h: i64,
}

/// One action as the autosave journal keeps it ([`Editor::replay`] runs it
/// again): the ops as they were applied, whether they joined the action before
/// them, and the attribute table entries interned for them.
#[derive(Debug, Clone, PartialEq)]
pub enum Logged {
    Run { label: String, ops: Vec<TextOp>, merge: bool, attrs: Vec<CharAttrs>, images: Vec<(u32, ImageData)> },
    Undo,
    Redo,
}

/// A spell checker the app supplies: the byte ranges of `text` it finds
/// misspelled.
pub trait Checker {
    fn misspelled(&self, text: &str) -> Vec<(u32, u32)>;
}

/// Which pages' header and footer to edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarginPages {
    /// Every page without its own.
    All,
    /// The first page.
    First,
    /// The even pages.
    Even,
}

pub struct Editor {
    pub doc: TextDoc,
    pub history: History<TextOp>,
    pub anchor: Pos,
    pub caret: Pos,
    /// Attributes for the next typed text, set by a formatting key with no
    /// selection (Ctrl+B, then type).
    pub typing: Option<CharAttrs>,
    /// Format Painter: the look picked up, put on the next selection made.
    pub painter: Option<CharAttrs>,
    goal_x: Option<i64>,
    pub pages: Paginator,
    pub cache: LayoutCache,
    fonts: Rc<dyn Fonts>,
    last: Kind,
    /// Bumped on every change to the text (for saving and redraws).
    pub revision: u64,
    /// Field resolution rounds since the last change.
    field_rounds: u32,
    /// Actions since [`Editor::take_log`], when journaling.
    log: Option<Vec<Logged>>,
    attrs_logged: usize,
    images_logged: usize,
    numbering: Option<(u64, Rc<Numbering>)>,
    /// Word count, kept current through edits.
    pub words: WordCounter,
    /// The spell checker, when spelling is checked.
    pub checker: Option<Rc<dyn Checker>>,
    /// Misspellings per paragraph, by the hash of its text.
    spelling: std::collections::HashMap<u64, (u64, Rc<Vec<(u32, u32)>>)>,
    /// Who tracked edits are made as, and when this session's first was.
    pub author: std::sync::Arc<str>,
    pub now: std::sync::Arc<str>,
    /// This session's revision, once a tracked edit made it.
    track_rev: Option<RevId>,
    /// Review mode: the edits are listed beside the page, the one selected is
    /// shown in place.
    pub review: bool,
    /// Continuous view: pages shown without their top and bottom margins
    /// (headers and footers) or the gaps between them, the text running
    /// on with a line where a page ends.
    pub continuous: bool,
    /// Read mode: a page at a time fitted to the view, keys turn pages,
    /// nothing edits.
    pub reading: bool,
    /// The selected edit, an index into [`Editor::edits`].
    pub review_at: usize,
    edits_cache: Option<(u64, Rc<Vec<Edit>>)>,
    /// A floating picture or shape being dragged: where, and how far so far.
    pub dragging: Option<ObjectDrag>,
}

/// Where a shape is drawn on its page (layout units, the content box)
/// and its id in the shape store.
#[derive(Debug, Clone, Copy)]
struct Placed {
    x: i64,
    y: i64,
    w: i64,
    h: i64,
    id: u32,
}

/// A floating object being dragged on page `page`: its anchor and the
/// distance moved so far (layout units).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectDrag {
    pub block: usize,
    pub at: u32,
    pub page: usize,
    pub dx: i64,
    pub dy: i64,
    pub kind: DragKind,
    /// Where the press was (layout units, the page's content box).
    pub sx: i64,
    pub sy: i64,
    /// An object in line: where it would go.
    pub drop: Option<Pos>,
}

/// What a drag on an object does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragKind {
    /// Moves a floating object.
    Move,
    /// Its bottom-right corner: it grows or shrinks.
    Size,
    /// The handle above a shape: it turns about its middle.
    Turn,
    /// An object in line with the text: it goes where it is let go.
    Inline,
    /// A shape's yellow handle `n`: it changes the shape's outline (an
    /// arrow's head, a callout's pointer).
    Adjust(u8),
}

impl Editor {
    pub fn new(doc: TextDoc, fonts: Rc<dyn Fonts>) -> Editor {
        let pages = Paginator::new(&doc);
        let mut e = Editor { doc, history: History::new(), anchor: Pos::default(), caret: Pos::default(), typing: None, painter: None, goal_x: None, pages, cache: LayoutCache::default(), fonts, last: Kind::Other, revision: 0, field_rounds: 0, log: None, attrs_logged: 0, images_logged: 0, numbering: None, words: WordCounter::default(), checker: None, spelling: std::collections::HashMap::new(), author: "Me".into(), now: "".into(), track_rev: None, review: false, continuous: false, reading: false, review_at: 0, edits_cache: None, dragging: None };
        e.words = WordCounter::new(&e.doc);
        e.paginate(SETTLE);
        e
    }

    /// Starts keeping a log of actions for a journal.
    pub fn start_log(&mut self) {
        self.log = Some(Vec::new());
        self.attrs_logged = self.doc.attrs.len();
        self.images_logged = self.doc.images.len();
    }

    /// The actions since the last call.
    pub fn take_log(&mut self) -> Vec<Logged> {
        self.log.as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// Runs a logged action again (recovering from the journal). Returns false
    /// for an undo or redo with nothing to undo or redo.
    pub fn replay(&mut self, l: Logged) -> bool {
        self.doc.take_changes();
        let ok = match l {
            Logged::Run { label, ops, merge, attrs, images } => {
                for (_, img) in images {
                    self.doc.images.add(img);
                }
                for a in attrs {
                    self.doc.attrs.intern(a);
                }
                if merge {
                    self.history.extend_last(&mut self.doc, &label, ops);
                } else {
                    self.history.run(&mut self.doc, &label, ops);
                }
                true
            }
            Logged::Undo => self.history.undo(&mut self.doc).is_some(),
            Logged::Redo => self.history.redo(&mut self.doc).is_some(),
        };
        self.attrs_logged = self.doc.attrs.len();
        self.images_logged = self.doc.images.len();
        self.changed();
        let c = self.clamp(self.caret);
        self.set_caret(c, false);
        ok
    }

    pub fn fonts_rc(&self) -> Rc<dyn Fonts> {
        self.fonts.clone()
    }

    pub fn fonts(&self) -> &dyn Fonts {
        &*self.fonts
    }

    /// Paginates for up to `budget`; returns whether pagination is done.
    /// When pages are done, fields are worked out again (§7.4); any that
    /// now show something else are laid out and paginated again, at most
    /// [`fields::MAX_ROUNDS`] rounds per change.
    pub fn paginate(&mut self, budget: Duration) -> bool {
        let t = std::time::Instant::now();
        loop {
            let left = budget.saturating_sub(t.elapsed());
            if !self.pages.run_for(&self.doc, &mut self.cache, &*self.fonts, left) {
                return false;
            }
            if self.field_rounds >= fields::MAX_ROUNDS {
                return true;
            }
            self.field_rounds += 1;
            let changed = fields::resolve(&mut self.doc, self.pages.pages());
            let (Some(&first), Some(&last)) = (changed.first(), changed.last()) else {
                self.field_rounds = fields::MAX_ROUNDS;
                return true;
            };
            self.revision += 1;
            self.pages.edit(&self.doc, &mut self.cache, &*self.fonts, officina_text::model::Edit { first, last: last + 1, delta: 0 });
            if t.elapsed() >= budget {
                return false;
            }
        }
    }

    pub fn layout(&mut self, block: usize) -> Rc<ParaLayout> {
        let p = self.doc.para(block).expect("block in range");
        let w = self.doc.block_box(block, self.pages.col_width(block)).1;
        // Round the floats pagination laid it out round, if any.
        match self.pages.wrap_of(p.id) {
            Some(bands) => self.cache.get_wrapped(&self.doc, p, w, &*self.fonts, &bands),
            None => self.cache.get(&self.doc, p, w, &*self.fonts),
        }
    }

    pub(crate) fn text(&self, block: usize) -> &str {
        self.doc.para(block).map_or("", |p| p.text.as_str())
    }
    fn len(&self, block: usize) -> u32 {
        self.text(block).len() as u32
    }
    fn blocks(&self) -> usize {
        self.doc.blocks.len()
    }

    /// The selection in document order.
    pub fn selection(&self) -> (Pos, Pos) {
        ordered_selection(self.anchor, self.caret)
    }
    pub fn has_selection(&self) -> bool {
        self.anchor != self.caret
    }

    /// Puts the caret at `p` (clamped to the document), extending the
    /// selection or not.
    pub fn set_caret(&mut self, p: Pos, extend: bool) {
        let p = self.clamp(p);
        self.caret = p;
        if !extend {
            self.anchor = p;
        }
        self.goal_x = None;
        self.typing = None;
        self.last = Kind::Other;
    }

    fn clamp(&self, p: Pos) -> Pos {
        let b = p.block.min(self.blocks().saturating_sub(1));
        clamp_pos_in_doc(p, self.blocks(), self.text(b))
    }

    pub fn select_all(&mut self) {
        self.anchor = Pos::default();
        let last = self.blocks().saturating_sub(1);
        self.caret = Pos::new(last, self.len(last));
        self.last = Kind::Other;
    }

    /// Selects the word at `p`.
    pub fn select_word(&mut self, p: Pos) {
        let p = self.clamp(p);
        let t = self.text(p.block);
        let mut s = 0usize;
        let mut e = t.len();
        for (i, w) in t.split_word_bound_indices() {
            if i <= p.at as usize && (p.at as usize) < i + w.len() {
                s = i;
                e = i + w.len();
                break;
            }
        }
        self.anchor = Pos::new(p.block, s as u32);
        self.caret = Pos::new(p.block, e as u32);
        self.goal_x = None;
    }

    /// The selected text, paragraphs separated by newlines.
    pub fn selected_text(&self) -> String {
        let (a, b) = self.selection();
        let mut out = String::new();
        for k in a.block..=b.block {
            let t = self.text(k);
            let s = if k == a.block { a.at as usize } else { 0 };
            let e = if k == b.block { b.at as usize } else { t.len() };
            out.push_str(&t[s..e]);
            if k != b.block {
                out.push('\n');
            }
        }
        out
    }

    // ---- changes ----

    /// Applies `ops` as one action (or as part of the last, when typing or
    /// deleting continues), then repaginates what they changed.
    fn apply(&mut self, label: &str, ops: Vec<TextOp>, kind: Kind) {
        if ops.is_empty() {
            return;
        }
        self.doc.take_changes();
        let merge = kind != Kind::Other && kind == self.last;
        if let Some(log) = &mut self.log {
            let attrs = (self.attrs_logged..self.doc.attrs.len()).map(|i| self.doc.attrs.get(i as AttrId).clone()).collect();
            self.attrs_logged = self.doc.attrs.len();
            let images = (self.images_logged..self.doc.images.len()).filter_map(|i| self.doc.images.get(i as u32).map(|d| (i as u32, (**d).clone()))).collect();
            self.images_logged = self.doc.images.len();
            log.push(Logged::Run { label: label.to_string(), ops: ops.clone(), merge, attrs, images });
        }
        if merge {
            self.history.extend_last(&mut self.doc, label, ops);
        } else {
            self.history.run(&mut self.doc, label, ops);
        }
        self.last = kind;
        self.changed();
    }

    fn changed(&mut self) {
        self.revision += 1;
        if let Some(e) = self.doc.take_changes() {
            self.words.edit(&self.doc, e);
            self.field_rounds = 0;
            if !self.pages.fits(&self.doc) {
                // New page geometry: every line may break differently.
                self.pages.reset(&self.doc);
            } else {
                self.pages.edit(&self.doc, &mut self.cache, &*self.fonts, e);
            }
            self.paginate(SETTLE);
        }
        self.cache.prune(&self.doc);
    }

    /// Ops that delete the selection, and where the caret ends up.
    /// A selection across table cells clears each cell's part but never joins
    /// cells (or a cell and the text around the table).
    fn delete_selection_ops(&mut self) -> (Vec<TextOp>, Pos) {
        let (ops, p, _) = self.delete_selection_ops_tracked();
        (ops, p)
    }

    /// This session's revision while edits are tracked, with the ops that put
    /// it in the store the first time.
    fn track(&mut self) -> Option<(RevId, Vec<TextOp>)> {
        if !self.doc.tracking {
            return None;
        }
        if let Some(r) = self.track_rev.filter(|&r| self.doc.revisions.get(r).is_some_and(|v| v.author == self.author)) {
            return Some((r, Vec::new()));
        }
        let set = self.doc.revisions.iter().map(|(_, v)| v.set + 1).max().unwrap_or(0);
        let (id, ops) = self.doc.add_revision_ops(Revision { author: self.author.clone(), date: self.now.clone(), set, name: "".into() });
        self.track_rev = Some(id);
        Some((id, ops))
    }

    /// [`Editor::delete_selection_ops`], and whether a tombstone was left
    /// where the caret goes (tracked).
    fn delete_selection_ops_tracked(&mut self) -> (Vec<TextOp>, Pos, bool) {
        let (a, b) = self.selection();
        if a != b {
            if let Some((rev, mut ops)) = self.track() {
                let mut segs: Vec<(usize, usize)> = vec![(a.block, a.block)];
                for k in a.block + 1..=b.block {
                    if self.doc.same_cell(k - 1, k) {
                        segs.last_mut().expect("one").1 = k;
                    } else {
                        segs.push((k, k));
                    }
                }
                let mut id = self.doc.deletions.next_id();
                let mut at = a;
                let mut tomb = false;
                for &(s0, s1) in segs.iter().rev() {
                    let from = if s0 == a.block { a.at } else { 0 };
                    let to = if s1 == b.block { b.at } else { self.len(s1) };
                    if (s0, from) != (s1, to) {
                        let (o, t) = self.doc.tracked_delete_ops(s0, from, s1, to, rev, id);
                        if t.is_some() {
                            id += 1;
                        }
                        if s0 == a.block {
                            if let Some((tb, tat)) = t {
                                at = Pos::new(tb, tat);
                                tomb = true;
                            }
                        }
                        ops.extend(o);
                    }
                }
                return (ops, at, tomb);
            }
        }
        let (a, b) = self.selection();
        let mut segs: Vec<(usize, usize)> = vec![(a.block, a.block)];
        for k in a.block + 1..=b.block {
            if self.doc.same_cell(k - 1, k) {
                segs.last_mut().expect("one").1 = k;
            } else {
                segs.push((k, k));
            }
        }
        let mut ops = Vec::new();
        // Last first, so a join in one leaves the blocks before it in place.
        for &(s0, s1) in segs.iter().rev() {
            let from = if s0 == a.block { a.at } else { 0 };
            let to = if s1 == b.block { b.at } else { self.len(s1) };
            if (s0, from) != (s1, to) {
                ops.extend(self.doc.delete_ops(s0, from, s1, to));
            }
        }
        (ops, a, false)
    }

    /// The attributes typed text gets at `p`: those before it, with any
    /// pending formatting over them.
    /// Text typed next to a picture takes its formatting, not the picture.
    fn typing_attr(&mut self, p: Pos) -> Option<AttrId> {
        let para = self.doc.para(p.block)?;
        // Tombstones (tracked deletions) before the caret don't format typing.
        let mut k = p.at;
        while k >= 3 && para.text[..k as usize].ends_with(OBJECT_CHAR) && { let x = self.doc.attrs.get(para.attr_at(k - 3)); x.deleted.is_some() || x.conflict.is_some() || x.index_entry.is_some() } {
            k -= 3;
        }
        let before = para.attr_at(k.saturating_sub(1));
        let mut base = self.doc.attrs.get(before).clone();
        let mut pic = base.object.take().is_some() | base.note.take().is_some() | base.field.take().is_some() | base.sequence.take().is_some() | base.index_entry.take().is_some() | base.equation.take().is_some() | base.deleted.take().is_some() | base.conflict.take().is_some() | (k != p.at);
        // Tracking marks are the typing's own, never inherited.
        pic |= base.rev.take().is_some() | base.fmt.take().is_some();
        // Typing inside commented text stays in the comment; at its end it doesn't.
        let after = para.attr_at(p.at);
        let after_comments = (p.at < para.text.len() as u32).then(|| self.doc.attrs.get(after).comments.clone()).flatten();
        let comment_change = base.comments != after_comments && base.comments.is_some();
        if comment_change {
            base.comments = base.comments.as_ref().and_then(|c| {
                let v: Vec<CommentId> = c.iter().copied().filter(|x| after_comments.as_ref().is_some_and(|a| a.contains(x))).collect();
                (!v.is_empty()).then(|| v.into())
            });
        }
        // Typing inside a link stays in the link; at its end it doesn't.
        let after_link = (p.at < para.text.len() as u32).then(|| self.doc.attrs.get(after).link.clone()).flatten();
        let link_end = base.link.is_some() && base.link != after_link;
        if link_end {
            base.link = None;
            if base.color == Some(LINK_COLOR) {
                base.color = None;
            }
            if base.underline == Some(true) {
                base.underline = None;
            }
        }
        let t = match self.typing.clone() {
            Some(t) => t,
            None if pic || comment_change || link_end => CharAttrs::default(),
            None => return None,
        };
        let mut a = t.over(&base);
        a.object = None;
        a.note = None;
        a.index_entry = None;
        a.equation = None;
        a.deleted = None;
        a.conflict = None;
        a.rev = None;
        a.fmt = None;
        Some(self.doc.attrs.intern(a))
    }

    /// What text typed at `p` is formatted as, tracked: the typing attributes
    /// (or those before `p`) with this session's revision.
    fn tracked_attr(&mut self, p: Pos, rev: RevId) -> AttrId {
        let a = self.typing_attr(p).unwrap_or_else(|| self.doc.para(p.block).map_or(0, |q| q.attr_at(p.at.saturating_sub(1))));
        self.doc.with_rev(a, rev)
    }

    /// Puts a comment on the selection (or the word at the caret); its id.
    pub fn add_comment(&mut self, text: &str, author: &str, initials: &str, date: &str) -> Option<CommentId> {
        if !self.has_selection() {
            self.select_word(self.caret);
        }
        let (a, b) = self.selection();
        if a == b {
            return None;
        }
        let c = Comment { author: author.into(), initials: initials.into(), date: date.into(), text: text.to_string(), parent: None, done: false };
        let id = self.doc.comments.next_id();
        let ops = self.doc.add_comment_ops(a.block, a.at, b.block, b.at, c);
        if ops.is_empty() {
            return None;
        }
        self.apply("Comment", ops, Kind::Other);
        Some(id)
    }

    /// The comment at the caret: the innermost one over the character after it
    /// (or before it), as the first comment of its thread.
    pub fn comment_at_caret(&self) -> Option<CommentId> {
        let p = self.doc.para(self.caret.block)?;
        let at = self.caret.at;
        let pick = |b: u32| -> Option<CommentId> { self.doc.attrs.get(p.attr_at(b)).comments.as_ref().and_then(|c| c.iter().rev().copied().find(|&id| self.doc.comments.get(id).is_some())) };
        let id = if (at as usize) < p.text.len() { pick(at) } else { None }.or_else(|| if at > 0 { pick(at - 1) } else { None })?;
        Some(self.thread_root(id))
    }

    /// The first comment of the thread `id` is in.
    pub fn thread_root(&self, mut id: CommentId) -> CommentId {
        for _ in 0..64 {
            match self.doc.comments.get(id).and_then(|c| c.parent) {
                Some(p) if self.doc.comments.get(p).is_some() => id = p,
                _ => break,
            }
        }
        id
    }

    /// Comment `root` and its replies, in order.
    pub fn thread(&self, root: CommentId) -> Vec<CommentId> {
        let mut out = vec![root];
        let mut k = 0;
        while k < out.len() && out.len() < 4096 {
            for r in self.doc.comments.replies(out[k]) {
                if !out.contains(&r) {
                    out.push(r);
                }
            }
            k += 1;
        }
        out
    }

    /// Answers comment `to`; the reply's id.
    pub fn reply_comment(&mut self, to: CommentId, text: &str, author: &str, initials: &str, date: &str) -> Option<CommentId> {
        self.doc.comments.get(to)?;
        let id = self.doc.comments.next_id();
        let c = Comment { author: author.into(), initials: initials.into(), date: date.into(), text: text.to_string(), parent: Some(to), done: false };
        self.apply("Reply", vec![TextOp::SetComment { id, comment: Some(c) }], Kind::Other);
        Some(id)
    }

    /// Changes comment `id`'s text, or marks it resolved or open again.
    pub fn edit_comment(&mut self, id: CommentId, text: Option<&str>, done: Option<bool>) -> bool {
        let Some(mut c) = self.doc.comments.get(id).map(|c| (**c).clone()) else { return false };
        let before = c.clone();
        if let Some(t) = text {
            c.text = t.to_string();
        }
        if let Some(d) = done {
            c.done = d;
        }
        if c == before {
            return false;
        }
        let label = if done.is_some() { "Resolve Comment" } else { "Edit Comment" };
        self.apply(label, vec![TextOp::SetComment { id, comment: Some(c) }], Kind::Other);
        true
    }

    /// Takes out comment `id` and its replies (its text stays).
    pub fn delete_comment(&mut self, id: CommentId) -> bool {
        let ops = self.doc.delete_comment_ops(id);
        if ops.is_empty() {
            return false;
        }
        self.apply("Delete Comment", ops, Kind::Other);
        true
    }

    // ---- tracked changes ----

    /// Turns tracking on or off (an undoable change to the document).
    pub fn set_tracking(&mut self, on: bool) {
        if self.doc.tracking != on {
            self.apply(if on { "Track Changes" } else { "Stop Tracking" }, vec![TextOp::SetTracking { on }], Kind::Other);
        }
    }

    /// Accepts or rejects every change whose revision `pick` takes.
    pub fn resolve(&mut self, how: Resolve, pick: impl Fn(RevId) -> bool) -> bool {
        let ops = self.doc.resolve_ops(how, pick);
        if ops.is_empty() {
            return false;
        }
        self.apply(if how == Resolve::Accept { "Accept Changes" } else { "Reject Changes" }, ops, Kind::Other);
        self.clamp_caret();
        true
    }

    /// The change at the caret (or just before it).
    pub fn change_at_caret(&self) -> Option<Change> {
        let c = self.caret;
        self.doc.changes().into_iter().find(|ch| {
            let hit = |p: (usize, u32)| (ch.from.0, ch.from.1) <= p && p <= (ch.to.0, ch.to.1);
            hit((c.block, c.at)) || (ch.kind == ChangeKind::InsertBreak && ch.from.0 == c.block && c.at == 0)
        })
    }

    /// Accepts or rejects one change: its whole revision's text in that place
    /// (the run of it the caret is in).
    pub fn resolve_change(&mut self, how: Resolve, ch: &Change) -> bool {
        let rev = ch.rev;
        let ops = self.doc.resolve_range_ops(how, |r| r == rev, ch.from, ch.to);
        if ops.is_empty() {
            return false;
        }
        self.apply(if how == Resolve::Accept { "Accept Change" } else { "Reject Change" }, ops, Kind::Other);
        self.clamp_caret();
        true
    }

    /// Compares `original` with this document: the text stays, and what
    /// differs becomes tracked changes as `author` (one undoable step), shown
    /// in review from the first. The number of edits; none when the document
    /// has tracked changes of its own.
    pub fn compare_with(&mut self, original: &officina_text::model::TextDoc) -> Option<usize> {
        let now = if self.now.is_empty() { "".to_string() } else { self.now.to_string() };
        let author = self.author.clone();
        let ops = self.doc.compare_ops(original, &author, &now)?;
        self.apply("Compare", ops, Kind::Other);
        self.clamp_caret();
        let n = self.edits().len();
        self.review = n > 0;
        self.review_select(0);
        Some(n)
    }

    /// Merges `other`, another reviewed copy of this document's original
    /// (one undoable step): its changes come in under their own authors,
    /// places both changed differently become conflicts, and review opens on
    /// the first conflict, or the first edit. `name` stands for the other's
    /// author when its edits weren't tracked.
    pub fn merge_with(&mut self, other: &officina_text::model::TextDoc, name: &str) -> Result<officina_text::merge::Merge, officina_text::merge::MergeError> {
        let now = self.now.to_string();
        let mut mg = self.doc.merge_ops(other, name, &now)?;
        let ops = std::mem::take(&mut mg.ops);
        if !ops.is_empty() {
            self.apply("Merge", ops, Kind::Other);
            self.clamp_caret();
        }
        let e = self.edits();
        let first = e.iter().position(|e| matches!(e.kind, officina_text::track::EditKind::Conflict(_))).unwrap_or(0);
        self.review = !e.is_empty();
        self.review_select(first);
        Ok(mg)
    }

    /// Settles the selected conflict; the next edit is selected.
    pub fn review_take(&mut self, how: officina_text::merge::Take) -> bool {
        let Some(e) = self.review_edit() else { return false };
        let officina_text::track::EditKind::Conflict(id) = e.kind else { return false };
        let ops = self.doc.take_ops(id, how);
        if ops.is_empty() {
            return false;
        }
        let at = self.review_at;
        self.apply("Settle Conflict", ops, Kind::Other);
        self.clamp_caret();
        self.review_select(at);
        true
    }

    /// The document's edits (cached until the next change).
    pub fn edits(&mut self) -> Rc<Vec<Edit>> {
        if let Some((r, e)) = &self.edits_cache {
            if *r == self.revision {
                return e.clone();
            }
        }
        let e = Rc::new(self.doc.edits());
        self.edits_cache = Some((self.revision, e.clone()));
        e
    }

    /// The selected edit in review, if there are any.
    pub fn review_edit(&mut self) -> Option<Edit> {
        let e = self.edits();
        let idx = clamp_review_index(self.review_at, e.len())?;
        self.review_at = idx;
        Some(e[idx].clone())
    }

    /// Selects edit `i` and puts the caret at its start.
    pub fn review_select(&mut self, i: usize) {
        let e = self.edits();
        let Some(idx) = clamp_review_index(i, e.len()) else { return };
        self.review_at = idx;
        let (b, at) = e[idx].ranges[0].0;
        self.set_caret(Pos::new(b, at), false);
    }

    /// Accepts or rejects the selected edit; the next one is selected.
    pub fn review_resolve(&mut self, how: Resolve) -> bool {
        let Some(e) = self.review_edit() else { return false };
        let ops = self.doc.resolve_edit_ops(how, &e);
        if ops.is_empty() {
            return false;
        }
        let at = self.review_at;
        self.apply(if how == Resolve::Accept { "Accept Change" } else { "Reject Change" }, ops, Kind::Other);
        self.clamp_caret();
        self.review_select(at);
        true
    }

    /// Moves the caret to the next (or previous) change; whether there was one.
    pub fn next_change(&mut self, forward: bool) -> bool {
        let c = (self.caret.block, self.caret.at);
        let chs = self.doc.changes();
        let pick = if forward { chs.iter().find(|ch| ch.from > c) } else { chs.iter().rev().find(|ch| ch.from < c) };
        match pick {
            Some(ch) => {
                let (f, t) = (Pos::new(ch.from.0, ch.from.1), Pos::new(ch.to.0, ch.to.1));
                self.set_caret(f, false);
                self.set_caret(t, true);
                true
            }
            None => false,
        }
    }

    fn clamp_caret(&mut self) {
        let n = self.blocks();
        let fix = |p: Pos, e: &Self| -> Pos {
            let b = p.block.min(n.saturating_sub(1));
            let t = e.text(b);
            let mut at = (p.at as usize).min(t.len());
            while !t.is_char_boundary(at) {
                at -= 1;
            }
            Pos::new(b, at as u32)
        };
        self.caret = fix(self.caret, self);
        self.anchor = fix(self.anchor, self);
    }

    /// Puts a new footnote or endnote at the caret (over the selection) with
    /// `text` (a paragraph a line); the caret goes after its anchor.
    pub fn insert_note(&mut self, kind: NoteKind, text: &str) -> Option<NoteId> {
        let (mut ops, start) = self.delete_selection_ops();
        let base = self.typing_attr(start).unwrap_or_else(|| self.doc.para(start.block).map_or(0, |p| p.attr_at(start.at.saturating_sub(1))));
        let base = self.doc.plain_attr(base);
        let id = self.doc.notes.len() as NoteId;
        // The selection's deletion runs first; the anchor goes where it began.
        let note_ops = self.doc.insert_note_ops(start.block, 0, kind, text, base);
        if note_ops.len() != 2 {
            return None;
        }
        let mut it = note_ops.into_iter();
        ops.insert(0, it.next().expect("the note"));
        if let Some(TextOp::Splice { ins, .. }) = it.next() {
            ops.push(TextOp::Splice { block: start.block as u32, at: start.at, del: 0, ins });
        }
        self.apply(if kind == NoteKind::Foot { "Insert Footnote" } else { "Insert Endnote" }, ops, Kind::Other);
        let p = Pos::new(start.block, start.at + OBJECT_CHAR.len_utf8() as u32);
        self.caret = p;
        self.anchor = p;
        self.goal_x = None;
        Some(id)
    }

    /// Returns the equation at or immediately before the caret (or selected as a single character).
    pub fn equation_at_caret(&self) -> Option<(Pos, std::sync::Arc<officina_text::math::Equation>)> {
        let obj_len = OBJECT_CHAR.len_utf8() as u32;
        let (a, b) = self.selection();
        let candidates: Vec<Pos> = if a.block == b.block && b.at == a.at + obj_len {
            vec![a]
        } else {
            let mut v = vec![self.caret];
            if let Some(prev) = self.caret.at.checked_sub(obj_len) {
                v.push(Pos::new(self.caret.block, prev));
            }
            v
        };
        for pos in candidates {
            let Some(p) = self.doc.para(pos.block) else { continue };
            if p.text.get(pos.at as usize..).is_some_and(|s| s.starts_with(OBJECT_CHAR)) {
                let attrs = self.doc.attrs.get(p.attr_at(pos.at));
                if attrs.deleted.is_none() {
                    if let Some(eq) = &attrs.equation {
                        return Some((pos, eq.clone()));
                    }
                }
            }
        }
        None
    }

    /// Hit-tests rendered equations on `page` at content-box coordinates `(x, y)` (layout units).
    pub fn equation_at_point(&mut self, page: usize, x: i64, y: i64) -> Option<(Pos, std::sync::Arc<officina_text::math::Equation>)> {
        let pg = self.pages.pages().get(page)?.clone();
        let pad = officina_text::twips(officina_text::model::CELL_PAD as i64);
        let mut hit_line = None;
        'outer: for s in &pg.slices {
            if self.doc.cell(s.block).is_some() && (x < s.x - pad || x >= s.x + s.w + pad) {
                continue;
            }
            if self.doc.cell(s.block).is_none()
                && (x < s.x - COL_SLOP || x >= s.x + s.w + COL_SLOP)
                && pg.slices.iter().any(|t| t.x != s.x && self.doc.cell(t.block).is_none() && x >= t.x - COL_SLOP && x < t.x + t.w + COL_SLOP)
            {
                continue;
            }
            let l = self.layout(s.block);
            let mut yy = s.y;
            for li in s.lines.clone() {
                let h = l.lines[li].height;
                if y >= yy && y < yy + h {
                    hit_line = Some((s.block, li, s.x));
                    break 'outer;
                }
                yy += h;
            }
        }
        let (block, li, sx) = hit_line?;
        let l = self.layout(block);
        let line = l.lines.get(li)?;
        let p = self.doc.para(block)?;
        let bytes = p.text.as_bytes();
        let gl = &l.glyphs[line.glyphs.clone()];
        let lx = x - sx;
        let mut gx = line.x;
        let mut i = 0;
        while i < gl.len() {
            let c = gl[i].cluster;
            let mut w = 0;
            while i < gl.len() && gl[i].cluster == c {
                w += gl[i].adv;
                i += 1;
            }
            if line.space_extra != 0 && bytes.get(c as usize) == Some(&b' ') {
                w += line.space_extra;
            }
            if lx >= gx && lx < gx + w {
                if p.text.get(c as usize..).is_some_and(|s| s.starts_with(OBJECT_CHAR)) {
                    let attrs = self.doc.attrs.get(p.attr_at(c));
                    if attrs.deleted.is_none() {
                        if let Some(eq) = &attrs.equation {
                            return Some((Pos::new(block, c), eq.clone()));
                        }
                    }
                }
                return None;
            }
            gx += w;
        }
        None
    }

    /// Bounding box `(page, x, y, w, h)` in page content coordinates of the equation at `(block, at)`.
    pub fn equation_box(&mut self, block: usize, at: u32) -> Option<(usize, i64, i64, i64, i64)> {
        let p = self.doc.para(block)?;
        if !p.text.get(at as usize..).is_some_and(|s| s.starts_with(OBJECT_CHAR)) {
            return None;
        }
        let attrs = self.doc.attrs.get(p.attr_at(at));
        if attrs.equation.is_none() || attrs.deleted.is_some() {
            return None;
        }
        let s = self.spot(Pos::new(block, at));
        let l = self.layout(block);
        let g = l.glyphs.iter().find(|g| g.cluster == at && g.face == officina_text::layout::OBJECT_FACE)?;
        let eq_b = l.equations.get(g.id as usize)?;
        let li = l.line_of(at);
        let line = l.lines.get(li)?;
        let natural = line.ascent + line.descent;
        let baseline = s.y + line.skip + line.ascent + (line.height - line.skip - natural).max(0) / 2;
        Some((s.page, s.x, baseline - eq_b.ascent, eq_b.width, eq_b.ascent + eq_b.descent))
    }

    /// Inserts an equation parsed from `linear` form at the caret (replacing any selection).
    /// When `display` is true and the caret paragraph is non-empty, inserts a centered
    /// display paragraph after the caret's paragraph.
    pub fn insert_equation(&mut self, linear: &str, display: bool) -> Result<Pos, officina_text::math::EqParseError> {
        let eq = std::sync::Arc::new(officina_text::math::Equation::parse_linear_with(linear, display)?);
        let (mut ops, start) = self.delete_selection_ops();
        let base = self.typing_attr(start).unwrap_or_else(|| self.doc.para(start.block).map_or(0, |p| p.attr_at(start.at.saturating_sub(1))));
        let plain = self.doc.plain_attr(base);
        let mut attrs = self.doc.attrs.get(plain).clone();
        attrs.equation = Some(eq);
        let eq_attr = self.doc.attrs.intern(attrs);
        let obj_len = OBJECT_CHAR.len_utf8() as u32;
        let cur_empty = self.doc.para(start.block).is_some_and(|p| p.text.is_empty());

        let (eq_pos, after_pos) = if display && !cur_empty {
            let insert_at = start.block + 1;
            let mut np = Para::new(self.doc.new_id(), &OBJECT_CHAR.to_string(), 0);
            np.runs = vec![(0, eq_attr)];
            np.props.align = Some(Align::Center);
            ops.push(TextOp::Insert { at: insert_at as u32, blocks: vec![Block::Para(np)] });
            (Pos::new(insert_at, 0), Pos::new(insert_at, obj_len))
        } else {
            if display {
                if let Some(p) = self.doc.para(start.block) {
                    if p.props.align.is_none() {
                        let mut props = p.props.clone();
                        props.align = Some(Align::Center);
                        ops.push(TextOp::SetPara { block: start.block as u32, style: p.style, props });
                    }
                }
            }
            ops.push(TextOp::Splice {
                block: start.block as u32,
                at: start.at,
                del: 0,
                ins: Fragment { text: OBJECT_CHAR.to_string(), runs: vec![(0, eq_attr)] },
            });
            (start, Pos::new(start.block, start.at + obj_len))
        };
        self.apply("Insert Equation", ops, Kind::Other);
        self.caret = after_pos;
        self.anchor = after_pos;
        self.goal_x = None;
        Ok(eq_pos)
    }

    /// Replaces the equation at `pos` with `linear` (and optional `display` mode) in one undo step.
    pub fn update_equation(&mut self, pos: Pos, linear: &str, display: Option<bool>) -> Result<bool, officina_text::math::EqParseError> {
        let Some(p) = self.doc.para(pos.block) else { return Ok(false) };
        if !p.text.get(pos.at as usize..).is_some_and(|s| s.starts_with(OBJECT_CHAR)) {
            return Ok(false);
        }
        let sole_eq = p.text == OBJECT_CHAR.to_string();
        let (p_style, mut p_props) = (p.style, p.props.clone());
        let old_attr = p.attr_at(pos.at);
        let mut attrs = self.doc.attrs.get(old_attr).clone();
        let Some(old_eq) = attrs.equation.take() else {
            return Ok(false);
        };
        let disp = display.unwrap_or(old_eq.display);
        let eq = std::sync::Arc::new(officina_text::math::Equation::parse_linear_with(linear, disp)?);
        attrs.equation = Some(eq);
        let new_attr = self.doc.attrs.intern(attrs);
        let obj_len = OBJECT_CHAR.len_utf8() as u32;
        let mut ops = vec![TextOp::Restyle {
            block: pos.block as u32,
            start: pos.at,
            end: pos.at + obj_len,
            runs: vec![(pos.at, new_attr)],
        }];
        if sole_eq {
            if disp && p_props.align.is_none() {
                p_props.align = Some(Align::Center);
                ops.push(TextOp::SetPara { block: pos.block as u32, style: p_style, props: p_props });
            } else if !disp && old_eq.display && p_props.align == Some(Align::Center) {
                p_props.align = None;
                ops.push(TextOp::SetPara { block: pos.block as u32, style: p_style, props: p_props });
            }
        }
        self.apply("Edit Equation", ops, Kind::Other);
        let after = Pos::new(pos.block, pos.at + obj_len);
        self.caret = after;
        self.anchor = after;
        self.goal_x = None;
        Ok(true)
    }

    /// The document's table-of-contents options (depth, style, leader, page numbers).
    pub fn toc_options(&self) -> TocOptions {
        self.doc.settings.toc
    }

    /// Inserts a table of contents using the document's TOC options before the
    /// caret's paragraph, or brings the document's one up to date. False when
    /// there is nothing to do (no headings, or it is current: page numbers are
    /// fields and keep themselves current).
    pub fn insert_toc(&mut self) -> bool {
        self.insert_toc_with(self.doc.settings.toc)
    }

    /// Inserts or updates the table of contents with explicit `opts` (depth,
    /// style, leader, page numbers), saving `opts` in `doc.settings.toc` in
    /// the same undo step.
    pub fn insert_toc_with(&mut self, mut opts: TocOptions) -> bool {
        opts.max_level = opts.max_level.clamp(1, 9);
        let at = self.caret.block;
        let had = fields::toc_range(&self.doc, None);
        let toc_ops = fields::toc_ops_with(&mut self.doc, at, opts);
        let settings_changed = self.doc.settings.toc != opts;
        if toc_ops.is_empty() && !settings_changed {
            return false;
        }
        if had.is_none() && toc_ops.is_empty() {
            // No headings to insert yet; still record the chosen TOC options if changed.
            let mut s = self.doc.settings.clone();
            s.toc = opts;
            self.apply("Table of Contents Options", vec![TextOp::SetSettings { settings: s }], Kind::Other);
            return true;
        }
        let mut ops = Vec::with_capacity(toc_ops.len() + 1);
        if settings_changed {
            let mut s = self.doc.settings.clone();
            s.toc = opts;
            ops.push(TextOp::SetSettings { settings: s });
        }
        ops.extend(toc_ops);
        let label = if had.is_some() { "Update Table of Contents" } else { "Insert Table of Contents" };
        self.apply(label, ops, Kind::Other);
        let end = fields::toc_range(&self.doc, None).map_or(0, |r| r.1);
        match had {
            Some((_, old_end)) if self.caret.block >= old_end && self.anchor.block >= old_end => {
                let d = end as isize - old_end as isize;
                self.caret.block = (self.caret.block as isize + d) as usize;
                self.anchor.block = (self.anchor.block as isize + d) as usize;
            }
            _ => {
                let p = Pos::new(end.min(self.blocks().saturating_sub(1)), 0);
                self.caret = p;
                self.anchor = p;
            }
        }
        self.clamp_caret();
        self.goal_x = None;
        true
    }

    /// Updates `doc.settings.toc` to `opts` and, if a table of contents already
    /// exists, regenerates it in the same undo step.
    pub fn set_toc_options(&mut self, mut opts: TocOptions) -> bool {
        opts.max_level = opts.max_level.clamp(1, 9);
        if fields::toc_range(&self.doc, None).is_some() {
            return self.insert_toc_with(opts);
        }
        if self.doc.settings.toc == opts {
            return false;
        }
        let mut s = self.doc.settings.clone();
        s.toc = opts;
        self.apply("Table of Contents Options", vec![TextOp::SetSettings { settings: s }], Kind::Other);
        true
    }

    /// Target block index if `block` is a TOC or caption-list entry.
    pub fn toc_target_at(&self, block: usize) -> Option<usize> {
        let p = self.doc.para(block)?;
        let id = self.doc.toc_target(p)?;
        self.doc.index_of(id)
    }

    /// Jumps the caret to the heading/caption targeted by TOC entry `block`.
    pub fn follow_toc_at(&mut self, block: usize) -> bool {
        let Some(target) = self.toc_target_at(block) else { return false };
        self.set_caret(Pos::new(target, 0), false);
        true
    }

    // ---- bookmarks & hyperlinks ----

    /// All live bookmarks in alphabetical order: `(name, block_index, byte_offset)`.
    pub fn bookmarks(&self) -> Vec<(String, usize, u32)> {
        self.doc.live_bookmarks().into_iter().map(|(n, b, o)| (n.to_string(), b, o)).collect()
    }

    /// Inserts or updates bookmark `name` at the caret position (one undo step).
    pub fn insert_bookmark(&mut self, name: &str) -> bool {
        let name = name.trim();
        if !bookmark_name_ok(name) {
            return false;
        }
        if !self.doc.bookmarks.contains_key(name) && self.doc.bookmarks.len() >= MAX_BOOKMARKS {
            return false;
        }
        let Some(p) = self.doc.para(self.caret.block) else { return false };
        let bm = Bookmark { block: p.id, offset: self.caret.at.min(p.text.len() as u32) };
        if self.doc.bookmarks.get(name) == Some(&bm) {
            return false;
        }
        self.apply("Insert Bookmark", vec![TextOp::SetBookmark { name: std::sync::Arc::from(name), bookmark: Some(bm) }], Kind::Other);
        true
    }

    /// Deletes named bookmark `name` (one undo step).
    pub fn delete_bookmark(&mut self, name: &str) -> bool {
        let name = name.trim();
        if !self.doc.bookmarks.contains_key(name) {
            return false;
        }
        self.apply("Delete Bookmark", vec![TextOp::SetBookmark { name: std::sync::Arc::from(name), bookmark: None }], Kind::Other);
        true
    }

    /// Moves the caret to named bookmark `name`.
    pub fn goto_bookmark(&mut self, name: &str) -> bool {
        let Some((block, offset)) = self.doc.bookmark_pos(name) else { return false };
        self.set_caret(Pos::new(block, offset), false);
        true
    }

    /// Validates a hyperlink target (external URL or `#bookmark`).
    fn clean_link_url(url: &str) -> Option<String> {
        let s = url.trim();
        if s.is_empty() || s.len() > 8192 || s.chars().any(char::is_control) {
            return None;
        }
        if let Some(bm) = s.strip_prefix('#') {
            if !bookmark_name_ok(bm) {
                return None;
            }
        }
        Some(s.to_string())
    }

    /// Contiguous range and URL of the hyperlink at `pos`, if any.
    fn link_span_at(&self, pos: Pos) -> Option<(String, (Pos, Pos))> {
        let p = self.doc.para(pos.block)?;
        if p.text.is_empty() {
            return None;
        }
        let spans: Vec<(u32, u32, AttrId)> = p.spans().collect();
        let at = pos.at.min(p.text.len() as u32);
        let idx = spans
            .iter()
            .position(|&(s, e, a)| s <= at && at < e && self.doc.attrs.get(a).link.is_some())
            .or_else(|| {
                (at > 0).then(|| {
                    spans.iter().position(|&(s, e, a)| s < at && at <= e && self.doc.attrs.get(a).link.is_some())
                }).flatten()
            })?;
        let uri = self.doc.attrs.get(spans[idx].2).link.as_ref()?.clone();
        let mut lo = idx;
        while lo > 0 && self.doc.attrs.get(spans[lo - 1].2).link.as_ref() == Some(&uri) {
            lo -= 1;
        }
        let mut hi = idx;
        while hi + 1 < spans.len() && self.doc.attrs.get(spans[hi + 1].2).link.as_ref() == Some(&uri) {
            hi += 1;
        }
        Some((uri.to_string(), (Pos::new(pos.block, spans[lo].0), Pos::new(pos.block, spans[hi].1))))
    }

    /// The hyperlink at the caret or selection: `(url, display_text, (start, end))`.
    pub fn link_at_caret(&self) -> Option<(String, String, (Pos, Pos))> {
        if self.has_selection() {
            let (a, b) = self.selection();
            for k in a.block..=b.block {
                let Some(p) = self.doc.para(k) else { continue };
                let s = if k == a.block { a.at } else { 0 };
                let e = if k == b.block { b.at } else { p.text.len() as u32 };
                for (rs, re, attr) in p.spans() {
                    if re <= s || rs >= e {
                        continue;
                    }
                    if let Some(uri) = &self.doc.attrs.get(attr).link {
                        return Some((uri.to_string(), self.selected_text(), (a, b)));
                    }
                }
            }
            return None;
        }
        let (uri, (a, b)) = self.link_span_at(self.caret)?;
        let p = self.doc.para(a.block)?;
        let text = p.text[a.at as usize..b.at as usize].to_string();
        Some((uri, text, (a, b)))
    }

    /// Creates or updates a hyperlink at the selection, existing link at caret,
    /// or inserts a new link at the caret (one undo step).
    pub fn set_link(&mut self, url: &str, display_text: Option<&str>) -> bool {
        let Some(url) = Self::clean_link_url(url) else { return false };
        let clean_display = display_text.map(|t| t.chars().filter(|c| !c.is_control()).collect::<String>()).filter(|t| !t.is_empty());
        let arc_url: std::sync::Arc<str> = std::sync::Arc::from(url.as_str());

        let (range, is_edit) = if self.has_selection() {
            (Some(self.selection()), self.link_at_caret().is_some())
        } else if let Some((_, _, r)) = self.link_at_caret() {
            (Some(r), true)
        } else {
            (None, false)
        };
        let label = if is_edit { "Edit Hyperlink" } else { "Insert Hyperlink" };

        if let Some((a, b)) = range {
            let existing_text = if a.block == b.block {
                self.doc.para(a.block).map_or_else(String::new, |p| p.text[a.at as usize..b.at as usize].to_string())
            } else {
                self.selected_text()
            };
            if let Some(new_text) = clean_display.filter(|t| *t != existing_text) {
                let base_attr = self.doc.para(a.block).map_or(0, |p| p.attr_at(a.at));
                let plain_id = self.doc.plain_attr(base_attr);
                let mut ca = self.doc.attrs.get(plain_id).clone();
                ca.link = Some(arc_url);
                if ca.color.is_none() {
                    ca.color = Some(LINK_COLOR);
                }
                ca.underline = Some(true);
                let link_attr = self.doc.attrs.intern(ca);
                self.anchor = a;
                self.caret = b;
                let (mut ops, start) = self.delete_selection_ops();
                ops.push(TextOp::Splice { block: start.block as u32, at: start.at, del: 0, ins: Fragment { text: new_text.clone(), runs: vec![(0, link_attr)] } });
                self.apply(label, ops, Kind::Other);
                let end = Pos::new(start.block, start.at + new_text.len() as u32);
                self.caret = end;
                self.anchor = end;
                self.typing = None;
                self.goal_x = None;
                return true;
            }
            let mut ops = Vec::new();
            for k in a.block..=b.block {
                let s = if k == a.block { a.at } else { 0 };
                let e = if k == b.block { b.at } else { self.len(k) };
                if s < e {
                    let u = arc_url.clone();
                    ops.extend(self.doc.format_ops(k, s, e, move |ca| {
                        ca.link = Some(u.clone());
                        if ca.color.is_none() {
                            ca.color = Some(LINK_COLOR);
                        }
                        ca.underline = Some(true);
                    }));
                }
            }
            if ops.is_empty() {
                return false;
            }
            self.apply(label, ops, Kind::Other);
            return true;
        }

        // Insert a brand-new hyperlink at the caret.
        let text = clean_display.unwrap_or_else(|| url.clone());
        let start = self.caret;
        let base_attr = self.typing_attr(start).unwrap_or_else(|| self.doc.para(start.block).map_or(0, |p| p.attr_at(start.at.saturating_sub(1))));
        let plain_id = self.doc.plain_attr(base_attr);
        let plain = self.doc.attrs.get(plain_id).clone();
        let mut ca = plain.clone();
        ca.link = Some(arc_url);
        if ca.color.is_none() {
            ca.color = Some(LINK_COLOR);
        }
        ca.underline = Some(true);
        let link_attr = self.doc.attrs.intern(ca);
        let ops = vec![TextOp::Splice { block: start.block as u32, at: start.at, del: 0, ins: Fragment { text: text.clone(), runs: vec![(0, link_attr)] } }];
        self.apply(label, ops, Kind::Other);
        let end = Pos::new(start.block, start.at + text.len() as u32);
        self.caret = end;
        self.anchor = end;
        // Continuing to type after inserting a link stays unlinked.
        let mut after = plain;
        after.link = None;
        if after.color == Some(LINK_COLOR) {
            after.color = None;
        }
        after.underline = None;
        self.typing = Some(after);
        self.goal_x = None;
        true
    }

    /// Removes the hyperlink on the selection or the link under the caret (one undo step).
    pub fn remove_link(&mut self) -> bool {
        let Some((_, _, (a, b))) = self.link_at_caret() else { return false };
        let mut ops = Vec::new();
        for k in a.block..=b.block {
            let s = if k == a.block { a.at } else { 0 };
            let e = if k == b.block { b.at } else { self.len(k) };
            if s < e {
                ops.extend(self.doc.format_ops(k, s, e, |ca| {
                    if ca.link.is_some() {
                        ca.link = None;
                        if ca.color == Some(LINK_COLOR) {
                            ca.color = None;
                        }
                        if ca.underline == Some(true) {
                            ca.underline = None;
                        }
                    }
                }));
            }
        }
        if ops.is_empty() {
            return false;
        }
        self.apply("Remove Hyperlink", ops, Kind::Other);
        true
    }

    /// Follows hyperlink `uri`: jumps to an internal `#bookmark` or returns `Follow::External`.
    pub fn follow_link(&mut self, uri: &str) -> Option<Follow> {
        if let Some(name) = uri.strip_prefix('#') {
            if self.goto_bookmark(name) {
                return Some(Follow::Bookmark(name.to_string()));
            }
            return None;
        }
        (!uri.is_empty()).then(|| Follow::External(uri.to_string()))
    }

    /// Follows a link, TOC entry, index entry, or cross-reference/citation field at document position `pos`.
    pub fn follow_at(&mut self, pos: Pos) -> Option<Follow> {
        if let Some((uri, _)) = self.link_span_at(pos) {
            if let Some(f) = self.follow_link(&uri) {
                return Some(f);
            }
        }
        if let Some(field) = self.field_at(pos) {
            if let Some(f) = self.follow_field(field) {
                return Some(f);
            }
        }
        if self.follow_toc_at(pos.block) {
            return Some(Follow::Toc(self.caret.block));
        }
        if self.follow_index_at(pos.block) {
            return Some(Follow::Index(self.caret.block));
        }
        None
    }

    /// Returns the cross-reference field directly at or immediately before `pos`.
    pub fn field_at(&self, pos: Pos) -> Option<Field> {
        let p = self.doc.para(pos.block)?;
        let at = (pos.at as usize).min(p.text.len());
        let after = p.text[at..].starts_with(OBJECT_CHAR).then_some(at);
        let before = p.text[..at].char_indices().next_back().filter(|&(_, c)| c == OBJECT_CHAR).map(|(i, _)| i);
        [after, before]
            .into_iter()
            .flatten()
            .find_map(|i| self.doc.attrs.get(p.attr_at(i as u32)).field)
    }

    /// Hit-tests rendered cross-reference fields on `page` at content-box
    /// coordinates `(x, y)` (layout units). Only matches clicks directly on a
    /// field's glyphs (not trailing whitespace on the same line).
    pub fn field_at_point(&mut self, page: usize, x: i64, y: i64) -> Option<Field> {
        let pg = self.pages.pages().get(page)?.clone();
        let pad = officina_text::twips(officina_text::model::CELL_PAD as i64);
        let mut hit_line = None;
        'outer: for s in &pg.slices {
            if self.doc.cell(s.block).is_some() && (x < s.x - pad || x >= s.x + s.w + pad) {
                continue;
            }
            if self.doc.cell(s.block).is_none()
                && (x < s.x - COL_SLOP || x >= s.x + s.w + COL_SLOP)
                && pg.slices.iter().any(|t| t.x != s.x && self.doc.cell(t.block).is_none() && x >= t.x - COL_SLOP && x < t.x + t.w + COL_SLOP)
            {
                continue;
            }
            let l = self.layout(s.block);
            let mut yy = s.y;
            for li in s.lines.clone() {
                let h = l.lines[li].height;
                if y >= yy && y < yy + h {
                    hit_line = Some((s.block, li, s.x));
                    break 'outer;
                }
                yy += h;
            }
        }
        let (block, li, sx) = hit_line?;
        let l = self.layout(block);
        let line = l.lines.get(li)?;
        let p = self.doc.para(block)?;
        let bytes = p.text.as_bytes();
        let gl = &l.glyphs[line.glyphs.clone()];
        let lx = x - sx;
        let mut gx = line.x;
        let mut i = 0;
        while i < gl.len() {
            let c = gl[i].cluster;
            let mut w = 0;
            while i < gl.len() && gl[i].cluster == c {
                w += gl[i].adv;
                i += 1;
            }
            if line.space_extra != 0 && bytes.get(c as usize) == Some(&b' ') {
                w += line.space_extra;
            }
            if lx >= gx && lx < gx + w {
                if p.text.get(c as usize..).is_some_and(|s| s.starts_with(OBJECT_CHAR)) {
                    return self.doc.attrs.get(p.attr_at(c)).field;
                }
                return None;
            }
            gx += w;
        }
        None
    }

    /// Jumps the caret to the target of cross-reference or citation `field`.
    pub fn follow_field(&mut self, field: Field) -> Option<Follow> {
        match field {
            Field::PageRef(id) | Field::TextRef(id) | Field::NumRef(id) => {
                let target = Pos::new(self.doc.index_of(id)?, 0);
                self.set_caret(target, false);
                Some(Follow::Xref(target.block))
            }
            Field::NoteRef(nid) => {
                let (b, off) = self.doc.anchor_of(nid)?;
                self.set_caret(Pos::new(b, off), false);
                Some(Follow::Xref(b))
            }
            Field::Citation(sid) => {
                let b = fields::bib_entry_block(&self.doc, sid)?;
                self.set_caret(Pos::new(b, 0), false);
                Some(Follow::Bibliography(b))
            }
        }
    }

    /// Hit-tests painted `Item::Link` rectangles on `page` at content-box
    /// coordinates `(x, y)` (layout units).
    pub fn link_at_point(&mut self, page: usize, x: i64, y: i64) -> Option<String> {
        let setup = self.pages.pages().get(page)?.setup;
        let px = x + officina_text::twips(setup.margin_start as i64);
        let py = y + officina_text::twips(setup.margin_top as i64);
        let col_w = self.pages.width();
        let fonts = self.fonts_rc();
        let numbering = Numbering::build(&self.doc);
        let pages_text = self.pages.pages().len().max(1).to_string();
        let items = officina_text::paint::paint_page(&self.doc, self.pages.pages(), page, col_w, &mut self.cache, &*fonts, &numbering, &pages_text);
        items.into_iter().find_map(|item| match item {
            officina_text::paint::Item::Link { x: lx, y: ly, w, h, uri } if px >= lx && px <= lx + w && py >= ly && py <= ly + h => Some(uri),
            _ => None,
        })
    }

    /// Add a caption below the current paragraph or table and leave the
    /// caret after its separator, ready for the description.
    pub fn insert_caption(&mut self, kind: CaptionKind) {
        let table = self.table_range(self.caret.block);
        let at = if table.is_empty() { self.caret.block + 1 } else { table.end };
        let label = format!("{} ", kind.name());
        let text = format!("{label}{OBJECT_CHAR}: ");
        let mut p = Para::new(self.doc.new_id(), &text, self.doc.styles.by_name("Caption").unwrap_or(0));
        let mark = self.doc.attrs.intern(CharAttrs { sequence: Some(kind), ..Default::default() });
        let offset = label.len() as u32;
        p.runs = vec![(0, 0), (offset, mark), (offset + OBJECT_CHAR.len_utf8() as u32, 0)];
        self.apply("Insert Caption", vec![TextOp::Insert { at: at as u32, blocks: vec![Block::Para(p)] }], Kind::Other);
        self.set_caret(Pos::new(at, text.len() as u32), false);
    }

    pub fn insert_figure_list(&mut self, kind: CaptionKind) -> bool {
        self.insert_generated_list(Some(kind))
    }

    fn insert_generated_list(&mut self, figures: Option<CaptionKind>) -> bool {
        let at = figures.map_or(self.caret.block, |_| self.table_range(self.caret.block).start);
        let had = fields::index_range(&self.doc, figures.map(|_| at), figures);
        let (ops, label) = match figures {
            Some(kind) => (fields::figure_list_ops(&mut self.doc, at, kind), if had.is_some() { "Update Caption List" } else { "Insert Caption List" }),
            None => (fields::toc_ops(&mut self.doc, at, 3), if had.is_some() { "Update Table of Contents" } else { "Insert Table of Contents" }),
        };
        if ops.is_empty() {
            return false;
        }
        let first = had.map_or(at, |r| r.0);
        self.apply(label, ops, Kind::Other);
        let end = match figures {
            Some(_) => fields::index_range(&self.doc, Some(first), figures).filter(|r| r.0 == first).map_or(first, |r| r.1),
            None => fields::toc_range(&self.doc, None).map_or(0, |r| r.1),
        };
        match had {
            // An update: text past the contents keeps its place.
            Some((_, old_end)) if self.caret.block >= old_end && self.anchor.block >= old_end => {
                let d = end as isize - old_end as isize;
                self.caret.block = (self.caret.block as isize + d) as usize;
                self.anchor.block = (self.anchor.block as isize + d) as usize;
            }
            _ => {
                let p = Pos::new(end.min(self.blocks().saturating_sub(1)), 0);
                self.caret = p;
                self.anchor = p;
            }
        }
        self.clamp_caret();
        self.goal_x = None;
        true
    }

    /// The headings a cross-reference can point to: (id, level, text).
    pub fn ref_targets(&self) -> Vec<(u64, u8, String)> {
        fields::toc_entries(&self.doc, 9).into_iter().map(|e| (e.target, e.level, e.text)).collect()
    }

    /// Cross-reference targets of category `kind` (headings, bookmarks, captions,
    /// numbered list items, footnotes, or endnotes).
    pub fn xref_targets(&self, kind: fields::XrefKind) -> Vec<fields::XrefTarget> {
        fields::xref_targets(&self.doc, kind)
    }

    /// Inserts a field at the caret (replacing the selection): a reference
    /// to a block's page/text/item-number, a footnote/endnote's number, or a citation.
    pub fn insert_field(&mut self, field: Field) -> bool {
        let valid = match field {
            Field::PageRef(id) | Field::TextRef(id) | Field::NumRef(id) => self.doc.index_of(id).is_some(),
            Field::NoteRef(nid) => self.doc.anchor_of(nid).is_some(),
            Field::Citation(sid) => self.doc.sources.get(sid).is_some(),
        };
        if !valid {
            return false;
        }
        let (mut ops, start) = self.delete_selection_ops();
        let base = self.typing_attr(start).unwrap_or_else(|| self.doc.para(start.block).map_or(0, |p| p.attr_at(start.at.saturating_sub(1))));
        let base = self.doc.plain_attr(base);
        let mut a = self.doc.attrs.get(base).clone();
        a.field = Some(field);
        let fa = self.doc.attrs.intern(a);
        ops.push(TextOp::Splice { block: start.block as u32, at: start.at, del: 0, ins: Fragment { text: OBJECT_CHAR.to_string(), runs: vec![(0, fa)] } });
        let label = if matches!(field, Field::Citation(_)) { "Insert Citation" } else { "Insert Cross-reference" };
        self.apply(label, ops, Kind::Other);
        let p = Pos::new(start.block, start.at + OBJECT_CHAR.len_utf8() as u32);
        self.caret = p;
        self.anchor = p;
        self.goal_x = None;
        true
    }

    // ---------- Index Entries (XE) & Alphabetical Index ----------

    /// Places an invisible `XE` index entry mark right after the selection (or at the caret).
    pub fn mark_index_entry(&mut self, main: &str, sub: Option<&str>) -> bool {
        let Some(entry) = IndexEntry::new(main, sub) else { return false };
        if fields::index_marks(&self.doc).len() >= MAX_INDEX_ENTRIES {
            return false;
        }
        let (_, end) = self.selection();
        let Some(p) = self.doc.para(end.block) else { return false };
        let at = p.text.floor_char_boundary((end.at as usize).min(p.text.len())) as u32;
        let xa = self.doc.attrs.intern(CharAttrs { index_entry: Some(entry), ..Default::default() });
        let op = TextOp::Splice { block: end.block as u32, at, del: 0, ins: Fragment { text: OBJECT_CHAR.to_string(), runs: vec![(0, xa)] } };
        self.apply("Mark Index Entry", vec![op], Kind::Other);
        let after = Pos::new(end.block, at + OBJECT_CHAR.len_utf8() as u32);
        self.caret = after;
        self.anchor = after;
        self.goal_x = None;
        true
    }

    /// All live `XE` index marks in document order.
    pub fn index_marks(&self) -> Vec<fields::IndexMark> {
        fields::index_marks(&self.doc)
    }

    /// Removes the `XE` index entry mark at `(block_index, offset)` in one undo step.
    pub fn remove_index_mark(&mut self, block_index: usize, offset: u32) -> bool {
        let Some(p) = self.doc.para(block_index) else { return false };
        let off = offset as usize;
        if !p.text.get(off..).is_some_and(|s| s.starts_with(OBJECT_CHAR)) {
            return false;
        }
        if self.doc.attrs.get(p.attr_at(offset)).index_entry.is_none() {
            return false;
        }
        let len = OBJECT_CHAR.len_utf8() as u32;
        let op = TextOp::Splice { block: block_index as u32, at: offset, del: len, ins: Fragment::default() };
        self.apply("Remove Index Entry", vec![op], Kind::Other);
        true
    }

    /// Jumps the caret to the `XE` index mark at `(block_index, offset)`.
    pub fn goto_index_mark(&mut self, block_index: usize, offset: u32) -> bool {
        let Some(p) = self.doc.para(block_index) else { return false };
        let mut at = p.text.floor_char_boundary((offset as usize).min(p.text.len())) as u32;
        if self.tomb_at(Pos::new(block_index, at)) {
            at = (at + OBJECT_CHAR.len_utf8() as u32).min(p.text.len() as u32);
        }
        self.set_caret(Pos::new(block_index, at), false);
        true
    }

    /// Whether the document currently has a generated alphabetical index.
    pub fn has_index(&self) -> bool {
        fields::index_list_range(&self.doc, None).is_some()
    }

    /// Inserts an alphabetical index before the caret's paragraph, or updates an existing one.
    pub fn insert_index(&mut self) -> bool {
        let had = fields::index_list_range(&self.doc, Some(self.caret.block));
        let at = self.caret.block.min(self.doc.blocks.len());
        let pages: Vec<_> = self.pages.pages().to_vec();
        let ops = fields::index_ops_with(&mut self.doc, at, Some(&pages));
        if ops.is_empty() {
            return false;
        }
        let label = if had.is_some() { "Update Index" } else { "Insert Index" };
        self.apply(label, ops, Kind::Other);
        true
    }

    /// The target `(block, offset)` of the generated index entry at `block`, if any.
    pub fn index_target_at(&self, block: usize) -> Option<Pos> {
        let p = self.doc.para(block)?;
        let (bid, off) = self.doc.index_target(p)?;
        let bi = self.doc.index_of(bid)?;
        let tp = self.doc.para(bi)?;
        let mut at = tp.text.floor_char_boundary((off as usize).min(tp.text.len())) as u32;
        if self.tomb_at(Pos::new(bi, at)) {
            at = (at + OBJECT_CHAR.len_utf8() as u32).min(tp.text.len() as u32);
        }
        Some(Pos::new(bi, at))
    }

    /// Jumps the caret to the target of the generated index entry at `block`.
    pub fn follow_index_at(&mut self, block: usize) -> bool {
        let Some(target) = self.index_target_at(block) else { return false };
        self.set_caret(target, false);
        true
    }

    // ---------- Citations & Bibliography ----------

    /// Document-wide citation and bibliography formatting style (APA, Chicago, IEEE).
    pub fn bib_style(&self) -> BibStyle {
        self.doc.settings.bib_style
    }

    /// Sets the document-wide citation/bibliography style (and refreshes any existing bibliography) in one undo step.
    pub fn set_bib_style(&mut self, style: BibStyle) -> bool {
        if self.doc.settings.bib_style == style {
            return false;
        }
        let mut s = self.doc.settings.clone();
        s.bib_style = style;
        let mut ops = vec![TextOp::SetSettings { settings: s }];
        if let Some((first, _)) = fields::bib_range(&self.doc, None) {
            // Compute updated bibliography under the new style.
            let old_style = self.doc.settings.bib_style;
            self.doc.settings.bib_style = style;
            let bops = fields::bib_ops(&mut self.doc, first);
            self.doc.settings.bib_style = old_style;
            ops.extend(bops);
        }
        self.apply("Bibliography Style", ops, Kind::Other);
        true
    }

    /// All bibliography sources in sorted tag order.
    pub fn sources(&self) -> Vec<(SourceId, BibSource)> {
        self.doc.live_sources()
    }

    /// Adds a new bibliography source to the document store; returns its id.
    pub fn add_source(&mut self, source: BibSource) -> Option<SourceId> {
        let clean = source.sanitized()?;
        if self.doc.source_by_tag(&clean.tag).is_some() {
            return None;
        }
        let id = self.doc.sources.next_id();
        if id as usize >= MAX_BIB_SOURCES {
            return None;
        }
        self.apply("Add Source", vec![TextOp::SetSource { id, source: Some(clean) }], Kind::Other);
        Some(id)
    }

    /// Updates an existing bibliography source in the document store.
    pub fn update_source(&mut self, id: SourceId, source: BibSource) -> bool {
        if id as usize >= MAX_BIB_SOURCES || self.doc.sources.get(id).is_none() {
            return false;
        }
        let Some(clean) = source.sanitized() else { return false };
        if self.doc.sources.iter().any(|(other, s)| other != id && s.tag == clean.tag) {
            return false;
        }
        self.apply("Update Source", vec![TextOp::SetSource { id, source: Some(clean) }], Kind::Other);
        true
    }

    /// Removes bibliography source `id` from the document store.
    pub fn remove_source(&mut self, id: SourceId) -> bool {
        if self.doc.sources.get(id).is_none() {
            return false;
        }
        self.apply("Delete Source", vec![TextOp::SetSource { id, source: None }], Kind::Other);
        true
    }

    /// Inserts an inline citation field referencing source `id` at the caret.
    pub fn insert_citation(&mut self, id: SourceId) -> bool {
        self.insert_field(Field::Citation(id))
    }

    /// Whether the document currently has a generated bibliography.
    pub fn has_bibliography(&self) -> bool {
        fields::bib_range(&self.doc, None).is_some()
    }

    /// Inserts a bibliography before the caret's paragraph, or updates an existing one.
    pub fn insert_bibliography(&mut self) -> bool {
        let had = fields::bib_range(&self.doc, Some(self.caret.block));
        let at = self.caret.block.min(self.doc.blocks.len());
        let ops = fields::bib_ops(&mut self.doc, at);
        if ops.is_empty() {
            return false;
        }
        let label = if had.is_some() { "Update Bibliography" } else { "Insert Bibliography" };
        self.apply(label, ops, Kind::Other);
        true
    }

    /// The note whose anchor is just before the caret (or just after it).
    pub fn note_at_caret(&self) -> Option<NoteId> {
        let p = self.doc.para(self.caret.block)?;
        let at = self.caret.at as usize;
        let before = p.text[..at.min(p.text.len())].char_indices().next_back().filter(|&(_, c)| c == OBJECT_CHAR).map(|(i, _)| i);
        let after = p.text[at.min(p.text.len())..].starts_with(OBJECT_CHAR).then_some(at);
        [before, after].into_iter().flatten().find_map(|i| self.doc.attrs.get(p.attr_at(i as u32)).note.filter(|id| self.doc.note_numbers().contains_key(id)))
    }

    /// Note `id`'s text, a paragraph a line.
    pub fn note_text(&self, id: NoteId) -> Option<String> {
        self.doc.notes.get(id).map(|n| n.paras.iter().map(|p| p.text.as_str()).collect::<Vec<_>>().join("\n"))
    }

    /// Sets note `id`'s text (one undoable action); false if unchanged.
    pub fn set_note_text(&mut self, id: NoteId, text: &str) -> bool {
        let ops = self.doc.set_note_text_ops(id, text);
        if ops.is_empty() {
            return false;
        }
        self.apply("Edit Note", ops, Kind::Other);
        true
    }

    /// Document-wide footnote and endnote settings.
    pub fn note_options(&self) -> NoteOptions {
        self.doc.settings.notes
    }

    /// Updates document-wide footnote and endnote settings in one undoable step.
    pub fn set_note_options(&mut self, mut opts: NoteOptions) -> bool {
        opts.footnote.start = opts.footnote.start.clamp(1, MAX_LIST_START);
        opts.endnote.start = opts.endnote.start.clamp(1, MAX_LIST_START);
        if self.doc.settings.notes == opts {
            return false;
        }
        let mut s = self.doc.settings.clone();
        s.notes = opts;
        self.apply("Footnote & Endnote Settings", vec![TextOp::SetSettings { settings: s }], Kind::Other);
        true
    }

    /// Per-section footnote/endnote settings override for the caret's section, if any.
    pub fn section_note_options(&self) -> Option<NoteOptions> {
        let k = self.section_start(self.caret.block);
        self.doc.para(k).and_then(|p| p.props.section).and_then(|s| s.notes)
    }

    /// Effective footnote/endnote settings at the caret (section override or document default).
    pub fn effective_note_options(&self) -> NoteOptions {
        self.doc.note_options_at(self.caret.block)
    }

    /// Sets or clears the per-section footnote/endnote settings override on the
    /// caret's section (one undoable step).
    pub fn set_section_note_options(&mut self, opts: Option<NoteOptions>) -> bool {
        let opts = opts.map(|mut o| {
            o.footnote.start = o.footnote.start.clamp(1, MAX_LIST_START);
            o.endnote.start = o.endnote.start.clamp(1, MAX_LIST_START);
            o
        });
        let k = self.section_start(self.caret.block);
        let Some(q) = self.doc.para(k) else { return false };
        let old = q.props.section;
        let base = old.unwrap_or_default();
        let new = Section { notes: opts, ..base };
        if old == Some(new) || (old.is_none() && new == Section::default()) {
            return false;
        }
        let mut props = q.props.clone();
        props.section = if k == 0 && new == Section::default() { None } else { Some(new) };
        let op = TextOp::SetPara { block: k as u32, style: q.style, props };
        self.apply("Section Note Settings", vec![op], Kind::Other);
        true
    }

    /// Places a picture at the caret (over the selection), in line with the
    /// text: its frame is its pixel size at 96 dpi, shrunk to fit the column
    /// and the page.
    pub fn insert_image(&mut self, img: ImageData) -> bool {
        if img.width == 0 || img.height == 0 || img.bytes.is_empty() {
            return false;
        }
        let (px_w, px_h) = (img.width as i64, img.height as i64);
        let mut w = px_w * 15;
        let mut h = px_h * 15;
        let fit_w = (self.pages.col_width(self.caret.block) * 20 / officina_text::LU).min(MAX_OBJECT_TWIPS as i64).max(20);
        let fit_h = (self.pages.content_height() * 20 / officina_text::LU * 9 / 10).min(MAX_OBJECT_TWIPS as i64).max(20);
        if w > fit_w {
            h = h * fit_w / w;
            w = fit_w;
        }
        if h > fit_h {
            w = w * fit_h / h;
            h = fit_h;
        }
        let image = self.doc.images.add(img);
        let (mut ops, start) = self.delete_selection_ops();
        let mut a = self.typing_attr(start).map(|a| self.doc.attrs.get(a).clone()).unwrap_or_else(|| {
            let before = self.doc.para(start.block).map_or(0, |p| p.attr_at(start.at.saturating_sub(1)));
            self.doc.attrs.get(before).clone()
        });
        a.object = Some(ObjectRef { image, width: w.max(1) as u32, height: h.max(1) as u32, float: None, shape: false });
        let attr = self.doc.attrs.intern(a);
        let ins = Fragment { text: OBJECT_CHAR.to_string(), runs: vec![(0, attr)] };
        ops.push(TextOp::Splice { block: start.block as u32, at: start.at, del: 0, ins });
        self.apply("Insert Picture", ops, Kind::Other);
        let p = Pos::new(start.block, start.at + OBJECT_CHAR.len_utf8() as u32);
        self.caret = p;
        self.anchor = p;
        self.goal_x = None;
        true
    }

    /// Types `s` over the selection. Newlines start paragraphs; other control
    /// characters are dropped (a tab and a line break, U+2028, stay).
    pub fn insert(&mut self, s: &str) -> bool {
        self.insert_text(s, false)
    }

    /// A page break at the caret (Ctrl+Enter): the text after it starts
    /// the next page, in the same paragraph (Word's page break).
    pub fn page_break(&mut self) -> bool {
        self.insert_text(&PAGE_BREAK.to_string(), true)
    }

    /// A column break at the caret (Ctrl+Shift+Enter): the text after it
    /// starts the next column, or the next page in a section of one column.
    pub fn column_break(&mut self) -> bool {
        self.insert_text(&COLUMN_BREAK.to_string(), true)
    }

    fn insert_text(&mut self, s: &str, breaks: bool) -> bool {
        let s: String = s.replace("\r\n", "\n").replace('\r', "\n").chars().filter(|&c| (!c.is_control() || c == '\n' || c == '\t' || (breaks && (c == PAGE_BREAK || c == COLUMN_BREAK))) && c != OBJECT_CHAR).collect();
        if s.is_empty() {
            return false;
        }
        let (mut ops, mut start, tomb) = self.delete_selection_ops_tracked();
        let had_sel = !ops.is_empty();
        // A replacement reads old, then new: typing goes after the tombstone.
        if tomb {
            start.at += OBJECT_CHAR.len_utf8() as u32;
        }
        let track = self.track();
        let attr = match &track {
            Some((rev, rops)) => {
                ops.extend(rops.iter().cloned());
                Some(self.tracked_attr(start, *rev))
            }
            None => self.typing_attr(start),
        };
        let rev = track.map(|t| t.0);
        let frag = |t: &str| Fragment { text: t.to_string(), runs: attr.map(|a| vec![(0, a)]).unwrap_or_default() };
        let mut p = start;
        let parts: Vec<&str> = s.split('\n').collect();
        for (i, part) in parts.iter().enumerate() {
            if !part.is_empty() {
                ops.push(TextOp::Splice { block: p.block as u32, at: p.at, del: 0, ins: frag(part) });
                p.at += part.len() as u32;
            }
            if i + 1 < parts.len() {
                let (style, mut props) = self.doc.para(start.block).map(|q| (q.style, q.props.clone())).unwrap_or_default();
                props.rev = rev;
                props.section = None;
                props.figure_list = None;
                let id = self.doc.new_id();
                ops.push(TextOp::Split { block: p.block as u32, at: p.at, id, style, props });
                p = Pos::new(p.block + 1, 0);
            }
        }
        // One character typed at the caret joins the run of typing before it.
        let kind = if had_sel || parts.len() > 1 || s.chars().count() > 1 { Kind::Other } else { Kind::Typing };
        self.apply("Typing", ops, kind);
        self.caret = p;
        self.anchor = p;
        self.goal_x = None;
        true
    }

    /// Enter: a new paragraph. At the end of a heading it takes the style's
    /// "next" (body text); elsewhere it keeps the paragraph's style.
    pub fn new_paragraph(&mut self) {
        if !self.has_selection() && self.len(self.caret.block) == 0 && self.list_of(self.caret.block).is_some() {
            self.list_level(-((MAX_LIST_LEVEL as i32) + 1));
            return;
        }
        let (mut ops, mut start, tomb) = self.delete_selection_ops_tracked();
        if tomb {
            start.at += OBJECT_CHAR.len_utf8() as u32;
        }
        let track = self.track();
        let Some(p) = self.doc.para(start.block) else { return };
        let at_end = start.at as usize == p.text.len() && !self.has_selection();
        let style = if at_end { self.doc.styles.styles.get(p.style as usize).and_then(|s| s.next).unwrap_or(p.style) } else { p.style };
        let mut props = if at_end && style != p.style { ParaProps::default() } else { p.props.clone() };
        props.rev = None;
        // A section starts once: the new paragraph is inside it.
        props.section = None;
        props.figure_list = None;
        if let Some((rev, rops)) = track {
            props.rev = Some(rev);
            ops.extend(rops);
        }
        let id = self.doc.new_id();
        ops.push(TextOp::Split { block: start.block as u32, at: start.at, id, style, props });
        self.apply("New Paragraph", ops, Kind::Other);
        self.set_caret(Pos::new(start.block + 1, 0), false);
    }

    /// Deletes the selection, or the grapheme (or word) before the caret.
    pub fn backspace(&mut self, word: bool) -> bool {
        if self.has_selection() {
            return self.delete_selection("Delete");
        }
        let c = self.caret;
        if c.at == 0 && self.list_of(c.block).is_some() {
            // At an item's start: out of the list first, text kept.
            return self.list_level(-((MAX_LIST_LEVEL as i32) + 1));
        }
        let to = if word { self.word_left(c) } else { self.grapheme_left(c) };
        if to == c || (to.block != c.block && !self.doc.same_cell(to.block, c.block)) {
            // Cells don't join each other or the text around the table.
            return false;
        }
        self.anchor = to;
        let (ops, p, _) = self.delete_selection_ops_tracked();
        self.apply("Delete", ops, Kind::Deleting);
        self.caret = p;
        self.anchor = p;
        self.goal_x = None;
        true
    }

    /// Deletes the selection, or the grapheme (or word) after the caret.
    pub fn delete_forward(&mut self, word: bool) -> bool {
        if self.has_selection() {
            return self.delete_selection("Delete");
        }
        let c = self.caret;
        let to = if word { self.word_right(c) } else { self.grapheme_right(c) };
        if to == c || (to.block != c.block && !self.doc.same_cell(to.block, c.block)) {
            return false;
        }
        self.anchor = to;
        let (ops, mut p, tomb) = self.delete_selection_ops_tracked();
        self.apply("Delete", ops, Kind::Deleting);
        // Deleting forward leaves the caret after what it took.
        if tomb {
            p.at += OBJECT_CHAR.len_utf8() as u32;
        }
        self.caret = p;
        self.anchor = p;
        true
    }

    fn delete_selection(&mut self, label: &str) -> bool {
        let (ops, p) = self.delete_selection_ops();
        if ops.is_empty() {
            return false;
        }
        self.apply(label, ops, Kind::Other);
        self.set_caret(p, false);
        true
    }

    /// Cuts the selection; returns its text.
    pub fn cut(&mut self) -> Option<String> {
        if !self.has_selection() {
            return None;
        }
        let t = self.selected_text();
        self.delete_selection("Cut");
        Some(t)
    }

    // ---- spelling ----

    /// The misspelled words of paragraph `block` (none without a checker).
    pub fn misspelled(&mut self, block: usize) -> Rc<Vec<(u32, u32)>> {
        let (Some(c), Some(p)) = (self.checker.clone(), self.doc.para(block)) else { return Rc::new(Vec::new()) };
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        p.text.hash(&mut h);
        let hash = h.finish();
        if let Some((k, v)) = self.spelling.get(&p.id) {
            if *k == hash {
                return v.clone();
            }
        }
        let v = Rc::new(c.misspelled(&p.text));
        if self.spelling.len() > 200_000 {
            self.spelling.clear();
        }
        self.spelling.insert(p.id, (hash, v.clone()));
        v
    }

    /// Forgets what the checker said (after a word is added or ignored).
    pub fn recheck(&mut self) {
        self.spelling.clear();
        self.revision += 1;
    }

    /// Selects the next misspelled word after the selection, wrapping round.
    /// False when there is none.
    pub fn next_misspelled(&mut self) -> bool {
        if self.checker.is_none() {
            return false;
        }
        let n = self.blocks();
        let from = self.selection().1;
        for step in 0..=n {
            let b = (from.block + step) % n;
            let bad = self.misspelled(b);
            let hit = bad.iter().find(|&&(s, e)| match step {
                0 => s >= from.at && !(s == from.at && e == from.at),
                k if k == n => s < from.at,
                _ => true,
            });
            if let Some(&(s, e)) = hit {
                self.set_caret(Pos::new(b, s), false);
                self.set_caret(Pos::new(b, e), true);
                return true;
            }
        }
        false
    }

    /// Replaces the selection with `with` as one action (a spelling fix).
    pub fn replace_selection(&mut self, with: &str) -> bool {
        let (a, b) = self.selection();
        if a.block != b.block || a == b {
            return false;
        }
        let attr = self.doc.para(a.block).map(|p| p.attr_at(a.at)).unwrap_or(0);
        let attr = self.doc.plain_attr(attr);
        let op = TextOp::Splice { block: a.block as u32, at: a.at, del: b.at - a.at, ins: Fragment { text: with.to_string(), runs: vec![(0, attr)] } };
        self.apply("Correct Spelling", vec![op], Kind::Other);
        self.set_caret(Pos::new(a.block, a.at + with.len() as u32), false);
        true
    }

    // ---- find and replace ----

    /// Selects the next match after the selection (or the one before it),
    /// wrapping round. False when there is none.
    pub fn find_next(&mut self, q: &Query, forward: bool) -> bool {
        let (a, b) = self.selection();
        let from = if forward { b } else { a };
        match self.doc.find(q, from.block, from.at, forward) {
            Some(m) => {
                self.set_caret(Pos::new(m.block, m.start), false);
                self.set_caret(Pos::new(m.block, m.end), true);
                true
            }
            None => false,
        }
    }

    /// Whether the selection is exactly a match.
    fn selection_matches(&self, q: &Query) -> bool {
        let (a, b) = self.selection();
        if a.block != b.block || a == b {
            return false;
        }
        let t = self.text(a.block);
        Matcher::new(q).all(t).iter().any(|&(s, e)| (s, e) == (a.at, b.at))
    }

    /// Replaces the selection when it is a match, then finds the next one.
    /// Returns whether it replaced.
    pub fn replace(&mut self, q: &Query, with: &str) -> bool {
        let did = self.selection_matches(q);
        if did {
            let (a, b) = self.selection();
            let attr = self.doc.para(a.block).map(|p| p.attr_at(a.at)).unwrap_or(0);
            let attr = self.doc.plain_attr(attr);
            let op = TextOp::Splice { block: a.block as u32, at: a.at, del: b.at - a.at, ins: Fragment { text: with.to_string(), runs: vec![(0, attr)] } };
            self.apply("Replace", vec![op], Kind::Other);
            let end = Pos::new(a.block, a.at + with.len() as u32);
            self.set_caret(end, false);
        }
        self.find_next(q, true);
        did
    }

    /// Replaces every match, as one undoable action. Returns how many.
    pub fn replace_all(&mut self, q: &Query, with: &str) -> usize {
        let ops = self.doc.replace_all_ops(q, with);
        let n = ops.len();
        self.apply("Replace All", ops, Kind::Other);
        let c = self.clamp(self.caret);
        self.set_caret(c, false);
        n
    }

    /// Word count over the selection (when there is one) or the document.
    pub fn counts(&self) -> Counts {
        if !self.has_selection() {
            return self.words.total();
        }
        let (a, b) = self.selection();
        if a.block == b.block {
            return count(&self.text(a.block)[a.at as usize..b.at as usize]);
        }
        let mut c = count(&self.text(a.block)[a.at as usize..]);
        c.add(self.words.over(a.block + 1..b.block));
        c.add(count(&self.text(b.block)[..b.at as usize]));
        c
    }

    pub fn undo(&mut self) -> bool {
        self.doc.take_changes();
        if self.history.undo(&mut self.doc).is_none() {
            return false;
        }
        if let Some(l) = &mut self.log {
            l.push(Logged::Undo);
        }
        self.after_history();
        true
    }

    pub fn redo(&mut self) -> bool {
        self.doc.take_changes();
        if self.history.redo(&mut self.doc).is_none() {
            return false;
        }
        if let Some(l) = &mut self.log {
            l.push(Logged::Redo);
        }
        self.after_history();
        true
    }

    fn after_history(&mut self) {
        // The caret goes to where the change was.
        let e = self.doc.take_changes();
        if let Some(e) = e {
            self.doc.note(e);
        }
        self.changed();
        let p = match e {
            Some(e) => {
                let b = e.last.saturating_sub(1).max(e.first).min(self.blocks() - 1);
                Pos::new(b, self.len(b))
            }
            None => self.caret,
        };
        self.set_caret(p, false);
    }

    // ---- formatting ----

    /// The character format at the caret (or the selection's start), with
    /// pending typing attributes.
    pub fn format_at_caret(&self) -> CharFormat {
        let (a, _) = self.selection();
        let Some(p) = self.doc.para(a.block) else { return CharFormat::default() };
        let (_, cf) = self.doc.styles.para_format(p.style, &p.props);
        let at = if self.has_selection() { a.at } else { a.at.saturating_sub(1) };
        let mut attrs = self.doc.attrs.get(p.attr_at(at)).clone();
        if let Some(t) = &self.typing {
            attrs = t.over(&attrs);
        }
        self.doc.styles.char_format(&cf, &attrs)
    }

    /// Changes the selection's characters through `f`, or, with no selection,
    /// what typing will give.
    pub fn format(&mut self, label: &str, f: impl Fn(&mut CharAttrs)) {
        if !self.has_selection() {
            let mut t = self.typing.take().unwrap_or_default();
            f(&mut t);
            self.typing = Some(t);
            self.last = Kind::Other;
            return;
        }
        let (a, b) = self.selection();
        let track = self.track();
        let mut ops = track.as_ref().map(|t| t.1.clone()).unwrap_or_default();
        for k in a.block..=b.block {
            let s = if k == a.block { a.at } else { 0 };
            let e = if k == b.block { b.at } else { self.len(k) };
            if s < e {
                match &track {
                    Some((rev, _)) => ops.extend(self.doc.tracked_format_ops(k, s, e, *rev, &f)),
                    None => ops.extend(self.doc.format_ops(k, s, e, &f)),
                }
            }
        }
        self.apply(label, ops, Kind::Other);
    }

    /// Sets the East Asian language (a BCP 47 tag; None: the document's)
    /// of the selection, or with none of the caret's paragraph and what is
    /// typed next. It picks the Han forms (Simplified, Traditional,
    /// Japanese, Korean) the text is drawn in.
    pub fn set_lang_ea(&mut self, lang: Option<std::sync::Arc<str>>) {
        if !self.has_selection() {
            let k = self.caret.block;
            let n = self.len(k);
            let mut t = self.typing.take().unwrap_or_default();
            t.lang_ea = lang.clone();
            let ops = if n > 0 { self.doc.format_ops(k, 0, n, |a: &mut CharAttrs| a.lang_ea = lang.clone()) } else { Vec::new() };
            self.apply("Language", ops, Kind::Other);
            self.typing = Some(t);
            return;
        }
        self.format("Language", move |a| a.lang_ea = lang.clone());
    }

    /// The picture at the caret (just after it, else just before; or the one
    /// selected): its block, byte and frame.
    pub fn picture_at_caret(&self) -> Option<(usize, u32, ObjectRef)> {
        let c = self.caret;
        let p = self.doc.para(c.block)?;
        let char_at = |at: u32| p.text.get(at as usize..).and_then(|t| t.chars().next()).filter(|&ch| ch == OBJECT_CHAR).map(|_| at);
        let n = OBJECT_CHAR.len_utf8() as u32;
        [char_at(c.at), c.at.checked_sub(n).and_then(char_at)].into_iter().flatten().find_map(|at| {
            let a = self.doc.attrs.get(p.attr_at(at));
            a.object.filter(|_| a.deleted.is_none()).map(|o| (c.block, at, o))
        })
    }

    /// Changes the picture at the caret's frame through `f`; false if there's
    /// no picture there or nothing changed.
    fn reframe(&mut self, label: &str, f: impl Fn(&mut ObjectRef)) -> bool {
        let Some((b, at, _)) = self.picture_at_caret() else { return false };
        self.reframe_at(b, at, label, f)
    }

    /// [`Editor::reframe`] for the object at byte `at` of paragraph `b`.
    fn reframe_at(&mut self, b: usize, at: u32, label: &str, f: impl Fn(&mut ObjectRef)) -> bool {
        let Some(o) = self.doc.para(b).and_then(|p| self.doc.attrs.get(p.attr_at(at)).object) else { return false };
        let mut new = o;
        f(&mut new);
        if new == o {
            return false;
        }
        let set = |a: &mut CharAttrs| {
            if let Some(x) = a.object.as_mut() {
                f(x);
            }
        };
        let end = at + OBJECT_CHAR.len_utf8() as u32;
        let ops = match self.track() {
            Some((rev, mut ops)) => {
                ops.extend(self.doc.tracked_format_ops(b, at, end, rev, &set));
                ops
            }
            None => self.doc.format_ops(b, at, end, &set),
        };
        self.apply(label, ops, Kind::Other);
        true
    }

    /// Floats the picture at the caret with text going round it as `wrap`
    /// says, or puts it back in line (None). A picture newly floated sits at
    /// its paragraph's top, at the column's end.
    pub fn set_wrap(&mut self, wrap: Option<Wrap>) -> bool {
        self.reframe("Wrap Text", |o| {
            o.float = wrap.map(|w| Float { wrap: w, ..o.float.unwrap_or_default() });
        })
    }

    /// Moves the floating picture at the caret to the start, centre or end
    /// of its column.
    pub fn set_float_align(&mut self, align: HAlign) -> bool {
        self.reframe("Position Picture", |o| {
            if let Some(f) = o.float.as_mut() {
                f.h_rel = Rel::Text;
                f.h_align = align;
                f.x = 0;
            }
        })
    }

    /// Draws a new shape floating beside the caret's paragraph (square
    /// wrap, at the column's end): `preset` names a preset outline, or
    /// `"textBox"` (a white box with a thin black line and words at the
    /// top), `"line"` or `"arrow"` (a line ending in an arrowhead). Shapes
    /// come filled blue with a darker line and white words in the middle,
    /// as Word draws them. The caret goes after it, ready for its text.
    pub fn insert_shape(&mut self, preset: &str) -> bool {
        use officina_text::model::{ArrowEnd, Dash, Geom, ShapeData, ShapeLine, TextAnchor};
        let line = |color: u32, tail: ArrowEnd| Some(ShapeLine { color, width: 15, dash: Dash::Solid, head: ArrowEnd::None, tail });
        let (sd, w, h) = match preset {
            "textBox" => (ShapeData { fill: Some(0xFFFFFF), line: line(0, ArrowEnd::None), ..ShapeData::new(Geom::preset("rect")) }, 2880, 1080),
            "line" | "arrow" => {
                let tail = if preset == "arrow" { ArrowEnd::Triangle } else { ArrowEnd::None };
                (ShapeData { line: line(0x4472C4, tail), ..ShapeData::new(Geom::preset(if preset == "arrow" { "straightConnector1" } else { "line" })) }, 2160, 1)
            }
            name => {
                if !officina_text::model::is_preset(name) {
                    return false;
                }
                let square = matches!(name, "ellipse" | "star5" | "heart" | "sun" | "smileyFace" | "triangle" | "diamond" | "octagon" | "hexagon" | "cloud");
                (ShapeData { fill: Some(0x4472C4), line: line(0x2F528F, ArrowEnd::None), anchor: TextAnchor::Middle, ..ShapeData::new(Geom::preset(name)) }, if square { 1440 } else { 2160 }, 1440)
            }
        };
        let id = self.doc.shapes.next_id();
        if id as usize >= officina_text::model::MAX_SHAPES {
            return false;
        }
        let (mut ops, start) = self.delete_selection_ops();
        let mut a = self.typing_attr(start).map(|a| self.doc.attrs.get(a).clone()).unwrap_or_else(|| {
            let before = self.doc.para(start.block).map_or(0, |p| p.attr_at(start.at.saturating_sub(1)));
            self.doc.attrs.get(before).clone()
        });
        a.object = Some(ObjectRef { image: id, width: w, height: h, float: Some(Float { wrap: Wrap::Square, ..Float::default() }), shape: true });
        a.note = None;
        a.field = None;
        a.sequence = None;
        let attr = self.doc.attrs.intern(a);
        ops.insert(0, TextOp::SetShape { id, shape: Some(sd) });
        ops.push(TextOp::Splice { block: start.block as u32, at: start.at, del: 0, ins: Fragment { text: OBJECT_CHAR.to_string(), runs: vec![(0, attr)] } });
        self.apply(if preset == "textBox" { "Insert Text Box" } else { "Insert Shape" }, ops, Kind::Other);
        let p = Pos::new(start.block, start.at + OBJECT_CHAR.len_utf8() as u32);
        self.caret = p;
        self.anchor = p;
        self.goal_x = None;
        true
    }

    /// The drawn shape at the caret (as [`Editor::picture_at_caret`] finds
    /// pictures): its id, frame and look.
    pub fn shape_at_caret(&self) -> Option<(u32, ObjectRef, officina_text::model::ShapeData)> {
        let (_, _, o) = self.picture_at_caret().filter(|p| p.2.shape)?;
        Some((o.image, o, (**self.doc.shapes.get(o.image)?).clone()))
    }

    /// Changes the shape at the caret through `f` (one undo step); false if
    /// there's none or nothing changed.
    pub fn set_shape(&mut self, label: &str, f: impl FnOnce(&mut officina_text::model::ShapeData)) -> bool {
        let Some((id, _, old)) = self.shape_at_caret() else { return false };
        let mut new = old.clone();
        f(&mut new);
        if new == old {
            return false;
        }
        self.apply(label, vec![TextOp::SetShape { id, shape: Some(new) }], Kind::Other);
        true
    }

    /// The words in the shape at the caret, a paragraph a line.
    pub fn shape_text(&self) -> Option<String> {
        self.shape_at_caret().map(|(_, _, s)| s.paras.iter().map(|p| p.text.as_str()).collect::<Vec<_>>().join("\n"))
    }

    /// Puts `text` in the shape at the caret, keeping the format round
    /// what changed; new words in a shape that had none are white and
    /// centred (black and at the start in a text box: a white fill).
    pub fn set_shape_text(&mut self, text: &str) -> bool {
        let Some((_, _, sd)) = self.shape_at_caret() else { return false };
        if self.shape_text().as_deref() == Some(text) {
            return false;
        }
        let light = sd.fill.is_none_or(|c| {
            let (r, g, b) = ((c >> 16) & 255, (c >> 8) & 255, c & 255);
            r * 299 + g * 587 + b * 114 > 128_000
        });
        let fresh = if light { (CharAttrs::default(), None) } else { (CharAttrs { color: Some(0xFFFFFF), ..Default::default() }, Some(Align::Center)) };
        let paras = self.doc.shape_paras(&sd.paras, text, fresh);
        self.set_shape("Shape Text", |s| s.paras = paras)
    }

    /// Makes the picture or shape at the caret `dw` wider and `dh` taller
    /// (twips; at least a twip, at most the largest object).
    pub fn resize_object(&mut self, dw: i32, dh: i32) -> bool {
        let Some((b, at, _)) = self.picture_at_caret() else { return false };
        self.resize_object_at(b, at, dw, dh)
    }

    /// Drags the bottom-right corner of the object at byte `at` of paragraph
    /// `b` by (`dx`, `dy`) layout units: a shape takes both, a picture keeps
    /// its proportions (the larger change wins). One undo step.
    pub fn resize_by_drag(&mut self, b: usize, at: u32, page: usize, dx: i64, dy: i64) -> bool {
        let Some(o) = self.doc.para(b).and_then(|p| self.doc.attrs.get(p.attr_at(at)).object) else { return false };
        // Its top-left corner stays where it is drawn.
        let left = self.pages.pages().get(page).and_then(|pg| pg.floats.iter().find(|f| f.block == b && f.at == at)).map(|f| (f.x * 20).div_euclid(officina_text::LU) as i32 + i32::from((f.x * 20).rem_euclid(officina_text::LU) * 2 >= officina_text::LU));
        let tw = |lu: i64| (lu * 20 / officina_text::LU) as i32;
        let (mut dw, mut dh) = (tw(dx), tw(dy));
        if !o.shape && o.width > 0 && o.height > 0 {
            let (w, h) = (o.width as f64, o.height as f64);
            if (dw as f64 / w).abs() >= (dh as f64 / h).abs() {
                dh = (dw as f64 * h / w).round() as i32;
            } else {
                dw = (dh as f64 * w / h).round() as i32;
            }
        }
        let max = MAX_OBJECT_TWIPS as i64;
        self.reframe_at(b, at, "Size", move |o| {
            o.width = (o.width as i64 + dw as i64).clamp(1, max) as u32;
            o.height = (o.height as i64 + dh as i64).clamp(1, max) as u32;
            if let (Some(f), Some(x)) = (o.float.as_mut(), left) {
                if f.h_align != HAlign::Offset || f.h_rel != Rel::Margin {
                    f.h_rel = Rel::Margin;
                    f.h_align = HAlign::Offset;
                    f.x = x;
                }
            }
        })
    }

    fn resize_object_at(&mut self, b: usize, at: u32, dw: i32, dh: i32) -> bool {
        let max = MAX_OBJECT_TWIPS as i64;
        self.reframe_at(b, at, "Size", |o| {
            o.width = (o.width as i64 + dw as i64).clamp(1, max) as u32;
            o.height = (o.height as i64 + dh as i64).clamp(1, max) as u32;
        })
    }

    /// The floating picture or shape drawn at (`x`, `y`) on page `page`
    /// (layout units from its content box), the topmost; those behind the
    /// text only where no text is.
    pub fn float_at(&mut self, page: usize, x: i64, y: i64) -> Option<officina_text::paginate::PlacedFloat> {
        let pg = self.pages.pages().get(page)?.clone();
        let inside = |f: &&officina_text::paginate::PlacedFloat| x >= f.x && x < f.x + f.w.max(officina_text::LU * 4) && y >= f.y - officina_text::LU * 2 && y < f.y + f.h.max(officina_text::LU * 4);
        let front = pg.floats.iter().rev().filter(|f| f.wrap() != Wrap::Behind).find(inside).cloned();
        if front.is_some() {
            return front;
        }
        // Behind the text: picked where the press lands on no line.
        let on_text = pg.slices.iter().any(|s| x >= s.x && x < s.x + s.w && y >= s.y && y < s.y + s.lines.clone().map(|li| self.cache_line_height(s.block, li)).sum::<i64>());
        if on_text {
            return None;
        }
        self.pages.pages().get(page)?.floats.iter().rev().find(inside).cloned()
    }

    fn cache_line_height(&mut self, b: usize, li: usize) -> i64 {
        self.layout(b).lines.get(li).map_or(0, |l| l.height)
    }

    /// Moves the floating object anchored at byte `at` of paragraph `block`,
    /// drawn on page `page`, by (`dx`, `dy`) layout units (one undo step):
    /// across it is then placed from the margin; down it stays measured
    /// from its paragraph when it was, else from the margin. False if
    /// there's no such object or it didn't move.
    pub fn move_float(&mut self, block: usize, at: u32, page: usize, dx: i64, dy: i64) -> bool {
        let Some(pf) = self.pages.pages().get(page).and_then(|pg| pg.floats.iter().find(|f| f.block == block && f.at == at)).cloned() else { return false };
        if dx == 0 && dy == 0 {
            return false;
        }
        let tw = |lu: i64| (lu * 20 + officina_text::LU / 2).div_euclid(officina_text::LU).clamp(-(officina_text::model::MAX_FLOAT_OFFSET as i64), officina_text::model::MAX_FLOAT_OFFSET as i64) as i32;
        let (nx, ny) = (tw(pf.x + dx), tw(pf.y + dy));
        let ddy = tw(dy);
        self.reframe_at(block, at, "Move", move |o| {
            if let Some(f) = o.float.as_mut() {
                f.h_rel = Rel::Margin;
                f.h_align = HAlign::Offset;
                f.x = nx;
                if f.v_rel == Rel::Text {
                    f.y = (f.y as i64 + ddy as i64).clamp(-(officina_text::model::MAX_FLOAT_OFFSET as i64), officina_text::model::MAX_FLOAT_OFFSET as i64) as i32;
                } else {
                    f.v_rel = Rel::Margin;
                    f.y = ny;
                }
            }
        })
    }

    /// Turns the shape anchored at byte `at` of paragraph `b`, drawn on
    /// page `page`, by the angle a drag from (`sx`, `sy`) to (`ex`, `ey`)
    /// sweeps about its middle, to the whole degree (to 15° steps within
    /// 3° of one). One undo step.
    #[allow(clippy::too_many_arguments)]
    pub fn turn_by_drag(&mut self, b: usize, at: u32, page: usize, sx: i64, sy: i64, ex: i64, ey: i64) -> bool {
        let Some(pf) = self.pages.pages().get(page).and_then(|pg| pg.floats.iter().find(|f| f.block == b && f.at == at)).cloned() else { return false };
        if !pf.object.shape {
            return false;
        }
        let Some(sd) = self.doc.shapes.get(pf.object.image).map(|s| (**s).clone()) else { return false };
        let (cx, cy) = ((pf.x + pf.w / 2) as f64, (pf.y + pf.h / 2) as f64);
        let a0 = (sy as f64 - cy).atan2(sx as f64 - cx);
        let a1 = (ey as f64 - cy).atan2(ex as f64 - cx);
        let deg = sd.rot as f64 / 60_000.0 + (a1 - a0).to_degrees();
        let mut deg = deg.round().rem_euclid(360.0);
        let near = (deg / 15.0).round() * 15.0;
        if (deg - near).abs() <= 3.0 {
            deg = near.rem_euclid(360.0);
        }
        let rot = (deg as i32 * 60_000) % 21_600_000;
        if rot == sd.rot {
            return false;
        }
        self.apply("Turn", vec![TextOp::SetShape { id: pf.object.image, shape: Some(officina_text::model::ShapeData { rot, ..sd }) }], Kind::Other);
        true
    }

    /// The floating shape anchored at byte `at` of paragraph `b` on page
    /// `page`: its frame and data.
    /// The shape anchored at byte `at` of paragraph `b`, floating or in
    /// line, as drawn on page `page`: its box (layout units, the page's
    /// content box), its id in the store and its outline.
    fn placed_shape(&mut self, b: usize, at: u32, page: usize) -> Option<(Placed, officina_text::model::ShapeData)> {
        let placed = match self.pages.pages().get(page)?.floats.iter().find(|f| f.block == b && f.at == at && f.object.shape) {
            Some(f) => Placed { x: f.x, y: f.y, w: f.w, h: f.h, id: f.object.image },
            None => {
                let o = self.doc.para(b).and_then(|p| self.doc.attrs.get(p.attr_at(at)).object).filter(|o| o.shape && o.float.is_none())?;
                let (pg, x, y, w, h) = self.inline_box(b, at)?;
                if pg != page {
                    return None;
                }
                Placed { x, y, w, h, id: o.image }
            }
        };
        let sd = (**self.doc.shapes.get(placed.id)?).clone();
        Some((placed, sd))
    }

    /// The map from the shape's own box onto the page (turned and flipped
    /// about its middle): `[a, b, c, d]` so x' = a·x + c·y, y' = b·x + d·y
    /// about the middle.
    fn shape_turn(sd: &officina_text::model::ShapeData) -> [f64; 4] {
        let (sin, cos) = (sd.rot as f64 / 60_000.0).to_radians().sin_cos();
        let (fx, fy) = (if sd.flip_h { -1.0 } else { 1.0 }, if sd.flip_v { -1.0 } else { 1.0 });
        [cos * fx, sin * fx, -sin * fy, cos * fy]
    }

    /// The yellow handles of the floating shape anchored at byte `at` of
    /// paragraph `b` on page `page`, where they are drawn (layout units,
    /// the page's content box).
    pub fn shape_handles(&mut self, b: usize, at: u32, page: usize) -> Vec<(i64, i64)> {
        let Some((pf, sd)) = self.placed_shape(b, at, page) else { return Vec::new() };
        let m = Self::shape_turn(&sd);
        let (cx, cy) = (pf.x as f64 + pf.w as f64 / 2.0, pf.y as f64 + pf.h as f64 / 2.0);
        officina_shapes::geom::handles(&sd.geom, pf.w.max(1), pf.h.max(1))
            .into_iter()
            .map(|(x, y)| {
                let (lx, ly) = (x as f64 - pf.w as f64 / 2.0, y as f64 - pf.h as f64 / 2.0);
                ((m[0] * lx + m[2] * ly + cx).round() as i64, (m[1] * lx + m[3] * ly + cy).round() as i64)
            })
            .collect()
    }

    /// Drags yellow handle `i` of the floating shape anchored at byte `at`
    /// of paragraph `b` on page `page` to (`x`, `y`) (layout units, the
    /// page's content box): the shape's outline follows as far as it
    /// allows. One undo step; false if nothing changed.
    #[allow(clippy::too_many_arguments)]
    pub fn adjust_by_drag(&mut self, b: usize, at: u32, page: usize, i: usize, x: i64, y: i64) -> bool {
        let Some((pf, sd)) = self.placed_shape(b, at, page) else { return false };
        let [a, bb, c, d] = Self::shape_turn(&sd);
        let det = a * d - bb * c;
        let (cx, cy) = (pf.x as f64 + pf.w as f64 / 2.0, pf.y as f64 + pf.h as f64 / 2.0);
        let (sx, sy) = (x as f64 - cx, y as f64 - cy);
        // Back into the shape's own box.
        let (lx, ly) = ((d * sx - c * sy) / det + pf.w as f64 / 2.0, (-bb * sx + a * sy) / det + pf.h as f64 / 2.0);
        let Some(geom) = officina_shapes::geom::drag_handle(&sd.geom, i, pf.w.max(1), pf.h.max(1), lx.round() as i64, ly.round() as i64) else { return false };
        if geom == sd.geom {
            return false;
        }
        self.apply("Adjust", vec![TextOp::SetShape { id: pf.id, shape: Some(officina_text::model::ShapeData { geom, ..sd }) }], Kind::Other);
        true
    }

    /// The box of the object in line at byte `at` of paragraph `b`: its
    /// page and frame (layout units, the page's content box).
    pub fn inline_box(&mut self, b: usize, at: u32) -> Option<(usize, i64, i64, i64, i64)> {
        let o = self.doc.para(b).map(|p| self.doc.attrs.get(p.attr_at(at)).clone()).filter(|a| a.deleted.is_none())?.object.filter(|o| o.float.is_none())?;
        if self.doc.para(b)?.text.get(at as usize..)?.chars().next() != Some(OBJECT_CHAR) {
            return None;
        }
        let s = self.spot(Pos::new(b, at));
        let (w, h) = (officina_text::twips(o.width as i64), officina_text::twips(o.height as i64));
        // It sits on the line's baseline: its bottom near the line's.
        let bottom = s.y + s.h;
        Some((s.page, s.x, bottom - h.min(s.h.max(h)), w, h.min(s.h.max(h))))
    }

    /// The object in line drawn at (`x`, `y`) on page `page`: its anchor.
    pub fn inline_object_at(&mut self, page: usize, x: i64, y: i64) -> Option<(usize, u32)> {
        let p = self.hit(page, x, y);
        let n = OBJECT_CHAR.len_utf8() as u32;
        [Some(p.at), p.at.checked_sub(n)].into_iter().flatten().find(|&at| self.inline_box(p.block, at).is_some_and(|(pg, bx, by, bw, bh)| pg == page && x >= bx && x < bx + bw && y >= by && y < by + bh)).map(|at| (p.block, at))
    }

    /// Moves the object in line at byte `at` of paragraph `b` to `to` (one
    /// undo step); false while changes are tracked, or if it wouldn't move.
    pub fn move_inline(&mut self, b: usize, at: u32, to: Pos) -> bool {
        let n = OBJECT_CHAR.len_utf8() as u32;
        if self.doc.tracking || self.doc.cell(b).is_some() != self.doc.cell(to.block).is_some() {
            return false;
        }
        if to.block == b && (to.at == at || to.at == at + n) {
            return false;
        }
        let Some(attr) = self.doc.para(b).filter(|p| p.text.get(at as usize..).and_then(|t| t.chars().next()) == Some(OBJECT_CHAR)).map(|p| p.attr_at(at)) else { return false };
        if self.doc.attrs.get(attr).object.is_none() || to.block >= self.blocks() || to.at > self.len(to.block) {
            return false;
        }
        let dest = if to.block == b && to.at > at { Pos::new(b, to.at - n) } else { to };
        let ops = vec![
            TextOp::Splice { block: b as u32, at, del: n, ins: Fragment::default() },
            TextOp::Splice { block: dest.block as u32, at: dest.at, del: 0, ins: Fragment { text: OBJECT_CHAR.to_string(), runs: vec![(0, attr)] } },
        ];
        self.apply("Move", ops, Kind::Other);
        self.caret = dest;
        self.anchor = dest;
        self.goal_x = None;
        true
    }

    /// Bold, italic or underline on or off, by what the caret shows.
    pub fn toggle(&mut self, which: Toggle) {
        let cur = self.format_at_caret();
        match which {
            Toggle::Bold => {
                let v = !cur.bold;
                self.format("Bold", move |a| a.bold = Some(v))
            }
            Toggle::Italic => {
                let v = !cur.italic;
                self.format("Italic", move |a| a.italic = Some(v))
            }
            Toggle::Underline => {
                let v = !cur.underline;
                self.format("Underline", move |a| a.underline = Some(v))
            }
            Toggle::Strike => {
                let v = !(cur.strike && !cur.dstrike);
                self.format("Strikethrough", move |a| (a.strike, a.dstrike) = (Some(v), Some(false)))
            }
            Toggle::DoubleStrike => {
                let v = !cur.dstrike;
                self.format("Double Strikethrough", move |a| (a.strike, a.dstrike) = (Some(v), Some(v)))
            }
            Toggle::Superscript => {
                let v = if cur.vert == VertAlign::Super { VertAlign::Baseline } else { VertAlign::Super };
                self.format("Superscript", move |a| a.vert = Some(v))
            }
            Toggle::Subscript => {
                let v = if cur.vert == VertAlign::Sub { VertAlign::Baseline } else { VertAlign::Sub };
                self.format("Subscript", move |a| a.vert = Some(v))
            }
            Toggle::SmallCaps => {
                let v = if cur.caps == Caps::Small { Caps::Normal } else { Caps::Small };
                self.format("Small Caps", move |a| a.caps = Some(v))
            }
            Toggle::AllCaps => {
                let v = if cur.caps == Caps::All { Caps::Normal } else { Caps::All };
                self.format("All Caps", move |a| a.caps = Some(v))
            }
            Toggle::Hidden => {
                let v = !cur.hidden;
                self.format("Hidden", move |a| a.hidden = Some(v))
            }
        }
    }

    /// The selection's font (None: the paragraph's).
    pub fn set_family(&mut self, family: Option<std::sync::Arc<str>>) {
        self.format("Font", move |a| a.family = family.clone());
    }

    /// The selection's size, half points.
    pub fn set_size(&mut self, half_points: u16) {
        let v = half_points.clamp(2, 3276);
        self.format("Font Size", move |a| a.size = Some(v));
    }

    /// Grow Font and Shrink Font (Ctrl+Shift+> and <): the next size of
    /// Word's list, past 72 pt by tens; `step` (Ctrl+] and [) by one point.
    pub fn grow_font(&mut self, up: bool, step: bool) {
        const SIZES: [u16; 16] = [8, 9, 10, 11, 12, 14, 16, 18, 20, 22, 24, 26, 28, 36, 48, 72];
        let cur = self.format_at_caret().size;
        let pt = cur / 2;
        let next = if step {
            if up { cur + 2 } else { cur.saturating_sub(2) }
        } else if up {
            SIZES.iter().find(|&&s| s * 2 > cur).map(|&s| s * 2).unwrap_or((pt / 10 + 1) * 20)
        } else {
            SIZES.iter().rev().find(|&&s| s * 2 < cur).map(|&s| s * 2).unwrap_or(if pt > 80 { (pt - 1) / 10 * 20 } else { 2 })
        };
        self.set_size(next.clamp(2, 3276));
    }

    /// The selection's colour (None: automatic) or highlight (None: none).
    pub fn set_color(&mut self, color: Option<u32>) {
        self.format("Font Colour", move |a| a.color = color);
    }
    pub fn set_highlight(&mut self, color: Option<u32>) {
        self.format("Highlight", move |a| a.highlight = color);
    }

    /// Letter spacing (twips) and width (percent).
    pub fn set_spacing(&mut self, twips: i16) {
        let v = twips.clamp(-MAX_SPACING, MAX_SPACING);
        self.format("Character Spacing", move |a| a.spacing = (v != 0).then_some(v));
    }
    pub fn set_scale(&mut self, percent: u16) {
        let v = percent.clamp(*SCALE_RANGE.start(), *SCALE_RANGE.end());
        self.format("Character Scale", move |a| a.scale = (v != 100).then_some(v));
    }

    /// One text effect on or off, by what the caret shows.
    pub fn toggle_effect(&mut self, bit: u8) {
        let on = self.format_at_caret().effects & bit == 0;
        let was = self.format_at_caret().effects;
        let v = if on { was | bit } else { was & !bit };
        self.format("Text Effects", move |a| a.effects = Some(v & EFFECTS));
    }

    /// Clear Formatting (Ctrl+Space): the selection's own character look
    /// and character style go, leaving what its paragraph style gives.
    pub fn clear_formatting(&mut self) {
        self.format("Clear Formatting", clear_look);
    }

    /// Change Case on the selection (or the word at the caret).
    pub fn change_case(&mut self, case: Case) -> bool {
        if !self.has_selection() {
            self.select_word_at_caret();
        }
        let (a, b) = self.selection();
        let mut ops = Vec::new();
        let mut first = true;
        for k in a.block..=b.block {
            let Some(p) = self.doc.para(k) else { continue };
            let s = if k == a.block { a.at } else { 0 } as usize;
            let e = if k == b.block { b.at as usize } else { p.text.len() };
            if s >= e {
                continue;
            }
            let old = &p.text[s..e];
            let new = recase(old, case, first && (s == 0 || p.text[..s].trim_end().ends_with(['.', '!', '?'])));
            first = false;
            if new == old {
                continue;
            }
            // Same bytes per character, so the runs keep their places.
            let runs: Vec<(u32, AttrId)> = p.spans().filter(|r| (r.1 as usize) > s && (r.0 as usize) < e).map(|r| ((r.0 as usize).max(s) as u32 - s as u32, r.2)).collect();
            ops.push(TextOp::Splice { block: k as u32, at: s as u32, del: (e - s) as u32, ins: Fragment { text: new, runs } });
        }
        if ops.is_empty() {
            return false;
        }
        self.apply("Change Case", ops, Kind::Other);
        self.anchor = a;
        self.caret = b;
        true
    }

    /// Shift+F3: UPPERCASE, then lowercase, then Capitalize Each Word.
    pub fn cycle_case(&mut self) -> bool {
        if !self.has_selection() {
            self.select_word_at_caret();
        }
        let t = self.selected_text();
        let case = if !t.chars().any(char::is_lowercase) {
            Case::Lower
        } else if !t.chars().any(char::is_uppercase) {
            Case::Upper
        } else if recase(&t, Case::Upper, false) == t {
            Case::Lower
        } else if recase(&t, Case::Title, false) == t {
            Case::Upper
        } else {
            Case::Upper
        };
        let case = if case == Case::Lower && t.chars().any(char::is_lowercase) { Case::Title } else { case };
        self.change_case(case)
    }

    /// Format Painter: picks up the caret's character look; the next
    /// selection made (or [`Editor::paint_format`]) takes it.
    pub fn pick_format(&mut self) {
        let (a, _) = self.selection();
        let at = if self.has_selection() { a.at } else { a.at.saturating_sub(1) };
        let mut look = self.doc.para(a.block).map(|p| self.doc.attrs.get(p.attr_at(at)).clone()).unwrap_or_default();
        if let Some(t) = &self.typing {
            look = t.over(&look);
        }
        self.painter = Some(only_look(&look));
    }

    /// Puts the picked look on the selection (Ctrl+Shift+V, or the end of a
    /// drag while Format Painter is on); it stays picked only for the
    /// keyboard's paste.
    pub fn paint_format(&mut self, keep: bool) -> bool {
        let Some(look) = self.painter.clone() else { return false };
        if !self.has_selection() {
            return false;
        }
        if !keep {
            self.painter = None;
        }
        self.format("Format Painter", move |a| {
            clear_look(a);
            *a = look.over(a);
        });
        true
    }

    fn select_word_at_caret(&mut self) {
        let c = self.caret;
        let Some(p) = self.doc.para(c.block) else { return };
        let t = &p.text;
        let at = (c.at as usize).min(t.len());
        let is_word = |ch: char| ch.is_alphanumeric() || ch == '\'' || ch == '’';
        let start = t[..at].char_indices().rev().take_while(|(_, ch)| is_word(*ch)).last().map_or(at, |(i, _)| i);
        let end = t[at..].char_indices().find(|(_, ch)| !is_word(*ch)).map_or(t.len(), |(i, _)| at + i);
        self.anchor = Pos::new(c.block, start as u32);
        self.caret = Pos::new(c.block, end as u32);
    }

    /// Sets the selected paragraphs' style, or changes their direct
    /// properties through `f`.
    pub fn set_paragraphs(&mut self, label: &str, style: Option<StyleId>, f: impl Fn(&mut ParaProps)) {
        let (a, b) = self.selection();
        let mut ops = Vec::new();
        for k in a.block..=b.block {
            let Some(p) = self.doc.para(k) else { continue };
            let mut props = p.props.clone();
            let st = match style {
                Some(s) => {
                    // A new style clears direct paragraph formatting (the
                    // paragraph stays in its list, cell and section).
                    props = ParaProps { list: props.list, cell: props.cell, inner: props.inner, rev: props.rev, toc: props.toc, figure_list: props.figure_list, section: props.section, ..ParaProps::default() };
                    s
                }
                None => p.style,
            };
            f(&mut props);
            if st != p.style || props != p.props {
                ops.push(TextOp::SetPara { block: k as u32, style: st, props });
            }
        }
        self.apply(label, ops, Kind::Other);
    }

    /// List numbering as the document stands (rebuilt after a change).
    pub fn numbering(&mut self) -> Rc<Numbering> {
        match &self.numbering {
            Some((r, n)) if *r == self.revision => n.clone(),
            _ => {
                let n = Rc::new(Numbering::build(&self.doc));
                self.numbering = Some((self.revision, n.clone()));
                n
            }
        }
    }

    /// The list block `b` is an item of.
    pub fn list_of(&self, b: usize) -> Option<ListRef> {
        let p = self.doc.para(b)?;
        self.doc.styles.para_format(p.style, &p.props).0.list
    }

    /// Makes the selected paragraphs items of a list of `kind`, or, when they
    /// all are already, plain paragraphs. A new list continues one of the same
    /// kind just above.
    pub fn toggle_list(&mut self, kind: ListKind) {
        let (a, b) = self.selection();
        let all = (a.block..=b.block).all(|k| self.list_of(k).is_some_and(|l| l.kind == kind));
        if all {
            self.set_paragraphs("List", None, |p| p.list = None);
            return;
        }
        let above = a.block.checked_sub(1).and_then(|k| self.list_of(k)).filter(|l| l.kind == kind);
        let id = match above {
            Some(l) => l.id,
            None => self.numbering().max_id.map_or(1, |m| m + 1),
        };
        self.set_paragraphs("List", None, move |p| {
            let level = p.list.flatten().map_or(0, |l| l.level);
            p.list = Some(Some(ListRef { id, kind, level }));
        });
    }

    /// Moves the selected list items `delta` levels deeper (negative: out);
    /// out of level 0 leaves the list. False when no paragraph is an item.
    pub fn list_level(&mut self, delta: i32) -> bool {
        let (a, b) = self.selection();
        if !(a.block..=b.block).any(|k| self.list_of(k).is_some()) {
            return false;
        }
        let items: Vec<Option<ListRef>> = (a.block..=b.block).map(|k| self.list_of(k)).collect();
        let first = a.block;
        let label = if delta > 0 { "Indent" } else { "Outdent" };
        let mut ops = Vec::new();
        for (i, l) in items.into_iter().enumerate() {
            let Some(l) = l else { continue };
            let k = first + i;
            let Some(p) = self.doc.para(k) else { continue };
            let mut props = p.props.clone();
            let lv = l.level as i32 + delta;
            props.list = if lv < 0 { if p.props.list.flatten().is_some() { None } else { Some(None) } } else { Some(Some(ListRef { level: lv.min(MAX_LIST_LEVEL as i32) as u8, ..l })) };
            if props != p.props {
                ops.push(TextOp::SetPara { block: k as u32, style: p.style, props });
            }
        }
        self.apply(label, ops, Kind::Other);
        true
    }

    /// Sets the page setup, header and footer (one undo step).
    pub fn set_page(&mut self, label: &str, page: officina_text::model::PageSetup, header: Option<officina_text::model::HeaderFooter>, footer: Option<officina_text::model::HeaderFooter>) {
        self.apply(label, vec![TextOp::SetPage { page, header, footer }], Kind::Other);
    }

    /// Which pages' header and footer `margins_text` and `set_margins` mean.
    fn margins_for(&self, which: MarginPages) -> (Option<&officina_text::model::HeaderFooter>, Option<&officina_text::model::HeaderFooter>) {
        let own = match which {
            MarginPages::All => return (self.doc.header.as_ref(), self.doc.footer.as_ref()),
            MarginPages::First => self.doc.first_page.as_ref(),
            MarginPages::Even => self.doc.even_pages.as_ref(),
        };
        own.map_or((None, None), |m| (m.header.as_ref(), m.footer.as_ref()))
    }

    /// The header's and footer's text for `which` pages, a paragraph a line
    /// (`{page}` and `{pages}` standing for the numbers).
    pub fn margins_text(&self, which: MarginPages) -> (String, String) {
        let text = |h: Option<&officina_text::model::HeaderFooter>| {
            h.map_or(String::new(), |h| if h.paras.is_empty() { h.text.clone() } else { h.paras.iter().map(|p| p.text.as_str()).collect::<Vec<_>>().join("\n") })
        };
        let (h, f) = self.margins_for(which);
        (text(h), text(f))
    }

    /// Whether the first page and the even pages have their own header and
    /// footer.
    pub fn margin_pages(&self) -> (bool, bool) {
        (self.doc.first_page.is_some(), self.doc.even_pages.is_some())
    }

    /// Sets the header and footer of `which` pages from their text (one
    /// undoable action; giving the first or even pages text turns their own
    /// on); false if nothing changed.
    pub fn set_margins(&mut self, which: MarginPages, header: &str, footer: &str) -> bool {
        let (h, f) = self.margins_for(which);
        let (h, f) = (h.cloned(), f.cloned());
        let (old_h, old_f) = self.margins_text(which);
        let h = if old_h == header { h } else { self.doc.edit_margin(h, header, false) };
        let f = if old_f == footer { f } else { self.doc.edit_margin(f, footer, true) };
        let (mut header, mut footer, mut first, mut even) = (self.doc.header.clone(), self.doc.footer.clone(), self.doc.first_page.clone(), self.doc.even_pages.clone());
        match which {
            MarginPages::All => (header, footer) = (h, f),
            MarginPages::First => first = Some(officina_text::model::Margins { header: h, footer: f }),
            MarginPages::Even => even = Some(officina_text::model::Margins { header: h, footer: f }),
        }
        self.apply_margins(header, footer, first, even)
    }

    /// Gives the first page and the even pages their own header and footer
    /// (starting blank), or takes them away; false if nothing changed.
    pub fn set_margin_pages(&mut self, first: bool, even: bool) -> bool {
        let pick = |on: bool, m: &Option<officina_text::model::Margins>| if on { Some(m.clone().unwrap_or_default()) } else { None };
        let (f, e) = (pick(first, &self.doc.first_page), pick(even, &self.doc.even_pages));
        self.apply_margins(self.doc.header.clone(), self.doc.footer.clone(), f, e)
    }

    fn apply_margins(&mut self, header: Option<officina_text::model::HeaderFooter>, footer: Option<officina_text::model::HeaderFooter>, first_page: Option<officina_text::model::Margins>, even_pages: Option<officina_text::model::Margins>) -> bool {
        if header == self.doc.header && footer == self.doc.footer && first_page == self.doc.first_page && even_pages == self.doc.even_pages {
            return false;
        }
        self.apply("Header and Footer", vec![TextOp::SetMargins { header, footer, first_page, even_pages }], Kind::Other);
        true
    }

    /// Page numbers in the footer ("Page 3 of 12", centred), on or off.
    pub fn toggle_page_numbers(&mut self) {
        let on = self.doc.footer.as_ref().is_some_and(|f| f.text.contains("{page}"));
        let footer = if on { None } else { Some(officina_text::model::HeaderFooter { text: "Page {page} of {pages}".into(), align: Align::Center, paras: Vec::new() }) };
        let (page, header) = (self.doc.page, self.doc.header.clone());
        self.set_page("Page Numbers", page, header, footer);
    }

    // ---- outline ----

    /// The document's headings in order: block, outline level (1–9) and
    /// text. Table cells and contents entries don't count.
    pub fn headings(&self) -> Vec<(usize, u8, String)> {
        (0..self.blocks()).filter_map(|k| self.heading_level(k).map(|l| (k, l, self.doc.para(k).expect("in range").text.clone()))).collect()
    }

    /// Paragraph `b`'s outline level, when it is a heading.
    pub fn heading_level(&self, b: usize) -> Option<u8> {
        let p = self.doc.para(b)?;
        if p.props.toc.is_some() || p.props.cell.is_some() {
            return None;
        }
        self.doc.styles.para_format(p.style, &p.props).0.outline_level.filter(|l| (1..=9).contains(l))
    }

    /// The blocks heading `b` heads: up to the next heading at its level or
    /// above, or the end.
    pub fn heading_span(&self, b: usize) -> std::ops::Range<usize> {
        let Some(l) = self.heading_level(b) else { return b..b + 1 };
        let end = (b + 1..self.blocks()).find(|&k| self.heading_level(k).is_some_and(|m| m <= l)).unwrap_or(self.blocks());
        b..end
    }

    /// The heading at or before the caret, if any.
    pub fn heading_at_caret(&self) -> Option<usize> {
        (0..=self.caret.block.min(self.blocks().saturating_sub(1))).rev().find(|&k| self.heading_level(k).is_some())
    }

    /// Swaps heading `b`'s part of the document with the one before
    /// (`up`) or after it at the same level. Not across a higher heading,
    /// a section break or while changes are tracked.
    pub fn move_heading(&mut self, b: usize, up: bool) -> bool {
        let Some(l) = self.heading_level(b) else { return false };
        if self.doc.tracking {
            return false;
        }
        let me = self.heading_span(b);
        let (first, second) = if up {
            let Some(s) = (0..b).rev().find(|&k| self.heading_level(k).is_some_and(|m| m <= l)) else { return false };
            if self.heading_level(s) != Some(l) {
                return false;
            }
            (s..b, me)
        } else {
            if me.end >= self.blocks() || self.heading_level(me.end) != Some(l) {
                return false;
            }
            let next = self.heading_span(me.end);
            (me, next)
        };
        if (first.start..second.end).any(|k| self.doc.para(k).is_some_and(|p| p.props.section.is_some())) {
            return false;
        }
        // Take the second part out and put it in before the first.
        let blocks: Vec<Block> = self.doc.blocks.iter_from(second.start).take(second.len()).cloned().collect();
        let ops = vec![TextOp::Remove { at: second.start as u32, n: second.len() as u32 }, TextOp::Insert { at: first.start as u32, blocks }];
        self.apply(if up { "Move Up" } else { "Move Down" }, ops, Kind::Other);
        let at = if up { first.start } else { first.start + second.len() };
        self.set_caret(Pos::new(at, 0), false);
        true
    }

    /// Raises (`deeper` false) or lowers heading `b` and the headings
    /// under it one level: to the "Heading n" style when it has one, else
    /// by the paragraph's own outline level. Not past levels 1 and 9.
    pub fn shift_heading_level(&mut self, b: usize, deeper: bool) -> bool {
        if self.heading_level(b).is_none() {
            return false;
        }
        let mut ops = Vec::new();
        for k in self.heading_span(b) {
            let Some(l) = self.heading_level(k) else { continue };
            let n = if deeper { l + 1 } else { l - 1 };
            if !(1..=9).contains(&n) {
                return false;
            }
            let p = self.doc.para(k).expect("in range");
            let mut props = p.props.clone();
            let mut style = p.style;
            let own = self.doc.styles.para_format(p.style, &ParaProps::default()).0.outline_level;
            match self.doc.styles.by_name(&format!("Heading {n}")) {
                Some(s) if props.outline_level.is_none() => style = s,
                _ if own == Some(n) => props.outline_level = None,
                _ => props.outline_level = Some(n),
            }
            ops.push(TextOp::SetPara { block: k as u32, style, props });
        }
        self.apply(if deeper { "Demote" } else { "Promote" }, ops, Kind::Other);
        true
    }

    // ---- sections ----

    /// The block starting the section the caret is in (0 for the first).
    pub fn section_start(&self, b: usize) -> usize {
        (0..=b.min(self.blocks().saturating_sub(1))).rev().find(|&k| self.doc.para(k).is_some_and(|p| p.props.section.is_some() && p.props.cell.is_none())).unwrap_or(0)
    }

    /// The settings of the section the caret is in.
    pub fn section(&self) -> Section {
        self.pages.section_at(self.caret.block)
    }

    /// Starts a new section at the caret: the paragraph splits there (unless
    /// the caret is at its start, outside the first paragraph) and the second
    /// part begins a section starting `start`, with the columns of the one
    /// it was in. In a table, nothing.
    pub fn insert_section_break(&mut self, start: SectionStart) -> bool {
        if self.doc.cell(self.caret.block).is_some() {
            return false;
        }
        let (mut ops, p) = self.delete_selection_ops();
        let cur = Section { start, ..self.section() };
        // At the start of a paragraph the break goes before it; one that
        // already starts a section changes how it starts.
        let at_start = p.at == 0 && p.block > 0;
        let b = if at_start {
            let q = self.doc.para(p.block).expect("in range");
            let mut props = q.props.clone();
            props.section = Some(cur);
            ops.push(TextOp::SetPara { block: p.block as u32, style: q.style, props });
            p.block
        } else {
            let q = self.doc.para(p.block).expect("in range");
            let (style, mut props) = (q.style, q.props.clone());
            props.section = Some(cur);
            props.rev = None;
            let id = self.doc.new_id();
            ops.push(TextOp::Split { block: p.block as u32, at: p.at, id, style, props });
            p.block + 1
        };
        self.apply("Section Break", ops, Kind::Other);
        self.set_caret(Pos::new(b, 0), false);
        true
    }

    /// The page setup of the caret's section (its own, else the document's).
    pub fn section_page(&self) -> officina_text::model::PageSetup {
        self.pages.setup_at(self.section_start(self.caret.block))
    }

    /// Changes the caret's section's page (size, orientation, margins) with
    /// `f`, one undo step. A document of one section changes its own page; in
    /// one of several, the section gets a page of its own (none again when it
    /// comes back to the document's).
    pub fn set_section_page(&mut self, label: &str, f: impl FnOnce(officina_text::model::PageSetup) -> officina_text::model::PageSetup) -> bool {
        let k = self.section_start(self.caret.block);
        let cur = self.section_page();
        let mut new = f(cur);
        new.width = new.width.clamp(1440, 63360);
        new.height = new.height.clamp(1440, 63360);
        if new == cur {
            return false;
        }
        // One section: the document's page (and the first paragraph's own, if
        // any, goes).
        let more = (1..self.blocks()).any(|j| self.doc.para(j).is_some_and(|p| p.props.cell.is_none() && p.props.section.is_some()));
        if !more {
            let mut ops = vec![TextOp::SetPage { page: new, header: self.doc.header.clone(), footer: self.doc.footer.clone() }];
            if let Some(q) = self.doc.para(0).filter(|q| q.props.section.is_some_and(|s| s.page.is_some())) {
                let mut props = q.props.clone();
                props.section = props.section.map(|s| Section { page: None, ..s });
                ops.push(TextOp::SetPara { block: 0, style: q.style, props });
            }
            self.apply(label, ops, Kind::Other);
            return true;
        }
        let Some(q) = self.doc.para(k) else { return false };
        let mut props = q.props.clone();
        let base = props.section.unwrap_or_default();
        props.section = Some(Section { page: (new != self.doc.page).then_some(new), ..base });
        let op = TextOp::SetPara { block: k as u32, style: q.style, props };
        self.apply(label, vec![op], Kind::Other);
        true
    }

    /// Sets the columns of the caret's section (`gap` twips, `rule` a line
    /// between). The first section gets its settings on the first paragraph.
    pub fn set_columns(&mut self, columns: u8, rule: bool) -> bool {
        let k = self.section_start(self.caret.block);
        let Some(q) = self.doc.para(k) else { return false };
        let old = q.props.section;
        let base = old.unwrap_or_default();
        let new = Section { columns: columns.clamp(1, MAX_COLUMNS), rule, ..base };
        if old == Some(new) || (old.is_none() && new == Section::default()) {
            return false;
        }
        let mut props = q.props.clone();
        props.section = Some(new);
        let op = TextOp::SetPara { block: k as u32, style: q.style, props };
        self.apply("Columns", vec![op], Kind::Other);
        true
    }

    // ---- tables ----

    /// The blocks of the table holding block `b`.
    pub fn table_range(&self, b: usize) -> std::ops::Range<usize> {
        let Some(t) = self.doc.cell(b).map(|c| c.table) else { return b..b };
        let same = |k: usize| self.doc.cell(k).is_some_and(|c| c.table == t);
        let (mut a, mut e) = (b, b + 1);
        while a > 0 && same(a - 1) {
            a -= 1;
        }
        while same(e) {
            e += 1;
        }
        a..e
    }

    /// The rows of the table holding block `b`, in order.
    fn table_rows(&self, b: usize) -> Vec<std::ops::Range<usize>> {
        let t = self.table_range(b);
        let mut rows = Vec::new();
        let mut k = t.start;
        while k < t.end {
            let r = self.doc.row_range(k);
            let r = k..r.end.max(k + 1);
            k = r.end;
            rows.push(r);
        }
        rows
    }

    /// The cells of the row holding `b`, and which of them holds `b`.
    fn cells_of(&self, b: usize) -> (Vec<(std::ops::Range<usize>, i64, i64)>, usize) {
        let cells = self.doc.row_cells(self.doc.row_range(b), self.pages.col_width(b));
        let k = cells.iter().position(|c| c.0.contains(&b)).unwrap_or(0);
        (cells, k)
    }

    /// An empty cell like block `like`'s (its look; its row's look but
    /// not as a header unless `like`'s row is one and `same_row`).
    fn empty_cell(&mut self, like: usize, row: u32, col: u16, width: u32) -> Block {
        let (style, mut props) = self.doc.para(like).map(|p| (p.style, p.props.clone())).unwrap_or_default();
        let old = props.cell.unwrap_or_default();
        let same_row = old.row == row;
        let row_look = officina_text::model::RowLook { header: old.row_look.header && same_row, ..old.row_look };
        props.cell = Some(CellRef { table: old.table, row, col, width: width.max(1), look: old.look, row_look, ..Default::default() });
        props.inner = None;
        props.list = None;
        let id = self.doc.new_id();
        Block::Para(Para { id, text: String::new(), runs: vec![(0, 0)], style, props })
    }

    /// Puts a table of `rows` × `cols` empty cells after the caret's paragraph,
    /// as wide as the column; the caret goes to its first cell.
    pub fn insert_table(&mut self, rows: usize, cols: usize) -> bool {
        let b = self.caret.block;
        let (rows, cols) = (rows.clamp(1, 1000), cols.clamp(1, MAX_CELLS));
        if self.doc.cell(b).is_some() {
            return false;
        }
        let table = self.doc.blocks.iter().filter_map(|x| x.as_para().and_then(|p| p.props.cell)).map(|c| c.table).max().map_or(1, |t| t.wrapping_add(1).max(1));
        let width = ((self.pages.col_width(self.caret.block) * 20 / officina_text::LU) as u32 / cols as u32).clamp(1, MAX_OBJECT_TWIPS);
        let mut blocks = Vec::with_capacity(rows * cols + 1);
        for r in 0..rows {
            for c in 0..cols {
                let id = self.doc.new_id();
                let props = ParaProps { cell: Some(CellRef { table, row: r as u32, col: c as u16, width, ..Default::default() }), space_after: Some(0), ..Default::default() };
                blocks.push(Block::Para(Para { id, text: String::new(), runs: vec![(0, 0)], style: 0, props }));
            }
        }
        if b + 1 >= self.blocks() || self.doc.cell(b + 1).is_some() {
            // Somewhere to type after the table.
            let id = self.doc.new_id();
            blocks.push(Block::Para(Para::new(id, "", 0)));
        }
        self.apply("Insert Table", vec![TextOp::Insert { at: (b + 1) as u32, blocks }], Kind::Other);
        self.set_caret(Pos::new(b + 1, 0), false);
        true
    }

    /// Adds a row of empty cells below the caret's row (cells as wide as its).
    pub fn insert_row_below(&mut self) -> bool {
        let b = self.caret.block;
        let Some(c) = self.doc.cell(b) else { return false };
        let row = self.doc.row_range(b);
        let fresh = self.table_rows(b).iter().filter_map(|r| self.doc.cell(r.start)).map(|x| x.row).max().unwrap_or(0).wrapping_add(1);
        let (cells, _) = self.cells_of(b);
        let mut blocks = Vec::new();
        for (r, _, _) in &cells {
            let cc = self.doc.cell(r.start).unwrap_or(c);
            blocks.push(self.empty_cell(r.start, fresh, cc.col, cc.width));
        }
        self.apply("Insert Row", vec![TextOp::Insert { at: row.end as u32, blocks }], Kind::Other);
        self.set_caret(Pos::new(row.end, 0), false);
        true
    }

    /// Adds a column right of the caret's: in every row the cell at the
    /// caret's place splits its width with a new empty cell after it.
    pub fn insert_column_right(&mut self) -> bool {
        self.insert_column(true)
    }

    /// A column after (`right`) or before the caret's.
    fn insert_column(&mut self, right: bool) -> bool {
        let b = self.caret.block;
        if self.doc.cell(b).is_none() {
            return false;
        }
        let (_, k) = self.cells_of(b);
        let mut ops = Vec::new();
        let mut caret = None;
        let mut shift = 0;
        for row in self.table_rows(b).into_iter().rev() {
            let cells = self.doc.row_cells(row.clone(), self.pages.col_width(row.start));
            if cells.len() >= MAX_CELLS {
                continue;
            }
            let (cell, _, _) = cells[k.min(cells.len() - 1)].clone();
            let Some(cc) = self.doc.cell(cell.start) else { continue };
            let col = (row.clone()).filter_map(|x| self.doc.cell(x)).map(|x| x.col).max().unwrap_or(0).wrapping_add(1);
            let half = (cc.width / 2).max(1);
            for x in cell.clone() {
                if let Some(p) = self.doc.para(x) {
                    let mut props = p.props.clone();
                    props.cell = props.cell.map(|c| CellRef { width: half, ..c });
                    ops.push(TextOp::SetPara { block: x as u32, style: p.style, props });
                }
            }
            let blk = self.empty_cell(cell.start, cc.row, col, (cc.width - half).max(1));
            let at = if right { cell.end } else { cell.start };
            ops.push(TextOp::Insert { at: at as u32, blocks: vec![blk] });
            if row.contains(&b) {
                caret = Some(at);
            } else if caret.is_some() {
                // A row above: its new cell comes before the caret's.
                shift += 1;
            }
        }
        if ops.is_empty() {
            return false;
        }
        self.apply(if right { "Insert Column Right" } else { "Insert Column Left" }, ops, Kind::Other);
        if let Some(c) = caret {
            self.set_caret(Pos::new(c + shift, 0), false);
        }
        true
    }

    /// Removes the caret's row (the table goes when it was the last).
    pub fn delete_row(&mut self) -> bool {
        let b = self.caret.block;
        if self.doc.cell(b).is_none() {
            return false;
        }
        let row = self.doc.row_range(b);
        let mut ops = vec![TextOp::Remove { at: row.start as u32, n: row.len() as u32 }];
        if row.len() == self.blocks() {
            let id = self.doc.new_id();
            ops.push(TextOp::Insert { at: 0, blocks: vec![Block::Para(Para::new(id, "", 0))] });
        }
        self.apply("Delete Row", ops, Kind::Other);
        let at = row.start.min(self.blocks() - 1);
        self.set_caret(Pos::new(at, 0), false);
        true
    }

    /// Removes the cell at the caret's place from every row; its width goes to
    /// the cell before it (or after, for the first).
    pub fn delete_column(&mut self) -> bool {
        let b = self.caret.block;
        if self.doc.cell(b).is_none() {
            return false;
        }
        let (_, k) = self.cells_of(b);
        let start = self.table_range(b).start;
        let mut ops = Vec::new();
        let mut removed = 0;
        for row in self.table_rows(b).into_iter().rev() {
            let cells = self.doc.row_cells(row.clone(), self.pages.col_width(row.start));
            if cells.len() == 1 {
                ops.push(TextOp::Remove { at: row.start as u32, n: row.len() as u32 });
                removed += row.len();
                continue;
            }
            let i = k.min(cells.len() - 1);
            let gone = cells[i].0.clone();
            let w = self.doc.cell(gone.start).map_or(0, |c| c.width);
            let heir = cells[if i > 0 { i - 1 } else { 1 }].0.clone();
            for x in heir {
                if let Some(p) = self.doc.para(x) {
                    let mut props = p.props.clone();
                    props.cell = props.cell.map(|c| CellRef { width: (c.width + w).min(MAX_OBJECT_TWIPS), ..c });
                    ops.push(TextOp::SetPara { block: x as u32, style: p.style, props });
                }
            }
            ops.push(TextOp::Remove { at: gone.start as u32, n: gone.len() as u32 });
            removed += gone.len();
        }
        if removed == self.blocks() {
            let id = self.doc.new_id();
            ops.push(TextOp::Insert { at: 0, blocks: vec![Block::Para(Para::new(id, "", 0))] });
        }
        self.apply("Delete Column", ops, Kind::Other);
        let at = start.min(self.blocks() - 1);
        self.set_caret(Pos::new(at, 0), false);
        true
    }

    /// Tab in a table: the next cell (Shift: the one before); from the last
    /// cell, a new row.
    pub fn next_cell(&mut self, forward: bool) {
        let b = self.caret.block;
        let mut k = b;
        if forward {
            while k + 1 < self.blocks() && self.doc.same_cell(k, k + 1) {
                k += 1;
            }
            let t = self.table_range(b);
            if k + 1 < t.end {
                self.set_caret(Pos::new(k + 1, 0), false);
            } else {
                self.insert_row_below();
            }
        } else {
            while k > 0 && self.doc.same_cell(k - 1, k) {
                k -= 1;
            }
            if k > self.table_range(b).start {
                let mut s = k - 1;
                while s > 0 && self.doc.same_cell(s - 1, s) {
                    s -= 1;
                }
                self.set_caret(Pos::new(s, 0), false);
            }
        }
    }

    // ---- table tools ----

    /// The selected cells of the caret's table as a block of rows and
    /// cells: each row's blocks, and from each the cells in the columns
    /// (by place in the row) the selection's ends are in.
    fn cell_rect(&self) -> Option<Vec<(std::ops::Range<usize>, Vec<std::ops::Range<usize>>)>> {
        let (a, b) = self.selection();
        self.doc.cell(a.block)?;
        let rows = self.table_rows(a.block);
        let t = self.table_range(a.block);
        let b = if t.contains(&b.block) { b.block } else { a.block };
        let place = |k: usize| -> Option<(usize, usize)> {
            let r = rows.iter().position(|r| r.contains(&k))?;
            let cells = cells_in(&self.doc, rows[r].clone());
            Some((r, cells.iter().position(|c| c.contains(&k)).unwrap_or(0)))
        };
        let ((r0, c0), (r1, c1)) = (place(a.block)?, place(b)?);
        let (r0, r1, c0, c1) = (r0.min(r1), r0.max(r1), c0.min(c1), c0.max(c1));
        Some(
            rows[r0..=r1]
                .iter()
                .map(|r| {
                    let cells = cells_in(&self.doc, r.clone());
                    let hi = c1.min(cells.len().saturating_sub(1));
                    (r.clone(), cells.get(c0.min(hi)..=hi).map(|c| c.to_vec()).unwrap_or_default())
                })
                .collect(),
        )
    }

    /// SetPara ops giving blocks' cells a change.
    fn retag(&self, blocks: impl IntoIterator<Item = usize>, f: impl Fn(&mut CellRef)) -> Vec<TextOp> {
        let mut ops = Vec::new();
        for k in blocks {
            let Some(p) = self.doc.para(k) else { continue };
            let Some(mut c) = p.props.cell else { continue };
            f(&mut c);
            if Some(c) != p.props.cell {
                let mut props = p.props.clone();
                props.cell = Some(c);
                ops.push(TextOp::SetPara { block: k as u32, style: p.style, props });
            }
        }
        ops
    }

    /// Changes the selected cells.
    fn change_cells(&mut self, label: &str, f: impl Fn(&mut CellRef)) -> bool {
        let Some(rect) = self.cell_rect() else { return false };
        let ops = self.retag(rect.iter().flat_map(|r| r.1.iter().flat_map(|c| c.clone())), f);
        let rev = self.revision;
        self.apply(label, ops, Kind::Other);
        self.revision != rev
    }

    /// Changes the selected rows (every cell in them).
    fn change_rows(&mut self, label: &str, f: impl Fn(&mut CellRef)) -> bool {
        let Some(rect) = self.cell_rect() else { return false };
        let ops = self.retag(rect.iter().flat_map(|r| r.0.clone()), f);
        let rev = self.revision;
        self.apply(label, ops, Kind::Other);
        self.revision != rev
    }

    /// Shading of the selected cells (`None`: no colour).
    pub fn set_cell_shading(&mut self, color: Option<u32>) -> bool {
        self.change_cells("Shading", move |c| c.look.shading = Some(color))
    }

    /// Where the text sits down the selected cells.
    pub fn set_cell_valign(&mut self, v: VAlign) -> bool {
        self.change_cells("Cell Alignment", move |c| c.look.valign = v)
    }

    /// The selected cells' padding (`None`: the table's).
    pub fn set_cell_pad(&mut self, pad: Option<CellPad>) -> bool {
        self.change_cells("Cell Margins", move |c| c.look.pad = pad.map(CellPad::bounded))
    }

    /// Rules on edges of the selected block of cells: `b` (`None`: no rule).
    pub fn set_cell_borders(&mut self, edges: CellEdges, b: Option<Border>) -> bool {
        let Some(rect) = self.cell_rect() else { return false };
        let n = rect.len();
        let mut ops = Vec::new();
        for (ri, (_, cells)) in rect.iter().enumerate() {
            let m = cells.len();
            for (ci, cell) in cells.iter().enumerate() {
                let (top, bottom, start, end) = (ri == 0, ri + 1 == n, ci == 0, ci + 1 == m);
                let [t, bo, s, e] = match edges {
                    CellEdges::All | CellEdges::None => [true; 4],
                    CellEdges::Outside => [top, bottom, start, end],
                    CellEdges::Inside => [!top, !bottom, !start, !end],
                    CellEdges::Top => [top, false, false, false],
                    CellEdges::Bottom => [false, bottom, false, false],
                    CellEdges::Start => [false, false, start, false],
                    CellEdges::End => [false, false, false, end],
                    CellEdges::InsideH => [!top, !bottom, false, false],
                    CellEdges::InsideV => [false, false, !start, !end],
                };
                let side = if edges == CellEdges::None { None } else { b };
                ops.extend(self.retag(cell.clone(), |c| {
                    let x = &mut c.look.borders;
                    for (on, v) in [(t, &mut x.top), (bo, &mut x.bottom), (s, &mut x.start), (e, &mut x.end)] {
                        if on {
                            *v = Some(side);
                        }
                    }
                }));
            }
        }
        let rev = self.revision;
        self.apply("Borders", ops, Kind::Other);
        self.revision != rev
    }

    /// The selected rows repeat at the top of each page (the table's first
    /// rows only do).
    pub fn set_header_rows(&mut self, on: bool) -> bool {
        self.change_rows("Repeat Header Rows", move |c| c.row_look.header = on)
    }

    /// The selected rows break across pages or not.
    pub fn set_cant_split(&mut self, on: bool) -> bool {
        self.change_rows("Row Can't Break", move |c| c.row_look.cant_split = on)
    }

    /// The selected rows' height in twips (0: as the text needs), at
    /// least or exactly.
    pub fn set_row_height(&mut self, height: u32, exact: bool) -> bool {
        let h = height.min(MAX_OBJECT_TWIPS).min(u16::MAX as u32) as u16;
        self.change_rows("Row Height", move |c| {
            c.row_look.height = h;
            c.row_look.exact = exact && h > 0;
        })
    }

    /// Adds a row of empty cells above the caret's row.
    pub fn insert_row_above(&mut self) -> bool {
        let b = self.caret.block;
        let Some(c) = self.doc.cell(b) else { return false };
        let row = self.doc.row_range(b);
        let fresh = self.table_rows(b).iter().filter_map(|r| self.doc.cell(r.start)).map(|x| x.row).max().unwrap_or(0).wrapping_add(1);
        let (cells, _) = self.cells_of(b);
        let mut blocks = Vec::new();
        for (r, _, _) in &cells {
            let cc = self.doc.cell(r.start).unwrap_or(c);
            let mut blk = self.empty_cell(r.start, fresh, cc.col, cc.width);
            // A row above a header row is one too.
            if let Some(p) = blk.as_para_mut() {
                if let Some(x) = p.props.cell.as_mut() {
                    x.row_look.header = cc.row_look.header;
                }
            }
            blocks.push(blk);
        }
        self.apply("Insert Row", vec![TextOp::Insert { at: row.start as u32, blocks }], Kind::Other);
        self.set_caret(Pos::new(row.start, 0), false);
        true
    }

    /// Adds a column left of the caret's.
    pub fn insert_column_left(&mut self) -> bool {
        self.insert_column(false)
    }

    /// Removes the caret's whole table.
    pub fn delete_table(&mut self) -> bool {
        let b = self.caret.block;
        if self.doc.cell(b).is_none() {
            return false;
        }
        let t = self.table_range(b);
        let mut ops = vec![TextOp::Remove { at: t.start as u32, n: t.len() as u32 }];
        if t.len() == self.blocks() {
            let id = self.doc.new_id();
            ops.push(TextOp::Insert { at: 0, blocks: vec![Block::Para(Para::new(id, "", 0))] });
        }
        self.apply("Delete Table", ops, Kind::Other);
        let at = t.start.min(self.blocks() - 1);
        self.set_caret(Pos::new(at, 0), false);
        true
    }

    /// Merge Cells: the selected cells of a row become one (as wide as
    /// they were together, their text in it); selected cells down a
    /// column become one, the ones below merged up into the top one and
    /// their text moved into it.
    pub fn merge_cells(&mut self) -> bool {
        let Some(rect) = self.cell_rect() else { return false };
        let rev = self.revision;
        if rect.iter().any(|r| r.1.len() > 1) {
            let mut ops = Vec::new();
            let mut gone = Vec::new();
            for (_, cells) in &rect {
                let Some(first) = cells.first().and_then(|c| self.doc.cell(c.start)) else { continue };
                if cells.len() < 2 {
                    continue;
                }
                let width = cells.iter().filter_map(|c| self.doc.cell(c.start)).map(|c| c.width).sum::<u32>().min(MAX_OBJECT_TWIPS);
                let span = cells.iter().filter_map(|c| self.doc.cell(c.start)).map(|c| c.span.max(1) as u32).sum::<u32>().min(MAX_CELLS as u32) as u8;
                let all = cells.first().unwrap().start..cells.last().unwrap().end;
                ops.extend(self.retag(all, |c| {
                    *c = CellRef { width, span, ..first };
                }));
                // Cells that held nothing add no empty paragraph.
                for c in &cells[1..] {
                    if c.len() == 1 && self.doc.para(c.start).is_some_and(|p| p.text.is_empty()) {
                        gone.push(c.start);
                    }
                }
            }
            gone.sort_unstable();
            for k in gone.into_iter().rev() {
                ops.push(TextOp::Remove { at: k as u32, n: 1 });
            }
            self.apply("Merge Cells", ops, Kind::Other);
        }
        // Down: in the (now single) cells of the rows, top to bottom.
        let rect = if self.revision != rev { self.cell_rect_at(rect.len()) } else { Some(rect) };
        if let Some(rect) = rect.filter(|r| r.len() > 1) {
            let top = rect[0].1.first().cloned();
            if let Some(top) = top {
                let Some(head) = self.doc.cell(top.start) else { return self.revision != rev };
                let mut ops = Vec::new();
                let mut moved = Vec::new();
                for (_, cells) in rect[1..].iter().rev() {
                    let Some(x) = cells.first() else { continue };
                    let Some(xc) = self.doc.cell(x.start) else { continue };
                    let mut keep: Vec<Block> = Vec::new();
                    for k in x.clone() {
                        if let Some(p) = self.doc.para(k).filter(|p| !p.text.is_empty() || x.len() > 1) {
                            let mut q = p.clone();
                            q.props.cell = Some(head);
                            keep.push(Block::Para(q));
                        }
                    }
                    moved.splice(0..0, keep);
                    let mut blk = self.empty_cell(x.start, xc.row, xc.col, head.width);
                    if let Some(c) = blk.as_para_mut().and_then(|p| p.props.cell.as_mut()) {
                        c.merged_up = true;
                        c.span = head.span;
                    }
                    ops.push(TextOp::Remove { at: x.start as u32, n: x.len() as u32 });
                    ops.push(TextOp::Insert { at: x.start as u32, blocks: vec![blk] });
                }
                if !moved.is_empty() {
                    ops.push(TextOp::Insert { at: top.end as u32, blocks: moved });
                }
                self.apply("Merge Cells", ops, Kind::Other);
                self.set_caret(Pos::new(top.start, 0), false);
            }
        }
        self.revision != rev
    }

    /// The cell block after a merge across: from the caret's row, `rows`
    /// rows down, the caret's cell in each.
    fn cell_rect_at(&mut self, rows: usize) -> Option<Vec<(std::ops::Range<usize>, Vec<std::ops::Range<usize>>)>> {
        let (a, _) = self.selection();
        let b = a.block.min(self.blocks() - 1);
        self.doc.cell(b)?;
        let all = self.table_rows(b);
        let r0 = all.iter().position(|r| r.contains(&b))?;
        let ci = cells_in(&self.doc, all[r0].clone()).iter().position(|c| c.contains(&b)).unwrap_or(0);
        Some(all[r0..(r0 + rows).min(all.len())].iter().map(|r| {
            let cells = cells_in(&self.doc, r.clone());
            (r.clone(), cells.get(ci.min(cells.len().saturating_sub(1))).cloned().into_iter().collect())
        }).collect())
    }

    /// Split Cell: a cell merged down comes apart into its rows' cells
    /// again; any other splits across into two, half as wide each.
    pub fn split_cell(&mut self) -> bool {
        let b = self.caret.block;
        let Some(c) = self.doc.cell(b) else { return false };
        let rows = self.table_rows(b);
        let Some(r0) = rows.iter().position(|r| r.contains(&b)) else { return false };
        let ci = cells_in(&self.doc, rows[r0].clone()).iter().position(|x| x.contains(&b)).unwrap_or(0);
        // The run of cells merged up under this one.
        let mut below = Vec::new();
        for r in &rows[r0 + 1..] {
            let cells = cells_in(&self.doc, r.clone());
            match cells.get(ci) {
                Some(x) if self.doc.cell(x.start).is_some_and(|d| d.merged_up) => below.push(x.clone()),
                _ => break,
            }
        }
        if !c.merged_up && !below.is_empty() {
            let ops = self.retag(below.into_iter().flatten(), |d| d.merged_up = false);
            self.apply("Split Cell", ops, Kind::Other);
            return true;
        }
        let (cells, k) = self.cells_of(b);
        if cells.len() >= MAX_CELLS {
            return false;
        }
        let cell = cells[k].0.clone();
        let col = rows[r0].clone().filter_map(|x| self.doc.cell(x)).map(|x| x.col).max().unwrap_or(0).wrapping_add(1);
        let half = (c.width / 2).max(1);
        let left_span = (c.span / 2).max(1);
        let mut ops = self.retag(cell.clone(), |d| {
            d.width = half;
            d.span = left_span;
        });
        let mut blk = self.empty_cell(cell.start, c.row, col, (c.width - half).max(1));
        if let Some(d) = blk.as_para_mut().and_then(|p| p.props.cell.as_mut()) {
            d.span = c.span.saturating_sub(left_span).max(1);
            d.merged_up = c.merged_up;
        }
        ops.push(TextOp::Insert { at: cell.end as u32, blocks: vec![blk] });
        self.apply("Split Cell", ops, Kind::Other);
        true
    }

    /// The caret's table's own look (the default when it has none).
    pub fn table_look_at_caret(&self) -> Option<TableLook> {
        let c = self.doc.cell(self.caret.block)?;
        Some(self.doc.tables.get(&c.table).cloned().unwrap_or_default())
    }

    /// Changes the caret's table's look.
    fn change_table(&mut self, label: &str, f: impl FnOnce(&mut TableLook)) -> bool {
        let Some(c) = self.doc.cell(self.caret.block) else { return false };
        let mut look = self.doc.tables.get(&c.table).cloned().unwrap_or_default();
        let old = look.clone();
        f(&mut look);
        if look == old && self.doc.tables.contains_key(&c.table) {
            return false;
        }
        self.apply(label, vec![TextOp::SetTable { id: c.table, look: Some(look.bounded()) }], Kind::Other);
        true
    }

    /// A table style from the gallery ([`builtin_table_styles`]) or the
    /// document's own, for the caret's table; its own borders give way to
    /// the style's. `None`: no style (plain rules all round).
    pub fn set_table_style(&mut self, name: Option<&str>) -> bool {
        let Some(c) = self.doc.cell(self.caret.block) else { return false };
        let mut ops = Vec::new();
        let name: Option<std::sync::Arc<str>> = match name {
            Some(n) if self.doc.styles.tables.contains_key(n) => Some(n.into()),
            Some(n) => {
                let Some((_, st)) = builtin_table_styles().into_iter().find(|s| s.0 == n) else { return false };
                ops.push(TextOp::SetTableStyle { name: n.into(), style: Some(st) });
                Some(n.into())
            }
            None => None,
        };
        let mut look = self.doc.tables.get(&c.table).cloned().unwrap_or_default();
        look.style = name;
        look.borders = None;
        ops.push(TextOp::SetTable { id: c.table, look: Some(look) });
        self.apply("Table Style", ops, Kind::Other);
        true
    }

    /// Which parts of its style the caret's table shows (`LOOK_*` bits).
    pub fn set_table_look_bits(&mut self, bits: u8) -> bool {
        self.change_table("Table Style Options", |t| t.look = bits & 63)
    }

    /// Where the caret's table sits across the column.
    pub fn set_table_align(&mut self, align: HAlign) -> bool {
        self.change_table("Table Alignment", |t| {
            t.align = align;
            t.indent = 0;
        })
    }

    /// The rows to work on: the selected block's, or (one cell selected)
    /// the whole table's.
    fn rows_for_sizing(&self) -> Vec<(std::ops::Range<usize>, Vec<std::ops::Range<usize>>)> {
        match self.cell_rect() {
            Some(r) if r.len() > 1 || r.iter().any(|x| x.1.len() > 1) => r,
            Some(_) => self.table_rows(self.caret.block).into_iter().map(|r| (r.clone(), cells_in(&self.doc, r))).collect(),
            None => Vec::new(),
        }
    }

    /// Distribute Columns: the cells of each selected row (or the table)
    /// share their width evenly.
    pub fn distribute_columns(&mut self) -> bool {
        let mut ops = Vec::new();
        for (_, cells) in self.rows_for_sizing() {
            let total: u32 = cells.iter().filter_map(|c| self.doc.cell(c.start)).map(|c| c.width).sum();
            let n = cells.len().max(1) as u32;
            for c in &cells {
                ops.extend(self.retag(c.clone(), |d| d.width = (total / n).max(1)));
            }
        }
        let rev = self.revision;
        self.apply("Distribute Columns", ops, Kind::Other);
        self.revision != rev
    }

    /// The laid-out height in twips of the row starting at block `b`.
    fn row_height_shown(&self, b: usize) -> Option<u32> {
        for pg in self.pages.pages() {
            if let Some(s) = pg.slices.iter().find(|s| s.block == b) {
                let cell = pg.cells.iter().find(|c| !c.inner && c.x <= s.x && s.x < c.x + c.w && c.y <= s.y && s.y < c.y + c.h)?;
                return Some((cell.h * 20 / officina_text::LU).clamp(0, u16::MAX as i64) as u32);
            }
        }
        None
    }

    /// Distribute Rows: the selected rows (or the table's) all as high as
    /// the tallest of them.
    pub fn distribute_rows(&mut self) -> bool {
        let rows = self.rows_for_sizing();
        let h = rows.iter().filter_map(|r| self.row_height_shown(r.0.start)).max().unwrap_or(0).min(u16::MAX as u32) as u16;
        if h == 0 {
            return false;
        }
        let ops = self.retag(rows.into_iter().flat_map(|r| r.0), |c| {
            c.row_look.height = h;
            c.row_look.exact = false;
        });
        let rev = self.revision;
        self.apply("Distribute Rows", ops, Kind::Other);
        self.revision != rev
    }

    /// AutoFit Window: each row as wide as the column, its cells in
    /// proportion.
    pub fn autofit_window(&mut self) -> bool {
        let b = self.caret.block;
        if self.doc.cell(b).is_none() {
            return false;
        }
        let col = (self.pages.col_width(b) * 20 / officina_text::LU).clamp(1, MAX_OBJECT_TWIPS as i64) as u64;
        let mut ops = Vec::new();
        for row in self.table_rows(b) {
            let cells = cells_in(&self.doc, row);
            let total: u64 = cells.iter().filter_map(|c| self.doc.cell(c.start)).map(|c| c.width as u64).sum::<u64>().max(1);
            for c in &cells {
                ops.extend(self.retag(c.clone(), |d| d.width = ((d.width as u64 * col / total) as u32).max(1)));
            }
        }
        let c = self.doc.cell(b).unwrap_or_default();
        let mut look = self.doc.tables.get(&c.table).cloned().unwrap_or_default();
        look.autofit = false;
        look.align = HAlign::Start;
        look.indent = 0;
        ops.push(TextOp::SetTable { id: c.table, look: Some(look) });
        self.apply("AutoFit Window", ops, Kind::Other);
        true
    }

    /// AutoFit Contents: each column as wide as its widest text (and the
    /// cells' padding), the table no wider than the column.
    pub fn autofit_contents(&mut self) -> bool {
        let b = self.caret.block;
        let Some(c) = self.doc.cell(b) else { return false };
        let col = (self.pages.col_width(b) * 20 / officina_text::LU).clamp(1, MAX_OBJECT_TWIPS as i64) as u32;
        let rows = self.table_rows(b);
        // The widest line of each column (by place in the row), in twips.
        let mut want: Vec<u32> = Vec::new();
        for row in &rows {
            for (i, cell) in cells_in(&self.doc, row.clone()).into_iter().enumerate() {
                let pad = self.doc.cell_pad(cell.start);
                let mut w = 0i64;
                for k in cell {
                    if let Some(p) = self.doc.para(k) {
                        let l = self.cache.get(&self.doc, p, officina_text::twips(MAX_OBJECT_TWIPS as i64), &*self.fonts);
                        w = w.max(l.lines.iter().map(|x| x.x.max(0) + x.width).max().unwrap_or(0));
                    }
                }
                let tw = (w * 20 / officina_text::LU) as u32 + pad.start as u32 + pad.end as u32 + 20;
                if want.len() <= i {
                    want.resize(i + 1, 0);
                }
                want[i] = want[i].max(tw.max(360));
            }
        }
        let total: u64 = want.iter().map(|&w| w as u64).sum::<u64>().max(1);
        if total > col as u64 {
            for w in &mut want {
                *w = ((*w as u64 * col as u64 / total) as u32).max(1);
            }
        }
        let mut ops = Vec::new();
        for row in rows {
            let cells = cells_in(&self.doc, row);
            let one = cells.len() == want.len();
            for (i, cell) in cells.into_iter().enumerate() {
                // Rows with cells merged across keep their widths.
                if one {
                    let w = want[i];
                    ops.extend(self.retag(cell, |d| d.width = w));
                }
            }
        }
        let mut look = self.doc.tables.get(&c.table).cloned().unwrap_or_default();
        look.autofit = true;
        ops.push(TextOp::SetTable { id: c.table, look: Some(look) });
        self.apply("AutoFit Contents", ops, Kind::Other);
        true
    }

    /// Sort: the table's rows under its header rows by the text of their
    /// cell in the caret's column (as numbers when all are), up or down.
    /// A table with cells merged down isn't sorted.
    pub fn sort_rows(&mut self, descending: bool) -> bool {
        let b = self.caret.block;
        if self.doc.cell(b).is_none() {
            return false;
        }
        let t = self.table_range(b);
        if t.clone().any(|k| self.doc.cell(k).is_some_and(|c| c.merged_up)) {
            return false;
        }
        let (_, ci) = self.cells_of(b);
        let rows: Vec<_> = self.table_rows(b).into_iter().skip_while(|r| self.doc.cell(r.start).is_some_and(|c| c.row_look.header)).collect();
        if rows.len() < 2 {
            return false;
        }
        let key = |r: &std::ops::Range<usize>| -> String {
            let cells = cells_in(&self.doc, r.clone());
            cells.get(ci).map(|c| c.clone().filter_map(|k| self.doc.para(k)).map(|p| p.text.trim().to_string()).collect::<Vec<_>>().join(" ")).unwrap_or_default()
        };
        let keys: Vec<String> = rows.iter().map(key).collect();
        let nums: Option<Vec<f64>> = keys.iter().map(|k| k.replace(',', "").parse::<f64>().ok()).collect();
        let mut order: Vec<usize> = (0..rows.len()).collect();
        match &nums {
            Some(n) => order.sort_by(|&a, &b| n[a].total_cmp(&n[b])),
            None => order.sort_by_key(|&i| keys[i].to_lowercase()),
        }
        if descending {
            order.reverse();
        }
        if order.iter().enumerate().all(|(i, &j)| i == j) {
            return false;
        }
        let first_row = self.doc.cell(rows[0].start).map_or(0, |c| c.row);
        let mut blocks = Vec::new();
        for (n, &i) in order.iter().enumerate() {
            for k in rows[i].clone() {
                if let Some(Block::Para(p)) = self.doc.blocks.get(k) {
                    let mut q = p.clone();
                    if let Some(c) = q.props.cell.as_mut() {
                        c.row = first_row.wrapping_add(n as u32);
                    }
                    blocks.push(Block::Para(q));
                } else if let Some(x) = self.doc.blocks.get(k) {
                    blocks.push(x.clone());
                }
            }
        }
        let start = rows[0].start;
        let n = rows.last().map_or(start, |r| r.end) - start;
        self.apply("Sort", vec![TextOp::Remove { at: start as u32, n: n as u32 }, TextOp::Insert { at: start as u32, blocks }], Kind::Other);
        self.set_caret(Pos::new(start, 0), false);
        true
    }

    /// Convert Text to Table: the selected paragraphs become rows, their
    /// text split at tabs into cells, as many columns as the most tabs.
    pub fn text_to_table(&mut self) -> bool {
        let (a, b) = self.selection();
        let range = a.block..b.block + 1;
        if range.clone().any(|k| self.doc.cell(k).is_some() || self.doc.para(k).is_none()) {
            return false;
        }
        let paras: Vec<Para> = range.clone().filter_map(|k| self.doc.para(k).cloned()).collect();
        let cols = paras.iter().map(|p| p.text.split('\t').count()).max().unwrap_or(1).clamp(1, MAX_CELLS);
        let table = self.doc.blocks.iter().filter_map(|x| x.as_para().and_then(|p| p.props.cell)).map(|c| c.table).max().map_or(1, |t| t.wrapping_add(1).max(1));
        let width = ((self.pages.col_width(a.block) * 20 / officina_text::LU) as u32 / cols as u32).clamp(1, MAX_OBJECT_TWIPS);
        let mut blocks = Vec::new();
        for (r, p) in paras.iter().enumerate() {
            let mut at = 0;
            let parts: Vec<&str> = p.text.splitn(cols, '\t').collect();
            for c in 0..cols {
                let part = parts.get(c).copied().unwrap_or("");
                let (text, runs) = if parts.get(c).is_some() { piece(p, at, at + part.len()) } else { (String::new(), vec![(0, p.attr_at(p.text.len() as u32))]) };
                at += part.len() + 1;
                let id = self.doc.new_id();
                let mut props = p.props.clone();
                props.list = None;
                props.section = None;
                props.space_after = Some(0);
                props.cell = Some(CellRef { table, row: r as u32, col: c as u16, width, ..Default::default() });
                blocks.push(Block::Para(Para { id, text, runs, style: p.style, props }));
            }
        }
        let mut ops = vec![TextOp::Remove { at: range.start as u32, n: range.len() as u32 }, TextOp::Insert { at: range.start as u32, blocks }];
        if range.end >= self.blocks() || self.doc.cell(range.end).is_some() {
            let id = self.doc.new_id();
            ops.push(TextOp::Insert { at: (range.start + paras.len() * cols) as u32, blocks: vec![Block::Para(Para::new(id, "", 0))] });
        }
        // A section that ended with the last paragraph ends after the table.
        let sect = paras.last().and_then(|p| p.props.section);
        self.apply("Convert to Table", ops, Kind::Other);
        if let Some(sec) = sect {
            let k = range.start + paras.len() * cols;
            if let Some(p) = self.doc.para(k) {
                let mut props = p.props.clone();
                props.section = Some(sec);
                let op = TextOp::SetPara { block: k as u32, style: p.style, props };
                self.apply("Convert to Table", vec![op], Kind::Other);
            }
        }
        self.set_caret(Pos::new(range.start, 0), false);
        true
    }

    /// Convert Table to Text: each row a paragraph, its cells' text
    /// between tabs (a cell's paragraphs joined by spaces).
    pub fn table_to_text(&mut self) -> bool {
        let b = self.caret.block;
        if self.doc.cell(b).is_none() {
            return false;
        }
        let t = self.table_range(b);
        let mut blocks = Vec::new();
        for row in self.table_rows(b) {
            let mut text = String::new();
            let mut runs: Vec<(u32, officina_text::model::AttrId)> = Vec::new();
            let first = self.doc.para(row.start).cloned();
            for (i, cell) in cells_in(&self.doc, row).into_iter().enumerate() {
                if self.doc.cell(cell.start).is_some_and(|c| c.merged_up) {
                    if i > 0 {
                        text.push('\t');
                    }
                    continue;
                }
                for (j, k) in cell.enumerate() {
                    let Some(p) = self.doc.para(k) else { continue };
                    if i > 0 && j == 0 {
                        text.push('\t');
                    } else if j > 0 {
                        text.push(' ');
                    }
                    let base = text.len() as u32;
                    for &(s, a) in &p.runs {
                        runs.push((base + s, a));
                    }
                    text.push_str(&p.text);
                }
            }
            if runs.is_empty() {
                runs.push((0, 0));
            }
            runs[0].0 = 0;
            runs.dedup_by(|x, y| x.0 == y.0 && { y.1 = x.1; true });
            let id = self.doc.new_id();
            let (style, mut props) = first.map(|p| (p.style, p.props)).unwrap_or_default();
            props.cell = None;
            props.inner = None;
            props.space_after = None;
            blocks.push(Block::Para(Para { id, text, runs, style, props }));
        }
        self.apply("Convert to Text", vec![TextOp::Remove { at: t.start as u32, n: t.len() as u32 }, TextOp::Insert { at: t.start as u32, blocks }], Kind::Other);
        self.set_caret(Pos::new(t.start, 0), false);
        true
    }

    /// Formula =SUM(ABOVE): types the sum of the numbers in the cells
    /// above the caret's, in its column up to the first that isn't one
    /// (as computed text: it doesn't update).
    pub fn insert_sum_above(&mut self) -> bool {
        let b = self.caret.block;
        if self.doc.cell(b).is_none() {
            return false;
        }
        let rows = self.table_rows(b);
        let Some(r0) = rows.iter().position(|r| r.contains(&b)) else { return false };
        let ci = cells_in(&self.doc, rows[r0].clone()).iter().position(|c| c.contains(&b)).unwrap_or(0);
        let mut sum = 0f64;
        let mut any = false;
        for r in rows[..r0].iter().rev() {
            let cells = cells_in(&self.doc, r.clone());
            let Some(c) = cells.get(ci) else { break };
            let text: String = c.clone().filter_map(|k| self.doc.para(k)).map(|p| p.text.trim().to_string()).collect::<Vec<_>>().join("");
            match text.replace(',', "").trim_start_matches(['$', '€', '£']).parse::<f64>() {
                Ok(v) if v.is_finite() => {
                    sum += v;
                    any = true;
                }
                _ if text.is_empty() && !any => continue,
                _ => break,
            }
        }
        let s = if sum.fract() == 0.0 && sum.abs() < 1e15 { format!("{}", sum as i64) } else { format!("{sum:.2}") };
        self.insert(&s)
    }

    /// The caret paragraph's format as shown (its style's under its own).
    pub fn para_format_at_caret(&self) -> ParaFormat {
        self.doc.para(self.caret.block).map(|p| self.doc.styles.para_format(p.style, &p.props).0).unwrap_or_default()
    }

    /// Increase Indent (Ctrl+M) and Decrease Indent (Ctrl+Shift+M): list
    /// items a level deeper or out; other paragraphs half an inch, never
    /// before the margin.
    pub fn indent(&mut self, more: bool) -> bool {
        if self.list_level(if more { 1 } else { -1 }) {
            return true;
        }
        let rev = self.revision;
        let step = LIST_INDENT;
        let styles = self.doc.styles.clone();
        let shown: Vec<i32> = self.selected_paras().iter().map(|(st, pp)| styles.para_format(*st, pp).0.indent_start).collect();
        let (a, _) = self.selection();
        let mut ops = Vec::new();
        for (i, cur) in shown.into_iter().enumerate() {
            let k = a.block + i;
            let Some(p) = self.doc.para(k) else { continue };
            let next = if more { (cur / step + 1) * step } else { ((cur + step - 1) / step - 1).max(0) * step };
            if next != cur {
                let mut props = p.props.clone();
                props.indent_start = Some(next);
                ops.push(TextOp::SetPara { block: k as u32, style: p.style, props });
            }
        }
        self.apply(if more { "Increase Indent" } else { "Decrease Indent" }, ops, Kind::Other);
        self.revision != rev
    }

    /// The selected paragraphs' style and direct properties, in order.
    fn selected_paras(&self) -> Vec<(StyleId, ParaProps)> {
        let (a, b) = self.selection();
        (a.block..=b.block).filter_map(|k| self.doc.para(k).map(|p| (p.style, p.props.clone()))).collect()
    }

    /// Hanging Indent (Ctrl+T, Ctrl+Shift+T back): the text half an inch
    /// further in, its first line where it was.
    pub fn hanging_indent(&mut self, more: bool) -> bool {
        let rev = self.revision;
        let styles = self.doc.styles.clone();
        self.set_paragraphs("Hanging Indent", None, move |p| {
            let (f, _) = styles.para_format(0, p);
            let hang = (-f.first_line).max(0);
            let new_hang = if more { hang + LIST_INDENT } else { (hang - LIST_INDENT).max(0) };
            let start = f.indent_start + (new_hang - hang);
            if start >= 0 {
                p.indent_start = Some(start);
                p.first_line = Some(-new_hang);
            }
        });
        self.revision != rev
    }

    /// Ctrl+Q: the paragraphs' own formatting off (their style's shows);
    /// lists, cells and sections stay.
    pub fn reset_paragraph(&mut self) {
        self.set_paragraphs("Reset Paragraph", None, |p| {
            *p = ParaProps { list: p.list, list_start: p.list_start, cell: p.cell, inner: p.inner, rev: p.rev, toc: p.toc, figure_list: p.figure_list, section: p.section, ..Default::default() };
        });
    }

    /// Line spacing (Ctrl+1, Ctrl+5, Ctrl+2: single, one and a half, double).
    pub fn set_line_spacing(&mut self, s: LineSpacing) {
        self.set_paragraphs("Line Spacing", None, move |p| p.line_spacing = Some(s));
    }

    /// Ctrl+0: twelve points before the paragraphs, or none.
    pub fn toggle_space_before(&mut self) {
        let on = self.para_format_at_caret().space_before == 0;
        self.set_paragraphs("Space Before", None, move |p| p.space_before = Some(if on { 240 } else { 0 }));
    }

    /// The paragraphs' borders and shading (`None` leaves either as it is).
    pub fn set_box(&mut self, borders: Option<ParaBorders>, shading: Option<Option<u32>>) {
        self.set_paragraphs("Borders and Shading", None, move |p| {
            if let Some(b) = borders {
                p.borders = Some(b);
            }
            if let Some(s) = shading {
                p.shading = Some(s);
            }
        });
    }

    /// Turns one border side on (in `look`) or off: 0 top, 1 bottom, 2
    /// start, 3 end, 4 between; 5 all four round, 6 none.
    pub fn toggle_border(&mut self, side: u8, look: Border) {
        let cur = self.para_format_at_caret().borders;
        let mut b = cur;
        let flip = |x: Option<Border>| if x.is_some() { None } else { Some(look) };
        match side {
            0 => b.top = flip(b.top),
            1 => b.bottom = flip(b.bottom),
            2 => b.start = flip(b.start),
            3 => b.end = flip(b.end),
            4 => b.between = flip(b.between),
            5 => b = ParaBorders { top: Some(look), bottom: Some(look), start: Some(look), end: Some(look), between: None },
            _ => b = ParaBorders::default(),
        }
        self.set_box(Some(b), None);
    }

    /// Every border side the paragraphs have, in `look` (style, width, colour).
    pub fn restyle_borders(&mut self, look: Border) {
        let cur = self.para_format_at_caret().borders;
        let re = |x: Option<Border>| x.map(|_| look);
        self.set_box(Some(ParaBorders { top: re(cur.top), bottom: re(cur.bottom), start: re(cur.start), end: re(cur.end), between: re(cur.between) }), None);
    }

    /// The paragraphs' first letter dropped (or not).
    pub fn set_drop_cap(&mut self, d: Option<DropCap>) {
        self.set_paragraphs("Drop Cap", None, move |p| p.drop_cap = Some(d));
    }

    /// The paragraphs' tab stops.
    pub fn set_tabs(&mut self, tabs: Vec<TabStop>) {
        let mut t = tabs;
        t.sort_by_key(|s| s.pos);
        t.dedup_by_key(|s| s.pos);
        t.truncate(MAX_TABS);
        self.set_paragraphs("Tabs", None, move |p| p.tabs = Some(t.clone()));
    }

    /// A tab stop at `pos` (twips from the column's start edge) on the
    /// paragraphs, or the one there moved or restyled.
    pub fn set_tab(&mut self, pos: i32, align: TabAlign, leader: Leader, from: Option<i32>) {
        let mut t = self.para_format_at_caret().tabs;
        if let Some(f) = from {
            t.retain(|s| s.pos != f);
        }
        t.retain(|s| s.pos != pos);
        t.push(TabStop { pos: pos.clamp(0, 31_680), align, leader });
        self.set_tabs(t);
    }

    /// The tab stop at `pos` off the paragraphs (or every one).
    pub fn clear_tab(&mut self, pos: Option<i32>) {
        let mut t = self.para_format_at_caret().tabs;
        match pos {
            Some(x) => t.retain(|s| s.pos != x),
            None => t.clear(),
        }
        self.set_tabs(t);
    }

    /// Indents set on the ruler (twips; any left as `None` stays).
    pub fn set_indents(&mut self, start: Option<i32>, first_line: Option<i32>, end: Option<i32>) {
        self.set_paragraphs("Indents", None, move |p| {
            if let Some(v) = start {
                p.indent_start = Some(v.clamp(-31_680, 31_680));
            }
            if let Some(v) = first_line {
                p.first_line = Some(v.clamp(-31_680, 31_680));
            }
            if let Some(v) = end {
                p.indent_end = Some(v.clamp(-31_680, 31_680));
            }
        });
    }

    /// Line numbers and hyphenation for the document.
    pub fn set_settings(&mut self, settings: Settings) {
        if settings != self.doc.settings {
            self.apply("Layout Options", vec![TextOp::SetSettings { settings }], Kind::Other);
        }
    }

    /// The sheet's colour (None: white).
    pub fn set_page_color(&mut self, color: Option<u32>) {
        let mut s = self.doc.settings.clone();
        s.page_color = color.map(|c| c & 0xff_ffff).filter(|&c| c != 0xFFFFFF);
        self.apply_page_look("Page Color", s);
    }

    /// Rules round every page (None: no border).
    pub fn set_page_borders(&mut self, borders: Option<officina_text::model::PageBorders>) {
        let mut s = self.doc.settings.clone();
        s.page_borders = borders.filter(|b| b.top.is_some() || b.bottom.is_some() || b.start.is_some() || b.end.is_some());
        self.apply_page_look("Page Borders", s);
    }

    /// Words behind the text of every page (empty words: no watermark).
    pub fn set_text_watermark(&mut self, text: &str, color: u32, diagonal: bool) {
        use officina_text::model::{Watermark, MAX_WATERMARK_TEXT};
        let t: String = text.chars().filter(|c| !c.is_control()).collect();
        let t = t.trim();
        let mut s = self.doc.settings.clone();
        s.watermark = (!t.is_empty()).then(|| Watermark::Text { text: t[..t.floor_char_boundary(MAX_WATERMARK_TEXT)].into(), font: None, color: color & 0xff_ffff, diagonal });
        self.apply_page_look("Watermark", s);
    }

    /// A picture behind the text of every page, `scale` percent of the
    /// text's width, washed out or not.
    pub fn set_picture_watermark(&mut self, img: ImageData, scale: u16, washout: bool) -> bool {
        if img.width == 0 || img.height == 0 || img.bytes.is_empty() {
            return false;
        }
        let image = self.doc.images.add(img);
        let mut s = self.doc.settings.clone();
        s.watermark = Some(officina_text::model::Watermark::Picture { image, scale: scale.clamp(10, 500), washout });
        self.apply_page_look("Watermark", s);
        true
    }

    pub fn remove_watermark(&mut self) {
        let mut s = self.doc.settings.clone();
        s.watermark = None;
        self.apply_page_look("Remove Watermark", s);
    }

    fn apply_page_look(&mut self, label: &str, settings: Settings) {
        if settings != self.doc.settings {
            self.apply(label, vec![TextOp::SetSettings { settings }], Kind::Other);
        }
    }

    pub fn toggle_line_numbers(&mut self) {
        let mut s = self.doc.settings.clone();
        s.line_numbers = if s.line_numbers.is_some() { None } else { Some(LineNumbering::default()) };
        self.set_settings(s);
    }

    pub fn toggle_hyphenation(&mut self) {
        let mut s = self.doc.settings.clone();
        s.hyphenate = !s.hyphenate;
        self.set_settings(s);
    }

    /// The caret paragraph's lines left out of line numbering (or back in).
    pub fn toggle_suppress_line_numbers(&mut self) {
        let on = !self.para_format_at_caret().line_numbers;
        self.set_paragraphs("Suppress Line Numbers", None, move |p| p.line_numbers = Some(on));
    }

    /// The selected paragraphs made a list with `def` (a gallery's
    /// pick): a new list of its own, its levels kept.
    pub fn apply_list(&mut self, kind: ListKind, def: ListDef) {
        let (a, _) = self.selection();
        // A list the caret is already in keeps its id (its look changes).
        let id = match self.list_of(a.block) {
            Some(l) => l.id,
            None => self.numbering().max_id.map_or(1, |m| m + 1).max(self.doc.styles.lists.keys().next_back().map_or(1, |m| m + 1)),
        };
        let mut ops = vec![TextOp::SetList { id, def: Some(def) }];
        let (a, b) = self.selection();
        for k in a.block..=b.block {
            let Some(p) = self.doc.para(k) else { continue };
            let mut props = p.props.clone();
            let level = self.list_of(k).map_or(0, |l| l.level);
            props.list = Some(Some(ListRef { id, kind, level }));
            if props != p.props {
                ops.push(TextOp::SetPara { block: k as u32, style: p.style, props });
            }
        }
        self.apply("List", ops, Kind::Other);
    }

    /// The caret's list item starts its level again at `n` (Restart
    /// Numbering is its level's start; Set Numbering Value any number).
    pub fn restart_numbering(&mut self, n: Option<u32>) -> bool {
        let b = self.caret.block;
        let Some(l) = self.list_of(b) else { return false };
        let start = n.unwrap_or_else(|| self.doc.styles.list_level(l).start).min(officina_text::model::MAX_LIST_START);
        let rev = self.revision;
        self.set_paragraphs("Restart Numbering", None, move |p| {
            p.list_start = Some(start);
            if p.list.is_none() {
                p.list = Some(Some(l));
            }
        });
        self.revision != rev
    }

    /// Continue Numbering: the caret's list item numbers on from the list
    /// of its kind before it.
    pub fn continue_numbering(&mut self) -> bool {
        let b = self.caret.block;
        let Some(l) = self.list_of(b) else { return false };
        let prev = (0..b).rev().filter_map(|k| self.list_of(k)).find(|x| x.kind == l.kind && x.id != l.id);
        let id = prev.map_or(l.id, |x| x.id);
        let rev = self.revision;
        // This item and the rest of its list join the one before.
        let mut ops = Vec::new();
        for k in b..self.doc.blocks.len() {
            let Some(x) = self.list_of(k) else { continue };
            if x.id != l.id {
                continue;
            }
            let Some(p) = self.doc.para(k) else { continue };
            let mut props = p.props.clone();
            props.list = Some(Some(ListRef { id, ..x }));
            if k == b {
                props.list_start = None;
            }
            if props != p.props {
                ops.push(TextOp::SetPara { block: k as u32, style: p.style, props });
            }
        }
        self.apply("Continue Numbering", ops, Kind::Other);
        self.revision != rev
    }

    /// A level of the caret's list changed (its format, label, start or
    /// indents), as Define New Multilevel List sets it.
    pub fn set_list_level(&mut self, level: u8, f: impl FnOnce(&mut ListLevel)) -> bool {
        let Some(l) = self.list_of(self.caret.block) else { return false };
        let mut def = self.doc.styles.lists.get(&l.id).cloned().unwrap_or_else(|| ListDef::builtin(l.kind));
        let Some(lv) = def.levels.get_mut(level as usize) else { return false };
        f(lv);
        *lv = lv.clone().bounded();
        let rev = self.revision;
        self.apply("Define List Level", vec![TextOp::SetList { id: l.id, def: Some(def) }], Kind::Other);
        self.revision != rev
    }

    pub fn align(&mut self, a: Align) {
        self.set_paragraphs("Align", None, move |p| p.align = Some(a));
    }

    pub fn style_named(&mut self, name: &str) {
        if let Some(s) = self.doc.styles.by_name(name) {
            self.set_paragraphs("Style", Some(s), |_| {});
        }
    }

    /// The document's paragraph styles, in its order.
    pub fn para_styles(&self) -> Vec<(StyleId, std::sync::Arc<str>)> {
        self.doc.styles.styles.iter().enumerate().filter(|(_, s)| s.kind == officina_text::model::StyleKind::Para).map(|(i, s)| (i as StyleId, s.name.clone())).collect()
    }

    /// The style of the paragraph at the caret.
    pub fn style_at_caret(&self) -> StyleId {
        self.doc.para(self.caret.block).map_or(0, |p| p.style)
    }

    /// Changes style `id` through `f` (one undo step); false if the change
    /// was refused (a name taken, a loop) or changed nothing.
    pub fn change_style(&mut self, label: &str, id: StyleId, f: impl FnOnce(&mut officina_text::model::Style)) -> bool {
        let Some(old) = self.doc.styles.styles.get(id as usize).cloned() else { return false };
        let mut s = old.clone();
        f(&mut s);
        if s == old || !self.doc.style_fits(id, &s) {
            return false;
        }
        self.apply(label, vec![TextOp::SetStyle { id, style: Some(s) }], Kind::Other);
        true
    }

    /// Paragraph `b`'s own look (what its style doesn't give it) and the
    /// characters' at the caret, as a style would hold them.
    fn look_here(&self) -> Option<(ParaProps, CharAttrs)> {
        let p = self.doc.para(self.caret.block)?;
        let pp = ParaProps { list: None, cell: None, rev: None, toc: None, section: None, ..p.props.clone() };
        let (a, _) = self.selection();
        let at = if self.has_selection() { a.at } else { self.caret.at.saturating_sub(1) };
        let x = self.doc.attrs.get(p.attr_at(at));
        let ca = CharAttrs { bold: x.bold, italic: x.italic, underline: x.underline, strike: x.strike, size: x.size, color: x.color, highlight: x.highlight, family: x.family.clone(), ..Default::default() };
        Some((pp, ca))
    }

    /// The selection's paragraphs with their own look taken off (it went
    /// into a style), keeping what places them (lists, cells, sections).
    fn shed_look_ops(&self, style: StyleId) -> Vec<TextOp> {
        let (a, b) = self.selection();
        let mut ops = Vec::new();
        for k in a.block..=b.block {
            let Some(p) = self.doc.para(k) else { continue };
            let props = ParaProps { list: p.props.list, cell: p.props.cell, inner: p.props.inner, rev: p.props.rev, toc: p.props.toc, figure_list: p.props.figure_list, section: p.props.section, ..Default::default() };
            if props != p.props || style != p.style {
                ops.push(TextOp::SetPara { block: k as u32, style, props });
            }
        }
        ops
    }

    /// The caret paragraph's style takes on how the selection looks (its
    /// paragraph settings and the characters' font, size, weight, colour);
    /// the selected paragraphs then rely on it. One undo step.
    pub fn update_style_to_match(&mut self) -> bool {
        let id = self.style_at_caret();
        let Some((pp, ca)) = self.look_here() else { return false };
        let Some(mut s) = self.doc.styles.styles.get(id as usize).cloned() else { return false };
        merge_para(&mut s.para, &pp);
        merge_chars(&mut s.chars, &ca);
        let shed = self.shed_look_ops(id);
        if !self.doc.style_fits(id, &s) || (self.doc.styles.styles.get(id as usize) == Some(&s) && shed.is_empty()) {
            return false;
        }
        let mut ops = vec![TextOp::SetStyle { id, style: Some(s) }];
        ops.extend(shed);
        self.apply("Update Style", ops, Kind::Other);
        true
    }

    /// The document's character styles, in its order.
    pub fn char_styles(&self) -> Vec<(StyleId, std::sync::Arc<str>)> {
        self.doc.styles.styles.iter().enumerate().filter(|(_, s)| s.kind == officina_text::model::StyleKind::Char).map(|(i, s)| (i as StyleId, s.name.clone())).collect()
    }

    /// The character style of the text at the caret (the selection's start).
    pub fn char_style_at_caret(&self) -> Option<StyleId> {
        let (a, _) = self.selection();
        let p = self.doc.para(a.block)?;
        let at = if self.has_selection() { a.at } else { a.at.saturating_sub(1) };
        let mut x = self.doc.attrs.get(p.attr_at(at)).clone();
        if let Some(t) = &self.typing {
            x = t.over(&x);
        }
        x.style.filter(|&s| self.doc.styles.styles.get(s as usize).is_some_and(|st| st.kind == officina_text::model::StyleKind::Char))
    }

    /// Puts the selection (or what typing gives) in character style `id`,
    /// or none; its own font, size, weight and colour give way to the
    /// style's. One undo step.
    pub fn set_char_style(&mut self, id: Option<StyleId>) {
        self.format("Character Style", move |a| {
            a.style = id;
            if id.is_some() {
                shed_chars(a);
            }
        });
    }

    /// A new character style `name` that looks as the text at the caret
    /// does; the selection takes it. One undo step; `None` if the name is
    /// empty or taken, or nothing is selected.
    pub fn new_char_style_from_selection(&mut self, name: &str) -> Option<StyleId> {
        let name = name.trim();
        if name.is_empty() || self.doc.styles.by_name(name).is_some() || !self.has_selection() {
            return None;
        }
        let id = self.doc.styles.styles.len() as StyleId;
        let (_, ca) = self.look_here()?;
        let s = officina_text::model::Style { name: name.into(), kind: officina_text::model::StyleKind::Char, parent: None, next: None, para: ParaProps::default(), chars: ca };
        if !self.doc.style_fits(id, &s) {
            return None;
        }
        let mut ops = vec![TextOp::SetStyle { id, style: Some(s) }];
        let (a, b) = self.selection();
        for k in a.block..=b.block {
            let st = if k == a.block { a.at } else { 0 };
            let en = if k == b.block { b.at } else { self.len(k) };
            if st < en {
                ops.extend(self.doc.format_ops(k, st, en, &|x: &mut CharAttrs| {
                    x.style = Some(id);
                    shed_chars(x);
                }));
            }
        }
        self.apply("New Character Style", ops, Kind::Other);
        (self.doc.styles.styles.len() as StyleId > id).then_some(id)
    }

    /// Character style `id` takes on how the text at the caret looks
    /// (direct font, size, weight, colour over the style's). One undo step.
    pub fn update_char_style_to_match(&mut self, id: StyleId) -> bool {
        let Some((_, ca)) = self.look_here() else { return false };
        let Some(mut s) = self.doc.styles.styles.get(id as usize).cloned() else { return false };
        merge_chars(&mut s.chars, &ca);
        self.change_style("Update Style", id, |x| *x = s)
    }

    /// Deletes style `id`: paragraphs of it take its base style (Normal if
    /// none), text of a character style its base (or none), styles based
    /// on it its base, styles followed by it themselves; the styles after
    /// it move down one. One undo step. `Err` says why not (Normal, or
    /// used outside the body text).
    pub fn delete_style(&mut self, id: StyleId) -> Result<(), String> {
        use officina_text::model::StyleKind;
        let Some(st) = self.doc.styles.styles.get(id as usize).cloned() else { return Err("There is no such style.".into()) };
        if id == 0 {
            return Err("Normal can't be deleted: every other style builds on it.".into());
        }
        if self.doc.style_uses(id).elsewhere {
            return Err(format!("“{}” is used in a header, footer, note, shape or tracked deletion; change those first.", st.name));
        }
        let base = st.parent;
        let mut ops = Vec::new();
        for (j, x) in self.doc.styles.styles.iter().enumerate() {
            if j != id as usize && (x.parent == Some(id) || x.next == Some(id)) {
                let mut y = x.clone();
                if y.parent == Some(id) {
                    y.parent = base;
                }
                if y.next == Some(id) {
                    y.next = None;
                }
                ops.push(TextOp::SetStyle { id: j as StyleId, style: Some(y) });
            }
        }
        for k in 0..self.doc.blocks.len() {
            let Some(p) = self.doc.para(k) else { continue };
            match st.kind {
                StyleKind::Para if p.style == id => ops.push(TextOp::SetPara { block: k as u32, style: base.unwrap_or(0), props: p.props.clone() }),
                StyleKind::Char if p.runs.iter().any(|r| self.doc.attrs.get(r.1).style == Some(id)) => {
                    let n = p.text.len() as u32;
                    ops.extend(self.doc.format_ops(k, 0, n, &|x: &mut CharAttrs| {
                        if x.style == Some(id) {
                            x.style = base;
                        }
                    }));
                }
                _ => {}
            }
        }
        ops.push(TextOp::PlaceStyle { id, style: None, stale: Vec::new() });
        let n = self.doc.styles.styles.len();
        self.apply("Delete Style", ops, Kind::Other);
        if self.doc.styles.styles.len() < n {
            Ok(())
        } else {
            Err(format!("“{}” couldn't be deleted.", st.name))
        }
    }

    /// A new paragraph style `name`, based on the caret paragraph's, that
    /// looks as the selection does; the selected paragraphs take it. One
    /// undo step; `None` if the name is empty or taken.
    pub fn new_style_from_selection(&mut self, name: &str) -> Option<StyleId> {
        let name = name.trim();
        if name.is_empty() || self.doc.styles.by_name(name).is_some() {
            return None;
        }
        let id = self.doc.styles.styles.len() as StyleId;
        let (para, chars) = self.look_here()?;
        let s = officina_text::model::Style { name: name.into(), kind: officina_text::model::StyleKind::Para, parent: Some(self.style_at_caret()), next: Some(id), para, chars };
        if !self.doc.style_fits(id, &s) {
            return None;
        }
        let mut ops = vec![TextOp::SetStyle { id, style: Some(s) }];
        ops.extend(self.shed_look_ops(id));
        self.apply("New Style", ops, Kind::Other);
        (self.doc.styles.styles.len() as StyleId > id).then_some(id)
    }

    // ---- motion ----

    fn grapheme_left(&self, p: Pos) -> Pos {
        if p.at == 0 {
            return if p.block == 0 { p } else { Pos::new(p.block - 1, self.len(p.block - 1)) };
        }
        let t = &self.text(p.block)[..p.at as usize];
        let g = t.grapheme_indices(true).next_back().map_or(0, |(i, _)| i);
        // Tombstones take no room: step over them to the character before.
        if self.tomb_at(Pos::new(p.block, g as u32)) {
            return self.grapheme_left(Pos::new(p.block, g as u32));
        }
        Pos::new(p.block, g as u32)
    }

    /// Whether a tombstone (a tracked deletion), conflict marker, or invisible `XE` index mark is at `p`.
    pub fn tomb_at(&self, p: Pos) -> bool {
        self.doc.para(p.block).is_some_and(|q| q.text[p.at.min(q.text.len() as u32) as usize..].starts_with(OBJECT_CHAR) && { let x = self.doc.attrs.get(q.attr_at(p.at)); x.deleted.is_some() || x.conflict.is_some() || x.index_entry.is_some() })
    }

    /// Left and Right on a line with right-to-left text move on screen:
    /// to the nearest caret place to that side. At the line's edge, on to
    /// the line after (or before) in the paragraph's own direction. `None`
    /// on an all left-to-right line, where moving is logical.
    fn visual_step(&mut self, c: Pos, right: bool) -> Option<Pos> {
        let (l, li) = self.line_of(c);
        let line = &l.lines[li];
        if line.visual.is_empty() {
            return None;
        }
        let text = self.text(c.block);
        let (start, end) = (line.start as usize, (line.end as usize).min(text.len()));
        let here = l.caret_x(li, c.at, text);
        let mut best: Option<(i64, u32)> = None;
        let places = text[start..end].grapheme_indices(true).map(|(i, _)| (start + i) as u32).chain([end as u32]);
        for at in places {
            if at == c.at || self.tomb_at(Pos::new(c.block, at)) {
                continue;
            }
            let x = l.caret_x(li, at, text);
            let d = if right { x - here } else { here - x };
            if d > 0 && best.is_none_or(|(bd, _)| d < bd) {
                best = Some((d, at));
            }
        }
        Some(match best {
            Some((_, at)) => Pos::new(c.block, at),
            // Past the edge: the next line in reading order, which for a
            // right-to-left paragraph is past its left edge.
            None if right != l.rtl => {
                if line.end > c.at && (line.end as usize) < text.len() {
                    // A wrapped line's end is the next line's start.
                    Pos::new(c.block, line.end)
                } else {
                    self.grapheme_right(Pos::new(c.block, line.end.max(c.at)))
                }
            }
            None => self.grapheme_left(Pos::new(c.block, line.start.min(c.at))),
        })
    }

    fn grapheme_right(&self, p: Pos) -> Pos {
        let t = self.text(p.block);
        if p.at as usize >= t.len() {
            return if p.block + 1 >= self.blocks() { p } else { Pos::new(p.block + 1, 0) };
        }
        let g = t[p.at as usize..].graphemes(true).next().map_or(0, str::len);
        if self.tomb_at(p) {
            return self.grapheme_right(Pos::new(p.block, p.at + g as u32));
        }
        Pos::new(p.block, p.at + g as u32)
    }

    fn word_left(&self, p: Pos) -> Pos {
        if p.at == 0 {
            return self.grapheme_left(p);
        }
        let t = &self.text(p.block)[..p.at as usize];
        let mut at = 0;
        for (i, w) in t.split_word_bound_indices().rev() {
            if w.chars().any(|c| !c.is_whitespace()) {
                at = i;
                break;
            }
        }
        Pos::new(p.block, at as u32)
    }

    fn word_right(&self, p: Pos) -> Pos {
        let t = self.text(p.block);
        if p.at as usize >= t.len() {
            return self.grapheme_right(p);
        }
        let mut at = t.len();
        let mut seen = false;
        for (i, w) in t[p.at as usize..].split_word_bound_indices() {
            let blank = w.chars().all(char::is_whitespace);
            if seen && !blank {
                at = p.at as usize + i;
                break;
            }
            if !blank {
                seen = true;
            }
        }
        Pos::new(p.block, at as u32)
    }

    /// The line holding the caret position `p` (a position at a soft break
    /// belongs to the next line).
    pub fn line_of(&mut self, p: Pos) -> (Rc<ParaLayout>, usize) {
        let l = self.layout(p.block);
        let li = l.line_of(p.at);
        (l, li)
    }

    /// x of byte `at` in line `line`, from the column's left.
    pub fn x_in_line(&self, block: usize, l: &ParaLayout, line: &Line, at: u32) -> i64 {
        // A line with right-to-left text: its visual order (bidi).
        if !line.visual.is_empty() {
            if let Some(li) = l.lines.iter().position(|x| std::ptr::eq(x, line)) {
                return l.caret_x(li, at, self.text(block));
            }
        }
        let t = self.text(block).as_bytes();
        let mut x = line.x;
        for g in &l.glyphs[line.glyphs.clone()] {
            if g.cluster >= at {
                break;
            }
            x += g.adv;
            if line.space_extra != 0 && t.get(g.cluster as usize) == Some(&b' ') {
                x += line.space_extra;
            }
        }
        x
    }

    /// The position in line `li` of `block` nearest x.
    pub fn at_x(&mut self, block: usize, li: usize, x: i64) -> Pos {
        let l = self.layout(block);
        let Some(line) = l.lines.get(li) else { return Pos::new(block, 0) };
        let t = self.text(block);
        // The last place the caret can sit on this line: its end, but before a
        // break character or (on a wrapped line) before the space it hangs.
        let last_line = li + 1 == l.lines.len();
        let mut end = line.end;
        if !last_line && end > line.start {
            let prev = t[..end as usize].chars().next_back().map_or(0, char::len_utf8) as u32;
            end -= prev;
        } else if last_line && end > line.start && t[..end as usize].ends_with(['\u{2028}', '\n']) {
            end -= 3.min(t[..end as usize].chars().next_back().map_or(0, char::len_utf8) as u32);
        }
        if let Some(at) = l.hit_x(li, x, t) {
            return Pos::new(block, at.min(end).max(line.start));
        }
        let mut gx = line.x;
        let mut best = line.start;
        if x <= gx {
            return Pos::new(block, best);
        }
        let bytes = t.as_bytes();
        let gl = &l.glyphs[line.glyphs.clone()];
        let mut i = 0;
        while i < gl.len() {
            // A cluster's glyphs together (ligatures, marks).
            let c = gl[i].cluster;
            let mut w = 0;
            while i < gl.len() && gl[i].cluster == c {
                w += gl[i].adv;
                i += 1;
            }
            if line.space_extra != 0 && bytes.get(c as usize) == Some(&b' ') {
                w += line.space_extra;
            }
            if c >= end {
                break;
            }
            if x < gx + w / 2 {
                return Pos::new(block, c);
            }
            gx += w;
            best = if i < gl.len() { gl[i].cluster } else { end };
        }
        Pos::new(block, best.min(end).max(line.start))
    }

    /// Moves the caret, extending the selection or not. `page_h` is how far
    /// Page Up and Down go, in layout units.
    pub fn move_caret(&mut self, m: Motion, extend: bool, page_h: i64) {
        let collapse = !extend && self.has_selection();
        let (a, b) = self.selection();
        let c = self.caret;
        let keep_goal = matches!(m, Motion::Up | Motion::Down | Motion::PageUp | Motion::PageDown);
        let goal = if keep_goal { self.goal_x } else { None };
        let to = match m {
            Motion::Left if collapse => a,
            Motion::Right if collapse => b,
            Motion::Left => self.visual_step(c, false).unwrap_or_else(|| self.grapheme_left(c)),
            Motion::Right => self.visual_step(c, true).unwrap_or_else(|| self.grapheme_right(c)),
            Motion::WordLeft => self.word_left(c),
            Motion::WordRight => self.word_right(c),
            Motion::LineStart | Motion::LineEnd => {
                let (l, li) = self.line_of(c);
                let x = if m == Motion::LineStart { i64::MIN } else { i64::MAX };
                let _ = l;
                self.at_x(c.block, li, x)
            }
            Motion::DocStart => Pos::default(),
            Motion::DocEnd => {
                let k = self.blocks() - 1;
                Pos::new(k, self.len(k))
            }
            Motion::Up | Motion::Down | Motion::PageUp | Motion::PageDown => {
                let (l, li) = self.line_of(c);
                let x = goal.unwrap_or_else(|| self.x_in_line(c.block, &l, &l.lines[li], c.at));
                let down = matches!(m, Motion::Down | Motion::PageDown);
                let mut left = if matches!(m, Motion::PageUp | Motion::PageDown) { page_h.max(1) } else { 1 };
                let (mut blk, mut ln) = (c.block, li);
                loop {
                    let next = self.step_line(blk, ln, down);
                    let Some((nb, nl)) = next else { break };
                    blk = nb;
                    ln = nl;
                    left -= self.layout(blk).lines[ln].height.max(1);
                    if left <= 0 {
                        break;
                    }
                }
                if (blk, ln) == (c.block, li) {
                    // First or last line: to the document's edge.
                    if down {
                        Pos::new(blk, self.len(blk))
                    } else {
                        Pos::new(blk, 0)
                    }
                } else {
                    let p = self.at_x(blk, ln, x);
                    self.caret = p;
                    if !extend {
                        self.anchor = p;
                    }
                    self.goal_x = Some(x);
                    self.typing = None;
                    self.last = Kind::Other;
                    return;
                }
            }
        };
        self.set_caret(to, extend);
    }

    /// The line above or below line `ln` of `blk`, moving through a table by
    /// cells: down from a cell's last line goes to the cell below.
    fn step_line(&mut self, blk: usize, ln: usize, down: bool) -> Option<(usize, usize)> {
        let lines = |e: &mut Editor, b: usize| e.layout(b).lines.len();
        let last_line = |e: &mut Editor, b: usize| (b, lines(e, b).saturating_sub(1));
        let n = self.blocks();
        if down && ln + 1 < lines(self, blk) {
            return Some((blk, ln + 1));
        }
        if !down && ln > 0 {
            return Some((blk, ln - 1));
        }
        let near = if down { blk + 1 } else { blk.wrapping_sub(1) };
        if near < n && self.doc.cell(blk).is_some() && self.doc.same_cell(blk, near) {
            return Some(if down { (near, 0) } else { last_line(self, near) });
        }
        let Some(c) = self.doc.cell(blk) else {
            if near >= n {
                return None;
            }
            if !down && self.doc.cell(near).is_some() {
                // Into a table from below: its last row's first cell.
                let cells = self.doc.row_cells(self.doc.row_range(near), self.pages.col_width(near));
                return Some(last_line(self, cells[0].0.end - 1));
            }
            return Some(if down { (near, 0) } else { last_line(self, near) });
        };
        let row = self.doc.row_range(blk);
        let cells = self.doc.row_cells(row.clone(), self.pages.col_width(row.start));
        let k = cells.iter().position(|x| x.0.contains(&blk)).unwrap_or(0);
        let beyond = if down { row.end } else { row.start.wrapping_sub(1) };
        if beyond >= n {
            return None;
        }
        if self.doc.cell(beyond).is_some_and(|d| d.table == c.table) {
            let other = self.doc.row_cells(self.doc.row_range(beyond), self.pages.col_width(beyond));
            let cell = other[k.min(other.len() - 1)].0.clone();
            return Some(if down { (cell.start, 0) } else { last_line(self, cell.end - 1) });
        }
        Some(if down { (beyond, 0) } else { last_line(self, beyond) })
    }

    // ---- geometry ----

    /// Paginates (synchronously) until the page holding `p` is laid out.
    pub fn ensure_paginated(&mut self, p: Pos, li: usize) {
        while !self.pages.done() {
            let last = self.pages.pages().last().map(|pg| pg.start);
            if last.is_some_and(|s| (s.block, s.line) > (p.block, li)) {
                break;
            }
            self.pages.run(&self.doc, &mut self.cache, &*self.fonts, 4);
        }
    }

    /// Where position `p` is drawn.
    pub fn spot(&mut self, p: Pos) -> Spot {
        let p = self.clamp(p);
        let (l, li) = self.line_of(p);
        self.ensure_paginated(p, li);
        let page = self.pages.page_of(p.block, li);
        let mut y = 0;
        let mut x0 = self.doc.block_box(p.block, self.pages.col_width(p.block)).0;
        if let Some(pg) = self.pages.pages().get(page) {
            if let Some(s) = pg.slices.iter().find(|s| s.block == p.block && s.lines.contains(&li)) {
                y = s.y + l.lines[s.lines.start..li].iter().map(|x| x.height).sum::<i64>();
                x0 = s.x;
            }
        }
        let line = &l.lines[li];
        Spot { page, x: x0 + self.x_in_line(p.block, &l, line, p.at), y: y + line.skip, h: line.height - line.skip }
    }

    /// The position nearest (x, y) on page `page` (layout units from its
    /// content box).
    pub fn hit(&mut self, page: usize, x: i64, y: i64) -> Pos {
        let Some(pg) = self.pages.pages().get(page).cloned() else {
            let k = self.blocks() - 1;
            return Pos::new(k, self.len(k));
        };
        // A floating picture there (the topmost): its anchor.
        if let Some(f) = pg.floats.iter().rev().filter(|f| f.wrap() != officina_text::model::Wrap::Behind).find(|f| x >= f.x && x < f.x + f.w && y >= f.y && y < f.y + f.h) {
            return Pos::new(f.block, f.at);
        }
        // The slice and line at y (above the first: its first line; below
        // the last: the last line).
        let mut target = None;
        let pad = officina_text::twips(officina_text::model::CELL_PAD as i64);
        'outer: for s in &pg.slices {
            if self.doc.cell(s.block).is_some() && (x < s.x - pad || x >= s.x + s.w + pad) {
                // Another column of the table.
                continue;
            }
            if self.doc.cell(s.block).is_none() && (x < s.x - COL_SLOP || x >= s.x + s.w + COL_SLOP) && pg.slices.iter().any(|t| t.x != s.x && self.doc.cell(t.block).is_none() && x >= t.x - COL_SLOP && x < t.x + t.w + COL_SLOP) {
                // Another text column holds x.
                continue;
            }
            let l = self.layout(s.block);
            let mut yy = s.y;
            for li in s.lines.clone() {
                let h = l.lines[li].height;
                if target.is_none() || y >= yy {
                    target = Some((s.block, li, s.x));
                }
                if y < yy + h {
                    break 'outer;
                }
                yy += h;
            }
        }
        let Some((b, li, sx)) = target else { return Pos::default() };
        self.at_x(b, li, x - sx)
    }

    // ---- keys ----

    /// Handles a key. `page_h` is how far Page Up/Down move (layout units).
    pub fn key(&mut self, key: pergola::event::Key, m: pergola::event::Modifiers, chars: &str, page_h: i64) -> Outcome {
        use pergola::event::Key;
        let cmd = m.ctrl || m.meta;
        let moved = |e: &mut Editor, mo: Motion| {
            e.move_caret(mo, m.shift, page_h);
            Outcome::Moved
        };
        let edited = |b: bool| if b { Outcome::Edited } else { Outcome::Ignored };
        match key {
            Key::Char if cmd => match chars.to_ascii_lowercase().as_str() {
                "a" if !m.shift => {
                    self.select_all();
                    Outcome::Moved
                }
                "c" if !m.shift && self.has_selection() => Outcome::Copy(self.selected_text()),
                "x" => self.cut().map_or(Outcome::Ignored, Outcome::Copy),
                "v" if !m.shift => Outcome::Paste,
                "f" | "h" if !m.shift => Outcome::Find,
                "z" if m.shift => edited(self.redo()),
                "z" => edited(self.undo()),
                "y" => edited(self.redo()),
                "b" => {
                    self.toggle(Toggle::Bold);
                    Outcome::Edited
                }
                "i" => {
                    self.toggle(Toggle::Italic);
                    Outcome::Edited
                }
                "u" => {
                    self.toggle(Toggle::Underline);
                    Outcome::Edited
                }
                "l" => {
                    self.align(Align::Start);
                    Outcome::Edited
                }
                "e" => {
                    self.align(Align::Center);
                    Outcome::Edited
                }
                "r" => {
                    self.align(Align::End);
                    Outcome::Edited
                }
                "j" => {
                    self.align(Align::Justify);
                    Outcome::Edited
                }
                // Word's character keys.
                ">" | "." if m.shift => {
                    self.grow_font(true, false);
                    Outcome::Edited
                }
                "<" | "," if m.shift => {
                    self.grow_font(false, false);
                    Outcome::Edited
                }
                "]" => {
                    self.grow_font(true, true);
                    Outcome::Edited
                }
                "[" => {
                    self.grow_font(false, true);
                    Outcome::Edited
                }
                "+" | "=" if m.shift => {
                    self.toggle(Toggle::Superscript);
                    Outcome::Edited
                }
                "=" => {
                    self.toggle(Toggle::Subscript);
                    Outcome::Edited
                }
                " " => {
                    self.clear_formatting();
                    Outcome::Edited
                }
                "d" if !m.shift => Outcome::Font,
                "d" => {
                    self.toggle(Toggle::DoubleStrike);
                    Outcome::Edited
                }
                "a" if m.shift => {
                    self.toggle(Toggle::AllCaps);
                    Outcome::Edited
                }
                "k" if !m.shift => Outcome::Hyperlink,
                "k" if m.shift => {
                    self.toggle(Toggle::SmallCaps);
                    Outcome::Edited
                }
                "h" if m.shift => {
                    self.toggle(Toggle::Hidden);
                    Outcome::Edited
                }
                "c" if m.shift => {
                    self.pick_format();
                    Outcome::Moved
                }
                "v" if m.shift => edited(self.paint_format(true)),
                "7" | "&" if m.shift => {
                    self.toggle_list(ListKind::Numbered);
                    Outcome::Edited
                }
                "8" | "*" if m.shift => {
                    self.toggle_list(ListKind::Bullet);
                    Outcome::Edited
                }
                // Word's paragraph keys.
                "n" if m.shift => {
                    self.style_named("Normal");
                    Outcome::Edited
                }
                d @ ("1" | "2" | "3") if m.alt => {
                    self.style_named(&format!("Heading {d}"));
                    Outcome::Edited
                }
                "1" => {
                    self.set_line_spacing(LineSpacing::Multiple(100));
                    Outcome::Edited
                }
                "5" => {
                    self.set_line_spacing(LineSpacing::Multiple(150));
                    Outcome::Edited
                }
                "2" => {
                    self.set_line_spacing(LineSpacing::Multiple(200));
                    Outcome::Edited
                }
                "0" => {
                    self.toggle_space_before();
                    Outcome::Edited
                }
                "m" => edited(self.indent(!m.shift)),
                "t" => edited(self.hanging_indent(!m.shift)),
                "q" => {
                    self.reset_paragraph();
                    Outcome::Edited
                }
                _ => Outcome::Ignored,
            },
            Key::Char if !cmd && m.alt && chars == "=" => Outcome::Equation,
            Key::Char => edited(self.insert(chars)),
            // Tab in a list item (at its start, or over several paragraphs)
            // changes its level; elsewhere it types a tab.
            Key::Tab if !cmd && self.doc.cell(self.caret.block).is_some() => {
                self.next_cell(!m.shift);
                Outcome::Moved
            }
            Key::Tab if !cmd && (self.caret.at == 0 || self.selection().0.block != self.selection().1.block) && self.list_of(self.caret.block).is_some() => edited(self.list_level(if m.shift { -1 } else { 1 })),
            Key::Tab if !cmd && m.shift => Outcome::Ignored,
            Key::Tab if !cmd => edited(self.insert("\t")),
            Key::Enter if cmd && m.shift => edited(self.column_break()),
            Key::Enter if cmd => edited(self.page_break()),
            Key::Enter if m.shift => edited(self.insert("\u{2028}")),
            Key::F(3) if m.shift => edited(self.cycle_case()),
            Key::Enter => {
                self.new_paragraph();
                Outcome::Edited
            }
            Key::Backspace => edited(self.backspace(cmd || m.alt)),
            Key::Delete => edited(self.delete_forward(cmd || m.alt)),
            Key::Left => moved(self, if cmd || m.alt { Motion::WordLeft } else { Motion::Left }),
            Key::Right => moved(self, if cmd || m.alt { Motion::WordRight } else { Motion::Right }),
            Key::Up => moved(self, Motion::Up),
            Key::Down => moved(self, Motion::Down),
            Key::Home => moved(self, if cmd { Motion::DocStart } else { Motion::LineStart }),
            Key::End => moved(self, if cmd { Motion::DocEnd } else { Motion::LineEnd }),
            Key::PageUp => moved(self, Motion::PageUp),
            Key::PageDown => moved(self, Motion::PageDown),
            _ => Outcome::Ignored,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toggle {
    Bold,
    Italic,
    Underline,
    Strike,
    DoubleStrike,
    Superscript,
    Subscript,
    SmallCaps,
    AllCaps,
    Hidden,
}

/// Change Case's choices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Case {
    /// The first letter of each sentence a capital, the rest small.
    Sentence,
    Lower,
    Upper,
    /// Capitalize Each Word.
    Title,
    /// tOGGLE cASE.
    Toggle,
}

/// `text` in `case`, each character changed only where its other case is
/// one character of the same length (so byte places hold). `starts`: the
/// text starts a sentence.
pub fn recase(text: &str, case: Case, starts: bool) -> String {
    let one = |c: char, up: bool| {
        let mut m: Box<dyn Iterator<Item = char>> = if up { Box::new(c.to_uppercase()) } else { Box::new(c.to_lowercase()) };
        match (m.next(), m.next()) {
            (Some(x), None) if x.len_utf8() == c.len_utf8() => x,
            _ => c,
        }
    };
    let mut out = String::with_capacity(text.len());
    let mut word_start = true;
    let mut sentence_start = starts;
    for c in text.chars() {
        let x = match case {
            Case::Lower => one(c, false),
            Case::Upper => one(c, true),
            Case::Toggle => one(c, !c.is_uppercase()),
            Case::Title => one(c, word_start),
            Case::Sentence => one(c, sentence_start && c.is_alphabetic()),
        };
        if c.is_alphabetic() {
            sentence_start = false;
        }
        if matches!(c, '.' | '!' | '?') {
            sentence_start = true;
        }
        word_start = !(c.is_alphanumeric() || c == '\'' || c == '’');
        out.push(x);
    }
    out
}

/// A run's own character look (what Clear Formatting takes off and Format
/// Painter carries), the rest of its attributes left.
fn clear_look(a: &mut CharAttrs) {
    (a.bold, a.italic, a.underline, a.strike, a.size, a.color, a.highlight, a.family, a.style, a.vert) = (None, None, None, None, None, None, None, None, None, None);
    (a.caps, a.hidden, a.dstrike, a.spacing, a.scale, a.effects) = (None, None, None, None, None, None);
}

fn only_look(a: &CharAttrs) -> CharAttrs {
    CharAttrs { bold: a.bold, italic: a.italic, underline: a.underline, strike: a.strike, size: a.size, color: a.color, highlight: a.highlight, family: a.family.clone(), style: a.style, vert: a.vert, caps: a.caps, hidden: a.hidden, dstrike: a.dstrike, spacing: a.spacing, scale: a.scale, effects: a.effects, ..Default::default() }
}

/// Edges of a block of cells that Borders sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellEdges {
    All,
    None,
    Outside,
    Inside,
    InsideH,
    InsideV,
    Top,
    Bottom,
    Start,
    End,
}

/// The cells of `row`: their blocks.
fn cells_in(doc: &TextDoc, row: std::ops::Range<usize>) -> Vec<std::ops::Range<usize>> {
    let mut out: Vec<std::ops::Range<usize>> = Vec::new();
    for k in row {
        match out.last_mut() {
            Some(r) if doc.same_cell(r.start, k) => r.end = k + 1,
            _ => out.push(k..k + 1),
        }
    }
    out
}

/// Bytes `s..e` of paragraph `p`: its text and runs from there.
fn piece(p: &Para, s: usize, e: usize) -> (String, Vec<(u32, officina_text::model::AttrId)>) {
    let e = e.min(p.text.len());
    let s = s.min(e);
    let mut runs = vec![(0, p.attr_at(s as u32))];
    for &(at, a) in &p.runs {
        let at = at as usize;
        if at > s && at < e {
            runs.push(((at - s) as u32, a));
        }
    }
    (p.text.get(s..e).unwrap_or("").to_string(), runs)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use officina_text::layout::FixedFonts;
    use pergola::event::{Key, Modifiers};

    fn ed(paras: &[&str]) -> Editor {
        let mut d = TextDoc::new();
        d.blocks.remove(0);
        for p in paras {
            d.push_para(p, 0, vec![]);
        }
        Editor::new(d, Rc::new(FixedFonts))
    }
    fn texts(e: &Editor) -> Vec<String> {
        e.doc.blocks.iter().map(|b| b.as_para().unwrap().text.clone()).collect()
    }
    const NO: Modifiers = Modifiers { shift: false, ctrl: false, alt: false, meta: false };
    const SHIFT: Modifiers = Modifiers { shift: true, ctrl: false, alt: false, meta: false };
    const CTRL: Modifiers = Modifiers { shift: false, ctrl: true, alt: false, meta: false };
    const CTRL_SHIFT: Modifiers = Modifiers { shift: true, ctrl: true, alt: false, meta: false };

    /// Arrow keys on a line with right-to-left text move on screen: each
    /// Right press is further right, every caret place is visited once, and
    /// Left comes back the same way; past the edge, the next paragraph.
    #[test]
    fn arrows_move_visually_across_directions() {
        let text = "ab \u{5E9}\u{5DC}\u{5D5}\u{5DD} cd";
        let mut e = ed(&[text, "next"]);
        let x = |e: &mut Editor| {
            let c = e.caret;
            let (l, li) = e.line_of(c);
            e.x_in_line(c.block, &l, &l.lines[li], c.at)
        };
        e.set_caret(Pos::new(0, 0), false);
        let mut seen = vec![(x(&mut e), e.caret.at)];
        for _ in 0..20 {
            e.key(Key::Right, NO, "", 0);
            if e.caret.block != 0 {
                break;
            }
            let now = (x(&mut e), e.caret.at);
            assert!(now.0 > seen.last().unwrap().0, "{seen:?} then {now:?}");
            seen.push(now);
        }
        assert_eq!(e.caret, Pos::new(1, 0), "past the right edge: the next paragraph");
        let mut places: Vec<u32> = seen.iter().map(|s| s.1).collect();
        places.sort();
        places.dedup();
        assert!(places.len() >= text.chars().count(), "each place once: {seen:?}");
        // A right-to-left paragraph starts at the right: Left reads on.
        let mut r = ed(&["\u{5E9}\u{5DC}\u{5D5}\u{5DD}"]);
        r.set_caret(Pos::new(0, 0), false);
        r.key(Key::Left, NO, "", 0);
        assert_eq!(r.caret.at, 2, "one Hebrew letter on (two bytes)");
        r.key(Key::Right, NO, "", 0);
        assert_eq!(r.caret.at, 0);
        // And back: Left retraces the same places.
        e.set_caret(Pos::new(0, seen.last().unwrap().1), false);
        for want in seen.iter().rev().skip(1) {
            e.key(Key::Left, NO, "", 0);
            assert_eq!(e.caret.at, want.1, "{seen:?}");
        }
    }

    fn typ(e: &mut Editor, s: &str) {
        for c in s.chars() {
            e.key(Key::Char, NO, &c.to_string(), 0);
        }
    }

    struct Teh;
    impl Checker for Teh {
        fn misspelled(&self, text: &str) -> Vec<(u32, u32)> {
            text.match_indices("teh").map(|(i, m)| (i as u32, (i + m.len()) as u32)).collect()
        }
    }

    #[test]
    fn outline_moves_and_shifts_headings() {
        let mut d = TextDoc::new();
        d.blocks.remove(0);
        let (h1, h2) = (d.styles.by_name("Heading 1").unwrap(), d.styles.by_name("Heading 2").unwrap());
        d.push_para("Intro", 0, vec![]);
        d.push_para("A", h1, vec![]);
        d.push_para("a text", 0, vec![]);
        d.push_para("A.1", h2, vec![]);
        d.push_para("a1 text", 0, vec![]);
        d.push_para("B", h1, vec![]);
        d.push_para("b text", 0, vec![]);
        let mut e = Editor::new(d, Rc::new(FixedFonts));
        e.start_log();
        assert_eq!(e.headings().iter().map(|h| (h.0, h.1)).collect::<Vec<_>>(), vec![(1, 1), (3, 2), (5, 1)]);
        assert_eq!(e.heading_span(1), 1..5);
        assert_eq!(e.heading_span(3), 3..5);
        e.set_caret(Pos::new(4, 2), false);
        assert_eq!(e.heading_at_caret(), Some(3));
        // A.1 has no sibling; B moves above A with its text.
        assert!(!e.move_heading(3, true) && !e.move_heading(3, false));
        assert!(!e.move_heading(1, true));
        assert!(e.move_heading(5, true));
        assert_eq!(texts(&e), ["Intro", "B", "b text", "A", "a text", "A.1", "a1 text"]);
        assert_eq!(e.caret.block, 1);
        assert!(e.move_heading(1, false));
        assert_eq!(texts(&e), ["Intro", "A", "a text", "A.1", "a1 text", "B", "b text"]);
        assert_eq!(e.caret.block, 5);
        // Demoting A takes A.1 with it; level 3 has its style, 4 is direct.
        assert!(e.shift_heading_level(1, true));
        assert_eq!(e.headings().iter().map(|h| h.1).collect::<Vec<_>>(), vec![2, 3, 1]);
        assert_eq!(e.doc.para(1).unwrap().style, h2);
        assert!(e.shift_heading_level(1, true));
        assert_eq!(e.headings().iter().map(|h| h.1).collect::<Vec<_>>(), vec![3, 4, 1]);
        assert_eq!(e.doc.para(3).unwrap().props.outline_level, Some(4));
        assert!(e.shift_heading_level(3, false));
        assert_eq!(e.doc.para(3).unwrap().props.outline_level, None, "back to its style's own level");
        assert!(!e.shift_heading_level(5, false), "not above level 1");
        assert!(!e.shift_heading_level(0, true), "not a heading");
        while e.undo() {}
        assert_eq!(e.headings().iter().map(|h| h.1).collect::<Vec<_>>(), vec![1, 2, 1]);
        // A section break inside stops a move.
        e.set_caret(Pos::new(6, 0), false);
        assert!(e.insert_section_break(SectionStart::NextPage));
        assert!(!e.move_heading(5, true));
    }

    #[test]
    fn section_breaks_and_columns_undo_and_hit() {
        let paras: Vec<String> = (0..60).map(|i| format!("{i} {}", "words in a column ".repeat(6))).collect();
        let refs: Vec<&str> = paras.iter().map(|s| s.as_str()).collect();
        let mut e = ed(&refs);
        e.start_log();
        assert!(e.paginate(Duration::from_secs(10)));
        let before = e.pages.pages().len();
        // Two columns from paragraph 10 on, starting on a new page.
        e.set_caret(Pos::new(10, 0), false);
        assert!(e.insert_section_break(SectionStart::NextPage));
        assert_eq!(e.blocks(), 60, "at a paragraph's start it marks that paragraph");
        assert!(e.set_columns(2, true));
        assert!(e.paginate(Duration::from_secs(10)));
        let k = e.pages.page_of(10, 0);
        assert_eq!(e.pages.pages()[k].start, officina_text::paginate::Checkpoint::at(10, 0));
        let pg = e.pages.pages()[k].clone();
        let right = pg.slices.iter().find(|s| s.x > 0).expect("a second column").clone();
        // A click in the second column lands there.
        let hit = e.hit(k, right.x + 100, right.y + 10);
        assert_eq!(hit.block, right.block);
        // Enter inside the section doesn't start another.
        e.set_caret(Pos::new(10, 3), false);
        e.new_paragraph();
        assert!(e.doc.para(11).unwrap().props.section.is_none());
        // A break mid-paragraph splits it.
        e.set_caret(Pos::new(30, 4), false);
        assert!(e.insert_section_break(SectionStart::Continuous));
        assert_eq!(e.doc.para(31).unwrap().props.section.map(|s| (s.start, s.columns)), Some((SectionStart::Continuous, 2)));
        assert!(e.set_columns(1, false));
        assert!(e.paginate(Duration::from_secs(10)));
        for _ in 0..5 {
            e.undo();
        }
        assert!(e.paginate(Duration::from_secs(10)));
        assert!(e.doc.blocks.iter().all(|b| b.as_para().unwrap().props.section.is_none()));
        assert_eq!(e.pages.pages().len(), before);
    }

    #[test]
    fn toc_and_cross_references_keep_current() {
        let mut d = TextDoc::new();
        d.blocks.remove(0);
        let h1 = d.styles.by_name("Heading 1").unwrap();
        d.push_para("Intro text.", 0, vec![]);
        for c in 1..=3 {
            d.push_para(&format!("Chapter {c}"), h1, vec![]);
            for _ in 0..30 {
                d.push_para(&"filler words go here ".repeat(8), 0, vec![]);
            }
        }
        let mut e = Editor::new(d, Rc::new(FixedFonts));
        e.start_log();
        assert!(e.paginate(Duration::from_secs(10)));
        e.set_caret(Pos::new(0, 0), false);
        assert!(e.insert_toc());
        assert!(e.paginate(Duration::from_secs(10)));
        let shown = |e: &Editor| -> Vec<String> { (0..3).map(|i| { let p = e.doc.para(i).unwrap(); e.doc.field_text(e.doc.fields_in(p)[0].1) }).collect() };
        let page = |e: &Editor, c: usize| (e.pages.page_of(e.doc.index_of(e.ref_targets()[c].0).unwrap(), 0) + 1).to_string();
        assert_eq!(shown(&e), (0..3).map(|c| page(&e, c)).collect::<Vec<_>>());
        assert_eq!(e.caret, Pos::new(3, 0), "after the contents");
        assert!(!e.insert_toc(), "current");
        // A cross-reference to chapter 3's page.
        let target = e.ref_targets()[2].0;
        e.set_caret(Pos::new(3, 6), false);
        assert!(e.insert_field(Field::PageRef(target)));
        // Pages shift: fields follow without an update.
        let before = shown(&e);
        e.set_caret(Pos::new(3, 0), false);
        for _ in 0..80 {
            e.key(Key::Enter, NO, "", 0);
        }
        assert!(e.paginate(Duration::from_secs(10)));
        let after = shown(&e);
        assert_ne!(before, after);
        assert_eq!(after, (0..3).map(|c| page(&e, c)).collect::<Vec<_>>());
        let p = e.doc.para(83).unwrap();
        assert_eq!(e.doc.field_text(e.doc.fields_in(p)[0].1), page(&e, 2));
        // A retitled heading: Update changes that entry.
        let ch2 = e.doc.index_of(e.ref_targets()[1].0).unwrap();
        e.set_caret(Pos::new(ch2, 0), false);
        typ(&mut e, "New ");
        assert!(e.insert_toc());
        assert!(e.doc.para(1).unwrap().text.starts_with("New Chapter 2\t"));
        e.undo();
        assert!(e.doc.para(1).unwrap().text.starts_with("Chapter 2\t"));
    }

    #[test]
    fn compare_marks_what_changed_and_undoes() {
        let original = ed(&["The quick brown fox", "jumps over", "the dog"]).doc;
        let mut e = ed(&["The slow brown fox", "the dog", "jumps over"]);
        e.start_log();
        e.author = "Cy".into();
        let n = e.compare_with(&original).unwrap();
        assert!(n >= 2, "{n}");
        assert!(e.review);
        assert_eq!(texts(&e).len(), 3);
        assert_eq!(e.doc.visible_text(), vec!["The slow brown fox", "the dog", "jumps over"]);
        assert!(e.edits().iter().any(|x| x.summary == "“quick” → “slow”"), "{:?}", e.edits());
        // The journal replays it.
        let log = e.take_log();
        let mut r = ed(&["The slow brown fox", "the dog", "jumps over"]);
        for l in log {
            r.replay(l);
        }
        assert_eq!(r.edits().len(), e.edits().len());
        e.undo();
        assert!(e.edits().is_empty());
    }

    #[test]
    fn merge_brings_in_the_other_copy_and_settles_conflicts() {
        let original = ed(&["Pay within sixty days.", "Deliver in two weeks.", "Warranty of twelve months."]).doc;
        let mut e = ed(&["Pay within thirty days.", "Deliver in two weeks.", "Warranty of twelve months."]);
        e.author = "Ann".into();
        assert!(e.compare_with(&original).is_some());
        let theirs = ed(&["Pay within ninety days.", "Deliver in five weeks.", "Warranty of twelve months."]).doc;
        e.start_log();
        let start = e.doc.clone();
        let mg = e.merge_with(&theirs, "Ben").unwrap();
        assert_eq!((mg.applied, mg.conflicts), (1, 1));
        assert_eq!(e.doc.visible_text(), vec!["Pay within thirty days.", "Deliver in five weeks.", "Warranty of twelve months."]);
        // Review opens on the conflict.
        assert!(e.review);
        assert!(matches!(e.review_edit().unwrap().kind, officina_text::track::EditKind::Conflict(_)));
        assert!(e.review_take(officina_text::merge::Take::Theirs));
        assert_eq!(e.doc.visible_text()[0], "Pay within ninety days.");
        assert!(e.doc.conflicts().is_empty());
        // The journal replays it.
        let log = e.take_log();
        let mut r = Editor::new(start, Rc::new(FixedFonts));
        for l in log {
            r.replay(l);
        }
        assert_eq!(r.doc.visible_text(), e.doc.visible_text());
        assert_eq!(r.edits().len(), e.edits().len());
        // Undo takes back the pick, then the merge.
        e.undo();
        assert_eq!(e.doc.conflicts().len(), 1);
        e.undo();
        assert_eq!(e.doc.visible_text()[1], "Deliver in two weeks.");
        // Merging into the original itself: the copy is compared with it.
        let mut o = Editor::new(original, Rc::new(FixedFonts));
        let mg = o.merge_with(&theirs, "Ben").unwrap();
        assert_eq!((mg.applied, mg.conflicts), (2, 0));
    }

    #[test]
    fn tracked_editing_reads_clean_and_resolves() {
        let mut e = ed(&["The quick brown fox", "jumps over"]);
        e.start_log();
        e.author = "Ann".into();
        e.set_tracking(true);
        // Replace "quick" with "fast": select, type.
        e.set_caret(Pos::new(0, 4), false);
        e.set_caret(Pos::new(0, 9), true);
        typ(&mut e, "fast");
        assert_eq!(e.doc.visible_text()[0], "The fast brown fox");
        // Backspace "fox" one letter at a time: one tombstone.
        e.set_caret(Pos::new(0, e.len(0)), false);
        for _ in 0..3 {
            e.key(Key::Backspace, NO, "", 0);
        }
        assert_eq!(e.doc.visible_text()[0], "The fast brown ");
        assert_eq!(e.doc.live_deletions().len(), 2, "one for quick, one for fox");
        // Typing at the end goes after the tombstone and is Ann's insertion.
        typ(&mut e, "cat");
        assert_eq!(e.doc.visible_text()[0], "The fast brown cat");
        // Fixing her own typo leaves no trace of it.
        e.key(Key::Backspace, NO, "", 0);
        typ(&mut e, "r");
        assert_eq!(e.doc.visible_text()[0], "The fast brown car");
        assert_eq!(e.doc.live_deletions().len(), 2);
        // Enter is an inserted paragraph break; bold is a formatting change.
        e.set_caret(Pos::new(1, 5), false);
        e.key(Key::Enter, NO, "", 0);
        assert_eq!(e.doc.visible_text(), vec!["The fast brown car", "jumps", " over"]);
        e.set_caret(Pos::new(2, 1), false);
        e.set_caret(Pos::new(2, 5), true);
        e.toggle(Toggle::Bold);
        let kinds: Vec<ChangeKind> = e.doc.changes().iter().map(|c| c.kind).collect();
        assert!(kinds.contains(&ChangeKind::InsertBreak) && kinds.contains(&ChangeKind::Format));
        // The journal replays to the same document.
        let log = e.take_log();
        let mut f = ed(&["The quick brown fox", "jumps over"]);
        for l in log {
            f.replay(l);
        }
        assert_eq!(texts(&f), texts(&e));
        assert_eq!(f.doc.visible_text(), e.doc.visible_text());
        // Reject one change at the caret: the bold.
        e.set_caret(Pos::new(2, 2), false);
        let ch = e.change_at_caret().unwrap();
        assert_eq!(ch.kind, ChangeKind::Format);
        assert!(e.resolve_change(Resolve::Reject, &ch));
        assert!(!e.doc.changes().iter().any(|c| c.kind == ChangeKind::Format));
        // Reject everything: the original; undo, accept everything: the edit.
        assert!(e.resolve(Resolve::Reject, |_| true));
        assert_eq!(texts(&e), vec!["The quick brown fox", "jumps over"]);
        e.undo();
        assert!(e.resolve(Resolve::Accept, |_| true));
        assert_eq!(texts(&e), vec!["The fast brown car", "jumps", " over"]);
        assert!(e.doc.changes().is_empty());
        // Tracking off: typing is plain again.
        e.set_tracking(false);
        e.set_caret(Pos::new(0, 0), false);
        typ(&mut e, "X");
        assert!(e.doc.changes().is_empty());
    }

    #[test]
    fn comments_add_reply_resolve_delete_and_journal() {
        let mut e = ed(&["one two three", "four"]);
        e.start_log();
        e.set_caret(Pos::new(0, 5), false);
        let id = e.add_comment("On two.", "Ann", "A", "2026-11-14T00:00:00Z").unwrap();
        assert_eq!(e.doc.comment_ranges(), vec![(id, (0, 4), (0, 7))]);
        e.set_caret(Pos::new(0, 6), false);
        assert_eq!(e.comment_at_caret(), Some(id));
        // Typing at the end of the range doesn't stretch it.
        e.set_caret(Pos::new(0, 7), false);
        typ(&mut e, "x");
        assert_eq!(e.doc.comment_ranges(), vec![(id, (0, 4), (0, 7))]);
        let r = e.reply_comment(id, "Yes.", "Bo", "B", "2026-11-14T00:01:00Z").unwrap();
        assert_eq!(e.thread_root(r), id);
        assert_eq!(e.thread(id), vec![id, r]);
        assert!(e.edit_comment(id, None, Some(true)));
        assert!(!e.edit_comment(id, None, Some(true)), "no change, no edit");
        assert!(e.edit_comment(r, Some("Yes, done."), None));
        // A second comment overlapping the first.
        e.set_caret(Pos::new(0, 2), false);
        e.set_caret(Pos::new(0, 6), true);
        let id2 = e.add_comment("Overlap.", "Ann", "A", "2026-11-14T00:02:00Z").unwrap();
        assert_eq!(e.doc.comment_ranges().len(), 2);
        // The journal replays to the same document.
        let log = e.take_log();
        let mut f = ed(&["one two three", "four"]);
        for l in log {
            f.replay(l);
        }
        assert_eq!(texts(&f), texts(&e));
        assert_eq!(f.doc.comment_ranges(), e.doc.comment_ranges());
        assert_eq!(f.doc.live_comments(), e.doc.live_comments());
        assert_eq!(f.doc.comments.get(r).unwrap().text, "Yes, done.");
        assert!(f.doc.comments.get(id).unwrap().done);
        // Deleting a thread takes its replies, keeps the text and the other comment.
        assert!(e.delete_comment(id));
        assert_eq!(e.doc.live_comments(), vec![id2]);
        assert_eq!(texts(&e)[0], "one twox three");
        e.undo();
        assert_eq!(e.doc.live_comments().len(), 3);
        assert_eq!(e.doc.comment_ranges(), f.doc.comment_ranges());
    }

    #[test]
    fn notes_insert_edit_undo_and_journal() {
        let mut e = ed(&["one two", "three"]);
        e.start_log();
        e.set_caret(Pos::new(0, 3), false);
        let id = e.insert_note(NoteKind::Foot, "A note.").unwrap();
        assert_eq!(e.caret, Pos::new(0, 3 + OBJECT_CHAR.len_utf8() as u32));
        assert_eq!(e.note_at_caret(), Some(id));
        assert_eq!(e.doc.note_label(id), "1");
        typ(&mut e, "x");
        let p = e.doc.para(0).unwrap();
        assert!(e.doc.attrs.get(p.attr_at(p.text.find('x').unwrap() as u32)).note.is_none(), "typed text isn't an anchor");
        assert!(e.set_note_text(id, "Changed\nTwo lines."));
        assert_eq!(e.note_text(id).unwrap(), "Changed\nTwo lines.");
        while !e.paginate(Duration::from_secs(1)) {}
        assert!(e.pages.pages()[0].notes.iter().any(|n| n.note == id));
        // The journal replays to the same document.
        let log = e.take_log();
        let mut f = ed(&["one two", "three"]);
        for l in log {
            f.replay(l);
        }
        assert_eq!(texts(&f), texts(&e));
        assert_eq!(f.note_text(id), e.note_text(id));
        e.undo();
        assert_eq!(e.note_text(id).unwrap(), "A note.");
        e.undo();
        e.undo();
        assert_eq!(texts(&e)[0], "one two");
        assert!(e.doc.note_numbers().is_empty());
        e.redo();
        assert_eq!(e.doc.note_label(id), "1");
    }

    #[test]
    fn styles_update_to_match_and_new_from_selection() {
        let mut e = ed(&["One body line", "Two body line", "Three"]);
        // Direct formatting on the first paragraph: centred, bold, 18 pt.
        e.set_caret(Pos::new(0, 0), false);
        e.set_caret(Pos::new(0, 3), true);
        e.format("Bold", |a| a.bold = Some(true));
        e.format("Size", |a| a.size = Some(36));
        e.set_paragraphs("Align", None, |p| p.align = Some(Align::Center));
        // Normal updated to match: the style holds it, the paragraph's own
        // centring is gone, and the second paragraph (Normal) is centred too.
        assert!(e.update_style_to_match());
        let n = e.doc.styles.styles[0].clone();
        assert_eq!((n.para.align, n.chars.bold, n.chars.size), (Some(Align::Center), Some(true), Some(36)));
        assert_eq!(e.doc.para(0).unwrap().props.align, None);
        assert_eq!(e.doc.styles.para_format(e.doc.para(1).unwrap().style, &e.doc.para(1).unwrap().props).0.align, Align::Center);
        assert!(!e.update_style_to_match(), "nothing more to take");
        e.undo();
        assert_eq!(e.doc.styles.styles[0].para.align, None);
        assert_eq!(e.doc.para(0).unwrap().props.align, Some(Align::Center));
        // A new style from the selection: based on Normal, the paragraph
        // takes it; one undo takes both away.
        let before = e.doc.styles.styles.len();
        e.set_caret(Pos::new(0, 0), false);
        e.set_caret(Pos::new(0, 3), true);
        let id = e.new_style_from_selection("Callout").expect("made");
        assert_eq!(id as usize, before);
        let s = e.doc.styles.styles[id as usize].clone();
        assert_eq!((&*s.name, s.parent, s.para.align, s.chars.bold), ("Callout", Some(0), Some(Align::Center), Some(true)));
        assert_eq!(e.doc.para(0).unwrap().style, id);
        assert!(e.para_styles().iter().any(|(i, n)| *i == id && &**n == "Callout"));
        assert!(e.new_style_from_selection("Callout").is_none(), "name taken");
        assert!(e.new_style_from_selection("  ").is_none());
        // Changing the style changes its paragraphs' look.
        assert!(e.change_style("Style", id, |s| s.para.space_after = Some(600)));
        assert_eq!(e.doc.styles.para_format(id, &Default::default()).0.space_after, 600);
        e.undo();
        e.undo();
        assert_eq!(e.doc.styles.styles.len(), before);
        assert_eq!(e.doc.para(0).unwrap().style, 0);
        e.redo();
        assert_eq!(e.doc.para(0).unwrap().style, id);
    }

    #[test]
    fn styles_are_deleted_and_come_back() {
        let mut e = ed(&["One body line", "Two body line", "Three"]);
        let sel = |e: &mut Editor, b: usize, a: u32, z: u32| {
            e.set_caret(Pos::new(b, a), false);
            e.set_caret(Pos::new(b, z), true);
        };
        sel(&mut e, 0, 0, 3);
        let callout = e.new_style_from_selection("Callout").unwrap();
        sel(&mut e, 1, 0, 3);
        let key = e.new_char_style_from_selection("Key").unwrap();
        sel(&mut e, 2, 0, 2);
        let later = e.new_style_from_selection("Later").unwrap();
        assert!(e.change_style("Style", later, |s| s.parent = Some(callout)));
        let look = |e: &Editor| {
            let names = |i: StyleId| e.doc.styles.styles[i as usize].name.to_string();
            let p = |k: usize| names(e.doc.para(k).unwrap().style);
            let run = e.doc.attrs.get(e.doc.para(1).unwrap().runs[0].1).style.map(names);
            let later_base = e.doc.styles.styles.iter().find(|s| &*s.name == "Later").and_then(|s| s.parent).map(names);
            (p(0), run, p(2), later_base, e.doc.styles.styles.len())
        };
        let before = look(&e);
        assert_eq!(before, ("Callout".into(), Some("Key".into()), "Later".into(), Some("Callout".into()), callout as usize + 3));
        // Callout goes: its paragraph is Normal, Later is based on Normal,
        // Key and Later keep their names under their new ids.
        e.delete_style(callout).unwrap();
        assert_eq!(look(&e), ("Normal".into(), Some("Key".into()), "Later".into(), Some("Normal".into()), callout as usize + 2));
        e.undo();
        assert_eq!(look(&e), before);
        e.redo();
        // The character style goes: its text has none.
        let key = e.doc.styles.by_name("Key").unwrap();
        assert_eq!(key, callout);
        e.delete_style(key).unwrap();
        assert_eq!(look(&e).1, None);
        e.undo();
        e.undo();
        assert_eq!(look(&e), before);
        assert!(e.delete_style(0).unwrap_err().starts_with("Normal"));
    }

    #[test]
    fn spelling_next_and_fix() {
        let mut e = ed(&["ok teh one", "fine", "teh end teh"]);
        assert!(!e.next_misspelled());
        e.checker = Some(Rc::new(Teh));
        assert_eq!(*e.misspelled(0), vec![(3, 6)]);
        assert!(e.next_misspelled());
        assert_eq!((e.anchor, e.caret), (Pos::new(0, 3), Pos::new(0, 6)));
        assert!(e.next_misspelled());
        assert_eq!(e.anchor, Pos::new(2, 0));
        assert!(e.replace_selection("the"));
        assert_eq!(texts(&e)[2], "the end teh");
        assert_eq!(*e.misspelled(2), vec![(8, 11)]);
        assert!(e.next_misspelled());
        assert_eq!(e.anchor, Pos::new(2, 8));
        assert!(e.next_misspelled());
        assert_eq!(e.anchor, Pos::new(0, 3));
        e.undo();
        assert_eq!(texts(&e)[2], "teh end teh");
    }

    #[test]
    fn find_replace_and_counts() {
        let mut e = ed(&["The cat sat.", "A cat, a Cat."]);
        let q = Query { text: "cat".into(), ..Default::default() };
        assert!(e.find_next(&q, true));
        assert_eq!((e.anchor, e.caret), (Pos::new(0, 4), Pos::new(0, 7)));
        assert!(e.find_next(&q, true));
        assert_eq!(e.anchor, Pos::new(1, 2));
        assert!(e.find_next(&q, false));
        assert_eq!(e.anchor, Pos::new(0, 4));
        // Replace replaces the selected match and moves on.
        assert!(e.replace(&q, "dog"));
        assert_eq!(texts(&e), ["The dog sat.", "A cat, a Cat."]);
        assert_eq!(e.anchor, Pos::new(1, 2));
        // Replace with no match selected only finds.
        e.set_caret(Pos::new(0, 0), false);
        assert!(!e.replace(&q, "dog"));
        assert_eq!(e.anchor, Pos::new(1, 2));
        assert_eq!(e.counts().words, 1);
        assert_eq!(e.replace_all(&q, "bird"), 2);
        assert_eq!(texts(&e), ["The dog sat.", "A bird, a bird."]);
        assert_eq!(e.words.total().words, 7);
        e.undo();
        assert_eq!(texts(&e), ["The dog sat.", "A cat, a Cat."]);
        e.undo();
        assert_eq!(texts(&e), ["The cat sat.", "A cat, a Cat."]);
        assert_eq!(e.words.total().words, 7);
        e.set_caret(Pos::new(0, 4), false);
        e.set_caret(Pos::new(1, 5), true);
        assert_eq!(e.counts().words, 4);
        let whole = Query { text: "a".into(), whole_word: true, match_case: true, ..Default::default() };
        assert!(e.find_next(&whole, true));
        assert_eq!(e.anchor, Pos::new(1, 7));
        assert!(!e.find_next(&Query { text: "zebra".into(), ..Default::default() }, true));
    }

    #[test]
    fn typing_enter_backspace_and_undo_in_steps() {
        let mut e = ed(&[""]);
        typ(&mut e, "Hello");
        e.key(Key::Enter, NO, "", 0);
        typ(&mut e, "world");
        assert_eq!(texts(&e), ["Hello", "world"]);
        assert_eq!(e.caret, Pos::new(1, 5));
        e.key(Key::Home, NO, "", 0);
        e.key(Key::Backspace, NO, "", 0);
        assert_eq!(texts(&e), ["Helloworld"]);
        assert_eq!(e.caret, Pos::new(0, 5));
        // Undo: the join, then "world", then Enter, then "Hello".
        e.key(Key::Char, CTRL, "z", 0);
        assert_eq!(texts(&e), ["Hello", "world"]);
        e.key(Key::Char, CTRL, "z", 0);
        assert_eq!(texts(&e), ["Hello", ""]);
        e.key(Key::Char, CTRL, "z", 0);
        assert_eq!(texts(&e), ["Hello"]);
        e.key(Key::Char, CTRL, "z", 0);
        assert_eq!(texts(&e), [""]);
        e.key(Key::Char, CTRL, "y", 0);
        assert_eq!(texts(&e), ["Hello"]);
    }

    #[test]
    fn graphemes_words_and_selection() {
        let mut e = ed(&["e\u{301}té naïve 👍🏽 ok"]);
        e.key(Key::Right, NO, "", 0);
        assert_eq!(e.caret.at, 3, "é with a combining mark is one step");
        e.key(Key::Right, CTRL, "", 0);
        assert_eq!(&e.text(0)[e.caret.at as usize..], "naïve 👍🏽 ok");
        e.key(Key::Right, CTRL_SHIFT, "", 0);
        assert_eq!(e.selected_text(), "naïve ");
        e.key(Key::Char, NO, "X", 0);
        assert_eq!(texts(&e), ["e\u{301}té X👍🏽 ok"]);
        e.key(Key::Right, NO, "", 0);
        e.key(Key::Backspace, NO, "", 0);
        assert_eq!(texts(&e), ["e\u{301}té X ok"], "the emoji with its modifier goes at once");
        e.key(Key::Backspace, CTRL, "", 0);
        assert_eq!(texts(&e), ["e\u{301}té  ok"]);
    }

    #[test]
    fn selection_across_paragraphs_copy_cut_paste() {
        let mut e = ed(&["one two", "three", "four five"]);
        e.set_caret(Pos::new(0, 4), false);
        e.set_caret(Pos::new(2, 4), true);
        assert_eq!(e.key(Key::Char, CTRL, "c", 0), Outcome::Copy("two\nthree\nfour".into()));
        assert_eq!(e.key(Key::Char, CTRL, "x", 0), Outcome::Copy("two\nthree\nfour".into()));
        assert_eq!(texts(&e), ["one  five"]);
        e.insert("A\nB\nC");
        assert_eq!(texts(&e), ["one A", "B", "C five"]);
        assert_eq!(e.caret, Pos::new(2, 1));
        e.undo();
        assert_eq!(texts(&e), ["one  five"]);
        e.undo();
        assert_eq!(texts(&e), ["one two", "three", "four five"]);
    }

    #[test]
    fn formatting_keys_and_typing_attributes() {
        let mut e = ed(&["plain text"]);
        e.set_caret(Pos::new(0, 0), false);
        e.set_caret(Pos::new(0, 5), true);
        e.key(Key::Char, CTRL, "b", 0);
        let p = e.doc.para(0).unwrap();
        assert!(e.doc.attrs.get(p.attr_at(0)).bold == Some(true));
        assert!(e.doc.attrs.get(p.attr_at(6)).bold.is_none());
        // Ctrl+I with no selection, then type: the new text is italic.
        e.set_caret(Pos::new(0, 10), false);
        e.key(Key::Char, CTRL, "i", 0);
        typ(&mut e, "!!");
        let p = e.doc.para(0).unwrap();
        assert_eq!(e.doc.attrs.get(p.attr_at(10)).italic, Some(true));
        assert_eq!(e.doc.attrs.get(p.attr_at(9)).italic, None);
        // Styles and alignment.
        e.key(Key::Char, Modifiers { alt: true, ..CTRL }, "1", 0);
        assert_eq!(e.doc.para(0).unwrap().style, e.doc.styles.by_name("Heading 1").unwrap());
        e.key(Key::Char, CTRL, "e", 0);
        assert_eq!(e.doc.para(0).unwrap().props.align, Some(Align::Center));
        // Enter at the end of a heading gives body text.
        e.key(Key::End, NO, "", 0);
        e.key(Key::Enter, NO, "", 0);
        assert_eq!(e.doc.para(1).unwrap().style, 0);
    }

    #[test]
    fn up_down_keep_the_column_and_hit_finds_positions() {
        // FixedFonts: 352 LU a character at 11 pt; a column of 40 characters.
        let mut d = TextDoc::new();
        d.page.width = (40 * 352 * 20 / 64 + 2880 + 1) as i32;
        d.blocks.remove(0);
        d.push_para(&"a".repeat(39), 0, vec![]);
        d.push_para("short", 0, vec![]);
        d.push_para(&"b".repeat(60), 0, vec![]);
        let mut e = Editor::new(d, Rc::new(FixedFonts));
        e.set_caret(Pos::new(0, 20), false);
        e.key(Key::Down, NO, "", 0);
        assert_eq!(e.caret, Pos::new(1, 5), "short line: its end");
        e.key(Key::Down, NO, "", 0);
        assert_eq!(e.caret, Pos::new(2, 20), "the goal column comes back");
        e.key(Key::Down, NO, "", 0);
        assert_eq!(e.caret.block, 2);
        assert!(e.caret.at > 40, "second line of the wrapped paragraph");
        let s = e.spot(Pos::new(2, 41));
        assert_eq!(e.hit(s.page, s.x, s.y + 1), Pos::new(2, 41));
        let s0 = e.spot(Pos::new(0, 3));
        assert_eq!(s0.x, 3 * 352);
        assert_eq!(e.hit(0, 3 * 352 + 100, 10), Pos::new(0, 3));
        assert_eq!(e.hit(0, 3 * 352 + 250, 10), Pos::new(0, 4));
        e.key(Key::End, NO, "", 0);
        e.key(Key::Home, SHIFT, "", 0);
        assert!(e.has_selection());
    }

    #[test]
    fn page_setup_and_footer_undo() {
        let paras: Vec<String> = (0..80).map(|i| format!("{i} ") + &"word ".repeat(40)).collect();
        let refs: Vec<&str> = paras.iter().map(String::as_str).collect();
        let mut e = ed(&refs);
        while !e.paginate(Duration::from_secs(1)) {}
        let a4 = e.pages.pages().len();
        e.toggle_page_numbers();
        assert!(e.doc.footer.is_some());
        let mut g = e.doc.page;
        g.width = 16838;
        g.height = 11906;
        e.set_page("Landscape", g, e.doc.header.clone(), e.doc.footer.clone());
        while !e.paginate(Duration::from_secs(1)) {}
        assert!(e.pages.pages().len() != a4, "landscape paginates again");
        e.undo();
        while !e.paginate(Duration::from_secs(1)) {}
        assert_eq!(e.pages.pages().len(), a4);
        e.undo();
        assert!(e.doc.footer.is_none());
    }

    #[test]
    fn headers_edit_as_text_and_keep_their_format() {
        use officina_text::model::{Align, CharAttrs, HeaderFooter, Para};
        let mut e = ed(&["Body"]);
        assert!(!e.set_margins(MarginPages::All, "", ""), "nothing to change");
        assert!(e.set_margins(MarginPages::All, "Acme", "Page {page}"));
        assert_eq!(e.doc.header, Some(HeaderFooter::line("Acme", Align::Start)));
        assert_eq!(e.doc.footer.as_ref().map(|f| f.align), Some(Align::Center));
        // A bold logo line: the edit keeps the bold round the change.
        let bold = e.doc.attrs.intern(CharAttrs { bold: Some(true), ..Default::default() });
        let mut p = Para::new(e.doc.new_id(), "Acme Ltd", 0);
        p.runs = vec![(0, bold)];
        e.doc.header = Some(HeaderFooter { text: "Acme Ltd".into(), align: Align::Start, paras: vec![p] });
        assert!(e.set_margins(MarginPages::All, "Acme Group\nQuarterly", "Page {page}"));
        let h = e.doc.header.clone().unwrap();
        assert_eq!(h.paras.len(), 2);
        assert_eq!(h.text, "Acme Group Quarterly");
        assert!(h.paras.iter().all(|p| p.runs == vec![(0, bold)]), "{:?}", h.paras);
        assert_eq!(e.margins_text(MarginPages::All), ("Acme Group\nQuarterly".into(), "Page {page}".into()));
        // The first page's own, then the even pages'.
        assert!(e.set_margin_pages(true, false));
        assert_eq!(e.margins_text(MarginPages::First), (String::new(), String::new()));
        assert!(e.set_margins(MarginPages::First, "", "Title page"));
        assert!(e.set_margins(MarginPages::Even, "", "Even {page}"));
        assert_eq!(e.margin_pages(), (true, true));
        assert_eq!(e.doc.margins_of(0).1.map(|f| f.text.as_str()), Some("Title page"));
        assert_eq!(e.doc.margins_of(1).1.map(|f| f.text.as_str()), Some("Even {page}"));
        assert_eq!(e.doc.margins_of(2).1.map(|f| f.text.as_str()), Some("Page {page}"));
        e.undo();
        assert_eq!(e.margin_pages(), (true, false));
        assert!(e.set_margin_pages(false, false));
        assert_eq!(e.doc.margins_of(0).1.map(|f| f.text.as_str()), Some("Page {page}"));
        // Clearing the text takes the header away.
        assert!(e.set_margins(MarginPages::All, "", "Page {page}"));
        assert!(e.doc.header.is_none());
    }

    #[test]
    fn shapes_insert_and_change_as_one_step_each() {
        use officina_text::model::{ArrowEnd, Geom, TextAnchor};
        let mut e = ed(&["Body text"]);
        e.caret = Pos::new(0, 4);
        e.anchor = e.caret;
        assert!(!e.insert_shape("noSuchShape"));
        assert!(e.insert_shape("rightArrow"));
        let (id, o, sd) = e.shape_at_caret().expect("a shape at the caret");
        assert_eq!((sd.geom.clone(), sd.fill, o.width, o.height), (Geom::preset("rightArrow"), Some(0x4472C4), 2160, 1440));
        assert!(o.float.is_some_and(|f| f.wrap == Wrap::Square));
        assert_eq!(e.doc.para(0).unwrap().text, format!("Body{OBJECT_CHAR} text"));
        // Words in a dark shape: white and centred; an edit keeps them so.
        assert!(e.set_shape_text("Go\nnow"));
        let sd = e.shape_at_caret().unwrap().2;
        assert_eq!(sd.paras.iter().map(|p| p.text.as_str()).collect::<Vec<_>>(), ["Go", "now"]);
        assert!(sd.paras.iter().all(|p| e.doc.attrs.get(p.runs[0].1).color == Some(0xFFFFFF) && p.props.align == Some(Align::Center)));
        assert!(e.set_shape_text("Go\nnow!"));
        assert_eq!(e.doc.attrs.get(e.shape_at_caret().unwrap().2.paras[1].runs[0].1).color, Some(0xFFFFFF));
        assert!(!e.set_shape_text("Go\nnow!"), "nothing changed");
        assert!(e.set_shape("Fill", |s| s.fill = Some(0xFF0000)));
        assert!(e.set_shape("Turn", |s| s.rot = 15 * 60_000));
        assert!(e.resize_object(720, -360));
        assert_eq!(e.shape_at_caret().map(|s| (s.1.width, s.1.height)), Some((2880, 1080)));
        e.undo();
        e.undo();
        e.caret = Pos::new(0, 4);
        e.anchor = e.caret;
        assert_eq!(e.shape_at_caret().map(|s| (s.2.rot, s.2.fill, s.1.width)), Some((0, Some(0xFF0000), 2160)));
        // A text box: white, black line, words at the top in black.
        e.caret = Pos::new(0, 0);
        e.anchor = e.caret;
        assert!(e.insert_shape("textBox"));
        assert!(e.set_shape_text("Note"));
        let (id2, _, tb) = e.shape_at_caret().unwrap();
        assert_ne!(id, id2);
        assert_eq!((tb.fill, tb.anchor, e.doc.attrs.get(tb.paras[0].runs[0].1).color), (Some(0xFFFFFF), TextAnchor::Top, None));
        assert!(e.insert_shape("arrow"));
        assert_eq!(e.shape_at_caret().unwrap().2.line.map(|l| l.tail), Some(ArrowEnd::Triangle));
        // Undoing the insert takes the run and the shape away.
        e.undo();
        assert!(e.doc.shapes.get(id2 + 1).is_none());
        assert_eq!(e.doc.para(0).unwrap().text.matches(OBJECT_CHAR).count(), 2);
    }

    /// A w x h PNG, one colour.
    pub(crate) fn png(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, w, h);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut wr = enc.write_header().unwrap();
            wr.write_image_data(&[200, 40, 40, 255].repeat((w * h) as usize)).unwrap();
        }
        out
    }

    #[test]
    fn a_floating_picture_wraps_moves_hits_and_undoes() {
        let paras: Vec<String> = (0..12).map(|i| format!("{i} {}", "words that wrap round a picture ".repeat(8))).collect();
        let refs: Vec<&str> = paras.iter().map(|s| s.as_str()).collect();
        let mut e = ed(&refs);
        e.start_log();
        e.set_caret(Pos::new(1, 0), false);
        let bytes = png(200, 200);
        assert!(e.insert_image(ImageData { bytes: bytes.into(), width: 200, height: 200 }));
        assert!(e.paginate(Duration::from_secs(10)));
        let inline_lines = e.layout(1).lines.len();
        assert!(e.pages.pages()[0].floats.is_empty());
        // The caret is just after it: Square.
        assert!(e.set_wrap(Some(Wrap::Square)));
        assert!(e.paginate(Duration::from_secs(10)));
        let f = e.pages.pages()[0].floats[0].clone();
        assert_eq!((f.block, f.at), (1, 0));
        assert_eq!(f.x + f.w, e.pages.width(), "at the column's end");
        let l = e.layout(1);
        assert!(l.lines[0].width <= f.x, "the first line stops short of it");
        assert!(l.lines.len() > inline_lines - 1, "the lines beside it are shorter");
        // Clicking it puts the caret at its anchor; carets beside it follow the wrapped lines.
        assert_eq!(e.hit(0, f.x + f.w / 2, f.y + f.h / 2), Pos::new(1, 0));
        let sp = e.spot(Pos::new(1, 5));
        assert!(sp.x < f.x);
        // Start of the column, then top and bottom, then back in line.
        e.set_caret(Pos::new(1, 0), false);
        assert!(e.set_float_align(HAlign::Start));
        assert!(e.paginate(Duration::from_secs(10)));
        let f2 = e.pages.pages()[0].floats[0].clone();
        assert_eq!(f2.x, 0);
        assert!(e.layout(1).lines[0].x >= f2.w, "the text starts after it");
        assert!(e.set_wrap(Some(Wrap::TopBottom)));
        assert!(e.paginate(Duration::from_secs(10)));
        assert!(e.layout(1).lines[0].skip >= f2.h, "the first line goes below it");
        let sp = e.spot(Pos::new(1, 3));
        assert!(sp.y >= f2.y + f2.h, "the caret too");
        assert!(!e.set_wrap(Some(Wrap::TopBottom)), "no change, no step");
        for _ in 0..3 {
            e.undo();
        }
        assert!(e.paginate(Duration::from_secs(10)));
        assert!(e.pages.pages()[0].floats.is_empty(), "back in line");
        assert_eq!(e.layout(1).lines.len(), inline_lines);
        assert_eq!(e.pages.wrap_of(e.doc.para(1).unwrap().id), None);
    }

    #[test]
    fn a_picture_goes_in_line_and_typing_beside_it_is_text() {
        let mut e = ed(&["ab"]);
        e.start_log();
        e.set_caret(Pos::new(0, 1), false);
        let bytes = png(300, 150);
        let (_, w, h) = navigator_image::image::natural_size(&bytes).unwrap();
        assert_eq!((w, h), (300, 150));
        assert!(e.insert_image(ImageData { bytes: bytes.clone().into(), width: w, height: h }));
        assert_eq!(texts(&e), ["a\u{FFFC}b"]);
        let p = e.doc.para(0).unwrap();
        let o = e.doc.attrs.get(p.attr_at(1)).object.expect("a picture");
        assert_eq!((o.width, o.height), (300 * 15, 150 * 15), "96 dpi");
        typ(&mut e, "x");
        let p = e.doc.para(0).unwrap();
        assert!(e.doc.attrs.get(p.attr_at(4)).object.is_none(), "typed text isn't a picture");
        // Pasted object characters are dropped.
        e.insert("\u{FFFC}");
        assert_eq!(texts(&e), ["a\u{FFFC}xb"]);
        // The same picture again is stored once; a huge one fits the column.
        e.insert_image(ImageData { bytes: bytes.into(), width: w, height: h });
        e.insert_image(ImageData { bytes: png(4000, 1000).into(), width: 4000, height: 1000 });
        assert_eq!(e.doc.images.len(), 2);
        let p = e.doc.para(0).unwrap();
        let big = e.doc.attrs.get(p.attr_at(p.text.len() as u32 - 2)).object.unwrap();
        assert!(big.width as i64 <= e.pages.width() * 20 / officina_text::LU);
        // The journal replays to the same document, pictures included.
        let log = e.take_log();
        let mut r = ed(&["ab"]);
        for l in log {
            r.replay(l);
        }
        assert_eq!(texts(&r), texts(&e));
        assert_eq!(r.doc.images.len(), 2);
        while !e.paginate(Duration::from_secs(1)) {}
        e.undo();
        e.undo();
        e.undo();
        e.undo();
        assert_eq!(texts(&e), ["ab"]);
    }

    #[test]
    fn tables_by_commands_and_keys() {
        let mut e = ed(&["before", "after"]);
        e.set_caret(Pos::new(0, 6), false);
        assert!(e.insert_table(2, 3));
        assert_eq!(e.blocks(), 2 + 6);
        assert_eq!(e.caret, Pos::new(1, 0));
        // Tab walks the cells; from the last one it adds a row.
        typ(&mut e, "a");
        e.key(Key::Tab, NO, "", 0);
        assert_eq!(e.caret.block, 2);
        typ(&mut e, "b");
        for _ in 0..4 {
            e.key(Key::Tab, NO, "", 0);
        }
        assert_eq!(e.caret.block, 6);
        e.key(Key::Tab, NO, "", 0);
        assert_eq!(e.blocks(), 2 + 9, "a third row");
        assert_eq!(e.caret.block, 7);
        e.key(Key::Tab, SHIFT, "", 0);
        assert_eq!(e.caret.block, 6);
        // Backspace at a cell's start and Delete at its end don't join cells.
        e.set_caret(Pos::new(2, 0), false);
        assert_eq!(e.key(Key::Backspace, NO, "", 0), Outcome::Ignored);
        e.set_caret(Pos::new(1, 1), false);
        assert_eq!(e.key(Key::Delete, NO, "", 0), Outcome::Ignored);
        // Enter makes a second paragraph in the same cell; the row stays one row.
        e.key(Key::Enter, NO, "", 0);
        assert!(e.doc.same_cell(1, 2));
        assert_eq!(e.doc.row_cells(e.doc.row_range(1), e.pages.width()).len(), 3);
        // A selection across cells clears their text, keeping every cell
        // (paragraphs inside one cell join as usual).
        let before = e.blocks();
        e.set_caret(Pos::new(1, 0), false);
        e.set_caret(Pos::new(3, 1), true);
        e.key(Key::Backspace, NO, "", 0);
        assert_eq!(e.blocks(), before - 1);
        assert_eq!(texts(&e)[1..3].concat(), "");
        assert_eq!(e.doc.row_cells(e.doc.row_range(1), e.pages.width()).len(), 3);
        // Columns and rows.
        e.set_caret(Pos::new(1, 0), false);
        let n = e.blocks();
        assert!(e.insert_column_right());
        assert_eq!(e.blocks(), n + 3);
        assert_eq!(e.doc.row_cells(e.doc.row_range(1), e.pages.width()).len(), 4);
        let t = e.table_range(1);
        let mut k = t.start;
        while k < t.end {
            let r = e.doc.row_range(k);
            assert_eq!(e.doc.row_cells(r.clone(), e.pages.width()).len(), 4, "every row has four cells");
            k = r.end;
        }
        assert!(e.delete_column());
        assert_eq!(e.blocks(), n);
        assert!(e.delete_row());
        assert!(e.insert_row_below());
        // Undo takes it all back.
        while e.undo() {}
        assert_eq!(texts(&e), ["before", "after"]);
        // Down from a cell goes to the cell below.
        e.set_caret(Pos::new(0, 6), false);
        e.insert_table(3, 2);
        e.set_caret(Pos::new(2, 0), false);
        e.key(Key::Down, NO, "", 0);
        assert_eq!(e.caret.block, 4);
        e.key(Key::Up, NO, "", 0);
        assert_eq!(e.caret.block, 2);
        // A click in the second column lands in it.
        while !e.paginate(Duration::from_secs(1)) {}
        let s = e.spot(Pos::new(2, 0));
        assert_eq!(e.hit(s.page, s.x + 10, s.y + 10).block, 2);
        let s1 = e.spot(Pos::new(1, 0));
        assert!(s.x > s1.x && s.y == s1.y, "side by side");
    }

    /// A 3x3 table with "rc" text in each cell, after "before".
    fn table3(e: &mut Editor) {
        e.set_caret(Pos::new(0, 6), false);
        assert!(e.insert_table(3, 3));
        for k in 1..10 {
            e.set_caret(Pos::new(k, 0), false);
            let (r, c) = ((k - 1) / 3, (k - 1) % 3);
            e.insert(&format!("{r}{c}"));
        }
    }

    #[test]
    fn table_tools_merge_split_and_look() {
        let mut e = ed(&["before", "after"]);
        table3(&mut e);
        let cells = |e: &Editor, k: usize| e.doc.row_cells(e.doc.row_range(k), e.pages.width()).len();
        // Merge across: 00 and 01 become one cell twice as wide.
        let w = e.doc.cell(1).unwrap().width;
        e.set_caret(Pos::new(1, 0), false);
        e.set_caret(Pos::new(2, 1), true);
        assert!(e.merge_cells());
        assert_eq!(cells(&e, 1), 2);
        assert_eq!(e.doc.cell(1).unwrap().width, 2 * w);
        assert_eq!(e.doc.cell(1).unwrap().span, 2);
        assert!(e.doc.same_cell(1, 2), "both texts in the one cell");
        // Split it again: two cells, half as wide each.
        e.set_caret(Pos::new(1, 0), false);
        assert!(e.split_cell());
        assert_eq!(cells(&e, 1), 3);
        while e.undo() {}
        table3(&mut e);
        // Merge down the last column of rows 1 and 2: the lower cell is
        // merged up and its text moves into the upper one.
        e.set_caret(Pos::new(6, 0), false);
        e.set_caret(Pos::new(9, 1), true);
        assert!(e.merge_cells());
        let t = e.table_range(1);
        let merged: Vec<usize> = t.clone().filter(|&k| e.doc.cell(k).unwrap().merged_up).collect();
        assert_eq!(merged.len(), 1);
        assert_eq!(e.doc.para(merged[0]).unwrap().text, "");
        assert!(e.doc.same_cell(6, 7) && e.doc.para(7).unwrap().text == "22", "the text moved up: {:?}", texts(&e));
        assert_eq!(cells(&e, merged[0]), 3, "the row keeps its three cells");
        // Split Cell takes the merge apart.
        e.set_caret(Pos::new(6, 0), false);
        assert!(e.split_cell());
        assert!(t.clone().all(|k| !e.doc.cell(k).is_some_and(|c| c.merged_up)));
        // Shading, alignment, borders on a block of cells.
        e.set_caret(Pos::new(1, 0), false);
        e.set_caret(Pos::new(5, 0), true);
        assert!(e.set_cell_shading(Some(0xFFEE00)));
        assert!(e.set_cell_valign(VAlign::Center));
        let b = Border { width: 12, ..Border::default() };
        assert!(e.set_cell_borders(CellEdges::Outside, Some(b)));
        let c = |e: &Editor, k: usize| e.doc.cell(k).unwrap().look;
        assert_eq!(c(&e, 1).shading, Some(Some(0xFFEE00)));
        assert_eq!(c(&e, 3).shading, None, "02 isn't in the block");
        assert_eq!((c(&e, 1).borders.top, c(&e, 1).borders.start, c(&e, 1).borders.end, c(&e, 1).borders.bottom), (Some(Some(b)), Some(Some(b)), None, None));
        assert_eq!((c(&e, 5).borders.bottom, c(&e, 5).borders.end, c(&e, 5).borders.top), (Some(Some(b)), Some(Some(b)), None));
        assert!(e.set_cell_borders(CellEdges::None, None));
        assert_eq!(c(&e, 4).borders.top, Some(None));
        // Rows: header, can't split, height.
        e.set_caret(Pos::new(1, 0), false);
        assert!(e.set_header_rows(true));
        assert!(e.set_row_height(720, true));
        assert!((1..4).all(|k| e.doc.cell(k).unwrap().row_look == officina_text::model::RowLook { header: true, cant_split: false, height: 720, exact: true }));
        assert_eq!(e.doc.header_rows(4), Some(1..4), "the rows under it repeat it");
        // A row above a header row is one too; rows below aren't.
        assert!(e.insert_row_above());
        assert!(e.doc.cell(1).unwrap().row_look.header);
        e.set_caret(Pos::new(7, 0), false);
        assert!(e.insert_row_below());
        assert!(!e.doc.cell(10).unwrap().row_look.header);
        assert!(e.insert_column_left());
        let k = e.caret.block;
        assert_eq!(e.doc.para(k).unwrap().text, "", "the caret in the new cell");
        assert_eq!(cells_in(&e.doc, e.doc.row_range(k)).iter().position(|c| c.contains(&k)), Some(0), "first in its row");
        assert!(e.table_rows(1).iter().all(|r| cells_in(&e.doc, r.clone()).len() == 4));
        // Table style from the gallery: it is added to the document once.
        assert!(e.set_table_style(Some("Blue Table")));
        assert!(e.doc.styles.tables.contains_key("Blue Table"));
        let t = e.table_look_at_caret().unwrap();
        assert_eq!((t.style.as_deref(), t.borders), (Some("Blue Table"), None));
        assert!(e.set_table_look_bits(officina_text::model::LOOK_HEADER));
        assert!(e.set_table_align(HAlign::Center));
        assert_eq!(e.table_look_at_caret().unwrap().align, HAlign::Center);
        assert!(!e.set_table_style(Some("No Such Style")));
        // Delete Table, and undo brings it all back.
        assert!(e.delete_table());
        assert_eq!(texts(&e), ["before", "after"]);
        assert!(e.undo());
        assert!(e.doc.cell(1).is_some(), "undo brings the table back");
        while e.undo() {}
        assert_eq!(texts(&e), ["before", "after"]);
    }

    #[test]
    fn table_tools_sizing_sorting_and_converting() {
        let mut e = ed(&["before", "after"]);
        table3(&mut e);
        while !e.paginate(Duration::from_secs(1)) {}
        // Distribute: a narrow first cell, then even again.
        e.set_caret(Pos::new(1, 0), false);
        let w = e.doc.cell(1).unwrap().width;
        let ops = e.retag(1..2, |c| c.width = 400);
        e.apply("t", ops, Kind::Other);
        assert!(e.distribute_columns());
        let total = 400 + 2 * w;
        assert!((1..4).all(|k| e.doc.cell(k).unwrap().width == total / 3));
        // Window: the rows fill the column.
        assert!(e.autofit_window());
        let col = (e.pages.col_width(1) * 20 / officina_text::LU) as u32;
        let sum: u32 = (1..4).map(|k| e.doc.cell(k).unwrap().width).sum();
        assert!(sum.abs_diff(col) <= 3, "{sum} vs {col}");
        // Contents: short texts make narrow columns.
        assert!(e.autofit_contents());
        let sum: u32 = (1..4).map(|k| e.doc.cell(k).unwrap().width).sum();
        assert!(sum < col / 2, "{sum} of {col}");
        assert!(e.table_look_at_caret().unwrap().autofit);
        // Rows as tall as the tallest.
        e.set_caret(Pos::new(4, 2), false);
        e.key(Key::Enter, NO, "", 0);
        e.insert("more");
        while !e.paginate(Duration::from_secs(1)) {}
        e.set_caret(Pos::new(1, 0), false);
        assert!(e.distribute_rows());
        let h = e.doc.cell(1).unwrap().row_look.height;
        assert!(h > 0 && e.table_rows(1).iter().all(|r| e.doc.cell(r.start).unwrap().row_look.height == h));
        while e.undo() {}
        // Sort by the first column, down: rows 20, 10, 00.
        table3(&mut e);
        e.set_caret(Pos::new(1, 0), false);
        assert!(e.sort_rows(true));
        let firsts: Vec<String> = e.table_rows(1).iter().map(|r| e.doc.para(r.start).unwrap().text.clone()).collect();
        assert_eq!(firsts, ["20", "10", "00"]);
        // Header rows stay put.
        assert!(e.set_header_rows(true));
        assert!(e.sort_rows(false));
        let firsts: Vec<String> = e.table_rows(1).iter().map(|r| e.doc.para(r.start).unwrap().text.clone()).collect();
        assert_eq!(firsts, ["20", "00", "10"]);
        // SUM(ABOVE) under numbers.
        e.set_caret(Pos::new(1, 0), false);
        assert!(e.set_header_rows(false));
        let last = e.table_rows(1).last().unwrap().start;
        e.set_caret(Pos::new(last, 0), false);
        assert!(e.insert_row_below());
        let b = e.table_rows(1).last().unwrap().start;
        e.set_caret(Pos::new(b, 0), false);
        assert!(e.insert_sum_above());
        assert_eq!(e.doc.para(b).unwrap().text, "30", "20 + 0 + 10");
        // Table to text and back.
        e.set_caret(Pos::new(1, 0), false);
        assert!(e.table_to_text());
        assert_eq!(texts(&e)[1], "20\t21\t22");
        let n = e.blocks();
        e.set_caret(Pos::new(1, 0), false);
        e.set_caret(Pos::new(3, 0), true);
        assert!(e.text_to_table());
        assert_eq!(e.blocks(), n - 3 + 9);
        assert_eq!(e.doc.para(2).unwrap().text, "21");
        assert_eq!(e.doc.cell(2).unwrap().col, 1);
        assert_eq!(cells_in(&e.doc, e.doc.row_range(1)).len(), 3);
    }

    #[test]
    fn lists_by_keys() {
        let mut e = ed(&["alpha", "beta", "gamma", "after"]);
        e.set_caret(Pos::new(0, 0), false);
        e.set_caret(Pos::new(2, 1), true);
        e.key(Key::Char, CTRL_SHIFT, "7", 0);
        let labels = |e: &mut Editor| (0..e.doc.blocks.len()).map(|i| e.numbering().label(i).unwrap_or_default()).collect::<Vec<_>>();
        assert_eq!(labels(&mut e), ["1.", "2.", "3.", ""]);
        // Tab at the start of an item: one level in.
        e.set_caret(Pos::new(1, 0), false);
        e.key(Key::Tab, NO, "", 0);
        assert_eq!(labels(&mut e), ["1.", "a.", "2.", ""]);
        // Enter at the end of an item: another item; Enter again on the empty one ends the list.
        e.set_caret(Pos::new(2, 5), false);
        e.key(Key::Enter, NO, "", 0);
        assert_eq!(labels(&mut e), ["1.", "a.", "2.", "3.", ""]);
        e.key(Key::Enter, NO, "", 0);
        assert_eq!(labels(&mut e), ["1.", "a.", "2.", "", ""]);
        // Backspace at an item's start takes it out of the list, keeping the text.
        e.set_caret(Pos::new(1, 0), false);
        e.key(Key::Backspace, NO, "", 0);
        assert_eq!(labels(&mut e), ["1.", "", "2.", "", ""]);
        assert_eq!(texts(&e)[1], "beta");
        // Bullets toggle off again; a tab elsewhere is a tab.
        e.set_caret(Pos::new(4, 0), false);
        e.key(Key::Char, CTRL_SHIFT, "8", 0);
        assert_eq!(labels(&mut e)[4], "•");
        e.key(Key::Char, CTRL_SHIFT, "8", 0);
        assert_eq!(labels(&mut e)[4], "");
        e.set_caret(Pos::new(4, 2), false);
        e.key(Key::Tab, NO, "", 0);
        assert!(texts(&e)[4].contains('\t'));
    }

    #[test]
    fn a_logged_session_replays_to_the_same_document() {
        let mut e = ed(&["one", "two"]);
        let base = e.doc.clone();
        e.start_log();
        typ(&mut e, "abc");
        e.key(Key::Enter, NO, "", 0);
        e.set_caret(Pos::new(0, 0), false);
        e.set_caret(Pos::new(1, 2), true);
        e.key(Key::Char, CTRL, "b", 0);
        e.key(Key::Char, CTRL, "z", 0);
        e.key(Key::Char, CTRL, "y", 0);
        e.set_caret(Pos::new(2, 1), false);
        e.key(Key::Char, CTRL, "u", 0);
        typ(&mut e, "xy");
        e.key(Key::Backspace, NO, "", 0);
        let log = e.take_log();
        let mut r = Editor::new(base, Rc::new(FixedFonts));
        for l in log {
            r.replay(l);
        }
        assert_eq!(texts(&r), texts(&e));
        let runs = |e: &Editor| e.doc.blocks.iter().map(|b| b.as_para().unwrap().runs.iter().map(|&(s, a)| (s, e.doc.attrs.get(a).clone())).collect::<Vec<_>>()).collect::<Vec<_>>();
        assert_eq!(runs(&r), runs(&e));
        // Undo history replays too.
        while e.undo() {}
        while r.undo() {}
        assert_eq!(texts(&r), texts(&e));
        assert_eq!(texts(&r), ["one", "two"]);
    }

    #[test]
    fn edits_repaginate_like_a_fresh_pagination() {
        let paras: Vec<String> = (0..300).map(|i| format!("{i} ") + &"word ".repeat(10 + i % 60)).collect();
        let refs: Vec<&str> = paras.iter().map(String::as_str).collect();
        let mut e = ed(&refs);
        while !e.paginate(Duration::from_secs(1)) {}
        let check = |e: &mut Editor| {
            while !e.paginate(Duration::from_secs(1)) {}
            let mut f = Paginator::new(&e.doc);
            let mut c = LayoutCache::default();
            f.run(&e.doc, &mut c, &FixedFonts, usize::MAX);
            assert_eq!(e.pages.pages(), f.pages());
        };
        e.set_caret(Pos::new(150, 3), false);
        typ(&mut e, &"more ".repeat(30));
        check(&mut e);
        e.key(Key::Enter, NO, "", 0);
        check(&mut e);
        e.set_caret(Pos::new(10, 0), false);
        e.set_caret(Pos::new(200, 0), true);
        e.key(Key::Backspace, NO, "", 0);
        check(&mut e);
        e.undo();
        check(&mut e);
        e.undo();
        check(&mut e);
        e.redo();
        check(&mut e);
    }

    fn look_at(e: &Editor, b: usize, at: u32) -> CharAttrs {
        let p = e.doc.para(b).unwrap();
        e.doc.attrs.get(p.attr_at(at)).clone()
    }

    /// Word's character keys over a selection, each one undoable.
    #[test]
    fn words_character_keys() {
        let mut e = ed(&["Small words here"]);
        e.anchor = Pos::new(0, 0);
        e.caret = Pos::new(0, 5);
        let size = e.format_at_caret().size;
        e.key(Key::Char, CTRL_SHIFT, ">", 0);
        assert!(look_at(&e, 0, 1).size.unwrap() > size, "grow");
        e.key(Key::Char, CTRL, "[", 0);
        let grown = look_at(&e, 0, 1).size.unwrap();
        e.key(Key::Char, CTRL, "]", 0);
        assert_eq!(look_at(&e, 0, 1).size, Some(grown + 2), "a point larger");
        e.key(Key::Char, CTRL_SHIFT, "A", 0);
        assert_eq!(look_at(&e, 0, 1).caps, Some(Caps::All));
        e.key(Key::Char, CTRL_SHIFT, "K", 0);
        assert_eq!(look_at(&e, 0, 1).caps, Some(Caps::Small));
        e.key(Key::Char, CTRL_SHIFT, "H", 0);
        assert_eq!(look_at(&e, 0, 1).hidden, Some(true));
        e.key(Key::Char, CTRL_SHIFT, "D", 0);
        assert_eq!(look_at(&e, 0, 1).dstrike, Some(true));
        e.key(Key::Char, CTRL, "=", 0);
        assert_eq!(look_at(&e, 0, 1).vert, Some(VertAlign::Sub));
        e.key(Key::Char, CTRL_SHIFT, "+", 0);
        assert_eq!(look_at(&e, 0, 1).vert, Some(VertAlign::Super));
        assert_eq!(look_at(&e, 0, 7), CharAttrs::default(), "outside the selection");
        assert_eq!(e.key(Key::Char, CTRL, "d", 0), Outcome::Font);
        e.key(Key::Char, CTRL, " ", 0);
        assert_eq!(look_at(&e, 0, 1), CharAttrs::default(), "Clear Formatting");
        e.undo();
        assert_eq!(look_at(&e, 0, 1).vert, Some(VertAlign::Super), "undone");
        assert_eq!(e.key(Key::Char, CTRL_SHIFT, "a", 0), Outcome::Edited, "not Select All");
    }

    #[test]
    fn change_case_keeps_formatting() {
        let mut e = ed(&["hello world. again here"]);
        e.anchor = Pos::new(0, 0);
        e.caret = Pos::new(0, 5);
        e.toggle(Toggle::Bold);
        e.select_all();
        assert!(e.change_case(Case::Upper));
        assert_eq!(texts(&e), ["HELLO WORLD. AGAIN HERE"]);
        assert_eq!(look_at(&e, 0, 2).bold, Some(true));
        assert_eq!(look_at(&e, 0, 8).bold, None);
        e.change_case(Case::Sentence);
        assert_eq!(texts(&e), ["Hello world. Again here"]);
        e.change_case(Case::Title);
        assert_eq!(texts(&e), ["Hello World. Again Here"]);
        e.change_case(Case::Toggle);
        assert_eq!(texts(&e), ["hELLO wORLD. aGAIN hERE"]);
        assert_eq!(recase("straße", Case::Upper, false), "STRAßE", "ß has no one-letter capital");
        // Shift+F3 on a word with no selection: UPPER, lower, Each Word.
        let mut e = ed(&["one two"]);
        e.caret = Pos::new(0, 1);
        e.anchor = e.caret;
        e.key(Key::F(3), SHIFT, "", 0);
        assert_eq!(texts(&e), ["ONE two"]);
        e.key(Key::F(3), SHIFT, "", 0);
        assert_eq!(texts(&e), ["one two"]);
    }

    #[test]
    fn format_painter_and_page_break() {
        let mut e = ed(&["Source target"]);
        e.anchor = Pos::new(0, 0);
        e.caret = Pos::new(0, 6);
        e.toggle(Toggle::Italic);
        e.set_color(Some(0xC00000));
        e.anchor = Pos::new(0, 2);
        e.caret = Pos::new(0, 2);
        e.pick_format();
        e.anchor = Pos::new(0, 7);
        e.caret = Pos::new(0, 13);
        assert!(e.paint_format(false));
        let a = look_at(&e, 0, 9);
        assert_eq!((a.italic, a.color), (Some(true), Some(0xC00000)));
        assert!(e.painter.is_none(), "the mouse's painter is spent");
        // Ctrl+Enter: a page break in the paragraph; plain typing can't put one.
        e.caret = Pos::new(0, 6);
        e.anchor = e.caret;
        e.key(Key::Enter, CTRL, "", 0);
        assert_eq!(texts(&e), ["Source\u{000C} target"]);
        assert!(!e.insert("\u{000C}") && !e.insert("\u{000B}"));
        e.key(Key::Enter, CTRL_SHIFT, "", 0);
        assert_eq!(texts(&e), ["Source\u{000C}\u{000B} target"], "Ctrl+Shift+Enter: a column break");
        assert_eq!(e.pages.pages().len() >= 1, true);
    }

    /// Word's paragraph keys and the paragraph commands each change what
    /// they say and undo in one step.
    #[test]
    fn paragraph_keys_indent_space_and_reset() {
        let mut e = ed(&["one", "two"]);
        let f = |e: &Editor| e.para_format_at_caret();
        e.key(Key::Char, CTRL, "m", 0);
        assert_eq!(f(&e).indent_start, LIST_INDENT);
        e.key(Key::Char, CTRL, "m", 0);
        assert_eq!(f(&e).indent_start, 2 * LIST_INDENT);
        e.key(Key::Char, CTRL_SHIFT, "m", 0);
        assert_eq!(f(&e).indent_start, LIST_INDENT);
        e.key(Key::Char, CTRL_SHIFT, "m", 0);
        e.key(Key::Char, CTRL_SHIFT, "m", 0);
        assert_eq!(f(&e).indent_start, 0, "never before the margin");
        e.key(Key::Char, CTRL, "t", 0);
        assert_eq!((f(&e).indent_start, f(&e).first_line), (LIST_INDENT, -LIST_INDENT), "hanging: text in, first line where it was");
        e.key(Key::Char, CTRL, "2", 0);
        assert_eq!(f(&e).line_spacing, LineSpacing::Multiple(200));
        e.key(Key::Char, CTRL, "5", 0);
        assert_eq!(f(&e).line_spacing, LineSpacing::Multiple(150));
        e.key(Key::Char, CTRL, "0", 0);
        assert_eq!(f(&e).space_before, 240);
        e.key(Key::Char, CTRL, "0", 0);
        assert_eq!(f(&e).space_before, 0);
        e.key(Key::Char, CTRL, "q", 0);
        assert_eq!(e.doc.para(0).unwrap().props, ParaProps::default(), "Ctrl+Q: own formatting off");
        assert!(e.undo());
        assert_eq!(f(&e).line_spacing, LineSpacing::Multiple(150), "undo brings it back");
        assert_eq!(e.doc.para(1).unwrap().props, ParaProps::default(), "the other paragraph untouched");
    }

    /// Borders toggle side by side and restyle together; tabs set, move and
    /// clear; drop caps and the document's settings go through ops.
    #[test]
    fn borders_tabs_drop_caps_and_settings() {
        let mut e = ed(&["boxed"]);
        let look = Border { width: 4, ..Border::default() };
        e.toggle_border(0, look);
        e.toggle_border(1, look);
        let b = e.para_format_at_caret().borders;
        assert!(b.top.is_some() && b.bottom.is_some() && b.start.is_none());
        e.toggle_border(0, look);
        assert!(e.para_format_at_caret().borders.top.is_none(), "a second press takes it off");
        let thick = Border { width: 24, ..look };
        e.restyle_borders(thick);
        let b = e.para_format_at_caret().borders;
        assert_eq!((b.top, b.bottom.map(|x| x.width)), (None, Some(24)), "restyle keeps which sides");
        e.toggle_border(5, look);
        assert_eq!(e.para_format_at_caret().borders.sides().iter().flatten().count(), 4);
        e.toggle_border(6, look);
        assert!(e.para_format_at_caret().borders.is_empty());
        e.set_box(None, Some(Some(0xFFEE00)));
        assert_eq!(e.para_format_at_caret().shading, Some(0xFFEE00));

        e.set_tab(1440, TabAlign::Start, Leader::None, None);
        e.set_tab(720, TabAlign::End, Leader::Dots, None);
        assert_eq!(e.para_format_at_caret().tabs.iter().map(|t| t.pos).collect::<Vec<_>>(), vec![720, 1440], "kept in order");
        e.set_tab(2160, TabAlign::Start, Leader::None, Some(1440));
        assert_eq!(e.para_format_at_caret().tabs.iter().map(|t| t.pos).collect::<Vec<_>>(), vec![720, 2160], "dragged along the ruler");
        e.clear_tab(Some(720));
        assert_eq!(e.para_format_at_caret().tabs.len(), 1);
        e.clear_tab(None);
        assert!(e.para_format_at_caret().tabs.is_empty());

        e.set_drop_cap(Some(DropCap { lines: 3, distance: 0, margin: false }));
        assert_eq!(e.para_format_at_caret().drop_cap.map(|d| d.lines), Some(3));
        assert!(!e.doc.settings.hyphenate);
        e.toggle_hyphenation();
        e.toggle_line_numbers();
        assert!(e.doc.settings.hyphenate && e.doc.settings.line_numbers.is_some());
        e.toggle_suppress_line_numbers();
        assert!(!e.para_format_at_caret().line_numbers);
        assert!(e.undo() && e.undo());
        assert!(e.doc.settings.line_numbers.is_none(), "settings undo too");
    }

    /// A gallery pick makes a list of its own look; Restart and Continue
    /// Numbering change what the items read.
    #[test]
    fn list_gallery_restart_and_continue() {
        let mut e = ed(&["a", "b", "gap", "c", "d"]);
        let labels = |e: &mut Editor| {
            let n = e.numbering();
            (0..5).map(|k| n.label(k).map(|s| s.to_string()).unwrap_or_default()).collect::<Vec<_>>()
        };
        e.anchor = Pos::new(0, 0);
        e.caret = Pos::new(1, 0);
        e.toggle_list(ListKind::Numbered);
        e.anchor = Pos::new(3, 0);
        e.caret = Pos::new(4, 0);
        e.toggle_list(ListKind::Numbered);
        assert_eq!(labels(&mut e), vec!["1.", "2.", "", "1.", "2."], "two lists");
        e.set_caret(Pos::new(3, 0), false);
        assert!(e.continue_numbering());
        assert_eq!(labels(&mut e), vec!["1.", "2.", "", "3.", "4."], "continued");
        assert!(e.restart_numbering(Some(7)));
        assert_eq!(labels(&mut e), vec!["1.", "2.", "", "7.", "8."], "set numbering value");
        let mut def = ListDef::builtin(ListKind::Numbered);
        def.levels[0].format = officina_text::model::NumFormat::UpperRoman;
        def.levels[0].text = "(%1)".into();
        e.set_caret(Pos::new(0, 0), false);
        e.apply_list(ListKind::Numbered, def);
        let l = labels(&mut e);
        assert_eq!(l[0], "(I)", "{l:?}");
        assert!(e.set_list_level(0, |lv| lv.start = 4));
        assert_eq!(labels(&mut e)[0], "(IV)");
    }

    #[test]
    fn toc_options_update_undo_and_follow() {
        use officina_text::model::TocStyle;
        let mut d = TextDoc::new();
        d.blocks.remove(0);
        let h1 = d.styles.by_name("Heading 1").unwrap();
        let h2 = d.styles.by_name("Heading 2").unwrap();
        let h3 = d.styles.by_name("Heading 3").unwrap();
        d.push_para("Intro", h1, vec![]);
        d.push_para("Body one", 0, vec![]);
        d.push_para("Details", h2, vec![]);
        d.push_para("Fine print", h3, vec![]);
        let mut e = Editor::new(d, Rc::new(FixedFonts));
        e.set_caret(Pos::new(0, 0), false);

        let depth1 = TocOptions { max_level: 1, style: TocStyle::Classic, leader: Leader::Dots, show_page_numbers: true };
        assert!(e.insert_toc_with(depth1));
        assert_eq!(fields::toc_range(&e.doc, None), Some((0, 1)));
        assert_eq!(e.toc_options(), depth1);

        // Changing options updates the existing TOC in one undo step.
        let modern = TocOptions { max_level: 3, style: TocStyle::Modern, leader: Leader::Dashes, show_page_numbers: true };
        assert!(e.set_toc_options(modern));
        assert_eq!(fields::toc_range(&e.doc, None), Some((0, 3)));
        assert_eq!(e.toc_options(), modern);
        assert_eq!(e.doc.attrs.get(e.doc.para(0).unwrap().attr_at(0)).bold, Some(true));
        assert_eq!(e.doc.para(0).unwrap().props.tabs.as_ref().unwrap()[0].leader, Leader::Dashes);

        // Clicking / following the third TOC entry jumps to "Fine print".
        assert!(e.follow_toc_at(2));
        assert_eq!(e.doc.para(e.caret.block).unwrap().text, "Fine print");

        // One undo reverts both the TOC entries and the TOC options.
        assert!(e.undo());
        assert_eq!(fields::toc_range(&e.doc, None), Some((0, 1)));
        assert_eq!(e.toc_options(), depth1);
    }

    #[test]
    fn bookmarks_and_hyperlinks_edit_remove_ctrl_k_and_follow() {
        let mut e = ed(&["Go to destination or visit site.", "Destination paragraph here."]);
        // Ctrl+K requests the Hyperlink bar; Ctrl+Shift+K stays SmallCaps.
        assert_eq!(e.key(Key::Char, CTRL, "k", 0), Outcome::Hyperlink);
        assert_eq!(e.key(Key::Char, CTRL_SHIFT, "k", 0), Outcome::Edited);

        // Insert bookmark at mid-paragraph offset in block 1.
        e.set_caret(Pos::new(1, 12), false);
        assert!(!e.insert_bookmark("bad name"));
        assert!(!e.insert_bookmark("a#b"));
        assert!(e.insert_bookmark("dest"));
        assert_eq!(e.bookmarks(), vec![("dest".to_string(), 1, 12)]);

        // Create an internal bookmark link on "destination" (bytes 6..17 of block 0).
        e.anchor = Pos::new(0, 6);
        e.caret = Pos::new(0, 17);
        assert!(e.set_link("#dest", None));
        assert_eq!(e.link_at_caret().map(|x| x.0), Some("#dest".to_string()));
        assert_eq!(e.doc.attrs.get(e.doc.para(0).unwrap().attr_at(8)).color, Some(LINK_COLOR));

        // Follow internal link -> jumps to exact bookmark position.
        assert_eq!(e.follow_at(Pos::new(0, 8)), Some(Follow::Bookmark("dest".to_string())));
        assert_eq!(e.caret, Pos::new(1, 12));

        // Edit the link from caret (no selection) to an external URL and new display text.
        e.set_caret(Pos::new(0, 8), false);
        assert!(e.set_link("https://example.org/", Some("docs")));
        assert!(e.doc.para(0).unwrap().text.starts_with("Go to docs or"));
        assert_eq!(e.follow_at(Pos::new(0, 7)), Some(Follow::External("https://example.org/".to_string())));

        // Remove the link (one undo step) and undo restores it.
        e.set_caret(Pos::new(0, 7), false);
        assert!(e.remove_link());
        assert_eq!(e.link_at_caret(), None);
        assert!(e.undo());
        e.set_caret(Pos::new(0, 7), false);
        assert_eq!(e.link_at_caret().map(|x| x.0), Some("https://example.org/".to_string()));

        // Insert a brand-new link at the caret without selection; typing after is unlinked.
        e.set_caret(Pos::new(1, 0), false);
        assert!(e.set_link("#dest", Some("Jump")));
        assert!(e.insert(" "));
        assert!(e.doc.para(1).unwrap().text.starts_with("Jump Destination"));
        assert_eq!(e.doc.attrs.get(e.doc.para(1).unwrap().attr_at(0)).link.as_deref(), Some("#dest"));
        assert_eq!(e.doc.attrs.get(e.doc.para(1).unwrap().attr_at(4)).link, None);

        // Delete bookmark and verify undo restores it.
        assert!(e.delete_bookmark("dest"));
        assert!(e.bookmarks().is_empty());
        assert!(!e.goto_bookmark("dest"));
        assert!(e.undo());
        assert!(e.goto_bookmark("dest"));
        assert_eq!(e.caret.block, 1);
    }

    #[test]
    fn broader_xrefs_follow_and_note_settings_undo_redo() {
        use officina_text::fields::XrefKind;
        use officina_text::model::{NoteNumFormat, NoteOptions, NoteRestart, NoteSeparator, NoteSettings};

        let mut d = TextDoc::new();
        d.blocks.remove(0);
        let h1 = d.styles.by_name("Heading 1").unwrap();
        d.push_para("Overview", h1, vec![]);
        for s in ["Alpha step", "Beta step", "Note anchor.", "Refs: "] {
            d.push_para(s, 0, vec![]);
        }
        let mut e = Editor::new(d, Rc::new(FixedFonts));
        // Bookmark on block 0.
        e.set_caret(Pos::new(0, 0), false);
        assert!(e.insert_bookmark("intro_bm"));

        // Numbered list on blocks 1..=2.
        e.anchor = Pos::new(1, 0);
        e.caret = Pos::new(2, 4);
        e.toggle_list(ListKind::Numbered);

        // Caption inserted after block 2 -> lands at block 3.
        e.set_caret(Pos::new(2, 0), false);
        e.insert_caption(CaptionKind::Figure);
        e.insert("Architecture");

        // Footnote & endnote on block 4 ("Note anchor.").
        e.set_caret(Pos::new(4, 11), false);
        let fn_id = e.insert_note(NoteKind::Foot, "Footnote detail").unwrap();
        let en_id = e.insert_note(NoteKind::End, "Endnote detail").unwrap();

        // Enumerate targets for every XrefKind.
        assert_eq!(e.xref_targets(XrefKind::Heading).len(), 1);
        assert_eq!(e.xref_targets(XrefKind::Bookmark).len(), 1);
        assert_eq!(e.xref_targets(XrefKind::Caption).len(), 1);
        assert_eq!(e.xref_targets(XrefKind::NumberedItem).len(), 2);
        assert_eq!(e.xref_targets(XrefKind::Footnote).len(), 1);
        assert_eq!(e.xref_targets(XrefKind::Endnote).len(), 1);

        let bm_blk = e.xref_targets(XrefKind::Bookmark)[0].block;
        let cap_blk = e.xref_targets(XrefKind::Caption)[0].block;
        let num_blk = e.xref_targets(XrefKind::NumberedItem)[1].block;
        let fn_t = e.xref_targets(XrefKind::Footnote)[0].note.unwrap();
        let en_t = e.xref_targets(XrefKind::Endnote)[0].note.unwrap();
        assert_eq!((fn_t, en_t), (fn_id, en_id));

        // Invalid NoteRef is rejected.
        assert!(!e.insert_field(Field::NoteRef(999)));

        // Insert fields in the last paragraph (block 5: "Refs: ").
        e.set_caret(Pos::new(5, 6), false);
        assert!(e.insert_field(Field::TextRef(bm_blk)));
        e.insert(" ");
        assert!(e.insert_field(Field::TextRef(cap_blk)));
        e.insert(" ");
        assert!(e.insert_field(Field::NumRef(num_blk)));
        e.insert(" ");
        assert!(e.insert_field(Field::NoteRef(fn_id)));
        e.insert(" ");
        assert!(e.insert_field(Field::NoteRef(en_id)));
        while !e.paginate(Duration::from_secs(5)) {}

        let p = e.doc.para(5).unwrap();
        let fields = e.doc.fields_in(p);
        assert_eq!(fields.len(), 5);
        assert_eq!(e.doc.field_text(fields[0].1), "Overview");
        assert_eq!(e.doc.field_text(fields[1].1), "Figure 1: Architecture");
        assert_eq!(e.doc.field_text(fields[2].1), "2.");
        assert_eq!(e.doc.field_text(fields[3].1), "1");
        assert_eq!(e.doc.field_text(fields[4].1), "i");

        // Follow NumRef -> jumps to numbered item block 2.
        assert_eq!(e.follow_at(Pos::new(5, fields[2].0)), Some(Follow::Xref(2)));
        assert_eq!(e.caret, Pos::new(2, 0));
        // Follow NoteRef -> jumps to exact note anchor offset on block 4.
        let anchor_pos = e.doc.anchor_of(fn_id).unwrap();
        assert_eq!(e.follow_at(Pos::new(5, fields[3].0)), Some(Follow::Xref(anchor_pos.0)));
        assert_eq!(e.caret, Pos::new(anchor_pos.0, anchor_pos.1));

        // Update document-wide note settings and verify labels + NoteRef update + undo.
        let custom = NoteOptions {
            footnote: NoteSettings {
                format: NoteNumFormat::Symbol,
                start: 1,
                restart: NoteRestart::Continuous,
                separator: NoteSeparator::Double,
            },
            endnote: NoteSettings {
                format: NoteNumFormat::UpperLetter,
                start: 3,
                restart: NoteRestart::Continuous,
                separator: NoteSeparator::FullWidth,
            },
        };
        assert!(e.set_note_options(custom));
        assert!(!e.set_note_options(custom));
        assert_eq!(e.doc.note_label(fn_id), "*");
        assert_eq!(e.doc.note_label(en_id), "C");
        assert_eq!(e.doc.field_text(Field::NoteRef(fn_id)), "*");
        assert_eq!(e.doc.field_text(Field::NoteRef(en_id)), "C");

        // Section-level note override and undo.
        e.set_caret(Pos::new(4, 0), false);
        let mut sec_opts = custom;
        sec_opts.footnote.format = NoteNumFormat::UpperRoman;
        sec_opts.footnote.start = 4;
        assert!(e.set_section_note_options(Some(sec_opts)));
        assert_eq!(e.section_note_options(), Some(sec_opts));
        assert_eq!(e.doc.note_label(fn_id), "IV");
        assert!(e.undo());
        assert_eq!(e.section_note_options(), None);
        assert_eq!(e.doc.note_label(fn_id), "*");
        assert!(e.undo());
        assert_eq!(e.note_options(), NoteOptions::default());
        assert_eq!(e.doc.note_label(fn_id), "1");
        assert_eq!(e.doc.note_label(en_id), "i");
    }

    #[test]
    fn index_marks_generated_index_citations_and_bibliography_edit_and_undo() {
        use officina_text::model::{BibSource, BibStyle, SourceKind};
        let mut e = ed(&["Alpha topic", "Beta topic", ""]);
        // Mark two XE entries (one with subentry) and verify caret glides over invisible XE mark.
        e.set_caret(Pos::new(0, 0), false);
        e.set_caret(Pos::new(0, 5), true); // select "Alpha"
        assert!(e.mark_index_entry("Alpha", None));
        assert_eq!(e.index_marks().len(), 1);
        // Selected text was NOT deleted!
        assert!(e.doc.para(0).unwrap().text.starts_with("Alpha"));

        e.set_caret(Pos::new(1, 4), false);
        assert!(e.mark_index_entry("Beta", Some("sub")));
        assert_eq!(e.index_marks().len(), 2);

        // Insert Index at end, verify alphabetical groups and follow_at / goto_index_mark.
        e.set_caret(Pos::new(2, 0), false);
        assert!(e.insert_index());
        assert!(e.has_index());
        let (ifirst, iend) = fields::index_list_range(&e.doc, None).unwrap();
        assert_eq!(iend - ifirst, 5, "A, Alpha, B, Beta, sub");
        assert_eq!(e.follow_at(Pos::new(ifirst + 1, 0)), Some(Follow::Index(0)));
        assert_eq!(e.caret.block, 0);
        assert_eq!(e.follow_at(Pos::new(ifirst + 4, 0)), Some(Follow::Index(1)));
        assert_eq!(e.caret.block, 1);

        // Undo Insert Index and remove mark cleanly.
        assert!(e.undo());
        assert!(!e.has_index());
        let m0 = e.index_marks()[0].clone();
        assert!(e.remove_index_mark(m0.block_index, m0.offset));
        assert_eq!(e.index_marks().len(), 1);
        assert!(e.undo());
        assert_eq!(e.index_marks().len(), 2);

        // Citations & Bibliography: add two sources, cite, generate bibliography, switch styles, undo.
        let s1 = e
            .add_source(BibSource {
                tag: "Zed21".into(),
                kind: SourceKind::Book,
                author: "Zed, Zara".into(),
                title: "Zed Book".into(),
                year: "2021".into(),
                publisher: "Press".into(),
                journal: "".into(),
                url: "".into(),
            })
            .unwrap();
        // Duplicate tag is refused.
        assert!(e.add_source(BibSource { tag: "Zed21".into(), ..Default::default() }).is_none());
        let s2 = e
            .add_source(BibSource {
                tag: "Ace24".into(),
                kind: SourceKind::Article,
                author: "Ace, Ada".into(),
                title: "Ace Paper".into(),
                year: "2024".into(),
                publisher: "IEEE".into(),
                journal: "Trans".into(),
                url: "".into(),
            })
            .unwrap();
        assert_eq!(e.sources().len(), 2);

        e.set_caret(Pos::new(0, 0), false);
        assert!(e.insert_citation(s1));
        assert!(e.insert_citation(s2));
        while !e.paginate(Duration::from_secs(5)) {}
        assert_eq!(e.doc.field_text(Field::Citation(s1)), "(Zed, 2021)");
        assert_eq!(e.doc.field_text(Field::Citation(s2)), "(Ace, 2024)");

        e.set_caret(Pos::new(2, 0), false);
        assert!(e.insert_bibliography());
        assert!(e.has_bibliography());
        let (bf, be) = fields::bib_range(&e.doc, None).unwrap();
        assert_eq!(be - bf, 2);
        assert!(e.doc.para(bf).unwrap().text.starts_with("Ace, A. (2024)"));

        // Switch style to IEEE -> updates citations AND refreshes existing bibliography in one undo step!
        assert!(e.set_bib_style(BibStyle::Ieee));
        while !e.paginate(Duration::from_secs(5)) {}
        assert_eq!(e.doc.field_text(Field::Citation(s1)), "[1]");
        assert_eq!(e.doc.field_text(Field::Citation(s2)), "[2]");
        let (bf, _) = fields::bib_range(&e.doc, None).unwrap();
        assert!(e.doc.para(bf).unwrap().text.starts_with("[1] Z. Zed"));
        assert_eq!(e.follow_field(Field::Citation(s2)), Some(Follow::Bibliography(bf + 1)));

        // Undo style switch restores APA citations and bibliography!
        assert!(e.undo());
        while !e.paginate(Duration::from_secs(5)) {}
        assert_eq!(e.bib_style(), BibStyle::Apa);
        assert_eq!(e.doc.field_text(Field::Citation(s1)), "(Zed, 2021)");
        assert!(e.doc.para(bf).unwrap().text.starts_with("Ace, A. (2024)"));
    }

    #[test]
    fn equations_insert_edit_undo_point_hit_and_reject_hostile() {
        let mut d = TextDoc::new();
        d.blocks.update(0, |b| b.as_para_mut().unwrap().text = "Root: ".into());
        let mut e = Editor::new(d, Rc::new(FixedFonts));
        e.set_caret(Pos::new(0, 6), false);

        // Alt+= opens Equation bar.
        assert_eq!(e.key(Key::Char, Modifiers { alt: true, ..NO }, "=", 0), Outcome::Equation);

        // Hostile deeply-nested equation fails cleanly without modifying doc.
        let deep = "(".repeat(70) + "x" + &")".repeat(70);
        assert!(e.insert_equation(&deep, false).is_err());
        assert_eq!(e.doc.para(0).unwrap().text, "Root: ");

        // Inline equation insert, then typing after it keeps plain text.
        let pos = e.insert_equation("x = (-b ± √(b^2-4ac))/(2a)", false).unwrap();
        assert_eq!(pos, Pos::new(0, 6));
        e.insert(" ok");
        assert!(e.doc.para(0).unwrap().text.ends_with(" ok"));
        assert!(e.doc.attrs.get(e.doc.para(0).unwrap().attr_at(10)).equation.is_none());

        // Move caret back to equation, inspect & hit-test, update to display/new expr, undo/redo.
        e.set_caret(Pos::new(0, 6), false);
        let (epos, eq) = e.equation_at_caret().unwrap();
        assert_eq!(epos, Pos::new(0, 6));
        assert_eq!(eq.to_linear(), "x = (-b ± √(b^2 - 4ac))/(2a)");

        while !e.paginate(Duration::from_secs(5)) {}
        let (pg, bx, by, bw, bh) = e.equation_box(0, 6).unwrap();
        assert!(bw > 0 && bh > 0);
        let hit = e.equation_at_point(pg, bx + bw / 2, by + bh / 2).unwrap();
        assert_eq!(hit.0, Pos::new(0, 6));

        assert!(e.update_equation(Pos::new(0, 6), "∑_{i=1}^n i^2", Some(true)).unwrap());
        assert!(e.equation_at_caret().unwrap().1.display);
        assert!(e.undo());
        e.set_caret(Pos::new(0, 6), false);
        assert!(!e.equation_at_caret().unwrap().1.display);

        // Display equation on non-empty paragraph creates centered block after it.
        e.set_caret(Pos::new(0, e.len(0)), false);
        let dpos = e.insert_equation("E = mc^2", true).unwrap();
        assert_eq!(dpos, Pos::new(1, 0));
        assert_eq!(e.doc.para(1).unwrap().props.align, Some(Align::Center));
        assert!(e.equation_at_caret().unwrap().1.display);
    }
}

/// `src`'s set paragraph settings over `dst`'s.
fn merge_para(dst: &mut ParaProps, src: &ParaProps) {
    macro_rules! m { ($($f:ident),*) => { $( if src.$f.is_some() { dst.$f = src.$f.clone(); } )* } }
    m!(align, indent_start, indent_end, first_line, space_before, space_after, line_spacing, keep_with_next, keep_together, page_break_before, widows, outline_level, tabs);
}

/// `src`'s set character settings over `dst`'s.
fn merge_chars(dst: &mut CharAttrs, src: &CharAttrs) {
    macro_rules! m { ($($f:ident),*) => { $( if src.$f.is_some() { dst.$f = src.$f.clone(); } )* } }
    m!(bold, italic, underline, strike, size, color, highlight, family, caps, hidden, dstrike, spacing, scale, effects);
}

/// Takes off a run's own look (what a character style gives).
fn shed_chars(a: &mut CharAttrs) {
    (a.bold, a.italic, a.underline, a.strike, a.size, a.color, a.highlight, a.family) = (None, None, None, None, None, None, None, None);
    (a.caps, a.hidden, a.dstrike, a.spacing, a.scale, a.effects) = (None, None, None, None, None, None);
}

/// Orders two positions into `(start, end)`.
#[inline]
pub(crate) fn ordered_selection(anchor: Pos, caret: Pos) -> (Pos, Pos) {
    if anchor <= caret { (anchor, caret) } else { (caret, anchor) }
}

/// Clamps `p` into a block count and UTF-8 char boundary of `block_text`.
#[inline]
pub(crate) fn clamp_pos_in_doc(p: Pos, block_count: usize, block_text: &str) -> Pos {
    let b = p.block.min(block_count.saturating_sub(1));
    let raw = (p.at as usize).min(block_text.len()).min(u32::MAX as usize);
    let at = block_text.floor_char_boundary(raw);
    Pos::new(b, at as u32)
}

/// Clamps a review edit index into `0..len`, returning `None` when empty.
#[inline]
pub(crate) const fn clamp_review_index(i: usize, len: usize) -> Option<usize> {
    if len == 0 {
        None
    } else if i < len {
        Some(i)
    } else {
        Some(len - 1)
    }
}

#[cfg(test)]
mod w21_tests {
    use super::*;

    #[test]
    fn selection_clamp_and_review_helpers() {
        let p1 = Pos::new(0, 2);
        let p2 = Pos::new(1, 0);
        assert_eq!(ordered_selection(p2, p1), (p1, p2));
        let clamped = clamp_pos_in_doc(Pos::new(99, 3), 2, "a😀b");
        assert_eq!(clamped, Pos::new(1, 1));
        assert_eq!(clamp_review_index(0, 0), None);
        assert_eq!(clamp_review_index(10, 3), Some(2));
        assert_eq!(clamp_review_index(1, 3), Some(1));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_ordered_selection() {
        let a = Pos::new(kani::any(), kani::any());
        let c = Pos::new(kani::any(), kani::any());
        let (lo, hi) = ordered_selection(a, c);
        assert!(lo <= hi);
        assert!((lo == a && hi == c) || (lo == c && hi == a));
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_clamp_pos_in_doc() {
        let text = "aé😀b";
        let block_count: usize = kani::any();
        let p = Pos::new(kani::any(), kani::any());
        let res = clamp_pos_in_doc(p, block_count, text);
        if block_count > 0 {
            assert!(res.block < block_count);
        } else {
            assert_eq!(res.block, 0);
        }
        assert!(text.is_char_boundary(res.at as usize));
        assert!((res.at as usize) <= text.len());
    }

    #[kani::proof]
    fn verify_clamp_review_index() {
        let i: usize = kani::any();
        let len: usize = kani::any();
        match clamp_review_index(i, len) {
            None => assert_eq!(len, 0),
            Some(idx) => {
                assert!(idx < len);
                assert!(idx <= i);
            }
        }
    }
}
