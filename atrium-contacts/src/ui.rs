//! Contacts' window (contacts.md §5, §13): the list on the left with
//! search, the card on the right, Edit in place (the card as lines of
//! text, [`crate::edit`]), Recently deleted as a second tab. The window
//! never waits on Album: every request is an [`Effect`] the binary runs on
//! its worker, and the answer comes back as a [`Msg`].

use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use album::card::{Card, Id};
use album::store::Summary;
use album::wire::{Reply, Request};
use atrium_chrome::{
    truncate_to_width, AppMark, CapsuleTab, CommandPalette, CommandPaletteState, HeaderBar, PaletteEntry,
    PrimaryCta, StatusBar, HEADER_BAR_H, STATUS_BAR_H,
};
use pergola::code::CodeBuffer;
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

pub const ROW_H: f32 = 48.0;
const SEARCH_H: f32 = 40.0;
const LINE_H: f32 = 26.0;
/// The list shows at most this many cards; past it, search finds them.
pub const MAX_SHOWN: usize = 5_000;
/// The longest search, in bytes.
pub const MAX_SEARCH: usize = 256;
/// The picker's slot in the window.
pub const PICK_SLOT: pergola::slot::SlotKey = 0x434f_4e54;

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Tab(usize),
    Select(Id),
    Step(isize),
    New,
    Edit,
    Save,
    CancelEdit,
    Delete,
    Restore,
    /// Import a vCard file; `keep_both` adds cards that look like ones
    /// already kept too.
    Import { keep_both: bool },
    /// Every card to one vCard file.
    ExportAll,
    /// The open card to its own file.
    ExportCard,
}

/// What an Album request is for, so its answer lands in the right place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    /// A page of the list; `fresh` starts the list again.
    List { fresh: bool },
    Find { seq: u64 },
    Open { id: Id },
    Save,
    Delete,
    Deleted,
    Restore,
    Count,
}

/// What the binary does off the window's thread.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    Album { req: Request, why: Why },
    PickImport { keep_both: bool },
    /// Ask the picker where to write; `only` one card, else all.
    PickExport { name: String, only: Option<Id> },
}

/// What comes back.
#[derive(Debug)]
pub enum Msg {
    Album { why: Why, got: Result<Reply, String> },
    /// An import finished: added, left out as alike, not kept (first
    /// reason), and what the decoder left out.
    Imported { added: u64, alike: u64, refused: u64, first_refusal: String, notes: Vec<(String, u32)> },
    ImportFailed(String),
    Exported { name: String, got: Result<u64, String> },
    Picker(String),
}

/// What the window draws.
#[derive(Clone, Default)]
pub struct Shown {
    pub rows: Vec<Summary>,
    pub tab: usize,
    pub selected: Option<Id>,
    /// The open card, when not editing.
    pub card: Option<Card>,
    /// The editor: buffer and view, and why the last Save was refused.
    pub editor: Option<(Mutable<CodeBuffer>, Mutable<CodeView>, String)>,
    pub placeholder: String,
    pub status: String,
}

#[derive(Clone)]
pub struct ContactsView {
    pub shown: Mutable<Shown>,
    pub size: Mutable<(f32, f32)>,
    pub tab: Mutable<usize>,
    pub search: Mutable<TextEdit>,
    pub palette: CommandPaletteState,
    pub palette_entries: Rc<Vec<PaletteEntry<Action>>>,
    pub actions: Arc<Mutex<Vec<Action>>>,
    pub dirty: Arc<AtomicBool>,
    pub picking: Mutable<bool>,
}

fn palette_entries() -> Vec<PaletteEntry<Action>> {
    vec![
        PaletteEntry::new("New Contact", Action::New).category("Contact").shortcut("Ctrl+N"),
        PaletteEntry::new("Edit", Action::Edit).category("Contact").shortcut("Ctrl+E"),
        PaletteEntry::new("Delete", Action::Delete).category("Contact").shortcut("Delete"),
        PaletteEntry::new("Export This Contact…", Action::ExportCard).category("Contact"),
        PaletteEntry::new("Import vCard…", Action::Import { keep_both: false }).category("Contacts"),
        PaletteEntry::new("Import vCard, Keeping Look-alikes…", Action::Import { keep_both: true }).category("Contacts"),
        PaletteEntry::new("Export All…", Action::ExportAll).category("Contacts"),
        PaletteEntry::new("Put Back", Action::Restore).category("Recently Deleted"),
        PaletteEntry::new("Show Contacts", Action::Tab(0)).category("View").shortcut("Ctrl+1"),
        PaletteEntry::new("Show Recently Deleted", Action::Tab(1)).category("View").shortcut("Ctrl+2"),
    ]
}

fn key_action(key: Key, m: Modifiers, chars: &str, editing: bool) -> Option<Action> {
    let primary = (m.ctrl || m.meta) && !m.alt;
    if editing {
        return match key {
            Key::Char if primary && chars.eq_ignore_ascii_case("s") => Some(Action::Save),
            Key::Escape => Some(Action::CancelEdit),
            _ => None,
        };
    }
    if !primary {
        return match key {
            Key::Up if !m.shift => Some(Action::Step(-1)),
            Key::Down if !m.shift => Some(Action::Step(1)),
            Key::Delete => Some(Action::Delete),
            _ => None,
        };
    }
    Some(match key {
        Key::Char if chars.eq_ignore_ascii_case("n") => Action::New,
        Key::Char if chars.eq_ignore_ascii_case("e") => Action::Edit,
        Key::Char if chars == "1" => Action::Tab(0),
        Key::Char if chars == "2" => Action::Tab(1),
        _ => return None,
    })
}

/// Text from a card, for the screen: no bidi controls (a name can't
/// pretend to be another), no controls.
pub fn shown(s: &str) -> String {
    s.chars().filter(|&c| !atrium_chrome::is_bidi_control(c) && (c == '\n' || !c.is_control())).collect()
}

impl ContactsView {
    pub fn new(size: (f32, f32), dirty: Arc<AtomicBool>) -> ContactsView {
        ContactsView {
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
        let editing = self.shown.read(|s| s.editor.is_some());
        // While editing, the editor takes every key but Save and Escape;
        // otherwise the search field keeps its own typing and Delete.
        if let Some(a) = key_action(*key, *m, chars, editing) {
            let typing_search = !editing && matches!(a, Action::Delete) && !self.search.read(|t| t.text().is_empty());
            if !typing_search {
                send(a);
                return true;
            }
        }
        false
    }
}

fn text(ctx: &mut Ctx, key: u64, s: &str, size: f32, weight: Weight, secondary: bool, x: f32, mid_y: f32, max_w: f32) {
    let style = TextStyle { family: font::SANS.into(), size, weight, color: if secondary { ctx.theme.text_secondary() } else { ctx.theme.text_primary() } };
    let s = truncate_to_width(&shown(s).replace('\n', " "), &style, max_w.max(0.0));
    let m = Node::measure_text(&s, &style);
    ctx.key(key);
    ctx.add(Node::Text { rect: Rect::new(x, mid_y - m.h / 2.0, m.w, m.h), content: s, style });
}

/// The card's lines as the view shows them: (what, value).
pub fn card_lines(c: &Card) -> Vec<(String, String)> {
    let mut v = Vec::new();
    let mut put = |k: &str, s: &str| {
        if !s.trim().is_empty() {
            v.push((k.to_string(), s.to_string()));
        }
    };
    let name = [c.prefix.as_str(), c.given.as_str(), c.family.as_str(), c.suffix.as_str()]
        .into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
    if !c.display.is_empty() && c.display != name {
        put("Full name", &name);
    }
    for n in &c.nicknames {
        put("Nickname", n);
    }
    put("Organization", &c.org);
    put("Title", &c.title);
    for (k, l) in [("Email", &c.emails), ("Phone", &c.phones), ("Link", &c.urls)] {
        for x in l.iter() {
            let k = if x.label.is_empty() { k.to_string() } else { format!("{k} ({})", x.label) };
            put(&k, &x.value);
        }
    }
    for a in &c.addresses {
        let s = [&a.street, &a.city, &a.region, &a.code, &a.country].into_iter().filter(|p| !p.is_empty())
            .map(|p| p.replace('\n', ", ")).collect::<Vec<_>>().join(", ");
        put(&if a.label.is_empty() { "Address".to_string() } else { format!("Address ({})", a.label) }, &s);
    }
    let d = |d: &album::card::Day| match d.year {
        Some(y) => format!("{y:04}-{:02}-{:02}", d.month, d.day),
        None => format!("{:02}-{:02}", d.month, d.day),
    };
    if let Some(b) = &c.birthday {
        put("Birthday", &d(b));
    }
    if let Some(b) = &c.anniversary {
        put("Anniversary", &d(b));
    }
    if !c.groups.is_empty() {
        put("Groups", &c.groups.join(", "));
    }
    for line in c.note.lines().take(12) {
        put("Note", line);
    }
    v
}

impl View for ContactsView {
    fn render(&self, ctx: &mut Ctx) {
        let (w, h) = self.size.get();
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let s = self.shown.get_cloned();
        let send = self.sender();
        // The body is a content area: canvas, never the window tone (deep teal on light).
        ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: ctx.theme.bg_canvas(), radius: 0.0 });
        let y = HEADER_BAR_H;
        let list_w = (w * 0.34).clamp(220.0, 360.0);
        let body_h = (h - y - STATUS_BAR_H).max(0.0);
        TextField::new(self.search.clone()).key(8001).placeholder("Search names, emails, numbers").at(space::SM, y + 6.0).width(list_w - space::SM * 2.0).render(ctx);
        let top = y + SEARCH_H;
        let fits = ((body_h - SEARCH_H) / ROW_H).max(0.0) as usize;
        let at = s.selected.and_then(|id| s.rows.iter().position(|r| r.id == id)).unwrap_or(0);
        let first = at.saturating_sub(fits.saturating_sub(1));
        for (n, r) in s.rows.iter().enumerate().skip(first).take(fits) {
            let ry = top + (n - first) as f32 * ROW_H;
            let chosen = s.selected == Some(r.id);
            text(ctx, 20_000 + n as u64 * 4, &r.name, type_size::MD, Weight::Medium, false, space::LG, ry + 15.0, list_w - space::LG * 2.0);
            text(ctx, 20_001 + n as u64 * 4, &r.line, type_size::SM, Weight::Regular, true, space::LG, ry + 33.0, list_w - space::LG * 2.0);
            // The row's press target goes after its words (pergola.md §2).
            ctx.key(10_000 + n as u64);
            let hit = ctx.add(Node::Rect { rect: Rect::new(0.0, ry, list_w, ROW_H), fill: if chosen { ctx.theme.selection_bg() } else { pergola::Color::TRANSPARENT }, radius: 0.0 });
            let (sc, i) = (send.clone(), r.id);
            ctx.on_click(hit, move || sc(Action::Select(i)));
        }
        ctx.add(Node::Rect { rect: Rect::new(list_w, y, 1.0, body_h), fill: ctx.theme.border_default(), radius: 0.0 });

        let er = Rect::new(list_w + 1.0, y, (w - list_w - 1.0).max(1.0), body_h.max(1.0));
        let x0 = er.x() + space::LG;
        let inner_w = er.w() - 2.0 * space::LG;
        match (&s.editor, &s.card) {
            (Some((b, v, refused)), _) => {
                let bar = 48.0;
                CodeGrid::new(b.clone(), v.clone())
                    .rect(Rect::new(er.x(), er.y(), er.w(), (er.h() - bar).max(1.0)))
                    .size(15.0)
                    .gutter(false)
                    .autofocus(!self.palette.is_open())
                    .render(ctx);
                let by = er.y() + er.h() - bar + 10.0;
                let (ss, sc) = (send.clone(), send.clone());
                Button::primary("Save").lead(phosphor::CHECK).at(x0, by).width(100.0).height(28.0).on_click(move || ss(Action::Save)).render(ctx);
                Button::ghost("Cancel").at(x0 + 110.0, by).width(96.0).height(28.0).on_click(move || sc(Action::CancelEdit)).render(ctx);
                text(ctx, 8301, refused, type_size::SM, Weight::Regular, true, x0 + 220.0, by + 14.0, inner_w - 220.0);
            }
            (None, Some(c)) => {
                ctx.add(Node::Rect { rect: er, fill: ctx.theme.bg_canvas(), radius: 0.0 });
                text(ctx, 8201, &c.name(), type_size::XL, Weight::Semibold, false, x0, er.y() + 36.0, inner_w);
                let mut ly = er.y() + 76.0;
                for (n, (k, val)) in card_lines(c).iter().enumerate() {
                    if ly > er.y() + er.h() - 60.0 {
                        break;
                    }
                    text(ctx, 8400 + n as u64 * 2, k, type_size::SM, Weight::Regular, true, x0, ly, 150.0);
                    text(ctx, 8401 + n as u64 * 2, val, type_size::MD, Weight::Regular, false, x0 + 160.0, ly, inner_w - 160.0);
                    ly += LINE_H;
                }
                let by = er.y() + er.h() - 40.0;
                if s.tab == 0 {
                    let (se, sd) = (send.clone(), send.clone());
                    Button::secondary("Edit").lead(phosphor::PENCIL_SIMPLE).at(x0, by).width(96.0).height(28.0).on_click(move || se(Action::Edit)).render(ctx);
                    Button::ghost("Delete").lead(phosphor::TRASH).at(x0 + 106.0, by).width(100.0).height(28.0).on_click(move || sd(Action::Delete)).render(ctx);
                } else {
                    let sr = send.clone();
                    Button::secondary("Put Back").lead(phosphor::ARROW_COUNTER_CLOCKWISE).at(x0, by).width(120.0).height(28.0).on_click(move || sr(Action::Restore)).render(ctx);
                }
            }
            (None, None) => {
                ctx.add(Node::Rect { rect: er, fill: ctx.theme.bg_canvas(), radius: 0.0 });
                text(ctx, 8201, &s.placeholder, type_size::MD, Weight::Regular, true, x0, er.y() + er.h() / 2.0, inner_w);
            }
        }

        let pal = self.palette.clone();
        let st = send.clone();
        let mut header = HeaderBar::new(w)
            .app_mark(AppMark::new(phosphor::USERS, "Contacts"))
            .capsule_tabs(self.tab.clone(), vec![CapsuleTab::new("Contacts").icon(phosphor::USERS), CapsuleTab::new("Recently Deleted").icon(phosphor::TRASH)])
            .on_tab_change(move |i| st(Action::Tab(i)))
            .on_command_palette(move || pal.open());
        // One accent action a window: New, except while Save is showing.
        if s.editor.is_none() {
            let sn = send.clone();
            header = header.primary_cta(PrimaryCta::new("New", Some(phosphor::PLUS), move || sn(Action::New)).tooltip("New contact  Ctrl+N"));
        }
        header.render(ctx);

        StatusBar::new(Rect::new(0.0, (h - STATUS_BAR_H).max(HEADER_BAR_H), w, STATUS_BAR_H)).status_text(s.status.clone()).render(ctx);

        let s_pal = send;
        CommandPalette::new(self.palette.clone(), &self.palette_entries, w, h, move |a| s_pal(a)).placeholder("Search Contacts commands…").render(ctx);
        if self.picking.get() {
            let id = ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: pergola::Color::TRANSPARENT, radius: 0.0 });
            ctx.slot(id, PICK_SLOT);
        }
    }
}

struct Editing {
    base: Card,
    buffer: Mutable<CodeBuffer>,
    view: Mutable<CodeView>,
    refused: String,
    /// A Save is out: its answer closes the editor.
    saving: bool,
}

/// The window's side of the work. Album is reached only through effects.
pub struct Run {
    pub view: ContactsView,
    rows: Vec<Summary>,
    /// More of the list after the last row loaded.
    more: Option<Id>,
    deleted: Vec<Summary>,
    found: Option<Vec<Summary>>,
    search: String,
    find_seq: u64,
    count: Option<u64>,
    selected: Option<Id>,
    card: Option<Card>,
    editing: Option<Editing>,
    said: String,
}

fn cut(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut c = max;
        while !s.is_char_boundary(c) {
            c -= 1;
        }
        s.truncate(c);
    }
    s
}

fn album(req: Request, why: Why) -> Effect {
    Effect::Album { req, why }
}

impl Run {
    /// A new window's state, and the requests that fill it.
    pub fn new(view: ContactsView) -> (Run, Vec<Effect>) {
        let r = Run { view, rows: Vec::new(), more: None, deleted: Vec::new(), found: None, search: String::new(), find_seq: 0, count: None, selected: None, card: None, editing: None, said: String::new() };
        let first = vec![album(Request::List { after: None, n: 500 }, Why::List { fresh: true }), album(Request::Count, Why::Count)];
        let mut r = r;
        r.settle();
        (r, first)
    }

    fn tab(&self) -> usize {
        self.view.tab.get().min(1)
    }

    fn rows(&self) -> &[Summary] {
        if self.tab() == 1 {
            &self.deleted
        } else if let Some(f) = &self.found {
            f
        } else {
            &self.rows
        }
    }

    fn choose(&mut self, id: Id) -> Vec<Effect> {
        if self.editing.is_some() {
            return Vec::new();
        }
        self.selected = Some(id);
        if self.card.as_ref().is_some_and(|c| c.id == id) {
            return Vec::new();
        }
        self.card = None;
        if self.tab() == 1 {
            // A deleted card isn't readable by id; the row is all there is.
            return Vec::new();
        }
        vec![album(Request::Get { id }, Why::Open { id })]
    }

    fn reload(&self) -> Vec<Effect> {
        let mut v = vec![album(Request::List { after: None, n: 500 }, Why::List { fresh: true }), album(Request::Count, Why::Count)];
        if !self.search.is_empty() {
            v.push(album(Request::Find { text: self.search.clone(), n: 500 }, Why::Find { seq: self.find_seq }));
        }
        if self.tab() == 1 {
            v.push(album(Request::Deleted, Why::Deleted));
        }
        v
    }

    pub fn action(&mut self, a: Action) -> Vec<Effect> {
        let mut out = Vec::new();
        match a {
            Action::Tab(i) if self.editing.is_none() => {
                self.view.tab.set(i.min(1));
                self.selected = None;
                self.card = None;
                if i == 1 {
                    out.push(album(Request::Deleted, Why::Deleted));
                } else if let Some(id) = self.rows().first().map(|r| r.id) {
                    out.extend(self.choose(id));
                }
            }
            Action::Tab(_) => {}
            Action::Select(id) => {
                if self.rows().iter().any(|r| r.id == id) {
                    out.extend(self.choose(id));
                }
            }
            Action::Step(by) => {
                let rows = self.rows().to_vec();
                if !rows.is_empty() && self.editing.is_none() {
                    let at = self.selected.and_then(|s| rows.iter().position(|r| r.id == s));
                    let next = match at {
                        None => 0,
                        Some(i) => i.saturating_add_signed(by).min(rows.len() - 1),
                    };
                    out.extend(self.choose(rows[next].id));
                }
            }
            Action::New if self.editing.is_none() => {
                self.view.tab.set(0);
                self.open_editor(Card::default());
            }
            Action::Edit if self.editing.is_none() && self.tab() == 0 => {
                if let Some(c) = self.card.clone() {
                    self.open_editor(c);
                }
            }
            Action::Save => {
                if let Some(e) = self.editing.as_mut().filter(|e| !e.saving) {
                    let text = e.buffer.read(|b| b.to_string());
                    match crate::edit::parse(&text, &e.base) {
                        Ok(card) => {
                            e.saving = true;
                            e.refused.clear();
                            out.push(album(Request::Put { card }, Why::Save));
                        }
                        Err(bad) => e.refused = format!("Line {}: {}", bad.line, bad.why),
                    }
                }
            }
            Action::CancelEdit => {
                self.editing = None;
            }
            Action::Delete if self.editing.is_none() && self.tab() == 0 => {
                if let Some(c) = self.card.as_ref() {
                    out.push(album(Request::Delete { id: c.id, rev: c.rev }, Why::Delete));
                }
            }
            Action::Restore if self.tab() == 1 => {
                if let Some(id) = self.selected {
                    out.push(album(Request::Restore { id }, Why::Restore));
                }
            }
            Action::Import { keep_both } if !self.view.picking.get() && self.editing.is_none() => {
                out.push(Effect::PickImport { keep_both });
            }
            Action::ExportAll if !self.view.picking.get() => {
                out.push(Effect::PickExport { name: "Contacts.vcf".into(), only: None });
            }
            Action::ExportCard if !self.view.picking.get() && self.tab() == 0 => {
                if let Some(c) = &self.card {
                    out.push(Effect::PickExport { name: crate::export_name(&c.name()), only: Some(c.id) });
                }
            }
            _ => {}
        }
        self.settle();
        out
    }

    fn open_editor(&mut self, base: Card) {
        let buffer = Mutable::with_dirty(CodeBuffer::new(&crate::edit::text(&base)), self.view.dirty.clone());
        let view = Mutable::with_dirty(CodeView::default(), self.view.dirty.clone());
        self.editing = Some(Editing { base, buffer, view, refused: String::new(), saving: false });
    }

    pub fn msg(&mut self, m: Msg) -> Vec<Effect> {
        let mut out = Vec::new();
        match m {
            Msg::Album { why, got } => out.extend(self.answer(why, got)),
            Msg::Imported { added, alike, refused, first_refusal, notes } => {
                let mut s = format!("{added} added");
                if alike > 0 {
                    s.push_str(&format!(", {alike} look like ones you have (left out)"));
                }
                if refused > 0 {
                    s.push_str(&format!(", {refused} not kept ({})", shown(&first_refusal)));
                }
                if let Some((what, n)) = notes.first() {
                    s.push_str(&format!("; left out of the file: {} ({n})", shown(what)));
                }
                self.said = s;
                out.extend(self.reload());
            }
            Msg::ImportFailed(why) => self.said = format!("Not imported: {}", shown(&why)),
            Msg::Exported { name, got } => {
                self.said = match got {
                    Ok(n) => format!("{n} exported to {}", shown(&name)),
                    Err(e) => format!("Not exported: {}", shown(&e)),
                };
            }
            Msg::Picker(why) => self.said = shown(&why),
        }
        self.settle();
        out
    }

    fn answer(&mut self, why: Why, got: Result<Reply, String>) -> Vec<Effect> {
        let mut out = Vec::new();
        let got = match got {
            Ok(Reply::Failed(e)) => Err(e.to_string()),
            g => g,
        };
        match (why, got) {
            (Why::List { fresh }, Ok(Reply::Page { rows, next })) => {
                if fresh {
                    self.rows.clear();
                }
                self.rows.extend(rows);
                self.more = next;
                if let Some(n) = next.filter(|_| self.rows.len() < MAX_SHOWN) {
                    out.push(album(Request::List { after: Some(n), n: 500 }, Why::List { fresh: false }));
                }
                if self.selected.is_none() && self.tab() == 0 && self.found.is_none() {
                    if let Some(id) = self.rows.first().map(|r| r.id) {
                        out.extend(self.choose(id));
                    }
                }
            }
            (Why::Find { seq }, Ok(Reply::Rows(rows))) => {
                if seq == self.find_seq && !self.search.is_empty() {
                    self.found = Some(rows);
                }
            }
            (Why::Open { id }, Ok(Reply::Card(c))) => {
                if self.selected == Some(id) {
                    self.card = Some(c);
                }
            }
            (Why::Save, Ok(Reply::Card(c))) => {
                self.editing = None;
                self.said = "Saved".into();
                self.selected = Some(c.id);
                self.card = Some(c);
                out.extend(self.reload());
            }
            (Why::Save, Err(e)) => {
                if let Some(ed) = self.editing.as_mut() {
                    ed.saving = false;
                    ed.refused = cut(format!("Not saved: {}", shown(&e)), 300);
                }
            }
            (Why::Delete, Ok(Reply::Done)) => {
                self.said = "Moved to Recently deleted".into();
                self.card = None;
                self.selected = None;
                out.extend(self.reload());
            }
            (Why::Deleted, Ok(Reply::Deleted(rows))) => {
                self.deleted = rows.into_iter().map(|(_, s)| s).collect();
            }
            (Why::Restore, Ok(Reply::Card(c))) => {
                self.said = format!("{} put back", c.name());
                self.selected = None;
                out.extend(self.reload());
            }
            (Why::Count, Ok(Reply::Count(n))) => self.count = Some(n),
            (_, Err(e)) => self.said = cut(shown(&e), 300),
            (_, Ok(_)) => self.said = "Album answered something unexpected".into(),
        }
        out
    }

    /// Once a frame: follow the search.
    pub fn tick(&mut self) -> Vec<Effect> {
        let q = cut(self.view.search.read(|t| t.text().trim().to_string()), MAX_SEARCH);
        if q == self.search {
            return Vec::new();
        }
        self.search = q;
        self.find_seq += 1;
        let out = if self.search.is_empty() {
            self.found = None;
            Vec::new()
        } else {
            vec![album(Request::Find { text: self.search.clone(), n: 500 }, Why::Find { seq: self.find_seq })]
        };
        self.settle();
        out
    }

    fn settle(&mut self) {
        let rows = self.rows().to_vec();
        let tab = self.tab();
        let placeholder = if tab == 1 {
            if rows.is_empty() { "Nothing in Recently deleted. Cards stay here 30 days." } else { "Deleted cards can be put back." }
        } else if rows.is_empty() && self.found.is_some() {
            "No card matches."
        } else if rows.is_empty() {
            "No contacts yet. New starts one (Ctrl+N); Import reads a vCard file."
        } else {
            "No card chosen."
        }
        .to_string();
        let mut status = match self.count {
            Some(n) => format!("{n} contact{}", if n == 1 { "" } else { "s" }),
            None => "Reading…".into(),
        };
        if self.more.is_some() && self.rows.len() >= MAX_SHOWN && self.found.is_none() && tab == 0 {
            status.push_str(&format!(" · the first {MAX_SHOWN} listed; search finds the rest"));
        }
        if !self.said.is_empty() {
            status.push_str(&format!(" · {}", self.said));
        }
        let editor = self.editing.as_ref().map(|e| (e.buffer.clone(), e.view.clone(), e.refused.clone()));
        let card = if tab == 1 { None } else { self.card.clone() };
        let selected = self.selected;
        self.view.shown.update(|s| *s = Shown { rows, tab, selected, card, editor, placeholder, status });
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
        let v = ContactsView::new((900.0, 600.0), dirty);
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
