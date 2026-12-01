//! Presenting (officina.md §9.1, §16.33 O6d): the slideshow full screen on
//! one monitor and the presenter view (current slide, next, notes, timer,
//! clock, a sorter to jump) on another.
//!
//! Every slide kept resident ([`Show::resident`]: the one shown, the next
//! and the previous) is a layer of its own (a Fresco scene group), and each
//! shape a build moves is a layer inside it. A transition or a build is a
//! set of declarative animation tracks ([`pergola::anim`]) on those layers,
//! run by frescod on its own clock: the app sets every layer to its end
//! state in the frame the tracks start with and the tracks cover the way
//! there, so a busy (or stopped) app never stalls a transition. A slide
//! going out holds at full opacity for the transition (a `STEP` track),
//! then shows its own state, hidden.
//!
//! Video plays in Limen's `media-player` (limen.md §2.2): once a slide with
//! a video has arrived, the player is placed over the video's box and
//! handed the file.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fresco_protocol::DisplayOutput;
use officina_slides::draw::{self, DrawItem, Notes, Part};
use officina_slides::model::{Build, Deck, Dir, Effect, MediaId, ShapeId, TextBody, Transition, TransitionKind};
use officina_slides::show::{self, Go, Planned, Show};
use officina_text::layout::Fonts;
use officina_text::model::{ListKind, Para};
use pergola::anim::{curve, Offset, Track, Value};
use pergola::embed::{EmbedId, Embeds};
use pergola::geom::Rect;
use pergola::layout::FlexStyle;
use pergola::node::{Node, NodeId};
use pergola::theme::{font, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::Button;
use pergola::window::StepResult;
use pergola::{App, Color, SizeSpec, TextStyle, Window, WindowDesc};

use crate::render::{self, Place};

/// The most videos playing on one slide.
pub const MAX_VIDEOS: usize = 2;
/// Video slots in the slideshow window.
const VIDEO_SLOT: u64 = 100;
/// The longest a track runs (the protocol's cap).
const MAX_MS: u32 = fresco_protocol::ANIM_MAX_MS;

// ── Monitors and the stage ─────────────────────────────────────────────

/// Which monitors show the slideshow and the presenter view, as indices
/// into `outs`: the slideshow goes to an external monitor that is not the
/// first (a projector), the presenter view to the first. One monitor: the
/// slideshow only.
pub fn pick(outs: &[DisplayOutput]) -> (Option<usize>, Option<usize>) {
    match outs.len() {
        0 => (None, None),
        1 => (Some(0), None),
        _ => {
            let a = outs
                .iter()
                .position(|o| !o.internal && !o.primary)
                .or_else(|| outs.iter().position(|o| !o.primary))
                .unwrap_or(1);
            let p = outs.iter().enumerate().position(|(i, o)| i != a && o.primary).or_else(|| (0..outs.len()).find(|&i| i != a));
            (Some(a), p)
        }
    }
}

/// The slide fitted into `r`, centred: its box and its [`Place`] (points).
pub fn fit(size: (i64, i64), r: Rect) -> (Rect, Place) {
    let (sw, sh) = (size.0.max(1) as f64, size.1.max(1) as f64);
    let k = (r.w() as f64 / sw).min(r.h() as f64 / sh).max(1e-9);
    let (w, h) = (sw * k, sh * k);
    let x = r.x() as f64 + (r.w() as f64 - w) / 2.0;
    let y = r.y() as f64 + (r.h() as f64 - h) / 2.0;
    (Rect::new(x as f32, y as f32, w as f32, h as f32), Place { k, x, y })
}

// ── Transitions and builds as tracks ───────────────────────────────────

/// Whether the slide going out is drawn over the one coming in.
pub fn old_on_top(kind: TransitionKind) -> bool {
    matches!(kind, TransitionKind::Uncover(_) | TransitionKind::Split { out: false, .. } | TransitionKind::Zoom { out: true })
}

/// A unit step toward `d`.
fn toward(d: Dir) -> (f32, f32) {
    match d {
        Dir::Left => (-1.0, 0.0),
        Dir::Right => (1.0, 0.0),
        Dir::Up => (0.0, -1.0),
        Dir::Down => (0.0, 1.0),
    }
}

fn ms(v: u32) -> u32 {
    v.clamp(1, MAX_MS)
}

/// The tracks of a slide transition from layer `old` to layer `new` over a
/// stage `stage` (the layers' parent coordinates).
pub fn transition_tracks(kind: TransitionKind, dur: u32, old: Option<NodeId>, new: NodeId, stage: Rect) -> Vec<Track> {
    if matches!(kind, TransitionKind::Cut) || dur == 0 {
        return Vec::new();
    }
    let d = ms(dur);
    let mut t = Vec::new();
    // The old slide stays as it was until the new one is all there.
    if let Some(o) = old {
        t.push(Track::new(o, d, Value::Opacity { from: 1.0, to: 0.0 }).curve(curve::STEP));
    }
    let (w, h) = (stage.w(), stage.h());
    let (cx, cy) = (w / 2.0, h / 2.0);
    let by = |dir: Dir, s: f32| {
        let (x, y) = toward(dir);
        Offset::by(x * w * s, y * h * s)
    };
    match kind {
        TransitionKind::Cut => {}
        TransitionKind::Fade => t.push(Track::new(new, d, Value::Opacity { from: 0.0, to: 1.0 })),
        TransitionKind::Dissolve => t.push(Track::new(new, d, Value::Opacity { from: 0.0, to: 1.0 }).curve(curve::LINEAR)),
        TransitionKind::Push(dir) => {
            t.push(Track::new(new, d, Value::Offset { from: by(dir, -1.0), to: Offset::NONE }));
            if let Some(o) = old {
                t.push(Track::new(o, d, Value::Offset { from: Offset::NONE, to: by(dir, 1.0) }));
            }
        }
        TransitionKind::Cover(dir) => t.push(Track::new(new, d, Value::Offset { from: by(dir, -1.0), to: Offset::NONE })),
        TransitionKind::Uncover(dir) => {
            if let Some(o) = old {
                t.push(Track::new(o, d, Value::Offset { from: Offset::NONE, to: by(dir, 1.0) }));
            }
        }
        TransitionKind::Wipe(dir) => {
            let from = match dir {
                Dir::Right => Rect::new(stage.x(), stage.y(), 0.0, h),
                Dir::Left => Rect::new(stage.x() + w, stage.y(), 0.0, h),
                Dir::Down => Rect::new(stage.x(), stage.y(), w, 0.0),
                Dir::Up => Rect::new(stage.x(), stage.y() + h, w, 0.0),
            };
            t.push(Track::new(new, d, Value::Clip { from, to: stage }));
        }
        TransitionKind::Split { vertical, out } => {
            let line = if vertical { Rect::new(stage.x() + cx, stage.y(), 0.0, h) } else { Rect::new(stage.x(), stage.y() + cy, w, 0.0) };
            if out {
                t.push(Track::new(new, d, Value::Clip { from: line, to: stage }));
            } else if let Some(o) = old {
                // In: the old slide closes toward the middle, over the new.
                t.push(Track::new(o, d, Value::Clip { from: stage, to: line }));
            }
        }
        TransitionKind::Zoom { out: false } => {
            t.push(Track::new(new, d, Value::Offset { from: Offset::scaled_about(0.3, cx, cy), to: Offset::NONE }));
            t.push(Track::new(new, d, Value::Opacity { from: 0.0, to: 1.0 }));
        }
        TransitionKind::Zoom { out: true } => {
            if let Some(o) = old {
                // The old slide's hold is replaced by a fade as it grows.
                t.retain(|x| x.node != o);
                t.push(Track::new(o, d, Value::Offset { from: Offset::NONE, to: Offset::scaled_about(1.6, cx, cy) }));
                t.push(Track::new(o, d, Value::Opacity { from: 1.0, to: 0.0 }));
            }
        }
    }
    t
}

/// The tracks of one step's builds, `delay` ms in. `layer` names each moved
/// shape's layer; `bounds` its box on the stage (relative to the stage's
/// corner, points); `stage` is the stage's size.
pub fn build_tracks(builds: &[Build], step: &[Planned], delay: u32, layer: impl Fn(ShapeId) -> Option<NodeId>, bounds: impl Fn(ShapeId) -> Option<Rect>, stage: (f32, f32)) -> Vec<Track> {
    let mut t = Vec::new();
    for p in step {
        let b = &builds[p.build];
        let Some(node) = layer(b.shape) else { continue };
        let at = delay.saturating_add(p.start_ms).min(MAX_MS);
        let d = ms(b.ms);
        let r = bounds(b.shape).unwrap_or(Rect::new(0.0, 0.0, stage.0, stage.1));
        let exit = matches!(b.effect, Effect::Disappear | Effect::FadeOut);
        if at > 0 {
            let hold = if exit { 1.0 } else { 0.0 };
            t.push(Track::new(node, at, Value::Opacity { from: hold, to: hold }).curve(curve::STEP));
        }
        let mut add = |tr: Track| t.push(tr.delay(at));
        match b.effect {
            Effect::Appear => add(Track::new(node, 1, Value::Opacity { from: 0.0, to: 1.0 }).curve(curve::STEP)),
            Effect::Disappear => add(Track::new(node, 1, Value::Opacity { from: 1.0, to: 0.0 }).curve(curve::STEP)),
            Effect::Fade => add(Track::new(node, d, Value::Opacity { from: 0.0, to: 1.0 })),
            Effect::FadeOut => add(Track::new(node, d, Value::Opacity { from: 1.0, to: 0.0 })),
            Effect::FlyIn(from) => {
                if at > 0 {
                    add(Track::new(node, 1, Value::Opacity { from: 0.0, to: 1.0 }).curve(curve::STEP));
                }
                // From just past the stage's edge on that side.
                let o = match from {
                    Dir::Left => Offset::by(-(r.x() + r.w()), 0.0),
                    Dir::Right => Offset::by(stage.0 - r.x(), 0.0),
                    Dir::Up => Offset::by(0.0, -(r.y() + r.h())),
                    Dir::Down => Offset::by(0.0, stage.1 - r.y()),
                };
                add(Track::new(node, d, Value::Offset { from: o, to: Offset::NONE }).curve(curve::EASE_OUT));
            }
            Effect::Wipe(from) => {
                if at > 0 {
                    add(Track::new(node, 1, Value::Opacity { from: 0.0, to: 1.0 }).curve(curve::STEP));
                }
                let c = match from {
                    Dir::Left => Rect::new(r.x(), r.y(), 0.0, r.h()),
                    Dir::Right => Rect::new(r.x() + r.w(), r.y(), 0.0, r.h()),
                    Dir::Up => Rect::new(r.x(), r.y(), r.w(), 0.0),
                    Dir::Down => Rect::new(r.x(), r.y() + r.h(), r.w(), 0.0),
                };
                add(Track::new(node, d, Value::Clip { from: c, to: r }).curve(curve::LINEAR));
            }
            Effect::Zoom => {
                let (cx, cy) = (r.x() + r.w() / 2.0, r.y() + r.h() / 2.0);
                add(Track::new(node, d, Value::Offset { from: Offset::scaled_about(0.1, cx, cy), to: Offset::NONE }).curve(curve::EASE_OUT));
                add(Track::new(node, d, Value::Opacity { from: 0.0, to: 1.0 }));
            }
        }
    }
    t.truncate(fresco_protocol::ANIM_MAX_TRACKS);
    t
}

/// How long `tracks` run, ms.
pub fn tracks_ms(tracks: &[Track]) -> u32 {
    tracks.iter().map(|t| t.delay_ms.saturating_add(t.duration_ms)).max().unwrap_or(0)
}

// ── Keys ───────────────────────────────────────────────────────────────

/// What a key or button asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Next,
    Prev,
    /// A slide by deck index, hidden or not.
    GoTo(usize),
    First,
    Last,
    /// A digit typed (a slide number, ended by Enter).
    Digit(u8),
    /// Clears a partially typed slide number without leaving the current slide.
    ClearTyped,
    Enter,
    /// The screen black (or white): toggles.
    Black,
    White,
    /// Pause or resume the presenter elapsed timer.
    ToggleTimer,
    /// Reset the presenter elapsed timer to 0:00.
    ResetTimer,
    /// Toggle the multi-column slide overview grid (`G`).
    ToggleGrid,
    /// Scroll presenter speaker notes vertically (signed wheel delta px).
    ScrollNotes(i32),
    /// Adjust presenter speaker notes font size (`delta` pt).
    NotesFont(i8),
    /// Scroll presenter slide overview grid vertically (signed wheel delta px).
    ScrollGrid(i32),
    Exit,
}

/// The action for a key press, by HID usage.
pub fn act_of_key(hid: u16) -> Option<Act> {
    Some(match hid {
        0x4F | 0x51 | 0x2C | 0x4E | 0x11 => Act::Next,
        0x50 | 0x52 | 0x4B | 0x13 | 0x2A => Act::Prev,
        0x28 | 0x58 => Act::Enter,
        0x29 => Act::Exit,
        0x05 | 0x37 => Act::Black,
        0x1A | 0x36 => Act::White,
        0x17 => Act::ToggleTimer,
        0x15 => Act::ResetTimer,
        0x0A => Act::ToggleGrid,
        0x4A => Act::First,
        0x4D => Act::Last,
        0x1E..=0x26 => Act::Digit((hid - 0x1E + 1) as u8),
        0x27 => Act::Digit(0),
        0x59..=0x61 => Act::Digit((hid - 0x59 + 1) as u8),
        0x62 => Act::Digit(0),
        _ => return None,
    })
}

// ── The show's state, shared by both windows ───────────────────────────

/// One slide, ready to present.
pub struct Ready {
    pub parts: Vec<Part>,
    pub builds: Vec<Build>,
    pub steps: Vec<Vec<Planned>>,
    pub notes: String,
    pub notes_body: Option<TextBody>,
    pub hidden: bool,
    pub transition: Option<Transition>,
}

impl Ready {
    /// The items that show once `done` steps have played.
    fn items_at(&self, done: usize) -> Vec<DrawItem> {
        self.parts
            .iter()
            .filter(|p| p.shape.is_none_or(|s| show::shown(&self.builds, &self.steps, s, done)))
            .flat_map(|p| p.items.iter().cloned())
            .collect()
    }

    /// The videos, in drawing order: (media, transform, w, h).
    fn videos(&self) -> Vec<(MediaId, draw::Xform, f64, f64)> {
        self.parts
            .iter()
            .flat_map(|p| p.items.iter())
            .filter_map(|it| match it {
                DrawItem::Video { xf, w, h, media, .. } => Some((*media, *xf, *w, *h)),
                _ => None,
            })
            .take(MAX_VIDEOS)
            .collect()
    }
}

#[derive(Default)]
struct RenderCache {
    epoch: u64,
    audience: HashMap<(usize, usize), CachedAudiencePart>,
    thumbs: HashMap<(u64, usize), CachedThumb>,
    notes: HashMap<(usize, u32, u32), CachedNotes>,
}

#[derive(Clone)]
struct NoteRun {
    rect: Rect,
    text: String,
    style: TextStyle,
    underline: bool,
}

struct CachedNotes {
    runs: Vec<NoteRun>,
    total_h: f32,
}

struct CachedAudiencePart {
    place_bits: [u64; 3],
    scale_bits: u64,
    nodes: Vec<Node>,
}

struct CachedThumb {
    done: usize,
    rect_bits: [u32; 4],
    scale_bits: u64,
    nodes: Vec<Node>,
}

impl RenderCache {
    fn sync_epoch(&mut self) {
        let e = render::cache_epoch();
        if self.epoch != e {
            self.epoch = e;
            self.audience.clear();
            self.thumbs.clear();
        }
    }
}

pub struct Stage {
    pub deck: Deck,
    pub deck_key: u64,
    fonts: Rc<dyn Fonts>,
    pub show: Show,
    ready: HashMap<usize, Rc<Ready>>,
    /// The slides drawn (their layers kept), the last on top.
    pub resident: Vec<usize>,
    /// The slide drawn over the others while a transition runs.
    pub top: Option<usize>,
    /// The slide at full opacity (`None`: none, at the end screen).
    pub visible: Option<usize>,
    /// Steps drawn as played, by slide.
    pub done: HashMap<usize, usize>,
    /// Black or white over everything (B, W).
    pub blank: Option<Color>,
    pub ended: bool,
    /// The layers of the last slideshow paint: (slide, moved shape).
    pub ids: HashMap<(usize, Option<ShapeId>), NodeId>,
    /// The slide whose videos have players on them.
    pub playing: Option<usize>,
    /// The windows' sizes, points, and the slideshow's scale.
    pub audience: (f32, f32),
    pub presenter: (f32, f32),
    pub scale: f64,
    pub started: Instant,
    pub paused: bool,
    pub elapsed_base: Duration,
    /// A slide number being typed.
    pub typed: String,
    /// Speaker notes vertical scroll offset (px) and base font size (pt).
    pub notes_scroll: f32,
    pub notes_font: f32,
    /// Whether the presenter shows the multi-column slide overview grid (`G`).
    pub show_grid: bool,
    pub grid_scroll: f32,
    pub acts: Arc<Mutex<Vec<Act>>>,
    render_cache: RefCell<RenderCache>,
}

impl Stage {
    pub fn new(deck: Deck, deck_key: u64, fonts: Rc<dyn Fonts>) -> Stage {
        let show = Show::new(&deck);
        Stage {
            deck,
            deck_key,
            fonts,
            show,
            ready: HashMap::new(),
            resident: Vec::new(),
            top: None,
            visible: None,
            done: HashMap::new(),
            blank: None,
            ended: false,
            ids: HashMap::new(),
            playing: None,
            audience: (1280.0, 720.0),
            presenter: (0.0, 0.0),
            scale: 1.0,
            started: Instant::now(),
            paused: false,
            elapsed_base: Duration::ZERO,
            typed: String::new(),
            notes_scroll: 0.0,
            notes_font: 17.0,
            show_grid: false,
            grid_scroll: 0.0,
            acts: Arc::new(Mutex::new(Vec::new())),
            render_cache: RefCell::new(RenderCache::default()),
        }
    }

    pub fn timer_elapsed(&self) -> Duration {
        if self.paused {
            self.elapsed_base
        } else {
            self.elapsed_base + self.started.elapsed()
        }
    }

    pub fn next_cue(&mut self) -> String {
        let n = self.deck.slide_count();
        if n == 0 || self.ended {
            return "Next: End of show".into();
        }
        let cur = self.show.slide;
        let auto = self.ready(cur).transition.and_then(|t| t.after_ms);
        let auto_tag = auto.map(|ms| format!(" · Auto {:.1}s", ms as f64 / 1000.0)).unwrap_or_default();
        let steps = self.steps_of(cur);
        if self.show.done < steps {
            return format!("Next: Build {} of {steps}{auto_tag}", self.show.done + 1);
        }
        match self.next_slide() {
            Some(ni) => format!("Next: Slide {} of {n}{auto_tag}", ni + 1),
            None => format!("Next: End of show{auto_tag}"),
        }
    }

    /// Slide `i` ready to draw (its display list cut into parts).
    pub fn ready(&mut self, i: usize) -> Rc<Ready> {
        if let Some(r) = self.ready.get(&i) {
            return r.clone();
        }
        let (builds, notes, notes_body, hidden, transition) = match self.deck.slide(i) {
            Ok(s) => (s.builds.clone(), s.notes.as_ref().map(|n| n.text()).unwrap_or_default(), s.notes.clone(), s.hidden, s.transition),
            Err(_) => (Vec::new(), String::new(), None, false, None),
        };
        let moved = show::moved(&builds);
        let parts = draw::draw_slide_parts(&mut self.deck, i, &moved, &*self.fonts, &mut Notes::default()).unwrap_or_default();
        let steps = show::steps(&builds);
        let r = Rc::new(Ready { parts, builds, steps, notes, notes_body, hidden, transition });
        if self.ready.len() > 48 {
            let keep: Vec<usize> = self.wanted();
            self.ready.retain(|k, _| keep.contains(k));
        }
        self.ready.insert(i, r.clone());
        r
    }

    /// The steps slide `i` has.
    pub fn steps_of(&mut self, i: usize) -> usize {
        self.ready(i).steps.len()
    }

    /// The slides the sorter shows: a window of them round the current.
    pub fn sorter(&self) -> std::ops::Range<usize> {
        let n = self.deck.slide_count();
        let fit = (((self.presenter.0 - 32.0) / SORT_ROOM).floor() as usize).max(1);
        let first = self.show.slide.saturating_sub(fit / 2).min(n.saturating_sub(fit));
        first..(first + fit).min(n)
    }

    /// Every slide either window draws now.
    fn wanted(&self) -> Vec<usize> {
        let mut v = self.resident.clone();
        if self.presenter.0 > 0.0 {
            if self.show_grid {
                let n = self.deck.slide_count().min(128);
                v.extend(0..n);
            } else {
                v.extend(self.sorter());
            }
        }
        v
    }

    /// Readies every slide the windows draw.
    pub fn prepare(&mut self) {
        for i in self.wanted() {
            self.ready(i);
        }
        if let Some(n) = self.next_slide() {
            self.ready(n);
        }
    }

    /// What the next press shows: (slide, steps played then), or `None` at
    /// the end.
    pub fn next_view(&mut self) -> Option<(usize, usize)> {
        if self.ended || self.deck.slide_count() == 0 {
            return None;
        }
        let cur = self.show.slide;
        if self.show.done < self.steps_of(cur) {
            return Some((cur, self.show.done + 1));
        }
        self.next_slide().map(|n| (n, 1))
    }

    fn next_slide(&mut self) -> Option<usize> {
        let n = self.deck.slide_count();
        ((self.show.slide + 1)..n).find(|&i| !self.deck.slide(i).map(|s| s.hidden).unwrap_or(false))
    }

    /// The stage on the slideshow window.
    pub fn stage(&self) -> (Rect, Place) {
        fit(self.deck.size, Rect::new(0.0, 0.0, self.audience.0, self.audience.1))
    }

    /// Shape `shape`'s box on slide `i`, relative to the stage's corner.
    fn shape_bounds(&mut self, i: usize, shape: ShapeId) -> Option<Rect> {
        let (stage, place) = self.stage();
        let slide = self.deck.slide(i).ok()?.clone();
        let (m, w, h) = draw::shape_box(&self.deck, officina_slides::resolve::Owner::Slide(slide.layout), &slide.shapes, shape)?;
        let r = render::bounds(&draw::mul(&place.xform(), &m), w, h);
        Some(Rect::new(r.x() - stage.x(), r.y() - stage.y(), r.w().max(1.0), r.h().max(1.0)))
    }

    /// The tracks for step `step` of slide `i`, `delay` ms in.
    pub fn step_tracks(&mut self, i: usize, step: usize, delay: u32) -> Vec<Track> {
        let r = self.ready(i);
        let Some(planned) = r.steps.get(step) else { return Vec::new() };
        let mut boxes = HashMap::new();
        for p in planned {
            let s = r.builds[p.build].shape;
            if let std::collections::hash_map::Entry::Vacant(e) = boxes.entry(s) {
                e.insert(self.shape_bounds(i, s));
            }
        }
        let (stage, _) = self.stage();
        build_tracks(&r.builds, planned, delay, |s| self.ids.get(&(i, Some(s))).copied(), |s| boxes.get(&s).copied().flatten(), (stage.w(), stage.h()))
    }
}

fn text(size: f32, weight: Weight, color: Color) -> TextStyle {
    TextStyle { family: font::SANS.into(), size, weight, color }
}

fn free(ctx: &mut Ctx, id: NodeId) {
    ctx.set_flex(id, FlexStyle { free: true, ..FlexStyle::default() });
}

const BLACK: Color = Color { r: 0.0, g: 0.0, b: 0.0, a: 1.0 };

// ── The slideshow window ───────────────────────────────────────────────

pub struct Audience(pub Rc<RefCell<Stage>>);

impl View for Audience {
    fn render(&self, ctx: &mut Ctx) {
        let mut st = self.0.borrow_mut();
        let (w, h) = st.audience;
        let root = ctx.push(Node::vstack(Rect::new(0.0, 0.0, w, h), 0.0));
        free(ctx, root);
        ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: BLACK, radius: 0.0 });
        let (stage, place) = st.stage();
        let place_bits = [place.k.to_bits(), place.x.to_bits(), place.y.to_bits()];
        let scale_bits = st.scale.to_bits();
        let mut order = st.resident.clone();
        if let Some(t) = st.top.filter(|t| order.contains(t)) {
            order.retain(|&s| s != t);
            order.push(t);
        }
        let ended = st.ended;
        let visible = st.visible;
        let blank = st.blank;
        let Stage { deck, deck_key, ready, resident, done: done_map, ids, playing, scale, render_cache, .. } = &mut *st;
        ids.clear();
        let mut cache = render_cache.borrow_mut();
        cache.sync_epoch();
        for s in order {
            let Some(r) = ready.get(&s).cloned() else { continue };
            let on = visible == Some(s) && !ended;
            ctx.key(1 + s as u64);
            let layer = ctx.push(Node::layer(stage, if on { 1.0 } else { 0.0 }, true));
            free(ctx, layer);
            ids.insert((s, None), layer);
            let done = done_map.get(&s).copied().unwrap_or(0);
            for (part_idx, part) in r.parts.iter().enumerate() {
                let entry = cache.audience.entry((s, part_idx)).or_insert_with(|| {
                    let mut nodes = Vec::new();
                    render::nodes(deck, *deck_key, &part.items, place, *scale, &mut nodes);
                    CachedAudiencePart { place_bits, scale_bits, nodes }
                });
                if entry.place_bits != place_bits || entry.scale_bits != scale_bits {
                    entry.nodes.clear();
                    render::nodes(deck, *deck_key, &part.items, place, *scale, &mut entry.nodes);
                    entry.place_bits = place_bits;
                    entry.scale_bits = scale_bits;
                }
                match part.shape {
                    None => {
                        for n in &entry.nodes {
                            ctx.add(n.clone());
                        }
                    }
                    Some(sh) => {
                        let shown = show::shown(&r.builds, &r.steps, sh, done);
                        ctx.key((1 << 40) + sh as u64);
                        // Clip to `stage` (matching the parent slide layer) so frescod
                        // pre-warms hidden build layers ahead of Go::Step.
                        let l = ctx.push(Node::layer(stage, if shown { 1.0 } else { 0.0 }, true));
                        free(ctx, l);
                        for n in &entry.nodes {
                            ctx.add(n.clone());
                        }
                        ctx.pop();
                        ids.insert((s, Some(sh)), l);
                    }
                }
            }
            if *playing == Some(s) {
                for (n, (_, xf, vw, vh)) in r.videos().into_iter().enumerate() {
                    let b = render::bounds(&draw::mul(&place.xform(), &xf), vw, vh);
                    ctx.key((2 << 40) + n as u64);
                    let id = ctx.add(Node::Rect { rect: b, fill: Color::TRANSPARENT, radius: 0.0 });
                    ctx.slot(id, VIDEO_SLOT + n as u64);
                }
            }
            ctx.pop();
        }
        if cache.audience.len() > 64 {
            cache.audience.retain(|&(s, _), _| resident.contains(&s));
        }
        drop(cache);
        if ended {
            ctx.key(3 << 40);
            ctx.add(Node::Text { rect: Rect::new(24.0, 24.0, (w - 48.0).max(0.0), 28.0), content: "End of slide show. Click or press a key to exit.".into(), style: text(18.0, Weight::Regular, Color::rgba(0.7, 0.7, 0.7, 1.0)) });
        }
        if let Some(c) = blank {
            ctx.key(4 << 40);
            ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: c, radius: 0.0 });
        }
        ctx.pop();
    }
}

// ── The presenter view ─────────────────────────────────────────────────

/// The sorter's thumbnail width and the room each takes.
const SORT_W: f32 = 120.0;
const SORT_ROOM: f32 = 132.0;

pub struct Presenter(pub Rc<RefCell<Stage>>);

/// `h:mm:ss`.
pub fn elapsed(d: Duration) -> String {
    let s = d.as_secs();
    format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// The local time of day, `HH:MM`.
fn clock() -> String {
    // SAFETY: time and localtime_r only write the struct handed to them.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return String::new();
        }
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    }
}

/// Slide `i` with `done` steps played, fitted into `r` on black: a group
/// of its own, keyed by `role`, the slide and the steps, so a different
/// slide (or step) is a new group and the old one goes whole.
fn thumb(ctx: &mut Ctx, st: &Stage, role: u64, i: usize, done: usize, r: Rect) {
    ctx.key((role << 48) | ((i as u64) << 16) | (done as u64 & 0xFFFF));
    let g = ctx.push(Node::layer(r, 1.0, true));
    free(ctx, g);
    ctx.add(Node::Rect { rect: r, fill: BLACK, radius: 0.0 });
    if let Some(ready) = st.ready.get(&i) {
        let rect_bits = [r.x().to_bits(), r.y().to_bits(), r.w().to_bits(), r.h().to_bits()];
        let scale_bits = st.scale.to_bits();
        let mut cache = st.render_cache.borrow_mut();
        cache.sync_epoch();
        let entry = cache.thumbs.entry((role, i)).or_insert_with(|| {
            let (_, place) = fit(st.deck.size, r);
            let mut nodes = Vec::new();
            render::nodes(&st.deck, st.deck_key, &ready.items_at(done), place, st.scale, &mut nodes);
            CachedThumb { done, rect_bits, scale_bits, nodes }
        });
        if entry.done != done || entry.rect_bits != rect_bits || entry.scale_bits != scale_bits {
            let (_, place) = fit(st.deck.size, r);
            entry.nodes.clear();
            render::nodes(&st.deck, st.deck_key, &ready.items_at(done), place, st.scale, &mut entry.nodes);
            entry.done = done;
            entry.rect_bits = rect_bits;
            entry.scale_bits = scale_bits;
        }
        for n in &entry.nodes {
            ctx.add(n.clone());
        }
    }
    ctx.pop();
}

fn legible_note_color(rgb: u32, fg: Color) -> Color {
    let r = ((rgb >> 16) & 0xFF) as f32 / 255.0;
    let g = ((rgb >> 8) & 0xFF) as f32 / 255.0;
    let b = (rgb & 0xFF) as f32 / 255.0;
    let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    if lum < 0.25 { fg } else { Color::rgba(r, g, b, 1.0) }
}

fn layout_notes(body: Option<&TextBody>, plain: &str, rw: f32, base_size: f32, fg: Color, dim: Color) -> CachedNotes {
    let mut runs = Vec::new();
    let max_w = (rw - 12.0).max(40.0);
    let base_style = text(base_size, Weight::Regular, fg);
    let lh = pergola::text::line_height(&base_style).max(16.0);
    let mut dy = 0.0f32;
    let mut counters = [0u32; 9];

    let push_wrapped_para = |runs: &mut Vec<NoteRun>, dy: &mut f32, indent: f32, prefix: Option<String>, segments: Vec<(String, TextStyle, bool)>| {
        let avail = (max_w - indent).max(40.0);
        let mut cx = indent;
        if let Some(pref) = prefix {
            let pstyle = text(base_size, Weight::Semibold, dim);
            let pw = pergola::text::measure(&pref, &pstyle).w.min(avail * 0.4);
            runs.push(NoteRun { rect: Rect::new(indent, *dy, pw.max(8.0), lh), text: pref, style: pstyle, underline: false });
            cx += pw;
        }
        let content_start_x = cx;
        let mut line_has_text = false;
        for (seg_text, st, ul) in segments {
            let seg_lh = pergola::text::line_height(&st).max(lh);
            for (wi, piece) in seg_text.split_inclusive(' ').enumerate() {
                if piece.is_empty() {
                    continue;
                }
                let trimmed = if !line_has_text && wi > 0 { piece.trim_start() } else { piece };
                let w = pergola::text::measure(trimmed, &st).w;
                if line_has_text && cx + w > indent + avail {
                    *dy += seg_lh;
                    cx = if indent + 14.0 <= indent + avail * 0.5 { content_start_x } else { indent };
                    line_has_text = false;
                }
                let word = if !line_has_text { trimmed.trim_start() } else { trimmed };
                if word.is_empty() {
                    continue;
                }
                let ww = pergola::text::measure(word, &st).w;
                let append = runs.last_mut().filter(|prev| {
                    prev.rect.y() == *dy && prev.style == st && prev.underline == ul && (prev.rect.x() + prev.rect.w() - cx).abs() < 0.5
                });
                if let Some(prev) = append {
                    prev.text.push_str(word);
                    prev.rect = Rect::new(prev.rect.x(), prev.rect.y(), prev.rect.w() + ww, seg_lh);
                } else {
                    runs.push(NoteRun { rect: Rect::new(cx, *dy, ww.max(1.0), seg_lh), text: word.to_string(), style: st.clone(), underline: ul });
                }
                cx += ww;
                line_has_text = true;
            }
        }
        *dy += lh + 6.0;
    };

    if let Some(body) = body {
        let mut any = false;
        let nb = body.doc.blocks.len();
        for bi in 0..nb {
            let Some(p) = body.doc.para(bi) else { continue };
            if p.text.is_empty() && nb == 1 {
                continue;
            }
            any = true;
            let lvl = (p.style as usize).min(8);
            let prefix = match &p.props.list {
                Some(Some(r)) => match r.kind {
                    ListKind::Numbered => {
                        counters[lvl] += 1;
                        counters[lvl + 1..].fill(0);
                        Some(format!("{}. ", counters[lvl]))
                    }
                    ListKind::Bullet => {
                        counters.fill(0);
                        Some("• ".to_string())
                    }
                },
                _ => {
                    counters.fill(0);
                    None
                }
            };
            let indent = (lvl as f32).min(4.0) * 14.0;
            let segs = para_note_segments(&body.doc, p, base_size, fg);
            push_wrapped_para(&mut runs, &mut dy, indent, prefix, segs);
        }
        if !any {
            push_wrapped_para(&mut runs, &mut dy, 0.0, None, vec![("No notes.".into(), text(base_size, Weight::Regular, dim), false)]);
        }
    } else if plain.trim().is_empty() {
        push_wrapped_para(&mut runs, &mut dy, 0.0, None, vec![("No notes.".into(), text(base_size, Weight::Regular, dim), false)]);
    } else {
        for para in plain.split('\n') {
            push_wrapped_para(&mut runs, &mut dy, 0.0, None, vec![(para.to_string(), base_style.clone(), false)]);
        }
    }

    CachedNotes { runs, total_h: (dy - 6.0).max(lh) }
}

fn para_note_segments(doc: &officina_text::model::TextDoc, p: &Para, base_size: f32, fg: Color) -> Vec<(String, TextStyle, bool)> {
    if p.text.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let len = p.text.len();
    for i in 0..p.runs.len().max(1) {
        let (start, attr_id) = p.runs.get(i).copied().unwrap_or((0, 0));
        let mut s = (start as usize).min(len);
        while s > 0 && !p.text.is_char_boundary(s) {
            s -= 1;
        }
        let mut e = p.runs.get(i + 1).map_or(len, |r| (r.0 as usize).min(len));
        while e < len && !p.text.is_char_boundary(e) {
            e += 1;
        }
        if s >= e {
            continue;
        }
        let attr = doc.attrs.get(attr_id);
        let weight = if attr.bold == Some(true) { Weight::Bold } else { Weight::Regular };
        let family = if attr.italic == Some(true) { "IBMPlexSans-Italic" } else { font::SANS };
        let size = attr.size.map_or(base_size, |hp| (base_size * (hp as f32 / 24.0).clamp(0.85, 1.5)).clamp(11.0, 36.0));
        let color = attr.color.map_or(fg, |c| legible_note_color(c, fg));
        let ul = attr.underline == Some(true);
        out.push((p.text[s..e].to_string(), TextStyle { family: family.into(), size, weight, color }, ul));
    }
    if out.is_empty() {
        out.push((p.text.clone(), text(base_size, Weight::Regular, fg), false));
    }
    out
}

impl View for Presenter {
    fn render(&self, ctx: &mut Ctx) {
        let mut st = self.0.borrow_mut();
        let (w, h) = st.presenter;
        let bg = Color::rgba(0.07, 0.07, 0.08, 1.0);
        let fg = Color::rgba(0.92, 0.92, 0.93, 1.0);
        let dim = Color::rgba(0.62, 0.63, 0.66, 1.0);
        let accent = Color::rgba(0.24, 0.52, 0.98, 1.0);
        let root = ctx.push(Node::vstack(Rect::new(0.0, 0.0, w, h), 0.0));
        free(ctx, root);
        ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: bg, radius: 0.0 });
        let pad = 16.0;
        let n = st.deck.slide_count();
        let cur = st.show.slide;
        // Top line: where, build step/blank cue, how long, what time.
        let steps = if n > 0 { st.steps_of(cur) } else { 0 };
        let mut at = if n == 0 {
            "Empty deck".to_string()
        } else if st.ended {
            "End of the show".to_string()
        } else if steps > 1 {
            format!("Slide {} of {n} · Step {}/{steps}", cur + 1, st.show.done.min(steps))
        } else {
            format!("Slide {} of {n}", cur + 1)
        };
        if let Some(b) = st.blank {
            let tag = if b == BLACK { " · Black screen" } else { " · White screen" };
            at.push_str(tag);
        }
        let at = if st.typed.is_empty() { at } else { format!("{at} · go to {}", st.typed) };
        ctx.add(Node::Text { rect: Rect::new(pad, 12.0, w * 0.4, 26.0), content: at, style: text(18.0, Weight::Semibold, fg) });
        let acts = st.acts.clone();
        if !st.typed.is_empty() {
            let a = acts.clone();
            ctx.key(0x5052_0008);
            Button::secondary("Clear").at((w * 0.42 - 64.0).max(pad + 180.0), 10.0).width(56.0).on_click(move || a.lock().unwrap().push(Act::ClearTyped)).render(ctx);
        }
        let time_str = if st.paused {
            format!("{} (Paused)", elapsed(st.timer_elapsed()))
        } else {
            elapsed(st.timer_elapsed())
        };
        ctx.add(Node::Text { rect: Rect::new(w * 0.42, 12.0, 220.0, 26.0), content: time_str, style: text(18.0, Weight::Semibold, fg) });
        ctx.add(Node::Text { rect: Rect::new(w - pad - 80.0, 12.0, 80.0, 26.0), content: clock(), style: text(18.0, Weight::Regular, dim) });

        let top = 48.0;
        let sorter_h = SORT_W * 0.5625 + 34.0;
        let buttons_y = if st.show_grid { h - 52.0 } else { h - sorter_h - 52.0 };
        let body_h = (buttons_y - top - pad).max(40.0);

        if st.show_grid {
            let grid_rect = Rect::new(pad, top, (w - 2.0 * pad).max(40.0), body_h);
            let cols = ((grid_rect.w() / 196.0).floor() as usize).max(2);
            let gap = 14.0;
            let tw = ((grid_rect.w() - gap * (cols as f32 + 1.0)) / cols as f32).max(80.0);
            let th = tw * st.deck.size.1 as f32 / st.deck.size.0.max(1) as f32;
            let cell_h = th + 28.0;
            let rows = n.div_ceil(cols).max(1);
            let total_h = rows as f32 * (cell_h + gap);
            let max_scroll = (total_h - body_h).max(0.0);
            st.grid_scroll = st.grid_scroll.clamp(0.0, max_scroll);
            let scroll = st.grid_scroll;

            ctx.key(0x5052_0010);
            let grid_layer = ctx.push(Node::layer(grid_rect, 1.0, true));
            free(ctx, grid_layer);
            let grid_hit = ctx.add(Node::Rect { rect: grid_rect, fill: Color::TRANSPARENT, radius: 0.0 });
            let g_acts = acts.clone();
            ctx.on_scroll(grid_hit, move |inp| {
                if let pergola::interaction::ScrollKind::Wheel { dy, .. } = inp.kind {
                    g_acts.lock().unwrap().push(Act::ScrollGrid(dy.round() as i32));
                }
            });
            for i in 0..n {
                let row = i / cols;
                let col = i % cols;
                let x = grid_rect.x() + gap + col as f32 * (tw + gap);
                let y = grid_rect.y() + gap + row as f32 * (cell_h + gap) - scroll;
                if y + cell_h < grid_rect.y() || y > grid_rect.y() + grid_rect.h() {
                    continue;
                }
                let r = Rect::new(x, y, tw, th);
                ctx.key(20_000 + i as u64);
                let border = if i == cur { accent } else { Color::rgba(1.0, 1.0, 1.0, 0.22) };
                let bw = if i == cur { 3.0 } else { 1.0 };
                let hit = ctx.add(Node::Rect { rect: Rect::new(r.x() - bw, r.y() - bw, r.w() + 2.0 * bw, r.h() + 2.0 * bw), fill: border, radius: 3.0 });
                let a = acts.clone();
                ctx.on_click(hit, move || a.lock().unwrap().push(Act::GoTo(i)));
                let steps = st.ready.get(&i).map_or(1, |r| r.steps.len());
                thumb(ctx, &st, 4, i, steps, r);
                let hidden = st.ready.get(&i).is_some_and(|r| r.hidden);
                if hidden {
                    ctx.key((8 << 48) | i as u64);
                    ctx.add(Node::Rect { rect: r, fill: Color::rgba(0.0, 0.0, 0.0, 0.55), radius: 0.0 });
                }
                let label = if hidden { format!("{} (hidden)", i + 1) } else { (i + 1).to_string() };
                ctx.key((9 << 48) | i as u64);
                ctx.add(Node::Text { rect: Rect::new(x, y + th + 6.0, tw, 18.0), content: label, style: text(13.0, Weight::Regular, dim) });
            }
            if max_scroll > 0.0 {
                let bar_h = (grid_rect.h() * (grid_rect.h() / total_h)).clamp(20.0, grid_rect.h());
                let bar_y = grid_rect.y() + (scroll / max_scroll) * (grid_rect.h() - bar_h);
                ctx.add(Node::Rect { rect: Rect::new(grid_rect.x() + grid_rect.w() - 6.0, bar_y, 4.0, bar_h), fill: Color::rgba(1.0, 1.0, 1.0, 0.35), radius: 2.0 });
            }
            ctx.pop();
        } else {
            let cw = ((w - 3.0 * pad) * 0.62).max(40.0);
            // The slide as the audience sees it.
            let done = st.show.done;
            let (cur_box, _) = fit(st.deck.size, Rect::new(pad, top, cw, body_h));
            if st.ended || n == 0 {
                ctx.key(1 << 48);
                ctx.add(Node::Rect { rect: cur_box, fill: BLACK, radius: 0.0 });
            } else {
                thumb(ctx, &st, 1, cur, done, cur_box);
            }
            // Next.
            let rx = 2.0 * pad + cw;
            let rw = (w - rx - pad).max(40.0);
            let next_label = st.next_cue();
            ctx.key(0x5052_0001);
            ctx.add(Node::Text { rect: Rect::new(rx, top, rw, 20.0), content: next_label, style: text(13.0, Weight::Semibold, dim) });
            let nh = rw * st.deck.size.1 as f32 / st.deck.size.0.max(1) as f32;
            let next_box = Rect::new(rx, top + 24.0, rw, nh.min(body_h * 0.48));
            let next_view = st.next_view();
            match next_view {
                Some((i, d)) => {
                    let (b, _) = fit(st.deck.size, next_box);
                    thumb(ctx, &st, 2, i, d, b);
                }
                None => {
                    ctx.key(2 << 48);
                    let g = ctx.push(Node::layer(next_box, 1.0, true));
                    free(ctx, g);
                    ctx.add(Node::Rect { rect: next_box, fill: BLACK, radius: 0.0 });
                    ctx.add(Node::Text { rect: Rect::new(rx + 12.0, next_box.y() + 12.0, rw - 24.0, 20.0), content: "End of the show".into(), style: text(14.0, Weight::Regular, dim) });
                    ctx.pop();
                }
            }
            // Notes: formatted & scrollable inside a clipped layer, cached per (slide, width, font_size).
            let ny = next_box.y() + next_box.h() + pad;
            ctx.key(0x5052_0002);
            ctx.add(Node::Text { rect: Rect::new(rx, ny, (rw - 80.0).max(40.0), 20.0), content: format!("Notes ({}pt)", st.notes_font.round() as u32), style: text(13.0, Weight::Semibold, dim) });
            {
                let a_dec = acts.clone();
                ctx.key(0x5052_0004);
                Button::secondary("A-").at(rx + rw - 72.0, ny - 4.0).width(34.0).on_click(move || a_dec.lock().unwrap().push(Act::NotesFont(-2))).render(ctx);
                let a_inc = acts.clone();
                ctx.key(0x5052_0005);
                Button::secondary("A+").at(rx + rw - 34.0, ny - 4.0).width(34.0).on_click(move || a_inc.lock().unwrap().push(Act::NotesFont(2))).render(ctx);
            }
            let bottom = top + body_h;
            let notes_top = ny + 26.0;
            let notes_h = (bottom - notes_top).max(20.0);
            let font_sz = st.notes_font.clamp(12.0, 32.0);
            let (runs, total_h) = {
                let mut cache = st.render_cache.borrow_mut();
                let key = (cur, rw.to_bits(), font_sz.to_bits());
                if !cache.notes.contains_key(&key) {
                    let (nb, nt) = st.ready.get(&cur).map_or((None, ""), |r| (r.notes_body.as_ref(), r.notes.as_str()));
                    let laid = layout_notes(nb, nt, rw, font_sz, fg, dim);
                    if cache.notes.len() > 64 {
                        cache.notes.retain(|&(s, ..), _| s == cur);
                    }
                    cache.notes.insert(key, laid);
                }
                let entry = &cache.notes[&key];
                (entry.runs.clone(), entry.total_h)
            };
            let max_scroll = (total_h - notes_h).max(0.0);
            st.notes_scroll = st.notes_scroll.clamp(0.0, max_scroll);
            let scroll = st.notes_scroll;

            let notes_rect = Rect::new(rx, notes_top, rw, notes_h);
            ctx.key(4 << 48);
            let nb = ctx.push(Node::layer(notes_rect, 1.0, true));
            free(ctx, nb);
            let hit = ctx.add(Node::Rect { rect: notes_rect, fill: Color::TRANSPARENT, radius: 0.0 });
            let n_acts = acts.clone();
            ctx.on_scroll(hit, move |inp| {
                if let pergola::interaction::ScrollKind::Wheel { dy, .. } = inp.kind {
                    n_acts.lock().unwrap().push(Act::ScrollNotes(dy.round() as i32));
                }
            });
            for nr in &runs {
                let y = notes_top + nr.rect.y() - scroll;
                if y + nr.rect.h() < notes_top || y > notes_top + notes_h {
                    continue;
                }
                let r = Rect::new(rx + nr.rect.x(), y, nr.rect.w(), nr.rect.h());
                ctx.add(Node::Text { rect: r, content: nr.text.clone(), style: nr.style.clone() });
                if nr.underline {
                    ctx.add(Node::Rect { rect: Rect::new(r.x(), y + nr.rect.h() - 3.0, r.w(), 1.0), fill: nr.style.color, radius: 0.0 });
                }
            }
            if max_scroll > 0.0 {
                let bar_h = (notes_h * (notes_h / total_h)).clamp(16.0, notes_h);
                let bar_y = notes_top + (scroll / max_scroll) * (notes_h - bar_h);
                ctx.add(Node::Rect { rect: Rect::new(rx + rw - 5.0, bar_y, 3.0, bar_h), fill: Color::rgba(1.0, 1.0, 1.0, 0.35), radius: 1.5 });
            }
            ctx.pop();
        }

        // Buttons.
        let timer_label = if st.paused { "Resume Timer" } else { "Pause Timer" };
        let grid_label = if st.show_grid { "Stage View" } else { "All Slides" };
        let mut x = pad;
        for (bidx, (label, a, bw)) in [
            ("Previous", Act::Prev, 94.0),
            ("Next", Act::Next, 78.0),
            ("Black Screen", Act::Black, 108.0),
            ("White Screen", Act::White, 108.0),
            (timer_label, Act::ToggleTimer, 114.0),
            ("Reset Timer", Act::ResetTimer, 100.0),
            (grid_label, Act::ToggleGrid, 96.0),
            ("End Show", Act::Exit, 92.0),
        ]
        .into_iter()
        .enumerate()
        {
            let acts = acts.clone();
            ctx.key((5 << 48) + bidx as u64);
            Button::secondary(label).at(x, buttons_y).width(bw).on_click(move || acts.lock().unwrap().push(a)).render(ctx);
            x += bw + 8.0;
        }

        // The sorter: click a slide to show it.
        if !st.show_grid {
            let sy = h - sorter_h;
            ctx.key(0x5052_0003);
            ctx.add(Node::Rect { rect: Rect::new(0.0, sy - 8.0, w, 1.0), fill: Color::rgba(1.0, 1.0, 1.0, 0.12), radius: 0.0 });
            let th = SORT_W * st.deck.size.1 as f32 / st.deck.size.0.max(1) as f32;
            let range = st.sorter();
            for (k, i) in range.clone().enumerate() {
                let x = pad + k as f32 * SORT_ROOM;
                let r = Rect::new(x, sy + 4.0, SORT_W, th);
                ctx.key(1000 + i as u64);
                let border = if i == cur { accent } else { Color::rgba(1.0, 1.0, 1.0, 0.18) };
                let bw = if i == cur { 3.0 } else { 1.0 };
                let hit = ctx.add(Node::Rect { rect: Rect::new(r.x() - bw, r.y() - bw, r.w() + 2.0 * bw, r.h() + 2.0 * bw), fill: border, radius: 2.0 });
                let acts = acts.clone();
                ctx.on_click(hit, move || acts.lock().unwrap().push(Act::GoTo(i)));
                let steps = st.ready.get(&i).map_or(1, |r| r.steps.len());
                thumb(ctx, &st, 3, i, steps, r);
                let hidden = st.ready.get(&i).is_some_and(|r| r.hidden);
                if hidden {
                    ctx.key((7 << 48) | i as u64);
                    ctx.add(Node::Rect { rect: r, fill: Color::rgba(0.0, 0.0, 0.0, 0.55), radius: 0.0 });
                }
                let label = if hidden { format!("{} (hidden)", i + 1) } else { (i + 1).to_string() };
                ctx.key((6 << 48) | i as u64);
                ctx.add(Node::Text { rect: Rect::new(x, sy + th + 8.0, SORT_W, 16.0), content: label, style: text(12.0, Weight::Regular, dim) });
            }
            let next_idx = if st.render_cache.borrow().thumbs.len() > 64 {
                st.next_view().map(|(i, _)| i)
            } else {
                None
            };
            let mut cache = st.render_cache.borrow_mut();
            if cache.thumbs.len() > 64 {
                cache.thumbs.retain(|&(role, i), _| match role {
                    1 => i == cur,
                    2 => Some(i) == next_idx,
                    _ => range.contains(&i),
                });
            }
        }
        ctx.pop();
    }
}

// ── Running a show ─────────────────────────────────────────────────────

/// The player on one video.
struct Playing {
    embed: EmbedId,
    _file: File,
}

/// A deck's media as an unlinked read-only temp file, for the player.
fn media_file(deck: &Deck, id: MediaId) -> io::Result<File> {
    let bytes = deck.media_bytes(id).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.0))?;
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let path = std::env::temp_dir().join(format!(".atrium-slides-{}-{id}-{n}", std::process::id()));
    let mut f = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&path)?
    };
    let _ = std::fs::remove_file(&path);
    f.write_all(&bytes)?;
    f.seek(SeekFrom::Start(0))?;
    Ok(f)
}

/// The window description for a monitor (`None`: full screen wherever).
fn desc_on(title: &str, o: Option<&DisplayOutput>) -> WindowDesc {
    let size = match o {
        Some(o) => {
            let s = (o.scale_milli.max(250) as f32) / 1000.0;
            SizeSpec::Fixed(((o.rect.w as f32 / s).round() as u32).max(64), ((o.rect.h as f32 / s).round() as u32).max(64))
        }
        None => SizeSpec::FullScreen,
    };
    let mut d = WindowDesc::new(title, size);
    d.hints.full_screen_on = o.map(|o| o.identity);
    d.hints.server_decorations = Some(false);
    d
}

/// One window of the show and its app.
struct Pane<V: View> {
    win: Window,
    app: App<V>,
}

impl<V: View> Pane<V> {
    /// Every event waiting, handled by the window; `None` when it closed.
    fn drain(&mut self) -> io::Result<Option<Vec<fresco_client::Event>>> {
        let mut evs = Vec::new();
        loop {
            match self.win.step(&mut self.app, Some(Duration::ZERO))? {
                StepResult::Closed => return Ok(None),
                StepResult::Timeout => return Ok(Some(evs)),
                StepResult::Event(e) => evs.push(e),
            }
        }
    }
    fn paint(&mut self) -> io::Result<()> {
        self.app.invalidate();
        self.win.paint(&mut self.app)
    }
}

/// How a show went, for tests and the log.
#[derive(Debug, Default, Clone)]
pub struct Report {
    /// The slide on screen when it ended (deck index).
    pub last: usize,
    /// Animations finished: (frames, worst gap µs, cancelled).
    pub animations: Vec<(u32, u32, bool)>,
}

/// Presents `deck` from slide `start` until the presenter ends the show.
/// `idle` runs between events (the editor's window keeps up meanwhile);
/// `press_every` presses Next by itself at that interval (tests, kiosks).
pub fn present(deck: Deck, deck_key: u64, fonts: Rc<dyn Fonts>, start: usize, embeds: Option<Rc<RefCell<Embeds>>>, press_every: Option<Duration>, mut idle: impl FnMut()) -> io::Result<Report> {
    let mut conn = fresco_client::Connection::connect_default()?;
    let outs = conn.display_outputs().unwrap_or_default();
    let (a, p) = pick(&outs);
    let win = Window::open_on(conn, &desc_on("Slide Show", a.map(|i| &outs[i])))?;
    let presenter = match p {
        Some(i) => match Window::open(&desc_on("Presenter View", Some(&outs[i]))) {
            Ok(w) => Some(w),
            Err(e) => {
                eprintln!("atrium-slides: no presenter view: {e}");
                None
            }
        },
        None => None,
    };
    let stage = Rc::new(RefCell::new(Stage::new(deck, deck_key, fonts)));
    let mut aud = Pane { win, app: App::new(Audience(stage.clone())) };
    if let Some(e) = &embeds {
        aud.win.set_slot_binder(Embeds::binder(e));
    }
    let mut pres = presenter.map(|win| Pane { win, app: App::new(Presenter(stage.clone())) });
    {
        let mut st = stage.borrow_mut();
        st.audience = (aud.win.width, aud.win.height);
        st.scale = aud.win.scale() as f64;
        st.presenter = pres.as_ref().map_or((0.0, 0.0), |p| (p.win.width, p.win.height));
    }
    let mut run = Running { stage: stage.clone(), handle: 0, live: None, pres_dirty: false, resident_dirty: false, deferred_since: None, report: Report::default(), auto: None, auto_left: None, settle: None, players: Vec::new(), embeds, log: std::env::var_os("ATRIUM_SLIDES_ANIM_LOG").is_some() };
    let go = {
        let mut st = stage.borrow_mut();
        let Stage { show, deck, .. } = &mut *st;
        show.start(deck, start)
    };
    run.apply(go, true, &mut aud, pres.as_mut())?;
    let mut press_at = press_every.map(|d| Instant::now() + d);
    let mut second = Instant::now();
    'show: loop {
        let mut acts = Vec::new();
        let Some(evs) = aud.drain()? else { break };
        for e in evs {
            match e {
                fresco_client::Event::Key { hid_usage, pressed: true, .. } => acts.extend(act_of_key(hid_usage)),
                fresco_client::Event::PointerButton { pressed: true, .. } => acts.push(Act::Next),
                fresco_client::Event::AnimationFinished(f) => run.finished(&f),
                _ => {}
            }
        }
        if let Some(p) = pres.as_mut() {
            match p.drain()? {
                None => break,
                Some(evs) => {
                    for e in evs {
                        if let fresco_client::Event::Key { hid_usage, pressed: true, .. } = e {
                            acts.extend(act_of_key(hid_usage));
                        }
                    }
                }
            }
        }
        acts.append(&mut stage.borrow().acts.lock().unwrap());
        let now = Instant::now();
        if press_at.is_some_and(|t| now >= t) {
            acts.push(Act::Next);
            press_at = press_every.map(|d| now + d);
        }
        if run.auto.is_some_and(|t| now >= t) {
            let st = stage.borrow();
            if st.blank.is_none() && !st.paused {
                drop(st);
                run.auto = None;
                acts.push(Act::Next);
            }
        }
        for a in acts {
            let ended = stage.borrow().ended;
            if a == Act::Exit || (ended && matches!(a, Act::Next | Act::Enter)) {
                break 'show;
            }
            let (go, aud_needed) = run.act(a);
            run.apply(go, aud_needed, &mut aud, pres.as_mut())?;
        }
        if run.settle.is_some_and(|t| now >= t) {
            run.settle = None;
            run.start_videos(&mut aud)?;
        }
        if let Some(e) = &run.embeds {
            while let Ok(Some(_)) = e.borrow_mut().poll(Duration::ZERO) {}
        }
        if second.elapsed() >= Duration::from_secs(1) {
            second = Instant::now();
            if pres.is_some() {
                run.pres_dirty = true;
                run.deferred_since.get_or_insert_with(Instant::now);
            }
        }
        // Paint deferred resident preloads and presenter updates once no
        // audience animation is active (or after a 2 s safety fallback) so
        // staging off-screen slides or presenter rasterization never steals
        // frescod frame time from an active transition or build.
        run.flush_deferred(&mut aud, pres.as_mut())?;
        idle();
        // Pictures decoded on the workers (a slide drawn from previews
        // sharpens): painted again between animations.
        if run.live.is_none() && crate::render::pump(crate::decode::take_decoded()) {
            aud.paint()?;
            if let Some(p) = pres.as_mut() {
                p.paint()?;
            }
        }
        // Wait for either window, a timer or the next second.
        let mut wait = Duration::from_millis(if !run.players.is_empty() || crate::render::decoding() > 0 { 50 } else { 250 });
        for t in [run.auto, run.settle, press_at].into_iter().flatten() {
            wait = wait.min(t.saturating_duration_since(Instant::now()));
        }
        let mut fds = [
            libc::pollfd { fd: aud.win.connection().as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: pres.as_mut().map_or(-1, |p| p.win.connection().as_raw_fd()), events: libc::POLLIN, revents: 0 },
        ];
        let nfds: libc::nfds_t = if pres.is_some() { 2 } else { 1 };
        // SAFETY: fds is a live stack array of pollfd of at least `nfds` elements.
        unsafe { libc::poll(fds.as_mut_ptr(), nfds, wait.as_millis().min(i32::MAX as u128) as i32) };
    }
    run.stop_videos();
    let mut report = run.report.clone();
    report.last = stage.borrow().show.slide;
    Ok(report)
}

struct Running {
    stage: Rc<RefCell<Stage>>,
    handle: u32,
    /// The animation running, by handle.
    live: Option<u32>,
    /// Whether the presenter view has pending updates deferred until `live` clears.
    pres_dirty: bool,
    /// Whether updating `Stage::resident` (to preload the next slide) was deferred until `live` clears.
    resident_dirty: bool,
    deferred_since: Option<Instant>,
    report: Report,
    /// When the slide moves on by itself (its transition's `after_ms`).
    auto: Option<Instant>,
    /// Remaining auto-advance time frozen while timer is paused or screen is blanked.
    auto_left: Option<Duration>,
    /// When the slide shown has arrived (its videos start).
    settle: Option<Instant>,
    players: Vec<Playing>,
    embeds: Option<Rc<RefCell<Embeds>>>,
    log: bool,
}

impl Running {
    fn flush_deferred(&mut self, aud: &mut Pane<Audience>, pres: Option<&mut Pane<Presenter>>) -> io::Result<()> {
        let due = (self.pres_dirty || self.resident_dirty) && (self.live.is_none() || self.deferred_since.is_some_and(|t| t.elapsed() >= Duration::from_secs(2)));
        if !due {
            return Ok(());
        }
        if self.resident_dirty {
            self.resident_dirty = false;
            {
                let mut st = self.stage.borrow_mut();
                st.resident = { let Stage { show, deck, .. } = &mut *st; show.resident(deck) };
                st.prepare();
            }
            aud.paint()?;
        }
        if self.pres_dirty {
            self.pres_dirty = false;
            if let Some(p) = pres {
                p.paint()?;
            }
        }
        self.deferred_since = None;
        Ok(())
    }
    fn finished(&mut self, f: &fresco_protocol::AnimationFinishedEvent) {
        if self.live == Some(f.handle) {
            self.live = None;
        }
        self.report.animations.push((f.frames, f.worst_gap_us, f.cancelled));
        if self.log {
            eprintln!("atrium-slides: animation {} {} frames, worst gap {} us{}{}", f.handle, f.frames, f.worst_gap_us, if f.cancelled { ", cancelled" } else { "" }, if f.refused { ", refused" } else { "" });
        }
    }

    fn sync_auto_pause(&mut self, hold: bool) {
        if hold {
            if let Some(t) = self.auto.take() {
                self.auto_left = Some(t.saturating_duration_since(Instant::now()));
            }
        } else if let Some(rem) = self.auto_left.take() {
            self.auto = Some(Instant::now() + rem);
        }
    }

    /// What an action does to the show, and whether the audience window needs repainting.
    fn act(&mut self, a: Act) -> (Go, bool) {
        let mut st = self.stage.borrow_mut();
        if st.blank.is_some() && !matches!(a, Act::Black | Act::White | Act::Digit(_) | Act::ClearTyped | Act::ToggleTimer | Act::ResetTimer | Act::ToggleGrid | Act::ScrollNotes(_) | Act::NotesFont(_) | Act::ScrollGrid(_)) {
            st.blank = None;
            let hold = st.paused;
            drop(st);
            self.sync_auto_pause(hold);
            return (Go::Stay, true);
        }
        let blank_before = st.blank.is_some();
        let Stage { show, deck, typed, blank, started, paused, elapsed_base, notes_scroll, notes_font, show_grid, grid_scroll, .. } = &mut *st;
        let go = match a {
            Act::Next => {
                *show_grid = false;
                show.next(deck)
            }
            Act::Prev => {
                *show_grid = false;
                show.prev(deck)
            }
            Act::GoTo(i) => {
                *show_grid = false;
                show.go_to(deck, i)
            }
            Act::First => {
                *show_grid = false;
                show.go_to(deck, 0)
            }
            Act::Last => {
                *show_grid = false;
                show.go_to(deck, deck.slide_count().saturating_sub(1))
            }
            Act::Digit(d) => {
                if typed.len() < 6 {
                    typed.push((b'0' + d) as char);
                }
                Go::Stay
            }
            Act::ClearTyped => {
                typed.clear();
                Go::Stay
            }
            Act::Enter => {
                *show_grid = false;
                match std::mem::take(typed).parse::<usize>() {
                    Ok(n) if n >= 1 => show.go_to(deck, n - 1),
                    _ => show.next(deck),
                }
            }
            Act::Black => {
                *blank = if *blank == Some(BLACK) { None } else { Some(BLACK) };
                Go::Stay
            }
            Act::White => {
                let white = Color::rgba(1.0, 1.0, 1.0, 1.0);
                *blank = if *blank == Some(white) { None } else { Some(white) };
                Go::Stay
            }
            Act::ToggleTimer => {
                if *paused {
                    *started = Instant::now();
                    *paused = false;
                } else {
                    *elapsed_base += started.elapsed();
                    *paused = true;
                }
                Go::Stay
            }
            Act::ResetTimer => {
                *elapsed_base = Duration::ZERO;
                *started = Instant::now();
                Go::Stay
            }
            Act::ToggleGrid => {
                *show_grid = !*show_grid;
                Go::Stay
            }
            Act::ScrollNotes(dy) => {
                *notes_scroll = (*notes_scroll + dy as f32).max(0.0);
                Go::Stay
            }
            Act::NotesFont(d) => {
                *notes_font = (*notes_font + d as f32).clamp(12.0, 32.0);
                Go::Stay
            }
            Act::ScrollGrid(dy) => {
                *grid_scroll = (*grid_scroll + dy as f32).max(0.0);
                Go::Stay
            }
            Act::Exit => Go::Stay,
        };
        let blank_changed = blank_before != st.blank.is_some();
        let hold = st.paused || st.blank.is_some();
        drop(st);
        if matches!(go, Go::Stay) {
            self.sync_auto_pause(hold);
        }
        let aud_needed = !matches!(go, Go::Stay) || blank_changed;
        (go, aud_needed)
    }

    fn cancel(&mut self, aud: &mut Pane<Audience>) {
        if let Some(h) = self.live.take() {
            let id = aud.win.id();
            let _ = aud.win.connection().animation_cancel(id, h);
        }
    }

    fn animate(&mut self, aud: &mut Pane<Audience>, tracks: Vec<Track>) -> u32 {
        if tracks.is_empty() {
            return 0;
        }
        let run = tracks_ms(&tracks);
        self.handle = self.handle.wrapping_add(1).max(1);
        self.live = Some(self.handle);
        aud.win.animate(self.handle, tracks);
        run
    }

    /// Shows what `go` says, animated where it moves on.
    fn apply(&mut self, go: Go, aud_needed: bool, aud: &mut Pane<Audience>, pres: Option<&mut Pane<Presenter>>) -> io::Result<()> {
        let leaving = matches!(go, Go::Slide { .. } | Go::Back { .. } | Go::End);
        if leaving {
            self.stop_videos();
            self.stage.borrow_mut().notes_scroll = 0.0;
        }
        let mut ran = 0;
        match go {
            Go::Stay => {}
            Go::End => {
                self.cancel(aud);
                self.resident_dirty = false;
                let mut st = self.stage.borrow_mut();
                st.ended = true;
                self.auto = None;
                self.auto_left = None;
            }
            Go::Step { slide, step } => {
                self.cancel(aud);
                let tracks = {
                    let mut st = self.stage.borrow_mut();
                    st.done.insert(slide, step + 1);
                    st.step_tracks(slide, step, 0)
                };
                ran = self.animate(aud, tracks);
            }
            Go::Back { slide, done } => {
                self.cancel(aud);
                self.resident_dirty = false;
                let mut st = self.stage.borrow_mut();
                st.visible = Some(slide);
                st.top = Some(slide);
                st.ended = false;
                st.done.insert(slide, done);
                st.resident = { let Stage { show, deck, .. } = &mut *st; show.resident(deck) };
                st.prepare();
                self.settle = Some(Instant::now());
            }
            Go::Slide { from, to, transition } => {
                self.cancel(aud);
                self.resident_dirty = false;
                let from = from.filter(|&f| f != to);
                // First ensure the new slide's layers exist unseen (at `done == 0`),
                // unless already staged in `resident`/`ids` with matching z-order,
                // or no transition or step-0 build will run.
                let need_prepaint = {
                    let mut st = self.stage.borrow_mut();
                    let prev_top = st.top;
                    let prev_ended = st.ended;
                    let had_to = st.resident.contains(&to) && st.ids.contains_key(&(to, None)) && st.done.get(&to) == Some(&0);
                    st.ended = false;
                    let step0_has_builds = !st.ready(to).steps.first().is_none_or(|v| v.is_empty());
                    let has_transition = from.is_some() && transition.is_some_and(|t| t.kind != TransitionKind::Cut && t.ms > 0);
                    st.done.insert(to, 0);
                    if !st.resident.contains(&to) {
                        st.resident.push(to);
                    }
                    let over_old = transition.is_some_and(|t| old_on_top(t.kind));
                    st.top = if over_old { from } else { Some(to) };
                    let already_staged = had_to && !prev_ended && st.top == prev_top;
                    (has_transition || step0_has_builds) && !already_staged
                };
                if need_prepaint {
                    aud.paint()?;
                }
                // Then its end state, with the tracks that lead there.
                let tracks = {
                    let mut st = self.stage.borrow_mut();
                    let (stage, _) = st.stage();
                    let new = st.ids.get(&(to, None)).copied();
                    let old = from.and_then(|f| st.ids.get(&(f, None)).copied());
                    let (tr_ms, mut tracks) = match (transition, new) {
                        (Some(t), Some(n)) if from.is_some() && t.ms > 0 => (t.ms.min(MAX_MS), transition_tracks(t.kind, t.ms, old, n, stage)),
                        _ => (0, Vec::new()),
                    };
                    let tr_ms = if tracks.is_empty() { 0 } else { tr_ms };
                    st.visible = Some(to);
                    st.done.insert(to, 1);
                    tracks.extend(st.step_tracks(to, 0, tr_ms));
                    tracks.truncate(fresco_protocol::ANIM_MAX_TRACKS);
                    if tracks.is_empty() {
                        st.resident = { let Stage { show, deck, .. } = &mut *st; show.resident(deck) };
                        st.prepare();
                    }
                    tracks
                };
                ran = self.animate(aud, tracks);
                if self.live.is_some() {
                    self.resident_dirty = true;
                    self.deferred_since.get_or_insert_with(Instant::now);
                }
                self.settle = Some(Instant::now() + Duration::from_millis(ran as u64));
            }
        }
        // A slide whose transition says so moves on by itself.
        if matches!(go, Go::Slide { .. } | Go::Step { .. }) {
            let hold = {
                let mut st = self.stage.borrow_mut();
                let cur = st.show.slide;
                let after = st.ready(cur).transition.and_then(|t| t.after_ms);
                self.auto = after.map(|a| Instant::now() + Duration::from_millis(ran as u64 + a as u64));
                self.auto_left = None;
                st.paused || st.blank.is_some()
            };
            self.sync_auto_pause(hold);
        } else if matches!(go, Go::Back { .. }) {
            self.auto = None;
            self.auto_left = None;
        }
        if self.live.is_none() {
            self.stage.borrow_mut().prepare();
        }
        if aud_needed {
            aud.paint()?;
        }
        if let Some(p) = pres {
            if self.live.is_some() {
                self.pres_dirty = true;
                self.deferred_since.get_or_insert_with(Instant::now);
            } else {
                p.paint()?;
                self.pres_dirty = false;
                if !self.resident_dirty {
                    self.deferred_since = None;
                }
            }
        }
        Ok(())
    }

    /// Puts players on the shown slide's videos.
    fn start_videos(&mut self, aud: &mut Pane<Audience>) -> io::Result<()> {
        let Some(e) = self.embeds.clone() else { return Ok(()) };
        let Some(token) = aud.win.embed_token() else { return Ok(()) };
        let (slide, videos, files) = {
            let mut st = self.stage.borrow_mut();
            if st.ended {
                return Ok(());
            }
            let slide = st.show.slide;
            let videos = st.ready(slide).videos();
            let files: Vec<_> = videos.iter().map(|(m, ..)| (media_file(&st.deck, *m), st.deck.media(*m).map(|x| x.mime.to_string()).unwrap_or_default())).collect();
            (slide, videos, files)
        };
        if videos.is_empty() {
            return Ok(());
        }
        for (n, (file, mime)) in files.into_iter().enumerate() {
            let Ok(file) = file else { continue };
            let asked = e.borrow_mut().request("media-player", token, VIDEO_SLOT + n as u64);
            let Ok(embed) = asked else { continue };
            let load = limen::media_player::ToChild::Load { source: limen::media_player::Source::Fd, mime, growing: false }.encode();
            let sent = e.borrow_mut().send_fd(embed, load, file.as_fd());
            if sent.is_err() {
                let _ = e.borrow_mut().detach_embed(embed);
                continue;
            }
            let _ = e.borrow_mut().send(embed, limen::media_player::ToChild::Play.encode());
            self.players.push(Playing { embed, _file: file });
        }
        self.stage.borrow_mut().playing = Some(slide);
        aud.paint()
    }

    fn stop_videos(&mut self) {
        if let Some(e) = &self.embeds {
            for p in self.players.drain(..) {
                let _ = e.borrow_mut().detach_embed(p.embed);
            }
        }
        self.players.clear();
        self.stage.borrow_mut().playing = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fresco_protocol::WmRect;
    use officina_slides::model::Trigger;

    fn out(id: u64, x: i32, internal: bool, primary: bool) -> DisplayOutput {
        DisplayOutput { identity: id, rect: WmRect { x, y: 0, w: 1920, h: 1080 }, scale_milli: 1000, refresh_mhz: 60_000, internal, primary }
    }

    #[test]
    fn the_show_goes_to_the_projector_and_the_presenter_view_stays() {
        assert_eq!(pick(&[]), (None, None));
        assert_eq!(pick(&[out(1, 0, true, true)]), (Some(0), None));
        // A laptop (its panel first) and a projector.
        assert_eq!(pick(&[out(1, 0, true, true), out(2, 1920, false, false)]), (Some(1), Some(0)));
        // Two external monitors.
        assert_eq!(pick(&[out(1, 0, false, true), out(2, 1920, false, false)]), (Some(1), Some(0)));
        // A projector listed first but not primary.
        assert_eq!(pick(&[out(2, 1920, false, false), out(1, 0, true, true)]), (Some(0), Some(1)));
    }

    #[test]
    fn a_slide_fits_the_screen_letterboxed() {
        let (r, p) = fit((12_192_000, 6_858_000), Rect::new(0.0, 0.0, 1600.0, 1200.0));
        assert_eq!((r.x(), r.w()), (0.0, 1600.0));
        assert!((r.y() - 150.0).abs() < 0.01 && (r.h() - 900.0).abs() < 0.01);
        assert!((p.k * 12_192_000.0 - 1600.0).abs() < 1e-6);
    }

    #[test]
    fn transitions_become_tracks_on_the_two_slides() {
        let stage = Rect::new(0.0, 60.0, 1280.0, 720.0);
        let (o, n) = (NodeId(5), NodeId(9));
        assert!(transition_tracks(TransitionKind::Cut, 500, Some(o), n, stage).is_empty());
        let push = transition_tracks(TransitionKind::Push(Dir::Left), 700, Some(o), n, stage);
        // The old slide holds, the new comes from the right, the old leaves to the left.
        assert_eq!(push.len(), 3);
        assert_eq!(push[0], Track::new(o, 700, Value::Opacity { from: 1.0, to: 0.0 }).curve(curve::STEP));
        assert_eq!(push[1].value, Value::Offset { from: Offset::by(1280.0, 0.0), to: Offset::NONE });
        assert_eq!(push[2].value, Value::Offset { from: Offset::NONE, to: Offset::by(-1280.0, 0.0) });
        let wipe = transition_tracks(TransitionKind::Wipe(Dir::Down), 400, Some(o), n, stage);
        assert_eq!(wipe[1].value, Value::Clip { from: Rect::new(0.0, 60.0, 1280.0, 0.0), to: stage });
        let split = transition_tracks(TransitionKind::Split { vertical: true, out: false }, 400, Some(o), n, stage);
        assert_eq!(split[1].node, o, "split in closes the old slide");
        assert!(old_on_top(TransitionKind::Split { vertical: true, out: false }));
        let zoom = transition_tracks(TransitionKind::Zoom { out: true }, 400, Some(o), n, stage);
        assert_eq!(zoom.len(), 2);
        assert!(zoom.iter().all(|t| t.node == o && t.curve != curve::STEP));
        // The first slide has no old one.
        assert_eq!(transition_tracks(TransitionKind::Fade, 400, None, n, stage).len(), 1);
    }

    #[test]
    fn builds_become_tracks_at_their_start_times() {
        let b = |shape, effect, trigger, ms, delay_ms| Build { shape, effect, trigger, ms, delay_ms, by_paragraph: false };
        let builds = [
            b(1, Effect::FlyIn(Dir::Left), Trigger::OnClick, 500, 0),
            b(2, Effect::Wipe(Dir::Up), Trigger::WithPrevious, 300, 100),
            b(3, Effect::Appear, Trigger::AfterPrevious, 0, 0),
            b(4, Effect::FadeOut, Trigger::AfterPrevious, 200, 0),
        ];
        let steps = show::steps(&builds);
        let layer = |s: ShapeId| Some(NodeId(100 + s));
        let bounds = |_s: ShapeId| Some(Rect::new(100.0, 50.0, 200.0, 80.0));
        let t = build_tracks(&builds, &steps[1], 250, layer, bounds, (1280.0, 720.0));
        // Delayed builds include a 0..at hold track (plus step reveal for FlyIn/Wipe).
        assert_eq!(t.len(), 10);
        // FlyIn (shape 1, at=250): hold Opacity 0->0 over 250ms, reveal Opacity 0->1 at 250, Offset at 250.
        assert_eq!((t[0].node, t[0].delay_ms, t[0].duration_ms), (NodeId(101), 0, 250));
        assert_eq!(t[0].value, Value::Opacity { from: 0.0, to: 0.0 });
        assert_eq!((t[1].node, t[1].delay_ms, t[1].curve), (NodeId(101), 250, curve::STEP));
        assert_eq!((t[2].node, t[2].delay_ms), (NodeId(101), 250));
        assert_eq!(t[2].value, Value::Offset { from: Offset::by(-300.0, 0.0), to: Offset::NONE });
        // Wipe (shape 2, at=350): hold Opacity 0->0 over 350ms, reveal Opacity 0->1 at 350, Clip at 350.
        assert_eq!((t[3].node, t[3].duration_ms), (NodeId(102), 350));
        assert_eq!(t[5].delay_ms, 350);
        assert_eq!(t[5].value, Value::Clip { from: Rect::new(100.0, 50.0, 200.0, 0.0), to: Rect::new(100.0, 50.0, 200.0, 80.0) });
        // Appear (shape 3, at=650): hold Opacity 0->0 over 650ms, then STEP Opacity 0->1 at 650.
        assert_eq!((t[6].node, t[6].duration_ms), (NodeId(103), 650));
        assert_eq!((t[7].delay_ms, t[7].curve), (250 + 400, curve::STEP));
        // FadeOut (shape 4, at=650): hold Opacity 1->1 over 650ms, then FadeOut 1->0 at 650.
        assert_eq!(t[8].value, Value::Opacity { from: 1.0, to: 1.0 });
        assert_eq!(t[9].value, Value::Opacity { from: 1.0, to: 0.0 });
        assert_eq!(tracks_ms(&t), 650 + 200);
        // Zero delay emits no hold tracks.
        let t0 = build_tracks(&builds, &steps[0], 0, layer, bounds, (1280.0, 720.0));
        assert!(t0.is_empty());
    }

    #[test]
    fn keys_drive_the_show() {
        assert_eq!(act_of_key(0x4F), Some(Act::Next));
        assert_eq!(act_of_key(0x2C), Some(Act::Next));
        assert_eq!(act_of_key(0x4B), Some(Act::Prev));
        assert_eq!(act_of_key(0x29), Some(Act::Exit));
        assert_eq!(act_of_key(0x05), Some(Act::Black));
        assert_eq!(act_of_key(0x20), Some(Act::Digit(3)));
        assert_eq!(act_of_key(0x27), Some(Act::Digit(0)));
        assert_eq!(act_of_key(0x04), None);
        assert_eq!(elapsed(Duration::from_secs(3723)), "1:02:03");
    }

    #[test]
    fn build_layers_use_stage_clip_and_render_caches_reuse_and_match() {
        use officina_slides::model::*;
        use officina_slides::ops::new_slide;
        use officina_text::layout::FixedFonts;

        let mut deck = Deck::new();
        let lay = deck.layout_of_kind("obj").or_else(|| deck.layout_of_kind("title")).map(|l| l.id).unwrap();
        for s_idx in 0..3 {
            let mut s = new_slide(&mut deck, lay);
            let id1 = deck.new_id();
            s.shapes.push(Shape::rect(id1, Rect::new(100_000, 100_000, 400_000, 300_000), Fill::Solid(Color::rgb(0x2F6FDB))));
            s.builds.push(Build { shape: id1, effect: Effect::Fade, trigger: Trigger::OnClick, ms: 400, delay_ms: 0, by_paragraph: false });
            s.notes = Some(TextBody::plain(&format!("Notes for slide {s_idx}\nSecond line")));
            deck.push_slide(s);
        }

        let stage = Rc::new(RefCell::new(Stage::new(deck, 0xcafe, Rc::new(FixedFonts))));
        {
            let mut st = stage.borrow_mut();
            st.audience = (1280.0, 720.0);
            st.presenter = (1280.0, 720.0);
            st.scale = 2.0;
            st.visible = Some(0);
            st.top = Some(0);
            st.resident = vec![0, 1];
            st.done.insert(0, 0);
            st.done.insert(1, 0);
            st.prepare();
        }
        let mut aud = App::new(Audience(stage.clone()));
        let mut pres = App::new(Presenter(stage.clone()));

        let first_aud_nodes = {
            let _ = aud.tick();
            aud.tree().len()
        };
        assert!(first_aud_nodes > 0);
        {
            let st = stage.borrow();
            let build_id = *st.ids.get(&(0, Some(st.ready.get(&0).unwrap().builds[0].shape))).unwrap();
            let node = aud.tree().get(build_id).unwrap();
            match node {
                Node::Stack { clip, opacity, .. } => {
                    assert!(*clip, "hidden build layer must set clip=true for frescod pre-warming");
                    assert_eq!(*opacity, 0.0);
                }
                other => panic!("expected Stack for build shape, got {other:?}"),
            }
            assert!(st.render_cache.borrow().audience.len() >= 2);
        }

        // Second render hits cache cleanly and produces identical tree size / zero deltas on unchanged state.
        aud.invalidate();
        let deltas_aud = aud.tick().len();
        assert_eq!(deltas_aud, 0);
        assert_eq!(aud.tree().len(), first_aud_nodes);

        // Presenter cache also populates and renders cleanly across repeat ticks.
        let first_pres_nodes = {
            let _ = pres.tick();
            pres.tree().len()
        };
        assert!(first_pres_nodes > 0);
        {
            let st = stage.borrow();
            assert!(!st.render_cache.borrow().thumbs.is_empty());
            assert!(!st.render_cache.borrow().notes.is_empty());
        }
        pres.invalidate();
        let _ = pres.tick();
        assert_eq!(pres.tree().len(), first_pres_nodes);
    }

    #[test]
    fn presenter_cues_timer_controls_and_blank_pause() {
        use officina_slides::model::*;
        use officina_slides::ops::new_slide;
        use officina_text::layout::FixedFonts;

        let mut deck = Deck::new();
        let lay = deck.layout_of_kind("obj").or_else(|| deck.layout_of_kind("title")).map(|l| l.id).unwrap();
        let mut s0 = new_slide(&mut deck, lay);
        let id1 = deck.new_id();
        s0.shapes.push(Shape::rect(id1, Rect::new(100_000, 100_000, 200_000, 200_000), Fill::Solid(Color::rgb(0x112233))));
        s0.builds.push(Build { shape: id1, effect: Effect::Appear, trigger: Trigger::OnClick, ms: 100, delay_ms: 0, by_paragraph: false });
        s0.transition = Some(Transition { kind: TransitionKind::Fade, ms: 400, on_click: true, after_ms: Some(2500) });
        let s1 = new_slide(&mut deck, lay);
        deck.push_slide(s0);
        deck.push_slide(s1);

        let stage = Rc::new(RefCell::new(Stage::new(deck, 0xcafe2, Rc::new(FixedFonts))));
        {
            let mut st = stage.borrow_mut();
            st.audience = (1280.0, 720.0);
            st.presenter = (1280.0, 720.0);
            st.visible = Some(0);
            st.top = Some(0);
            st.resident = vec![0, 1];
            st.done.insert(0, 0);
            st.prepare();
            assert_eq!(st.next_cue(), "Next: Build 1 of 2 · Auto 2.5s");
            st.show.done = 2;
            assert_eq!(st.next_cue(), "Next: Slide 2 of 2 · Auto 2.5s");
            st.paused = true;
            st.elapsed_base = Duration::from_secs(75);
            st.blank = Some(pergola::Color::rgba(1.0, 1.0, 1.0, 1.0));
        }
        assert_eq!(act_of_key(0x17), Some(Act::ToggleTimer));
        assert_eq!(act_of_key(0x15), Some(Act::ResetTimer));

        let mut pres = App::new(Presenter(stage.clone()));
        let _ = pres.tick();
        let texts: Vec<String> = pres.tree().iter().filter_map(|(_, n)| if let Node::Text { content, .. } = n { Some(content.clone()) } else { None }).collect();
        assert!(texts.iter().any(|t| t.contains("White screen")), "{texts:?}");
        assert!(texts.iter().any(|t| t.contains("1:15 (Paused)")), "{texts:?}");
        assert!(texts.iter().any(|t| t == "Next: Slide 2 of 2 · Auto 2.5s"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "Resume Timer"), "{texts:?}");
    }

    #[test]
    fn round3_notes_scroll_formatting_grid_and_edge_cases() {
        use officina_slides::model::*;
        use officina_slides::ops::new_slide;
        use officina_text::layout::FixedFonts;
        use officina_text::model::{CharAttrs, ListKind, ListRef};

        let mut deck = Deck::new();
        let lay = deck.layout_of_kind("obj").or_else(|| deck.layout_of_kind("title")).map(|l| l.id).unwrap();
        let mut s0 = new_slide(&mut deck, lay);
        let line_id = deck.new_id();
        s0.shapes.push(Shape::new(line_id, Rect::new(100_000, 100_000, 500_000, 0), ShapeKind::Geom { geom: Some(Geom::preset("line")), fill: Some(Fill::None), line: Some(Stroke::solid(Color::rgb(0xFF0000), 12_700)), text: None }));
        let mut rich_notes = TextBody::plain("Bold heading\nFirst bullet\nSecond numbered");
        rich_notes.doc.attrs.intern(CharAttrs { bold: Some(true), underline: Some(true), italic: Some(true), ..Default::default() });
        let attr_bold = rich_notes.doc.attrs.intern(CharAttrs { bold: Some(true), underline: Some(true), italic: Some(true), ..Default::default() });
        rich_notes.doc.blocks.update(0, |b| {
            b.as_para_mut().unwrap().runs = vec![(0, attr_bold)];
        });
        rich_notes.doc.blocks.update(1, |b| {
            b.as_para_mut().unwrap().props.list = Some(Some(ListRef { id: 1, kind: ListKind::Bullet, level: 0 }));
        });
        rich_notes.doc.blocks.update(2, |b| {
            b.as_para_mut().unwrap().props.list = Some(Some(ListRef { id: 2, kind: ListKind::Numbered, level: 0 }));
        });
        for extra in 0..20 {
            rich_notes.doc.push_para(&format!("Long speaker notes line {extra} with enough words to overflow notes pane."), 0, vec![]);
        }
        s0.notes = Some(rich_notes);
        deck.push_slide(s0);
        let s1 = new_slide(&mut deck, lay);
        deck.push_slide(s1);

        let stage = Rc::new(RefCell::new(Stage::new(deck, 0x51de3, Rc::new(FixedFonts))));
        {
            let mut st = stage.borrow_mut();
            st.audience = (1280.0, 720.0);
            st.presenter = (1280.0, 720.0);
            st.visible = Some(0);
            st.top = Some(0);
            st.resident = vec![0, 1];
            st.done.insert(0, 1);
            st.prepare();
            // Zero-height line shape_bounds clamps height >= 1.0 instead of 0.
            let lb = st.shape_bounds(0, line_id).unwrap();
            assert!(lb.h() >= 1.0 && lb.w() > 1.0, "{lb:?}");
        }

        let mut pres = App::new(Presenter(stage.clone()));
        let _ = pres.tick();
        let bold_found = pres.tree().iter().any(|(_, n)| matches!(n, Node::Text { content, style, .. } if content.contains("Bold") && style.weight == Weight::Bold && style.family == "IBMPlexSans-Italic"));
        assert!(bold_found, "notes formatting (bold + italic) must render");
        let bullet_found = pres.tree().iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content.contains("• ") || content.contains("1. ")));
        assert!(bullet_found, "notes list prefixes must render");

        // Scroll notes down and verify wrapped cache is reused cleanly.
        {
            let mut st = stage.borrow_mut();
            st.notes_scroll = 120.0;
            st.notes_font = 22.0;
        }
        pres.invalidate();
        let _ = pres.tick();
        assert!(pres.tree().iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content == "Notes (22pt)")));

        // Toggle Slide Overview Grid with G (0x0A) and verify all slide numbers appear.
        assert_eq!(act_of_key(0x0A), Some(Act::ToggleGrid));
        stage.borrow_mut().show_grid = true;
        pres.invalidate();
        let _ = pres.tick();
        let grid_texts: Vec<String> = pres.tree().iter().filter_map(|(_, n)| if let Node::Text { content, .. } = n { Some(content.clone()) } else { None }).collect();
        assert!(grid_texts.iter().any(|t| t == "Stage View"));
        assert!(grid_texts.iter().any(|t| t == "1") && grid_texts.iter().any(|t| t == "2"));

        // Empty deck guard never panics in next_cue or Presenter::render.
        let empty = Rc::new(RefCell::new(Stage::new(Deck::empty(), 0xbad0, Rc::new(FixedFonts))));
        empty.borrow_mut().presenter = (800.0, 600.0);
        assert_eq!(empty.borrow_mut().next_cue(), "Next: End of show");
        let mut epres = App::new(Presenter(empty));
        let _ = epres.tick();
    }
}
