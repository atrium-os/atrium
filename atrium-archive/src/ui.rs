//! Archive's window (archive.md §4): the archive's list with a path bar,
//! a selection, Extract as the one accent action, and a band for
//! progress, results and errors. The window never waits on the decoder or
//! the disk: listing and extracting are [`Effect`]s the binary runs on a
//! worker thread, whose answers come back as [`Msg`]s.

use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use atrium_chrome::{
    truncate_to_width, AppMark, CommandPalette, CommandPaletteState, HeaderBar, PaletteEntry, PrimaryCta, QuickAccessBar, QuickAction, StatusBar,
    HEADER_BAR_H, STATUS_BAR_H,
};
use pergola::event::{Event, Key};
use pergola::geom::Rect;
use pergola::node::Node;
use pergola::reactive::Mutable;
use pergola::theme::{font, space, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{phosphor, Button};
use pergola::TextStyle;

use crate::extract::Outcome;
use crate::pack::{PackFormat, Packed};
use crate::Format;
use crate::model::{size_words, Listing, Row};

pub const ROW_H: f32 = 32.0;
const PATH_H: f32 = 34.0;
const BAND_H: f32 = 44.0;

/// The picker's slot in the window.
pub const PICK_SLOT: pergola::slot::SlotKey = 0x4152_4348;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Ctrl+O: an archive from the picker.
    Open,
    /// Ctrl+E: take out the selection (or everything) into a picked folder.
    Extract,
    /// Ctrl+N: a new archive of picked files, in this format.
    New(PackFormat),
    /// A click on row `i`; `add`: Ctrl held (toggle it in the selection).
    Click { i: usize, add: bool },
    /// A double click or Enter on row `i`: into a folder, or open a file
    /// with `press`, the press that asked (read while it was dispatched;
    /// None outside a press, and then nothing opens).
    Enter { i: usize, press: Option<[u8; 16]> },
    /// Backspace or the back button: up a folder.
    Up,
    /// The path bar's part `n` (0 is the top).
    Crumb(usize),
    SelectAll,
    Step(isize),
    /// Stop the extraction, or close the band.
    Cancel,
}

/// What the binary does off the window's thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Ask the picker for an archive.
    PickArchive,
    /// Ask the picker for the place to extract into; `pick` as for
    /// [`Effect::Extract`]. The picker makes a new folder there named
    /// `name`, or, for a lone compressed file (`lone`), a new file.
    PickDestination { pick: Option<Vec<u32>>, name: String, lone: bool, from: String },
    /// Open entry `index` (named `name`) in the person's app for it.
    OpenEntry { index: u32, name: String, press: [u8; 16] },
    /// Ask the picker for files to put in a new archive of `format`.
    PickToPack { format: PackFormat },
    /// Stop the running extraction or packing.
    Cancel,
}

/// What the worker answers.
#[derive(Debug)]
pub enum Msg {
    /// An archive came (picker or Files) and is being read.
    Opening { name: String },
    /// Its list, or why it can't be opened.
    Listed { name: String, got: Result<Listing, String> },
    /// Bytes and items done so far.
    Progress { bytes: u64, items: u32 },
    /// The extraction ended.
    Extracted { got: Result<Outcome, String> },
    /// The picker couldn't be asked, or failed.
    Picker(String),
    /// Packing: bytes and files so far.
    Packing { bytes: u64, files: u32 },
    /// Entry `name` was handed to an app (its name), or why not.
    OpenedIn { name: String, got: Result<String, String> },
    /// The new archive `name` is made, or why not (it is then left empty).
    Packed { name: String, got: Result<Packed, String> },
}

/// The band under the header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Band {
    /// Working: the words, and whether Cancel stops it.
    Busy(String, bool),
    /// A result or an error, with a Close.
    Said(String),
}

#[derive(Clone, Default)]
pub struct Shown {
    pub title: String,
    pub path: Vec<String>,
    pub rows: Vec<Row>,
    pub selected: BTreeSet<String>,
    pub cursor: Option<usize>,
    pub band: Option<Band>,
    pub status: String,
    pub can_extract: bool,
    /// Words in place of the list (nothing open yet).
    pub placeholder: String,
}

#[derive(Clone)]
pub struct ArchiveView {
    pub shown: Mutable<Shown>,
    pub size: Mutable<(f32, f32)>,
    pub palette: CommandPaletteState,
    pub palette_entries: Rc<Vec<PaletteEntry<Action>>>,
    pub actions: Arc<Mutex<Vec<Action>>>,
    pub dirty: Arc<AtomicBool>,
    /// The picker is showing (its slot covers the window).
    pub picking: Mutable<bool>,
}

fn palette_entries() -> Vec<PaletteEntry<Action>> {
    vec![
        PaletteEntry::new("Open Archive…", Action::Open).category("Archive").shortcut("Ctrl+O"),
        PaletteEntry::new("Extract…", Action::Extract).category("Archive").shortcut("Ctrl+E"),
        PaletteEntry::new("New Zip Archive…", Action::New(PackFormat::Zip)).category("Archive").shortcut("Ctrl+N"),
        PaletteEntry::new("New .tar.gz Archive…", Action::New(PackFormat::TarGz)).category("Archive"),
        PaletteEntry::new("Select All", Action::SelectAll).category("Selection").shortcut("Ctrl+A"),
        PaletteEntry::new("Up a Folder", Action::Up).category("Go").shortcut("Backspace"),
    ]
}

impl ArchiveView {
    pub fn new(size: (f32, f32), dirty: Arc<AtomicBool>) -> ArchiveView {
        let shown = Shown { placeholder: "Open an archive with Ctrl+O, or from Files.".into(), ..Shown::default() };
        ArchiveView {
            shown: Mutable::with_dirty(shown, dirty.clone()),
            size: Mutable::with_dirty(size, dirty.clone()),
            palette: CommandPaletteState::with_dirty(dirty.clone()),
            palette_entries: Rc::new(palette_entries()),
            actions: Arc::new(Mutex::new(Vec::new())),
            picking: Mutable::with_dirty(false, dirty.clone()),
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
    /// `press`: the raw key event's press (`pergola::window::activation_of`),
    /// since this runs before Pergola dispatches it.
    pub fn key(&self, ev: &Event, press: Option<[u8; 16]>) -> bool {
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
        let a = match key {
            Key::Char if primary && chars.eq_ignore_ascii_case("o") => Action::Open,
            Key::Char if primary && chars.eq_ignore_ascii_case("e") => Action::Extract,
            Key::Char if primary && chars.eq_ignore_ascii_case("n") => Action::New(PackFormat::Zip),
            Key::Char if primary && chars.eq_ignore_ascii_case("a") => Action::SelectAll,
            Key::Up => Action::Step(-1),
            Key::Down => Action::Step(1),
            Key::Backspace => Action::Up,
            Key::Escape => Action::Cancel,
            Key::Enter => match self.shown.read(|s| s.cursor) {
                Some(i) => Action::Enter { i, press },
                None => return false,
            },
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

/// A name for the screen: controls and bidi controls shown as `�`, never
/// obeyed (archive.md §5).
pub fn shown_name(s: &str) -> String {
    s.chars().map(|c| if c.is_control() || atrium_chrome::is_bidi_control(c) { '\u{FFFD}' } else { c }).collect()
}

impl View for ArchiveView {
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

        if let Some(b) = &s.band {
            let (words, button) = match b {
                Band::Busy(t, cancel) => (t.clone(), cancel.then_some("Cancel")),
                Band::Said(t) => (t.clone(), Some("Close")),
            };
            ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, BAND_H), fill: ctx.theme.bg_surface(), radius: 0.0 });
            text(ctx, 7001, &words, type_size::MD, Weight::Regular, false, space::LG, y + BAND_H / 2.0, w - 150.0);
            if let Some(label) = button {
                let sc = send.clone();
                Button::ghost(label).at(w - 120.0, y + 8.0).width(104.0).height(28.0).on_click(move || sc(Action::Cancel)).render(ctx);
            }
            y += BAND_H;
        }

        // The path bar: the archive, then each folder gone into.
        let mut x = space::LG;
        let crumbs: Vec<String> = std::iter::once(s.title.clone()).chain(s.path.iter().map(|p| shown_name(p))).collect();
        for (n, c) in crumbs.iter().enumerate() {
            let label = if n == 0 && c.is_empty() { "Archive".to_string() } else { c.clone() };
            let sc = send.clone();
            let bw = (label.chars().count() as f32 * 8.0 + 24.0).min(220.0);
            ctx.key(9000 + n as u64);
            Button::ghost(label).at(x, y + 3.0).width(bw).height(28.0).on_click(move || sc(Action::Crumb(n))).render(ctx);
            x += bw;
            if n + 1 < crumbs.len() {
                text(ctx, 9500 + n as u64, "›", type_size::MD, Weight::Regular, true, x + 2.0, y + PATH_H / 2.0, 12.0);
                x += 14.0;
            }
        }
        y += PATH_H;
        ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, 1.0), fill: ctx.theme.border_default(), radius: 0.0 });

        let body_h = (h - y - STATUS_BAR_H).max(0.0);
        if s.rows.is_empty() {
            text(ctx, 8201, &s.placeholder, type_size::MD, Weight::Regular, true, space::LG, y + body_h / 2.0, w - 2.0 * space::LG);
        }
        let fits = (body_h / ROW_H).max(0.0) as usize;
        let at = s.cursor.unwrap_or(0);
        let first = at.saturating_sub(fits.saturating_sub(1));
        let (size_x, date_x) = (w - 260.0, w - 140.0);
        for (n, r) in s.rows.iter().enumerate().skip(first).take(fits) {
            let ry = y + (n - first) as f32 * ROW_H;
            let chosen = s.selected.contains(&r.name) || s.cursor == Some(n);
            ctx.key(10_000 + n as u64);
            ctx.add(Node::Rect { rect: Rect::new(0.0, ry, w, ROW_H), fill: if chosen { ctx.theme.selection_bg() } else { pergola::Color::TRANSPARENT }, radius: 0.0 });
            let icon = if r.refused.is_some() { phosphor::WARNING } else if r.folder { phosphor::FOLDER } else { phosphor::FILE };
            ctx.key(30_000 + n as u64);
            pergola::widgets::Glyph::new(icon).size(16.0).color(ctx.theme.text_secondary()).at(space::LG, ry + 8.0).emit(ctx);
            let name = if r.name.is_empty() { s.title.clone() } else { shown_name(&r.name) };
            let name = match &r.refused {
                Some(why) => format!("{name}  (not taken out: {why})"),
                None => name,
            };
            text(ctx, 20_000 + n as u64 * 4, &name, type_size::MD, Weight::Regular, r.refused.is_some(), space::LG + 26.0, ry + ROW_H / 2.0, size_x - space::LG - 40.0);
            let size = if r.folder { format!("{} items", r.items) } else { size_words(r.size) };
            text(ctx, 20_001 + n as u64 * 4, &size, type_size::SM, Weight::Regular, true, size_x, ry + ROW_H / 2.0, 110.0);
            if let Some(t) = r.mtime {
                text(ctx, 20_002 + n as u64 * 4, &date(t), type_size::SM, Weight::Regular, true, date_x, ry + ROW_H / 2.0, 120.0);
            }
            // The row's hit area goes over its icon and words, which
            // would otherwise take the press themselves.
            ctx.key(40_000 + n as u64);
            let hit = ctx.add(Node::Rect { rect: Rect::new(0.0, ry, w, ROW_H), fill: pergola::Color::TRANSPARENT, radius: 0.0 });
            let (sc, sd) = (send.clone(), send.clone());
            ctx.on_click(hit, move || sc(Action::Click { i: n, add: { let m = pergola::input::pointer_modifiers(); m.ctrl || m.meta } }));
            ctx.on_double_click(hit, move || sd(Action::Enter { i: n, press: pergola::clipboard::current_activation() }));
        }

        let pal = self.palette.clone();
        let (so, sb, se, sn) = (send.clone(), send.clone(), send.clone(), send.clone());
        let mut header = HeaderBar::new(w)
            .app_mark(AppMark::new(phosphor::ARCHIVE, "Archive"))
            .quick_access(
                QuickAccessBar::new()
                    .open(move || so(Action::Open))
                    .action(QuickAction::new("New", phosphor::PLUS, "New archive of files  Ctrl+N", move || sn(Action::New(PackFormat::Zip))))
                    .back(!s.path.is_empty(), move || sb(Action::Up)),
            )
            .on_command_palette(move || pal.open());
        if !s.title.is_empty() {
            header = header.title(shown_name(&s.title), false);
        }
        header
            .primary_cta(PrimaryCta::new("Extract", Some(phosphor::ARROW_SQUARE_OUT), move || se(Action::Extract)).tooltip("Take out the selection, or everything  Ctrl+E").enabled(s.can_extract))
            .render(ctx);

        StatusBar::new(Rect::new(0.0, (h - STATUS_BAR_H).max(HEADER_BAR_H), w, STATUS_BAR_H)).status_text(s.status.clone()).render(ctx);

        let s_pal = send;
        CommandPalette::new(self.palette.clone(), &self.palette_entries, w, h, move |a| s_pal(a)).placeholder("Search Archive commands…").render(ctx);
        if self.picking.get() {
            let id = ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: pergola::Color::TRANSPARENT, radius: 0.0 });
            ctx.slot(id, PICK_SLOT);
        }
    }
}

/// A date as `YYYY-MM-DD` (UTC).
pub fn date(secs: i64) -> String {
    let z = secs.div_euclid(86_400) + 719_468;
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

/// The band's words for a finished extraction (review AR-M1: what didn't
/// finish is named).
/// What packing did, in a sentence.
pub fn packed_words(name: &str, p: &Packed) -> String {
    let mut s = match p.files {
        1 => format!("Made “{}”: 1 file, {}", shown_name(name), size_words(p.bytes)),
        n => format!("Made “{}”: {n} files, {}", shown_name(name), size_words(p.bytes)),
    };
    if let Some((first, why)) = p.skipped.first() {
        let n = p.skipped.len();
        s.push_str(&format!("; {n} left out (“{}”: {why}{})", shown_name(first), if n > 1 { ", …" } else { "" }));
    }
    s
}

pub fn outcome_words(o: &Outcome) -> String {
    let mut s = match (o.files, o.folders) {
        (1, _) => format!("Took out 1 file into “{}”", shown_name(&o.folder)),
        (n, _) => format!("Took out {n} files into “{}”", shown_name(&o.folder)),
    };
    if let Some(why) = &o.stopped {
        s = format!("{why}. {s}");
    }
    if !o.unfinished.is_empty() {
        let names: Vec<String> = o.unfinished.iter().take(3).map(|(n, _)| shown_name(n)).collect();
        let more = o.unfinished.len().saturating_sub(3);
        s.push_str(&format!("; {} didn't finish: {}{}", o.unfinished.len(), names.join(", "), if more > 0 { format!(" and {more} more") } else { String::new() }));
        if o.unfinished.len() == 1 {
            s.push_str(&format!(" ({})", o.unfinished[0].1));
        }
    }
    if !o.skipped.is_empty() {
        s.push_str(&format!("; {} left out", o.skipped.len()));
    }
    s
}

/// The window's side of the work.
pub struct Run {
    pub view: ArchiveView,
    pub listing: Option<Listing>,
    path: Vec<String>,
    selected: BTreeSet<String>,
    cursor: Option<usize>,
    rows: Vec<Row>,
    title: String,
    /// The open archive's own name, for the new folder's origin.
    archive: String,
    band: Option<Band>,
    busy: bool,
}

impl Run {
    pub fn new(view: ArchiveView) -> Run {
        Run { view, listing: None, path: Vec::new(), selected: BTreeSet::new(), cursor: None, rows: Vec::new(), title: String::new(), archive: String::new(), band: None, busy: false }
    }

    pub fn action(&mut self, a: Action) -> Vec<Effect> {
        let mut out = Vec::new();
        match a {
            Action::Open if !self.busy => out.push(Effect::PickArchive),
            Action::New(format) if !self.busy => out.push(Effect::PickToPack { format }),
            Action::Extract if !self.busy && self.listing.is_some() => {
                let pick = if self.selected.is_empty() && self.path.is_empty() {
                    None
                } else {
                    let chosen = if self.selected.is_empty() {
                        // Inside a folder with nothing chosen: that folder.
                        let mut up = self.path.clone();
                        let last: BTreeSet<String> = up.pop().into_iter().collect();
                        return self.extract_pick(&up, &last);
                    } else {
                        self.selected.clone()
                    };
                    return self.extract_pick(&self.path.clone(), &chosen);
                };
                out.push(self.destination(pick));
            }
            Action::Click { i, add } if i < self.rows.len() => {
                let name = self.rows[i].name.clone();
                if add {
                    if !self.selected.remove(&name) {
                        self.selected.insert(name);
                    }
                } else {
                    self.selected = [name].into();
                }
                self.cursor = Some(i);
            }
            Action::Enter { i, press } if i < self.rows.len() => {
                let r = &self.rows[i];
                if r.folder {
                    self.path.push(r.name.clone());
                    self.refresh_rows();
                } else if let (None, false, Some(press)) = (&r.refused, self.busy, press) {
                    let name = r.name.clone();
                    if let Some(index) = self.listing.as_ref().and_then(|l| l.file_at(&self.path, &name)) {
                        self.band = Some(Band::Busy(format!("Opening “{}”…", shown_name(&name)), false));
                        out.push(Effect::OpenEntry { index, name, press });
                    }
                }
            }
            Action::Up => {
                if self.path.pop().is_some() {
                    self.refresh_rows();
                }
            }
            Action::Crumb(n) => {
                self.path.truncate(n);
                self.refresh_rows();
            }
            Action::SelectAll => {
                self.selected = self.rows.iter().filter(|r| r.refused.is_none()).map(|r| r.name.clone()).collect();
            }
            Action::Step(d) if !self.rows.is_empty() => {
                let last = self.rows.len() - 1;
                let at = match self.cursor {
                    None => 0,
                    Some(c) => c.saturating_add_signed(d).min(last),
                };
                self.cursor = Some(at);
                self.selected = [self.rows[at].name.clone()].into();
            }
            Action::Cancel => {
                if self.busy {
                    out.push(Effect::Cancel);
                } else {
                    self.band = None;
                }
            }
            _ => {}
        }
        self.publish();
        out
    }

    fn extract_pick(&mut self, at: &[String], chosen: &BTreeSet<String>) -> Vec<Effect> {
        let Some(l) = &self.listing else { return Vec::new() };
        let pick = l.pick(at, chosen);
        if pick.is_empty() {
            self.band = Some(Band::Said("Nothing there can be taken out".into()));
            self.publish();
            return Vec::new();
        }
        vec![self.destination(Some(pick))]
    }

    fn destination(&self, pick: Option<Vec<u32>>) -> Effect {
        let lone = self.listing.as_ref().and_then(|l| l.format).is_some_and(|f| matches!(f, Format::Gz | Format::Xz | Format::Zst | Format::Bz2));
        Effect::PickDestination { pick, name: self.title.clone(), lone, from: self.archive.clone() }
    }

    pub fn msg(&mut self, m: Msg) {
        match m {
            Msg::Opening { name } => {
                self.busy = true;
                self.band = Some(Band::Busy(format!("Reading “{}”…", shown_name(&name)), false));
            }
            Msg::Listed { name, got } => {
                self.busy = false;
                match got {
                    Ok(l) => {
                        self.band = l.stopped.clone().map(Band::Said);
                        self.title = crate::extract::folder_name(&name);
                        self.archive = name;
                        self.listing = Some(l);
                        self.path.clear();
                        self.refresh_rows();
                    }
                    Err(why) => self.band = Some(Band::Said(format!("“{}” can't be opened: {why}", shown_name(&name)))),
                }
            }
            Msg::Progress { bytes, items } => {
                self.busy = true;
                self.band = Some(Band::Busy(format!("Taking out… {items} items, {}", size_words(bytes)), true));
            }
            Msg::Extracted { got } => {
                self.busy = false;
                self.band = Some(Band::Said(match got {
                    Ok(o) => outcome_words(&o),
                    Err(why) => format!("Nothing was taken out: {why}"),
                }));
            }
            Msg::Picker(why) => self.band = Some(Band::Said(why)),
            Msg::OpenedIn { name, got } => {
                self.band = Some(Band::Said(match got {
                    Ok(app) => format!("Opened “{}” in {}", shown_name(&name), shown_name(&app)),
                    Err(why) => format!("“{}” didn't open: {why}", shown_name(&name)),
                }));
            }
            Msg::Packing { bytes, files } => {
                self.busy = true;
                self.band = Some(Band::Busy(format!("Packing… {files} files, {}", size_words(bytes)), true));
            }
            Msg::Packed { name, got } => {
                self.busy = false;
                self.band = Some(Band::Said(match got {
                    Ok(p) => packed_words(&name, &p),
                    Err(why) => format!("“{}” wasn't made: {why}", shown_name(&name)),
                }));
            }
        }
        self.publish();
    }

    /// Packing is starting (the new archive was made by the picker).
    pub fn packing(&mut self) {
        self.busy = true;
        self.band = Some(Band::Busy("Packing…".into(), true));
        self.publish();
    }

    /// An extraction is starting (the destination was picked).
    pub fn extracting(&mut self) {
        self.busy = true;
        self.band = Some(Band::Busy("Taking out…".into(), true));
        self.publish();
    }

    fn refresh_rows(&mut self) {
        self.rows = self.listing.as_ref().map(|l| l.rows(&self.path)).unwrap_or_default();
        self.selected.clear();
        self.cursor = None;
    }

    fn publish(&self) {
        let status = match &self.listing {
            Some(l) => {
                let (files, bytes, packed) = l.totals();
                if packed > 0 {
                    format!("{files} files · {} · {} packed", size_words(bytes), size_words(packed))
                } else {
                    format!("{files} files · {}", size_words(bytes))
                }
            }
            None => String::new(),
        };
        let placeholder = if self.listing.is_some() { "This folder is empty".into() } else { "Open an archive with Ctrl+O, or from Files.".into() };
        self.view.shown.set(Shown {
            title: self.title.clone(),
            path: self.path.clone(),
            rows: self.rows.clone(),
            selected: self.selected.clone(),
            cursor: self.cursor,
            band: self.band.clone(),
            status,
            can_extract: self.listing.is_some() && !self.busy,
            placeholder,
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
        let v = ArchiveView::new((900.0, 600.0), dirty);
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
