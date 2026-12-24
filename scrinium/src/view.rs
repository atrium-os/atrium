//! Drawing Scrinium (scrinium.md §3.3, §4.2, visual-language §17) with
//! Pergola and `atrium-chrome`: the file manager's window, and the picker
//! in an app's slot. Both are one [`Browser`]; the manager adopts the
//! Atrium Signature chrome (`HeaderBar` + `CapsuleTabs` + `InspectorShell` +
//! `StatusBar` + `CommandPalette`), while the picker stays a minimal modal
//! sheet with fewer controls and a Choose button.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use atrium_chrome::{
    palette_trigger_hit, truncate_to_width, AppMark, CapsuleTab, CommandPalette,
    CommandPaletteState, HeaderBar, InspectorSection, InspectorShell, InspectorState, InspectorTab,
    PaletteEntry, QuickAccessBar, QuickAction, StatusBar, StatusToggle, HEADER_BAR_COMPACT_H,
    HEADER_BAR_H, INSPECTOR_HEADER_H, STATUS_BAR_COMPACT_H, STATUS_BAR_H,
};
use limen::picker::Kind;
use pergola::geom::Rect;
use pergola::layout::FlexStyle;
use pergola::node::Node;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, radius, space, stroke, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{
    phosphor, Button, CredentialField, CredentialState, Glyph, ScrollState, TextField, ToolItem,
    Toolbar, VirtualList,
};
use pergola::{Color, Event, Key, KeyEventKind, Mutable, NodeId, TextStyle};

use crate::browser::{Browser, Edit, Look as QuickLook, LookBody, Mode, Mods, OpenSheet, Outcome, Place};
use crate::connect::Step;
use crate::fs;

// Layout sizes at 100% text; each grows with the system text size
// (resolution-independence.md §6.2), so rows and bars fit their labels.
fn em(pt: f32) -> f32 { pergola::theme::size::em(pt) }
pub fn side_w() -> f32 { em(208.0) }

/// The places' width in a window `w` wide: [`side_w`], but no more than
/// about a third of a narrow window, so the list keeps room for names
/// (a big text size on a small screen).
pub fn side_for(w: f32) -> f32 {
    side_w().min((w * 0.3).max(em(140.0)))
}

/// Whether a window `h` tall is short enough to switch the manager's top
/// and bottom chrome to compact height (`36 px` header / `26 px` status bar).
pub fn compact(h: f32) -> bool {
    h < HEADER_BAR_H + subbar_h() + header_h() + 4.0 * row_h() + status_h()
}
pub fn pick_side_w() -> f32 { em(176.0) }
/// The picker's places in a sheet `w` wide: [`pick_side_w`], but no more
/// than three tenths of it, so names keep their room in a sheet held
/// smaller than [`pick_min_size`] (by its monitor).
pub fn pick_side_for(w: f32) -> f32 {
    pick_side_w().min(w * 0.3)
}
/// The picker's natural minimum, in em so it grows with the text size:
/// its places, a name and a size column, its heading, path row, six rows
/// and its buttons. At text size 100 it is inside the catalogue's 640 x
/// 440, which frescod gives the sheet unless this is larger.
pub fn pick_min_size() -> pergola::geom::Size {
    pergola::geom::Size::new(pick_side_w() + em(420.0), pick_title_h() + pick_path_h() + 6.0 * row_h() + pick_foot_h())
}
/// Top `HeaderBar` height (`38 px`).
pub fn toolbar_h() -> f32 { HEADER_BAR_H }
/// Sleek breadcrumb + action-icons sub-strip height (`30 px`).
pub fn subbar_h() -> f32 { em(30.0) }
/// Alias for [`subbar_h`].
pub fn actions_h() -> f32 { subbar_h() }
pub fn strip_h() -> f32 { em(48.0) }
pub fn header_h() -> f32 { em(28.0) }
pub fn status_h() -> f32 { STATUS_BAR_H }
pub fn row_h() -> f32 { em(30.0) }
pub fn place_h() -> f32 { em(44.0) }
/// Width of the right Quick Look / Info `InspectorShell` (`268 px` clamped
/// cleanly on narrow windows).
pub fn inspector_w(content_w: f32) -> f32 {
    em(268.0).min((content_w * 0.45).max(em(220.0))).min(content_w * 0.6)
}

/// Quick look's viewer slot (an embed's place in the window).
pub const LOOK_SLOT: pergola::slot::SlotKey = 0x4c4f_4f4b;
/// Separate from the viewer, so the print sheet can cover the file window.
pub const PRINT_SLOT: pergola::slot::SlotKey = 0x5052_4e54;
/// Where a row's text starts: after its 16 px inset and its icon.
fn text_x() -> f32 { 16.0 + em(28.0) }
pub fn pick_title_h() -> f32 { em(52.0) }
pub fn pick_foot_h() -> f32 { em(60.0) }
/// The picker's path row, under its heading.
pub fn pick_path_h() -> f32 { em(40.0) }

/// Reactive chrome handles shared between [`ScriniumView`] and the window
/// event loop (`Pane::step`) for keyboard shortcuts and Command Palette
/// interception.
#[derive(Clone)]
pub struct ScriniumChrome {
    /// `0` = List view, `1` = Grid icon-tile view.
    pub view_mode: Mutable<usize>,
    /// Right Quick Look / Info `InspectorShell` state.
    pub inspector: InspectorState,
    /// `Ctrl+Shift+P` / `Ctrl+K` `CommandPalette` state.
    pub palette: CommandPaletteState,
}

/// Commands surfaced in Scrinium's `CommandPalette`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteCmd {
    OpenPlace(usize),
    GoBack,
    GoUp,
    Reload,
    Open,
    OpenWith,
    NewFolder,
    Rename,
    Delete,
    Copy,
    Cut,
    Paste,
    ToggleHidden,
    ViewList,
    ViewGrid,
    ToggleQuickLook,
    ToggleInspector,
    PrintPreview,
    ConnectServer,
    RestoreFromBackup,
    EjectCurrent,
    FormatStick(usize),
    ForgetStickKey(usize),
    RemoveStickCode(usize),
}

pub struct ScriniumView {
    pub state: Mutable<Browser>,
    /// The name being typed (new folder, rename).
    pub field: Mutable<TextEdit>,
    pub scroll: Mutable<ScrollState>,
    grid_scroll: Mutable<ScrollState>,
    crossing_scroll: Mutable<ScrollState>,
    pub size: Mutable<(f32, f32)>,
    /// The modifiers of the last press (the loop sets them from the raw
    /// event, which the click handler doesn't see).
    pub mods: Arc<Mutex<Mods>>,
    pub clock: Instant,
    /// Arca's password field on "Connect to server" (a slot: the value is
    /// typed into Arca's own surface, never this process).
    pub cred: CredentialField,
    /// What that field told the app: filled, and its handle.
    pub cred_state: Mutable<CredentialState>,
    /// Arca's recovery-code field on "Enter recovery code" (tessera-
    /// encryption.md §7.4): typed into Arca, redeemed by arcad.
    pub rcode: CredentialField,
    pub rcode_state: Mutable<CredentialState>,
    /// The actions row's "More" menu, where actions go that no longer fit.
    pub more: Mutable<pergola::widgets::MenuState>,
    /// Active manager view mode (`0` = List, `1` = Grid).
    pub view_mode: Mutable<usize>,
    /// Right Quick Look / Info Inspector state (`atrium_chrome::InspectorShell`).
    pub inspector: InspectorState,
    /// Collapsible section state for Inspector Info -> General.
    sec_general: Mutable<bool>,
    /// Collapsible section state for Inspector Info -> Location.
    sec_location: Mutable<bool>,
    /// Universal Command Palette state (`atrium_chrome::CommandPalette`).
    pub palette: CommandPaletteState,
    /// The cursor row last kept in view: a move of the cursor (the
    /// arrows, Home, End) scrolls its row whole into the list.
    shown_cursor: Arc<Mutex<Option<usize>>>,
}

impl ScriniumView {
    /// An app's ask to delete one file (photos.md §13): what Files itself
    /// found, and the person's press. Only Backup can bring it back, as
    /// Files has no trash.
    fn remove_sheet(&self, ctx: &mut Ctx, b: &Browser, ask: &crate::browser::RemoveAsk, w: f32, h: f32) {
        use pergola::widgets::Button;
        let t = ctx.theme;
        let title = TextStyle { family: font::SANS.into(), size: type_size::MD, weight: Weight::Semibold, color: t.text_primary() };
        let body = TextStyle { weight: Weight::Regular, ..title.clone() };
        let quiet = TextStyle { color: t.text_secondary(), size: type_size::SM, ..body.clone() };
        let line = |ctx: &mut Ctx, y: f32, words: String, st: &TextStyle| {
            let words = fit(&words, st.size, st.weight, w - 32.0);
            ctx.add(Node::Text { rect: Rect::new(16.0, y, w - 32.0, 24.0), content: words, style: st.clone() });
        };
        if let Some(why) = &ask.refused {
            line(ctx, 14.0, "Nothing was deleted".into(), &title);
            line(ctx, 48.0, format!("{} asked to delete a file. {why}", ask.app), &body);
            let s = self.state.clone();
            Button::secondary("Close").at(w - 100.0, h - 46.0).width(84.0).enabled(b.outcome.is_none())
                .on_click(move || with(&s, |b| b.outcome = Some(Outcome::Cancelled))).render(ctx);
            return;
        }
        line(ctx, 14.0, format!("Delete “{}”?", ask.name), &title);
        line(ctx, 48.0, format!("{} asks to delete it from {}.", ask.app, ask.folder), &body);
        line(ctx, 76.0, format!("{}, changed {}", crate::fs::size_text(ask.size), crate::fs::time_text(ask.mtime.max(0) as u64)), &quiet);
        line(ctx, 104.0, "Only Backup can bring it back.".into(), &quiet);
        if let Some(n) = &b.notice {
            line(ctx, h - 84.0, n.text.clone(), &TextStyle { color: if n.error { t.danger_fg() } else { t.text_secondary() }, ..quiet.clone() });
        }
        let waiting = b.outcome.is_none();
        let s = self.state.clone();
        Button::secondary("Cancel").at(w - 196.0, h - 46.0).width(84.0).enabled(waiting)
            .on_click(move || with(&s, |b| b.outcome = Some(Outcome::Cancelled))).render(ctx);
        let s = self.state.clone();
        Button::destructive("Delete").at(w - 100.0, h - 46.0).width(84.0).enabled(waiting)
            .on_click(move || with(&s, |b| b.outcome = Some(Outcome::Remove))).render(ctx);
    }

    pub fn new(state: Mutable<Browser>, field: Mutable<TextEdit>, scroll: Mutable<ScrollState>, size: Mutable<(f32, f32)>) -> Self {
        // Every reactive cell is a sibling of `state` so it trips the app's
        // dirty flag and repaints cleanly without stale frames.
        let cred_state = state.sibling(CredentialState::default());
        let cred = CredentialField::password(cred_state.clone());
        let rcode_state = state.sibling(CredentialState::default());
        let rcode = CredentialField::recovery_code(rcode_state.clone());
        let more = state.sibling(Default::default());
        let view_mode = state.sibling(0usize);
        let grid_scroll = state.sibling(ScrollState::default());
        let inspector = InspectorState {
            open: state.sibling(false),
            active_tab: state.sibling(0usize),
            scroll: state.sibling(ScrollState::default()),
        };
        let sec_general = state.sibling(false);
        let sec_location = state.sibling(false);
        let palette = CommandPaletteState {
            open: state.sibling(false),
            query: state.sibling(TextEdit::new("")),
            selected: state.sibling(0usize),
        };
        Self {
            crossing_scroll: state.sibling(Default::default()),
            state,
            field,
            scroll,
            grid_scroll,
            size,
            mods: Arc::new(Mutex::new(Mods::default())),
            clock: Instant::now(),
            cred,
            cred_state,
            rcode,
            rcode_state,
            more,
            view_mode,
            inspector,
            sec_general,
            sec_location,
            palette,
            shown_cursor: Arc::new(Mutex::new(None)),
        }
    }

    /// Clones the reactive chrome handles for window-level key routing.
    pub fn chrome(&self) -> ScriniumChrome {
        ScriniumChrome {
            view_mode: self.view_mode.clone(),
            inspector: self.inspector.clone(),
            palette: self.palette.clone(),
        }
    }
}

/// Builds the contextual Command Palette entries for the current [`Browser`].
pub fn palette_entries(b: &Browser) -> Vec<PaletteEntry<PaletteCmd>> {
    let mut entries = Vec::new();
    let open = b.dir().is_some() && b.unreadable.is_none();
    let writable = open && !b.place().is_some_and(|p| p.read_only);
    let n = b.selected.len();
    let one_file = n == 1 && b.entries.get(b.selected[0]).is_some_and(|e| !e.dir && !e.link);

    // Places (Home, Documents, Downloads, Desktop, sticks, shares…)
    for (i, p) in b.places.iter().enumerate() {
        entries.push(
            PaletteEntry::new(format!("Go to {}", p.label), PaletteCmd::OpenPlace(i))
                .category("Place"),
        );
    }

    // File actions
    if open && one_file {
        entries.push(PaletteEntry::new("Open", PaletteCmd::Open).category("File").shortcut("Enter"));
        entries.push(PaletteEntry::new("Open With…", PaletteCmd::OpenWith).category("File"));
    }
    if writable {
        entries.push(
            PaletteEntry::new("New Folder", PaletteCmd::NewFolder)
                .category("File")
                .shortcut("Ctrl+Shift+N"),
        );
    }
    if writable && n == 1 {
        entries.push(
            PaletteEntry::new("Rename", PaletteCmd::Rename)
                .category("File")
                .shortcut("Ctrl+E"),
        );
    }
    if writable && n > 0 {
        entries.push(
            PaletteEntry::new("Delete", PaletteCmd::Delete)
                .category("File")
                .shortcut("Del"),
        );
    }
    if open && n > 0 {
        entries.push(
            PaletteEntry::new("Copy", PaletteCmd::Copy)
                .category("File")
                .shortcut("Ctrl+C"),
        );
    }
    if writable && n > 0 {
        entries.push(
            PaletteEntry::new("Cut", PaletteCmd::Cut)
                .category("File")
                .shortcut("Ctrl+X"),
        );
    }
    if writable && b.clip.is_some() {
        entries.push(
            PaletteEntry::new("Paste", PaletteCmd::Paste)
                .category("File")
                .shortcut("Ctrl+V"),
        );
    }
    if b.look.as_ref().is_some_and(QuickLook::can_print) {
        entries.push(PaletteEntry::new("Print Preview…", PaletteCmd::PrintPreview).category("File"));
    }

    // Navigation & View
    if b.can_go_back() {
        entries.push(
            PaletteEntry::new("Go Back", PaletteCmd::GoBack)
                .category("Navigation")
                .shortcut("Alt+Left"),
        );
    }
    if !b.path.is_empty() {
        entries.push(
            PaletteEntry::new("Go Up", PaletteCmd::GoUp)
                .category("Navigation")
                .shortcut("Backspace"),
        );
    }
    entries.push(
        PaletteEntry::new("Reload", PaletteCmd::Reload)
            .category("Navigation")
            .shortcut("Ctrl+R"),
    );
    entries.push(
        PaletteEntry::new(
            if b.show_hidden { "Hide Hidden Files" } else { "Show Hidden Files" },
            PaletteCmd::ToggleHidden,
        )
        .category("View")
        .shortcut("Ctrl+H"),
    );
    entries.push(PaletteEntry::new("Switch to List View", PaletteCmd::ViewList).category("View"));
    entries.push(PaletteEntry::new("Switch to Grid View", PaletteCmd::ViewGrid).category("View"));
    entries.push(
        PaletteEntry::new("Toggle Quick Look", PaletteCmd::ToggleQuickLook)
            .category("View")
            .shortcut("Space"),
    );
    entries.push(
        PaletteEntry::new("Toggle Inspector", PaletteCmd::ToggleInspector)
            .category("View")
            .shortcut("Ctrl+Alt+I"),
    );

    if b.restore_persona().is_some() {
        entries.push(PaletteEntry::new("Restore from Backup…", PaletteCmd::RestoreFromBackup).category("File"));
    }

    // Servers & removable devices
    entries.push(
        PaletteEntry::new("Connect to Server…", PaletteCmd::ConnectServer).category("Server"),
    );
    if let Some(p) = b.place().filter(|p| p.stick) {
        let lbl = if p.network { "Disconnect Server" } else { "Eject Stick" };
        entries.push(PaletteEntry::new(lbl, PaletteCmd::EjectCurrent).category("Device"));
    }
    if let Some(i) = b.at.filter(|_| b.place().is_some_and(|p| p.stick && !p.network)) {
        if b.stick_sheet.is_none() {
            entries.push(PaletteEntry::new(b.format_words(), PaletteCmd::FormatStick(i)).category("Device"));
        }
    }
    if let Some(i) = b.at.filter(|_| b.place().is_some_and(|p| Browser::forgettable(p, &b.persona))) {
        if b.stick_sheet.is_none() {
            entries.push(PaletteEntry::new("Forget This Stick's Key…", PaletteCmd::ForgetStickKey(i)).category("Device"));
        }
    }
    if let Some(i) = b.at.filter(|_| b.place().is_some_and(|p| Browser::code_removable(p, &b.persona))) {
        if b.stick_sheet.is_none() {
            entries.push(PaletteEntry::new("Remove Recovery Code…", PaletteCmd::RemoveStickCode(i)).category("Device"));
        }
    }

    entries
}

/// Toggles the Quick Look / Info Inspector panel in sync with `Browser::look`.
pub fn toggle_inspector(state: &Mutable<Browser>, inspector: &InspectorState) {
    let is_open = inspector.is_open() || state.get_cloned().look.is_some();
    if is_open {
        inspector.set_open(false);
        with(state, |b| {
            b.look = None;
            b.want_look = None;
        });
    } else {
        inspector.set_open(true);
        with(state, |b| {
            if b.look.is_none() && (b.cursor.is_some() || !b.selected.is_empty()) {
                b.toggle_look();
            }
        });
    }
}

/// Executes a command chosen from Scrinium's `CommandPalette`.
pub fn run_palette_cmd(
    state: &Mutable<Browser>,
    field: &Mutable<TextEdit>,
    chrome: &ScriniumChrome,
    cmd: PaletteCmd,
) {
    match cmd {
        PaletteCmd::OpenPlace(i) => with(state, |b| b.open_place(i)),
        PaletteCmd::GoBack => with(state, Browser::go_back),
        PaletteCmd::GoUp => with(state, Browser::up),
        PaletteCmd::Reload => with(state, Browser::reload),
        PaletteCmd::Open => with(state, |b| b.open_selected(false)),
        PaletteCmd::OpenWith => with(state, |b| b.open_selected(true)),
        PaletteCmd::NewFolder => begin_edit(state, field, false),
        PaletteCmd::Rename => begin_edit(state, field, true),
        PaletteCmd::Delete => with(state, Browser::ask_delete),
        PaletteCmd::Copy => with(state, |b| b.copy(false)),
        PaletteCmd::Cut => with(state, |b| b.copy(true)),
        PaletteCmd::Paste => with(state, Browser::paste),
        PaletteCmd::ToggleHidden => with(state, Browser::toggle_hidden),
        PaletteCmd::ViewList => chrome.view_mode.set(0),
        PaletteCmd::ViewGrid => chrome.view_mode.set(1),
        PaletteCmd::ToggleQuickLook => {
            with(state, Browser::toggle_look);
            chrome.inspector.set_open(state.get_cloned().look.is_some());
        }
        PaletteCmd::ToggleInspector => toggle_inspector(state, &chrome.inspector),
        PaletteCmd::PrintPreview => with(state, |b| {
            if let Some(l) = b.look.as_ref().filter(|l| l.can_print()) {
                b.want_look_print = Some(l.path.clone());
            }
        }),
        PaletteCmd::ConnectServer => with(state, Browser::open_connect),
        PaletteCmd::RestoreFromBackup => with(state, Browser::open_restore),
        PaletteCmd::EjectCurrent => with(state, |b| {
            if let Some(i) = b.at {
                b.eject(i);
            }
        }),
        PaletteCmd::FormatStick(i) => with(state, |b| b.ask_format(i)),
        PaletteCmd::ForgetStickKey(i) => with(state, |b| b.ask_forget(i)),
        PaletteCmd::RemoveStickCode(i) => with(state, |b| b.ask_remove_code(i)),
    }
}

/// Returns `true` when `ev` is `Ctrl+Shift+P` / `Cmd+Shift+P` or `Ctrl+K` / `Cmd+K`.
pub fn is_palette_shortcut(ev: &Event) -> bool {
    if palette_trigger_hit(ev) {
        return true;
    }
    let Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Char,
        modifiers,
        chars,
    } = ev
    else {
        return false;
    };
    (modifiers.ctrl || modifiers.meta)
        && !modifiers.shift
        && !modifiers.alt
        && chars.eq_ignore_ascii_case("k")
}

fn is_inspector_shortcut(ev: &Event) -> bool {
    let Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Char,
        modifiers,
        chars,
    } = ev
    else {
        return false;
    };
    (modifiers.ctrl || modifiers.meta)
        && modifiers.alt
        && !modifiers.shift
        && chars.eq_ignore_ascii_case("i")
}

/// Routes keyboard events for the window loop, intercepting Command Palette
/// (`Ctrl+Shift+P` / `Ctrl+K`, plus open-palette `Up`/`Down`/`Enter`/`Esc`
/// before `TextField` swallows keys) and Inspector (`Ctrl+Alt+I` / `Space`)
/// while preserving 100% of [`take_key`] semantics (including letting `Enter`
/// pass through for workbook activation tokens).
pub fn take_key_chrome(
    state: &Mutable<Browser>,
    field: &Mutable<TextEdit>,
    chrome: &ScriniumChrome,
    ev: &Event,
) -> bool {
    let b = state.get_cloned();
    if b.picker().is_some() {
        return take_key(state, field, ev);
    }
    if chrome.palette.is_open() {
        if is_palette_shortcut(ev) {
            chrome.palette.close();
            return true;
        }
        let entries = palette_entries(&b);
        if let Some(chosen) = chrome.palette.handle_key(ev, &entries) {
            if let Some(cmd) = chosen {
                run_palette_cmd(state, field, chrome, cmd);
            }
            return true;
        }
        // Let typing characters and text editing keys go to the palette TextField.
        return false;
    }
    let no_modal = b.file_crossing.is_none()
        && b.connect.is_none()
        && b.key_changed.is_none()
        && b.open_sheet.is_none()
        && b.stick_sheet.is_none()
        && b.restore.is_none()
        && b.edit.is_none()
        && b.confirm_delete.is_none();
    if no_modal {
        if is_palette_shortcut(ev) {
            chrome.palette.open();
            return true;
        }
        if is_inspector_shortcut(ev) {
            toggle_inspector(state, &chrome.inspector);
            return true;
        }
    }
    let is_space = matches!(
        ev,
        Event::Key {
            kind,
            key: Key::Char,
            modifiers,
            chars,
        } if kind.pressed() && !modifiers.ctrl && !modifiers.alt && chars == " "
    );
    let swallowed = take_key(state, field, ev);
    if is_space && no_modal {
        chrome.inspector.set_open(state.get_cloned().look.is_some());
    }
    swallowed
}

/// A stick's second line in the sidebar: Locked, an older copy, whose
/// (another persona's chip; this window's own sealed sticks say
/// "Encrypted"), its free space.
pub fn place_sub(p: &crate::browser::Place, persona: &str) -> String {
    use crate::browser::persona_name;
    let sealed = !p.seal.persona.is_empty();
    let theirs = (sealed && p.seal.persona != persona).then(|| persona_name(&p.seal.persona));
    if p.seal.locked {
        return match (p.seal.older, theirs) {
            (true, _) => "Older copy · Locked".into(),
            (false, Some(w)) => format!("{w} · Locked"),
            (false, None) => "Locked".into(),
        };
    }
    if p.seal.older {
        return "Older copy".into();
    }
    let free = if p.size > 0 { format!("{} free", fs::size_text(p.free)) } else { "USB stick".into() };
    let free = match theirs {
        Some(w) => format!("{w} · {free}"),
        None if sealed => format!("Encrypted · {free}"),
        None => free,
    };
    if p.read_only { format!("{free} · read-only") } else { free }
}

/// Change the browser from a handler.
pub fn with(state: &Mutable<Browser>, f: impl FnOnce(&mut Browser)) {
    let mut b = state.get_cloned();
    f(&mut b);
    state.set(b);
}

/// Start an edit and fill the name field for it.
pub fn begin_edit(state: &Mutable<Browser>, field: &Mutable<TextEdit>, rename: bool) {
    with(state, |b| if rename { b.start_rename() } else { b.start_new_folder() });
    let text = match state.get_cloned().edit {
        Some(Edit::NewFolder) => "New folder".to_string(),
        Some(Edit::Rename(n)) => n,
        None => return,
    };
    let mut e = TextEdit::new(&text);
    e.select_all();
    field.set(e);
}

/// The keyboard map (scrinium.md §3.4). Returns whether the key was taken.
/// While a name is being typed, only Escape is the browser's.
pub fn on_key(state: &Mutable<Browser>, field: &Mutable<TextEdit>, ev: &Event) -> bool {
    let Event::Key { kind, key, modifiers: m, chars } = ev else { return false };
    if !kind.pressed() {
        return false;
    }
    let b = state.get_cloned();
    let picker = b.picker().is_some();
    if b.file_crossing.is_some() {
        if *key == Key::Escape { with(state, |b| b.file_crossing = None); }
        return true;
    }
    if b.connect.is_some() {
        if *key == Key::Escape {
            with(state, Browser::close_connect);
            return true;
        }
        return false;
    }
    if b.restore.is_some() {
        if *key == Key::Escape {
            with(state, |b| match &mut b.restore {
                Some(r) if r.busy => r.cancel(),
                _ => b.close_restore(),
            });
        }
        return true;
    }
    if b.key_changed.is_some() {
        if *key == Key::Escape {
            with(state, Browser::close_key_changed);
        }
        return true;
    }
    if b.open_sheet.is_some() {
        if *key == Key::Escape {
            with(state, Browser::close_open_sheet);
        }
        return true;
    }
    if b.edit.is_some() || b.confirm_delete.is_some() {
        if *key == Key::Escape {
            with(state, |b| {
                b.edit = None;
                b.confirm_delete = None;
            });
            return true;
        }
        if b.confirm_delete.is_some() && *key == Key::Enter && *kind == KeyEventKind::Down {
            with(state, Browser::delete_confirmed);
            return true;
        }
        return false;
    }
    let c = chars.to_ascii_lowercase();
    match (key, m.ctrl, m.alt) {
        (Key::Up, false, false) => with(state, |b| b.step(-1, m.shift)),
        (Key::Down, false, false) => with(state, |b| b.step(1, m.shift)),
        (Key::Up, false, true) | (Key::Backspace, false, false) => with(state, Browser::up),
        (Key::Left, false, true) => with(state, Browser::go_back),
        (Key::Home, false, false) => with(state, |b| b.step(isize::MIN / 2, m.shift)),
        (Key::End, false, false) => with(state, |b| b.step(isize::MAX / 2, m.shift)),
        (Key::Enter, false, false) if *kind == KeyEventKind::Down => with(state, |b| match b.cursor.or(b.selected.first().copied()) {
            Some(i) if b.selected.len() <= 1 => b.activate(i),
            _ if b.picker().is_some() => b.choose(),
            _ => {}
        }),
        (Key::Escape, _, _) if picker => with(state, Browser::cancel),
        (Key::Escape, _, _) => with(state, |b| {
            b.selected.clear();
            b.notice = None;
        }),
        (Key::Delete, false, false) if !picker => with(state, Browser::ask_delete),
        (Key::Char, false, false) if chars == " " && !picker => with(state, Browser::toggle_look),
        (Key::Char, true, false) => match (c.as_str(), m.shift) {
            ("a", false) => with(state, Browser::select_all),
            ("c", false) if !picker => with(state, |b| b.copy(false)),
            ("x", false) if !picker => with(state, |b| b.copy(true)),
            ("v", false) if !picker => with(state, Browser::paste),
            ("n", true) if !picker => begin_edit(state, field, false),
            ("e", false) if !picker => begin_edit(state, field, true),
            ("h", false) => with(state, Browser::toggle_hidden),
            ("r", false) => with(state, Browser::reload),
            _ => return false,
        },
        _ => return false,
    }
    true
}

/// `on_key`, and whether the window's app must not see the key too: a
/// navigation key the browser took (an arrow moved the cursor, Space
/// opened quick look) would otherwise also scroll the list, which then
/// ends a line past the row the cursor's reveal showed. Other keys reach
/// the app as before (Tab and Enter for a sheet's buttons).
pub fn take_key(state: &Mutable<Browser>, field: &Mutable<TextEdit>, ev: &Event) -> bool {
    let nav = matches!(ev, Event::Key { key, chars, .. }
        if matches!(key, Key::Up | Key::Down | Key::Left | Key::Right | Key::PageUp | Key::PageDown | Key::Home | Key::End)
            || (*key == Key::Char && chars == " "));
    on_key(state, field, ev) && nav
}

// -- drawing helpers ---------------------------------------------------------

fn sans(size: f32, weight: Weight, color: Color) -> TextStyle {
    TextStyle { family: font::SANS.into(), size, weight, color }
}

/// One line of text whose middle is at `cy`.
fn text(ctx: &mut Ctx, x: f32, cy: f32, s: &str, size: f32, weight: Weight, color: Color) -> NodeId {
    let h = em(size) * 1.5;
    ctx.add(Node::Text { rect: Rect::new(x, cy - h / 2.0, 0.0, h), content: s.into(), style: sans(size, weight, color) })
}

fn width(s: &str, size: f32, weight: Weight) -> f32 {
    Node::measure_text(s, &sans(size, weight, Color::TRANSPARENT)).w
}

/// The delete strip's question in `room` pt: the name gives up its length
/// first, then the second sentence goes. The limits are em, so at a large
/// text size the name keeps a readable stub (not two letters) before the
/// sentence is dropped.
pub fn delete_question(names: &[String], room: f32) -> String {
    if names.len() == 1 {
        let (with_tail, bare) = ("Delete “”? It can't be brought back.", "Delete “”?");
        let name_room = |shell: &str| (room - width(shell, type_size::SM, Weight::Medium)).min(em(220.0));
        if name_room(with_tail) >= em(60.0) {
            format!("Delete “{}”? It can't be brought back.", fit(&names[0], type_size::SM, Weight::Medium, name_room(with_tail)))
        } else {
            format!("Delete “{}”?", fit(&names[0], type_size::SM, Weight::Medium, name_room(bare).max(em(24.0))))
        }
    } else {
        let q = format!("Delete {} items? They can't be brought back.", names.len());
        if width(&q, type_size::SM, Weight::Medium) <= room { q } else { format!("Delete {} items?", names.len()) }
    }
}

/// `s`, cut with an ellipsis to fit `max` px.
/// `s` cut with an ellipsis to fit `max` pt in a monospace style.
fn fit_mono(s: &str, style: &TextStyle, max: f32) -> String {
    if Node::measure_text(s, style).w <= max {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let t: String = chars[..mid].iter().collect::<String>() + "…";
        if Node::measure_text(&t, style).w <= max { lo = mid } else { hi = mid - 1 }
    }
    chars[..lo].iter().collect::<String>() + "…"
}

fn fit(s: &str, size: f32, weight: Weight, max: f32) -> String {
    if max <= 0.0 {
        return String::new();
    }
    if width(s, size, weight) <= max {
        return s.into();
    }
    let chars: Vec<char> = s.chars().collect();
    let (mut lo, mut hi) = (0, chars.len());
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let t: String = chars[..mid].iter().collect::<String>() + "…";
        if width(&t, size, weight) <= max { lo = mid } else { hi = mid - 1 }
    }
    chars[..lo].iter().collect::<String>().trim_end().to_string() + "…"
}

fn rect(ctx: &mut Ctx, x: f32, y: f32, w: f32, h: f32, fill: Color, radius: f32) -> NodeId {
    ctx.add(Node::Rect { rect: Rect::new(x, y, w, h), fill, radius })
}

fn icon(ctx: &mut Ctx, x: f32, y: f32, g: char, size: f32, color: Color) -> NodeId {
    Glyph::new(g).size(size).color(color).at(x, y).emit(ctx)
}

/// A pressable area, pushed as the parent of what is drawn in it (so a
/// press on its text or icon reaches it), `hover` while hovered. The
/// caller pops it.
fn area(ctx: &mut Ctx, r: Rect, radius: f32, fill: Color, hover: Color, on: impl Fn() + 'static) -> NodeId {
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

/// A 28 pt ghost icon button (its glyph grows with the text size, so the
/// button does too).
fn icon_button(ctx: &mut Ctx, x: f32, y: f32, g: char, enabled: bool, tip: &str, on: impl Fn() + 'static) {
    let t = ctx.theme;
    let r = Rect::new(x, y, em(28.0), em(28.0));
    let id = if enabled { area(ctx, r, 6.0, Color::TRANSPARENT, t.state_hover(), on) } else { ctx.push(Node::Rect { rect: r, fill: Color::TRANSPARENT, radius: 6.0 }) };
    icon(ctx, x + em(4.0), y + em(4.0), g, 20.0, if enabled { t.text_secondary() } else { t.text_disabled() });
    ctx.pop();
    ctx.tooltip(id, tip.to_string());
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Look {
    Ghost,
    Secondary,
    Primary,
    Danger,
}

/// A text button 32 pt high (at 100% text) at (`x`, `y`); returns its width.
/// A [`button`]'s width.
fn button_w(label: &str) -> f32 {
    width(label, type_size::SM, Weight::Medium) + em(28.0)
}

fn button(ctx: &mut Ctx, x: f32, y: f32, label: &str, look: Look, enabled: bool, on: impl Fn() + 'static) -> f32 {
    let t = ctx.theme;
    let (w, h) = (button_w(label), em(32.0));
    let r = Rect::new(x, y, w, h);
    let (fill, hover, fg) = match look {
        Look::Ghost => (Color::TRANSPARENT, t.state_hover(), t.text_primary()),
        Look::Secondary => (t.bg_surface(), t.state_hover(), t.text_primary()),
        Look::Primary => (t.accent_fill(), t.accent_fill_hover(), t.text_on_accent()),
        Look::Danger => (t.danger_fg(), t.danger_fg(), t.text_on_accent()),
    };
    if look == Look::Secondary {
        rect(ctx, x, y, w, h, t.border_strong(), 6.0);
    }
    let inner = if look == Look::Secondary { Rect::new(x + 1.0, y + 1.0, w - 2.0, h - 2.0) } else { r };
    if enabled {
        area(ctx, inner, 6.0, fill, hover, on);
    } else {
        ctx.push(Node::Rect { rect: inner, fill: if look == Look::Primary || look == Look::Danger { t.state_hover() } else { fill }, radius: 6.0 });
    }
    text(ctx, x + em(14.0), y + h / 2.0, label, type_size::SM, Weight::Medium, if enabled { fg } else { t.text_disabled() });
    ctx.pop();
    w
}

fn place_icon(p: &Place) -> char {
    if p.seal.locked {
        return phosphor::LOCK_SIMPLE;
    }
    if p.network {
        return phosphor::GLOBE;
    }
    if p.stick {
        return phosphor::USB;
    }
    match p.label.as_str() {
        "Home" => phosphor::HOUSE,
        "Desktop" => phosphor::DESKTOP,
        "Documents" => phosphor::FILE_TEXT,
        "Downloads" => phosphor::DOWNLOAD_SIMPLE,
        "Pictures" => phosphor::IMAGE,
        "Music" => phosphor::MUSIC_NOTE_SIMPLE,
        "Videos" => phosphor::FILM_STRIP,
        "Workspaces" => phosphor::STACK_SIMPLE,
        _ if p.size > 0 => phosphor::HARD_DRIVE,
        _ => phosphor::FOLDER,
    }
}

fn file_icon(name: &str, dir: bool, link: bool) -> char {
    if link {
        return phosphor::LINK;
    }
    if dir {
        return phosphor::FOLDER;
    }
    use atrium_types::Family as F;
    match atrium_types::by_name(name) {
        Some(t) if t.mime == "application/pdf" => phosphor::FILE_PDF,
        Some(t) => match t.family {
            F::Image => phosphor::IMAGE,
            F::Audio => phosphor::MUSIC_NOTE_SIMPLE,
            F::Video => phosphor::FILM_STRIP,
            F::Archive | F::Bundle => phosphor::PACKAGE,
            F::Program => phosphor::TERMINAL_WINDOW,
            F::Link => phosphor::LINK,
            F::WebPage => phosphor::GLOBE,
            F::Spreadsheet => phosphor::TABLE,
            F::Presentation => phosphor::PRESENTATION,
            F::Text | F::Document => phosphor::FILE_TEXT,
        },
        None => phosphor::FILE,
    }
}

/// Renders a crisp semantic checkbox using `accent_bg`/`accent_mark` + Phosphor `CHECK`.
fn draw_checkbox(ctx: &mut Ctx, x: f32, y: f32, sz: f32, on: bool) {
    let t = ctx.theme;
    rect(ctx, x, y, sz, sz, if on { t.accent_mark() } else { t.border_control() }, 4.0);
    rect(
        ctx,
        x + 1.0,
        y + 1.0,
        (sz - 2.0).max(1.0),
        (sz - 2.0).max(1.0),
        if on { t.accent_bg() } else { t.bg_elevated() },
        3.0,
    );
    if on {
        let ic_st = TextStyle {
            family: font::ICONS.into(),
            size: 14.0,
            weight: Weight::Regular,
            color: t.accent_fg(),
        };
        let s = phosphor::CHECK.to_string();
        let m = Node::measure_text(&s, &ic_st);
        ctx.add(Node::Text {
            rect: Rect::new(x + (sz - m.w) / 2.0, y + (sz - m.h) / 2.0, m.w, m.h),
            content: s,
            style: ic_st,
        });
    }
}

impl View for ScriniumView {
    fn render(&self, ctx: &mut Ctx) {
        let b = self.state.get_cloned();
        let (w, h) = self.size.get();
        let t = ctx.theme;
        rect(ctx, 0.0, 0.0, w, h, t.bg_canvas(), 0.0);
        if let Some(rows) = &b.recent_workbooks {
            use pergola::widgets::Button;
            let title = TextStyle { family: font::SANS.into(), size: type_size::MD, weight: Weight::Semibold, color: t.text_primary() };
            let body = TextStyle { weight: Weight::Regular, ..title.clone() };
            ctx.add(Node::Text { rect: Rect::new(16.0, 14.0, w - 32.0, 24.0),
                content: "Recent Workbooks".into(), style: title });
            for (index, (id, name)) in rows.iter().enumerate() {
                let id = *id;
                let state = self.state.clone();
                Button::secondary(name.clone()).at(16.0, 48.0 + 35.0 * index as f32)
                    .width(w - 32.0).on_click(move || {
                        with(&state, |b| b.outcome = Some(Outcome::RecentWorkbook {
                            id, activation: pergola::clipboard::current_activation().unwrap_or_default(),
                        }));
                    }).render(ctx);
            }
            let message = b.notice.as_ref().map(|notice| notice.text.as_str())
                .or_else(|| rows.is_empty().then_some("No recent workbooks."));
            if let Some(message) = message {
                ctx.add(Node::Text { rect: Rect::new(16.0, h - 80.0, w - 32.0, 24.0),
                    content: message.into(), style: body });
            }
            let state = self.state.clone();
            Button::secondary("Close").at(w - 92.0, h - 46.0).width(76.0)
                .on_click(move || with(&state, |b| b.outcome = Some(Outcome::Cancelled))).render(ctx);
            return;
        }
        if let Some(ask) = &b.remove_ask {
            self.remove_sheet(ctx, &b, ask, w, h);
            return;
        }
        if let Some((name, versions)) = &b.versions {
            use pergola::widgets::Button;
            let title = TextStyle { family: font::SANS.into(), size: type_size::MD, weight: Weight::Semibold, color: t.text_primary() };
            let body = TextStyle { weight: Weight::Regular, ..title.clone() };
            ctx.add(Node::Text { rect: Rect::new(16.0, 14.0, w - 32.0, 24.0),
                content: "Workbook Versions".into(), style: title });
            ctx.add(Node::Text { rect: Rect::new(16.0, 44.0, w - 32.0, 22.0),
                content: name.clone(), style: body.clone() });
            for (index, &generation) in versions.iter().enumerate() {
                let state = self.state.clone();
                Button::secondary(format!("Open generation {generation} read-only"))
                    .at(16.0, 76.0 + 36.0 * index as f32).on_click(move || {
                        with(&state, |b| b.outcome = Some(Outcome::WorkbookVersion {
                            generation, activation: pergola::clipboard::current_activation().unwrap_or_default(),
                        }));
                    }).render(ctx);
            }
            let reason = b.notice.as_ref().map(|notice| notice.text.as_str())
                .or_else(|| versions.is_empty().then_some("No retained prior saves are available."));
            if let Some(reason) = reason {
                ctx.add(Node::Text { rect: Rect::new(16.0, h - 80.0, w - 32.0, 24.0),
                    content: reason.into(), style: body });
            }
            let state = self.state.clone();
            Button::secondary("Close").at(w - 92.0, h - 46.0).width(76.0)
                .on_click(move || with(&state, |b| b.outcome = Some(Outcome::Cancelled))).render(ctx);
            return;
        }
        match &b.mode {
            Mode::Manager => {
                // Laid out by hand, so the minimum is stated: the places,
                // a name and a size column, a few rows (em: it grows with
                // the text size).
                ctx.min_size(pergola::geom::Size::new(
                    em(140.0) + em(360.0),
                    HEADER_BAR_COMPACT_H + subbar_h() + header_h() + 3.0 * row_h() + STATUS_BAR_COMPACT_H,
                ));
                if let Some(ask) = &b.file_crossing {
                    ctx.min_size(pergola::geom::Size::new(em(500.0), em(300.0)));
                    self.crossing_sheet(ctx, ask, w, h);
                    return;
                }
                self.manager(ctx, &b, w, h);
                if b.connect.is_some() {
                    self.connect_sheet(ctx, &b, w, h);
                }
                if b.key_changed.is_some() {
                    self.key_changed_sheet(ctx, &b, w, h);
                }
                if b.open_sheet.is_some() {
                    self.open_sheet(ctx, &b, w, h);
                }
                if b.stick_sheet.is_some() {
                    self.stick_sheet(ctx, &b, w, h);
                }
                if b.restore.is_some() {
                    self.restore_sheet(ctx, &b, w, h);
                }
                let entries = palette_entries(&b);
                let st_pal = self.state.clone();
                let fld_pal = self.field.clone();
                let chr_pal = self.chrome();
                CommandPalette::new(self.palette.clone(), &entries, w, h, move |cmd| {
                    run_palette_cmd(&st_pal, &fld_pal, &chr_pal, cmd);
                })
                .placeholder("Jump to place or run file action… (Enter to run, Esc to close)")
                .render(ctx);
            }
            Mode::Picker { .. } => {
                // The sheet grows to this when the text outgrows the
                // catalogue's size (resolution-independence.md §7.1).
                ctx.min_size(pick_min_size());
                self.picker(ctx, &b, w, h)
            }
        }
    }
}

impl ScriniumView {
    fn press_handler(&self, i: usize) -> impl Fn() + 'static {
        let (s, mods, clock) = (self.state.clone(), self.mods.clone(), self.clock);
        move || {
            let m = *mods.lock().unwrap();
            let now = clock.elapsed().as_secs_f64() * 1e3;
            with(&s, |b| b.press(i, m, now));
        }
    }

    /// The places down the side, from `top`, `sw` wide.
    fn sidebar(&self, ctx: &mut Ctx, b: &Browser, top: f32, sw: f32, h: f32) {
        let t = ctx.theme;
        rect(ctx, 0.0, top, sw, h - top, t.bg_surface(), 0.0);
        rect(ctx, sw - 1.0, top, 1.0, h - top, t.border_default(), 0.0);
        text(ctx, 16.0, top + em(22.0), "Places", type_size::XS, Weight::Semibold, t.text_tertiary());
        let manager = b.picker().is_none();
        if manager {
            self.servers(ctx, b, top, sw, h);
        }
        if b.places.is_empty() {
            text(ctx, 16.0, top + em(54.0), "Plug in a USB stick", type_size::SM, Weight::Regular, t.text_tertiary());
            return;
        }
        for (i, p) in b.places.iter().enumerate() {
            let y = top + em(38.0) + i as f32 * (place_h() + 2.0);
            let on = b.at == Some(i);
            let s = self.state.clone();
            ctx.key(1000 + i as u64);
            area(ctx, Rect::new(8.0, y, sw - 16.0, place_h()), 6.0, if on { t.selection_idle() } else { Color::TRANSPARENT }, t.state_hover(), move || with(&s, |b| b.open_place(i)));
            if on {
                rect(ctx, 10.0, y + 8.0, 2.0, (place_h() - 16.0).max(8.0), t.accent_mark(), 1.0);
            }
            let g = place_icon(p);
            icon(ctx, 16.0, y + em(7.0), g, 20.0, if on { t.accent_fg() } else { t.text_secondary() });
            let room = sw - 16.0 - text_x() - if p.stick && manager { em(30.0) } else { 0.0 };
            text(ctx, text_x(), y + em(15.0), &fit(&p.label, type_size::SM, Weight::Medium, room), type_size::SM, Weight::Medium, t.text_primary());
            let sub = if p.network {
                let free = if p.offline {
                    "Reconnecting…".into()
                } else if p.size > 0 {
                    format!("Server · {} free", fs::size_text(p.free))
                } else {
                    "Server".into()
                };
                if p.read_only { format!("{free} · read-only") } else { free }
            } else if p.stick {
                place_sub(p, &b.persona)
            } else if let Some(who) = p.persona_folder() {
                // Both personas' folders are labelled (personas.md §4.1).
                crate::browser::persona_name(who)
            } else if p.id.starts_with("home:") && b.places.iter().any(|o| o.persona_folder().is_some()) {
                "Personal".into()
            } else {
                p.root.to_string_lossy().into_owned()
            };
            text(ctx, text_x(), y + em(31.0), &fit(&sub, type_size::XS, Weight::Regular, room), type_size::XS, Weight::Regular, t.text_tertiary());
            ctx.pop();
            if p.stick && manager {
                let s = self.state.clone();
                icon_button(ctx, sw - 16.0 - em(28.0), y + em(8.0), phosphor::EJECT, true, if p.network { "Disconnect" } else { "Eject" }, move || with(&s, |b| b.eject(i)));
            }
        }
    }

    /// The foot of the sidebar: saved servers not connected now, and
    /// "Connect to server".
    fn servers(&self, ctx: &mut Ctx, b: &Browser, top: f32, sw: f32, h: f32) {
        let t = ctx.theme;
        let connected: Vec<&str> = b.places.iter().filter(|p| p.network).map(|p| p.label.as_str()).collect();
        let saved: Vec<(usize, String)> = b
            .saved
            .iter()
            .enumerate()
            .map(|(i, s)| (i, format!("{}@{}:{}", s.addr.user, s.addr.host, s.addr.path)))
            .filter(|(_, l)| !connected.contains(&l.as_str()))
            .collect();
        let foot = h - em(48.0);
        let mut y = foot - saved.len() as f32 * em(32.0);
        if !saved.is_empty() && y > top + 38.0 + b.places.len() as f32 * (place_h() + 2.0) + 24.0 {
            text(ctx, 16.0, y - 12.0, "Servers", type_size::XS, Weight::Semibold, t.text_tertiary());
            for (i, label) in saved {
                let s = self.state.clone();
                ctx.key(3000 + i as u64);
                area(ctx, Rect::new(8.0, y, sw - 16.0, em(30.0)), 6.0, Color::TRANSPARENT, t.state_hover(), move || with(&s, |b| b.reconnect(i)));
                icon(ctx, 16.0, y + em(7.0), phosphor::GLOBE, 16.0, t.text_tertiary());
                let tx = 24.0 + em(16.0);
                text(ctx, tx, y + em(15.0), &fit(&label, type_size::SM, Weight::Regular, sw - tx - 16.0), type_size::SM, Weight::Regular, t.text_secondary());
                ctx.pop();
                y += em(32.0);
            }
        }
        let s = self.state.clone();
        ctx.key(2999);
        area(ctx, Rect::new(8.0, foot + 8.0, sw - 16.0, em(32.0)), 6.0, Color::TRANSPARENT, t.state_hover(), move || with(&s, Browser::open_connect));
        icon(ctx, 16.0, foot + 8.0 + em(6.0), phosphor::PLUS, 20.0, t.text_secondary());
        text(ctx, 24.0 + em(20.0), foot + 8.0 + em(16.0), "Connect to server", type_size::SM, Weight::Medium, t.text_primary());
        ctx.pop();
    }

    fn crossing_sheet(&self, ctx: &mut Ctx, ask: &crate::browser::FileCrossing, w: f32, h: f32) {
        let t = ctx.theme;
        let pad = em(22.0);
        let title = format!("{} between personas", ask.verb());
        text(ctx, pad, pad, &title, type_size::LG, Weight::Semibold, t.text_primary());
        let mut x = pad;
        for (i, owner) in [&ask.from, &ask.to].into_iter().enumerate() {
            if i == 1 {
                text(ctx, x, em(60.0), "→", type_size::SM, Weight::Medium, t.text_secondary());
                x += em(26.0);
            }
            let name = crate::browser::persona_name(owner);
            let wide = width(&name, type_size::SM, Weight::Medium) + em(20.0);
            rect(ctx, x, em(47.0), wide, em(26.0), t.bg_surface(), em(6.0));
            if let Some([r,g,b]) = ask.colours[i] {
                rect(ctx, x, em(47.0), em(4.0), em(26.0), Color::rgba(f32::from(r)/255.0, f32::from(g)/255.0, f32::from(b)/255.0, 1.0), em(2.0));
            }
            text(ctx, x + em(10.0), em(60.0), &name, type_size::SM, Weight::Medium, t.text_primary());
            x += wide + em(8.0);
        }
        let style = sans(type_size::SM, Weight::Regular, t.text_primary());
        let view_w = (w - 2.0 * pad).max(em(80.0));
        let mut top = em(88.0);
        if let Some(why) = &ask.refusal {
            for line in pergola::text::lines(why, &style, view_w) {
                text(ctx, pad, top, &line, type_size::SM, Weight::Medium, t.danger_fg());
                top += em(22.0);
            }
        }
        let lines: Vec<_> = ask.names().iter().flat_map(|name| pergola::text::lines(&format!("{name:?}"), &style, view_w - em(20.0))).collect();
        let rh = em(22.0);
        VirtualList::new(self.crossing_scroll.clone(), Rect::new(pad, top, view_w, (h - top - em(65.0)).max(rh)), lines.len(), rh, move |i, ctx| {
            text(ctx, 0.0, rh / 2.0, &lines[i], type_size::SM, Weight::Regular, ctx.theme.text_primary());
        }).key(4711).emit(ctx);
        let s = self.state.clone();
        let y = h - em(50.0);
        button(ctx, pad, y, if ask.refusal.is_some() { "Close" } else { "Cancel" }, Look::Ghost, true, move || with(&s, |b| b.file_crossing = None));
        if ask.refusal.is_none() {
            let s = self.state.clone();
            button(ctx, w - pad - button_w(ask.verb()), y, ask.verb(), Look::Primary, true, move || with(&s, Browser::confirm_file_crossing));
        }
    }

    /// A saved server shows another key: stop. There is no "connect anyway";
    /// the way on is to forget it and connect afresh, accepting the new key.
    fn key_changed_sheet(&self, ctx: &mut Ctx, b: &Browser, w: f32, h: f32) {
        let t = ctx.theme;
        let Some(k) = &b.key_changed else { return };
        ctx.key(4100);
        area(ctx, Rect::new(0.0, 0.0, w, h), 0.0, t.scrim(), t.scrim(), || {});
        ctx.pop();
        let (cw, ch) = (520.0_f32, 300.0_f32);
        let (x, y) = (((w - cw) / 2.0).max(8.0), ((h - ch) / 2.0).max(8.0));
        rect(ctx, x - 1.0, y - 1.0, cw + 2.0, ch + 2.0, t.danger_fg(), 11.0);
        rect(ctx, x, y, cw, ch, t.bg_surface(), 10.0);
        let pad = 24.0;
        let (lx, inner) = (x + pad, cw - 2.0 * pad);
        let line = |ctx: &mut Ctx, row: f32, s: &str, c: Color| text(ctx, lx, y + row, &fit(s, type_size::SM, Weight::Regular, inner), type_size::SM, Weight::Regular, c);
        icon(ctx, lx, y + 20.0, phosphor::WARNING, 20.0, t.danger_fg());
        text(ctx, lx + 28.0, y + 32.0, &fit(&format!("{} isn't the server you saved", k.saved.addr.host), type_size::LG, Weight::Semibold, inner - 28.0), type_size::LG, Weight::Semibold, t.text_primary());
        // A WebDAV share saved as trusted has no key of its own: its name
        // must still be vouched for by the trust store.
        let by_name = k.saved.addr.proto == crate::connect::Proto::Webdav && k.saved.key == [0; 32];
        if by_name {
            line(ctx, 66.0, "Its certificate is no longer one Atrium trusts, so Scrinium won't connect", t.text_secondary());
        } else if k.saved.addr.proto == crate::connect::Proto::Smb {
            line(ctx, 66.0, "A different machine answers at its address, so Scrinium won't connect", t.text_secondary());
        } else {
            line(ctx, 66.0, "It shows a different key from the one you accepted, so Scrinium won't connect", t.text_secondary());
        }
        line(ctx, 86.0, "and Arca won't give it your password. Someone may be pretending to be it.", t.text_secondary());
        line(ctx, 114.0, "You accepted", t.text_tertiary());
        rect(ctx, lx, y + 122.0, inner, 30.0, t.bg_canvas(), 6.0);
        let accepted = if by_name { "A certificate the trust store vouches for".to_string() } else { crate::connect::fingerprint(&k.saved.key) };
        text(ctx, lx + 10.0, y + 137.0, &fit(&accepted, type_size::SM, Weight::Medium, inner - 20.0), type_size::SM, Weight::Medium, t.text_primary());
        line(ctx, 170.0, "It shows now", t.text_tertiary());
        rect(ctx, lx, y + 178.0, inner, 30.0, t.bg_canvas(), 6.0);
        text(ctx, lx + 10.0, y + 193.0, &fit(&k.now, type_size::SM, Weight::Medium, inner - 20.0), type_size::SM, Weight::Medium, t.danger_fg());
        line(ctx, 226.0, "If its owner says the key really changed, forget it and connect to it again.", t.text_tertiary());
        let by = y + ch - em(32.0) - pad;
        let close = width("Close", type_size::SM, Weight::Medium) + 28.0;
        let s = self.state.clone();
        button(ctx, x + cw - pad - close, by, "Close", Look::Primary, true, move || with(&s, Browser::close_key_changed));
        let label = "Forget this server";
        let fw = width(label, type_size::SM, Weight::Medium) + 28.0;
        let s = self.state.clone();
        button(ctx, x + cw - pad - close - 8.0 - fw, by, label, Look::Ghost, true, move || with(&s, Browser::forget_changed));
    }

    /// In place of the file list: a Locked stick (§7.2 step 4) and what
    /// can be done with it, or another persona's stick.
    #[allow(clippy::too_many_arguments)]
    fn sealed_pane(&self, ctx: &mut Ctx, b: &Browser, i: usize, p: &crate::browser::Place, x0: f32, w: f32, y0: f32, y1: f32) {
        use crate::browser::persona_name;
        let t = ctx.theme;
        let cx = x0 + (w - x0) / 2.0;
        let room = (w - x0 - 48.0).max(0.0);
        let mut y = y0 + ((y1 - y0) * 0.3).min(em(140.0));
        rect(ctx, cx - 22.0, y - 6.0, 44.0, 44.0, t.bg_surface(), radius::MD);
        icon(ctx, cx - 10.0, y + 6.0, phosphor::LOCK_SIMPLE, 20.0, t.text_tertiary());
        // Under a stick sheet the sheet says it: a heading centred on the
        // pane (right of the window's centre) would show past its edge.
        if b.stick_sheet.is_some() {
            return;
        }
        y += em(56.0);
        let centred = |ctx: &mut Ctx, y: f32, s: &str, size: f32, weight: Weight, c: Color| {
            let s = fit(s, size, weight, room);
            let tw = width(&s, size, weight);
            text(ctx, cx - tw / 2.0, y, &s, size, weight, c);
        };
        if !p.seal.locked {
            let who = persona_name(&p.seal.persona);
            centred(ctx, y, &format!("This is a {who} stick"), type_size::LG, Weight::Semibold, t.text_primary());
            centred(ctx, y + em(28.0), &format!("Open it from a {who} window. Only {who} apps get its files."), type_size::SM, Weight::Regular, t.text_secondary());
            return;
        }
        let (title, line) = if p.seal.older {
            ("This stick is older than the last time it was used here", "Someone may have put back an earlier copy of it. You can open it read-only to look.")
        } else {
            ("Encrypted stick from another machine or persona", "Nothing on it can be read without its key.")
        };
        centred(ctx, y, title, type_size::LG, Weight::Semibold, t.text_primary());
        centred(ctx, y + em(28.0), line, type_size::SM, Weight::Regular, t.text_secondary());
        if b.picker().is_some() {
            return;
        }
        // Its actions, centred in a row.
        let mut acts: Vec<(&str, Look, Box<dyn Fn()>)> = Vec::new();
        let s = self.state.clone();
        if p.seal.older {
            acts.push(("Open read-only…", Look::Primary, Box::new(move || with(&s, |b| b.ask_about(i)))));
        } else if p.seal.recovery {
            acts.push(("Enter recovery code…", Look::Primary, Box::new(move || with(&s, |b| {
                b.ask_about(i);
                b.ask_recovery();
            }))));
        }
        let s = self.state.clone();
        acts.push(("Erase and format…", Look::Ghost, Box::new(move || with(&s, |b| b.ask_format(i)))));
        let total: f32 = acts.iter().map(|(l, ..)| button_w(l)).sum::<f32>() + 8.0 * (acts.len() as f32 - 1.0);
        let mut x = cx - total / 2.0;
        for (label, look, on) in acts {
            x += button(ctx, x, y + em(52.0), label, look, true, on) + 8.0;
        }
    }

    /// "Restore from backup" (backup.md §14.3): the persona's folders on
    /// the backup disks, then one folder's versions, then Restore. At most
    /// 1 `accent_fill` CTA.
    fn restore_sheet(&self, ctx: &mut Ctx, b: &Browser, w: f32, h: f32) {
        use crate::restore::Restore;
        let t = ctx.theme;
        let Some(r) = &b.restore else { return };
        ctx.key(4400);
        area(ctx, Rect::new(0.0, 0.0, w, h), 0.0, t.scrim(), t.scrim(), || {});
        ctx.pop();
        let pad = 24.0;
        let (cw, ch) = (560.0_f32.min(w - 16.0), em(420.0).min(h - 16.0));
        let (x, y) = (((w - cw) / 2.0).max(8.0), ((h - ch) / 2.0).max(8.0));
        rect(ctx, x - 1.0, y - 1.0, cw + 2.0, ch + 2.0, t.border_strong(), 11.0);
        rect(ctx, x, y, cw, ch, t.bg_surface(), 10.0);
        let (lx, inner) = (x + pad, cw - 2.0 * pad);
        let line = |ctx: &mut Ctx, at: f32, s: &str, c: Color| text(ctx, lx, at, &fit(s, type_size::SM, Weight::Regular, inner), type_size::SM, Weight::Regular, c);
        let head = match &r.chosen {
            Some(c) => format!("Versions of “{}”", c.name),
            None => format!("Restore {}'s folders from backup", r.who()),
        };
        text(ctx, lx, y + em(32.0), &fit(&head, type_size::LG, Weight::Semibold, inner), type_size::LG, Weight::Semibold, t.text_primary());
        line(ctx, y + em(58.0), &format!("Into a new folder in “{}”; nothing here is replaced.", r.here), t.text_secondary());
        let mut ry = y + em(80.0);
        let row_h = em(40.0);
        let busy = r.busy;
        let rows_end = y + ch - em(96.0);
        if let Some(m) = &r.done {
            line(ctx, ry + em(12.0), m, t.text_primary());
        } else if r.chosen.is_none() {
            match &r.rows {
                None => {
                    line(ctx, ry + em(12.0), "Asking Backup…", t.text_tertiary());
                }
                Some(Err(why)) => {
                    line(ctx, ry + em(12.0), &format!("Backup is not available: {why}"), t.text_secondary());
                }
                Some(Ok(rows)) if rows.is_empty() => {
                    line(ctx, ry + em(12.0), &format!("No backup disk attached has {}'s folders.", r.who()), t.text_secondary());
                }
                Some(Ok(rows)) => {
                    for (i, row) in rows.iter().enumerate() {
                        if ry + row_h > rows_end {
                            break;
                        }
                        let s = self.state.clone();
                        ctx.key(4410 + i as u64);
                        area(ctx, Rect::new(lx - 8.0, ry, inner + 16.0, row_h - 2.0), 6.0, Color::TRANSPARENT, t.state_hover(), move || with(&s, |b| if let Some(r) = &mut b.restore { r.choose(i) }));
                        icon(ctx, lx, ry + em(10.0), phosphor::FOLDER, 16.0, t.text_secondary());
                        let tx = lx + 26.0;
                        text(ctx, tx, ry + em(13.0), &fit(&row.name, type_size::SM, Weight::Medium, inner - 26.0), type_size::SM, Weight::Medium, t.text_primary());
                        text(ctx, tx, ry + em(29.0), &fit(&Restore::row_line(row), type_size::XS, Weight::Regular, inner - 26.0), type_size::XS, Weight::Regular, t.text_tertiary());
                        ctx.pop();
                        ry += row_h;
                    }
                }
            }
        } else {
            match &r.versions {
                None => {
                    line(ctx, ry + em(12.0), "Asking…", t.text_tertiary());
                }
                Some(Err(why)) => {
                    line(ctx, ry + em(12.0), why, t.danger_fg());
                }
                Some(Ok(vs)) => {
                    for (i, v) in vs.iter().enumerate() {
                        if ry + row_h > rows_end {
                            break;
                        }
                        let picked = r.version == Some(v.generation);
                        let s = self.state.clone();
                        let gen = v.generation;
                        ctx.key(4430 + i as u64);
                        area(ctx, Rect::new(lx - 8.0, ry, inner + 16.0, row_h - 4.0), 6.0, if picked { t.accent_bg() } else { Color::TRANSPARENT }, t.state_hover(), move || with(&s, |b| if let Some(r) = &mut b.restore { r.pick(gen) }));
                        icon(ctx, lx, ry + em(10.0), if picked { phosphor::CHECK_CIRCLE } else { phosphor::CIRCLE }, 16.0, if picked { t.accent_mark() } else { t.text_tertiary() });
                        let label = if i == 0 { format!("{} (newest)", horreum::daemon::when(v.time_ns)) } else { horreum::daemon::when(v.time_ns) };
                        text(ctx, lx + 26.0, ry + em(18.0), &label, type_size::SM, Weight::Regular, t.text_primary());
                        ctx.pop();
                        ry += row_h;
                    }
                }
            }
        }
        if let Some(e) = &r.error {
            line(ctx, y + ch - em(84.0), e, t.danger_fg());
        } else if busy {
            line(ctx, y + ch - em(84.0), "Restoring… confirm on the sheet that shows.", t.text_tertiary());
        }
        let by = y + ch - em(32.0) - pad;
        let mut right = x + cw - pad;
        let mut btn = |ctx: &mut Ctx, label: &str, look: Look, enabled: bool, on: Box<dyn Fn()>| {
            right -= button_w(label);
            button(ctx, right, by, label, look, enabled, on);
            right -= 8.0;
        };
        let s = self.state.clone();
        let close: Box<dyn Fn()> = Box::new(move || with(&s, Browser::close_restore));
        if r.done.is_some() {
            btn(ctx, "Done", Look::Primary, true, close);
        } else if r.chosen.is_some() {
            let s = self.state.clone();
            btn(ctx, if busy { "Restoring…" } else { "Restore…" }, Look::Primary, !busy && r.version.is_some(), Box::new(move || with(&s, |b| if let Some(r) = &mut b.restore { r.go() })));
            let s = self.state.clone();
            btn(ctx, "Back", Look::Ghost, !busy, Box::new(move || with(&s, |b| if let Some(r) = &mut b.restore { r.back() })));
            if busy {
                // Closes the connection: a yes on the sheet after this
                // starts nothing, and the empty folder goes.
                let s = self.state.clone();
                btn(ctx, if r.cancelling { "Cancelling…" } else { "Cancel" }, Look::Ghost, !r.cancelling, Box::new(move || with(&s, |b| if let Some(r) = &mut b.restore { r.cancel() })));
            } else {
                btn(ctx, "Cancel", Look::Ghost, true, close);
            }
        } else {
            btn(ctx, "Cancel", Look::Ghost, true, close);
        }
    }

    /// A sealed stick's sheet (tessera-encryption.md §7, §8).
    fn stick_sheet(&self, ctx: &mut Ctx, b: &Browser, w: f32, h: f32) {
        use crate::browser::{persona_name, StickAsk};
        let t = ctx.theme;
        let Some(sh) = &b.stick_sheet else { return };
        ctx.key(4300);
        area(ctx, Rect::new(0.0, 0.0, w, h), 0.0, t.scrim(), t.scrim(), || {});
        ctx.pop();
        let pad = 24.0;
        let (cw, ch) = (520.0_f32.min(w - 16.0), em(236.0));
        let (x, y) = (((w - cw) / 2.0).max(8.0), ((h - ch) / 2.0).max(8.0));
        let danger = matches!(sh.ask, StickAsk::Format { .. } | StickAsk::Forget { .. } | StickAsk::RemoveCode);
        rect(ctx, x - 1.0, y - 1.0, cw + 2.0, ch + 2.0, if danger { t.danger_fg() } else { t.border_strong() }, 11.0);
        rect(ctx, x, y, cw, ch, t.bg_surface(), 10.0);
        let (lx, inner) = (x + pad, cw - 2.0 * pad);
        let title = |ctx: &mut Ctx, s: &str| text(ctx, lx, y + em(32.0), &fit(s, type_size::LG, Weight::Semibold, inner), type_size::LG, Weight::Semibold, t.text_primary());
        let line = |ctx: &mut Ctx, row: f32, s: &str, c: Color| text(ctx, lx, y + em(row), &fit(s, type_size::SM, Weight::Regular, inner), type_size::SM, Weight::Regular, c);
        let tick = |ctx: &mut Ctx, row: f32, label: &str, on: bool, key: u64, press: Box<dyn Fn()>| {
            ctx.key(key);
            area(ctx, Rect::new(lx - 6.0, y + em(row) - em(14.0), inner.min(em(320.0)), em(28.0)), 6.0, Color::TRANSPARENT, t.state_hover(), press);
            draw_checkbox(ctx, lx, y + em(row) - 8.0, 16.0, on);
            text(ctx, lx + 24.0, y + em(row), label, type_size::SM, Weight::Regular, t.text_primary());
            ctx.pop();
        };
        let by = y + ch - em(32.0) - pad;
        let mut right = x + cw - pad;
        let mut btn = |ctx: &mut Ctx, label: &str, look: Look, enabled: bool, on: Box<dyn Fn()>| {
            let bw = button_w(label);
            right -= bw;
            button(ctx, right, by, label, look, enabled, on);
            right -= 8.0;
        };
        let busy = sh.busy;
        let s = self.state.clone();
        let close: Box<dyn Fn()> = Box::new(move || with(&s, Browser::close_stick_sheet));
        let s = self.state.clone();
        let confirm: Box<dyn Fn()> = Box::new(move || with(&s, |b| b.confirm_stick(None)));
        match &sh.ask {
            StickAsk::Format { persona, recovery } => {
                title(ctx, &if persona == "personal" { format!("Encrypt “{}”?", sh.label) } else { format!("Make “{}” a {} stick?", sh.label, persona_name(persona)) });
                icon(ctx, lx, y + em(52.0), phosphor::WARNING, 16.0, t.danger_fg());
                text(ctx, lx + 26.0, y + em(62.0), &fit("Everything on it now will be erased.", type_size::SM, Weight::Medium, inner - 26.0), type_size::SM, Weight::Medium, t.danger_fg());
                let whose = if persona == "personal" { "you".to_string() } else { format!("{} apps", persona_name(persona)) };
                line(ctx, 88.0, &format!("Its key stays in Arca on this machine. Only {whose} can open it here;"), t.text_secondary());
                line(ctx, 108.0, "anywhere else it's unreadable without its key or a recovery code.", t.text_secondary());
                let s = self.state.clone();
                tick(ctx, 140.0, "Make a recovery code", *recovery, 4301, Box::new(move || with(&s, Browser::toggle_recovery)));
                if !recovery && persona == "personal" {
                    line(ctx, 164.0, "Without one, losing this machine loses the stick's files.", t.text_tertiary());
                } else if *recovery && persona != "personal" {
                    line(ctx, 164.0, "While a code exists, forgetting the key here doesn't lock the stick.", t.text_tertiary());
                }
                btn(ctx, if busy { "Erasing…" } else { "Erase and encrypt" }, Look::Danger, !busy, confirm);
                btn(ctx, "Cancel", Look::Ghost, !busy, close);
            }
            StickAsk::Code { code } => {
                title(ctx, "Write down this recovery code");
                line(ctx, 66.0, "It opens the stick on any machine. Scrinium shows it only this once.", t.text_secondary());
                rect(ctx, lx, y + em(84.0), inner, em(44.0), t.bg_canvas(), 6.0);
                // Never cut: smaller type before that.
                let mut style = TextStyle { family: font::MONO.into(), size: type_size::LG, weight: Weight::Medium, color: t.text_primary() };
                for size in [type_size::MD, type_size::SM, type_size::XS] {
                    if Node::measure_text(code, &style).w <= inner - 20.0 {
                        break;
                    }
                    style.size = size;
                }
                ctx.add(Node::Text { rect: Rect::new(lx + 10.0, y + em(84.0), 0.0, em(44.0)), content: code.clone(), style });
                line(ctx, 150.0, "Keep it somewhere other than with the stick.", t.text_tertiary());
                btn(ctx, "I've written it down", Look::Primary, true, close);
            }
            StickAsk::Locked => {
                title(ctx, &format!("“{}” is locked", sh.label));
                line(ctx, 66.0, "Encrypted stick from another machine or persona.", t.text_secondary());
                btn(ctx, "Close", Look::Ghost, true, close);
            }
            StickAsk::Recovery { keep } => {
                title(ctx, &format!("Recovery code for “{}”", sh.label));
                line(ctx, 66.0, "Type it into Arca's field: Scrinium never sees it.", t.text_secondary());
                self.rcode.clone().at(lx, y + em(84.0)).size(inner, 36.0).render(ctx);
                let s = self.state.clone();
                let who = persona_name(&b.persona);
                tick(ctx, 146.0, &format!("Keep its key in {who} on this machine"), *keep, 4302, Box::new(move || with(&s, Browser::toggle_keep)));
                if !keep {
                    line(ctx, 170.0, "It opens for this session only; the code is needed again next time.", t.text_tertiary());
                }
                let (s, st) = (self.state.clone(), self.rcode_state.clone());
                btn(ctx, if busy { "Opening…" } else { "Open" }, Look::Primary, !busy, Box::new(move || {
                    let h = st.get_cloned().handle;
                    with(&s, |b| b.confirm_stick(h));
                }));
                btn(ctx, "Cancel", Look::Ghost, !busy, close);
            }
            StickAsk::Older => {
                title(ctx, "Open an older copy read-only?");
                line(ctx, 66.0, &format!("“{}” is older than the last time it was used here.", sh.label), t.text_secondary());
                line(ctx, 86.0, "Restoring a backup does this; so could someone putting back an old copy.", t.text_secondary());
                line(ctx, 106.0, "You'll be asked to confirm it's you. Nothing on it can be changed.", t.text_tertiary());
                btn(ctx, if busy { "Waiting for you…" } else { "Open read-only" }, Look::Primary, !busy, confirm);
                btn(ctx, "Cancel", Look::Ghost, !busy, close);
            }
            StickAsk::MakeCurrent => {
                title(ctx, "Use this copy as current?");
                line(ctx, 66.0, &format!("“{}” becomes writable, and this machine forgets that it", sh.label), t.text_secondary());
                line(ctx, 86.0, "saw a newer copy: the newer copy won't open here afterwards.", t.text_secondary());
                line(ctx, 106.0, "You'll be asked to confirm it's you.", t.text_tertiary());
                btn(ctx, if busy { "Waiting for you…" } else { "Use as current" }, Look::Primary, !busy, confirm);
                btn(ctx, "Cancel", Look::Ghost, !busy, close);
            }
            StickAsk::Forget { recovery } => {
                title(ctx, &format!("Forget the key of “{}”?", sh.label));
                line(ctx, 66.0, "This machine won't be able to open it again: it will show Locked.", t.text_secondary());
                if *recovery {
                    line(ctx, 86.0, "Its recovery code still opens it, anywhere. To make it unreadable,", t.text_secondary());
                    line(ctx, 106.0, "erase it instead (Erase and format, once it's Locked).", t.text_secondary());
                } else {
                    line(ctx, 86.0, "It has no recovery code, so nothing on it can be read again.", t.text_secondary());
                }
                line(ctx, 126.0, "You'll be asked to confirm it's you.", t.text_tertiary());
                btn(ctx, if busy { "Waiting for you…" } else { "Forget key" }, Look::Danger, !busy, confirm);
                btn(ctx, "Cancel", Look::Ghost, !busy, close);
            }
            StickAsk::RemoveCode => {
                title(ctx, &format!("Remove the recovery code of “{}”?", sh.label));
                line(ctx, 66.0, "The code you wrote down won't open it any more, here or anywhere.", t.text_secondary());
                line(ctx, 86.0, "Only this machine's key will: if it's lost, so is everything on it.", t.text_secondary());
                btn(ctx, if busy { "Removing…" } else { "Remove code" }, Look::Danger, !busy, confirm);
                btn(ctx, "Cancel", Look::Ghost, !busy, close);
            }
        }
        if let Some(e) = &sh.error {
            text(ctx, lx, by - em(14.0), &fit(e, type_size::SM, Weight::Regular, inner), type_size::SM, Weight::Regular, t.danger_fg());
        }
    }

    /// Opening a file (opening-files.md §6.1, D3): Open with, or the
    /// question when its name and its bytes disagree.
    fn open_sheet(&self, ctx: &mut Ctx, b: &Browser, w: f32, h: f32) {
        let t = ctx.theme;
        let Some(sheet) = &b.open_sheet else { return };
        ctx.key(4200);
        area(ctx, Rect::new(0.0, 0.0, w, h), 0.0, t.scrim(), t.scrim(), || {});
        ctx.pop();
        let pad = 24.0;
        let row = em(44.0);
        let (cw, ch) = match sheet {
            OpenSheet::Choose { apps, .. } => (480.0_f32, em(150.0) + row * apps.len().min(6) as f32),
            OpenSheet::Question { .. } => (520.0_f32, em(170.0)),
        };
        let (x, y) = (((w - cw) / 2.0).max(8.0), ((h - ch) / 2.0).max(8.0));
        rect(ctx, x - 1.0, y - 1.0, cw + 2.0, ch + 2.0, t.border_strong(), 11.0);
        rect(ctx, x, y, cw, ch, t.bg_surface(), 10.0);
        let (lx, inner) = (x + pad, cw - 2.0 * pad);
        let by = y + ch - em(32.0) - pad;
        let cancel = width("Cancel", type_size::SM, Weight::Medium) + 28.0;
        let s = self.state.clone();
        button(ctx, x + cw - pad - cancel, by, "Cancel", Look::Ghost, true, move || with(&s, Browser::close_open_sheet));
        match sheet {
            OpenSheet::Choose { req, words, apps, always } => {
                let title = format!("Open “{}” with", req.name);
                text(ctx, lx, y + em(32.0), &fit(&title, type_size::LG, Weight::Semibold, inner), type_size::LG, Weight::Semibold, t.text_primary());
                text(ctx, lx, y + em(56.0), &fit(&format!("Apps that open {words}"), type_size::SM, Weight::Regular, inner), type_size::SM, Weight::Regular, t.text_secondary());
                let mut ry = y + em(72.0);
                for (i, c) in apps.iter().take(6).enumerate() {
                    let s = self.state.clone();
                    ctx.key(4300 + i as u64);
                    area(ctx, Rect::new(lx - 8.0, ry, inner + 16.0, row - 4.0), 6.0, t.bg_canvas(), t.state_hover(), move || with(&s, |b| b.choose_app(i)));
                    text(ctx, lx + 4.0, ry + (row - 4.0) / 2.0, &fit(&c.name, type_size::MD, Weight::Medium, inner - 140.0), type_size::MD, Weight::Medium, t.text_primary());
                    let tag = match (c.default, c.edit) {
                        (true, true) => "Default · opens and changes",
                        (true, false) => "Default · opens to view",
                        (false, true) => "Opens and changes",
                        (false, false) => "Opens to view",
                    };
                    let tw = width(tag, type_size::XS, Weight::Regular);
                    text(ctx, lx + inner - tw, ry + (row - 4.0) / 2.0, tag, type_size::XS, Weight::Regular, t.text_tertiary());
                    ctx.pop();
                    ry += row;
                }
                // "Always", D7: Scrinium's sheet is one of the two places a
                // default is changed.
                let label = format!("Always open {words} with the app I pick");
                let lw = width(&label, type_size::SM, Weight::Regular) + 22.0;
                let s = self.state.clone();
                let cy = by + em(16.0);
                ctx.key(4290);
                area(ctx, Rect::new(lx - 4.0, cy - em(14.0), lw + 8.0, em(28.0)), 4.0, Color::TRANSPARENT, t.state_hover(), move || with(&s, Browser::toggle_always));
                draw_checkbox(ctx, lx, cy - 8.0, 16.0, *always);
                text(ctx, lx + 22.0, cy, &fit(&label, type_size::SM, Weight::Regular, inner - cancel - 30.0), type_size::SM, Weight::Regular, t.text_secondary());
                ctx.pop();
            }
            OpenSheet::Question { req, says, actual, text: as_text } => {
                icon(ctx, lx, y + 20.0, phosphor::WARNING, 20.0, t.warning_fg());
                text(ctx, lx + 28.0, y + 32.0, &fit(&format!("“{}”", req.name), type_size::LG, Weight::Semibold, inner - 28.0), type_size::LG, Weight::Semibold, t.text_primary());
                text(ctx, lx, y + em(64.0), &fit(says, type_size::SM, Weight::Regular, inner), type_size::SM, Weight::Regular, t.text_secondary());
                text(ctx, lx, y + em(86.0), &fit("Open it only if you know where it came from.", type_size::SM, Weight::Regular, inner), type_size::SM, Weight::Regular, t.text_tertiary());
                let mut bx = x + cw - pad - cancel - 8.0;
                if *as_text {
                    let l = "Open as text";
                    let bw = width(l, type_size::SM, Weight::Medium) + 28.0;
                    bx -= bw;
                    let s = self.state.clone();
                    button(ctx, bx, by, l, if actual.is_some() { Look::Secondary } else { Look::Primary }, true, move || with(&s, |b| b.open_as("text/plain")));
                    bx -= 8.0;
                }
                if let Some((mime, words)) = actual {
                    let l = format!("Open as {words}");
                    let bw = width(&l, type_size::SM, Weight::Medium) + 28.0;
                    bx -= bw;
                    let (s, m) = (self.state.clone(), mime.clone());
                    button(ctx, bx, by, &l, Look::Primary, true, move || with(&s, |b| b.open_as(&m)));
                }
            }
        }
    }

    /// "Connect to server", over the window (network-shares.md §5.2).
    fn connect_sheet(&self, ctx: &mut Ctx, b: &Browser, w: f32, h: f32) {
        let t = ctx.theme;
        let Some(form) = &b.connect else { return };
        // A scrim that takes presses, so nothing behind reacts.
        ctx.key(4000);
        area(ctx, Rect::new(0.0, 0.0, w, h), 0.0, t.scrim(), t.scrim(), || {});
        ctx.pop();
        let (cw, ch) = (480.0_f32, 268.0_f32);
        let (x, y) = (((w - cw) / 2.0).max(8.0), ((h - ch) / 2.0).max(8.0));
        rect(ctx, x - 1.0, y - 1.0, cw + 2.0, ch + 2.0, t.border_strong(), 11.0);
        rect(ctx, x, y, cw, ch, t.bg_surface(), 10.0);
        let pad = 24.0;
        let (lx, inner) = (x + pad, cw - 2.0 * pad);
        let title = |ctx: &mut Ctx, s: &str| text(ctx, lx, y + 32.0, s, type_size::LG, Weight::Semibold, t.text_primary());
        let line = |ctx: &mut Ctx, row: f32, s: &str, c: Color| text(ctx, lx, y + row, &fit(s, type_size::SM, Weight::Regular, inner), type_size::SM, Weight::Regular, c);
        let by = y + ch - em(32.0) - pad;
        let cancel = |ctx: &mut Ctx, s: Mutable<Browser>| {
            let cw2 = width("Cancel", type_size::SM, Weight::Medium) + 28.0;
            button(ctx, x + cw - pad - cw2, by, "Cancel", Look::Ghost, true, move || with(&s, Browser::close_connect));
            cw2
        };
        let primary = |ctx: &mut Ctx, label: &str, left_of: f32, enabled: bool, on: Box<dyn Fn()>| {
            let pw = width(label, type_size::SM, Weight::Medium) + 28.0;
            button(ctx, x + cw - pad - left_of - 8.0 - pw, by, label, Look::Primary, enabled, move || on());
        };
        match &form.step {
            Step::Address => {
                title(ctx, "Connect to server");
                line(ctx, 66.0, "Type the server's address with your name on it, and a folder if you like:", t.text_secondary());
                line(ctx, 88.0, "alice@nas.local:/srv  (SFTP),  https://alice@nas.local/dav,  smb://alice@nas.local/photos", t.text_tertiary());
                let fy = y + 108.0;
                let s = self.state.clone();
                let holder = ctx.push(Node::Rect { rect: Rect::new(lx, fy, inner, 32.0), fill: Color::TRANSPARENT, radius: 0.0 });
                TextField::new(self.field.clone()).at(lx, fy).width(inner).on_submit(move |v| with(&s, |b| if let Some(f) = &mut b.connect { f.submit_address(v) })).render(ctx);
                ctx.pop();
                if let Some(&bg) = ctx.tree.children_of(holder).get(2) {
                    ctx.autofocus(bg);
                }
                if let Some(e) = &form.error {
                    line(ctx, 162.0, e, t.danger_fg());
                }
                let c = cancel(ctx, self.state.clone());
                let (s, f) = (self.state.clone(), self.field.clone());
                primary(ctx, "Next", c, true, Box::new(move || {
                    let v = f.get_cloned().text().to_string();
                    with(&s, |b| if let Some(f) = &mut b.connect { f.submit_address(&v) });
                }));
            }
            Step::Checking(a) => {
                title(ctx, "Connect to server");
                line(ctx, 72.0, &format!("Asking {} who it is…", a.host), t.text_secondary());
                cancel(ctx, self.state.clone());
            }
            Step::Key { addr, fingerprint } if addr.proto == crate::connect::Proto::Webdav => {
                // A certificate the trust store doesn't vouch for: pinned by
                // its key, once the user has checked it.
                let c = form.cert.clone().unwrap_or_default();
                icon(ctx, lx, y + 20.0, phosphor::WARNING, 20.0, t.text_secondary());
                text(ctx, lx + 28.0, y + 32.0, &format!("Is this really {}?", addr.host), type_size::LG, Weight::Semibold, t.text_primary());
                line(ctx, 62.0, &crate::connect::untrusted_text(c.untrusted.as_deref().unwrap_or("")), t.text_secondary());
                line(ctx, 82.0, &format!("Certificate for “{}”, from “{}”, until {}", c.subject, c.issuer, c.expires), t.text_tertiary());
                line(ctx, 102.0, "If it is your own server, check its key is this one:", t.text_secondary());
                rect(ctx, lx, y + 112.0, inner, 32.0, t.bg_canvas(), 6.0);
                text(ctx, lx + 10.0, y + 128.0, &fit(fingerprint, type_size::SM, Weight::Medium, inner - 20.0), type_size::SM, Weight::Medium, t.text_primary());
                line(ctx, 164.0, "Scrinium remembers it, and refuses the server if it ever changes.", t.text_tertiary());
                let c = cancel(ctx, self.state.clone());
                let s = self.state.clone();
                primary(ctx, "It's the right key", c, true, Box::new(move || with(&s, |b| if let Some(f) = &mut b.connect { f.trust() })));
            }
            Step::Key { addr, .. } if addr.proto == crate::connect::Proto::Smb => {
                // A password server can't prove who it is (§5.3): say so,
                // and remember it by its ID.
                let i = form.smb.clone().unwrap_or_default();
                icon(ctx, lx, y + 20.0, phosphor::WARNING, 20.0, t.text_secondary());
                text(ctx, lx + 28.0, y + 32.0, &format!("Connect to {}?", addr.host), type_size::LG, Weight::Semibold, t.text_primary());
                line(ctx, 62.0, &format!("It speaks SMB 3.1.1 and everything is encrypted ({}).", i.cipher), t.text_secondary());
                line(ctx, 82.0, "A password server can't prove who it is. Scrinium remembers this one", t.text_secondary());
                line(ctx, 102.0, "by its ID and won't connect if a different machine answers:", t.text_secondary());
                rect(ctx, lx, y + 112.0, inner, 32.0, t.bg_canvas(), 6.0);
                text(ctx, lx + 10.0, y + 128.0, &fit(&format!("Server ID {}", i.guid), type_size::SM, Weight::Medium, inner - 20.0), type_size::SM, Weight::Medium, t.text_primary());
                line(ctx, 164.0, "Someone on this network could try to guess the password:", t.danger_fg());
                line(ctx, 184.0, "use one you use nowhere else.", t.danger_fg());
                let c = cancel(ctx, self.state.clone());
                let s = self.state.clone();
                primary(ctx, "Connect to it", c, true, Box::new(move || with(&s, |b| if let Some(f) = &mut b.connect { f.trust() })));
            }
            Step::Key { addr, fingerprint } => {
                icon(ctx, lx, y + 20.0, phosphor::WARNING, 20.0, t.text_secondary());
                text(ctx, lx + 28.0, y + 32.0, &format!("Is this really {}?", addr.host), type_size::LG, Weight::Semibold, t.text_primary());
                line(ctx, 66.0, "The server shows this key. Check that it is the one the server's owner", t.text_secondary());
                line(ctx, 86.0, "gives you. If it isn't, someone may be pretending to be the server.", t.text_secondary());
                rect(ctx, lx, y + 106.0, inner, 36.0, t.bg_canvas(), 6.0);
                text(ctx, lx + 10.0, y + 124.0, &fit(fingerprint, type_size::SM, Weight::Medium, inner - 20.0), type_size::SM, Weight::Medium, t.text_primary());
                line(ctx, 160.0, "Scrinium remembers it, and refuses the server if it ever changes.", t.text_tertiary());
                let c = cancel(ctx, self.state.clone());
                let s = self.state.clone();
                primary(ctx, "It's the right key", c, true, Box::new(move || with(&s, |b| if let Some(f) = &mut b.connect { f.trust() })));
            }
            Step::Password { addr, fingerprint, .. } => {
                title(ctx, &format!("Password for {}@{}", addr.user, addr.host));
                match form.cert.as_ref().filter(|_| fingerprint == crate::connect::TRUSTED) {
                    Some(c) => line(ctx, 66.0, &format!("Its certificate checks out (from “{}”). Arca keeps the password: Scrinium never sees it.", c.issuer), t.text_secondary()),
                    None => line(ctx, 66.0, "Arca keeps it: Scrinium never sees what you type.", t.text_secondary()),
                };
                self.cred.clone().at(lx, y + 88.0).size(inner, 36.0).render(ctx);
                let s = self.state.clone();
                ctx.key(4001);
                area(ctx, Rect::new(lx - 6.0, y + 136.0, 240.0, 28.0), 6.0, Color::TRANSPARENT, t.state_hover(), move || with(&s, |b| if let Some(f) = &mut b.connect { f.remember = !f.remember }));
                draw_checkbox(ctx, lx, y + 142.0, 16.0, form.remember);
                text(ctx, lx + 24.0, y + 150.0, "Remember it in Arca", type_size::SM, Weight::Regular, t.text_primary());
                ctx.pop();
                // Connect at login (D8): off unless ticked, and only for a
                // share Arca remembers.
                let s = self.state.clone();
                ctx.key(4002);
                area(ctx, Rect::new(lx - 6.0, y + 166.0, 240.0, 28.0), 6.0, Color::TRANSPARENT, t.state_hover(), move || with(&s, |b| if let Some(f) = &mut b.connect { if f.remember { f.at_login = !f.at_login } }));
                let on = form.remember && form.at_login;
                draw_checkbox(ctx, lx, y + 172.0, 16.0, on);
                text(ctx, lx + 24.0, y + 180.0, "Connect when I log in", type_size::SM, Weight::Regular, if form.remember { t.text_primary() } else { t.text_tertiary() });
                ctx.pop();
                if let Some(e) = &form.error {
                    line(ctx, 210.0, e, t.danger_fg());
                }
                let c = cancel(ctx, self.state.clone());
                let s = self.state.clone();
                primary(ctx, "Connect", c, form.can_press_connect(), Box::new(move || with(&s, |b| if let Some(f) = &mut b.connect { f.connect() })));
            }
            Step::Connecting(a) => {
                title(ctx, "Connect to server");
                line(ctx, 72.0, &format!("Connecting to {}…", a.host), t.text_secondary());
            }
        }
    }

    /// The path as crumbs from `x` on the toolbar row; each goes up to it.
    fn crumbs(&self, ctx: &mut Ctx, b: &Browser, x: f32, cy: f32, max_x: f32) {
        let t = ctx.theme;
        let Some(p) = b.place() else { return };
        let mut names: Vec<String> = vec![p.label.clone()];
        names.extend(b.path.iter().cloned());
        // Too long: keep the last crumbs, with an ellipsis for the rest.
        let mut first = 0;
        let total = |from: usize| names[from..].iter().map(|n| width(n, type_size::SM, Weight::Medium) + 10.0 + em(18.0)).sum::<f32>();
        while first + 1 < names.len() && x + total(first) > max_x {
            first += 1;
        }
        let mut cx = x;
        if first > 0 {
            text(ctx, cx, cy, "…", type_size::SM, Weight::Regular, t.text_tertiary());
            cx += width("…", type_size::SM, Weight::Regular) + 4.0;
            icon(ctx, cx, cy - em(7.0), phosphor::CARET_RIGHT, 14.0, t.text_tertiary());
            cx += em(18.0);
        }
        for (d, n) in names.iter().enumerate().skip(first) {
            let last = d + 1 == names.len();
            let label = fit(n, type_size::SM, Weight::Medium, (max_x - cx - 10.0).max(24.0));
            let wd = width(&label, type_size::SM, Weight::Medium) + 10.0;
            let s = self.state.clone();
            ctx.key(2000 + d as u64);
            area(ctx, Rect::new(cx - 5.0, cy - em(13.0), wd, em(26.0)), 5.0, Color::TRANSPARENT, t.state_hover(), move || with(&s, |b| b.up_to(d)));
            text(ctx, cx, cy, &label, type_size::SM, if last { Weight::Semibold } else { Weight::Medium }, if last { t.text_primary() } else { t.text_secondary() });
            ctx.pop();
            cx += wd;
            if !last {
                icon(ctx, cx, cy - em(7.0), phosphor::CARET_RIGHT, 14.0, t.text_tertiary());
                cx += em(18.0);
            }
        }
    }

    /// The list's column heads and its rows, in `x0..x1`, `y0..y1`.
    fn list(&self, ctx: &mut Ctx, b: &Browser, x0: f32, x1: f32, y0: f32, y1: f32, wide: bool) {
        let t = ctx.theme;
        let lw = x1 - x0;
        // Columns, right to left: modified, size, kind.
        let (mod_w, size_w, kind_w) = if wide { (em(140.0), em(90.0), em(100.0)) } else { (0.0, em(84.0), 0.0) };
        let size_x = lw - mod_w - size_w - 12.0;
        let kind_x = size_x - kind_w;
        rect(ctx, x0, y0, lw, header_h(), t.bg_canvas(), 0.0);
        rect(ctx, x0, y0 + header_h() - 1.0, lw, 1.0, t.border_default(), 0.0);
        let head = |ctx: &mut Ctx, x: f32, s: &str| {
            text(ctx, x0 + x, y0 + header_h() / 2.0, s, type_size::XS, Weight::Semibold, t.text_tertiary());
        };
        head(ctx, text_x(), "Name");
        if wide {
            head(ctx, kind_x, "Kind");
            head(ctx, size_x + size_w - width("Size", type_size::XS, Weight::Semibold), "Size");
            head(ctx, lw - mod_w, "Modified");
        } else {
            head(ctx, size_x + size_w - width("Size", type_size::XS, Weight::Semibold), "Size");
        }
        let top = y0 + header_h();
        let lh = (y1 - top).max(0.0);
        if b.entries.is_empty() {
            let msg = match (&b.unreadable, b.place()) {
                (Some(why), _) => why.clone(),
                (None, None) => "Nothing to show".into(),
                (None, Some(_)) if b.picker().is_some_and(|f| f.kind == Kind::Folder) => "No folders here".into(),
                (None, Some(_)) if b.picker().is_some_and(|f| matches!(f.kind, Kind::Save | Kind::NewFolder)) => "This folder is empty: save here".into(),
                (None, Some(_)) => "This folder is empty".into(),
            };
            let tw = width(&msg, type_size::SM, Weight::Regular);
            text(ctx, x0 + (lw - tw) / 2.0, top + lh.min(200.0) / 2.0, &msg, type_size::SM, Weight::Regular, t.text_tertiary());
            return;
        }
        {
            let mut shown = self.shown_cursor.lock().unwrap();
            if b.cursor != *shown {
                *shown = b.cursor;
                if let Some(i) = b.cursor {
                    VirtualList::reveal(&self.scroll, i, b.entries.len(), row_h(), lh);
                }
            }
        }
        let entries = b.entries.clone();
        let selected = b.selected.clone();
        let handlers: Vec<_> = (0..entries.len()).map(|i| std::rc::Rc::new(self.press_handler(i))).collect();
        let picking_files = b.picker().map(|f| matches!(f.kind, Kind::File | Kind::Workbook));
        VirtualList::new(self.scroll.clone(), Rect::new(x0, top, lw, lh), entries.len(), row_h(), move |i, ctx| {
            let t = ctx.theme;
            let e = &entries[i];
            let sel = selected.binary_search(&i).is_ok();
            let row = ctx.push(Node::stack(pergola::geom::Axis::Vertical, Rect::new(0.0, 0.0, lw, row_h()), 0.0));
            ctx.set_flex(row, FlexStyle { free: true, ..FlexStyle::default() });
            let h = handlers[i].clone();
            area(ctx, Rect::new(6.0, 1.0, lw - 12.0, row_h() - 2.0), 5.0, if sel { t.selection_bg() } else { Color::TRANSPARENT }, if sel { t.selection_bg() } else { t.state_hover() }, move || h());
            // In a file picker folders are for going into: dimmer.
            let dim = picking_files == Some(true) && e.dir;
            let fg = if e.link { t.text_tertiary() } else { t.text_primary() };
            icon(ctx, 16.0, em(7.0), file_icon(&e.name, e.dir, e.link), 16.0, if e.dir { t.accent_fg() } else { t.text_secondary() });
            let name_w = if kind_w > 0.0 { kind_x } else { size_x } - text_x() - 8.0;
            text(ctx, text_x(), row_h() / 2.0, &fit(&e.name, type_size::SM, Weight::Regular, name_w), type_size::SM, Weight::Regular, if dim { t.text_secondary() } else { fg });
            if kind_w > 0.0 {
                text(ctx, kind_x, row_h() / 2.0, fs::kind_of(&e.name, e.dir), type_size::SM, Weight::Regular, t.text_secondary());
            }
            if !e.dir {
                let s = fs::size_text(e.size);
                let sw = width(&s, type_size::SM, Weight::Regular);
                text(ctx, size_x + size_w - sw, row_h() / 2.0, &s, type_size::SM, Weight::Regular, t.text_secondary());
            }
            if mod_w > 0.0 {
                if let Some(m) = e.modified {
                    text(ctx, lw - mod_w, row_h() / 2.0, &fs::time_text(m), type_size::SM, Weight::Regular, t.text_secondary());
                }
            }
            ctx.pop();
            ctx.pop();
        })
        .key(77)
        .backdrop(ctx.theme.bg_canvas())
        .emit(ctx);
    }

    /// Grid icon-tile view of the open folder's entries, in `x0..x1`, `y0..y1`.
    fn grid(&self, ctx: &mut Ctx, b: &Browser, x0: f32, x1: f32, y0: f32, y1: f32) {
        let t = ctx.theme;
        let lw = (x1 - x0).max(0.0);
        let lh = (y1 - y0).max(0.0);
        if b.entries.is_empty() {
            let msg = match (&b.unreadable, b.place()) {
                (Some(why), _) => why.clone(),
                (None, None) => "Nothing to show".into(),
                (None, Some(_)) => "This folder is empty".into(),
            };
            let tw = width(&msg, type_size::SM, Weight::Regular);
            text(ctx, x0 + (lw - tw) / 2.0, y0 + lh.min(200.0) / 2.0, &msg, type_size::SM, Weight::Regular, t.text_tertiary());
            return;
        }
        let pad = em(12.0);
        let gap = em(10.0);
        let tile_w = em(112.0);
        let tile_h = em(94.0);
        let cols = (((lw - 2.0 * pad + gap) / (tile_w + gap)).floor().max(1.0)) as usize;
        let row_step = tile_h + gap;
        let row_count = b.entries.len().div_ceil(cols);
        {
            let mut shown = self.shown_cursor.lock().unwrap();
            if b.cursor != *shown {
                *shown = b.cursor;
                if let Some(i) = b.cursor {
                    VirtualList::reveal(&self.grid_scroll, i / cols, row_count, row_step, lh);
                }
            }
        }
        let entries = b.entries.clone();
        let selected = b.selected.clone();
        let handlers: Vec<_> = (0..entries.len()).map(|i| std::rc::Rc::new(self.press_handler(i))).collect();
        VirtualList::new(
            self.grid_scroll.clone(),
            Rect::new(x0, y0, lw, lh),
            row_count,
            row_step,
            move |row_idx, ctx| {
                let t = ctx.theme;
                let row = ctx.push(Node::stack(
                    pergola::geom::Axis::Vertical,
                    Rect::new(0.0, 0.0, lw, row_step),
                    0.0,
                ));
                ctx.set_flex(row, FlexStyle { free: true, ..FlexStyle::default() });
                let start = row_idx * cols;
                let end = (start + cols).min(entries.len());
                for (col, i) in (start..end).enumerate() {
                    let e = &entries[i];
                    let sel = selected.binary_search(&i).is_ok();
                    let tx = pad + col as f32 * (tile_w + gap);
                    let ty = gap * 0.5;
                    let h = handlers[i].clone();
                    let tile_r = Rect::new(tx, ty, tile_w, tile_h);
                    area(
                        ctx,
                        tile_r,
                        radius::MD,
                        if sel { t.selection_bg() } else { Color::TRANSPARENT },
                        if sel { t.selection_bg() } else { t.state_hover() },
                        move || h(),
                    );
                    if sel {
                        rect(ctx, tx + 2.0, ty + 6.0, 2.0, tile_h - 12.0, t.accent_mark(), 1.0);
                    }
                    let badge_sz = em(44.0);
                    let bx = tx + (tile_w - badge_sz) * 0.5;
                    let by = ty + em(8.0);
                    rect(ctx, bx, by, badge_sz, badge_sz, t.bg_surface(), radius::MD);
                    icon(
                        ctx,
                        bx + (badge_sz - 20.0) * 0.5,
                        by + (badge_sz - 20.0) * 0.5,
                        file_icon(&e.name, e.dir, e.link),
                        20.0,
                        if e.dir { t.accent_fg() } else { t.text_secondary() },
                    );
                    let label = fit(&e.name, type_size::SM, Weight::Medium, tile_w - 12.0);
                    let lw_txt = width(&label, type_size::SM, Weight::Medium);
                    let fg = if e.link { t.text_tertiary() } else { t.text_primary() };
                    text(
                        ctx,
                        tx + (tile_w - lw_txt) * 0.5,
                        by + badge_sz + em(14.0),
                        &label,
                        type_size::SM,
                        Weight::Medium,
                        fg,
                    );
                    let sub = if e.dir {
                        "Folder".to_string()
                    } else {
                        fs::size_text(e.size)
                    };
                    let sub_fit = fit(&sub, type_size::XS, Weight::Regular, tile_w - 12.0);
                    let sw_txt = width(&sub_fit, type_size::XS, Weight::Regular);
                    text(
                        ctx,
                        tx + (tile_w - sw_txt) * 0.5,
                        by + badge_sz + em(29.0),
                        &sub_fit,
                        type_size::XS,
                        Weight::Regular,
                        t.text_tertiary(),
                    );
                    ctx.pop();
                }
                ctx.pop();
            },
        )
        .key(78)
        .backdrop(ctx.theme.bg_canvas())
        .emit(ctx);
    }

    /// Formats a POSIX permission mode string for local (non-network) paths
    /// without following symbolic links.
    fn permissions_text(path: &std::path::Path, network: bool, read_only: bool) -> String {
        if network {
            return if read_only { "Network · Read-only".into() } else { "Network · Read & write".into() };
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(m) = std::fs::symlink_metadata(path) {
                let mode = m.permissions().mode() & 0o777;
                let tri = |bits: u32| {
                    format!(
                        "{}{}{}",
                        if bits & 4 != 0 { 'r' } else { '-' },
                        if bits & 2 != 0 { 'w' } else { '-' },
                        if bits & 1 != 0 { 'x' } else { '-' },
                    )
                };
                let rwx = format!("{}{}{}", tri(mode >> 6), tri((mode >> 3) & 7), tri(mode & 7));
                return format!("{rwx} ({mode:04o})");
            }
        }
        if read_only { "Read-only".into() } else { "Read & write".into() }
    }

    /// Helper to emit one metadata key/value row inside an [`InspectorSection`].
    fn meta_row(ctx: &mut Ctx, w: f32, key: &str, value: &str) {
        let t = ctx.theme;
        let row_h = em(20.0);
        let row = ctx.push(Node::Rect {
            rect: Rect::new(0.0, 0.0, w, row_h),
            fill: Color::TRANSPARENT,
            radius: 0.0,
        });
        ctx.set_flex(row, FlexStyle { free: true, ..FlexStyle::default() });
        let key_w = em(72.0).min(w * 0.36);
        let k_fit = fit(key, type_size::XS, Weight::Medium, key_w - 4.0);
        text(ctx, 0.0, row_h * 0.5, &k_fit, type_size::XS, Weight::Medium, t.text_tertiary());
        let val_room = (w - key_w).max(20.0);
        let v_fit = fit(value, type_size::SM, Weight::Regular, val_room);
        text(ctx, key_w, row_h * 0.5, &v_fit, type_size::SM, Weight::Regular, t.text_primary());
        ctx.pop();
    }

    /// Right Quick Look & Info Inspector wrapped in `atrium_chrome::InspectorShell`
    /// (`Preview | Info` tabs), strictly preserving `LOOK_SLOT` inside the
    /// visible `ScrollView` viewport.
    fn inspector_pane(&self, ctx: &mut Ctx, b: &Browser, rect_r: Rect) {
        let insp_state = if self.inspector.is_open() {
            self.inspector.clone()
        } else {
            // Opened programmatically via `Browser::toggle_look` (`b.look.is_some()`).
            InspectorState {
                open: self.state.sibling(true),
                active_tab: self.inspector.active_tab.clone(),
                scroll: self.inspector.scroll.clone(),
            }
        };

        let sel_idx = b.cursor.or_else(|| b.selected.first().copied());
        let sel_entry = sel_idx.and_then(|i| b.entries.get(i)).cloned();
        let look = b.look.clone();
        let place = b.place().cloned();
        let path_parts = b.path.clone();
        let entries_len = b.entries.len();
        let dir_path = b.dir();
        let one_file = sel_entry.as_ref().is_some_and(|e| !e.dir && !e.link);
        let body_h = (rect_r.h() - INSPECTOR_HEADER_H).max(0.0);

        // ── Preview tab ──
        let st_prev = self.state.clone();
        let look_p = look.clone();
        let sel_p = sel_entry.clone();
        let place_p = place.clone();
        let preview_tab = InspectorTab::new("Preview", move |ctx, inner_w| {
            let t = ctx.theme;
            if let Some(l) = &look_p {
                // Header card: file icon + name + kind/size
                let hdr_h = em(40.0);
                let hdr = ctx.push(Node::Rect {
                    rect: Rect::new(0.0, 0.0, inner_w, hdr_h),
                    fill: Color::TRANSPARENT,
                    radius: 0.0,
                });
                ctx.set_flex(hdr, FlexStyle { free: true, ..FlexStyle::default() });
                let is_dir = sel_p.as_ref().is_some_and(|e| e.name == l.name && e.dir);
                let is_link = sel_p.as_ref().is_some_and(|e| e.name == l.name && e.link);
                icon(
                    ctx,
                    0.0,
                    em(4.0),
                    file_icon(&l.name, is_dir, is_link),
                    20.0,
                    if is_dir { t.accent_fg() } else { t.text_secondary() },
                );
                let tx = em(26.0);
                let text_room = (inner_w - tx).max(20.0);
                text(
                    ctx,
                    tx,
                    em(12.0),
                    &fit(&l.name, type_size::SM, Weight::Semibold, text_room),
                    type_size::SM,
                    Weight::Semibold,
                    t.text_primary(),
                );
                let words = match &l.body {
                    Some(
                        LookBody::Text { words, .. }
                        | LookBody::Embed { words, .. }
                        | LookBody::Info { words, .. },
                    ) => words.clone(),
                    None => "Reading…".into(),
                };
                let sub = format!("{words} · {}", fs::size_text(l.size));
                text(
                    ctx,
                    tx,
                    em(30.0),
                    &fit(&sub, type_size::XS, Weight::Regular, text_room),
                    type_size::XS,
                    Weight::Regular,
                    t.text_secondary(),
                );
                ctx.pop();

                // Action row (Open / Print…) — compact secondary buttons, 0 accent_fill
                let can_open = !is_dir && !is_link && one_file;
                let can_print = l.can_print();
                let actions_row_h = if can_open || can_print { 26.0 } else { 0.0 };
                if can_open || can_print {
                    let act = ctx.push(Node::Rect {
                        rect: Rect::new(0.0, 0.0, inner_w, actions_row_h),
                        fill: Color::TRANSPARENT,
                        radius: 0.0,
                    });
                    ctx.set_flex(act, FlexStyle { free: true, ..FlexStyle::default() });
                    let mut ax = 0.0;
                    if can_open {
                        let s = st_prev.clone();
                        let ob = Button::secondary("Open")
                            .lead(phosphor::FOLDER_OPEN)
                            .icon_size(14.0)
                            .at(ax, 1.0)
                            .height(24.0)
                            .on_click(move || with(&s, |b| b.open_selected(false)));
                        let ow = ob.natural_width();
                        ob.render(ctx);
                        ax += ow + space::XS;
                    }
                    if can_print {
                        let s = st_prev.clone();
                        let path = l.path.clone();
                        Button::secondary("Print…")
                            .lead(phosphor::PRINTER)
                            .icon_size(14.0)
                            .at(ax, 1.0)
                            .height(24.0)
                            .on_click(move || with(&s, |b| b.want_look_print = Some(path.clone())))
                            .render(ctx);
                    }
                    ctx.pop();
                }

                // Preview surface
                match &l.body {
                    Some(LookBody::Embed { .. }) => {
                        // Keep LOOK_SLOT strictly inside ScrollView's visible viewport
                        // so `pergola::slot::window_rect` always returns `Some(rect)`.
                        let overhead = 2.0 * space::SM + hdr_h + actions_row_h + 2.0 * space::SM + 4.0;
                        let slot_h = (body_h - overhead).clamp(80.0, 420.0);
                        let id = ctx.add(Node::Rect {
                            rect: Rect::new(0.0, 0.0, inner_w, slot_h),
                            fill: t.bg_canvas(),
                            radius: radius::SM,
                        });
                        ctx.slot(id, LOOK_SLOT);
                    }
                    Some(LookBody::Text { text: body, cut, .. }) => {
                        let lh = em(18.0);
                        let style = TextStyle {
                            family: font::MONO.into(),
                            size: type_size::SM,
                            weight: Weight::Regular,
                            color: t.text_primary(),
                        };
                        let lines: Vec<&str> = body.lines().collect();
                        let max_lines = 24usize;
                        let truncated = *cut || lines.len() > max_lines;
                        let shown = lines.len().min(max_lines);
                        let card_h = (shown + usize::from(truncated)).max(1) as f32 * lh + 16.0;
                        let card = ctx.push(Node::Rect {
                            rect: Rect::new(0.0, 0.0, inner_w, card_h),
                            fill: t.bg_canvas(),
                            radius: radius::SM,
                        });
                        ctx.set_flex(card, FlexStyle { free: true, ..FlexStyle::default() });
                        let pad_x = 8.0;
                        let text_w = (inner_w - 2.0 * pad_x).max(20.0);
                        for (i, line) in lines.iter().take(shown).enumerate() {
                            let line = line.replace('\t', "    ");
                            let fitted = fit_mono(&line, &style, text_w);
                            ctx.add(Node::Text {
                                rect: Rect::new(pad_x, 8.0 + i as f32 * lh, text_w, lh),
                                content: fitted,
                                style: style.clone(),
                            });
                        }
                        if truncated {
                            text(
                                ctx,
                                pad_x,
                                8.0 + shown as f32 * lh + lh * 0.5,
                                "…",
                                type_size::SM,
                                Weight::Regular,
                                t.text_tertiary(),
                            );
                        }
                        ctx.pop();
                    }
                    Some(LookBody::Info { why, .. }) => {
                        let card_h = if why.is_some() { em(68.0) } else { em(44.0) };
                        let card = ctx.push(Node::Rect {
                            rect: Rect::new(0.0, 0.0, inner_w, card_h),
                            fill: t.bg_canvas(),
                            radius: radius::SM,
                        });
                        ctx.set_flex(card, FlexStyle { free: true, ..FlexStyle::default() });
                        icon(ctx, 12.0, 12.0, phosphor::FILE_TEXT, 20.0, t.text_tertiary());
                        if let Some(why) = why {
                            text(
                                ctx,
                                12.0,
                                em(48.0),
                                &fit(why, type_size::SM, Weight::Regular, (inner_w - 24.0).max(20.0)),
                                type_size::SM,
                                Weight::Regular,
                                t.text_secondary(),
                            );
                        }
                        ctx.pop();
                    }
                    None => {}
                }
            } else {
                // Inspector open without an active Quick Look file yet: show selection/folder card.
                let card_h = em(82.0);
                let card = ctx.push(Node::Rect {
                    rect: Rect::new(0.0, 0.0, inner_w, card_h),
                    fill: t.bg_canvas(),
                    radius: radius::SM,
                });
                ctx.set_flex(card, FlexStyle { free: true, ..FlexStyle::default() });
                let (ic, title_s, sub_s) = if let Some(e) = &sel_p {
                    let sub = if e.dir {
                        "Folder".to_string()
                    } else {
                        format!("{} · {}", fs::kind_of(&e.name, false), fs::size_text(e.size))
                    };
                    (file_icon(&e.name, e.dir, e.link), e.name.clone(), sub)
                } else {
                    let folder_name = place_p
                        .as_ref()
                        .map(|p| p.label.clone())
                        .unwrap_or_else(|| "Folder".into());
                    (
                        phosphor::FOLDER_OPEN,
                        folder_name,
                        format!("{entries_len} item{}", if entries_len == 1 { "" } else { "s" }),
                    )
                };
                icon(ctx, 12.0, 14.0, ic, 20.0, t.accent_fg());
                let tx = 40.0;
                let room = (inner_w - tx - 10.0).max(20.0);
                text(ctx, tx, 22.0, &fit(&title_s, type_size::SM, Weight::Semibold, room), type_size::SM, Weight::Semibold, t.text_primary());
                text(ctx, tx, 40.0, &fit(&sub_s, type_size::XS, Weight::Regular, room), type_size::XS, Weight::Regular, t.text_secondary());
                text(ctx, 12.0, 64.0, &fit("Press Space for Quick Look", type_size::XS, Weight::Regular, (inner_w - 24.0).max(20.0)), type_size::XS, Weight::Regular, t.text_tertiary());
                ctx.pop();
            }
        })
        .icon(phosphor::EYE);

        // ── Info tab ──
        let st_info = self.state.clone();
        let sec_gen = self.sec_general.clone();
        let sec_loc = self.sec_location.clone();
        let look_i = look;
        let sel_i = sel_entry;
        let place_i = place;
        let info_tab = InspectorTab::new("Info", move |ctx, inner_w| {
            let (name, kind, size_s, mod_s, full_path) = if let Some(e) = &sel_i {
                let kind = if e.link {
                    "Symbolic link".into()
                } else {
                    fs::kind_of(&e.name, e.dir).to_string()
                };
                let size_s = if e.dir { "—".into() } else { fs::size_text(e.size) };
                let mod_s = e.modified.map(fs::time_text).unwrap_or_else(|| "—".into());
                let fp = dir_path.as_ref().map(|d| d.join(&e.name));
                (e.name.clone(), kind, size_s, mod_s, fp)
            } else {
                let name = path_parts
                    .last()
                    .cloned()
                    .or_else(|| place_i.as_ref().map(|p| p.label.clone()))
                    .unwrap_or_else(|| "Files".into());
                (
                    name,
                    "Folder".into(),
                    format!("{entries_len} item{}", if entries_len == 1 { "" } else { "s" }),
                    "—".into(),
                    dir_path.clone(),
                )
            };

            InspectorSection::new("General", inner_w)
                .collapsible(sec_gen.clone())
                .show(ctx, |ctx| {
                    Self::meta_row(ctx, inner_w, "Name", &name);
                    Self::meta_row(ctx, inner_w, "Kind", &kind);
                    Self::meta_row(ctx, inner_w, "Size", &size_s);
                    Self::meta_row(ctx, inner_w, "Modified", &mod_s);
                });

            let place_label = place_i.as_ref().map(|p| p.label.as_str()).unwrap_or("—");
            let mut rel = String::from("/");
            rel.push_str(&path_parts.join("/"));
            if sel_i.is_some() {
                if !path_parts.is_empty() {
                    rel.push('/');
                }
                rel.push_str(&name);
            }
            let network = place_i.as_ref().is_some_and(|p| p.network);
            let read_only = place_i.as_ref().is_some_and(|p| p.read_only);
            let perms = full_path
                .as_deref()
                .map(|p| Self::permissions_text(p, network, read_only))
                .unwrap_or_else(|| if read_only { "Read-only".into() } else { "Read & write".into() });

            InspectorSection::new("Location", inner_w)
                .collapsible(sec_loc.clone())
                .show(ctx, |ctx| {
                    Self::meta_row(ctx, inner_w, "Place", place_label);
                    Self::meta_row(ctx, inner_w, "Path", &rel);
                    Self::meta_row(ctx, inner_w, "Permissions", &perms);
                });

            let can_print = look_i.as_ref().is_some_and(QuickLook::can_print);
            if one_file || can_print {
                InspectorSection::new("Actions", inner_w)
                    .show_divider(false)
                    .show(ctx, |ctx| {
                        let row = ctx.push(Node::Rect {
                            rect: Rect::new(0.0, 0.0, inner_w, 26.0),
                            fill: Color::TRANSPARENT,
                            radius: 0.0,
                        });
                        ctx.set_flex(row, FlexStyle { free: true, ..FlexStyle::default() });
                        let mut ax = 0.0;
                        if one_file {
                            let s1 = st_info.clone();
                            let b1 = Button::secondary("Open")
                                .lead(phosphor::FOLDER_OPEN)
                                .icon_size(14.0)
                                .at(ax, 1.0)
                                .height(24.0)
                                .on_click(move || with(&s1, |b| b.open_selected(false)));
                            let w1 = b1.natural_width();
                            b1.render(ctx);
                            ax += w1 + space::XS;
                        }
                        if can_print {
                            if let Some(l) = &look_i {
                                let s2 = st_info.clone();
                                let path = l.path.clone();
                                Button::secondary("Print…")
                                    .lead(phosphor::PRINTER)
                                    .icon_size(14.0)
                                    .at(ax, 1.0)
                                    .height(24.0)
                                    .on_click(move || {
                                        with(&s2, |b| b.want_look_print = Some(path.clone()))
                                    })
                                    .render(ctx);
                            }
                        }
                        ctx.pop();
                    });
            }
        })
        .icon(phosphor::INFO);

        let st_close = self.state.clone();
        let insp_close = self.inspector.clone();
        InspectorShell::new(insp_state, rect_r, vec![preview_tab, info_tab])
            .on_close(move || {
                insp_close.set_open(false);
                with(&st_close, |b| {
                    b.look = None;
                    b.want_look = None;
                });
            })
            .render(ctx);
    }

    fn manager(&self, ctx: &mut Ctx, b: &Browser, w: f32, h: f32) {
        let t = ctx.theme;
        let x0 = side_for(w);
        let slot = ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: Color::TRANSPARENT, radius: 0.0 });
        ctx.slot(slot, PRINT_SLOT);

        let compact_h = compact(h);
        let st_h = if compact_h { STATUS_BAR_COMPACT_H } else { STATUS_BAR_H };
        // A Locked stick, or another persona's, has no folder to act in.
        let open = b.dir().is_some() && b.unreadable.is_none();
        let writable = open && !b.place().is_some_and(|p| p.read_only);
        let n = b.selected.len();
        let one_file = n == 1 && b.entries.get(b.selected[0]).is_some_and(|e| !e.dir && !e.link);
        let insp_open = self.inspector.is_open() || b.look.is_some();

        // ── 1. Unified Atrium HeaderBar (38 px default / 36 px compact) ──
        let folder_title = b
            .path
            .last()
            .cloned()
            .or_else(|| b.place().map(|p| p.label.clone()))
            .unwrap_or_else(|| "Files".into());
        let (s_back, s_up, s_rel, s_nf, f_nf) = (
            self.state.clone(),
            self.state.clone(),
            self.state.clone(),
            self.state.clone(),
            self.field.clone(),
        );
        let qa = QuickAccessBar::new()
            .back(b.can_go_back(), move || with(&s_back, Browser::go_back))
            .action(
                QuickAction::new("Up", phosphor::ARROW_UP, "Up  Backspace", move || {
                    with(&s_up, Browser::up)
                })
                .enabled(!b.path.is_empty()),
            )
            .refresh(move || with(&s_rel, Browser::reload))
            .action(
                QuickAction::new(
                    "New folder",
                    phosphor::FOLDER_PLUS,
                    "New folder  Ctrl+Shift+N",
                    move || begin_edit(&s_nf, &f_nf, false),
                )
                .enabled(writable),
            );
        let view_tabs = vec![
            CapsuleTab::new("List")
                .icon(phosphor::LIST_BULLETS)
                .tooltip("List view"),
            CapsuleTab::new("Grid")
                .icon(phosphor::SQUARES_FOUR)
                .tooltip("Grid view"),
        ];
        let pal_open = self.palette.clone();
        let s_hid = self.state.clone();
        let s_insp = self.state.clone();
        let insp_tog = self.inspector.clone();
        let mut hdr = HeaderBar::new(w)
            .app_mark(AppMark::new(phosphor::FILES, "Scrinium"))
            .title(folder_title, false)
            .quick_access(qa)
            .capsule_tabs(self.view_mode.clone(), view_tabs)
            .on_command_palette(move || pal_open.open())
            .right_action(
                QuickAction::new(
                    if b.show_hidden { "Hide hidden files" } else { "Show hidden files" },
                    if b.show_hidden { phosphor::EYE } else { phosphor::EYE_SLASH },
                    if b.show_hidden {
                        "Hide hidden files  Ctrl+H"
                    } else {
                        "Show hidden files  Ctrl+H"
                    },
                    move || with(&s_hid, Browser::toggle_hidden),
                )
                .active(b.show_hidden)
                .enabled(open),
            )
            .inspector_toggle_tooltip(
                insp_open,
                "Quick Look & Info  Space / Ctrl+Alt+I",
                move || toggle_inspector(&s_insp, &insp_tog),
            );
        if compact_h {
            hdr = hdr.compact();
        }
        let hdr_h = hdr.height_px();
        hdr.render(ctx);

        let body_bottom = (h - st_h).max(hdr_h);

        // ── 2. Left Places & Servers sidebar ──
        self.sidebar(ctx, b, hdr_h, x0, body_bottom);

        // Reserve right inspector column when open (268 px at 1280×720).
        let insp_w = if insp_open { inspector_w(w - x0) } else { 0.0 };
        let main_x1 = (w - insp_w).max(x0);
        let main_w = (main_x1 - x0).max(0.0);

        // ── 3. Sleek 30 px Breadcrumb + Compact Action Icons Sub-Strip ──
        let sub_h = subbar_h();
        rect(ctx, x0, hdr_h, main_w, sub_h, t.bg_canvas(), 0.0);
        rect(ctx, x0, hdr_h + sub_h - stroke::DEFAULT, main_w, stroke::DEFAULT, t.border_default(), 0.0);

        let (s1, f1) = (self.state.clone(), self.field.clone());
        let (s2, s3, s4, s5, s6, s7) = (
            self.state.clone(),
            self.state.clone(),
            self.state.clone(),
            self.state.clone(),
            self.state.clone(),
            self.state.clone(),
        );
        let mut items = vec![
            ToolItem::new("Open", move || with(&s6, |b| b.open_selected(false)))
                .icon(phosphor::FOLDER_OPEN)
                .priority(1)
                .enabled(open && one_file),
            ToolItem::new("Open with…", move || with(&s7, |b| b.open_selected(true)))
                .icon(phosphor::SHARE_FAT)
                .priority(2)
                .enabled(open && one_file),
            ToolItem::new("Rename", move || begin_edit(&s1, &f1, true))
                .icon(phosphor::PENCIL_SIMPLE)
                .priority(1)
                .enabled(writable && n == 1),
            ToolItem::new("Copy", move || with(&s3, |b| b.copy(false)))
                .icon(phosphor::COPY)
                .priority(3)
                .enabled(open && n > 0),
            ToolItem::new("Cut", move || with(&s4, |b| b.copy(true)))
                .icon(phosphor::SCISSORS)
                .priority(2)
                .enabled(writable && n > 0),
            ToolItem::new("Paste", move || with(&s5, Browser::paste))
                .icon(phosphor::CLIPBOARD_TEXT)
                .priority(3)
                .enabled(writable && b.clip.is_some()),
            ToolItem::new("Delete", move || with(&s2, Browser::ask_delete))
                .icon(phosphor::TRASH)
                .priority(1)
                .enabled(writable && n > 0),
        ];
        // A USB stick (not a share) can be sealed for this persona
        // (tessera-encryption.md §7.1); priority 0 so it moves cleanly into More.
        if let Some(i) = b.at.filter(|_| b.place().is_some_and(|p| p.stick && !p.network)) {
            let s = self.state.clone();
            items.push(
                ToolItem::new(&b.format_words(), move || with(&s, |b| b.ask_format(i)))
                    .priority(0)
                    .enabled(b.stick_sheet.is_none()),
            );
        }
        if let Some(i) = b.at.filter(|_| b.place().is_some_and(|p| Browser::forgettable(p, &b.persona))) {
            let s = self.state.clone();
            items.push(
                ToolItem::new("Forget this stick's key…", move || with(&s, |b| b.ask_forget(i)))
                    .priority(0)
                    .enabled(b.stick_sheet.is_none()),
            );
        }
        if b.restore_persona().is_some() {
            let s = self.state.clone();
            items.push(
                ToolItem::new("Restore from backup…", move || with(&s, Browser::open_restore))
                    .priority(0)
                    .enabled(b.restore.is_none()),
            );
        }
        if let Some(i) = b.at.filter(|_| b.place().is_some_and(|p| Browser::code_removable(p, &b.persona))) {
            let s = self.state.clone();
            items.push(
                ToolItem::new("Remove recovery code…", move || with(&s, |b| b.ask_remove_code(i)))
                    .priority(0)
                    .enabled(b.stick_sheet.is_none()),
            );
        }
        // Breadcrumbs on the left of the sub-strip; compact icon toolbar on the right.
        let desired_tb_w = (items.len() as f32 * 28.0 + 16.0).min((main_w * 0.56).max(0.0));
        let crumbs_x = x0 + 12.0;
        let crumbs_end = (main_x1 - desired_tb_w - 12.0).max(crumbs_x + 48.0).min(main_x1 - 12.0);
        self.crumbs(ctx, b, crumbs_x, hdr_h + sub_h * 0.5, crumbs_end);
        let tb_x = crumbs_end + 8.0;
        let tb_w = (main_x1 - 8.0 - tb_x).max(0.0);
        if tb_w >= 28.0 {
            // Height 24 px keeps Pergola `Button::is_compact()` true (`14 pt` icons).
            let tb_h = 24.0_f32.min(sub_h - 4.0).max(16.0);
            let tb_y = hdr_h + (sub_h - tb_h) * 0.5;
            Toolbar::new(Rect::new(tb_x, tb_y, tb_w, tb_h), self.more.clone(), items).render(ctx);
        }

        let mut y = hdr_h + sub_h;

        // ── 4. Contextual Edit / Delete / Older-Copy Strips ──
        if let Some(edit) = &b.edit {
            rect(ctx, x0, y, main_w, strip_h(), t.accent_bg(), 0.0);
            let label = match edit {
                Edit::NewFolder => "New folder:".to_string(),
                Edit::Rename(n) => format!("Rename “{}” to:", fit(n, type_size::SM, Weight::Medium, 160.0)),
            };
            text(ctx, x0 + 16.0, y + strip_h() / 2.0, &label, type_size::SM, Weight::Medium, t.text_primary());
            let go = if matches!(edit, Edit::NewFolder) { "Create" } else { "Rename" };
            let buttons = 10.0 + button_w(go) + 6.0 + button_w("Cancel") + 12.0;
            let fx = x0 + 24.0 + width(&label, type_size::SM, Weight::Medium);
            let fx = fx.min(main_x1 - buttons - 120.0).max(x0 + 16.0);
            let fw = (main_x1 - fx - buttons).clamp(120.0, 320.0);
            let s = self.state.clone();
            let holder = ctx.push(Node::Rect { rect: Rect::new(fx, y + em(8.0), fw, em(32.0)), fill: Color::TRANSPARENT, radius: 0.0 });
            TextField::new(self.field.clone()).at(fx, y + em(8.0)).width(fw).on_submit(move |v| with(&s, |b| b.commit_edit(v))).render(ctx);
            ctx.pop();
            if let Some(&bg) = ctx.tree.children_of(holder).get(2) {
                ctx.autofocus(bg);
            }
            let (s, f) = (self.state.clone(), self.field.clone());
            let bx = fx + fw + 10.0;
            let bw = button(ctx, bx, y + em(8.0), go, Look::Primary, true, move || {
                let v = f.get_cloned().text().to_string();
                with(&s, |b| b.commit_edit(&v));
            });
            let s = self.state.clone();
            button(ctx, bx + bw + 6.0, y + em(8.0), "Cancel", Look::Ghost, true, move || with(&s, Browser::cancel_edit));
            y += strip_h();
        } else if let Some(names) = &b.confirm_delete {
            rect(ctx, x0, y, main_w, strip_h(), t.accent_bg(), 0.0);
            let tx = x0 + 14.0 + em(28.0);
            let room = (main_x1 - tx - 12.0 - button_w("Delete") - 6.0 - button_w("Cancel") - 12.0).max(0.0);
            let q = delete_question(names, room);
            icon(ctx, x0 + 14.0, y + em(14.0), phosphor::WARNING, 20.0, t.danger_fg());
            text(ctx, tx, y + strip_h() / 2.0, &q, type_size::SM, Weight::Medium, t.text_primary());
            let bx = (tx + 12.0 + width(&q, type_size::SM, Weight::Medium))
                .min(main_x1 - 12.0 - button_w("Delete") - 6.0 - button_w("Cancel"))
                .max(tx);
            let s = self.state.clone();
            let bw = button(ctx, bx, y + em(8.0), "Delete", Look::Danger, true, move || with(&s, Browser::delete_confirmed));
            let s = self.state.clone();
            button(ctx, bx + bw + 6.0, y + em(8.0), "Cancel", Look::Ghost, true, move || with(&s, |b| b.confirm_delete = None));
            y += strip_h();
        }

        // An older copy, open read-only (§8): it can be made current.
        if let Some(i) = b.at.filter(|_| b.place().is_some_and(|p| p.seal.older && !p.seal.locked)) {
            rect(ctx, x0, y, main_w, strip_h(), t.accent_bg(), 0.0);
            icon(ctx, x0 + 14.0, y + em(14.0), phosphor::CLOCK, 20.0, t.text_secondary());
            let tx = x0 + 14.0 + em(28.0);
            let label = "Use this copy as current…";
            let room = (main_x1 - tx - 12.0 - button_w(label) - 12.0).max(0.0);
            let q = fit("This is an older copy of this stick, open read-only", type_size::SM, Weight::Medium, room);
            text(ctx, tx, y + strip_h() / 2.0, &q, type_size::SM, Weight::Medium, t.text_primary());
            let s = self.state.clone();
            button(ctx, main_x1 - 12.0 - button_w(label), y + em(8.0), label, Look::Secondary, b.stick_sheet.is_none(), move || with(&s, |b| b.ask_about(i)));
            y += strip_h();
        }

        // ── 5. Main File View (List or Grid) + Right Quick Look / Info Inspector ──
        if let Some((i, p)) = b.at.zip(b.place()).filter(|(_, p)| !p.browsable(&b.persona)) {
            self.sealed_pane(ctx, b, i, p, x0, main_x1, y, body_bottom);
        } else if self.view_mode.get() == 1 {
            self.grid(ctx, b, x0, main_x1, y, body_bottom);
        } else {
            // Room for the Kind and Modified columns (em-sized) beside a useful name.
            self.list(ctx, b, x0, main_x1, y, body_bottom, main_x1 - x0 > em(620.0));
        }
        if insp_open && insp_w > 0.0 {
            self.inspector_pane(ctx, b, Rect::new(main_x1, hdr_h, insp_w, (body_bottom - hdr_h).max(0.0)));
        }

        // ── 6. Unified Bottom StatusBar (28 px default / 26 px compact) ──
        let (msg, is_error) = match &b.notice {
            Some(notice) => (notice.text.clone(), notice.error),
            None => {
                let items = b.entries.len();
                let mut s = format!("{items} item{}", if items == 1 { "" } else { "s" });
                if n > 0 {
                    s += &format!(", {n} selected");
                }
                (s, false)
            }
        };
        let free_text = b
            .place()
            .filter(|p| p.stick && p.size > 0)
            .map(|p| {
                format!(
                    "{} free of {}{}",
                    fs::size_text(p.free),
                    fs::size_text(p.size),
                    if p.read_only { " · read-only" } else { "" }
                )
            });
        let at_login = b
            .place()
            .filter(|p| p.network)
            .and_then(|p| b.at_login.get(&p.id).map(|on| (p.id.clone(), *on)));

        let mut bar = StatusBar::new(Rect::new(0.0, body_bottom, w, st_h));
        if compact_h {
            bar = bar.compact();
        }
        if is_error {
            bar = bar.left_slot(move |ctx, r| {
                let st = TextStyle {
                    family: font::SANS.into(),
                    size: type_size::XS,
                    weight: Weight::Medium,
                    color: ctx.theme.danger_fg(),
                };
                let disp = truncate_to_width(&msg, &st, r.w());
                if !disp.is_empty() {
                    let m = Node::measure_text(&disp, &st);
                    ctx.add(Node::Text {
                        rect: Rect::new(r.x(), r.y() + (r.h() - m.h) / 2.0, m.w.min(r.w()), m.h),
                        content: disp,
                        style: st,
                    });
                }
            });
        } else {
            bar = bar.status_text(msg);
        }
        if let Some((part, on)) = at_login {
            let s = self.state.clone();
            bar = bar.toggle(StatusToggle::new(
                "Connect at login",
                phosphor::PLUGS_CONNECTED,
                if on {
                    "Connect at login: On"
                } else {
                    "Connect at login: Off"
                },
                on,
                move || with(&s, |b| b.want_at_login = Some((part.clone(), !on))),
            ));
            bar = bar.right_text("Connect at login");
            if let Some(free) = free_text {
                let st_measure = TextStyle {
                    family: font::SANS.into(),
                    size: type_size::XS,
                    weight: Weight::Regular,
                    color: Color::TRANSPARENT,
                };
                let fw = Node::measure_text(&free, &st_measure).w.ceil() + 12.0;
                bar = bar.right_slot(fw, move |ctx, r| {
                    let st = TextStyle {
                        family: font::SANS.into(),
                        size: type_size::XS,
                        weight: Weight::Regular,
                        color: ctx.theme.text_tertiary(),
                    };
                    let m = Node::measure_text(&free, &st);
                    ctx.add(Node::Text {
                        rect: Rect::new(r.x() + (r.w() - m.w).max(0.0), r.y() + (r.h() - m.h) / 2.0, m.w.min(r.w()), m.h),
                        content: free.clone(),
                        style: st,
                    });
                });
            }
        } else if let Some(free) = free_text {
            bar = bar.right_text(free);
        }
        bar.render(ctx);
    }

    fn picker(&self, ctx: &mut Ctx, b: &Browser, w: f32, h: f32) {
        let t = ctx.theme;
        let Mode::Picker { filter, app } = &b.mode else { return };
        // The heading: what is asked, and for whom.
        rect(ctx, 0.0, 0.0, w, pick_title_h(), t.bg_surface(), 0.0);
        rect(ctx, 0.0, pick_title_h() - 1.0, w, 1.0, t.border_default(), 0.0);
        let title = if !filter.title.is_empty() {
            filter.title.clone()
        } else {
            match (filter.kind, filter.multiple) {
                (Kind::Folder, _) => "Choose a folder".into(),
                (Kind::File | Kind::Workbook, true) => "Choose files".into(),
                (Kind::File | Kind::Workbook, false) => "Choose a file".into(),
                (Kind::Save, _) => format!("Save “{}”", filter.name),
                (Kind::NewFolder, _) => format!("Make the folder “{}”", filter.name),
            }
        };
        // Two lines in em, so they stay apart as the text grows.
        icon(ctx, 16.0, em(16.0), phosphor::FOLDER_OPEN, 20.0, t.accent_fg());
        let tx = 16.0 + em(30.0);
        text(ctx, tx, em(18.0), &fit(&title, type_size::MD, Weight::Semibold, w - tx - 24.0), type_size::MD, Weight::Semibold, t.text_primary());
        let who = match filter.kind {
            Kind::Save if filter.origin.is_empty() => format!("a new file from {app}"),
            Kind::Save => format!("a new file from {app} ({})", filter.origin),
            Kind::NewFolder if filter.origin.is_empty() => format!("a new folder that {app} fills"),
            Kind::NewFolder => format!("a new folder that {app} fills ({})", filter.origin),
            _ if filter.write => format!("for {app}, which may change it"),
            _ => format!("for {app}, to read"),
        };
        text(ctx, tx, em(37.0), &fit(&who, type_size::XS, Weight::Regular, w - tx - 24.0), type_size::XS, Weight::Regular, t.text_tertiary());

        let foot = h - pick_foot_h();
        let x0 = pick_side_for(w);
        self.sidebar(ctx, b, pick_title_h(), x0, foot);
        // The path row: up, then the path after the (em-sized) button.
        let py = pick_title_h();
        let s = self.state.clone();
        icon_button(ctx, x0 + 8.0, py + em(6.0), phosphor::ARROW_UP, !b.path.is_empty(), "Up", move || with(&s, Browser::up));
        self.crumbs(ctx, b, x0 + 18.0 + em(28.0), py + pick_path_h() / 2.0, w - 12.0);
        rect(ctx, x0, py + pick_path_h() - 1.0, w - x0, 1.0, t.border_default(), 0.0);
        self.list(ctx, b, x0, w, py + pick_path_h(), foot, false);

        // The answer.
        rect(ctx, 0.0, foot, w, pick_foot_h(), t.bg_surface(), 0.0);
        rect(ctx, 0.0, foot, w, 1.0, t.border_default(), 0.0);
        let pick = b.pick();
        let go = match filter.kind {
            Kind::File | Kind::Workbook => "Open",
            Kind::Folder => "Choose folder",
            Kind::Save => "Save",
            Kind::NewFolder => "Make folder",
        };
        // As wide as `button` draws them (their padding is em too).
        let (gw, cw) = (button_w(go), button_w("Cancel"));
        let by = foot + ((pick_foot_h() - em(32.0)) / 2.0).max(0.0);
        let s = self.state.clone();
        button(ctx, w - 16.0 - gw, by, go, Look::Primary, pick.is_ok() && b.outcome.is_none(), move || with(&s, Browser::choose));
        let s = self.state.clone();
        button(ctx, w - 24.0 - gw - cw, by, "Cancel", Look::Secondary, b.outcome.is_none(), move || with(&s, Browser::cancel));
        let (msg, color) = match (&b.notice, &pick, &b.outcome) {
            (_, _, Some(Outcome::Cancelled)) => ("Cancelled".to_string(), t.text_secondary()),
            (_, _, Some(_)) => ("Handing it over…".to_string(), t.text_secondary()),
            (Some(n), _, _) if n.error => (n.text.clone(), t.danger_fg()),
            (_, Ok(Outcome::Workbook { name, .. }), _) => (format!("“{name}”"), t.text_primary()),
            (_, Ok(Outcome::Files(f)), _) if f.len() == 1 => (format!("“{}”", f[0].0), t.text_primary()),
            (_, Ok(Outcome::Files(f)), _) => (format!("{} files", f.len()), t.text_primary()),
            (_, Ok(Outcome::Folder { name, .. }), _) => (format!("The folder “{name}”"), t.text_primary()),
            (_, Ok(Outcome::Save { dir, name, .. } | Outcome::NewFolder { dir, name, .. }), _) => {
                let into = dir.file_name().and_then(|n| n.to_str()).map_or_else(|| "here".to_string(), |d| format!("in “{d}”"));
                (format!("“{name}” {into}"), t.text_primary())
            }
            (_, Err(e), _) => (e.clone(), t.text_tertiary()),
            (_, Ok(Outcome::Cancelled | Outcome::Remove | Outcome::WorkbookVersion { .. } | Outcome::RecentWorkbook { .. }), _) => (String::new(), t.text_tertiary()),
        };
        text(ctx, 16.0, foot + pick_foot_h() / 2.0, &fit(&msg, type_size::SM, Weight::Regular, w - 56.0 - gw - cw), type_size::SM, Weight::Regular, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::Place;
    use pergola::App;
    use std::sync::atomic::AtomicBool;

    fn place(d: &std::path::Path) -> Place {
        Place { id: "da0s1".into(), label: "16 GB stick".into(), root: d.to_path_buf(), stick: true, read_only: false, size: 16_000_000_000, free: 9_000_000_000, network: false, offline: false, seal: Default::default() }
    }

    fn texts(app: &App<ScriniumView>) -> Vec<String> {
        let tree = app.tree();
        let mut out = Vec::new();
        let mut stack: Vec<_> = tree.roots().collect();
        while let Some(id) = stack.pop() {
            if let Some(Node::Text { content, .. }) = tree.get(id) {
                out.push(content.clone());
            }
            stack.extend(tree.children_of(id).iter().copied());
        }
        out
    }

    fn app_for(b: Browser, size: (f32, f32)) -> (App<ScriniumView>, Mutable<Browser>) {
        let dirty = Arc::new(AtomicBool::new(true));
        let state = Mutable::with_dirty(b, dirty.clone());
        let v = ScriniumView::new(state.clone(), Mutable::with_dirty(TextEdit::new(""), dirty.clone()), Mutable::with_dirty(ScrollState::default(), dirty.clone()), Mutable::with_dirty(size, dirty.clone()));
        let mut app = App::new_with_flag(v, dirty);
        app.tick();
        (app, state)
    }

    #[test]
    fn the_manager_shows_places_path_rows_and_status() {
        let d = std::env::temp_dir().join(format!("scrinium-view-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("Docs")).unwrap();
        std::fs::write(d.join("hello.txt"), "hello").unwrap();
        let mut b = Browser::new(Mode::Manager);
        b.set_places(vec![place(&d)]);
        let (mut app, state) = app_for(b, (960.0, 600.0));
        let tx = texts(&app);
        for want in [
            "Places",
            "16 GB stick",
            "Docs",
            "hello.txt",
            "5 bytes",
            "2 items",
            "9.0 GB free of 16 GB",
            "List",
            "Grid",
            "Search…",
        ] {
            assert!(tx.iter().any(|t| t == want), "{want} in {tx:?}");
        }
        // New folder (HeaderBar QuickAccess) and Paste (sub-strip Toolbar) are crisp Phosphor icons.
        assert!(tx.iter().any(|t| *t == phosphor::FOLDER_PLUS.to_string()), "New folder icon in {tx:?}");
        assert!(tx.iter().any(|t| *t == phosphor::CLIPBOARD_TEXT.to_string()), "Paste icon in {tx:?}");
        with(&state, |b| {
            b.press(1, Mods::default(), 0.0);
            b.ask_delete();
        });
        app.tick();
        let tx = texts(&app);
        assert!(tx.iter().any(|t| t.starts_with("Delete “hello.txt”?")), "{tx:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A short window puts the actions on the path's row, so the list
    /// keeps its rows; a narrow one gives the places less of its width.
    #[test]
    fn a_short_window_shares_the_path_row_with_the_actions() {
        let d = std::env::temp_dir().join(format!("scrinium-view-short-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("hello.txt"), "hello").unwrap();
        let mut b = Browser::new(Mode::Manager);
        b.set_places(vec![place(&d)]);
        assert!(!compact(600.0) && compact(240.0));
        let (app, _) = app_for(b.clone(), (960.0, 240.0));
        let tree = app.tree();
        let at = |want: &str| tree.iter().find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == want => Some(*rect),
            _ => None,
        });
        let row = at("hello.txt").expect("a file row shows");
        assert!(row.y() + row.h() <= 240.0 - STATUS_BAR_COMPACT_H, "{row:?} above the status line");
        let paste = at(&phosphor::CLIPBOARD_TEXT.to_string()).expect("an action icon on the path's row");
        assert!(
            paste.y() >= HEADER_BAR_COMPACT_H && paste.y() + paste.h() <= HEADER_BAR_COMPACT_H + subbar_h() + 1.0,
            "{paste:?} on sleek sub-strip"
        );
        assert!(side_for(480.0) < side_w() && side_for(1600.0) == side_w());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// In a narrow window the delete question gives way and both its
    /// buttons stay inside the window.
    #[test]
    fn a_narrow_window_keeps_the_delete_buttons_inside() {
        let d = std::env::temp_dir().join(format!("scrinium-view-narrow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a rather long name for a quarterly report draft.txt"), "x").unwrap();
        let mut b = Browser::new(Mode::Manager);
        b.set_places(vec![place(&d)]);
        for w in [960.0, 640.0, 520.0] {
            let (mut app, state) = app_for(b.clone(), (w, 600.0));
            with(&state, |b| {
                b.press(0, Mods::default(), 0.0);
                b.ask_delete();
            });
            app.tick();
            let tree = app.tree();
            let ends: Vec<(String, f32)> = tree.iter().filter_map(|(_, n)| match n {
                Node::Text { content, rect, .. } if content == "Delete" || content == "Cancel" || content.starts_with("Delete “") => Some((content.clone(), rect.x() + rect.w())),
                _ => None,
            }).collect();
            assert!(ends.iter().any(|(c, _)| c == "Cancel"), "at {w}: {ends:?}");
            for (c, end) in &ends {
                assert!(*end <= w, "at {w}: {c:?} ends at {end}");
            }
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_share_without_its_server_says_so() {
        let d = std::env::temp_dir().join(format!("scrinium-view-off-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let mut b = Browser::new(Mode::Manager);
        let share = Place { id: "share-63000".into(), label: "files on nas".into(), network: true, offline: true, ..place(&d) };
        b.set_places(vec![share]);
        b.at_login.insert("share-63000".into(), true);
        let (app, _) = app_for(b, (960.0, 600.0));
        let tx = texts(&app);
        assert!(tx.iter().any(|t| t == "Reconnecting…"), "{tx:?}");
        assert!(tx.iter().any(|t| t == "Connect at login"), "{tx:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_locked_stick_shows_what_it_is_and_its_actions() {
        use crate::browser::{Seal, StickAsk};
        let d = std::env::temp_dir().join(format!("scrinium-view-locked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("secret.txt"), "x").unwrap();
        let mut b = Browser::new(Mode::Manager);
        let locked = Place { seal: Seal { locked: true, recovery: true, ..Default::default() }, ..place(&d) };
        let work = Place { id: "da1s1".into(), label: "8 GB stick".into(), seal: Seal { persona: "work".into(), ..Default::default() }, ..place(&d) };
        b.set_places(vec![locked, work]);
        let (mut app, state) = app_for(b, (960.0, 600.0));
        let tx = texts(&app);
        for want in ["Locked", "Encrypted stick from another machine or persona", "Enter recovery code…", "Erase and format…", "Work · 9.0 GB free"] {
            assert!(tx.iter().any(|t| t == want), "{want}: {tx:?}");
        }
        assert!(!tx.iter().any(|t| t == "secret.txt"), "nothing on it is listed");
        // Another persona's stick: shown, not opened.
        with(&state, |b| b.open_place(1));
        app.tick();
        let tx = texts(&app);
        assert!(tx.iter().any(|t| t == "This is a Work stick"), "{tx:?}");
        assert!(!tx.iter().any(|t| t == "secret.txt"));
        // The recovery sheet holds Arca's field, not a text field of ours.
        with(&state, |b| {
            b.open_place(0);
            b.ask_about(0);
            b.ask_recovery();
        });
        app.tick();
        assert!(matches!(state.get_cloned().stick_sheet.map(|s| s.ask), Some(StickAsk::Recovery { keep: true })));
        let tx = texts(&app);
        assert!(tx.iter().any(|t| t == "Type it into Arca's field: Scrinium never sees it."), "{tx:?}");
        // Under the sheet the pane keeps only its lock: its heading would show past the sheet.
        assert!(!tx.iter().any(|t| t.starts_with("Encrypted stick from another")), "{tx:?}");
        // Format: what will be erased, in this persona's words.
        with(&state, |b| {
            b.stick_sheet = None;
            b.persona = "work".into();
            b.ask_format(0);
        });
        app.tick();
        let tx = texts(&app);
        assert!(tx.iter().any(|t| t == "Make “16 GB stick” a Work stick?"), "{tx:?}");
        assert!(tx.iter().any(|t| t == "Everything on it now will be erased."), "{tx:?}");
        // The code made with it: shown once, whole.
        with(&state, |b| {
            b.toggle_recovery();
            b.confirm_stick(None);
            b.media_done(Ok("da0s1 is now work's sealed stick; recovery code ABCDE-FGHJK-LMNPQ-RSTVW-XYZ23-45679".into()));
        });
        app.tick();
        let tx = texts(&app);
        assert!(tx.iter().any(|t| t == "ABCDE-FGHJK-LMNPQ-RSTVW-XYZ23-45679"), "{tx:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_older_copy_offers_to_open_then_to_become_current() {
        use crate::browser::Seal;
        let d = std::env::temp_dir().join(format!("scrinium-view-older-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("old.txt"), "x").unwrap();
        let mut b = Browser::new(Mode::Manager);
        b.set_places(vec![Place { seal: Seal { persona: "personal".into(), locked: true, older: true, ..Default::default() }, ..place(&d) }]);
        let (mut app, state) = app_for(b, (960.0, 600.0));
        let tx = texts(&app);
        assert!(tx.iter().any(|t| t == "Open read-only…"), "{tx:?}");
        assert!(tx.iter().any(|t| t == "Older copy · Locked"), "{tx:?}");
        // Opened: read-only, listed, with the way to make it current.
        with(&state, |b| b.set_places(vec![Place { read_only: true, seal: Seal { persona: "personal".into(), older: true, ..Default::default() }, ..place(&d) }]));
        app.tick();
        let tx = texts(&app);
        assert!(tx.iter().any(|t| t == "old.txt"), "{tx:?}");
        assert!(tx.iter().any(|t| t == "Use this copy as current…"), "{tx:?}");
        assert!(tx.iter().any(|t| t == "Older copy"), "{tx:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Moving the cursor with keys scrolls its row whole into the list.
    #[test]
    fn the_cursor_row_is_scrolled_whole_into_view() {
        let d = std::env::temp_dir().join(format!("scrinium-view-reveal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for i in 0..20 {
            std::fs::write(d.join(format!("f{i:02}.txt")), "x").unwrap();
        }
        let mut b = Browser::new(Mode::Picker { filter: limen::picker::Filter::file(), app: "org.example.notes".into() });
        b.set_places(vec![place(&d)]);
        let h = pick_title_h() + pick_path_h() + header_h() + 1.5 * row_h() + pick_foot_h();
        let lh = (1.5 * row_h()) as f64;
        let dirty = Arc::new(AtomicBool::new(true));
        let state = Mutable::with_dirty(b, dirty.clone());
        let scroll = Mutable::with_dirty(ScrollState::default(), dirty.clone());
        let v = ScriniumView::new(state.clone(), Mutable::with_dirty(TextEdit::new(""), dirty.clone()), scroll.clone(), Mutable::with_dirty((640.0, h), dirty.clone()));
        let mut app = App::new_with_flag(v, dirty);
        app.tick();
        for _ in 0..6 {
            with(&state, |b| b.step(1, false));
            app.tick();
            let cur = state.get_cloned().cursor.unwrap() as f64;
            let y = scroll.get().physics.y;
            let (top, bottom) = (cur * row_h() as f64, (cur + 1.0) * row_h() as f64);
            assert!(top >= y - 0.5 && bottom <= y + lh + 0.5, "row {cur} ({top}..{bottom}) in view {y}..{}", y + lh);
        }
        assert!(scroll.get().physics.y > 0.0, "it scrolled");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_picker_says_what_and_for_whom() {
        let d = std::env::temp_dir().join(format!("scrinium-view-pick-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("hello.txt"), "hello").unwrap();
        let f = limen::picker::Filter { title: "Open a note".into(), ..limen::picker::Filter::file() };
        let mut b = Browser::new(Mode::Picker { filter: f, app: "org.example.notes".into() });
        b.set_places(vec![place(&d)]);
        let (mut app, state) = app_for(b, (640.0, 420.0));
        let tx = texts(&app);
        for want in ["Open a note", "for org.example.notes, to read", "Open", "Cancel", "Select a file"] {
            assert!(tx.iter().any(|t| t == want), "{want} in {tx:?}");
        }
        assert!(!tx.iter().any(|t| t == "New folder"), "a picker changes nothing");
        // It states a minimum for frescod to grow its sheet to, inside
        // the catalogue's 640 x 440 at text size 100.
        let m = app.tree().min_size().expect("the picker states its minimum");
        assert!(m.w <= 640.0 && m.h <= 440.0 && m.w >= 500.0, "{m:?}");
        with(&state, |b| b.press(0, Mods::default(), 0.0));
        app.tick();
        assert!(texts(&app).iter().any(|t| t == "“hello.txt”"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn keys() {
        let d = std::env::temp_dir().join(format!("scrinium-view-keys-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("A")).unwrap();
        std::fs::write(d.join("b.txt"), "b").unwrap();
        let mut b = Browser::new(Mode::Manager);
        b.set_places(vec![place(&d)]);
        let state = Mutable::new(b);
        let field = Mutable::new(TextEdit::new(""));
        let k = |key: Key, chars: &str, ctrl: bool, shift: bool| Event::Key {
            kind: KeyEventKind::Down,
            key,
            modifiers: pergola::Modifiers { ctrl, shift, ..Default::default() },
            chars: chars.into(),
        };
        assert!(on_key(&state, &field, &k(Key::Down, "", false, false)));
        assert_eq!(state.get_cloned().selected, [0]);
        assert!(on_key(&state, &field, &k(Key::Enter, "", false, false)));
        assert_eq!(state.get_cloned().path, ["A"]);
        assert!(on_key(&state, &field, &k(Key::Backspace, "", false, false)));
        assert!(state.get_cloned().path.is_empty());
        assert!(on_key(&state, &field, &k(Key::Char, "N", true, true)));
        assert_eq!(state.get_cloned().edit, Some(Edit::NewFolder));
        assert_eq!(field.get_cloned().text(), "New folder");
        assert!(!on_key(&state, &field, &k(Key::Char, "a", false, false)), "typing goes to the field");
        assert!(on_key(&state, &field, &k(Key::Escape, "", false, false)));
        assert_eq!(state.get_cloned().edit, None);
        let _ = std::fs::remove_dir_all(&d);
    }

    // ── Atrium Signature Chrome Tests ───────────────────────────────────────

    fn approx_color(a: Color, b: Color) -> bool {
        (a.r - b.r).abs() < 0.005
            && (a.g - b.g).abs() < 0.005
            && (a.b - b.b).abs() < 0.005
            && (a.a - b.a).abs() < 0.005
    }

    fn count_accent_fill(tree: &pergola::node::NodeTree, theme: pergola::theme::Semantic) -> usize {
        let accent = theme.accent_fill();
        tree.iter()
            .filter(|(_, n)| match n {
                Node::Rect { fill, rect, .. } => {
                    rect.w() > 0.0 && rect.h() > 0.0 && approx_color(*fill, accent)
                }
                _ => false,
            })
            .count()
    }

    fn assert_chrome_atlas_budget(tree: &pergola::node::NodeTree, ctx_label: &str) {
        use std::collections::BTreeSet;
        let mut pages: BTreeSet<(String, i32)> = BTreeSet::new();
        for (_, node) in tree.iter() {
            if let Node::Text { style, content, .. } = node {
                let sz_q = (style.size * 10.0).round() as i32;
                match style.family.as_str() {
                    font::ICONS => {
                        assert!(
                            matches!(sz_q, 140 | 160 | 200),
                            "{ctx_label}: ICONS {content:?} uses unpinned size {}",
                            style.size
                        );
                    }
                    font::SANS => {
                        assert!(
                            matches!(sz_q, 110 | 130 | 150),
                            "{ctx_label}: SANS {content:?} uses unpinned size {}",
                            style.size
                        );
                    }
                    font::MONO => {
                        assert_eq!(
                            sz_q, 130,
                            "{ctx_label}: MONO {content:?} uses unpinned size {}",
                            style.size
                        );
                    }
                    other => panic!("{ctx_label}: unexpected font family {other:?}"),
                }
                pages.insert((style.family.clone(), sz_q));
            }
        }
        assert!(
            pages.len() <= 7,
            "{ctx_label}: exceeded 7 font atlas pages: {pages:?}"
        );
    }

    fn click_at(app: &mut App<ScriniumView>, x: f32, y: f32) {
        let at = pergola::geom::Point::new(x, y);
        app.handle_event(Event::PointerDown { at });
        app.handle_event(Event::PointerUp { at });
        app.tick();
    }

    fn app_with_chrome(
        b: Browser,
        size: (f32, f32),
    ) -> (App<ScriniumView>, Mutable<Browser>, Mutable<TextEdit>, ScriniumChrome, Arc<AtomicBool>) {
        let dirty = Arc::new(AtomicBool::new(true));
        let state = Mutable::with_dirty(b, dirty.clone());
        let field = Mutable::with_dirty(TextEdit::new(""), dirty.clone());
        let scroll = Mutable::with_dirty(ScrollState::default(), dirty.clone());
        let size_m = Mutable::with_dirty(size, dirty.clone());
        let v = ScriniumView::new(state.clone(), field.clone(), scroll, size_m);
        let chrome = v.chrome();
        let mut app = App::new_with_flag(v, dirty.clone());
        app.set_viewport(pergola::geom::Size::new(size.0, size.1));
        app.tick();
        (app, state, field, chrome, dirty)
    }

    fn text_rect(app: &App<ScriniumView>, s: &str) -> Option<pergola::geom::Rect> {
        app.tree().iter().find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == s => Some(*rect),
            _ => None,
        })
    }

    #[test]
    fn restore_sheet_lists_the_places_persona_and_restores_once_with_one_cta() {
        use crate::restore::{Got, Want};
        use horreum::wire::{DiskStatus, FolderStatus, PersonaStatus, Version};
        let d = std::env::temp_dir().join(format!("scrinium-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let mut b = Browser::new(Mode::Manager);
        // A stick takes no restore; the person's Documents does.
        b.set_places(vec![place(&d), Place { id: "home:documents".into(), label: "Documents".into(), stick: false, ..place(&d) }]);
        b.open_place(0);
        assert!(b.restore_persona().is_none(), "not onto a stick");
        assert!(!palette_entries(&b).iter().any(|e| e.label.contains("Restore")));
        b.open_place(1);
        assert_eq!(b.restore_persona(), Some(None));
        assert!(palette_entries(&b).iter().any(|e| e.label == "Restore from Backup…"));
        b.open_restore();
        let r = b.restore.as_mut().unwrap();
        assert_eq!(r.take_wants(), vec![Want::Status]);
        let v = |g: u64| Version { generation: g, time_ns: g * 1_000_000_000_000 };
        let ps = |persona: Option<&str>, f: u64| PersonaStatus { persona: persona.map(str::to_string), adopted: Some(true), folders: vec![FolderStatus { folder: f, name: Some(format!("Papers {f}")), newest: Some(v(9)) }], error: None, next_ns: None, restore_pending: false, restorable: Vec::new(), left: Vec::new() };
        r.apply(Got::Status(Ok(vec![DiskStatus { disk: "aa".into(), part: "da1".into(), read_only: false, bytes: 0, free: 0, passwords: None, personas: vec![ps(None, 3), ps(Some("work"), 4)] }])));
        let (mut app, state, _, _, _) = app_with_chrome(b, (1280.0, 720.0));
        let tx = texts(&app);
        assert!(tx.iter().any(|t| t == "Papers 3"), "{tx:?}");
        assert!(!tx.iter().any(|t| t == "Papers 4"), "another persona's folder");
        assert!(count_accent_fill(app.tree(), pergola::theme::Semantic::LIGHT) <= 1);
        let at = text_rect(&app, "Papers 3").unwrap();
        click_at(&mut app, at.x() + 4.0, at.y() + at.h() * 0.5);
        let wants = with_restore(&state);
        assert_eq!(wants, vec![Want::List { disk: "aa".into(), persona: None, folder: 3 }]);
        with(&state, |b| b.restore.as_mut().unwrap().apply(Got::Versions("aa".into(), 3, Ok(vec![v(2), v(9)]))));
        app.tick();
        assert!(count_accent_fill(app.tree(), pergola::theme::Semantic::LIGHT) <= 1, "Restore is the one CTA");
        let at = text_rect(&app, "Restore…").expect("Restore button");
        click_at(&mut app, at.x() + 2.0, at.y() + at.h() * 0.5);
        click_at(&mut app, at.x() + 2.0, at.y() + at.h() * 0.5);
        let wants = with_restore(&state);
        assert_eq!(wants, vec![Want::Restore { disk: "aa".into(), persona: None, folder: 3, generation: 9, name: "Papers 3 (restored)".into(), dir: d.clone() }], "once, the newest");
        // Escape doesn't close it while it runs: it cancels.
        with(&state, Browser::close_restore);
        assert!(state.get_cloned().restore.is_some());
        let at = text_rect(&app, "Cancel").expect("Cancel while it runs");
        click_at(&mut app, at.x() + 2.0, at.y() + at.h() * 0.5);
        assert_eq!(with_restore(&state), vec![Want::Cancel]);
        with(&state, |b| b.restore.as_mut().unwrap().apply(Got::Restored(Ok("Restored into “Papers 3 (restored)”.".into()))));
        with(&state, Browser::close_restore);
        assert!(state.get_cloned().restore.is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    fn with_restore(state: &Mutable<Browser>) -> Vec<crate::restore::Want> {
        let mut out = Vec::new();
        with(state, |b| out = b.restore.as_mut().map(|r| r.take_wants()).unwrap_or_default());
        out
    }

    #[test]
    fn header_bar_and_capsule_tabs_zero_overlap_op_budget_atlas_and_zero_accent_fill() {
        use atrium_chrome::{APP_MARK_RADIUS, APP_MARK_SIZE, CAPSULE_H};
        use pergola::theme::Semantic;

        let d = std::env::temp_dir().join(format!("scrinium-chrome-hdr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("Projects")).unwrap();
        std::fs::write(d.join("readme.md"), "# Atrium Files\nHello").unwrap();
        std::fs::write(d.join("report.pdf"), "%PDF-1.7\n").unwrap();

        let mut b = Browser::new(Mode::Manager);
        b.set_places(vec![place(&d)]);

        for &(w, h) in &[(1280.0_f32, 720.0_f32), (960.0, 600.0), (640.0, 440.0)] {
            for &theme in &[Semantic::LIGHT, Semantic::DARK] {
                let (mut app, _, _, _, _) = app_with_chrome(b.clone(), (w, h));
                app.set_theme(theme);
                app.tick();

                let ops = app.tree().len();
                assert!(
                    ops < 600,
                    "At {w}×{h}, persistent manager chrome emitted {ops} ops (budget < 600)"
                );
                assert_chrome_atlas_budget(app.tree(), &format!("Manager {w}×{h}"));
                assert_eq!(
                    count_accent_fill(app.tree(), theme),
                    0,
                    "Default Manager chrome at {w}×{h} must have 0 solid accent_fill nodes"
                );

                // Verify AppMark 22×22 emblem
                let mark = app
                    .tree()
                    .iter()
                    .find_map(|(_, n)| match n {
                        Node::Rect { rect, fill, radius: r }
                            if (rect.w() - APP_MARK_SIZE).abs() < 0.5
                                && (rect.h() - APP_MARK_SIZE).abs() < 0.5
                                && (*r - APP_MARK_RADIUS).abs() < 0.1
                                && approx_color(*fill, theme.brand_border()) =>
                        {
                            Some(*rect)
                        }
                        _ => None,
                    })
                    .expect("AppMark 22×22 rect");

                // Verify Stone Capsule track (List | Grid) — distinguish from Search… pill (104 px)
                // by matching the track rect that encloses the "List" tab label.
                let list_lbl_r = app
                    .tree()
                    .iter()
                    .find_map(|(_, n)| match n {
                        Node::Text { content, rect, .. } if content == "List" && rect.y() < HEADER_BAR_H => {
                            Some(*rect)
                        }
                        _ => None,
                    })
                    .expect("CapsuleTabs 'List' label");
                let capsule = app
                    .tree()
                    .iter()
                    .find_map(|(_, n)| match n {
                        Node::Rect { rect, fill, radius: r }
                            if (rect.h() - CAPSULE_H).abs() < 0.5
                                && rect.y() < HEADER_BAR_H
                                && (*r - radius::SM).abs() < 0.1
                                && approx_color(*fill, theme.border_default())
                                && list_lbl_r.x() >= rect.x()
                                && list_lbl_r.x() + list_lbl_r.w() <= rect.x() + rect.w() =>
                        {
                            Some(*rect)
                        }
                        _ => None,
                    })
                    .expect("HeaderBar CapsuleTabs track");

                let cap_center = capsule.x() + capsule.w() * 0.5;
                if w >= 960.0 {
                    assert!(
                        (cap_center - w * 0.5).abs() <= 1.5,
                        "At {w}×{h}, CapsuleTabs center {cap_center} must be centered at {}",
                        w * 0.5
                    );
                }

                // Verify ZERO horizontal overlap inside HeaderBar (y < HEADER_BAR_H)
                let mut left_max = mark.x() + mark.w();
                let mut right_min = w;
                for (_, n) in app.tree().iter() {
                    let nr = match n {
                        Node::Rect { rect, fill, .. } if fill.a > 0.001 => *rect,
                        Node::Text { rect, style, .. } if style.color.a > 0.001 => *rect,
                        _ => continue,
                    };
                    if nr.y() >= HEADER_BAR_H - 0.5 || nr.w() >= w - 1.0 {
                        continue;
                    }
                    if nr.x() >= capsule.x() - 0.5 && nr.x() + nr.w() <= capsule.x() + capsule.w() + 0.5 {
                        continue;
                    }
                    let mid = nr.x() + nr.w() * 0.5;
                    if mid < cap_center {
                        left_max = left_max.max(nr.x() + nr.w());
                    } else {
                        right_min = right_min.min(nr.x());
                    }
                }
                assert!(
                    left_max + 7.5 <= capsule.x(),
                    "At {w}×{h}, left header cluster ({left_max}) overlapped CapsuleTabs ({})",
                    capsule.x()
                );
                assert!(
                    capsule.x() + capsule.w() + 7.5 <= right_min,
                    "At {w}×{h}, CapsuleTabs right ({}) overlapped right cluster ({right_min})",
                    capsule.x() + capsule.w()
                );
            }
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn dirty_flag_wired_for_every_chrome_mutable() {
        use std::sync::atomic::Ordering;
        let b = Browser::new(Mode::Manager);
        let (mut app, _, _, chrome, dirty) = app_with_chrome(b, (1280.0, 720.0));
        app.tick();
        dirty.store(false, Ordering::SeqCst);

        chrome.view_mode.set(1);
        assert!(dirty.swap(false, Ordering::SeqCst), "view_mode must trip dirty");

        chrome.inspector.set_open(true);
        assert!(dirty.swap(false, Ordering::SeqCst), "inspector.open must trip dirty");

        chrome.inspector.select_tab(1);
        assert!(dirty.swap(false, Ordering::SeqCst), "inspector.active_tab/scroll must trip dirty");

        chrome.palette.open();
        assert!(dirty.swap(false, Ordering::SeqCst), "palette.open/query/selected must trip dirty");

        chrome.palette.selected.set(1);
        assert!(dirty.swap(false, Ordering::SeqCst), "palette.selected must trip dirty");

        chrome.palette.query.set(TextEdit::new("grid"));
        assert!(dirty.swap(false, Ordering::SeqCst), "palette.query must trip dirty");
    }

    #[test]
    fn command_palette_opens_on_ctrl_shift_p_and_ctrl_k_and_routes_before_textfield() {
        let d = std::env::temp_dir().join(format!("scrinium-chrome-pal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("Alpha")).unwrap();
        std::fs::write(d.join("beta.txt"), "hi").unwrap();
        let mut b = Browser::new(Mode::Manager);
        b.set_places(vec![place(&d)]);
        let (mut app, state, field, chrome, _) = app_with_chrome(b, (1280.0, 720.0));

        let key_ev = |key: Key, chars: &str, ctrl: bool, shift: bool| Event::Key {
            kind: KeyEventKind::Down,
            key,
            modifiers: pergola::Modifiers { ctrl, shift, ..Default::default() },
            chars: chars.into(),
        };

        // Ctrl+Shift+P opens Command Palette.
        assert!(take_key_chrome(&state, &field, &chrome, &key_ev(Key::Char, "p", true, true)));
        assert!(chrome.palette.is_open());
        app.tick();
        assert!(texts(&app).iter().any(|t| t == "Switch to Grid View"));

        // Down navigates palette without moving file list cursor.
        let before_cursor = state.get_cloned().cursor;
        assert!(take_key_chrome(&state, &field, &chrome, &key_ev(Key::Down, "", false, false)));
        assert_eq!(chrome.palette.selected.get(), 1);
        assert_eq!(state.get_cloned().cursor, before_cursor);

        // Esc closes palette cleanly.
        assert!(take_key_chrome(&state, &field, &chrome, &key_ev(Key::Escape, "", false, false)));
        assert!(!chrome.palette.is_open());

        // Ctrl+K also opens Command Palette, filter for "grid", Enter executes Switch to Grid View.
        assert!(take_key_chrome(&state, &field, &chrome, &key_ev(Key::Char, "k", true, false)));
        assert!(chrome.palette.is_open());
        chrome.palette.query.set(TextEdit::new("grid"));
        chrome.palette.selected.set(0);
        assert!(take_key_chrome(&state, &field, &chrome, &key_ev(Key::Enter, "", false, false)));
        assert!(!chrome.palette.is_open());
        assert_eq!(chrome.view_mode.get(), 1, "Grid view activated from Command Palette");

        app.tick();
        assert!(texts(&app).iter().any(|t| t == "Alpha"), "Grid view renders folder tile");
        assert!(texts(&app).iter().any(|t| t == "beta.txt"), "Grid view renders file tile");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn inspector_shell_preserves_look_slot_info_sections_and_close_clears_look() {
        let d = std::env::temp_dir().join(format!("scrinium-chrome-insp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("spec.pdf"), "%PDF-1.7\nhello").unwrap();
        let mut b = Browser::new(Mode::Manager);
        b.set_places(vec![place(&d)]);
        let (mut app, state, field, chrome, _) = app_with_chrome(b, (1280.0, 720.0));

        // Select spec.pdf and press Space -> opens Quick Look + InspectorShell.
        with(&state, |b| b.press(0, Mods::default(), 0.0));
        let space_ev = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Char,
            modifiers: Default::default(),
            chars: " ".into(),
        };
        assert!(take_key_chrome(&state, &field, &chrome, &space_ev));
        assert!(chrome.inspector.is_open());
        assert!(state.get_cloned().look.is_some());

        // Deliver an Embed Quick Look body (e.g. pdf-viewer) and verify LOOK_SLOT is placed unclipped!
        let pdf_path = d.join("spec.pdf");
        with(&state, |b| {
            b.looked(
                &pdf_path,
                Ok(LookBody::Embed {
                    role: "pdf-viewer",
                    mime: "application/pdf".into(),
                    words: "PDF document".into(),
                }),
            );
        });
        app.tick();
        let slots = app.take_slot_changes();
        let look_rect = slots
            .iter()
            .find_map(|(k, r)| (*k == LOOK_SLOT).then_some(*r))
            .flatten()
            .expect("LOOK_SLOT must be placed unclipped inside InspectorShell");
        assert!(look_rect.w() >= 180.0 && look_rect.h() >= 80.0, "LOOK_SLOT rect: {look_rect:?}");
        assert!(app.tree().len() < 600, "Open InspectorShell stays under 600 ops ({})", app.tree().len());
        assert_chrome_atlas_budget(app.tree(), "InspectorShell Preview");
        assert_eq!(count_accent_fill(app.tree(), pergola::theme::Semantic::LIGHT), 0);

        // Switch to Info tab and assert GENERAL / LOCATION section headers are properly vertically separated.
        chrome.inspector.select_tab(1);
        app.tick();
        assert_chrome_atlas_budget(app.tree(), "InspectorShell Info");
        let gen_r = app
            .tree()
            .iter()
            .find_map(|(_, n)| match n {
                Node::Text { content, rect, .. } if content == "GENERAL" => Some(*rect),
                _ => None,
            })
            .expect("GENERAL section header");
        let loc_r = app
            .tree()
            .iter()
            .find_map(|(_, n)| match n {
                Node::Text { content, rect, .. } if content == "LOCATION" => Some(*rect),
                _ => None,
            })
            .expect("LOCATION section header");
        assert!(
            loc_r.y() > gen_r.y() + 50.0,
            "LOCATION ({}) must lay out strictly below GENERAL ({})",
            loc_r.y(),
            gen_r.y()
        );

        // Click Close "×" button on InspectorShell -> closes both inspector and Quick Look.
        let close_r = app
            .tree()
            .iter()
            .find_map(|(_, n)| match n {
                Node::Text { content, rect, .. } if *content == phosphor::X.to_string() => Some(*rect),
                _ => None,
            })
            .expect("InspectorShell close button");
        click_at(&mut app, close_r.x() + close_r.w() * 0.5, close_r.y() + close_r.h() * 0.5);
        assert!(!chrome.inspector.is_open());
        assert!(state.get_cloned().look.is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn status_bar_toggle_and_picker_remains_minimal() {
        use pergola::theme::Semantic;

        let d = std::env::temp_dir().join(format!("scrinium-chrome-st-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("notes.txt"), "hello").unwrap();

        // 1. Manager StatusBar with network share Connect at login StatusToggle: 0 accent_fill.
        let mut b = Browser::new(Mode::Manager);
        let share = Place {
            id: "share-700".into(),
            label: "nas.local".into(),
            network: true,
            ..place(&d)
        };
        b.set_places(vec![share]);
        b.at_login.insert("share-700".into(), true);
        let (mut app, state, _, _, _) = app_with_chrome(b, (1280.0, 720.0));
        assert_eq!(count_accent_fill(app.tree(), Semantic::LIGHT), 0);
        let plug_r = app
            .tree()
            .iter()
            .find_map(|(_, n)| match n {
                Node::Text { content, rect, .. } if *content == phosphor::PLUGS_CONNECTED.to_string() => {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("Connect at login StatusToggle icon");
        click_at(&mut app, plug_r.x() + plug_r.w() * 0.5, plug_r.y() + plug_r.h() * 0.5);
        assert_eq!(state.get_cloned().want_at_login, Some(("share-700".into(), false)));

        // 2. Mode::Picker stays minimal (640×440): no CapsuleTabs, no Search… pill, palette shortcut ignored, Enter passes through.
        let f = limen::picker::Filter {
            title: "Choose a workbook".into(),
            kind: limen::picker::Kind::Workbook,
            ..limen::picker::Filter::file()
        };
        let mut bp = Browser::new(Mode::Picker { filter: f, app: "org.atrium.sheets".into() });
        bp.set_places(vec![place(&d)]);
        let (app_p, state_p, field_p, chrome_p, _) = app_with_chrome(bp, (640.0, 440.0));
        let tx = texts(&app_p);
        assert!(!tx.iter().any(|t| t == "Search…"), "Picker must not show Manager Command Palette pill");
        assert!(!tx.iter().any(|t| t == "Grid"), "Picker must not show Manager CapsuleTabs");
        let ctrl_shift_p = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Char,
            modifiers: pergola::Modifiers { ctrl: true, shift: true, ..Default::default() },
            chars: "p".into(),
        };
        assert!(!take_key_chrome(&state_p, &field_p, &chrome_p, &ctrl_shift_p));
        assert!(!chrome_p.palette.is_open(), "Palette must never open in Mode::Picker");

        // Enter in Picker selects/activates workbook AND returns false so Pane::step attaches activation token!
        with(&state_p, |b| b.press(0, Mods::default(), 0.0));
        let enter = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Enter,
            modifiers: Default::default(),
            chars: String::new(),
        };
        assert!(!take_key_chrome(&state_p, &field_p, &chrome_p, &enter));
        assert!(matches!(state_p.get_cloned().outcome, Some(Outcome::Workbook { .. })));

        let _ = std::fs::remove_dir_all(&d);
    }
}

