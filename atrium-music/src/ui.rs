//! Music's window (music.md §3): Songs, Albums and Artists from the
//! index, a click plays from there, and the transport in the header. What
//! it draws and how it answers the walk, the tags worker and the person;
//! the window itself, the threads and the sound are the binary's, so this
//! part runs headless in the tests.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use atrium_chrome::{
    truncate_to_width, AppMark, CapsuleTab, CommandPalette, CommandPaletteState, HeaderBar, PaletteEntry, QuickAccessBar, QuickAction,
    StatusBar, HEADER_BAR_H, STATUS_BAR_H,
};
use pergola::geom::{Axis, Rect};
use pergola::layout::FlexStyle;
use pergola::node::Node;
use pergola::reactive::Mutable;
use pergola::theme::{font, type_size, Weight};
use pergola::view::{Ctx, Draw, View};
use pergola::widgets::phosphor;
use pergola::widgets::scroll_view::{ScrollState, ScrollView};
use pergola::TextStyle;

use atrium_library::{Found, Walk};

use crate::library::{Index, Song, Tags};

pub const TABS: [&str; 3] = ["Songs", "Albums", "Artists"];
pub const ROW_H: f32 = 44.0;
pub const PAD: f32 = 16.0;
/// Records written to the index after this many new ones.
pub const SAVE_EVERY: usize = 64;

/// What the person asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Tab(usize),
    /// The row at this place in what is listed: a song plays from there
    /// (the list is the queue), an album or artist opens.
    Row(usize),
    Back,
    PlayPause,
    Next,
    Previous,
    Rescan,
}

/// What the other threads tell the window.
pub enum Msg {
    Walked(Walk),
    /// A tags job's answer for the song at `path`.
    Tagged { path: String, got: Result<Tags, String> },
}

/// What the binary does for the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    /// Read this song's tags (one job at a time).
    Tags(Found),
    /// Play these songs (paths below Music) from `at`.
    Play { queue: Vec<String>, at: usize },
    PlayPause,
    Next,
    Previous,
    Walk,
}

/// A row as drawn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Line {
    pub title: String,
    pub detail: String,
    pub right: String,
}

/// What is drawn, as one value.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Shown {
    pub tab: usize,
    /// "Albums › Some Artist": where the list is, when it isn't a tab's top.
    pub heading: Option<String>,
    pub lines: Vec<Line>,
    pub note: String,
    pub status: String,
    pub playing: bool,
}

/// Minutes and seconds, or hours too.
pub fn length(millis: Option<u64>) -> String {
    let Some(ms) = millis else { return String::new() };
    let s = ms / 1000;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

fn palette_entries() -> Vec<PaletteEntry<Action>> {
    vec![
        PaletteEntry::new("Play or Pause", Action::PlayPause).category("Playback").shortcut("Space"),
        PaletteEntry::new("Next Song", Action::Next).category("Playback").shortcut("Ctrl+Right"),
        PaletteEntry::new("Previous Song", Action::Previous).category("Playback").shortcut("Ctrl+Left"),
        PaletteEntry::new("Songs", Action::Tab(0)).category("Go"),
        PaletteEntry::new("Albums", Action::Tab(1)).category("Go"),
        PaletteEntry::new("Artists", Action::Tab(2)).category("Go"),
        PaletteEntry::new("Back", Action::Back).category("Go").shortcut("Escape"),
        PaletteEntry::new("Look for New Music", Action::Rescan).category("Library"),
    ]
}

/// The keys: Space, Ctrl+Left/Right, Escape.
pub fn key_action(ev: &pergola::event::Event) -> Option<Action> {
    use pergola::event::{Event, Key};
    let Event::Key { kind, key, modifiers: m, chars } = ev else { return None };
    if !kind.pressed() || m.meta || m.alt {
        return None;
    }
    match (key, m.ctrl) {
        (Key::Char, false) if chars == " " => Some(Action::PlayPause),
        (Key::Right, true) => Some(Action::Next),
        (Key::Left, true) => Some(Action::Previous),
        (Key::Escape, false) => Some(Action::Back),
        _ => None,
    }
}

#[derive(Clone)]
pub struct MusicView {
    pub shown: Mutable<Shown>,
    pub size: Mutable<(f32, f32)>,
    pub scroll: Mutable<ScrollState>,
    tab: Mutable<usize>,
    palette: CommandPaletteState,
    palette_entries: Rc<Vec<PaletteEntry<Action>>>,
    actions: Arc<Mutex<Vec<Action>>>,
    dirty: Arc<AtomicBool>,
}

impl MusicView {
    pub fn new(size: (f32, f32), dirty: Arc<AtomicBool>) -> MusicView {
        MusicView {
            shown: Mutable::with_dirty(Shown { status: "Looking in Music…".into(), ..Shown::default() }, dirty.clone()),
            size: Mutable::with_dirty(size, dirty.clone()),
            scroll: Mutable::with_dirty(ScrollState { fixed_zoom: true, ..ScrollState::default() }, dirty.clone()),
            tab: Mutable::with_dirty(0, dirty.clone()),
            palette: CommandPaletteState::with_dirty(dirty.clone()),
            palette_entries: Rc::new(palette_entries()),
            actions: Arc::new(Mutex::new(Vec::new())),
            dirty,
        }
    }

    fn sender(&self) -> Arc<dyn Fn(Action) + Send + Sync> {
        let (q, d) = (self.actions.clone(), self.dirty.clone());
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
        key_action(ev).map(|a| (self.sender())(a)).is_some()
    }

    pub fn viewport(&self) -> Rect {
        let (w, h) = self.size.get();
        Rect::new(0.0, HEADER_BAR_H, w.max(1.0), (h - HEADER_BAR_H - STATUS_BAR_H).max(1.0))
    }
}

impl View for MusicView {
    fn render(&self, ctx: &mut Ctx) {
        let (w, h) = self.size.get();
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let s = self.shown.get_cloned();
        if self.tab.get() != s.tab {
            self.tab.set(s.tab);
        }
        let vp = self.viewport();
        let send = self.sender();
        let primary = TextStyle { family: font::SANS.into(), size: type_size::MD, weight: Weight::Medium, color: ctx.theme.text_primary() };
        let secondary = TextStyle { family: font::SANS.into(), size: type_size::SM, weight: Weight::Regular, color: ctx.theme.text_secondary() };
        let heading = TextStyle { family: font::SANS.into(), size: type_size::LG, weight: Weight::Semibold, color: ctx.theme.text_primary() };

        let top = if s.heading.is_some() { 40.0 } else { 0.0 };
        let lines = s.lines.clone();
        let offset = self.scroll.get().physics.y as f32;
        let first = ((offset - top) / ROW_H).floor().max(0.0) as usize;
        let last = (((offset + vp.h()) / ROW_H).ceil() as usize + 1).min(lines.len());
        let content_h = (top + lines.len() as f32 * ROW_H + PAD).max(vp.h());
        let (cw, head, sr, line, sec) = (vp.w(), s.heading.clone(), send.clone(), ctx.theme.border_default(), secondary.clone());
        let content = Draw(move |ctx: &mut Ctx| {
            ctx.key(1);
            let col = ctx.push(Node::stack(Axis::Vertical, Rect::new(0.0, 0.0, cw, content_h), 0.0));
            ctx.set_flex(col, FlexStyle { free: true, ..FlexStyle::default() });
            if let Some(hd) = &head {
                let t = truncate_to_width(hd, &heading, cw - 2.0 * PAD);
                let m = Node::measure_text(&t, &heading);
                ctx.key(2);
                ctx.add(Node::Text { rect: Rect::new(PAD, (40.0 - m.h) / 2.0, m.w, m.h), content: t, style: heading.clone() });
            }
            for i in first.min(lines.len())..last {
                let l = &lines[i];
                let y = top + i as f32 * ROW_H;
                let right = Node::measure_text(&l.right, &sec);
                let text_w = (cw - 3.0 * PAD - right.w).max(0.0);
                let t = truncate_to_width(&l.title, &primary, text_w);
                let d = truncate_to_width(&l.detail, &sec, text_w);
                let (mt, md) = (Node::measure_text(&t, &primary), Node::measure_text(&d, &sec));
                ctx.key(0x1000_0000 + i as u64 * 8);
                ctx.add(Node::Text { rect: Rect::new(PAD, y + 4.0, mt.w, mt.h), content: t, style: primary.clone() });
                ctx.key(0x1000_0001 + i as u64 * 8);
                ctx.add(Node::Text { rect: Rect::new(PAD, y + ROW_H - md.h - 4.0, md.w, md.h), content: d, style: sec.clone() });
                ctx.key(0x1000_0002 + i as u64 * 8);
                ctx.add(Node::Text { rect: Rect::new(cw - PAD - right.w, y + (ROW_H - right.h) / 2.0, right.w, right.h), content: l.right.clone(), style: sec.clone() });
                ctx.key(0x1000_0003 + i as u64 * 8);
                ctx.add(Node::Rect { rect: Rect::new(PAD, y + ROW_H - 1.0, cw - 2.0 * PAD, 1.0), fill: line, radius: 0.0 });
                ctx.key(0x1000_0004 + i as u64 * 8);
                let hit = ctx.add(Node::Rect { rect: Rect::new(0.0, y, cw, ROW_H), fill: pergola::Color::TRANSPARENT, radius: 0.0 });
                let s = sr.clone();
                ctx.on_click(hit, move || s(Action::Row(i)));
            }
            ctx.pop();
        });
        ScrollView::new(self.scroll.clone(), vp, content).backdrop(ctx.theme.bg_canvas()).key(7).emit(ctx);
        if !s.note.is_empty() {
            let note = truncate_to_width(&s.note, &secondary, (vp.w() - 48.0).max(0.0));
            let m = Node::measure_text(&note, &secondary);
            ctx.key(9001);
            ctx.add(Node::Text { rect: Rect::new(vp.x() + (vp.w() - m.w).max(0.0) / 2.0, vp.y() + vp.h() / 2.0 - m.h / 2.0, m.w, m.h), content: note, style: secondary.clone() });
        }

        let (sp, spp, sn, ss, st) = (send.clone(), send.clone(), send.clone(), send.clone(), send.clone());
        let qa = QuickAccessBar::new()
            .action(QuickAction::new("Previous Song", phosphor::SKIP_BACK, "Previous Song  Ctrl+Left", move || sp(Action::Previous)))
            .action(QuickAction::new(if s.playing { "Pause" } else { "Play" }, if s.playing { phosphor::PAUSE } else { phosphor::PLAY }, "Play or Pause  Space", move || spp(Action::PlayPause)))
            .action(QuickAction::new("Next Song", phosphor::SKIP_FORWARD, "Next Song  Ctrl+Right", move || sn(Action::Next)))
            .action(QuickAction::new("Look for New Music", phosphor::ARROW_CLOCKWISE, "Look for New Music", move || ss(Action::Rescan)));
        let tabs = vec![
            CapsuleTab::new(TABS[0]).icon(phosphor::PLAYLIST),
            CapsuleTab::new(TABS[1]).icon(phosphor::SQUARES_FOUR),
            CapsuleTab::new(TABS[2]).icon(phosphor::USER),
        ];
        let pal = self.palette.clone();
        HeaderBar::new(w)
            .app_mark(AppMark::new(phosphor::PLAYLIST, "Music"))
            .capsule_tabs(self.tab.clone(), tabs)
            .on_tab_change(move |i| st(Action::Tab(i)))
            .quick_access(qa)
            .on_command_palette(move || pal.open())
            .render(ctx);
        StatusBar::new(Rect::new(0.0, (h - STATUS_BAR_H).max(HEADER_BAR_H), w, STATUS_BAR_H)).status_text(s.status.clone()).render(ctx);
        let s_pal = send;
        CommandPalette::new(self.palette.clone(), &self.palette_entries, w, h, move |a| s_pal(a)).placeholder("Search Music commands…").render(ctx);
    }
}

/// Where the list is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    Songs,
    Albums,
    /// One album's songs: (artist, album).
    Album(String, String),
    Artists,
    /// One artist's albums.
    Artist(String),
}

/// The window's side of the work.
pub struct Run {
    pub view: MusicView,
    pub index: Index,
    index_path: Option<PathBuf>,
    /// Songs whose tags are still to be read, newest first.
    to_read: VecDeque<Found>,
    reading: Option<String>,
    unsaved: usize,
    walked: Option<(usize, usize)>,
    pub place: Place,
    /// The songs (paths) of the list shown, when it is a list of songs.
    listed: Vec<String>,
    /// What plays, as the window knows it.
    pub now: Option<String>,
    pub playing: bool,
    said: Option<String>,
    pub outbox: Vec<Out>,
    granted: bool,
    /// The song given to the tags worker.
    last_asked: Option<Found>,
    /// Where an album was opened from (for Back).
    came_from: Option<Place>,
}

impl Run {
    /// `granted`: the Music folder is there to read. `data`: Music's own
    /// folder for its index.
    pub fn new(view: MusicView, granted: bool, data: Option<PathBuf>) -> Run {
        let index_path = data.map(|d| d.join("index"));
        let index = index_path.as_deref().and_then(|p| Index::load(p).ok()).unwrap_or_default();
        let mut r = Run { view, index, index_path, to_read: VecDeque::new(), reading: None, unsaved: 0, walked: None, place: Place::Songs, listed: Vec::new(), now: None, playing: false, said: None, outbox: Vec::new(), granted, last_asked: None, came_from: None };
        r.settle();
        r
    }

    pub fn msg(&mut self, m: Msg) {
        match m {
            Msg::Walked(w) => {
                let to_read = self.index.reconcile(&w);
                let by: std::collections::HashMap<&str, &Found> = w.found.iter().map(|f| (f.path.as_str(), f)).collect();
                self.to_read = to_read.iter().filter_map(|p| by.get(p.as_str()).map(|f| (*f).clone())).collect();
                self.walked = Some((w.found.len(), w.left_out));
                eprintln!("atrium-music: walked Music: {} songs, {} left out, {} to read", w.found.len(), w.left_out, self.to_read.len());
            }
            Msg::Tagged { path, got } => {
                self.reading = None;
                if let Some(f) = self.found_for(&path) {
                    let (tags, refused) = match got {
                        Ok(t) => (t, None),
                        Err(why) => (Tags::default(), Some(why)),
                    };
                    self.index.put(&f, tags, refused);
                    self.unsaved += 1;
                    if self.unsaved >= SAVE_EVERY || self.to_read.is_empty() {
                        self.save();
                    }
                }
            }
        }
        self.settle();
    }

    fn found_for(&self, path: &str) -> Option<Found> {
        self.last_asked.as_ref().filter(|f| f.path == path).cloned()
    }

    pub fn save(&mut self) {
        if let Some(p) = &self.index_path {
            match self.index.save(p) {
                Ok(()) => {
                    let refused = self.index.songs.values().filter(|s| s.refused.is_some()).count();
                    eprintln!("atrium-music: index saved: {} songs, {} refused, {} to go", self.index.songs.len(), refused, self.to_read.len());
                }
                Err(e) => eprintln!("atrium-music: index not saved: {e}"),
            }
        }
        self.unsaved = 0;
    }

    pub fn action(&mut self, a: Action) {
        self.said = None;
        match a {
            Action::Tab(t) => {
                self.place = match t { 1 => Place::Albums, 2 => Place::Artists, _ => Place::Songs };
                self.view.scroll.set(ScrollState { fixed_zoom: true, ..ScrollState::default() });
            }
            Action::Back => {
                self.place = match &self.place {
                    Place::Album(artist, _) if matches!(self.came_from, Some(Place::Artist(_))) => Place::Artist(artist.clone()),
                    Place::Album(..) => Place::Albums,
                    Place::Artist(_) => Place::Artists,
                    p => p.clone(),
                };
            }
            Action::Row(i) => match self.place.clone() {
                Place::Songs | Place::Album(..) => {
                    if i < self.listed.len() {
                        self.outbox.push(Out::Play { queue: self.listed.clone(), at: i });
                    }
                }
                Place::Albums | Place::Artist(_) => {
                    let artist = match &self.place { Place::Artist(a) => Some(a.clone()), _ => None };
                    if let Some(al) = self.index.albums(artist.as_deref()).get(i) {
                        self.came_from = Some(self.place.clone());
                        self.place = Place::Album(al.artist.to_string(), al.name.to_string());
                    }
                }
                Place::Artists => {
                    if let Some(a) = self.index.artists().get(i) {
                        self.place = Place::Artist(a.to_string());
                    }
                }
            },
            Action::PlayPause => self.outbox.push(Out::PlayPause),
            Action::Next => self.outbox.push(Out::Next),
            Action::Previous => self.outbox.push(Out::Previous),
            Action::Rescan => self.outbox.push(Out::Walk),
        }
        self.settle();
    }

    /// The binary's word on what plays (a song's path, or none) and why a
    /// song didn't.
    pub fn now_playing(&mut self, now: Option<String>, playing: bool, refused: Option<String>) {
        self.now = now;
        self.playing = playing;
        if refused.is_some() {
            self.said = refused;
        }
        self.settle();
    }

    /// Ask for the next tags job, and make what is drawn agree.
    pub fn settle(&mut self) {
        if self.reading.is_none() {
            if let Some(f) = self.to_read.pop_front() {
                self.reading = Some(f.path.clone());
                self.last_asked = Some(f.clone());
                self.outbox.push(Out::Tags(f));
            }
        }
        let (heading, lines, listed) = self.list();
        self.listed = listed;
        let note = if !self.granted {
            "Music can't see your Music folder. Allow it in Settings, Apps, Music.".to_string()
        } else if self.index.songs.is_empty() && self.walked.is_some() && self.to_read.is_empty() && self.reading.is_none() {
            "No songs in your Music folder yet.".to_string()
        } else {
            String::new()
        };
        let reading = if self.reading.is_some() { format!(", reading {} more", self.to_read.len() + 1) } else { String::new() };
        let now = self.now.as_ref().and_then(|p| self.index.songs.get(p)).map(|s| format!("{} \u{2014} {}", s.title(), s.listed_artist()));
        let status = match (&self.said, now) {
            (Some(w), _) => w.clone(),
            (None, Some(n)) => format!("{}{n}", if self.playing { "Playing: " } else { "Paused: " }),
            (None, None) => format!("{} songs{reading}", self.index.songs.values().filter(|s| s.refused.is_none()).count()),
        };
        let tab = match self.place { Place::Songs => 0, Place::Albums | Place::Album(..) => 1, Place::Artists | Place::Artist(_) => 2 };
        let shown = Shown { tab, heading, lines, note, status, playing: self.playing };
        if self.view.shown.get_cloned() != shown {
            self.view.shown.set(shown);
        }
    }

    fn song_line(s: &Song) -> Line {
        Line { title: s.title().to_string(), detail: format!("{} \u{b7} {}", s.listed_artist(), s.album()), right: length(s.tags.millis) }
    }

    /// The heading, the rows, and the songs listed (for playing).
    fn list(&self) -> (Option<String>, Vec<Line>, Vec<String>) {
        match &self.place {
            Place::Songs => {
                let mut v: Vec<&Song> = self.index.songs.values().filter(|s| s.refused.is_none()).collect();
                v.sort_by_cached_key(|s| (s.title().to_lowercase(), s.path.clone()));
                (None, v.iter().map(|s| Self::song_line(s)).collect(), v.iter().map(|s| s.path.clone()).collect())
            }
            Place::Albums | Place::Artist(_) => {
                let artist = match &self.place { Place::Artist(a) => Some(a.as_str()), _ => None };
                let lines = self.index.albums(artist).iter().map(|a| Line {
                    title: a.name.to_string(),
                    detail: match a.year { Some(y) => format!("{} \u{b7} {y}", a.artist), None => a.artist.to_string() },
                    right: format!("{} songs", a.songs.len()),
                }).collect();
                (artist.map(|a| format!("Artists \u{203a} {a}")), lines, Vec::new())
            }
            Place::Album(artist, name) => {
                let albums = self.index.albums(Some(artist));
                let Some(a) = albums.iter().find(|a| a.name == name) else { return (Some(name.clone()), Vec::new(), Vec::new()) };
                let lines = a.songs.iter().map(|s| Line { title: s.title().to_string(), detail: match s.tags.track { Some(t) => format!("Track {t}"), None => String::new() }, right: length(s.tags.millis) }).collect();
                (Some(format!("{} \u{203a} {}", a.artist, a.name)), lines, a.songs.iter().map(|s| s.path.clone()).collect())
            }
            Place::Artists => {
                let lines = self.index.artists().iter().map(|a| Line { title: a.to_string(), detail: format!("{} albums", self.index.albums(Some(a)).len()), right: String::new() }).collect();
                (None, lines, Vec::new())
            }
        }
    }
}
