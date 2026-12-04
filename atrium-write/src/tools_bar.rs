//! Round 6 bars, dialogs, review extensions, mail merge, protection, and tools.

use std::cell::RefCell;
use std::rc::Rc;

use officina_text::accessibility::audit;
use officina_text::docprops::{
    clean_alt, clean_prop, EditRestriction, RestrictionMode,
};
use officina_text::find::FindFormat;
use officina_text::inspector::{inspect, remove_categories_ops, InspectorCategory};
use officina_text::mail_merge::{merge_to_one_doc, MergeSource};
use officina_text::merge::MergeError;
use officina_text::model::{AttrId, NoteKind, OBJECT_CHAR};
use officina_text::ops::TextOp;
use officina_text::track::{Resolve, ReviewView};
use pergola::geom::Rect;
use pergola::node::Node;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, type_size, Weight};
use pergola::view::{Ctx, View as _};
use pergola::widgets::{Button, MenuButton, MenuItem, MenuState, TextField};
use pergola::{Color, Mutable, TextStyle};
use pergola_richtext::{Editor, Pos, RichTextView};

use crate::app::{fit_text, group, Cmd, Write, FIND_H, MARGIN_H};
use crate::doc::{self, Doc};

/// Target categories offered by Go To (`Ctrl+G`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GoToKind {
    #[default]
    Page,
    Section,
    Line,
    Bookmark,
    Heading,
    Comment,
    Footnote,
    Endnote,
    Table,
}

impl GoToKind {
    pub const ALL: [Self; 9] = [
        Self::Page,
        Self::Section,
        Self::Line,
        Self::Bookmark,
        Self::Heading,
        Self::Comment,
        Self::Footnote,
        Self::Endnote,
        Self::Table,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Page => "Page",
            Self::Section => "Section",
            Self::Line => "Line",
            Self::Bookmark => "Bookmark",
            Self::Heading => "Heading",
            Self::Comment => "Comment",
            Self::Footnote => "Footnote",
            Self::Endnote => "Endnote",
            Self::Table => "Table",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct GoToBar {
    pub open: bool,
    pub kind: GoToKind,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WordCountBar {
    pub open: bool,
    pub include_notes: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AutoCorrectBar {
    pub open: bool,
    pub selected: usize,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PropsBar {
    pub open: bool,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RestrictBar {
    pub open: bool,
    pub mode: RestrictionMode,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AccessibilityBar {
    pub open: bool,
    pub at: usize,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct InspectorBar {
    pub open: bool,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MailMergeBar {
    pub open: bool,
    pub source_name: String,
    pub record_at: usize,
    pub preview: bool,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PdfOptsBar {
    pub open: bool,
    pub bookmarks: bool,
    pub tagged: bool,
    pub pdfa_2b: bool,
    pub message: String,
}

impl Default for PdfOptsBar {
    fn default() -> Self {
        Self {
            open: false,
            bookmarks: true,
            tagged: true,
            pdfa_2b: false,
            message: String::new(),
        }
    }
}

/// All bar states for Round 6 tools grouped in one `Mutable`.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolBars {
    pub goto: GoToBar,
    pub word_count: WordCountBar,
    pub autocorrect: AutoCorrectBar,
    pub props: PropsBar,
    pub restrict: RestrictBar,
    pub accessibility: AccessibilityBar,
    pub inspector: InspectorBar,
    pub mail_merge: MailMergeBar,
    pub pdf_opts: PdfOptsBar,
    pub review_view: ReviewView,
    pub review_author: Option<String>,
    pub compare_split: bool,
    pub unlocked: bool,
}

impl Default for ToolBars {
    fn default() -> Self {
        Self {
            goto: GoToBar::default(),
            word_count: WordCountBar::default(),
            autocorrect: AutoCorrectBar::default(),
            props: PropsBar::default(),
            restrict: RestrictBar::default(),
            accessibility: AccessibilityBar::default(),
            inspector: InspectorBar::default(),
            mail_merge: MailMergeBar::default(),
            pdf_opts: PdfOptsBar::default(),
            review_view: ReviewView::All,
            review_author: None,
            compare_split: false,
            unlocked: false,
        }
    }
}

impl ToolBars {
    pub fn close_all(&mut self) {
        self.goto.open = false;
        self.word_count.open = false;
        self.autocorrect.open = false;
        self.props.open = false;
        self.restrict.open = false;
        self.accessibility.open = false;
        self.inspector.open = false;
        self.mail_merge.open = false;
        self.pdf_opts.open = false;
    }

    pub fn open_height(&self) -> f32 {
        if self.props.open || self.autocorrect.open || self.inspector.open || self.mail_merge.open {
            MARGIN_H
        } else if self.goto.open
            || self.word_count.open
            || self.restrict.open
            || self.accessibility.open
            || self.pdf_opts.open
        {
            FIND_H
        } else {
            0.0
        }
    }
}

/// Text inputs, menus, and cached state for Round 6 tools.
pub struct ToolInputs {
    pub goto_input: Mutable<TextEdit>,
    pub goto_kind_menu: Mutable<MenuState>,
    pub ac_from: Mutable<TextEdit>,
    pub ac_to: Mutable<TextEdit>,
    pub prop_title: Mutable<TextEdit>,
    pub prop_author: Mutable<TextEdit>,
    pub prop_subject: Mutable<TextEdit>,
    pub prop_keywords: Mutable<TextEdit>,
    pub prop_category: Mutable<TextEdit>,
    pub prop_comments: Mutable<TextEdit>,
    pub restrict_pw: Mutable<TextEdit>,
    pub alt_text: Mutable<TextEdit>,
    pub merge_field_menu: Mutable<MenuState>,
    pub pdf_range: Mutable<TextEdit>,
    pub review_author_menu: Mutable<MenuState>,
    pub merge_source: RefCell<Option<MergeSource>>,
    pub compare_baseline: RefCell<Option<(String, Rc<RefCell<Editor>>)>>,
    pub view_cache: RefCell<Option<(u64, ReviewView, Rc<RefCell<Editor>>)>>,
}

impl Default for ToolInputs {
    fn default() -> Self {
        Self {
            goto_input: Mutable::new(TextEdit::new("1")),
            goto_kind_menu: Mutable::new(MenuState::default()),
            ac_from: Mutable::new(TextEdit::new("")),
            ac_to: Mutable::new(TextEdit::new("")),
            prop_title: Mutable::new(TextEdit::new("")),
            prop_author: Mutable::new(TextEdit::new("")),
            prop_subject: Mutable::new(TextEdit::new("")),
            prop_keywords: Mutable::new(TextEdit::new("")),
            prop_category: Mutable::new(TextEdit::new("")),
            prop_comments: Mutable::new(TextEdit::new("")),
            restrict_pw: Mutable::new(TextEdit::new("").secret(true)),
            alt_text: Mutable::new(TextEdit::new("")),
            merge_field_menu: Mutable::new(MenuState::default()),
            pdf_range: Mutable::new(TextEdit::new("")),
            review_author_menu: Mutable::new(MenuState::default()),
            merge_source: RefCell::new(None),
            compare_baseline: RefCell::new(None),
            view_cache: RefCell::new(None),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCmd {
    GoToOpen,
    GoToKind(usize),
    GoToStep(bool),
    GoToJump,
    GoToClose,
    WordCountOpen,
    WordCountNotesToggle,
    WordCountClose,
    AutoCorrectOpen,
    AutoCorrectToggleEnabled,
    AutoCorrectAdd,
    AutoCorrectDeleteSelected,
    AutoCorrectStep(bool),
    AutoCorrectClose,
    PropsOpen,
    PropsApply,
    PropsClose,
    RestrictOpen,
    RestrictMode(RestrictionMode),
    RestrictApply,
    RestrictUnlock,
    RestrictClose,
    MarkFinalToggle,
    AccessibilityOpen,
    AccessibilityStep(bool),
    AccessibilitySetAlt,
    AccessibilityClose,
    InspectorOpen,
    InspectorRemove(InspectorCategory),
    InspectorRemoveAll,
    InspectorClose,
    MailMergeOpen,
    MailMergeLoad,
    MailMergeInsertField(usize),
    MailMergePreviewToggle,
    MailMergeStep(bool),
    MailMergeFinishDoc,
    MailMergeFinishPdfs,
    MailMergeClose,
    PdfOptsOpen,
    PdfOptsBookmarks,
    PdfOptsTagged,
    PdfOptsPdfa,
    PdfOptsExport,
    PdfOptsClose,
    ReviewView(ReviewView),
    ReviewAuthor(usize),
    CompareSplitToggle,
    FindWildcardToggle,
    FindFormatBold,
    FindFormatItalic,
    FindFormatUnderline,
    FindFormatClear,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    ZoomSet(u16),
}

fn st(size: f32, weight: Weight, color: Color) -> TextStyle {
    TextStyle { family: font::SANS.into(), size, weight, color }
}

pub(crate) fn is_doc_body_locked(doc: &officina_text::model::TextDoc, tb: &ToolBars) -> bool {
    if doc.props.marked_final {
        return true;
    }
    if !tb.unlocked && doc.props.blocks_text_edits() {
        return true;
    }
    tb.review_view != ReviewView::All
}

pub(crate) fn is_doc_review_locked(doc: &officina_text::model::TextDoc, tb: &ToolBars) -> bool {
    !tb.unlocked && doc.props.forces_tracked_changes()
}

impl Write {
    pub fn has_any_text_bar_open(&self) -> bool {
        let tb = self.tools.get_cloned();
        self.find.get_cloned().open
            || self.spell.get_cloned().open
            || self.note.get_cloned().open
            || self.comment.get_cloned().open
            || self.password.get_cloned().open
            || self.style_bar.get_cloned().open
            || self.shape.get_cloned().open
            || self.margin.get_cloned().open
            || self.refs.get_cloned().open.is_some()
            || tb.goto.open
            || tb.autocorrect.open
            || tb.props.open
            || tb.restrict.open
            || tb.accessibility.open
            || tb.pdf_opts.open
            || self.chrome.palette.is_open()
    }

    pub fn is_body_locked(&self) -> bool {
        let tb = self.tools.get_cloned();
        let d = self.doc.borrow();
        let e = d.ed.borrow();
        is_doc_body_locked(&e.doc, &tb)
    }

    pub fn is_review_locked(&self) -> bool {
        let tb = self.tools.get_cloned();
        let d = self.doc.borrow();
        let e = d.ed.borrow();
        is_doc_review_locked(&e.doc, &tb)
    }

    pub fn notice_banner(&self) -> Option<&'static str> {
        let tb = self.tools.get_cloned();
        if tb.open_height() > 0.0
            || self.find.get_cloned().open
            || self.spell.get_cloned().open
            || self.note.get_cloned().open
            || self.comment.get_cloned().open
            || self.password.get_cloned().open
            || self.style_bar.get_cloned().open
            || self.shape.get_cloned().open
            || self.margin.get_cloned().open
            || self.font_open.get()
            || self.para_open()
            || self.refs.get_cloned().open.is_some()
            || self.doc.borrow().ed.borrow().review
        {
            return None;
        }
        let d = self.doc.borrow();
        let e = d.ed.borrow();
        if e.doc.props.marked_final {
            Some("MARKED AS FINAL — Read-only until you choose Edit Anyway.")
        } else if !tb.unlocked {
            e.doc.props.protection.as_ref().map(|p| match p.mode {
                RestrictionMode::ReadOnly => "RESTRICTED (Read-Only) — Unlock editing to change this document.",
                RestrictionMode::TrackedChangesOnly => "RESTRICTED (Tracked Changes Only) — Edits are tracked.",
                RestrictionMode::CommentsOnly => "RESTRICTED (Comments Only) — Only comments may be added.",
            })
        } else {
            None
        }
    }

    /// Key gate used by the window loop so Read-Only / Marked-as-Final / Comments-Only
    /// documents refuse modifying keystrokes when no dialog input field has focus.
    pub fn allow_edit_key(&self, hid_usage: u16, modifiers: u8) -> bool {
        if !self.is_body_locked() || self.has_any_text_bar_open() {
            return true;
        }
        let ctrl = modifiers & 0b0001_0001 != 0;
        let alt = modifiers & 0b0100_0100 != 0;
        let meta = modifiers & 0b1000_1000 != 0;
        if ctrl || alt || meta {
            // Allow navigation, Copy (C), Find (F), GoTo (G), Print (P), Zoom (=/-/0).
            if matches!(hid_usage, 0x06 | 0x09 | 0x0A | 0x13 | 0x2E | 0x2D | 0x27) {
                return true;
            }
            if matches!(hid_usage, 0x4A..=0x52) {
                return true;
            }
            return false;
        }
        // Without modifiers: allow Escape, arrows, Home/End/PgUp/PgDn, function keys.
        matches!(hid_usage, 0x29 | 0x3A..=0x45 | 0x4A..=0x4B | 0x4D..=0x52)
    }

    /// Called after a delimiter character was typed into the editor.
    pub fn after_text_delim(&self, delim: char) {
        if self.is_body_locked() {
            return;
        }
        let table = self.autocorrect.borrow().clone();
        let done = crate::autocorrect::apply_at_caret(&mut self.doc.borrow_mut(), &table, delim);
        if let Some((from, to)) = done {
            self.status(&format!("AutoCorrected “{from}” → “{to}”."));
            self.changed();
        }
    }

    /// Three-way merge of current doc (`ours`) and `theirs` against separate `base`.
    pub fn merge_three_way(&self, base: &Doc, theirs: &Doc, base_name: &str, theirs_name: &str) {
        let (mine_author, now, orig_name, protection) = {
            let d = self.doc.borrow();
            let e = d.ed.borrow();
            (e.author.to_string(), e.now.to_string(), d.name.clone(), d.protection.clone())
        };
        let theirs_author = theirs.ed.borrow().author.to_string();
        let res = self.doc.borrow().ed.borrow().doc.merged_three_way(
            &base.ed.borrow().doc,
            &theirs.ed.borrow().doc,
            &mine_author,
            if theirs_author.is_empty() { "Reviewer" } else { &theirs_author },
            &now,
        );
        match res {
            Ok((merged_doc, m)) => {
                let mut new_doc = Doc::from_text_doc(merged_doc, &orig_name);
                new_doc.protection = protection;
                new_doc.dirty = true;
                let has_review = !new_doc.ed.borrow().doc.scoped_edits().is_empty();
                new_doc.status = format!(
                    "Three-way merged “{theirs_name}” (base “{base_name}”): {} applied, {} conflict(s).",
                    m.applied, m.conflicts
                );
                let _old = self.replace(new_doc);
                self.update_tools(|tb| {
                    tb.unlocked = false;
                    tb.review_view = ReviewView::All;
                    tb.review_author = None;
                });
                self.doc.borrow().ed.borrow_mut().review = has_review;
                self.reveal_caret();
                self.changed();
            }
            Err(MergeError::NotSameOriginal) => {
                self.status(&format!("“{theirs_name}” or “{orig_name}” does not share “{base_name}” as its base."));
                self.changed();
            }
            Err(MergeError::HasConflicts) => {
                self.status("Resolve open merge conflicts before running a three-way merge.");
                self.changed();
            }
        }
    }

    /// Loads a mail-merge CSV / workbook source into the Mail Merge bar.
    pub fn load_merge_source(&self, source: MergeSource, name: &str) {
        let rows = source.record_count();
        let cols = source.headers.len();
        *self.tool_inputs.merge_source.borrow_mut() = Some(source);
        self.update_tools(|tb| {
            tb.mail_merge.open = true;
            tb.mail_merge.source_name = name.to_string();
            tb.mail_merge.record_at = 0;
            tb.mail_merge.preview = false;
            tb.mail_merge.message = format!("{cols} column(s), {rows} record(s)");
        });
        self.sync_merge_preview();
        self.changed();
    }

    /// Current PDF export options configured in the PDF Export Options bar.
    pub fn pdf_export_options(&self) -> (bool, bool, bool, String) {
        let tb = self.tools.get_cloned();
        let range = self.tool_inputs.pdf_range.get_cloned().text().to_string();
        (tb.pdf_opts.bookmarks, tb.pdf_opts.tagged, tb.pdf_opts.pdfa_2b, range)
    }

    pub(crate) fn preview_editor(&self) -> Option<Rc<RefCell<Editor>>> {
        let tb = self.tools.get_cloned();
        if tb.review_view == ReviewView::All {
            return None;
        }
        let d = self.doc.borrow();
        let e = d.ed.borrow();
        let doc_rev = e.revision;
        let mut slot = self.tool_inputs.view_cache.borrow_mut();
        if let Some((r, v, cached)) = slot.as_ref() {
            if *r == doc_rev && *v == tb.review_view {
                return Some(cached.clone());
            }
        }
        let how = match tb.review_view {
            ReviewView::Original => Resolve::Reject,
            ReviewView::NoMarkup | ReviewView::All => Resolve::Accept,
        };
        let resolved = e.doc.resolved_all(how);
        let prev = Rc::new(RefCell::new(Editor::new(resolved, doc::fonts())));
        *slot = Some((doc_rev, tb.review_view, prev.clone()));
        Some(prev)
    }

    fn sync_merge_preview(&self) {
        let tb = self.tools.get_cloned();
        let map = if tb.mail_merge.preview {
            self.tool_inputs
                .merge_source
                .borrow()
                .as_ref()
                .and_then(|s| s.record_map(tb.mail_merge.record_at))
        } else {
            None
        };
        let d = self.doc.borrow();
        let mut e = d.ed.borrow_mut();
        e.doc.merge_preview = map;
        e.cache = officina_text::layout::LayoutCache::default();
        e.pages = officina_text::paginate::Paginator::new(&e.doc);
        e.revision += 1;
    }

    fn clear_other_bars_for_tool(&self) {
        self.find.set(Default::default());
        self.spell.set(Default::default());
        self.note.set(Default::default());
        self.comment.set(Default::default());
        self.style_bar.set(Default::default());
        self.shape.set(Default::default());
        self.xref.set(Default::default());
        self.margin.set(Default::default());
        self.refs.set(Default::default());
        self.font_open.set(false);
        if self.para_open() {
            self.para.set(crate::para::ParaBar { open: None, ..self.para.get_cloned() });
        }
        self.doc.borrow().ed.borrow_mut().review = false;
    }

    /// Executes one [`ToolCmd`]; returns `Some(cmd)` if the window loop must open a picker.
    pub(crate) fn handle_tool_cmd(&self, tc: ToolCmd) -> Option<Cmd> {
        let mut forward = None;
        match tc {
            ToolCmd::ZoomIn => {
                let z = ((self.zoom.get() + 0.1) * 10.0).round() / 10.0;
                self.zoom.set(z.clamp(0.25, 4.0));
                self.sync_zoom_hud();
                self.status(&format!("Zoom {}%", (self.zoom.get() * 100.0).round() as u32));
            }
            ToolCmd::ZoomOut => {
                let z = ((self.zoom.get() - 0.1) * 10.0).round() / 10.0;
                self.zoom.set(z.clamp(0.25, 4.0));
                self.sync_zoom_hud();
                self.status(&format!("Zoom {}%", (self.zoom.get() * 100.0).round() as u32));
            }
            ToolCmd::ZoomReset => {
                self.zoom.set(1.0);
                self.sync_zoom_hud();
                self.status("Zoom 100%");
            }
            ToolCmd::ZoomSet(pct) => {
                self.zoom.set((pct as f32 / 100.0).clamp(0.25, 4.0));
                self.sync_zoom_hud();
                self.status(&format!("Zoom {}%", (self.zoom.get() * 100.0).round() as u32));
            }
            ToolCmd::ReviewView(v) => {
                self.update_tools(|tb| tb.review_view = v);
                if v != ReviewView::All {
                    self.status(match v {
                        ReviewView::NoMarkup => "Showing final text without markup (read-only view).",
                        ReviewView::Original => "Showing original text (read-only view).",
                        ReviewView::All => "",
                    });
                } else {
                    self.status("Showing all markup.");
                }
            }
            ToolCmd::ReviewAuthor(i) => {
                let authors = self.doc.borrow().ed.borrow().doc.review_authors();
                let picked = if i == 0 { None } else { authors.get(i - 1).cloned() };
                self.update_tools(|tb| tb.review_author = picked);
                self.doc.borrow().ed.borrow_mut().review_at = 0;
            }
            ToolCmd::CompareSplitToggle => {
                let has_base = self.tool_inputs.compare_baseline.borrow().is_some();
                if !has_base {
                    self.status("Use Tools ▸ Compare with… first to load the baseline document.");
                } else {
                    self.update_tools(|tb| tb.compare_split = !tb.compare_split);
                }
            }
            ToolCmd::FindWildcardToggle => {
                let mut fb = self.find.get_cloned();
                fb.wildcards = !fb.wildcards;
                self.find.set(fb);
            }
            ToolCmd::FindFormatBold => {
                let mut fb = self.find.get_cloned();
                fb.format.bold = cycle_opt_bool(fb.format.bold);
                self.find.set(fb);
            }
            ToolCmd::FindFormatItalic => {
                let mut fb = self.find.get_cloned();
                fb.format.italic = cycle_opt_bool(fb.format.italic);
                self.find.set(fb);
            }
            ToolCmd::FindFormatUnderline => {
                let mut fb = self.find.get_cloned();
                fb.format.underline = cycle_opt_bool(fb.format.underline);
                self.find.set(fb);
            }
            ToolCmd::FindFormatClear => {
                let mut fb = self.find.get_cloned();
                fb.format = FindFormat::default();
                self.find.set(fb);
            }
            ToolCmd::GoToOpen => {
                self.clear_other_bars_for_tool();
                self.update_tools(|tb| {
                    tb.close_all();
                    tb.goto.open = true;
                    tb.goto.message.clear();
                });
            }
            ToolCmd::GoToClose => self.update_tools(|tb| tb.goto.open = false),
            ToolCmd::GoToKind(i) => {
                self.update_tools(|tb| {
                    tb.goto.kind = GoToKind::ALL[i.min(GoToKind::ALL.len() - 1)];
                    tb.goto.message.clear();
                });
            }
            ToolCmd::GoToStep(next) => {
                let n: usize = self.tool_inputs.goto_input.get_cloned().text().trim().parse().unwrap_or(1);
                let new_n = if next { n.saturating_add(1) } else { n.saturating_sub(1).max(1) };
                self.tool_inputs.goto_input.set(TextEdit::new(&new_n.to_string()));
                self.run_goto();
            }
            ToolCmd::GoToJump => self.run_goto(),
            ToolCmd::WordCountOpen => {
                self.clear_other_bars_for_tool();
                self.update_tools(|tb| {
                    tb.close_all();
                    tb.word_count.open = true;
                });
            }
            ToolCmd::WordCountNotesToggle => {
                self.update_tools(|tb| tb.word_count.include_notes = !tb.word_count.include_notes);
            }
            ToolCmd::WordCountClose => self.update_tools(|tb| tb.word_count.open = false),
            ToolCmd::AutoCorrectOpen => {
                self.clear_other_bars_for_tool();
                self.update_tools(|tb| {
                    tb.close_all();
                    tb.autocorrect.open = true;
                    tb.autocorrect.message.clear();
                });
            }
            ToolCmd::AutoCorrectClose => self.update_tools(|tb| tb.autocorrect.open = false),
            ToolCmd::AutoCorrectToggleEnabled => {
                let enabled = {
                    let mut ac = self.autocorrect.borrow_mut();
                    ac.enabled = !ac.enabled;
                    ac.enabled
                };
                self.save_autocorrect();
                self.update_tools(|tb| {
                    tb.autocorrect.message = if enabled { "AutoCorrect enabled.".into() } else { "AutoCorrect paused.".into() };
                });
            }
            ToolCmd::AutoCorrectStep(next) => {
                let len = self.autocorrect.borrow().entries.len();
                self.update_tools(|tb| {
                    if len == 0 {
                        tb.autocorrect.selected = 0;
                    } else if next {
                        tb.autocorrect.selected = (tb.autocorrect.selected + 1) % len;
                    } else {
                        tb.autocorrect.selected = if tb.autocorrect.selected == 0 { len - 1 } else { tb.autocorrect.selected - 1 };
                    }
                });
            }
            ToolCmd::AutoCorrectAdd => {
                let from = self.tool_inputs.ac_from.get_cloned().text().to_string();
                let to = self.tool_inputs.ac_to.get_cloned().text().to_string();
                let ok = self.autocorrect.borrow_mut().set(&from, &to);
                if ok {
                    self.save_autocorrect();
                    self.tool_inputs.ac_from.set(TextEdit::new(""));
                    self.tool_inputs.ac_to.set(TextEdit::new(""));
                    let idx = self.autocorrect.borrow().entries.iter().position(|(k, _)| k == from.trim()).unwrap_or(0);
                    self.update_tools(|tb| {
                        tb.autocorrect.selected = idx;
                        tb.autocorrect.message = format!("Saved “{}” → “{}”.", from.trim(), to.trim());
                    });
                } else {
                    self.update_tools(|tb| tb.autocorrect.message = "Enter valid trigger and replacement.".into());
                }
            }
            ToolCmd::AutoCorrectDeleteSelected => {
                let sel = self.tools.get_cloned().autocorrect.selected;
                let removed = {
                    let mut ac = self.autocorrect.borrow_mut();
                    ac.entries.get(sel).map(|(k, _)| k.clone()).filter(|k| ac.remove(k))
                };
                if let Some(k) = removed {
                    self.save_autocorrect();
                    let len = self.autocorrect.borrow().entries.len();
                    self.update_tools(|tb| {
                        tb.autocorrect.selected = tb.autocorrect.selected.min(len.saturating_sub(1));
                        tb.autocorrect.message = format!("Removed “{k}”.");
                    });
                }
            }
            ToolCmd::PropsOpen => {
                self.clear_other_bars_for_tool();
                let p = self.doc.borrow().ed.borrow().doc.props.clone();
                self.tool_inputs.prop_title.set(TextEdit::new(&p.title));
                self.tool_inputs.prop_author.set(TextEdit::new(&p.author));
                self.tool_inputs.prop_subject.set(TextEdit::new(&p.subject));
                self.tool_inputs.prop_keywords.set(TextEdit::new(&p.keywords));
                self.tool_inputs.prop_category.set(TextEdit::new(&p.category));
                self.tool_inputs.prop_comments.set(TextEdit::new(&p.comments));
                self.update_tools(|tb| {
                    tb.close_all();
                    tb.props.open = true;
                    tb.props.message.clear();
                });
            }
            ToolCmd::PropsClose => self.update_tools(|tb| tb.props.open = false),
            ToolCmd::PropsApply => {
                if self.is_body_locked() {
                    self.update_tools(|tb| tb.props.message = "Document is read-only.".into());
                } else {
                    let before = self.doc.borrow().ed.borrow().doc.props.clone();
                    let mut after = before.clone();
                    after.title = clean_prop(self.tool_inputs.prop_title.get_cloned().text(), false);
                    after.author = clean_prop(self.tool_inputs.prop_author.get_cloned().text(), false);
                    after.subject = clean_prop(self.tool_inputs.prop_subject.get_cloned().text(), false);
                    after.keywords = clean_prop(self.tool_inputs.prop_keywords.get_cloned().text(), false);
                    after.category = clean_prop(self.tool_inputs.prop_category.get_cloned().text(), false);
                    after.comments = clean_prop(self.tool_inputs.prop_comments.get_cloned().text(), true);
                    if after != before {
                        self.doc.borrow_mut().apply_ops(
                            "Document Properties",
                            vec![TextOp::SetProperties { props: after }],
                            Vec::new(),
                            Vec::new(),
                        );
                    }
                    self.update_tools(|tb| tb.props.message = "Updated document properties.".into());
                    self.status("Updated document properties.");
                }
            }
            ToolCmd::RestrictOpen => {
                self.clear_other_bars_for_tool();
                let mode = self
                    .doc
                    .borrow()
                    .ed
                    .borrow()
                    .doc
                    .props
                    .protection
                    .as_ref()
                    .map_or(RestrictionMode::ReadOnly, |p| p.mode);
                self.tool_inputs.restrict_pw.set(TextEdit::new("").secret(true));
                self.update_tools(|tb| {
                    tb.close_all();
                    tb.restrict.open = true;
                    tb.restrict.mode = mode;
                    tb.restrict.message.clear();
                });
            }
            ToolCmd::RestrictClose => self.update_tools(|tb| tb.restrict.open = false),
            ToolCmd::RestrictMode(m) => self.update_tools(|tb| tb.restrict.mode = m),
            ToolCmd::RestrictApply => {
                let before = self.doc.borrow().ed.borrow().doc.props.clone();
                let can_change = before.protection.is_none() || self.tools.get_cloned().unlocked;
                if !can_change {
                    self.update_tools(|tb| tb.restrict.message = "Unlock existing restriction first.".into());
                } else {
                    let pw_owned = self.tool_inputs.restrict_pw.get_cloned().text().to_string();
                    let mode = self.tools.get_cloned().restrict.mode;
                    let mut after = before.clone();
                    after.protection = Some(EditRestriction::new(mode, Some(pw_owned.as_str()).filter(|s| !s.is_empty())));
                    self.doc.borrow_mut().apply_ops(
                        "Restrict Editing",
                        vec![TextOp::SetProperties { props: after }],
                        Vec::new(),
                        Vec::new(),
                    );
                    if mode == RestrictionMode::TrackedChangesOnly {
                        self.doc.borrow().ed.borrow_mut().set_tracking(true);
                    }
                    self.tool_inputs.restrict_pw.set(TextEdit::new("").secret(true));
                    self.update_tools(|tb| {
                        tb.unlocked = false;
                        tb.restrict.message = format!("Enforcing: {}.", mode.label());
                    });
                    self.status(&format!("Restrict Editing enabled: {}.", mode.label()));
                }
            }
            ToolCmd::RestrictUnlock => {
                let pw = self.tool_inputs.restrict_pw.get_cloned().text().to_string();
                let before = self.doc.borrow().ed.borrow().doc.props.clone();
                let ok = before.protection.as_ref().is_none_or(|p| p.verify(&pw));
                if !ok {
                    self.update_tools(|tb| tb.restrict.message = "Incorrect restriction password.".into());
                } else {
                    let mut after = before.clone();
                    after.protection = None;
                    if after != before {
                        self.doc.borrow_mut().apply_ops(
                            "Stop Protection",
                            vec![TextOp::SetProperties { props: after }],
                            Vec::new(),
                            Vec::new(),
                        );
                    }
                    self.tool_inputs.restrict_pw.set(TextEdit::new("").secret(true));
                    self.update_tools(|tb| {
                        tb.unlocked = true;
                        tb.restrict.message = "Restriction removed.".into();
                    });
                    self.status("Editing restriction removed.");
                }
            }
            ToolCmd::MarkFinalToggle => {
                let before = self.doc.borrow().ed.borrow().doc.props.clone();
                let locked_by_mode = before
                    .protection
                    .as_ref()
                    .is_some_and(|p| matches!(p.mode, RestrictionMode::ReadOnly | RestrictionMode::CommentsOnly));
                if locked_by_mode && !self.tools.get_cloned().unlocked {
                    self.status("Unlock editing restriction before changing Mark as Final.");
                } else {
                    let mut after = before.clone();
                    after.marked_final = !before.marked_final;
                    let now_final = after.marked_final;
                    self.doc.borrow_mut().apply_ops(
                        if now_final { "Mark as Final" } else { "Edit Anyway" },
                        vec![TextOp::SetProperties { props: after }],
                        Vec::new(),
                        Vec::new(),
                    );
                    self.status(if now_final { "Marked document as final." } else { "Editing resumed." });
                }
            }
            ToolCmd::AccessibilityOpen => {
                self.clear_other_bars_for_tool();
                self.update_tools(|tb| {
                    tb.close_all();
                    tb.accessibility.open = true;
                    tb.accessibility.at = 0;
                    tb.accessibility.message.clear();
                });
                self.sync_accessibility_selection();
            }
            ToolCmd::AccessibilityClose => self.update_tools(|tb| tb.accessibility.open = false),
            ToolCmd::AccessibilityStep(next) => {
                let n = audit(&self.doc.borrow().ed.borrow().doc).len();
                self.update_tools(|tb| {
                    if n == 0 {
                        tb.accessibility.at = 0;
                    } else if next {
                        tb.accessibility.at = (tb.accessibility.at + 1) % n;
                    } else {
                        tb.accessibility.at = if tb.accessibility.at == 0 { n - 1 } else { tb.accessibility.at - 1 };
                    }
                    tb.accessibility.message.clear();
                });
                self.sync_accessibility_selection();
            }
            ToolCmd::AccessibilitySetAlt => {
                if self.is_body_locked() {
                    self.update_tools(|tb| tb.accessibility.message = "Document is read-only.".into());
                } else {
                    let alt = clean_alt(self.tool_inputs.alt_text.get_cloned().text());
                    let target = {
                        let d = self.doc.borrow();
                        let e = d.ed.borrow();
                        let issues = audit(&e.doc);
                        let at = self.tools.get_cloned().accessibility.at;
                        issues
                            .get(at)
                            .and_then(|i| i.object_target)
                            .or_else(|| find_object_at_block(&e.doc, e.caret.block, e.caret.at))
                    };
                    if let Some((b, off)) = target {
                        let (ops, new_attrs) = {
                            let d = self.doc.borrow();
                            let e = d.ed.borrow();
                            let old_len = e.doc.attrs.len();
                            let mut cloned = e.doc.clone();
                            let ops = cloned.set_object_alt_ops(b, off, &alt);
                            let added = (old_len..cloned.attrs.len())
                                .map(|k| cloned.attrs.get(k as AttrId).clone())
                                .collect();
                            (ops, added)
                        };
                        self.doc.borrow_mut().apply_ops("Edit Alt Text", ops, new_attrs, Vec::new());
                        self.update_tools(|tb| tb.accessibility.message = "Alt text updated.".into());
                        self.sync_accessibility_selection();
                    } else {
                        self.update_tools(|tb| tb.accessibility.message = "No image/shape selected.".into());
                    }
                }
            }
            ToolCmd::InspectorOpen => {
                self.clear_other_bars_for_tool();
                self.update_tools(|tb| {
                    tb.close_all();
                    tb.inspector.open = true;
                    tb.inspector.message.clear();
                });
            }
            ToolCmd::InspectorClose => self.update_tools(|tb| tb.inspector.open = false),
            ToolCmd::InspectorRemove(cat) => self.run_inspector(&[cat]),
            ToolCmd::InspectorRemoveAll => self.run_inspector(&InspectorCategory::ALL),
            ToolCmd::MailMergeOpen => {
                self.clear_other_bars_for_tool();
                self.update_tools(|tb| {
                    tb.close_all();
                    tb.mail_merge.open = true;
                    tb.mail_merge.message.clear();
                });
            }
            ToolCmd::MailMergeClose => {
                self.update_tools(|tb| {
                    tb.mail_merge.open = false;
                    tb.mail_merge.preview = false;
                });
                self.sync_merge_preview();
            }
            ToolCmd::MailMergeLoad => {
                forward = Some(Cmd::Tool(ToolCmd::MailMergeLoad));
            }
            ToolCmd::MailMergeInsertField(i) => {
                if self.is_body_locked() {
                    self.update_tools(|tb| tb.mail_merge.message = "Document is read-only.".into());
                } else {
                    let field_name = self
                        .tool_inputs
                        .merge_source
                        .borrow()
                        .as_ref()
                        .and_then(|s| s.headers.get(i).cloned());
                    if let Some(name) = field_name {
                        let (ops, new_attrs) = {
                            let d = self.doc.borrow();
                            let e = d.ed.borrow();
                            let b = e.caret.block;
                            let at = e.caret.at;
                            let base = e.doc.para(b).map_or(0, |p| p.attr_at(at));
                            let old_len = e.doc.attrs.len();
                            let mut cloned = e.doc.clone();
                            let ops = cloned.insert_merge_field_ops(b, at, &name, base);
                            let added = (old_len..cloned.attrs.len())
                                .map(|k| cloned.attrs.get(k as AttrId).clone())
                                .collect();
                            (ops, added)
                        };
                        self.doc.borrow_mut().apply_ops("Insert Merge Field", ops, new_attrs, Vec::new());
                        self.update_tools(|tb| tb.mail_merge.message = format!("Inserted «{name}»."));
                    }
                }
            }
            ToolCmd::MailMergePreviewToggle => {
                let count = self.tool_inputs.merge_source.borrow().as_ref().map_or(0, |s| s.record_count());
                if count == 0 {
                    self.update_tools(|tb| tb.mail_merge.message = "Load a CSV or spreadsheet first.".into());
                } else {
                    self.update_tools(|tb| tb.mail_merge.preview = !tb.mail_merge.preview);
                    self.sync_merge_preview();
                }
            }
            ToolCmd::MailMergeStep(next) => {
                let count = self.tool_inputs.merge_source.borrow().as_ref().map_or(0, |s| s.record_count());
                if count > 0 {
                    self.update_tools(|tb| {
                        tb.mail_merge.preview = true;
                        tb.mail_merge.record_at = if next {
                            (tb.mail_merge.record_at + 1) % count
                        } else if tb.mail_merge.record_at == 0 {
                            count - 1
                        } else {
                            tb.mail_merge.record_at - 1
                        };
                    });
                    self.sync_merge_preview();
                }
            }
            ToolCmd::MailMergeFinishDoc => {
                let src = self.tool_inputs.merge_source.borrow().clone();
                match src {
                    None => self.update_tools(|tb| tb.mail_merge.message = "Load a merge source first.".into()),
                    Some(source) => {
                        let base_doc = self.doc.borrow().ed.borrow().doc.clone();
                        let stem = crate::files::stem_of(&self.doc.borrow().name).to_string();
                        match merge_to_one_doc(&base_doc, &source) {
                            Ok(merged) => {
                                let count = source.record_count();
                                let mut d = Doc::from_text_doc(merged, &format!("{stem}-merged.owrite"));
                                d.from_template = true;
                                d.dirty = true;
                                d.status = format!("Finished mail merge for {count} record(s).");
                                self.replace(d);
                                self.update_tools(|tb| tb.mail_merge.preview = false);
                                self.reveal_caret();
                            }
                            Err(why) => self.update_tools(|tb| tb.mail_merge.message = why.into()),
                        }
                    }
                }
            }
            ToolCmd::MailMergeFinishPdfs => {
                let count = self.tool_inputs.merge_source.borrow().as_ref().map_or(0, |s| s.record_count());
                if count == 0 {
                    self.update_tools(|tb| tb.mail_merge.message = "Load a merge source first.".into());
                } else {
                    forward = Some(Cmd::Tool(ToolCmd::MailMergeFinishPdfs));
                }
            }
            ToolCmd::PdfOptsOpen => {
                self.clear_other_bars_for_tool();
                self.update_tools(|tb| {
                    tb.close_all();
                    tb.pdf_opts.open = true;
                    tb.pdf_opts.message.clear();
                });
            }
            ToolCmd::PdfOptsClose => self.update_tools(|tb| tb.pdf_opts.open = false),
            ToolCmd::PdfOptsBookmarks => self.update_tools(|tb| tb.pdf_opts.bookmarks = !tb.pdf_opts.bookmarks),
            ToolCmd::PdfOptsTagged => self.update_tools(|tb| tb.pdf_opts.tagged = !tb.pdf_opts.tagged),
            ToolCmd::PdfOptsPdfa => self.update_tools(|tb| {
                tb.pdf_opts.pdfa_2b = !tb.pdf_opts.pdfa_2b;
                if tb.pdf_opts.pdfa_2b {
                    tb.pdf_opts.tagged = true;
                }
            }),
            ToolCmd::PdfOptsExport => {
                forward = Some(Cmd::ExportPdf);
            }
        }
        self.changed();
        forward
    }

    fn run_inspector(&self, cats: &[InspectorCategory]) {
        if self.is_body_locked() {
            self.update_tools(|tb| tb.inspector.message = "Document is read-only.".into());
            return;
        }
        let ops = {
            let d = self.doc.borrow();
            let mut cloned = d.ed.borrow().doc.clone();
            remove_categories_ops(&mut cloned, cats)
        };
        if ops.is_empty() {
            self.update_tools(|tb| tb.inspector.message = "Nothing to remove.".into());
        } else {
            self.doc.borrow_mut().apply_ops("Document Inspector", ops, Vec::new(), Vec::new());
            self.update_tools(|tb| tb.inspector.message = "Removed selected metadata (1 undo step).".into());
            self.status("Document Inspector removed selected items.");
        }
    }

    fn sync_accessibility_selection(&self) {
        let issues = audit(&self.doc.borrow().ed.borrow().doc);
        let at = self.tools.get_cloned().accessibility.at;
        let issue = issues.get(at).cloned();
        if let Some(ref i) = issue {
            if let Some(b) = i.block {
                let off = i.offset.unwrap_or(0);
                let existing_alt = i
                    .object_target
                    .and_then(|(ob, oo)| {
                        let d = self.doc.borrow();
                        let e = d.ed.borrow();
                        let p = e.doc.para(ob)?;
                        e.doc.attrs.get(p.attr_at(oo)).alt.as_deref().map(str::to_string)
                    })
                    .unwrap_or_default();
                self.tool_inputs.alt_text.set(TextEdit::new(&existing_alt));
                self.doc.borrow().ed.borrow_mut().set_caret(Pos::new(b, off), false);
                self.reveal_caret();
            }
        }
    }

    fn run_goto(&self) {
        let kind = self.tools.get_cloned().goto.kind;
        let query = self.tool_inputs.goto_input.get_cloned().text().trim().to_string();
        let target: Result<Pos, &'static str> = {
            let d = self.doc.borrow();
            let mut e = d.ed.borrow_mut();
            resolve_goto(&mut e, kind, &query)
        };
        match target {
            Ok(pos) => {
                self.doc.borrow().ed.borrow_mut().set_caret(pos, false);
                self.reveal_caret();
                self.update_tools(|tb| tb.goto.message.clear());
            }
            Err(msg) => self.update_tools(|tb| tb.goto.message = msg.to_string()),
        }
    }

    pub fn render_tool_bars(&self, ctx: &mut Ctx, w: f32) {
        let t = ctx.theme;
        let y = self.ribbon_height();
        let push = |tc: ToolCmd| {
            let cmds = self.cmds.clone();
            move || cmds.lock().unwrap().push(Cmd::Tool(tc))
        };
        let tb = self.tools.get_cloned();

        if tb.goto.open {
            ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, FIND_H), fill: t.bg_surface(), radius: 0.0 });
            ctx.add(Node::Text { rect: Rect::new(12.0, y + 14.0, 56.0, 20.0), content: "Go To".into(), style: st(type_size::MD, Weight::Semibold, t.text_primary()) });
            let kind_items: Vec<MenuItem> = GoToKind::ALL.iter().map(|k| MenuItem::new(k.label()).radio(*k == tb.goto.kind)).collect();
            let cmds = self.cmds.clone();
            MenuButton::new(tb.goto.kind.label().to_string(), self.tool_inputs.goto_kind_menu.clone(), kind_items, move |i| cmds.lock().unwrap().push(Cmd::Tool(ToolCmd::GoToKind(i)))).at(72.0, y + 8.0).width(120.0).render(ctx);
            let cmds = self.cmds.clone();
            TextField::new(self.tool_inputs.goto_input.clone()).placeholder("Number or name").autofocus(true).at(200.0, y + 8.0).width(180.0).on_submit(move |_| cmds.lock().unwrap().push(Cmd::Tool(ToolCmd::GoToJump))).render(ctx);
            Button::secondary("‹").at(388.0, y + 8.0).width(32.0).on_click(push(ToolCmd::GoToStep(false))).render(ctx);
            Button::secondary("›").at(424.0, y + 8.0).width(32.0).on_click(push(ToolCmd::GoToStep(true))).render(ctx);
            Button::primary("Go To").at(464.0, y + 8.0).width(72.0).on_click(push(ToolCmd::GoToJump)).render(ctx);
            if !tb.goto.message.is_empty() {
                ctx.add(Node::Text { rect: Rect::new(548.0, y + 15.0, (w - 636.0).max(0.0), 18.0), content: tb.goto.message.clone(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
            }
            Button::secondary("Close").at(w - 76.0, y + 8.0).width(64.0).on_click(push(ToolCmd::GoToClose)).render(ctx);
            ctx.add(Node::Rect { rect: Rect::new(0.0, y + FIND_H - 1.0, w, 1.0), fill: t.border_default(), radius: 0.0 });
            return;
        }

        if tb.word_count.open {
            ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, FIND_H), fill: t.bg_surface(), radius: 0.0 });
            let stats = {
                let d = self.doc.borrow();
                let e = d.ed.borrow();
                e.doc.doc_stats(e.pages.pages(), tb.word_count.include_notes)
            };
            let summary = format!(
                "Pages {} · Words {} · Characters (no spaces) {} · Characters (with spaces) {} · Paragraphs {} · Lines {}",
                group(stats.pages as u64),
                group(stats.words),
                group(stats.chars_no_spaces),
                group(stats.chars),
                group(stats.paragraphs),
                group(stats.lines),
            );
            ctx.add(Node::Text { rect: Rect::new(12.0, y + 14.0, (w - 310.0).max(120.0), 20.0), content: fit_text(&summary, (w - 310.0).max(120.0), &st(type_size::SM, Weight::Semibold, t.text_primary())), style: st(type_size::SM, Weight::Semibold, t.text_primary()) });
            let notes_btn = if tb.word_count.include_notes { Button::primary("Include Notes ✓") } else { Button::secondary("Include Notes") };
            notes_btn.at(w - 230.0, y + 8.0).width(144.0).on_click(push(ToolCmd::WordCountNotesToggle)).render(ctx);
            Button::secondary("Close").at(w - 76.0, y + 8.0).width(64.0).on_click(push(ToolCmd::WordCountClose)).render(ctx);
            ctx.add(Node::Rect { rect: Rect::new(0.0, y + FIND_H - 1.0, w, 1.0), fill: t.border_default(), radius: 0.0 });
            return;
        }

        if tb.autocorrect.open {
            ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, MARGIN_H), fill: t.bg_surface(), radius: 0.0 });
            let (enabled, total, cur) = {
                let ac = self.autocorrect.borrow();
                let item = ac.entries.get(tb.autocorrect.selected).cloned();
                (ac.enabled, ac.entries.len(), item)
            };
            let on_btn = if enabled { Button::primary("Enabled ✓") } else { Button::secondary("Disabled") };
            on_btn.at(12.0, y + 8.0).width(104.0).on_click(push(ToolCmd::AutoCorrectToggleEnabled)).render(ctx);
            TextField::new(self.tool_inputs.ac_from.clone()).placeholder("Replace").at(124.0, y + 8.0).width(140.0).render(ctx);
            TextField::new(self.tool_inputs.ac_to.clone()).placeholder("With").at(272.0, y + 8.0).width(160.0).render(ctx);
            Button::primary("Add / Update").at(440.0, y + 8.0).width(116.0).on_click(push(ToolCmd::AutoCorrectAdd)).render(ctx);
            Button::secondary("Close").at(w - 76.0, y + 8.0).width(64.0).on_click(push(ToolCmd::AutoCorrectClose)).render(ctx);
            let ry = y + FIND_H + 8.0;
            Button::secondary("‹").at(12.0, ry).width(32.0).on_click(push(ToolCmd::AutoCorrectStep(false))).render(ctx);
            Button::secondary("›").at(48.0, ry).width(32.0).on_click(push(ToolCmd::AutoCorrectStep(true))).render(ctx);
            let cur_lbl = match cur {
                Some((a, b)) if total > 0 => format!("Entry {} of {total}: “{a}” → “{b}”", tb.autocorrect.selected + 1),
                _ => "No AutoCorrect entries".into(),
            };
            ctx.add(Node::Text { rect: Rect::new(88.0, ry + 6.0, 320.0, 20.0), content: cur_lbl, style: st(type_size::SM, Weight::Regular, t.text_primary()) });
            Button::secondary("Delete Entry").at(420.0, ry).width(112.0).on_click(push(ToolCmd::AutoCorrectDeleteSelected)).render(ctx);
            if !tb.autocorrect.message.is_empty() {
                ctx.add(Node::Text { rect: Rect::new(544.0, ry + 6.0, (w - 560.0).max(0.0), 20.0), content: tb.autocorrect.message.clone(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
            }
            ctx.add(Node::Rect { rect: Rect::new(0.0, y + MARGIN_H - 1.0, w, 1.0), fill: t.border_default(), radius: 0.0 });
            return;
        }

        if tb.props.open {
            ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, MARGIN_H), fill: t.bg_surface(), radius: 0.0 });
            let fw = ((w - 220.0) / 3.0).clamp(110.0, 220.0);
            TextField::new(self.tool_inputs.prop_title.clone()).placeholder("Title").at(12.0, y + 8.0).width(fw).render(ctx);
            TextField::new(self.tool_inputs.prop_author.clone()).placeholder("Author").at(18.0 + fw, y + 8.0).width(fw).render(ctx);
            TextField::new(self.tool_inputs.prop_subject.clone()).placeholder("Subject").at(24.0 + fw * 2.0, y + 8.0).width(fw).render(ctx);
            Button::primary("Apply").at(w - 154.0, y + 8.0).width(70.0).on_click(push(ToolCmd::PropsApply)).render(ctx);
            Button::secondary("Close").at(w - 76.0, y + 8.0).width(64.0).on_click(push(ToolCmd::PropsClose)).render(ctx);
            let ry = y + FIND_H + 8.0;
            TextField::new(self.tool_inputs.prop_keywords.clone()).placeholder("Keywords").at(12.0, ry).width(fw).render(ctx);
            TextField::new(self.tool_inputs.prop_category.clone()).placeholder("Category").at(18.0 + fw, ry).width(fw).render(ctx);
            TextField::new(self.tool_inputs.prop_comments.clone()).placeholder("Comments").at(24.0 + fw * 2.0, ry).width(fw).render(ctx);
            if !tb.props.message.is_empty() {
                ctx.add(Node::Text { rect: Rect::new(32.0 + fw * 3.0, ry + 6.0, (w - (44.0 + fw * 3.0)).max(0.0), 20.0), content: tb.props.message.clone(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
            }
            ctx.add(Node::Rect { rect: Rect::new(0.0, y + MARGIN_H - 1.0, w, 1.0), fill: t.border_default(), radius: 0.0 });
            return;
        }

        if tb.restrict.open {
            ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, FIND_H), fill: t.bg_surface(), radius: 0.0 });
            let mut x = 12.0;
            for (m, label, wd) in [
                (RestrictionMode::ReadOnly, "Read Only", 92.0),
                (RestrictionMode::TrackedChangesOnly, "Tracked Only", 112.0),
                (RestrictionMode::CommentsOnly, "Comments Only", 124.0),
            ] {
                let b = if tb.restrict.mode == m { Button::primary(label) } else { Button::secondary(label) };
                b.at(x, y + 8.0).width(wd).on_click(push(ToolCmd::RestrictMode(m))).render(ctx);
                x += wd + 6.0;
            }
            TextField::new(self.tool_inputs.restrict_pw.clone()).placeholder("Optional password").at(x, y + 8.0).width(160.0).render(ctx);
            x += 168.0;
            Button::primary("Start Enforcing").at(x, y + 8.0).width(126.0).on_click(push(ToolCmd::RestrictApply)).render(ctx);
            x += 132.0;
            Button::secondary("Stop Protection").at(x, y + 8.0).width(126.0).on_click(push(ToolCmd::RestrictUnlock)).render(ctx);
            x += 134.0;
            if !tb.restrict.message.is_empty() {
                ctx.add(Node::Text { rect: Rect::new(x, y + 15.0, (w - x - 84.0).max(0.0), 18.0), content: tb.restrict.message.clone(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
            }
            Button::secondary("Close").at(w - 76.0, y + 8.0).width(64.0).on_click(push(ToolCmd::RestrictClose)).render(ctx);
            ctx.add(Node::Rect { rect: Rect::new(0.0, y + FIND_H - 1.0, w, 1.0), fill: t.border_default(), radius: 0.0 });
            return;
        }

        if tb.accessibility.open {
            ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, FIND_H), fill: t.bg_surface(), radius: 0.0 });
            let issues = audit(&self.doc.borrow().ed.borrow().doc);
            let at = tb.accessibility.at.min(issues.len().saturating_sub(1));
            let line = match issues.get(at) {
                Some(i) => format!("[{}] {} of {}: {} — {}", i.severity.label(), at + 1, issues.len(), i.summary, i.suggestion),
                None => "No accessibility issues found.".into(),
            };
            ctx.add(Node::Text { rect: Rect::new(12.0, y + 14.0, (w - 490.0).max(120.0), 20.0), content: fit_text(&line, (w - 490.0).max(120.0), &st(type_size::SM, Weight::Semibold, t.text_primary())), style: st(type_size::SM, Weight::Semibold, t.text_primary()) });
            Button::secondary("‹").at(w - 468.0, y + 8.0).width(32.0).on_click(push(ToolCmd::AccessibilityStep(false))).render(ctx);
            Button::secondary("›").at(w - 432.0, y + 8.0).width(32.0).on_click(push(ToolCmd::AccessibilityStep(true))).render(ctx);
            TextField::new(self.tool_inputs.alt_text.clone()).placeholder("Alt text").at(w - 392.0, y + 8.0).width(204.0).render(ctx);
            Button::primary("Set Alt Text").at(w - 182.0, y + 8.0).width(98.0).on_click(push(ToolCmd::AccessibilitySetAlt)).render(ctx);
            Button::secondary("Close").at(w - 76.0, y + 8.0).width(64.0).on_click(push(ToolCmd::AccessibilityClose)).render(ctx);
            ctx.add(Node::Rect { rect: Rect::new(0.0, y + FIND_H - 1.0, w, 1.0), fill: t.border_default(), radius: 0.0 });
            return;
        }

        if tb.inspector.open {
            ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, MARGIN_H), fill: t.bg_surface(), radius: 0.0 });
            let findings = inspect(&self.doc.borrow().ed.borrow().doc);
            let summary = if findings.is_empty() {
                "No hidden metadata, comments, or revisions found.".to_string()
            } else {
                findings.iter().map(|f| format!("{}: {}", f.category.label(), f.summary)).collect::<Vec<_>>().join(" · ")
            };
            ctx.add(Node::Text { rect: Rect::new(12.0, y + 14.0, (w - 220.0).max(120.0), 20.0), content: fit_text(&summary, (w - 220.0).max(120.0), &st(type_size::SM, Weight::Semibold, t.text_primary())), style: st(type_size::SM, Weight::Semibold, t.text_primary()) });
            Button::primary("Remove All").at(w - 190.0, y + 8.0).width(106.0).on_click(push(ToolCmd::InspectorRemoveAll)).render(ctx);
            Button::secondary("Close").at(w - 76.0, y + 8.0).width(64.0).on_click(push(ToolCmd::InspectorClose)).render(ctx);
            let ry = y + FIND_H + 8.0;
            let mut x = 12.0;
            for f in findings.iter().take(6) {
                let lbl = format!("Clear {}", f.category.label());
                let wd = (Node::measure_text(&lbl, &st(type_size::SM, Weight::Regular, t.text_primary())).w + 24.0).clamp(96.0, 210.0);
                if x + wd > w - 220.0 {
                    break;
                }
                Button::secondary(&lbl).at(x, ry).width(wd).on_click(push(ToolCmd::InspectorRemove(f.category))).render(ctx);
                x += wd + 6.0;
            }
            if !tb.inspector.message.is_empty() {
                ctx.add(Node::Text { rect: Rect::new(w - 210.0, ry + 6.0, 198.0, 20.0), content: tb.inspector.message.clone(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
            }
            ctx.add(Node::Rect { rect: Rect::new(0.0, y + MARGIN_H - 1.0, w, 1.0), fill: t.border_default(), radius: 0.0 });
            return;
        }

        if tb.mail_merge.open {
            ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, MARGIN_H), fill: t.bg_surface(), radius: 0.0 });
            let (headers, total) = self
                .tool_inputs
                .merge_source
                .borrow()
                .as_ref()
                .map_or((Vec::new(), 0), |s| (s.headers.clone(), s.record_count()));
            Button::secondary("Select Source…").at(12.0, y + 8.0).width(124.0).on_click(push(ToolCmd::MailMergeLoad)).render(ctx);
            let items: Vec<MenuItem> = if headers.is_empty() {
                vec![MenuItem::new("(Load source first)").enabled(false)]
            } else {
                headers.iter().map(|h| MenuItem::new(format!("«{h}»"))).collect()
            };
            let cmds = self.cmds.clone();
            MenuButton::new("Insert Field".to_string(), self.tool_inputs.merge_field_menu.clone(), items, move |i| cmds.lock().unwrap().push(Cmd::Tool(ToolCmd::MailMergeInsertField(i)))).at(144.0, y + 8.0).width(136.0).render(ctx);
            let pv = if tb.mail_merge.preview { Button::primary("Preview ✓") } else { Button::secondary("Preview") };
            pv.at(288.0, y + 8.0).width(96.0).on_click(push(ToolCmd::MailMergePreviewToggle)).render(ctx);
            Button::secondary("‹").at(392.0, y + 8.0).width(32.0).on_click(push(ToolCmd::MailMergeStep(false))).render(ctx);
            Button::secondary("›").at(428.0, y + 8.0).width(32.0).on_click(push(ToolCmd::MailMergeStep(true))).render(ctx);
            let rec_lbl = if total > 0 { format!("Record {} of {total}", tb.mail_merge.record_at + 1) } else { "No records".into() };
            ctx.add(Node::Text { rect: Rect::new(468.0, y + 14.0, 140.0, 20.0), content: rec_lbl, style: st(type_size::SM, Weight::Regular, t.text_primary()) });
            Button::secondary("Close").at(w - 76.0, y + 8.0).width(64.0).on_click(push(ToolCmd::MailMergeClose)).render(ctx);
            let ry = y + FIND_H + 8.0;
            Button::primary("Finish ▸ Merged Doc").at(12.0, ry).width(168.0).on_click(push(ToolCmd::MailMergeFinishDoc)).render(ctx);
            Button::secondary("Finish ▸ Per-Record PDFs…").at(188.0, ry).width(196.0).on_click(push(ToolCmd::MailMergeFinishPdfs)).render(ctx);
            let status_txt = if tb.mail_merge.message.is_empty() { tb.mail_merge.source_name.clone() } else { format!("{} — {}", tb.mail_merge.source_name, tb.mail_merge.message) };
            ctx.add(Node::Text { rect: Rect::new(396.0, ry + 6.0, (w - 412.0).max(0.0), 20.0), content: status_txt, style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
            ctx.add(Node::Rect { rect: Rect::new(0.0, y + MARGIN_H - 1.0, w, 1.0), fill: t.border_default(), radius: 0.0 });
            return;
        }

        if tb.pdf_opts.open {
            ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, FIND_H), fill: t.bg_surface(), radius: 0.0 });
            let b_btn = if tb.pdf_opts.bookmarks { Button::primary("Bookmarks ✓") } else { Button::secondary("Bookmarks") };
            b_btn.at(12.0, y + 8.0).width(116.0).on_click(push(ToolCmd::PdfOptsBookmarks)).render(ctx);
            let t_btn = if tb.pdf_opts.tagged { Button::primary("Tagged PDF ✓") } else { Button::secondary("Tagged PDF") };
            t_btn.at(134.0, y + 8.0).width(120.0).on_click(push(ToolCmd::PdfOptsTagged)).render(ctx);
            let p_btn = if tb.pdf_opts.pdfa_2b { Button::primary("PDF/A-2b ✓") } else { Button::secondary("PDF/A-2b") };
            p_btn.at(260.0, y + 8.0).width(106.0).on_click(push(ToolCmd::PdfOptsPdfa)).render(ctx);
            TextField::new(self.tool_inputs.pdf_range.clone()).placeholder("Pages (e.g. 1-3, 5)").at(374.0, y + 8.0).width(180.0).render(ctx);
            Button::primary("Export PDF…").at(562.0, y + 8.0).width(112.0).on_click(push(ToolCmd::PdfOptsExport)).render(ctx);
            Button::secondary("Close").at(w - 76.0, y + 8.0).width(64.0).on_click(push(ToolCmd::PdfOptsClose)).render(ctx);
            ctx.add(Node::Rect { rect: Rect::new(0.0, y + FIND_H - 1.0, w, 1.0), fill: t.border_default(), radius: 0.0 });
            return;
        }

        if let Some(banner) = self.notice_banner() {
            ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, FIND_H), fill: t.bg_surface(), radius: 0.0 });
            ctx.add(Node::Text { rect: Rect::new(12.0, y + 14.0, (w - 220.0).max(120.0), 20.0), content: banner.to_string(), style: st(type_size::SM, Weight::Semibold, t.text_primary()) });
            let marked = self.doc.borrow().ed.borrow().doc.props.marked_final;
            if marked {
                Button::primary("Edit Anyway").at(w - 132.0, y + 8.0).width(120.0).on_click(push(ToolCmd::MarkFinalToggle)).render(ctx);
            } else {
                Button::primary("Unlock…").at(w - 116.0, y + 8.0).width(104.0).on_click(push(ToolCmd::RestrictOpen)).render(ctx);
            }
            ctx.add(Node::Rect { rect: Rect::new(0.0, y + FIND_H - 1.0, w, 1.0), fill: t.border_default(), radius: 0.0 });
        }
    }
}

fn cycle_opt_bool(v: Option<bool>) -> Option<bool> {
    match v {
        None => Some(true),
        Some(true) => None,
        Some(false) => None,
    }
}

fn find_object_at_block(doc: &officina_text::model::TextDoc, block: usize, at: u32) -> Option<(usize, u32)> {
    let p = doc.para(block)?;
    if let Some((pos, _)) = p.text.match_indices(OBJECT_CHAR).min_by_key(|(i, _)| (*i as isize - at as isize).abs()) {
        return Some((block, pos as u32));
    }
    None
}

fn resolve_goto(e: &mut Editor, kind: GoToKind, input: &str) -> Result<Pos, &'static str> {
    let n: usize = input.parse().unwrap_or(1).max(1);
    match kind {
        GoToKind::Page => {
            let Some(pg) = e.pages.pages().get(n - 1).cloned() else {
                return Err("Page out of range.");
            };
            let off = e.layout(pg.start.block).lines.get(pg.start.line).map_or(0, |l| l.start);
            Ok(Pos::new(pg.start.block, off))
        }
        GoToKind::Section => {
            let mut starts = vec![0usize];
            for (bi, b) in e.doc.blocks.iter().enumerate() {
                if let Some(p) = b.as_para() {
                    if p.props.section.is_some() && bi + 1 < e.doc.blocks.len() {
                        starts.push(bi + 1);
                    }
                }
            }
            let &b = starts.get(n - 1).ok_or("Section not found.")?;
            Ok(Pos::new(b, 0))
        }
        GoToKind::Line => {
            let mut count = 0usize;
            for bi in 0..e.doc.blocks.len() {
                let Some(len) = e.doc.para(bi).map(|p| p.text.len() as u32) else { continue };
                let lines = e.layout(bi);
                for line in lines.lines.iter() {
                    count += 1;
                    if count == n {
                        return Ok(Pos::new(bi, line.start.min(len)));
                    }
                }
            }
            Err("Line not found.")
        }
        GoToKind::Bookmark => {
            let mut entries: Vec<_> = e.doc.bookmarks.iter().collect();
            entries.sort_by(|a, b| a.0.as_ref().cmp(b.0.as_ref()));
            let picked = if !input.is_empty() && input.parse::<usize>().is_err() {
                let lower = input.to_ascii_lowercase();
                entries.into_iter().find(|(k, _)| k.to_ascii_lowercase() == lower).map(|(_, bm)| bm)
            } else {
                entries.get(n - 1).map(|(_, bm)| *bm)
            };
            let bm = picked.ok_or("Bookmark not found.")?;
            let bi = e
                .doc
                .blocks
                .iter()
                .position(|b| b.id() == bm.block)
                .ok_or("Bookmark not found.")?;
            Ok(Pos::new(bi, bm.offset))
        }
        GoToKind::Heading => {
            let doc = &e.doc;
            let heads: Vec<usize> = doc
                .blocks
                .iter()
                .enumerate()
                .filter_map(|(i, b)| {
                    let p = b.as_para()?;
                    let lvl = doc.styles.para_format(p.style, &p.props).0.outline_level?;
                    (lvl > 0).then_some((i, &p.text))
                })
                .filter(|(_, txt)| input.parse::<usize>().is_ok() || input.is_empty() || txt.to_ascii_lowercase().contains(&input.to_ascii_lowercase()))
                .map(|(i, _)| i)
                .collect();
            let pick = if input.parse::<usize>().is_ok() { n - 1 } else { 0 };
            let &b = heads.get(pick).ok_or("Heading not found.")?;
            Ok(Pos::new(b, 0))
        }
        GoToKind::Comment => {
            let mut ranges = e.doc.comment_ranges();
            ranges.sort_by_key(|(_, s, _)| *s);
            let (_, s, _) = ranges.get(n - 1).ok_or("Comment not found.")?;
            Ok(Pos::new(s.0, s.1))
        }
        GoToKind::Footnote | GoToKind::Endnote => {
            let want = if kind == GoToKind::Footnote { NoteKind::Foot } else { NoteKind::End };
            let mut hits = Vec::new();
            for (bi, b) in e.doc.blocks.iter().enumerate() {
                let Some(p) = b.as_para() else { continue };
                for (off, a) in &p.runs {
                    if let Some(id) = e.doc.attrs.get(*a).note {
                        if e.doc.notes.get(id).is_some_and(|nt| nt.kind == want) {
                            hits.push(Pos::new(bi, *off));
                        }
                    }
                }
            }
            hits.get(n - 1).copied().ok_or("Note not found.")
        }
        GoToKind::Table => {
            let mut hits = Vec::new();
            let mut last_table = None;
            for bi in 0..e.doc.blocks.len() {
                let cur = e.doc.cell(bi).map(|c| c.table);
                if let Some(tid) = cur {
                    if last_table != Some(tid) {
                        hits.push(Pos::new(bi, 0));
                    }
                }
                last_table = cur;
            }
            hits.get(n - 1).copied().ok_or("Table not found.")
        }
    }
}

/// Renders left/right split pages when Side-by-Side Compare is enabled.
pub(crate) fn render_side_by_side(write: &Write, ctx: &mut Ctx, baseline: Rc<RefCell<Editor>>, base_label: &str, active: Rc<RefCell<Editor>>, rect: Rect) {
    let t = ctx.theme;
    let gap = 8.0;
    let half = ((rect.w() - gap) / 2.0).max(160.0);
    let left_rect = Rect::new(rect.x(), rect.y(), half, rect.h());
    let right_rect = Rect::new(rect.x() + half + gap, rect.y(), half, rect.h());
    RichTextView::new(baseline, write.scroll.clone(), write.rev.clone(), left_rect)
        .zoom(write.zoom.get())
        .emit(ctx);
    ctx.add(Node::Rect { rect: Rect::new(rect.x() + half, rect.y(), gap, rect.h()), fill: t.border_default(), radius: 0.0 });
    ctx.add(Node::Text {
        rect: Rect::new(left_rect.x() + 8.0, left_rect.y() + 4.0, half - 16.0, 18.0),
        content: format!("Baseline: {base_label}"),
        style: st(type_size::XS, Weight::Semibold, t.text_secondary()),
    });
    RichTextView::new(active, write.scroll.clone(), write.rev.clone(), right_rect)
        .zoom(write.zoom.get())
        .emit(ctx);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::app::Ui;
    use crate::files::{encode, format_of, load_merge_source, Format};
    use officina_core::history::Op;
    use officina_text::model::{
        Bookmark, CharAttrs, HeaderFooter, ImageData, Note, ObjectRef, Para, ParaProps, Revision,
        TextDoc,
    };
    use officina_text::ops::Fragment;
    use pergola::interaction::Interactions;
    use pergola::node::NodeTree;
    use pergola::theme::Semantic;
    use pergola::view::Ctx;
    use pergola::widgets::ScrollState;
    use pergola_richtext::editor::Toggle;

    fn mk_write(d: TextDoc, name: &str) -> Write {
        Write::new(
            Doc::from_text_doc(d, name),
            Mutable::new(ScrollState::default()),
            Mutable::new(Ui::default()),
            Mutable::new(0),
            (1200.0, 800.0),
        )
    }

    fn run_cmd(w: &Write, c: Cmd) -> Vec<Cmd> {
        w.cmds.lock().unwrap().push(c);
        w.take_cmds()
    }

    fn render_texts(w: &Write) -> Vec<String> {
        let (mut tree, mut inter) = (NodeTree::new(), Interactions::new());
        let mut ctx = Ctx::new(&mut tree, &mut inter, Semantic::LIGHT);
        w.render(&mut ctx);
        tree.iter()
            .filter_map(|(_, n)| match n {
                Node::Text { content, .. } => Some(content.to_string()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn review_notes_margins_para_format_author_filter_and_views() {
        let mut d = TextDoc::new();
        d.blocks.update(0, |b| b.as_para_mut().unwrap().text = "Base body".into());
        let (r_alice, ops1) = d.add_revision_ops(Revision {
            author: "Alice".into(),
            date: "2026-12-01".into(),
            set: 0,
            name: "".into(),
        });
        for o in ops1 {
            o.apply(&mut d);
        }
        let (r_bob, ops2) = d.add_revision_ops(Revision {
            author: "Bob".into(),
            date: "2026-12-01".into(),
            set: 0,
            name: "".into(),
        });
        for o in ops2 {
            o.apply(&mut d);
        }
        let ins_alice = d.attrs.intern(CharAttrs { rev: Some(r_alice), ..Default::default() });
        TextOp::Splice {
            block: 0,
            at: 9,
            del: 0,
            ins: Fragment { text: " plus".into(), runs: vec![(0, ins_alice)] },
        }
        .apply(&mut d);

        // Paragraph formatting tracked change as Bob.
        let mut props = ParaProps::default();
        props.space_after = Some(240);
        for o in d.tracked_para_ops(0, 0, props, r_bob) {
            o.apply(&mut d);
        }

        // Footnote tracked insertion as Bob.
        let ins_bob = d.attrs.intern(CharAttrs { rev: Some(r_bob), ..Default::default() });
        let nid = d.new_id();
        d.notes.add(Note {
            kind: NoteKind::Foot,
            paras: vec![Para {
                id: nid,
                style: 0,
                props: Default::default(),
                text: "Note change".into(),
                runs: vec![(0, ins_bob)],
            }],
        });

        // Header tracked insertion as Alice.
        d.header = Some(HeaderFooter {
            text: "".into(),
            align: Default::default(),
            paras: vec![Para {
                id: d.new_id(),
                style: 0,
                props: Default::default(),
                text: "Header rev".into(),
                runs: vec![(0, ins_alice)],
            }],
        });

        let w = mk_write(d, "review.owrite");
        assert!(run_cmd(&w, Cmd::ReviewOpen).is_empty());
        assert_eq!(w.doc.borrow().ed.borrow().doc.scoped_edits().len(), 4);

        // Filter to Alice only (body insert + header insert = 2 edits).
        assert!(run_cmd(&w, Cmd::Tool(ToolCmd::ReviewAuthor(1))).is_empty());
        let txt = render_texts(&w);
        assert!(txt.iter().any(|s| s.contains("1 of 2") && s.contains("Alice")));

        // View switcher: Original vs NoMarkup vs All.
        run_cmd(&w, Cmd::Tool(ToolCmd::ReviewView(ReviewView::Original)));
        assert_eq!(w.preview_editor().unwrap().borrow().doc.para(0).unwrap().text, "Base body");
        assert!(w.is_body_locked(), "Original view is read-only");

        run_cmd(&w, Cmd::Tool(ToolCmd::ReviewView(ReviewView::NoMarkup)));
        assert_eq!(w.preview_editor().unwrap().borrow().doc.para(0).unwrap().text, "Base body plus");

        run_cmd(&w, Cmd::Tool(ToolCmd::ReviewView(ReviewView::All)));
        assert!(!w.is_body_locked());

        // Accept Alice's changes via author filter; Bob's remain!
        run_cmd(&w, Cmd::ReviewAcceptAll);
        assert_eq!(w.doc.borrow().ed.borrow().doc.scoped_edits().len(), 2);
        // Reject Bob's remaining changes (para format + note).
        run_cmd(&w, Cmd::Tool(ToolCmd::ReviewAuthor(0)));
        run_cmd(&w, Cmd::ReviewRejectAll);
        assert!(w.doc.borrow().ed.borrow().doc.scoped_edits().is_empty());
        assert_eq!(w.doc.borrow().ed.borrow().doc.para(0).unwrap().text, "Base body plus");
    }

    #[test]
    fn side_by_side_compare_and_three_way_merge() {
        let mut base = TextDoc::new();
        base.blocks.update(0, |b| b.as_para_mut().unwrap().text = "Alpha paragraph stays untouched here.".into());
        base.push_para("Second paragraph stays the same too.", 0, vec![]);

        let mut ours = base.clone();
        ours.blocks.update(0, |b| b.as_para_mut().unwrap().text = "Alpha paragraph edited by mine here.".into());
        let mut theirs = base.clone();
        theirs.blocks.update(1, |b| b.as_para_mut().unwrap().text = "Second paragraph edited by theirs too.".into());

        let w = mk_write(ours, "ours.owrite");
        let base_doc = Doc::from_text_doc(base.clone(), "base.owrite");
        let theirs_doc = Doc::from_text_doc(theirs, "theirs.owrite");

        w.compare_with(&base_doc, "base.owrite");
        run_cmd(&w, Cmd::Tool(ToolCmd::CompareSplitToggle));
        assert!(w.tools.get_cloned().compare_split);
        let texts = render_texts(&w);
        assert!(texts.iter().any(|t| t.contains("Baseline: base.owrite")));

        // Reset to clean `ours` for three-way merge test.
        let mut clean_ours = base;
        clean_ours.blocks.update(0, |b| b.as_para_mut().unwrap().text = "Alpha paragraph edited by mine here.".into());
        let w2 = mk_write(clean_ours, "ours.owrite");
        w2.merge_three_way(&base_doc, &theirs_doc, "base.owrite", "theirs.owrite");
        let status = w2.doc.borrow().status.clone();
        assert!(status.contains("Three-way merged"), "status={status}");
        assert!(!w2.doc.borrow().ed.borrow().doc.scoped_edits().is_empty());
    }

    #[test]
    fn mail_merge_csv_preview_finish_doc_and_per_record_pdfs() {
        let mut d = TextDoc::new();
        d.blocks.update(0, |b| b.as_para_mut().unwrap().text = "Hello ".into());
        let w = mk_write(d, "letter.owrite");
        let src = load_merge_source("recipients.csv", b"Name,City\nAlice,London\nBob,Paris\n").unwrap();
        w.load_merge_source(src.clone(), "recipients.csv");
        w.doc.borrow().ed.borrow_mut().set_caret(Pos::new(0, 6), false);
        run_cmd(&w, Cmd::Tool(ToolCmd::MailMergeInsertField(0)));
        assert_eq!(
            w.doc.borrow().ed.borrow().doc.merge_fields_present(),
            vec!["Name".to_string()]
        );
        assert_eq!(
            w.doc.borrow().ed.borrow().doc.merge_field_text("Name"),
            "«Name»"
        );

        run_cmd(&w, Cmd::Tool(ToolCmd::MailMergePreviewToggle));
        assert!(w.tools.get_cloned().mail_merge.preview);
        assert_eq!(
            w.doc.borrow().ed.borrow().doc.merge_field_text("Name"),
            "Alice"
        );
        run_cmd(&w, Cmd::Tool(ToolCmd::MailMergeStep(true)));
        assert_eq!(
            w.doc.borrow().ed.borrow().doc.merge_field_text("Name"),
            "Bob"
        );

        run_cmd(&w, Cmd::Tool(ToolCmd::MailMergeFinishDoc));
        let merged_txt = w.doc.borrow().ed.borrow().doc.plain_text();
        assert!(merged_txt.contains("Hello Alice") && merged_txt.contains("Hello Bob"), "{merged_txt}");

        // Also verify per-record PDF export succeeds for each row.
        let fonts = officina_text::layout::PinnedFonts::new().unwrap();
        for i in 0..src.record_count() {
            let map = src.record_map(i).unwrap();
            let rec = officina_text::mail_merge::apply_record(&w.doc.borrow().ed.borrow().doc, &map);
            let (pdf, stats) = officina_pdf::export_with(
                &rec,
                &fonts,
                &fonts,
                &officina_pdf::ExportOptions::default(),
                Vec::new(),
                &mut |_, _| {},
            )
            .unwrap();
            assert!(pdf.starts_with(b"%PDF") && stats.pages >= 1);
        }
    }

    #[test]
    fn document_properties_restrict_editing_and_mark_as_final() {
        let mut d = TextDoc::new();
        d.blocks.update(0, |b| b.as_para_mut().unwrap().text = "Hello world".into());
        let w = mk_write(d, "props.owrite");

        // Document Properties edit + Undo.
        run_cmd(&w, Cmd::Tool(ToolCmd::PropsOpen));
        w.tool_inputs.prop_title.set(TextEdit::new("Annual Report"));
        w.tool_inputs.prop_author.set(TextEdit::new("Alice"));
        w.tool_inputs.prop_keywords.set(TextEdit::new("finance"));
        run_cmd(&w, Cmd::Tool(ToolCmd::PropsApply));
        assert_eq!(w.doc.borrow().ed.borrow().doc.props.title, "Annual Report");
        run_cmd(&w, Cmd::Undo);
        assert_eq!(w.doc.borrow().ed.borrow().doc.props.title, "");
        run_cmd(&w, Cmd::Tool(ToolCmd::PropsClose));

        // Mark as Final blocks edits + Toggle(Bold), then Edit Anyway resumes.
        run_cmd(&w, Cmd::Tool(ToolCmd::MarkFinalToggle));
        assert!(w.is_body_locked());
        assert!(!w.allow_edit_key(0x04, 0)); // 'a' blocked
        assert!(w.allow_edit_key(0x50, 0)); // Left arrow allowed
        run_cmd(&w, Cmd::Toggle(Toggle::Bold));
        assert!(!w.doc.borrow().ed.borrow().format_at_caret().bold);
        run_cmd(&w, Cmd::Tool(ToolCmd::MarkFinalToggle));
        assert!(!w.is_body_locked());

        // Restrict Editing: ReadOnly with password.
        run_cmd(&w, Cmd::Tool(ToolCmd::RestrictOpen));
        run_cmd(&w, Cmd::Tool(ToolCmd::RestrictMode(RestrictionMode::ReadOnly)));
        w.tool_inputs.restrict_pw.set(TextEdit::new("pw123"));
        run_cmd(&w, Cmd::Tool(ToolCmd::RestrictApply));
        assert!(w.is_body_locked());
        w.tool_inputs.restrict_pw.set(TextEdit::new("wrong"));
        run_cmd(&w, Cmd::Tool(ToolCmd::RestrictUnlock));
        assert!(w.is_body_locked());
        w.tool_inputs.restrict_pw.set(TextEdit::new("pw123"));
        run_cmd(&w, Cmd::Tool(ToolCmd::RestrictUnlock));
        assert!(!w.is_body_locked());

        // Restrict Editing: CommentsOnly allows adding comments while blocking body format.
        w.tools.set(ToolBars::default());
        run_cmd(&w, Cmd::Tool(ToolCmd::RestrictOpen));
        run_cmd(&w, Cmd::Tool(ToolCmd::RestrictMode(RestrictionMode::CommentsOnly)));
        run_cmd(&w, Cmd::Tool(ToolCmd::RestrictApply));
        assert!(w.is_body_locked());
        w.doc.borrow().ed.borrow_mut().set_caret(Pos::new(0, 0), false);
        w.doc.borrow().ed.borrow_mut().set_caret(Pos::new(0, 5), true);
        run_cmd(&w, Cmd::Toggle(Toggle::Bold));
        assert!(!w.doc.borrow().ed.borrow().format_at_caret().bold);
        run_cmd(&w, Cmd::CommentAdd);
        assert!(w.comment.get_cloned().open);
    }

    #[test]
    fn accessibility_checker_and_document_inspector() {
        let mut d = TextDoc::new();
        let png = vec![0x89, b'P', b'N', b'G', 13, 10, 26, 10];
        let img = d.images.add(ImageData { bytes: Arc::from(png), width: 10, height: 10 });
        let pic = d.attrs.intern(CharAttrs {
            object: Some(ObjectRef { image: img, width: 720, height: 720, float: None, shape: false }),
            ..Default::default()
        });
        d.blocks.update(0, |b| {
            let p = b.as_para_mut().unwrap();
            p.text = OBJECT_CHAR.to_string();
            p.runs = vec![(0, pic)];
        });
        d.props.author = "Secret Author".into();

        let w = mk_write(d, "inspect.owrite");
        run_cmd(&w, Cmd::Tool(ToolCmd::AccessibilityOpen));
        // Issue 0 = MissingDocTitle, Issue 1 = MissingAltText on block 0.
        run_cmd(&w, Cmd::Tool(ToolCmd::AccessibilityStep(true)));
        w.tool_inputs.alt_text.set(TextEdit::new("Company logo"));
        run_cmd(&w, Cmd::Tool(ToolCmd::AccessibilitySetAlt));
        let issues_after = audit(&w.doc.borrow().ed.borrow().doc);
        assert!(!issues_after.iter().any(|i| i.object_target.is_some()));

        // Document Inspector removes properties as 1 undoable step.
        run_cmd(&w, Cmd::Tool(ToolCmd::InspectorOpen));
        run_cmd(&w, Cmd::Tool(ToolCmd::InspectorRemoveAll));
        assert!(w.doc.borrow().ed.borrow().doc.props.author.is_empty());
        run_cmd(&w, Cmd::Undo);
        assert_eq!(w.doc.borrow().ed.borrow().doc.props.author, "Secret Author");
    }

    #[test]
    fn autocorrect_persistent_word_count_goto_zoom_find_wildcards_and_formats() {
        let mut d = TextDoc::new();
        d.blocks.update(0, |b| b.as_para_mut().unwrap().text = "teh ".into());
        let h1 = d.styles.by_name("Heading 1").unwrap();
        d.push_para("Chapter Two", h1, vec![]);
        let bold = d.attrs.intern(CharAttrs { bold: Some(true), ..Default::default() });
        d.push_para("one cat and two c9t", 0, vec![(0, 0), (16, bold)]);
        let b1 = d.blocks.get(1).unwrap().id();
        d.bookmarks.insert("sec2".into(), Bookmark { block: b1, offset: 0 });

        let tmp = std::env::temp_dir().join(format!("atrium-write-ac-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&tmp);

        let w = mk_write(d, "tools.owrite");
        w.keep_autocorrect(tmp.clone());
        run_cmd(&w, Cmd::Tool(ToolCmd::AutoCorrectOpen));
        w.tool_inputs.ac_from.set(TextEdit::new("omw"));
        w.tool_inputs.ac_to.set(TextEdit::new("on my way"));
        run_cmd(&w, Cmd::Tool(ToolCmd::AutoCorrectAdd));
        let reloaded = crate::autocorrect::AutoCorrectTable::load(&tmp);
        assert!(reloaded.entries.iter().any(|(k, v)| k == "omw" && v == "on my way"));
        let _ = std::fs::remove_file(&tmp);

        // Apply AutoCorrect at caret right after "teh " then single Undo reverts AutoCorrect.
        w.doc.borrow().ed.borrow_mut().set_caret(Pos::new(0, 4), false);
        w.after_text_delim(' ');
        assert_eq!(w.doc.borrow().ed.borrow().doc.para(0).unwrap().text, "the ");
        run_cmd(&w, Cmd::Undo);
        assert_eq!(w.doc.borrow().ed.borrow().doc.para(0).unwrap().text, "teh ");

        // Go To bookmark & Heading.
        run_cmd(&w, Cmd::Tool(ToolCmd::GoToOpen));
        run_cmd(&w, Cmd::Tool(ToolCmd::GoToKind(3))); // Bookmark
        w.tool_inputs.goto_input.set(TextEdit::new("sec2"));
        run_cmd(&w, Cmd::Tool(ToolCmd::GoToJump));
        assert_eq!(w.doc.borrow().ed.borrow().caret.block, 1);

        // Word Count bar + Zoom render check.
        run_cmd(&w, Cmd::Tool(ToolCmd::WordCountOpen));
        run_cmd(&w, Cmd::Tool(ToolCmd::ZoomIn));
        let txt = render_texts(&w);
        assert!(txt.iter().any(|s| s.contains("Words ") && s.contains("Paragraphs ")));
        assert!(txt.iter().any(|s| s == "110%"));

        // Find with Wildcards + Bold format filter: matches only "c9t" (bold), skipping plain "cat".
        run_cmd(&w, Cmd::FindOpen);
        w.doc.borrow().ed.borrow_mut().set_caret(Pos::new(0, 0), false);
        w.find_text.set(TextEdit::new("c?t"));
        run_cmd(&w, Cmd::Tool(ToolCmd::FindWildcardToggle));
        run_cmd(&w, Cmd::Tool(ToolCmd::FindFormatBold));
        run_cmd(&w, Cmd::FindNext);
        {
            let doc_ref = w.doc.borrow();
            let e = doc_ref.ed.borrow();
            assert_eq!(e.selected_text(), "c9t");
        }

        // .dotx template & .rtf encoding + PDF options state.
        let dotx_bytes = encode(&w.doc.borrow(), Format::Dotx);
        assert_eq!(format_of("memo.dotx"), Format::Dotx);
        assert!(dotx_bytes.starts_with(b"PK\x03\x04"));
        let rtf_bytes = encode(&w.doc.borrow(), Format::Rtf);
        assert_eq!(format_of("memo.rtf"), Format::Rtf);
        assert!(rtf_bytes.starts_with(b"{\\rtf1"));

        run_cmd(&w, Cmd::Tool(ToolCmd::PdfOptsOpen));
        run_cmd(&w, Cmd::Tool(ToolCmd::PdfOptsPdfa));
        w.tool_inputs.pdf_range.set(TextEdit::new("1-2"));
        let (bk, tg, pdfa, rng) = w.pdf_export_options();
        assert!((bk, tg, pdfa, rng.as_str()) == (true, true, true, "1-2"));
    }
}

