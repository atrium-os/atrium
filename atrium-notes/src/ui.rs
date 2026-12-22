//! Notes' window (notes.md §4): the list on the left with search, the note
//! on the right typed straight in, Recently deleted as a second tab. The
//! window never waits on the disk: a save is an [`Effect`] the binary runs
//! on its worker, and its answer comes back as a [`Msg`].

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use atrium_chrome::{
    truncate_to_width, AppMark, CapsuleTab, CommandPalette, CommandPaletteState, HeaderBar, PaletteEntry,
    PrimaryCta, StatusBar, HEADER_BAR_H, STATUS_BAR_H,
};
use pergola::code::{fold, CodeBuffer, Selection};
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

use crate::store::{Id, Meta, Refused, Store, MAX_NOTE};

pub const ROW_H: f32 = 52.0;
const SEARCH_H: f32 = 40.0;
const ASK_H: f32 = 44.0;
/// How long after the last key a note is saved.
pub const SAVE_AFTER: Duration = Duration::from_secs(1);
/// A note over [`BIG`] bytes is saved at most this often while typed.
pub const BIG_EVERY: Duration = Duration::from_secs(10);
pub const BIG: usize = 64 << 10;
/// After a refused save, the first pause before trying again, and the
/// longest.
pub const RETRY_FIRST: Duration = Duration::from_secs(5);
pub const RETRY_MOST: Duration = Duration::from_secs(60);
/// The longest search, in bytes.
pub const MAX_SEARCH: usize = 256;

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Tab(usize),
    Select(Id),
    Step(isize),
    New,
    Delete,
    Restore,
    Pin,
    EmptyDeleted,
    /// Yes to the ask band.
    Confirm,
    /// No to the ask band.
    Cancel,
    /// Ctrl+L: the line becomes a checklist item, or stops being one.
    Checklist,
    /// Ctrl+Enter: tick or untick the line's item.
    Tick,
    /// A text file chosen in the picker becomes a new note.
    Import,
    /// The open note to a file chosen in the picker.
    Export,
}

/// What the binary does off the window's thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Save `text` as note `id`; `version` is the buffer's, for the answer.
    Save { id: Id, text: String, version: u64 },
    /// Ask the picker for a file to import.
    PickImport,
    /// Ask the picker where to export note `id`, named `name`.
    PickExport { id: Id, name: String, text: String },
}

/// What the worker answers.
pub enum Msg {
    Saved { id: Id, version: u64, got: Result<(), Refused> },
    /// A file read for Import: its name and its text, or why not.
    Imported { name: String, got: Result<String, String> },
    /// An export written, or why not.
    Exported { name: String, got: Result<(), String> },
    /// The picker couldn't be asked, or failed.
    Picker(String),
}

/// The picker's slot in the window.
pub const PICK_SLOT: pergola::slot::SlotKey = 0x4e4f_5450;

/// The ask band: a question with Yes and Cancel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    EmptyDeleted,
    /// Delete although Recently deleted is full (its oldest goes).
    DeleteWhenFull(Id),
}

impl Ask {
    fn words(&self) -> (&'static str, &'static str) {
        match self {
            Ask::EmptyDeleted => ("Remove every note in Recently deleted from Notes?", "Empty"),
            Ask::DeleteWhenFull(_) => ("Recently deleted is full: its oldest note will be removed.", "Delete"),
        }
    }
}

/// A row of the list.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub id: Id,
    pub title: String,
    pub line: String,
    pub pinned: bool,
}

/// What the window draws.
#[derive(Clone, Default)]
pub struct Shown {
    pub rows: Vec<Row>,
    pub tab: usize,
    pub selected: Option<Id>,
    /// The open note's text, when it can be typed in.
    pub buffer: Option<(Id, Mutable<CodeBuffer>, Mutable<CodeView>)>,
    /// Words in place of the note (Recently deleted, unreadable, empty).
    pub placeholder: String,
    pub ask: Option<Ask>,
    pub pinned: bool,
    pub status: String,
}

#[derive(Clone)]
pub struct NotesView {
    pub shown: Mutable<Shown>,
    pub size: Mutable<(f32, f32)>,
    pub tab: Mutable<usize>,
    pub search: Mutable<TextEdit>,
    pub palette: CommandPaletteState,
    pub palette_entries: Rc<Vec<PaletteEntry<Action>>>,
    pub actions: Arc<Mutex<Vec<Action>>>,
    pub dirty: Arc<AtomicBool>,
    /// The picker is showing (its slot covers the window).
    pub picking: Mutable<bool>,
}

fn palette_entries() -> Vec<PaletteEntry<Action>> {
    vec![
        PaletteEntry::new("New Note", Action::New).category("Note").shortcut("Ctrl+N"),
        PaletteEntry::new("Pin or Unpin", Action::Pin).category("Note"),
        PaletteEntry::new("Checklist Item", Action::Checklist).category("Note").shortcut("Ctrl+L"),
        PaletteEntry::new("Tick Item", Action::Tick).category("Note").shortcut("Ctrl+Enter"),
        PaletteEntry::new("Delete", Action::Delete).category("Note"),
        PaletteEntry::new("Export…", Action::Export).category("Note"),
        PaletteEntry::new("Import…", Action::Import).category("Note"),
        PaletteEntry::new("Put Back", Action::Restore).category("Recently Deleted"),
        PaletteEntry::new("Empty Recently Deleted…", Action::EmptyDeleted).category("Recently Deleted"),
        PaletteEntry::new("Show Notes", Action::Tab(0)).category("View").shortcut("Ctrl+1"),
        PaletteEntry::new("Show Recently Deleted", Action::Tab(1)).category("View").shortcut("Ctrl+2"),
    ]
}

/// The window's own keys (those the note's text doesn't take).
fn key_action(key: Key, m: Modifiers, chars: &str) -> Option<Action> {
    let primary = (m.ctrl || m.meta) && !m.alt;
    if !primary {
        return None;
    }
    Some(match key {
        Key::Char if chars.eq_ignore_ascii_case("n") => Action::New,
        Key::Char if chars.eq_ignore_ascii_case("l") => Action::Checklist,
        Key::Char if chars == "1" => Action::Tab(0),
        Key::Char if chars == "2" => Action::Tab(1),
        Key::Enter => Action::Tick,
        Key::Up => Action::Step(-1),
        Key::Down => Action::Step(1),
        _ => return None,
    })
}

impl NotesView {
    pub fn new(size: (f32, f32), dirty: Arc<AtomicBool>) -> NotesView {
        NotesView {
            shown: Mutable::with_dirty(Shown::default(), dirty.clone()),
            size: Mutable::with_dirty(size, dirty.clone()),
            tab: Mutable::with_dirty(0, dirty.clone()),
            search: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            palette: CommandPaletteState::with_dirty(dirty.clone()),
            palette_entries: Rc::new(palette_entries()),
            actions: Arc::new(Mutex::new(Vec::new())),
            picking: Mutable::with_dirty(false, dirty.clone()),
            dirty,
        }
    }

    fn sender(&self) -> Arc<dyn Fn(Action) + Send + Sync> {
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

    /// Keys before the app's own dispatch.
    pub fn key(&self, ev: &Event) -> bool {
        let send = self.sender();
        if atrium_chrome::palette_trigger_hit(ev) {
            self.palette.toggle();
            return true;
        }
        if self.palette.is_open() {
            if let Some(chosen) = self.palette.handle_key(ev, &self.palette_entries) {
                if let Some(a) = chosen {
                    send(a);
                }
                return true;
            }
            return false;
        }
        let Event::Key { kind, key, modifiers: m, chars } = ev else { return false };
        if !kind.pressed() {
            return false;
        }
        if matches!(key, Key::Escape) && self.shown.read(|s| s.ask.is_some()) {
            send(Action::Cancel);
            return true;
        }
        // With no note to type in, the window's keys work from anywhere.
        if self.shown.read(|s| s.buffer.is_none()) {
            if let Some(a) = key_action(*key, *m, chars) {
                send(a);
                return true;
            }
            if matches!(key, Key::Delete) {
                send(Action::Delete);
                return true;
            }
        }
        false
    }
}

fn text(ctx: &mut Ctx, key: u64, s: &str, size: f32, weight: Weight, secondary: bool, x: f32, mid_y: f32, max_w: f32) {
    let style = TextStyle { family: font::SANS.into(), size, weight, color: if secondary { ctx.theme.text_secondary() } else { ctx.theme.text_primary() } };
    let s = truncate_to_width(s, &style, max_w.max(0.0));
    let m = Node::measure_text(&s, &style);
    ctx.key(key);
    ctx.add(Node::Text { rect: Rect::new(x, mid_y - m.h / 2.0, m.w, m.h), content: s, style });
}

impl View for NotesView {
    fn render(&self, ctx: &mut Ctx) {
        let (w, h) = self.size.get();
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let s = self.shown.get_cloned();
        let send = self.sender();
        // The body is a content area: canvas, never the window tone (deep teal on light).
        ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: ctx.theme.bg_canvas(), radius: 0.0 });
        let mut y = HEADER_BAR_H;

        if let Some(a) = &s.ask {
            let (q, yes) = a.words();
            ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, ASK_H), fill: ctx.theme.bg_surface(), radius: 0.0 });
            text(ctx, 7001, q, type_size::MD, Weight::Regular, false, space::LG, y + ASK_H / 2.0, w - 260.0);
            let (sy, sn) = (send.clone(), send.clone());
            Button::destructive(yes).at(w - 220.0, y + 8.0).width(100.0).height(28.0).on_click(move || sy(Action::Confirm)).render(ctx);
            Button::ghost("Cancel").at(w - 110.0, y + 8.0).width(96.0).height(28.0).on_click(move || sn(Action::Cancel)).render(ctx);
            y += ASK_H;
        }

        let list_w = (w * 0.34).clamp(220.0, 360.0);
        let body_h = (h - y - STATUS_BAR_H).max(0.0);
        TextField::new(self.search.clone()).key(8001).placeholder("Search").at(space::SM, y + 6.0).width(list_w - space::SM * 2.0).render(ctx);
        let top = y + SEARCH_H;
        let fits = ((body_h - SEARCH_H) / ROW_H).max(0.0) as usize;
        let at = s.selected.and_then(|id| s.rows.iter().position(|r| r.id == id)).unwrap_or(0);
        let first = at.saturating_sub(fits.saturating_sub(1));
        for (n, r) in s.rows.iter().enumerate().skip(first).take(fits) {
            let ry = top + (n - first) as f32 * ROW_H;
            let chosen = s.selected == Some(r.id);
            ctx.key(10_000 + n as u64);
            let hit = ctx.add(Node::Rect { rect: Rect::new(0.0, ry, list_w, ROW_H), fill: if chosen { ctx.theme.selection_bg() } else { pergola::Color::TRANSPARENT }, radius: 0.0 });
            let (sc, i) = (send.clone(), r.id);
            ctx.on_click(hit, move || sc(Action::Select(i)));
            let title = if r.pinned { format!("📌 {}", r.title) } else { r.title.clone() };
            text(ctx, 20_000 + n as u64 * 4, &title, type_size::MD, Weight::Medium, false, space::LG, ry + 16.0, list_w - space::LG * 2.0);
            text(ctx, 20_001 + n as u64 * 4, &r.line, type_size::SM, Weight::Regular, true, space::LG, ry + 35.0, list_w - space::LG * 2.0);
        }
        ctx.add(Node::Rect { rect: Rect::new(list_w, y, 1.0, body_h), fill: ctx.theme.border_default(), radius: 0.0 });

        let er = Rect::new(list_w + 1.0, y, (w - list_w - 1.0).max(1.0), body_h.max(1.0));
        match &s.buffer {
            Some((id, b, v)) => {
                let so = send.clone();
                ctx.key(0x4e4f_5445_0000_0000 | u64::from_le_bytes(id[..8].try_into().unwrap_or([0; 8])) >> 16);
                CodeGrid::new(b.clone(), v.clone())
                    .rect(er)
                    .size(15.0)
                    .gutter(false)
                    .autofocus(s.ask.is_none() && !self.palette.is_open())
                    .on_other_key(Rc::new(move |key, m, chars| {
                        if let Some(a) = key_action(key, m, chars) {
                            so(a);
                        }
                    }))
                    .render(ctx);
            }
            None => {
                ctx.add(Node::Rect { rect: er, fill: ctx.theme.bg_canvas(), radius: 0.0 });
                text(ctx, 8201, &s.placeholder, type_size::MD, Weight::Regular, true, er.x() + space::LG, er.y() + er.h() / 2.0, er.w() - 2.0 * space::LG);
                if s.tab == 1 && s.selected.is_some() {
                    let sr = send.clone();
                    Button::secondary("Put Back").lead(phosphor::ARROW_COUNTER_CLOCKWISE).at(er.x() + space::LG, er.y() + er.h() / 2.0 + 24.0)
                        .width(120.0).height(28.0).on_click(move || sr(Action::Restore)).render(ctx);
                }
            }
        }

        let pal = self.palette.clone();
        let (st, sn) = (send.clone(), send.clone());
        HeaderBar::new(w)
            .app_mark(AppMark::new(phosphor::NOTE_PENCIL, "Notes"))
            .capsule_tabs(self.tab.clone(), vec![CapsuleTab::new("Notes").icon(phosphor::NOTE_PENCIL), CapsuleTab::new("Recently Deleted").icon(phosphor::TRASH)])
            .on_tab_change(move |i| st(Action::Tab(i)))
            .primary_cta(PrimaryCta::new("New", Some(phosphor::PLUS), move || sn(Action::New)).tooltip("New note  Ctrl+N"))
            .on_command_palette(move || pal.open())
            .render(ctx);

        StatusBar::new(Rect::new(0.0, (h - STATUS_BAR_H).max(HEADER_BAR_H), w, STATUS_BAR_H))
            .status_text(s.status.clone())
            .render(ctx);

        let s_pal = send;
        CommandPalette::new(self.palette.clone(), &self.palette_entries, w, h, move |a| s_pal(a))
            .placeholder("Search Notes commands…")
            .render(ctx);
        if self.picking.get() {
            let id = ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: pergola::Color::TRANSPARENT, radius: 0.0 });
            ctx.slot(id, PICK_SLOT);
        }
    }
}

/// A date as `YYYY-MM-DD` (UTC), from Howard Hinnant's civil-from-days.
pub fn when(secs: u64) -> String {
    let z = (secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y}-{m:02}-{d:02}")
}

/// The first words after the title, on one line.
fn first_words(text: &str) -> String {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let _title = lines.next();
    let rest: String = lines.take(3).collect::<Vec<_>>().join(" ");
    let rest: String = rest.chars().filter(|&c| !c.is_control() && !atrium_chrome::is_bidi_control(c)).take(120).collect();
    rest
}

/// The open note: its buffer, and how its saving stands.
struct Open {
    id: Id,
    buffer: Mutable<CodeBuffer>,
    view: Mutable<CodeView>,
    /// The version last seen, and when it changed.
    seen: u64,
    changed_at: Instant,
    /// The version saved (or being saved), and when a save was last asked.
    saving: u64,
    saved_at: Instant,
    /// After a refused save: not before this, and the next pause after it
    /// (5 s, doubling to a minute) until an edit.
    retry_at: Option<(Instant, Duration)>,
}

/// The window's side of the work, over the store.
pub struct Run {
    pub view: NotesView,
    pub store: Arc<Mutex<Store>>,
    /// The notes' texts and folded texts, for search (each bounded by the
    /// store's 64 MiB), changed one note at a time through [`Run::set_text`].
    texts: HashMap<Id, String>,
    folded: HashMap<Id, String>,
    /// The notes that match the search, kept as notes change; refiltered
    /// over every note only when the search changes.
    hits: HashSet<Id>,
    open: Option<Open>,
    selected: Option<Id>,
    ask: Option<Ask>,
    search: String,
    said: String,
    /// Plain storage: the at-rest line stays in the status bar.
    plain: bool,
}

impl Run {
    pub fn new(view: NotesView, store: Arc<Mutex<Store>>, plain: bool) -> Run {
        let texts: Vec<(Id, String)> = {
            let s = store.lock().unwrap_or_else(|e| e.into_inner());
            s.list(false).iter().filter(|m| m.unreadable.is_none()).filter_map(|m| s.read(&m.id).ok().map(|t| (m.id, t))).collect()
        };
        let said = {
            let s = store.lock().unwrap_or_else(|e| e.into_inner());
            if s.read_only() {
                Refused::ReadOnly.words()
            } else if s.rebuilt {
                "Notes' index was rebuilt from the notes: pins may be lost".into()
            } else {
                String::new()
            }
        };
        let mut r = Run { view, store, texts: HashMap::new(), folded: HashMap::new(), hits: HashSet::new(), open: None, selected: None, ask: None, search: String::new(), said, plain };
        for (id, t) in texts {
            r.set_text(id, Some(t));
        }
        let first = r.rows().first().map(|x| x.id);
        if let Some(id) = first {
            r.choose(id, Instant::now());
        }
        r.settle();
        r
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A note's text changed (or went, with `None`): refold it alone.
    fn set_text(&mut self, id: Id, text: Option<String>) {
        match text {
            Some(t) => {
                let f = fold(&t);
                if !self.search.is_empty() && f.contains(&fold(&self.search)) {
                    self.hits.insert(id);
                } else {
                    self.hits.remove(&id);
                }
                self.folded.insert(id, f);
                self.texts.insert(id, t);
            }
            None => {
                self.texts.remove(&id);
                self.folded.remove(&id);
                self.hits.remove(&id);
            }
        }
    }

    /// The search changed: which notes match it, over every note once.
    fn refilter(&mut self) {
        let q = fold(&self.search);
        self.hits = if q.is_empty() { HashSet::new() } else { self.folded.iter().filter(|(_, f)| f.contains(&q)).map(|(id, _)| *id).collect() };
    }

    fn tab(&self) -> usize {
        self.view.tab.get().min(1)
    }

    /// The current tab's rows that match the search.
    fn rows(&self) -> Vec<Row> {
        let deleted = self.tab() == 1;
        let q = if self.search.is_empty() { String::new() } else { fold(&self.search) };
        let s = self.lock();
        s.list(deleted)
            .into_iter()
            .filter(|m| {
                q.is_empty() || self.hits.contains(&m.id) || fold(&m.title).contains(&q)
            })
            .map(|m| self.row(m))
            .collect()
    }

    fn row(&self, m: &Meta) -> Row {
        let title = if let Some(why) = m.unreadable {
            format!("Can't be opened: {why}")
        } else {
            // As typed, not as last saved.
            let t = self.texts.get(&m.id).map_or_else(|| m.title.clone(), |t| crate::store::title(t));
            if t.is_empty() { "New note".into() } else { t }
        };
        let words = self.texts.get(&m.id).map(|t| first_words(t)).unwrap_or_default();
        let at = m.deleted.unwrap_or(m.changed);
        Row { id: m.id, title, line: if words.is_empty() { when(at) } else { format!("{} · {words}", when(at)) }, pinned: m.pinned }
    }

    /// Save the open note now if it changed (switching away, hiding,
    /// closing).
    pub fn flush(&mut self) -> Vec<Effect> {
        let Some(o) = self.open.as_mut() else { return Vec::new() };
        let v = o.buffer.read(|b| b.version());
        if v == o.saving {
            return Vec::new();
        }
        o.saving = v;
        o.saved_at = Instant::now();
        o.seen = v;
        let (id, text) = (o.id, o.buffer.read(|b| b.to_string()));
        // Search and the list see what is saved, even with no tick between.
        self.set_text(id, Some(text.clone()));
        vec![Effect::Save { id, text, version: v }]
    }

    fn choose(&mut self, id: Id, now: Instant) -> Vec<Effect> {
        let out = if self.open.as_ref().is_some_and(|o| o.id != id) { self.flush() } else { Vec::new() };
        self.selected = Some(id);
        if self.open.as_ref().is_some_and(|o| o.id == id) {
            return out;
        }
        self.open = None;
        let live = self.lock().get(&id).is_some_and(|m| m.deleted.is_none() && m.unreadable.is_none());
        if live && !self.lock().read_only() {
            let text = self.texts.get(&id).cloned().unwrap_or_default();
            let buffer = Mutable::with_dirty(CodeBuffer::new(&text), self.view.dirty.clone());
            let v = buffer.read(|b| b.version());
            self.open = Some(Open { id, buffer, view: Mutable::with_dirty(CodeView::default(), self.view.dirty.clone()), seen: v, changed_at: now, saving: v, saved_at: now, retry_at: None });
        }
        out
    }

    pub fn msg(&mut self, m: Msg) -> Vec<Effect> {
        let mut out = Vec::new();
        match m {
            Msg::Saved { id, version, got } => {
                match got {
                    Ok(()) => {
                        if let Some(o) = self.open.as_ref().filter(|o| o.id == id && o.buffer.read(|b| b.version()) == version) {
                            o.buffer.update(|b| b.mark_saved());
                        }
                        self.said = "Saved".into();
                    }
                    Err(e) => {
                        // Not saved: the text stays in the window, and the
                        // next change asks again.
                        if let Some(o) = self.open.as_mut().filter(|o| o.id == id) {
                            o.saving = u64::MAX;
                            let pause = o.retry_at.map_or(RETRY_FIRST, |(_, p)| (p * 2).min(RETRY_MOST));
                            o.retry_at = Some((o.saved_at + pause, pause));
                        }
                        self.said = e.words();
                    }
                }
            }
            Msg::Imported { name, got } => {
                let name = crate::cli::visible(&name).replace('\n', " ");
                let now_s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                let made = got.and_then(|t| self.lock().create(&t, now_s).map(|id| (id, t)).map_err(|e| e.words()));
                match made {
                    Ok((id, t)) => {
                        self.set_text(id, Some(t));
                        self.view.tab.set(0);
                        self.view.search.update(|t| t.set_text(""));
                        self.search.clear();
                        out.extend(self.choose(id, Instant::now()));
                        self.said = format!("Imported {name}");
                    }
                    Err(e) => self.said = format!("{name} wasn't imported: {e}"),
                }
            }
            Msg::Exported { name, got } => {
                let name = crate::cli::visible(&name).replace('\n', " ");
                self.said = match got {
                    Ok(()) => format!("Exported to {name}"),
                    Err(e) => format!("Not exported: {e}"),
                };
            }
            Msg::Picker(why) => self.said = crate::cli::visible(&why).replace('\n', " "),
        }
        self.settle();
        out
    }

    /// Once a frame: follow the search, and save after a pause in typing.
    pub fn tick(&mut self, now: Instant) -> Vec<Effect> {
        let mut out = Vec::new();
        let q = self.view.search.read(|t| t.text().to_string());
        let q: String = if q.len() > MAX_SEARCH {
            let mut cut = MAX_SEARCH;
            while !q.is_char_boundary(cut) {
                cut -= 1;
            }
            q[..cut].to_string()
        } else {
            q
        };
        let mut changed = q != self.search;
        if changed {
            self.search = q;
            self.refilter();
        }
        let edited = self.open.as_mut().and_then(|o| {
            let v = o.buffer.read(|b| b.version());
            (v != o.seen).then(|| {
                o.seen = v;
                o.changed_at = now;
                // A new edit tries a refused save again.
                o.retry_at = None;
                (o.id, o.buffer.read(|b| b.to_string()))
            })
        });
        if let Some((id, text)) = edited {
            if text.len() > MAX_NOTE {
                self.said = Refused::TooLong.words();
            }
            self.set_text(id, Some(text));
            changed = true;
        }
        if let Some(o) = self.open.as_mut() {
            let v = o.buffer.read(|b| b.version());
            let waiting = o.retry_at.is_some_and(|(at, _)| now < at);
            let big = o.buffer.read(|b| b.len_chars()) > BIG;
            let due = now.duration_since(o.changed_at) >= SAVE_AFTER || (big && now.duration_since(o.saved_at) >= BIG_EVERY);
            let pace = !big || now.duration_since(o.saved_at) >= BIG_EVERY;
            if v != o.saving && due && pace && !waiting {
                o.saving = v;
                o.saved_at = now;
                self.said = "Saving…".into();
                out.push(Effect::Save { id: o.id, text: o.buffer.read(|b| b.to_string()), version: v });
                changed = true;
            }
        }
        if changed {
            self.settle();
        }
        out
    }

    pub fn action(&mut self, a: Action) -> Vec<Effect> {
        let now = Instant::now();
        let now_s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let mut out = Vec::new();
        match a {
            Action::Tab(i) => {
                out.extend(self.flush());
                self.view.tab.set(i.min(1));
                self.open = None;
                self.selected = None;
                self.ask = None;
                if let Some(id) = self.rows().first().map(|r| r.id) {
                    out.extend(self.choose(id, now));
                }
            }
            Action::Select(id) => {
                if self.rows().iter().any(|r| r.id == id) {
                    out.extend(self.choose(id, now));
                }
            }
            Action::Step(by) => {
                let rows = self.rows();
                if !rows.is_empty() {
                    let at = self.selected.and_then(|s| rows.iter().position(|r| r.id == s));
                    let next = match at {
                        None => 0,
                        Some(i) => i.saturating_add_signed(by).min(rows.len() - 1),
                    };
                    out.extend(self.choose(rows[next].id, now));
                }
            }
            Action::New => {
                out.extend(self.flush());
                self.view.tab.set(0);
                self.view.search.update(|t| t.set_text(""));
                self.search.clear();
                let got = self.lock().create("", now_s);
                match got {
                    Ok(id) => {
                        self.set_text(id, Some(String::new()));
                        self.open = None;
                        out.extend(self.choose(id, now));
                        self.said.clear();
                    }
                    Err(e) => self.said = e.words(),
                }
            }
            Action::Delete => {
                if let Some(id) = self.selected.filter(|_| self.tab() == 0) {
                    if self.lock().deleted_full() {
                        self.ask = Some(Ask::DeleteWhenFull(id));
                    } else {
                        out.extend(self.delete(id, now, now_s));
                    }
                }
            }
            Action::Restore => {
                if let Some(id) = self.selected.filter(|_| self.tab() == 1) {
                    let got = self.lock().restore(&id);
                    match got {
                        Ok(()) => {
                            let t = self.lock().read(&id);
                            if let Ok(t) = t {
                                self.set_text(id, Some(t));
                            }
                            self.said = "Put back in Notes".into();
                            self.selected = self.rows().first().map(|r| r.id);
                        }
                        Err(e) => self.said = e.words(),
                    }
                }
            }
            Action::Pin => {
                if let Some(id) = self.selected.filter(|_| self.tab() == 0) {
                    let on = !self.lock().get(&id).is_some_and(|m| m.pinned);
                    let got = self.lock().pin(&id, on);
                    if let Err(e) = got {
                        self.said = e.words();
                    }
                }
            }
            Action::EmptyDeleted => {
                if !self.lock().list(true).is_empty() {
                    self.ask = Some(Ask::EmptyDeleted);
                }
            }
            Action::Confirm => match self.ask.take() {
                Some(Ask::EmptyDeleted) => {
                    let got = self.lock().empty_deleted();
                    match got {
                        Ok(n) => {
                            self.said = format!("{n} removed from Notes");
                            if self.tab() == 1 {
                                self.selected = None;
                            }
                        }
                        Err(e) => self.said = e.words(),
                    }
                }
                Some(Ask::DeleteWhenFull(id)) => out.extend(self.delete(id, now, now_s)),
                None => {}
            },
            Action::Cancel => self.ask = None,
            Action::Import => {
                if self.lock().read_only() {
                    self.said = Refused::ReadOnly.words();
                } else if !self.view.picking.get() {
                    out.push(Effect::PickImport);
                }
            }
            Action::Export => {
                let id = self.selected.filter(|_| self.tab() == 0);
                if let (Some(id), false) = (id, self.view.picking.get()) {
                    // What's in the window, saved or not.
                    let text = match self.open.as_ref().filter(|o| o.id == id) {
                        Some(o) => o.buffer.read(|b| b.to_string()),
                        None => self.texts.get(&id).cloned().unwrap_or_default(),
                    };
                    let name = crate::pick::export_name(&crate::store::title(&text));
                    out.push(Effect::PickExport { id, name, text });
                }
            }
            Action::Checklist => self.edit_line(|line| {
                for p in ["- [ ] ", "- [x] ", "- [X] "] {
                    if line.starts_with(p) {
                        return Some((0..p.len(), String::new()));
                    }
                }
                Some((0..0, "- [ ] ".into()))
            }),
            Action::Tick => self.edit_line(|line| {
                if line.starts_with("- [ ] ") {
                    Some((3..4, "x".into()))
                } else if line.starts_with("- [x] ") || line.starts_with("- [X] ") {
                    Some((3..4, " ".into()))
                } else {
                    None
                }
            }),
        }
        self.settle();
        out
    }

    fn delete(&mut self, id: Id, now: Instant, now_s: u64) -> Vec<Effect> {
        // Its latest words go with it.
        let mut out = self.flush();
        let got = self.lock().delete(&id, now_s);
        match got {
            Ok(()) => {
                self.set_text(id, None);
                self.open = None;
                self.said = "Moved to Recently deleted".into();
                self.selected = None;
                if let Some(next) = self.rows().first().map(|r| r.id) {
                    out.extend(self.choose(next, now));
                }
            }
            Err(e) => self.said = e.words(),
        }
        out
    }

    /// Change the caret's line: `f` gives a byte range of the line and
    /// what goes there.
    fn edit_line(&mut self, f: impl Fn(&str) -> Option<(std::ops::Range<usize>, String)>) {
        let Some(o) = &self.open else { return };
        o.buffer.update(|b| {
            let caret = b.primary().head;
            let (line, _) = b.line_col(caret);
            let lt = b.line_text(line);
            let Some((r, with)) = f(&lt) else { return };
            // Byte offsets in the line to char offsets in the buffer.
            let start = b.at_line_col(line, 0);
            let (Some(a), Some(z)) = (lt.get(..r.start), lt.get(..r.end)) else { return };
            let (cs, ce) = (a.chars().count(), z.chars().count());
            if ce < cs {
                return;
            }
            b.set_selections(vec![Selection { anchor: start + cs, head: start + ce, goal: None }], 0);
            if with.is_empty() {
                b.delete(false);
            } else {
                b.insert(&with);
            }
            let moved = with.chars().count() as isize - (ce - cs) as isize;
            let back = if caret >= start + ce { caret.saturating_add_signed(moved) } else { (start + cs + with.chars().count()).max(caret) };
            b.set_caret(back.min(b.len_chars()), false);
        });
    }

    fn settle(&mut self) {
        let rows = self.rows();
        if self.selected.is_some_and(|id| !rows.iter().any(|r| r.id == id)) && self.open.as_ref().map(|o| o.id) != self.selected {
            self.selected = None;
        }
        let (count, read_only, pinned, placeholder) = {
            let s = self.lock();
            let m = self.selected.and_then(|id| s.get(&id));
            let placeholder = match m {
                Some(m) if m.unreadable.is_some() => format!("This note can't be opened here: {}", m.unreadable.unwrap_or_default()),
                Some(m) if m.deleted.is_some() => format!("Deleted {}. Put it back to read or change it.", when(m.deleted.unwrap_or(0))),
                Some(_) if s.read_only() => self.texts.get(&self.selected.unwrap_or_default()).map(|t| first_words(&format!("\n{t}"))).unwrap_or_default(),
                _ if self.tab() == 1 => "Nothing in Recently deleted.".into(),
                _ => "No note chosen. New starts one (Ctrl+N).".into(),
            };
            (s.list(false).len(), s.read_only(), m.is_some_and(|m| m.pinned), placeholder)
        };
        let mut status = format!("{count} note{}", if count == 1 { "" } else { "s" });
        if let Some(o) = &self.open {
            let (chars, words) = o.buffer.read(|b| {
                let t = b.text();
                let (mut words, mut in_word) = (0, false);
                for chunk in t.chunks() {
                    for c in chunk.chars() {
                        let sp = c.is_whitespace();
                        if !sp && !in_word {
                            words += 1;
                        }
                        in_word = !sp;
                    }
                }
                (t.len_chars(), words)
            });
            status.push_str(&format!(" · {words} words, {chars} characters"));
        }
        if !self.said.is_empty() {
            status.push_str(&format!(" · {}", self.said));
        }
        if self.plain {
            status.push_str(" · Notes on this device are not encrypted");
        }
        if read_only && !self.said.contains("elsewhere") {
            status.push_str(" · read-only, may be out of date");
        }
        let buffer = self.open.as_ref().map(|o| (o.id, o.buffer.clone(), o.view.clone()));
        let tab = self.tab();
        let (selected, ask) = (self.selected, self.ask.clone());
        self.view.shown.update(|s| {
            *s = Shown { rows, tab, selected, buffer, placeholder, ask, pinned, status };
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The body, list included, is a content area on canvas, never the
    /// window tone (deep teal on light), which the display run caught.
    #[test]
    fn the_body_sits_on_canvas_not_the_window_tone() {
        let dirty = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let v = NotesView::new((900.0, 600.0), dirty);
        let t = pergola::theme::Semantic::LIGHT;
        let (tree, _) = pergola::view::render(&v, t);
        let whole = |r: pergola::geom::Rect| r.x() <= 0.0 && r.y() <= 0.0 && r.w() >= 900.0 && r.h() >= 600.0;
        let fills: Vec<_> = tree.iter().filter_map(|(_, n)| match n {
            pergola::node::Node::Rect { rect, fill, .. } if whole(*rect) => Some(*fill),
            _ => None,
        }).collect();
        assert!(fills.contains(&t.bg_canvas()), "no whole-window canvas fill: {fills:?}");
        assert!(!fills.contains(&t.bg_window()), "the body is on the window tone: {fills:?}");
    }
}
