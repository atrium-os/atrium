//! Text Editor's window (text-editor.md §4): the documents as tabs, the
//! text in a [`CodeGrid`], a find and replace bar, and the status bar. The
//! binary opens the window, the picker and the document channel; what to
//! do with them comes back from [`Run::action`] as an [`Effect`], so all of
//! this runs headless in the tests.

use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use atrium_chrome::{
    truncate_to_width, AppMark, CapsuleTab, CommandPalette, CommandPaletteState, HeaderBar,
    PaletteEntry, QuickAccessBar, QuickAction, StatusBar, HEADER_BAR_H, STATUS_BAR_H,
};
use pergola::code::{CodeBuffer, Selection};
use pergola::event::{Event, Key, Modifiers};
use pergola::geom::Rect;
use pergola::node::Node;
use pergola::reactive::Mutable;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, space, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::code_grid::CodeView;
use pergola::widgets::{phosphor, Button, CodeGrid, TextField};
use pergola::TextStyle;

use crate::{bounded, is_markdown, Docs, Ending, Loaded, OpenError};

/// The most matches Replace All changes at once.
pub const MAX_REPLACE: usize = 100_000;
/// The slot the system picker draws in, over the whole window.
pub const PICK_SLOT: pergola::slot::SlotKey = 0x4544_5450;
const FIND_H: f32 = 40.0;
const ASK_H: f32 = 40.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    New,
    Open,
    Save,
    SaveAs,
    Close,
    Show(usize),
    Step(bool),
    Find,
    FindNext,
    FindPrev,
    Replace,
    ReplaceAll,
    MatchCase,
    LineNumbers,
    Bigger,
    Smaller,
    Undo,
    Redo,
    /// The answer to "unsaved changes": save first, drop them, or don't.
    AskSave,
    AskDiscard,
    AskCancel,
    /// Write over a file that changed elsewhere since it was opened.
    AskOverwrite,
    /// frescod asked the window to close.
    CloseWindow,
    Escape,
}

/// What the binary does for an action: the picker, a write, quitting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// The picker, for a file to open.
    PickOpen,
    /// Write the document over its file (it has one that may be written).
    Save { id: u64 },
    /// Save, though the file changed elsewhere since it was opened.
    SaveAnyway { id: u64 },
    /// The picker, for a new file named `name` to save the document in.
    SaveAs { id: u64, name: String },
    Quit,
}

/// What is waiting on the person's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    /// Closing this document, which has changes.
    CloseDoc(u64),
    /// Closing the window, with this many documents changed.
    CloseWindow(usize),
    /// Saving over a file someone else changed since it was opened here.
    Overwrite(u64),
}

/// What the window draws besides the text itself.
#[derive(Clone, Default)]
pub struct Shown {
    pub tabs: Vec<(String, bool)>,
    pub current: usize,
    pub buffer: Option<Mutable<CodeBuffer>>,
    pub view: Option<Mutable<CodeView>>,
    /// The current document's id: the grid is keyed by it, so a document
    /// that appears (opened, or a tab switched to) takes the keys.
    pub id: u64,
    pub ending: Ending,
    pub mixed: bool,
    pub markdown: bool,
    /// The last thing that happened ("Saved notes.txt", "Couldn't open…").
    pub note: String,
    pub ask: Option<Ask>,
}

#[derive(Clone)]
pub struct EditView {
    pub shown: Mutable<Shown>,
    pub size: Mutable<(f32, f32)>,
    pub tab: Mutable<usize>,
    pub find_open: Mutable<bool>,
    pub find: Mutable<TextEdit>,
    pub with: Mutable<TextEdit>,
    pub case: Mutable<bool>,
    pub gutter: Mutable<bool>,
    pub text_size: Mutable<f32>,
    /// The picker is up (Open or Save As).
    pub picking: Mutable<bool>,
    pub palette: CommandPaletteState,
    pub palette_entries: Rc<Vec<PaletteEntry<Action>>>,
    pub actions: Arc<Mutex<Vec<Action>>>,
    pub dirty: Arc<AtomicBool>,
    /// Words and characters of (document id, buffer version), so the
    /// status bar counts a document once per change, not once per frame.
    counted: Rc<std::cell::Cell<(u64, u64, usize, usize)>>,
}

/// Words and characters of a buffer, chunk by chunk, with nothing copied.
fn rope_counts(b: &CodeBuffer) -> (usize, usize) {
    let t = b.text();
    let (mut words, mut in_word) = (0, false);
    for chunk in t.chunks() {
        for c in chunk.chars() {
            let space = c.is_whitespace();
            if !space && !in_word {
                words += 1;
            }
            in_word = !space;
        }
    }
    (words, t.len_chars())
}

fn palette_entries() -> Vec<PaletteEntry<Action>> {
    vec![
        PaletteEntry::new("New Document", Action::New).category("File").shortcut("Ctrl+N"),
        PaletteEntry::new("Open…", Action::Open).category("File").shortcut("Ctrl+O"),
        PaletteEntry::new("Save", Action::Save).category("File").shortcut("Ctrl+S"),
        PaletteEntry::new("Save As…", Action::SaveAs).category("File").shortcut("Ctrl+Shift+S"),
        PaletteEntry::new("Close Document", Action::Close).category("File").shortcut("Ctrl+W"),
        PaletteEntry::new("Next Document", Action::Step(true)).category("Go").shortcut("Ctrl+Tab"),
        PaletteEntry::new("Previous Document", Action::Step(false)).category("Go").shortcut("Ctrl+Shift+Tab"),
        PaletteEntry::new("Find", Action::Find).category("Edit").shortcut("Ctrl+F"),
        PaletteEntry::new("Find Next", Action::FindNext).category("Edit").shortcut("Ctrl+G"),
        PaletteEntry::new("Find Previous", Action::FindPrev).category("Edit").shortcut("Ctrl+Shift+G"),
        PaletteEntry::new("Replace All", Action::ReplaceAll).category("Edit"),
        PaletteEntry::new("Match Case", Action::MatchCase).category("Edit"),
        PaletteEntry::new("Undo", Action::Undo).category("Edit").shortcut("Ctrl+Z"),
        PaletteEntry::new("Redo", Action::Redo).category("Edit").shortcut("Ctrl+Shift+Z"),
        PaletteEntry::new("Line Numbers", Action::LineNumbers).category("View"),
        PaletteEntry::new("Larger Text", Action::Bigger).category("View").shortcut("Ctrl+="),
        PaletteEntry::new("Smaller Text", Action::Smaller).category("View").shortcut("Ctrl+-"),
    ]
}

/// The app's own keys (the buffer takes the rest).
pub fn key_action(key: Key, m: Modifiers, chars: &str) -> Option<Action> {
    let primary = m.ctrl || m.meta;
    match key {
        Key::Escape => Some(Action::Escape),
        Key::Tab if primary => Some(Action::Step(!m.shift)),
        Key::F(3) => Some(if m.shift { Action::FindPrev } else { Action::FindNext }),
        Key::Char if primary && !m.alt => match chars.to_ascii_lowercase().as_str() {
            "n" => Some(Action::New),
            "o" => Some(Action::Open),
            "s" if m.shift => Some(Action::SaveAs),
            "s" => Some(Action::Save),
            "w" => Some(Action::Close),
            "f" => Some(Action::Find),
            "h" => Some(Action::Find),
            "g" if m.shift => Some(Action::FindPrev),
            "g" => Some(Action::FindNext),
            "=" | "+" => Some(Action::Bigger),
            "-" | "_" => Some(Action::Smaller),
            _ => None,
        },
        _ => None,
    }
}

impl EditView {
    pub fn new(size: (f32, f32), dirty: Arc<AtomicBool>) -> EditView {
        EditView {
            shown: Mutable::with_dirty(Shown::default(), dirty.clone()),
            size: Mutable::with_dirty(size, dirty.clone()),
            tab: Mutable::with_dirty(0, dirty.clone()),
            find_open: Mutable::with_dirty(false, dirty.clone()),
            find: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            with: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            case: Mutable::with_dirty(false, dirty.clone()),
            gutter: Mutable::with_dirty(true, dirty.clone()),
            text_size: Mutable::with_dirty(type_size::MD, dirty.clone()),
            picking: Mutable::with_dirty(false, dirty.clone()),
            palette: CommandPaletteState::with_dirty(dirty.clone()),
            palette_entries: Rc::new(palette_entries()),
            actions: Arc::new(Mutex::new(Vec::new())),
            dirty,
            counted: Rc::new(std::cell::Cell::new((0, u64::MAX, 0, 0))),
        }
    }

    pub fn sender(&self) -> Arc<dyn Fn(Action) + Send + Sync> {
        let q = self.actions.clone();
        let d = self.dirty.clone();
        Arc::new(move |a| {
            if let Ok(mut q) = q.lock() {
                q.push(a);
            }
            d.store(true, Ordering::Release);
        })
    }

    pub fn take_actions(&self) -> Vec<Action> {
        self.actions.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default()
    }

    /// Keys before the window's own dispatch: the palette, then the app's
    /// shortcuts; everything else goes on to the focused editor or field.
    pub fn key(&self, ev: &Event) -> bool {
        if atrium_chrome::palette_trigger_hit(ev) {
            self.palette.toggle();
            return true;
        }
        if self.palette.is_open() {
            if let Some(chosen) = self.palette.handle_key(ev, &self.palette_entries) {
                if let Some(a) = chosen {
                    (self.sender())(a);
                }
                return true;
            }
            return false;
        }
        let Event::Key { kind, key, modifiers, chars } = ev else { return false };
        if !kind.pressed() {
            return false;
        }
        match key_action(*key, *modifiers, chars) {
            Some(a) => {
                (self.sender())(a);
                true
            }
            None => false,
        }
    }

}

fn words(ctx: &mut Ctx, key: u64, s: &str, size: f32, weight: Weight, x: f32, mid_y: f32, max_w: f32, secondary: bool) -> f32 {
    let color = if secondary { ctx.theme.text_secondary() } else { ctx.theme.text_primary() };
    let style = TextStyle { family: font::SANS.into(), size, weight, color };
    let s = truncate_to_width(s, &style, max_w.max(0.0));
    let m = Node::measure_text(&s, &style);
    ctx.key(key);
    ctx.add(Node::Text { rect: Rect::new(x, mid_y - m.h / 2.0, m.w.min(max_w.max(0.0)), m.h), content: s, style });
    m.w
}

impl View for EditView {
    fn render(&self, ctx: &mut Ctx) {
        let (w, h) = self.size.get();
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let s = self.shown.get_cloned();
        let send = self.sender();
        ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: ctx.theme.bg_window(), radius: 0.0 });
        let mut y = HEADER_BAR_H;

        // A question in a band under the header: unsaved changes.
        if let Some(ask) = s.ask {
            ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, ASK_H), fill: ctx.theme.bg_surface(), radius: 0.0 });
            let this = s.tabs.get(s.current).map(|t| t.0.as_str()).unwrap_or("This document");
            let (q, save) = match ask {
                Ask::CloseDoc(_) => (format!("{this} has changes that aren't saved."), true),
                Ask::CloseWindow(1) => ("A document has changes that aren't saved.".to_string(), false),
                Ask::CloseWindow(n) => (format!("{n} documents have changes that aren't saved."), false),
                Ask::Overwrite(_) => (format!("{this} was changed elsewhere since it was opened here."), false),
            };
            let (drop_label, drop_action) = match ask {
                Ask::Overwrite(_) => ("Save Anyway", Action::AskOverwrite),
                _ if save => ("Don't Save", Action::AskDiscard),
                _ => ("Close Anyway", Action::AskDiscard),
            };
            let bw = 110.0;
            let buttons = if save { 3.0 } else { 2.0 };
            words(ctx, 8001, &q, type_size::SM, Weight::Regular, space::LG, y + ASK_H / 2.0, w - space::LG * 2.0 - buttons * (bw + space::XS), false);
            let mut x = w - space::LG - bw;
            let sc = send.clone();
            Button::ghost("Cancel").at(x, y + 8.0).width(bw).height(24.0).on_click(move || sc(Action::AskCancel)).render(ctx);
            x -= bw + space::XS;
            let sd = send.clone();
            Button::destructive(drop_label).at(x, y + 8.0).width(bw).height(24.0).on_click(move || sd(drop_action.clone())).render(ctx);
            if save {
                x -= bw + space::XS;
                let ss = send.clone();
                Button::secondary("Save").at(x, y + 8.0).width(bw).height(24.0).on_click(move || ss(Action::AskSave)).render(ctx);
            }
            y += ASK_H;
        }

        // Find and replace.
        if self.find_open.get() {
            ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, FIND_H), fill: ctx.theme.bg_surface(), radius: 0.0 });
            let fw = ((w - 5.0 * 96.0 - 6.0 * space::SM) / 2.0).max(80.0);
            let fy = y + 6.0;
            let sf = send.clone();
            TextField::new(self.find.clone()).key(8101).placeholder("Find").at(space::SM, fy).width(fw).autofocus(true)
                .on_submit(move |_| sf(Action::FindNext)).render(ctx);
            let sw = send.clone();
            TextField::new(self.with.clone()).key(8102).placeholder("Replace with").at(space::SM * 2.0 + fw, fy).width(fw)
                .on_submit(move |_| sw(Action::Replace)).render(ctx);
            let mut x = space::SM * 3.0 + fw * 2.0;
            let case = self.case.get();
            for (label, a, tip) in [
                ("Previous", Action::FindPrev, "Find Previous  Ctrl+Shift+G"),
                ("Next", Action::FindNext, "Find Next  Ctrl+G"),
                ("Replace", Action::Replace, "Replace this match"),
                ("All", Action::ReplaceAll, "Replace every match"),
                ("Aa", Action::MatchCase, "Match Case"),
            ] {
                let sa = send.clone();
                let active = a == Action::MatchCase && case;
                Button::ghost(label).at(x, fy).width(96.0).height(28.0).active(active).tooltip(tip).on_click(move || sa(a.clone())).render(ctx);
                x += 96.0 + space::SM;
            }
            y += FIND_H;
        }

        // The text.
        let er = Rect::new(0.0, y, w, (h - y - STATUS_BAR_H).max(1.0));
        match (&s.buffer, &s.view) {
            (Some(b), Some(v)) => {
                let so = send.clone();
                ctx.key(0x4544_4F43_0000_0000 | s.id);
                CodeGrid::new(b.clone(), v.clone())
                    .rect(er)
                    .size(self.text_size.get())
                    .gutter(self.gutter.get())
                    .autofocus(!self.find_open.get())
                    .on_other_key(Rc::new(move |key, m, chars| {
                        if let Some(a) = key_action(key, m, chars) {
                            so(a);
                        }
                    }))
                    .render(ctx);
            }
            _ => {
                ctx.add(Node::Rect { rect: er, fill: ctx.theme.bg_canvas(), radius: 0.0 });
                words(ctx, 8201, "Open a text file from Files, or start a new document (Ctrl+N).", type_size::MD, Weight::Regular, er.x() + space::LG, er.y() + er.h() / 2.0, er.w() - 2.0 * space::LG, true);
            }
        }

        // Header: the documents, and the file actions.
        let (sn, so, ss) = (send.clone(), send.clone(), send.clone());
        let current_dirty = s.tabs.get(s.current).is_some_and(|t| t.1);
        let qa = QuickAccessBar::new()
            .action(QuickAction::new("New", phosphor::FILE_PLUS, "New Document  Ctrl+N", move || sn(Action::New)))
            .open(move || so(Action::Open))
            .save(current_dirty, move || ss(Action::Save));
        let tabs: Vec<CapsuleTab> = s.tabs.iter().map(|(n, d)| CapsuleTab::new(if *d { format!("{n} •") } else { n.clone() }).tooltip(n.clone())).collect();
        let st = send.clone();
        let pal = self.palette.clone();
        let mut header = HeaderBar::new(w).app_mark(AppMark::new(phosphor::NOTE_PENCIL, "Text Editor")).quick_access(qa).on_command_palette(move || pal.open());
        if tabs.is_empty() {
            header = header.title("Text Editor", false);
        } else {
            header = header.capsule_tabs(self.tab.clone(), tabs).on_tab_change(move |i| st(Action::Show(i)));
        }
        header.render(ctx);

        // Status: where the caret is, the counts, how the file is written.
        let status = match &s.buffer {
            Some(b) => {
                let counted = self.counted.clone();
                let (line, col, words, chars) = b.read(|b| {
                    let (line, col) = b.line_col(b.primary().head);
                    let (id, version, mut words, mut chars) = counted.get();
                    if (id, version) != (s.id, b.version()) {
                        (words, chars) = rope_counts(b);
                        counted.set((s.id, b.version(), words, chars));
                    }
                    (line, col, words, chars)
                });
                let kind = if s.markdown { "Markdown" } else { "Plain text" };
                let ends = if s.mixed { format!("Mixed line ends, saved as {}", s.ending.name()) } else { s.ending.name().to_string() };
                format!("Ln {}, Col {}  ·  {words} words, {chars} characters  ·  {kind}  ·  UTF-8  ·  {ends}", line + 1, col + 1)
            }
            None => String::new(),
        };
        let note = s.note.clone();
        StatusBar::new(Rect::new(0.0, (h - STATUS_BAR_H).max(HEADER_BAR_H), w, STATUS_BAR_H))
            .status_text(status)
            .right_text(note)
            .render(ctx);

        let s_pal = send;
        CommandPalette::new(self.palette.clone(), &self.palette_entries, w, h, move |a| s_pal(a))
            .placeholder("Search Text Editor commands…")
            .render(ctx);
        if self.picking.get() {
            let id = ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: pergola::Color::TRANSPARENT, radius: 0.0 });
            ctx.slot(id, PICK_SLOT);
        }
    }
}

/// The window's side of the work: the documents and what they ask for.
pub struct Run<F> {
    pub view: EditView,
    pub docs: Docs<F>,
}

impl<F> Run<F> {
    pub fn new(view: EditView) -> Run<F> {
        let r = Run { view, docs: Docs::default() };
        r.refresh();
        r
    }

    fn note(&self, s: impl Into<String>) {
        let mut sh = self.view.shown.get_cloned();
        sh.note = s.into();
        self.view.shown.set(sh);
    }

    /// Puts what the window draws in step with the documents.
    pub fn refresh(&self) {
        let mut sh = self.view.shown.get_cloned();
        sh.tabs = self.docs.docs.iter().map(|d| (d.name.clone(), d.is_dirty())).collect();
        sh.current = self.docs.current;
        let cur = self.docs.current();
        sh.buffer = cur.map(|d| d.buffer.clone());
        sh.view = cur.map(|d| d.view.clone());
        sh.id = cur.map(|d| d.id).unwrap_or(0);
        sh.ending = cur.map(|d| d.ending).unwrap_or_default();
        sh.mixed = cur.is_some_and(|d| d.mixed);
        sh.markdown = cur.is_some_and(|d| is_markdown(&d.mime, &d.name));
        if self.view.tab.get() != self.docs.current {
            self.view.tab.set(self.docs.current);
        }
        self.view.shown.set(sh);
    }

    /// A file that came in (the document channel or the picker), or why it
    /// couldn't be read.
    /// The new document's id, if it opened.
    pub fn opened(&mut self, name: &str, mime: &str, file: Option<F>, got: Result<Loaded, crate::LoadError>) -> Option<u64> {
        let id = match got {
            Ok(l) => match self.docs.add(name.into(), mime.into(), file, l) {
                Ok(id) => {
                    self.note("");
                    Some(id)
                }
                Err(OpenError::TooMany) => {
                    self.note(format!("Couldn't open {}: {} documents are open already", crate::clean_name(name), crate::MAX_DOCS));
                    None
                }
            },
            Err(e) => {
                self.note(format!("Couldn't open {}: {e}", crate::clean_name(name)));
                None
            }
        };
        self.refresh();
        id
    }

    /// Whether another document may still be opened (checked before a file
    /// is read).
    pub fn has_room(&self) -> bool {
        self.docs.docs.len() < crate::MAX_DOCS
    }

    /// The binary found the file changed since it was opened: ask first.
    pub fn changed_elsewhere(&mut self, id: u64) {
        self.set_ask(Some(Ask::Overwrite(id)));
        self.refresh();
    }

    /// A save finished: `file` is where the document now lives (after Save
    /// As), and the text that was written is marked saved.
    pub fn saved(&mut self, id: u64, name: Option<String>, file: Option<F>, written: &[u8], got: Result<(), String>) {
        let mut close = false;
        if let Some(d) = self.docs.by_id(id) {
            match got {
                Ok(()) => {
                    // Only if nothing changed since the bytes were taken.
                    if d.bytes() == written {
                        d.edit(|b| b.mark_saved());
                    }
                    if let Some(f) = file {
                        d.file = Some(f);
                    }
                    if let Some(n) = name {
                        d.name = crate::clean_name(&n);
                    }
                    d.mixed = false;
                    let (n, still) = (d.name.clone(), d.is_dirty());
                    // A save that raced an edit leaves it changed: keep it open.
                    close = self.view.shown.get_cloned().ask == Some(Ask::CloseDoc(id)) && !still;
                    self.note(format!("Saved {n}"));
                }
                Err(why) => {
                    let n = d.name.clone();
                    self.note(format!("Couldn't save {n}: {why}"));
                }
            }
        }
        if matches!(self.view.shown.get_cloned().ask, Some(Ask::Overwrite(i)) if i == id) {
            self.set_ask(None);
        }
        if close {
            if let Some(i) = self.docs.docs.iter().position(|d| d.id == id) {
                self.docs.show(i);
                self.docs.close_current();
            }
            self.set_ask(None);
        }
        self.refresh();
    }

    fn set_ask(&self, a: Option<Ask>) {
        let mut sh = self.view.shown.get_cloned();
        sh.ask = a;
        self.view.shown.set(sh);
    }

    fn save_effect(&self, id: u64) -> Option<Effect> {
        let d = self.docs.docs.iter().find(|d| d.id == id)?;
        Some(match d.file {
            // Nothing changed: writing would only rewrite its line ends.
            Some(_) if !d.is_dirty() => {
                self.note("No changes to save");
                return None;
            }
            Some(_) => Effect::Save { id },
            None => Effect::SaveAs { id, name: d.name.clone() },
        })
    }

    fn needle(&self) -> String {
        bounded(self.view.find.get_cloned().text()).replace("\r\n", "\n")
    }

    pub fn action(&mut self, a: Action) -> Option<Effect> {
        let case = self.view.case.get();
        let r = match a {
            Action::New => {
                if self.docs.new_doc().is_err() {
                    self.note(format!("{} documents are open already", crate::MAX_DOCS));
                }
                None
            }
            Action::Open => Some(Effect::PickOpen),
            Action::Save => self.docs.current().and_then(|d| self.save_effect(d.id)),
            Action::SaveAs => self.docs.current().map(|d| Effect::SaveAs { id: d.id, name: d.name.clone() }),
            Action::Close => {
                match self.docs.current() {
                    Some(d) if d.is_dirty() => self.set_ask(Some(Ask::CloseDoc(d.id))),
                    Some(_) => {
                        self.docs.close_current();
                    }
                    None => {}
                }
                None
            }
            Action::CloseWindow => {
                let n = self.docs.dirty();
                match self.view.shown.get_cloned().ask {
                    // Asked twice: the person means it.
                    Some(Ask::CloseWindow(_)) => Some(Effect::Quit),
                    _ if n == 0 => Some(Effect::Quit),
                    _ => {
                        self.set_ask(Some(Ask::CloseWindow(n)));
                        None
                    }
                }
            }
            Action::AskSave => match self.view.shown.get_cloned().ask {
                Some(Ask::CloseDoc(id)) => self.save_effect(id),
                _ => None,
            },
            Action::AskDiscard => match self.view.shown.get_cloned().ask {
                Some(Ask::CloseDoc(id)) => {
                    if let Some(i) = self.docs.docs.iter().position(|d| d.id == id) {
                        self.docs.show(i);
                        self.docs.close_current();
                    }
                    self.set_ask(None);
                    None
                }
                Some(Ask::CloseWindow(_)) => Some(Effect::Quit),
                Some(Ask::Overwrite(_)) | None => None,
            },
            Action::AskOverwrite => match self.view.shown.get_cloned().ask {
                Some(Ask::Overwrite(id)) => {
                    self.set_ask(None);
                    Some(Effect::SaveAnyway { id })
                }
                _ => None,
            },
            Action::AskCancel => {
                self.set_ask(None);
                None
            }
            Action::Escape => {
                if self.view.shown.get_cloned().ask.is_some() {
                    self.set_ask(None);
                } else if self.view.find_open.get() {
                    self.view.find_open.set(false);
                }
                None
            }
            Action::Show(i) => {
                self.docs.show(i);
                None
            }
            Action::Step(fwd) => {
                self.docs.step(fwd);
                None
            }
            Action::Find => {
                self.view.find_open.set(true);
                // The selection, when there is one on one line, is what to find.
                if let Some(d) = self.docs.current() {
                    let t = d.buffer.get_cloned().selected_text();
                    if !t.is_empty() && !t.contains('\n') {
                        self.view.find.set(TextEdit::new(bounded(&t)));
                    }
                }
                None
            }
            Action::FindNext | Action::FindPrev => {
                let n = self.needle();
                if let Some(d) = self.docs.current() {
                    let found = d.edit(|b| {
                        if a == Action::FindNext {
                            b.find_next(&n, case)
                        } else {
                            let before = b.primary().range().start;
                            let len = b.len_chars();
                            match b.find_before(&n, before, case).or_else(|| b.find_before(&n, len, case)) {
                                Some(r) => {
                                    b.set_selections(vec![Selection { anchor: r.start, head: r.end, goal: None }], 0);
                                    true
                                }
                                None => false,
                            }
                        }
                    });
                    self.note(if found || n.is_empty() { String::new() } else { format!("No “{}”", n.chars().take(40).collect::<String>()) });
                }
                None
            }
            Action::Replace => {
                let (n, with) = (self.needle(), bounded(self.view.with.get_cloned().text()).to_string());
                if let Some(d) = self.docs.current() {
                    d.edit(|b| {
                        let sel = b.primary().range();
                        let picked = b.text().slice(sel.clone()).to_string();
                        let same = if case { picked == n } else { picked.to_lowercase() == n.to_lowercase() };
                        if !n.is_empty() && same {
                            b.replace(vec![(sel, with.clone())]);
                        }
                        b.find_next(&n, case);
                    });
                }
                None
            }
            Action::ReplaceAll => {
                let (n, with) = (self.needle(), bounded(self.view.with.get_cloned().text()).to_string());
                if let Some(d) = self.docs.current() {
                    let (ending, bom) = (d.ending, d.bom);
                    let note = d.edit(|b| {
                        let (found, more) = b.find_up_to(&n, case, MAX_REPLACE);
                        if more {
                            return format!("More than {MAX_REPLACE} matches: nothing replaced");
                        }
                        let k = found.len();
                        let t = b.text();
                        let gone: usize = found.iter().map(|r| t.slice(r.clone()).len_bytes()).sum();
                        let gone_nl: usize = found.iter().map(|r| t.slice(r.clone()).chars().filter(|c| *c == '\n').count()).sum();
                        let nl = t.len_lines() - 1 - gone_nl + k.saturating_mul(with.matches('\n').count());
                        let len = (t.len_bytes() - gone).saturating_add(k.saturating_mul(with.len()));
                        if crate::saved_len(len, nl, ending, bom) > crate::MAX_FILE {
                            return format!("That would make the text larger than {} MB: nothing replaced", crate::MAX_FILE >> 20);
                        }
                        if k > 0 {
                            b.replace(found.into_iter().map(|r| (r, with.clone())).collect());
                        }
                        format!("Replaced {k}")
                    });
                    self.note(note);
                }
                None
            }
            Action::MatchCase => {
                self.view.case.set(!case);
                None
            }
            Action::LineNumbers => {
                self.view.gutter.set(!self.view.gutter.get());
                None
            }
            Action::Bigger | Action::Smaller => {
                let s = self.view.text_size.get() + if a == Action::Bigger { 1.0 } else { -1.0 };
                self.view.text_size.set(s.clamp(9.0, 36.0));
                None
            }
            Action::Undo | Action::Redo => {
                if let Some(d) = self.docs.current() {
                    d.edit(|b| if a == Action::Undo { b.undo() } else { b.redo() });
                }
                None
            }
        };
        self.refresh();
        r
    }

    /// Runs the actions the window queued; the effects are the binary's.
    pub fn settle(&mut self) -> Vec<Effect> {
        let mut out = Vec::new();
        for a in self.view.take_actions() {
            out.extend(self.action(a));
        }
        // Edits typed into the buffer change the tab's dot.
        let dots: Vec<bool> = self.docs.docs.iter().map(|d| d.is_dirty()).collect();
        if self.view.shown.get_cloned().tabs.iter().map(|t| t.1).ne(dots.iter().copied()) {
            self.refresh();
        }
        out
    }
}
