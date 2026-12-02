//! The workbook: sheets of column-chunked cells, the string pool, formula groups and the
//! dependency index.

use crate::addr::{CellAddr, Rect, MAX_COLS, MAX_ROWS};
use crate::column::{Cell, Column, Sizes};
use crate::deps::{dependencies, DepIndex, Footprint, GroupId, RowSet};
use crate::eval::funcs::{self, text_key};
use crate::eval::parse_number;
use crate::fast::Fast;
use crate::formula::{self, Expr, Func, ParseError, TableArea, TableRef};
use crate::names::{valid_name, NameDef, Names};
use crate::numfmt::Formatted;
use crate::strings::StringPool;
use crate::style::{Style, StyleId, StyleRuns, StyleTable};
use crate::value::{ErrorKind, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

/// The most sheets in a workbook.
pub const MAX_SHEETS: usize = 4096;
/// The longest sheet name, in bytes.
pub const MAX_SHEET_NAME: usize = 255;

#[derive(Debug)]
pub struct Sheet {
    pub(crate) identity: u128,
    pub protection: Option<crate::protection::SheetProtection>,
    pub name: String,
    pub(crate) cols: Vec<Column>,
    pub row_sizes: Sizes,
    pub col_sizes: Sizes,
    /// Per column: formula groups by first row.
    pub(crate) fidx: Vec<BTreeMap<u32, GroupId>>,
    /// One past the last row ever written (an upper bound; never shrinks).
    pub(crate) rows_used: u32,
    /// Per column: its cells' styles.
    pub styles: Vec<StyleRuns>,
    /// Hidden rows, as sorted, disjoint ranges (a filter's and by hand).
    pub hidden: Vec<(u32, u32)>,
    /// Union of the tables’ last applied row masks, rebuilt when tables change.
    pub(crate) table_hidden: Vec<(u32, u32)>,
    /// The auto-filter, if the sheet has one.
    pub filter: Option<crate::filter::AutoFilter>,
    /// The colour of its tab, 0xRRGGBB.
    pub tab_color: Option<u32>,
    /// The colour gridlines draw in (0xRRGGBB); `None` is automatic. A
    /// view setting, as gridlines are.
    pub grid_color: Option<u32>,
    /// The sheet is hidden: no tab shows it. At least one sheet always shows
    /// ([`crate::ops::GridOp::HideSheet`] refuses to hide the last).
    pub sheet_hidden: bool,
    /// Merged areas ([`crate::merges`]): disjoint, sorted by top row then left column.
    pub(crate) merges: Vec<Rect>,
    /// Cell comments ([`crate::comments`]).
    pub(crate) comments: crate::comments::Comments,
    /// Cell hyperlinks ([`crate::links`]).
    pub(crate) links: crate::links::Links,
    /// Rows and columns frozen at the top and left (0, 0: none), kept in view
    /// while the rest scrolls.
    pub freeze: (u32, u32),
    /// The first frozen row and column, when panes were frozen with the
    /// view scrolled ((0, 0) otherwise): rows `freeze_from.0..freeze.0`
    /// are kept in view, and those above are out of reach until unfrozen.
    /// A part is 0 when nothing is frozen on that axis.
    pub freeze_from: (u32, u32),
    /// The width each hidden column (width 0) had, for showing it again as
    /// it was: (column, px), sorted. Files keep it with the column.
    pub hidden_widths: Vec<(u32, f64)>,
    /// The view's zoom in percent ([`ZOOM_MIN`]..=[`ZOOM_MAX`], 100 as
    /// made). A view setting kept with the sheet, as Excel keeps it; not
    /// an undo step.
    pub zoom: u16,
    /// Whether the view draws gridlines and the row and column headings
    /// (both true as made). View settings kept with the sheet, as Excel
    /// keeps them; not undo steps.
    pub show_grid: bool,
    pub show_headings: bool,
    /// Whether zero values show (Excel's "Show a zero in cells that have
    /// zero value"); a view setting, as gridlines are.
    pub show_zeros: bool,
    pub(crate) outlines: [crate::outline::Outline; 2],
    pub(crate) axis_ids: [crate::axis_ids::AxisIds; 2],
    pub(crate) scenarios: Vec<crate::scenario::Scenario>,
    pub(crate) sparklines: Vec<crate::sparkline::Sparkline>,
    /// The Watch Window's cells on this sheet, in the order added.
    pub(crate) watches: Vec<(u32, u32)>,
    /// Allow Edit Ranges: areas that can change while the sheet is protected.
    pub(crate) edit_ranges: Vec<crate::sheetareas::EditRange>,
    /// Areas where Error Checking ignores some rules.
    pub(crate) ignored: Vec<crate::sheetareas::Ignored>,
}

pub(crate) fn new_sheet_identity() -> u128 {
    crate::axis_ids::Run::inserted(1).origin
}

impl Sheet {
    fn new(name: &str, identity: u128) -> Self {
        Sheet { identity, protection: None, name: name.to_string(), cols: Vec::new(), row_sizes: Sizes::new(20.0), col_sizes: Sizes::new(64.0), fidx: Vec::new(), rows_used: 0, styles: Vec::new(), hidden: Vec::new(), table_hidden: Vec::new(), filter: None, tab_color: None, grid_color: None, sheet_hidden: false, merges: Vec::new(), comments: Default::default(), links: Default::default(), freeze: (0, 0), freeze_from: (0, 0), hidden_widths: Vec::new(), zoom: 100, show_grid: true, show_headings: true, show_zeros: true, outlines: Default::default(), axis_ids: Default::default(), scenarios: Vec::new(), sparklines: Vec::new(), watches: Vec::new(), edit_ranges: Vec::new(), ignored: Vec::new() }
    }
    /// Allow Edit Ranges on this sheet.
    pub fn edit_ranges(&self) -> &[crate::sheetareas::EditRange] {
        &self.edit_ranges
    }
    /// The areas where Error Checking ignores some rules.
    pub fn ignored_errors(&self) -> &[crate::sheetareas::Ignored] {
        &self.ignored
    }
    /// The Watch Window's cells on this sheet, in the order added.
    pub fn watches(&self) -> &[(u32, u32)] {
        &self.watches
    }
    /// The sheet's sparklines.
    pub fn sparklines(&self) -> &[crate::sparkline::Sparkline] {
        &self.sparklines
    }
    /// The sparkline drawn in (`row`, `col`).
    pub fn sparkline_at(&self, row: u32, col: u32) -> Option<&crate::sparkline::Sparkline> {
        self.sparklines.iter().find(|s| (s.row, s.col) == (row, col))
    }
    /// The sheet's What-If scenarios, in the order they were added.
    pub fn scenarios(&self) -> &[crate::scenario::Scenario] {
        &self.scenarios
    }
    pub fn outline(&self, axis: crate::shift::Axis) -> &crate::outline::Outline {
        &self.outlines[axis.index()]
    }

    pub fn view_col_sizes(&self) -> Sizes {
        use crate::shift::Axis;
        let hiding = self.outline(Axis::Cols);
        let widths = self.col_sizes.overrides().iter().copied().filter(|(c, _)| !hiding.hides(*c));
        let zeroes = hiding.hidden().iter().flat_map(|&(start, end)| (start..=end).map(|c| (c, 0.0)));
        Sizes::from_overrides(self.col_sizes.default, widths.chain(zeroes).collect())
    }
    pub fn column(&self, c: u32) -> Option<&Column> {
        self.cols.get(c as usize)
    }
    /// The style id of a cell.
    pub fn style_id(&self, r: u32, c: u32) -> StyleId {
        self.styles.get(c as usize).map_or(0, |s| s.get(r))
    }
}

/// A formula filled down one column: one AST for rows `r0..=r1`.
#[derive(Debug, Clone)]
pub struct Group {
    pub sheet: u16,
    pub col: u32,
    pub r0: u32,
    pub r1: u32,
    pub expr: Arc<Expr>,
    pub volatile: bool,
    /// Reads cells its formula doesn't name (INDIRECT, OFFSET): volatile, and
    /// evaluated after the other dirty groups it can't be downstream of.
    pub dynamic: bool,
    /// Precedents whose values must be calculated before this group.
    pub fps: Vec<Footprint>,
    pub(crate) fast: Option<Arc<Fast>>,
    pub(crate) dep_ids: Vec<u32>,
}

/// What a user typed into a cell, for undo and for the native format.
#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    Empty,
    Value(Value),
    /// Formula text in A1 form for its cell, with the `=`.
    Formula(String),
}

impl Input {
    /// What typing `s` into a cell means: `=...` is a formula, else a number, TRUE or
    /// FALSE, an error value, or text (empty: nothing).
    pub fn typed(s: &str) -> Input {
        if s.starts_with('=') && s.len() > 1 {
            return Input::Formula(s.to_string());
        }
        if s.is_empty() {
            Input::Empty
        } else if let Some(x) = parse_number(s) {
            Input::Value(Value::Num(x))
        } else if s.eq_ignore_ascii_case("TRUE") {
            Input::Value(Value::Bool(true))
        } else if s.eq_ignore_ascii_case("FALSE") {
            Input::Value(Value::Bool(false))
        } else if let Some(e) = ErrorKind::from_text(s) {
            Input::Value(Value::Err(e))
        } else {
            Input::Value(Value::str(s))
        }
    }
}

/// Exact-match index of one column range, for MATCH / VLOOKUP / XLOOKUP.
#[derive(Debug, Default)]
pub struct LookupIndex {
    map: HashMap<Key, u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Num(u64),
    Text(String),
    Bool(bool),
}

fn key(v: &Value) -> Option<Key> {
    match v {
        Value::Num(x) => Some(Key::Num(if *x == 0.0 { 0 } else { x.to_bits() })),
        Value::Str(s) => Some(Key::Text(text_key(s))),
        Value::Bool(b) => Some(Key::Bool(*b)),
        _ => None,
    }
}

impl LookupIndex {
    pub fn get(&self, v: &Value) -> Option<u32> {
        self.map.get(&key(v)?).copied()
    }
}

type LookupKey = (u16, u32, u32, u32);

/// Iterative calculation (Excel's File ▸ Options ▸ Formulas): cells on a
/// circular reference are calculated over and over, up to `count` times or
/// until no number changes by more than `change`, instead of being
/// `#CIRC!`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Iteration {
    pub count: u32,
    pub change: f64,
}

impl Iteration {
    /// The most times Excel iterates.
    pub const MAX_COUNT: u32 = 32_767;
    /// Excel's defaults: 100 times, 0.001.
    pub const DEFAULT: Iteration = Iteration { count: 100, change: 0.001 };

    /// Whether the settings are ones a file may hold: 1 to 32,767 times,
    /// a finite change of 0 or more.
    pub fn valid(&self) -> bool {
        (1..=Self::MAX_COUNT).contains(&self.count) && self.change.is_finite() && self.change >= 0.0
    }
}

pub struct Workbook {
    pub(crate) date_system: crate::eval::dates::DateSystem,
    pub(crate) iteration: Option<Iteration>,
    /// Manual calculation: edits don't recalculate the cells that read them
    /// until Calculate Now (or a switch back to automatic).
    pub(crate) manual: bool,
    /// Protect Workbook: the structure locked, with any foreign verifier.
    pub(crate) structure: Option<crate::protection::SheetProtection>,
    /// Allow Edit Ranges unlocked by their password for this session: their
    /// verifiers. Never saved, as in Excel (until the workbook closes).
    pub(crate) unlocked_ranges: Vec<String>,
    pub(crate) props: crate::docprops::DocProps,
    /// Custom Views ([`crate::views`]).
    pub(crate) views: Vec<crate::views::CustomView>,
    /// Theme, custom table styles, shapes and cameras ([`crate::look`]).
    pub(crate) look: crate::look::Look,
    pub(crate) sheets: Vec<Sheet>,
    pub(crate) tracked_cells: Option<crate::tracking::TrackedCells>,
    pub strings: StringPool,
    pub styles: StyleTable,
    /// Defined names; change them with [`Workbook::define_name`] so formulas re-bind.
    pub(crate) names: Names,
    /// Structured tables; change them with [`Workbook::add_table`] so formulas re-bind.
    pub(crate) tables: Vec<crate::tables::Table>,
    pub(crate) pictures: Vec<crate::charts::Picture>,
    pub(crate) diagrams: Vec<crate::diagram::EmbeddedDiagram>,
    pub(crate) charts: Vec<crate::charts::Chart>,
    /// The file's macros, kept inert ([`crate::macros`]).
    pub(crate) macros: Option<crate::macros::Macros>,
    pub(crate) groups: Vec<Option<Group>>,
    free_groups: Vec<GroupId>,
    pub(crate) deps: DepIndex,
    /// Value writes since the last recalculation.
    pub(crate) changed: Vec<Rect>,
    /// Groups (and their rows) to evaluate at the next recalculation.
    pub(crate) pending: HashMap<GroupId, RowSet>,
    pub(crate) volatile: HashSet<GroupId>,
    subtotals: HashSet<GroupId>,
    formula_text_readers: HashSet<GroupId>,
    lookup: Mutex<HashMap<LookupKey, (u64, Arc<LookupIndex>)>>,
    /// Dynamic arrays spilled, by anchor ([`crate::spill`]).
    pub(crate) spills: HashMap<CellAddr, crate::spill::Spill>,
    /// Anchors whose spill is blocked, with the area they want.
    pub(crate) blocked: HashMap<CellAddr, Rect>,
    /// Areas a file says spills hold, adopted by the next recalculation.
    pub(crate) claims: HashMap<CellAddr, Rect>,
    /// Arrays the running recalculation produced, to spill between rounds.
    pub(crate) spill_out: Mutex<Vec<(CellAddr, Option<Arc<crate::eval::Array>>)>>,
    /// Conditional formats, in priority order ([`crate::condfmt`]).
    pub(crate) cond_formats: Vec<crate::condfmt::CondFormat>,
    /// Data validation rules ([`crate::validation`]).
    pub(crate) validations: Vec<crate::validation::Validation>,
    pub(crate) pivots: Vec<crate::pivot::Pivot>,
    pub(crate) pivot_shapes: Vec<crate::pivot::Shape>,
    pub(crate) cond_stats: crate::condfmt::StatCache,
    /// Recalculations run (conditional formats' statistics are per recalculation).
    pub(crate) recalcs: u64,
    /// Threads recalculation may use.
    pub threads: usize,
}

impl Default for Workbook {
    fn default() -> Self {
        Self::new()
    }
}

impl Workbook {
    pub fn new() -> Self {
        Self::with_date_system(crate::eval::dates::DateSystem::default())
    }

    /// Constructs an empty workbook with the epoch its numeric dates use.
    pub fn with_date_system(date_system: crate::eval::dates::DateSystem) -> Self {
        Workbook {
            date_system,
            iteration: None,
            manual: false,
            structure: None,
            unlocked_ranges: Vec::new(),
            props: Default::default(),
            views: Vec::new(),
            look: Default::default(),
            sheets: Vec::new(),
            tracked_cells: None,
            strings: StringPool::new(),
            styles: StyleTable::new(),
            names: Names::default(),
            tables: Vec::new(),
            charts: Vec::new(),
            pictures: Vec::new(),
            diagrams: Vec::new(),
            macros: None,
            groups: Vec::new(),
            free_groups: Vec::new(),
            deps: DepIndex::default(),
            changed: Vec::new(),
            pending: HashMap::new(),
            volatile: HashSet::new(),
            subtotals: HashSet::new(),
            formula_text_readers: HashSet::new(),
            lookup: Mutex::new(HashMap::new()),
            spills: HashMap::new(),
            blocked: HashMap::new(),
            claims: HashMap::new(),
            spill_out: Mutex::new(Vec::new()),
            cond_formats: Vec::new(),
            validations: Vec::new(),
            pivots: Vec::new(),
            pivot_shapes: Vec::new(),
            cond_stats: Default::default(),
            recalcs: 0,
            threads: std::thread::available_parallelism().map_or(1, |n| n.get()),
        }
    }

    // ---------- memory ----------

    /// About how many bytes the workbook's cells hold: values, text, styles,
    /// sizes, and every formula cell's result whether computed yet or not (so a
    /// formula filled down two billion rows counts before recalculation makes
    /// its results). An estimate to hold a budget against, not an allocator's
    /// count; it walks chunks, not cells (about a millisecond at 100 M cells).
    pub fn memory_bytes(&self) -> u64 {
        let mut n = self.tracked_cells.as_ref().map_or(0, |set| set.memory_bytes());
        for sh in &self.sheets {
            n += 256;
            for c in &sh.cols {
                n += c.bytes() as u64;
            }
            for r in &sh.styles {
                n += 24 + r.bytes();
            }
            for f in &sh.fidx {
                n += 24 + f.len() as u64 * 48;
            }
            n += (sh.row_sizes.overrides().len() + sh.col_sizes.overrides().len()) as u64 * 24;
            n += sh.axis_ids.iter().map(|ids| ids.bytes()).sum::<u64>();
            for outline in &sh.outlines {
                n += std::mem::size_of_val(outline.groups()) as u64 + std::mem::size_of_val(outline.hidden()) as u64;
            }
            n += (sh.hidden.len() + sh.table_hidden.len()) as u64 * 8;
            n += sh.merges.len() as u64 * 20;
            n += sh.comments.values().map(crate::comments::Comment::estimated_bytes).sum::<u64>();
            n += sh.links.values().map(|k| 48 + k.target.len() as u64).sum::<u64>();
        }
        n += self.strings.bytes();
        n += self.pictures.iter().map(|p| (p.bytes.len() + p.link.as_ref().map_or(0, |link| link.len())) as u64).sum::<u64>();
        n += self.diagrams.iter().map(|d| (d.data.bytes().len() + d.alt.as_ref().map_or(0, |alt| alt.len())) as u64).sum::<u64>();
        for (_, g) in self.groups() {
            n += 256 + (g.r1 - g.r0) as u64 * 8;
        }
        n
    }

    // ---------- sheets ----------

    pub fn add_sheet(&mut self, name: &str) -> Result<u16, &'static str> {
        self.add_identified_sheet(name, new_sheet_identity())
    }

    pub(crate) fn add_identified_sheet(&mut self, name: &str, identity: u128) -> Result<u16, &'static str> {
        if identity != 0 && self.sheets.iter().any(|s| s.identity == identity) {
            return Err("duplicate worksheet identity");
        }
        if self.sheets.len() >= MAX_SHEETS {
            return Err("too many sheets");
        }
        self.sheet_name_ok(name, None)?;
        self.sheets.push(Sheet::new(name, identity));
        Ok((self.sheets.len() - 1) as u16)
    }
    /// Whether `name` can name a sheet (other than sheet `except`).
    pub fn sheet_name_ok(&self, name: &str, except: Option<u16>) -> Result<(), &'static str> {
        if name.is_empty() || name.len() > MAX_SHEET_NAME || name.contains(['[', ']', ':', '*', '?', '/', '\\']) {
            return Err("bad sheet name");
        }
        match self.sheet_id(name) {
            Some(s) if Some(s) != except => Err("a sheet with that name exists"),
            _ => Ok(()),
        }
    }

    /// Renames a sheet; the old name.
    pub fn rename_sheet(&mut self, s: u16, name: &str) -> Result<String, &'static str> {
        if s as usize >= self.sheets.len() {
            return Err("no such sheet");
        }
        self.sheet_name_ok(name, Some(s))?;
        // A rename can change displayed source on any sheet, even when every
        // value stays equal. Work scales with the groups that display formulas.
        for &id in &self.formula_text_readers {
            let group = self.groups[id as usize].as_ref().unwrap();
            self.pending.entry(id).or_default().add(group.r0, group.r1);
        }
        Ok(std::mem::replace(&mut self.sheets[s as usize].name, name.to_string()))
    }

    /// Takes away the last sheet if it holds nothing (no cells, formulas,
    /// styles, or anything placed on it) and isn't the only one; its name.
    pub fn drop_last_sheet(&mut self) -> Option<String> {
        let s = self.sheets.len().checked_sub(1).filter(|&s| s > 0)? as u16;
        let sh = &self.sheets[s as usize];
        let bare = sh.protection.is_none() && sh.cols.iter().all(|c| c.count() == 0) && sh.fidx.iter().all(|f| f.is_empty()) && sh.filter.is_none() && sh.tab_color.is_none() && !sh.sheet_hidden && sh.merges.is_empty() && sh.comments.is_empty() && sh.links.is_empty() && sh.outlines.iter().all(|axis| axis.groups().is_empty()) && sh.scenarios.is_empty() && sh.sparklines.is_empty() && sh.watches.is_empty() && sh.edit_ranges.is_empty() && sh.ignored.is_empty() && sh.freeze == (0, 0);
        let on_it = self.tables().iter().any(|t| t.rect.sheet == s) || self.charts().iter().any(|c| c.anchor.sheet == s) || self.pictures().iter().any(|p| p.anchor.sheet == s) || self.diagrams().iter().any(|d| d.anchor.sheet == s) || self.cond_formats().iter().any(|f| f.sheet == s) || self.validations.iter().any(|v| v.sheet == s) || self.pivots.iter().any(|p| p.dest.sheet == s || p.source.sheet == s || p.slicers.iter().any(|sl| sl.anchor.sheet == s));
        if !bare || on_it {
            return None;
        }
        let gone = |sheet: u16| sheet == s;
        self.spills.retain(|a, _| !gone(a.sheet));
        self.blocked.retain(|a, _| !gone(a.sheet));
        self.claims.retain(|a, _| !gone(a.sheet));
        self.changed.retain(|r| !gone(r.sheet));
        self.lookup.lock().unwrap().clear();
        self.sheets.pop().map(|sh| sh.name)
    }

    pub fn sheet_count(&self) -> usize {
        self.sheets.len()
    }
    pub fn sheet(&self, s: u16) -> &Sheet {
        &self.sheets[s as usize]
    }
    pub fn sheet_mut(&mut self, s: u16) -> &mut Sheet {
        &mut self.sheets[s as usize]
    }
    pub fn sheet_id(&self, name: &str) -> Option<u16> {
        self.sheets.iter().position(|s| s.name.eq_ignore_ascii_case(name)).map(|i| i as u16)
    }
    /// An outline has state that requires the native workbook format.
    pub fn has_outlines(&self) -> bool {
        self.sheets.iter().any(|sheet| sheet.outlines.iter().any(|axis| !axis.groups().is_empty()))
    }

    /// How many sheets are not hidden.
    pub fn shown_sheets(&self) -> usize {
        self.sheets.iter().filter(|s| !s.sheet_hidden).count()
    }

    pub fn sheet_name(&self, s: u16) -> String {
        self.sheets.get(s as usize).map_or_else(|| "#REF".into(), |s| s.name.clone())
    }

    // ---------- reading ----------

    #[inline]
    pub fn cell(&self, sheet: u16, row: u32, col: u32) -> Cell {
        match self.sheets.get(sheet as usize).and_then(|s| s.cols.get(col as usize)) {
            Some(c) => c.get(row),
            None => Cell::Empty,
        }
    }

    #[inline]
    pub fn cell_value(&self, c: Cell) -> Value {
        match c {
            Cell::Empty => Value::Empty,
            Cell::Num(x) => Value::Num(x),
            Cell::Str(id) => Value::Str(self.strings.get(id).clone()),
            Cell::Bool(b) => Value::Bool(b),
            Cell::Err(e) => Value::Err(e),
        }
    }

    pub fn value(&self, sheet: u16, row: u32, col: u32) -> Value {
        self.cell_value(self.cell(sheet, row, col))
    }

    pub fn get(&self, a: CellAddr) -> Value {
        self.value(a.sheet, a.row, a.col)
    }

    /// (rows, cols) that may hold anything.
    pub fn extent(&self, sheet: u16) -> (u32, u32) {
        match self.sheets.get(sheet as usize) {
            Some(s) => (s.rows_used, s.cols.len() as u32),
            None => (0, 0),
        }
    }

    /// Calls `f(row, col, value)` for each non-empty cell in `r`, column by column (fast:
    /// empty chunks are skipped unseen).
    pub fn each(&self, r: &Rect, f: &mut dyn FnMut(u32, u32, Value)) {
        let Some(s) = self.sheets.get(r.sheet as usize) else { return };
        let c1 = r.c1.min(s.cols.len().saturating_sub(1) as u32);
        if s.cols.is_empty() || r.c0 > c1 {
            return;
        }
        for c in r.c0..=c1 {
            s.cols[c as usize].each(r.r0, r.r1, &mut |row, cell| f(row, c, self.cell_value(cell)));
        }
    }

    /// As [`each`](Self::each) with stored cells, not values: no text is touched (the
    /// numeric aggregates' path).
    pub fn each_cell(&self, r: &Rect, f: &mut dyn FnMut(u32, u32, Cell)) {
        let Some(s) = self.sheets.get(r.sheet as usize) else { return };
        let c1 = r.c1.min(s.cols.len().saturating_sub(1) as u32);
        if s.cols.is_empty() || r.c0 > c1 {
            return;
        }
        for c in r.c0..=c1 {
            s.cols[c as usize].each(r.r0, r.r1, &mut |row, cell| f(row, c, cell));
        }
    }

    /// [`Column::each_num_run`] over a rectangle.
    pub fn each_num_run(&self, r: &Rect, nums: &mut dyn FnMut(&[f64]), other: &mut dyn FnMut(u32, u32, Cell)) {
        let Some(s) = self.sheets.get(r.sheet as usize) else { return };
        let c1 = r.c1.min(s.cols.len().saturating_sub(1) as u32);
        if s.cols.is_empty() || r.c0 > c1 {
            return;
        }
        for c in r.c0..=c1 {
            s.cols[c as usize].each_num_run(r.r0, r.r1, nums, &mut |row, cell| other(row, c, cell));
        }
    }

    /// As [`each`](Self::each) but in reading order (row by row), for functions where order
    /// matters (CONCAT, TEXTJOIN).
    pub fn each_rowmajor(&self, r: &Rect, f: &mut dyn FnMut(u32, u32, Value)) {
        if r.c0 == r.c1 {
            return self.each(r, f);
        }
        let mut cells = Vec::new();
        self.each(r, &mut |row, col, v| cells.push((row, col, v)));
        cells.sort_by_key(|&(row, col, _)| (row, col));
        for (row, col, v) in cells {
            f(row, col, v);
        }
    }

    // ---------- writing values ----------

    pub(crate) fn col_mut(&mut self, sheet: u16, col: u32) -> &mut Column {
        let s = &mut self.sheets[sheet as usize];
        if col as usize >= s.cols.len() {
            s.cols.resize_with(col as usize + 1, Column::default);
            s.fidx.resize_with(col as usize + 1, BTreeMap::new);
        }
        &mut s.cols[col as usize]
    }

    /// Stores a value without touching formulas or dependencies (results, loading).
    pub(crate) fn store(&mut self, sheet: u16, row: u32, col: u32, v: &Value) {
        let c = match v {
            Value::Empty => Cell::Empty,
            Value::Num(x) => Cell::Num(*x),
            Value::Str(s) => Cell::Str(self.strings.intern_arc(s)),
            Value::Bool(b) => Cell::Bool(*b),
            Value::Err(e) => Cell::Err(*e),
        };
        self.store_cell(sheet, row, col, c);
    }

    pub(crate) fn store_cell(&mut self, sheet: u16, row: u32, col: u32, c: Cell) {
        if !c.is_empty() {
            let s = &mut self.sheets[sheet as usize];
            s.rows_used = s.rows_used.max(row + 1);
        }
        self.col_mut(sheet, col).set(row, c);
    }

    /// Sets a cell to a value, replacing any formula there.
    pub fn set_value(&mut self, a: CellAddr, v: Value) {
        assert!(a.row < MAX_ROWS && a.col < MAX_COLS);
        self.clear_formula(a.sheet, a.row, a.col);
        self.store(a.sheet, a.row, a.col, &v);
        self.changed.push(Rect::cell(a));
    }

    /// Writes a column of numbers starting at `row` (bulk load; replaces formulas there).
    pub fn set_numbers(&mut self, sheet: u16, col: u32, row: u32, vals: &[f64]) {
        if vals.is_empty() {
            return;
        }
        let r1 = row + vals.len() as u32 - 1;
        self.clear_formulas_in(sheet, col, row, r1);
        {
            let s = &mut self.sheets[sheet as usize];
            s.rows_used = s.rows_used.max(r1 + 1);
        }
        let c = self.col_mut(sheet, col);
        for (i, x) in vals.iter().enumerate() {
            c.set(row + i as u32, Cell::Num(*x));
        }
        self.changed.push(Rect { sheet, r0: row, r1, c0: col, c1: col });
    }

    /// Sets a cell from what a user typed: `=...` is a formula, else a number, TRUE or
    /// FALSE, an error value, or text.
    pub fn set_input(&mut self, a: CellAddr, s: &str) -> Result<(), ParseError> {
        match Input::typed(s) {
            Input::Formula(f) => self.set_formula(a, &f),
            i => self.set(a, &i),
        }
    }

    pub fn set(&mut self, a: CellAddr, input: &Input) -> Result<(), ParseError> {
        match input {
            Input::Empty => {
                self.set_value(a, Value::Empty);
                Ok(())
            }
            Input::Value(v) => {
                self.set_value(a, v.clone());
                Ok(())
            }
            Input::Formula(f) => self.set_formula(a, f),
        }
    }

    /// What the cell holds as input (its formula, else its value).
    pub fn input(&self, a: CellAddr) -> Input {
        if let Some(f) = self.formula_text(a) {
            return Input::Formula(f);
        }
        match self.get(a) {
            Value::Empty => Input::Empty,
            v => Input::Value(v),
        }
    }

    // ---------- formulas ----------

    pub fn group(&self, g: GroupId) -> &Group {
        self.groups[g as usize].as_ref().unwrap()
    }

    pub fn groups(&self) -> impl Iterator<Item = (GroupId, &Group)> {
        self.groups.iter().enumerate().filter_map(|(i, g)| g.as_ref().map(|g| (i as GroupId, g)))
    }

    pub fn group_at(&self, sheet: u16, row: u32, col: u32) -> Option<GroupId> {
        let f = self.sheets.get(sheet as usize)?.fidx.get(col as usize)?;
        let (_, &g) = f.range(..=row).next_back()?;
        (self.group(g).r1 >= row).then_some(g)
    }

    pub fn formula_text(&self, a: CellAddr) -> Option<String> {
        let g = self.group_at(a.sheet, a.row, a.col)?;
        Some(formula::to_a1(&self.group(g).expr, a.row, a.col, &|s| self.sheet_name(s)))
    }

    pub fn parse(&self, src: &str, sheet: u16, row: u32, col: u32) -> Result<Expr, ParseError> {
        let _ = sheet;
        let e = formula::parse(src, row, col, &|n: &str| self.sheet_id(n))?;
        check_depth(&e)?;
        Ok(e)
    }

    /// The defined names.
    pub fn names(&self) -> &Names {
        &self.names
    }

    /// Defines (or redefines) `name` as `src` (a formula, written as if in cell A1 of
    /// the scope's sheet, or the first sheet), for the workbook or one sheet. Formulas
    /// using names are re-bound and recalculate.
    pub fn define_name(&mut self, name: &str, scope: Option<u16>, src: &str) -> Result<(), ParseError> {
        self.define_name_at(name, scope, src, 0, 0)
    }

    /// [`Workbook::define_name`] with `src` written as if in cell (`row`, `col`): its
    /// relative parts are offsets from there (ODF's base cell).
    pub fn define_name_at(&mut self, name: &str, scope: Option<u16>, src: &str, row: u32, col: u32) -> Result<(), ParseError> {
        if !valid_name(name) {
            return Err(ParseError { at: 0, msg: format!("not a name: {name}") });
        }
        if scope.is_some_and(|s| s as usize >= self.sheets.len()) {
            return Err(ParseError { at: 0, msg: "no such sheet".into() });
        }
        let src = if src.starts_with('=') { src.to_string() } else { format!("={src}") };
        let e = self.parse(&src, scope.unwrap_or(0), row.min(MAX_ROWS - 1), col.min(MAX_COLS - 1))?;
        if !self.names.set(NameDef { name: Arc::from(name), scope, expr: Arc::new(e) }) {
            return Err(ParseError { at: 0, msg: "too many names".into() });
        }
        self.rebind_names();
        Ok(())
    }

    /// Defines a name from formula text read back from a file.
    pub fn define_name_stored(&mut self, name: &str, scope: Option<u16>, src: &str) -> Result<(), ParseError> {
        if !valid_name(name) {
            return Err(ParseError { at: 0, msg: format!("not a name: {name}") });
        }
        if scope.is_some_and(|s| s as usize >= self.sheets.len()) {
            return Err(ParseError { at: 0, msg: "no such sheet".into() });
        }
        let src = if src.starts_with('=') { src.to_string() } else { format!("={src}") };
        let e = self.parse_stored(&src, 0, 0)?;
        if !self.names.set(NameDef { name: Arc::from(name), scope, expr: Arc::new(e) }) {
            return Err(ParseError { at: 0, msg: "too many names".into() });
        }
        self.rebind_names();
        Ok(())
    }

    pub fn remove_name(&mut self, name: &str, scope: Option<u16>) -> Option<NameDef> {
        let d = self.names.remove(scope, name)?;
        self.rebind_names();
        Some(d)
    }

    /// A name's formula as text (`=Sheet1!$A$1:$A$10`).
    pub fn name_text(&self, d: &NameDef) -> String {
        formula::to_a1(&d.expr, 0, 0, &|s| self.sheet_name(s))
    }

    /// What a name or structured reference in cell (`sheet`, `row`, `col`) stands for: a
    /// defined name's formula, else a table's data rows; `None` for anything else.
    pub(crate) fn bound(&self, sheet: u16, row: u32, col: u32, n: &Expr) -> Option<Expr> {
        match n {
            Expr::Name(x) if !x.is_empty() => match self.names.get(sheet, x) {
                Some(d) => Some((*d.expr).clone()),
                None => self.table(x)?.resolve(&TableRef { table: x.clone(), area: TableArea::Data, cols: None }),
            },
            Expr::Table(t) => self.resolve_table(sheet, row, col, t),
            _ => None,
        }
    }

    /// Re-adds every group that uses a name (its footprints follow the names) and
    /// marks it for recalculation.
    pub(crate) fn rebind_names(&mut self) {
        let using: Vec<GroupId> = self
            .groups
            .iter()
            .enumerate()
            .filter_map(|(i, g)| {
                let g = g.as_ref()?;
                let mut named = false;
                g.expr.walk(&mut |n| named |= matches!(n, Expr::Table(_)) || matches!(n, Expr::Name(x) if !x.is_empty()));
                named.then_some(i as GroupId)
            })
            .collect();
        for g in using {
            let (sheet, col, r0, r1, expr) = {
                let grp = self.group(g);
                (grp.sheet, grp.col, grp.r0, grp.r1, grp.expr.clone())
            };
            self.remove_group(g, false);
            self.add_group(sheet, col, r0, r1, expr, Some((r0, r1)));
        }
    }

    /// Parses formula text read back from a file.
    pub(crate) fn parse_stored(&self, src: &str, row: u32, col: u32) -> Result<Expr, ParseError> {
        let e = formula::parse_stored(src, row, col, &|n: &str| self.sheet_id(n))?;
        check_depth(&e)?;
        Ok(e)
    }

    /// Puts a formula in one cell. Joins the group above (or below) when the formula is
    /// the same fill, so typing down a column keeps one group.
    pub fn set_formula(&mut self, a: CellAddr, src: &str) -> Result<(), ParseError> {
        self.fill_formula(a.sheet, a.col, a.row, a.row, src).map(|_| ())
    }

    /// Fills `src` (as written for row `r0`) down `r0..=r1` of a column as one group,
    /// joined with the group just above or below when that is the same fill.
    pub fn fill_formula(&mut self, sheet: u16, col: u32, r0: u32, r1: u32, src: &str) -> Result<GroupId, ParseError> {
        assert!(r0 <= r1 && r1 < MAX_ROWS && col < MAX_COLS);
        let e = self.parse(src, sheet, r0, col)?;
        // `Sales[@Qty]` inside Sales reads as Excel shows it, `[@Qty]`.
        let e = Arc::new(match self.table_at(sheet, r0, col) {
            Some(t) if self.table_at(sheet, r1, col).is_some_and(|u| u.name == t.name) => crate::tables::unqualify(&e, &t.name),
            _ => e,
        });
        self.clear_formulas_in(sheet, col, r0, r1);
        self.changed.push(Rect { sheet, r0, r1, c0: col, c1: col });
        let above = if r0 > 0 { self.group_at(sheet, r0 - 1, col) } else { None };
        let below = if r1 + 1 < MAX_ROWS { self.group_at(sheet, r1 + 1, col) } else { None };
        let (mut a, mut b, mut expr) = (r0, r1, e.clone());
        let mut carried = Vec::new();
        if let Some(g) = above {
            if *self.group(g).expr == *e {
                expr = self.group(g).expr.clone();
                a = self.group(g).r0;
                carried.extend(self.remove_group(g, true));
            }
        }
        if let Some(g) = below {
            if *self.group(g).expr == *e {
                b = self.group(g).r1;
                carried.extend(self.remove_group(g, true));
            }
        }
        let id = self.add_group(sheet, col, a, b, expr, Some((r0, r1)));
        for p in carried {
            for (x, y) in p.0 {
                self.pending.entry(id).or_default().add(x, y);
            }
        }
        Ok(id)
    }

    pub(crate) fn add_group(&mut self, sheet: u16, col: u32, r0: u32, r1: u32, expr: Arc<Expr>, dirty: Option<(u32, u32)>) -> GroupId {
        let mut volatile = false;
        let mut dynamic = false;
        let mut subtotal = false;
        expr.walk(&mut |n| {
            if let Expr::Call(Func::Known(id), _) = n {
                let spec = &funcs::FUNCS[*id as usize];
                volatile |= spec.volatile;
                dynamic |= matches!(spec.name, "INDIRECT" | "OFFSET");
                subtotal |= matches!(spec.name, "SUBTOTAL" | "AGGREGATE");
            }
        });
        let (fps, reads_formula_text) = dependencies(&expr, sheet, col, r0, r1, &|s, row, c, n| self.bound(s, row, c, n).map(Arc::new));
        let fast = Fast::compile(&expr, sheet, col).map(Arc::new);
        let values = fps.iter().copied().filter(|fp| !fp.source_only).collect();
        let g = Group { sheet, col, r0, r1, expr, volatile, dynamic, fps: values, fast, dep_ids: Vec::new() };
        let id = match self.free_groups.pop() {
            Some(id) => {
                self.groups[id as usize] = Some(g);
                id
            }
            None => {
                self.groups.push(Some(g));
                (self.groups.len() - 1) as GroupId
            }
        };
        let mut ids = Vec::with_capacity(fps.len());
        for fp in fps {
            if let Some(rect) = fp.rect(r0, r1) {
                ids.push(self.deps.add(id, fp, rect));
            }
        }
        self.groups[id as usize].as_mut().unwrap().dep_ids = ids;
        self.col_mut(sheet, col);
        self.sheets[sheet as usize].fidx[col as usize].insert(r0, id);
        {
            let s = &mut self.sheets[sheet as usize];
            s.rows_used = s.rows_used.max(r1 + 1);
        }
        if volatile {
            self.volatile.insert(id);
        }
        if reads_formula_text {
            self.formula_text_readers.insert(id);
        }
        if subtotal {
            self.subtotals.insert(id);
        }
        if let Some((a, b)) = dirty {
            self.pending.entry(id).or_default().add(a, b);
        }
        id
    }

    pub(crate) fn invalidate_subtotals(&mut self) {
        for &id in &self.subtotals {
            let group = self.groups[id as usize].as_ref().unwrap();
            self.pending.entry(id).or_default().add(group.r0, group.r1);
        }
    }

    pub(crate) fn is_subtotal(&self, sheet: u16, row: u32, col: u32) -> bool {
        !self.subtotals.is_empty()
            && self.group_at(sheet, row, col).is_some_and(|id| self.subtotals.contains(&id))
    }

    /// Takes a group out. With `keep_pending` its pending rows move to whatever replaces
    /// it (the caller re-adds groups covering them).
    fn remove_group(&mut self, g: GroupId, keep_pending: bool) -> Option<RowSet> {
        let grp = self.groups[g as usize].take().unwrap();
        for id in &grp.dep_ids {
            self.deps.remove(*id);
        }
        self.sheets[grp.sheet as usize].fidx[grp.col as usize].remove(&grp.r0);
        self.volatile.remove(&g);
        self.subtotals.remove(&g);
        self.formula_text_readers.remove(&g);
        self.free_groups.push(g);
        let p = self.pending.remove(&g);
        if keep_pending {
            p
        } else {
            None
        }
    }

    /// Removes the formula at one cell (splitting its group), leaving the stored value.
    fn clear_formula(&mut self, sheet: u16, row: u32, col: u32) {
        self.clear_formulas_in(sheet, col, row, row);
    }

    /// Removes formulas from rows `a..=b` of a column, splitting groups that cross the
    /// edges. Pending rows of the remaining parts stay pending.
    pub(crate) fn clear_formulas_in(&mut self, sheet: u16, col: u32, a: u32, b: u32) {
        let Some(f) = self.sheets.get(sheet as usize).and_then(|s| s.fidx.get(col as usize)) else { return };
        let mut hit: Vec<GroupId> = f.range(..=b).rev().take_while(|(_, &g)| self.group(g).r1 >= a).map(|(_, &g)| g).collect();
        // `take_while` above stops at the first group ending before `a`; groups are
        // disjoint and sorted, so that is all of them.
        hit.reverse();
        for g in hit {
            let grp = self.group(g).clone();
            let pend = self.remove_group(g, true);
            let re = |wb: &mut Workbook, lo: u32, hi: u32| {
                let id = wb.add_group(sheet, col, lo, hi, grp.expr.clone(), None);
                if let Some(p) = &pend {
                    for (x, y) in p.within(lo, hi) {
                        wb.pending.entry(id).or_default().add(x, y);
                    }
                }
            };
            if grp.r0 < a {
                re(self, grp.r0, a - 1);
            }
            if grp.r1 > b {
                re(self, b + 1, grp.r1);
            }
        }
    }

    // ---------- lookups ----------

    /// The exact-match index of rows `r0..r0+len` of a column, built once per version of
    /// the column.
    pub fn lookup_index(&self, sheet: u16, col: u32, r0: u32, len: u32) -> Arc<LookupIndex> {
        let gen = self.sheets[sheet as usize].cols.get(col as usize).map_or(0, |c| c.generation);
        let k = (sheet, col, r0, len);
        if let Some((g, idx)) = self.lookup.lock().unwrap().get(&k) {
            if *g == gen {
                return idx.clone();
            }
        }
        let mut map = HashMap::new();
        if len > 0 {
            let r = Rect { sheet, r0, r1: r0 + len - 1, c0: col, c1: col };
            self.each(&r, &mut |row, _, v| {
                if let Some(kk) = key(&v) {
                    map.entry(kk).or_insert(row - r0);
                }
            });
        }
        let idx = Arc::new(LookupIndex { map });
        let mut l = self.lookup.lock().unwrap();
        if l.len() > 256 {
            l.clear();
        }
        l.insert(k, (gen, idx.clone()));
        idx
    }

    /// Bytes held by cell storage (not counting strings and formulas).
    pub fn storage_bytes(&self) -> usize {
        self.sheets.iter().flat_map(|s| s.cols.iter()).map(|c| c.bytes()).sum()
    }
}

/// Refuses ASTs deeper than 256 nodes (a long `1+1+...` chain parses flat but would
/// recurse deeply in evaluation). Checked without recursion.
fn check_depth(e: &Expr) -> Result<(), ParseError> {
    let mut stack: Vec<(&Expr, usize)> = vec![(e, 1)];
    while let Some((n, d)) = stack.pop() {
        if d > 256 {
            return Err(ParseError { at: 0, msg: "formula nested too deeply".into() });
        }
        match n {
            Expr::Neg(a) | Expr::Plus(a) | Expr::Pct(a) | Expr::Paren(a) | Expr::At(a) => stack.push((a, d + 1)),
            Expr::Invoke(g, args) => {
                stack.push((g, d + 1));
                args.iter().for_each(|a| stack.push((a, d + 1)));
            }
            Expr::Bin(_, a, b) => {
                stack.push((a, d + 1));
                stack.push((b, d + 1));
            }
            Expr::Call(_, args) => args.iter().for_each(|a| stack.push((a, d + 1))),
            Expr::Array(rows) => rows.iter().flatten().for_each(|a| stack.push((a, d + 1))),
            _ => {}
        }
    }
    Ok(())
}

// ---------- styles ----------

impl Workbook {
    /// The style id of a cell.
    pub fn style_id(&self, a: CellAddr) -> StyleId {
        self.sheets.get(a.sheet as usize).map_or(0, |s| s.style_id(a.row, a.col))
    }

    /// The style of a cell.
    pub fn style(&self, a: CellAddr) -> &Style {
        self.styles.get(self.style_id(a))
    }

    /// Sets the style of every cell in `r`.
    pub fn set_style_id(&mut self, r: &Rect, id: StyleId) {
        let Some(sh) = self.sheets.get_mut(r.sheet as usize) else { return };
        if id == 0 && r.c0 as usize >= sh.styles.len() {
            return;
        }
        if sh.protection.is_some() && !self.formula_text_readers.is_empty() {
            // The style can change whether this range's formulas may be displayed.
            self.changed.push(*r);
        }
        let need = (r.c1 as usize + 1).min(MAX_COLS as usize);
        if id != 0 && sh.styles.len() < need {
            sh.styles.resize_with(need, StyleRuns::default);
        }
        let last = (r.c1 as usize).min(sh.styles.len().saturating_sub(1));
        for c in r.c0 as usize..=last {
            sh.styles[c].set(r.r0, r.r1, id);
        }
        while sh.styles.last().is_some_and(|s| s.is_empty()) {
            sh.styles.pop();
        }
    }

    /// Interns `s` and sets it on every cell in `r`.
    pub fn set_style(&mut self, r: &Rect, s: Style) {
        let id = self.styles.intern(s);
        self.set_style_id(r, id);
    }

    pub fn date_system(&self) -> crate::eval::dates::DateSystem {
        self.date_system
    }

    /// Iterative calculation, when on.
    /// Sets sheet `sheet`'s sparklines outside undo (files use it); false,
    /// changing nothing, for a list [`crate::sparkline::valid_list`] refuses.
    pub fn set_sparklines(&mut self, sheet: u16, list: Vec<crate::sparkline::Sparkline>) -> bool {
        if sheet as usize >= self.sheet_count() || !crate::sparkline::valid_list(&list) {
            return false;
        }
        self.sheet_mut(sheet).sparklines = list;
        true
    }

    /// Sets sheet `sheet`'s scenarios outside undo (files use it); false,
    /// changing nothing, for a list [`crate::scenario::valid_list`] refuses.
    /// Use [`crate::ops::GridOp::Scenarios`] for an undoable change.
    pub fn set_scenarios(&mut self, sheet: u16, list: Vec<crate::scenario::Scenario>) -> bool {
        if sheet as usize >= self.sheet_count() || !crate::scenario::valid_list(&list) {
            return false;
        }
        self.sheet_mut(sheet).scenarios = list;
        true
    }

    /// Whether calculation is manual (Excel's Formulas ▸ Calculation Options).
    pub fn manual_calc(&self) -> bool {
        self.manual
    }

    /// Sets manual or automatic calculation outside undo (files use it);
    /// [`crate::ops::GridOp::Calculation`] is the undoable change.
    pub fn set_manual_calc(&mut self, manual: bool) {
        self.manual = manual;
    }

    /// Sets sheet `sheet`'s edit ranges outside undo (files use it); false,
    /// nothing changed, for a sheet that isn't or a list that isn't valid.
    pub fn set_edit_ranges(&mut self, sheet: u16, list: Vec<crate::sheetareas::EditRange>) -> bool {
        if sheet as usize >= self.sheets.len() || !crate::sheetareas::valid_ranges(&list) {
            return false;
        }
        self.sheet_mut(sheet).edit_ranges = list;
        true
    }

    /// Sets sheet `sheet`'s ignored errors outside undo (files use it).
    pub fn set_ignored_errors(&mut self, sheet: u16, list: Vec<crate::sheetareas::Ignored>) -> bool {
        if sheet as usize >= self.sheets.len() || !crate::sheetareas::valid_ignored(&list) {
            return false;
        }
        self.sheet_mut(sheet).ignored = list;
        true
    }

    /// Sets sheet `sheet`'s watched cells outside undo (files use it); false,
    /// nothing changed, for a sheet that isn't or a list that isn't valid.
    pub fn set_watches(&mut self, sheet: u16, list: Vec<(u32, u32)>) -> bool {
        if sheet as usize >= self.sheets.len() || !crate::watch::valid_list(&list) {
            return false;
        }
        self.sheet_mut(sheet).watches = list;
        true
    }

    pub fn iteration(&self) -> Option<Iteration> {
        self.iteration
    }

    /// Turns iterative calculation on (with its settings) or off, and marks
    /// every formula for calculation. Invalid settings are refused (false).
    /// Use [`crate::ops::GridOp::Iteration`] for an undoable change.
    pub fn set_iteration(&mut self, it: Option<Iteration>) -> bool {
        if it.is_some_and(|i| !i.valid()) {
            return false;
        }
        if self.iteration != it {
            self.iteration = it;
            self.mark_all(None);
        }
        true
    }

    /// How a cell shows: its value through its number format.
    pub fn formatted(&self, a: CellAddr) -> Formatted {
        let v = self.get(a);
        self.formatted_as(a, &v)
    }

    /// How `v` would show in cell `a`, through that cell's number format.
    pub fn formatted_as(&self, a: CellAddr, v: &Value) -> Formatted {
        self.styles.format(self.style_id(a)).format_in(v, self.date_system)
    }
}

// ---------- moving sheets ----------

/// `e` with its references to sheet `s` naming sheet `m(s)` (a formula's own
/// sheet, unnamed, stays its own).
pub(crate) fn remap_sheets(e: &Expr, m: &dyn Fn(u16) -> u16) -> Expr {
    use crate::formula::{CellRef, RangeRef};
    let b = |x: &Expr| Box::new(remap_sheets(x, m));
    match e {
        Expr::Ref(r) => Expr::Ref(CellRef { sheet: r.sheet.map(m), ..*r }),
        Expr::Spill(r) => Expr::Spill(CellRef { sheet: r.sheet.map(m), ..*r }),
        Expr::Range(r) => Expr::Range(RangeRef { sheet: r.sheet.map(m), ..*r }),
        Expr::Neg(x) => Expr::Neg(b(x)),
        Expr::Plus(x) => Expr::Plus(b(x)),
        Expr::Pct(x) => Expr::Pct(b(x)),
        Expr::Paren(x) => Expr::Paren(b(x)),
        Expr::At(x) => Expr::At(b(x)),
        Expr::Bin(op, x, y) => Expr::Bin(*op, b(x), b(y)),
        Expr::Call(f, args) => Expr::Call(f.clone(), args.iter().map(|a| remap_sheets(a, m)).collect()),
        Expr::Invoke(g, args) => Expr::Invoke(b(g), args.iter().map(|a| remap_sheets(a, m)).collect()),
        Expr::Array(rows) => Expr::Array(rows.iter().map(|r| r.iter().map(|a| remap_sheets(a, m)).collect()).collect()),
        other => other.clone(),
    }
}

impl Workbook {
    /// Moves sheet `from` to place `to`, the sheets between closing up; every
    /// formula, name, table, chart, sparkline, pivot table, conditional format
    /// and spill follows its sheet. Cells don't move or recalculate: the cost is in the
    /// workbook's formula groups and objects, not its cells. False (nothing
    /// done) if either place isn't a sheet.
    pub fn move_sheet(&mut self, from: u16, to: u16) -> bool {
        let n = self.sheets.len();
        if from as usize >= n || to as usize >= n {
            return false;
        }
        if from == to {
            return true;
        }
        let mut order: Vec<usize> = (0..n).collect();
        let x = order.remove(from as usize);
        order.insert(to as usize, x);
        let mut p = vec![0u16; n];
        for (new, &old) in order.iter().enumerate() {
            p[old] = new as u16;
        }
        let m = |s: u16| p.get(s as usize).copied().unwrap_or(s);
        let rect = |r: Rect| Rect { sheet: m(r.sheet), ..r };
        let addr = |a: CellAddr| CellAddr { sheet: m(a.sheet), ..a };

        // Names and conditional formats as text (sheets by name), read back after.
        let defs: Vec<crate::names::NameDef> = self.names.iter().cloned().collect();
        let names_b = self.encode_names(&defs);
        let cfs_b = self.encode_cond_formats(&self.cond_formats);
        let vs_b = self.encode_validations(&self.validations);

        // Formula groups out, to come back on their sheets' new places.
        let ids: Vec<GroupId> = self.groups().map(|(g, _)| g).collect();
        let mut out = Vec::with_capacity(ids.len());
        for g in ids {
            let grp = self.group(g);
            let (s, c, r0, r1, e) = (grp.sheet, grp.col, grp.r0, grp.r1, grp.expr.clone());
            let pend = self.remove_group(g, true);
            out.push((s, c, r0, r1, e, pend));
        }

        let mut old: Vec<Option<Sheet>> = std::mem::take(&mut self.sheets).into_iter().map(Some).collect();
        self.sheets = order.iter().map(|&o| old[o].take().expect("each sheet once")).collect();

        for (index, sheet) in self.sheets.iter_mut().enumerate() {
            for merge in &mut sheet.merges { merge.sheet = index as u16; }
            if let Some(filter) = &mut sheet.filter { filter.rect.sheet = index as u16; }
            // A sparkline reads the sheet it named, wherever that sheet goes.
            for sp in &mut sheet.sparklines { sp.data.sheet = m(sp.data.sheet); }
        }
        let ts: Vec<_> = std::mem::take(&mut self.tables).into_iter().map(|mut t| {
            t.rect = rect(t.rect);
            t
        }).collect();
        self.replace_tables(ts);
        let cs: Vec<_> = std::mem::take(&mut self.charts).into_iter().map(|mut c| {
            c.anchor.sheet = m(c.anchor.sheet);
            let text = |t: Option<crate::charts::ChartText>| match t {
                Some(crate::charts::ChartText::Cell(a)) => Some(crate::charts::ChartText::Cell(addr(a))),
                t => t,
            };
            c.title = text(c.title.take());
            for s in &mut c.series {
                s.vals = rect(s.vals);
                s.cats = s.cats.map(rect);
                s.name = text(s.name.take());
            }
            c
        }).collect();
        self.replace_charts(cs);
        for picture in &mut self.pictures {
            picture.anchor.sheet = m(picture.anchor.sheet);
        }
        for diagram in &mut self.diagrams {
            diagram.anchor.sheet = m(diagram.anchor.sheet);
        }
        for shape in &mut self.look.shapes {
            shape.anchor.sheet = m(shape.anchor.sheet);
        }
        for camera in &mut self.look.cameras {
            camera.anchor.sheet = m(camera.anchor.sheet);
            camera.source = rect(camera.source);
        }
        let ps: Vec<_> = self.pivot_state().into_iter().map(|(mut pv, area)| {
            pv.source = rect(pv.source);
            pv.dest = addr(pv.dest);
            for sl in &mut pv.slicers {
                sl.anchor.sheet = m(sl.anchor.sheet);
            }
            (pv, area.map(rect))
        }).collect();
        self.replace_pivots(ps);
        if let Some(mc) = self.macros.as_mut() {
            for (s, _) in &mut mc.sheet_codes {
                *s = m(*s);
            }
        }
        self.spills = std::mem::take(&mut self.spills).into_iter().map(|(a, mut s)| {
            s.area = rect(s.area);
            (addr(a), s)
        }).collect();
        self.blocked = std::mem::take(&mut self.blocked).into_iter().map(|(a, r)| (addr(a), rect(r))).collect();
        self.claims = std::mem::take(&mut self.claims).into_iter().map(|(a, r)| (addr(a), rect(r))).collect();
        for r in &mut self.changed {
            *r = rect(*r);
        }

        if let Ok(mut defs) = self.decode_names(&names_b) {
            for d in &mut defs {
                d.scope = d.scope.map(m);
            }
            self.replace_names(defs);
        }
        if let Ok(mut fs) = self.decode_cond_formats(&cfs_b) {
            for f in &mut fs {
                f.sheet = m(f.sheet);
                for r in &mut f.ranges {
                    *r = rect(*r);
                }
            }
            self.replace_cond_formats(fs);
        }
        if let Ok(mut vs) = self.decode_validations(&vs_b) {
            for v in &mut vs {
                v.sheet = m(v.sheet);
                for r in &mut v.ranges {
                    *r = rect(*r);
                }
            }
            self.replace_validations(vs);
        }

        for (s, c, r0, r1, e, pend) in out {
            let id = self.add_group(m(s), c, r0, r1, Arc::new(remap_sheets(&e, &m)), None);
            if let Some(rs) = pend {
                let pe = self.pending.entry(id).or_default();
                for (a, b) in rs.0 {
                    pe.add(a, b);
                }
            }
        }
        self.lookup.lock().unwrap().clear();
        self.cond_stats.lock().unwrap().clear();
        true
    }
}

/// Whether `from` can be the first frozen row and column of panes frozen
/// at `freeze`: on each axis, 0, or less than the first unfrozen one.
/// A sheet's zoom range, in percent, as Excel's.
pub const ZOOM_MIN: u16 = 10;
pub const ZOOM_MAX: u16 = 400;

pub fn freeze_from_fits(freeze: (u32, u32), from: (u32, u32)) -> bool {
    (from.0 == 0 || from.0 < freeze.0) && (from.1 == 0 || from.1 < freeze.1)
}
