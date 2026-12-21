//! Workspaces, the app (docs/spec/homes.md §5): the person's workspaces in a
//! list, one shown at a time with what can be done to it — open its
//! terminal, stop it, change its network and what it uses, delete it — and
//! a form for a new one. Everything is asked of portcullisd by the binary
//! (`main.rs`); this is the model and the drawing.
//!
//! Chrome follows the Atrium Signature standard (`docs/design/atrium-visual-language.md`
//! §17): `38 px` `HeaderBar` with `AppMark`, quick actions, centered
//! `Overview | Network | Run` `CapsuleTabs`, `Search…` Command Palette pill,
//! and at most one solid `accent_fill` CTA per window; `28 px` `StatusBar`;
//! and universal `Ctrl+Shift+P` `CommandPalette`.
//!
//! Sizes: layout in `em` (grows with the text size).

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use atrium_chrome::{
    palette_trigger_hit, truncate_to_width, AppMark, CapsuleTab, CommandPalette,
    CommandPaletteState, HeaderBar, PaletteEntry, PrimaryCta, QuickAccessBar, QuickAction,
    StatusBar, HEADER_BAR_H, STATUS_BAR_H,
};
use pergola::geom::Rect;
use pergola::node::Node;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, radius, space, stroke, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{phosphor, Button, Check, Checkbox, Segmented, TextField};
use pergola::{Color, Event, Mutable, TextStyle};
use portcullis_ipc::{Toolchain, WorkspaceInfo};

pub fn em(pt: f32) -> f32 {
    pergola::theme::size::em(pt)
}

pub const SCRATCH: &str = "scratch";
/// Default window dimensions (`1280×720`, responsive cleanly down to `900×600`).
pub const DEFAULT_WINDOW_SIZE: (u32, u32) = (1280, 720);
/// The network choices, as the record names them and as shown.
pub const NETWORKS: [(&str, &str); 3] = [
    ("outbound", "Outbound"),
    ("registries", "Registries"),
    ("none", "None"),
];

pub const TAB_OVERVIEW: usize = 0;
pub const TAB_NETWORK: usize = 1;
pub const TAB_RUN: usize = 2;
/// Labels of the centered `HeaderBar` `CapsuleTabs`.
pub const DETAIL_TABS: [&str; 3] = ["Overview", "Network", "Run"];

/// What a press or a click asked for; the loop carries it out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    Select(String),
    NewForm,
    CancelNew,
    /// Make the one in the form, then open its terminal on the same press.
    Create([u8; 16]),
    Open(String, [u8; 16]),
    Stop(String),
    SetNetwork(String, String),
    /// Use, or stop using, the second from the first.
    ToggleUse(String, String),
    AskDelete,
    CancelDelete,
    Delete(String, [u8; 16]),
    /// Run what the workspace built in a project folder of its `work`
    /// (homes.md §5.3): installed as a dev app and started.
    Run(String, [u8; 16]),
    /// The form, to copy this one (homes.md §5.4).
    DuplicateForm(String),
    /// Share compiled objects with linked workspaces, or stop (§5.4, W9).
    ToggleObjects(String),
    /// A `registries` workspace's host list (dev-tools.md §5.2): add the
    /// host typed in the field, take one away, or go back to the defaults.
    AddHost(String),
    RemoveHost(String, String),
    DefaultHosts(String),
    /// Open or close the host list's own page (it doesn't fit beside the rest).
    EditHosts(bool),
    /// Ask portcullisd for a fresh workspace list.
    Refresh,
}

/// What the loop asks portcullisd.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Want {
    List,
    /// Made, then its terminal opened with the same press.
    New {
        name: String,
        toolchain: String,
        network: String,
        activation: [u8; 16],
    },
    Set {
        name: String,
        network: Option<String>,
        uses: Option<Vec<String>>,
        object_cache: Option<bool>,
        hosts: Option<Vec<String>>,
    },
    Stop(String),
    Delete(String, [u8; 16]),
    Open(String, [u8; 16]),
    Run {
        name: String,
        project: String,
        activation: [u8; 16],
    },
    Duplicate {
        from: String,
        to: String,
    },
}

#[derive(Debug, Clone, Default)]
pub struct State {
    pub list: Vec<WorkspaceInfo>,
    pub toolchains: Vec<Toolchain>,
    pub loaded: bool,
    pub selected: Option<String>,
    pub creating: bool,
    /// Index into the available toolchains.
    pub new_tool: usize,
    /// Index into NETWORKS.
    pub new_net: usize,
    pub confirm_delete: bool,
    /// The selected workspace's host list page is open.
    pub editing_hosts: bool,
    /// The form copies this one rather than making a new one.
    pub dup_from: Option<String>,
    /// What is being done now ("Starting scratch…").
    pub busy: Option<String>,
    /// A line at the bottom: (text, is an error).
    pub note: Option<(String, bool)>,
}

/// Zero-allocation byte check for portcullisd workspace naming rules.
#[inline]
pub(crate) fn valid_name_bytes(b: &[u8]) -> bool {
    !b.is_empty()
        && b.len() <= 32
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// portcullisd's rule for a name.
pub fn valid_name(n: &str) -> bool {
    valid_name_bytes(n.as_bytes())
}

/// Zero-allocation byte check for portcullisd registry hostname rules.
#[inline]
pub(crate) fn valid_host_bytes(b: &[u8]) -> bool {
    if b.is_empty() || b.len() > 253 {
        return false;
    }
    if matches!(b[0], b'.' | b'-') || matches!(b[b.len() - 1], b'.' | b'-') {
        return false;
    }
    let mut has_alpha = false;
    let mut prev = b'\0';
    for &c in b {
        if !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'.' || c == b'-') {
            return false;
        }
        if c == b'.' && prev == b'.' {
            return false;
        }
        if (c == b'-' && prev == b'.') || (c == b'.' && prev == b'-') {
            return false;
        }
        if c.is_ascii_lowercase() {
            has_alpha = true;
        }
        prev = c;
    }
    has_alpha
}

/// portcullisd's rule for a host on the list: a plain name, no wildcard, no
/// address.
pub fn valid_host(h: &str) -> bool {
    valid_host_bytes(h.as_bytes())
}

pub fn title(name: &str) -> String {
    if name == SCRATCH {
        "Scratch".into()
    } else {
        name.to_string()
    }
}

pub fn tool_name(id: &str) -> &str {
    match id {
        "c" => "C",
        "shell" => "Shell",
        "rust" => "Rust",
        "python" => "Python",
        "go" => "Go",
        "node" => "Node",
        t => t,
    }
}

fn net_label(net: &str) -> &'static str {
    match net {
        "none" => "No network",
        "registries" => "Registries",
        _ => "Outbound",
    }
}

impl State {
    pub fn available(&self) -> Vec<&Toolchain> {
        self.toolchains.iter().filter(|t| t.available).collect()
    }

    pub fn find(&self, name: &str) -> Option<&WorkspaceInfo> {
        self.list.iter().find(|w| w.name == name)
    }

    pub fn current(&self) -> Option<&WorkspaceInfo> {
        self.selected.as_deref().and_then(|n| self.find(n))
    }

    /// A new list: the selection kept if it is still there, else the first.
    pub fn take_list(&mut self, list: Vec<WorkspaceInfo>, toolchains: Vec<Toolchain>) {
        self.list = list;
        self.toolchains = toolchains;
        self.loaded = true;
        if self.selected.as_deref().and_then(|n| self.find(n)).is_none() {
            self.selected = self.list.first().map(|w| w.name.clone());
            self.confirm_delete = false;
        }
    }

    /// Why the form can't make `name` yet, if it can't.
    pub fn name_problem(&self, name: &str) -> Option<String> {
        let n = name.trim();
        if n.is_empty() {
            Some("Give it a name".into())
        } else if !valid_name(n) {
            Some("Lowercase letters, digits and dashes, up to 32".into())
        } else if self.find(n).is_some() {
            Some(format!("There is a workspace {} already", title(n)))
        } else {
            None
        }
    }

    /// Those using `name` (which keeps it from being deleted).
    pub fn users_of(&self, name: &str) -> Vec<String> {
        self.list
            .iter()
            .filter(|w| w.uses.iter().any(|u| u == name))
            .map(|w| title(&w.name))
            .collect()
    }

    /// `of`'s uses with `other` added or taken away.
    pub fn toggled_uses(&self, of: &str, other: &str) -> Option<Vec<String>> {
        let w = self.find(of)?;
        let mut uses = w.uses.clone();
        if let Some(i) = uses.iter().position(|u| u == other) {
            uses.remove(i);
        } else {
            uses.push(other.to_string());
            uses.sort();
        }
        Some(uses)
    }

    /// What `a` comes to: the state's own part now, and what to ask.
    /// `text` is the form's field: the new name, or the project to Run.
    pub fn act(&mut self, a: Act, text: &str) -> Option<Want> {
        let new_name = text;
        match a {
            Act::Select(n) => {
                self.selected = Some(n);
                self.creating = false;
                self.confirm_delete = false;
                self.editing_hosts = false;
                None
            }
            Act::NewForm => {
                self.dup_from = None;
                self.creating = true;
                self.confirm_delete = false;
                self.new_tool = 0;
                self.new_net = 0;
                None
            }
            Act::CancelNew => {
                self.creating = false;
                self.dup_from = None;
                None
            }
            Act::Create(token) => {
                let name = new_name.trim().to_string();
                if let Some(why) = self.name_problem(&name) {
                    self.note = Some((why, true));
                    return None;
                }
                if let Some(from) = self.dup_from.take() {
                    self.busy = Some(format!("Copying {} as {}…", title(&from), title(&name)));
                    return Some(Want::Duplicate { from, to: name });
                }
                let tool = self
                    .available()
                    .get(self.new_tool)
                    .map(|t| t.id.clone())
                    .unwrap_or_else(|| "c".into());
                self.busy = Some(format!("Making {}…", title(&name)));
                Some(Want::New {
                    name,
                    toolchain: tool,
                    network: NETWORKS[self.new_net.min(NETWORKS.len() - 1)].0.into(),
                    activation: token,
                })
            }
            Act::Open(n, token) => {
                self.busy = Some(format!("Opening {}…", title(&n)));
                Some(Want::Open(n, token))
            }
            Act::Stop(n) => Some(Want::Stop(n)),
            Act::ToggleObjects(n) => {
                let on = self.find(&n)?.object_cache;
                Some(Want::Set {
                    name: n,
                    network: None,
                    uses: None,
                    object_cache: Some(!on),
                    hosts: None,
                })
            }
            Act::SetNetwork(n, net) => (self.find(&n)?.network != net).then(|| Want::Set {
                name: n,
                network: Some(net),
                uses: None,
                object_cache: None,
                hosts: None,
            }),
            Act::ToggleUse(n, other) => {
                let uses = self.toggled_uses(&n, &other)?;
                Some(Want::Set {
                    name: n,
                    network: None,
                    uses: Some(uses),
                    object_cache: None,
                    hosts: None,
                })
            }
            Act::AddHost(n) => {
                let h = text.trim().trim_end_matches('.').to_ascii_lowercase();
                if !valid_host(&h) {
                    self.note = Some((
                        "A host name like crates.io: letters, digits, dots and dashes".into(),
                        true,
                    ));
                    return None;
                }
                let ws = self.find(&n)?;
                if ws.hosts.iter().any(|x| *x == h) {
                    self.note = Some((format!("{h} is on the list already"), false));
                    return None;
                }
                let mut hosts = ws.hosts.clone();
                hosts.push(h);
                Some(Want::Set {
                    name: n,
                    network: None,
                    uses: None,
                    object_cache: None,
                    hosts: Some(hosts),
                })
            }
            Act::RemoveHost(n, h) => {
                let ws = self.find(&n)?;
                let hosts: Vec<String> = ws.hosts.iter().filter(|x| **x != h).cloned().collect();
                if hosts.len() == ws.hosts.len() {
                    return None;
                }
                if hosts.is_empty() {
                    self.note = Some((
                        "The last host can't go: with none, the default registries come back"
                            .into(),
                        true,
                    ));
                    return None;
                }
                Some(Want::Set {
                    name: n,
                    network: None,
                    uses: None,
                    object_cache: None,
                    hosts: Some(hosts),
                })
            }
            Act::EditHosts(on) => {
                self.editing_hosts = on;
                self.confirm_delete = false;
                None
            }
            Act::DefaultHosts(n) => (!self.find(&n)?.hosts_default).then(|| Want::Set {
                name: n,
                network: None,
                uses: None,
                object_cache: None,
                hosts: Some(Vec::new()),
            }),
            Act::AskDelete => {
                self.confirm_delete = true;
                None
            }
            Act::CancelDelete => {
                self.confirm_delete = false;
                None
            }
            Act::Delete(n, token) => {
                self.confirm_delete = false;
                self.busy = Some(format!("Deleting {}…", title(&n)));
                Some(Want::Delete(n, token))
            }
            Act::DuplicateForm(n) => {
                self.creating = true;
                self.confirm_delete = false;
                self.dup_from = Some(n);
                None
            }
            Act::Run(n, token) => {
                let project = text.trim().trim_matches('/').to_string();
                if project.split('/').any(|c| c == "..") {
                    self.note = Some(("A folder inside work".into(), true));
                    return None;
                }
                self.busy = Some(format!(
                    "Running {}…",
                    if project.is_empty() { "work" } else { &project }
                ));
                Some(Want::Run {
                    name: n,
                    project,
                    activation: token,
                })
            }
            Act::Refresh => {
                self.busy = Some("Refreshing workspaces…".into());
                Some(Want::List)
            }
        }
    }
}

pub type Queue = Arc<Mutex<Vec<Act>>>;

/// Reactive chrome state shared between `WorkspacesView` and the window event loop.
#[derive(Clone)]
pub struct WorkspacesChrome {
    pub active_tab: Mutable<usize>,
    pub palette: CommandPaletteState,
}

impl WorkspacesChrome {
    pub fn with_dirty(dirty: Arc<AtomicBool>) -> Self {
        Self {
            active_tab: Mutable::with_dirty(TAB_OVERVIEW, dirty.clone()),
            palette: CommandPaletteState::with_dirty(dirty),
        }
    }
}

/// Commands exposed in the `Ctrl+Shift+P` Command Palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteCmd {
    NewWorkspace,
    Refresh,
    OpenTerminal(String),
    StopWorkspace(String),
    DuplicateWorkspace(String),
    AskDelete,
    SwitchTab(usize),
    EditHosts,
    SelectWorkspace(String),
}

/// Build the deterministic Command Palette entries for the current `State`.
pub fn palette_entries(s: &State) -> Vec<PaletteEntry<PaletteCmd>> {
    let mut entries = vec![
        PaletteEntry::new("New workspace", PaletteCmd::NewWorkspace).category("Workspace"),
        PaletteEntry::new("Refresh workspaces", PaletteCmd::Refresh).category("Workspace"),
    ];
    if let Some(ws) = s.current() {
        let lbl = title(&ws.name);
        entries.push(
            PaletteEntry::new(
                format!("Open terminal — {lbl}"),
                PaletteCmd::OpenTerminal(ws.name.clone()),
            )
            .category("Workspace"),
        );
        if ws.running {
            entries.push(
                PaletteEntry::new(
                    format!("Stop workspace — {lbl}"),
                    PaletteCmd::StopWorkspace(ws.name.clone()),
                )
                .category("Workspace"),
            );
        }
        entries.push(
            PaletteEntry::new(
                format!("Duplicate workspace — {lbl}"),
                PaletteCmd::DuplicateWorkspace(ws.name.clone()),
            )
            .category("Workspace"),
        );
        if s.users_of(&ws.name).is_empty() {
            entries.push(
                PaletteEntry::new(format!("Delete workspace — {lbl}…"), PaletteCmd::AskDelete)
                    .category("Workspace"),
            );
        }
        entries.push(
            PaletteEntry::new("Show Overview", PaletteCmd::SwitchTab(TAB_OVERVIEW))
                .category("View"),
        );
        entries.push(
            PaletteEntry::new("Show Network", PaletteCmd::SwitchTab(TAB_NETWORK)).category("View"),
        );
        entries.push(
            PaletteEntry::new("Show Run", PaletteCmd::SwitchTab(TAB_RUN)).category("View"),
        );
        if ws.network == "registries" {
            entries.push(
                PaletteEntry::new("Edit registry hosts…", PaletteCmd::EditHosts)
                    .category("Network"),
            );
        }
    }
    for ws in &s.list {
        entries.push(
            PaletteEntry::new(
                format!("Select {}", title(&ws.name)),
                PaletteCmd::SelectWorkspace(ws.name.clone()),
            )
            .category("Workspaces"),
        );
    }
    entries
}

/// Dispatch a confirmed Command Palette command, preserving the activation token
/// for portcullisd actions that require a fresh user press.
pub fn dispatch_palette_cmd(
    cmd: PaletteCmd,
    chrome: &WorkspacesChrome,
    queue: &Queue,
    activation: [u8; 16],
) {
    match cmd {
        PaletteCmd::NewWorkspace => push(queue, Act::NewForm),
        PaletteCmd::Refresh => push(queue, Act::Refresh),
        PaletteCmd::OpenTerminal(name) => push(queue, Act::Open(name, activation)),
        PaletteCmd::StopWorkspace(name) => push(queue, Act::Stop(name)),
        PaletteCmd::DuplicateWorkspace(name) => push(queue, Act::DuplicateForm(name)),
        PaletteCmd::AskDelete => {
            chrome.active_tab.set(TAB_OVERVIEW);
            push(queue, Act::AskDelete);
        }
        PaletteCmd::SwitchTab(tab) => {
            chrome.active_tab.set(tab.min(DETAIL_TABS.len() - 1));
            push(queue, Act::CancelNew);
        }
        PaletteCmd::EditHosts => {
            chrome.active_tab.set(TAB_NETWORK);
            push(queue, Act::EditHosts(true));
        }
        PaletteCmd::SelectWorkspace(name) => push(queue, Act::Select(name)),
    }
}

/// Pre-dispatch keyboard hook for `Window::step_with` (and headless tests):
/// intercepts `Ctrl+Shift+P` / `Cmd+Shift+P` to toggle the Command Palette and
/// routes `Up`/`Down`/`Enter`/`Escape` while the palette is open before
/// `TextField` swallows navigation keys.
pub fn handle_key_event(
    state: &Mutable<State>,
    chrome: &WorkspacesChrome,
    queue: &Queue,
    ev: &Event,
    activation: [u8; 16],
) -> bool {
    if palette_trigger_hit(ev) {
        chrome.palette.toggle();
        return true;
    }
    if chrome.palette.is_open() {
        let entries = palette_entries(&state.get_cloned());
        if let Some(maybe_cmd) = chrome.palette.handle_key(ev, &entries) {
            if let Some(cmd) = maybe_cmd {
                dispatch_palette_cmd(cmd, chrome, queue, activation);
            }
            return true;
        }
    }
    false
}

pub struct WorkspacesView {
    pub state: Mutable<State>,
    pub name: Mutable<TextEdit>,
    /// The project folder to Run, in the shown workspace's `work`.
    pub project: Mutable<TextEdit>,
    /// A host to add to a `registries` workspace's list.
    pub host: Mutable<TextEdit>,
    pub size: Mutable<(f32, f32)>,
    pub queue: Queue,
    pub chrome: WorkspacesChrome,
}

impl WorkspacesView {
    pub fn new(
        state: Mutable<State>,
        name: Mutable<TextEdit>,
        project: Mutable<TextEdit>,
        host: Mutable<TextEdit>,
        size: Mutable<(f32, f32)>,
        queue: Queue,
        chrome: WorkspacesChrome,
    ) -> Self {
        Self {
            state,
            name,
            project,
            host,
            size,
            queue,
            chrome,
        }
    }
}

fn push(q: &Queue, a: Act) {
    q.lock().unwrap_or_else(|p| p.into_inner()).push(a);
}

/// A callback that asks for `f(token)` with the press that clicked it.
fn pressed(
    q: &Queue,
    f: impl Fn([u8; 16]) -> Act + Send + Sync + 'static,
) -> impl Fn() + Send + Sync + 'static {
    let q = q.clone();
    move || {
        let token = pergola::clipboard::current_activation().unwrap_or([0; 16]);
        push(&q, f(token));
    }
}

fn plain(q: &Queue, a: Act) -> impl Fn() + Send + Sync + 'static {
    let q = q.clone();
    move || push(&q, a.clone())
}

fn sans(size: f32, weight: Weight, color: Color) -> TextStyle {
    TextStyle {
        family: font::SANS.into(),
        size,
        weight,
        color,
    }
}

fn icon_style(size: f32, color: Color) -> TextStyle {
    TextStyle {
        family: font::ICONS.into(),
        size,
        weight: Weight::Regular,
        color,
    }
}

/// A line of text whose middle is at `cy`.
fn text(ctx: &mut Ctx, x: f32, cy: f32, s: &str, size: f32, weight: Weight, color: Color) {
    let st = sans(size, weight, color);
    let m = Node::measure_text(s, &st);
    ctx.add(Node::Text {
        rect: Rect::new(x, cy - m.h * 0.5, m.w, m.h),
        content: s.into(),
        style: st,
    });
}

/// A line of text truncated cleanly to `max_w`, vertically centered at `cy`.
fn text_clipped(
    ctx: &mut Ctx,
    x: f32,
    cy: f32,
    s: &str,
    max_w: f32,
    size: f32,
    weight: Weight,
    color: Color,
) {
    let st = sans(size, weight, color);
    let disp = truncate_to_width(s, &st, max_w);
    if disp.is_empty() {
        return;
    }
    let m = Node::measure_text(&disp, &st);
    ctx.add(Node::Text {
        rect: Rect::new(x, cy - m.h * 0.5, m.w, m.h),
        content: disp,
        style: st,
    });
}

/// Renders a single Phosphor glyph vertically centered at `cy`.
fn icon(ctx: &mut Ctx, x: f32, cy: f32, ch: char, size: f32, color: Color) {
    let st = icon_style(size, color);
    let s = ch.to_string();
    let m = Node::measure_text(&s, &st);
    ctx.add(Node::Text {
        rect: Rect::new(x, cy - m.h * 0.5, m.w, m.h),
        content: s,
        style: st,
    });
}

/// Renders a bordered Atrium elevated surface card (`bg_elevated` + `1 px border_default`).
fn surface_card(ctx: &mut Ctx, rect: Rect) {
    let t = ctx.theme;
    ctx.add(Node::Rect {
        rect,
        fill: t.border_default(),
        radius: radius::MD,
    });
    ctx.add(Node::Rect {
        rect: Rect::new(
            rect.x() + stroke::DEFAULT,
            rect.y() + stroke::DEFAULT,
            (rect.w() - 2.0 * stroke::DEFAULT).max(1.0),
            (rect.h() - 2.0 * stroke::DEFAULT).max(1.0),
        ),
        fill: t.bg_elevated(),
        radius: (radius::MD - stroke::DEFAULT).max(0.0),
    });
}

/// Renders a section heading with a leading `14 pt` Phosphor icon inside a card.
fn card_heading(ctx: &mut Ctx, x: f32, cy: f32, ch: char, label: &str) {
    let t = ctx.theme;
    icon(ctx, x, cy, ch, 14.0, t.accent_fg());
    text(
        ctx,
        x + em(22.0),
        cy,
        label,
        type_size::SM,
        Weight::Semibold,
        t.text_primary(),
    );
}

pub fn list_w() -> f32 {
    em(260.0)
}
pub fn row_h() -> f32 {
    em(52.0)
}
pub fn rows_top() -> f32 {
    HEADER_BAR_H + em(36.0)
}

#[inline]
pub(crate) fn checked_row_y(i: usize, top: f32, rh: f32) -> f32 {
    if !top.is_finite() || !rh.is_finite() || rh <= 0.0 {
        return 0.0;
    }
    top + (i.min(100_000) as f32) * rh
}

/// Where row `i` of the list is (for checks that click it).
pub fn row_rect(i: usize) -> Rect {
    Rect::new(
        em(8.0),
        checked_row_y(i, rows_top(), row_h()),
        list_w() - em(16.0),
        row_h() - em(4.0),
    )
}

fn summary(w: &WorkspaceInfo) -> String {
    let net = match w.network.as_str() {
        "none" => "no network",
        "registries" => "registries only",
        _ => "outbound",
    };
    format!(
        "{} · {net}{}",
        tool_name(&w.toolchain),
        if w.running { " · running" } else { "" }
    )
}

impl WorkspacesView {
    fn render_header(&self, ctx: &mut Ctx, s: &State, w: f32) {
        let q = &self.queue;
        let cur = s.current();
        let cur_name = cur.map(|ws| ws.name.clone());
        let can_open = !s.creating && cur_name.is_some();
        let can_stop = !s.creating && cur.is_some_and(|ws| ws.running);
        let can_delete = !s.creating
            && cur_name
                .as_deref()
                .is_some_and(|n| s.users_of(n).is_empty());

        let header_title = if s.creating {
            if let Some(from) = &s.dup_from {
                format!("Duplicate {}", title(from))
            } else {
                "New workspace".into()
            }
        } else if let Some(ws) = cur {
            title(&ws.name)
        } else {
            "Workspaces".into()
        };

        let open_name = cur_name.clone();
        let stop_name = cur_name.clone();
        let q_open = q.clone();
        let q_stop = q.clone();
        let q_del = q.clone();
        let chrome_del = self.chrome.clone();

        let qa = QuickAccessBar::new()
            .action(
                QuickAction::new(
                    "Open terminal",
                    phosphor::TERMINAL_WINDOW,
                    "Open terminal",
                    move || {
                        if let Some(n) = &open_name {
                            let tok = pergola::clipboard::current_activation().unwrap_or([0; 16]);
                            push(&q_open, Act::Open(n.clone(), tok));
                        }
                    },
                )
                .enabled(can_open),
            )
            .action(
                QuickAction::new("Stop", phosphor::STOP, "Stop workspace", move || {
                    if let Some(n) = &stop_name {
                        push(&q_stop, Act::Stop(n.clone()));
                    }
                })
                .enabled(can_stop),
            )
            .refresh(plain(q, Act::Refresh))
            .action(
                QuickAction::new(
                    "Delete",
                    phosphor::TRASH_SIMPLE,
                    "Delete workspace…",
                    move || {
                        chrome_del.active_tab.set(TAB_OVERVIEW);
                        push(&q_del, Act::AskDelete);
                    },
                )
                .enabled(can_delete),
            );

        let tabs = vec![
            CapsuleTab::new(DETAIL_TABS[TAB_OVERVIEW])
                .icon(phosphor::CUBE)
                .tooltip("Workspace overview, linked workspaces, and lifecycle"),
            CapsuleTab::new(DETAIL_TABS[TAB_NETWORK])
                .icon(phosphor::GLOBE)
                .tooltip("Network policy and allowed registry hosts"),
            CapsuleTab::new(DETAIL_TABS[TAB_RUN])
                .icon(phosphor::PLAY)
                .tooltip("Run an app built inside work"),
        ];

        let pal = self.chrome.palette.clone();
        let q_tab = q.clone();
        let was_creating = s.creating;
        let mut bar = HeaderBar::new(w)
            .app_mark(AppMark::new(phosphor::STACK_SIMPLE, "Atrium Workspaces"))
            .title(header_title, false)
            .quick_access(qa)
            .capsule_tabs(self.chrome.active_tab.clone(), tabs)
            .on_tab_change(move |_| {
                if was_creating {
                    push(&q_tab, Act::CancelNew);
                }
            })
            .on_command_palette(move || pal.toggle());

        // Strictly <= 1 solid accent_fill CTA per window: omit header PrimaryCta
        // while the New/Duplicate workspace form owns the primary submit button.
        if !s.creating {
            bar = bar.primary_cta(
                PrimaryCta::new(
                    "New workspace",
                    Some(phosphor::PLUS),
                    plain(q, Act::NewForm),
                )
                .tooltip("Create a new workspace"),
            );
        }

        ctx.key(10);
        bar.render(ctx);
    }

    fn render_sidebar(&self, ctx: &mut Ctx, s: &State, h: f32) {
        let t = ctx.theme;
        let q = &self.queue;
        let lw = list_w();
        let body_top = HEADER_BAR_H;
        let body_bottom = (h - STATUS_BAR_H).max(body_top);
        let body_h = (body_bottom - body_top).max(0.0);

        ctx.add(Node::Rect {
            rect: Rect::new(0.0, body_top, lw, body_h),
            fill: t.bg_surface(),
            radius: 0.0,
        });
        ctx.add(Node::Rect {
            rect: Rect::new(lw - stroke::DEFAULT, body_top, stroke::DEFAULT, body_h),
            fill: t.border_default(),
            radius: 0.0,
        });

        // Rail section header
        let hdr_cy = body_top + em(18.0);
        text(
            ctx,
            em(16.0),
            hdr_cy,
            "WORKSPACES",
            type_size::XS,
            Weight::Semibold,
            t.text_tertiary(),
        );
        if s.loaded {
            let count_s = format!("{}", s.list.len());
            let st = sans(type_size::XS, Weight::Medium, t.text_tertiary());
            let cm = Node::measure_text(&count_s, &st);
            ctx.add(Node::Text {
                rect: Rect::new(lw - em(16.0) - cm.w, hdr_cy - cm.h * 0.5, cm.w, cm.h),
                content: count_s,
                style: st,
            });
        }

        for (i, ws) in s.list.iter().enumerate() {
            let r = row_rect(i);
            if r.y() + r.h() > body_bottom - em(4.0) {
                break;
            }
            ctx.key(100 + i as u64);
            let selected = !s.creating && s.selected.as_deref() == Some(ws.name.as_str());
            let id = ctx.push(Node::Rect {
                rect: r,
                fill: Color::TRANSPARENT,
                radius: radius::SM,
            });
            let fill = if selected {
                t.accent_bg()
            } else if ctx.is_hovered(id) {
                t.state_hover()
            } else {
                Color::TRANSPARENT
            };
            if let Some(Node::Rect { fill: f, .. }) = ctx.tree.get_mut(id) {
                *f = fill;
            }
            ctx.on_click(id, plain(q, Act::Select(ws.name.clone())));

            ctx.add(Node::Rect {
                rect: Rect::new(r.x() + 2.0, r.y() + 8.0, 3.0, (r.h() - 16.0).max(4.0)),
                fill: if selected {
                    t.accent_mark()
                } else {
                    Color::TRANSPARENT
                },
                radius: 1.5,
            });

            let ic_color = if selected {
                t.accent_fg()
            } else {
                t.text_secondary()
            };
            icon(
                ctx,
                r.x() + em(12.0),
                r.y() + r.h() * 0.5,
                phosphor::CUBE,
                14.0,
                ic_color,
            );

            let text_x = r.x() + em(34.0);
            let title_max_w = (r.w() - em(54.0)).max(em(60.0));
            let sub_max_w = (r.w() - em(44.0)).max(em(60.0));
            text_clipped(
                ctx,
                text_x,
                r.y() + em(17.0),
                &title(&ws.name),
                title_max_w,
                type_size::SM,
                Weight::Medium,
                if selected {
                    t.accent_fg()
                } else {
                    t.text_primary()
                },
            );
            text_clipped(
                ctx,
                text_x,
                r.y() + em(34.0),
                &summary(ws),
                sub_max_w,
                type_size::XS,
                Weight::Regular,
                t.text_secondary(),
            );
            if ws.running {
                ctx.add(Node::Rect {
                    rect: Rect::new(
                        r.x() + r.w() - em(16.0),
                        r.y() + em(13.0),
                        em(8.0),
                        em(8.0),
                    ),
                    fill: t.success_fg(),
                    radius: em(4.0),
                });
            }
            ctx.pop();
        }

        if !s.loaded {
            text_clipped(
                ctx,
                em(16.0),
                rows_top() + em(16.0),
                "Asking for your workspaces…",
                lw - em(32.0),
                type_size::SM,
                Weight::Regular,
                t.text_secondary(),
            );
        }
    }

    fn render_duplicate_form(&self, ctx: &mut Ctx, s: &State, x0: f32, pw: f32) {
        let t = ctx.theme;
        let q = &self.queue;
        let from = s.dup_from.clone().unwrap_or_default();
        let card_w = pw.min(em(560.0));
        let card_y = HEADER_BAR_H + em(24.0);
        let card_h = em(252.0);
        surface_card(ctx, Rect::new(x0, card_y, card_w, card_h));

        let ix = x0 + em(20.0);
        let mut y = card_y + em(26.0);
        icon(ctx, ix, y, phosphor::COPY, 16.0, t.accent_fg());
        text(
            ctx,
            ix + em(24.0),
            y,
            &format!("Duplicate {}", title(&from)),
            type_size::MD,
            Weight::Semibold,
            t.text_primary(),
        );
        y += em(34.0);
        text(
            ctx,
            ix,
            y,
            "Name of the copy",
            type_size::SM,
            Weight::Medium,
            t.text_secondary(),
        );
        y += em(16.0);
        ctx.key(250);
        TextField::new(self.name.clone())
            .placeholder("e.g. website-try")
            .at(ix, y)
            .width((card_w - em(40.0)).min(em(360.0)))
            .render(ctx);
        y += em(44.0);
        let name = self.name.get_cloned().text().to_string();
        let problem = s.name_problem(&name);
        if let (Some(p), false) = (&problem, name.is_empty()) {
            text_clipped(
                ctx,
                ix,
                y,
                p,
                card_w - em(40.0),
                type_size::SM,
                Weight::Regular,
                t.danger_fg(),
            );
        } else {
            text_clipped(
                ctx,
                ix,
                y,
                "Its work, build output and settings are copied; the copy runs as its own.",
                card_w - em(40.0),
                type_size::SM,
                Weight::Regular,
                t.text_tertiary(),
            );
        }
        y += em(36.0);
        ctx.key(251);
        if problem.is_none() {
            Button::primary("Duplicate")
                .lead(phosphor::COPY)
                .icon_size(14.0)
                .at(ix, y)
                .width(em(148.0))
                .on_click(pressed(q, Act::Create))
                .render(ctx);
        } else {
            Button::secondary("Duplicate")
                .lead(phosphor::COPY)
                .icon_size(14.0)
                .enabled(false)
                .at(ix, y)
                .width(em(148.0))
                .render(ctx);
        }
        ctx.key(252);
        Button::ghost("Cancel")
            .lead(phosphor::X)
            .icon_size(14.0)
            .at(ix + em(158.0), y)
            .width(em(98.0))
            .on_click(plain(q, Act::CancelNew))
            .render(ctx);
    }

    fn render_create_form(&self, ctx: &mut Ctx, s: &State, x0: f32, pw: f32) {
        let t = ctx.theme;
        let q = &self.queue;
        let later: Vec<&str> = s
            .toolchains
            .iter()
            .filter(|tc| !tc.available)
            .map(|tc| tool_name(&tc.id))
            .collect();
        let card_w = pw.min(em(560.0));
        let card_y = HEADER_BAR_H + em(24.0);
        let card_h = em(390.0) + if later.is_empty() { 0.0 } else { em(24.0) };
        surface_card(ctx, Rect::new(x0, card_y, card_w, card_h));

        let ix = x0 + em(20.0);
        let mut y = card_y + em(26.0);
        icon(ctx, ix, y, phosphor::PLUS, 16.0, t.accent_fg());
        text(
            ctx,
            ix + em(24.0),
            y,
            "New workspace",
            type_size::MD,
            Weight::Semibold,
            t.text_primary(),
        );
        y += em(34.0);
        text(
            ctx,
            ix,
            y,
            "Name",
            type_size::SM,
            Weight::Medium,
            t.text_secondary(),
        );
        y += em(16.0);
        ctx.key(200);
        TextField::new(self.name.clone())
            .placeholder("e.g. website or lib-net")
            .at(ix, y)
            .width((card_w - em(40.0)).min(em(360.0)))
            .render(ctx);
        y += em(42.0);
        let name = self.name.get_cloned().text().to_string();
        let problem = s.name_problem(&name);
        if let Some(p) = &problem {
            if !name.is_empty() {
                text_clipped(
                    ctx,
                    ix,
                    y,
                    p,
                    card_w - em(40.0),
                    type_size::SM,
                    Weight::Regular,
                    t.danger_fg(),
                );
            }
        } else {
            text_clipped(
                ctx,
                ix,
                y,
                &format!("Its files: Files › Workspaces › {} › work", name.trim()),
                card_w - em(40.0),
                type_size::SM,
                Weight::Regular,
                t.text_secondary(),
            );
        }
        y += em(30.0);
        text(
            ctx,
            ix,
            y,
            "Toolchain",
            type_size::SM,
            Weight::Medium,
            t.text_secondary(),
        );
        y += em(16.0);
        let avail = s.available();
        let labels: Vec<String> = avail
            .iter()
            .map(|tc| tool_name(&tc.id).to_string())
            .collect();
        let st = self.state.clone();
        ctx.key(210);
        Segmented::new(
            self.state
                .sibling(s.new_tool.min(labels.len().saturating_sub(1))),
            labels,
        )
        .at(ix, y)
        .width(em(220.0))
        .on_change(move |i| {
            let mut v = st.get_cloned();
            v.new_tool = i;
            st.set(v);
        })
        .render(ctx);
        y += em(44.0);
        if !later.is_empty() {
            text_clipped(
                ctx,
                ix,
                y,
                &format!("{} come with their toolchain layers", later.join(", ")),
                card_w - em(40.0),
                type_size::XS,
                Weight::Regular,
                t.text_tertiary(),
            );
            y += em(24.0);
        }
        text(
            ctx,
            ix,
            y,
            "Network",
            type_size::SM,
            Weight::Medium,
            t.text_secondary(),
        );
        y += em(16.0);
        let st = self.state.clone();
        ctx.key(220);
        Segmented::new(self.state.sibling(s.new_net), NETWORKS.iter().map(|n| n.1))
            .at(ix, y)
            .width(em(330.0))
            .on_change(move |i| {
                let mut v = st.get_cloned();
                v.new_net = i;
                st.set(v);
            })
            .render(ctx);
        y += em(52.0);
        ctx.key(230);
        if problem.is_none() {
            Button::primary("Create and open")
                .lead(phosphor::CHECK)
                .icon_size(14.0)
                .at(ix, y)
                .width(em(168.0))
                .on_click(pressed(q, Act::Create))
                .render(ctx);
        } else {
            Button::secondary("Create and open")
                .lead(phosphor::CHECK)
                .icon_size(14.0)
                .enabled(false)
                .at(ix, y)
                .width(em(168.0))
                .render(ctx);
        }
        ctx.key(231);
        Button::ghost("Cancel")
            .lead(phosphor::X)
            .icon_size(14.0)
            .at(ix + em(178.0), y)
            .width(em(98.0))
            .on_click(plain(q, Act::CancelNew))
            .render(ctx);
    }

    fn render_workspace_detail(
        &self,
        ctx: &mut Ctx,
        s: &State,
        ws: &WorkspaceInfo,
        x0: f32,
        pw: f32,
    ) {
        let t = ctx.theme;
        let q = &self.queue;
        let name = ws.name.clone();
        let mut y = HEADER_BAR_H + em(20.0);

        // ── Workspace title strip ──
        let badge_r = Rect::new(x0, y, em(32.0), em(32.0));
        ctx.add(Node::Rect {
            rect: badge_r,
            fill: t.border_default(),
            radius: radius::SM,
        });
        ctx.add(Node::Rect {
            rect: Rect::new(
                badge_r.x() + stroke::DEFAULT,
                badge_r.y() + stroke::DEFAULT,
                badge_r.w() - 2.0 * stroke::DEFAULT,
                badge_r.h() - 2.0 * stroke::DEFAULT,
            ),
            fill: t.accent_bg(),
            radius: (radius::SM - stroke::DEFAULT).max(0.0),
        });
        icon(
            ctx,
            badge_r.x() + em(8.0),
            badge_r.y() + badge_r.h() * 0.5,
            phosphor::CUBE,
            16.0,
            t.accent_fg(),
        );

        let title_str = title(&name);
        let title_x = x0 + em(42.0);
        let title_st = sans(type_size::MD, Weight::Semibold, t.text_primary());
        let title_m = Node::measure_text(&title_str, &title_st);
        ctx.add(Node::Text {
            rect: Rect::new(title_x, y + em(2.0), title_m.w, title_m.h),
            content: title_str,
            style: title_st,
        });

        // Quiet state pill beside title
        let state_lbl = if ws.running { "Running" } else { "Stopped" };
        let pill_st = sans(
            type_size::XS,
            Weight::Medium,
            if ws.running {
                t.success_fg()
            } else {
                t.text_secondary()
            },
        );
        let pill_m = Node::measure_text(state_lbl, &pill_st);
        let pill_w = pill_m.w + em(24.0);
        let pill_x = (title_x + title_m.w + em(10.0)).min(x0 + pw - pill_w);
        let pill_r = Rect::new(pill_x, y + em(1.0), pill_w, em(20.0));
        ctx.add(Node::Rect {
            rect: pill_r,
            fill: t.border_default(),
            radius: radius::PILL,
        });
        ctx.add(Node::Rect {
            rect: Rect::new(
                pill_r.x() + stroke::DEFAULT,
                pill_r.y() + stroke::DEFAULT,
                pill_r.w() - 2.0 * stroke::DEFAULT,
                pill_r.h() - 2.0 * stroke::DEFAULT,
            ),
            fill: t.bg_surface(),
            radius: radius::PILL,
        });
        ctx.add(Node::Rect {
            rect: Rect::new(
                pill_r.x() + em(7.0),
                pill_r.y() + (pill_r.h() - em(6.0)) * 0.5,
                em(6.0),
                em(6.0),
            ),
            fill: if ws.running {
                t.success_fg()
            } else {
                t.text_tertiary()
            },
            radius: em(3.0),
        });
        ctx.add(Node::Text {
            rect: Rect::new(
                pill_r.x() + em(17.0),
                pill_r.y() + (pill_r.h() - pill_m.h) * 0.5,
                pill_m.w,
                pill_m.h,
            ),
            content: state_lbl.into(),
            style: pill_st,
        });

        text_clipped(
            ctx,
            title_x,
            y + em(28.0),
            &format!(
                "{} · {}",
                summary(ws),
                if ws.running {
                    "its terminals are open to it"
                } else {
                    "stopped"
                }
            ),
            (pw - em(44.0)).max(em(120.0)),
            type_size::SM,
            Weight::Regular,
            t.text_secondary(),
        );
        y += em(46.0);

        // ── Secondary action row (zero accent_fill CTAs here; HeaderBar owns the 1 CTA) ──
        let mut ax = x0;
        ctx.key(300);
        let n = name.clone();
        let open_w = em(152.0);
        Button::secondary("Open terminal")
            .lead(phosphor::TERMINAL_WINDOW)
            .icon_size(14.0)
            .at(ax, y)
            .width(open_w)
            .on_click(pressed(q, move |tok| Act::Open(n.clone(), tok)))
            .render(ctx);
        ax += open_w + em(10.0);

        if ws.running {
            ctx.key(301);
            let stop_w = em(96.0);
            Button::secondary("Stop")
                .lead(phosphor::STOP)
                .icon_size(14.0)
                .at(ax, y)
                .width(stop_w)
                .on_click(plain(q, Act::Stop(name.clone())))
                .render(ctx);
            ax += stop_w + em(10.0);
        }

        if !s.confirm_delete {
            ctx.key(503);
            Button::secondary("Duplicate…")
                .lead(phosphor::COPY)
                .icon_size(14.0)
                .at(ax, y)
                .width(em(130.0))
                .on_click(plain(q, Act::DuplicateForm(name.clone())))
                .render(ctx);
        }
        y += em(48.0);

        // ── Inline delete confirmation banner (visible regardless of active tab) ──
        let users = s.users_of(&name);
        if s.confirm_delete && users.is_empty() {
            let del_h = em(86.0);
            ctx.add(Node::Rect {
                rect: Rect::new(x0, y, pw, del_h),
                fill: t.danger_fg(),
                radius: radius::MD,
            });
            ctx.add(Node::Rect {
                rect: Rect::new(
                    x0 + stroke::DEFAULT,
                    y + stroke::DEFAULT,
                    (pw - 2.0 * stroke::DEFAULT).max(1.0),
                    (del_h - 2.0 * stroke::DEFAULT).max(1.0),
                ),
                fill: t.bg_elevated(),
                radius: (radius::MD - stroke::DEFAULT).max(0.0),
            });
            let ix = x0 + em(16.0);
            icon(
                ctx,
                ix,
                y + em(22.0),
                phosphor::TRASH_SIMPLE,
                14.0,
                t.danger_fg(),
            );
            text_clipped(
                ctx,
                ix + em(22.0),
                y + em(22.0),
                &format!(
                    "Delete {} and everything in its work folder? This can't be undone.",
                    title(&name)
                ),
                pw - em(54.0),
                type_size::SM,
                Weight::Medium,
                t.danger_fg(),
            );
            ctx.key(500);
            let n = name.clone();
            Button::destructive("Delete")
                .lead(phosphor::TRASH_SIMPLE)
                .icon_size(14.0)
                .at(ix, y + em(42.0))
                .width(em(116.0))
                .on_click(pressed(q, move |tok| Act::Delete(n.clone(), tok)))
                .render(ctx);
            ctx.key(501);
            Button::ghost("Cancel")
                .lead(phosphor::X)
                .icon_size(14.0)
                .at(ix + em(126.0), y + em(42.0))
                .width(em(98.0))
                .on_click(plain(q, Act::CancelDelete))
                .render(ctx);
            y += del_h + em(14.0);
        }

        let tab = self.chrome.active_tab.get().min(DETAIL_TABS.len() - 1);
        match tab {
            TAB_OVERVIEW => self.render_overview_tab(ctx, s, ws, &users, x0, y, pw),
            TAB_NETWORK => self.render_network_tab(ctx, s, ws, x0, y, pw),
            _ => self.render_run_tab(ctx, ws, x0, y, pw),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_overview_tab(
        &self,
        ctx: &mut Ctx,
        s: &State,
        ws: &WorkspaceInfo,
        users: &[String],
        x0: f32,
        mut y: f32,
        pw: f32,
    ) {
        let t = ctx.theme;
        let q = &self.queue;
        let name = ws.name.clone();

        // ── Card 1: Linked workspaces (`Uses`) ──
        let others: Vec<&WorkspaceInfo> = s
            .list
            .iter()
            .filter(|o| o.name != name && o.persona == ws.persona)
            .collect();
        let rows_h = if others.is_empty() {
            em(28.0)
        } else {
            others.len() as f32 * em(28.0)
        };
        let uses_card_h = em(82.0) + rows_h;
        surface_card(ctx, Rect::new(x0, y, pw, uses_card_h));

        let ix = x0 + em(18.0);
        card_heading(ctx, ix, y + em(22.0), phosphor::LINK, "Uses");
        {
            let (qq, a) = (q.clone(), name.clone());
            ctx.key(399);
            let obj_x = (ix + em(104.0)).min(x0 + pw - em(250.0)).max(ix + em(82.0));
            Checkbox::new(
                self.state
                    .sibling(if ws.object_cache { Check::On } else { Check::Off }),
                "Share compiled objects with them",
            )
            .at(obj_x, y + em(14.0))
            .on_change(move |_| push(&qq, Act::ToggleObjects(a.clone())))
            .render(ctx);
        }

        let mut uy = y + em(44.0);
        if others.is_empty() {
            text(
                ctx,
                ix,
                uy + em(12.0),
                "No other workspace to use yet.",
                type_size::SM,
                Weight::Regular,
                t.text_secondary(),
            );
            uy += em(28.0);
        } else {
            for (i, o) in others.iter().enumerate() {
                let on = ws.uses.iter().any(|u| *u == o.name);
                let (qq, a, b) = (q.clone(), name.clone(), o.name.clone());
                ctx.key(400 + i as u64);
                Checkbox::new(
                    self.state.sibling(if on { Check::On } else { Check::Off }),
                    title(&o.name),
                )
                .at(ix, uy + em(4.0))
                .on_change(move |_| push(&qq, Act::ToggleUse(a.clone(), b.clone())))
                .render(ctx);
                uy += em(28.0);
            }
        }
        text_clipped(
            ctx,
            ix,
            uy + em(18.0),
            "A workspace it uses is in it read-only, at /workspaces/<name>.",
            pw - em(36.0),
            type_size::XS,
            Weight::Regular,
            t.text_tertiary(),
        );
        y += uses_card_h + em(14.0);

        // ── Card 2: Storage & lifecycle ──
        let life_h = em(118.0);
        surface_card(ctx, Rect::new(x0, y, pw, life_h));
        card_heading(
            ctx,
            ix,
            y + em(22.0),
            phosphor::SLIDERS,
            "Files & lifecycle",
        );
        text_clipped(
            ctx,
            ix,
            y + em(48.0),
            &format!("Files: Files › Workspaces › {name} › work"),
            pw - em(36.0),
            type_size::SM,
            Weight::Regular,
            t.text_secondary(),
        );

        let row_y = y + em(70.0);
        if !users.is_empty() {
            icon(
                ctx,
                ix,
                row_y + em(14.0),
                phosphor::SHIELD_CHECK,
                14.0,
                t.text_secondary(),
            );
            text_clipped(
                ctx,
                ix + em(22.0),
                row_y + em(14.0),
                &format!("{} uses it, so it can't be deleted.", users.join(", ")),
                pw - em(58.0),
                type_size::SM,
                Weight::Regular,
                t.text_secondary(),
            );
        } else if !s.confirm_delete {
            ctx.key(502);
            Button::secondary("Delete workspace…")
                .lead(phosphor::TRASH_SIMPLE)
                .icon_size(14.0)
                .at(ix, row_y)
                .width(em(176.0))
                .on_click(plain(q, Act::AskDelete))
                .render(ctx);
            let tab_mut = self.chrome.active_tab.clone();
            ctx.key(504);
            Button::ghost("Network policy…")
                .lead(phosphor::GLOBE)
                .icon_size(14.0)
                .at(ix + em(188.0), row_y)
                .width(em(152.0))
                .on_click(move || tab_mut.set(TAB_NETWORK))
                .render(ctx);
        }
    }

    fn render_network_tab(
        &self,
        ctx: &mut Ctx,
        s: &State,
        ws: &WorkspaceInfo,
        x0: f32,
        mut y: f32,
        pw: f32,
    ) {
        let t = ctx.theme;
        let q = &self.queue;
        let name = ws.name.clone();
        let ix = x0 + em(18.0);

        // ── Card 1: Network policy selector ──
        let pol_h = em(118.0);
        surface_card(ctx, Rect::new(x0, y, pw, pol_h));
        card_heading(ctx, ix, y + em(22.0), phosphor::GLOBE, "Network");
        let cur = NETWORKS
            .iter()
            .position(|n| n.0 == ws.network)
            .unwrap_or(0);
        let (qq, n) = (q.clone(), name.clone());
        ctx.key(310);
        Segmented::new(self.state.sibling(cur), NETWORKS.iter().map(|n| n.1))
            .at(ix, y + em(42.0))
            .width(em(330.0))
            .on_change(move |i| push(&qq, Act::SetNetwork(n.clone(), NETWORKS[i].0.into())))
            .render(ctx);
        text_clipped(
            ctx,
            ix,
            y + em(96.0),
            "A change stops the workspace; it starts again with its next terminal.",
            pw - em(36.0),
            type_size::XS,
            Weight::Regular,
            t.text_tertiary(),
        );
        y += pol_h + em(14.0);

        // ── Card 2: Registry hosts or policy note ──
        if ws.network == "registries" && s.editing_hosts {
            // Its one way out is a proxy that reaches only these, on 443
            // (dev-tools.md §5.2). Two responsive columns.
            let rows = (ws.hosts.len() + 1) / 2;
            let host_card_h = em(152.0) + em(26.0) * rows as f32;
            surface_card(ctx, Rect::new(x0, y, pw, host_card_h));
            card_heading(
                ctx,
                ix,
                y + em(22.0),
                phosphor::SLIDERS,
                "Allowed registry hosts",
            );
            text_clipped(
                ctx,
                ix,
                y + em(44.0),
                if ws.hosts_default {
                    "It reaches the default registries:"
                } else {
                    "It reaches only these hosts:"
                },
                pw - em(36.0),
                type_size::SM,
                Weight::Medium,
                t.text_secondary(),
            );

            let list_y = y + em(66.0);
            let col_w = ((pw - em(36.0)) * 0.5).max(em(220.0));
            let rem_w = em(86.0);
            for (i, h) in ws.hosts.iter().enumerate() {
                let col = i / rows.max(1);
                let row = i % rows.max(1);
                let cx = ix + col_w * col as f32;
                let cy = list_y + em(26.0) * row as f32;
                text_clipped(
                    ctx,
                    cx + em(4.0),
                    cy,
                    h,
                    (col_w - rem_w - em(14.0)).max(em(80.0)),
                    type_size::SM,
                    Weight::Regular,
                    t.text_primary(),
                );
                if ws.hosts.len() > 1 {
                    ctx.key(330 + i as u64);
                    Button::ghost("Remove")
                        .lead(phosphor::X)
                        .icon_size(14.0)
                        .compact()
                        .at(cx + col_w - rem_w - em(6.0), cy - em(12.0))
                        .width(rem_w)
                        .on_click(plain(q, Act::RemoveHost(name.clone(), h.clone())))
                        .render(ctx);
                }
            }

            let input_y = list_y + em(26.0) * rows as f32 + em(8.0);
            let add_w = em(88.0);
            let def_w = if ws.hosts_default { 0.0 } else { em(164.0) };
            let field_w = (pw - em(36.0) - add_w - def_w - em(24.0)).clamp(em(180.0), em(280.0));
            ctx.key(320);
            TextField::new(self.host.clone())
                .placeholder("add a host, e.g. proxy.golang.org")
                .at(ix, input_y)
                .width(field_w)
                .render(ctx);
            ctx.key(321);
            Button::secondary("Add")
                .lead(phosphor::PLUS)
                .icon_size(14.0)
                .at(ix + field_w + em(10.0), input_y)
                .width(add_w)
                .on_click(plain(q, Act::AddHost(name.clone())))
                .render(ctx);
            if !ws.hosts_default {
                ctx.key(322);
                Button::ghost("Use the defaults")
                    .lead(phosphor::ARROWS_CLOCKWISE)
                    .icon_size(14.0)
                    .at(ix + field_w + add_w + em(18.0), input_y)
                    .width(def_w)
                    .on_click(plain(q, Act::DefaultHosts(name.clone())))
                    .render(ctx);
            }
            ctx.key(323);
            Button::secondary("Done")
                .lead(phosphor::CHECK)
                .icon_size(14.0)
                .at(ix, input_y + em(44.0))
                .width(em(110.0))
                .on_click(plain(q, Act::EditHosts(false)))
                .render(ctx);
        } else if ws.network == "registries" {
            let n = ws.hosts.len();
            let line = if ws.hosts_default {
                format!("It reaches the {n} default registries.")
            } else {
                format!("It reaches only {n} hosts of its own.")
            };
            surface_card(ctx, Rect::new(x0, y, pw, em(96.0)));
            card_heading(
                ctx,
                ix,
                y + em(22.0),
                phosphor::SHIELD_CHECK,
                "Registry proxy allowlist",
            );
            text_clipped(
                ctx,
                ix,
                y + em(58.0),
                &line,
                (pw - em(190.0)).max(em(120.0)),
                type_size::SM,
                Weight::Regular,
                t.text_secondary(),
            );
            ctx.key(324);
            Button::secondary("Edit hosts…")
                .lead(phosphor::SLIDERS)
                .icon_size(14.0)
                .at(x0 + pw - em(156.0), y + em(42.0))
                .width(em(138.0))
                .on_click(plain(q, Act::EditHosts(true)))
                .render(ctx);
        } else {
            let is_none = ws.network == "none";
            surface_card(ctx, Rect::new(x0, y, pw, em(74.0)));
            icon(
                ctx,
                ix,
                y + em(37.0),
                if is_none {
                    phosphor::SHIELD_CHECK
                } else {
                    phosphor::GLOBE
                },
                16.0,
                if is_none {
                    t.success_fg()
                } else {
                    t.text_secondary()
                },
            );
            text_clipped(
                ctx,
                ix + em(26.0),
                y + em(37.0),
                if is_none {
                    "Network access is disabled. This workspace runs completely offline."
                } else {
                    "Full outbound network access is enabled for this workspace."
                },
                pw - em(62.0),
                type_size::SM,
                Weight::Regular,
                t.text_secondary(),
            );
        }
    }

    fn render_run_tab(&self, ctx: &mut Ctx, ws: &WorkspaceInfo, x0: f32, y: f32, pw: f32) {
        let t = ctx.theme;
        let q = &self.queue;
        let name = ws.name.clone();
        let ix = x0 + em(18.0);

        // ── Run what it built (homes.md §5.3) ──
        let card_h = em(156.0);
        surface_card(ctx, Rect::new(x0, y, pw, card_h));
        card_heading(ctx, ix, y + em(22.0), phosphor::PLAY, "Run a build");
        text_clipped(
            ctx,
            ix,
            y + em(46.0),
            "Install and start a project built inside this workspace's work folder.",
            pw - em(36.0),
            type_size::SM,
            Weight::Regular,
            t.text_secondary(),
        );

        let run_w = em(104.0);
        let field_w = (pw - em(36.0) - run_w - em(12.0)).clamp(em(220.0), em(360.0));
        let fy = y + em(66.0);
        ctx.key(600);
        TextField::new(self.project.clone())
            .placeholder("folder in work with atrium.toml")
            .at(ix, fy)
            .width(field_w)
            .render(ctx);
        ctx.key(601);
        Button::secondary("Run")
            .lead(phosphor::PLAY)
            .icon_size(14.0)
            .at(ix + field_w + em(12.0), fy)
            .width(run_w)
            .on_click(pressed(q, move |tok| Act::Run(name.clone(), tok)))
            .render(ctx);

        icon(
            ctx,
            ix,
            y + em(128.0),
            phosphor::SHIELD_CHECK,
            14.0,
            t.text_tertiary(),
        );
        text_clipped(
            ctx,
            ix + em(20.0),
            y + em(128.0),
            "It runs as its own app, with what its atrium.toml asks for; never anything system-only.",
            pw - em(56.0),
            type_size::XS,
            Weight::Regular,
            t.text_tertiary(),
        );
    }

    fn render_status_bar(&self, ctx: &mut Ctx, s: &State, w: f32, h: f32) {
        let count = s.list.len();
        let running = s.list.iter().filter(|ws| ws.running).count();
        let count_summary = if !s.loaded {
            "Loading workspaces…".to_string()
        } else {
            let noun = if count == 1 { "workspace" } else { "workspaces" };
            format!("{count} {noun} · {running} running")
        };

        let left_msg: Option<(String, bool)> = s
            .busy
            .as_ref()
            .map(|b| (b.clone(), false))
            .or_else(|| s.note.clone());
        let left_text = match &left_msg {
            Some((msg, _)) => format!("{count_summary}  ·  {msg}"),
            None => count_summary,
        };
        let left_is_err = left_msg.as_ref().is_some_and(|(_, err)| *err);

        let right_badge = if s.creating {
            if s.dup_from.is_some() {
                "Duplicating workspace".to_string()
            } else {
                "Creating workspace".to_string()
            }
        } else if let Some(ws) = s.current() {
            format!(
                "{} · {}",
                if ws.running { "Running" } else { "Stopped" },
                net_label(&ws.network)
            )
        } else {
            "Idle".to_string()
        };

        let mut sb = StatusBar::new(Rect::new(0.0, h - STATUS_BAR_H, w, STATUS_BAR_H))
            .right_text(right_badge);
        if left_is_err {
            sb = sb.left_slot(move |ctx, r| {
                let st = sans(type_size::XS, Weight::Medium, ctx.theme.danger_fg());
                let disp = truncate_to_width(&left_text, &st, (r.w() - space::XS).max(0.0));
                if !disp.is_empty() {
                    let m = Node::measure_text(&disp, &st);
                    ctx.add(Node::Text {
                        rect: Rect::new(r.x(), r.y() + (r.h() - m.h) * 0.5, m.w, m.h),
                        content: disp,
                        style: st,
                    });
                }
            });
        } else {
            sb = sb.status_text(left_text);
        }

        ctx.key(900);
        sb.render(ctx);
    }

    fn render_command_palette(&self, ctx: &mut Ctx, s: &State, w: f32, h: f32) {
        if !self.chrome.palette.is_open() {
            return;
        }
        let entries = palette_entries(s);
        let chrome_cb = self.chrome.clone();
        let q_cb = self.queue.clone();
        ctx.key(950);
        CommandPalette::new(
            self.chrome.palette.clone(),
            &entries,
            w,
            h,
            move |cmd| {
                let tok = pergola::clipboard::current_activation().unwrap_or([0; 16]);
                dispatch_palette_cmd(cmd, &chrome_cb, &q_cb, tok);
            },
        )
        .placeholder("Type a workspace command… (Enter to run, Esc to close)")
        .render(ctx);
    }
}

impl View for WorkspacesView {
    fn render(&self, ctx: &mut Ctx) {
        let t = ctx.theme;
        let (w, h) = self.size.get();
        let s = self.state.get_cloned();

        // Canvas backdrop
        ctx.add(Node::Rect {
            rect: Rect::new(0.0, 0.0, w, h),
            fill: t.bg_canvas(),
            radius: 0.0,
        });

        // 1. Left workspace rail
        self.render_sidebar(ctx, &s, h);

        // 2. Right workspace detail / create / duplicate pane
        let x0 = list_w() + em(28.0);
        let pw = (w - x0 - em(28.0)).clamp(em(300.0), em(780.0));
        if s.creating && s.dup_from.is_some() {
            self.render_duplicate_form(ctx, &s, x0, pw);
        } else if s.creating {
            self.render_create_form(ctx, &s, x0, pw);
        } else if let Some(ws) = s.current() {
            self.render_workspace_detail(ctx, &s, ws, x0, pw);
        } else if s.loaded {
            text(
                ctx,
                x0,
                HEADER_BAR_H + em(40.0),
                "No workspace chosen.",
                type_size::MD,
                Weight::Regular,
                t.text_secondary(),
            );
        }

        // 3. Top HeaderBar (38 px)
        self.render_header(ctx, &s, w);

        // 4. Bottom StatusBar (28 px)
        self.render_status_bar(ctx, &s, w, h);

        // 5. Modal Command Palette overlay (Ctrl+Shift+P)
        self.render_command_palette(ctx, &s, w, h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws(name: &str, uses: &[&str]) -> WorkspaceInfo {
        WorkspaceInfo {
            name: name.into(),
            toolchain: "c".into(),
            persona: "personal".into(),
            network: "outbound".into(),
            uses: uses.iter().map(|s| s.to_string()).collect(),
            running: false,
            object_cache: false,
            hosts: vec![],
            hosts_default: true,
            screenshots: false,
        }
    }

    fn state() -> State {
        let mut s = State::default();
        s.take_list(
            vec![ws("scratch", &[]), ws("liba", &[]), ws("appb", &["liba"])],
            vec![
                Toolchain {
                    id: "c".into(),
                    name: "C".into(),
                    available: true,
                },
                Toolchain {
                    id: "rust".into(),
                    name: "Rust".into(),
                    available: false,
                },
            ],
        );
        s
    }

    #[test]
    fn the_first_is_chosen_and_a_choice_survives_a_new_list() {
        let mut s = state();
        assert_eq!(s.selected.as_deref(), Some("scratch"));
        s.act(Act::Select("appb".into()), "");
        let l = s.list.clone();
        s.take_list(l, vec![]);
        assert_eq!(s.selected.as_deref(), Some("appb"));
        s.take_list(vec![ws("scratch", &[])], vec![]);
        assert_eq!(
            s.selected.as_deref(),
            Some("scratch"),
            "a deleted one's place goes to the first"
        );
    }

    #[test]
    fn the_form_checks_the_name_before_asking() {
        let mut s = state();
        s.act(Act::NewForm, "");
        assert!(s.act(Act::Create([1; 16]), "liba").is_none());
        assert!(s.note.as_ref().unwrap().1);
        assert!(s.act(Act::Create([1; 16]), "Bad Name").is_none());
        assert_eq!(
            s.act(Act::Create([1; 16]), " web "),
            Some(Want::New {
                name: "web".into(),
                toolchain: "c".into(),
                network: "outbound".into(),
                activation: [1; 16]
            })
        );
        assert_eq!(s.available().len(), 1, "only the toolchains that can be made");
    }

    #[test]
    fn uses_toggle_and_keep_a_used_one() {
        let mut s = state();
        assert_eq!(
            s.act(Act::ToggleUse("appb".into(), "liba".into()), ""),
            Some(Want::Set {
                name: "appb".into(),
                network: None,
                uses: Some(vec![]),
                object_cache: None,
                hosts: None
            })
        );
        assert_eq!(
            s.act(Act::ToggleUse("scratch".into(), "liba".into()), ""),
            Some(Want::Set {
                name: "scratch".into(),
                network: None,
                uses: Some(vec!["liba".into()]),
                object_cache: None,
                hosts: None
            })
        );
        assert_eq!(s.users_of("liba"), vec!["appb".to_string()]);
        assert!(
            s.act(Act::SetNetwork("scratch".into(), "outbound".into()), "")
                .is_none(),
            "no change, nothing asked"
        );
        assert_eq!(
            s.act(Act::ToggleObjects("liba".into()), ""),
            Some(Want::Set {
                name: "liba".into(),
                network: None,
                uses: None,
                object_cache: Some(true),
                hosts: None
            })
        );
    }

    #[test]
    fn delete_asks_first_and_carries_the_press() {
        let mut s = state();
        assert!(s.act(Act::AskDelete, "").is_none());
        assert!(s.confirm_delete);
        assert_eq!(
            s.act(Act::Delete("scratch".into(), [7; 16]), ""),
            Some(Want::Delete("scratch".into(), [7; 16]))
        );
        assert!(!s.confirm_delete);
    }

    #[test]
    fn duplicate_names_the_copy() {
        let mut s = state();
        s.act(Act::DuplicateForm("liba".into()), "");
        assert!(s.creating);
        assert!(s.act(Act::Create([0; 16]), "appb").is_none(), "a name in use");
        assert_eq!(
            s.act(Act::Create([0; 16]), "liba-try"),
            Some(Want::Duplicate {
                from: "liba".into(),
                to: "liba-try".into()
            })
        );
        assert!(s.dup_from.is_none());
    }

    #[test]
    fn run_takes_a_folder_inside_work() {
        let mut s = state();
        assert!(s.act(Act::Run("scratch".into(), [2; 16]), "../x").is_none());
        assert_eq!(
            s.act(Act::Run("scratch".into(), [2; 16]), " /hello/ "),
            Some(Want::Run {
                name: "scratch".into(),
                project: "hello".into(),
                activation: [2; 16]
            })
        );
    }

    #[test]
    fn a_registries_workspace_edits_its_host_list() {
        let mut s = state();
        let mut w = ws("net", &[]);
        w.network = "registries".into();
        w.hosts = vec!["crates.io".into(), "static.crates.io".into()];
        w.hosts_default = true;
        s.list.push(w);
        assert_eq!(
            s.act(Act::AddHost("net".into()), " Proxy.Golang.org. "),
            Some(Want::Set {
                name: "net".into(),
                network: None,
                uses: None,
                object_cache: None,
                hosts: Some(vec![
                    "crates.io".into(),
                    "static.crates.io".into(),
                    "proxy.golang.org".into()
                ])
            })
        );
        assert!(
            s.act(Act::AddHost("net".into()), "*.evil.com").is_none(),
            "no wildcards"
        );
        assert!(
            s.act(Act::AddHost("net".into()), "10.0.0.1").is_none(),
            "no addresses"
        );
        assert!(
            s.act(Act::AddHost("net".into()), "crates.io").is_none(),
            "already there"
        );
        assert_eq!(
            s.act(Act::RemoveHost("net".into(), "crates.io".into()), ""),
            Some(Want::Set {
                name: "net".into(),
                network: None,
                uses: None,
                object_cache: None,
                hosts: Some(vec!["static.crates.io".into()])
            })
        );
        assert!(
            s.act(Act::DefaultHosts("net".into()), "").is_none(),
            "already the defaults"
        );
        let w = s.list.iter_mut().find(|w| w.name == "net").unwrap();
        w.hosts = vec!["crates.io".into()];
        w.hosts_default = false;
        assert!(
            s.act(Act::RemoveHost("net".into(), "crates.io".into()), "")
                .is_none(),
            "the last one stays"
        );
        assert_eq!(
            s.act(Act::DefaultHosts("net".into()), ""),
            Some(Want::Set {
                name: "net".into(),
                network: None,
                uses: None,
                object_cache: None,
                hosts: Some(vec![])
            })
        );
        assert_eq!(
            s.act(Act::SetNetwork("scratch".into(), "registries".into()), ""),
            Some(Want::Set {
                name: "scratch".into(),
                network: Some("registries".into()),
                uses: None,
                object_cache: None,
                hosts: None
            })
        );
    }
}

#[cfg(test)]
mod w18_tests {
    use super::*;

    #[test]
    fn name_host_and_row_y_reject_degenerate_inputs() {
        assert!(!valid_name(""));
        assert!(!valid_name("-bad"));
        assert!(!valid_name(&"a".repeat(33)));
        assert!(valid_name("work-1"));

        assert!(!valid_host(""));
        assert!(!valid_host("a..b"));
        assert!(!valid_host("a.-b"));
        assert!(!valid_host("a.b-"));
        assert!(valid_host("crates.io"));

        let y = checked_row_y(usize::MAX, 100.0, 52.0);
        assert!(y.is_finite() && y >= 100.0);
        assert_eq!(checked_row_y(5, f32::NAN, 52.0), 0.0);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(8)]
    fn valid_name_bytes_enforces_charset_and_len() {
        let buf: [u8; 6] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 6);
        if valid_name_bytes(&buf[..len]) {
            assert!(len >= 1);
            assert!(buf[0].is_ascii_lowercase() || buf[0].is_ascii_digit());
        }
        assert!(!valid_name_bytes(&[b'a'; 33]));
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn valid_host_bytes_rejects_empty_dots_and_oversize() {
        let buf: [u8; 6] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 6);
        if valid_host_bytes(&buf[..len]) {
            assert!(len >= 1);
            assert!(!matches!(buf[0], b'.' | b'-'));
            assert!(!matches!(buf[len - 1], b'.' | b'-'));
        }
        assert!(!valid_host_bytes(&[b'a'; 254]));
    }

    #[kani::proof]
    fn checked_row_y_always_finite_and_bounded() {
        let i: usize = kani::any();
        let top: f32 = kani::any();
        let rh: f32 = kani::any();
        kani::assume(!top.is_finite() || (top >= -1e5 && top <= 1e5));
        kani::assume(!rh.is_finite() || (rh >= -1e3 && rh <= 1e3));
        let y = checked_row_y(i, top, rh);
        assert!(y.is_finite());
    }
}
