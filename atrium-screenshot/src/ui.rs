//! Screenshot's window (docs/spec/screenshot.md §4): the picture taken
//! last, fitted in the window, with Save (the one accent) and Copy. The
//! window, the document channel and the picker are the binary's; this part
//! runs headless in the tests.

use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use atrium_chrome::{
    truncate_to_width, AppMark, CommandPalette, CommandPaletteState, HeaderBar, PaletteEntry,
    PrimaryCta, QuickAccessBar, QuickAction, StatusBar, HEADER_BAR_H, STATUS_BAR_H,
};
use pergola::event::{Event, Key};
use pergola::geom::Rect;
use pergola::node::{Image, Node};
use pergola::reactive::Mutable;
use pergola::theme::{font, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::phosphor;
use pergola::TextStyle;

use crate::{preview, Refused, Shots};

/// Where the picker shows for Save.
pub const PICK_SLOT: pergola::slot::SlotKey = 0x5348_4f54;

/// The most PNG bytes one Copy can carry (Tabula's bound on one format).
pub const MAX_COPY: usize = 16 << 20;

/// What the other threads tell the window.
pub enum Msg {
    /// A picture, read and checked, with its PNG made.
    Taken { name: String, width: u32, height: u32, rgba: Vec<u8>, png: Vec<u8> },
    Refused(Refused),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Previous,
    Next,
    Save,
    /// What Copy came to (done in the press itself, which the clipboard needs).
    Copied(Result<(), String>),
}

/// What the binary does for the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Open the picker to save picture `id` under `name`.
    Save { id: u64, name: String },
}

/// One tile on screen: where it sits in the picture, as fractions of it.
#[derive(Clone)]
pub struct ShownTile {
    pub fx: f32,
    pub fy: f32,
    pub fw: f32,
    pub fh: f32,
    pub image: Image,
}

/// What the window draws, rebuilt from the [`Shots`] when they change.
#[derive(Clone, Default)]
pub struct Shown {
    pub title: String,
    /// The shown picture's size in pixels.
    pub size: Option<(u32, u32)>,
    pub tiles: Vec<ShownTile>,
    pub note: String,
    pub status: String,
    pub count: usize,
    pub at: usize,
    /// The shown picture's PNG, if Copy can carry it.
    pub copyable: Option<Arc<Vec<u8>>>,
    pub too_big: bool,
    /// Device pixels per point.
    pub density: f32,
}

/// Puts PNG bytes on the clipboard; the binary's goes to Tabula.
pub type Copier = Arc<dyn Fn(&[u8]) -> Result<(), String> + Send + Sync>;

#[derive(Clone)]
pub struct ShotView {
    pub shown: Mutable<Shown>,
    pub size: Mutable<(f32, f32)>,
    pub picking: Mutable<bool>,
    pub palette: CommandPaletteState,
    pub palette_entries: Rc<Vec<PaletteEntry<Action>>>,
    pub actions: Arc<Mutex<Vec<Action>>>,
    pub dirty: Arc<AtomicBool>,
    pub copier: Copier,
}

fn palette_entries() -> Vec<PaletteEntry<Action>> {
    vec![
        PaletteEntry::new("Save…", Action::Save).category("File").shortcut("Ctrl+S"),
        PaletteEntry::new("Previous Screenshot", Action::Previous).category("Go").shortcut("Left"),
        PaletteEntry::new("Next Screenshot", Action::Next).category("Go").shortcut("Right"),
    ]
}

impl ShotView {
    pub fn new(size: (f32, f32), dirty: Arc<AtomicBool>, copier: Copier) -> ShotView {
        ShotView {
            shown: Mutable::with_dirty(
                Shown { title: "Screenshot".into(), note: EMPTY.into(), status: "No screenshot".into(), ..Shown::default() },
                dirty.clone(),
            ),
            size: Mutable::with_dirty(size, dirty.clone()),
            picking: Mutable::with_dirty(false, dirty.clone()),
            palette: CommandPaletteState::with_dirty(dirty.clone()),
            palette_entries: Rc::new(palette_entries()),
            actions: Arc::new(Mutex::new(Vec::new())),
            dirty,
            copier,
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

    pub fn viewport(&self) -> Rect {
        let (w, h) = self.size.get();
        Rect::new(0.0, HEADER_BAR_H, w.max(1.0), (h - HEADER_BAR_H - STATUS_BAR_H).max(1.0))
    }

    /// Copy the shown picture: inside a press or a key, since the clipboard
    /// takes only what a person asked for.
    fn copy(&self) {
        copy(&self.shown, &self.copier, &self.sender());
    }

    /// Keys before the app's own dispatch: the palette first, then ours.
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
        let Event::Key { kind, key, modifiers: m, chars } = ev else { return false };
        if !kind.pressed() {
            return false;
        }
        let primary = (m.ctrl || m.meta) && !m.alt;
        let plain = !m.ctrl && !m.meta && !m.alt;
        let a = match key {
            Key::Left if plain => Action::Previous,
            Key::Right if plain => Action::Next,
            Key::Char if primary && chars.eq_ignore_ascii_case("s") => Action::Save,
            Key::Char if primary && chars.eq_ignore_ascii_case("c") => {
                self.copy();
                return true;
            }
            _ => return false,
        };
        (self.sender())(a);
        true
    }
}

fn copy(shown: &Mutable<Shown>, copier: &Copier, send: &Arc<dyn Fn(Action) + Send + Sync>) {
    let got = match shown.get_cloned().copyable {
        Some(p) => copier(&p),
        None => Err("there is no screenshot small enough to copy".into()),
    };
    send(Action::Copied(got));
}

/// What the window says with no picture.
pub const EMPTY: &str = "Press Print Screen to take a screenshot.";

/// `w` x `h` fitted in `vp`, no larger than one pixel per point at `density`.
pub fn fit(w: u32, h: u32, vp: Rect, density: f32) -> Rect {
    let (w, h) = (w.max(1) as f32, h.max(1) as f32);
    let k = ((vp.w() - 32.0).max(1.0) / w).min((vp.h() - 32.0).max(1.0) / h).min(1.0 / density.max(0.25));
    let (fw, fh) = (w * k, h * k);
    Rect::new(vp.x() + (vp.w() - fw) / 2.0, vp.y() + (vp.h() - fh) / 2.0, fw, fh)
}

impl View for ShotView {
    fn render(&self, ctx: &mut Ctx) {
        let (w, h) = self.size.get();
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let shown = self.shown.get_cloned();
        let vp = self.viewport();
        let send = self.sender();
        ctx.add(Node::Rect { rect: vp, fill: ctx.theme.bg_canvas(), radius: 0.0 });

        if let Some((pw, ph)) = shown.size {
            let r = fit(pw, ph, vp, shown.density);
            for (i, t) in shown.tiles.iter().enumerate() {
                ctx.key(100 + i as u64);
                let tr = Rect::new(r.x() + t.fx * r.w(), r.y() + t.fy * r.h(), t.fw * r.w(), t.fh * r.h());
                ctx.add(Node::Image { rect: tr, image: t.image.clone() });
            }
        }

        // The note, always the same keyed node so it is changed in place.
        let style = TextStyle { family: font::SANS.into(), size: type_size::MD, weight: Weight::Regular, color: ctx.theme.text_secondary() };
        let note = truncate_to_width(&shown.note, &style, (vp.w() - 48.0).max(0.0));
        let m = Node::measure_text(&note, &style);
        ctx.key(9001);
        ctx.add(Node::Text { rect: Rect::new(vp.x() + (vp.w() - m.w).max(0.0) / 2.0, vp.y() + vp.h() / 2.0 - m.h / 2.0, m.w, m.h), content: note, style });

        let has = shown.size.is_some();
        let picking = self.picking.get();
        let many = shown.count > 1;
        let (s_prev, s_next, s_save) = (send.clone(), send.clone(), send.clone());
        let (c_shown, c_copier, c_send) = (self.shown.clone(), self.copier.clone(), send.clone());
        let copy_tip = if shown.too_big { "Too large to copy" } else { "Copy as PNG  Ctrl+C" };
        let qa = QuickAccessBar::new()
            .action(QuickAction::new("Previous Screenshot", phosphor::CARET_LEFT, "Previous Screenshot  Left", move || s_prev(Action::Previous)).enabled(many && shown.at > 0))
            .action(QuickAction::new("Next Screenshot", phosphor::CARET_RIGHT, "Next Screenshot  Right", move || s_next(Action::Next)).enabled(many && shown.at + 1 < shown.count))
            .action(QuickAction::new("Copy", phosphor::COPY, copy_tip, move || copy(&c_shown, &c_copier, &c_send)).enabled(shown.copyable.is_some()));
        let pal = self.palette.clone();
        HeaderBar::new(w)
            .app_mark(AppMark::new(phosphor::CAMERA, "Screenshot"))
            .title(shown.title.clone(), false)
            .quick_access(qa)
            .primary_cta(PrimaryCta::new("Save…", Some(phosphor::FLOPPY_DISK), move || s_save(Action::Save)).tooltip("Save as PNG  Ctrl+S").enabled(has && !picking))
            .on_command_palette(move || pal.open())
            .render(ctx);

        StatusBar::new(Rect::new(0.0, (h - STATUS_BAR_H).max(HEADER_BAR_H), w, STATUS_BAR_H))
            .status_text(shown.status.clone())
            .right_text(if shown.count > 1 { format!("{} of {}", shown.at + 1, shown.count) } else { String::new() })
            .render(ctx);

        let s_pal = send;
        CommandPalette::new(self.palette.clone(), &self.palette_entries, w, h, move |a| s_pal(a))
            .placeholder("Search Screenshot commands…")
            .render(ctx);
        if picking {
            let id = ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: pergola::Color::TRANSPARENT, radius: 0.0 });
            ctx.slot(id, PICK_SLOT);
        }
    }
}

/// The window's side of the work.
pub struct Run {
    pub view: ShotView,
    pub shots: Shots,
    /// The picture and the change the shown tiles were made for.
    made: Option<u64>,
    /// Bumped by every change to what is drawn.
    generation: u64,
    drawn: u64,
    /// The last word on something done (saved, copied, refused).
    said: String,
    density: f32,
}

impl Run {
    pub fn new(view: ShotView) -> Run {
        Run { view, shots: Shots::default(), made: None, generation: 1, drawn: 0, said: String::new(), density: 1.0 }
    }

    fn say(&mut self, words: impl Into<String>) {
        self.said = words.into();
        self.generation += 1;
    }

    pub fn msg(&mut self, m: Msg) {
        match m {
            Msg::Taken { name, width, height, rgba, png } => {
                let id = self.shots.push(name, width, height, rgba);
                if let Some(s) = self.shots.by_id(id) {
                    s.png = Some(Arc::new(png));
                }
                self.say("");
            }
            Msg::Refused(r) => self.say(r.words()),
        }
    }

    pub fn action(&mut self, a: Action) -> Vec<Effect> {
        match a {
            Action::Previous => {
                if self.shots.go(-1) {
                    self.say("");
                }
            }
            Action::Next => {
                if self.shots.go(1) {
                    self.say("");
                }
            }
            Action::Save => {
                if let Some(s) = self.shots.current() {
                    if !self.view.picking.get() {
                        return vec![Effect::Save { id: s.id, name: s.name.clone() }];
                    }
                }
            }
            Action::Copied(Ok(())) => self.say("Copied."),
            Action::Copied(Err(why)) => self.say(format!("Not copied: {why}")),
        }
        Vec::new()
    }

    /// The PNG of picture `id`, for Save.
    pub fn png_of(&mut self, id: u64) -> Option<Arc<Vec<u8>>> {
        self.shots.by_id(id).and_then(|s| s.png.clone())
    }

    /// What became of a Save.
    pub fn saved(&mut self, id: u64, got: Result<String, String>) {
        match got {
            Ok(name) => {
                if let Some(s) = self.shots.by_id(id) {
                    s.saved = Some(name.clone());
                }
                self.say(format!("Saved as {name}."));
            }
            Err(why) => self.say(format!("Not saved: {why}")),
        }
    }

    /// Redraw what changed.
    pub fn settle(&mut self, density: f32) {
        if self.density != density {
            self.density = density;
            self.generation += 1;
        }
        if self.drawn == self.generation {
            return;
        }
        self.drawn = self.generation;
        let mut s = self.view.shown.get_cloned();
        s.count = self.shots.list.len();
        s.at = self.shots.at;
        s.density = density;
        match self.shots.current() {
            None => {
                s.title = "Screenshot".into();
                s.size = None;
                s.tiles.clear();
                s.copyable = None;
                s.too_big = false;
                s.note = if self.said.is_empty() { EMPTY.into() } else { self.said.clone() };
                s.status = "No screenshot".into();
                self.made = None;
            }
            Some(shot) => {
                s.title = shot.name.clone();
                s.size = Some((shot.width, shot.height));
                if self.made != Some(shot.id) {
                    let ((pw, ph), tiles) = preview(shot.width, shot.height, &shot.rgba);
                    let (pw, ph) = (pw as f32, ph as f32);
                    s.tiles = tiles.into_iter().map(|t| ShownTile {
                        fx: t.x as f32 / pw,
                        fy: t.y as f32 / ph,
                        fw: t.width as f32 / pw,
                        fh: t.height as f32 / ph,
                        image: Image::new(t.width, t.height, t.rgba),
                    }).collect();
                    self.made = Some(shot.id);
                }
                s.too_big = shot.png.as_ref().is_some_and(|p| p.len() > MAX_COPY);
                s.copyable = shot.png.clone().filter(|p| p.len() <= MAX_COPY);
                s.note.clear();
                let mut status = format!("{} × {}", shot.width, shot.height);
                if let Some(p) = &shot.png {
                    status.push_str(&format!(", {} as PNG", crate::bytes_words(p.len() as u64)));
                }
                if s.too_big {
                    status.push_str(", too large to copy");
                }
                if !self.said.is_empty() {
                    status.push_str(" · ");
                    status.push_str(&self.said);
                }
                s.status = status;
            }
        }
        self.view.shown.set(s);
    }
}
