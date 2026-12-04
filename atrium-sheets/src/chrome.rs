//! Officina UI Chrome for `atrium-sheets` (`docs/spec/officina-ui.md` §6.4).
//!
//! Replaces the legacy 11-text-button toolbar, 215-item `Data ▾` mega-menu,
//! 51-item `Format ▾` menu, static formula bar, and bottom-bar hijacks with:
//! - [`OfficinaRibbon`] (`72 px` = `32 px` Tier 1 + `40 px` Tier 2, foldable
//!   to `32 px` via `Ctrl+F1`, chevron, or tab double-click).
//! - Upgraded `30 px` interactive Formula Bar (editable `96 px` Name Box,
//!   `×`/`✓` edit icons, clickable `fx` function picker, interactive formula
//!   input).
//! - Collapsible `248 px` scrollable Right [`InspectorShell`] (`Format`,
//!   `Chart / Pivot`, `Review`), hidden by default.
//! - Compact `26 px` [`ZoomStatusBar`] (`Side::Above` presets + clickable
//!   selection summary + quiet status/macro/import-notes chips).
//! - Universal [`CommandPalette`] (`Ctrl+Shift+P`) indexing every Sheet action.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use officina_chrome::{
    officina_palette, AppMark, BorderPreset, BorderZonePicker, CommandPalette,
    CommandPaletteState, FontAction, FontCluster, FontClusterState, FontFormat, InspectorSection,
    InspectorShell, InspectorState, InspectorTab, OfficinaRibbon, PaletteEntry, QuickAccessAction,
    QuickAccessBar, RibbonControl, RibbonGroup, RibbonOverflowItem, RibbonState, RibbonTab,
    ZoomAction, ZoomState, ZoomStatusBar, INSPECTOR_WIDTH,
};
use officina_grid::addr::CellAddr;
use officina_grid::charts::{ChartKind, Grouping};
use officina_grid::style::{HAlign, VAlign};
use pergola::geom::{Rect, Size};
use pergola::node::{Node, TextStyle};
use pergola::popup::{Align as PopupAlign, Side as PopupSide};
use pergola::reactive::Mutable;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, radius, space, stroke, type_size, Weight};
use pergola::view::{Ctx, View, Widget};
use pergola::widgets::{
    phosphor, Button, CellRange, ColorWell, Divider, GridSource, MenuButton,
    MenuItem, MenuState, PanelButton, PickerCard, SegmentItem, Segmented, SplitButton, TextField,
    VisualPickerGrid, PANEL_PADDING,
};
use pergola::Color;

use crate::app::{AuthorCmd, Cmd, OutlineCmd, Sheets, Split, WindowCmd, FORMULA_H, LEGENDS, STATUS_H};
use crate::data::DataCmd;
use crate::format::{BorderKind, FormatCmd, CELL_STYLES, NUMBER_FORMATS, SPECIAL_FORMATS};
use crate::tabs::TabCmd;

/// Curated font families surfaced by the Home Ribbon & Inspector `FontCluster`.
pub const FONT_FAMILIES: &[&str] = &[
    "IBM Plex Sans",
    "IBM Plex Serif",
    "IBM Plex Mono",
    "Inter",
    "Georgia",
    "Times New Roman",
    "Courier New",
];

/// Primary chart gallery presets displayed with crisp mini vector thumbnails.
pub const CHART_GALLERY: [(ChartKind, &str); 8] = [
    (ChartKind::Column, "Column"),
    (ChartKind::Bar, "Bar"),
    (ChartKind::Line, "Line"),
    (ChartKind::Area, "Area"),
    (ChartKind::Pie, "Pie"),
    (ChartKind::Scatter, "Scatter"),
    (ChartKind::Doughnut, "Doughnut"),
    (ChartKind::Waterfall, "Combo / WF"),
];

/// AutoSum split-button aggregate function names (`Cmd::AutoAgg(idx)`).
pub const AUTO_AGG_FUNCS: [&str; 5] = ["SUM", "AVERAGE", "COUNT", "MIN", "MAX"];

/// Tier-2 Ribbon control height (`28 px`, centered in `40 px` Tier 2).
const RIBBON_CTRL_H: f32 = 28.0;

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        s.chars().take(max_chars).collect()
    }
}

fn btn_w(label: &str, lead: Option<char>, h: f32) -> f32 {
    let mut b = Button::ghost(label).height(h).icon_size(16.0);
    if let Some(ch) = lead {
        b = b.lead(ch);
    }
    b.natural_width().ceil()
}

fn tight_btn_w(label: &str, min_w: f32, h: f32) -> f32 {
    let sz = if h <= pergola::theme::size::button_height_compact() + 1.0 {
        type_size::SM
    } else {
        type_size::MD
    };
    let st = TextStyle {
        family: font::SANS.into(),
        size: sz,
        weight: Weight::Medium,
        color: Color::TRANSPARENT,
    };
    (Node::measure_text(label, &st).w + 10.0).ceil().max(min_w)
}

fn menu_btn_w(label: &str, lead: Option<char>, h: f32) -> f32 {
    let mut m = MenuButton::new(label, Mutable::new(MenuState::default()), Vec::new(), |_| {})
        .width(0.0)
        .height(h);
    if let Some(ch) = lead {
        m = m.lead(ch);
    }
    m.natural_width().ceil()
}

fn icon_menu_btn_w(glyph: char, icon_sz: f32, h: f32) -> f32 {
    MenuButton::new("", Mutable::new(MenuState::default()), Vec::new(), |_| {})
        .icon(glyph, icon_sz, None)
        .height(h)
        .natural_width()
        .ceil()
}

fn panel_btn_w(label: &str, lead: Option<char>, h: f32) -> f32 {
    let mut p = PanelButton::new(
        label,
        Mutable::new(MenuState::default()),
        Size::new(10.0, 10.0),
        |_, _| {},
    )
    .width(0.0)
    .height(h);
    if let Some(ch) = lead {
        p = p.lead(ch);
    }
    p.natural_width().ceil()
}

fn icon_panel_btn_w(glyph: char, icon_sz: f32, h: f32) -> f32 {
    PanelButton::new(
        "",
        Mutable::new(MenuState::default()),
        Size::new(10.0, 10.0),
        |_, _| {},
    )
    .icon(glyph, icon_sz, None)
    .height(h)
    .natural_width()
    .ceil()
}

fn split_btn_w(label: &str, icon: char, show_label: bool, h: f32) -> f32 {
    SplitButton::menu(
        label,
        Mutable::new(MenuState::default()),
        Vec::new(),
        || {},
        |_| {},
    )
    .icon(icon)
    .show_label(show_label)
    .height(h)
    .icon_size(16.0)
    .natural_width()
    .ceil()
}

fn picker_grid_size(count: usize, cols: usize, card_sz: Size, captioned: bool) -> Size {
    let cards: Vec<PickerCard> = (0..count)
        .map(|_| {
            if captioned {
                PickerCard::new().caption("X")
            } else {
                PickerCard::new()
            }
        })
        .collect();
    VisualPickerGrid::new(cards, cols, card_sz, |_, _, _| {})
        .gap(space::XXS)
        .grid_size()
}

/// Wraps multi-node Pergola widgets in a free-positioned container inside a
/// flex [`InspectorSection`] so sibling `halo`/`ring`/`bg` layers stay aligned.
fn free_box(ctx: &mut Ctx, w: f32, h: f32, body: impl FnOnce(&mut Ctx)) {
    let id = ctx.push(Node::stack(
        pergola::geom::Axis::Vertical,
        Rect::new(0.0, 0.0, w, h),
        0.0,
    ));
    ctx.set_flex(
        id,
        pergola::layout::FlexStyle {
            free: true,
            ..pergola::layout::FlexStyle::default()
        },
    );
    body(ctx);
    ctx.pop();
}

/// Persistent chrome UI state stored inside [`Sheets`].
#[derive(Clone)]
pub struct ChromeState {
    pub ribbon: RibbonState,
    pub inspector: InspectorState,
    pub zoom: ZoomState,
    pub palette: CommandPaletteState,
    pub font_cluster: FontClusterState,
    pub fill_color_menu: Mutable<MenuState>,
    pub border_popover: Mutable<MenuState>,
    pub border_cursor: Mutable<usize>,
    pub merge_menu: Mutable<MenuState>,
    pub number_menu: Mutable<MenuState>,
    pub paste_menu: Mutable<MenuState>,
    pub clear_menu: Mutable<MenuState>,
    pub more_format_menu: Mutable<MenuState>,
    pub chart_gallery: Mutable<MenuState>,
    pub chart_cursor: Mutable<usize>,
    pub spark_popover: Mutable<MenuState>,
    pub spark_cursor: Mutable<usize>,
    pub cells_menu: Mutable<MenuState>,
    pub autosum_menu: Mutable<MenuState>,
    pub audit_menu: Mutable<MenuState>,
    pub calc_menu: Mutable<MenuState>,
    pub filter_tools_menu: Mutable<MenuState>,
    pub dedup_menu: Mutable<MenuState>,
    pub ttc_menu: Mutable<MenuState>,
    pub valid_menu: Mutable<MenuState>,
    pub fill_tools_menu: Mutable<MenuState>,
    pub cond_popover: Mutable<MenuState>,
    pub cond_cursor: Mutable<usize>,
    pub whatif_menu: Mutable<MenuState>,
    pub outline_menu: Mutable<MenuState>,
    pub goto_menu: Mutable<MenuState>,
    pub comments_menu: Mutable<MenuState>,
    pub protect_menu: Mutable<MenuState>,
    pub compare_menu: Mutable<MenuState>,
    pub freeze_popover: Mutable<MenuState>,
    pub split_menu: Mutable<MenuState>,
    pub window_menu: Mutable<MenuState>,
    pub sheet_ops_menu: Mutable<MenuState>,
    pub tab_color_popover: Mutable<MenuState>,
    pub insp_text_color_menu: Mutable<MenuState>,
    pub insp_fill_color_menu: Mutable<MenuState>,
    pub insp_border_cursor: Mutable<usize>,
    pub insp_chart_cursor: Mutable<usize>,
    pub insp_num_menu: Mutable<MenuState>,
    pub insp_style_menu: Mutable<MenuState>,
    pub ctx_chart_gallery: Mutable<MenuState>,
    pub ctx_chart_legend: Mutable<MenuState>,
    pub ctx_chart_group: Mutable<MenuState>,
    pub show_formula_bar: Mutable<bool>,
    pub name_box_text: Mutable<TextEdit>,
    pub name_box_synced: Rc<Cell<Option<(u16, CellRange)>>>,
    pub formula_text: Mutable<TextEdit>,
    pub formula_editing: Mutable<bool>,
}

impl ChromeState {
    pub fn new(rev: &Mutable<u64>) -> Self {
        let menu = || rev.sibling(MenuState::default());
        Self {
            ribbon: RibbonState {
                active_tab: rev.sibling(0),
                collapsed: rev.sibling(false),
                overflow_menu: menu(),
            },
            inspector: InspectorState {
                open: rev.sibling(false),
                active_tab: rev.sibling(0),
                scroll: rev.sibling(pergola::widgets::ScrollState::default()),
            },
            zoom: ZoomState {
                zoom: rev.sibling(1.0),
                menu: menu(),
                min: 0.10,
                max: 4.0,
                step: 0.10,
            },
            palette: CommandPaletteState {
                open: rev.sibling(false),
                query: rev.sibling(TextEdit::new("")),
                selected: rev.sibling(0),
            },
            font_cluster: FontClusterState {
                family_menu: menu(),
                size_edit: rev.sibling(TextEdit::new("11")),
                size_editing: rev.sibling(false),
                text_color_menu: menu(),
                highlight_menu: menu(),
            },
            fill_color_menu: menu(),
            border_popover: menu(),
            border_cursor: rev.sibling(0),
            merge_menu: menu(),
            number_menu: menu(),
            paste_menu: menu(),
            clear_menu: menu(),
            more_format_menu: menu(),
            chart_gallery: menu(),
            chart_cursor: rev.sibling(0),
            spark_popover: menu(),
            spark_cursor: rev.sibling(0),
            cells_menu: menu(),
            autosum_menu: menu(),
            audit_menu: menu(),
            calc_menu: menu(),
            filter_tools_menu: menu(),
            dedup_menu: menu(),
            ttc_menu: menu(),
            valid_menu: menu(),
            fill_tools_menu: menu(),
            cond_popover: menu(),
            cond_cursor: rev.sibling(0),
            whatif_menu: menu(),
            outline_menu: menu(),
            goto_menu: menu(),
            comments_menu: menu(),
            protect_menu: menu(),
            compare_menu: menu(),
            freeze_popover: menu(),
            split_menu: menu(),
            window_menu: menu(),
            sheet_ops_menu: menu(),
            tab_color_popover: menu(),
            insp_text_color_menu: menu(),
            insp_fill_color_menu: menu(),
            insp_border_cursor: rev.sibling(0),
            insp_chart_cursor: rev.sibling(0),
            insp_num_menu: menu(),
            insp_style_menu: menu(),
            ctx_chart_gallery: menu(),
            ctx_chart_legend: menu(),
            ctx_chart_group: menu(),
            show_formula_bar: rev.sibling(true),
            name_box_text: rev.sibling(TextEdit::new("A1")),
            name_box_synced: Rc::new(Cell::new(None)),
            formula_text: rev.sibling(TextEdit::new("")),
            formula_editing: rev.sibling(false),
        }
    }
}

/// Enqueues a [`Cmd`] without panicking on lock poisoning.
pub fn push_cmd(cmds: &Arc<Mutex<Vec<Cmd>>>, cmd: Cmd) {
    if let Ok(mut q) = cmds.lock() {
        q.push(cmd);
    }
}

fn cmd_cb(cmds: &Arc<Mutex<Vec<Cmd>>>, cmd: Cmd) -> impl Fn() + Send + Sync + 'static {
    let cmds = cmds.clone();
    move || push_cmd(&cmds, cmd)
}

/// Converts a Pergola [`Color`] to `0xRRGGBB`.
pub fn color_to_rgb24(c: Color) -> u32 {
    let r = (c.r.clamp(0.0, 1.0) * 255.0).round() as u32;
    let g = (c.g.clamp(0.0, 1.0) * 255.0).round() as u32;
    let b = (c.b.clamp(0.0, 1.0) * 255.0).round() as u32;
    (r << 16) | (g << 8) | b
}

/// Maps an [`officina_chrome::BorderPreset`] to Sheets' [`BorderKind`].
pub fn border_preset_to_kind(preset: BorderPreset) -> BorderKind {
    match preset {
        BorderPreset::All => BorderKind::All,
        BorderPreset::Outer => BorderKind::Outside,
        BorderPreset::Inner => BorderKind::Inside,
        BorderPreset::Top => BorderKind::Top,
        BorderPreset::Bottom => BorderKind::Bottom,
        BorderPreset::Left => BorderKind::Left,
        BorderPreset::Right => BorderKind::Right,
        BorderPreset::ThickOuter => BorderKind::ThickOutside,
        BorderPreset::None => BorderKind::None,
    }
}

/// Builds the full searchable Command Palette catalog covering every Sheet,
/// Format (51+), and Data (215+) action.
pub fn build_palette_entries(s: &Sheets) -> Vec<PaletteEntry<Cmd>> {
    let g = s.grid.get_cloned();
    let sel = g.selection();
    let cursor = g.cursor;
    let d = s.doc.borrow();
    let has_macros = d.wb.macros().is_some();

    let mut entries: Vec<PaletteEntry<Cmd>> = Vec::with_capacity(320);

    // Core file, history & chrome commands.
    entries.push(PaletteEntry::new("New Workbook", Cmd::NewWorkbook(None)).category("File").shortcut("Ctrl+N"));
    entries.push(PaletteEntry::new("Open Workbook…", Cmd::Open).category("File").shortcut("Ctrl+O"));
    entries.push(PaletteEntry::new("Save", Cmd::Save).category("File").shortcut("Ctrl+S"));
    entries.push(PaletteEntry::new("Save As…", Cmd::SaveAs).category("File").shortcut("F12"));
    entries.push(PaletteEntry::new("Print…", Cmd::Print).category("File").shortcut("Ctrl+P"));
    entries.push(PaletteEntry::new("Document Password…", Cmd::PasswordOpen).category("Review"));
    entries.push(PaletteEntry::new("Undo", Cmd::Undo).category("Edit").shortcut("Ctrl+Z"));
    entries.push(PaletteEntry::new("Redo", Cmd::Redo).category("Edit").shortcut("Ctrl+Y"));
    entries.push(PaletteEntry::new("Repeat Last Action", Cmd::Repeat).category("Edit").shortcut("F4"));
    entries.push(PaletteEntry::new("Toggle Inspector", Cmd::ToggleInspector).category("View").shortcut("Ctrl+Alt+I"));
    entries.push(PaletteEntry::new("Fold / Unfold Ribbon", Cmd::ToggleRibbon).category("View").shortcut("Ctrl+F1"));
    entries.push(PaletteEntry::new("Toggle Formula Bar", Cmd::ToggleFormulaBar).category("View"));
    if has_macros {
        entries.push(PaletteEntry::new("Remove Inert Macros", Cmd::RemoveMacros).category("Review"));
    }

    // AutoSum aggregate presets.
    for (idx, name) in AUTO_AGG_FUNCS.iter().enumerate() {
        entries.push(
            PaletteEntry::new(format!("AutoSum: {name}"), Cmd::AutoAgg(idx as u8))
                .category("Formulas"),
        );
    }

    // All chart types from visual gallery.
    for (kind, name) in CHART_GALLERY {
        entries.push(
            PaletteEntry::new(format!("Insert {name} Chart"), Cmd::Data(DataCmd::Chart(kind)))
                .category("Insert"),
        );
    }

    // Quick visual conditional formatting presets.
    entries.push(PaletteEntry::new("Conditional Format: Green-Yellow-Red Scale", Cmd::CondPreset(8, 1)).category("Data"));
    entries.push(PaletteEntry::new("Conditional Format: Blue Data Bar", Cmd::CondPreset(9, 0)).category("Data"));
    entries.push(PaletteEntry::new("Conditional Format: 3 Arrows Icon Set", Cmd::CondPreset(10, 0)).category("Data"));
    entries.push(PaletteEntry::new("Conditional Format: Traffic Lights Icon Set", Cmd::CondPreset(10, 3)).category("Data"));

    // Every Format command (all 51+ items).
    for (item, cmd) in crate::format::menu(&d, sel) {
        if let Some(fc) = cmd {
            let mut e = PaletteEntry::new(item.label, Cmd::Format(fc)).category("Format");
            if let Some(sc) = item.shortcut {
                e = e.shortcut(sc);
            }
            entries.push(e);
        }
    }

    // Every Data / Insert / Formulas / Review / View command (all 215+ items).
    for (item, cmd) in crate::data::menu(&d, sel, cursor) {
        if let Some(dc) = cmd {
            let mut e = PaletteEntry::new(item.label, Cmd::Data(dc)).category(data_cmd_category(dc));
            if let Some(sc) = item.shortcut {
                e = e.shortcut(sc);
            }
            entries.push(e);
        }
    }

    entries
}

fn data_cmd_category(dc: DataCmd) -> &'static str {
    match dc {
        DataCmd::Chart(_)
        | DataCmd::DeleteChart
        | DataCmd::FormatChart
        | DataCmd::InsertPivot
        | DataCmd::RefreshPivot
        | DataCmd::RefreshAllPivots
        | DataCmd::DeletePivot
        | DataCmd::PivotColumns
        | DataCmd::PivotFields
        | DataCmd::PivotTools
        | DataCmd::FormatAsTable
        | DataCmd::RemoveTable
        | DataCmd::TableDesign
        | DataCmd::TotalRow
        | DataCmd::TotalFn(_)
        | DataCmd::Sparklines
        | DataCmd::Shapes
        | DataCmd::Camera
        | DataCmd::Checkbox
        | DataCmd::InsertSymbol
        | DataCmd::Link
        | DataCmd::OpenLink
        | DataCmd::RemoveLinks
        | DataCmd::InsertRows
        | DataCmd::InsertCols
        | DataCmd::DeleteRows
        | DataCmd::DeleteCols
        | DataCmd::InsertCellsDown
        | DataCmd::InsertCellsRight
        | DataCmd::DeleteCellsUp
        | DataCmd::DeleteCellsLeft => "Insert",
        DataCmd::AutoSum
        | DataCmd::InsertFunction
        | DataCmd::PasteName
        | DataCmd::DefineName
        | DataCmd::NameManager
        | DataCmd::CreateNames
        | DataCmd::ApplyNames
        | DataCmd::ShowFormulas
        | DataCmd::Precedents
        | DataCmd::Dependents
        | DataCmd::TracePrecedents
        | DataCmd::TraceDependents
        | DataCmd::RemoveArrows
        | DataCmd::ErrorChecking
        | DataCmd::TraceError
        | DataCmd::EvaluateFormula
        | DataCmd::WatchWindow
        | DataCmd::AddWatch
        | DataCmd::CalculateNow
        | DataCmd::CalculateSheet
        | DataCmd::ManualCalc
        | DataCmd::Iteration
        | DataCmd::DateSystem1904 => "Formulas",
        DataCmd::Comment
        | DataCmd::NewThread
        | DataCmd::ConvertNotes
        | DataCmd::DeleteComments
        | DataCmd::ClearComments
        | DataCmd::NextComment
        | DataCmd::PrevComment
        | DataCmd::ShowComments
        | DataCmd::PrintComments
        | DataCmd::Spelling
        | DataCmd::AutoCorrect
        | DataCmd::CheckAccessibility
        | DataCmd::InspectDocument
        | DataCmd::WorkbookStats
        | DataCmd::Properties
        | DataCmd::AltText
        | DataCmd::ProtectSheet
        | DataCmd::UnprotectSheet
        | DataCmd::ProtectionOptions
        | DataCmd::ProtectWorkbook
        | DataCmd::WorkbookPassword
        | DataCmd::EditRanges
        | DataCmd::RangePassword
        | DataCmd::UnlockRange
        | DataCmd::MarkFinal
        | DataCmd::CompareWith
        | DataCmd::MergeCopies
        | DataCmd::TrackChanges
        | DataCmd::ReviewTracked
        | DataCmd::BrowseVersions
        | DataCmd::Author(AuthorCmd::FindOpen) => "Review",
        DataCmd::FreezePanes
        | DataCmd::FreezeTopRow
        | DataCmd::FreezeFirstColumn
        | DataCmd::Unfreeze
        | DataCmd::Gridlines
        | DataCmd::GridColor
        | DataCmd::Headings
        | DataCmd::ZeroValues
        | DataCmd::ZoomIn
        | DataCmd::ZoomOut
        | DataCmd::Zoom100
        | DataCmd::ZoomSelection
        | DataCmd::CustomViews
        | DataCmd::Themes
        | DataCmd::Window(_)
        | DataCmd::Author(AuthorCmd::Split(_)) => "View",
        DataCmd::Merge
        | DataCmd::MergeAcross
        | DataCmd::Unmerge
        | DataCmd::CenterAcross
        | DataCmd::WrapText
        | DataCmd::ShrinkToFit
        | DataCmd::AlignTop
        | DataCmd::AlignMiddle
        | DataCmd::AlignBottom
        | DataCmd::AlignJustifyV
        | DataCmd::AlignDistributedV
        | DataCmd::FormatPainter
        | DataCmd::ClearFormats
        | DataCmd::ClearAll
        | DataCmd::BordersBar
        | DataCmd::PatternFill
        | DataCmd::FontName
        | DataCmd::FontSize => "Home",
        _ => "Data",
    }
}

/// Renders the `72 px` (`32 px` when collapsed) [`OfficinaRibbon`] for Sheets.
pub fn render_ribbon(s: &Sheets, ctx: &mut Ctx, w: f32, h: f32) {
    let g = s.grid.get_cloned();
    let sel = g.selection();
    let cursor = g.cursor;
    let picked_chart = s.picked_chart();

    // Snapshot cell/sheet state once so we drop the Doc borrow before rendering.
    let (
        title,
        dirty,
        can_undo,
        can_redo,
        macros,
        import_notes,
        style,
        merged_here,
        has_filter,
        show_formulas,
        show_grid,
        show_headings,
        show_zeros,
        show_comments,
        sheet_protected,
        manual_calc,
        frozen,
        in_table,
        table_totals,
        in_pivot,
        all_format_menu,
        paste_special_ok,
    ) = {
        let d = s.doc.borrow();
        let sheet = d.sheet;
        let wb = &d.wb;
        let st = wb.style(CellAddr::new(sheet, sel.r0, sel.c0)).clone();
        let sel_r = officina_grid::addr::Rect {
            sheet,
            r0: sel.r0,
            c0: sel.c0,
            r1: sel.r1,
            c1: sel.c1,
        };
        let merged = wb.merges_in(&sel_r).next().is_some();
        let filt = wb.sheet(sheet).filter.is_some()
            || wb.table_at(sheet, cursor.0, cursor.1).and_then(|t| t.filter.as_ref()).is_some();
        let tbl = wb.table_at(sheet, cursor.0, cursor.1);
        let piv = crate::pivotpane::pivot_here(wb, sheet, cursor.0, cursor.1).is_some();
        let fmt_menu = crate::format::menu(&d, sel);
        let paste_ok = d.clip.as_ref().is_some_and(|c| !c.clip.cut);
        (
            d.name.clone(),
            d.dirty,
            d.history.can_undo(),
            d.history.can_redo(),
            wb.macros().is_some(),
            !d.notes.is_empty(),
            st,
            merged,
            filt,
            d.show_formulas,
            wb.sheet(sheet).show_grid,
            wb.sheet(sheet).show_headings,
            wb.sheet(sheet).show_zeros,
            d.show_comments,
            wb.sheet_protected(sheet),
            wb.manual_calc(),
            wb.sheet(sheet).freeze != (0, 0),
            tbl.is_some(),
            tbl.is_some_and(|t| t.totals),
            piv,
            fmt_menu,
            paste_ok,
        )
    };

    let painter_on = s.painter.borrow().is_some();
    let show_formula_bar = s.chrome.show_formula_bar.get();
    let insp_open = s.chrome.inspector.is_open();

    // Quick Access Bar: New, Open, Save (dirty dot), Save As, Print, Undo, Redo.
    let cmds = s.cmds.clone();
    let mut qa = QuickAccessBar::new()
        .action(QuickAccessAction::new(
            "New",
            phosphor::FILE_PLUS,
            "New Workbook  Ctrl+N",
            {
                let cmds = cmds.clone();
                move || {
                    push_cmd(
                        &cmds,
                        Cmd::NewWorkbook(pergola::clipboard::current_activation()),
                    )
                }
            },
        ))
        .open(cmd_cb(&cmds, Cmd::Open))
        .save(dirty, cmd_cb(&cmds, Cmd::Save))
        .save_as(cmd_cb(&cmds, Cmd::SaveAs))
        .print(cmd_cb(&cmds, Cmd::Print))
        .undo(can_undo, None, cmd_cb(&cmds, Cmd::Undo))
        .redo(can_redo, cmd_cb(&cmds, Cmd::Redo));
    if macros {
        // Quiet warning action in Quick Access ONLY when inert macros are present.
        qa = qa.action(QuickAccessAction::new(
            "Remove Macros",
            phosphor::WARNING,
            "Remove Inert Macros",
            cmd_cb(&cmds, Cmd::RemoveMacros),
        ));
    }

    // ── Tab 0: Home ──────────────────────────────────────────────────────────
    let home_tab = build_home_tab(
        s,
        &style,
        merged_here,
        painter_on,
        paste_special_ok,
        all_format_menu,
        h,
    );

    // ── Tab 1: Insert ────────────────────────────────────────────────────────
    let insert_tab = build_insert_tab(s, in_pivot);

    // ── Tab 2: Formulas ──────────────────────────────────────────────────────
    let formulas_tab = build_formulas_tab(s, show_formulas, manual_calc);

    // ── Tab 3: Data ──────────────────────────────────────────────────────────
    let data_tab = build_data_tab(s, has_filter);

    // ── Tab 4: Review ────────────────────────────────────────────────────────
    let review_tab = build_review_tab(s, show_comments, sheet_protected, import_notes);

    // ── Tab 5: View ──────────────────────────────────────────────────────────
    let view_tab = build_view_tab(
        s,
        frozen,
        show_grid,
        show_formula_bar,
        show_headings,
        show_zeros,
    );

    let mut tabs = vec![
        home_tab,
        insert_tab,
        formulas_tab,
        data_tab,
        review_tab,
        view_tab,
    ];

    // At most 1 contextual tab when Chart / Pivot / Table is active.
    if let Some(chart_idx) = picked_chart {
        tabs.push(build_chart_contextual_tab(s, chart_idx));
    } else if in_pivot {
        tabs.push(build_pivot_contextual_tab(s));
    } else if in_table {
        tabs.push(build_table_contextual_tab(s, table_totals));
    }

    let cmds_pal = s.cmds.clone();
    let cmds_insp = s.cmds.clone();
    OfficinaRibbon::new(s.chrome.ribbon.clone(), w, tabs)
        .app_mark(AppMark {
            icon: phosphor::TABLE,
            label: "Officina Sheets",
        })
        .quick_access(qa)
        .title(title, dirty)
        .on_command_palette(move || push_cmd(&cmds_pal, Cmd::TogglePalette))
        .inspector_toggle(insp_open, move || push_cmd(&cmds_insp, Cmd::ToggleInspector))
        .render(ctx);
}

fn build_home_tab(
    s: &Sheets,
    style: &officina_grid::style::Style,
    merged_here: bool,
    painter_on: bool,
    paste_special_ok: bool,
    all_format_menu: Vec<(MenuItem, Option<FormatCmd>)>,
    win_h: f32,
) -> RibbonTab {
    let cmds = s.cmds.clone();

    // Group 1: FontCluster (Family, Size Stepper, B I U S, Text Color) + Fill ColorWell.
    let font_fmt = FontFormat {
        family: style
            .font
            .name
            .as_deref()
            .unwrap_or("IBM Plex Sans")
            .to_string(),
        size: style.font.size.unwrap_or(220) as f64 / 20.0,
        bold: style.font.bold,
        italic: style.font.italic,
        underline: style.font.underline,
        strikethrough: style.font.strike,
        text_color: style.font.color.map(crate::tabs::color),
        highlight_color: None,
    };
    let fill_color = style.fill.map(crate::tabs::color);
    let font_state = s.chrome.font_cluster.clone();
    let fill_menu = s.chrome.fill_color_menu.clone();
    let families: Vec<String> = FONT_FAMILIES.iter().map(|f| (*f).to_string()).collect();

    // Measure exact width so FontCluster + Fill ColorWell + Borders PanelButton never clip or overlap.
    let inner_gap = 2.0;
    let probe_cluster = FontCluster::new(font_fmt.clone(), font_state.clone(), |_| {})
        .families(families.clone())
        .family_width(104.0)
        .show_highlight(false);
    let fc_w = probe_cluster.natural_width();
    let fill_w = ColorWell::split(
        phosphor::PAINT_BUCKET,
        fill_color,
        fill_menu.clone(),
        Vec::new(),
        || {},
        |_| {},
    )
    .icon_size(16.0)
    .natural_size()
    .w;
    let border_pop = s.chrome.border_popover.clone();
    let border_cur = s.chrome.border_cursor.clone();
    let border_w = icon_panel_btn_w(phosphor::GRID_FOUR, 16.0, RIBBON_CTRL_H);
    let font_group_w = fc_w + inner_gap + fill_w + inner_gap + border_w;

    let cmds_fc = cmds.clone();
    let cmds_fill = cmds.clone();
    let cmds_brd = cmds.clone();
    let font_group = RibbonGroup::custom("font", font_group_w, move |ctx, r| {
        let cmds_act = cmds_fc.clone();
        FontCluster::new(font_fmt.clone(), font_state.clone(), move |act| match act {
            FontAction::SetFamily(fam) => {
                if let Some(idx) = FONT_FAMILIES.iter().position(|f| f.eq_ignore_ascii_case(&fam)) {
                    push_cmd(&cmds_act, Cmd::FontFamily(idx));
                }
            }
            FontAction::SetSize(pt) => {
                let p = pt.round().clamp(6.0, 144.0) as u16;
                push_cmd(&cmds_act, Cmd::FontSizePt(p));
            }
            FontAction::ToggleBold(_) => push_cmd(&cmds_act, Cmd::Format(FormatCmd::Bold)),
            FontAction::ToggleItalic(_) => push_cmd(&cmds_act, Cmd::Format(FormatCmd::Italic)),
            FontAction::ToggleUnderline(_) => {
                push_cmd(&cmds_act, Cmd::Format(FormatCmd::Underline))
            }
            FontAction::ToggleStrikethrough(_) => {
                push_cmd(&cmds_act, Cmd::Format(FormatCmd::Strike))
            }
            FontAction::ApplyTextColor(c) => {
                push_cmd(
                    &cmds_act,
                    Cmd::Format(FormatCmd::Color(false, c.map(color_to_rgb24))),
                );
            }
            FontAction::ApplyHighlightColor(_) => {}
        })
        .families(families.clone())
        .family_width(104.0)
        .show_highlight(false)
        .at(r.x(), r.y())
        .height(r.h())
        .render(ctx);

        let cur_fill = fill_color;
        let c1 = cmds_fill.clone();
        let c2 = cmds_fill.clone();
        let fill_x = r.x() + fc_w + inner_gap;
        ColorWell::split(
            phosphor::PAINT_BUCKET,
            cur_fill,
            fill_menu.clone(),
            officina_palette(),
            move || {
                push_cmd(
                    &c1,
                    Cmd::Format(FormatCmd::Color(true, cur_fill.map(color_to_rgb24))),
                )
            },
            move |c| {
                push_cmd(
                    &c2,
                    Cmd::Format(FormatCmd::Color(true, c.map(color_to_rgb24))),
                )
            },
        )
        .at(fill_x, r.y())
        .icon_size(16.0)
        .tooltip("Fill Color")
        .render(ctx);

        // Cell Borders: 3×3 BorderZonePicker inside PanelButton.
        let picker_sz = BorderZonePicker::new(None, border_cur.clone(), |_| {}).natural_size();
        let panel_w = (picker_sz.w + 2.0 * PANEL_PADDING).max(124.0);
        let panel_h = picker_sz.h + 2.0 * PANEL_PADDING + 30.0;
        let pop_close = border_pop.clone();
        let cur_c = border_cur.clone();
        let c_pick = cmds_brd.clone();
        let c_more = cmds_brd.clone();
        let pop_more = border_pop.clone();
        PanelButton::new(
            "Borders",
            border_pop.clone(),
            Size::new(panel_w, panel_h),
            move |ctx, pr| {
                let c_p = c_pick.clone();
                let pc = pop_close.clone();
                BorderZonePicker::new(None, cur_c.clone(), move |preset| {
                    push_cmd(&c_p, Cmd::BorderPreset(preset));
                    pc.set(MenuState::default());
                })
                .at(pr.x(), pr.y())
                .render(ctx);

                let cm = c_more.clone();
                let pm = pop_more.clone();
                Button::ghost("More Borders…")
                    .at(pr.x(), pr.y() + picker_sz.h + 6.0)
                    .width(pr.w())
                    .height(24.0)
                    .on_click(move || {
                        pm.set(MenuState::default());
                        push_cmd(&cm, Cmd::Data(DataCmd::BordersBar));
                    })
                    .render(ctx);
            },
        )
        .icon(phosphor::GRID_FOUR, 16.0, None)
        .at(fill_x + fill_w + inner_gap, r.y())
        .width(border_w)
        .height(r.h())
        .align(PopupAlign::Start)
        .tooltip("Cell Borders")
        .render(ctx);
    })
    .priority(100)
    .overflow_items(vec![
        RibbonOverflowItem::new("Bold", cmd_cb(&cmds, Cmd::Format(FormatCmd::Bold)))
            .shortcut("Ctrl+B"),
        RibbonOverflowItem::new("Italic", cmd_cb(&cmds, Cmd::Format(FormatCmd::Italic)))
            .shortcut("Ctrl+I"),
        RibbonOverflowItem::new("Underline", cmd_cb(&cmds, Cmd::Format(FormatCmd::Underline)))
            .shortcut("Ctrl+U"),
        RibbonOverflowItem::new("Text Color…", cmd_cb(&cmds, Cmd::Format(FormatCmd::Colors(false)))),
        RibbonOverflowItem::new("Fill Color…", cmd_cb(&cmds, Cmd::Format(FormatCmd::Colors(true)))),
        RibbonOverflowItem::new("All Borders", cmd_cb(&cmds, Cmd::Format(FormatCmd::Borders(BorderKind::All)))),
    ]);

    // Group 2: Alignment (H-Align Segmented, V-Align Segmented, Wrap toggle, Merge SplitButton).
    let h_idx = match style.h_align {
        HAlign::Center => 1,
        HAlign::Right => 2,
        _ => 0,
    };
    let v_idx = match style.v_align {
        VAlign::Top => 0,
        VAlign::Center => 1,
        _ => 2,
    };
    let wrapped = style.wrap;
    let merge_menu = s.chrome.merge_menu.clone();
    let cmds_al = cmds.clone();
    let seg_w = 66.0;
    let wrap_w = 26.0;
    let merge_w = split_btn_w("Merge", phosphor::ARROWS_MERGE, false, RIBBON_CTRL_H);
    let align_w = seg_w + inner_gap + seg_w + inner_gap + wrap_w + inner_gap + merge_w;
    let align_group = RibbonGroup::custom("alignment", align_w, move |ctx, r| {
        let mut x = r.x();
        let h = r.h();
        let ch = cmds_al.clone();
        Segmented::items(
            Mutable::new(h_idx),
            vec![
                SegmentItem::icon(phosphor::TEXT_ALIGN_LEFT).tooltip("Align Left"),
                SegmentItem::icon(phosphor::TEXT_ALIGN_CENTER).tooltip("Align Center"),
                SegmentItem::icon(phosphor::TEXT_ALIGN_RIGHT).tooltip("Align Right"),
            ],
        )
        .at(x, r.y())
        .width(seg_w)
        .height(h)
        .icon_size(15.0)
        .on_change(move |i| {
            let ha = match i {
                1 => HAlign::Center,
                2 => HAlign::Right,
                _ => HAlign::Left,
            };
            push_cmd(&ch, Cmd::Format(FormatCmd::Align(ha)));
        })
        .render(ctx);
        x += seg_w + inner_gap;

        let cv = cmds_al.clone();
        Segmented::items(
            Mutable::new(v_idx),
            vec![
                SegmentItem::icon(phosphor::ALIGN_TOP).tooltip("Align Top"),
                SegmentItem::icon(phosphor::ALIGN_CENTER_VERTICAL).tooltip("Align Middle"),
                SegmentItem::icon(phosphor::ALIGN_BOTTOM).tooltip("Align Bottom"),
            ],
        )
        .at(x, r.y())
        .width(seg_w)
        .height(h)
        .icon_size(15.0)
        .on_change(move |i| {
            let dc = match i {
                0 => DataCmd::AlignTop,
                1 => DataCmd::AlignMiddle,
                _ => DataCmd::AlignBottom,
            };
            push_cmd(&cv, Cmd::Data(dc));
        })
        .render(ctx);
        x += seg_w + inner_gap;

        let cw = cmds_al.clone();
        Button::ghost("Wrap Text")
            .icon(phosphor::TEXT_COLUMNS)
            .icon_size(15.0)
            .at(x, r.y())
            .width(wrap_w)
            .height(h)
            .active(wrapped)
            .tooltip("Wrap Text")
            .on_click(move || push_cmd(&cw, Cmd::Data(DataCmd::WrapText)))
            .render(ctx);
        x += wrap_w + inner_gap;

        let cm_prim = cmds_al.clone();
        let cm_menu = cmds_al.clone();
        let merge_items = vec![
            MenuItem::new(if merged_here { "Unmerge Cells" } else { "Merge & Center" }),
            MenuItem::new("Merge Across"),
            MenuItem::new("Center Across Selection"),
            MenuItem::new("Unmerge Cells").separated(),
        ];
        SplitButton::menu(
            "Merge",
            merge_menu.clone(),
            merge_items,
            move || {
                push_cmd(
                    &cm_prim,
                    Cmd::Data(if merged_here { DataCmd::Unmerge } else { DataCmd::Merge }),
                )
            },
            move |idx| {
                let dc = match idx {
                    0 => if merged_here { DataCmd::Unmerge } else { DataCmd::Merge },
                    1 => DataCmd::MergeAcross,
                    2 => DataCmd::CenterAcross,
                    _ => DataCmd::Unmerge,
                };
                push_cmd(&cm_menu, Cmd::Data(dc));
            },
        )
        .icon(phosphor::ARROWS_MERGE)
        .at(x, r.y())
        .width(merge_w)
        .height(h)
        .icon_size(16.0)
        .active(merged_here)
        .tooltip(if merged_here { "Unmerge Cells" } else { "Merge Cells" })
        .render(ctx);
    })
    .priority(90)
    .overflow_items(vec![
        RibbonOverflowItem::new("Wrap Text", cmd_cb(&cmds, Cmd::Data(DataCmd::WrapText))),
        RibbonOverflowItem::new("Merge Cells", cmd_cb(&cmds, Cmd::Data(DataCmd::Merge))),
    ]);

    // Group 3: Number Format quick pills ($, %, ,, .0+, .0-, General ▾).
    let cur_num_name = NUMBER_FORMATS
        .iter()
        .find(|(_, code)| *code == &*style.num_fmt)
        .map(|(name, _)| *name)
        .unwrap_or("Custom");
    let short_num_lbl = truncate_chars(cur_num_name, 7);
    let cur_num_fmt = style.num_fmt.to_string();
    let num_menu = s.chrome.number_menu.clone();
    let cmds_num = cmds.clone();
    let icon_pill_w = 26.0;
    let comma_w = tight_btn_w(",", 22.0, RIBBON_CTRL_H);
    let inc_dec_w = tight_btn_w(".0←", 28.0, RIBBON_CTRL_H);
    let dec_dec_w = tight_btn_w(".0→", 28.0, RIBBON_CTRL_H);
    let num_menu_w = menu_btn_w(&short_num_lbl, None, RIBBON_CTRL_H);
    let number_group_w = icon_pill_w
        + inner_gap
        + icon_pill_w
        + inner_gap
        + comma_w
        + inner_gap
        + inc_dec_w
        + inner_gap
        + dec_dec_w
        + inner_gap
        + num_menu_w;
    let number_group = RibbonGroup::custom("number", number_group_w, move |ctx, r| {
        let mut x = r.x();
        let h = r.h();
        let c1 = cmds_num.clone();
        Button::ghost("$")
            .icon(phosphor::CURRENCY_DOLLAR)
            .icon_size(15.0)
            .at(x, r.y())
            .width(icon_pill_w)
            .height(h)
            .tooltip("Currency  Ctrl+Shift+$")
            .on_click(move || push_cmd(&c1, Cmd::Format(FormatCmd::Number(2))))
            .render(ctx);
        x += icon_pill_w + inner_gap;

        let c2 = cmds_num.clone();
        Button::ghost("%")
            .icon(phosphor::PERCENT)
            .icon_size(15.0)
            .at(x, r.y())
            .width(icon_pill_w)
            .height(h)
            .tooltip("Percent  Ctrl+Shift+%")
            .on_click(move || push_cmd(&c2, Cmd::Format(FormatCmd::Number(3))))
            .render(ctx);
        x += icon_pill_w + inner_gap;

        let c3 = cmds_num.clone();
        Button::ghost(",")
            .at(x, r.y())
            .width(comma_w)
            .height(h)
            .tooltip("Comma Style (Thousands)")
            .on_click(move || push_cmd(&c3, Cmd::Format(FormatCmd::Number(9))))
            .render(ctx);
        x += comma_w + inner_gap;

        let c4 = cmds_num.clone();
        Button::ghost(".0←")
            .at(x, r.y())
            .width(inc_dec_w)
            .height(h)
            .tooltip("Increase Decimal")
            .on_click(move || push_cmd(&c4, Cmd::Format(FormatCmd::MoreDecimals)))
            .render(ctx);
        x += inc_dec_w + inner_gap;

        let c5 = cmds_num.clone();
        Button::ghost(".0→")
            .at(x, r.y())
            .width(dec_dec_w)
            .height(h)
            .tooltip("Decrease Decimal")
            .on_click(move || push_cmd(&c5, Cmd::Format(FormatCmd::FewerDecimals)))
            .render(ctx);
        x += dec_dec_w + inner_gap;

        let mut items: Vec<MenuItem> = NUMBER_FORMATS
            .iter()
            .map(|(n, code)| MenuItem::new(*n).radio(*code == cur_num_fmt))
            .collect();
        let spec_start = items.len();
        for (i, (n, code)) in SPECIAL_FORMATS.iter().enumerate() {
            let it = MenuItem::new(format!("Special: {n}")).radio(*code == cur_num_fmt);
            items.push(if i == 0 { it.separated() } else { it });
        }
        let custom_idx = items.len();
        items.push(MenuItem::new("Custom Format…").shortcut("Ctrl+1").separated());

        let cm = cmds_num.clone();
        MenuButton::new(short_num_lbl.clone(), num_menu.clone(), items, move |idx| {
            if idx < NUMBER_FORMATS.len() {
                push_cmd(&cm, Cmd::Format(FormatCmd::Number(idx)));
            } else if idx >= spec_start && idx < custom_idx {
                push_cmd(&cm, Cmd::Format(FormatCmd::Special(idx - spec_start)));
            } else if idx == custom_idx {
                push_cmd(&cm, Cmd::Format(FormatCmd::Custom));
            }
        })
        .at(x, r.y())
        .width(num_menu_w)
        .height(h)
        .tooltip("Number Format")
        .render(ctx);
    })
    .priority(84)
    .overflow_items(vec![
        RibbonOverflowItem::new("Currency", cmd_cb(&cmds, Cmd::Format(FormatCmd::Number(2)))),
        RibbonOverflowItem::new("Percent", cmd_cb(&cmds, Cmd::Format(FormatCmd::Number(3)))),
        RibbonOverflowItem::new("Custom Format…", cmd_cb(&cmds, Cmd::Format(FormatCmd::Custom)))
            .shortcut("Ctrl+1"),
    ]);

    // Group 4: Format Painter + Paste Special + Clear + More Format (all 51 Format actions).
    let paste_menu = s.chrome.paste_menu.clone();
    let clear_menu = s.chrome.clear_menu.clone();
    let more_fmt_menu = s.chrome.more_format_menu.clone();
    let cmds_tools = cmds.clone();
    let fp_w = RIBBON_CTRL_H;
    let paste_w = icon_menu_btn_w(phosphor::CLIPBOARD_TEXT, 14.0, RIBBON_CTRL_H);
    let clear_w = icon_menu_btn_w(phosphor::ERASER, 14.0, RIBBON_CTRL_H);
    let more_w = icon_menu_btn_w(phosphor::SLIDERS_HORIZONTAL, 14.0, RIBBON_CTRL_H);
    let tools_w = fp_w + inner_gap + paste_w + inner_gap + clear_w + inner_gap + more_w;
    let tools_group = RibbonGroup::custom("home_tools", tools_w, move |ctx, r| {
        let mut x = r.x();
        let h = r.h();

        // Format Painter (compact icon-only ghost button matching Write & Diagram;
        // active state uses soft accent_bg/accent_fg — NEVER Button::primary).
        let c_fp = cmds_tools.clone();
        Button::ghost("Format Painter")
            .icon(phosphor::PAINT_ROLLER)
            .icon_size(16.0)
            .at(x, r.y())
            .width(fp_w)
            .height(h)
            .active(painter_on)
            .tooltip("Format Painter")
            .on_click(move || push_cmd(&c_fp, Cmd::Data(DataCmd::FormatPainter)))
            .render(ctx);
        x += fp_w + inner_gap;

        // Paste menu
        let paste_items = vec![
            MenuItem::new("Paste Values").enabled(paste_special_ok),
            MenuItem::new("Paste Formulas").enabled(paste_special_ok),
            MenuItem::new("Paste Formats").enabled(paste_special_ok),
            MenuItem::new("Paste Transposed").enabled(paste_special_ok),
            MenuItem::new("Paste Link").enabled(paste_special_ok),
            MenuItem::new("Paste Special…")
                .shortcut("Ctrl+Alt+V")
                .enabled(paste_special_ok)
                .separated(),
        ];
        let cp = cmds_tools.clone();
        MenuButton::new("Paste", paste_menu.clone(), paste_items, move |idx| {
            let dc = match idx {
                0 => DataCmd::PasteValues,
                1 => DataCmd::PasteFormulas,
                2 => DataCmd::PasteFormats,
                3 => DataCmd::PasteTransposed,
                4 => DataCmd::PasteLink,
                _ => DataCmd::PasteSpecial,
            };
            push_cmd(&cp, Cmd::Data(dc));
        })
        .icon(phosphor::CLIPBOARD_TEXT, 14.0, None)
        .at(x, r.y())
        .width(paste_w)
        .height(h)
        .align(PopupAlign::End)
        .tooltip("Paste Options")
        .render(ctx);
        x += paste_w + inner_gap;

        // Clear menu
        let clear_items = vec![
            MenuItem::new("Clear Formats"),
            MenuItem::new("Clear All"),
            MenuItem::new("Clear Comments"),
        ];
        let cc = cmds_tools.clone();
        MenuButton::new("Clear", clear_menu.clone(), clear_items, move |idx| {
            let dc = match idx {
                0 => DataCmd::ClearFormats,
                1 => DataCmd::ClearAll,
                _ => DataCmd::ClearComments,
            };
            push_cmd(&cc, Cmd::Data(dc));
        })
        .icon(phosphor::ERASER, 14.0, None)
        .at(x, r.y())
        .width(clear_w)
        .height(h)
        .align(PopupAlign::End)
        .tooltip("Clear")
        .render(ctx);
        x += clear_w + inner_gap;

        // All Format & Cell Styles menu (keeps all 51 Format actions 1 click away).
        let (fmt_items, fmt_cmds): (Vec<_>, Vec<_>) = all_format_menu.clone().into_iter().unzip();
        let cf = cmds_tools.clone();
        MenuButton::new("More Formatting", more_fmt_menu.clone(), fmt_items, move |i| {
            if let Some(Some(fc)) = fmt_cmds.get(i) {
                push_cmd(&cf, Cmd::Format(*fc));
            }
        })
        .icon(phosphor::SLIDERS_HORIZONTAL, 14.0, None)
        .at(x, r.y())
        .width(more_w)
        .height(h)
        .max_height((win_h - 120.0).max(200.0))
        .align(PopupAlign::End)
        .tooltip("All Format & Cell Styles")
        .render(ctx);
    })
    .priority(86)
    .overflow_items(vec![
        RibbonOverflowItem::new("Format Painter", cmd_cb(&cmds, Cmd::Data(DataCmd::FormatPainter))),
        RibbonOverflowItem::new("Paste Special…", cmd_cb(&cmds, Cmd::Data(DataCmd::PasteSpecial)))
            .shortcut("Ctrl+Alt+V"),
        RibbonOverflowItem::new("Clear Formats", cmd_cb(&cmds, Cmd::Data(DataCmd::ClearFormats))),
        RibbonOverflowItem::new("Clear All", cmd_cb(&cmds, Cmd::Data(DataCmd::ClearAll))),
    ]);

    RibbonTab::new(
        "Format",
        vec![font_group, align_group, number_group, tools_group],
    )
}

fn build_insert_tab(s: &Sheets, in_pivot: bool) -> RibbonTab {
    let cmds = s.cmds.clone();

    // Group 1: Visual Chart Type Gallery (PanelButton + VisualPickerGrid with vector mini-charts).
    let chart_pop = s.chrome.chart_gallery.clone();
    let chart_cur = s.chrome.chart_cursor.clone();
    let cmds_ch = cmds.clone();
    let chart_btn_w = panel_btn_w("Chart", Some(phosphor::CHART_BAR), RIBBON_CTRL_H);
    let chart_grid_sz = picker_grid_size(CHART_GALLERY.len(), 4, Size::new(66.0, 50.0), true);
    let chart_pop_sz = Size::new(
        chart_grid_sz.w + 2.0 * PANEL_PADDING,
        chart_grid_sz.h + 2.0 * PANEL_PADDING,
    );
    let chart_group = RibbonGroup::custom("insert_chart", chart_btn_w, move |ctx, r| {
        let pop_close = chart_pop.clone();
        let cur = chart_cur.clone();
        let cb = cmds_ch.clone();
        PanelButton::new(
            "Chart",
            chart_pop.clone(),
            chart_pop_sz,
            move |ctx, pr| {
                render_chart_gallery_grid(ctx, pr.x(), pr.y(), None, cur.clone(), {
                    let cb = cb.clone();
                    let pc = pop_close.clone();
                    move |kind| {
                        pc.set(MenuState::default());
                        push_cmd(&cb, Cmd::Data(DataCmd::Chart(kind)));
                    }
                });
            },
        )
        .lead(phosphor::CHART_BAR)
        .at(r.x(), r.y())
        .width(chart_btn_w)
        .height(r.h())
        .align(PopupAlign::Start)
        .tooltip("Insert Chart (Visual Gallery)")
        .render(ctx);
    })
    .priority(100)
    .overflow_items(vec![
        RibbonOverflowItem::new("Column Chart", cmd_cb(&cmds, Cmd::Data(DataCmd::Chart(ChartKind::Column)))),
        RibbonOverflowItem::new("Line Chart", cmd_cb(&cmds, Cmd::Data(DataCmd::Chart(ChartKind::Line)))),
        RibbonOverflowItem::new("Pie Chart", cmd_cb(&cmds, Cmd::Data(DataCmd::Chart(ChartKind::Pie)))),
    ]);

    // Group 2: Tables & PivotTable.
    let tables_group = RibbonGroup::controls(
        "insert_tables",
        vec![
            RibbonControl::icon_label(
                "Pivot Table",
                phosphor::TABLE,
                "Insert Pivot Table",
                cmd_cb(&cmds, Cmd::Data(DataCmd::InsertPivot)),
            ),
            RibbonControl::icon_label(
                "Table",
                phosphor::GRID_NINE,
                "Format as Table  Ctrl+T",
                cmd_cb(&cmds, Cmd::Data(DataCmd::FormatAsTable)),
            )
            .shortcut("Ctrl+T"),
            RibbonControl::icon(
                "Pivot Fields",
                phosphor::SLIDERS_HORIZONTAL,
                "Pivot Table Fields…",
                cmd_cb(&cmds, Cmd::Data(DataCmd::PivotFields)),
            )
            .enabled(in_pivot),
        ],
    )
    .priority(95);

    // Group 3: Visual Sparklines + Image/Shape/Checkbox/Symbol.
    let spark_pop = s.chrome.spark_popover.clone();
    let spark_cur = s.chrome.spark_cursor.clone();
    let cmds_vis = cmds.clone();
    let spark_btn_w = panel_btn_w("Sparklines", Some(phosphor::CHART_LINE), RIBBON_CTRL_H);
    let spark_grid_sz = picker_grid_size(3, 3, Size::new(64.0, 48.0), true);
    let spark_pop_sz = Size::new(
        spark_grid_sz.w + 2.0 * PANEL_PADDING,
        spark_grid_sz.h + 2.0 * PANEL_PADDING + 30.0,
    );
    let visuals_w = spark_btn_w + 4.0 * (space::XXS + RIBBON_CTRL_H);
    let visuals_group = RibbonGroup::custom("insert_visuals", visuals_w, move |ctx, r| {
        let mut x = r.x();
        let h = r.h();

        // Sparklines Visual Presets Popover
        let sp_close = spark_pop.clone();
        let sp_cur = spark_cur.clone();
        let c_sp = cmds_vis.clone();
        let c_sp_bar = cmds_vis.clone();
        let sp_bar_close = spark_pop.clone();
        PanelButton::new(
            "Sparklines",
            spark_pop.clone(),
            spark_pop_sz,
            move |ctx, pr| {
                let cards = vec![
                    PickerCard::new().caption("Line").tooltip("Insert Line Sparkline"),
                    PickerCard::new().caption("Column").tooltip("Insert Column Sparkline"),
                    PickerCard::new().caption("Win/Loss").tooltip("Insert Win/Loss Sparkline"),
                ];
                let c_pick = c_sp.clone();
                let pc = sp_close.clone();
                VisualPickerGrid::new(cards, 3, Size::new(64.0, 48.0), |ctx, cr, idx| {
                    draw_sparkline_thumb(ctx, cr, idx);
                })
                .at(pr.x(), pr.y())
                .gap(space::XXS)
                .cursor(sp_cur.clone())
                .on_select(move |idx| {
                    pc.set(MenuState::default());
                    push_cmd(&c_pick, Cmd::SparkPreset(idx as u8));
                })
                .render(ctx);

                let cb = c_sp_bar.clone();
                let pb = sp_bar_close.clone();
                Button::ghost("Sparklines Options…")
                    .at(pr.x(), pr.y() + spark_grid_sz.h + 6.0)
                    .width(pr.w())
                    .height(24.0)
                    .on_click(move || {
                        pb.set(MenuState::default());
                        push_cmd(&cb, Cmd::Data(DataCmd::Sparklines));
                    })
                    .render(ctx);
            },
        )
        .lead(phosphor::CHART_LINE)
        .at(x, r.y())
        .width(spark_btn_w)
        .height(h)
        .align(PopupAlign::Start)
        .tooltip("Insert Sparklines")
        .render(ctx);
        x += spark_btn_w + space::XXS;

        for (lbl, ic, tip, dc) in [
            ("Image", phosphor::IMAGE, "Camera / Picture…", DataCmd::Camera),
            ("Shape", phosphor::SHAPES, "Insert Shape…", DataCmd::Shapes),
            ("Checkbox", phosphor::CHECK_SQUARE, "Insert Checkbox", DataCmd::Checkbox),
            ("Symbol", phosphor::TEXT_AA, "Insert Symbol…", DataCmd::InsertSymbol),
        ] {
            let cb = cmds_vis.clone();
            Button::ghost(lbl)
                .icon(ic)
                .icon_size(16.0)
                .at(x, r.y())
                .width(h)
                .height(h)
                .tooltip(tip)
                .on_click(move || push_cmd(&cb, Cmd::Data(dc)))
                .render(ctx);
            x += h + space::XXS;
        }
    })
    .priority(90)
    .overflow_items(vec![
        RibbonOverflowItem::new("Sparklines…", cmd_cb(&cmds, Cmd::Data(DataCmd::Sparklines))),
        RibbonOverflowItem::new("Insert Shape…", cmd_cb(&cmds, Cmd::Data(DataCmd::Shapes))),
        RibbonOverflowItem::new("Insert Checkbox", cmd_cb(&cmds, Cmd::Data(DataCmd::Checkbox))),
    ]);

    // Group 4: Hyperlink & Comments.
    let links_group = RibbonGroup::controls(
        "insert_links",
        vec![
            RibbonControl::icon_label(
                "Link",
                phosphor::LINK,
                "Insert Hyperlink  Ctrl+K",
                cmd_cb(&cmds, Cmd::Data(DataCmd::Link)),
            )
            .shortcut("Ctrl+K"),
            RibbonControl::icon_label(
                "Comment",
                phosphor::CHAT_TEXT,
                "Insert Comment  Shift+F2",
                cmd_cb(&cmds, Cmd::Data(DataCmd::Comment)),
            )
            .shortcut("Shift+F2"),
            RibbonControl::icon(
                "New Thread",
                phosphor::NOTE_PENCIL,
                "New Comment Thread…",
                cmd_cb(&cmds, Cmd::Data(DataCmd::NewThread)),
            ),
        ],
    )
    .priority(85);

    // Group 5: Insert & Delete Rows / Columns / Cells.
    let cells_menu = s.chrome.cells_menu.clone();
    let cmds_rc = cmds.clone();
    let cells_w = menu_btn_w("Cells", None, RIBBON_CTRL_H);
    let rows_cols_w = 2.0 * (RIBBON_CTRL_H + space::XXS) + cells_w;
    let rows_cols_group = RibbonGroup::custom("insert_cells", rows_cols_w, move |ctx, r| {
        let mut x = r.x();
        let h = r.h();
        for (lbl, ic, tip, dc) in [
            ("Insert Rows", phosphor::ROWS, "Insert Rows Above", DataCmd::InsertRows),
            ("Insert Columns", phosphor::COLUMNS, "Insert Columns Left", DataCmd::InsertCols),
        ] {
            let cb = cmds_rc.clone();
            Button::ghost(lbl)
                .icon(ic)
                .icon_size(16.0)
                .at(x, r.y())
                .width(h)
                .height(h)
                .tooltip(tip)
                .on_click(move || push_cmd(&cb, Cmd::Data(dc)))
                .render(ctx);
            x += h + space::XXS;
        }
        let items = vec![
            MenuItem::new("Insert Rows Above"),
            MenuItem::new("Insert Columns Left"),
            MenuItem::new("Insert Cells, Shift Down").shortcut("Ctrl+Shift++"),
            MenuItem::new("Insert Cells, Shift Right"),
            MenuItem::new("Delete Rows").separated(),
            MenuItem::new("Delete Columns"),
            MenuItem::new("Delete Cells, Shift Up").shortcut("Ctrl+-"),
            MenuItem::new("Delete Cells, Shift Left"),
        ];
        let cm = cmds_rc.clone();
        MenuButton::new("Cells", cells_menu.clone(), items, move |idx| {
            let dc = match idx {
                0 => DataCmd::InsertRows,
                1 => DataCmd::InsertCols,
                2 => DataCmd::InsertCellsDown,
                3 => DataCmd::InsertCellsRight,
                4 => DataCmd::DeleteRows,
                5 => DataCmd::DeleteCols,
                6 => DataCmd::DeleteCellsUp,
                _ => DataCmd::DeleteCellsLeft,
            };
            push_cmd(&cm, Cmd::Data(dc));
        })
        .at(x, r.y())
        .width(cells_w)
        .height(h)
        .tooltip("Insert / Delete Rows, Columns & Cells")
        .render(ctx);
    })
    .priority(80)
    .overflow_items(vec![
        RibbonOverflowItem::new("Insert Rows", cmd_cb(&cmds, Cmd::Data(DataCmd::InsertRows))),
        RibbonOverflowItem::new("Insert Columns", cmd_cb(&cmds, Cmd::Data(DataCmd::InsertCols))),
        RibbonOverflowItem::new("Delete Rows", cmd_cb(&cmds, Cmd::Data(DataCmd::DeleteRows))),
        RibbonOverflowItem::new("Delete Columns", cmd_cb(&cmds, Cmd::Data(DataCmd::DeleteCols))),
    ]);

    RibbonTab::new(
        "Insert",
        vec![chart_group, tables_group, visuals_group, links_group, rows_cols_group],
    )
}

fn build_formulas_tab(s: &Sheets, show_formulas: bool, manual_calc: bool) -> RibbonTab {
    let cmds = s.cmds.clone();

    // Group 1: Σ AutoSum SplitButton (SUM / AVERAGE / COUNT / MIN / MAX) + fx Insert Function.
    let autosum_menu = s.chrome.autosum_menu.clone();
    let cmds_fn = cmds.clone();
    let as_w = split_btn_w("AutoSum", phosphor::SIGMA, true, RIBBON_CTRL_H);
    let fn_w = btn_w("Function", Some(phosphor::FUNCTION), RIBBON_CTRL_H);
    let autosum_group_w = as_w + space::XXS + fn_w;
    let autosum_group = RibbonGroup::custom("formulas_lib", autosum_group_w, move |ctx, r| {
        let mut x = r.x();
        let h = r.h();
        let items = vec![
            MenuItem::new("Sum").shortcut("Alt+="),
            MenuItem::new("Average"),
            MenuItem::new("Count Numbers"),
            MenuItem::new("Min"),
            MenuItem::new("Max"),
        ];
        let c1 = cmds_fn.clone();
        let c2 = cmds_fn.clone();
        SplitButton::menu(
            "AutoSum",
            autosum_menu.clone(),
            items,
            move || push_cmd(&c1, Cmd::Data(DataCmd::AutoSum)),
            move |idx| push_cmd(&c2, Cmd::AutoAgg(idx as u8)),
        )
        .icon(phosphor::SIGMA)
        .show_label(true)
        .at(x, r.y())
        .width(as_w)
        .height(h)
        .icon_size(16.0)
        .tooltip("AutoSum  Alt+=")
        .render(ctx);
        x += as_w + space::XXS;

        let c3 = cmds_fn.clone();
        Button::ghost("Function")
            .lead(phosphor::FUNCTION)
            .icon_size(16.0)
            .at(x, r.y())
            .width(fn_w)
            .height(h)
            .tooltip("Insert Function  Shift+F3")
            .on_click(move || push_cmd(&c3, Cmd::Data(DataCmd::InsertFunction)))
            .render(ctx);
    })
    .priority(100)
    .overflow_items(vec![
        RibbonOverflowItem::new("AutoSum", cmd_cb(&cmds, Cmd::Data(DataCmd::AutoSum)))
            .shortcut("Alt+="),
        RibbonOverflowItem::new("Insert Function…", cmd_cb(&cmds, Cmd::Data(DataCmd::InsertFunction)))
            .shortcut("Shift+F3"),
    ]);

    // Group 2: Defined Names.
    let names_group = RibbonGroup::controls(
        "formulas_names",
        vec![
            RibbonControl::icon_label(
                "Name Manager",
                phosphor::BOOKMARK_SIMPLE,
                "Name Manager  Ctrl+F3",
                cmd_cb(&cmds, Cmd::Data(DataCmd::NameManager)),
            )
            .shortcut("Ctrl+F3"),
            RibbonControl::icon(
                "Define Name",
                phosphor::PLUS,
                "Define Name…",
                cmd_cb(&cmds, Cmd::Data(DataCmd::DefineName)),
            ),
            RibbonControl::icon(
                "Paste Name",
                phosphor::CLIPBOARD_TEXT,
                "Paste Name…  F3",
                cmd_cb(&cmds, Cmd::Data(DataCmd::PasteName)),
            )
            .shortcut("F3"),
        ],
    )
    .priority(90);

    // Group 3: Formula Auditing (Trace Precedents/Dependents, Remove Arrows, Show Formulas, Audit menu).
    let audit_menu = s.chrome.audit_menu.clone();
    let cmds_au = cmds.clone();
    let audit_btn_w = menu_btn_w("Audit", None, RIBBON_CTRL_H);
    let audit_group_w = 4.0 * (RIBBON_CTRL_H + space::XXS) + audit_btn_w;
    let audit_group = RibbonGroup::custom("formulas_audit", audit_group_w, move |ctx, r| {
        let mut x = r.x();
        let h = r.h();
        for (lbl, ic, tip, active, dc) in [
            ("Trace Precedents", phosphor::ARROW_LEFT, "Trace Precedents", false, DataCmd::TracePrecedents),
            ("Trace Dependents", phosphor::ARROW_RIGHT, "Trace Dependents", false, DataCmd::TraceDependents),
            ("Remove Arrows", phosphor::ERASER, "Remove Trace Arrows", false, DataCmd::RemoveArrows),
            ("Show Formulas", phosphor::CODE, "Show Formulas  Ctrl+`", show_formulas, DataCmd::ShowFormulas),
        ] {
            let cb = cmds_au.clone();
            Button::ghost(lbl)
                .icon(ic)
                .icon_size(16.0)
                .at(x, r.y())
                .width(h)
                .height(h)
                .active(active)
                .tooltip(tip)
                .on_click(move || push_cmd(&cb, Cmd::Data(dc)))
                .render(ctx);
            x += h + space::XXS;
        }
        let items = vec![
            MenuItem::new("Error Checking"),
            MenuItem::new("Trace Error"),
            MenuItem::new("Evaluate Formula…"),
            MenuItem::new("Go to Precedents").shortcut("Ctrl+[").separated(),
            MenuItem::new("Go to Dependents").shortcut("Ctrl+]"),
            MenuItem::new("Create Names from Selection…").shortcut("Ctrl+Shift+F3").separated(),
            MenuItem::new("Apply Names"),
        ];
        let cm = cmds_au.clone();
        MenuButton::new("Audit", audit_menu.clone(), items, move |idx| {
            let dc = match idx {
                0 => DataCmd::ErrorChecking,
                1 => DataCmd::TraceError,
                2 => DataCmd::EvaluateFormula,
                3 => DataCmd::Precedents,
                4 => DataCmd::Dependents,
                5 => DataCmd::CreateNames,
                _ => DataCmd::ApplyNames,
            };
            push_cmd(&cm, Cmd::Data(dc));
        })
        .at(x, r.y())
        .width(audit_btn_w)
        .height(h)
        .tooltip("Formula Auditing & Names")
        .render(ctx);
    })
    .priority(85)
    .overflow_items(vec![
        RibbonOverflowItem::new("Trace Precedents", cmd_cb(&cmds, Cmd::Data(DataCmd::TracePrecedents))),
        RibbonOverflowItem::new("Trace Dependents", cmd_cb(&cmds, Cmd::Data(DataCmd::TraceDependents))),
        RibbonOverflowItem::new("Show Formulas", cmd_cb(&cmds, Cmd::Data(DataCmd::ShowFormulas)))
            .shortcut("Ctrl+`"),
    ]);

    // Group 4: Watch Window & Calculation.
    let calc_menu = s.chrome.calc_menu.clone();
    let cmds_calc = cmds.clone();
    let watch_w = btn_w("Watch", Some(phosphor::EYE), RIBBON_CTRL_H);
    let calc_btn_w = menu_btn_w("Calculation", None, RIBBON_CTRL_H);
    let calc_group_w = watch_w + space::XXS + 2.0 * (RIBBON_CTRL_H + space::XXS) + calc_btn_w;
    let calc_group = RibbonGroup::custom("formulas_calc", calc_group_w, move |ctx, r| {
        let mut x = r.x();
        let h = r.h();
        let cw = cmds_calc.clone();
        Button::ghost("Watch")
            .lead(phosphor::EYE)
            .icon_size(16.0)
            .at(x, r.y())
            .width(watch_w)
            .height(h)
            .tooltip("Watch Window…")
            .on_click(move || push_cmd(&cw, Cmd::Data(DataCmd::WatchWindow)))
            .render(ctx);
        x += watch_w + space::XXS;

        let ca = cmds_calc.clone();
        Button::ghost("Add Watch")
            .icon(phosphor::PLUS)
            .icon_size(16.0)
            .at(x, r.y())
            .width(h)
            .height(h)
            .tooltip("Add Selection to Watch Window")
            .on_click(move || push_cmd(&ca, Cmd::Data(DataCmd::AddWatch)))
            .render(ctx);
        x += h + space::XXS;

        let cr = cmds_calc.clone();
        Button::ghost("Recalc")
            .icon(phosphor::ARROW_CLOCKWISE)
            .icon_size(16.0)
            .at(x, r.y())
            .width(h)
            .height(h)
            .tooltip("Calculate Now  F9")
            .on_click(move || push_cmd(&cr, Cmd::Data(DataCmd::CalculateNow)))
            .render(ctx);
        x += h + space::XXS;

        let items = vec![
            MenuItem::new("Calculate Now").shortcut("F9"),
            MenuItem::new("Calculate Sheet").shortcut("Shift+F9"),
            MenuItem::new("Manual Calculation").checked(manual_calc).separated(),
            MenuItem::new("Iterative Calculation…"),
            MenuItem::new("1904 Date System"),
        ];
        let cm = cmds_calc.clone();
        MenuButton::new("Calculation", calc_menu.clone(), items, move |idx| {
            let dc = match idx {
                0 => DataCmd::CalculateNow,
                1 => DataCmd::CalculateSheet,
                2 => DataCmd::ManualCalc,
                3 => DataCmd::Iteration,
                _ => DataCmd::DateSystem1904,
            };
            push_cmd(&cm, Cmd::Data(dc));
        })
        .at(x, r.y())
        .width(calc_btn_w)
        .height(h)
        .align(PopupAlign::End)
        .tooltip("Calculation Options")
        .render(ctx);
    })
    .priority(80)
    .overflow_items(vec![
        RibbonOverflowItem::new("Watch Window…", cmd_cb(&cmds, Cmd::Data(DataCmd::WatchWindow))),
        RibbonOverflowItem::new("Calculate Now", cmd_cb(&cmds, Cmd::Data(DataCmd::CalculateNow)))
            .shortcut("F9"),
    ]);

    RibbonTab::new(
        "Calc",
        vec![autosum_group, names_group, audit_group, calc_group],
    )
}

fn build_data_tab(s: &Sheets, has_filter: bool) -> RibbonTab {
    let cmds = s.cmds.clone();

    // Group 1: Sort A→Z / Z→A / Custom Sort + Filter funnel toggle + Filter Tools.
    let filt_menu = s.chrome.filter_tools_menu.clone();
    let cmds_sf = cmds.clone();
    let filt_w = btn_w("Filter", Some(phosphor::FUNNEL), RIBBON_CTRL_H);
    let caret_w = icon_menu_btn_w(phosphor::CARET_DOWN, 14.0, RIBBON_CTRL_H);
    let sf_group_w = 3.0 * (RIBBON_CTRL_H + space::XXS) + filt_w + space::XXS + caret_w;
    let sort_filter_group = RibbonGroup::custom("data_sort_filter", sf_group_w, move |ctx, r| {
        let mut x = r.x();
        let h = r.h();
        for (lbl, ic, tip, active, dc) in [
            ("Sort A→Z", phosphor::SORT_ASCENDING, "Sort A to Z", false, DataCmd::SortAsc),
            ("Sort Z→A", phosphor::SORT_DESCENDING, "Sort Z to A", false, DataCmd::SortDesc),
            ("Custom Sort", phosphor::SLIDERS_HORIZONTAL, "Custom Sort…", false, DataCmd::CustomSort),
        ] {
            let cb = cmds_sf.clone();
            Button::ghost(lbl)
                .icon(ic)
                .icon_size(16.0)
                .at(x, r.y())
                .width(h)
                .height(h)
                .active(active)
                .tooltip(tip)
                .on_click(move || push_cmd(&cb, Cmd::Data(dc)))
                .render(ctx);
            x += h + space::XXS;
        }

        let cf = cmds_sf.clone();
        Button::ghost("Filter")
            .lead(phosphor::FUNNEL)
            .icon_size(16.0)
            .at(x, r.y())
            .width(filt_w)
            .height(h)
            .active(has_filter)
            .tooltip("Filter  Ctrl+Shift+L")
            .on_click(move || push_cmd(&cf, Cmd::Data(DataCmd::Filter)))
            .render(ctx);
        x += filt_w + space::XXS;

        let items = vec![
            MenuItem::new("Reapply Filter"),
            MenuItem::new("Show All Rows"),
            MenuItem::new("Choose Values…"),
            MenuItem::new("Show Only Cursor Value").separated(),
            MenuItem::new("Hide Cursor Value"),
            MenuItem::new("Clear Column Filter"),
            MenuItem::new("Advanced Filter…").separated(),
            MenuItem::new("Sort Left to Right…"),
        ];
        let cm = cmds_sf.clone();
        MenuButton::new("Filter", filt_menu.clone(), items, move |idx| {
            let dc = match idx {
                0 => DataCmd::ReapplyFilter,
                1 => DataCmd::ShowAll,
                2 => DataCmd::ChooseValues,
                3 => DataCmd::KeepValue,
                4 => DataCmd::HideValue,
                5 => DataCmd::ClearColumn,
                6 => DataCmd::AdvancedFilter,
                _ => DataCmd::SortLeftToRight,
            };
            push_cmd(&cm, Cmd::Data(dc));
        })
        .icon(phosphor::CARET_DOWN, 14.0, None)
        .at(x, r.y())
        .width(caret_w)
        .height(h)
        .tooltip("Filter & Sort Options")
        .render(ctx);
    })
    .priority(100)
    .overflow_items(vec![
        RibbonOverflowItem::new("Sort A to Z", cmd_cb(&cmds, Cmd::Data(DataCmd::SortAsc))),
        RibbonOverflowItem::new("Sort Z to A", cmd_cb(&cmds, Cmd::Data(DataCmd::SortDesc))),
        RibbonOverflowItem::new("Filter", cmd_cb(&cmds, Cmd::Data(DataCmd::Filter)))
            .shortcut("Ctrl+Shift+L"),
    ]);

    // Group 2: Remove Duplicates, Text to Columns, Data Validation, Flash Fill, Fill Tools.
    let dedup_menu = s.chrome.dedup_menu.clone();
    let ttc_menu = s.chrome.ttc_menu.clone();
    let valid_menu = s.chrome.valid_menu.clone();
    let fill_tools_menu = s.chrome.fill_tools_menu.clone();
    let cmds_dt = cmds.clone();
    let dedup_w = split_btn_w("Remove Duplicates", phosphor::TRASH_SIMPLE, false, RIBBON_CTRL_H);
    let ttc_w = split_btn_w("Text to Columns", phosphor::TEXT_COLUMNS, false, RIBBON_CTRL_H);
    let valid_w = split_btn_w("Data Validation", phosphor::CHECK_SQUARE, false, RIBBON_CTRL_H);
    let fill_w = menu_btn_w("Fill", None, RIBBON_CTRL_H);
    let dt_group_w = dedup_w
        + space::XXS
        + ttc_w
        + space::XXS
        + valid_w
        + space::XXS
        + RIBBON_CTRL_H
        + space::XXS
        + fill_w;
    let data_tools_group = RibbonGroup::custom("data_tools", dt_group_w, move |ctx, r| {
        let mut x = r.x();
        let h = r.h();

        let cd1 = cmds_dt.clone();
        let cd2 = cmds_dt.clone();
        SplitButton::menu(
            "Remove Duplicates",
            dedup_menu.clone(),
            vec![
                MenuItem::new("Remove Duplicates"),
                MenuItem::new("Remove Duplicates by…"),
            ],
            move || push_cmd(&cd1, Cmd::Data(DataCmd::RemoveDuplicates)),
            move |i| {
                push_cmd(
                    &cd2,
                    Cmd::Data(if i == 0 {
                        DataCmd::RemoveDuplicates
                    } else {
                        DataCmd::RemoveDuplicatesBy
                    }),
                )
            },
        )
        .icon(phosphor::TRASH_SIMPLE)
        .at(x, r.y())
        .width(dedup_w)
        .height(h)
        .icon_size(16.0)
        .tooltip("Remove Duplicates")
        .render(ctx);
        x += dedup_w + space::XXS;

        let ct1 = cmds_dt.clone();
        let ct2 = cmds_dt.clone();
        SplitButton::menu(
            "Text to Columns",
            ttc_menu.clone(),
            vec![
                MenuItem::new("Text to Columns"),
                MenuItem::new("Text to Columns at…"),
            ],
            move || push_cmd(&ct1, Cmd::Data(DataCmd::TextToColumns)),
            move |i| {
                push_cmd(
                    &ct2,
                    Cmd::Data(if i == 0 {
                        DataCmd::TextToColumns
                    } else {
                        DataCmd::TextToColumnsAt
                    }),
                )
            },
        )
        .icon(phosphor::TEXT_COLUMNS)
        .at(x, r.y())
        .width(ttc_w)
        .height(h)
        .icon_size(16.0)
        .tooltip("Text to Columns")
        .render(ctx);
        x += ttc_w + space::XXS;

        let cv1 = cmds_dt.clone();
        let cv2 = cmds_dt.clone();
        SplitButton::menu(
            "Data Validation",
            valid_menu.clone(),
            vec![
                MenuItem::new("Data Validation…"),
                MenuItem::new("Circle Invalid Data"),
                MenuItem::new("Clear Validation").separated(),
            ],
            move || push_cmd(&cv1, Cmd::Data(DataCmd::Validation)),
            move |i| {
                let dc = match i {
                    0 => DataCmd::Validation,
                    1 => DataCmd::CircleInvalid,
                    _ => DataCmd::ClearValidation,
                };
                push_cmd(&cv2, Cmd::Data(dc));
            },
        )
        .icon(phosphor::CHECK_SQUARE)
        .at(x, r.y())
        .width(valid_w)
        .height(h)
        .icon_size(16.0)
        .tooltip("Data Validation")
        .render(ctx);
        x += valid_w + space::XXS;

        let cff = cmds_dt.clone();
        Button::ghost("Flash Fill")
            .icon(phosphor::LIGHTNING)
            .icon_size(16.0)
            .at(x, r.y())
            .width(h)
            .height(h)
            .tooltip("Flash Fill  Ctrl+E")
            .on_click(move || push_cmd(&cff, Cmd::Data(DataCmd::FlashFill)))
            .render(ctx);
        x += h + space::XXS;

        let fill_items = vec![
            MenuItem::new("Fill Down").shortcut("Ctrl+D"),
            MenuItem::new("Fill Right").shortcut("Ctrl+R"),
            MenuItem::new("Fill Up"),
            MenuItem::new("Fill Left"),
            MenuItem::new("Series…").separated(),
            MenuItem::new("Justify"),
            MenuItem::new("Across Worksheets…"),
            MenuItem::new("Custom Lists…").separated(),
        ];
        let cft = cmds_dt.clone();
        MenuButton::new("Fill", fill_tools_menu.clone(), fill_items, move |i| {
            let dc = match i {
                0 => DataCmd::FillDown,
                1 => DataCmd::FillRight,
                2 => DataCmd::FillUp,
                3 => DataCmd::FillLeft,
                4 => DataCmd::Series,
                5 => DataCmd::Justify,
                6 => DataCmd::FillAcross,
                _ => DataCmd::CustomLists,
            };
            push_cmd(&cft, Cmd::Data(dc));
        })
        .at(x, r.y())
        .width(fill_w)
        .height(h)
        .tooltip("Fill & Series")
        .render(ctx);
    })
    .priority(95)
    .overflow_items(vec![
        RibbonOverflowItem::new("Remove Duplicates", cmd_cb(&cmds, Cmd::Data(DataCmd::RemoveDuplicates))),
        RibbonOverflowItem::new("Text to Columns", cmd_cb(&cmds, Cmd::Data(DataCmd::TextToColumns))),
        RibbonOverflowItem::new("Data Validation…", cmd_cb(&cmds, Cmd::Data(DataCmd::Validation))),
    ]);

    // Group 3: Conditional Formatting Visual Menu (Color Scales / Data Bars / Icon Sets / Rules).
    let cond_pop = s.chrome.cond_popover.clone();
    let cond_cur = s.chrome.cond_cursor.clone();
    let cmds_cf = cmds.clone();
    let cond_btn_w = panel_btn_w("Cond. Format", Some(phosphor::SWATCHES), RIBBON_CTRL_H);
    let cond_grid_sz = picker_grid_size(6, 3, Size::new(70.0, 56.0), true);
    let cond_pop_sz = Size::new(
        cond_grid_sz.w + 2.0 * PANEL_PADDING,
        cond_grid_sz.h + 2.0 * PANEL_PADDING + 30.0,
    );
    let cond_group = RibbonGroup::custom("data_condfmt", cond_btn_w, move |ctx, r| {
        let pc = cond_pop.clone();
        let cur = cond_cur.clone();
        let c_pre = cmds_cf.clone();
        let c_mgr = cmds_cf.clone();
        let pc_mgr = cond_pop.clone();
        PanelButton::new(
            "Cond. Format",
            cond_pop.clone(),
            cond_pop_sz,
            move |ctx, pr| {
                let cards = vec![
                    PickerCard::new().caption("G-Y-R").tooltip("Green-Yellow-Red Color Scale"),
                    PickerCard::new().caption("R-W-B").tooltip("Red-White-Blue Color Scale"),
                    PickerCard::new().caption("Blue Bar").tooltip("Blue Data Bar"),
                    PickerCard::new().caption("Green Bar").tooltip("Green Data Bar"),
                    PickerCard::new().caption("3 Arrows").tooltip("3 Arrows Icon Set"),
                    PickerCard::new().caption("Lights").tooltip("3 Traffic Lights Icon Set"),
                ];
                let cp = c_pre.clone();
                let pop = pc.clone();
                VisualPickerGrid::new(cards, 3, Size::new(70.0, 56.0), |ctx, cr, idx| {
                    draw_condfmt_thumb(ctx, cr, idx);
                })
                .at(pr.x(), pr.y())
                .gap(space::XXS)
                .cursor(cur.clone())
                .on_select(move |idx| {
                    pop.set(MenuState::default());
                    let (kind, choice) = match idx {
                        0 => (8, 1), // Green-Yellow-Red scale
                        1 => (8, 4), // Red-White-Blue scale
                        2 => (9, 0), // Blue data bar
                        3 => (9, 1), // Green data bar
                        4 => (10, 0), // 3 Arrows
                        _ => (10, 3), // 3 Traffic Lights
                    };
                    push_cmd(&cp, Cmd::CondPreset(kind, choice));
                })
                .render(ctx);

                let cm = c_mgr.clone();
                let pm = pc_mgr.clone();
                Button::ghost("Manage Rules…")
                    .at(pr.x(), pr.y() + cond_grid_sz.h + 6.0)
                    .width(pr.w())
                    .height(24.0)
                    .on_click(move || {
                        pm.set(MenuState::default());
                        push_cmd(&cm, Cmd::Data(DataCmd::CondFormats));
                    })
                    .render(ctx);
            },
        )
        .lead(phosphor::SWATCHES)
        .at(r.x(), r.y())
        .width(cond_btn_w)
        .height(r.h())
        .align(PopupAlign::Start)
        .tooltip("Conditional Formatting (Color Scales, Data Bars, Icon Sets)")
        .render(ctx);
    })
    .priority(90)
    .overflow_items(vec![RibbonOverflowItem::new(
        "Conditional Formatting…",
        cmd_cb(&cmds, Cmd::Data(DataCmd::CondFormats)),
    )]);

    // Group 4: What-If / Goal Seek / Analysis.
    let whatif_menu = s.chrome.whatif_menu.clone();
    let cmds_wi = cmds.clone();
    let gs_w = btn_w("Goal Seek", Some(phosphor::MAGIC_WAND), RIBBON_CTRL_H);
    let wi_w = menu_btn_w("What-If", None, RIBBON_CTRL_H);
    let whatif_w = gs_w + space::XXS + wi_w;
    let whatif_group = RibbonGroup::custom("data_whatif", whatif_w, move |ctx, r| {
        let mut x = r.x();
        let h = r.h();
        let cg = cmds_wi.clone();
        Button::ghost("Goal Seek")
            .lead(phosphor::MAGIC_WAND)
            .icon_size(16.0)
            .at(x, r.y())
            .width(gs_w)
            .height(h)
            .tooltip("Goal Seek…")
            .on_click(move || push_cmd(&cg, Cmd::Data(DataCmd::GoalSeek)))
            .render(ctx);
        x += gs_w + space::XXS;

        let items = vec![
            MenuItem::new("Goal Seek…"),
            MenuItem::new("Scenario Manager…"),
            MenuItem::new("Data Table…"),
            MenuItem::new("Solver…").separated(),
            MenuItem::new("Data Analysis…"),
            MenuItem::new("Forecast Sheet…"),
            MenuItem::new("Consolidate…").separated(),
            MenuItem::new("Subtotal…"),
            MenuItem::new("Quick Totals…"),
            MenuItem::new("Quick Analysis…"),
            MenuItem::new("Data Form…"),
        ];
        let cm = cmds_wi.clone();
        MenuButton::new("What-If", whatif_menu.clone(), items, move |i| {
            let dc = match i {
                0 => DataCmd::GoalSeek,
                1 => DataCmd::Scenarios,
                2 => DataCmd::DataTable,
                3 => DataCmd::Solver,
                4 => DataCmd::DataAnalysis,
                5 => DataCmd::ForecastSheet,
                6 => DataCmd::Consolidate,
                7 => DataCmd::Subtotal,
                8 => DataCmd::QuickTotals,
                9 => DataCmd::QuickAnalysis,
                _ => DataCmd::DataForm,
            };
            push_cmd(&cm, Cmd::Data(dc));
        })
        .at(x, r.y())
        .width(wi_w)
        .height(h)
        .align(PopupAlign::End)
        .tooltip("What-If & Analysis Tools")
        .render(ctx);
    })
    .priority(84)
    .overflow_items(vec![
        RibbonOverflowItem::new("Goal Seek…", cmd_cb(&cmds, Cmd::Data(DataCmd::GoalSeek))),
        RibbonOverflowItem::new("Solver…", cmd_cb(&cmds, Cmd::Data(DataCmd::Solver))),
        RibbonOverflowItem::new("Subtotal…", cmd_cb(&cmds, Cmd::Data(DataCmd::Subtotal))),
    ]);

    // Group 5: Outline (Group / Ungroup / Freeze / Split).
    let outline_menu = s.chrome.outline_menu.clone();
    let cmds_ol = cmds.clone();
    let ol_w = menu_btn_w("Outline", None, RIBBON_CTRL_H);
    let outline_group = RibbonGroup::custom("data_outline", ol_w, move |ctx, r| {
        use officina_grid::shift::Axis;
        let items = vec![
            MenuItem::new("Group Rows"),
            MenuItem::new("Group Columns"),
            MenuItem::new("Ungroup Rows"),
            MenuItem::new("Ungroup Columns"),
            MenuItem::new("Auto Outline").separated(),
            MenuItem::new("Show Detail"),
            MenuItem::new("Hide Detail"),
            MenuItem::new("Clear Outline"),
            MenuItem::new("Freeze Panes").separated(),
            MenuItem::new("Split Horizontally"),
        ];
        let cm = cmds_ol.clone();
        MenuButton::new("Outline", outline_menu.clone(), items, move |i| {
            let dc = match i {
                0 => DataCmd::Author(AuthorCmd::Outline(Axis::Rows, OutlineCmd::Group)),
                1 => DataCmd::Author(AuthorCmd::Outline(Axis::Cols, OutlineCmd::Group)),
                2 => DataCmd::Author(AuthorCmd::Outline(Axis::Rows, OutlineCmd::Ungroup)),
                3 => DataCmd::Author(AuthorCmd::Outline(Axis::Cols, OutlineCmd::Ungroup)),
                4 => DataCmd::AutoOutline,
                5 => DataCmd::ShowDetail,
                6 => DataCmd::HideDetail,
                7 => DataCmd::ClearOutline,
                8 => DataCmd::FreezePanes,
                _ => DataCmd::Author(AuthorCmd::Split(Split::Rows)),
            };
            push_cmd(&cm, Cmd::Data(dc));
        })
        .at(r.x(), r.y())
        .width(ol_w)
        .height(r.h())
        .align(PopupAlign::End)
        .tooltip("Outline, Group & Split")
        .render(ctx);
    })
    .priority(78)
    .overflow_items(vec![RibbonOverflowItem::new(
        "Auto Outline",
        cmd_cb(&cmds, Cmd::Data(DataCmd::AutoOutline)),
    )]);

    RibbonTab::new(
        "Data",
        vec![
            sort_filter_group,
            data_tools_group,
            cond_group,
            whatif_group,
            outline_group,
        ],
    )
}

fn build_review_tab(
    s: &Sheets,
    show_comments: bool,
    sheet_protected: bool,
    import_notes: bool,
) -> RibbonTab {
    let cmds = s.cmds.clone();

    // Group 1: Find & Replace, Go To, Spelling.
    let goto_menu = s.chrome.goto_menu.clone();
    let cmds_f = cmds.clone();
    let fr_w = btn_w("Find & Replace", Some(phosphor::MAGNIFYING_GLASS), RIBBON_CTRL_H);
    let gt_w = split_btn_w("Go To", phosphor::COMPASS, false, RIBBON_CTRL_H);
    let find_w = fr_w + space::XXS + gt_w + 2.0 * (space::XXS + RIBBON_CTRL_H);
    let find_group = RibbonGroup::custom("review_find", find_w, move |ctx, r| {
        let mut x = r.x();
        let h = r.h();
        let cf = cmds_f.clone();
        Button::ghost("Find & Replace")
            .lead(phosphor::MAGNIFYING_GLASS)
            .icon_size(16.0)
            .at(x, r.y())
            .width(fr_w)
            .height(h)
            .tooltip("Find & Replace  Ctrl+F")
            .on_click(move || push_cmd(&cf, Cmd::Author(AuthorCmd::FindOpen)))
            .render(ctx);
        x += fr_w + space::XXS;

        let cg1 = cmds_f.clone();
        let cg2 = cmds_f.clone();
        SplitButton::menu(
            "Go To",
            goto_menu.clone(),
            vec![
                MenuItem::new("Go To…").shortcut("Ctrl+G"),
                MenuItem::new("Go To Special…"),
            ],
            move || push_cmd(&cg1, Cmd::Data(DataCmd::GoTo)),
            move |i| {
                push_cmd(
                    &cg2,
                    Cmd::Data(if i == 0 { DataCmd::GoTo } else { DataCmd::GoToSpecial }),
                )
            },
        )
        .icon(phosphor::COMPASS)
        .at(x, r.y())
        .width(gt_w)
        .height(h)
        .icon_size(16.0)
        .tooltip("Go To  Ctrl+G")
        .render(ctx);
        x += gt_w + space::XXS;

        let cs = cmds_f.clone();
        Button::ghost("Spelling")
            .icon(phosphor::CHECK_CIRCLE)
            .icon_size(16.0)
            .at(x, r.y())
            .width(h)
            .height(h)
            .tooltip("Spelling…  F7")
            .on_click(move || push_cmd(&cs, Cmd::Data(DataCmd::Spelling)))
            .render(ctx);
        x += h + space::XXS;

        let ca = cmds_f.clone();
        Button::ghost("AutoCorrect")
            .icon(phosphor::PENCIL_SIMPLE)
            .icon_size(16.0)
            .at(x, r.y())
            .width(h)
            .height(h)
            .tooltip("AutoCorrect Options…")
            .on_click(move || push_cmd(&ca, Cmd::Data(DataCmd::AutoCorrect)))
            .render(ctx);
    })
    .priority(100)
    .overflow_items(vec![
        RibbonOverflowItem::new("Find & Replace…", cmd_cb(&cmds, Cmd::Author(AuthorCmd::FindOpen)))
            .shortcut("Ctrl+F"),
        RibbonOverflowItem::new("Spelling…", cmd_cb(&cmds, Cmd::Data(DataCmd::Spelling)))
            .shortcut("F7"),
    ]);

    // Group 2: Comments & Threads.
    let comments_menu = s.chrome.comments_menu.clone();
    let cmds_c = cmds.clone();
    let caret_w = icon_menu_btn_w(phosphor::CARET_DOWN, 14.0, RIBBON_CTRL_H);
    let comments_w = 5.0 * (RIBBON_CTRL_H + space::XXS) + caret_w;
    let comments_group = RibbonGroup::custom("review_comments", comments_w, move |ctx, r| {
        let mut x = r.x();
        let h = r.h();
        for (lbl, ic, tip, active, dc) in [
            ("Comment", phosphor::CHAT_TEXT, "New / Edit Comment  Shift+F2", false, DataCmd::Comment),
            ("Thread", phosphor::NOTE_PENCIL, "New Comment Thread…", false, DataCmd::NewThread),
            ("Previous", phosphor::CARET_LEFT, "Previous Comment", false, DataCmd::PrevComment),
            ("Next", phosphor::CARET_RIGHT, "Next Comment", false, DataCmd::NextComment),
            ("Show All", phosphor::EYE, "Show All Comments", show_comments, DataCmd::ShowComments),
        ] {
            let cb = cmds_c.clone();
            Button::ghost(lbl)
                .icon(ic)
                .icon_size(16.0)
                .at(x, r.y())
                .width(h)
                .height(h)
                .active(active)
                .tooltip(tip)
                .on_click(move || push_cmd(&cb, Cmd::Data(dc)))
                .render(ctx);
            x += h + space::XXS;
        }
        let cm = cmds_c.clone();
        MenuButton::new(
            "More",
            comments_menu.clone(),
            vec![
                MenuItem::new("Delete Comments"),
                MenuItem::new("Convert Notes to Comments"),
                MenuItem::new("Print with Comments…"),
            ],
            move |i| {
                let dc = match i {
                    0 => DataCmd::DeleteComments,
                    1 => DataCmd::ConvertNotes,
                    _ => DataCmd::PrintComments,
                };
                push_cmd(&cm, Cmd::Data(dc));
            },
        )
        .icon(phosphor::CARET_DOWN, 14.0, None)
        .at(x, r.y())
        .width(caret_w)
        .height(h)
        .tooltip("Comment Actions")
        .render(ctx);
    })
    .priority(95)
    .overflow_items(vec![
        RibbonOverflowItem::new("New Comment…", cmd_cb(&cmds, Cmd::Data(DataCmd::Comment))),
        RibbonOverflowItem::new("Show All Comments", cmd_cb(&cmds, Cmd::Data(DataCmd::ShowComments))),
    ]);

    // Group 3: Protect Sheet & Password.
    let protect_menu = s.chrome.protect_menu.clone();
    let cmds_p = cmds.clone();
    let prot_lbl = if sheet_protected { "Unprotect" } else { "Protect" };
    let prot_ic = if sheet_protected {
        phosphor::LOCK_SIMPLE_OPEN
    } else {
        phosphor::LOCK_SIMPLE
    };
    let prot_w = btn_w(prot_lbl, Some(prot_ic), RIBBON_CTRL_H);
    let pw_w = btn_w("Password", Some(phosphor::KEY), RIBBON_CTRL_H);
    let protect_w = prot_w + space::XXS + pw_w + space::XXS + caret_w;
    let protect_group = RibbonGroup::custom("review_protect", protect_w, move |ctx, r| {
        let mut x = r.x();
        let h = r.h();
        let cp = cmds_p.clone();
        Button::ghost(prot_lbl)
            .lead(prot_ic)
            .icon_size(16.0)
            .at(x, r.y())
            .width(prot_w)
            .height(h)
            .active(sheet_protected)
            .tooltip(if sheet_protected {
                "Unprotect Sheet…"
            } else {
                "Protect Sheet…"
            })
            .on_click(move || {
                push_cmd(
                    &cp,
                    Cmd::Data(if sheet_protected {
                        DataCmd::UnprotectSheet
                    } else {
                        DataCmd::ProtectSheet
                    }),
                )
            })
            .render(ctx);
        x += prot_w + space::XXS;

        let cpw = cmds_p.clone();
        Button::ghost("Password")
            .lead(phosphor::KEY)
            .icon_size(16.0)
            .at(x, r.y())
            .width(pw_w)
            .height(h)
            .tooltip("Document Password…")
            .on_click(move || push_cmd(&cpw, Cmd::PasswordOpen))
            .render(ctx);
        x += pw_w + space::XXS;

        let cm = cmds_p.clone();
        MenuButton::new(
            "Protect",
            protect_menu.clone(),
            vec![
                MenuItem::new("Protect Workbook Structure"),
                MenuItem::new("Workbook Password…"),
                MenuItem::new("Protection Options…"),
                MenuItem::new("Allow Edit Ranges…").separated(),
                MenuItem::new("Range Password…"),
                MenuItem::new("Unlock Range…"),
                MenuItem::new("Mark as Final").separated(),
            ],
            move |i| {
                let dc = match i {
                    0 => DataCmd::ProtectWorkbook,
                    1 => DataCmd::WorkbookPassword,
                    2 => DataCmd::ProtectionOptions,
                    3 => DataCmd::EditRanges,
                    4 => DataCmd::RangePassword,
                    5 => DataCmd::UnlockRange,
                    _ => DataCmd::MarkFinal,
                };
                push_cmd(&cm, Cmd::Data(dc));
            },
        )
        .icon(phosphor::CARET_DOWN, 14.0, None)
        .at(x, r.y())
        .width(caret_w)
        .height(h)
        .tooltip("Protection Options")
        .render(ctx);
    })
    .priority(90)
    .overflow_items(vec![
        RibbonOverflowItem::new("Protect Sheet…", cmd_cb(&cmds, Cmd::Data(DataCmd::ProtectSheet))),
        RibbonOverflowItem::new("Password…", cmd_cb(&cmds, Cmd::PasswordOpen)),
    ]);

    // Group 4: Compare, Accessibility, Inspector, Workbook Stats, Import Notes.
    let compare_menu = s.chrome.compare_menu.clone();
    let open_notes = s.import_notes_open.clone();
    let note_idx = s.import_note.clone();
    let cmds_i = cmds.clone();
    let cmp_w = menu_btn_w("Compare", Some(phosphor::GIT_DIFF), RIBBON_CTRL_H);
    let inspect_w = cmp_w + 4.0 * (space::XXS + RIBBON_CTRL_H);
    let inspect_group = RibbonGroup::custom("review_inspect", inspect_w, move |ctx, r| {
        let mut x = r.x();
        let h = r.h();
        let cc = cmds_i.clone();
        MenuButton::new(
            "Compare",
            compare_menu.clone(),
            vec![
                MenuItem::new("Compare with…"),
                MenuItem::new("Merge Copies…"),
                MenuItem::new("Start Tracking Cell Changes").separated(),
                MenuItem::new("Review Tracked Changes"),
                MenuItem::new("Browse Versions…").separated(),
            ],
            move |i| {
                let dc = match i {
                    0 => DataCmd::CompareWith,
                    1 => DataCmd::MergeCopies,
                    2 => DataCmd::TrackChanges,
                    3 => DataCmd::ReviewTracked,
                    _ => DataCmd::BrowseVersions,
                };
                push_cmd(&cc, Cmd::Data(dc));
            },
        )
        .lead(phosphor::GIT_DIFF)
        .at(x, r.y())
        .width(cmp_w)
        .height(h)
        .tooltip("Compare, Merge & Track Changes")
        .render(ctx);
        x += cmp_w + space::XXS;

        for (lbl, ic, tip, dc) in [
            ("Accessibility", phosphor::SEAL_CHECK, "Check Accessibility", DataCmd::CheckAccessibility),
            ("Inspect", phosphor::SHIELD_CHECK, "Inspect Document…", DataCmd::InspectDocument),
            ("Stats", phosphor::INFO, "Workbook Statistics…", DataCmd::WorkbookStats),
        ] {
            let cb = cmds_i.clone();
            Button::ghost(lbl)
                .icon(ic)
                .icon_size(16.0)
                .at(x, r.y())
                .width(h)
                .height(h)
                .tooltip(tip)
                .on_click(move || push_cmd(&cb, Cmd::Data(dc)))
                .render(ctx);
            x += h + space::XXS;
        }

        let on = open_notes.clone();
        let ni = note_idx.clone();
        Button::ghost("Import Notes")
            .icon(phosphor::WARNING)
            .icon_size(16.0)
            .at(x, r.y())
            .width(h)
            .height(h)
            .enabled(import_notes)
            .tooltip("Import Notes")
            .on_click(move || {
                ni.set(0);
                on.set(true);
            })
            .render(ctx);
    })
    .priority(84)
    .overflow_items(vec![
        RibbonOverflowItem::new("Workbook Statistics…", cmd_cb(&cmds, Cmd::Data(DataCmd::WorkbookStats))),
        RibbonOverflowItem::new("Inspect Document…", cmd_cb(&cmds, Cmd::Data(DataCmd::InspectDocument))),
    ]);

    RibbonTab::new(
        "Review",
        vec![find_group, comments_group, protect_group, inspect_group],
    )
}

fn build_view_tab(
    s: &Sheets,
    frozen: bool,
    show_grid: bool,
    show_formula_bar: bool,
    show_headings: bool,
    show_zeros: bool,
) -> RibbonTab {
    let cmds = s.cmds.clone();

    // Group 1: Freeze Panes Visual Popover.
    let freeze_pop = s.chrome.freeze_popover.clone();
    let cmds_fr = cmds.clone();
    let freeze_w = panel_btn_w("Freeze", Some(phosphor::SNOWFLAKE), RIBBON_CTRL_H);
    let freeze_group = RibbonGroup::custom("view_freeze", freeze_w, move |ctx, r| {
        let fp = freeze_pop.clone();
        let cf = cmds_fr.clone();
        PanelButton::new(
            "Freeze",
            freeze_pop.clone(),
            Size::new(204.0, 128.0),
            move |ctx, pr| {
                let entries = [
                    ("Freeze Panes (At Cursor)", DataCmd::FreezePanes),
                    ("Freeze Top Row", DataCmd::FreezeTopRow),
                    ("Freeze First Column", DataCmd::FreezeFirstColumn),
                    ("Unfreeze Panes", DataCmd::Unfreeze),
                ];
                for (i, (label, dc)) in entries.into_iter().enumerate() {
                    let cb = cf.clone();
                    let pop = fp.clone();
                    Button::ghost(label)
                        .at(pr.x(), pr.y() + i as f32 * 26.0)
                        .width(pr.w())
                        .height(24.0)
                        .on_click(move || {
                            pop.set(MenuState::default());
                            push_cmd(&cb, Cmd::Data(dc));
                        })
                        .render(ctx);
                }
            },
        )
        .lead(phosphor::SNOWFLAKE)
        .at(r.x(), r.y())
        .width(freeze_w)
        .height(r.h())
        .active(frozen)
        .align(PopupAlign::Start)
        .tooltip("Freeze Panes")
        .render(ctx);
    })
    .priority(100)
    .overflow_items(vec![
        RibbonOverflowItem::new("Freeze Panes", cmd_cb(&cmds, Cmd::Data(DataCmd::FreezePanes))),
        RibbonOverflowItem::new("Freeze Top Row", cmd_cb(&cmds, Cmd::Data(DataCmd::FreezeTopRow))),
        RibbonOverflowItem::new("Unfreeze Panes", cmd_cb(&cmds, Cmd::Data(DataCmd::Unfreeze))),
    ]);

    // Group 2: Show Toggles (Gridlines, Formula Bar, Headings, Zero Values).
    let show_group = RibbonGroup::controls(
        "view_show",
        vec![
            RibbonControl::icon_label(
                "Gridlines",
                phosphor::GRID_FOUR,
                "Show Gridlines",
                cmd_cb(&cmds, Cmd::Data(DataCmd::Gridlines)),
            )
            .active(show_grid),
            RibbonControl::icon_label(
                "Formula Bar",
                phosphor::ROWS,
                "Show Formula Bar",
                cmd_cb(&cmds, Cmd::ToggleFormulaBar),
            )
            .active(show_formula_bar),
            RibbonControl::icon_label(
                "Headings",
                phosphor::TABLE,
                "Show Row & Column Headings",
                cmd_cb(&cmds, Cmd::Data(DataCmd::Headings)),
            )
            .active(show_headings),
            RibbonControl::icon(
                "Zero Values",
                phosphor::HASH,
                "Show Zero Values",
                cmd_cb(&cmds, Cmd::Data(DataCmd::ZeroValues)),
            )
            .active(show_zeros),
        ],
    )
    .priority(95);

    // Group 3: Split & Window & Custom Views.
    let split_menu = s.chrome.split_menu.clone();
    let window_menu = s.chrome.window_menu.clone();
    let cmds_win = cmds.clone();
    let split_w = menu_btn_w("Split", Some(phosphor::SQUARE_SPLIT_HORIZONTAL), RIBBON_CTRL_H);
    let win_w = menu_btn_w("Window", None, RIBBON_CTRL_H);
    let window_group_w = split_w + space::XXS + win_w + 2.0 * (space::XXS + RIBBON_CTRL_H);
    let window_group = RibbonGroup::custom("view_window", window_group_w, move |ctx, r| {
        let mut x = r.x();
        let h = r.h();
        let cs = cmds_win.clone();
        MenuButton::new(
            "Split",
            split_menu.clone(),
            vec![
                MenuItem::new("Split Horizontally"),
                MenuItem::new("Split Vertically"),
                MenuItem::new("Split Both Ways"),
                MenuItem::new("Remove Split").separated(),
            ],
            move |i| {
                let sp = match i {
                    0 => Split::Rows,
                    1 => Split::Columns,
                    2 => Split::Both,
                    _ => Split::None,
                };
                push_cmd(&cs, Cmd::Author(AuthorCmd::Split(sp)));
            },
        )
        .lead(phosphor::SQUARE_SPLIT_HORIZONTAL)
        .at(x, r.y())
        .width(split_w)
        .height(h)
        .tooltip("Split View")
        .render(ctx);
        x += split_w + space::XXS;

        let cw = cmds_win.clone();
        MenuButton::new(
            "Window",
            window_menu.clone(),
            vec![
                MenuItem::new("New Window"),
                MenuItem::new("Side by Side"),
                MenuItem::new("Stacked"),
                MenuItem::new("Sync Scroll"),
                MenuItem::new("Switch Window"),
                MenuItem::new("Close Window").separated(),
            ],
            move |i| {
                let wc = match i {
                    0 => WindowCmd::New,
                    1 => WindowCmd::Across,
                    2 => WindowCmd::Stacked,
                    3 => WindowCmd::Sync,
                    4 => WindowCmd::Switch,
                    _ => WindowCmd::Close,
                };
                push_cmd(&cw, Cmd::Data(DataCmd::Window(wc)));
            },
        )
        .at(x, r.y())
        .width(win_w)
        .height(h)
        .tooltip("Window Arrangement")
        .render(ctx);
        x += win_w + space::XXS;

        let cv = cmds_win.clone();
        Button::ghost("Custom Views")
            .icon(phosphor::BOOKMARK_SIMPLE)
            .icon_size(16.0)
            .at(x, r.y())
            .width(h)
            .height(h)
            .tooltip("Custom Views…")
            .on_click(move || push_cmd(&cv, Cmd::Data(DataCmd::CustomViews)))
            .render(ctx);
        x += h + space::XXS;

        let cp = cmds_win.clone();
        Button::ghost("Page Break / Print")
            .icon(phosphor::PRINTER)
            .icon_size(16.0)
            .at(x, r.y())
            .width(h)
            .height(h)
            .tooltip("Page Break Preview & Print…  Ctrl+P")
            .on_click(move || push_cmd(&cp, Cmd::Print))
            .render(ctx);
    })
    .priority(88)
    .overflow_items(vec![
        RibbonOverflowItem::new("Split Horizontally", cmd_cb(&cmds, Cmd::Author(AuthorCmd::Split(Split::Rows)))),
        RibbonOverflowItem::new("Custom Views…", cmd_cb(&cmds, Cmd::Data(DataCmd::CustomViews))),
        RibbonOverflowItem::new("Print…", cmd_cb(&cmds, Cmd::Print)).shortcut("Ctrl+P"),
    ]);

    // Group 4: Zoom & Appearance.
    let zoom_group = RibbonGroup::controls(
        "view_zoom",
        vec![
            RibbonControl::icon(
                "100%",
                phosphor::CORNERS_IN,
                "Zoom to 100%",
                cmd_cb(&cmds, Cmd::Data(DataCmd::Zoom100)),
            ),
            RibbonControl::icon(
                "Fit Selection",
                phosphor::CORNERS_OUT,
                "Zoom to Selection",
                cmd_cb(&cmds, Cmd::Data(DataCmd::ZoomSelection)),
            ),
            RibbonControl::icon(
                "Themes",
                phosphor::SWATCHES,
                "Workbook Themes…",
                cmd_cb(&cmds, Cmd::Data(DataCmd::Themes)),
            ),
            RibbonControl::icon(
                "Grid Color",
                phosphor::PALETTE,
                "Gridline Color…",
                cmd_cb(&cmds, Cmd::Data(DataCmd::GridColor)),
            ),
        ],
    )
    .priority(80);

    RibbonTab::new("View", vec![freeze_group, show_group, window_group, zoom_group])
}

fn build_chart_contextual_tab(s: &Sheets, chart_idx: usize) -> RibbonTab {
    let cmds = s.cmds.clone();
    let ch = s.doc.borrow().wb.charts().get(chart_idx).cloned();
    let cur_kind = ch.as_ref().map(|c| c.kind);
    let cur_legend = ch.as_ref().and_then(|c| c.legend);
    let cur_group = ch.as_ref().map(|c| c.grouping).unwrap_or(Grouping::Standard);

    let pop = s.chrome.ctx_chart_gallery.clone();
    let cur = s.chrome.chart_cursor.clone();
    let leg_m = s.chrome.ctx_chart_legend.clone();
    let grp_m = s.chrome.ctx_chart_group.clone();
    let cmds_c = cmds.clone();
    let ct_w = panel_btn_w("Chart Type", Some(phosphor::CHART_BAR), RIBBON_CTRL_H);
    let ct_grid_sz = picker_grid_size(CHART_GALLERY.len(), 4, Size::new(66.0, 50.0), true);
    let ct_pop_sz = Size::new(
        ct_grid_sz.w + 2.0 * PANEL_PADDING,
        ct_grid_sz.h + 2.0 * PANEL_PADDING,
    );
    let leg_w = menu_btn_w("Legend", None, RIBBON_CTRL_H);
    let grp_w = menu_btn_w("Stacking", None, RIBBON_CTRL_H);
    let ed_w = btn_w("Edit Series", Some(phosphor::SLIDERS_HORIZONTAL), RIBBON_CTRL_H);
    let chart_ops_w = ct_w + space::XXS + leg_w + space::XXS + grp_w + space::XXS + ed_w;
    let chart_ops = RibbonGroup::custom("ctx_chart", chart_ops_w, move |ctx, r| {
        let mut x = r.x();
        let h = r.h();
        let pop_close = pop.clone();
        let cur_c = cur.clone();
        let cb_k = cmds_c.clone();
        PanelButton::new(
            "Chart Type",
            pop.clone(),
            ct_pop_sz,
            move |ctx, pr| {
                render_chart_gallery_grid(ctx, pr.x(), pr.y(), cur_kind, cur_c.clone(), {
                    let cb_k = cb_k.clone();
                    let pc = pop_close.clone();
                    move |kind| {
                        pc.set(MenuState::default());
                        if let Some(i) = ChartKind::ALL.iter().position(|k| *k == kind) {
                            push_cmd(&cb_k, Cmd::ChartKind(i));
                        }
                    }
                });
            },
        )
        .lead(phosphor::CHART_BAR)
        .at(x, r.y())
        .width(ct_w)
        .height(h)
        .align(PopupAlign::Start)
        .tooltip("Change Chart Type")
        .render(ctx);
        x += ct_w + space::XXS;

        let mut legends = vec![MenuItem::new("No Legend").radio(cur_legend.is_none())];
        legends.extend(
            LEGENDS
                .iter()
                .map(|(n, p)| MenuItem::new(format!("Legend {n}")).radio(cur_legend == Some(*p))),
        );
        let cl = cmds_c.clone();
        MenuButton::new("Legend", leg_m.clone(), legends, move |i| {
            push_cmd(&cl, Cmd::ChartLegend(i));
        })
        .at(x, r.y())
        .width(leg_w)
        .height(h)
        .tooltip("Chart Legend")
        .render(ctx);
        x += leg_w + space::XXS;

        let groups = [
            ("Side by Side", Grouping::Standard),
            ("Stacked", Grouping::Stacked),
            ("Stacked 100%", Grouping::Percent),
        ];
        let g_items: Vec<MenuItem> = groups
            .iter()
            .map(|(n, g)| MenuItem::new(*n).radio(*g == cur_group))
            .collect();
        let cg = cmds_c.clone();
        MenuButton::new("Stacking", grp_m.clone(), g_items, move |i| {
            push_cmd(&cg, Cmd::ChartGroup(i));
        })
        .at(x, r.y())
        .width(grp_w)
        .height(h)
        .tooltip("Chart Grouping")
        .render(ctx);
        x += grp_w + space::XXS;

        let ce = cmds_c.clone();
        Button::ghost("Edit Series")
            .lead(phosphor::SLIDERS_HORIZONTAL)
            .icon_size(16.0)
            .at(x, r.y())
            .width(ed_w)
            .height(h)
            .tooltip("Edit Chart Series & Axes…")
            .on_click(move || push_cmd(&ce, Cmd::Author(AuthorCmd::ChartOpen)))
            .render(ctx);
    })
    .priority(100);

    let extra = RibbonGroup::controls(
        "ctx_chart_extra",
        vec![
            RibbonControl::icon_label(
                "Format",
                phosphor::PALETTE,
                "Format Chart…",
                cmd_cb(&cmds, Cmd::Data(DataCmd::FormatChart)),
            ),
            RibbonControl::icon(
                "Delete Chart",
                phosphor::TRASH_SIMPLE,
                "Delete Selected Chart",
                cmd_cb(&cmds, Cmd::ChartDelete),
            ),
        ],
    )
    .priority(90);

    RibbonTab::contextual("Chart", vec![chart_ops, extra]).icon(phosphor::CHART_BAR)
}

fn build_pivot_contextual_tab(s: &Sheets) -> RibbonTab {
    let cmds = s.cmds.clone();
    let grp = RibbonGroup::controls(
        "ctx_pivot",
        vec![
            RibbonControl::icon_label(
                "Field List",
                phosphor::SLIDERS_HORIZONTAL,
                "Pivot Table Fields…",
                cmd_cb(&cmds, Cmd::Data(DataCmd::PivotFields)),
            ),
            RibbonControl::icon_label(
                "Refresh",
                phosphor::ARROW_CLOCKWISE,
                "Refresh Pivot Table",
                cmd_cb(&cmds, Cmd::Data(DataCmd::RefreshPivot)),
            ),
            RibbonControl::icon_label(
                "Tools",
                phosphor::GEAR,
                "PivotTable Tools…",
                cmd_cb(&cmds, Cmd::Data(DataCmd::PivotTools)),
            ),
            RibbonControl::icon(
                "Delete Pivot",
                phosphor::TRASH_SIMPLE,
                "Delete Pivot Table",
                cmd_cb(&cmds, Cmd::Data(DataCmd::DeletePivot)),
            ),
        ],
    )
    .priority(100);
    RibbonTab::contextual("Pivot", vec![grp]).icon(phosphor::TABLE)
}

fn build_table_contextual_tab(s: &Sheets, has_totals: bool) -> RibbonTab {
    let cmds = s.cmds.clone();
    let grp = RibbonGroup::controls(
        "ctx_table",
        vec![
            RibbonControl::icon_label(
                "Total Row",
                phosphor::SIGMA,
                "Toggle Table Total Row",
                cmd_cb(&cmds, Cmd::Data(DataCmd::TotalRow)),
            )
            .active(has_totals),
            RibbonControl::icon_label(
                "Table Design",
                phosphor::SWATCHES,
                "Table Design…",
                cmd_cb(&cmds, Cmd::Data(DataCmd::TableDesign)),
            ),
            RibbonControl::icon_label(
                "Convert to Range",
                phosphor::GRID_FOUR,
                "Convert Table to Range",
                cmd_cb(&cmds, Cmd::Data(DataCmd::RemoveTable)),
            ),
        ],
    )
    .priority(100);
    RibbonTab::contextual("Table", vec![grp]).icon(phosphor::GRID_NINE)
}

/// Renders the `VisualPickerGrid` of crisp vector mini-charts inside a popover
/// or Inspector section.
pub fn render_chart_gallery_grid(
    ctx: &mut Ctx,
    x: f32,
    y: f32,
    selected: Option<ChartKind>,
    cursor: Mutable<usize>,
    on_pick: impl Fn(ChartKind) + 'static,
) {
    let sel_idx = selected.and_then(|sk| CHART_GALLERY.iter().position(|(k, _)| *k == sk));
    let cards: Vec<PickerCard> = CHART_GALLERY
        .iter()
        .map(|(_, lbl)| PickerCard::new().caption(*lbl).tooltip(format!("Insert {lbl} Chart")))
        .collect();
    let cb = Rc::new(on_pick);
    VisualPickerGrid::new(cards, 4, Size::new(66.0, 50.0), |ctx, r, idx| {
        if let Some((kind, _)) = CHART_GALLERY.get(idx) {
            draw_chart_thumb(ctx, r, *kind);
        }
    })
    .at(x, y)
    .gap(space::XXS)
    .selected(sel_idx)
    .cursor(cursor)
    .on_select(move |idx| {
        if let Some((kind, _)) = CHART_GALLERY.get(idx) {
            cb(*kind);
        }
    })
    .render(ctx);
}

fn draw_chart_thumb(ctx: &mut Ctx, r: Rect, kind: ChartKind) {
    let t = ctx.theme;
    let accent = t.accent_mark();
    let secondary = t.text_secondary();
    let muted = t.border_strong();
    let pad = 4.0;
    let x0 = r.x() + pad;
    let y0 = r.y() + pad;
    let w = (r.w() - 2.0 * pad).max(8.0);
    let h = (r.h() - 2.0 * pad).max(8.0);

    // Baseline axis for Cartesian charts.
    if !matches!(kind, ChartKind::Pie | ChartKind::Doughnut) {
        ctx.add(Node::Rect {
            rect: Rect::new(x0, y0 + h - 1.0, w, 1.0),
            fill: muted,
            radius: 0.0,
        });
    }
    match kind {
        ChartKind::Column | ChartKind::Waterfall => {
            let heights = [0.45_f32, 0.85, 0.62, 0.95];
            let bw = (w - 9.0) / 4.0;
            for (i, &fh) in heights.iter().enumerate() {
                let bh = (h - 3.0) * fh;
                let fill = if i % 2 == 0 { accent } else { secondary };
                ctx.add(Node::Rect {
                    rect: Rect::new(x0 + 1.0 + i as f32 * (bw + 2.5), y0 + h - 2.0 - bh, bw.max(2.0), bh.max(2.0)),
                    fill,
                    radius: 1.0,
                });
            }
        }
        ChartKind::Bar => {
            let widths = [0.55_f32, 0.90, 0.70];
            let bh = (h - 7.0) / 3.0;
            for (i, &fw) in widths.iter().enumerate() {
                let bw = (w - 3.0) * fw;
                let fill = if i == 1 { accent } else { secondary };
                ctx.add(Node::Rect {
                    rect: Rect::new(x0 + 1.0, y0 + 1.0 + i as f32 * (bh + 2.5), bw.max(2.0), bh.max(2.0)),
                    fill,
                    radius: 1.0,
                });
            }
        }
        ChartKind::Line | ChartKind::Area => {
            let pts = [
                (x0 + 2.0, y0 + h * 0.72),
                (x0 + w * 0.35, y0 + h * 0.32),
                (x0 + w * 0.68, y0 + h * 0.55),
                (x0 + w - 2.0, y0 + h * 0.16),
            ];
            if kind == ChartKind::Area {
                for seg in pts.windows(2) {
                    let mid_y = (seg[0].1 + seg[1].1) * 0.5;
                    ctx.add(Node::Rect {
                        rect: Rect::new(seg[0].0, mid_y, (seg[1].0 - seg[0].0).max(1.0), (y0 + h - 1.0 - mid_y).max(1.0)),
                        fill: t.accent_bg(),
                        radius: 0.0,
                    });
                }
            }
            for seg in pts.windows(2) {
                ctx.add(Node::Path {
                    p0: seg[0],
                    p1: seg[1],
                    width: 1.75,
                    color: accent,
                });
            }
        }
        ChartKind::Pie | ChartKind::Doughnut => {
            let d = w.min(h).max(10.0);
            let cx = r.x() + (r.w() - d) * 0.5;
            let cy = r.y() + (r.h() - d) * 0.5;
            ctx.add(Node::Rect {
                rect: Rect::new(cx, cy, d, d),
                fill: secondary,
                radius: d * 0.5,
            });
            ctx.add(Node::Rect {
                rect: Rect::new(cx + d * 0.5, cy, d * 0.5, d * 0.5),
                fill: accent,
                radius: 2.0,
            });
            if kind == ChartKind::Doughnut {
                let hole = d * 0.44;
                ctx.add(Node::Rect {
                    rect: Rect::new(cx + (d - hole) * 0.5, cy + (d - hole) * 0.5, hole, hole),
                    fill: t.bg_elevated(),
                    radius: hole * 0.5,
                });
            }
        }
        ChartKind::Scatter => {
            let dots = [(0.18, 0.72), (0.36, 0.52), (0.55, 0.36), (0.72, 0.44), (0.85, 0.18)];
            for &(fx, fy) in &dots {
                ctx.add(Node::Rect {
                    rect: Rect::new(x0 + w * fx - 2.0, y0 + h * fy - 2.0, 4.0, 4.0),
                    fill: accent,
                    radius: 2.0,
                });
            }
        }
        _ => {
            ctx.add(Node::Rect {
                rect: Rect::new(x0 + 2.0, y0 + 2.0, w - 4.0, h - 4.0),
                fill: t.accent_bg(),
                radius: 2.0,
            });
        }
    }
}

fn draw_sparkline_thumb(ctx: &mut Ctx, r: Rect, idx: usize) {
    let t = ctx.theme;
    let x0 = r.x() + 4.0;
    let y0 = r.y() + 4.0;
    let w = (r.w() - 8.0).max(8.0);
    let h = (r.h() - 8.0).max(8.0);
    match idx {
        0 => {
            let pts = [
                (x0, y0 + h * 0.75),
                (x0 + w * 0.33, y0 + h * 0.25),
                (x0 + w * 0.66, y0 + h * 0.60),
                (x0 + w, y0 + h * 0.18),
            ];
            for seg in pts.windows(2) {
                ctx.add(Node::Path { p0: seg[0], p1: seg[1], width: 1.5, color: t.accent_mark() });
            }
        }
        1 => {
            let vals = [0.4_f32, 0.8, 0.55, 0.95, 0.65];
            let bw = (w - 8.0) / 5.0;
            for (i, &v) in vals.iter().enumerate() {
                let bh = h * v;
                ctx.add(Node::Rect {
                    rect: Rect::new(x0 + i as f32 * (bw + 2.0), y0 + h - bh, bw.max(2.0), bh.max(2.0)),
                    fill: t.accent_mark(),
                    radius: 1.0,
                });
            }
        }
        _ => {
            let mid = y0 + h * 0.5;
            ctx.add(Node::Rect { rect: Rect::new(x0, mid, w, 1.0), fill: t.border_strong(), radius: 0.0 });
            let signs = [true, true, false, true, false];
            let bw = (w - 8.0) / 5.0;
            for (i, &pos) in signs.iter().enumerate() {
                let bh = h * 0.38;
                let ry = if pos { mid - bh } else { mid + 1.0 };
                let fill = if pos { t.accent_mark() } else { t.danger_fg() };
                ctx.add(Node::Rect { rect: Rect::new(x0 + i as f32 * (bw + 2.0), ry, bw.max(2.0), bh), fill, radius: 1.0 });
            }
        }
    }
}

fn draw_condfmt_thumb(ctx: &mut Ctx, r: Rect, idx: usize) {
    let x0 = r.x() + 4.0;
    let y0 = r.y() + 4.0;
    let w = (r.w() - 8.0).max(10.0);
    let h = (r.h() - 8.0).max(10.0);
    match idx {
        0 | 1 => {
            let cols = if idx == 0 {
                [0x63BE7B_u32, 0xFFEB84, 0xF8696B]
            } else {
                [0xF8696B_u32, 0xFCFCFF, 0x5A8AC6]
            };
            let sh = (h - 2.0) / 3.0;
            for (i, &rgb) in cols.iter().enumerate() {
                ctx.add(Node::Rect {
                    rect: Rect::new(x0, y0 + i as f32 * (sh + 1.0), w, sh.max(2.0)),
                    fill: crate::tabs::color(rgb),
                    radius: 1.0,
                });
            }
        }
        2 | 3 => {
            let col = crate::tabs::color(if idx == 2 { 0x638EC6 } else { 0x63C384 });
            let fracs = [0.9_f32, 0.62, 0.35];
            let sh = (h - 4.0) / 3.0;
            for (i, &f) in fracs.iter().enumerate() {
                ctx.add(Node::Rect {
                    rect: Rect::new(x0, y0 + i as f32 * (sh + 2.0), w * f, sh.max(2.0)),
                    fill: col,
                    radius: 1.0,
                });
            }
        }
        _ => {
            let dots = [0x2E7D32_u32, 0xF9A825, 0xC62828];
            let d = (w / 3.5).min(h * 0.55).max(5.0);
            let gap = ((w - 3.0 * d) / 2.0).max(2.0);
            let cy = y0 + (h - d) * 0.5;
            for (i, &rgb) in dots.iter().enumerate() {
                ctx.add(Node::Rect {
                    rect: Rect::new(x0 + i as f32 * (d + gap), cy, d, d),
                    fill: crate::tabs::color(rgb),
                    radius: d * 0.5,
                });
            }
        }
    }
}

/// Renders the upgraded `30 px` Formula Bar:
/// editable `96 px` Name Box + `×`/`✓` Cancel/Commit + clickable `fx` button +
/// real interactive mono formula input cleanly aligned with the ribbon.
pub fn render_formula_bar(s: &Sheets, ctx: &mut Ctx, w: f32, y: f32) {
    let t = ctx.theme;
    let g = s.grid.get_cloned();
    let sel = g.selection();
    let sheet = s.doc.borrow().sheet;

    // Sync Name Box whenever selection or sheet changes.
    let key = (sheet, sel);
    if s.chrome.name_box_synced.get() != Some(key) {
        s.chrome.name_box_synced.set(Some(key));
        let label = crate::app::range_name(sel);
        s.chrome.name_box_text.set(TextEdit::new(&label));
    }

    // Background & hairline borders.
    ctx.add(Node::Rect {
        rect: Rect::new(0.0, y, w, FORMULA_H),
        fill: t.bg_elevated(),
        radius: 0.0,
    });
    ctx.add(Node::Rect {
        rect: Rect::new(0.0, y + FORMULA_H - stroke::DEFAULT, w, stroke::DEFAULT),
        fill: t.border_default(),
        radius: 0.0,
    });

    let btn_sz = 22.0;
    let btn_y = y + (FORMULA_H - btn_sz) / 2.0;

    // 1. Editable Name Box (96 px, 24 px tall centered inside 30 px bar).
    let cmds_nb = s.cmds.clone();
    let mut name_box = TextField::new(s.chrome.name_box_text.clone())
        .key(0x5348_4E42)
        .at(space::XS, y + 3.0)
        .width(96.0)
        .on_submit(move |_| push_cmd(&cmds_nb, Cmd::NameBoxGo));
    name_box.rect.size.h = 24.0;
    name_box.render(ctx);

    let mut x = space::XS + 96.0 + space::XXS;
    Divider::vertical(18.0).at(x, y + 6.0).render(ctx);
    x += stroke::DEFAULT + space::XXS;

    // 2. Cancel (×) & Commit (✓) icon buttons + clickable fx icon button.
    let editing = g.edit.is_some() || s.chrome.formula_editing.get();
    if editing {
        let c_cancel = s.cmds.clone();
        Button::ghost("Cancel")
            .icon(phosphor::X)
            .icon_size(14.0)
            .at(x, btn_y)
            .width(btn_sz)
            .height(btn_sz)
            .tooltip("Cancel Edit  Esc")
            .on_click(move || push_cmd(&c_cancel, Cmd::FormulaCancel))
            .render(ctx);
        x += btn_sz + 2.0;

        let c_ok = s.cmds.clone();
        Button::ghost("Commit")
            .icon(phosphor::CHECK)
            .icon_size(14.0)
            .at(x, btn_y)
            .width(btn_sz)
            .height(btn_sz)
            .tooltip("Commit Edit  Enter")
            .on_click(move || push_cmd(&c_ok, Cmd::FormulaCommit))
            .render(ctx);
        x += btn_sz + 2.0;
    }

    let c_fx = s.cmds.clone();
    Button::ghost("Insert Function")
        .icon(phosphor::FUNCTION)
        .icon_size(14.0)
        .at(x, btn_y)
        .width(btn_sz)
        .height(btn_sz)
        .tooltip("Insert Function  Shift+F3")
        .on_click(move || push_cmd(&c_fx, Cmd::Data(DataCmd::InsertFunction)))
        .render(ctx);
    x += btn_sz + space::XXS;

    Divider::vertical(18.0).at(x, y + 6.0).render(ctx);
    x += stroke::DEFAULT + space::XS;

    // 3. Interactive Formula Input / Display.
    let fw = (w - x - space::XS).max(40.0);
    if s.chrome.formula_editing.get() {
        let c_sub = s.cmds.clone();
        let c_esc = s.cmds.clone();
        let mut ftf = TextField::new(s.chrome.formula_text.clone())
            .key(0x5348_4642)
            .autofocus(true)
            .at(x, y + 3.0)
            .width(fw)
            .on_submit(move |_| push_cmd(&c_sub, Cmd::FormulaCommit))
            .on_escape(move || push_cmd(&c_esc, Cmd::FormulaCancel));
        ftf.rect.size.h = 24.0;
        ftf.render(ctx);
    } else {
        let (cr, cc) = g.cursor;
        let contents = match &g.edit {
            Some(e) => e.text().to_string(),
            None => GridSource::edit_text(&*s.source, cr, cc),
        };
        let shown: String = contents.chars().take(400).collect();
        let hit = ctx.add(Node::Rect {
            rect: Rect::new(x, y + 2.0, fw, FORMULA_H - 4.0),
            fill: Color::TRANSPARENT,
            radius: radius::XS,
        });
        let hov = ctx.is_hovered(hit);
        if hov {
            if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(hit) {
                *fill = t.state_hover();
            }
        }
        let st = TextStyle {
            family: font::MONO.into(),
            size: type_size::SM,
            weight: Weight::Regular,
            color: t.text_primary(),
        };
        ctx.tree.insert(
            Some(hit),
            Node::Text {
                rect: Rect::new(x + 4.0, y + 6.0, (fw - 8.0).max(1.0), 18.0),
                content: shown,
                style: st,
            },
        );
        let c_ed = s.cmds.clone();
        ctx.on_click(hit, move || push_cmd(&c_ed, Cmd::FormulaStartEdit));
        ctx.tooltip(hit, "Click to edit cell formula");
    }
}

/// Renders the collapsible `248 px` scrollable Right [`InspectorShell`]
/// (`Format` | `Chart / Pivot` | `Review`), hidden by default.
pub fn render_inspector(s: &Sheets, ctx: &mut Ctx, w: f32, h: f32) {
    if !s.chrome.inspector.is_open() {
        return;
    }
    let y0 = s.top_chrome_h();
    let ih = (h - y0 - STATUS_H - crate::tabs::TABS_H).max(120.0);
    let insp_r = Rect::new((w - INSPECTOR_WIDTH).max(0.0), y0, INSPECTOR_WIDTH, ih);

    let g = s.grid.get_cloned();
    let sel = g.selection();
    let cursor = g.cursor;
    let picked_chart = s.picked_chart();

    let (style, merged, in_pivot, show_comments, sheet_protected, import_notes, cur_chart_kind) = {
        let d = s.doc.borrow();
        let sh = d.sheet;
        let st = d.wb.style(CellAddr::new(sh, sel.r0, sel.c0)).clone();
        let sel_r = officina_grid::addr::Rect {
            sheet: sh,
            r0: sel.r0,
            c0: sel.c0,
            r1: sel.r1,
            c1: sel.c1,
        };
        let m = d.wb.merges_in(&sel_r).next().is_some();
        let piv = crate::pivotpane::pivot_here(&d.wb, sh, cursor.0, cursor.1).is_some();
        let ck = picked_chart.and_then(|i| d.wb.charts().get(i).map(|c| c.kind));
        (
            st,
            m,
            piv,
            d.show_comments,
            d.wb.sheet_protected(sh),
            !d.notes.is_empty(),
            ck,
        )
    };

    // ── Inspector Tab 0: Format ──────────────────────────────────────────────
    let cmds_fmt = s.cmds.clone();
    let tc_menu = s.chrome.insp_text_color_menu.clone();
    let fc_menu = s.chrome.insp_fill_color_menu.clone();
    let brd_cur = s.chrome.insp_border_cursor.clone();
    let num_m = s.chrome.insp_num_menu.clone();
    let sty_m = s.chrome.insp_style_menu.clone();
    let st_fmt = style.clone();
    let format_tab = InspectorTab::new("Format", move |ctx, inner_w| {
        let row_h = 24.0;
        let row_gap = 6.0;

        // Section: Font & Colors
        InspectorSection::new("Font & Color", inner_w).show(ctx, |ctx| {
            let tc = st_fmt.font.color.map(crate::tabs::color);
            let fc = st_fmt.fill.map(crate::tabs::color);
            let cw_w = ColorWell::split(
                phosphor::TEXT_A_UNDERLINE,
                tc,
                tc_menu.clone(),
                Vec::new(),
                || {},
                |_| {},
            )
            .compact()
            .natural_size()
            .w;
            let row1_y = row_h + row_gap;
            let rem_w = (inner_w - 2.0 * cw_w - 3.0 * space::XXS).max(52.0);
            let sz_w = ((rem_w - space::XXS) * 0.5).floor();
            let sz_x0 = 2.0 * cw_w + 2.0 * space::XXS;

            free_box(ctx, inner_w, row1_y + row_h, |ctx| {
                let c_seg = cmds_fmt.clone();
                Segmented::multi(vec![
                    SegmentItem::icon(phosphor::TEXT_B).tooltip("Bold  Ctrl+B").active(st_fmt.font.bold),
                    SegmentItem::icon(phosphor::TEXT_ITALIC).tooltip("Italic  Ctrl+I").active(st_fmt.font.italic),
                    SegmentItem::icon(phosphor::TEXT_UNDERLINE).tooltip("Underline  Ctrl+U").active(st_fmt.font.underline),
                    SegmentItem::icon(phosphor::TEXT_STRIKETHROUGH).tooltip("Strikethrough").active(st_fmt.font.strike),
                ])
                .at(0.0, 0.0)
                .width(inner_w)
                .compact()
                .on_toggle(move |i, _| {
                    let fc = match i {
                        0 => FormatCmd::Bold,
                        1 => FormatCmd::Italic,
                        2 => FormatCmd::Underline,
                        _ => FormatCmd::Strike,
                    };
                    push_cmd(&c_seg, Cmd::Format(fc));
                })
                .render(ctx);

                let c1 = cmds_fmt.clone();
                let c2 = cmds_fmt.clone();
                ColorWell::split(
                    phosphor::TEXT_A_UNDERLINE,
                    tc,
                    tc_menu.clone(),
                    officina_palette(),
                    move || push_cmd(&c1, Cmd::Format(FormatCmd::Color(false, tc.map(color_to_rgb24)))),
                    move |c| push_cmd(&c2, Cmd::Format(FormatCmd::Color(false, c.map(color_to_rgb24)))),
                )
                .at(0.0, row1_y)
                .compact()
                .tooltip("Text Color")
                .render(ctx);

                let c3 = cmds_fmt.clone();
                let c4 = cmds_fmt.clone();
                ColorWell::split(
                    phosphor::PAINT_BUCKET,
                    fc,
                    fc_menu.clone(),
                    officina_palette(),
                    move || push_cmd(&c3, Cmd::Format(FormatCmd::Color(true, fc.map(color_to_rgb24)))),
                    move |c| push_cmd(&c4, Cmd::Format(FormatCmd::Color(true, c.map(color_to_rgb24)))),
                )
                .at(cw_w + space::XXS, row1_y)
                .compact()
                .tooltip("Fill Color")
                .render(ctx);

                let c_sz_dn = cmds_fmt.clone();
                Button::ghost("A−")
                    .compact()
                    .at(sz_x0, row1_y)
                    .width(sz_w)
                    .tooltip("Smaller Text")
                    .on_click(move || push_cmd(&c_sz_dn, Cmd::Format(FormatCmd::Smaller)))
                    .render(ctx);

                let c_sz_up = cmds_fmt.clone();
                Button::ghost("A+")
                    .compact()
                    .at(sz_x0 + sz_w + space::XXS, row1_y)
                    .width((inner_w - sz_x0 - sz_w - space::XXS).max(24.0))
                    .tooltip("Larger Text")
                    .on_click(move || push_cmd(&c_sz_up, Cmd::Format(FormatCmd::Larger)))
                    .render(ctx);
            });
        });

        // Section: Cell Borders (3×3 BorderZonePicker inline!)
        InspectorSection::new("Cell Borders", inner_w).show(ctx, |ctx| {
            let picker_sz = BorderZonePicker::new(None, brd_cur.clone(), |_| {}).natural_size();
            let px = ((inner_w - picker_sz.w) * 0.5).max(0.0);
            free_box(ctx, inner_w, picker_sz.h, |ctx| {
                let cb = cmds_fmt.clone();
                BorderZonePicker::new(None, brd_cur.clone(), move |preset| {
                    push_cmd(&cb, Cmd::BorderPreset(preset));
                })
                .at(px, 0.0)
                .render(ctx);
            });
        });

        // Section: Alignment & Wrap
        InspectorSection::new("Alignment", inner_w).show(ctx, |ctx| {
            let h_idx = match st_fmt.h_align {
                HAlign::Center => 1,
                HAlign::Right => 2,
                _ => 0,
            };
            let row1_y = row_h + row_gap;
            let half_w = ((inner_w - space::XXS) * 0.5).floor();
            free_box(ctx, inner_w, row1_y + row_h, |ctx| {
                let ch = cmds_fmt.clone();
                Segmented::items(
                    Mutable::new(h_idx),
                    vec![
                        SegmentItem::icon(phosphor::TEXT_ALIGN_LEFT).tooltip("Align Left"),
                        SegmentItem::icon(phosphor::TEXT_ALIGN_CENTER).tooltip("Align Center"),
                        SegmentItem::icon(phosphor::TEXT_ALIGN_RIGHT).tooltip("Align Right"),
                    ],
                )
                .at(0.0, 0.0)
                .width(inner_w)
                .compact()
                .on_change(move |i| {
                    let ha = match i {
                        1 => HAlign::Center,
                        2 => HAlign::Right,
                        _ => HAlign::Left,
                    };
                    push_cmd(&ch, Cmd::Format(FormatCmd::Align(ha)));
                })
                .render(ctx);

                let cw = cmds_fmt.clone();
                Button::ghost("Wrap")
                    .lead(phosphor::TEXT_COLUMNS)
                    .compact()
                    .at(0.0, row1_y)
                    .width(half_w)
                    .active(st_fmt.wrap)
                    .on_click(move || push_cmd(&cw, Cmd::Data(DataCmd::WrapText)))
                    .render(ctx);

                let cm = cmds_fmt.clone();
                Button::ghost(if merged { "Unmerge" } else { "Merge" })
                    .lead(phosphor::ARROWS_MERGE)
                    .compact()
                    .at(half_w + space::XXS, row1_y)
                    .width((inner_w - half_w - space::XXS).max(24.0))
                    .active(merged)
                    .on_click(move || {
                        push_cmd(&cm, Cmd::Data(if merged { DataCmd::Unmerge } else { DataCmd::Merge }))
                    })
                    .render(ctx);
            });
        });

        // Section: Number Format & Cell Size
        InspectorSection::new("Number & Size", inner_w).show_divider(false).show(ctx, |ctx| {
            let y1 = row_h + row_gap;
            let y2 = 2.0 * (row_h + row_gap);
            let half_w = ((inner_w - space::XXS) * 0.5).floor();
            free_box(ctx, inner_w, y2 + row_h, |ctx| {
                let num_items: Vec<MenuItem> = NUMBER_FORMATS
                    .iter()
                    .map(|(n, code)| MenuItem::new(*n).radio(*code == &*st_fmt.num_fmt))
                    .collect();
                let cur_lbl = NUMBER_FORMATS
                    .iter()
                    .find(|(_, code)| *code == &*st_fmt.num_fmt)
                    .map(|(n, _)| *n)
                    .unwrap_or("Custom");
                let cn = cmds_fmt.clone();
                MenuButton::new(cur_lbl, num_m.clone(), num_items, move |i| {
                    push_cmd(&cn, Cmd::Format(FormatCmd::Number(i)));
                })
                .at(0.0, 0.0)
                .width(inner_w)
                .compact()
                .render(ctx);

                let sty_items: Vec<MenuItem> = CELL_STYLES
                    .iter()
                    .map(|(n, _)| MenuItem::new(*n))
                    .collect();
                let cs = cmds_fmt.clone();
                MenuButton::new("Cell Style…", sty_m.clone(), sty_items, move |i| {
                    push_cmd(&cs, Cmd::Format(FormatCmd::CellStyle(i)));
                })
                .at(0.0, y1)
                .width(inner_w)
                .compact()
                .render(ctx);

                let crh = cmds_fmt.clone();
                Button::secondary("Row Height…")
                    .compact()
                    .at(0.0, y2)
                    .width(half_w)
                    .on_click(move || push_cmd(&crh, Cmd::Data(DataCmd::RowHeight)))
                    .render(ctx);

                let ccw = cmds_fmt.clone();
                Button::secondary("Col Width…")
                    .compact()
                    .at(half_w + space::XXS, y2)
                    .width((inner_w - half_w - space::XXS).max(24.0))
                    .on_click(move || push_cmd(&ccw, Cmd::Data(DataCmd::ColWidth)))
                    .render(ctx);
            });
        });
    });

    // ── Inspector Tab 1: Chart / Pivot ───────────────────────────────────────
    let cmds_cp = s.cmds.clone();
    let ch_cur = s.chrome.insp_chart_cursor.clone();
    let chart_pivot_tab = InspectorTab::new("Chart", move |ctx, inner_w| {
        let row_h = 24.0;
        let row_gap = 6.0;
        InspectorSection::new("Chart Gallery", inner_w).show(ctx, |ctx| {
            let card_sz = Size::new(((inner_w - space::XXS) * 0.5).floor(), 44.0);
            let grid_sz = picker_grid_size(CHART_GALLERY.len(), 2, card_sz, true);
            let extra_h = if picked_chart.is_some() {
                2.0 * (row_h + row_gap)
            } else {
                0.0
            };
            free_box(ctx, inner_w, grid_sz.h + extra_h, |ctx| {
                let cards: Vec<PickerCard> = CHART_GALLERY
                    .iter()
                    .map(|(_, lbl)| PickerCard::new().caption(*lbl).tooltip(*lbl))
                    .collect();
                let sel_idx = cur_chart_kind.and_then(|sk| CHART_GALLERY.iter().position(|(k, _)| *k == sk));
                let cb = cmds_cp.clone();
                let has_picked = picked_chart.is_some();
                VisualPickerGrid::new(cards, 2, card_sz, |ctx, r, idx| {
                    if let Some((kind, _)) = CHART_GALLERY.get(idx) {
                        draw_chart_thumb(ctx, r, *kind);
                    }
                })
                .at(0.0, 0.0)
                .gap(space::XXS)
                .selected(sel_idx)
                .cursor(ch_cur.clone())
                .on_select(move |idx| {
                    if let Some((kind, _)) = CHART_GALLERY.get(idx) {
                        if has_picked {
                            if let Some(ci) = ChartKind::ALL.iter().position(|k| *k == *kind) {
                                push_cmd(&cb, Cmd::ChartKind(ci));
                            }
                        } else {
                            push_cmd(&cb, Cmd::Data(DataCmd::Chart(*kind)));
                        }
                    }
                })
                .render(ctx);

                if picked_chart.is_some() {
                    let y0 = grid_sz.h + row_gap;
                    let ce = cmds_cp.clone();
                    Button::secondary("Edit Series & Axes…")
                        .compact()
                        .at(0.0, y0)
                        .width(inner_w)
                        .on_click(move || push_cmd(&ce, Cmd::Author(AuthorCmd::ChartOpen)))
                        .render(ctx);
                    let cd = cmds_cp.clone();
                    Button::ghost("Delete Selected Chart")
                        .compact()
                        .at(0.0, y0 + row_h + row_gap)
                        .width(inner_w)
                        .on_click(move || push_cmd(&cd, Cmd::ChartDelete))
                        .render(ctx);
                }
            });
        });

        InspectorSection::new("Pivot & Tables", inner_w).show_divider(false).show(ctx, |ctx| {
            free_box(ctx, inner_w, 3.0 * row_h + 2.0 * row_gap, |ctx| {
                let c1 = cmds_cp.clone();
                Button::secondary("Insert Pivot Table")
                    .compact()
                    .at(0.0, 0.0)
                    .width(inner_w)
                    .on_click(move || push_cmd(&c1, Cmd::Data(DataCmd::InsertPivot)))
                    .render(ctx);
                let c2 = cmds_cp.clone();
                Button::secondary("Pivot Field List…")
                    .compact()
                    .at(0.0, row_h + row_gap)
                    .width(inner_w)
                    .enabled(in_pivot)
                    .on_click(move || push_cmd(&c2, Cmd::Data(DataCmd::PivotFields)))
                    .render(ctx);
                let c3 = cmds_cp.clone();
                Button::secondary("Format as Table")
                    .compact()
                    .at(0.0, 2.0 * (row_h + row_gap))
                    .width(inner_w)
                    .on_click(move || push_cmd(&c3, Cmd::Data(DataCmd::FormatAsTable)))
                    .render(ctx);
            });
        });
    });

    // ── Inspector Tab 2: Review ──────────────────────────────────────────────
    let cmds_rv = s.cmds.clone();
    let open_notes = s.import_notes_open.clone();
    let note_idx = s.import_note.clone();
    let review_tab = InspectorTab::new("Review", move |ctx, inner_w| {
        let row_h = 24.0;
        let row_gap = 6.0;
        InspectorSection::new("Comments", inner_w).show(ctx, |ctx| {
            free_box(ctx, inner_w, 4.0 * row_h + 3.0 * row_gap, |ctx| {
                for (idx, (lbl, dc)) in [
                    ("Add / Edit Comment…", DataCmd::Comment),
                    ("New Comment Thread…", DataCmd::NewThread),
                    ("Next Comment", DataCmd::NextComment),
                ]
                .into_iter()
                .enumerate()
                {
                    let cb = cmds_rv.clone();
                    Button::secondary(lbl)
                        .compact()
                        .at(0.0, idx as f32 * (row_h + row_gap))
                        .width(inner_w)
                        .on_click(move || push_cmd(&cb, Cmd::Data(dc)))
                        .render(ctx);
                }
                let cs = cmds_rv.clone();
                Button::ghost(if show_comments { "Hide All Comments" } else { "Show All Comments" })
                    .compact()
                    .at(0.0, 3.0 * (row_h + row_gap))
                    .width(inner_w)
                    .active(show_comments)
                    .on_click(move || push_cmd(&cs, Cmd::Data(DataCmd::ShowComments)))
                    .render(ctx);
            });
        });

        InspectorSection::new("Protection & Audit", inner_w).show_divider(false).show(ctx, |ctx| {
            let rows = if import_notes { 4.0 } else { 3.0 };
            free_box(ctx, inner_w, rows * row_h + (rows - 1.0) * row_gap, |ctx| {
                let cp = cmds_rv.clone();
                Button::secondary(if sheet_protected { "Unprotect Sheet…" } else { "Protect Sheet…" })
                    .compact()
                    .at(0.0, 0.0)
                    .width(inner_w)
                    .on_click(move || {
                        push_cmd(
                            &cp,
                            Cmd::Data(if sheet_protected {
                                DataCmd::UnprotectSheet
                            } else {
                                DataCmd::ProtectSheet
                            }),
                        )
                    })
                    .render(ctx);
                let cpw = cmds_rv.clone();
                Button::secondary("Document Password…")
                    .compact()
                    .at(0.0, row_h + row_gap)
                    .width(inner_w)
                    .on_click(move || push_cmd(&cpw, Cmd::PasswordOpen))
                    .render(ctx);
                let cst = cmds_rv.clone();
                Button::secondary("Workbook Statistics…")
                    .compact()
                    .at(0.0, 2.0 * (row_h + row_gap))
                    .width(inner_w)
                    .on_click(move || push_cmd(&cst, Cmd::Data(DataCmd::WorkbookStats)))
                    .render(ctx);
                if import_notes {
                    let on = open_notes.clone();
                    let ni = note_idx.clone();
                    Button::secondary("Import Notes")
                        .compact()
                        .at(0.0, 3.0 * (row_h + row_gap))
                        .width(inner_w)
                        .on_click(move || {
                            ni.set(0);
                            on.set(true);
                        })
                        .render(ctx);
                }
            });
        });
    });

    InspectorShell::new(
        s.chrome.inspector.clone(),
        insp_r,
        vec![format_tab, chart_pivot_tab, review_tab],
    )
    .render(ctx);
}

/// Renders the compact `26 px` bottom [`ZoomStatusBar`] with left mode/status,
/// quiet `Macros`/`Import Notes` chips, clickable `Avg / Count / Sum` summary
/// (`Side::Above`), and right Zoom HUD (`− [===o===] + 100% ▾ Fit`).
pub fn render_status_bar(
    s: &Sheets,
    ctx: &mut Ctx,
    w: f32,
    h: f32,
    status: String,
    macros: bool,
    import_notes: bool,
) {
    let sy = h - STATUS_H;
    let zoom_pct = s.zoom_percent();
    let target_z = (f64::from(zoom_pct) / 100.0).clamp(0.10, 4.0);
    if (s.chrome.zoom.zoom.get() - target_z).abs() > 0.004 {
        s.chrome.zoom.zoom.set(target_z);
    }

    let line = if status.is_empty() {
        let d = s.doc.borrow();
        let (r, c) = d.wb.extent(d.sheet);
        format!("{r} rows × {c} columns used")
    } else {
        status
    };

    let gs = s.grid.get_cloned();
    let mode: &'static str = gs
        .edit_mode()
        .map(|m| match m {
            pergola::widgets::EditMode::Enter => "Enter",
            pergola::widgets::EditMode::Edit => "Edit",
        })
        .or_else(|| gs.extending().then_some("Extend Selection"))
        .or_else(|| gs.end_mode().then_some("End Mode"))
        .unwrap_or("Ready");

    let recalc_pending = s.doc.borrow().wb.recalc_pending();
    let summary = s.selection_summary();
    let cmds_left = s.cmds.clone();
    let stats_at = s.stats_at.clone();
    let notes_open = s.import_notes_open.clone();
    let note_idx = s.import_note.clone();

    let cmds_zoom = s.cmds.clone();
    ZoomStatusBar::new(
        Rect::new(0.0, sy, w, STATUS_H),
        s.chrome.zoom.clone(),
        move |act| match act {
            ZoomAction::SetZoom(z) => {
                let p = (z * 100.0).round().clamp(10.0, 400.0) as u16;
                push_cmd(&cmds_zoom, Cmd::Zoom(p));
            }
            ZoomAction::ZoomIn => push_cmd(&cmds_zoom, Cmd::Data(DataCmd::ZoomIn)),
            ZoomAction::ZoomOut => push_cmd(&cmds_zoom, Cmd::Data(DataCmd::ZoomOut)),
            ZoomAction::FitPage | ZoomAction::FitWidth => {
                push_cmd(&cmds_zoom, Cmd::Data(DataCmd::ZoomSelection))
            }
        },
    )
    .compact()
    .show_fit_width(false)
    .left_slot(move |ctx, r| {
        let t = ctx.theme;
        let st_reg = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Regular,
            color: t.text_secondary(),
        };
        let st_bold = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Semibold,
            color: t.text_primary(),
        };
        let ty = r.y() + (r.h() - 16.0) * 0.5;
        let mut rx = r.x() + r.w();

        // Right-aligned items inside left slot: selection summary, recalc, macros, import notes.
        if let Some(sum) = &summary {
            let st_sum = TextStyle {
                family: font::SANS.into(),
                size: type_size::XS,
                weight: Weight::Regular,
                color: t.text_primary(),
            };
            let sw = Node::measure_text(sum, &st_sum).w.ceil() + 4.0;
            if rx - sw >= r.x() + 80.0 {
                rx -= sw;
                let hit = ctx.add(Node::Text {
                    rect: Rect::new(rx, ty, sw, 16.0),
                    content: sum.clone(),
                    style: st_sum,
                });
                let c = cmds_left.clone();
                ctx.on_click(hit, move || push_cmd(&c, Cmd::StatsMenu));
                ctx.tooltip(hit, "Customize Selection Summary");
                stats_at.set((rx, sy, sw));
                rx -= 12.0;
            }
        }

        if recalc_pending {
            let notice = "Calculating…";
            let nw = Node::measure_text(notice, &st_bold).w.ceil() + 2.0;
            if rx - nw >= r.x() + 60.0 {
                rx -= nw;
                ctx.add(Node::Text {
                    rect: Rect::new(rx, ty, nw, 16.0),
                    content: notice.into(),
                    style: TextStyle {
                        color: t.text_secondary(),
                        ..st_bold.clone()
                    },
                });
                rx -= 10.0;
            }
        }

        if macros {
            let notice = "Macros are inactive";
            let nw = Node::measure_text(notice, &st_bold).w.ceil() + 2.0;
            if rx - nw >= r.x() + 40.0 {
                rx -= nw;
                ctx.add(Node::Text {
                    rect: Rect::new(rx, ty, nw, 16.0),
                    content: notice.into(),
                    style: st_bold.clone(),
                });
                rx -= 10.0;
            }
        }

        if import_notes {
            let bh = (r.h() - 4.0).max(18.0);
            let bw = Button::ghost("Import Notes").height(bh).natural_width().ceil();
            if rx - bw >= r.x() + 40.0 {
                rx -= bw;
                let on = notes_open.clone();
                let ni = note_idx.clone();
                Button::ghost("Import Notes")
                    .at(rx, r.y() + 2.0)
                    .width(bw)
                    .height(bh)
                    .tooltip("View Import Notes")
                    .on_click(move || {
                        ni.set(0);
                        on.set(true);
                    })
                    .render(ctx);
                rx -= 8.0;
            }
        }

        // Left-aligned: status/extent text, then edit mode badge.
        let mut lx = r.x();
        let mode_w = Node::measure_text(mode, &st_bold).w.ceil() + 2.0;
        let line_full_w = Node::measure_text(&line, &st_reg).w.ceil() + 2.0;
        let avail_for_line = (rx - lx - mode_w - 12.0).max(0.0);
        if avail_for_line >= 20.0 {
            let lw = line_full_w.min(avail_for_line);
            ctx.add(Node::Text {
                rect: Rect::new(lx, ty, lw, 16.0),
                content: line.clone(),
                style: st_reg,
            });
            lx += lw + 10.0;
        }
        if lx + mode_w <= rx + 1.0 {
            ctx.add(Node::Text {
                rect: Rect::new(lx, ty, mode_w, 16.0),
                content: mode.into(),
                style: st_bold,
            });
        }
    })
    .render(ctx);
}

/// Renders the modal [`CommandPalette`] (`Ctrl+Shift+P`) when open.
pub fn render_command_palette(s: &Sheets, ctx: &mut Ctx, w: f32, h: f32) {
    if !s.chrome.palette.is_open() {
        return;
    }
    let entries = build_palette_entries(s);
    let cmds = s.cmds.clone();
    let press = s.link_press.clone();
    CommandPalette::new(s.chrome.palette.clone(), &entries, w, h, move |cmd| {
        if cmd == Cmd::Data(DataCmd::OpenLink) {
            press.set(pergola::clipboard::current_activation());
        }
        push_cmd(&cmds, cmd);
    })
    .placeholder("Type a Sheets command… (Enter to run, Esc to close)")
    .render(ctx);
}

/// Renders a compact `⋯` Sheet Actions button (`Side::Above`) beside the sheet tabs.
pub fn render_sheet_ops_button(s: &Sheets, ctx: &mut Ctx, x: f32, y: f32) {
    let cmds = s.cmds.clone();
    let sheet_count = s.doc.borrow().wb.sheet_count();
    let cur = s.doc.borrow().sheet;
    let items = vec![
        MenuItem::new("Rename Sheet…"),
        MenuItem::new("Duplicate Sheet"),
        MenuItem::new("Tab Color…"),
        MenuItem::new("Move Sheet Left").enabled(cur > 0).separated(),
        MenuItem::new("Move Sheet Right").enabled((cur as usize) + 1 < sheet_count),
        MenuItem::new("Hide Sheet").enabled(s.doc.borrow().wb.shown_sheets() > 1).separated(),
        MenuItem::new("Delete Sheet").enabled(sheet_count > 1),
    ];
    MenuButton::new("Sheet Options", s.chrome.sheet_ops_menu.clone(), items, move |i| {
        let cmd = match i {
            0 => Cmd::Tab(TabCmd::Rename),
            1 => Cmd::Data(DataCmd::DuplicateSheet),
            2 => Cmd::Tab(TabCmd::Coloring),
            3 => Cmd::Tab(TabCmd::MoveLeft),
            4 => Cmd::Tab(TabCmd::MoveRight),
            5 => Cmd::Data(DataCmd::HideSheet),
            _ => Cmd::Tab(TabCmd::Delete),
        };
        push_cmd(&cmds, cmd);
    })
    .icon(phosphor::DOTS_THREE, 14.0, None)
    .at(x, y)
    .width(24.0)
    .height(22.0)
    .side(PopupSide::Above)
    .align(PopupAlign::Start)
    .tooltip("Sheet Actions")
    .render(ctx);
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    use officina_chrome::{BorderPreset, INSPECTOR_WIDTH, RIBBON_COLLAPSED_H, RIBBON_EXPANDED_H};
    use officina_grid::style::Line;
    use pergola::app::App;
    use pergola::event::{Event, Key, KeyEventKind, Modifiers};
    use pergola::geom::{Point, Rect};
    use pergola::node::Node;
    use pergola::reactive::Mutable;
    use pergola::text_edit::TextEdit;
    use pergola::theme::Semantic;
    use pergola::widgets::{GridState, ScrollState};

    use super::*;
    use crate::app::{Cmd, Sheets, Ui, FORMULA_H, STATUS_H, TOOLBAR_H};
    use crate::doc::Doc;

    fn make_sheets(csv: &[u8], w: f32, h: f32) -> (Sheets, Arc<AtomicBool>) {
        let dirty = Arc::new(AtomicBool::new(true));
        let rev = Mutable::with_dirty(0u64, dirty.clone());
        let (mut doc, _) = Doc::from_csv("Budget.osheet", csv).unwrap();
        doc.wb.recalc();
        let s = Sheets::new(
            doc,
            rev.sibling(ScrollState::default()),
            rev.sibling(GridState::default()),
            rev.sibling(Ui::default()),
            rev,
            (w, h),
        );
        (s, dirty)
    }

    fn run_cmd(s: &Sheets, cmd: Cmd) {
        push_cmd(&s.cmds, cmd);
        let _ = s.take_cmds();
    }

    #[test]
    fn default_1280x720_canvas_exceeds_75_percent_and_ribbon_folds() {
        let (s, _) = make_sheets(b"Item,Value\nA,10\nB,20\n", 1280.0, 720.0);
        assert_eq!(TOOLBAR_H, RIBBON_EXPANDED_H);
        assert_eq!(TOOLBAR_H, 72.0);
        assert_eq!(FORMULA_H, 30.0);
        assert_eq!(crate::tabs::TABS_H, 28.0);
        assert_eq!(STATUS_H, 26.0);

        let r = s.work_rect(1280.0, 720.0);
        assert_eq!(r, Sheets::grid_rect(1280.0, 720.0));
        assert_eq!(r, Rect::new(0.0, 102.0, 1280.0, 564.0));
        let area = r.w() * r.h();
        let pct = area / (1280.0 * 720.0) * 100.0;
        assert!(pct >= 75.0, "default canvas {pct:.2}% must be >= 75.0%");

        // Folding the ribbon via Ctrl+F1 reclaims 40 px of canvas height.
        let ctrl_f1 = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::F(1),
            modifiers: Modifiers { ctrl: true, ..Default::default() },
            chars: String::new(),
        };
        assert!(s.handle_chrome_key(&ctrl_f1));
        assert!(s.chrome.ribbon.is_collapsed());
        assert_eq!(s.chrome.ribbon.height(), RIBBON_COLLAPSED_H);
        let folded = s.work_rect(1280.0, 720.0);
        assert_eq!(folded.y(), 62.0);
        assert_eq!(folded.h(), 604.0);

        // Unfold back and toggle Right Inspector (hidden by default -> 248 px when open).
        assert!(!s.chrome.inspector.is_open());
        assert!(s.handle_chrome_key(&ctrl_f1));
        assert!(!s.chrome.ribbon.is_collapsed());
        run_cmd(&s, Cmd::ToggleInspector);
        assert!(s.chrome.inspector.is_open());
        let with_insp = s.work_rect(1280.0, 720.0);
        assert_eq!(with_insp.w(), 1280.0 - INSPECTOR_WIDTH);
    }

    #[test]
    fn default_chrome_has_zero_solid_accent_fill_and_under_600_ops() {
        let (s, _) = make_sheets(b"Item,Value\nA,10\nB,20\n", 1280.0, 720.0);

        for theme in [Semantic::LIGHT, Semantic::DARK] {
            let (tree, _) = pergola::view::render(&s, theme);
            let accent_fill = theme.accent_fill();
            let accent_nodes: Vec<_> = tree
                .iter()
                .filter(|(_, n)| matches!(n, Node::Rect { fill, .. } if *fill == accent_fill))
                .collect();
            assert!(
                accent_nodes.is_empty(),
                "expected 0 solid accent_fill nodes in default chrome, found {}",
                accent_nodes.len()
            );

            // Count persistent chrome ops (Ribbon + Formula Bar + Sheet Tabs + ZoomStatusBar:
            // nodes in top chrome y < 102 or bottom chrome y >= 666).
            let grid_top = TOOLBAR_H + FORMULA_H;
            let grid_bot = 720.0 - STATUS_H - crate::tabs::TABS_H;
            let chrome_ops = tree
                .iter()
                .filter(|(_, n)| {
                    let r = n.rect();
                    // Exclude the root full-window backdrop (0, 0, 1280, 720) and grid body nodes.
                    let is_root = r.x() == 0.0 && r.y() == 0.0 && r.w() == 1280.0 && r.h() == 720.0;
                    !is_root && (r.y() + r.h() <= grid_top + 1.0 || r.y() >= grid_bot - 1.0)
                })
                .count();
            assert!(
                chrome_ops > 40 && chrome_ops < 600,
                "persistent chrome ops ({chrome_ops}) must be < 600"
            );
        }

        // Format Painter active state uses soft accent_bg/accent_fg — still 0 accent_fill!
        run_cmd(&s, Cmd::Data(DataCmd::FormatPainter));
        assert!(s.painter.borrow().is_some());
        let (tree, _) = pergola::view::render(&s, Semantic::LIGHT);
        let accent_fill = Semantic::LIGHT.accent_fill();
        assert_eq!(
            tree.iter()
                .filter(|(_, n)| matches!(n, Node::Rect { fill, .. } if *fill == accent_fill))
                .count(),
            0,
            "active Format Painter must not use solid accent_fill"
        );
    }

    #[test]
    fn command_palette_on_ctrl_shift_p_indexes_all_commands_and_preserves_ctrl_p() {
        let (s, _) = make_sheets(b"a,1\nb,2\n", 1280.0, 720.0);
        const CTRL: u8 = 0b0000_0001;
        const SHIFT: u8 = 0b0000_0010;
        const ALT: u8 = 0b0000_0100;

        // Ctrl+Shift+P opens Command Palette; Ctrl+P (no shift) still prints.
        assert_eq!(s.window_key(0x13, CTRL | SHIFT), Some(Cmd::TogglePalette));
        assert_eq!(s.window_key(0x13, CTRL), Some(Cmd::Print));
        assert_eq!(s.window_key(0x3a, CTRL), Some(Cmd::ToggleRibbon));
        assert_eq!(s.window_key(0x0c, CTRL | ALT), Some(Cmd::ToggleInspector));

        // Event::Key path opens Command Palette and indexes Format + Data commands.
        let ev = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Char,
            modifiers: Modifiers { ctrl: true, shift: true, ..Default::default() },
            chars: "P".into(),
        };
        assert!(!s.chrome.palette.is_open());
        assert!(s.handle_chrome_key(&ev));
        assert!(s.chrome.palette.is_open());

        let entries = build_palette_entries(&s);
        assert!(entries.len() > 200, "palette should index all 200+ Format + Data commands, got {}", entries.len());
        s.chrome.palette.query.set(TextEdit::new("goal seek"));
        let m = s.chrome.palette.matches(&entries);
        assert!(m.iter().any(|e| e.cmd == Cmd::Data(DataCmd::GoalSeek)));
        s.chrome.palette.query.set(TextEdit::new("double underline"));
        let m2 = s.chrome.palette.matches(&entries);
        assert!(m2.iter().any(|e| e.cmd == Cmd::Format(FormatCmd::DoubleUnderline)));

        // Down/Up/Enter navigation via handle_chrome_key (used by bin/atrium_sheets.rs
        // before TextField consumes navigation keys) selects and runs the command.
        s.chrome.palette.query.set(TextEdit::new("goal seek"));
        s.chrome.palette.selected.set(0);
        let down = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Down,
            modifiers: Modifiers::default(),
            chars: String::new(),
        };
        let up = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Up,
            modifiers: Modifiers::default(),
            chars: String::new(),
        };
        let enter = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Enter,
            modifiers: Modifiers::default(),
            chars: String::new(),
        };
        assert!(s.handle_chrome_key(&down));
        assert!(s.handle_chrome_key(&up));
        assert!(s.handle_chrome_key(&enter));
        assert!(!s.chrome.palette.is_open(), "Enter must close Command Palette");
        assert!(
            s.cmds.lock().unwrap().contains(&Cmd::Data(DataCmd::GoalSeek)),
            "Enter must enqueue the highlighted Command Palette action"
        );
        let _ = s.take_cmds();

        // Escape dismisses palette cleanly.
        assert!(s.handle_chrome_key(&ev));
        assert!(s.chrome.palette.is_open());
        let esc = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Escape,
            modifiers: Modifiers::default(),
            chars: String::new(),
        };
        assert!(s.handle_chrome_key(&esc));
        assert!(!s.chrome.palette.is_open());
    }

    #[test]
    fn sheets_native_shortcuts_ctrl_k_0_minus_plus_and_alt_zoom_are_preserved() {
        let (s, dirty) = make_sheets(b"A,B,C\n1,2,3\n4,5,6\n", 1280.0, 720.0);
        let mut app = App::new_with_flag(s.clone(), dirty);
        app.tick();

        // Focus the grid body (cell B2).
        let at = Point::new(140.0, TOOLBAR_H + FORMULA_H + 46.0);
        app.handle_event(Event::PointerDown { at });
        app.handle_event(Event::PointerUp { at });
        app.tick();

        let ctrl_key = |app: &mut App<Sheets>, ch: &str, shift: bool| {
            app.handle_event(Event::Key {
                kind: KeyEventKind::Down,
                key: Key::Char,
                modifiers: Modifiers { ctrl: true, shift, ..Default::default() },
                chars: ch.into(),
            });
            s.take_cmds();
            app.tick();
        };

        // Ctrl+K -> Insert Hyperlink (NOT Command Palette!).
        ctrl_key(&mut app, "k", false);
        assert!(!s.chrome.palette.is_open(), "Ctrl+K must NOT open Command Palette in Sheets");
        assert!(s.linking.get().is_some(), "Ctrl+K must open Hyperlink editor");
        run_cmd(&s, Cmd::Tab(TabCmd::LinkCancel));

        // Refocus grid.
        app.handle_event(Event::PointerDown { at });
        app.handle_event(Event::PointerUp { at });
        app.tick();

        // Ctrl+0 -> Hide Column.
        let cur_col = s.grid.get_cloned().cursor.1;
        ctrl_key(&mut app, "0", false);
        assert!(
            s.doc.borrow().wb.sheet(0).col_sizes.size(cur_col) <= 0.0,
            "Ctrl+0 must hide selected column"
        );
        s.doc.borrow_mut().undo();

        // Ctrl+- -> Delete Cells (Shift Up).
        let mut g = s.grid.get_cloned();
        g.select(1, 0);
        s.grid.set(g);
        ctrl_key(&mut app, "-", false);
        assert_eq!(s.doc.borrow().wb.value(0, 1, 0).display(), "4", "Ctrl+- must delete cell and shift up");

        // Ctrl++ -> Insert Cells (Shift Down).
        ctrl_key(&mut app, "+", true);
        assert_eq!(s.doc.borrow().wb.value(0, 1, 0).display(), "", "Ctrl++ must insert blank cell and shift down");
        assert_eq!(s.doc.borrow().wb.value(0, 2, 0).display(), "4");

        // Ctrl+Alt+= and Ctrl+Alt+- -> Zoom In / Zoom Out.
        const CTRL_ALT: u8 = 0b0000_0101;
        assert_eq!(s.window_key(0x2e, CTRL_ALT), Some(Cmd::Data(DataCmd::ZoomIn)));
        assert_eq!(s.window_key(0x2d, CTRL_ALT), Some(Cmd::Data(DataCmd::ZoomOut)));
    }

    #[test]
    fn border_zone_picker_zoom_status_bar_formula_bar_and_dedicated_sheet_tabs() {
        let (s, dirty) = make_sheets(b"Item,Qty\nA,10\nB,20\n", 1280.0, 720.0);
        run_cmd(&s, Cmd::Tab(TabCmd::Add));
        s.show_sheet(0);

        // 1. BorderZonePicker presets apply real cell borders.
        let mut g = s.grid.get_cloned();
        g.anchor = (0, 0);
        g.cursor = (1, 1);
        s.grid.set(g);
        run_cmd(&s, Cmd::BorderPreset(BorderPreset::All));
        assert_eq!(
            s.doc.borrow().wb.style(CellAddr::new(0, 0, 0)).borders[0].line,
            Line::Thin
        );
        run_cmd(&s, Cmd::BorderPreset(BorderPreset::ThickOuter));
        assert_eq!(
            s.doc.borrow().wb.style(CellAddr::new(0, 0, 0)).borders[0].line,
            Line::Thick
        );
        run_cmd(&s, Cmd::BorderPreset(BorderPreset::None));
        assert_eq!(
            s.doc.borrow().wb.style(CellAddr::new(0, 0, 0)).borders[0].line,
            Line::None
        );

        // Opening the Borders PanelButton renders the 3x3 BorderZonePicker popover.
        let mut app = App::new_with_flag(s.clone(), dirty);
        app.set_popups(true);
        s.chrome.border_popover.set(MenuState::opened(None));
        app.tick();
        assert!(app.tree().iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content == "More Borders…")));
        s.chrome.border_popover.set(MenuState::default());

        // 2. ZoomStatusBar renders in bottom 26 px and zoom commands sync cleanly.
        app.tick();
        let status_y = 720.0 - STATUS_H;
        assert!(app.tree().iter().any(|(_, n)| matches!(
            n,
            Node::Text { content, rect, .. } if content == "100%" && rect.y() >= status_y
        )));
        run_cmd(&s, Cmd::Zoom(150));
        app.tick();
        assert!(app.tree().iter().any(|(_, n)| matches!(
            n,
            Node::Text { content, rect, .. } if content == "150%" && rect.y() >= status_y
        )));

        // 3. Formula Bar: Name Box navigates and Formula input edits/commits.
        s.chrome.name_box_text.set(TextEdit::new("B4"));
        run_cmd(&s, Cmd::NameBoxGo);
        assert_eq!(s.grid.get_cloned().cursor, (3, 1));
        run_cmd(&s, Cmd::AutoAgg(1)); // AVERAGE of B2:B3 -> =AVERAGE(B2:B3) = 15
        assert_eq!(s.doc.borrow().wb.value(0, 3, 1).display(), "15");

        run_cmd(&s, Cmd::FormulaStartEdit);
        assert!(s.chrome.formula_editing.get());
        s.chrome.formula_text.set(TextEdit::new("=SUM(B2:B3)"));
        run_cmd(&s, Cmd::FormulaCommit);
        assert!(!s.chrome.formula_editing.get());
        assert_eq!(s.doc.borrow().wb.value(0, 3, 1).display(), "30");

        // 4. Bottom 28 px Sheet Tabs strip is NEVER hijacked by transient bars!
        let tabs_y = 720.0 - STATUS_H - crate::tabs::TABS_H;
        for open_bar in [
            Cmd::Tab(TabCmd::Rename),
            Cmd::Data(DataCmd::CustomSort),
            Cmd::Data(DataCmd::Comment),
            Cmd::Format(FormatCmd::Colors(true)),
            Cmd::Data(DataCmd::RowHeight),
        ] {
            run_cmd(&s, open_bar);
            app.tick();
            let has_sheet1 = app.tree().iter().any(|(_, n)| matches!(
                n,
                Node::Text { content, rect, .. } if content == "Sheet1" && rect.y() >= tabs_y
            ));
            let has_sheet2 = app.tree().iter().any(|(_, n)| matches!(
                n,
                Node::Text { content, rect, .. } if content == "Sheet2" && rect.y() >= tabs_y
            ));
            assert!(has_sheet1 && has_sheet2, "sheet tabs must remain visible while {open_bar:?} bar is open");
        }
    }

    #[test]
    fn ribbon_tabs_popovers_formula_bar_and_inspector_satisfy_geometric_invariants() {
        let (s, dirty) = make_sheets(b"Item,Qty\nA,10\nB,20\n", 1280.0, 720.0);
        let mut app = App::new_with_flag(s.clone(), dirty);
        app.set_popups(true);

        // 1. All 6 Ribbon tabs at 1280x720: zero overlap among Tier-2 interactive
        //    controls and vertical dividers, and every control stays in [0, 1280].
        for tab in 0..6usize {
            s.chrome.ribbon.active_tab.set(tab);
            let (tree, inter) = pergola::view::render(&s, Semantic::LIGHT);
            let mut items: Vec<(pergola::node::NodeId, Rect)> = Vec::new();
            for (id, node) in tree.iter() {
                let r = node.rect();
                let in_tier2 = r.y() >= 32.0 && r.y() + r.h() <= 72.0 && r.h() >= 14.0 && r.w() >= 1.0;
                if !in_tier2 {
                    continue;
                }
                let is_divider = matches!(node, Node::Rect { .. }) && r.w() <= 1.5 && r.h() >= 16.0;
                let is_interactive = inter.get(id).is_some_and(|i| i.on_click.is_some());
                if is_divider || is_interactive {
                    assert!(
                        r.x() >= 0.0 && r.x() + r.w() <= 1280.0,
                        "tab {tab} Tier-2 node {r:?} overflows 1280 px viewport"
                    );
                    items.push((id, r));
                }
            }
            assert!(!items.is_empty(), "tab {tab} must render Tier-2 controls");
            // Check pairwise: non-nested items must not overlap horizontally.
            for i in 0..items.len() {
                for j in (i + 1)..items.len() {
                    let (id_a, a) = items[i];
                    let (id_b, b) = items[j];
                    let a_in_b = a.x() >= b.x() - 0.5 && a.x() + a.w() <= b.x() + b.w() + 0.5;
                    let b_in_a = b.x() >= a.x() - 0.5 && b.x() + b.w() <= a.x() + a.w() + 0.5;
                    if a_in_b || b_in_a {
                        // Allow legitimate parent/child containment (e.g. SplitButton container).
                        continue;
                    }
                    let overlap_x = a.x().max(b.x()) < (a.x() + a.w()).min(b.x() + b.w()) - 0.5;
                    assert!(
                        !overlap_x,
                        "tab {tab} Tier-2 overlap between {id_a:?} {a:?} and {id_b:?} {b:?}"
                    );
                }
            }
        }

        // 2. Visual picker popovers (Chart Gallery, Sparklines, Cond. Format):
        //    every card caption and footer button stays strictly inside the popup rect
        //    and footer buttons do not overlap captions.
        let check_popover = |app: &mut App<Sheets>, tab: usize, pop: &Mutable<MenuState>, footer: Option<&str>| {
            s.chrome.ribbon.active_tab.set(tab);
            pop.set(MenuState::opened(None));
            app.tick();
            let tree = app.tree();
            let (pop_id, _) = tree
                .popups()
                .next()
                .expect("expected active popup surface");
            let pr = tree.get(pop_id).expect("popup root node").rect();
            let mut captions: Vec<(String, Rect)> = Vec::new();
            let mut footer_rect: Option<Rect> = None;
            for (nid, node) in tree.iter() {
                // Walk ancestors to check if node is inside this popup.
                let mut cur = Some(nid);
                let mut in_pop = false;
                while let Some(c) = cur {
                    if c == pop_id {
                        in_pop = true;
                        break;
                    }
                    cur = tree.parent_of(c);
                }
                if !in_pop || nid == pop_id {
                    continue;
                }
                if let Node::Text { content, rect, .. } = node {
                    assert!(
                        rect.x() >= pr.x() - 1.0
                            && rect.x() + rect.w() <= pr.x() + pr.w() + 1.0
                            && rect.y() >= pr.y() - 1.0
                            && rect.y() + rect.h() <= pr.y() + pr.h() + 1.0,
                        "popup text {content:?} {rect:?} clipped outside popup {pr:?}"
                    );
                    if footer == Some(content.as_str()) {
                        footer_rect = Some(*rect);
                    } else {
                        captions.push((content.clone(), *rect));
                    }
                }
            }
            assert!(!captions.is_empty(), "popover on tab {tab} must render captioned cards");
            if let Some(lbl) = footer {
                let fr = footer_rect.unwrap_or_else(|| panic!("missing footer {lbl:?}"));
                for (cap, cr) in &captions {
                    assert!(
                        cr.y() + cr.h() <= fr.y() + 0.5,
                        "caption {cap:?} {cr:?} overlaps footer {lbl:?} {fr:?}"
                    );
                }
            }
            pop.set(MenuState::default());
            app.tick();
        };
        check_popover(&mut app, 1, &s.chrome.chart_gallery, None);
        check_popover(&mut app, 1, &s.chrome.spark_popover, Some("Sparklines Options…"));
        check_popover(&mut app, 3, &s.chrome.cond_popover, Some("Manage Rules…"));

        // 3. Formula Bar: Name Box and Formula Editor TextFields stay strictly inside [72, 102].
        s.chrome.ribbon.active_tab.set(0);
        s.chrome.formula_editing.set(true);
        s.chrome.formula_text.set(TextEdit::new("=SUM(B2:B3)"));
        let (tree, inter) = pergola::view::render(&s, Semantic::LIGHT);
        let fb_top = TOOLBAR_H;
        let fb_bot = TOOLBAR_H + FORMULA_H;
        let mut found_nb = false;
        let mut found_fe = false;
        for (id, node) in tree.iter() {
            if let Node::Rect { rect, .. } = node {
                if inter.get(id).is_some_and(|i| i.focusable)
                    && rect.y() >= fb_top - 4.0
                    && rect.y() <= fb_bot
                    && rect.w() >= 90.0
                {
                    assert!(
                        rect.y() >= fb_top && rect.y() + rect.h() <= fb_bot,
                        "Formula Bar TextField {rect:?} escapes [{fb_top}, {fb_bot}]"
                    );
                    if (rect.w() - 96.0).abs() < 1.0 {
                        found_nb = true;
                    } else {
                        found_fe = true;
                    }
                }
            }
        }
        assert!(found_nb && found_fe, "expected both Name Box and Formula Editor inside Formula Bar");
        s.chrome.formula_editing.set(false);

        // 4. Right Inspector (Format, Chart, Review): every body widget stays within
        //    [1280 - INSPECTOR_WIDTH, 1280] and separate controls never overlap.
        s.chrome.inspector.set_open(true);
        let insp_left = 1280.0 - INSPECTOR_WIDTH;
        let insp_body_top = TOOLBAR_H + FORMULA_H + 32.0;
        for tab in 0..3usize {
            s.chrome.inspector.select_tab(tab);
            let (tree, inter) = pergola::view::render(&s, Semantic::LIGHT);
            let mut ctrls: Vec<(pergola::node::NodeId, Rect)> = Vec::new();
            for (id, node) in tree.iter() {
                let r = node.rect();
                let in_body = r.x() >= insp_left - 4.0 && r.y() >= insp_body_top;
                if !in_body {
                    continue;
                }
                if inter.get(id).is_some_and(|i| i.on_click.is_some()) {
                    assert!(
                        r.x() >= insp_left - 0.5 && r.x() + r.w() <= 1280.5,
                        "Inspector tab {tab} control {r:?} escapes [{insp_left}, 1280]"
                    );
                    ctrls.push((id, r));
                }
            }
            assert!(!ctrls.is_empty(), "Inspector tab {tab} must render interactive controls");
            for i in 0..ctrls.len() {
                for j in (i + 1)..ctrls.len() {
                    let (id_a, a) = ctrls[i];
                    let (id_b, b) = ctrls[j];
                    let a_in_b = a.x() >= b.x() - 0.5
                        && a.y() >= b.y() - 0.5
                        && a.x() + a.w() <= b.x() + b.w() + 0.5
                        && a.y() + a.h() <= b.y() + b.h() + 0.5;
                    let b_in_a = b.x() >= a.x() - 0.5
                        && b.y() >= a.y() - 0.5
                        && b.x() + b.w() <= a.x() + a.w() + 0.5
                        && b.y() + b.h() <= a.y() + a.h() + 0.5;
                    if a_in_b || b_in_a {
                        continue;
                    }
                    let overlap_x = a.x().max(b.x()) < (a.x() + a.w()).min(b.x() + b.w()) - 0.5;
                    let overlap_y = a.y().max(b.y()) < (a.y() + a.h()).min(b.y() + b.h()) - 0.5;
                    assert!(
                        !(overlap_x && overlap_y),
                        "Inspector tab {tab} overlap between {id_a:?} {a:?} and {id_b:?} {b:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn home_ribbon_fits_number_cluster_with_zero_overflow_at_1280x720() {
        let (s, _) = make_sheets(b"Region,Q1\nNorth,1200\n", 1280.0, 720.0);
        let (tree, _) = pergola::view::render(&s, Semantic::LIGHT);

        let tier2_texts: Vec<&str> = tree
            .iter()
            .filter_map(|(_, n)| match n {
                Node::Text { rect, content, .. }
                    if rect.y() >= 32.0 && rect.y() + rect.h() <= TOOLBAR_H + 1.0 =>
                {
                    Some(content.as_str())
                }
                _ => None,
            })
            .collect();

        // Full Number cluster ($, %, ,, .0←, .0→, General) + compact icon-only Format Painter fit on Tier 2.
        assert!(tier2_texts.contains(&","), "missing Comma Style button on Home Tier 2: {tier2_texts:?}");
        assert!(tier2_texts.contains(&".0←"), "missing Increase Decimal button on Home Tier 2: {tier2_texts:?}");
        assert!(tier2_texts.contains(&".0→"), "missing Decrease Decimal button on Home Tier 2: {tier2_texts:?}");
        assert!(tier2_texts.contains(&"General"), "missing General number format dropdown on Home Tier 2: {tier2_texts:?}");
        let fp_glyph = phosphor::PAINT_ROLLER.to_string();
        assert!(tier2_texts.contains(&fp_glyph.as_str()), "missing Format Painter icon on Home Tier 2");
        assert!(
            !tier2_texts.contains(&"Format Painter"),
            "Format Painter on Home Tier 2 should be compact icon-only"
        );
        // Zero `...` overflow button on Home Tier 2 at 1280px width.
        let overflow_glyph = phosphor::DOTS_THREE.to_string();
        assert!(
            !tier2_texts.contains(&overflow_glyph.as_str()),
            "Home Tier 2 must not overflow at 1280px width: {tier2_texts:?}"
        );
    }
}
