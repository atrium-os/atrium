//! contacts-ui: what Contacts draws inside other apps (contacts.md §14),
//! the `contact-picker` sheet and the `contact-field` slot.
//!
//! limend starts it for one embed, through portcullisd's
//! `ExecRoleProvider`, as Contacts' uid in the embedding app's persona,
//! with nothing of Contacts' but Album's read-only socket
//! ([`provide::READ_SOCKET`]). The rules about what leaves are in
//! [`atrium_contacts::provide`]; this is the window around them. The parent
//! gets only `Picked`/`Cancelled` from a picker and `Chosen`/`Left` from a
//! field; keys reach this slot only while it has focus (frescod).
//!
//! Logs only counts: `contacts-ui: picker answered N`, never a name.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use album::card::Card;
use album::wire::{Reply, Request};
use atrium_chrome::truncate_to_width;
use atrium_contacts::provide::{self, suggestions_from, Effect, FieldModel, Picker, Press};
use limen::contacts::{Field, ToChild, ToParent};
use limen::proto::{ChildEvent, EmbedId};
use pergola::event::{Event, Key};
use pergola::geom::Rect;
use pergola::node::Node;
use pergola::reactive::Mutable;
use pergola::theme::{font, space, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::Button;
use pergola::window::StepResult;
use pergola::{App, SizeSpec, TextStyle, Window, WindowDesc};

const TICK: Duration = Duration::from_millis(16);
const PICKER: (u32, u32) = (560, 480);
const FIELD: (u32, u32) = (480, 32);
const ROW_H: f32 = 44.0;

fn die(why: impl std::fmt::Display) -> ! {
    eprintln!("contacts-ui: {why}");
    std::process::exit(1)
}

#[derive(Clone)]
enum Mode {
    Waiting,
    Picker(Picker),
    Field(FieldModel),
}

/// A click, from the view to the loop.
#[derive(Clone, Copy)]
enum Click {
    Row(album::card::Id),
    Done,
    Cancel,
    Suggestion(usize),
}

#[derive(Clone)]
struct Ui {
    mode: Mutable<Mode>,
    size: Mutable<(f32, f32)>,
    clicks: Arc<Mutex<Vec<Click>>>,
    dirty: Arc<AtomicBool>,
}

fn style(size: f32, weight: Weight, color: pergola::Color) -> TextStyle {
    TextStyle { family: font::SANS.into(), size, weight, color }
}

fn line(ctx: &mut Ctx, s: &str, st: TextStyle, x: f32, mid_y: f32, max_w: f32) -> f32 {
    let s = truncate_to_width(&atrium_chrome::visible(s).replace('\n', " "), &st, max_w.max(0.0));
    let m = Node::measure_text(&s, &st);
    ctx.add(Node::Text { rect: Rect::new(x, mid_y - m.h / 2.0, m.w, m.h), content: s, style: st });
    m.w
}

fn field_names(fields: &[Field]) -> String {
    fields.iter().map(|f| match f { Field::Name => "name", Field::Email => "email", Field::Phone => "phone number", Field::Address => "address" })
        .collect::<Vec<_>>().join(", ")
}

impl Ui {
    fn click(&self, c: Click) -> impl Fn() + 'static {
        let (q, d) = (self.clicks.clone(), self.dirty.clone());
        move || {
            if let Ok(mut q) = q.lock() { q.push(c) }
            d.store(true, Ordering::Release);
        }
    }

    fn picker(&self, ctx: &mut Ctx, p: &Picker, w: f32, h: f32) {
        let t = ctx.theme;
        ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: t.bg_elevated(), radius: 0.0 });
        let title = if p.title.is_empty() { "Choose from Contacts" } else { p.title.as_str() };
        line(ctx, title, style(type_size::LG, Weight::Semibold, t.text_primary()), space::LG, 28.0, w - space::LG * 2.0);
        // What leaves, said before anything is chosen.
        let gets = format!("The app gets only each person's name and {}.", field_names(&p.fields));
        line(ctx, &gets, style(type_size::SM, Weight::Regular, t.text_secondary()), space::LG, 52.0, w - space::LG * 2.0);
        let sy = 68.0;
        ctx.add(Node::Rect { rect: Rect::new(space::LG, sy, w - space::LG * 2.0, 32.0), fill: t.bg_surface(), radius: 6.0 });
        let (q, qs) = if p.query.is_empty() { ("Search", true) } else { (p.query.as_str(), false) };
        let qw = line(ctx, q, style(type_size::MD, Weight::Regular, if qs { t.text_tertiary() } else { t.text_primary() }), space::LG + 10.0, sy + 16.0, w - space::LG * 2.0 - 20.0);
        if !qs {
            ctx.add(Node::Rect { rect: Rect::new(space::LG + 11.0 + qw, sy + 7.0, 1.5, 18.0), fill: t.text_primary(), radius: 0.0 });
        }
        let top = sy + 44.0;
        let foot = h - 52.0;
        let fits = ((foot - top) / ROW_H).max(0.0) as usize;
        let first = p.at.saturating_sub(fits.saturating_sub(1));
        if p.rows.is_empty() {
            let none = if p.query.trim().is_empty() { "No contacts in this persona yet." } else { "No one matches." };
            line(ctx, none, style(type_size::MD, Weight::Regular, t.text_secondary()), space::LG, top + 20.0, w);
        }
        for (n, r) in p.rows.iter().enumerate().skip(first).take(fits) {
            let y = top + (n - first) as f32 * ROW_H;
            let chosen = p.chosen.contains(&r.id);
            let fill = if n == p.at { t.bg_surface() } else { t.bg_elevated() };
            let row = ctx.push(Node::Rect { rect: Rect::new(space::SM, y, w - space::SM * 2.0, ROW_H - 2.0), fill, radius: 6.0 });
            ctx.on_click(row, self.click(Click::Row(r.id)));
            let mark = if chosen { "✓" } else { " " };
            line(ctx, mark, style(type_size::MD, Weight::Semibold, t.accent_fill()), space::LG, y + ROW_H / 2.0, 16.0);
            line(ctx, &r.name, style(type_size::MD, Weight::Medium, t.text_primary()), space::LG + 24.0, y + 14.0, w - 80.0);
            line(ctx, &r.line, style(type_size::SM, Weight::Regular, t.text_secondary()), space::LG + 24.0, y + 31.0, w - 80.0);
            ctx.pop();
        }
        if let Some(s) = &p.said {
            line(ctx, s, style(type_size::SM, Weight::Regular, t.text_secondary()), space::LG, foot + 26.0, w - 260.0);
        }
        let by = foot + 12.0;
        Button::ghost("Cancel").at(w - space::LG - 216.0, by).width(100.0).height(28.0).on_click(self.click(Click::Cancel)).render(ctx);
        if p.multiple {
            let label = if p.chosen.is_empty() { "Add".to_string() } else { format!("Add {}", p.chosen.len()) };
            Button::primary(&label).at(w - space::LG - 106.0, by).width(106.0).height(28.0).on_click(self.click(Click::Done)).render(ctx);
        }
    }

    /// One line, always the same size: what is typed, then the suggestion
    /// in the keyboard's place, inline; nothing pops out of the slot.
    fn field(&self, ctx: &mut Ctx, f: &FieldModel, w: f32, h: f32) {
        let t = ctx.theme;
        ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: t.bg_surface(), radius: 6.0 });
        let mid = h / 2.0;
        if f.typed.is_empty() {
            line(ctx, &f.placeholder, style(type_size::MD, Weight::Regular, t.text_tertiary()), 8.0, mid, w - 16.0);
            ctx.add(Node::Rect { rect: Rect::new(8.0, mid - 9.0, 1.5, 18.0), fill: t.text_primary(), radius: 0.0 });
            return;
        }
        let tw = line(ctx, &f.typed, style(type_size::MD, Weight::Regular, t.text_primary()), 8.0, mid, w - 16.0);
        ctx.add(Node::Rect { rect: Rect::new(9.0 + tw, mid - 9.0, 1.5, 18.0), fill: t.text_primary(), radius: 0.0 });
        if let Some(s) = f.suggestions.get(f.at) {
            let count = if f.suggestions.len() > 1 { format!("  {}/{}", f.at + 1, f.suggestions.len()) } else { String::new() };
            let hint = if s.name.is_empty() { format!("  {}{count}", s.value) } else { format!("  {} <{}>{count}", s.name, s.value) };
            let x = 14.0 + tw;
            let hit = ctx.push(Node::Rect { rect: Rect::new(x, 2.0, (w - x - 4.0).max(0.0), h - 4.0), fill: t.bg_surface(), radius: 4.0 });
            ctx.on_click(hit, self.click(Click::Suggestion(f.at)));
            line(ctx, &hint, style(type_size::MD, Weight::Regular, t.text_secondary()), x, mid, w - x - 8.0);
            ctx.pop();
        }
    }
}

impl View for Ui {
    fn render(&self, ctx: &mut Ctx) {
        let (w, h) = self.size.get();
        match self.mode.get_cloned() {
            Mode::Waiting => { ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: ctx.theme.bg_elevated(), radius: 0.0 }); }
            Mode::Picker(p) => self.picker(ctx, &p, w, h),
            Mode::Field(f) => self.field(ctx, &f, w, h),
        }
    }
}

/// A key in the field: what it means, if anything.
fn field_press(key: Key, shift: bool, primary: bool, chars: &str) -> Option<Press> {
    Some(match key {
        Key::Enter => Press::Commit,
        Key::Tab => Press::Tab { back: shift },
        Key::Escape => Press::Escape,
        Key::Backspace => Press::Backspace,
        Key::Up => Press::Up,
        Key::Down => Press::Down,
        _ if !primary && !chars.is_empty() => Press::Type(chars.to_string()),
        _ => return None,
    })
}

enum Job {
    /// The picker's list, search, or the chosen cards.
    Album(Request),
    /// The field's prefix: found names, then their cards.
    Find(Request),
}

enum Done {
    Album(Result<Reply, String>),
    Found { asked: String, cards: Vec<Card> },
}

fn call(req: &Request) -> Result<Reply, String> {
    album::wire::call(std::path::Path::new(provide::READ_SOCKET), req)
}

fn worker(rx: mpsc::Receiver<Job>, tx: mpsc::Sender<Done>, wake: Arc<AtomicBool>) {
    for j in rx {
        let d = match j {
            Job::Album(req) => Done::Album(call(&req)),
            Job::Find(req) => {
                let asked = match &req { Request::Find { text, .. } => text.clone(), _ => String::new() };
                let cards = match call(&req) {
                    Ok(Reply::Rows(rows)) if !rows.is_empty() => {
                        let ids: Vec<_> = rows.iter().map(|r| r.id).collect();
                        album::wire::fetch(&ids, &mut |r| call(r)).unwrap_or_default()
                    }
                    _ => Vec::new(),
                };
                Done::Found { asked, cards }
            }
        };
        if tx.send(d).is_err() { return }
        wake.store(true, Ordering::Release);
    }
}

fn main() {
    let (mut child, fresco) = limen::client::Child::embedded().unwrap_or_else(|e| die(format_args!("no limend channel: {e:?}")));
    let (embed, role): (EmbedId, String) = loop {
        match child.poll(Duration::from_secs(30)) {
            Ok(Some(ChildEvent::Attach { embed, role, .. })) if role == "contact-picker" || role == "contact-field" => break (embed, role),
            Ok(Some(ChildEvent::Attach { role, .. })) => die(format_args!("asked to be {role}")),
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => die("limend never attached us"),
        }
    };
    let is_picker = role == "contact-picker";
    let (w, h) = if is_picker { PICKER } else { FIELD };
    let conn = fresco_client::Connection::wrap(fresco).unwrap_or_else(|e| die(format_args!("frescod: {e}")));
    let desc = WindowDesc {
        hints: fresco_protocol::WindowHints { embed_pending: true, server_decorations: Some(false), ..Default::default() },
        ..WindowDesc::new("Contacts", SizeSpec::Fixed(w, h))
    };
    let mut win = Window::open_on(conn, &desc).unwrap_or_else(|e| die(format_args!("window: {e}")));
    let dirty = Arc::new(AtomicBool::new(true));
    let ui = Ui {
        mode: Mutable::with_dirty(Mode::Waiting, dirty.clone()),
        size: Mutable::with_dirty((win.width, win.height), dirty.clone()),
        clicks: Arc::new(Mutex::new(Vec::new())),
        dirty: dirty.clone(),
    };
    let mut app = App::new_with_flag(ui.clone(), dirty.clone());
    let (job_tx, job_rx) = mpsc::channel::<Job>();
    let (done_tx, done_rx) = mpsc::channel::<Done>();
    let wake = dirty.clone();
    std::thread::spawn(move || worker(job_rx, done_tx, wake));

    let presses: Arc<Mutex<Vec<(Key, bool, bool, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let mut ready = false;
    let started = Instant::now();
    loop {
        let keys = presses.clone();
        let step = win.step_with(&mut app, Some(TICK), |ev| {
            let Some(Event::Key { kind, key, modifiers: m, chars }) = pergola::input::translate(ev) else { return false };
            if kind.pressed() {
                if let Ok(mut q) = keys.lock() { q.push((key, m.shift, (m.ctrl || m.meta) && !m.alt, chars)) }
            }
            true
        });
        match step {
            Ok(StepResult::Closed) | Err(_) => break,
            _ => {}
        }
        if ui.size.get() != (win.width, win.height) { ui.size.set((win.width, win.height)) }
        if !ready {
            if let Some(token) = win.embed_token() {
                ready = true;
                if child.ready(embed, token).is_err() { die("limend refused ready") }
            } else if started.elapsed() > Duration::from_secs(10) {
                die("no embed token from frescod");
            }
        }
        let mut effects = Vec::new();
        loop {
            match child.poll(Duration::from_millis(0)) {
                Ok(Some(ChildEvent::Message { bytes, .. })) => {
                    let Some(m) = ToChild::decode(&bytes) else { continue };
                    let mut mode = ui.mode.get_cloned();
                    match (&mut mode, m) {
                        (Mode::Waiting, ToChild::Pick { fields, multiple, title }) if is_picker => {
                            let (p, first) = Picker::open(fields, multiple, title);
                            effects.extend(first);
                            mode = Mode::Picker(p);
                        }
                        (Mode::Waiting, ToChild::Field { kind, placeholder }) if !is_picker => mode = Mode::Field(FieldModel::new(kind, placeholder)),
                        (Mode::Field(f), m) => f.parent(m),
                        _ => {}
                    }
                    ui.mode.set(mode);
                }
                Ok(Some(ChildEvent::Detaching { .. })) | Err(_) => return,
                Ok(Some(_)) => {}
                Ok(None) => break,
            }
        }
        let typed: Vec<_> = presses.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default();
        let clicks: Vec<_> = ui.clicks.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default();
        let mut mode = ui.mode.get_cloned();
        let before = effects.len();
        match &mut mode {
            Mode::Waiting => {}
            Mode::Picker(p) => {
                for (key, _shift, primary, chars) in typed {
                    effects.extend(match key {
                        Key::Escape => p.cancel(),
                        Key::Up => { p.at = p.at.saturating_sub(1); Vec::new() }
                        Key::Down => { if p.at + 1 < p.rows.len() { p.at += 1 } Vec::new() }
                        Key::Enter if primary || (p.multiple && p.query.is_empty() && !p.chosen.is_empty()) => p.done(),
                        Key::Enter => match p.rows.get(p.at).map(|r| r.id) { Some(id) => p.toggle(id), None => Vec::new() },
                        Key::Backspace => { let mut q = p.query.clone(); q.pop(); p.search(&q) }
                        _ if !primary && !chars.is_empty() && !chars.chars().any(char::is_control) => { let q = format!("{}{chars}", p.query); p.search(&q) }
                        _ => Vec::new(),
                    });
                }
                for c in clicks {
                    effects.extend(match c {
                        Click::Row(id) => p.toggle(id),
                        Click::Done => p.done(),
                        Click::Cancel => p.cancel(),
                        Click::Suggestion(_) => Vec::new(),
                    });
                }
                while let Ok(d) = done_rx.try_recv() {
                    if let Done::Album(got) = d { effects.extend(p.answer(got)) }
                }
            }
            Mode::Field(f) => {
                for (key, shift, primary, chars) in typed {
                    // Ctrl+Enter is the parent's (Mail's Send): what is typed
                    // goes in if whole, then the keys go back to the parent,
                    // where the next Ctrl+Enter is heard with its own press.
                    if key == Key::Enter && primary {
                        effects.extend(f.press(Press::Commit));
                        let id = win.id();
                        if let Err(e) = win.connection().window_focus_parent(id) { eprintln!("contacts-ui: frescod: {e}") }
                        continue;
                    }
                    if let Some(press) = field_press(key, shift, primary, &chars) { effects.extend(f.press(press)) }
                }
                for c in clicks {
                    if let Click::Suggestion(i) = c { effects.extend(f.press(Press::Pick(i))) }
                }
                while let Ok(d) = done_rx.try_recv() {
                    if let Done::Found { asked, cards } = d { f.book(&asked, suggestions_from(&cards, f.kind)) }
                }
                effects.extend(f.tick(Instant::now()));
            }
        }
        if effects.len() != before || !matches!(mode, Mode::Waiting) { ui.mode.set(mode) }
        for e in effects {
            match e {
                Effect::Album(req @ Request::Find { .. }) if !is_picker => { let _ = job_tx.send(Job::Find(req)); }
                Effect::Album(req) => { let _ = job_tx.send(Job::Album(req)); }
                // Tab out: the keys go back to the parent's window, and the
                // parent focuses its next widget (limen.md §6).
                Effect::Emit(ToParent::Left { back }) => {
                    let id = win.id();
                    if let Err(e) = win.connection().window_focus_parent(id) { eprintln!("contacts-ui: frescod: {e}") }
                    if child.focus_out(embed, !back).is_err() { die("limend refused focus out") }
                }
                Effect::Emit(m) => {
                    if let ToParent::Picked { people } = &m { eprintln!("contacts-ui: picker answered {}", people.len()) }
                    if child.emit(embed, m.encode()).is_err() { die("limend refused our answer") }
                }
                Effect::Close => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_keys_mean_what_they_say() {
        assert_eq!(field_press(Key::Tab, true, false, ""), Some(Press::Tab { back: true }));
        assert_eq!(field_press(Key::Char, false, false, "a"), Some(Press::Type("a".into())));
        assert_eq!(field_press(Key::Char, false, true, "v"), None, "Ctrl+V is no typing");
    }
}
