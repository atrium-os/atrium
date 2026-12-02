//! Core diagram document model and hostile-input bounds
//! (docs/spec/officina-diagram.md §4.3, §5).
//!
//! Coordinates follow `[MS-VSDX]` conventions internally: bottom-left `(0, 0)`,
//! Y-up, lengths in `f64` inches and angles in `f64` radians. Display-list
//! lowering (`draw.rs`) converts to top-left Y-down screen/PDF/SVG coordinates.

use std::collections::BTreeMap;

use crate::units::Unit;

pub type PageId = u32;
pub type ShapeId = u32;
pub type MasterId = u32;
pub type StyleId = u32;
pub type LayerId = u32;
pub type MediaId = u32;

/// Packed sRGB + alpha (`0xRRGGBBAA`).
pub type Rgba = u32;

// ── Hard hostile-input ceilings (docs/spec/officina-diagram.md §4.3) ─────────

pub const MAX_PAGES: usize = 1_000;
pub const MAX_MASTERS: usize = 4_096;
pub const MAX_STYLESHEETS: usize = 4_096;
pub const MAX_SHAPES_PER_PAGE: usize = 50_000;
pub const MAX_GROUP_DEPTH: usize = 32;
pub const MAX_INHERIT_DEPTH: usize = 32;
pub const MAX_GEOM_SECTIONS: usize = 128;
pub const MAX_GEOM_ROWS: usize = 8_192;
pub const MAX_CTRL_PTS: usize = 4_096;
pub const MAX_CURVE_SEGMENTS: usize = 1_024;
pub const MAX_SHAPE_SEGMENTS: usize = 16_384;
pub const MAX_CONNECTS: usize = 100_000;
pub const MAX_ROUTE_GRID: usize = 512;
pub const MAX_ROUTE_EXPANSIONS: usize = 4_096;
pub const MAX_REROUTES_PER_FRAME: usize = 256;
pub const MAX_JUMPS_PER_CONNECTOR: usize = 64;
pub const MAX_JUMPS_PER_PAGE: usize = 4_096;
pub const MAX_LAYERS: usize = 256;
pub const MAX_PROPS_PER_SHAPE: usize = 1_024;
pub const MAX_TEXT_PER_SHAPE: usize = 256 * 1024;
pub const MAX_FIELDS_PER_SHAPE: usize = 256;
pub const MAX_FORMULA_BYTES: usize = 4_096;
pub const MAX_FORMULA_DEPTH: usize = 64;
pub const MAX_EVAL_STEPS: usize = 100_000;
pub const MAX_MEDIA_BYTES: usize = 16 << 20;
pub const MAX_MEDIA_ITEMS: usize = 10_000;
pub const MAX_MEDIA_TOTAL: usize = 512 << 20;
pub const MAX_OPAQUE_CELLS_PER_SHAPE: usize = 1_024;
pub const MAX_OPAQUE_BYTES_PER_SHAPE: usize = 256 * 1024;
pub const MAX_OPAQUE_XML_TOTAL: usize = 32 << 20;
pub const MAX_OPAQUE_PART_BYTES: usize = 64 << 20;
pub const MAX_OPAQUE_TOTAL_BYTES: usize = 256 << 20;
pub const MAX_NAME_BYTES: usize = 1_024;
pub const MAX_COMMENT_AUTHORS: usize = 256;
pub const MAX_COMMENTS_PER_PAGE: usize = 1_024;
pub const MAX_COMMENT_BYTES: usize = 8_192;
pub const MAX_GUIDES_PER_PAGE: usize = 256;

// ── Connect part constants (`[MS-VSDX]` `<Connect>`) ─────────────────────────

pub const FROM_PART_BEGIN: i32 = 9;
pub const FROM_PART_END: i32 = 12;
pub const FROM_PART_CONTROL_BASE: i32 = 100;
pub const TO_PART_NONE: i32 = 0;
pub const TO_PART_GUIDE_X: i32 = 1;
pub const TO_PART_GUIDE_Y: i32 = 2;
pub const TO_PART_WHOLE_SHAPE: i32 = 3;
pub const TO_PART_CONNECTION_BASE: i32 = 100;

/// Helper to pack sRGB + alpha into `Rgba`.
#[inline]
pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Rgba {
    ((r as u32) << 24) | ((g as u32) << 16) | ((b as u32) << 8) | (a as u32)
}

#[inline]
pub const fn rgb(r: u8, g: u8, b: u8) -> Rgba {
    rgba(r, g, b, 0xFF)
}

/// A colour value: direct sRGBA, theme slot with optional tint/shade, or Visio palette index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Color {
    Rgba(Rgba),
    /// `slot` indexes `Theme::colors` (`0..12`); `tint`/`shade` in `0..=100_000` (0 = none).
    ThemeSlot { slot: u8, tint: i32, shade: i32, alpha: u8 },
    /// Index into `Diagram::palette`.
    PaletteIndex(u16),
}

impl Default for Color {
    fn default() -> Self {
        Color::Rgba(rgb(0, 0, 0))
    }
}

impl Color {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Color::Rgba(rgb(r, g, b))
    }

    /// Resolves `self` against `theme` and document `palette` to packed `0xRRGGBBAA`.
    pub fn resolve(self, theme: &Theme, palette: &[u32]) -> Rgba {
        match self {
            Color::Rgba(c) => c,
            Color::PaletteIndex(idx) => {
                let c = palette.get(idx as usize).copied().unwrap_or(0x000000);
                (c << 8) | 0xFF
            }
            Color::ThemeSlot { slot, tint, shade, alpha } => {
                let base = theme.colors.get(slot as usize).copied().unwrap_or(0x000000);
                let mut r = ((base >> 16) & 0xFF) as f64;
                let mut g = ((base >> 8) & 0xFF) as f64;
                let mut b = (base & 0xFF) as f64;
                if tint > 0 {
                    let t = (tint.clamp(0, 100_000) as f64) / 100_000.0;
                    r = r * t + 255.0 * (1.0 - t);
                    g = g * t + 255.0 * (1.0 - t);
                    b = b * t + 255.0 * (1.0 - t);
                }
                if shade > 0 {
                    let s = (shade.clamp(0, 100_000) as f64) / 100_000.0;
                    r *= s;
                    g *= s;
                    b *= s;
                }
                rgba(r.round().clamp(0.0, 255.0) as u8, g.round().clamp(0.0, 255.0) as u8, b.round().clamp(0.0, 255.0) as u8, alpha)
            }
        }
    }
}

/// Document theme palette (12 DrawingML/Visio slots) and major/minor fonts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    pub name: String,
    /// `0xRRGGBB` in OOXML/Visio slot order (`dk1, lt1, dk2, lt2, accent1..6, hlink, folHlink`).
    pub colors: [u32; 12],
    pub major_font: String,
    pub minor_font: String,
}

impl Default for Theme {
    fn default() -> Self {
        Theme {
            name: "Atrium".into(),
            colors: [
                0x1A1D21, // dk1
                0xFFFFFF, // lt1
                0x374151, // dk2
                0xF3F4F6, // lt2
                0x2563EB, // accent1
                0xEA580C, // accent2
                0x64748B, // accent3
                0xD97706, // accent4
                0x0891B2, // accent5
                0x16A34A, // accent6
                0x1D4ED8, // hlink
                0x7C3AED, // folHlink
            ],
            major_font: "IBM Plex Sans".into(),
            minor_font: "IBM Plex Sans".into(),
        }
    }
}

/// ShapeSheet cell cached value (`V`).
#[derive(Debug, Clone, PartialEq)]
pub enum CellVal {
    Empty,
    Num(f64),
    Str(String),
    Bool(bool),
}

impl CellVal {
    pub fn as_f64(&self) -> Option<f64> {
        match *self {
            CellVal::Num(v) if v.is_finite() => Some(v),
            CellVal::Bool(b) => Some(if b { 1.0 } else { 0.0 }),
            CellVal::Str(ref s) => s.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> bool {
        match *self {
            CellVal::Bool(b) => b,
            CellVal::Num(v) => v != 0.0 && v.is_finite(),
            CellVal::Str(ref s) => matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"),
            CellVal::Empty => false,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            CellVal::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn is_finite(&self) -> bool {
        match *self {
            CellVal::Num(v) => v.is_finite(),
            _ => true,
        }
    }
}

/// One ShapeSheet `<Cell N=".." V=".." U=".." F=".." E=".."/>`.
#[derive(Debug, Clone, PartialEq)]
pub struct Cell {
    pub val: CellVal,
    pub unit: Unit,
    /// Raw formula string (`None` = no local formula; `Some("Inh")` = inherited; `Some("No Formula")` = cleared).
    pub formula: Option<String>,
    pub del: bool,
    pub err: Option<String>,
}

impl Cell {
    pub fn num(v: f64, unit: Unit) -> Self {
        Cell { val: CellVal::Num(v), unit, formula: None, del: false, err: None }
    }

    pub fn formula(v: f64, unit: Unit, f: impl Into<String>) -> Self {
        Cell { val: CellVal::Num(v), unit, formula: Some(f.into()), del: false, err: None }
    }

    pub fn str(s: impl Into<String>) -> Self {
        Cell { val: CellVal::Str(s.into()), unit: Unit::Str, formula: None, del: false, err: None }
    }

    pub fn inherited() -> Self {
        Cell { val: CellVal::Empty, unit: Unit::Num, formula: Some("Inh".into()), del: false, err: None }
    }
}

/// 2D Shape Transform cells (`PinX`, `PinY`, `LocPinX`, `LocPinY`, `Width`, `Height`, `Angle`, `FlipX`, `FlipY`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Xform2D {
    pub pin_x: f64,
    pub pin_y: f64,
    pub loc_pin_x: f64,
    pub loc_pin_y: f64,
    pub width: f64,
    pub height: f64,
    /// Counter-clockwise radians.
    pub angle: f64,
    pub flip_x: bool,
    pub flip_y: bool,
}

impl Default for Xform2D {
    fn default() -> Self {
        Xform2D {
            pin_x: 0.0,
            pin_y: 0.0,
            loc_pin_x: 0.5,
            loc_pin_y: 0.5,
            width: 1.0,
            height: 1.0,
            angle: 0.0,
            flip_x: false,
            flip_y: false,
        }
    }
}

impl Xform2D {
    /// Creates an axis-aligned box with bottom-left `(x, y)` and size `(w, h)` in inches.
    pub fn rect(x: f64, y: f64, w: f64, h: f64) -> Self {
        Xform2D {
            pin_x: x + w * 0.5,
            pin_y: y + h * 0.5,
            loc_pin_x: w * 0.5,
            loc_pin_y: h * 0.5,
            width: w,
            height: h,
            angle: 0.0,
            flip_x: false,
            flip_y: false,
        }
    }

    pub fn is_finite(&self) -> bool {
        self.pin_x.is_finite()
            && self.pin_y.is_finite()
            && self.loc_pin_x.is_finite()
            && self.loc_pin_y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.angle.is_finite()
    }
}

/// 1D connector endpoints & routing overrides (`BeginX/Y`, `EndX/Y`, `ObjType`, `ShapeRouteStyle`, `ConLineRouteExt`, jumps).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Line1D {
    pub begin_x: f64,
    pub begin_y: f64,
    pub end_x: f64,
    pub end_y: f64,
    /// `0` = normal, `2` = routable connector (`visLOFlagsRoutable`).
    pub obj_type: u8,
    /// `0` = page default, `1` = right-angle/flowchart, `2` = straight, `16` = center-to-center, `3..=22` tree/org/network.
    pub route_style: u8,
    /// `0` = page default, `1` = straight segments, `2` = curved/NURBS.
    pub route_ext: u8,
    pub line_jump_code: Option<u8>,
    pub shape_split: bool,
    pub shape_splittable: bool,
}

impl Default for Line1D {
    fn default() -> Self {
        Line1D {
            begin_x: 0.0,
            begin_y: 0.0,
            end_x: 1.0,
            end_y: 0.0,
            obj_type: 2,
            route_style: 0,
            route_ext: 0,
            line_jump_code: None,
            shape_split: false,
            shape_splittable: true,
        }
    }
}

impl Line1D {
    pub fn is_finite(&self) -> bool {
        self.begin_x.is_finite() && self.begin_y.is_finite() && self.end_x.is_finite() && self.end_y.is_finite()
    }
}

/// One control point of a Visio `NURBSTo` row.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NurbsPoint {
    pub x: f64,
    pub y: f64,
    pub knot: f64,
    pub weight: f64,
}

/// All `[MS-VSDX]` `<Section N="Geometry">` row types plus OOXML `Preset`.
#[derive(Debug, Clone, PartialEq)]
pub enum GeomRow {
    MoveTo { x: f64, y: f64 },
    LineTo { x: f64, y: f64 },
    RelMoveTo { x: f64, y: f64 },
    RelLineTo { x: f64, y: f64 },
    /// Circular arc to `(x, y)` with bow height `a` from chord midpoint.
    ArcTo { x: f64, y: f64, a: f64 },
    /// Elliptical arc through `(a, b)` to `(x, y)`, major-axis angle `c` (rad), aspect ratio `d`.
    EllipticalArcTo { x: f64, y: f64, a: f64, b: f64, c: f64, d: f64 },
    /// Relative elliptical arc: `(x, y, a, b)` scaled by `(Width, Height)`; `c` (angle) & `d` (aspect) unscaled.
    RelEllipticalArcTo { x: f64, y: f64, a: f64, b: f64, c: f64, d: f64 },
    /// Standalone closed ellipse: center `(x, y)`, point on major axis `(a, b)`, point on minor axis `(c, d)`.
    Ellipse { x: f64, y: f64, a: f64, b: f64, c: f64, d: f64 },
    RelCubBezTo { x: f64, y: f64, a: f64, b: f64, c: f64, d: f64 },
    RelQuadBezTo { x: f64, y: f64, a: f64, b: f64 },
    /// Parsed `POLYLINE(xType, yType, x1, y1, ...)` from cell `A`'s `F` attribute, ending at `(x, y)`.
    PolylineTo { x: f64, y: f64, x_rel: bool, y_rel: bool, pts: Vec<(f64, f64)> },
    /// Parsed `NURBS(knotLast, degree, xType, yType, ...)` from cell `E`'s `F` attribute.
    /// Implicit start = `(current_pen, knot_prev=c, weight_prev=d)`; implicit end = `((x, y), knot_last=a, weight_last=b)`.
    NurbsTo {
        x: f64,
        y: f64,
        a: f64,
        b: f64,
        c: f64,
        d: f64,
        degree: u8,
        x_rel: bool,
        y_rel: bool,
        pts: Vec<NurbsPoint>,
    },
    SplineStart { x: f64, y: f64, a: f64, b: f64, c: f64, d: u8 },
    SplineKnot { x: f64, y: f64, a: f64 },
    /// Construction/guide line passing through `(x, y)` and `(a, b)`.
    InfiniteLine { x: f64, y: f64, a: f64, b: f64 },
    /// An `officina-shapes` OOXML preset outline evaluated in the shape's `(Width, Height)` box.
    Preset { name: String, adj: Vec<(String, i64)> },
}

/// One `<Section N="Geometry" IX="ix">` on a shape.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GeomSection {
    pub ix: u32,
    pub no_fill: bool,
    pub no_line: bool,
    pub no_show: bool,
    pub no_snap: bool,
    pub no_quick_drag: bool,
    pub del: bool,
    pub rows: Vec<GeomRow>,
}

impl GeomSection {
    /// Convenience rectangle covering `(0..1, 0..1)` in relative shape coordinates.
    pub fn unit_rect() -> Self {
        GeomSection {
            ix: 0,
            rows: vec![
                GeomRow::RelMoveTo { x: 0.0, y: 0.0 },
                GeomRow::RelLineTo { x: 1.0, y: 0.0 },
                GeomRow::RelLineTo { x: 1.0, y: 1.0 },
                GeomRow::RelLineTo { x: 0.0, y: 1.0 },
                GeomRow::RelLineTo { x: 0.0, y: 0.0 },
            ],
            ..Default::default()
        }
    }

    /// Convenience ellipse inscribed in the shape's `(Width, Height)` box.
    pub fn unit_ellipse(w: f64, h: f64) -> Self {
        GeomSection {
            ix: 0,
            rows: vec![GeomRow::Ellipse { x: w * 0.5, y: h * 0.5, a: w, b: h * 0.5, c: w * 0.5, d: h }],
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GradientStop {
    /// `0.0..=1.0`
    pub pos: f32,
    pub color: Color,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum HatchPattern {
    Horizontal = 0,
    Vertical = 1,
    Diag45 = 2,
    Diag135 = 3,
    Cross = 4,
    CrossDiag = 5,
}

impl HatchPattern {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Horizontal,
            1 => Self::Vertical,
            2 => Self::Diag45,
            3 => Self::Diag135,
            4 => Self::Cross,
            5 => Self::CrossDiag,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Fill {
    None,
    Solid(Color),
    Linear { stops: Vec<GradientStop>, angle_deg: f64 },
    Radial { stops: Vec<GradientStop>, cx: f64, cy: f64, radius: f64 },
    Hatch { pattern: HatchPattern, fg: Color, bg: Option<Color>, spacing_in: f64 },
    Picture { media: MediaId, crop: [f64; 4] },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum LineCap {
    #[default]
    Butt = 0,
    Round = 1,
    Square = 2,
}

impl LineCap {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Butt,
            1 => Self::Round,
            2 => Self::Square,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum LineJoin {
    #[default]
    Miter = 0,
    Round = 1,
    Bevel = 2,
}

impl LineJoin {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Miter,
            1 => Self::Round,
            2 => Self::Bevel,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub enum DashPattern {
    #[default]
    Solid,
    Dash,
    Dot,
    DashDot,
    DashDotDot,
    LongDash,
    /// Dash/gap lengths in points + phase in points.
    Custom(Vec<f64>, f64),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stroke {
    pub color: Option<Color>,
    /// Line weight in points (`0.75 pt` default).
    pub width_pt: f64,
    pub cap: LineCap,
    pub join: LineJoin,
    pub miter_limit: f64,
    pub dash: DashPattern,
    /// Visio `BeginArrow` (`0` = none, `1..=45`).
    pub begin_arrow: u8,
    /// Visio `EndArrow` (`0` = none, `1..=45`).
    pub end_arrow: u8,
    /// Visio `BeginArrowSize` (`0..=6`, default `2` = medium).
    pub begin_arrow_size: u8,
    /// Visio `EndArrowSize` (`0..=6`, default `2` = medium).
    pub end_arrow_size: u8,
    /// Visio `Rounding` corner radius in inches (`0.0` = sharp corners).
    pub rounding_in: f64,
}

impl Default for Stroke {
    fn default() -> Self {
        Stroke {
            color: Some(Color::rgb(0x1F, 0x29, 0x37)),
            width_pt: 0.75,
            cap: LineCap::Butt,
            join: LineJoin::Miter,
            miter_limit: 4.0,
            dash: DashPattern::Solid,
            begin_arrow: 0,
            end_arrow: 0,
            begin_arrow_size: 2,
            end_arrow_size: 2,
            rounding_in: 0.0,
        }
    }
}

impl Stroke {
    pub fn none() -> Self {
        Stroke { color: None, ..Default::default() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shadow {
    pub color: Color,
    pub offset_x_in: f64,
    pub offset_y_in: f64,
    pub blur_pt: f64,
    pub opacity: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum VAlign {
    Top = 0,
    #[default]
    Middle = 1,
    Bottom = 2,
}

impl VAlign {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Top,
            1 => Self::Middle,
            2 => Self::Bottom,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum HAlign {
    Left = 0,
    #[default]
    Center = 1,
    Right = 2,
    Justify = 3,
}

impl HAlign {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Left,
            1 => Self::Center,
            2 => Self::Right,
            3 => Self::Justify,
            _ => return None,
        })
    }
}

/// Visual styling on a shape or StyleSheet. `None` inherits from Master / StyleSheet.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ShapeStyle {
    pub fill: Option<Fill>,
    pub stroke: Option<Stroke>,
    pub shadow: Option<Shadow>,
    pub opacity: Option<f32>,
    /// Connector / shape text halo background (`TextBkgnd`).
    pub text_bkgnd: Option<Color>,
    /// Text block margins `[left, top, right, bottom]` in inches.
    pub text_margin_in: Option<[f64; 4]>,
    pub v_align: Option<VAlign>,
    pub line_style: Option<StyleId>,
    pub fill_style: Option<StyleId>,
    pub text_style: Option<StyleId>,
}

/// Text block transform (`TxtPinX/Y`, `TxtLocPinX/Y`, `TxtWidth/Height`, `TxtAngle`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextTransform {
    pub pin_x: f64,
    pub pin_y: f64,
    pub loc_pin_x: f64,
    pub loc_pin_y: f64,
    pub width: f64,
    pub height: f64,
    pub angle: f64,
}

impl TextTransform {
    pub fn is_finite(&self) -> bool {
        self.pin_x.is_finite()
            && self.pin_y.is_finite()
            && self.loc_pin_x.is_finite()
            && self.loc_pin_y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.angle.is_finite()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CharStyle {
    pub ix: u32,
    pub font: String,
    pub size_pt: f64,
    pub color: Color,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
}

impl Default for CharStyle {
    fn default() -> Self {
        CharStyle {
            ix: 0,
            font: "IBM Plex Sans".into(),
            size_pt: 10.0,
            color: Color::rgb(0x11, 0x18, 0x27),
            bold: false,
            italic: false,
            underline: false,
            strike: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParaStyle {
    pub ix: u32,
    pub align: HAlign,
    pub indent_first_in: f64,
    pub indent_left_in: f64,
    pub indent_right_in: f64,
    pub space_before_pt: f64,
    pub space_after_pt: f64,
    pub line_spacing: f64,
}

impl Default for ParaStyle {
    fn default() -> Self {
        ParaStyle {
            ix: 0,
            align: HAlign::Center,
            indent_first_in: 0.0,
            indent_left_in: 0.0,
            indent_right_in: 0.0,
            space_before_pt: 0.0,
            space_after_pt: 0.0,
            line_spacing: 1.2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TabStop {
    pub pos_in: f64,
    pub align: HAlign,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TextField {
    pub ix: u32,
    pub formula: String,
    pub format: String,
    pub cached: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TextRun {
    pub text: String,
    pub char_ix: u32,
    pub para_ix: u32,
    pub field_ix: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ShapeText {
    pub runs: Vec<TextRun>,
    pub char_styles: Vec<CharStyle>,
    pub para_styles: Vec<ParaStyle>,
    pub tabs: Vec<TabStop>,
    pub fields: Vec<TextField>,
    pub xform: Option<TextTransform>,
}

impl ShapeText {
    pub fn plain(text: impl Into<String>) -> Self {
        let s = text.into();
        if s.is_empty() {
            return ShapeText::default();
        }
        ShapeText {
            runs: vec![TextRun { text: s, char_ix: 0, para_ix: 0, field_ix: None }],
            char_styles: vec![CharStyle::default()],
            para_styles: vec![ParaStyle::default()],
            tabs: Vec::new(),
            fields: Vec::new(),
            xform: None,
        }
    }

    pub fn plain_string(&self) -> String {
        let mut out = String::new();
        for r in &self.runs {
            if let Some(fix) = r.field_ix {
                if let Some(f) = self.fields.iter().find(|f| f.ix == fix) {
                    out.push_str(&f.cached);
                    continue;
                }
            }
            out.push_str(&r.text);
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.runs.iter().all(|r| r.text.is_empty() && r.field_ix.is_none())
    }
}

/// Connection point (`<Section N="Connection">`). `ix` and `name` are mutually exclusive in `[MS-VSDX]`.
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectionPoint {
    pub ix: Option<u32>,
    pub name: Option<String>,
    pub x: f64,
    pub y: f64,
    pub dir_x: f64,
    pub dir_y: f64,
    /// `0` = inward, `1` = outward, `2` = inward & outward.
    pub kind: u8,
    pub del: bool,
}

/// Interactive control handle (`<Section N="Control">`).
#[derive(Debug, Clone, PartialEq)]
pub struct ControlHandle {
    pub name: String,
    pub x: f64,
    pub y: f64,
    pub x_dyn: f64,
    pub y_dyn: f64,
    pub prompt: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum PropType {
    #[default]
    String = 0,
    FixedList = 1,
    Number = 2,
    Boolean = 3,
    VariableList = 4,
    Date = 5,
    Duration = 6,
    Currency = 7,
}

impl PropType {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::String,
            1 => Self::FixedList,
            2 => Self::Number,
            3 => Self::Boolean,
            4 => Self::VariableList,
            5 => Self::Date,
            6 => Self::Duration,
            7 => Self::Currency,
            _ => return None,
        })
    }
}

/// Shape Data (`<Section N="Property">`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ShapeProperty {
    pub name: String,
    pub label: String,
    pub prompt: String,
    pub prop_type: PropType,
    pub format: String,
    pub value: String,
    pub sort_key: String,
    pub invisible: bool,
    pub ask: bool,
}

/// Shape hyperlink (`<Section N="Hyperlink">`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Hyperlink {
    pub name: String,
    pub description: String,
    pub address: String,
    pub sub_address: String,
    pub new_window: bool,
}

/// Structured diagram role (`User.msvStructureType` + `Relationships`).
#[derive(Debug, Clone, PartialEq, Default)]
pub enum StructureKind {
    #[default]
    None,
    Container { margin_in: f64, lock_membership: bool },
    List { horizontal: bool, spacing_in: f64 },
    Swimlane { horizontal: bool, header_in: f64 },
    Callout { target: Option<ShapeId> },
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Structure {
    pub kind: StructureKind,
    pub members: Vec<ShapeId>,
    pub relationships: Option<String>,
}

/// Data Graphic rule overlay (D5 native Data Graphics + Visio `DataGraphic` master ref).
#[derive(Debug, Clone, PartialEq)]
pub enum DataGraphicRule {
    ColorByValue { prop: String, rules: Vec<(String, Color)> },
    TextCallout { prop: String, label: String },
    DataBar { prop: String, min: f64, max: f64, color: Color },
    IconSet { prop: String, thresholds: Vec<f64> },
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct DataGraphic {
    pub master_id: Option<MasterId>,
    pub rules: Vec<DataGraphicRule>,
}

/// Bounded opaque ShapeSheet row/section preserved verbatim for `.vsdx` round-trip.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct OpaqueRow {
    pub ix: Option<u32>,
    pub name: Option<String>,
    pub row_type: Option<String>,
    pub del: bool,
    pub cells: BTreeMap<String, Cell>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct OpaqueSection {
    pub name: String,
    pub ix: Option<u32>,
    pub rows: Vec<OpaqueRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ShapeKind {
    #[default]
    Shape,
    Group,
    Guide,
    Foreign { media: Option<MediaId> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Shape {
    pub id: ShapeId,
    pub name: String,
    pub master_id: Option<MasterId>,
    pub master_shape_id: Option<ShapeId>,
    pub kind: ShapeKind,
    pub is_1d: bool,
    pub xform: Xform2D,
    pub line_1d: Option<Line1D>,
    pub geoms: Vec<GeomSection>,
    pub style: ShapeStyle,
    pub text: ShapeText,
    pub connection_points: Vec<ConnectionPoint>,
    pub controls: Vec<ControlHandle>,
    pub layer_members: Vec<LayerId>,
    pub properties: Vec<ShapeProperty>,
    pub hyperlinks: Vec<Hyperlink>,
    pub structure: Structure,
    pub data_graphic: Option<DataGraphic>,
    /// Child `ShapeId`s (for `ShapeKind::Group`), in z-order.
    pub children: Vec<ShapeId>,
    /// ShapeSheet cell overrides (`N` → `Cell`).
    pub cells: BTreeMap<String, Cell>,
    /// Bounded unknown/unmodeled cells & sections kept for lossless `.vsdx` round-trip.
    pub opaque_cells: BTreeMap<String, Cell>,
    pub opaque_sections: Vec<OpaqueSection>,
}

impl Shape {
    pub fn new_rect(id: ShapeId, x: f64, y: f64, w: f64, h: f64) -> Self {
        Shape {
            id,
            name: format!("Shape.{id}"),
            master_id: None,
            master_shape_id: None,
            kind: ShapeKind::Shape,
            is_1d: false,
            xform: Xform2D::rect(x, y, w, h),
            line_1d: None,
            geoms: vec![GeomSection::unit_rect()],
            style: ShapeStyle {
                fill: Some(Fill::Solid(Color::rgb(0xFF, 0xFF, 0xFF))),
                stroke: Some(Stroke::default()),
                ..Default::default()
            },
            text: ShapeText::default(),
            connection_points: default_box_ports(w, h),
            controls: Vec::new(),
            layer_members: Vec::new(),
            properties: Vec::new(),
            hyperlinks: Vec::new(),
            structure: Structure::default(),
            data_graphic: None,
            children: Vec::new(),
            cells: BTreeMap::new(),
            opaque_cells: BTreeMap::new(),
            opaque_sections: Vec::new(),
        }
    }

    pub fn new_connector(id: ShapeId, x0: f64, y0: f64, x1: f64, y1: f64) -> Self {
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len = dx.hypot(dy).max(1e-6);
        let angle = dy.atan2(dx);
        let mut s = Shape::new_rect(id, x0.min(x1), y0.min(y1), len, 0.0);
        s.name = format!("Connector.{id}");
        s.is_1d = true;
        s.xform = Xform2D {
            pin_x: (x0 + x1) * 0.5,
            pin_y: (y0 + y1) * 0.5,
            loc_pin_x: len * 0.5,
            loc_pin_y: 0.0,
            width: len,
            height: 0.0,
            angle,
            flip_x: false,
            flip_y: false,
        };
        s.line_1d = Some(Line1D {
            begin_x: x0,
            begin_y: y0,
            end_x: x1,
            end_y: y1,
            ..Default::default()
        });
        s.geoms = vec![GeomSection {
            ix: 0,
            no_fill: true,
            rows: vec![GeomRow::MoveTo { x: 0.0, y: 0.0 }, GeomRow::LineTo { x: len, y: 0.0 }],
            ..Default::default()
        }];
        s.style.fill = Some(Fill::None);
        s.style.stroke = Some(Stroke { end_arrow: 4, ..Default::default() });
        s.connection_points.clear();
        s
    }
}

/// Default N/S/E/W perimeter connection points for a `(w × h)` shape.
pub fn default_box_ports(w: f64, h: f64) -> Vec<ConnectionPoint> {
    vec![
        ConnectionPoint { ix: Some(0), name: None, x: w * 0.5, y: h, dir_x: 0.0, dir_y: 1.0, kind: 2, del: false },
        ConnectionPoint { ix: Some(1), name: None, x: w, y: h * 0.5, dir_x: 1.0, dir_y: 0.0, kind: 2, del: false },
        ConnectionPoint { ix: Some(2), name: None, x: w * 0.5, y: 0.0, dir_x: 0.0, dir_y: -1.0, kind: 2, del: false },
        ConnectionPoint { ix: Some(3), name: None, x: 0.0, y: h * 0.5, dir_x: -1.0, dir_y: 0.0, kind: 2, del: false },
    ]
}

/// One `<Connect>` entry gluing a connector/shape to a target shape or port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connect {
    pub from_sheet: ShapeId,
    pub from_cell: String,
    pub from_part: i32,
    pub to_sheet: ShapeId,
    pub to_cell: String,
    pub to_part: i32,
}

impl Connect {
    pub fn is_dynamic(&self) -> bool {
        self.to_part == TO_PART_WHOLE_SHAPE
    }

    pub fn is_static(&self) -> bool {
        self.to_part >= TO_PART_CONNECTION_BASE
    }

    pub fn connection_index(&self) -> Option<u32> {
        (self.to_part >= TO_PART_CONNECTION_BASE).then_some((self.to_part - TO_PART_CONNECTION_BASE) as u32)
    }
}

/// One layer in a page's `<Section N="Layer">`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layer {
    pub id: LayerId,
    pub name: String,
    pub color: Option<u32>,
    pub visible: bool,
    pub print: bool,
    pub active: bool,
    pub lock: bool,
    pub snap: bool,
    pub glue: bool,
}

impl Default for Layer {
    fn default() -> Self {
        Layer {
            id: 0,
            name: "Default".into(),
            color: None,
            visible: true,
            print: true,
            active: true,
            lock: false,
            snap: true,
            glue: true,
        }
    }
}

/// Page-level connector routing and line-jump defaults (`<PageSheet>`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageRouting {
    pub route_style: u8,
    pub route_ext: u8,
    pub line_jump_code: u8,
    pub line_jump_style: u8,
    pub line_jump_factor_x: f64,
    pub line_jump_factor_y: f64,
    pub avenue_size_x: f64,
    pub avenue_size_y: f64,
}

impl Default for PageRouting {
    fn default() -> Self {
        PageRouting {
            route_style: 1, // right-angle / flowchart
            route_ext: 1,   // straight segments
            line_jump_code: 1,
            line_jump_style: 0, // arc
            line_jump_factor_x: 0.667,
            line_jump_factor_y: 0.667,
            avenue_size_x: 0.375,
            avenue_size_y: 0.375,
        }
    }
}

/// Orientation of a persistent page guide or smart alignment guide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum GuideAxis {
    Horizontal = 0,
    Vertical = 1,
}

impl GuideAxis {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Horizontal,
            1 => Self::Vertical,
            _ => return None,
        })
    }
}

/// Persistent page alignment guide in page inches (`Y`-up, `[MS-VSDX]` convention).
///
/// For `GuideAxis::Horizontal`, `pos_in` is the `Y` coordinate; for `GuideAxis::Vertical`,
/// `pos_in` is the `X` coordinate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Guide {
    pub id: u32,
    pub axis: GuideAxis,
    pub pos_in: f64,
}

impl Guide {
    pub fn is_finite(&self) -> bool {
        self.pos_in.is_finite()
    }
}

/// One drawing page (foreground or background).
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub id: PageId,
    pub name: String,
    pub width_in: f64,
    pub height_in: f64,
    pub page_scale: f64,
    pub drawing_scale: f64,
    pub unit: Unit,
    pub is_background: bool,
    pub back_page: Option<PageId>,
    pub auto_expand: bool,
    pub grid_spacing_in: f64,
    pub routing: PageRouting,
    pub layers: Vec<Layer>,
    /// All shapes on this page (both top-level and group children), addressed by `Shape::id`.
    pub shapes: Vec<Shape>,
    /// Top-level shape IDs in paint (z) order.
    pub top_level: Vec<ShapeId>,
    pub connects: Vec<Connect>,
    pub guides: Vec<Guide>,
    pub cells: BTreeMap<String, Cell>,
    pub opaque_sections: Vec<OpaqueSection>,
}

impl Page {
    pub fn new(id: PageId, name: impl Into<String>) -> Self {
        Page {
            id,
            name: name.into(),
            width_in: 11.0,
            height_in: 8.5,
            page_scale: 1.0,
            drawing_scale: 1.0,
            unit: Unit::In,
            is_background: false,
            back_page: None,
            auto_expand: true,
            grid_spacing_in: 0.25,
            routing: PageRouting::default(),
            layers: Vec::new(),
            shapes: Vec::new(),
            top_level: Vec::new(),
            connects: Vec::new(),
            guides: Vec::new(),
            cells: BTreeMap::new(),
            opaque_sections: Vec::new(),
        }
    }

    pub fn shape(&self, id: ShapeId) -> Option<&Shape> {
        if let Ok(pos) = self.shapes.binary_search_by_key(&id, |s| s.id) {
            return self.shapes.get(pos);
        }
        self.shapes.iter().find(|s| s.id == id)
    }

    pub fn shape_mut(&mut self, id: ShapeId) -> Option<&mut Shape> {
        if let Ok(pos) = self.shapes.binary_search_by_key(&id, |s| s.id) {
            return self.shapes.get_mut(pos);
        }
        self.shapes.iter_mut().find(|s| s.id == id)
    }

    pub fn add_shape(&mut self, shape: Shape) -> ShapeId {
        let id = shape.id;
        match self.shapes.binary_search_by_key(&id, |s| s.id) {
            Ok(pos) => self.shapes[pos] = shape,
            Err(pos) => self.shapes.insert(pos, shape),
        }
        if !self.top_level.contains(&id) {
            self.top_level.push(id);
        }
        id
    }

    /// Resolves effective layer flags `(visible, print, snap, glue, lock, color_override)`
    /// obeying Visio's exact multi-layer OR / single-layer color / group-inheritance rules (§5.6).
    pub fn effective_layer_state(&self, layer_members: &[LayerId]) -> (bool, bool, bool, bool, bool, Option<u32>) {
        if layer_members.is_empty() {
            return (true, true, true, true, false, None);
        }
        let mut matched = 0usize;
        let (mut vis, mut prt, mut snp, mut glu, mut lck) = (false, false, false, false, false);
        let mut single_color = None;
        for &lid in layer_members {
            if let Some(l) = self.layers.iter().find(|x| x.id == lid) {
                matched += 1;
                vis |= l.visible;
                prt |= l.print;
                snp |= l.snap;
                glu |= l.glue;
                lck |= l.lock;
                if matched == 1 {
                    single_color = l.color;
                } else {
                    single_color = None;
                }
            }
        }
        if matched == 0 {
            (true, true, true, true, false, None)
        } else {
            (vis, prt, snp, glu, lck, single_color)
        }
    }
}

/// Reusable `StyleSheet` in `visio/document.xml` (3 independent inheritance chains).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StyleSheet {
    pub id: StyleId,
    pub name: String,
    pub line_style: Option<StyleId>,
    pub fill_style: Option<StyleId>,
    pub text_style: Option<StyleId>,
    pub style: ShapeStyle,
    pub cells: BTreeMap<String, Cell>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum MasterType {
    #[default]
    Normal = 0,
    DataGraphic = 1,
    Theme = 2,
}

impl MasterType {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Normal,
            1 => Self::DataGraphic,
            2 => Self::Theme,
            _ => return None,
        })
    }
}

/// Reusable shape `Master` in a document or `.ostencil`/`.vssx` library.
#[derive(Debug, Clone, PartialEq)]
pub struct Master {
    pub id: MasterId,
    pub name: String,
    pub prompt: String,
    pub unique_id: String,
    pub master_type: MasterType,
    pub shapes: Vec<Shape>,
    pub root_shapes: Vec<ShapeId>,
    pub icon_png: Option<Vec<u8>>,
}

impl Master {
    pub fn find_shape(&self, id: ShapeId) -> Option<&Shape> {
        self.shapes.iter().find(|s| s.id == id)
    }

    pub fn root_shape(&self) -> Option<&Shape> {
        let rid = *self.root_shapes.first()?;
        self.find_shape(rid)
    }
}

/// Standalone stencil library (`.ostencil` / `.vssx`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Stencil {
    pub name: String,
    pub theme: Theme,
    pub masters: Vec<Master>,
    pub media: Vec<MediaItem>,
}

/// Deduplicated embedded raster/vector media asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaItem {
    pub id: MediaId,
    pub mime: String,
    pub bytes: Vec<u8>,
    pub natural_w: u32,
    pub natural_h: u32,
}

/// Validated inert OPC part (`.vsdm` `vbaProject.bin`, OLE `visio/embeddings/*`, `visio/data/*`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpaquePart {
    pub path: String,
    pub content_type: String,
    pub data: Vec<u8>,
}

/// Review comment author (`[MS-VSDX]` `<Authors>/<AuthorEntry>`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommentAuthor {
    pub id: u32,
    pub name: String,
    pub initials: String,
}

/// Review comment / annotation anchored to a page coordinate (and optional shape).
#[derive(Debug, Clone, PartialEq)]
pub struct CommentEntry {
    pub id: u32,
    pub page_id: PageId,
    pub shape_id: Option<ShapeId>,
    pub author_id: u32,
    pub x_in: f64,
    pub y_in: f64,
    pub date_iso: String,
    pub text: String,
    pub resolved: bool,
}

/// Top-level Officina Diagram document.
#[derive(Debug, Clone, PartialEq)]
pub struct Diagram {
    pub title: String,
    pub theme: Theme,
    pub palette: Vec<u32>,
    pub face_names: Vec<String>,
    pub style_sheets: Vec<StyleSheet>,
    pub masters: Vec<Master>,
    pub pages: Vec<Page>,
    pub media: Vec<MediaItem>,
    pub opaque_parts: Vec<OpaquePart>,
    pub doc_cells: BTreeMap<String, Cell>,
    pub next_id: u32,
    pub comment_authors: Vec<CommentAuthor>,
    pub comments: Vec<CommentEntry>,
}

impl Default for Diagram {
    fn default() -> Self {
        Self::new()
    }
}

impl Diagram {
    pub fn new() -> Self {
        Diagram {
            title: "Untitled Diagram".into(),
            theme: Theme::default(),
            palette: default_visio_palette(),
            face_names: vec!["IBM Plex Sans".into(), "IBM Plex Mono".into()],
            style_sheets: Vec::new(),
            masters: Vec::new(),
            pages: vec![Page::new(1, "Page-1")],
            media: Vec::new(),
            opaque_parts: Vec::new(),
            doc_cells: BTreeMap::new(),
            next_id: 2,
            comment_authors: Vec::new(),
            comments: Vec::new(),
        }
    }

    pub fn alloc_id(&mut self) -> u32 {
        let id = self.next_id.max(1);
        self.next_id = id.saturating_add(1);
        id
    }

    pub fn page(&self, id: PageId) -> Option<&Page> {
        self.pages.iter().find(|p| p.id == id)
    }

    pub fn page_mut(&mut self, id: PageId) -> Option<&mut Page> {
        self.pages.iter_mut().find(|p| p.id == id)
    }

    pub fn master(&self, id: MasterId) -> Option<&Master> {
        self.masters.iter().find(|m| m.id == id)
    }

    pub fn style_sheet(&self, id: StyleId) -> Option<&StyleSheet> {
        self.style_sheets.iter().find(|s| s.id == id)
    }

    pub fn media(&self, id: MediaId) -> Option<&MediaItem> {
        self.media.iter().find(|m| m.id == id)
    }

    pub fn add_media(&mut self, mime: impl Into<String>, bytes: Vec<u8>, natural_w: u32, natural_h: u32) -> Result<MediaId, &'static str> {
        if bytes.len() > MAX_MEDIA_BYTES {
            return Err("media exceeds MAX_MEDIA_BYTES");
        }
        if self.media.len() >= MAX_MEDIA_ITEMS {
            return Err("media count exceeds MAX_MEDIA_ITEMS");
        }
        let total: usize = self.media.iter().map(|m| m.bytes.len()).sum();
        if total.saturating_add(bytes.len()) > MAX_MEDIA_TOTAL {
            return Err("total media exceeds MAX_MEDIA_TOTAL");
        }
        let id = self.alloc_id();
        self.media.push(MediaItem { id, mime: mime.into(), bytes, natural_w, natural_h });
        Ok(id)
    }
}

/// Validates a normalized internal OPC part path (shared invariant with `officina-convert::opc::path_ok`).
pub fn opc_path_ok(path: &str) -> bool {
    if path.is_empty() || path.len() > MAX_NAME_BYTES || path.starts_with('/') || path.ends_with('/') {
        return false;
    }
    if path.chars().any(|c| c.is_control() || c == '\\') {
        return false;
    }
    path.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Standard Visio 24-entry default colour palette (`0..24`).
pub fn default_visio_palette() -> Vec<u32> {
    vec![
        0x000000, 0xFFFFFF, 0xFF0000, 0x00FF00, 0x0000FF, 0xFFFF00, 0xFF00FF, 0x00FFFF,
        0x800000, 0x008000, 0x000080, 0x808000, 0x800080, 0x008080, 0xC0C0C0, 0xE6E6E6,
        0xCDCDCD, 0xB3B3B3, 0x9A9A9A, 0x808080, 0x666666, 0x4D4D4D, 0x333333, 0x1A1A1A,
    ]
}
