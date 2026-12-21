//! Image's window (docs/spec/image-viewer.md): what it draws and how it
//! answers keys, buttons and the decoder. The window itself, the decoder
//! thread and the document channel are the binary's; this part runs
//! headless in the tests.

use std::fs::File;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use atrium_chrome::{
    truncate_to_width, AppMark, CapsuleTab, CommandPalette, CommandPaletteState, HeaderBar,
    PaletteEntry, QuickAccessBar, QuickAction, ZoomAction, ZoomState, ZoomStatusBar, HEADER_BAR_H,
    STATUS_BAR_H,
};
use pergola::geom::{Axis, Rect};
use pergola::layout::FlexStyle;
use pergola::node::{Image, Node};
use pergola::reactive::Mutable;
use pergola::theme::{font, space, type_size, Weight};
use pergola::view::{Ctx, Draw, View};
use pergola::widgets::scroll_view::{ScrollState, ScrollView};
use pergola::widgets::{phosphor, Button};
use pergola::TextStyle;

use crate::{keep_centre, key_action, place, step_zoom, Action, Answer, Screen, Viewer, Zoom};

/// What the other threads tell the window.
pub enum Msg {
    Opened { name: String, mime: String, file: File },
    Decoded { id: u64, got: Result<Answer, String> },
    /// The picture was no longer near the shown one when its turn came.
    Skipped { id: u64 },
}

/// One picture for the decoder thread, fitted into `max_width × max_height`.
pub struct Job {
    pub id: u64,
    pub file: File,
    pub max_width: u32,
    pub max_height: u32,
}

/// The pictures worth decoding now (the shown one and its neighbours), by
/// id: the decoder thread passes over a job for any other.
pub type Near = Arc<Mutex<Vec<u64>>>;

/// One tile on screen: where it sits in the picture, as fractions of it.
#[derive(Clone)]
pub struct ShownTile {
    pub fx: f32,
    pub fy: f32,
    pub fw: f32,
    pub fh: f32,
    pub image: Image,
}

/// What the window draws, rebuilt from the [`Viewer`] when it changes.
#[derive(Clone, Default)]
pub struct Shown {
    pub title: String,
    /// The shown picture's own size, turned: what it is placed by.
    pub natural: Option<(u32, u32)>,
    pub tiles: Vec<ShownTile>,
    /// Words in the middle of the window instead of a picture.
    pub note: String,
    pub status: String,
    pub count: usize,
    pub zoom: Option<Zoom>,
}

#[derive(Clone)]
pub struct ImageView {
    pub shown: Mutable<Shown>,
    pub size: Mutable<(f32, f32)>,
    pub scroll: Mutable<ScrollState>,
    pub fit_tab: Mutable<usize>,
    pub zoom_state: ZoomState,
    pub palette: CommandPaletteState,
    pub palette_entries: Rc<Vec<PaletteEntry<Action>>>,
    pub actions: Arc<Mutex<Vec<Action>>>,
    pub dirty: Arc<AtomicBool>,
}

fn palette_entries() -> Vec<PaletteEntry<Action>> {
    vec![
        PaletteEntry::new("Previous Picture", Action::Previous).category("Go").shortcut("Left"),
        PaletteEntry::new("Next Picture", Action::Next).category("Go").shortcut("Right"),
        PaletteEntry::new("Zoom In", Action::ZoomIn).category("Zoom").shortcut("Ctrl+="),
        PaletteEntry::new("Zoom Out", Action::ZoomOut).category("Zoom").shortcut("Ctrl+-"),
        PaletteEntry::new("Actual Size", Action::ActualSize).category("Zoom").shortcut("Ctrl+0"),
        PaletteEntry::new("Zoom to Fit", Action::Fit).category("Zoom").shortcut("Ctrl+9"),
        PaletteEntry::new("Turn Left", Action::TurnLeft).category("View").shortcut("Shift+R"),
        PaletteEntry::new("Turn Right", Action::TurnRight).category("View").shortcut("R"),
    ]
}

impl ImageView {
    pub fn new(size: (f32, f32), dirty: Arc<AtomicBool>) -> ImageView {
        let scroll = ScrollState { fixed_zoom: true, ..ScrollState::default() };
        ImageView {
            shown: Mutable::with_dirty(Shown { title: "Image".into(), status: "No picture".into(), ..Shown::default() }, dirty.clone()),
            size: Mutable::with_dirty(size, dirty.clone()),
            scroll: Mutable::with_dirty(scroll, dirty.clone()),
            fit_tab: Mutable::with_dirty(0, dirty.clone()),
            zoom_state: ZoomState::with_dirty(1.0, dirty.clone()).bounds(crate::ZOOM_MIN, crate::ZOOM_MAX, 0.25),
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

    pub fn viewport(&self) -> Rect {
        let (w, h) = self.size.get();
        Rect::new(0.0, HEADER_BAR_H, w.max(1.0), (h - HEADER_BAR_H - STATUS_BAR_H).max(1.0))
    }

    /// Keys before the app's own dispatch: the palette first, then ours.
    pub fn key(&self, ev: &pergola::event::Event) -> bool {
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
        match key_action(ev) {
            Some(a) => {
                (self.sender())(a);
                true
            }
            None => false,
        }
    }
}

impl View for ImageView {
    fn render(&self, ctx: &mut Ctx) {
        let (w, h) = self.size.get();
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let shown = self.shown.get_cloned();
        let vp = self.viewport();
        let canvas = ctx.theme.bg_canvas();
        let send = self.sender();

        // The picture, in a scroll view that pans it when it is larger than
        // the window. Zoom is ours (the view's own is fixed), since a photo
        // fitted to a window is often below the view's least zoom.
        let tiles = shown.tiles.clone();
        let pl = shown.natural.filter(|_| !tiles.is_empty()).map(|(w, h)| place(w, h, shown.zoom.unwrap_or(Zoom::Fit), vp.w(), vp.h()));
        let content = Draw(move |ctx: &mut Ctx| {
            let Some(pl) = pl else { return };
            ctx.key(1);
            let col = ctx.push(Node::stack(Axis::Vertical, Rect::new(0.0, 0.0, pl.content_w, pl.content_h), 0.0));
            ctx.set_flex(col, FlexStyle { free: true, ..FlexStyle::default() });
            for (i, t) in tiles.iter().enumerate() {
                ctx.key(2 + i as u64);
                let r = Rect::new(pl.x + t.fx * pl.w, pl.y + t.fy * pl.h, t.fw * pl.w, t.fh * pl.h);
                ctx.add(Node::Image { rect: r, image: t.image.clone() });
            }
            ctx.pop();
        });
        ScrollView::new(self.scroll.clone(), vp, content).backdrop(canvas).key(7).emit(ctx);

        // The note, always the same keyed node so it is changed in place.
        let style = TextStyle { family: font::SANS.into(), size: type_size::MD, weight: Weight::Regular, color: ctx.theme.text_secondary() };
        let note = truncate_to_width(&shown.note, &style, (vp.w() - 48.0).max(0.0));
        let m = Node::measure_text(&note, &style);
        ctx.key(9001);
        ctx.add(Node::Text { rect: Rect::new(vp.x() + (vp.w() - m.w).max(0.0) / 2.0, vp.y() + vp.h() / 2.0 - m.h / 2.0, m.w, m.h), content: note, style });

        // Header: the file's name, turning, and the two sizes.
        let has = !shown.tiles.is_empty();
        let (s_l, s_r, s_tab) = (send.clone(), send.clone(), send.clone());
        let qa = QuickAccessBar::new()
            .action(QuickAction::new("Turn Left", phosphor::ARROW_COUNTER_CLOCKWISE, "Turn Left  Shift+R", move || s_l(Action::TurnLeft)).enabled(has))
            .action(QuickAction::new("Turn Right", phosphor::ARROW_CLOCKWISE, "Turn Right  R", move || s_r(Action::TurnRight)).enabled(has));
        let pal = self.palette.clone();
        HeaderBar::new(w)
            .app_mark(AppMark::new(phosphor::IMAGE, "Image"))
            .title(shown.title.clone(), false)
            .quick_access(qa)
            .capsule_tabs(self.fit_tab.clone(), vec![
                CapsuleTab::new("Fit").tooltip("Zoom to fit  Ctrl+9"),
                CapsuleTab::new("Actual Size").tooltip("One pixel per point  Ctrl+0"),
            ])
            .on_tab_change(move |i| s_tab(if i == 0 { Action::Fit } else { Action::ActualSize }))
            .on_command_palette(move || pal.open())
            .render(ctx);

        // Status bar: previous/next, what the picture is, and zoom.
        let (s_prev, s_next, s_zoom) = (send.clone(), send.clone(), send.clone());
        let many = shown.count > 1;
        let status = shown.status.clone();
        let zs = self.zoom_state.clone();
        ZoomStatusBar::new(Rect::new(0.0, (h - STATUS_BAR_H).max(HEADER_BAR_H), w, STATUS_BAR_H), self.zoom_state.clone(), move |a| match a {
            ZoomAction::SetZoom(z) => s_zoom(Action::SetZoom(z)),
            ZoomAction::ZoomIn | ZoomAction::ZoomOut => s_zoom(Action::SetZoom(zs.current_clamped())),
            ZoomAction::FitPage | ZoomAction::FitWidth => s_zoom(Action::Fit),
        })
        .left_slot(move |ctx, r| {
            let b = 22.0;
            let y = r.y() + (r.h() - b) * 0.5;
            let mut x = r.x();
            let sp = s_prev.clone();
            Button::ghost("Previous Picture").icon(phosphor::CARET_LEFT).icon_size(14.0).at(x, y).width(b).height(b)
                .enabled(many).tooltip("Previous Picture  Left").on_click(move || sp(Action::Previous)).render(ctx);
            x += b + 2.0;
            let sn = s_next.clone();
            Button::ghost("Next Picture").icon(phosphor::CARET_RIGHT).icon_size(14.0).at(x, y).width(b).height(b)
                .enabled(many).tooltip("Next Picture  Right").on_click(move || sn(Action::Next)).render(ctx);
            x += b + space::XS;
            let avail = (r.x() + r.w() - x).max(0.0);
            let st = TextStyle { family: font::SANS.into(), size: type_size::XS, weight: Weight::Regular, color: ctx.theme.text_secondary() };
            let words = truncate_to_width(&status, &st, avail);
            let m = Node::measure_text(&words, &st);
            ctx.add(Node::Text { rect: Rect::new(x, r.y() + (r.h() - m.h) * 0.5, m.w.min(avail), m.h), content: words, style: st });
        })
        .render(ctx);

        let s_pal = send;
        CommandPalette::new(self.palette.clone(), &self.palette_entries, w, h, move |a| s_pal(a))
            .placeholder("Search Image commands…")
            .render(ctx);
    }
}

/// The window's side of the work: the list, the decoder's jobs, and what
/// is drawn.
pub struct Run {
    pub view: ImageView,
    pub viewer: Viewer<File>,
    pub jobs: mpsc::Sender<Job>,
    pub near: Near,
    /// Device pixels per point.
    pub density: f32,
    /// The entry, its turn and its pixels' size the shown tiles were made from.
    pub made: Option<(u64, u8, u32, u32)>,
    pub drawn_generation: u64,
}

impl Run {
    pub fn new(view: ImageView, jobs: mpsc::Sender<Job>, near: Near, density: f32) -> Run {
        Run { view, viewer: Viewer::default(), jobs, near, density, made: None, drawn_generation: u64::MAX }
    }

    pub fn msg(&mut self, m: Msg) {
        match m {
            Msg::Opened { name, mime, file } => {
                self.viewer.open(name, mime, file);
                self.reset_scroll();
            }
            Msg::Decoded { id, got } => self.viewer.decoded(id, got),
            Msg::Skipped { id } => self.viewer.skipped(id),
        }
    }

    pub fn action(&mut self, a: Action) {
        let vp = self.view.viewport();
        let before = self.scale(vp);
        match a {
            Action::Previous => {
                if self.viewer.go(-1) {
                    self.reset_scroll();
                }
            }
            Action::Next => {
                if self.viewer.go(1) {
                    self.reset_scroll();
                }
            }
            Action::ZoomIn => self.viewer.set_zoom(Zoom::Scale(step_zoom(before, 1))),
            Action::ZoomOut => self.viewer.set_zoom(Zoom::Scale(step_zoom(before, -1))),
            Action::ActualSize => self.viewer.set_zoom(Zoom::Scale(1.0)),
            Action::Fit => self.viewer.set_zoom(Zoom::Fit),
            Action::SetZoom(z) => self.viewer.set_zoom(Zoom::Scale(z)),
            Action::TurnLeft => {
                self.viewer.turn(3);
                self.reset_scroll();
            }
            Action::TurnRight => {
                self.viewer.turn(1);
                self.reset_scroll();
            }
        }
        let after = self.scale(vp);
        if (after - before).abs() > 1e-9 {
            self.keep_middle(vp, before, after);
        }
    }

    /// The shown picture's own size, turned.
    fn natural(&self) -> Option<(u32, u32)> {
        self.viewer.current().and_then(|e| e.natural_turned())
    }

    /// The scale in effect for the shown picture.
    fn scale(&self, vp: Rect) -> f64 {
        match self.natural() {
            Some((w, h)) => place(w, h, self.viewer.zoom, vp.w(), vp.h()).scale,
            None => 1.0,
        }
    }

    fn keep_middle(&self, vp: Rect, before: f64, after: f64) {
        let Some((w, h)) = self.natural() else { return };
        let a = place(w, h, Zoom::Scale(before), vp.w(), vp.h());
        let b = place(w, h, Zoom::Scale(after), vp.w(), vp.h());
        let mut st = self.view.scroll.get();
        st.physics.set_max((b.content_h - vp.h()).max(0.0) as f64);
        st.physics_x.set_max((b.content_w - vp.w()).max(0.0) as f64);
        st.physics.set_position(keep_centre(st.physics.y as f32, vp.h(), a.content_h, b.content_h) as f64);
        st.physics_x.set_position(keep_centre(st.physics_x.y as f32, vp.w(), a.content_w, b.content_w) as f64);
        self.view.scroll.set(st);
    }

    fn reset_scroll(&self) {
        let mut st = self.view.scroll.get();
        st.physics.stop();
        st.physics_x.stop();
        st.physics.set_position(0.0);
        st.physics_x.set_position(0.0);
        self.view.scroll.set(st);
    }

    /// Send the decoder what it should do next, and redraw what changed.
    pub fn settle(&mut self) {
        let vp = self.view.viewport();
        let screen = Screen { w: vp.w(), h: vp.h(), density: self.density };
        if let Ok(mut near) = self.near.lock() {
            *near = self.viewer.near_ids();
        }
        for w in self.viewer.want(screen) {
            let Some(e) = self.viewer.entry(w.index) else { continue };
            match e.file.try_clone() {
                Ok(file) => {
                    let _ = self.jobs.send(Job { id: w.id, file, max_width: w.max_width, max_height: w.max_height });
                }
                Err(err) => self.viewer.decoded(w.id, Err(format!("the file: {err}"))),
            }
        }
        // In Fit the bar shows the scale fitting gives.
        let scale = self.scale(vp);
        if (self.view.zoom_state.zoom.get() - scale).abs() > 0.004 {
            self.view.zoom_state.zoom.set(scale);
        }
        let tab = if self.viewer.zoom == Zoom::Fit { 0 } else if self.viewer.zoom == Zoom::Scale(1.0) { 1 } else { usize::MAX };
        if self.view.fit_tab.get() != tab {
            self.view.fit_tab.set(tab);
        }
        if self.drawn_generation == self.viewer.generation {
            return;
        }
        self.drawn_generation = self.viewer.generation;
        let mut s = self.view.shown.get_cloned();
        s.count = self.viewer.len();
        s.status = self.viewer.status();
        s.zoom = Some(self.viewer.zoom);
        s.natural = self.natural();
        match self.viewer.current() {
            None => {
                s.title = "Image".into();
                s.note = "Open a picture from Files to see it here.".into();
                s.tiles.clear();
                self.made = None;
            }
            Some(e) => {
                s.title = e.name.clone();
                match (&e.pixels, &e.failed) {
                    (Some(p), _) => {
                        let key = (e.id, e.quarters, p.width(), p.height());
                        if self.made != Some(key) || s.tiles.is_empty() {
                            let (pw, ph) = (p.width() as f32, p.height() as f32);
                            s.tiles = p.tiles().into_iter().map(|t| ShownTile {
                                fx: t.x as f32 / pw,
                                fy: t.y as f32 / ph,
                                fw: t.width as f32 / pw,
                                fh: t.height as f32 / ph,
                                image: Image::new(t.width, t.height, t.rgba),
                            }).collect();
                            self.made = Some(key);
                        }
                        s.note.clear();
                    }
                    (None, Some(why)) => {
                        s.note = format!("{} can't be shown. The decoder says: {why}", e.name);
                        s.tiles.clear();
                        self.made = None;
                    }
                    (None, None) => {
                        s.note = "Opening…".into();
                        s.tiles.clear();
                        self.made = None;
                    }
                }
            }
        }
        self.view.shown.set(s);
    }
}
