//! System Monitor's window (docs/spec/system-monitor.md §4): the Apps tab
//! (a sortable table, Quit, and Force Quit behind a confirm band) and the
//! System tab (the machine's totals). The binary asks portcullisd and reads
//! the sysctls; this part runs headless in the tests.

use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use atrium_chrome::{
    truncate_to_width, AppMark, CapsuleTab, CommandPalette, CommandPaletteState, HeaderBar, PaletteEntry,
    QuickAccessBar, QuickAction, StatusBar, HEADER_BAR_H, STATUS_BAR_H,
};
use pergola::event::{Event, Key, KeyEventKind};
use pergola::geom::Rect;
use pergola::interaction::ScrollKind;
use pergola::node::Node;
use pergola::reactive::Mutable;
use pergola::theme::{font, space, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::button::Button;
use pergola::widgets::phosphor;
use pergola::TextStyle;

use crate::{bytes_words, percent_words, time_words, Column, Machine, Reading, Row, Table};

/// A press's activation token (pergola's clipboard token).
pub type Token = [u8; 16];

pub const ROW_H: f32 = 28.0;
pub const HEAD_H: f32 = 30.0;
pub const ASK_H: f32 = 40.0;

/// What the other threads tell the window.
pub enum Msg {
    Apps(Reading),
    /// Usage was refused or portcullisd isn't there.
    AppsRefused(String),
    Machine(atrium_sysstats::Sample),
    /// What a Quit came to: the app's name, and the answer.
    Quitted { name: String, force: bool, got: Result<(), String> },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Tab(usize),
    SortBy(Column),
    Select(String),
    Step(isize),
    /// Quit the chosen app at once: a click (Quit in the bar) or Enter
    /// (the palette), whose press portcullisd spends.
    Quit(Token),
    /// Open the band that asks before a Quit: Delete is a shortcut, and a
    /// shortcut's press approves nothing, so the band's Enter or button does.
    AskQuit,
    /// Open the band that asks before a Force Quit.
    AskForce,
    /// The band's Quit or Force Quit, with its own press.
    Confirm(Token),
    Cancel,
    Scroll(f32),
}

/// What the binary does for the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Quit { instance: String, name: String, force: bool, activation: Token },
}

/// What the window draws.
#[derive(Clone, Default)]
pub struct Shown {
    pub rows: Vec<Row>,
    pub truncated: bool,
    pub sort: crate::Sort,
    pub selected: Option<String>,
    /// The Force Quit band's words, while it asks.
    pub asking: Option<String>,
    /// The band asks about a Force Quit (else a Quit).
    pub asking_force: bool,
    /// Why there are no rows, when there are none.
    pub note: String,
    pub machine: Machine,
    pub status: String,
    pub right: String,
}

#[derive(Clone)]
pub struct MonitorView {
    pub shown: Mutable<Shown>,
    pub size: Mutable<(f32, f32)>,
    pub tab: Mutable<usize>,
    pub scroll: Mutable<f32>,
    pub palette: CommandPaletteState,
    pub palette_entries: Rc<Vec<PaletteEntry<Action>>>,
    pub actions: Arc<Mutex<Vec<Action>>>,
    pub dirty: Arc<AtomicBool>,
}

fn palette_entries() -> Vec<PaletteEntry<Action>> {
    vec![
        PaletteEntry::new("Quit App…", Action::AskQuit).category("App").shortcut("Delete"),
        PaletteEntry::new("Force Quit App…", Action::AskForce).category("App").shortcut("Shift+Delete"),
        PaletteEntry::new("Show Apps", Action::Tab(0)).category("View").shortcut("Ctrl+1"),
        PaletteEntry::new("Show System", Action::Tab(1)).category("View").shortcut("Ctrl+2"),
        PaletteEntry::new("Sort by CPU", Action::SortBy(Column::Cpu)).category("View"),
        PaletteEntry::new("Sort by Memory", Action::SortBy(Column::Memory)).category("View"),
        PaletteEntry::new("Sort by Name", Action::SortBy(Column::Name)).category("View"),
    ]
}

impl MonitorView {
    pub fn new(size: (f32, f32), dirty: Arc<AtomicBool>) -> MonitorView {
        MonitorView {
            shown: Mutable::with_dirty(Shown { note: "Reading…".into(), ..Shown::default() }, dirty.clone()),
            size: Mutable::with_dirty(size, dirty.clone()),
            tab: Mutable::with_dirty(0, dirty.clone()),
            scroll: Mutable::with_dirty(0.0, dirty.clone()),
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

    /// Keys before the app's own dispatch, with the key's press token.
    pub fn key(&self, ev: &Event, activation: Token) -> bool {
        let send = self.sender();
        if atrium_chrome::palette_trigger_hit(ev) {
            self.palette.toggle();
            return true;
        }
        if self.palette.is_open() {
            if let Some(chosen) = self.palette.handle_key(ev, &self.palette_entries) {
                if let Some(a) = chosen {
                    // A chosen Quit carries the key's press, as a press on the button would.
                    send(if matches!(a, Action::Quit(_)) { Action::Quit(activation) } else { a });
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
        let asking = self.shown.get_cloned().asking.is_some();
        // A held key's repeats carry no press: Enter and Delete act on
        // the key going down only, so a repeat never spends the band.
        let down = matches!(kind, KeyEventKind::Down);
        let a = match key {
            Key::Escape if asking => Action::Cancel,
            Key::Enter if asking && down => Action::Confirm(activation),
            Key::Up if plain => Action::Step(-1),
            Key::Down if plain => Action::Step(1),
            Key::Delete if plain && !m.shift && down => Action::AskQuit,
            Key::Delete if plain && m.shift && down => Action::AskForce,
            Key::Char if primary && chars == "1" => Action::Tab(0),
            Key::Char if primary && chars == "2" => Action::Tab(1),
            _ => return false,
        };
        send(a);
        true
    }

    fn table_rect(&self, asking: bool) -> Rect {
        let (w, h) = self.size.get();
        let top = HEADER_BAR_H + if asking { ASK_H } else { 0.0 };
        Rect::new(0.0, top, w.max(1.0), (h - top - STATUS_BAR_H).max(1.0))
    }

    /// Rows that fit below the column headings.
    pub fn visible_rows(&self) -> usize {
        let r = self.table_rect(self.shown.get_cloned().asking.is_some());
        ((r.h() - HEAD_H).max(0.0) / ROW_H).floor() as usize
    }
}

fn text(ctx: &mut Ctx, key: u64, s: &str, size: f32, weight: Weight, secondary: bool, x: f32, mid_y: f32, max_w: f32, right: bool) {
    let style = TextStyle { family: font::SANS.into(), size, weight, color: if secondary { ctx.theme.text_secondary() } else { ctx.theme.text_primary() } };
    let s = truncate_to_width(s, &style, max_w.max(0.0));
    let m = Node::measure_text(&s, &style);
    let x = if right { x + max_w - m.w } else { x };
    ctx.key(key);
    ctx.add(Node::Text { rect: Rect::new(x, mid_y - m.h / 2.0, m.w, m.h), content: s, style });
}

/// The columns' left edges and widths in a table `w` wide.
pub fn columns(w: f32) -> [(Column, f32, f32); 5] {
    let num = 96.0;
    let persona = 120.0;
    let name = (w - space::LG * 2.0 - persona - num * 3.0).max(80.0);
    let mut x = space::LG;
    Column::ALL.map(|c| {
        let cw = match c {
            Column::Name => name,
            Column::Persona => persona,
            _ => num,
        };
        let at = x;
        x += cw;
        (c, at, cw)
    })
}

impl View for MonitorView {
    fn render(&self, ctx: &mut Ctx) {
        let (w, h) = self.size.get();
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let s = self.shown.get_cloned();
        let send = self.sender();
        let tab = self.tab.get();
        // The body is a content area: canvas, never the window tone (deep teal on light).
        ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: ctx.theme.bg_canvas(), radius: 0.0 });

        // Force Quit asks first, in a band under the header.
        if let Some(name) = &s.asking {
            let y = HEADER_BAR_H;
            ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, ASK_H), fill: ctx.theme.bg_surface(), radius: 0.0 });
            let bw = 110.0;
            text(ctx, 8001, name, type_size::SM, Weight::Regular, false, space::LG, y + ASK_H / 2.0, w - space::LG * 2.0 - 2.0 * (bw + space::XS), false);
            let x = w - space::LG - bw;
            let sc = send.clone();
            Button::ghost("Cancel").at(x, y + 8.0).width(bw).height(24.0).on_click(move || sc(Action::Cancel)).render(ctx);
            let sf = send.clone();
            Button::destructive(if s.asking_force { "Force Quit" } else { "Quit" }).at(x - bw - space::XS, y + 8.0).width(bw).height(24.0)
                .on_click(move || sf(Action::Confirm(pergola::clipboard::current_activation().unwrap_or([0; 16]))))
                .render(ctx);
        }

        let area = self.table_rect(s.asking.is_some());
        if tab == 0 {
            self.render_apps(ctx, &s, area, &send);
        } else {
            render_system(ctx, &s.machine, area);
        }

        let chosen = s.selected.as_ref().and_then(|i| s.rows.iter().find(|r| &r.instance == i)).is_some();
        let (sq, sa) = (send.clone(), send.clone());
        let qa = QuickAccessBar::new()
            .action(QuickAction::new("Quit", phosphor::X, "Quit the app  Delete", move || sq(Action::Quit(pergola::clipboard::current_activation().unwrap_or([0; 16])))).enabled(chosen && tab == 0))
            .action(QuickAction::new("Force Quit", phosphor::PROHIBIT, "Force Quit the app…  Shift+Delete", move || sa(Action::AskForce)).enabled(chosen && tab == 0 && s.asking.is_none()));
        let pal = self.palette.clone();
        let st = send.clone();
        HeaderBar::new(w)
            .app_mark(AppMark::new(phosphor::GAUGE, "System Monitor"))
            .capsule_tabs(self.tab.clone(), vec![CapsuleTab::new("Apps").icon(phosphor::LIST), CapsuleTab::new("System").icon(phosphor::CPU)])
            .on_tab_change(move |i| st(Action::Tab(i)))
            .quick_access(qa)
            .on_command_palette(move || pal.open())
            .render(ctx);

        StatusBar::new(Rect::new(0.0, (h - STATUS_BAR_H).max(HEADER_BAR_H), w, STATUS_BAR_H))
            .status_text(s.status.clone())
            .right_text(s.right.clone())
            .render(ctx);

        let s_pal = send;
        CommandPalette::new(self.palette.clone(), &self.palette_entries, w, h, move |a| s_pal(a))
            .placeholder("Search System Monitor commands…")
            .render(ctx);
    }
}

impl MonitorView {
    fn render_apps(&self, ctx: &mut Ctx, s: &Shown, area: Rect, send: &Arc<dyn Fn(Action) + Send + Sync>) {
        let w = area.w();
        let cols = columns(w);
        // Headings: a press sorts by that column.
        ctx.add(Node::Rect { rect: Rect::new(0.0, area.y(), w, HEAD_H), fill: ctx.theme.bg_surface(), radius: 0.0 });
        for (i, (c, x, cw)) in cols.iter().enumerate() {
            let right = !matches!(c, Column::Name | Column::Persona);
            let mark = if s.sort.by == *c { if s.sort.descending { " ↓" } else { " ↑" } } else { "" };
            let hit = ctx.add(Node::Rect { rect: Rect::new(*x, area.y(), *cw, HEAD_H), fill: pergola::Color::TRANSPARENT, radius: 0.0 });
            let (sc, col) = (send.clone(), *c);
            ctx.on_click(hit, move || sc(Action::SortBy(col)));
            text(ctx, 7000 + i as u64, &format!("{}{mark}", c.title()), type_size::SM, Weight::Medium, true, *x + 4.0, area.y() + HEAD_H / 2.0, *cw - 8.0, right);
        }
        let body = Rect::new(0.0, area.y() + HEAD_H, w, (area.h() - HEAD_H).max(0.0));
        let scroller = ctx.add(Node::Rect { rect: body, fill: pergola::Color::TRANSPARENT, radius: 0.0 });
        let ss = send.clone();
        ctx.on_scroll(scroller, move |i| {
            if let ScrollKind::Wheel { dy, .. } = i.kind {
                ss(Action::Scroll(dy));
            }
        });
        if s.rows.is_empty() {
            text(ctx, 9001, &s.note, type_size::MD, Weight::Regular, true, space::LG, body.y() + body.h() / 2.0, w - space::LG * 2.0, false);
            return;
        }
        let fits = (body.h() / ROW_H).floor() as usize;
        let first = (self.scroll.get().max(0.0) / ROW_H) as usize;
        for (n, row) in s.rows.iter().enumerate().skip(first).take(fits) {
            let y = body.y() + (n - first) as f32 * ROW_H;
            let chosen = s.selected.as_deref() == Some(row.instance.as_str());
            let fill = if chosen { ctx.theme.selection_bg() } else { pergola::Color::TRANSPARENT };
            ctx.key(10_000 + n as u64);
            let hit = ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, ROW_H), fill, radius: 0.0 });
            let (sc, inst) = (send.clone(), row.instance.clone());
            ctx.on_click(hit, move || sc(Action::Select(inst.clone())));
            let cells = [row.name.clone(), row.persona.clone(), percent_words(row.cpu), bytes_words(row.memory), time_words(row.running)];
            for (i, ((c, x, cw), cell)) in cols.iter().zip(cells).enumerate() {
                let right = !matches!(c, Column::Name | Column::Persona);
                text(ctx, 20_000 + n as u64 * 8 + i as u64, &cell, type_size::SM, Weight::Regular, *c == Column::Persona, *x + 4.0, y + ROW_H / 2.0, *cw - 8.0, right);
            }
        }
    }
}

fn render_system(ctx: &mut Ctx, m: &Machine, area: Rect) {
    let x = space::LG;
    let mut y = area.y() + space::LG;
    let line = |ctx: &mut Ctx, key: u64, label: &str, value: String, y: f32| {
        text(ctx, key, label, type_size::SM, Weight::Medium, true, x, y, 140.0, false);
        text(ctx, key + 1, &value, type_size::MD, Weight::Regular, false, x + 150.0, y, area.w() - x - 170.0, false);
    };
    line(ctx, 30_000, "CPU", percent_words(m.cpu), y + 12.0);
    y += 28.0;
    let used = match (m.memory_used, m.memory_total) {
        (Some(u), Some(t)) => format!("{} of {}", bytes_words(Some(u)), bytes_words(Some(t))),
        (None, Some(t)) => format!("{} in all", bytes_words(Some(t))),
        _ => "—".into(),
    };
    line(ctx, 30_010, "Memory", used, y + 12.0);
    y += 28.0;
    line(ctx, 30_020, "Load", m.load.map(|l| format!("{:.2}  {:.2}  {:.2}", l[0], l[1], l[2])).unwrap_or_else(|| "—".into()), y + 12.0);
    y += 28.0;
    line(ctx, 30_030, "Up", time_words(m.uptime), y + 12.0);
    y += 28.0;
    if let Some(b) = m.battery {
        line(ctx, 30_040, "Battery", format!("{b}%"), y + 12.0);
        y += 28.0;
    }
    y += space::MD;
    text(ctx, 30_050, "Cores", type_size::SM, Weight::Medium, true, x, y + 8.0, 140.0, false);
    y += 24.0;
    // One bar per core, as many as fit.
    let bar_w = (area.w() - x * 2.0 - 220.0).max(60.0);
    let room = ((area.y() + area.h() - y) / 22.0).max(0.0) as usize;
    for (i, c) in m.cores.iter().enumerate().take(room) {
        let by = y + i as f32 * 22.0;
        let temp = m.temperatures.get(i).copied().flatten().map(|t| format!("  {t:.0} °C")).unwrap_or_default();
        text(ctx, 31_000 + i as u64 * 4, &format!("{i}"), type_size::SM, Weight::Regular, true, x, by + 8.0, 40.0, false);
        ctx.key(31_001 + i as u64 * 4);
        ctx.add(Node::Rect { rect: Rect::new(x + 48.0, by + 2.0, bar_w, 12.0), fill: ctx.theme.bg_surface(), radius: 3.0 });
        let f = c.unwrap_or(0.0).clamp(0.0, 100.0) / 100.0;
        ctx.key(31_002 + i as u64 * 4);
        ctx.add(Node::Rect { rect: Rect::new(x + 48.0, by + 2.0, (bar_w * f).max(0.0), 12.0), fill: ctx.theme.accent_mark(), radius: 3.0 });
        text(ctx, 31_003 + i as u64 * 4, &format!("{}{temp}", percent_words(*c)), type_size::SM, Weight::Regular, false, x + 56.0 + bar_w, by + 8.0, 140.0, false);
    }
}

/// The window's side of the work.
pub struct Run {
    pub view: MonitorView,
    pub table: Table,
    machine_before: Option<atrium_sysstats::Sample>,
    machine: Machine,
    cores: u32,
    note: String,
    said: String,
    /// The instance the Force Quit band asks about, and what it says.
    asking: Option<Asking>,
}

#[derive(Debug, Clone)]
struct Asking {
    instance: String,
    name: String,
    words: String,
    force: bool,
}

impl Run {
    pub fn new(view: MonitorView, cores: u32) -> Run {
        Run { view, table: Table::default(), machine_before: None, machine: Machine::default(), cores: cores.max(1), note: "Reading…".into(), said: String::new(), asking: None }
    }

    pub fn msg(&mut self, m: Msg) {
        match m {
            Msg::Apps(r) => {
                self.table.read(r, self.cores);
                self.note = "No apps are running.".into();
                // The band names one instance; it goes if that one does.
                if self.asking.as_ref().is_some_and(|a| !self.table.rows.iter().any(|r| r.instance == a.instance)) {
                    self.asking = None;
                }
            }
            Msg::AppsRefused(why) => {
                self.table.rows.clear();
                self.table.selected = None;
                self.asking = None;
                self.note = format!("System Monitor can't see your apps: {why}");
            }
            Msg::Machine(s) => {
                self.machine = Machine::of(self.machine_before.as_ref(), &s);
                self.machine_before = Some(s);
            }
            Msg::Quitted { name, force, got } => {
                let verb = if force { "Force quit" } else { "Quit" };
                self.said = match got {
                    Ok(()) => format!("{verb} {name}."),
                    Err(why) => format!("{name} wasn't quit: {why}"),
                };
            }
        }
        self.settle();
    }

    pub fn action(&mut self, a: Action) -> Vec<Effect> {
        let mut out = Vec::new();
        match a {
            Action::Tab(i) => {
                self.view.tab.set(i.min(1));
                self.asking = None;
            }
            Action::SortBy(c) => self.table.sort_by(c),
            Action::Select(i) => {
                if self.table.rows.iter().any(|r| r.instance == i) {
                    self.table.selected = Some(i);
                    self.asking = None;
                }
            }
            Action::Step(by) => {
                self.table.step(by);
                self.asking = None;
                self.keep_in_view();
            }
            Action::Quit(activation) => {
                if let Some(r) = self.table.chosen().filter(|_| self.view.tab.get() == 0) {
                    out.push(Effect::Quit { instance: r.instance.clone(), name: r.name.clone(), force: false, activation });
                }
                self.asking = None;
            }
            Action::AskQuit | Action::AskForce => {
                let force = matches!(a, Action::AskForce);
                if self.view.tab.get() == 0 {
                    self.asking = self.table.chosen().map(|r| Asking {
                        instance: r.instance.clone(),
                        name: r.name.clone(),
                        words: if force {
                            format!("Force Quit {} ({})? Unsaved changes are lost.", r.name, r.persona)
                        } else {
                            format!("Quit {} ({})?", r.name, r.persona)
                        },
                        force,
                    });
                }
            }
            Action::Confirm(activation) => {
                // Only from the open band, for the instance it named, while
                // that instance is still listed.
                if let Some(a) = self.asking.take() {
                    if self.table.rows.iter().any(|r| r.instance == a.instance) {
                        out.push(Effect::Quit { instance: a.instance, name: a.name, force: a.force, activation });
                    }
                }
            }
            Action::Cancel => self.asking = None,
            Action::Scroll(dy) => {
                let max = (self.table.rows.len().saturating_sub(self.view.visible_rows()) as f32) * ROW_H;
                self.view.scroll.set((self.view.scroll.get() + dy).clamp(0.0, max.max(0.0)));
            }
        }
        self.settle();
        out
    }

    /// Scroll so the chosen row shows.
    fn keep_in_view(&mut self) {
        let Some(sel) = &self.table.selected else { return };
        let Some(at) = self.table.rows.iter().position(|r| &r.instance == sel) else { return };
        let fits = self.view.visible_rows().max(1);
        let first = (self.view.scroll.get() / ROW_H) as usize;
        if at < first {
            self.view.scroll.set(at as f32 * ROW_H);
        } else if at >= first + fits {
            self.view.scroll.set((at + 1 - fits) as f32 * ROW_H);
        }
    }

    fn settle(&mut self) {
        let (cpu, mem) = (self.machine.cpu, self.machine.memory_used);
        let mut status = format!("CPU {}", percent_words(cpu));
        status.push_str(&format!(" · Memory {}", match (mem, self.machine.memory_total) {
            (Some(u), Some(t)) => format!("{} of {}", bytes_words(Some(u)), bytes_words(Some(t))),
            _ => "—".into(),
        }));
        if !self.said.is_empty() {
            status.push_str(" · ");
            status.push_str(&self.said);
        }
        let n = self.table.rows.len();
        let mut right = match n {
            0 => String::new(),
            1 => "1 app".into(),
            n => format!("{n} apps"),
        };
        if self.table.truncated {
            right.push_str(", more not listed");
        }
        let shown = Shown {
            rows: self.table.rows.clone(),
            truncated: self.table.truncated,
            sort: self.table.sort,
            selected: self.table.selected.clone(),
            asking: self.asking.as_ref().map(|a| a.words.clone()),
            asking_force: self.asking.as_ref().is_some_and(|a| a.force),
            note: self.note.clone(),
            machine: self.machine.clone(),
            status,
            right,
        };
        self.view.shown.set(shown);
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
        let v = MonitorView::new((900.0, 600.0), dirty);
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
