//! References bars: Table of Contents… (levels, style, leader, page numbers),
//! Bookmark… (add, delete, go to), Hyperlink… / Ctrl+K (create, edit, remove
//! external URL or internal bookmark links), Footnote & Endnote Settings…,
//! Index… (Mark Entry `XE`, browse/navigate marks, Insert/Update Index),
//! Citation… (manage sources, APA/Chicago/IEEE, Insert Citation), and
//! Bibliography… (style, Insert/Update Bibliography).

use std::cell::RefCell;

use officina_text::fields;
use officina_text::model::{BibSource, BibStyle, Leader, MAX_LIST_START, NoteKind, NoteNumFormat, NoteRestart, NoteSeparator, NoteSettings, SourceKind, TocStyle};
use pergola::geom::Rect;
use pergola::node::Node;
use pergola::theme::{font, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::text_edit::TextEdit;
use pergola::widgets::{Button, MenuButton, MenuItem, MenuState, TextField};
use pergola::{Mutable, TextStyle};

use crate::app::{Cmd, Write, FIND_H, MARGIN_H, TOOLBAR_H};

/// Which reference bar is open under the toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefBarKind {
    Toc,
    Bookmark,
    Hyperlink,
    NoteSettings,
    Index,
    Citation,
    Bibliography,
    Equation,
}

/// State of the active reference bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefBar {
    pub open: Option<RefBarKind>,
    /// Selected bookmark index in the Bookmark bar.
    pub bm_at: usize,
    /// Selected XE mark index in the Index bar.
    pub index_at: usize,
    /// Selected source index in the Citation bar.
    pub source_at: usize,
    /// Source type for a newly added bibliography source.
    pub source_kind: SourceKind,
    /// Whether the caret or selection held an existing link when Hyperlink… opened.
    pub link_editing: bool,
    /// Which note stream (Footnotes vs Endnotes) the Note Settings bar edits.
    pub note_kind: NoteKind,
    /// Whether Note Settings edits the current section's override (true) or the document (false).
    pub note_section: bool,
    /// Whether Equation bar inserts as Display (true) or Inline (false).
    pub eq_display: bool,
    /// Existing equation position being edited, if any.
    pub eq_pos: Option<(usize, u32)>,
    pub message: String,
}

impl Default for RefBar {
    fn default() -> Self {
        RefBar {
            open: None,
            bm_at: 0,
            index_at: 0,
            source_at: 0,
            source_kind: SourceKind::Book,
            link_editing: false,
            note_kind: NoteKind::Foot,
            note_section: false,
            eq_display: true,
            eq_pos: None,
            message: String::new(),
        }
    }
}

/// Widgets state for the reference bars.
pub struct RefUi {
    pub toc_style: Mutable<MenuState>,
    pub toc_leader: Mutable<MenuState>,
    pub bm_name: Mutable<TextEdit>,
    pub link_url: Mutable<TextEdit>,
    pub link_text: Mutable<TextEdit>,
    pub link_bm_menu: Mutable<MenuState>,
    pub pending_link: RefCell<Option<String>>,
    pub xref_kind: Mutable<MenuState>,
    pub note_fmt: Mutable<MenuState>,
    pub note_restart: Mutable<MenuState>,
    pub note_sep: Mutable<MenuState>,
    pub idx_main: Mutable<TextEdit>,
    pub idx_sub: Mutable<TextEdit>,
    pub bib_style: Mutable<MenuState>,
    pub src_kind: Mutable<MenuState>,
    pub src_tag: Mutable<TextEdit>,
    pub src_author: Mutable<TextEdit>,
    pub src_title: Mutable<TextEdit>,
    pub src_year: Mutable<TextEdit>,
    pub src_pub: Mutable<TextEdit>,
    pub eq_linear: Mutable<TextEdit>,
}

impl Default for RefUi {
    fn default() -> Self {
        RefUi {
            toc_style: Mutable::new(MenuState::default()),
            toc_leader: Mutable::new(MenuState::default()),
            bm_name: Mutable::new(TextEdit::new("")),
            link_url: Mutable::new(TextEdit::new("")),
            link_text: Mutable::new(TextEdit::new("")),
            link_bm_menu: Mutable::new(MenuState::default()),
            pending_link: RefCell::new(None),
            xref_kind: Mutable::new(MenuState::default()),
            note_fmt: Mutable::new(MenuState::default()),
            note_restart: Mutable::new(MenuState::default()),
            note_sep: Mutable::new(MenuState::default()),
            idx_main: Mutable::new(TextEdit::new("")),
            idx_sub: Mutable::new(TextEdit::new("")),
            bib_style: Mutable::new(MenuState::default()),
            src_kind: Mutable::new(MenuState::default()),
            src_tag: Mutable::new(TextEdit::new("")),
            src_author: Mutable::new(TextEdit::new("")),
            src_title: Mutable::new(TextEdit::new("")),
            src_year: Mutable::new(TextEdit::new("")),
            src_pub: Mutable::new(TextEdit::new("")),
            eq_linear: Mutable::new(TextEdit::new("")),
        }
    }
}

/// Commands for the Table of Contents…, Bookmark…, Hyperlink…, and Note Settings… bars.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefCmd {
    TocOpen,
    /// Step max heading level up (true) or down (false), within 1..=9.
    TocLevel(bool),
    /// Pick `TocStyle::ALL[i]`.
    TocStyle(usize),
    /// Pick `TOC_LEADERS[i]`.
    TocLeader(usize),
    /// Toggle page numbers in the TOC.
    TocPageNumbers,
    /// Insert or update the TOC using the current options.
    TocApply,
    BookmarkOpen,
    BookmarkAdd,
    /// Cycle selected bookmark forward (true) or backward (false).
    BookmarkMove(bool),
    BookmarkGoTo,
    BookmarkDelete,
    LinkOpen,
    /// Fill `#<bookmark>` from live bookmark index `i`.
    LinkPickBookmark(usize),
    LinkApply,
    LinkRemove,
    /// Follow the `#bookmark` currently in the Hyperlink bar.
    LinkFollow,
    /// Report an external hyperlink clicked in the document.
    FollowExternal,
    NoteSettingsOpen,
    /// Switch Note Settings between Footnotes and Endnotes.
    NoteKind(NoteKind),
    /// Switch Note Settings between Document (false) and This Section (true).
    NoteScope(bool),
    /// Pick `NoteNumFormat::ALL[i]`.
    NoteFormat(usize),
    /// Step starting number up (true) or down (false).
    NoteStart(bool),
    /// Pick `NOTE_RESTARTS[i]`.
    NoteRestart(usize),
    /// Pick `NOTE_SEPARATORS[i]`.
    NoteSeparator(usize),
    /// Clear the per-section note settings override back to Document defaults.
    NoteSectionReset,
    /// Open `Insert ▸ Index…` bar.
    IndexOpen,
    /// Mark an `XE` entry at the caret / selection end.
    IndexMark,
    /// Insert or update the generated alphabetical index.
    IndexApply,
    /// Cycle through marked `XE` entries forward (true) or backward (false).
    IndexMove(bool),
    /// Jump caret to the currently selected `XE` mark.
    IndexGoTo,
    /// Remove the currently selected `XE` mark.
    IndexDelete,
    /// Open `Insert ▸ Citation…` bar.
    CitationOpen,
    /// Switch citation/bibliography style (`BibStyle::ALL[i]`).
    BibStyle(usize),
    /// Pick source kind (`SourceKind::ALL[i]`) for adding a source.
    SourceKind(usize),
    /// Add a bibliography source to the document store.
    SourceAdd,
    /// Cycle selected bibliography source forward (true) or backward (false).
    SourceMove(bool),
    /// Delete the selected bibliography source from the document store.
    SourceDelete,
    /// Insert an inline citation for the selected bibliography source.
    CitationInsert,
    /// Open `Insert ▸ Bibliography…` bar.
    BibOpen,
    /// Insert or update the generated bibliography.
    BibApply,
    /// Open `Insert ▸ Equation…` (or `Alt+=`) bar.
    EquationOpen,
    /// Insert or update the equation from linear form.
    EquationApply,
    /// Toggle between Display and Inline equation mode.
    EquationDisplay,
    /// Insert a linear-form snippet from [`EQ_SNIPPETS`].
    EquationSnippet(usize),
    Close,
}

/// Quick symbol/template snippets on the Equation bar: `(button_label, linear_snippet)`.
pub const EQ_SNIPPETS: [(&str, &str); 14] = [
    ("a/b", "()/()"),
    ("xⁿ", "^"),
    ("xₙ", "_"),
    ("√", "√()"),
    ("ⁿ√", "root(n, )"),
    ("∑", "∑_{i=1}^n "),
    ("∫", "∫_a^b "),
    ("∏", "∏_{i=1}^n "),
    ("[∶]", "matrix(a, b; c, d)"),
    ("±", "±"),
    ("≠", "≠"),
    ("≤", "≤"),
    ("≥", "≥"),
    ("∞", "∞"),
];

/// Leader choices in the TOC options bar.
pub const TOC_LEADERS: [(&str, Leader); 4] = [
    ("Dots", Leader::Dots),
    ("Dashes", Leader::Dashes),
    ("Line", Leader::Line),
    ("None", Leader::None),
];

/// Restart mode choices in the Note Settings bar.
pub const NOTE_RESTARTS: [(&str, NoteRestart); 3] = [
    ("Continuous", NoteRestart::Continuous),
    ("Each Section", NoteRestart::Section),
    ("Each Page", NoteRestart::Page),
];

/// Separator line choices in the Note Settings bar.
pub const NOTE_SEPARATORS: [(&str, NoteSeparator); 4] = [
    ("Standard", NoteSeparator::Standard),
    ("Full Width", NoteSeparator::FullWidth),
    ("Double", NoteSeparator::Double),
    ("None", NoteSeparator::None),
];

impl Write {
    pub(crate) fn ref_bar_height(&self) -> f32 {
        match self.refs.get_cloned().open {
            Some(RefBarKind::Hyperlink | RefBarKind::NoteSettings | RefBarKind::Index | RefBarKind::Citation | RefBarKind::Equation) => MARGIN_H,
            Some(RefBarKind::Toc | RefBarKind::Bookmark | RefBarKind::Bibliography) => FIND_H,
            None => 0.0,
        }
    }

    pub(crate) fn handle_ref_cmd(&self, c: RefCmd) {
        let mut rb = self.refs.get_cloned();
        let ed = self.doc.borrow().ed.clone();
        match c {
            RefCmd::Close => {
                self.refs.set(RefBar::default());
                self.changed();
                return;
            }
            RefCmd::FollowExternal => {
                if let Some(url) = self.refs_ui.pending_link.borrow_mut().take() {
                    self.status(&format!("Link: {url}"));
                }
                return;
            }
            RefCmd::TocOpen => {
                rb = RefBar { open: Some(RefBarKind::Toc), ..RefBar::default() };
            }
            RefCmd::TocLevel(up) => {
                let mut opts = ed.borrow().toc_options();
                opts.max_level = if up { opts.max_level.saturating_add(1).min(9) } else { opts.max_level.saturating_sub(1).max(1) };
                ed.borrow_mut().set_toc_options(opts);
                rb.message.clear();
            }
            RefCmd::TocStyle(i) => {
                let mut opts = ed.borrow().toc_options();
                opts.style = TocStyle::ALL[i.min(TocStyle::ALL.len() - 1)];
                ed.borrow_mut().set_toc_options(opts);
                rb.message.clear();
            }
            RefCmd::TocLeader(i) => {
                let mut opts = ed.borrow().toc_options();
                opts.leader = TOC_LEADERS[i.min(TOC_LEADERS.len() - 1)].1;
                ed.borrow_mut().set_toc_options(opts);
                rb.message.clear();
            }
            RefCmd::TocPageNumbers => {
                let mut opts = ed.borrow().toc_options();
                opts.show_page_numbers = !opts.show_page_numbers;
                ed.borrow_mut().set_toc_options(opts);
                rb.message.clear();
            }
            RefCmd::TocApply => {
                let opts = ed.borrow().toc_options();
                let had = fields::toc_range(&ed.borrow().doc, None).is_some();
                if ed.borrow_mut().insert_toc_with(opts) {
                    rb.message = if had { "Table of contents updated.".into() } else { "Table of contents inserted.".into() };
                } else {
                    rb.message = if had { "Table of contents is up to date.".into() } else { "Add a heading first.".into() };
                }
            }
            RefCmd::BookmarkOpen => {
                let n = ed.borrow().bookmarks().len();
                self.refs_ui.bm_name.set(TextEdit::new(""));
                rb = RefBar { open: Some(RefBarKind::Bookmark), bm_at: rb.bm_at.min(n.saturating_sub(1)), ..RefBar::default() };
            }
            RefCmd::BookmarkAdd => {
                let name = self.refs_ui.bm_name.get_cloned().text().trim().to_string();
                if ed.borrow_mut().insert_bookmark(&name) {
                    let bms = ed.borrow().bookmarks();
                    rb.bm_at = bms.iter().position(|b| b.0 == name).unwrap_or(0);
                    rb.message = format!("Bookmark “{name}” saved.");
                    self.refs_ui.bm_name.set(TextEdit::new(""));
                } else {
                    rb.message = "Enter a name without spaces or #.".into();
                }
            }
            RefCmd::BookmarkMove(fwd) => {
                let n = ed.borrow().bookmarks().len();
                if n > 0 {
                    rb.bm_at = if fwd { (rb.bm_at + 1) % n } else { (rb.bm_at + n - 1) % n };
                    rb.message.clear();
                }
            }
            RefCmd::BookmarkGoTo => {
                let name = ed.borrow().bookmarks().get(rb.bm_at).map(|b| b.0.clone());
                if let Some(name) = name {
                    if ed.borrow_mut().goto_bookmark(&name) {
                        self.reveal_caret();
                        rb.message = format!("Moved to “{name}”.");
                    }
                }
            }
            RefCmd::BookmarkDelete => {
                let name = ed.borrow().bookmarks().get(rb.bm_at).map(|b| b.0.clone());
                if let Some(name) = name {
                    if ed.borrow_mut().delete_bookmark(&name) {
                        let n = ed.borrow().bookmarks().len();
                        rb.bm_at = rb.bm_at.min(n.saturating_sub(1));
                        rb.message = format!("Removed “{name}”.");
                    }
                }
            }
            RefCmd::LinkOpen => {
                let (url, text, editing) = match ed.borrow().link_at_caret() {
                    Some((u, t, _)) => (u, t, true),
                    None => (String::new(), ed.borrow().selected_text(), false),
                };
                self.refs_ui.link_url.set(TextEdit::new(&url));
                self.refs_ui.link_text.set(TextEdit::new(&text));
                rb = RefBar { open: Some(RefBarKind::Hyperlink), link_editing: editing, ..RefBar::default() };
            }
            RefCmd::LinkPickBookmark(i) => {
                if let Some((name, _, _)) = ed.borrow().bookmarks().get(i) {
                    self.refs_ui.link_url.set(TextEdit::new(&format!("#{name}")));
                    rb.message = format!("Target: bookmark “{name}”.");
                }
            }
            RefCmd::LinkApply => {
                let url = self.refs_ui.link_url.get_cloned().text().to_string();
                let text = self.refs_ui.link_text.get_cloned().text().to_string();
                let disp = (!text.is_empty()).then_some(text.as_str());
                if ed.borrow_mut().set_link(&url, disp) {
                    self.refs.set(RefBar::default());
                    self.status("Hyperlink saved.");
                    self.changed();
                    return;
                }
                rb.message = "Enter a valid URL or #bookmark.".into();
            }
            RefCmd::LinkRemove => {
                if ed.borrow_mut().remove_link() {
                    self.refs.set(RefBar::default());
                    self.status("Hyperlink removed.");
                    self.changed();
                    return;
                }
                rb.message = "No hyperlink at caret.".into();
            }
            RefCmd::LinkFollow => {
                let url = self.refs_ui.link_url.get_cloned().text().trim().to_string();
                if let Some(name) = url.strip_prefix('#') {
                    if ed.borrow_mut().goto_bookmark(name) {
                        self.reveal_caret();
                        rb.message = format!("Moved to “{name}”.");
                    } else {
                        rb.message = format!("Bookmark “{name}” not found.");
                    }
                } else if !url.is_empty() {
                    self.status(&format!("Link: {url}"));
                }
            }
            RefCmd::NoteSettingsOpen => {
                let has_sec = ed.borrow().section_note_options().is_some();
                rb = RefBar { open: Some(RefBarKind::NoteSettings), note_kind: NoteKind::Foot, note_section: has_sec, ..RefBar::default() };
            }
            RefCmd::NoteKind(k) => {
                rb.note_kind = k;
                rb.message.clear();
            }
            RefCmd::NoteScope(sec) => {
                rb.note_section = sec;
                rb.message.clear();
            }
            RefCmd::NoteFormat(i) => {
                let fmt = NoteNumFormat::ALL[i.min(NoteNumFormat::ALL.len() - 1)];
                self.edit_note_settings(&rb, |s| s.format = fmt);
                rb.message.clear();
            }
            RefCmd::NoteStart(up) => {
                self.edit_note_settings(&rb, |s| {
                    s.start = if up { s.start.saturating_add(1).min(MAX_LIST_START) } else { s.start.saturating_sub(1).max(1) };
                });
                rb.message.clear();
            }
            RefCmd::NoteRestart(i) => {
                let r = NOTE_RESTARTS[i.min(NOTE_RESTARTS.len() - 1)].1;
                self.edit_note_settings(&rb, |s| s.restart = r);
                rb.message.clear();
            }
            RefCmd::NoteSeparator(i) => {
                let sep = NOTE_SEPARATORS[i.min(NOTE_SEPARATORS.len() - 1)].1;
                self.edit_note_settings(&rb, |s| s.separator = sep);
                rb.message.clear();
            }
            RefCmd::NoteSectionReset => {
                if ed.borrow_mut().set_section_note_options(None) {
                    rb.message = "Section uses document settings.".into();
                }
            }
            RefCmd::IndexOpen => {
                let sel = ed.borrow().selected_text();
                let pre = sel.lines().next().unwrap_or("").trim().to_string();
                let n = ed.borrow().index_marks().len();
                self.refs_ui.idx_main.set(TextEdit::new(&pre));
                self.refs_ui.idx_sub.set(TextEdit::new(""));
                rb = RefBar { open: Some(RefBarKind::Index), index_at: rb.index_at.min(n.saturating_sub(1)), ..RefBar::default() };
            }
            RefCmd::IndexMark => {
                let main = self.refs_ui.idx_main.get_cloned().text().trim().to_string();
                let sub_raw = self.refs_ui.idx_sub.get_cloned().text().trim().to_string();
                let sub = (!sub_raw.is_empty()).then_some(sub_raw.as_str());
                if ed.borrow_mut().mark_index_entry(&main, sub) {
                    let marks = ed.borrow().index_marks();
                    rb.index_at = marks.len().saturating_sub(1);
                    rb.message = match sub {
                        Some(s) => format!("Marked “{main}: {s}”."),
                        None => format!("Marked “{main}”."),
                    };
                    self.refs_ui.idx_main.set(TextEdit::new(""));
                    self.refs_ui.idx_sub.set(TextEdit::new(""));
                } else {
                    rb.message = "Enter a valid index entry term.".into();
                }
            }
            RefCmd::IndexApply => {
                let had = ed.borrow().has_index();
                if ed.borrow_mut().insert_index() {
                    rb.message = if had { "Index updated.".into() } else { "Index inserted.".into() };
                } else {
                    rb.message = if had { "Index is up to date.".into() } else { "Mark an index entry first.".into() };
                }
            }
            RefCmd::IndexMove(fwd) => {
                let n = ed.borrow().index_marks().len();
                if n > 0 {
                    rb.index_at = if fwd { (rb.index_at + 1) % n } else { (rb.index_at + n - 1) % n };
                    rb.message.clear();
                }
            }
            RefCmd::IndexGoTo => {
                let mark = ed.borrow().index_marks().get(rb.index_at).cloned();
                if let Some(m) = mark {
                    if ed.borrow_mut().goto_index_mark(m.block_index, m.offset) {
                        self.reveal_caret();
                        rb.message = format!("Moved to “{}”.", m.entry.main);
                    }
                }
            }
            RefCmd::IndexDelete => {
                let mark = ed.borrow().index_marks().get(rb.index_at).cloned();
                if let Some(m) = mark {
                    if ed.borrow_mut().remove_index_mark(m.block_index, m.offset) {
                        let n = ed.borrow().index_marks().len();
                        rb.index_at = rb.index_at.min(n.saturating_sub(1));
                        rb.message = format!("Removed “{}”.", m.entry.main);
                    }
                }
            }
            RefCmd::CitationOpen => {
                let n = ed.borrow().sources().len();
                rb = RefBar { open: Some(RefBarKind::Citation), source_at: rb.source_at.min(n.saturating_sub(1)), source_kind: rb.source_kind, ..RefBar::default() };
            }
            RefCmd::BibStyle(i) => {
                let style = BibStyle::ALL[i.min(BibStyle::ALL.len() - 1)];
                if ed.borrow_mut().set_bib_style(style) {
                    rb.message = format!("Style set to {}.", style.name());
                } else {
                    rb.message.clear();
                }
            }
            RefCmd::SourceKind(i) => {
                rb.source_kind = SourceKind::ALL[i.min(SourceKind::ALL.len() - 1)];
                rb.message.clear();
            }
            RefCmd::SourceAdd => {
                let tag = self.refs_ui.src_tag.get_cloned().text().trim().to_string();
                let author = self.refs_ui.src_author.get_cloned().text().trim().to_string();
                let title = self.refs_ui.src_title.get_cloned().text().trim().to_string();
                let year = self.refs_ui.src_year.get_cloned().text().trim().to_string();
                let pub_or_j = self.refs_ui.src_pub.get_cloned().text().trim().to_string();
                let (publisher, journal) = match rb.source_kind {
                    SourceKind::Article | SourceKind::Conference => (String::new(), pub_or_j),
                    _ => (pub_or_j, String::new()),
                };
                let src = BibSource {
                    tag: tag.clone().into(),
                    kind: rb.source_kind,
                    author: author.into(),
                    title: title.into(),
                    year: year.into(),
                    publisher: publisher.into(),
                    journal: journal.into(),
                    url: "".into(),
                };
                let added = ed.borrow_mut().add_source(src);
                if let Some(id) = added {
                    let list = ed.borrow().sources();
                    rb.source_at = list.iter().position(|(sid, _)| *sid == id).unwrap_or(0);
                    rb.message = format!("Added source “{tag}”.");
                    self.refs_ui.src_tag.set(TextEdit::new(""));
                    self.refs_ui.src_author.set(TextEdit::new(""));
                    self.refs_ui.src_title.set(TextEdit::new(""));
                    self.refs_ui.src_year.set(TextEdit::new(""));
                    self.refs_ui.src_pub.set(TextEdit::new(""));
                } else {
                    rb.message = "Enter a unique tag without spaces.".into();
                }
            }
            RefCmd::SourceMove(fwd) => {
                let n = ed.borrow().sources().len();
                if n > 0 {
                    rb.source_at = if fwd { (rb.source_at + 1) % n } else { (rb.source_at + n - 1) % n };
                    rb.message.clear();
                }
            }
            RefCmd::SourceDelete => {
                let target = ed.borrow().sources().get(rb.source_at).cloned();
                if let Some((sid, src)) = target {
                    if ed.borrow_mut().remove_source(sid) {
                        let n = ed.borrow().sources().len();
                        rb.source_at = rb.source_at.min(n.saturating_sub(1));
                        rb.message = format!("Removed source “{}”.", src.tag);
                    }
                }
            }
            RefCmd::CitationInsert => {
                let target = ed.borrow().sources().get(rb.source_at).cloned();
                if let Some((sid, src)) = target {
                    if ed.borrow_mut().insert_citation(sid) {
                        rb.message = format!("Cited “{}”.", src.tag);
                    }
                } else {
                    rb.message = "Add a source first.".into();
                }
            }
            RefCmd::BibOpen => {
                rb = RefBar { open: Some(RefBarKind::Bibliography), ..RefBar::default() };
            }
            RefCmd::BibApply => {
                let had = ed.borrow().has_bibliography();
                if ed.borrow_mut().insert_bibliography() {
                    rb.message = if had { "Bibliography updated.".into() } else { "Bibliography inserted.".into() };
                } else {
                    rb.message = if had { "Bibliography is up to date.".into() } else { "Add a source first.".into() };
                }
            }
            RefCmd::EquationOpen => {
                let cur = ed.borrow().equation_at_caret();
                match cur {
                    Some((pos, eq)) => {
                        self.refs_ui.eq_linear.set(TextEdit::new(&eq.to_linear()));
                        rb = RefBar {
                            open: Some(RefBarKind::Equation),
                            eq_display: eq.display,
                            eq_pos: Some((pos.block, pos.at)),
                            message: "Editing equation.".into(),
                            ..RefBar::default()
                        };
                    }
                    None => {
                        rb = RefBar {
                            open: Some(RefBarKind::Equation),
                            eq_display: true,
                            eq_pos: None,
                            ..RefBar::default()
                        };
                    }
                }
            }
            RefCmd::EquationDisplay => {
                rb.eq_display = !rb.eq_display;
                rb.message.clear();
            }
            RefCmd::EquationSnippet(i) => {
                if let Some(&(_, snip)) = EQ_SNIPPETS.get(i) {
                    let mut te = self.refs_ui.eq_linear.get_cloned();
                    let mut s = te.text().to_string();
                    s.push_str(snip);
                    te = TextEdit::new(&s);
                    self.refs_ui.eq_linear.set(te);
                }
            }
            RefCmd::EquationApply => {
                let linear = self.refs_ui.eq_linear.get_cloned().text().trim().to_string();
                let res = if let Some((b, at)) = rb.eq_pos {
                    ed.borrow_mut().update_equation(pergola_richtext::Pos::new(b, at), &linear, Some(rb.eq_display)).map(|ok| ok.then_some(pergola_richtext::Pos::new(b, at)))
                } else {
                    ed.borrow_mut().insert_equation(&linear, rb.eq_display).map(Some)
                };
                match res {
                    Ok(Some(pos)) => {
                        rb.eq_pos = Some((pos.block, pos.at));
                        rb.message = "Equation applied.".into();
                    }
                    Ok(None) => {
                        rb.eq_pos = None;
                        rb.message = "Equation target no longer exists.".into();
                    }
                    Err(e) => {
                        rb.message = format!("Equation error: {e}");
                    }
                }
            }
        }
        self.refs.set(rb);
        self.changed();
    }

    fn edit_note_settings(&self, rb: &RefBar, f: impl FnOnce(&mut NoteSettings)) {
        let ed = self.doc.borrow().ed.clone();
        let mut e = ed.borrow_mut();
        let mut opts = if rb.note_section { e.effective_note_options() } else { e.note_options() };
        match rb.note_kind {
            NoteKind::Foot => f(&mut opts.footnote),
            NoteKind::End => f(&mut opts.endnote),
        }
        if rb.note_section {
            e.set_section_note_options(Some(opts));
        } else {
            e.set_note_options(opts);
        }
    }

    /// Draws the active reference bar (Table of Contents…, Bookmark…, or Hyperlink…).
    pub(crate) fn ref_bar(&self, ctx: &mut Ctx, w: f32) {
        let rb = self.refs.get_cloned();
        let Some(kind) = rb.open else { return };
        let t = ctx.theme;
        let st = |size, weight, color| TextStyle { family: font::SANS.into(), size, weight, color };
        let push = |c: RefCmd| {
            let cmds = self.cmds.clone();
            move || cmds.lock().unwrap().push(Cmd::Refs(c))
        };
        let menu_push = |f: fn(usize) -> RefCmd| {
            let cmds = self.cmds.clone();
            move |i: usize| cmds.lock().unwrap().push(Cmd::Refs(f(i)))
        };
        let ed = self.doc.borrow().ed.clone();
        let y = TOOLBAR_H;
        let h = if matches!(kind, RefBarKind::Hyperlink | RefBarKind::NoteSettings | RefBarKind::Index | RefBarKind::Citation | RefBarKind::Equation) { MARGIN_H } else { FIND_H };
        ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, h), fill: t.bg_surface(), radius: 0.0 });
        match kind {
            RefBarKind::Toc => {
                let opts = ed.borrow().toc_options();
                let has_toc = fields::toc_range(&ed.borrow().doc, None).is_some();
                let ry = y + 8.0;
                let mut x = 12.0;
                ctx.add(Node::Text { rect: Rect::new(x, ry + 6.0, 52.0, 20.0), content: "Levels".into(), style: st(type_size::SM, Weight::Semibold, t.text_primary()) });
                x += 54.0;
                Button::secondary("−").at(x, ry).width(28.0).on_click(push(RefCmd::TocLevel(false))).render(ctx);
                x += 32.0;
                ctx.add(Node::Text { rect: Rect::new(x, ry + 6.0, 32.0, 20.0), content: format!("1–{}", opts.max_level), style: st(type_size::SM, Weight::Semibold, t.text_primary()) });
                x += 34.0;
                Button::secondary("+").at(x, ry).width(28.0).on_click(push(RefCmd::TocLevel(true))).render(ctx);
                x += 40.0;
                ctx.add(Node::Text { rect: Rect::new(x, ry + 6.0, 40.0, 20.0), content: "Style".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                x += 42.0;
                let style_items: Vec<MenuItem> = TocStyle::ALL.iter().map(|s| MenuItem::new(s.name()).radio(*s == opts.style)).collect();
                MenuButton::new(opts.style.name().to_string(), self.refs_ui.toc_style.clone(), style_items, menu_push(RefCmd::TocStyle)).at(x, ry).width(104.0).render(ctx);
                x += 114.0;
                ctx.add(Node::Text { rect: Rect::new(x, ry + 6.0, 52.0, 20.0), content: "Leader".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                x += 54.0;
                let leader_items: Vec<MenuItem> = TOC_LEADERS.iter().map(|(n, l)| MenuItem::new(*n).radio(*l == opts.leader)).collect();
                let leader_now = TOC_LEADERS.iter().find(|(_, l)| *l == opts.leader).map_or("Dots", |(n, _)| *n);
                MenuButton::new(leader_now.to_string(), self.refs_ui.toc_leader.clone(), leader_items, menu_push(RefCmd::TocLeader)).at(x, ry).width(92.0).render(ctx);
                x += 102.0;
                let pn = if opts.show_page_numbers { "Page Numbers ✓" } else { "Page Numbers" };
                Button::secondary(pn).at(x, ry).width(126.0).on_click(push(RefCmd::TocPageNumbers)).render(ctx);
                x += 134.0;
                Button::primary(if has_toc { "Update" } else { "Insert" }).at(x, ry).width(76.0).on_click(push(RefCmd::TocApply)).render(ctx);
                x += 84.0;
                if !rb.message.is_empty() && x + 120.0 < w - 84.0 {
                    ctx.add(Node::Text { rect: Rect::new(x, ry + 7.0, (w - x - 88.0).max(0.0), 18.0), content: rb.message.clone(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                }
                Button::secondary("Close").at(w - 76.0, ry).width(64.0).on_click(push(RefCmd::Close)).render(ctx);
            }
            RefBarKind::Bookmark => {
                let bms = ed.borrow().bookmarks();
                let ry = y + 8.0;
                let mut x = 12.0;
                let cmds = self.cmds.clone();
                TextField::new(self.refs_ui.bm_name.clone()).placeholder("Bookmark name").autofocus(true).at(x, ry).width(180.0).on_submit(move |_| cmds.lock().unwrap().push(Cmd::Refs(RefCmd::BookmarkAdd))).render(ctx);
                x += 186.0;
                Button::primary("Add").at(x, ry).width(56.0).on_click(push(RefCmd::BookmarkAdd)).render(ctx);
                x += 68.0;
                if bms.is_empty() {
                    ctx.add(Node::Text { rect: Rect::new(x, ry + 7.0, 140.0, 18.0), content: "No bookmarks".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                    x += 144.0;
                } else {
                    let at = rb.bm_at.min(bms.len() - 1);
                    Button::secondary("‹").at(x, ry).width(32.0).on_click(push(RefCmd::BookmarkMove(false))).render(ctx);
                    x += 36.0;
                    let nw = 180.0f32.min((w - x - 340.0).max(100.0));
                    ctx.add(Node::Rect { rect: Rect::new(x, ry, nw, 32.0), fill: t.bg_canvas(), radius: 6.0 });
                    ctx.add(Node::Text { rect: Rect::new(x + 10.0, ry + 7.0, (nw - 20.0).max(16.0), 18.0), content: bms[at].0.clone(), style: st(type_size::MD, Weight::Regular, t.text_primary()) });
                    x += nw + 4.0;
                    Button::secondary("›").at(x, ry).width(32.0).on_click(push(RefCmd::BookmarkMove(true))).render(ctx);
                    x += 40.0;
                    ctx.add(Node::Text { rect: Rect::new(x, ry + 7.0, 56.0, 18.0), content: format!("{} of {}", at + 1, bms.len()), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                    x += 60.0;
                    Button::secondary("Go To").at(x, ry).width(64.0).on_click(push(RefCmd::BookmarkGoTo)).render(ctx);
                    x += 68.0;
                    Button::secondary("Delete").at(x, ry).width(68.0).on_click(push(RefCmd::BookmarkDelete)).render(ctx);
                    x += 76.0;
                }
                if !rb.message.is_empty() && x + 100.0 < w - 84.0 {
                    ctx.add(Node::Text { rect: Rect::new(x, ry + 7.0, (w - x - 88.0).max(0.0), 18.0), content: rb.message.clone(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                }
                Button::secondary("Close").at(w - 76.0, ry).width(64.0).on_click(push(RefCmd::Close)).render(ctx);
            }
            RefBarKind::Hyperlink => {
                let (ry, ry2) = (y + 8.0, y + FIND_H + 8.0);
                let bms = ed.borrow().bookmarks();
                // Row 1: target URL or #bookmark, bookmark picker, Apply, Remove, Close.
                let mut x = 12.0;
                ctx.add(Node::Text { rect: Rect::new(x, ry + 6.0, 44.0, 20.0), content: "Link".into(), style: st(type_size::SM, Weight::Semibold, t.text_primary()) });
                x += 48.0;
                let uw = (w - x - 390.0).clamp(180.0, 420.0);
                let cmds = self.cmds.clone();
                TextField::new(self.refs_ui.link_url.clone()).placeholder("https://example.org or #bookmark").autofocus(true).at(x, ry).width(uw).on_submit(move |_| cmds.lock().unwrap().push(Cmd::Refs(RefCmd::LinkApply))).render(ctx);
                x += uw + 8.0;
                let bm_items: Vec<MenuItem> = if bms.is_empty() {
                    vec![MenuItem::new("No bookmarks").enabled(false)]
                } else {
                    bms.iter().map(|(n, _, _)| MenuItem::new(n.clone())).collect()
                };
                MenuButton::new("Bookmark".to_string(), self.refs_ui.link_bm_menu.clone(), bm_items, menu_push(RefCmd::LinkPickBookmark)).at(x, ry).width(110.0).render(ctx);
                x += 118.0;
                Button::primary("Apply").at(x, ry).width(68.0).on_click(push(RefCmd::LinkApply)).render(ctx);
                x += 74.0;
                if rb.link_editing {
                    Button::secondary("Remove").at(x, ry).width(76.0).on_click(push(RefCmd::LinkRemove)).render(ctx);
                }
                Button::secondary("Close").at(w - 76.0, ry).width(64.0).on_click(push(RefCmd::Close)).render(ctx);

                // Row 2: display text, Follow button for internal bookmarks, status hint.
                let mut x = 12.0;
                ctx.add(Node::Text { rect: Rect::new(x, ry2 + 6.0, 44.0, 20.0), content: "Text".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                x += 48.0;
                let cmds = self.cmds.clone();
                TextField::new(self.refs_ui.link_text.clone()).placeholder("Display text (optional)").at(x, ry2).width(uw).on_submit(move |_| cmds.lock().unwrap().push(Cmd::Refs(RefCmd::LinkApply))).render(ctx);
                x += uw + 8.0;
                let cur_url = self.refs_ui.link_url.get_cloned().text().trim().to_string();
                if cur_url.starts_with('#') {
                    Button::secondary("Follow").at(x, ry2).width(72.0).on_click(push(RefCmd::LinkFollow)).render(ctx);
                    x += 80.0;
                }
                if !rb.message.is_empty() {
                    ctx.add(Node::Text { rect: Rect::new(x, ry2 + 7.0, (w - x - 16.0).max(0.0), 18.0), content: rb.message.clone(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                }
            }
            RefBarKind::NoteSettings => {
                let (ry, ry2) = (y + 8.0, y + FIND_H + 8.0);
                let (opts, has_sec_override) = {
                    let e = ed.borrow();
                    let o = if rb.note_section { e.effective_note_options() } else { e.note_options() };
                    (o, e.section_note_options().is_some())
                };
                let cur = match rb.note_kind {
                    NoteKind::Foot => opts.footnote,
                    NoteKind::End => opts.endnote,
                };
                // Row 1: Footnotes/Endnotes toggle, Document/This Section scope, Reset override, Close.
                let mut x = 12.0;
                ctx.add(Node::Text { rect: Rect::new(x, ry + 6.0, 52.0, 20.0), content: "Notes".into(), style: st(type_size::SM, Weight::Semibold, t.text_primary()) });
                x += 54.0;
                for (label, k) in [("Footnotes", NoteKind::Foot), ("Endnotes", NoteKind::End)] {
                    let b = if rb.note_kind == k { Button::primary(label) } else { Button::secondary(label) };
                    b.at(x, ry).width(88.0).on_click(push(RefCmd::NoteKind(k))).render(ctx);
                    x += 92.0;
                }
                x += 12.0;
                ctx.add(Node::Text { rect: Rect::new(x, ry + 6.0, 46.0, 20.0), content: "Scope".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                x += 48.0;
                for (label, sec, bw) in [("Document", false, 88.0), ("This Section", true, 104.0)] {
                    let b = if rb.note_section == sec { Button::primary(label) } else { Button::secondary(label) };
                    b.at(x, ry).width(bw).on_click(push(RefCmd::NoteScope(sec))).render(ctx);
                    x += bw + 4.0;
                }
                if rb.note_section && has_sec_override {
                    x += 8.0;
                    Button::secondary("Use Document").at(x, ry).width(114.0).on_click(push(RefCmd::NoteSectionReset)).render(ctx);
                    x += 120.0;
                } else if rb.note_section {
                    x += 8.0;
                    ctx.add(Node::Text { rect: Rect::new(x, ry + 7.0, 190.0, 18.0), content: "Inheriting document settings".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                    x += 194.0;
                }
                if !rb.message.is_empty() && x + 100.0 < w - 84.0 {
                    ctx.add(Node::Text { rect: Rect::new(x, ry + 7.0, (w - x - 88.0).max(0.0), 18.0), content: rb.message.clone(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                }
                Button::secondary("Close").at(w - 76.0, ry).width(64.0).on_click(push(RefCmd::Close)).render(ctx);

                // Row 2: Format, Start number stepper, Restart mode, Separator line style.
                let mut x = 12.0;
                ctx.add(Node::Text { rect: Rect::new(x, ry2 + 6.0, 52.0, 20.0), content: "Format".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                x += 54.0;
                let fmt_items: Vec<MenuItem> = NoteNumFormat::ALL.iter().map(|f| MenuItem::new(f.name()).radio(*f == cur.format)).collect();
                MenuButton::new(cur.format.name().to_string(), self.refs_ui.note_fmt.clone(), fmt_items, menu_push(RefCmd::NoteFormat)).at(x, ry2).width(104.0).render(ctx);
                x += 116.0;
                ctx.add(Node::Text { rect: Rect::new(x, ry2 + 6.0, 40.0, 20.0), content: "Start".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                x += 42.0;
                Button::secondary("−").at(x, ry2).width(28.0).on_click(push(RefCmd::NoteStart(false))).render(ctx);
                x += 32.0;
                ctx.add(Node::Text { rect: Rect::new(x, ry2 + 6.0, 34.0, 20.0), content: cur.start.to_string(), style: st(type_size::SM, Weight::Semibold, t.text_primary()) });
                x += 36.0;
                Button::secondary("+").at(x, ry2).width(28.0).on_click(push(RefCmd::NoteStart(true))).render(ctx);
                x += 40.0;
                ctx.add(Node::Text { rect: Rect::new(x, ry2 + 6.0, 54.0, 20.0), content: "Restart".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                x += 56.0;
                let rst_items: Vec<MenuItem> = NOTE_RESTARTS.iter().map(|(n, r)| MenuItem::new(*n).radio(*r == cur.restart)).collect();
                let rst_now = NOTE_RESTARTS.iter().find(|(_, r)| *r == cur.restart).map_or("Continuous", |(n, _)| *n);
                MenuButton::new(rst_now.to_string(), self.refs_ui.note_restart.clone(), rst_items, menu_push(RefCmd::NoteRestart)).at(x, ry2).width(120.0).render(ctx);
                x += 132.0;
                ctx.add(Node::Text { rect: Rect::new(x, ry2 + 6.0, 68.0, 20.0), content: "Separator".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                x += 70.0;
                let sep_items: Vec<MenuItem> = NOTE_SEPARATORS.iter().map(|(n, s)| MenuItem::new(*n).radio(*s == cur.separator)).collect();
                let sep_now = NOTE_SEPARATORS.iter().find(|(_, s)| *s == cur.separator).map_or("Standard", |(n, _)| *n);
                MenuButton::new(sep_now.to_string(), self.refs_ui.note_sep.clone(), sep_items, menu_push(RefCmd::NoteSeparator)).at(x, ry2).width(114.0).render(ctx);
            }
            RefBarKind::Index => {
                let marks = ed.borrow().index_marks();
                let has_idx = ed.borrow().has_index();
                let ry = y + 8.0;
                let ry2 = y + FIND_H + 4.0;

                // Row 1: Mark Entry (XE) + Insert/Update Index.
                let mut x = 12.0;
                ctx.add(Node::Text { rect: Rect::new(x, ry + 6.0, 44.0, 20.0), content: "Entry".into(), style: st(type_size::SM, Weight::Semibold, t.text_primary()) });
                x += 46.0;
                let cmds_m = self.cmds.clone();
                TextField::new(self.refs_ui.idx_main.clone()).placeholder("Main entry").at(x, ry).width(190.0).on_submit(move |_| cmds_m.lock().unwrap().push(Cmd::Refs(RefCmd::IndexMark))).render(ctx);
                x += 198.0;
                ctx.add(Node::Text { rect: Rect::new(x, ry + 6.0, 62.0, 20.0), content: "Subentry".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                x += 64.0;
                let cmds_s = self.cmds.clone();
                TextField::new(self.refs_ui.idx_sub.clone()).placeholder("Optional").at(x, ry).width(150.0).on_submit(move |_| cmds_s.lock().unwrap().push(Cmd::Refs(RefCmd::IndexMark))).render(ctx);
                x += 158.0;
                Button::primary("Mark Entry").at(x, ry).width(96.0).on_click(push(RefCmd::IndexMark)).render(ctx);
                x += 104.0;
                Button::secondary(if has_idx { "Update Index" } else { "Insert Index" }).at(x, ry).width(112.0).on_click(push(RefCmd::IndexApply)).render(ctx);
                Button::secondary("Close").at(w - 76.0, ry).width(64.0).on_click(push(RefCmd::Close)).render(ctx);

                // Row 2: Browse, Go To, Delete marked XE entries.
                let mut x = 12.0;
                let count = marks.len();
                let at = rb.index_at.min(count.saturating_sub(1));
                ctx.add(Node::Text { rect: Rect::new(x, ry2 + 6.0, 86.0, 20.0), content: format!("Marks ({count})"), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                x += 88.0;
                if let Some(m) = marks.get(at) {
                    Button::secondary("◀").at(x, ry2).width(28.0).on_click(push(RefCmd::IndexMove(false))).render(ctx);
                    x += 32.0;
                    Button::secondary("▶").at(x, ry2).width(28.0).on_click(push(RefCmd::IndexMove(true))).render(ctx);
                    x += 36.0;
                    let label = match &m.entry.sub {
                        Some(sub) => format!("{}: {sub}", m.entry.main),
                        None => m.entry.main.to_string(),
                    };
                    ctx.add(Node::Text { rect: Rect::new(x, ry2 + 6.0, 220.0, 20.0), content: label, style: st(type_size::SM, Weight::Semibold, t.text_primary()) });
                    x += 226.0;
                    Button::secondary("Go To").at(x, ry2).width(64.0).on_click(push(RefCmd::IndexGoTo)).render(ctx);
                    x += 70.0;
                    Button::secondary("Delete").at(x, ry2).width(68.0).on_click(push(RefCmd::IndexDelete)).render(ctx);
                    x += 76.0;
                } else {
                    ctx.add(Node::Text { rect: Rect::new(x, ry2 + 6.0, 170.0, 20.0), content: "No index entries yet.".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                    x += 176.0;
                }
                if !rb.message.is_empty() && x + 80.0 < w - 12.0 {
                    ctx.add(Node::Text { rect: Rect::new(x, ry2 + 7.0, (w - x - 16.0).max(0.0), 18.0), content: rb.message.clone(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                }
            }
            RefBarKind::Citation => {
                let sources = ed.borrow().sources();
                let style_now = ed.borrow().bib_style();
                let ry = y + 8.0;
                let ry2 = y + FIND_H + 4.0;

                // Row 1: Style picker, source browser, Insert Citation, Delete Source, Close.
                let mut x = 12.0;
                ctx.add(Node::Text { rect: Rect::new(x, ry + 6.0, 40.0, 20.0), content: "Style".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                x += 42.0;
                let style_items: Vec<MenuItem> = BibStyle::ALL.iter().map(|s| MenuItem::new(s.name()).radio(*s == style_now)).collect();
                MenuButton::new(style_now.name().to_string(), self.refs_ui.bib_style.clone(), style_items, menu_push(RefCmd::BibStyle)).at(x, ry).width(96.0).render(ctx);
                x += 108.0;
                let count = sources.len();
                let at = rb.source_at.min(count.saturating_sub(1));
                if let Some((_, src)) = sources.get(at) {
                    Button::secondary("◀").at(x, ry).width(28.0).on_click(push(RefCmd::SourceMove(false))).render(ctx);
                    x += 32.0;
                    Button::secondary("▶").at(x, ry).width(28.0).on_click(push(RefCmd::SourceMove(true))).render(ctx);
                    x += 36.0;
                    let summary = if !src.author.is_empty() && !src.year.is_empty() {
                        format!("[{}] {} ({})", src.tag, src.author, src.year)
                    } else if !src.title.is_empty() {
                        format!("[{}] {}", src.tag, src.title)
                    } else {
                        format!("[{}]", src.tag)
                    };
                    ctx.add(Node::Text { rect: Rect::new(x, ry + 6.0, 240.0, 20.0), content: summary, style: st(type_size::SM, Weight::Semibold, t.text_primary()) });
                    x += 246.0;
                    Button::primary("Insert Citation").at(x, ry).width(120.0).on_click(push(RefCmd::CitationInsert)).render(ctx);
                    x += 126.0;
                    Button::secondary("Delete").at(x, ry).width(68.0).on_click(push(RefCmd::SourceDelete)).render(ctx);
                    x += 76.0;
                } else {
                    ctx.add(Node::Text { rect: Rect::new(x, ry + 6.0, 170.0, 20.0), content: "No sources yet.".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                    x += 176.0;
                }
                if !rb.message.is_empty() && x + 80.0 < w - 84.0 {
                    ctx.add(Node::Text { rect: Rect::new(x, ry + 7.0, (w - x - 88.0).max(0.0), 18.0), content: rb.message.clone(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                }
                Button::secondary("Close").at(w - 76.0, ry).width(64.0).on_click(push(RefCmd::Close)).render(ctx);

                // Row 2: Add new source (Tag, Type, Author, Title, Year, Publisher/Journal, Add Source).
                let mut x = 12.0;
                let cmds_a = self.cmds.clone();
                TextField::new(self.refs_ui.src_tag.clone()).placeholder("Tag (e.g. Knu97)").at(x, ry2).width(120.0).on_submit(move |_| cmds_a.lock().unwrap().push(Cmd::Refs(RefCmd::SourceAdd))).render(ctx);
                x += 126.0;
                let kind_items: Vec<MenuItem> = SourceKind::ALL.iter().map(|k| MenuItem::new(k.name()).radio(*k == rb.source_kind)).collect();
                MenuButton::new(rb.source_kind.name().to_string(), self.refs_ui.src_kind.clone(), kind_items, menu_push(RefCmd::SourceKind)).at(x, ry2).width(102.0).render(ctx);
                x += 108.0;
                let cmds_au = self.cmds.clone();
                TextField::new(self.refs_ui.src_author.clone()).placeholder("Author (Last, First)").at(x, ry2).width(160.0).on_submit(move |_| cmds_au.lock().unwrap().push(Cmd::Refs(RefCmd::SourceAdd))).render(ctx);
                x += 166.0;
                let cmds_ti = self.cmds.clone();
                TextField::new(self.refs_ui.src_title.clone()).placeholder("Title").at(x, ry2).width(170.0).on_submit(move |_| cmds_ti.lock().unwrap().push(Cmd::Refs(RefCmd::SourceAdd))).render(ctx);
                x += 176.0;
                let cmds_yr = self.cmds.clone();
                TextField::new(self.refs_ui.src_year.clone()).placeholder("Year").at(x, ry2).width(64.0).on_submit(move |_| cmds_yr.lock().unwrap().push(Cmd::Refs(RefCmd::SourceAdd))).render(ctx);
                x += 70.0;
                let cmds_pb = self.cmds.clone();
                let pub_ph = match rb.source_kind {
                    SourceKind::Article | SourceKind::Conference => "Journal / Venue",
                    _ => "Publisher",
                };
                TextField::new(self.refs_ui.src_pub.clone()).placeholder(pub_ph).at(x, ry2).width(136.0).on_submit(move |_| cmds_pb.lock().unwrap().push(Cmd::Refs(RefCmd::SourceAdd))).render(ctx);
                x += 144.0;
                Button::primary("Add Source").at(x, ry2).width(96.0).on_click(push(RefCmd::SourceAdd)).render(ctx);
            }
            RefBarKind::Bibliography => {
                let style_now = ed.borrow().bib_style();
                let n_src = ed.borrow().sources().len();
                let has_bib = ed.borrow().has_bibliography();
                let ry = y + 8.0;
                let mut x = 12.0;
                ctx.add(Node::Text { rect: Rect::new(x, ry + 6.0, 40.0, 20.0), content: "Style".into(), style: st(type_size::SM, Weight::Semibold, t.text_primary()) });
                x += 42.0;
                let style_items: Vec<MenuItem> = BibStyle::ALL.iter().map(|s| MenuItem::new(s.name()).radio(*s == style_now)).collect();
                MenuButton::new(style_now.name().to_string(), self.refs_ui.bib_style.clone(), style_items, menu_push(RefCmd::BibStyle)).at(x, ry).width(96.0).render(ctx);
                x += 108.0;
                let count_txt = if n_src == 1 { "1 source".to_string() } else { format!("{n_src} sources") };
                ctx.add(Node::Text { rect: Rect::new(x, ry + 6.0, 86.0, 20.0), content: count_txt, style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                x += 92.0;
                Button::primary(if has_bib { "Update Bibliography" } else { "Insert Bibliography" }).at(x, ry).width(154.0).on_click(push(RefCmd::BibApply)).render(ctx);
                x += 162.0;
                Button::secondary("Sources…").at(x, ry).width(88.0).on_click(push(RefCmd::CitationOpen)).render(ctx);
                x += 96.0;
                if !rb.message.is_empty() && x + 80.0 < w - 84.0 {
                    ctx.add(Node::Text { rect: Rect::new(x, ry + 7.0, (w - x - 88.0).max(0.0), 18.0), content: rb.message.clone(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                }
                Button::secondary("Close").at(w - 76.0, ry).width(64.0).on_click(push(RefCmd::Close)).render(ctx);
            }
            RefBarKind::Equation => {
                let ry = y + 8.0;
                let ry2 = y + FIND_H + 4.0;
                let editing = rb.eq_pos.is_some();

                // Row 1: Linear-form equation input, Display/Inline toggle, Insert/Update, Close.
                let mut x = 12.0;
                ctx.add(Node::Text { rect: Rect::new(x, ry + 6.0, 68.0, 20.0), content: "Equation".into(), style: st(type_size::SM, Weight::Semibold, t.text_primary()) });
                x += 72.0;
                let fw = (w - x - 300.0).clamp(180.0, 640.0);
                let cmds_eq = self.cmds.clone();
                TextField::new(self.refs_ui.eq_linear.clone())
                    .placeholder("x = (-b ± √(b^2-4ac))/(2a)")
                    .autofocus(true)
                    .at(x, ry)
                    .width(fw)
                    .on_submit(move |_| cmds_eq.lock().unwrap().push(Cmd::Refs(RefCmd::EquationApply)))
                    .render(ctx);
                x += fw + 8.0;
                let mode = if rb.eq_display { "Display" } else { "Inline" };
                Button::secondary(mode).at(x, ry).width(76.0).on_click(push(RefCmd::EquationDisplay)).render(ctx);
                x += 82.0;
                Button::primary(if editing { "Update" } else { "Insert" }).at(x, ry).width(76.0).on_click(push(RefCmd::EquationApply)).render(ctx);
                Button::secondary("Close").at(w - 76.0, ry).width(64.0).on_click(push(RefCmd::Close)).render(ctx);

                // Row 2: Quick math snippets + status/error message.
                let mut x = 12.0;
                for (i, &(label, _)) in EQ_SNIPPETS.iter().enumerate() {
                    let bw = if label.len() > 2 { 40.0 } else { 32.0 };
                    Button::secondary(label).at(x, ry2).width(bw).on_click(push(RefCmd::EquationSnippet(i))).render(ctx);
                    x += bw + 4.0;
                }
                if !rb.message.is_empty() && x + 80.0 < w - 12.0 {
                    ctx.add(Node::Text { rect: Rect::new(x + 6.0, ry2 + 7.0, (w - x - 18.0).max(0.0), 18.0), content: rb.message.clone(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                }
            }
        }
        ctx.add(Node::Rect { rect: Rect::new(0.0, y + h - 1.0, w, 1.0), fill: t.border_default(), radius: 0.0 });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Ui, INSERT};
    use crate::doc::Doc;
    use pergola::interaction::Interactions;
    use pergola::node::NodeTree;
    use pergola::theme::Semantic;
    use pergola::widgets::ScrollState;
    use pergola::Mutable;
    use pergola_richtext::Pos;

    fn write(text: &str) -> Write {
        let doc = Doc::from_text("t.txt", text.as_bytes()).unwrap();
        Write::new(doc, Mutable::new(ScrollState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1600.0, 720.0))
    }

    fn run(w: &Write, c: Cmd) {
        w.cmds.lock().unwrap().push(c);
        w.take_cmds();
    }

    fn texts(w: &Write) -> Vec<String> {
        let (mut tree, mut inter) = (NodeTree::new(), Interactions::new());
        let mut ctx = Ctx::new(&mut tree, &mut inter, Semantic::LIGHT);
        w.render(&mut ctx);
        tree.iter().filter_map(|(_, n)| if let Node::Text { content, .. } = n { Some(content.to_string()) } else { None }).collect()
    }

    #[test]
    fn toc_options_bar_configures_levels_style_leader_and_updates_toc() {
        let w = write("Overview\nSubtopic\nDeep note");
        let ed = w.doc.borrow().ed.clone();
        {
            let mut e = ed.borrow_mut();
            e.set_caret(Pos::new(0, 0), false);
            e.style_named("Heading 1");
            e.set_caret(Pos::new(1, 0), false);
            e.style_named("Heading 2");
            e.set_caret(Pos::new(2, 0), false);
            e.style_named("Heading 3");
            e.set_caret(Pos::new(0, 0), false);
        }
        let i = INSERT.iter().position(|l| *l == "Table of Contents…").unwrap();
        run(&w, Cmd::insert(i));
        assert_eq!(w.refs.get_cloned().open, Some(RefBarKind::Toc));
        assert!(texts(&w).iter().any(|t| t == "Levels"));

        // Configure depth 2, Modern style, Dashes leader, then Insert.
        run(&w, Cmd::Refs(RefCmd::TocLevel(false)));
        run(&w, Cmd::Refs(RefCmd::TocStyle(1)));
        run(&w, Cmd::Refs(RefCmd::TocLeader(1)));
        run(&w, Cmd::Refs(RefCmd::TocApply));
        assert_eq!(fields::toc_range(&ed.borrow().doc, None), Some((0, 2)));
        assert_eq!(ed.borrow().toc_options().max_level, 2);
        assert_eq!(ed.borrow().toc_options().style, TocStyle::Modern);
        assert_eq!(ed.borrow().toc_options().leader, Leader::Dashes);

        // Increase depth to 3 and hide page numbers -> live updates existing TOC.
        run(&w, Cmd::Refs(RefCmd::TocLevel(true)));
        assert_eq!(fields::toc_range(&ed.borrow().doc, None), Some((0, 3)));
        run(&w, Cmd::Refs(RefCmd::TocPageNumbers));
        assert!(!ed.borrow().toc_options().show_page_numbers);
        assert!(ed.borrow().doc.fields_in(ed.borrow().doc.para(0).unwrap()).is_empty());

        // Clicking/following entry 2 jumps to "Deep note".
        assert!(ed.borrow_mut().follow_toc_at(2));
        assert_eq!(ed.borrow().doc.para(ed.borrow().caret.block).unwrap().text, "Deep note");
        run(&w, Cmd::Refs(RefCmd::Close));
        assert_eq!(w.refs.get_cloned().open, None);
    }

    #[test]
    fn bookmark_bar_adds_navigates_deletes_and_undoes() {
        let w = write("First paragraph.\nSecond target paragraph.");
        let ed = w.doc.borrow().ed.clone();
        let i = INSERT.iter().position(|l| *l == "Bookmark…").unwrap();
        run(&w, Cmd::insert(i));
        assert_eq!(w.refs.get_cloned().open, Some(RefBarKind::Bookmark));

        // Invalid name rejected with message.
        w.refs_ui.bm_name.set(TextEdit::new("bad name"));
        run(&w, Cmd::Refs(RefCmd::BookmarkAdd));
        assert!(ed.borrow().bookmarks().is_empty());
        assert!(w.refs.get_cloned().message.contains("without spaces"));

        // Add two bookmarks at distinct positions.
        ed.borrow_mut().set_caret(Pos::new(1, 7), false);
        w.refs_ui.bm_name.set(TextEdit::new("sec_two"));
        run(&w, Cmd::Refs(RefCmd::BookmarkAdd));
        ed.borrow_mut().set_caret(Pos::new(0, 0), false);
        w.refs_ui.bm_name.set(TextEdit::new("alpha"));
        run(&w, Cmd::Refs(RefCmd::BookmarkAdd));
        assert_eq!(ed.borrow().bookmarks(), vec![("alpha".into(), 0, 0), ("sec_two".into(), 1, 7)]);
        assert!(texts(&w).iter().any(|t| t == "Go To"));

        // Cycle to "sec_two" and click Go To.
        run(&w, Cmd::Refs(RefCmd::BookmarkMove(true)));
        run(&w, Cmd::Refs(RefCmd::BookmarkGoTo));
        assert_eq!(ed.borrow().caret, Pos::new(1, 7));

        // Delete "sec_two" and undo restores it.
        run(&w, Cmd::Refs(RefCmd::BookmarkDelete));
        assert_eq!(ed.borrow().bookmarks(), vec![("alpha".into(), 0, 0)]);
        ed.borrow_mut().undo();
        assert_eq!(ed.borrow().bookmarks().len(), 2);
    }

    #[test]
    fn hyperlink_bar_creates_edits_follows_and_removes_external_and_bookmark_links() {
        let w = write("Read docs or jump here.\nDestination section.");
        let ed = w.doc.borrow().ed.clone();
        ed.borrow_mut().set_caret(Pos::new(1, 12), false);
        assert!(ed.borrow_mut().insert_bookmark("dest_sec"));

        // Select "docs" (bytes 5..9 of block 0) and open Hyperlink…
        {
            let mut e = ed.borrow_mut();
            e.anchor = Pos::new(0, 5);
            e.caret = Pos::new(0, 9);
        }
        let i = INSERT.iter().position(|l| *l == "Hyperlink…").unwrap();
        run(&w, Cmd::insert(i));
        assert_eq!(w.refs.get_cloned().open, Some(RefBarKind::Hyperlink));
        assert_eq!(w.refs_ui.link_text.get_cloned().text(), "docs");
        assert!(texts(&w).iter().any(|t| t == "Bookmark"));

        // Apply external URL.
        w.refs_ui.link_url.set(TextEdit::new("https://example.org/guide"));
        run(&w, Cmd::Refs(RefCmd::LinkApply));
        assert_eq!(w.refs.get_cloned().open, None);
        ed.borrow_mut().set_caret(Pos::new(0, 6), false);
        assert_eq!(ed.borrow().link_at_caret().map(|x| x.0), Some("https://example.org/guide".into()));

        // Reopen on the existing link, pick bookmark #dest_sec, follow it, then apply.
        run(&w, Cmd::Refs(RefCmd::LinkOpen));
        assert!(w.refs.get_cloned().link_editing);
        assert_eq!(w.refs_ui.link_url.get_cloned().text(), "https://example.org/guide");
        run(&w, Cmd::Refs(RefCmd::LinkPickBookmark(0)));
        assert_eq!(w.refs_ui.link_url.get_cloned().text(), "#dest_sec");
        assert!(texts(&w).iter().any(|t| t == "Follow"));
        run(&w, Cmd::Refs(RefCmd::LinkApply));
        ed.borrow_mut().set_caret(Pos::new(0, 6), false);
        assert_eq!(ed.borrow().link_at_caret().map(|x| x.0), Some("#dest_sec".into()));

        // Follow from the bar moves caret to the bookmark.
        run(&w, Cmd::Refs(RefCmd::LinkOpen));
        run(&w, Cmd::Refs(RefCmd::LinkFollow));
        assert_eq!(ed.borrow().caret, Pos::new(1, 12));

        // Remove the link.
        ed.borrow_mut().set_caret(Pos::new(0, 6), false);
        run(&w, Cmd::Refs(RefCmd::LinkOpen));
        run(&w, Cmd::Refs(RefCmd::LinkRemove));
        assert_eq!(ed.borrow().link_at_caret(), None);

        // External link click reports the target URL on the status line.
        *w.refs_ui.pending_link.borrow_mut() = Some("https://example.org/guide".into());
        run(&w, Cmd::Refs(RefCmd::FollowExternal));
        assert_eq!(w.doc.borrow().status, "Link: https://example.org/guide");
    }

    #[test]
    fn broader_xref_bar_covers_bookmarks_captions_numbered_items_and_notes() {
        use officina_text::fields::XrefKind;
        use officina_text::model::{CaptionKind, ListKind, NoteKind};

        let w = write("Bookmarked intro\nItem one\nItem two\nNote host.\nRefs: ");
        let ed = w.doc.borrow().ed.clone();
        {
            let mut e = ed.borrow_mut();
            e.set_caret(Pos::new(0, 0), false);
            assert!(e.insert_bookmark("intro_mark"));
            e.anchor = Pos::new(1, 0);
            e.caret = Pos::new(2, 4);
            e.toggle_list(ListKind::Numbered);
            e.set_caret(Pos::new(2, 0), false);
            e.insert_caption(CaptionKind::Table);
            e.insert("Metrics");
            e.set_caret(Pos::new(4, 9), false);
            e.insert_note(NoteKind::Foot, "Foot detail").unwrap();
            e.insert_note(NoteKind::End, "End detail").unwrap();
            let last = e.doc.blocks.len() - 1;
            let len = e.doc.para(last).unwrap().text.len() as u32;
            e.set_caret(Pos::new(last, len), false);
        }

        // Open Cross-reference… with no headings: auto-selects Bookmarks.
        let i = INSERT.iter().position(|l| *l == "Cross-reference…").unwrap();
        run(&w, Cmd::insert(i));
        assert!(w.xref.get_cloned().open);
        assert_eq!(w.xref.get_cloned().kind, XrefKind::Bookmark);
        assert!(texts(&w).iter().any(|t| t == "Bookmarks"));
        run(&w, Cmd::XrefInsert(false));

        // Switch to Captions and insert text.
        run(&w, Cmd::XrefKind(XrefKind::ALL.iter().position(|k| *k == XrefKind::Caption).unwrap()));
        assert_eq!(w.xref.get_cloned().kind, XrefKind::Caption);
        run(&w, Cmd::XrefInsert(false));

        // Switch to Numbered Items, move to item 2, insert Item Number.
        run(&w, Cmd::XrefKind(XrefKind::ALL.iter().position(|k| *k == XrefKind::NumberedItem).unwrap()));
        assert!(texts(&w).iter().any(|t| t == "Item Number"));
        run(&w, Cmd::XrefMove(true));
        run(&w, Cmd::XrefInsertNum);

        // Switch to Footnotes and Endnotes and insert Note Numbers.
        run(&w, Cmd::XrefKind(XrefKind::ALL.iter().position(|k| *k == XrefKind::Footnote).unwrap()));
        assert!(texts(&w).iter().any(|t| t == "Note Number"));
        run(&w, Cmd::XrefInsertNum);
        run(&w, Cmd::XrefKind(XrefKind::ALL.iter().position(|k| *k == XrefKind::Endnote).unwrap()));
        run(&w, Cmd::XrefInsertNum);

        let e = ed.borrow();
        let last = e.doc.para(e.doc.blocks.len() - 1).unwrap();
        let values: Vec<String> = e.doc.fields_in(last).into_iter().map(|(_, f)| e.doc.field_text(f)).collect();
        assert_eq!(values, vec!["Bookmarked intro", "Table 1: Metrics", "2.", "1", "i"]);
    }

    #[test]
    fn note_settings_bar_configures_document_and_section_notes_and_undoes() {
        let w = write("Section one.\nSection two.");
        let ed = w.doc.borrow().ed.clone();
        let (fn1, en1, fn2) = {
            let mut e = ed.borrow_mut();
            e.set_caret(Pos::new(0, 11), false);
            let fn1 = e.insert_note(NoteKind::Foot, "First foot").unwrap();
            let en1 = e.insert_note(NoteKind::End, "First end").unwrap();
            e.set_caret(Pos::new(1, 0), false);
            e.insert_section_break(officina_text::model::SectionStart::NextPage);
            let b2 = e.caret.block;
            let len = e.doc.para(b2).unwrap().text.len() as u32;
            e.set_caret(Pos::new(b2, len), false);
            let fn2 = e.insert_note(NoteKind::Foot, "Second foot").unwrap();
            e.set_caret(Pos::new(0, 0), false);
            (fn1, en1, fn2)
        };

        let i = INSERT.iter().position(|l| *l == "Note Settings…").unwrap();
        run(&w, Cmd::insert(i));
        assert_eq!(w.refs.get_cloned().open, Some(RefBarKind::NoteSettings));
        assert!(texts(&w).iter().any(|t| t == "Separator"));

        // Configure document-wide footnotes: LowerRoman, start 3, Each Section, Double separator.
        run(&w, Cmd::Refs(RefCmd::NoteFormat(1))); // LowerRoman
        run(&w, Cmd::Refs(RefCmd::NoteStart(true))); // 2
        run(&w, Cmd::Refs(RefCmd::NoteStart(true))); // 3
        run(&w, Cmd::Refs(RefCmd::NoteRestart(1))); // Section
        run(&w, Cmd::Refs(RefCmd::NoteSeparator(2))); // Double
        // Configure document-wide endnotes: UpperLetter, start 2, FullWidth separator.
        run(&w, Cmd::Refs(RefCmd::NoteKind(NoteKind::End)));
        run(&w, Cmd::Refs(RefCmd::NoteFormat(4))); // UpperLetter
        run(&w, Cmd::Refs(RefCmd::NoteStart(true))); // 2
        run(&w, Cmd::Refs(RefCmd::NoteSeparator(1))); // FullWidth
        {
            let e = ed.borrow();
            let opts = e.note_options();
            assert_eq!(opts.footnote.format, NoteNumFormat::LowerRoman);
            assert_eq!(opts.footnote.start, 3);
            assert_eq!(opts.footnote.restart, NoteRestart::Section);
            assert_eq!(opts.footnote.separator, NoteSeparator::Double);
            assert_eq!(opts.endnote.format, NoteNumFormat::UpperLetter);
            assert_eq!(opts.endnote.start, 2);
            assert_eq!(opts.endnote.separator, NoteSeparator::FullWidth);
            assert_eq!(e.doc.note_label(fn1), "iii");
            assert_eq!(e.doc.note_label(en1), "B");
            assert_eq!(e.doc.note_label(fn2), "iii");
        }

        // Move caret into Section 2 and override its footnote format to Symbol (*), start 1.
        let s2_block = ed.borrow().doc.anchor_of(fn2).unwrap().0;
        ed.borrow_mut().set_caret(Pos::new(s2_block, 0), false);
        run(&w, Cmd::Refs(RefCmd::NoteKind(NoteKind::Foot)));
        run(&w, Cmd::Refs(RefCmd::NoteScope(true)));
        run(&w, Cmd::Refs(RefCmd::NoteFormat(5))); // Symbol
        run(&w, Cmd::Refs(RefCmd::NoteStart(false))); // 2
        run(&w, Cmd::Refs(RefCmd::NoteStart(false))); // 1
        assert!(texts(&w).iter().any(|t| t == "Use Document"));
        assert_eq!(ed.borrow().doc.note_label(fn1), "iii");
        assert_eq!(ed.borrow().doc.note_label(fn2), "*");

        // Reset section override -> falls back to document settings (iii).
        run(&w, Cmd::Refs(RefCmd::NoteSectionReset));
        assert_eq!(ed.borrow().section_note_options(), None);
        assert_eq!(ed.borrow().doc.note_label(fn2), "iii");
        run(&w, Cmd::Refs(RefCmd::Close));
        assert_eq!(w.refs.get_cloned().open, None);
    }

    #[test]
    fn index_bar_marks_navigates_deletes_and_inserts_index() {
        let w = write("Algorithms overview.\nSorting details.\n");
        let ed = w.doc.borrow().ed.clone();
        // Select "Algorithms" in paragraph 0 and open Insert ▸ Index…
        {
            let mut e = ed.borrow_mut();
            e.anchor = Pos::new(0, 0);
            e.caret = Pos::new(0, 10);
        }
        let i = INSERT.iter().position(|l| *l == "Index…").unwrap();
        run(&w, Cmd::insert(i));
        assert_eq!(w.refs.get_cloned().open, Some(RefBarKind::Index));
        assert_eq!(w.refs_ui.idx_main.get_cloned().text(), "Algorithms");
        assert!(texts(&w).iter().any(|t| t == "Mark Entry"));

        // Mark primary entry.
        run(&w, Cmd::Refs(RefCmd::IndexMark));
        assert_eq!(ed.borrow().index_marks().len(), 1);

        // Move to paragraph 1 and mark subentry Algorithms: quicksort.
        ed.borrow_mut().set_caret(Pos::new(1, 7), false);
        w.refs_ui.idx_main.set(TextEdit::new("Algorithms"));
        w.refs_ui.idx_sub.set(TextEdit::new("quicksort"));
        run(&w, Cmd::Refs(RefCmd::IndexMark));
        assert_eq!(ed.borrow().index_marks().len(), 2);

        // Cycle marks and Go To first mark (paragraph 0).
        run(&w, Cmd::Refs(RefCmd::IndexMove(false)));
        run(&w, Cmd::Refs(RefCmd::IndexGoTo));
        assert_eq!(ed.borrow().caret.block, 0);

        // Insert Index at end of doc -> generates A, Algorithms, quicksort.
        ed.borrow_mut().set_caret(Pos::new(2, 0), false);
        run(&w, Cmd::Refs(RefCmd::IndexApply));
        assert!(ed.borrow().has_index());
        let (first, end) = fields::index_list_range(&ed.borrow().doc, None).unwrap();
        assert_eq!(end - first, 3);
        assert!(texts(&w).iter().any(|t| t == "Update Index"));

        // Delete the subentry ("Algorithms: quicksort") and Update Index -> leaves "A", "Algorithms" (2 paragraphs).
        run(&w, Cmd::Refs(RefCmd::IndexMove(true)));
        run(&w, Cmd::Refs(RefCmd::IndexDelete));
        assert_eq!(ed.borrow().index_marks().len(), 1);
        run(&w, Cmd::Refs(RefCmd::IndexApply));
        let (first, end) = fields::index_list_range(&ed.borrow().doc, None).unwrap();
        assert_eq!(end - first, 2);
        run(&w, Cmd::Refs(RefCmd::Close));
        assert_eq!(w.refs.get_cloned().open, None);
    }

    #[test]
    fn citation_and_bibliography_bars_manage_sources_styles_and_generate_bibliography() {
        let w = write("Consensus systems.\n\n");
        let ed = w.doc.borrow().ed.clone();
        let ci = INSERT.iter().position(|l| *l == "Citation…").unwrap();
        run(&w, Cmd::insert(ci));
        assert_eq!(w.refs.get_cloned().open, Some(RefBarKind::Citation));
        assert!(texts(&w).iter().any(|t| t == "Add Source"));

        // Invalid tag rejected.
        w.refs_ui.src_tag.set(TextEdit::new("bad tag"));
        run(&w, Cmd::Refs(RefCmd::SourceAdd));
        assert!(ed.borrow().sources().is_empty());

        // Add two sources (Book + Article).
        w.refs_ui.src_tag.set(TextEdit::new("Knu97"));
        w.refs_ui.src_author.set(TextEdit::new("Knuth, Donald E."));
        w.refs_ui.src_title.set(TextEdit::new("The Art of Computer Programming"));
        w.refs_ui.src_year.set(TextEdit::new("1997"));
        w.refs_ui.src_pub.set(TextEdit::new("Addison-Wesley"));
        run(&w, Cmd::Refs(RefCmd::SourceAdd));

        run(&w, Cmd::Refs(RefCmd::SourceKind(1))); // Article
        w.refs_ui.src_tag.set(TextEdit::new("Lam78"));
        w.refs_ui.src_author.set(TextEdit::new("Lamport, Leslie"));
        w.refs_ui.src_title.set(TextEdit::new("Time, Clocks"));
        w.refs_ui.src_year.set(TextEdit::new("1978"));
        w.refs_ui.src_pub.set(TextEdit::new("CACM"));
        run(&w, Cmd::Refs(RefCmd::SourceAdd));
        assert_eq!(ed.borrow().sources().len(), 2);
        assert!(texts(&w).iter().any(|t| t == "Insert Citation"));

        // Cite Lam78 at paragraph 0.
        ed.borrow_mut().set_caret(Pos::new(0, 18), false);
        run(&w, Cmd::Refs(RefCmd::CitationInsert));
        {
            let e = ed.borrow();
            let p0 = e.doc.para(0).unwrap();
            let cites = e.doc.fields_in(p0);
            assert_eq!(cites.len(), 1);
            assert_eq!(e.doc.field_text(cites[0].1), "(Lamport, 1978)");
        }

        // Open Insert ▸ Bibliography…, switch to IEEE, and Insert Bibliography.
        let bi = INSERT.iter().position(|l| *l == "Bibliography…").unwrap();
        run(&w, Cmd::insert(bi));
        assert_eq!(w.refs.get_cloned().open, Some(RefBarKind::Bibliography));
        assert!(texts(&w).iter().any(|t| t == "Insert Bibliography"));
        run(&w, Cmd::Refs(RefCmd::BibStyle(2))); // IEEE
        ed.borrow_mut().set_caret(Pos::new(1, 0), false);
        run(&w, Cmd::Refs(RefCmd::BibApply));
        assert!(ed.borrow().has_bibliography());
        assert!(texts(&w).iter().any(|t| t == "Update Bibliography"));
        let (bf, be) = fields::bib_range(&ed.borrow().doc, None).unwrap();
        assert_eq!(be - bf, 2);
        assert!(ed.borrow().doc.para(bf).unwrap().text.starts_with("[1] L. Lamport"));

        // Switch style to Chicago -> live updates existing bibliography AND inline citation!
        run(&w, Cmd::Refs(RefCmd::BibStyle(1))); // Chicago
        assert_eq!(ed.borrow().bib_style(), BibStyle::Chicago);
        let p0 = ed.borrow().doc.para(0).unwrap().clone();
        let f0 = ed.borrow().doc.fields_in(&p0)[0].1;
        assert_eq!(ed.borrow().doc.field_text(f0), "(Lamport 1978)");
        assert!(ed.borrow().doc.para(bf).unwrap().text.starts_with("Knuth, Donald E. 1997."));
        run(&w, Cmd::Refs(RefCmd::Close));
        assert_eq!(w.refs.get_cloned().open, None);
    }

    #[test]
    fn equation_bar_inserts_edits_and_reports_invalid_linear_form() {
        let w = write("Roots:");
        let ed = w.doc.borrow().ed.clone();
        let ei = INSERT.iter().position(|l| *l == "Equation…").unwrap();
        run(&w, Cmd::insert(ei));
        assert_eq!(w.refs.get_cloned().open, Some(RefBarKind::Equation));
        assert!(texts(&w).iter().any(|t| t == "Insert"));

        // Invalid nested equation surfaces an error without crashing or mutating doc.
        let deep = "(".repeat(70) + "x" + &")".repeat(70);
        w.refs_ui.eq_linear.set(TextEdit::new(&deep));
        run(&w, Cmd::Refs(RefCmd::EquationApply));
        assert!(w.refs.get_cloned().message.contains("Equation error"));
        assert_eq!(ed.borrow().doc.blocks.len(), 1);

        // Insert quadratic formula in Display mode.
        w.refs_ui.eq_linear.set(TextEdit::new("x = (-b ± √(b^2-4ac))/(2a)"));
        run(&w, Cmd::Refs(RefCmd::EquationApply));
        assert_eq!(ed.borrow().doc.blocks.len(), 2);
        assert!(texts(&w).iter().any(|t| t == "Update"));

        // Edit the inserted equation, toggle to Inline, and re-apply.
        let (_, eq) = ed.borrow().equation_at_caret().unwrap();
        assert!(eq.display);
        assert_eq!(eq.to_linear(), "x = (-b ± √(b^2 - 4ac))/(2a)");

        run(&w, Cmd::Refs(RefCmd::EquationDisplay));
        run(&w, Cmd::Refs(RefCmd::EquationSnippet(0))); // appends "()/()"
        w.refs_ui.eq_linear.set(TextEdit::new("E = mc^2"));
        run(&w, Cmd::Refs(RefCmd::EquationApply));
        let (_, eq2) = ed.borrow().equation_at_caret().unwrap();
        assert!(!eq2.display);
        assert_eq!(eq2.to_linear(), "E = mc^2");

        // Reopening Equation… while caret is on E = mc^2 pre-fills its linear form.
        run(&w, Cmd::Refs(RefCmd::Close));
        run(&w, Cmd::insert(ei));
        assert_eq!(w.refs_ui.eq_linear.get_cloned().text(), "E = mc^2");
        assert!(w.refs.get_cloned().eq_pos.is_some());
    }
}
