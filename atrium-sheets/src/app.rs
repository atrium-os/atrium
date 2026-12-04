//! The window's contents: toolbar, formula bar, the grid, a status line.
//!
//! The view is plain Pergola and owns no I/O: buttons queue a [`Cmd`] for the event loop
//! (the binary, which talks to the picker), and grid actions change the [`Doc`] directly.
//! The same view runs headless in `examples/scroll_cost.rs`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use pergola::geom::Rect;
use pergola::node::Node;
use pergola::theme::{font, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::grid_view::col_name;
use pergola::text_edit::TextEdit;
use pergola::widgets::{Button, CellRange, GridAction, GridState, GridView, MenuButton, MenuState, ScrollState, TextField};
use pergola::{Color, Mutable, TextStyle};

use crate::doc::Doc;
use officina_grid::charts::{ChartKind, ChartText, Grouping, LegendPos};
use crate::source::SheetSource;

#[path = "authoring.rs"]
mod authoring;
pub use authoring::{AuthorCmd, OutlineCmd, Split};

/// The slot the system picker's sheet goes into.
pub const PICKER_SLOT: u64 = 1;
pub const TOOLBAR_H: f32 = officina_chrome::RIBBON_EXPANDED_H;
pub const FORMULA_H: f32 = 30.0;
pub const STATUS_H: f32 = officina_chrome::STATUS_BAR_COMPACT_H;
/// Height of the transient inline input bar rendered above the sheet-tab strip
/// whenever an inline editor (Rename, Comment, Goal Seek, Sort, etc.) is open.
pub const INLINE_BAR_H: f32 = 34.0;
/// The zoom's range, in percent, as Excel's.
pub const MIN_ZOOM: u16 = officina_grid::book::ZOOM_MIN;
pub const MAX_ZOOM: u16 = officina_grid::book::ZOOM_MAX;
/// One Zoom In or Zoom Out step, in percent.
pub const ZOOM_STEP: u16 = 10;

/// The View menu's window commands (Excel's New Window, Arrange All, View
/// Side by Side), on a second window into the same workbook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowCmd {
    New,
    /// Arrange the two windows side by side.
    Across,
    /// Arrange them one above the other.
    Stacked,
    /// View Side by Side: scroll together, or not.
    Sync,
    /// The other window becomes the active one.
    Switch,
    Close,
}

/// A window's grid state without its in-cell editor: switching windows
/// leaves an edit, as Excel commits nothing it wasn't told to.
fn not_editing(mut g: GridState) -> GridState {
    g.edit = None;
    g
}

/// How far apart the two windows' grid keys are, so a window keeps its
/// focus where it is on screen when it becomes the active one.
const WINDOW_KEY: u64 = 0x1000;
/// A window's caption strip, px.
const CAPTION_H: f32 = 20.0;

/// The second window: its own sheet, cursor and scroll on the live document.
pub struct Twin {
    source: Rc<crate::source::WindowSource>,
    scroll: Mutable<ScrollState>,
    state: Mutable<GridState>,
    /// Side by side (else one above the other).
    across: bool,
    /// Whether the active window is the first (left or top) one.
    first: bool,
    /// View Side by Side's synchronous scrolling.
    sync: bool,
    /// The scroll position both windows had at the last sync.
    synced: std::cell::Cell<Option<(f64, f64)>>,
    /// The active window's number (1 or 2), as Excel's "Book:2".
    number: u8,
}

impl Twin {
    /// The active and the other window's grid rectangles within `rect`,
    /// each below its caption.
    fn rects(&self, rect: Rect) -> (Rect, Rect) {
        let gap = 4.0;
        let (a, b) = if self.across {
            let w = ((rect.w() - gap) / 2.0).max(40.0);
            (Rect::new(rect.x(), rect.y(), w, rect.h()), Rect::new(rect.x() + w + gap, rect.y(), w, rect.h()))
        } else {
            let h = ((rect.h() - gap) / 2.0).max(40.0);
            (Rect::new(rect.x(), rect.y(), rect.w(), h), Rect::new(rect.x(), rect.y() + h + gap, rect.w(), h))
        };
        let under = |r: Rect| Rect::new(r.x(), r.y() + CAPTION_H, r.w(), (r.h() - CAPTION_H).max(20.0));
        if self.first { (under(a), under(b)) } else { (under(b), under(a)) }
    }

    /// Synchronous scrolling: whichever window moved since the last sync
    /// takes the other along.
    fn follow(&self, active: &Mutable<ScrollState>) {
        let (mut a, mut b) = (active.get(), self.scroll.get());
        let pos = |s: &ScrollState| (s.physics_x.y, s.physics.y);
        let last = self.synced.get();
        let (from_active, to) = match last {
            Some(l) if pos(&a) == l && pos(&b) != l => (false, pos(&b)),
            _ => (true, pos(&a)),
        };
        if from_active {
            if pos(&b) != to {
                b.physics_x.set_position(to.0);
                b.physics.set_position(to.1);
                self.scroll.set(b);
            }
        } else {
            a.physics_x.set_position(to.0);
            a.physics.set_position(to.1);
            active.set(a);
        }
        self.synced.set(Some(to));
    }
}

/// What the toolbar asks the event loop for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd {
    /// The fill options button pressed: its menu of ways to fill.
    FillOptions,
    /// A press on the status bar's summary: the menu of what it shows.
    StatsMenu,
    /// Cells were selected with the pointer: Format Painter paints them.
    Selected,
    /// Escape: Format Painter off.
    PainterOff,
    /// The view's zoom, in percent (10–400).
    Zoom(u16),
    /// Show or hide one of [`crate::data::STAT_NAMES`] in the status bar.
    StatsToggle(u8),
    /// Set, change or remove the document's password.
    PasswordOpen,
    /// The password bar's field submitted (to set, or to open a file).
    PasswordDone,
    PasswordClose,
    /// Closing with unsaved changes: save first (then close).
    CloseSave,
    /// Closing with unsaved changes: close without them.
    CloseDiscard,
    /// Closing with unsaved changes: keep the window open.
    CloseCancel,
    Open,
    RecoverWorkbook(Option<[u8; 16]>, Option<fresco_protocol::activation::Token>),
    NewWorkbook(Option<fresco_protocol::activation::Token>),
    RecentWorkbooks,
    Save,
    SaveAs,
    /// Print the sheet through the print sheet (Ctrl+P too).
    Print,
    Undo,
    Redo,
    /// F4: the last repeatable command again, on the selection.
    Repeat,
    /// Drop the file's macros (kept inert; never run).
    RemoveMacros,
    /// A Data menu command, on the selection.
    Data(crate::data::DataCmd),
    Author(AuthorCmd),
    /// A press in the Compare with… pane.
    Review(crate::review::ReviewCmd),
    /// A press on the sheet tabs or their rename bar.
    Tab(crate::tabs::TabCmd),
    /// The picked chart: its kind ([`ChartKind::ALL`]).
    ChartKind(usize),
    /// A slicer's or timeline's button (its float key).
    SlicerPress(u64),
    /// Its legend: none, or at [`LEGENDS`].
    ChartLegend(usize),
    /// Side by side, stacked, stacked to 100 %.
    ChartGroup(usize),
    /// Its title from the chart bar's field.
    ChartTitle,
    ChartDelete,
    /// Lets the chart go.
    ChartDone,
    /// The value list of filter column `col`, opened.
    FilterOpen(u32, u32),
    /// The filter panel's condition chosen (an index of `data::FILTER_CONDS`).
    FilterCond(usize),
    /// The filter panel's second condition chosen (0: none).
    FilterCond2(usize),
    /// The filter panel's two conditions joined by or (`true`) or and.
    FilterJoin(bool),
    /// The filter panel's Date is choice: an index of [`crate::data::DATE_RULES`].
    FilterDate(usize),
    /// The filter panel's colour choice: an index of its `colors`.
    FilterColor(usize),
    /// A Format menu command on the selection.
    Format(crate::format::FormatCmd),
    /// The text or fill colour bar closed.
    ColorBarClose,
    /// The colour bar's hex field submitted.
    ColorHex,
    /// The value list: value `i` of the column chosen or not.
    FilterToggle(usize),
    /// Every value the search shows chosen (`true`) or none of them.
    FilterAll(bool),
    FilterApply,
    FilterCancel,
    /// The data validation panel.
    Valid(ValidCmd),
    /// The open rule panel's Apply To field takes the grid's selection.
    UseSelection,
    /// The validation list: item `i` (of those the search shows) typed into
    /// the cell; closed.
    ListPick(usize),
    ListCancel,
    /// The custom lists panel: forget list `.0`; closed.
    ListsForget(usize),
    ListsClose,
    /// The Name Manager panel.
    Names(crate::data::NamesCmd),
    /// The Watch Window.
    Watch(crate::formulas::WatchCmd),
    /// Workbook Statistics closed.
    StatsClose,
    /// The Document Inspector: Remove All for a finding, or closed.
    InspectRemove(crate::checks::Finding),
    InspectClose,
    /// The conditional-format panel.
    Cond(CondCmd),
    /// The pivot field list.
    Pivot(PivotCmd),
    /// Toggle the universal Command Palette (`Ctrl+Shift+P`).
    TogglePalette,
    /// Collapse or expand the 2-tier Ribbon (`Ctrl+F1`).
    ToggleRibbon,
    /// Open or close the collapsible Right Inspector (`Ctrl+Alt+I`).
    ToggleInspector,
    /// Show or hide the Formula Bar (View tab).
    ToggleFormulaBar,
    /// Font family chosen from `FontCluster` (index into `chrome::FONT_FAMILIES`).
    FontFamily(usize),
    /// Exact font size chosen from `FontCluster` `Stepper` (points).
    FontSizePt(u16),
    /// Border preset chosen from `BorderZonePicker`.
    BorderPreset(officina_chrome::BorderPreset),
    /// AutoSum split-button aggregate (`0=SUM, 1=AVERAGE, 2=COUNT, 3=MIN, 4=MAX`).
    AutoAgg(u8),
    /// One-click visual Conditional Formatting preset `(kind, choice)`.
    CondPreset(usize, usize),
    /// One-click visual Sparkline preset (`0=Line, 1=Column, 2=WinLoss`).
    SparkPreset(u8),
    /// Name Box submitted (navigate via Go To).
    NameBoxGo,
    /// Formula bar clicked to begin editing the cursor cell.
    FormulaStartEdit,
    /// Formula bar Commit (`✓` or Enter).
    FormulaCommit,
    /// Formula bar Cancel (`×` or Esc).
    FormulaCancel,
}

/// What the pivot field list asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PivotCmd {
    /// Source field `f` picked.
    Pick(u32),
    /// The picked field to an area, or out of the pivot.
    To(Option<crate::pivotpane::Area>),
    Earlier,
    Later,
    /// Value field `k` summed by [`Agg::ALL`](officina_grid::pivot::Agg::ALL)`[i]`.
    Agg(usize, usize),
    Totals(crate::pivotpane::Totals),
    Close,
}

/// The pivot field list's width, at the window's right over the grid.
pub const PIVOT_W: f32 = 340.0;
/// A field's row in it.
pub const PIVOT_ROW_H: f32 = 28.0;
/// Value fields whose summary the pane offers to change.
pub const PIVOT_AGG_ROWS: usize = 4;
const AGG_NAMES: [&str; 11] = ["Sum", "Count", "Average", "Max", "Min", "Product", "Count Numbers", "StdDev", "StdDevp", "Var", "Varp"];

/// What the conditional-format panel asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CondCmd {
    /// Row `i` of the rules over the selection picked.
    Pick(usize),
    New,
    Edit,
    Delete,
    Up,
    Down,
    Close,
    /// The rule's kind ([`crate::condfmt::KINDS`]).
    Kind(usize),
    /// Its comparison, scale, colour or set ([`crate::condfmt::choices`]).
    Choice(usize),
    /// Its look ([`crate::condfmt::LOOKS`]).
    Look(usize),
    Reverse,
    IconOnly,
    Stop,
    Save,
    /// Back to the list without saving.
    Back,
}

/// The data validation panel's controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidCmd {
    /// What the cells allow ([`crate::validation::ALLOWS`]), the comparison
    /// ([`crate::validation::OPS`]), the error style ([`crate::validation::STYLES`]).
    Allow(usize),
    Op(usize),
    Style(usize),
    Blank,
    Dropdown,
    Prompt,
    Error,
    Save,
    /// The rule being changed, deleted.
    Remove,
    Close,
}

/// The conditional-format panel's width, at the window's right over the grid.
pub const COND_W: f32 = 360.0;
/// A rule's row in its list.
pub const COND_ROW_H: f32 = 44.0;

/// The value list's width, at the window's right over the grid.
pub const FILTER_W: f32 = 300.0;
/// A value's row in the list.
pub const FILTER_ROW_H: f32 = 28.0;

/// The Paste Special bar's choices of what to paste, as Excel lists them.
const PASTE_WHATS: [(&str, officina_grid::clip::What); 9] = {
    use officina_grid::clip::What;
    [("All", What::All), ("Values", What::Values), ("Formulas", What::Formulas), ("Formats", What::Formats), ("Comments", What::Comments), ("Values+Fmt", What::ValuesNumFmt), ("Formulas+Fmt", What::FormulasNumFmt), ("No Borders", What::NoBorders), ("Widths", What::Widths)]
};

/// A validation rule's list, to pick the cell's value from (§16.83).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ListPanel {
    pub open: bool,
    pub kind: ListKind,
    pub sheet: u16,
    pub row: u32,
    pub col: u32,
    pub items: Vec<String>,
}

/// What a pick from the list panel does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ListKind {
    /// Types the item into its cell (a validation list).
    #[default]
    Choose,
    /// `NAME(` into the cell's formula (Shift+F3).
    Function,
    /// A table total row cell's function ([`crate::data::TOTAL_FUNCTIONS`]).
    Total,
    /// The name into the cell's formula (F3).
    Name,
}

impl ListPanel {
    /// The items the search `q` shows (ignoring case), by index.
    pub fn shown(&self, q: &str) -> Vec<usize> {
        let q = q.trim().to_lowercase();
        (0..self.items.len()).filter(|&i| q.is_empty() || self.items[i].to_lowercase().contains(&q)).collect()
    }
}

/// The value list of a filter column: what Apply keeps.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FilterPanel {
    pub open: bool,
    row: u32,
    /// The column, of the sheet.
    pub col: u32,
    /// The header's text, for the panel's title.
    pub title: String,
    /// Each distinct shown text and how many rows show it.
    pub values: Vec<(String, u32)>,
    /// Chosen, by value.
    pub on: Vec<bool>,
    /// The condition instead of picked values: an index of
    /// [`crate::data::FILTER_CONDS`], 0 for picking values.
    pub cond: usize,
    /// A second condition (0: none), joined by and, or by or with `or`.
    pub cond2: usize,
    pub or: bool,
    /// The colours a colour condition offers ([`crate::data::column_colors`]).
    pub colors: Vec<Option<u32>>,
}

impl FilterPanel {
    /// The values the search `q` shows (ignoring case), by index.
    pub fn shown(&self, q: &str) -> Vec<usize> {
        let q = q.trim().to_lowercase();
        (0..self.values.len()).filter(|&i| q.is_empty() || self.values[i].0.to_lowercase().contains(&q)).collect()
    }
}

/// Legend places the chart bar offers, after None.
pub const LEGENDS: [(&str, LegendPos); 4] = [("Right", LegendPos::Right), ("Bottom", LegendPos::Bottom), ("Top", LegendPos::Top), ("Left", LegendPos::Left)];

/// The chart bar's height (over the formula bar and the grid's top).
pub const CHART_BAR_H: f32 = 48.0;

fn kind_name(k: ChartKind) -> &'static str {
    match k {
        ChartKind::Column => "Column",
        ChartKind::Bar => "Bar",
        ChartKind::Line => "Line",
        ChartKind::Area => "Area",
        ChartKind::Scatter => "Scatter",
        ChartKind::Pie => "Pie",
        ChartKind::Doughnut => "Doughnut",
        ChartKind::Radar => "Radar",
        ChartKind::Bubble => "Bubble",
        ChartKind::Stock => "Stock",
        ChartKind::Waterfall => "Waterfall",
        ChartKind::Histogram => "Histogram",
        ChartKind::BoxWhisker => "Box & Whisker",
    }
}

/// The password bar: asking for a protected file's password, or for the
/// document's new one.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PasswordBar {
    pub open: bool,
    pub prompt: String,
    /// Setting the document's password (else opening a file).
    pub setting: bool,
}

/// What the view shows besides the document.
#[derive(Debug, Clone, Default)]
pub struct Ui {
    /// The picker is up (its slot is placed over the window).
    pub asking: bool,
}

/// Cheap to clone: every field is shared.
#[derive(Clone)]
pub struct Sheets {
    authoring: authoring::Authoring,
    pub chrome: crate::chrome::ChromeState,
    pub launcher: bool,
    pub pending_books: Mutable<Vec<portcullis_ipc::PendingWorkbook>>,
    pub doc: Rc<RefCell<Doc>>,
    pub source: Rc<SheetSource>,
    pub scroll: Mutable<ScrollState>,
    pub grid: Mutable<GridState>,
    pub ui: Mutable<Ui>,
    /// Bumped after every change to the document, so the view renders again.
    pub rev: Mutable<u64>,
    pub cmds: Arc<Mutex<Vec<Cmd>>>,
    /// The window's size in px.
    pub size: Rc<Cell<(f32, f32)>>,
    /// The Data menu's open state.
    pub data_menu: Mutable<MenuState>,
    /// The fill options button's menu.
    pub fill_menu: Mutable<MenuState>,
    /// The custom lists panel is open.
    pub lists_open: Mutable<bool>,
    /// The Name Manager panel is open.
    pub names_open: Mutable<bool>,
    /// The Watch Window is open.
    pub watch_open: Mutable<bool>,
    /// Workbook Statistics is showing.
    pub stats_open: Mutable<bool>,
    /// The Document Inspector is showing.
    pub inspect_open: Mutable<bool>,
    /// A second window on the workbook (New Window), while open.
    twin: Rc<RefCell<Option<Twin>>>,
    pub password: Mutable<PasswordBar>,
    pub password_text: Mutable<TextEdit>,
    pub chart_title: Mutable<TextEdit>,
    /// The chart whose title the field holds.
    pub chart_loaded: Rc<Cell<Option<u64>>>,
    pub chart_kind_menu: Mutable<MenuState>,
    pub chart_legend_menu: Mutable<MenuState>,
    pub chart_group_menu: Mutable<MenuState>,
    pub filter: Mutable<FilterPanel>,
    pub filter_search: Mutable<TextEdit>,
    /// The filter panel's condition menu and what is typed for it.
    pub filter_cond_menu: Mutable<MenuState>,
    pub filter_a: Mutable<TextEdit>,
    pub filter_b: Mutable<TextEdit>,
    /// The filter panel's second condition's value, and its menu.
    pub filter_c: Mutable<TextEdit>,
    pub filter_cond2_menu: Mutable<MenuState>,
    pub filter_scroll: Mutable<ScrollState>,
    /// Asking whether to save before the window closes.
    pub closing: Mutable<bool>,
    pub(crate) import_notes_open: Mutable<bool>,
    pub(crate) import_note: Mutable<usize>,
    pub cond: Mutable<crate::condfmt::CondPanel>,
    /// Compare with…: the pane, and the other copy it compares with.
    pub review: Mutable<crate::review::ReviewPane>,
    pub theirs: Rc<RefCell<Option<officina_grid::Workbook>>>,
    pub review_scroll: Mutable<ScrollState>,
    review_detail_scroll: Mutable<ScrollState>,
    /// Its Apply To field and the rule's two value fields.
    pub cond_range: Mutable<TextEdit>,
    pub cond_a: Mutable<TextEdit>,
    pub cond_b: Mutable<TextEdit>,
    pub cond_kind_menu: Mutable<MenuState>,
    pub cond_choice_menu: Mutable<MenuState>,
    pub cond_look_menu: Mutable<MenuState>,
    pub pivot_pane: Mutable<crate::pivotpane::PivotPane>,
    pub pivot_scroll: Mutable<ScrollState>,
    pub pivot_agg_menus: Rc<Vec<Mutable<MenuState>>>,
    /// The first sheet tab drawn, and the rename bar (open, and its field).
    pub tab_first: Mutable<u16>,
    pub renaming: Mutable<bool>,
    /// The tab colour bar is showing.
    pub coloring: Mutable<bool>,
    pub rename_text: Mutable<TextEdit>,
    /// The comment bar: the cell it writes the comment of (sheet, row,
    /// column), and its field (lines shown joined by ¶).
    pub commenting: Mutable<Option<(u16, u32, u32)>>,
    thread_edit: Mutable<Option<crate::comment::ThreadEdit>>,
    mention_people: Mutable<Option<Arc<crate::comment::People>>>,
    mention_query: Mutable<TextEdit>,
    pub comment_text: Mutable<TextEdit>,
    /// The link bar: the cell it writes the link of, and its field.
    pub linking: Mutable<Option<(u16, u32, u32)>>,
    pub link_text: Mutable<TextEdit>,
    /// The Go To bar is open, and what is typed in it.
    pub going: Mutable<bool>,
    /// The Format menu, and the colour bar (for the fill when true) when open.
    pub format_menu: Mutable<MenuState>,
    pub color_bar: Mutable<Option<bool>>,
    pub goto_text: Mutable<TextEdit>,
    /// The Custom Format bar is open, with its code field.
    pub coding: Mutable<bool>,
    pub code_text: Mutable<TextEdit>,
    /// The colour bar's field for a colour typed as #RRGGBB.
    pub hex_text: Mutable<TextEdit>,
    /// The Define Name bar is open, with its name field.
    pub naming: Mutable<bool>,
    /// The Custom Sort bar is open, with its field.
    pub sorting: Mutable<bool>,
    pub sort_text: Mutable<TextEdit>,
    /// Data ▸ Goal Seek's bar: `goal, cell`.
    pub seeking: Mutable<bool>,
    pub seek_text: Mutable<TextEdit>,
    /// The last command F4 repeats.
    pub last_repeat: Cell<Option<Cmd>>,
    /// The status bar's selection summary, kept until the document, sheet or
    /// selection changes.
    stats_cache: Rc<RefCell<Option<((u64, u16, CellRange, u8), Option<String>)>>>,
    /// Which summaries the status bar shows (bits of `data::STAT_NAMES`), and its menu.
    pub stats_shown: Rc<Cell<u8>>,
    pub stats_menu: Mutable<MenuState>,
    /// Where the summary was drawn (x, y, width), to put its menu by it.
    pub(crate) stats_at: Rc<Cell<(f32, f32, f32)>>,
    /// Format Painter, on: the copied cells and where they were, and whether
    /// it stays on after painting.
    pub painter: Rc<RefCell<Option<(Rc<officina_grid::clip::Clip>, officina_grid::Rect, bool)>>>,
    /// The Rotation Angle bar is open, with its field.
    pub angling: Mutable<bool>,
    pub angle_text: Mutable<TextEdit>,
    /// The bar that asks how to run Text to Columns at… or Remove
    /// Duplicates by… (the command it is for), and what was typed.
    pub splitting: Mutable<Option<crate::data::DataCmd>>,
    pub split_text: Mutable<TextEdit>,
    /// The bar renames this Name Manager row rather than naming the selection.
    pub name_rename: Mutable<Option<usize>>,
    /// The name bar changes what the name `name_rename` holds refers to,
    /// rather than renaming it.
    pub name_refers: Mutable<bool>,
    pub name_text: Mutable<TextEdit>,
    /// The exact-size bar: sheet, rows (else columns), first and last.
    pub size_bar: Mutable<Option<(u16, bool, u32, u32)>>,
    /// The Paste Special bar, open with its choices.
    pub paste_bar: Mutable<Option<officina_grid::clip::Special>>,
    pub size_text: Mutable<TextEdit>,
    pub list: Mutable<ListPanel>,
    pub valid: Mutable<crate::validation::Panel>,
    pub valid_text: Rc<Vec<Mutable<TextEdit>>>,
    pub valid_menus: Rc<Vec<Mutable<MenuState>>>,
    pub list_search: Mutable<TextEdit>,
    pub list_scroll: Mutable<ScrollState>,
    /// The activation of the press on Open Link, for the link opener.
    pub link_press: Rc<Cell<Option<fresco_protocol::activation::Token>>>,
    /// The link opener's answer, from its thread.
    pub opened: Arc<Mutex<Option<Result<(), String>>>>,
}

impl Sheets {
    pub fn new(mut doc: Doc, scroll: Mutable<ScrollState>, grid: Mutable<GridState>, ui: Mutable<Ui>, rev: Mutable<u64>, size: (f32, f32)) -> Self {
        // A file may open on a hidden sheet: show the first that shows.
        if doc.wb.sheet(doc.sheet).sheet_hidden {
            if let Some(s) = (0..doc.wb.sheet_count() as u16).find(|&s| !doc.wb.sheet(s).sheet_hidden) {
                doc.sheet = s;
            }
        }
        let doc = Rc::new(RefCell::new(doc));
        let source = Rc::new(SheetSource::new(doc.clone()));
        let comment_text = rev.sibling(TextEdit::new(""));
        let menu = || rev.sibling(MenuState::default());
        Self {
            data_menu: menu(),
            fill_menu: menu(),
            chart_kind_menu: menu(),
            chart_legend_menu: menu(),
            chart_group_menu: menu(),
            cond_kind_menu: menu(),
            cond_choice_menu: menu(),
            cond_look_menu: menu(),
            pivot_agg_menus: Rc::new((0..PIVOT_AGG_ROWS).map(|_| menu()).collect()),
            valid_menus: Rc::new((0..3).map(|_| menu()).collect()),
            format_menu: menu(),
            stats_menu: menu(),
            filter_cond_menu: menu(),
            filter_cond2_menu: menu(),
            authoring: authoring::Authoring::new(&rev), chrome: crate::chrome::ChromeState::new(&rev), launcher: false, pending_books: Mutable::new(Vec::new()), doc, source, scroll, grid, ui, rev, cmds: Arc::new(Mutex::new(Vec::new())), size: Rc::new(Cell::new(size)), lists_open: Mutable::new(false), names_open: Mutable::new(false), password: Mutable::new(PasswordBar::default()), password_text: Mutable::new(TextEdit::new("").secret(true)), chart_title: Mutable::new(TextEdit::new("")), chart_loaded: Rc::new(Cell::new(None)), filter: Mutable::new(FilterPanel::default()), filter_search: Mutable::new(TextEdit::new("")), filter_scroll: Mutable::new(ScrollState::default()), closing: Mutable::new(false), import_notes_open: Mutable::new(false), import_note: Mutable::new(0), cond: Mutable::new(crate::condfmt::CondPanel::default()), review: Mutable::new(crate::review::ReviewPane::default()), theirs: Rc::new(RefCell::new(None)), review_scroll: Mutable::new(ScrollState::default()), review_detail_scroll: Mutable::new(ScrollState::default()), cond_range: Mutable::new(TextEdit::new("")), cond_a: Mutable::new(TextEdit::new("")), cond_b: Mutable::new(TextEdit::new("")), pivot_pane: Mutable::new(crate::pivotpane::PivotPane::default()), pivot_scroll: Mutable::new(ScrollState::default()), tab_first: Mutable::new(0), renaming: Mutable::new(false), coloring: Mutable::new(false), rename_text: Mutable::new(TextEdit::new("")), commenting: Mutable::new(None), thread_edit: Mutable::new(None), mention_people: Mutable::new(None), mention_query: Mutable::new(TextEdit::new("")), comment_text, linking: Mutable::new(None), link_text: Mutable::new(TextEdit::new("")), size_bar: Mutable::new(None), paste_bar: Mutable::new(None), size_text: Mutable::new(TextEdit::new("")), link_press: Rc::new(Cell::new(None)), opened: Arc::new(Mutex::new(None)), list: Mutable::new(ListPanel::default()), valid: Mutable::new(crate::validation::Panel::default()), valid_text: Rc::new((0..crate::validation::FIELDS).map(|_| Mutable::new(TextEdit::new(""))).collect()), list_search: Mutable::new(TextEdit::new("")), list_scroll: Mutable::new(ScrollState::default()), going: Mutable::new(false), color_bar: Mutable::new(None), goto_text: Mutable::new(TextEdit::new("")), coding: Mutable::new(false), code_text: Mutable::new(TextEdit::new("")), hex_text: Mutable::new(TextEdit::new("")), naming: Mutable::new(false), sorting: Mutable::new(false), sort_text: Mutable::new(TextEdit::new("")), seeking: Mutable::new(false), seek_text: Mutable::new(TextEdit::new("")), last_repeat: Cell::new(None), stats_cache: Rc::new(RefCell::new(None)), stats_shown: Rc::new(Cell::new(crate::data::STATS_DEFAULT)), stats_at: Rc::new(Cell::new((0.0, 0.0, 0.0))), painter: Rc::new(RefCell::new(None)), angling: Mutable::new(false), angle_text: Mutable::new(TextEdit::new("")), splitting: Mutable::new(None), split_text: Mutable::new(TextEdit::new("")), name_rename: Mutable::new(None), name_refers: Mutable::new(false), name_text: Mutable::new(TextEdit::new("")), filter_a: Mutable::new(TextEdit::new("")), filter_b: Mutable::new(TextEdit::new("")), filter_c: Mutable::new(TextEdit::new("")), watch_open: Mutable::new(false), stats_open: Mutable::new(false), inspect_open: Mutable::new(false), twin: Rc::new(RefCell::new(None)) }
    }

    /// Escape closes an open palette, formula edit, or authoring panel before reaching the worksheet.
    pub fn authoring_escape(&self) -> Option<Cmd> {
        if self.password.get_cloned().open || self.closing.get() || self.ui.get_cloned().asking {
            return None;
        }
        if self.chrome.palette.is_open() {
            return Some(Cmd::TogglePalette);
        }
        if self.chrome.formula_editing.get() {
            return Some(Cmd::FormulaCancel);
        }
        if self.painter.borrow().is_some() {
            return Some(Cmd::PainterOff);
        }
        // A typed bar (Themes…, Solver…, Sort…, Goal Seek…, a name) closes as its Cancel does.
        if self.splitting.get().is_some() || self.sorting.get() || self.angling.get() {
            return Some(Cmd::Tab(crate::tabs::TabCmd::SplitCancel));
        }
        if self.seeking.get() {
            return Some(Cmd::Tab(crate::tabs::TabCmd::SeekCancel));
        }
        if self.naming.get() {
            return Some(Cmd::Tab(crate::tabs::TabCmd::NameCancel));
        }
        self.authoring.escape().map(Cmd::Author)
    }

    /// Handles Pergola `Event::Key` shortcuts for Command Palette (`Ctrl+Shift+P`),
    /// Ribbon collapse (`Ctrl+F1`), and Right Inspector (`Ctrl+Alt+I`), plus
    /// Command Palette keyboard navigation while open.
    ///
    /// Preserves all Excel/Sheets shortcuts (`Ctrl+K` Hyperlink, `Ctrl+0` Hide Cols,
    /// `Ctrl+-` Delete Cells, `Ctrl++` Insert Cells, `Ctrl+Alt+=/-` Zoom, `Ctrl+P` Print).
    pub fn handle_chrome_key(&self, ev: &pergola::event::Event) -> bool {
        use pergola::event::{Event, Key, KeyEventKind};
        if self.launcher || self.password.get_cloned().open || self.closing.get() || self.ui.get_cloned().asking {
            return false;
        }
        if self.chrome.palette.is_open() {
            let entries = crate::chrome::build_palette_entries(self);
            if let Some(chosen) = self.chrome.palette.handle_key(ev, &entries) {
                if let Some(cmd) = chosen {
                    crate::chrome::push_cmd(&self.cmds, cmd);
                }
                self.changed();
                return true;
            }
        }
        if officina_chrome::CommandPaletteState::is_trigger_shortcut(ev) {
            self.chrome.palette.toggle();
            self.changed();
            return true;
        }
        if self.chrome.ribbon.handle_shortcut(ev) {
            self.changed();
            return true;
        }
        if let Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Char,
            modifiers,
            chars,
        } = ev
        {
            if (modifiers.ctrl || modifiers.meta)
                && modifiers.alt
                && !modifiers.shift
                && chars.eq_ignore_ascii_case("i")
            {
                self.chrome.inspector.toggle();
                self.changed();
                return true;
            }
        }
        false
    }

    /// A key for the whole window (its USB HID usage and Fresco's modifier
    /// bits): Excel's file, find, print and Name Manager keys, plus Officina's
    /// Command Palette (`Ctrl+Shift+P`), Ribbon fold (`Ctrl+F1`), and Inspector
    /// (`Ctrl+Alt+I`). A cell being edited is entered first, as Excel does.
    /// None leaves the key to the view.
    pub fn window_key(&self, usage: u16, modifiers: u8) -> Option<Cmd> {
        const CTRL: u8 = 0b0001_0001;
        const SHIFT: u8 = 0b0010_0010;
        const ALT: u8 = 0b0100_0100;
        const GUI: u8 = 0b1000_1000;
        const ALT_GUI: u8 = 0b1100_1100;
        // Ctrl+Alt+F9 (Excel's full calculation) is F9 here: F9 already does everything.
        let modifiers = if usage == 0x42 && modifiers & CTRL != 0 && modifiers & ALT != 0 && modifiers & (SHIFT | GUI) == 0 { 0 } else { modifiers };
        let blocked = self.password.get_cloned().open || self.closing.get() || self.ui.get_cloned().asking;
        // Ctrl+Alt+= and Ctrl+Alt+-: Excel's zoom in and out (the cell being edited stays).
        if !blocked && !self.launcher && matches!(usage, 0x2d | 0x2e) && modifiers & CTRL != 0 && modifiers & ALT != 0 && modifiers & GUI == 0 {
            return Some(Cmd::Data(if usage == 0x2e { crate::data::DataCmd::ZoomIn } else { crate::data::DataCmd::ZoomOut }));
        }
        // Ctrl+Alt+I: Toggle Right Inspector (without disturbing an active cell edit).
        if !blocked && !self.launcher && usage == 0x0c && modifiers & CTRL != 0 && modifiers & ALT != 0 && modifiers & (SHIFT | GUI) == 0 {
            return Some(Cmd::ToggleInspector);
        }
        if blocked || modifiers & ALT_GUI != 0 {
            return None;
        }
        let (ctrl, shift) = (modifiers & CTRL != 0, modifiers & SHIFT != 0);
        let editing = self.grid.get_cloned().edit.is_some();
        // F3 and Shift+F3 add to a formula being typed: the editor stays.
        if !ctrl && usage == 0x3c && !self.launcher {
            return Some(Cmd::Data(if shift { crate::data::DataCmd::InsertFunction } else { crate::data::DataCmd::PasteName }));
        }
        // Ctrl+Shift+P: Command Palette (matched BEFORE Ctrl+P Print; does not force-commit).
        if !self.launcher && usage == 0x13 && ctrl && shift {
            return Some(Cmd::TogglePalette);
        }
        // Ctrl+F1: Fold / Unfold Ribbon.
        if !self.launcher && usage == 0x3a && ctrl && !shift {
            return Some(Cmd::ToggleRibbon);
        }
        let cmd = match (usage, ctrl, shift) {
            // F9 (also Ctrl+Alt+F9) and Shift+F9; not while editing, where
            // Excel would work out part of the formula.
            (0x42, false, _) if self.launcher || editing => return None,
            (0x42, false, false) => Cmd::Data(crate::data::DataCmd::CalculateNow),
            (0x42, false, true) => Cmd::Data(crate::data::DataCmd::CalculateSheet),
            (0x12, true, false) => Cmd::Open,
            (0x11, true, false) => Cmd::NewWorkbook(pergola::clipboard::current_activation()),
            _ if self.launcher => return None,
            (0x16, true, false) => Cmd::Save,
            (0x45, false, false) => Cmd::SaveAs,
            (0x13, true, false) => Cmd::Print,
            (0x09 | 0x0b, true, _) => Cmd::Author(AuthorCmd::FindOpen),
            (0x3c, true, false) => Cmd::Data(crate::data::DataCmd::NameManager),
            (0x3c, true, true) => Cmd::Data(crate::data::DataCmd::CreateNames),
            _ => return None,
        };
        let mut grid = self.grid.get_cloned();
        if let Some(edit) = grid.edit.take() {
            Sheets::act(&self.doc, &self.source, &self.rev, GridAction::Commit { row: grid.cursor.0, col: grid.cursor.1, text: edit.text().to_owned() });
            self.grid.set(grid);
        }
        Some(cmd)
    }

    /// The picked chart's index, if a chart is picked and still there.
    pub fn picked_chart(&self) -> Option<usize> {
        let k = self.grid.get_cloned().picked? as usize;
        (k < self.doc.borrow().wb.charts().len()).then_some(k)
    }

    /// Changes the picked chart through `f` (one undo step).
    fn change_chart(&self, label: &str, f: impl FnOnce(&mut officina_grid::charts::Chart)) {
        let Some(i) = self.picked_chart() else { return };
        let mut d = self.doc.borrow_mut();
        let mut all = d.wb.charts().to_vec();
        let before = all[i].clone();
        f(&mut all[i]);
        if all[i] != before {
            d.run(label, vec![officina_grid::ops::GridOp::Charts(all)]);
        }
    }

    /// Opens the value list of filter column `col`, or says why not.
    pub fn choose_values(&self, col: u32) {
        self.choose_values_at(self.grid.get_cloned().cursor.0, col);
    }

    fn choose_values_at(&self, row: u32, col: u32) {
        let got = crate::data::column_values(&self.doc.borrow(), row, col);
        match got {
            Ok(v) => {
                let d = self.doc.borrow();
                let r0 = crate::data::filter_header(&d, row, col).unwrap_or(row);
                let head = d.wb.formatted(officina_grid::addr::CellAddr::new(d.sheet, r0, col)).text;
                drop(d);
                let title = if head.trim().is_empty() { format!("Column {}", col_name(col)) } else { format!("{} · {}", col_name(col), head.trim()) };
                let on = v.iter().map(|x| x.2).collect();
                // A condition the panel makes is shown as it is.
                let pc = {
                    let d = self.doc.borrow();
                    crate::data::column_cond(&d, row, col).unwrap_or_default()
                };
                let colors = if matches!(pc.kind, crate::data::FILL_COND | crate::data::FONT_COND) { crate::data::column_colors(&self.doc.borrow(), row, col, pc.kind == crate::data::FILL_COND) } else { Vec::new() };
                self.filter.set(FilterPanel { open: true, row, col, title, values: v.into_iter().map(|x| (x.0, x.1)).collect(), on, cond: pc.kind, cond2: pc.kind2, or: pc.or, colors });
                self.filter_a.set(TextEdit::new(&pc.a));
                self.filter_b.set(TextEdit::new(&pc.b));
                self.filter_c.set(TextEdit::new(&pc.c));
                self.filter_search.set(TextEdit::new(""));
                self.filter_scroll.set(ScrollState::default());
            }
            Err(e) => self.doc.borrow_mut().status = e,
        }
        self.changed();
    }

    /// The value list's choice as the filter, and the list closed.
    pub fn apply_values(&self) {
        let p = self.filter.get_cloned();
        if !p.open {
            return;
        }
        if p.cond > 0 {
            let cond2 = if crate::data::filter_cond_joins(p.cond) { p.cond2 } else { 0 };
            let made = crate::data::filter_cond2(&crate::data::PanelCond {
                kind: p.cond, a: self.filter_a.get_cloned().text().into(), b: self.filter_b.get_cloned().text().into(),
                kind2: cond2, c: self.filter_c.get_cloned().text().into(), or: p.or,
            });
            match made {
                Ok(c) => {
                    crate::data::set_condition(&mut self.doc.borrow_mut(), p.row, p.col, c);
                    self.filter.set(FilterPanel::default());
                }
                Err(why) => self.doc.borrow_mut().status = why,
            }
            self.changed();
            return;
        }
        if !p.on.iter().any(|&o| o) {
            self.doc.borrow_mut().status = "Choose at least one value to show.".into();
            self.changed();
            return;
        }
        let keep: Vec<String> = p.values.iter().zip(&p.on).filter(|(_, &o)| o).map(|(v, _)| v.0.clone()).collect();
        let every = keep.len() == p.values.len();
        crate::data::keep_values(&mut self.doc.borrow_mut(), p.row, p.col, keep, every);
        self.filter.set(FilterPanel::default());
        self.changed();
    }

    /// Opens the field list of the pivot at the cursor, or says why not.
    pub fn open_pivot_pane(&self) {
        let (r, c) = self.grid.get_cloned().cursor;
        let here = {
            let d = self.doc.borrow();
            crate::pivotpane::pivot_here(&d.wb, d.sheet, r, c)
        };
        match here {
            Some(i) => {
                self.filter.set(FilterPanel::default());
                self.cond.set(crate::condfmt::CondPanel::default());
                self.pivot_scroll.set(ScrollState::default());
                self.pivot_pane.set(crate::pivotpane::PivotPane { open: true, pivot: i, picked: None, error: String::new() });
            }
            None => self.doc.borrow_mut().status = "Put the cursor in a pivot table or its source data first.".into(),
        }
        self.changed();
    }

    /// Runs a press in the pivot field list.
    pub fn pivot_cmd(&self, c: PivotCmd) {
        use crate::pivotpane as pp;
        let mut p = self.pivot_pane.get_cloned();
        if !p.open {
            return;
        }
        let i = p.pivot;
        let r = {
            let mut d = self.doc.borrow_mut();
            match c {
                PivotCmd::Pick(f) => {
                    p.picked = Some(f);
                    Ok(())
                }
                PivotCmd::To(a) => p.picked.map_or(Ok(()), |f| pp::place(&mut d, i, f, a)),
                PivotCmd::Earlier | PivotCmd::Later => p.picked.map_or(Ok(()), |f| pp::shift(&mut d, i, f, c == PivotCmd::Earlier)),
                PivotCmd::Agg(k, a) => pp::set_agg(&mut d, i, k, officina_grid::pivot::Agg::ALL[a.min(10)]),
                PivotCmd::Totals(t) => pp::toggle(&mut d, i, t),
                PivotCmd::Close => {
                    p = pp::PivotPane::default();
                    Ok(())
                }
            }
        };
        p.error = r.err().unwrap_or_default();
        self.pivot_pane.set(p);
        self.changed();
    }

    /// Compares this workbook with `theirs` (named `name`) and lists what
    /// differs in the Compare pane.
    pub fn compare_with(&self, name: &str, theirs: officina_grid::Workbook) {
        let mut p = crate::review::ReviewPane { open: true, name: name.to_string(), ..Default::default() };
        p.refresh(&self.doc.borrow().wb, &theirs);
        *self.theirs.borrow_mut() = Some(theirs);
        self.cond.set(crate::condfmt::CondPanel::default());
        self.pivot_pane.set(crate::pivotpane::PivotPane::default());
        self.filter.set(FilterPanel::default());
        self.doc.borrow_mut().status = p.summary() + ".";
        self.review.set(p);
        self.review_scroll.set(ScrollState::default());
        self.changed();
    }

    fn start_tracking(&self) {
        if self.doc.borrow().wb.tracked_cells().is_some() {
            self.review_tracked();
            return;
        }
        let result = self.doc.borrow_mut().start_tracking(&comment_author());
        self.set_status(match result {
            Ok(()) => "Tracking cell changes from this version.",
            Err(error) => error,
        });
    }

    fn review_tracked(&self) {
        use crate::review::{merge_error, ReviewMode};
        let result = {
            let d = self.doc.borrow();
            d.wb.tracked_cells().map(|set| (set.author().to_string(), set.changes(&d.wb)))
        };
        match result {
            Some((author, Ok(changes))) => self.open_cell_review(ReviewMode::Tracked { author }, String::new(), changes),
            Some((_, Err(error))) => self.set_status(merge_error(error)),
            None => self.set_status("Start tracking cell changes first."),
        }
    }

    pub fn merge_copies(&self, name: &str, base: &officina_grid::Workbook, incoming: officina_grid::Workbook) {
        use crate::review::{merge_error, ReviewMode};

        let mut d = self.doc.borrow_mut();
        let result = crate::review::merge(&mut d, base, incoming);
        let (other, conflicts, count, structural) = match result {
            Ok(result) => result,
            Err(error) => {
                drop(d);
                self.set_status(merge_error(error));
                return;
            }
        };
        let sheets = (0..d.wb.sheet_count() as u16).map(|s| d.wb.sheet_name(s)).collect();
        let revision = d.edits;
        drop(d);
        self.open_cell_review(ReviewMode::Merge { sheets, revision }, name.into(), conflicts);
        *self.theirs.borrow_mut() = Some(other);
        let summary = self.review.get_cloned().summary();
        if structural {
            self.set_status(format!("Merged row and column changes with {count} independent changes. {summary}."));
        } else {
            self.set_status(format!("{count} independent changes applied. {summary}."));
        }
    }

    fn open_cell_review(&self, mode: crate::review::ReviewMode, name: String, changes: Vec<officina_grid::compare::Change>) {
        let mut pane = crate::review::ReviewPane { open: true, mode, name, ..Default::default() };
        pane.replace_changes(changes);
        *self.theirs.borrow_mut() = None;
        self.cond.set(crate::condfmt::CondPanel::default());
        self.pivot_pane.set(crate::pivotpane::PivotPane::default());
        self.filter.set(FilterPanel::default());
        self.review.set(pane);
        self.review_scroll.set(ScrollState::default());
        self.changed();
    }

    /// Selects change `ch`'s cell and scrolls it into view.
    fn show_change(&self, ch: &officina_grid::compare::Change) {
        let Some((sheet, r, c)) = ch.at() else { return };
        if sheet as usize >= self.doc.borrow().wb.sheet_count() { return; }
        self.doc.borrow_mut().sheet = sheet;
        self.reveal_tab();
        self.show_cell(r, c);
    }

    fn clamp_review_scroll(&self, pane: &crate::review::ReviewPane) {
        use crate::review::{list_height, REVIEW_ROW_H};
        let (groups, count) = pane.group_rows();
        let mut scroll = self.review_scroll.get();
        let shown = list_height(self.size.get().1, pane.picked.is_some()) as f64 / scroll.zoom.settled.max(0.01);
        scroll.physics.set_max((count as f64 * REVIEW_ROW_H as f64 - shown).max(0.0));
        self.review_scroll.set(scroll);
        if let Some(index) = pane.picked {
            for group in groups.iter().filter(|g| g.expanded) {
                let indices = pane.group_items(group.group);
                if let Ok(offset) = indices.binary_search(&index) {
                    pergola::widgets::VirtualList::reveal(&self.review_scroll, group.start + 1 + offset,
                        count, REVIEW_ROW_H, list_height(self.size.get().1, true));
                    break;
                }
            }
        }
    }

    /// Runs a press in the Compare pane.
    pub fn review_cmd(&self, c: crate::review::ReviewCmd) {
        use crate::review::{self as rv, ReviewCmd};
        let mut p = self.review.get_cloned();
        if !p.open { return; }
        match c {
            ReviewCmd::Pick(i) => {
                if let Some(change) = p.pick(i) { self.show_change(change); }
                self.review_detail_scroll.set(ScrollState::default());
            }
            ReviewCmd::Toggle(group) => {
                p.toggle_group(group);
            }
            _ => {}
        }
        if matches!(c, ReviewCmd::Pick(_) | ReviewCmd::Toggle(_)) {
            self.clamp_review_scroll(&p);
            self.review.set(p);
            self.changed();
            return;
        }
        if !matches!(p.mode, rv::ReviewMode::Compare) {
            match c {
                ReviewCmd::Close => {
                    p = rv::ReviewPane::default();
                    *self.theirs.borrow_mut() = None;
                }
                ReviewCmd::Pick(_) | ReviewCmd::Toggle(_) => unreachable!(),
                ReviewCmd::Take | ReviewCmd::Keep => {
                    if let (rv::ReviewMode::Merge { sheets, revision }, Some(i)) = (&mut p.mode, p.picked) {
                        let change = &p.changes[i];
                        if c == ReviewCmd::Take {
                            let mut d = self.doc.borrow_mut();
                            let theirs = self.theirs.borrow();
                            let same_layout = (0..d.wb.sheet_count() as u16)
                                .map(|s| d.wb.sheet_name(s)).eq(sheets.iter().cloned());
                            let stale_deletion = matches!(change, officina_grid::compare::Change::SheetRemoved { .. })
                                && d.edits != *revision;
                            if !same_layout || stale_deletion
                                || !theirs.as_ref().is_some_and(|other| rv::take_conflict(&mut d, other, change))
                            {
                                d.status = "This conflict changed or is unavailable. Run Merge Copies again.".into();
                                drop(d);
                                self.changed();
                                return;
                            }
                            *revision = d.edits;
                            let mut old = officina_grid::Workbook::new();
                            for name in sheets.iter() { old.add_sheet(name).expect("existing sheet name"); }
                            let current: Vec<_> = (0..d.wb.sheet_count() as u16).map(|s| d.wb.sheet_name(s)).collect();
                            if *sheets != current {
                                let renamed = match change {
                                    officina_grid::compare::Change::SheetRenamed { sheet, after, .. } => Some((*sheet, after)),
                                    _ => None,
                                };
                                if let Some((sheet, name)) = renamed { let _ = old.rename_sheet(sheet, name); }
                                let remaining = p.changes.iter().enumerate().filter_map(|(j, change)| {
                                    if j == i { return None; }
                                    let mut change = change.clone();
                                    change.reorder_local(&old, &d.wb)?;
                                    Some(change)
                                }).collect();
                                *sheets = current;
                                p.expanded.clear();
                                p.replace_changes(remaining);
                                drop(d);
                                drop(theirs);
                                self.clamp_review_scroll(&p);
                                self.review.set(p);
                                self.changed();
                                return;
                            }
                        }
                        p.resolve(i);
                    }
                }
                ReviewCmd::TakeAll => {}
            }
            self.clamp_review_scroll(&p);
            self.review.set(p);
            self.changed();
            return;
        }
        let theirs = self.theirs.clone();
        let theirs = theirs.borrow();
        let Some(other) = theirs.as_ref() else { return };
        let changes_tabs = |change: &officina_grid::compare::Change| matches!(change,
            officina_grid::compare::Change::TabOrder { .. } |
            officina_grid::compare::Change::SheetAdded { .. } |
            officina_grid::compare::Change::SheetRemoved { .. } |
            officina_grid::compare::Change::SheetRenamed { .. });
        let reorders = match c {
            ReviewCmd::Take => p.picked.and_then(|i| p.changes.get(i)).is_some_and(changes_tabs),
            ReviewCmd::TakeAll => p.changes.iter().any(changes_tabs),
            _ => false,
        };
        let order = reorders.then(|| {
            let d = self.doc.borrow();
            (0..d.wb.sheet_count() as u16).map(|s| d.wb.sheet_name(s)).collect::<Vec<_>>()
        });
        let active = order.as_ref().map(|_| {
            let d = self.doc.borrow();
            d.wb.sheet_name(d.sheet)
        });
        match c {
            ReviewCmd::Pick(_) | ReviewCmd::Toggle(_) => unreachable!(),
            ReviewCmd::Take | ReviewCmd::Keep => {
                if let Some(ch) = p.picked.and_then(|i| p.changes.get(i)).cloned() {
                    if c == ReviewCmd::Keep {
                        Arc::make_mut(&mut p.kept).push(ch);
                    } else if !rv::take(&mut self.doc.borrow_mut(), other, &ch) {
                        self.doc.borrow_mut().status = "This change could not be applied to the current workbook.".into();
                    }
                    p.refresh_after(&self.doc.borrow().wb, other, order.as_deref());
                }
            }
            ReviewCmd::TakeAll => {
                let n = rv::take_all(&mut self.doc.borrow_mut(), other, &p.changes, &p.kept);
                p.refresh_after(&self.doc.borrow().wb, other, order.as_deref());
                self.doc.borrow_mut().status = format!("Took {n} change{} from “{}”.", if n == 1 { "" } else { "s" }, p.name);
            }
            ReviewCmd::Close => {
                p = rv::ReviewPane::default();
                drop(theirs);
                *self.theirs.borrow_mut() = None;
            }
        }
        if let Some(name) = active {
            let mut d = self.doc.borrow_mut();
            if let Some(sheet) = d.wb.sheet_id(&name) { d.sheet = sheet; }
        }
        self.clamp_review_scroll(&p);
        self.review.set(p);
        self.changed();
    }

    /// Opens the conditional-format panel on the selection's rules.
    pub fn open_cond(&self) {
        let sel = self.grid.get_cloned().selection();
        let sheet = self.doc.borrow().sheet;
        let sel = officina_grid::Rect { sheet, r0: sel.r0, c0: sel.c0, r1: sel.r1, c1: sel.c1 };
        let any = !crate::condfmt::entries(&self.doc.borrow().wb, sel).is_empty();
        self.filter.set(FilterPanel::default());
        self.pivot_pane.set(crate::pivotpane::PivotPane::default());
        self.cond.set(crate::condfmt::CondPanel { open: true, sel: Some(sel), picked: any.then_some(0), editor: None, error: String::new() });
        if !any {
            // Nothing here yet: straight to a new rule.
            self.cond_cmd(CondCmd::New);
        }
        self.changed();
    }

    /// Opens the data validation panel on the cursor's rule, or a new rule
    /// for the selection.
    pub fn open_valid(&self) {
        let g = self.grid.get_cloned();
        let sel = g.selection();
        let sheet = self.doc.borrow().sheet;
        let sel = officina_grid::Rect { sheet, r0: sel.r0, c0: sel.c0, r1: sel.r1, c1: sel.c1 };
        let (p, f) = crate::validation::open(&self.doc.borrow().wb, sel, g.cursor);
        for (m, t) in self.valid_text.iter().zip(f.iter()) {
            m.set(TextEdit::new(t));
        }
        self.filter.set(FilterPanel::default());
        self.cond.set(crate::condfmt::CondPanel::default());
        self.list.set(ListPanel::default());
        self.valid.set(p);
        self.changed();
    }

    pub fn valid_cmd(&self, c: ValidCmd) {
        use crate::validation as va;
        let mut p = self.valid.get_cloned();
        if !p.open {
            return;
        }
        p.error.clear();
        match c {
            ValidCmd::Allow(i) => p.allow = i.min(va::ALLOWS.len() - 1),
            ValidCmd::Op(i) => p.op = i.min(va::OPS.len() - 1),
            ValidCmd::Style(i) => p.style = i.min(va::STYLES.len() - 1),
            ValidCmd::Blank => p.blank = !p.blank,
            ValidCmd::Dropdown => p.dropdown = !p.dropdown,
            ValidCmd::Prompt => p.show_prompt = !p.show_prompt,
            ValidCmd::Error => p.show_error = !p.show_error,
            ValidCmd::Close => p = va::Panel::default(),
            ValidCmd::Save => {
                let f: [String; va::FIELDS] = std::array::from_fn(|i| self.valid_text[i].get_cloned().text().to_string());
                let saved = va::save(&mut self.doc.borrow_mut(), &p, &f);
                match saved {
                    Ok(()) => {
                        self.doc.borrow_mut().status = "Validation saved.".into();
                        p = va::Panel::default();
                    }
                    Err(e) => p.error = e,
                }
            }
            ValidCmd::Remove => {
                if let Some(i) = p.editing {
                    let mut d = self.doc.borrow_mut();
                    let mut vs = d.wb.validations().to_vec();
                    if i < vs.len() {
                        vs.remove(i);
                        let op = officina_grid::ops::GridOp::validations(&d.wb, &vs);
                        d.run("Delete Validation", vec![op]);
                        d.status = "Validation rule deleted.".into();
                    }
                }
                p = va::Panel::default();
            }
        }
        self.valid.set(p);
        self.changed();
    }

    fn cond_fields(&self, range: &str, a: &str, b: &str) {
        self.cond_range.set(TextEdit::new(range));
        self.cond_a.set(TextEdit::new(a));
        self.cond_b.set(TextEdit::new(b));
    }

    /// Runs a press in the conditional-format panel.
    pub fn cond_cmd(&self, c: CondCmd) {
        use crate::condfmt as cf;
        let mut p = self.cond.get_cloned();
        let Some(sel) = p.sel else { return };
        let rows = cf::entries(&self.doc.borrow().wb, sel);
        p.error.clear();
        match c {
            CondCmd::Pick(i) => p.picked = (i < rows.len()).then_some(i),
            CondCmd::New => {
                let (e, range) = cf::fresh(sel);
                self.cond_fields(&range, "", "");
                p.editor = Some(e);
            }
            CondCmd::Edit => {
                if let Some(&(fi, ri)) = p.picked.and_then(|i| rows.get(i)) {
                    if let Some((e, range, a, b)) = cf::load(&self.doc.borrow().wb, fi, ri) {
                        self.cond_fields(&range, &a, &b);
                        p.editor = Some(e);
                    }
                }
            }
            CondCmd::Delete => {
                if let Some(&(fi, ri)) = p.picked.and_then(|i| rows.get(i)) {
                    cf::delete(&mut self.doc.borrow_mut(), fi, ri);
                    let n = cf::entries(&self.doc.borrow().wb, sel).len();
                    p.picked = p.picked.map(|i| i.min(n.saturating_sub(1))).filter(|_| n > 0);
                }
            }
            CondCmd::Up | CondCmd::Down => {
                if let Some(i) = p.picked {
                    if let Some(j) = cf::shift(&mut self.doc.borrow_mut(), sel, i, c == CondCmd::Up) {
                        p.picked = Some(j);
                    }
                }
            }
            CondCmd::Close => p = cf::CondPanel::default(),
            CondCmd::Back => p.editor = None,
            CondCmd::Kind(k) => {
                if let Some(e) = p.editor.as_mut() {
                    if e.kind != k.min(cf::KINDS.len() - 1) {
                        e.kind = k.min(cf::KINDS.len() - 1);
                        e.choice = 0;
                        e.orig = None;
                        if e.look >= cf::LOOKS.len() {
                            e.look = 0;
                        }
                    }
                }
            }
            CondCmd::Choice(i) => {
                if let Some(e) = p.editor.as_mut() {
                    e.choice = i;
                }
            }
            CondCmd::Look(i) => {
                if let Some(e) = p.editor.as_mut() {
                    e.look = i.min(cf::LOOKS.len());
                }
            }
            CondCmd::Reverse | CondCmd::IconOnly | CondCmd::Stop => {
                if let Some(e) = p.editor.as_mut() {
                    let f = match c {
                        CondCmd::Reverse => &mut e.reverse,
                        CondCmd::IconOnly => &mut e.icon_only,
                        _ => &mut e.stop,
                    };
                    *f = !*f;
                }
            }
            CondCmd::Save => {
                if let Some(e) = p.editor.clone() {
                    let (range, a, b) = (self.cond_range.get_cloned().text().to_string(), self.cond_a.get_cloned().text().to_string(), self.cond_b.get_cloned().text().to_string());
                    let r = cf::save(&mut self.doc.borrow_mut(), &e, &range, &a, &b);
                    match r {
                        Ok(()) => {
                            p.editor = None;
                            let rows = cf::entries(&self.doc.borrow().wb, sel);
                            p.picked = match e.editing {
                                Some(x) => rows.iter().position(|&y| y == x),
                                None => rows.iter().position(|&y| y == (0, 0)),
                            };
                        }
                        Err(m) => p.error = m,
                    }
                }
            }
        }
        self.cond.set(p);
        self.changed();
    }

    /// Shows the password bar with `prompt`, its field empty.
    pub fn ask_password(&self, prompt: &str, setting: bool) {
        self.password_text.set(TextEdit::new("").secret(true));
        self.password.set(PasswordBar { open: true, prompt: prompt.into(), setting });
        self.changed();
    }

    /// The password bar's text, and the bar closed and emptied.
    pub fn take_password(&self) -> (PasswordBar, String) {
        let bar = self.password.get_cloned();
        let text = self.password_text.get_cloned().text().to_string();
        self.password.set(PasswordBar::default());
        self.password_text.set(TextEdit::new("").secret(true));
        self.changed();
        (bar, text)
    }

    /// The document changed outside the grid (opened, saved, recovered).
    /// Puts `s` on the status line.
    pub fn set_status(&self, s: impl Into<String>) {
        self.doc.borrow_mut().status = s.into();
        self.changed();
    }

    pub fn changed(&self) {
        self.rev.set(self.rev.get().wrapping_add(1));
    }

    /// A new document on screen, at its top left.
    pub fn replace(&self, doc: Doc) -> Doc {
        let old = std::mem::replace(&mut *self.doc.borrow_mut(), doc);
        self.close_comment_bar();
        self.authoring.reset();
        self.import_notes_open.set(false);
        self.import_note.set(0);
        self.review.set(crate::review::ReviewPane::default());
        *self.theirs.borrow_mut() = None;
        self.home();
        old
    }

    /// Back to the top left, nothing selected but A1.
    pub fn home(&self) {
        self.grid.set(GridState::default());
        self.authoring.reset_scrolls(self);
        self.changed();
    }

    /// Follows the cursor's link: a place in the workbook is shown and
    /// selected; an address goes to the link opener (Monstrator) with the
    /// press that asked, from a thread, as it may ask the person first.
    pub fn open_link(&self, press: Option<fresco_protocol::activation::Token>) {
        let (r, c) = self.grid.get_cloned().cursor;
        let (link, place) = {
            let d = self.doc.borrow();
            let l = d.wb.link_at(officina_grid::addr::CellAddr::new(d.sheet, r, c));
            let p = l.as_ref().and_then(|l| l.place(&d.wb, d.sheet));
            (l, p)
        };
        let Some(link) = link else {
            // A Ctrl+click on a plain cell just selects it.
            if press.is_none() {
                self.set_status("There's no link in this cell.");
            }
            return;
        };
        if !link.is_external() {
            match place {
                Some(a) => {
                    self.show_sheet(a.sheet);
                    self.show_cell(a.row, a.col);
                    self.set_status(format!("Went to {}.", link.target.trim_start_matches('#')));
                }
                None => self.set_status(format!("There's no {} in this workbook.", link.target.trim_start_matches('#'))),
            }
            return;
        }
        let Some(token) = press else {
            self.set_status("Ctrl+click the cell, or choose Open Link in the Data menu, to open this link.");
            return;
        };
        let (url, out) = (link.target.to_string(), self.opened.clone());
        *out.lock().unwrap() = None;
        std::thread::spawn(move || {
            let r = match monstrator::open_link(&monstrator::socket(), &url, token, std::time::Duration::from_secs(120)) {
                Ok(r) => r,
                Err(e) => Err(format!("the link opener isn't reachable ({e})")),
            };
            *out.lock().unwrap() = Some(r);
        });
        self.set_status(format!("Opening {}…", short_url(&link.target)));
    }

    /// The link opener answered: the status says so, or why not.
    fn poll_link(&self) {
        let Some(r) = self.opened.lock().unwrap().take() else { return };
        self.set_status(match r {
            Ok(()) => "Link opened.".to_string(),
            Err(why) => format!("The link didn't open: {why}."),
        });
    }

    /// The view's zoom in percent: rows, columns and cell text scale by it.
    pub fn zoom_percent(&self) -> u16 {
        (self.source.zoom_factor() * 100.0).round() as u16
    }

    /// Zooms to `percent` (kept to 10–400 %), keeping each pane's top-left
    /// cell where it is.
    pub fn set_zoom(&self, percent: u16) {
        use pergola::widgets::GridSource;
        let z = f64::from(percent.clamp(MIN_ZOOM, MAX_ZOOM)) / 100.0;
        let old = self.source.zoom_factor();
        if (z - old).abs() < 1e-9 {
            return;
        }
        let scrolls = self.authoring.all_scrolls(self);
        let tops: Vec<_> = scrolls.iter().map(|s| {
            let st = s.get();
            let (y, x) = (st.physics.y, st.physics_x.y);
            let (r, c) = (self.source.row_at(y), self.source.col_at(x));
            // The part of the top-left cell above (left of) the view, kept in proportion.
            let fy = (y - self.source.row_top(r)) / old;
            let fx = (x - self.source.col_left(c)) / old;
            (r, c, fy, fx)
        }).collect();
        {
            let mut d = self.doc.borrow_mut();
            let sheet = d.sheet;
            // Whole percents in 10..=400, so the cast holds.
            d.wb.sheet_mut(sheet).zoom = (z * 100.0).round() as u16;
        }
        for (scroll, (r, c, fy, fx)) in scrolls.iter().zip(tops) {
            let mut st = scroll.get();
            st.physics.stop();
            st.physics_x.stop();
            // The grid sets the true bounds on its next frame.
            st.physics.set_max(f64::MAX);
            st.physics_x.set_max(f64::MAX);
            st.extent = None;
            st.physics.set_position(self.source.row_top(r) + fy * z);
            st.physics_x.set_position(self.source.col_left(c) + fx * z);
            scroll.set(st);
        }
        self.set_status(&format!("Zoom {} %.", self.zoom_percent()));
    }

    /// The zoom that fits the selection into the active pane, as Excel's
    /// Zoom to Selection, and the cell to bring to the top left.
    fn zoom_to_selection(&self) {
        use pergola::widgets::GridSource;
        let sel = self.grid.get_cloned().selection();
        let (w, h) = self.size.get();
        let rect = self.work_rect(w, h);
        let old = self.source.zoom_factor();
        let (sw, sh) = ((self.source.col_left(sel.c1 + 1) - self.source.col_left(sel.c0)) / old, (self.source.row_top(sel.r1 + 1) - self.source.row_top(sel.r0)) / old);
        let (bw, bh) = (f64::from(rect.w() - 56.0).max(40.0), f64::from(rect.h() - pergola::widgets::GridView::headings_size(&*self.source, 0).1 - 16.0).max(40.0));
        let fit = (bw / sw.max(1.0)).min(bh / sh.max(1.0)) * 100.0;
        self.set_zoom(fit.clamp(f64::from(MIN_ZOOM), f64::from(MAX_ZOOM)).floor() as u16);
        let scroll = self.authoring.active_scroll(self);
        let mut st = scroll.get();
        st.physics.set_position(self.source.row_top(sel.r0));
        st.physics_x.set_position(self.source.col_left(sel.c0));
        scroll.set(st);
    }

    /// Selects cell (`r`, `c`) of the sheet on screen and scrolls it into view.
    fn show_cell(&self, r: u32, c: u32) {
        use pergola::widgets::GridSource;
        let mut g = self.grid.get_cloned();
        g.select(r, c);
        self.grid.set(g);
        let scroll = self.authoring.active_scroll(self);
        let mut st = scroll.get();
        st.physics.stop();
        st.physics_x.stop();
        st.physics.set_position((self.source.row_top(r) - 3.0 * (self.source.row_top(r + 1) - self.source.row_top(r))).max(0.0));
        st.physics_x.set_position((self.source.col_left(c) - 60.0).max(0.0));
        scroll.set(st);
    }

    /// Shows sheet `s`: at its top left, the strip moved to show its tab,
    /// panels about the last sheet closed.
    pub fn show_sheet(&self, s: u16) {
        {
            let mut d = self.doc.borrow_mut();
            if s as usize >= d.wb.sheet_count() || d.sheet == s {
                return;
            }
            d.sheet = s;
        }
        self.filter.set(FilterPanel::default());
        self.cond.set(Default::default());
        self.renaming.set(false);
        self.coloring.set(false);
        self.reveal_tab();
        self.home();
    }

    /// Moves the tab strip, if need be, so the sheet on screen has its tab showing.
    fn reveal_tab(&self) {
        let room = (self.size.get().0 - crate::tabs::TABS_X - 8.0).max(0.0);
        let d = self.doc.borrow();
        let first = self.tab_first.get().min(d.wb.sheet_count().saturating_sub(1) as u16);
        self.tab_first.set(crate::tabs::reveal(&d.wb, first, d.sheet, room));
    }

    /// The exact-size bar for the selection's rows (or columns), holding
    /// the cursor's row height (column width).
    pub fn open_size_bar(&self, rows: bool) {
        let g = self.grid.get_cloned();
        let sel = g.selection();
        let (lo, hi) = if rows { (sel.r0, sel.r1) } else { (sel.c0, sel.c1) };
        let mut d = self.doc.borrow_mut();
        if hi - lo >= MAX_SIZED {
            d.status = format!("Size at most {MAX_SIZED} at once.");
            drop(d);
            self.changed();
            return;
        }
        let sh = d.wb.sheet(d.sheet);
        let now = if rows { sh.row_sizes.size(g.cursor.0) } else { sh.col_sizes.size(g.cursor.1) };
        let s = d.sheet;
        d.status = format!("{} px is {} in Excel. Type px, or a size with pt{}.", now.round(), excel_size(now.round(), rows), if rows { "" } else { " or ch (characters)" });
        drop(d);
        self.renaming.set(false);
        self.coloring.set(false);
        self.close_comment_bar();
        self.linking.set(None);
        let mut ed = TextEdit::new(&format!("{}", now.round()));
        ed.select_all();
        self.size_text.set(ed);
        self.size_bar.set(Some((s, rows, lo, hi)));
        self.changed();
    }

    /// Data ▸ AutoFit Row Height / Column Width: each selected row (column)
    /// in the used area fitted to its contents, as one undo step. Hidden rows
    /// stay hidden; at most [`MAX_FIT_ROWS`] rows or [`MAX_FIT_COLS`] columns.
    fn autofit(&self, rows: bool) {
        let sel = self.grid.get_cloned().selection();
        let (er, ec) = { let d = self.doc.borrow(); d.wb.extent(d.sheet) };
        let (lo, end, cap) = if rows { (sel.r0, sel.r1.min(er.saturating_sub(1)), MAX_FIT_ROWS) } else { (sel.c0, sel.c1.min(ec.saturating_sub(1)), MAX_FIT_COLS) };
        let hi = end.min(lo.saturating_add(cap - 1));
        let sizes: Vec<(u32, f64)> = if lo > end {
            Vec::new()
        } else if rows {
            (lo..=hi).filter(|&r| { let d = self.doc.borrow(); !d.wb.sheet(d.sheet).row_hidden(r) }).map(|r| (r, self.source.fit_height(r))).collect()
        } else {
            (lo..=hi).filter(|&c| { let d = self.doc.borrow(); d.wb.sheet(d.sheet).col_sizes.size(c) > 0.0 }).filter_map(|c| self.source.fit_width(c).map(|w| (c, w))).collect()
        };
        let mut d = self.doc.borrow_mut();
        if sizes.is_empty() {
            d.status = if rows { "Nothing there to fit.".into() } else { "Those columns are empty.".into() };
        } else {
            for &(i, px) in &sizes {
                d.size_preview(rows, i, i, px);
            }
            d.size_done();
            if !crate::sheet_protection::refused(&d.status) {
                let n = sizes.len();
                d.status = match (rows, n) {
                    (true, 1) => "Fitted 1 row to its contents.".into(),
                    (true, n) => format!("Fitted {n} rows to their contents."),
                    (false, 1) => "Fitted 1 column to its contents.".into(),
                    (false, n) => format!("Fitted {n} columns to their contents."),
                };
            }
        }
        drop(d);
        self.rev.set(self.rev.get().wrapping_add(1));
        self.changed();
    }

    /// Closes every bar under the grid, before another opens.
    fn close_bars(&self) {
        self.renaming.set(false);
        self.coloring.set(false);
        self.close_comment_bar();
        self.linking.set(None);
        self.size_bar.set(None);
        self.paste_bar.set(None);
        self.going.set(false);
        self.coding.set(false);
        self.naming.set(false);
        self.name_rename.set(None);
        self.sorting.set(false);
        self.seeking.set(false);
        self.angling.set(false);
        self.splitting.set(None);
        self.color_bar.set(None);
    }

    fn close_comment_bar(&self) {
        self.commenting.set(None);
        self.thread_edit.set(None);
        self.mention_people.set(None);
        self.mention_query.set(TextEdit::new(""));
        self.comment_text.set(TextEdit::new(""));
    }

    pub fn tab_cmd(&self, c: crate::tabs::TabCmd) {
        use crate::tabs::TabCmd;
        match c {
            TabCmd::Go(s) => self.show_sheet(s),
            TabCmd::Add => {
                let s = {
                    let mut d = self.doc.borrow_mut();
                    let n = d.wb.sheet_count();
                    if n >= officina_grid::book::MAX_SHEETS {
                        d.status = format!("A workbook holds at most {} sheets.", officina_grid::book::MAX_SHEETS);
                        None
                    } else {
                        let name = crate::tabs::new_name(&d.wb);
                        d.run("Add Sheet", vec![officina_grid::ops::GridOp::add_sheet(name)]);
                        (d.wb.sheet_count() > n).then_some(n as u16)
                    }
                };
                match s {
                    Some(s) => self.show_sheet(s),
                    None => self.changed(),
                }
            }
            TabCmd::Delete => {
                let shown = {
                    let mut d = self.doc.borrow_mut();
                    let s = d.sheet;
                    match officina_grid::sheetops::delete_sheet_op(&d.wb, s) {
                        Some(op) => {
                            let name = d.wb.sheet_name(s);
                            let n = d.wb.sheet_count();
                            d.run("Delete Sheet", vec![op]);
                            if d.wb.sheet_count() < n {
                                d.status = format!("Deleted “{name}”; Undo brings it back.");
                            }
                            // The sheet that took its place, or the one before the last.
                            let to = s.min(d.wb.sheet_count().saturating_sub(1) as u16);
                            d.sheet = u16::MAX;
                            Some(to)
                        }
                        None => {
                            d.status = "A workbook keeps at least one sheet.".into();
                            None
                        }
                    }
                };
                match shown {
                    Some(s) => self.show_sheet(s),
                    None => self.changed(),
                }
            }
            TabCmd::MoveLeft | TabCmd::MoveRight => {
                let to = {
                    let mut d = self.doc.borrow_mut();
                    let s = d.sheet;
                    let n = d.wb.sheet_count() as u16;
                    let to = if c == TabCmd::MoveLeft { s.checked_sub(1) } else { (s + 1 < n).then_some(s + 1) };
                    if let Some(to) = to {
                        d.run("Move Sheet", vec![officina_grid::ops::GridOp::MoveSheet { from: s, to }]);
                        d.sheet = to;
                    }
                    to
                };
                if to.is_some() {
                    self.reveal_tab();
                }
                self.changed();
            }
            TabCmd::Earlier => {
                self.tab_first.set(self.tab_first.get().saturating_sub(1));
                self.changed();
            }
            TabCmd::Later => {
                let n = self.doc.borrow().wb.sheet_count() as u16;
                self.tab_first.set((self.tab_first.get() + 1).min(n.saturating_sub(1)));
                self.changed();
            }
            TabCmd::Rename => {
                let name = {
                    let d = self.doc.borrow();
                    d.wb.sheet_name(d.sheet)
                };
                self.rename_text.set(TextEdit::new(&name));
                self.renaming.set(true);
                self.changed();
            }
            TabCmd::RenameDone => {
                let name = self.rename_text.get_cloned().text().trim().to_string();
                let mut d = self.doc.borrow_mut();
                let s = d.sheet;
                if name == d.wb.sheet_name(s) {
                    drop(d);
                } else {
                    match d.wb.sheet_name_ok(&name, Some(s)) {
                        Ok(()) => {
                            if let Some(op) = officina_grid::sheetops::rename_sheet_op(&d.wb, s, &name) {
                                d.run("Rename Sheet", vec![op]);
                            }
                        }
                        Err(why) => {
                            d.status = match why {
                                "bad sheet name" => format!("A sheet name is 1 to {} characters, without [ ] : * ? / or \\.", officina_grid::book::MAX_SHEET_NAME),
                                w => format!("{}{}.", w[..1].to_uppercase(), &w[1..]),
                            };
                            drop(d);
                            self.changed();
                            return;
                        }
                    }
                    drop(d);
                }
                self.renaming.set(false);
                self.reveal_tab();
                self.changed();
            }
            TabCmd::RenameCancel => {
                self.renaming.set(false);
                self.changed();
            }
            TabCmd::Coloring => {
                self.renaming.set(false);
                self.coloring.set(true);
                self.changed();
            }
            TabCmd::Color(color) => {
                let mut d = self.doc.borrow_mut();
                let s = d.sheet;
                if d.wb.sheet(s).tab_color != color {
                    d.run("Tab Colour", vec![officina_grid::ops::GridOp::TabColor { sheet: s, color }]);
                }
                drop(d);
                self.coloring.set(false);
                self.changed();
            }
            TabCmd::ColorCancel => {
                self.coloring.set(false);
                self.changed();
            }
            TabCmd::Commenting | TabCmd::NewThread => {
                let new_thread = matches!(c, TabCmd::NewThread);
                let (r, c) = self.grid.get_cloned().cursor;
                let doc = self.doc.borrow();
                let s = doc.sheet;
                let comment = doc.wb.comment(s, r, c);
                if new_thread && comment.is_some() { return; }
                let thread_edit = (new_thread
                    || comment.is_some_and(|c| !c.thread().is_empty()))
                    .then(|| crate::comment::ThreadEdit { original: comment.cloned(), index: 0, added_mentions: Vec::new() });
                let edit = thread_edit.as_ref().map_or_else(|| crate::comment::edit(comment), |t| t.open());
                drop(doc);
                self.mention_people.set(None);
                self.thread_edit.set(thread_edit);
                self.renaming.set(false);
                self.coloring.set(false);
                self.comment_text.set(edit);
                self.commenting.set(Some((s, r, c)));
                self.changed();
            }
            TabCmd::ThreadMessage(index) => {
                let Some(mut thread) = self.thread_edit.get_cloned() else { return };
                if self.commenting.get().is_none() || index > thread.messages().len()
                    || !thread.unchanged(&self.comment_text.get_cloned())
                {
                    return;
                }
                thread.index = index;
                thread.added_mentions.clear();
                self.mention_people.set(None);
                self.comment_text.set(thread.open());
                self.thread_edit.set(Some(thread));
                self.changed();
            }
            TabCmd::MentionOpen => {
                let Some(thread) = self.thread_edit.get_cloned() else { return; };
                if self.commenting.get().is_none() { return; }
                let draft = self.comment_text.get_cloned();
                let mut query = TextEdit::new(crate::comment::mention_prefix(&draft).map_or("", |(_, query)| query));
                query.select_all();
                self.mention_query.set(query);
                self.mention_people.set(Some(Arc::new(crate::comment::People::from_workbook(&self.doc.borrow().wb, &thread.added_mentions))));
                self.changed();
            }
            TabCmd::MentionPick(_) | TabCmd::MentionSubmit => {
                let (Some(people), Some(mut thread)) = (self.mention_people.get_cloned(), self.thread_edit.get_cloned()) else { return };
                let query = self.mention_query.get_cloned();
                let person = match c {
                    TabCmd::MentionPick(id) => people.get(id),
                    _ if !query.text().trim().is_empty() => people.email(query.text())
                        .or_else(|| people.matches(query.text()).next().cloned()),
                    _ => None,
                };
                let Some(person) = person else {
                    self.set_status("Choose a workbook participant or enter an email address.");
                    return;
                };
                let mut draft = self.comment_text.get_cloned();
                if let Some((prefix, _)) = crate::comment::mention_prefix(&draft) {
                    draft.set_caret(prefix.start, false);
                    draft.set_caret(prefix.end, true);
                }
                if !thread.mention(&mut draft, person) {
                    self.set_status("The mention would exceed the message limits.");
                    return;
                }
                self.comment_text.set(draft);
                self.thread_edit.set(Some(thread));
                self.mention_people.set(None);
                self.mention_query.set(TextEdit::new(""));
                self.changed();
            }
            TabCmd::MentionClose => {
                self.mention_people.set(None);
                self.mention_query.set(TextEdit::new(""));
                self.changed();
            }
            TabCmd::CommentDone => {
                if self.mention_people.get_cloned().is_some() { return; }
                let Some((s, r, c)) = self.commenting.get() else { return };
                let edit = self.comment_text.get_cloned();
                let mut d = self.doc.borrow_mut();
                let old = d.wb.comment(s, r, c).cloned();
                let (label, new) = if let Some(thread) = self.thread_edit.get_cloned() {
                    if thread.original != old {
                        d.status = "The comment changed. Reopen the thread to edit it.".into();
                        drop(d);
                        self.close_comment_bar();
                        self.changed();
                        return;
                    }
                    if thread.index < thread.messages().len() && thread.unchanged(&edit) {
                        ("Edit Thread Message", old.clone())
                    } else {
                        let Some(new) = thread.save(&edit) else {
                            d.status = "Enter a message within the comment limits.".into();
                            drop(d);
                            self.changed();
                            return;
                        };
                        let label = if old.is_none() { "New Comment Thread" }
                            else if thread.index == thread.messages().len() { "Reply to Comment" }
                            else { "Edit Thread Message" };
                        (label, Some(new))
                    }
                } else {
                    let author = old.as_ref().map_or_else(comment_author, |k| k.author.to_string());
                    let new = crate::comment::save(&author, &edit);
                    let label = match (&old, &new) {
                        (None, _) => "New Comment",
                        (_, None) => "Delete Comment",
                        _ => "Edit Comment",
                    };
                    (label, new)
                };
                if new != old {
                    d.run(label, vec![officina_grid::ops::GridOp::Comments { sheet: s, set: vec![(r, c, new)] }]);
                }
                drop(d);
                self.close_comment_bar();
                self.changed();
            }
            TabCmd::CommentFormat(mark) => {
                if self.commenting.get().is_some() && self.thread_edit.get_cloned().is_none() {
                    let mut edit = self.comment_text.get_cloned();
                    if edit.toggle_emphasis(mark) {
                        self.comment_text.set(edit);
                        self.changed();
                    }
                }
            }
            TabCmd::CommentCancel => {
                self.close_comment_bar();
                self.changed();
            }
            TabCmd::Linking => {
                let (r, c) = self.grid.get_cloned().cursor;
                let (s, text) = {
                    let d = self.doc.borrow();
                    (d.sheet, d.wb.link(d.sheet, r, c).map(|k| k.target.to_string()).unwrap_or_default())
                };
                self.renaming.set(false);
                self.coloring.set(false);
                self.close_comment_bar();
                let mut ed = TextEdit::new(&text);
                ed.set_caret(ed.text().len(), false);
                self.link_text.set(ed);
                self.linking.set(Some((s, r, c)));
                self.changed();
            }
            TabCmd::LinkDone => {
                let Some((s, r, c)) = self.linking.get() else { return };
                let typed = self.link_text.get_cloned().text().to_string();
                let mut d = self.doc.borrow_mut();
                let new = match link_from_bar(&d.wb, s, &typed) {
                    Ok(l) => l,
                    Err(why) => {
                        d.status = why;
                        drop(d);
                        self.changed();
                        return;
                    }
                };
                let old = d.wb.link(s, r, c).cloned();
                if new != old {
                    let label = match (&old, &new) {
                        (None, _) => "Insert Link",
                        (_, None) => "Remove Link",
                        _ => "Edit Link",
                    };
                    let mut ops = vec![officina_grid::ops::GridOp::Links { sheet: s, set: vec![(r, c, new.clone())] }];
                    // An empty cell shows where it goes.
                    if let Some(l) = new.filter(|_| d.wb.input(officina_grid::addr::CellAddr::new(s, r, c)) == officina_grid::Input::Empty) {
                        let shown = l.target.strip_prefix('#').unwrap_or(&l.target);
                        ops.push(officina_grid::ops::GridOp::set(officina_grid::addr::CellAddr::new(s, r, c), officina_grid::Input::Value(officina_grid::Value::Str(shown.into()))));
                    }
                    d.run(label, ops);
                }
                drop(d);
                self.linking.set(None);
                self.changed();
            }
            TabCmd::LinkCancel => {
                self.linking.set(None);
                self.changed();
            }
            TabCmd::GoTo => {
                self.coding.set(false);
                self.naming.set(false);
                self.renaming.set(false);
                self.coloring.set(false);
                self.close_comment_bar();
                self.linking.set(None);
                self.size_bar.set(None);
                self.paste_bar.set(None);
                let mut ed = TextEdit::new(&range_name(self.grid.get_cloned().selection()));
                ed.select_all();
                self.goto_text.set(ed);
                self.going.set(true);
                self.changed();
            }
            TabCmd::GoToDone => {
                let typed = self.goto_text.get_cloned().text().to_string();
                let place = {
                    let d = self.doc.borrow();
                    crate::data::go_to_place(&d.wb, d.sheet, &typed)
                };
                match place {
                    Ok((sheet, r)) => {
                        self.going.set(false);
                        self.show_sheet(sheet);
                        self.show_cell(r.r0, r.c0);
                        let mut g = self.grid.get_cloned();
                        g.anchor = (r.r0, r.c0);
                        g.cursor = (r.r1, r.c1);
                        self.grid.set(g);
                        self.set_status(format!("Went to {}.", typed.trim()));
                    }
                    Err(why) => self.set_status(why),
                }
                self.changed();
            }
            TabCmd::GoToCancel => {
                self.going.set(false);
                self.changed();
            }
            TabCmd::CodeDone => {
                let typed = self.code_text.get_cloned().text().to_string();
                let sel = self.grid.get_cloned().selection();
                let res = crate::format::set_code(&mut self.doc.borrow_mut(), sel, &typed);
                match res {
                    Ok(m) => {
                        self.coding.set(false);
                        self.rev.set(self.rev.get().wrapping_add(1));
                        self.set_status(m);
                    }
                    Err(why) => self.set_status(why),
                }
                self.changed();
            }
            TabCmd::CodeCancel => {
                self.coding.set(false);
                self.changed();
            }
            TabCmd::NameDone => {
                let typed = self.name_text.get_cloned().text().to_string();
                let sel = self.grid.get_cloned().selection();
                let res = match self.name_rename.get() {
                    Some(i) if self.name_refers.get() => crate::data::edit_name_refers(&mut self.doc.borrow_mut(), i, &typed),
                    Some(i) => crate::data::rename_name(&mut self.doc.borrow_mut(), i, &typed),
                    None => crate::data::define_name(&mut self.doc.borrow_mut(), sel, &typed),
                };
                match res {
                    Ok(m) => {
                        self.naming.set(false);
                        self.name_rename.set(None);
                        self.rev.set(self.rev.get().wrapping_add(1));
                        self.set_status(m);
                    }
                    Err(why) => self.set_status(why),
                }
                self.changed();
            }
            TabCmd::SortDone | TabCmd::AngleDone | TabCmd::SplitDone => {
                let typed = match c {
                    TabCmd::SortDone => self.sort_text.get_cloned(),
                    TabCmd::AngleDone => self.angle_text.get_cloned(),
                    _ => self.split_text.get_cloned(),
                }.text().to_string();
                let g = self.grid.get_cloned();
                let res = match c {
                    TabCmd::SortDone => crate::data::custom_sort(&mut self.doc.borrow_mut(), g.selection(), g.cursor, &typed),
                    TabCmd::AngleDone => crate::format::set_angle(&mut self.doc.borrow_mut(), g.selection(), &typed),
                    _ if self.splitting.get() == Some(crate::data::DataCmd::RemoveDuplicatesBy) => crate::data::remove_duplicates(&mut self.doc.borrow_mut(), g.selection(), g.cursor, Some(&typed)),
                    _ if self.splitting.get() == Some(crate::data::DataCmd::EvaluateFormula) => {
                        let (step, say) = crate::whatif::evaluate_next(&self.doc.borrow(), g.cursor, &typed);
                        self.split_text.set(TextEdit::new(&step));
                        Err(say)
                    }
                    _ if matches!(self.splitting.get(), Some(crate::data::DataCmd::ProtectSheet | crate::data::DataCmd::UnprotectSheet | crate::data::DataCmd::WorkbookPassword | crate::data::DataCmd::RangePassword | crate::data::DataCmd::UnlockRange)) => {
                        let kind = self.splitting.get().unwrap_or(crate::data::DataCmd::ProtectSheet);
                        // The password goes as soon as it is used, right or wrong.
                        self.split_text.set(TextEdit::new("").secret(true));
                        crate::whatif::run(&mut self.doc.borrow_mut(), g.selection(), g.cursor, kind, &typed)
                    }
                    _ if self.splitting.get() == Some(crate::data::DataCmd::CheckAccessibility) => {
                        let r = crate::accessibility::step(&mut self.doc.borrow_mut());
                        match self.accessibility_step(r) {
                            Some(done) => Ok(done),
                            None => Err(std::mem::take(&mut self.doc.borrow_mut().status)),
                        }
                    }
                    _ if self.splitting.get() == Some(crate::data::DataCmd::CustomViews) => {
                        let r = crate::customviews::run(&mut self.doc.borrow_mut(), g.cursor, &typed);
                        match r {
                            Ok(crate::customviews::Outcome::Said(say)) => Ok(say),
                            Ok(crate::customviews::Outcome::Show { sheet, cursor, zoom, say }) => {
                                self.show_sheet(sheet);
                                self.set_zoom(zoom);
                                let mut g = self.grid.get_cloned();
                                g.anchor = cursor;
                                g.cursor = cursor;
                                self.grid.set(g);
                                self.show_cell(cursor.0, cursor.1);
                                Ok(say)
                            }
                            Err(why) => Err(why),
                        }
                    }
                    _ if self.splitting.get() == Some(crate::data::DataCmd::Spelling) => {
                        // A word that can't be used keeps the bar open.
                        let r = crate::spelling::answer(&mut self.doc.borrow_mut(), &typed);
                        match r {
                            Err(why) => Err(why),
                            Ok(next) => match self.spelling_step(Ok(next)) {
                                Some(done) => Ok(done),
                                None => Err(std::mem::take(&mut self.doc.borrow_mut().status)),
                            },
                        }
                    }
                    _ if self.splitting.get() == Some(crate::data::DataCmd::GoToSpecial) => {
                        // The bar stays open so next can step through what was found.
                        let r = crate::special::go_to_special(&mut self.doc.borrow_mut(), g.selection(), g.cursor, &typed);
                        match r {
                            Ok(w) => {
                                self.show_cell(w.cursor.0, w.cursor.1);
                                let mut g = self.grid.get_cloned();
                                match w.select {
                                    Some(r) => {
                                        g.anchor = (r.r0, r.c0);
                                        g.cursor = (r.r1, r.c1);
                                    }
                                    None => {
                                        g.anchor = w.cursor;
                                        g.cursor = w.cursor;
                                    }
                                }
                                self.grid.set(g);
                                let mut ed = TextEdit::new("next");
                                ed.select_all();
                                self.split_text.set(ed);
                                self.rev.set(self.rev.get().wrapping_add(1));
                                Err(w.say)
                            }
                            Err(why) => Err(why),
                        }
                    }
                    _ if self.splitting.get() == Some(crate::data::DataCmd::DataAnalysis) => {
                        // A new sheet is shown; a table placed with to stays where it was put.
                        let count = self.doc.borrow().wb.sheet_count();
                        let r = crate::analysis::run(&mut self.doc.borrow_mut(), &typed);
                        if r.is_ok() && self.doc.borrow().wb.sheet_count() > count {
                            self.show_sheet(count as u16);
                        }
                        r
                    }
                    _ if self.splitting.get() == Some(crate::data::DataCmd::ForecastSheet) => {
                        let r = crate::special::forecast_sheet(&mut self.doc.borrow_mut(), g.selection(), g.cursor, &typed);
                        if r.is_ok() {
                            let last = self.doc.borrow().wb.sheet_count().saturating_sub(1) as u16;
                            self.show_sheet(last);
                        }
                        r
                    }
                    _ if self.splitting.get() == Some(crate::data::DataCmd::DataForm) => {
                        // The form stays open on the record it moved to.
                        let r = crate::whatif::form_next(&mut self.doc.borrow_mut(), g.cursor, &typed);
                        match r {
                            Ok((at, text, say)) => {
                                self.show_cell(at.0, at.1);
                                let mut g = self.grid.get_cloned();
                                g.anchor = at;
                                g.cursor = at;
                                self.grid.set(g);
                                let mut ed = TextEdit::new(&text);
                                ed.select_all();
                                self.split_text.set(ed);
                                self.rev.set(self.rev.get().wrapping_add(1));
                                Err(say)
                            }
                            Err(why) => Err(why),
                        }
                    }
                    _ if self.splitting.get().is_some_and(|k| k != crate::data::DataCmd::TextToColumnsAt) => {
                        let kind = self.splitting.get().unwrap_or(crate::data::DataCmd::TextToColumnsAt);
                        crate::whatif::run(&mut self.doc.borrow_mut(), g.selection(), g.cursor, kind, &typed)
                    }
                    _ => crate::data::text_to_columns_at(&mut self.doc.borrow_mut(), g.selection(), g.cursor, &typed),
                };
                match res {
                    Ok(m) => {
                        self.sorting.set(false);
                        self.angling.set(false);
                        self.splitting.set(None);
                        self.rev.set(self.rev.get().wrapping_add(1));
                        self.set_status(m);
                    }
                    Err(why) => self.set_status(why),
                }
                self.changed();
            }
            TabCmd::SeekDone => {
                let typed = self.seek_text.get_cloned().text().to_string();
                let cursor = self.grid.get_cloned().cursor;
                let res = crate::data::goal_seek(&mut self.doc.borrow_mut(), cursor, &typed);
                match res {
                    Ok(m) => {
                        self.seeking.set(false);
                        self.rev.set(self.rev.get().wrapping_add(1));
                        self.set_status(m);
                    }
                    Err(why) => self.set_status(why),
                }
                self.changed();
            }
            TabCmd::SeekCancel => {
                self.seeking.set(false);
                self.changed();
            }
            TabCmd::SortCancel | TabCmd::AngleCancel | TabCmd::SplitCancel => {
                self.sorting.set(false);
                self.angling.set(false);
                self.splitting.set(None);
                self.changed();
            }
            TabCmd::NameCancel => {
                self.naming.set(false);
                self.name_rename.set(None);
                self.changed();
            }
            TabCmd::SizeDone => {
                let Some((s, rows, lo, hi)) = self.size_bar.get() else { return };
                let typed = self.size_text.get_cloned().text().trim().to_string();
                let most = if rows { MAX_ROW_PX } else { MAX_COL_PX };
                let mut d = self.doc.borrow_mut();
                match typed_px(&typed, rows).ok_or(()) {
                    // A row 0 high is a hidden row, as Hide Rows makes it.
                    Ok(px) if rows && px == 0.0 && s == d.sheet => {
                        crate::data::run(&mut d, pergola::widgets::CellRange { r0: lo, c0: 0, r1: hi, c1: 0 }, (lo, 0), crate::data::DataCmd::HideRows);
                    }
                    Ok(px) if px.is_finite() && (0.0..=most).contains(&px) && s == d.sheet => {
                        d.size_preview(rows, lo, hi, px.round());
                        d.size_done();
                    }
                    _ => {
                        d.status = format!("Type a size from 0 to {most} px (0 hides), or with pt{}.", if rows { "" } else { " or ch" });
                        drop(d);
                        self.changed();
                        return;
                    }
                }
                drop(d);
                self.size_bar.set(None);
                self.changed();
            }
            TabCmd::PasteWhat(_) | TabCmd::PasteOp(_) | TabCmd::PasteSkip | TabCmd::PasteTurn => {
                use officina_grid::clip::Arith;
                let Some(mut sp) = self.paste_bar.get() else { return };
                match c {
                    TabCmd::PasteWhat(i) => sp.what = PASTE_WHATS[(i as usize).min(PASTE_WHATS.len() - 1)].1,
                    TabCmd::PasteOp(i) => sp.arith = [None, Some(Arith::Add), Some(Arith::Sub), Some(Arith::Mul), Some(Arith::Div)][(i as usize).min(4)],
                    TabCmd::PasteSkip => sp.skip_blanks = !sp.skip_blanks,
                    _ => sp.transpose = !sp.transpose,
                }
                self.paste_bar.set(Some(sp));
                self.changed();
            }
            TabCmd::PasteDone => {
                let Some(sp) = self.paste_bar.get() else { return };
                let sel = self.grid.get_cloned().selection();
                let mut d = self.doc.borrow_mut();
                match crate::data::paste_with(&mut d, sel, sp, "Paste Special") {
                    Ok(s) => {
                        d.status = s;
                        drop(d);
                        self.paste_bar.set(None);
                    }
                    // The bar stays open to change a choice.
                    Err(e) => d.status = e,
                }
                self.rev.set(self.rev.get().wrapping_add(1));
                self.changed();
            }
            TabCmd::PasteCancel => {
                self.paste_bar.set(None);
                self.changed();
            }
            TabCmd::SizeCancel => {
                self.size_bar.set(None);
                self.changed();
            }
            TabCmd::WarnKeep => {
                self.doc.borrow_mut().keep_warned();
                self.changed();
            }
            TabCmd::WarnUndo => {
                self.doc.borrow_mut().undo_warned();
                self.changed();
            }
        }
    }

    /// Opens the cursor cell's validation list, or says why not.
    pub fn choose_from_list(&self) {
        let (r, c) = self.grid.get_cloned().cursor;
        let mut d = self.doc.borrow_mut();
        let a = officina_grid::addr::CellAddr::new(d.sheet, r, c);
        if crate::source::total_cell(&d.wb, a) {
            let sheet = d.sheet;
            drop(d);
            let items = crate::data::TOTAL_FUNCTIONS.iter().map(|(n, _)| n.to_string()).collect();
            self.list.set(ListPanel { open: true, kind: ListKind::Total, sheet, row: r, col: c, items });
            self.list_search.set(TextEdit::new(""));
            self.list_scroll.set(ScrollState::default());
            return;
        }
        let mut items: Vec<String> = d.wb.list_items(a).iter().map(|v| v.display()).filter(|t| !t.is_empty()).collect();
        if items.is_empty() {
            // Excel's Pick From Drop-down List: the column's own entries, sorted.
            items = crate::data::column_entries(&d.wb, d.sheet, r, c);
            items.sort_by_key(|t| t.to_lowercase());
        }
        if items.is_empty() {
            d.status = "There is nothing in this column to pick from.".into();
            return;
        }
        let sheet = d.sheet;
        drop(d);
        self.list.set(ListPanel { open: true, kind: ListKind::Choose, sheet, row: r, col: c, items });
        self.list_search.set(TextEdit::new(""));
        self.list_scroll.set(ScrollState::default());
    }

    /// Ctrl+[ (`back`) and Ctrl+]: selects the first cell or area the
    /// cursor's formula reads, or the first formula reading the cursor's
    /// cell, preferring the sheet on screen; the status names them all.
    /// Error Checking (to the next problem) or Trace Error (to the source
    /// of the error at the cursor), the cursor moved there.
    pub fn audit(&self, trace: bool) {
        let (r, c) = self.grid.get_cloned().cursor;
        let found = {
            let d = self.doc.borrow();
            if trace {
                crate::audit::trace_error(&d.wb, officina_grid::CellAddr::new(d.sheet, r, c)).map(|path| {
                    let to = *path.last().unwrap_or(&officina_grid::CellAddr::new(d.sheet, r, c));
                    let names: Vec<String> = path.iter().map(|a| officina_grid::addr::a1(a.row, a.col)).collect();
                    let why = match d.wb.get(to) {
                        officina_grid::Value::Err(k) => crate::audit::reason(k),
                        _ => "",
                    };
                    (to.sheet, (to.row, to.col), format!("Trace Error: {}; the source {why}.", names.join(" ← ")))
                })
            } else {
                crate::audit::next_error(&d.wb, d.sheet, (r, c)).map(|(at, why)| (d.sheet, at, why)).ok_or_else(|| "Error Checking found no errors on this sheet.".to_string())
            }
        };
        match found {
            Ok((sheet, (r, c), say)) => {
                self.show_sheet(sheet);
                self.show_cell(r, c);
                let mut g = self.grid.get_cloned();
                g.anchor = (r, c);
                g.cursor = (r, c);
                self.grid.set(g);
                self.set_status(say);
            }
            Err(why) => self.set_status(why),
        }
    }

    pub fn trace(&self, back: bool) {
        let (r, c) = self.grid.get_cloned().cursor;
        let (areas, own) = {
            let d = self.doc.borrow();
            let areas: Vec<officina_grid::Rect> = if back {
                crate::data::precedents(&d.wb, d.sheet, r, c)
            } else {
                crate::data::dependents(&d.wb, d.sheet, r, c, crate::data::MAX_DEPENDENTS).into_iter().map(|a| officina_grid::Rect { sheet: a.sheet, r0: a.row, c0: a.col, r1: a.row, c1: a.col }).collect()
            };
            (areas, d.sheet)
        };
        let Some(&to) = areas.iter().find(|a| a.sheet == own).or(areas.first()) else {
            self.set_status(if back { "This cell has no formula reading other cells." } else { "No formula reads this cell." });
            return;
        };
        let name = |a: &officina_grid::Rect| {
            let d = self.doc.borrow();
            let place = range_name(CellRange { r0: a.r0, c0: a.c0, r1: a.r1, c1: a.c1 });
            let sheet = d.wb.sheet_name(a.sheet);
            let sheet = if sheet.chars().all(|ch| ch.is_alphanumeric() || ch == '_') { sheet } else { format!("'{}'", sheet.replace('\'', "''")) };
            if a.sheet == own { place } else { format!("{sheet}!{place}") }
        };
        let list: Vec<String> = areas.iter().take(8).map(name).collect();
        let more = if areas.len() > 8 { format!(" and {} more", areas.len() - 8) } else { String::new() };
        let what = if back { "Precedents" } else { "Dependents" };
        let status = if areas.len() == 1 { format!("{what}: {}.", list[0]) } else { format!("{what} ({}): {}{more}.", areas.len(), list.join(", ")) };
        self.show_sheet(to.sheet);
        self.show_cell(to.r0, to.c0);
        let mut g = self.grid.get_cloned();
        g.anchor = (to.r1, to.c1);
        g.cursor = (to.r0, to.c0);
        self.grid.set(g);
        self.set_status(status);
    }

    /// Format Painter on, with the selection's formats; pressed again while
    /// on, it stays on until Escape.
    pub fn painter_on(&self) {
        let again = self.painter.borrow_mut().as_mut().map(|p| p.2 = true).is_some();
        if again {
            self.set_status("Format Painter stays on: select cells to paint, Escape to stop.");
            return;
        }
        let sel = self.grid.get_cloned().selection();
        let d = self.doc.borrow();
        let src = officina_grid::Rect { sheet: d.sheet, r0: sel.r0, c0: sel.c0, r1: sel.r1, c1: sel.c1 };
        let clip = officina_grid::clip::Clip::take(&d.wb, src, false);
        drop(d);
        *self.painter.borrow_mut() = Some((Rc::new(clip), src, false));
        self.set_status("Format Painter: select the cells to paint.");
    }

    /// Paints the selection with Format Painter's formats, then (unless kept
    /// on) turns it off.
    pub fn paint(&self) {
        let Some((clip, src, keep)) = self.painter.borrow().clone() else { return };
        let sel = self.grid.get_cloned().selection();
        let done = crate::data::paint_formats(&mut self.doc.borrow_mut(), &clip, src, sel);
        if !keep {
            *self.painter.borrow_mut() = None;
        }
        match done {
            Ok(a) => {
                let mut g = self.grid.get_cloned();
                g.anchor = (a.r0, a.c0);
                g.cursor = (a.r1, a.c1);
                self.grid.set(g);
                self.set_status(if keep { "Formats painted. Format Painter is still on; Escape stops it." } else { "Formats painted." });
            }
            Err(why) => self.set_status(why),
        }
    }

    /// The status bar's summary of the selection (Average, Count, Sum).
    /// Shows where a spelling check stopped: the word's cell, the bar with
    /// its first suggestion, the word and the rest in the status. The
    /// check's end (or its failure) closes the bar and is returned.
    /// Goes to the issue and keeps the bar open (`None`), or closes it
    /// with the summary.
    fn accessibility_step(&self, r: crate::accessibility::Step) -> Option<String> {
        match r {
            crate::accessibility::Step::Show { sheet, at, say } => {
                self.show_sheet(sheet);
                self.show_cell(at.0, at.1);
                let mut g = self.grid.get_cloned();
                g.anchor = at;
                g.cursor = at;
                self.grid.set(g);
                self.split_text.set(TextEdit::new(""));
                self.splitting.set(Some(crate::data::DataCmd::CheckAccessibility));
                self.rev.set(self.rev.get().wrapping_add(1));
                self.doc.borrow_mut().status = say;
                None
            }
            crate::accessibility::Step::Done(m) => {
                if self.splitting.get() == Some(crate::data::DataCmd::CheckAccessibility) {
                    self.splitting.set(None);
                }
                self.rev.set(self.rev.get().wrapping_add(1));
                self.set_status(m.clone());
                Some(m)
            }
        }
    }

    fn spelling_step(&self, r: Result<crate::spelling::Next, String>) -> Option<String> {
        match r {
            Ok(crate::spelling::Next::Word { cursor, text, say }) => {
                self.show_cell(cursor.0, cursor.1);
                let mut g = self.grid.get_cloned();
                g.anchor = cursor;
                g.cursor = cursor;
                self.grid.set(g);
                let mut ed = TextEdit::new(&text);
                ed.select_all();
                self.split_text.set(ed);
                self.splitting.set(Some(crate::data::DataCmd::Spelling));
                self.rev.set(self.rev.get().wrapping_add(1));
                self.doc.borrow_mut().status = say;
                None
            }
            Ok(crate::spelling::Next::Done(m)) | Err(m) => {
                if self.splitting.get() == Some(crate::data::DataCmd::Spelling) {
                    self.splitting.set(None);
                }
                self.rev.set(self.rev.get().wrapping_add(1));
                self.set_status(m.clone());
                Some(m)
            }
        }
    }

    pub fn selection_summary(&self) -> Option<String> {
        let sel = self.grid.get_cloned().selection();
        let sheet = self.doc.borrow().sheet;
        let shown = self.stats_shown.get();
        let key = (self.rev.get(), sheet, sel, shown);
        if let Some((k, v)) = &*self.stats_cache.borrow() {
            if *k == key {
                return v.clone();
            }
        }
        let v = crate::data::selection_summary(&self.doc.borrow().wb, sheet, sel, shown);
        *self.stats_cache.borrow_mut() = Some((key, v.clone()));
        v
    }

    /// Opens the list of functions (Shift+F3) or of names (F3) for the
    /// cursor cell's formula. A cell being edited stays open.
    pub fn formula_list(&self, kind: ListKind) {
        let (r, c) = self.grid.get_cloned().cursor;
        let mut d = self.doc.borrow_mut();
        let items = if kind == ListKind::Name { crate::data::paste_names(&d) } else { crate::data::function_names() };
        if items.is_empty() {
            d.status = "This workbook has no names to paste. Define one with Define Name….".into();
            return;
        }
        let sheet = d.sheet;
        drop(d);
        self.list.set(ListPanel { open: true, kind, sheet, row: r, col: c, items });
        self.list_search.set(TextEdit::new(""));
        self.list_scroll.set(ScrollState::default());
    }

    /// Types item `k` of those the list's search shows into its cell.
    pub fn list_pick(&self, k: usize) {
        let p = self.list.get_cloned();
        let shown = p.shown(self.list_search.get_cloned().text());
        self.list.set(ListPanel::default());
        let Some(text) = shown.get(k).and_then(|&i| p.items.get(i)) else { return };
        let mut d = self.doc.borrow_mut();
        if d.sheet != p.sheet {
            return;
        }
        if p.kind == ListKind::Total {
            let Some(k) = crate::data::TOTAL_FUNCTIONS.iter().position(|(n, _)| n == text) else { return };
            let msg = crate::data::total_fn(&mut d, p.row, p.col, k);
            d.status = match msg { Ok(m) | Err(m) => m };
            drop(d);
            self.rev.set(self.rev.get().wrapping_add(1));
            return;
        }
        if p.kind != ListKind::Choose {
            // Into the open editor at its caret, or a new formula.
            drop(d);
            let mut g = self.grid.get_cloned();
            if g.cursor != (p.row, p.col) {
                return;
            }
            let ed = g.edit.get_or_insert_with(|| TextEdit::new(""));
            if ed.text().is_empty() {
                ed.insert("=");
            }
            ed.insert(text);
            if p.kind == ListKind::Function {
                ed.insert("(");
            }
            g.anchor = g.cursor;
            self.grid.set(g);
            return;
        }
        // A text that would read as a formula or a number stays the item's text.
        d.type_into(p.row, p.col, text);
        drop(d);
        self.rev.set(self.rev.get().wrapping_add(1));
    }

    /// Dedicated `28 px` Sheet Tabs strip at `y`: `+`, `‹`, `›`, scrollable
    /// sheet tabs with color accent indicator, and compact `⋯` sheet actions.
    /// Never hijacked by transient bars (which render in [`Self::render_inline_bar`]).
    fn render_sheet_tabs(&self, ctx: &mut Ctx, w: f32, y: f32) {
        use crate::tabs::{TabCmd, TABS_H, TABS_X};
        let t = ctx.theme;
        let push = |c: TabCmd| {
            let cmds = self.cmds.clone();
            move || crate::chrome::push_cmd(&cmds, Cmd::Tab(c))
        };
        ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, TABS_H), fill: t.bg_surface(), radius: 0.0 });
        ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, 1.0), fill: t.border_default(), radius: 0.0 });
        Button::ghost("Add Sheet")
            .icon(pergola::widgets::phosphor::PLUS)
            .icon_size(14.0)
            .at(4.0, y + 3.0)
            .width(26.0)
            .height(22.0)
            .tooltip("Add Sheet  Shift+F11")
            .on_click(push(TabCmd::Add))
            .render(ctx);
        Button::ghost("Previous Sheet Tab")
            .icon(pergola::widgets::phosphor::CARET_LEFT)
            .icon_size(14.0)
            .at(32.0, y + 3.0)
            .width(24.0)
            .height(22.0)
            .tooltip("Scroll Tabs Left")
            .on_click(push(TabCmd::Earlier))
            .render(ctx);
        Button::ghost("Next Sheet Tab")
            .icon(pergola::widgets::phosphor::CARET_RIGHT)
            .icon_size(14.0)
            .at(58.0, y + 3.0)
            .width(24.0)
            .height(22.0)
            .tooltip("Scroll Tabs Right")
            .on_click(push(TabCmd::Later))
            .render(ctx);
        let d = self.doc.borrow();
        let first = self.tab_first.get().min(d.wb.sheet_count().saturating_sub(1) as u16);
        let tab_room = (w - TABS_X - 36.0).max(0.0);
        for (s, x, tw) in crate::tabs::visible(&d.wb, first, tab_room) {
            let on = s == d.sheet;
            let r = Rect::new(TABS_X + x, y + 1.0, tw - 2.0, TABS_H - 2.0);
            // The tab holds its label and bars, so a press on any of them
            // reaches the tab (a sibling label took the press and dropped it).
            let hit = ctx.push(Node::Rect { rect: r, fill: if on { t.bg_canvas() } else { Color::TRANSPARENT }, radius: 0.0 });
            // Its colour as a bar along the bottom (thicker on screen), or
            // the accent under the tab on screen.
            match d.wb.sheet(s).tab_color {
                Some(rgb) => {
                    let h = if on { 4.0 } else { 3.0 };
                    ctx.add(Node::Rect { rect: Rect::new(TABS_X + x, y + TABS_H - 1.0 - h, tw - 2.0, h), fill: crate::tabs::color(rgb), radius: 0.0 });
                }
                None if on => {
                    ctx.add(Node::Rect { rect: Rect::new(TABS_X + x, y + TABS_H - 3.0, tw - 2.0, 2.0), fill: t.accent_mark(), radius: 0.0 });
                }
                None => {}
            }
            let st = crate::tabs::style(if on { t.text_primary() } else { t.text_secondary() }, on);
            let name = d.wb.sheet_name(s);
            ctx.add(Node::Text { rect: Rect::new(TABS_X + x + 12.0, y + 6.0, tw - 24.0, 18.0), content: name, style: st });
            ctx.pop();
            let cmds = self.cmds.clone();
            ctx.on_click(hit, move || crate::chrome::push_cmd(&cmds, Cmd::Tab(TabCmd::Go(s))));
        }
        drop(d);
        if w >= TABS_X + 40.0 {
            crate::chrome::render_sheet_ops_button(self, ctx, w - 30.0, y + 3.0);
        }
    }

    /// Transient inline contextual bar rendered cleanly ABOVE the `28 px` sheet
    /// tabs strip whenever a contextual editor (Rename, Comment/Thread, Link,
    /// Go To, Custom Format, Sort, Goal Seek, Size, Paste Special, Color) is open.
    /// Emits zero nodes when idle so the default canvas stays `>= 75%`.
    fn render_inline_bar(&self, ctx: &mut Ctx, w: f32, y: f32) {
        use crate::tabs::TabCmd;
        let t = ctx.theme;
        let push = |c: TabCmd| {
            let cmds = self.cmds.clone();
            move || crate::chrome::push_cmd(&cmds, Cmd::Tab(c))
        };
        let backdrop = |ctx: &mut Ctx| {
            let back = ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, INLINE_BAR_H), fill: t.bg_elevated(), radius: 0.0 });
            ctx.on_click(back, || {});
            ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, 1.0), fill: t.border_default(), radius: 0.0 });
        };
        let cy = y + 3.0;
        if self.renaming.get() {
            backdrop(ctx);
            let st = crate::tabs::style(t.text_primary(), true);
            ctx.add(Node::Text { rect: Rect::new(12.0, cy + 5.0, 100.0, 18.0), content: "Rename sheet".into(), style: st });
            let fw = (w - 120.0 - 180.0).clamp(80.0, 320.0);
            let cmds = self.cmds.clone();
            TextField::new(self.rename_text.clone()).autofocus(true).at(116.0, cy).width(fw).on_submit(move |_| crate::chrome::push_cmd(&cmds, Cmd::Tab(TabCmd::RenameDone))).render(ctx);
            Button::primary("Rename").at(124.0 + fw, cy).width(80.0).on_click(push(TabCmd::RenameDone)).render(ctx);
            Button::secondary("Cancel").at(212.0 + fw, cy).width(72.0).on_click(push(TabCmd::RenameCancel)).render(ctx);
            return;
        }
        let warned = self.doc.borrow().warned.clone();
        if let Some((a, msg)) = warned {
            backdrop(ctx);
            let st = crate::tabs::style(t.text_primary(), true);
            let label = format!("{}: {msg} Keep it?", officina_grid::addr::a1(a.row, a.col));
            let lw = (w - 180.0).max(80.0);
            ctx.add(Node::Text { rect: Rect::new(12.0, cy + 5.0, lw, 18.0), content: label, style: st });
            Button::primary("Keep").at(w - 160.0, cy).width(72.0).on_click(push(TabCmd::WarnKeep)).render(ctx);
            Button::secondary("Undo").at(w - 80.0, cy).width(72.0).on_click(push(TabCmd::WarnUndo)).render(ctx);
            return;
        }
        if let Some(people) = self.mention_people.get_cloned() {
            backdrop(ctx);
            let query = self.mention_query.get_cloned();
            let suggestions: Vec<_> = people.matches(query.text()).collect();
            let can_add = crate::comment::email_address(query.text()).is_some();
            let width = (w - 24.0).clamp(240.0, 440.0);
            let top = y - 32.0 * ((suggestions.len() + usize::from(can_add)).max(1)) as f32;
            let back = ctx.add(Node::Rect { rect: Rect::new(12.0, top, width, y - top), fill: t.bg_surface(), radius: 4.0 });
            ctx.on_click(back, || {});
            let cmds = self.cmds.clone();
            TextField::new(self.mention_query.clone()).key(0x5348_4d51)
                .placeholder("Find a person or enter an email")
                .autofocus(true).at(12.0, cy).width((width - 74.0).max(80.0))
                .on_submit(move |_| crate::chrome::push_cmd(&cmds, Cmd::Tab(TabCmd::MentionSubmit))).render(ctx);
            Button::secondary("Cancel").at(width - 54.0, cy).width(66.0)
                .on_click(push(TabCmd::MentionClose)).render(ctx);
            if suggestions.is_empty() && !can_add {
                ctx.add(Node::Text { rect: Rect::new(20.0, top + 8.0, width - 16.0, 18.0),
                    content: "No matching workbook participants".into(), style: crate::tabs::style(t.text_secondary(), false) });
            }
            for (i, person) in suggestions.iter().enumerate() {
                let label = if person.name.is_empty() || person.name == person.user_id || person.user_id.is_empty() {
                    if person.name.is_empty() { person.user_id.to_string() } else { person.name.to_string() }
                } else {
                    format!("{} · {}", person.name, person.user_id)
                };
                Button::secondary(label.chars().take(64).collect::<String>())
                    .at(16.0, top + 32.0 * i as f32 + 2.0).width(width - 8.0)
                    .on_click(push(TabCmd::MentionPick(person.id))).render(ctx);
            }
            if can_add {
                Button::primary("Mention this email").at(16.0, y - 30.0).width(width - 8.0)
                    .on_click(push(TabCmd::MentionSubmit)).render(ctx);
            }
            return;
        }
        if let (Some((_, r, c)), Some(thread)) = (self.commenting.get(), self.thread_edit.get_cloned()) {
            backdrop(ctx);
            let here = officina_grid::addr::a1(r, c);
            let messages = thread.messages();
            let current = messages.get(thread.index);
            let label = match current {
                Some(m) => format!("{} · {}/{} · {}", here, thread.index + 1, messages.len(), m.author.name),
                None if messages.is_empty() => format!("New thread on {here}"),
                None => format!("Reply on {here}"),
            };
            let st = crate::tabs::style(t.text_primary(), true);
            ctx.add(Node::Text { rect: Rect::new(12.0, cy + 5.0, 186.0, 18.0), content: label, style: st });
            let fw = (w - 536.0).max(88.0);
            let cmds = self.cmds.clone();
            TextField::new(self.comment_text.clone()).key(0x5348_5443).autofocus(true).at(200.0, cy).width(fw)
                .on_submit(move |_| crate::chrome::push_cmd(&cmds, Cmd::Tab(TabCmd::CommentDone))).render(ctx);
            Button::secondary("@ Mention").at(208.0 + fw, cy).width(80.0)
                .on_click(push(TabCmd::MentionOpen)).render(ctx);
            let x = 292.0 + fw;
            if thread.unchanged(&self.comment_text.get_cloned()) {
                if thread.index > 0 {
                    Button::secondary("‹").at(x, cy).width(28.0).tooltip("Previous message")
                        .on_click(push(TabCmd::ThreadMessage(thread.index - 1))).render(ctx);
                }
                if thread.index + 1 < messages.len() {
                    Button::secondary("›").at(x + 32.0, cy).width(28.0).tooltip("Next message")
                        .on_click(push(TabCmd::ThreadMessage(thread.index + 1))).render(ctx);
                }
                if current.is_some() && messages.len() < officina_grid::comments::MAX_THREAD_MESSAGES {
                    Button::secondary("Reply").at(x + 64.0, cy).width(56.0)
                        .on_click(push(TabCmd::ThreadMessage(messages.len()))).render(ctx);
                }
            }
            Button::primary(if current.is_some() { "Save" } else { "Post" })
                .at(x + 124.0, cy).width(56.0).on_click(push(TabCmd::CommentDone)).render(ctx);
            Button::secondary("Cancel").at(x + 184.0, cy).width(64.0).on_click(push(TabCmd::CommentCancel)).render(ctx);
            return;
        }
        if let Some((_, r, c)) = self.commenting.get() {
            backdrop(ctx);
            let st = crate::tabs::style(t.text_primary(), true);
            let label = format!("Comment on {}", officina_grid::addr::a1(r, c));
            ctx.add(Node::Text { rect: Rect::new(12.0, cy + 5.0, 130.0, 18.0), content: label, style: st });
            use pergola::inline::Emphasis;
            let fw = (w - 444.0).clamp(88.0, 640.0);
            let cmds = self.cmds.clone();
            TextField::new(self.comment_text.clone()).key(0x5348_4e43).autofocus(true).at(146.0, cy).width(fw).on_submit(move |_| crate::chrome::push_cmd(&cmds, Cmd::Tab(TabCmd::CommentDone))).render(ctx);
            let edit = self.comment_text.get_cloned();
            let mut x = 154.0 + fw;
            for (label, tip, mark) in [
                ("B", "Bold (Ctrl+B)", Emphasis::Bold),
                ("I", "Italic (Ctrl+I)", Emphasis::Italic),
                ("U", "Underline (Ctrl+U)", Emphasis::Underline),
                ("S̶", "Strikethrough (Ctrl+Shift+U)", Emphasis::Strike),
            ] {
                Button::secondary(label)
                    .active(edit.emphasis_active(mark))
                    .at(x, cy).width(32.0).tooltip(tip).retain_focus_on_press().on_click(push(TabCmd::CommentFormat(mark))).render(ctx);
                x += 36.0;
            }
            Button::primary("Save").at(x, cy).width(64.0).on_click(push(TabCmd::CommentDone)).render(ctx);
            Button::secondary("Cancel").at(x + 68.0, cy).width(64.0).on_click(push(TabCmd::CommentCancel)).render(ctx);
            return;
        }
        if self.seeking.get() {
            backdrop(ctx);
            let st = crate::tabs::style(t.text_primary(), true);
            let (r, c) = self.grid.get_cloned().cursor;
            ctx.add(Node::Text { rect: Rect::new(12.0, cy + 5.0, 130.0, 18.0), content: format!("Set {} to", officina_grid::addr::a1(r, c)), style: st });
            let fw = (w - 142.0 - 360.0).clamp(140.0, 320.0);
            let cmds = self.cmds.clone();
            TextField::new(self.seek_text.clone()).key(0x5348_534b).autofocus(true).placeholder("100, B2").at(134.0, cy).width(fw).on_submit(move |_| crate::chrome::push_cmd(&cmds, Cmd::Tab(TabCmd::SeekDone))).render(ctx);
            Button::primary("Seek").at(142.0 + fw, cy).width(64.0).on_click(push(TabCmd::SeekDone)).render(ctx);
            Button::secondary("Cancel").at(214.0 + fw, cy).width(72.0).on_click(push(TabCmd::SeekCancel)).render(ctx);
            ctx.add(Node::Text { rect: Rect::new(294.0 + fw, cy + 5.0, 260.0, 18.0), content: "the value, then the cell to change".into(), style: crate::tabs::style(t.text_secondary(), false) });
            return;
        }
        if let Some(kind) = self.splitting.get() {
            backdrop(ctx);
            let (label, example, button, hint) = crate::whatif::bar(kind);
            let st = crate::tabs::style(t.text_primary(), true);
            ctx.add(Node::Text { rect: Rect::new(12.0, cy + 5.0, 100.0, 18.0), content: label.into(), style: st });
            let fw = (w - 112.0 - 520.0).clamp(180.0, 320.0);
            let cmds = self.cmds.clone();
            TextField::new(self.split_text.clone()).key(0x5348_5350).placeholder(example).autofocus(true).at(104.0, cy).width(fw).on_submit(move |_| crate::chrome::push_cmd(&cmds, Cmd::Tab(TabCmd::SplitDone))).render(ctx);
            Button::primary(button).at(112.0 + fw, cy).width(72.0).on_click(push(TabCmd::SplitDone)).render(ctx);
            Button::secondary("Cancel").at(192.0 + fw, cy).width(72.0).on_click(push(TabCmd::SplitCancel)).render(ctx);
            let room = (w - 284.0 - fw).max(0.0);
            let hint_style = crate::tabs::style(t.text_secondary(), false);
            let shown = fit_text(hint, room, &hint_style);
            let id = ctx.add(Node::Text { rect: Rect::new(272.0 + fw, cy + 5.0, room, 18.0), content: shown.clone(), style: hint_style });
            if shown != hint {
                ctx.tooltip(id, hint);
            }
            return;
        }
        if self.sorting.get() || self.angling.get() {
            backdrop(ctx);
            let sort = self.sorting.get();
            let st = crate::tabs::style(t.text_primary(), true);
            ctx.add(Node::Text { rect: Rect::new(12.0, cy + 5.0, 100.0, 18.0), content: if sort { "Sort by" } else { "Turn text" }.into(), style: st });
            let fw = if sort { (w - 112.0 - 170.0).clamp(160.0, 480.0) } else { 90.0 };
            let cmds = self.cmds.clone();
            let done = if sort { TabCmd::SortDone } else { TabCmd::AngleDone };
            let field = if sort { TextField::new(self.sort_text.clone()).key(0x5348_5354).placeholder("Region, Sales desc") } else { TextField::new(self.angle_text.clone()).key(0x5348_414e).placeholder("-90 to 90") };
            field.autofocus(true).at(104.0, cy).width(fw).on_submit(move |_| crate::chrome::push_cmd(&cmds, Cmd::Tab(done))).render(ctx);
            Button::primary(if sort { "Sort" } else { "Turn" }).at(112.0 + fw, cy).width(64.0).on_click(push(done)).render(ctx);
            Button::secondary("Cancel").at(184.0 + fw, cy).width(72.0).on_click(push(if sort { TabCmd::SortCancel } else { TabCmd::AngleCancel })).render(ctx);
            if !sort {
                ctx.add(Node::Text { rect: Rect::new(264.0 + fw, cy + 5.0, 260.0, 18.0), content: "degrees, counter-clockwise".into(), style: crate::tabs::style(t.text_secondary(), false) });
            }
            return;
        }
        if self.naming.get() {
            backdrop(ctx);
            let st = crate::tabs::style(t.text_primary(), true);
            let sel = self.grid.get_cloned().selection();
            let label = match self.name_rename.get() {
                Some(i) if self.name_refers.get() => format!("{} refers to", crate::data::name_rows(&self.doc.borrow().wb).get(i).map_or(String::new(), |r| crate::data::shown_name(&r.name).to_string())),
                Some(i) => format!("Rename {} to", crate::data::name_rows(&self.doc.borrow().wb).get(i).map_or(String::new(), |r| crate::data::shown_name(&r.name).to_string())),
                None => format!("Name {}", range_name(sel)),
            };
            ctx.add(Node::Text { rect: Rect::new(12.0, cy + 5.0, 150.0, 18.0), content: label, style: st });
            let fw = (w - 160.0 - 170.0).clamp(120.0, 320.0);
            let cmds = self.cmds.clone();
            TextField::new(self.name_text.clone()).key(0x5348_4e4d).autofocus(true).placeholder("Prices, Tax_rate…").at(152.0, cy).width(fw).on_submit(move |_| crate::chrome::push_cmd(&cmds, Cmd::Tab(TabCmd::NameDone))).render(ctx);
            Button::primary(match (self.name_rename.get().is_some(), self.name_refers.get()) { (true, true) => "Change", (true, false) => "Rename", _ => "Name" }).at(160.0 + fw, cy).width(64.0).on_click(push(TabCmd::NameDone)).render(ctx);
            Button::secondary("Cancel").at(232.0 + fw, cy).width(72.0).on_click(push(TabCmd::NameCancel)).render(ctx);
            return;
        }
        if self.coding.get() {
            backdrop(ctx);
            let st = crate::tabs::style(t.text_primary(), true);
            ctx.add(Node::Text { rect: Rect::new(12.0, cy + 5.0, 100.0, 18.0), content: "Format code".into(), style: st });
            let fw = (w - 112.0 - 170.0).clamp(120.0, 420.0);
            let cmds = self.cmds.clone();
            TextField::new(self.code_text.clone()).key(0x5348_4643).autofocus(true).placeholder("0.000, #,##0 \"kg\" or yyyy-mm-dd").at(104.0, cy).width(fw).on_submit(move |_| crate::chrome::push_cmd(&cmds, Cmd::Tab(TabCmd::CodeDone))).render(ctx);
            Button::primary("Apply").at(112.0 + fw, cy).width(64.0).on_click(push(TabCmd::CodeDone)).render(ctx);
            Button::secondary("Cancel").at(184.0 + fw, cy).width(72.0).on_click(push(TabCmd::CodeCancel)).render(ctx);
            return;
        }
        if self.going.get() {
            backdrop(ctx);
            let st = crate::tabs::style(t.text_primary(), true);
            ctx.add(Node::Text { rect: Rect::new(12.0, cy + 5.0, 60.0, 18.0), content: "Go to".into(), style: st });
            let fw = (w - 80.0 - 170.0).clamp(120.0, 420.0);
            let cmds = self.cmds.clone();
            TextField::new(self.goto_text.clone()).key(0x5348_4754).autofocus(true).placeholder("B4, B4:D9, Sheet2!A1 or a name").at(72.0, cy).width(fw).on_submit(move |_| crate::chrome::push_cmd(&cmds, Cmd::Tab(TabCmd::GoToDone))).render(ctx);
            Button::primary("Go").at(80.0 + fw, cy).width(64.0).on_click(push(TabCmd::GoToDone)).render(ctx);
            Button::secondary("Cancel").at(152.0 + fw, cy).width(72.0).on_click(push(TabCmd::GoToCancel)).render(ctx);
            return;
        }
        if let Some((_, r, c)) = self.linking.get() {
            backdrop(ctx);
            let st = crate::tabs::style(t.text_primary(), true);
            let label = format!("Link from {}", officina_grid::addr::a1(r, c));
            ctx.add(Node::Text { rect: Rect::new(12.0, cy + 5.0, 130.0, 18.0), content: label, style: st });
            let fw = (w - 150.0 - 180.0).clamp(120.0, 640.0);
            let cmds = self.cmds.clone();
            TextField::new(self.link_text.clone()).autofocus(true).placeholder("https://… or Sheet2!B4").at(146.0, cy).width(fw).on_submit(move |_| crate::chrome::push_cmd(&cmds, Cmd::Tab(TabCmd::LinkDone))).render(ctx);
            Button::primary("Save").at(154.0 + fw, cy).width(72.0).on_click(push(TabCmd::LinkDone)).render(ctx);
            Button::secondary("Cancel").at(234.0 + fw, cy).width(72.0).on_click(push(TabCmd::LinkCancel)).render(ctx);
            return;
        }
        if let Some(sp) = self.paste_bar.get() {
            backdrop(ctx);
            use officina_grid::clip::Arith;
            let st = crate::tabs::style(t.text_primary(), true);
            let mut x = 12.0;
            ctx.add(Node::Text { rect: Rect::new(x, cy + 5.0, 44.0, 18.0), content: "Paste".into(), style: st.clone() });
            x += 46.0;
            let chip = |ctx: &mut Ctx, label: &str, on: bool, x: f32, w: f32, c: TabCmd| {
                Button::secondary(label).active(on).at(x, cy).width(w).on_click(push(c)).render(ctx);
            };
            for (i, (label, what)) in PASTE_WHATS.into_iter().enumerate() {
                let w = 12.0 + 7.0 * label.len() as f32;
                chip(ctx, label, sp.what == what, x, w, TabCmd::PasteWhat(i as u8));
                x += w + 4.0;
            }
            x += 10.0;
            for (i, (label, op)) in [("None", None), ("+", Some(Arith::Add)), ("−", Some(Arith::Sub)), ("×", Some(Arith::Mul)), ("÷", Some(Arith::Div))].into_iter().enumerate() {
                let w = if i == 0 { 48.0 } else { 28.0 };
                chip(ctx, label, sp.arith == op, x, w, TabCmd::PasteOp(i as u8));
                x += w + 4.0;
            }
            x += 10.0;
            chip(ctx, "Skip blanks", sp.skip_blanks, x, 92.0, TabCmd::PasteSkip);
            x += 96.0;
            chip(ctx, "Transpose", sp.transpose, x, 84.0, TabCmd::PasteTurn);
            x += 98.0;
            Button::primary("Paste").at(x, cy).width(64.0).on_click(push(TabCmd::PasteDone)).render(ctx);
            Button::secondary("Cancel").at(x + 70.0, cy).width(64.0).on_click(push(TabCmd::PasteCancel)).render(ctx);
            return;
        }
        if let Some((_, rows, lo, hi)) = self.size_bar.get() {
            backdrop(ctx);
            let st = crate::tabs::style(t.text_primary(), true);
            let name = |i: u32| if rows { (i + 1).to_string() } else { officina_grid::addr::col_name(i) };
            let span = if lo == hi { name(lo) } else { format!("{}–{}", name(lo), name(hi)) };
            let label = if rows { format!("Height of row {span}") } else { format!("Width of column {span}") };
            ctx.add(Node::Text { rect: Rect::new(12.0, cy + 5.0, 200.0, 18.0), content: label, style: st });
            let cmds = self.cmds.clone();
            TextField::new(self.size_text.clone()).autofocus(true).at(216.0, cy).width(90.0).on_submit(move |_| crate::chrome::push_cmd(&cmds, Cmd::Tab(TabCmd::SizeDone))).render(ctx);
            Button::primary("Set").at(314.0, cy).width(72.0).on_click(push(TabCmd::SizeDone)).render(ctx);
            Button::secondary("Cancel").at(394.0, cy).width(72.0).on_click(push(TabCmd::SizeCancel)).render(ctx);
            return;
        }
        if let Some(fill) = self.color_bar.get() {
            backdrop(ctx);
            use crate::format::FormatCmd;
            let st = crate::tabs::style(t.text_primary(), true);
            ctx.add(Node::Text { rect: Rect::new(12.0, cy + 5.0, 90.0, 18.0), content: if fill { "Fill colour" } else { "Text colour" }.into(), style: st });
            let mut x = 100.0;
            for (rgb, _) in crate::tabs::COLORS.iter().chain(&crate::format::LIGHT_COLORS) {
                let sw = ctx.add(Node::Rect { rect: Rect::new(x, cy + 4.0, 18.0, 18.0), fill: crate::tabs::color(*rgb), radius: 4.0 });
                let (cmds, rgb) = (self.cmds.clone(), *rgb);
                ctx.on_click(sw, move || crate::chrome::push_cmd(&cmds, Cmd::Format(FormatCmd::Color(fill, Some(rgb)))));
                x += 24.0;
            }
            let cmds = self.cmds.clone();
            Button::secondary(if fill { "No Fill" } else { "Automatic" }).at(x + 8.0, cy).width(88.0).on_click(move || crate::chrome::push_cmd(&cmds, Cmd::Format(FormatCmd::Color(fill, None)))).render(ctx);
            let cmds = self.cmds.clone();
            TextField::new(self.hex_text.clone()).key(0x5348_4858).placeholder("#RRGGBB").at(x + 104.0, cy).width(92.0).on_submit(move |_| crate::chrome::push_cmd(&cmds, Cmd::ColorHex)).render(ctx);
            let cmds = self.cmds.clone();
            Button::secondary("Set").at(x + 202.0, cy).width(52.0).on_click(move || crate::chrome::push_cmd(&cmds, Cmd::ColorHex)).render(ctx);
            let cmds = self.cmds.clone();
            Button::secondary("Cancel").at(x + 260.0, cy).width(72.0).on_click(move || crate::chrome::push_cmd(&cmds, Cmd::ColorBarClose)).render(ctx);
            return;
        }
        if self.coloring.get() {
            backdrop(ctx);
            let st = crate::tabs::style(t.text_primary(), true);
            ctx.add(Node::Text { rect: Rect::new(12.0, cy + 5.0, 100.0, 18.0), content: "Tab colour".into(), style: st });
            let mut x = 100.0;
            for (rgb, _) in crate::tabs::COLORS {
                let sw = ctx.add(Node::Rect { rect: Rect::new(x, cy + 4.0, 18.0, 18.0), fill: crate::tabs::color(rgb), radius: 4.0 });
                let cmds = self.cmds.clone();
                ctx.on_click(sw, move || crate::chrome::push_cmd(&cmds, Cmd::Tab(TabCmd::Color(Some(rgb)))));
                x += 24.0;
            }
            Button::secondary("None").at(x + 8.0, cy).width(64.0).on_click(push(TabCmd::Color(None))).render(ctx);
            Button::secondary("Cancel").at(x + 80.0, cy).width(72.0).on_click(push(TabCmd::ColorCancel)).render(ctx);
        }
    }

    /// The fill options menu, hanging under its button: fill again by
    /// copying, as a series, only the formats, or without them.
    fn render_fill_menu(&self, ctx: &mut Ctx, w: f32, h: f32) {
        use crate::data::DataCmd;
        let at = {
            let d = self.doc.borrow();
            d.last_fill.filter(|_| d.can_refill()).and_then(|f| self.source.fill_button_at(f.1))
        };
        let Some(at) = at else {
            self.fill_menu.set(MenuState::default());
            return;
        };
        // Content px to window px, as the grid places its body.
        use pergola::widgets::grid_view::TILE_ROWS;
        let rect = self.work_rect(w, h);
        let active = self.authoring.active(rect);
        let Some((_, r, scroll)) = self.authoring.panes(self, rect).nth(active) else { return };
        let st = scroll.get();
        let (tiles_r, _) = GridView::tiles(&*self.source, st.physics_x.y, st.physics.y, r.w() as f64, r.h() as f64);
        let (hw, hh) = GridView::headings_size(&*self.source, (tiles_r.1 + 1) * TILE_ROWS);
        let x = r.x() + hw + (at[0] - st.physics_x.y) as f32;
        let y = r.y() + hh + (at[1] + at[3] - st.physics.y) as f32;
        let cmds = self.cmds.clone();
        let picks = [DataCmd::FillCopy, DataCmd::FillSeries, DataCmd::FillFormats, DataCmd::FillNoFormats];
        use pergola::widgets::{Menu, MenuItem};
        let items = vec![MenuItem::new("Copy Cells"), MenuItem::new("Fill Series"), MenuItem::new("Fill Formats Only"), MenuItem::new("Fill Without Formatting")];
        let menu = Menu::new(self.fill_menu.clone(), items, move |i| cmds.lock().unwrap().push(Cmd::Data(picks[i.min(3)]))).width(200.0);
        let (mw, mh) = (200.0, menu.height());
        let (x, y) = (x.clamp(0.0, (w - mw).max(0.0)), y.min((h - mh).max(0.0)));
        menu.at(x, y).anchored(Rect::new(x, y - at[3] as f32, at[2] as f32, at[3] as f32), pergola::popup::Side::Below, pergola::popup::Align::Start).render(ctx);
    }

    /// Current top chrome height (Ribbon `72 px` or `32 px` collapsed + Formula Bar `30 px` when shown).
    pub fn top_chrome_h(&self) -> f32 {
        let rh = self.chrome.ribbon.height();
        let fh = if self.chrome.show_formula_bar.get() { FORMULA_H } else { 0.0 };
        rh + fh
    }

    /// Where the grid sits in a window of `w` × `h` (default expanded ribbon,
    /// formula bar shown, inspector closed).
    pub fn grid_rect(w: f32, h: f32) -> Rect {
        let top = TOOLBAR_H + FORMULA_H;
        Rect::new(0.0, top, w, (h - top - STATUS_H - crate::tabs::TABS_H).max(40.0))
    }

    /// Where the active window's grid sits: the whole grid area (adjusted for
    /// ribbon fold, formula-bar visibility, and open right Inspector), or its
    /// half below a caption while a second window is open.
    pub fn work_rect(&self, w: f32, h: f32) -> Rect {
        let top = self.top_chrome_h();
        let right_w = if self.chrome.inspector.is_open() { officina_chrome::INSPECTOR_WIDTH } else { 0.0 };
        let gw = (w - right_w).max(80.0);
        let rect = Rect::new(0.0, top, gw, (h - top - STATUS_H - crate::tabs::TABS_H).max(40.0));
        match self.twin.borrow().as_ref() {
            Some(t) => t.rects(rect).0,
            None => rect,
        }
    }

    /// New Window, Arrange, View Side by Side, Switch and Close Window: what
    /// happened, for the status line.
    pub fn window_cmd(&self, cmd: WindowCmd) -> String {
        let mut twin = self.twin.borrow_mut();
        match (cmd, twin.as_mut()) {
            (WindowCmd::New, None) => {
                let sheet = self.doc.borrow().sheet;
                let state = self.grid.get_cloned();
                *twin = Some(Twin {
                    source: Rc::new(crate::source::WindowSource::new(self.doc.clone(), sheet)),
                    scroll: Mutable::new(self.scroll.get()),
                    state: Mutable::new(not_editing(state)),
                    across: true,
                    first: true,
                    sync: false,
                    synced: std::cell::Cell::new(None),
                    number: 1,
                });
                "A second window on this workbook: click in either to work there.".into()
            }
            (WindowCmd::New, Some(_)) => "Two windows are open; close one to open another.".into(),
            (WindowCmd::Across | WindowCmd::Stacked, Some(t)) => {
                t.across = cmd == WindowCmd::Across;
                if t.across { "Windows side by side.".into() } else { "Windows one above the other.".into() }
            }
            (WindowCmd::Sync, Some(t)) => {
                t.sync = !t.sync;
                t.synced.set(None);
                if t.sync { "Side by side: the windows scroll together.".into() } else { "The windows scroll on their own.".into() }
            }
            (WindowCmd::Switch, Some(_)) if self.grid.get_cloned().edit.is_some() => "Finish the cell first (Enter or Esc), then switch windows.".into(),
            (WindowCmd::Switch, Some(t)) => {
                // The other window becomes the active one, where it is on screen.
                let mut d = self.doc.borrow_mut();
                let other = t.source.sheet.get().min(d.wb.sheet_count().saturating_sub(1) as u16);
                t.source.sheet.set(d.sheet);
                d.sheet = other;
                drop(d);
                let mine = self.grid.get_cloned();
                let theirs = t.state.get_cloned();
                self.grid.set(not_editing(theirs));
                t.state.set(not_editing(mine));
                let (a, b) = (self.scroll.get(), t.scroll.get());
                self.scroll.set(b);
                t.scroll.set(a);
                t.first = !t.first;
                t.number = 3 - t.number;
                t.synced.set(None);
                format!("Window {}.", t.number)
            }
            (WindowCmd::Close, Some(_)) => {
                *twin = None;
                "One window.".into()
            }
            (_, None) => "Open a New Window first.".into(),
        }
    }

    /// The second window: its caption and live grid, and both captions.
    /// A press in it makes it the active window.
    fn emit_twin(&self, ctx: &mut Ctx, w: f32, h: f32) {
        let twin = self.twin.borrow();
        let Some(t) = twin.as_ref() else { return };
        let (mine, theirs) = t.rects(Self::grid_rect(w, h));
        if t.sync {
            t.follow(&self.scroll);
        }
        let theme = ctx.theme;
        let name = self.doc.borrow().name.clone();
        let caption = |ctx: &mut Ctx, r: Rect, number: u8, sheet: u16, active: bool| {
            let sheet_name = self.doc.borrow().wb.sheet_name(sheet.min(self.doc.borrow().wb.sheet_count().saturating_sub(1) as u16)).to_string();
            let top = Rect::new(r.x(), r.y() - CAPTION_H, r.w(), CAPTION_H);
            ctx.add(Node::Rect { rect: top, fill: if active { theme.selection_bg() } else { theme.bg_surface() }, radius: 0.0 });
            let style = TextStyle { family: font::SANS.into(), size: type_size::SM, weight: if active { Weight::Semibold } else { Weight::Regular }, color: theme.text_primary() };
            ctx.add(Node::Text { rect: Rect::new(top.x() + 8.0, top.y() + 2.0, (top.w() - 16.0).max(0.0), CAPTION_H - 4.0), content: format!("{name}:{number} — {sheet_name}"), style });
        };
        caption(ctx, mine, t.number, self.doc.borrow().sheet, true);
        caption(ctx, theirs, 3 - t.number, t.source.sheet.get(), false);
        let cmds = self.cmds.clone();
        let slot = u64::from(t.first);
        GridView::new(t.source.clone(), t.scroll.clone(), t.state.clone(), theirs)
            .key(0x6772_6964 + slot * WINDOW_KEY)
            .display_editor(false)
            .on_activate(move || cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::Window(WindowCmd::Switch))))
            .render(ctx);
    }

    fn emit_grid(&self, ctx: &mut Ctx, rect: Rect, scroll: Mutable<ScrollState>, pane: usize, editor: bool) {
        let slot = self.twin.borrow().as_ref().map_or(0, |t| u64::from(!t.first));
        let doc = self.doc.clone();
        let rev = self.rev.clone();
        let src = self.source.clone();
        let (cmds, press) = (self.cmds.clone(), self.link_press.clone());
        let grid = self.grid.clone();
        let active = self.authoring.activation();
        let viewport_doc = self.doc.clone();
        GridView::new(self.source.clone(), scroll, self.grid.clone(), rect)
            .key(0x6772_6964 + slot * WINDOW_KEY + pane as u64 * 16)
            .display_editor(editor)
            .on_visible(move |r| {
                let mut doc = viewport_doc.borrow_mut();
                let sheet = doc.sheet;
                doc.calculation_view.push(officina_grid::Rect { sheet, r0: r.r0, r1: r.r1, c0: r.c0, c1: r.c1 });
            })
            .on_activate(move || active.set(pane))
            .on_action(move |a| match a {
                GridAction::Outline { rows, start, end } => {
                    use officina_grid::shift::Axis;
                    let axis = if rows { Axis::Rows } else { Axis::Cols };
                    cmds.lock().unwrap().push(Cmd::Author(AuthorCmd::Outline(axis, OutlineCmd::Toggle(start, end))));
                }
                // Ctrl+click: the cell is selected; follow its link with this click.
                GridAction::Follow { .. } => {
                    press.set(pergola::clipboard::current_activation());
                    cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::OpenLink));
                }
                // The cursor cell's list button, or Alt+Down: its list.
                GridAction::PressFloat(crate::source::KEY_FILL) => cmds.lock().unwrap().push(Cmd::FillOptions),
                GridAction::PressFloat(crate::source::KEY_LIST) | GridAction::Choose { .. } => cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::ChooseFromList)),
                // A slicer's or timeline's button: filter the pivot by it.
                GridAction::PressFloat(k) if crate::source::slicer_key(k).is_some() => cmds.lock().unwrap().push(Cmd::SlicerPress(k)),
                // A filter column's button: its value list.
                GridAction::PressFloat(k) if k & crate::source::KEY_FILTER != 0 => cmds.lock().unwrap().push(Cmd::FilterOpen(((k >> 32) & 0xF_FFFF) as u32, k as u32)),
                // A double-click on a column's edge: as wide as its widest entry.
                // With whole columns selected, every one of them.
                // On the double line of hidden columns: show them.
                // A row's edge: show hidden rows there, or fit the row (all
                // the selected whole rows) to its tallest cell.
                GridAction::FitRow(row) if crate::data::unhide_rows_at(&mut doc.borrow_mut(), row) => {
                    rev.set(rev.get().wrapping_add(1));
                }
                GridAction::FitRow(row) => {
                    let (lo, hi) = sized_span(&grid.get_cloned().selection(), true, row, &*src);
                    let heights: Vec<(u32, f64)> = (lo..=hi).filter(|&r| !doc.borrow().wb.sheet(doc.borrow().sheet).row_hidden(r)).map(|r| (r, src.fit_height(r))).collect();
                    let mut d = doc.borrow_mut();
                    for (r, h) in heights {
                        d.size_preview(true, r, r, h);
                    }
                    d.size_done();
                    drop(d);
                    rev.set(rev.get().wrapping_add(1));
                }
                GridAction::FitCol(col) if crate::data::unhide_cols_at(&mut doc.borrow_mut(), col) => {
                    rev.set(rev.get().wrapping_add(1));
                }
                GridAction::FitCol(col) => {
                    let (lo, hi) = sized_span(&grid.get_cloned().selection(), false, col, &*src);
                    let widths: Vec<(u32, f64)> = (lo..=hi).filter_map(|c| src.fit_width(c).map(|w| (c, w))).collect();
                    let mut d = doc.borrow_mut();
                    if widths.is_empty() {
                        d.status = if lo == hi { "That column is empty.".into() } else { "Those columns are empty.".into() };
                    }
                    for (c, w) in widths {
                        d.size_preview(false, c, c, w);
                    }
                    d.size_done();
                    drop(d);
                    rev.set(rev.get().wrapping_add(1));
                }
                // An edge dragged: with whole columns (rows) selected and the
                // edge one of theirs, all of them take the size.
                GridAction::ResizeCol { col, width } => {
                    let (lo, hi) = sized_span(&grid.get_cloned().selection(), false, col, &*src);
                    let width = width / src.zoom_factor();
                    doc.borrow_mut().size_preview(false, lo, hi, width);
                    rev.set(rev.get().wrapping_add(1));
                }
                GridAction::ResizeRow { row, height } => {
                    let (lo, hi) = sized_span(&grid.get_cloned().selection(), true, row, &*src);
                    let height = height / src.zoom_factor();
                    doc.borrow_mut().size_preview(true, lo, hi, height);
                    rev.set(rev.get().wrapping_add(1));
                }
                // A double-click on the fill handle: down along the data beside it.
                // Ctrl+E: the cursor's column by its examples.
                GridAction::FlashFill { .. } => cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::FlashFill)),
                // Alt+=: totals; Ctrl+G or F5: the Go To bar.
                GridAction::AutoSum(_) => cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::AutoSum)),
                GridAction::GoTo => cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::GoTo)),
                GridAction::Spelling => cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::Spelling)),
                GridAction::Repeat => cmds.lock().unwrap().push(Cmd::Repeat),
                // Ctrl+PageUp / Ctrl+PageDown: the sheet before or after; Shift+F11: a new one.
                GridAction::Sheet(0) => cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::Add)),
                GridAction::Sheet(dir) => {
                    let next = { let d = doc.borrow(); crate::tabs::step_sheet(&d.wb, d.sheet, dir) };
                    if let Some(s) = next {
                        cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::Go(s)));
                    }
                }
                // Ctrl+Alt+V: the Paste Special bar.
                GridAction::PasteSpecial => cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::PasteSpecial)),
                // Ctrl+wheel or a pinch: the zoom times `f`.
                GridAction::Zoom(f) => {
                    let p = (src.zoom_factor() * f64::from(f) * 100.0).round().clamp(f64::from(MIN_ZOOM), f64::from(MAX_ZOOM)) as u16;
                    cmds.lock().unwrap().push(Cmd::Zoom(p));
                }
                GridAction::Selected(_) => cmds.lock().unwrap().push(Cmd::Selected),
                // Shift+F2: the cursor cell's comment.
                GridAction::Comment => cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::Commenting)),
                // Ctrl+`: formulas shown in their cells, or values again.
                GridAction::Format('`') => cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::ShowFormulas)),
                // Ctrl+9 / Ctrl+0 hide, Ctrl+Shift+( / ) unhide, Ctrl+- / Ctrl++ delete and insert;
                // Ctrl+T (Ctrl+L) table, Ctrl+Shift+L filter, Ctrl+K link.
                GridAction::Format(k @ ('9' | '0' | '(' | ')' | '-' | '+' | 't' | 'l' | 'L' | 'k' | '[' | ']')) => {
                    use pergola::widgets::GridSource;
                    let sel = grid.get_cloned().selection();
                    if let Some(c) = crate::data::key_cmd(k, sel, src.rows(), src.cols()) {
                        cmds.lock().unwrap().push(Cmd::Data(c));
                    }
                }
                GridAction::Format(k) => {
                    if let Some(f) = crate::format::for_key(k) {
                        cmds.lock().unwrap().push(Cmd::Format(f));
                    }
                }
                GridAction::FillToData(sel) => {
                    let mut d = doc.borrow_mut();
                    let from = officina_grid::addr::Rect { sheet: d.sheet, r0: sel.r0, c0: sel.c0, r1: sel.r1, c1: sel.c1 };
                    match officina_grid::autofill::to_data_end(&d.wb, from) {
                        Some(to) => {
                            if d.fill(from, to, false) {
                                let mut g = grid.get_cloned();
                                g.anchor = (to.r0, to.c0);
                                g.cursor = (to.r1, to.c1);
                                grid.set(g);
                            }
                        }
                        None => d.status = "There's no data beside the selection to fill down along.".into(),
                    }
                    drop(d);
                    rev.set(rev.get().wrapping_add(1));
                }
                a => Self::act(&doc, &src, &rev, a),
            })
            .emit(ctx);
    }

    fn act(doc: &Rc<RefCell<Doc>>, src: &SheetSource, rev: &Mutable<u64>, a: GridAction) {
        // A chart dragged: its anchor from where it was let go.
        let anchor = match &a {
            GridAction::PlaceFloat { at, .. } => Some(src.anchor_of(*at)),
            _ => None,
        };
        let mut d = doc.borrow_mut();
        // A row typed into that may need to grow (several lines).
        let mut grow = None;
        match a {
            GridAction::PlaceFloat { key, .. } if key & (crate::source::KEY_SHAPE | crate::source::KEY_CAMERA) != 0 => {
                let mut look = d.wb.workbook_look().clone();
                let i = (key & 0xFFFF_FFFF) as usize;
                let shape = key & crate::source::KEY_SHAPE != 0;
                let slot = if shape { look.shapes.get_mut(i).map(|s| &mut s.anchor) } else { look.cameras.get_mut(i).map(|c| &mut c.anchor) };
                if let (Some(a), Some(an)) = (slot, anchor) {
                    let moved = a.from.0 != an.from.0 || a.from.1 != an.from.1;
                    *a = an;
                    let label = match (shape, moved) { (true, true) => "Move Shape", (true, false) => "Size Shape", (false, true) => "Move Picture", (false, false) => "Size Picture" };
                    d.run(label, vec![officina_grid::ops::GridOp::Look(Box::new(look))]);
                }
            }
            GridAction::PlaceFloat { key, .. } if key & crate::source::KEY_DIAGRAM != 0 => {
                let mut all = d.wb.diagrams().to_vec();
                let i = (key & 0xFFFF_FFFF) as usize;
                if let (Some(dg), Some(an)) = (all.get_mut(i), anchor) {
                    let moved = dg.anchor.from.0 != an.from.0 || dg.anchor.from.1 != an.from.1;
                    dg.anchor = an;
                    d.run(if moved { "Move Diagram" } else { "Size Diagram" }, vec![officina_grid::ops::GridOp::Diagrams(all)]);
                }
            }
            GridAction::PlaceFloat { key, .. } if key & crate::source::KEY_PICTURE != 0 => {
                let mut all = d.wb.pictures().to_vec();
                let i = (key & 0xFFFF_FFFF) as usize;
                if let (Some(pic), Some(an)) = (all.get_mut(i), anchor) {
                    let moved = pic.anchor.from.0 != an.from.0 || pic.anchor.from.1 != an.from.1;
                    pic.anchor = an;
                    d.run(if moved { "Move Picture" } else { "Size Picture" }, vec![officina_grid::ops::GridOp::Pictures(all)]);
                }
            }
            GridAction::PlaceFloat { key, .. } => {
                let mut all = d.wb.charts().to_vec();
                if let (Some(c), Some(an)) = (all.get_mut(key as usize), anchor) {
                    let moved = c.anchor.from.0 != an.from.0 || c.anchor.from.1 != an.from.1;
                    c.anchor = an;
                    d.run(if moved { "Move Chart" } else { "Size Chart" }, vec![officina_grid::ops::GridOp::Charts(all)]);
                }
            }
            GridAction::Outline { .. } | GridAction::Follow { .. } | GridAction::PressFloat(_) | GridAction::Choose { .. } | GridAction::FillToData(_) | GridAction::FlashFill { .. } | GridAction::AutoSum(_) | GridAction::GoTo | GridAction::Spelling | GridAction::Repeat | GridAction::Sheet(_) | GridAction::Comment | GridAction::Selected(_) | GridAction::PasteSpecial | GridAction::Zoom(_) | GridAction::Format(_) | GridAction::FitCol(_) | GridAction::FitRow(_) | GridAction::ResizeCol { .. } | GridAction::ResizeRow { .. } => {}
            GridAction::DeleteFloat(key) if key & (crate::source::KEY_SHAPE | crate::source::KEY_CAMERA) != 0 => {
                let mut look = d.wb.workbook_look().clone();
                let i = (key & 0xFFFF_FFFF) as usize;
                let shape = key & crate::source::KEY_SHAPE != 0;
                let gone = if shape { (i < look.shapes.len()).then(|| look.shapes.remove(i).name) } else { (i < look.cameras.len()).then(|| look.cameras.remove(i).name) };
                if let Some(name) = gone {
                    d.run(if shape { "Delete Shape" } else { "Delete Picture" }, vec![officina_grid::ops::GridOp::Look(Box::new(look))]);
                    d.status = format!("{name} deleted.");
                }
            }
            GridAction::DeleteFloat(key) if key & crate::source::KEY_DIAGRAM != 0 => {
                let mut all = d.wb.diagrams().to_vec();
                let i = (key & 0xFFFF_FFFF) as usize;
                if i < all.len() {
                    all.remove(i);
                    d.run("Delete Diagram", vec![officina_grid::ops::GridOp::Diagrams(all)]);
                    d.status = "Diagram deleted.".into();
                }
            }
            GridAction::DeleteFloat(key) if key & crate::source::KEY_PICTURE != 0 => {
                let mut all = d.wb.pictures().to_vec();
                let i = (key & 0xFFFF_FFFF) as usize;
                if i < all.len() {
                    all.remove(i);
                    d.run("Delete Picture", vec![officina_grid::ops::GridOp::Pictures(all)]);
                    d.status = "Picture deleted.".into();
                }
            }
            GridAction::DeleteFloat(key) => {
                let mut all = d.wb.charts().to_vec();
                if (key as usize) < all.len() {
                    all.remove(key as usize);
                    d.run("Delete Chart", vec![officina_grid::ops::GridOp::Charts(all)]);
                    d.status = "Chart deleted.".into();
                }
            }
            GridAction::Commit { row, col, text } => {
                let cell = officina_grid::addr::Rect { sheet: d.sheet, r0: row, c0: col, r1: row, c1: col };
                if crate::autocorrect::type_corrected(&mut d, cell, &text) {
                    grow = Some(row);
                }
            }
            GridAction::ToggleChecks(r) => {
                d.status = match crate::checkbox::toggle(&mut d, r) {
                    Ok(m) | Err(m) => m,
                };
            }
            GridAction::CommitAll { sel, text } => {
                let area = officina_grid::addr::Rect { sheet: d.sheet, r0: sel.r0, c0: sel.c0, r1: sel.r1, c1: sel.c1 };
                if crate::autocorrect::type_corrected(&mut d, area, &text) && sel.r0 == sel.r1 {
                    grow = Some(sel.r0);
                }
            }
            GridAction::Clear(r) => {
                d.clear(r.r0, r.c0, r.r1, r.c1);
                // A row grown for lines now gone shrinks back.
                let s = d.sheet;
                if let Some(&(_, row)) = d.grown_rows.iter().find(|&&(t, row)| t == s && (r.r0..=r.r1).contains(&row)) {
                    grow = Some(row);
                }
            }
            GridAction::Fill { from, to, copy, flip } => {
                use officina_grid::autofill::Mode;
                let rect = |r: CellRange| officina_grid::addr::Rect { sheet: d.sheet, r0: r.r0, c0: r.c0, r1: r.r1, c1: r.c1 };
                let (from, to) = (rect(from), rect(to));
                d.fill_as(from, to, if copy { Mode::Copy } else if flip { Mode::Flip } else { Mode::Series });
            }
            GridAction::ResizeEnd => d.size_done(),
            GridAction::Undo => {
                d.undo();
            }
            GridAction::Redo => {
                d.redo();
            }
            GridAction::Copy(r) | GridAction::Cut(r) if cells(r) > MAX_COPY_CELLS => {
                d.status = format!("That is {} cells; copying takes at most {MAX_COPY_CELLS}.", cells(r));
            }
            GridAction::Copy(r) | GridAction::Cut(r) => {
                let cut = matches!(a, GridAction::Cut(_));
                let rect = officina_grid::addr::Rect { sheet: d.sheet, r0: r.r0, c0: r.c0, r1: r.r1, c1: r.c1 };
                crate::clipboard::copy(&mut d, rect, cut);
            }
            GridAction::Paste { row, col, sel, plain } => {
                let area = officina_grid::addr::Rect { sheet: d.sheet, r0: row, c0: col, r1: sel.r1.max(row), c1: sel.c1.max(col) };
                crate::clipboard::paste(&mut d, area, plain);
            }
        }
        drop(d);
        // Rows nobody sized grow to fit wrapped or broken lines typed into
        // them, as part of the typing (Excel fits such rows).
        if let Some(row) = grow {
            let h = src.fit_height(row);
            doc.borrow_mut().grow_row(row, h);
        }
        rev.set(rev.get().wrapping_add(1));
    }
}

/// The most rows Larger or Smaller Text refits.
pub const MAX_FIT_ROWS: u32 = 1_000;
/// The most columns one AutoFit Column Width fits.
pub const MAX_FIT_COLS: u32 = 1_000;

/// The most rows or columns one drag sizes together.
pub const MAX_SIZED: u32 = 16_384;
/// The tallest row and widest column the size bar sets, in px (Excel's
/// 409 pt and 255 characters, roughly).
pub const MAX_ROW_PX: f64 = 545.0;
pub const MAX_COL_PX: f64 = 1790.0;

/// A size typed in the size bar, in px: plain or `px`, `pt` (points, as
/// Excel gives row heights: 0.75 pt a px), or for columns `ch` (Excel's
/// characters of the default font: 7 px each and 5 px of padding).
pub fn typed_px(text: &str, rows: bool) -> Option<f64> {
    let t = text.trim().to_ascii_lowercase();
    let (num, unit) = match t.find(|c: char| c.is_ascii_alphabetic()) {
        Some(i) => (t[..i].trim(), t[i..].trim()),
        None => (t.as_str(), ""),
    };
    let n: f64 = num.parse().ok().filter(|n: &f64| n.is_finite() && *n >= 0.0)?;
    match unit {
        "" | "px" => Some(n),
        "pt" => Some(n / 0.75),
        "ch" if !rows => Some(if n == 0.0 { 0.0 } else { n * 7.0 + 5.0 }),
        _ => None,
    }
}

/// `px` as Excel would give it: a row's height in points, a column's
/// width in characters.
pub fn excel_size(px: f64, rows: bool) -> String {
    let v = if rows { px * 0.75 } else { ((px - 5.0) / 7.0).max(0.0) };
    let s = format!("{:.2}", v);
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if rows { format!("{s} pt") } else { format!("{s} ch") }
}

/// The columns (`rows` false) or rows an edge of `i` sizes: the selected
/// whole columns (rows) when `i` is one of them, else `i` alone.
pub fn sized_span(sel: &CellRange, rows: bool, i: u32, src: &dyn pergola::widgets::GridSource) -> (u32, u32) {
    let (whole, lo, hi) = if rows { (sel.c0 == 0 && sel.c1 + 1 >= src.cols(), sel.r0, sel.r1) } else { (sel.r0 == 0 && sel.r1 + 1 >= src.rows(), sel.c0, sel.c1) };
    if whole && (lo..=hi).contains(&i) && hi - lo < MAX_SIZED {
        (lo, hi)
    } else {
        (i, i)
    }
}

pub use officina_grid::clip::MAX_SYSTEM_COPY_CELLS as MAX_COPY_CELLS;

fn cells(r: CellRange) -> u64 {
    (r.r1 - r.r0) as u64 * (r.c1 - r.c0 + 1) as u64 + (r.c1 - r.c0 + 1) as u64
}

/// "B12", or "B2:D9" for a range.
pub fn range_name(r: CellRange) -> String {
    let one = |row: u32, col: u32| format!("{}{}", col_name(col), row as u64 + 1);
    if r.r0 == r.r1 && r.c0 == r.c1 {
        one(r.r0, r.c0)
    } else {
        format!("{}:{}", one(r.r0, r.c0), one(r.r1, r.c1))
    }
}

impl View for Sheets {
    fn render(&self, ctx: &mut Ctx) {
        let _ = self.rev.get();
        let t = ctx.theme;
        let (w, h) = self.size.get();
        let st = |size, weight, color| TextStyle { family: font::SANS.into(), size, weight, color };
        let root = ctx.push(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: t.bg_canvas(), radius: 0.0 });
        {
            let this = self.clone();
            ctx.on_key(root, move |ev| {
                let _ = this.handle_chrome_key(ev);
            });
        }

        if self.launcher {
            let mut x = 12.0;
            let cmds = self.cmds.clone();
            Button::secondary("Open…").at(x, 8.0).width(76.0).on_click(move || crate::chrome::push_cmd(&cmds, Cmd::Open)).render(ctx);
            x += 84.0;
            let cmds = self.cmds.clone();
            Button::secondary("New").at(x, 8.0).width(64.0).on_click(move || {
                crate::chrome::push_cmd(&cmds, Cmd::NewWorkbook(pergola::clipboard::current_activation()));
            }).render(ctx);
            x += 72.0;
            let cmds = self.cmds.clone();
            Button::secondary("Recover…").at(x, 8.0).width(96.0).on_click(move || {
                crate::chrome::push_cmd(&cmds, Cmd::RecoverWorkbook(None, pergola::clipboard::current_activation()));
            }).render(ctx);
            let cmds = self.cmds.clone();
            Button::secondary("Recent Workbooks…").at(x + 104.0, 8.0).on_click(move || {
                crate::chrome::push_cmd(&cmds, Cmd::RecentWorkbooks);
            }).render(ctx);
            ctx.add(Node::Text { rect: Rect::new(12.0, 54.0, w - 24.0, 22.0),
                content: self.doc.borrow().status.clone(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
            let books = self.pending_books.get_cloned();
            let mut row_y = 80.0;
            for (index, book) in books.iter().enumerate() {
                let id = book.id;
                let cmds = self.cmds.clone();
                let label = if books.iter().filter(|b| b.name == book.name).count() > 1 {
                    format!("{} ({})", book.name, index + 1)
                } else { book.name.clone() };
                let button = Button::secondary(label).at(12.0, row_y).on_click(move || {
                    crate::chrome::push_cmd(&cmds, Cmd::RecoverWorkbook(Some(id), pergola::clipboard::current_activation()));
                });
                let natural = button.natural_width().ceil();
                let width = natural.max(440.0).min((w - 24.0).max(1.0));
                let height = if natural > width {
                    button.render_wrapped(ctx, width)
                } else {
                    let height = button.rect.h();
                    button.width(width).render(ctx);
                    height
                };
                row_y += height + 8.0;
            }
            self.picker_slot(ctx, w, h);
            ctx.pop();
            return;
        }

        let (status, macros, import_notes) = {
            let d = self.doc.borrow();
            (d.status.clone(), d.wb.macros().is_some(), !d.notes.is_empty())
        };

        // 1. Unified 72 px (32 px collapsed) Compact 2-Tier OfficinaRibbon.
        crate::chrome::render_ribbon(self, ctx, w, h);

        // 2. Upgraded 30 px Interactive Formula Bar (when shown).
        let ribbon_h = self.chrome.ribbon.height();
        if self.chrome.show_formula_bar.get() {
            crate::chrome::render_formula_bar(self, ctx, w, ribbon_h);
        }

        // 3. The grid, with the cursor cell's comment beside it while not editing.
        let g = self.grid.get_cloned();
        self.source.note_at.set((g.edit.is_none() && self.commenting.get().is_none() && self.linking.get().is_none()).then_some(g.cursor));
        self.doc.borrow_mut().calculation_view.clear();
        let rect = self.work_rect(w, h);
        let active = self.authoring.active(rect);
        for (pane, bounds, scroll) in self.authoring.panes(self, rect) {
            self.emit_grid(ctx, bounds, scroll, pane, pane == active);
        }
        self.emit_twin(ctx, w, h);

        // 4. Collapsible Right Inspector (248 px, hidden by default).
        crate::chrome::render_inspector(self, ctx, w, h);

        // While a formula is typed: the arguments of the function at the caret.
        let active_formula_edit = if self.chrome.formula_editing.get() {
            Some(self.chrome.formula_text.get_cloned())
        } else {
            g.edit.clone()
        };
        if let Some(parts) = active_formula_edit.as_ref().and_then(|e| crate::fnhelp::tip(e.text(), e.caret())) {
            let style = |on: bool| TextStyle { family: font::SANS.into(), size: type_size::SM, weight: if on { Weight::Semibold } else { Weight::Regular }, color: t.text_primary() };
            let widths: Vec<f32> = parts.iter().map(|(s, on)| pergola::text::measure(s, &style(*on)).w).collect();
            let total: f32 = widths.iter().sum();
            let (x0, y0) = (124.0, self.top_chrome_h() + 2.0);
            let bw = (total + 16.0).min((w - x0 - 8.0).max(0.0));
            let tip = ctx.add(Node::Rect { rect: Rect::new(x0, y0, bw, 24.0), fill: t.bg_surface(), radius: 4.0 });
            ctx.on_click(tip, || {});
            ctx.add(Node::Rect { rect: Rect::new(x0, y0 + 23.0, bw, 1.0), fill: t.border_default(), radius: 0.0 });
            let mut x = x0 + 8.0;
            for ((s, on), pw) in parts.into_iter().zip(widths) {
                if x + pw > x0 + bw {
                    break;
                }
                ctx.add(Node::Text { rect: Rect::new(x, y0 + 4.0, pw + 1.0, 16.0), content: s, style: style(on) });
                x += pw;
            }
        }

        // 5. Dedicated 28 px Sheet Tabs strip (NEVER hijacked!) + optional transient inline bar above it.
        let tabs_y = h - STATUS_H - crate::tabs::TABS_H;
        self.render_sheet_tabs(ctx, w, tabs_y);
        self.render_inline_bar(ctx, w, tabs_y - INLINE_BAR_H);

        // 6. Compact 26 px Unified ZoomStatusBar.
        crate::chrome::render_status_bar(self, ctx, w, h, status, macros, import_notes);

        // The fill options button's menu, under the button.
        if self.stats_menu.get().open {
            use pergola::widgets::{Menu, MenuItem};
            let shown = self.stats_shown.get();
            let items: Vec<MenuItem> = crate::data::STAT_NAMES.iter().enumerate().map(|(i, n)| MenuItem::new(*n).checked(shown & (1 << i) != 0)).collect();
            let cmds = self.cmds.clone();
            let menu = Menu::new(self.stats_menu.clone(), items, move |i| cmds.lock().unwrap().push(Cmd::StatsToggle(i.min(5) as u8))).width(180.0);
            let (sx, sy, sw) = self.stats_at.get();
            let mh = menu.height();
            let x = sx.clamp(0.0, (w - 180.0).max(0.0));
            let y = (sy - mh).max(0.0);
            menu.at(x, y).anchored(Rect::new(sx, sy, sw, STATUS_H), pergola::popup::Side::Above, pergola::popup::Align::Start).render(ctx);
        }
        if self.fill_menu.get().open {
            self.render_fill_menu(ctx, w, h);
        }

        // The password bar, over the formula bar and the grid's top.
        let pb = self.password.get_cloned();
        if pb.open {
            let y = TOOLBAR_H;
            let push = |c: Cmd| {
                let cmds = self.cmds.clone();
                move || cmds.lock().unwrap().push(c)
            };
            let prompt_style = st(type_size::MD, Weight::Semibold, t.text_primary());
            let prompt_width = Node::measure_text(&pb.prompt, &prompt_style).w.ceil();
            let field_right = w - 164.0; // leave room for Open/Set and Cancel
            let stacked = prompt_width + 20.0 + 120.0 > field_right || pb.prompt.contains('\n');
            let line_height = if stacked { pergola::text::line_height(&prompt_style) } else { 20.0 };
            let (lines, label_width, field_x, extra_height) = if stacked {
                let width = (w - 24.0).max(1.0);
                let lines = pergola::text::lines(&pb.prompt, &prompt_style, width);
                let height = lines.len() as f32 * line_height;
                (lines, width, 12.0, height)
            } else {
                (vec![pb.prompt], prompt_width, prompt_width + 20.0, 0.0)
            };
            let bh = 48.0 + extra_height;
            let field_y = y + 8.0 + extra_height;
            let label_y = if stacked { y + 6.0 } else { y + 14.0 };
            ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, bh), fill: t.bg_surface(), radius: 0.0 });
            for (i, content) in lines.into_iter().enumerate() {
                ctx.add(Node::Text { rect: Rect::new(12.0, label_y + i as f32 * line_height, label_width, line_height), content, style: prompt_style.clone() });
            }
            let cmds = self.cmds.clone();
            TextField::new(self.password_text.clone()).key(0x5348_5057).placeholder("Password").autofocus(true).at(field_x, field_y).width((field_right - field_x).max(0.0)).on_submit(move |_| cmds.lock().unwrap().push(Cmd::PasswordDone)).render(ctx);
            Button::primary(if pb.setting { "Set" } else { "Open" }).at(w - 148.0, field_y).width(64.0).on_click(push(Cmd::PasswordDone)).render(ctx);
            Button::secondary("Cancel").at(w - 76.0, field_y).width(64.0).on_click(push(Cmd::PasswordClose)).render(ctx);
            ctx.add(Node::Rect { rect: Rect::new(0.0, y + bh - 1.0, w, 1.0), fill: t.border_default(), radius: 0.0 });
        }

        // The chart bar: the picked chart's kind, title, legend and stacking.
        if let (Some(i), false) = (self.picked_chart(), pb.open) {
            let ch = self.doc.borrow().wb.charts()[i].clone();
            if self.chart_loaded.get() != Some(i as u64) {
                self.chart_loaded.set(Some(i as u64));
                let title = ch.title.as_ref().map(|t| officina_grid::charts::Chart::text(&self.doc.borrow().wb, t)).unwrap_or_default();
                self.chart_title.set(TextEdit::new(&title));
            }
            let (y, bh) = (TOOLBAR_H, CHART_BAR_H);
            ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, bh), fill: t.bg_surface(), radius: 0.0 });
            let push = |c: Cmd| {
                let cmds = self.cmds.clone();
                move || cmds.lock().unwrap().push(c)
            };
            ctx.add(Node::Text { rect: Rect::new(12.0, y + 14.0, 60.0, 20.0), content: "Chart".into(), style: st(type_size::MD, Weight::Semibold, t.text_primary()) });
            let mut x = 72.0;
            let kinds: Vec<pergola::widgets::MenuItem> = ChartKind::ALL.iter().map(|k| pergola::widgets::MenuItem::new(kind_name(*k)).radio(*k == ch.kind)).collect();
            let cmds = self.cmds.clone();
            MenuButton::new(kind_name(ch.kind).to_string(), self.chart_kind_menu.clone(), kinds, move |i| cmds.lock().unwrap().push(Cmd::ChartKind(i))).at(x, y + 8.0).width(110.0).render(ctx);
            x += 118.0;
            let fw = (w - x - if w >= 810.0 { 556.0 } else { 428.0 }).max(70.0);
            let cmds = self.cmds.clone();
            TextField::new(self.chart_title.clone()).placeholder("Title").at(x, y + 8.0).width(fw).on_submit(move |_| cmds.lock().unwrap().push(Cmd::ChartTitle)).render(ctx);
            x += fw + 8.0;
            let mut legends = vec![pergola::widgets::MenuItem::new("No Legend").radio(ch.legend.is_none())];
            legends.extend(LEGENDS.iter().map(|(n, p)| pergola::widgets::MenuItem::new(format!("Legend {n}")).radio(ch.legend == Some(*p))));
            let now = ch.legend.and_then(|p| LEGENDS.iter().find(|l| l.1 == p)).map_or("No Legend".to_string(), |l| format!("Legend {}", l.0));
            let cmds = self.cmds.clone();
            MenuButton::new(now, self.chart_legend_menu.clone(), legends, move |i| cmds.lock().unwrap().push(Cmd::ChartLegend(i))).at(x, y + 8.0).width(140.0).render(ctx);
            x += 148.0;
            if matches!(ch.kind, ChartKind::Column | ChartKind::Bar | ChartKind::Line | ChartKind::Area) {
                let groups = [("Side by Side", Grouping::Standard), ("Stacked", Grouping::Stacked), ("Stacked 100 %", Grouping::Percent)];
                let items: Vec<pergola::widgets::MenuItem> = groups.iter().map(|(n, g)| pergola::widgets::MenuItem::new(*n).radio(*g == ch.grouping)).collect();
                let now = groups.iter().find(|g| g.1 == ch.grouping).map_or("Side by Side", |g| g.0);
                let cmds = self.cmds.clone();
                MenuButton::new(now.to_string(), self.chart_group_menu.clone(), items, move |i| cmds.lock().unwrap().push(Cmd::ChartGroup(i))).at(x, y + 8.0).width(130.0).render(ctx);
            }
            if w >= 810.0 {
                Button::secondary("Edit Chart…").at(w - 258.0, y + 8.0).width(102.0).on_click(push(Cmd::Author(AuthorCmd::ChartOpen))).render(ctx);
            }
            Button::secondary("Delete").at(w - 148.0, y + 8.0).width(64.0).on_click(push(Cmd::ChartDelete)).render(ctx);
            Button::primary("Done").at(w - 76.0, y + 8.0).width(64.0).on_click(push(Cmd::ChartDone)).render(ctx);
            ctx.add(Node::Rect { rect: Rect::new(0.0, y + bh - 1.0, w, 1.0), fill: t.border_default(), radius: 0.0 });
        } else {
            self.chart_loaded.set(None);
        }

        // The value list of a filter column, at the right over the grid.
        let fp = self.filter.get_cloned();
        if fp.open && !pb.open {
            let (x0, y0) = ((w - FILTER_W).max(0.0), TOOLBAR_H + FORMULA_H);
            let ph = (h - y0 - STATUS_H).max(160.0);
            let back = ctx.add(Node::Rect { rect: Rect::new(x0, y0, FILTER_W, ph), fill: t.bg_surface(), radius: 0.0 });
            // Presses on the panel stay off the grid under it.
            ctx.on_click(back, || {});
            ctx.add(Node::Rect { rect: Rect::new(x0, y0, 1.0, ph), fill: t.border_default(), radius: 0.0 });
            ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 10.0, FILTER_W - 24.0, 20.0), content: fp.title.clone(), style: st(type_size::MD, Weight::Semibold, t.text_primary()) });
            let push = |c: Cmd| {
                let cmds = self.cmds.clone();
                move || cmds.lock().unwrap().push(c)
            };
            {
                let items: Vec<pergola::widgets::MenuItem> = crate::data::FILTER_CONDS.iter().enumerate()
                    .map(|(i, n)| pergola::widgets::MenuItem::new(if i == 0 { "Pick values" } else { *n }).radio(i == fp.cond)).collect();
                let cmds = self.cmds.clone();
                let now = if fp.cond == 0 { "Pick values" } else { crate::data::FILTER_CONDS[fp.cond] };
                MenuButton::new(now.to_string(), self.filter_cond_menu.clone(), items, move |i| cmds.lock().unwrap().push(Cmd::FilterCond(i))).at(x0 + 12.0, y0 + 38.0).width(FILTER_W - 24.0).render(ctx);
            }
            if matches!(fp.cond, crate::data::FILL_COND | crate::data::FONT_COND) {
                let fill = fp.cond == crate::data::FILL_COND;
                let a = self.filter_a.get_cloned().text().to_string();
                let now = fp.colors.iter().position(|&c| crate::data::color_text(c) == a);
                let items: Vec<pergola::widgets::MenuItem> = fp.colors.iter().map(|&c| pergola::widgets::MenuItem::new(crate::data::color_label(c, fill)).radio(now.is_some_and(|i| fp.colors[i] == c))).collect();
                let label = now.map_or_else(|| if fp.colors.is_empty() { "No colours in this column".to_string() } else { "Choose a colour".to_string() }, |i| crate::data::color_label(fp.colors[i], fill));
                let cmds = self.cmds.clone();
                MenuButton::new(label, self.filter_cond2_menu.clone(), items, move |i| cmds.lock().unwrap().push(Cmd::FilterColor(i))).at(x0 + 12.0, y0 + 78.0).width(FILTER_W - 24.0).render(ctx);
                if let Some(c) = now.and_then(|i| fp.colors[i]) {
                    ctx.add(Node::Rect { rect: Rect::new(x0 + FILTER_W - 40.0, y0 + 86.0, 14.0, 14.0), fill: crate::source::rgb(c), radius: 3.0 });
                }
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 120.0, FILTER_W - 24.0, 18.0), content: if fill { "Rows whose cell shows this fill." } else { "Rows whose text shows this colour." }.into(), style: st(type_size::XS, Weight::Regular, t.text_secondary()) });
            } else if fp.cond == crate::data::DATE_COND {
                let a = self.filter_a.get_cloned().text().to_string();
                let now = crate::data::DATE_RULES.iter().position(|(_, n)| *n == a);
                let items: Vec<pergola::widgets::MenuItem> = crate::data::DATE_RULES.iter().enumerate().map(|(i, (l, _))| pergola::widgets::MenuItem::new(*l).radio(now == Some(i))).collect();
                let cmds = self.cmds.clone();
                MenuButton::new(now.map_or("Choose a date", |i| crate::data::DATE_RULES[i].0).to_string(), self.filter_cond2_menu.clone(), items, move |i| cmds.lock().unwrap().push(Cmd::FilterDate(i))).at(x0 + 12.0, y0 + 78.0).width(FILTER_W - 24.0).render(ctx);
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 120.0, FILTER_W - 24.0, 18.0), content: "Dates only; today, weeks and months follow the day it is applied.".into(), style: st(type_size::XS, Weight::Regular, t.text_secondary()) });
            } else if !crate::data::filter_cond_typed(fp.cond) && fp.cond > 0 {
                let note = if fp.cond == 16 { "Rows with numbers above the column's average." } else { "Rows with numbers below the column's average." };
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 84.0, FILTER_W - 24.0, 18.0), content: note.into(), style: st(type_size::XS, Weight::Regular, t.text_secondary()) });
            } else if fp.cond > 0 {
                let between = fp.cond == 7;
                let fw = if between { (FILTER_W - 52.0) / 2.0 } else { FILTER_W - 24.0 };
                let hint = match fp.cond { 8..=11 => "How many (or what percent)", 12..=15 => "Text", _ => "Number or text" };
                let cmds = self.cmds.clone();
                TextField::new(self.filter_a.clone()).key(0x4649_4c41).placeholder(hint).autofocus(true).at(x0 + 12.0, y0 + 78.0).width(fw).on_submit(move |_| cmds.lock().unwrap().push(Cmd::FilterApply)).render(ctx);
                if between {
                    ctx.add(Node::Text { rect: Rect::new(x0 + 16.0 + fw, y0 + 84.0, 24.0, 18.0), content: "and".into(), style: st(type_size::XS, Weight::Regular, t.text_secondary()) });
                    let cmds = self.cmds.clone();
                    TextField::new(self.filter_b.clone()).key(0x4649_4c42).at(x0 + 40.0 + fw, y0 + 78.0).width(fw).on_submit(move |_| cmds.lock().unwrap().push(Cmd::FilterApply)).render(ctx);
                }
                // A second condition, joined by And or Or, as Excel's Custom AutoFilter.
                let mut note_y = y0 + 120.0;
                if crate::data::filter_cond_joins(fp.cond) {
                    for (k, (label, or)) in [("And", false), ("Or", true)].into_iter().enumerate() {
                        let b = if fp.or == or { Button::primary(label) } else { Button::secondary(label) };
                        b.at(x0 + 12.0 + k as f32 * 60.0, y0 + 116.0).width(56.0).on_click(push(Cmd::FilterJoin(or))).render(ctx);
                    }
                    let kinds: Vec<usize> = std::iter::once(0).chain((1..crate::data::FILTER_CONDS.len()).filter(|&k| crate::data::filter_cond_joins(k))).collect();
                    let items: Vec<pergola::widgets::MenuItem> = kinds.iter().map(|&k| pergola::widgets::MenuItem::new(if k == 0 { "No second condition" } else { crate::data::FILTER_CONDS[k] }).radio(k == fp.cond2)).collect();
                    let now = if fp.cond2 == 0 { "No second condition" } else { crate::data::FILTER_CONDS[fp.cond2] };
                    let cmds = self.cmds.clone();
                    MenuButton::new(now.to_string(), self.filter_cond2_menu.clone(), items, move |i| cmds.lock().unwrap().push(Cmd::FilterCond2(kinds.get(i).copied().unwrap_or(0)))).at(x0 + 136.0, y0 + 116.0).width(FILTER_W - 148.0).render(ctx);
                    note_y = y0 + 156.0;
                    if fp.cond2 > 0 {
                        let cmds = self.cmds.clone();
                        TextField::new(self.filter_c.clone()).key(0x4649_4c43).placeholder(if fp.cond2 >= 12 { "Text" } else { "Number or text" }).at(x0 + 12.0, y0 + 156.0).width(FILTER_W - 24.0).on_submit(move |_| cmds.lock().unwrap().push(Cmd::FilterApply)).render(ctx);
                        note_y = y0 + 196.0;
                    }
                }
                let note = match fp.cond { 8..=11 => "Rows with the largest (or smallest) numbers in the column.", 12..=15 => "Text compared ignoring case.", _ => "Numbers compare as numbers, other text as text." };
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, note_y, FILTER_W - 24.0, 18.0), content: note.into(), style: st(type_size::XS, Weight::Regular, t.text_secondary()) });
            }
            let shown = if fp.cond == 0 { fp.shown(self.filter_search.get_cloned().text()) } else { Vec::new() };
            if fp.cond == 0 {
            TextField::new(self.filter_search.clone()).placeholder("Search values").autofocus(true).at(x0 + 12.0, y0 + 78.0).width(FILTER_W - 24.0).render(ctx);
            Button::secondary("Select All").at(x0 + 12.0, y0 + 118.0).width(100.0).on_click(push(Cmd::FilterAll(true))).render(ctx);
            Button::secondary("Clear").at(x0 + 120.0, y0 + 118.0).width(72.0).on_click(push(Cmd::FilterAll(false))).render(ctx);
            let chosen = fp.on.iter().filter(|&&o| o).count();
            ctx.add(Node::Text { rect: Rect::new(x0 + 200.0, y0 + 126.0, FILTER_W - 212.0, 18.0), content: format!("{chosen} of {}", fp.values.len()), style: st(type_size::XS, Weight::Regular, t.text_secondary()) });
            }
            let ly = y0 + 160.0;
            let lh = (ph - 160.0 - 56.0).max(FILTER_ROW_H);
            let (vals, on, cmds) = (Rc::new(fp.values.clone()), Rc::new(fp.on.clone()), self.cmds.clone());
            let rows = Rc::new(shown);
            let n = rows.len();
            pergola::widgets::VirtualList::new(self.filter_scroll.clone(), Rect::new(x0 + 1.0, ly, FILTER_W - 1.0, lh), n, FILTER_ROW_H, move |k, ctx| {
                let t = ctx.theme;
                // One node a row; what is in it placed as given.
                let row = ctx.push(Node::stack(pergola::geom::Axis::Vertical, Rect::new(0.0, 0.0, FILTER_W - 1.0, FILTER_ROW_H), 0.0));
                ctx.set_flex(row, pergola::layout::FlexStyle { free: true, ..pergola::layout::FlexStyle::default() });
                let i = rows[k];
                let (text, count) = &vals[i];
                let label = if text.is_empty() { "(Empty)".to_string() } else { text.chars().take(60).collect() };
                let cmds = cmds.clone();
                let v = Mutable::new(if on[i] { pergola::widgets::Check::On } else { pergola::widgets::Check::Off });
                pergola::widgets::Checkbox::new(v, label).at(12.0, 4.0).on_change(move |_| cmds.lock().unwrap().push(Cmd::FilterToggle(i))).render(ctx);
                let c = count.to_string();
                ctx.add(Node::Text { rect: Rect::new(FILTER_W - 72.0, 6.0, 56.0, 16.0), content: c, style: TextStyle { family: font::SANS.into(), size: type_size::XS, weight: Weight::Regular, color: t.text_tertiary() } });
                ctx.pop();
            })
            .backdrop(t.bg_surface())
            .key(0xF117)
            .emit(ctx);
            if n == 0 && fp.cond == 0 {
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, ly + 8.0, FILTER_W - 24.0, 18.0), content: "No value matches.".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
            }
            let by = y0 + ph - 48.0;
            ctx.add(Node::Rect { rect: Rect::new(x0, by - 8.0, FILTER_W, 1.0), fill: t.border_default(), radius: 0.0 });
            Button::secondary("Cancel").at(x0 + FILTER_W - 164.0, by).width(72.0).on_click(push(Cmd::FilterCancel)).render(ctx);
            Button::primary("Apply").at(x0 + FILTER_W - 84.0, by).width(72.0).on_click(push(Cmd::FilterApply)).render(ctx);
        }

        // The Name Manager, at the right over the grid: each name with Go and Delete.
        if self.names_open.get() && !pb.open {
            use crate::data::NamesCmd;
            let (x0, y0) = ((w - FILTER_W).max(0.0), TOOLBAR_H + FORMULA_H);
            let ph = (h - y0 - STATUS_H).max(160.0);
            let back = ctx.add(Node::Rect { rect: Rect::new(x0, y0, FILTER_W, ph), fill: t.bg_surface(), radius: 0.0 });
            ctx.on_click(back, || {});
            ctx.add(Node::Rect { rect: Rect::new(x0, y0, 1.0, ph), fill: t.border_default(), radius: 0.0 });
            ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 10.0, FILTER_W - 24.0, 20.0), content: "Names".into(), style: st(type_size::MD, Weight::Semibold, t.text_primary()) });
            let rows = { let d = self.doc.borrow(); crate::data::name_rows(&d.wb).into_iter().map(|r| (r.clone(), r.scope.map(|s| d.wb.sheet_name(s)))).collect::<Vec<_>>() };
            let push = |c: Cmd| {
                let cmds = self.cmds.clone();
                move || cmds.lock().unwrap().push(c)
            };
            if rows.is_empty() {
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 40.0, FILTER_W - 24.0, 40.0), content: "No names yet. Select cells, then Data ▸ Define Name….".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
            }
            let room = ((ph - 40.0 - 56.0) / (2.0 * FILTER_ROW_H)).max(0.0) as usize;
            for (i, (r, sheet)) in rows.iter().enumerate().take(room) {
                let y = y0 + 40.0 + i as f32 * 2.0 * FILTER_ROW_H;
                let title = match sheet {
                    Some(sh) => format!("{} ({sh})", crate::data::shown_name(&r.name)),
                    None => crate::data::shown_name(&r.name).to_string(),
                };
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y + 3.0, FILTER_W - 250.0, 18.0), content: title, style: st(type_size::SM, Weight::Semibold, t.text_primary()) });
                let mut refers: String = r.refers.chars().take(60).collect();
                if r.refers.chars().count() > 60 {
                    refers.push('…');
                }
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y + 3.0 + FILTER_ROW_H, FILTER_W - 100.0, 18.0), content: format!("={refers}"), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                Button::secondary("Edit").at(x0 + FILTER_W - 84.0, y + 2.0 + FILTER_ROW_H).width(72.0).on_click(push(Cmd::Names(NamesCmd::Edit(i)))).render(ctx);
                Button::secondary("Rename").at(x0 + FILTER_W - 236.0, y + 2.0).width(72.0).on_click(push(Cmd::Names(NamesCmd::Rename(i)))).render(ctx);
                Button::secondary("Go").at(x0 + FILTER_W - 156.0, y + 2.0).width(64.0).on_click(push(Cmd::Names(NamesCmd::Go(i)))).render(ctx);
                Button::secondary("Delete").at(x0 + FILTER_W - 84.0, y + 2.0).width(72.0).on_click(push(Cmd::Names(NamesCmd::Delete(i)))).render(ctx);
            }
            let by = y0 + ph - 44.0;
            if rows.len() > room {
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, by + 6.0, FILTER_W - 110.0, 18.0), content: format!("{} more not shown", rows.len() - room), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
            }
            Button::primary("Close").at(x0 + FILTER_W - 84.0, by).width(72.0).on_click(push(Cmd::Names(NamesCmd::Close))).render(ctx);
        }

        // The Watch Window, at the right over the grid: each watched cell's
        // place, value and formula, with Go and Delete.
        if self.watch_open.get() && !pb.open {
            use crate::formulas::WatchCmd;
            let (x0, y0) = ((w - FILTER_W).max(0.0), TOOLBAR_H + FORMULA_H);
            let ph = (h - y0 - STATUS_H).max(160.0);
            let back = ctx.add(Node::Rect { rect: Rect::new(x0, y0, FILTER_W, ph), fill: t.bg_surface(), radius: 0.0 });
            ctx.on_click(back, || {});
            ctx.add(Node::Rect { rect: Rect::new(x0, y0, 1.0, ph), fill: t.border_default(), radius: 0.0 });
            ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 10.0, FILTER_W - 24.0, 20.0), content: "Watch Window".into(), style: st(type_size::MD, Weight::Semibold, t.text_primary()) });
            let rows = crate::formulas::watch_rows(&self.doc.borrow().wb);
            let push = |c: Cmd| {
                let cmds = self.cmds.clone();
                move || cmds.lock().unwrap().push(c)
            };
            if rows.is_empty() {
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 40.0, FILTER_W - 24.0, 40.0), content: "No cells watched. Select cells, then Add Watch.".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
            }
            let room = ((ph - 40.0 - 56.0) / (2.0 * FILTER_ROW_H)).max(0.0) as usize;
            let clip = |s: &str, n: usize| if s.chars().count() > n { format!("{}…", s.chars().take(n).collect::<String>()) } else { s.to_string() };
            for (i, r) in rows.iter().enumerate().take(room) {
                let y = y0 + 40.0 + i as f32 * 2.0 * FILTER_ROW_H;
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y + 3.0, FILTER_W - 180.0, 18.0), content: format!("{} = {}", clip(&r.place, 30), clip(&r.value, 24)), style: st(type_size::SM, Weight::Semibold, t.text_primary()) });
                if let Some(f) = &r.formula {
                    ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y + 3.0 + FILTER_ROW_H, FILTER_W - 24.0, 18.0), content: clip(f, 60), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                }
                Button::secondary("Go").at(x0 + FILTER_W - 156.0, y + 2.0).width(64.0).on_click(push(Cmd::Watch(WatchCmd::Go(i)))).render(ctx);
                Button::secondary("Delete").at(x0 + FILTER_W - 84.0, y + 2.0).width(72.0).on_click(push(Cmd::Watch(WatchCmd::Delete(i)))).render(ctx);
            }
            let by = y0 + ph - 44.0;
            if rows.len() > room {
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, by + 6.0, FILTER_W - 190.0, 18.0), content: format!("{} more not shown", rows.len() - room), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
            }
            Button::secondary("Add Watch").at(x0 + FILTER_W - 184.0, by).width(92.0).on_click(push(Cmd::Watch(WatchCmd::Add))).render(ctx);
            Button::primary("Close").at(x0 + FILTER_W - 84.0, by).width(72.0).on_click(push(Cmd::Watch(WatchCmd::Close))).render(ctx);
        }

        // The Document Inspector, at the right over the grid: each kind of
        // content found, with Remove All.
        if self.inspect_open.get() && !pb.open {
            let (x0, y0) = ((w - FILTER_W).max(0.0), TOOLBAR_H + FORMULA_H);
            let ph = (h - y0 - STATUS_H).max(160.0);
            let back = ctx.add(Node::Rect { rect: Rect::new(x0, y0, FILTER_W, ph), fill: t.bg_surface(), radius: 0.0 });
            ctx.on_click(back, || {});
            ctx.add(Node::Rect { rect: Rect::new(x0, y0, 1.0, ph), fill: t.border_default(), radius: 0.0 });
            ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 10.0, FILTER_W - 24.0, 20.0), content: "Document Inspector".into(), style: st(type_size::MD, Weight::Semibold, t.text_primary()) });
            let found = crate::checks::inspect(&self.doc.borrow());
            for (i, f) in found.iter().enumerate() {
                let y = y0 + 40.0 + i as f32 * 2.0 * FILTER_ROW_H;
                if y > y0 + ph - 60.0 - 2.0 * FILTER_ROW_H {
                    break;
                }
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y + 3.0, FILTER_W - 130.0, 18.0), content: f.title.into(), style: st(type_size::SM, Weight::Semibold, t.text_primary()) });
                let detail: String = if f.detail.chars().count() > 70 { format!("{}…", f.detail.chars().take(70).collect::<String>()) } else { f.detail.clone() };
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y + 3.0 + FILTER_ROW_H, FILTER_W - 24.0, 18.0), content: detail, style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                if f.count > 0 && f.removable {
                    let cmds = self.cmds.clone();
                    let what = f.what;
                    Button::secondary("Remove All").at(x0 + FILTER_W - 112.0, y + 2.0).width(100.0).on_click(move || cmds.lock().unwrap().push(Cmd::InspectRemove(what))).render(ctx);
                }
            }
            let cmds = self.cmds.clone();
            Button::primary("Close").at(x0 + FILTER_W - 84.0, y0 + ph - 44.0).width(72.0).on_click(move || cmds.lock().unwrap().push(Cmd::InspectClose)).render(ctx);
        }

        // Workbook Statistics, at the right over the grid.
        if self.stats_open.get() && !pb.open {
            let (x0, y0) = ((w - FILTER_W).max(0.0), TOOLBAR_H + FORMULA_H);
            let ph = (h - y0 - STATUS_H).max(160.0);
            let back = ctx.add(Node::Rect { rect: Rect::new(x0, y0, FILTER_W, ph), fill: t.bg_surface(), radius: 0.0 });
            ctx.on_click(back, || {});
            ctx.add(Node::Rect { rect: Rect::new(x0, y0, 1.0, ph), fill: t.border_default(), radius: 0.0 });
            ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 10.0, FILTER_W - 24.0, 20.0), content: "Workbook Statistics".into(), style: st(type_size::MD, Weight::Semibold, t.text_primary()) });
            let lines = crate::formulas::statistics(&self.doc.borrow());
            for (i, (label, n)) in lines.iter().enumerate() {
                let y = y0 + 40.0 + i as f32 * FILTER_ROW_H;
                if y > y0 + ph - 60.0 {
                    break;
                }
                let head = label.contains(':');
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y + 3.0, FILTER_W - 120.0, 18.0), content: label.clone(), style: st(type_size::SM, if head { Weight::Semibold } else { Weight::Regular }, t.text_primary()) });
                ctx.add(Node::Text { rect: Rect::new(x0 + FILTER_W - 100.0, y + 3.0, 88.0, 18.0), content: n.clone(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
            }
            let cmds = self.cmds.clone();
            Button::primary("Close").at(x0 + FILTER_W - 84.0, y0 + ph - 44.0).width(72.0).on_click(move || cmds.lock().unwrap().push(Cmd::StatsClose)).render(ctx);
        }

        // The custom lists, at the right over the grid: each with Forget.
        if self.lists_open.get() && !pb.open {
            let (x0, y0) = ((w - FILTER_W).max(0.0), TOOLBAR_H + FORMULA_H);
            let ph = (h - y0 - STATUS_H).max(160.0);
            let back = ctx.add(Node::Rect { rect: Rect::new(x0, y0, FILTER_W, ph), fill: t.bg_surface(), radius: 0.0 });
            ctx.on_click(back, || {});
            ctx.add(Node::Rect { rect: Rect::new(x0, y0, 1.0, ph), fill: t.border_default(), radius: 0.0 });
            ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 10.0, FILTER_W - 24.0, 20.0), content: "Custom lists".into(), style: st(type_size::MD, Weight::Semibold, t.text_primary()) });
            let lists = officina_grid::autofill::custom_lists();
            let push = |c: Cmd| {
                let cmds = self.cmds.clone();
                move || cmds.lock().unwrap().push(c)
            };
            if lists.is_empty() {
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 40.0, FILTER_W - 24.0, 40.0), content: "None yet. Select a row or column of entries, then Data ▸ Fill: Keep Selection as a List.".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
            }
            let room = ((ph - 40.0 - 56.0) / FILTER_ROW_H).max(0.0) as usize;
            for (i, l) in lists.iter().enumerate().take(room) {
                let y = y0 + 40.0 + i as f32 * FILTER_ROW_H;
                let mut text: String = l.join(", ").chars().take(80).collect();
                if text.chars().count() >= 80 {
                    text.push('…');
                }
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y + 5.0, FILTER_W - 104.0, 18.0), content: text, style: st(type_size::SM, Weight::Regular, t.text_primary()) });
                Button::secondary("Forget").at(x0 + FILTER_W - 84.0, y + 2.0).width(72.0).on_click(push(Cmd::ListsForget(i))).render(ctx);
            }
            let by = y0 + ph - 44.0;
            if !lists.is_empty() {
                Button::secondary("Forget all").at(x0 + 12.0, by).width(96.0).on_click(push(Cmd::Data(crate::data::DataCmd::ClearCustomLists))).render(ctx);
            }
            Button::primary("Close").at(x0 + FILTER_W - 84.0, by).width(72.0).on_click(push(Cmd::ListsClose)).render(ctx);
        }

        // A validation list, at the right over the grid: a press types an item.
        let lp = self.list.get_cloned();
        if lp.open && !pb.open {
            let (x0, y0) = ((w - FILTER_W).max(0.0), TOOLBAR_H + FORMULA_H);
            let ph = (h - y0 - STATUS_H).max(160.0);
            let back = ctx.add(Node::Rect { rect: Rect::new(x0, y0, FILTER_W, ph), fill: t.bg_surface(), radius: 0.0 });
            ctx.on_click(back, || {});
            ctx.add(Node::Rect { rect: Rect::new(x0, y0, 1.0, ph), fill: t.border_default(), radius: 0.0 });
            let title = match lp.kind {
                ListKind::Choose => format!("Choose for {}", officina_grid::addr::a1(lp.row, lp.col)),
                ListKind::Function => "Insert Function".into(),
                ListKind::Name => "Paste Name".into(),
                ListKind::Total => format!("Total for {}", officina_grid::addr::a1(lp.row, lp.col)),
            };
            let hint = match lp.kind { ListKind::Choose | ListKind::Total => "Search the list", ListKind::Function => "Search functions", ListKind::Name => "Search names" };
            ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 10.0, FILTER_W - 24.0, 20.0), content: title, style: st(type_size::MD, Weight::Semibold, t.text_primary()) });
            let cmds = self.cmds.clone();
            TextField::new(self.list_search.clone()).placeholder(hint).autofocus(true).at(x0 + 12.0, y0 + 38.0).width(FILTER_W - 24.0).on_submit(move |_| cmds.lock().unwrap().push(Cmd::ListPick(0))).render(ctx);
            let shown = lp.shown(self.list_search.get_cloned().text());
            let ly = y0 + 80.0;
            let lh = (ph - 80.0 - 56.0).max(FILTER_ROW_H);
            let (items, cmds) = (Rc::new(lp.items.clone()), self.cmds.clone());
            let rows = Rc::new(shown);
            let n = rows.len();
            pergola::widgets::VirtualList::new(self.list_scroll.clone(), Rect::new(x0 + 1.0, ly, FILTER_W - 1.0, lh), n, FILTER_ROW_H, move |k, ctx| {
                let t = ctx.theme;
                let row = ctx.push(Node::stack(pergola::geom::Axis::Vertical, Rect::new(0.0, 0.0, FILTER_W - 1.0, FILTER_ROW_H), 0.0));
                ctx.set_flex(row, pergola::layout::FlexStyle { free: true, ..pergola::layout::FlexStyle::default() });
                let label: String = items[rows[k]].chars().take(60).collect();
                let hit = ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, FILTER_W - 1.0, FILTER_ROW_H), fill: Color::TRANSPARENT, radius: 0.0 });
                let cmds = cmds.clone();
                ctx.on_click(hit, move || cmds.lock().unwrap().push(Cmd::ListPick(k)));
                ctx.add(Node::Text { rect: Rect::new(12.0, 6.0, FILTER_W - 24.0, 16.0), content: label, style: TextStyle { family: font::SANS.into(), size: type_size::SM, weight: Weight::Regular, color: t.text_primary() } });
                ctx.pop();
            })
            .backdrop(t.bg_surface())
            .key(0xF118)
            .emit(ctx);
            if n == 0 {
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, ly + 8.0, FILTER_W - 24.0, 18.0), content: "No item matches.".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
            }
            let by = y0 + ph - 48.0;
            ctx.add(Node::Rect { rect: Rect::new(x0, by - 8.0, FILTER_W, 1.0), fill: t.border_default(), radius: 0.0 });
            let cmds = self.cmds.clone();
            Button::secondary("Cancel").at(x0 + FILTER_W - 84.0, by).width(72.0).on_click(move || cmds.lock().unwrap().push(Cmd::ListCancel)).render(ctx);
        }

        // The conditional-format panel, at the right over the grid.
        let cp = self.cond.get_cloned();
        if let (true, false, Some(sel)) = (cp.open, pb.open, cp.sel) {
            use crate::condfmt as cf;
            let (x0, y0) = ((w - COND_W).max(0.0), TOOLBAR_H + FORMULA_H);
            let ph = (h - y0 - STATUS_H).max(200.0);
            let back = ctx.add(Node::Rect { rect: Rect::new(x0, y0, COND_W, ph), fill: t.bg_surface(), radius: 0.0 });
            ctx.on_click(back, || {});
            ctx.add(Node::Rect { rect: Rect::new(x0, y0, 1.0, ph), fill: t.border_default(), radius: 0.0 });
            let push = |c: CondCmd| {
                let cmds = self.cmds.clone();
                move || cmds.lock().unwrap().push(Cmd::Cond(c))
            };
            let label = |ctx: &mut Ctx, y: f32, s: &str| {
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y, COND_W - 24.0, 16.0), content: s.into(), style: TextStyle { family: font::SANS.into(), size: type_size::XS, weight: Weight::Semibold, color: t.text_secondary() } });
            };
            let fw = COND_W - 24.0;
            let by = y0 + ph - 48.0;
            match &cp.editor {
                None => {
                    ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 10.0, fw, 20.0), content: "Conditional Formatting".into(), style: st(type_size::MD, Weight::Semibold, t.text_primary()) });
                    ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 32.0, fw, 16.0), content: format!("Rules over {}, first applied first", cf::rect_text(&sel)), style: st(type_size::XS, Weight::Regular, t.text_secondary()) });
                    let d = self.doc.borrow();
                    let rows = cf::entries(&d.wb, sel);
                    let ly = y0 + 58.0;
                    let room = ((by - 96.0 - ly) / COND_ROW_H).floor().max(1.0) as usize;
                    // Keep the picked row in view.
                    let first = cp.picked.map_or(0, |p| (p + 1).saturating_sub(room));
                    for (k, &(fi, ri)) in rows.iter().enumerate().skip(first).take(room) {
                        let f = &d.wb.cond_formats()[fi];
                        let y = ly + (k - first) as f32 * COND_ROW_H;
                        let on = cp.picked == Some(k);
                        let hit = ctx.add(Node::Rect { rect: Rect::new(x0 + 6.0, y + 1.0, COND_W - 12.0, COND_ROW_H - 2.0), fill: if on { t.accent_bg() } else { Color::TRANSPARENT }, radius: 6.0 });
                        ctx.on_click(hit, push(CondCmd::Pick(k)));
                        ctx.tree.insert(Some(hit), Node::Text { rect: Rect::new(8.0, 4.0, COND_W - 28.0, 18.0), content: cf::describe(&d.wb, f, &f.rules[ri]), style: st(type_size::SM, Weight::Regular, t.text_primary()) });
                        ctx.tree.insert(Some(hit), Node::Text { rect: Rect::new(8.0, 23.0, COND_W - 28.0, 16.0), content: cf::ranges_text(&f.ranges).chars().take(60).collect(), style: st(type_size::XS, Weight::Regular, t.text_tertiary()) });
                    }
                    if rows.is_empty() {
                        ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, ly + 8.0, fw, 18.0), content: "No rules here yet.".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                    } else if rows.len() > room {
                        ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, by - 100.0, fw, 16.0), content: format!("{} rules; move through them with Up and Down.", rows.len()), style: st(type_size::XS, Weight::Regular, t.text_tertiary()) });
                    }
                    drop(d);
                    let picked = cp.picked.is_some();
                    let ry = by - 80.0;
                    ctx.add(Node::Rect { rect: Rect::new(x0, ry - 8.0, COND_W, 1.0), fill: t.border_default(), radius: 0.0 });
                    Button::secondary("New Rule…").at(x0 + 12.0, ry).width(104.0).on_click(push(CondCmd::New)).render(ctx);
                    if picked {
                        Button::secondary("Edit…").at(x0 + 124.0, ry).width(72.0).on_click(push(CondCmd::Edit)).render(ctx);
                        Button::secondary("Delete").at(x0 + 204.0, ry).width(72.0).on_click(push(CondCmd::Delete)).render(ctx);
                        Button::secondary("Up").at(x0 + 12.0, ry + 40.0).width(56.0).on_click(push(CondCmd::Up)).render(ctx);
                        Button::secondary("Down").at(x0 + 76.0, ry + 40.0).width(64.0).on_click(push(CondCmd::Down)).render(ctx);
                    }
                    Button::primary("Done").at(x0 + COND_W - 84.0, by).width(72.0).on_click(push(CondCmd::Close)).render(ctx);
                }
                Some(e) => {
                    let title = if e.editing.is_some() { "Change Rule" } else { "New Rule" };
                    ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 10.0, fw, 20.0), content: title.into(), style: st(type_size::MD, Weight::Semibold, t.text_primary()) });
                    let mut y = y0 + 40.0;
                    label(ctx, y, "Apply to");
                    TextField::new(self.cond_range.clone()).placeholder("e.g. B2:D20").at(x0 + 12.0, y + 18.0).width(fw - 104.0).render(ctx);
                    let cmds = self.cmds.clone();
                    Button::secondary("Selection").at(x0 + 12.0 + fw - 96.0, y + 18.0).width(96.0).on_click(move || cmds.lock().unwrap().push(Cmd::UseSelection)).render(ctx);
                    y += 60.0;
                    label(ctx, y, "Format cells by");
                    let kinds: Vec<pergola::widgets::MenuItem> = cf::KINDS.iter().enumerate().map(|(i, k)| pergola::widgets::MenuItem::new(*k).radio(i == e.kind)).collect();
                    let cmds = self.cmds.clone();
                    MenuButton::new(cf::KINDS[e.kind].to_string(), self.cond_kind_menu.clone(), kinds, move |i| cmds.lock().unwrap().push(Cmd::Cond(CondCmd::Kind(i)))).at(x0 + 12.0, y + 18.0).width(fw).render(ctx);
                    y += 60.0;
                    let ch = cf::choices(e.kind);
                    if !ch.is_empty() {
                        let mut items: Vec<pergola::widgets::MenuItem> = ch.iter().enumerate().map(|(i, c)| pergola::widgets::MenuItem::new(c.clone()).radio(i == e.choice)).collect();
                        if e.choice >= ch.len() {
                            items.push(pergola::widgets::MenuItem::new("As it is").radio(true));
                        }
                        let now = ch.get(e.choice).cloned().unwrap_or_else(|| "As it is".into());
                        let cmds = self.cmds.clone();
                        MenuButton::new(now, self.cond_choice_menu.clone(), items, move |i| cmds.lock().unwrap().push(Cmd::Cond(CondCmd::Choice(i)))).at(x0 + 12.0, y).width(fw).render(ctx);
                        y += 42.0;
                    }
                    if let Some(ph_a) = cf::field_a(e.kind) {
                        let between = e.kind == 0 && e.choice < 2;
                        let aw = if between { (fw - 40.0) / 2.0 } else { fw };
                        let cmds = self.cmds.clone();
                        TextField::new(self.cond_a.clone()).placeholder(ph_a).at(x0 + 12.0, y).width(aw).on_submit(move |_| cmds.lock().unwrap().push(Cmd::Cond(CondCmd::Save))).render(ctx);
                        if between {
                            ctx.add(Node::Text { rect: Rect::new(x0 + 12.0 + aw + 8.0, y + 8.0, 24.0, 18.0), content: "and".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                            let cmds = self.cmds.clone();
                            TextField::new(self.cond_b.clone()).placeholder("Value").at(x0 + 12.0 + aw + 40.0, y).width(aw).on_submit(move |_| cmds.lock().unwrap().push(Cmd::Cond(CondCmd::Save))).render(ctx);
                        }
                        y += 42.0;
                    }
                    if e.kind == 10 {
                        let cmds = self.cmds.clone();
                        pergola::widgets::Checkbox::new(Mutable::new(if e.reverse { pergola::widgets::Check::On } else { pergola::widgets::Check::Off }), "Reverse icon order").at(x0 + 12.0, y).on_change(move |_| cmds.lock().unwrap().push(Cmd::Cond(CondCmd::Reverse))).render(ctx);
                        let cmds = self.cmds.clone();
                        pergola::widgets::Checkbox::new(Mutable::new(if e.icon_only { pergola::widgets::Check::On } else { pergola::widgets::Check::Off }), "Show icon only").at(x0 + 12.0, y + 28.0).on_change(move |_| cmds.lock().unwrap().push(Cmd::Cond(CondCmd::IconOnly))).render(ctx);
                        y += 60.0;
                    }
                    if cf::has_look(e.kind) {
                        label(ctx, y, "Look");
                        let mut items: Vec<pergola::widgets::MenuItem> = cf::LOOKS.iter().enumerate().map(|(i, l)| pergola::widgets::MenuItem::new(l.0).radio(i == e.look)).collect();
                        if e.look >= cf::LOOKS.len() {
                            items.push(pergola::widgets::MenuItem::new("As it is").radio(true));
                        }
                        let now = cf::LOOKS.get(e.look).map_or("As it is", |l| l.0).to_string();
                        let cmds = self.cmds.clone();
                        MenuButton::new(now, self.cond_look_menu.clone(), items, move |i| cmds.lock().unwrap().push(Cmd::Cond(CondCmd::Look(i)))).at(x0 + 12.0, y + 18.0).width(fw).render(ctx);
                        if let Some(&(_, fill, color, bold)) = cf::LOOKS.get(e.look) {
                            // A sample of the look.
                            let sy = y + 62.0;
                            let bg = fill.map_or(t.bg_canvas(), crate::source::rgb);
                            ctx.add(Node::Rect { rect: Rect::new(x0 + 12.0, sy, 120.0, 24.0), fill: bg, radius: 2.0 });
                            let fg = color.map_or(t.text_primary(), crate::source::rgb);
                            ctx.add(Node::Text { rect: Rect::new(x0 + 20.0, sy + 4.0, 104.0, 16.0), content: "AaBbCc 123".into(), style: st(type_size::SM, if bold { Weight::Bold } else { Weight::Regular }, fg) });
                            y += 34.0;
                        }
                        y += 60.0;
                    }
                    let cmds = self.cmds.clone();
                    pergola::widgets::Checkbox::new(Mutable::new(if e.stop { pergola::widgets::Check::On } else { pergola::widgets::Check::Off }), "Stop if true (later rules skip these cells)").at(x0 + 12.0, y).on_change(move |_| cmds.lock().unwrap().push(Cmd::Cond(CondCmd::Stop))).render(ctx);
                    y += 34.0;
                    if !cp.error.is_empty() {
                        ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y, fw, 36.0), content: cp.error.clone(), style: st(type_size::SM, Weight::Regular, t.danger_fg()) });
                    }
                    ctx.add(Node::Rect { rect: Rect::new(x0, by - 8.0, COND_W, 1.0), fill: t.border_default(), radius: 0.0 });
                    Button::secondary("Cancel").at(x0 + COND_W - 164.0, by).width(72.0).on_click(push(CondCmd::Back)).render(ctx);
                    Button::primary("Save").at(x0 + COND_W - 84.0, by).width(72.0).on_click(push(CondCmd::Save)).render(ctx);
                }
            }
        }

        // The data validation panel, at the right over the grid.
        let vp = self.valid.get_cloned();
        if vp.open && !pb.open {
            use crate::validation as va;
            let (x0, y0) = ((w - COND_W).max(0.0), TOOLBAR_H + FORMULA_H);
            let ph = (h - y0 - STATUS_H).max(200.0);
            let back = ctx.add(Node::Rect { rect: Rect::new(x0, y0, COND_W, ph), fill: t.bg_surface(), radius: 0.0 });
            ctx.on_click(back, || {});
            ctx.add(Node::Rect { rect: Rect::new(x0, y0, 1.0, ph), fill: t.border_default(), radius: 0.0 });
            let push = |c: ValidCmd| {
                let cmds = self.cmds.clone();
                move || cmds.lock().unwrap().push(Cmd::Valid(c))
            };
            let label = |ctx: &mut Ctx, y: f32, s: &str| {
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y, COND_W - 24.0, 16.0), content: s.into(), style: TextStyle { family: font::SANS.into(), size: type_size::XS, weight: Weight::Semibold, color: t.text_secondary() } });
            };
            let check = |ctx: &mut Ctx, x: f32, y: f32, on: bool, text: &str, c: ValidCmd| {
                let cmds = self.cmds.clone();
                pergola::widgets::Checkbox::new(Mutable::new(if on { pergola::widgets::Check::On } else { pergola::widgets::Check::Off }), text).at(x, y).on_change(move |_| cmds.lock().unwrap().push(Cmd::Valid(c))).render(ctx);
            };
            let field = |ctx: &mut Ctx, i: usize, x: f32, y: f32, fw: f32, ph: &str| {
                let cmds = self.cmds.clone();
                TextField::new(self.valid_text[i].clone()).placeholder(ph).at(x, y).width(fw).on_submit(move |_| cmds.lock().unwrap().push(Cmd::Valid(ValidCmd::Save))).render(ctx);
            };
            let menu = |ctx: &mut Ctx, k: usize, names: &[&str], now: usize, y: f32, mk: fn(usize) -> ValidCmd| {
                let items: Vec<pergola::widgets::MenuItem> = names.iter().enumerate().map(|(i, n)| pergola::widgets::MenuItem::new(*n).radio(i == now)).collect();
                let cmds = self.cmds.clone();
                MenuButton::new(names[now.min(names.len() - 1)].to_string(), self.valid_menus[k].clone(), items, move |i| cmds.lock().unwrap().push(Cmd::Valid(mk(i)))).at(x0 + 12.0, y).width(COND_W - 24.0).render(ctx);
            };
            let fw = COND_W - 24.0;
            let title = if vp.editing.is_some() { "Change Validation" } else { "New Validation" };
            ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 10.0, fw, 20.0), content: title.into(), style: st(type_size::MD, Weight::Semibold, t.text_primary()) });
            let mut y = y0 + 40.0;
            label(ctx, y, "Apply to");
            field(ctx, va::RANGE, x0 + 12.0, y + 18.0, fw - 104.0, "e.g. B2:B100");
            {
                let cmds = self.cmds.clone();
                Button::secondary("Selection").at(x0 + 12.0 + fw - 96.0, y + 18.0).width(96.0).on_click(move || cmds.lock().unwrap().push(Cmd::UseSelection)).render(ctx);
            }
            y += 60.0;
            label(ctx, y, "Allow");
            menu(ctx, 0, &va::ALLOWS, vp.allow, y + 18.0, ValidCmd::Allow);
            y += 60.0;
            if va::compares(vp.allow) {
                menu(ctx, 1, &va::OPS, vp.op, y, ValidCmd::Op);
                y += 42.0;
            }
            if let Some(pa) = va::field_a(vp.allow) {
                let both = va::compares(vp.allow) && va::two(vp.op);
                let aw = if both { (fw - 40.0) / 2.0 } else { fw };
                field(ctx, va::A, x0 + 12.0, y, aw, pa);
                if both {
                    ctx.add(Node::Text { rect: Rect::new(x0 + 12.0 + aw + 8.0, y + 8.0, 24.0, 18.0), content: "and".into(), style: st(type_size::SM, Weight::Regular, t.text_secondary()) });
                    field(ctx, va::B, x0 + 12.0 + aw + 40.0, y, aw, "Highest");
                }
                y += 42.0;
            }
            check(ctx, x0 + 12.0, y, vp.blank, "Allow empty cells", ValidCmd::Blank);
            if vp.allow == officina_grid::validation::Allow::List as usize {
                check(ctx, x0 + 180.0, y, vp.dropdown, "Offer the list", ValidCmd::Dropdown);
            }
            y += 34.0;
            check(ctx, x0 + 12.0, y, vp.show_prompt, "Show a prompt when the cell is chosen", ValidCmd::Prompt);
            y += 28.0;
            field(ctx, va::PROMPT_TITLE, x0 + 12.0, y, fw, "Prompt title");
            field(ctx, va::PROMPT_TEXT, x0 + 12.0, y + 38.0, fw, "Prompt");
            y += 84.0;
            check(ctx, x0 + 12.0, y, vp.show_error, "Check values typed in", ValidCmd::Error);
            y += 28.0;
            menu(ctx, 2, &va::STYLES, vp.style, y, ValidCmd::Style);
            field(ctx, va::ERROR_TITLE, x0 + 12.0, y + 42.0, fw, "Error title");
            field(ctx, va::ERROR_TEXT, x0 + 12.0, y + 80.0, fw, "Error message");
            y += 126.0;
            if !vp.error.is_empty() {
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y, fw, 36.0), content: vp.error.clone(), style: st(type_size::SM, Weight::Regular, t.danger_fg()) });
            }
            let by = y0 + ph - 48.0;
            ctx.add(Node::Rect { rect: Rect::new(x0, by - 8.0, COND_W, 1.0), fill: t.border_default(), radius: 0.0 });
            if vp.editing.is_some() {
                Button::secondary("Delete Rule").at(x0 + 12.0, by).width(104.0).on_click(push(ValidCmd::Remove)).render(ctx);
            }
            Button::secondary("Cancel").at(x0 + COND_W - 164.0, by).width(72.0).on_click(push(ValidCmd::Close)).render(ctx);
            Button::primary("Save").at(x0 + COND_W - 84.0, by).width(72.0).on_click(push(ValidCmd::Save)).render(ctx);
        }

        // Compare with…: the other copy's differences, at the right over the grid.
        let rv = self.review.get_cloned();
        if rv.open {
            use crate::review::{ReviewCmd, ReviewMode, REVIEW_ROW_H, REVIEW_W};
            let (x0, y0) = ((w - REVIEW_W).max(0.0), TOOLBAR_H + FORMULA_H);
            let ph = (h - y0 - STATUS_H).max(200.0);
            let back = ctx.add(Node::Rect { rect: Rect::new(x0, y0, REVIEW_W, ph), fill: t.bg_surface(), radius: 0.0 });
            ctx.on_click(back, || {});
            ctx.add(Node::Rect { rect: Rect::new(x0, y0, 1.0, ph), fill: t.border_default(), radius: 0.0 });
            let push = |c: ReviewCmd| {
                let cmds = self.cmds.clone();
                move || cmds.lock().unwrap().push(Cmd::Review(c))
            };
            let fw = REVIEW_W - 24.0;
            ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 10.0, fw - 70.0, 20.0), content: match rv.mode { ReviewMode::Compare => "Compare", ReviewMode::Tracked { .. } => "Tracked Cell Changes", ReviewMode::Merge { .. } => "Merge Conflicts" }.into(), style: st(type_size::MD, Weight::Semibold, t.text_primary()) });
            Button::secondary("Close").at(x0 + REVIEW_W - 76.0, y0 + 6.0).width(64.0).on_click(push(ReviewCmd::Close)).render(ctx);
            ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 36.0, fw, 16.0), content: rv.summary().chars().take(60).collect(), style: st(type_size::XS, Weight::Regular, t.text_secondary()) });
            let picked = rv.picked.and_then(|index| rv.changes.get(index));
            let (groups, count) = rv.group_rows();
            let ly = y0 + 60.0;
            let lh = crate::review::list_height(h, picked.is_some());
            if let Some(change) = picked {
                let style = TextStyle { family: font::MONO.into(), size: type_size::SM,
                    weight: Weight::Regular, color: t.text_primary() };
                let lines = {
                    let d = self.doc.borrow();
                    let other = self.theirs.borrow();
                    crate::review::detail_lines(change, &rv.mode, &d.wb, other.as_ref().unwrap_or(&d.wb), &style)
                };
                let detail_y = ly + lh + 8.0;
                let detail_h = (y0 + ph - 56.0 - detail_y).max(20.0);
                ctx.add(Node::Rect { rect: Rect::new(x0 + 8.0, detail_y - 4.0, REVIEW_W - 16.0, 1.0),
                    fill: t.border_default(), radius: 0.0 });
                pergola::widgets::VirtualList::new(self.review_detail_scroll.clone(),
                    Rect::new(x0 + 8.0, detail_y, REVIEW_W - 16.0, detail_h), lines.len(), 18.0, move |k, ctx| {
                        ctx.add(Node::Text { rect: Rect::new(4.0, 0.0, REVIEW_W - 26.0, 18.0),
                            content: lines[k].clone(), style: style.clone() });
                    }).backdrop(t.bg_surface()).key(0xF11A).emit(ctx);
            }
            let (doc, other, cmds) = (self.doc.clone(), self.theirs.clone(), self.cmds.clone());
            let actions = picked.is_some_and(|ch| !matches!(ch, officina_grid::compare::Change::StructuralConflict { .. }));
            let takeable = !matches!(picked, Some(officina_grid::compare::Change::SheetConflict { .. }));
            let compare = matches!(rv.mode, ReviewMode::Compare);
            let tracked = matches!(rv.mode, ReviewMode::Tracked { .. });
            pergola::widgets::VirtualList::new(self.review_scroll.clone(), Rect::new(x0 + 1.0, ly, REVIEW_W - 1.0, lh),
                count, REVIEW_ROW_H, move |k, ctx| {
                    let group = &groups[groups.partition_point(|g| g.start <= k) - 1];
                    let offset = k - group.start;
                    let d = doc.borrow();
                    let (label, action, selected) = if offset == 0 {
                        let sheet = group.group.0.map(|id| d.wb.sheet_name(id)).unwrap_or_else(|| "Workbook".into());
                        let marker = if group.expanded { "-" } else { "+" };
                        (format!("{marker} {sheet} · {} ({})", group.group.1, group.count), ReviewCmd::Toggle(group.group), false)
                    } else {
                        let i = rv.group_items(group.group)[offset - 1];
                        let other = other.borrow();
                        let label = rv.changes[i].describe(&d.wb, other.as_ref().unwrap_or(&d.wb));
                        (label.chars().take(56).collect(), ReviewCmd::Pick(i), rv.picked == Some(i))
                    };
                    let t = ctx.theme;
                    let row = ctx.push(Node::stack(pergola::geom::Axis::Vertical, Rect::new(0.0, 0.0, REVIEW_W - 1.0, REVIEW_ROW_H), 0.0));
                    ctx.set_flex(row, pergola::layout::FlexStyle { free: true, ..pergola::layout::FlexStyle::default() });
                    let hit = ctx.add(Node::Rect { rect: Rect::new(6.0, 1.0, REVIEW_W - 13.0, REVIEW_ROW_H - 2.0),
                        fill: if selected { t.accent_bg() } else { Color::TRANSPARENT }, radius: 6.0 });
                    let cmds = cmds.clone();
                    ctx.on_click(hit, move || cmds.lock().unwrap().push(Cmd::Review(action)));
                    let indent = if offset == 0 { 8.0 } else { 22.0 };
                    let weight = if offset == 0 { Weight::Semibold } else { Weight::Regular };
                    ctx.tree.insert(Some(hit), Node::Text { rect: Rect::new(indent, 6.0, REVIEW_W - indent - 25.0, 18.0),
                        content: label, style: st(type_size::SM, weight, t.text_primary()) });
                    ctx.pop();
                }).backdrop(t.bg_surface()).key(0xF119).emit(ctx);
            let by = y0 + ph - 44.0;
            ctx.add(Node::Rect { rect: Rect::new(x0, by - 6.0, REVIEW_W, 1.0), fill: t.border_default(), radius: 0.0 });
            if actions && !tracked {
                let label = if compare { "Take" } else { "Take Incoming" };
                if takeable {
                    Button::primary(label).at(x0 + 12.0, by).width(100.0).on_click(push(ReviewCmd::Take)).render(ctx);
                }
                Button::secondary("Keep Mine").at(x0 + 120.0, by).width(96.0).on_click(push(ReviewCmd::Keep)).render(ctx);
            }
            if compare {
                Button::secondary("Take All").at(x0 + REVIEW_W - 100.0, by).width(88.0).on_click(push(ReviewCmd::TakeAll)).render(ctx);
            }
        }

        // The pivot field list, at the right over the grid.
        let pv = self.pivot_pane.get_cloned();
        let pivot = pv.open.then(|| self.doc.borrow().wb.pivots().get(pv.pivot).cloned()).flatten();
        if let (Some(piv), false) = (pivot, pb.open) {
            use crate::pivotpane as pp;
            let (x0, y0) = ((w - PIVOT_W).max(0.0), TOOLBAR_H + FORMULA_H);
            let ph = (h - y0 - STATUS_H).max(200.0);
            let back = ctx.add(Node::Rect { rect: Rect::new(x0, y0, PIVOT_W, ph), fill: t.bg_surface(), radius: 0.0 });
            ctx.on_click(back, || {});
            ctx.add(Node::Rect { rect: Rect::new(x0, y0, 1.0, ph), fill: t.border_default(), radius: 0.0 });
            let push = |c: PivotCmd| {
                let cmds = self.cmds.clone();
                move || cmds.lock().unwrap().push(Cmd::Pivot(c))
            };
            let fw = PIVOT_W - 24.0;
            let (fields, lines, captions) = {
                let d = self.doc.borrow();
                let lines: Vec<String> = pp::Area::ALL.iter().map(|a| pp::area_line(&d.wb, &piv, *a)).collect();
                let caps: Vec<String> = piv.data.iter().map(|x| d.wb.data_caption(&piv, x)).collect();
                (pp::fields(&d.wb, &piv), lines, caps)
            };
            ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 10.0, fw, 20.0), content: format!("“{}” Fields", piv.name), style: st(type_size::MD, Weight::Semibold, t.text_primary()) });
            ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y0 + 32.0, fw, 16.0), content: "Pick a field, then where it goes.".into(), style: st(type_size::XS, Weight::Regular, t.text_secondary()) });
            let ly = y0 + 56.0;
            let n = fields.len();
            let lh = (n as f32 * PIVOT_ROW_H).min((ph * 0.35).max(PIVOT_ROW_H * 3.0)).max(PIVOT_ROW_H);
            let (rows, cmds, picked) = (Rc::new(fields), self.cmds.clone(), pv.picked);
            pergola::widgets::VirtualList::new(self.pivot_scroll.clone(), Rect::new(x0 + 1.0, ly, PIVOT_W - 1.0, lh), n, PIVOT_ROW_H, move |k, ctx| {
                let t = ctx.theme;
                let row = ctx.push(Node::stack(pergola::geom::Axis::Vertical, Rect::new(0.0, 0.0, PIVOT_W - 1.0, PIVOT_ROW_H), 0.0));
                ctx.set_flex(row, pergola::layout::FlexStyle { free: true, ..pergola::layout::FlexStyle::default() });
                let (field, name, area) = &rows[k];
                let on = picked == Some(*field);
                let hit = ctx.add(Node::Rect { rect: Rect::new(6.0, 1.0, PIVOT_W - 13.0, PIVOT_ROW_H - 2.0), fill: if on { t.accent_bg() } else { Color::TRANSPARENT }, radius: 6.0 });
                let cmds = cmds.clone();
                let field = *field;
                ctx.on_click(hit, move || cmds.lock().unwrap().push(Cmd::Pivot(PivotCmd::Pick(field))));
                let tx = TextStyle { family: font::SANS.into(), size: type_size::SM, weight: if area.is_some() { Weight::Semibold } else { Weight::Regular }, color: t.text_primary() };
                ctx.tree.insert(Some(hit), Node::Text { rect: Rect::new(8.0, 5.0, PIVOT_W - 110.0, 18.0), content: name.chars().take(40).collect(), style: tx });
                if let Some(a) = area {
                    ctx.tree.insert(Some(hit), Node::Text { rect: Rect::new(PIVOT_W - 96.0, 6.0, 80.0, 16.0), content: a.name().into(), style: TextStyle { family: font::SANS.into(), size: type_size::XS, weight: Weight::Regular, color: t.text_tertiary() } });
                }
                ctx.pop();
            })
            .backdrop(t.bg_surface())
            .key(0xF118)
            .emit(ctx);
            let mut y = ly + lh + 10.0;
            ctx.add(Node::Rect { rect: Rect::new(x0, y - 5.0, PIVOT_W, 1.0), fill: t.border_default(), radius: 0.0 });
            if pv.picked.is_some() {
                let mut x = x0 + 12.0;
                for a in pp::Area::ALL {
                    Button::secondary(a.name()).at(x, y).width(74.0).on_click(push(PivotCmd::To(Some(a)))).render(ctx);
                    x += 80.0;
                }
                Button::secondary("Remove").at(x0 + 12.0, y + 38.0).width(84.0).on_click(push(PivotCmd::To(None))).render(ctx);
                Button::secondary("Earlier").at(x0 + 104.0, y + 38.0).width(76.0).on_click(push(PivotCmd::Earlier)).render(ctx);
                Button::secondary("Later").at(x0 + 188.0, y + 38.0).width(68.0).on_click(push(PivotCmd::Later)).render(ctx);
            } else {
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y + 8.0, fw, 18.0), content: "No field picked.".into(), style: st(type_size::SM, Weight::Regular, t.text_tertiary()) });
            }
            y += 84.0;
            for l in &lines {
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y, fw, 16.0), content: l.chars().take(70).collect(), style: st(type_size::XS, Weight::Regular, t.text_secondary()) });
                y += 18.0;
            }
            y += 6.0;
            for (k, cap) in captions.iter().enumerate().take(PIVOT_AGG_ROWS) {
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y + 8.0, fw - 132.0, 18.0), content: cap.chars().take(30).collect(), style: st(type_size::SM, Weight::Regular, t.text_primary()) });
                let agg = piv.data[k].agg;
                let items: Vec<pergola::widgets::MenuItem> = officina_grid::pivot::Agg::ALL.iter().zip(AGG_NAMES).map(|(a, n)| pergola::widgets::MenuItem::new(n).radio(*a == agg)).collect();
                let now = officina_grid::pivot::Agg::ALL.iter().position(|a| *a == agg).map_or("Sum", |i| AGG_NAMES[i]).to_string();
                let cmds = self.cmds.clone();
                MenuButton::new(now, self.pivot_agg_menus[k].clone(), items, move |i| cmds.lock().unwrap().push(Cmd::Pivot(PivotCmd::Agg(k, i)))).at(x0 + PIVOT_W - 132.0, y).width(120.0).render(ctx);
                y += 38.0;
            }
            for (label, on, which) in [("Grand total row", piv.grand_row, pp::Totals::GrandRow), ("Grand total column", piv.grand_col, pp::Totals::GrandCol), ("Subtotals", piv.subtotals, pp::Totals::Subtotals), ("Compact form", piv.compact, pp::Totals::Compact)] {
                let cmds = self.cmds.clone();
                pergola::widgets::Checkbox::new(Mutable::new(if on { pergola::widgets::Check::On } else { pergola::widgets::Check::Off }), label).at(x0 + 12.0, y).on_change(move |_| cmds.lock().unwrap().push(Cmd::Pivot(PivotCmd::Totals(which)))).render(ctx);
                y += 28.0;
            }
            if !pv.error.is_empty() {
                ctx.add(Node::Text { rect: Rect::new(x0 + 12.0, y + 4.0, fw, 36.0), content: pv.error.clone(), style: st(type_size::SM, Weight::Regular, t.danger_fg()) });
            }
            let by = y0 + ph - 48.0;
            ctx.add(Node::Rect { rect: Rect::new(x0, by - 8.0, PIVOT_W, 1.0), fill: t.border_default(), radius: 0.0 });
            Button::primary("Done").at(x0 + PIVOT_W - 84.0, by).width(72.0).on_click(push(PivotCmd::Close)).render(ctx);
        }

        // Closing with unsaved changes: save them, drop them, or stay.
        if self.closing.get() {
            let (y, bh) = (TOOLBAR_H, 48.0);
            let back = ctx.add(Node::Rect { rect: Rect::new(0.0, y, w, bh), fill: t.bg_surface(), radius: 0.0 });
            ctx.on_click(back, || {});
            let push = |c: Cmd| {
                let cmds = self.cmds.clone();
                move || cmds.lock().unwrap().push(c)
            };
            let ask = format!("Save the changes to “{}” before closing?", self.doc.borrow().name);
            ctx.add(Node::Text { rect: Rect::new(12.0, y + 14.0, (w - 360.0).max(120.0), 20.0), content: ask, style: st(type_size::MD, Weight::Semibold, t.text_primary()) });
            Button::secondary("Don't Save").at(w - 324.0, y + 8.0).width(110.0).on_click(push(Cmd::CloseDiscard)).render(ctx);
            Button::secondary("Cancel").at(w - 206.0, y + 8.0).width(90.0).on_click(push(Cmd::CloseCancel)).render(ctx);
            Button::primary("Save").at(w - 108.0, y + 8.0).width(96.0).on_click(push(Cmd::CloseSave)).render(ctx);
            ctx.add(Node::Rect { rect: Rect::new(0.0, y + bh - 1.0, w, 1.0), fill: t.border_default(), radius: 0.0 });
        }

        if self.import_notes_open.get() {
            use pergola::widgets::{Dialog, DialogButton};
            let d = self.doc.borrow();
            let idx = self.import_note.get();
            if let Some(note) = d.notes.get(idx) {
                let page = |offset| {
                    let (open, page) = (self.import_notes_open.clone(), self.import_note.clone());
                    move || {
                        page.set(offset);
                        open.set(true);
                    }
                };
                let mut buttons = Vec::new();
                if idx > 0 {
                    buttons.push(DialogButton::new("Previous", page(idx - 1)));
                }
                if idx + 1 < d.notes.len() {
                    buttons.push(DialogButton::new("Next", page(idx + 1)));
                }
                buttons.push(DialogButton::new("Close", || {}));
                Dialog::new(self.import_notes_open.clone(), Rect::new(0.0, 0.0, w, h),
                    format!("Import Notes ({} of {})", idx + 1, d.notes.len()), note, buttons).render(ctx);
            }
        }

        if !pb.open && !self.closing.get() && !self.ui.get_cloned().asking {
            self.authoring.render(self, ctx, w, h);
        }
        // Modal Command Palette overlay (`Ctrl+Shift+P`).
        crate::chrome::render_command_palette(self, ctx, w, h);
        self.picker_slot(ctx, w, h);
        ctx.pop();
    }
}

impl Sheets {
    fn picker_slot(&self, ctx: &mut Ctx, w: f32, h: f32) {
        if self.ui.get_cloned().asking {
            let id = ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: Color::TRANSPARENT, radius: 0.0 });
            ctx.slot(id, PICKER_SLOT);
        }
    }

    /// The toolbar's file commands since the last call; undo and redo are run here.
    pub fn take_cmds(&self) -> Vec<Cmd> {
        self.poll_link();
        if crate::clipboard::poll_html(&mut self.doc.borrow_mut()) {
            self.changed();
        }
        let cmds = std::mem::take(&mut *self.cmds.lock().unwrap());
        cmds.into_iter()
            // The Format menu's Borders… and Pattern Fill… are Data bars.
            .map(|c| match c {
                Cmd::Format(crate::format::FormatCmd::BordersBar) => Cmd::Data(crate::data::DataCmd::BordersBar),
                Cmd::Format(crate::format::FormatCmd::PatternBar) => Cmd::Data(crate::data::DataCmd::PatternFill),
                c => c,
            })
            .filter(|&c| match c {
                Cmd::Undo => {
                    Self::act(&self.doc, &self.source, &self.rev, GridAction::Undo);
                    false
                }
                Cmd::Redo => {
                    Self::act(&self.doc, &self.source, &self.rev, GridAction::Redo);
                    false
                }
                Cmd::Repeat => {
                    match self.last_repeat.get() {
                        Some(c) => {
                            self.cmds.lock().unwrap().push(c);
                            let _ = self.take_cmds();
                        }
                        None => self.set_status("There's nothing to repeat yet."),
                    }
                    self.changed();
                    false
                }
                Cmd::Author(c) | Cmd::Data(crate::data::DataCmd::Author(c)) => {
                    self.authoring.run(self, c);
                    false
                }
                Cmd::Data(crate::data::DataCmd::CompareWith | crate::data::DataCmd::MergeCopies | crate::data::DataCmd::BrowseVersions | crate::data::DataCmd::PrintComments) => true,
                Cmd::Data(crate::data::DataCmd::TrackChanges) => {
                    self.start_tracking();
                    false
                }
                Cmd::Data(crate::data::DataCmd::ReviewTracked) => {
                    self.review_tracked();
                    false
                }
                Cmd::Tab(t) => {
                    self.tab_cmd(t);
                    false
                }
                Cmd::Data(crate::data::DataCmd::HideSheet) => {
                    let next = {
                        let mut d = self.doc.borrow_mut();
                        let s = d.sheet;
                        let n = d.wb.sheet_count() as u16;
                        d.status.clear();
                        d.run("Hide Sheet", vec![officina_grid::ops::GridOp::HideSheet { sheet: s, hidden: true }]);
                        if d.wb.sheet(s).sheet_hidden {
                            let name = d.wb.sheet_name(s);
                            d.status = format!("{name} hidden; Data ▸ Unhide {name} shows it again.");
                            (s + 1..n).chain((0..s).rev()).find(|&t| !d.wb.sheet(t).sheet_hidden)
                        } else {
                            if d.status.is_empty() {
                                d.status = "A workbook keeps at least one sheet showing.".into();
                            }
                            None
                        }
                    };
                    if let Some(t) = next {
                        self.show_sheet(t);
                    }
                    self.rev.set(self.rev.get().wrapping_add(1));
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::UnhideSheet(h)) => {
                    let shown = {
                        let mut d = self.doc.borrow_mut();
                        d.status.clear();
                        d.run("Unhide Sheet", vec![officina_grid::ops::GridOp::HideSheet { sheet: h, hidden: false }]);
                        (h as usize) < d.wb.sheet_count() && !d.wb.sheet(h).sheet_hidden
                    };
                    if shown {
                        self.show_sheet(h);
                        let name = { let d = self.doc.borrow(); d.wb.sheet_name(h) };
                        self.set_status(format!("{name} shows again."));
                    }
                    self.rev.set(self.rev.get().wrapping_add(1));
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::DuplicateSheet) => {
                    let res = crate::data::duplicate_sheet(&mut self.doc.borrow_mut());
                    match res {
                        Ok(t) => {
                            self.show_sheet(t);
                            let name = { let d = self.doc.borrow(); d.wb.sheet_name(t) };
                            self.set_status(format!("Copied to {name}."));
                        }
                        Err(why) => self.set_status(why),
                    }
                    self.rev.set(self.rev.get().wrapping_add(1));
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::CustomSort) => {
                    self.close_bars();
                    let g = self.grid.get_cloned();
                    let start = crate::data::custom_sort_start(&self.doc.borrow(), g.selection(), g.cursor);
                    let mut ed = TextEdit::new(&start);
                    ed.select_all();
                    self.sort_text.set(ed);
                    self.sorting.set(true);
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::GoalSeek) => {
                    self.close_bars();
                    let start = crate::data::goal_seek_start(&self.doc.borrow(), self.grid.get_cloned().cursor);
                    let mut ed = TextEdit::new(&start);
                    ed.select_all();
                    self.seek_text.set(ed);
                    self.seeking.set(true);
                    self.changed();
                    false
                }
                Cmd::Data(c @ (crate::data::DataCmd::AutoFitRows | crate::data::DataCmd::AutoFitCols)) => {
                    self.autofit(c == crate::data::DataCmd::AutoFitRows);
                    false
                }
                Cmd::Data(c @ (crate::data::DataCmd::TextToColumnsAt | crate::data::DataCmd::RemoveDuplicatesBy | crate::data::DataCmd::Iteration | crate::data::DataCmd::Subtotal | crate::data::DataCmd::AdvancedFilter | crate::data::DataCmd::Consolidate | crate::data::DataCmd::DataTable | crate::data::DataCmd::Scenarios | crate::data::DataCmd::Series | crate::data::DataCmd::EvaluateFormula | crate::data::DataCmd::Sparklines | crate::data::DataCmd::FillAcross | crate::data::DataCmd::CreateNames | crate::data::DataCmd::EditRanges | crate::data::DataCmd::DataForm | crate::data::DataCmd::QuickTotals | crate::data::DataCmd::GoToSpecial | crate::data::DataCmd::ForecastSheet | crate::data::DataCmd::DataAnalysis | crate::data::DataCmd::Solver | crate::data::DataCmd::ProtectSheet | crate::data::DataCmd::UnprotectSheet | crate::data::DataCmd::ProtectionOptions | crate::data::DataCmd::WorkbookPassword | crate::data::DataCmd::RangePassword | crate::data::DataCmd::UnlockRange | crate::data::DataCmd::SortLeftToRight | crate::data::DataCmd::Properties | crate::data::DataCmd::InsertSymbol | crate::data::DataCmd::FontSize | crate::data::DataCmd::FontName | crate::data::DataCmd::MoveOrCopy | crate::data::DataCmd::StandardWidth | crate::data::DataCmd::StandardHeight | crate::data::DataCmd::BordersBar | crate::data::DataCmd::PatternFill | crate::data::DataCmd::GridColor | crate::data::DataCmd::AutoCorrect | crate::data::DataCmd::CustomViews | crate::data::DataCmd::AltText | crate::data::DataCmd::FormatChart | crate::data::DataCmd::PivotTools | crate::data::DataCmd::Themes | crate::data::DataCmd::TableDesign | crate::data::DataCmd::Shapes | crate::data::DataCmd::Camera | crate::data::DataCmd::QuickAnalysis)) => {
                    let bare_workbook = c == crate::data::DataCmd::WorkbookPassword && self.doc.borrow().wb.structure_protected() && !crate::lock::workbook_needs_password(&self.doc.borrow());
                    if bare_workbook || (c == crate::data::DataCmd::UnprotectSheet && !crate::lock::needs_password(&self.doc.borrow())) {
                        // No password to ask for.
                        let r = if bare_workbook { crate::lock::protect_workbook(&mut self.doc.borrow_mut(), "") } else { crate::lock::unprotect(&mut self.doc.borrow_mut(), "") };
                        self.rev.set(self.rev.get().wrapping_add(1));
                        self.set_status(r.unwrap_or_else(|e| e));
                    } else {
                        self.close_bars();
                        let g = self.grid.get_cloned();
                        let text = crate::whatif::start(&self.doc.borrow(), g.selection(), g.cursor, c);
                        // A password is typed unseen.
                        let secret = matches!(c, crate::data::DataCmd::ProtectSheet | crate::data::DataCmd::UnprotectSheet | crate::data::DataCmd::WorkbookPassword | crate::data::DataCmd::RangePassword | crate::data::DataCmd::UnlockRange);
                        let mut ed = TextEdit::new(&text).secret(secret);
                        ed.select_all();
                        self.split_text.set(ed);
                        self.splitting.set(Some(c));
                    }
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::CheckAccessibility) => {
                    self.close_bars();
                    let r = crate::accessibility::begin(&mut self.doc.borrow_mut());
                    self.accessibility_step(r);
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::Spelling) => {
                    self.close_bars();
                    let cursor = self.grid.get_cloned().cursor;
                    let r = crate::spelling::begin(&mut self.doc.borrow_mut(), cursor);
                    self.spelling_step(r);
                    self.changed();
                    false
                }
                Cmd::Format(crate::format::FormatCmd::Angle) => {
                    self.close_bars();
                    let deg = { let d = self.doc.borrow(); let (r, c) = self.grid.get_cloned().cursor; d.wb.style(officina_grid::CellAddr::new(d.sheet, r, c)).rotation };
                    let mut ed = TextEdit::new(&if (-90..=90).contains(&deg) { deg.to_string() } else { "0".into() });
                    ed.select_all();
                    self.angle_text.set(ed);
                    self.angling.set(true);
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::DefineName) => {
                    self.renaming.set(false);
                    self.coloring.set(false);
                    self.close_comment_bar();
                    self.linking.set(None);
                    self.size_bar.set(None);
                    self.paste_bar.set(None);
                    self.going.set(false);
                    self.coding.set(false);
                    self.color_bar.set(None);
                    self.name_text.set(TextEdit::new(""));
                    self.name_rename.set(None);
                    self.naming.set(true);
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::AddSheet) => {
                    self.tab_cmd(crate::tabs::TabCmd::Add);
                    false
                }
                Cmd::Data(crate::data::DataCmd::RenameSheet) => {
                    self.tab_cmd(crate::tabs::TabCmd::Rename);
                    false
                }
                Cmd::Data(crate::data::DataCmd::Window(w)) => {
                    let said = self.window_cmd(w);
                    self.set_status(said);
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::TabColor) => {
                    self.tab_cmd(crate::tabs::TabCmd::Coloring);
                    false
                }
                Cmd::Data(crate::data::DataCmd::Comment) => {
                    self.tab_cmd(crate::tabs::TabCmd::Commenting);
                    false
                }
                Cmd::Data(crate::data::DataCmd::NewThread) => {
                    self.tab_cmd(crate::tabs::TabCmd::NewThread);
                    false
                }
                Cmd::Data(crate::data::DataCmd::Link) => {
                    self.tab_cmd(crate::tabs::TabCmd::Linking);
                    false
                }
                Cmd::Data(crate::data::DataCmd::GoTo) => {
                    self.tab_cmd(crate::tabs::TabCmd::GoTo);
                    false
                }
                Cmd::Data(crate::data::DataCmd::PasteSpecial) => {
                    self.size_bar.set(None);
                    self.renaming.set(false);
                    self.coloring.set(false);
                    self.close_comment_bar();
                    self.linking.set(None);
                    self.paste_bar.set(Some(officina_grid::clip::Special::of(officina_grid::clip::What::All)));
                    self.changed();
                    false
                }
                Cmd::Data(c @ (crate::data::DataCmd::RowHeight | crate::data::DataCmd::ColWidth)) => {
                    self.open_size_bar(c == crate::data::DataCmd::RowHeight);
                    false
                }
                Cmd::Data(crate::data::DataCmd::OpenLink) => {
                    let press = self.link_press.take();
                    self.open_link(press);
                    false
                }
                Cmd::Data(crate::data::DataCmd::DeleteSheet) => {
                    self.tab_cmd(crate::tabs::TabCmd::Delete);
                    false
                }
                Cmd::Data(crate::data::DataCmd::MoveSheetLeft) => {
                    self.tab_cmd(crate::tabs::TabCmd::MoveLeft);
                    false
                }
                Cmd::Data(crate::data::DataCmd::MoveSheetRight) => {
                    self.tab_cmd(crate::tabs::TabCmd::MoveRight);
                    false
                }
                Cmd::Review(c) => {
                    self.review_cmd(c);
                    false
                }
                Cmd::Data(crate::data::DataCmd::CondFormats) => {
                    self.open_cond();
                    false
                }
                Cmd::Cond(c) => {
                    self.cond_cmd(c);
                    false
                }
                Cmd::Data(crate::data::DataCmd::CircleInvalid) => {
                    let mut d = self.doc.borrow_mut();
                    d.circling = !d.circling;
                    d.status = if !d.circling {
                        String::new()
                    } else {
                        let s = d.sheet;
                        let (r, c) = d.wb.extent(s);
                        let n = d.wb.invalid_cells(&officina_grid::Rect { sheet: s, r0: 0, c0: 0, r1: r.saturating_sub(1), c1: c.saturating_sub(1) }, 100_000, 1 << 22).len();
                        match n {
                            0 => "No cell on this sheet breaks its rule.".into(),
                            1 => "1 cell breaks its rule; it is circled.".into(),
                            n => format!("{n} cells break their rules; they are circled."),
                        }
                    };
                    drop(d);
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::Validation) => {
                    self.open_valid();
                    false
                }
                Cmd::Valid(c) => {
                    self.valid_cmd(c);
                    false
                }
                Cmd::UseSelection => {
                    let text = crate::condfmt::rect_text(&{
                        let g = self.grid.get_cloned().selection();
                        officina_grid::Rect { sheet: self.doc.borrow().sheet, r0: g.r0, c0: g.c0, r1: g.r1, c1: g.c1 }
                    });
                    if self.valid.get_cloned().open {
                        self.valid_text[crate::validation::RANGE].set(TextEdit::new(&text));
                    } else if self.cond.get_cloned().editor.is_some() {
                        self.cond_range.set(TextEdit::new(&text));
                    }
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::PivotFields) => {
                    self.open_pivot_pane();
                    false
                }
                Cmd::Pivot(c) => {
                    self.pivot_cmd(c);
                    false
                }
                Cmd::Data(c @ (crate::data::DataCmd::ErrorChecking | crate::data::DataCmd::TraceError)) => {
                    self.audit(c == crate::data::DataCmd::TraceError);
                    false
                }
                Cmd::Data(c @ (crate::data::DataCmd::NextComment | crate::data::DataCmd::PrevComment)) => {
                    let at = self.grid.get_cloned().cursor;
                    let found = {
                        let d = self.doc.borrow();
                        crate::data::next_comment(&d.wb, d.sheet, at, c == crate::data::DataCmd::PrevComment).map(|to| {
                            let all = d.wb.comments(d.sheet);
                            let place = all.range(..to).count() + 1;
                            let say = all.get(&to).map(|k| {
                                let first: String = k.text.lines().next().unwrap_or("").chars().take(80).collect();
                                let who = if k.author.is_empty() { String::new() } else { format!("{}: ", k.author) };
                                format!("{} ({place} of {}): {who}{first}", range_name(CellRange { r0: to.0, c0: to.1, r1: to.0, c1: to.1 }), all.len())
                            }).unwrap_or_default();
                            (to, say)
                        })
                    };
                    match found {
                        Some((to, say)) => {
                            self.show_cell(to.0, to.1);
                            let mut g = self.grid.get_cloned();
                            g.anchor = to;
                            g.cursor = to;
                            self.grid.set(g);
                            self.set_status(say);
                        }
                        None => self.set_status("This sheet has no comments."),
                    }
                    self.changed();
                    false
                }
                Cmd::Data(c @ (crate::data::DataCmd::Precedents | crate::data::DataCmd::Dependents)) => {
                    self.trace(c == crate::data::DataCmd::Precedents);
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::InsertFunction) => {
                    self.formula_list(ListKind::Function);
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::PasteName) => {
                    self.formula_list(ListKind::Name);
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::ChooseFromList) => {
                    self.choose_from_list();
                    self.changed();
                    false
                }
                Cmd::ListPick(k) => {
                    self.list_pick(k);
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::CustomLists) => {
                    self.lists_open.set(true);
                    self.changed();
                    false
                }
                Cmd::ListsForget(i) => {
                    if let Err(e) = crate::lists::forget(i) {
                        self.doc.borrow_mut().status = e;
                    }
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::NameManager) => {
                    self.lists_open.set(false);
                    self.names_open.set(true);
                    self.changed();
                    false
                }
                Cmd::Names(crate::data::NamesCmd::Rename(i)) => {
                    let name = crate::data::name_rows(&self.doc.borrow().wb).get(i).map(|r| r.name.clone());
                    if let Some(name) = name {
                        let mut ed = TextEdit::new(&name);
                        ed.select_all();
                        self.name_text.set(ed);
                        self.name_rename.set(Some(i));
                        self.name_refers.set(false);
                        self.naming.set(true);
                    }
                    self.changed();
                    false
                }
                Cmd::Names(crate::data::NamesCmd::Edit(i)) => {
                    let refers = crate::data::name_rows(&self.doc.borrow().wb).get(i).map(|r| r.refers.clone());
                    if let Some(refers) = refers {
                        let mut ed = TextEdit::new(&format!("={}", refers.trim_start_matches('=')));
                        ed.select_all();
                        self.name_text.set(ed);
                        self.name_rename.set(Some(i));
                        self.name_refers.set(true);
                        self.naming.set(true);
                    }
                    self.changed();
                    false
                }
                Cmd::Names(crate::data::NamesCmd::Close) => {
                    self.names_open.set(false);
                    self.changed();
                    false
                }
                Cmd::Names(crate::data::NamesCmd::Delete(i)) => {
                    let res = crate::data::delete_name(&mut self.doc.borrow_mut(), i);
                    match res {
                        Ok(m) | Err(m) => self.set_status(m),
                    }
                    self.rev.set(self.rev.get().wrapping_add(1));
                    self.changed();
                    false
                }
                Cmd::Names(crate::data::NamesCmd::Go(i)) => {
                    let place = { let d = self.doc.borrow(); crate::data::name_place(&d.wb, d.sheet, i) };
                    match place {
                        Ok((sheet, r)) => {
                            self.show_sheet(sheet);
                            self.show_cell(r.r0, r.c0);
                            let mut g = self.grid.get_cloned();
                            g.anchor = (r.r0, r.c0);
                            g.cursor = (r.r1, r.c1);
                            self.grid.set(g);
                        }
                        Err(why) => self.set_status(why),
                    }
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::WatchWindow) => {
                    self.lists_open.set(false);
                    self.names_open.set(false);
                    self.stats_open.set(false);
                    self.watch_open.set(true);
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::WorkbookStats) => {
                    self.lists_open.set(false);
                    self.names_open.set(false);
                    self.watch_open.set(false);
                    self.stats_open.set(true);
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::InspectDocument) => {
                    self.lists_open.set(false);
                    self.names_open.set(false);
                    self.watch_open.set(false);
                    self.stats_open.set(false);
                    self.inspect_open.set(true);
                    self.changed();
                    false
                }
                Cmd::InspectClose => {
                    self.inspect_open.set(false);
                    self.changed();
                    false
                }
                Cmd::InspectRemove(f) => {
                    let res = crate::checks::remove(&mut self.doc.borrow_mut(), f);
                    match res {
                        Ok(m) | Err(m) => self.set_status(m),
                    }
                    self.rev.set(self.rev.get().wrapping_add(1));
                    self.changed();
                    false
                }
                Cmd::StatsClose => {
                    self.stats_open.set(false);
                    self.changed();
                    false
                }
                Cmd::Watch(w) => {
                    use crate::formulas::WatchCmd;
                    match w {
                        WatchCmd::Close => self.watch_open.set(false),
                        WatchCmd::Add => {
                            let sel = self.grid.get_cloned().selection();
                            let res = crate::formulas::add_watches(&mut self.doc.borrow_mut(), sel);
                            match res {
                                Ok(m) | Err(m) => self.set_status(m),
                            }
                            self.rev.set(self.rev.get().wrapping_add(1));
                        }
                        WatchCmd::Delete(i) => {
                            let res = crate::formulas::delete_watch(&mut self.doc.borrow_mut(), i);
                            match res {
                                Ok(m) | Err(m) => self.set_status(m),
                            }
                            self.rev.set(self.rev.get().wrapping_add(1));
                        }
                        WatchCmd::Go(i) => {
                            let at = crate::formulas::watch_rows(&self.doc.borrow().wb).get(i).map(|r| (r.sheet, r.row, r.col));
                            if let Some((sheet, row, col)) = at {
                                self.show_sheet(sheet);
                                self.show_cell(row, col);
                                let mut g = self.grid.get_cloned();
                                g.anchor = (row, col);
                                g.cursor = (row, col);
                                self.grid.set(g);
                            }
                        }
                    }
                    self.changed();
                    false
                }
                Cmd::ListsClose => {
                    self.lists_open.set(false);
                    self.changed();
                    false
                }
                Cmd::ListCancel => {
                    self.list.set(ListPanel::default());
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::ChooseValues) => {
                    self.choose_values(self.grid.get_cloned().cursor.1);
                    false
                }
                Cmd::FilterToggle(i) => {
                    let mut p = self.filter.get_cloned();
                    if let Some(o) = p.on.get_mut(i) {
                        *o = !*o;
                        self.filter.set(p);
                    }
                    self.changed();
                    false
                }
                Cmd::FilterAll(on) => {
                    let mut p = self.filter.get_cloned();
                    for i in p.shown(self.filter_search.get_cloned().text()) {
                        p.on[i] = on;
                    }
                    self.filter.set(p);
                    self.changed();
                    false
                }
                Cmd::SlicerPress(k) => {
                    if let Some((i, sl, b)) = crate::source::slicer_key(k) {
                        let res = {
                            let mut d = self.doc.borrow_mut();
                            let press = match d.wb.pivots().get(i).and_then(|p| p.slicers.get(sl).map(|s| (p, s))) {
                                _ if b == crate::source::SLICER_CLEAR => Some(crate::pivottools::Press::Clear),
                                Some((p, s)) => crate::pivottools::buttons(&d.wb, p, s).get(b as usize).map(|x| x.press.clone()),
                                None => None,
                            };
                            match press {
                                Some(press) => crate::pivottools::press(&mut d, i, sl, &press),
                                None => Ok(()),
                            }
                        };
                        if let Err(e) = res {
                            self.set_status(e);
                        }
                        self.changed();
                    }
                    false
                }
                Cmd::FilterOpen(row, col) => {
                    self.choose_values_at(row, col);
                    self.changed();
                    false
                }
                Cmd::FilterCond2(k) => {
                    let mut p = self.filter.get_cloned();
                    if k == 0 || crate::data::filter_cond_joins(k) {
                        p.cond2 = k;
                        self.filter.set(p);
                    }
                    self.changed();
                    false
                }
                Cmd::FilterColor(i) => {
                    if let Some(&c) = self.filter.get_cloned().colors.get(i) {
                        self.filter_a.set(TextEdit::new(&crate::data::color_text(c)));
                    }
                    self.changed();
                    false
                }
                Cmd::FilterDate(i) => {
                    if let Some((_, n)) = crate::data::DATE_RULES.get(i) {
                        self.filter_a.set(TextEdit::new(n));
                    }
                    self.changed();
                    false
                }
                Cmd::FilterJoin(or) => {
                    let mut p = self.filter.get_cloned();
                    p.or = or;
                    self.filter.set(p);
                    self.changed();
                    false
                }
                Cmd::FilterCond(i) => {
                    let mut p = self.filter.get_cloned();
                    if i < crate::data::FILTER_CONDS.len() {
                        let fill = i == crate::data::FILL_COND;
                        if fill || i == crate::data::FONT_COND {
                            p.colors = crate::data::column_colors(&self.doc.borrow(), p.row, p.col, fill);
                            // Start from the first colour that isn't the plain one.
                            let pick = p.colors.iter().find(|c| c.is_some()).or(p.colors.first()).copied();
                            self.filter_a.set(TextEdit::new(&pick.map(crate::data::color_text).unwrap_or_default()));
                        }
                        p.cond = i;
                        self.filter.set(p);
                    }
                    self.changed();
                    false
                }
                Cmd::FilterApply => {
                    self.apply_values();
                    false
                }
                Cmd::CloseCancel => {
                    self.closing.set(false);
                    self.changed();
                    false
                }
                Cmd::CloseSave | Cmd::CloseDiscard => {
                    self.closing.set(false);
                    self.changed();
                    true
                }
                Cmd::Data(crate::data::DataCmd::FormatPainter) => {
                    self.painter_on();
                    self.changed();
                    false
                }
                Cmd::Selected => {
                    if self.painter.borrow().is_some() {
                        self.paint();
                        self.changed();
                    }
                    false
                }
                Cmd::Zoom(p) => {
                    self.set_zoom(p);
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::ZoomIn) => {
                    self.set_zoom(self.zoom_percent().saturating_add(ZOOM_STEP) / ZOOM_STEP * ZOOM_STEP);
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::ZoomOut) => {
                    self.set_zoom(self.zoom_percent().saturating_sub(1) / ZOOM_STEP * ZOOM_STEP);
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::Zoom100) => {
                    self.set_zoom(100);
                    self.changed();
                    false
                }
                Cmd::Data(crate::data::DataCmd::ZoomSelection) => {
                    self.zoom_to_selection();
                    self.changed();
                    false
                }
                Cmd::PainterOff => {
                    *self.painter.borrow_mut() = None;
                    self.set_status("Format Painter is off.");
                    self.changed();
                    false
                }
                Cmd::StatsMenu => {
                    self.stats_menu.set(MenuState::opened(None));
                    self.changed();
                    false
                }
                Cmd::StatsToggle(i) => {
                    self.stats_shown.set(self.stats_shown.get() ^ (1 << i.min(5)));
                    self.changed();
                    false
                }
                Cmd::FillOptions => {
                    self.fill_menu.set(MenuState::opened(None));
                    self.changed();
                    false
                }
                Cmd::FilterCancel => {
                    self.filter.set(FilterPanel::default());
                    self.changed();
                    false
                }
                Cmd::Format(crate::format::FormatCmd::Colors(fill)) => {
                    self.renaming.set(false);
                    self.coloring.set(false);
                    self.close_comment_bar();
                    self.linking.set(None);
                    self.size_bar.set(None);
                    self.paste_bar.set(None);
                    self.going.set(false);
                    self.color_bar.set(Some(fill));
                    self.changed();
                    false
                }
                Cmd::Format(crate::format::FormatCmd::Custom) => {
                    self.naming.set(false);
                    self.renaming.set(false);
                    self.coloring.set(false);
                    self.close_comment_bar();
                    self.linking.set(None);
                    self.size_bar.set(None);
                    self.paste_bar.set(None);
                    self.going.set(false);
                    self.color_bar.set(None);
                    let code = {
                        let d = self.doc.borrow();
                        let (r, c) = self.grid.get_cloned().cursor;
                        d.wb.style(officina_grid::CellAddr::new(d.sheet, r, c)).num_fmt.to_string()
                    };
                    let mut ed = TextEdit::new(&code);
                    ed.select_all();
                    self.code_text.set(ed);
                    self.coding.set(true);
                    self.changed();
                    false
                }
                Cmd::Format(f) => {
                    if matches!(f, crate::format::FormatCmd::Color(..)) {
                        self.color_bar.set(None);
                    }
                    if crate::format::repeatable(f) {
                        self.last_repeat.set(Some(c));
                    }
                    let g = self.grid.get_cloned();
                    let sel = g.selection();
                    crate::format::run(&mut self.doc.borrow_mut(), sel, f);
                    if matches!(f, crate::format::FormatCmd::Larger | crate::format::FormatCmd::Smaller) {
                        // Rows nobody sized follow the text's new size, as
                        // part of the same step.
                        let (er, _) = { let d = self.doc.borrow(); d.wb.extent(d.sheet) };
                        let last = sel.r1.min(er.saturating_sub(1)).min(sel.r0.saturating_add(MAX_FIT_ROWS - 1));
                        if er > 0 && sel.r0 <= last {
                            for row in sel.r0..=last {
                                let h = self.source.fit_height(row);
                                self.doc.borrow_mut().grow_row(row, h);
                            }
                        }
                    }
                    self.rev.set(self.rev.get().wrapping_add(1));
                    self.changed();
                    false
                }
                Cmd::ColorHex => {
                    let Some(fill) = self.color_bar.get() else { return false };
                    let typed = self.hex_text.get_cloned().text().to_string();
                    match crate::format::parse_hex(&typed) {
                        Some(rgb) => {
                            self.hex_text.set(TextEdit::new(""));
                            self.color_bar.set(None);
                            let sel = self.grid.get_cloned().selection();
                            crate::format::run(&mut self.doc.borrow_mut(), sel, crate::format::FormatCmd::Color(fill, Some(rgb)));
                            self.last_repeat.set(Some(Cmd::Format(crate::format::FormatCmd::Color(fill, Some(rgb)))));
                            self.rev.set(self.rev.get().wrapping_add(1));
                        }
                        None => self.set_status(format!("Type a colour as #RRGGBB, such as #1F77B4; {:?} isn't one.", typed.trim())),
                    }
                    self.changed();
                    false
                }
                Cmd::ColorBarClose => {
                    self.color_bar.set(None);
                    self.changed();
                    false
                }
                Cmd::Data(dc) => {
                    let g = self.grid.get_cloned();
                    {
                        // The row and column at the top left of the view.
                        use pergola::widgets::GridSource as _;
                        let st = self.authoring.active_scroll(self).get();
                        let top = (self.source.row_at(st.physics.y), self.source.col_at(st.physics_x.y));
                        self.doc.borrow_mut().view_top = top;
                    }
                    crate::data::run(&mut self.doc.borrow_mut(), g.selection(), g.cursor, dc);
                    if crate::data::repeatable(dc) {
                        self.last_repeat.set(Some(c));
                    }
                    self.rev.set(self.rev.get().wrapping_add(1));
                    false
                }
                Cmd::ChartKind(k) => {
                    let k = ChartKind::ALL[k.min(ChartKind::ALL.len() - 1)];
                    self.change_chart("Chart Type", |c| {
                        if c.kind != k {
                            c.kind = k;
                            for series in &mut c.series {
                                if !series.kind.is_some_and(|kind| authoring::combo_kind(k) && authoring::combo_kind(kind) && kind != k) {
                                    series.kind = None;
                                }
                            }
                        }
                    });
                    self.changed();
                    false
                }
                Cmd::ChartLegend(i) => {
                    let p = i.checked_sub(1).map(|i| LEGENDS[i.min(LEGENDS.len() - 1)].1);
                    self.change_chart("Chart Legend", |c| c.legend = p);
                    self.changed();
                    false
                }
                Cmd::ChartGroup(i) => {
                    let g = [Grouping::Standard, Grouping::Stacked, Grouping::Percent][i.min(2)];
                    if g != Grouping::Standard && self.picked_chart().is_some_and(|i| {
                        let d = self.doc.borrow();
                        let c = &d.wb.charts()[i];
                        c.series.iter().any(|s| s.kind.is_some_and(|kind| kind != c.kind))
                    }) {
                        self.set_status("Combo series use side-by-side grouping.");
                    } else {
                        self.change_chart("Chart Stacking", |c| c.grouping = g);
                    }
                    self.changed();
                    false
                }
                Cmd::ChartTitle => {
                    let t = self.chart_title.get_cloned().text().trim().chars().take(officina_grid::charts::MAX_TITLE).collect::<String>();
                    self.change_chart("Chart Title", |c| c.title = (!t.is_empty()).then(|| ChartText::Lit(t.as_str().into())));
                    self.changed();
                    false
                }
                Cmd::ChartDelete => {
                    if let Some(i) = self.picked_chart() {
                        Self::act(&self.doc, &self.source, &self.rev, GridAction::DeleteFloat(i as u64));
                    }
                    let mut g = self.grid.get_cloned();
                    g.picked = None;
                    self.grid.set(g);
                    false
                }
                Cmd::ChartDone => {
                    let mut g = self.grid.get_cloned();
                    g.picked = None;
                    self.grid.set(g);
                    self.changed();
                    false
                }
                Cmd::PasswordOpen => {
                    let protected = self.doc.borrow().protection.is_some();
                    self.ask_password(if protected { "New password (empty removes it)" } else { "Password to protect this sheet" }, true);
                    false
                }
                Cmd::PasswordClose => {
                    self.password.set(PasswordBar::default());
                    self.password_text.set(TextEdit::new("").secret(true));
                    self.changed();
                    true
                }
                Cmd::RemoveMacros => {
                    let mut d = self.doc.borrow_mut();
                    d.remove_macros();
                    d.status = "Macros removed. The file keeps them until you save it.".into();
                    drop(d);
                    self.rev.set(self.rev.get().wrapping_add(1));
                    false
                }
                Cmd::TogglePalette => {
                    self.chrome.palette.toggle();
                    self.changed();
                    false
                }
                Cmd::ToggleRibbon => {
                    self.chrome.ribbon.toggle_collapsed();
                    self.changed();
                    false
                }
                Cmd::ToggleInspector => {
                    self.chrome.inspector.toggle();
                    self.changed();
                    false
                }
                Cmd::ToggleFormulaBar => {
                    let next = !self.chrome.show_formula_bar.get();
                    self.chrome.show_formula_bar.set(next);
                    if !next {
                        self.chrome.formula_editing.set(false);
                    }
                    self.changed();
                    false
                }
                Cmd::FontFamily(idx) => {
                    if let Some(&fam) = crate::chrome::FONT_FAMILIES.get(idx) {
                        let sel = self.grid.get_cloned().selection();
                        let res = crate::sheetbars::font_name(&mut self.doc.borrow_mut(), sel, fam);
                        match res {
                            Ok(msg) | Err(msg) => self.set_status(msg),
                        }
                        self.rev.set(self.rev.get().wrapping_add(1));
                        self.changed();
                    }
                    false
                }
                Cmd::FontSizePt(pt) => {
                    let sel = self.grid.get_cloned().selection();
                    let res = crate::sheetbars::font_size(&mut self.doc.borrow_mut(), sel, &pt.to_string());
                    match res {
                        Ok(msg) | Err(msg) => self.set_status(msg),
                    }
                    let (er, _) = { let d = self.doc.borrow(); d.wb.extent(d.sheet) };
                    let last = sel.r1.min(er.saturating_sub(1)).min(sel.r0.saturating_add(MAX_FIT_ROWS - 1));
                    if er > 0 && sel.r0 <= last {
                        for row in sel.r0..=last {
                            let h = self.source.fit_height(row);
                            self.doc.borrow_mut().grow_row(row, h);
                        }
                    }
                    self.rev.set(self.rev.get().wrapping_add(1));
                    self.changed();
                    false
                }
                Cmd::BorderPreset(preset) => {
                    let kind = crate::chrome::border_preset_to_kind(preset);
                    let sel = self.grid.get_cloned().selection();
                    crate::format::run(&mut self.doc.borrow_mut(), sel, crate::format::FormatCmd::Borders(kind));
                    self.last_repeat.set(Some(Cmd::Format(crate::format::FormatCmd::Borders(kind))));
                    self.rev.set(self.rev.get().wrapping_add(1));
                    self.changed();
                    false
                }
                Cmd::AutoAgg(idx) => {
                    let func = crate::chrome::AUTO_AGG_FUNCS.get(idx as usize).copied().unwrap_or("SUM");
                    let sel = self.grid.get_cloned().selection();
                    let res = crate::data::auto_aggregate(&mut self.doc.borrow_mut(), sel, func);
                    match res {
                        Ok(msg) | Err(msg) => self.set_status(msg),
                    }
                    self.rev.set(self.rev.get().wrapping_add(1));
                    self.changed();
                    false
                }
                Cmd::CondPreset(kind, choice) => {
                    let sel = self.grid.get_cloned().selection();
                    let range = range_name(sel);
                    let ed = crate::condfmt::Editor { kind, choice, ..Default::default() };
                    let res = crate::condfmt::save(&mut self.doc.borrow_mut(), &ed, &range, "", "");
                    match res {
                        Ok(()) => self.set_status("Conditional format applied."),
                        Err(e) => self.set_status(e),
                    }
                    self.rev.set(self.rev.get().wrapping_add(1));
                    self.changed();
                    false
                }
                Cmd::SparkPreset(idx) => {
                    let kind_kw = match idx {
                        1 => "column",
                        2 => "winloss",
                        _ => "line",
                    };
                    let sel = self.grid.get_cloned().selection();
                    let start = crate::sparkbar::start(&self.doc.borrow(), sel);
                    let rest = start
                        .split_once(' ')
                        .map(|(_, r)| r.trim())
                        .unwrap_or("");
                    let typed = if rest.is_empty() {
                        format!("{kind_kw} ")
                    } else {
                        format!("{kind_kw} {rest}")
                    };
                    match crate::sparkbar::run(&mut self.doc.borrow_mut(), sel, &typed) {
                        Ok(msg) => self.set_status(msg),
                        Err(_) => {
                            // Fall back to opening the sparkline editor bar pre-populated.
                            self.close_bars();
                            let mut ed = TextEdit::new(&typed);
                            ed.select_all();
                            self.split_text.set(ed);
                            self.splitting.set(Some(crate::data::DataCmd::Sparklines));
                        }
                    }
                    self.rev.set(self.rev.get().wrapping_add(1));
                    self.changed();
                    false
                }
                Cmd::NameBoxGo => {
                    let typed = self.chrome.name_box_text.get_cloned().text().to_string();
                    let place = {
                        let d = self.doc.borrow();
                        crate::data::go_to_place(&d.wb, d.sheet, &typed)
                    };
                    match place {
                        Ok((sheet, r)) => {
                            self.show_sheet(sheet);
                            self.show_cell(r.r0, r.c0);
                            let mut g = self.grid.get_cloned();
                            g.anchor = (r.r0, r.c0);
                            g.cursor = (r.r1, r.c1);
                            self.grid.set(g);
                            self.chrome.name_box_synced.set(None);
                        }
                        Err(why) => {
                            self.set_status(why);
                            self.chrome.name_box_synced.set(None);
                        }
                    }
                    self.changed();
                    false
                }
                Cmd::FormulaStartEdit => {
                    let g = self.grid.get_cloned();
                    let (cr, cc) = g.cursor;
                    let text = match &g.edit {
                        Some(e) => e.text().to_string(),
                        None => pergola::widgets::GridSource::edit_text(&*self.source, cr, cc),
                    };
                    let mut ed = TextEdit::new(&text);
                    ed.set_caret(text.len(), false);
                    self.chrome.formula_text.set(ed);
                    self.chrome.formula_editing.set(true);
                    self.changed();
                    false
                }
                Cmd::FormulaCommit => {
                    let mut g = self.grid.get_cloned();
                    let text = if self.chrome.formula_editing.get() {
                        self.chrome.formula_editing.set(false);
                        g.edit = None;
                        Some(self.chrome.formula_text.get_cloned().text().to_string())
                    } else {
                        g.edit.take().map(|e| e.text().to_string())
                    };
                    self.grid.set(g);
                    if let Some(t) = text {
                        let (r, c) = self.grid.get_cloned().cursor;
                        Self::act(&self.doc, &self.source, &self.rev, GridAction::Commit { row: r, col: c, text: t });
                    }
                    self.changed();
                    false
                }
                Cmd::FormulaCancel => {
                    self.chrome.formula_editing.set(false);
                    let mut g = self.grid.get_cloned();
                    g.edit = None;
                    self.grid.set(g);
                    self.changed();
                    false
                }
                _ => true,
            })
            .collect()
    }
}

/// The link bar's text as a link: `#Sheet2!B4`, or `Sheet2!B4` / `B4` naming
/// a place in the workbook; else an address, `https://` put in front of a
/// bare host. Empty: no link. Err: why it can't be one.
fn link_from_bar(wb: &officina_grid::Workbook, own: u16, s: &str) -> Result<Option<officina_grid::links::Link>, String> {
    use officina_grid::links::Link;
    let t = s.trim();
    if t.is_empty() {
        return Ok(None);
    }
    if t.starts_with('#') {
        let l = Link::new(t).ok_or_else(String::new)?;
        return match l.place(wb, own) {
            Some(_) => Ok(Some(l)),
            None => Err(format!("There's no {} in this workbook.", &t[1..])),
        };
    }
    if let Some(l) = Link::new(&format!("#{t}")).filter(|_| !t.contains(':') || t.contains('!')).filter(|l| l.place(wb, own).is_some()) {
        return Ok(Some(l));
    }
    let scheme = t.split_once(':').map(|(a, _)| a).filter(|a| !a.is_empty() && a.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)));
    if scheme.is_some() {
        return Ok(Link::new(t));
    }
    if t.contains('@') && !t.contains('/') {
        return Ok(Link::new(&format!("mailto:{t}")));
    }
    if t.contains('.') && !t.contains(char::is_whitespace) {
        return Ok(Link::new(&format!("https://{t}")));
    }
    Err(format!("“{t}” isn't an address or a place in this workbook."))
}

/// `u` short enough for the status line.
fn short_url(u: &str) -> String {
    if u.chars().count() > 60 {
        format!("{}…", u.chars().take(59).collect::<String>())
    } else {
        u.to_string()
    }
}

/// Who new comments are by: `$USER`, else "Me" (as Write writes them).
pub(crate) fn comment_author() -> String {
    std::env::var("USER").ok().filter(|u| !u.trim().is_empty()).unwrap_or_else(|| "Me".into())
}


/// `text` cut with an ellipsis to fit `room` px in `style`, whole when it fits.
fn fit_text(text: &str, room: f32, style: &pergola::node::TextStyle) -> String {
    if Node::measure_text(text, style).w <= room {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let s: String = chars[..mid].iter().collect::<String>() + "…";
        if Node::measure_text(&s, style).w <= room { lo = mid } else { hi = mid - 1 }
    }
    if lo == 0 {
        return String::new();
    }
    chars[..lo].iter().collect::<String>().trim_end().to_string() + "…"
}

#[cfg(test)]
mod tests {
    use super::*;
    use pergola::app::App;
    use pergola::event::{Event, Key, KeyEventKind, Modifiers};
    use pergola::geom::Point;

    #[test]
    fn data_menu_paints_the_highlight_on_the_arrow_press() {
        use pergola::node::NodeDelta;

        let dirty = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let rev = Mutable::with_dirty(0, dirty.clone());
        let sheets = Sheets::new(Doc::new("Book"), rev.sibling(ScrollState::default()),
            rev.sibling(GridState::default()), rev.sibling(Ui::default()), rev, (1280.0, 720.0));
        let mut app = App::new_with_flag(sheets.clone(), dirty);
        app.set_popups(true);
        app.tick();
        let label = |app: &App<Sheets>, name: &str| app.tree().iter().find_map(|(id, n)| match n {
            Node::Text { rect, content, .. } if content == name => Some((id, *rect)),
            _ => None,
        }).expect("visible label");
        // Switch to the Review tab, then open its Compare menu and arrow through items.
        let (_, rev_tab) = label(&app, "Review");
        let at = Point::new(rev_tab.x() + rev_tab.w() / 2.0, rev_tab.y() + rev_tab.h() / 2.0);
        app.handle_event(Event::PointerDown { at });
        app.handle_event(Event::PointerUp { at });
        app.tick();
        let (_, button) = label(&app, "Compare");
        let at = Point::new(button.x() + button.w() / 2.0, button.y() + button.h() / 2.0);
        app.handle_event(Event::PointerDown { at });
        app.tick();
        app.handle_event(Event::PointerUp { at });
        app.tick();
        assert!(sheets.chrome.compare_menu.get().open);
        let selection = pergola::theme::Semantic::LIGHT.selection_bg();
        for (index, name) in ["Compare with…", "Merge Copies…"].iter().enumerate() {
            assert!(app.tick().is_empty(), "menu must be idle before the arrow");
            let row = app.tree().parent_of(label(&app, name).0).unwrap();
            app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Down,
                modifiers: Modifiers::default(), chars: String::new() });
            assert_eq!(sheets.chrome.compare_menu.get().highlight, Some(index));
            assert!(app.tick().iter().any(|d| matches!(d,
                NodeDelta::Changed { id, node: Node::Rect { fill, .. }, .. }
                    if *id == row && *fill == selection)), "missing highlight frame for {name}");
        }
    }

    #[test]
    fn import_notes_can_be_read_in_order_and_reset_on_open() {
        let mut doc = Doc::new("Report.xlsx");
        doc.notes = vec!["First notice".into(), "Second notice".into()];
        doc.status = "Opened with two notes.".into();
        let sheets = Sheets::new(doc, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::new(0), (640.0, 440.0));
        let mut app = App::new(sheets.clone());
        app.tick();
        let hit = |app: &App<Sheets>, label: &str| {
            app.tree().iter().find_map(|(_, node)| match node {
                Node::Text { content, rect, .. } if content == label => Some(Point::new(rect.x() + rect.w() / 2.0, rect.y() + rect.h() / 2.0)),
                _ => None,
            })
        };
        let click = |app: &mut App<Sheets>, label| {
            let at = hit(app, label).expect("visible control");
            app.handle_event(Event::PointerDown { at });
            app.handle_event(Event::PointerUp { at });
            app.tick();
        };
        click(&mut app, "Import Notes");
        assert!(hit(&app, "First notice").is_some());
        assert!(hit(&app, "Second notice").is_none());
        click(&mut app, "Next");
        assert!(hit(&app, "Second notice").is_some());
        click(&mut app, "Previous");
        assert!(hit(&app, "First notice").is_some());
        click(&mut app, "Close");
        assert!(hit(&app, "First notice").is_none());
        click(&mut app, "Import Notes");
        sheets.replace(Doc::new("Clean.osheet"));
        app.tick();
        assert!(hit(&app, "Import Notes").is_none());
        assert!(hit(&app, "First notice").is_none());
    }

    #[test]
    fn macro_notice_fits_beside_save_status_in_a_narrow_window() {
        use officina_grid::macros::{MacroFamily, MacroPart, Macros};

        let mut doc = Doc::new("A long workbook name that fills the whole Sheets toolbar.xlsm");
        doc.wb.set_macros(Macros {
            family: MacroFamily::Ooxml,
            parts: vec![MacroPart {
                path: "xl/vbaProject.bin".into(),
                media_type: "application/vnd.ms-office.vbaProject".into(),
                data: vec![1].into(),
            }],
            workbook_code: None,
            sheet_codes: Vec::new(),
        }).unwrap();
        doc.status = "Saved workbook.".into();
        let sheets = Sheets::new(doc, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::new(0), (640.0, 440.0));
        let mut app = App::new(sheets);
        app.tick();
        let (notice, style) = app.tree().iter().find_map(|(_, node)| match node {
            Node::Text { content, rect, style } if content == "Macros are inactive" => Some((*rect, style)),
            _ => None,
        }).expect("visible macro notice");
        assert!(notice.x() >= 0.0 && notice.x() + notice.w() <= 640.0 && notice.y() >= 440.0 - STATUS_H);
        assert!(notice.w() >= Node::measure_text("Macros are inactive", style).w);
        assert!(app.tree().iter().any(|(_, node)| matches!(node, Node::Text { content, rect, .. }
            if content == "Saved workbook." && rect.x() + rect.w() < notice.x())));
    }

    #[test]
    fn reopened_axis_ids_merge_multiple_blank_shifts_and_flag_conflicts() {
        use officina_grid::{compare::{CellSnapshot, Change}, shift::{shift_op, Axis}, Value};

        let shift = |doc: &mut Doc, axis, at, by| {
            let op = shift_op(&doc.wb, 0, axis, at, by).unwrap();
            doc.run("Shift", vec![op]);
        };
        let mut seed = Doc::new("base");
        shift(&mut seed, Axis::Rows, 20, 1);
        let saved = seed.stored_native().unwrap();
        let open = || Doc::from_native("base.osheet", &saved).unwrap();
        let reopen = |doc: &Doc| Doc::from_native("branch.osheet", &doc.stored_native().unwrap()).unwrap();
        let base = open().wb;
        let make_app = |doc| Sheets::new(doc, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));

        let mut ours = open();
        shift(&mut ours, Axis::Rows, 2, 2);
        shift(&mut ours, Axis::Rows, 7, -1);
        assert!(ours.type_into(3, 3, "51"));
        let ours = reopen(&ours);
        let prior = CellSnapshot::capture(&ours.wb);
        let mut incoming = open();
        shift(&mut incoming, Axis::Cols, 1, 2);
        shift(&mut incoming, Axis::Cols, 7, -1);
        shift(&mut incoming, Axis::Rows, 8, 1);
        shift(&mut incoming, Axis::Rows, 12, -1);
        assert!(incoming.type_into(8, 1, "88"));
        let incoming = reopen(&incoming);

        let sheets = make_app(ours);
        sheets.merge_copies("incoming.osheet", &base, reopen(&incoming).wb);
        assert!(sheets.review.get_cloned().changes.is_empty());
        let merged = reopen(&sheets.doc.borrow());
        assert_eq!(merged.wb.value(0, 3, 5), Value::num(51.0));
        assert_eq!(merged.wb.value(0, 9, 1), Value::num(88.0));
        assert!(sheets.doc.borrow_mut().undo());
        assert_eq!(CellSnapshot::capture(&sheets.doc.borrow().wb), prior);
        assert!(sheets.doc.borrow_mut().redo());
        assert_eq!(CellSnapshot::capture(&sheets.doc.borrow().wb), CellSnapshot::capture(&merged.wb));

        // The imported IDs match on a second merge, so no axis is inserted twice.
        let sheets = make_app(merged);
        let before = CellSnapshot::capture(&sheets.doc.borrow().wb);
        sheets.merge_copies("incoming.osheet", &base, incoming.wb);
        assert!(sheets.review.get_cloned().changes.is_empty());
        assert_eq!(CellSnapshot::capture(&sheets.doc.borrow().wb), before);

        let mut ours = open();
        assert!(ours.type_into(5, 3, "30"));
        let mut incoming = open();
        shift(&mut incoming, Axis::Rows, 5, -1);
        let sheets = make_app(reopen(&ours));
        sheets.merge_copies("incoming.osheet", &base, reopen(&incoming).wb);
        assert!(matches!(sheets.review.get_cloned().changes.as_slice(),
            [Change::StructuralConflict { axis: Axis::Rows, at: 5, .. }]));
        sheets.review_cmd(crate::review::ReviewCmd::Pick(0));
        let (tree, _) = pergola::view::render(&sheets, pergola::theme::Semantic::LIGHT);
        for want in ["Current", "Edited cells in the deleted range", "Incoming", "At base row 6: 1 removed, 0 inserted"] {
            assert!(tree.iter().any(|(_, node)| matches!(node, Node::Text { content, .. } if content == want)), "{want}");
        }
        assert_eq!(sheets.doc.borrow().wb.value(0, 5, 3), Value::num(30.0));

        let mut ours = open();
        let mut incoming = open();
        shift(&mut ours, Axis::Cols, 3, 1);
        shift(&mut incoming, Axis::Cols, 3, 1);
        let sheets = make_app(reopen(&ours));
        sheets.merge_copies("incoming.osheet", &base, reopen(&incoming).wb);
        assert!(matches!(sheets.review.get_cloned().changes.as_slice(),
            [Change::StructuralConflict { axis: Axis::Cols, at: 3, .. }]));
    }

    #[test]
    fn structural_merge_combines_both_axes_and_flags_overlapping_edits() {
        use officina_grid::{compare::Change, ops::GridOp, shift::{shift_op, Axis}, CellAddr, Value};

        let source = || Doc::from_csv("base.csv", b"1,2,3,4\n5,6,7,8\n9,10,11,12\n13,14,15,16\n").unwrap().0;
        let base = source().wb;
        let make_app = |doc| Sheets::new(doc, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let shift = |doc: &mut Doc, axis, at, by| {
            let op = shift_op(&doc.wb, 0, axis, at, by).unwrap();
            doc.run("Shift", vec![op]);
        };
        let mut ours = source();
        shift(&mut ours, Axis::Rows, 1, 1);
        assert!(ours.type_into(1, 0, "50"));
        assert!(ours.type_into(4, 3, "=A5"));
        let mut theirs = source();
        shift(&mut theirs, Axis::Cols, 1, -1);
        assert!(theirs.type_into(2, 1, "110"));
        let sheets = make_app(ours);
        sheets.merge_copies("incoming.csv", &base, theirs.wb);
        assert!(sheets.review.get_cloned().changes.is_empty());
        {
            let doc = sheets.doc.borrow();
            assert_eq!(doc.wb.value(0, 1, 0), Value::num(50.0));
            assert_eq!(doc.wb.value(0, 3, 1), Value::num(110.0));
            assert_eq!(doc.wb.formula_text(CellAddr::new(0, 4, 2)).as_deref(), Some("=A5"));
        }
        assert!(sheets.doc.borrow_mut().undo());
        assert_eq!(sheets.doc.borrow().wb.value(0, 3, 1), Value::num(10.0));
        assert_eq!(sheets.doc.borrow().wb.formula_text(CellAddr::new(0, 4, 3)).as_deref(), Some("=A5"));

        let mut ours = source();
        shift(&mut ours, Axis::Rows, 1, -1);
        let mut theirs = source();
        shift(&mut theirs, Axis::Cols, 2, 1);
        assert!(theirs.type_into(2, 2, "70"));
        let sheets = make_app(ours);
        sheets.merge_copies("incoming.csv", &base, theirs.wb);
        assert!(sheets.review.get_cloned().changes.is_empty());
        assert_eq!(sheets.doc.borrow().wb.value(0, 1, 2), Value::num(70.0));
        assert_eq!(sheets.doc.borrow().wb.value(0, 1, 3), Value::num(11.0));
        assert!(sheets.doc.borrow_mut().undo());
        assert_eq!(sheets.doc.borrow().wb.value(0, 1, 2), Value::num(11.0));

        let mut ours = source();
        shift(&mut ours, Axis::Rows, 1, 1);
        assert!(ours.type_into(1, 0, "50"));
        let mut theirs = source();
        shift(&mut theirs, Axis::Rows, 2, -1);
        let sheets = make_app(ours);
        sheets.merge_copies("incoming.csv", &base, theirs.wb);
        assert!(sheets.review.get_cloned().changes.is_empty());
        assert_eq!(sheets.doc.borrow().wb.value(0, 1, 0), Value::num(50.0));
        assert_eq!(sheets.doc.borrow().wb.value(0, 2, 0), Value::num(5.0));
        assert_eq!(sheets.doc.borrow().wb.value(0, 3, 0), Value::num(13.0));

        let mut theirs = source();
        shift(&mut theirs, Axis::Rows, 1, -1);
        let mut ours = source();
        ours.run("Edit deleted row", vec![GridOp::set(CellAddr::new(0, 1, 1),
            officina_grid::book::Input::Value(Value::num(60.0)))]);
        let sheets = make_app(ours);
        sheets.merge_copies("incoming.csv", &base, theirs.wb);
        assert!(matches!(sheets.review.get_cloned().changes.as_slice(),
            [Change::StructuralConflict { axis: Axis::Rows, at: 1, .. }]));
        assert_eq!(sheets.doc.borrow().wb.value(0, 1, 1), Value::num(60.0));

        let mut ours = source();
        let mut theirs = source();
        shift(&mut ours, Axis::Cols, 1, 1);
        shift(&mut theirs, Axis::Cols, 1, 1);
        assert!(ours.type_into(0, 1, "41"));
        assert!(theirs.type_into(0, 1, "42"));
        let sheets = make_app(ours);
        sheets.merge_copies("incoming.csv", &base, theirs.wb);
        assert!(matches!(sheets.review.get_cloned().changes.as_slice(),
            [Change::StructuralConflict { axis: Axis::Cols, at: 1, .. }]));
        assert_eq!(sheets.doc.borrow().wb.value(0, 0, 1), Value::num(41.0));
    }

    #[test]
    fn reopened_workbook_reviews_tracked_changes_under_the_saved_author() {
        use crate::{data::DataCmd, review::ReviewMode};
        use officina_grid::{book::Input, compare::Change, Value};

        let mut doc = Doc::from_csv("tracked.csv", b"1,2,3\n").unwrap().0;
        doc.start_tracking("Zoë Nguyen").unwrap();
        assert!(doc.dirty, "starting tracking alone needs a save");
        assert!(doc.type_into(0, 0, "11"));
        assert!(doc.type_into(0, 1, "=A1*2"));
        assert!(doc.type_into(0, 2, ""));
        let saved = doc.stored_native().unwrap();
        doc.saved().unwrap();
        drop(doc);

        let doc = Doc::from_native("tracked.osheet", &saved).unwrap();
        let reopened = Sheets::new(doc, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let review = || {
            reopened.cmds.lock().unwrap().push(Cmd::Data(DataCmd::ReviewTracked));
            reopened.take_cmds();
            reopened.review.get_cloned()
        };
        let number = |n| Input::Value(Value::num(n));
        let pane = review();
        assert_eq!(pane.mode, ReviewMode::Tracked { author: "Zoë Nguyen".into() });
        assert_eq!(pane.changes.as_slice(), &[
            Change::Cell { sheet: 0, row: 0, col: 0, ours: number(1.0), theirs: number(11.0) },
            Change::Cell { sheet: 0, row: 0, col: 1, ours: number(2.0), theirs: Input::Formula("=A1*2".into()) },
            Change::Cell { sheet: 0, row: 0, col: 2, ours: number(3.0), theirs: Input::Empty },
        ]);
        // Keep using the original change set after reopening.
        assert!(reopened.doc.borrow_mut().type_into(0, 0, "1"));
        assert_eq!(review().changes.len(), 2);
        assert!(reopened.doc.borrow_mut().undo());
        assert_eq!(review(), pane);
    }

    #[test]
    fn tracked_cell_changes_and_three_way_merge_use_undo_and_flag_conflicts() {
        use crate::{data::DataCmd, review::ReviewCmd};
        use officina_grid::{book::Input, compare::Change, ops::GridOp, CellAddr, Value};

        let workbook = || Doc::from_csv("base.csv", b"1,2,3,4\n5,6,7,8\n").unwrap().0;
        let base = workbook().wb;
        let sheets = Sheets::new(workbook(), Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let addr = |r, c| CellAddr::new(0, r, c);
        let number = |n| Input::Value(Value::num(n));
        let input = |r, c| sheets.doc.borrow().wb.input(addr(r, c));
        let data = |cmd| {
            sheets.cmds.lock().unwrap().push(Cmd::Data(cmd));
            sheets.take_cmds()
        };
        assert!(data(DataCmd::TrackChanges).is_empty());
        sheets.doc.borrow_mut().run("Local", vec![
            GridOp::set(addr(0, 0), number(11.0)),
            GridOp::set(addr(0, 1), number(22.0)),
            GridOp::set(addr(1, 3), number(88.0)),
        ]);
        data(DataCmd::ReviewTracked);
        let tracked = sheets.review.get_cloned();
        assert_eq!(tracked.changes.len(), 3);
        assert!(tracked.summary().contains(&comment_author()));
        assert!(tracked.changes.contains(&Change::Cell {
            sheet: 0, row: 0, col: 0, ours: number(1.0), theirs: number(11.0),
        }));
        assert!(sheets.doc.borrow_mut().undo());
        data(DataCmd::ReviewTracked);
        assert!(sheets.review.get_cloned().changes.is_empty());
        assert!(sheets.doc.borrow_mut().redo());

        let mut other = workbook();
        other.run("Incoming", vec![
            GridOp::set(addr(0, 1), number(33.0)),
            GridOp::set(addr(0, 2), Input::Formula("=A1+B1".into())),
            GridOp::set(addr(0, 3), Input::Empty),
            GridOp::set(addr(1, 3), number(88.0)),
        ]);
        assert_eq!(data(DataCmd::MergeCopies), vec![Cmd::Data(DataCmd::MergeCopies)]);
        let incoming_bytes = other.stored_native().unwrap();
        sheets.merge_copies("incoming.csv", &base, other.wb);
        assert_eq!(input(0, 0), number(11.0));
        assert_eq!(input(0, 1), number(22.0));
        assert_eq!(input(0, 2), Input::Formula("=A1+B1".into()));
        assert_eq!(input(0, 3), Input::Empty);
        assert_eq!(input(1, 3), number(88.0));
        let review = sheets.review.get_cloned();
        assert_eq!(review.changes.as_slice(), &[Change::Cell {
            sheet: 0, row: 0, col: 1, ours: number(22.0), theirs: number(33.0),
        }]);
        let (tree, _) = pergola::view::render(&sheets, pergola::theme::Semantic::LIGHT);
        assert!(tree.iter().any(|(_, node)| matches!(node, Node::Text { content, .. } if content == "Merge Conflicts")));
        assert!(sheets.doc.borrow_mut().undo());
        assert_eq!(input(0, 2), number(3.0));
        assert_eq!(input(0, 3), number(4.0));
        assert_eq!(input(0, 0), number(11.0));
        assert!(sheets.doc.borrow_mut().redo());

        assert!(review.picked.is_none());
        sheets.review_cmd(ReviewCmd::Pick(0));
        let (tree, _) = pergola::view::render(&sheets, pergola::theme::Semantic::LIGHT);
        for want in ["Current", "Incoming", "22", "33", "Take Incoming", "Keep Mine"] {
            assert!(tree.iter().any(|(_, node)| matches!(node, Node::Text { content, .. } if content == want)), "{want}");
        }
        sheets.review_cmd(ReviewCmd::TakeAll);
        assert_eq!(input(0, 1), number(22.0));
        sheets.review_cmd(ReviewCmd::Take);
        assert_eq!(input(0, 1), number(33.0));
        assert!(sheets.doc.borrow_mut().undo());
        assert_eq!(input(0, 1), number(22.0));
        sheets.merge_copies("incoming.csv", &base, Doc::from_native("incoming.csv", &incoming_bytes).unwrap().wb);
        sheets.review_cmd(ReviewCmd::Pick(0));
        sheets.doc.borrow_mut().run("Further edit", vec![GridOp::set(addr(0, 1), number(44.0))]);
        sheets.review_cmd(ReviewCmd::Take);
        assert_eq!(input(0, 1), number(44.0));
        assert_eq!(sheets.review.get_cloned().changes.len(), 1);
        sheets.review_cmd(ReviewCmd::Keep);
        assert!(sheets.review.get_cloned().changes.is_empty());
        assert_eq!(input(0, 1), number(44.0));
    }

    #[test]
    fn workbook_merge_groups_large_conflicts_and_persists_metadata_resolutions() {
        use crate::review::{Group, ReviewCmd};
        use officina_grid::{book::Input, compare::Change, ops::GridOp, style::Style, CellAddr, Rect as Cells, Value};

        const ROWS: usize = 1200;
        let mut seed = Doc::new("base");
        seed.wb.rename_sheet(0, "Budget").unwrap();
        seed.wb.add_sheet("Forecast").unwrap();
        let fill = |n| vec![vec![Input::Value(Value::num(n))]; ROWS];
        seed.run("Inputs", vec![GridOp::block(0, 0, 0, fill(1.0))]);
        let bytes = seed.stored_native().unwrap();
        let open = || Doc::from_native("sheet.osheet", &bytes).unwrap();
        let mut local = open();
        local.run("Local edits", vec![
            GridOp::block(0, 0, 0, fill(2.0)),
            GridOp::style(Cells { sheet: 0, r0: 0, r1: 3, c0: 1, c1: 1 }, Style { fill: Some(0x112233), ..Style::default() }),
            GridOp::TabColor { sheet: 1, color: Some(0xaabbcc) },
        ]);
        let mut incoming = open();
        incoming.run("Incoming edits", vec![
            GridOp::block(0, 0, 0, fill(3.0)),
            GridOp::style(Cells { sheet: 0, r0: 2, r1: 5, c0: 1, c1: 1 }, Style { fill: Some(0x556677), ..Style::default() }),
            GridOp::TabColor { sheet: 1, color: Some(0x334455) },
            GridOp::Freeze { sheet: 1, rows: 2, cols: 0, from: (0, 0) },
        ]);
        let incoming_bytes = incoming.stored_native().unwrap();
        let app = Sheets::new(local, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let merge = || app.merge_copies("incoming.osheet", &seed.wb, Doc::from_native("incoming", &incoming_bytes).unwrap().wb);
        merge();
        let pane = app.review.get_cloned();
        assert_eq!(pane.group_rows().1, 3);
        assert_eq!(pane.group_items(Group(Some(0), "Cell conflicts")).len(), ROWS);
        assert_eq!(pane.group_items(Group(Some(0), "Styles")).len(), 1);
        assert_eq!(pane.group_items(Group(Some(1), "Sheet settings")).len(), 1);
        let state = |doc: &Doc| {
            let color = |row| doc.wb.styles.get(doc.wb.style_id(CellAddr::new(0, row, 1))).fill;
            (color(1), color(2), color(5), doc.wb.sheet(1).tab_color, doc.wb.sheet(1).freeze)
        };
        assert_eq!(state(&app.doc.borrow()), (Some(0x112233), Some(0x112233), Some(0x556677), Some(0xaabbcc), (2, 0)));
        assert!(app.doc.borrow_mut().undo());
        assert_eq!(state(&app.doc.borrow()).2, None);
        assert_eq!(state(&app.doc.borrow()).4, (0, 0));
        merge();
        let choose = |is: fn(&Change) -> bool, action| {
            let pane = app.review.get_cloned();
            let index = pane.changes.iter().position(is).unwrap();
            app.review_cmd(ReviewCmd::Pick(index));
            let local = app.doc.borrow();
            let incoming = app.theirs.borrow();
            let details = pane.changes[index].details(&local.wb, incoming.as_ref().unwrap(), false);
            assert!(details.contains("Current") && details.contains("Incoming"), "{details}");
            drop(local);
            drop(incoming);
            app.review_cmd(action);
        };
        choose(|c| matches!(c, Change::Style { .. }), ReviewCmd::Take);
        choose(|c| matches!(c, Change::Setting(_)), ReviewCmd::Keep);
        assert_eq!(app.review.get_cloned().changes.len(), ROWS);
        let bytes = app.doc.borrow().stored_native().unwrap();
        let reopened = Doc::from_native("merged.osheet", &bytes).unwrap();
        assert_eq!(state(&reopened), (Some(0x112233), Some(0x556677), Some(0x556677), Some(0xaabbcc), (2, 0)));
        assert_eq!(reopened.wb.value(0, 1199, 0), Value::num(2.0));
        assert!(app.doc.borrow_mut().undo());
        assert_eq!(state(&app.doc.borrow()).1, Some(0x112233));
        assert_eq!(state(&app.doc.borrow()).2, Some(0x556677));
    }

    #[test]
    fn workbook_review_takes_tabs_and_preserves_references_and_undo() {
        use crate::review::ReviewCmd;
        use officina_core::history::Op;
        use officina_grid::{compare::Change, ops::GridOp, CellAddr, Value};

        let mut seed = Doc::new("base");
        seed.wb.rename_sheet(0, "Summary").unwrap();
        seed.wb.add_sheet("Inputs").unwrap();
        seed.wb.add_sheet("Retired").unwrap();
        seed.wb.set_input(CellAddr::new(0, 0, 0), "=Inputs!A1").unwrap();
        seed.wb.set_input(CellAddr::new(1, 0, 0), "8").unwrap();
        seed.wb.set_input(CellAddr::new(2, 0, 0), "old").unwrap();
        seed.wb.recalc();
        let bytes = seed.stored_native().unwrap();
        let open = || Doc::from_native("sheet.osheet", &bytes).unwrap();
        let mut incoming = open();
        incoming.wb.rename_sheet(1, "Source").unwrap();
        let new = incoming.wb.add_sheet("Forecast").unwrap();
        incoming.wb.set_input(CellAddr::new(new, 0, 0), "=Source!A1*2").unwrap();
        incoming.wb.set_input(CellAddr::new(0, 1, 0), "=Forecast!A1").unwrap();
        incoming.run("Color new sheet", vec![GridOp::TabColor { sheet: new, color: Some(0x123456) }]);
        let remove = officina_grid::sheetops::delete_sheet_op(&incoming.wb, 2).unwrap();
        remove.apply(&mut incoming.wb);
        assert!(incoming.wb.move_sheet(1, 0));
        incoming.wb.recalc();
        let incoming_bytes = incoming.stored_native().unwrap();
        let app_for = |doc| Sheets::new(doc, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let assert_incoming = |doc: &Doc| {
            assert_eq!(doc.wb.sheet_name(0), "Source");
            let summary = doc.wb.sheet_id("Summary").unwrap();
            let forecast = doc.wb.sheet_id("Forecast").unwrap();
            assert_eq!(doc.wb.value(summary, 0, 0), Value::num(8.0));
            assert_eq!(doc.wb.value(summary, 1, 0), Value::num(16.0));
            assert_eq!(doc.wb.sheet(forecast).tab_color, Some(0x123456));
        };

        let app = app_for(open());
        app.compare_with("incoming.osheet", Doc::from_native("in", &incoming_bytes).unwrap().wb);
        assert!(app.review.get_cloned().changes.iter().any(|c| matches!(c, Change::SheetRenamed { .. })));
        app.review_cmd(ReviewCmd::TakeAll);
        assert_incoming(&app.doc.borrow());
        assert!(app.doc.borrow().wb.sheet_id("Retired").is_none());
        assert!(app.doc.borrow_mut().undo());
        assert!(app.doc.borrow().wb.sheet_id("Inputs").is_some());
        assert!(app.doc.borrow().wb.sheet_id("Retired").is_some());
        assert!(app.doc.borrow().wb.sheet_id("Forecast").is_none());

        let mut local = open();
        local.wb.set_input(CellAddr::new(2, 0, 0), "locally retained").unwrap();
        let app = app_for(local);
        app.merge_copies("incoming.osheet", &seed.wb, Doc::from_native("in", &incoming_bytes).unwrap().wb);
        assert_incoming(&app.doc.borrow());
        let pane = app.review.get_cloned();
        assert_eq!(pane.changes.len(), 1, "{:?}", pane.changes);
        assert!(matches!(pane.changes[0], Change::SheetRemoved { .. }));
        app.review_cmd(ReviewCmd::Pick(0));
        app.review_cmd(ReviewCmd::Keep);
        let reopened = Doc::from_native("merged.osheet", &app.doc.borrow().stored_native().unwrap()).unwrap();
        assert_incoming(&reopened);
        let retired = reopened.wb.sheet_id("Retired").unwrap();
        assert_eq!(reopened.wb.value(retired, 0, 0).display(), "locally retained");
        assert!(app.doc.borrow_mut().undo());
        assert_eq!(app.doc.borrow().wb.sheet_name(1), "Inputs");
        assert!(app.doc.borrow().wb.sheet_id("Forecast").is_none());
    }

    #[test]
    fn review_tab_order_follows_sheet_names_and_kept_edits() {
        use crate::review::ReviewCmd;
        use officina_grid::{compare::Change, CellAddr, Value};
        for cmd in [ReviewCmd::Take, ReviewCmd::Keep, ReviewCmd::TakeAll] {
            let mut local = Doc::new("local");
            let mut incoming = Doc::new("incoming");
            for wb in [&mut local.wb, &mut incoming.wb] {
                wb.rename_sheet(0, "Summary").unwrap();
                wb.add_sheet("Inputs").unwrap();
                wb.add_sheet("Notes").unwrap();
                wb.set_input(CellAddr::new(0, 0, 0), "=Inputs!A1").unwrap();
                wb.set_input(CellAddr::new(1, 0, 0), "12").unwrap();
                wb.set_input(CellAddr::new(2, 0, 0), "original").unwrap();
            }
            incoming.wb.set_input(CellAddr::new(1, 0, 0), "25").unwrap();
            incoming.wb.set_input(CellAddr::new(2, 0, 0), "replacement").unwrap();
            assert!(incoming.wb.move_sheet(2, 0));
            let sheets = Sheets::new(local, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
                Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
            sheets.compare_with("incoming.osheet", incoming.wb);
            let pane = sheets.review.get_cloned();
            assert_eq!(pane.changes.len(), 3);
            let keep = pane.changes.iter().position(|c| matches!(c, Change::Cell { sheet: 2, .. })).unwrap();
            sheets.review_cmd(ReviewCmd::Pick(keep));
            sheets.review_cmd(ReviewCmd::Keep);
            let pane = sheets.review.get_cloned();
            let index = pane.changes.iter().position(|c| matches!(c, Change::TabOrder { .. })).unwrap();
            sheets.review_cmd(ReviewCmd::Pick(index));
            sheets.review_cmd(cmd);
            if cmd != ReviewCmd::TakeAll { sheets.review_cmd(ReviewCmd::TakeAll); }
            assert!(sheets.review.get_cloned().changes.is_empty());
            let mut d = sheets.doc.borrow_mut();
            let reopened = officina_grid::native::load(&officina_grid::native::save_to_vec(&d.wb)).unwrap();
            let notes = reopened.sheet_id("Notes").unwrap();
            assert_eq!(notes, if cmd == ReviewCmd::Keep { 2 } else { 0 });
            assert_eq!(reopened.value(notes, 0, 0), Value::str("original"));
            assert_eq!(reopened.value(reopened.sheet_id("Summary").unwrap(), 0, 0), Value::num(25.0));
            assert!(d.undo());
            if cmd == ReviewCmd::Take { assert!(d.undo()); }
            assert_eq!(d.wb.sheet_name(0), "Summary");
            assert_eq!(d.wb.value(0, 0, 0), Value::num(12.0));
        }
    }

    fn keep_test_tab_order(sheets: &Sheets) {
        use crate::review::ReviewCmd;
        if let Some(i) = sheets.review.get_cloned().changes.iter().position(|ch|
            matches!(ch, officina_grid::compare::Change::TabOrder { .. })) {
            sheets.review_cmd(ReviewCmd::Pick(i));
            sheets.review_cmd(ReviewCmd::Keep);
        }
    }

    #[test]
    fn workbook_review_flags_and_takes_or_keeps_styles_charts_and_names() {
        use crate::review::ReviewCmd;
        use officina_grid::charts::{Anchor, Chart, ChartKind, ChartText, Grouping, Series};
        use officina_grid::{compare::Change, style::Style, CellAddr, Rect as Cells};

        let mut local = Doc::new("local");
        let mut incoming = Doc::new("incoming");
        for wb in [&mut local.wb, &mut incoming.wb] {
            wb.rename_sheet(0, "Summary").unwrap();
            wb.add_sheet("Data").unwrap();
        }
        assert!(incoming.wb.move_sheet(1, 0));
        incoming.wb.rename_sheet(0, "data").unwrap();
        let style = |color| Style { fill: Some(color), ..Style::default() };
        let kept_style = style(0x112233);
        let taken_style = style(0x556677);
        let region = |sheet, c, r0, r1| Cells { sheet, r0, r1, c0: c, c1: c };
        local.wb.set_style(&region(0, 1, 10, 12), kept_style.clone());
        incoming.wb.set_style(&region(1, 1, 10, 12), style(0x222222));
        incoming.wb.set_style(&region(1, 2, 50, 60), taken_style.clone());
        local.wb.set_style(&region(0, 3, 51, 51), style(0x999999));
        let chart = |sheet, data, row, title: &str| Chart {
            kind: ChartKind::Line, grouping: Grouping::Standard, title: Some(ChartText::Lit(title.into())),
            legend: None, x_title: None, y_title: None,
            series: vec![Series { name: Some(ChartText::Cell(CellAddr::new(data, 0, 0))),
                cats: Some(region(data, 0, 0, 3)), vals: region(data, 1, 0, 3), kind: None, look: Default::default() }],
            anchor: Anchor { sheet, from: (row, 0, 0.0, 0.0), to: (row + 4, 3, 0.0, 0.0) }, alt: None
        };
        let kept_chart = chart(0, 1, 8, "Keep chart");
        local.wb.add_chart(chart(0, 1, 2, "Removed")).unwrap();
        local.wb.add_chart(kept_chart.clone()).unwrap();
        local.wb.add_chart(chart(0, 1, 14, "Before")).unwrap();
        incoming.wb.add_chart(chart(1, 0, 8, "Other chart")).unwrap();
        incoming.wb.add_chart(chart(1, 0, 14, "After")).unwrap();
        incoming.wb.add_chart(chart(1, 0, 20, "Added")).unwrap();
        local.wb.define_name("Rate", None, "=1").unwrap();
        local.wb.define_name("Rate", Some(0), "=2").unwrap();
        local.wb.define_name("Obsolete", None, "=3").unwrap();
        incoming.wb.define_name("Rate", None, "=4").unwrap();
        incoming.wb.define_name("Rate", Some(1), "=Data!$B$2").unwrap();
        incoming.wb.define_name("NewTotal", None, "=Data!$A$1").unwrap();

        let sheets = Sheets::new(local, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        sheets.compare_with("incoming.osheet", incoming.wb);
        keep_test_tab_order(&sheets);
        let choose = |pred: &dyn Fn(&Change) -> bool, action| {
            let pane = sheets.review.get_cloned();
            let row = pane.changes.iter().position(pred).unwrap();
            sheets.review_cmd(ReviewCmd::Pick(row));
            sheets.review_cmd(action);
        };
        assert_eq!(sheets.review.get_cloned().changes.len(), 11);
        for group in sheets.review.get_cloned().group_rows().0 {
            sheets.review_cmd(ReviewCmd::Toggle(group.group));
        }
        let (tree, _) = pergola::view::render(&sheets, pergola::theme::Semantic::LIGHT);
        assert!(tree.iter().any(|(_, node)| matches!(node, Node::Text { content, .. } if content == "Style B11:B13 changed")));
        choose(&|c| matches!(c, Change::Style { rect, .. } if rect.c0 == 1), ReviewCmd::Keep);
        choose(&|c| matches!(c, Change::Chart(_)) && c.at() == Some((0, 8, 0)), ReviewCmd::Keep);
        choose(&|c| matches!(c, Change::Name(_)) && c.sheet().is_none()
            && c.describe(&sheets.doc.borrow().wb, &sheets.doc.borrow().wb).starts_with("Name Rate"), ReviewCmd::Keep);
        choose(&|c| matches!(c, Change::Name(_)) && c.sheet() == Some(0), ReviewCmd::Take);
        assert_eq!(sheets.doc.borrow().wb.name_text(sheets.doc.borrow().wb.names().get(0, "Rate").unwrap()), "=Data!$B$2");
        sheets.review_cmd(ReviewCmd::TakeAll);
        assert!(sheets.review.get_cloned().changes.is_empty());
        {
            let doc = sheets.doc.borrow();
            assert_eq!(doc.wb.style(CellAddr::new(0, 11, 1)), &kept_style);
            assert_eq!(doc.wb.style(CellAddr::new(0, 55, 2)), &taken_style);
            assert_eq!(doc.wb.style(CellAddr::new(0, 51, 3)), &Style::default());
            assert_eq!(doc.wb.charts(), &[kept_chart, chart(0, 1, 14, "After"), chart(0, 1, 20, "Added")]);
            assert_eq!(doc.wb.name_text(doc.wb.names().get(1, "Rate").unwrap()), "=1");
            assert!(doc.wb.names().get(0, "Obsolete").is_none());
            assert_eq!(doc.wb.name_text(doc.wb.names().get(0, "NewTotal").unwrap()), "=Data!$A$1");
        }
        assert!(sheets.doc.borrow_mut().undo());
        let doc = sheets.doc.borrow();
        assert_eq!(doc.wb.charts().len(), 3);
        assert_eq!(doc.wb.charts()[0], chart(0, 1, 2, "Removed"));
        assert!(doc.wb.names().get(0, "Obsolete").is_some());
        assert_eq!(doc.wb.style(CellAddr::new(0, 55, 2)), &Style::default());
    }

    #[test]
    fn workbook_review_resolves_sheet_settings_across_row_replacement() {
        use crate::review::ReviewCmd;
        use officina_grid::{filter::{AutoFilter, Cond}, native, Rect as Cells};

        let mut local = Doc::new("local");
        let mut incoming = Doc::new("incoming");
        for wb in [&mut local.wb, &mut incoming.wb] {
            wb.rename_sheet(0, "Data").unwrap();
            wb.add_sheet("Other").unwrap();
        }
        assert!(incoming.wb.move_sheet(1, 0));
        let sh = incoming.wb.sheet_mut(1);
        sh.tab_color = Some(0x123456);
        sh.freeze = (3, 4);
        sh.freeze_from = (1, 2);
        sh.hidden = vec![(2, 3), (10, 10)];
        let rect = Cells { sheet: 1, r0: 0, c0: 0, r1: 4, c1: 2 };
        sh.filter = Some(AutoFilter { rect, conds: vec![(0, Cond::Values(vec!["open".into()]))] });
        incoming.wb.sheet_mut(0).tab_color = Some(0xabcdef);
        let incoming = native::load(&native::save_to_vec(&incoming.wb)).unwrap();
        let sheets = Sheets::new(local, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let mut incoming = incoming;
        incoming.set_input(officina_grid::CellAddr::new(1, 0, 0), "added").unwrap();
        sheets.compare_with("settings.osheet", incoming);
        keep_test_tab_order(&sheets);
        let labels = || {
            let pane = sheets.review.get_cloned();
            let d = sheets.doc.borrow();
            pane.changes.iter().map(|c| c.describe(&d.wb, &d.wb)).collect::<Vec<_>>()
        };
        let choose = |label, cmd| {
            let index = labels().iter().position(|s| s == label).unwrap();
            sheets.review_cmd(ReviewCmd::Pick(index));
            sheets.review_cmd(cmd);
        };
        assert_eq!(labels().len(), 5);
        assert!(labels().contains(&"Data · Auto-filter on, 3 hidden rows".into()));
        choose("Data · Tab color → #123456", ReviewCmd::Keep);
        choose("Data · Frozen panes from C2 · 2 rows, 2 columns", ReviewCmd::Take);
        sheets.review_cmd(ReviewCmd::TakeAll);
        assert!(sheets.review.get_cloned().changes.is_empty());
        {
            let d = sheets.doc.borrow();
            let reopened = native::load(&native::save_to_vec(&d.wb)).unwrap();
            let sh = reopened.sheet(0);
            assert_eq!(sh.tab_color, None);
            assert_eq!(reopened.sheet(1).tab_color, Some(0xabcdef));
            assert_eq!((sh.freeze, sh.freeze_from), ((3, 4), (1, 2)));
            assert_eq!(sh.hidden, vec![(2, 3), (10, 10)]);
            assert_eq!(sh.filter, Some(AutoFilter { rect: Cells { sheet: 0, ..rect },
                conds: vec![(0, Cond::Values(vec!["open".into()]))] }));
            assert_eq!(reopened.value(0, 0, 0).display(), "added");
        }
        let mut d = sheets.doc.borrow_mut();
        assert!(d.undo());
        assert!(d.wb.sheet(0).filter.is_none() && d.wb.sheet(0).hidden.is_empty());
        assert_eq!(d.wb.sheet(1).tab_color, None);
        assert!(d.wb.value(0, 0, 0).is_empty());
        assert_eq!(d.wb.sheet(0).freeze_from, (1, 2));
        assert!(d.undo());
        assert_eq!(d.wb.sheet(0).freeze, (0, 0));
    }

    #[test]
    fn workbook_review_flags_takes_and_keeps_merges_and_sizes() {
        use crate::review::ReviewCmd;
        use officina_grid::{Rect as Cells, compare::Change, native};

        let mut local = Doc::new("local");
        let mut incoming = Doc::new("incoming");
        for wb in [&mut local.wb, &mut incoming.wb] {
            wb.rename_sheet(0, "Layout").unwrap();
            wb.add_sheet("Data").unwrap();
        }
        assert!(incoming.wb.move_sheet(1, 0));
        let merge = |sheet, row, last_col| Cells { sheet, r0: row, r1: row, c0: 1, c1: last_col };
        local.wb.set_merges(0, vec![merge(0, 2, 2), merge(0, 4, 2), merge(0, 6, 3)]);
        incoming.wb.set_merges(1, vec![merge(1, 2, 3), merge(1, 8, 4)]);
        incoming.wb.sheet_mut(1).row_sizes = officina_grid::column::Sizes::new(24.0);
        incoming.wb.sheet_mut(1).col_sizes = officina_grid::column::Sizes::new(72.0);
        for (r, h) in [(2, 32.0), (50, 34.0)] { local.wb.sheet_mut(0).row_sizes.set(r, h); }
        for (r, h) in [(2, 36.0), (52, 38.0)] { incoming.wb.sheet_mut(1).row_sizes.set(r, h); }
        for (c, w) in [(1, 96.0), (4, 0.0), (8, 112.0)] { local.wb.sheet_mut(0).col_sizes.set(c, w); }
        for (c, w) in [(1, 99.0), (4, 0.0), (10, 134.0)] { incoming.wb.sheet_mut(1).col_sizes.set(c, w); }
        local.wb.sheet_mut(0).hidden_widths = vec![(4, 96.0)];
        incoming.wb.sheet_mut(1).hidden_widths = vec![(4, 180.0)];
        let incoming = native::load(&native::save_to_vec(&incoming.wb)).unwrap();

        let sheets = Sheets::new(local, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        sheets.compare_with("incoming.osheet", incoming);
        keep_test_tab_order(&sheets);
        let pane = sheets.review.get_cloned();
        assert_eq!(pane.changes.len(), 13);
        assert!(pane.changes.iter().all(|c| matches!(c, Change::Merge(_) | Change::RowHeight(_) | Change::ColumnWidth(_))));
        for group in sheets.review.get_cloned().group_rows().0 {
            sheets.review_cmd(ReviewCmd::Toggle(group.group));
        }
        let (tree, _) = pergola::view::render(&sheets, pergola::theme::Semantic::LIGHT);
        for label in ["Merge B3:D3 changed", "Merge B5:C5 removed", "Merge B9:E9 added",
                      "Row 3 height: 32 → 36", "Column B width: 96 → 99"] {
            assert!(tree.iter().any(|(_, node)| matches!(node, Node::Text { content, .. } if content == label)), "{label}");
        }
        let choose = |label, cmd| {
            let pane = sheets.review.get_cloned();
            let at = {
                let doc = sheets.doc.borrow();
                pane.changes.iter().position(|c| c.describe(&doc.wb, &doc.wb) == label).unwrap()
            };
            sheets.review_cmd(ReviewCmd::Pick(at));
            sheets.review_cmd(cmd);
        };
        choose("Merge B5:C5 removed", ReviewCmd::Keep);
        choose("Default row height: 20 → 24", ReviewCmd::Keep);
        choose("Row 3 height: 32 → 36", ReviewCmd::Keep);
        choose("Column B width: 96 → 99", ReviewCmd::Keep);
        choose("Merge B3:D3 changed", ReviewCmd::Take);
        assert_eq!(sheets.doc.borrow().wb.merges(0)[0], merge(0, 2, 3));
        sheets.review_cmd(ReviewCmd::TakeAll);
        assert!(sheets.review.get_cloned().changes.is_empty());
        {
            let doc = sheets.doc.borrow();
            assert_eq!(doc.wb.merges(0), &[merge(0, 2, 3), merge(0, 4, 2), merge(0, 8, 4)]);
            let sh = doc.wb.sheet(0);
            assert_eq!(sh.row_sizes.default, 20.0);
            assert_eq!(sh.col_sizes.default, 72.0);
            assert_eq!(sh.row_sizes.overrides(), &[(2, 32.0), (52, 38.0)]);
            assert_eq!(sh.col_sizes.overrides(), &[(1, 96.0), (4, 0.0), (10, 134.0)]);
            assert_eq!(sh.hidden_widths, vec![(4, 180.0)]);
        }
        assert!(sheets.doc.borrow_mut().undo());
        let doc = sheets.doc.borrow();
        assert_eq!(doc.wb.merges(0), &[merge(0, 2, 3), merge(0, 4, 2), merge(0, 6, 3)]);
        assert_eq!(doc.wb.sheet(0).col_sizes.default, 64.0);
        assert_eq!(doc.wb.sheet(0).row_sizes.overrides(), &[(2, 32.0), (50, 34.0)]);
        assert_eq!(doc.wb.sheet(0).col_sizes.overrides(), &[(1, 96.0), (4, 0.0), (8, 112.0)]);
        assert_eq!(doc.wb.sheet(0).hidden_widths, vec![(4, 96.0)]);
    }

    #[test]
    fn workbook_review_flags_takes_and_keeps_threads_and_hyperlinks() {
        use crate::review::ReviewCmd;
        use officina_grid::comments::{Comment, CommentRun, CommentStyle, ThreadMention, ThreadMessage, ThreadPerson};
        use officina_grid::links::Link;
        use officina_grid::{compare::Change, native};

        let mut local = Doc::new("local");
        let mut incoming = Doc::new("incoming");
        for wb in [&mut local.wb, &mut incoming.wb] {
            wb.rename_sheet(0, "Review").unwrap();
            wb.add_sheet("Data").unwrap();
        }
        assert!(incoming.wb.move_sheet(1, 0));
        let ana = Arc::new(ThreadPerson { id: 1, name: "Ana".into(), user_id: "ana".into(), provider_id: "test".into() });
        let lee = Arc::new(ThreadPerson { id: 2, name: "Lee".into(), user_id: "lee".into(), provider_id: "test".into() });
        let thread = |done: bool, mentions| Comment::threaded(vec![
            ThreadMessage {
                id: 3, parent: None, author: ana.clone(), timestamp: "2026-11-20T08:00:00Z".into(),
                done, text: "Please review".into(), mentions: [].into(),
            },
            ThreadMessage {
                id: 4, parent: Some(3), author: lee.clone(), timestamp: "2026-11-20T08:01:00Z".into(),
                done: false, text: "@Ana done".into(), mentions,
            },
        ]).unwrap();
        let open = thread(false, [].into());
        let resolved = thread(true, [ThreadMention { id: 5, person: ana.clone(), start: 0, end: 4 }].into());
        let mut rich = CommentStyle::default();
        rich.bold = true;
        let formatted = Comment::with_runs("Lee", "New note", [CommentRun { start: 0, end: 3, style: rich }]);
        local.wb.set_comments(0, vec![(2, 1, Some(open.clone())), (4, 1, Some(open.clone()))]);
        incoming.wb.set_comments(1, vec![(2, 1, Some(resolved.clone())), (6, 1, Some(formatted.clone()))]);
        let local_link = Link::new("https://example.invalid/local");
        let incoming_link = Link::new("#Data!$B$2");
        local.wb.set_links(0, vec![(3, 1, local_link.clone()), (5, 1, local_link.clone())]);
        incoming.wb.set_links(1, vec![(3, 1, incoming_link.clone()), (7, 1, incoming_link.clone())]);
        let incoming = native::load(&native::save_to_vec(&incoming.wb)).unwrap();

        let sheets = Sheets::new(local, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        sheets.compare_with("incoming.osheet", incoming);
        keep_test_tab_order(&sheets);
        let pane = sheets.review.get_cloned();
        assert_eq!(pane.changes.len(), 6);
        assert!(pane.changes.iter().all(|ch| matches!(ch, Change::Comment(_) | Change::Link(_))));
        for group in sheets.review.get_cloned().group_rows().0 {
            sheets.review_cmd(ReviewCmd::Toggle(group.group));
        }
        let (tree, _) = pergola::view::render(&sheets, pergola::theme::Semantic::LIGHT);
        for label in ["Comment thread B3 changed", "Comment thread B5 removed", "Comment B7 added",
                      "Hyperlink B4 changed", "Hyperlink B6 removed", "Hyperlink B8 added"] {
            assert!(tree.iter().any(|(_, node)| matches!(node, Node::Text { content, .. } if content == label)), "{label}");
        }
        let choose = |row, cmd| {
            let at = sheets.review.get_cloned().changes.iter().position(|ch| ch.at() == Some((0, row, 1))).unwrap();
            sheets.review_cmd(ReviewCmd::Pick(at));
            sheets.review_cmd(cmd);
        };
        choose(4, ReviewCmd::Keep);
        choose(3, ReviewCmd::Keep);
        choose(2, ReviewCmd::Take);
        assert_eq!(sheets.doc.borrow().wb.comment(0, 2, 1), Some(&resolved));
        sheets.review_cmd(ReviewCmd::TakeAll);
        assert!(sheets.review.get_cloned().changes.is_empty());
        {
            let d = sheets.doc.borrow();
            assert_eq!(d.wb.comment(0, 4, 1), Some(&open));
            assert_eq!(d.wb.comment(0, 6, 1), Some(&formatted));
            assert_eq!(d.wb.link(0, 3, 1), local_link.as_ref());
            assert!(d.wb.link(0, 5, 1).is_none());
            assert_eq!(d.wb.link(0, 7, 1), incoming_link.as_ref());
        }
        assert!(sheets.doc.borrow_mut().undo());
        assert_eq!(sheets.doc.borrow().wb.link(0, 5, 1), local_link.as_ref());
        assert!(sheets.doc.borrow().wb.comment(0, 6, 1).is_none());
        assert!(sheets.doc.borrow_mut().undo());
        assert_eq!(sheets.doc.borrow().wb.comment(0, 2, 1), Some(&open));
    }

    #[test]
    fn workbook_review_flags_takes_and_keeps_embedded_pictures() {
        use crate::review::ReviewCmd;
        use officina_grid::{charts::{Anchor, Picture}, compare::Change, native};

        let mut local = Doc::new("local");
        let mut incoming = Doc::new("incoming");
        for wb in [&mut local.wb, &mut incoming.wb] {
            wb.rename_sheet(0, "Drawings").unwrap();
            wb.add_sheet("Data").unwrap();
        }
        assert!(incoming.wb.move_sheet(1, 0));
        let picture = |sheet, row, payload| {
            // The review handles the encoded bytes without decoding the image.
            let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
            bytes.push(payload);
            Picture {
                anchor: Anchor { sheet, from: (row, 1, 0.0, 0.0), to: (row + 2, 3, 0.0, 0.0) },
                bytes: bytes.into(), link: None, crop: [0; 4], rotation: 0, alt: None
            }
        };
        let removed = picture(0, 2, 1);
        let keep_removed = picture(0, 4, 2);
        let keep_changed = picture(0, 6, 3);
        let changed = picture(0, 8, 4);
        let companion = picture(0, 8, 5);
        for p in [&removed, &keep_removed, &keep_changed, &changed, &companion] {
            local.wb.add_picture(p.clone()).unwrap();
        }
        let mut replacement = picture(0, 8, 6);
        replacement.anchor.to.2 = 12.0;
        replacement.crop = [10_000, 0, 20_000, 0];
        replacement.rotation = 5_400_000;
        let addition = picture(0, 10, 7);
        for mut p in [companion.clone(), picture(0, 6, 8), replacement.clone(), addition.clone(), picture(0, 12, 9)] {
            p.anchor.sheet = 1;
            incoming.wb.add_picture(p).unwrap();
        }
        let incoming = native::load(&native::save_to_vec(&incoming.wb)).unwrap();

        let sheets = Sheets::new(local, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        sheets.compare_with("incoming.osheet", incoming);
        keep_test_tab_order(&sheets);
        let pane = sheets.review.get_cloned();
        assert_eq!(pane.changes.len(), 6);
        assert!(pane.changes.iter().all(|change| matches!(change, Change::Picture(_))));
        for group in sheets.review.get_cloned().group_rows().0 {
            sheets.review_cmd(ReviewCmd::Toggle(group.group));
        }
        let (tree, _) = pergola::view::render(&sheets, pergola::theme::Semantic::LIGHT);
        for label in ["Picture B3 removed", "Picture B9 changed", "Picture B11 added"] {
            assert!(tree.iter().any(|(_, node)| matches!(node, Node::Text { content, .. } if content == label)), "{label}");
        }
        let choose = |row, cmd| {
            let at = sheets.review.get_cloned().changes.iter().position(|ch| ch.at() == Some((0, row, 1))).unwrap();
            sheets.review_cmd(ReviewCmd::Pick(at));
            sheets.review_cmd(cmd);
        };
        choose(4, ReviewCmd::Keep);
        choose(6, ReviewCmd::Keep);
        choose(12, ReviewCmd::Keep);
        choose(2, ReviewCmd::Take);
        assert_eq!(sheets.review.get_cloned().changes.len(), 2, "kept pictures survive an index shift");
        sheets.review_cmd(ReviewCmd::TakeAll);
        assert!(sheets.review.get_cloned().changes.is_empty());
        assert_eq!(sheets.doc.borrow().wb.pictures(), &[keep_removed.clone(), keep_changed.clone(), replacement, companion.clone(), addition]);
        assert!(sheets.doc.borrow_mut().undo());
        assert_eq!(sheets.doc.borrow().wb.pictures(), &[keep_removed, keep_changed, changed, companion]);
        assert!(sheets.doc.borrow_mut().undo());
        assert_eq!(sheets.doc.borrow().wb.pictures().first(), Some(&removed));
    }

    #[test]
    fn workbook_review_flags_takes_and_keeps_tables_and_pivots() {
        use crate::review::ReviewCmd;
        use officina_grid::pivot::{Agg, DataField, Pivot, PivotField};
        use officina_grid::tables::Table;
        use officina_grid::{CellAddr, Rect as Cells, Value, compare::Change};

        let mut local = Doc::new("local");
        let mut incoming = Doc::new("incoming");
        for wb in [&mut local.wb, &mut incoming.wb] {
            wb.rename_sheet(0, "Sales").unwrap();
            wb.add_sheet("Summary").unwrap();
        }
        assert!(incoming.wb.move_sheet(1, 0));
        for (wb, sales) in [(&mut local.wb, 0), (&mut incoming.wb, 1)] {
            for (row, (label, amount)) in [("Region", Value::str("Amount")), ("East", Value::Num(2.0)), ("East", Value::Num(4.0))].into_iter().enumerate() {
                wb.set_value(CellAddr::new(sales, row as u32, 0), Value::str(label));
                wb.set_value(CellAddr::new(sales, row as u32, 1), amount);
            }
        }
        let table = |name: &str, sheet, col, stripes| Table {
            name: name.into(), rect: Cells { sheet, r0: 0, r1: 2, c0: col, c1: col },
            header: true, totals: false, columns: vec!["Amount".into()], style: None, stripes, bands: Default::default(), filter: None,
        };
        let pivot = |name: &str, sales, summary, col, agg| {
            let mut p = Pivot::new(name, Cells { sheet: sales, r0: 0, r1: 2, c0: 0, c1: 1 }, CellAddr::new(summary, 0, col));
            p.rows.push(PivotField::new(0));
            p.data.push(DataField { field: 1, agg, name: None, show_as: Default::default() });
            p
        };
        for t in [table("KeepTable", 0, 1, false), table("OldTable", 0, 3, false)] {
            local.wb.add_table(t).unwrap();
        }
        for t in [table("KeepTable", 1, 1, true), table("NewTable", 1, 3, true)] {
            incoming.wb.add_table(t).unwrap();
        }
        for p in [pivot("Keep", 0, 1, 0, Agg::Sum), pivot("Take", 0, 1, 4, Agg::Sum), pivot("Old", 0, 1, 8, Agg::Sum)] {
            local.wb.add_pivot(p).unwrap();
        }
        for p in [pivot("Keep", 1, 0, 0, Agg::Count), pivot("Take", 1, 0, 4, Agg::Count), pivot("New", 1, 0, 12, Agg::Sum)] {
            incoming.wb.add_pivot(p).unwrap();
        }

        let sheets = Sheets::new(local, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        sheets.compare_with("incoming.osheet", incoming.wb);
        keep_test_tab_order(&sheets);
        let pane = sheets.review.get_cloned();
        assert_eq!(pane.changes.len(), 7, "generated pivot values have no separate rows");
        assert!(pane.changes.iter().all(|change| matches!(change, Change::Table(_) | Change::Pivot(_))));
        for group in sheets.review.get_cloned().group_rows().0 {
            sheets.review_cmd(ReviewCmd::Toggle(group.group));
        }
        let (tree, _) = pergola::view::render(&sheets, pergola::theme::Semantic::LIGHT);
        for label in ["Table KeepTable changed", "Table NewTable added", "Pivot table Take changed", "Pivot table Old removed"] {
            assert!(tree.iter().any(|(_, node)| matches!(node, Node::Text { content, .. } if content == label)), "{label}");
        }

        let choose = |label, cmd| {
            let pane = sheets.review.get_cloned();
            let at = {
                let d = sheets.doc.borrow();
                pane.changes.iter().position(|ch| ch.describe(&d.wb, &d.wb) == label).unwrap()
            };
            sheets.review_cmd(ReviewCmd::Pick(at));
            sheets.review_cmd(cmd);
        };
        choose("Table KeepTable changed", ReviewCmd::Keep);
        choose("Pivot table Keep changed", ReviewCmd::Keep);
        choose("Pivot table Take changed", ReviewCmd::Take);
        assert_eq!(sheets.doc.borrow().wb.value(1, 1, 5), Value::Num(2.0));
        sheets.review_cmd(ReviewCmd::TakeAll);
        assert!(sheets.review.get_cloned().changes.is_empty());
        {
            let d = sheets.doc.borrow();
            assert!(!d.wb.table("KeepTable").unwrap().stripes);
            assert_eq!(d.wb.table("NewTable"), Some(&table("NewTable", 0, 3, true)));
            assert!(d.wb.table("OldTable").is_none());
            assert_eq!(d.wb.pivots(), &[pivot("Keep", 0, 1, 0, Agg::Sum), pivot("Take", 0, 1, 4, Agg::Count), pivot("New", 0, 1, 12, Agg::Sum)]);
            assert_eq!(d.wb.value(1, 1, 1), Value::Num(6.0));
            assert_eq!(d.wb.value(1, 1, 9), Value::Empty);
            assert_eq!(d.wb.value(1, 1, 13), Value::Num(6.0));
        }
        assert!(sheets.doc.borrow_mut().undo());
        let d = sheets.doc.borrow();
        assert!(d.wb.table("OldTable").is_some());
        assert!(d.wb.table("NewTable").is_none());
        assert_eq!(d.wb.value(1, 1, 9), Value::Num(6.0));
        assert_eq!(d.wb.value(1, 1, 13), Value::Empty);
        assert_eq!(d.wb.value(1, 1, 5), Value::Num(2.0));
    }

    #[test]
    fn workbook_review_flags_and_resolves_conditional_formats_and_validations() {
        use crate::review::ReviewCmd;
        use officina_grid::condfmt::{CmpOp, CondFormat, Dxf, Rule, RuleKind};
        use officina_grid::validation::{Allow, Message, Validation};
        use officina_grid::{CellAddr, Rect as Cells, Workbook, compare::Change};

        let mut local = Doc::new("local");
        let mut incoming = Doc::new("incoming");
        for wb in [&mut local.wb, &mut incoming.wb] {
            wb.rename_sheet(0, "Summary").unwrap();
            wb.add_sheet("Data").unwrap();
            wb.add_sheet("Other").unwrap();
        }
        assert!(incoming.wb.move_sheet(1, 0));
        let area = |sheet, col| Cells { sheet, r0: 4, r1: 7, c0: col, c1: col };
        let conditional = |wb: &Workbook, sheet, col, expr: &str, fill| CondFormat {
            sheet,
            ranges: vec![area(sheet, col)],
            rules: vec![Rule {
                kind: RuleKind::Expression(wb.cond_formula(expr, sheet, (4, col)).unwrap()),
                dxf: Dxf { fill: Some(fill), ..Dxf::default() },
                stop: true,
            }],
        };
        let validation = |wb: &Workbook, sheet, col, formula: &str, prompt| {
            let mut rule = Validation::new(sheet, vec![area(sheet, col)], Allow::Whole, CmpOp::Greater,
                Some(wb.validation_formula(formula, sheet, (4, col)).unwrap()), None);
            rule.prompt = Message::new("Enter a number", prompt);
            rule
        };

        let local_format = conditional(&local.wb, 0, 0, "=Data!$A$1>1", 1);
        let first = conditional(&local.wb, 1, 1, "=Summary!$A$1>2", 2);
        let second = conditional(&local.wb, 1, 1, "=Summary!$A$1>3", 3);
        for format in [local_format.clone(), first.clone(), second.clone()] {
            local.wb.add_cond_format(format).unwrap();
        }
        for format in [
            conditional(&incoming.wb, 1, 0, "=Data!$A$1>8", 8),
            conditional(&incoming.wb, 0, 1, "=Summary!$A$1>3", 3),
            conditional(&incoming.wb, 0, 1, "=Summary!$A$1>2", 2),
            conditional(&incoming.wb, 2, 0, "=Data!$A$1>2", 4),
        ] {
            incoming.wb.add_cond_format(format).unwrap();
        }

        let old = validation(&local.wb, 0, 2, "=Data!$A$1", "Old prompt");
        let keep = validation(&local.wb, 1, 3, "=Summary!$A$1", "Keep prompt");
        let remove = validation(&local.wb, 2, 0, "=1", "Remove this");
        let taken = validation(&local.wb, 0, 2, "=Data!$B$1", "New prompt");
        for rule in [old.clone(), keep.clone(), remove.clone()] {
            local.wb.add_validation(rule).unwrap();
        }
        for rule in [
            validation(&incoming.wb, 1, 2, "=Data!$B$1", "New prompt"),
            validation(&incoming.wb, 0, 3, "=Summary!$A$1", "Different prompt"),
        ] {
            incoming.wb.add_validation(rule).unwrap();
        }

        let sheets = Sheets::new(local, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        sheets.compare_with("incoming.osheet", incoming.wb);
        keep_test_tab_order(&sheets);
        let choose = |pred: &dyn Fn(&Change) -> bool, sheet, cmd| {
            let pane = sheets.review.get_cloned();
            let row = pane.changes.iter().position(|ch| ch.sheet() == Some(sheet) && pred(ch)).unwrap();
            sheets.review_cmd(ReviewCmd::Pick(row));
            sheets.review_cmd(cmd);
        };
        let formats = |change: &Change| matches!(change, Change::ConditionalFormats(_));
        let validations = |change: &Change| matches!(change, Change::Validations(_));

        assert_eq!(sheets.review.get_cloned().changes.len(), 6);
        for group in sheets.review.get_cloned().group_rows().0 {
            sheets.review_cmd(ReviewCmd::Toggle(group.group));
        }
        let (tree, _) = pergola::view::render(&sheets, pergola::theme::Semantic::LIGHT);
        for label in ["Conditional formatting changed", "Conditional formatting added", "Data validation changed", "Data validation removed"] {
            assert!(tree.iter().any(|(_, node)| matches!(node, Node::Text { content, .. } if content == label)), "{label}");
        }

        choose(&formats, 0, ReviewCmd::Keep);
        choose(&validations, 1, ReviewCmd::Keep);
        choose(&validations, 0, ReviewCmd::Take);
        assert_eq!(sheets.doc.borrow().wb.validation_at(CellAddr::new(0, 4, 2)), Some(&taken));
        sheets.review_cmd(ReviewCmd::TakeAll);
        assert!(sheets.review.get_cloned().changes.is_empty());
        {
            let doc = sheets.doc.borrow();
            let formats = doc.wb.cond_formats();
            assert_eq!(&formats[..3], &[local_format.clone(), second.clone(), first.clone()]);
            assert_eq!(formats[3].sheet, 2);
            assert_eq!(doc.wb.validations(), &[taken.clone(), keep.clone()]);
        }
        assert!(sheets.doc.borrow_mut().undo());
        assert_eq!(sheets.doc.borrow().wb.cond_formats(), &[local_format, first, second]);
        assert_eq!(sheets.doc.borrow().wb.validations(), &[taken, keep.clone(), remove.clone()]);
        assert!(sheets.doc.borrow_mut().undo());
        assert_eq!(sheets.doc.borrow().wb.validations(), &[old, keep, remove]);
    }

    #[test]
    fn large_workbook_review_starts_collapsed_and_virtualizes_expanded_groups() {
        use crate::review::{Group, ReviewCmd};
        use officina_grid::CellAddr;

        let mut local = Doc::new("local");
        let mut incoming = Doc::new("incoming");
        for wb in [&mut local.wb, &mut incoming.wb] {
            wb.rename_sheet(0, "Budget").unwrap();
            wb.add_sheet("Forecast").unwrap();
            for sheet in 0..2 {
                wb.set_numbers(sheet, 0, 0, &vec![1.0; 5000]);
            }
        }
        for sheet in 0..2 {
            incoming.wb.set_numbers(sheet, 1, 0, &vec![2.0; 5000]);
        }
        incoming.wb.sheet_mut(0).tab_color = Some(0x112233);
        let long = format!("{}\nLAST LINE", "A long value ".repeat(80));
        incoming.wb.set_input(CellAddr::new(0, 4999, 1), &long).unwrap();
        let sheets = Sheets::new(local, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        sheets.compare_with("incoming.osheet", incoming.wb);
        let pane = sheets.review.get_cloned();
        assert_eq!(pane.changes.len(), 10001);
        assert_eq!(pane.group_rows().1, 3);
        assert!(pane.picked.is_none());
        let (tree, _) = pergola::view::render(&sheets, pergola::theme::Semantic::LIGHT);
        let contains = |text| tree.iter().any(|(_, node)| matches!(node, Node::Text { content, .. } if content == text));
        assert!(contains("+ Budget · Cell edits (5000)"));
        assert!(contains("+ Forecast · Cell edits (5000)"));
        assert!(contains("+ Budget · Sheet settings (1)"));
        assert!(!contains("Take"));
        let budget = Group(Some(0), "Cell edits");
        sheets.review_cmd(ReviewCmd::Toggle(budget));
        let pane = sheets.review.get_cloned();
        assert_eq!(pane.group_rows().1, 5003);
        let (tree, _) = pergola::view::render(&sheets, pergola::theme::Semantic::LIGHT);
        assert!(tree.iter().count() < 1500, "only nearby rows are rendered");
        assert!(tree.iter().any(|(_, node)| matches!(node, Node::Text { content, .. } if content == "B1: added 2")));
        let last = pane.group_items(budget)[4999];
        sheets.review_cmd(ReviewCmd::Pick(last));
        let d = sheets.doc.borrow();
        let other = sheets.theirs.borrow();
        let style = TextStyle { family: font::MONO.into(), size: type_size::SM,
            weight: Weight::Regular, color: Color::TRANSPARENT };
        let lines = crate::review::detail_lines(&pane.changes[last], &pane.mode, &d.wb, other.as_ref().unwrap(), &style);
        assert_eq!(lines[0], "B5000");
        assert!(lines.contains(&"Incoming".into()));
        assert_eq!(lines.last().unwrap(), "LAST LINE");
        assert_eq!(lines.iter().map(|line| line.matches('A').count()).sum::<usize>(), 81);
        let last_line = lines.len() - 1;
        pergola::widgets::VirtualList::reveal(&sheets.review_detail_scroll, last_line, lines.len(), 18.0, 180.0);
        drop(other);
        drop(d);
        let (tree, _) = pergola::view::render(&sheets, pergola::theme::Semantic::LIGHT);
        assert!(tree.iter().any(|(_, node)| matches!(node, Node::Text { content, .. } if content == "LAST LINE")));
        sheets.review_cmd(ReviewCmd::Keep);
        assert_eq!(sheets.review.get_cloned().group_rows().1, 5002);
        sheets.review_cmd(ReviewCmd::Toggle(budget));
        assert_eq!(sheets.review.get_cloned().group_rows().1, 3);
    }

    #[test]
    fn compare_with_lists_and_takes_changes() {
        use crate::review::ReviewCmd;
        use officina_grid::compare::Change;
        let (d, _) = Doc::from_csv("mine.csv", b"Item,Qty\npens,3\nink,4\npaper,5\n").unwrap();
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let theirs = |csv: &[u8]| Doc::from_csv("theirs.csv", csv).unwrap().0.wb;
        let texts = || {
            let (tree, _) = pergola::view::render(&s, pergola::theme::Semantic::LIGHT);
            tree.iter().filter_map(|(_, n)| if let Node::Text { content, .. } = n { Some(content.clone()) } else { None }).collect::<Vec<String>>()
        };
        let run = |c: ReviewCmd| {
            s.cmds.lock().unwrap().push(Cmd::Review(c));
            s.take_cmds();
        };
        // Data ▸ Compare with… goes to the window, which asks for the copy.
        s.cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::CompareWith));
        assert_eq!(s.take_cmds(), vec![Cmd::Data(crate::data::DataCmd::CompareWith)]);
        s.compare_with("theirs.csv", theirs(b"Item,Qty\npens,3\nink,9\npaper,5\nclips,2\n"));
        let p = s.review.get_cloned();
        assert!(p.open);
        assert_eq!(p.changes.len(), 2, "{:?}", p.changes);
        for group in p.group_rows().0 { run(ReviewCmd::Toggle(group.group)); }
        run(ReviewCmd::Pick(0));
        let t = texts();
        for want in ["Compare", "2 differences from “theirs.csv”", "B3: 4 → 9", "1 row added before row 5 (clips, 2)", "Take", "Keep Mine", "Take All"] {
            assert!(t.iter().any(|x| x == want), "{want} missing from {t:?}");
        }
        // The first is shown: its cell picked.
        assert_eq!(s.grid.get_cloned().cursor, (2, 1));
        // Take it: one undo step; it leaves the list.
        run(ReviewCmd::Take);
        assert_eq!(s.doc.borrow().wb.value(0, 2, 1), officina_grid::Value::Num(9.0));
        assert_eq!(s.review.get_cloned().changes.len(), 1);
        // Keep mine: the row isn't added and isn't listed again.
        run(ReviewCmd::Pick(0));
        run(ReviewCmd::Keep);
        assert!(s.review.get_cloned().changes.is_empty());
        assert!(s.doc.borrow().wb.value(0, 4, 0).is_empty());
        s.cmds.lock().unwrap().push(Cmd::Undo);
        s.take_cmds();
        assert_eq!(s.doc.borrow().wb.value(0, 2, 1), officina_grid::Value::Num(4.0));
        // Take All against a copy with rows removed: the sheet becomes theirs.
        s.compare_with("short.csv", theirs(b"Item,Qty\nink,4\n"));
        assert!(s.review.get_cloned().changes.iter().any(|c| matches!(c, Change::RowsRemoved { .. })));
        run(ReviewCmd::TakeAll);
        assert!(s.review.get_cloned().changes.is_empty());
        assert_eq!(s.doc.borrow().wb.value(0, 1, 0), officina_grid::Value::Str("ink".into()));
        assert!(s.doc.borrow().wb.value(0, 2, 0).is_empty());
        run(ReviewCmd::Close);
        assert!(!s.review.get_cloned().open && s.theirs.borrow().is_none());
    }

    #[test]
    fn rows_and_columns_are_inserted_and_deleted() {
        use crate::data::DataCmd;
        let (mut d, _) = Doc::from_csv("r.csv", b"a,1\nb,2\nc,3\n").unwrap();
        d.type_into(3, 1, "=SUM(B1:B3)");
        d.wb.recalc();
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let run = |c: DataCmd| {
            s.cmds.lock().unwrap().push(Cmd::Data(c));
            s.take_cmds();
        };
        let f = |r: u32, c: u32| s.doc.borrow().wb.formula_text(officina_grid::CellAddr::new(0, r, c));
        // Rows 2–3 selected: two rows inserted above them.
        let mut g = s.grid.get_cloned();
        g.anchor = (1, 0);
        g.cursor = (2, 1);
        s.grid.set(g);
        let items = crate::data::menu(&s.doc.borrow(), s.grid.get_cloned().selection(), (2, 1));
        assert!(items.iter().any(|(m, c)| *c == Some(DataCmd::InsertRows) && m.label == "Insert 2 Rows Above"), "{:?}", items.iter().map(|x| x.0.label.clone()).collect::<Vec<_>>());
        run(DataCmd::InsertRows);
        assert_eq!(f(5, 1).as_deref(), Some("=SUM(B1:B5)"));
        assert_eq!(s.doc.borrow().wb.value(0, 3, 0), officina_grid::Value::Str("b".into()));
        assert_eq!(s.doc.borrow().status, "2 rows inserted.");
        // Undo puts it back; deleting column A moves the sum left.
        s.cmds.lock().unwrap().push(Cmd::Undo);
        s.take_cmds();
        assert_eq!(f(3, 1).as_deref(), Some("=SUM(B1:B3)"));
        s.grid.set(GridState::default());
        run(DataCmd::DeleteCols);
        assert_eq!(f(3, 0).as_deref(), Some("=SUM(A1:A3)"));
        assert_eq!(s.doc.borrow().wb.value(0, 3, 0), officina_grid::Value::Num(6.0));
        // Deleting a row the sum covers narrows it.
        run(DataCmd::DeleteRows);
        assert_eq!(f(2, 0).as_deref(), Some("=SUM(A1:A2)"));
        assert_eq!(s.doc.borrow().wb.value(0, 2, 0), officina_grid::Value::Num(5.0));
    }

    #[test]
    fn validation_refuses_warns_and_offers_its_list() {
        use crate::data::DataCmd;
        use officina_grid::condfmt::CmpOp;
        use officina_grid::validation::{Allow, ErrorStyle, Message, Validation};
        use officina_grid::{Rect as R, Value};
        let mut d = Doc::new("v");
        let r = |r0, c0, r1, c1| R { sheet: 0, r0, c0, r1, c1 };
        let f = |d: &Doc, s: &str| Some(d.wb.validation_formula(s, 0, (0, 0)).unwrap());
        let mut list = Validation::new(0, vec![r(0, 0, 9, 0)], Allow::List, CmpOp::Between, f(&d, "\"Yes,No,Maybe later\""), None);
        list.prompt = Message::new("Answer", "Yes or no.");
        let mut whole = Validation::new(0, vec![r(0, 1, 9, 1)], Allow::Whole, CmpOp::Between, f(&d, "1"), f(&d, "10"));
        whole.error = Message::new("Too many", "Ten at most.");
        let mut warn = Validation::new(0, vec![r(0, 2, 9, 2)], Allow::Decimal, CmpOp::LessOrEqual, f(&d, "100"), None);
        warn.style = ErrorStyle::Warning;
        for v in [list, whole, warn] {
            d.wb.add_validation(v).unwrap();
        }
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let v = |r: u32, c: u32| s.doc.borrow().wb.value(0, r, c);
        let texts = || {
            let (tree, _) = pergola::view::render(&s, pergola::theme::Semantic::LIGHT);
            tree.iter().filter_map(|(_, n)| if let Node::Text { content, .. } = n { Some(content.clone()) } else { None }).collect::<Vec<String>>()
        };
        // Not in the list: refused, with what it takes.
        assert!(!s.doc.borrow_mut().type_into(0, 0, "Perhaps"));
        assert_eq!(v(0, 0), Value::Empty);
        assert_eq!(s.doc.borrow().status, "This cell takes one of: Yes, No, Maybe later.");
        assert!(s.doc.borrow_mut().type_into(0, 0, "yes"));
        // Out of range: refused with the rule's own message.
        assert!(!s.doc.borrow_mut().type_into(0, 1, "12"));
        assert_eq!(s.doc.borrow().status, "Too many: Ten at most.");
        assert!(s.doc.borrow_mut().type_into(0, 1, "7"));
        assert_eq!(v(0, 1), Value::Num(7.0));
        // A warning keeps the value and asks; Undo takes it back.
        assert!(s.doc.borrow_mut().type_into(0, 2, "150"));
        assert_eq!(v(0, 2), Value::Num(150.0));
        assert!(texts().iter().any(|t| t == "C1: This cell expects a number at most 100. Keep it?"), "{:?}", texts());
        s.tab_cmd(crate::tabs::TabCmd::WarnUndo);
        assert_eq!(v(0, 2), Value::Empty);
        assert!(s.doc.borrow().warned.is_none());
        assert!(s.doc.borrow_mut().type_into(0, 2, "150"));
        s.tab_cmd(crate::tabs::TabCmd::WarnKeep);
        assert_eq!(v(0, 2), Value::Num(150.0));
        // The list's cell shows its prompt; the list picks a value.
        let mut g = s.grid.get_cloned();
        g.select(3, 0);
        s.grid.set(g);
        let t = texts();
        assert!(t.iter().any(|x| x == "Answer") && t.iter().any(|x| x == "Yes or no."), "{t:?}");
        s.cmds.lock().unwrap().push(Cmd::Data(DataCmd::ChooseFromList));
        s.take_cmds();
        assert!(s.list.get_cloned().open);
        assert!(texts().iter().any(|x| x == "Choose for A4"));
        s.list_search.set(TextEdit::new("later"));
        s.cmds.lock().unwrap().push(Cmd::ListPick(0));
        s.take_cmds();
        assert_eq!(v(3, 0), Value::str("Maybe later"));
        assert!(!s.list.get_cloned().open);
    }

    #[test]
    fn the_validation_panel_makes_changes_and_deletes_rules() {
        use crate::data::DataCmd;
        use crate::validation as va;
        let s = Sheets::new(Doc::new("v"), Mutable::new(ScrollState::default()), Mutable::new(GridState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 900.0));
        let texts = || {
            let (tree, _) = pergola::view::render(&s, pergola::theme::Semantic::LIGHT);
            tree.iter().filter_map(|(_, n)| if let Node::Text { content, .. } = n { Some(content.clone()) } else { None }).collect::<Vec<String>>()
        };
        let run = |c: Cmd| {
            s.cmds.lock().unwrap().push(c);
            s.take_cmds();
        };
        let mut g = s.grid.get_cloned();
        g.select(1, 1);
        s.grid.set(g);
        run(Cmd::Data(DataCmd::Validation));
        assert!(texts().iter().any(|x| x == "New Validation"));
        assert_eq!(s.valid_text[va::RANGE].get_cloned().text(), "B2");
        // The grid's selection, chosen while the panel is open, fills Apply To.
        let mut g = s.grid.get_cloned();
        g.select(1, 1);
        g.cursor = (8, 1);
        s.grid.set(g);
        run(Cmd::UseSelection);
        assert_eq!(s.valid_text[va::RANGE].get_cloned().text(), "B2:B9");
        // Whole numbers 1 to 5 over B2:B9, told with the rule's own words.
        run(Cmd::Valid(ValidCmd::Allow(1)));
        s.valid_text[va::RANGE].set(TextEdit::new("B2:B9"));
        s.valid_text[va::A].set(TextEdit::new("1"));
        run(Cmd::Valid(ValidCmd::Save));
        assert_eq!(s.valid.get_cloned().error, "Type the highest value.");
        s.valid_text[va::B].set(TextEdit::new("5"));
        s.valid_text[va::ERROR_TEXT].set(TextEdit::new("One to five, please."));
        run(Cmd::Valid(ValidCmd::Save));
        assert!(!s.valid.get_cloned().open);
        assert!(!s.doc.borrow_mut().type_into(4, 1, "9"));
        assert_eq!(s.doc.borrow().status, "One to five, please.");
        // Opened again on a cell of it: it changes that rule, and can delete it.
        run(Cmd::Data(DataCmd::Validation));
        assert!(texts().iter().any(|x| x == "Change Validation"));
        assert!(texts().iter().any(|x| x == "Delete Rule"));
        assert_eq!(s.valid_text[va::B].get_cloned().text(), "5");
        run(Cmd::Valid(ValidCmd::Remove));
        assert!(s.doc.borrow().wb.validations().is_empty());
        assert!(s.doc.borrow_mut().type_into(4, 1, "9"));
    }

    #[test]
    fn an_edge_of_selected_whole_columns_sizes_them_all() {
        use pergola::widgets::GridSource;
        let mut d = Doc::new("w");
        d.type_into(0, 2, "a rather long entry here");
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let rows = s.source.rows();
        let cols = CellRange { r0: 0, c0: 1, r1: rows - 1, c1: 3 };
        assert_eq!(sized_span(&cols, false, 2, &*s.source), (1, 3));
        // An edge outside them, or a selection not of whole columns: one.
        assert_eq!(sized_span(&cols, false, 5, &*s.source), (5, 5));
        assert_eq!(sized_span(&CellRange { r1: 9, ..cols }, false, 2, &*s.source), (2, 2));
        assert_eq!(sized_span(&CellRange { r0: 4, c0: 0, r1: 6, c1: s.source.cols() - 1 }, true, 5, &*s.source), (4, 6));
        let mut d = s.doc.borrow_mut();
        d.size_preview(false, 1, 3, 100.0);
        d.size_done();
        assert!((1..=3).all(|c| d.wb.sheet(0).col_sizes.size(c) == 100.0));
        assert!(d.undo());
        assert!((1..=3).all(|c| d.wb.sheet(0).col_sizes.size(c) == 64.0));
    }

    #[test]
    fn a_double_click_on_the_fill_handle_fills_down_beside_the_data() {
        let mut d = Doc::new("f");
        for r in 0..5 {
            d.type_into(r, 0, &format!("{}", r + 1));
        }
        d.type_into(0, 1, "=A1*2");
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let mut g = s.grid.get_cloned();
        g.select(0, 1);
        s.grid.set(g);
        let mut app = App::new(s.clone());
        app.tick();
        let handle = app.tree().iter().find_map(|(_, n)| match n { Node::Rect { rect, radius, .. } if *radius == 1.0 && rect.w() == 7.0 && rect.h() == 7.0 => Some(*rect), _ => None }).expect("the fill handle");
        let at = pergola::geom::Point::new(handle.x() + 4.0, handle.y() + 4.0);
        for _ in 0..2 {
            app.handle_event(Event::PointerDown { at });
            app.handle_event(Event::PointerUp { at });
            app.tick();
        }
        let d = s.doc.borrow();
        assert_eq!(d.wb.formula_text(officina_grid::CellAddr::new(0, 4, 1)).as_deref(), Some("=A5*2"));
        assert_eq!(d.wb.formula_text(officina_grid::CellAddr::new(0, 5, 1)), None);
        assert_eq!(s.grid.get_cloned().selection(), CellRange { r0: 0, c0: 1, r1: 4, c1: 1 });
        drop(d);
        // The fill options button under B5's right; pressed, it shows the ways.
        let tree = pergola::view::render(&s, pergola::theme::Semantic::LIGHT).0;
        assert!(tree.iter().any(|(_, n)| matches!(n, Node::Rect { rect, radius, .. } if *radius == 3.0 && rect.w() == 16.0 && rect.h() == 16.0)), "the fill options button");
        s.cmds.lock().unwrap().push(Cmd::FillOptions);
        s.take_cmds();
        let tree = pergola::view::render(&s, pergola::theme::Semantic::LIGHT).0;
        let texts: Vec<String> = tree.iter().filter_map(|(_, n)| if let Node::Text { content, .. } = n { Some(content.clone()) } else { None }).collect();
        assert!(texts.iter().any(|t| t == "Fill Series"), "{texts:?}");
    }

    #[test]
    fn a_list_cell_s_button_and_alt_down_open_its_list() {
        use officina_grid::condfmt::CmpOp;
        use officina_grid::validation::{Allow, Validation};
        let mut d = Doc::new("v");
        let f = d.wb.validation_formula("\"Yes,No\"", 0, (1, 1)).unwrap();
        d.wb.add_validation(Validation::new(0, vec![officina_grid::Rect { sheet: 0, r0: 1, c0: 1, r1: 5, c1: 1 }], Allow::List, CmpOp::Between, Some(f), None)).unwrap();
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let buttons = |t: &pergola::NodeTree| t.iter().filter_map(|(_, n)| match n { Node::Rect { rect, radius, .. } if *radius == 3.0 && rect.w() == 16.0 && rect.h() == 16.0 => Some(*rect), _ => None }).collect::<Vec<_>>();
        // No button away from the rule's cells.
        assert!(buttons(&pergola::view::render(&s, pergola::theme::Semantic::LIGHT).0).is_empty());
        let mut g = s.grid.get_cloned();
        g.select(2, 1);
        s.grid.set(g);
        let mut app = App::new(s.clone());
        app.tick();
        let b = buttons(app.tree());
        assert_eq!(b.len(), 1, "{b:?}");
        let at = pergola::geom::Point::new(b[0].x() + 8.0, b[0].y() + 8.0);
        app.handle_event(Event::PointerDown { at });
        app.handle_event(Event::PointerUp { at });
        app.tick();
        s.take_cmds();
        let p = s.list.get_cloned();
        assert!(p.open && (p.row, p.col) == (2, 1) && p.items == ["Yes", "No"], "{p:?}");
        s.cmds.lock().unwrap().push(Cmd::ListCancel);
        s.take_cmds();
        // Alt+Down does the same.
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Down, modifiers: Modifiers { alt: true, ..Modifiers::default() }, chars: String::new() });
        app.tick();
        s.take_cmds();
        assert!(s.list.get_cloned().open);
        assert_eq!(s.grid.get_cloned().cursor, (2, 1));
    }

    #[test]
    fn a_slicer_on_the_sheet_filters_its_pivot_when_pressed() {
        let (mut d, _) = Doc::from_csv("s.csv", b"Region,Sales\nEast,1\nWest,2\nEast,4\n").unwrap();
        let mut p = officina_grid::pivot::Pivot::new("P", officina_grid::Rect { sheet: 0, r0: 0, c0: 0, r1: 3, c1: 1 }, officina_grid::CellAddr::new(0, 0, 3));
        p.rows = vec![officina_grid::pivot::PivotField::new(0)];
        p.data = vec![officina_grid::pivot::DataField { field: 1, agg: officina_grid::pivot::Agg::Sum, name: None, show_as: Default::default() }];
        let op = d.wb.pivot_op(None, Some(p)).unwrap();
        d.run("t", vec![op]);
        crate::pivottools::run(&mut d, (1, 3), "slicer Region at H2").unwrap();
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let floats = || pergola::widgets::GridSource::floats(&*s.source, [0.0, 0.0, 1400.0, 800.0], &pergola::theme::Semantic::LIGHT);
        let slicer: Vec<_> = floats().into_iter().filter_map(|f| crate::source::slicer_key(f.key).map(|k| (k, f.pressable))).collect();
        // The frame and a button for East and West; no clear button yet.
        assert_eq!(slicer.iter().filter(|(_, p)| *p).count(), 2, "{slicer:?}");
        let west = slicer.iter().find(|((_, _, b), _)| *b == 1).unwrap().0;
        s.cmds.lock().unwrap().push(Cmd::SlicerPress(crate::source::KEY_SLICER | u64::from(west.2)));
        s.take_cmds();
        assert_eq!(s.doc.borrow().wb.get(officina_grid::CellAddr::new(0, 1, 3)), officina_grid::Value::str("West"));
        assert!(floats().iter().any(|f| crate::source::slicer_key(f.key).is_some_and(|k| k.2 == crate::source::SLICER_CLEAR)));
        s.cmds.lock().unwrap().push(Cmd::SlicerPress(crate::source::KEY_SLICER | u64::from(crate::source::SLICER_CLEAR)));
        s.take_cmds();
        assert_eq!(s.doc.borrow().wb.get(officina_grid::CellAddr::new(0, 1, 3)), officina_grid::Value::str("East"));
    }

    #[test]
    fn invalid_data_is_circled_until_turned_off() {
        use officina_grid::condfmt::CmpOp;
        use officina_grid::validation::{Allow, Validation};
        let (mut d, _) = Doc::from_csv("c.csv", b"5\n12\n7\n30\n").unwrap();
        let f = d.wb.validation_formula("10", 0, (0, 0)).unwrap();
        d.wb.add_validation(Validation::new(0, vec![officina_grid::Rect { sheet: 0, r0: 0, c0: 0, r1: 9, c1: 0 }], Allow::Whole, CmpOp::LessOrEqual, Some(f), None)).unwrap();
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let rings = || {
            let fl = pergola::widgets::GridSource::floats(&*s.source, [0.0, 0.0, 1000.0, 600.0], &pergola::theme::Semantic::LIGHT);
            fl.iter().find(|f| f.key == 1 << 58).map(|f| f.nodes.len())
        };
        assert_eq!(rings(), None);
        s.cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::CircleInvalid));
        s.take_cmds();
        assert_eq!(s.doc.borrow().status, "2 cells break their rules; they are circled.");
        assert!(rings().is_some_and(|n| n >= 2));
        // Fixed, a cell's ring goes; turned off, they all go.
        s.doc.borrow_mut().type_into(1, 0, "3");
        assert_eq!(s.doc.borrow().wb.invalid_cells(&officina_grid::Rect { sheet: 0, r0: 0, c0: 0, r1: 9, c1: 0 }, 10, 100).len(), 1);
        s.cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::CircleInvalid));
        s.take_cmds();
        assert_eq!(rings(), None);
    }

    #[test]
    fn closing_with_changes_asks_first() {
        let (d, _) = Doc::from_csv("sums.csv", b"a,1\n").unwrap();
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let texts = || {
            let (tree, _) = pergola::view::render(&s, pergola::theme::Semantic::LIGHT);
            tree.iter().filter_map(|(_, n)| if let Node::Text { content, .. } = n { Some(content.clone()) } else { None }).collect::<Vec<String>>()
        };
        s.closing.set(true);
        let t = texts();
        for want in ["Save the changes to “sums.csv” before closing?", "Don't Save", "Cancel", "Save"] {
            assert!(t.iter().any(|x| x == want), "{want} missing from {t:?}");
        }
        s.cmds.lock().unwrap().push(Cmd::CloseCancel);
        assert!(s.take_cmds().is_empty());
        assert!(!s.closing.get());
        for c in [Cmd::CloseSave, Cmd::CloseDiscard] {
            s.closing.set(true);
            s.cmds.lock().unwrap().push(c);
            assert_eq!(s.take_cmds(), [c]);
            assert!(!s.closing.get());
        }
    }

    #[test]
    fn a_filter_column_takes_a_condition() {
        use crate::data::{filter_cond, cond_fields};
        let s = sheets_of(b"Fruit,Qty\npear,3\napple,10\nfig,7\napricot,1\n");
        let hidden = |s: &Sheets| (1..=4).filter(|&r| s.doc.borrow().wb.sheet(0).row_hidden(r)).collect::<Vec<u32>>();
        let cond = |s: &Sheets, col: u32, kind: usize, a: &str, b: &str| {
            s.cmds.lock().unwrap().push(Cmd::FilterOpen(0, col));
            s.cmds.lock().unwrap().push(Cmd::FilterCond(kind));
            s.take_cmds();
            s.filter_a.set(TextEdit::new(a));
            s.filter_b.set(TextEdit::new(b));
            s.cmds.lock().unwrap().push(Cmd::FilterApply);
            s.take_cmds();
        };
        s.cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::Filter));
        s.take_cmds();
        // Greater than 5 keeps 10 and 7.
        cond(&s, 1, 3, "5", "");
        assert_eq!(hidden(&s), [1, 4], "{}", s.doc.borrow().status);
        // Opened again, the panel shows it.
        s.cmds.lock().unwrap().push(Cmd::FilterOpen(0, 1));
        s.take_cmds();
        assert_eq!((s.filter.get_cloned().cond, s.filter_a.get_cloned().text().to_string()), (3, "5".to_string()));
        // Between 3 and 7 (either way round), top 2, bottom 1.
        cond(&s, 1, 7, "7", "3");
        assert_eq!(hidden(&s), [2, 4]);
        cond(&s, 1, 8, "2", "");
        assert_eq!(hidden(&s), [1, 4]);
        cond(&s, 1, 9, "1", "");
        assert_eq!(hidden(&s), [1, 2, 3]);
        // Text: begins with "ap" (ignoring case), on the other column with Qty cleared.
        s.cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::ShowAll));
        s.take_cmds();
        cond(&s, 0, 12, "AP", "");
        assert_eq!(hidden(&s), [1, 3]);
        cond(&s, 0, 15, "p", "");
        assert_eq!(hidden(&s), [1, 2, 4]);
        // Refusals say why and keep the panel open.
        s.cmds.lock().unwrap().push(Cmd::FilterOpen(0, 1));
        s.cmds.lock().unwrap().push(Cmd::FilterCond(7));
        s.take_cmds();
        s.filter_a.set(TextEdit::new("x"));
        s.filter_b.set(TextEdit::new("3"));
        s.cmds.lock().unwrap().push(Cmd::FilterApply);
        s.take_cmds();
        assert!(s.filter.get_cloned().open && s.doc.borrow().status.contains("two numbers"));
        let (tree, _) = pergola::view::render(&s, pergola::theme::Semantic::LIGHT);
        let texts: Vec<String> = tree.iter().filter_map(|(_, n)| if let Node::Text { content, .. } = n { Some(content.clone()) } else { None }).collect();
        assert!(["Between", "and", "Numbers compare as numbers, other text as text."].iter().all(|w| texts.iter().any(|t| t == w)), "{texts:?}");
        assert!(!texts.iter().any(|t| t == "Select All"));
        assert!(filter_cond(10, "150", "").is_err() && filter_cond(3, "", "").is_err());
        // Two conditions: Qty > 5 or < 2 keeps 10, 7 and 1; with And, nothing in between.
        s.cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::ShowAll));
        s.take_cmds();
        s.cmds.lock().unwrap().push(Cmd::FilterOpen(0, 1));
        s.cmds.lock().unwrap().push(Cmd::FilterCond(3));
        s.cmds.lock().unwrap().push(Cmd::FilterJoin(true));
        s.cmds.lock().unwrap().push(Cmd::FilterCond2(5));
        s.take_cmds();
        s.filter_a.set(TextEdit::new("5"));
        s.filter_c.set(TextEdit::new("2"));
        let (tree, _) = pergola::view::render(&s, pergola::theme::Semantic::LIGHT);
        assert!(tree.iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content == "Or")));
        s.cmds.lock().unwrap().push(Cmd::FilterApply);
        s.take_cmds();
        assert_eq!(hidden(&s), [1], "{}", s.doc.borrow().status);
        // Opened again, both show, and And on text: begins with a, contains r.
        s.cmds.lock().unwrap().push(Cmd::FilterOpen(0, 1));
        s.take_cmds();
        let p = s.filter.get_cloned();
        assert_eq!((p.cond, p.cond2, p.or, s.filter_a.get_cloned().text().to_string(), s.filter_c.get_cloned().text().to_string()), (3, 5, true, "5".into(), "2".into()));
        let pc = crate::data::PanelCond { kind: 12, a: "a".into(), kind2: 14, c: "r".into(), ..Default::default() };
        assert_eq!(crate::data::panel_cond(&crate::data::filter_cond2(&pc).unwrap()), Some(pc));
        assert!(crate::data::filter_cond2(&crate::data::PanelCond { kind: 8, a: "2".into(), kind2: 3, c: "1".into(), ..Default::default() }).is_err());
        s.cmds.lock().unwrap().push(Cmd::FilterCancel);
        s.take_cmds();
        // Date is: a choice of dates, not typed.
        let d = sheets_of(b"When,Qty\nx,1\nx,2\nx,3\nx,4\n");
        for (r, t) in ["2026-03-04", "2026-07-01", "2025-03-30", "soon"].iter().enumerate() {
            assert!(d.doc.borrow_mut().type_into(r as u32 + 1, 0, t));
        }
        d.cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::Filter));
        d.take_cmds();
        d.cmds.lock().unwrap().push(Cmd::FilterOpen(0, 0));
        d.cmds.lock().unwrap().push(Cmd::FilterCond(crate::data::DATE_COND));
        d.take_cmds();
        let (tree, _) = pergola::view::render(&d, pergola::theme::Semantic::LIGHT);
        assert!(tree.iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content == "Choose a date")));
        d.cmds.lock().unwrap().push(Cmd::FilterApply);
        d.take_cmds();
        assert!(d.filter.get_cloned().open && d.doc.borrow().status.contains("Choose a date"));
        let march = crate::data::DATE_RULES.iter().position(|(l, _)| *l == "March").unwrap();
        d.cmds.lock().unwrap().push(Cmd::FilterDate(march));
        d.cmds.lock().unwrap().push(Cmd::FilterApply);
        d.take_cmds();
        assert_eq!(hidden(&d), [2, 4], "{}", d.doc.borrow().status);
        d.cmds.lock().unwrap().push(Cmd::FilterOpen(0, 0));
        d.take_cmds();
        assert_eq!((d.filter.get_cloned().cond, d.filter_a.get_cloned().text().to_string()), (crate::data::DATE_COND, "M3".into()));
        // This year follows the day it is applied.
        let year = officina_grid::Workbook::new().date_system().ymd(officina_grid::Workbook::new().date_system().now()).map(|y| y.0);
        assert!(crate::data::filter_cond(crate::data::DATE_COND, "thisYear", "").is_ok() && year.is_some());
        assert!(crate::data::filter_cond(crate::data::DATE_COND, "someday", "").is_err());
        // Above and below the average (5.25) take nothing typed.
        s.cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::ShowAll));
        s.take_cmds();
        cond(&s, 1, 16, "", "");
        assert_eq!(hidden(&s), [1, 4], "{}", s.doc.borrow().status);
        cond(&s, 1, 17, "", "");
        assert_eq!(hidden(&s), [2, 3]);
        assert!(!crate::data::filter_cond_typed(16) && crate::data::filter_cond_typed(3));
        let x = officina_convert::xlsx::write(&s.doc.borrow().wb, Vec::new()).unwrap();
        let (back, _) = officina_convert::xlsx::read(&x).unwrap();
        assert_eq!(back.sheet(0).filter.as_ref().map(|f| f.conds.clone()), Some(vec![(1, officina_grid::filter::Cond::Average { below: true })]));
        // Each condition the panel makes reads back as itself.
        for (k, a, b) in [(1, "4", ""), (2, "pear", ""), (4, "2.5", ""), (6, "x", ""), (7, "1", "9"), (8, "3", ""), (11, "10", ""), (12, "a", ""), (13, "b", ""), (14, "c", ""), (15, "d", ""), (16, "", ""), (17, "", ""), (crate::data::DATE_COND, "lastWeek", ""), (crate::data::DATE_COND, "Q2", "")] {
            assert_eq!(cond_fields(&filter_cond(k, a, b).unwrap()), Some((k, a.to_string(), b.to_string())), "{k}");
        }
    }

    #[test]
    fn a_table_total_row_sums_the_shown_rows_and_goes_again() {
        use crate::data::DataCmd;
        let s = sheets_of(b"Item,Qty,Price\na,2,10\nb,3,20\n");
        select(&s, (0, 0), (2, 2));
        data(&s, DataCmd::FormatAsTable);
        select(&s, (1, 1), (1, 1));
        let msg = data(&s, DataCmd::TotalRow);
        assert!(msg.contains("has a total row"), "{msg}");
        assert_eq!([shown(&s, 3, 0), shown(&s, 3, 1), shown(&s, 3, 2)], ["Total", "5", "30"]);
        assert_eq!(s.doc.borrow().wb.input(officina_grid::addr::CellAddr::new(0, 3, 1)), officina_grid::Input::Formula("=SUBTOTAL(109,Table1[Qty])".into()));
        {
            let d = s.doc.borrow();
            let t = d.wb.table_at(0, 1, 1).unwrap();
            assert!(t.totals && t.rect.r1 == 3);
        }
        // Each total cell takes another function, shown checked in the menu.
        select(&s, (3, 2), (3, 2));
        let totals = |s: &Sheets| crate::data::menu(&s.doc.borrow(), s.grid.get_cloned().selection(), s.grid.get_cloned().cursor).into_iter().filter(|(m, _)| m.label.starts_with("Total: ")).map(|(m, _)| (m.label.clone(), m.mark == pergola::widgets::Mark::Radio(true))).collect::<Vec<_>>();
        assert_eq!(totals(&s).len(), crate::data::TOTAL_FUNCTIONS.len());
        assert!(totals(&s).contains(&("Total: Sum".into(), true)));
        assert_eq!(data(&s, DataCmd::TotalFn(1)), "Average of Price's shown rows.");
        assert_eq!(shown(&s, 3, 2), "15");
        assert!(totals(&s).contains(&("Total: Average".into(), true)) && totals(&s).contains(&("Total: Sum".into(), false)));
        data(&s, DataCmd::TotalFn(4));
        assert_eq!(shown(&s, 3, 2), "20");
        data(&s, DataCmd::TotalFn(2));
        assert_eq!(shown(&s, 3, 2), "2");
        data(&s, DataCmd::TotalFn(0));
        assert_eq!(shown(&s, 3, 2), "");
        assert!(totals(&s).contains(&("Total: None".into(), true)));
        assert!(s.doc.borrow_mut().undo());
        assert_eq!(shown(&s, 3, 2), "2");
        // The cell's own list (its drop button, or Alt+Down) offers the same.
        select(&s, (3, 2), (3, 2));
        s.cmds.lock().unwrap().push(Cmd::Data(DataCmd::ChooseFromList));
        s.take_cmds();
        let lp = s.list.get_cloned();
        assert!(lp.open && lp.kind == ListKind::Total && lp.items.len() == crate::data::TOTAL_FUNCTIONS.len());
        s.list_search.set(TextEdit::new("max"));
        s.cmds.lock().unwrap().push(Cmd::ListPick(0));
        s.take_cmds();
        assert_eq!(shown(&s, 3, 2), "20");
        assert!(crate::source::total_cell(&s.doc.borrow().wb, officina_grid::CellAddr::new(0, 3, 2)) && !crate::source::total_cell(&s.doc.borrow().wb, officina_grid::CellAddr::new(0, 2, 2)));
        // Only in the total row.
        select(&s, (1, 2), (1, 2));
        assert!(totals(&s).is_empty() && data(&s, DataCmd::TotalFn(1)).contains("total row first"));
        select(&s, (1, 1), (1, 1));
        assert!(data(&s, DataCmd::TotalRow).contains("no total row"));
        assert_eq!(shown(&s, 3, 1), "");
        assert!(!s.doc.borrow().wb.table_at(0, 1, 1).unwrap().totals);
        // A full row under the table is kept.
        s.doc.borrow_mut().type_into(3, 2, "note");
        assert!(data(&s, DataCmd::TotalRow).contains("isn't empty"));
    }

    #[test]
    fn a_filter_column_s_values_are_chosen_from_a_list() {
        let (mut d, _) = Doc::from_csv("t.csv", b"Fruit,Qty\npear,3\napple,10\nfig,7\napple,1\n").unwrap();
        d.wb.recalc();
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let hidden = |s: &Sheets| (1..=4).filter(|&r| s.doc.borrow().wb.sheet(0).row_hidden(r)).collect::<Vec<u32>>();
        s.cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::Filter));
        s.cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::ChooseValues));
        s.take_cmds();
        let p = s.filter.get_cloned();
        assert!(p.open, "{}", s.doc.borrow().status);
        assert_eq!((p.title.as_str(), p.values.iter().map(|v| (v.0.as_str(), v.1)).collect::<Vec<_>>(), p.on.clone()), ("A · Fruit", vec![("apple", 2), ("fig", 1), ("pear", 1)], vec![true; 3]));
        // A click on apple's row lets it go; Apply hides both apples, one undo step.
        let mut app = App::new(s.clone());
        app.tick();
        let (x0, ly) = (1200.0 - FILTER_W + 1.0, TOOLBAR_H + FORMULA_H + 160.0);
        let at = pergola::geom::Point::new(x0 + 12.0 + 8.0, ly + 4.0 + 8.0);
        app.handle_event(Event::PointerDown { at });
        app.handle_event(Event::PointerUp { at });
        app.tick();
        s.take_cmds();
        assert_eq!(s.filter.get_cloned().on, [false, true, true]);
        assert_eq!(s.grid.get_cloned().cursor, (0, 0), "the press stayed off the grid");
        s.cmds.lock().unwrap().push(Cmd::FilterApply);
        s.take_cmds();
        assert!(!s.filter.get_cloned().open);
        assert_eq!(hidden(&s), [2, 4]);
        // Opened again, it shows the filter's choice; the search narrows Clear.
        s.choose_values(0);
        assert_eq!(s.filter.get_cloned().on, [false, true, true]);
        s.filter_search.set(TextEdit::new("PE"));
        s.cmds.lock().unwrap().push(Cmd::FilterAll(false));
        s.cmds.lock().unwrap().push(Cmd::FilterApply);
        s.take_cmds();
        assert_eq!(hidden(&s), [1, 2, 4]);
        // Choosing nothing is refused; choosing everything drops the condition.
        s.choose_values(0);
        s.cmds.lock().unwrap().push(Cmd::FilterAll(false));
        s.cmds.lock().unwrap().push(Cmd::FilterApply);
        s.take_cmds();
        assert!(s.filter.get_cloned().open);
        assert_eq!(s.doc.borrow().status, "Choose at least one value to show.");
        s.cmds.lock().unwrap().push(Cmd::FilterAll(true));
        s.cmds.lock().unwrap().push(Cmd::FilterApply);
        s.take_cmds();
        assert!(hidden(&s).is_empty());
        assert!(s.doc.borrow().wb.sheet(0).filter.as_ref().unwrap().conds.is_empty());
        assert!(s.doc.borrow_mut().undo());
        assert_eq!(hidden(&s), [1, 2, 4]);
        // Cancel keeps the filter as it is.
        s.choose_values(0);
        s.cmds.lock().unwrap().push(Cmd::FilterAll(true));
        s.cmds.lock().unwrap().push(Cmd::FilterCancel);
        s.take_cmds();
        assert_eq!(hidden(&s), [1, 2, 4]);
    }

    #[test]
    fn conditional_formats_are_made_in_the_panel() {
        let (mut d, _) = Doc::from_csv("t.csv", b"Qty\n3\n10\n7\n1\n").unwrap();
        d.wb.recalc();
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let mut g = s.grid.get_cloned();
        g.anchor = (1, 0);
        g.cursor = (4, 0);
        s.grid.set(g);
        let texts = || {
            let (tree, _) = pergola::view::render(&s, pergola::theme::Semantic::LIGHT);
            tree.iter().filter_map(|(_, n)| if let Node::Text { content, .. } = n { Some(content.clone()) } else { None }).collect::<Vec<String>>()
        };
        let run = |c: CondCmd| {
            s.cmds.lock().unwrap().push(Cmd::Cond(c));
            s.take_cmds();
        };
        // No rules yet: the panel opens on a new rule over the selection.
        s.cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::CondFormats));
        s.take_cmds();
        let p = s.cond.get_cloned();
        assert!(p.open && p.editor.is_some());
        assert_eq!(s.cond_range.get_cloned().text(), "A2:A5");
        let t = texts();
        for want in ["New Rule", "Format cells by", "Cell Value", "between", "Look", "Light Red Fill with Dark Red Text", "Save"] {
            assert!(t.iter().any(|x| x == want), "{want} missing from {t:?}");
        }
        // Greater than 5, green.
        run(CondCmd::Choice(4));
        run(CondCmd::Look(2));
        s.cond_a.set(TextEdit::new("5"));
        run(CondCmd::Save);
        let p = s.cond.get_cloned();
        assert!(p.editor.is_none(), "{}", p.error);
        let fill = |r: u32| s.doc.borrow().wb.look(officina_grid::CellAddr::new(0, r, 0)).dxf.fill;
        assert_eq!((fill(1), fill(2), fill(3), fill(4)), (None, Some(0xC6EFCE), Some(0xC6EFCE), None));
        let t = texts();
        assert!(t.iter().any(|x| x == "Cell value greater than 5"), "{t:?}");
        // A data bar as a second rule, then the first rule changed to less than 5.
        run(CondCmd::New);
        run(CondCmd::Kind(9));
        assert!(texts().iter().any(|x| x == "Blue"));
        run(CondCmd::Choice(1));
        run(CondCmd::Save);
        assert_eq!(crate::condfmt::entries(&s.doc.borrow().wb, s.cond.get_cloned().sel.unwrap()).len(), 2);
        assert!(s.doc.borrow().wb.look(officina_grid::CellAddr::new(0, 2, 0)).bar.is_some());
        // A click on the second row picks it, and stays off the grid.
        let mut app = App::new(s.clone());
        app.tick();
        let at = pergola::geom::Point::new(1200.0 - COND_W + 40.0, TOOLBAR_H + FORMULA_H + 58.0 + COND_ROW_H + 12.0);
        app.handle_event(Event::PointerDown { at });
        app.handle_event(Event::PointerUp { at });
        app.tick();
        s.take_cmds();
        assert_eq!(s.cond.get_cloned().picked, Some(1));
        assert_eq!(s.grid.get_cloned().cursor, (4, 0));
        run(CondCmd::Edit);
        assert_eq!(s.cond_a.get_cloned().text(), "5");
        run(CondCmd::Choice(5));
        run(CondCmd::Save);
        assert_eq!((fill(1), fill(2), fill(4)), (Some(0xC6EFCE), None, Some(0xC6EFCE)));
        // A bad value says why and keeps the editor open.
        run(CondCmd::Edit);
        s.cond_a.set(TextEdit::new("=SUM("));
        run(CondCmd::Save);
        assert!(!s.cond.get_cloned().error.is_empty());
        assert!(texts().contains(&s.cond.get_cloned().error));
        run(CondCmd::Back);
        // Up, delete, and each step undoes.
        run(CondCmd::Up);
        assert_eq!(s.cond.get_cloned().picked, Some(0));
        assert!(matches!(s.doc.borrow().wb.cond_formats()[0].rules[0].kind, officina_grid::condfmt::RuleKind::CellIs { .. }));
        run(CondCmd::Delete);
        assert_eq!(s.doc.borrow().wb.cond_formats().len(), 1);
        run(CondCmd::Close);
        assert!(!s.cond.get_cloned().open);
        for _ in 0..5 {
            assert!(s.doc.borrow_mut().undo());
        }
        assert!(s.doc.borrow().wb.cond_formats().is_empty());
    }

    #[test]
    fn rows_nobody_sized_grow_for_typed_lines() {
        let (d, _) = Doc::from_csv("t.csv", b"a,1\nb,2\n").unwrap();
        let grid = Mutable::new(GridState::default());
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), grid, Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let height = |r| s.doc.borrow().wb.sheet(0).row_sizes.size(r);
        let commit = |row, text: &str| Sheets::act(&s.doc, &s.source, &s.rev, GridAction::Commit { row, col: 0, text: text.into() });
        commit(4, "one\ntwo\nthree");
        assert!(height(4) > 40.0, "{}", height(4));
        // One undo takes the text and the height back.
        assert!(s.doc.borrow_mut().undo());
        assert_eq!((height(4), s.doc.borrow().wb.value(0, 4, 0)), (20.0, officina_grid::Value::Empty));
        // One line: no change. A row sized by hand stays as it was.
        commit(5, "short");
        assert_eq!(height(5), 20.0);
        s.doc.borrow_mut().size_preview(true, 6, 6, 30.0);
        s.doc.borrow_mut().size_done();
        commit(6, "one\ntwo\nthree");
        assert_eq!(height(6), 30.0);
        // A grown row shrinks back when its text needs less.
        commit(4, "one\ntwo\nthree");
        assert!(height(4) > 40.0);
        commit(4, "one\ntwo");
        assert!(height(4) > 20.0 && height(4) < 40.0, "{}", height(4));
        commit(4, "one");
        assert_eq!(height(4), 20.0);
        // Cleared, too.
        commit(4, "one\ntwo");
        Sheets::act(&s.doc, &s.source, &s.rev, GridAction::Clear(pergola::widgets::CellRange { r0: 4, c0: 0, r1: 4, c1: 0 }));
        assert_eq!(height(4), 20.0);
    }

    #[test]
    fn a_second_window_keeps_its_own_sheet_cursor_and_scroll() {
        use crate::app::WindowCmd;
        let mut d = Doc::new("Book");
        d.wb.add_sheet("Plan").unwrap();
        d.wb.set_value(officina_grid::CellAddr::new(1, 0, 0), officina_grid::Value::Num(7.0));
        let grid = Mutable::new(GridState::default());
        let scroll = Mutable::new(ScrollState::default());
        let s = Sheets::new(d, scroll.clone(), grid.clone(), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let run = |w: WindowCmd| {
            s.cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::Window(w)));
            s.take_cmds();
            s.doc.borrow().status.clone()
        };
        let texts = || pergola::view::render(&s, pergola::theme::Semantic::LIGHT).0.iter().filter_map(|(_, n)| if let Node::Text { content, .. } = n { Some(content.clone()) } else { None }).collect::<Vec<_>>();
        assert!(run(WindowCmd::Switch).contains("New Window first"));
        let whole = Sheets::grid_rect(1200.0, 800.0);
        assert_eq!(s.work_rect(1200.0, 800.0), whole);
        assert!(run(WindowCmd::New).contains("second window"));
        let half = s.work_rect(1200.0, 800.0);
        assert!(half.w() < whole.w() / 2.0 + 1.0 && half.x() == whole.x(), "{half:?}");
        assert!(texts().iter().any(|t| t == "Book:1 — Sheet1") && texts().iter().any(|t| t == "Book:2 — Sheet1"));
        // This window moves to Plan at B3; the other stays on Sheet1 at A1.
        s.doc.borrow_mut().sheet = 1;
        let mut g = grid.get_cloned();
        g.select(2, 1);
        grid.set(g);
        assert!(texts().iter().any(|t| t == "Book:1 — Plan"));
        assert_eq!(run(WindowCmd::Switch), "Window 2.");
        assert_eq!((s.doc.borrow().sheet, grid.get_cloned().cursor), (0, (0, 0)));
        let now = s.work_rect(1200.0, 800.0);
        assert!(now.x() > whole.x(), "the active window is now the right one: {now:?}");
        assert_eq!(run(WindowCmd::Switch), "Window 1.");
        assert_eq!((s.doc.borrow().sheet, grid.get_cloned().cursor), (1, (2, 1)));
        // Stacked, then scrolling together.
        run(WindowCmd::Stacked);
        let top = s.work_rect(1200.0, 800.0);
        assert!(top.w() == whole.w() && top.h() < whole.h() / 2.0);
        run(WindowCmd::Sync);
        let mut st = scroll.get();
        st.physics.set_position(400.0);
        scroll.set(st);
        texts();
        let twin_y = s.twin.borrow().as_ref().unwrap().scroll.get().physics.y;
        assert_eq!(twin_y, 400.0);
        // Editing: no switch until the cell is done.
        let mut g = grid.get_cloned();
        g.edit = Some(pergola::text_edit::TextEdit::new("5"));
        grid.set(g);
        assert!(run(WindowCmd::Switch).contains("Finish the cell"));
        assert_eq!(run(WindowCmd::Close), "One window.");
        assert_eq!(s.work_rect(1200.0, 800.0), whole);
    }

    #[test]
    fn the_custom_lists_panel_opens_and_closes() {
        let s = Sheets::new(Doc::new("l"), Mutable::new(ScrollState::default()), Mutable::new(GridState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let run = |c: Cmd| {
            s.cmds.lock().unwrap().push(c);
            s.take_cmds();
        };
        let texts = || pergola::view::render(&s, pergola::theme::Semantic::LIGHT).0.iter().filter_map(|(_, n)| if let Node::Text { content, .. } = n { Some(content.clone()) } else { None }).collect::<Vec<_>>();
        assert!(!texts().iter().any(|t| t == "Custom lists"));
        run(Cmd::Data(crate::data::DataCmd::CustomLists));
        assert!(s.lists_open.get() && texts().iter().any(|t| t == "Custom lists"));
        // A list no longer there: nothing happens.
        run(Cmd::ListsForget(999));
        run(Cmd::ListsClose);
        assert!(!s.lists_open.get());
    }

    #[test]
    fn flash_fill_fills_a_column_by_its_examples() {
        let (d, _) = Doc::from_csv("t.csv", b"Name,Last\nAda Lovelace,Lovelace\nAlan Turing,\nGrace Hopper,\n").unwrap();
        let grid = Mutable::new(GridState::default());
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), grid.clone(), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let mut g = grid.get_cloned();
        g.select(2, 1);
        grid.set(g);
        s.cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::FlashFill));
        s.take_cmds();
        let v = |r| s.doc.borrow().wb.value(0, r, 1).display();
        assert_eq!((v(0), v(2), v(3)), ("Last".to_string(), "Turing".to_string(), "Hopper".to_string()));
        assert_eq!(s.doc.borrow().status, "Flash Fill filled 2 cells.");
        assert!(s.doc.borrow_mut().undo());
        assert_eq!(v(2), "");
    }

    #[test]
    fn a_fill_offers_its_options_by_the_filled_area() {
        use pergola::widgets::GridSource;
        let (d, _) = Doc::from_csv("t.csv", b"1\n2\n").unwrap();
        let grid = Mutable::new(GridState::default());
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), grid.clone(), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let run = |c: Cmd| {
            s.cmds.lock().unwrap().push(c);
            s.take_cmds();
        };
        let button = || s.source.floats([0.0, 0.0, 2000.0, 2000.0], &pergola::theme::Semantic::default()).into_iter().find(|f| f.key == crate::source::KEY_FILL).map(|f| f.at);
        assert!(button().is_none());
        let r = |r0, r1| officina_grid::addr::Rect { sheet: 0, r0, c0: 0, r1, c1: 0 };
        assert!(s.doc.borrow_mut().fill(r(0, 1), r(0, 4), false));
        // Under the right of A5.
        assert_eq!(button(), Some([65.0, 101.0, 16.0, 16.0]));
        run(Cmd::FillOptions);
        assert!(s.fill_menu.get().open);
        // Copy Cells from it: 1, 2, 1.
        run(Cmd::Data(crate::data::DataCmd::FillCopy));
        assert_eq!(s.doc.borrow().wb.value(0, 2, 0).display(), "1");
        assert!(button().is_some());
        // Any other edit: gone.
        s.doc.borrow_mut().type_into(9, 9, "x");
        assert!(button().is_none());
    }

    #[test]
    fn the_paste_special_bar_pastes_its_choices_together() {
        use crate::tabs::TabCmd;
        let (d, _) = Doc::from_csv("t.csv", b"1,10\n2,20\n").unwrap();
        let grid = Mutable::new(GridState::default());
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), grid.clone(), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let run = |c: Cmd| {
            s.cmds.lock().unwrap().push(c);
            s.take_cmds();
        };
        // A1:A2 copied; pasted onto B1 as values, added, turned: B1 11, C1 22.
        s.doc.borrow_mut().take_clip(officina_grid::addr::Rect { sheet: 0, r0: 0, c0: 0, r1: 1, c1: 0 }, false, "1\n2".into());
        let mut g = grid.get_cloned();
        g.select(0, 1);
        grid.set(g);
        // The menu names Excel's key (Ctrl+Alt+V, sent by the grid as PasteSpecial).
        let items = crate::data::menu(&s.doc.borrow(), grid.get_cloned().selection(), (0, 1));
        let it = items.iter().find(|(_, c)| *c == Some(crate::data::DataCmd::PasteSpecial)).map(|(m, _)| m.clone());
        assert_eq!(it.as_ref().and_then(|m| m.shortcut.as_deref()), Some("Ctrl+Alt+V"));
        assert!(it.is_some_and(|m| m.enabled));
        run(Cmd::Data(crate::data::DataCmd::PasteSpecial));
        assert_eq!(s.paste_bar.get().map(|p| p.what), Some(officina_grid::clip::What::All));
        for c in [TabCmd::PasteWhat(1), TabCmd::PasteOp(1), TabCmd::PasteTurn] {
            run(Cmd::Tab(c));
        }
        run(Cmd::Tab(TabCmd::PasteDone));
        assert!(s.paste_bar.get().is_none(), "{}", s.doc.borrow().status);
        let v = |r, c| s.doc.borrow().wb.value(0, r, c).display();
        assert_eq!((v(0, 1), v(0, 2), v(1, 1)), ("11".to_string(), "2".to_string(), "20".to_string()));
        assert_eq!(s.doc.borrow().status, "Paste Special: done.");
        // One undo step.
        assert!(s.doc.borrow_mut().undo());
        assert_eq!(v(0, 1), "10");
        // A refusal keeps the bar open: formats can't be added.
        run(Cmd::Data(crate::data::DataCmd::PasteSpecial));
        run(Cmd::Tab(TabCmd::PasteWhat(3)));
        run(Cmd::Tab(TabCmd::PasteOp(2)));
        run(Cmd::Tab(TabCmd::PasteDone));
        assert!(s.paste_bar.get().is_some());
        assert_eq!(s.doc.borrow().status, "Formats can't be added or multiplied.");
        run(Cmd::Tab(TabCmd::PasteCancel));
        assert!(s.paste_bar.get().is_none());
    }

    #[test]
    fn the_size_bar_sets_exact_heights_and_widths() {
        use crate::tabs::TabCmd;
        let (d, _) = Doc::from_csv("t.csv", b"a,1\nb,2\n").unwrap();
        let grid = Mutable::new(GridState::default());
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), grid.clone(), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let run = |c: Cmd| {
            s.cmds.lock().unwrap().push(c);
            s.take_cmds();
        };
        // Columns B:C selected: the bar holds B's width.
        let mut g = grid.get_cloned();
        g.select(0, 1);
        g.cursor = (0, 2);
        grid.set(g);
        run(Cmd::Data(crate::data::DataCmd::ColWidth));
        assert_eq!(s.size_bar.get(), Some((0, false, 1, 2)));
        assert_eq!(s.size_text.get_cloned().text(), "64");
        s.size_text.set(TextEdit::new("100"));
        run(Cmd::Tab(TabCmd::SizeDone));
        assert!(s.size_bar.get().is_none());
        let width = |c| s.doc.borrow().wb.sheet(0).col_sizes.size(c);
        assert_eq!((width(1), width(2), width(3)), (100.0, 100.0, 64.0));
        // One undo step.
        assert!(s.doc.borrow_mut().undo());
        assert_eq!(width(2), 64.0);
        // Rows; nonsense keeps the bar open with a note.
        run(Cmd::Data(crate::data::DataCmd::RowHeight));
        s.size_text.set(TextEdit::new("tall"));
        run(Cmd::Tab(TabCmd::SizeDone));
        assert!(s.size_bar.get().is_some() && s.doc.borrow().status.starts_with("Type a size"));
        s.size_text.set(TextEdit::new("40"));
        run(Cmd::Tab(TabCmd::SizeDone));
        assert_eq!(s.doc.borrow().wb.sheet(0).row_sizes.size(0), 40.0);
        // 0 hides.
        run(Cmd::Data(crate::data::DataCmd::RowHeight));
        s.size_text.set(TextEdit::new("0"));
        run(Cmd::Tab(TabCmd::SizeDone));
        assert!(s.doc.borrow().wb.sheet(0).row_hidden(0));
        // Excel's units: points for rows, characters for columns.
        let mut g = grid.get_cloned();
        g.select(1, 1);
        g.cursor = (1, 2);
        grid.set(g);
        run(Cmd::Data(crate::data::DataCmd::RowHeight));
        assert_eq!(s.doc.borrow().status, "20 px is 15 pt in Excel. Type px, or a size with pt.");
        s.size_text.set(TextEdit::new("30 pt"));
        run(Cmd::Tab(TabCmd::SizeDone));
        assert_eq!(s.doc.borrow().wb.sheet(0).row_sizes.size(1), 40.0);
        run(Cmd::Data(crate::data::DataCmd::ColWidth));
        assert!(s.doc.borrow().status.starts_with("64 px is 8.43 ch in Excel"), "{}", s.doc.borrow().status);
        s.size_text.set(TextEdit::new("10ch"));
        run(Cmd::Tab(TabCmd::SizeDone));
        assert_eq!(width(2), 75.0);
        assert_eq!((typed_px("12 ch", true), typed_px("1.5in", false), typed_px("-3", false)), (None, None, None));
    }

    #[test]
    fn links_are_inserted_followed_and_removed() {
        use crate::tabs::TabCmd;
        let (mut d, _) = Doc::from_csv("t.csv", b"a,1\nb,2\n").unwrap();
        d.wb.add_sheet("Totals").unwrap();
        d.wb.recalc();
        let grid = Mutable::new(GridState::default());
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), grid.clone(), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let run = |c: Cmd| {
            s.cmds.lock().unwrap().push(c);
            s.take_cmds();
        };
        let at = |r: u32, c: u32| {
            let mut g = grid.get_cloned();
            g.select(r, c);
            grid.set(g);
        };
        // A place on another sheet: the bar takes it without the #.
        at(0, 0);
        run(Cmd::Data(crate::data::DataCmd::Link));
        assert_eq!(s.linking.get(), Some((0, 0, 0)));
        s.link_text.set(TextEdit::new("Totals!C5"));
        run(Cmd::Tab(TabCmd::LinkDone));
        assert!(s.linking.get().is_none());
        assert_eq!(&*s.doc.borrow().wb.link(0, 0, 0).unwrap().target, "#Totals!C5");
        assert_eq!(pergola::widgets::GridSource::cell(&*s.source, 0, 0).unwrap().color, Some(pergola::theme::palette::info_600()));
        // With the cursor on it, where it goes shows beside the cell.
        let (tree, _) = pergola::view::render(&s, pergola::theme::Semantic::LIGHT);
        let shown: Vec<String> = tree.iter().filter_map(|(_, n)| if let Node::Text { content, .. } = n { Some(content.clone()) } else { None }).collect();
        assert!(shown.iter().any(|t| t == "Go to Totals!C5") && shown.iter().any(|t| t == "Ctrl+click to open"), "{shown:?}");
        run(Cmd::Data(crate::data::DataCmd::OpenLink));
        assert_eq!(s.doc.borrow().sheet, 1);
        assert_eq!(grid.get_cloned().cursor, (4, 2));
        // An address on an empty cell: https:// put in front, and shown.
        s.show_sheet(0);
        at(3, 0);
        run(Cmd::Data(crate::data::DataCmd::Link));
        s.link_text.set(TextEdit::new("example.org/x"));
        run(Cmd::Tab(TabCmd::LinkDone));
        let d = s.doc.borrow();
        assert_eq!(&*d.wb.link(0, 3, 0).unwrap().target, "https://example.org/x");
        assert_eq!(d.wb.value(0, 3, 0), officina_grid::Value::Str("https://example.org/x".into()));
        drop(d);
        // Without a press it isn't handed on.
        run(Cmd::Data(crate::data::DataCmd::OpenLink));
        assert!(s.doc.borrow().status.starts_with("Ctrl+click the cell"));
        // Not a link: refused, the bar stays.
        at(1, 0);
        run(Cmd::Data(crate::data::DataCmd::Link));
        s.link_text.set(TextEdit::new("not a link"));
        run(Cmd::Tab(TabCmd::LinkDone));
        assert!(s.linking.get().is_some());
        assert!(s.doc.borrow().wb.link(0, 1, 0).is_none());
        run(Cmd::Tab(TabCmd::LinkCancel));
        // Remove, then undo brings it back with its text.
        let mut g = grid.get_cloned();
        g.select(0, 0);
        g.cursor = (3, 1);
        grid.set(g);
        run(Cmd::Data(crate::data::DataCmd::RemoveLinks));
        assert_eq!(s.doc.borrow().status, "2 links removed.");
        assert!(s.doc.borrow().wb.links(0).is_empty());
        assert!(s.doc.borrow_mut().undo());
        assert_eq!(s.doc.borrow().wb.links(0).len(), 2);
    }

    #[test]
    fn comments_are_written_shown_beside_the_cell_edited_and_deleted() {
        use crate::tabs::TabCmd;
        let (mut d, _) = Doc::from_csv("t.csv", b"a,1\nb,2\n").unwrap();
        d.wb.recalc();
        let grid = Mutable::new(GridState::default());
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), grid.clone(), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let texts = || {
            let (tree, _) = pergola::view::render(&s, pergola::theme::Semantic::LIGHT);
            tree.iter().filter_map(|(_, n)| if let Node::Text { content, .. } = n { Some(content.clone()) } else { None }).collect::<Vec<String>>()
        };
        let run = |c: Cmd| {
            s.cmds.lock().unwrap().push(c);
            s.take_cmds();
        };
        let mut g = grid.get_cloned();
        g.select(1, 1);
        grid.set(g);
        run(Cmd::Data(crate::data::DataCmd::Comment));
        assert_eq!(s.commenting.get(), Some((0, 1, 1)));
        assert!(texts().iter().any(|t| t == "Comment on B2"));
        s.comment_text.set(TextEdit::rich("Too high\ncheck March", []));
        run(Cmd::Tab(TabCmd::CommentDone));
        assert!(s.commenting.get().is_none());
        let k = s.doc.borrow().wb.comment(0, 1, 1).cloned().unwrap();
        assert_eq!(&*k.text, "Too high\ncheck March");
        assert!(!k.author.is_empty());
        // With the cursor on it, the comment shows beside the cell.
        let shown = texts();
        assert!(shown.iter().any(|t| t == "Too high") && shown.iter().any(|t| t == "check March"), "{shown:?}");
        // Editing keeps the author; emptying the text deletes it; undo brings it back.
        run(Cmd::Data(crate::data::DataCmd::Comment));
        assert_eq!(s.comment_text.get_cloned().text(), "Too high\ncheck March");
        s.comment_text.set(TextEdit::new(""));
        run(Cmd::Tab(TabCmd::CommentDone));
        assert!(s.doc.borrow().wb.comment(0, 1, 1).is_none());
        assert!(s.doc.borrow_mut().undo());
        assert!(s.doc.borrow().wb.comment(0, 1, 1).is_some());
        run(Cmd::Data(crate::data::DataCmd::DeleteComments));
        assert!(s.doc.borrow().wb.comment(0, 1, 1).is_none());
        assert_eq!(s.doc.borrow().status, "Comment deleted.");
    }

    #[test]
    fn rich_comment_edits_render_and_undo_through_the_comment_bar() {
        use crate::tabs::TabCmd;
        use officina_grid::comments::{Comment, CommentRun, CommentStyle};
        use pergola::event::{Event, Key, KeyEventKind, Modifiers};
        use pergola::theme::Weight;

        let (mut doc, _) = Doc::from_csv("t.csv", b"1\n").unwrap();
        let original = Comment::with_runs("Ana", "é bold\nitalic ¶ text\t!", [
            CommentRun { start: 0, end: 7, style: CommentStyle::from_mask(1) },
            CommentRun { start: 8, end: 14, style: CommentStyle::from_mask(10) },
        ]);
        doc.wb.set_comments(0, vec![(0, 0, Some(original.clone()))]);
        let dirty = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let sheets = Sheets::new(doc, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::with_dirty(0, dirty.clone()), (1200.0, 800.0));
        let saved = || sheets.doc.borrow().wb.comment(0, 0, 0).cloned().unwrap();
        let texts = |tree: &pergola::node::NodeTree, text: &str| {
            tree.iter().find_map(|(_, node)| match node {
                Node::Text { content, rect, style } if content == text => Some((*rect, style.clone())),
                _ => None,
            }).unwrap_or_else(|| panic!("missing text run {text:?}"))
        };

        let mut app = pergola::app::App::new_with_flag(sheets.clone(), dirty);
        app.tick();
        let (bold, style) = texts(app.tree(), "é bold");
        assert_eq!(style.weight, Weight::Bold);
        let (italic, style) = texts(app.tree(), "italic");
        assert_eq!(style.family, "IBMPlexSans-Italic");
        assert!(italic.y() > bold.y());
        assert!(app.tree().iter().any(|(_, node)| matches!(node, Node::Rect { rect, fill, .. }
            if *fill == style.color && rect.x() == italic.x() && rect.w() == italic.w()
                && rect.y() > italic.y() && rect.y() < italic.y() + italic.h())));

        sheets.tab_cmd(TabCmd::Commenting);
        app.tick();
        let (label, _) = texts(app.tree(), "Comment on A1");
        let field = pergola::geom::Point::new(170.0, label.y() + 6.0);
        app.handle_event(Event::PointerDown { at: field });
        app.handle_event(Event::PointerUp { at: field });
        app.tick();
        assert_eq!(texts(app.tree(), "é bold").1.weight, Weight::Bold);
        assert_eq!(texts(app.tree(), "italic").1.family, "IBMPlexSans-Italic");
        let focus = app.focused().unwrap();
        let key = |app: &mut pergola::app::App<Sheets>, key, chars: &str, ctrl, shift| {
            app.handle_event(Event::Key { kind: KeyEventKind::Down, key, chars: chars.into(), modifiers: Modifiers { ctrl, shift, ..Default::default() } });
            app.tick();
        };
        key(&mut app, Key::Home, "", true, false);
        key(&mut app, Key::Right, "", false, true);
        let u = app.tree().iter().find_map(|(_, node)| match node {
            Node::Text { content, rect, .. } if content == "U" && (rect.y() - label.y()).abs() < 16.0 => Some(*rect),
            _ => None,
        }).expect("the underline button");
        let at = pergola::geom::Point::new(u.x() + u.w() / 2.0, u.y() + u.h() / 2.0);
        app.handle_event(Event::PointerDown { at });
        app.handle_event(Event::PointerUp { at });
        sheets.take_cmds();
        app.tick();
        assert_eq!(app.focused(), Some(focus));
        assert_eq!(sheets.comment_text.get_cloned().inline_runs().next(), Some((0..2, 5)));
        key(&mut app, Key::Char, "z", true, false);
        assert_eq!(sheets.comment_text.get_cloned().inline_runs().next(), Some((0..7, 1)));
        key(&mut app, Key::Char, "y", true, false);
        assert_eq!(sheets.comment_text.get_cloned().inline_runs().next(), Some((0..2, 5)));
        key(&mut app, Key::Char, "É", false, false);
        key(&mut app, Key::Home, "", false, false);
        key(&mut app, Key::Enter, "", false, true);
        key(&mut app, Key::Enter, "", false, false);
        sheets.take_cmds();
        let changed = saved();
        assert_eq!(&*changed.text, "\nÉ bold\nitalic ¶ text\t!");
        assert_eq!(&*changed.author, "Ana");
        assert_eq!(changed.segments().collect::<Vec<_>>(), vec![
            ("\nÉ", CommentStyle::from_mask(5)),
            (" bold", CommentStyle::from_mask(1)),
            ("\n", CommentStyle::default()),
            ("italic", CommentStyle::from_mask(10)),
            (" ¶ text\t!", CommentStyle::default()),
        ]);
        assert!(sheets.doc.borrow_mut().undo());
        assert_eq!(saved(), original);
        assert!(sheets.doc.borrow_mut().redo());
        assert_eq!(saved(), changed);

        // A formatting-only edit must also make a workbook undo entry.
        sheets.tab_cmd(TabCmd::Commenting);
        let mut edit = sheets.comment_text.get_cloned();
        edit.select_all();
        sheets.comment_text.set(edit);
        sheets.tab_cmd(TabCmd::CommentFormat(pergola::inline::Emphasis::Strike));
        sheets.tab_cmd(TabCmd::CommentDone);
        let styled = saved();
        assert_eq!(styled.text, changed.text);
        assert_ne!(styled.runs(), changed.runs());
        assert!(sheets.doc.borrow_mut().undo());
        assert_eq!(saved(), changed);
    }

    #[test]
    fn system_clipboard_round_trips_formats_between_workbooks() {
        use officina_grid::style::{HAlign, Style};
        use officina_grid::{CellAddr, Rect as Cells, Value};
        use pergola::clipboard::{self, Backend, Error, Token};
        use pergola::event::{Event, Key, KeyEventKind, Modifiers};

        type Offers = Rc<RefCell<Vec<(String, Vec<u8>)>>>;
        struct Clipboard(Offers);
        impl Backend for Clipboard {
            fn set(&mut self, _: Token, formats: &[(&str, &[u8])], sensitive: bool) -> Result<(), Error> {
                assert!(!sensitive);
                *self.0.borrow_mut() = formats.iter().map(|(mime, data)| (mime.to_string(), data.to_vec())).collect();
                Ok(())
            }

            fn get(&mut self, _: Token, accept: &[&str]) -> Result<Option<(String, Vec<u8>)>, Error> {
                Ok(accept.iter().find_map(|mime| self.0.borrow().iter().find(|(offered, _)| offered == mime).cloned()))
            }

            fn drop_get(&mut self, _: Token, _: &[&str]) -> Result<Option<(String, Vec<u8>)>, Error> {
                unreachable!()
            }
        }

        let offers: Offers = Rc::new(RefCell::new(Vec::new()));
        clipboard::set_backend(Box::new(Clipboard(offers.clone())));
        let new = |doc| {
            let dirty = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let sheets = Sheets::new(doc, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
                Mutable::new(Ui::default()), Mutable::with_dirty(0, dirty.clone()), (1200.0, 800.0));
            let mut app = pergola::app::App::new_with_flag(sheets.clone(), dirty);
            app.tick();
            let at = pergola::geom::Point::new(100.0, TOOLBAR_H + FORMULA_H + 34.0);
            app.handle_event(Event::PointerDown { at });
            app.handle_event(Event::PointerUp { at });
            assert!(app.focused().is_some());
            (sheets, app)
        };
        let chord = |app: &mut pergola::app::App<Sheets>, key: &str, token| {
            app.handle_event_activated(Event::Key { kind: KeyEventKind::Down, key: Key::Char, chars: key.into(),
                modifiers: Modifiers { ctrl: true, ..Default::default() } }, token);
        };
        let rect = |r, c| Cells { sheet: 0, r0: r, c0: c, r1: r, c1: c };
        let cell = |r, c| CellAddr::new(0, r, c);

        let mut source = Doc::new("source");
        assert!(source.type_into(0, 0, "=5/4"));
        source.wb.set_value(cell(0, 1), Value::str("=literal\ntext"));
        let mut number = Style::default().with_num_fmt("0.00%");
        number.font.bold = true;
        number.fill = Some(0xAAF2CC);
        number.h_align = HAlign::Right;
        let blank = Style { wrap: true, fill: Some(0xDD77EE), ..Default::default() };
        source.wb.set_style(&rect(0, 0), number.clone());
        source.wb.set_style(&rect(0, 2), blank.clone());
        let (source, mut first) = new(source);
        let mut grid = source.grid.get_cloned();
        grid.anchor = (0, 0);
        grid.cursor = (0, 2);
        source.grid.set(grid);
        chord(&mut first, "c", None);
        assert!(offers.borrow().is_empty());
        chord(&mut first, "c", Some([1; 16]));
        let original_offer = offers.borrow().clone();
        assert_eq!(original_offer.len(), 3);
        assert_eq!(original_offer[2].0, "text/html");
        assert_eq!(original_offer[0], ("text/plain".into(), b"1.25\t=literal text\t\n".to_vec()));

        let mut target = Doc::new("target");
        let before = Style { fill: Some(0x101010), ..Default::default() };
        target.wb.set_value(cell(2, 1), Value::Bool(true));
        target.wb.set_style(&rect(2, 1), before.clone());
        let (target, mut second) = new(target);
        let mut grid = target.grid.get_cloned();
        grid.select(2, 1);
        target.grid.set(grid);
        chord(&mut second, "v", Some([2; 16]));
        {
            let doc = target.doc.borrow();
            assert_eq!(doc.wb.value(0, 2, 1), Value::Num(1.25));
            assert!(doc.wb.formula_text(cell(2, 1)).is_none());
            assert_eq!(doc.wb.value(0, 2, 2), Value::str("=literal\ntext"));
            assert_eq!(doc.wb.style(cell(2, 1)), &number);
            assert_eq!(doc.wb.value(0, 2, 3), Value::Empty);
            assert_eq!(doc.wb.style(cell(2, 3)), &blank);
        }
        assert!(target.doc.borrow_mut().undo());
        assert_eq!(target.doc.borrow().wb.value(0, 2, 1), Value::Bool(true));
        assert_eq!(target.doc.borrow().wb.style(cell(2, 1)), &before);
        assert_eq!(target.doc.borrow().wb.style(cell(2, 3)), &Style::default());

        // A configured converter also exercises HTML-only system paste and
        // the user's explicit plain-text fallback through the grid.
        if std::env::var_os("OFFICINA_CONVERT").is_some() {
            *offers.borrow_mut() = vec![original_offer[0].clone(), original_offer[2].clone()];
            chord(&mut second, "v", Some([9; 16]));
            assert!(target.doc.borrow().html_paste.is_some());
            let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while target.doc.borrow().html_paste.is_some() && std::time::Instant::now() < until {
                target.take_cmds();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(target.doc.borrow().html_paste.is_none());
            assert_eq!(target.doc.borrow().wb.value(0, 2, 1), Value::Num(1.25));
            assert_eq!(target.doc.borrow().wb.style(cell(2, 1)), &number);
            assert_eq!(target.doc.borrow().wb.style(cell(2, 3)), &blank);
            assert!(target.doc.borrow_mut().undo());

            second.handle_event_activated(Event::Key {
                kind: KeyEventKind::Down,
                key: Key::Char,
                chars: "v".into(),
                modifiers: Modifiers { ctrl: true, shift: true, ..Default::default() },
            }, Some([10; 16]));
            assert!(target.doc.borrow().html_paste.is_none());
            assert_eq!(target.doc.borrow().wb.value(0, 2, 1), Value::Num(1.25));
            assert_eq!(target.doc.borrow().wb.style(cell(2, 1)), &before);
            assert!(target.doc.borrow_mut().undo());
        }

        // A malformed rich offer leaves the destination alone.
        let mut bad = original_offer.clone();
        bad[1].1.pop();
        *offers.borrow_mut() = bad;
        chord(&mut second, "v", Some([3; 16]));
        assert_eq!(target.doc.borrow().status, "The clipboard cell data is invalid.");
        assert_eq!(target.doc.borrow().wb.value(0, 2, 1), Value::Bool(true));

        // The exact local copy still pastes the original formula.
        *offers.borrow_mut() = original_offer;
        let mut grid = source.grid.get_cloned();
        grid.select(1, 0);
        source.grid.set(grid);
        chord(&mut first, "v", Some([4; 16]));
        assert_eq!(source.doc.borrow().wb.formula_text(cell(1, 0)).as_deref(), Some("=5/4"));

        // Identical plain text copied by another app does not replay a cut.
        let mut grid = source.grid.get_cloned();
        grid.select(0, 0);
        source.grid.set(grid);
        chord(&mut first, "x", Some([5; 16]));
        let cut = offers.borrow().clone();
        offers.borrow_mut().truncate(1);
        let mut grid = source.grid.get_cloned();
        grid.select(3, 0);
        source.grid.set(grid);
        chord(&mut first, "v", Some([6; 16]));
        assert_eq!(source.doc.borrow().wb.value(0, 0, 0), Value::Num(1.25));
        assert_eq!(source.doc.borrow().wb.value(0, 3, 0), Value::Num(1.25));

        // A fresh local cut can still move the original cells, once.
        let mut grid = source.grid.get_cloned();
        grid.select(0, 0);
        source.grid.set(grid);
        chord(&mut first, "x", Some([7; 16]));
        assert_ne!(*offers.borrow(), cut);
        let mut grid = source.grid.get_cloned();
        grid.select(4, 0);
        source.grid.set(grid);
        chord(&mut first, "v", Some([8; 16]));
        assert_eq!(source.doc.borrow().wb.value(0, 0, 0), Value::Empty);
        assert_eq!(source.doc.borrow().wb.formula_text(cell(4, 0)).as_deref(), Some("=5/4"));
        assert!(source.doc.borrow().clip.is_none());

        // Include a comment-only cell past the data extent in a copied range.
        use crate::tabs::TabCmd;
        use officina_grid::comments::{Comment, CommentRun, CommentStyle};
        let rich = Comment::with_runs("Amina", "écho\nmarked\ttext", [
            CommentRun { start: 0, end: 5, style: CommentStyle::from_mask(3) },
            CommentRun { start: 6, end: 12, style: CommentStyle::from_mask(12) },
        ]);
        let old = Comment::with_runs("Bo", "previous", [
            CommentRun { start: 0, end: 8, style: CommentStyle::from_mask(1) },
        ]);
        source.doc.borrow_mut().wb.set_comments(0, vec![(6, 4, Some(rich.clone()))]);
        target.doc.borrow_mut().wb.set_comments(0, vec![(8, 2, Some(old.clone()))]);
        target.doc.borrow_mut().wb.set_value(cell(8, 2), Value::num(8.0));
        let mut grid = source.grid.get_cloned();
        grid.anchor = (5, 3);
        grid.cursor = (6, 4);
        source.grid.set(grid);
        chord(&mut first, "c", Some([11; 16]));
        let mut grid = target.grid.get_cloned();
        grid.select(7, 1);
        target.grid.set(grid);
        chord(&mut second, "v", Some([12; 16]));
        let note = || target.doc.borrow().wb.comment(0, 8, 2).cloned();
        assert_eq!(note(), Some(rich.clone()));
        assert_eq!(target.doc.borrow().wb.value(0, 8, 2), Value::Empty);
        assert!(target.doc.borrow_mut().undo());
        assert_eq!(note(), Some(old.clone()));
        assert_eq!(target.doc.borrow().wb.value(0, 8, 2), Value::num(8.0));
        assert!(target.doc.borrow_mut().redo());
        assert_eq!(note(), Some(rich.clone()));
        assert!(target.doc.borrow_mut().undo());

        // Copy a text selection between the comment editors in two windows.
        let mut grid = source.grid.get_cloned();
        grid.select(6, 4);
        source.grid.set(grid);
        source.tab_cmd(TabCmd::Commenting);
        first.tick();
        chord(&mut first, "a", None);
        assert_eq!(source.comment_text.get_cloned().selected_text(), rich.text.as_ref());
        chord(&mut first, "c", Some([13; 16]));
        let inline = offers.borrow().clone();
        assert_eq!(inline.len(), 2);
        assert_eq!(inline[0], ("text/plain".into(), rich.text.as_bytes().to_vec()));
        let mut grid = target.grid.get_cloned();
        grid.select(8, 2);
        target.grid.set(grid);
        target.tab_cmd(TabCmd::Commenting);
        second.tick();
        chord(&mut second, "a", None);
        let mut invalid = inline.clone();
        *invalid[1].1.last_mut().unwrap() = 0xff;
        *offers.borrow_mut() = invalid;
        chord(&mut second, "v", Some([14; 16]));
        assert_eq!(target.comment_text.get_cloned().text(), old.text.as_ref());
        *offers.borrow_mut() = inline;
        chord(&mut second, "v", Some([15; 16]));
        assert_eq!(crate::comment::save(&rich.author, &target.comment_text.get_cloned()), Some(rich.clone()));
        chord(&mut second, "z", None);
        assert_eq!(crate::comment::save(&old.author, &target.comment_text.get_cloned()), Some(old.clone()));
        chord(&mut second, "y", None);
        target.tab_cmd(TabCmd::CommentDone);
        let saved = note().unwrap();
        assert_eq!(saved.author, old.author);
        assert_eq!(saved.text, rich.text);
        assert_eq!(saved.runs(), rich.runs());
        assert!(target.doc.borrow_mut().undo());
        assert_eq!(note(), Some(old));
    }

    #[test]
    fn threads_can_be_posted_replied_to_edited_and_undone() {
        use crate::data::DataCmd;
        use crate::tabs::TabCmd;
        use officina_grid::comments::{Comment, ThreadMention, ThreadPerson};

        let (doc, _) = Doc::from_csv("t.csv", b"1\n").unwrap();
        let dirty = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let sheets = Sheets::new(doc, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::with_dirty(0, dirty.clone()), (1200.0, 800.0));
        let mut app = App::new_with_flag(sheets.clone(), dirty);
        let click = |app: &mut App<Sheets>, label: &str| {
            app.tick();
            let at = app.tree().iter().find_map(|(_, node)| match node {
                Node::Text { content, rect, .. } if content == label =>
                    Some(Point::new(rect.x() + rect.w() / 2.0, rect.y() + rect.h() / 2.0)),
                _ => None,
            }).unwrap_or_else(|| panic!("missing button {label}"));
            app.handle_event(Event::PointerDown { at });
            app.handle_event(Event::PointerUp { at });
            sheets.take_cmds();
        };
        let stored = || sheets.doc.borrow().wb.comment(0, 0, 0).cloned().unwrap();
        let set_text = |text: &str| {
            let mut edit = sheets.comment_text.get_cloned();
            edit.set_text(text);
            sheets.comment_text.set(edit);
        };
        sheets.cmds.lock().unwrap().push(Cmd::Data(DataCmd::NewThread));
        sheets.take_cmds();
        assert_eq!(sheets.commenting.get(), Some((0, 0, 0)));
        set_text("🙂 @Bo please check");
        sheets.tab_cmd(TabCmd::CommentDone);
        let root = stored();
        assert_eq!(root.thread()[0].text.as_ref(), "🙂 @Bo please check");
        assert!(root.thread()[0].timestamp.ends_with('Z'));
        assert!(sheets.doc.borrow_mut().undo());
        assert!(sheets.doc.borrow().wb.comment(0, 0, 0).is_none());
        assert!(sheets.doc.borrow_mut().redo());

        // The same editor opens a message imported with a real person reference.
        let mut thread = root.thread().to_vec();
        thread[0].mentions = vec![ThreadMention {
            id: 17, start: 5, end: 8,
            person: Arc::new(ThreadPerson { id: 21, name: "Bo".into(), user_id: "bo@example.invalid".into(), provider_id: "PeoplePicker".into() }),
        }].into();
        let original = Comment::threaded(thread).unwrap();
        sheets.doc.borrow_mut().wb.set_comments(0, vec![(0, 0, Some(original.clone()))]);

        sheets.tab_cmd(TabCmd::Commenting);
        let mut editor = sheets.comment_text.get_cloned();
        editor.set_caret(0, false);
        editor.insert("é ");
        editor.set_caret(9, false);
        editor.delete(false);
        assert!(editor.tracked_ranges().is_empty());
        assert!(editor.undo());
        assert_eq!(editor.tracked_ranges(), &[(0, 8..11)]);
        editor.set_caret(editor.text().len(), false);
        editor.insert(" today");
        sheets.comment_text.set(editor);
        sheets.tab_cmd(TabCmd::CommentDone);
        let edited = stored();
        let message = &edited.thread()[0];
        assert_eq!(message.text.as_ref(), "é 🙂 @Bo please check today");
        assert_eq!(message.id, original.thread()[0].id);
        assert_eq!(message.author, original.thread()[0].author);
        assert_eq!(message.mentions[0].id, 17);
        assert_eq!(message.mentions[0].person, original.thread()[0].mentions[0].person);
        assert_eq!(&message.text[message.mentions[0].start..message.mentions[0].end], "@Bo");
        assert!(sheets.doc.borrow_mut().undo());
        assert_eq!(stored(), original);
        assert!(sheets.doc.borrow_mut().redo());

        sheets.tab_cmd(TabCmd::Commenting);
        click(&mut app, "Reply");
        assert!(sheets.comment_text.get_cloned().text().is_empty());
        set_text("Checked");
        sheets.tab_cmd(TabCmd::CommentDone);
        let replied = stored();
        assert_eq!(replied.thread().len(), 2);
        assert_eq!(replied.thread()[1].parent, Some(message.id));
        assert_eq!(replied.thread()[1].author, message.author);
        assert!(sheets.doc.borrow_mut().undo());
        assert_eq!(stored(), edited);
        assert!(sheets.doc.borrow_mut().redo());

        sheets.tab_cmd(TabCmd::Commenting);
        sheets.tab_cmd(TabCmd::ThreadMessage(1));
        assert_eq!(sheets.comment_text.get_cloned().text(), "Checked");
        set_text("Checked twice");
        sheets.tab_cmd(TabCmd::CommentDone);
        assert_eq!(stored().thread()[1].text.as_ref(), "Checked twice");
        assert_eq!(stored().thread()[1].id, replied.thread()[1].id);
        assert!(sheets.doc.borrow_mut().undo());
        assert_eq!(stored(), replied);
    }

    #[test]
    fn mention_picker_inserts_in_threads_and_replies_and_round_trips() {
        use crate::tabs::TabCmd;
        use officina_grid::comments::{Comment, ThreadMessage, ThreadPerson};

        let mut doc = Doc::new("Mentions");
        let person = Arc::new(ThreadPerson {
            id: 25, name: "Zoë Example".into(), user_id: "zoe@example.invalid".into(), provider_id: "PeoplePicker".into(),
        });
        let participant = Comment::threaded(vec![ThreadMessage {
            id: 30, parent: None, author: person.clone(), timestamp: "".into(),
            done: false, text: "Existing discussion".into(), mentions: Default::default(),
        }]).unwrap();
        doc.wb.set_comments(0, vec![(1, 0, Some(participant))]);

        let dirty = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let sheets = Sheets::new(doc, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::with_dirty(0, dirty.clone()), (1200.0, 800.0));
        let mut app = App::new_with_flag(sheets.clone(), dirty);
        let stored = || sheets.doc.borrow().wb.comment(0, 0, 0).cloned().unwrap();
        let click = |app: &mut App<Sheets>, label: &str| {
            app.tick();
            let at = app.tree().iter().find_map(|(_, node)| match node {
                Node::Text { content, rect, .. } if content == label =>
                    Some(Point::new(rect.x() + rect.w() / 2.0, rect.y() + rect.h() / 2.0)),
                _ => None,
            }).unwrap_or_else(|| panic!("missing button {label}"));
            app.handle_event(Event::PointerDown { at });
            app.handle_event(Event::PointerUp { at });
            sheets.take_cmds();
            app.tick();
        };
        let key = |app: &mut App<Sheets>, key, chars: &str, ctrl: bool| {
            app.handle_event(Event::Key { kind: KeyEventKind::Down, key, chars: chars.into(),
                modifiers: Modifiers { ctrl, ..Default::default() } });
            sheets.take_cmds();
            app.tick();
        };

        sheets.tab_cmd(TabCmd::NewThread);
        app.tick();
        key(&mut app, Key::Char, "🙂 @zo", false);
        click(&mut app, "@ Mention");
        assert_eq!(sheets.mention_query.get_cloned().text(), "zo");
        click(&mut app, "Cancel");
        assert_eq!(sheets.comment_text.get_cloned().text(), "🙂 @zo");
        click(&mut app, "@ Mention");
        click(&mut app, "Zoë Example · zoe@example.invalid");
        assert_eq!(sheets.comment_text.get_cloned().text(), "🙂 @Zoë Example ");
        key(&mut app, Key::Char, "z", true);
        assert_eq!(sheets.comment_text.get_cloned().text(), "🙂 @zo");
        assert!(sheets.comment_text.get_cloned().tracked_ranges().is_empty());
        key(&mut app, Key::Char, "y", true);
        assert_eq!(sheets.comment_text.get_cloned().tracked_ranges().len(), 1);
        key(&mut app, Key::Char, "please check", false);
        click(&mut app, "Post");
        let root = stored();
        let message = &root.thread()[0];
        let [mention] = message.mentions.as_ref() else { panic!("missing root mention") };
        assert_eq!(mention.person, person);
        assert_eq!(&message.text[mention.start..mention.end], "@Zoë Example");

        sheets.tab_cmd(TabCmd::Commenting);
        click(&mut app, "Reply");
        click(&mut app, "@ Mention");
        key(&mut app, Key::Char, "reviewer@example.invalid", false);
        assert_eq!(sheets.mention_query.get_cloned().text(), "reviewer@example.invalid");
        click(&mut app, "Mention this email");
        key(&mut app, Key::Char, "looks good", false);
        click(&mut app, "Post");
        let posted = stored();
        let reply = &posted.thread()[1];
        assert_eq!(reply.parent, Some(message.id));
        assert_eq!(reply.mentions.len(), 1);
        let mention = &reply.mentions[0];
        assert_eq!(&*mention.person.user_id, "reviewer@example.invalid");
        assert_eq!(&*mention.person.provider_id, "PeoplePicker");
        assert_eq!(&reply.text[mention.start..mention.end], "@reviewer@example.invalid");

        assert!(sheets.doc.borrow_mut().undo());
        assert_eq!(stored(), root);
        assert!(sheets.doc.borrow_mut().redo());
        assert_eq!(stored(), posted);
        let doc = sheets.doc.borrow();
        let native = Doc::from_native("mentions.osheet", &doc.stored_native().unwrap()).unwrap();
        assert_eq!(native.wb.comment(0, 0, 0), Some(&posted));
        let xlsx = officina_convert::xlsx::write(&doc.wb, Vec::new()).unwrap();
        let (reopened, report) = officina_convert::xlsx::read(&xlsx).unwrap();
        assert!(report.report.is_empty(), "{report:?}");
        assert_eq!(reopened.comment(0, 0, 0), Some(&posted));
    }

    #[test]
    fn imported_threads_can_be_deleted_and_undone_without_flattening() {
        use crate::data::DataCmd;
        use crate::tabs::TabCmd;
        use officina_grid::comments::{Comment, ThreadMessage, ThreadPerson};

        let (mut doc, _) = Doc::from_csv("t.csv", b"1\n").unwrap();
        let author = Arc::new(ThreadPerson { id: 1, name: "Ana".into(), user_id: "ana".into(), provider_id: "".into() });
        let note = Comment::threaded(vec![
            ThreadMessage { id: 2, parent: None, author: author.clone(), timestamp: "".into(), done: false, text: "Root".into(), mentions: Default::default() },
            ThreadMessage { id: 3, parent: Some(2), author, timestamp: "".into(), done: false, text: "Reply".into(), mentions: Default::default() },
        ]).unwrap();
        doc.wb.set_comments(0, vec![(0, 0, Some(note.clone()))]);
        let sheets = Sheets::new(doc, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()),
            Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        sheets.tab_cmd(TabCmd::Commenting);
        assert_eq!(sheets.commenting.get(), Some((0, 0, 0)));
        assert_eq!(sheets.comment_text.get_cloned().text(), "Root");
        sheets.tab_cmd(TabCmd::CommentCancel);
        assert_eq!(sheets.doc.borrow().wb.comment(0, 0, 0), Some(&note));
        sheets.cmds.lock().unwrap().push(Cmd::Data(DataCmd::DeleteComments));
        sheets.take_cmds();
        assert!(sheets.doc.borrow().wb.comment(0, 0, 0).is_none());
        assert!(sheets.doc.borrow_mut().undo());
        assert_eq!(sheets.doc.borrow().wb.comment(0, 0, 0), Some(&note));
    }

    fn sheets_of(csv: &[u8]) -> Sheets {
        let (mut d, _) = Doc::from_csv("t.csv", csv).unwrap();
        d.wb.recalc();
        Sheets::new(d, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0))
    }

    fn select(s: &Sheets, anchor: (u32, u32), cursor: (u32, u32)) {
        let mut g = s.grid.get_cloned();
        g.anchor = anchor;
        g.cursor = cursor;
        s.grid.set(g);
    }

    fn data(s: &Sheets, c: crate::data::DataCmd) -> String {
        s.cmds.lock().unwrap().push(Cmd::Data(c));
        s.take_cmds();
        s.doc.borrow().status.clone()
    }

    fn shown(s: &Sheets, r: u32, c: u32) -> String {
        let mut d = s.doc.borrow_mut();
        d.wb.recalc();
        d.wb.formatted(officina_grid::addr::CellAddr::new(d.sheet, r, c)).text.to_string()
    }

    #[test]
    fn evaluate_formula_steps_in_the_bar_and_error_checking_moves_the_cursor() {
        use crate::data::DataCmd;
        let s = sheets_of(b"2,0\n");
        s.doc.borrow_mut().type_into(0, 2, "=A1+A1*3");
        s.doc.borrow_mut().type_into(1, 0, "=A1/B1");
        s.doc.borrow_mut().wb.recalc();
        select(&s, (0, 2), (0, 2));
        s.cmds.lock().unwrap().push(Cmd::Data(DataCmd::EvaluateFormula));
        s.take_cmds();
        assert_eq!(s.split_text.get_cloned().text(), "=A1+A1*3");
        let mut seen = Vec::new();
        for _ in 0..5 {
            s.cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::SplitDone));
            s.take_cmds();
            seen.push(s.split_text.get_cloned().text().to_string());
        }
        assert_eq!(seen, ["=2+A1*3", "=2+2*3", "=2+6", "=8", "=A1+A1*3"]);
        assert_eq!(s.splitting.get(), Some(DataCmd::EvaluateFormula), "the bar stays open");
        assert!(s.doc.borrow().status.contains("Step 1 of 5"), "{}", s.doc.borrow().status);
        // Error Checking finds the #DIV/0! in A2; Trace Error stays on it (its source).
        select(&s, (0, 0), (0, 0));
        s.cmds.lock().unwrap().push(Cmd::Data(DataCmd::ErrorChecking));
        s.take_cmds();
        assert_eq!(s.grid.get_cloned().cursor, (1, 0));
        assert!(s.doc.borrow().status.contains("divides by zero"), "{}", s.doc.borrow().status);
        s.cmds.lock().unwrap().push(Cmd::Data(DataCmd::TraceError));
        s.take_cmds();
        assert!(s.doc.borrow().status.starts_with("Trace Error: A2;"), "{}", s.doc.borrow().status);
    }

    #[test]
    fn spelling_steps_through_the_sheet_in_the_bar() {
        use crate::data::DataCmd;
        let s = sheets_of(b"wrold,fine\nyes,recieve\n");
        select(&s, (0, 0), (0, 0));
        s.cmds.lock().unwrap().push(Cmd::Data(DataCmd::Spelling));
        s.take_cmds();
        assert_eq!(s.splitting.get(), Some(DataCmd::Spelling));
        assert_eq!(s.grid.get_cloned().cursor, (0, 0));
        assert_eq!(s.split_text.get_cloned().text(), "world");
        assert!(s.doc.borrow().status.contains("\"wrold\" in A1"), "{}", s.doc.borrow().status);
        let done = || {
            s.cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::SplitDone));
            s.take_cmds();
        };
        done();
        assert_eq!(shown(&s, 0, 0), "world");
        assert_eq!(s.grid.get_cloned().cursor, (1, 1));
        assert_eq!(s.splitting.get(), Some(DataCmd::Spelling), "the bar stays open");
        // A word that can't be used keeps the bar on the same word.
        s.split_text.set(TextEdit::new(&"w".repeat(256)));
        done();
        assert_eq!((s.splitting.get(), s.grid.get_cloned().cursor), (Some(DataCmd::Spelling), (1, 1)));
        s.split_text.set(TextEdit::new("ignore"));
        done();
        assert!(s.splitting.get().is_none());
        assert_eq!(s.doc.borrow().status, "The spelling check is complete.");
        assert_eq!(shown(&s, 1, 1), "recieve");
    }

    #[test]
    fn typing_autocorrects_and_custom_views_go_back_to_their_sheet() {
        use crate::data::DataCmd;
        let s = sheets_of(b"a\n");
        Sheets::act(&s.doc, &s.source, &s.rev, GridAction::Commit { row: 1, col: 0, text: "teh plan (c)".into() });
        assert_eq!(shown(&s, 1, 0), "the plan ©");
        assert!(s.doc.borrow().status.starts_with("AutoCorrect: teh → the, (c) → ©."), "{}", s.doc.borrow().status);
        // A view saved on the first sheet at 150 %, shown from another sheet.
        select(&s, (1, 0), (1, 0));
        s.set_zoom(150);
        let bar = |text: &str| {
            s.cmds.lock().unwrap().push(Cmd::Data(DataCmd::CustomViews));
            s.take_cmds();
            assert_eq!(s.splitting.get(), Some(DataCmd::CustomViews));
            s.split_text.set(TextEdit::new(text));
            s.cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::SplitDone));
            s.take_cmds();
        };
        bar("add Plan");
        assert!(s.doc.borrow().status.starts_with("Saved the view “Plan”"), "{}", s.doc.borrow().status);
        s.doc.borrow_mut().run("Add Sheet", vec![officina_grid::ops::GridOp::add_sheet("Two".into())]);
        s.show_sheet(1);
        s.set_zoom(100);
        select(&s, (0, 0), (0, 0));
        bar("show plan");
        assert_eq!(s.doc.borrow().sheet, 0);
        assert_eq!(s.zoom_percent(), 150);
        assert_eq!(s.grid.get_cloned().cursor, (1, 0));
        assert!(s.splitting.get().is_none());
    }

    #[test]
    fn subtotal_bar_starts_with_the_cursor_column_and_adds_totals() {
        use crate::data::DataCmd;
        let s = sheets_of(b"Region,Sales\nEast,10\nEast,20\nWest,5\n");
        select(&s, (1, 0), (1, 0));
        s.cmds.lock().unwrap().push(Cmd::Data(DataCmd::Subtotal));
        s.take_cmds();
        assert_eq!(s.splitting.get(), Some(DataCmd::Subtotal));
        assert_eq!(s.split_text.get_cloned().text(), "Region; Sum; Sales");
        s.cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::SplitDone));
        s.take_cmds();
        assert!(s.splitting.get().is_none(), "{}", s.doc.borrow().status);
        let col = |c| (0..7).map(|r| shown(&s, r, c)).collect::<Vec<_>>();
        assert_eq!(col(0), ["Region", "East", "East", "East Total", "West", "West Total", "Grand Total"]);
        assert_eq!(col(1), ["Sales", "10", "20", "30", "5", "5", "35"]);
        // Iterative Calculation's bar starts from Excel's defaults.
        s.cmds.lock().unwrap().push(Cmd::Data(DataCmd::Iteration));
        s.take_cmds();
        assert_eq!(s.split_text.get_cloned().text(), "100, 0.001");
    }

    #[test]
    fn remove_duplicates_keeps_the_first_of_each_row_and_undoes() {
        use crate::data::DataCmd;
        let s = sheets_of(b"Name,Qty\na,1\nA,1\nb,2\na,1\nc,3\nb,20\n");
        select(&s, (1, 0), (1, 0));
        let msg = data(&s, DataCmd::RemoveDuplicates);
        assert!(msg.contains("2 duplicate rows removed; 4 unique rows left"), "{msg}");
        let col = |c| (0..8).map(|r| shown(&s, r, c)).collect::<Vec<_>>();
        assert_eq!(col(0), ["Name", "a", "b", "c", "b", "", "", ""]);
        assert_eq!(col(1), ["Qty", "1", "2", "3", "20", "", "", ""]);
        assert!(data(&s, DataCmd::RemoveDuplicates).contains("No duplicate rows"));
        s.doc.borrow_mut().undo();
        assert_eq!(col(0), ["Name", "a", "A", "b", "a", "c", "b", ""]);
        // By… a header or letter: only that column makes a row a duplicate.
        s.cmds.lock().unwrap().push(Cmd::Data(DataCmd::RemoveDuplicatesBy));
        s.take_cmds();
        assert_eq!(s.splitting.get(), Some(DataCmd::RemoveDuplicatesBy));
        s.split_text.set(TextEdit::new("Price"));
        s.cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::SplitDone));
        s.take_cmds();
        assert!(s.splitting.get().is_some() && s.doc.borrow().status.contains("isn't a column"), "{}", s.doc.borrow().status);
        s.split_text.set(TextEdit::new("name"));
        s.cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::SplitDone));
        s.take_cmds();
        assert!(s.splitting.get().is_none(), "{}", s.doc.borrow().status);
        assert!(s.doc.borrow().status.contains("3 duplicate rows removed; 3 unique rows left"), "{}", s.doc.borrow().status);
        assert_eq!(col(0), ["Name", "a", "b", "c", "", "", "", ""]);
        assert_eq!(col(1), ["Qty", "1", "2", "3", "", "", "", ""]);
        s.doc.borrow_mut().undo();
        let sel = CellRange { r0: 1, c0: 0, r1: 1, c1: 0 };
        assert!(crate::data::remove_duplicates(&mut s.doc.borrow_mut(), sel, (1, 0), Some("B")).unwrap().contains("2 duplicate rows removed"));
        assert_eq!(col(1), ["Qty", "1", "2", "3", "20", "", "", ""]);
        assert!(crate::data::remove_duplicates(&mut s.doc.borrow_mut(), sel, (1, 0), Some(" , ")).is_err());
        // A name that is one column's header and another's letter, or two
        // columns' header, is refused and nothing changes.
        let s = sheets_of(b"City,A,City2\nParis,X,1\nParis,Y,1\nRome,X,1\n");
        let before = |s: &Sheets| (0..4).map(|r| shown(s, r, 0) + &shown(s, r, 1)).collect::<Vec<_>>();
        let was = before(&s);
        let err = crate::data::remove_duplicates(&mut s.doc.borrow_mut(), sel, (1, 0), Some("a")).unwrap_err();
        assert!(err.contains("column B's header and column A's letter"), "{err}");
        assert_eq!(before(&s), was);
        assert!(crate::data::remove_duplicates(&mut s.doc.borrow_mut(), sel, (1, 0), Some("B")).unwrap().contains("1 duplicate row removed"));
        assert_eq!(before(&s), ["CityA", "ParisX", "ParisY", ""], "Rome/X goes: B decides");
        let s = sheets_of(b"Name,Name\na,1\na,2\n");
        let err = crate::data::remove_duplicates(&mut s.doc.borrow_mut(), sel, (1, 0), Some("name")).unwrap_err();
        assert!(err.contains("heads columns A and B"), "{err}");
    }

    #[test]
    fn text_to_columns_splits_at_the_delimiter_the_cells_use() {
        use crate::data::DataCmd;
        let s = sheets_of(b"q\n");
        for (r, t) in ["x;1;2026-01-02", "y;2", "z"].into_iter().enumerate() {
            assert!(s.doc.borrow_mut().type_into(r as u32, 0, t));
        }
        select(&s, (0, 0), (2, 0));
        let msg = data(&s, DataCmd::TextToColumns);
        assert!(msg.contains("Split 2 cells at semicolons into 3 columns"), "{msg}");
        assert_eq!([shown(&s, 0, 0), shown(&s, 0, 1), shown(&s, 1, 1), shown(&s, 2, 0), shown(&s, 2, 1)], ["x", "1", "2", "z", ""]);
        assert_eq!(s.doc.borrow().wb.value(0, 1, 1), officina_grid::Value::Num(2.0));
        // Nothing to the right is written over.
        let s = sheets_of(b"q,keep\n");
        assert!(s.doc.borrow_mut().type_into(0, 0, "a b"));
        select(&s, (0, 0), (0, 0));
        assert!(data(&s, DataCmd::TextToColumns).contains("have data where the pieces would go"));
        assert_eq!(shown(&s, 0, 1), "keep");
        // Two columns selected: refused.
        select(&s, (0, 0), (0, 1));
        assert!(data(&s, DataCmd::TextToColumns).contains("one column"));
        // Text to Columns at…: a bar takes a delimiter, by name or as typed.
        let s = sheets_of(b"x\n");
        for (r, t) in ["ab-cd-ef", "a-b; c", "plain"].iter().enumerate() {
            assert!(s.doc.borrow_mut().type_into(r as u32, 0, t));
        }
        select(&s, (0, 0), (2, 0));
        s.cmds.lock().unwrap().push(Cmd::Data(DataCmd::TextToColumnsAt));
        s.take_cmds();
        assert!(s.splitting.get().is_some());
        s.split_text.set(TextEdit::new("/"));
        s.cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::SplitDone));
        s.take_cmds();
        assert!(s.splitting.get().is_some() && s.doc.borrow().status.contains("no “/” to split at"), "{}", s.doc.borrow().status);
        s.split_text.set(TextEdit::new("-"));
        s.cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::SplitDone));
        s.take_cmds();
        assert!(s.splitting.get().is_none(), "{}", s.doc.borrow().status);
        assert_eq!([shown(&s, 0, 0), shown(&s, 0, 1), shown(&s, 0, 2), shown(&s, 1, 0), shown(&s, 1, 1), shown(&s, 2, 0)], ["ab", "cd", "ef", "a", "b; c", "plain"]);
        // Pieces that read as dates become dates, in a date format.
        let s = sheets_of(b"x\n");
        assert!(s.doc.borrow_mut().type_into(0, 0, "a;2026-03-04;7"));
        crate::data::text_to_columns_at(&mut s.doc.borrow_mut(), CellRange { r0: 0, c0: 0, r1: 0, c1: 0 }, (0, 0), ";").unwrap();
        assert!(matches!(s.doc.borrow().wb.value(0, 0, 1), officina_grid::Value::Num(_)));
        assert!(s.doc.borrow().wb.styles.format(s.doc.borrow().wb.style_id(officina_grid::CellAddr::new(0, 0, 1))).is_date());
        assert_eq!(shown(&s, 0, 2), "7");
        assert!(s.doc.borrow_mut().undo());
        assert_eq!(shown(&s, 0, 0), "a;2026-03-04;7");
        // Runs of the delimiter as one with +, and fixed widths.
        let s = sheets_of(b"x\n");
        assert!(s.doc.borrow_mut().type_into(0, 0, "a--b-c"));
        let one = CellRange { r0: 0, c0: 0, r1: 0, c1: 0 };
        crate::data::text_to_columns_at(&mut s.doc.borrow_mut(), one, (0, 0), "-+").unwrap();
        assert_eq!([shown(&s, 0, 0), shown(&s, 0, 1), shown(&s, 0, 2), shown(&s, 0, 3)], ["a", "b", "c", ""]);
        s.doc.borrow_mut().undo();
        crate::data::text_to_columns_at(&mut s.doc.borrow_mut(), one, (0, 0), "-").unwrap();
        assert_eq!([shown(&s, 0, 0), shown(&s, 0, 1), shown(&s, 0, 2), shown(&s, 0, 3)], ["a", "", "b", "c"]);
        let s = sheets_of(b"x\n");
        for (r, t) in ["AB1234xyz", "CD56", "E"].iter().enumerate() {
            assert!(s.doc.borrow_mut().type_into(r as u32, 0, t));
        }
        let msg = crate::data::text_to_columns_at(&mut s.doc.borrow_mut(), CellRange { r0: 0, c0: 0, r1: 2, c1: 0 }, (0, 0), "fixed 2, 6").unwrap();
        assert!(msg.contains("Split 2 cells at character 2, 6 into 3 columns"), "{msg}");
        assert_eq!([shown(&s, 0, 0), shown(&s, 0, 1), shown(&s, 0, 2), shown(&s, 1, 0), shown(&s, 1, 1), shown(&s, 2, 0)], ["AB", "1234", "xyz", "CD", "56", "E"]);
        for bad in ["fixed", "fixed 5, 3", "fixed 0", "fixed x"] {
            assert!(crate::data::text_to_columns_at(&mut s.doc.borrow_mut(), one, (0, 0), bad).is_err(), "{bad}");
        }
        // Names, and limits.
        let s = sheets_of(b"x\n");
        assert!(s.doc.borrow_mut().type_into(0, 0, "p;q,r"));
        select(&s, (0, 0), (0, 0));
        assert!(crate::data::text_to_columns_at(&mut s.doc.borrow_mut(), CellRange { r0: 0, c0: 0, r1: 0, c1: 0 }, (0, 0), "123456789").unwrap_err().contains("up to 8"));
        let msg = crate::data::text_to_columns_at(&mut s.doc.borrow_mut(), CellRange { r0: 0, c0: 0, r1: 0, c1: 0 }, (0, 0), "Commas").unwrap();
        assert!(msg.contains("at commas into 2 columns"), "{msg}");
        assert_eq!([shown(&s, 0, 0), shown(&s, 0, 1)], ["p;q", "r"]);
    }

    #[test]
    fn autosum_totals_the_numbers_above_left_or_under_a_selection() {
        use crate::data::DataCmd;
        let s = sheets_of(b"Item,Qty,Price\na,2,10\nb,3,20\n");
        select(&s, (3, 1), (3, 1));
        assert!(data(&s, DataCmd::AutoSum).contains("SUM(B2:B3)"));
        assert_eq!(shown(&s, 3, 1), "5");
        // Nothing above: the run to its left.
        select(&s, (1, 3), (1, 3));
        data(&s, DataCmd::AutoSum);
        assert_eq!(shown(&s, 1, 3), "12");
        // A range: each column's total in the row under it.
        select(&s, (1, 2), (2, 2));
        assert!(data(&s, DataCmd::AutoSum).contains("row 4"));
        assert_eq!(shown(&s, 3, 2), "30");
        // A cell with nothing to sum next to it.
        select(&s, (8, 8), (8, 8));
        assert!(data(&s, DataCmd::AutoSum).contains("no numbers"));
        // A full row under the selection is kept.
        select(&s, (1, 1), (2, 2));
        assert!(data(&s, DataCmd::AutoSum).contains("isn't empty"));
    }

    #[test]
    fn clear_formats_and_clear_all() {
        use crate::data::DataCmd;
        use officina_grid::addr::CellAddr;
        let s = sheets_of(b"1,2\n");
        {
            let mut d = s.doc.borrow_mut();
            let r = officina_grid::addr::Rect { sheet: 0, r0: 0, c0: 0, r1: 0, c1: 1 };
            let op = officina_grid::ops::GridOp::restyle(&d.wb, r, |st| officina_grid::style::Style { wrap: true, ..st.clone() });
            d.run("Wrap", vec![op]);
        }
        select(&s, (0, 0), (0, 0));
        data(&s, DataCmd::ClearFormats);
        assert!(!s.doc.borrow().wb.style(CellAddr::new(0, 0, 0)).wrap);
        assert_eq!(shown(&s, 0, 0), "1");
        assert!(s.doc.borrow().wb.style(CellAddr::new(0, 0, 1)).wrap);
        select(&s, (0, 1), (0, 1));
        data(&s, DataCmd::ClearAll);
        assert!(!s.doc.borrow().wb.style(CellAddr::new(0, 0, 1)).wrap);
        assert_eq!(shown(&s, 0, 1), "");
    }

    #[test]
    fn go_to_selects_a_cell_range_sheet_or_name() {
        use crate::data::{go_to_place, DataCmd};
        use crate::tabs::TabCmd;
        let s = sheets_of(b"1,2\n3,4\n");
        {
            let mut d = s.doc.borrow_mut();
            d.wb.add_sheet("My Totals").unwrap();
            d.wb.define_name("Prices", None, "=Sheet1!$A$1:$B$2").unwrap();
        }
        let d = s.doc.borrow();
        let wb = &d.wb;
        let r = |sheet, r0, c0, r1, c1| officina_grid::addr::Rect { sheet, r0, c0, r1, c1 };
        assert_eq!(go_to_place(wb, 0, "c7"), Ok((0, r(0, 6, 2, 6, 2))));
        assert_eq!(go_to_place(wb, 0, "$D$9:B2"), Ok((0, r(0, 1, 1, 8, 3))));
        assert_eq!(go_to_place(wb, 0, "'My Totals'!A3"), Ok((1, r(1, 2, 0, 2, 0))));
        assert_eq!(go_to_place(wb, 0, "Prices"), Ok((0, r(0, 0, 0, 1, 1))));
        assert_eq!(go_to_place(wb, 0, "C:D").unwrap().1.c1, 3);
        assert_eq!(go_to_place(wb, 0, "4:4").unwrap().1.r0, 3);
        assert!(go_to_place(wb, 0, "Nowhere!A1").unwrap_err().contains("no sheet"));
        assert!(go_to_place(wb, 0, "Elsewhere").unwrap_err().contains("no cell, range or name"));
        drop(d);
        // The bar: open, type, go.
        data(&s, DataCmd::GoTo);
        assert!(s.going.get());
        s.goto_text.set(TextEdit::new("'My Totals'!B2:C3"));
        s.cmds.lock().unwrap().push(Cmd::Tab(TabCmd::GoToDone));
        s.take_cmds();
        assert!(!s.going.get());
        assert_eq!(s.doc.borrow().sheet, 1);
        assert_eq!(s.grid.get_cloned().selection(), CellRange { r0: 1, c0: 1, r1: 2, c1: 2 });
        // A bad one says why and stays open.
        data(&s, DataCmd::GoTo);
        s.goto_text.set(TextEdit::new("Zed!A1"));
        s.cmds.lock().unwrap().push(Cmd::Tab(TabCmd::GoToDone));
        s.take_cmds();
        assert!(s.going.get() && s.doc.borrow().status.contains("no sheet"));
    }

    fn fmt(s: &Sheets, f: crate::format::FormatCmd) -> String {
        s.cmds.lock().unwrap().push(Cmd::Format(f));
        s.take_cmds();
        s.doc.borrow().status.clone()
    }

    #[test]
    fn the_format_menu_styles_the_selection_and_the_grid_shows_it() {
        use crate::format::{BorderKind, FormatCmd};
        use officina_grid::addr::CellAddr;
        use officina_grid::style::{HAlign, Line};
        let s = sheets_of(b"1234.5,x\n0.25,y\n");
        let st = |r, c| s.doc.borrow().wb.style(CellAddr::new(0, r, c)).clone();
        select(&s, (0, 0), (1, 1));
        assert_eq!(fmt(&s, FormatCmd::Bold), "Bold on.");
        assert!((0..2).all(|r| (0..2).all(|c| st(r, c).font.bold)));
        assert_eq!(fmt(&s, FormatCmd::Bold), "Bold off.");
        assert!(!st(1, 1).font.bold);
        fmt(&s, FormatCmd::Italic);
        fmt(&s, FormatCmd::Underline);
        fmt(&s, FormatCmd::Strike);
        fmt(&s, FormatCmd::Larger);
        fmt(&s, FormatCmd::Larger);
        assert_eq!(st(1, 1).font.size, Some(280));
        assert!(fmt(&s, FormatCmd::Smaller).contains("12 pt"));
        fmt(&s, FormatCmd::Align(HAlign::Center));
        assert_eq!(st(0, 1).h_align, HAlign::Center);
        // The grid draws what the styles say.
        let cv = {
            use pergola::widgets::GridSource;
            s.source.cell(0, 1).unwrap()
        };
        let em = pergola::inline::Emphasis::Italic as u8 | pergola::inline::Emphasis::Underline as u8 | pergola::inline::Emphasis::Strike as u8;
        assert_eq!(cv.marks, em);
        assert!(cv.size.unwrap() > pergola::theme::type_size::SM);
        assert_eq!(cv.align, pergola::widgets::CellAlign::Center);
        // Number formats and decimals on the first column.
        select(&s, (0, 0), (1, 0));
        assert!(fmt(&s, FormatCmd::Number(1)).contains("number"));
        assert_eq!(shown(&s, 0, 0), "1,234.50");
        fmt(&s, FormatCmd::FewerDecimals);
        assert_eq!(shown(&s, 0, 0), "1,234.5");
        fmt(&s, FormatCmd::Number(3));
        assert_eq!(shown(&s, 1, 0), "25%");
        fmt(&s, FormatCmd::MoreDecimals);
        assert_eq!(shown(&s, 1, 0), "25.0%");
        // Colours through the bar.
        fmt(&s, FormatCmd::Colors(true));
        assert_eq!(s.color_bar.get(), Some(true));
        fmt(&s, FormatCmd::Color(true, Some(0xC6EFCE)));
        assert_eq!((s.color_bar.get(), st(0, 0).fill), (None, Some(0xC6EFCE)));
        fmt(&s, FormatCmd::Color(false, Some(0xC62828)));
        assert_eq!(st(1, 0).font.color, Some(0xC62828));
        // Borders around B1:C3: corners get two edges, the inside none.
        select(&s, (0, 1), (2, 2));
        fmt(&s, FormatCmd::Borders(BorderKind::Outside));
        let edges = |r, c| st(r, c).borders.map(|e| e.line != Line::None);
        assert_eq!(edges(0, 1), [true, false, true, false]);
        assert_eq!(edges(1, 1), [true, false, false, false]);
        assert_eq!(edges(2, 2), [false, true, false, true]);
        fmt(&s, FormatCmd::Borders(BorderKind::All));
        assert_eq!(edges(1, 2), [true; 4]);
        fmt(&s, FormatCmd::Borders(BorderKind::None));
        assert_eq!(edges(1, 2), [false; 4]);
        // Each command is one undo step.
        s.doc.borrow_mut().undo();
        assert_eq!(edges(1, 2), [true; 4]);
        // The keys reach the same commands.
        assert_eq!(crate::format::for_key('%'), Some(FormatCmd::Number(3)));
        assert_eq!(crate::format::for_key('1'), Some(FormatCmd::Custom));
        assert_eq!(crate::format::for_key('&'), Some(FormatCmd::Borders(crate::format::BorderKind::Outside)));
        assert_eq!(crate::format::for_key('_'), Some(FormatCmd::Borders(crate::format::BorderKind::None)));
        // Accounting, Comma Style, Long Date and Fraction as Excel shows them.
        let mut d = s.doc.borrow_mut();
        d.type_into(5, 0, "1234.5");
        d.type_into(6, 0, "-1234.5");
        d.type_into(7, 0, "0");
        d.wb.recalc();
        drop(d);
        let named = |n: &str| crate::format::NUMBER_FORMATS.iter().position(|f| f.0 == n).unwrap();
        select(&s, (5, 0), (7, 0));
        assert_eq!(fmt(&s, FormatCmd::Number(named("Comma Style"))), "Formatted as comma style.");
        assert_eq!((shown(&s, 5, 0), shown(&s, 6, 0), shown(&s, 7, 0).trim().to_string()), ("  1,234.50 ".into(), "  (1,234.50)".into(), "-".into()));
        fmt(&s, FormatCmd::Number(named("Accounting")));
        assert_eq!(shown(&s, 5, 0), " $ 1,234.50 ");
        // The grid puts the sign at the left edge and the number at the right.
        {
            use pergola::widgets::GridSource;
            let cv = s.source.cell(5, 0).unwrap();
            assert_eq!((cv.text.as_str(), cv.fill_at), (" $ 1,234.50 ", Some(2)));
        }
        fmt(&s, FormatCmd::Number(named("Fraction")));
        assert_eq!(shown(&s, 5, 0), "1234 1/2");
        select(&s, (5, 0), (5, 0));
        s.doc.borrow_mut().type_into(5, 0, "45000");
        fmt(&s, FormatCmd::Number(named("Long Date")));
        assert_eq!(shown(&s, 5, 0), "Wednesday, March 15, 2023");
        assert_eq!(crate::format::for_key('z'), None);
        // The Home ribbon surfaces direct formatting and the cell's number format.
        select(&s, (0, 0), (0, 0));
        let (tree, _) = pergola::view::render(&s, pergola::theme::Semantic::LIGHT);
        let texts: Vec<&str> = tree
            .iter()
            .filter_map(|(_, n)| match n {
                Node::Text { content, rect, .. } if rect.y() < 102.0 => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert!(texts.contains(&"Format"), "top texts: {texts:?}");
        assert!(texts.contains(&"Custom"), "top texts: {texts:?}");
    }

    #[test]
    fn a_press_on_a_tab_label_edge_or_colour_bar_shows_that_sheet() {
        let (mut d, _) = Doc::from_csv("t.csv", b"a,1\n").unwrap();
        d.wb.recalc();
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        s.cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::AddSheet));
        s.take_cmds();
        s.doc.borrow_mut().wb.sheet_mut(0).tab_color = Some(0x2E7D32);
        let mut app = App::new(s.clone());
        let label = |app: &App<Sheets>, name: &str| app.tree().iter().find_map(|(_, n)| match n {
            Node::Text { rect, content, .. } if content == name => Some(*rect),
            _ => None,
        }).unwrap();
        let press = |app: &mut App<Sheets>, at: pergola::geom::Point| {
            app.handle_event(Event::PointerDown { at });
            app.handle_event(Event::PointerUp { at });
            app.tick();
            s.take_cmds();
        };
        let tab_y = 800.0 - STATUS_H - crate::tabs::TABS_H;
        for (what, at) in [
            ("label", (|r: Rect| pergola::geom::Point::new(r.x() + 6.0, r.y() + r.h() / 2.0)) as fn(Rect) -> pergola::geom::Point),
            ("edge", (|r: Rect| pergola::geom::Point::new(r.x() - 8.0, r.y() - 3.0)) as fn(Rect) -> pergola::geom::Point),
            ("colour bar", (|r: Rect| pergola::geom::Point::new(r.x() + 6.0, r.y() + r.h() + 1.0)) as fn(Rect) -> pergola::geom::Point),
        ] {
            app.tick();
            s.doc.borrow_mut().sheet = 1;
            app.tick();
            let r = label(&app, "Sheet1");
            assert!(r.y() >= tab_y - 1.0, "{r:?}");
            press(&mut app, at(r));
            assert_eq!(s.doc.borrow().sheet, 0, "a press on Sheet1's {what} at {:?}", at(r));
            let r = label(&app, "Sheet2");
            press(&mut app, at(r));
            assert_eq!(s.doc.borrow().sheet, 1, "a press on Sheet2's {what}");
        }
    }

    #[test]
    fn next_comment_moves_the_cursor_and_says_what_it_reads() {
        use crate::data::DataCmd;
        let s = sheets_of(b"a,1\nb,2\n");
        let run = |c: Cmd| {
            s.cmds.lock().unwrap().push(c);
            s.take_cmds();
        };
        run(Cmd::Data(DataCmd::NextComment));
        assert!(s.doc.borrow().status.contains("no comments"), "{}", s.doc.borrow().status);
        s.doc.borrow_mut().wb.set_comments(0, vec![(1, 1, Some(officina_grid::comments::Comment::new("Ana", "check this\nsecond line")))]);
        run(Cmd::Data(DataCmd::NextComment));
        assert_eq!(s.grid.get_cloned().cursor, (1, 1));
        assert_eq!(s.doc.borrow().status, "B2 (1 of 1): Ana: check this");
        run(Cmd::Data(DataCmd::PrevComment));
        assert_eq!(s.grid.get_cloned().cursor, (1, 1), "the only one");
    }

    #[test]
    fn a_protected_workbook_structure_refuses_sheet_changes_until_unlocked() {
        use crate::data::DataCmd;
        use crate::tabs::TabCmd;
        let s = sheets_of(b"a,1\n");
        let run = |c: Cmd| {
            s.cmds.lock().unwrap().push(c);
            s.take_cmds();
        };
        run(Cmd::Data(DataCmd::AddSheet));
        assert_eq!(s.doc.borrow().wb.sheet_count(), 2);
        run(Cmd::Data(DataCmd::ProtectWorkbook));
        assert!(s.doc.borrow().wb.structure_protected());
        let refused = || s.doc.borrow().status.contains("structure is protected");
        run(Cmd::Data(DataCmd::AddSheet));
        assert!(refused() && s.doc.borrow().wb.sheet_count() == 2, "{}", s.doc.borrow().status);
        run(Cmd::Data(DataCmd::DeleteSheet));
        assert!(refused() && s.doc.borrow().wb.sheet_count() == 2, "{}", s.doc.borrow().status);
        run(Cmd::Data(DataCmd::RenameSheet));
        s.rename_text.set(TextEdit::new("Totals"));
        run(Cmd::Tab(TabCmd::RenameDone));
        assert_eq!(s.doc.borrow().wb.sheet_name(1), "Sheet2");
        run(Cmd::Data(DataCmd::MoveSheetLeft));
        assert_eq!(s.doc.borrow().wb.sheet_name(0), "Sheet1");
        // Cells still edit.
        assert!(s.doc.borrow_mut().type_into(0, 0, "5"));
        // Unlocked: sheets change again; the lock undoes too.
        run(Cmd::Data(DataCmd::ProtectWorkbook));
        assert!(!s.doc.borrow().wb.structure_protected());
        run(Cmd::Data(DataCmd::AddSheet));
        assert_eq!(s.doc.borrow().wb.sheet_count(), 3);
        // A lock with a password from a file stays on.
        let mut p = officina_grid::protection::SheetProtection::new(officina_grid::protection::ProtectionFormat::ExcelWorkbook);
        assert!(p.keep("workbookHashValue", "abc"));
        s.doc.borrow_mut().wb.set_structure_protection(Some(p));
        run(Cmd::Data(DataCmd::ProtectWorkbook));
        assert!(s.doc.borrow().wb.structure_protected() && s.doc.borrow().status.contains("password"), "{}", s.doc.borrow().status);
        let back = officina_grid::native::load(&officina_grid::native::save_to_vec(&s.doc.borrow().wb)).unwrap();
        assert_eq!(back.structure_protection(), s.doc.borrow().wb.structure_protection());
    }

    #[test]
    fn sheets_are_added_switched_renamed_and_tabbed() {
        use crate::tabs::TabCmd;
        let (mut d, _) = Doc::from_csv("t.csv", b"a,1\nb,2\n").unwrap();
        d.wb.recalc();
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let texts = || {
            let (tree, _) = pergola::view::render(&s, pergola::theme::Semantic::LIGHT);
            tree.iter().filter_map(|(_, n)| if let Node::Text { content, .. } = n { Some(content.clone()) } else { None }).collect::<Vec<String>>()
        };
        let run = |c: Cmd| {
            s.cmds.lock().unwrap().push(c);
            s.take_cmds();
        };
        assert!(texts().iter().any(|t| t == "Sheet1"));
        run(Cmd::Data(crate::data::DataCmd::AddSheet));
        assert_eq!((s.doc.borrow().wb.sheet_count(), s.doc.borrow().sheet), (2, 1));
        assert!(s.doc.borrow_mut().type_into(0, 0, "=Sheet1!B2*10"));
        assert_eq!(s.doc.borrow().wb.value(1, 0, 0), officina_grid::Value::Num(20.0));
        assert!(texts().iter().any(|t| t == "Sheet2"));
        // Rename: a taken name is refused and said; a good one follows into formulas.
        run(Cmd::Data(crate::data::DataCmd::RenameSheet));
        assert!(s.renaming.get());
        s.rename_text.set(TextEdit::new("sheet1"));
        run(Cmd::Tab(TabCmd::RenameDone));
        assert!(s.renaming.get());
        assert!(s.doc.borrow().status.contains("exists"), "{}", s.doc.borrow().status);
        s.rename_text.set(TextEdit::new("  Totals "));
        run(Cmd::Tab(TabCmd::RenameDone));
        assert!(!s.renaming.get());
        assert_eq!(s.doc.borrow().wb.sheet_name(1), "Totals");
        // Tab colour: the bar, a colour drawn on the tab, undone with the rest.
        run(Cmd::Data(crate::data::DataCmd::TabColor));
        assert!(s.coloring.get() && texts().iter().any(|t| t == "Tab colour"));
        run(Cmd::Tab(TabCmd::Color(Some(0x2E7D32))));
        assert!(!s.coloring.get());
        assert_eq!(s.doc.borrow().wb.sheet(1).tab_color, Some(0x2E7D32));
        let green = crate::tabs::color(0x2E7D32);
        let (tree, _) = pergola::view::render(&s, pergola::theme::Semantic::LIGHT);
        assert!(tree.iter().any(|(_, n)| matches!(n, Node::Rect { fill, .. } if *fill == green)));
        run(Cmd::Undo);
        assert_eq!(s.doc.borrow().wb.sheet(1).tab_color, None);
        run(Cmd::Redo);
        run(Cmd::Tab(TabCmd::Go(0)));
        assert_eq!(s.doc.borrow().sheet, 0);
        {
            let mut d = s.doc.borrow_mut();
            assert!(d.type_into(2, 0, "=Totals!A1+1"));
            assert_eq!(d.wb.value(0, 2, 0), officina_grid::Value::Num(21.0));
        }
        run(Cmd::Tab(TabCmd::Go(1)));
        // Undo back past the sheet's making: the view moves to a sheet that's there.
        for _ in 0..5 {
            run(Cmd::Undo);
        }
        assert_eq!(s.doc.borrow().wb.sheet_count(), 1);
        assert_eq!(s.doc.borrow().sheet, 0);
        // Move and delete: Data sheet with a formula reading it.
        run(Cmd::Data(crate::data::DataCmd::AddSheet));
        run(Cmd::Data(crate::data::DataCmd::AddSheet));
        assert_eq!(s.doc.borrow().wb.sheet_count(), 3);
        assert!(s.doc.borrow_mut().type_into(0, 0, "=Sheet1!B1+1"));
        run(Cmd::Data(crate::data::DataCmd::MoveSheetLeft));
        assert_eq!((s.doc.borrow().sheet, s.doc.borrow().wb.sheet_name(1)), (1, "Sheet3".to_string()));
        assert_eq!(s.doc.borrow().wb.value(1, 0, 0), officina_grid::Value::Num(2.0));
        run(Cmd::Tab(TabCmd::Go(0)));
        run(Cmd::Data(crate::data::DataCmd::DeleteSheet));
        assert_eq!(s.doc.borrow().wb.sheet_count(), 2);
        assert_eq!(s.doc.borrow().sheet, 0);
        assert_eq!(s.doc.borrow().wb.value(0, 0, 0), officina_grid::Value::Err(officina_grid::ErrorKind::Ref));
        run(Cmd::Undo);
        assert_eq!(s.doc.borrow().wb.sheet_count(), 3);
        assert_eq!(s.doc.borrow().wb.value(1, 0, 0), officina_grid::Value::Num(2.0));
        run(Cmd::Tab(TabCmd::Go(2)));
        run(Cmd::Data(crate::data::DataCmd::DeleteSheet));
        assert_eq!(s.doc.borrow().sheet, 1, "deleting the last shows the one before");
        // Undo the delete, the move, the formula and both sheets.
        for _ in 0..5 {
            run(Cmd::Undo);
        }
        assert_eq!(s.doc.borrow().wb.sheet_count(), 1);

        // Thousands of sheets: only the tabs that fit are drawn, quickly.
        {
            let mut d = s.doc.borrow_mut();
            for i in 2..=3000 {
                d.wb.add_sheet(&format!("Sheet{i}")).unwrap();
            }
        }
        run(Cmd::Tab(TabCmd::Go(2999)));
        let t0 = std::time::Instant::now();
        let t = texts();
        assert!(t0.elapsed() < std::time::Duration::from_millis(200), "{:?}", t0.elapsed());
        assert!(t.iter().any(|x| x == "Sheet3000"));
        assert!(!t.iter().any(|x| x == "Sheet10"));
        assert!(t.iter().filter(|x| x.starts_with("Sheet")).count() < 30);
    }

    #[test]
    fn the_pivot_field_list_moves_fields() {
        use crate::pivotpane::{Area, Totals};
        let (mut d, _) = Doc::from_csv("t.csv", b"Region,Product,Units\nNorth,Pear,3\nSouth,Fig,10\nNorth,Fig,7\n").unwrap();
        d.wb.recalc();
        crate::data::run(&mut d, CellRange::of((0, 0), (0, 0)), (0, 0), crate::data::DataCmd::InsertPivot);
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        let texts = || {
            let (tree, _) = pergola::view::render(&s, pergola::theme::Semantic::LIGHT);
            tree.iter().filter_map(|(_, n)| if let Node::Text { content, .. } = n { Some(content.clone()) } else { None }).collect::<Vec<String>>()
        };
        let run = |c: Cmd| {
            s.cmds.lock().unwrap().push(c);
            s.take_cmds();
        };
        // Away from any pivot it says why.
        let mut g = s.grid.get_cloned();
        g.cursor = (30, 30);
        g.anchor = (30, 30);
        s.grid.set(g);
        run(Cmd::Data(crate::data::DataCmd::PivotFields));
        assert!(!s.pivot_pane.get_cloned().open);
        assert!(s.doc.borrow().status.contains("pivot table"));
        let mut g = s.grid.get_cloned();
        g.cursor = (1, 0);
        g.anchor = (1, 0);
        s.grid.set(g);
        run(Cmd::Data(crate::data::DataCmd::PivotFields));
        assert!(s.pivot_pane.get_cloned().open);
        let t = texts();
        for want in ["“PivotTable1” Fields", "Region", "Product", "Units", "Rows: Region", "Values: Sum of Units", "Sum", "Grand total row", "Done"] {
            assert!(t.iter().any(|x| x == want), "{want} missing from {t:?}");
        }
        // A click on Product's row picks it, and stays off the grid.
        let mut app = App::new(s.clone());
        app.tick();
        let at = pergola::geom::Point::new(1200.0 - PIVOT_W + 40.0, TOOLBAR_H + FORMULA_H + 56.0 + PIVOT_ROW_H + 10.0);
        app.handle_event(Event::PointerDown { at });
        app.handle_event(Event::PointerUp { at });
        app.tick();
        s.take_cmds();
        assert_eq!(s.pivot_pane.get_cloned().picked, Some(1));
        assert_eq!(s.grid.get_cloned().cursor, (1, 0));
        run(Cmd::Pivot(PivotCmd::To(Some(Area::Columns))));
        assert!(texts().iter().any(|x| x == "Columns: Product"));
        run(Cmd::Pivot(PivotCmd::Agg(0, 2)));
        assert!(texts().iter().any(|x| x == "Values: Average of Units"));
        run(Cmd::Pivot(PivotCmd::Totals(Totals::Subtotals)));
        assert!(!s.doc.borrow().wb.pivots()[0].subtotals);
        // Emptying the pivot is refused in words.
        for f in [0, 1, 2] {
            run(Cmd::Pivot(PivotCmd::Pick(f)));
            run(Cmd::Pivot(PivotCmd::To(None)));
        }
        let e = s.pivot_pane.get_cloned().error;
        assert!(e.contains("at least one field") && texts().contains(&e), "{e}");
        run(Cmd::Pivot(PivotCmd::Close));
        assert!(!s.pivot_pane.get_cloned().open);
        for _ in 0..5 {
            assert!(s.doc.borrow_mut().undo());
        }
        assert_eq!(s.doc.borrow().wb.pivots()[0].cols.len(), 0);
    }

    #[test]
    fn a_chart_is_picked_moved_sized_edited_and_deleted() {
        let (mut d, _) = Doc::from_csv("t.csv", b"Fruit,Qty\npear,3\napple,10\nfig,7\n").unwrap();
        d.wb.recalc();
        let s = Sheets::new(d, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        s.cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::Chart(ChartKind::Column)));
        s.take_cmds();
        let mut app = App::new(s.clone());
        app.tick();
        let before = s.doc.borrow().wb.charts()[0].anchor;
        let gr = Sheets::grid_rect(1200.0, 800.0);
        // The chart's box on screen: from the source, less the scroll (none) and headers.
        let box_of = |s: &Sheets| {
            let a = s.doc.borrow().wb.charts()[0].anchor;
            let x = pergola::widgets::GridSource::col_left(&*s.source, a.from.1) + a.from.2 as f64 * 96.0 / 72.0;
            let y = pergola::widgets::GridSource::row_top(&*s.source, a.from.0) + a.from.3 as f64 * 96.0 / 72.0;
            (x, y)
        };
        let (x0, y0) = box_of(&s);
        // The body starts after the row and column headers.
        // A view of about 40 rows numbers its headers to row 64: two digits.
        let (hw, hh) = (pergola::widgets::GridView::header_width(64), pergola::widgets::grid_view::HEADER_H);
        let mid = |dx: f32, dy: f32| {
            let (bx, by) = (x0 as f32 + 120.0, y0 as f32 + 60.0);
            Point::new(gr.x() + hw + bx + dx, gr.y() + hh + by + dy)
        };
        let press = |app: &mut App<Sheets>, p: Point, to: Point| {
            app.handle_event(Event::PointerDown { at: p });
            app.handle_event(Event::PointerMove { at: Point::new((p.x + to.x) / 2.0, (p.y + to.y) / 2.0) });
            app.handle_event(Event::PointerMove { at: to });
            app.handle_event(Event::PointerUp { at: to });
            app.tick();
        };
        press(&mut app, mid(0.0, 0.0), mid(0.0, 0.0));
        assert_eq!(s.grid.get_cloned().picked, Some(0), "a click picks the chart");
        assert_eq!(s.picked_chart(), Some(0));
        // Dragged 150 px right and 100 px down: the anchor follows, one undo step.
        press(&mut app, mid(0.0, 0.0), mid(150.0, 100.0));
        let (x1, y1) = box_of(&s);
        assert!(((x1 - x0) - 150.0).abs() <= 1.5 && ((y1 - y0) - 100.0).abs() <= 1.5, "moved by {}, {}", x1 - x0, y1 - y0);
        assert!(s.doc.borrow_mut().undo());
        assert_eq!(s.doc.borrow().wb.charts()[0].anchor, before);
        app.tick();
        // Its corner sizes it: the top-left stays.
        let a = before;
        let src = &*s.source;
        let (x2, y2) = (pergola::widgets::GridSource::col_left(src, a.to.1) + a.to.2 as f64 * 96.0 / 72.0, pergola::widgets::GridSource::row_top(src, a.to.0) + a.to.3 as f64 * 96.0 / 72.0);
        let corner = Point::new(mid(0.0, 0.0).x + (x2 - x0) as f32 - 120.0 - 4.0, mid(0.0, 0.0).y + (y2 - y0) as f32 - 60.0 - 4.0);
        press(&mut app, corner, Point::new(corner.x + 80.0, corner.y + 40.0));
        let after = s.doc.borrow().wb.charts()[0].anchor;
        assert_eq!((after.from.0, after.from.1), (before.from.0, before.from.1), "{after:?}");
        assert!(after.to.1 > before.to.1 || after.to.2 > before.to.2, "{after:?}");
        // The chart bar: kind, title, legend.
        let texts = || {
            let (tree, _) = pergola::view::render(&s, pergola::theme::Semantic::LIGHT);
            tree.iter().filter_map(|(_, n)| if let Node::Text { content, .. } = n { Some(content.clone()) } else { None }).collect::<Vec<String>>()
        };
        let t = texts();
        for want in ["Chart", "Column", "Delete", "Done"] {
            assert!(t.iter().any(|x| x == want), "{want} missing from {t:?}");
        }
        for c in [Cmd::ChartKind(2), Cmd::ChartLegend(2), Cmd::ChartGroup(1)] {
            s.cmds.lock().unwrap().push(c);
            s.take_cmds();
        }
        s.chart_title.set(TextEdit::new("Fruit sold"));
        s.cmds.lock().unwrap().push(Cmd::ChartTitle);
        s.take_cmds();
        {
            let d = s.doc.borrow();
            let c = &d.wb.charts()[0];
            assert_eq!((c.kind, c.legend, c.grouping, c.title.clone()), (ChartKind::Line, Some(LegendPos::Bottom), Grouping::Stacked, Some(ChartText::Lit("Fruit sold".into()))));
        }
        // Delete with it picked takes it away; undo brings it back.
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Delete, modifiers: Modifiers::default(), chars: String::new() });
        app.tick();
        assert!(s.doc.borrow().wb.charts().is_empty());
        assert!(s.doc.borrow_mut().undo());
        assert_eq!(s.doc.borrow().wb.charts().len(), 1);
        // A click on a cell lets it go.
        press(&mut app, Point::new(gr.x() + 80.0, gr.y() + 60.0), Point::new(gr.x() + 80.0, gr.y() + 60.0));
        assert_eq!(s.grid.get_cloned().picked, None);
    }

    #[test]
    fn insert_and_delete_cells_shift_their_neighbours_and_formulas_follow() {
        use crate::data::DataCmd;
        let s = sheets_of(b"a,1,x\nb,2,y\nc,3,z\n");
        s.doc.borrow_mut().type_into(4, 2, "=B3");
        // B2 inserted, shift down: column B's 2 and 3 move down, A and C stay.
        select(&s, (1, 1), (1, 1));
        let items = crate::data::menu(&s.doc.borrow(), s.grid.get_cloned().selection(), (1, 1));
        assert!(items.iter().any(|(m, c)| *c == Some(DataCmd::InsertCellsDown) && m.label == "Insert Cells, Shift Down"));
        assert_eq!(data(&s, DataCmd::InsertCellsDown), "1 cell inserted; the cells below moved down.");
        assert_eq!((shown(&s, 1, 1), shown(&s, 2, 1), shown(&s, 3, 1)), ("".into(), "2".into(), "3".into()));
        assert_eq!((shown(&s, 1, 0), shown(&s, 1, 2)), ("b".into(), "y".into()));
        assert_eq!(s.doc.borrow().wb.formula_text(officina_grid::CellAddr::new(0, 4, 2)).as_deref(), Some("=B4"));
        // Deleting it again, shift up, puts them back; then shift left.
        assert_eq!(data(&s, DataCmd::DeleteCellsUp), "1 cell deleted; the cells below moved up.");
        assert_eq!((shown(&s, 1, 1), shown(&s, 2, 1), shown(&s, 3, 1)), ("2".into(), "3".into(), "".into()));
        select(&s, (0, 0), (1, 0));
        assert_eq!(data(&s, DataCmd::DeleteCellsLeft), "2 cells deleted; the cells to the right moved left.");
        assert_eq!((shown(&s, 0, 0), shown(&s, 0, 1), shown(&s, 0, 2)), ("1".into(), "x".into(), "".into()));
        assert_eq!((shown(&s, 2, 0), shown(&s, 2, 1)), ("c".into(), "3".into()));
        // Shift right, then one undo is the whole step.
        select(&s, (2, 0), (2, 0));
        data(&s, DataCmd::InsertCellsRight);
        assert_eq!((shown(&s, 2, 0), shown(&s, 2, 1), shown(&s, 2, 2)), ("".into(), "c".into(), "3".into()));
        s.cmds.lock().unwrap().push(Cmd::Undo);
        s.take_cmds();
        assert_eq!((shown(&s, 2, 0), shown(&s, 2, 1)), ("c".into(), "3".into()));
        // Merged cells among what would move are refused.
        s.doc.borrow_mut().run("Merge", vec![officina_grid::ops::GridOp::Merges { sheet: 0, list: vec![officina_grid::Rect { sheet: 0, r0: 1, c0: 0, r1: 1, c1: 1 }] }]);
        select(&s, (0, 1), (0, 1));
        assert!(data(&s, DataCmd::DeleteCellsUp).starts_with("Merged cells are among"));
    }

    #[test]
    fn the_custom_format_bar_takes_a_code_and_refuses_what_it_cannot_read() {
        use crate::format::FormatCmd;
        let s = sheets_of(b"1234.5\n2\n");
        select(&s, (0, 0), (1, 0));
        assert!(crate::format::menu(&s.doc.borrow(), s.grid.get_cloned().selection()).iter().any(|(m, c)| *c == Some(FormatCmd::Custom) && m.label == "Custom Format…"));
        fmt(&s, FormatCmd::Custom);
        assert!(s.coding.get());
        assert_eq!(s.code_text.get_cloned().text(), "General");
        s.code_text.set(TextEdit::new("0.000 \"kg\""));
        s.cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::CodeDone));
        s.take_cmds();
        assert!(!s.coding.get());
        assert_eq!(s.doc.borrow().status, "Format is 0.000 \"kg\": A1 shows 1234.500 kg.");
        assert_eq!(shown(&s, 1, 0), "2.000 kg");
        // A code it can't read keeps the bar open and changes nothing.
        fmt(&s, FormatCmd::Custom);
        s.code_text.set(TextEdit::new("0.0[oops]"));
        s.cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::CodeDone));
        s.take_cmds();
        assert!(s.coding.get() && s.doc.borrow().status.starts_with("Sheets doesn't understand"), "{}", s.doc.borrow().status);
        assert_eq!(shown(&s, 0, 0), "1234.500 kg");
        s.cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::CodeCancel));
        s.take_cmds();
        assert!(!s.coding.get());
    }

    #[test]
    fn larger_text_grows_rows_nobody_sized_and_smaller_brings_them_back() {
        use crate::format::FormatCmd;
        let s = sheets_of(b"a,b\nc,d\n");
        let h = |r: u32| { let d = s.doc.borrow(); d.wb.sheet(0).row_sizes.size(r) };
        let base = h(0);
        select(&s, (0, 0), (0, 1));
        for _ in 0..4 {
            fmt(&s, FormatCmd::Larger);
        }
        assert!(h(0) > base, "{} vs {base}", h(0));
        assert_eq!(h(1), base);
        for _ in 0..4 {
            fmt(&s, FormatCmd::Smaller);
        }
        assert_eq!(h(0), base);
    }

    #[test]
    fn duplicate_sheet_copies_cells_formats_sizes_and_merges_after_it() {
        use crate::data::DataCmd;
        let s = sheets_of(b"1,2\n3,4\n");
        {
            let mut d = s.doc.borrow_mut();
            d.type_into(2, 0, "=SUM(A1:B2)");
            d.run("Add Sheet", vec![officina_grid::ops::GridOp::add_sheet("Other".into())]);
            let sizes = officina_grid::ops::GridOp::Sizes { sheet: 0, rows: false, over: vec![(1, 140.0)] };
            let bold = officina_grid::ops::GridOp::restyle(&d.wb, officina_grid::Rect { sheet: 0, r0: 0, c0: 0, r1: 0, c1: 0 }, &|st: &officina_grid::style::Style| { let mut st = st.clone(); st.font.bold = true; st });
            let merge = officina_grid::ops::GridOp::Merges { sheet: 0, list: vec![officina_grid::Rect { sheet: 0, r0: 4, c0: 0, r1: 4, c1: 1 }] };
            let f = Some(d.wb.validation_formula("10", 0, (0, 0)).unwrap());
            let v = officina_grid::validation::Validation::new(0, vec![officina_grid::Rect { sheet: 0, r0: 0, c0: 0, r1: 9, c1: 0 }], officina_grid::validation::Allow::Whole, officina_grid::condfmt::CmpOp::LessOrEqual, f, None);
            let vs = officina_grid::ops::GridOp::validations(&d.wb, &[v]);
            d.run("Set up", vec![sizes, bold, merge, vs, officina_grid::ops::GridOp::TabColor { sheet: 0, color: Some(0xFF0000) }]);
            d.wb.define_name("Local", Some(0), "=$A$1").unwrap();
        }
        let name = s.doc.borrow().wb.sheet_name(0);
        assert_eq!(data(&s, DataCmd::DuplicateSheet), format!("Copied to {name} (2)."));
        s.doc.borrow_mut().wb.recalc();
        let d = s.doc.borrow();
        assert_eq!(d.sheet, 1);
        assert_eq!(d.wb.sheet_name(2), "Other");
        assert_eq!(d.wb.formula_text(officina_grid::CellAddr::new(1, 2, 0)).as_deref(), Some("=SUM(A1:B2)"));
        assert_eq!(d.wb.value(1, 2, 0), officina_grid::Value::Num(10.0));
        assert!(d.wb.style(officina_grid::CellAddr::new(1, 0, 0)).font.bold);
        assert_eq!(d.wb.sheet(1).col_sizes.size(1), 140.0);
        assert_eq!(d.wb.sheet(1).tab_color, Some(0xFF0000));
        assert_eq!(d.wb.merges(1).len(), 1);
        assert_eq!(d.wb.validations().iter().map(|v| v.sheet).collect::<Vec<_>>(), vec![0, 1]);
        assert!(d.wb.names().get(1, "Local").is_some_and(|n| n.scope == Some(1)));
        // "Other" moved along to place 2 and kept nothing of the copy's.
        assert!(d.wb.names().get(2, "Local").is_none());
        drop(d);
        // A second copy is numbered on; one undo takes a copy away whole.
        data(&s, DataCmd::DuplicateSheet);
        assert_eq!(s.doc.borrow().wb.sheet_name(2), format!("{name} (3)"));
        s.cmds.lock().unwrap().push(Cmd::Undo);
        s.take_cmds();
        assert_eq!(s.doc.borrow().wb.sheet_count(), 3);
        assert_eq!(s.doc.borrow().wb.sheet_name(2), "Other");
    }

    #[test]
    fn define_name_names_the_selection_and_formulas_and_go_to_use_it() {
        use crate::data::DataCmd;
        let s = sheets_of(b"1,2\n3,4\n");
        select(&s, (0, 0), (1, 1));
        data(&s, DataCmd::DefineName);
        assert!(s.naming.get());
        s.name_text.set(TextEdit::new("A1"));
        s.cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::NameDone));
        s.take_cmds();
        assert!(s.naming.get() && s.doc.borrow().status.contains("can't be a name"));
        s.name_text.set(TextEdit::new("Block"));
        s.cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::NameDone));
        s.take_cmds();
        assert!(!s.naming.get());
        let name = s.doc.borrow().wb.sheet_name(0);
        assert_eq!(s.doc.borrow().status, format!("Named {name}!$A$1:$B$2 Block."));
        s.doc.borrow_mut().type_into(3, 0, "=SUM(Block)");
        assert_eq!(shown(&s, 3, 0), "10");
        // Renamed to one cell; undo brings the range back.
        select(&s, (0, 1), (0, 1));
        data(&s, DataCmd::DefineName);
        s.name_text.set(TextEdit::new("block"));
        s.cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::NameDone));
        s.take_cmds();
        assert_eq!(s.doc.borrow().status, format!("block now means {name}!$B$1."));
        assert_eq!(shown(&s, 3, 0), "2");
        s.cmds.lock().unwrap().push(Cmd::Undo);
        s.take_cmds();
        assert_eq!(shown(&s, 3, 0), "10");
        let place = { let d = s.doc.borrow(); crate::data::go_to_place(&d.wb, d.sheet, "Block") };
        assert_eq!(place.map(|(_, r)| (r.r0, r.c0, r.r1, r.c1)), Ok((0, 0, 1, 1)));
    }

    #[test]
    fn indent_steps_text_in_and_the_grid_draws_it() {
        use crate::format::FormatCmd;
        use pergola::widgets::GridSource as _;
        let s = sheets_of(b"text\n");
        select(&s, (0, 0), (0, 0));
        assert_eq!(fmt(&s, FormatCmd::Indent(false)), "The text isn't indented.");
        fmt(&s, FormatCmd::Indent(true));
        assert_eq!(fmt(&s, FormatCmd::Indent(true)), "Indented 2 steps.");
        assert_eq!(s.source.cell(0, 0).map(|c| c.indent), Some(2));
        assert_eq!(s.doc.borrow().wb.style(officina_grid::CellAddr::new(0, 0, 0)).h_align, officina_grid::style::HAlign::Left);
        fmt(&s, FormatCmd::Indent(false));
        assert_eq!(fmt(&s, FormatCmd::Indent(false)), "Indent taken off.");
        assert_eq!(s.source.cell(0, 0).map(|c| c.indent), Some(0));
    }

    #[test]
    fn the_name_manager_lists_goes_to_and_deletes_names() {
        use crate::data::{DataCmd, NamesCmd};
        let s = sheets_of(b"1,2\n3,4\n");
        {
            let mut d = s.doc.borrow_mut();
            d.wb.define_name("Zed", None, "=Sheet1!$B$2").ok();
            let own = d.wb.sheet_name(0);
            d.wb.define_name("Block", None, &format!("='{own}'!$A$1:$B$2")).unwrap();
            d.wb.define_name("Rate", None, "=0.2").unwrap();
            d.wb.define_name(officina_grid::print::AREA, Some(0), "=$A$1:$B$2").unwrap();
        }
        s.doc.borrow_mut().type_into(3, 0, "=SUM(Block)");
        assert_eq!(shown(&s, 3, 0), "10");
        data(&s, DataCmd::NameManager);
        assert!(s.names_open.get());
        let rows = crate::data::name_rows(&s.doc.borrow().wb);
        let names: Vec<_> = rows.iter().map(|r| crate::data::shown_name(&r.name).to_string()).collect();
        assert_eq!(names[..2], ["Block".to_string(), "Rate".to_string()]);
        assert_eq!(names.last().map(String::as_str), Some("Print_Area"));
        // Go selects what Block covers; a constant has nowhere to go.
        select(&s, (1, 1), (1, 1));
        s.cmds.lock().unwrap().push(Cmd::Names(NamesCmd::Go(0)));
        s.take_cmds();
        let g = s.grid.get_cloned();
        assert_eq!((g.anchor, g.cursor), ((0, 0), (1, 1)));
        s.cmds.lock().unwrap().push(Cmd::Names(NamesCmd::Go(1)));
        s.take_cmds();
        assert!(s.doc.borrow().status.contains("not a place"), "{}", s.doc.borrow().status);
        // Delete: the formula shows #NAME?; undo brings it back.
        s.cmds.lock().unwrap().push(Cmd::Names(NamesCmd::Delete(0)));
        s.take_cmds();
        assert_eq!(s.doc.borrow().status, "Block deleted.");
        assert_eq!(shown(&s, 3, 0), "#NAME?");
        s.cmds.lock().unwrap().push(Cmd::Undo);
        s.take_cmds();
        assert_eq!(shown(&s, 3, 0), "10");
        s.cmds.lock().unwrap().push(Cmd::Names(NamesCmd::Close));
        s.take_cmds();
        assert!(!s.names_open.get());
    }

    #[test]
    fn hide_sheet_takes_its_tab_away_and_unhide_brings_it_back() {
        use crate::data::DataCmd;
        let s = sheets_of(b"1\n");
        s.doc.borrow_mut().run("Add", vec![officina_grid::ops::GridOp::add_sheet("Two".into()), officina_grid::ops::GridOp::add_sheet("Three".into())]);
        s.show_sheet(1);
        let status = data(&s, DataCmd::HideSheet);
        assert_eq!(status, "Two hidden; Data ▸ Unhide Two shows it again.");
        assert_eq!(s.doc.borrow().sheet, 2);
        let tabs: Vec<u16> = crate::tabs::visible(&s.doc.borrow().wb, 0, 2000.0).iter().map(|t| t.0).collect();
        assert_eq!(tabs, [0, 2]);
        let items = crate::data::menu(&s.doc.borrow(), s.grid.get_cloned().selection(), (0, 0));
        assert!(items.iter().any(|(m, c)| *c == Some(DataCmd::UnhideSheet(1)) && m.label == "Unhide Two"));
        // Go To doesn't open a hidden sheet.
        let place = { let d = s.doc.borrow(); crate::data::go_to_place(&d.wb, d.sheet, "Two!A1") };
        assert!(place.is_err_and(|e| e.contains("hidden")));
        // The last sheet showing can't go.
        data(&s, DataCmd::HideSheet);
        assert_eq!(s.doc.borrow().sheet, 0);
        assert_eq!(data(&s, DataCmd::HideSheet), "A workbook keeps at least one sheet showing.");
        assert_eq!(data(&s, DataCmd::UnhideSheet(1)), "Two shows again.");
        assert_eq!(s.doc.borrow().sheet, 1);
        // Opening a file whose first sheet is hidden shows the next one.
        let mut d = Doc::new("h");
        d.wb.add_sheet("B").unwrap();
        d.wb.sheet_mut(0).sheet_hidden = true;
        let t = Sheets::new(d, Mutable::new(ScrollState::default()), Mutable::new(GridState::default()), Mutable::new(Ui::default()), Mutable::new(0), (1200.0, 800.0));
        assert_eq!(t.doc.borrow().sheet, 1);
    }

    #[test]
    fn deleted_cells_turn_formulas_reading_them_into_ref_errors() {
        use crate::data::DataCmd;
        let s = sheets_of(b"1,x\n2,y\n3,z\n");
        {
            let mut d = s.doc.borrow_mut();
            d.type_into(0, 3, "=A2");
            d.type_into(1, 3, "=A3*10");
            d.type_into(2, 3, "=SUM(A2:A2)");
            d.type_into(3, 3, "=B2");
        }
        // A2 deleted, shift up: =A2 is #REF!, =A3 follows 3 up to A2.
        select(&s, (1, 0), (1, 0));
        data(&s, DataCmd::DeleteCellsUp);
        let f = |r: u32| s.doc.borrow().wb.formula_text(officina_grid::CellAddr::new(0, r, 3));
        assert_eq!(f(0).as_deref(), Some("=#REF!"));
        assert_eq!(f(1).as_deref(), Some("=A2*10"));
        assert_eq!(f(2).as_deref(), Some("=SUM(#REF!)"));
        assert_eq!(f(3).as_deref(), Some("=B2"));
        assert_eq!((shown(&s, 1, 3), shown(&s, 0, 3)), ("30".into(), "#REF!".into()));
        // One undo puts both halves back.
        s.cmds.lock().unwrap().push(Cmd::Undo);
        s.take_cmds();
        assert_eq!((f(0).as_deref(), f(1).as_deref()), (Some("=A2"), Some("=A3*10")));
        assert_eq!(shown(&s, 1, 0), "2");
        // With nothing past it to move, a deleted cell still breaks what read it.
        s.doc.borrow_mut().type_into(5, 1, "=D4");
        select(&s, (3, 3), (3, 3));
        data(&s, DataCmd::DeleteCellsLeft);
        assert_eq!(s.doc.borrow().wb.formula_text(officina_grid::CellAddr::new(0, 5, 1)).as_deref(), Some("=#REF!"));
    }

    #[test]
    fn rotation_border_styles_hex_colours_and_clear_comments() {
        use crate::data::DataCmd;
        use crate::format::{BorderKind, FormatCmd};
        use officina_grid::style::Line;
        use pergola::widgets::GridSource as _;
        let s = sheets_of(b"a,b\nc,d\ne,f\n");
        let st = |r: u32, c: u32| s.doc.borrow().wb.style(officina_grid::CellAddr::new(0, r, c)).clone();
        select(&s, (0, 0), (2, 1));
        assert_eq!(fmt(&s, FormatCmd::Rotate(90)), "Rotate Text Up.");
        assert_eq!(st(2, 1).rotation, 90);
        assert_eq!(s.source.cell(0, 0).map(|c| c.rotation), Some(90));
        fmt(&s, FormatCmd::Rotate(0));
        assert_eq!(st(0, 0).rotation, 0);
        // Thick outside: edges only; the middle row keeps none.
        fmt(&s, FormatCmd::Borders(BorderKind::ThickOutside));
        assert_eq!((st(0, 0).borders[2].line, st(0, 0).borders[0].line, st(2, 1).borders[3].line), (Line::Thick, Line::Thick, Line::Thick));
        assert_eq!(st(1, 0).borders[2].line, Line::None);
        fmt(&s, FormatCmd::Borders(BorderKind::DoubleBottom));
        assert_eq!((st(2, 0).borders[3].line, st(1, 0).borders[3].line), (Line::Double, Line::None));
        fmt(&s, FormatCmd::Borders(BorderKind::None));
        fmt(&s, FormatCmd::Borders(BorderKind::TopAndBottom));
        assert_eq!((st(0, 1).borders[2].line, st(2, 1).borders[3].line, st(1, 1).borders[2].line), (Line::Thin, Line::Thin, Line::None));
        // A typed colour; a bad one says how to write it.
        assert_eq!(crate::format::parse_hex("#abc"), Some(0xAABBCC));
        assert_eq!(crate::format::parse_hex("1f77b4"), Some(0x1F77B4));
        assert_eq!(crate::format::parse_hex("#12345g"), None);
        fmt(&s, FormatCmd::Colors(true));
        s.hex_text.set(TextEdit::new("teal"));
        s.cmds.lock().unwrap().push(Cmd::ColorHex);
        s.take_cmds();
        assert!(s.doc.borrow().status.starts_with("Type a colour") && s.color_bar.get() == Some(true));
        s.hex_text.set(TextEdit::new("#1F77B4"));
        s.cmds.lock().unwrap().push(Cmd::ColorHex);
        s.take_cmds();
        assert_eq!(st(1, 1).fill, Some(0x1F77B4));
        assert!(s.color_bar.get().is_none());
        // Clear Comments takes only the comments.
        s.doc.borrow_mut().run("Note", vec![officina_grid::ops::GridOp::Comments { sheet: 0, set: vec![(0, 0, Some(officina_grid::comments::Comment::new("me", "hi")))] }]);
        let items = crate::data::menu(&s.doc.borrow(), s.grid.get_cloned().selection(), (0, 0));
        assert!(items.iter().any(|(m, c)| *c == Some(DataCmd::ClearComments) && m.enabled));
        assert_eq!(data(&s, DataCmd::ClearComments), "Comment cleared.");
        assert!(s.doc.borrow().wb.comment(0, 0, 0).is_none());
        assert_eq!(shown(&s, 0, 0), "a");
    }

    #[test]
    fn border_pens_draw_their_line_and_colour() {
        use crate::format::{BorderKind, FormatCmd};
        use officina_grid::style::Line;
        let s = sheets_of(b"a,b\n");
        let st = |c: u32| s.doc.borrow().wb.style(officina_grid::CellAddr::new(0, 0, c)).clone();
        select(&s, (0, 0), (0, 1));
        assert_eq!(fmt(&s, FormatCmd::PenLine(2)), "Borders now draw dashed lines.");
        assert_eq!(fmt(&s, FormatCmd::PenColor(Some(0xC62828))), "Borders now draw in red.");
        assert!(crate::format::menu(&s.doc.borrow(), s.grid.get_cloned().selection()).iter().any(|(m, c)| *c == Some(FormatCmd::PenLine(2)) && m.label == "Border Line: Dashed"));
        fmt(&s, FormatCmd::Borders(BorderKind::All));
        assert_eq!((st(1).borders[3].line, st(1).borders[3].color), (Line::Dashed, Some(0xC62828)));
        // Thick keeps its own line, in the pen's colour.
        fmt(&s, FormatCmd::Borders(BorderKind::ThickBottom));
        assert_eq!((st(0).borders[3].line, st(0).borders[3].color), (Line::Thick, Some(0xC62828)));
    }

    #[test]
    fn a_name_s_reference_is_edited_in_the_name_manager() {
        use crate::data::NamesCmd;
        let s = sheets_of(b"1,2\n3,4\n");
        {
            let mut d = s.doc.borrow_mut();
            let own = d.wb.sheet_name(0);
            d.wb.define_name("Block", None, &format!("='{own}'!$A$1:$A$2")).unwrap();
            d.type_into(3, 0, "=SUM(Block)");
            d.wb.recalc();
        }
        assert_eq!(shown(&s, 3, 0), "4");
        let i = crate::data::name_rows(&s.doc.borrow().wb).iter().position(|r| r.name == "Block").unwrap();
        s.cmds.lock().unwrap().push(Cmd::Names(NamesCmd::Edit(i)));
        s.take_cmds();
        assert!(s.naming.get() && s.name_refers.get() && s.name_rename.get() == Some(i));
        assert!(s.name_text.get_cloned().text().starts_with('='));
        let tree = pergola::view::render(&s, pergola::theme::Semantic::LIGHT).0;
        assert!(tree.iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content == "Block refers to")));
        // Without its =, and the formulas using it follow.
        let own = s.doc.borrow().wb.sheet_name(0);
        s.name_text.set(TextEdit::new(&format!("'{own}'!$B$1:$B$2")));
        s.cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::NameDone));
        s.take_cmds();
        assert!(!s.naming.get(), "{}", s.doc.borrow().status);
        assert!(s.doc.borrow().status.starts_with("Block now refers to"), "{}", s.doc.borrow().status);
        assert_eq!(shown(&s, 3, 0), "6");
        // A constant, and one undo step back.
        assert!(crate::data::edit_name_refers(&mut s.doc.borrow_mut(), i, "=10").is_ok());
        assert_eq!(shown(&s, 3, 0), "10");
        assert!(s.doc.borrow_mut().undo());
        assert_eq!(shown(&s, 3, 0), "6");
        assert!(crate::data::edit_name_refers(&mut s.doc.borrow_mut(), i, " ").is_err());
        // Rename still renames.
        s.cmds.lock().unwrap().push(Cmd::Names(NamesCmd::Rename(i)));
        s.take_cmds();
        assert!(!s.name_refers.get());
    }

    #[test]
    fn renaming_a_name_rewrites_the_formulas_and_names_using_it() {
        use crate::data::NamesCmd;
        let s = sheets_of(b"1,2\n3,4\n");
        {
            let mut d = s.doc.borrow_mut();
            let own = d.wb.sheet_name(0);
            d.wb.define_name("Block", None, &format!("='{own}'!$A$1:$B$2")).unwrap();
            d.wb.define_name("Twice", None, "=SUM(Block)*2").unwrap();
        }
        {
            let mut d = s.doc.borrow_mut();
            d.type_into(3, 0, "=SUM(Block)");
            d.type_into(4, 0, "=Twice");
            d.type_into(5, 0, "=LET(Block,5,Block+1)");
        }
        assert_eq!((shown(&s, 3, 0), shown(&s, 4, 0), shown(&s, 5, 0)), ("10".into(), "20".into(), "6".into()));
        let i = crate::data::name_rows(&s.doc.borrow().wb).iter().position(|r| r.name == "Block").unwrap();
        s.cmds.lock().unwrap().push(Cmd::Names(NamesCmd::Rename(i)));
        s.take_cmds();
        assert!(s.naming.get() && s.name_rename.get() == Some(i));
        assert_eq!(s.name_text.get_cloned().text(), "Block");
        s.name_text.set(TextEdit::new("Twice"));
        s.cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::NameDone));
        s.take_cmds();
        assert!(s.naming.get() && s.doc.borrow().status.contains("already a name"));
        s.name_text.set(TextEdit::new("Grid"));
        s.cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::NameDone));
        s.take_cmds();
        assert_eq!(s.doc.borrow().status, "Block is now Grid; 1 formula with its own Block (LET or LAMBDA) is unchanged.");
        assert!(!s.naming.get() && s.name_rename.get().is_none());
        let f = |r: u32| s.doc.borrow().wb.formula_text(officina_grid::CellAddr::new(0, r, 0));
        assert_eq!(f(3).as_deref(), Some("=SUM(Grid)"));
        assert_eq!(f(5).as_deref(), Some("=LET(Block,5,Block+1)"));
        assert_eq!((shown(&s, 3, 0), shown(&s, 4, 0), shown(&s, 5, 0)), ("10".into(), "20".into(), "6".into()));
        assert!(s.doc.borrow().wb.names().get(0, "Block").is_none());
        // One undo: the old name and formulas back.
        s.cmds.lock().unwrap().push(Cmd::Undo);
        s.take_cmds();
        assert_eq!(f(3).as_deref(), Some("=SUM(Block)"));
        assert_eq!(shown(&s, 4, 0), "20");
    }

    #[test]
    fn ctrl_page_keys_step_through_shown_sheets_only() {
        let s = sheets_of(b"a\n");
        let run = |c: Cmd| { s.cmds.lock().unwrap().push(c); s.take_cmds(); };
        for _ in 0..3 {
            run(Cmd::Tab(crate::tabs::TabCmd::Add));
        }
        let wb = |f: &dyn Fn(&officina_grid::Workbook) -> Option<u16>| f(&s.doc.borrow().wb);
        assert_eq!(s.doc.borrow().wb.sheet_count(), 4);
        // Sheet 2 hidden: stepped over both ways; no wrapping at the ends.
        s.doc.borrow_mut().run("Hide", vec![officina_grid::ops::GridOp::HideSheet { sheet: 2, hidden: true }]);
        assert_eq!(wb(&|w| crate::tabs::step_sheet(w, 1, 1)), Some(3));
        assert_eq!(wb(&|w| crate::tabs::step_sheet(w, 3, -1)), Some(1));
        assert_eq!(wb(&|w| crate::tabs::step_sheet(w, 3, 1)), None);
        assert_eq!(wb(&|w| crate::tabs::step_sheet(w, 0, -1)), None);
        assert_eq!(wb(&|w| crate::tabs::step_sheet(w, 0, 0)), None);
    }

    #[test]
    fn window_keys_save_open_find_and_enter_the_cell_being_edited() {
        let s = sheets_of(b"a,b\n1,2\n");
        let ctrl = 0b0000_0001;
        // Ctrl+S with a cell open: the text is entered, then Save.
        let mut g = s.grid.get_cloned();
        g.select(1, 0);
        let mut ed = pergola::text_edit::TextEdit::new("");
        ed.insert("42");
        g.edit = Some(ed);
        s.grid.set(g);
        assert!(matches!(s.window_key(0x16, ctrl), Some(Cmd::Save)));
        assert!(s.grid.get_cloned().edit.is_none());
        assert_eq!(shown(&s, 1, 0), "42");
        assert!(matches!(s.window_key(0x16, 0b0001_0000), Some(Cmd::Save)), "right Ctrl too");
        assert!(matches!(s.window_key(0x45, 0), Some(Cmd::SaveAs)));
        assert!(matches!(s.window_key(0x12, ctrl), Some(Cmd::Open)));
        assert!(matches!(s.window_key(0x11, ctrl), Some(Cmd::NewWorkbook(_))));
        assert!(matches!(s.window_key(0x13, ctrl), Some(Cmd::Print)));
        assert!(matches!(s.window_key(0x09, ctrl), Some(Cmd::Author(AuthorCmd::FindOpen))));
        assert!(matches!(s.window_key(0x0b, ctrl | 0b10), Some(Cmd::Author(AuthorCmd::FindOpen))));
        assert!(matches!(s.window_key(0x3c, ctrl), Some(Cmd::Data(crate::data::DataCmd::NameManager))));
        // Other keys and modifiers stay with the view: plain S, Ctrl+Alt+S, Ctrl+Shift+S.
        for (u, m) in [(0x16, 0), (0x16, ctrl | 0b100), (0x16, ctrl | 0b10), (0x45, ctrl), (0x04, ctrl)] {
            assert!(s.window_key(u, m).is_none(), "{u:#x} {m:#b}");
        }
        // Nothing while the close question is up.
        s.closing.set(true);
        assert!(s.window_key(0x16, ctrl).is_none());
        s.closing.set(false);
    }

    #[test]
    fn f9_calculates_and_f3_lists_go_into_the_formula() {
        use crate::data::DataCmd;
        let s = sheets_of(b"a,b\n1,2\n");
        let run = |c: Cmd| { s.cmds.lock().unwrap().push(c); s.take_cmds(); };
        let commit = |row, col, text: &str| Sheets::act(&s.doc, &s.source, &s.rev, GridAction::Commit { row, col, text: text.into() });
        run(Cmd::Tab(crate::tabs::TabCmd::Add));
        s.doc.borrow_mut().sheet = 1;
        commit(0, 0, "=RAND()");
        s.doc.borrow_mut().sheet = 0;
        commit(2, 0, "=RAND()");
        let v = |sh, r| s.doc.borrow().wb.value(sh, r, 0).display();
        let (a, b) = (v(0, 2), v(1, 0));
        // Shift+F9: this sheet only.
        let Some(c) = s.window_key(0x42, 0b10) else { panic!("Shift+F9") };
        run(c);
        assert_eq!(s.doc.borrow().status, "Calculated this sheet.");
        assert_ne!(v(0, 2), a);
        // Volatile functions update everywhere on any calculation, as in Excel's automatic mode.
        assert_ne!(v(1, 0), b);
        // F9 and Ctrl+Alt+F9: every sheet.
        for m in [0, 0b101] {
            let (a, b) = (v(0, 2), v(1, 0));
            let Some(c) = s.window_key(0x42, m) else { panic!("F9 {m:#b}") };
            run(c);
            assert_eq!(s.doc.borrow().status, "Calculated every sheet.");
            assert!(v(0, 2) != a && v(1, 0) != b);
        }
        // F3 with no names says so; with names, a pick starts a formula.
        let Some(c) = s.window_key(0x3c, 0) else { panic!("F3") };
        run(c);
        assert!(!s.list.get_cloned().open);
        assert!(s.doc.borrow().status.contains("no names"), "{}", s.doc.borrow().status);
        select(&s, (1, 0), (1, 1));
        crate::data::define_name(&mut s.doc.borrow_mut(), CellRange { r0: 1, c0: 0, r1: 1, c1: 1 }, "Costs").unwrap();
        select(&s, (4, 0), (4, 0));
        run(s.window_key(0x3c, 0).unwrap());
        let p = s.list.get_cloned();
        assert!(p.open && p.kind == ListKind::Name && p.items == vec!["Costs".to_string()]);
        run(Cmd::ListPick(0));
        assert_eq!(s.grid.get_cloned().edit.as_ref().map(|e| e.text().to_string()).as_deref(), Some("=Costs"));
        // Shift+F3 while editing: the function at the caret, the editor kept open.
        let mut g = s.grid.get_cloned();
        let ed = g.edit.as_mut().unwrap();
        ed.set_text("=1+");
        ed.set_caret(3, false);
        s.grid.set(g);
        run(s.window_key(0x3c, 0b10).unwrap());
        assert_eq!(s.list.get_cloned().kind, ListKind::Function);
        assert!(s.grid.get_cloned().edit.is_some(), "the editor stays open");
        s.list_search.set(pergola::text_edit::TextEdit::new("sum"));
        let p = s.list.get_cloned();
        let k = p.shown("sum").iter().position(|&i| p.items[i] == "SUM").unwrap();
        run(Cmd::ListPick(k));
        assert_eq!(s.grid.get_cloned().edit.as_ref().unwrap().text(), "=1+SUM(");
        // F9 while editing stays with the editor.
        assert!(s.window_key(0x42, 0).is_none());
        // The menu names the keys.
        let items = crate::data::menu(&s.doc.borrow(), s.grid.get_cloned().selection(), (4, 0));
        let key = |c| items.iter().find(|(_, x)| *x == Some(c)).and_then(|(m, _)| m.shortcut.clone());
        assert_eq!([key(DataCmd::CalculateNow), key(DataCmd::CalculateSheet), key(DataCmd::InsertFunction), key(DataCmd::PasteName)].map(|k| k.unwrap_or_default()), ["F9", "Shift+F9", "Shift+F3", "F3"]);
    }

    #[test]
    fn autocomplete_and_pick_from_list_read_the_column_around_the_cell() {
        use pergola::widgets::GridSource;
        let s = sheets_of(b"fruit,n\nApple,1\nbanana,2\nBandana,3\napple,4\n12,5\n,6\nCherry,7\n");
        let wb = |f: &dyn Fn(&officina_grid::Workbook) -> Vec<String>| f(&s.doc.borrow().wb);
        // Row 6 is empty: the cells next to it above (0-5) and below (7) are its list;
        // entries once each, ignoring case; numbers left out.
        assert_eq!(wb(&|w| crate::data::column_entries(w, 0, 6, 0)), ["fruit", "Apple", "banana", "Bandana", "Cherry"]);
        assert_eq!(wb(&|w| crate::data::column_entries(w, 0, 8, 0)), ["Cherry"]);
        assert_eq!(s.source.complete(6, 0, "ap").as_deref(), Some("Apple"));
        assert_eq!(s.source.complete(6, 0, "ban"), None, "two entries");
        assert_eq!(s.source.complete(6, 0, "band").as_deref(), Some("Bandana"));
        assert_eq!(s.source.complete(6, 0, "apple"), None, "nothing left to add");
        assert_eq!(s.source.complete(6, 0, "1"), None);
        assert_eq!(s.source.complete(6, 0, "=a"), None);
        assert_eq!(s.source.complete(6, 1, "a"), None, "another column");
        // Alt+Down with no validation list: the column's entries, sorted.
        select(&s, (6, 0), (6, 0));
        s.cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::ChooseFromList));
        s.take_cmds();
        let p = s.list.get_cloned();
        assert!(p.open);
        assert_eq!(p.items, ["Apple", "banana", "Bandana", "Cherry", "fruit"]);
        s.cmds.lock().unwrap().push(Cmd::ListPick(1));
        s.take_cmds();
        assert_eq!(shown(&s, 6, 0), "banana");
        // A column with nothing: says so.
        select(&s, (3, 5), (3, 5));
        s.cmds.lock().unwrap().push(Cmd::Data(crate::data::DataCmd::ChooseFromList));
        s.take_cmds();
        assert!(!s.list.get_cloned().open);
        assert_eq!(s.doc.borrow().status, "There is nothing in this column to pick from.");
    }

    #[test]
    fn ctrl_brackets_go_to_precedents_and_dependents() {
        use crate::data::DataCmd;
        let s = sheets_of(b"1,2\n3,4\n5,6\n");
        let run = |c: Cmd| { s.cmds.lock().unwrap().push(c); s.take_cmds(); };
        run(Cmd::Tab(crate::tabs::TabCmd::Add));
        s.show_sheet(0);
        let commit = |row, col, text: &str| Sheets::act(&s.doc, &s.source, &s.rev, GridAction::Commit { row, col, text: text.into() });
        commit(0, 2, "=A1+B2");
        commit(0, 3, &format!("=SUM(A1:A2)+{}!B3", s.doc.borrow().wb.sheet_name(1)));
        for r in 0..3 {
            commit(r, 4, &format!("=A{}*2", r + 1));
        }
        let at = |sh: u16| { let g = s.grid.get_cloned(); (s.doc.borrow().sheet == sh, g.selection()) };
        let status = || s.doc.borrow().status.clone();
        let cr = |r0, c0, r1, c1| CellRange { r0, c0, r1, c1 };
        // The Ctrl+[ and Ctrl+] keys pick these commands.
        assert_eq!(crate::data::key_cmd('[', cr(0, 0, 0, 0), 100, 100), Some(DataCmd::Precedents));
        assert_eq!(crate::data::key_cmd(']', cr(0, 0, 0, 0), 100, 100), Some(DataCmd::Dependents));
        // C1 reads A1 and B2: the first selected, both named.
        select(&s, (0, 2), (0, 2));
        run(Cmd::Data(DataCmd::Precedents));
        assert_eq!(at(0), (true, cr(0, 0, 0, 0)));
        assert_eq!(status(), "Precedents (2): A1, B2.");
        // D1: the area on this sheet first; the other sheet's cell named with its sheet.
        select(&s, (0, 3), (0, 3));
        run(Cmd::Data(DataCmd::Precedents));
        assert_eq!(at(0), (true, cr(0, 0, 1, 0)));
        assert!(status().starts_with("Precedents (2): A1:A2, ") && status().ends_with("!B3."), "{}", status());
        // A2 is read by D1's range and by E2 only (not E1 or E3, which read their own rows).
        select(&s, (1, 0), (1, 0));
        run(Cmd::Data(DataCmd::Dependents));
        assert_eq!(at(0), (true, cr(0, 3, 0, 3)));
        assert_eq!(status(), "Dependents (2): D1, E2.");
        // Another sheet's cell: its dependent is shown on this sheet.
        s.show_sheet(1);
        select(&s, (2, 1), (2, 1));
        run(Cmd::Data(DataCmd::Dependents));
        assert_eq!(at(0), (true, cr(0, 3, 0, 3)));
        // Nothing to trace: said so, the selection kept.
        select(&s, (2, 1), (2, 1));
        run(Cmd::Data(DataCmd::Precedents));
        assert_eq!(status(), "This cell has no formula reading other cells.");
        run(Cmd::Data(DataCmd::Dependents));
        assert_eq!(status(), "No formula reads this cell.");
        assert_eq!(at(0).1, cr(2, 1, 2, 1));
    }

    #[test]
    fn a_formula_being_typed_shows_its_function_s_arguments() {
        let s = sheets_of(b"1,2\n");
        let parts = |s: &Sheets| -> Vec<(String, Weight)> {
            let tree = pergola::view::render(s, pergola::theme::Semantic::LIGHT).0;
            let y = TOOLBAR_H + FORMULA_H + 6.0;
            let mut v: Vec<(f32, String, Weight)> = tree.iter().filter_map(|(_, n)| match n {
                Node::Text { content, rect, style } if (rect.y() - y).abs() < 0.5 => Some((rect.x(), content.clone(), style.weight)),
                _ => None,
            }).collect();
            v.sort_by(|a, b| a.0.total_cmp(&b.0));
            v.into_iter().map(|(_, t, w)| (t, w)).collect()
        };
        let mut g = s.grid.get_cloned();
        g.select(3, 3);
        let mut ed = TextEdit::new("");
        ed.insert("=ROUND(A1, ");
        g.edit = Some(ed);
        s.grid.set(g);
        let p = parts(&s);
        let line: String = p.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(line, "ROUND(number, num_digits)");
        assert_eq!(p.iter().filter(|(_, w)| *w == Weight::Semibold).map(|(t, _)| t.as_str()).collect::<Vec<_>>(), ["num_digits"]);
        // Not a function call, or not editing: no tip.
        let mut g = s.grid.get_cloned();
        g.edit.as_mut().unwrap().set_text("=1+2");
        s.grid.set(g);
        assert!(parts(&s).is_empty());
        let mut g = s.grid.get_cloned();
        g.edit = None;
        s.grid.set(g);
        assert!(parts(&s).is_empty());
    }

    #[test]
    fn the_status_bar_shows_extend_selection_while_f8_is_on() {
        let s = sheets_of(b"1,2\n3,4\n");
        let mut app = App::new(s.clone());
        app.tick();
        // A press in the grid's body gives it the keys.
        let at = pergola::geom::Point::new(200.0, TOOLBAR_H + FORMULA_H + 60.0);
        app.handle_event(Event::PointerDown { at });
        app.handle_event(Event::PointerUp { at });
        app.tick();
        let has = |_: &App<Sheets>| pergola::view::render(&s, pergola::theme::Semantic::LIGHT).0.iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content == "Extend Selection"));
        assert!(!has(&app));
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::F(8), modifiers: Modifiers::default(), chars: String::new() });
        app.tick();
        assert!(s.grid.get_cloned().extending());
        assert!(has(&app));
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::F(8), modifiers: Modifiers::default(), chars: String::new() });
        app.tick();
        assert!(!has(&app));
    }

    #[test]
    fn the_status_bar_sums_up_the_selection() {
        let s = sheets_of(b"a,1\nb,2\n,3.5\n");
        select(&s, (0, 0), (2, 1));
        assert_eq!(s.selection_summary().as_deref(), Some("Average: 2.16666666666667   Count: 5   Sum: 6.5"));
        let tree = pergola::view::render(&s, pergola::theme::Semantic::LIGHT).0;
        assert!(tree.iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content.starts_with("Average: "))));
        // Text only: just the count. One cell: nothing.
        select(&s, (0, 0), (2, 0));
        assert_eq!(s.selection_summary().as_deref(), Some("Count: 2"));
        select(&s, (1, 1), (1, 1));
        assert_eq!(s.selection_summary(), None);
        select(&s, (5, 5), (9, 9));
        assert_eq!(s.selection_summary(), None, "nothing to count");
        // A whole column; an edit shows at once.
        select(&s, (0, 1), (officina_grid::addr::MAX_ROWS - 1, 1));
        assert_eq!(s.selection_summary().as_deref(), Some("Average: 2.16666666666667   Count: 3   Sum: 6.5"));
        Sheets::act(&s.doc, &s.source, &s.rev, GridAction::Commit { row: 3, col: 1, text: "10".into() });
        assert_eq!(s.selection_summary().as_deref(), Some("Average: 4.125   Count: 4   Sum: 16.5"));
        // Results show in the first number's format.
        select(&s, (0, 1), (0, 1));
        crate::format::set_code(&mut s.doc.borrow_mut(), CellRange { r0: 0, c0: 1, r1: 0, c1: 1 }, "0.00").unwrap();
        s.changed();
        select(&s, (0, 1), (3, 1));
        assert_eq!(s.selection_summary().as_deref(), Some("Average: 4.13   Count: 4   Sum: 16.50"));
        // Rows a filter hides are left out.
        {
            let mut d = s.doc.borrow_mut();
            let rect = officina_grid::Rect { sheet: 0, r0: 0, c0: 0, r1: 3, c1: 1 };
            let st = d.wb.filtered(0, Some(officina_grid::filter::AutoFilter { rect, conds: vec![(0, officina_grid::filter::Cond::Values(vec!["a".into(), "b".into()]))] }));
            d.run("Filter", vec![officina_grid::ops::GridOp::Filter(st)]);
        }
        s.changed();
        assert!(s.doc.borrow().wb.sheet(0).row_filtered(2), "the blank row is filtered out");
        assert_eq!(s.selection_summary().as_deref(), Some("Average: 1.50   Count: 2   Sum: 3.00"));
        // The menu on the summary chooses what shows: Min and Max on, Average off.
        let run = |c: Cmd| { s.cmds.lock().unwrap().push(c); s.take_cmds(); };
        run(Cmd::StatsMenu);
        assert!(s.stats_menu.get().open);
        let tree = pergola::view::render(&s, pergola::theme::Semantic::LIGHT).0;
        assert!(tree.iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content == "Numerical Count")));
        for i in [0, 2, 3, 4] {
            run(Cmd::StatsToggle(i));
        }
        assert_eq!(s.selection_summary().as_deref(), Some("Count: 2   Numerical Count: 2   Min: 1.00   Max: 2.00   Sum: 3.00"));
        // Nothing chosen that applies: no summary.
        for i in [1, 2, 3, 4, 5] {
            run(Cmd::StatsToggle(i));
        }
        assert_eq!(s.selection_summary(), None);
    }

    #[test]
    fn escape_closes_a_typed_bar_as_its_cancel_does() {
        use crate::data::DataCmd;
        let s = sheets_of(b"a,b\n1,2\n");
        let run = |c: Cmd| { s.cmds.lock().unwrap().push(c); s.take_cmds(); };
        assert!(s.authoring_escape().is_none());
        for c in [DataCmd::Themes, DataCmd::FormatChart, DataCmd::QuickAnalysis, DataCmd::Solver] {
            run(Cmd::Data(c));
            assert_eq!(s.splitting.get(), Some(c));
            let esc = s.authoring_escape();
            assert!(matches!(esc, Some(Cmd::Tab(crate::tabs::TabCmd::SplitCancel))), "{c:?}");
            run(esc.unwrap());
            assert!(s.splitting.get().is_none(), "{c:?}");
        }
        assert!(s.authoring_escape().is_none());
    }

    #[test]
    fn format_painter_paints_the_next_selection_once_or_until_escape() {
        use crate::data::DataCmd;
        use crate::format::FormatCmd;
        let s = sheets_of(b"1,x\n2,y\n3,z\n4,w\n");
        let run = |c: Cmd| { s.cmds.lock().unwrap().push(c); s.take_cmds(); };
        let st = |r, c| { let d = s.doc.borrow(); d.wb.style(officina_grid::CellAddr::new(0, r, c)).clone() };
        select(&s, (0, 0), (0, 0));
        run(Cmd::Format(FormatCmd::Bold));
        crate::format::set_code(&mut s.doc.borrow_mut(), CellRange { r0: 0, c0: 0, r1: 0, c1: 0 }, "0.00").unwrap();
        // A pointer selection with the painter off does nothing.
        select(&s, (1, 1), (1, 1));
        run(Cmd::Selected);
        assert!(!st(1, 1).font.bold);
        // On: the next selection (B1:B4) gets A1's formats in each cell; values stay.
        select(&s, (0, 0), (0, 0));
        run(Cmd::Data(DataCmd::FormatPainter));
        assert!(s.painter.borrow().is_some());
        select(&s, (0, 1), (3, 1));
        run(Cmd::Selected);
        for r in 0..4 {
            assert!(st(r, 1).font.bold && &*st(r, 1).num_fmt == "0.00", "B{}", r + 1);
        }
        assert_eq!(shown(&s, 2, 1), "z");
        assert!(s.painter.borrow().is_none(), "once, then off");
        assert_eq!(s.doc.borrow().status, "Formats painted.");
        // One undo step takes it all back.
        assert!(s.doc.borrow_mut().undo());
        assert!((0..4).all(|r| !st(r, 1).font.bold));
        // Pressed twice: stays on over several selections, until Escape.
        select(&s, (0, 0), (0, 0));
        run(Cmd::Data(DataCmd::FormatPainter));
        run(Cmd::Data(DataCmd::FormatPainter));
        for r in [1, 3] {
            select(&s, (r, 1), (r, 1));
            run(Cmd::Selected);
        }
        assert!(st(1, 1).font.bold && st(3, 1).font.bold && !st(2, 1).font.bold);
        let esc = s.authoring_escape();
        assert!(matches!(esc, Some(Cmd::PainterOff)));

        run(esc.unwrap());
        assert!(s.painter.borrow().is_none());
        select(&s, (2, 1), (2, 1));
        run(Cmd::Selected);
        assert!(!st(2, 1).font.bold);
    }

    #[test]
    fn zoom_scales_rows_columns_and_text_and_keeps_the_top_left_cell() {
        use crate::data::DataCmd;
        use pergola::widgets::GridSource;
        let s = sheets_of(b"a,b\n1,2\n3,4\n");
        let run = |c: Cmd| { s.cmds.lock().unwrap().push(c); s.take_cmds(); };
        assert_eq!(s.zoom_percent(), 100);
        let (top10, left3) = (s.source.row_top(10), s.source.col_left(3));
        let text = s.source.cell(0, 0).and_then(|v| v.size).unwrap_or(pergola::theme::type_size::SM);
        let (fit_w, fit_h) = (s.source.fit_width(0), s.source.fit_height(0));
        // Scrolled to row 11 and column D, then 200 %: the same cell at the top left.
        let mut st = s.scroll.get();
        st.physics.set_max(1e9);
        st.physics_x.set_max(1e9);
        st.physics.set_position(top10);
        st.physics_x.set_position(left3);
        s.scroll.set(st);
        run(Cmd::Zoom(200));
        assert_eq!(s.zoom_percent(), 200);
        assert_eq!(s.source.row_top(10), 2.0 * top10);
        assert_eq!(s.source.col_left(3), 2.0 * left3);
        assert_eq!((s.scroll.get().physics.y, s.scroll.get().physics_x.y), (2.0 * top10, 2.0 * left3));
        assert_eq!((s.source.row_at(2.0 * top10 + 1.0), s.source.col_at(2.0 * left3 + 1.0)), (10, 3));
        assert_eq!(s.source.cell(0, 0).and_then(|v| v.size), Some(2.0 * text));
        // A fitted width or height is in 100 % units whatever the zoom.
        assert_eq!((s.source.fit_width(0), s.source.fit_height(0)), (fit_w, fit_h));
        // Ctrl+Alt+= and Ctrl+Alt+-: 10 % steps, to the step below or above.
        let (ctrl_alt, ctrl) = (0b0101, 0b0001);
        let zin = s.window_key(0x2e, ctrl_alt);
        assert!(matches!(zin, Some(Cmd::Data(DataCmd::ZoomIn))));
        assert!(matches!(s.window_key(0x2d, ctrl_alt), Some(Cmd::Data(DataCmd::ZoomOut))));
        assert!(s.window_key(0x2e, ctrl).is_none() && s.window_key(0x2e, ctrl_alt | 0b1000).is_none());
        run(zin.unwrap());
        assert_eq!(s.zoom_percent(), 210);
        run(Cmd::Zoom(105));
        run(Cmd::Data(DataCmd::ZoomOut));
        assert_eq!(s.zoom_percent(), 100);
        run(Cmd::Zoom(105));
        run(Cmd::Data(DataCmd::ZoomIn));
        assert_eq!(s.zoom_percent(), 110);
        // Kept to 10–400 %.
        run(Cmd::Zoom(1000));
        assert_eq!(s.zoom_percent(), 400);
        run(Cmd::Zoom(1));
        assert_eq!(s.zoom_percent(), 10);
        run(Cmd::Data(DataCmd::Zoom100));
        assert_eq!(s.zoom_percent(), 100);
        assert_eq!(s.source.row_top(10), top10);
        // Zoom to Selection: two cells fill the grid, at its top left.
        select(&s, (1, 0), (2, 1));
        run(Cmd::Data(DataCmd::ZoomSelection));
        let z = s.zoom_percent();
        assert!(z > 100, "{z}");
        assert_eq!((s.scroll.get().physics.y, s.scroll.get().physics_x.y), (s.source.row_top(1), 0.0));
        // Each sheet keeps its own zoom, and the file keeps it.
        s.doc.borrow_mut().run("Add", vec![officina_grid::ops::GridOp::add_sheet("Two".into())]);
        s.show_sheet(1);
        assert_eq!(s.zoom_percent(), 100);
        run(Cmd::Zoom(75));
        s.show_sheet(0);
        assert_eq!(s.zoom_percent(), z);
        assert_eq!(s.doc.borrow().wb.sheet(1).zoom, 75);
        // The status bar shows the percent; the toolbar has the Format Painter icon.
        let tree = pergola::view::render(&s, pergola::theme::Semantic::LIGHT).0;
        let has = |t: &str| tree.iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content == t));
        assert!(has(&format!("{z}%")) && has(&pergola::widgets::phosphor::PAINT_ROLLER.to_string()));
    }

    #[test]
    fn font_mono_draws_in_the_monospace_face_and_files_keep_the_name() {
        use crate::format::FormatCmd;
        use pergola::widgets::GridSource;
        let s = sheets_of(b"abc,def\n");
        select(&s, (0, 0), (0, 0));
        assert_eq!(fmt(&s, FormatCmd::Mono(true)), "Text is in a monospace font (Courier New).");
        assert_eq!(s.doc.borrow().wb.style(officina_grid::CellAddr::new(0, 0, 0)).font.name.as_deref(), Some("Courier New"));
        assert!(s.source.cell(0, 0).unwrap().mono && !s.source.cell(0, 1).unwrap().mono);
        let menu = crate::format::menu(&s.doc.borrow(), s.grid.get_cloned().selection());
        assert!(menu.iter().any(|(m, c)| *c == Some(FormatCmd::Mono(true)) && m.mark == pergola::widgets::Mark::Radio(true)));
        // A file's monospace fonts draw mono; others sans.
        for (name, mono) in [("Consolas", true), ("Menlo", true), ("JetBrains Mono", true), ("Source Code Pro", true), ("Arial", false), ("Calibri", false)] {
            assert_eq!(crate::source::is_mono_font(name), mono, "{name}");
        }
        fmt(&s, FormatCmd::Mono(false));
        assert!(s.doc.borrow().wb.style(officina_grid::CellAddr::new(0, 0, 0)).font.name.is_none());
        assert!(!s.source.cell(0, 0).unwrap().mono);
        assert!(s.doc.borrow_mut().undo());
        let x = officina_convert::xlsx::write(&s.doc.borrow().wb, Vec::new()).unwrap();
        let (back, _) = officina_convert::xlsx::read(&x).unwrap();
        assert_eq!(back.style(officina_grid::CellAddr::new(0, 0, 0)).font.name.as_deref(), Some("Courier New"));
    }

    #[test]
    fn gridlines_and_headings_turn_off_per_sheet_and_files_keep_them() {
        use crate::data::DataCmd;
        use pergola::widgets::GridSource;
        let s = sheets_of(b"a,b\n1,2\n");
        let checked = |s: &Sheets, c: DataCmd| crate::data::menu(&s.doc.borrow(), s.grid.get_cloned().selection(), (0, 0)).iter().any(|(m, x)| *x == Some(c) && m.mark == pergola::widgets::Mark::Check(true));
        assert!(s.source.show_grid() && s.source.show_headings() && checked(&s, DataCmd::Gridlines) && checked(&s, DataCmd::Headings));
        s.doc.borrow_mut().dirty = false;
        assert_eq!(data(&s, DataCmd::Gridlines), "Gridlines hidden.");
        assert!(!s.source.show_grid() && s.source.show_headings() && !checked(&s, DataCmd::Gridlines));
        assert!(s.doc.borrow().dirty, "the file keeps it, so saving does");
        assert_eq!(data(&s, DataCmd::Headings), "Headings hidden.");
        assert!(!s.source.show_headings());
        // Another sheet shows both; this one keeps its own.
        data(&s, DataCmd::AddSheet);
        assert!(s.source.show_grid() && s.source.show_headings());
        let x = officina_convert::xlsx::write(&s.doc.borrow().wb, Vec::new()).unwrap();
        let (back, _) = officina_convert::xlsx::read(&x).unwrap();
        assert_eq!((back.sheet(0).show_grid, back.sheet(0).show_headings, back.sheet(1).show_grid), (false, false, true));
        s.doc.borrow_mut().sheet = 0;
        assert_eq!(data(&s, DataCmd::Gridlines), "Gridlines shown.");
        assert!(s.source.show_grid());
    }

    #[test]
    fn cell_styles_set_font_fill_and_borders_and_keep_the_number_format() {
        use crate::format::{FormatCmd, CELL_STYLES};
        let s = sheets_of(b"Total,0.5\n");
        let style = |s: &Sheets, c: u32| s.doc.borrow().wb.style(officina_grid::CellAddr::new(0, 0, c)).clone();
        select(&s, (0, 1), (0, 1));
        fmt(&s, FormatCmd::Number(3));
        let at = |name: &str| CELL_STYLES.iter().position(|x| x.0 == name).unwrap();
        assert_eq!(fmt(&s, FormatCmd::CellStyle(at("Bad"))), "Cell style Bad.");
        let st = style(&s, 1);
        assert_eq!((st.fill, st.font.color, &*st.num_fmt), (Some(0xFFC7CE), Some(0x9C0006), "0%"));
        let menu = crate::format::menu(&s.doc.borrow(), s.grid.get_cloned().selection());
        assert!(menu.iter().any(|(m, c)| *c == Some(FormatCmd::CellStyle(at("Bad"))) && m.mark == pergola::widgets::Mark::Radio(true)));
        // Heading 1: bold 15 pt over a thick line; Total: thin over, double under.
        fmt(&s, FormatCmd::CellStyle(at("Heading 1")));
        let st = style(&s, 1);
        assert!(st.fill.is_none() && st.font.bold && st.font.size == Some(300) && st.borders[3].line == officina_grid::style::Line::Thick);
        select(&s, (0, 0), (0, 1));
        fmt(&s, FormatCmd::CellStyle(at("Total")));
        let st = style(&s, 0);
        assert!(st.font.bold && st.borders[2].line == officina_grid::style::Line::Thin && st.borders[3].line == officina_grid::style::Line::Double && st.font.size.is_none());
        // Normal takes it all off but the number format; one undo step each.
        fmt(&s, FormatCmd::CellStyle(at("Normal")));
        let st = style(&s, 1);
        assert!(!st.font.bold && st.borders == [Default::default(); 4] && &*st.num_fmt == "0%");
        assert!(s.doc.borrow_mut().undo());
        assert!(style(&s, 1).font.bold);
        // Files keep the look.
        let x = officina_convert::xlsx::write(&s.doc.borrow().wb, Vec::new()).unwrap();
        let (back, _) = officina_convert::xlsx::read(&x).unwrap();
        assert_eq!(back.style(officina_grid::CellAddr::new(0, 0, 0)).borders[3].line, officina_grid::style::Line::Double);
    }

    #[test]
    fn a_filter_column_keeps_rows_by_fill_or_text_colour() {
        use crate::data::{DataCmd, FILL_COND, FONT_COND};
        use crate::format::FormatCmd;
        let s = sheets_of(b"Item\na\nb\nc\nd\n");
        select(&s, (2, 0), (3, 0));
        fmt(&s, FormatCmd::Color(true, Some(0xFFC7CE)));
        select(&s, (4, 0), (4, 0));
        fmt(&s, FormatCmd::Color(false, Some(0xFF0000)));
        let hidden = |s: &Sheets| (1..=4).filter(|&r| s.doc.borrow().wb.sheet(0).row_hidden(r)).collect::<Vec<u32>>();
        select(&s, (1, 0), (1, 0));
        data(&s, DataCmd::Filter);
        s.cmds.lock().unwrap().push(Cmd::FilterOpen(0, 0));
        s.cmds.lock().unwrap().push(Cmd::FilterCond(FILL_COND));
        s.take_cmds();
        assert_eq!(s.filter.get_cloned().colors, [None, Some(0xFFC7CE)], "the column's fills, as met");
        assert_eq!(s.filter_a.get_cloned().text(), "FFC7CE", "the first colour is chosen");
        assert_eq!(crate::data::color_label(Some(0xFFC7CE), true), "Light red");
        s.cmds.lock().unwrap().push(Cmd::FilterApply);
        s.take_cmds();
        assert_eq!(hidden(&s), [1, 4], "{}", s.doc.borrow().status);
        // Opened again, it shows; then No fill keeps the others.
        s.cmds.lock().unwrap().push(Cmd::FilterOpen(0, 0));
        s.take_cmds();
        assert_eq!((s.filter.get_cloned().cond, s.filter_a.get_cloned().text().to_string()), (FILL_COND, "FFC7CE".into()));
        s.cmds.lock().unwrap().push(Cmd::FilterColor(0));
        s.cmds.lock().unwrap().push(Cmd::FilterApply);
        s.take_cmds();
        assert_eq!(hidden(&s), [2, 3]);
        // Text colour: red keeps d.
        s.cmds.lock().unwrap().push(Cmd::FilterOpen(0, 0));
        s.cmds.lock().unwrap().push(Cmd::FilterCond(FONT_COND));
        s.take_cmds();
        assert_eq!(s.filter.get_cloned().colors, [None, Some(0xFF0000)]);
        s.cmds.lock().unwrap().push(Cmd::FilterApply);
        s.take_cmds();
        assert_eq!(hidden(&s), [1, 2, 3]);
        assert!(crate::data::filter_cond(FILL_COND, "red", "").is_err());
    }

    #[test]
    fn f4_repeats_the_last_command_on_the_new_selection() {
        use crate::data::DataCmd;
        use crate::format::FormatCmd;
        let s = sheets_of(b"a,b,c\n1,2,3\n4,5,6\n7,8,9\n");
        let run = |c: Cmd| { s.cmds.lock().unwrap().push(c); s.take_cmds(); };
        run(Cmd::Repeat);
        assert_eq!(s.doc.borrow().status, "There's nothing to repeat yet.");
        let bold = |r, c| { let d = s.doc.borrow(); d.wb.style(officina_grid::CellAddr::new(0, r, c)).font.bold };
        select(&s, (1, 0), (1, 0));
        run(Cmd::Format(FormatCmd::Bold));
        assert!(bold(1, 0));
        select(&s, (2, 1), (3, 2));
        run(Cmd::Repeat);
        assert!(bold(2, 1) && bold(3, 2) && !bold(2, 0));
        // A data command replaces it; a bar-opening one does not.
        select(&s, (1, 0), (1, 0));
        data(&s, DataCmd::InsertRows);
        assert_eq!(shown(&s, 2, 0), "1");
        run(Cmd::Format(FormatCmd::Colors(true)));
        s.color_bar.set(None);
        select(&s, (0, 0), (0, 0));
        run(Cmd::Repeat);
        assert_eq!((shown(&s, 0, 0), shown(&s, 1, 0)), ("".into(), "a".into()));
        // Not repeatable: Go To.
        data(&s, DataCmd::GoTo);
        assert_eq!(s.last_repeat.get(), Some(Cmd::Data(DataCmd::InsertRows)));
    }

    #[test]
    fn goal_seek_show_formulas_and_autofit_from_the_menu() {
        use crate::data::DataCmd;
        use crate::tabs::TabCmd;
        use pergola::widgets::GridSource;
        let s = sheets_of(b"Price,Total\n10,=A2*2+5\na very long piece of text in a cell,\n");
        {
            let mut d = s.doc.borrow_mut();
            d.type_into(1, 1, "=A2*2+5");
            d.wb.recalc();
        }
        select(&s, (1, 1), (1, 1));
        let run = |t: TabCmd| { s.cmds.lock().unwrap().push(Cmd::Tab(t)); s.take_cmds(); };
        // Goal Seek: the bar starts with the value and the input cell.
        data(&s, DataCmd::GoalSeek);
        assert!(s.seeking.get());
        assert_eq!(s.seek_text.get_cloned().text(), "25, A2");
        s.seek_text.set(TextEdit::new("45, A2"));
        run(TabCmd::SeekDone);
        assert!(!s.seeking.get(), "{}", s.doc.borrow().status);
        assert_eq!(s.doc.borrow().status, "Goal Seek set A2 to 20, so B2 is 45.");
        assert_eq!((shown(&s, 1, 0), shown(&s, 1, 1)), ("20".into(), "45".into()));
        assert!(s.doc.borrow_mut().undo());
        assert_eq!(shown(&s, 1, 1), "25");
        // Show Formulas: the formula as typed, then the value again.
        let text = |s: &Sheets| s.source.cell(1, 1).map(|v| v.text.to_string()).unwrap_or_default();
        assert_eq!(text(&s), "25");
        data(&s, DataCmd::ShowFormulas);
        assert_eq!(text(&s), "=A2*2+5");
        assert_eq!(s.source.cell(1, 0).map(|v| v.text.to_string()).as_deref(), Some("10"));
        data(&s, DataCmd::ShowFormulas);
        assert_eq!(text(&s), "25");
        // AutoFit Column Width: column A grows to its long text, one undo step.
        let width = |s: &Sheets| { let d = s.doc.borrow(); d.wb.sheet(d.sheet).col_sizes.size(0) };
        let before = width(&s);
        select(&s, (0, 0), (2, 0));
        assert_eq!(data(&s, DataCmd::AutoFitCols), "Fitted 1 column to its contents.");
        assert!(width(&s) > before + 50.0, "{} -> {}", before, width(&s));
        assert!(s.doc.borrow_mut().undo());
        assert_eq!(width(&s), before);
        // AutoFit Row Height: a wrapped cell's row grows.
        {
            let mut d = s.doc.borrow_mut();
            let r = officina_grid::Rect::cell(officina_grid::addr::CellAddr::new(0, 2, 0));
            let op = officina_grid::ops::GridOp::restyle(&d.wb, r, |st| officina_grid::style::Style { wrap: true, ..st.clone() });
            d.run("Wrap", vec![op]);
        }
        let height = |s: &Sheets| { let d = s.doc.borrow(); d.wb.sheet(d.sheet).row_sizes.size(2) };
        let before = height(&s);
        select(&s, (2, 0), (2, 0));
        assert_eq!(data(&s, DataCmd::AutoFitRows), "Fitted 1 row to its contents.");
        assert!(height(&s) > before, "{} -> {}", before, height(&s));
    }

    #[test]
    fn custom_sort_orders_by_several_columns_named_by_letter_or_header() {
        use crate::data::DataCmd;
        use crate::tabs::TabCmd;
        let s = sheets_of(b"Region,Sales,Rep\nWest,5,Ann\nEast,7,Bo\nWest,9,Cy\nEast,2,Di\n");
        select(&s, (1, 0), (1, 0));
        let run = |t: TabCmd| { s.cmds.lock().unwrap().push(Cmd::Tab(t)); s.take_cmds(); };
        data(&s, DataCmd::CustomSort);
        assert!(s.sorting.get());
        assert_eq!(s.sort_text.get_cloned().text(), "Region");
        s.sort_text.set(TextEdit::new("Region, Wage desc"));
        run(TabCmd::SortDone);
        assert!(s.sorting.get() && s.doc.borrow().status.contains("isn't a column"), "{}", s.doc.borrow().status);
        s.sort_text.set(TextEdit::new("region then B desc"));
        run(TabCmd::SortDone);
        assert!(!s.sorting.get());
        assert_eq!(s.doc.borrow().status, "Sorted 4 rows by A, then B (Z to A) (the first row is kept as the header).");
        let reps: Vec<String> = (1..5).map(|r| shown(&s, r, 2)).collect();
        assert_eq!(reps, ["Bo", "Di", "Cy", "Ann"]);
        assert_eq!(shown(&s, 0, 0), "Region");
        // A column twice is refused.
        data(&s, DataCmd::CustomSort);
        s.sort_text.set(TextEdit::new("A, Region"));
        run(TabCmd::SortDone);
        assert!(s.doc.borrow().status.contains("twice"));
        run(TabCmd::SortCancel);
        assert!(!s.sorting.get());
    }

    #[test]
    fn a_typed_rotation_angle_turns_the_text() {
        use crate::format::FormatCmd;
        use crate::tabs::TabCmd;
        let s = sheets_of(b"a\n");
        select(&s, (0, 0), (0, 0));
        let run = |t: TabCmd| { s.cmds.lock().unwrap().push(Cmd::Tab(t)); s.take_cmds(); };
        fmt(&s, FormatCmd::Angle);
        assert!(s.angling.get());
        assert_eq!(s.angle_text.get_cloned().text(), "0");
        s.angle_text.set(TextEdit::new("120"));
        run(TabCmd::AngleDone);
        assert!(s.angling.get() && s.doc.borrow().status.contains("outside"));
        s.angle_text.set(TextEdit::new("-30°"));
        run(TabCmd::AngleDone);
        assert!(!s.angling.get());
        assert_eq!(s.doc.borrow().status, "Text turned -30°.");
        assert_eq!(s.doc.borrow().wb.style(officina_grid::CellAddr::new(0, 0, 0)).rotation, -30);
        let items = crate::format::menu(&s.doc.borrow(), s.grid.get_cloned().selection());
        assert!(items.iter().any(|(m, c)| *c == Some(FormatCmd::Angle) && m.label == "Rotation Angle…"));
    }

    #[test]
    fn duplicate_sheet_brings_charts_and_tables_under_fresh_names() {
        use crate::data::DataCmd;
        let s = sheets_of(b"Item,Qty\nA,1\nB,2\n");
        select(&s, (0, 0), (2, 1));
        data(&s, DataCmd::FormatAsTable);
        data(&s, DataCmd::Chart(officina_grid::charts::ChartKind::Column));
        let (tables0, charts0) = { let d = s.doc.borrow(); (d.wb.tables().len(), d.wb.charts().len()) };
        assert_eq!((tables0, charts0), (1, 1));
        let tname = s.doc.borrow().wb.tables()[0].name.to_string();
        s.doc.borrow_mut().type_into(5, 0, &format!("=SUM({tname}[Qty])"));
        data(&s, DataCmd::DuplicateSheet);
        // The copy's formula names the copied table; the original's doesn't change.
        let ft = |sh: u16| s.doc.borrow().wb.formula_text(officina_grid::CellAddr::new(sh, 5, 0));
        assert_eq!(ft(1), Some(format!("=SUM({tname}_2[Qty])")));
        assert_eq!(ft(0), Some(format!("=SUM({tname}[Qty])")));
        s.doc.borrow_mut().wb.recalc();
        assert_eq!(s.doc.borrow().wb.value(1, 5, 0), officina_grid::Value::Num(3.0));
        let d = s.doc.borrow();
        assert_eq!(d.wb.tables().len(), 2);
        let copy = &d.wb.tables()[1];
        assert_eq!((copy.name.to_string(), copy.rect.sheet), (format!("{tname}_2"), 1));
        assert_eq!(d.wb.charts().len(), 2);
        let ch = &d.wb.charts()[1];
        assert_eq!(ch.anchor.sheet, 1);
        assert!(ch.series.iter().all(|se| se.vals.sheet == 1));
        assert_eq!(d.wb.charts()[0].anchor.sheet, 0);
    }

    #[test]
    fn renaming_a_name_reaches_conditional_formats_and_validations() {
        use crate::data::NamesCmd;
        let s = sheets_of(b"1\n5\n");
        {
            let mut d = s.doc.borrow_mut();
            d.wb.define_name("Limit", None, "=3").unwrap();
            let r = officina_grid::Rect { sheet: 0, r0: 0, c0: 0, r1: 1, c1: 0 };
            let e = d.wb.cond_formula("A1>Limit", 0, (0, 0)).unwrap();
            let cf = officina_grid::condfmt::CondFormat { sheet: 0, ranges: vec![r], rules: vec![officina_grid::condfmt::Rule { kind: officina_grid::condfmt::RuleKind::Expression(e), dxf: Default::default(), stop: false }] };
            let f1 = Some(d.wb.validation_formula("Limit", 0, (0, 0)).unwrap());
            let v = officina_grid::validation::Validation::new(0, vec![r], officina_grid::validation::Allow::Whole, officina_grid::condfmt::CmpOp::LessOrEqual, f1, None);
            let ops = vec![officina_grid::ops::GridOp::cond_formats(&d.wb, &[cf]), officina_grid::ops::GridOp::validations(&d.wb, &[v])];
            d.run("Set up", ops);
        }
        let i = crate::data::name_rows(&s.doc.borrow().wb).iter().position(|r| r.name == "Limit").unwrap();
        s.cmds.lock().unwrap().push(Cmd::Names(NamesCmd::Rename(i)));
        s.take_cmds();
        s.name_text.set(TextEdit::new("Cap"));
        s.cmds.lock().unwrap().push(Cmd::Tab(crate::tabs::TabCmd::NameDone));
        s.take_cmds();
        let d = s.doc.borrow();
        let officina_grid::condfmt::RuleKind::Expression(e) = &d.wb.cond_formats()[0].rules[0].kind else { panic!() };
        assert_eq!(d.wb.cond_formula_text(e, (0, 0)), "A1>Cap");
        let f1 = d.wb.validations()[0].f1.clone().unwrap();
        assert_eq!(officina_grid::formula::to_a1(&f1, 0, 0, &|id| d.wb.sheet_name(id)), "=Cap");
    }
}
