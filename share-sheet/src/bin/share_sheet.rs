//! share-sheet: Limen's `share` provider (docs/spec/share-sheet.md).
//!
//! Runs as `_share`, the uid frescod lets spend `SHARE` presses. Each sheet
//! an app opens gets a window of its own on its own thread, which frescod
//! keeps hidden until limend binds it into the app's sheet slot; there the
//! app can neither draw over it nor read it.
//!
//! Environment (defaults in brackets):
//!   FRESCO_SOCKET               [/atrium/sockets/fresco/fresco.sock]
//!   LIMEN_SOCKET                [/atrium/sockets/limen/limend.sock]
//!   SHARE_FRESCOD_ACTIVATION    [/atrium/sockets/fresco-activation/fresco-activation.sock]
//!   SHARE_APP_REGISTRY          [the launch registry]
//!   SHARE_APPS                  [/var/lib/atrium/apps] installed manifests
//!   SHARE_AUTO_PICK             [unset] tests only: choose this app id
//!                               (`<app>@<persona>` for another persona's
//!                               row) as soon as it is shown, as if pressed
//!   SHARE_SECS                  [unset] exit after this many seconds

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use atrium_chrome::{truncate_to_width, AppMark, APP_MARK_SIZE};
use forum_dock::icons::{self, AppIcon};
use limen::client::Child;
use limen::manifests::{Installed, Target};
use limen::proto::EmbedId;
use pergola::event::{Event as Input, Key, KeyEventKind};
use pergola::geom::Rect;
use pergola::node::Node;
use pergola::theme::{font, radius, space, stroke, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{phosphor, Button, Glyph};
use pergola::window::StepResult;
use pergola::{App, Color, Mutable, SizeSpec, TextStyle, Window, WindowDesc};
use share_sheet::{Event, Sheet};

fn env(k: &str, d: &str) -> String {
    std::env::var(k).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| d.to_string())
}

const W: f32 = 480.0;
const H: f32 = 400.0;
const PAD_X: f32 = 20.0;
const HEADER_TOP: f32 = 12.0;
const HEADER_H: f32 = 62.0;
const LIST_TOP: f32 = HEADER_H + stroke::DEFAULT + 6.0;
const ROW_X: f32 = 12.0;
const ROW_W: f32 = W - 2.0 * ROW_X;
const ROW_H: f32 = 42.0;
const ROW_GAP: f32 = 3.0;
const ROW_STEP: f32 = ROW_H + ROW_GAP;
const FOOTER_LINE_Y: f32 = 346.0;
const CANCEL_W: f32 = 96.0;
const CANCEL_H: f32 = 32.0;
const CANCEL_X: f32 = W - PAD_X - CANCEL_W;
const CANCEL_Y: f32 = 357.0;
const CHIP_H: f32 = 16.0;
const CHIP_PAD_X: f32 = 6.0;

/// From a sheet's thread to the limend thread.
enum FromPane {
    Ready(EmbedId, [u8; 16]),
    /// What was pressed: (app, persona), or None for Cancel.
    Chose(EmbedId, Option<Pick>),
    Gone(EmbedId),
}

/// A row: its app, and the persona it opens in when not the sharer's.
type Pick = (String, Option<String>);

fn pick(t: &Target) -> Pick { (t.app.clone(), t.persona.clone()) }

#[derive(Clone, Default)]
struct Shown {
    title: String,
    from_app: String,
    /// The sharing app's persona and colour, for a person with personas.
    from_persona: Option<(String, Option<String>)>,
    targets: Vec<Target>,
    /// What the person pressed: Some(row), or None for Cancel.
    pressed: Option<Option<Pick>>,
    /// The row picked with the arrow keys. None at first, so an Enter
    /// typed into the app just before the sheet came up chooses nothing.
    selected: Option<usize>,
}

/// The rows the sheet shows.
const ROWS: usize = 6;

impl Shown {
    /// Up, Down, Home, End: move the pick. Enter: choose it. Escape:
    /// cancel. True when the key was the sheet's.
    fn key(&mut self, key: Key) -> bool {
        if self.pressed.is_some() {
            return false;
        }
        let n = self.targets.len().min(ROWS);
        match key {
            Key::Escape => self.pressed = Some(None),
            Key::Enter => match self.selected {
                Some(i) if i < n => self.pressed = Some(Some(pick(&self.targets[i]))),
                _ => return false,
            },
            Key::Down | Key::Up | Key::Home | Key::End if n > 0 => {
                self.selected = Some(match (key, self.selected) {
                    (Key::Home, _) | (Key::Down, None) => 0,
                    (Key::Down, Some(i)) => (i + 1).min(n - 1),
                    (Key::Up, Some(i)) => i.saturating_sub(1),
                    _ => n - 1, // End, or Up from nothing
                });
            }
            _ => return false,
        }
        true
    }
}

struct Pane {
    shown: Mutable<Shown>,
    /// Each target's icon, worked out once.
    marks: Vec<Mark>,
}

/// What a row shows for its app (forum.md §6.1, as the dock does).
enum Mark {
    /// The app's own SVG, as filled paths.
    Vector(Arc<forum_dock::bundle_icon::VectorIcon>),
    Icon(AppIcon),
}

impl Mark {
    fn of(t: &Target) -> Mark {
        match forum_dock::vector_icon(&t.app, t.icon_svg.as_deref()) {
            Some(v) => Mark::Vector(v),
            None => Mark::Icon(icons::for_app(&t.app, &t.name, t.icon.as_deref())),
        }
    }

    /// On a `p`-point plate at (`x`, `y`).
    fn draw(&self, ctx: &mut Ctx, x: f32, y: f32, p: f32) {
        let t = ctx.theme;
        match self {
            Mark::Vector(v) => {
                for f in v.placed(x, y, p) {
                    ctx.add(Node::Fill(Arc::new(f)));
                }
            }
            Mark::Icon(AppIcon::Glyph(g)) => {
                ctx.add(Node::Rect { rect: Rect::new(x, y, p, p), fill: t.bg_surface(), radius: radius::SM });
                let gs = ICON_GLYPH;
                Glyph::new(*g).size(ICON_GLYPH).color(t.text_primary()).at(x + (p - gs) * 0.5, y + (p - gs) * 0.5).emit(ctx);
            }
            Mark::Icon(AppIcon::Letter(l, c)) => {
                ctx.add(Node::Rect { rect: Rect::new(x, y, p, p), fill: *c, radius: radius::SM });
                let st = TextStyle { family: font::SANS.into(), size: type_size::MD, weight: Weight::Semibold, color: t.text_on_accent() };
                let s = l.to_string();
                let m = Node::measure_text(&s, &st);
                ctx.add(Node::Text {
                    rect: Rect::new(x + (p - m.w) * 0.5, y + (p - m.h) * 0.5, m.w, m.h),
                    content: s,
                    style: st,
                });
            }
        }
    }
}

/// A row's icon plate and the glyph on it, in points.
const ICON: f32 = 32.0;
const ICON_GLYPH: f32 = 20.0;

fn style(size: f32, weight: Weight, color: Color) -> TextStyle {
    TextStyle { family: font::SANS.into(), size, weight, color }
}

/// Measured width of a persona chip for `name`.
fn chip_width(name: &str) -> f32 {
    let label = cut(&title(name), 16);
    let st = style(type_size::XS, Weight::Semibold, Color::TRANSPARENT);
    Node::measure_text(&label, &st).w + 2.0 * CHIP_PAD_X
}

/// A persona's chip at (`x`, `y`), in its colour (Personal: plain), as
/// the window frames show it. Returns its width.
fn chip(ctx: &mut Ctx, x: f32, y: f32, name: &str, colour: Option<&str>) -> f32 {
    let t = ctx.theme;
    let label = cut(&title(name), 16);
    let (fill, ink) = match colour.and_then(fresco_protocol::persona::rgb) {
        Some([r, g, b]) => (Color::rgba(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0), t.text_on_accent()),
        None => (t.bg_surface(), t.text_primary()),
    };
    let st = style(type_size::XS, Weight::Semibold, ink);
    let m = Node::measure_text(&label, &st);
    let w = m.w + 2.0 * CHIP_PAD_X;
    ctx.add(Node::Rect { rect: Rect::new(x, y, w, CHIP_H), fill, radius: radius::XS });
    ctx.add(Node::Text {
        rect: Rect::new(x + CHIP_PAD_X, y + (CHIP_H - m.h) * 0.5, m.w, m.h),
        content: label,
        style: st,
    });
    w
}

/// A persona's name as people read it: "work" is "Work".
fn title(name: &str) -> String {
    let mut c = name.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// `s` cut to `max` characters, with an ellipsis.
fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { s.chars().take(max - 1).collect::<String>() + "…" }
}

impl View for Pane {
    fn render(&self, ctx: &mut Ctx) {
        let t = ctx.theme;
        let s = self.shown.get_cloned();
        // §14.2 floating dialog surface: 1 px border_default frame around bg_elevated.
        let root = ctx.push(Node::Rect { rect: Rect::new(0.0, 0.0, W, H), fill: t.border_default(), radius: 0.0 });
        ctx.add(Node::Rect {
            rect: Rect::new(stroke::DEFAULT, stroke::DEFAULT, W - 2.0 * stroke::DEFAULT, H - 2.0 * stroke::DEFAULT),
            fill: t.bg_elevated(),
            radius: 0.0,
        });
        // The keys: frescod gives the sheet those of the window it holds.
        ctx.autofocus(root);
        let keys = self.shown.clone();
        ctx.on_key(root, move |ev| {
            if let Input::Key { kind: KeyEventKind::Down, key, .. } = ev {
                let mut s = keys.get_cloned();
                if s.key(*key) {
                    keys.set(s);
                }
            }
        });

        // Dialog header: Atrium AppMark inline left of "Share …" title + 1 px hairline.
        AppMark::new(phosphor::SHARE_NETWORK, "Share").render_at(ctx, PAD_X, HEADER_TOP);
        let head = if s.title.is_empty() {
            "Share".to_string()
        } else {
            format!("Share “{}”", cut(&s.title, 40))
        };
        let title_st = style(type_size::MD, Weight::Semibold, t.text_primary());
        let title_x = PAD_X + APP_MARK_SIZE + space::XS;
        let title_max_w = (W - PAD_X - title_x).max(24.0);
        let title_shown = truncate_to_width(&head, &title_st, title_max_w);
        let title_m = Node::measure_text(&title_shown, &title_st);
        ctx.add(Node::Text {
            rect: Rect::new(title_x, HEADER_TOP + (APP_MARK_SIZE - title_m.h) * 0.5, title_m.w, title_m.h),
            content: title_shown,
            style: title_st,
        });

        // Who is sharing: the app's registry id, from limend, not from the app.
        let from_st = style(type_size::SM, Weight::Regular, t.text_secondary());
        let from_raw = format!("From {}", cut(&s.from_app, 40));
        let from_chip_reserve = s.from_persona.as_ref().map_or(0.0, |(n, _)| chip_width(n) + space::XS);
        let from_max_w = (W - 2.0 * PAD_X - from_chip_reserve).max(48.0);
        let from_shown = truncate_to_width(&from_raw, &from_st, from_max_w);
        let from_m = Node::measure_text(&from_shown, &from_st);
        let from_y = 39.0;
        ctx.add(Node::Text {
            rect: Rect::new(PAD_X, from_y, from_m.w, from_m.h),
            content: from_shown,
            style: from_st,
        });
        if let Some((name, colour)) = &s.from_persona {
            chip(ctx, PAD_X + from_m.w + space::XS, from_y + (from_m.h - CHIP_H) * 0.5, name, colour.as_deref());
        }
        ctx.add(Node::Rect {
            rect: Rect::new(stroke::DEFAULT, HEADER_H, W - 2.0 * stroke::DEFAULT, stroke::DEFAULT),
            fill: t.border_default(),
            radius: 0.0,
        });

        let mut y = LIST_TOP;
        if s.targets.is_empty() {
            let empty_st = style(type_size::SM, Weight::Regular, t.text_secondary());
            let empty_msg = "No app on this computer takes this.";
            let empty_m = Node::measure_text(empty_msg, &empty_st);
            ctx.add(Node::Text {
                rect: Rect::new(PAD_X, y + 8.0, empty_m.w, empty_m.h),
                content: empty_msg.into(),
                style: empty_st,
            });
        }
        for ((i, target), mark) in s.targets.iter().take(ROWS).enumerate().zip(&self.marks) {
            let row_rect = Rect::new(ROW_X, y, ROW_W, ROW_H);
            // Invariant node structure across hover/press/selection so row NodeIds stay stable.
            let row = ctx.push(Node::Rect { rect: row_rect, fill: Color::TRANSPARENT, radius: radius::MD });
            let picked = s.selected == Some(i);
            let hovered = ctx.is_hovered(row);
            let pressed = ctx.is_pressed(row);
            let row_fill = if picked {
                if pressed {
                    t.state_pressed().over(t.accent_bg())
                } else if hovered {
                    t.state_hover().over(t.accent_bg())
                } else {
                    t.accent_bg()
                }
            } else if pressed {
                t.state_pressed()
            } else if hovered {
                t.state_hover()
            } else {
                Color::TRANSPARENT
            };
            if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(row) {
                *fill = row_fill;
            }
            ctx.add(Node::Rect {
                rect: Rect::new(row_rect.x() + 2.0, row_rect.y() + 6.0, 2.0, row_rect.h() - 12.0),
                fill: if picked { t.accent_mark() } else { Color::TRANSPARENT },
                radius: 1.0,
            });
            let (shown, row_pick) = (self.shown.clone(), pick(target));
            ctx.on_click(row, move || {
                let mut s = shown.get_cloned();
                if s.pressed.is_none() {
                    s.pressed = Some(Some(row_pick.clone()));
                    shown.set(s);
                }
            });
            let icon_x = ROW_X + 12.0;
            mark.draw(ctx, icon_x, y + (ROW_H - ICON) * 0.5, ICON);
            let tx = icon_x + ICON + 12.0;
            let row_right = ROW_X + ROW_W - 12.0;
            let avail_w = (row_right - tx).max(48.0);
            let name_st = style(
                type_size::MD,
                if picked { Weight::Semibold } else { Weight::Medium },
                if picked { t.accent_fg() } else { t.text_primary() },
            );
            let chip_reserve = target.persona.as_deref().map_or(0.0, |q| chip_width(q) + space::XS);
            let name_shown = truncate_to_width(&cut(&target.name, 28), &name_st, (avail_w - chip_reserve).max(32.0));
            let name_m = Node::measure_text(&name_shown, &name_st);
            let name_y = y + 3.0;
            ctx.add(Node::Text {
                rect: Rect::new(tx, name_y, name_m.w, name_m.h),
                content: name_shown,
                style: name_st,
            });
            // Another persona's row says so, in that persona's colour: the
            // item leaves the sharer's persona for it.
            let how = match &target.persona {
                Some(q) => {
                    chip(ctx, tx + name_m.w + space::XS, name_y + (name_m.h - CHIP_H) * 0.5, q, target.colour.as_deref());
                    format!("opens in {} · takes {}", title(q), target.takes.join(", "))
                }
                None => format!("{} · takes {}", cut(&target.app, 32), target.takes.join(", ")),
            };
            let how_st = style(type_size::XS, Weight::Regular, if picked { t.accent_fg() } else { t.text_tertiary() });
            let how_shown = truncate_to_width(&how, &how_st, avail_w);
            let how_m = Node::measure_text(&how_shown, &how_st);
            ctx.add(Node::Text {
                rect: Rect::new(tx, y + 24.0, how_m.w, how_m.h),
                content: how_shown,
                style: how_st,
            });
            ctx.pop();
            y += ROW_STEP;
        }

        // Footer hairline + keyboard hint + real Button::secondary("Cancel").
        ctx.add(Node::Rect {
            rect: Rect::new(stroke::DEFAULT, FOOTER_LINE_Y, W - 2.0 * stroke::DEFAULT, stroke::DEFAULT),
            fill: t.border_default(),
            radius: 0.0,
        });
        if !s.targets.is_empty() {
            let hint_st = style(type_size::XS, Weight::Regular, t.text_tertiary());
            let hint_max_w = (CANCEL_X - PAD_X - space::SM).max(48.0);
            let hint_shown = truncate_to_width("↑ ↓ to pick, Return to share, Esc to cancel", &hint_st, hint_max_w);
            let hint_m = Node::measure_text(&hint_shown, &hint_st);
            ctx.add(Node::Text {
                rect: Rect::new(PAD_X, CANCEL_Y + (CANCEL_H - hint_m.h) * 0.5, hint_m.w, hint_m.h),
                content: hint_shown,
                style: hint_st,
            });
        }
        let shown = self.shown.clone();
        Button::secondary("Cancel")
            .at(CANCEL_X, CANCEL_Y)
            .width(CANCEL_W)
            .height(CANCEL_H)
            .on_click(move || {
                let mut s = shown.get_cloned();
                if s.pressed.is_none() {
                    s.pressed = Some(None);
                    shown.set(s);
                }
            })
            .render(ctx);
        ctx.pop();
    }
}

/// One sheet's window, on its own thread.
fn pane(embed: EmbedId, fresco: String, first: Shown, rx: Receiver<()>, tx: Sender<FromPane>) {
    let desc = WindowDesc {
        hints: fresco_protocol::WindowHints { embed_pending: true, ..Default::default() },
        ..WindowDesc::new("Share", SizeSpec::Fixed(W as u32, H as u32))
    };
    let mut win = match fresco_client::Connection::connect(&fresco).and_then(|c| Window::open_on(c, &desc)) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("share-sheet: {embed}: window: {e}");
            let _ = tx.send(FromPane::Gone(embed));
            return;
        }
    };
    let auto = std::env::var("SHARE_AUTO_PICK").ok().and_then(|a| {
        let want = match a.split_once('@') {
            Some((app, q)) => (app.to_string(), Some(q.to_string())),
            None => (a, None),
        };
        first.targets.iter().map(pick).find(|p| *p == want)
    });
    let dirty = Arc::new(AtomicBool::new(true));
    let marks = first.targets.iter().take(ROWS).map(Mark::of).collect();
    let shown = Mutable::with_dirty(first, dirty.clone());
    let mut app = App::new_with_flag(Pane { shown: shown.clone(), marks }, dirty);
    let _ = win.paint(&mut app);
    let mut ready = false;
    let mut sent = false;
    loop {
        match win.step(&mut app, Some(Duration::from_millis(30))) {
            Ok(StepResult::Closed) | Err(_) => break,
            _ => {}
        }
        if !ready {
            if let Some(token) = win.embed_token() {
                ready = true;
                let _ = tx.send(FromPane::Ready(embed, token));
                if let Some(a) = &auto {
                    eprintln!("share-sheet: {embed}: SHARE_AUTO_PICK {a:?}");
                    let mut s = shown.get_cloned();
                    s.pressed = Some(Some(a.clone()));
                    shown.set(s);
                }
            }
        }
        if !sent {
            if let Some(p) = shown.get_cloned().pressed {
                sent = true;
                let _ = tx.send(FromPane::Chose(embed, p));
            }
        }
        match rx.try_recv() {
            Ok(()) | Err(mpsc::TryRecvError::Disconnected) => break,
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
    let _ = tx.send(FromPane::Gone(embed));
}

fn main() {
    let fresco = env("FRESCO_SOCKET", "/atrium/sockets/fresco/fresco.sock");
    let limen_sock = env("LIMEN_SOCKET", limen::client::DEFAULT_SOCKET);
    let act = env("SHARE_FRESCOD_ACTIVATION", "/atrium/sockets/fresco-activation/fresco-activation.sock");
    let registry = env("SHARE_APP_REGISTRY", portcullis_peer::DEFAULT_REGISTRY);
    let apps = env("SHARE_APPS", limen::manifests::APPS_DIR);
    let until = std::env::var("SHARE_SECS").ok().and_then(|s| s.parse::<u64>().ok()).map(|s| Instant::now() + Duration::from_secs(s));
    loop {
        let child = match Child::provider(&limen_sock, "share") {
            Ok(c) => c,
            Err(e) => {
                eprintln!("share-sheet: limend at {limen_sock}: {e:?}; again in 5 s");
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
        };
        eprintln!("share-sheet: providing share");
        let mut sheet = Sheet::new(child, Box::new(tabula::gate::Frescod::new(&act)), Installed::at(&apps), share_sheet::registry_person(registry.clone()))
            .with_personas(share_sheet::registry_persona(registry.clone()));
        let (tx, rx) = mpsc::channel::<FromPane>();
        let mut panes: HashMap<EmbedId, Sender<()>> = HashMap::new();
        loop {
            match sheet.poll(Duration::from_millis(20)) {
                Ok(Some(Event::Show { embed, title, from_app, from_persona, targets })) => {
                    let (ptx, prx) = mpsc::channel();
                    panes.insert(embed, ptx);
                    let (f, t) = (fresco.clone(), tx.clone());
                    let first = Shown { title, from_app, from_persona, targets, pressed: None, selected: None };
                    std::thread::spawn(move || pane(embed, f, first, prx, t));
                }
                Ok(Some(Event::Close { embed })) => {
                    if let Some(p) = panes.remove(&embed) {
                        let _ = p.send(());
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    eprintln!("share-sheet: limend went ({e:?})");
                    break;
                }
            }
            while let Ok(m) = rx.try_recv() {
                match m {
                    FromPane::Ready(embed, token) => {
                        if let Err(e) = sheet.ready(embed, token) {
                            eprintln!("share-sheet: {embed}: ready: {e:?}");
                        }
                    }
                    FromPane::Chose(embed, None) => sheet.cancelled(embed),
                    FromPane::Chose(embed, Some((app, persona))) => {
                        if let Err(why) = sheet.chose(embed, &app, persona.as_deref()) {
                            eprintln!("share-sheet: {embed}: {why}");
                            sheet.cancelled(embed);
                        }
                    }
                    // The window went first: the app hears it was cancelled.
                    FromPane::Gone(embed) => {
                        panes.remove(&embed);
                        sheet.cancelled(embed);
                    }
                }
            }
            if until.is_some_and(|u| Instant::now() >= u) {
                return;
            }
        }
        for (_, p) in panes.drain() {
            let _ = p.send(());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use pergola::event::Modifiers;
    use pergola::geom::Point;
    use pergola::node::NodeTree;
    use pergola::theme::Semantic;

    fn shown(n: usize) -> Shown {
        let targets = (0..n).map(|i| Target { app: format!("org.t.{i}"), name: format!("T{i}"), takes: vec![], icon: None, icon_svg: None, persona: None, colour: None }).collect();
        Shown { targets, ..Default::default() }
    }

    fn sample_shown() -> Shown {
        let targets = vec![
            Target { app: "org.example.mail".into(), name: "Mail".into(), takes: vec!["text/plain".into()], icon: Some("mail".into()), icon_svg: None, persona: None, colour: None },
            Target { app: "org.example.notes".into(), name: "Notes".into(), takes: vec!["text/plain".into()], icon: None, icon_svg: None, persona: None, colour: None },
            Target { app: "org.example.photos".into(), name: "Photos".into(), takes: vec!["image/png".into()], icon: None, icon_svg: None, persona: Some("work".into()), colour: Some("blue".into()) },
            Target { app: "org.example.scraps".into(), name: "Scraps".into(), takes: vec!["text/*".into()], icon: None, icon_svg: None, persona: Some("personal".into()), colour: None },
            Target { app: "org.example.archive".into(), name: "Archive".into(), takes: vec!["*/*".into()], icon: None, icon_svg: None, persona: Some("lab".into()), colour: Some("green".into()) },
            Target { app: "org.example.extra".into(), name: "Extra Target App".into(), takes: vec!["text/plain".into()], icon: None, icon_svg: None, persona: None, colour: None },
        ];
        Shown {
            title: "Lake at dawn".into(),
            from_app: "org.example.writer".into(),
            from_persona: Some(("work".into(), Some("blue".into()))),
            targets,
            pressed: None,
            selected: None,
        }
    }

    fn headless_pane(first: Shown, theme: Semantic) -> (App<Pane>, Mutable<Shown>) {
        let dirty = Arc::new(AtomicBool::new(true));
        let marks = first.targets.iter().take(ROWS).map(Mark::of).collect();
        let shown = Mutable::with_dirty(first, dirty.clone());
        let mut app = App::new_with_flag(Pane { shown: shown.clone(), marks }, dirty).with_theme(theme);
        app.tick();
        (app, shown)
    }

    fn approx_color(a: Color, b: Color) -> bool {
        (a.r - b.r).abs() < 0.005
            && (a.g - b.g).abs() < 0.005
            && (a.b - b.b).abs() < 0.005
            && (a.a - b.a).abs() < 0.005
    }

    fn assert_atlas_budget(tree: &NodeTree, context: &str) {
        let mut pages: BTreeSet<(String, i32)> = BTreeSet::new();
        for (_, node) in tree.iter() {
            if let Node::Text { style, content, .. } = node {
                let sz_q = (style.size * 10.0).round() as i32;
                match style.family.as_str() {
                    font::ICONS => assert!(
                        matches!(sz_q, 140 | 160 | 200),
                        "{context}: ICONS text {content:?} uses unpinned size {}",
                        style.size
                    ),
                    font::SANS => assert!(
                        matches!(sz_q, 110 | 130 | 150),
                        "{context}: SANS text {content:?} uses unpinned size {}",
                        style.size
                    ),
                    font::MONO => assert_eq!(
                        sz_q, 130,
                        "{context}: MONO text {content:?} uses unpinned size {}",
                        style.size
                    ),
                    other => panic!("{context}: unexpected font family {other:?}"),
                }
                pages.insert((style.family.clone(), sz_q));
            }
        }
        assert!(pages.len() <= 7, "{context}: exceeded 7 atlas pages: {pages:?}");
    }

    fn count_accent_fill(tree: &NodeTree, theme: Semantic) -> usize {
        let accent = theme.accent_fill();
        tree.iter()
            .filter(|(_, n)| matches!(n, Node::Rect { fill, rect, .. } if rect.w() > 0.0 && rect.h() > 0.0 && approx_color(*fill, accent)))
            .count()
    }

    fn send_key(app: &mut App<Pane>, key: Key) {
        app.handle_event(Input::Key {
            kind: KeyEventKind::Down,
            key,
            modifiers: Modifiers::default(),
            chars: String::new(),
        });
        app.tick();
    }

    fn click_at(app: &mut App<Pane>, x: f32, y: f32) {
        app.handle_event(Input::PointerDown { at: Point::new(x, y) });
        app.handle_event(Input::PointerUp { at: Point::new(x, y) });
        app.tick();
    }

    #[test]
    fn keys_pick_choose_and_cancel() {
        // Enter before any pick chooses nothing: a key typed into the app.
        let mut s = shown(3);
        assert!(!s.key(Key::Enter));
        assert_eq!(s.pressed, None);
        assert!(s.key(Key::Down));
        assert!(s.key(Key::Down));
        assert!(s.key(Key::Down));
        assert_eq!(s.selected, Some(2), "stops at the last");
        assert!(s.key(Key::Up));
        assert!(s.key(Key::Enter));
        let one = Some(Some(("org.t.1".to_string(), None)));
        assert_eq!(s.pressed, one);
        assert!(!s.key(Key::Escape), "once chosen, nothing more");
        assert_eq!(s.pressed, one);

        let mut s = shown(2);
        assert!(s.key(Key::Up));
        assert_eq!(s.selected, Some(1), "Up from nothing is the last");
        assert!(s.key(Key::Escape));
        assert_eq!(s.pressed, Some(None));

        // No targets: arrows do nothing, Escape still cancels.
        let mut s = shown(0);
        assert!(!s.key(Key::Down));
        assert!(!s.key(Key::Enter));
        assert!(s.key(Key::Escape));
        // Only the rows shown can be picked.
        let mut s = shown(9);
        assert!(s.key(Key::End));
        assert_eq!(s.selected, Some(ROWS - 1));
    }

    #[test]
    fn pane_renders_app_mark_header_hairline_secondary_cancel_and_semantic_tokens() {
        let theme = Semantic::LIGHT;
        let (mut app, shown) = headless_pane(sample_shown(), theme);
        let tree = app.tree();

        // 1. AppMark(phosphor::SHARE_NETWORK) inline left of "Share …" title.
        let share_icon = phosphor::SHARE_NETWORK.to_string();
        let mark_glyph = tree.iter().find_map(|(_, n)| match n {
            Node::Text { rect, content, style } if content == &share_icon && style.family == font::ICONS => Some((*rect, style.clone())),
            _ => None,
        }).expect("AppMark SHARE_NETWORK glyph missing");
        assert!((mark_glyph.1.size - 14.0).abs() < 0.01);
        assert!(approx_color(mark_glyph.1.color, theme.brand_fg()));

        let title_rect = tree.iter().find_map(|(_, n)| match n {
            Node::Text { rect, content, .. } if content.starts_with("Share “Lake at dawn") => Some(*rect),
            _ => None,
        }).expect("Share title missing");
        assert!(
            mark_glyph.0.x() < title_rect.x(),
            "AppMark ({}) must sit inline left of title ({})",
            mark_glyph.0.x(),
            title_rect.x()
        );
        assert!(tree.iter().any(|(_, n)| matches!(n, Node::Rect { fill, rect, .. } if approx_color(*fill, theme.brand_bg()) && (rect.w() - (APP_MARK_SIZE - 2.0)).abs() < 0.5)));

        // 2. Clean 1 px border_default header hairline below header and above rows.
        let has_header_hairline = tree.iter().any(|(_, n)| matches!(
            n,
            Node::Rect { rect, fill, .. }
            if (rect.y() - HEADER_H).abs() < 0.5
                && (rect.h() - stroke::DEFAULT).abs() < 0.1
                && rect.w() >= W - 4.0
                && approx_color(*fill, theme.border_default())
        ));
        assert!(has_header_hairline, "1 px border_default header hairline missing");

        // 3. Zero raw pure-white Color::rgba(1, 1, 1, 1) text; letter tiles and
        //    coloured persona chips use semantic text_on_accent() while preserving
        //    fresco_protocol::persona::rgb chip fill.
        let raw_white = Color::rgba(1.0, 1.0, 1.0, 1.0);
        for (_, n) in tree.iter() {
            if let Node::Text { style, content, .. } = n {
                assert!(
                    !approx_color(style.color, raw_white),
                    "raw Color::rgba(1,1,1,1) found on text {content:?}"
                );
            }
        }
        let work_chip_text = tree.iter().filter(|(_, n)| matches!(
            n,
            Node::Text { content, style, .. } if content == "Work" && approx_color(style.color, theme.text_on_accent())
        )).count();
        assert!(work_chip_text >= 2, "from_persona and target Work chips must use text_on_accent()");
        let letter_tile_text = tree.iter().any(|(_, n)| matches!(
            n,
            Node::Text { content, style, .. } if content == "E" && style.family == font::SANS && approx_color(style.color, theme.text_on_accent())
        ));
        assert!(letter_tile_text, "letter-tile icon must render with semantic text_on_accent()");

        let blue = fresco_protocol::persona::rgb("blue").expect("blue persona rgb");
        let blue_color = Color::rgba(blue[0] as f32 / 255.0, blue[1] as f32 / 255.0, blue[2] as f32 / 255.0, 1.0);
        assert!(
            tree.iter().any(|(_, n)| matches!(n, Node::Rect { fill, rect, .. } if (rect.h() - CHIP_H).abs() < 0.5 && approx_color(*fill, blue_color))),
            "cross-persona chip must preserve fresco_protocol::persona::rgb fill"
        );

        // 4. All 6 rows fit between header hairline and footer hairline with zero overlap.
        let last_row_bottom = LIST_TOP + (ROWS - 1) as f32 * ROW_STEP + ROW_H;
        assert!(LIST_TOP > HEADER_H + stroke::DEFAULT);
        assert!(last_row_bottom < FOOTER_LINE_Y, "6 rows ({last_row_bottom}) must not overlap footer ({FOOTER_LINE_Y})");
        assert!(CANCEL_Y > FOOTER_LINE_Y);
        assert!(CANCEL_Y + CANCEL_H < H);

        // 5. Real Button::secondary("Cancel") with border_strong outer + bg_elevated inner + hover + click.
        let cancel_border = tree.iter().any(|(_, n)| matches!(
            n,
            Node::Rect { rect, fill, .. }
            if (rect.x() - CANCEL_X).abs() < 0.5
                && (rect.y() - CANCEL_Y).abs() < 0.5
                && (rect.w() - CANCEL_W).abs() < 0.5
                && (rect.h() - CANCEL_H).abs() < 0.5
                && approx_color(*fill, theme.border_strong())
        ));
        assert!(cancel_border, "Button::secondary(\"Cancel\") border_strong frame missing");

        // Hover Cancel and confirm inner fill changes via state_hover().
        app.handle_event(Input::PointerMove { at: Point::new(CANCEL_X + CANCEL_W * 0.5, CANCEL_Y + CANCEL_H * 0.5) });
        app.tick();
        let hovered_fill = theme.state_hover().over(theme.bg_elevated());
        let cancel_hovered = app.tree().iter().any(|(_, n)| matches!(
            n,
            Node::Rect { rect, fill, .. }
            if (rect.x() - (CANCEL_X + stroke::DEFAULT)).abs() < 0.5
                && (rect.y() - (CANCEL_Y + stroke::DEFAULT)).abs() < 0.5
                && approx_color(*fill, hovered_fill)
        ));
        assert!(cancel_hovered, "Button::secondary(\"Cancel\") should respond to pointer hover");

        // Click Cancel and confirm it sets pressed = Some(None).
        click_at(&mut app, CANCEL_X + CANCEL_W * 0.5, CANCEL_Y + CANCEL_H * 0.5);
        assert_eq!(shown.get_cloned().pressed, Some(None));
    }

    #[test]
    fn pane_light_dark_flip_selected_row_and_budgets() {
        let mut s = sample_shown();
        s.selected = Some(1);
        let (mut app, _) = headless_pane(s, Semantic::LIGHT);

        for (label, theme) in [("Light", Semantic::LIGHT), ("Dark", Semantic::DARK)] {
            app.set_theme(theme);
            app.tick();
            let tree = app.tree();

            // Scene op and chrome atlas budgets.
            let ops = tree.iter().count();
            assert!(ops < 600, "{label}: scene ops {ops} exceeded 600");
            assert_atlas_budget(tree, label);

            // <= 1 accent_fill CTA (share sheet has 0 solid accent_fill CTAs).
            let accent_fills = count_accent_fill(tree, theme);
            assert!(accent_fills <= 1, "{label}: accent_fill count {accent_fills} > 1");
            assert_eq!(accent_fills, 0, "{label}: share sheet should have 0 solid accent_fill CTAs");

            // Surface + AppMark + selected row follow theme tokens.
            assert!(tree.iter().any(|(_, n)| matches!(n, Node::Rect { fill, .. } if approx_color(*fill, theme.bg_elevated()))));
            assert!(tree.iter().any(|(_, n)| matches!(n, Node::Rect { fill, .. } if approx_color(*fill, theme.brand_bg()))));
            assert!(tree.iter().any(|(_, n)| matches!(n, Node::Rect { fill, .. } if approx_color(*fill, theme.accent_bg()))));
            assert!(tree.iter().any(|(_, n)| matches!(n, Node::Rect { fill, rect, .. } if (rect.w() - 2.0).abs() < 0.1 && approx_color(*fill, theme.accent_mark()))));
            assert!(tree.iter().any(|(_, n)| matches!(n, Node::Text { content, style, .. } if content == "Notes" && approx_color(style.color, theme.accent_fg()))));
        }
    }

    #[test]
    fn pane_security_invariants_enter_noop_escape_and_once_only_guard() {
        let (mut app, shown) = headless_pane(sample_shown(), Semantic::LIGHT);

        // On open, selected == None so Enter must do nothing.
        assert_eq!(shown.get_cloned().selected, None);
        send_key(&mut app, Key::Enter);
        assert_eq!(shown.get_cloned().pressed, None, "Enter before arrow pick must be a no-op");

        // Down selects row 0, then Enter chooses row 0.
        send_key(&mut app, Key::Down);
        assert_eq!(shown.get_cloned().selected, Some(0));
        send_key(&mut app, Key::Enter);
        let picked = Some(Some(("org.example.mail".to_string(), None)));
        assert_eq!(shown.get_cloned().pressed, picked);

        // Once chosen, Escape and clicking Cancel must not alter pressed.
        send_key(&mut app, Key::Escape);
        click_at(&mut app, CANCEL_X + CANCEL_W * 0.5, CANCEL_Y + CANCEL_H * 0.5);
        assert_eq!(shown.get_cloned().pressed, picked);

        // Fresh sheet: Escape cancels immediately.
        let (mut app2, shown2) = headless_pane(sample_shown(), Semantic::DARK);
        send_key(&mut app2, Key::Escape);
        assert_eq!(shown2.get_cloned().pressed, Some(None));
    }
}
