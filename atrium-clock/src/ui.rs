//! Clock's window (clock.md §4): Alarms, Timers, Stopwatch and World as
//! capsule tabs. The window is a view of [`Run`], which lives as long as
//! the process: closing the window hides it, and the alarms and timers go
//! on (§3).

use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use atrium_chrome::{
    truncate_to_width, AppMark, CapsuleTab, CommandPalette, CommandPaletteState, HeaderBar, PaletteEntry,
    PrimaryCta, StatusBar, HEADER_BAR_H, STATUS_BAR_H,
};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use pergola::event::{Event, Key, Modifiers};
use pergola::geom::Rect;
use pergola::node::Node;
use pergola::reactive::Mutable;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, space, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{phosphor, Button, TextField};
use pergola::TextStyle;

use crate::file::{Folder, Found};
use crate::model::{
    city_name, find_zones, hms, offset_words, parse_length, parse_time, Book, Days, Fired, Refused, Stopwatch, Timer, TimerShown, TimerState, Timers,
};

pub const ROW_H: f32 = 56.0;
const BAND_H: f32 = 52.0;
pub const TABS: [&str; 4] = ["Alarms", "Timers", "Stopwatch", "World"];

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Tab(usize),
    /// The tab's own "new": an alarm, a timer, a city.
    New,
    EditAlarm(u32),
    SaveAlarm,
    DeleteAlarm,
    CancelEdit,
    Toggle(u32),
    StartTimer,
    StartRecent(u64),
    PauseTimer(u32),
    AddMinute(u32),
    RemoveTimer(u32),
    /// Space: start or stop the stopwatch.
    StartStop,
    Lap,
    Reset,
    AddCity(String),
    RemoveCity(String),
}

/// What the binary does: ring through Praeco, say a missed alarm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// `snooze`: the alarm's snooze length in minutes, for Praeco's card.
    RingAlarm { id: u32, label: String, due: DateTime<Utc>, snooze: u8 },
    RingTimer { id: u32, name: String },
    Missed { id: u32, label: String, due: DateTime<Utc> },
    /// A timer the `clock` command asked for couldn't start (the window may
    /// be closed, so it is posted as a notice, not only said here).
    TimerRefused { name: String, why: String },
}

/// A row of a list.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub key: String,
    pub big: String,
    pub small: String,
    /// Alarms: on or off. Timers: running.
    pub on: bool,
    pub id: u32,
}

#[derive(Clone, Default, PartialEq)]
pub struct Shown {
    pub tab: usize,
    pub rows: Vec<Row>,
    /// The alarm being edited (0 for a new one).
    pub editing: Option<u32>,
    /// The stopwatch's time, and its laps (newest first) with marks.
    pub watch: String,
    pub running: bool,
    /// World: zones found by the search.
    pub found: Vec<(String, String)>,
    pub recent: Vec<u64>,
    pub status: String,
}

#[derive(Clone)]
pub struct ClockView {
    pub shown: Mutable<Shown>,
    pub size: Mutable<(f32, f32)>,
    pub tab: Mutable<usize>,
    /// The alarm editor's fields, the timer's, the world search.
    pub time: Mutable<TextEdit>,
    pub days: Mutable<TextEdit>,
    pub label: Mutable<TextEdit>,
    pub length: Mutable<TextEdit>,
    pub search: Mutable<TextEdit>,
    pub palette: CommandPaletteState,
    pub palette_entries: Rc<Vec<PaletteEntry<Action>>>,
    pub actions: Arc<Mutex<Vec<Action>>>,
    pub dirty: Arc<AtomicBool>,
}

fn palette_entries() -> Vec<PaletteEntry<Action>> {
    vec![
        PaletteEntry::new("New Alarm", Action::New).category("Alarms").shortcut("Ctrl+N"),
        PaletteEntry::new("Start Timer", Action::StartTimer).category("Timers"),
        PaletteEntry::new("Start or Stop Stopwatch", Action::StartStop).category("Stopwatch").shortcut("Space"),
        PaletteEntry::new("Lap", Action::Lap).category("Stopwatch").shortcut("L"),
        PaletteEntry::new("Reset Stopwatch", Action::Reset).category("Stopwatch"),
        PaletteEntry::new("Show Alarms", Action::Tab(0)).category("View").shortcut("Ctrl+1"),
        PaletteEntry::new("Show Timers", Action::Tab(1)).category("View").shortcut("Ctrl+2"),
        PaletteEntry::new("Show Stopwatch", Action::Tab(2)).category("View").shortcut("Ctrl+3"),
        PaletteEntry::new("Show World", Action::Tab(3)).category("View").shortcut("Ctrl+4"),
    ]
}

fn key_action(key: Key, m: Modifiers, chars: &str, tab: usize) -> Option<Action> {
    let primary = (m.ctrl || m.meta) && !m.alt;
    if primary {
        return Some(match key {
            Key::Char if chars.eq_ignore_ascii_case("n") => Action::New,
            Key::Char => match chars {
                "1" => Action::Tab(0),
                "2" => Action::Tab(1),
                "3" => Action::Tab(2),
                "4" => Action::Tab(3),
                _ => return None,
            },
            _ => return None,
        });
    }
    if tab == 2 && !m.alt && !m.ctrl && !m.meta {
        return match key {
            Key::Char if chars == " " => Some(Action::StartStop),
            Key::Char if chars.eq_ignore_ascii_case("l") => Some(Action::Lap),
            _ => None,
        };
    }
    None
}

impl ClockView {
    pub fn new(size: (f32, f32), dirty: Arc<AtomicBool>) -> ClockView {
        let te = |s: &str| Mutable::with_dirty(TextEdit::new(s), dirty.clone());
        ClockView {
            shown: Mutable::with_dirty(Shown::default(), dirty.clone()),
            size: Mutable::with_dirty(size, dirty.clone()),
            tab: Mutable::with_dirty(0, dirty.clone()),
            time: te(""),
            days: te(""),
            label: te(""),
            length: te(""),
            search: te(""),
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

    /// Keys before the app's own dispatch. A text field with the keys
    /// keeps them: only Ctrl keys and the stopwatch's keys (on its tab,
    /// which has no field) are the window's.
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
        // Start/stop and lap act once a press, not on the key's repeat.
        if *kind == pergola::event::KeyEventKind::Repeat && !(m.ctrl || m.meta) {
            return false;
        }
        if matches!(key, Key::Escape) && self.shown.read(|s| s.editing.is_some()) {
            send(Action::CancelEdit);
            return true;
        }
        match key_action(*key, *m, chars, self.tab.get()) {
            Some(a) => {
                send(a);
                true
            }
            None => false,
        }
    }
}

fn text(ctx: &mut Ctx, key: u64, s: &str, size: f32, weight: Weight, secondary: bool, x: f32, mid_y: f32, max_w: f32) {
    let style = TextStyle { family: font::SANS.into(), size, weight, color: if secondary { ctx.theme.text_secondary() } else { ctx.theme.text_primary() } };
    let s = truncate_to_width(s, &style, max_w.max(0.0));
    let m = Node::measure_text(&s, &style);
    ctx.key(key);
    ctx.add(Node::Text { rect: Rect::new(x, mid_y - m.h / 2.0, m.w, m.h), content: s, style });
}

impl View for ClockView {
    fn render(&self, ctx: &mut Ctx) {
        let (w, h) = self.size.get();
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let s = self.shown.get_cloned();
        let send = self.sender();
        // The body is a content area: canvas, never the window tone (deep teal on light).
        ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: ctx.theme.bg_canvas(), radius: 0.0 });
        let mut y = HEADER_BAR_H + space::SM;
        let x = space::LG;
        let inner = w - 2.0 * space::LG;

        // The tab's band: the alarm editor, the timer's length, the search.
        match s.tab {
            0 if s.editing.is_some() => {
                TextField::new(self.time.clone()).key(8001).placeholder("07:00").at(x, y + 10.0).width(90.0).autofocus(true).render(ctx);
                TextField::new(self.days.clone()).key(8002).placeholder("mon-fri, every, once").at(x + 100.0, y + 10.0).width(170.0).render(ctx);
                TextField::new(self.label.clone()).key(8003).placeholder("Label").at(x + 280.0, y + 10.0).width((inner - 560.0).max(80.0)).render(ctx);
                let (sa, sd, sc) = (send.clone(), send.clone(), send.clone());
                Button::primary("Save").at(w - 270.0, y + 10.0).width(80.0).height(28.0).on_click(move || sa(Action::SaveAlarm)).render(ctx);
                if s.editing != Some(0) {
                    Button::destructive("Delete").at(w - 182.0, y + 10.0).width(80.0).height(28.0).on_click(move || sd(Action::DeleteAlarm)).render(ctx);
                }
                Button::ghost("Cancel").at(w - 94.0, y + 10.0).width(80.0).height(28.0).on_click(move || sc(Action::CancelEdit)).render(ctx);
                y += BAND_H;
            }
            1 => {
                let st = send.clone();
                TextField::new(self.length.clone()).key(8011).placeholder("25m, 1h30m, 5:00").at(x, y + 10.0).width(180.0)
                    .on_submit(move |_| st(Action::StartTimer)).render(ctx);
                let mut bx = x + 196.0;
                for r in &s.recent {
                    let (sr, r) = (send.clone(), *r);
                    Button::secondary(hms(Duration::from_secs(r), false)).at(bx, y + 10.0).width(80.0).height(28.0).on_click(move || sr(Action::StartRecent(r))).render(ctx);
                    bx += 88.0;
                }
                y += BAND_H;
            }
            3 => {
                TextField::new(self.search.clone()).key(8031).placeholder("Add a city: search by city or zone").at(x, y + 10.0).width(inner.min(420.0)).render(ctx);
                y += BAND_H;
                for (n, (zone, words)) in s.found.iter().enumerate() {
                    let (sa, z) = (send.clone(), zone.clone());
                    ctx.key(30_000 + n as u64);
                    let hit = ctx.add(Node::Rect { rect: Rect::new(x, y, inner.min(420.0), 32.0), fill: ctx.theme.bg_surface(), radius: 6.0 });
                    ctx.on_click(hit, move || sa(Action::AddCity(z.clone())));
                    text(ctx, 31_000 + n as u64, words, type_size::MD, Weight::Regular, false, x + space::SM, y + 16.0, inner.min(420.0) - 2.0 * space::SM);
                    y += 34.0;
                }
            }
            _ => {}
        }

        if s.tab == 2 {
            text(ctx, 7201, &s.watch, 56.0, Weight::Medium, false, x, y + 48.0, inner);
            let (s1, s2, s3) = (send.clone(), send.clone(), send.clone());
            let by = y + 96.0;
            if s.running {
                Button::destructive("Stop").at(x, by).width(110.0).height(32.0).on_click(move || s1(Action::StartStop)).render(ctx);
                Button::secondary("Lap").at(x + 120.0, by).width(110.0).height(32.0).on_click(move || s2(Action::Lap)).render(ctx);
            } else {
                Button::secondary("Start").lead(phosphor::PLAY).at(x, by).width(110.0).height(32.0).on_click(move || s1(Action::StartStop)).render(ctx);
                Button::ghost("Reset").at(x + 120.0, by).width(110.0).height(32.0).on_click(move || s3(Action::Reset)).render(ctx);
            }
            y = by + 48.0;
        }

        let bottom = h - STATUS_BAR_H;
        if s.rows.is_empty() {
            if let Some(words) = empty_words(s.tab) {
                text(ctx, 7301, words, type_size::MD, Weight::Regular, true, x, y + ROW_H / 2.0, inner);
            }
        }
        let fits = ((bottom - y) / ROW_H).max(0.0) as usize;
        for (n, r) in s.rows.iter().enumerate().take(fits) {
            let ry = y + n as f32 * ROW_H;
            ctx.key(10_000 + n as u64);
            let hit = ctx.add(Node::Rect { rect: Rect::new(x, ry + 2.0, inner, ROW_H - 4.0), fill: ctx.theme.bg_surface(), radius: 8.0 });
            if s.tab == 0 {
                let (se, id) = (send.clone(), r.id);
                ctx.on_click(hit, move || se(Action::EditAlarm(id)));
            }
            let dim = s.tab == 0 && !r.on;
            text(ctx, 20_000 + n as u64 * 4, &r.big, 24.0, Weight::Medium, dim, x + space::MD, ry + ROW_H / 2.0 - 1.0, 180.0);
            text(ctx, 20_001 + n as u64 * 4, &r.small, type_size::SM, Weight::Regular, true, x + 190.0, ry + ROW_H / 2.0, inner - 420.0);
            let bx = x + inner - 216.0;
            let (sa, sb, id) = (send.clone(), send.clone(), r.id);
            match s.tab {
                0 => {
                    Button::secondary(if r.on { "On" } else { "Off" }).at(x + inner - 92.0, ry + 12.0).width(80.0).height(30.0).on_click(move || sa(Action::Toggle(id))).render(ctx);
                }
                1 => {
                    Button::secondary(if r.on { "Pause" } else { "Resume" }).at(bx, ry + 12.0).width(72.0).height(30.0).on_click(move || sa(Action::PauseTimer(id))).render(ctx);
                    Button::secondary("+1 min").at(bx + 76.0, ry + 12.0).width(68.0).height(30.0).on_click(move || sb(Action::AddMinute(id))).render(ctx);
                    let sc = send.clone();
                    Button::ghost("Remove").at(bx + 148.0, ry + 12.0).width(68.0).height(30.0).on_click(move || sc(Action::RemoveTimer(id))).render(ctx);
                }
                3 => {
                    let k = r.key.clone();
                    Button::ghost("Remove").at(x + inner - 92.0, ry + 12.0).width(80.0).height(30.0).on_click(move || sa(Action::RemoveCity(k.clone()))).render(ctx);
                }
                _ => {}
            }
        }

        let pal = self.palette.clone();
        let (st, sn) = (send.clone(), send.clone());
        let cta = match s.tab {
            0 => Some(("New Alarm", phosphor::PLUS)),
            1 => Some(("Start", phosphor::PLAY)),
            3 => None,
            _ => None,
        };
        let tabs = vec![
            CapsuleTab::new(TABS[0]).icon(phosphor::BELL),
            CapsuleTab::new(TABS[1]).icon(phosphor::PLAY),
            CapsuleTab::new(TABS[2]).icon(phosphor::CLOCK),
            CapsuleTab::new(TABS[3]).icon(phosphor::GLOBE),
        ];
        let mut hb = HeaderBar::new(w)
            .app_mark(AppMark::new(phosphor::CLOCK, "Clock"))
            .capsule_tabs(self.tab.clone(), tabs)
            .on_tab_change(move |i| st(Action::Tab(i)))
            .on_command_palette(move || pal.open());
        if let Some((label, icon)) = cta {
            let tab = s.tab;
            hb = hb.primary_cta(PrimaryCta::new(label, Some(icon), move || sn(if tab == 1 { Action::StartTimer } else { Action::New })));
        }
        hb.render(ctx);

        StatusBar::new(Rect::new(0.0, bottom.max(HEADER_BAR_H), w, STATUS_BAR_H)).status_text(s.status.clone()).render(ctx);
        let s_pal = send;
        CommandPalette::new(self.palette.clone(), &self.palette_entries, w, h, move |a| s_pal(a)).placeholder("Search Clock commands…").render(ctx);
    }
}

/// `Tue 06:30` in `tz`.
pub fn day_time(t: DateTime<Utc>, tz: Tz) -> String {
    t.with_timezone(&tz).format("%a %H:%M").to_string()
}

/// "9 h 12 min", "4 min", "under a minute".
pub fn in_words(d: chrono::Duration) -> String {
    let m = d.num_minutes();
    match m {
        ..=0 => "under a minute".into(),
        1..=59 => format!("{m} min"),
        _ if m % 60 == 0 => format!("{} h", m / 60),
        _ => format!("{} h {} min", m / 60, m % 60),
    }
}

/// The work behind the window, alive with the process.
pub struct Run {
    pub view: ClockView,
    folder: Folder,
    pub book: Book,
    pub timers: Timers,
    pub watch: Stopwatch,
    pub tz: Tz,
    said: String,
    /// Allowed to run in the background (or alarms ring only while the
    /// window is open).
    pub resident: bool,
    plain: bool,
    /// When the time was last looked at, in this process. The file's
    /// `seen_until` is written only when something rings; this keeps the
    /// window between looks exact in between.
    looked: Option<DateTime<Utc>>,
    /// The timers as last written for the command.
    published: Option<Vec<Timer>>,
}

impl Run {
    pub fn new(view: ClockView, folder: Folder, tz: Tz, resident: bool, plain: bool) -> Run {
        let (book, said) = match folder.load() {
            Ok((b, Found::Ok | Found::New)) => (b, String::new()),
            Ok((b, Found::Bad(why))) => (b, format!("Clock's file couldn't be read ({why}); it was kept aside as clock.toml.bad-…")),
            Err(e) => (Book::default(), e.to_string()),
        };
        let mut r = Run { view, folder, book, timers: Timers::default(), watch: Stopwatch::default(), tz, said, resident, plain, looked: None, published: None };
        r.settle(Utc::now(), Instant::now());
        r
    }

    /// The file changed (the `clock` command): read it again. False when
    /// it couldn't be read now, so the caller looks again next time instead
    /// of taking the change as seen.
    pub fn reload(&mut self) -> bool {
        match self.folder.load() {
            Ok((b, Found::Ok)) => {
                self.book = b;
                true
            }
            Ok((b, Found::New)) => {
                self.book = b;
                true
            }
            Ok((b, Found::Bad(why))) => {
                self.book = b;
                self.said = format!("Clock's file couldn't be read ({why}); it was kept aside as clock.toml.bad-…");
                true
            }
            Err(e) => {
                self.said = e.to_string();
                false
            }
        }
    }

    fn edit<T>(&mut self, f: impl FnOnce(&mut Book) -> Result<T, Refused>) -> Option<T> {
        let got = self.folder.edit(|b| f(b).map_err(|e| std::io::Error::other(e.words())));
        match got {
            Ok((t, b)) => {
                self.book = b;
                Some(t)
            }
            Err(e) => {
                self.said = e.to_string();
                None
            }
        }
    }

    /// When the process should look at the time again: at the next alarm
    /// or timer, never more than 60 s away (a wall clock that jumps is
    /// caught within a minute; §5).
    pub fn wake_in(&self, now: DateTime<Utc>, mono: Instant) -> Duration {
        let mut d = Duration::from_secs(60);
        if let Some((_, t)) = self.book.next(now, self.tz) {
            d = d.min((t - now).to_std().unwrap_or(Duration::ZERO));
        }
        if let Some(e) = self.timers.next_end() {
            d = d.min(e.saturating_duration_since(mono));
        }
        d
    }

    /// Look at the time: alarms and timers that are due.
    pub fn tick(&mut self, now: DateTime<Utc>, mono: Instant) -> Vec<Effect> {
        let mut out = Vec::new();
        let file_since = self.book.seen_until.and_then(|s| DateTime::from_timestamp(s, 0));
        let since = self.looked.or(file_since).unwrap_or(now);
        // Only touch the file when something is due.
        let due = self.book.alarms.iter().filter_map(|a| a.next_after(since.min(now) - chrono::Duration::seconds(1), self.tz)).any(|t| t <= now);
        if due {
            let tz = self.tz;
            let fired = match self.folder.edit(|b| {
                // From this process's last look, or the file's if later.
                let from = b.seen_until.and_then(|s| DateTime::from_timestamp(s, 0)).map_or(since, |f| f.max(since));
                b.seen_until = Some(from.timestamp());
                Ok::<_, std::io::Error>(b.check(now, tz))
            }) {
                Ok((f, b)) => {
                    self.book = b;
                    Some(f)
                }
                // The file can't be written: ring anyway, from the book in
                // memory, and say so. A ring is never lost to the disk.
                Err(e) => {
                    self.said = format!("Clock couldn't save its alarms: {e}");
                    self.book.seen_until = Some(since.timestamp());
                    Some(self.book.check(now, tz))
                }
            };
            if let Some(fired) = fired {
                for f in fired {
                    let label = |id| self.book.alarms.iter().find(|a| a.id == id).map(|a| a.label.clone()).unwrap_or_default();
                    let snooze = |id| self.book.alarms.iter().find(|a| a.id == id).map_or(10, |a| a.snooze);
                    out.push(match f {
                        Fired::Ring { id, due } => Effect::RingAlarm { id, label: label(id), due, snooze: snooze(id) },
                        Fired::Missed { id, due } => Effect::Missed { id, label: label(id), due },
                    });
                }
            }
        }
        self.looked = Some(now);
        out.extend(self.take_asked(now, mono));
        for id in self.timers.check(mono) {
            let name = self.timers.list.iter().find(|t| t.id == id).map(|t| t.name.clone()).unwrap_or_default();
            out.push(Effect::RingTimer { id, name });
        }
        self.publish_timers(now, mono);
        self.settle(now, mono);
        out
    }

    /// Start the timers the command asked for, from when it asked: one
    /// whose time passed while Clock was away ends at once.
    fn take_asked(&mut self, now: DateTime<Utc>, mono: Instant) -> Vec<Effect> {
        let mut out = Vec::new();
        if self.book.asked.is_empty() {
            return out;
        }
        let Some(asked) = self.edit(|b| Ok(std::mem::take(&mut b.asked))) else { return out };
        for a in asked {
            let gone = u64::try_from(now.timestamp().saturating_sub(a.at)).unwrap_or(0);
            let left = Duration::from_secs(a.secs.saturating_sub(gone).max(1));
            if let Err(e) = self.timers.start(&a.name, left, mono) {
                self.said = e.words();
                out.push(Effect::TimerRefused { name: a.name, why: e.words() });
            }
        }
        out
    }

    /// Write the timers for `clock timers` when they changed.
    fn publish_timers(&mut self, now: DateTime<Utc>, mono: Instant) {
        if self.published.as_ref() == Some(&self.timers.list) {
            return;
        }
        let shown: Vec<TimerShown> = self
            .timers
            .list
            .iter()
            .map(|t| {
                let left = i64::try_from(t.left(mono).as_secs()).unwrap_or(0);
                let (state, ends) = match t.state {
                    TimerState::Running { .. } => ("running", now.timestamp().saturating_add(left)),
                    TimerState::Paused { .. } => ("paused", left),
                    TimerState::Done => ("done", 0),
                };
                TimerShown { name: t.name.clone(), state: state.into(), ends }
            })
            .collect();
        // A failed write is tried again next time.
        if let Ok(((), b)) = self.folder.edit(|b| {
            b.timers = shown;
            Ok::<_, std::io::Error>(())
        }) {
            self.book = b;
            self.published = Some(self.timers.list.clone());
        }
    }

    pub fn action(&mut self, a: Action, now: DateTime<Utc>, mono: Instant) {
        match a {
            Action::Tab(i) => {
                self.view.tab.set(i.min(3));
                self.shown_edit(None);
            }
            Action::New => match self.view.tab.get() {
                0 => {
                    self.view.time.update(|t| t.set_text("07:00"));
                    self.view.days.update(|t| t.set_text("every"));
                    self.view.label.update(|t| t.set_text(""));
                    self.shown_edit(Some(0));
                }
                1 => self.action(Action::StartTimer, now, mono),
                _ => {}
            },
            Action::EditAlarm(id) => {
                if let Some(al) = self.book.alarms.iter().find(|x| x.id == id).cloned() {
                    self.view.time.update(|t| t.set_text(&format!("{:02}:{:02}", al.hour, al.minute)));
                    self.view.days.update(|t| t.set_text(&al.days.words().to_lowercase().replace(' ', ",")));
                    self.view.label.update(|t| t.set_text(&al.label));
                    self.shown_edit(Some(id));
                }
            }
            Action::SaveAlarm => {
                let editing = self.view.shown.read(|s| s.editing);
                let time = self.view.time.read(|t| t.text().to_string());
                let days = self.view.days.read(|t| t.text().to_string());
                let label = self.view.label.read(|t| t.text().to_string());
                let Some((hh, mm)) = parse_time(time.trim()) else {
                    self.said = Refused::BadTime.words();
                    return self.settle(now, mono);
                };
                let days = match days.trim() {
                    "" => Some(Days::EVERY),
                    d => Days::parse(&d.replace(' ', "")).or_else(|| Days::parse(&d.to_lowercase().replace("every day", "every"))),
                };
                let Some(days) = days else {
                    self.said = "Days are like mon-fri, sat,sun, every or once".into();
                    return self.settle(now, mono);
                };
                let tz = self.tz;
                let ok = match editing {
                    Some(0) => self.edit(|b| b.add_alarm(hh, mm, days, &label, now, tz).map(|_| ())),
                    Some(id) => self.edit(|b| {
                        let a = b.alarm_mut(id)?;
                        a.hour = hh;
                        a.minute = mm;
                        a.days = days;
                        a.label = crate::model::clean(&label);
                        a.on = true;
                        b.arm(id, now, tz)
                    }),
                    None => None,
                };
                if ok.is_some() {
                    self.shown_edit(None);
                    self.said.clear();
                }
            }
            Action::DeleteAlarm => {
                if let Some(id) = self.view.shown.read(|s| s.editing).filter(|&i| i != 0) {
                    if self.edit(|b| b.remove(id)).is_some() {
                        self.shown_edit(None);
                        self.said = "Alarm deleted".into();
                    }
                }
            }
            Action::CancelEdit => self.shown_edit(None),
            Action::Toggle(id) => {
                let on = !self.book.alarms.iter().any(|a| a.id == id && a.on);
                let tz = self.tz;
                self.edit(|b| b.set_on(id, on, now, tz));
            }
            Action::StartTimer => {
                let s = self.view.length.read(|t| t.text().to_string());
                match parse_length(&s) {
                    Some(len) => self.start_timer(len, mono),
                    None => self.said = "A length is like 25m, 1h30m or 5:00".into(),
                }
            }
            Action::StartRecent(secs) => self.start_timer(Duration::from_secs(secs), mono),
            Action::PauseTimer(id) => {
                if let Ok(t) = self.timers.get_mut(id) {
                    match t.state {
                        TimerState::Running { .. } => t.pause(mono),
                        TimerState::Paused { .. } => t.resume(mono),
                        TimerState::Done => {}
                    }
                }
            }
            Action::AddMinute(id) => {
                if let Ok(t) = self.timers.get_mut(id) {
                    t.add_minute(mono);
                }
            }
            Action::RemoveTimer(id) => {
                let _ = self.timers.remove(id);
            }
            Action::StartStop => {
                if self.watch.running() {
                    self.watch.stop(mono)
                } else {
                    self.watch.start(mono)
                }
            }
            Action::Lap => self.watch.lap(mono),
            Action::Reset => {
                if !self.watch.running() {
                    self.watch.reset()
                }
            }
            Action::AddCity(z) => {
                if self.edit(|b| b.add_city(&z).map(|_| ())).is_some() {
                    self.view.search.update(|t| t.set_text(""));
                }
            }
            Action::RemoveCity(z) => {
                self.edit(|b| {
                    b.cities.retain(|c| *c != z);
                    Ok(())
                });
            }
        }
        self.settle(now, mono);
    }

    fn start_timer(&mut self, len: Duration, mono: Instant) {
        let name = String::new();
        match self.timers.start(&name, len, mono) {
            Ok(_) => {
                self.edit(|b| {
                    b.started_timer(len);
                    Ok(())
                });
                self.view.length.update(|t| t.set_text(""));
                self.said.clear();
            }
            Err(e) => self.said = e.words(),
        }
    }

    fn shown_edit(&mut self, e: Option<u32>) {
        self.view.shown.update(|s| s.editing = e);
    }

    /// Bring what the window shows up to date.
    pub fn settle(&mut self, now: DateTime<Utc>, mono: Instant) {
        let tab = self.view.tab.get().min(3);
        let tz = self.tz;
        let rows: Vec<Row> = match tab {
            0 => self
                .book
                .alarms
                .iter()
                .map(|a| {
                    let next = a.next_after(now, tz).map(|t| format!(" · in {}", in_words(t - now))).unwrap_or_default();
                    let label = if a.label.is_empty() { String::new() } else { format!(" · {}", a.label) };
                    Row { key: a.id.to_string(), big: format!("{:02}:{:02}", a.hour, a.minute), small: format!("{}{label}{}", a.days.words(), if a.on { next } else { String::new() }), on: a.on, id: a.id }
                })
                .collect(),
            1 => self
                .timers
                .list
                .iter()
                .map(|t| {
                    let state = match t.state {
                        TimerState::Running { .. } => "running",
                        TimerState::Paused { .. } => "paused",
                        TimerState::Done => "done",
                    };
                    let name = if t.name.is_empty() { hms(t.length, false) } else { t.name.clone() };
                    Row { key: t.id.to_string(), big: hms(t.left(mono), false), small: format!("{name} · {state}"), on: matches!(t.state, TimerState::Running { .. }), id: t.id }
                })
                .collect(),
            2 => {
                let marks = self.watch.marks();
                self.watch
                    .laps
                    .iter()
                    .enumerate()
                    .rev()
                    .map(|(i, l)| {
                        let mark = match marks {
                            Some((f, _)) if f == i => " · fastest",
                            Some((_, s)) if s == i => " · slowest",
                            _ => "",
                        };
                        Row { key: i.to_string(), big: hms(*l, true), small: format!("Lap {}{mark}", i + 1), on: true, id: i as u32 }
                    })
                    .collect()
            }
            _ => self
                .book
                .cities
                .iter()
                .filter_map(|c| c.parse::<Tz>().ok())
                .map(|z| {
                    let there = now.with_timezone(&z);
                    let day = if there.date_naive() != now.with_timezone(&tz).date_naive() { format!("{} · ", there.format("%a")) } else { String::new() };
                    Row { key: z.name().into(), big: there.format("%H:%M").to_string(), small: format!("{} · {day}{}", city_name(z), offset_words(now, tz, z)), on: true, id: 0 }
                })
                .collect(),
        };
        let q = self.view.search.read(|t| t.text().to_string());
        let found = if tab == 3 && q.len() <= 64 {
            find_zones(&q, 6).into_iter().map(|z| (z.name().to_string(), format!("{} ({}) · {}", city_name(z), z.name(), now.with_timezone(&z).format("%H:%M")))).collect()
        } else {
            Vec::new()
        };
        let mut status = match self.book.next(now, tz) {
            Some((_, t)) => format!("Next alarm {}, in {}", day_time(t, tz), in_words(t - now)),
            None => "No alarm on".into(),
        };
        if !self.resident {
            status.push_str(" · Alarms ring only while this window is open");
        }
        if !self.said.is_empty() {
            status.push_str(&format!(" · {}", self.said));
        }
        if self.plain {
            status.push_str(" · Clock's data on this device is not encrypted");
        }
        let (watch, running, recent) = (hms(self.watch.elapsed(mono), true), self.watch.running(), self.book.recent.clone());
        // Marked dirty only when it changed: a dirty view is painted at once,
        // so settling every pass would spin the loop (and a resident app's
        // CPU share).
        let editing = self.view.shown.read(|s| s.editing);
        let new = Shown { tab, rows, editing, watch, running, found, recent, status };
        if self.view.shown.read(|s| *s != new) {
            self.view.shown.set(new);
        }
    }
}

/// The device's time zone: `TZ` if it names an IANA zone, else where
/// `/etc/localtime` points, else UTC.
pub fn device_zone() -> Tz {
    if let Some(z) = std::env::var("TZ").ok().and_then(|z| z.trim_start_matches(':').parse::<Tz>().ok()) {
        return z;
    }
    std::fs::read_link("/etc/localtime")
        .ok()
        .and_then(|p| p.to_str().and_then(|s| s.split("zoneinfo/").nth(1).map(str::to_string)))
        .and_then(|z| z.parse().ok())
        .unwrap_or(chrono_tz::UTC)
}

/// What an empty tab says (the stopwatch tab is never empty).
fn empty_words(tab: usize) -> Option<&'static str> {
    match tab {
        0 => Some("No alarms. New Alarm sets one."),
        1 => Some("No timers. Type a length and Start."),
        3 => Some("No cities. Search for one to add it."),
        _ => None,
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
        let v = ClockView::new((900.0, 600.0), dirty);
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

    /// Settling with nothing changed leaves the view clean: a dirty view
    /// is painted at once, so Clock spun its loop at its CPU cap (VM run).
    #[test]
    fn settling_with_nothing_new_leaves_the_view_clean() {
        let dir = std::env::temp_dir().join(format!("clock-settle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dirty = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let v = ClockView::new((900.0, 600.0), dirty.clone());
        let mut run = Run::new(v, Folder::open(&dir).unwrap(), chrono_tz::UTC, true, false);
        let (now, mono) = (Utc::now(), Instant::now());
        run.settle(now, mono);
        dirty.store(false, Ordering::Release);
        run.settle(now, mono);
        assert!(!dirty.load(Ordering::Acquire), "settle marked an unchanged view dirty");
        run.view.tab.set(3);
        dirty.store(false, Ordering::Release);
        run.settle(now, mono);
        assert!(dirty.load(Ordering::Acquire), "a change isn't shown");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_alarms_tab_says_so() {
        let dirty = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let v = ClockView::new((900.0, 600.0), dirty);
        let (tree, _) = pergola::view::render(&v, pergola::theme::Semantic::LIGHT);
        let said = tree.iter().any(|(_, n)| matches!(n, pergola::node::Node::Text { content, .. } if content == "No alarms. New Alarm sets one."));
        assert!(said, "an empty Alarms tab shows nothing");
    }
}
