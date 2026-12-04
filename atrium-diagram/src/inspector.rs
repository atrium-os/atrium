//! Right-hand contextual **Inspector Panel**
//! (`docs/spec/officina-diagram.md` §5.3, §5.6, §6.4).
//!
//! Covers Style (curated Fill swatches, None/Gradient/Hatch cycler, Stroke
//! swatches, stroke width `-`/`+`, Dash cycler, Begin/End Visio 0..45 arrow
//! cyclers, Opacity `-`/`+`), Geometry/Transform (`X`/`Y`/`W`/`H`/`Angle`
//! `-15°`/`+15°`, FlipX/FlipY, Layers), 1D Connector Routing (`Orthogonal`/
//! `Straight`/`Curved`, Line Jump override, Clear Manual Waypoints), typed
//! Shape Data (`Property`) Add/Edit/Remove CRUD, and a collapsible ShapeSheet
//! cell viewer/formula editor drawer with live reactive recalculation.

use officina_chrome::{
    officina_palette, officina_theme_presets, AlignAction, AlignDistributeGrid, ArrowEnd,
    ArrowheadKind, ArrowheadPicker, DashPatternPicker, DashStyle, FillMode, FillStrokePanel,
    FillStrokeState, InspectorSection, InspectorShell, InspectorState as ChromeInspectorState,
    InspectorTab, StrokeWeightPicker, ThemePaletteCard, INSPECTOR_WIDTH,
};
use officina_diagram::boolean::BoolOp;
use officina_diagram::diff::{ChangeKind, DiagramDiff, ShapeChangeDetail};
use officina_diagram::layout::{
    AlignMode, DistributeAxis, LayoutAlgorithm, LayoutDir, LayoutOptions, MatchSizeMode,
};
use officina_diagram::mindmap::is_mind_map_shape;
use officina_diagram::model::{
    Cell, Color, DashPattern, DataGraphicRule, Diagram, Fill, GradientStop, HatchPattern, Page,
    PropType, Shape, ShapeId, ShapeProperty, Theme,
};
use officina_diagram::ops::DiagramOp;
use officina_diagram::richtext::{
    apply_rich_text_style_ops, format_inline_rich_text, RichTextPatch, BULLET_PREFIX,
};
use officina_diagram::routing::{self, LineRouteExt, RouteStyle, MANUAL_WAYPOINTS_CELL};
use officina_diagram::shapesheet;
use officina_diagram::swimlanes::SwimlaneOrientation;
use officina_diagram::table::{find_table_for_shape, read_table_grid, CELL_TABLE_COL, CELL_TABLE_ID, CELL_TABLE_ROLE, CELL_TABLE_ROW};
use officina_diagram::themes::{builtin_themes, find_builtin_theme};
use officina_diagram::timeline::find_timeline_bar_for_shape;
use officina_diagram::units::Unit;
use officina_diagram::validate::{Severity, ValidationIssue};
use pergola::geom::{Rect, Size};
use pergola::node::{Node, TextStyle};
use pergola::reactive::Mutable;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, space, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{
    phosphor, Button, ColorSwatchGrid, SegmentItem, Segmented, Stepper, TextField,
};

use crate::doc::{DataGraphicKind, Doc};

pub const INSPECTOR_W: f32 = INSPECTOR_WIDTH;

/// Curated representative Visio arrowheads spanning `0..=45` (`0` = none).
pub const CURATED_ARROWS: &[u8] = &[0, 1, 4, 5, 10, 13, 16, 22, 24, 27, 29, 39, 45];

/// Curated Fill color swatches (`(label, RGB)`).
pub const FILL_SWATCHES: &[(&str, (u8, u8, u8))] = &[
    ("Wht", (0xFF, 0xFF, 0xFF)),
    ("Blu", (0xDB, 0xEA, 0xFE)),
    ("Grn", (0xDC, 0xFC, 0xE7)),
    ("Amb", (0xFE, 0xF3, 0xC7)),
    ("Ros", (0xFF, 0xE4, 0xE6)),
    ("Vio", (0xED, 0xE9, 0xFE)),
];

/// Curated Stroke color swatches (`(label, RGB)`).
pub const STROKE_SWATCHES: &[(&str, (u8, u8, u8))] = &[
    ("Ink", (0x1F, 0x29, 0x37)),
    ("Blu", (0x25, 0x63, 0xEB)),
    ("Grn", (0x16, 0xA3, 0x4A)),
    ("Amb", (0xD9, 0x77, 0x06)),
    ("Red", (0xDC, 0x26, 0x26)),
];

/// Interactive inline-edit and visual-picker state owned by `DiagramApp` for the right-hand inspector.
#[derive(Clone)]
pub struct InspectorState {
    pub shell: ChromeInspectorState,
    pub fill_panel: FillStrokeState,
    pub stroke_swatch_cursor: Mutable<usize>,
    pub stroke_w_cursor: Mutable<usize>,
    pub dash_cursor: Mutable<usize>,
    pub beg_arrow_cursor: Mutable<usize>,
    pub end_arrow_cursor: Mutable<usize>,
    pub editing_prop: Option<(ShapeId, usize)>,
    pub prop_value_edit: Mutable<TextEdit>,
    pub editing_cell: Option<(ShapeId, String)>,
    pub cell_formula_edit: Mutable<TextEdit>,
    pub editing_comment: Option<u32>,
    pub comment_edit: Mutable<TextEdit>,
    pub editing_hyperlink: Option<ShapeId>,
    pub hyperlink_edit: Mutable<TextEdit>,
    pub editing_table_cell: Option<(ShapeId, usize, usize)>,
    pub table_cell_edit: Mutable<TextEdit>,
}

impl InspectorState {
    pub fn new(dirty: std::sync::Arc<std::sync::atomic::AtomicBool>) -> Self {
        InspectorState {
            shell: ChromeInspectorState::with_dirty(false, dirty.clone()),
            fill_panel: FillStrokeState::with_dirty(1.0, dirty.clone()),
            stroke_swatch_cursor: Mutable::with_dirty(0, dirty.clone()),
            stroke_w_cursor: Mutable::with_dirty(1, dirty.clone()),
            dash_cursor: Mutable::with_dirty(0, dirty.clone()),
            beg_arrow_cursor: Mutable::with_dirty(0, dirty.clone()),
            end_arrow_cursor: Mutable::with_dirty(0, dirty.clone()),
            editing_prop: None,
            prop_value_edit: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            editing_cell: None,
            cell_formula_edit: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            editing_comment: None,
            comment_edit: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            editing_hyperlink: None,
            hyperlink_edit: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            editing_table_cell: None,
            table_cell_edit: Mutable::with_dirty(TextEdit::new(""), dirty),
        }
    }

    pub fn clear_edits(&mut self) {
        self.editing_prop = None;
        self.editing_cell = None;
        self.editing_comment = None;
        self.editing_hyperlink = None;
        self.editing_table_cell = None;
    }

    pub fn is_editing(&self) -> bool {
        self.editing_prop.is_some()
            || self.editing_cell.is_some()
            || self.editing_comment.is_some()
            || self.editing_hyperlink.is_some()
            || self.editing_table_cell.is_some()
    }
}

/// One row displayed in the collapsible ShapeSheet inspector drawer.
#[derive(Debug, Clone, PartialEq)]
pub struct ShapeSheetRow {
    pub name: String,
    pub value_text: String,
    pub formula: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InspectorAction {
    SetFill(Option<(u8, u8, u8)>),
    SetFillMode(FillMode),
    CycleFillStyle,
    SetStrokeColor((u8, u8, u8)),
    SetStrokeWidth(f64),
    AdjustStrokeWidth(f64),
    SetDash(DashPattern),
    CycleDash,
    CycleBeginArrow,
    CycleEndArrow,
    SetBeginArrow(u8),
    SetEndArrow(u8),
    SetOpacity(f32),
    AdjustOpacity(f32),
    NudgeGeom {
        dx: f64,
        dy: f64,
        dw: f64,
        dh: f64,
        dangle_deg: f64,
    },
    SetGeom {
        pin_x: Option<f64>,
        pin_y: Option<f64>,
        width: Option<f64>,
        height: Option<f64>,
        angle_deg: Option<f64>,
    },
    FlipX,
    FlipY,
    SetRouteStyle(RouteStyle, LineRouteExt),
    SetLineJump(Option<u8>),
    CycleLineJump,
    ClearManualWaypoints,
    ToggleShapeLayer(u32),
    AddShapeProperty,
    BeginEditShapeProperty(usize),
    CommitShapeProperty { index: usize, value: String },
    CancelEditShapeProperty,
    DeleteShapeProperty(usize),
    ToggleShapeSheet,
    BeginEditShapeSheetCell(String),
    CommitShapeSheetFormula { cell_name: String, formula: String },
    CancelEditShapeSheetCell,
    AddUserCell,
    AutoLayout(LayoutAlgorithm),
    Align(AlignMode),
    Distribute(DistributeAxis),
    MatchSize(MatchSizeMode),
    FitPageToContent,
    Boolean(BoolOp),
    ApplyTheme(&'static str),
    ToggleDataGraphic(DataGraphicKind),
    ClearDataGraphics,
    InsertSwimlane(SwimlaneOrientation),
    AddSwimlane,
    AddOrgSubordinate,
    AddComment,
    BeginEditComment(u32),
    CommitComment { comment_id: u32, text: String },
    CancelEditComment,
    ToggleCommentResolved(u32),
    DeleteComment(u32),
    BeginEditHyperlink,
    CommitHyperlink { target: String },
    CancelEditHyperlink,
    ClearHyperlink,
    JumpHyperlink,
    AddHorizontalGuide,
    AddVerticalGuide,
    ClearGuides,
    SaveSelectionAsMaster,
    PropagateMasterStyle,
    InsertLegend,
    InsertBomTable,
    InsertMindMap,
    AddMindMapChild,
    AddMindMapSibling,
    InsertTimeline,
    AddTimelineMilestone,
    RichTextToggleBold,
    RichTextToggleItalic,
    RichTextToggleUnderline,
    RichTextToggleBullet,
    RichTextFontSizeDelta(f64),
    RichTextSetFontSize(f64),
    RichTextSetColor((u8, u8, u8)),
    InsertTable,
    AddTableRow,
    AddTableCol,
    BeginEditTableCell {
        table_id: ShapeId,
        row: usize,
        col: usize,
    },
    CommitTableCell {
        table_id: ShapeId,
        row: usize,
        col: usize,
        text: String,
    },
    CancelEditTableCell,
}

/// Converts a linear Pergola [`pergola::Color`] back to sRGB `(r, g, b)` bytes.
pub fn pergola_to_srgb(c: pergola::Color) -> (u8, u8, u8) {
    let to_u8 = |lin: f32| -> u8 {
        let v = lin.clamp(0.0, 1.0);
        let s = if v <= 0.003_130_8 {
            v * 12.92
        } else {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        };
        (s.clamp(0.0, 1.0) * 255.0).round() as u8
    };
    (to_u8(c.r), to_u8(c.g), to_u8(c.b))
}

/// Converts an `officina_diagram::model::Color` to a linear [`pergola::Color`].
pub fn model_color_to_pergola(c: Color) -> pergola::Color {
    let theme = Theme::default();
    crate::render::rgba(c.resolve(&theme, &[]))
}

/// Maps `officina_diagram::model::DashPattern` to `officina_chrome::DashStyle`.
pub fn dash_to_chrome(d: &DashPattern) -> DashStyle {
    match d {
        DashPattern::Solid => DashStyle::Solid,
        DashPattern::Dash => DashStyle::Dash,
        DashPattern::Dot => DashStyle::Dot,
        DashPattern::DashDot | DashPattern::DashDotDot => DashStyle::DashDot,
        DashPattern::LongDash => DashStyle::LongDash,
        DashPattern::Custom(_, _) => DashStyle::Dash,
    }
}

/// Maps `officina_chrome::DashStyle` to `officina_diagram::model::DashPattern`.
pub fn chrome_to_dash(d: DashStyle) -> DashPattern {
    match d {
        DashStyle::Solid => DashPattern::Solid,
        DashStyle::Dash => DashPattern::Dash,
        DashStyle::Dot => DashPattern::Dot,
        DashStyle::DashDot => DashPattern::DashDot,
        DashStyle::LongDash => DashPattern::LongDash,
    }
}

/// Maps Visio `0..=45` arrowhead ID to `officina_chrome::ArrowheadKind`.
pub fn arrow_to_chrome(id: u8) -> ArrowheadKind {
    match id {
        0 => ArrowheadKind::None,
        1..=3 => ArrowheadKind::OpenChevron,
        4..=9 => ArrowheadKind::SolidTriangle,
        10..=12 => ArrowheadKind::Circle,
        13..=19 => ArrowheadKind::Stealth,
        20..=23 => ArrowheadKind::Diamond,
        24..=26 => ArrowheadKind::Bar,
        _ => ArrowheadKind::CrowsFoot,
    }
}

/// Maps `officina_chrome::ArrowheadKind` to a canonical Visio arrowhead ID.
pub fn chrome_to_arrow(kind: ArrowheadKind) -> u8 {
    match kind {
        ArrowheadKind::None => 0,
        ArrowheadKind::OpenChevron => 1,
        ArrowheadKind::SolidTriangle => 4,
        ArrowheadKind::Stealth => 13,
        ArrowheadKind::Diamond => 22,
        ArrowheadKind::Circle => 10,
        ArrowheadKind::Bar => 24,
        ArrowheadKind::CrowsFoot => 29,
    }
}

/// Maps a shape's `Option<&Fill>` to `officina_chrome::FillMode` + display color.
pub fn fill_to_chrome(fill: Option<&Fill>) -> (FillMode, Option<pergola::Color>) {
    match fill {
        None => (FillMode::Solid, Some(crate::render::rgb(0xFFFFFF))),
        Some(Fill::None) => (FillMode::None, None),
        Some(Fill::Solid(c)) => (FillMode::Solid, Some(model_color_to_pergola(*c))),
        Some(Fill::Linear { stops, .. }) => (
            FillMode::Linear,
            stops.last().map(|s| model_color_to_pergola(s.color)),
        ),
        Some(Fill::Radial { stops, .. }) => (
            FillMode::Radial,
            stops.last().map(|s| model_color_to_pergola(s.color)),
        ),
        Some(Fill::Hatch { fg, .. }) => (FillMode::Solid, Some(model_color_to_pergola(*fg))),
        Some(Fill::Picture { .. }) => (FillMode::Solid, None),
    }
}

/// Returns the next curated Visio arrowhead id in `0..=45` after `cur`.
pub fn next_arrow(cur: u8) -> u8 {
    match CURATED_ARROWS.iter().position(|&a| a == cur) {
        Some(pos) => CURATED_ARROWS[(pos + 1) % CURATED_ARROWS.len()],
        None => CURATED_ARROWS
            .iter()
            .copied()
            .find(|&a| a > cur)
            .unwrap_or(0),
    }
}

/// Collects the ordered key ShapeSheet cells (`PinX`, `PinY`, `Width`, `Height`,
/// `Angle`, `BeginX`, `EndX`, `TxtPinX`, plus custom `User.*`/`Prop.*` cells)
/// with both their evaluated display value `V` and formula `F`.
pub fn shapesheet_rows(sh: &Shape) -> Vec<ShapeSheetRow> {
    let mut rows = Vec::new();
    let mut seen = std::collections::HashSet::new();

    let cell_formula = |name: &str| -> String {
        sh.cells
            .get(name)
            .and_then(|c| c.formula.as_deref())
            .unwrap_or("")
            .to_string()
    };

    let push_builtin =
        |rows: &mut Vec<ShapeSheetRow>,
         seen: &mut std::collections::HashSet<String>,
         name: &str,
         val_text: String| {
            seen.insert(name.to_ascii_lowercase());
            rows.push(ShapeSheetRow {
                name: name.to_string(),
                value_text: val_text,
                formula: cell_formula(name),
            });
        };

    push_builtin(&mut rows, &mut seen, "PinX", format!("{:.3} in", sh.xform.pin_x));
    push_builtin(&mut rows, &mut seen, "PinY", format!("{:.3} in", sh.xform.pin_y));
    push_builtin(&mut rows, &mut seen, "Width", format!("{:.3} in", sh.xform.width));
    push_builtin(&mut rows, &mut seen, "Height", format!("{:.3} in", sh.xform.height));
    push_builtin(
        &mut rows,
        &mut seen,
        "Angle",
        format!("{:.1}°", sh.xform.angle.to_degrees()),
    );
    if let Some(l) = sh.line_1d {
        push_builtin(&mut rows, &mut seen, "BeginX", format!("{:.3} in", l.begin_x));
        push_builtin(&mut rows, &mut seen, "EndX", format!("{:.3} in", l.end_x));
    }
    let txt_pin_x = sh.text.xform.as_ref().map_or(sh.xform.width * 0.5, |tx| tx.pin_x);
    push_builtin(
        &mut rows,
        &mut seen,
        "TxtPinX",
        format!("{:.3} in", txt_pin_x),
    );

    // Custom User.*, Prop.*, and any remaining explicit cells on the shape.
    for (k, cell) in &sh.cells {
        if cell.del || !seen.insert(k.to_ascii_lowercase()) {
            continue;
        }
        let val_text = match &cell.val {
            officina_diagram::model::CellVal::Empty => "—".to_string(),
            officina_diagram::model::CellVal::Num(v) => format!("{v:.3}"),
            officina_diagram::model::CellVal::Str(s) => s.clone(),
            officina_diagram::model::CellVal::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        };
        rows.push(ShapeSheetRow {
            name: k.clone(),
            value_text: val_text,
            formula: cell.formula.clone().unwrap_or_default(),
        });
    }

    // Surface Shape Data properties as `Prop.<name>` rows when not already present in `sh.cells`.
    for prop in &sh.properties {
        let key = format!("Prop.{}", prop.name);
        if seen.insert(key.to_ascii_lowercase()) {
            rows.push(ShapeSheetRow {
                name: key,
                value_text: prop.value.clone(),
                formula: String::new(),
            });
        }
    }

    rows
}

/// Adds or updates a typed Shape Data (`Property`) row on `shape_id` via an undoable op.
pub fn upsert_shape_property(doc: &mut Doc, shape_id: ShapeId, prop: ShapeProperty) -> bool {
    let Some(page_id) = doc.current_page_id() else {
        return false;
    };
    let Some(mut shape) = doc.current_page().and_then(|p| p.shape(shape_id)).cloned() else {
        return false;
    };
    if let Some(existing) = shape.properties.iter_mut().find(|p| p.name == prop.name) {
        *existing = prop;
    } else {
        shape.properties.push(prop);
    }
    doc.run(
        "Edit Shape Data",
        vec![DiagramOp::SetShape {
            page_id,
            shape: Box::new(shape),
        }],
    );
    true
}

/// Updates the value of Shape Data property at `index` on `shape_id` via an undoable op.
pub fn update_shape_property_value(
    doc: &mut Doc,
    shape_id: ShapeId,
    index: usize,
    value: String,
) -> bool {
    let Some(page_id) = doc.current_page_id() else {
        return false;
    };
    let Some(mut shape) = doc.current_page().and_then(|p| p.shape(shape_id)).cloned() else {
        return false;
    };
    let Some(prop) = shape.properties.get_mut(index) else {
        return false;
    };
    if prop.value == value {
        return false;
    }
    prop.value = value;
    doc.run(
        "Edit Shape Data",
        vec![DiagramOp::SetShape {
            page_id,
            shape: Box::new(shape),
        }],
    );
    true
}

/// Removes Shape Data property at `index` on `shape_id` via an undoable op.
pub fn remove_shape_property(doc: &mut Doc, shape_id: ShapeId, index: usize) -> bool {
    let Some(page_id) = doc.current_page_id() else {
        return false;
    };
    let Some(mut shape) = doc.current_page().and_then(|p| p.shape(shape_id)).cloned() else {
        return false;
    };
    if index >= shape.properties.len() {
        return false;
    }
    shape.properties.remove(index);
    doc.run(
        "Delete Shape Data",
        vec![DiagramOp::SetShape {
            page_id,
            shape: Box::new(shape),
        }],
    );
    true
}

/// Sets a ShapeSheet cell formula on `shape_id` via an atomic undoable transaction
/// (capturing any evaluated `xform` / `line_1d` updates so Undo restores exact geometry)
/// and runs reactive dirty recalculation on the page.
pub fn set_shapesheet_formula(
    doc: &mut Doc,
    shape_id: ShapeId,
    cell_name: &str,
    formula: &str,
) -> bool {
    let trimmed_name = cell_name.trim();
    let trimmed_formula = formula.trim();
    if trimmed_name.is_empty()
        || trimmed_name.len() > officina_diagram::model::MAX_NAME_BYTES
        || trimmed_formula.len() > officina_diagram::model::MAX_FORMULA_BYTES
    {
        return false;
    }
    let Some(page_id) = doc.current_page_id() else {
        return false;
    };
    let Some(page_clone) = doc.current_page().cloned() else {
        return false;
    };
    let Some(orig_shape) = page_clone.shape(shape_id).cloned() else {
        return false;
    };

    let unit = match trimmed_name.to_ascii_lowercase().as_str() {
        "angle" | "txtangle" => Unit::Rad,
        "flipx" | "flipy" => Unit::Bool,
        _ => Unit::In,
    };
    let cell = Cell::formula(0.0, unit, trimmed_formula);

    // Pre-simulate recalc on a single-page copy so any side-effect on `xform` or `line_1d`
    // is recorded explicitly in the same undoable transaction (making Undo byte-exact).
    let mut sim = Diagram::new();
    sim.theme = doc.diagram.theme.clone();
    sim.palette = doc.diagram.palette.clone();
    sim.style_sheets = doc.diagram.style_sheets.clone();
    sim.masters = doc.diagram.masters.clone();
    sim.pages = vec![page_clone];
    if let Some(sh) = sim.pages[0].shape_mut(shape_id) {
        sh.cells.insert(trimmed_name.to_string(), cell.clone());
    }
    let _ = shapesheet::recalc_dirty(&mut sim, 0, &[(shape_id, trimmed_name.to_string())]);
    let mut ops = vec![DiagramOp::SetShapeCell {
        page_id,
        shape_id,
        name: trimmed_name.to_string(),
        cell: Some(
            sim.pages[0]
                .shape(shape_id)
                .and_then(|s| s.cells.get(trimmed_name))
                .cloned()
                .unwrap_or(cell),
        ),
    }];
    if let Some(sim_sh) = sim.pages[0].shape(shape_id) {
        if sim_sh.xform != orig_shape.xform {
            ops.push(DiagramOp::SetShapeXform {
                page_id,
                shape_id,
                xform: sim_sh.xform,
            });
        }
        if sim_sh.line_1d != orig_shape.line_1d {
            ops.push(DiagramOp::SetShapeLine1D {
                page_id,
                shape_id,
                line_1d: sim_sh.line_1d,
            });
        }
    }
    doc.run_with_reroute("Edit ShapeSheet Cell", ops, &[shape_id]);
    let _ = shapesheet::recalc_dirty(
        &mut doc.diagram,
        doc.page_idx,
        &[(shape_id, trimmed_name.to_string())],
    );
    true
}

fn fill_base_color(fill: Option<&Fill>) -> Color {
    match fill {
        Some(Fill::Solid(c)) => *c,
        Some(Fill::Linear { stops, .. }) | Some(Fill::Radial { stops, .. }) => {
            stops.first().map_or(Color::rgb(0xDB, 0xEA, 0xFE), |s| s.color)
        }
        Some(Fill::Hatch { fg, .. }) => *fg,
        _ => Color::rgb(0xDB, 0xEA, 0xFE),
    }
}

/// Applies an [`InspectorAction`] to the currently selected shapes on the active page.
pub fn apply_action(
    doc: &mut Doc,
    selected: &[ShapeId],
    action: InspectorAction,
    shapesheet_open: &mut bool,
    state: Option<&mut InspectorState>,
) -> bool {
    match &action {
        InspectorAction::ToggleShapeSheet => {
            *shapesheet_open = !*shapesheet_open;
            return true;
        }
        InspectorAction::CancelEditShapeProperty => {
            if let Some(st) = state {
                st.editing_prop = None;
            }
            return true;
        }
        InspectorAction::CancelEditShapeSheetCell => {
            if let Some(st) = state {
                st.editing_cell = None;
            }
            return true;
        }
        InspectorAction::BeginEditShapeProperty(idx) => {
            if let (Some(&sid), Some(st)) = (selected.first(), state) {
                if let Some(val) = doc
                    .current_page()
                    .and_then(|p| p.shape(sid))
                    .and_then(|s| s.properties.get(*idx))
                    .map(|p| p.value.clone())
                {
                    st.editing_cell = None;
                    st.editing_prop = Some((sid, *idx));
                    st.prop_value_edit.set(TextEdit::new(&val));
                    return true;
                }
            }
            return false;
        }
        InspectorAction::CommitShapeProperty { index, value } => {
            if let Some(st) = state {
                st.editing_prop = None;
            }
            if let Some(&sid) = selected.first() {
                return update_shape_property_value(doc, sid, *index, value.clone());
            }
            return false;
        }
        InspectorAction::BeginEditShapeSheetCell(name) => {
            if let (Some(&sid), Some(st)) = (selected.first(), state) {
                if let Some(sh) = doc.current_page().and_then(|p| p.shape(sid)) {
                    let initial = sh
                        .cells
                        .get(name)
                        .and_then(|c| c.formula.clone())
                        .unwrap_or_else(|| match name.to_ascii_lowercase().as_str() {
                            "pinx" => format!("{:.4}", sh.xform.pin_x),
                            "piny" => format!("{:.4}", sh.xform.pin_y),
                            "width" => format!("{:.4}", sh.xform.width),
                            "height" => format!("{:.4}", sh.xform.height),
                            "angle" => format!("{:.2} deg", sh.xform.angle.to_degrees()),
                            "beginx" => format!("{:.4}", sh.line_1d.map_or(0.0, |l| l.begin_x)),
                            "endx" => format!("{:.4}", sh.line_1d.map_or(0.0, |l| l.end_x)),
                            "txtpinx" => format!(
                                "{:.4}",
                                sh.text.xform.as_ref().map_or(sh.xform.width * 0.5, |tx| tx.pin_x)
                            ),
                            _ => String::new(),
                        });
                    st.editing_prop = None;
                    st.editing_cell = Some((sid, name.clone()));
                    st.cell_formula_edit.set(TextEdit::new(&initial));
                    *shapesheet_open = true;
                    return true;
                }
            }
            return false;
        }
        InspectorAction::CommitShapeSheetFormula { cell_name, formula } => {
            if let Some(st) = state {
                st.editing_cell = None;
            }
            if let Some(&sid) = selected.first() {
                return set_shapesheet_formula(doc, sid, cell_name, formula);
            }
            return false;
        }
        InspectorAction::AddUserCell => {
            if let Some(&sid) = selected.first() {
                let next_idx = doc
                    .current_page()
                    .and_then(|p| p.shape(sid))
                    .map(|s| {
                        s.cells
                            .keys()
                            .filter(|k| k.starts_with("User."))
                            .count()
                            + 1
                    })
                    .unwrap_or(1);
                let name = format!("User.Expr{next_idx}");
                let ok = set_shapesheet_formula(doc, sid, &name, "Width * 2");
                if ok {
                    *shapesheet_open = true;
                    if let Some(st) = state {
                        st.editing_prop = None;
                        st.editing_cell = Some((sid, name));
                        st.cell_formula_edit.set(TextEdit::new("Width * 2"));
                    }
                }
                return ok;
            }
            return false;
        }
        InspectorAction::AutoLayout(algo) => {
            return match doc.auto_layout(*algo, LayoutOptions::default()) {
                Ok(changed) => changed,
                Err(e) => {
                    doc.status = format!("Layout failed: {e}");
                    true
                }
            };
        }
        InspectorAction::FitPageToContent => {
            return doc.fit_page_to_content(0.5);
        }
        InspectorAction::Align(mode) => {
            return doc.align_shapes(selected, *mode);
        }
        InspectorAction::Distribute(axis) => {
            return doc.distribute_shapes(selected, *axis);
        }
        InspectorAction::MatchSize(mode) => {
            return doc.match_size(selected, *mode);
        }
        InspectorAction::Boolean(op) => {
            return match doc.boolean_shapes(selected, *op) {
                Ok(_) => true,
                Err(e) => {
                    doc.status = format!("Boolean op failed: {e}");
                    true
                }
            };
        }
        InspectorAction::ApplyTheme(theme_id) => {
            if let Some(preset) = find_builtin_theme(theme_id) {
                return doc.apply_theme(&preset);
            }
            return false;
        }
        InspectorAction::ToggleDataGraphic(kind) => {
            if let Some(&sid) = selected.first() {
                return doc.toggle_data_graphic(sid, *kind);
            }
            return false;
        }
        InspectorAction::ClearDataGraphics => {
            if let Some(&sid) = selected.first() {
                return doc.clear_data_graphics(sid);
            }
            return false;
        }
        InspectorAction::InsertSwimlane(orientation) => {
            return match doc.insert_cross_functional_swimlane(*orientation) {
                Ok(_) => true,
                Err(e) => {
                    doc.status = format!("Swimlane error: {e}");
                    true
                }
            };
        }
        InspectorAction::AddSwimlane => {
            return match doc.add_swimlane_to_pool(selected.first().copied(), None) {
                Ok(_) => true,
                Err(e) => {
                    doc.status = format!("Add swimlane error: {e}");
                    true
                }
            };
        }
        InspectorAction::AddOrgSubordinate => {
            if let Some(&mgr_id) = selected.first() {
                return match doc.add_org_subordinate(mgr_id, None, None) {
                    Ok(_) => true,
                    Err(e) => {
                        doc.status = format!("Org subordinate error: {e}");
                        true
                    }
                };
            }
            doc.status = "Select a manager shape to add a subordinate.".into();
            return true;
        }
        InspectorAction::AddComment => {
            let sid = selected.first().copied();
            let pos = doc
                .current_page()
                .map(|p| {
                    if let Some(id) = sid {
                        p.shape(id)
                            .map_or((p.width_in * 0.5, p.height_in * 0.5), |s| {
                                (s.xform.pin_x, s.xform.pin_y)
                            })
                    } else {
                        (p.width_in * 0.5, p.height_in * 0.5)
                    }
                })
                .unwrap_or((2.0, 2.0));
            return match doc.add_comment(sid, "Reviewer", "Review note", pos) {
                Ok(cid) => {
                    if let Some(st) = state {
                        st.editing_prop = None;
                        st.editing_cell = None;
                        st.editing_comment = Some(cid);
                        st.comment_edit.set(TextEdit::new("Review note"));
                    }
                    true
                }
                Err(e) => {
                    doc.status = format!("Comment error: {e}");
                    true
                }
            };
        }
        InspectorAction::BeginEditComment(cid) => {
            if let Some(st) = state {
                if let Some(c) = doc.diagram.comments.iter().find(|c| c.id == *cid) {
                    st.editing_prop = None;
                    st.editing_cell = None;
                    st.editing_comment = Some(*cid);
                    st.comment_edit.set(TextEdit::new(&c.text));
                    return true;
                }
            }
            return false;
        }
        InspectorAction::CommitComment { comment_id, text } => {
            if let Some(st) = state {
                st.editing_comment = None;
            }
            return match doc.edit_comment(*comment_id, text) {
                Ok(changed) => changed,
                Err(e) => {
                    doc.status = format!("Comment edit error: {e}");
                    true
                }
            };
        }
        InspectorAction::CancelEditComment => {
            if let Some(st) = state {
                st.editing_comment = None;
            }
            return true;
        }
        InspectorAction::ToggleCommentResolved(cid) => {
            return match doc.toggle_comment_resolved(*cid) {
                Ok(changed) => changed,
                Err(e) => {
                    doc.status = format!("Comment resolve error: {e}");
                    true
                }
            };
        }
        InspectorAction::DeleteComment(cid) => {
            if let Some(st) = state {
                if st.editing_comment == Some(*cid) {
                    st.editing_comment = None;
                }
            }
            return match doc.delete_comment(*cid) {
                Ok(changed) => changed,
                Err(e) => {
                    doc.status = format!("Comment delete error: {e}");
                    true
                }
            };
        }
        InspectorAction::BeginEditHyperlink => {
            let Some(&sid) = selected.first() else {
                return false;
            };
            let current = doc
                .current_page()
                .and_then(|p| p.shape(sid))
                .and_then(|s| s.hyperlinks.first())
                .map(|h| {
                    if !h.sub_address.is_empty() {
                        h.sub_address.clone()
                    } else {
                        h.address.clone()
                    }
                })
                .unwrap_or_default();
            if let Some(st) = state {
                st.clear_edits();
                st.editing_hyperlink = Some(sid);
                st.hyperlink_edit.set(TextEdit::new(&current));
            }
            return true;
        }
        InspectorAction::CommitHyperlink { target } => {
            let Some(&sid) = selected.first() else {
                return false;
            };
            let trimmed = target.trim();
            if trimmed.is_empty() {
                if let Some(st) = state {
                    st.editing_hyperlink = None;
                }
                return match doc.clear_shape_hyperlink(sid) {
                    Ok(changed) => changed,
                    Err(e) => {
                        doc.status = format!("Hyperlink error: {e}");
                        true
                    }
                };
            }
            let lower = trimmed.to_ascii_lowercase();
            let (address, sub_address) = if lower.starts_with("https://")
                || lower.starts_with("http://")
                || lower.starts_with("mailto:")
                || lower.contains(':')
            {
                (trimmed.to_string(), String::new())
            } else {
                (String::new(), trimmed.to_string())
            };
            let res = doc.set_shape_hyperlink(sid, address, sub_address, trimmed.to_string());
            match res {
                Ok(()) => {
                    if let Some(st) = state {
                        st.editing_hyperlink = None;
                    }
                    return true;
                }
                Err(e) => {
                    doc.status = format!("Hyperlink rejected: {e}");
                    return true;
                }
            }
        }
        InspectorAction::CancelEditHyperlink => {
            if let Some(st) = state {
                st.editing_hyperlink = None;
            }
            return true;
        }
        InspectorAction::ClearHyperlink => {
            let Some(&sid) = selected.first() else {
                return false;
            };
            if let Some(st) = state {
                if st.editing_hyperlink == Some(sid) {
                    st.editing_hyperlink = None;
                }
            }
            return match doc.clear_shape_hyperlink(sid) {
                Ok(changed) => changed,
                Err(e) => {
                    doc.status = format!("Hyperlink clear error: {e}");
                    true
                }
            };
        }
        InspectorAction::JumpHyperlink => {
            return false;
        }
        InspectorAction::RichTextToggleBold
        | InspectorAction::RichTextToggleItalic
        | InspectorAction::RichTextToggleUnderline
        | InspectorAction::RichTextToggleBullet
        | InspectorAction::RichTextFontSizeDelta(_)
        | InspectorAction::RichTextSetFontSize(_)
        | InspectorAction::RichTextSetColor(_) => {
            let Some(&first_id) = selected.first() else {
                return false;
            };
            let patch = {
                let Some(sh0) = doc.current_page().and_then(|p| p.shape(first_id)) else {
                    return false;
                };
                match &action {
                    InspectorAction::RichTextToggleBold => RichTextPatch {
                        bold: Some(!shape_is_bold(sh0)),
                        ..Default::default()
                    },
                    InspectorAction::RichTextToggleItalic => RichTextPatch {
                        italic: Some(!shape_is_italic(sh0)),
                        ..Default::default()
                    },
                    InspectorAction::RichTextToggleUnderline => RichTextPatch {
                        underline: Some(!shape_is_underline(sh0)),
                        ..Default::default()
                    },
                    InspectorAction::RichTextToggleBullet => RichTextPatch {
                        bullet: Some(!shape_has_bullets(sh0)),
                        ..Default::default()
                    },
                    InspectorAction::RichTextFontSizeDelta(delta) => RichTextPatch {
                        font_size_delta_pt: Some(*delta),
                        ..Default::default()
                    },
                    InspectorAction::RichTextSetFontSize(sz) => RichTextPatch {
                        font_size_pt: Some(sz.clamp(4.0, 144.0)),
                        ..Default::default()
                    },
                    InspectorAction::RichTextSetColor((r, g, b)) => RichTextPatch {
                        color: Some(Color::rgb(*r, *g, *b)),
                        ..Default::default()
                    },
                    _ => RichTextPatch::default(),
                }
            };
            let mut ops = Vec::new();
            for &sid in selected {
                if let Ok(mut shape_ops) =
                    apply_rich_text_style_ops(&doc.diagram, doc.page_idx, sid, &patch)
                {
                    ops.append(&mut shape_ops);
                }
            }
            if ops.is_empty() {
                return false;
            }
            doc.run("Format Rich Text", ops);
            doc.status = "Updated text formatting.".into();
            return true;
        }
        InspectorAction::BeginEditTableCell { table_id, row, col } => {
            if let Some(st) = state {
                let current = doc
                    .current_page()
                    .and_then(|p| find_table_cell_shape(p, *table_id, *row, *col))
                    .map(|c| format_inline_rich_text(&c.text))
                    .unwrap_or_default();
                st.clear_edits();
                st.editing_table_cell = Some((*table_id, *row, *col));
                st.table_cell_edit.set(TextEdit::new(&current));
                return true;
            }
            return false;
        }
        InspectorAction::CommitTableCell {
            table_id,
            row,
            col,
            text,
        } => {
            if let Some(st) = state {
                st.editing_table_cell = None;
            }
            return match doc.set_table_cell(*table_id, *row, *col, text) {
                Ok(changed) => changed,
                Err(e) => {
                    doc.status = format!("Table cell error: {e}");
                    true
                }
            };
        }
        InspectorAction::CancelEditTableCell => {
            if let Some(st) = state {
                st.editing_table_cell = None;
            }
            return true;
        }
        _ => {}
    }

    let Some(page_id) = doc.current_page_id() else {
        return false;
    };
    if selected.is_empty() {
        match action {
            InspectorAction::CycleLineJump => {
                if let Some(page) = doc.current_page().cloned() {
                    let mut r = page.routing;
                    r.line_jump_code = (r.line_jump_code + 1) % 4;
                    doc.run(
                        "Line Jumps",
                        vec![DiagramOp::SetPageMeta {
                            page_id,
                            name: page.name,
                            width_in: page.width_in,
                            height_in: page.height_in,
                            is_background: page.is_background,
                            back_page: page.back_page,
                            auto_expand: page.auto_expand,
                            grid_spacing_in: page.grid_spacing_in,
                            routing: r,
                        }],
                    );
                    return true;
                }
            }
            InspectorAction::SetLineJump(code_opt) => {
                if let Some(page) = doc.current_page().cloned() {
                    let mut r = page.routing;
                    r.line_jump_code = code_opt.unwrap_or(0).min(3);
                    doc.run(
                        "Line Jumps",
                        vec![DiagramOp::SetPageMeta {
                            page_id,
                            name: page.name,
                            width_in: page.width_in,
                            height_in: page.height_in,
                            is_background: page.is_background,
                            back_page: page.back_page,
                            auto_expand: page.auto_expand,
                            grid_spacing_in: page.grid_spacing_in,
                            routing: r,
                        }],
                    );
                    return true;
                }
            }
            _ => {}
        }
        return false;
    }

    let mut ops = Vec::new();
    let Some(page) = doc.current_page().cloned() else {
        return false;
    };

    for &sid in selected {
        let Some(sh) = page.shape(sid) else { continue };
        match &action {
            InspectorAction::SetFill(col_opt) => {
                let mut st = sh.style.clone();
                st.fill = Some(match *col_opt {
                    Some((r, g, b)) => Fill::Solid(Color::rgb(r, g, b)),
                    None => Fill::None,
                });
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::SetFillMode(mode) => {
                let mut st = sh.style.clone();
                let base = fill_base_color(st.fill.as_ref());
                let next_fill = match mode {
                    FillMode::None => Fill::None,
                    FillMode::Solid => Fill::Solid(base),
                    FillMode::Linear => Fill::Linear {
                        stops: vec![
                            GradientStop { pos: 0.0, color: Color::rgb(0xFF, 0xFF, 0xFF) },
                            GradientStop { pos: 1.0, color: base },
                        ],
                        angle_deg: 90.0,
                    },
                    FillMode::Radial => Fill::Radial {
                        stops: vec![
                            GradientStop { pos: 0.0, color: Color::rgb(0xFF, 0xFF, 0xFF) },
                            GradientStop { pos: 1.0, color: base },
                        ],
                        cx: 0.5,
                        cy: 0.5,
                        radius: 0.75,
                    },
                };
                st.fill = Some(next_fill);
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::CycleFillStyle => {
                let mut st = sh.style.clone();
                let base = fill_base_color(st.fill.as_ref());
                let next_fill = match st.fill.as_ref() {
                    Some(Fill::Solid(_)) | None => Fill::Linear {
                        stops: vec![
                            GradientStop { pos: 0.0, color: Color::rgb(0xFF, 0xFF, 0xFF) },
                            GradientStop { pos: 1.0, color: base },
                        ],
                        angle_deg: 90.0,
                    },
                    Some(Fill::Linear { .. }) => Fill::Radial {
                        stops: vec![
                            GradientStop { pos: 0.0, color: Color::rgb(0xFF, 0xFF, 0xFF) },
                            GradientStop { pos: 1.0, color: base },
                        ],
                        cx: 0.5,
                        cy: 0.5,
                        radius: 0.75,
                    },
                    Some(Fill::Radial { .. }) => Fill::Hatch {
                        pattern: HatchPattern::Diag45,
                        fg: Color::rgb(0x25, 0x63, 0xEB),
                        bg: Some(base),
                        spacing_in: 0.12,
                    },
                    Some(Fill::Hatch { .. }) => Fill::None,
                    Some(Fill::None) | Some(Fill::Picture { .. }) => Fill::Solid(base),
                };
                st.fill = Some(next_fill);
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::SetStrokeColor((r, g, b)) => {
                let mut st = sh.style.clone();
                let mut stroke = st.stroke.clone().unwrap_or_default();
                stroke.color = Some(Color::rgb(*r, *g, *b));
                st.stroke = Some(stroke);
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::SetStrokeWidth(w) => {
                let mut st = sh.style.clone();
                let mut stroke = st.stroke.clone().unwrap_or_default();
                stroke.width_pt = w.clamp(0.25, 24.0);
                st.stroke = Some(stroke);
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::AdjustStrokeWidth(delta) => {
                let mut st = sh.style.clone();
                let mut stroke = st.stroke.clone().unwrap_or_default();
                stroke.width_pt = (stroke.width_pt + *delta).clamp(0.25, 24.0);
                st.stroke = Some(stroke);
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::SetDash(dash) => {
                let mut st = sh.style.clone();
                let mut stroke = st.stroke.clone().unwrap_or_default();
                stroke.dash = dash.clone();
                st.stroke = Some(stroke);
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::CycleDash => {
                let mut st = sh.style.clone();
                let mut stroke = st.stroke.clone().unwrap_or_default();
                stroke.dash = match stroke.dash {
                    DashPattern::Solid => DashPattern::Dash,
                    DashPattern::Dash => DashPattern::Dot,
                    DashPattern::Dot => DashPattern::DashDot,
                    DashPattern::DashDot => DashPattern::DashDotDot,
                    DashPattern::DashDotDot => DashPattern::LongDash,
                    _ => DashPattern::Solid,
                };
                st.stroke = Some(stroke);
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::CycleBeginArrow => {
                let mut st = sh.style.clone();
                let mut stroke = st.stroke.clone().unwrap_or_default();
                stroke.begin_arrow = next_arrow(stroke.begin_arrow);
                st.stroke = Some(stroke);
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::CycleEndArrow => {
                let mut st = sh.style.clone();
                let mut stroke = st.stroke.clone().unwrap_or_default();
                stroke.end_arrow = next_arrow(stroke.end_arrow);
                st.stroke = Some(stroke);
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::SetBeginArrow(id) => {
                let mut st = sh.style.clone();
                let mut stroke = st.stroke.clone().unwrap_or_default();
                stroke.begin_arrow = (*id).min(45);
                st.stroke = Some(stroke);
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::SetEndArrow(id) => {
                let mut st = sh.style.clone();
                let mut stroke = st.stroke.clone().unwrap_or_default();
                stroke.end_arrow = (*id).min(45);
                st.stroke = Some(stroke);
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::SetOpacity(op) => {
                let mut st = sh.style.clone();
                st.opacity = Some(op.clamp(0.05, 1.0));
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::AdjustOpacity(delta) => {
                let mut st = sh.style.clone();
                let cur = st.opacity.unwrap_or(1.0);
                let next = ((cur + *delta) * 20.0).round() / 20.0;
                st.opacity = Some(next.clamp(0.05, 1.0));
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::NudgeGeom {
                dx,
                dy,
                dw,
                dh,
                dangle_deg,
            } => {
                let mut xf = sh.xform;
                xf.pin_x += *dx;
                xf.pin_y += *dy;
                xf.width = (xf.width + *dw).max(0.15);
                xf.height = (xf.height + *dh).max(0.15);
                xf.loc_pin_x = xf.width * 0.5;
                xf.loc_pin_y = xf.height * 0.5;
                xf.angle += dangle_deg.to_radians();
                ops.push(DiagramOp::SetShapeXform {
                    page_id,
                    shape_id: sid,
                    xform: xf,
                });
            }
            InspectorAction::SetGeom {
                pin_x,
                pin_y,
                width,
                height,
                angle_deg,
            } => {
                let mut xf = sh.xform;
                if let Some(x) = pin_x {
                    if x.is_finite() {
                        xf.pin_x = *x;
                    }
                }
                if let Some(y) = pin_y {
                    if y.is_finite() {
                        xf.pin_y = *y;
                    }
                }
                if let Some(w) = width {
                    if w.is_finite() {
                        xf.width = (*w).max(0.15);
                        xf.loc_pin_x = xf.width * 0.5;
                    }
                }
                if let Some(h) = height {
                    if h.is_finite() {
                        xf.height = (*h).max(0.15);
                        xf.loc_pin_y = xf.height * 0.5;
                    }
                }
                if let Some(deg) = angle_deg {
                    if deg.is_finite() {
                        xf.angle = deg.to_radians();
                    }
                }
                ops.push(DiagramOp::SetShapeXform {
                    page_id,
                    shape_id: sid,
                    xform: xf,
                });
            }
            InspectorAction::FlipX => {
                let mut xf = sh.xform;
                xf.flip_x = !xf.flip_x;
                ops.push(DiagramOp::SetShapeXform {
                    page_id,
                    shape_id: sid,
                    xform: xf,
                });
            }
            InspectorAction::FlipY => {
                let mut xf = sh.xform;
                xf.flip_y = !xf.flip_y;
                ops.push(DiagramOp::SetShapeXform {
                    page_id,
                    shape_id: sid,
                    xform: xf,
                });
            }
            InspectorAction::SetRouteStyle(style, ext) => {
                if let Some(mut l) = sh.line_1d {
                    l.route_style = *style as u8;
                    l.route_ext = *ext as u8;
                    ops.push(DiagramOp::SetShapeLine1D {
                        page_id,
                        shape_id: sid,
                        line_1d: Some(l),
                    });
                }
            }
            InspectorAction::SetLineJump(code_opt) => {
                if let Some(mut l) = sh.line_1d {
                    l.line_jump_code = code_opt.map(|c| c.min(3));
                    ops.push(DiagramOp::SetShapeLine1D {
                        page_id,
                        shape_id: sid,
                        line_1d: Some(l),
                    });
                }
            }
            InspectorAction::CycleLineJump => {
                if let Some(mut l) = sh.line_1d {
                    l.line_jump_code = match l.line_jump_code {
                        None => Some(0),
                        Some(0) => Some(1),
                        Some(1) => Some(2),
                        Some(2) => Some(3),
                        Some(_) => None,
                    };
                    ops.push(DiagramOp::SetShapeLine1D {
                        page_id,
                        shape_id: sid,
                        line_1d: Some(l),
                    });
                }
            }
            InspectorAction::ClearManualWaypoints => {
                if sh.is_1d && !routing::manual_waypoints(sh).is_empty() {
                    ops.push(DiagramOp::SetShapeCell {
                        page_id,
                        shape_id: sid,
                        name: MANUAL_WAYPOINTS_CELL.to_string(),
                        cell: None,
                    });
                }
            }
            InspectorAction::ToggleShapeLayer(lid) => {
                let mut members = sh.layer_members.clone();
                if let Some(pos) = members.iter().position(|&id| id == *lid) {
                    members.remove(pos);
                } else {
                    members.push(*lid);
                }
                ops.push(DiagramOp::SetShapeLayerMembers {
                    page_id,
                    shape_id: sid,
                    layers: members,
                });
            }
            InspectorAction::AddShapeProperty => {
                let mut cloned = sh.clone();
                let idx = cloned.properties.len() + 1;
                cloned.properties.push(ShapeProperty {
                    name: format!("Prop{idx}"),
                    label: format!("Property {idx}"),
                    prop_type: PropType::String,
                    value: String::new(),
                    ..Default::default()
                });
                ops.push(DiagramOp::SetShape {
                    page_id,
                    shape: Box::new(cloned),
                });
            }
            InspectorAction::DeleteShapeProperty(idx) => {
                let mut cloned = sh.clone();
                if *idx < cloned.properties.len() {
                    cloned.properties.remove(*idx);
                    ops.push(DiagramOp::SetShape {
                        page_id,
                        shape: Box::new(cloned),
                    });
                }
            }
            InspectorAction::ToggleShapeSheet
            | InspectorAction::BeginEditShapeProperty(_)
            | InspectorAction::CommitShapeProperty { .. }
            | InspectorAction::CancelEditShapeProperty
            | InspectorAction::BeginEditShapeSheetCell(_)
            | InspectorAction::CommitShapeSheetFormula { .. }
            | InspectorAction::CancelEditShapeSheetCell
            | InspectorAction::AddUserCell
            | InspectorAction::AutoLayout(_)
            | InspectorAction::Align(_)
            | InspectorAction::Distribute(_)
            | InspectorAction::MatchSize(_)
            | InspectorAction::FitPageToContent
            | InspectorAction::Boolean(_)
            | InspectorAction::ApplyTheme(_)
            | InspectorAction::ToggleDataGraphic(_)
            | InspectorAction::ClearDataGraphics
            | InspectorAction::InsertSwimlane(_)
            | InspectorAction::AddSwimlane
            | InspectorAction::AddOrgSubordinate
            | InspectorAction::AddComment
            | InspectorAction::BeginEditComment(_)
            | InspectorAction::CommitComment { .. }
            | InspectorAction::CancelEditComment
            | InspectorAction::ToggleCommentResolved(_)
            | InspectorAction::DeleteComment(_)
            | InspectorAction::BeginEditHyperlink
            | InspectorAction::CommitHyperlink { .. }
            | InspectorAction::CancelEditHyperlink
            | InspectorAction::ClearHyperlink
            | InspectorAction::JumpHyperlink
            | InspectorAction::AddHorizontalGuide
            | InspectorAction::AddVerticalGuide
            | InspectorAction::ClearGuides
            | InspectorAction::SaveSelectionAsMaster
            | InspectorAction::PropagateMasterStyle
            | InspectorAction::InsertLegend
            | InspectorAction::InsertBomTable
            | InspectorAction::InsertMindMap
            | InspectorAction::AddMindMapChild
            | InspectorAction::AddMindMapSibling
            | InspectorAction::InsertTimeline
            | InspectorAction::AddTimelineMilestone
            | InspectorAction::RichTextToggleBold
            | InspectorAction::RichTextToggleItalic
            | InspectorAction::RichTextToggleUnderline
            | InspectorAction::RichTextToggleBullet
            | InspectorAction::RichTextFontSizeDelta(_)
            | InspectorAction::RichTextSetFontSize(_)
            | InspectorAction::RichTextSetColor(_)
            | InspectorAction::InsertTable
            | InspectorAction::AddTableRow
            | InspectorAction::AddTableCol
            | InspectorAction::BeginEditTableCell { .. }
            | InspectorAction::CommitTableCell { .. }
            | InspectorAction::CancelEditTableCell => {}
        }
    }

    if ops.is_empty() {
        return false;
    }
    doc.run_with_reroute("Inspector Edit", ops, selected);
    true
}

fn free_box(ctx: &mut Ctx, w: f32, h: f32, draw: impl FnOnce(&mut Ctx)) {
    let box_id = ctx.push(Node::Rect {
        rect: Rect::new(0.0, 0.0, w.max(1.0), h.max(1.0)),
        fill: pergola::Color::TRANSPARENT,
        radius: 0.0,
    });
    ctx.set_flex(
        box_id,
        pergola::layout::FlexStyle {
            free: true,
            ..pergola::layout::FlexStyle::default()
        },
    );
    draw(ctx);
    ctx.pop();
}

fn line_jump_seg_index(code: u8) -> usize {
    match code {
        0 => 2, // None
        2 => 1, // Gap
        _ => 0, // Arc (1 or 3)
    }
}

fn seg_index_to_line_jump(idx: usize) -> u8 {
    match idx {
        0 => 1, // Arc
        1 => 2, // Gap
        _ => 0, // None
    }
}

/// Renders the scrollable tabbed right-hand visual Inspector (`248 px`,
/// `InspectorShell` with `Style | Arrange | Data` tabs inside a `ScrollView` —
/// never silently drops sections, zero solid `accent_fill` toggles).
#[allow(clippy::too_many_arguments)]
pub fn render_inspector(
    ctx: &mut Ctx,
    rect: Rect,
    page: Option<&Page>,
    active_theme_name: &str,
    selected: &[ShapeId],
    shapesheet_open: bool,
    state: &InspectorState,
    emit: impl Fn(InspectorAction) + Clone + Send + Sync + 'static,
    on_close: impl Fn() + Clone + Send + Sync + 'static,
) {
    let Some(page) = page else { return };

    // Build an O(1) snapshot so ScrollView tabs never clone a large Page.
    let page_name = page.name.clone();
    let page_w = page.width_in;
    let page_h = page.height_in;
    let grid_spacing = page.grid_spacing_in;
    let shape_count = page.shapes.len();
    let page_jump_code = page.routing.line_jump_code;
    let guide_count = page.guides.len();
    let layers = page.layers.clone();
    let theme_name = active_theme_name.to_string();
    let sel_count = selected.len();
    let first_shape = selected.first().and_then(|&id| page.shape(id)).cloned();
    let table_info = first_shape.as_ref().and_then(|sh| {
        let (tid, coords) = find_table_for_shape(page, sh.id)?;
        let dims = read_table_grid(page, tid).map(|(r, c, _)| (r, c));
        Some((tid, coords, dims))
    });
    let is_mm = first_shape.as_ref().is_some_and(is_mind_map_shape);
    let is_tl = first_shape
        .as_ref()
        .is_some_and(|sh| find_timeline_bar_for_shape(page, sh.id).is_some());

    // Keep FillStrokePanel opacity slider synced with selected shape.
    if let Some(ref sh) = first_shape {
        let cur_op = sh.style.opacity.unwrap_or(1.0).clamp(0.05, 1.0) as f64;
        if (state.fill_panel.opacity.get() - cur_op).abs() > 0.01 {
            state.fill_panel.opacity.set(cur_op);
        }
    }

    // ── Tab 0: Style ────────────────────────────────────────────────────────
    let sh_style = first_shape.clone();
    let st_style = state.clone();
    let emit_style = emit.clone();
    let theme_style = theme_name.clone();
    let page_name_s = page_name.clone();
    let style_tab = InspectorTab::new("Style", move |ctx, inner_w| {
        let t = ctx.theme;
        let val_style = TextStyle {
            family: font::MONO.into(),
            size: type_size::XS,
            weight: Weight::Regular,
            color: t.text_primary(),
        };

        let Some(ref sh) = sh_style else {
            // Unselected Style tab: Theme Palette Cards + Page Properties.
            InspectorSection::new(format!("Theme ({theme_style})"), inner_w).show(ctx, |ctx| {
                let presets = builtin_themes();
                let specs = officina_theme_presets();
                for (preset, spec) in presets.iter().zip(specs.into_iter()) {
                    let pid = preset.id;
                    let is_active = theme_style.eq_ignore_ascii_case(preset.name);
                    let e = emit_style.clone();
                    free_box(ctx, inner_w, officina_chrome::THEME_CHIP_H, |ctx| {
                        ThemePaletteCard::chip(spec)
                            .width(inner_w)
                            .selected(is_active)
                            .tooltip(preset.name)
                            .on_click(move || e(InspectorAction::ApplyTheme(pid)))
                            .render(ctx);
                    });
                }
            });

            InspectorSection::new("Page Properties", inner_w)
                .show_divider(false)
                .show(ctx, |ctx| {
                    free_box(ctx, inner_w, 54.0, |ctx| {
                        ctx.add(Node::Text {
                            rect: Rect::new(0.0, 0.0, inner_w, 16.0),
                            content: format!("Name: {page_name_s}"),
                            style: val_style.clone(),
                        });
                        ctx.add(Node::Text {
                            rect: Rect::new(0.0, 18.0, inner_w, 16.0),
                            content: format!("Size: {page_w:.2} × {page_h:.2} in"),
                            style: val_style.clone(),
                        });
                        ctx.add(Node::Text {
                            rect: Rect::new(0.0, 36.0, inner_w, 16.0),
                            content: format!("Grid: {grid_spacing:.2} in · Shapes: {shape_count}"),
                            style: val_style.clone(),
                        });
                    });
                    let e_jmp = emit_style.clone();
                    free_box(ctx, inner_w, 26.0, |ctx| {
                        Segmented::items(
                            Mutable::new(line_jump_seg_index(page_jump_code)),
                            vec![
                                SegmentItem::label("Arc").tooltip("Arc Line Jumps"),
                                SegmentItem::label("Gap").tooltip("Gap Line Jumps"),
                                SegmentItem::label("None").tooltip("No Line Jumps"),
                            ],
                        )
                        .compact()
                        .width(inner_w)
                        .on_change(move |idx| {
                            e_jmp(InspectorAction::SetLineJump(Some(seg_index_to_line_jump(
                                idx,
                            ))))
                        })
                        .render(ctx);
                    });
                });
            return;
        };

        // Selected shape(s) — Fill section (`FillStrokePanel`: Solid/Linear/Radial + ColorSwatchGrid + Opacity Slider).
        let (fill_mode, fill_col) = fill_to_chrome(sh.style.fill.as_ref());
        let fill_title = if sel_count > 1 {
            format!("Fill ({sel_count} selected)")
        } else {
            format!("Fill — {}", sh.name)
        };
        InspectorSection::new(fill_title, inner_w).show(ctx, |ctx| {
            let e_col = emit_style.clone();
            let e_op = emit_style.clone();
            let e_md = emit_style.clone();
            let panel = FillStrokePanel::new(fill_col, st_style.fill_panel.clone(), move |c| {
                e_col(InspectorAction::SetFill(c.map(pergola_to_srgb)));
            })
            .mode(fill_mode)
            .on_opacity(move |v| e_op(InspectorAction::SetOpacity(v)))
            .on_mode(move |m| e_md(InspectorAction::SetFillMode(m)));
            let sz = panel.natural_size();
            free_box(ctx, inner_w, sz.h, |ctx| {
                panel.render(ctx);
            });
        });

        // Stroke section: visual ColorSwatchGrid + StrokeWeightPicker + DashPatternPicker + ArrowheadPickers.
        let cur_stroke = sh.style.stroke.as_ref();
        let stroke_col = cur_stroke.and_then(|s| s.color).map(model_color_to_pergola);
        let sw_pt = cur_stroke.map_or(0.75, |s| s.width_pt) as f32;
        let cur_dash = cur_stroke.map_or(DashStyle::Solid, |s| dash_to_chrome(&s.dash));
        let beg_kind = arrow_to_chrome(cur_stroke.map_or(0, |s| s.begin_arrow));
        let end_kind = arrow_to_chrome(cur_stroke.map_or(0, |s| s.end_arrow));

        InspectorSection::new("Stroke", inner_w).show(ctx, |ctx| {
            // Compact 8×2 visual stroke swatches (neutrals + vivid inks, zero text-button wall).
            let stroke_swatches: Vec<_> = officina_palette().into_iter().take(16).collect();
            let e_sc = emit_style.clone();
            let grid = ColorSwatchGrid::new(stroke_swatches, 8, stroke_col, move |c| {
                if let Some(col) = c {
                    e_sc(InspectorAction::SetStrokeColor(pergola_to_srgb(col)));
                }
            })
            .cursor(st_style.stroke_swatch_cursor.clone());
            let gsz = grid.grid_size();
            free_box(ctx, inner_w, gsz.h, |ctx| {
                grid.render(ctx);
            });

            // Visual stroke-weight preview bars.
            let e_sw = emit_style.clone();
            let wp = StrokeWeightPicker::new(sw_pt, st_style.stroke_w_cursor.clone(), move |w| {
                e_sw(InspectorAction::SetStrokeWidth(w as f64));
            })
            .width(inner_w);
            let wsz = wp.natural_size();
            free_box(ctx, inner_w, wsz.h, |ctx| {
                wp.render(ctx);
            });

            // Visual dash-pattern preview bars.
            let e_ds = emit_style.clone();
            let dp = DashPatternPicker::new(cur_dash, st_style.dash_cursor.clone(), move |d| {
                e_ds(InspectorAction::SetDash(chrome_to_dash(d)));
            })
            .width(inner_w);
            let dsz = dp.natural_size();
            free_box(ctx, inner_w, dsz.h, |ctx| {
                dp.render(ctx);
            });

            // Graphical Start & End ArrowheadPickers (replaces numeric `BegArrow: 0` cyclers).
            let card_w = ((inner_w - space::XXS) * 0.5).floor().max(64.0);
            let e_ba = emit_style.clone();
            let beg_picker = ArrowheadPicker::new(
                ArrowEnd::Start,
                beg_kind,
                st_style.beg_arrow_cursor.clone(),
                move |k| e_ba(InspectorAction::SetBeginArrow(chrome_to_arrow(k))),
            )
            .cols(2)
            .card_size(Size::new(card_w, 24.0));
            let bsz = beg_picker.natural_size();
            free_box(ctx, inner_w, 16.0 + bsz.h, |ctx| {
                ctx.add(Node::Text {
                    rect: Rect::new(0.0, 0.0, inner_w, 14.0),
                    content: "Start Arrow".into(),
                    style: TextStyle {
                        family: font::SANS.into(),
                        size: type_size::XS,
                        weight: Weight::Medium,
                        color: t.text_secondary(),
                    },
                });
                beg_picker.at(0.0, 16.0).render(ctx);
            });

            let e_ea = emit_style.clone();
            let end_picker = ArrowheadPicker::new(
                ArrowEnd::End,
                end_kind,
                st_style.end_arrow_cursor.clone(),
                move |k| e_ea(InspectorAction::SetEndArrow(chrome_to_arrow(k))),
            )
            .cols(2)
            .card_size(Size::new(card_w, 24.0));
            let esz = end_picker.natural_size();
            free_box(ctx, inner_w, 16.0 + esz.h, |ctx| {
                ctx.add(Node::Text {
                    rect: Rect::new(0.0, 0.0, inner_w, 14.0),
                    content: "End Arrow".into(),
                    style: TextStyle {
                        family: font::SANS.into(),
                        size: type_size::XS,
                        weight: Weight::Medium,
                        color: t.text_secondary(),
                    },
                });
                end_picker.at(0.0, 16.0).render(ctx);
            });
        });

        // Rich-Text formatting section (`B I U •` multi-Segmented + Font Size Stepper).
        let is_bold = shape_is_bold(sh);
        let is_italic = shape_is_italic(sh);
        let is_under = shape_is_underline(sh);
        let has_bullets = shape_has_bullets(sh);
        let cur_sz = sh
            .text
            .char_styles
            .first()
            .map_or(10.0, |c| if c.size_pt.is_finite() { c.size_pt } else { 10.0 });
        InspectorSection::new(format!("Text ({cur_sz:.0}pt)"), inner_w)
            .show_divider(false)
            .show(ctx, |ctx| {
                let seg_w = 112.0_f32.min(inner_w * 0.56);
                let step_w = (inner_w - seg_w - space::XXS).max(74.0);
                let e_fmt = emit_style.clone();
                let e_sz = emit_style.clone();
                free_box(ctx, inner_w, 26.0, |ctx| {
                    Segmented::multi(vec![
                        SegmentItem::icon(phosphor::TEXT_B)
                            .tooltip("Bold  Ctrl+B")
                            .active(is_bold),
                        SegmentItem::icon(phosphor::TEXT_ITALIC)
                            .tooltip("Italic  Ctrl+I")
                            .active(is_italic),
                        SegmentItem::icon(phosphor::TEXT_UNDERLINE)
                            .tooltip("Underline  Ctrl+U")
                            .active(is_under),
                        SegmentItem::icon(phosphor::LIST_BULLETS)
                            .tooltip("Toggle Bullets")
                            .active(has_bullets),
                    ])
                    .compact()
                    .at(0.0, 0.0)
                    .width(seg_w)
                    .icon_size(14.0)
                    .on_toggle(move |idx, _| match idx {
                        0 => e_fmt(InspectorAction::RichTextToggleBold),
                        1 => e_fmt(InspectorAction::RichTextToggleItalic),
                        2 => e_fmt(InspectorAction::RichTextToggleUnderline),
                        3 => e_fmt(InspectorAction::RichTextToggleBullet),
                        _ => {}
                    })
                    .render(ctx);

                    Stepper::stateless(cur_sz, 4.0, 144.0, 2.0, move |v| {
                        e_sz(InspectorAction::RichTextSetFontSize(v));
                    })
                    .compact()
                    .at(seg_w + space::XXS, 0.0)
                    .width(step_w)
                    .precision(0)
                    .suffix("pt")
                    .tooltip("Font Size")
                    .render(ctx);
                });
            });
    });

    // ── Tab 1: Arrange ──────────────────────────────────────────────────────
    let sh_arr = first_shape.clone();
    let layers_arr = layers.clone();
    let emit_arr = emit.clone();
    let arrange_tab = InspectorTab::new("Arrange", move |ctx, inner_w| {
        let t = ctx.theme;
        let lbl_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Medium,
            color: t.text_secondary(),
        };

        let Some(ref sh) = sh_arr else {
            // Unselected Arrange tab: Auto Layout + Page Guides.
            InspectorSection::new("Auto Layout", inner_w).show(ctx, |ctx| {
                let half = ((inner_w - space::XXS) * 0.5).floor();
                let layout_btns: [(&str, LayoutAlgorithm); 6] = [
                    ("Top-Down", LayoutAlgorithm::Hierarchical(LayoutDir::TopToBottom)),
                    ("Left-Right", LayoutAlgorithm::Hierarchical(LayoutDir::LeftToRight)),
                    ("Bottom-Up", LayoutAlgorithm::Hierarchical(LayoutDir::BottomToTop)),
                    ("Right-Left", LayoutAlgorithm::Hierarchical(LayoutDir::RightToLeft)),
                    ("Org Tree", LayoutAlgorithm::Tree(LayoutDir::TopToBottom)),
                    ("Network", LayoutAlgorithm::Network),
                ];
                free_box(ctx, inner_w, 3.0 * 28.0 + 28.0, |ctx| {
                    for (idx, &(lbl, algo)) in layout_btns.iter().enumerate() {
                        let col = (idx % 2) as f32;
                        let row = (idx / 2) as f32;
                        let e = emit_arr.clone();
                        Button::secondary(lbl)
                            .compact()
                            .at(col * (half + space::XXS), row * 28.0)
                            .width(half)
                            .on_click(move || e(InspectorAction::AutoLayout(algo)))
                            .render(ctx);
                    }
                    let e_fit = emit_arr.clone();
                    Button::secondary("Fit Page to Content")
                        .lead(phosphor::CORNERS_OUT)
                        .icon_size(14.0)
                        .compact()
                        .at(0.0, 3.0 * 28.0)
                        .width(inner_w)
                        .on_click(move || e_fit(InspectorAction::FitPageToContent))
                        .render(ctx);
                });
            });

            InspectorSection::new(format!("Page Guides ({guide_count})"), inner_w)
                .show_divider(false)
                .show(ctx, |ctx| {
                    let bw3 = ((inner_w - 8.0) / 3.0).floor();
                    free_box(ctx, inner_w, 26.0, |ctx| {
                        let e_hg = emit_arr.clone();
                        Button::secondary("+ H")
                            .compact()
                            .tooltip("Add Horizontal Page Guide")
                            .at(0.0, 0.0)
                            .width(bw3)
                            .on_click(move || e_hg(InspectorAction::AddHorizontalGuide))
                            .render(ctx);
                        let e_vg = emit_arr.clone();
                        Button::secondary("+ V")
                            .compact()
                            .tooltip("Add Vertical Page Guide")
                            .at(bw3 + 4.0, 0.0)
                            .width(bw3)
                            .on_click(move || e_vg(InspectorAction::AddVerticalGuide))
                            .render(ctx);
                        let e_cg = emit_arr.clone();
                        Button::ghost("Clear")
                            .compact()
                            .tooltip("Clear Page Guides")
                            .at((bw3 + 4.0) * 2.0, 0.0)
                            .width(bw3)
                            .on_click(move || e_cg(InspectorAction::ClearGuides))
                            .render(ctx);
                    });
                });
            return;
        };

        // Geometry & Transform (`X`, `Y`, `W`, `H`, `Rot` Steppers + Flip H/V icons).
        InspectorSection::new("Geometry", inner_w).show(ctx, |ctx| {
            let half = ((inner_w - space::XS) * 0.5).floor();
            let field_w = (half - 16.0).max(64.0);
            let px = sh.xform.pin_x;
            let py = sh.xform.pin_y;
            let pw = sh.xform.width;
            let ph = sh.xform.height;
            let deg = sh.xform.angle.to_degrees();

            free_box(ctx, inner_w, 86.0, |ctx| {
                // Row 0: X | Y
                ctx.add(Node::Text {
                    rect: Rect::new(0.0, 5.0, 14.0, 14.0),
                    content: "X".into(),
                    style: lbl_st.clone(),
                });
                let e_x = emit_arr.clone();
                Stepper::stateless(px, -1000.0, 1000.0, 0.25, move |v| {
                    e_x(InspectorAction::SetGeom {
                        pin_x: Some(v),
                        pin_y: None,
                        width: None,
                        height: None,
                        angle_deg: None,
                    });
                })
                .compact()
                .at(16.0, 0.0)
                .width(field_w)
                .precision(2)
                .tooltip("X position (in)")
                .render(ctx);

                let rx = half + space::XS;
                ctx.add(Node::Text {
                    rect: Rect::new(rx, 5.0, 14.0, 14.0),
                    content: "Y".into(),
                    style: lbl_st.clone(),
                });
                let e_y = emit_arr.clone();
                Stepper::stateless(py, -1000.0, 1000.0, 0.25, move |v| {
                    e_y(InspectorAction::SetGeom {
                        pin_x: None,
                        pin_y: Some(v),
                        width: None,
                        height: None,
                        angle_deg: None,
                    });
                })
                .compact()
                .at(rx + 16.0, 0.0)
                .width(field_w)
                .precision(2)
                .tooltip("Y position (in)")
                .render(ctx);

                // Row 1: W | H
                ctx.add(Node::Text {
                    rect: Rect::new(0.0, 35.0, 14.0, 14.0),
                    content: "W".into(),
                    style: lbl_st.clone(),
                });
                let e_w = emit_arr.clone();
                Stepper::stateless(pw, 0.15, 1000.0, 0.25, move |v| {
                    e_w(InspectorAction::SetGeom {
                        pin_x: None,
                        pin_y: None,
                        width: Some(v),
                        height: None,
                        angle_deg: None,
                    });
                })
                .compact()
                .at(16.0, 30.0)
                .width(field_w)
                .precision(2)
                .tooltip("Width (in)")
                .render(ctx);

                ctx.add(Node::Text {
                    rect: Rect::new(rx, 35.0, 14.0, 14.0),
                    content: "H".into(),
                    style: lbl_st.clone(),
                });
                let e_h = emit_arr.clone();
                Stepper::stateless(ph, 0.15, 1000.0, 0.25, move |v| {
                    e_h(InspectorAction::SetGeom {
                        pin_x: None,
                        pin_y: None,
                        width: None,
                        height: Some(v),
                        angle_deg: None,
                    });
                })
                .compact()
                .at(rx + 16.0, 30.0)
                .width(field_w)
                .precision(2)
                .tooltip("Height (in)")
                .render(ctx);

                // Row 2: Rot Stepper + Flip H / Flip V ghost toggles (zero accent_fill!)
                ctx.add(Node::Text {
                    rect: Rect::new(0.0, 65.0, 26.0, 14.0),
                    content: "Rot".into(),
                    style: lbl_st.clone(),
                });
                let e_rot = emit_arr.clone();
                Stepper::stateless(deg, -360.0, 360.0, 15.0, move |v| {
                    e_rot(InspectorAction::SetGeom {
                        pin_x: None,
                        pin_y: None,
                        width: None,
                        height: None,
                        angle_deg: Some(v),
                    });
                })
                .compact()
                .at(28.0, 60.0)
                .width((inner_w - 28.0 - 58.0).max(76.0))
                .precision(0)
                .suffix("°")
                .tooltip("Rotation Angle (°)")
                .render(ctx);

                let e_fx = emit_arr.clone();
                Button::ghost("Flip Horizontal")
                    .icon(phosphor::FLIP_HORIZONTAL)
                    .icon_size(14.0)
                    .active(sh.xform.flip_x)
                    .tooltip("Flip Horizontal")
                    .at(inner_w - 52.0, 60.0)
                    .width(24.0)
                    .height(24.0)
                    .on_click(move || e_fx(InspectorAction::FlipX))
                    .render(ctx);
                let e_fy = emit_arr.clone();
                Button::ghost("Flip Vertical")
                    .icon(phosphor::FLIP_VERTICAL)
                    .icon_size(14.0)
                    .active(sh.xform.flip_y)
                    .tooltip("Flip Vertical")
                    .at(inner_w - 24.0, 60.0)
                    .width(24.0)
                    .height(24.0)
                    .on_click(move || e_fy(InspectorAction::FlipY))
                    .render(ctx);
            });
        });

        // Connector Routing section (1D connectors).
        if sh.is_1d {
            let cur_line = sh.line_1d.unwrap_or_default();
            let is_curved = cur_line.route_ext == LineRouteExt::Curved as u8;
            let is_straight = !is_curved
                && matches!(
                    RouteStyle::from_u8(cur_line.route_style),
                    RouteStyle::Straight | RouteStyle::CenterToCenter
                );
            let route_idx = if is_curved {
                2
            } else if is_straight {
                1
            } else {
                0
            };
            let wp_count = routing::manual_waypoints(sh).len();
            InspectorSection::new("Connector Routing", inner_w).show(ctx, |ctx| {
                let e_rt = emit_arr.clone();
                free_box(ctx, inner_w, 26.0, |ctx| {
                    Segmented::items(
                        Mutable::new(route_idx),
                        vec![
                            SegmentItem::label("Ortho").tooltip("Orthogonal Right-Angle"),
                            SegmentItem::label("Straight").tooltip("Straight Direct"),
                            SegmentItem::label("Curved").tooltip("Curved Bezier"),
                        ],
                    )
                    .compact()
                    .width(inner_w)
                    .on_change(move |idx| match idx {
                        1 => e_rt(InspectorAction::SetRouteStyle(
                            RouteStyle::Straight,
                            LineRouteExt::Straight,
                        )),
                        2 => e_rt(InspectorAction::SetRouteStyle(
                            RouteStyle::RightAngle,
                            LineRouteExt::Curved,
                        )),
                        _ => e_rt(InspectorAction::SetRouteStyle(
                            RouteStyle::RightAngle,
                            LineRouteExt::Straight,
                        )),
                    })
                    .render(ctx);
                });

                let cur_jump = cur_line.line_jump_code.unwrap_or(page_jump_code);
                let e_jmp = emit_arr.clone();
                free_box(ctx, inner_w, 26.0, |ctx| {
                    Segmented::items(
                        Mutable::new(line_jump_seg_index(cur_jump)),
                        vec![
                            SegmentItem::label("Arc").tooltip("Arc Line Jumps"),
                            SegmentItem::label("Gap").tooltip("Gap Line Jumps"),
                            SegmentItem::label("None").tooltip("No Line Jumps"),
                        ],
                    )
                    .compact()
                    .width(inner_w)
                    .on_change(move |idx| {
                        e_jmp(InspectorAction::SetLineJump(Some(seg_index_to_line_jump(
                            idx,
                        ))))
                    })
                    .render(ctx);
                });

                let e_clr = emit_arr.clone();
                free_box(ctx, inner_w, 26.0, |ctx| {
                    Button::secondary(format!("Clear Waypoints ({wp_count})"))
                        .compact()
                        .enabled(wp_count > 0)
                        .width(inner_w)
                        .on_click(move || e_clr(InspectorAction::ClearManualWaypoints))
                        .render(ctx);
                });
            });
        }

        // Align & Distribute + Match Size + Boolean Ops when 2+ shapes selected.
        if sel_count >= 2 {
            InspectorSection::new("Align & Distribute", inner_w).show(ctx, |ctx| {
                let e_al = emit_arr.clone();
                let grid = AlignDistributeGrid::new(move |act| match act {
                    AlignAction::Left => e_al(InspectorAction::Align(AlignMode::Left)),
                    AlignAction::CenterH => e_al(InspectorAction::Align(AlignMode::CenterX)),
                    AlignAction::Right => e_al(InspectorAction::Align(AlignMode::Right)),
                    AlignAction::Top => e_al(InspectorAction::Align(AlignMode::Top)),
                    AlignAction::MiddleV => e_al(InspectorAction::Align(AlignMode::MiddleY)),
                    AlignAction::Bottom => e_al(InspectorAction::Align(AlignMode::Bottom)),
                    AlignAction::DistributeH => {
                        e_al(InspectorAction::Distribute(DistributeAxis::Horizontal))
                    }
                    AlignAction::DistributeV => {
                        e_al(InspectorAction::Distribute(DistributeAxis::Vertical))
                    }
                })
                .cell_size(28.0);
                let gsz = grid.natural_size();
                free_box(ctx, inner_w, gsz.h, |ctx| {
                    grid.at(((inner_w - gsz.w) * 0.5).max(0.0), 0.0).render(ctx);
                });

                let mw = ((inner_w - 8.0) / 3.0).floor();
                free_box(ctx, inner_w, 26.0, |ctx| {
                    for (i, &(lbl, mode)) in [
                        ("Match W", MatchSizeMode::Width),
                        ("Match H", MatchSizeMode::Height),
                        ("Match Sz", MatchSizeMode::Both),
                    ]
                    .iter()
                    .enumerate()
                    {
                        let e = emit_arr.clone();
                        Button::secondary(lbl)
                            .compact()
                            .at(i as f32 * (mw + 4.0), 0.0)
                            .width(mw)
                            .on_click(move || e(InspectorAction::MatchSize(mode)))
                            .render(ctx);
                    }
                });
            });

            InspectorSection::new("Boolean Ops", inner_w).show(ctx, |ctx| {
                let bw3 = ((inner_w - 8.0) / 3.0).floor();
                let half = ((inner_w - 4.0) * 0.5).floor();
                free_box(ctx, inner_w, 54.0, |ctx| {
                    for (i, &(lbl, ic, op)) in [
                        ("Union", phosphor::UNITE, BoolOp::Union),
                        ("Subtract", phosphor::SUBTRACT, BoolOp::Subtract),
                        ("Intersect", phosphor::INTERSECT, BoolOp::Intersect),
                    ]
                    .iter()
                    .enumerate()
                    {
                        let e = emit_arr.clone();
                        Button::secondary(lbl)
                            .lead(ic)
                            .icon_size(14.0)
                            .compact()
                            .at(i as f32 * (bw3 + 4.0), 0.0)
                            .width(bw3)
                            .on_click(move || e(InspectorAction::Boolean(op)))
                            .render(ctx);
                    }
                    let e_ex = emit_arr.clone();
                    Button::secondary("Exclude")
                        .lead(phosphor::EXCLUDE)
                        .icon_size(14.0)
                        .compact()
                        .at(0.0, 28.0)
                        .width(half)
                        .on_click(move || e_ex(InspectorAction::Boolean(BoolOp::Exclude)))
                        .render(ctx);
                    let e_fr = emit_arr.clone();
                    Button::secondary("Fragment")
                        .compact()
                        .at(half + 4.0, 28.0)
                        .width(half)
                        .on_click(move || e_fr(InspectorAction::Boolean(BoolOp::Fragment)))
                        .render(ctx);
                });
            });
        }

        // Master & Layer Membership section.
        let has_master = sh.master_id.is_some();
        let half = ((inner_w - 4.0) * 0.5).floor();
        InspectorSection::new("Master & Layers", inner_w)
            .show_divider(false)
            .show(ctx, |ctx| {
                free_box(ctx, inner_w, 26.0, |ctx| {
                    if has_master {
                        let e_sv = emit_arr.clone();
                        Button::secondary("Save Master")
                            .compact()
                            .at(0.0, 0.0)
                            .width(half)
                            .on_click(move || e_sv(InspectorAction::SaveSelectionAsMaster))
                            .render(ctx);
                        let e_pr = emit_arr.clone();
                        Button::secondary("Sync Master")
                            .compact()
                            .active(true)
                            .tooltip("Propagate shape style to Master and non-overridden instances")
                            .at(half + 4.0, 0.0)
                            .width(half)
                            .on_click(move || e_pr(InspectorAction::PropagateMasterStyle))
                            .render(ctx);
                    } else {
                        let e_sv = emit_arr.clone();
                        Button::secondary("Save Selection as Master")
                            .compact()
                            .at(0.0, 0.0)
                            .width(inner_w)
                            .on_click(move || e_sv(InspectorAction::SaveSelectionAsMaster))
                            .render(ctx);
                    }
                });

                if !layers_arr.is_empty() {
                    let rows = layers_arr.len().div_ceil(2);
                    free_box(ctx, inner_w, rows as f32 * 28.0, |ctx| {
                        for (idx, layer) in layers_arr.iter().enumerate() {
                            let assigned = sh.layer_members.contains(&layer.id);
                            let lid = layer.id;
                            let col = (idx % 2) as f32;
                            let row = (idx / 2) as f32;
                            let e = emit_arr.clone();
                            Button::secondary(&layer.name)
                                .compact()
                                .active(assigned)
                                .at(col * (half + 4.0), row * 28.0)
                                .width(half)
                                .on_click(move || e(InspectorAction::ToggleShapeLayer(lid)))
                                .render(ctx);
                        }
                    });
                }
            });
    });

    // ── Tab 2: Data ─────────────────────────────────────────────────────────
    let sh_data = first_shape;
    let st_data = state.clone();
    let emit_data = emit;
    let data_tab = InspectorTab::new("Data", move |ctx, inner_w| {
        let t = ctx.theme;
        let val_style = TextStyle {
            family: font::MONO.into(),
            size: type_size::XS,
            weight: Weight::Regular,
            color: t.text_primary(),
        };

        let Some(ref sh) = sh_data else {
            // Unselected Data tab: Smart Builders.
            InspectorSection::new("Smart Builders", inner_w)
                .show_divider(false)
                .show(ctx, |ctx| {
                    let bw3 = ((inner_w - 8.0) / 3.0).floor();
                    let bw2 = ((inner_w - 4.0) * 0.5).floor();
                    free_box(ctx, inner_w, 4.0 * 28.0, |ctx| {
                        let e_sh = emit_data.clone();
                        Button::secondary("Lane H")
                            .compact()
                            .at(0.0, 0.0)
                            .width(bw3)
                            .on_click(move || {
                                e_sh(InspectorAction::InsertSwimlane(
                                    SwimlaneOrientation::Horizontal,
                                ))
                            })
                            .render(ctx);
                        let e_sv = emit_data.clone();
                        Button::secondary("Lane V")
                            .compact()
                            .at(bw3 + 4.0, 0.0)
                            .width(bw3)
                            .on_click(move || {
                                e_sv(InspectorAction::InsertSwimlane(
                                    SwimlaneOrientation::Vertical,
                                ))
                            })
                            .render(ctx);
                        let e_al = emit_data.clone();
                        Button::secondary("+ Lane")
                            .compact()
                            .at((bw3 + 4.0) * 2.0, 0.0)
                            .width(bw3)
                            .on_click(move || e_al(InspectorAction::AddSwimlane))
                            .render(ctx);

                        let e_lg = emit_data.clone();
                        Button::secondary("+ Legend")
                            .compact()
                            .at(0.0, 28.0)
                            .width(bw2)
                            .on_click(move || e_lg(InspectorAction::InsertLegend))
                            .render(ctx);
                        let e_bm = emit_data.clone();
                        Button::secondary("+ BOM")
                            .compact()
                            .at(bw2 + 4.0, 28.0)
                            .width(bw2)
                            .on_click(move || e_bm(InspectorAction::InsertBomTable))
                            .render(ctx);

                        let e_mm = emit_data.clone();
                        Button::secondary("+ MindMap")
                            .compact()
                            .at(0.0, 56.0)
                            .width(bw2)
                            .on_click(move || e_mm(InspectorAction::InsertMindMap))
                            .render(ctx);
                        let e_tl = emit_data.clone();
                        Button::secondary("+ Timeline")
                            .compact()
                            .at(bw2 + 4.0, 56.0)
                            .width(bw2)
                            .on_click(move || e_tl(InspectorAction::InsertTimeline))
                            .render(ctx);

                        let e_cm = emit_data.clone();
                        Button::secondary("+ Review Comment")
                            .lead(phosphor::CHAT_TEXT)
                            .icon_size(14.0)
                            .compact()
                            .at(0.0, 84.0)
                            .width(inner_w)
                            .on_click(move || e_cm(InspectorAction::AddComment))
                            .render(ctx);
                    });
                });
            return;
        };

        let sid = sh.id;
        let half = ((inner_w - 4.0) * 0.5).floor();
        let bw3 = ((inner_w - 8.0) / 3.0).floor();

        // Contextual Table section (when a Table group or cell is selected).
        if let Some((table_id, cell_coords, dims)) = table_info {
            let title = match (dims, cell_coords) {
                (Some((rows, cols)), Some((r, c))) => {
                    format!("Table ({rows}x{cols}) R{}C{}", r + 1, c + 1)
                }
                (Some((rows, cols)), None) => format!("Table ({rows}x{cols})"),
                _ => "Table".to_string(),
            };
            InspectorSection::new(title, inner_w).show(ctx, |ctx| {
                free_box(ctx, inner_w, 26.0, |ctx| {
                    let e_row = emit_data.clone();
                    Button::secondary("+ Row")
                        .compact()
                        .at(0.0, 0.0)
                        .width(bw3)
                        .on_click(move || e_row(InspectorAction::AddTableRow))
                        .render(ctx);
                    let e_col = emit_data.clone();
                    Button::secondary("+ Col")
                        .compact()
                        .at(bw3 + 4.0, 0.0)
                        .width(bw3)
                        .on_click(move || e_col(InspectorAction::AddTableCol))
                        .render(ctx);
                    let (edit_r, edit_c) = cell_coords.unwrap_or((0, 0));
                    let e_cell = emit_data.clone();
                    Button::secondary("Edit Cell")
                        .compact()
                        .at((bw3 + 4.0) * 2.0, 0.0)
                        .width(bw3)
                        .on_click(move || {
                            e_cell(InspectorAction::BeginEditTableCell {
                                table_id,
                                row: edit_r,
                                col: edit_c,
                            })
                        })
                        .render(ctx);
                });
                if let Some((etid, er, ec)) = st_data.editing_table_cell {
                    if etid == table_id {
                        let edit_mut = st_data.table_cell_edit.clone();
                        let edit_ok = edit_mut.clone();
                        let fw = (inner_w - 50.0).max(72.0);
                        free_box(ctx, inner_w, 30.0, |ctx| {
                            let e_sub = emit_data.clone();
                            TextField::new(edit_mut)
                                .placeholder("Cell text…")
                                .autofocus(true)
                                .at(0.0, 0.0)
                                .width(fw)
                                .on_submit(move |txt| {
                                    e_sub(InspectorAction::CommitTableCell {
                                        table_id: etid,
                                        row: er,
                                        col: ec,
                                        text: txt.to_string(),
                                    })
                                })
                                .render(ctx);
                            let e_ok = emit_data.clone();
                            Button::ghost("Save")
                                .icon(phosphor::CHECK)
                                .icon_size(14.0)
                                .at(fw + 2.0, 2.0)
                                .width(22.0)
                                .height(24.0)
                                .on_click(move || {
                                    let txt = edit_ok.get_cloned().text().to_string();
                                    e_ok(InspectorAction::CommitTableCell {
                                        table_id: etid,
                                        row: er,
                                        col: ec,
                                        text: txt,
                                    });
                                })
                                .render(ctx);
                            let e_cx = emit_data.clone();
                            Button::ghost("Cancel")
                                .icon(phosphor::X)
                                .icon_size(14.0)
                                .at(fw + 26.0, 2.0)
                                .width(22.0)
                                .height(24.0)
                                .on_click(move || e_cx(InspectorAction::CancelEditTableCell))
                                .render(ctx);
                        });
                    }
                }
            });
        }

        // Contextual Smart Builder actions for selected shape.
        if is_mm || is_tl || !sh.is_1d {
            InspectorSection::new("Quick Actions", inner_w).show(ctx, |ctx| {
                free_box(ctx, inner_w, 26.0, |ctx| {
                    if is_mm {
                        let e_ch = emit_data.clone();
                        Button::secondary("+ Child")
                            .compact()
                            .at(0.0, 0.0)
                            .width(bw3)
                            .on_click(move || e_ch(InspectorAction::AddMindMapChild))
                            .render(ctx);
                        let e_sb = emit_data.clone();
                        Button::secondary("+ Sibling")
                            .compact()
                            .at(bw3 + 4.0, 0.0)
                            .width(bw3)
                            .on_click(move || e_sb(InspectorAction::AddMindMapSibling))
                            .render(ctx);
                    } else if is_tl {
                        let e_ms = emit_data.clone();
                        Button::secondary("+ Milestone")
                            .compact()
                            .at(0.0, 0.0)
                            .width(bw3 * 2.0 + 4.0)
                            .on_click(move || e_ms(InspectorAction::AddTimelineMilestone))
                            .render(ctx);
                    } else {
                        let e_sub = emit_data.clone();
                        Button::secondary("+ Subord.")
                            .compact()
                            .at(0.0, 0.0)
                            .width(bw3)
                            .on_click(move || e_sub(InspectorAction::AddOrgSubordinate))
                            .render(ctx);
                        let e_ln = emit_data.clone();
                        Button::secondary("+ Lane")
                            .compact()
                            .at(bw3 + 4.0, 0.0)
                            .width(bw3)
                            .on_click(move || e_ln(InspectorAction::AddSwimlane))
                            .render(ctx);
                    }
                    let e_cm = emit_data.clone();
                    Button::secondary("+ Cmt")
                        .tooltip("Attach Review Comment to selected shape")
                        .compact()
                        .at((bw3 + 4.0) * 2.0, 0.0)
                        .width(bw3)
                        .on_click(move || e_cm(InspectorAction::AddComment))
                        .render(ctx);
                });
            });
        }

        // Data Graphics visual chips (zero `Button::primary` — soft `.active()`!).
        let has_bar = sh.data_graphic.as_ref().is_some_and(|dg| {
            dg.rules
                .iter()
                .any(|r| matches!(r, DataGraphicRule::DataBar { .. }))
        });
        let has_icon = sh.data_graphic.as_ref().is_some_and(|dg| {
            dg.rules
                .iter()
                .any(|r| matches!(r, DataGraphicRule::IconSet { .. }))
        });
        let has_callout = sh.data_graphic.as_ref().is_some_and(|dg| {
            dg.rules
                .iter()
                .any(|r| matches!(r, DataGraphicRule::TextCallout { .. }))
        });
        let has_cbv = sh.data_graphic.as_ref().is_some_and(|dg| {
            dg.rules
                .iter()
                .any(|r| matches!(r, DataGraphicRule::ColorByValue { .. }))
        });
        InspectorSection::new("Data Graphics", inner_w).show(ctx, |ctx| {
            free_box(ctx, inner_w, 54.0, |ctx| {
                let e_bar = emit_data.clone();
                Button::secondary("Data Bar")
                    .compact()
                    .active(has_bar)
                    .at(0.0, 0.0)
                    .width(half)
                    .on_click(move || {
                        e_bar(InspectorAction::ToggleDataGraphic(DataGraphicKind::DataBar))
                    })
                    .render(ctx);
                let e_ico = emit_data.clone();
                Button::secondary("Icon Set")
                    .compact()
                    .active(has_icon)
                    .at(half + 4.0, 0.0)
                    .width(half)
                    .on_click(move || {
                        e_ico(InspectorAction::ToggleDataGraphic(DataGraphicKind::IconSet))
                    })
                    .render(ctx);

                let e_tc = emit_data.clone();
                Button::secondary("Callout")
                    .compact()
                    .active(has_callout)
                    .at(0.0, 28.0)
                    .width(bw3)
                    .on_click(move || {
                        e_tc(InspectorAction::ToggleDataGraphic(
                            DataGraphicKind::TextCallout,
                        ))
                    })
                    .render(ctx);
                let e_cbv = emit_data.clone();
                Button::secondary("ColorVal")
                    .compact()
                    .active(has_cbv)
                    .at(bw3 + 4.0, 28.0)
                    .width(bw3)
                    .on_click(move || {
                        e_cbv(InspectorAction::ToggleDataGraphic(
                            DataGraphicKind::ColorByValue,
                        ))
                    })
                    .render(ctx);
                let e_clr = emit_data.clone();
                Button::ghost("Clear")
                    .compact()
                    .at((bw3 + 4.0) * 2.0, 28.0)
                    .width(bw3)
                    .on_click(move || e_clr(InspectorAction::ClearDataGraphics))
                    .render(ctx);
            });
        });

        // Shape Data (`Property`) CRUD — full list scrolls cleanly!
        InspectorSection::new(format!("Shape Data ({})", sh.properties.len()), inner_w).show(
            ctx,
            |ctx| {
                for (pi, prop) in sh.properties.iter().enumerate() {
                    if st_data.editing_prop == Some((sid, pi)) {
                        let edit_mut = st_data.prop_value_edit.clone();
                        let edit_ok = edit_mut.clone();
                        let fw = (inner_w - 50.0).max(72.0);
                        free_box(ctx, inner_w, 30.0, |ctx| {
                            let e_sub = emit_data.clone();
                            TextField::new(edit_mut)
                                .placeholder("Value…")
                                .autofocus(true)
                                .at(0.0, 0.0)
                                .width(fw)
                                .on_submit(move |txt| {
                                    e_sub(InspectorAction::CommitShapeProperty {
                                        index: pi,
                                        value: txt.to_string(),
                                    })
                                })
                                .render(ctx);
                            let e_ok = emit_data.clone();
                            Button::ghost("Save")
                                .icon(phosphor::CHECK)
                                .icon_size(14.0)
                                .at(fw + 2.0, 2.0)
                                .width(22.0)
                                .height(24.0)
                                .on_click(move || {
                                    let txt = edit_ok.get_cloned().text().to_string();
                                    e_ok(InspectorAction::CommitShapeProperty {
                                        index: pi,
                                        value: txt,
                                    });
                                })
                                .render(ctx);
                            let e_cx = emit_data.clone();
                            Button::ghost("Cancel")
                                .icon(phosphor::X)
                                .icon_size(14.0)
                                .at(fw + 26.0, 2.0)
                                .width(22.0)
                                .height(24.0)
                                .on_click(move || e_cx(InspectorAction::CancelEditShapeProperty))
                                .render(ctx);
                        });
                    } else {
                        free_box(ctx, inner_w, 24.0, |ctx| {
                            ctx.add(Node::Text {
                                rect: Rect::new(0.0, 4.0, (inner_w - 48.0).max(40.0), 16.0),
                                content: format!("{}: {}", prop.label, prop.value),
                                style: val_style.clone(),
                            });
                            let e_ed = emit_data.clone();
                            Button::ghost("Edit")
                                .icon(phosphor::PENCIL_SIMPLE)
                                .icon_size(14.0)
                                .tooltip("Edit property value")
                                .at(inner_w - 46.0, 0.0)
                                .width(22.0)
                                .height(22.0)
                                .on_click(move || e_ed(InspectorAction::BeginEditShapeProperty(pi)))
                                .render(ctx);
                            let e_del = emit_data.clone();
                            Button::ghost("Delete")
                                .icon(phosphor::TRASH_SIMPLE)
                                .icon_size(14.0)
                                .tooltip("Delete property")
                                .at(inner_w - 22.0, 0.0)
                                .width(22.0)
                                .height(22.0)
                                .on_click(move || e_del(InspectorAction::DeleteShapeProperty(pi)))
                                .render(ctx);
                        });
                    }
                }
                let e_add = emit_data.clone();
                free_box(ctx, inner_w, 26.0, |ctx| {
                    Button::secondary("Add Property")
                        .lead(phosphor::PLUS)
                        .icon_size(14.0)
                        .compact()
                        .width(inner_w)
                        .on_click(move || e_add(InspectorAction::AddShapeProperty))
                        .render(ctx);
                });
            },
        );

        // Hyperlink section.
        InspectorSection::new("Hyperlink", inner_w).show(ctx, |ctx| {
            if st_data.editing_hyperlink == Some(sid) {
                let edit_mut = st_data.hyperlink_edit.clone();
                let edit_ok = edit_mut.clone();
                let fw = (inner_w - 50.0).max(72.0);
                free_box(ctx, inner_w, 30.0, |ctx| {
                    let e_sub = emit_data.clone();
                    TextField::new(edit_mut)
                        .placeholder("Page or https://…")
                        .autofocus(true)
                        .at(0.0, 0.0)
                        .width(fw)
                        .on_submit(move |txt| {
                            e_sub(InspectorAction::CommitHyperlink {
                                target: txt.to_string(),
                            })
                        })
                        .render(ctx);
                    let e_ok = emit_data.clone();
                    Button::ghost("Save")
                        .icon(phosphor::CHECK)
                        .icon_size(14.0)
                        .at(fw + 2.0, 2.0)
                        .width(22.0)
                        .height(24.0)
                        .on_click(move || {
                            let txt = edit_ok.get_cloned().text().to_string();
                            e_ok(InspectorAction::CommitHyperlink { target: txt });
                        })
                        .render(ctx);
                    let e_cx = emit_data.clone();
                    Button::ghost("Cancel")
                        .icon(phosphor::X)
                        .icon_size(14.0)
                        .at(fw + 26.0, 2.0)
                        .width(22.0)
                        .height(24.0)
                        .on_click(move || e_cx(InspectorAction::CancelEditHyperlink))
                        .render(ctx);
                });
            } else {
                let current_link = sh
                    .hyperlinks
                    .first()
                    .map(|h| {
                        if !h.sub_address.is_empty() {
                            format!("Page: {}", h.sub_address)
                        } else if !h.address.is_empty() {
                            h.address.clone()
                        } else {
                            "None".to_string()
                        }
                    })
                    .unwrap_or_else(|| "None".to_string());
                free_box(ctx, inner_w, 44.0, |ctx| {
                    ctx.add(Node::Text {
                        rect: Rect::new(0.0, 0.0, inner_w, 16.0),
                        content: current_link,
                        style: val_style.clone(),
                    });
                    let e_ed = emit_data.clone();
                    Button::secondary("Set")
                        .compact()
                        .at(0.0, 18.0)
                        .width(bw3)
                        .on_click(move || e_ed(InspectorAction::BeginEditHyperlink))
                        .render(ctx);
                    let e_jmp = emit_data.clone();
                    Button::secondary("Jump")
                        .compact()
                        .at(bw3 + 4.0, 18.0)
                        .width(bw3)
                        .on_click(move || e_jmp(InspectorAction::JumpHyperlink))
                        .render(ctx);
                    let e_clr = emit_data.clone();
                    Button::ghost("Clear")
                        .compact()
                        .at((bw3 + 4.0) * 2.0, 18.0)
                        .width(bw3)
                        .on_click(move || e_clr(InspectorAction::ClearHyperlink))
                        .render(ctx);
                });
            }
        });

        // Collapsible ShapeSheet Cells drawer.
        InspectorSection::new("ShapeSheet Cells", inner_w)
            .show_divider(false)
            .show(ctx, |ctx| {
                free_box(ctx, inner_w, 26.0, |ctx| {
                    let e_ss = emit_data.clone();
                    Button::ghost(if shapesheet_open {
                        "Hide Cells"
                    } else {
                        "Show Cells"
                    })
                    .lead(if shapesheet_open {
                        phosphor::CARET_DOWN
                    } else {
                        phosphor::CARET_RIGHT
                    })
                    .icon_size(14.0)
                    .compact()
                    .at(0.0, 0.0)
                    .width(inner_w - 64.0)
                    .on_click(move || e_ss(InspectorAction::ToggleShapeSheet))
                    .render(ctx);
                    let e_uc = emit_data.clone();
                    Button::ghost("+ User")
                        .tooltip("Add custom User.* formula cell")
                        .compact()
                        .at(inner_w - 60.0, 0.0)
                        .width(60.0)
                        .on_click(move || e_uc(InspectorAction::AddUserCell))
                        .render(ctx);
                });

                if shapesheet_open {
                    if let Some((esid, ref cname)) = st_data.editing_cell {
                        if esid == sid {
                            let cn_sub = cname.clone();
                            let cn_ok = cname.clone();
                            let edit_mut = st_data.cell_formula_edit.clone();
                            let edit_ok = edit_mut.clone();
                            let fw = (inner_w - 50.0).max(70.0);
                            free_box(ctx, inner_w, 30.0, |ctx| {
                                let e_sub = emit_data.clone();
                                TextField::new(edit_mut)
                                    .placeholder(format!("Formula for {cname}…"))
                                    .autofocus(true)
                                    .at(0.0, 0.0)
                                    .width(fw)
                                    .on_submit(move |txt| {
                                        e_sub(InspectorAction::CommitShapeSheetFormula {
                                            cell_name: cn_sub.clone(),
                                            formula: txt.to_string(),
                                        })
                                    })
                                    .render(ctx);
                                let e_ok = emit_data.clone();
                                Button::ghost("Set")
                                    .icon(phosphor::CHECK)
                                    .icon_size(14.0)
                                    .at(fw + 2.0, 2.0)
                                    .width(22.0)
                                    .height(24.0)
                                    .on_click(move || {
                                        let txt = edit_ok.get_cloned().text().to_string();
                                        e_ok(InspectorAction::CommitShapeSheetFormula {
                                            cell_name: cn_ok.clone(),
                                            formula: txt,
                                        });
                                    })
                                    .render(ctx);
                                let e_cx = emit_data.clone();
                                Button::ghost("Cancel")
                                    .icon(phosphor::X)
                                    .icon_size(14.0)
                                    .at(fw + 26.0, 2.0)
                                    .width(22.0)
                                    .height(24.0)
                                    .on_click(move || {
                                        e_cx(InspectorAction::CancelEditShapeSheetCell)
                                    })
                                    .render(ctx);
                            });
                        }
                    }

                    for row in shapesheet_rows(sh) {
                        let display = if row.formula.is_empty() {
                            format!("{} = {}", row.name, row.value_text)
                        } else {
                            format!("{} = {} [{}]", row.name, row.value_text, row.formula)
                        };
                        let cname = row.name.clone();
                        let e_edit = emit_data.clone();
                        free_box(ctx, inner_w, 24.0, |ctx| {
                            Button::ghost(display)
                                .compact()
                                .tooltip("Click to edit ShapeSheet formula")
                                .width(inner_w)
                                .on_click(move || {
                                    e_edit(InspectorAction::BeginEditShapeSheetCell(cname.clone()))
                                })
                                .render(ctx);
                        });
                    }
                }
            });
    });

    state.shell.set_open(true);
    InspectorShell::new(
        state.shell.clone(),
        rect,
        vec![style_tab, arrange_tab, data_tab],
    )
    .on_close(move || on_close())
    .render(ctx);
}

/// Renders the floating/docked **Review Comments** panel for the active page,
/// supporting Add, inline Edit, Resolve/Reopen, and Delete via undoable ops.
#[allow(clippy::too_many_arguments)]
pub fn render_comments_panel(
    ctx: &mut Ctx,
    rect: Rect,
    doc: &Diagram,
    page_id: officina_diagram::model::PageId,
    state: &InspectorState,
    emit: impl Fn(InspectorAction) + Clone + Send + Sync + 'static,
    on_close: impl Fn() + Clone + Send + Sync + 'static,
) {
    let t = ctx.theme;
    ctx.add(Node::Rect {
        rect,
        fill: t.border_default(),
        radius: 6.0,
    });
    ctx.add(Node::Rect {
        rect: Rect::new(rect.x() + 1.0, rect.y() + 1.0, rect.w() - 2.0, rect.h() - 2.0),
        fill: t.bg_elevated(),
        radius: 6.0,
    });

    let pad = 10.0;
    let x0 = rect.x() + pad;
    let inner_w = (rect.w() - pad * 2.0).max(80.0);
    let max_y = rect.y() + rect.h() - 8.0;
    let mut y = rect.y() + pad;

    let comments = officina_diagram::comments::page_comments(doc, page_id);
    ctx.add(Node::Text {
        rect: Rect::new(x0, y + 4.0, (inner_w - 92.0).max(60.0), 16.0),
        content: format!("REVIEW COMMENTS ({})", comments.len()),
        style: TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Semibold,
            color: t.text_primary(),
        },
    });
    let e_add = emit.clone();
    Button::primary("+ Add")
        .at(x0 + inner_w - 86.0, y)
        .width(56.0)
        .on_click(move || e_add(InspectorAction::AddComment))
        .render(ctx);
    Button::ghost("x")
        .at(x0 + inner_w - 26.0, y)
        .width(26.0)
        .on_click(move || on_close())
        .render(ctx);
    y += 32.0;

    let meta_style = TextStyle {
        family: font::SANS.into(),
        size: type_size::XS,
        weight: Weight::Semibold,
        color: t.text_secondary(),
    };
    let body_style = TextStyle {
        family: font::SANS.into(),
        size: type_size::XS,
        weight: Weight::Regular,
        color: t.text_primary(),
    };

    if comments.is_empty() {
        ctx.add(Node::Text {
            rect: Rect::new(x0, y + 6.0, inner_w, 18.0),
            content: "No comments on this page. Click + Add.".into(),
            style: meta_style,
        });
        return;
    }

    for (idx, c) in comments.iter().take(12).enumerate() {
        if y + 58.0 > max_y {
            break;
        }
        let cid = c.id;
        let author = officina_diagram::comments::find_author(doc, c.author_id)
            .map(|a| a.name.as_str())
            .unwrap_or("Reviewer");
        let badge = if c.resolved { "Resolved" } else { "Open" };
        ctx.add(Node::Text {
            rect: Rect::new(x0, y, inner_w, 14.0),
            content: format!("#{} {} [{}]", idx + 1, author, badge),
            style: meta_style.clone(),
        });
        y += 16.0;

        if state.editing_comment == Some(cid) {
            let edit_mut = state.comment_edit.clone();
            let edit_ok = edit_mut.clone();
            let e_sub = emit.clone();
            let fw = (inner_w - 58.0).max(72.0);
            TextField::new(edit_mut)
                .placeholder("Comment text...")
                .autofocus(true)
                .at(x0, y)
                .width(fw)
                .on_submit(move |txt| {
                    e_sub(InspectorAction::CommitComment {
                        comment_id: cid,
                        text: txt.to_string(),
                    })
                })
                .render(ctx);
            let e_ok = emit.clone();
            Button::primary("OK")
                .at(x0 + fw + 3.0, y)
                .width(30.0)
                .on_click(move || {
                    let txt = edit_ok.get_cloned().text().to_string();
                    e_ok(InspectorAction::CommitComment {
                        comment_id: cid,
                        text: txt,
                    });
                })
                .render(ctx);
            let e_cx = emit.clone();
            Button::ghost("x")
                .at(x0 + fw + 36.0, y)
                .width(22.0)
                .on_click(move || e_cx(InspectorAction::CancelEditComment))
                .render(ctx);
            y += 34.0;
        } else {
            ctx.add(Node::Text {
                rect: Rect::new(x0, y, inner_w, 16.0),
                content: c.text.clone(),
                style: body_style.clone(),
            });
            y += 18.0;
            let bw3 = (inner_w - 8.0) / 3.0;
            let e_ed = emit.clone();
            Button::secondary("Edit")
                .at(x0, y)
                .width(bw3)
                .on_click(move || e_ed(InspectorAction::BeginEditComment(cid)))
                .render(ctx);
            let e_res = emit.clone();
            Button::secondary(if c.resolved { "Reopen" } else { "Resolve" })
                .at(x0 + bw3 + 4.0, y)
                .width(bw3)
                .on_click(move || e_res(InspectorAction::ToggleCommentResolved(cid)))
                .render(ctx);
            let e_del = emit.clone();
            Button::ghost("Delete")
                .at(x0 + (bw3 + 4.0) * 2.0, y)
                .width(bw3)
                .on_click(move || e_del(InspectorAction::DeleteComment(cid)))
                .render(ctx);
            y += 30.0;
        }
    }
}

/// Renders the floating **Check Diagram / Validation** panel displaying issues
/// from [`officina_diagram::validate::validate_diagram`], with click-to-jump
/// navigation and one-click undoable `Auto-Fix Off-Page`.
#[allow(clippy::too_many_arguments)]
pub fn render_validation_panel(
    ctx: &mut Ctx,
    rect: Rect,
    issues: &[ValidationIssue],
    on_recheck: impl Fn() + Clone + Send + Sync + 'static,
    on_autofix: impl Fn() + Clone + Send + Sync + 'static,
    on_jump: impl Fn(usize) + Clone + Send + Sync + 'static,
    on_close: impl Fn() + Clone + Send + Sync + 'static,
) {
    let t = ctx.theme;
    ctx.add(Node::Rect {
        rect,
        fill: t.border_default(),
        radius: 6.0,
    });
    ctx.add(Node::Rect {
        rect: Rect::new(rect.x() + 1.0, rect.y() + 1.0, rect.w() - 2.0, rect.h() - 2.0),
        fill: t.bg_elevated(),
        radius: 6.0,
    });

    let pad = 10.0;
    let x0 = rect.x() + pad;
    let inner_w = (rect.w() - pad * 2.0).max(100.0);
    let max_y = rect.y() + rect.h() - 8.0;
    let mut y = rect.y() + pad;

    ctx.add(Node::Text {
        rect: Rect::new(x0, y + 4.0, (inner_w - 92.0).max(60.0), 16.0),
        content: format!("CHECK DIAGRAM ({})", issues.len()),
        style: TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Semibold,
            color: t.text_primary(),
        },
    });
    Button::secondary("Check")
        .at(x0 + inner_w - 86.0, y)
        .width(56.0)
        .on_click(move || on_recheck())
        .render(ctx);
    Button::ghost("x")
        .at(x0 + inner_w - 26.0, y)
        .width(26.0)
        .on_click(move || on_close())
        .render(ctx);
    y += 32.0;

    let has_autofix = issues.iter().any(|i| i.can_autofix);
    if has_autofix && y + 32.0 <= max_y {
        Button::primary("Auto-Fix Off-Page")
            .at(x0, y)
            .width(inner_w)
            .on_click(move || on_autofix())
            .render(ctx);
        y += 32.0;
    }

    let meta_style = TextStyle {
        family: font::SANS.into(),
        size: type_size::XS,
        weight: Weight::Regular,
        color: t.text_secondary(),
    };

    if issues.is_empty() {
        ctx.add(Node::Text {
            rect: Rect::new(x0, y + 6.0, inner_w, 18.0),
            content: "No validation issues found.".into(),
            style: meta_style,
        });
        return;
    }

    for (idx, issue) in issues.iter().take(12).enumerate() {
        if y + 32.0 > max_y {
            break;
        }
        let tag = match issue.severity {
            Severity::Error => "ERR",
            Severity::Warning => "WARN",
            Severity::Info => "INFO",
        };
        let label = format!("[{tag}] P{}: {}", issue.page_idx + 1, issue.message);
        let jump = on_jump.clone();
        Button::ghost(label)
            .tooltip(issue.rule_id)
            .at(x0, y)
            .width(inner_w)
            .on_click(move || jump(idx))
            .render(ctx);
        y += 30.0;
    }
}

/// Renders the floating **Diagram Diff Summary** panel displaying `+N / ~M / -K`
/// change counts, click-to-jump shape diff rows (including removed ghost boxes),
/// `Compare File…`, `Export Diff Markdown`, and `Clear Diff`.
#[allow(clippy::too_many_arguments)]
pub fn render_diff_panel(
    ctx: &mut Ctx,
    rect: Rect,
    source_label: &str,
    diff: &DiagramDiff,
    on_compare_file: impl Fn() + Clone + Send + Sync + 'static,
    on_export_md: impl Fn() + Clone + Send + Sync + 'static,
    on_clear: impl Fn() + Clone + Send + Sync + 'static,
    on_jump: impl Fn(usize) + Clone + Send + Sync + 'static,
    on_close: impl Fn() + Clone + Send + Sync + 'static,
) {
    let t = ctx.theme;
    ctx.add(Node::Rect {
        rect,
        fill: t.border_default(),
        radius: 6.0,
    });
    ctx.add(Node::Rect {
        rect: Rect::new(rect.x() + 1.0, rect.y() + 1.0, rect.w() - 2.0, rect.h() - 2.0),
        fill: t.bg_elevated(),
        radius: 6.0,
    });

    let pad = 10.0;
    let x0 = rect.x() + pad;
    let inner_w = (rect.w() - pad * 2.0).max(120.0);
    let max_y = rect.y() + rect.h() - 8.0;
    let mut y = rect.y() + pad;

    let added: usize = diff
        .pages
        .iter()
        .fold(0usize, |acc, p| acc.saturating_add(p.added));
    let modified: usize = diff
        .pages
        .iter()
        .fold(0usize, |acc, p| acc.saturating_add(p.modified));
    let removed: usize = diff
        .pages
        .iter()
        .fold(0usize, |acc, p| acc.saturating_add(p.removed));

    ctx.add(Node::Text {
        rect: Rect::new(x0, y + 4.0, (inner_w - 32.0).max(80.0), 16.0),
        content: format!("DIAGRAM DIFF  +{added}  ~{modified}  -{removed}"),
        style: TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Semibold,
            color: t.text_primary(),
        },
    });
    Button::ghost("x")
        .at(x0 + inner_w - 26.0, y)
        .width(26.0)
        .on_click(move || on_close())
        .render(ctx);
    y += 26.0;

    let meta_style = TextStyle {
        family: font::SANS.into(),
        size: type_size::XS,
        weight: Weight::Regular,
        color: t.text_secondary(),
    };
    ctx.add(Node::Text {
        rect: Rect::new(x0, y, inner_w, 14.0),
        content: format!("Comparing vs {source_label}"),
        style: meta_style.clone(),
    });
    y += 18.0;

    // Action row: Compare File… | Export MD | Clear Diff
    let bw3 = (inner_w - 8.0) / 3.0;
    Button::secondary("File…")
        .tooltip("Compare with another diagram file")
        .at(x0, y)
        .width(bw3)
        .on_click(move || on_compare_file())
        .render(ctx);
    Button::primary("Export MD")
        .tooltip("Export Diff Markdown changelog (.md)")
        .at(x0 + bw3 + 4.0, y)
        .width(bw3)
        .on_click(move || on_export_md())
        .render(ctx);
    Button::ghost("Clear Diff")
        .tooltip("Clear diff highlights and close panel")
        .at(x0 + (bw3 + 4.0) * 2.0, y)
        .width(bw3)
        .on_click(move || on_clear())
        .render(ctx);
    y += 32.0;

    if diff.shape_diffs.is_empty() && diff.pages.is_empty() {
        ctx.add(Node::Text {
            rect: Rect::new(x0, y + 4.0, inner_w, 18.0),
            content: "No differences detected.".into(),
            style: meta_style,
        });
        return;
    }

    for (idx, sd) in diff.shape_diffs.iter().take(12).enumerate() {
        if y + 30.0 > max_y {
            break;
        }
        let tag = match sd.kind {
            ChangeKind::Added => "+",
            ChangeKind::Modified => "~",
            ChangeKind::Removed => "-",
        };
        let detail = if sd.details.is_empty() {
            String::new()
        } else {
            let mut parts = Vec::new();
            for d in &sd.details {
                let s = match d {
                    ShapeChangeDetail::MovedResized { .. } => "geom",
                    ShapeChangeDetail::TextChanged { .. } => "text",
                    ShapeChangeDetail::StyleChanged => "style",
                    ShapeChangeDetail::DataChanged { .. } => "data",
                    ShapeChangeDetail::ConnectorRewired => "glue",
                    ShapeChangeDetail::MasterChanged => "master",
                };
                if !parts.contains(&s) {
                    parts.push(s);
                }
            }
            format!(" ({})", parts.join(","))
        };
        let label = format!("[{tag}] P{}: {}{detail}", sd.page_idx + 1, sd.shape_name);
        let jump = on_jump.clone();
        Button::ghost(label)
            .tooltip(sd.page_name.clone())
            .at(x0, y)
            .width(inner_w)
            .on_click(move || jump(idx))
            .render(ctx);
        y += 30.0;
    }
}

fn shape_is_bold(sh: &Shape) -> bool {
    if sh.text.runs.is_empty() {
        return sh.text.char_styles.first().is_some_and(|c| c.bold);
    }
    sh.text.runs.iter().all(|r| {
        sh.text
            .char_styles
            .iter()
            .find(|c| c.ix == r.char_ix)
            .is_some_and(|c| c.bold)
    })
}

fn shape_is_italic(sh: &Shape) -> bool {
    if sh.text.runs.is_empty() {
        return sh.text.char_styles.first().is_some_and(|c| c.italic);
    }
    sh.text.runs.iter().all(|r| {
        sh.text
            .char_styles
            .iter()
            .find(|c| c.ix == r.char_ix)
            .is_some_and(|c| c.italic)
    })
}

fn shape_is_underline(sh: &Shape) -> bool {
    if sh.text.runs.is_empty() {
        return sh.text.char_styles.first().is_some_and(|c| c.underline);
    }
    sh.text.runs.iter().all(|r| {
        sh.text
            .char_styles
            .iter()
            .find(|c| c.ix == r.char_ix)
            .is_some_and(|c| c.underline)
    })
}

fn shape_has_bullets(sh: &Shape) -> bool {
    sh.text
        .plain_string()
        .lines()
        .any(|line| line.starts_with(BULLET_PREFIX))
}

fn find_table_cell_shape<'a>(
    page: &'a Page,
    table_id: ShapeId,
    row: usize,
    col: usize,
) -> Option<&'a Shape> {
    let table = page.shape(table_id)?;
    let tid_str = table_id.to_string();
    let row_str = row.to_string();
    let col_str = col.to_string();
    for &cid in table.children.iter().take(officina_diagram::table::MAX_TABLE_CELLS) {
        let Some(cell) = page.shape(cid) else {
            continue;
        };
        if cell.cells.get(CELL_TABLE_ROLE).and_then(|c| c.val.as_str()) == Some("cell")
            && cell.cells.get(CELL_TABLE_ID).and_then(|c| c.val.as_str()) == Some(tid_str.as_str())
            && cell.cells.get(CELL_TABLE_ROW).and_then(|c| c.val.as_str()) == Some(row_str.as_str())
            && cell.cells.get(CELL_TABLE_COL).and_then(|c| c.val.as_str()) == Some(col_str.as_str())
        {
            return Some(cell);
        }
    }
    None
}

/// Renders the floating **Undo History** overlay showing chronological undo/redo
/// actions with one-click `Undo` and `Redo` controls.
#[allow(clippy::too_many_arguments)]
pub fn render_history_panel(
    ctx: &mut Ctx,
    rect: Rect,
    undo_labels: &[String],
    redo_labels: &[String],
    on_undo: impl Fn() + Clone + Send + Sync + 'static,
    on_redo: impl Fn() + Clone + Send + Sync + 'static,
    on_close: impl Fn() + Clone + Send + Sync + 'static,
) {
    let t = ctx.theme;
    ctx.add(Node::Rect {
        rect,
        fill: t.border_default(),
        radius: 6.0,
    });
    ctx.add(Node::Rect {
        rect: Rect::new(rect.x() + 1.0, rect.y() + 1.0, rect.w() - 2.0, rect.h() - 2.0),
        fill: t.bg_elevated(),
        radius: 6.0,
    });

    let pad = 10.0;
    let x0 = rect.x() + pad;
    let inner_w = (rect.w() - pad * 2.0).max(120.0);
    let max_y = rect.y() + rect.h() - 8.0;
    let mut y = rect.y() + pad;

    ctx.add(Node::Text {
        rect: Rect::new(x0, y + 4.0, (inner_w - 32.0).max(80.0), 16.0),
        content: format!(
            "UNDO HISTORY ({} undo / {} redo)",
            undo_labels.len(),
            redo_labels.len()
        ),
        style: TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Semibold,
            color: t.text_primary(),
        },
    });
    Button::ghost("x")
        .tooltip("Close Undo History (Esc)")
        .at(x0 + inner_w - 26.0, y)
        .width(26.0)
        .on_click(move || on_close())
        .render(ctx);
    y += 30.0;

    let half = (inner_w - 4.0) * 0.5;
    Button::secondary("Undo")
        .tooltip("Undo latest action (Ctrl+Z)")
        .at(x0, y)
        .width(half)
        .on_click(move || on_undo())
        .render(ctx);
    Button::secondary("Redo")
        .tooltip("Redo next action (Ctrl+Shift+Z)")
        .at(x0 + half + 4.0, y)
        .width(half)
        .on_click(move || on_redo())
        .render(ctx);
    y += 32.0;

    let item_style = TextStyle {
        family: font::SANS.into(),
        size: type_size::XS,
        weight: Weight::Regular,
        color: t.text_primary(),
    };
    let dim_style = TextStyle {
        family: font::SANS.into(),
        size: type_size::XS,
        weight: Weight::Regular,
        color: t.text_secondary(),
    };

    if undo_labels.is_empty() && redo_labels.is_empty() {
        ctx.add(Node::Text {
            rect: Rect::new(x0, y + 4.0, inner_w, 18.0),
            content: "No recorded edits yet.".into(),
            style: dim_style,
        });
        return;
    }

    for (idx, lbl) in redo_labels.iter().rev().take(4).enumerate() {
        if y + 20.0 > max_y {
            break;
        }
        ctx.add(Node::Text {
            rect: Rect::new(x0, y, inner_w, 18.0),
            content: format!("[Redo +{}] {lbl}", idx + 1),
            style: dim_style.clone(),
        });
        y += 20.0;
    }

    let total_undo = undo_labels.len();
    for (idx, lbl) in undo_labels.iter().rev().take(12).enumerate() {
        if y + 20.0 > max_y {
            break;
        }
        let step_num = total_undo.saturating_sub(idx);
        let prefix = if idx == 0 { ">" } else { " " };
        ctx.add(Node::Text {
            rect: Rect::new(x0, y, inner_w, 18.0),
            content: format!("{prefix} #{step_num} {lbl}"),
            style: item_style.clone(),
        });
        y += 20.0;
    }
}

/// Renders the centered **Keyboard Shortcuts** reference overlay (`?`, `Esc` to close).
pub fn render_shortcuts_panel(
    ctx: &mut Ctx,
    win_w: f32,
    win_h: f32,
    on_close: impl Fn() + Clone + Send + Sync + 'static,
) {
    let t = ctx.theme;
    const SHORTCUTS: &[(&str, &str)] = &[
        ("Ctrl+Shift+P", "Command Palette (Universal)"),
        ("Ctrl+K", "Command Palette"),
        ("Ctrl+F", "Find & Replace"),
        ("Ctrl+Z / Shift+Z", "Undo / Redo"),
        ("Ctrl+B / I / U", "Bold / Italic / Underline"),
        ("Enter", "Edit Text / Enter Group"),
        ("V / C / P", "Select / Connector / Pen"),
        ("D / T / H", "Dimension / Text / Pan"),
        ("Ctrl+G / Shift+G", "Group / Ungroup"),
        ("Ctrl+C / V / D", "Copy / Paste / Duplicate"),
        ("Ctrl+Shift+C / V", "Format Painter Copy / Apply"),
        ("Ctrl+F1 / Ctrl+Alt+I", "Fold Ribbon / Inspector"),
        ("F5", "Presentation Mode"),
        ("M", "Toggle Mini-map"),
        ("Ctrl+0 / 1 / + / -", "Zoom Fit / 100% / In / Out"),
        ("? / Esc", "Shortcuts / Close Overlay"),
    ];

    let w = 480.0_f32.min((win_w - 40.0).max(280.0));
    let rows = SHORTCUTS.len().div_ceil(2);
    let h = (64.0 + rows as f32 * 28.0).min((win_h - 64.0).max(220.0));
    let x = ((win_w - w) * 0.5).max(16.0);
    let y = ((win_h - h) * 0.38).max(48.0);

    ctx.overlay(move |ctx| {
        let scrim = ctx.add(Node::Rect {
            rect: Rect::new(0.0, 0.0, win_w, win_h),
            fill: pergola::Color::rgba(0.0, 0.0, 0.0, 0.28),
            radius: 0.0,
        });
        let close_scrim = on_close.clone();
        ctx.on_click(scrim, move || close_scrim());

        ctx.add(Node::Rect {
            rect: Rect::new(x, y, w, h),
            fill: t.border_default(),
            radius: 6.0,
        });
        ctx.add(Node::Rect {
            rect: Rect::new(x + 1.0, y + 1.0, w - 2.0, h - 2.0),
            fill: t.bg_elevated(),
            radius: 6.0,
        });
        ctx.add(Node::Text {
            rect: Rect::new(x + 14.0, y + 12.0, w - 84.0, 20.0),
            content: "Keyboard Shortcuts".into(),
            style: TextStyle {
                family: font::SANS.into(),
                size: type_size::MD,
                weight: Weight::Semibold,
                color: t.text_primary(),
            },
        });
        let close_btn = on_close.clone();
        Button::ghost("Close")
            .tooltip("Close Keyboard Shortcuts (Esc)")
            .at(x + w - 68.0, y + 8.0)
            .width(56.0)
            .on_click(move || close_btn())
            .render(ctx);

        let key_style = TextStyle {
            family: font::MONO.into(),
            size: type_size::XS,
            weight: Weight::Semibold,
            color: t.text_primary(),
        };
        let desc_style = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Regular,
            color: t.text_secondary(),
        };

        let pad = 14.0;
        let col_w = (w - pad * 3.0) * 0.5;
        let max_y = y + h - 10.0;
        for (idx, &(keys, desc)) in SHORTCUTS.iter().enumerate() {
            let col = (idx % 2) as f32;
            let row = (idx / 2) as f32;
            let rx = x + pad + col * (col_w + pad);
            let ry = y + 44.0 + row * 28.0;
            if ry + 22.0 > max_y {
                break;
            }
            ctx.add(Node::Text {
                rect: Rect::new(rx, ry, 108.0_f32.min(col_w * 0.52), 18.0),
                content: keys.into(),
                style: key_style.clone(),
            });
            let dx = 110.0_f32.min(col_w * 0.54);
            ctx.add(Node::Text {
                rect: Rect::new(rx + dx, ry, (col_w - dx).max(40.0), 18.0),
                content: desc.into(),
                style: desc_style.clone(),
            });
        }
    });
}
