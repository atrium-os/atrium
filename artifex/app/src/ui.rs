//! Artifex's window (dev-tools.md §3.4): a bar with the workspace and its
//! tasks, the file tree, tabs over the code grid, a panel with the task's
//! output and the problems, and a status line. Clicks and keys become
//! [`Act`]s the loop (`main.rs`) carries out; this file only draws [`State`].
//!
//! Sizes: layout in `em` (grows with the text size).

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use artifex_syntax::LineSpans;
use atrium_chrome::{
    render_palette_trigger, truncate_to_width, AppMark, CapsuleTab, CapsuleTabs, StatusBar,
    APP_MARK_SIZE, CAPSULE_H, DEFAULT_MAX_VISIBLE, HEADER_BTN_SIZE, SEARCH_PILL_W,
};
use pergola::code::CodeBuffer;
use pergola::event::{Event, Key, KeyEventKind, Modifiers};
use pergola::geom::Rect;
use pergola::interaction::ScrollKind;
use pergola::node::Node;
use pergola::theme::{font, radius, space, stroke, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::text_edit::TextEdit;
use pergola::widgets::code_grid::{Menu, Tip, MENU_ROWS};
use pergola::widgets::{phosphor, Button, CodeGrid, CodeView, TextField};
use pergola::{Color, Mutable, TextStyle};
use portcullis_ipc::WorkspaceInfo;

use crate::git;
use crate::tasks::{Problem, Severity, Task};
use crate::tree::Row;
pub use crate::views::Main;

pub fn em(pt: f32) -> f32 {
    pergola::theme::size::em(pt)
}

/// What a click or a key asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    /// Show the workspace chooser.
    Choose,
    CloseChooser,
    /// Pick a workspace (a press: portcullisd checks it with frescod).
    Pick(String, [u8; 16]),
    /// Switch to a workspace picked before.
    Use(String),
    Toggle(String),
    Open(String),
    Tab(usize),
    CloseTab(usize),
    Save,
    /// The active file's text as it is on disk now, as a step to undo.
    Reread,
    Task(usize),
    /// The project's Run task (Ctrl+R).
    Run,
    Stop,
    Panel(Panel),
    HidePanel,
    Problem(usize),
    Definition,
    Hover,
    Terminal([u8; 16]),
    /// The Run task's question: Run (with the press) or Cancel.
    AnswerRun(Option<[u8; 16]>),
    /// Move the function a core crash is in into a worker (a preview first).
    MoveToWorker(usize),
    /// The preview's answer.
    ConfirmMove(bool),
    Refresh,
    /// Next or previous tab.
    CycleTab(bool),
    /// The New project form.
    NewProject,
    CancelNew,
    Template(usize),
    /// Make the project (the loop puts the form's name in).
    Create(String),
    /// Run `cargo atrium check` again.
    Check,
    /// Debugging (F5: build and start, or continue when stopped).
    Debug,
    StopDebug,
    StepOver,
    StepIn,
    StepOut,
    /// A breakpoint on (0-based) line of the active file, on or off;
    /// `usize::MAX`: the caret's line.
    Breakpoint(usize),
    /// Show a frame of the stopped program (its line and its locals).
    Frame(usize),
    /// Show or hide a variable's members (a row of the Variables column).
    ToggleVar(usize),
    /// Evaluate an expression in the shown frame.
    Evaluate(String),
    /// The pointer over the editor's text at (line, column), or off it.
    DebugHover(Option<(usize, usize)>),
    /// A breakpoint (file, 0-based line) on or off.
    BreakpointOn(String, usize, bool),
    /// A breakpoint's condition (empty: none).
    BreakpointCondition(String, usize, String),
    BreakpointRemove(String, usize),
    Pause,
    /// Stop, then debug again.
    RestartDebug,
    /// The inspector (dev-tools.md §3.6): take the next press in the app.
    InspectPick,
    /// Outline every box in the app, or stop.
    InspectBounds,
    /// Ask the app for its tree again.
    InspectRefresh,
    InspectChoose(u32),
    /// The pointer came onto (true) or left a row.
    InspectHover(u32, bool),
    /// Show or hide a row's children.
    InspectFold(u32),
    /// Rows to move the list by.
    InspectScroll(i32),
    /// Open the file in `work` at the line that drew the chosen node.
    InspectSource(String, usize),
    /// Fuzzing on or off for the project.
    Fuzz,
    /// Go to where a fuzz crash happened.
    Crash(usize),
    /// Run the crashing input under the debugger.
    ReplayCrash(usize),
    /// Show a crash in the fuzz view.
    SelectCrash(usize),
    /// Fill the window right of the strip with a view.
    View(Main),
    /// Show an asset in the Assets view.
    SelectAsset(usize),
    /// Import SVG: list the project's SVGs to pick from.
    ImportSvg,
    /// Ask cargo atrium what importing this one (of the list) would do.
    ImportFrom(usize),
    /// The import preview's answer.
    ConfirmImport(bool),
    /// The icon editor on a new icon.
    IconNew,
    /// The icon editor on the selected icon.
    IconEdit,
    /// Select, Rectangle, Ellipse, Line, Pen.
    IconTool(u8),
    /// A press (0), move (1) or release (2) on the canvas, in half units.
    IconCanvas(u8, i32, i32),
    /// What a colour goes to: 0 fill, 1 a gradient's second, 2 stroke.
    IconTarget(u8),
    /// The `i`th colour: the palette, then the icon's own.
    IconColour(usize),
    /// The chosen colour a step lighter (true) or darker.
    IconShade(bool),
    /// No fill, a colour, a linear or a radial gradient.
    IconFillKind(u8),
    /// No stroke (0), or the `n`th width.
    IconStroke(u8),
    IconSelect(usize),
    /// Move the selected shape towards the front (true) or back.
    IconReorder(bool),
    IconDelete,
    /// End the pen's shape where it is.
    IconFinishPen,
    IconSave,
    IconClose,
    /// Completion at the caret (Ctrl+Space).
    Complete,
    /// Accept the menu's `i`th row (a completion or a quick fix).
    MenuPick(usize),
    MenuClose,
    /// Where the symbol at the caret is used (Shift+F12).
    References,
    /// Go to the `i`th of the references.
    Reference(usize),
    /// Rename the symbol at the caret (F2): the bar, then its name.
    StartRename,
    Rename(String),
    CancelRename,
    /// Quick fixes at the caret (Ctrl+.).
    QuickFix,
    /// Format the file (Shift+Alt+F).
    Format,
    /// The command palette (Ctrl+Shift+P): open it, what's typed in it,
    /// run its `i`th row, close it.
    Palette,
    PaletteQuery(String),
    PaletteRun(usize),
    ClosePalette,
    /// Switch a plugin on or off for this workspace; start a stopped one
    /// again.
    PluginSwitch(String, bool),
    PluginRestart(String),
    /// Allow a plugin that asks to read this workspace, or take it back.
    PluginRead(String, bool),
    /// The Package view: name the person's Arca key in the project.
    PackageKey,
    /// Build, pack and sign the bundle.
    PackageBuild,
    /// Ask the install sheet to install the bundle made.
    PackageTry,
    /// The Level view: choose a piece or a light by name, or nothing.
    LevelChoose(Option<String>),
    /// Choose this one with the others, or let go of it.
    LevelAlso(String),
    /// Choose everything in the level.
    LevelAll,
    /// Ask for a new level's name, or leave that; have it begin as a copy
    /// of the one on show, or not; make it.
    LevelNew,
    LevelNewCopy(bool),
    LevelMake(String),
    /// Show what of the project's art can be placed, or the list again;
    /// place a file of it, or a node in one.
    LevelArt,
    LevelPiece(String, Option<String>),
    /// Look at the whole of what is chosen, or back from the level's view.
    LevelFrame,
    LevelHome,
    /// Take the tool the handles in the picture are of.
    LevelTool(ludus_edit::Tool),
    /// Show the running game's things where they are, or stop.
    LevelFollow,
    /// Undo the last change of `level.toml`, do it again, save it.
    LevelUndo,
    LevelRedo,
    LevelSave,
    /// Show another of the project's levels, by name.
    LevelOpen(String),
    /// Cook the level again.
    LevelReload,
    /// Ask the picture for a copy of what is chosen, a light, a view.
    LevelAsk(ludus_edit::Ask),
    /// Take what is chosen out of the level.
    LevelRemove,
    /// Show the line of `level.toml` that names this.
    LevelLine(String),
    /// Type in this row of the panel.
    LevelEdit(crate::properties::Key),
    /// Enter, with what was typed in the row.
    LevelEnter(String),
    /// Escape: the row as it was.
    LevelLeave,
    /// Switch this row of the panel to one of its options.
    LevelSwitch(crate::properties::Key, usize),
}

/// The debugger as the window shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Debug {
    /// "Starting", "Running", "Stopped (breakpoint)", "Exited (0)".
    pub run: String,
    pub stopped: bool,
    pub live: bool,
    /// name, file in work, 1-based line.
    pub frames: Vec<(String, Option<String>, usize)>,
    /// The shown frame's top-level locals.
    pub locals: Vec<(String, String)>,
    /// Which of `frames` is shown (its locals; evaluations run in it).
    pub frame: usize,
    /// The variables as the panel lists them, members under what's open.
    pub vars: Vec<VarRow>,
    /// The evaluate line's history: expression, answer, whether it worked.
    pub evals: Vec<(String, String, bool)>,
    /// The value of the name under the pointer: line, column (0-based),
    /// the name, its value.
    pub hover: Option<(usize, usize, String, String)>,
}

/// A row of the Variables column.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VarRow {
    pub depth: usize,
    pub name: String,
    pub value: String,
    pub kind: Option<String>,
    /// It has members, and whether they're shown.
    pub members: bool,
    pub open: bool,
}

/// A breakpoint's state beyond its line: off, and its condition.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BpState {
    pub off: bool,
    pub condition: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Panel {
    #[default]
    Output,
    Problems,
    Debug,
    References,
    /// The `i`th of `State::plugin_panels`: a plugin's own window.
    Plugin(u8),
}

/// A tab as the bar shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tab {
    pub rel: String,
    pub title: String,
    pub dirty: bool,
}

/// The editing state of the active file, shared with the code grid.
#[derive(Clone)]
pub struct DocCells {
    pub path: PathBuf,
    pub buffer: Mutable<CodeBuffer>,
    pub view: Mutable<CodeView>,
    pub spans: Mutable<Rc<LineSpans>>,
    /// Gutter marks: line, 0 error / 1 warning / 2 note.
    pub marks: Mutable<Vec<(usize, u8)>>,
    pub breakpoints: Mutable<Vec<usize>>,
    /// The line the debugger stopped at, in this file.
    pub stopped: Mutable<Option<usize>>,
    /// Breakpoints switched off, in this file.
    pub off_breakpoints: Mutable<Vec<usize>>,
    /// A value shown under a name while stopped: line, column, text.
    pub note: Mutable<Option<(usize, usize, String)>>,
    /// The completion or quick-fix menu at the caret.
    pub menu: Mutable<Option<Menu>>,
    /// The signature of the call the caret is in.
    pub tip: Mutable<Option<Tip>>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct State {
    pub workspaces: Vec<WorkspaceInfo>,
    pub listed: bool,
    /// Picked before (mounted at `/work/<name>`).
    pub picked: Vec<String>,
    pub ws: Option<String>,
    pub choosing: bool,
    pub rows: Vec<Row>,
    pub tree_top: usize,
    pub tabs: Vec<Tab>,
    pub active: Option<usize>,
    pub tasks: Vec<Task>,
    pub running: Option<String>,
    pub output: String,
    pub problems: Vec<Problem>,
    pub panel: Panel,
    pub panel_open: bool,
    pub git: Option<git::Status>,
    /// The language server's state, for the status line.
    pub lsp: Option<String>,
    /// Problems the language server has with the active file: line, severity, text.
    pub diags: Vec<(usize, Severity, String)>,
    pub hover: Option<String>,
    pub lang: Option<&'static str>,
    /// Line and column of the caret, 1-based.
    pub caret: (usize, usize),
    pub note: Option<(String, bool)>,
    /// The project folder (in `work`) of the active file: tasks and the
    /// composition panel are about it.
    pub project: String,
    pub composition: Option<crate::composition::Composition>,
    /// New project: shown, its templates (name, about), the one chosen.
    pub creating: bool,
    pub templates: Vec<(String, String)>,
    pub template: usize,
    /// Breakpoints: file in work → 0-based lines.
    pub breakpoints: std::collections::BTreeMap<String, Vec<usize>>,
    /// Breakpoints switched off or given a condition: (file, 0-based line).
    pub bp_state: std::collections::BTreeMap<(String, usize), BpState>,
    pub debug: Option<Debug>,
    pub fuzz: Option<crate::fuzz::Fuzz>,
    /// A Run task's question (atrium-run, W5): the folder it asks to Run.
    pub ask: Option<String>,
    /// The question is Artifex's own: Debug that folder as an app.
    pub ask_debug: bool,
    /// Move into a worker: what `cargo atrium worker add --dry-run` would do,
    /// waiting for the person's yes.
    pub moving: Option<crate::fuzz::Move>,
    /// The view right of the strip.
    pub view: Main,
    /// The crash the fuzz view shows, and the start of its input (input
    /// path, bytes) once read.
    pub crash: usize,
    pub crash_bytes: Option<(String, Vec<u8>)>,
    /// The Assets view: the project's `assets/` and an import under way.
    pub assets: Option<crate::assets::Assets>,
    /// The app a Run started, as the inspector sees it.
    pub inspect: Option<crate::inspector::Inspect>,
    /// Where the symbol last asked about is used: file in work, 0-based
    /// line, char column, the line's text.
    pub refs: Vec<(String, usize, usize, String)>,
    /// The rename bar is up, for this name.
    pub renaming: Option<String>,
    /// The menu at the caret: how many rows, the first one (for the trace).
    pub menu: Option<(usize, String)>,
    /// The signature shown (for the trace).
    pub tip: Option<String>,
    /// The command palette is up: what's typed, and its rows (label, key
    /// or plugin).
    pub palette: Option<(String, Vec<(String, String)>)>,
    /// The panels plugins show: app, title.
    pub plugin_panels: Vec<(String, String)>,
    /// The Plugins view's rows.
    pub plugin_rows: Vec<PluginRow>,
    /// The Package view's project.
    pub package: Option<crate::package::Package>,
    /// The Level view: `Some` when the project has a `level.toml`.
    pub level: Option<crate::level::LevelView>,
}

/// An installed plugin as the Plugins view shows it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PluginRow {
    pub app: String,
    pub name: String,
    /// What it asks for, one line each.
    pub asks: Vec<String>,
    pub on: bool,
    /// Whether it may read the workspace; `None`: it doesn't ask.
    pub read: Option<bool>,
    /// "Running", or why it stopped; empty while off.
    pub state: String,
    pub stopped: bool,
}

pub type Queue = Arc<Mutex<Vec<Act>>>;

pub fn push(q: &Queue, a: Act) {
    q.lock().unwrap_or_else(|p| p.into_inner()).push(a);
}

pub(crate) fn plain(q: &Queue, a: Act) -> impl Fn() + Send + Sync + 'static {
    let q = q.clone();
    move || push(&q, a.clone())
}

fn pressed(q: &Queue, f: impl Fn([u8; 16]) -> Act + Send + Sync + 'static) -> impl Fn() + Send + Sync + 'static {
    let q = q.clone();
    move || {
        let token = pergola::clipboard::current_activation().unwrap_or([0; 16]);
        push(&q, f(token));
    }
}

/// The shortcut a key is, when the editor had no use for it.
pub fn shortcut(key: Key, m: Modifiers, chars: &str) -> Option<Act> {
    let c = chars.chars().next().map(|c| c.to_ascii_lowercase());
    if key == Key::Char && m.shift && m.alt && !m.ctrl && c == Some('f') {
        return Some(Act::Format);
    }
    match (key, m.ctrl, m.shift) {
        (Key::Char, true, false) if c == Some(' ') => Some(Act::Complete),
        (Key::Char, true, false) if c == Some('.') => Some(Act::QuickFix),
        (Key::F(12), _, true) => Some(Act::References),
        (Key::F(2), false, false) => Some(Act::StartRename),
        (Key::Char, true, false) if c == Some('s') => Some(Act::Save),
        (Key::Char, true, false) if c == Some('b') => Some(Act::Task(0)),
        (Key::Char, true, false) if c == Some('r') => Some(Act::Run),
        (Key::Char, true, false) if c == Some('w') => Some(Act::CloseTab(usize::MAX)),
        (Key::Char, true, false) if c == Some('j') => Some(Act::Panel(Panel::Output)),
        (Key::Char, true, true) if c == Some('m') => Some(Act::Panel(Panel::Problems)),
        (Key::Char, true, true) if c == Some('p') => Some(Act::Palette),
        (Key::Char, true, false) if c == Some('k') => Some(Act::Hover),
        (Key::PageDown, true, _) => Some(Act::CycleTab(true)),
        (Key::PageUp, true, _) => Some(Act::CycleTab(false)),
        (Key::F(12), _, _) => Some(Act::Definition),
        (Key::F(5), _, true) => Some(Act::StopDebug),
        (Key::F(5), _, false) => Some(Act::Debug),
        (Key::F(9), _, _) => Some(Act::Breakpoint(usize::MAX)),
        (Key::F(10), _, _) => Some(Act::StepOver),
        (Key::F(11), _, true) => Some(Act::StepOut),
        (Key::F(11), _, false) => Some(Act::StepIn),
        (Key::Escape, false, false) => Some(Act::HidePanel),
        _ => None,
    }
}

/// Keys the menu at the caret takes before the editor: Up, Down, Page
/// Up/Down move its selection, Enter or Tab accept, Escape closes it (or
/// the signature tip, when that's all there is).
pub fn menu_keys(menu: Mutable<Option<Menu>>, tip: Mutable<Option<Tip>>, q: Queue) -> pergola::widgets::code_grid::Intercept {
    Rc::new(move |k, m, _| {
        if m.ctrl || m.alt || m.meta {
            return false;
        }
        let Some(mut mn) = menu.get_cloned().filter(|mn| !mn.items.is_empty()) else {
            if k == Key::Escape && tip.get_cloned().is_some() {
                tip.set(None);
                return true;
            }
            return false;
        };
        let last = mn.items.len() - 1;
        match k {
            Key::Up => mn.selected = if mn.selected == 0 { last } else { mn.selected - 1 },
            Key::Down => mn.selected = if mn.selected >= last { 0 } else { mn.selected + 1 },
            Key::PageUp => mn.selected = mn.selected.saturating_sub(MENU_ROWS),
            Key::PageDown => mn.selected = (mn.selected + MENU_ROWS).min(last),
            Key::Enter | Key::Tab => {
                push(&q, Act::MenuPick(mn.selected.min(last)));
                return true;
            }
            Key::Escape => {
                menu.set(None);
                push(&q, Act::MenuClose);
                return true;
            }
            _ => return false,
        }
        menu.set(Some(mn));
        true
    })
}

/// Window-level keyboard router for `win.step_with`:
/// - `Ctrl+Shift+P` / `Cmd+Shift+P` opens or closes the command palette even
///   when no file is open or a non-`CodeGrid` view is focused.
/// - While the command palette is open, intercepts `Up`, `Down`, `Enter`, and
///   `Escape` before `TextField` swallows navigation keys.
/// Returns `true` when the event was consumed.
pub fn handle_window_key(
    ev: &Event,
    state: &Mutable<State>,
    palette_selected: &Mutable<usize>,
    queue: &Queue,
) -> bool {
    if atrium_chrome::palette_trigger_hit(ev) {
        palette_selected.set(0);
        if state.get_cloned().palette.is_some() {
            push(queue, Act::ClosePalette);
        } else {
            push(queue, Act::Palette);
        }
        return true;
    }

    let Some((_, rows)) = state.get_cloned().palette else {
        // The Level view's own steps, wherever its keys go.
        if state.read(|s| s.view == Main::Level) {
            if let Some(act) = level_key(ev, state.read(|s| s.level.as_ref().is_some_and(|v| v.editing.is_some() || v.naming.is_some()))) {
                push(queue, act);
                return true;
            }
        }
        return false;
    };
    let Event::Key { kind, key, .. } = ev else {
        return false;
    };
    if !kind.pressed() {
        return false;
    }
    match key {
        Key::Escape => {
            palette_selected.set(0);
            push(queue, Act::ClosePalette);
            true
        }
        Key::Down => {
            if !rows.is_empty() {
                let cur = palette_selected.get();
                let next = if cur + 1 >= rows.len() { 0 } else { cur + 1 };
                palette_selected.set(next);
            }
            true
        }
        Key::Up => {
            if !rows.is_empty() {
                let cur = palette_selected.get().min(rows.len() - 1);
                let next = if cur == 0 { rows.len() - 1 } else { cur - 1 };
                palette_selected.set(next);
            }
            true
        }
        Key::Enter => {
            if *kind == KeyEventKind::Down {
                if rows.is_empty() {
                    push(queue, Act::ClosePalette);
                } else {
                    let sel = palette_selected.get().min(rows.len() - 1);
                    push(queue, Act::PaletteRun(sel));
                }
                palette_selected.set(0);
            }
            // Swallow key-repeat Enter too so it never leaks to TextField::on_submit.
            true
        }
        _ => false,
    }
}

/// What a key asks of the Level view, as over the picture. While a row is
/// typed in, all but save and Run are its field's.
fn level_key(ev: &Event, typing: bool) -> Option<Act> {
    let Event::Key { kind, key, modifiers, chars } = ev else { return None };
    if !kind.pressed() {
        return None;
    }
    // Held down, a key undoes on and on, and does all else once.
    let again = *kind == KeyEventKind::Repeat;
    match key {
        Key::Char if modifiers.ctrl || modifiers.meta => (),
        _ if again => return None,
        Key::Delete if !typing => return Some(Act::LevelRemove),
        Key::End if !typing => return Some(Act::LevelAsk(ludus_edit::Ask::Down)),
        _ => return None,
    }
    match chars.to_lowercase().as_str() {
        "s" | "r" | "d" | "a" if again => None,
        "s" => Some(Act::LevelSave),
        "r" => Some(Act::Run),
        "d" if !typing => Some(Act::LevelAsk(ludus_edit::Ask::Copy)),
        "a" if !typing => Some(Act::LevelAll),
        "z" if !typing && modifiers.shift => Some(Act::LevelRedo),
        "z" if !typing => Some(Act::LevelUndo),
        "y" if !typing => Some(Act::LevelRedo),
        _ => None,
    }
}

pub struct ArtifexView {
    pub state: Mutable<State>,
    /// New project's name field.
    pub new_name: Mutable<TextEdit>,
    /// The Debug panel's evaluate line, and the chosen breakpoint's
    /// condition (with which breakpoint it is).
    pub eval_field: Mutable<TextEdit>,
    pub cond_field: Mutable<TextEdit>,
    pub bp_chosen: Mutable<Option<(String, usize)>>,
    /// The rename bar's new name.
    pub rename_field: Mutable<TextEdit>,
    /// What's typed in the command palette.
    pub palette_field: Mutable<TextEdit>,
    /// What's typed in the Level view's panel.
    pub level_field: Mutable<TextEdit>,
    /// Selected row index in the command palette.
    pub palette_selected: Mutable<usize>,
    pub doc: Mutable<Option<DocCells>>,
    pub size: Mutable<(f32, f32)>,
    pub queue: Queue,
}

pub(crate) fn style(family: &str, size: f32, weight: Weight, color: Color) -> TextStyle {
    TextStyle { family: family.into(), size, weight, color }
}

pub(crate) fn text(ctx: &mut Ctx, x: f32, cy: f32, s: &str, size: f32, weight: Weight, color: Color) {
    let h = em(size) * 1.5;
    ctx.add(Node::Text { rect: Rect::new(x, cy - h / 2.0, 0.0, h), content: s.into(), style: style(font::SANS, size, weight, color) });
}

pub(crate) fn mono(ctx: &mut Ctx, x: f32, cy: f32, s: &str, color: Color) {
    let h = em(type_size::SM) * 1.5;
    ctx.add(Node::Text { rect: Rect::new(x, cy - h / 2.0, 0.0, h), content: s.into(), style: style(font::MONO, type_size::SM, Weight::Regular, color) });
}

/// `s` cut to fit `width` points of text at `size`.
pub(crate) fn fit(s: &str, width: f32, size: f32) -> String {
    let per = em(size) * 0.62;
    let n = (width / per).floor().max(1.0) as usize;
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

/// A task's button label: its verb ("Build (cargo)" -> "Build").
fn task_short(label: &str) -> String {
    label.split(" (").next().unwrap_or(label).to_string()
}

fn task_icon(label: &str) -> char {
    match task_short(label).as_str() {
        "Build" => phosphor::HAMMER,
        "Test" => phosphor::FLASK,
        "Check" | "Clippy" | "Lint" => phosphor::SHIELD_CHECK,
        _ => phosphor::CODE,
    }
}

/// The tree's and the tabs' icon for a file.
pub fn file_icon(name: &str) -> char {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "rs" | "c" | "h" | "cc" | "cpp" | "hpp" | "py" | "sh" | "js" | "ts" | "go" | "zig" | "s" => phosphor::CODE,
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" => phosphor::IMAGE,
        "pdf" => phosphor::FILE_PDF,
        "toml" | "md" | "txt" | "json" | "yaml" | "yml" | "mk" | "lock" | "ini" | "conf" => phosphor::FILE_TEXT,
        _ if name == "Makefile" || name.starts_with("README") => phosphor::FILE_TEXT,
        _ => phosphor::FILE,
    }
}

/// The view strip's entries, top to bottom: label, icon, what a press
/// does, whether it's the one shown, and its badge count.
pub fn strip(s: &State) -> Vec<(&'static str, char, Act, bool, usize)> {
    // Files, Composition and Fuzz fill the window; Problems and
    // Debug open the panel under the code.
    let code = s.view == Main::Code;
    let errors = s.problems.iter().filter(|p| p.severity == Severity::Error).count();
    let mut views: Vec<(&'static str, char, Act, bool, usize)> = vec![
        ("Files", phosphor::FILES, Act::View(Main::Code), code, 0),
        ("Problems", phosphor::WARNING, Act::Panel(Panel::Problems), code && s.panel_open && s.panel == Panel::Problems, errors),
    ];
    if s.composition.is_some() {
        views.push(("Composition", phosphor::GRAPH, Act::View(Main::Composition), s.view == Main::Composition, 0));
    }
    if let Some(f) = &s.fuzz {
        views.push(("Fuzz", phosphor::LIGHTNING, Act::View(Main::Fuzz), s.view == Main::Fuzz, f.crashes.len()));
    }
    if s.composition.is_some() {
        views.push(("Assets", phosphor::IMAGE, Act::View(Main::Assets), s.view == Main::Assets, 0));
        views.push(("Package", phosphor::PACKAGE, Act::View(Main::Package), s.view == Main::Package, 0));
    }
    if s.level.is_some() {
        views.push(("Level", phosphor::CUBE, Act::View(Main::Level), s.view == Main::Level, 0));
    }
    let stopped = s.plugin_rows.iter().filter(|r| r.stopped).count();
    views.push(("Plugins", phosphor::PUZZLE_PIECE, Act::View(Main::Plugins), s.view == Main::Plugins, stopped));
    // Debug: while a program is debugged, or breakpoints are set.
    if s.debug.is_some() || !s.breakpoints.is_empty() {
        views.push(("Debug", phosphor::BUG, Act::Panel(Panel::Debug), code && s.panel_open && s.panel == Panel::Debug, 0));
    }
    // Inspect: an app a Run started that answers (a Pergola dev build).
    if s.inspect.as_ref().is_some_and(|v| v.answers) {
        views.push(("Inspect", phosphor::STACK_SIMPLE, Act::View(Main::Inspect), s.view == Main::Inspect, 0));
    }
    views
}

pub fn bar_h() -> f32 { em(44.0) }
/// The view strip down the left edge.
pub fn strip_w() -> f32 { em(48.0) }
pub fn side_w() -> f32 { em(240.0) }
/// Where the editor, its tabs and the panel start: right of the strip and the tree.
pub fn left() -> f32 { strip_w() + side_w() }
pub fn tabs_h() -> f32 { em(32.0) }
pub fn status_h() -> f32 { em(24.0) }
pub fn panel_h() -> f32 { em(200.0) }
/// The panel's height as `s` shows it: the debugger's is taller, for its
/// three columns and the evaluate line.
pub fn panel_of(s: &State) -> f32 {
    if !s.panel_open { 0.0 } else if s.panel == Panel::Debug { em(260.0) } else { panel_h() }
}
pub fn row_h() -> f32 { em(22.0) }

/// Where a view other than the code goes in a window `w`×`h`.
pub fn view_area(w: f32, h: f32, panel: f32) -> Rect {
    Rect::new(strip_w(), bar_h(), w - strip_w(), h - status_h() - panel - bar_h())
}

/// Where the code grid goes in a window `w`×`h`.
pub fn editor_rect(w: f32, h: f32, panel: f32) -> Rect {
    let top = bar_h() + tabs_h();
    let bottom = h - status_h() - panel;
    Rect::new(left(), top, (w - left()).max(em(100.0)), (bottom - top).max(em(60.0)))
}

impl View for ArtifexView {
    fn render(&self, ctx: &mut Ctx) {
        let t = ctx.theme;
        let (w, h) = self.size.get();
        let s = self.state.get_cloned();
        let q = &self.queue;
        ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: t.bg_canvas(), radius: 0.0 });

        // The toolbar (dev-tools.md §3.5, visual-language §17): AppMark on the
        // far left, workspace pill, Run as the sole accent_fill CTA when no
        // modal scrim is open, secondary tasks and Debug in Atrium Stone
        // capsules, and Command Palette + project actions on the right.
        ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, bar_h()), fill: t.bg_surface(), radius: 0.0 });
        ctx.add(Node::Rect { rect: Rect::new(0.0, bar_h() - 1.0, w, 1.0), fill: t.border_default(), radius: 0.0 });
        let mid = bar_h() / 2.0;
        let by_c = mid - CAPSULE_H * 0.5;
        let modal_scrim = s.creating || s.choosing || (s.ws.is_none() && s.listed) || s.palette.is_some();

        ctx.key(9);
        AppMark::new(phosphor::CODE, "Artifex").render_at(ctx, em(10.0), mid - APP_MARK_SIZE * 0.5);

        let ws_x = em(10.0) + APP_MARK_SIZE + em(8.0);
        let ws_w = em(156.0);
        let ws_label = s.ws.as_deref().map(crate::title).unwrap_or_else(|| "Choose a workspace".into());
        ctx.key(10);
        Button::secondary(fit(&ws_label, em(118.0), type_size::SM))
            .compact()
            .lead(phosphor::STACK_SIMPLE)
            .at(ws_x, by_c)
            .width(ws_w)
            .tooltip("Workspace")
            .on_click(plain(q, Act::Choose))
            .render(ctx);
        let mut x = ws_x + ws_w + em(8.0);
        ctx.add(Node::Rect { rect: Rect::new(x, mid - em(10.0), 1.0, em(20.0)), fill: t.border_default(), radius: 0.0 });
        x += em(10.0);

        // Run first as the sole primary CTA (suppressed while a modal scrim is up),
        // then secondary tasks and non-live Debug grouped in a Stone capsule.
        let mut run_idx: Option<usize> = None;
        let mut other_tasks: Vec<usize> = Vec::new();
        for (i, task) in s.tasks.iter().enumerate() {
            if run_idx.is_none() && task.label.starts_with("Run") {
                run_idx = Some(i);
            } else {
                other_tasks.push(i);
            }
        }
        if let Some(i) = run_idx {
            let task = &s.tasks[i];
            ctx.key(20 + i as u64);
            let short = task_short(&task.label);
            let bw = em(64.0 + 7.5 * short.len() as f32);
            let mut b = if !modal_scrim {
                Button::primary(short).lead(phosphor::PLAY)
            } else {
                Button::secondary(short).lead(phosphor::PLAY)
            };
            b = b.compact().tooltip(task.label.clone()).at(x, by_c).width(bw);
            if s.running.is_none() {
                b = b.on_click(plain(q, Act::Task(i)));
            }
            b.render(ctx);
            x += bw + em(8.0);
        }

        let live = s.debug.as_ref().is_some_and(|d| d.live);
        let stopped = s.debug.as_ref().is_some_and(|d| d.stopped);
        let show_idle_debug = s.ws.is_some() && s.running.is_none() && !live && !s.tasks.is_empty();
        if !other_tasks.is_empty() || show_idle_debug {
            let pad = 2.0_f32;
            let gap = 2.0_f32;
            let mut item_ws: Vec<f32> = other_tasks
                .iter()
                .map(|&i| em(36.0 + 7.5 * task_short(&s.tasks[i].label).len() as f32))
                .collect();
            if show_idle_debug {
                item_ws.push(em(36.0 + 7.5 * "Debug".len() as f32));
            }
            let total_w: f32 = item_ws.iter().sum::<f32>()
                + gap * item_ws.len().saturating_sub(1) as f32
                + 2.0 * pad;
            let track_r = Rect::new(x, by_c - pad, total_w, CAPSULE_H + 2.0 * pad);
            ctx.add(Node::Rect { rect: track_r, fill: t.border_default(), radius: radius::SM });
            ctx.add(Node::Rect {
                rect: Rect::new(
                    track_r.x() + stroke::DEFAULT,
                    track_r.y() + stroke::DEFAULT,
                    (track_r.w() - 2.0 * stroke::DEFAULT).max(1.0),
                    (track_r.h() - 2.0 * stroke::DEFAULT).max(1.0),
                ),
                fill: t.bg_surface(),
                radius: (radius::SM - stroke::DEFAULT).max(0.0),
            });
            let mut cx = track_r.x() + pad;
            for (k, &i) in other_tasks.iter().enumerate() {
                let task = &s.tasks[i];
                let short = task_short(&task.label);
                let bw = item_ws[k];
                ctx.key(20 + i as u64);
                let mut b = Button::ghost(short)
                    .compact()
                    .lead(task_icon(&task.label))
                    .tooltip(task.label.clone())
                    .at(cx, by_c)
                    .width(bw);
                if s.running.is_none() {
                    b = b.on_click(plain(q, Act::Task(i)));
                }
                b.render(ctx);
                cx += bw + gap;
            }
            if show_idle_debug {
                let bw = *item_ws.last().unwrap_or(&em(74.0));
                ctx.key(30);
                Button::ghost("Debug")
                    .compact()
                    .lead(phosphor::BUG)
                    .tooltip("Debug (F5)")
                    .at(cx, by_c)
                    .width(bw)
                    .on_click(plain(q, Act::Debug))
                    .render(ctx);
            }
            x = track_r.x() + track_r.w() + em(8.0);
        }

        if s.ws.is_some() && s.running.is_none() && live {
            // One Architectural Stone capsule while debugging: active control
            // carries an elevated pill + accent_mark micro-bar.
            let mut buttons: Vec<(&str, Option<char>, Act)> = Vec::new();
            if stopped {
                buttons.push(("Continue", Some(phosphor::PLAY), Act::Debug));
            } else {
                buttons.push(("Pause", Some(phosphor::PAUSE), Act::Pause));
            }
            if stopped {
                buttons.extend([
                    ("Over", Some(phosphor::CARET_RIGHT), Act::StepOver),
                    ("Into", Some(phosphor::CARET_DOWN), Act::StepIn),
                    ("Out", Some(phosphor::ARROWS_OUT_SIMPLE), Act::StepOut),
                ]);
            }
            buttons.extend([
                ("Restart", Some(phosphor::ARROW_CLOCKWISE), Act::RestartDebug),
                ("Stop", Some(phosphor::X), Act::StopDebug),
            ]);
            let pad = 2.0_f32;
            let gap = 2.0_f32;
            let bws: Vec<f32> = buttons
                .iter()
                .map(|(label, icon, _)| em(if icon.is_some() { 36.0 } else { 18.0 } + 7.5 * label.len() as f32))
                .collect();
            let total_w: f32 = bws.iter().sum::<f32>()
                + gap * bws.len().saturating_sub(1) as f32
                + 2.0 * pad;
            let track_r = Rect::new(x, by_c - pad, total_w, CAPSULE_H + 2.0 * pad);
            ctx.add(Node::Rect { rect: track_r, fill: t.border_default(), radius: radius::SM });
            ctx.add(Node::Rect {
                rect: Rect::new(
                    track_r.x() + stroke::DEFAULT,
                    track_r.y() + stroke::DEFAULT,
                    (track_r.w() - 2.0 * stroke::DEFAULT).max(1.0),
                    (track_r.h() - 2.0 * stroke::DEFAULT).max(1.0),
                ),
                fill: t.bg_surface(),
                radius: (radius::SM - stroke::DEFAULT).max(0.0),
            });
            let mut cx = track_r.x() + pad;
            for (i, ((label, icon, a), &bw)) in buttons.into_iter().zip(&bws).enumerate() {
                ctx.key(30 + i as u64);
                let tip = match label {
                    "Debug" | "Continue" => format!("{label} (F5)"),
                    "Over" => "Step over (F10)".into(),
                    "Into" => "Step into (F11)".into(),
                    "Out" => "Step out (Shift+F11)".into(),
                    "Pause" => "Pause the program".into(),
                    "Restart" => "Stop, then debug again".into(),
                    _ => "Stop debugging (ends the program)".into(),
                };
                if i == 0 {
                    // Active live debug pill with elevated surface + accent_mark micro-bar.
                    ctx.add(Node::Rect {
                        rect: Rect::new(cx, by_c, bw, CAPSULE_H),
                        fill: t.border_control(),
                        radius: radius::XS,
                    });
                    ctx.add(Node::Rect {
                        rect: Rect::new(cx + stroke::DEFAULT, by_c + stroke::DEFAULT, (bw - 2.0 * stroke::DEFAULT).max(1.0), (CAPSULE_H - 2.0 * stroke::DEFAULT).max(1.0)),
                        fill: t.bg_elevated(),
                        radius: (radius::XS - stroke::DEFAULT).max(0.0),
                    });
                }
                let mut b = Button::ghost(label).compact().active(i == 0).tooltip(tip);
                if let Some(ch) = icon {
                    b = b.lead(ch);
                }
                b.at(cx, by_c).width(bw).on_click(plain(q, a)).render(ctx);
                if i == 0 {
                    let mw = 14.0_f32.min((bw - 8.0).max(4.0));
                    ctx.add(Node::Rect {
                        rect: Rect::new(cx + (bw - mw) * 0.5, by_c + CAPSULE_H - 2.0, mw, 2.0),
                        fill: t.accent_mark(),
                        radius: 1.0,
                    });
                }
                cx += bw + gap;
            }
            x = track_r.x() + track_r.w() + em(8.0);
        }

        if let Some(r) = &s.running {
            ctx.key(40);
            Button::destructive("Stop").compact().lead(phosphor::X).at(x, by_c).width(em(74.0)).on_click(plain(q, Act::Stop)).render(ctx);
            x += em(82.0);
            text(ctx, x, mid, &format!("{r}…"), type_size::SM, Weight::Regular, t.text_secondary());
        }

        // Right toolbar cluster: Terminal, New project, and Command Palette trigger.
        // Collapses gracefully to compact icon pills on narrow windows or live debugging.
        let mut rx = w - em(10.0);
        let compact_right = live || x + em(330.0) > w;
        if s.ws.is_some() {
            if compact_right {
                rx -= HEADER_BTN_SIZE;
                ctx.key(41);
                Button::ghost("Terminal").compact().icon(phosphor::TERMINAL_WINDOW).tooltip("Terminal")
                    .at(rx, by_c).width(HEADER_BTN_SIZE).on_click(pressed(q, Act::Terminal)).render(ctx);
                rx -= space::XXS + HEADER_BTN_SIZE;
                ctx.key(42);
                Button::ghost("New project").compact().icon(phosphor::PACKAGE).tooltip("New project")
                    .at(rx, by_c).width(HEADER_BTN_SIZE).on_click(plain(q, Act::NewProject)).render(ctx);
            } else {
                let term_w = em(92.0);
                let new_w = em(112.0);
                let pad = 2.0_f32;
                let gap = 2.0_f32;
                let group_w = term_w + new_w + gap + 2.0 * pad;
                let gx = rx - group_w;
                let track_r = Rect::new(gx, by_c - pad, group_w, CAPSULE_H + 2.0 * pad);
                ctx.add(Node::Rect { rect: track_r, fill: t.border_default(), radius: radius::SM });
                ctx.add(Node::Rect {
                    rect: Rect::new(
                        track_r.x() + stroke::DEFAULT,
                        track_r.y() + stroke::DEFAULT,
                        (track_r.w() - 2.0 * stroke::DEFAULT).max(1.0),
                        (track_r.h() - 2.0 * stroke::DEFAULT).max(1.0),
                    ),
                    fill: t.bg_surface(),
                    radius: (radius::SM - stroke::DEFAULT).max(0.0),
                });
                ctx.key(42);
                Button::ghost("New project").compact().lead(phosphor::PACKAGE).tooltip("New project")
                    .at(gx + pad, by_c).width(new_w).on_click(plain(q, Act::NewProject)).render(ctx);
                ctx.key(41);
                Button::ghost("Terminal").compact().lead(phosphor::TERMINAL_WINDOW).tooltip("Terminal")
                    .at(gx + pad + new_w + gap, by_c).width(term_w).on_click(pressed(q, Act::Terminal)).render(ctx);
                rx = gx;
            }
            rx -= space::XS;
        }
        if rx - x > HEADER_BTN_SIZE + em(8.0) {
            let show_pill = !compact_right && rx - x >= SEARCH_PILL_W + em(12.0);
            ctx.key(43);
            let _ = render_palette_trigger(ctx, rx, by_c, show_pill, Arc::new(plain(q, Act::Palette)));
        }

        // The view strip: Files, then the views the project has.
        let st_top = bar_h();
        ctx.add(Node::Rect { rect: Rect::new(0.0, st_top, strip_w(), h - st_top - status_h()), fill: t.bg_surface(), radius: 0.0 });
        ctx.add(Node::Rect { rect: Rect::new(strip_w() - 1.0, st_top, 1.0, h - st_top - status_h()), fill: t.border_default(), radius: 0.0 });
        if s.ws.is_some() {
            let stopped = s.debug.as_ref().is_some_and(|d| d.stopped && d.live);
            let views = strip(&s);
            for (i, (label, icon, act, on, count)) in views.into_iter().enumerate() {
                let y = st_top + em(8.0) + i as f32 * em(42.0);
                if on {
                    ctx.add(Node::Rect { rect: Rect::new(em(2.0), y + em(6.0), 2.0, em(24.0)), fill: t.accent_mark(), radius: 1.0 });
                }
                ctx.key(8000 + i as u64);
                let mut b = Button::ghost(label).icon(icon).icon_size(16.0).active(on).at(em(6.0), y).width(em(36.0));
                b.rect.size.h = em(36.0);
                b = b.on_click(plain(q, act));
                b.render(ctx);
                if label == "Debug" && stopped {
                    ctx.add(Node::Rect { rect: Rect::new(em(29.0), y + em(4.0), em(9.0), em(9.0)), fill: t.accent_strong(), radius: em(4.5) });
                }
                if count > 0 {
                    let label = if count > 9 { "9+".to_string() } else { count.to_string() };
                    ctx.add(Node::Rect { rect: Rect::new(em(26.0), y + em(2.0), em(15.0), em(15.0)), fill: t.danger_fg(), radius: em(7.5) });
                    let ts = style(font::SANS, type_size::XS, Weight::Semibold, t.text_on_accent());
                    let sz = Node::measure_text(&label, &ts);
                    ctx.add(Node::Text { rect: Rect::new(em(33.5) - sz.w / 2.0, y + em(9.5) - sz.h / 2.0, sz.w, sz.h), content: label, style: ts });
                }
            }
        }

        // The tree, the tabs and the editor; or a full view.
        let er = editor_rect(w, h, panel_of(&s));
        if s.view != Main::Code {
            let area = view_area(w, h, panel_of(&s));
            ctx.key(8050);
            ctx.push(Node::Rect { rect: area, fill: t.bg_canvas(), radius: 0.0 });
            match s.view {
                Main::Fuzz => crate::views::fuzz(ctx, &s, q, area),
                Main::Composition => crate::views::composition(ctx, &s, q, area),
                Main::Assets => crate::views::assets(ctx, &s, q, area),
                Main::Inspect => crate::views::inspect(ctx, &s, q, area),
                Main::Plugins => crate::views::plugins(ctx, &s, q, area),
                Main::Package => crate::views::package(ctx, &s, q, area),
                // The picture is a window of its own, and the compositor
                // takes no press that answers Run where one stands over
                // any of Artifex's.
                Main::Level => crate::views::level(ctx, &s, &self.state, &self.level_field, q, area, modal_scrim || s.ask.is_some()),
                Main::Code => {}
            }
            ctx.pop();
        }
        if s.view == Main::Code {
        let tree_top = bar_h();
        let tree_bottom = h - status_h();
        let sx = strip_w();
        ctx.add(Node::Rect { rect: Rect::new(sx, tree_top, side_w(), tree_bottom - tree_top), fill: t.bg_surface(), radius: 0.0 });
        ctx.add(Node::Rect { rect: Rect::new(left() - 1.0, tree_top, 1.0, tree_bottom - tree_top), fill: t.border_default(), radius: 0.0 });
        let fit_rows = ((tree_bottom - tree_top - em(8.0)) / row_h()).floor().max(1.0) as usize;
        let top = s.tree_top.min(s.rows.len().saturating_sub(fit_rows));
        ctx.key(50);
        let area = ctx.push(Node::Rect { rect: Rect::new(sx, tree_top, side_w(), tree_bottom - tree_top), fill: Color::TRANSPARENT, radius: 0.0 });
        let active_rel = s.active.and_then(|i| s.tabs.get(i)).map(|t| t.rel.clone());
        for (i, row) in s.rows.iter().enumerate().skip(top).take(fit_rows) {
            let y = tree_top + em(4.0) + (i - top) as f32 * row_h();
            let r = Rect::new(sx + em(4.0), y, side_w() - em(8.0), row_h());
            ctx.key(1000 + i as u64);
            let id = ctx.push(Node::Rect { rect: r, fill: Color::TRANSPARENT, radius: radius::SM });
            let fill = if active_rel.as_deref() == Some(row.rel.as_str()) { t.selection_idle() } else if ctx.is_hovered(id) { t.state_hover() } else { Color::TRANSPARENT };
            if let Some(Node::Rect { fill: f, .. }) = ctx.tree.get_mut(id) {
                *f = fill;
            }
            ctx.on_click(id, plain(q, if row.dir { Act::Toggle(row.rel.clone()) } else { Act::Open(row.rel.clone()) }));
            let indent = em(10.0) + row.depth as f32 * em(14.0);
            if row.dir {
                // Phosphor's carets: the UI face (Plex) has no triangles.
                let icon = if row.open { phosphor::CARET_DOWN } else { phosphor::CARET_RIGHT };
                let ih = em(14.0) * 1.2;
                ctx.add(Node::Text {
                    rect: Rect::new(r.x() + indent - em(10.0), y + (row_h() - ih) / 2.0, 0.0, ih),
                    content: icon.to_string(),
                    style: style(font::ICONS, 14.0, Weight::Regular, t.text_tertiary()),
                });
            }
            let change = s.git.as_ref().and_then(|g| {
                if row.dir {
                    g.dir_changed(&row.rel).then_some('•')
                } else {
                    g.files.get(&row.rel).map(|c| c.letter())
                }
            });
            let color = match change {
                Some('U') | Some('A') => t.success_fg(),
                Some('!') | Some('D') => t.danger_fg(),
                Some(_) => t.warning_fg(),
                None => t.text_primary(),
            };
            let (icon, icon_color) = if row.dir {
                (if row.open { phosphor::FOLDER_OPEN } else { phosphor::FOLDER }, t.accent_mark())
            } else if active_rel.as_deref() == Some(row.rel.as_str()) {
                (file_icon(&row.name), t.accent_fg())
            } else {
                (file_icon(&row.name), t.text_secondary())
            };
            let ih = em(14.0) * 1.2;
            ctx.add(Node::Text {
                rect: Rect::new(r.x() + indent + em(2.0), y + (row_h() - ih) / 2.0, 0.0, ih),
                content: icon.to_string(),
                style: style(font::ICONS, 14.0, Weight::Regular, icon_color),
            });
            text(ctx, r.x() + indent + em(24.0), y + row_h() / 2.0, &fit(&row.name, side_w() - indent - em(56.0), type_size::SM), type_size::SM, Weight::Regular, color);
            if let Some(c) = change {
                text(ctx, sx + side_w() - em(22.0), y + row_h() / 2.0, &c.to_string(), type_size::XS, Weight::Medium, color);
            }
            ctx.pop();
        }
        let st = self.state.clone();
        ctx.on_scroll(area, move |input| {
            let ScrollKind::Wheel { dy, .. } = input.kind else { return };
            let mut v = st.get_cloned();
            let n = (dy / row_h()).round() as isize;
            v.tree_top = (v.tree_top as isize + n).clamp(0, v.rows.len().saturating_sub(1) as isize) as usize;
            st.set(v);
        });
        ctx.pop();
        if s.ws.is_some() && s.rows.is_empty() {
            text(ctx, sx + em(16.0), tree_top + em(20.0), "work is empty", type_size::SM, Weight::Regular, t.text_tertiary());
        }

        // Tabs.
        let ty = bar_h();
        let mut tx = left();
        ctx.add(Node::Rect { rect: Rect::new(left(), ty, w - left(), tabs_h()), fill: t.bg_surface(), radius: 0.0 });
        for (i, tab) in s.tabs.iter().enumerate() {
            let tw = em(64.0) + em(7.5 * tab.title.chars().count() as f32);
            ctx.key(2000 + i as u64);
            let selected = s.active == Some(i);
            let id = ctx.push(Node::Rect { rect: Rect::new(tx, ty, tw, tabs_h()), fill: if selected { t.bg_canvas() } else { t.bg_surface() }, radius: 0.0 });
            ctx.on_click(id, plain(q, Act::Tab(i)));
            if selected {
                ctx.add(Node::Rect { rect: Rect::new(tx, ty, tw, em(2.0)), fill: t.accent_mark(), radius: 0.0 });
            }
            let ih = em(14.0) * 1.2;
            ctx.add(Node::Text {
                rect: Rect::new(tx + em(10.0), ty + (tabs_h() - ih) / 2.0, 0.0, ih),
                content: file_icon(&tab.title).to_string(),
                style: style(font::ICONS, 14.0, Weight::Regular, if selected { t.accent_fg() } else { t.text_tertiary() }),
            });
            text(ctx, tx + em(30.0), ty + tabs_h() / 2.0, &tab.title, type_size::SM, if selected { Weight::Medium } else { Weight::Regular },
                if selected { t.text_primary() } else { t.text_secondary() });
            ctx.key(1);
            let x_id = ctx.push(Node::Rect { rect: Rect::new(tx + tw - em(24.0), ty + em(7.0), em(18.0), em(18.0)), fill: Color::TRANSPARENT, radius: radius::SM });
            let hovered = ctx.is_hovered(x_id);
            if hovered {
                if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(x_id) {
                    *fill = t.state_hover();
                }
            }
            ctx.on_click(x_id, plain(q, Act::CloseTab(i)));
            if tab.dirty && !hovered {
                // Unsaved: a dot where the close mark goes, until it's pointed at.
                ctx.add(Node::Rect { rect: Rect::new(tx + tw - em(18.5), ty + tabs_h() / 2.0 - em(3.5), em(7.0), em(7.0)), fill: t.accent_mark(), radius: em(3.5) });
            } else {
                let xh = em(14.0) * 1.2;
                ctx.add(Node::Text {
                    rect: Rect::new(tx + tw - em(21.0), ty + (tabs_h() - xh) / 2.0, 0.0, xh),
                    content: phosphor::X.to_string(),
                    style: style(font::ICONS, 14.0, Weight::Regular, t.text_tertiary()),
                });
            }
            ctx.pop();
            ctx.pop();
            tx += tw + 1.0;
        }

        // The editor.
        if let Some(doc) = self.doc.get_cloned() {
            let q2 = q.clone();
            ctx.key(3000);
            CodeGrid::new(doc.buffer.clone(), doc.view.clone())
                .rect(er)
                .highlight(doc.spans.get_cloned())
                .marks(doc.marks.get_cloned())
                .breakpoints(doc.breakpoints.get_cloned())
                .stopped(doc.stopped.get_cloned())
                .off_breakpoints(doc.off_breakpoints.get_cloned())
                .note(doc.note.get_cloned())
                .menu(doc.menu.get_cloned())
                .tip(doc.tip.get_cloned())
                .on_menu_pick({
                    let q3 = q.clone();
                    Rc::new(move |i| push(&q3, Act::MenuPick(i)))
                })
                .intercept_keys(menu_keys(doc.menu.clone(), doc.tip.clone(), q.clone()))
                .on_point({
                    let q3 = q.clone();
                    let last = Rc::new(std::cell::Cell::new(None));
                    // Only a change of place is news.
                    Rc::new(move |at| if last.replace(at) != at { push(&q3, Act::DebugHover(at)) })
                })
                .on_gutter_click({
                    let q3 = q.clone();
                    Rc::new(move |line| push(&q3, Act::Breakpoint(line)))
                })
                .autofocus(true)
                .on_other_key(Rc::new(move |k, m, c| {
                    if let Some(a) = shortcut(k, m, c) {
                        push(&q2, a);
                    }
                }))
                .render(ctx);
        } else if s.ws.is_some() {
            text(ctx, er.x() + em(24.0), er.y() + em(32.0), "Open a file from the tree.", type_size::MD, Weight::Regular, t.text_secondary());
            text(ctx, er.x() + em(24.0), er.y() + em(60.0), "Ctrl+S saves · Ctrl+B builds · F12 goes to a definition · Ctrl+J shows output", type_size::SM, Weight::Regular, t.text_tertiary());
        }
        if let Some(hv) = &s.hover {
            let lines: Vec<&str> = hv.lines().take(12).collect();
            let hh = em(12.0) + lines.len() as f32 * em(19.0);
            let hw = (er.w() - em(48.0)).min(em(640.0));
            ctx.key(3100);
            let id = ctx.push(Node::Rect { rect: Rect::new(er.x() + em(24.0), er.y() + er.h() - hh - em(12.0), hw, hh), fill: t.bg_elevated(), radius: radius::SM });
            ctx.on_click(id, plain(q, Act::HidePanel));
            for (i, l) in lines.iter().enumerate() {
                mono(ctx, er.x() + em(32.0), er.y() + er.h() - hh - em(12.0) + em(15.0) + i as f32 * em(19.0), &fit(l, hw - em(16.0), type_size::SM), t.text_primary());
            }
            ctx.pop();
        }
        if let Some(old) = &s.renaming {
            // The rename bar, across the top of the editor.
            let (bx, by, bw, bh) = (er.x() + em(16.0), er.y() + em(8.0), (er.w() - em(32.0)).min(em(560.0)), em(44.0));
            ctx.key(3200);
            ctx.add(Node::Rect { rect: Rect::new(bx, by, bw, bh), fill: t.border_default(), radius: radius::SM });
            ctx.add(Node::Rect { rect: Rect::new(bx + stroke::DEFAULT, by + stroke::DEFAULT, (bw - 2.0 * stroke::DEFAULT).max(1.0), (bh - 2.0 * stroke::DEFAULT).max(1.0)), fill: t.bg_elevated(), radius: (radius::SM - stroke::DEFAULT).max(0.0) });
            text(ctx, bx + em(12.0), by + bh / 2.0, &fit(&format!("Rename {old} to"), em(150.0), type_size::SM), type_size::SM, Weight::Medium, t.text_primary());
            let fw = (bw - em(170.0) - em(190.0)).max(em(80.0));
            ctx.key(3201);
            let q3 = q.clone();
            TextField::new(self.rename_field.clone()).key(3201).at(bx + em(165.0), by + em(7.0)).width(fw).autofocus(true)
                .on_submit(move |text| push(&q3, Act::Rename(text.to_string()))).render(ctx);
            ctx.key(3202);
            let q4 = q.clone();
            let field = self.rename_field.clone();
            Button::secondary("Rename").active(true).at(bx + bw - em(184.0), by + em(7.0)).width(em(88.0))
                .on_click(move || push(&q4, Act::Rename(field.get_cloned().text().to_string()))).render(ctx);
            ctx.key(3203);
            Button::ghost("Cancel").at(bx + bw - em(90.0), by + em(7.0)).width(em(80.0)).on_click(plain(q, Act::CancelRename)).render(ctx);
        }
        }

        // The panel: output, problems or the debugger.
        if s.panel_open {
            // Under the editor, or across a full view.
            let pl = if s.view == Main::Code { left() } else { strip_w() };
            let py = er.y() + er.h();
            ctx.add(Node::Rect { rect: Rect::new(pl, py, w - pl, panel_of(&s)), fill: t.bg_surface(), radius: 0.0 });
            ctx.add(Node::Rect { rect: Rect::new(pl, py, w - pl, 1.0), fill: t.border_default(), radius: 0.0 });
            let mut panels: Vec<Panel> = vec![Panel::Output, Panel::Problems];
            let mut capsule_tabs: Vec<CapsuleTab> = vec![
                CapsuleTab::new("Output").icon(phosphor::CODE),
                CapsuleTab::new(format!("Problems ({})", s.problems.len())).icon(phosphor::WARNING),
            ];
            if s.debug.is_some() || !s.breakpoints.is_empty() {
                panels.push(Panel::Debug);
                capsule_tabs.push(CapsuleTab::new("Debug").icon(phosphor::BUG));
            }
            if !s.refs.is_empty() || s.panel == Panel::References {
                panels.push(Panel::References);
                capsule_tabs.push(CapsuleTab::new(format!("References ({})", s.refs.len())).icon(phosphor::MAGNIFYING_GLASS));
            }
            for (i, (_, title)) in s.plugin_panels.iter().enumerate().take(8) {
                panels.push(Panel::Plugin(i as u8));
                capsule_tabs.push(CapsuleTab::new(fit(title, em(160.0), type_size::SM)).icon(phosphor::PUZZLE_PIECE));
            }
            let active_idx = panels.iter().position(|p| *p == s.panel).unwrap_or(0);
            let active_tab = self.state.sibling(active_idx);
            let q_tabs = q.clone();
            ctx.key(4000);
            CapsuleTabs::new(active_tab, capsule_tabs)
                .at(pl + em(8.0), py + em(6.0))
                .max_width((w - pl - em(52.0)).max(em(120.0)))
                .on_change(move |idx| {
                    if let Some(&p) = panels.get(idx) {
                        push(&q_tabs, Act::Panel(p));
                    }
                })
                .render(ctx);
            ctx.key(4010);
            Button::ghost("Hide panel").compact().icon(phosphor::X).tooltip("Hide panel")
                .at(w - em(34.0), py + em(6.0)).width(HEADER_BTN_SIZE).on_click(plain(q, Act::HidePanel)).render(ctx);
            let body_y = py + em(42.0);
            let lines_fit = ((panel_h() - em(46.0)) / em(18.0)).floor().max(1.0) as usize;
            let width = w - pl - em(24.0);
            match s.panel {
                Panel::Output => {
                    let mut body_y = body_y;
                    let mut lines_fit = lines_fit;
                    if let Some(m) = s.moving.as_ref().filter(|m| m.dry_run) {
                        let y = body_y + em(10.0);
                        ctx.add(Node::Rect { rect: Rect::new(pl + em(8.0), body_y - em(8.0), width + em(8.0), em(36.0)), fill: t.accent_bg(), radius: radius::SM });
                        text(ctx, pl + em(16.0), y, &fit(&format!("Move {} into a worker, {}", m.from, m.worker), width - em(220.0), type_size::SM), type_size::SM, Weight::Medium, t.text_primary());
                        ctx.key(4032);
                        Button::secondary("Move").active(true).at(w - em(200.0), y - em(14.0)).width(em(80.0)).on_click(plain(q, Act::ConfirmMove(true))).render(ctx);
                        ctx.key(4033);
                        Button::ghost("Cancel").at(w - em(112.0), y - em(14.0)).width(em(90.0)).on_click(plain(q, Act::ConfirmMove(false))).render(ctx);
                        body_y += em(40.0);
                        lines_fit = lines_fit.saturating_sub(2).max(1);
                    } else if let (Some(folder), Some(ws)) = (&s.ask, &s.ws) {
                        // What atrium-run asks, as the Terminal asks it.
                        let y = body_y + em(10.0);
                        ctx.add(Node::Rect { rect: Rect::new(pl + em(8.0), body_y - em(8.0), width + em(8.0), em(36.0)), fill: t.accent_bg(), radius: radius::SM });
                        let (verb, yes) = if s.ask_debug { ("Debug", "Debug") } else { ("Run", "Run") };
                        text(ctx, pl + em(16.0), y, &format!("{ws} asks to {verb} {folder}"), type_size::SM, Weight::Medium, t.text_primary());
                        ctx.key(4030);
                        Button::secondary(yes).active(true).at(w - em(200.0), y - em(14.0)).width(em(80.0)).on_click(pressed(q, |t| Act::AnswerRun(Some(t)))).render(ctx);
                        ctx.key(4031);
                        Button::ghost("Cancel").at(w - em(112.0), y - em(14.0)).width(em(90.0)).on_click(plain(q, Act::AnswerRun(None))).render(ctx);
                        body_y += em(40.0);
                        lines_fit = lines_fit.saturating_sub(2).max(1);
                    }
                    let all: Vec<&str> = s.output.lines().collect();
                    for (i, l) in all.iter().skip(all.len().saturating_sub(lines_fit)).enumerate() {
                        mono(ctx, pl + em(12.0), body_y + i as f32 * em(18.0), &fit(l, width, type_size::SM), t.text_primary());
                    }
                }
                Panel::Debug => {
                    let area = Rect::new(pl, body_y - em(10.0), w - pl, py + panel_of(&s) - (body_y - em(10.0)));
                    crate::views::debug_panel(ctx, &s, q, &self.eval_field, &self.cond_field, &self.bp_chosen, area);
                }
                Panel::Plugin(_) => {
                    // The plugin's own window goes here; Artifex draws
                    // nothing of it.
                    ctx.key(5900);
                    let id = ctx.add(Node::Rect { rect: Rect::new(pl, body_y - em(10.0), w - pl, py + panel_of(&s) - (body_y - em(10.0))), fill: t.bg_surface(), radius: 0.0 });
                    ctx.slot(id, crate::plugins::PANEL_SLOT);
                }
                Panel::References => {
                    if s.refs.is_empty() {
                        text(ctx, pl + em(12.0), body_y, "No references found.", type_size::SM, Weight::Regular, t.text_tertiary());
                    }
                    for (i, (rel, line, col, src)) in s.refs.iter().take(lines_fit).enumerate() {
                        let y = body_y + i as f32 * em(18.0);
                        ctx.key(5500 + i as u64);
                        let id = ctx.push(Node::Rect { rect: Rect::new(pl + em(4.0), y - em(9.0), width, em(18.0)), fill: Color::TRANSPARENT, radius: 0.0 });
                        if ctx.is_hovered(id) {
                            if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(id) {
                                *fill = t.state_hover();
                            }
                        }
                        ctx.on_click(id, plain(q, Act::Reference(i)));
                        let place = format!("{rel}:{}:{}", line + 1, col + 1);
                        mono(ctx, pl + em(12.0), y, &place, t.info_fg());
                        let off = em(8.0) * place.chars().count() as f32 + em(24.0);
                        mono(ctx, pl + off, y, &fit(src.trim(), width - off, type_size::SM), t.text_primary());
                        ctx.pop();
                    }
                }
                Panel::Problems => {
                    if s.problems.is_empty() {
                        text(ctx, pl + em(12.0), body_y, "No problems from the last task.", type_size::SM, Weight::Regular, t.text_tertiary());
                    }
                    for (i, p) in s.problems.iter().take(lines_fit).enumerate() {
                        let y = body_y + i as f32 * em(18.0);
                        ctx.key(5000 + i as u64);
                        let id = ctx.push(Node::Rect { rect: Rect::new(pl + em(4.0), y - em(9.0), width, em(18.0)), fill: Color::TRANSPARENT, radius: 0.0 });
                        if ctx.is_hovered(id) {
                            if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(id) {
                                *fill = t.state_hover();
                            }
                        }
                        ctx.on_click(id, plain(q, Act::Problem(i)));
                        let c = match p.severity { Severity::Error => t.danger_fg(), Severity::Warning => t.warning_fg(), Severity::Note => t.info_fg() };
                        let place = format!("{}:{}:{}", p.file, p.line, p.col);
                        mono(ctx, pl + em(12.0), y, &place, c);
                        let off = em(8.0) * place.chars().count() as f32 + em(24.0);
                        text(ctx, pl + off, y, &fit(&p.message, width - off, type_size::SM), type_size::SM, Weight::Regular, t.text_primary());
                        ctx.pop();
                    }
                }
            }
        }

        // The status line (harmonized with atrium_chrome::StatusBar tokens).
        let sy = h - status_h();
        let ws_title = s.ws.as_deref().map(crate::title);
        let branch_label = s.git.as_ref().and_then(|g| {
            g.branch.as_ref().map(|b| {
                let mut label = b.clone();
                if g.ahead > 0 {
                    label.push_str(&format!(" ↑{}", g.ahead));
                }
                if g.behind > 0 {
                    label.push_str(&format!(" ↓{}", g.behind));
                }
                label
            })
        });
        let note_status = s.note.clone();
        let line_diag = if note_status.is_none() {
            s.diags.iter().find(|d| d.0 + 1 == s.caret.0).map(|d| (d.1, d.2.clone()))
        } else {
            None
        };
        let mut right = String::new();
        if s.active.is_some() {
            let errors = s.diags.iter().filter(|d| d.1 == Severity::Error).count();
            let warnings = s.diags.len() - errors;
            right.push_str(&format!("Ln {}, Col {}", s.caret.0, s.caret.1));
            if let Some(l) = s.lang {
                right.push_str(&format!("  ·  {l}"));
            }
            if errors + warnings > 0 {
                right.push_str(&format!("  ·  {errors} errors, {warnings} warnings"));
            }
        }
        let lsp_label = s.lsp.clone();

        let xs_st = style(font::SANS, type_size::XS, Weight::Regular, t.text_secondary());
        let ic_14 = style(font::ICONS, 14.0, Weight::Regular, t.text_secondary());
        let pulse_w = Node::measure_text(&phosphor::PULSE.to_string(), &ic_14).w;
        let right_w = if right.is_empty() { 0.0 } else { Node::measure_text(&right, &xs_st).w.ceil() };
        let lsp_w = lsp_label
            .as_ref()
            .map(|l| (pulse_w + space::XXS + Node::measure_text(l, &xs_st).w).ceil())
            .unwrap_or(0.0);
        let right_slot_w = if lsp_w > 0.0 && right_w > 0.0 {
            lsp_w + space::MD + right_w
        } else {
            lsp_w + right_w
        };

        let mut sb = StatusBar::new(Rect::new(0.0, sy, w, status_h())).left_slot(move |ctx, slot| {
            let t = ctx.theme;
            let smid = slot.y() + slot.h() * 0.5;
            let max_x = slot.x() + slot.w();
            let mut nx = slot.x();
            let icon_at = |ctx: &mut Ctx, x: f32, ch: char, color: Color| -> f32 {
                let st = style(font::ICONS, 14.0, Weight::Regular, color);
                let s = ch.to_string();
                let m = Node::measure_text(&s, &st);
                ctx.add(Node::Text {
                    rect: Rect::new(x, smid - m.h * 0.5, m.w, m.h),
                    content: s,
                    style: st,
                });
                m.w
            };
            if let Some(label) = &ws_title {
                let st = style(font::SANS, type_size::XS, Weight::Medium, t.text_secondary());
                let iw = icon_at(ctx, nx, phosphor::STACK_SIMPLE, t.accent_mark());
                nx += iw + space::XXS;
                let avail = (max_x - nx).max(0.0);
                let disp = truncate_to_width(label, &st, avail);
                if !disp.is_empty() {
                    let m = Node::measure_text(&disp, &st);
                    ctx.add(Node::Text { rect: Rect::new(nx, smid - m.h * 0.5, m.w, m.h), content: disp, style: st });
                    nx += m.w.ceil() + space::MD;
                }
            }
            if let Some(label) = &branch_label {
                if nx + em(28.0) < max_x {
                    let st = style(font::SANS, type_size::XS, Weight::Regular, t.text_secondary());
                    let iw = icon_at(ctx, nx, phosphor::GIT_BRANCH, t.text_secondary());
                    nx += iw + space::XXS;
                    let avail = (max_x - nx).max(0.0);
                    let disp = truncate_to_width(label, &st, avail);
                    if !disp.is_empty() {
                        let m = Node::measure_text(&disp, &st);
                        ctx.add(Node::Text { rect: Rect::new(nx, smid - m.h * 0.5, m.w, m.h), content: disp, style: st });
                        nx += m.w.ceil() + space::MD;
                    }
                }
            }
            if let Some((note, err)) = &note_status {
                if nx + em(24.0) < max_x {
                    let st = style(font::SANS, type_size::XS, Weight::Regular, if *err { t.danger_fg() } else { t.text_secondary() });
                    let disp = truncate_to_width(note, &st, (max_x - nx).max(0.0));
                    if !disp.is_empty() {
                        let m = Node::measure_text(&disp, &st);
                        ctx.add(Node::Text { rect: Rect::new(nx, smid - m.h * 0.5, m.w, m.h), content: disp, style: st });
                    }
                }
            } else if let Some((sev, msg)) = &line_diag {
                if nx + em(28.0) < max_x {
                    let c = if *sev == Severity::Error { t.danger_fg() } else { t.warning_fg() };
                    let iw = icon_at(ctx, nx, if *sev == Severity::Error { phosphor::WARNING_OCTAGON } else { phosphor::WARNING }, c);
                    nx += iw + space::XXS;
                    let st = style(font::SANS, type_size::XS, Weight::Regular, c);
                    let disp = truncate_to_width(msg, &st, (max_x - nx).max(0.0));
                    if !disp.is_empty() {
                        let m = Node::measure_text(&disp, &st);
                        ctx.add(Node::Text { rect: Rect::new(nx, smid - m.h * 0.5, m.w, m.h), content: disp, style: st });
                    }
                }
            }
        });
        if right_slot_w > 0.0 {
            sb = sb.right_slot(right_slot_w, move |ctx, slot| {
                let t = ctx.theme;
                let smid = slot.y() + slot.h() * 0.5;
                let mut cx = slot.x();
                if let Some(l) = &lsp_label {
                    let ist = style(font::ICONS, 14.0, Weight::Regular, t.success_fg());
                    let is = phosphor::PULSE.to_string();
                    let im = Node::measure_text(&is, &ist);
                    ctx.add(Node::Text { rect: Rect::new(cx, smid - im.h * 0.5, im.w, im.h), content: is, style: ist });
                    cx += im.w + space::XXS;
                    let st = style(font::SANS, type_size::XS, Weight::Regular, t.text_secondary());
                    let m = Node::measure_text(l, &st);
                    ctx.add(Node::Text { rect: Rect::new(cx, smid - m.h * 0.5, m.w, m.h), content: l.clone(), style: st });
                    cx += m.w.ceil() + space::MD;
                }
                if !right.is_empty() {
                    let st = style(font::SANS, type_size::XS, Weight::Regular, t.text_secondary());
                    let m = Node::measure_text(&right, &st);
                    ctx.add(Node::Text { rect: Rect::new(cx, smid - m.h * 0.5, m.w, m.h), content: right.clone(), style: st });
                }
            });
        }
        ctx.key(4900);
        sb.render(ctx);

        // New project (modal scrim with exclusive primary Create CTA).
        if s.creating {
            ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: t.scrim(), radius: 0.0 });
            let cw = em(460.0).min(w - em(32.0));
            let n = s.templates.len().max(1);
            let ch = em(220.0) + n as f32 * em(40.0);
            let (cx, cy) = ((w - cw) / 2.0, ((h - ch) / 2.0).max(em(16.0)));
            ctx.key(7000);
            ctx.push(Node::Rect { rect: Rect::new(cx, cy, cw, ch), fill: t.border_default(), radius: radius::MD });
            ctx.add(Node::Rect { rect: Rect::new(cx + stroke::DEFAULT, cy + stroke::DEFAULT, (cw - 2.0 * stroke::DEFAULT).max(1.0), (ch - 2.0 * stroke::DEFAULT).max(1.0)), fill: t.bg_elevated(), radius: (radius::MD - stroke::DEFAULT).max(0.0) });
            text(ctx, cx + em(20.0), cy + em(28.0), "New project", type_size::MD, Weight::Semibold, t.text_primary());
            text(ctx, cx + em(20.0), cy + em(52.0), "Made from an Atrium SDK template, in a folder of work.", type_size::SM, Weight::Regular, t.text_secondary());
            let mut y = cy + em(72.0);
            if s.templates.is_empty() {
                text(ctx, cx + em(20.0), y + em(18.0), "Asking the workspace for templates…", type_size::SM, Weight::Regular, t.text_tertiary());
            }
            for (i, (name, about)) in s.templates.iter().enumerate() {
                ctx.key(7100 + i as u64);
                let id = ctx.push(Node::Rect { rect: Rect::new(cx + em(12.0), y, cw - em(24.0), em(36.0)),
                    fill: if s.template == i { t.selection_idle() } else { Color::TRANSPARENT }, radius: radius::SM });
                ctx.on_click(id, plain(q, Act::Template(i)));
                text(ctx, cx + em(24.0), y + em(18.0), name, type_size::MD, Weight::Medium, t.text_primary());
                text(ctx, cx + em(110.0), y + em(18.0), &fit(about, cw - em(130.0), type_size::SM), type_size::SM, Weight::Regular, t.text_secondary());
                ctx.pop();
                y += em(40.0);
            }
            y += em(12.0);
            text(ctx, cx + em(20.0), y, "Folder name", type_size::SM, Weight::Medium, t.text_secondary());
            y += em(14.0);
            ctx.key(7200);
            TextField::new(self.new_name.clone()).placeholder("e.g. my-app").at(cx + em(20.0), y).width(cw - em(40.0)).render(ctx);
            y += em(52.0);
            ctx.key(7201);
            Button::primary("Create").at(cx + cw - em(220.0), y).width(em(100.0)).on_click(plain(q, Act::Create(String::new()))).render(ctx);
            ctx.key(7202);
            Button::ghost("Cancel").at(cx + cw - em(110.0), y).width(em(90.0)).on_click(plain(q, Act::CancelNew)).render(ctx);
            ctx.pop();
        }

        // The command palette (harmonized with atrium_chrome::CommandPalette
        // while preserving Artifex + plugin commands and s.palette trace shape).
        if let Some((_, rows)) = &s.palette {
            let total = rows.len();
            let sel = if total == 0 { 0 } else { self.palette_selected.get().min(total - 1) };
            let max_vis = DEFAULT_MAX_VISIBLE;
            let win_start = if total <= max_vis {
                0
            } else if sel >= max_vis {
                (sel + 1 - max_vis).min(total - max_vis)
            } else {
                0
            };
            let win_end = (win_start + max_vis).min(total);
            let visible: Vec<(usize, String, String)> = rows[win_start..win_end]
                .iter()
                .enumerate()
                .map(|(k, (label, hint))| (win_start + k, label.clone(), hint.clone()))
                .collect();
            let row_h = em(30.0);
            let pw = em(500.0).min((w - em(40.0)).max(em(280.0)));
            let rows_h = if visible.is_empty() { em(32.0) } else { visible.len() as f32 * row_h };
            let ph = em(58.0) + rows_h + space::XS;
            let px = ((w - pw) * 0.5).max(em(16.0));
            let py = (h * 0.12).max(bar_h() + em(8.0)).min((h - ph - em(16.0)).max(em(16.0)));
            let panel = Rect::new(px, py, pw, ph);

            let q_ov = q.clone();
            let pf = self.palette_field.clone();
            let psel = self.palette_selected.clone();
            ctx.overlay(move |ctx| {
                let t = ctx.theme;
                let scrim = ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: t.scrim(), radius: 0.0 });
                let psel_scrim = psel.clone();
                let q_scrim = q_ov.clone();
                ctx.on_click(scrim, move || {
                    psel_scrim.set(0);
                    push(&q_scrim, Act::ClosePalette);
                });

                ctx.key(3300);
                let card = ctx.push(Node::Rect { rect: panel, fill: t.border_default(), radius: radius::MD });
                ctx.on_click(card, || {});
                ctx.add(Node::Rect {
                    rect: Rect::new(
                        panel.x() + stroke::DEFAULT,
                        panel.y() + stroke::DEFAULT,
                        (panel.w() - 2.0 * stroke::DEFAULT).max(1.0),
                        (panel.h() - 2.0 * stroke::DEFAULT).max(1.0),
                    ),
                    fill: t.bg_elevated(),
                    radius: (radius::MD - stroke::DEFAULT).max(0.0),
                });

                // Card-level keyboard navigation fallback for headless/widget tests.
                let psel_nav = psel.clone();
                let q_nav = q_ov.clone();
                ctx.on_key(card, move |ev| {
                    let Event::Key { kind, key, .. } = ev else { return };
                    if !kind.pressed() {
                        return;
                    }
                    match key {
                        Key::Escape => {
                            psel_nav.set(0);
                            push(&q_nav, Act::ClosePalette);
                        }
                        Key::Down if total > 0 => {
                            let cur = psel_nav.get();
                            psel_nav.set(if cur + 1 >= total { 0 } else { cur + 1 });
                        }
                        Key::Up if total > 0 => {
                            let cur = psel_nav.get().min(total - 1);
                            psel_nav.set(if cur == 0 { total - 1 } else { cur - 1 });
                        }
                        _ => {}
                    }
                });

                let pad = space::SM;
                let iw = (panel.w() - 2.0 * pad).max(40.0);
                let search_ic_st = style(font::ICONS, 16.0, Weight::Regular, t.text_tertiary());
                let ic_s = phosphor::MAGNIFYING_GLASS.to_string();
                let ic_m = Node::measure_text(&ic_s, &search_ic_st);
                ctx.add(Node::Text {
                    rect: Rect::new(panel.x() + pad, panel.y() + pad + (32.0 - ic_m.h) * 0.5, ic_m.w, ic_m.h),
                    content: ic_s,
                    style: search_ic_st,
                });

                let tf_x = panel.x() + pad + ic_m.w + space::XS;
                let tf_w = (iw - ic_m.w - space::XS).max(40.0);
                let q_sub = q_ov.clone();
                let psel_sub = psel.clone();
                let q_esc = q_ov.clone();
                let psel_esc = psel.clone();
                ctx.key(3301);
                TextField::new(pf)
                    .key(3301)
                    .at(tf_x, panel.y() + pad)
                    .width(tf_w)
                    .placeholder("Type a command… (Enter to run, Esc to close)")
                    .autofocus(true)
                    .on_submit(move |_| {
                        if total > 0 {
                            let idx = psel_sub.get().min(total - 1);
                            push(&q_sub, Act::PaletteRun(idx));
                        } else {
                            push(&q_sub, Act::ClosePalette);
                        }
                        psel_sub.set(0);
                    })
                    .on_escape(move || {
                        psel_esc.set(0);
                        push(&q_esc, Act::ClosePalette);
                    })
                    .render(ctx);

                // Hairline separator below search input.
                let sep_y = panel.y() + em(50.0);
                ctx.add(Node::Rect {
                    rect: Rect::new(panel.x() + stroke::DEFAULT, sep_y, (panel.w() - 2.0 * stroke::DEFAULT).max(1.0), stroke::DEFAULT),
                    fill: t.border_default(),
                    radius: 0.0,
                });

                let mut ry = sep_y + 6.0;
                if visible.is_empty() {
                    text(ctx, panel.x() + pad, ry + em(14.0), "No matching commands", type_size::SM, Weight::Regular, t.text_secondary());
                } else {
                    for (abs_idx, label, hint) in visible {
                        let row_r = Rect::new(panel.x() + space::XS, ry, (panel.w() - 2.0 * space::XS).max(1.0), row_h);
                        let is_sel = abs_idx == sel;
                        ctx.key(3400 + abs_idx as u64);
                        let row_hit = ctx.add(Node::Rect { rect: row_r, fill: Color::TRANSPARENT, radius: radius::XS });
                        let hov = ctx.is_hovered(row_hit);
                        let row_bg = if is_sel { t.accent_bg() } else if hov { t.state_hover() } else { Color::TRANSPARENT };
                        if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(row_hit) {
                            *fill = row_bg;
                        }
                        // Stable 2 px left accent_mark indicator bar.
                        ctx.tree.insert(
                            Some(row_hit),
                            Node::Rect {
                                rect: Rect::new(row_r.x() + 2.0, row_r.y() + 5.0, 2.0, (row_r.h() - 10.0).max(2.0)),
                                fill: if is_sel { t.accent_mark() } else { Color::TRANSPARENT },
                                radius: 1.0,
                            },
                        );

                        let lx = row_r.x() + space::XS + 4.0;
                        let mut rx = row_r.x() + row_r.w() - space::XS;
                        if !hint.is_empty() {
                            let hst = style(font::MONO, type_size::SM, Weight::Regular, if is_sel { t.accent_fg() } else { t.text_tertiary() });
                            let hdisp = truncate_to_width(&hint, &hst, em(160.0));
                            let hm = Node::measure_text(&hdisp, &hst);
                            rx -= hm.w.ceil();
                            ctx.tree.insert(
                                Some(row_hit),
                                Node::Text {
                                    rect: Rect::new(rx, row_r.y() + (row_r.h() - hm.h) * 0.5, hm.w, hm.h),
                                    content: hdisp,
                                    style: hst,
                                },
                            );
                            rx -= space::SM;
                        }
                        let lst = style(
                            font::SANS,
                            type_size::SM,
                            if is_sel { Weight::Medium } else { Weight::Regular },
                            if is_sel { t.accent_fg() } else { t.text_primary() },
                        );
                        let ldisp = truncate_to_width(&label, &lst, (rx - lx).max(20.0));
                        let lm = Node::measure_text(&ldisp, &lst);
                        ctx.tree.insert(
                            Some(row_hit),
                            Node::Text {
                                rect: Rect::new(lx, row_r.y() + (row_r.h() - lm.h) * 0.5, lm.w, lm.h),
                                content: ldisp,
                                style: lst,
                            },
                        );
                        let q_row = q_ov.clone();
                        let psel_row = psel.clone();
                        ctx.on_click(row_hit, move || {
                            psel_row.set(0);
                            push(&q_row, Act::PaletteRun(abs_idx));
                        });
                        ry += row_h;
                    }
                }
                ctx.pop();
            });
        }

        // The workspace chooser, over everything.
        if s.choosing || (s.ws.is_none() && s.listed) {
            ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: t.scrim(), radius: 0.0 });
            let cw = em(420.0).min(w - em(32.0));
            let n = s.workspaces.len().max(1);
            let ch = em(110.0) + n as f32 * em(48.0);
            let (cx, cy) = ((w - cw) / 2.0, ((h - ch) / 2.0).max(em(16.0)));
            ctx.key(6000);
            ctx.push(Node::Rect { rect: Rect::new(cx, cy, cw, ch), fill: t.border_default(), radius: radius::MD });
            ctx.add(Node::Rect { rect: Rect::new(cx + stroke::DEFAULT, cy + stroke::DEFAULT, (cw - 2.0 * stroke::DEFAULT).max(1.0), (ch - 2.0 * stroke::DEFAULT).max(1.0)), fill: t.bg_elevated(), radius: (radius::MD - stroke::DEFAULT).max(0.0) });
            text(ctx, cx + em(20.0), cy + em(28.0), "Open a workspace", type_size::MD, Weight::Semibold, t.text_primary());
            text(ctx, cx + em(20.0), cy + em(52.0), "Artifex edits its work and runs its tools there.", type_size::SM, Weight::Regular, t.text_secondary());
            if s.workspaces.is_empty() {
                text(ctx, cx + em(20.0), cy + em(90.0), "No workspaces yet: make one in Workspaces.", type_size::SM, Weight::Regular, t.text_tertiary());
            }
            for (i, ws) in s.workspaces.iter().enumerate() {
                let y = cy + em(76.0) + i as f32 * em(48.0);
                text(ctx, cx + em(20.0), y + em(18.0), &crate::title(&ws.name), type_size::MD, Weight::Medium, t.text_primary());
                ctx.key(6100 + i as u64);
                if s.picked.contains(&ws.name) {
                    Button::secondary("Open").at(cx + cw - em(110.0), y + em(2.0)).width(em(90.0)).on_click(plain(q, Act::Use(ws.name.clone()))).render(ctx);
                } else {
                    let name = ws.name.clone();
                    Button::secondary("Allow").active(true).at(cx + cw - em(110.0), y + em(2.0)).width(em(90.0))
                        .on_click(pressed(q, move |t| Act::Pick(name.clone(), t))).render(ctx);
                }
            }
            if s.ws.is_some() {
                ctx.key(6900);
                Button::ghost("Cancel").at(cx + cw - em(110.0), cy + ch - em(40.0)).width(em(90.0)).on_click(plain(q, Act::CloseChooser)).render(ctx);
            }
            ctx.pop();
        } else if !s.listed {
            text(ctx, left() + em(24.0), bar_h() + em(48.0), "Asking for your workspaces…", type_size::SM, Weight::Regular, t.text_secondary());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(ctrl: bool, shift: bool) -> Modifiers {
        Modifiers { ctrl, shift, ..Modifiers::default() }
    }

    #[test]
    fn a_key_held_down_over_a_level_undoes_on_and_on_and_does_all_else_once() {
        let press = |kind, key, chars: &str| {
            let modifiers = Modifiers { ctrl: !chars.is_empty(), ..Modifiers::default() };
            level_key(&Event::Key { kind, key, modifiers, chars: chars.into() }, false).is_some()
        };
        for (key, chars) in [(Key::Delete, ""), (Key::End, ""), (Key::Char, "d"), (Key::Char, "s"), (Key::Char, "z")] {
            assert!(press(KeyEventKind::Down, key, chars), "{chars}");
            assert_eq!(press(KeyEventKind::Repeat, key, chars), chars == "z", "{chars}");
        }
    }

    #[test]
    fn shortcuts() {
        assert_eq!(shortcut(Key::Char, m(true, false), "s"), Some(Act::Save));
        assert_eq!(shortcut(Key::Char, m(true, false), "S"), Some(Act::Save));
        assert_eq!(shortcut(Key::Char, m(true, true), "M"), Some(Act::Panel(Panel::Problems)));
        assert_eq!(shortcut(Key::Char, m(true, true), "P"), Some(Act::Palette));
        assert_eq!(shortcut(Key::F(12), m(false, false), ""), Some(Act::Definition));
        assert_eq!(shortcut(Key::Char, m(false, false), "s"), None);
        assert_eq!(shortcut(Key::Char, m(true, false), " "), Some(Act::Complete));
        assert_eq!(shortcut(Key::Char, m(true, false), "."), Some(Act::QuickFix));
        assert_eq!(shortcut(Key::F(12), m(false, true), ""), Some(Act::References));
        assert_eq!(shortcut(Key::F(2), m(false, false), ""), Some(Act::StartRename));
        assert_eq!(shortcut(Key::Char, Modifiers { shift: true, alt: true, ..Modifiers::default() }, "F"), Some(Act::Format));
    }

    #[test]
    fn the_menu_takes_its_keys_first() {
        let menu = Mutable::new(Some(Menu { line: 0, col: 0, items: vec![("a".into(), String::new()), ("b".into(), String::new()), ("c".into(), String::new())], selected: 0 }));
        let tip = Mutable::new(Some(Tip { line: 0, col: 0, text: "f(x)".into(), bold: None }));
        let q: Queue = Default::default();
        let f = menu_keys(menu.clone(), tip.clone(), q.clone());
        let none = Modifiers::default();
        assert!(f(Key::Up, none, ""), "wraps to the last");
        assert_eq!(menu.get_cloned().unwrap().selected, 2);
        assert!(f(Key::Down, none, ""));
        assert_eq!(menu.get_cloned().unwrap().selected, 0);
        assert!(f(Key::PageDown, none, ""));
        assert_eq!(menu.get_cloned().unwrap().selected, 2);
        assert!(!f(Key::Char, none, "x"), "typing goes to the text");
        assert!(!f(Key::Down, m(true, false), ""));
        assert!(f(Key::Enter, none, ""));
        assert_eq!(q.lock().unwrap().drain(..).collect::<Vec<_>>(), vec![Act::MenuPick(2)]);
        assert!(f(Key::Escape, none, ""));
        assert!(menu.get_cloned().is_none());
        assert_eq!(q.lock().unwrap().drain(..).collect::<Vec<_>>(), vec![Act::MenuClose]);
        // No menu: Escape takes the tip away, then is the editor's again.
        assert!(!f(Key::Down, none, ""));
        assert!(f(Key::Escape, none, ""));
        assert!(tip.get_cloned().is_none());
        assert!(!f(Key::Escape, none, ""));
    }

    #[test]
    fn fitting() {
        assert_eq!(fit("short", 1000.0, 13.0), "short");
        assert!(fit(&"x".repeat(500), 100.0, 13.0).ends_with('…'));
    }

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
            "{ctx_label}: exceeded 7 chrome font atlas pages: {pages:?}"
        );
    }

    fn ws_info(name: &str) -> WorkspaceInfo {
        WorkspaceInfo {
            name: name.into(),
            toolchain: "rust".into(),
            persona: "personal".into(),
            network: "none".into(),
            uses: vec![],
            running: false,
            object_cache: false,
            hosts: vec![],
            hosts_default: false,
            screenshots: false,
        }
    }

    fn sample_state() -> State {
        State {
            listed: true,
            workspaces: vec![ws_info("proj"), ws_info("other")],
            picked: vec!["proj".into()],
            ws: Some("proj".into()),
            rows: vec![
                Row { rel: "src".into(), name: "src".into(), dir: true, open: true, depth: 0 },
                Row { rel: "src/main.rs".into(), name: "main.rs".into(), dir: false, open: false, depth: 1 },
            ],
            tabs: vec![
                Tab { rel: "src/main.rs".into(), title: "main.rs".into(), dirty: true },
                Tab { rel: "README.md".into(), title: "README.md".into(), dirty: false },
            ],
            active: Some(0),
            tasks: vec![
                Task { kind: crate::tasks::Kind::Run, label: "Run (cargo)".into(), argv: vec!["cargo".into(), "run".into()], cwd: String::new() },
                Task { kind: crate::tasks::Kind::Build, label: "Build (cargo)".into(), argv: vec!["cargo".into(), "build".into()], cwd: String::new() },
                Task { kind: crate::tasks::Kind::Test, label: "Test (cargo)".into(), argv: vec!["cargo".into(), "test".into()], cwd: String::new() },
            ],
            panel: Panel::Output,
            panel_open: true,
            output: "Compiling proj v0.1.0\nFinished dev\n".into(),
            problems: vec![Problem {
                file: "src/main.rs".into(),
                line: 4,
                col: 5,
                severity: Severity::Error,
                message: "expected `;`".into(),
            }],
            git: Some(git::Status {
                branch: Some("main".into()),
                ahead: 1,
                behind: 0,
                files: Default::default(),
            }),
            lsp: Some("rust-analyzer".into()),
            lang: Some("Rust"),
            caret: (4, 5),
            ..State::default()
        }
    }

    fn make_headless(
        s: State,
        size: (f32, f32),
        theme: pergola::theme::Semantic,
    ) -> (
        pergola::App<ArtifexView>,
        Mutable<State>,
        Mutable<usize>,
        Queue,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let dirty = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let state = Mutable::with_dirty(s, dirty.clone());
        let palette_selected = Mutable::with_dirty(0usize, dirty.clone());
        let queue: Queue = Default::default();
        let view = ArtifexView {
            state: state.clone(),
            new_name: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            eval_field: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            cond_field: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            bp_chosen: Mutable::with_dirty(None, dirty.clone()),
            rename_field: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            palette_field: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            level_field: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            palette_selected: palette_selected.clone(),
            doc: Mutable::with_dirty(None, dirty.clone()),
            size: Mutable::with_dirty(size, dirty.clone()),
            queue: queue.clone(),
        };
        let mut app = pergola::App::new_with_flag(view, dirty.clone());
        app.set_theme(theme);
        app.set_viewport(pergola::geom::Size::new(size.0, size.1));
        app.tick();
        (app, state, palette_selected, queue, dirty)
    }

    #[test]
    fn atrium_chrome_app_mark_budgets_and_light_dark() {
        for (name, theme) in [
            ("Light", pergola::theme::Semantic::LIGHT),
            ("Dark", pergola::theme::Semantic::DARK),
        ] {
            for (w, h) in [(1280.0, 720.0), (1024.0, 640.0)] {
                let mut s = sample_state();
                s.renaming = Some("count".into());
                s.ask = Some("app".into());
                let (app, _, _, _, _) = make_headless(s, (w, h), theme);
                let tree = app.tree();
                let ctx_label = format!("Artifex {name} {w}x{h}");

                // 1. AppMark(CODE) emblem rendered at far left of toolbar.
                let code_glyph = phosphor::CODE.to_string();
                let has_app_mark_bg = tree.iter().any(|(_, n)| match n {
                    Node::Rect { rect, fill, .. } => {
                        rect.x() < 40.0
                            && rect.y() < bar_h()
                            && approx_color(*fill, theme.brand_bg())
                    }
                    _ => false,
                });
                let has_app_mark_glyph = tree.iter().any(|(_, n)| match n {
                    Node::Text { rect, content, style } => {
                        rect.x() < 40.0
                            && rect.y() < bar_h()
                            && content == &code_glyph
                            && style.family == font::ICONS
                            && approx_color(style.color, theme.brand_fg())
                    }
                    _ => false,
                });
                assert!(has_app_mark_bg && has_app_mark_glyph, "{ctx_label}: missing AppMark(CODE)");

                // 2. Sole accent_fill CTA (Run) even with rename bar + ask banner open.
                let cta_count = count_accent_fill(tree, theme);
                assert_eq!(cta_count, 1, "{ctx_label}: expected exactly 1 accent_fill CTA (Run), got {cta_count}");

                // 3. Persistent chrome ops < 600 (doc is None -> no CodeGrid cells).
                let op_count = tree.iter().count();
                assert!(op_count < 600, "{ctx_label}: persistent chrome ops {op_count} >= 600");

                // 4. <= 7 chrome atlas pages, zero 10 pt chrome Sans.
                assert_chrome_atlas_budget(tree, &ctx_label);
            }
        }
    }

    #[test]
    fn atrium_single_accent_fill_across_views_and_modals_light_and_dark() {
        for (name, theme) in [
            ("Light", pergola::theme::Semantic::LIGHT),
            ("Dark", pergola::theme::Semantic::DARK),
        ] {
            // A. New project modal scrim: Create is exclusive primary CTA (Run suppressed).
            let mut s = sample_state();
            s.creating = true;
            s.templates = vec![("app".into(), "A desktop app".into())];
            let (app, _, _, _, _) = make_headless(s, (1280.0, 720.0), theme);
            assert_eq!(count_accent_fill(app.tree(), theme), 1, "{name} New project modal must have 1 CTA");
            assert_chrome_atlas_budget(app.tree(), &format!("{name} New project modal"));

            // B. Workspace chooser with multiple unpicked workspaces: 0 accent_fill CTAs.
            let mut s = sample_state();
            s.choosing = true;
            s.picked.clear();
            let (app, _, _, _, _) = make_headless(s, (1280.0, 720.0), theme);
            assert_eq!(count_accent_fill(app.tree(), theme), 0, "{name} Workspace chooser must have 0 CTAs");
            assert_chrome_atlas_budget(app.tree(), &format!("{name} Workspace chooser"));

            // C. Command palette open: 0 accent_fill CTAs, scrim, MONO 13 pt hints, <= 7 atlas pages.
            let mut s = sample_state();
            s.palette = Some((
                String::new(),
                vec![
                    ("Save".into(), "Ctrl+S".into()),
                    ("Count the TODOs".into(), "TODO lens".into()),
                ],
            ));
            let (app, _, _, _, _) = make_headless(s, (1280.0, 720.0), theme);
            let tree = app.tree();
            assert_eq!(count_accent_fill(tree, theme), 0, "{name} Palette must have 0 accent_fill CTAs");
            assert_chrome_atlas_budget(tree, &format!("{name} Palette"));
            assert!(
                tree.iter().any(|(_, n)| matches!(n, Node::Text { content, style, .. }
                    if content == "Ctrl+S" && style.family == font::MONO && (style.size - 13.0).abs() < 0.1)),
                "{name} Palette shortcut hint must render in MONO 13 pt"
            );
            assert!(
                tree.iter().any(|(_, n)| matches!(n, Node::Rect { fill, .. } if approx_color(*fill, theme.scrim()))),
                "{name} Palette must render semantic scrim backdrop"
            );

            // D. Plugins view with multiple off rows: <= 1 CTA (Run only).
            let mut s = sample_state();
            s.view = Main::Plugins;
            s.plugin_rows = vec![
                PluginRow { app: "org.a".into(), name: "A".into(), on: false, ..Default::default() },
                PluginRow { app: "org.b".into(), name: "B".into(), on: false, ..Default::default() },
            ];
            let (app, _, _, _, _) = make_headless(s, (1280.0, 720.0), theme);
            assert!(count_accent_fill(app.tree(), theme) <= 1, "{name} Plugins view exceeded 1 CTA");

            // E. Fuzz view with target + core crash + dry-run move preview: <= 1 CTA (Run only).
            let mut s = sample_state();
            s.view = Main::Fuzz;
            s.fuzz = Some(crate::fuzz::Fuzz {
                listed: true,
                on: false,
                targets: vec![crate::fuzz::Target { name: "parse".into(), core: true, about: "core".into() }],
                crashes: vec![crate::fuzz::Crash {
                    target: "parse".into(),
                    input: "crash-1".into(),
                    summary: "panic".into(),
                    frame: Some("src/main.rs:10".into()),
                    in_core: true,
                    binary: Some("bin".into()),
                    fix: None,
                }],
                ..Default::default()
            });
            s.moving = Some(crate::fuzz::Move {
                from: "crate::parse".into(),
                worker: "parser".into(),
                changed: vec!["create worker/src/lib.rs".into()],
                calls: vec![],
                core_call: String::new(),
                notes: vec![],
                dry_run: true,
            });
            let (app, _, _, _, _) = make_headless(s, (1280.0, 720.0), theme);
            assert!(count_accent_fill(app.tree(), theme) <= 1, "{name} Fuzz view exceeded 1 CTA");

            // F. Package view ready to build: <= 1 CTA (Run only).
            let mut s = sample_state();
            s.view = Main::Package;
            s.package = Some(crate::package::Package {
                project: "app".into(),
                id: "org.example.app".into(),
                name: "Example".into(),
                version: "0.1.0".into(),
                builder: Some(crate::package::Builder::Cargo),
                key: crate::package::Key::Found("k1".into()),
                build: crate::package::Build::Idle,
                tried: crate::package::Try::Idle,
            });
            let (app, _, _, _, _) = make_headless(s, (1280.0, 720.0), theme);
            assert!(count_accent_fill(app.tree(), theme) <= 1, "{name} Package view exceeded 1 CTA");

            // G. Inspect view with picking = true: <= 1 CTA (Run only).
            let mut s = sample_state();
            s.view = Main::Inspect;
            s.inspect = Some(crate::inspector::Inspect {
                app: "demo".into(),
                live: true,
                answers: true,
                picking: true,
                ..Default::default()
            });
            let (app, _, _, _, _) = make_headless(s, (1280.0, 720.0), theme);
            assert!(count_accent_fill(app.tree(), theme) <= 1, "{name} Inspect view exceeded 1 CTA");
        }
    }

    /// The button to the next level, in a window of 1280 by 720.
    const NEXT_LEVEL: (f32, f32) = (318.0, 70.0);

    #[test]
    fn the_level_view_lists_its_things_and_gives_the_picture_way_to_what_covers_it() {
        use crate::level::{LevelView, Picture, Thing, SLOT};
        let thing = |name: &str, light| Thing { name: name.into(), light, line: 0 };
        let mut v = LevelView { project: "game".into(), picture: Picture::Shown, ..Default::default() };
        v.things = (0..60).map(|i| thing(&format!("crate-{i}"), false)).chain([thing("lamp", true)]).collect();
        v.choose(vec!["crate-40".into()]);
        let mut s = sample_state();
        s.view = Main::Level;
        s.panel_open = false;
        s.level = Some(v);
        let shows = |app: &pergola::App<ArtifexView>, what: &str| app.tree().iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content == what));
        for (name, theme) in [("Light", pergola::theme::Semantic::LIGHT), ("Dark", pergola::theme::Semantic::DARK)] {
            for size in [(1280.0, 720.0), (1024.0, 640.0)] {
                let (app, state, _, queue, _) = make_headless(s.clone(), size, theme);
                assert!(count_accent_fill(app.tree(), theme) <= 1, "{name}: more than Run");
                assert_chrome_atlas_budget(app.tree(), name);
                // The chosen one is in the list's view, though far down it.
                assert!(shows(&app, "crate-40") && !shows(&app, "crate-0") && shows(&app, "Show in level.toml"));
                let area = Rect::new(strip_w(), bar_h(), size.0 - strip_w(), size.1 - status_h() - bar_h());
                assert_eq!(app.slot_rect(SLOT), Some(crate::views::level_picture(area)));
                drop((state, queue));
            }
        }
        // With its game running, the picture can show that instead, and the
        // values are said to be live.
        s.level.as_mut().unwrap().choose(vec![]);
        s.level.as_mut().unwrap().panel = vec![crate::properties::Entry::Head(crate::properties::VALUES.into())];
        let follow = |app: &pergola::App<ArtifexView>| app.tree().iter().find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "Follow the game" => Some(*rect),
            _ => None,
        });
        let (app, ..) = make_headless(s.clone(), (1280.0, 720.0), pergola::theme::Semantic::LIGHT);
        assert!(follow(&app).is_none() && !shows(&app, "Values, live in the running game"));
        s.level.as_mut().unwrap().game = Some(false);
        let (mut app, _, _, queue, _) = make_headless(s.clone(), (1280.0, 720.0), pergola::theme::Semantic::LIGHT);
        assert!(shows(&app, "Values, live in the running game"));
        // Where scripts/ludus-jail-gate.sh presses it.
        let at = pergola::geom::Point::new(1010.0, 66.0);
        app.handle_event(Event::PointerDown { at });
        app.handle_event(Event::PointerUp { at });
        app.tick();
        assert!(follow(&app).is_some() && queue.lock().unwrap().iter().any(|act| *act == Act::LevelFollow), "{:?}", follow(&app));
        s.level.as_mut().unwrap().game = None;
        // A game of several levels says which it is, and has the way on.
        assert!(!shows(&app, "first"));
        let v = s.level.as_mut().unwrap();
        v.further = vec!["2-marsh".into(), "3-mountain".into()];
        let (mut app, _, _, queue, _) = make_headless(s.clone(), (1280.0, 720.0), pergola::theme::Semantic::LIGHT);
        assert!(shows(&app, "first"));
        // Where scripts/ludus-jail-gate.sh presses it.
        let at = pergola::geom::Point::new(NEXT_LEVEL.0, NEXT_LEVEL.1);
        app.handle_event(Event::PointerDown { at });
        app.handle_event(Event::PointerUp { at });
        app.tick();
        assert!(queue.lock().unwrap().iter().any(|act| *act == Act::LevelOpen("2-marsh".into())), "{:?}", queue.lock().unwrap());
        s.level.as_mut().unwrap().at = "3-mountain".into();
        let (app, ..) = make_headless(s.clone(), (1024.0, 640.0), pergola::theme::Semantic::DARK);
        assert!(shows(&app, "3-mountain"));
        s.level.as_mut().unwrap().further.clear();
        s.level.as_mut().unwrap().at.clear();
        // The palette, over the view: the picture is away, and back after.
        let (mut app, state, ..) = make_headless(s.clone(), (1280.0, 720.0), pergola::theme::Semantic::LIGHT);
        state.set(State { palette: Some((String::new(), vec![])), ..s.clone() });
        app.tick();
        assert_eq!(app.slot_rect(SLOT), None);
        state.set(s.clone());
        app.tick();
        assert!(app.slot_rect(SLOT).is_some());
        // So is it while Run's question stands.
        state.set(State { ask: Some(".".into()), panel_open: true, ..s.clone() });
        app.tick();
        assert_eq!(app.slot_rect(SLOT), None);
        state.set(State { panel_open: true, ..s.clone() });
        app.tick();
        assert!(app.slot_rect(SLOT).is_some());
        // What went wrong is in words.
        let v = s.level.as_mut().unwrap();
        v.picture = Picture::Failed("no worker".into());
        v.error = Some("piece \"ball\": no node".into());
        let (app, ..) = make_headless(s, (1280.0, 720.0), pergola::theme::Semantic::LIGHT);
        assert!(shows(&app, "The level can't be shown: no worker") && shows(&app, "piece \"ball\": no node"));
    }

    #[test]
    fn a_row_of_the_levels_panel_is_typed_in_and_switched_where_it_stands() {
        use crate::level::{LevelView, Picture};
        use crate::properties::{Entry, Show};
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../sdk/templates/game/level.toml")).unwrap();
        let (level, things) = crate::level::read("", &text).unwrap();
        let file = ludus_level::Change { colour: Some([0.2, 0.4, 1.0]), roughness: Some(0.5), ..Default::default() };
        let ball = things.iter().find(|t| t.name == "ball").unwrap().name.clone();
        let surfaces = ludus_level::Surfaces { all: vec![ludus_level::Surface { piece: ball.clone(), material: "paint".into(), at: 0, file }] };
        let mut v = LevelView { project: "game".into(), picture: Picture::Shown, things, ..Default::default() };
        v.choose(vec![ball]);
        v.panel = crate::properties::entries(&level, v.leads(), &crate::properties::Cooked::new(surfaces, level.pieces.clone()));
        let mut s = sample_state();
        (s.view, s.panel_open, s.level) = (Main::Level, false, Some(v));
        let size = (1280.0, 720.0);
        let shows = |app: &pergola::App<ArtifexView>, what: &str| app.tree().iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content == what));
        for (name, theme) in [("Light", pergola::theme::Semantic::LIGHT), ("Dark", pergola::theme::Semantic::DARK)] {
            for size in [size, (1024.0, 640.0)] {
                let (app, ..) = make_headless(s.clone(), size, theme);
                assert!(count_accent_fill(app.tree(), theme) <= 1, "{name}: more than Run");
                assert_chrome_atlas_budget(app.tree(), name);
                assert!(shows(&app, "Show in level.toml") && shows(&app, "Place, m"), "{name}");
            }
        }
        let area = view_area(size.0, size.1, 0.0);
        let place = |v: &LevelView, label: &str| {
            let (_, rows) = crate::views::level_panel(v, area);
            let row = |i: usize| v.panel.get(i).and_then(Entry::row).filter(|row| row.label == label).cloned();
            rows.into_iter().find_map(|(i, at)| Some((row(i)?, at))).unwrap()
        };
        let press = |app: &mut pergola::App<ArtifexView>, x: f32, y: f32| {
            let at = pergola::geom::Point::new(x, y);
            app.handle_event(Event::PointerDown { at });
            app.handle_event(Event::PointerUp { at });
            app.tick();
        };
        let (mut app, state, _, queue, _) = make_headless(s.clone(), size, pergola::theme::Semantic::LIGHT);
        let asked = || queue.lock().unwrap().drain(..).collect::<Vec<_>>();
        let (at, r) = place(s.level.as_ref().unwrap(), "Place, m");
        press(&mut app, r.x() + r.w() - 40.0, r.y() + r.h() / 2.0);
        assert_eq!(asked(), [Act::LevelEdit(at.key.clone())]);
        // Its body is switched by the segment pressed.
        let (body, r) = place(s.level.as_ref().unwrap(), "Body");
        press(&mut app, r.x() + r.w() - 10.0, r.y() + r.h() / 2.0);
        assert_eq!(asked(), [Act::LevelSwitch(body.key, 3)]);
        // Being typed in, it has the keys: Enter gives, Escape leaves.
        s.level.as_mut().unwrap().editing = Some(at.key.clone());
        state.set(s.clone());
        app.tick();
        app.tick();
        let key = |key: Key, chars: &str| Event::Key { kind: KeyEventKind::Down, key, modifiers: Modifiers::default(), chars: chars.into() };
        app.handle_event(key(Key::Char, "7"));
        app.tick();
        app.handle_event(key(Key::Enter, ""));
        assert_eq!(asked(), [Act::LevelEnter("7".into())]);
        app.handle_event(key(Key::Escape, ""));
        assert_eq!(asked(), [Act::LevelLeave]);
        // The view's own steps by their keys; the field keeps its undo.
        let ctrl = |chars: &str| Event::Key { kind: KeyEventKind::Down, key: Key::Char, modifiers: m(true, false), chars: chars.into() };
        let none = Mutable::with_dirty(0usize, Arc::new(std::sync::atomic::AtomicBool::new(true)));
        assert!(handle_window_key(&ctrl("s"), &state, &none, &queue) && handle_window_key(&ctrl("r"), &state, &none, &queue) && !handle_window_key(&ctrl("z"), &state, &none, &queue));
        s.level.as_mut().unwrap().editing = None;
        state.set(s.clone());
        assert!(handle_window_key(&ctrl("z"), &state, &none, &queue) && handle_window_key(&ctrl("y"), &state, &none, &queue));
        assert_eq!(asked(), [Act::LevelSave, Act::Run, Act::LevelUndo, Act::LevelRedo]);
        use ludus_edit::Ask;
        for (event, act) in [(ctrl("d"), Act::LevelAsk(Ask::Copy)), (ctrl("a"), Act::LevelAll), (key(Key::Delete, ""), Act::LevelRemove), (key(Key::End, ""), Act::LevelAsk(Ask::Down))] {
            assert!(handle_window_key(&event, &state, &none, &queue));
            assert_eq!(asked(), [act]);
        }
        // And by their buttons at the panel's foot.
        app.tick();
        let (foot, _) = crate::views::level_panel(s.level.as_ref().unwrap(), area);
        for (i, act) in [Act::LevelAsk(Ask::Copy), Act::LevelAsk(Ask::Down), Act::LevelRemove].into_iter().enumerate() {
            press(&mut app, foot.x() + 188.0 + 32.0 * i as f32 + 14.0, foot.y() + foot.h() - 26.0);
            assert_eq!(asked(), [act]);
        }
        // Typed in, they are the field's.
        s.level.as_mut().unwrap().editing = Some(at.key.clone());
        state.set(s.clone());
        assert!(!handle_window_key(&key(Key::Delete, ""), &state, &none, &queue) && !handle_window_key(&ctrl("d"), &state, &none, &queue));
        s.level.as_mut().unwrap().editing = None;
        // Of the level, a light is added by its row's button.
        let mut bare = s.clone();
        let v = bare.level.as_mut().unwrap();
        v.choose(vec![]);
        v.panel = crate::properties::entries(&level, None, &Default::default());
        let (_, r) = place(v, "Lights");
        let (mut other, _, _, queue, _) = make_headless(bare, size, pergola::theme::Semantic::LIGHT);
        press(&mut other, r.x() + r.w() - 40.0, r.y() + r.h() / 2.0);
        assert_eq!(queue.lock().unwrap().drain(..).collect::<Vec<_>>(), [Act::LevelAsk(Ask::Light)]);
        s.view = Main::Code;
        state.set(s.clone());
        assert!(!handle_window_key(&ctrl("z"), &state, &none, &queue), "the code's own");
        // More rows than fit: the last is reached, and none is cut.
        let v = s.level.as_mut().unwrap();
        let row = v.panel.iter().find(|e| matches!(e.row(), Some(r) if matches!(r.show, Show::Typed { .. }))).cloned().unwrap();
        v.panel = vec![row; 40];
        v.panel_top = 1000;
        let (all, rows) = crate::views::level_panel(v, area);
        assert_eq!(rows.last().unwrap().0, 39);
        assert!(rows.len() > 5 && rows.iter().all(|(_, r)| r.y() > all.y() && r.y() + r.h() < all.y() + all.h() - 40.0));
    }

    /// The Level view's own buttons, in a window of 1280 by 720, where
    /// scripts/ludus-jail-gate.sh presses them: a new level, its name's
    /// Make, a piece from the art, and the art's second row.
    const NEW_LEVEL: (f32, f32) = (318.0, 70.0);
    const MAKE_LEVEL: (f32, f32) = (298.0, 112.0);
    const ADD_PIECE: (f32, f32) = (200.0, 112.0);
    const SECOND_ART: (f32, f32) = (150.0, 177.0);
    /// The same with other levels: the one before, a new one, and the
    /// form's Copy of this one.
    const LEVEL_BEFORE: (f32, f32) = (286.0, 70.0);
    const ONE_MORE_LEVEL: (f32, f32) = (254.0, 70.0);
    const COPY_LEVEL: (f32, f32) = (267.0, 152.0);

    #[test]
    fn a_new_level_is_named_and_a_piece_is_picked_from_the_art_in_the_level_view() {
        use crate::level::{Art, LevelView, Offer, Thing};
        let thing = |name: &str| Thing { name: name.into(), light: false, line: 0 };
        let mut s = sample_state();
        s.view = Main::Level;
        s.panel_open = false;
        s.level = Some(LevelView { project: "game".into(), things: vec![thing("crate"), thing("post"), thing("yard")], ..Default::default() });
        let (mut app, state, _, queue, _) = make_headless(s.clone(), (1280.0, 720.0), pergola::theme::Semantic::LIGHT);
        let shows = |app: &pergola::App<ArtifexView>, what: &str| app.tree().iter().find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == what => Some(*rect),
            _ => None,
        });
        let press = |app: &mut pergola::App<ArtifexView>, (x, y): (f32, f32)| {
            let at = pergola::geom::Point::new(x, y);
            app.handle_event(Event::PointerDown { at });
            app.handle_event(Event::PointerUp { at });
            app.tick();
            queue.lock().unwrap().drain(..).collect::<Vec<_>>()
        };
        assert_eq!(press(&mut app, NEW_LEVEL), [Act::LevelNew]);
        assert_eq!(press(&mut app, ADD_PIECE), [Act::LevelArt]);
        // Nothing is chosen: a row chooses, and has no way to join others.
        let row = |app: &pergola::App<ArtifexView>, name: &str| shows(app, name).map(|r| r.y() + r.h() / 2.0).unwrap();
        let y = row(&app, "post");
        assert_eq!(press(&mut app, (320.0, y)), [Act::LevelChoose(Some("post".into()))]);

        let v = s.level.as_mut().unwrap();
        v.choose(vec!["crate".into(), "post".into()]);
        state.set(s.clone());
        app.tick();
        assert!(shows(&app, "2 chosen; the rows are of post").is_some());
        let y = ["crate", "yard"].map(|name| row(&app, name));
        assert_eq!(press(&mut app, (320.0, y[1])), [Act::LevelAlso("yard".into())]);
        assert_eq!(press(&mut app, (320.0, y[0])), [Act::LevelAlso("crate".into())]);
        // One of several is chosen alone; alone, it is let go.
        assert_eq!(press(&mut app, (150.0, y[0])), [Act::LevelChoose(Some("crate".into()))]);

        // The name is typed over what is offered, and its keys are its own.
        let v = s.level.as_mut().unwrap();
        v.choose(vec![]);
        v.naming = Some(false);
        state.set(s.clone());
        app.tick();
        let key = |key: Key| Event::Key { kind: KeyEventKind::Down, key, modifiers: Default::default(), chars: String::new() };
        assert!(!handle_window_key(&key(Key::Delete), &state, &Mutable::with_dirty(0, Default::default()), &queue));
        assert!(matches!(&press(&mut app, MAKE_LEVEL)[..], [Act::LevelMake(_)]));
        assert!(shows(&app, "Copy of this one").is_some() && shows(&app, "crate").is_some());

        assert_eq!(press(&mut app, COPY_LEVEL), [Act::LevelNewCopy(true)]);
        let v = s.level.as_mut().unwrap();
        (v.further, v.at, v.naming) = (vec!["2-new".into()], "2-new".into(), None);
        state.set(s.clone());
        app.tick();
        assert_eq!(press(&mut app, LEVEL_BEFORE), [Act::LevelOpen(String::new())]);
        assert_eq!(press(&mut app, ONE_MORE_LEVEL), [Act::LevelNew]);

        // The art in the list's place, a file and what is in it.
        let v = s.level.as_mut().unwrap();
        v.naming = None;
        v.art = Some(Art { asking: true, ..Default::default() });
        state.set(s.clone());
        app.tick();
        assert!(shows(&app, "Looking for glTF files\u{2026}").is_some() && shows(&app, "crate").is_none());
        let offer = |node: Option<&str>, depth| Offer { file: "art/yard.glb".into(), node: node.map(Into::into), depth, problem: None };
        let bad = Offer { file: "bad.gltf".into(), node: None, depth: 0, problem: Some("no JSON".into()) };
        s.level.as_mut().unwrap().art = Some(Art { rows: vec![offer(None, 0), offer(Some("lid"), 1), bad], ..Default::default() });
        state.set(s.clone());
        app.tick();
        // Placing one leaves the level unsaved, and the rows where they are.
        for unsaved in [false, true] {
            s.level.as_mut().unwrap().unsaved = unsaved;
            state.set(s.clone());
            app.tick();
            assert_eq!(press(&mut app, SECOND_ART), [Act::LevelPiece("art/yard.glb".into(), Some("lid".into()))]);
        }
        assert!(app.tree().iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content.contains("changes that"))));
        let y = row(&app, "art/yard.glb");
        assert_eq!(press(&mut app, (150.0, y)), [Act::LevelPiece("art/yard.glb".into(), None)]);
        let y = row(&app, "bad.gltf: no JSON");
        assert_eq!(press(&mut app, (150.0, y)), []);
        assert_eq!(press(&mut app, ADD_PIECE), [Act::LevelArt]);
    }

    #[test]
    fn ctrl_shift_p_and_palette_keys_work_without_open_file_and_mark_dirty() {
        use std::sync::atomic::Ordering;
        // No open file, and on a non-CodeGrid view (Plugins).
        let mut s = sample_state();
        s.active = None;
        s.tabs.clear();
        s.view = Main::Plugins;
        let (_app, state, palette_selected, queue, dirty) =
            make_headless(s, (1280.0, 720.0), pergola::theme::Semantic::LIGHT);
        dirty.store(false, Ordering::SeqCst);

        // 1. Ctrl+Shift+P opens the palette even with no file open and non-CodeGrid view.
        let trigger = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Char,
            modifiers: m(true, true),
            chars: "P".into(),
        };
        assert!(handle_window_key(&trigger, &state, &palette_selected, &queue));
        assert_eq!(queue.lock().unwrap().drain(..).collect::<Vec<_>>(), vec![Act::Palette]);
        assert!(dirty.load(Ordering::SeqCst), "palette_selected mutation must mark dirty");

        // Populate palette rows (Artifex + plugin command) and test Up/Down/Enter/Esc.
        let mut st = state.get_cloned();
        st.palette = Some((
            String::new(),
            vec![
                ("Save".into(), "Ctrl+S".into()),
                ("Build".into(), "Ctrl+B".into()),
                ("Count the TODOs".into(), "TODO lens".into()),
            ],
        ));
        state.set(st);
        dirty.store(false, Ordering::SeqCst);

        let key_down = |key: Key| Event::Key {
            kind: KeyEventKind::Down,
            key,
            modifiers: Modifiers::default(),
            chars: String::new(),
        };
        // Down twice selects index 2 ("Count the TODOs").
        assert!(handle_window_key(&key_down(Key::Down), &state, &palette_selected, &queue));
        assert!(dirty.load(Ordering::SeqCst), "Down navigation must mark dirty");
        assert_eq!(palette_selected.get(), 1);
        assert!(handle_window_key(&key_down(Key::Down), &state, &palette_selected, &queue));
        assert_eq!(palette_selected.get(), 2);
        // Up wraps back to 1; Down wraps 2 -> 0 -> back to 2 with Up.
        assert!(handle_window_key(&key_down(Key::Down), &state, &palette_selected, &queue));
        assert_eq!(palette_selected.get(), 0);
        assert!(handle_window_key(&key_down(Key::Up), &state, &palette_selected, &queue));
        assert_eq!(palette_selected.get(), 2);

        // Regular typing is NOT swallowed so TextField receives it.
        let typing = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Char,
            modifiers: Modifiers::default(),
            chars: "t".into(),
        };
        assert!(!handle_window_key(&typing, &state, &palette_selected, &queue));

        // Enter runs the selected row (2) and resets selection to 0.
        assert!(handle_window_key(&key_down(Key::Enter), &state, &palette_selected, &queue));
        assert_eq!(queue.lock().unwrap().drain(..).collect::<Vec<_>>(), vec![Act::PaletteRun(2)]);
        assert_eq!(palette_selected.get(), 0);

        // Escape closes the palette.
        assert!(handle_window_key(&key_down(Key::Escape), &state, &palette_selected, &queue));
        assert_eq!(queue.lock().unwrap().drain(..).collect::<Vec<_>>(), vec![Act::ClosePalette]);
    }

    #[test]
    fn panel_capsule_tabs_switch_panel_and_status_bar_uses_atrium_tokens() {
        use std::sync::atomic::Ordering;
        let theme = pergola::theme::Semantic::LIGHT;
        let s = sample_state();
        let (mut app, _state, _psel, queue, dirty) = make_headless(s, (1280.0, 720.0), theme);
        let tree = app.tree();

        // StatusBar uses bg_surface fill + 1 px border_default top hairline at the bottom.
        let sy = 720.0 - status_h();
        assert!(
            tree.iter().any(|(_, n)| matches!(n, Node::Rect { rect, fill, .. }
                if (rect.y() - sy).abs() < 1.0 && rect.h() >= status_h() - 1.0 && approx_color(*fill, theme.bg_surface()))),
            "StatusBar must use bg_surface fill"
        );
        assert!(
            tree.iter().any(|(_, n)| matches!(n, Node::Rect { rect, fill, .. }
                if (rect.y() - sy).abs() < 1.0 && rect.h() <= 1.5 && approx_color(*fill, theme.border_default()))),
            "StatusBar must render 1 px border_default top hairline"
        );

        // Panel CapsuleTabs renders active pill with accent_mark micro-bar and switches panel on click.
        let er = editor_rect(1280.0, 720.0, panel_h());
        let py = er.y() + er.h();
        assert!(
            tree.iter().any(|(_, n)| matches!(n, Node::Rect { rect, fill, .. }
                if rect.y() >= py && rect.y() <= py + 40.0 && rect.h() <= 3.0 && approx_color(*fill, theme.accent_mark()))),
            "Bottom panel CapsuleTabs must render accent_mark micro-bar on active tab"
        );

        // Find the "Problems (1)" label inside the bottom panel CapsuleTabs and click it.
        let prob_rect = tree
            .iter()
            .find_map(|(_, n)| match n {
                Node::Text { rect, content, .. }
                    if content == "Problems (1)" && rect.y() >= py && rect.y() <= py + 40.0 =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("Problems (1) tab must appear in bottom panel CapsuleTabs");
        dirty.store(false, Ordering::SeqCst);
        let pt = pergola::geom::Point::new(
            prob_rect.x() + prob_rect.w() * 0.5,
            prob_rect.y() + prob_rect.h() * 0.5,
        );
        app.handle_event(Event::PointerDown { at: pt });
        app.handle_event(Event::PointerUp { at: pt });
        app.tick();
        assert!(dirty.load(Ordering::SeqCst) || !queue.lock().unwrap().is_empty());
        assert_eq!(
            queue.lock().unwrap().drain(..).collect::<Vec<_>>(),
            vec![Act::Panel(Panel::Problems)]
        );
    }
}
