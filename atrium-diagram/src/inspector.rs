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

use officina_diagram::boolean::BoolOp;
use officina_diagram::diff::{ChangeKind, DiagramDiff, ShapeChangeDetail};
use officina_diagram::layout::{
    AlignMode, DistributeAxis, LayoutAlgorithm, LayoutDir, LayoutOptions, MatchSizeMode,
};
use officina_diagram::mindmap::is_mind_map_shape;
use officina_diagram::model::{
    Cell, Color, DashPattern, DataGraphicRule, Diagram, Fill, GradientStop, HatchPattern, Page,
    PropType, Shape, ShapeId, ShapeProperty,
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
use pergola::geom::Rect;
use pergola::node::{Node, TextStyle};
use pergola::reactive::Mutable;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{Button, TextField};

use crate::doc::{DataGraphicKind, Doc};

pub const INSPECTOR_W: f32 = 272.0;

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

/// Interactive inline-edit state owned by `DiagramApp` for the right-hand inspector.
#[derive(Clone)]
pub struct InspectorState {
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
    CycleFillStyle,
    SetStrokeColor((u8, u8, u8)),
    SetStrokeWidth(f64),
    AdjustStrokeWidth(f64),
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
    FlipX,
    FlipY,
    SetRouteStyle(RouteStyle, LineRouteExt),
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
    RichTextToggleBullet,
    RichTextFontSizeDelta(f64),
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

fn fill_style_label(fill: Option<&Fill>) -> &'static str {
    match fill {
        Some(Fill::None) => "None",
        Some(Fill::Linear { .. }) => "Linear",
        Some(Fill::Radial { .. }) => "Radial",
        Some(Fill::Hatch { .. }) => "Hatch",
        Some(Fill::Picture { .. }) => "Picture",
        Some(Fill::Solid(_)) | None => "Solid",
    }
}

fn dash_label(dash: &DashPattern) -> &'static str {
    match dash {
        DashPattern::Solid => "Solid",
        DashPattern::Dash => "Dash",
        DashPattern::Dot => "Dot",
        DashPattern::DashDot => "DashDot",
        DashPattern::DashDotDot => "DDDot",
        DashPattern::LongDash => "Long",
        DashPattern::Custom(_, _) => "Custom",
    }
}

fn jump_label(code: Option<u8>) -> &'static str {
    match code {
        None => "Page",
        Some(0) => "Off",
        Some(1) => "Horiz",
        Some(2) => "Vert",
        Some(3) => "Last",
        Some(_) => "Auto",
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
        | InspectorAction::RichTextToggleBullet
        | InspectorAction::RichTextFontSizeDelta(_) => {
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
                    InspectorAction::RichTextToggleBullet => RichTextPatch {
                        bullet: Some(!shape_has_bullets(sh0)),
                        ..Default::default()
                    },
                    InspectorAction::RichTextFontSizeDelta(delta) => RichTextPatch {
                        font_size_delta_pt: Some(*delta),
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
        if let InspectorAction::CycleLineJump = action {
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
            | InspectorAction::RichTextToggleBullet
            | InspectorAction::RichTextFontSizeDelta(_)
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

/// Renders the contextual right-hand Inspector panel.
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
) {
    let t = ctx.theme;
    ctx.add(Node::Rect {
        rect,
        fill: t.bg_surface(),
        radius: 0.0,
    });
    ctx.add(Node::Path {
        p0: (rect.x(), rect.y()),
        p1: (rect.x(), rect.y() + rect.h()),
        width: 1.0,
        color: t.border_default(),
    });

    let pad = 10.0;
    let x0 = rect.x() + pad;
    let inner_w = (rect.w() - pad * 2.0).max(60.0);
    let max_y = rect.y() + rect.h() - 6.0;
    let mut y = rect.y() + pad;

    let h_style = TextStyle {
        family: font::SANS.into(),
        size: type_size::XS,
        weight: Weight::Semibold,
        color: t.text_secondary(),
    };
    let val_style = TextStyle {
        family: font::MONO.into(),
        size: type_size::XS,
        weight: Weight::Regular,
        color: t.text_primary(),
    };

    let Some(page) = page else { return };
    let first_shape = selected.first().and_then(|&id| page.shape(id));

    let Some(sh) = first_shape else {
        ctx.add(Node::Text {
            rect: Rect::new(x0, y, inner_w, 16.0),
            content: "PAGE PROPERTIES".into(),
            style: h_style.clone(),
        });
        y += 20.0;
        ctx.add(Node::Text {
            rect: Rect::new(x0, y, inner_w, 16.0),
            content: format!("Name: {}", page.name),
            style: val_style.clone(),
        });
        y += 18.0;
        ctx.add(Node::Text {
            rect: Rect::new(x0, y, inner_w, 16.0),
            content: format!("Size: {:.2} x {:.2} in", page.width_in, page.height_in),
            style: val_style.clone(),
        });
        y += 18.0;
        ctx.add(Node::Text {
            rect: Rect::new(x0, y, inner_w, 16.0),
            content: format!(
                "Grid: {:.2} in | Shapes: {}",
                page.grid_spacing_in,
                page.shapes.len()
            ),
            style: val_style,
        });
        y += 24.0;
        let e_jmp = emit.clone();
        Button::secondary(format!(
            "Line Jumps: {}",
            jump_label(Some(page.routing.line_jump_code))
        ))
        .at(x0, y)
        .width(inner_w)
        .on_click(move || e_jmp(InspectorAction::CycleLineJump))
        .render(ctx);
        y += 34.0;

        if y + 50.0 <= max_y {
            ctx.add(Node::Text {
                rect: Rect::new(x0, y, inner_w, 14.0),
                content: format!("PAGE GUIDES ({})", page.guides.len()),
                style: h_style.clone(),
            });
            y += 16.0;
            let bw3 = (inner_w - 8.0) / 3.0;
            let e_hg = emit.clone();
            Button::secondary("+ H Guide")
                .tooltip("Add Horizontal Page Guide")
                .at(x0, y)
                .width(bw3)
                .on_click(move || e_hg(InspectorAction::AddHorizontalGuide))
                .render(ctx);
            let e_vg = emit.clone();
            Button::secondary("+ V Guide")
                .tooltip("Add Vertical Page Guide")
                .at(x0 + bw3 + 4.0, y)
                .width(bw3)
                .on_click(move || e_vg(InspectorAction::AddVerticalGuide))
                .render(ctx);
            let e_cg = emit.clone();
            Button::ghost("Clear")
                .tooltip("Clear Page Guides")
                .at(x0 + (bw3 + 4.0) * 2.0, y)
                .width(bw3)
                .on_click(move || e_cg(InspectorAction::ClearGuides))
                .render(ctx);
            y += 34.0;
        }

        if y + 114.0 <= max_y {
            ctx.add(Node::Text {
                rect: Rect::new(x0, y, inner_w, 14.0),
                content: format!("THEME ({active_theme_name})"),
                style: h_style.clone(),
            });
            y += 18.0;
            let half = (inner_w - 4.0) * 0.5;
            let presets = builtin_themes();
            for (idx, preset) in presets.iter().enumerate() {
                let col = (idx % 2) as f32;
                let e = emit.clone();
                let pid = preset.id;
                let is_active = active_theme_name.eq_ignore_ascii_case(preset.name);
                let short_lbl = match preset.id {
                    "atrium-classic" => "Atrium Classic",
                    "nordic-slate" => "Nordic Slate",
                    "terracotta-warm" => "Terracotta",
                    "blueprint-technical" => "Blueprint",
                    "forest-editorial" => "Forest Edit.",
                    "high-contrast-monochrome" => "High-Contrast",
                    _ => preset.name,
                };
                let btn = if is_active {
                    Button::primary(short_lbl)
                } else {
                    Button::secondary(short_lbl)
                };
                btn.tooltip(preset.name)
                    .at(x0 + col * (half + 4.0), y)
                    .width(half)
                    .on_click(move || e(InspectorAction::ApplyTheme(pid)))
                    .render(ctx);
                if idx % 2 == 1 {
                    y += 30.0;
                }
            }
            if presets.len() % 2 == 1 {
                y += 30.0;
            }
            y += 6.0;
        }

        if y + 148.0 <= max_y {
            ctx.add(Node::Text {
                rect: Rect::new(x0, y, inner_w, 14.0),
                content: "AUTO LAYOUT".into(),
                style: h_style.clone(),
            });
            y += 18.0;
            let half = (inner_w - 4.0) * 0.5;
            let layout_btns: [(&str, LayoutAlgorithm); 6] = [
                ("Top-Down", LayoutAlgorithm::Hierarchical(LayoutDir::TopToBottom)),
                ("Left-Right", LayoutAlgorithm::Hierarchical(LayoutDir::LeftToRight)),
                ("Bottom-Up", LayoutAlgorithm::Hierarchical(LayoutDir::BottomToTop)),
                ("Right-Left", LayoutAlgorithm::Hierarchical(LayoutDir::RightToLeft)),
                ("Org Tree", LayoutAlgorithm::Tree(LayoutDir::TopToBottom)),
                ("Network", LayoutAlgorithm::Network),
            ];
            for (idx, &(lbl, algo)) in layout_btns.iter().enumerate() {
                let col = (idx % 2) as f32;
                let e = emit.clone();
                Button::secondary(lbl)
                    .at(x0 + col * (half + 4.0), y)
                    .width(half)
                    .on_click(move || e(InspectorAction::AutoLayout(algo)))
                    .render(ctx);
                if idx % 2 == 1 {
                    y += 30.0;
                }
            }
            let e_fit = emit.clone();
            Button::secondary("Fit Page to Content")
                .at(x0, y)
                .width(inner_w)
                .on_click(move || e_fit(InspectorAction::FitPageToContent))
                .render(ctx);
            y += 34.0;
        }

        if y + 48.0 <= max_y {
            ctx.add(Node::Text {
                rect: Rect::new(x0, y, inner_w, 14.0),
                content: "SMART BUILDERS".into(),
                style: h_style.clone(),
            });
            y += 18.0;
            let bw3 = (inner_w - 8.0) / 3.0;
            let e_sh = emit.clone();
            Button::secondary("Lane H")
                .tooltip("Insert Horizontal Cross-Functional Swimlane")
                .at(x0, y)
                .width(bw3)
                .on_click(move || {
                    e_sh(InspectorAction::InsertSwimlane(
                        SwimlaneOrientation::Horizontal,
                    ))
                })
                .render(ctx);
            let e_sv = emit.clone();
            Button::secondary("Lane V")
                .tooltip("Insert Vertical Cross-Functional Swimlane")
                .at(x0 + bw3 + 4.0, y)
                .width(bw3)
                .on_click(move || {
                    e_sv(InspectorAction::InsertSwimlane(
                        SwimlaneOrientation::Vertical,
                    ))
                })
                .render(ctx);
            let e_al = emit.clone();
            Button::secondary("+ Lane")
                .tooltip("Append Swimlane to Pool")
                .at(x0 + (bw3 + 4.0) * 2.0, y)
                .width(bw3)
                .on_click(move || e_al(InspectorAction::AddSwimlane))
                .render(ctx);
            y += 30.0;

            if y + 28.0 <= max_y {
                let bw2 = (inner_w - 4.0) * 0.5;
                let e_lg = emit.clone();
                Button::secondary("+ Legend")
                    .tooltip("Auto-generate Legend Card on active page")
                    .at(x0, y)
                    .width(bw2)
                    .on_click(move || e_lg(InspectorAction::InsertLegend))
                    .render(ctx);
                let e_bm = emit.clone();
                Button::secondary("+ BOM")
                    .tooltip("Auto-generate Bill-of-Materials (BOM) Summary Table")
                    .at(x0 + bw2 + 4.0, y)
                    .width(bw2)
                    .on_click(move || e_bm(InspectorAction::InsertBomTable))
                    .render(ctx);
                y += 30.0;
            }

            if y + 28.0 <= max_y {
                let bw2 = (inner_w - 4.0) * 0.5;
                let e_mm = emit.clone();
                Button::secondary("+ MindMap")
                    .tooltip("Insert radial Mind Map with 4 color-coded curved branches")
                    .at(x0, y)
                    .width(bw2)
                    .on_click(move || e_mm(InspectorAction::InsertMindMap))
                    .render(ctx);
                let e_tl = emit.clone();
                Button::secondary("+ Timeln")
                    .tooltip("Insert Project Timeline bar with alternating milestone cards")
                    .at(x0 + bw2 + 4.0, y)
                    .width(bw2)
                    .on_click(move || e_tl(InspectorAction::InsertTimeline))
                    .render(ctx);
                y += 30.0;
            }

            if y + 28.0 <= max_y {
                let e_cm = emit;
                Button::secondary("+ Add Review Comment")
                    .at(x0, y)
                    .width(inner_w)
                    .on_click(move || e_cm(InspectorAction::AddComment))
                    .render(ctx);
            }
        }
        return;
    };

    let sid = sh.id;

    // 1. Style (Fill swatches + None/Gradient/Hatch, Stroke swatches + Width -/+ + Dash + Begin/End Arrows + Opacity -/+).
    ctx.add(Node::Text {
        rect: Rect::new(x0, y, inner_w, 14.0),
        content: if selected.len() > 1 {
            format!("STYLE ({} selected)", selected.len())
        } else {
            format!("STYLE — {}", sh.name)
        },
        style: h_style.clone(),
    });
    y += 16.0;

    // Fill color swatches row.
    let n_fill = FILL_SWATCHES.len() as f32;
    let fsw = ((inner_w - 3.0 * (n_fill - 1.0)) / n_fill).max(32.0);
    for (i, &(lbl, rgb_col)) in FILL_SWATCHES.iter().enumerate() {
        let e = emit.clone();
        Button::secondary(lbl)
            .at(x0 + i as f32 * (fsw + 3.0), y)
            .width(fsw)
            .on_click(move || e(InspectorAction::SetFill(Some(rgb_col))))
            .render(ctx);
    }
    y += 30.0;

    // Fill style cycler + No Fill + Opacity (- / +).
    let fill_lbl = format!("Fill: {}", fill_style_label(sh.style.fill.as_ref()));
    let op_pct = (sh.style.opacity.unwrap_or(1.0) * 100.0).round() as i32;
    let e_fs = emit.clone();
    Button::secondary(fill_lbl)
        .tooltip("Cycle Solid / Linear / Radial / Hatch / None")
        .at(x0, y)
        .width(96.0)
        .on_click(move || e_fs(InspectorAction::CycleFillStyle))
        .render(ctx);
    let e_nf = emit.clone();
    Button::ghost("None")
        .at(x0 + 100.0, y)
        .width(46.0)
        .on_click(move || e_nf(InspectorAction::SetFill(None)))
        .render(ctx);
    let e_opm = emit.clone();
    Button::secondary("-")
        .tooltip("Decrease opacity")
        .at(x0 + inner_w - 102.0, y)
        .width(24.0)
        .on_click(move || e_opm(InspectorAction::AdjustOpacity(-0.10)))
        .render(ctx);
    ctx.add(Node::Text {
        rect: Rect::new(x0 + inner_w - 76.0, y + 6.0, 50.0, 14.0),
        content: format!("{op_pct}%"),
        style: val_style.clone(),
    });
    let e_opp = emit.clone();
    Button::secondary("+")
        .tooltip("Increase opacity")
        .at(x0 + inner_w - 24.0, y)
        .width(24.0)
        .on_click(move || e_opp(InspectorAction::AdjustOpacity(0.10)))
        .render(ctx);
    y += 30.0;

    // Stroke color swatches row.
    let n_str = STROKE_SWATCHES.len() as f32;
    let ssw = ((inner_w - 3.0 * (n_str - 1.0)) / n_str).max(36.0);
    for (i, &(lbl, rgb_col)) in STROKE_SWATCHES.iter().enumerate() {
        let e = emit.clone();
        Button::secondary(lbl)
            .tooltip("Stroke color")
            .at(x0 + i as f32 * (ssw + 3.0), y)
            .width(ssw)
            .on_click(move || e(InspectorAction::SetStrokeColor(rgb_col)))
            .render(ctx);
    }
    y += 30.0;

    // Stroke width (- / +) + Dash cycler.
    let cur_stroke = sh.style.stroke.as_ref();
    let sw_pt = cur_stroke.map_or(0.75, |s| s.width_pt);
    let dash_txt = cur_stroke.map_or("Solid", |s| dash_label(&s.dash));
    let e_swm = emit.clone();
    Button::secondary("-")
        .tooltip("Thinner stroke")
        .at(x0, y)
        .width(26.0)
        .on_click(move || e_swm(InspectorAction::AdjustStrokeWidth(-0.5)))
        .render(ctx);
    ctx.add(Node::Text {
        rect: Rect::new(x0 + 30.0, y + 6.0, 54.0, 14.0),
        content: format!("{sw_pt:.1}pt"),
        style: val_style.clone(),
    });
    let e_swp = emit.clone();
    Button::secondary("+")
        .tooltip("Thicker stroke")
        .at(x0 + 84.0, y)
        .width(26.0)
        .on_click(move || e_swp(InspectorAction::AdjustStrokeWidth(0.5)))
        .render(ctx);
    let e_dash = emit.clone();
    Button::secondary(format!("Dash: {dash_txt}"))
        .at(x0 + 114.0, y)
        .width((inner_w - 114.0).max(60.0))
        .on_click(move || e_dash(InspectorAction::CycleDash))
        .render(ctx);
    y += 30.0;

    // BeginArrow / EndArrow cyclers (Visio 0..45).
    let beg_arr = cur_stroke.map_or(0, |s| s.begin_arrow);
    let end_arr = cur_stroke.map_or(0, |s| s.end_arrow);
    let half = (inner_w - 4.0) * 0.5;
    let e_ba = emit.clone();
    Button::secondary(format!("BegArrow: {beg_arr}"))
        .tooltip("Cycle Visio BeginArrow (0..45)")
        .at(x0, y)
        .width(half)
        .on_click(move || e_ba(InspectorAction::CycleBeginArrow))
        .render(ctx);
    let e_ea = emit.clone();
    Button::secondary(format!("EndArrow: {end_arr}"))
        .tooltip("Cycle Visio EndArrow (0..45)")
        .at(x0 + half + 4.0, y)
        .width(half)
        .on_click(move || e_ea(InspectorAction::CycleEndArrow))
        .render(ctx);
    y += 34.0;

    // 1b. Contextual Rich-Text formatting controls (`B`, `I`, `•`, `A-`, `A+`).
    if y + 48.0 <= max_y {
        let is_bold = shape_is_bold(sh);
        let is_italic = shape_is_italic(sh);
        let has_bullets = shape_has_bullets(sh);
        let cur_sz = sh
            .text
            .char_styles
            .first()
            .map_or(10.0, |c| if c.size_pt.is_finite() { c.size_pt } else { 10.0 });
        ctx.add(Node::Text {
            rect: Rect::new(x0, y, inner_w, 14.0),
            content: format!("TEXT ({:.0}pt)", cur_sz),
            style: h_style.clone(),
        });
        y += 16.0;
        let bw5 = (inner_w - 16.0) / 5.0;
        let e_b = emit.clone();
        (if is_bold { Button::primary("B") } else { Button::secondary("B") })
            .tooltip("Toggle Bold (Ctrl+B)")
            .at(x0, y)
            .width(bw5)
            .on_click(move || e_b(InspectorAction::RichTextToggleBold))
            .render(ctx);
        let e_i = emit.clone();
        (if is_italic { Button::primary("I") } else { Button::secondary("I") })
            .tooltip("Toggle Italic (Ctrl+I)")
            .at(x0 + (bw5 + 4.0), y)
            .width(bw5)
            .on_click(move || e_i(InspectorAction::RichTextToggleItalic))
            .render(ctx);
        let e_bl = emit.clone();
        (if has_bullets {
            Button::primary("•")
        } else {
            Button::secondary("•")
        })
        .tooltip("Toggle Bulleted Paragraphs")
        .at(x0 + (bw5 + 4.0) * 2.0, y)
        .width(bw5)
        .on_click(move || e_bl(InspectorAction::RichTextToggleBullet))
        .render(ctx);
        let e_sm = emit.clone();
        Button::secondary("A-")
            .tooltip("Decrease Font Size (-2pt)")
            .at(x0 + (bw5 + 4.0) * 3.0, y)
            .width(bw5)
            .on_click(move || e_sm(InspectorAction::RichTextFontSizeDelta(-2.0)))
            .render(ctx);
        let e_lg = emit.clone();
        Button::secondary("A+")
            .tooltip("Increase Font Size (+2pt)")
            .at(x0 + (bw5 + 4.0) * 4.0, y)
            .width(bw5)
            .on_click(move || e_lg(InspectorAction::RichTextFontSizeDelta(2.0)))
            .render(ctx);
        y += 32.0;
    }

    // 1c. Contextual Interactive Table editor when a Table group or cell is selected.
    if let Some((table_id, cell_coords)) = find_table_for_shape(page, sh.id) {
        if y + 50.0 <= max_y {
            let dims = read_table_grid(page, table_id).map(|(r, c, _)| (r, c));
            let title = match (dims, cell_coords) {
                (Some((rows, cols)), Some((r, c))) => {
                    format!("TABLE ({rows}x{cols}) R{}C{}", r + 1, c + 1)
                }
                (Some((rows, cols)), None) => format!("TABLE ({rows}x{cols})"),
                _ => "TABLE".to_string(),
            };
            ctx.add(Node::Text {
                rect: Rect::new(x0, y, inner_w, 14.0),
                content: title,
                style: h_style.clone(),
            });
            y += 16.0;
            let bw3 = (inner_w - 8.0) / 3.0;
            let e_row = emit.clone();
            Button::secondary("+ Row")
                .tooltip("Append a new row to this table")
                .at(x0, y)
                .width(bw3)
                .on_click(move || e_row(InspectorAction::AddTableRow))
                .render(ctx);
            let e_col = emit.clone();
            Button::secondary("+ Col")
                .tooltip("Append a new column to this table")
                .at(x0 + bw3 + 4.0, y)
                .width(bw3)
                .on_click(move || e_col(InspectorAction::AddTableCol))
                .render(ctx);
            let (edit_r, edit_c) = cell_coords.unwrap_or((0, 0));
            let e_cell = emit.clone();
            Button::secondary("Edit Cell")
                .tooltip("Edit table cell text (supports **bold**, *italic*, `mono`)")
                .at(x0 + (bw3 + 4.0) * 2.0, y)
                .width(bw3)
                .on_click(move || {
                    e_cell(InspectorAction::BeginEditTableCell {
                        table_id,
                        row: edit_r,
                        col: edit_c,
                    })
                })
                .render(ctx);
            y += 32.0;

            if let Some((etid, er, ec)) = state.editing_table_cell {
                if etid == table_id && y + 32.0 <= max_y {
                    let edit_mut = state.table_cell_edit.clone();
                    let edit_ok = edit_mut.clone();
                    let e_sub = emit.clone();
                    let fw = (inner_w - 58.0).max(72.0);
                    TextField::new(edit_mut)
                        .placeholder("Cell text (**bold**, *italic*, `mono`)...")
                        .autofocus(true)
                        .at(x0, y)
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
                    let e_ok = emit.clone();
                    Button::primary("OK")
                        .at(x0 + fw + 3.0, y)
                        .width(30.0)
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
                    let e_cx = emit.clone();
                    Button::ghost("x")
                        .at(x0 + fw + 36.0, y)
                        .width(22.0)
                        .on_click(move || e_cx(InspectorAction::CancelEditTableCell))
                        .render(ctx);
                    y += 34.0;
                }
            }
        }
    }

    // 2. Geometry / Transform (X, Y, W, H nudges, Angle -15°/+15°, FlipX / FlipY).
    if y + 72.0 <= max_y {
        ctx.add(Node::Text {
            rect: Rect::new(x0, y, inner_w, 14.0),
            content: format!(
                "GEOM  X:{:.2} Y:{:.2} W:{:.2} H:{:.2} ({:.0}°)",
                sh.xform.pin_x,
                sh.xform.pin_y,
                sh.xform.width,
                sh.xform.height,
                sh.xform.angle.to_degrees()
            ),
            style: h_style.clone(),
        });
        y += 16.0;

        // Compact X/Y/W/H nudge controls.
        let qw = (inner_w - 12.0) * 0.25;
        let nudges: [(&str, f64, f64, f64, f64); 4] = [
            ("X+", 0.25, 0.0, 0.0, 0.0),
            ("Y+", 0.0, 0.25, 0.0, 0.0),
            ("W+", 0.0, 0.0, 0.25, 0.0),
            ("H+", 0.0, 0.0, 0.0, 0.25),
        ];
        for (i, &(lbl, dx, dy, dw, dh)) in nudges.iter().enumerate() {
            let e = emit.clone();
            Button::secondary(lbl)
                .at(x0 + i as f32 * (qw + 4.0), y)
                .width(qw)
                .on_click(move || {
                    e(InspectorAction::NudgeGeom {
                        dx,
                        dy,
                        dw,
                        dh,
                        dangle_deg: 0.0,
                    })
                })
                .render(ctx);
        }
        y += 30.0;

        // Angle -15° / +15° / FlipX / FlipY.
        let e_rm = emit.clone();
        Button::secondary("-15°")
            .at(x0, y)
            .width(qw)
            .on_click(move || {
                e_rm(InspectorAction::NudgeGeom {
                    dx: 0.0,
                    dy: 0.0,
                    dw: 0.0,
                    dh: 0.0,
                    dangle_deg: -15.0,
                })
            })
            .render(ctx);
        let e_rp = emit.clone();
        Button::secondary("+15°")
            .at(x0 + qw + 4.0, y)
            .width(qw)
            .on_click(move || {
                e_rp(InspectorAction::NudgeGeom {
                    dx: 0.0,
                    dy: 0.0,
                    dw: 0.0,
                    dh: 0.0,
                    dangle_deg: 15.0,
                })
            })
            .render(ctx);
        let e_fx = emit.clone();
        (if sh.xform.flip_x {
            Button::primary("FlipX")
        } else {
            Button::secondary("FlipX")
        })
        .at(x0 + (qw + 4.0) * 2.0, y)
        .width(qw)
        .on_click(move || e_fx(InspectorAction::FlipX))
        .render(ctx);
        let e_fy = emit.clone();
        (if sh.xform.flip_y {
            Button::primary("FlipY")
        } else {
            Button::secondary("FlipY")
        })
        .at(x0 + (qw + 4.0) * 3.0, y)
        .width(qw)
        .on_click(move || e_fy(InspectorAction::FlipY))
        .render(ctx);
        y += 34.0;
    }

    // 2b. Arrange section (Align / Distribute / Match Size) when 2+ shapes are selected.
    if selected.len() >= 2 && y + 106.0 <= max_y {
        ctx.add(Node::Text {
            rect: Rect::new(x0, y, inner_w, 14.0),
            content: "ARRANGE".into(),
            style: h_style.clone(),
        });
        y += 16.0;

        let aw = (inner_w - 15.0) / 6.0;
        let align_btns: [(&str, AlignMode); 6] = [
            ("L", AlignMode::Left),
            ("C", AlignMode::CenterX),
            ("R", AlignMode::Right),
            ("T", AlignMode::Top),
            ("M", AlignMode::MiddleY),
            ("B", AlignMode::Bottom),
        ];
        for (i, &(lbl, mode)) in align_btns.iter().enumerate() {
            let e = emit.clone();
            Button::secondary(lbl)
                .at(x0 + i as f32 * (aw + 3.0), y)
                .width(aw)
                .on_click(move || e(InspectorAction::Align(mode)))
                .render(ctx);
        }
        y += 30.0;

        let e_dh = emit.clone();
        Button::secondary("Dist H")
            .tooltip("Distribute Horizontally")
            .at(x0, y)
            .width(half)
            .on_click(move || e_dh(InspectorAction::Distribute(DistributeAxis::Horizontal)))
            .render(ctx);
        let e_dv = emit.clone();
        Button::secondary("Dist V")
            .tooltip("Distribute Vertically")
            .at(x0 + half + 4.0, y)
            .width(half)
            .on_click(move || e_dv(InspectorAction::Distribute(DistributeAxis::Vertical)))
            .render(ctx);
        y += 30.0;

        let mw = (inner_w - 8.0) / 3.0;
        let match_btns: [(&str, MatchSizeMode); 3] = [
            ("Match W", MatchSizeMode::Width),
            ("Match H", MatchSizeMode::Height),
            ("Match Sz", MatchSizeMode::Both),
        ];
        for (i, &(lbl, mode)) in match_btns.iter().enumerate() {
            let e = emit.clone();
            Button::secondary(lbl)
                .at(x0 + i as f32 * (mw + 4.0), y)
                .width(mw)
                .on_click(move || e(InspectorAction::MatchSize(mode)))
                .render(ctx);
        }
        y += 34.0;
    }

    // 2c. 2D Boolean Operations section when 2+ shapes are selected.
    if selected.len() >= 2 && y + 76.0 <= max_y {
        ctx.add(Node::Text {
            rect: Rect::new(x0, y, inner_w, 14.0),
            content: "BOOLEAN OPS".into(),
            style: h_style.clone(),
        });
        y += 16.0;

        let bw3 = (inner_w - 8.0) / 3.0;
        let row1: [(&str, BoolOp); 3] = [
            ("Union", BoolOp::Union),
            ("Subtract", BoolOp::Subtract),
            ("Intersect", BoolOp::Intersect),
        ];
        for (i, &(lbl, op)) in row1.iter().enumerate() {
            let e = emit.clone();
            Button::secondary(lbl)
                .at(x0 + i as f32 * (bw3 + 4.0), y)
                .width(bw3)
                .on_click(move || e(InspectorAction::Boolean(op)))
                .render(ctx);
        }
        y += 30.0;

        let e_ex = emit.clone();
        Button::secondary("Exclude")
            .at(x0, y)
            .width(half)
            .on_click(move || e_ex(InspectorAction::Boolean(BoolOp::Exclude)))
            .render(ctx);
        let e_fr = emit.clone();
        Button::secondary("Fragment")
            .at(x0 + half + 4.0, y)
            .width(half)
            .on_click(move || e_fr(InspectorAction::Boolean(BoolOp::Fragment)))
            .render(ctx);
        y += 34.0;
    }

    // 3. Connector / Routing section when 1D connector is selected.
    if sh.is_1d && y + 76.0 <= max_y {
        ctx.add(Node::Text {
            rect: Rect::new(x0, y, inner_w, 14.0),
            content: "CONNECTOR ROUTING".into(),
            style: h_style.clone(),
        });
        y += 16.0;
        let cur_line = sh.line_1d.unwrap_or_default();
        let is_curved = cur_line.route_ext == LineRouteExt::Curved as u8;
        let is_straight = !is_curved
            && matches!(
                RouteStyle::from_u8(cur_line.route_style),
                RouteStyle::Straight | RouteStyle::CenterToCenter
            );
        let is_ortho = !is_curved && !is_straight;

        let bw3 = (inner_w - 8.0) / 3.0;
        let e1 = emit.clone();
        (if is_ortho {
            Button::primary("Ortho")
        } else {
            Button::secondary("Ortho")
        })
        .at(x0, y)
        .width(bw3)
        .on_click(move || {
            e1(InspectorAction::SetRouteStyle(
                RouteStyle::RightAngle,
                LineRouteExt::Straight,
            ))
        })
        .render(ctx);
        let e2 = emit.clone();
        (if is_straight {
            Button::primary("Straight")
        } else {
            Button::secondary("Straight")
        })
        .at(x0 + bw3 + 4.0, y)
        .width(bw3)
        .on_click(move || {
            e2(InspectorAction::SetRouteStyle(
                RouteStyle::Straight,
                LineRouteExt::Straight,
            ))
        })
        .render(ctx);
        let e3 = emit.clone();
        (if is_curved {
            Button::primary("Curved")
        } else {
            Button::secondary("Curved")
        })
        .at(x0 + (bw3 + 4.0) * 2.0, y)
        .width(bw3)
        .on_click(move || {
            e3(InspectorAction::SetRouteStyle(
                RouteStyle::RightAngle,
                LineRouteExt::Curved,
            ))
        })
        .render(ctx);
        y += 30.0;

        let e_jmp = emit.clone();
        Button::secondary(format!("Jump: {}", jump_label(cur_line.line_jump_code)))
            .at(x0, y)
            .width(half)
            .on_click(move || e_jmp(InspectorAction::CycleLineJump))
            .render(ctx);
        let wp_count = routing::manual_waypoints(sh).len();
        let e_clr = emit.clone();
        Button::secondary(format!("Clear WPs ({wp_count})"))
            .tooltip("Clear manual connector waypoints")
            .at(x0 + half + 4.0, y)
            .width(half)
            .on_click(move || e_clr(InspectorAction::ClearManualWaypoints))
            .render(ctx);
        y += 34.0;
    }

    // 4. Layers assignment.
    // 4a. Custom Master authoring & style propagation.
    if y + 48.0 <= max_y {
        ctx.add(Node::Text {
            rect: Rect::new(x0, y, inner_w, 14.0),
            content: "MASTER".into(),
            style: h_style.clone(),
        });
        y += 16.0;
        if sh.master_id.is_some() {
            let e_sv = emit.clone();
            Button::secondary("Save Master")
                .tooltip("Save current selection as a custom Master")
                .at(x0, y)
                .width(half)
                .on_click(move || e_sv(InspectorAction::SaveSelectionAsMaster))
                .render(ctx);
            let e_pr = emit.clone();
            Button::primary("Sync Master")
                .tooltip("Propagate shape style to Master and non-overridden instances")
                .at(x0 + half + 4.0, y)
                .width(half)
                .on_click(move || e_pr(InspectorAction::PropagateMasterStyle))
                .render(ctx);
        } else {
            let e_sv = emit.clone();
            Button::secondary("Save Selection as Master")
                .tooltip("Save current selection as a custom Master")
                .at(x0, y)
                .width(inner_w)
                .on_click(move || e_sv(InspectorAction::SaveSelectionAsMaster))
                .render(ctx);
        }
        y += 32.0;
    }

    if !page.layers.is_empty() && y + 46.0 <= max_y {
        ctx.add(Node::Text {
            rect: Rect::new(x0, y, inner_w, 14.0),
            content: "LAYERS".into(),
            style: h_style.clone(),
        });
        y += 16.0;
        let lw = (inner_w - 4.0) * 0.5;
        let mut col_idx = 0usize;
        for layer in page.layers.iter().take(4) {
            if y + 28.0 > max_y {
                break;
            }
            let assigned = sh.layer_members.contains(&layer.id);
            let lid = layer.id;
            let e = emit.clone();
            let btn = if assigned {
                Button::primary(&layer.name)
            } else {
                Button::secondary(&layer.name)
            };
            btn.at(x0 + (col_idx as f32) * (lw + 4.0), y)
                .width(lw)
                .on_click(move || e(InspectorAction::ToggleShapeLayer(lid)))
                .render(ctx);
            col_idx += 1;
            if col_idx == 2 {
                col_idx = 0;
                y += 30.0;
            }
        }
        if col_idx != 0 {
            y += 30.0;
        }
        y += 4.0;
    }

    // 4b. Live Data Graphics one-click attach/toggle + clear.
    if y + 76.0 <= max_y {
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

        ctx.add(Node::Text {
            rect: Rect::new(x0, y, inner_w, 14.0),
            content: "DATA GRAPHICS".into(),
            style: h_style.clone(),
        });
        y += 16.0;

        let e_bar = emit.clone();
        (if has_bar {
            Button::primary("Data Bar")
        } else {
            Button::secondary("Data Bar")
        })
        .at(x0, y)
        .width(half)
        .on_click(move || e_bar(InspectorAction::ToggleDataGraphic(DataGraphicKind::DataBar)))
        .render(ctx);

        let e_ico = emit.clone();
        (if has_icon {
            Button::primary("Icon Set")
        } else {
            Button::secondary("Icon Set")
        })
        .at(x0 + half + 4.0, y)
        .width(half)
        .on_click(move || e_ico(InspectorAction::ToggleDataGraphic(DataGraphicKind::IconSet)))
        .render(ctx);
        y += 30.0;

        let bw3 = (inner_w - 8.0) / 3.0;
        let e_tc = emit.clone();
        (if has_callout {
            Button::primary("Callout")
        } else {
            Button::secondary("Callout")
        })
        .tooltip("Toggle Text Callout pill badge")
        .at(x0, y)
        .width(bw3)
        .on_click(move || {
            e_tc(InspectorAction::ToggleDataGraphic(
                DataGraphicKind::TextCallout,
            ))
        })
        .render(ctx);

        let e_cbv = emit.clone();
        (if has_cbv {
            Button::primary("ColorVal")
        } else {
            Button::secondary("ColorVal")
        })
        .tooltip("Toggle Color by Value fill rule")
        .at(x0 + bw3 + 4.0, y)
        .width(bw3)
        .on_click(move || {
            e_cbv(InspectorAction::ToggleDataGraphic(
                DataGraphicKind::ColorByValue,
            ))
        })
        .render(ctx);

        let e_clr = emit.clone();
        Button::ghost("Clear")
            .tooltip("Clear all Data Graphics on shape")
            .at(x0 + (bw3 + 4.0) * 2.0, y)
            .width(bw3)
            .on_click(move || e_clr(InspectorAction::ClearDataGraphics))
            .render(ctx);
        y += 34.0;
    }

    // 4c. Contextual Smart Builder / Review quick actions for the selected shape.
    if is_mind_map_shape(sh) && y + 32.0 <= max_y {
        let bw3 = (inner_w - 8.0) / 3.0;
        let e_ch = emit.clone();
        Button::secondary("+ Child")
            .tooltip("Add Mind Map child topic under selected node")
            .at(x0, y)
            .width(bw3)
            .on_click(move || e_ch(InspectorAction::AddMindMapChild))
            .render(ctx);
        let e_sb = emit.clone();
        Button::secondary("+ Sibling")
            .tooltip("Add Mind Map sibling topic and rebalance")
            .at(x0 + bw3 + 4.0, y)
            .width(bw3)
            .on_click(move || e_sb(InspectorAction::AddMindMapSibling))
            .render(ctx);
        let e_cm = emit.clone();
        Button::secondary("+ Comment")
            .tooltip("Attach Review Comment to selected shape")
            .at(x0 + (bw3 + 4.0) * 2.0, y)
            .width(bw3)
            .on_click(move || e_cm(InspectorAction::AddComment))
            .render(ctx);
        y += 34.0;
    } else if find_timeline_bar_for_shape(page, sh.id).is_some() && y + 32.0 <= max_y {
        let bw3 = (inner_w - 8.0) / 3.0;
        let e_ms = emit.clone();
        Button::secondary("+ Milestone")
            .tooltip("Append Milestone to Timeline and evenly redistribute")
            .at(x0, y)
            .width(bw3 * 2.0 + 4.0)
            .on_click(move || e_ms(InspectorAction::AddTimelineMilestone))
            .render(ctx);
        let e_cm = emit.clone();
        Button::secondary("+ Comment")
            .tooltip("Attach Review Comment to selected shape")
            .at(x0 + (bw3 + 4.0) * 2.0, y)
            .width(bw3)
            .on_click(move || e_cm(InspectorAction::AddComment))
            .render(ctx);
        y += 34.0;
    } else if !sh.is_1d && y + 32.0 <= max_y {
        let bw3 = (inner_w - 8.0) / 3.0;
        let e_sub = emit.clone();
        Button::secondary("+ Subord.")
            .tooltip("Add Org Chart Subordinate below selected shape")
            .at(x0, y)
            .width(bw3)
            .on_click(move || e_sub(InspectorAction::AddOrgSubordinate))
            .render(ctx);
        let e_ln = emit.clone();
        Button::secondary("+ Lane")
            .tooltip("Add Swimlane band to pool")
            .at(x0 + bw3 + 4.0, y)
            .width(bw3)
            .on_click(move || e_ln(InspectorAction::AddSwimlane))
            .render(ctx);
        let e_cm = emit.clone();
        Button::secondary("+ Comment")
            .tooltip("Attach Review Comment to selected shape")
            .at(x0 + (bw3 + 4.0) * 2.0, y)
            .width(bw3)
            .on_click(move || e_cm(InspectorAction::AddComment))
            .render(ctx);
        y += 34.0;
    }

    // 5. Shape Data (`Property`) CRUD with interactive Edit Value.
    if y + 46.0 <= max_y {
        ctx.add(Node::Text {
            rect: Rect::new(x0, y, inner_w, 14.0),
            content: format!("SHAPE DATA ({})", sh.properties.len()),
            style: h_style.clone(),
        });
        y += 16.0;
        for (pi, prop) in sh.properties.iter().take(4).enumerate() {
            if y + 28.0 > max_y - 34.0 {
                break;
            }
            if state.editing_prop == Some((sid, pi)) {
                let edit_mut = state.prop_value_edit.clone();
                let edit_ok = edit_mut.clone();
                let e_sub = emit.clone();
                let fw = (inner_w - 58.0).max(72.0);
                TextField::new(edit_mut)
                    .placeholder("Value...")
                    .autofocus(true)
                    .at(x0, y)
                    .width(fw)
                    .on_submit(move |txt| {
                        e_sub(InspectorAction::CommitShapeProperty {
                            index: pi,
                            value: txt.to_string(),
                        })
                    })
                    .render(ctx);
                let e_ok = emit.clone();
                Button::primary("OK")
                    .at(x0 + fw + 3.0, y)
                    .width(30.0)
                    .on_click(move || {
                        let txt = edit_ok.get_cloned().text().to_string();
                        e_ok(InspectorAction::CommitShapeProperty {
                            index: pi,
                            value: txt,
                        });
                    })
                    .render(ctx);
                let e_cx = emit.clone();
                Button::ghost("x")
                    .at(x0 + fw + 36.0, y)
                    .width(22.0)
                    .on_click(move || e_cx(InspectorAction::CancelEditShapeProperty))
                    .render(ctx);
                y += 32.0;
            } else {
                ctx.add(Node::Text {
                    rect: Rect::new(x0, y + 6.0, (inner_w - 70.0).max(40.0), 16.0),
                    content: format!("{}: {}", prop.label, prop.value),
                    style: val_style.clone(),
                });
                let e_ed = emit.clone();
                Button::ghost("Edit")
                    .at(x0 + inner_w - 66.0, y)
                    .width(38.0)
                    .on_click(move || e_ed(InspectorAction::BeginEditShapeProperty(pi)))
                    .render(ctx);
                let e_del = emit.clone();
                Button::ghost("x")
                    .at(x0 + inner_w - 24.0, y)
                    .width(24.0)
                    .on_click(move || e_del(InspectorAction::DeleteShapeProperty(pi)))
                    .render(ctx);
                y += 28.0;
            }
        }
        let e_add = emit.clone();
        Button::secondary("+ Add Property")
            .at(x0, y)
            .width(inner_w)
            .on_click(move || e_add(InspectorAction::AddShapeProperty))
            .render(ctx);
        y += 32.0;
    }

    // 5b. Interactive Hyperlink controls (Internal Page or safe https/http/mailto URL).
    if y + 52.0 <= max_y {
        ctx.add(Node::Text {
            rect: Rect::new(x0, y, inner_w, 14.0),
            content: "HYPERLINK".into(),
            style: h_style.clone(),
        });
        y += 16.0;
        if state.editing_hyperlink == Some(sid) {
            let edit_mut = state.hyperlink_edit.clone();
            let edit_ok = edit_mut.clone();
            let e_sub = emit.clone();
            let fw = (inner_w - 58.0).max(72.0);
            TextField::new(edit_mut)
                .placeholder("Page name or https://...")
                .autofocus(true)
                .at(x0, y)
                .width(fw)
                .on_submit(move |txt| {
                    e_sub(InspectorAction::CommitHyperlink {
                        target: txt.to_string(),
                    })
                })
                .render(ctx);
            let e_ok = emit.clone();
            Button::primary("OK")
                .at(x0 + fw + 3.0, y)
                .width(30.0)
                .on_click(move || {
                    let txt = edit_ok.get_cloned().text().to_string();
                    e_ok(InspectorAction::CommitHyperlink { target: txt });
                })
                .render(ctx);
            let e_cx = emit.clone();
            Button::ghost("x")
                .at(x0 + fw + 36.0, y)
                .width(22.0)
                .on_click(move || e_cx(InspectorAction::CancelEditHyperlink))
                .render(ctx);
            y += 34.0;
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
            ctx.add(Node::Text {
                rect: Rect::new(x0, y, inner_w, 16.0),
                content: current_link,
                style: val_style.clone(),
            });
            y += 18.0;
            let bw3 = (inner_w - 8.0) / 3.0;
            let e_ed = emit.clone();
            Button::secondary("Set")
                .tooltip("Set internal page or external URL hyperlink")
                .at(x0, y)
                .width(bw3)
                .on_click(move || e_ed(InspectorAction::BeginEditHyperlink))
                .render(ctx);
            let e_jmp = emit.clone();
            Button::secondary("Jump")
                .tooltip("Follow hyperlink (or Ctrl/Cmd+Click shape)")
                .at(x0 + bw3 + 4.0, y)
                .width(bw3)
                .on_click(move || e_jmp(InspectorAction::JumpHyperlink))
                .render(ctx);
            let e_clr = emit.clone();
            Button::ghost("Clear")
                .at(x0 + (bw3 + 4.0) * 2.0, y)
                .width(bw3)
                .on_click(move || e_clr(InspectorAction::ClearHyperlink))
                .render(ctx);
            y += 30.0;
        }
    }

    // 6. Collapsible ShapeSheet Inspector Drawer (formula F + evaluated value V + interactive formula edit).
    if y + 30.0 <= max_y {
        let e_ss = emit.clone();
        Button::ghost(if shapesheet_open {
            "▾ ShapeSheet Cells"
        } else {
            "▸ ShapeSheet Cells"
        })
        .at(x0, y)
        .width(inner_w - 66.0)
        .on_click(move || e_ss(InspectorAction::ToggleShapeSheet))
        .render(ctx);
        let e_uc = emit.clone();
        Button::ghost("+ User")
            .tooltip("Add custom User.* formula cell")
            .at(x0 + inner_w - 62.0, y)
            .width(62.0)
            .on_click(move || e_uc(InspectorAction::AddUserCell))
            .render(ctx);
        y += 30.0;

        if shapesheet_open {
            // Inline formula editor bar when a cell is selected for editing.
            if let Some((esid, ref cname)) = state.editing_cell {
                if esid == sid && y + 32.0 <= max_y {
                    let cn_sub = cname.clone();
                    let cn_ok = cname.clone();
                    let edit_mut = state.cell_formula_edit.clone();
                    let edit_ok = edit_mut.clone();
                    let fw = (inner_w - 62.0).max(70.0);
                    let e_sub = emit.clone();
                    TextField::new(edit_mut)
                        .placeholder(format!("Formula for {cname}..."))
                        .autofocus(true)
                        .at(x0, y)
                        .width(fw)
                        .on_submit(move |txt| {
                            e_sub(InspectorAction::CommitShapeSheetFormula {
                                cell_name: cn_sub.clone(),
                                formula: txt.to_string(),
                            })
                        })
                        .render(ctx);
                    let e_ok = emit.clone();
                    Button::primary("Set")
                        .at(x0 + fw + 3.0, y)
                        .width(34.0)
                        .on_click(move || {
                            let txt = edit_ok.get_cloned().text().to_string();
                            e_ok(InspectorAction::CommitShapeSheetFormula {
                                cell_name: cn_ok.clone(),
                                formula: txt,
                            });
                        })
                        .render(ctx);
                    let e_cx = emit.clone();
                    Button::ghost("x")
                        .at(x0 + fw + 40.0, y)
                        .width(22.0)
                        .on_click(move || e_cx(InspectorAction::CancelEditShapeSheetCell))
                        .render(ctx);
                    y += 32.0;
                }
            }

            for row in shapesheet_rows(sh) {
                if y + 24.0 > max_y {
                    break;
                }
                let display = if row.formula.is_empty() {
                    format!("{} = {}", row.name, row.value_text)
                } else {
                    format!("{} = {}  [{}]", row.name, row.value_text, row.formula)
                };
                let cname = row.name.clone();
                let e_edit = emit.clone();
                Button::ghost(display)
                    .tooltip("Click to edit ShapeSheet formula")
                    .at(x0, y)
                    .width(inner_w)
                    .on_click(move || e_edit(InspectorAction::BeginEditShapeSheetCell(cname.clone())))
                    .render(ctx);
                y += 24.0;
            }
        }
    }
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
