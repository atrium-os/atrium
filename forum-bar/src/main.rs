//! forum-bar — Forum's top bar, to the shell design handoff (§1):
//! brand block, session line, surface chips with engine-state dots,
//! the centered space chip, the right icon row, and the clock.
//!
//! An ordinary graphics-only app (no window-management cap): surface
//! status comes over forum-ctl (`ListSurfaces`; a chip click sends
//! `Focus`), drawing goes through Pergola → frescod. Falls back to the
//! handoff's sample session when forum-ctl isn't reachable, so the bar
//! renders standalone (docs/spec/forum.md §3).

use std::time::Duration;

use std::sync::atomic::{AtomicBool, Ordering};
use std::rc::Rc;
use std::sync::Arc;

mod background;
mod game_mode;
mod power;
mod network;
mod vpn;
mod bluetooth;
mod status_panel;

use forum_ctl::{AppMenuBar, AppMenuSection, Intent, PadInfo, Reply, StatusContent, StatusEntry, StatusItem};
use lyra_protocol::wire::{action, FromControl, FromMedia, MediaAction, NowPlaying, SessionState, ToControl, ToMedia, VolumeMode};
use fresco_protocol::{WindowHints, WmRole};
use pergola::geom::{Axis, Rect};
use pergola::reactive::Mutable;
use pergola::theme::{radius, shell, stroke, type_size, Mode, Semantic, Weight};
use pergola::widgets::phosphor;
use pergola::widgets::popup::{MenuButton, MenuItem, MenuState, PanelButton, PANEL_PADDING};
use pergola::widgets::{RadioGroup, Slider, Toggle};
use pergola::{
    App, Chip, Color, Ctx, Divider, Dot, Draw, FlexStyle, Glyph, Label, Node, SizeSpec, StepResult,
    View, Window, WindowDesc,
};

/// One surface chip. Identity tint is app metadata (per the
/// visual-language rev. 1 note) — a small local map until the app
/// catalog carries it.
#[derive(Clone, PartialEq)]
struct ChipData {
    surface_id: u32,
    owner: String,
    glyph: char,
    /// Engine-state dot: accent_mark = deadline lane, info_fg = best-effort.
    state: StateKind,
    focused: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum StateKind {
    Deadline,
    BestEffort,
}

fn app_identity(owner: &str, t: Semantic) -> (char, Color) {
    let o = owner.to_ascii_lowercase();
    if o.contains("edit") || o.contains("artifex") {
        (phosphor::CODE, t.info_fg())
    } else if o.contains("stoa") || o.contains("term") {
        (phosphor::TERMINAL_WINDOW, t.success_fg())
    } else if o.contains("file") || o.contains("scrinium") {
        (phosphor::FILES, t.accent_fg())
    } else if o.contains("nav") || o.contains("brows") {
        (phosphor::COMPASS, t.brand_fg())
    } else if o.contains("mail") {
        (phosphor::ENVELOPE, t.info_fg())
    } else if o.contains("cal") || o.contains("fasti") {
        (phosphor::CALENDAR, t.danger_fg())
    } else if o.contains("pdf") {
        (phosphor::FILE_PDF, t.danger_fg())
    } else if o.contains("write") {
        (phosphor::FILE_TEXT, t.brand_fg())
    } else if o.contains("sheet") {
        (phosphor::TABLE, t.success_fg())
    } else if o.contains("slide") {
        (phosphor::PRESENTATION, t.warning_fg())
    } else if o.contains("diag") {
        (phosphor::PRESENTATION_CHART, t.brand_fg())
    } else if o.contains("media") || o.contains("player") {
        (phosphor::FILM_STRIP, t.accent_fg())
    } else if o.contains("curia") || o.contains("setting") {
        (phosphor::GEAR, t.text_secondary())
    } else {
        (phosphor::SQUARES_FOUR, t.text_secondary())
    }
}

struct BarView {
    /// The bar's width in points: the window's, which a live scale change
    /// (or a new mode) changes, so the main loop keeps it current.
    w: Rc<std::cell::Cell<f32>>,
    /// The window's height in points. At a fractional scale forum-wm
    /// rounds the bar's reserve up to whole pixels (38 pt at 1.25 is
    /// 48 px, 38.4 pt), and the bar must fill it: drawn to 38 pt, its
    /// last pixel row was left empty and the wallpaper showed between the
    /// bar and the windows below.
    h: Rc<std::cell::Cell<f32>>,
    chips: Mutable<Vec<ChipData>>,
    space: Mutable<(String, String)>,
    time: Mutable<String>,
    date: Mutable<String>,
    /// Set by the light/dark switch; the main loop asks the WM to change
    /// the system appearance, and the bar follows it like every app.
    want_dark: Mutable<Option<bool>>,
    /// What is playing (choragusd's active session), if anything.
    now: Mutable<Option<NowShown>>,
    /// Set by the now-playing button; the main loop sends it to choragusd.
    want_media: Mutable<Option<MediaAction>>,
    /// The gamepads and who holds each (forum-ctl `ListPads`), for the
    /// controller menu.
    pads: Mutable<Vec<PadInfo>>,
    /// The controller menu (open, highlight).
    pads_open: Mutable<MenuState>,
    /// Set by a "Take back" click: the main loop asks for the pads again.
    pads_stale: Arc<AtomicBool>,
    /// The system volume, and what the volume drop-down asks for.
    audio: Mutable<AudioShown>,
    want_audio: Mutable<Option<AudioAction>>,
    /// The volume drop-down: open, and its controls' values (kept in step
    /// with `audio` by the main loop, so a drag is not undone mid-way).
    audio_open: Mutable<MenuState>,
    vol_level: Mutable<f64>,
    vol_muted: Mutable<bool>,
    vol_output: Mutable<usize>,
    /// The current output's "Fixed volume" switch.
    vol_fixed: Mutable<bool>,
    /// Apps' status items (forum-status-items.md): the bar draws each
    /// one's icon and menu; picks go back through forum-wm.
    status: Mutable<Vec<StatusShown>>,
    /// Set by a pick or a slide: the main loop asks for the items again.
    status_stale: Arc<AtomicBool>,
    /// A press on the icon of an app that draws its own panel: the main
    /// loop asks frescod for a grant and passes its token to the app.
    want_drawn: Mutable<Option<DrawnAsk>>,
    /// The USB sticks served for this session (dispensatord), their menu,
    /// the last eject's refusal, and the part an Eject pick asks for.
    sticks: Mutable<Vec<atrium_media::Volume>>,
    sticks_open: Mutable<MenuState>,
    stick_note: Mutable<Option<String>>,
    want_eject: Mutable<Option<String>>,
    /// The Lock button was pressed: the main loop asks ostiarius.
    want_lock: Mutable<bool>,
    /// The network icon (atrium-net.md §7.1): status, its menu, and a pick.
    net: Mutable<network::NetShown>,
    net_open: Mutable<MenuState>,
    want_net: Mutable<Option<network::NetAction>>,
    /// The VPN item (vpn.md §7.4): shown while there is a tunnel.
    vpn: Mutable<vpn::VpnShown>,
    vpn_open: Mutable<MenuState>,
    want_vpn: Mutable<Option<vpn::VpnAction>>,
    /// The Bluetooth item (bluetooth.md §13): shown while a paired device
    /// is connected, with its battery.
    bt: Mutable<bluetooth::BtShown>,
    bt_open: Mutable<MenuState>,
    want_bt: Mutable<Option<bluetooth::BtAction>>,
    /// Running in the background (background-apps.md §3.2): shown while
    /// something does.
    bg: Mutable<background::BgShown>,
    bg_open: Mutable<MenuState>,
    want_bg: Mutable<Option<background::BgAction>>,
    /// The overflow menu: what the row had no room for (§ "Fitting").
    more_open: Mutable<MenuState>,
    /// Focused app's bar menus (optional), with open MenuState per section + overflow.
    app_menu: Mutable<Option<AppMenuShown>>,
    /// Set after picking an app menu entry so the main loop refreshes promptly.
    app_menu_stale: Arc<AtomicBool>,
    /// Active Game Mode lease state from `moderamend-status.sock` (fail-open).
    game_mode: Mutable<game_mode::GameModeShown>,
    /// Clicking the Game Mode chip sends `Intent::GameMode { Toggle }`.
    want_game_mode: Mutable<bool>,
    /// Live power, battery, thermal, and posture telemetry from `moderamend-status.sock`.
    power: Mutable<power::PowerShown>,
    power_open: Mutable<MenuState>,
    want_power: Mutable<Option<power::PowerMenuAction>>,
}

/// Focused app's top-bar menu sections plus persistent `MenuState`s.
#[derive(Clone)]
struct AppMenuShown {
    bar: AppMenuBar,
    states: Vec<Mutable<MenuState>>,
    overflow: Mutable<MenuState>,
}

/// Width reserved in the center of `forum-bar` for `frescod`'s trusted
/// origin capsule (`240 pt` on standard screens, proportional on tiny screens).
const TRUSTED_SLOT_PT: f32 = 240.0;

fn trusted_slot_w(bar_w: f32) -> f32 {
    let em = pergola::theme::size::em;
    let max_frac = (bar_w * 0.28).max(em(80.0));
    em(TRUSTED_SLOT_PT).min(max_frac).min((bar_w - 28.0).max(0.0)).max(0.0)
}

fn app_menu_items(items: &[StatusEntry]) -> (Vec<MenuItem>, Vec<Option<u32>>) {
    let mut out = Vec::new();
    let mut wire = Vec::new();
    let mut separate = false;
    for (i, e) in items.iter().enumerate() {
        let m = match e {
            StatusEntry::Separator => {
                separate = true;
                continue;
            }
            StatusEntry::Action { label, enabled } => MenuItem::new(label.clone()).enabled(*enabled),
            StatusEntry::Check { label, on, enabled } => MenuItem::new(label.clone()).checked(*on).enabled(*enabled),
            StatusEntry::Radio { label, on, enabled } => MenuItem::new(label.clone()).radio(*on).enabled(*enabled),
            StatusEntry::Slider { label, value } => MenuItem::slider(label.clone(), *value as f64),
        };
        out.push(if separate { m.separated() } else { m });
        wire.push(Some(i as u32));
        separate = false;
    }
    (out, wire)
}

fn app_menu_overflow_items(sections: &[(usize, &AppMenuSection)]) -> (Vec<MenuItem>, Vec<Option<(u32, u32)>>) {
    let mut out = Vec::new();
    let mut wire = Vec::new();
    for (sec_idx, sec) in sections {
        let mut head = MenuItem::new(sec.title.clone()).enabled(false);
        if !out.is_empty() {
            head = head.separated();
        }
        out.push(head);
        wire.push(None);
        let (items, idx_map) = app_menu_items(&sec.items);
        for (item, orig) in items.into_iter().zip(idx_map) {
            out.push(item);
            wire.push(orig.map(|i| (*sec_idx as u32, i)));
        }
    }
    (out, wire)
}

fn merge_app_menu(old: Option<&AppMenuShown>, new: Option<AppMenuBar>, dirty: Option<&Arc<AtomicBool>>) -> Option<Option<AppMenuShown>> {
    match (old, new) {
        (None, None) => None,
        (Some(_), None) => Some(None),
        (Some(o), Some(n)) if o.bar == n => None,
        (old_opt, Some(n)) => {
            let mk_state = || match dirty {
                Some(d) => Mutable::with_dirty(MenuState::default(), d.clone()),
                None => Mutable::new(MenuState::default()),
            };
            let states = n.menus.iter().enumerate().map(|(i, sec)| {
                if let Some(o) = old_opt.filter(|o| o.bar.app_id == n.app_id) {
                    if let Some(idx) = o.bar.menus.iter().position(|os| os.title == sec.title) {
                        if let Some(st) = o.states.get(idx) {
                            return st.clone();
                        }
                    } else if let Some(st) = o.states.get(i) {
                        return st.clone();
                    }
                }
                mk_state()
            }).collect();
            let overflow = old_opt
                .filter(|o| o.bar.app_id == n.app_id)
                .map_or_else(mk_state, |o| o.overflow.clone());
            Some(Some(AppMenuShown { bar: n, states, overflow }))
        }
    }
}

fn poll_app_menu() -> Option<AppMenuBar> {
    match forum_ctl::request(forum_ctl::default_socket_path(), &Intent::GetAppMenu) {
        Ok(Reply::AppMenu { menu }) => menu,
        _ => None,
    }
}

/// An app's own panel to open (forum-status-items.md §4): under the icon
/// at `rect` (layout px), `width` x `height` (layout px).
#[derive(Clone, Debug, PartialEq)]
struct DrawnAsk {
    app_id: String,
    rect: Rect,
    width: u16,
    height: u16,
}

/// One app's status item as the bar shows it, with its menu's state
/// (kept across polls, by app id).
#[derive(Clone)]
struct StatusShown {
    item: StatusItem,
    open: Mutable<MenuState>,
    /// A panel's controls' values (status_panel.rs).
    controls: status_panel::Controls,
    /// The app's vector icon, parsed, if it sent one fit to draw.
    vector: Option<Arc<pergola::icon::IconGeometry>>,
}

/// An app's vector icon, if it parses to something small and inside its
/// box (`IconGeometry::sane`); else the bar draws the app's glyph.
fn status_vector(svg: Option<&str>) -> Option<Arc<pergola::icon::IconGeometry>> {
    let g = pergola::icon::parse_icon(svg?);
    (!g.is_empty() && g.sane()).then(|| Arc::new(g))
}

/// An app's colour as its lit icon's fill: darkened as far as the icon
/// (`text_on_accent`) needs for 3:1 contrast (visual language, controls).
fn status_tint(t: &Semantic, tint: Option<[u8; 3]>) -> Option<pergola::Color> {
    let [r, g, b] = tint?;
    Some(pergola::Color::from_srgb8(r, g, b).fill_under(t.text_on_accent(), 3.0))
}

/// The heading over a status panel: the app's name, drawn by the bar.
const STATUS_PANEL_HEAD: f32 = 24.0;

/// An app's short name for the menu's heading: the registry id's last
/// part (the id comes from the launch registry, never from the app).
fn short_app_name(app_id: &str) -> &str {
    app_id.rsplit('.').next().unwrap_or(app_id)
}

/// A status item's menu as Pergola items: a heading (the app's name,
/// not pickable), then the app's entries, a separator marking the next
/// one. Also each Pergola item's index on the wire (None: the heading).
fn status_menu(item: &StatusItem) -> (Vec<MenuItem>, Vec<Option<u32>>) {
    let mut items = vec![MenuItem::new(short_app_name(&item.app_id)).enabled(false)];
    let mut wire = vec![None];
    let mut separate = true;
    let StatusContent::Menu(menu) = &item.content else { return (items, wire) };
    for (i, e) in menu.iter().enumerate() {
        let m = match e {
            StatusEntry::Separator => {
                separate = true;
                continue;
            }
            StatusEntry::Action { label, enabled } => MenuItem::new(label.clone()).enabled(*enabled),
            StatusEntry::Check { label, on, enabled } => MenuItem::new(label.clone()).checked(*on).enabled(*enabled),
            StatusEntry::Radio { label, on, enabled } => MenuItem::new(label.clone()).radio(*on).enabled(*enabled),
            StatusEntry::Slider { label, value } => MenuItem::slider(label.clone(), *value as f64),
        };
        items.push(if separate { m.separated() } else { m });
        wire.push(Some(i as u32));
        separate = false;
    }
    (items, wire)
}

/// The items from the WM, keeping each app's menu state. None when
/// nothing changed (same apps, same generations).
fn merge_status(old: &[StatusShown], new: Vec<StatusItem>, dirty: Option<&Arc<AtomicBool>>) -> Option<Vec<StatusShown>> {
    let same = old.len() == new.len()
        && old.iter().zip(&new).all(|(o, n)| o.item.app_id == n.app_id && o.item.generation == n.generation);
    if same {
        return None;
    }
    Some(new.into_iter().map(|item| {
        let (open, controls) = match old.iter().find(|o| o.item.app_id == item.app_id) {
            Some(o) => (o.open.clone(), o.controls.clone()),
            None => (
                match dirty {
                    Some(d) => Mutable::with_dirty(MenuState::default(), d.clone()),
                    None => Mutable::new(MenuState::default()),
                },
                status_panel::Controls::new(dirty.cloned()),
            ),
        };
        if let StatusContent::Panel(p) = &item.content {
            controls.sync(p);
        }
        let vector = status_vector(item.svg.as_deref());
        StatusShown { item, open, controls, vector }
    }).collect())
}

/// Apps' status items from the WM; none when it isn't reachable.
fn poll_status_items() -> Vec<StatusItem> {
    match forum_ctl::request(forum_ctl::default_socket_path(), &Intent::ListStatusItems) {
        Ok(Reply::StatusItems { items }) => items,
        _ => Vec::new(),
    }
}

/// The controller menu's line for one pad: its name, and the app holding
/// it or that it follows focus.
fn pad_line(p: &PadInfo) -> String {
    let mut name = p.pad.name.clone();
    if name.is_empty() {
        name = format!("Controller {}", p.pad.device_id);
    }
    if name.chars().count() > 24 {
        name = name.chars().take(23).collect::<String>() + "…";
    }
    if p.pad.held_by == 0 {
        format!("{name} · follows focus")
    } else {
        // The app's short name: the registry id's last part.
        let app = p.held_by_app.rsplit('.').next().unwrap_or(&p.held_by_app);
        format!("{name} · held by {app}")
    }
}

/// The bar's view of choragusd's `NowPlaying`.
#[derive(Clone, PartialEq, Debug)]
struct NowShown {
    /// "title · app", cut to fit.
    line: String,
    playing: bool,
    can_toggle: bool,
}

/// Longest now-playing line, in characters.
const NOW_MAX: usize = 36;

fn now_shown(np: &NowPlaying) -> Option<NowShown> {
    if np.state == SessionState::None {
        return None;
    }
    // The app's short name: the registry id's last part.
    let app = np.app_id.rsplit('.').next().unwrap_or(&np.app_id);
    let mut line = if np.title.is_empty() { app.to_string() } else { format!("{} · {app}", np.title) };
    if line.chars().count() > NOW_MAX {
        line = line.chars().take(NOW_MAX - 1).collect::<String>() + "…";
    }
    Some(NowShown {
        line,
        playing: np.state == SessionState::Playing,
        can_toggle: np.actions & (action::PLAY | action::PAUSE) != 0,
    })
}

// -- fitting the row (resolution-independence.md §6.3) -----------------------

/// What the bar leaves out when its row doesn't fit, first to go first:
/// what only informs before what can be pressed, and what can be pressed
/// moves into the overflow menu rather than going away. The clock, the
/// space, the status items and the system menus always stay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Shed {
    /// "seat0 · lucius · forum-wm".
    Session,
    /// What is playing, in words (the note and play/pause stay).
    NowLine,
    /// The battery, activity and bell icons (they open nothing yet).
    Idle,
    /// Light/dark and Lock: into the overflow menu.
    Actions,
    /// Subtle Game Mode indicator chip (`moderamend-status.sock`).
    GameMode,
    /// The surface chips (the dock and overview reach them too).
    Surfaces,
    /// The word "atrium" (the mark stays).
    BrandWord,
    /// The workspace chip (`atelier #a3f8`) when a bar is extremely narrow.
    Space,
    /// The date under the time.
    Date,
}

/// How many of `optional` (widths, in `SHED_ORDER`) to leave out, from
/// the front, so the row fits `avail`: `base` is what always shows, and
/// the overflow button (`more_w`) shows once something from `more_from`
/// on has gone.
fn shed_count(avail: f32, base: f32, optional: &[f32], more_from: usize, more_w: f32) -> usize {
    let total: f32 = optional.iter().sum();
    let mut gone = 0.0;
    for k in 0..=optional.len() {
        let more = if k > more_from { more_w } else { 0.0 };
        if base + total - gone + more <= avail {
            return k;
        }
        if k < optional.len() {
            gone += optional[k];
        }
    }
    optional.len()
}

fn text_w(s: &str, family: &str, size: f32, weight: Weight) -> f32 {
    Node::measure_text(s, &pergola::TextStyle { family: family.into(), size, weight, color: Color::TRANSPARENT }).w
}

/// An icon trigger's width (the status items, the system menus, More).
fn trigger_w() -> f32 {
    (pergola::theme::size::em(15.0) + 12.0).round()
}

/// The design's reference session, shown only without a window manager
/// ([`poll_status`]): nothing tells the bar the real names yet.
const SESSION_LINE: &str = "seat0 · lucius · forum-wm";

impl BarView {
    /// What to leave out at the bar's width and text size: the row's
    /// pieces measured as Pergola lays them out (the root's 16 pt gaps and
    /// 14 pt padding, each group's own gaps), lowest priority first.
    /// Where the bar's bottom edge goes: its window's foot when that is
    /// the bar's height rounded up to whole pixels, else its own height
    /// (before forum-wm has sized the window to a new text size).
    fn bottom(&self) -> f32 {
        let (h, b) = (self.h.get(), shell::bar_h());
        if h >= b && h < b + 1.0 { h } else { b }
    }

    fn zone_widths(&self) -> (f32, f32) {
        let w = self.w.get();
        let slot_w = trusted_slot_w(w);
        let side_w = ((w - 28.0 - slot_w) / 2.0).max(0.0);
        (side_w, slot_w)
    }

    /// Showing the design's reference session, not a real one.
    fn reference(&self) -> bool {
        !self.space.get_cloned().0.is_empty()
    }

    fn shed(&self) -> Vec<Shed> {
        use pergola::theme::font;
        let (side_w, _) = self.zone_widths();
        let glyph = |g: char, sz: f32| text_w(&g.to_string(), font::ICONS, sz, Weight::Regular);
        let trig = trigger_w();
        let (gap, row_gap) = (16.0, 14.0);

        // Left zone shedding against `side_w` (keeps centered trusted capsule untouched).
        let mut out = Vec::new();
        if self.app_menu.get_cloned().is_none() {
            let base_l = 18.0 + gap + 1.0 + 4.0;
            let chips = self.chips.get_cloned();
            let chip_w: f32 = chips.iter().map(|c| 2.0 * 9.0 + glyph(c.glyph, 14.0) + 6.0 + 5.0).sum::<f32>() + 4.0 * (chips.len().max(1) - 1) as f32;
            let session_w = if self.reference() {
                gap + text_w(SESSION_LINE, font::MONO, type_size::XS, Weight::Regular)
            } else {
                0.0
            };
            let opt_l = [
                (Shed::Session, session_w),
                (Shed::Surfaces, gap + chip_w),
                (Shed::BrandWord, 8.0 + text_w("atrium", font::MONO, type_size::SM, Weight::Semibold)),
            ];
            let w_l: Vec<f32> = opt_l.iter().map(|x| x.1).collect();
            let k_l = shed_count(side_w, base_l, &w_l, w_l.len(), 0.0);
            for (s, _) in &opt_l[..k_l] {
                out.push(*s);
            }
        }

        // Right zone shedding against `side_w` (space pill + status + system icons + clock).
        let mut base_r = 4.0;
        let mut now_line = 0.0;
        if let Some(n) = self.now.get_cloned() {
            base_r += gap + glyph(phosphor::MUSIC_NOTE_SIMPLE, 13.0) + if n.can_toggle { 6.0 + glyph(phosphor::PLAY, 15.0) } else { 0.0 };
            now_line = 6.0 + text_w(&n.line, font::SANS, type_size::XS, Weight::Regular);
        }
        let status = self.status.get_cloned().len() as f32;
        if status > 0.0 {
            base_r += gap + status * trig + 10.0 * (status - 1.0) + gap + 1.0;
        }
        let menus = 2.0 + f32::from(!self.sticks.get_cloned().is_empty()) + f32::from(!self.pads.get_cloned().is_empty());
        base_r += menus * trig + (menus - 1.0) * row_gap;
        let time = text_w(&self.time.get_cloned(), font::SANS, type_size::SM, Weight::Medium);
        let date = text_w(&self.date.get_cloned(), font::MONO, type_size::XXS, Weight::Regular);
        base_r += gap + time;
        let (ws_name, ws_hash) = self.space.get_cloned();
        let space_w = if !self.reference() { 0.0 } else { gap + 2.0 * 10.0 + glyph(phosphor::STACK_SIMPLE, 13.0) + 7.0
            + text_w(&ws_name, font::MONO, type_size::XS, Weight::Regular)
            + 7.0
            + text_w(&format!("#{ws_hash}"), font::MONO, type_size::XS, Weight::Regular) };
        let one = |g: char| row_gap + glyph(g, 15.0).max(22.0);
        let gm_w = if self.game_mode.get_cloned().active {
            gap + 2.0 * 9.0 + glyph(phosphor::GAME_CONTROLLER, 13.0) + 6.0
                + text_w("Game Mode", font::SANS, type_size::XS, Weight::Regular)
        } else {
            0.0
        };
        let pwr = self.power.get_cloned();
        let (pwr_glyph, pwr_label) = power::battery_glyph_and_label(&pwr);
        let pwr_w = one(pwr_glyph)
            + pwr_label
                .as_ref()
                .map_or(0.0, |l| 4.0 + text_w(l, font::SANS, type_size::XS, Weight::Regular));
        let opt_r = [
            (Shed::NowLine, now_line),
            (Shed::Idle, pwr_w + one(phosphor::PULSE) + one(phosphor::BELL)),
            (Shed::Actions, one(phosphor::MOON) + one(phosphor::LOCK_SIMPLE)),
            (Shed::GameMode, gm_w),
            (Shed::Space, space_w),
            (Shed::Date, (date - time).max(0.0)),
        ];
        let w_r: Vec<f32> = opt_r.iter().map(|x| x.1).collect();
        let k_r = shed_count(side_w, base_r, &w_r, 1, row_gap + trig);
        for (s, _) in &opt_r[..k_r] {
            out.push(*s);
        }
        out.sort();
        out
    }
}

/// A right-row icon: Phosphor glyph centered inside a 22×22 hover/press pill.
fn icon_glyph(ctx: &mut Ctx, glyph: char, on_click: Option<Box<dyn Fn() + 'static>>) {
    let t = ctx.theme;
    let id = ctx.push(Node::stack_filled(
        Axis::Horizontal,
        Rect::new(0.0, 0.0, 22.0, 22.0),
        0.0,
        Color::TRANSPARENT,
        radius::SM,
    ));
    ctx.set_flex(id, FlexStyle {
        align: pergola::Align::Center,
        justify: pergola::Justify::Center,
        ..FlexStyle::default()
    });
    let hovered = ctx.is_hovered(id);
    let pressed = ctx.is_pressed(id);
    if pressed || hovered {
        if let Some(Node::Stack { fill, .. }) = ctx.tree.get_mut(id) {
            *fill = Some(if pressed { t.state_pressed() } else { t.state_hover() });
        }
    }
    let ink = if hovered || pressed { t.accent_fg() } else { t.text_secondary() };
    Glyph::new(glyph).size(15.0).color(ink).emit(ctx);
    match on_click {
        Some(f) => ctx.on_click(id, move || f()),
        None => ctx.on_click(id, || {}),
    }
    ctx.pop();
}

impl View for BarView {
    fn render(&self, ctx: &mut Ctx) {
        let t = ctx.theme;
        let shed = self.shed();
        let gone = |s: Shed| shed.contains(&s);

        let (side_w, slot_w) = self.zone_widths();

        // Top bar body: 3 strict horizontal zones (`left_zone`, empty
        // centered `center_slot` reserved for frescod's `#0E1114` trusted
        // capsule, and `right_zone`), preventing any menu/item overlap.
        ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, self.w.get(), self.bottom()), fill: t.bg_surface(), radius: 0.0 });
        let root = ctx.push(Node::stack_filled(
            Axis::Horizontal,
            Rect::new(0.0, 0.0, self.w.get(), self.bottom() - 1.0),
            0.0,
            t.bg_surface(),
            0.0,
        ));
        ctx.set_flex(root, FlexStyle {
            padding_x: Some(14.0),
            align: pergola::Align::Center,
            ..FlexStyle::default()
        });

        // ── Left zone: Atrium mark + focused-app menus (or session/chips) ──
        let left_zone = ctx.push(Node::hstack(Rect::new(0.0, 0.0, side_w, 0.0), 12.0));
        ctx.set_flex(left_zone, FlexStyle {
            basis: Some(side_w),
            max_width: Some(side_w),
            align: pergola::Align::Center,
            ..FlexStyle::default()
        });

        let app_menu = self.app_menu.get_cloned();

        // Brand: 18px architectural deep-teal emblem + app name (or `atrium`).
        let brand = ctx.push(Node::hstack(Rect::ZERO_SIZED, 8.0));
        ctx.set_flex(brand, FlexStyle { align: pergola::Align::Center, ..FlexStyle::default() });
        let mark = ctx.push(Node::stack_filled(
            Axis::Horizontal,
            Rect::new(0.0, 0.0, 18.0, 18.0),
            0.0,
            t.brand_border(),
            radius::XS,
        ));
        ctx.set_flex(mark, FlexStyle {
            padding: stroke::DEFAULT,
            align: pergola::Align::Center,
            justify: pergola::Justify::Center,
            ..FlexStyle::default()
        });
        let inner = ctx.push(Node::stack_filled(
            Axis::Horizontal,
            Rect::new(0.0, 0.0, 16.0, 16.0),
            0.0,
            t.brand_bg(),
            (radius::XS - stroke::DEFAULT).max(0.0),
        ));
        ctx.set_flex(inner, FlexStyle {
            padding_x: Some(3.0),
            align: pergola::Align::Center,
            ..FlexStyle::default()
        });
        ctx.add(Node::Rect {
            rect: Rect::new(0.0, 0.0, 2.0, 10.0),
            fill: t.brand_fg(),
            radius: 1.0,
        });
        ctx.pop();
        ctx.pop();
        let mut brand_w = 18.0_f32;
        if let Some(ref am) = app_menu {
            Label::new(am.bar.app_name.clone())
                .size(type_size::SM)
                .weight(Weight::Semibold)
                .emit(ctx);
            brand_w += 8.0 + text_w(&am.bar.app_name, pergola::theme::font::SANS, type_size::SM, Weight::Semibold);
        } else if !gone(Shed::BrandWord) {
            Label::new("atrium")
                .mono()
                .size(type_size::SM)
                .weight(Weight::Semibold)
                .emit(ctx);
            brand_w += 8.0 + text_w("atrium", pergola::theme::font::MONO, type_size::SM, Weight::Semibold);
        }
        ctx.pop(); // brand

        if let Some(am) = app_menu {
            Divider::vertical(16.0).emit(ctx);
            let menu_row = ctx.push(Node::hstack(Rect::ZERO_SIZED, 4.0));
            ctx.set_flex(menu_row, FlexStyle { align: pergola::Align::Center, ..FlexStyle::default() });
            let avail_menus = (side_w - brand_w - 25.0).max(0.0);
            let measure_btn = |title: &str| {
                MenuButton::new(title, Mutable::new(MenuState::default()), Vec::new(), |_| {})
                    .width(0.0)
                    .compact()
                    .attached()
                    .natural_width()
            };
            let overflow_w = measure_btn("»") + 4.0;
            let widths: Vec<f32> = am.bar.menus.iter().map(|s| measure_btn(&s.title)).collect();
            let total_w: f32 = widths.iter().sum::<f32>() + 4.0 * widths.len().saturating_sub(1) as f32;
            let mut fit = 0usize;
            if total_w <= avail_menus {
                fit = am.bar.menus.len();
            } else {
                let mut used = 0.0_f32;
                let cap = (avail_menus - overflow_w).max(0.0);
                for (i, w) in widths.iter().enumerate() {
                    let step = *w + if i > 0 { 4.0 } else { 0.0 };
                    if used + step <= cap {
                        used += step;
                        fit += 1;
                    } else {
                        break;
                    }
                }
            }
            for (sec_idx, sec) in am.bar.menus.iter().take(fit).enumerate() {
                let Some(open) = am.states.get(sec_idx).cloned() else { continue };
                let (items, wire) = app_menu_items(&sec.items);
                let wire = Rc::new(wire);
                let app_id = am.bar.app_id.clone();
                let stale = self.app_menu_stale.clone();
                let sec_u = sec_idx as u32;
                let button = MenuButton::new(sec.title.clone(), open, items, move |i| {
                    let Some(&Some(index)) = wire.get(i) else { return };
                    let r = forum_ctl::request(
                        forum_ctl::default_socket_path(),
                        &Intent::PickAppMenu { app_id: app_id.clone(), menu: sec_u, index },
                    );
                    if !matches!(r, Ok(Reply::Ack)) {
                        eprintln!("forum-bar: pick app menu {app_id} {sec_u}:{index}: {r:?}");
                    }
                    stale.store(true, Ordering::Relaxed);
                })
                .width(0.0)
                .compact()
                .attached();
                ctx.place(button);
            }
            if fit < am.bar.menus.len() {
                let tail: Vec<(usize, &AppMenuSection)> = am.bar.menus.iter().enumerate().skip(fit).collect();
                let (items, wire) = app_menu_overflow_items(&tail);
                let wire = Rc::new(wire);
                let app_id = am.bar.app_id.clone();
                let stale = self.app_menu_stale.clone();
                let button = MenuButton::new("»", am.overflow, items, move |i| {
                    let Some(&Some((menu, index))) = wire.get(i) else { return };
                    let r = forum_ctl::request(
                        forum_ctl::default_socket_path(),
                        &Intent::PickAppMenu { app_id: app_id.clone(), menu, index },
                    );
                    if !matches!(r, Ok(Reply::Ack)) {
                        eprintln!("forum-bar: pick overflow menu {app_id} {menu}:{index}: {r:?}");
                    }
                    stale.store(true, Ordering::Relaxed);
                })
                .width(0.0)
                .compact()
                .attached();
                ctx.place(button);
            }
            ctx.pop();
        } else {
            // Session line.
            if self.reference() && !gone(Shed::Session) {
                Label::new(SESSION_LINE)
                    .mono()
                    .size(type_size::XS)
                    .color(t.text_secondary())
                    .emit(ctx);
            }

            if (self.reference() && !gone(Shed::Session)) || !gone(Shed::Surfaces) {
                Divider::vertical(16.0).emit(ctx);
            }

            // Surface strip: one chip per live surface.
            let strip = ctx.push(Node::hstack(Rect::ZERO_SIZED, 4.0));
            ctx.set_flex(strip, FlexStyle { align: pergola::Align::Center, ..FlexStyle::default() });
            let chips = if gone(Shed::Surfaces) { Vec::new() } else { self.chips.get_cloned() };
            for chip in chips {
                let glyph = chip.glyph;
                let (_, tint) = app_identity(&chip.owner, t);
                let dot = match chip.state {
                    StateKind::Deadline => t.accent_mark(),
                    StateKind::BestEffort => t.info_fg(),
                };
                let sid = chip.surface_id;
                Chip::new(
                    shell::SURFACE_CHIP_H,
                    Draw(move |ctx: &mut Ctx| {
                        Glyph::new(glyph).size(14.0).color(tint).emit(ctx);
                        Dot::new(5.0, dot).emit(ctx);
                    }),
                )
                .active(chip.focused)
                .on_click(move || {
                    let sock = forum_ctl::default_socket_path();
                    let _ = forum_ctl::request(&sock, &Intent::Focus { surface_id: sid });
                })
                .render(ctx);
            }
            ctx.pop();
        }
        let left_sp = ctx.add(Node::hstack(Rect::ZERO_SIZED, 0.0));
        ctx.set_flex(left_sp, FlexStyle::grow(1.0));
        ctx.pop(); // left_zone

        // ── Center reserved slot: frescod composites the #0E1114 trusted capsule here ──
        let center_slot = ctx.add(Node::hstack(Rect::new(0.0, 0.0, slot_w, 0.0), 0.0));
        ctx.set_flex(center_slot, FlexStyle {
            basis: Some(slot_w),
            max_width: Some(slot_w),
            ..FlexStyle::default()
        });

        // ── Right zone: workspace chip, now playing, status, system icons, clock ──
        let right_zone = ctx.push(Node::hstack(Rect::new(0.0, 0.0, side_w, 0.0), 14.0));
        ctx.set_flex(right_zone, FlexStyle {
            basis: Some(side_w),
            max_width: Some(side_w),
            align: pergola::Align::Center,
            justify: pergola::Justify::End,
            ..FlexStyle::default()
        });

        if self.reference() && !gone(Shed::Space) {
            let (ws_name, ws_hash) = self.space.get_cloned();
            Chip::new(
                shell::SPACE_CHIP_H,
                Draw(move |ctx: &mut Ctx| {
                    let t = ctx.theme;
                    Glyph::new(phosphor::STACK_SIMPLE).size(13.0).color(t.accent_fg()).emit(ctx);
                    Label::new(ws_name.clone()).mono().size(type_size::XS).emit(ctx);
                    Label::new(format!("#{ws_hash}"))
                        .mono()
                        .size(type_size::XS)
                        .color(t.text_secondary())
                        .emit(ctx);
                }),
            )
            .active(true)
            .gap(7.0)
            .pad(10.0)
            .on_click(|| {})
            .render(ctx);
        }

        // Game Mode indicator chip (`moderamend-status.sock`, zero extra `accent_fill` CTA).
        {
            let gm = self.game_mode.get_cloned();
            if gm.active && !gone(Shed::GameMode) {
                let want = self.want_game_mode.clone();
                Chip::new(
                    shell::SPACE_CHIP_H,
                    Draw(move |ctx: &mut Ctx| {
                        let t = ctx.theme;
                        Glyph::new(phosphor::GAME_CONTROLLER)
                            .size(13.0)
                            .color(t.accent_fg())
                            .emit(ctx);
                        Label::new("Game Mode")
                            .size(type_size::XS)
                            .color(t.text_primary())
                            .emit(ctx);
                    }),
                )
                .active(true)
                .gap(6.0)
                .pad(9.0)
                .on_click(move || want.set(true))
                .render(ctx);
            }
        }

        // Now playing: a note, what it is, and play/pause.
        if let Some(n) = self.now.get_cloned() {
            let np = ctx.push(Node::hstack(Rect::ZERO_SIZED, 6.0));
            ctx.set_flex(np, FlexStyle { align: pergola::Align::Center, ..FlexStyle::default() });
            Glyph::new(phosphor::MUSIC_NOTE_SIMPLE).size(13.0).color(t.accent_fg()).emit(ctx);
            if !gone(Shed::NowLine) {
                Label::new(n.line.clone()).size(type_size::XS).color(t.text_secondary()).emit(ctx);
            }
            if n.can_toggle {
                let want = self.want_media.clone();
                let g = if n.playing { phosphor::PAUSE } else { phosphor::PLAY };
                icon_glyph(ctx, g, Some(Box::new(move || want.set(Some(MediaAction::PlayPause)))));
            }
            ctx.pop();
        }

        let pads = self.pads.get_cloned();

        // Apps' status items (forum-status-items.md §1): their own group,
        // left of the system icons and set apart from them by a rule, so
        // a glyph that looks like a system icon still sits among apps.
        // The bar draws the icon and the menu, headed by the app's name.
        let status = self.status.get_cloned();
        if !status.is_empty() {
            let group = ctx.push(Node::hstack(Rect::ZERO_SIZED, 10.0));
            ctx.set_flex(group, FlexStyle { align: pergola::Align::Center, ..FlexStyle::default() });
            for s in &status {
                let label = if s.item.tooltip.is_empty() { short_app_name(&s.item.app_id).to_string() } else { s.item.tooltip.clone() };
                // A panel the app draws itself (§4): the press asks for a
                // grant; the icon is lit while frescod says it is open.
                if let StatusContent::Drawn { width, height } = s.item.content {
                    let (want, app_id) = (self.want_drawn.clone(), s.item.app_id.clone());
                    let button = PanelButton::hosted(label, s.open.clone(), move |rect| {
                        want.set(Some(DrawnAsk { app_id: app_id.clone(), rect, width, height }));
                    });
                    let button = match &s.vector {
                        Some(v) => button.vector_icon(v.clone(), s.item.glyph, 15.0, Some(t.text_secondary())),
                        None => button.icon(s.item.glyph, 15.0, Some(t.text_secondary())),
                    };
                    let button = match status_tint(&t, s.item.tint) {
                        Some(c) => button.tint(c),
                        None => button,
                    };
                    ctx.place(button);
                    continue;
                }
                // A panel the app described: laid out and drawn by the bar,
                // under the app's name.
                if let StatusContent::Panel(p) = &s.item.content {
                    let w = p.width as f32;
                    let (_, h) = status_panel::laid_out(p, 0.0, 0.0, w - 2.0 * PANEL_PADDING);
                    let size = pergola::geom::Size::new(w, 2.0 * PANEL_PADDING + STATUS_PANEL_HEAD + h);
                    let (panel, controls) = (p.clone(), s.controls.clone());
                    let sink = status_panel::Sink { app_id: s.item.app_id.clone(), stale: self.status_stale.clone() };
                    let name = short_app_name(&s.item.app_id).to_string();
                    let button = PanelButton::new(label, s.open.clone(), size, move |ctx: &mut Ctx, inner: Rect| {
                        let t = ctx.theme;
                        status_panel::text_at(ctx, &name, inner.x(), inner.y(), inner.w(), type_size::XS, Weight::Semibold, false, t.text_secondary());
                        let (pieces, _) = status_panel::laid_out(&panel, inner.x(), inner.y() + STATUS_PANEL_HEAD, inner.w());
                        status_panel::draw(ctx, &pieces, &controls, &sink);
                    })
                    .attached();
                    let button = match &s.vector {
                        Some(v) => button.vector_icon(v.clone(), s.item.glyph, 15.0, Some(t.text_secondary())),
                        None => button.icon(s.item.glyph, 15.0, Some(t.text_secondary())),
                    };
                    let button = match status_tint(&t, s.item.tint) {
                        Some(c) => button.tint(c),
                        None => button,
                    };
                    ctx.place(button);
                    continue;
                }
                let (items, wire) = status_menu(&s.item);
                let wire = Rc::new(wire);
                let (w1, w2) = (wire.clone(), wire);
                let (a1, a2) = (s.item.app_id.clone(), s.item.app_id.clone());
                let (st1, st2) = (self.status_stale.clone(), self.status_stale.clone());
                let button = MenuButton::new(label, s.open.clone(), items, move |i| {
                    let Some(&Some(index)) = w1.get(i) else { return };
                    let r = forum_ctl::request(forum_ctl::default_socket_path(), &Intent::StatusPick { app_id: a1.clone(), index });
                    if !matches!(r, Ok(Reply::Ack)) {
                        eprintln!("forum-bar: status pick {a1} {index}: {r:?}");
                    }
                    st1.store(true, Ordering::Relaxed);
                })
                .on_slide(move |i, value| {
                    let Some(&Some(index)) = w2.get(i) else { return };
                    let r = forum_ctl::request(forum_ctl::default_socket_path(), &Intent::StatusSlide { app_id: a2.clone(), index, value: value as f32 });
                    if !matches!(r, Ok(Reply::Ack)) {
                        eprintln!("forum-bar: status slide {a2} {index}: {r:?}");
                    }
                    st2.store(true, Ordering::Relaxed);
                })
                .attached();
                let button = match &s.vector {
                    Some(v) => button.vector_icon(v.clone(), s.item.glyph, 15.0, Some(t.text_secondary())),
                    None => button.icon(s.item.glyph, 15.0, Some(t.text_secondary())),
                };
                let button = match status_tint(&t, s.item.tint) {
                    Some(c) => button.tint(c),
                    None => button,
                };
                ctx.place(button);
            }
            ctx.pop();
            let gap = ctx.push(Node::hstack(Rect::ZERO_SIZED, 0.0));
            ctx.set_flex(gap, FlexStyle { align: pergola::Align::Center, ..FlexStyle::default() });
            Divider::vertical(16.0).emit(ctx);
            ctx.pop();
        }

        // Right icon row.
        let row = ctx.push(Node::hstack(Rect::ZERO_SIZED, 14.0));
        ctx.set_flex(row, FlexStyle { align: pergola::Align::Center, ..FlexStyle::default() });
        // USB sticks (device-assignment.md §6.6): shown while one is
        // served for this session; its menu ejects one. The bar draws it,
        // like the other system icons; dispensatord decides who may eject.
        let sticks = self.sticks.get_cloned();
        if !sticks.is_empty() {
            let (items, parts) = stick_menu(&sticks, self.stick_note.get_cloned().as_deref());
            let want = self.want_eject.clone();
            let button = MenuButton::new("USB sticks", self.sticks_open.clone(), items, move |i| {
                if let Some(Some(p)) = parts.get(i) {
                    want.set(Some(p.clone()));
                }
            })
            .icon(phosphor::USB, 15.0, Some(t.text_secondary()))
            .attached();
            ctx.place(button);
        }
        // The controller menu (fresco-capabilities.md §4): a drop-down from
        // its button, each pad and who holds it; picking a held one takes it
        // back. Attached (atrium-visual-language.md §14.2): the button is
        // lit while the menu is open, which no app can draw in the bar
        // (fresco-popups.md §2). Accent while an app holds a pad.
        if !pads.is_empty() {
            let held = pads.iter().any(|p| p.pad.held_by != 0);
            let items = pads.iter().map(|p| {
                let line = if p.pad.held_by != 0 { format!("{} — Take back", pad_line(p)) } else { pad_line(p) };
                MenuItem::new(line).enabled(p.pad.held_by != 0)
            }).collect();
            let devices: Vec<(u32, bool)> = pads.iter().map(|p| (p.pad.device_id, p.pad.held_by != 0)).collect();
            let stale = self.pads_stale.clone();
            let colour = if held { t.accent_fg() } else { t.text_secondary() };
            let button = MenuButton::new("Controllers", self.pads_open.clone(), items, move |i| {
                let Some(&(device_id, true)) = devices.get(i) else { return };
                let sock = forum_ctl::default_socket_path();
                match forum_ctl::request(&sock, &Intent::TakeBackPad { device_id }) {
                    Ok(Reply::Ack) => {}
                    Ok(r) => eprintln!("forum-bar: take back pad {device_id}: {r:?}"),
                    Err(e) => eprintln!("forum-bar: take back pad {device_id}: {e}"),
                }
                stale.store(true, Ordering::Relaxed);
            })
            .icon(phosphor::GAME_CONTROLLER, 15.0, Some(colour))
            .attached();
            ctx.place(button);
        }
        // The network (atrium-net.md §7.1): how the machine is online; the
        // menu names the network, disconnects, and joins one remembered or
        // open. Dimmed while atrium-netconf is away.
        {
            let n = self.net.get_cloned();
            let (items, acts) = network::menu(&n);
            let want = self.want_net.clone();
            let colour = if n.status.is_some() { t.text_secondary() } else { t.text_disabled() };
            let button = MenuButton::new("Network", self.net_open.clone(), items, move |i| {
                if let Some(Some(a)) = acts.get(i) {
                    want.set(Some(a.clone()));
                }
            })
            .icon(network::glyph(n.status.as_ref()), 15.0, Some(colour))
            .attached();
            ctx.place(button);
        }
        // The VPN (vpn.md §7.4): a lock, green connected, amber connecting
        // (its traffic may be waiting), grey down; the menu connects and
        // disconnects. Not there while there is no tunnel.
        {
            let n = self.vpn.get_cloned();
            if n.shown() {
                let (items, acts) = vpn::menu(&n);
                let want = self.want_vpn.clone();
                let colour = match n.look() {
                    vpn::Look::Up => t.success_fg(),
                    vpn::Look::Connecting => t.warning_fg(),
                    vpn::Look::Down => t.text_secondary(),
                };
                let button = MenuButton::new("VPN", self.vpn_open.clone(), items, move |i| {
                    if let Some(Some(a)) = acts.get(i) {
                        want.set(Some(a.clone()));
                    }
                })
                .icon(phosphor::LOCK_SIMPLE, 15.0, Some(colour))
                .attached();
                ctx.place(button);
            }
        }
        // Bluetooth (bluetooth.md §13): the connected devices with their
        // battery levels, amber when one is low; the menu disconnects.
        // Not there while nothing is connected.
        {
            let n = self.bt.get_cloned();
            if n.shown() {
                let (items, acts) = bluetooth::menu(&n);
                let want = self.want_bt.clone();
                let colour = if n.low() { t.warning_fg() } else { t.text_secondary() };
                let button = MenuButton::new("Bluetooth", self.bt_open.clone(), items, move |i| {
                    if let Some(Some(a)) = acts.get(i) {
                        want.set(Some(a.clone()));
                    }
                })
                .icon(phosphor::BLUETOOTH, 15.0, Some(colour))
                .attached();
                ctx.place(button);
            }
        }
        // Running in the background (background-apps.md §3.2): each app
        // with Quit, and "Don't open at sign-in". Not there while nothing is.
        {
            let n = self.bg.get_cloned();
            if n.shown() {
                let (items, acts) = background::menu(&n);
                let want = self.want_bg.clone();
                let colour = if n.apps.iter().any(|a| a.paused) { t.warning_fg() } else { t.text_secondary() };
                let button = MenuButton::new("Running in the background", self.bg_open.clone(), items, move |i| {
                    if let Some(Some(a)) = acts.get(i) {
                        want.set(Some(a.clone()));
                    }
                })
                .icon(phosphor::STACK_SIMPLE, 15.0, Some(colour))
                .attached();
                ctx.place(button);
            }
        }
        // The system volume (lyra-v1.md §7): an attached drop-down from the
        // speaker, drawn by the bar (fresco-popups.md §2): mute, the master
        // level, and the output in use. Dimmed while choragusd is away.
        {
            let a = self.audio.get_cloned();
            let glyph = if !a.available || a.muted || a.master <= 0.0 {
                phosphor::SPEAKER_SIMPLE_X
            } else {
                phosphor::SPEAKER_SIMPLE_HIGH
            };
            let names: Vec<String> = a.outputs.iter().map(|(_, n)| n.clone()).collect();
            let rows = names.len() as f32;
            // A Fixed output (line out to an amplifier) keeps the mix at 100%:
            // the slider is off and says where the volume is.
            let fixed_now = a.fixed();
            // Em-based, so it grows with the text size (resolution-independence.md §7.2).
            let em = pergola::theme::size::em;
            let size = pergola::geom::Size::new(em(260.0), 2.0 * PANEL_PADDING + em(28.0 + 36.0 + 36.0) + if fixed_now { em(20.0) } else { 0.0 } + if rows > 0.0 { em(24.0 + rows * 28.0) } else { 0.0 });
            let (level, muted, output, fixed) = (self.vol_level.clone(), self.vol_muted.clone(), self.vol_output.clone(), self.vol_fixed.clone());
            let current = a.current;
            let want = self.want_audio.clone();
            let ids: Vec<u32> = a.outputs.iter().map(|(id, _)| *id).collect();
            let enabled = a.available;
            let panel = PanelButton::new("Volume", self.audio_open.clone(), size, move |ctx: &mut Ctx, inner: Rect| {
                let t = ctx.theme;
                let (w1, w2, w3, w4) = (want.clone(), want.clone(), want.clone(), want.clone());
                Toggle::new(muted.clone(), "Mute")
                    .at(inner.x(), inner.y())
                    .on_change(move |m| w1.set(Some(AudioAction::Mute(m))))
                    .render(ctx);
                Slider::new(level.clone(), 0.0, 1.0)
                    .at(inner.x(), inner.y() + em(36.0))
                    .width(inner.w())
                    .enabled(enabled && !fixed_now)
                    .on_change(move |v| w2.set(Some(AudioAction::Master(v as f32))))
                    .render(ctx);
                let mut y = inner.y() + em(36.0 + 36.0);
                if fixed_now {
                    Label::new("Fixed at 100%: use your amplifier").size(type_size::XS).color(t.text_tertiary()).at(inner.x(), y - em(8.0)).emit(ctx);
                    y += em(20.0);
                }
                Toggle::new(fixed.clone(), "Fixed volume (line out)")
                    .at(inner.x(), y)
                    .on_change(move |on| w4.set(Some(AudioAction::Fixed(current, on))))
                    .render(ctx);
                y += em(36.0);
                if !names.is_empty() {
                    Label::new("Output").size(type_size::XS).color(t.text_secondary()).at(inner.x(), y).emit(ctx);
                    let ids = ids.clone();
                    RadioGroup::new(output.clone(), names.clone())
                        .at(inner.x(), y + em(24.0))
                        .on_change(move |i| {
                            if let Some(&id) = ids.get(i) {
                                w3.set(Some(AudioAction::Output(id)));
                            }
                        })
                        .render(ctx);
                }
            })
            .icon(glyph, 15.0, Some(if enabled { t.text_secondary() } else { t.text_tertiary() }))
            .attached();
            ctx.place(panel);
        }
        if !gone(Shed::Idle) {
            let pwr = self.power.get_cloned();
            let (pwr_glyph, pwr_label) = power::battery_glyph_and_label(&pwr);
            let (pwr_items, pwr_acts) = power::power_menu_items(&pwr);
            let want_pwr = self.want_power.clone();
            let pwr_col = if pwr.thermal_critical
                || pwr.battery_percent.is_some_and(|pct| !pwr.battery_charging && pct <= 20)
            {
                t.warning_fg()
            } else {
                t.text_secondary()
            };
            let button = MenuButton::new("Power", self.power_open.clone(), pwr_items, move |i| {
                if let Some(Some(act)) = pwr_acts.get(i) {
                    want_pwr.set(Some(*act));
                }
            })
            .icon(pwr_glyph, 15.0, Some(pwr_col))
            .attached();
            if let Some(lbl) = pwr_label {
                let row = ctx.push(Node::hstack(Rect::ZERO_SIZED, 4.0));
                ctx.set_flex(row, FlexStyle { align: pergola::Align::Center, ..FlexStyle::default() });
                Label::new(lbl).size(type_size::XS).color(pwr_col).emit(ctx);
                ctx.place(button);
                ctx.pop();
            } else {
                ctx.place(button);
            }
            icon_glyph(ctx, phosphor::PULSE, None);
        }
        let now_dark = t.mode == Mode::Dark;
        if !gone(Shed::Actions) {
            let theme_glyph = if now_dark { phosphor::SUN } else { phosphor::MOON };
            let dark = self.want_dark.clone();
            icon_glyph(ctx, theme_glyph, Some(Box::new(move || dark.set(Some(!now_dark)))));
        }
        if !gone(Shed::Idle) {
            icon_glyph(ctx, phosphor::BELL, None);
        }
        // Lock the screen (lock-screen.md §2): ostiarius locks, frescod
        // hides the session, the lock screen comes up.
        if !gone(Shed::Actions) {
            let lock = self.want_lock.clone();
            icon_glyph(ctx, phosphor::LOCK_SIMPLE, Some(Box::new(move || lock.set(true))));
        } else {
            // No room (resolution-independence.md §6.3): the actions move
            // into an overflow menu at the end of the row.
            let (dark, lock, want_pwr) = (self.want_dark.clone(), self.want_lock.clone(), self.want_power.clone());
            let items = vec![
                MenuItem::new(if now_dark { "Light appearance" } else { "Dark appearance" }),
                MenuItem::new("Lock screen"),
                MenuItem::new("Sleep"),
            ];
            let button = MenuButton::new("More", self.more_open.clone(), items, move |i| match i {
                0 => dark.set(Some(!now_dark)),
                1 => lock.set(true),
                2 => want_pwr.set(Some(power::PowerMenuAction::Action(power::PowerAction::Suspend))),
                _ => {}
            })
            .icon(phosphor::DOTS_THREE, 15.0, Some(t.text_secondary()))
            .attached();
            ctx.place(button);
        }
        ctx.pop();

        // Clock block, right-aligned text.
        let clock = ctx.push(Node::vstack(Rect::ZERO_SIZED, 1.0));
        ctx.set_flex(clock, FlexStyle { align: pergola::Align::End, ..FlexStyle::default() });
        Label::new(self.time.get_cloned())
            .size(type_size::SM)
            .weight(Weight::Medium)
            .emit(ctx);
        if !gone(Shed::Date) {
            Label::new(self.date.get_cloned())
                .mono()
                .size(type_size::XXS)
                .color(t.text_secondary())
                .emit(ctx);
        }
        ctx.pop(); // clock block
        ctx.pop(); // right_zone
        ctx.pop(); // root

        // Bottom hairline.
        ctx.add(Node::Rect {
            rect: Rect::new(0.0, self.bottom() - 1.0, self.w.get(), 1.0),
            fill: t.border_default(),
            radius: 0.0,
        });
    }
}

/// Live chips from the WM core; the handoff's sample session standalone.
fn poll_status() -> (Vec<ChipData>, (String, String)) {
    let sock = forum_ctl::default_socket_path();
    if let Ok(Reply::Surfaces { surfaces, focus }) = forum_ctl::request(&sock, &Intent::ListSurfaces)
    {
        let chips = surfaces
            .iter()
            .filter(|s| matches!(s.role, WmRole::Document | WmRole::Panel))
            .map(|s| {
                let (glyph, _) = app_identity(&s.owner_app, Semantic::LIGHT);
                ChipData {
                    surface_id: s.surface_id,
                    owner: s.owner_app.clone(),
                    glyph,
                    state: if s.surface_id == focus {
                        StateKind::Deadline
                    } else {
                        StateKind::BestEffort
                    },
                    focused: s.surface_id == focus,
                }
            })
            .collect();
        return (chips, (String::new(), String::new()));
    }
    // Standalone: the handoff's reference session.
    let sample = [("atrium-edit", true), ("stoa", false), ("atrium-files", false)];
    let chips = sample
        .iter()
        .enumerate()
        .map(|(i, (app, focused))| {
            let (glyph, _) = app_identity(app, Semantic::LIGHT);
            ChipData {
                surface_id: i as u32,
                owner: (*app).into(),
                glyph,
                state: if *focused { StateKind::Deadline } else { StateKind::BestEffort },
                focused: *focused,
            }
        })
        .collect();
    (chips, ("atelier".into(), "a3f8".into()))
}

/// The gamepads from the WM core; none when it isn't reachable.
fn poll_pads() -> Vec<PadInfo> {
    match forum_ctl::request(forum_ctl::default_socket_path(), &Intent::ListPads) {
        Ok(Reply::Pads { pads }) => pads,
        _ => Vec::new(),
    }
}

/// hh:mm + "Fri 7 Aug" from the epoch (civil-from-days, UTC — the VM
/// runs UTC).
fn clock_now() -> (String, String) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let time = format!("{:02}:{:02}", rem / 3600, (rem / 60) % 60);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let weekday = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][(days.rem_euclid(7)) as usize];
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
        [(m - 1) as usize];
    let _ = y;
    (time, format!("{weekday} {d} {month}"))
}

fn next_minute_delay_at(secs: u64, subsec_millis: u32) -> Duration {
    let rem_secs = 60 - (secs % 60);
    let ms = rem_secs
        .saturating_mul(1000)
        .saturating_sub(u64::from(subsec_millis))
        .saturating_add(50);
    Duration::from_millis(ms.max(50))
}

fn next_minute_delay() -> Duration {
    let dur = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    next_minute_delay_at(dur.as_secs(), dur.subsec_millis())
}

/// How often the bar refreshes passive forum-wm / pad / app-menu status while idle.
const STATUS_POLL: Duration = Duration::from_secs(5);

/// choragusd's media-control socket, in the bar's jail (`media-control` grant).
const MEDIA_SOCKET: &str = "/atrium/sockets/media-control/media-control.sock";

/// Follow choragusd's now-playing on a thread of its own (it pushes every
/// change), reconnecting when it restarts; `None` while nothing plays or
/// choragusd is away.
fn follow_now_playing(waker: Option<pergola::window::Waker>) -> std::sync::mpsc::Receiver<Option<NowPlaying>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let send = move |msg: Option<NowPlaying>| -> bool {
        let ok = tx.send(msg).is_ok();
        if ok {
            if let Some(w) = &waker {
                w.wake();
            }
        }
        ok
    };
    let mut backoff = atrium_listen::Backoff::new(Duration::from_secs(5));
    std::thread::spawn(move || loop {
        let began = std::time::Instant::now();
        if let Ok(mut m) = lyra_protocol::client::Media::connect(MEDIA_SOCKET, false) {
            if m.send(&ToMedia::NowPlaying).is_ok() {
                while let Ok(ev) = m.recv() {
                    if let FromMedia::NowPlaying(np) = ev {
                        if !send(np) {
                            return;
                        }
                    }
                }
            }
            if !send(None) {
                return;
            }
        }
        // Back as soon as choragusd is (fast-boot.md §7), paced.
        backoff.after(MEDIA_SOCKET, began.elapsed());
    });
    rx
}

/// choragusd's volume-control socket, in the bar's jail (`audio-control`).
const AUDIO_CONTROL_SOCKET: &str = "/atrium/sockets/audio-control/audio-control.sock";

/// The system volume as the bar shows it (lyra-v1.md §7).
#[derive(Clone, PartialEq, Debug, Default)]
struct AudioShown {
    /// choragusd answers (the user's session is the active one).
    available: bool,
    master: f32,
    muted: bool,
    /// The outputs (id, name) and the one in use.
    outputs: Vec<(u32, String)>,
    current: u32,
    /// Where the current output's volume is applied (lyra-hires.md §5).
    volume_mode: Option<VolumeMode>,
}

impl AudioShown {
    /// The current output's volume is fixed at 100% (line out to an amplifier).
    fn fixed(&self) -> bool {
        self.volume_mode == Some(VolumeMode::Fixed)
    }
}

impl AudioShown {
    /// Take in an answer or change event from choragusd.
    fn apply(&mut self, m: FromControl) {
        match m {
            FromControl::Apps { master, master_muted, .. } => {
                self.available = true;
                self.master = master.clamp(0.0, 1.0);
                self.muted = master_muted;
            }
            FromControl::Outputs { current, outputs } => {
                self.volume_mode = outputs.iter().find(|o| o.id == current).map(|o| o.volume);
                self.outputs = outputs.into_iter().map(|o| (o.id, o.name)).collect();
                self.current = current;
            }
            FromControl::Welcome | FromControl::Denied { .. } => {}
        }
    }
}

/// What the volume drop-down asks choragusd for.
#[derive(Clone, Copy, PartialEq, Debug)]
enum AudioAction {
    Master(f32),
    Mute(bool),
    Output(u32),
    /// The output's volume fixed at 100% (`true`), or automatic again.
    Fixed(u32, bool),
}

impl AudioAction {
    fn wire(self) -> ToControl {
        match self {
            AudioAction::Master(v) => ToControl::SetMaster { volume: v.clamp(0.0, 1.0) },
            AudioAction::Mute(m) => ToControl::SetMasterMute { muted: m },
            AudioAction::Output(o) => ToControl::SetOutput { output: o },
            AudioAction::Fixed(o, on) => ToControl::SetVolumeMode { output: o, mode: on.then_some(VolumeMode::Fixed) },
        }
    }
}

/// Follow choragusd's volume state on a thread of its own, reconnecting
/// when it restarts (`None`: it went away). The connection's other handle
/// goes into `send` for the bar's own requests, whose answers come back here.
fn follow_audio(
    send: Arc<std::sync::Mutex<Option<lyra_protocol::client::Control>>>,
    waker: Option<pergola::window::Waker>,
) -> std::sync::mpsc::Receiver<Option<FromControl>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let wake_send = move |msg: Option<FromControl>| -> bool {
        let ok = tx.send(msg).is_ok();
        if ok {
            if let Some(w) = &waker {
                w.wake();
            }
        }
        ok
    };
    let mut backoff = atrium_listen::Backoff::new(Duration::from_secs(5));
    std::thread::spawn(move || loop {
        let began = std::time::Instant::now();
        if let Ok(mut c) = lyra_protocol::client::Control::connect(AUDIO_CONTROL_SOCKET) {
            *send.lock().unwrap() = c.try_clone().ok();
            if c.send(&ToControl::List).is_ok() && c.send(&ToControl::ListOutputs).is_ok() {
                while let Ok(m) = c.recv() {
                    if !wake_send(Some(m)) {
                        return;
                    }
                }
            }
            *send.lock().unwrap() = None;
            if !wake_send(None) {
                return;
            }
        }
        backoff.after(AUDIO_CONTROL_SOCKET, began.elapsed());
    });
    rx
}

/// dispensatord's media socket, in the bar's jail (`removable-media` capability).
const STICKS_SOCKET: &str = "/atrium/sockets/removable-media/removable-media.sock";

/// What the sticks thread tells the main loop.
#[derive(Debug)]
enum StickMsg {
    /// (Re)subscribed: the list starts empty, `Added` events follow.
    Reset,
    Event(atrium_media::Event),
    /// An eject's answer.
    Ejected(Result<String, (u8, String)>),
}

/// Follow dispensatord's sticks on a thread of its own. The stream ends
/// when the session changes (or dispensatord restarts): subscribe again,
/// starting from an empty list; refused (not this session), try later.
fn follow_sticks(waker: Option<pergola::window::Waker>) -> (std::sync::mpsc::Receiver<StickMsg>, std::sync::mpsc::Sender<StickMsg>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let t = tx.clone();
    let send = move |msg: StickMsg| -> bool {
        let ok = t.send(msg).is_ok();
        if ok {
            if let Some(w) = &waker {
                w.wake();
            }
        }
        ok
    };
    let mut backoff = atrium_listen::Backoff::new(Duration::from_secs(2));
    std::thread::spawn(move || loop {
        let began = std::time::Instant::now();
        if let Ok(mut ev) = atrium_media::client::Events::open(std::path::Path::new(STICKS_SOCKET)) {
            if !send(StickMsg::Reset) {
                return;
            }
            while let Ok(e) = ev.next() {
                if !send(StickMsg::Event(e)) {
                    return;
                }
            }
            if !send(StickMsg::Reset) {
                return;
            }
        }
        backoff.after(STICKS_SOCKET, began.elapsed());
    });
    (rx, tx)
}

/// Apply one event to the list the bar shows.
fn apply_stick(list: &mut Vec<atrium_media::Volume>, e: atrium_media::Event) {
    match e {
        atrium_media::Event::Added(v) => {
            list.retain(|o| o.part != v.part);
            list.push(v);
            list.sort_by(|a, b| a.part.cmp(&b.part));
        }
        atrium_media::Event::Removed { part, .. } => list.retain(|o| o.part != part),
    }
}

/// "80 MB", "1.9 GB" (decimal, as sticks are sold).
fn human_size(b: u64) -> String {
    let (v, unit) = match b {
        b if b >= 1_000_000_000_000 => (b as f64 / 1e12, "TB"),
        b if b >= 1_000_000_000 => (b as f64 / 1e9, "GB"),
        b if b >= 1_000_000 => (b as f64 / 1e6, "MB"),
        b => (b as f64 / 1e3, "KB"),
    };
    if v < 10.0 { format!("{v:.1} {unit}") } else { format!("{v:.0} {unit}") }
}

/// The sticks menu: the last refusal (if any), then per stick its name
/// and space (not pickable) and "Eject". Also the part each item ejects.
fn stick_menu(sticks: &[atrium_media::Volume], note: Option<&str>) -> (Vec<MenuItem>, Vec<Option<String>>) {
    let mut items = Vec::new();
    let mut parts = Vec::new();
    if let Some(n) = note {
        items.push(MenuItem::new(n.to_string()).enabled(false));
        parts.push(None);
    }
    for (i, v) in sticks.iter().enumerate() {
        // A sealed stick (tessera-encryption.md §7.2): whose, or Locked.
        // Unlocking and erasing are Scrinium's: they need Arca's field and
        // a sheet that says what will be erased.
        let whose = {
            let mut c = v.persona.chars();
            c.next().map(|f| format!("{}{}, ", f.to_uppercase(), c.as_str())).unwrap_or_default()
        };
        // A sealed stick's name from format, else its device.
        let name = if v.label.trim().is_empty() || v.part.starts_with("share-") { v.part.as_str() } else { v.label.trim() };
        let text = if v.backup && !v.locked {
            // Its versions are shown in Settings, Backup; here only Eject.
            // An older copy is only read, to restore from.
            let older = if v.older { ", older copy, read-only for restore" } else { "" };
            format!("{name} · {whose}backup disk, {} free{older}", human_size(v.free_bytes))
        } else if v.locked {
            let what = if v.older { "older copy, Locked" } else { "Locked: encrypted stick from another machine or persona" };
            format!("{name} · {what}")
        } else {
            let ro = if v.older { ", older copy, read-only" } else if v.read_only { ", read-only" } else { "" };
            format!("{name} · {whose}{}, {} free{ro}", human_size(v.size_bytes), human_size(v.free_bytes))
        };
        let head = MenuItem::new(text).enabled(false);
        items.push(if i > 0 || note.is_some() { head.separated() } else { head });
        parts.push(None);
        if v.locked {
            let how = if v.older { "Open it read-only in Scrinium" } else if v.recovery { "Enter its recovery code in Scrinium" } else { "Erase it in Scrinium to use it" };
            items.push(MenuItem::new(how.to_string()).enabled(false));
            parts.push(None);
        }
        items.push(MenuItem::new(format!("Eject {name}")));
        parts.push(Some(v.part.clone()));
    }
    (items, parts)
}

/// Ask ostiarius to lock the screen, over the socket `session-lock` mounts
/// (docs/spec/lock-screen.md §2). It answers once the lock screen is up.
fn lock_screen() {
    use std::io::{BufRead, BufReader, Write};
    let path = std::env::var("FORUM_BAR_LOCK_SOCK").unwrap_or_else(|_| "/atrium/sockets/ostiarius-lock/lock.sock".into());
    let r = std::os::unix::net::UnixStream::connect(&path).and_then(|s| {
        (&s).write_all(b"{\"op\":\"lock\"}\n")?;
        let mut line = String::new();
        BufReader::new(&s).read_line(&mut line)?;
        Ok(line)
    });
    match r {
        Ok(l) if l.contains("\"ok\"") => {}
        Ok(l) => eprintln!("forum-bar: lock refused: {}", l.trim()),
        Err(e) => eprintln!("forum-bar: lock: {path}: {e}"),
    }
}

fn main() -> std::io::Result<()> {
    // The system appearance decides (the Window follows it); `dark` only
    // seeds the first frame when frescod has none to give.
    let mode = match std::env::args().nth(1).as_deref() {
        Some("dark") => Semantic::DARK,
        _ => Semantic::LIGHT,
    };

    let hints = WindowHints { role: Some(WmRole::Chrome), ..Default::default() };
    let mut desc = WindowDesc::new("forum-bar", SizeSpec::FullScreen);
    desc.hints = hints;
    let mut window = Window::open(&desc)?;
    let waker = window.waker().ok();
    // Chrome claims the top strip only.
    let w = Rc::new(std::cell::Cell::new(window.width));
    let h = Rc::new(std::cell::Cell::new(window.height));

    let dirty = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (chips0, ws0) = poll_status();
    let (time0, date0) = clock_now();
    let chips = Mutable::with_dirty(chips0, dirty.clone());
    let space = Mutable::with_dirty(ws0, dirty.clone());
    let time = Mutable::with_dirty(time0, dirty.clone());
    let date = Mutable::with_dirty(date0, dirty.clone());
    let want_dark = Mutable::with_dirty(None, dirty.clone());
    let now = Mutable::with_dirty(None, dirty.clone());
    let want_media = Mutable::with_dirty(None, dirty.clone());
    let pads = Mutable::with_dirty(poll_pads(), dirty.clone());
    let pads_open = Mutable::with_dirty(MenuState::default(), dirty.clone());
    let pads_stale = Arc::new(AtomicBool::new(false));
    let playing = follow_now_playing(waker.clone());
    let audio = Mutable::with_dirty(AudioShown::default(), dirty.clone());
    let want_audio = Mutable::with_dirty(None, dirty.clone());
    let audio_send = Arc::new(std::sync::Mutex::new(None));
    let audio_events = follow_audio(audio_send.clone(), waker.clone());
    let audio_open = Mutable::with_dirty(MenuState::default(), dirty.clone());
    let vol_level = Mutable::with_dirty(0.0f64, dirty.clone());
    let vol_muted = Mutable::with_dirty(false, dirty.clone());
    let vol_output = Mutable::with_dirty(0usize, dirty.clone());
    let vol_fixed = Mutable::with_dirty(false, dirty.clone());
    let mut control: Option<lyra_protocol::client::Media> = None;
    let status = Mutable::with_dirty(
        merge_status(&[], poll_status_items(), Some(&dirty)).unwrap_or_default(),
        dirty.clone(),
    );
    let status_stale = Arc::new(AtomicBool::new(false));
    let want_drawn = Mutable::with_dirty(None, dirty.clone());
    let sticks = Mutable::with_dirty(Vec::new(), dirty.clone());
    let sticks_open = Mutable::with_dirty(MenuState::default(), dirty.clone());
    let stick_note = Mutable::with_dirty(None, dirty.clone());
    let want_eject = Mutable::with_dirty(None, dirty.clone());
    let want_lock = Mutable::with_dirty(false, dirty.clone());
    let (stick_events, stick_tx) = follow_sticks(waker.clone());
    let net = Mutable::with_dirty(network::NetShown::default(), dirty.clone());
    let net_open = Mutable::with_dirty(MenuState::default(), dirty.clone());
    let want_net = Mutable::with_dirty(None, dirty.clone());
    let (net_events, net_tx) = network::follow_with_waker(waker.clone());
    let mut net_was_open = false;
    let vpn_shown = Mutable::with_dirty(vpn::VpnShown::default(), dirty.clone());
    let vpn_open = Mutable::with_dirty(MenuState::default(), dirty.clone());
    let want_vpn = Mutable::with_dirty(None, dirty.clone());
    let (vpn_events, vpn_tx) = vpn::follow_with_waker(waker.clone());
    let mut vpn_was_open = false;
    let bt_shown = Mutable::with_dirty(bluetooth::BtShown::default(), dirty.clone());
    let bt_open = Mutable::with_dirty(MenuState::default(), dirty.clone());
    let want_bt = Mutable::with_dirty(None, dirty.clone());
    let (bt_events, bt_tx) = bluetooth::follow_with_waker(waker.clone());
    let mut bt_was_open = false;
    let bg_shown = Mutable::with_dirty(background::BgShown::default(), dirty.clone());
    let bg_open = Mutable::with_dirty(MenuState::default(), dirty.clone());
    let want_bg = Mutable::with_dirty(None, dirty.clone());
    let (bg_events, bg_tx) = background::follow_with_waker(waker.clone());
    let mut bg_was_open = false;
    let app_menu = Mutable::with_dirty(None, dirty.clone());
    let app_menu_stale = Arc::new(AtomicBool::new(true));
    let (init_gm, init_power) = game_mode::query_status_and_power_fail_open();
    let gm_state = Mutable::with_dirty(init_gm, dirty.clone());
    let want_game_mode = Mutable::with_dirty(false, dirty.clone());
    let power_state = Mutable::with_dirty(init_power, dirty.clone());
    let power_open = Mutable::with_dirty(MenuState::default(), dirty.clone());
    let want_power = Mutable::with_dirty(None, dirty.clone());
    let gm_events = game_mode::follow_status_and_power_with_waker(waker);
    // The grants handed to apps for their own panels: token, app.
    let mut drawn: Vec<([u8; 16], String)> = Vec::new();
    let dirty_flag = dirty.clone();

    let view = BarView {
        now: now.clone(),
        want_media: want_media.clone(),
        w: w.clone(),
        h: h.clone(),
        chips: chips.clone(),
        space: space.clone(),
        time: time.clone(),
        date: date.clone(),
        want_dark: want_dark.clone(),
        pads: pads.clone(),
        pads_open: pads_open.clone(),
        pads_stale: pads_stale.clone(),
        audio: audio.clone(),
        want_audio: want_audio.clone(),
        audio_open: audio_open.clone(),
        vol_level: vol_level.clone(),
        vol_muted: vol_muted.clone(),
        vol_output: vol_output.clone(),
        vol_fixed: vol_fixed.clone(),
        status: status.clone(),
        status_stale: status_stale.clone(),
        want_drawn: want_drawn.clone(),
        sticks: sticks.clone(),
        sticks_open: sticks_open.clone(),
        stick_note: stick_note.clone(),
        want_eject: want_eject.clone(),
        want_lock: want_lock.clone(),
        net: net.clone(),
        net_open: net_open.clone(),
        want_net: want_net.clone(),
        vpn: vpn_shown.clone(),
        vpn_open: vpn_open.clone(),
        want_vpn: want_vpn.clone(),
        bt: bt_shown.clone(),
        bt_open: bt_open.clone(),
        want_bt: want_bt.clone(),
        bg: bg_shown.clone(),
        bg_open: bg_open.clone(),
        want_bg: want_bg.clone(),
        more_open: Mutable::new(MenuState::default()),
        app_menu: app_menu.clone(),
        app_menu_stale: app_menu_stale.clone(),
        game_mode: gm_state.clone(),
        want_game_mode: want_game_mode.clone(),
        power: power_state.clone(),
        power_open: power_open.clone(),
        want_power: want_power.clone(),
    };
    let mut app = App::new_with_flag(view, dirty).with_theme(mode);

    // Session chrome: stays up. Step until the next minute boundary or
    // passive STATUS_POLL deadline; Waker wakes immediately on background updates.
    let mut bar_sent = 0.0f32;
    let mut last_status_poll = std::time::Instant::now();
    loop {
        let status_left = STATUS_POLL
            .saturating_sub(last_status_poll.elapsed())
            .max(Duration::from_millis(50));
        let wait = next_minute_delay().min(status_left);
        let stepped = window.step(&mut app, Some(wait))?;
        // A new width in points (the monitor's scale changed live, or its
        // mode): lay the bar out across it now, not one frame late. Without
        // this the bar kept its first width, and at 1.5 on a 1920 px screen
        // its right half (status icons, clock) fell outside the window.
        if window.width != w.get() || window.height != h.get() {
            w.set(window.width);
            h.set(window.height);
            app.invalidate();
            window.paint(&mut app)?;
        }
        // The bar's height is em-based: tell forum-wm when the text size
        // changes it, and once at start (resolution-independence.md §7.2).
        let bh = shell::bar_h();
        if bh != bar_sent {
            bar_sent = bh;
            if let Err(e) = forum_ctl::request(forum_ctl::default_socket_path(), &forum_ctl::Intent::ReserveTop { pt: bh as u32 }) {
                eprintln!("forum-bar: could not tell forum-wm the bar's height: {e}");
            }
            app.invalidate();
        }
        let mut refresh_status_now = last_status_poll.elapsed() >= STATUS_POLL;
        match stepped {
            StepResult::Closed => return Ok(()),
            // An app's own panel opened or went (frescod's word): its icon
            // is lit while it is open.
            StepResult::Event(fresco_client::Event::PopupHosted { token, open, .. }) => {
                if let Some(i) = drawn.iter().position(|(t, _)| *t == token) {
                    if let Some(s) = status.get_cloned().iter().find(|s| s.item.app_id == drawn[i].1) {
                        s.open.set(if open { MenuState::opened(None) } else { MenuState::default() });
                    }
                    if !open {
                        drawn.remove(i);
                    }
                }
                refresh_status_now = true;
            }
            StepResult::Event(fresco_client::Event::FocusChanged { .. }) => {
                refresh_status_now = true;
            }
            StepResult::Event(_) => {}
            StepResult::Timeout => {
                let (t_now, d_now) = clock_now();
                if t_now != time.get_cloned() {
                    time.set(t_now);
                }
                if d_now != date.get_cloned() {
                    date.set(d_now);
                }
            }
        }
        if refresh_status_now {
            last_status_poll = std::time::Instant::now();
            let (c_now, w_now) = poll_status();
            if c_now != chips.get_cloned() {
                chips.set(c_now);
            }
            if w_now != space.get_cloned() {
                space.set(w_now);
            }
            pads_stale.store(true, Ordering::Relaxed);
            status_stale.store(true, Ordering::Relaxed);
            app_menu_stale.store(true, Ordering::Relaxed);
        }
        // Focused app's bar menus: refreshed on 1s poll or pick.
        if app_menu_stale.swap(false, Ordering::Relaxed) {
            let old = app_menu.get_cloned();
            if let Some(next) = merge_app_menu(old.as_ref(), poll_app_menu(), Some(&dirty_flag)) {
                app_menu.set(next);
            }
        }
        // Apps' status items: every second, and at once after a pick (the
        // app answers with its next `Set`). A menu whose app went closes.
        if status_stale.swap(false, Ordering::Relaxed) {
            let old = status.get_cloned();
            if let Some(new) = merge_status(&old, poll_status_items(), Some(&dirty_flag)) {
                for o in &old {
                    if o.open.get().open && !new.iter().any(|n| n.item.app_id == o.item.app_id) {
                        o.open.set(MenuState::default());
                    }
                }
                status.set(new);
            }
        }
        // The pads: every second, and at once after a "Take back".
        if pads_stale.swap(false, Ordering::Relaxed) {
            let p_now = poll_pads();
            if p_now.is_empty() && pads_open.get().open {
                pads_open.set(MenuState::default());
            }
            if p_now != pads.get_cloned() {
                pads.set(p_now);
            }
        }
        // What is playing changed (choragusd pushes it).
        while let Ok(np) = playing.try_recv() {
            let shown = np.as_ref().and_then(now_shown);
            if shown != now.get_cloned() {
                now.set(shown);
            }
        }
        // The system volume (choragusd pushes changes).
        while let Ok(m) = audio_events.try_recv() {
            let mut a = audio.get_cloned();
            match m {
                Some(m) => a.apply(m),
                None => a = AudioShown::default(),
            }
            if a != audio.get_cloned() {
                // The controls follow choragusd (a drag's own changes come
                // back as the same values).
                if (vol_level.get() - a.master as f64).abs() > 1e-3 {
                    vol_level.set(a.master as f64);
                }
                if vol_muted.get() != a.muted {
                    vol_muted.set(a.muted);
                }
                if vol_fixed.get() != a.fixed() {
                    vol_fixed.set(a.fixed());
                }
                let i = a.outputs.iter().position(|(id, _)| *id == a.current).unwrap_or(0);
                if vol_output.get() != i {
                    vol_output.set(i);
                }
                if !a.available && audio_open.get().open {
                    audio_open.set(MenuState::default());
                }
                audio.set(a);
            }
        }
        // A press on the icon of an app that draws its own panel: a grant
        // from frescod (it checks the bar was just pressed), its token to
        // the app through forum-wm; the app claims the pop-up with it.
        if let Some(ask) = want_drawn.get_cloned() {
            want_drawn.set(None);
            // Points, as the bar lays out (resolution-independence.md §3).
            let anchor = [ask.rect.x(), 0.0, ask.rect.w(), shell::bar_h()];
            let (w, h) = (u32::from(ask.width), u32::from(ask.height));
            let id = window.id();
            match window.connection().popup_grant(id, anchor, fresco_protocol::popup_side::BELOW, fresco_protocol::popup_align::END, w, h) {
                Ok(token) => {
                    drawn.retain(|(_, a)| *a != ask.app_id);
                    let r = forum_ctl::request(forum_ctl::default_socket_path(), &Intent::StatusOpenPanel { app_id: ask.app_id.clone(), token });
                    if matches!(r, Ok(Reply::Ack)) {
                        drawn.push((token, ask.app_id));
                    } else {
                        eprintln!("forum-bar: open {}'s panel: {r:?}", ask.app_id);
                    }
                }
                Err(e) => eprintln!("forum-bar: grant for {}'s panel: {e}", ask.app_id),
            }
        }
        // USB sticks: dispensatord's events and eject answers.
        while let Ok(m) = stick_events.try_recv() {
            let mut l = sticks.get_cloned();
            match m {
                StickMsg::Reset => l.clear(),
                StickMsg::Event(e) => apply_stick(&mut l, e),
                StickMsg::Ejected(Ok(_)) => stick_note.set(None),
                StickMsg::Ejected(Err((_, msg))) => stick_note.set(Some(msg)),
            }
            if l.is_empty() {
                if sticks_open.get().open {
                    sticks_open.set(MenuState::default());
                }
                if stick_note.get_cloned().is_some() {
                    stick_note.set(None);
                }
            }
            if l != sticks.get_cloned() {
                sticks.set(l);
            }
        }
        // The network: status events, scans when the menu opens, picks.
        {
            let mut n = net.get_cloned();
            while let Ok(m) = net_events.try_recv() {
                match m {
                    network::NetMsg::Status(s) => n.status = s,
                    network::NetMsg::Nearby(r) => {
                        n.scanning = false;
                        n.nearby = r.unwrap_or_default();
                    }
                    network::NetMsg::Done(r) => n.note = r.err().map(|e| if e.starts_with("Sign-in page") { e } else { format!("Could not join: {e}") }),
                }
            }
            let open = net_open.get().open;
            if open && !net_was_open {
                n.scanning = true;
                n.note = None;
                network::scan(net_tx.clone());
            }
            net_was_open = open;
            if let Some(a) = want_net.get_cloned() {
                want_net.set(None);
                network::act(net_tx.clone(), a);
            }
            if n != net.get_cloned() {
                net.set(n);
            }
        }
        // The VPN item: tunnel lists, and picks from its menu.
        {
            let mut n = vpn_shown.get_cloned();
            while let Ok(m) = vpn_events.try_recv() {
                match m {
                    vpn::VpnMsg::Tunnels(v) => n.tunnels = v,
                    vpn::VpnMsg::Done(r) => n.note = r.err(),
                }
            }
            let open = vpn_open.get().open;
            if open && !vpn_was_open {
                n.note = None;
            }
            vpn_was_open = open;
            if let Some(a) = want_vpn.get_cloned() {
                want_vpn.set(None);
                vpn::act(vpn_tx.clone(), a);
            }
            if n != vpn_shown.get_cloned() {
                vpn_shown.set(n);
            }
        }
        // The Bluetooth item: devices, battery levels, picks from its menu.
        {
            let mut n = bt_shown.get_cloned();
            while let Ok(m) = bt_events.try_recv() {
                match m {
                    bluetooth::BtMsg::Devices(v) => n.devices = v,
                    bluetooth::BtMsg::Battery { address, percent } => n.battery(address, percent),
                    bluetooth::BtMsg::Done(r) => n.note = r.err(),
                }
            }
            let open = bt_open.get().open;
            if open && !bt_was_open {
                n.note = None;
            }
            bt_was_open = open;
            if let Some(a) = want_bt.get_cloned() {
                want_bt.set(None);
                bluetooth::act(bt_tx.clone(), a);
            }
            if n != bt_shown.get_cloned() {
                bt_shown.set(n);
            }
        }
        // Running in the background: the list, and picks from its menu.
        {
            let mut n = bg_shown.get_cloned();
            while let Ok(m) = bg_events.try_recv() {
                match m {
                    background::BgMsg::Apps(v) => n.apps = v,
                    background::BgMsg::Done(r) => n.note = r.err(),
                }
            }
            let open = bg_open.get().open;
            if open && !bg_was_open {
                n.note = None;
            }
            bg_was_open = open;
            if let Some(a) = want_bg.get_cloned() {
                want_bg.set(None);
                background::act(bg_tx.clone(), a);
            }
            if n != bg_shown.get_cloned() {
                bg_shown.set(n);
            }
        }
        // The Lock button: ostiarius's lock-only socket, on a thread.
        if want_lock.get() {
            want_lock.set(false);
            std::thread::spawn(lock_screen);
        }
        // An Eject pick: on a thread, as an unmount can take a while.
        if let Some(part) = want_eject.get_cloned() {
            want_eject.set(None);
            let tx = stick_tx.clone();
            std::thread::spawn(move || {
                let r = atrium_media::client::eject(std::path::Path::new(STICKS_SOCKET), &part);
                let _ = tx.send(StickMsg::Ejected(r));
            });
        }
        // The volume drop-down: a slider drag, mute, an output.
        if let Some(a) = want_audio.get() {
            want_audio.set(None);
            let sent = audio_send.lock().unwrap().as_mut().map(|c| c.send(&a.wire()));
            if !matches!(sent, Some(Ok(()))) {
                eprintln!("forum-bar: choragusd audio-control is not reachable");
            }
        }
        // The play/pause click.
        if let Some(a) = want_media.get() {
            want_media.set(None);
            if control.is_none() {
                control = lyra_protocol::client::Media::connect(MEDIA_SOCKET, false).ok();
            }
            if control.as_mut().map(|c| c.control(a)).map_or(true, |r| r.is_err()) {
                eprintln!("forum-bar: choragusd media-control is not reachable");
                control = None;
            }
        }
        // Game Mode and Power status snapshots (moderamend-status.sock, fail-open).
        while let Ok((st, pwr)) = gm_events.try_recv() {
            if st != gm_state.get_cloned() {
                gm_state.set(st);
            }
            if pwr != power_state.get_cloned() {
                power_state.set(pwr);
            }
        }
        // The Game Mode chip click: ask forum-wm to toggle Game Mode.
        if want_game_mode.get() {
            want_game_mode.set(false);
            if let Err(e) = game_mode::toggle_via_sock(&forum_ctl::default_socket_path()) {
                eprintln!("forum-bar: toggle game mode: {e}");
            }
        }
        // Power dropdown pick: update posture or dispatch power action via moderamend.
        if let Some(act) = want_power.get_cloned() {
            want_power.set(None);
            let res = match act {
                power::PowerMenuAction::SetPosture(p) => power::send_power_posture(p),
                power::PowerMenuAction::Action(a) => power::send_power_action(a),
            };
            if let Err(e) = res {
                eprintln!("forum-bar: power request failed: {e}");
            }
        }
        // The moon/sun click: ask the WM to switch the whole system. The
        // change comes back as an appearance event, which repaints the bar.
        if let Some(dark) = want_dark.get() {
            want_dark.set(None);
            match forum_ctl::request(forum_ctl::default_socket_path(), &forum_ctl::Intent::SetAppearance { dark }) {
                Ok(forum_ctl::Reply::Ack) => {}
                Ok(r) => eprintln!("forum-bar: appearance refused: {r:?}"),
                Err(e) => eprintln!("forum-bar: appearance: {e}"),
            }
        }
        // Poll-driven updates (app menu, status items, clock, pads) mutate
        // state after `step()` returns; paint right away instead of waiting
        // another full 1s timeout before presenting them.
        if dirty_flag.load(Ordering::Relaxed) {
            window.paint(&mut app)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pergola::view::render;

    fn sample_view() -> BarView {
        let (chips, ws) = poll_status();
        let (time, date) = clock_now();
        BarView {
            w: Rc::new(std::cell::Cell::new(1280.0)),
            h: Rc::new(std::cell::Cell::new(0.0)),
            chips: Mutable::new(chips),
            space: Mutable::new(ws),
            time: Mutable::new(time),
            date: Mutable::new(date),
            want_dark: Mutable::new(None),
            now: Mutable::new(None),
            want_media: Mutable::new(None),
            pads: Mutable::new(Vec::new()),
            pads_open: Mutable::new(MenuState::default()),
            pads_stale: Arc::new(AtomicBool::new(false)),
            audio: Mutable::new(AudioShown::default()),
            want_audio: Mutable::new(None),
            audio_open: Mutable::new(MenuState::default()),
            vol_level: Mutable::new(0.0),
            vol_muted: Mutable::new(false),
            vol_output: Mutable::new(0),
            vol_fixed: Mutable::new(false),
            status: Mutable::new(Vec::new()),
            status_stale: Arc::new(AtomicBool::new(false)),
            want_drawn: Mutable::new(None),
            sticks: Mutable::new(Vec::new()),
            sticks_open: Mutable::new(MenuState::default()),
            stick_note: Mutable::new(None),
            want_eject: Mutable::new(None),
            want_lock: Mutable::new(false),
            net: Mutable::new(network::NetShown::default()),
            net_open: Mutable::new(MenuState::default()),
            want_net: Mutable::new(None),
            vpn: Mutable::new(vpn::VpnShown::default()),
            vpn_open: Mutable::new(MenuState::default()),
            want_vpn: Mutable::new(None),
            bt: Mutable::new(bluetooth::BtShown::default()),
            bt_open: Mutable::new(MenuState::default()),
            want_bt: Mutable::new(None),
            bg: Mutable::new(background::BgShown::default()),
            bg_open: Mutable::new(MenuState::default()),
            want_bg: Mutable::new(None),
            more_open: Mutable::new(MenuState::default()),
            app_menu: Mutable::new(None),
            app_menu_stale: Arc::new(AtomicBool::new(false)),
            game_mode: Mutable::new(game_mode::GameModeShown::default()),
            want_game_mode: Mutable::new(false),
            power: Mutable::new(power::PowerShown::default()),
            power_open: Mutable::new(MenuState::default()),
            want_power: Mutable::new(None),
        }
    }

    fn stick(p: &str) -> atrium_media::Volume {
        atrium_media::Volume { part: p.into(), label: String::new(), mountpoint: format!("/media/{p}"), size_bytes: 80_000_000, free_bytes: 1_900_000_000 / 100, read_only: false, persona: String::new(), locked: false, recovery: false, older: false, backup: false, uuid: String::new() }
    }

    #[test]
    fn sealed_sticks_say_whose_and_locked_ones_say_where_to_open_them() {
        let work = atrium_media::Volume { persona: "work".into(), label: "Holiday".into(), ..stick("da0p1") };
        let locked = atrium_media::Volume { mountpoint: String::new(), locked: true, recovery: true, ..stick("da1p1") };
        let (items, parts) = stick_menu(&[work, locked], None);
        let labels: Vec<String> = items.iter().map(|m| m.label.clone()).collect();
        assert_eq!(labels[0], "Holiday · Work, 80 MB, 19 MB free");
        assert_eq!(labels[1], "Eject Holiday");
        assert_eq!(labels[2], "da1p1 · Locked: encrypted stick from another machine or persona");
        assert_eq!(labels[3], "Enter its recovery code in Scrinium");
        assert_eq!(parts, [None, Some("da0p1".to_string()), None, None, Some("da1p1".to_string())]);
    }

    #[test]
    fn backup_disks_say_so_and_only_eject() {
        let b2 = || atrium_media::Volume { persona: "work".into(), label: "Shelf".into(), mountpoint: String::new(), recovery: true, backup: true, ..stick("da2p1") };
        let (items, parts) = stick_menu(&[b2()], None);
        let labels: Vec<String> = items.iter().map(|m| m.label.clone()).collect();
        assert_eq!(labels, ["Shelf · Work, backup disk, 19 MB free", "Eject Shelf"]);
        assert_eq!(parts, [None, Some("da2p1".to_string())]);
        let old = atrium_media::Volume { older: true, read_only: true, ..b2() };
        assert_eq!(stick_menu(&[old], None).0[0].label, "Shelf · Work, backup disk, 19 MB free, older copy, read-only for restore");
    }

    #[test]
    fn sticks_follow_events_and_eject() {
        let mut l = Vec::new();
        apply_stick(&mut l, atrium_media::Event::Added(stick("da1s1")));
        apply_stick(&mut l, atrium_media::Event::Added(stick("da0p1")));
        assert_eq!(l.iter().map(|v| v.part.as_str()).collect::<Vec<_>>(), ["da0p1", "da1s1"]);
        let (items, parts) = stick_menu(&l, None);
        assert_eq!(items.len(), 4);
        assert_eq!(parts, [None, Some("da0p1".to_string()), None, Some("da1s1".to_string())]);
        let (items, parts) = stick_menu(&l[..1], Some("busy"));
        assert_eq!((items.len(), parts[0].clone()), (3, None));
        assert_eq!(human_size(80_000_000), "80 MB");
        assert_eq!(human_size(1_900_000_000), "1.9 GB");
        apply_stick(&mut l, atrium_media::Event::Removed { part: "da0p1".into(), ejected: true });
        assert_eq!(l, [stick("da1s1")]);
    }

    #[test]
    fn the_stick_icon_shows_only_with_a_stick() {
        pergola::text::clear_measurer();
        let v = sample_view();
        let usb = |tree: &pergola::NodeTree| tree.iter().any(|(_, x)| matches!(x, Node::Text { content, .. } if content.contains(phosphor::USB)));
        assert!(!usb(&render(&v, Semantic::LIGHT).0));
        v.sticks.set(vec![stick("da0p1")]);
        assert!(usb(&render(&v, Semantic::LIGHT).0));
        // Opened: the stick and its Eject.
        v.sticks_open.set(MenuState::opened(None));
        let (tree, _) = render(&v, Semantic::LIGHT);
        assert!(tree.iter().any(|(_, x)| matches!(x, Node::Text { content, .. } if content == "Eject da0p1")));
    }

    fn sample_item(generation: u64) -> StatusItem {
        StatusItem {
            app_id: "org.test.vpn".into(),
            glyph: phosphor::LOCK_SIMPLE,
            svg: None,
            tint: None,
            tooltip: "VPN".into(),
            content: StatusContent::Menu(vec![
                StatusEntry::Check { label: "Connected".into(), on: true, enabled: true },
                StatusEntry::Separator,
                StatusEntry::Radio { label: "Home".into(), on: true, enabled: true },
                StatusEntry::Radio { label: "Office".into(), on: false, enabled: false },
                StatusEntry::Slider { label: "Level".into(), value: 0.25 },
                StatusEntry::Action { label: "Quit".into(), enabled: true },
            ]),
            generation,
        }
    }

    #[test]
    fn a_status_menu_is_headed_by_the_app_and_maps_back_to_its_entries() {
        let (items, wire) = status_menu(&sample_item(1));
        let labels: Vec<_> = items.iter().map(|m| m.label.as_str()).collect();
        assert_eq!(labels, ["vpn", "Connected", "Home", "Office", "Level", "Quit"]);
        assert!(!items[0].enabled, "the heading is not pickable");
        assert_eq!(wire, [None, Some(0), Some(2), Some(3), Some(4), Some(5)]);
        assert!(items[1].separated && items[2].separated && !items[3].separated);
        assert_eq!(items[1].mark, pergola::widgets::popup::Mark::Check(true));
        assert_eq!(items[2].mark, pergola::widgets::popup::Mark::Radio(true));
        assert!(!items[3].enabled);
        assert_eq!(items[4].slider, Some(0.25));
    }

    #[test]
    fn a_status_item_draws_its_vector_icon_or_falls_back_to_its_glyph() {
        let ok = status_vector(Some(r#"<svg viewBox="0 0 24 24"><path d="M5 12h14M12 5v14"/></svg>"#));
        assert!(ok.is_some());
        assert!(status_vector(Some(r#"<path d="M5 12L500 12"/>"#)).is_none(), "outside its box");
        assert!(status_vector(Some("not an icon")).is_none());
        assert!(status_vector(None).is_none());
        // Drawn as strokes (Path nodes), not the glyph.
        pergola::text::clear_measurer();
        let view = sample_view();
        let mut item = sample_item(1);
        item.svg = Some(r#"<path d="M5 12h14M12 5v14"/>"#.into());
        view.status.set(merge_status(&[], vec![item], None).unwrap());
        let (tree, _) = render(&view, Semantic::LIGHT);
        assert!(tree.iter().any(|(_, x)| matches!(x, Node::Path { .. })));
    }

    #[test]
    fn an_open_status_item_is_lit_in_its_apps_colour() {
        pergola::text::clear_measurer();
        let view = sample_view();
        let mut item = sample_item(1);
        item.tint = Some([0xff, 0xe0, 0x40]); // too light under a white icon
        let shown = merge_status(&[], vec![item], None).unwrap();
        shown[0].open.set(MenuState::opened(None));
        view.status.set(shown);
        let t = Semantic::LIGHT;
        let lit = status_tint(&t, Some([0xff, 0xe0, 0x40])).unwrap();
        assert!(t.text_on_accent().contrast(lit) >= 3.0, "darkened to read");
        let (tree, _) = render(&view, t);
        assert!(tree.iter().any(|(_, x)| matches!(x, Node::Rect { fill, .. } if *fill == lit)), "the icon's fill");
        assert!(status_tint(&t, None).is_none());
    }

    #[test]
    fn status_items_keep_their_menu_state_and_redraw_only_on_change() {
        let first = merge_status(&[], vec![sample_item(1)], None).unwrap();
        first[0].open.set(MenuState::opened(None));
        assert!(merge_status(&first, vec![sample_item(1)], None).is_none());
        let second = merge_status(&first, vec![sample_item(2)], None).unwrap();
        assert!(second[0].open.get().open, "an open menu stays open across a change");
        assert!(merge_status(&second, Vec::new(), None).unwrap().is_empty());
    }

    #[test]
    fn status_items_sit_in_the_bar_and_open_their_menu() {
        pergola::text::clear_measurer();
        let view = sample_view();
        let has_text = |tree: &pergola::NodeTree, s: &str| tree.iter().any(|(_, x)| matches!(x, Node::Text { content, .. } if content == s));
        let (tree, _) = render(&view, Semantic::LIGHT);
        assert!(!has_text(&tree, "Connected"));
        view.status.set(merge_status(&[], vec![sample_item(1)], None).unwrap());
        let (tree, _) = render(&view, Semantic::LIGHT);
        assert!(!has_text(&tree, "Connected"));
        view.status.get_cloned()[0].open.set(MenuState::opened(None));
        let (tree, _) = render(&view, Semantic::LIGHT);
        assert!(has_text(&tree, "vpn") && has_text(&tree, "Connected") && has_text(&tree, "Quit"));
    }

    #[test]
    fn a_status_panel_opens_under_the_apps_name_with_its_content() {
        use forum_ctl::{StatusNode, StatusPanel, StatusText};
        pergola::text::clear_measurer();
        let view = sample_view();
        let has_text = |tree: &pergola::NodeTree, s: &str| tree.iter().any(|(_, x)| matches!(x, Node::Text { content, .. } if content == s));
        let item = StatusItem {
            app_id: "org.test.clip".into(),
            glyph: phosphor::CLIPBOARD,
            svg: None,
            tint: None,
            tooltip: "Clipboard".into(),
            content: StatusContent::Panel(StatusPanel {
                width: 280,
                nodes: vec![
                    StatusNode::Heading { text: "History".into() },
                    StatusNode::Text { text: "Twelve items kept".into(), style: StatusText::Secondary },
                    StatusNode::Group { title: "Keep".into(), children: vec![StatusNode::Toggle { id: 1, label: "Paused".into(), on: true, enabled: true }] },
                    StatusNode::Row { children: vec![StatusNode::Button { id: 2, label: "Clear".into(), primary: false, enabled: true }] },
                ],
            }),
            generation: 1,
        };
        view.status.set(merge_status(&[], vec![item], None).unwrap());
        let (tree, _) = render(&view, Semantic::LIGHT);
        assert!(has_text(&tree, &phosphor::CLIPBOARD.to_string()) && !has_text(&tree, "History"));
        view.status.get_cloned()[0].open.set(MenuState::opened(None));
        let (tree, _) = render(&view, Semantic::LIGHT);
        for s in ["clip", "History", "Twelve items kept", "Keep", "Paused", "Clear"] {
            assert!(has_text(&tree, s), "{s}");
        }
    }

    #[test]
    fn the_speaker_opens_the_volume_drop_down() {
        pergola::text::clear_measurer();
        let view = sample_view();
        let has_text = |tree: &pergola::NodeTree, s: &str| tree.iter().any(|(_, x)| matches!(x, Node::Text { content, .. } if content == s));
        view.audio.set(AudioShown {
            available: true, master: 0.5, muted: false, current: 2,
            outputs: vec![(1, "Speakers".into()), (2, "Headphones".into())],
            volume_mode: Some(VolumeMode::Digital),
        });
        let (tree, _) = render(&view, Semantic::LIGHT);
        assert!(has_text(&tree, &phosphor::SPEAKER_SIMPLE_HIGH.to_string()) && !has_text(&tree, "Headphones"));
        view.audio_open.set(MenuState::opened(None));
        let (tree, _) = render(&view, Semantic::LIGHT);
        assert!(has_text(&tree, "Mute") && has_text(&tree, "Output") && has_text(&tree, "Speakers") && has_text(&tree, "Headphones"));
        assert!(has_text(&tree, "Fixed volume (line out)") && !has_text(&tree, "Fixed at 100%: use your amplifier"));
        // A Fixed output says where its volume is.
        let mut a = view.audio.get_cloned();
        a.volume_mode = Some(VolumeMode::Fixed);
        view.audio.set(a);
        let (tree, _) = render(&view, Semantic::LIGHT);
        assert!(has_text(&tree, "Fixed at 100%: use your amplifier"));
    }

    #[test]
    fn the_volume_follows_choragusd() {
        let mut a = AudioShown::default();
        a.apply(FromControl::Apps { master: 1.4, master_muted: true, apps: Vec::new() });
        assert!(a.available && a.master == 1.0 && a.muted);
        a.apply(FromControl::Outputs {
            current: 2,
            outputs: vec![
                lyra_protocol::wire::Output { id: 1, name: "Speakers".into(), volume: VolumeMode::Digital, volume_setting: None, hw_volume: false, balance: 0.0, channels: 2, spatial: false },
                lyra_protocol::wire::Output { id: 2, name: "Headphones".into(), volume: VolumeMode::Fixed, volume_setting: Some(VolumeMode::Fixed), hw_volume: false, balance: 0.0, channels: 2, spatial: true },
            ],
        });
        assert_eq!(a.outputs, vec![(1, "Speakers".into()), (2, "Headphones".into())]);
        assert_eq!(a.current, 2);
        assert!(a.fixed(), "the current output's mode");
        assert_eq!(AudioAction::Fixed(2, true).wire(), ToControl::SetVolumeMode { output: 2, mode: Some(VolumeMode::Fixed) });
        assert_eq!(AudioAction::Fixed(2, false).wire(), ToControl::SetVolumeMode { output: 2, mode: None });
        assert_eq!(AudioAction::Master(-0.5).wire(), ToControl::SetMaster { volume: 0.0 });
        assert_eq!(AudioAction::Output(1).wire(), ToControl::SetOutput { output: 1 });
    }

    #[test]
    fn controller_menu_shows_each_pad_and_a_take_back_for_held_ones() {
        let pad = |id, name: &str, held_by, app: &str| PadInfo {
            pad: forum_ctl::WmPad { device_id: id, name: name.into(), vendor: 1, product: 2, window_id: held_by, held_by },
            held_by_app: app.into(),
        };
        let held = pad(1, "Fake Pad", 5, "org.test.game");
        let free = pad(2, "", 0, "");
        assert_eq!(pad_line(&held), "Fake Pad · held by game");
        assert_eq!(pad_line(&free), "Controller 2 · follows focus");

        pergola::text::clear_measurer();
        let view = sample_view();
        let has_text = |tree: &pergola::NodeTree, s: &str| tree.iter().any(|(_, x)| matches!(x, Node::Text { content, .. } if content == s));
        let controller = phosphor::GAME_CONTROLLER.to_string();
        // No pads: no controller button.
        let (tree, _) = render(&view, Semantic::LIGHT);
        assert!(!has_text(&tree, &controller));
        // Pads: the button; open, a line per pad and one "Take back".
        view.pads.set(vec![held, free]);
        let (tree, _) = render(&view, Semantic::LIGHT);
        assert!(has_text(&tree, &controller) && !has_text(&tree, "Fake Pad · held by game — Take back"));
        view.pads_open.set(MenuState::opened(None));
        let (tree, _) = render(&view, Semantic::LIGHT);
        assert!(has_text(&tree, "Fake Pad · held by game — Take back") && has_text(&tree, "Controller 2 · follows focus"));
    }

    #[test]
    fn now_playing_shows_title_and_app_and_a_play_pause_button() {
        let np = NowPlaying {
            app_id: "org.atrium.navigator".into(), title: "A very long song title that goes on and on".into(),
            artist: String::new(), state: SessionState::Playing, actions: action::PLAY | action::PAUSE,
            duration: None, position: None,
        };
        let n = now_shown(&np).unwrap();
        assert_eq!(n.line.chars().count(), NOW_MAX);
        assert!(n.line.ends_with('…') && n.playing && n.can_toggle);
        let short = NowPlaying { title: "Song".into(), ..np.clone() };
        assert_eq!(now_shown(&short).unwrap().line, "Song · navigator");
        assert_eq!(now_shown(&NowPlaying { state: SessionState::None, ..np }), None);

        pergola::text::clear_measurer();
        let view = sample_view();
        view.now.set(Some(n));
        let (tree, _) = render(&view, Semantic::LIGHT);
        let has = |c: char| tree.iter().any(|(_, x)| matches!(x, Node::Text { content, .. } if content.starts_with(c)));
        assert!(has(phosphor::PAUSE) && has(phosphor::MUSIC_NOTE_SIMPLE));
    }

    /// The idle bar must go quiet: after one tick, a second tick with
    /// no input and no state change must produce ZERO deltas (the
    /// damage-driven-present doctrine — an idle bar presents nothing
    /// and the GPU stays gated). Catches anything that dirties on
    /// every render pass.
    #[test]
    fn idle_bar_produces_no_deltas() {
        pergola::text::clear_measurer();
        let view = sample_view();
        let mut app = App::new_with_flag(
            view,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        );
        let first = app.tick();
        assert!(!first.is_empty(), "first tick renders");
        let second = app.tick();
        assert!(
            second.is_empty(),
            "idle bar re-rendered: {} deltas, first: {:?}",
            second.len(),
            second.first(),
        );
    }

    /// With a window manager the bar shows no made-up person or workspace.
    #[test]
    fn a_real_session_shows_no_reference_names() {
        let view = sample_view();
        view.space.set((String::new(), String::new()));
        let (tree, _) = render(&view, Semantic::LIGHT);
        for (_, n) in tree.iter() {
            if let Node::Text { content, .. } = n {
                assert!(content != SESSION_LINE && !content.starts_with('#') && content != "atelier", "{content}");
            }
        }
    }

    /// A narrow bar leaves out what only informs first, puts its
    /// actions in a More menu, and never runs off its right edge: the
    /// clock stays whole (resolution-independence.md §6.3). The same
    /// holds at a bigger text size, where the bar is fewer points wide.
    #[test]
    fn a_narrow_bar_sheds_its_least_needed_pieces_and_keeps_the_clock() {
        pergola::text::clear_measurer();
        let texts_at = |w: f32| {
            let view = sample_view();
            view.w.set(w);
            view.now.set(Some(NowShown { line: "A long song title · Some player".into(), playing: true, can_toggle: true }));
            let time = view.time.get_cloned();
            let (mut tree, _) = render(&view, Semantic::LIGHT);
            let roots: Vec<_> = tree.roots().collect();
            for r in roots {
                pergola::layout::layout(&mut tree, r);
            }
            let texts: Vec<(String, Rect)> = tree.iter().filter_map(|(_, n)| match n {
                Node::Text { content, rect, .. } => Some((content.clone(), *rect)),
                _ => None,
            }).collect();
            (view.shed(), texts, time)
        };
        let (shed, texts, _) = texts_at(2400.0);
        assert!(shed.is_empty(), "room for everything: {shed:?}");
        assert!(texts.iter().any(|(c, _)| c == SESSION_LINE));
        let mut last = 0;
        // Every 5 pt from wide to narrow, so each step's edge is crossed.
        for w in (0..180).map(|i| 1500.0 - 5.0 * i as f32) {
            let (shed, texts, time) = texts_at(w);
            assert!(shed.len() >= last, "narrower sheds no less");
            last = shed.len();
            let clock = texts.iter().find(|(c, _)| *c == time).expect("the clock stays");
            assert!(clock.1.x() + clock.1.w() <= w, "at {w}: the clock ends at {:?}", clock.1);
            for (c, r) in &texts {
                assert!(r.x() + r.w() <= w + 0.5, "at {w}: {c:?} runs off at {r:?} ({shed:?})");
            }
            assert_eq!(texts.iter().any(|(c, _)| c == SESSION_LINE), !shed.contains(&Shed::Session));
            let more = texts.iter().any(|(c, _)| *c == phosphor::DOTS_THREE.to_string());
            assert_eq!(more, shed.contains(&Shed::Actions), "at {w}: More shows when the actions go into it");
        }
        assert!(last >= 4, "the narrowest bars put the actions into More: {last}");
        assert_eq!(shed_count(100.0, 50.0, &[10.0, 10.0, 10.0], 1, 5.0), 0);
        assert_eq!(shed_count(75.0, 50.0, &[10.0, 10.0, 10.0], 1, 5.0), 1);
        assert_eq!(shed_count(64.0, 50.0, &[10.0, 10.0, 10.0], 1, 5.0), 3, "dropping the second adds More");
    }

    /// At 1.25 forum-wm gives the 38 pt bar 48 px, 38.4 pt: the bar's fill
    /// and its bottom hairline reach the window's foot, so no row of
    /// wallpaper shows under it. A window not yet resized to a new text
    /// size (much taller or shorter) doesn't move them.
    #[test]
    fn the_bar_fills_its_window_to_the_last_pixel_row() {
        pergola::text::clear_measurer();
        let hairline = |h: f32| {
            let view = sample_view();
            view.h.set(h);
            let (tree, _) = render(&view, Semantic::LIGHT);
            let y = tree.iter().find_map(|(_, n)| match n {
                Node::Rect { rect, .. } if rect.h() == 1.0 && rect.w() == view.w.get() => Some(rect.y() + 1.0),
                _ => None,
            });
            let under = tree.iter().find_map(|(_, n)| match n {
                Node::Rect { rect, .. } if rect.y() == 0.0 && rect.w() == view.w.get() => Some(rect.h()),
                _ => None,
            });
            let y = y.expect("a bottom hairline");
            assert_eq!(under, Some(y), "the background reaches the same foot");
            y
        };
        let b = shell::bar_h();
        assert_eq!(hairline(b + 0.4), b + 0.4, "on the window's foot");
        assert_eq!(hairline(b), b);
        assert_eq!(hairline(0.0), b, "no window height yet");
        assert_eq!(hairline(b * 2.0), b, "a window still at an old text size");
    }

    #[test]
    fn bar_renders_three_surface_chips_with_glyphs_and_dots() {
        pergola::text::clear_measurer();
        let view = sample_view();
        let (mut tree, _) = render(&view, Semantic::LIGHT);
        let roots: Vec<_> = tree.roots().collect();
        for r in roots {
            pergola::layout::layout(&mut tree, r);
        }
        // Count icon-font text nodes at 14px (chip glyphs).
        let chip_glyphs = tree
            .iter()
            .filter(|(_, n)| matches!(n, Node::Text { style, .. }
                if style.family == "system-icons" && style.size == 14.0))
            .count();
        assert_eq!(chip_glyphs, 3, "three surface chips expected");
        // Every chip glyph must have landed inside the bar strip
        // (x > 0 — an unplaced node still sits at the origin).
        for (id, n) in tree.iter() {
            if let Node::Text { style, rect, .. } = n {
                if style.family == "system-icons" && style.size == 14.0 {
                    assert!(rect.origin.x > 100.0,
                        "chip glyph {id:?} unplaced at {:?}", rect.origin);
                    assert!(rect.origin.y > 0.0 && rect.origin.y < 38.0,
                        "chip glyph {id:?} outside bar at {:?}", rect.origin);
                }
            }
        }
    }

    #[test]
    fn right_row_icons_and_brand_bar_lay_out_in_place_not_origin() {
        pergola::text::clear_measurer();
        let view = sample_view();
        view.w.set(1280.0);
        let (mut tree, _) = render(&view, Semantic::LIGHT);
        let roots: Vec<_> = tree.roots().collect();
        for r in roots {
            pergola::layout::layout(&mut tree, r);
        }

        let expected = [
            phosphor::BATTERY_CHARGING,
            phosphor::PULSE,
            phosphor::MOON,
            phosphor::BELL,
            phosphor::LOCK_SIMPLE,
        ];
        let mut prev_x = 700.0_f32;
        for g in expected {
            let s = g.to_string();
            let rect = tree.iter().find_map(|(_, n)| match n {
                Node::Text { content, rect, .. } if *content == s => Some(*rect),
                _ => None,
            }).unwrap_or_else(|| panic!("missing bar glyph {g:?}"));
            assert!(rect.x() > prev_x, "glyph {g:?} collapsed/out-of-order at x={} (prev {prev_x})", rect.x());
            assert!(rect.y() > 5.0 && rect.y() < 38.0, "glyph {g:?} y={} outside bar", rect.y());
            prev_x = rect.x();
        }

        let brand_bar = tree.iter().find_map(|(_, n)| match n {
            Node::Rect { rect, fill, .. }
                if rect.w() == 2.0 && rect.h() == 10.0 && *fill == Semantic::LIGHT.brand_fg() => Some(*rect),
            _ => None,
        }).expect("missing brand accent bar");
        assert!(brand_bar.x() >= 14.0 && brand_bar.x() <= 32.0, "brand bar unplaced at {:?}", brand_bar);
        assert!(brand_bar.y() > 5.0, "brand bar y={} outside emblem", brand_bar.y());
    }

    #[test]
    fn trusted_center_slot_is_never_obscured_with_or_without_app_menus() {
        pergola::text::clear_measurer();
        let sections: Vec<AppMenuSection> = ["File", "Edit", "Format", "View", "Insert", "Tools", "Window", "Help"]
            .into_iter()
            .map(|t| AppMenuSection {
                title: t.into(),
                items: vec![StatusEntry::Action { label: "Action".into(), enabled: true }],
            })
            .collect();
        let shown = AppMenuShown {
            bar: AppMenuBar {
                app_id: "org.atrium.write".into(),
                app_name: "Atrium Write".into(),
                menus: sections,
                generation: 1,
            },
            states: (0..8).map(|_| Mutable::new(MenuState::default())).collect(),
            overflow: Mutable::new(MenuState::default()),
        };

        for (with_app, bar_w) in [(false, 1280.0_f32), (true, 1280.0_f32), (true, 960.0_f32)] {
            let view = sample_view();
            view.w.set(bar_w);
            if with_app {
                view.app_menu.set(Some(shown.clone()));
            }
            let (mut tree, _) = render(&view, Semantic::LIGHT);
            let roots: Vec<_> = tree.roots().collect();
            for r in roots {
                pergola::layout::layout(&mut tree, r);
            }
            let slot_w = trusted_slot_w(bar_w);
            let slot_l = (bar_w - slot_w) / 2.0;
            let slot_r = (bar_w + slot_w) / 2.0;

            for (_, n) in tree.iter() {
                if let Node::Text { content, rect, .. } = n {
                    let overlaps = rect.x() + rect.w() > slot_l + 0.5 && rect.x() < slot_r - 0.5;
                    assert!(
                        !overlaps,
                        "text {content:?} at {:?} overlaps trusted capsule [{slot_l}..{slot_r}] at width {bar_w}",
                        rect
                    );
                }
            }
            if with_app && bar_w == 960.0 {
                assert!(
                    tree.iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content == "»")),
                    "narrow 960px bar with 8 app menus should fold overflow into »"
                );
            }
        }
    }

    #[test]
    fn game_mode_chip_renders_when_active_uses_semantic_tokens_and_toggles() {
        pergola::text::clear_measurer();
        let view = sample_view();
        view.w.set(1280.0);

        // Inactive -> chip is omitted.
        let (tree_off, _) = render(&view, Semantic::LIGHT);
        assert!(!tree_off.iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content == "Game Mode")));

        // Active -> chip renders with GAME_CONTROLLER glyph + "Game Mode" and zero accent_fill CTA.
        view.game_mode.set(game_mode::GameModeShown {
            available: true,
            active: true,
            owner: Some("alice".into()),
            jail_name: Some("app-game".into()),
        });
        let gm_glyph = phosphor::GAME_CONTROLLER.to_string();
        for theme in [Semantic::LIGHT, Semantic::DARK] {
            let (mut tree, interactions) = render(&view, theme);
            let roots: Vec<_> = tree.roots().collect();
            for r in roots {
                pergola::layout::layout(&mut tree, r);
            }
            let text_id = tree
                .iter()
                .find_map(|(id, n)| match n {
                    Node::Text { content, .. } if content == "Game Mode" => Some(id),
                    _ => None,
                })
                .expect("Game Mode chip label must render when active");
            assert!(
                tree.iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if *content == gm_glyph)),
                "Game Mode chip must use phosphor::GAME_CONTROLLER"
            );
            let mut has_accent_fill = false;
            for (_, n) in tree.iter() {
                if let Node::Rect { fill, .. } = n {
                    if *fill == theme.accent_fill() {
                        has_accent_fill = true;
                    }
                }
            }
            assert!(!has_accent_fill, "forum-bar Game Mode chip must not introduce an accent_fill CTA");

            // Clicking the chip sets `want_game_mode`.
            view.want_game_mode.set(false);
            let mut cur = Some(text_id);
            let mut clicked = false;
            while let Some(id) = cur {
                if let Some(h) = interactions.get(id) {
                    if let Some(cb) = &h.on_click {
                        cb();
                        clicked = true;
                        break;
                    }
                }
                cur = tree.parent_of(id);
            }
            assert!(clicked && view.want_game_mode.get(), "clicking Game Mode chip must trigger toggle");
        }

        // Narrow 960 px bar with active Game Mode chip must never overlap the trusted center capsule.
        view.w.set(960.0);
        let (mut narrow_tree, _) = render(&view, Semantic::LIGHT);
        let roots: Vec<_> = narrow_tree.roots().collect();
        for r in roots {
            pergola::layout::layout(&mut narrow_tree, r);
        }
        let slot_w = trusted_slot_w(960.0);
        let slot_l = (960.0 - slot_w) / 2.0;
        let slot_r = (960.0 + slot_w) / 2.0;
        for (_, n) in narrow_tree.iter() {
            if let Node::Text { content, rect, .. } = n {
                let overlaps = rect.x() + rect.w() > slot_l + 0.5 && rect.x() < slot_r - 0.5;
            assert!(
                !overlaps,
                "active Game Mode bar text {content:?} at {:?} overlaps trusted capsule [{slot_l}..{slot_r}]",
                rect
            );
            }
        }
    }

    #[test]
    fn bar_renders_live_battery_percentage_with_zero_accent_fill_and_no_capsule_overlap() {
        let view = sample_view();
        view.power.set(power::PowerShown {
            available: true,
            on_ac: false,
            battery_percent: Some(64),
            battery_charging: false,
            posture: power::PowerPosture::Auto,
            baseline_posture: 5,
            ..power::PowerShown::default()
        });

        let theme = Semantic::LIGHT;
        let (mut tree, _) = render(&view, theme);
        let roots: Vec<_> = tree.roots().collect();
        for r in roots {
            pergola::layout::layout(&mut tree, r);
        }
        let found_pct = tree
            .iter()
            .any(|(_, n)| matches!(n, Node::Text { content, .. } if content == "64%"));
        assert!(found_pct, "expected live battery percentage '64%' in bar tree");

        let has_accent_fill = tree
            .iter()
            .any(|(_, n)| matches!(n, Node::Rect { fill, .. } if *fill == theme.accent_fill()));
        assert!(!has_accent_fill, "forum-bar power indicator must not add an accent_fill CTA");

        view.w.set(960.0);
        let (mut narrow_tree, _) = render(&view, theme);
        let roots: Vec<_> = narrow_tree.roots().collect();
        for r in roots {
            pergola::layout::layout(&mut narrow_tree, r);
        }
        let slot_w = trusted_slot_w(960.0);
        let slot_l = (960.0 - slot_w) / 2.0;
        let slot_r = (960.0 + slot_w) / 2.0;
        for (_, n) in narrow_tree.iter() {
            if let Node::Text { content, rect, .. } = n {
                let overlaps = rect.x() + rect.w() > slot_l + 0.5 && rect.x() < slot_r - 0.5;
                assert!(
                    !overlaps,
                    "narrow bar text {content:?} at {:?} overlaps trusted capsule [{slot_l}..{slot_r}]",
                    rect
                );
            }
        }
    }

    #[test]
    fn next_minute_delay_aligns_to_whole_minute_boundaries() {
        assert_eq!(super::next_minute_delay_at(120, 0), Duration::from_millis(60_050));
        assert_eq!(super::next_minute_delay_at(179, 250), Duration::from_millis(800));
        assert_eq!(super::next_minute_delay_at(179, 999), Duration::from_millis(51));
    }
}
