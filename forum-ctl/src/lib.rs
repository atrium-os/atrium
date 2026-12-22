//! forum-ctl — the intent wire between Forum's chrome apps and the WM core
//! (`docs/spec/forum.md` §3-4).
//!
//! The decomposed-shell contract: only `forum-wm` holds `window-management`. The
//! visible chrome — `forum-dock`, `forum-bar`, `forum-shelf`, `forum-overview` — are
//! ordinary `graphics`-only Insula apps. They never touch another app's surface
//! directly; they ask the core for *intents* over this wire, and the core (which
//! holds the cap) authorizes and carries them out against Fresco. So a bug in the
//! dock/shelf/overview can't manipulate windows — it never held the power.
//!
//! Wire: postcard-encoded `Intent` (chrome → core) and `Reply` (core → chrome).

use serde::{Deserialize, Serialize};

pub use fresco_protocol::{WmDisplayMode, WmOutput, WmPad, WmSurfaceInfo};

/// Where one monitor goes relative to another ([`Intent::PlaceOutput`]).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Side { RightOf, LeftOf, Above, Below }

/// Manual Game Mode action requested over `forum-ctl` (`docs/spec/game-mode.md` §2.3).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum GameModeCommand {
    Toggle,
    On,
    Off,
    Status,
}

impl std::str::FromStr for Side {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "right-of" => Ok(Side::RightOf),
            "left-of" => Ok(Side::LeftOf),
            "above" => Ok(Side::Above),
            "below" => Ok(Side::Below),
            _ => Err(format!("{s}: want right-of, left-of, above or below")),
        }
    }
}

/// The canonical forum-ctl socket inside a Portcullis jail. Portcullis nullfs-mounts
/// the per-service directory `/atrium/sockets/forum-ctl/` (for both `window-management`,
/// which forum-wm serves it through, and `forum-control`, which chrome connects
/// through), so the socket lands here. Mirrors fresco-client's scheme.
pub const JAILED_FORUM_CTL_SOCKET: &str = "/atrium/sockets/forum-ctl/forum-ctl.sock";
/// Dev fallback when running bare (outside a jail).
pub const DEV_FORUM_CTL_SOCKET: &str = "/tmp/forum-ctl.sock";

/// The settings socket inside a jail (`display-settings`, Curia only): forum-wm
/// serves only [`settings_intent`]s there, so the settings app can change
/// displays, text size and light/dark but not focus, reserve space or take pads
/// (curia.md §11).
pub const JAILED_DISPLAY_SETTINGS_SOCKET: &str = "/atrium/sockets/display-settings/display-settings.sock";
/// Dev fallback when running bare.
pub const DEV_DISPLAY_SETTINGS_SOCKET: &str = "/tmp/display-settings.sock";

/// `$DISPLAY_SETTINGS_SOCKET` → the in-jail path (if mounted) → the dev fallback.
pub fn display_settings_socket_path() -> std::path::PathBuf {
    if let Ok(s) = std::env::var("DISPLAY_SETTINGS_SOCKET") {
        return std::path::PathBuf::from(s);
    }
    if std::path::Path::new("/atrium/sockets/display-settings").is_dir() {
        return std::path::PathBuf::from(JAILED_DISPLAY_SETTINGS_SOCKET);
    }
    std::path::PathBuf::from(DEV_DISPLAY_SETTINGS_SOCKET)
}

/// The intents the settings socket takes: reading and changing the monitors,
/// the system text size and light/dark. Nothing about windows, focus, the
/// bar's or dock's space, pads or status items.
pub fn settings_intent(i: &Intent) -> bool {
    matches!(
        i,
        Intent::ListDisplayModes
            | Intent::SetDisplayMode { .. }
            | Intent::ListOutputs
            | Intent::PlaceOutput { .. }
            | Intent::SetOutputUiSize { .. }
            | Intent::MirrorOutput { .. }
            | Intent::SetAppearance { .. }
            | Intent::SetTextSize { .. }
            | Intent::GetAppearance
            | Intent::GetDockSize
            | Intent::SetDockSize { .. }
            | Intent::GetDockMode
            | Intent::SetDockMode { .. }
    )
}

/// Resolve the forum-ctl socket path: `$FORUM_CTL_SOCKET` → the in-jail directory
/// (if its mount is present) → the dev fallback. The same binary then works jailed
/// and bare with no env wiring (the jail runs `exec.clean`, stripping env). forum-wm
/// binds this; chrome connects to it.
pub fn default_socket_path() -> std::path::PathBuf {
    if let Ok(s) = std::env::var("FORUM_CTL_SOCKET") {
        return std::path::PathBuf::from(s);
    }
    // The per-service dir is the mounted unit; if it exists we're jailed-or-staged.
    if std::path::Path::new("/atrium/sockets/forum-ctl").is_dir() {
        return std::path::PathBuf::from(JAILED_FORUM_CTL_SOCKET);
    }
    std::path::PathBuf::from(DEV_FORUM_CTL_SOCKET)
}

/// A chrome app's request to the WM core. The core authorizes each before acting.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Intent {
    /// "What surfaces are in this session?" — the dock/bar/overview need the list
    /// to draw it. Read-only: the core answers from its Fresco enumerate.
    ListSurfaces,
    /// "Focus this surface" — e.g. the overview switcher on a click, or the dock on
    /// an app-icon activate. The core makes it the focused surface (which also
    /// drives input routing + the deadline lane + GPU power, §2.5) and re-declares
    /// the layout to Fresco.
    Focus { surface_id: u32 },
    /// "Which modes does the monitor offer, and which is lit?" — a display
    /// settings panel needs the list. Read-only.
    ListDisplayModes,
    /// "Switch the display to this mode." `refresh_mhz` 0 takes the first
    /// listed refresh at that size. The core asks frescod, which switches at
    /// its next frame and broadcasts the new geometry; the WM then re-lays out.
    SetDisplayMode { width: u32, height: u32, refresh_mhz: u32 },
    /// "Which monitors are there, and where on the desktop?" Read-only.
    ListOutputs,
    /// "Put output `output` on this side of output `of`." frescod checks the
    /// arrangement (every monitor touching another, no overlap), applies and
    /// remembers it for this set of monitors.
    PlaceOutput { output: u32, side: Side, of: u32 },
    /// "Send the focused window to the next monitor."
    MoveToNextMonitor,
    /// "Show output `output` at this UI size" (thousandths, one of
    /// `fresco_protocol::UI_SIZES`; 0 = the monitor's default): a
    /// multiplier on its automatic scale, so it holds at any mode
    /// (resolution-independence.md §4.2). Remembered for that monitor.
    SetOutputUiSize { output: u32, ui_size_milli: u32 },
    /// "Show output `of`'s picture on output `output` too" (mirroring);
    /// `None` gives `output` a place of its own again. Remembered for this
    /// set of monitors.
    MirrorOutput { output: u32, of: Option<u32> },
    /// "Make the system light or dark" (visual language §15): the bar's
    /// switch. The core asks frescod, which tells every client.
    SetAppearance { dark: bool },
    /// "Make text this size" (thousandths, one of
    /// `fresco_protocol::TEXT_SIZES`, 85% to 200%; 1000 = 100%): the
    /// system text size (resolution-independence.md §6). Remembered.
    SetTextSize { text_size_milli: u32 },
    /// "Zoom the focused window (fullscreen), or un-zoom it." On a monitor
    /// of a span group, zoom covers the whole group (fresco-span.md §3).
    ToggleZoom,
    /// "Make outputs `outputs` a span group" (two or more, one mode,
    /// touching in a row or a grid), with `gap` hidden pixels between
    /// neighbours for the bezels (0: none), or with `gap_mm` (not 0) the
    /// bezels as millimetres between the pictures, turned into pixels from
    /// each monitor's physical size. Remembered for this set of monitors;
    /// a monitor leaves any group it was in. One output alone takes it out
    /// of its group.
    SetSpanGroup { outputs: Vec<u32>, gap: u32, gap_mm: u32 },
    /// "Which span groups does this set of monitors have, and what spans?"
    ListSpanGroups,
    /// "Let app `app` span (true), or keep its zoom on one monitor."
    SetAppSpans { app: String, spans: bool },
    /// "Move the picture-in-picture window to this corner" (a drag on it
    /// ends as this; atrium-player-pip-keys.md §3.2). Remembered.
    PipCorner { corner: Corner },
    /// "Keep `pt` points free at the bottom of the main monitor": the dock
    /// says how tall it draws, so no window covers it
    /// (resolution-independence.md §7.2). In points, so it holds at every
    /// scale; at most [`MAX_RESERVE_PT`]. 0 gives the space back. Only a
    /// session component reaches this socket (`forum-control`).
    ReserveBottom { pt: u32 },
    /// "The bar is `pt` points tall": the bar's height grows with the
    /// system text size, and forum-wm gives it that much at the top of the
    /// main monitor (resolution-independence.md §7.2). Clamped to
    /// [`MIN_BAR_PT`]..=[`MAX_BAR_PT`].
    ReserveTop { pt: u32 },
    /// "Which gamepads are there, and which app holds each?" — the
    /// controller menu (fresco-capabilities.md §4). Read-only.
    ListPads,
    /// "Take pad `device_id` back from the app holding it" (0: every held
    /// pad): the user's override of an exclusive claim. The pad follows
    /// focus again; the app is told it lost the claim.
    TakeBackPad { device_id: u32 },
    /// "Which apps have an item in the bar?" (forum-status-items.md).
    ListStatusItems,
    /// The user picked entry `index` of app `app_id`'s status menu.
    StatusPick { app_id: String, index: u32 },
    /// The user moved slider entry `index` of app `app_id`'s status menu.
    StatusSlide { app_id: String, index: u32, value: f32 },
    /// The user worked control `id` of app `app_id`'s status panel.
    StatusInput { app_id: String, id: u32, value: StatusValue },
    /// The user opened app `app_id`'s own panel (`StatusContent::Drawn`):
    /// the bar got `token` from frescod (`OP_POPUP_GRANT`), and the app
    /// claims the pop-up with it (forum-status-items.md §4).
    StatusOpenPanel { app_id: String, token: [u8; 16] },
    /// "Tell me when the person presses Super+A" (forum.md §6.1): the dock
    /// opens or closes its Applications view on it. forum-wm keeps the
    /// connection and answers `Ack` at the next press; the dock asks again.
    WaitAppsKey,
    /// "Light or dark, and how big is text?" Read-only; answered with
    /// [`Reply::Appearance`].
    GetAppearance,
    /// Relative dock height as a percentage of screen height
    /// (`DOCK_SIZE_PERCENTS`, default `DOCK_SIZE_DEFAULT_PCT` = 10).
    GetDockSize,
    /// Set relative dock height percentage (`DOCK_SIZE_PERCENTS`).
    SetDockSize { pct: u32 },
    /// Current dock visibility mode (`AutoHide` / `Always`).
    GetDockMode,
    /// Set dock visibility mode (`AutoHide` / `Always`).
    SetDockMode { mode: DockMode },
    /// Register the session's floating `WmRole::Chrome` dock overlay surface
    /// and its centered bottom dimensions (in points). Rejected unless `surface_id`
    /// has `WmRole::Chrome` (granted only to declared session components).
    DockOverlay { surface_id: u32, w_pt: u32, h_pt: u32, margin_pt: u32 },
    /// Temporarily pin or unpin the dock overlay visible (e.g. while the
    /// Applications view is open). Ignored outside `forum-control`.
    DockReveal { show: bool },
    /// Focused application's bar menus (if any) for `forum-bar`.
    GetAppMenu,
    /// User picked entry `index` of menu section `menu` in `app_id`'s app menu bar.
    PickAppMenu { app_id: String, menu: u32, index: u32 },
    /// Toggle, enable, disable, or query Game Mode (`docs/spec/game-mode.md` §2.3).
    GameMode { action: GameModeCommand },
}

/// Dock visibility mode (docs/design/atrium-visual-language.md §14.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DockMode {
    /// Intellihide / auto-hide floating overlay: reclaims the bottom band when
    /// any app surface is present; reveals on bottom-edge hover or `Super`.
    #[default]
    AutoHide,
    /// Always visible floating pill at the bottom; reserves bottom work area.
    Always,
}

/// Allowed dock height percentages of screen height (relative screen budget).
pub const DOCK_SIZE_PERCENTS: &[u32] = &[8, 10, 12, 15];
/// Default dock height percentage of screen height (`10%`).
pub const DOCK_SIZE_DEFAULT_PCT: u32 = 10;

/// The most a [`Intent::ReserveBottom`] may keep free, in points: a dock
/// that asks for more is clamped, so it cannot take the screen from apps.
pub const MAX_RESERVE_PT: u32 = 240;
/// The bar's height range, points: 38 at 100% text, 76 at 200%.
pub const MIN_BAR_PT: u32 = 24;
pub const MAX_BAR_PT: u32 = 96;

// ── screen capture (docs/spec/screenshot.md §3.2) ───────────────────────────

/// The capture socket inside a jail (`screen-capture`; forum-wm serves it).
pub const JAILED_CAPTURE_SOCKET: &str = "/atrium/sockets/forum-capture/forum-capture.sock";
/// Dev fallback when running bare.
pub const DEV_CAPTURE_SOCKET: &str = "/tmp/forum-capture.sock";
/// How long an ask waits for the person before it is cancelled.
pub const CAPTURE_ASK_SECS: u64 = 60;

/// `$FORUM_CAPTURE_SOCKET` → the in-jail path (if mounted) → the dev fallback.
pub fn capture_socket_path() -> std::path::PathBuf {
    if let Ok(s) = std::env::var("FORUM_CAPTURE_SOCKET") {
        return std::path::PathBuf::from(s);
    }
    if std::path::Path::new("/atrium/sockets/forum-capture").is_dir() {
        return std::path::PathBuf::from(JAILED_CAPTURE_SOCKET);
    }
    std::path::PathBuf::from(DEV_CAPTURE_SOCKET)
}

/// What the overlay starts on. The person can change it there; an app's
/// ask names no receiver and no delay (the receiver is the asking app, as
/// the launch registry names it; delays are only for the person's own
/// captures).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum CaptureMode {
    /// The asking app's own window (the default for an app's ask).
    OwnWindow,
    Screen,
    Area,
}

/// An app's one request on a connection: show the overlay.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ToCapture {
    Ask { mode: CaptureMode },
}

/// forum-wm's one answer. The picture itself comes on the app's document
/// channel, from portcullisd.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum FromCapture {
    /// The person pressed Take; the picture is on its way.
    Taken { width: u32, height: u32 },
    /// The person cancelled, or didn't answer in time.
    Cancelled,
    /// Not asked: why, in words for the app to show.
    Denied { message: String },
    /// For a workspace's `screenshot` command (screenshot.md §6), which
    /// has no document channel: the person pressed Take, and the picture
    /// is the one descriptor sent with this frame, a sealed memfd of
    /// `width` x `height` BGRA rows. Never sent to an app.
    Picture { width: u32, height: u32 },
}

/// The registry ids a workspace's uid is registered under
/// (`workspace/<name>`; `/` is in no app id).
pub const WORKSPACE_PREFIX: &str = "workspace/";

// ── status items (docs/spec/forum-status-items.md) ──────────────────────────

/// The status-item socket inside a jail (`status-item`; forum-wm serves it).
pub const JAILED_STATUS_SOCKET: &str = "/atrium/sockets/forum-status/forum-status.sock";
/// Dev fallback when running bare.
pub const DEV_STATUS_SOCKET: &str = "/tmp/forum-status.sock";
/// Most entries in a status menu.
pub const STATUS_MAX_ENTRIES: usize = 32;
/// Longest label or tooltip, in characters (longer ones are cut).
pub const STATUS_MAX_LABEL: usize = 64;
/// Most top-level menus an app may publish to `forum-bar`.
pub const APP_MENU_MAX_MENUS: usize = 8;
/// Most items per top-level menu in `AppMenuSection`.
pub const APP_MENU_MAX_ITEMS: usize = 32;
/// Longest top-level menu or app title in `forum-bar`.
pub const APP_MENU_MAX_TITLE: usize = 24;

/// Sanitize a single-line bar title: strip control characters and cap length.
pub fn sanitize_bar_title(s: &str, max_chars: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(max_chars).collect()
}

/// One top-level menu in a focused app's menu bar (`File`, `Edit`, …).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppMenuSection {
    pub title: String,
    pub items: Vec<StatusEntry>,
}

impl AppMenuSection {
    /// Enforce bounds and strip control characters on title and entries.
    pub fn bounded(self) -> Self {
        Self {
            title: sanitize_bar_title(&self.title, APP_MENU_MAX_TITLE),
            items: self.items.into_iter().take(APP_MENU_MAX_ITEMS).map(StatusEntry::bounded).collect(),
        }
    }
}

/// Focused app's bar menus as reported by `forum-wm` to `forum-bar`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppMenuBar {
    /// Authoritative launch-registry id (from `forum-wm`, never app-claimed).
    pub app_id: String,
    pub app_name: String,
    pub menus: Vec<AppMenuSection>,
    pub generation: u64,
}

/// `$FORUM_STATUS_SOCKET` → the in-jail path (if mounted) → the dev fallback.
pub fn status_socket_path() -> std::path::PathBuf {
    if let Ok(s) = std::env::var("FORUM_STATUS_SOCKET") {
        return std::path::PathBuf::from(s);
    }
    if std::path::Path::new("/atrium/sockets/forum-status").is_dir() {
        return std::path::PathBuf::from(JAILED_STATUS_SOCKET);
    }
    std::path::PathBuf::from(DEV_STATUS_SOCKET)
}

/// One entry of a status menu, as the app describes it and the bar draws it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum StatusEntry {
    Action { label: String, enabled: bool },
    Check { label: String, on: bool, enabled: bool },
    Radio { label: String, on: bool, enabled: bool },
    /// 0 to 1.
    Slider { label: String, value: f32 },
    Separator,
}

impl StatusEntry {
    /// Within the limits: labels cut, a slider's value in 0..=1 (NaN: 0).
    pub fn bounded(self) -> StatusEntry {
        let cut = |s: String| cut(s, STATUS_MAX_LABEL);
        match self {
            StatusEntry::Action { label, enabled } => StatusEntry::Action { label: cut(label), enabled },
            StatusEntry::Check { label, on, enabled } => StatusEntry::Check { label: cut(label), on, enabled },
            StatusEntry::Radio { label, on, enabled } => StatusEntry::Radio { label: cut(label), on, enabled },
            StatusEntry::Slider { label, value } => {
                StatusEntry::Slider { label: cut(label), value: if value.is_nan() { 0.0 } else { value.clamp(0.0, 1.0) } }
            }
            StatusEntry::Separator => StatusEntry::Separator,
        }
    }
}

/// The largest vector icon, bytes.
pub const STATUS_MAX_SVG: usize = 8192;

/// `svg` if it is within the limits (ASCII, `STATUS_MAX_SVG` bytes).
pub fn status_svg(svg: Option<String>) -> Option<String> {
    svg.filter(|s| s.len() <= STATUS_MAX_SVG && s.is_ascii())
}

/// Most nodes in a status panel, counting those inside groups and rows.
pub const STATUS_MAX_NODES: usize = 64;
/// Deepest nesting of groups, rows and columns.
pub const STATUS_MAX_DEPTH: usize = 4;
/// Longest text (a paragraph), in characters.
pub const STATUS_MAX_TEXT: usize = 512;
/// Most options in a choice.
pub const STATUS_MAX_OPTIONS: usize = 8;
/// A panel's width range, px (the bar keeps it on screen).
pub const STATUS_PANEL_MIN_W: u16 = 200;
pub const STATUS_PANEL_MAX_W: u16 = 400;
/// The tallest panel, px; nodes past it are not drawn.
pub const STATUS_PANEL_MAX_H: u16 = 560;
/// The shortest panel an app draws itself, px.
pub const STATUS_DRAWN_MIN_H: u16 = 40;

/// What hangs from a status item's icon: a menu, a panel the app
/// describes and the bar lays out and draws (forum-status-items.md §2-3),
/// or a panel of `width` x `height` the app draws itself in a pop-up the
/// bar grants it (§4; frescod labels it with the app's name).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum StatusContent {
    Menu(Vec<StatusEntry>),
    Panel(StatusPanel),
    Drawn { width: u16, height: u16 },
}

/// A described panel: its width (px, `STATUS_PANEL_MIN_W..=MAX_W`) and its
/// nodes top to bottom. The height follows the content.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StatusPanel {
    pub width: u16,
    pub nodes: Vec<StatusNode>,
}

/// How a run of text is set.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum StatusText {
    #[default]
    Body,
    /// Quieter, for detail under a line.
    Secondary,
    /// Small and quiet: a footnote, a timestamp.
    Caption,
    /// Monospaced: an address, a key.
    Mono,
}

/// One node of a status panel. Controls carry an `id` the app chooses;
/// what the user does to one comes back as `FromStatus::Changed { id, .. }`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum StatusNode {
    /// A title line.
    Heading { text: String },
    /// Text, wrapped to the width (`\n` breaks a line).
    Text { text: String, style: StatusText },
    /// A framed section, titled unless `title` is empty.
    Group { title: String, children: Vec<StatusNode> },
    /// Side by side, sharing the width equally.
    Row { children: Vec<StatusNode> },
    /// One under another (a cell of a row).
    Column { children: Vec<StatusNode> },
    Separator,
    /// A switch with its label → `On(bool)`.
    Toggle { id: u32, label: String, on: bool, enabled: bool },
    /// A check box with its label → `On(bool)`.
    Check { id: u32, label: String, on: bool, enabled: bool },
    /// A label over a slider, 0 to 1 → `Level(f32)`, while dragging.
    Slider { id: u32, label: String, value: f32, enabled: bool },
    /// One of `options`: a list of radio buttons, or a segmented control
    /// → `Chosen(index)`.
    Choice { id: u32, options: Vec<String>, selected: u32, segmented: bool, enabled: bool },
    /// → `Pressed`.
    Button { id: u32, label: String, primary: bool, enabled: bool },
    /// A label over a progress bar, 0 to 1.
    Progress { label: String, value: f32 },
    /// A label over a one-line text field showing `value` → `Text(..)` on
    /// Enter. Never a secret: no field in the bar is obscured, and the
    /// bar's surfaces never ask for passwords (fresco-popups.md §2).
    TextField { id: u32, label: String, placeholder: String, value: String, enabled: bool },
}

/// What the user did to a panel control.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum StatusValue {
    Pressed,
    On(bool),
    Level(f32),
    Chosen(u32),
    /// A text field's text, on Enter (at most `STATUS_MAX_TEXT` characters).
    Text(String),
}

fn unit(v: f32) -> f32 {
    if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) }
}

fn cut(s: String, n: usize) -> String {
    if s.chars().count() <= n { s } else { s.chars().take(n).collect() }
}

impl StatusPanel {
    /// Within the limits: the width in range, at most `STATUS_MAX_NODES`
    /// nodes and `STATUS_MAX_DEPTH` levels (the rest dropped), texts and
    /// labels cut, values in range.
    pub fn bounded(self) -> StatusPanel {
        let mut budget = STATUS_MAX_NODES;
        StatusPanel {
            width: self.width.clamp(STATUS_PANEL_MIN_W, STATUS_PANEL_MAX_W),
            nodes: bound_nodes(self.nodes, 1, &mut budget),
        }
    }

    /// The control `id`, depth first.
    pub fn control(&self, id: u32) -> Option<&StatusNode> {
        fn find(nodes: &[StatusNode], id: u32) -> Option<&StatusNode> {
            nodes.iter().find_map(|n| match n {
                StatusNode::Group { children, .. } | StatusNode::Row { children } | StatusNode::Column { children } => find(children, id),
                StatusNode::Toggle { id: i, .. }
                | StatusNode::Check { id: i, .. }
                | StatusNode::Slider { id: i, .. }
                | StatusNode::Choice { id: i, .. }
                | StatusNode::Button { id: i, .. }
                | StatusNode::TextField { id: i, .. } if *i == id => Some(n),
                _ => None,
            })
        }
        find(&self.nodes, id)
    }

    /// `value` for control `id`, if that control takes it and is enabled
    /// (a level clamped to 0..=1).
    pub fn accepts(&self, id: u32, value: StatusValue) -> Option<StatusValue> {
        match (self.control(id)?, value) {
            (StatusNode::Toggle { enabled: true, .. } | StatusNode::Check { enabled: true, .. }, StatusValue::On(b)) => Some(StatusValue::On(b)),
            (StatusNode::Slider { enabled: true, .. }, StatusValue::Level(v)) if v.is_finite() => Some(StatusValue::Level(unit(v))),
            (StatusNode::Choice { enabled: true, options, .. }, StatusValue::Chosen(i)) if (i as usize) < options.len() => Some(StatusValue::Chosen(i)),
            (StatusNode::Button { enabled: true, .. }, StatusValue::Pressed) => Some(StatusValue::Pressed),
            (StatusNode::TextField { enabled: true, .. }, StatusValue::Text(t)) => Some(StatusValue::Text(cut(t, STATUS_MAX_TEXT))),
            _ => None,
        }
    }
}

fn bound_nodes(nodes: Vec<StatusNode>, depth: usize, budget: &mut usize) -> Vec<StatusNode> {
    let mut out = Vec::new();
    for n in nodes {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        let label = |s: String| cut(s, STATUS_MAX_LABEL);
        let n = match n {
            StatusNode::Group { .. } | StatusNode::Row { .. } | StatusNode::Column { .. } if depth >= STATUS_MAX_DEPTH => continue,
            StatusNode::Group { title, children } => StatusNode::Group { title: label(title), children: bound_nodes(children, depth + 1, budget) },
            StatusNode::Row { children } => StatusNode::Row { children: bound_nodes(children, depth + 1, budget) },
            StatusNode::Column { children } => StatusNode::Column { children: bound_nodes(children, depth + 1, budget) },
            StatusNode::Heading { text } => StatusNode::Heading { text: label(text) },
            StatusNode::Text { text, style } => StatusNode::Text { text: cut(text, STATUS_MAX_TEXT), style },
            StatusNode::Separator => StatusNode::Separator,
            StatusNode::Toggle { id, label: l, on, enabled } => StatusNode::Toggle { id, label: label(l), on, enabled },
            StatusNode::Check { id, label: l, on, enabled } => StatusNode::Check { id, label: label(l), on, enabled },
            StatusNode::Slider { id, label: l, value, enabled } => StatusNode::Slider { id, label: label(l), value: unit(value), enabled },
            StatusNode::Choice { id, options, selected, segmented, enabled } => {
                let options: Vec<String> = options.into_iter().take(STATUS_MAX_OPTIONS).map(label).collect();
                let selected = selected.min(options.len().saturating_sub(1) as u32);
                StatusNode::Choice { id, options, selected, segmented, enabled }
            }
            StatusNode::Button { id, label: l, primary, enabled } => StatusNode::Button { id, label: label(l), primary, enabled },
            StatusNode::Progress { label: l, value } => StatusNode::Progress { label: label(l), value: unit(value) },
            StatusNode::TextField { id, label: l, placeholder, value, enabled } => {
                StatusNode::TextField { id, label: label(l), placeholder: label(placeholder), value: cut(value, STATUS_MAX_TEXT), enabled }
            }
        };
        out.push(n);
    }
    out
}

impl StatusContent {
    /// Within the limits (see [`StatusEntry::bounded`], [`StatusPanel::bounded`]).
    pub fn bounded(self) -> StatusContent {
        match self {
            StatusContent::Menu(m) => StatusContent::Menu(m.into_iter().take(STATUS_MAX_ENTRIES).map(StatusEntry::bounded).collect()),
            StatusContent::Panel(p) => StatusContent::Panel(p.bounded()),
            StatusContent::Drawn { width, height } => StatusContent::Drawn {
                width: width.clamp(STATUS_PANEL_MIN_W, STATUS_PANEL_MAX_W),
                height: height.clamp(STATUS_DRAWN_MIN_H, STATUS_PANEL_MAX_H),
            },
        }
    }
}

/// App → forum-wm on the status socket.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ToStatus {
    /// Put (or replace) this app's item: a Phosphor glyph, a tooltip, and
    /// the menu or panel that hangs from it.
    /// `svg`: a vector icon from the app's bundle (stroke paths and
    /// circles in a 0..24 viewBox, as the dock's icons), drawn by the bar
    /// in place of `glyph`; ASCII, at most `STATUS_MAX_SVG` bytes.
    /// `tint`: the app's colour (sRGB), which its icon lights in while
    /// its menu or panel is open; the bar darkens it as far as the icon
    /// needs to stay readable.
    Set { glyph: char, svg: Option<String>, tint: Option<[u8; 3]>, tooltip: String, content: StatusContent },
    Remove,
    /// Publish (or replace) this app's top-level menus shown when focused in `forum-bar`.
    SetAppMenu { app_name: String, menus: Vec<AppMenuSection> },
    /// Remove this app's published menu bar entries.
    ClearAppMenu,
}

/// forum-wm → app on the status socket: what the user did.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum FromStatus {
    /// Menu entry `index` was picked.
    Picked { index: u32 },
    /// Focused app bar menu `menu`, entry `index` was picked.
    AppMenuPicked { menu: u32, index: u32 },
    /// Menu slider `index` moved.
    Slid { index: u32, value: f32 },
    /// Panel control `id` was worked.
    Changed { id: u32, value: StatusValue },
    /// The user opened the app's own panel: claim the pop-up with `token`
    /// (`OP_POPUP_CLAIM`, at most `width` x `height`) within
    /// `fresco_protocol::POPUP_GRANT_TTL_MS`, and draw in it.
    OpenPanel { token: [u8; 16], width: u16, height: u16 },
    /// Refused (no `status-item`, or unregistered); the socket closes.
    Denied { message: String },
}

/// A status item as the bar draws it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StatusItem {
    /// The app's id, from the launch registry (never one the app gave).
    pub app_id: String,
    pub glyph: char,
    /// The app's vector icon (see `ToStatus::Set`), when it sent one that
    /// is within the limits.
    pub svg: Option<String>,
    pub tooltip: String,
    /// The app's colour (see `ToStatus::Set`).
    pub tint: Option<[u8; 3]>,
    pub content: StatusContent,
    /// Bumped on each change, so the bar redraws only then.
    pub generation: u64,
}

/// A gamepad as the controller menu shows it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PadInfo {
    pub pad: WmPad,
    /// The app holding it exclusively (its registry id, or its window's
    /// owner as frescod reports it); empty when nobody holds it.
    pub held_by_app: String,
}

/// A corner of the work area, for picture-in-picture.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    #[default]
    BottomRight,
}

/// A span group as the core reports it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SpanGroupInfo {
    /// Monitors (identities), in order.
    pub members: Vec<u64>,
    /// Hidden pixels between neighbours.
    pub gap: u32,
    /// Or, when not 0, millimetres between neighbouring pictures (the two
    /// bezels as a ruler measures them), in place of `gap`.
    pub gap_mm: u32,
}

/// The core's answer to an `Intent`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Reply {
    /// The session's surfaces + the currently-focused one (answer to `ListSurfaces`).
    Surfaces { surfaces: Vec<WmSurfaceInfo>, focus: u32 },
    /// The intent was carried out (answer to `Focus`).
    Ack,
    /// The intent failed or was refused.
    Err { message: String },
    /// The monitor's modes and the lit one's index (`u32::MAX` if none or no
    /// monitor) — answer to `ListDisplayModes`.
    DisplayModes { modes: Vec<WmDisplayMode>, current: u32 },
    /// The monitors and where they sit — answer to `ListOutputs`.
    Outputs { outputs: Vec<WmOutput> },
    /// This set's span groups, the window spanning one now (0: none), and
    /// the apps that don't span — answer to `ListSpanGroups`.
    SpanGroups { groups: Vec<SpanGroupInfo>, spanning: u32, no_span: Vec<String> },
    /// Every gamepad — answer to `ListPads`.
    Pads { pads: Vec<PadInfo> },
    /// The apps' bar items, in the order they were added — answer to
    /// `ListStatusItems`.
    StatusItems { items: Vec<StatusItem> },
    /// The system appearance — answer to `GetAppearance`. `text_size_milli`
    /// is one of `fresco_protocol::TEXT_SIZES` (1000 when never set).
    Appearance { dark: bool, text_size_milli: u32 },
    /// Relative dock height percentage — answer to `GetDockSize`.
    DockSize { pct: u32 },
    /// Dock visibility mode — answer to `GetDockMode`.
    DockMode { mode: DockMode },
    /// Focused application's menu bar — answer to `GetAppMenu`.
    AppMenu { menu: Option<AppMenuBar> },
    /// Game Mode lease state — answer to `GameMode`.
    GameMode { active: bool, manual: bool, surface_id: u32, output_id: u32 },
}

/// Encode a message for the wire.
pub fn encode<T: Serialize>(v: &T) -> Result<Vec<u8>, postcard::Error> {
    postcard::to_allocvec(v)
}

/// Decode a message from the wire, rejecting frames over [`MAX_FRAME`] or trailing bytes.
pub fn decode<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, postcard::Error> {
    if bytes.len() > MAX_FRAME {
        return Err(postcard::Error::DeserializeBadEncoding);
    }
    let (val, rest) = postcard::take_from_bytes(bytes)?;
    if !rest.is_empty() {
        return Err(postcard::Error::DeserializeBadEncoding);
    }
    Ok(val)
}

// ── framing + the request/serve helpers (the actual socket I/O) ──────────────

use std::io::{self, Read, Write};

/// Validate a frame length against [`MAX_FRAME`] before writing.
pub(crate) const fn check_frame_len(len: usize) -> Option<[u8; 4]> {
    if len > MAX_FRAME {
        None
    } else {
        Some((len as u32).to_le_bytes())
    }
}

/// Validate and decode a 4-byte little-endian frame length prefix against [`MAX_FRAME`].
pub(crate) const fn decode_frame_len(len: [u8; 4]) -> Option<usize> {
    let n = u32::from_le_bytes(len) as usize;
    if n > MAX_FRAME {
        None
    } else {
        Some(n)
    }
}

/// Write one length-prefixed (u32 LE) frame of at most [`MAX_FRAME`] bytes.
/// postcard isn't self-delimiting over a stream, so each message carries its length.
pub fn write_frame<W: Write>(w: &mut W, bytes: &[u8]) -> io::Result<()> {
    let hdr = check_frame_len(bytes.len())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "forum-ctl frame exceeds MAX_FRAME"))?;
    w.write_all(&hdr)?;
    w.write_all(bytes)?;
    w.flush()
}

/// The largest frame either side reads. Intents and replies are small
/// (lists of surfaces, outputs, status nodes already bounded by
/// `bound_nodes`); the cap stops a peer's length prefix from making the
/// window manager allocate up to 4 GiB.
pub const MAX_FRAME: usize = 1 << 20;

/// Read one length-prefixed frame of at most [`MAX_FRAME`] bytes.
pub fn read_frame<R: Read>(r: &mut R) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let n = decode_frame_len(len)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "forum-ctl frame exceeds MAX_FRAME"))?;
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

/// Chrome side: connect to the core's forum-ctl socket, send one `Intent`, read the
/// `Reply`. One intent per connection keeps the wire trivially framed and stateless.
pub fn request<P: AsRef<std::path::Path>>(socket: P, intent: &Intent) -> io::Result<Reply> {
    let mut s = std::os::unix::net::UnixStream::connect(socket)?;
    let bytes = encode(intent).map_err(io::Error::other)?;
    write_frame(&mut s, &bytes)?;
    let reply_bytes = read_frame(&mut s)?;
    decode(&reply_bytes).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intents_round_trip() {
        for i in [Intent::ListSurfaces, Intent::Focus { surface_id: 7 }, Intent::ListDisplayModes,
                  Intent::SetDisplayMode { width: 2560, height: 1440, refresh_mhz: 59951 },
                  Intent::ListOutputs, Intent::MoveToNextMonitor,
                  Intent::SetOutputUiSize { output: 2, ui_size_milli: 1250 },
                  Intent::MirrorOutput { output: 1, of: Some(0) }, Intent::MirrorOutput { output: 1, of: None },
                  Intent::PlaceOutput { output: 1, side: "left-of".parse().unwrap(), of: 0 },
                  Intent::GetDockSize, Intent::SetDockSize { pct: 12 },
                  Intent::GetDockMode, Intent::SetDockMode { mode: DockMode::Always },
                  Intent::DockOverlay { surface_id: 4, w_pt: 337, h_pt: 62, margin_pt: 11 },
                  Intent::DockReveal { show: true },
                  Intent::GetAppMenu, Intent::PickAppMenu { app_id: "org.atrium.write".into(), menu: 0, index: 1 },
                  Intent::GameMode { action: GameModeCommand::Toggle },
                  Intent::GameMode { action: GameModeCommand::Status }] {
            let b = encode(&i).unwrap();
            assert_eq!(decode::<Intent>(&b).unwrap(), i);
        }
    }

    #[test]
    fn app_menu_bounds_strip_control_chars_and_cap_counts() {
        let sec = AppMenuSection {
            title: "Fi\x1ble\n\t".to_string() + &"x".repeat(40),
            items: (0..50).map(|i| StatusEntry::Action { label: format!("Item {i}"), enabled: true }).collect(),
        }.bounded();
        assert!(!sec.title.chars().any(|c| c.is_control()));
        assert_eq!(sec.title.chars().count(), APP_MENU_MAX_TITLE);
        assert_eq!(sec.items.len(), APP_MENU_MAX_ITEMS);

        let bar = AppMenuBar {
            app_id: "org.atrium.write".into(),
            app_name: "Write".into(),
            menus: vec![sec],
            generation: 7,
        };
        let r = Reply::AppMenu { menu: Some(bar) };
        assert_eq!(decode::<Reply>(&encode(&r).unwrap()).unwrap(), r);
    }

    #[test]
    fn replies_round_trip() {
        let r = Reply::Surfaces { surfaces: Vec::new(), focus: 3 };
        assert_eq!(decode::<Reply>(&encode(&r).unwrap()).unwrap(), r);
        let gm = Reply::GameMode { active: true, manual: true, surface_id: 5, output_id: 1 };
        assert_eq!(decode::<Reply>(&encode(&gm).unwrap()).unwrap(), gm);
        assert_eq!(decode::<Reply>(&encode(&Reply::Ack).unwrap()).unwrap(), Reply::Ack);
        let m = WmDisplayMode { width: 1920, height: 1080, refresh_mhz: 60000, preferred: true };
        let r = Reply::DisplayModes { modes: vec![m], current: 0 };
        assert_eq!(decode::<Reply>(&encode(&r).unwrap()).unwrap(), r);
    }

    #[test]
    fn the_settings_socket_takes_only_settings() {
        assert!(settings_intent(&Intent::SetTextSize { text_size_milli: 1300 }));
        assert!(settings_intent(&Intent::GetAppearance));
        assert!(settings_intent(&Intent::GetDockSize));
        assert!(settings_intent(&Intent::SetDockSize { pct: 12 }));
        assert!(settings_intent(&Intent::GetDockMode));
        assert!(settings_intent(&Intent::SetDockMode { mode: DockMode::AutoHide }));
        assert!(settings_intent(&Intent::SetOutputUiSize { output: 0, ui_size_milli: 1250 }));
        for i in [Intent::ListSurfaces, Intent::Focus { surface_id: 1 }, Intent::ReserveTop { pt: 30 },
                  Intent::ReserveBottom { pt: 200 }, Intent::DockOverlay { surface_id: 2, w_pt: 300, h_pt: 62, margin_pt: 11 },
                  Intent::DockReveal { show: true }, Intent::TakeBackPad { device_id: 0 }, Intent::WaitAppsKey,
                  Intent::ToggleZoom, Intent::MoveToNextMonitor,
                  Intent::GameMode { action: GameModeCommand::Toggle }] {
            assert!(!settings_intent(&i), "{i:?}");
        }
        let r = Reply::Appearance { dark: true, text_size_milli: 1300 };
        assert_eq!(decode::<Reply>(&encode(&r).unwrap()).unwrap(), r);
        let d = Reply::DockSize { pct: 15 };
        assert_eq!(decode::<Reply>(&encode(&d).unwrap()).unwrap(), d);
        let dm = Reply::DockMode { mode: DockMode::Always };
        assert_eq!(decode::<Reply>(&encode(&dm).unwrap()).unwrap(), dm);
    }

    #[test]
    fn oversized_frames_are_refused_before_allocating() {
        let mut ok = Vec::new();
        write_frame(&mut ok, b"abc").unwrap();
        assert_eq!(read_frame(&mut &ok[..]).unwrap(), b"abc");
        let huge = u32::MAX.to_le_bytes();
        let e = read_frame(&mut &huge[..]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        let edge = ((MAX_FRAME + 1) as u32).to_le_bytes();
        assert_eq!(read_frame(&mut &edge[..]).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn write_frame_refuses_oversized_payload() {
        let oversized = vec![0u8; MAX_FRAME + 1];
        let mut out = Vec::new();
        let err = write_frame(&mut out, &oversized).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(out.is_empty());

        let at_limit = vec![0x5Au8; MAX_FRAME];
        write_frame(&mut out, &at_limit).unwrap();
        assert_eq!(read_frame(&mut &out[..]).unwrap(), at_limit);
    }

    #[test]
    fn decode_rejects_trailing_bytes_and_oversized_buffer() {
        let mut bytes = encode(&Intent::ListSurfaces).unwrap();
        bytes.push(0x99);
        assert!(decode::<Intent>(&bytes).is_err());

        let huge = vec![0u8; MAX_FRAME + 1];
        assert!(decode::<Intent>(&huge).is_err());
    }

    #[test]
    fn status_panel_bounded_enforces_depth_nodes_width_and_f32_bounds() {
        let deep = StatusPanel {
            width: 50,
            nodes: vec![StatusNode::Group {
                title: "L1".into(),
                children: vec![StatusNode::Row {
                    children: vec![StatusNode::Column {
                        children: vec![
                            StatusNode::Group {
                                title: "DroppedL4".into(),
                                children: vec![StatusNode::Separator],
                            },
                            StatusNode::Slider {
                                id: 7,
                                label: "Vol".into(),
                                value: f32::NAN,
                                enabled: true,
                            },
                            StatusNode::Choice {
                                id: 8,
                                options: (0..12).map(|i| format!("Opt {i}")).collect(),
                                selected: 99,
                                segmented: false,
                                enabled: true,
                            },
                        ],
                    }],
                }],
            }],
        }
        .bounded();
        assert_eq!(deep.width, STATUS_PANEL_MIN_W);
        assert!(deep.control(7).is_some());
        if let Some(StatusNode::Slider { value, .. }) = deep.control(7) {
            assert_eq!(*value, 0.0);
        } else {
            panic!("expected slider 7");
        }
        if let Some(StatusNode::Choice { options, selected, .. }) = deep.control(8) {
            assert_eq!(options.len(), STATUS_MAX_OPTIONS);
            assert_eq!(*selected as usize, STATUS_MAX_OPTIONS - 1);
        } else {
            panic!("expected choice 8");
        }
        assert!(deep.accepts(7, StatusValue::Level(f32::NAN)).is_none());
        assert_eq!(deep.accepts(7, StatusValue::Level(2.5)), Some(StatusValue::Level(1.0)));
        assert!(deep.accepts(8, StatusValue::Chosen(STATUS_MAX_OPTIONS as u32)).is_none());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_frame_len_cap_enforced() {
        let len_bytes: [u8; 4] = kani::any();
        let n = u32::from_le_bytes(len_bytes) as usize;
        match decode_frame_len(len_bytes) {
            Some(v) => {
                assert_eq!(v, n);
                assert!(v <= MAX_FRAME);
                assert_eq!(check_frame_len(v), Some(len_bytes));
            }
            None => {
                assert!(n > MAX_FRAME);
            }
        }

        let raw_len: usize = kani::any();
        match check_frame_len(raw_len) {
            Some(hdr) => {
                assert!(raw_len <= MAX_FRAME);
                assert_eq!(decode_frame_len(hdr), Some(raw_len));
            }
            None => {
                assert!(raw_len > MAX_FRAME);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_read_frame_rejects_oversized_length_prefix() {
        let len_bytes: [u8; 4] = kani::any();
        let n = u32::from_le_bytes(len_bytes) as usize;
        kani::assume(n > MAX_FRAME);
        let mut r: &[u8] = &len_bytes;
        match read_frame(&mut r) {
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::InvalidData),
            Ok(_) => panic!("oversized length prefix must fail"),
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_write_frame_bounded() {
        let payload: [u8; 4] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= payload.len());
        let mut wire = Vec::new();
        let Ok(()) = write_frame(&mut wire, &payload[..len]) else {
            panic!("small frame writes");
        };
        assert_eq!(wire.len(), 4 + len);
        let hdr = [wire[0], wire[1], wire[2], wire[3]];
        assert_eq!(decode_frame_len(hdr), Some(len));
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_read_frame_bounded_and_truncated() {
        let buf: [u8; 6] = kani::any();
        let total: usize = kani::any();
        kani::assume(total <= buf.len());
        if total >= 4 {
            let declared = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
            kani::assume(declared <= 2);
            let mut r = &buf[..total];
            match read_frame(&mut r) {
                Ok(got) => {
                    assert_eq!(got.len(), declared);
                    assert!(4 + declared <= total);
                }
                Err(_) => {
                    assert!(4 + declared > total);
                }
            }
        } else {
            let mut r = &buf[..total];
            assert!(read_frame(&mut r).is_err());
        }
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn prove_decode_wire_types_no_panic_and_trailing_rejected() {
        let buf: [u8; 6] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let _ = decode::<Side>(&buf[..len]);
        let _ = decode::<GameModeCommand>(&buf[..len]);
        let _ = decode::<DockMode>(&buf[..len]);
        let _ = decode::<Corner>(&buf[..len]);

        let cmd = match kani::any::<u8>() % 4 {
            0 => GameModeCommand::Toggle,
            1 => GameModeCommand::On,
            2 => GameModeCommand::Off,
            _ => GameModeCommand::Status,
        };
        let Ok(mut enc) = encode(&cmd) else {
            panic!("GameModeCommand encodes");
        };
        let Ok(back) = decode::<GameModeCommand>(&enc) else {
            panic!("GameModeCommand decodes");
        };
        assert_eq!(back, cmd);
        enc.push(kani::any());
        assert!(decode::<GameModeCommand>(&enc).is_err());
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_intent_settings_partition_and_bounds() {
        let intent = match kani::any::<u8>() % 12 {
            0 => Intent::ListSurfaces,
            1 => Intent::Focus { surface_id: kani::any() },
            2 => Intent::ListDisplayModes,
            3 => Intent::SetDisplayMode {
                width: kani::any(),
                height: kani::any(),
                refresh_mhz: kani::any(),
            },
            4 => Intent::ListOutputs,
            5 => Intent::SetOutputUiSize {
                output: kani::any(),
                ui_size_milli: kani::any(),
            },
            6 => Intent::SetAppearance { dark: kani::any() },
            7 => Intent::SetTextSize { text_size_milli: kani::any() },
            8 => Intent::GetAppearance,
            9 => Intent::ReserveBottom { pt: kani::any() },
            10 => Intent::ReserveTop { pt: kani::any() },
            _ => Intent::GameMode {
                action: if kani::any() {
                    GameModeCommand::Toggle
                } else {
                    GameModeCommand::Status
                },
            },
        };
        let is_priv_wm = matches!(
            intent,
            Intent::ListSurfaces
                | Intent::Focus { .. }
                | Intent::ReserveBottom { .. }
                | Intent::ReserveTop { .. }
                | Intent::GameMode { .. }
        );
        assert_eq!(!settings_intent(&intent), is_priv_wm);
    }

    #[kani::proof]
    #[kani::unwind(3)]
    fn prove_status_bounds_and_accepts_invariants() {
        let raw_val: f32 = kani::any();
        let u = unit(raw_val);
        assert!(!u.is_nan() && (0.0..=1.0).contains(&u));

        let drawn = StatusContent::Drawn {
            width: kani::any(),
            height: kani::any(),
        }
        .bounded();
        if let StatusContent::Drawn { width, height } = drawn {
            assert!((STATUS_PANEL_MIN_W..=STATUS_PANEL_MAX_W).contains(&width));
            assert!((STATUS_DRAWN_MIN_H..=STATUS_PANEL_MAX_H).contains(&height));
        }

        let sep = StatusEntry::Separator.bounded();
        assert_eq!(sep, StatusEntry::Separator);

        let w: u16 = kani::any();
        let clamped_w = w.clamp(STATUS_PANEL_MIN_W, STATUS_PANEL_MAX_W);
        assert!((STATUS_PANEL_MIN_W..=STATUS_PANEL_MAX_W).contains(&clamped_w));
    }
}
