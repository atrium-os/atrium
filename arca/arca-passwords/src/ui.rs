//! Passwords' window (docs/spec/passwords.md §5): a searchable list, the
//! chosen item on the right with Show, Edit and Delete, Recently deleted
//! with Put Back, and passkeys. Every Show, site change, Delete and Put Back
//! goes to arcad, which asks the person on Sigillum's sheet first; the
//! window never decides that. Typed passwords aren't taken here yet: New
//! and "New strong password" have Arca make one.

use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use atrium_chrome::{
    truncate_to_width, AppMark, CapsuleTab, CommandPalette, CommandPaletteState, HeaderBar, PaletteEntry,
    PrimaryCta, QuickAccessBar, QuickAction, StatusBar, HEADER_BAR_H, STATUS_BAR_H,
};
use pergola::event::{Event, Key};
use pergola::geom::Rect;
use pergola::node::Node;
use pergola::reactive::Mutable;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, space, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::button::Button;
use pergola::widgets::phosphor;
use pergola::widgets::text_field::TextField;
use pergola::TextStyle;

use crate::{site_from_words, site_words, Book, Entry, Passkey, Secret, Shown, Tab};

pub const ROW_H: f32 = 44.0;
pub const EDIT_H: f32 = 48.0;
const SEARCH_H: f32 = 40.0;

/// What the arcad thread tells the window.
pub enum Msg {
    Listed(Result<(Vec<Entry>, bool), String>),
    DeletedListed(Result<(Vec<Entry>, bool), String>),
    Passkeys(Result<(Vec<Passkey>, bool), String>),
    Revealed { id: [u8; 16], got: Result<Secret, String> },
    /// A change came back: what to say, or why not.
    Done(Result<String, String>),
    /// A link asked to open on this sign-in (a workspace's `arca-pass show`
    /// or `copy`, after the person's press in the Terminal).
    Opened([u8; 16]),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Tab(usize),
    Select([u8; 16]),
    Step(isize),
    Show,
    Hide,
    Delete,
    Restore,
    New,
    Edit,
    Save,
    Cancel,
    ToggleStrong,
    /// What a Copy came to (done in the press itself).
    Copied(Result<(), String>),
}

/// What the binary asks arcad.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Refresh,
    Reveal([u8; 16]),
    Delete([u8; 16]),
    Restore([u8; 16]),
    DeletePasskey([u8; 16]),
    /// `id` None: a new sign-in. `strong`: Arca makes a new password.
    Set { id: Option<[u8; 16]>, site: String, account: String, strong: bool },
}

/// The editor band: a new sign-in or the chosen one.
#[derive(Debug, Clone, PartialEq)]
pub struct Editing {
    pub id: Option<[u8; 16]>,
    pub strong: bool,
}

/// Copy bytes to the clipboard as a sensitive entry (Tabula clears it
/// after 60 s and keeps it from history); called inside the press.
pub type Copier = Arc<dyn Fn(&[u8]) -> Result<(), String> + Send + Sync>;

/// Copy the shown password, inside the press or key that asked: only a
/// password already shown (after Sigillum's sheet) is copied.
fn copy(secret: &Arc<Mutex<Option<OnScreen>>>, copier: &Copier, send: &Arc<dyn Fn(Action) + Send + Sync>) {
    let got = match secret.lock().ok().as_deref().and_then(Option::as_ref) {
        Some(OnScreen::Text(t)) => copier(t.as_bytes()),
        Some(OnScreen::Unshowable) => Err("it isn't text".into()),
        None => Err("show it first".into()),
    };
    send(Action::Copied(got));
}

/// A shown password as the window draws it.
pub enum OnScreen {
    Text(zeroize::Zeroizing<String>),
    /// Not UTF-8: drawn as words, never as replacement characters that
    /// could pass for the password.
    Unshowable,
}

/// What the window draws (no password in here: see [`PasswordsView::secret`]).
#[derive(Clone, Default)]
pub struct Shown2 {
    pub rows: Vec<(String, String, [u8; 16], bool)>,
    pub tab: usize,
    pub selected: Option<[u8; 16]>,
    pub detail: Vec<(String, String)>,
    pub title: String,
    pub can_show: bool,
    pub showing: bool,
    pub editing: Option<Editing>,
    pub note: String,
    pub status: String,
}

#[derive(Clone)]
pub struct PasswordsView {
    pub shown: Mutable<Shown2>,
    /// The shown password's characters for this frame only, or nothing.
    /// Made once when a password is shown and dropped (zeroed) when it
    /// goes; each render copies it into its text node (§11).
    pub secret: Arc<Mutex<Option<OnScreen>>>,
    /// Puts bytes on the clipboard as a sensitive entry, inside a press.
    pub copier: Copier,
    pub size: Mutable<(f32, f32)>,
    pub tab: Mutable<usize>,
    pub search: Mutable<TextEdit>,
    pub site: Mutable<TextEdit>,
    pub account: Mutable<TextEdit>,
    pub palette: CommandPaletteState,
    pub palette_entries: Rc<Vec<PaletteEntry<Action>>>,
    pub actions: Arc<Mutex<Vec<Action>>>,
    pub dirty: Arc<AtomicBool>,
}

fn palette_entries() -> Vec<PaletteEntry<Action>> {
    vec![
        PaletteEntry::new("New Sign-in", Action::New).category("Sign-in").shortcut("Ctrl+N"),
        PaletteEntry::new("Show Password", Action::Show).category("Sign-in").shortcut("Space"),
        PaletteEntry::new("Edit Sign-in", Action::Edit).category("Sign-in").shortcut("Ctrl+E"),
        PaletteEntry::new("Delete…", Action::Delete).category("Sign-in").shortcut("Delete"),
        PaletteEntry::new("Put Back", Action::Restore).category("Sign-in"),
        PaletteEntry::new("Show Sign-ins", Action::Tab(0)).category("View").shortcut("Ctrl+1"),
        PaletteEntry::new("Show Passkeys", Action::Tab(1)).category("View").shortcut("Ctrl+2"),
        PaletteEntry::new("Show Recently Deleted", Action::Tab(2)).category("View").shortcut("Ctrl+3"),
    ]
}

impl PasswordsView {
    pub fn new(size: (f32, f32), dirty: Arc<AtomicBool>, copier: Copier) -> PasswordsView {
        PasswordsView {
            shown: Mutable::with_dirty(Shown2 { note: "Reading…".into(), ..Shown2::default() }, dirty.clone()),
            secret: Arc::new(Mutex::new(None)),
            copier,
            size: Mutable::with_dirty(size, dirty.clone()),
            tab: Mutable::with_dirty(0, dirty.clone()),
            search: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            site: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            account: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            palette: CommandPaletteState::with_dirty(dirty.clone()),
            palette_entries: Rc::new(palette_entries()),
            actions: Arc::new(Mutex::new(Vec::new())),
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
        let primary = (m.ctrl || m.meta) && !m.alt;
        let plain = !m.ctrl && !m.meta && !m.alt;
        let editing = self.shown.get_cloned().editing.is_some();
        if primary && matches!(key, Key::Char) && chars.eq_ignore_ascii_case("c") && self.shown.get_cloned().showing {
            copy(&self.secret, &self.copier, &send);
            return true;
        }
        let a = match key {
            Key::Escape if editing => Action::Cancel,
            Key::Escape => Action::Hide,
            Key::Up if plain && !editing => Action::Step(-1),
            Key::Down if plain && !editing => Action::Step(1),
            Key::Delete if plain && !editing => Action::Delete,
            Key::Char if primary && chars.eq_ignore_ascii_case("n") => Action::New,
            Key::Char if primary && chars.eq_ignore_ascii_case("e") => Action::Edit,
            Key::Char if primary && chars == "1" => Action::Tab(0),
            Key::Char if primary && chars == "2" => Action::Tab(1),
            Key::Char if primary && chars == "3" => Action::Tab(2),
            _ => return false,
        };
        send(a);
        true
    }
}

fn text(ctx: &mut Ctx, key: u64, s: &str, size: f32, weight: Weight, secondary: bool, x: f32, mid_y: f32, max_w: f32) {
    let style = TextStyle { family: font::SANS.into(), size, weight, color: if secondary { ctx.theme.text_secondary() } else { ctx.theme.text_primary() } };
    let s = truncate_to_width(s, &style, max_w.max(0.0));
    let m = Node::measure_text(&s, &style);
    ctx.key(key);
    ctx.add(Node::Text { rect: Rect::new(x, mid_y - m.h / 2.0, m.w, m.h), content: s, style });
}

impl View for PasswordsView {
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

        // The editor band: site, account, and a strong password from Arca.
        if let Some(e) = &s.editing {
            ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, EDIT_H), fill: ctx.theme.bg_surface(), radius: 0.0 });
            let fw = ((w - 4.0 * 110.0 - 6.0 * space::SM) / 2.0).max(120.0);
            let fy = y + 8.0;
            let ss = send.clone();
            TextField::new(self.site.clone()).key(8101).placeholder("Site, e.g. mail.example.com").at(space::SM, fy).width(fw)
                .on_submit(move |_| ss(Action::Save)).render(ctx);
            let sa = send.clone();
            TextField::new(self.account.clone()).key(8102).placeholder("Account").at(space::SM * 2.0 + fw, fy).width(fw)
                .on_submit(move |_| sa(Action::Save)).render(ctx);
            let mut x = space::SM * 3.0 + fw * 2.0;
            let st = send.clone();
            let label = if e.id.is_none() { "Strong password" } else if e.strong { "New password: yes" } else { "New password: no" };
            Button::secondary(label).at(x, fy).width(130.0).height(28.0).active(e.strong).enabled(e.id.is_some())
                .on_click(move || st(Action::ToggleStrong)).render(ctx);
            x += 130.0 + space::SM;
            let sv = send.clone();
            Button::secondary("Save").at(x, fy).width(90.0).height(28.0).on_click(move || sv(Action::Save)).render(ctx);
            x += 90.0 + space::SM;
            let sc = send.clone();
            Button::ghost("Cancel").at(x, fy).width(90.0).height(28.0).on_click(move || sc(Action::Cancel)).render(ctx);
            y += EDIT_H;
        }

        // The list on the left, with the search over it.
        let list_w = (w * 0.45).clamp(240.0, 420.0);
        let body_h = (h - y - STATUS_BAR_H).max(0.0);
        TextField::new(self.search.clone()).key(8001).placeholder("Search").at(space::SM, y + 6.0).width(list_w - space::SM * 2.0).render(ctx);
        let top = y + SEARCH_H;
        if s.rows.is_empty() {
            text(ctx, 9001, &s.note, type_size::SM, Weight::Regular, true, space::LG, top + 24.0, list_w - space::LG * 2.0);
        }
        let fits = ((body_h - SEARCH_H) / ROW_H).max(0.0) as usize;
        let at = s.selected.and_then(|id| s.rows.iter().position(|r| r.2 == id)).unwrap_or(0);
        let first = at.saturating_sub(fits.saturating_sub(1));
        for (n, (site, account, id, reused)) in s.rows.iter().enumerate().skip(first).take(fits) {
            let ry = top + (n - first) as f32 * ROW_H;
            let chosen = s.selected == Some(*id);
            ctx.key(10_000 + n as u64);
            let hit = ctx.add(Node::Rect { rect: Rect::new(0.0, ry, list_w, ROW_H), fill: if chosen { ctx.theme.selection_bg() } else { pergola::Color::TRANSPARENT }, radius: 0.0 });
            let (sc, i) = (send.clone(), *id);
            ctx.on_click(hit, move || sc(Action::Select(i)));
            text(ctx, 20_000 + n as u64 * 4, site, type_size::MD, Weight::Medium, false, space::LG, ry + 14.0, list_w - space::LG * 2.0 - 60.0);
            text(ctx, 20_001 + n as u64 * 4, account, type_size::SM, Weight::Regular, true, space::LG, ry + 31.0, list_w - space::LG * 2.0);
            if *reused {
                text(ctx, 20_002 + n as u64 * 4, "Reused", type_size::SM, Weight::Medium, true, list_w - space::LG - 50.0, ry + 14.0, 50.0);
            }
        }
        ctx.add(Node::Rect { rect: Rect::new(list_w, y, 1.0, body_h), fill: ctx.theme.border_default(), radius: 0.0 });

        // The chosen item.
        let dx = list_w + space::XL;
        let dw = (w - dx - space::XL).max(0.0);
        let mut dy = y + space::XL;
        if !s.title.is_empty() {
            text(ctx, 30_000, &s.title, type_size::LG, Weight::Medium, false, dx, dy + 10.0, dw);
            dy += 36.0;
            for (i, (k, v)) in s.detail.iter().enumerate() {
                text(ctx, 30_010 + i as u64 * 2, k, type_size::SM, Weight::Medium, true, dx, dy + 10.0, 110.0);
                text(ctx, 30_011 + i as u64 * 2, v, type_size::MD, Weight::Regular, false, dx + 120.0, dy + 10.0, dw - 120.0);
                dy += 28.0;
            }
            if s.tab == 0 {
                text(ctx, 30_100, "Password", type_size::SM, Weight::Medium, true, dx, dy + 10.0, 110.0);
                // The password is in this frame's text only while shown;
                // otherwise eight dots, never its length.
                let shown: String = match self.secret.lock().ok().as_deref().and_then(Option::as_ref) {
                    Some(OnScreen::Text(t)) => t.as_str().to_owned(),
                    Some(OnScreen::Unshowable) => "Can't be shown here".into(),
                    None => "••••••••".into(),
                };
                text(ctx, 30_101, &shown, type_size::MD, Weight::Regular, false, dx + 120.0, dy + 10.0, dw - 220.0);
                let sh = send.clone();
                let (label, a) = if s.showing { ("Hide", Action::Hide) } else { ("Show", Action::Show) };
                Button::secondary(label).lead(if s.showing { phosphor::EYE_SLASH } else { phosphor::EYE }).at(dx + dw - 90.0, dy - 4.0).width(90.0).height(28.0)
                    .enabled(s.can_show).on_click(move || sh(a.clone())).render(ctx);
                dy += 44.0;
            }
            let bx = dx;
            match s.tab {
                2 => {
                    let sr = send.clone();
                    Button::secondary("Put Back").lead(phosphor::ARROW_COUNTER_CLOCKWISE).at(bx, dy).width(120.0).height(28.0).on_click(move || sr(Action::Restore)).render(ctx);
                }
                _ => {
                    if s.tab == 0 {
                        let se = send.clone();
                        Button::secondary("Edit").at(bx, dy).width(90.0).height(28.0).enabled(s.editing.is_none()).on_click(move || se(Action::Edit)).render(ctx);
                    }
                    let sd = send.clone();
                    Button::destructive("Delete…").lead(phosphor::TRASH).at(bx + if s.tab == 0 { 100.0 } else { 0.0 }, dy).width(110.0).height(28.0)
                        .on_click(move || sd(Action::Delete)).render(ctx);
                }
            }
        }

        let pal = self.palette.clone();
        let (st, sn) = (send.clone(), send.clone());
        HeaderBar::new(w)
            .app_mark(AppMark::new(phosphor::PASSWORD, "Passwords"))
            .capsule_tabs(self.tab.clone(), vec![CapsuleTab::new("Sign-ins").icon(phosphor::KEY), CapsuleTab::new("Passkeys").icon(phosphor::PASSWORD), CapsuleTab::new("Recently Deleted").icon(phosphor::TRASH)])
            .on_tab_change(move |i| st(Action::Tab(i)))
            .quick_access(QuickAccessBar::new()
                .action(QuickAction::new("Show", phosphor::EYE, "Show the password", {
                    let s2 = send.clone();
                    move || s2(Action::Show)
                }).enabled(s.can_show && !s.showing))
                .action(QuickAction::new("Copy", phosphor::COPY, "Copy the shown password  Ctrl+C (cleared in 60 s)", {
                    let (c_secret, c_copier, c_send) = (self.secret.clone(), self.copier.clone(), send.clone());
                    move || copy(&c_secret, &c_copier, &c_send)
                }).enabled(s.showing)))
            .primary_cta(PrimaryCta::new("New", Some(phosphor::PLUS), move || sn(Action::New)).tooltip("New sign-in  Ctrl+N").enabled(s.editing.is_none()))
            .on_command_palette(move || pal.open())
            .render(ctx);

        StatusBar::new(Rect::new(0.0, (h - STATUS_BAR_H).max(HEADER_BAR_H), w, STATUS_BAR_H))
            .status_text(s.status.clone())
            .render(ctx);

        let s_pal = send;
        CommandPalette::new(self.palette.clone(), &self.palette_entries, w, h, move |a| s_pal(a))
            .placeholder("Search Passwords commands…")
            .render(ctx);
    }
}

fn when(secs: u64) -> String {
    // Days since the epoch as a calendar date (UTC), from Howard Hinnant's
    // civil-from-days.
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

/// The window's side of the work.
pub struct Run {
    pub view: PasswordsView,
    pub book: Book,
    editing: Option<Editing>,
    note: String,
    said: String,
    /// Waiting on arcad for this Show (Sigillum's sheet may be up).
    revealing: Option<[u8; 16]>,
    /// The row whose password `view.secret` holds.
    on_screen: Option<[u8; 16]>,
    /// A sign-in a link asked for, chosen once the list has it.
    wanted: Option<[u8; 16]>,
}

impl Run {
    pub fn new(view: PasswordsView) -> Run {
        Run { view, book: Book::default(), editing: None, note: "Reading…".into(), said: String::new(), revealing: None, on_screen: None, wanted: None }
    }

    fn tab(&self) -> Tab {
        match self.view.tab.get() {
            1 => Tab::Passkeys,
            2 => Tab::Deleted,
            _ => Tab::SignIns,
        }
    }

    pub fn msg(&mut self, m: Msg) -> Vec<Effect> {
        let mut out = Vec::new();
        match m {
            Msg::Listed(Ok((v, cut))) => {
                self.book.entries = v;
                self.book.truncated = cut;
                self.note = "No sign-ins saved.".into();
                if let Some(id) = self.wanted.take() {
                    self.choose(id);
                }
            }
            Msg::Listed(Err(why)) | Msg::DeletedListed(Err(why)) | Msg::Passkeys(Err(why)) => {
                self.book.entries.clear();
                self.book.deleted.clear();
                self.book.passkeys.clear();
                self.book.hide();
                self.note = why;
            }
            Msg::DeletedListed(Ok((v, _))) => self.book.deleted = v,
            Msg::Passkeys(Ok((v, _))) => self.book.passkeys = v,
            Msg::Revealed { id, got } => {
                if self.revealing.take() == Some(id) {
                    match got {
                        // Only if it is still the one chosen.
                        Ok(value) if self.book.selected == Some(id) && self.tab() == Tab::SignIns => {
                            self.book.shown = Some(Shown { id, value, since: Instant::now() });
                        }
                        Ok(_) => {}
                        Err(why) => self.said = format!("Not shown: {why}"),
                    }
                }
            }
            Msg::Opened(id) => {
                // Nothing is shown: the person presses Show or Copy here.
                self.view.tab.set(0);
                self.book.tab = Tab::SignIns;
                self.book.search.clear();
                self.view.search.update(|t| t.set_text(""));
                self.editing = None;
                self.book.hide();
                self.wanted = Some(id);
                out.push(Effect::Refresh);
            }
            Msg::Done(got) => {
                self.said = match got {
                    Ok(words) => words,
                    Err(why) => format!("Not done: {why}"),
                };
                out.push(Effect::Refresh);
            }
        }
        self.settle();
        out
    }

    /// Choose the sign-in a link asked for, if the list has it.
    fn choose(&mut self, id: [u8; 16]) {
        if self.book.entries.iter().any(|e| e.id == id) {
            self.book.selected = Some(id);
            self.said = "Opened from a workspace's request: Show or Copy it here".into();
        } else {
            self.said = "The sign-in a workspace asked about isn't here".into();
        }
    }

    pub fn action(&mut self, a: Action) -> Vec<Effect> {
        let mut out = Vec::new();
        match a {
            Action::Tab(i) => {
                self.view.tab.set(i.min(2));
                self.book.tab = self.tab();
                self.book.selected = None;
                self.book.hide();
                self.editing = None;
            }
            Action::Select(id) => {
                if self.book.rows().iter().any(|r| r.2 == id) {
                    if self.book.selected != Some(id) {
                        self.book.hide();
                    }
                    self.book.selected = Some(id);
                }
            }
            Action::Step(by) => {
                let rows = self.book.rows();
                if !rows.is_empty() {
                    let at = self.book.selected.and_then(|s| rows.iter().position(|r| r.2 == s));
                    let next = match at {
                        None => 0,
                        Some(i) => i.saturating_add_signed(by).min(rows.len() - 1),
                    };
                    self.book.hide();
                    self.book.selected = Some(rows[next].2);
                }
            }
            Action::Show => {
                if let Some(e) = self.book.chosen_entry().filter(|_| self.tab() == Tab::SignIns) {
                    self.revealing = Some(e.id);
                    out.push(Effect::Reveal(e.id));
                }
            }
            Action::Hide => self.book.hide(),
            Action::Delete => match self.tab() {
                Tab::SignIns => out.extend(self.book.chosen_entry().map(|e| Effect::Delete(e.id))),
                Tab::Passkeys => out.extend(self.book.chosen_passkey().map(|p| Effect::DeletePasskey(p.id))),
                Tab::Deleted => {}
            },
            Action::Restore => {
                if self.tab() == Tab::Deleted {
                    out.extend(self.book.chosen_entry().map(|e| Effect::Restore(e.id)));
                }
            }
            Action::New => {
                self.view.tab.set(0);
                self.book.tab = Tab::SignIns;
                self.view.site.set(TextEdit::new(""));
                self.view.account.set(TextEdit::new(""));
                self.editing = Some(Editing { id: None, strong: true });
            }
            Action::Edit => {
                if let Some(e) = self.book.chosen_entry().filter(|_| self.tab() == Tab::SignIns).cloned() {
                    self.view.site.set(TextEdit::new(&site_words(&e.site)));
                    self.view.account.set(TextEdit::new(&e.account));
                    self.editing = Some(Editing { id: Some(e.id), strong: false });
                }
            }
            Action::ToggleStrong => {
                if let Some(e) = self.editing.as_mut().filter(|e| e.id.is_some()) {
                    e.strong = !e.strong;
                }
            }
            Action::Cancel => self.editing = None,
            Action::Copied(got) => {
                self.said = match got {
                    Ok(()) => "Copied; the clipboard lets it go in 60 s".into(),
                    Err(why) => format!("Not copied: {why}"),
                };
            }
            Action::Save => {
                if let Some(e) = self.editing.clone() {
                    let site = self.view.site.get_cloned().text().to_string();
                    let account = self.view.account.get_cloned().text().trim().to_string();
                    if site.trim().is_empty() || account.is_empty() {
                        self.said = "A sign-in needs a site and an account.".into();
                    } else {
                        // Editing a sign-in keeps its own site text, so an
                        // app's id isn't turned into a web address.
                        let site = match e.id.and_then(|id| self.book.entries.iter().find(|x| x.id == id)) {
                            Some(x) if site_words(&x.site) == site.trim() => x.site.clone(),
                            _ => site_from_words(&site),
                        };
                        out.push(Effect::Set { id: e.id, site, account, strong: e.strong || e.id.is_none() });
                        self.editing = None;
                    }
                }
            }
        }
        self.book.keep_selection();
        self.settle();
        out
    }

    /// Once a frame: hide a password shown too long, follow the search.
    pub fn tick(&mut self, now: Instant) {
        let q = self.view.search.get_cloned().text().to_string();
        let changed = q != self.book.search;
        if changed {
            self.book.search = q;
            self.book.keep_selection();
        }
        if self.book.expire(now) || changed {
            self.settle();
        }
    }

    /// The window is hidden, locked or going to sleep: let go of the password.
    pub fn hidden(&mut self) {
        if self.book.shown.is_some() {
            self.book.hide();
            self.settle();
        }
    }

    fn settle(&mut self) {
        let tab = self.view.tab.get();
        let rows = self.book.rows();
        let mut detail = Vec::new();
        let mut title = String::new();
        if let Some(e) = self.book.chosen_entry() {
            title = site_words(&e.site);
            detail.push(("Account".into(), e.account.clone()));
            detail.push(("Saved".into(), when(e.created)));
            detail.push((if tab == 2 { "Deleted" } else { "Changed" }.into(), when(e.updated)));
            if e.app_server {
                detail.push(("Kept by".into(), "An app, for this server".into()));
                detail.push(("Deleting".into(), "signs that app out".into()));
            }
            if e.reused {
                detail.push(("Reused".into(), "another sign-in has it too".into()));
            }
            if e.verify_each_use {
                detail.push(("Asks".into(), "at every use and change".into()));
            }
        } else if let Some(p) = self.book.chosen_passkey() {
            title = p.rp.clone();
            detail.push(("Account".into(), p.account.clone()));
            detail.push(("Saved".into(), when(p.created)));
        }
        let showing = self.book.shown.as_ref().is_some_and(|s| Some(s.id) == self.book.selected);
        let want = self.book.shown.as_ref().filter(|_| showing).map(|s| s.id);
        if want != self.on_screen {
            *self.view.secret.lock().unwrap_or_else(|p| p.into_inner()) = self.book.shown.as_ref().filter(|_| showing).map(|s| match std::str::from_utf8(s.value.as_ref()) {
                Ok(t) => OnScreen::Text(zeroize::Zeroizing::new(t.to_owned())),
                Err(_) => OnScreen::Unshowable,
            });
            self.on_screen = want;
        }
        let n = self.book.entries.len();
        let mut status = match n {
            1 => "1 sign-in".to_string(),
            n => format!("{n} sign-ins"),
        };
        let r = self.book.reused();
        if r > 0 {
            status.push_str(&format!(" · {r} reused"));
        }
        if self.book.truncated {
            status.push_str(" · more not listed");
        }
        if !self.said.is_empty() {
            status.push_str(" · ");
            status.push_str(&self.said);
        }
        let note = match tab {
            1 => "No passkeys saved.".to_string(),
            2 => "Nothing deleted in the last 30 days.".to_string(),
            _ => self.note.clone(),
        };
        self.view.shown.set(Shown2 {
            rows,
            tab,
            selected: self.book.selected,
            detail,
            title,
            can_show: tab == 0 && self.book.chosen_entry().is_some() && self.revealing.is_none(),
            showing,
            editing: self.editing.clone(),
            note,
            status,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The body is a content area: drawn on canvas, so text and keys never
    /// sit on the window tone (deep teal on light), which the display run
    /// caught.
    #[test]
    fn the_body_sits_on_canvas_not_the_window_tone() {
        let dirty = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let v = PasswordsView::new((900.0, 600.0), dirty, std::sync::Arc::new(|_: &[u8]| Ok(())));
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
