//! Live architectural & engineering dimension lines
//! (`DimensionKind::{Horizontal, Vertical, Aligned}` and
//! `DimensionUnit::{AutoPageScale, Inches, FeetInches, Millimeters, Centimeters, Meters}`).
//!
//! Creates genuine 1D Visio-compatible dimension shapes with extension tick
//! lines, double-ended architectural arrows (`BeginArrow=4`, `EndArrow=4`),
//! a white text halo (`TextBkgnd`), and a live ShapeSheet `<fld>` formula
//! (`DIMFORMAT(...)`) bound to `BeginX`/`BeginY`/`EndX`/`EndY`,
//! `ThePage!DrawingScale`/`ThePage!PageScale`, and `User.DimUnit`.

use std::f64::consts::{FRAC_PI_2, PI};

use crate::geom::{apply, invert, shape_to_parent};
use crate::model::{
    Cell, CharStyle, Color, Diagram, Fill, GeomRow, GeomSection, HAlign, Line1D, Page, ParaStyle,
    Shape, ShapeId, ShapeStyle, ShapeText, Stroke, TextField, TextRun, TextTransform, VAlign,
    Xform2D,
};
use crate::ops::DiagramOp;
use crate::units::{Unit, MM_PER_IN};

/// ShapeSheet `User.*` cell holding the dimension orientation (`Horizontal`, `Vertical`, `Aligned`).
pub const CELL_DIM_KIND: &str = "User.DimKind";
/// ShapeSheet `User.*` cell holding the dimension display unit.
pub const CELL_DIM_UNIT: &str = "User.DimUnit";
/// ShapeSheet `User.*` cell holding the extension offset in inches.
pub const CELL_DIM_OFFSET: &str = "User.DimOffset";

/// Extension line overshoot past the dimension bar in inches.
const EXT_OVERSHOOT_IN: f64 = 0.08;
/// Small stand-off gap from the measured object to the start of the extension line (inches).
const EXT_GAP_IN: f64 = 0.03;
/// Coordinate magnitude bound preventing intermediate square overflows.
const MAX_DIM_COORD: f64 = 1e9;

/// Measurement axis of a dimension line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DimensionKind {
    #[default]
    Horizontal,
    Vertical,
    Aligned,
}

impl DimensionKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            DimensionKind::Horizontal => "Horizontal",
            DimensionKind::Vertical => "Vertical",
            DimensionKind::Aligned => "Aligned",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "horizontal" | "horiz" | "h" => Some(DimensionKind::Horizontal),
            "vertical" | "vert" | "v" => Some(DimensionKind::Vertical),
            "aligned" | "align" | "a" => Some(DimensionKind::Aligned),
            _ => None,
        }
    }
}

/// Display unit formatting for architectural / engineering dimension labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DimensionUnit {
    /// Follows `Page::unit` (`Ft` -> `FeetInches`, `Mm` -> `Millimeters`,
    /// `Cm` -> `Centimeters`, `M`/`Km` -> `Meters`, otherwise `Inches`).
    #[default]
    AutoPageScale,
    Inches,
    FeetInches,
    Millimeters,
    Centimeters,
    Meters,
}

impl DimensionUnit {
    pub const fn as_str(self) -> &'static str {
        match self {
            DimensionUnit::AutoPageScale => "AutoPageScale",
            DimensionUnit::Inches => "Inches",
            DimensionUnit::FeetInches => "FeetInches",
            DimensionUnit::Millimeters => "Millimeters",
            DimensionUnit::Centimeters => "Centimeters",
            DimensionUnit::Meters => "Meters",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "autopagescale" | "auto" | "" => Some(DimensionUnit::AutoPageScale),
            "inches" | "inch" | "in" => Some(DimensionUnit::Inches),
            "feetinches" | "feet-inches" | "ft-in" | "ftin" | "ft" | "feet" => {
                Some(DimensionUnit::FeetInches)
            }
            "millimeters" | "millimetres" | "mm" => Some(DimensionUnit::Millimeters),
            "centimeters" | "centimetres" | "cm" => Some(DimensionUnit::Centimeters),
            "meters" | "metres" | "m" => Some(DimensionUnit::Meters),
            _ => None,
        }
    }

    /// Resolves `AutoPageScale` using `page.unit`.
    pub fn resolve_for_unit(self, page_unit: Unit) -> DimensionUnit {
        match self {
            DimensionUnit::AutoPageScale => match page_unit {
                Unit::Ft => DimensionUnit::FeetInches,
                Unit::Mm => DimensionUnit::Millimeters,
                Unit::Cm => DimensionUnit::Centimeters,
                Unit::M | Unit::Km => DimensionUnit::Meters,
                _ => DimensionUnit::Inches,
            },
            concrete => concrete,
        }
    }
}

/// Effective real-world scale multiplier `DrawingScale / PageScale` for `page`.
/// Defaults safely to `1.0` if either scale cell is non-finite or non-positive.
pub fn page_scale_ratio(page: &Page) -> f64 {
    if page.drawing_scale.is_finite()
        && page.drawing_scale > 0.0
        && page.page_scale.is_finite()
        && page.page_scale > 0.0
    {
        let ratio = page.drawing_scale / page.page_scale;
        if ratio.is_finite() && ratio > 0.0 {
            return ratio;
        }
    }
    1.0
}

/// Canonical ShapeSheet `<fld>` formula for live architectural measurements.
pub const fn dimension_field_formula(kind: DimensionKind) -> &'static str {
    match kind {
        DimensionKind::Horizontal => {
            "DIMFORMAT(ABS(EndX-BeginX)*(IF(ThePage!DrawingScale>0,ThePage!DrawingScale,1)/IF(ThePage!PageScale>0,ThePage!PageScale,1)),User.DimUnit)"
        }
        DimensionKind::Vertical => {
            "DIMFORMAT(ABS(EndY-BeginY)*(IF(ThePage!DrawingScale>0,ThePage!DrawingScale,1)/IF(ThePage!PageScale>0,ThePage!PageScale,1)),User.DimUnit)"
        }
        DimensionKind::Aligned => {
            "DIMFORMAT(SQRT((EndX-BeginX)^2+(EndY-BeginY)^2)*(IF(ThePage!DrawingScale>0,ThePage!DrawingScale,1)/IF(ThePage!PageScale>0,ThePage!PageScale,1)),User.DimUnit)"
        }
    }
}

/// Formats a real-world length (given in internal inches) into an architectural /
/// engineering dimension string (e.g. `"4.50 m"`, `"12' 6\""`, `"120.0 mm"`, `"3.25 in"`).
pub fn format_dimension_length(length_in: f64, unit: DimensionUnit) -> String {
    if !length_in.is_finite() {
        return String::new();
    }
    let clean = length_in.abs();
    // Reject astronomical values whose scaled metric/imperial representation would overflow or bloat strings.
    if clean >= 1e15 {
        return String::new();
    }
    let clean = if clean < 1e-9 { 0.0 } else { clean };
    match unit {
        DimensionUnit::AutoPageScale | DimensionUnit::Inches => format!("{clean:.2} in"),
        DimensionUnit::FeetInches => format_feet_inches(clean),
        DimensionUnit::Millimeters => {
            let mm = clean * MM_PER_IN;
            if !mm.is_finite() {
                return String::new();
            }
            format!("{mm:.1} mm")
        }
        DimensionUnit::Centimeters => {
            let cm = clean * (MM_PER_IN / 10.0);
            if !cm.is_finite() {
                return String::new();
            }
            format!("{cm:.2} cm")
        }
        DimensionUnit::Meters => {
            let m = clean * (MM_PER_IN / 1000.0);
            if !m.is_finite() {
                return String::new();
            }
            format!("{m:.2} m")
        }
    }
}

/// Like [`format_dimension_length`], resolving [`DimensionUnit::AutoPageScale`]
/// against `page.unit`.
pub fn format_dimension_length_for_page(length_in: f64, unit: DimensionUnit, page: &Page) -> String {
    format_dimension_length(length_in, unit.resolve_for_unit(page.unit))
}

fn format_feet_inches(total_in: f64) -> String {
    if !total_in.is_finite() {
        return String::new();
    }
    if total_in >= 1e12 {
        return format!("{:.2} ft", total_in / 12.0);
    }
    // Round to hundredths of an inch first so carry (e.g. 11.9999 in -> 1' 0") is exact.
    let rounded_hundredths = (total_in * 100.0).round() as u64;
    let feet = rounded_hundredths / 1200;
    let rem_hundredths = rounded_hundredths % 1200;
    if rem_hundredths % 100 == 0 {
        let whole_in = rem_hundredths / 100;
        format!("{feet}' {whole_in}\"")
    } else {
        let rem_in = rem_hundredths as f64 / 100.0;
        let raw = format!("{rem_in:.2}");
        let trimmed = raw.trim_end_matches('0').trim_end_matches('.');
        format!("{feet}' {trimmed}\"")
    }
}

/// Computes the physical measured distance (in page inches) between `p0` and `p1`
/// for `kind`.
pub fn measured_page_distance(p0: (f64, f64), p1: (f64, f64), kind: DimensionKind) -> f64 {
    match kind {
        DimensionKind::Horizontal => (p1.0 - p0.0).abs(),
        DimensionKind::Vertical => (p1.1 - p0.1).abs(),
        DimensionKind::Aligned => (p1.0 - p0.0).hypot(p1.1 - p0.1),
    }
}

/// Creates a genuine 1D Visio-compatible architectural dimension shape on
/// `doc.pages[page_idx]` measuring `p0_in` to `p1_in` offset by `offset_in`,
/// returning `(new_shape_id, atomic_undoable_ops)`.
pub fn create_dimension_line_ops(
    doc: &Diagram,
    page_idx: usize,
    p0_in: (f64, f64),
    p1_in: (f64, f64),
    offset_in: f64,
    kind: DimensionKind,
    unit: DimensionUnit,
) -> Result<(ShapeId, Vec<DiagramOp>), String> {
    let page = doc
        .pages
        .get(page_idx)
        .ok_or_else(|| format!("page index {page_idx} out of range"))?;
    if !p0_in.0.is_finite()
        || !p0_in.1.is_finite()
        || !p1_in.0.is_finite()
        || !p1_in.1.is_finite()
        || !offset_in.is_finite()
        || p0_in.0.abs() > MAX_DIM_COORD
        || p0_in.1.abs() > MAX_DIM_COORD
        || p1_in.0.abs() > MAX_DIM_COORD
        || p1_in.1.abs() > MAX_DIM_COORD
        || offset_in.abs() > MAX_DIM_COORD
    {
        return Err("dimension coordinates and offset must be finite and within bounds".into());
    }

    let sid = doc.next_id.max(1);
    let next_id = sid.saturating_add(1);
    let phys_len = measured_page_distance(p0_in, p1_in, kind);
    let real_len = phys_len * page_scale_ratio(page);
    let initial_label = format_dimension_length_for_page(real_len, unit, page);

    let shape = build_dimension_shape(sid, p0_in, p1_in, offset_in, kind, unit, initial_label);
    let ops = vec![
        DiagramOp::SetNextId { next_id },
        DiagramOp::InsertShape {
            page_id: page.id,
            shape: Box::new(shape),
            parent: None,
            z_index: page.top_level.len(),
        },
    ];
    Ok((sid, ops))
}

/// Builds a standalone dimension master shape (used by the built-in Floor Plan
/// & Architecture stencil pack).
pub(crate) fn build_dimension_master_shape(id: ShapeId, width_in: f64, offset_in: f64) -> Shape {
    let w = width_in.max(0.25);
    let label = format_dimension_length(w, DimensionUnit::AutoPageScale);
    let mut s = build_dimension_shape(
        id,
        (0.0, 0.0),
        (w, 0.0),
        offset_in,
        DimensionKind::Horizontal,
        DimensionUnit::AutoPageScale,
        label,
    );
    s.name = "Dimension Line".into();
    s
}

/// Refreshes a dimension shape's visual bar transform and extension tick lines
/// from its current `line_1d` endpoints and `User.DimKind`/`User.DimOffset` cells.
pub fn sync_dimension_geometry(shape: &mut Shape) {
    let Some(l) = shape.line_1d else {
        return;
    };
    if !l.is_finite()
        || l.begin_x.abs() > MAX_DIM_COORD
        || l.begin_y.abs() > MAX_DIM_COORD
        || l.end_x.abs() > MAX_DIM_COORD
        || l.end_y.abs() > MAX_DIM_COORD
    {
        return;
    }
    let kind = shape
        .cells
        .get(CELL_DIM_KIND)
        .and_then(|c| c.val.as_str())
        .and_then(DimensionKind::parse)
        .unwrap_or(DimensionKind::Aligned);
    let offset_in = shape
        .cells
        .get(CELL_DIM_OFFSET)
        .and_then(|c| c.val.as_f64())
        .filter(|v| v.is_finite() && v.abs() <= MAX_DIM_COORD)
        .unwrap_or(0.35);
    let p0 = (l.begin_x, l.begin_y);
    let p1 = (l.end_x, l.end_y);
    let (xform, geoms, txt_xform) = compute_dimension_layout(p0, p1, offset_in, kind);
    shape.xform = xform;
    shape.geoms = geoms;
    shape.text.xform = Some(txt_xform);
}

fn build_dimension_shape(
    id: ShapeId,
    p0: (f64, f64),
    p1: (f64, f64),
    offset_in: f64,
    kind: DimensionKind,
    unit: DimensionUnit,
    initial_label: String,
) -> Shape {
    let (xform, geoms, txt_xform) = compute_dimension_layout(p0, p1, offset_in, kind);
    let mut s = Shape::new_connector(id, p0.0, p0.1, p1.0, p1.1);
    s.name = format!("Dimension.{id}");
    s.is_1d = true;
    s.xform = xform;
    s.line_1d = Some(Line1D {
        begin_x: p0.0,
        begin_y: p0.1,
        end_x: p1.0,
        end_y: p1.1,
        obj_type: 0,
        route_style: 2,
        route_ext: 1,
        ..Default::default()
    });
    s.geoms = geoms;
    s.style = ShapeStyle {
        fill: Some(Fill::None),
        stroke: Some(Stroke {
            color: Some(Color::rgb(0x1E, 0x29, 0x3B)),
            width_pt: 0.75,
            begin_arrow: 4,
            end_arrow: 4,
            begin_arrow_size: 2,
            end_arrow_size: 2,
            ..Default::default()
        }),
        text_bkgnd: Some(Color::rgb(0xFF, 0xFF, 0xFF)),
        text_margin_in: Some([0.03, 0.015, 0.03, 0.015]),
        v_align: Some(VAlign::Middle),
        ..Default::default()
    };

    s.cells.insert(CELL_DIM_KIND.into(), Cell::str(kind.as_str()));
    s.cells.insert(CELL_DIM_UNIT.into(), Cell::str(unit.as_str()));
    s.cells
        .insert(CELL_DIM_OFFSET.into(), Cell::num(offset_in, Unit::In));

    let formula = dimension_field_formula(kind).to_string();
    s.text = ShapeText {
        runs: vec![TextRun {
            text: initial_label.clone(),
            char_ix: 0,
            para_ix: 0,
            field_ix: Some(0),
        }],
        char_styles: vec![CharStyle {
            ix: 0,
            size_pt: 8.5,
            color: Color::rgb(0x0F, 0x17, 0x2A),
            ..Default::default()
        }],
        para_styles: vec![ParaStyle {
            ix: 0,
            align: HAlign::Center,
            ..Default::default()
        }],
        tabs: Vec::new(),
        fields: vec![TextField {
            ix: 0,
            formula,
            format: String::new(),
            cached: initial_label,
        }],
        xform: Some(txt_xform),
    };
    s
}

/// Computes `(xform, geoms, text_xform)` for a dimension line measuring `p0 -> p1`
/// offset by `offset_in` in Visio page-space inches.
fn compute_dimension_layout(
    p0: (f64, f64),
    p1: (f64, f64),
    offset_in: f64,
    kind: DimensionKind,
) -> (Xform2D, Vec<GeomSection>, TextTransform) {
    let sign = if offset_in >= 0.0 { 1.0 } else { -1.0 };

    let (d0, d1, ext1_a, ext1_b, ext2_a, ext2_b) = match kind {
        DimensionKind::Horizontal => {
            let y_ref = if offset_in >= 0.0 {
                p0.1.max(p1.1)
            } else {
                p0.1.min(p1.1)
            };
            let y_dim = y_ref + offset_in;
            let d0 = (p0.0, y_dim);
            let d1 = (p1.0, y_dim);
            let e1a = (p0.0, step_toward(p0.1, y_dim, EXT_GAP_IN));
            let e1b = (p0.0, y_dim + sign * EXT_OVERSHOOT_IN);
            let e2a = (p1.0, step_toward(p1.1, y_dim, EXT_GAP_IN));
            let e2b = (p1.0, y_dim + sign * EXT_OVERSHOOT_IN);
            (d0, d1, e1a, e1b, e2a, e2b)
        }
        DimensionKind::Vertical => {
            let x_ref = if offset_in >= 0.0 {
                p0.0.max(p1.0)
            } else {
                p0.0.min(p1.0)
            };
            let x_dim = x_ref + offset_in;
            let d0 = (x_dim, p0.1);
            let d1 = (x_dim, p1.1);
            let e1a = (step_toward(p0.0, x_dim, EXT_GAP_IN), p0.1);
            let e1b = (x_dim + sign * EXT_OVERSHOOT_IN, p0.1);
            let e2a = (step_toward(p1.0, x_dim, EXT_GAP_IN), p1.1);
            let e2b = (x_dim + sign * EXT_OVERSHOOT_IN, p1.1);
            (d0, d1, e1a, e1b, e2a, e2b)
        }
        DimensionKind::Aligned => {
            let dx = p1.0 - p0.0;
            let dy = p1.1 - p0.1;
            let len = dx.hypot(dy);
            let (nx, ny) = if len > 1e-9 {
                (-dy / len, dx / len)
            } else {
                (0.0, 1.0)
            };
            let d0 = (p0.0 + nx * offset_in, p0.1 + ny * offset_in);
            let d1 = (p1.0 + nx * offset_in, p1.1 + ny * offset_in);
            let gap = if offset_in.abs() > EXT_GAP_IN {
                sign * EXT_GAP_IN
            } else {
                0.0
            };
            let e1a = (p0.0 + nx * gap, p0.1 + ny * gap);
            let e1b = (d0.0 + nx * sign * EXT_OVERSHOOT_IN, d0.1 + ny * sign * EXT_OVERSHOOT_IN);
            let e2a = (p1.0 + nx * gap, p1.1 + ny * gap);
            let e2b = (d1.0 + nx * sign * EXT_OVERSHOOT_IN, d1.1 + ny * sign * EXT_OVERSHOOT_IN);
            (d0, d1, e1a, e1b, e2a, e2b)
        }
    };

    let bdx = d1.0 - d0.0;
    let bdy = d1.1 - d0.1;
    let bar_len = bdx.hypot(bdy).max(1e-6);
    let angle = if bdx.hypot(bdy) > 1e-9 {
        bdy.atan2(bdx)
    } else {
        match kind {
            DimensionKind::Vertical => FRAC_PI_2,
            _ => 0.0,
        }
    };

    let xform = Xform2D {
        pin_x: (d0.0 + d1.0) * 0.5,
        pin_y: (d0.1 + d1.1) * 0.5,
        loc_pin_x: bar_len * 0.5,
        loc_pin_y: 0.0,
        width: bar_len,
        height: 0.0,
        angle,
        flip_x: false,
        flip_y: false,
    };

    let m = shape_to_parent(&xform);
    let inv = invert(&m).unwrap_or([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    let l1a = apply(&inv, ext1_a.0, ext1_a.1);
    let l1b = apply(&inv, ext1_b.0, ext1_b.1);
    let l2a = apply(&inv, ext2_a.0, ext2_a.1);
    let l2b = apply(&inv, ext2_b.0, ext2_b.1);

    let main_bar = GeomSection {
        ix: 0,
        no_fill: true,
        no_line: false,
        rows: vec![
            GeomRow::MoveTo { x: 0.0, y: 0.0 },
            GeomRow::LineTo { x: bar_len, y: 0.0 },
        ],
        ..Default::default()
    };
    // Two subpaths in section 1 so extension ticks stroke crisply without arrowheads.
    let ext_ticks = GeomSection {
        ix: 1,
        no_fill: true,
        no_line: false,
        rows: vec![
            GeomRow::MoveTo { x: l1a.0, y: l1a.1 },
            GeomRow::LineTo { x: l1b.0, y: l1b.1 },
            GeomRow::MoveTo { x: l2a.0, y: l2a.1 },
            GeomRow::LineTo { x: l2b.0, y: l2b.1 },
        ],
        ..Default::default()
    };

    // Keep text readable (never upside-down when `d1` is left of `d0`).
    let txt_angle = if angle.cos() < -1e-6 { PI } else { 0.0 };
    let txt_w = bar_len.clamp(0.75, 2.2);
    let txt_h = 0.22;
    let txt_xform = TextTransform {
        pin_x: bar_len * 0.5,
        pin_y: 0.0,
        loc_pin_x: txt_w * 0.5,
        loc_pin_y: txt_h * 0.5,
        width: txt_w,
        height: txt_h,
        angle: txt_angle,
    };

    (xform, vec![main_bar, ext_ticks], txt_xform)
}

fn step_toward(from: f64, to: f64, dist: f64) -> f64 {
    let delta = to - from;
    if delta.abs() > dist {
        from + delta.signum() * dist
    } else {
        from
    }
}
