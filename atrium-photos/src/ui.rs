//! Photos' window (photos.md §3): the timeline by month and the viewer.
//! What it draws, and how it answers the walk, the decoder and the
//! person. The window itself, the walk's and the decoder's threads, and
//! the asks of Files and of the app launcher are the binary's; this part
//! runs headless in the tests.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use atrium_chrome::{
    truncate_to_width, AppMark, CommandPalette, CommandPaletteState, HeaderBar, PaletteEntry, QuickAccessBar, QuickAction,
    StatusBar, HEADER_BAR_H, STATUS_BAR_H,
};
use atrium_image::{place, Pixels, Screen, Zoom};
use pergola::geom::{Axis, Rect};
use pergola::layout::FlexStyle;
use pergola::node::{Image, Node};
use pergola::reactive::Mutable;
use pergola::theme::{font, type_size, Weight};
use pergola::view::{Ctx, Draw, View};
use pergola::widgets::phosphor;
use pergola::widgets::scroll_view::{ScrollState, ScrollView};
use pergola::TextStyle;

use crate::library::{exif_time, open_found, Facts, Found, Index, ThumbName, Thumbs, Walk, THUMB_BUDGET};
use crate::names;
use crate::thumb::{upright, Thumb};

/// A tile's side, in points.
pub const TILE_PT: f32 = 160.0;
pub const GAP: f32 = 4.0;
pub const PAD: f32 = 16.0;
/// A month's heading row.
pub const MONTH_H: f32 = 40.0;
/// The most thumbnails held decoded in memory (about 256 KiB each).
pub const MAX_CACHED: usize = 400;
/// The most thumbnails read from disk in one pass of the loop.
pub const READS_PER_PASS: usize = 24;
/// Records written to the index after this many new ones.
pub const SAVE_EVERY: usize = 64;

/// The slot Files' delete sheet is drawn in.
pub const REMOVE_SLOT: pergola::slot::SlotKey = 0x5048_4445;

/// A person's press, which Files and the app launcher spend.
pub type Press = [u8; 16];

/// What the person asks for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    /// Open the picture at this place in the timeline.
    Open(usize),
    Back,
    Previous,
    Next,
    ShowInFiles(Option<Press>),
    /// Ask Files to ask the person whether to delete the open picture.
    Delete,
    /// Walk Pictures again.
    Rescan,
}

/// What the other threads tell the window.
pub enum Msg {
    Walked(Walk),
    /// A thumbnail job's answer. `Err` only when there is no decoder at
    /// all; a picture it refused is `Ok` with `facts.refused`.
    Thumbed { path: String, got: Result<(Facts, Option<Thumb>), String> },
    /// The viewer's picture, upright, with its own (upright) size.
    Full { path: String, got: Result<(Pixels, (u32, u32)), String> },
}

/// One job for the decoder thread.
pub enum Job {
    Thumb { path: String, file: File },
    Full { path: String, file: File, max_width: u32, max_height: u32 },
}

/// What the binary does for the window: asks that need the platform.
#[derive(Debug, Clone, PartialEq)]
pub enum Out {
    /// Ask Files to show `name` in the folder `at` below Pictures.
    ShowInFiles { at: Vec<String>, name: String, press: Press },
    /// Ask Files to ask the person whether to delete this picture (its
    /// path below Pictures), in a sheet of Files' own.
    Remove { path: String },
    /// Walk Pictures again.
    Walk,
}

/// One row of the timeline.
#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    Month { y: f32, label: String },
    /// Pictures `first .. first + count` of the timeline.
    Tiles { y: f32, first: usize, count: usize },
}

impl Row {
    pub fn y(&self) -> f32 {
        match self {
            Row::Month { y, .. } | Row::Tiles { y, .. } => *y,
        }
    }
    pub fn h(&self) -> f32 {
        match self {
            Row::Month { .. } => MONTH_H,
            Row::Tiles { .. } => TILE_PT + GAP,
        }
    }
}

/// The timeline's rows for months of (label, pictures) at `width` points:
/// the rows, the content's height and the columns.
pub fn layout(months: &[(String, usize)], width: f32) -> (Vec<Row>, f32, usize) {
    let cols = (((width - 2.0 * PAD + GAP) / (TILE_PT + GAP)).floor() as usize).max(1);
    let mut rows = Vec::new();
    let (mut y, mut first) = (PAD, 0);
    for (label, n) in months {
        rows.push(Row::Month { y, label: label.clone() });
        y += MONTH_H;
        let mut left = *n;
        while left > 0 {
            let count = left.min(cols);
            rows.push(Row::Tiles { y, first, count });
            y += TILE_PT + GAP;
            first += count;
            left -= count;
        }
    }
    (rows, y + PAD, cols)
}

/// The rows that meet `top .. bottom`.
pub fn rows_between(rows: &[Row], top: f32, bottom: f32) -> std::ops::Range<usize> {
    let a = rows.partition_point(|r| r.y() + r.h() <= top);
    let b = rows.partition_point(|r| r.y() < bottom);
    a..b.max(a)
}

const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

/// "July 2024" for an EXIF time's `YYYY:MM`.
pub fn month_label(when: &str) -> String {
    let y = when.get(..4).unwrap_or("");
    let m = when.get(5..7).and_then(|m| m.parse::<usize>().ok()).filter(|m| (1..=12).contains(m));
    match m {
        Some(m) => format!("{} {y}", MONTHS[m - 1]),
        None => "Undated".into(),
    }
}

/// "14 July 2024, 10:02" for an EXIF time.
pub fn day_words(when: &str) -> String {
    let d = when.get(8..10).and_then(|d| d.parse::<u32>().ok()).unwrap_or(0);
    format!("{d} {}, {}", month_label(when), when.get(11..16).unwrap_or(""))
}

/// A thumbnail from the decoder's answer: `rgba` of `w × h` (at most
/// [`THUMB_BOX`] a side, as asked), turned upright by the facts'
/// orientation. The facts' size is the picture's own, upright.
pub fn thumb_answer(w: u32, h: u32, rgba: Vec<u8>, natural: (u32, u32), taken: Option<String>, original: bool, orientation: u8) -> (Facts, Option<Thumb>) {
    let (tw, th, px) = upright(w, h, rgba, orientation);
    let (nw, nh) = if (5..=8).contains(&orientation) { (natural.1, natural.0) } else { natural };
    let facts = Facts { width: nw, height: nh, taken, original, orientation, refused: None, retry: false };
    let t = Thumb::new(tw, th, px);
    let facts = if t.is_none() { Facts { refused: Some("the decoder's answer doesn't add up".into()), ..facts } } else { facts };
    (facts, t)
}

/// One tile of the viewer's picture, as fractions of it.
#[derive(Clone)]
pub struct ShownTile {
    pub fx: f32,
    pub fy: f32,
    pub fw: f32,
    pub fh: f32,
    pub image: Image,
}

/// The viewer, when a picture is open.
#[derive(Clone, Default)]
pub struct Viewing {
    pub index: usize,
    pub count: usize,
    pub title: String,
    pub natural: Option<(u32, u32)>,
    pub tiles: Vec<ShownTile>,
    pub note: String,
    pub status: String,
    /// Files is asking the person whether to delete it: Files' sheet is
    /// drawn over the window.
    pub removing: bool,
}

/// What the window draws.
#[derive(Clone, Default)]
pub struct Shown {
    pub rows: Arc<Vec<Row>>,
    pub cols: usize,
    pub content_h: f32,
    /// Each picture's shown name, in timeline order.
    pub names: Arc<Vec<String>>,
    /// The decoder's words for the pictures it refused, by place.
    pub refused: Arc<HashMap<usize, String>>,
    /// The thumbnails held, by place.
    pub images: Arc<HashMap<usize, Image>>,
    pub status: String,
    /// Words in the middle of the timeline instead of pictures.
    pub note: String,
    pub viewing: Option<Viewing>,
}

#[derive(Clone)]
pub struct PhotosView {
    pub shown: Mutable<Shown>,
    pub size: Mutable<(f32, f32)>,
    pub scroll: Mutable<ScrollState>,
    pub palette: CommandPaletteState,
    pub palette_entries: Rc<Vec<PaletteEntry<Action>>>,
    pub actions: Arc<Mutex<Vec<Action>>>,
    pub dirty: Arc<AtomicBool>,
}

fn palette_entries() -> Vec<PaletteEntry<Action>> {
    vec![
        PaletteEntry::new("Back to Photos", Action::Back).category("Go").shortcut("Escape"),
        PaletteEntry::new("Previous Picture", Action::Previous).category("Go").shortcut("Left"),
        PaletteEntry::new("Next Picture", Action::Next).category("Go").shortcut("Right"),
        PaletteEntry::new("Show in Files", Action::ShowInFiles(None)).category("Picture"),
        PaletteEntry::new("Delete Picture…", Action::Delete).category("Picture").shortcut("Delete"),
        PaletteEntry::new("Look for New Pictures", Action::Rescan).category("Library"),
    ]
}

/// The keys: Escape, Left/Right (and Page Up/Down).
pub fn key_action(ev: &pergola::event::Event) -> Option<Action> {
    use pergola::event::{Event, Key};
    let Event::Key { kind, key, modifiers: m, .. } = ev else { return None };
    if !kind.pressed() || m.ctrl || m.meta || m.alt {
        return None;
    }
    match key {
        Key::Escape => Some(Action::Back),
        Key::Delete => Some(Action::Delete),
        Key::Left | Key::PageUp => Some(Action::Previous),
        Key::Right | Key::PageDown => Some(Action::Next),
        _ => None,
    }
}

impl PhotosView {
    pub fn new(size: (f32, f32), dirty: Arc<AtomicBool>) -> PhotosView {
        let scroll = ScrollState { fixed_zoom: true, ..ScrollState::default() };
        PhotosView {
            shown: Mutable::with_dirty(Shown { status: "Looking in Pictures…".into(), ..Shown::default() }, dirty.clone()),
            size: Mutable::with_dirty(size, dirty.clone()),
            scroll: Mutable::with_dirty(scroll, dirty.clone()),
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

    /// The timeline's scroll offset.
    pub fn offset(&self) -> f32 {
        self.scroll.get().physics.y as f32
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
                    (self.sender())(with_press(a));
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

/// An ask that spends a press, with the press that is being handled now.
fn with_press(a: Action) -> Action {
    let p = pergola::clipboard::current_activation();
    match a {
        Action::ShowInFiles(_) => Action::ShowInFiles(p),
        other => other,
    }
}

impl View for PhotosView {
    fn render(&self, ctx: &mut Ctx) {
        let (w, h) = self.size.get();
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let shown = self.shown.get_cloned();
        let vp = self.viewport();
        let send = self.sender();
        let secondary = TextStyle { family: font::SANS.into(), size: type_size::MD, weight: Weight::Regular, color: ctx.theme.text_secondary() };

        let title = match &shown.viewing {
            Some(v) => self.viewer(ctx, v, vp, &secondary),
            None => {
                self.timeline(ctx, &shown, vp, &secondary);
                "Photos".to_string()
            }
        };

        let viewing = shown.viewing.as_ref();
        let (s_back, s_show, s_del, s_scan) = (send.clone(), send.clone(), send.clone(), send.clone());
        let qa = match viewing {
            Some(v) => QuickAccessBar::new()
                .action(QuickAction::new("Back to Photos", phosphor::ARROW_LEFT, "Back to Photos  Escape", move || s_back(Action::Back)))
                .action(QuickAction::new("Show in Files", phosphor::FOLDER_OPEN, "Show in Files", move || s_show(with_press(Action::ShowInFiles(None)))))
                .action(QuickAction::new("Delete Picture", phosphor::TRASH, "Delete Picture…  Delete", move || s_del(Action::Delete)).enabled(!v.removing)),
            None => QuickAccessBar::new()
                .action(QuickAction::new("Look for New Pictures", phosphor::ARROW_CLOCKWISE, "Look for New Pictures", move || s_scan(Action::Rescan))),
        };
        let pal = self.palette.clone();
        HeaderBar::new(w)
            .app_mark(AppMark::new(phosphor::IMAGE, "Photos"))
            .title(title, false)
            .quick_access(qa)
            .on_command_palette(move || pal.open())
            .render(ctx);

        let status = viewing.map_or(shown.status.clone(), |v| v.status.clone());
        StatusBar::new(Rect::new(0.0, (h - STATUS_BAR_H).max(HEADER_BAR_H), w, STATUS_BAR_H)).status_text(status).render(ctx);

        let s_pal = send;
        CommandPalette::new(self.palette.clone(), &self.palette_entries, w, h, move |a| s_pal(with_press(a)))
            .placeholder("Search Photos commands…")
            .render(ctx);
        if viewing.is_some_and(|v| v.removing) {
            // Files' sheet, over the whole window while it asks.
            ctx.key(9100);
            let id = ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: pergola::Color::TRANSPARENT, radius: 0.0 });
            ctx.slot(id, REMOVE_SLOT);
        }
    }
}

impl PhotosView {
    /// The months and their tiles, only the rows near the view drawn.
    fn timeline(&self, ctx: &mut Ctx, shown: &Shown, vp: Rect, secondary: &TextStyle) {
        let canvas = ctx.theme.bg_canvas();
        let grey = ctx.theme.bg_surface();
        let heading = TextStyle { family: font::SANS.into(), size: type_size::LG, weight: Weight::Semibold, color: ctx.theme.text_primary() };
        let small = TextStyle { family: font::SANS.into(), size: type_size::XS, weight: Weight::Regular, color: ctx.theme.text_secondary() };
        let offset = self.offset();
        let near = rows_between(&shown.rows, offset - vp.h(), offset + 2.0 * vp.h());
        let (rows, names, refused, images) = (shown.rows.clone(), shown.names.clone(), shown.refused.clone(), shown.images.clone());
        let (content_w, content_h) = (vp.w(), shown.content_h.max(vp.h()));
        let send = self.sender();
        let content = Draw(move |ctx: &mut Ctx| {
            ctx.key(1);
            let col = ctx.push(Node::stack(Axis::Vertical, Rect::new(0.0, 0.0, content_w, content_h), 0.0));
            ctx.set_flex(col, FlexStyle { free: true, ..FlexStyle::default() });
            for r in &rows[near.clone()] {
                match r {
                    Row::Month { y, label } => {
                        let m = Node::measure_text(label, &heading);
                        ctx.key(0x1000_0000 + *y as u64);
                        ctx.add(Node::Text { rect: Rect::new(PAD, y + (MONTH_H - m.h) / 2.0, m.w, m.h), content: label.clone(), style: heading.clone() });
                    }
                    Row::Tiles { y, first, count } => {
                        for i in *first..first + count {
                            let x = PAD + (i - first) as f32 * (TILE_PT + GAP);
                            let cell = Rect::new(x, *y, TILE_PT, TILE_PT);
                            ctx.key(0x2000_0000 + i as u64 * 8);
                            ctx.add(Node::Rect { rect: cell, fill: grey, radius: 4.0 });
                            if let Some(img) = images.get(&i) {
                                let d = img.data();
                                let k = (TILE_PT / d.width as f32).min(TILE_PT / d.height as f32);
                                let (iw, ih) = (d.width as f32 * k, d.height as f32 * k);
                                ctx.key(0x2000_0001 + i as u64 * 8);
                                ctx.add(Node::Image { rect: Rect::new(x + (TILE_PT - iw) / 2.0, y + (TILE_PT - ih) / 2.0, iw, ih), image: img.clone() });
                            } else {
                                // A grey tile: its name, and the decoder's words if it refused it.
                                let name = truncate_to_width(names.get(i).map_or("", |s| s.as_str()), &small, TILE_PT - 12.0);
                                let m = Node::measure_text(&name, &small);
                                ctx.key(0x2000_0002 + i as u64 * 8);
                                ctx.add(Node::Text { rect: Rect::new(x + 6.0, y + TILE_PT - 2.0 * m.h - 10.0, m.w, m.h), content: name, style: small.clone() });
                                if let Some(why) = refused.get(&i) {
                                    let why = truncate_to_width(why, &small, TILE_PT - 12.0);
                                    let m = Node::measure_text(&why, &small);
                                    ctx.key(0x2000_0003 + i as u64 * 8);
                                    ctx.add(Node::Text { rect: Rect::new(x + 6.0, y + TILE_PT - m.h - 6.0, m.w, m.h), content: why, style: small.clone() });
                                }
                            }
                            // The press, over the picture and its words.
                            ctx.key(0x2000_0004 + i as u64 * 8);
                            let hit = ctx.add(Node::Rect { rect: cell, fill: pergola::Color::TRANSPARENT, radius: 4.0 });
                            let s = send.clone();
                            ctx.on_click(hit, move || s(Action::Open(i)));
                        }
                    }
                }
            }
            ctx.pop();
        });
        ScrollView::new(self.scroll.clone(), vp, content).backdrop(canvas).key(7).emit(ctx);
        if !shown.note.is_empty() {
            let note = truncate_to_width(&shown.note, secondary, (vp.w() - 48.0).max(0.0));
            let m = Node::measure_text(&note, secondary);
            ctx.key(9001);
            ctx.add(Node::Text { rect: Rect::new(vp.x() + (vp.w() - m.w).max(0.0) / 2.0, vp.y() + vp.h() / 2.0 - m.h / 2.0, m.w, m.h), content: note, style: secondary.clone() });
        }
    }

    /// One picture, fitted: its title for the header.
    fn viewer(&self, ctx: &mut Ctx, v: &Viewing, vp: Rect, secondary: &TextStyle) -> String {
        ctx.key(8);
        ctx.add(Node::Rect { rect: vp, fill: ctx.theme.bg_canvas(), radius: 0.0 });
        if let (Some((nw, nh)), false) = (v.natural, v.tiles.is_empty()) {
            let pl = place(nw, nh, Zoom::Fit, vp.w(), vp.h());
            let (x0, y0) = (vp.x() + (vp.w() - pl.w) / 2.0, vp.y() + (vp.h() - pl.h) / 2.0);
            for (i, t) in v.tiles.iter().enumerate() {
                ctx.key(100 + i as u64);
                ctx.add(Node::Image { rect: Rect::new(x0 + t.fx * pl.w, y0 + t.fy * pl.h, t.fw * pl.w, t.fh * pl.h), image: t.image.clone() });
            }
        }
        if !v.note.is_empty() {
            let note = truncate_to_width(&v.note, secondary, (vp.w() - 48.0).max(0.0));
            let m = Node::measure_text(&note, secondary);
            ctx.key(9002);
            ctx.add(Node::Text { rect: Rect::new(vp.x() + (vp.w() - m.w).max(0.0) / 2.0, vp.y() + vp.h() / 2.0 - m.h / 2.0, m.w, m.h), content: note, style: secondary.clone() });
        }
        v.title.clone()
    }
}

/// The window's side of the work: the library, the decoder's jobs, and
/// what is drawn.
pub struct Run {
    pub view: PhotosView,
    pub jobs: mpsc::Sender<Job>,
    /// Device pixels per point.
    pub density: f32,
    /// The Pictures folder, when Photos may look at it.
    root: Option<OwnedFd>,
    pub index: Index,
    index_path: Option<PathBuf>,
    pub thumbs: Thumbs,
    found: HashMap<String, Found>,
    /// The timeline, newest first.
    pub order: Vec<String>,
    /// Pictures still to be decoded, newest first.
    queue: VecDeque<String>,
    /// The thumbnail job the decoder has (one at a time).
    in_flight: Option<String>,
    cache: HashMap<String, Image>,
    /// The open picture's place in the timeline.
    pub viewing: Option<usize>,
    /// The viewer's pixels: whose, and the tiles and natural size, or why not.
    full: Option<(String, Result<(Vec<ShownTile>, (u32, u32)), String>)>,
    full_asked: Option<String>,
    unsaved: usize,
    walked: bool,
    left_out: usize,
    no_decoder: Option<String>,
    /// Words from the last ask that didn't work, until the next action.
    said: Option<String>,
    /// The picture Files is asking the person about.
    removing: Option<String>,
    pub outbox: Vec<Out>,
    /// Bumped when what is drawn changes.
    generation: u64,
    drawn: u64,
    laid_out: Option<(usize, f32)>,
}

impl Run {
    /// `root` is the Pictures folder (none: not granted), `data` Photos'
    /// own folder for its index and thumbnails.
    pub fn new(view: PhotosView, jobs: mpsc::Sender<Job>, density: f32, root: Option<OwnedFd>, data: Option<PathBuf>) -> Run {
        let index_path = data.as_ref().map(|d| d.join("index"));
        let mut index = index_path.as_deref().and_then(|p| Index::load(p).ok()).unwrap_or_default();
        // A refusal by a session that broke is asked again once a start.
        index.records.retain(|_, r| !r.facts.retry);
        let thumbs = Thumbs { dir: data.map(|d| d.join("thumbs")).unwrap_or_default() };
        Run {
            view, jobs, density, root, index, index_path, thumbs,
            found: HashMap::new(), order: Vec::new(), queue: VecDeque::new(), in_flight: None, cache: HashMap::new(),
            viewing: None, full: None, full_asked: None, unsaved: 0, walked: false, left_out: 0, no_decoder: None, said: None, removing: None,
            outbox: Vec::new(), generation: 1, drawn: 0, laid_out: None,
        }
    }

    pub fn has_root(&self) -> bool {
        self.root.is_some()
    }

    /// The Pictures folder, for the walk's thread.
    pub fn root(&self) -> Option<&OwnedFd> {
        self.root.as_ref()
    }

    pub fn msg(&mut self, m: Msg) {
        self.generation += 1;
        match m {
            Msg::Walked(w) => self.walked(w),
            Msg::Thumbed { path, got } => {
                if self.in_flight.as_deref() == Some(&path) {
                    self.in_flight = None;
                }
                match got {
                    Ok((facts, thumb)) => self.thumbed(&path, facts, thumb),
                    Err(why) => {
                        // No decoder: nothing is recorded, so the pictures
                        // are decoded once there is one.
                        self.queue.push_front(path);
                        self.no_decoder = Some(why);
                    }
                }
            }
            Msg::Full { path, got } => {
                if self.full_asked.as_deref() == Some(&path) {
                    self.full_asked = None;
                }
                let got = got.map(|(p, natural)| {
                    let (pw, ph) = (p.width() as f32, p.height() as f32);
                    let tiles = p.tiles().into_iter().map(|t| ShownTile {
                        fx: t.x as f32 / pw, fy: t.y as f32 / ph, fw: t.width as f32 / pw, fh: t.height as f32 / ph,
                        image: Image::new(t.width, t.height, t.rgba),
                    }).collect();
                    (tiles, natural)
                });
                if self.current().as_deref() == Some(&path) {
                    self.full = Some((path, got));
                }
            }
        }
    }

    fn walked(&mut self, w: Walk) {
        let c = self.index.reconcile(&w);
        self.thumbs.remove(&c.stale_thumbs);
        self.walked = true;
        self.left_out = w.left_out + w.refused.len();
        self.found = w.found.into_iter().map(|f| (f.path.clone(), f)).collect();
        let mut order: Vec<(String, &String)> = self.found.keys().map(|p| (self.when(p), p)).collect();
        order.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        self.order = order.into_iter().map(|(_, p)| p.clone()).collect();
        self.queue = c.to_decode.into();
        self.cache.retain(|p, _| self.found.contains_key(p));
        self.laid_out = None;
        if c.dropped > 0 {
            self.unsaved += c.dropped;
        }
        // The open picture, if it is still there, stays open.
        if let Some((p, _)) = &self.full {
            self.viewing = self.order.iter().position(|o| o == p);
            if self.viewing.is_none() {
                self.full = None;
            }
        }
        self.save_soon();
    }

    fn when(&self, path: &str) -> String {
        match (self.index.records.get(path), self.found.get(path)) {
            (Some(r), _) => r.when(),
            (None, Some(f)) => exif_time(f.mtime),
            _ => String::new(),
        }
    }

    fn thumbed(&mut self, path: &str, facts: Facts, thumb: Option<Thumb>) {
        let Some(found) = self.found.get(path).cloned() else { return };
        let mut wrote = false;
        if let Some(t) = &thumb {
            wrote = self.index_path.is_some() && self.thumbs.write(&found.id.thumb_name(), t).is_ok();
            self.cache.insert(path.to_string(), Image::new(t.width, t.height, t.rgba.clone()));
        }
        let moved = self.index.records.get(path).is_none_or(|r| r.facts.taken != facts.taken);
        self.index.put(&found, facts, wrote);
        if moved {
            // Its date may put it in another month.
            let when = self.when(path);
            if let Some(i) = self.order.iter().position(|p| p == path) {
                let open = self.current();
                let p = self.order.remove(i);
                let j = self.order.partition_point(|o| { let w = self.when(o); w > when || (w == when && o.as_str() < p.as_str()) });
                self.order.insert(j, p);
                self.laid_out = None;
                // The open picture stays the open one.
                if let Some(o) = open {
                    self.viewing = self.order.iter().position(|q| *q == o);
                }
            }
        }
        self.unsaved += 1;
        if self.unsaved >= SAVE_EVERY {
            self.save();
        }
    }

    fn save_soon(&mut self) {
        if self.unsaved > 0 && self.queue.is_empty() && self.in_flight.is_none() {
            self.save();
        }
    }

    /// Write the index, after keeping the thumbnails under budget.
    pub fn save(&mut self) {
        let th = &self.thumbs;
        let gone = self.index.trim_thumbs(THUMB_BUDGET, |n| th.size_of(n));
        self.thumbs.remove(&gone);
        if let Some(p) = &self.index_path {
            match self.index.save(p) {
                // Counts only, never names: this goes to the system's log.
                Ok(()) => {
                    let r = self.index.records.values();
                    let (thumbs, refused) = r.fold((0, 0), |(t, n), r| (t + r.thumb as usize, n + r.facts.refused.is_some() as usize));
                    eprintln!("atrium-photos: index saved: {} pictures, {thumbs} thumbnails, {refused} refused by the decoder, {} to go",
                              self.index.records.len(), self.queue.len() + self.in_flight.is_some() as usize);
                }
                Err(e) => eprintln!("atrium-photos: the index: {e}"),
            }
        }
        self.unsaved = 0;
    }

    fn current(&self) -> Option<String> {
        self.viewing.and_then(|i| self.order.get(i).cloned())
    }

    /// Tell the person why an ask didn't work (in the status bar).
    pub fn say(&mut self, words: String) {
        self.said = Some(atrium_image::clean_words(&words));
        self.generation += 1;
    }

    pub fn action(&mut self, a: Action) {
        self.generation += 1;
        self.said = None;
        match a {
            Action::Open(i) if i < self.order.len() => {
                self.viewing = Some(i);
                self.full = None;
            }
            Action::Open(_) => {}
            Action::Back => {
                self.viewing = None;
                self.full = None;
            }
            Action::Previous | Action::Next => {
                if let Some(i) = self.viewing {
                    let j = if a == Action::Next { i + 1 } else { i.wrapping_sub(1) };
                    if j < self.order.len() {
                        self.viewing = Some(j);
                        self.full = None;
                    }
                }
            }
            Action::ShowInFiles(press) => {
                if let (Some(p), Some(press)) = (self.current(), press) {
                    let mut at: Vec<String> = p.split('/').map(String::from).collect();
                    let name = at.pop().unwrap_or_default();
                    self.outbox.push(Out::ShowInFiles { at, name, press });
                }
            }
            Action::Delete => {
                if let (Some(p), None) = (self.current(), &self.removing) {
                    self.removing = Some(p.clone());
                    self.outbox.push(Out::Remove { path: p });
                }
            }
            Action::Rescan => {
                self.no_decoder = None;
                self.outbox.push(Out::Walk);
            }
        }
    }

    /// Files' answer to a delete ask: deleted (the record, its thumbnail
    /// and its place go, and the viewer moves to the next picture), the
    /// person said no, or why not.
    pub fn removed(&mut self, path: &str, got: Result<bool, String>) {
        self.generation += 1;
        if self.removing.as_deref() == Some(path) {
            self.removing = None;
        }
        match got {
            Ok(true) => {
                if let Some(t) = self.index.forget(path) {
                    self.thumbs.remove(&[t]);
                }
                self.found.remove(path);
                self.cache.remove(path);
                self.queue.retain(|q| q != path);
                if let Some(i) = self.order.iter().position(|p| p == path) {
                    self.order.remove(i);
                    if self.viewing == Some(i) {
                        self.full = None;
                        self.viewing = if self.order.is_empty() { None } else { Some(i.min(self.order.len() - 1)) };
                    } else if let Some(v) = self.viewing.filter(|v| *v > i) {
                        self.viewing = Some(v - 1);
                    }
                }
                self.laid_out = None;
                self.unsaved += 1;
                self.save();
                self.say(format!("Deleted “{}”", names::shown(file_name(path))));
            }
            Ok(false) => {}
            Err(why) => self.say(format!("Not deleted: {why}")),
        }
    }

    /// The open file for `path`, checked against the walk (PH2-M2).
    pub fn open(&self, path: &str) -> std::io::Result<File> {
        let (Some(root), Some(found)) = (&self.root, self.found.get(path)) else {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "not in Pictures"));
        };
        open_found(root, found)
    }

    /// The timeline places on screen and near it.
    fn near(&self) -> std::ops::Range<usize> {
        let s = self.view.shown.get_cloned();
        let vp = self.view.viewport();
        let off = self.view.offset();
        let r = rows_between(&s.rows, off - vp.h(), off + 2.0 * vp.h());
        let tiles = s.rows[r].iter().filter_map(|r| match r { Row::Tiles { first, count, .. } => Some((*first, first + count)), _ => None });
        let (mut a, mut b) = (usize::MAX, 0);
        for (f, l) in tiles {
            a = a.min(f);
            b = b.max(l);
        }
        if a == usize::MAX { 0..0 } else { a..b }
    }

    fn needs_decode(&self, path: &str) -> bool {
        self.index.records.get(path).is_none_or(|r| !r.thumb && r.facts.refused.is_none())
    }

    /// Send the decoder what it should do next, and redraw what changed.
    pub fn settle(&mut self) {
        let vp = self.view.viewport();
        let width = vp.w();
        if self.laid_out != Some((self.order.len(), width)) {
            self.relayout(width);
        }
        let near = self.near();
        let mut s = self.view.shown.get_cloned();
        let mut images_changed = false;

        // Thumbnails near the view: from memory, from disk, or asked of
        // the decoder (the ones on screen before the rest of the queue).
        let mut reads = 0;
        let mut ask: Option<String> = None;
        for i in near.clone() {
            let Some(p) = self.order.get(i) else { break };
            if self.cache.contains_key(p) {
                continue;
            }
            let rec = self.index.records.get(p);
            if let Some(r) = rec.filter(|r| r.thumb) {
                if reads < READS_PER_PASS {
                    reads += 1;
                    match self.thumbs.read(&r.id.thumb_name()) {
                        Some(t) => {
                            self.cache.insert(p.clone(), Image::new(t.width, t.height, t.rgba));
                            images_changed = true;
                        }
                        None => {
                            // Gone or broken: make it again.
                            let mut f = r.facts.clone();
                            f.refused = None;
                            if let Some(found) = self.found.get(p).cloned() {
                                self.index.put(&found, f, false);
                            }
                        }
                    }
                }
            } else if ask.is_none() && self.needs_decode(p) {
                ask = Some(p.clone());
            }
        }
        if self.in_flight.is_none() && self.no_decoder.is_none() && self.root.is_some() {
            let next = ask.or_else(|| {
                while let Some(p) = self.queue.pop_front() {
                    if self.found.contains_key(&p) && self.needs_decode(&p) {
                        return Some(p);
                    }
                }
                None
            });
            if let Some(p) = next {
                self.queue.retain(|q| q != &p);
                match self.open(&p) {
                    Ok(file) => {
                        self.in_flight = Some(p.clone());
                        let _ = self.jobs.send(Job::Thumb { path: p, file });
                    }
                    Err(e) => self.thumbed(&p, Facts { refused: Some(format!("can't be opened: {e}")), retry: true, ..Facts::default() }, None),
                }
                self.generation += 1;
            }
        }
        if self.in_flight.is_none() && self.queue.is_empty() {
            self.save_soon();
        }
        // Keep the cache to the pictures near the view.
        if self.cache.len() > MAX_CACHED {
            let keep: std::collections::HashSet<&String> = self.order[near.clone()].iter().collect();
            self.cache.retain(|p, _| keep.contains(p));
            images_changed = true;
        }
        if images_changed {
            self.generation += 1;
        }

        // The viewer's picture.
        if let Some(p) = self.current() {
            if self.full.is_none() && self.full_asked.as_deref() != Some(&p) {
                let screen = Screen { w: vp.w(), h: vp.h(), density: self.density };
                let (mw, mh) = screen.fit_box();
                match self.open(&p) {
                    Ok(file) => {
                        self.full_asked = Some(p.clone());
                        let _ = self.jobs.send(Job::Full { path: p, file, max_width: mw, max_height: mh });
                    }
                    Err(e) => self.full = Some((p, Err(format!("can't be opened: {e}")))),
                }
                self.generation += 1;
            }
        }

        if self.drawn == self.generation {
            return;
        }
        self.drawn = self.generation;
        let pos: HashMap<&String, usize> = self.order.iter().enumerate().map(|(i, p)| (p, i)).collect();
        s.images = Arc::new(self.cache.iter().filter_map(|(p, img)| pos.get(p).map(|i| (*i, img.clone()))).collect());
        s.refused = Arc::new(self.order.iter().enumerate()
            .filter_map(|(i, p)| self.index.records.get(p).and_then(|r| r.facts.refused.clone()).map(|w| (i, atrium_image::clean_words(&w))))
            .collect());
        s.status = self.status();
        s.note = if self.root.is_none() {
            "Photos may not look at your Pictures folder. Allow it in Settings, under Apps.".into()
        } else if self.walked && self.order.is_empty() {
            "No pictures yet. Pictures you save in your Pictures folder show here.".into()
        } else {
            String::new()
        };
        s.viewing = self.viewing.and_then(|i| self.order.get(i).map(|p| (i, p))).map(|(i, p)| {
            let mut v = Viewing { index: i, count: self.order.len(), title: names::shown(file_name(p)), removing: self.removing.as_deref() == Some(p), ..Viewing::default() };
            let rec = self.index.records.get(p);
            let when = rec.map(|r| r.when()).unwrap_or_else(|| self.when(p));
            let said = match rec.map(|r| (r.facts.taken.is_some(), r.facts.original)) {
                Some((true, true)) => "taken",
                Some((true, false)) => "changed",
                _ => "added",
            };
            v.status = match &self.said {
                Some(w) => w.clone(),
                None => format!("{} of {} · {said} {}", i + 1, self.order.len(), day_words(&when)),
            };
            match &self.full {
                Some((fp, Ok((tiles, natural)))) if fp == p => {
                    v.tiles = tiles.clone();
                    v.natural = Some(*natural);
                }
                Some((fp, Err(why))) if fp == p => {
                    v.note = format!("{} can't be shown. The decoder says: {}", v.title, atrium_image::clean_words(why));
                }
                _ => v.note = "Opening…".into(),
            }
            v
        });
        self.view.shown.set(s);
    }

    fn relayout(&mut self, width: f32) {
        let mut months: Vec<(String, usize)> = Vec::new();
        for p in &self.order {
            let label = month_label(&self.when(p));
            match months.last_mut() {
                Some((l, n)) if *l == label => *n += 1,
                _ => months.push((label, 1)),
            }
        }
        let (rows, h, cols) = layout(&months, width);
        let mut s = self.view.shown.get_cloned();
        s.rows = Arc::new(rows);
        s.content_h = h;
        s.cols = cols;
        s.names = Arc::new(self.order.iter().map(|p| names::shown(file_name(p))).collect());
        self.view.shown.set(s);
        self.laid_out = Some((self.order.len(), width));
        self.generation += 1;
    }

    fn status(&self) -> String {
        if let Some(w) = &self.said {
            return w.clone();
        }
        if self.root.is_none() {
            return "No pictures folder".into();
        }
        if !self.walked {
            return "Looking in Pictures…".into();
        }
        let n = self.order.len();
        let mut s = format!("{n} {}", if n == 1 { "picture" } else { "pictures" });
        if let Some(why) = &self.no_decoder {
            s.push_str(&format!(" · the image decoder isn't there ({})", atrium_image::clean_words(why)));
        } else {
            let left = self.queue.len() + usize::from(self.in_flight.is_some());
            if left > 0 {
                s.push_str(&format!(" · making thumbnails, {left} to go"));
            }
        }
        if self.left_out > 0 {
            s.push_str(&format!(" · {} left out (links, too deep, or unreadable)", self.left_out));
        }
        s
    }
}

/// The last name of a `/`-separated path.
pub fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}
