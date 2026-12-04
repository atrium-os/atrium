//! Project Timeline / Milestone Smart Builder (`docs/spec/officina-diagram.md`).
//!
//! Creates a clean horizontal Timeline bar with evenly spaced diamond milestone
//! markers, alternating above/below callout date+title cards, and vertical
//! connector stems. Appending a milestone redistributes all existing and new
//! milestones evenly along the bar in a single atomic, undoable [`DiagramOp`]
//! transaction.

use std::collections::HashMap;

use crate::model::{
    Cell, CharStyle, Color, Connect, Diagram, Fill, GeomRow, GeomSection, HAlign, Line1D, LineCap,
    LineJoin, Page, ParaStyle, PropType, Shape, ShapeId, ShapeProperty, ShapeStyle, ShapeText,
    Stroke, TextRun, TextTransform, VAlign, FROM_PART_BEGIN, FROM_PART_END, MAX_CONNECTS,
    MAX_NAME_BYTES, MAX_SHAPES_PER_PAGE, TO_PART_WHOLE_SHAPE,
};
use crate::ops::DiagramOp;
use crate::routing::{LineRouteExt, RouteStyle};

/// ShapeSheet `User.*` tag storing the timeline element role
/// (`"bar"`, `"milestone"`, `"card"`, or `"stem"`).
pub const CELL_TIMELINE_ROLE: &str = "User.AtriumTimelineRole";

/// ShapeSheet `User.*` tag linking a milestone, card, or stem to its parent bar's [`ShapeId`].
pub const CELL_TIMELINE_BAR: &str = "User.AtriumTimelineBar";

/// ShapeSheet `User.*` tag storing the milestone's human-readable date label.
pub const CELL_TIMELINE_DATE: &str = "User.AtriumTimelineDate";

/// Internal link from a stem or card to its milestone marker [`ShapeId`].
const CELL_TIMELINE_MILESTONE: &str = "User.AtriumTimelineMilestone";

/// Hard ceiling on milestones attached to a single timeline bar.
pub const MAX_TIMELINE_MILESTONES: usize = 32;

const ROLE_BAR: &str = "bar";
const ROLE_MILESTONE: &str = "milestone";
const ROLE_CARD: &str = "card";
const ROLE_STEM: &str = "stem";

const BAR_HEIGHT_IN: f64 = 0.28;
const DIAMOND_SIZE_IN: f64 = 0.30;
const CARD_HEIGHT_IN: f64 = 0.78;
const DEFAULT_STEM_LEN_IN: f64 = 0.62;
const STAGGER_STEM_LEN_IN: f64 = 1.48;
const PAGE_MARGIN_IN: f64 = 0.35;

/// Accent palette cycled across milestones `(stroke/diamond RGB, tint fill RGB, date text RGB)`.
const MILESTONE_PALETTE: [((u8, u8, u8), (u8, u8, u8), (u8, u8, u8)); 6] = [
    ((0x25, 0x63, 0xEB), (0xEF, 0xF6, 0xFF), (0x1D, 0x4E, 0xD8)), // blue
    ((0x05, 0x96, 0x69), (0xEC, 0xFD, 0xF5), (0x04, 0x78, 0x57)), // emerald
    ((0xD9, 0x77, 0x06), (0xFF, 0xFB, 0xEB), (0xB4, 0x53, 0x09)), // amber
    ((0x7C, 0x3A, 0xED), (0xF5, 0xF3, 0xFF), (0x6D, 0x28, 0xD9)), // violet
    ((0x08, 0x91, 0xB2), (0xEC, 0xFE, 0xFF), (0x0E, 0x74, 0x90)), // cyan
    ((0xE1, 0x1D, 0x48), (0xFF, 0xF1, 0xF2), (0xBE, 0x12, 0x3C)), // rose
];

/// Returns `true` iff `shape` is part of a Project Timeline (`"bar"`, `"milestone"`,
/// `"card"`, or `"stem"`).
pub fn is_timeline_shape(shape: &Shape) -> bool {
    matches!(
        timeline_role(shape),
        Some(ROLE_BAR | ROLE_MILESTONE | ROLE_CARD | ROLE_STEM)
    )
}

/// Resolves the owning Timeline bar [`ShapeId`] for any Timeline shape on `page`
/// (the bar itself, a diamond milestone marker, a callout card, or a vertical stem).
pub fn find_timeline_bar_for_shape(page: &Page, shape_id: ShapeId) -> Option<ShapeId> {
    let shape = page.shape(shape_id)?;
    match timeline_role(shape)? {
        ROLE_BAR => Some(shape_id),
        ROLE_MILESTONE | ROLE_CARD | ROLE_STEM => {
            let bar_id = parse_id_cell(shape, CELL_TIMELINE_BAR)?;
            let bar = page.shape(bar_id)?;
            if timeline_role(bar) == Some(ROLE_BAR) {
                Some(bar_id)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn timeline_role(shape: &Shape) -> Option<&str> {
    shape
        .cells
        .get(CELL_TIMELINE_ROLE)
        .and_then(|c| c.val.as_str())
        .map(str::trim)
}

fn parse_id_cell(shape: &Shape, cell_name: &str) -> Option<ShapeId> {
    let cell = shape.cells.get(cell_name)?;
    if let Some(s) = cell.val.as_str() {
        return s.trim().parse::<ShapeId>().ok();
    }
    if let Some(v) = cell.val.as_f64() {
        if v >= 1.0 && v <= (u32::MAX as f64) && v.fract() == 0.0 {
            return Some(v as u32);
        }
    }
    None
}

fn validate_text(s: &str, kind: &str) -> Result<String, String> {
    if s.len() > MAX_NAME_BYTES {
        return Err(format!(
            "{kind} exceeds MAX_NAME_BYTES ({} > {MAX_NAME_BYTES})",
            s.len()
        ));
    }
    if s.chars().any(|c| c.is_control() && c != '\n') {
        return Err(format!("{kind} contains unsupported control characters"));
    }
    Ok(s.trim().to_string())
}

fn safe_page_dims(page: &Page) -> (f64, f64) {
    let w = if page.width_in.is_finite() && page.width_in > 0.5 {
        page.width_in.min(1_000.0)
    } else {
        11.0
    };
    let h = if page.height_in.is_finite() && page.height_in > 0.5 {
        page.height_in.min(1_000.0)
    } else {
        8.5
    };
    (w, h)
}

struct IdAlloc {
    next_id: u32,
}

impl IdAlloc {
    fn new(doc: &Diagram, page: &Page) -> Self {
        let max_existing = page.shapes.iter().map(|s| s.id).max().unwrap_or(0);
        let start = doc.next_id.max(max_existing.saturating_add(1)).max(1);
        IdAlloc { next_id: start }
    }

    fn alloc(&mut self) -> Result<ShapeId, String> {
        let id = self.next_id;
        let next = id
            .checked_add(1)
            .ok_or_else(|| "diagram shape ID space exhausted".to_string())?;
        self.next_id = next;
        Ok(id)
    }
}

fn rounded_rect_rows(w: f64, h: f64, radius_frac_h: f64) -> Vec<GeomRow> {
    let ry = radius_frac_h.clamp(0.05, 0.49);
    let rx = if w > 1e-6 && h > 1e-6 {
        (ry * h / w).clamp(0.02, 0.49)
    } else {
        0.12
    };
    let k = 0.552_284_749_830_793_6;
    let kx = rx * k;
    let ky = ry * k;
    vec![
        GeomRow::RelMoveTo { x: rx, y: 0.0 },
        GeomRow::RelLineTo { x: 1.0 - rx, y: 0.0 },
        GeomRow::RelCubBezTo {
            x: 1.0,
            y: ry,
            a: 1.0 - rx + kx,
            b: 0.0,
            c: 1.0,
            d: ry - ky,
        },
        GeomRow::RelLineTo { x: 1.0, y: 1.0 - ry },
        GeomRow::RelCubBezTo {
            x: 1.0 - rx,
            y: 1.0,
            a: 1.0,
            b: 1.0 - ry + ky,
            c: 1.0 - rx + kx,
            d: 1.0,
        },
        GeomRow::RelLineTo { x: rx, y: 1.0 },
        GeomRow::RelCubBezTo {
            x: 0.0,
            y: 1.0 - ry,
            a: rx - kx,
            b: 1.0,
            c: 0.0,
            d: 1.0 - ry + ky,
        },
        GeomRow::RelLineTo { x: 0.0, y: ry },
        GeomRow::RelCubBezTo {
            x: rx,
            y: 0.0,
            a: 0.0,
            b: ry - ky,
            c: rx - kx,
            d: 0.0,
        },
    ]
}

fn diamond_rows() -> Vec<GeomRow> {
    vec![
        GeomRow::RelMoveTo { x: 0.5, y: 1.0 },
        GeomRow::RelLineTo { x: 1.0, y: 0.5 },
        GeomRow::RelLineTo { x: 0.5, y: 0.0 },
        GeomRow::RelLineTo { x: 0.0, y: 0.5 },
        GeomRow::RelLineTo { x: 0.5, y: 1.0 },
    ]
}

#[derive(Debug, Clone, Copy)]
struct MilestoneSlot {
    mx: f64,
    bar_y: f64,
    diamond_size: f64,
    card_cx: f64,
    card_cy: f64,
    card_w: f64,
    card_h: f64,
    stem_y0: f64,
    stem_y1: f64,
}

fn compute_slots(
    bar_x0: f64,
    bar_w: f64,
    bar_y_center: f64,
    count: usize,
    page_w: f64,
    page_h: f64,
) -> Vec<MilestoneSlot> {
    if count == 0 {
        return Vec::new();
    }
    let margin_x = PAGE_MARGIN_IN.min(page_w * 0.06);
    let margin_y = PAGE_MARGIN_IN.min(page_h * 0.06);
    let diamond_size = DIAMOND_SIZE_IN.min(bar_w * 0.15).min(page_h * 0.08).max(0.14);
    let inset = (bar_w * 0.09).clamp(0.45, 0.95).min(bar_w * 0.35);
    let span_x = (bar_w - 2.0 * inset).max(0.0);
    let step_x = if count > 1 {
        span_x / ((count - 1) as f64)
    } else {
        span_x
    };

    // Determine card sizing & optional two-tier stem staggering when many milestones are packed.
    let same_side_gap = if count <= 2 { bar_w * 0.45 } else { 2.0 * step_x };
    let stagger = count > 6 && same_side_gap < 1.35;
    let card_w = if stagger {
        (same_side_gap * 1.65).clamp(0.75, 1.55)
    } else {
        (same_side_gap - 0.16).clamp(0.85, 1.95)
    }
    .min((page_w - 2.0 * margin_x).max(0.5));
    let card_h = CARD_HEIGHT_IN.min((page_h * 0.16).max(0.45));

    let avail_above = (page_h - margin_y - (bar_y_center + diamond_size * 0.5) - card_h).max(0.18);
    let avail_below = ((bar_y_center - diamond_size * 0.5) - margin_y - card_h).max(0.18);
    let base_stem = DEFAULT_STEM_LEN_IN.min(avail_above).min(avail_below).max(0.18);
    let tall_stem = STAGGER_STEM_LEN_IN
        .min(avail_above)
        .min(avail_below)
        .max(base_stem);

    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let mx = if count == 1 {
            bar_x0 + bar_w * 0.5
        } else {
            bar_x0 + inset + (i as f64) * step_x
        };
        let mx = mx.clamp(margin_x + diamond_size * 0.5, (page_w - margin_x - diamond_size * 0.5).max(margin_x + diamond_size * 0.5));
        let above = i % 2 == 0;
        let side_rank = i / 2;
        let stem_len = if stagger && side_rank % 2 == 1 {
            tall_stem
        } else {
            base_stem
        };

        let min_cx = margin_x + card_w * 0.5;
        let max_cx = page_w - margin_x - card_w * 0.5;
        let card_cx = if min_cx <= max_cx {
            mx.clamp(min_cx, max_cx)
        } else {
            page_w * 0.5
        };

        let (stem_y0, raw_card_cy) = if above {
            let y0 = bar_y_center + diamond_size * 0.5;
            let y1 = y0 + stem_len;
            (y0, y1 + card_h * 0.5)
        } else {
            let y0 = bar_y_center - diamond_size * 0.5;
            let y1 = y0 - stem_len;
            (y0, y1 - card_h * 0.5)
        };

        let min_cy = margin_y + card_h * 0.5;
        let max_cy = page_h - margin_y - card_h * 0.5;
        let card_cy = if min_cy <= max_cy {
            raw_card_cy.clamp(min_cy, max_cy)
        } else {
            page_h * 0.5
        };
        let clamped_stem_y1 = if above {
            (card_cy - card_h * 0.5).max(stem_y0)
        } else {
            (card_cy + card_h * 0.5).min(stem_y0)
        };

        out.push(MilestoneSlot {
            mx,
            bar_y: bar_y_center,
            diamond_size,
            card_cx,
            card_cy,
            card_w,
            card_h,
            stem_y0,
            stem_y1: clamped_stem_y1,
        });
    }
    out
}

fn build_bar_shape(
    id: ShapeId,
    title: &str,
    bar_x0: f64,
    bar_y0: f64,
    bar_w: f64,
    bar_h: f64,
    page_h: f64,
) -> Shape {
    let mut bar = Shape::new_rect(id, bar_x0, bar_y0, bar_w, bar_h);
    bar.name = if title.is_empty() {
        format!("Timeline.Bar.{id}")
    } else {
        title.to_string()
    };
    bar.geoms = vec![GeomSection {
        ix: 0,
        rows: rounded_rect_rows(bar_w, bar_h, 0.49),
        ..Default::default()
    }];
    bar.style = ShapeStyle {
        fill: Some(Fill::Solid(Color::rgb(0x1E, 0x29, 0x3B))),
        stroke: Some(Stroke {
            color: Some(Color::rgb(0x0F, 0x17, 0x2A)),
            width_pt: 1.0,
            ..Default::default()
        }),
        v_align: Some(VAlign::Middle),
        ..Default::default()
    };
    let title_local_y = (page_h - bar_y0 - 0.50).clamp(bar_h + 0.35, 3.65);
    bar.text = ShapeText {
        runs: vec![TextRun {
            text: title.to_string(),
            char_ix: 0,
            para_ix: 0,
            field_ix: None,
        }],
        char_styles: vec![CharStyle {
            ix: 0,
            size_pt: 12.5,
            color: Color::rgb(0x0F, 0x17, 0x2A),
            bold: true,
            ..Default::default()
        }],
        para_styles: vec![ParaStyle {
            ix: 0,
            align: HAlign::Center,
            ..Default::default()
        }],
        xform: Some(TextTransform {
            pin_x: bar_w * 0.5,
            pin_y: title_local_y,
            loc_pin_x: bar_w * 0.5,
            loc_pin_y: 0.22,
            width: bar_w,
            height: 0.44,
            angle: 0.0,
        }),
        ..Default::default()
    };
    bar.cells.insert(CELL_TIMELINE_ROLE.into(), Cell::str(ROLE_BAR));
    bar
}

fn build_milestone_marker(
    id: ShapeId,
    bar_id: ShapeId,
    date_label: &str,
    slot: MilestoneSlot,
    palette_idx: usize,
) -> Shape {
    let (accent, _, _) = MILESTONE_PALETTE[palette_idx % MILESTONE_PALETTE.len()];
    let d = slot.diamond_size;
    let mut marker = Shape::new_rect(id, slot.mx - d * 0.5, slot.bar_y - d * 0.5, d, d);
    marker.name = format!("Timeline.Milestone.{id}");
    marker.geoms = vec![GeomSection {
        ix: 0,
        rows: diamond_rows(),
        ..Default::default()
    }];
    marker.style = ShapeStyle {
        fill: Some(Fill::Solid(Color::rgb(accent.0, accent.1, accent.2))),
        stroke: Some(Stroke {
            color: Some(Color::rgb(0xFF, 0xFF, 0xFF)),
            width_pt: 1.6,
            ..Default::default()
        }),
        ..Default::default()
    };
    marker
        .cells
        .insert(CELL_TIMELINE_ROLE.into(), Cell::str(ROLE_MILESTONE));
    marker
        .cells
        .insert(CELL_TIMELINE_BAR.into(), Cell::str(bar_id.to_string()));
    marker
        .cells
        .insert(CELL_TIMELINE_DATE.into(), Cell::str(date_label));
    marker
}

fn build_stem_shape(
    id: ShapeId,
    bar_id: ShapeId,
    milestone_id: ShapeId,
    date_label: &str,
    slot: MilestoneSlot,
    palette_idx: usize,
) -> Shape {
    let (accent, _, _) = MILESTONE_PALETTE[palette_idx % MILESTONE_PALETTE.len()];
    let mut stem = Shape::new_connector(id, slot.mx, slot.stem_y0, slot.mx, slot.stem_y1);
    stem.name = format!("Timeline.Stem.{id}");
    stem.style = ShapeStyle {
        fill: Some(Fill::None),
        stroke: Some(Stroke {
            color: Some(Color::rgb(accent.0, accent.1, accent.2)),
            width_pt: 1.4,
            cap: LineCap::Round,
            join: LineJoin::Round,
            begin_arrow: 0,
            end_arrow: 0,
            ..Default::default()
        }),
        ..Default::default()
    };
    apply_stem_slot(&mut stem, slot);
    stem.cells.insert(CELL_TIMELINE_ROLE.into(), Cell::str(ROLE_STEM));
    stem.cells
        .insert(CELL_TIMELINE_BAR.into(), Cell::str(bar_id.to_string()));
    stem.cells
        .insert(CELL_TIMELINE_DATE.into(), Cell::str(date_label));
    stem.cells.insert(
        CELL_TIMELINE_MILESTONE.into(),
        Cell::str(milestone_id.to_string()),
    );
    stem
}

fn apply_stem_slot(stem: &mut Shape, slot: MilestoneSlot) {
    let x0 = slot.mx;
    let y0 = slot.stem_y0;
    let x1 = slot.card_cx;
    let y1 = slot.stem_y1;
    let dx = x1 - x0;
    let dy = y1 - y0;

    stem.is_1d = true;
    stem.xform.pin_x = x0;
    stem.xform.pin_y = y0;
    stem.xform.loc_pin_x = 0.0;
    stem.xform.loc_pin_y = 0.0;
    stem.xform.width = 1.0;
    stem.xform.height = 1.0;
    stem.xform.angle = 0.0;
    stem.xform.flip_x = false;
    stem.xform.flip_y = false;
    stem.line_1d = Some(Line1D {
        begin_x: x0,
        begin_y: y0,
        end_x: x1,
        end_y: y1,
        obj_type: 2,
        route_style: RouteStyle::Straight as u8,
        route_ext: LineRouteExt::Straight as u8,
        ..Default::default()
    });
    stem.geoms = vec![GeomSection {
        ix: 0,
        no_fill: true,
        rows: vec![
            GeomRow::MoveTo { x: 0.0, y: 0.0 },
            GeomRow::LineTo { x: dx, y: dy },
        ],
        ..Default::default()
    }];
}

fn build_callout_card(
    id: ShapeId,
    bar_id: ShapeId,
    milestone_id: ShapeId,
    date_label: &str,
    title: &str,
    slot: MilestoneSlot,
    palette_idx: usize,
) -> Shape {
    let (accent, tint, date_col) = MILESTONE_PALETTE[palette_idx % MILESTONE_PALETTE.len()];
    let mut card = Shape::new_rect(
        id,
        slot.card_cx - slot.card_w * 0.5,
        slot.card_cy - slot.card_h * 0.5,
        slot.card_w,
        slot.card_h,
    );
    card.name = if title.is_empty() {
        format!("Timeline.Card.{id}")
    } else {
        title.to_string()
    };
    card.geoms = vec![GeomSection {
        ix: 0,
        rows: rounded_rect_rows(slot.card_w, slot.card_h, 0.16),
        ..Default::default()
    }];
    card.style = ShapeStyle {
        fill: Some(Fill::Solid(Color::rgb(tint.0, tint.1, tint.2))),
        stroke: Some(Stroke {
            color: Some(Color::rgb(accent.0, accent.1, accent.2)),
            width_pt: 1.25,
            ..Default::default()
        }),
        v_align: Some(VAlign::Middle),
        text_margin_in: Some([0.08, 0.05, 0.08, 0.05]),
        ..Default::default()
    };

    let mut runs = Vec::new();
    if !date_label.is_empty() {
        runs.push(TextRun {
            text: if title.is_empty() {
                date_label.to_string()
            } else {
                format!("{date_label}\n")
            },
            char_ix: 0,
            para_ix: 0,
            field_ix: None,
        });
    }
    if !title.is_empty() {
        runs.push(TextRun {
            text: title.to_string(),
            char_ix: 1,
            para_ix: 0,
            field_ix: None,
        });
    }
    card.text = ShapeText {
        runs,
        char_styles: vec![
            CharStyle {
                ix: 0,
                size_pt: 7.8,
                color: Color::rgb(date_col.0, date_col.1, date_col.2),
                bold: true,
                ..Default::default()
            },
            CharStyle {
                ix: 1,
                size_pt: 8.4,
                color: Color::rgb(0x0F, 0x17, 0x2A),
                bold: false,
                ..Default::default()
            },
        ],
        para_styles: vec![ParaStyle {
            ix: 0,
            align: HAlign::Center,
            ..Default::default()
        }],
        ..Default::default()
    };

    card.properties.push(ShapeProperty {
        name: "Date".into(),
        label: "Date".into(),
        prop_type: PropType::String,
        value: date_label.to_string(),
        ..Default::default()
    });
    card.properties.push(ShapeProperty {
        name: "Milestone".into(),
        label: "Milestone".into(),
        prop_type: PropType::String,
        value: title.to_string(),
        ..Default::default()
    });

    card.cells.insert(CELL_TIMELINE_ROLE.into(), Cell::str(ROLE_CARD));
    card.cells
        .insert(CELL_TIMELINE_BAR.into(), Cell::str(bar_id.to_string()));
    card.cells
        .insert(CELL_TIMELINE_DATE.into(), Cell::str(date_label));
    card.cells.insert(
        CELL_TIMELINE_MILESTONE.into(),
        Cell::str(milestone_id.to_string()),
    );
    card
}

fn stem_connects(stem_id: ShapeId, milestone_id: ShapeId, card_id: ShapeId) -> [Connect; 2] {
    [
        Connect {
            from_sheet: stem_id,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: milestone_id,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        },
        Connect {
            from_sheet: stem_id,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: card_id,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        },
    ]
}

/// Creates a horizontal Project Timeline bar with evenly spaced diamond milestone markers,
/// alternating above/below date+title callout cards, and vertical connector stems in one
/// atomic, undoable [`DiagramOp`] transaction.
///
/// Returns `(bar_shape_id, ops)`.
pub fn create_timeline_ops(
    doc: &Diagram,
    page_idx: usize,
    title: &str,
    milestones: &[(&str, &str)],
) -> Result<(ShapeId, Vec<DiagramOp>), String> {
    let page = doc
        .pages
        .get(page_idx)
        .ok_or_else(|| format!("page index {page_idx} out of range"))?;

    if milestones.len() > MAX_TIMELINE_MILESTONES {
        return Err(format!(
            "milestone count {} exceeds MAX_TIMELINE_MILESTONES ({MAX_TIMELINE_MILESTONES})",
            milestones.len()
        ));
    }

    let clean_title = validate_text(title, "timeline title")?;
    let bar_title = if clean_title.is_empty() {
        "Project Timeline".to_string()
    } else {
        clean_title
    };

    let mut clean_milestones: Vec<(String, String)> = Vec::with_capacity(milestones.len());
    for &(date_raw, mtitle_raw) in milestones {
        let d = validate_text(date_raw, "milestone date")?;
        let t = validate_text(mtitle_raw, "milestone title")?;
        clean_milestones.push((d, t));
    }

    let needed_shapes = 1usize.saturating_add(clean_milestones.len().saturating_mul(3));
    let needed_connects = clean_milestones.len().saturating_mul(2);
    if page.shapes.len().saturating_add(needed_shapes) > MAX_SHAPES_PER_PAGE {
        return Err("creating timeline would exceed MAX_SHAPES_PER_PAGE".into());
    }
    if page.connects.len().saturating_add(needed_connects) > MAX_CONNECTS {
        return Err("creating timeline would exceed MAX_CONNECTS".into());
    }

    let (page_w, page_h) = safe_page_dims(page);
    let margin_x = (0.75_f64).min(page_w * 0.08);
    let bar_w = (page_w - 2.0 * margin_x).max(2.0_f64.min(page_w * 0.85));
    let bar_h = BAR_HEIGHT_IN.min(page_h * 0.08).max(0.14);
    let bar_x0 = (page_w - bar_w) * 0.5;
    let bar_y_center = page_h * 0.5;
    let bar_y0 = bar_y_center - bar_h * 0.5;

    let mut alloc = IdAlloc::new(doc, page);
    let bar_id = alloc.alloc()?;
    let bar = build_bar_shape(bar_id, &bar_title, bar_x0, bar_y0, bar_w, bar_h, page_h);

    let slots = compute_slots(bar_x0, bar_w, bar_y_center, clean_milestones.len(), page_w, page_h);

    let page_id = page.id;
    let mut z_cursor = page.top_level.len();
    let mut connect_idx = page.connects.len();
    let mut ops: Vec<DiagramOp> = Vec::with_capacity(needed_shapes + needed_connects + 1);

    // 1. Insert the horizontal timeline bar underneath markers & stems.
    ops.push(DiagramOp::InsertShape {
        page_id,
        shape: Box::new(bar),
        parent: None,
        z_index: z_cursor,
    });
    z_cursor += 1;

    // 2. Build milestone triples: stem (under), diamond marker (on bar), callout card (above/below).
    let mut pending_connects: Vec<Connect> = Vec::with_capacity(needed_connects);
    for (idx, ((date_label, mtitle), &slot)) in clean_milestones.iter().zip(slots.iter()).enumerate()
    {
        let marker_id = alloc.alloc()?;
        let stem_id = alloc.alloc()?;
        let card_id = alloc.alloc()?;

        let stem = build_stem_shape(stem_id, bar_id, marker_id, date_label, slot, idx);
        let marker = build_milestone_marker(marker_id, bar_id, date_label, slot, idx);
        let card = build_callout_card(card_id, bar_id, marker_id, date_label, mtitle, slot, idx);

        for s in [stem, marker, card] {
            ops.push(DiagramOp::InsertShape {
                page_id,
                shape: Box::new(s),
                parent: None,
                z_index: z_cursor,
            });
            z_cursor += 1;
        }
        pending_connects.extend(stem_connects(stem_id, marker_id, card_id));
    }

    for connect in pending_connects {
        ops.push(DiagramOp::InsertConnect {
            page_id,
            index: connect_idx,
            connect,
        });
        connect_idx += 1;
    }

    ops.push(DiagramOp::SetNextId {
        next_id: alloc.next_id,
    });
    Ok((bar_id, ops))
}

/// Appends a milestone to `bar_id` on `doc.pages[page_idx]` and evenly redistributes all
/// existing and new milestone diamond markers, vertical stems, and alternating above/below
/// callout cards along the bar in one atomic, undoable transaction.
///
/// Returns `(new_milestone_marker_id, ops)`.
pub fn add_timeline_milestone_ops(
    doc: &Diagram,
    page_idx: usize,
    bar_id: ShapeId,
    date_label: &str,
    title: &str,
) -> Result<(ShapeId, Vec<DiagramOp>), String> {
    let page = doc
        .pages
        .get(page_idx)
        .ok_or_else(|| format!("page index {page_idx} out of range"))?;
    let bar = page
        .shape(bar_id)
        .ok_or_else(|| format!("timeline bar {bar_id} not found on page {page_idx}"))?;
    if timeline_role(bar) != Some(ROLE_BAR) {
        return Err(format!("shape {bar_id} is not a timeline bar"));
    }

    let clean_date = validate_text(date_label, "milestone date")?;
    let clean_title = validate_text(title, "milestone title")?;

    // Gather existing milestones belonging to `bar_id`, sorted left-to-right then by ShapeId.
    let mut existing_milestones: Vec<ShapeId> = page
        .shapes
        .iter()
        .filter(|s| {
            timeline_role(s) == Some(ROLE_MILESTONE)
                && parse_id_cell(s, CELL_TIMELINE_BAR) == Some(bar_id)
        })
        .map(|s| s.id)
        .collect();
    existing_milestones.sort_by(|&a, &b| {
        let xa = page
            .shape(a)
            .map(|s| s.xform.pin_x)
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        let xb = page
            .shape(b)
            .map(|s| s.xform.pin_x)
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        xa.total_cmp(&xb).then_with(|| a.cmp(&b))
    });

    if existing_milestones.len() >= MAX_TIMELINE_MILESTONES {
        return Err(format!(
            "timeline already at MAX_TIMELINE_MILESTONES ({MAX_TIMELINE_MILESTONES})"
        ));
    }
    if page.shapes.len().saturating_add(3) > MAX_SHAPES_PER_PAGE {
        return Err("adding timeline milestone would exceed MAX_SHAPES_PER_PAGE".into());
    }
    if page.connects.len().saturating_add(2) > MAX_CONNECTS {
        return Err("adding timeline milestone would exceed MAX_CONNECTS".into());
    }

    // Index existing stems and cards by their owning milestone ShapeId.
    let mut stem_by_milestone: HashMap<ShapeId, ShapeId> = HashMap::new();
    let mut card_by_milestone: HashMap<ShapeId, ShapeId> = HashMap::new();
    for s in &page.shapes {
        if parse_id_cell(s, CELL_TIMELINE_BAR) != Some(bar_id) {
            continue;
        }
        match timeline_role(s) {
            Some(ROLE_STEM) => {
                if let Some(mid) = parse_id_cell(s, CELL_TIMELINE_MILESTONE) {
                    stem_by_milestone.entry(mid).or_insert(s.id);
                }
            }
            Some(ROLE_CARD) => {
                if let Some(mid) = parse_id_cell(s, CELL_TIMELINE_MILESTONE) {
                    card_by_milestone.entry(mid).or_insert(s.id);
                }
            }
            _ => {}
        }
    }

    let (page_w, page_h) = safe_page_dims(page);
    let bar_w = if bar.xform.width.is_finite() && bar.xform.width > 0.5 {
        bar.xform.width.clamp(1.0, page_w)
    } else {
        (page_w - 1.5).max(2.0)
    };
    let bar_h = if bar.xform.height.is_finite() && bar.xform.height > 0.05 {
        bar.xform.height.clamp(0.14, (page_h * 0.25).max(0.14))
    } else {
        BAR_HEIGHT_IN.min(page_h * 0.08).max(0.14)
    };
    let bar_cx = if bar.xform.pin_x.is_finite() {
        bar.xform.pin_x
    } else {
        page_w * 0.5
    };
    let margin_y = PAGE_MARGIN_IN.min(page_h * 0.08);
    let min_cy = margin_y + bar_h * 0.5;
    let max_cy = page_h - margin_y - bar_h * 0.5;
    let bar_cy = if bar.xform.pin_y.is_finite() && min_cy <= max_cy {
        bar.xform.pin_y.clamp(min_cy, max_cy)
    } else {
        page_h * 0.5
    };
    let bar_x0 = (bar_cx - bar_w * 0.5).clamp(0.1, (page_w - bar_w).max(0.1));

    let total_count = existing_milestones.len() + 1;
    let slots = compute_slots(bar_x0, bar_w, bar_cy, total_count, page_w, page_h);

    let mut alloc = IdAlloc::new(doc, page);
    let new_marker_id = alloc.alloc()?;
    let new_stem_id = alloc.alloc()?;
    let new_card_id = alloc.alloc()?;

    let page_id = page.id;
    let mut ops: Vec<DiagramOp> = Vec::with_capacity(total_count * 3 + 3);

    // 1. Redistribute all existing milestones, stems, and cards into slots `0..existing.len()`.
    for (idx, &mid) in existing_milestones.iter().enumerate() {
        let Some(&slot) = slots.get(idx) else {
            continue;
        };
        if let Some(orig_marker) = page.shape(mid) {
            let mut next_xf = orig_marker.xform;
            next_xf.pin_x = slot.mx;
            next_xf.pin_y = slot.bar_y;
            next_xf.width = slot.diamond_size;
            next_xf.height = slot.diamond_size;
            next_xf.loc_pin_x = slot.diamond_size * 0.5;
            next_xf.loc_pin_y = slot.diamond_size * 0.5;
            if !next_xf.angle.is_finite() {
                next_xf.angle = 0.0;
            }
            if !orig_marker.xform.is_finite() || next_xf != orig_marker.xform {
                ops.push(DiagramOp::SetShapeXform {
                    page_id,
                    shape_id: mid,
                    xform: next_xf,
                });
            }
        }
        if let Some(&cid) = card_by_milestone.get(&mid) {
            if let Some(orig_card) = page.shape(cid) {
                let mut next_xf = orig_card.xform;
                next_xf.pin_x = slot.card_cx;
                next_xf.pin_y = slot.card_cy;
                next_xf.width = slot.card_w;
                next_xf.height = slot.card_h;
                next_xf.loc_pin_x = slot.card_w * 0.5;
                next_xf.loc_pin_y = slot.card_h * 0.5;
                if !next_xf.angle.is_finite() {
                    next_xf.angle = 0.0;
                }
                if !orig_card.xform.is_finite() || next_xf != orig_card.xform {
                    ops.push(DiagramOp::SetShapeXform {
                        page_id,
                        shape_id: cid,
                        xform: next_xf,
                    });
                }
            }
        }
        if let Some(&sid) = stem_by_milestone.get(&mid) {
            if let Some(orig_stem) = page.shape(sid) {
                let mut updated = orig_stem.clone();
                apply_stem_slot(&mut updated, slot);
                if updated != *orig_stem {
                    ops.push(DiagramOp::SetShape {
                        page_id,
                        shape: Box::new(updated),
                    });
                }
            }
        }
    }

    // 2. Insert the new milestone triple at slot `existing_milestones.len()`.
    let new_idx = existing_milestones.len();
    let new_slot = slots
        .get(new_idx)
        .copied()
        .ok_or_else(|| "internal error: missing slot for new milestone".to_string())?;
    let stem = build_stem_shape(
        new_stem_id,
        bar_id,
        new_marker_id,
        &clean_date,
        new_slot,
        new_idx,
    );
    let marker = build_milestone_marker(new_marker_id, bar_id, &clean_date, new_slot, new_idx);
    let card = build_callout_card(
        new_card_id,
        bar_id,
        new_marker_id,
        &clean_date,
        &clean_title,
        new_slot,
        new_idx,
    );

    let mut z_cursor = page.top_level.len();
    for s in [stem, marker, card] {
        ops.push(DiagramOp::InsertShape {
            page_id,
            shape: Box::new(s),
            parent: None,
            z_index: z_cursor,
        });
        z_cursor += 1;
    }

    let base_conn = page.connects.len();
    for (i, connect) in stem_connects(new_stem_id, new_marker_id, new_card_id)
        .into_iter()
        .enumerate()
    {
        ops.push(DiagramOp::InsertConnect {
            page_id,
            index: base_conn + i,
            connect,
        });
    }

    ops.push(DiagramOp::SetNextId {
        next_id: alloc.next_id,
    });
    Ok((new_marker_id, ops))
}
