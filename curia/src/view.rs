//! Drawing Curia (curia.md §2, §3) with Pergola & `atrium-chrome`:
//! `HeaderBar`, distinct Phosphor sidebar rail, elevated cards, `StatusBar`,
//! and `CommandPalette` (`Ctrl+Shift+P`).

use atrium_chrome::{
    AppMark, CommandPalette, CommandPaletteState, HeaderBar, PaletteEntry, QuickAction, StatusBar,
    HEADER_BAR_H, STATUS_BAR_H,
};
use pergola::geom::Rect;
use pergola::layout::FlexStyle;
use pergola::node::Node;
use pergola::theme::{font, radius, space, stroke, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{
    phosphor as ph, CredentialField, Glyph, ScrollState, ScrollView, Segmented, VirtualList,
};
use pergola::{Color, Mutable, NodeId, TextStyle};

use atrium_netconf::{Link, Online};

use crate::apps::{self, AppsPage};
use crate::bluetooth::{self as bt, BtPage};
use vinculum_control::Prompt;
use crate::devices::{self, DevPage, Group, Row};
use crate::display::{self as disp, DispPage, Place};
use crate::game_mode::{
    with_game_mode, AppGameModePolicy, GameModePage, QualityBias, TargetSmoothness,
};
use crate::power::{
    with_power, PostureChoice, PowerAction, PowerPage, DIM_PCT_PRESETS, DIM_PRESETS,
    DISPLAY_OFF_PRESETS, LOCK_PRESETS, NORMAL_PCT_PRESETS, SUSPEND_PRESETS, u64_preset_options,
    u8_preset_options,
};
use crate::sound::{self as snd, SoundPage};
use crate::network::{headline, manual_fields, name, security_label, Check, NetPage, EAP_METHODS, MAC_POLICIES};
use atrium_netconf::Target;
use pergola::text_edit::TextEdit;

pub(crate) fn em(pt: f32) -> f32 {
    pergola::theme::size::em(pt)
}

pub fn side_w() -> f32 {
    em(200.0)
}

/// The sidebar's pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Which {
    #[default]
    Network,
    Bluetooth,
    Display,
    Power,
    Sound,
    GameMode,
    Devices,
    Apps,
    AppUpdates,
    Personas,
    Printers,
    Backup,
    Vpn,
    WorkspaceCredentials,
}

impl Which {
    /// Every settings category in sidebar order.
    pub const ALL: [Which; 14] = [
        Which::Network,
        Which::Bluetooth,
        Which::Display,
        Which::Power,
        Which::Sound,
        Which::GameMode,
        Which::Devices,
        Which::Apps,
        Which::AppUpdates,
        Which::Personas,
        Which::Printers,
        Which::Backup,
        Which::Vpn,
        Which::WorkspaceCredentials,
    ];

    /// Human-readable title shown in the sidebar rail and top `HeaderBar`.
    pub const fn title(self) -> &'static str {
        match self {
            Which::Network => "Network",
            Which::Bluetooth => "Bluetooth",
            Which::Display => "Display",
            Which::Power => "Power",
            Which::Sound => "Sound",
            Which::GameMode => "Game Mode",
            Which::Devices => "Devices",
            Which::Apps => "Apps",
            Which::AppUpdates => "App updates",
            Which::Personas => "Personas",
            Which::Printers => "Printers",
            Which::Backup => "Backup",
            Which::Vpn => "VPN",
            Which::WorkspaceCredentials => "Workspace access",
        }
    }

    /// Distinct verified Phosphor icon for every settings category.
    pub const fn icon(self) -> char {
        match self {
            Which::Network => ph::WIFI_HIGH,
            Which::Bluetooth => ph::BLUETOOTH,
            Which::Display => ph::MONITOR,
            Which::Power => ph::LIGHTNING,
            Which::Sound => ph::SPEAKER_HIGH,
            Which::GameMode => ph::GAME_CONTROLLER,
            Which::Devices => ph::DEVICES,
            Which::Apps => ph::SQUARES_FOUR,
            Which::AppUpdates => ph::CLOUD_ARROW_DOWN,
            Which::Personas => ph::USERS,
            Which::Printers => ph::PRINTER,
            Which::Backup => ph::HARD_DRIVES,
            Which::Vpn => ph::SHIELD,
            Which::WorkspaceCredentials => ph::KEY,
        }
    }
}

/// Commands surfaced in Curia's `Ctrl+Shift+P` Command Palette.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CuriaCmd {
    Page(Which),
    NetworkDetails,
    ScanWifi,
    Refresh,
}

/// Deterministic command list for Curia's Command Palette.
pub fn palette_entries() -> Vec<PaletteEntry<CuriaCmd>> {
    vec![
        PaletteEntry::new("Network — Wi-Fi, Ethernet, IP & DNS", CuriaCmd::Page(Which::Network)).category("Settings"),
        PaletteEntry::new("Bluetooth — Devices & Pairing", CuriaCmd::Page(Which::Bluetooth)).category("Settings"),
        PaletteEntry::new("Display — Appearance, Text Size & Monitors", CuriaCmd::Page(Which::Display)).category("Settings"),
        PaletteEntry::new("Power — Battery, Posture, Idle & Sleep", CuriaCmd::Page(Which::Power)).category("Settings"),
        PaletteEntry::new("Sound — Volume, Outputs & App Levels", CuriaCmd::Page(Which::Sound)).category("Settings"),
        PaletteEntry::new("Game Mode — Fullscreen Priority, Notifications & HUD", CuriaCmd::Page(Which::GameMode)).category("Settings"),
        PaletteEntry::new("Devices — Hardware & Secure Boot", CuriaCmd::Page(Which::Devices)).category("Settings"),
        PaletteEntry::new("Apps — Permissions, Links & Share Sheet", CuriaCmd::Page(Which::Apps)).category("Settings"),
        PaletteEntry::new("App updates — Live Patches, Revisions & Security Findings", CuriaCmd::Page(Which::AppUpdates)).category("Settings"),
        PaletteEntry::new("Personas — Profiles & Crossings", CuriaCmd::Page(Which::Personas)).category("Settings"),
        PaletteEntry::new("Printers — Saved Printers & Print History", CuriaCmd::Page(Which::Printers)).category("Settings"),
        PaletteEntry::new("Backup — Backup Disks, Personas & Versions", CuriaCmd::Page(Which::Backup)).category("Settings"),
        PaletteEntry::new("VPN — WireGuard & Corporate Tunnels", CuriaCmd::Page(Which::Vpn)).category("Settings"),
        PaletteEntry::new("Workspace access — SSH Keys & HTTPS Tokens", CuriaCmd::Page(Which::WorkspaceCredentials)).category("Settings"),
        PaletteEntry::new("Secure Boot — Status & Key Enrolment", CuriaCmd::Page(Which::Devices)).category("Devices"),
        PaletteEntry::new("Graphics Driver — Safe Graphics & GPU Trial", CuriaCmd::Page(Which::Devices)).category("Devices"),
        PaletteEntry::new("Security Keys — Lock-Screen Hardware Keys", CuriaCmd::Page(Which::Devices)).category("Devices"),
        PaletteEntry::new("Disk Encryption — Tessera FDE & Boot PIN", CuriaCmd::Page(Which::Devices)).category("Devices"),
        PaletteEntry::new("Appearance — Light & Dark Theme", CuriaCmd::Page(Which::Display)).category("Display"),
        PaletteEntry::new("Text Size & Monitor Scaling", CuriaCmd::Page(Which::Display)).category("Display"),
        PaletteEntry::new("Network IP & DNS Details", CuriaCmd::NetworkDetails).category("Network"),
        PaletteEntry::new("Scan for Wi-Fi Networks", CuriaCmd::ScanWifi).category("Network"),
        PaletteEntry::new("Refresh Current Page", CuriaCmd::Refresh).category("Settings").shortcut("Ctrl+R"),
    ]
}

#[derive(Clone)]
pub struct CuriaView {
    pub updates: Mutable<crate::app_updates::Page>,
    pub updates_scroll: Mutable<ScrollState>,
    pub workspaces: Mutable<crate::workspace_access::Page>,
    pub workspace_scroll: Mutable<ScrollState>,
    pub which: Mutable<Which>,
    pub page: Mutable<NetPage>,
    pub devs: Mutable<DevPage>,
    pub dev_scroll: Mutable<ScrollState>,
    pub secure_boot: Mutable<crate::secure_boot::SecureBootSection>,
    pub sb_confirm: Mutable<TextEdit>,
    pub gpu_trial: Mutable<crate::gpu_trial::GpuTrialSection>,
    pub security_keys: Mutable<crate::security_keys::SecurityKeysSection>,
    pub sk_name: Mutable<TextEdit>,
    pub fde: Mutable<crate::fde::DiskEncryptionSection>,
    pub fde_pin: Mutable<TextEdit>,
    pub disp: Mutable<DispPage>,
    pub disp_scroll: Mutable<ScrollState>,
    pub power: Mutable<PowerPage>,
    pub power_scroll: Mutable<ScrollState>,
    pub sound: Mutable<SoundPage>,
    pub sound_scroll: Mutable<ScrollState>,
    pub game_mode: Mutable<GameModePage>,
    pub game_mode_scroll: Mutable<ScrollState>,
    pub apps: Mutable<AppsPage>,
    pub apps_scroll: Mutable<ScrollState>,
    pub bt: Mutable<BtPage>,
    pub bt_scroll: Mutable<ScrollState>,
    /// The code a device being paired shows, typed here.
    pub bt_code: Mutable<pergola::text_edit::TextEdit>,
    /// The Personas page's name field (Add a persona) and its scroll.
    pub persona_field: Mutable<TextEdit>,
    pub persona_scroll: Mutable<ScrollState>,
    /// The IP settings row's address, router and DNS fields, then the DNS
    /// servers row's field.
    /// Address, router, DNS of a fixed setting; own DNS servers; their TLS
    /// name; a work network's username, its server's domain and the
    /// anonymous identity.
    pub net_fields: [Mutable<TextEdit>; 8],
    pub net_scroll: Mutable<ScrollState>,
    /// Arca's Wi-Fi passphrase field (curia.md §4): Arca draws it and takes
    /// its keys; Curia only reserves its place and gets a handle.
    pub cred: CredentialField,
    pub size: Mutable<(f32, f32)>,
    /// The Printers page (printers.rs): its model, scroll, and the rename
    /// and add-by-address fields.
    pub printers: Mutable<crate::printers::PrintersPage>,
    pub printers_scroll: Mutable<ScrollState>,
    pub printer_fields: [Mutable<TextEdit>; 2],
    /// The Backup page (backup.rs): its model and scroll.
    pub backup: Mutable<crate::backup::BackupPage>,
    pub backup_scroll: Mutable<ScrollState>,
    /// The VPN page (vpn.rs): its model, scroll, and the new-tunnel form.
    pub vpn: Mutable<crate::vpn::VpnPage>,
    pub vpn_scroll: Mutable<ScrollState>,
    pub vpn_fields: [Mutable<TextEdit>; 14],
    /// Arca's field for a VPN sign-in's password or code.
    pub vpn_cred: CredentialField,
    /// Shared Command Palette state (`Ctrl+Shift+P`), wired to the app's `dirty` flag.
    pub palette: CommandPaletteState,
}

impl CuriaView {
    /// Intercepts global shortcuts (`Ctrl+Shift+P` Command Palette, open-palette
    /// `Up`/`Down`/`Enter`/`Esc` before `TextField` swallows keys, and `Ctrl+R`
    /// refresh). Returns `true` when the event was consumed.
    pub fn take_key(&self, ev: &pergola::Event) -> bool {
        if atrium_chrome::palette_trigger_hit(ev) {
            self.palette.toggle();
            return true;
        }
        if self.palette.is_open() {
            let entries = palette_entries();
            if let Some(choice) = self.palette.handle_key(ev, &entries) {
                if let Some(cmd) = choice {
                    self.execute_command(cmd);
                }
                return true;
            }
            return false;
        }
        if let pergola::Event::Key {
            kind: pergola::KeyEventKind::Down,
            key: pergola::Key::Char,
            modifiers,
            chars,
        } = ev
        {
            if (modifiers.ctrl || modifiers.meta)
                && !modifiers.shift
                && !modifiers.alt
                && chars.eq_ignore_ascii_case("r")
            {
                self.refresh_current();
                return true;
            }
        }
        false
    }

    /// Executes a command selected from the Command Palette or header action.
    pub fn execute_command(&self, cmd: CuriaCmd) {
        match cmd {
            CuriaCmd::Page(w) => self.which.set(w),
            CuriaCmd::NetworkDetails => {
                self.which.set(Which::Network);
                with(&self.page, |p| {
                    if !p.show_details {
                        p.toggle_details();
                    }
                });
            }
            CuriaCmd::ScanWifi => {
                self.which.set(Which::Network);
                with(&self.page, |p| p.wants.push(crate::network::Want::Scan));
            }
            CuriaCmd::Refresh => self.refresh_current(),
        }
    }

    /// Queues a refresh for whichever settings page is currently visible.
    pub fn refresh_current(&self) {
        match self.which.get() {
            Which::Network => with(&self.page, |p| {
                p.wants.push(crate::network::Want::Scan);
                p.wants.push(crate::network::Want::Profiles);
                if p.show_details {
                    p.wants.push(crate::network::Want::Details);
                }
            }),
            Which::Bluetooth => with_bt(&self.bt, BtPage::refresh),
            Which::Display => with_disp(&self.disp, |d| d.wants.push(crate::display::Want::Refresh)),
            Which::Power => {
                with_power(&self.power, PowerPage::refresh);
                if self.apps.get_cloned().crossings.is_none() {
                    with_apps(&self.apps, AppsPage::refresh);
                }
            }
            Which::Sound => {}
            Which::GameMode => with_game_mode(&self.game_mode, GameModePage::refresh),
            Which::Devices => {
                crate::secure_boot::with_sb(&self.secure_boot, |s| s.refresh());
                crate::gpu_trial::with_gpu(&self.gpu_trial, |g| g.refresh());
                crate::security_keys::with_sk(&self.security_keys, |k| k.refresh());
                crate::fde::with_fde(&self.fde, |f| f.refresh());
            }
            Which::Apps | Which::Personas => with_apps(&self.apps, AppsPage::refresh),
            Which::AppUpdates => {
                let mut u = self.updates.get_cloned();
                if !u.busy {
                    u.status.clear();
                    u.live_action = None;
                    self.updates.set(u);
                }
            }
            Which::Printers => crate::printers::with_printers(&self.printers, |p| p.refresh()),
            Which::Backup => crate::backup::with_backup(&self.backup, |p| p.refresh()),
            Which::Vpn => crate::vpn::with_vpn(&self.vpn, |p| p.refresh()),
            Which::WorkspaceCredentials => {
                crate::workspace_access::update(&self.workspaces, crate::workspace_access::Page::open);
            }
        }
    }

    /// Current bottom `StatusBar` readout `(text, is_error)` reflecting transient
    /// notices and daemon connection state for the active page.
    fn status_bar_readout(&self) -> (String, bool) {
        match self.which.get() {
            Which::Network => {
                let p = self.page.get_cloned();
                if let Some(n) = &p.notice {
                    (n.text.clone(), n.error)
                } else if !p.reachable {
                    ("atrium-netconf unavailable · retrying…".into(), true)
                } else {
                    let (head, _) = headline(p.status.as_ref(), p.reachable);
                    (format!("atrium-netconf · {head}"), false)
                }
            }
            Which::Bluetooth => {
                let p = self.bt.get_cloned();
                if let Some(n) = &p.note {
                    (n.clone(), false)
                } else if let Some(Err(why)) = &p.link {
                    (format!("vinculumd unavailable · {why}"), true)
                } else if let Some(st) = &p.status {
                    if st.scanning {
                        ("vinculumd · Scanning for nearby Bluetooth devices…".into(), false)
                    } else if st.ready && st.powered {
                        ("vinculumd · Bluetooth on".into(), false)
                    } else if st.ready {
                        ("vinculumd · Bluetooth off".into(), false)
                    } else {
                        ("vinculumd · Adapter starting".into(), false)
                    }
                } else {
                    ("Connecting to vinculumd…".into(), false)
                }
            }
            Which::Display => {
                let d = self.disp.get_cloned();
                if let Some(n) = &d.notice {
                    (n.clone(), true)
                } else if let Some(Err(why)) = &d.state {
                    (format!("forum-wm unavailable · {why}"), true)
                } else if let Some(Ok(s)) = &d.state {
                    let mode = if s.dark { "Dark" } else { "Light" };
                    let n = s.outputs.len();
                    let noun = if n == 1 { "display" } else { "displays" };
                    (format!("forum-wm · {mode} · {n} {noun} · text {}%", s.text_size / 10), false)
                } else {
                    ("Connecting to forum-wm…".into(), false)
                }
            }
            Which::Sound => {
                let p = self.sound.get_cloned();
                if let Some(Err(why)) = &p.link {
                    (format!("choragusd unavailable · {why}"), true)
                } else if p.ready() {
                    let pct = snd::percent(p.master);
                    let muted = if p.master_muted { " · muted" } else { "" };
                    (format!("choragusd · Volume {pct}{muted}"), false)
                } else {
                    ("Connecting to choragusd…".into(), false)
                }
            }
            Which::GameMode => {
                let gm = self.game_mode.get_cloned();
                if let Some((err, msg)) = &gm.note {
                    (msg.clone(), *err)
                } else {
                    (format!("moderamen · {}", gm.summary()), false)
                }
            }
            Which::Power => {
                let pw = self.power.get_cloned();
                if let Some((err, msg)) = &pw.status_note {
                    (msg.clone(), *err)
                } else {
                    (format!("moderamen · {}", pw.summary()), false)
                }
            }
            Which::Devices => {
                let d = self.devs.get_cloned();
                (format!("dispensatord · {}", d.summary()), false)
            }
            Which::Apps => {
                let p = self.apps.get_cloned();
                if let Some(Err(why)) = &p.list {
                    (format!("portcullisd unavailable · {why}"), true)
                } else if let Some(pane) = &p.pane {
                    (format!("Embedded app settings · {}", pane.name), false)
                } else {
                    (format!("portcullisd · {}", p.summary()), false)
                }
            }
            Which::AppUpdates => {
                let u = self.updates.get_cloned();
                if !u.status.is_empty() {
                    let err = u.status.starts_with("Could not");
                    (u.status, err)
                } else if u.busy {
                    ("opifex · Checking for app updates…".into(), false)
                } else {
                    let n = u.rows.len();
                    let noun = if n == 1 { "app" } else { "apps" };
                    (u.status_bar_summary(n, noun), false)
                }
            }
            Which::Personas => {
                let p = self.apps.get_cloned();
                if let Some(Err(why)) = &p.crossings {
                    (format!("portcullisd unavailable · {why}"), true)
                } else {
                    let count = p.named().len() + 1;
                    let noun = if count == 1 { "persona" } else { "personas" };
                    (format!("portcullisd · {count} {noun}"), false)
                }
            }
            Which::Printers => {
                let p = self.printers.get_cloned();
                if p.busy {
                    ("prelumd · Working…".into(), false)
                } else if let Some((failed, m)) = &p.note {
                    (m.clone(), *failed)
                } else if let Some(Err(why)) = &p.printers {
                    (format!("prelumd unavailable · {why}"), true)
                } else if let Some(Ok(v)) = &p.printers {
                    let noun = if v.len() == 1 { "printer" } else { "printers" };
                    (format!("prelumd · {} saved {noun}", v.len()), false)
                } else {
                    ("Connecting to prelumd…".into(), false)
                }
            }
            Which::Backup => {
                let p = self.backup.get_cloned();
                if p.busy {
                    ("horreumd · Working…".into(), false)
                } else if let Some((failed, m)) = &p.note {
                    (m.clone(), *failed)
                } else if let Some(Err(why)) = &p.disks {
                    (format!("horreumd unavailable · {why}"), true)
                } else if let Some(Ok(v)) = &p.disks {
                    let noun = if v.len() == 1 { "backup disk" } else { "backup disks" };
                    (format!("horreumd · {} {noun}", v.len()), false)
                } else {
                    ("Connecting to horreumd…".into(), false)
                }
            }
            Which::Vpn => {
                let p = self.vpn.get_cloned();
                if p.busy {
                    ("cryptad · Working…".into(), false)
                } else if let Some((failed, m)) = &p.note {
                    (m.clone(), *failed)
                } else if let Some(Err(why)) = &p.tunnels {
                    (format!("cryptad unavailable · {why}"), true)
                } else if let Some(Ok(v)) = &p.tunnels {
                    let noun = if v.len() == 1 { "tunnel" } else { "tunnels" };
                    (format!("cryptad · {} {noun}", v.len()), false)
                } else {
                    ("Connecting to cryptad…".into(), false)
                }
            }
            Which::WorkspaceCredentials => self.workspaces.get_cloned().status_summary(),
        }
    }
}

pub fn with(page: &Mutable<NetPage>, f: impl FnOnce(&mut NetPage)) {
    let mut p = page.get_cloned();
    f(&mut p);
    page.set(p);
}

fn sans(size: f32, weight: Weight, color: Color) -> TextStyle {
    TextStyle { family: font::SANS.into(), size, weight, color }
}

pub(crate) fn text(ctx: &mut Ctx, x: f32, cy: f32, s: &str, size: f32, weight: Weight, color: Color) -> NodeId {
    let h = em(size) * 1.5;
    ctx.add(Node::Text { rect: Rect::new(x, cy - h / 2.0, 0.0, h), content: s.into(), style: sans(size, weight, color) })
}

pub(crate) fn width(s: &str, size: f32, weight: Weight) -> f32 {
    Node::measure_text(s, &sans(size, weight, Color::TRANSPARENT)).w
}

pub(crate) fn rect(ctx: &mut Ctx, x: f32, y: f32, w: f32, h: f32, fill: Color, radius: f32) -> NodeId {
    ctx.add(Node::Rect { rect: Rect::new(x, y, w, h), fill, radius })
}

/// Elevated surface card (`bg_elevated` with a `1 px border_default` edge)
/// per `docs/design/atrium-visual-language.md` §14.2 Group box.
pub(crate) fn card(ctx: &mut Ctx, x: f32, y: f32, w: f32, h: f32) {
    let t = ctx.theme;
    rect(ctx, x, y, w, h, t.border_default(), 8.0);
    rect(ctx, x + 1.0, y + 1.0, (w - 2.0).max(0.0), (h - 2.0).max(0.0), t.bg_elevated(), 7.0);
}

pub(crate) fn icon(ctx: &mut Ctx, x: f32, y: f32, g: char, size: f32, color: Color) -> NodeId {
    Glyph::new(g).size(size).color(color).at(x, y).emit(ctx)
}

/// A pressable area pushed as the parent of what is drawn in it; the
/// caller pops it.
pub(crate) fn area(ctx: &mut Ctx, r: Rect, radius: f32, fill: Color, hover: Color, on: impl Fn() + 'static) -> NodeId {
    let id = ctx.push(Node::Rect { rect: r, fill, radius });
    if ctx.is_hovered(id) || ctx.is_pressed(id) {
        let c = if ctx.is_pressed(id) { ctx.theme.state_pressed() } else { hover };
        if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(id) {
            *fill = c;
        }
    }
    ctx.on_click(id, on);
    id
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Look {
    Ghost,
    Secondary,
    /// Soft active selection pill (`accent_bg` + `accent_fg` + `1 px accent_mark` border, zero `accent_fill`).
    Active,
    Primary,
    Danger,
}

/// A text button, 30 high at 100% text; returns its width.
pub(crate) fn button(ctx: &mut Ctx, x: f32, y: f32, label: &str, look: Look, enabled: bool, on: impl Fn() + 'static) -> f32 {
    let t = ctx.theme;
    let (w, h) = (width(label, type_size::SM, Weight::Medium) + em(24.0), em(30.0));
    let (border, fill, hover, fg) = match look {
        Look::Ghost => (None, Color::TRANSPARENT, t.state_hover(), t.text_primary()),
        Look::Secondary => (Some(t.border_strong()), t.bg_elevated(), t.state_hover().over(t.bg_elevated()), t.text_primary()),
        Look::Active => (Some(t.accent_mark()), t.accent_bg(), t.state_hover().over(t.accent_bg()), t.accent_fg()),
        Look::Primary => (None, t.accent_fill(), t.accent_fill_hover(), t.text_on_accent()),
        Look::Danger => (None, t.danger_fg(), t.danger_fg(), t.text_on_accent()),
    };
    if let Some(edge) = border {
        rect(ctx, x, y, w, h, edge, 6.0);
    }
    let inner = if border.is_some() { Rect::new(x + 1.0, y + 1.0, w - 2.0, h - 2.0) } else { Rect::new(x, y, w, h) };
    let rad = if border.is_some() { 5.0 } else { 6.0 };
    if enabled {
        area(ctx, inner, rad, fill, hover, on);
    } else {
        ctx.push(Node::Rect { rect: inner, fill: if matches!(look, Look::Primary | Look::Danger) { t.state_hover() } else { fill }, radius: rad });
    }
    text(ctx, x + em(12.0), y + h / 2.0, label, type_size::SM, Weight::Medium, if enabled { fg } else { t.text_disabled() });
    ctx.pop();
    w
}

/// A selectable pill using soft `accent_bg()`/`accent_fg()` + `phosphor::CHECK`
/// when active (zero `accent_fill`, zero literal checkmark strings). Returns width.
pub(crate) fn pill_check(
    ctx: &mut Ctx,
    x: f32,
    y: f32,
    label: &str,
    selected: bool,
    enabled: bool,
    on: impl Fn() + 'static,
) -> f32 {
    let t = ctx.theme;
    let lw = width(label, type_size::SM, Weight::Medium);
    let check_extra = if selected { 14.0 + space::XXS } else { 0.0 };
    let w = lw + check_extra + em(22.0);
    let h = em(30.0);
    let (edge, fill, hover, fg) = if selected {
        (t.accent_mark(), t.accent_bg(), t.state_hover().over(t.accent_bg()), t.accent_fg())
    } else {
        (t.border_strong(), t.bg_elevated(), t.state_hover().over(t.bg_elevated()), t.text_primary())
    };
    rect(ctx, x, y, w, h, edge, 6.0);
    let inner = Rect::new(x + 1.0, y + 1.0, (w - 2.0).max(1.0), (h - 2.0).max(1.0));
    if enabled {
        area(ctx, inner, 5.0, fill, hover, on);
    } else {
        ctx.push(Node::Rect { rect: inner, fill, radius: 5.0 });
    }
    let fg = if enabled { fg } else { t.text_disabled() };
    let mut tx = x + em(11.0);
    if selected {
        icon(ctx, tx, y + (h - 14.0) / 2.0, ph::CHECK, 14.0, fg);
        tx += 14.0 + space::XXS;
    }
    text(ctx, tx, y + h / 2.0, label, type_size::SM, Weight::Medium, fg);
    ctx.pop();
    w
}

/// Compact `[ − | Priority N | + ]` stepper control using verified Phosphor
/// `MINUS` / `PLUS` (`14 pt`) icons instead of raw `"−"`/`"+"` text buttons.
fn priority_stepper(
    ctx: &mut Ctx,
    x: f32,
    y: f32,
    prio: i32,
    on_dec: impl Fn() + 'static,
    on_inc: impl Fn() + 'static,
) -> f32 {
    let t = ctx.theme;
    let h = em(30.0);
    let btn_w = em(24.0);
    let label = format!("Priority {prio}");
    let mid_w = width(&label, type_size::SM, Weight::Regular) + em(14.0);
    let total_w = btn_w + mid_w + btn_w;

    rect(ctx, x, y, total_w, h, t.border_strong(), radius::SM);
    rect(ctx, x + 1.0, y + 1.0, total_w - 2.0, h - 2.0, t.bg_elevated(), radius::SM - 1.0);

    // Minus button
    area(ctx, Rect::new(x + 1.0, y + 1.0, btn_w - 1.0, h - 2.0), radius::SM - 1.0, Color::TRANSPARENT, t.state_hover(), on_dec);
    icon(ctx, x + (btn_w - 14.0) / 2.0, y + (h - 14.0) / 2.0, ph::MINUS, 14.0, t.text_secondary());
    ctx.pop();
    rect(ctx, x + btn_w, y + 4.0, stroke::DEFAULT, h - 8.0, t.border_default(), 0.0);

    // Label
    text(ctx, x + btn_w + em(7.0), y + h / 2.0, &label, type_size::SM, Weight::Regular, t.text_secondary());

    // Plus button
    let rx = x + btn_w + mid_w;
    rect(ctx, rx, y + 4.0, stroke::DEFAULT, h - 8.0, t.border_default(), 0.0);
    area(ctx, Rect::new(rx + 1.0, y + 1.0, btn_w - 2.0, h - 2.0), radius::SM - 1.0, Color::TRANSPARENT, t.state_hover(), on_inc);
    icon(ctx, rx + (btn_w - 14.0) / 2.0, y + (h - 14.0) / 2.0, ph::PLUS, 14.0, t.text_secondary());
    ctx.pop();

    total_w
}

/// Renders a single-select Pergola `Segmented` option row (zero `accent_fill`),
/// clamping its width cleanly inside `max_w`. Returns the rendered width.
fn segmented_row(
    ctx: &mut Ctx,
    x: f32,
    y: f32,
    max_w: f32,
    labels: Vec<String>,
    selected: usize,
    on_change: impl Fn(usize) + 'static,
) -> f32 {
    if labels.is_empty() {
        return 0.0;
    }
    let idx = selected.min(labels.len().saturating_sub(1));
    let seg = Segmented::new(Mutable::new(idx), labels)
        .at(x, y)
        .height(em(30.0))
        .on_change(on_change);
    let nat = seg.natural_width();
    let final_w = if max_w > 0.0 { nat.min(max_w) } else { nat };
    seg.width(final_w).render(ctx);
    final_w
}

fn bars_glyph(bars: u8) -> char {
    match bars {
        4 | 3 => ph::WIFI_HIGH,
        2 => ph::WIFI_MEDIUM,
        1 => ph::WIFI_LOW,
        _ => ph::WIFI_NONE,
    }
}

impl View for CuriaView {
    fn render(&self, ctx: &mut Ctx) {
        let (w, h) = self.size.get();
        let t = ctx.theme;
        ctx.min_size(pergola::geom::Size::new(side_w() + em(560.0), em(440.0)));
        rect(ctx, 0.0, 0.0, w, h, t.bg_canvas(), 0.0);

        let now = self.which.get();
        let body_y = HEADER_BAR_H;
        let y_end = (h - STATUS_BAR_H).max(body_y);
        let body_h = (y_end - body_y).max(0.0);

        // ── Top HeaderBar (38 px, 0 accent_fill buttons) ──
        let pal_open = self.palette.clone();
        let refresh_view = self.clone();
        HeaderBar::new(w)
            .app_mark(AppMark::new(ph::GEAR, "Curia Settings"))
            .title(now.title(), false)
            .on_command_palette(move || pal_open.open())
            .right_action(QuickAction::new(
                "Refresh",
                ph::ARROWS_CLOCKWISE,
                "Refresh current page  Ctrl+R",
                move || refresh_view.refresh_current(),
            ))
            .render(ctx);

        // ── Left Sidebar Rail (distinct Phosphor icons, soft accent_bg + 2 px accent_mark) ──
        rect(ctx, 0.0, body_y, side_w(), body_h, t.bg_surface(), 0.0);
        rect(ctx, side_w() - stroke::DEFAULT, body_y, stroke::DEFAULT, body_h, t.border_default(), 0.0);
        let row_h = em(34.0);
        let row_step = em(36.0);
        for (i, which) in Which::ALL.into_iter().enumerate() {
            let y = body_y + space::SM + i as f32 * row_step;
            let on = now == which;
            let sel = self.which.clone();
            let row_x = em(10.0);
            let row_w = side_w() - em(20.0);
            let rest_fill = if on { t.accent_bg() } else { Color::TRANSPARENT };
            let hover_fill = if on { t.state_hover().over(t.accent_bg()) } else { t.state_hover() };
            area(ctx, Rect::new(row_x, y, row_w, row_h), 6.0, rest_fill, hover_fill, move || sel.set(which));
            if on {
                rect(ctx, row_x, y + em(6.0), 2.0, row_h - em(12.0), t.accent_mark(), 1.0);
            }
            icon(
                ctx,
                row_x + em(10.0),
                y + (row_h - 16.0) / 2.0,
                which.icon(),
                16.0,
                if on { t.accent_fg() } else { t.text_secondary() },
            );
            text(
                ctx,
                row_x + em(34.0),
                y + row_h / 2.0,
                which.title(),
                type_size::SM,
                if on { Weight::Semibold } else { Weight::Medium },
                if on { t.accent_fg() } else { t.text_primary() },
            );
            ctx.pop();
        }

        // ── Active Settings Page ──
        let x0 = side_w() + em(28.0);
        let pw = (w - side_w() - em(56.0)).max(em(360.0));
        match now {
            Which::Network => self.network(ctx, x0, pw, body_y, y_end),
            Which::Bluetooth => self.bluetooth(ctx, x0, pw, body_y, y_end),
            Which::Display => self.display(ctx, x0, pw, body_y, y_end),
            Which::Power => self.power(ctx, x0, pw, body_y, y_end),
            Which::Sound => self.sound(ctx, x0, pw, body_y, y_end),
            Which::GameMode => self.game_mode(ctx, x0, pw, body_y, y_end),
            Which::Devices => self.devices(ctx, x0, pw, body_y, y_end),
            Which::AppUpdates => self.app_updates(ctx, x0, pw, body_y, y_end),
            Which::Apps => self.apps(ctx, x0, pw, body_y, y_end),
            Which::Personas => self.personas(ctx, x0, pw, body_y, y_end),
            Which::Printers => self.printers(ctx, x0, pw, body_y, y_end),
            Which::WorkspaceCredentials => self.workspace_credentials(ctx, x0, pw, body_y, y_end),
            Which::Backup => self.backup(ctx, x0, pw, body_y, y_end),
            Which::Vpn => self.vpn(ctx, x0, pw, body_y, y_end),
        }

        // ── Bottom StatusBar (28 px, 0 accent_fill) ──
        let (status_msg, is_error) = self.status_bar_readout();
        let sb_rect = Rect::new(0.0, y_end, w, STATUS_BAR_H);
        let mut sb = StatusBar::new(sb_rect).right_text("Ctrl+Shift+P Commands");
        if is_error {
            sb = sb.left_slot(move |ctx, r| {
                let st = TextStyle {
                    family: font::SANS.into(),
                    size: type_size::XS,
                    weight: Weight::Medium,
                    color: ctx.theme.danger_fg(),
                };
                let disp = atrium_chrome::truncate_to_width(&status_msg, &st, r.w());
                if !disp.is_empty() {
                    let m = Node::measure_text(&disp, &st);
                    ctx.add(Node::Text {
                        rect: Rect::new(r.x(), r.y() + (r.h() - m.h) / 2.0, m.w, m.h),
                        content: disp,
                        style: st,
                    });
                }
            });
        } else {
            sb = sb.status_text(status_msg);
        }
        sb.render(ctx);

        // ── Universal Command Palette Overlay (Ctrl+Shift+P) ──
        let entries = palette_entries();
        let view_cmd = self.clone();
        CommandPalette::new(self.palette.clone(), &entries, w, h, move |cmd| {
            view_cmd.execute_command(cmd);
        })
        .placeholder("Jump to a settings page or action…")
        .render(ctx);
    }
}

impl CuriaView {
    fn network(&self, ctx: &mut Ctx, x0: f32, pw: f32, y0: f32, y_end: f32) {
        let p = self.page.get_cloned();
        let t = ctx.theme;
        let mut y = y0 + em(18.0);
        text(ctx, x0, y + em(12.0), "Network", type_size::MD, Weight::Semibold, t.text_primary());
        y += em(36.0);

        // Single-CTA priority across the entire Network page (<= 1 accent_fill in every state):
        // trust_prompt > asking (passphrase/enterprise Join) > ip_editing > dns_editing > captive portal > wired sign-in.
        let primary_trust = p.trusting.is_some();
        let primary_ask = !primary_trust && p.asking.is_some();
        let primary_ip = !primary_trust && !primary_ask && p.show_details && p.ip_editing.is_some();
        let primary_dns = !primary_trust && !primary_ask && !primary_ip && p.show_details && p.dns_editing;
        let primary_portal = !primary_trust && !primary_ask && !primary_ip && !primary_dns && p.sign_in_offer() == Some(true);
        let primary_wired = !primary_trust && !primary_ask && !primary_ip && !primary_dns && !primary_portal;

        // Status card.
        let ch = em(64.0);
        card(ctx, x0, y, pw, ch);
        let s = p.status.as_ref().filter(|_| p.reachable);
        let g = match s {
            None => ph::WIFI_SLASH,
            Some(s) if matches!(s.online, Online::No | Online::Captive) && s.link != Link::None => ph::WIFI_X,
            Some(s) => match s.link {
                Link::None => ph::WIFI_SLASH,
                Link::Wired => ph::PLUGS_CONNECTED,
                Link::Wifi => bars_glyph(s.bars.unwrap_or(4)),
            },
        };
        icon(ctx, x0 + em(16.0), y + (ch - 20.0) / 2.0, g, 20.0, t.text_secondary());
        let (head, sub) = headline(p.status.as_ref(), p.reachable);
        match &sub {
            Some(sub) => {
                text(ctx, x0 + em(52.0), y + em(23.0), &head, type_size::MD, Weight::Medium, t.text_primary());
                text(ctx, x0 + em(52.0), y + em(43.0), sub, type_size::SM, Weight::Regular, t.text_secondary());
            }
            None => {
                text(ctx, x0 + em(52.0), y + ch / 2.0, &head, type_size::MD, Weight::Medium, t.text_primary());
            }
        }
        let mut bx = x0 + pw - em(16.0);
        if s.is_some_and(|s| s.link == Link::Wifi) {
            let label = "Disconnect";
            let bw = width(label, type_size::SM, Weight::Medium) + em(24.0);
            bx -= bw;
            let pg = self.page.clone();
            button(ctx, bx, y + (ch - em(30.0)) / 2.0, label, Look::Secondary, true, move || with(&pg, NetPage::leave));
            bx -= em(8.0);
        }
        // The network's sign-in page (atrium-net.md §8.1): the thing to do
        // when the probe saw a portal, else offered quietly.
        if let Some(needed) = p.sign_in_offer() {
            let label = "Sign in to network";
            let bw = width(label, type_size::SM, Weight::Medium) + em(24.0);
            bx -= bw;
            let pg = self.page.clone();
            let look = if needed && primary_portal { Look::Primary } else if needed { Look::Secondary } else { Look::Ghost };
            button(ctx, bx, y + (ch - em(30.0)) / 2.0, label, look, true, move || {
                let token = pergola::clipboard::current_activation();
                with(&pg, |p| p.sign_in(token))
            });
        }
        y += ch + em(20.0);
        if !p.reachable {
            return;
        }

        if p.trusting.is_some() {
            y = self.trust_prompt(ctx, &p, x0, pw, y, primary_trust);
        }

        // Wired 802.1X (wifi.md §7.5): a port whose switch asks to sign in.
        if let Some(i) = p.wired_port() {
            text(ctx, x0, y + em(10.0), "Wired network", type_size::SM, Weight::Semibold, t.text_secondary());
            y += em(28.0);
            let rh = em(44.0);
            card(ctx, x0, y, pw, rh);
            icon(ctx, x0 + em(12.0), y + (rh - 16.0) / 2.0, ph::PLUGS_CONNECTED, 16.0, t.text_secondary());
            let port = format!("Ethernet ({})", i.name);
            text(ctx, x0 + em(40.0), y + rh / 2.0, &port, type_size::SM, Weight::Medium, t.text_primary());
            let lx = x0 + em(40.0) + width(&port, type_size::SM, Weight::Medium) + em(16.0);
            text(ctx, lx, y + rh / 2.0, &crate::network::wired_label(i).unwrap_or_default(), type_size::SM, Weight::Regular, t.text_secondary());
            let state = i.dot1x.as_deref().unwrap_or("");
            let open = p.asking.as_deref() == Some(crate::network::WIRED);
            let mut bx = x0 + pw - em(12.0);
            let by = y + (rh - em(30.0)) / 2.0;
            if state == "authorized" || state == "failed" || state == "running" {
                let label = "Forget sign-in";
                bx -= width(label, type_size::SM, Weight::Medium) + em(24.0);
                let pg = self.page.clone();
                button(ctx, bx, by, label, Look::Ghost, true, move || with(&pg, NetPage::forget_wired));
                bx -= em(8.0);
            }
            let label = if state == "needed" { "Sign in…" } else { "Change sign-in…" };
            bx -= width(label, type_size::SM, Weight::Medium) + em(24.0);
            let pg = self.page.clone();
            let look = if primary_wired && (state == "needed" || state == "failed") { Look::Primary } else { Look::Secondary };
            button(ctx, bx, by, label, look, !open, move || with(&pg, NetPage::sign_in_wired));
            y += rh;
            if open && p.ent.is_some() {
                y = self.enterprise_sheet(ctx, &p, x0, pw, y, primary_ask);
            }
            y += em(18.0);
        }

        // Networks around.
        text(ctx, x0, y + em(10.0), "Wi-Fi networks", type_size::SM, Weight::Semibold, t.text_secondary());
        {
            let pg = self.page.clone();
            let label = "Scan again";
            let bw = width(label, type_size::SM, Weight::Medium) + em(24.0);
            button(ctx, x0 + pw - bw, y - em(5.0), label, Look::Ghost, true, move || with(&pg, |p| p.wants.push(crate::network::Want::Scan)));
        }
        y += em(28.0);
        let rh = em(38.0);
        let listed = p.listed();
        if listed.is_empty() {
            let msg = if p.scanned { "No networks found" } else { "Looking for networks…" };
            text(ctx, x0 + em(12.0), y + rh / 2.0, msg, type_size::SM, Weight::Regular, t.text_tertiary());
            y += rh;
        }
        for n in listed.into_iter().take(8) {
            let ssid = n.ssid.clone();
            let pg = self.page.clone();
            let on = p.is_connected(&n.ssid);
            let row_bg = if on { t.accent_bg() } else { Color::TRANSPARENT };
            let row_hov = if on { t.state_hover().over(t.accent_bg()) } else { t.state_hover() };
            area(ctx, Rect::new(x0, y, pw, rh), 6.0, row_bg, row_hov, move || with(&pg, |p| p.pick(&ssid)));
            icon(ctx, x0 + em(12.0), y + (rh - 16.0) / 2.0, bars_glyph(n.bars), 16.0, if on { t.accent_fg() } else { t.text_secondary() });
            text(ctx, x0 + em(40.0), y + rh / 2.0, &name(&n.ssid), type_size::SM, if on { Weight::Semibold } else { Weight::Regular }, if on { t.accent_fg() } else { t.text_primary() });
            let mut right = security_label(&n.security).to_string();
            if on {
                right = format!("Connected · {right}");
            } else if p.joining.as_deref() == Some(n.ssid.as_slice()) {
                right = format!("Joining… · {right}");
            } else if n.known {
                right = format!("Saved · {right}");
            }
            let rw = width(&right, type_size::SM, Weight::Regular);
            text(ctx, x0 + pw - rw - em(12.0), y + rh / 2.0, &right, type_size::SM, Weight::Regular, t.text_secondary());
            ctx.pop();
            y += rh;
            if p.asking.as_deref() == Some(n.ssid.as_slice()) && p.ent.is_some() {
                y = self.enterprise_sheet(ctx, &p, x0, pw, y, primary_ask);
            } else if p.asking.as_deref() == Some(n.ssid.as_slice()) {
                let fy = y + em(4.0);
                let fx = x0 + em(40.0);
                let fw = (pw - em(260.0)).clamp(em(160.0), em(320.0));
                self.cred.clone().at(fx, fy).size(fw, em(32.0)).render(ctx);
                let pg = self.page.clone();
                let bx = fx + fw + em(12.0);
                let ready = p.joining.is_none() && p.armed.is_none() && p.field_up;
                let jw = button(ctx, bx, fy + em(1.0), "Join", if primary_ask { Look::Primary } else { Look::Secondary }, ready, move || {
                    with(&pg, |p| p.join_pressed(std::time::Instant::now()));
                });
                let pg = self.page.clone();
                button(ctx, bx + jw + em(8.0), fy + em(1.0), "Cancel", Look::Ghost, true, move || {
                    with(&pg, NetPage::cancel_ask);
                });
                y += em(44.0);
                if !p.field_up {
                    // Arca's side (limend, arca-ui) is away: say so rather than
                    // show a field that silently takes nothing.
                    text(ctx, fx, y - em(2.0), "The passphrase field is not available right now; trying again…", type_size::XS, Weight::Regular, t.text_tertiary());
                    y += em(20.0);
                }
            }
        }
        y += em(18.0);

        // Saved networks.
        text(ctx, x0, y + em(10.0), "Saved networks", type_size::SM, Weight::Semibold, t.text_secondary());
        y += em(28.0);
        if p.profiles.is_empty() {
            text(ctx, x0 + em(12.0), y + em(20.0), "None yet: join one above", type_size::SM, Weight::Regular, t.text_tertiary());
            y += em(40.0);
        }
        let sh = em(44.0);
        for pr in p.profiles.iter().take(6) {
            rect(ctx, x0, y + sh - 1.0, pw, 1.0, t.border_default(), 0.0);
            text(ctx, x0 + em(12.0), y + sh / 2.0, &name(&pr.ssid), type_size::SM, Weight::Medium, t.text_primary());
            let by = y + (sh - em(30.0)) / 2.0;
            let mut bx = x0 + em(156.0);
            let ssid = pr.ssid.clone();
            let pg = self.page.clone();
            let on = pr.auto;
            bx += button(ctx, bx, by, if on { "Auto-join: on" } else { "Auto-join: off" }, if on { Look::Active } else { Look::Secondary }, true, move || with(&pg, |p| p.set_auto(&ssid, !on))) + em(6.0);
            let (ssid, pg, m) = (pr.ssid.clone(), self.page.clone(), pr.metered);
            bx += button(ctx, bx, by, if m { "Metered" } else { "Not metered" }, if m { Look::Active } else { Look::Secondary }, true, move || with(&pg, |p| p.set_metered(&ssid, !m))) + em(6.0);
            let mi = MAC_POLICIES.iter().position(|(k, _)| *k == pr.mac).unwrap_or(0);
            let (ssid, pg) = (pr.ssid.clone(), self.page.clone());
            let short = ["Address: per network", "Address: new each time", "Address: device's own"][mi];
            bx += button(ctx, bx, by, short, Look::Secondary, true, move || with(&pg, |p| p.set_mac(&ssid, (mi + 1) % MAC_POLICIES.len()))) + em(6.0);
            let (ssid1, pg1) = (pr.ssid.clone(), self.page.clone());
            let (ssid2, pg2) = (pr.ssid.clone(), self.page.clone());
            priority_stepper(
                ctx,
                bx,
                by,
                pr.prio,
                move || with(&pg1, |p| p.bump_prio(&ssid1, -1)),
                move || with(&pg2, |p| p.bump_prio(&ssid2, 1)),
            );
            let asking = p.confirm_forget.as_deref() == Some(pr.ssid.as_slice());
            let label = if asking { "Forget it" } else { "Forget" };
            let fw = width(label, type_size::SM, Weight::Medium) + em(24.0);
            let (ssid, pg) = (pr.ssid.clone(), self.page.clone());
            button(ctx, x0 + pw - fw, by, label, if asking { Look::Danger } else { Look::Ghost }, true, move || with(&pg, |p| p.forget(&ssid)));
            y += sh;
        }
        y += em(16.0);

        // Details.
        {
            let pg = self.page.clone();
            let label = if p.show_details { "Hide details" } else { "Show details" };
            button(ctx, x0, y, label, Look::Ghost, true, move || with(&pg, NetPage::toggle_details));
            y += em(36.0);
        }
        if p.show_details {
            // Interfaces, IP settings and DNS servers scroll: the rows that
            // open to type in can run past the window's foot.
            let top = y;
            let content = pergola::view::Draw(|ctx: &mut Ctx| {
                let t = ctx.theme;
                let g = ctx.push(Node::stack(pergola::geom::Axis::Vertical, Rect::new(0.0, 0.0, pw, 0.0), 0.0));
                ctx.set_flex(g, FlexStyle { free: true, ..FlexStyle::default() });
                let mut y = em(4.0);
                for i in &p.ifaces {
                    let line = format!(
                        "{}{}: {} · {} · router {} · DNS {}{}",
                        i.name,
                        if i.wifi { " (Wi-Fi)" } else { "" },
                        i.link,
                        i.addr.clone().unwrap_or_else(|| "no address".into()),
                        i.router.clone().unwrap_or_else(|| "none".into()),
                        if i.dns.is_empty() { "none".to_string() } else { i.dns.join(", ") },
                        if i.egress { " · default route" } else { "" }
                    );
                    text(ctx, em(12.0), y + em(10.0), &line, type_size::SM, Weight::Regular, t.text_secondary());
                    y += em(22.0);
                    if !i.addrs6.is_empty() {
                        text(ctx, em(24.0), y + em(10.0), &format!("IPv6 {}", i.addrs6.join(", ")), type_size::SM, Weight::Regular, t.text_tertiary());
                        y += em(22.0);
                    }
                }
                y += em(12.0);
                y = self.ip_settings(ctx, &p, 0.0, pw, y, primary_ip, primary_dns) + em(8.0);
                if let Some(Node::Stack { rect, .. }) = ctx.tree.get_mut(g) {
                    rect.size.h = y;
                }
                ctx.pop();
            });
            ScrollView::new(self.net_scroll.clone(), Rect::new(x0, top, pw, (y_end - top - em(8.0)).max(em(60.0))), content)
                .key(96)
                .backdrop(t.bg_canvas())
                .emit(ctx);
        }

        // The system picker, over the window, while the sheet asks for a file.
        if p.pick.is_some() {
            let (w, h) = self.size.get();
            let id = ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: Color::TRANSPARENT, radius: 0.0 });
            ctx.slot(id, crate::vpn::PICK_SLOT);
        }
    }
}

impl CuriaView {
    /// IP settings (curia.md §3): a fixed address for each saved network
    /// and wired port, and the machine's own DNS servers. Under "Show
    /// details", as most people never need them.
    ///
    /// A work or campus network (802.1X, wifi.md §7.4): username, Arca's
    /// password field, the sign-in method, and how its server is checked.
    fn enterprise_sheet(&self, ctx: &mut Ctx, p: &NetPage, x0: f32, pw: f32, mut y: f32, allow_primary: bool) -> f32 {
        let t = ctx.theme;
        let Some(f) = &p.ent else { return y };
        let fx = x0 + em(40.0);
        let fw = ((pw - em(120.0)) / 2.0).clamp(em(150.0), em(260.0));
        let fy = y + em(4.0);
        let fields = (self.net_fields[5].clone(), self.net_fields[6].clone(), self.net_fields[7].clone());
        let join = {
            let (pg, fields) = (self.page.clone(), fields.clone());
            move || {
                let v = |m: &Mutable<TextEdit>| m.get_cloned().text().to_string();
                let (u, d, a) = (v(&fields.0), v(&fields.1), v(&fields.2));
                with(&pg, |p| p.ent_join_pressed(&u, &d, &a, std::time::Instant::now()));
            }
        };
        let submit = join.clone();
        pergola::widgets::TextField::new(self.net_fields[5].clone())
            .placeholder("Username (e.g. alice@corp.example)")
            .autofocus(true)
            .at(fx, fy)
            .width(fw)
            .on_submit(move |_| submit())
            .render(ctx);
        let rx = fx + fw + em(32.0);
        if f.tls() {
            // No password: a key made in Arca, certified by the network.
            let (pg, user) = (self.page.clone(), self.net_fields[5].clone());
            let label = if f.request.is_some() { "Make a new request" } else { "Make a certificate request" };
            button(ctx, rx, fy + em(1.0), label, Look::Secondary, p.joining.is_none(), move || {
                let u = user.get_cloned().text().to_string();
                with(&pg, |p| p.request_certificate(&u))
            });
        } else {
            // Arca draws its key badge left of the field's rect.
            self.cred.clone().at(rx, fy).size(fw, em(32.0)).render(ctx);
        }
        y = fy + em(40.0);
        let pg = self.page.clone();
        let mut bx = fx;
        bx += button(ctx, bx, y, &format!("Sign-in: {}", EAP_METHODS[f.method].1), Look::Secondary, true, move || with(&pg, NetPage::next_method)) + em(8.0);
        let check = match (f.check, &f.ca) {
            (Check::FirstJoin, _) => "Check server: ask on first join".to_string(),
            (Check::System, _) => "Check server: system certificates".to_string(),
            (Check::CaFile, Some((n, _))) => format!("Check server: CA {n}"),
            (Check::CaFile, None) => "Check server: CA file…".to_string(),
        };
        let pg = self.page.clone();
        bx += button(ctx, bx, y, &check, Look::Secondary, p.pick.is_none(), move || with(&pg, NetPage::next_check)) + em(8.0);
        pergola::widgets::TextField::new(self.net_fields[6].clone())
            .placeholder(if f.check == Check::FirstJoin { "Server's domain (optional)" } else { "Server's domain (needed)" })
            .at(bx, y)
            .width((rx + fw - bx).max(em(140.0)))
            .render(ctx);
        y += em(40.0);
        // Only the tunnelled methods have an outer identity of their own.
        if !f.tls() {
            pergola::widgets::TextField::new(self.net_fields[7].clone())
                .placeholder("Anonymous identity (optional, e.g. anonymous@corp.example)")
                .at(fx, y)
                .width(rx + fw - fx)
                .render(ctx);
            y += em(40.0);
        }
        if let (true, Some((_, pem))) = (f.tls(), &f.request) {
            let lines: Vec<&str> = pem.lines().collect();
            let mh = em(40.0) + em(13.0) * lines.len() as f32 + em(44.0);
            card(ctx, fx, y, rx + fw - fx, mh);
            text(ctx, fx + em(12.0), y + em(18.0), "Give your IT team this certificate request, then import what they sign. The key stays in Arca.", type_size::SM, Weight::Regular, t.text_secondary());
            for (i, l) in lines.iter().enumerate() {
                text(ctx, fx + em(12.0), y + em(40.0) + em(13.0) * i as f32, l, type_size::XS, Weight::Regular, t.text_primary());
            }
            let by = y + mh - em(40.0);
            let pem2 = pem.clone();
            let mut bx = fx + em(12.0);
            bx += button(ctx, bx, by, "Copy the request", Look::Secondary, true, move || {
                let _ = pergola::clipboard::copy_text(&pem2, false);
            }) + em(8.0);
            let pg = self.page.clone();
            let label = match &f.cert {
                Some((n, _)) => format!("Signed certificate: {n}"),
                None => "Import the signed certificate…".to_string(),
            };
            button(ctx, bx, by, &label, Look::Secondary, p.pick.is_none(), move || with(&pg, NetPage::import_certificate));
            y += mh + em(8.0);
        }
        let ready = p.joining.is_none() && p.armed.is_none() && p.pick.is_none() && if f.tls() { f.cert.is_some() } else { p.field_up };
        let verb = if p.asking.as_deref() == Some(crate::network::WIRED) { "Sign in" } else { "Join" };
        let jw = button(ctx, fx, y, verb, if allow_primary { Look::Primary } else { Look::Secondary }, ready, join);
        let pg = self.page.clone();
        button(ctx, fx + jw + em(8.0), y, "Cancel", Look::Ghost, true, move || with(&pg, NetPage::cancel_ask));
        y += em(40.0);
        if !p.field_up && !f.tls() {
            text(ctx, fx, y - em(2.0), "The password field is not available right now; trying again…", type_size::XS, Weight::Regular, t.text_tertiary());
            y += em(20.0);
        }
        y
    }

    /// A first join stopped at the server's certificate: what it is, and
    /// "Trust this server" (pinned for this network only).
    fn trust_prompt(&self, ctx: &mut Ctx, p: &NetPage, x0: f32, pw: f32, mut y: f32, allow_primary: bool) -> f32 {
        let t = ctx.theme;
        let Some((ssid, seen)) = &p.trusting else { return y };
        let h = em(150.0);
        card(ctx, x0, y, pw, h);
        let tx = x0 + em(16.0);
        text(ctx, tx, y + em(20.0), &format!("Trust the server of {}?", name(ssid)), type_size::MD, Weight::Semibold, t.text_primary());
        let names = if seen.names.is_empty() { seen.subject.clone() } else { seen.names.join(", ") };
        let lines = [
            format!("Server: {names}"),
            format!("Issued by {} · valid until {}", if seen.issuer.is_empty() { "?" } else { &seen.issuer }, if seen.not_after.is_empty() { "?" } else { &seen.not_after }),
            format!("SHA-256 {}", seen.sha256.iter().take(16).map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")),
            "Ask your network's IT team if this is their server. Your password is sent only once you trust it.".to_string(),
        ];
        for (i, l) in lines.iter().enumerate() {
            let c = if i == 3 { t.text_tertiary() } else { t.text_secondary() };
            text(ctx, tx, y + em(44.0 + 18.0 * i as f32), l, type_size::SM, Weight::Regular, c);
        }
        let by = y + h - em(40.0);
        let pg = self.page.clone();
        let w = button(ctx, tx, by, "Trust this server", if allow_primary { Look::Primary } else { Look::Secondary }, p.joining.is_none(), move || with(&pg, NetPage::trust));
        let pg = self.page.clone();
        button(ctx, tx + w + em(8.0), by, "Don't trust", Look::Ghost, true, move || with(&pg, NetPage::dont_trust));
        y += h + em(16.0);
        y
    }

    #[allow(clippy::too_many_arguments)]
    fn ip_settings(&self, ctx: &mut Ctx, p: &NetPage, x0: f32, pw: f32, mut y: f32, primary_ip: bool, primary_dns: bool) -> f32 {
        let t = ctx.theme;
        text(ctx, x0, y + em(10.0), "IP settings", type_size::SM, Weight::Semibold, t.text_secondary());
        y += em(28.0);
        let mut targets: Vec<(Target, String)> = p.profiles.iter().take(6).map(|pr| (Target::Wifi(pr.ssid.clone()), format!("{} (Wi-Fi)", name(&pr.ssid)))).collect();
        targets.extend(p.ifaces.iter().filter(|i| !i.wifi).map(|i| (Target::Wired(i.name.clone()), format!("{} (Ethernet)", i.name))));
        let rh = em(36.0);
        for (tg, label) in targets {
            let m = p.manual_of(&tg).cloned();
            text(ctx, x0 + em(12.0), y + rh / 2.0, &label, type_size::SM, Weight::Medium, t.text_primary());
            let now = match &m {
                Some(m) => format!("Fixed: {}/{}", m.addr, m.prefix),
                None => "Automatic (DHCP)".to_string(),
            };
            text(ctx, x0 + em(220.0), y + rh / 2.0, &now, type_size::SM, Weight::Regular, t.text_secondary());
            let open = p.ip_editing.as_ref() == Some(&tg);
            let label = if open { "Close" } else { "Change" };
            let bw = width(label, type_size::SM, Weight::Medium) + em(24.0);
            let (pg, f, vals, tg2) = (self.page.clone(), self.net_fields.clone(), manual_fields(m.as_ref()), tg.clone());
            button(ctx, x0 + pw - bw, y + (rh - em(30.0)) / 2.0, label, Look::Ghost, true, move || {
                for (i, v) in vals.iter().enumerate() {
                    f[i].set(TextEdit::new(v));
                }
                with(&pg, |p| p.edit_ip(tg2.clone()));
            });
            y += rh;
            if open {
                let fx = x0 + em(24.0);
                let fy = y + em(2.0);
                let widths = [em(170.0), em(130.0), em(190.0)];
                let holders = ["e.g. 192.168.1.20/24", "Router", "DNS servers (optional)"];
                let mut x = fx;
                for i in 0..3 {
                    let (pg, f) = (self.page.clone(), self.net_fields.clone());
                    pergola::widgets::TextField::new(self.net_fields[i].clone())
                        .placeholder(holders[i])
                        .autofocus(i == 0)
                        .at(x, fy)
                        .width(widths[i])
                        .on_submit(move |_| {
                            let v: Vec<String> = f.iter().take(3).map(|s| s.get_cloned().text().to_string()).collect();
                            with(&pg, |p| p.save_ip(false, &v[0], &v[1], &v[2]));
                        })
                        .render(ctx);
                    x += widths[i] + em(8.0);
                }
                let by = fy + em(40.0);
                let (pg, f) = (self.page.clone(), self.net_fields.clone());
                let mut bx = fx;
                bx += button(ctx, bx, by, "Use this address", if primary_ip { Look::Primary } else { Look::Secondary }, true, move || {
                    let v: Vec<String> = f.iter().take(3).map(|s| s.get_cloned().text().to_string()).collect();
                    with(&pg, |p| p.save_ip(false, &v[0], &v[1], &v[2]));
                }) + em(8.0);
                let pg = self.page.clone();
                bx += button(ctx, bx, by, "Automatic", Look::Secondary, m.is_some(), move || with(&pg, |p| p.save_ip(true, "", "", ""))) + em(8.0);
                let pg = self.page.clone();
                button(ctx, bx, by, "Cancel", Look::Ghost, true, move || with(&pg, NetPage::cancel_edit));
                y = by + em(38.0);
                if let Some(e) = &p.edit_error {
                    text(ctx, fx, y + em(6.0), e, type_size::XS, Weight::Regular, t.danger_fg());
                    y += em(22.0);
                }
            }
        }
        // The machine's own DNS servers.
        let now = match (&p.dns_tls, p.own_dns.is_empty()) {
            (_, true) => "Each network's own".to_string(),
            (Some(n), false) => format!("{}, encrypted ({n})", p.own_dns.join(", ")),
            (None, false) => p.own_dns.join(", "),
        };
        text(ctx, x0 + em(12.0), y + rh / 2.0, "DNS servers", type_size::SM, Weight::Medium, t.text_primary());
        text(ctx, x0 + em(220.0), y + rh / 2.0, &now, type_size::SM, Weight::Regular, t.text_secondary());
        let label = if p.dns_editing { "Close" } else { "Change" };
        let bw = width(label, type_size::SM, Weight::Medium) + em(24.0);
        let (pg, f, ft, cur, curt) = (self.page.clone(), self.net_fields[3].clone(), self.net_fields[4].clone(), p.own_dns.join(", "), p.dns_tls.clone().unwrap_or_default());
        button(ctx, x0 + pw - bw, y + (rh - em(30.0)) / 2.0, label, Look::Ghost, true, move || {
            f.set(TextEdit::new(&cur));
            ft.set(TextEdit::new(&curt));
            with(&pg, NetPage::edit_dns);
        });
        y += rh;
        if p.dns_editing {
            let fx = x0 + em(24.0);
            let fy = y + em(2.0);
            let fw = em(300.0);
            let pg = self.page.clone();
            pergola::widgets::TextField::new(self.net_fields[3].clone())
                .placeholder("e.g. 9.9.9.9, 2620:fe::fe (empty: each network's)")
                .autofocus(true)
                .at(fx, fy)
                .width(fw)
                .on_submit({
                    let ft = self.net_fields[4].clone();
                    move |v| {
                        let n = ft.get_cloned().text().to_string();
                        with(&pg, |p| p.save_dns(v, &n))
                    }
                })
                .render(ctx);
            // Encrypted DNS (DNS over TLS): the name on the servers'
            // certificate. Strict: no plain DNS if it doesn't match.
            let ty = fy + em(40.0);
            text(ctx, fx, ty + em(8.0), "Encrypted (DNS over TLS)", type_size::SM, Weight::Medium, t.text_primary());
            let ty = ty + em(22.0);
            let (pg, f) = (self.page.clone(), self.net_fields[3].clone());
            pergola::widgets::TextField::new(self.net_fields[4].clone())
                .placeholder("server name, e.g. dns.quad9.net (empty: off)")
                .at(fx, ty)
                .width(fw)
                .on_submit(move |n| {
                    let v = f.get_cloned().text().to_string();
                    with(&pg, |p| p.save_dns(&v, n))
                })
                .render(ctx);
            let (pg, f, ft) = (self.page.clone(), self.net_fields[3].clone(), self.net_fields[4].clone());
            let bx = fx + fw + em(8.0);
            let sw = button(ctx, bx, fy + em(1.0), "Save", if primary_dns { Look::Primary } else { Look::Secondary }, true, move || {
                let v = f.get_cloned().text().to_string();
                let n = ft.get_cloned().text().to_string();
                with(&pg, |p| p.save_dns(&v, &n));
            });
            let pg = self.page.clone();
            button(ctx, bx + sw + em(8.0), fy + em(1.0), "Cancel", Look::Ghost, true, move || with(&pg, NetPage::cancel_edit));
            y = ty + em(40.0);
            text(ctx, fx, y + em(6.0), "With a name, lookups go only to these servers over TLS. If their certificate doesn't match, nothing resolves.", type_size::XS, Weight::Regular, t.text_secondary());
            y += em(22.0);
            if let Some(e) = &p.edit_error {
                text(ctx, fx, y + em(6.0), e, type_size::XS, Weight::Regular, t.danger_fg());
                y += em(22.0);
            }
        }
        y
    }

    /// The Devices page (curia.md §3a): what dispensatord decided for each
    /// device. Read-only.
    fn devices(&self, ctx: &mut Ctx, x0: f32, pw: f32, y0: f32, y_end: f32) {
        let d = self.devs.get_cloned();
        let t = ctx.theme;
        let mut y = y0 + em(18.0);
        text(ctx, x0, y + em(12.0), "Devices", type_size::MD, Weight::Semibold, t.text_primary());
        y += em(32.0);
        text(ctx, x0, y + em(10.0), &d.summary(), type_size::SM, Weight::Regular, t.text_secondary());
        y += em(26.0);
        let sb_open = matches!(
            self.secure_boot.get_cloned().phase,
            crate::secure_boot::EnrolPhase::AwaitingTypedConfirmation { .. }
        );
        let gpu_open = matches!(
            self.gpu_trial.get_cloned().phase,
            crate::gpu_trial::TrialArmPhase::Confirming
        );
        let sk_open = matches!(
            self.security_keys.get_cloned().phase,
            crate::security_keys::KeyPhase::Adding { .. }
        );
        let fde_open = matches!(
            self.fde.get_cloned().phase,
            crate::fde::FdePhase::EnteringPin { .. }
        );
        if sb_open && gpu_open {
            crate::gpu_trial::with_gpu(&self.gpu_trial, crate::gpu_trial::GpuTrialSection::cancel);
        }
        if (sb_open || gpu_open) && sk_open {
            crate::security_keys::with_sk(
                &self.security_keys,
                crate::security_keys::SecurityKeysSection::cancel,
            );
        }
        if (sb_open || gpu_open || sk_open) && fde_open {
            crate::fde::with_fde(&self.fde, crate::fde::DiskEncryptionSection::cancel);
        }
        self.secure_boot_section(ctx, x0, pw, &mut y);
        self.gpu_trial_section(ctx, x0, pw, &mut y);
        self.security_keys_section(ctx, x0, pw, &mut y);
        self.fde_section(ctx, x0, pw, &mut y);
        let rows = d.rows();
        if rows.is_empty() {
            return;
        }
        let rh = em(36.0);
        let devs = self.devs.clone();
        let list = d.devices().to_vec();
        VirtualList::new(self.dev_scroll.clone(), Rect::new(x0, y, pw, (y_end - y - em(8.0)).max(rh)), rows.len(), rh, move |i, ctx| {
            let t = ctx.theme;
            let row = ctx.push(Node::stack(pergola::geom::Axis::Vertical, Rect::new(0.0, 0.0, pw, rh), 0.0));
            ctx.set_flex(row, FlexStyle { free: true, ..FlexStyle::default() });
            match &rows[i] {
                Row::Header { group, count } => {
                    text(ctx, 0.0, rh * 0.6, &format!("{} · {count}", group.title()), type_size::SM, Weight::Semibold, t.text_secondary());
                }
                Row::Device(k) => {
                    let dev = &list[*k];
                    let (dv, k2) = (devs.clone(), *k);
                    let open = d.is_open(dev);
                    area(ctx, Rect::new(0.0, 1.0, pw, rh - 2.0), 6.0, if open { t.accent_bg() } else { Color::TRANSPARENT }, t.state_hover(), move || with_devs(&dv, |p| p.toggle(k2)));
                    let warn = Group::of(dev) == Group::Nobody;
                    icon(ctx, em(12.0), (rh - 14.0) / 2.0, if open { ph::CARET_DOWN } else { ph::CARET_RIGHT }, 14.0, t.text_tertiary());
                    let mut x = em(34.0);
                    if let Some(k) = devices::kind(dev) {
                        text(ctx, x, rh / 2.0, k, type_size::SM, Weight::Medium, t.text_primary());
                        x += width(k, type_size::SM, Weight::Medium) + em(8.0);
                    }
                    text(ctx, x, rh / 2.0, &dev.name, type_size::SM, Weight::Regular, t.text_secondary());
                    let right = devices::owner_line(&dev.owner);
                    let rw = width(&right, type_size::SM, Weight::Regular);
                    text(ctx, pw - rw - em(12.0), rh / 2.0, &right, type_size::SM, Weight::Regular, if warn { t.warning_fg() } else { t.text_secondary() });
                    ctx.pop();
                }
                Row::Detail(s) => {
                    text(ctx, em(34.0), rh / 2.0, s, type_size::XS, Weight::Regular, t.text_tertiary());
                }
                Row::Toggle { group, count, shown } => {
                    let label = match (group, *shown, *count) {
                        (Group::Kernel, true, _) => "Hide FreeBSD's devices".to_string(),
                        (Group::Kernel, false, 1) => "Show the device FreeBSD drives".to_string(),
                        (Group::Kernel, false, n) => format!("Show the {n} devices FreeBSD drives"),
                        (_, true, _) => "Hide them".to_string(),
                        (_, false, 1) => "Show it".to_string(),
                        (_, false, n) => format!("Show all {n}"),
                    };
                    let (dv, g) = (devs.clone(), *group);
                    let w = width(&label, type_size::SM, Weight::Medium) + em(24.0);
                    area(ctx, Rect::new(0.0, 3.0, w, rh - 6.0), 6.0, Color::TRANSPARENT, t.state_hover(), move || with_devs(&dv, |p| p.toggle_group(g)));
                    text(ctx, em(12.0), rh / 2.0, &label, type_size::SM, Weight::Medium, t.accent_fg());
                    ctx.pop();
                }
                Row::Message(m) => {
                    text(ctx, em(12.0), rh / 2.0, m, type_size::SM, Weight::Regular, t.text_tertiary());
                }
            }
            ctx.pop();
        })
        .key(91)
        .backdrop(t.bg_canvas())
        .emit(ctx);
    }
}

pub fn with_disp(page: &Mutable<DispPage>, f: impl FnOnce(&mut DispPage)) {
    let mut p = page.get_cloned();
    f(&mut p);
    page.set(p);
}

impl CuriaView {
    /// The Display page (curia.md §11): light or dark, text size, and each
    /// monitor's UI size, resolution and place, over forum-wm's settings
    /// socket.
    fn display(&self, ctx: &mut Ctx, x0: f32, pw: f32, y0: f32, y_end: f32) {
        let d = self.disp.get_cloned();
        let t = ctx.theme;
        let mut y = y0 + em(18.0);
        text(ctx, x0, y + em(12.0), "Display", type_size::MD, Weight::Semibold, t.text_primary());
        y += em(36.0);
        let s = match &d.state {
            None => {
                text(ctx, x0, y + em(10.0), "Asking Forum for the display settings…", type_size::SM, Weight::Regular, t.text_tertiary());
                return;
            }
            Some(Err(why)) => {
                let ch = em(64.0);
                card(ctx, x0, y, pw, ch);
                icon(ctx, x0 + em(16.0), y + (ch - 20.0) / 2.0, ph::MONITOR, 20.0, t.text_secondary());
                text(ctx, x0 + em(52.0), y + em(23.0), "Display settings are not available", type_size::MD, Weight::Medium, t.text_primary());
                text(ctx, x0 + em(52.0), y + em(43.0), &format!("{why}; trying again"), type_size::SM, Weight::Regular, t.text_secondary());
                return;
            }
            Some(Ok(s)) => s.clone(),
        };
        // The resolution waiting to be kept (only Primary CTA on Display page).
        if let Some(left) = d.trial_left(std::time::Instant::now()) {
            let ch = em(48.0);
            card(ctx, x0, y, pw, ch);
            text(ctx, x0 + em(16.0), y + ch / 2.0, &format!("Keep this resolution? Going back in {left} s"), type_size::SM, Weight::Medium, t.text_primary());
            let (pg, pg2) = (self.disp.clone(), self.disp.clone());
            let bw = width("Go back", type_size::SM, Weight::Medium) + em(24.0);
            let kw = width("Keep", type_size::SM, Weight::Medium) + em(24.0);
            button(ctx, x0 + pw - bw - em(12.0), y + (ch - em(30.0)) / 2.0, "Go back", Look::Secondary, true, move || with_disp(&pg2, DispPage::revert_mode));
            button(ctx, x0 + pw - bw - kw - em(18.0), y + (ch - em(30.0)) / 2.0, "Keep", Look::Primary, true, move || with_disp(&pg, DispPage::keep_mode));
            y += ch + em(14.0);
        }

        // The rest scrolls: at a large text or UI size, or on a small mode,
        // the monitors' rows run past the window.
        let top = y;
        let content = pergola::view::Draw(|ctx: &mut Ctx| {
            let t = ctx.theme;
            let g = ctx.push(Node::stack(pergola::geom::Axis::Vertical, Rect::new(0.0, 0.0, pw, 0.0), 0.0));
            ctx.set_flex(g, FlexStyle { free: true, ..FlexStyle::default() });
            let mut y = em(2.0);
            let pad = em(16.0);
            let lx = pad + em(124.0);
            let avail_w = (pw - lx - pad).max(em(220.0));
            let label = |ctx: &mut Ctx, y: f32, l: &str| {
                text(ctx, pad, y + em(15.0), l, type_size::SM, Weight::Medium, ctx.theme.text_secondary());
            };

            // Appearance, Text Size, Dock & Dock Size elevated card.
            let gen_h = em(192.0);
            card(ctx, 0.0, y, pw, gen_h);
            let ry = y + em(14.0);
            label(ctx, ry, "Appearance");
            {
                let pg = self.disp.clone();
                segmented_row(
                    ctx,
                    lx,
                    ry,
                    avail_w,
                    vec!["Light".into(), "Dark".into()],
                    if s.dark { 1 } else { 0 },
                    move |idx| with_disp(&pg, |p| p.set_dark(idx == 1)),
                );
            }
            let ry2 = ry + em(44.0);
            label(ctx, ry2, "Text size");
            {
                let sizes = fresco_protocol::TEXT_SIZES;
                let labels: Vec<String> = sizes.iter().map(|&m| format!("{}%", m / 10)).collect();
                let cur = sizes.iter().position(|&m| m == s.text_size).unwrap_or(0);
                let pg = self.disp.clone();
                segmented_row(ctx, lx, ry2, avail_w, labels, cur, move |idx| {
                    if let Some(&m) = sizes.get(idx) {
                        with_disp(&pg, |p| p.set_text_size(m));
                    }
                });
            }
            let ry3 = ry2 + em(44.0);
            label(ctx, ry3, "Dock");
            {
                let pg = self.disp.clone();
                let cur = match s.dock_mode {
                    forum_ctl::DockMode::AutoHide => 0,
                    forum_ctl::DockMode::Always => 1,
                };
                segmented_row(
                    ctx,
                    lx,
                    ry3,
                    avail_w,
                    vec!["Auto-hide".into(), "Always visible".into()],
                    cur,
                    move |idx| {
                        let mode = if idx == 1 { forum_ctl::DockMode::Always } else { forum_ctl::DockMode::AutoHide };
                        with_disp(&pg, |p| p.set_dock_mode(mode));
                    },
                );
            }
            let ry4 = ry3 + em(44.0);
            label(ctx, ry4, "Dock size");
            {
                let pcts = forum_ctl::DOCK_SIZE_PERCENTS;
                let labels: Vec<String> = pcts
                    .iter()
                    .map(|&p| match p {
                        8 => "Small (8%)".into(),
                        10 => "Default (10%)".into(),
                        12 => "Large (12%)".into(),
                        15 => "XL (15%)".into(),
                        other => format!("{other}%"),
                    })
                    .collect();
                let cur_pct = if pcts.contains(&s.dock_size_pct) {
                    s.dock_size_pct
                } else {
                    forum_ctl::DOCK_SIZE_DEFAULT_PCT
                };
                let cur = pcts.iter().position(|&p| p == cur_pct).unwrap_or(1);
                let pg = self.disp.clone();
                segmented_row(ctx, lx, ry4, avail_w, labels, cur, move |idx| {
                    if let Some(&pct) = pcts.get(idx) {
                        with_disp(&pg, |p| p.set_dock_size(pct));
                    }
                });
            }
            y += gen_h + em(16.0);

            if s.outputs.is_empty() {
                card(ctx, 0.0, y, pw, em(48.0));
                text(ctx, pad, y + em(24.0), "No monitor is connected (this session draws off-screen)", type_size::SM, Weight::Regular, t.text_tertiary());
                y += em(56.0);
            }
            let first = s.outputs.first().map(|o| o.output);
            for (i, o) in s.outputs.iter().enumerate() {
                let is_main = i == 0;
                let has_place = first.is_some() && i > 0;
                let mirroring = has_place && d.mirrors(o).is_some();
                let modes_len = if is_main && d.picking_mode { d.mode_choices().len().min(12) } else { 0 };
                let card_h = em(14.0)
                    + em(34.0) // header
                    + em(42.0) // UI size
                    + if is_main { em(38.0) + if d.picking_mode { modes_len as f32 * em(30.0) + em(8.0) } else { 0.0 } } else { 0.0 }
                    + if has_place { em(42.0) + if !mirroring { em(16.0) } else { 0.0 } } else { 0.0 }
                    + em(12.0);
                card(ctx, 0.0, y, pw, card_h);
                let mut cy = y + em(14.0);
                icon(ctx, pad, cy + em(4.0), ph::MONITOR, 16.0, t.text_secondary());
                text(ctx, pad + em(24.0), cy + em(12.0), &disp::output_name(i, o), type_size::MD, Weight::Semibold, t.text_primary());
                let right = if !o.present {
                    "Not connected".to_string()
                } else if let Some(m) = d.mirrors(o) {
                    format!("Shows Display {}", s.outputs.iter().position(|x| x.output == m).map_or(0, |k| k + 1))
                } else {
                    format!("{} × {} · scale {:.2}", o.rect.w, o.rect.h, o.scale_milli as f32 / 1000.0)
                };
                let rw = width(&right, type_size::SM, Weight::Regular);
                text(ctx, pw - pad - rw, cy + em(12.0), &right, type_size::SM, Weight::Regular, t.text_secondary());
                cy += em(34.0);

                label(ctx, cy, "UI size");
                {
                    let out = o.output;
                    let def = disp::default_ui_size(o);
                    let sizes = fresco_protocol::UI_SIZES;
                    let labels: Vec<String> = sizes
                        .iter()
                        .map(|&m| {
                            let mut l = disp::ui_size_label(m);
                            if m == def && m != 1000 {
                                l.push_str(" (default)");
                            }
                            l
                        })
                        .collect();
                    let cur = sizes.iter().position(|&m| m == o.ui_size_milli).unwrap_or(0);
                    let pg = self.disp.clone();
                    segmented_row(ctx, lx, cy, avail_w, labels, cur, move |idx| {
                        if let Some(&m) = sizes.get(idx) {
                            with_disp(&pg, |p| p.set_ui_size(out, m));
                        }
                    });
                }
                cy += em(42.0);

                // The resolution: forum-wm switches the main monitor's mode only.
                if is_main {
                    label(ctx, cy, "Resolution");
                    let cur = d.current_mode().map(|m| disp::mode_label(&m)).unwrap_or_else(|| "unknown".into());
                    text(ctx, lx, cy + em(15.0), &cur, type_size::SM, Weight::Regular, t.text_primary());
                    let cx = lx + width(&cur, type_size::SM, Weight::Regular) + em(16.0);
                    let pg = self.disp.clone();
                    button(ctx, cx, cy, if d.picking_mode { "Close" } else { "Change…" }, Look::Ghost, d.trial.is_none(), move || with_disp(&pg, DispPage::toggle_modes));
                    cy += em(38.0);
                    if d.picking_mode {
                        for m in d.mode_choices().into_iter().take(12) {
                            let pg = self.disp.clone();
                            let on = d.current_mode().is_some_and(|c| (c.width, c.height, c.refresh_mhz) == (m.width, m.height, m.refresh_mhz));
                            let mut l = disp::mode_label(&m);
                            if m.preferred {
                                l.push_str(" (native)");
                            }
                            area(ctx, Rect::new(lx, cy, em(320.0), em(30.0)), 6.0, if on { t.accent_bg() } else { Color::TRANSPARENT }, t.state_hover(), move || {
                                with_disp(&pg, |p| p.pick_mode(m, std::time::Instant::now()))
                            });
                            text(ctx, lx + em(12.0), cy + em(15.0), &l, type_size::SM, if on { Weight::Semibold } else { Weight::Regular }, if on { t.accent_fg() } else { t.text_primary() });
                            ctx.pop();
                            cy += em(30.0);
                        }
                    }
                }

                // Where it sits, and mirroring, next to the first monitor.
                if let (Some(f), true) = (first, i > 0) {
                    let main = &s.outputs[0];
                    let out = o.output;
                    label(ctx, cy, "Place");
                    let now = DispPage::placed(o, main);
                    if mirroring {
                        let pg = self.disp.clone();
                        button(ctx, lx, cy, "Stop mirroring", Look::Secondary, true, move || with_disp(&pg, |p| p.mirror(out, None)));
                    } else {
                        let mirror_w = width("Mirror Display 1", type_size::SM, Weight::Medium) + em(24.0);
                        let seg_max = (avail_w - mirror_w - em(10.0)).max(em(200.0));
                        let labels: Vec<String> = Place::ALL.iter().map(|pl| pl.label().to_string()).collect();
                        let cur = now.and_then(|n| Place::ALL.iter().position(|&pl| pl == n)).unwrap_or(0);
                        let pg = self.disp.clone();
                        let sw = segmented_row(ctx, lx, cy, seg_max, labels, cur, move |idx| {
                            if let Some(&pl) = Place::ALL.get(idx) {
                                with_disp(&pg, |p| p.place(out, pl, f));
                            }
                        });
                        let pg = self.disp.clone();
                        button(ctx, lx + sw + em(8.0), cy, "Mirror Display 1", Look::Secondary, true, move || with_disp(&pg, |p| p.mirror(out, Some(f))));
                        text(ctx, lx, cy + em(42.0), "of Display 1", type_size::XS, Weight::Regular, t.text_tertiary());
                    }
                }
                y += card_h + em(12.0);
            }

            if let Some(Node::Stack { rect, .. }) = ctx.tree.get_mut(g) {
                rect.size.h = y;
            }
            ctx.pop();
        });
        ScrollView::new(self.disp_scroll.clone(), Rect::new(x0, top, pw, (y_end - top - em(8.0)).max(em(60.0))), content)
            .key(92)
            .backdrop(t.bg_canvas())
            .emit(ctx);
    }
}

pub fn with_sound(page: &Mutable<SoundPage>, f: impl FnOnce(&mut SoundPage)) {
    let mut p = page.get_cloned();
    f(&mut p);
    page.set(p);
}

/// A level slider (0 to 1) that tells `f` each move.
fn level(ctx: &mut Ctx, x: f32, y: f32, w: f32, v: f32, enabled: bool, f: impl Fn(f32) + 'static) {
    pergola::widgets::Slider::new(Mutable::new(v as f64), 0.0, 1.0)
        .step(0.01)
        .at(x, y)
        .width(w)
        .enabled(enabled)
        .on_change(move |v| f(v as f32))
        .render(ctx);
}

impl CuriaView {
    /// The Sound page (curia.md §12): the volume, each app playing, and the
    /// outputs, over choragusd's volume-control socket. Zero `accent_fill`.
    fn sound(&self, ctx: &mut Ctx, x0: f32, pw: f32, y0: f32, y_end: f32) {
        let p = self.sound.get_cloned();
        let t = ctx.theme;
        let mut y = y0 + em(18.0);
        text(ctx, x0, y + em(12.0), "Sound", type_size::MD, Weight::Semibold, t.text_primary());
        y += em(36.0);
        match &p.link {
            Some(Err(why)) => {
                let ch = em(64.0);
                card(ctx, x0, y, pw, ch);
                icon(ctx, x0 + em(16.0), y + (ch - 20.0) / 2.0, ph::SPEAKER_X, 20.0, t.text_secondary());
                text(ctx, x0 + em(52.0), y + em(23.0), "Sound settings are not available", type_size::MD, Weight::Medium, t.text_primary());
                text(ctx, x0 + em(52.0), y + em(43.0), &format!("{why}; trying again"), type_size::SM, Weight::Regular, t.text_secondary());
                return;
            }
            _ if !p.ready() => {
                text(ctx, x0, y + em(10.0), "Asking choragusd for the sound settings…", type_size::SM, Weight::Regular, t.text_tertiary());
                return;
            }
            _ => {}
        }
        let top = y;
        let sw = (pw - em(316.0)).clamp(em(120.0), em(360.0));
        let content = pergola::view::Draw(|ctx: &mut Ctx| {
            let t = ctx.theme;
            let g = ctx.push(Node::stack(pergola::geom::Axis::Vertical, Rect::new(0.0, 0.0, pw, 0.0), 0.0));
            ctx.set_flex(g, FlexStyle { free: true, ..FlexStyle::default() });
            let pad = em(16.0);
            let lx = pad + em(130.0);
            let avail_w = (pw - lx - pad).max(em(220.0));
            let mut y = em(2.0);
            let label = |ctx: &mut Ctx, y: f32, l: &str| {
                text(ctx, pad, y + em(15.0), l, type_size::SM, Weight::Medium, ctx.theme.text_secondary());
            };

            // Output & Volume elevated card.
            let out_rows = if let Some(o) = p.current_output() {
                3 + usize::from(o.channels == 2)
            } else {
                0
            };
            let main_h = em(24.0) + em(46.0) + em(42.0) + out_rows as f32 * em(42.0);
            card(ctx, 0.0, y, pw, main_h);
            let mut cy = y + em(14.0);

            // The volume.
            label(ctx, cy, "Volume");
            let fixed = p.master_fixed();
            let pg = self.sound.clone();
            level(ctx, lx, cy + em(7.0), sw, p.master, !fixed, move |v| with_sound(&pg, |s| s.set_master(v)));
            let pct = if fixed { "Fixed".to_string() } else { snd::percent(p.master) };
            text(ctx, lx + sw + em(12.0), cy + em(15.0), &pct, type_size::SM, Weight::Regular, t.text_secondary());
            let pg = self.sound.clone();
            button(
                ctx,
                lx + sw + em(92.0),
                cy,
                if p.master_muted { "Unmute" } else { "Mute" },
                if p.master_muted { Look::Active } else { Look::Secondary },
                true,
                move || with_sound(&pg, SoundPage::toggle_master_mute),
            );
            cy += em(46.0);

            // The outputs.
            label(ctx, cy, "Output");
            if p.outputs.is_empty() {
                text(ctx, lx, cy + em(15.0), "No output device", type_size::SM, Weight::Regular, t.text_tertiary());
            } else if p.outputs.len() <= 4 {
                let ids: Vec<u32> = p.outputs.iter().map(|o| o.id).collect();
                let names: Vec<String> = p.outputs.iter().map(|o| o.name.clone()).collect();
                let cur = ids.iter().position(|&id| id == p.current).unwrap_or(0);
                let pg = self.sound.clone();
                segmented_row(ctx, lx, cy, avail_w, names, cur, move |idx| {
                    if let Some(&id) = ids.get(idx) {
                        with_sound(&pg, |s| s.pick_output(id));
                    }
                });
            } else {
                let mut ox = lx;
                for o in &p.outputs {
                    let (pg, id) = (self.sound.clone(), o.id);
                    ox += pill_check(ctx, ox, cy, &o.name, o.id == p.current, true, move || with_sound(&pg, |s| s.pick_output(id))) + em(6.0);
                }
            }
            cy += em(42.0);

            if let Some(o) = p.current_output() {
                label(ctx, cy, "Balance");
                text(ctx, lx, cy + em(15.0), "Left", type_size::XS, Weight::Regular, t.text_tertiary());
                let bx = lx + em(36.0);
                let pg = self.sound.clone();
                pergola::widgets::Slider::new(Mutable::new(o.balance as f64), -1.0, 1.0)
                    .step(0.05)
                    .at(bx, cy + em(7.0))
                    .width(sw - em(72.0))
                    .on_change(move |v| with_sound(&pg, |s| s.set_balance(v as f32)))
                    .render(ctx);
                text(ctx, bx + sw - em(72.0) + em(8.0), cy + em(15.0), "Right", type_size::XS, Weight::Regular, t.text_tertiary());
                if o.balance != 0.0 {
                    let pg = self.sound.clone();
                    button(ctx, lx + sw + em(12.0), cy, "Centre", Look::Ghost, true, move || with_sound(&pg, |s| s.set_balance(0.0)));
                }
                cy += em(42.0);
                label(ctx, cy, "Speakers");
                {
                    let labels: Vec<String> = snd::LAYOUTS.iter().map(|&(_, l)| l.to_string()).collect();
                    let cur = snd::LAYOUTS.iter().position(|&(c, _)| o.channels == c).unwrap_or(0);
                    let pg = self.sound.clone();
                    segmented_row(ctx, lx, cy, avail_w, labels, cur, move |idx| {
                        if let Some(&(c, _)) = snd::LAYOUTS.get(idx) {
                            with_sound(&pg, |s| s.set_layout(c));
                        }
                    });
                }
                cy += em(42.0);
                if o.channels == 2 {
                    label(ctx, cy, "Headphone surround");
                    let pg = self.sound.clone();
                    segmented_row(
                        ctx,
                        lx,
                        cy,
                        avail_w,
                        vec!["Off".into(), "On".into()],
                        usize::from(o.spatial),
                        move |idx| {
                            let want = idx == 1;
                            with_sound(&pg, |s| {
                                if s.current_output().is_some_and(|o| o.spatial != want) {
                                    s.toggle_spatial();
                                }
                            });
                        },
                    );
                    cy += em(42.0);
                }
                label(ctx, cy, "Volume control");
                {
                    let modes = SoundPage::volume_modes(o);
                    let labels: Vec<String> = modes.iter().map(|&m| snd::volume_mode_label(m).to_string()).collect();
                    let cur = modes.iter().position(|&m| o.volume_setting == m).unwrap_or(0);
                    let pg = self.sound.clone();
                    segmented_row(ctx, lx, cy, avail_w, labels, cur, move |idx| {
                        if let Some(&m) = modes.get(idx) {
                            with_sound(&pg, |s| s.set_volume_mode(m));
                        }
                    });
                }
            }
            y += main_h + em(18.0);

            // The apps playing now.
            text(ctx, 0.0, y + em(10.0), "Apps", type_size::SM, Weight::Semibold, t.text_secondary());
            y += em(28.0);
            if p.apps.is_empty() {
                card(ctx, 0.0, y, pw, em(44.0));
                text(ctx, pad, y + em(22.0), "No app is playing sound. Apps show here while they play.", type_size::SM, Weight::Regular, t.text_tertiary());
                y += em(52.0);
            }
            let surround = p.current_output().is_some_and(|o| o.channels == 2 && o.spatial);
            for a in &p.apps {
                let rh = em(48.0);
                card(ctx, 0.0, y, pw, rh);
                let ry = y + (rh - em(30.0)) / 2.0;
                text(ctx, pad, y + rh / 2.0, &snd::app_name(a), type_size::SM, Weight::Medium, t.text_primary());
                let id = a.app_id.clone();
                let pg = self.sound.clone();
                level(ctx, lx + em(48.0), ry + em(7.0), sw - em(60.0), a.volume, true, move |v| with_sound(&pg, |s| s.set_app(&id, v)));
                text(ctx, lx + sw, y + rh / 2.0, &snd::percent(a.volume), type_size::SM, Weight::Regular, t.text_secondary());
                let (id, pg) = (a.app_id.clone(), self.sound.clone());
                let mut bx = lx + sw + em(48.0);
                bx += button(ctx, bx, ry, if a.muted { "Unmute" } else { "Mute" }, if a.muted { Look::Active } else { Look::Ghost }, true, move || with_sound(&pg, |s| s.toggle_app_mute(&id))) + em(6.0);
                if surround {
                    let (id, pg) = (a.app_id.clone(), self.sound.clone());
                    button(ctx, bx, ry, if a.spatial { "Surround: on" } else { "Surround: off" }, if a.spatial { Look::Active } else { Look::Ghost }, true, move || with_sound(&pg, |s| s.toggle_app_spatial(&id)));
                }
                y += rh + em(6.0);
            }
            if let Some(Node::Stack { rect, .. }) = ctx.tree.get_mut(g) {
                rect.size.h = y;
            }
            ctx.pop();
        });
        ScrollView::new(self.sound_scroll.clone(), Rect::new(x0, top, pw, (y_end - top - em(8.0)).max(em(60.0))), content)
            .key(93)
            .backdrop(t.bg_canvas())
            .emit(ctx);
    }

    /// Curia › Game Mode (`docs/spec/game-mode.md` §10): fullscreen activation,
    /// notification breakthrough allowlist, background I/O & network shaping,
    /// and performance HUD toggles. At most 1 `accent_fill` CTA.
    fn game_mode(&self, ctx: &mut Ctx, x0: f32, pw: f32, y0: f32, y_end: f32) {
        let gm = self.game_mode.get_cloned();
        let t = ctx.theme;
        let mut y = y0 + em(18.0);
        text(ctx, x0, y + em(12.0), "Game Mode", type_size::MD, Weight::Semibold, t.text_primary());
        y += em(28.0);
        text(
            ctx,
            x0,
            y + em(10.0),
            "Prioritizes fullscreen games across CPU, GPU, audio, display, I/O, and notifications.",
            type_size::SM,
            Weight::Regular,
            t.text_secondary(),
        );
        y += em(28.0);

        let top = y;
        let content = pergola::view::Draw(|ctx: &mut Ctx| {
            let t = ctx.theme;
            let g = ctx.push(Node::stack(pergola::geom::Axis::Vertical, Rect::new(0.0, 0.0, pw, 0.0), 0.0));
            ctx.set_flex(g, FlexStyle { free: true, ..FlexStyle::default() });
            let pad = em(16.0);
            let mut y = em(2.0);

            // Live Focus Lease status card.
            let status_h = em(64.0);
            card(ctx, 0.0, y, pw, status_h);
            icon(
                ctx,
                pad,
                y + (status_h - 20.0) / 2.0,
                ph::GAME_CONTROLLER,
                20.0,
                if gm.live.active { t.accent_fg() } else { t.text_secondary() },
            );
            let status_title = if gm.live.active {
                "Game Mode active"
            } else {
                "Game Mode standing by"
            };
            let status_sub = if gm.live.active {
                match &gm.live.game_jail {
                    Some(j) => format!("Focus Lease held by {j} · Super+G to toggle"),
                    None => "Focus Lease active · Super+G to toggle".into(),
                }
            } else if gm.auto_activate {
                "Automatically shields true-fullscreen consented games (or press Super+G)".into()
            } else {
                "Auto-activation is off · Use Super+G or per-app Always rules in Apps".into()
            };
            text(ctx, pad + em(36.0), y + em(23.0), status_title, type_size::MD, Weight::Medium, t.text_primary());
            text(ctx, pad + em(36.0), y + em(43.0), &status_sub, type_size::SM, Weight::Regular, t.text_secondary());
            if gm.dirty {
                let save_label = if gm.busy { "Saving…" } else { "Save changes" };
                let sw = width(save_label, type_size::SM, Weight::Medium) + em(24.0);
                let pg = self.game_mode.clone();
                button(
                    ctx,
                    pw - pad - sw,
                    y + (status_h - em(30.0)) / 2.0,
                    save_label,
                    Look::Primary,
                    !gm.busy,
                    move || with_game_mode(&pg, GameModePage::save_now),
                );
            }
            y += status_h + em(14.0);

            // Activation & Performance HUD card.
            let opt_h = em(114.0);
            card(ctx, 0.0, y, pw, opt_h);
            let mut cy = y + em(14.0);

            let auto_label = if gm.auto_activate { "On" } else { "Off" };
            text(ctx, pad, cy + em(12.0), "Auto-activate on fullscreen games", type_size::SM, Weight::Medium, t.text_primary());
            text(ctx, pad, cy + em(30.0), "Detects true fullscreen consented games; excludes stacked windows.", type_size::XS, Weight::Regular, t.text_secondary());
            let pg = self.game_mode.clone();
            let auto_w = width(auto_label, type_size::SM, Weight::Medium) + em(40.0);
            pill_check(ctx, pw - pad - auto_w, cy + em(4.0), auto_label, gm.auto_activate, true, move || {
                with_game_mode(&pg, GameModePage::toggle_auto_activate);
            });
            cy += em(48.0);
            rect(ctx, pad, cy, pw - 2.0 * pad, stroke::DEFAULT, t.border_default(), 0.0);
            cy += em(10.0);

            let hud_label = if gm.performance_hud { "On" } else { "Off" };
            text(ctx, pad, cy + em(12.0), "Performance & stutter-attribution HUD", type_size::SM, Weight::Medium, t.text_primary());
            text(ctx, pad, cy + em(30.0), "Shows frame pacing, GPU busy vs preemption, and reclaim attribution.", type_size::XS, Weight::Regular, t.text_secondary());
            let pg = self.game_mode.clone();
            let hud_w = width(hud_label, type_size::SM, Weight::Medium) + em(40.0);
            pill_check(ctx, pw - pad - hud_w, cy + em(4.0), hud_label, gm.performance_hud, true, move || {
                with_game_mode(&pg, GameModePage::toggle_performance_hud);
            });
            y += opt_h + em(14.0);

            // Graphics quality & smoothness card (native-graphics-compute-stack.md §5).
            text(ctx, 0.0, y + em(10.0), "Graphics quality & smoothness", type_size::SM, Weight::Semibold, t.text_secondary());
            y += em(28.0);
            let gfx_h = em(156.0);
            card(ctx, 0.0, y, pw, gfx_h);
            let mut cy = y + em(14.0);

            text(ctx, pad, cy + em(11.0), "Target smoothness", type_size::SM, Weight::Medium, t.text_primary());
            text(ctx, pad, cy + em(28.0), "Guides dynamic resolution scaling and VRR pacing across 3D apps.", type_size::XS, Weight::Regular, t.text_secondary());
            let sm_labels: Vec<String> = TargetSmoothness::ALL.iter().map(|s| s.label().to_string()).collect();
            let pg = self.game_mode.clone();
            segmented_row(
                ctx,
                pad,
                cy + em(38.0),
                (pw - 2.0 * pad).max(em(240.0)),
                sm_labels,
                gm.target_smoothness.index(),
                move |idx| {
                    let choice = TargetSmoothness::from_index(idx);
                    with_game_mode(&pg, |p| p.set_target_smoothness(choice));
                },
            );
            cy += em(74.0);
            rect(ctx, pad, cy, pw - 2.0 * pad, stroke::DEFAULT, t.border_default(), 0.0);
            cy += em(10.0);

            text(ctx, pad, cy + em(11.0), "Quality bias", type_size::SM, Weight::Medium, t.text_primary());
            text(ctx, pad, cy + em(28.0), "Balances sharpness vs frame pacing; Fixed locks 100% native scale.", type_size::XS, Weight::Regular, t.text_secondary());
            let qb_labels: Vec<String> = QualityBias::ALL.iter().map(|b| b.label().to_string()).collect();
            let pg = self.game_mode.clone();
            segmented_row(
                ctx,
                pad,
                cy + em(38.0),
                (pw - 2.0 * pad).max(em(240.0)),
                qb_labels,
                gm.quality_bias.index(),
                move |idx| {
                    let choice = QualityBias::from_index(idx);
                    with_game_mode(&pg, |p| p.set_quality_bias(choice));
                },
            );
            y += gfx_h + em(14.0);

            // Background I/O & network shaping card.
            text(ctx, 0.0, y + em(10.0), "Background contention controls", type_size::SM, Weight::Semibold, t.text_secondary());
            y += em(28.0);
            card(ctx, 0.0, y, pw, opt_h);
            let mut cy = y + em(14.0);

            let io_label = if gm.background_io_shaping { "Throttled" } else { "Unthrottled" };
            text(ctx, pad, cy + em(12.0), "Background storage I/O shaping", type_size::SM, Weight::Medium, t.text_primary());
            text(ctx, pad, cy + em(30.0), "Applies transient RCTL read/write bandwidth caps to background jails.", type_size::XS, Weight::Regular, t.text_secondary());
            let pg = self.game_mode.clone();
            let io_w = width(io_label, type_size::SM, Weight::Medium) + em(40.0);
            pill_check(ctx, pw - pad - io_w, cy + em(4.0), io_label, gm.background_io_shaping, true, move || {
                with_game_mode(&pg, GameModePage::toggle_io_shaping);
            });
            cy += em(48.0);
            rect(ctx, pad, cy, pw - 2.0 * pad, stroke::DEFAULT, t.border_default(), 0.0);
            cy += em(10.0);

            let net_label = if gm.background_net_shaping { "Shaped" } else { "Unshaped" };
            text(ctx, pad, cy + em(12.0), "Background network download shaping", type_size::SM, Weight::Medium, t.text_primary());
            text(ctx, pad, cy + em(30.0), "Applies dummynet fq_codel queue weighting and bulk caps.", type_size::XS, Weight::Regular, t.text_secondary());
            let pg = self.game_mode.clone();
            let net_w = width(net_label, type_size::SM, Weight::Medium) + em(40.0);
            pill_check(ctx, pw - pad - net_w, cy + em(4.0), net_label, gm.background_net_shaping, true, move || {
                with_game_mode(&pg, GameModePage::toggle_net_shaping);
            });
            y += opt_h + em(18.0);

            // Notification breakthrough allowlist card.
            text(ctx, 0.0, y + em(10.0), "Notification breakthrough allowlist", type_size::SM, Weight::Semibold, t.text_secondary());
            y += em(24.0);
            text(
                ctx,
                0.0,
                y + em(8.0),
                "Critical system alerts always show. Choose which apps can notify visually or by chime only.",
                type_size::XS,
                Weight::Regular,
                t.text_secondary(),
            );
            y += em(24.0);

            for rule in &gm.notification_rules {
                let rh = em(50.0);
                card(ctx, 0.0, y, pw, rh);
                let ry = y + (rh - em(30.0)) / 2.0;
                icon(ctx, pad, y + (rh - 16.0) / 2.0, ph::BELL, 16.0, if rule.allowed { t.accent_fg() } else { t.text_secondary() });
                text(ctx, pad + em(28.0), y + em(17.0), &rule.label, type_size::SM, Weight::Medium, t.text_primary());
                let sub = if rule.is_system_default {
                    format!("{} · Default allowlist", rule.app_id)
                } else {
                    rule.app_id.clone()
                };
                text(ctx, pad + em(28.0), y + em(34.0), &sub, type_size::XS, Weight::Regular, t.text_secondary());

                let mut rx = pw - pad;
                let allow_lab = if rule.allowed { "Allowed" } else { "Deferred" };
                let allow_w = width(allow_lab, type_size::SM, Weight::Medium) + em(40.0);
                rx -= allow_w;
                let (pg, id) = (self.game_mode.clone(), rule.app_id.clone());
                pill_check(ctx, rx, ry, allow_lab, rule.allowed, true, move || {
                    with_game_mode(&pg, |p| p.toggle_notification_allow(&id));
                });

                if rule.allowed {
                    rx -= em(8.0);
                    let chime_lab = if rule.chime_only { "Chime only" } else { "Visual + chime" };
                    let chime_w = width(chime_lab, type_size::SM, Weight::Medium) + em(24.0);
                    rx -= chime_w;
                    let (pg, id) = (self.game_mode.clone(), rule.app_id.clone());
                    button(ctx, rx, ry, chime_lab, if rule.chime_only { Look::Active } else { Look::Secondary }, true, move || {
                        with_game_mode(&pg, |p| p.toggle_notification_chime_only(&id));
                    });
                }
                y += rh + em(6.0);
            }

            // Link card to Apps for per-app overrides & companions.
            y += em(12.0);
            let link_h = em(58.0);
            card(ctx, 0.0, y, pw, link_h);
            let overridden = gm.apps.values().filter(|a| a.policy != AppGameModePolicy::Auto || a.keep_responsive || a.declared_game_hint).count();
            text(ctx, pad, y + em(20.0), "Per-app rules & responsive companions", type_size::SM, Weight::Medium, t.text_primary());
            text(
                ctx,
                pad,
                y + em(39.0),
                &format!("{overridden} app override(s) or companion toggle(s) configured in Apps"),
                type_size::XS,
                Weight::Regular,
                t.text_secondary(),
            );
            let btn_lab = "Open Apps";
            let bw = width(btn_lab, type_size::SM, Weight::Medium) + em(24.0);
            let wh = self.which.clone();
            button(ctx, pw - pad - bw, y + (link_h - em(30.0)) / 2.0, btn_lab, Look::Secondary, true, move || {
                wh.set(Which::Apps);
            });
            y += link_h + em(12.0);

            if let Some(Node::Stack { rect, .. }) = ctx.tree.get_mut(g) {
                rect.size.h = y;
            }
            ctx.pop();
        });
        ScrollView::new(self.game_mode_scroll.clone(), Rect::new(x0, top, pw, (y_end - top - em(8.0)).max(em(60.0))), content)
            .key(94)
            .backdrop(t.bg_canvas())
            .emit(ctx);
    }

    /// Power, battery, posture, idle timeout, and sleep page (`moderamend-power.sock`).
    fn power(&self, ctx: &mut Ctx, x0: f32, pw: f32, y0: f32, y_end: f32) {
        let p = self.power.get_cloned();
        let apps_state = self.apps.get_cloned();
        let snap = p.snapshot.clone();
        let to = snap.timeouts;
        let mut persona_rows = std::collections::BTreeMap::<String, Option<String>>::new();
        for (name, colour) in apps_state.named() {
            persona_rows.insert(name.clone(), Some(colour.clone()));
        }
        for name in &snap.lock_personas_on_sleep {
            persona_rows.entry(name.clone()).or_insert(None);
        }
        let persona_list: Vec<(String, Option<String>)> =
            persona_rows.into_iter().take(crate::power::MAX_LOCK_PERSONAS).collect();
        let t = ctx.theme;
        let mut y = y0 + em(18.0);
        text(ctx, x0, y + em(12.0), "Power", type_size::MD, Weight::Semibold, t.text_primary());
        y += em(28.0);
        text(
            ctx,
            x0,
            y + em(10.0),
            "Manage performance posture, idle dim/lock timers, D3 lock display-off grace, and sleep.",
            type_size::SM,
            Weight::Regular,
            t.text_secondary(),
        );
        y += em(28.0);

        let top = y;
        let pg = self.power.clone();
        let content = pergola::view::Draw(move |ctx: &mut Ctx| {
            let t = ctx.theme;
            let g = ctx.push(Node::stack(pergola::geom::Axis::Vertical, Rect::new(0.0, 0.0, pw, 0.0), 0.0));
            ctx.set_flex(g, FlexStyle { free: true, ..FlexStyle::default() });
            let pad = em(16.0);
            let mut y = em(2.0);

            // Live power & thermal status card.
            let status_h = em(68.0);
            card(ctx, 0.0, y, pw, status_h);
            let glyph = if snap.battery_charging {
                ph::BATTERY_CHARGING
            } else if snap.on_ac && snap.battery_percent.is_none() {
                ph::PLUGS_CONNECTED
            } else {
                ph::LIGHTNING
            };
            let glyph_col = if snap.thermal_critical {
                t.warning_fg()
            } else if p.available {
                t.accent_fg()
            } else {
                t.text_secondary()
            };
            icon(ctx, pad, y + (status_h - 20.0) / 2.0, glyph, 20.0, glyph_col);
            let title = if !p.available {
                "Power daemon standing by".to_string()
            } else {
                p.summary()
            };
            let mut sub_parts = Vec::new();
            if p.available {
                sub_parts.push(if snap.lid_open { "Lid open" } else { "Lid closed" }.to_string());
                if snap.external_displays > 0 {
                    sub_parts.push(format!("{} external display(s)", snap.external_displays));
                }
                if snap.thermal_critical {
                    sub_parts.push("Thermal limit active".to_string());
                }
                if snap.active_inhibitors > 0 {
                    let kind = if snap.blank_inhibited {
                        "blanking & sleep inhibited"
                    } else if snap.sleep_inhibited {
                        "sleep inhibited"
                    } else {
                        "active"
                    };
                    sub_parts.push(format!("{} inhibitor(s): {kind}", snap.active_inhibitors));
                }
            } else {
                sub_parts.push("Waiting for moderamend-power.sock inside session jail".to_string());
            }
            text(ctx, pad + em(36.0), y + em(24.0), &title, type_size::MD, Weight::Medium, t.text_primary());
            text(ctx, pad + em(36.0), y + em(44.0), &sub_parts.join(" · "), type_size::SM, Weight::Regular, t.text_secondary());
            let ref_lab = if p.busy { "Working…" } else { "Refresh" };
            let ref_w = width(ref_lab, type_size::SM, Weight::Medium) + em(24.0);
            let pg_ref = pg.clone();
            button(
                ctx,
                pw - pad - ref_w,
                y + (status_h - em(30.0)) / 2.0,
                ref_lab,
                Look::Secondary,
                !p.busy,
                move || with_power(&pg_ref, PowerPage::refresh),
            );
            y += status_h + em(14.0);

            // Performance Posture card.
            let pos_h = em(82.0);
            card(ctx, 0.0, y, pw, pos_h);
            text(ctx, pad, y + em(20.0), "Performance posture", type_size::SM, Weight::Medium, t.text_primary());
            text(
                ctx,
                pad,
                y + em(36.0),
                "Auto adapts between battery and AC; manual locks scheduler energy posture.",
                type_size::XS,
                Weight::Regular,
                t.text_secondary(),
            );
            let posture_labels: Vec<String> = PostureChoice::ALL
                .iter()
                .map(|c| c.label().to_string())
                .collect();
            let pg_pos = pg.clone();
            segmented_row(
                ctx,
                pad,
                y + em(44.0),
                pw - 2.0 * pad,
                posture_labels,
                snap.posture.index(),
                move |idx| {
                    if let Some(&choice) = PostureChoice::ALL.get(idx) {
                        with_power(&pg_pos, |m| m.set_posture(choice));
                    }
                },
            );
            y += pos_h + em(14.0);

            // Helper for a timeout card row.
            let row_h = em(42.0);
            let draw_timeout_section = |ctx: &mut Ctx, start_y: f32, header: &str, rows: [(&str, (&'static str, &[(&'static str, u64)], u64, Box<dyn Fn(u64) + 'static>)); 4]| -> f32 {
                let mut cur_y = start_y;
                text(ctx, 0.0, cur_y + em(10.0), header, type_size::SM, Weight::Semibold, t.text_secondary());
                cur_y += em(24.0);
                let ch = em(12.0) + row_h * 4.0;
                card(ctx, 0.0, cur_y, pw, ch);
                let mut ry = cur_y + em(8.0);
                for (i, (label, (_, presets, val, on_pick))) in rows.into_iter().enumerate() {
                    if i > 0 {
                        rect(ctx, pad, ry - em(2.0), pw - 2.0 * pad, stroke::DEFAULT, t.border_default(), 0.0);
                    }
                    text(ctx, pad, ry + em(20.0), label, type_size::SM, Weight::Regular, t.text_primary());
                    let (opts, vals, idx) = u64_preset_options(presets, val);
                    let seg_w = (pw * 0.56).min(em(360.0));
                    segmented_row(ctx, pw - pad - seg_w, ry + em(4.0), seg_w, opts, idx, move |sel| {
                        if let Some(&chosen) = vals.get(sel) {
                            on_pick(chosen);
                        }
                    });
                    ry += row_h;
                }
                cur_y + ch + em(14.0)
            };

            let pg_b1 = pg.clone();
            let pg_b2 = pg.clone();
            let pg_b3 = pg.clone();
            let pg_b4 = pg.clone();
            y = draw_timeout_section(
                ctx,
                y,
                "On Battery",
                [
                    ("Dim display after", ("bat_dim", &DIM_PRESETS, to.bat_dim_secs, Box::new(move |v| with_power(&pg_b1, |m| { let mut nt = m.snapshot.timeouts; nt.bat_dim_secs = v; m.update_timeouts(nt); })))),
                    ("Lock screen after", ("bat_lock", &LOCK_PRESETS, to.bat_lock_secs, Box::new(move |v| with_power(&pg_b2, |m| { let mut nt = m.snapshot.timeouts; nt.bat_lock_secs = v; m.update_timeouts(nt); })))),
                    ("Display off while locked", ("bat_off", &DISPLAY_OFF_PRESETS, to.bat_lock_display_off_secs, Box::new(move |v| with_power(&pg_b3, |m| { let mut nt = m.snapshot.timeouts; nt.bat_lock_display_off_secs = v; m.update_timeouts(nt); })))),
                    ("Sleep when idle", ("bat_sus", &SUSPEND_PRESETS, to.bat_suspend_secs, Box::new(move |v| with_power(&pg_b4, |m| { let mut nt = m.snapshot.timeouts; nt.bat_suspend_secs = v; m.update_timeouts(nt); })))),
                ],
            );

            let pg_a1 = pg.clone();
            let pg_a2 = pg.clone();
            let pg_a3 = pg.clone();
            let pg_a4 = pg.clone();
            y = draw_timeout_section(
                ctx,
                y,
                "On AC Power",
                [
                    ("Dim display after", ("ac_dim", &DIM_PRESETS, to.ac_dim_secs, Box::new(move |v| with_power(&pg_a1, |m| { let mut nt = m.snapshot.timeouts; nt.ac_dim_secs = v; m.update_timeouts(nt); })))),
                    ("Lock screen after", ("ac_lock", &LOCK_PRESETS, to.ac_lock_secs, Box::new(move |v| with_power(&pg_a2, |m| { let mut nt = m.snapshot.timeouts; nt.ac_lock_secs = v; m.update_timeouts(nt); })))),
                    ("Display off while locked", ("ac_off", &DISPLAY_OFF_PRESETS, to.ac_lock_display_off_secs, Box::new(move |v| with_power(&pg_a3, |m| { let mut nt = m.snapshot.timeouts; nt.ac_lock_display_off_secs = v; m.update_timeouts(nt); })))),
                    ("Sleep when idle", ("ac_sus", &SUSPEND_PRESETS, to.ac_suspend_secs, Box::new(move |v| with_power(&pg_a4, |m| { let mut nt = m.snapshot.timeouts; nt.ac_suspend_secs = v; m.update_timeouts(nt); })))),
                ],
            );

            // Persona sleep security (Decision D2 follow-up).
            text(ctx, 0.0, y + em(10.0), "Persona sleep security", type_size::SM, Weight::Semibold, t.text_secondary());
            y += em(24.0);
            let p_rows_count = persona_list.len().max(1);
            let p_card_h = em(34.0) + row_h * p_rows_count as f32;
            card(ctx, 0.0, y, pw, p_card_h);
            text(
                ctx,
                pad,
                y + em(18.0),
                "Screen lock & media unmount always run. Enable a persona to close its apps and lock keys before sleep.",
                type_size::XS,
                Weight::Regular,
                t.text_secondary(),
            );
            let mut py = y + em(30.0);
            if persona_list.is_empty() {
                icon(ctx, pad, py + (row_h - 16.0) / 2.0, ph::LOCK_SIMPLE, 16.0, t.text_secondary());
                text(
                    ctx,
                    pad + em(26.0),
                    py + em(20.0),
                    "No named personas configured — add one under Personas to lock it on sleep.",
                    type_size::SM,
                    Weight::Regular,
                    t.text_secondary(),
                );
            } else {
                for (i, (pname, colour)) in persona_list.iter().enumerate() {
                    if i > 0 {
                        rect(ctx, pad, py - em(2.0), pw - 2.0 * pad, stroke::DEFAULT, t.border_default(), 0.0);
                    }
                    let locked = snap.lock_personas_on_sleep.iter().any(|x| x == pname);
                    let dot_x = pad;
                    let dot_y = py + (row_h - em(12.0)) / 2.0;
                    if let Some([r, g, b]) = colour.as_deref().and_then(fresco_protocol::persona::rgb) {
                        rect(
                            ctx,
                            dot_x,
                            dot_y,
                            em(12.0),
                            em(12.0),
                            Color::from_hex(&format!("#{r:02x}{g:02x}{b:02x}")),
                            em(6.0),
                        );
                    } else {
                        icon(ctx, dot_x, py + (row_h - 14.0) / 2.0, ph::LOCK_SIMPLE, 14.0, t.text_secondary());
                    }
                    let label_txt = crate::apps::persona_name(pname);
                    let sub_txt = if locked {
                        "Closes apps & locks Tessera/Arca keys on sleep"
                    } else {
                        "Apps stay open behind the lock screen"
                    };
                    text(ctx, pad + em(22.0), py + em(15.0), &label_txt, type_size::SM, Weight::Medium, t.text_primary());
                    text(ctx, pad + em(22.0), py + em(31.0), sub_txt, type_size::XS, Weight::Regular, t.text_secondary());
                    let btn_lab = if locked { "Lock on sleep" } else { "Keep open" };
                    let bw = width(btn_lab, type_size::SM, Weight::Medium) + em(22.0);
                    let pg_p = pg.clone();
                    let pname_owned = pname.clone();
                    button(
                        ctx,
                        pw - pad - bw,
                        py + (row_h - em(28.0)) / 2.0,
                        btn_lab,
                        if locked { Look::Active } else { Look::Secondary },
                        !p.busy,
                        move || with_power(&pg_p, |m| m.set_persona_lock_on_sleep(&pname_owned, !locked)),
                    );
                    py += row_h;
                }
            }
            y += p_card_h + em(14.0);

            // Brightness targets & immediate power actions card.
            let act_h = em(148.0);
            card(ctx, 0.0, y, pw, act_h);
            let mut cy = y + em(10.0);
            let seg_w = (pw * 0.45).min(em(280.0));
            text(ctx, pad, cy + em(20.0), "Dimmed brightness", type_size::SM, Weight::Regular, t.text_primary());
            let (d_opts, d_vals, d_idx) = u8_preset_options(&DIM_PCT_PRESETS, to.dim_backlight_percent);
            let pg_dim = pg.clone();
            segmented_row(ctx, pw - pad - seg_w, cy + em(4.0), seg_w, d_opts, d_idx, move |sel| {
                if let Some(&chosen) = d_vals.get(sel) {
                    with_power(&pg_dim, |m| {
                        let mut nt = m.snapshot.timeouts;
                        nt.dim_backlight_percent = chosen;
                        m.update_timeouts(nt);
                    });
                }
            });
            cy += row_h;
            rect(ctx, pad, cy - em(2.0), pw - 2.0 * pad, stroke::DEFAULT, t.border_default(), 0.0);
            text(ctx, pad, cy + em(20.0), "Normal brightness", type_size::SM, Weight::Regular, t.text_primary());
            let (n_opts, n_vals, n_idx) = u8_preset_options(&NORMAL_PCT_PRESETS, to.normal_backlight_percent);
            let pg_norm = pg.clone();
            segmented_row(ctx, pw - pad - seg_w, cy + em(4.0), seg_w, n_opts, n_idx, move |sel| {
                if let Some(&chosen) = n_vals.get(sel) {
                    with_power(&pg_norm, |m| {
                        let mut nt = m.snapshot.timeouts;
                        nt.normal_backlight_percent = chosen;
                        m.update_timeouts(nt);
                    });
                }
            });
            cy += row_h + em(4.0);
            rect(ctx, pad, cy - em(2.0), pw - 2.0 * pad, stroke::DEFAULT, t.border_default(), 0.0);
            text(ctx, pad, cy + em(22.0), "Session power actions", type_size::SM, Weight::Regular, t.text_primary());
            let sleep_lab = "Sleep";
            let lock_lab = "Lock screen";
            let sw = width(sleep_lab, type_size::SM, Weight::Medium) + em(22.0);
            let lw = width(lock_lab, type_size::SM, Weight::Medium) + em(22.0);
            let pg_lock = pg.clone();
            let pg_slp = pg.clone();
            button(ctx, pw - pad - sw - lw - em(8.0), cy + em(6.0), lock_lab, Look::Secondary, !p.busy, move || {
                with_power(&pg_lock, |m| m.request_action(PowerAction::Lock));
            });
            button(ctx, pw - pad - sw, cy + em(6.0), sleep_lab, Look::Secondary, !p.busy, move || {
                with_power(&pg_slp, |m| m.request_action(PowerAction::Suspend));
            });
            y += act_h + em(12.0);

            if let Some(Node::Stack { rect, .. }) = ctx.tree.get_mut(g) {
                rect.size.h = y;
            }
            ctx.pop();
        });
        ScrollView::new(self.power_scroll.clone(), Rect::new(x0, top, pw, (y_end - top - em(8.0)).max(em(60.0))), content)
            .key(97)
            .backdrop(t.bg_canvas())
            .emit(ctx);
    }
}

pub fn with_apps(page: &Mutable<AppsPage>, f: impl FnOnce(&mut AppsPage)) {
    let mut p = page.get_cloned();
    f(&mut p);
    page.set(p);
}

impl CuriaView {
    /// The Apps page (curia.md §13): each installed app, who allowed it,
    /// and what it asks for when opened up.
    fn apps(&self, ctx: &mut Ctx, x0: f32, pw: f32, y0: f32, y_end: f32) {
        let p = self.apps.get_cloned();
        let t = ctx.theme;
        let mut y = y0 + em(18.0);
        // An app's own settings (curia.md §15): its pane, in the page.
        if let Some(pane) = &p.pane {
            let pg = self.apps.clone();
            button(ctx, x0, y + em(2.0), "Back to Apps", Look::Ghost, true, move || with_apps(&pg, AppsPage::close_settings));
            y += em(40.0);
            text(ctx, x0, y + em(12.0), &pane.name, type_size::MD, Weight::Semibold, t.text_primary());
            y += em(30.0);
            text(ctx, x0, y + em(8.0), &format!("Its own settings, for {}", apps::persona_name(&pane.persona)), type_size::SM, Weight::Regular, t.text_secondary());
            y += em(26.0);
            if !pane.up {
                text(ctx, x0, y + em(10.0), "Opening…", type_size::SM, Weight::Regular, t.text_tertiary());
            }
            let id = ctx.add(Node::Rect { rect: Rect::new(x0, y, apps::PANE_W.min(pw), apps::PANE_H.min((y_end - y).max(0.0))), fill: Color::TRANSPARENT, radius: 0.0 });
            ctx.slot(id, apps::PANE_SLOT);
            return;
        }
        text(ctx, x0, y + em(12.0), "Apps", type_size::MD, Weight::Semibold, t.text_primary());
        y += em(36.0);
        match &p.list {
            None => {
                text(ctx, x0, y + em(10.0), "Asking which apps are installed…", type_size::SM, Weight::Regular, t.text_tertiary());
                return;
            }
            Some(Err(why)) => {
                let ch = em(64.0);
                card(ctx, x0, y, pw, ch);
                icon(ctx, x0 + em(16.0), y + (ch - 20.0) / 2.0, ph::SQUARES_FOUR, 20.0, t.text_secondary());
                text(ctx, x0 + em(52.0), y + em(23.0), "The apps' settings are not available", type_size::MD, Weight::Medium, t.text_primary());
                text(ctx, x0 + em(52.0), y + em(43.0), &format!("{why}; trying again"), type_size::SM, Weight::Regular, t.text_secondary());
                return;
            }
            Some(Ok(_)) => {}
        }
        text(ctx, x0, y + em(8.0), &p.summary(), type_size::SM, Weight::Regular, t.text_secondary());
        y += em(28.0);
        let top = y;
        let content = pergola::view::Draw(|ctx: &mut Ctx| {
            let t = ctx.theme;
            let g = ctx.push(Node::stack(pergola::geom::Axis::Vertical, Rect::new(0.0, 0.0, pw, 0.0), 0.0));
            ctx.set_flex(g, FlexStyle { free: true, ..FlexStyle::default() });
            let mut y = 0.0;
            for e in p.apps() {
                let open = p.open.as_deref() == Some(e.id.as_str());
                let busy = p.busy.as_deref() == Some(e.id.as_str());
                let rh = em(56.0);
                // The row: name and status; pressing it opens the details.
                rect(ctx, 0.0, y, pw, rh, t.border_default(), 8.0);
                let (pg, id) = (self.apps.clone(), e.id.clone());
                area(ctx, Rect::new(1.0, y + 1.0, (pw - 2.0).max(1.0), rh - 2.0), 7.0, t.bg_elevated(), t.state_hover().over(t.bg_elevated()), move || with_apps(&pg, |a| a.toggle_open(&id)));
                icon(ctx, em(14.0), y + (rh - 14.0) / 2.0, if open { ph::CARET_DOWN } else { ph::CARET_RIGHT }, 14.0, t.text_secondary());
                text(ctx, em(38.0), y + em(20.0), &e.name, type_size::MD, Weight::Medium, t.text_primary());
                text(ctx, em(38.0), y + em(40.0), &apps::status(e), type_size::SM, Weight::Regular, t.text_secondary());
                ctx.pop();
                // Its buttons, from the right (per-row Allow uses calm Look::Active, 0 accent_fill).
                let mut bx = pw - em(12.0);
                let by = y + (rh - em(30.0)) / 2.0;
                let confirming = p.confirm.as_deref() == Some(e.id.as_str());
                if apps::can_remove(e) && !confirming {
                    let l = "Remove access";
                    bx -= width(l, type_size::SM, Weight::Medium) + em(24.0);
                    let (pg, id) = (self.apps.clone(), e.id.clone());
                    button(ctx, bx, by, l, Look::Secondary, !busy && p.busy.is_none(), move || with_apps(&pg, |a| a.remove(&id)));
                    bx -= em(8.0);
                }
                if e.settings {
                    let l = "Settings";
                    bx -= width(l, type_size::SM, Weight::Medium) + em(24.0);
                    let (pg, id) = (self.apps.clone(), e.id.clone());
                    button(ctx, bx, by, l, Look::Secondary, true, move || with_apps(&pg, |a| a.open_settings(&id)));
                    bx -= em(8.0);
                }
                if apps::can_allow(e) {
                    let l = if busy { "Allowing…" } else { "Allow" };
                    bx -= width(l, type_size::SM, Weight::Medium) + em(24.0);
                    let (pg, id) = (self.apps.clone(), e.id.clone());
                    // The press itself goes with the ask: portcullisd spends it
                    // with frescod, so only a real click or Enter here allows.
                    button(ctx, bx, by, l, Look::Active, p.busy.is_none(), move || {
                        let token = pergola::clipboard::current_activation();
                        with_apps(&pg, |a| a.allow(&id, token))
                    });
                }
                y += rh + em(6.0);
                if confirming {
                    let msg = format!("Remove what you allowed {}? It asks again when it next opens.", e.name);
                    text(ctx, em(38.0), y + em(15.0), &msg, type_size::SM, Weight::Regular, t.text_primary());
                    let mut bx = pw - em(12.0);
                    let l = "Cancel";
                    bx -= width(l, type_size::SM, Weight::Medium) + em(24.0);
                    let pg = self.apps.clone();
                    button(ctx, bx, y, l, Look::Ghost, true, move || with_apps(&pg, AppsPage::cancel_remove));
                    let l = "Remove";
                    bx -= width(l, type_size::SM, Weight::Medium) + em(24.0) + em(6.0);
                    let (pg, id) = (self.apps.clone(), e.id.clone());
                    button(ctx, bx, y, l, Look::Danger, true, move || with_apps(&pg, |a| a.remove(&id)));
                    y += em(38.0);
                }
                // Settings asks which persona's first.
                if p.pane_pick.as_deref() == Some(e.id.as_str()) {
                    text(ctx, em(38.0), y + em(15.0), "Open its settings for", type_size::SM, Weight::Regular, t.text_primary());
                    let mut bx = em(38.0) + width("Open its settings for", type_size::SM, Weight::Regular) + em(12.0);
                    for persona in std::iter::once("personal".to_string()).chain(p.named().iter().map(|(n, _)| n.clone())) {
                        let l = apps::persona_name(&persona);
                        let (pg, id) = (self.apps.clone(), e.id.clone());
                        button(ctx, bx, y, &l, Look::Secondary, true, move || with_apps(&pg, |a| a.settings_in(&id, &persona)));
                        bx += width(&l, type_size::SM, Weight::Medium) + em(24.0) + em(8.0);
                    }
                    y += em(38.0);
                }
                if let Some((_, why)) = p.pane_note.as_ref().filter(|(a, _)| *a == e.id) {
                    text(ctx, em(38.0), y + em(12.0), why, type_size::SM, Weight::Regular, t.danger_fg());
                    y += em(28.0);
                }
                if let Some((_, why)) = p.note.as_ref().filter(|(a, _)| *a == e.id) {
                    text(ctx, em(38.0), y + em(12.0), why, type_size::SM, Weight::Regular, t.danger_fg());
                    y += em(28.0);
                }
                if open {
                    let line = |ctx: &mut Ctx, y: &mut f32, s: &str, c: Color| {
                        text(ctx, em(38.0), *y + em(11.0), s, type_size::SM, Weight::Regular, c);
                        *y += em(24.0);
                    };
                    y += em(4.0);
                    if e.asks.is_empty() {
                        line(ctx, &mut y, "It asks for nothing beyond its own window.", t.text_secondary());
                    } else {
                        text(ctx, em(38.0), y + em(11.0), "It asks to", type_size::SM, Weight::Semibold, t.text_secondary());
                        y += em(24.0);
                        for a in &e.asks {
                            let waiting = e.by.is_none() && e.missing.contains(a);
                            line(ctx, &mut y, &format!("•  {a}{}", if waiting { " (not allowed yet)" } else { "" }), t.text_primary());
                        }
                    }
                    if e.missing.first().is_some_and(|m| m.starts_with("Manifest has changed")) {
                        line(ctx, &mut y, "It changed since it was allowed, so it asks again.", t.text_secondary());
                    }
                    if !e.restricted.is_empty() {
                        line(ctx, &mut y, &format!("Only the system can allow {}.", e.restricted.join(", ")), t.text_secondary());
                    }
                    // Running in the background (background-apps.md §3.2):
                    // a switch per persona, off until the person turns it on.
                    if e.background.is_some() {
                        y += em(8.0);
                        let named = p.named();
                        for persona in std::iter::once("personal".to_string()).chain(named.iter().map(|(n, _)| n.clone())) {
                            let Some(words) = apps::background_words(e, &persona, !named.is_empty()) else { break };
                            let on = apps::background_on(e, &persona);
                            text(ctx, em(38.0), y + em(16.0), &words, type_size::SM, Weight::Regular, t.text_primary());
                            let state = match (busy, on) {
                                (true, _) => "Changing…",
                                (false, true) => "On",
                                (false, false) if e.background.as_ref().is_some_and(|b| b.stale) => "Off: it changed since you allowed it",
                                (false, false) => "Off",
                            };
                            text(ctx, em(38.0), y + em(32.0), state, type_size::XS, Weight::Regular, t.text_secondary());
                            let lab = if on { "Turn off" } else { "Turn on" };
                            let bx = pw - em(12.0) - width(lab, type_size::SM, Weight::Medium) - em(24.0);
                            let (pg, id) = (self.apps.clone(), e.id.clone());
                            button(ctx, bx, y + em(5.0), lab, if on { Look::Active } else { Look::Secondary }, p.busy.is_none(), move || {
                                let token = pergola::clipboard::current_activation();
                                with_apps(&pg, |a| a.set_background(&id, &persona, !on, token))
                            });
                            y += em(40.0);
                        }
                    }
                    // Its ports (background-apps.md §4.2): this computer,
                    // then the network the computer is on now.
                    let rows = apps::listen_rows(e);
                    if !rows.is_empty() {
                        y += em(8.0);
                    }
                    for r in rows {
                        text(ctx, em(38.0), y + em(16.0), &r.words, type_size::SM, Weight::Regular, t.text_primary());
                        let state = match (busy, r.on, &r.blocked) {
                            (true, _, _) => "Changing…".to_string(),
                            (false, true, _) => "On".into(),
                            (false, false, Some(why)) => format!("Off: {why}"),
                            (false, false, None) if r.network => "Off. A network is known by its saved Wi-Fi entry or its router: a guard against mistakes, not against someone on it".into(),
                            (false, false, None) => "Off".into(),
                        };
                        text(ctx, em(38.0), y + em(32.0), &state, type_size::XS, Weight::Regular, t.text_secondary());
                        let lab = if r.on { "Turn off" } else { "Turn on" };
                        let bx = pw - em(12.0) - width(lab, type_size::SM, Weight::Medium) - em(24.0);
                        let (pg, id, net, on) = (self.apps.clone(), e.id.clone(), r.network, r.on);
                        let enabled = p.busy.is_none() && (r.on || r.blocked.is_none());
                        button(ctx, bx, y + em(5.0), lab, if r.on { Look::Active } else { Look::Secondary }, enabled, move || {
                            let token = pergola::clipboard::current_activation();
                            with_apps(&pg, |a| a.set_listen(&id, net, !on, token))
                        });
                        y += em(40.0);
                    }
                    // Per-app Game Mode controls (`game-mode.md` §10): policy + consent + companion opt-in.
                    let gm = self.game_mode.get_cloned();
                    let gm_entry = gm.app_entry(&e.id, &e.name);
                    y += em(8.0);
                    text(ctx, em(38.0), y + em(15.0), "Game Mode", type_size::SM, Weight::Medium, t.text_primary());
                    let seg_labels: Vec<String> = AppGameModePolicy::ALL.iter().map(|m| m.label().to_string()).collect();
                    let (gm_m, eid, ename) = (self.game_mode.clone(), e.id.clone(), e.name.clone());
                    segmented_row(
                        ctx,
                        em(140.0),
                        y,
                        (pw - em(152.0)).max(em(180.0)),
                        seg_labels,
                        gm_entry.policy.index(),
                        move |idx| {
                            let pol = AppGameModePolicy::from_index(idx);
                            with_game_mode(&gm_m, |p| p.set_app_policy(&eid, &ename, pol));
                        },
                    );
                    y += em(36.0);
                    if let Some(note) = apps::game_mode_hint_note(gm_entry.declared_game_hint, gm_entry.hint_consented) {
                        text(ctx, em(38.0), y + em(11.0), note, type_size::XS, Weight::Regular, t.text_secondary());
                        y += em(22.0);
                    }
                    if gm_entry.declared_game_hint && !gm_entry.hint_consented {
                        if gm.confirm_hint.as_deref() == Some(e.id.as_str()) {
                            text(
                                ctx,
                                em(38.0),
                                y + em(14.0),
                                &format!("Confirm allowing {}'s game category hint for auto Game Mode?", e.name),
                                type_size::XS,
                                Weight::Medium,
                                t.text_primary(),
                            );
                            y += em(24.0);
                            let mut bx = em(38.0);
                            let (gm_m, eid, ename) = (self.game_mode.clone(), e.id.clone(), e.name.clone());
                            bx += button(ctx, bx, y, "Confirm game hint", Look::Primary, true, move || {
                                with_game_mode(&gm_m, |p| p.confirm_hint_consent(&eid, &ename));
                            }) + em(8.0);
                            let gm_m = self.game_mode.clone();
                            button(ctx, bx, y, "Cancel", Look::Ghost, true, move || {
                                with_game_mode(&gm_m, GameModePage::cancel_hint_consent);
                            });
                            y += em(36.0);
                        } else {
                            let (gm_m, eid) = (self.game_mode.clone(), e.id.clone());
                            button(ctx, em(38.0), y, "Allow game hint", Look::Secondary, true, move || {
                                with_game_mode(&gm_m, |p| p.request_hint_consent(&eid));
                            });
                            y += em(36.0);
                        }
                    } else if gm_entry.hint_consented {
                        let (gm_m, eid) = (self.game_mode.clone(), e.id.clone());
                        button(ctx, em(38.0), y, "Revoke game hint consent", Look::Ghost, true, move || {
                            with_game_mode(&gm_m, |p| p.revoke_hint_consent(&eid));
                        });
                        y += em(36.0);
                    }
                    let (gm_m, eid, ename) = (self.game_mode.clone(), e.id.clone(), e.name.clone());
                    pill_check(
                        ctx,
                        em(38.0),
                        y,
                        "Keep responsive during Game Mode",
                        gm_entry.keep_responsive,
                        true,
                        move || with_game_mode(&gm_m, |p| p.toggle_keep_responsive(&eid, &ename)),
                    );
                    y += em(36.0);
                    line(ctx, &mut y, &e.id, t.text_tertiary());
                    y += em(8.0);
                }
            }
            // Links (opening-links.md §4.4): which app opens each scheme.
            y += em(18.0);
            text(ctx, 0.0, y + em(12.0), "Links", type_size::MD, Weight::Semibold, t.text_primary());
            y += em(30.0);
            match &p.links {
                None => {
                    text(ctx, 0.0, y + em(10.0), "Asking which apps open links…", type_size::SM, Weight::Regular, t.text_tertiary());
                    y += em(28.0);
                }
                Some(Err(why)) => {
                    text(ctx, 0.0, y + em(10.0), &format!("Links' apps are not available: {why}"), type_size::SM, Weight::Regular, t.text_secondary());
                    y += em(28.0);
                }
                Some(Ok(v)) if v.is_empty() => {
                    text(ctx, 0.0, y + em(10.0), "No app here opens links.", type_size::SM, Weight::Regular, t.text_tertiary());
                    y += em(28.0);
                }
                Some(Ok(_)) => {}
            }
            for l in p.schemes() {
                let open = p.link_open.as_deref() == Some(l.scheme.as_str());
                let busy = p.link_busy.as_deref() == Some(l.scheme.as_str());
                let rh = em(56.0);
                rect(ctx, 0.0, y, pw, rh, t.border_default(), 8.0);
                let (pg, sc) = (self.apps.clone(), l.scheme.clone());
                area(ctx, Rect::new(1.0, y + 1.0, (pw - 2.0).max(1.0), rh - 2.0), 7.0, t.bg_elevated(), t.state_hover().over(t.bg_elevated()), move || with_apps(&pg, |a| a.toggle_link(&sc)));
                icon(ctx, em(14.0), y + (rh - 14.0) / 2.0, if open { ph::CARET_DOWN } else { ph::CARET_RIGHT }, 14.0, t.text_secondary());
                text(ctx, em(38.0), y + em(20.0), &format!("{} links", l.scheme), type_size::MD, Weight::Medium, t.text_primary());
                text(ctx, em(38.0), y + em(40.0), &if busy { "Changing…".to_string() } else { apps::link_status(l) }, type_size::SM, Weight::Regular, t.text_secondary());
                ctx.pop();
                y += rh + em(6.0);
                if let Some((_, why)) = p.link_note.as_ref().filter(|(s, _)| *s == l.scheme) {
                    text(ctx, em(38.0), y + em(12.0), why, type_size::SM, Weight::Regular, t.danger_fg());
                    y += em(28.0);
                }
                if open {
                    // Each app that takes it, and Ask each time; the press
                    // goes with the ask, as Allow's does.
                    let choices: Vec<(Option<String>, String, bool)> = l.apps.iter()
                        .map(|c| (Some(c.id.clone()), c.name.clone(), l.yours && c.default))
                        .chain([(None, "Ask each time".to_string(), !l.yours && !l.apps.iter().any(|c| c.default))])
                        .collect();
                    for (app, name, now) in choices {
                        let bh = em(36.0);
                        text(ctx, em(38.0), y + em(18.0), &name, type_size::SM, Weight::Regular, t.text_primary());
                        if now {
                            let l2 = "In use";
                            text(ctx, pw - em(12.0) - width(l2, type_size::SM, Weight::Medium) - em(12.0), y + em(18.0), l2, type_size::SM, Weight::Medium, t.accent_fg());
                        } else {
                            let lab = if app.is_some() { "Use" } else { "Ask" };
                            let bx = pw - em(12.0) - width(lab, type_size::SM, Weight::Medium) - em(24.0);
                            let (pg, sc) = (self.apps.clone(), l.scheme.clone());
                            button(ctx, bx, y + em(3.0), lab, Look::Secondary, p.link_busy.is_none(), move || {
                                let token = pergola::clipboard::current_activation();
                                with_apps(&pg, |a| a.set_link(&sc, app.as_deref(), token))
                            });
                        }
                        y += bh;
                    }
                    y += em(8.0);
                }
            }
            // Share (share-sheet.md §4.4): the apps the share sheet
            // offers, in its order; Hide and Move up, each on a press.
            y += em(18.0);
            text(ctx, 0.0, y + em(12.0), "Share", type_size::MD, Weight::Semibold, t.text_primary());
            y += em(30.0);
            match &p.share {
                None => {
                    text(ctx, 0.0, y + em(10.0), "Asking which apps take shares…", type_size::SM, Weight::Regular, t.text_tertiary());
                    y += em(28.0);
                }
                Some(Err(why)) => {
                    text(ctx, 0.0, y + em(10.0), &format!("The share sheet's apps are not available: {why}"), type_size::SM, Weight::Regular, t.text_secondary());
                    y += em(28.0);
                }
                Some(Ok(v)) if v.is_empty() => {
                    text(ctx, 0.0, y + em(10.0), "No app here takes shares.", type_size::SM, Weight::Regular, t.text_tertiary());
                    y += em(28.0);
                }
                Some(Ok(_)) => {
                    text(ctx, 0.0, y + em(10.0), "The share sheet lists these apps in this order.", type_size::SM, Weight::Regular, t.text_secondary());
                    y += em(28.0);
                }
            }
            if let Some(why) = &p.share_note {
                text(ctx, 0.0, y + em(10.0), why, type_size::SM, Weight::Regular, t.danger_fg());
                y += em(28.0);
            }
            for (i, r) in p.share_targets().iter().enumerate() {
                let rh = em(48.0);
                card(ctx, 0.0, y, pw, rh);
                let fg = if r.hidden { t.text_tertiary() } else { t.text_primary() };
                text(ctx, em(16.0), y + em(18.0), &r.name, type_size::MD, Weight::Medium, fg);
                text(ctx, em(16.0), y + em(36.0), &if r.hidden { "Not on the share sheet".to_string() } else { r.id.clone() }, type_size::XS, Weight::Regular, t.text_tertiary());
                let lab = if r.hidden { "Show" } else { "Hide" };
                let bx = pw - em(12.0) - width(lab, type_size::SM, Weight::Medium) - em(24.0);
                let (pg, id, hide) = (self.apps.clone(), r.id.clone(), !r.hidden);
                button(ctx, bx, y + em(9.0), lab, Look::Secondary, !p.share_busy, move || {
                    let token = pergola::clipboard::current_activation();
                    with_apps(&pg, |a| a.share_hide(&id, hide, token))
                });
                if i > 0 {
                    let up = "Move up";
                    let ux = bx - em(8.0) - width(up, type_size::SM, Weight::Medium) - em(24.0);
                    let (pg, id) = (self.apps.clone(), r.id.clone());
                    button(ctx, ux, y + em(9.0), up, Look::Secondary, !p.share_busy, move || {
                        let token = pergola::clipboard::current_activation();
                        with_apps(&pg, |a| a.share_up(&id, token))
                    });
                }
                y += rh + em(6.0);
            }
            if let Some(Node::Stack { rect, .. }) = ctx.tree.get_mut(g) {
                rect.size.h = y;
            }
            ctx.pop();
        });
        ScrollView::new(self.apps_scroll.clone(), Rect::new(x0, top, pw, (y_end - top - em(8.0)).max(em(60.0))), content)
            .key(94)
            .backdrop(t.bg_canvas())
            .emit(ctx);
    }

    /// The Personas page (personas.md §2, §6): Personal and the named
    /// personas with their colours, Add a persona, Remove (which asks
    /// twice, then Sigillum's sheet), and the switches between personas.
    fn personas(&self, ctx: &mut Ctx, x0: f32, pw: f32, y0: f32, y_end: f32) {
        let p = self.apps.get_cloned();
        let t = ctx.theme;
        let mut y = y0 + em(18.0);
        text(ctx, x0, y + em(12.0), "Personas", type_size::MD, Weight::Semibold, t.text_primary());
        y += em(36.0);
        match &p.crossings {
            None => {
                text(ctx, x0, y + em(10.0), "Asking for your personas…", type_size::SM, Weight::Regular, t.text_tertiary());
                return;
            }
            Some(Err(why)) => {
                let ch = em(64.0);
                card(ctx, x0, y, pw, ch);
                icon(ctx, x0 + em(16.0), y + (ch - 20.0) / 2.0, ph::USERS, 20.0, t.text_secondary());
                text(ctx, x0 + em(52.0), y + em(23.0), "Personas are not available", type_size::MD, Weight::Medium, t.text_primary());
                text(ctx, x0 + em(52.0), y + em(43.0), &format!("{why}; trying again"), type_size::SM, Weight::Regular, t.text_secondary());
                return;
            }
            Some(Ok(_)) => {}
        }
        text(ctx, x0, y + em(8.0), "Each persona's apps keep their own data, accounts and network.", type_size::SM, Weight::Regular, t.text_secondary());
        y += em(28.0);
        let top = y;
        let swatch = |ctx: &mut Ctx, x: f32, y: f32, d: f32, colour: Option<&str>| {
            match colour.and_then(fresco_protocol::persona::rgb) {
                Some([r, g, b]) => { rect(ctx, x, y, d, d, Color::from_hex(&format!("#{r:02x}{g:02x}{b:02x}")), d / 2.0); }
                None => {
                    rect(ctx, x, y, d, d, ctx.theme.border_strong(), d / 2.0);
                    let k = em(2.0);
                    rect(ctx, x + k, y + k, d - 2.0 * k, d - 2.0 * k, ctx.theme.bg_elevated(), d / 2.0);
                }
            }
        };
        let content = pergola::view::Draw(|ctx: &mut Ctx| {
            let t = ctx.theme;
            let g = ctx.push(Node::stack(pergola::geom::Axis::Vertical, Rect::new(0.0, 0.0, pw, 0.0), 0.0));
            ctx.set_flex(g, FlexStyle { free: true, ..FlexStyle::default() });
            let mut y = 0.0;
            // Personal: always there.
            let rh = em(56.0);
            card(ctx, 0.0, y, pw, rh);
            swatch(ctx, em(16.0), y + (rh - em(16.0)) / 2.0, em(16.0), None);
            text(ctx, em(44.0), y + em(20.0), "Personal", type_size::MD, Weight::Medium, t.text_primary());
            text(ctx, em(44.0), y + em(40.0), "Always here; your home folders", type_size::SM, Weight::Regular, t.text_secondary());
            y += rh + em(8.0);
            let free = p.free_colours();
            for (name, colour) in p.named() {
                let busy = p.persona_busy.as_deref() == Some(name.as_str());
                let confirm = p.persona_confirm.as_deref() == Some(name.as_str());
                let rh = em(if confirm { 132.0 } else { 92.0 });
                card(ctx, 0.0, y, pw, rh);
                swatch(ctx, em(16.0), y + em(20.0), em(16.0), Some(colour));
                text(ctx, em(44.0), y + em(28.0), &apps::persona_name(name), type_size::MD, Weight::Medium, t.text_primary());
                let lab = "Remove…";
                let bx = pw - em(12.0) - width(lab, type_size::SM, Weight::Medium) - em(24.0);
                if !confirm {
                    let (pg, n) = (self.apps.clone(), name.clone());
                    button(ctx, bx, y + em(13.0), lab, Look::Secondary, p.persona_busy.is_none(), move || {
                        let token = pergola::clipboard::current_activation();
                        with_apps(&pg, |a| a.remove_persona(&n, token))
                    });
                }
                // Its colour: the other free colours, a press each.
                text(ctx, em(44.0), y + em(60.0), "Colour", type_size::SM, Weight::Regular, t.text_secondary());
                let mut cx = em(100.0);
                let d = em(20.0);
                for c in std::iter::once(colour.as_str()).chain(free.iter().copied()) {
                    let here = c == colour;
                    if here {
                        rect(ctx, cx - em(3.0), y + em(50.0) - em(3.0), d + em(6.0), d + em(6.0), t.focus_ring(), (d + em(6.0)) / 2.0);
                    }
                    let (pg, n, cc) = (self.apps.clone(), name.clone(), c.to_string());
                    area(ctx, Rect::new(cx, y + em(50.0), d, d), d / 2.0, Color::TRANSPARENT, Color::TRANSPARENT, move || {
                        let token = pergola::clipboard::current_activation();
                        with_apps(&pg, |a| a.set_colour(&n, &cc, token))
                    });
                    swatch(ctx, cx, y + em(50.0), d, Some(c));
                    ctx.pop();
                    cx += d + em(10.0);
                }
                if busy {
                    text(ctx, cx + em(8.0), y + em(60.0), "Changing…", type_size::SM, Weight::Regular, t.text_tertiary());
                }
                if confirm {
                    let w1 = format!("Removing {} deletes its apps\u{2019} data on this computer.", apps::persona_name(name));
                    text(ctx, em(44.0), y + em(90.0), &w1, type_size::SM, Weight::Regular, t.danger_fg());
                    let l2 = format!("Remove {}", apps::persona_name(name));
                    let (pg, n) = (self.apps.clone(), name.clone());
                    let bw = button(ctx, em(44.0), y + em(102.0) - em(4.0) + em(6.0), &l2, Look::Danger, true, move || {
                        let token = pergola::clipboard::current_activation();
                        with_apps(&pg, |a| a.remove_persona(&n, token))
                    });
                    let pg = self.apps.clone();
                    button(ctx, em(52.0) + bw, y + em(104.0), "Cancel", Look::Ghost, true, move || with_apps(&pg, |a| a.cancel_remove_persona()));
                }
                y += rh;
                if let Some((_, why)) = p.persona_note.as_ref().filter(|(n, _)| n == name) {
                    text(ctx, em(16.0), y + em(12.0), why, type_size::SM, Weight::Regular, t.danger_fg());
                    y += em(24.0);
                }
                y += em(8.0);
            }
            // Add a persona: a name, a free colour, Add (the single Primary CTA on Personas).
            y += em(12.0);
            text(ctx, 0.0, y + em(12.0), "Add a persona", type_size::MD, Weight::Semibold, t.text_primary());
            y += em(32.0);
            match p.new_colour() {
                None => {
                    text(ctx, 0.0, y + em(10.0), "Eight personas at most: every colour is taken.", type_size::SM, Weight::Regular, t.text_secondary());
                    y += em(28.0);
                }
                Some(chosen) => {
                    let (pg, field) = (self.apps.clone(), self.persona_field.clone());
                    pergola::widgets::TextField::new(self.persona_field.clone())
                        .placeholder("Name, like Work or School")
                        .at(0.0, y)
                        .width(em(220.0))
                        .on_submit(move |v| {
                            let token = pergola::clipboard::current_activation();
                            let v = v.to_string();
                            with_apps(&pg, |a| a.add_persona(&v, token));
                            if pg.get_cloned().persona_busy.is_some() { field.set(Default::default()); }
                        })
                        .render(ctx);
                    let (pg, field) = (self.apps.clone(), self.persona_field.clone());
                    let lab = if p.persona_busy.as_deref() == Some("") { "Adding…" } else { "Add" };
                    button(ctx, em(232.0), y + em(2.0), lab, Look::Primary, p.persona_busy.is_none(), move || {
                        let token = pergola::clipboard::current_activation();
                        let v = field.get_cloned().text().to_string();
                        with_apps(&pg, |a| a.add_persona(&v, token));
                        if pg.get_cloned().persona_busy.is_some() { field.set(Default::default()); }
                    });
                    y += em(44.0);
                    text(ctx, 0.0, y + em(10.0), "Colour", type_size::SM, Weight::Regular, t.text_secondary());
                    let mut cx = em(56.0);
                    let d = em(20.0);
                    for c in free.iter().copied() {
                        if c == chosen {
                            rect(ctx, cx - em(3.0), y - em(3.0), d + em(6.0), d + em(6.0), t.focus_ring(), (d + em(6.0)) / 2.0);
                        }
                        let (pg, cc) = (self.apps.clone(), c.to_string());
                        area(ctx, Rect::new(cx, y, d, d), d / 2.0, Color::TRANSPARENT, Color::TRANSPARENT, move || with_apps(&pg, |a| a.choose_new_colour(&cc)));
                        swatch(ctx, cx, y, d, Some(c));
                        ctx.pop();
                        cx += d + em(10.0);
                    }
                    y += em(32.0);
                    if let Some((_, why)) = p.persona_note.as_ref().filter(|(n, _)| n.is_empty()) {
                        text(ctx, 0.0, y + em(8.0), why, type_size::SM, Weight::Regular, t.danger_fg());
                        y += em(24.0);
                    }
                }
            }
            // Between personas (personas.md §6): a switch per direction
            // and kind, off by default; on asks Sigillum's sheet too.
            let dirs = p.directions();
            if !dirs.is_empty() {
                y += em(18.0);
                text(ctx, 0.0, y + em(12.0), "Between personas", type_size::MD, Weight::Semibold, t.text_primary());
                y += em(30.0);
            }
            if let Some(Err(why)) = &p.crossings {
                text(ctx, 0.0, y + em(10.0), &format!("The switches are not available: {why}"), type_size::SM, Weight::Regular, t.text_secondary());
                y += em(28.0);
            }
            for (from, to) in dirs {
                text(ctx, 0.0, y + em(14.0), &format!("{} to {}", apps::persona_name(&from), apps::persona_name(&to)), type_size::MD, Weight::Medium, t.text_primary());
                y += em(28.0);
                for kind in portcullis_ipc::CROSSING_KINDS {
                    let sw = portcullis_ipc::CrossingSwitch { from: from.clone(), to: to.clone(), kind: kind.to_string() };
                    let on = p.crossing_on(&sw);
                    let busy = p.crossing_busy.as_ref().filter(|(s, _)| *s == sw).map(|(_, to_on)| *to_on);
                    let bh = em(40.0);
                    text(ctx, em(16.0), y + em(16.0), &apps::crossing_words(&sw), type_size::SM, Weight::Regular, t.text_primary());
                    let state = match busy {
                        Some(true) => "Confirm it's you…",
                        Some(false) => "Turning off…",
                        None if on => "On",
                        None => "Off",
                    };
                    text(ctx, em(16.0), y + em(32.0), state, type_size::XS, Weight::Regular, t.text_secondary());
                    let lab = if on { "Turn off" } else { "Turn on" };
                    let bx = pw - em(12.0) - width(lab, type_size::SM, Weight::Medium) - em(24.0);
                    let pg = self.apps.clone();
                    button(ctx, bx, y + em(5.0), lab, if on { Look::Active } else { Look::Secondary }, p.crossing_busy.is_none(), move || {
                        let token = pergola::clipboard::current_activation();
                        with_apps(&pg, |a| a.set_crossing(sw.clone(), !on, token))
                    });
                    y += bh;
                    if let Some((_, why)) = p.crossing_note.as_ref().filter(|(s, _)| s.from == from && s.to == to && s.kind == *kind) {
                        text(ctx, em(16.0), y + em(6.0), why, type_size::SM, Weight::Regular, t.danger_fg());
                        y += em(24.0);
                    }
                }
                y += em(8.0);
            }
            if let Some(Node::Stack { rect, .. }) = ctx.tree.get_mut(g) {
                rect.size.h = y;
            }
            ctx.pop();
        });
        ScrollView::new(self.persona_scroll.clone(), Rect::new(x0, top, pw, (y_end - top - em(8.0)).max(em(60.0))), content)
            .key(95)
            .backdrop(t.bg_canvas())
            .emit(ctx);
    }
}

pub fn with_bt(page: &Mutable<BtPage>, f: impl FnOnce(&mut BtPage)) {
    let mut p = page.get_cloned();
    f(&mut p);
    page.set(p);
}

impl CuriaView {
    /// The Bluetooth page (curia.md §14). At most 1 `accent_fill` CTA in every state.
    fn bluetooth(&self, ctx: &mut Ctx, x0: f32, pw: f32, y0: f32, y_end: f32) {
        let p = self.bt.get_cloned();
        let t = ctx.theme;
        let mut y = y0 + em(18.0);
        text(ctx, x0, y + em(12.0), "Bluetooth", type_size::MD, Weight::Semibold, t.text_primary());
        y += em(36.0);
        let status_card = |ctx: &mut Ctx, y: f32, g: char, head: &str, sub: &str| {
            let t = ctx.theme;
            let ch = em(64.0);
            card(ctx, x0, y, pw, ch);
            icon(ctx, x0 + em(16.0), y + (ch - 20.0) / 2.0, g, 20.0, t.text_secondary());
            text(ctx, x0 + em(52.0), y + em(23.0), head, type_size::MD, Weight::Medium, t.text_primary());
            text(ctx, x0 + em(52.0), y + em(43.0), sub, type_size::SM, Weight::Regular, t.text_secondary());
        };
        match (&p.link, &p.status) {
            (Some(Err(why)), _) => {
                status_card(ctx, y, ph::BLUETOOTH_SLASH, "Bluetooth is not available", &format!("{why}; trying again"));
                return;
            }
            (_, None) => {
                text(ctx, x0, y + em(10.0), "Asking vinculumd for Bluetooth…", type_size::SM, Weight::Regular, t.text_tertiary());
                return;
            }
            _ => {}
        }
        let st = p.status.clone().unwrap_or(bt::Status { ready: false, powered: false, address: None, scanning: false, pairable: false });
        let (head, sub) = match (&st.address, st.ready, st.powered) {
            (_, false, _) => ("Bluetooth is not ready", "The Bluetooth adapter is starting or not plugged in".to_string()),
            (_, true, false) => ("Bluetooth is off", "Paired devices can't connect until it is on".to_string()),
            (Some(a), true, true) => ("Bluetooth is on", format!("This computer is {a}")),
            (None, true, true) => ("Bluetooth is on", "Ready".to_string()),
        };
        let on = st.ready && st.powered;
        let has_prompt_cta = matches!(p.prompt, Some((_, Prompt::Confirm { .. } | Prompt::EnterPasskey)));
        status_card(ctx, y, if on { ph::BLUETOOTH } else { ph::BLUETOOTH_SLASH }, head, &sub);
        if st.ready {
            // Right to left: Turn off/on, then Find devices while on.
            let mut bx = x0 + pw - em(16.0);
            let pl = if st.powered { "Turn off" } else { "Turn on" };
            bx -= width(pl, type_size::SM, Weight::Medium) + em(24.0);
            let (pg, want) = (self.bt.clone(), !st.powered);
            let power_look = if st.powered {
                Look::Ghost
            } else if has_prompt_cta {
                Look::Secondary
            } else {
                Look::Primary
            };
            button(ctx, bx, y + em(17.0), pl, power_look, true, move || with_bt(&pg, |b| b.power(want)));
            if on {
                let l = if st.scanning { "Stop looking" } else { "Find devices" };
                bx -= width(l, type_size::SM, Weight::Medium) + em(32.0);
                let pg = self.bt.clone();
                let scan_look = if st.scanning || has_prompt_cta { Look::Secondary } else { Look::Primary };
                button(ctx, bx, y + em(17.0), l, scan_look, true, move || with_bt(&pg, BtPage::toggle_scan));
            }
        }
        y += em(76.0);
        let name_of = |a: &vinculum_control::Addr| {
            p.found.iter().find(|f| f.address == *a).map(|f| bt::label(f.name.as_deref(), a))
                .or_else(|| p.devices.as_ref().and_then(|v| v.iter().find(|d| d.address == *a)).map(|d| bt::label(Some(&d.name), a)))
                .unwrap_or_else(|| a.to_string())
        };
        // A pairing prompt: drawn here, by the trusted settings app only.
        if let Some((a, prompt)) = p.prompt {
            let name = name_of(&a);
            let ch = em(if matches!(prompt, Prompt::EnterPasskey) { 108.0 } else { 76.0 });
            rect(ctx, x0, y, pw, ch, t.accent_mark(), 8.0);
            rect(ctx, x0 + 1.0, y + 1.0, pw - 2.0, ch - 2.0, t.accent_bg(), 7.0);
            let (head, sub) = match prompt {
                Prompt::Confirm { number: Some(n) } => (format!("Does {name} show {:03} {:03}?", n / 1000, n % 1000), "Pair only if the numbers match.".to_string()),
                Prompt::Confirm { number: None } => (format!("Pair with {name}?"), "It shows no code to compare.".to_string()),
                Prompt::Display { passkey } => (format!("Type {:06} on {name}", passkey), "Then press Enter on it.".to_string()),
                Prompt::EnterPasskey => (format!("Type the code {name} shows"), "Six digits.".to_string()),
            };
            text(ctx, x0 + em(16.0), y + em(24.0), &head, type_size::MD, Weight::Semibold, t.text_primary());
            text(ctx, x0 + em(16.0), y + em(48.0), &sub, type_size::SM, Weight::Regular, t.text_secondary());
            let mut bx = x0 + pw - em(16.0);
            let by = y + em(23.0);
            let mut right = |ctx: &mut Ctx, l: &str, look: Look, f: Box<dyn Fn()>| {
                bx -= width(l, type_size::SM, Weight::Medium) + em(24.0);
                button(ctx, bx, by, l, look, true, f);
                bx -= em(8.0);
            };
            match prompt {
                Prompt::Confirm { .. } => {
                    let pg = self.bt.clone();
                    right(ctx, "Cancel", Look::Ghost, Box::new(move || with_bt(&pg, |b| b.confirm(false))));
                    let pg = self.bt.clone();
                    right(ctx, "Pair", Look::Primary, Box::new(move || with_bt(&pg, |b| b.confirm(true))));
                }
                Prompt::Display { .. } => {
                    let pg = self.bt.clone();
                    right(ctx, "Done", Look::Secondary, Box::new(move || with_bt(&pg, BtPage::dismiss_display)));
                }
                Prompt::EnterPasskey => {
                    let (pg, code) = (self.bt.clone(), self.bt_code.clone());
                    right(ctx, "Cancel", Look::Ghost, Box::new(move || { code.set(Default::default()); with_bt(&pg, |b| b.passkey(None)) }));
                    let (pg, code) = (self.bt.clone(), self.bt_code.clone());
                    right(ctx, "Pair", Look::Primary, Box::new(move || { let c = code.get_cloned().text().to_string(); code.set(Default::default()); with_bt(&pg, |b| b.passkey(Some(&c))) }));
                    let (pg, code) = (self.bt.clone(), self.bt_code.clone());
                    pergola::widgets::TextField::new(self.bt_code.clone())
                        .placeholder("123456")
                        .autofocus(true)
                        .at(x0 + em(16.0), y + em(64.0))
                        .width(em(160.0))
                        .on_submit(move |v| { code.set(Default::default()); with_bt(&pg, |b| b.passkey(Some(v))) })
                        .render(ctx);
                }
            }
            y += ch + em(12.0);
        }
        let top = y;
        let content = pergola::view::Draw(|ctx: &mut Ctx| {
            let t = ctx.theme;
            let g = ctx.push(Node::stack(pergola::geom::Axis::Vertical, Rect::new(0.0, 0.0, pw, 0.0), 0.0));
            ctx.set_flex(g, FlexStyle { free: true, ..FlexStyle::default() });
            let mut y = em(4.0);
            let row = |ctx: &mut Ctx, y: f32, head: &str, sub: &str| {
                let t = ctx.theme;
                card(ctx, 0.0, y, pw, em(56.0));
                text(ctx, em(16.0), y + em(20.0), head, type_size::MD, Weight::Medium, t.text_primary());
                text(ctx, em(16.0), y + em(40.0), sub, type_size::SM, Weight::Regular, t.text_secondary());
            };
            let buttons = |ctx: &mut Ctx, y: f32, items: Vec<(String, Look, bool, Box<dyn Fn()>)>| {
                let mut bx = pw - em(12.0);
                for (l, look, on, f) in items {
                    bx -= width(&l, type_size::SM, Weight::Medium) + em(24.0);
                    button(ctx, bx, y + em(13.0), &l, look, on, f);
                    bx -= em(8.0);
                }
            };
            text(ctx, 0.0, y + em(10.0), "Paired devices", type_size::SM, Weight::Semibold, t.text_secondary());
            y += em(30.0);
            match &p.devices {
                Some(v) if v.is_empty() => {
                    text(ctx, 0.0, y + em(10.0), "None yet. Find devices to pair one.", type_size::SM, Weight::Regular, t.text_tertiary());
                    y += em(32.0);
                }
                None => {
                    y += em(8.0);
                }
                Some(v) => {
                    for d in v {
                        let a = d.address;
                        row(ctx, y, &bt::label(Some(&d.name), &a), &bt::device_line(d));
                        let pg = self.bt.clone();
                        let mut items: Vec<(String, Look, bool, Box<dyn Fn()>)> = Vec::new();
                        if p.confirm_forget != Some(a) {
                            let pg2 = pg.clone();
                            items.push(("Forget".into(), Look::Ghost, true, Box::new(move || with_bt(&pg2, |b| b.forget(a)))));
                            if d.connected {
                                items.push(("Disconnect".into(), Look::Secondary, true, Box::new(move || with_bt(&pg, |b| b.disconnect(a)))));
                            } else {
                                items.push(("Connect".into(), Look::Secondary, on, Box::new(move || with_bt(&pg, |b| b.connect(a)))));
                            }
                        }
                        buttons(ctx, y, items);
                        y += em(62.0);
                        if p.confirm_forget == Some(a) {
                            text(ctx, em(16.0), y + em(15.0), &format!("Forget {}? To use it again, pair it again.", bt::label(Some(&d.name), &a)), type_size::SM, Weight::Regular, t.text_primary());
                            let pg = self.bt.clone();
                            let pg2 = pg.clone();
                            buttons(ctx, y - em(13.0), vec![
                                ("Cancel".into(), Look::Ghost, true, Box::new(move || with_bt(&pg, BtPage::cancel_forget))),
                                ("Forget".into(), Look::Danger, true, Box::new(move || with_bt(&pg2, |b| b.forget(a)))),
                            ]);
                            y += em(38.0);
                        }
                    }
                }
            }
            if st.scanning || !p.found.is_empty() {
                y += em(8.0);
                text(ctx, 0.0, y + em(10.0), "Devices nearby", type_size::SM, Weight::Semibold, t.text_secondary());
                y += em(30.0);
                if p.found.is_empty() {
                    text(ctx, 0.0, y + em(10.0), "Looking… Put the device in pairing mode.", type_size::SM, Weight::Regular, t.text_tertiary());
                    y += em(32.0);
                }
                for f in &p.found {
                    let a = f.address;
                    row(ctx, y, &bt::label(f.name.as_deref(), &a), &bt::found_line(f));
                    let pg = self.bt.clone();
                    let busy = p.pairing == Some(a);
                    // Per-row Pair is Secondary so the page keeps <= 1 accent_fill CTA.
                    buttons(ctx, y, vec![(if busy { "Pairing…".into() } else { "Pair".into() }, Look::Secondary, !busy && p.pairing.is_none() && on, Box::new(move || with_bt(&pg, |b| b.pair(a))))]);
                    y += em(62.0);
                }
            }
            if let Some(Node::Stack { rect, .. }) = ctx.tree.get_mut(g) {
                rect.size.h = y;
            }
            ctx.pop();
        });
        ScrollView::new(self.bt_scroll.clone(), Rect::new(x0, top, pw, (y_end - top - em(8.0)).max(em(60.0))), content)
            .key(95)
            .backdrop(t.bg_canvas())
            .emit(ctx);
    }
}

pub fn with_devs(page: &Mutable<DevPage>, f: impl FnOnce(&mut DevPage)) {
    let mut p = page.get_cloned();
    f(&mut p);
    page.set(p);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::Got;
    use atrium_netconf::{Nearby, Profile, Status};
    use pergola::theme::Semantic;

    fn texts(v: &CuriaView) -> Vec<String> {
        let (tree, _) = pergola::view::render(v, Semantic::LIGHT);
        tree.iter().filter_map(|(_, n)| if let Node::Text { content, .. } = n { Some(content.clone()) } else { None }).collect()
    }

    fn make_view(which: Which) -> CuriaView {
        CuriaView {
            updates: Mutable::new(Default::default()),
            updates_scroll: Mutable::new(Default::default()),
            workspaces: Mutable::new(Default::default()),
            workspace_scroll: Mutable::new(Default::default()),
            which: Mutable::new(which),
            page: Mutable::new(NetPage::new()),
            devs: Mutable::new(DevPage::default()),
            dev_scroll: Mutable::new(Default::default()),
            secure_boot: Mutable::new(Default::default()),
            sb_confirm: Mutable::new(Default::default()),
            gpu_trial: Mutable::new(Default::default()),
            security_keys: Mutable::new(Default::default()),
            sk_name: Mutable::new(Default::default()),
            fde: Mutable::new(Default::default()),
            fde_pin: Mutable::new(TextEdit::new("").secret(true)),
            disp: Mutable::new(DispPage::default()),
            disp_scroll: Mutable::new(Default::default()),
            power: Mutable::new(Default::default()),
            power_scroll: Mutable::new(Default::default()),
            sound: Mutable::new(SoundPage::default()),
            sound_scroll: Mutable::new(Default::default()),
            game_mode: Mutable::new(GameModePage::new()),
            game_mode_scroll: Mutable::new(Default::default()),
            apps: Mutable::new(AppsPage::default()),
            apps_scroll: Mutable::new(Default::default()),
            bt: Mutable::new(BtPage::default()),
            bt_scroll: Mutable::new(Default::default()),
            bt_code: Mutable::new(Default::default()),
            persona_field: Mutable::new(Default::default()),
            persona_scroll: Mutable::new(Default::default()),
            net_fields: std::array::from_fn(|_| Mutable::new(Default::default())),
            net_scroll: Mutable::new(Default::default()),
            cred: CredentialField::wifi_passphrase(Mutable::new(Default::default())),
            size: Mutable::new((960.0, 720.0)),
            printers: Mutable::new(Default::default()),
            printers_scroll: Mutable::new(Default::default()),
            backup: Mutable::new(Default::default()),
            backup_scroll: Mutable::new(Default::default()),
            printer_fields: std::array::from_fn(|_| Mutable::new(Default::default())),
            vpn: Mutable::new(Default::default()),
            vpn_scroll: Mutable::new(Default::default()),
            vpn_fields: std::array::from_fn(|_| Mutable::new(Default::default())),
            vpn_cred: CredentialField::vpn_secret(Mutable::new(Default::default())),
            palette: CommandPaletteState::new(),
        }
    }

    #[test]
    fn the_network_page_shows_status_networks_and_saved_ones() {
        let mut p = NetPage::new();
        p.take_wants();
        let v = make_view(Which::Network);
        v.page.set(p.clone());
        assert!(texts(&v).iter().any(|s| s == "Network settings are not available"));
        p.apply(Got::Status(Some(Status { link: Link::Wifi, online: Online::Unknown, metered: false, bars: Some(3), ssid: Some(b"home".to_vec()), portal: None })));
        p.apply(Got::Profiles(Ok(vec![Profile { ssid: b"home".to_vec(), open: false, wpa3_only: false, mac: "network".into(), auto: true, prio: 2, metered: false, manual: None, enterprise: false }])));
        p.apply(Got::Nearby(Ok(vec![Nearby { ssid: b"home".to_vec(), security: "wpa2".into(), bars: 3, known: true }, Nearby { ssid: b"cafe".to_vec(), security: "wpa3".into(), bars: 2, known: false }])));
        p.pick(b"cafe");
        v.page.set(p);
        let all = texts(&v);
        for want in ["Wi-Fi: home", "Disconnect", "Wi-Fi networks", "Connected · WPA2", "cafe", "WPA3", "Join", "Saved networks", "Auto-join: on", "Priority 2", "Forget"] {
            assert!(all.iter().any(|s| s == want), "{want} missing from {all:?}");
        }
        // The passphrase row is open under cafe: Arca's slot, never a field of ours.
        let (tree, _) = pergola::view::render(&v, Semantic::LIGHT);
        assert!(!tree.iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content == "Passphrase")));
        assert!(all.iter().any(|s| s == "Cancel"));
    }

    /// What frescod holds after each frame, as the deltas leave it: one
    /// "details" label, never the one before as well.
    #[test]
    fn the_details_label_is_drawn_once_as_the_page_changes() {
        use std::collections::HashMap;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        #[derive(Default)]
        struct Model(HashMap<u32, (Option<String>, Option<u32>)>);
        impl Model {
            fn gone(&mut self, id: u32) {
                self.0.remove(&id);
                let kids: Vec<u32> = self.0.iter().filter(|(_, v)| v.1 == Some(id)).map(|(k, _)| *k).collect();
                for k in kids {
                    self.gone(k);
                }
            }
        }
        impl pergola::Surface for Model {
            fn begin_frame(&mut self) -> std::io::Result<()> { Ok(()) }
            fn end_frame(&mut self) -> std::io::Result<()> { Ok(()) }
            fn set_node(&mut self, id: NodeId, node: &Node, group: Option<NodeId>, _: u32) -> std::io::Result<()> {
                let t = if let Node::Text { content, .. } = node { Some(content.clone()) } else { None };
                self.0.insert(id.0, (t, group.map(|g| g.0)));
                Ok(())
            }
            fn set_group(&mut self, id: NodeId, _: &Node, group: Option<NodeId>, _: u32) -> std::io::Result<()> {
                let kept = self.0.get(&id.0).map(|v| v.0.clone()).unwrap_or(None);
                self.0.insert(id.0, (kept, group.map(|g| g.0)));
                Ok(())
            }
            fn clear_node(&mut self, id: NodeId) -> std::io::Result<()> {
                self.gone(id.0);
                Ok(())
            }
            fn present(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let dirty = Arc::new(AtomicBool::new(true));
        macro_rules! m { ($v:expr) => { Mutable::with_dirty($v, dirty.clone()) }; }
        let mut p = NetPage::new();
        p.take_wants();
        p.apply(Got::Status(Some(Status { link: Link::Wifi, online: Online::Unknown, metered: false, bars: Some(3), ssid: Some(b"home".to_vec()), portal: None })));
        let page = m!(p.clone());
        let cred = CredentialField::wifi_passphrase(Mutable::new(Default::default()));
        let v = CuriaView { updates: m!(Default::default()), updates_scroll: m!(Default::default()), workspaces: m!(Default::default()), workspace_scroll: m!(Default::default()), which: m!(Which::Network), page: page.clone(), devs: m!(DevPage::default()), dev_scroll: m!(Default::default()), secure_boot: m!(Default::default()), sb_confirm: m!(Default::default()), gpu_trial: m!(Default::default()), security_keys: m!(Default::default()), sk_name: m!(Default::default()), fde: m!(Default::default()), fde_pin: m!(TextEdit::new("").secret(true)), disp: m!(DispPage::default()), disp_scroll: m!(Default::default()), power: m!(Default::default()), power_scroll: m!(Default::default()), sound: m!(SoundPage::default()), sound_scroll: m!(Default::default()), game_mode: m!(GameModePage::new()), game_mode_scroll: m!(Default::default()), apps: m!(AppsPage::default()), apps_scroll: m!(Default::default()), bt: m!(BtPage::default()), bt_scroll: m!(Default::default()), bt_code: m!(Default::default()), persona_field: m!(Default::default()), persona_scroll: m!(Default::default()), net_fields: std::array::from_fn(|_| m!(Default::default())), net_scroll: m!(Default::default()), cred, size: m!((960.0, 720.0)), printers: m!(Default::default()), printers_scroll: m!(Default::default()), backup: m!(Default::default()), backup_scroll: m!(Default::default()), printer_fields: std::array::from_fn(|_| m!(Default::default())), vpn: m!(Default::default()), vpn_scroll: m!(Default::default()), vpn_fields: std::array::from_fn(|_| m!(Default::default())), vpn_cred: CredentialField::vpn_secret(Mutable::new(Default::default())), palette: CommandPaletteState::with_dirty(dirty.clone()) };
        let mut app = pergola::App::new_with_flag(v, dirty.clone());
        let mut s = Model::default();
        let labels = |s: &Model| s.0.values().filter_map(|v| v.0.clone()).filter(|t| t.ends_with(" details")).collect::<Vec<_>>();
        pergola::commit(&mut s, &app.tick()).unwrap();
        assert_eq!(labels(&s), vec!["Show details".to_string()]);
        // The saved networks arrive: the label moves down.
        p.apply(Got::Profiles(Ok(vec![Profile { ssid: b"home".to_vec(), open: false, wpa3_only: false, mac: "network".into(), auto: true, prio: 0, metered: false, manual: None, enterprise: false }])));
        page.set(p.clone());
        pergola::commit(&mut s, &app.tick()).unwrap();
        assert_eq!(labels(&s), vec!["Show details".to_string()], "after the list came");
        p.toggle_details();
        page.set(p.clone());
        pergola::commit(&mut s, &app.tick()).unwrap();
        assert_eq!(labels(&s), vec!["Hide details".to_string()], "after the click");
    }

    #[test]
    fn details_show_ip_settings_and_dns_servers() {
        use atrium_netconf::{Iface, Manual};
        let mut p = NetPage::new();
        p.take_wants();
        p.apply(Got::Status(Some(Status { link: Link::Wired, online: Online::Yes, metered: false, bars: None, ssid: None, portal: None })));
        let m = Manual { addr: "10.0.0.5".parse().unwrap(), prefix: 24, router: Some("10.0.0.1".parse().unwrap()), dns: vec![] };
        p.apply(Got::Profiles(Ok(vec![Profile { ssid: b"home".to_vec(), open: false, wpa3_only: false, mac: "network".into(), auto: true, prio: 0, metered: false, manual: Some(m), enterprise: false }])));
        let em0 = Iface { name: "em0".into(), wifi: false, link: "up".into(), addr: Some("192.168.1.9/24".into()), router: None, dns: vec![], mac: String::new(), addrs6: vec![], dns6: vec![], online: Online::Yes, metered: false, egress: true, manual: None, dot1x: None, dot1x_why: None };
        p.apply(Got::Details(Ok(vec![em0])));
        p.apply(Got::OwnDns(Ok((vec!["9.9.9.9".into()], Some("dns.quad9.net".into())))));
        p.toggle_details();
        p.edit_ip(atrium_netconf::Target::Wired("em0".into()));
        p.edit_error = Some("\"10.0.0.300\" is not an IPv4 address".into());
        let v = make_view(Which::Network);
        v.page.set(p);
        let all = texts(&v);
        for want in ["IP settings", "home (Wi-Fi)", "Fixed: 10.0.0.5/24", "em0 (Ethernet)", "Automatic (DHCP)", "Use this address", "Automatic", "Close", "DNS servers", "9.9.9.9, encrypted (dns.quad9.net)", "\"10.0.0.300\" is not an IPv4 address"] {
            assert!(all.iter().any(|s| s == want), "{want} missing from {all:?}");
        }
        // The DNS servers row open: the encrypted DNS field and what it does.
        let mut p = v.page.get_cloned();
        p.edit_dns();
        v.page.set(p);
        let all = texts(&v);
        for want in ["Encrypted (DNS over TLS)", "Save", "With a name, lookups go only to these servers over TLS. If their certificate doesn't match, nothing resolves."] {
            assert!(all.iter().any(|s| s == want), "{want} missing from {all:?}");
        }
    }

    #[test]
    fn the_display_page_shows_appearance_text_size_and_monitors() {
        use crate::display::{Got, Snapshot};
        use fresco_protocol::{WmDisplayMode, WmOutput, WmRect};
        let v = make_view(Which::Display);
        v.disp.set(DispPage::new());
        assert!(texts(&v).iter().any(|s| s == "Asking Forum for the display settings…"));
        with_disp(&v.disp, |p| p.apply(Got::State(Err("forum-wm is not answering".into()))));
        assert!(texts(&v).iter().any(|s| s == "forum-wm is not answering; trying again"));
        let o = |n: u32, x: i32| WmOutput { output: n, identity: 9 + n as u64, rect: WmRect { x, y: 0, w: 1920, h: 1080 }, refresh_mhz: 60000, present: true, scale_milli: 1000, auto_scale_milli: 1000, ui_size_milli: 1000, ui_size_set: false, internal: false, mirror_of: 0, width_mm: 0, height_mm: 0, flapping: false };
        with_disp(&v.disp, |p| p.apply(Got::State(Ok(Snapshot { dark: true, text_size: 1300, dock_mode: forum_ctl::DockMode::AutoHide, dock_size_pct: 12, outputs: vec![o(0, 0), o(1, 1920)], modes: vec![WmDisplayMode { width: 1920, height: 1080, refresh_mhz: 60000, preferred: true }], current: 0 }))));
        with_disp(&v.disp, DispPage::toggle_modes);
        let all = texts(&v);
        let (tree, _) = pergola::view::render(&v, Semantic::LIGHT);
        assert!(tree.iter().any(|(_, n)| matches!(n, Node::Scroll { .. })), "the settings scroll");
        for want in ["Display", "Appearance", "Light", "Dark", "Text size", "130%", "Dock", "Auto-hide", "Always visible", "Dock size", "Small (8%)", "Default (10%)", "Large (12%)", "XL (15%)", "Display 1", "Display 2", "UI size", "Smaller", "Default", "150%", "Resolution", "1920 × 1080 · 60 Hz", "1920 × 1080 · 60 Hz (native)", "Place", "Right of", "Mirror Display 1"] {
            assert!(all.iter().any(|s| s == want), "{want} missing from {all:?}");
        }
    }

    #[test]
    fn the_sound_page_shows_volume_outputs_and_apps() {
        use lyra_protocol::wire::{AppEntry, FromControl, Output, Role, VolumeMode};
        let v = make_view(Which::Sound);
        assert!(texts(&v).iter().any(|s| s == "Asking choragusd for the sound settings…"));
        with_sound(&v.sound, |p| p.lost("choragusd is not running".into()));
        assert!(texts(&v).iter().any(|s| s == "choragusd is not running; trying again"));
        with_sound(&v.sound, |p| {
            p.connected();
            p.apply(FromControl::Apps { master: 0.42, master_muted: false, apps: vec![AppEntry { app_id: "org.atrium.player".into(), label: "Video".into(), role: Role::Media, volume: 0.8, muted: false, streams: 1, spatial: true }] });
            p.apply(FromControl::Outputs { current: 1, outputs: vec![Output { id: 1, name: "Speakers".into(), volume: VolumeMode::Digital, volume_setting: None, hw_volume: false, balance: 0.0, channels: 2, spatial: true }] });
        });
        let all = texts(&v);
        for want in ["Sound", "Volume", "42%", "Mute", "Output", "Speakers", "Balance", "Stereo", "5.1", "Headphone surround", "On", "Volume control", "Automatic", "Fixed (line out)", "Apps", "Player · Video", "80%", "Surround: on"] {
            assert!(all.iter().any(|s| s == want), "{want} missing from {all:?}");
        }
    }

    #[test]
    fn the_apps_page_shows_who_allowed_each_app() {
        use crate::apps::Got;
        use portcullis_ipc::{AccessBy, AccessEntry};
        let v = make_view(Which::Apps);
        assert!(texts(&v).iter().any(|s| s == "Asking which apps are installed…"));
        with_apps(&v.apps, |p| p.apply(Got::List(Err("portcullisd is not answering".into()))));
        assert!(texts(&v).iter().any(|s| s == "portcullisd is not answering; trying again"));
        let e = |id: &str, name: &str, by, missing: Vec<String>, yours: Option<String>, restricted: Vec<String>| AccessEntry { id: id.into(), name: name.into(), by, asks: vec!["Play audio".into(), "Access the microphone".into()], missing, yours, restricted, settings: false, background: None, listen: None };
        with_apps(&v.apps, |p| {
            p.apply(Got::List(Ok(vec![
                e("org.atrium.player", "Player", Some(AccessBy::You), vec![], Some("2026-11-15T09:00:00Z".into()), vec![]),
                e("org.example.rec", "Recorder", None, vec!["Access the microphone".into()], None, vec![]),
                e("org.atrium.curia", "Settings", Some(AccessBy::System), vec![], None, vec!["app-grants".into()]),
            ])));
            p.toggle_open("org.example.rec");
            p.remove("org.atrium.player");
        });
        let all = texts(&v);
        for want in ["Apps", "3 apps, 1 not allowed yet", "Player", "Allowed by you on 2026-11-15", "Recorder", "Asks when it opens", "Allow", "Settings", "Part of the system: allowed by the system", "It asks to", "•  Access the microphone (not allowed yet)", "•  Play audio", "Remove what you allowed Player? It asks again when it next opens.", "Remove", "Cancel"] {
            assert!(all.iter().any(|s| s == want), "{want} missing from {all:?}");
        }
        assert_eq!(all.iter().filter(|s| *s == "Allow").count(), 1, "Settings itself is the system's: no Allow");
    }

    #[test]
    fn app_updates_renders_findings_and_the_sheet_action() {
        let v = make_view(Which::AppUpdates);
        v.updates.set(crate::app_updates::Page {
            rows: vec![opifex::health::AppStatus {
                id: "org.atrium.reader".into(), version: "1".into(), publisher: "Example".into(),
                source: "catalog:Atrium".into(), update: Some("2".into()),
                notes: vec!["Reopen to finish the security update".into()], ..Default::default()
            }], ..Default::default()
        });
        let labels = texts(&v);
        for label in ["org.atrium.reader  1", "catalog:Atrium · Example", "Review 2", "Reopen to finish the security update"] {
            assert!(labels.iter().any(|s| s == label), "{label} missing from {labels:?}");
        }
    }

    #[test]
    fn the_bluetooth_page_shows_the_prompt_paired_and_nearby() {
        use vinculum_control::{Addr, DeviceInfo, Event};
        let v = make_view(Which::Bluetooth);
        assert!(texts(&v).iter().any(|s| s == "Asking vinculumd for Bluetooth…"));
        with_bt(&v.bt, |p| p.lost("vinculumd is not running".into()));
        assert!(texts(&v).iter().any(|s| s == "vinculumd is not running; trying again"));
        let a = |n: u8| Addr { bytes: [0xC0, 1, 2, 3, 4, n], random: true };
        with_bt(&v.bt, |p| {
            p.connected();
            p.apply(Event::Ok);
            p.apply(Event::Status { ready: true, powered: true, address: Some(Addr { bytes: [0, 0x1B, 0xDC, 1, 2, 3], random: false }), scanning: true, pairable: true, agents: 1, connections: 1 });
            p.apply(Event::Devices { devices: vec![DeviceInfo { address: a(1), identity: None, name: "Keys".into(), authenticated: true, secure_connections: true, keyboard_allowed: true, connected: true, battery: None }] });
            p.apply(Event::Found { address: a(2), name: Some("Mouse".into()), rssi: -70, class_of_device: None });
            p.pair(a(2));
            p.apply(Event::Prompt { address: a(2), prompt: vinculum_control::Prompt::Confirm { number: Some(42) } });
        });
        let all = texts(&v);
        for want in ["Bluetooth", "Bluetooth is on", "This computer is 00:1B:DC:01:02:03", "Stop looking", "Turn off", "Does Mouse show 000 042?", "Pair only if the numbers match.", "Pair", "Cancel", "Paired devices", "Keys", "Connected", "Disconnect", "Forget", "Devices nearby", "Mouse", "Good signal", "Pairing…"] {
            assert!(all.iter().any(|s| s == want), "{want} missing from {all:?}");
        }
    }

    #[test]
    fn the_devices_page_shows_nobodys_first() {
        use atrium_devices::{Device, Owner};
        let v = make_view(Which::Devices);
        assert!(texts(&v).iter().any(|s| s == "Asking which devices this machine has…"));
        let d = |n: &str, ids: &str, owner| Device { name: n.into(), id: 1, bus: "usb".into(), parent: "uhub0".into(), ids: ids.into(), owner };
        with_devs(&v.devs, |p| p.apply(Ok(vec![
            d("uhub0", "", Owner::Kernel { driver: "uhub".into(), note: None }),
            d("ugen0.3:0", "intclass=0x06", Owner::Nobody { why: "no driver and no rule".into() }),
        ])));
        let all = texts(&v);
        for want in ["Devices", "Network", "2 devices, 1 not in use", "Not in use · 1", "Camera or phone (MTP/PTP)", "ugen0.3:0", "no driver and no rule", "FreeBSD drivers · 1", "Show the device FreeBSD drives"] {
            assert!(all.iter().any(|s| s == want), "{want} missing from {all:?}");
        }
    }

    #[test]
    fn the_devices_page_shows_secure_boot_status_and_typed_confirmation() {
        use crate::secure_boot::{with_sb, FirmwareMode, SecureBootStatus, CONFIRM_PHRASE};
        let v = make_view(Which::Devices);

        // SetupMode == 0 explains clearing PK in firmware Setup Mode and offers no Enroll button.
        with_sb(&v.secure_boot, |s| {
            s.apply_status(Ok(SecureBootStatus {
                tpm_present: true,
                tier: "M".into(),
                interface: "crb".into(),
                secure_boot_on: Some(false),
                firmware_mode: FirmwareMode::UserMode,
                atrium_enrolled: false,
                microsoft_cas_preserved: false,
                pk_archived_in_arca: false,
                detail: None,
            }));
        });
        let all = texts(&v);
        assert!(all.iter().any(|s| s == "Secure Boot"));
        assert!(all.iter().any(|s| s.contains("SetupMode == 0")));
        assert!(all.iter().any(|s| s.contains("clear the Platform Key (PK)")));
        assert!(!all.iter().any(|s| s == "Enroll Secure Boot keys…"));

        // SetupMode == 1 shows Enroll button -> typed confirmation UI -> rejects wrong phrase -> accepts exact phrase.
        with_sb(&v.secure_boot, |s| {
            s.apply_status(Ok(SecureBootStatus {
                tpm_present: true,
                tier: "M".into(),
                interface: "crb".into(),
                secure_boot_on: Some(false),
                firmware_mode: FirmwareMode::SetupMode,
                atrium_enrolled: false,
                microsoft_cas_preserved: false,
                pk_archived_in_arca: false,
                detail: None,
            }));
        });
        assert!(texts(&v).iter().any(|s| s == "Enroll Secure Boot keys…"));
        with_sb(&v.secure_boot, |s| s.begin_enrol());
        let prompt_texts = texts(&v);
        assert!(prompt_texts.iter().any(|s| s == &format!("Type \"{CONFIRM_PHRASE}\" to confirm")));
        assert!(prompt_texts.iter().any(|s| s == "Confirm enrolment"));

        with_sb(&v.secure_boot, |s| { assert!(!s.submit_confirmation("wrong")); });
        assert!(texts(&v).iter().any(|s| s.contains("Confirmation phrase did not match")));

        with_sb(&v.secure_boot, |s| { assert!(s.submit_confirmation(CONFIRM_PHRASE)); });
        assert!(texts(&v).iter().any(|s| s == "Enrolling…"));
    }

    #[test]
    fn the_devices_page_shows_graphics_driver_retry_and_keeps_single_primary_cta() {
        use crate::gpu_trial::{
            with_gpu, GpuTrialLatchInfo, GpuTrialStatus, HardwareDisplayProfile, TrialArmPhase,
            TrialLatchState, Want as GpuWant,
        };
        use crate::secure_boot::{with_sb, EnrolPhase, FirmwareMode, SecureBootStatus};

        assert!(palette_entries()
            .iter()
            .any(|e| e.label == "Graphics Driver — Safe Graphics & GPU Trial"
                && e.cmd == CuriaCmd::Page(Which::Devices)));

        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        let dirty = Arc::new(AtomicBool::new(true));
        macro_rules! m {
            ($val:expr) => {
                Mutable::with_dirty($val, dirty.clone())
            };
        }
        let v = CuriaView {
            updates: m!(Default::default()),
            updates_scroll: m!(Default::default()),
            workspaces: m!(Default::default()),
            workspace_scroll: m!(Default::default()),
            which: m!(Which::Devices),
            page: m!(NetPage::new()),
            devs: m!(DevPage::default()),
            dev_scroll: m!(Default::default()),
            secure_boot: m!(Default::default()),
            sb_confirm: m!(Default::default()),
            gpu_trial: m!(Default::default()),
            security_keys: m!(Default::default()),
            sk_name: m!(Default::default()),
            fde: m!(Default::default()),
            fde_pin: m!(TextEdit::new("").secret(true)),
            disp: m!(DispPage::default()),
            disp_scroll: m!(Default::default()),
            power: m!(Default::default()),
            power_scroll: m!(Default::default()),
            sound: m!(SoundPage::default()),
            sound_scroll: m!(Default::default()),
            game_mode: m!(GameModePage::new()),
            game_mode_scroll: m!(Default::default()),
            apps: m!(AppsPage::default()),
            apps_scroll: m!(Default::default()),
            bt: m!(BtPage::default()),
            bt_scroll: m!(Default::default()),
            bt_code: m!(Default::default()),
            persona_field: m!(Default::default()),
            persona_scroll: m!(Default::default()),
            net_fields: std::array::from_fn(|_| m!(Default::default())),
            net_scroll: m!(Default::default()),
            cred: CredentialField::wifi_passphrase(Mutable::new(Default::default())),
            size: m!((960.0, 720.0)),
            printers: m!(Default::default()),
            printers_scroll: m!(Default::default()),
            backup: m!(Default::default()),
            backup_scroll: m!(Default::default()),
            printer_fields: std::array::from_fn(|_| m!(Default::default())),
            vpn: m!(Default::default()),
            vpn_scroll: m!(Default::default()),
            vpn_fields: std::array::from_fn(|_| m!(Default::default())),
            vpn_cred: CredentialField::vpn_secret(Mutable::new(Default::default())),
            palette: CommandPaletteState::with_dirty(dirty.clone()),
        };
        let reverted_status = GpuTrialStatus {
            hardware: HardwareDisplayProfile {
                safe_driver: "atrium_bootfb".into(),
                native_driver: "atrium_gpu_amd".into(),
                gpu_pci_loc: Some("pci0:3:0:0".into()),
                trial_eligible: true,
            },
            latch: Some(GpuTrialLatchInfo {
                state: TrialLatchState::Reverted,
                driver: Some("atrium_gpu_amd".into()),
                attempts: Some(1),
                reason: Some("previous trial did not confirm".into()),
            }),
        };
        with_gpu(&v.gpu_trial, |g| g.apply_status(Ok(reverted_status)));
        let all = texts(&v);
        assert!(all.iter().any(|s| s == "Graphics Driver"));
        assert!(all.iter().any(|s| s == "Retry Accelerated Graphics…"));

        // Clicking "Retry Accelerated Graphics…" closes any open Secure Boot confirmation
        // and opens "Arm GPU trial" (primary) + "Cancel" (secondary) with <= 1 accent_fill CTA.
        with_sb(&v.secure_boot, |s| {
            s.apply_status(Ok(SecureBootStatus {
                tpm_present: true,
                tier: "M".into(),
                interface: "crb".into(),
                secure_boot_on: Some(false),
                firmware_mode: FirmwareMode::SetupMode,
                atrium_enrolled: false,
                microsoft_cas_preserved: false,
                pk_archived_in_arca: false,
                detail: None,
            }));
            s.begin_enrol();
        });
        assert!(matches!(
            v.secure_boot.get_cloned().phase,
            EnrolPhase::AwaitingTypedConfirmation { .. }
        ));

        let mut app = pergola::App::new_with_flag(v.clone(), dirty);
        app.tick();
        let retry_rect = app
            .tree()
            .iter()
            .find_map(|(_, n)| match n {
                Node::Text { rect, content, .. } if content == "Retry Accelerated Graphics…" => {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("Retry Accelerated Graphics button");
        let click_at = pergola::geom::Point::new(
            retry_rect.x() + retry_rect.w() * 0.5,
            retry_rect.y() + retry_rect.h() * 0.5,
        );
        app.handle_event(pergola::Event::PointerMove { at: click_at });
        app.handle_event(pergola::Event::PointerDown { at: click_at });
        app.handle_event(pergola::Event::PointerUp { at: click_at });

        assert_eq!(v.secure_boot.get_cloned().phase, EnrolPhase::Idle);
        assert_eq!(v.gpu_trial.get_cloned().phase, TrialArmPhase::Confirming);
        app.tick();
        let confirm_tree = app.tree();
        let confirm_texts: Vec<String> = confirm_tree
            .iter()
            .filter_map(|(_, n)| match n {
                Node::Text { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect();
        assert!(confirm_texts.iter().any(|s| s == "Arm GPU trial"));
        assert!(confirm_texts.iter().any(|s| s == "Cancel"));
        let af = Semantic::LIGHT.accent_fill();
        let ctas = confirm_tree
            .iter()
            .filter(|(_, n)| matches!(n, Node::Rect { rect, fill, .. } if *fill == af && rect.w() >= 20.0 && rect.h() >= 16.0))
            .count();
        assert_eq!(ctas, 1, "only one accent_fill CTA allowed");

        // Opening Secure Boot begin_enrol closes any open Confirming GPU trial card.
        with_sb(&v.secure_boot, |s| s.begin_enrol());
        app.tick();
        let after_sb_tree = app.tree();
        assert_eq!(v.gpu_trial.get_cloned().phase, TrialArmPhase::Idle);
        let ctas_after = after_sb_tree
            .iter()
            .filter(|(_, n)| matches!(n, Node::Rect { rect, fill, .. } if *fill == af && rect.w() >= 20.0 && rect.h() >= 16.0))
            .count();
        assert_eq!(ctas_after, 1, "only one accent_fill CTA allowed after Secure Boot opens");

        // Clicking "Arm GPU trial" emits Want::ArmTrial { driver }.
        with_gpu(&v.gpu_trial, |g| {
            g.begin_confirm();
            assert!(g.confirm_arm());
            assert_eq!(
                g.take_wants(),
                vec![GpuWant::ArmTrial {
                    driver: "atrium_gpu_amd".into()
                }]
            );
        });
    }

    #[test]
    fn the_devices_page_lists_and_manages_security_keys_with_single_cta() {
        use crate::security_keys::{with_sk, KeyPhase, KeySummary, Want as SkWant};

        assert!(palette_entries()
            .iter()
            .any(|e| e.label == "Security Keys — Lock-Screen Hardware Keys"
                && e.cmd == CuriaCmd::Page(Which::Devices)));

        let v = make_view(Which::Devices);
        with_sk(&v.security_keys, |k| {
            k.take_wants();
            k.apply_keys(Ok(vec![KeySummary {
                cred_id: vec![0xaa, 0xbb],
                name: "Blue YubiKey".into(),
                sign_count: 3,
            }]));
        });
        let all = texts(&v);
        assert!(all.iter().any(|s| s == "Security Keys"));
        assert!(all.iter().any(|s| s == "Blue YubiKey"));
        assert!(all.iter().any(|s| s == "Used 3 times"));
        assert!(all.iter().any(|s| s == "Remove"));
        assert!(all.iter().any(|s| s == "Add a security key…"));

        // Opening Adding renders "Enrol key" as the sole primary CTA in both themes and stays within ops budget.
        with_sk(&v.security_keys, |k| k.begin_add());
        assert_eq!(v.security_keys.get_cloned().phase, KeyPhase::Adding { error: None });
        for theme in [Semantic::LIGHT, Semantic::DARK] {
            let (tree, _) = pergola::view::render(&v, theme);
            let af = theme.accent_fill();
            let ctas = tree
                .iter()
                .filter(|(_, n)| matches!(n, Node::Rect { rect, fill, .. } if *fill == af && rect.w() >= 20.0 && rect.h() >= 16.0))
                .count();
            assert!(ctas <= 1, "at most 1 accent_fill CTA allowed (got {ctas})");
            assert!(tree.len() < 600, "Devices scene ops {} >= 600", tree.len());
        }

        with_sk(&v.security_keys, |k| {
            assert!(k.submit_add("Travel Key"));
            assert_eq!(
                k.take_wants(),
                vec![SkWant::Enrol {
                    name: "Travel Key".into()
                }]
            );
            k.apply_action_result(Ok("Enrolled \"Travel Key\".".into()));
        });
        assert!(texts(&v).iter().any(|s| s == "Enrolled \"Travel Key\"."));
    }

    #[test]
    fn the_game_mode_page_and_apps_controls_render_with_at_most_one_cta() {
        use crate::apps::Got as AppsGot;
        use crate::game_mode::{with_game_mode, AppGameModePolicy, Got as GmGot};
        use portcullis_ipc::{AccessBy, AccessEntry};
        use std::collections::BTreeSet;

        assert!(palette_entries().iter().any(|e| {
            e.label == "Game Mode — Fullscreen Priority, Notifications & HUD"
                && e.cmd == CuriaCmd::Page(Which::GameMode)
        }));

        let v = make_view(Which::GameMode);
        with_game_mode(&v.game_mode, |gm| {
            let mut hints = BTreeSet::new();
            hints.insert("org.example.game".into());
            gm.apply(GmGot::Hints(hints));
            gm.sync_apps(&[
                ("org.example.game".into(), "Space Game".into()),
                ("org.example.chat".into(), "Team Chat".into()),
            ]);
            gm.toggle_performance_hud();
        });

        let all = texts(&v);
        for want in [
            "Game Mode",
            "Auto-activate on fullscreen games",
            "Performance & stutter-attribution HUD",
            "Background storage I/O shaping",
            "Background network download shaping",
            "Notification breakthrough allowlist",
            "Calls",
            "Alarms",
            "Save changes",
        ] {
            assert!(all.iter().any(|s| s == want), "{want} missing from {all:?}");
        }

        for theme in [Semantic::LIGHT, Semantic::DARK] {
            let (tree, _) = pergola::view::render(&v, theme);
            let af = theme.accent_fill();
            let ctas = tree
                .iter()
                .filter(|(_, n)| matches!(n, Node::Rect { rect, fill, .. } if *fill == af && rect.w() >= 20.0 && rect.h() >= 16.0))
                .count();
            assert!(ctas <= 1, "Game Mode page must use <= 1 accent_fill CTA (got {ctas})");
            assert!(tree.len() < 600, "Game Mode scene ops {} >= 600", tree.len());
        }

        // Switch to Apps: verify Auto | Always | Never, category="game" consent, and Tier U1 companion.
        v.which.set(Which::Apps);
        with_apps(&v.apps, |a| {
            a.apply(AppsGot::List(Ok(vec![AccessEntry {
                id: "org.example.game".into(),
                name: "Space Game".into(),
                by: Some(AccessBy::You),
                asks: vec![],
                missing: vec![],
                yours: Some("2026-12-08T00:00:00Z".into()),
                restricted: vec![],
                settings: false,
                background: None,
                listen: None,
            }])));
            a.toggle_open("org.example.game");
        });
        with_game_mode(&v.game_mode, |gm| {
            gm.set_app_policy("org.example.game", "Space Game", AppGameModePolicy::Always);
        });
        let apps_texts = texts(&v);
        for want in [
            "Game Mode",
            "Auto",
            "Always",
            "Never",
            "Confirm game hint",
            "Keep responsive during Game Mode",
        ] {
            assert!(apps_texts.iter().any(|s| s == want), "{want} missing from {apps_texts:?}");
        }
        for theme in [Semantic::LIGHT, Semantic::DARK] {
            let (tree, _) = pergola::view::render(&v, theme);
            let af = theme.accent_fill();
            let ctas = tree
                .iter()
                .filter(|(_, n)| matches!(n, Node::Rect { rect, fill, .. } if *fill == af && rect.w() >= 20.0 && rect.h() >= 16.0))
                .count();
            assert!(ctas <= 1, "Apps page must use <= 1 accent_fill CTA (got {ctas})");
        }
    }

    #[test]
    fn the_devices_page_renders_disk_encryption_with_single_cta_and_budget() {
        use crate::fde::{with_fde, FdePhase, FdeStatus, Want as FdeWant};

        assert!(palette_entries()
            .iter()
            .any(|e| e.label == "Disk Encryption — Tessera FDE & Boot PIN"
                && e.cmd == CuriaCmd::Page(Which::Devices)));

        let v = make_view(Which::Devices);
        with_fde(&v.fde, |f| {
            f.take_wants();
            f.apply_status(Ok(FdeStatus {
                active: true,
                mode: "tpm-sealed".into(),
                nvols: 2,
                exported: false,
                has_stored_mk: true,
            }));
        });
        let all = texts(&v);
        assert!(all.iter().any(|s| s == "Disk Encryption"));
        assert!(all.iter().any(|s| s.contains("tpm-sealed")));
        assert!(all.iter().any(|s| s == "Set PIN…"));
        assert!(all.iter().any(|s| s == "Rotate recovery"));

        with_fde(&v.fde, |f| f.begin_set_pin());
        assert_eq!(v.fde.get_cloned().phase, FdePhase::EnteringPin { error: None });
        for theme in [Semantic::LIGHT, Semantic::DARK] {
            let (tree, _) = pergola::view::render(&v, theme);
            let af = theme.accent_fill();
            let ctas = tree
                .iter()
                .filter(|(_, n)| matches!(n, Node::Rect { rect, fill, .. } if *fill == af && rect.w() >= 20.0 && rect.h() >= 16.0))
                .count();
            assert!(ctas <= 1, "at most 1 accent_fill CTA allowed (got {ctas})");
            assert!(tree.len() < 600, "Devices scene ops {} >= 600", tree.len());
        }

        with_fde(&v.fde, |f| {
            assert!(f.submit_pin("123456"));
            assert_eq!(
                f.take_wants(),
                vec![FdeWant::SetPin {
                    pin: "123456".into()
                }]
            );
        });
    }

    #[test]
    fn power_page_renders_distinct_icons_d3_presets_and_single_cta_budget() {
        let mut seen_icons = std::collections::BTreeSet::new();
        for &w in &Which::ALL {
            assert!(seen_icons.insert(w.icon()), "duplicate sidebar icon on {:?}", w);
        }
        assert_eq!(seen_icons.len(), Which::ALL.len());

        let v = make_view(Which::Power);
        with_power(&v.power, |p| {
            p.apply(crate::power::PowerGot::Status(Ok(crate::power::PowerSnapshot {
                on_ac: false,
                battery_percent: Some(68),
                battery_charging: false,
                ..Default::default()
            })));
        });
        let all = texts(&v);
        assert!(all.iter().any(|s| s == "Power"));
        assert!(all.iter().any(|s| s == "Performance posture"));
        assert!(all.iter().any(|s| s == "Display off while locked"));
        assert!(all.iter().any(|s| s == "15 s"));
        assert!(all.iter().any(|s| s == "30 s"));

        for theme in [Semantic::LIGHT, Semantic::DARK] {
            let (tree, _) = pergola::view::render(&v, theme);
            let af = theme.accent_fill();
            let ctas = tree
                .iter()
                .filter(|(_, n)| {
                    matches!(
                        n,
                        Node::Rect { rect, fill, .. }
                            if *fill == af && rect.w() >= 20.0 && rect.h() >= 16.0
                    )
                })
                .count();
            assert!(ctas <= 1, "at most 1 accent_fill CTA allowed (got {ctas})");
            assert!(tree.len() < 600, "Power scene ops {} >= 600", tree.len());
        }
    }
}
