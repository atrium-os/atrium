//! Auto-generated Visio Legend Cards and Bill-of-Materials (BOM) Summary Tables
//! (`docs/spec/officina-diagram.md`).
//!
//! Both generators inspect foreground 2D shapes on a page (excluding connectors,
//! containers, callouts, dimension lines, guides, and existing legend/BOM groups)
//! and emit a single atomic, undoable [`DiagramOp`] transaction placing a crisp
//! native vector [`ShapeKind::Group`] neatly inside page bounds.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use crate::containers::{select_icon_for_value, DataGraphicIcon, CELL_STRUCTURE_TYPE};
use crate::dimension::CELL_DIM_KIND;
use crate::model::{
    rgb, Cell, CellVal, CharStyle, Color, DashPattern, DataGraphicRule, Diagram, Fill, GeomSection,
    HAlign, Page, ParaStyle, PropType, Rgba, Shape, ShapeId, ShapeKind, ShapeStyle, ShapeText,
    Stroke, StructureKind, TextRun, VAlign, MAX_NAME_BYTES, MAX_PROPS_PER_SHAPE,
    MAX_SHAPES_PER_PAGE,
};
use crate::ops::DiagramOp;
use crate::routing::shape_page_aabb;
use crate::shapesheet::{resolve_shape_fields, resolve_style};

/// Hard ceiling on visual categories listed in an auto-generated Legend Card.
pub const MAX_LEGEND_ITEMS: usize = 32;

/// Hard ceiling on aggregated component rows in an auto-generated BOM Summary Table.
pub const MAX_BOM_ROWS: usize = 64;

/// ShapeSheet `User.*` tag marking an auto-generated Legend Card group (`"1"`).
pub const CELL_LEGEND_TAG: &str = "User.AtriumLegend";

/// ShapeSheet `User.*` tag marking an auto-generated BOM Summary Table group (`"1"`).
pub const CELL_BOM_TAG: &str = "User.AtriumBom";

/// Maximum `ShapeProperty` columns included alongside `Component` and `Qty` in a BOM table.
const MAX_BOM_PROP_COLS: usize = 4;
/// Coordinate magnitude bound matching the diagram engine.
const MAX_COORD_IN: f64 = 1e9;
/// Upper bound on numeric values summed in BOM columns to avoid overflow.
const MAX_BOM_NUMERIC_VAL: f64 = 1e12;
/// Maximum rules scanned per shape Data Graphic.
const MAX_DG_RULES: usize = 32;
/// Maximum color rules scanned per `ColorByValue`.
const MAX_COLOR_RULES: usize = 64;

/// Priority order for deterministic BOM `ShapeProperty` column selection & ordering.
const BOM_PRIORITY_PROPS: &[&str] = &[
    "tier",
    "owner",
    "status",
    "category",
    "sku",
    "vendor",
    "region",
    "version",
    "cost",
    "price",
    "budget",
];

// ── Auto-Generated Legend Card ───────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum LegendGroupKey {
    DataGraphic {
        label_lower: String,
        fill_rgba: Option<Rgba>,
    },
    Layer {
        name_lower: String,
    },
    Style {
        fill_rgba: Option<Rgba>,
        stroke_rgba: Option<Rgba>,
        dash_tag: u8,
    },
}

struct LegendBucket {
    label: String,
    fill_rgba: Option<Rgba>,
    stroke_rgba: Option<Rgba>,
    dash: DashPattern,
    count: usize,
    master_names: BTreeSet<String>,
    semantic_prop_vals: BTreeMap<String, BTreeSet<String>>,
}

struct LegendItem {
    label: String,
    fill_rgba: Option<Rgba>,
    stroke_rgba: Option<Rgba>,
    dash: DashPattern,
    count: usize,
}

/// Scans foreground 2D shapes on `doc.pages[page_idx]` and builds an atomic,
/// undoable transaction inserting a grouped Visio **Legend Card** inside page bounds.
///
/// Distinct categories are collected from Data Graphic `ColorByValue`/`IconSet`
/// matches, active named layers, or resolved fill/stroke styles, excluding
/// connectors, containers, lists, swimlanes, callouts, dimension lines, guides,
/// hidden shapes, and existing legend/BOM cards (`User.AtriumLegend = "1"`,
/// `User.AtriumBom = "1"`).
pub fn generate_legend_ops(
    doc: &Diagram,
    page_idx: usize,
    title: &str,
) -> Result<Vec<DiagramOp>, String> {
    let page = validate_page_and_title(doc, page_idx, title)?;
    let card_title = if title.trim().is_empty() {
        "Legend".to_string()
    } else {
        title.trim().to_string()
    };

    let items = collect_legend_items(doc, page, page_idx);
    if items.is_empty() {
        return Err("no eligible foreground 2D shapes found on page for legend".into());
    }

    // 1 group + 1 outer panel + 1 title header + 2 children (swatch + label) per item.
    let needed_shapes = 3usize.saturating_add(items.len().saturating_mul(2));
    if page.shapes.len().saturating_add(needed_shapes) > MAX_SHAPES_PER_PAGE {
        return Err("adding legend card would exceed MAX_SHAPES_PER_PAGE".into());
    }

    let mut id_alloc = IdAlloc::new(doc, page);
    let group_id = id_alloc.next()?;

    // Compute natural card geometry in Visio inches (Y-up), then clamp to page bounds.
    let max_label_chars = items
        .iter()
        .map(|it| format!("{} ({})", it.label, it.count).chars().count())
        .max()
        .unwrap_or(10)
        .max(card_title.chars().count());
    let natural_w = (0.62 + (max_label_chars as f64) * 0.068).clamp(2.2, 4.4);
    let header_h_nat = 0.34;
    let row_h_nat = 0.28;
    let pad_y_nat = 0.10;
    let natural_h = header_h_nat + 2.0 * pad_y_nat + (items.len() as f64) * row_h_nat;

    let card_w = natural_w.min(page.width_in).max(0.25_f64.min(page.width_in));
    let card_h = natural_h.min(page.height_in).max(0.25_f64.min(page.height_in));
    let scale_y = if natural_h > 0.0 {
        (card_h / natural_h).min(1.0)
    } else {
        1.0
    };
    let header_h = header_h_nat * scale_y;
    let row_h = row_h_nat * scale_y;
    let pad_y = pad_y_nat * scale_y;

    let (origin_x, origin_y) = place_card_on_page(page, card_w, card_h);

    let mut group = make_group_shape(group_id, &card_title, origin_x, origin_y, card_w, card_h);
    group
        .cells
        .insert(CELL_LEGEND_TAG.into(), Cell::str("1"));

    let mut children: Vec<Shape> = Vec::with_capacity(needed_shapes.saturating_sub(1));

    // Child 0: Outer panel background.
    let panel_id = id_alloc.next()?;
    let mut panel = Shape::new_rect(panel_id, 0.0, 0.0, card_w, card_h);
    panel.name = "Legend.Panel".into();
    panel.connection_points.clear();
    panel.style.fill = Some(Fill::Solid(Color::rgb(0xFF, 0xFF, 0xFF)));
    panel.style.stroke = Some(Stroke {
        color: Some(Color::rgb(0xCB, 0xD5, 0xE1)),
        width_pt: 0.75,
        rounding_in: 0.06_f64.min(card_w * 0.1).min(card_h * 0.1),
        ..Default::default()
    });
    children.push(panel);

    // Child 1: Title header bar at top of card (Visio Y-up).
    let hdr_id = id_alloc.next()?;
    let mut hdr = Shape::new_rect(hdr_id, 0.0, card_h - header_h, card_w, header_h);
    hdr.name = "Legend.Title".into();
    hdr.connection_points.clear();
    hdr.style.fill = Some(Fill::Solid(Color::rgb(0xF1, 0xF5, 0xF9)));
    hdr.style.stroke = Some(Stroke {
        color: Some(Color::rgb(0xCB, 0xD5, 0xE1)),
        width_pt: 0.5,
        ..Default::default()
    });
    hdr.style.v_align = Some(VAlign::Middle);
    hdr.style.text_margin_in = Some([0.10, 0.02, 0.08, 0.02]);
    hdr.text = styled_text(
        &card_title,
        (9.5 * scale_y).clamp(6.0, 9.5),
        Color::rgb(0x0F, 0x17, 0x2A),
        true,
        HAlign::Left,
    );
    children.push(hdr);

    // Child rows: colored swatch chip + category label & count.
    let pad_x = (0.12_f64).min(card_w * 0.08);
    let swatch_w = (0.24_f64).min(card_w * 0.18);
    let swatch_h = (0.16 * scale_y)
        .min(row_h * 0.72)
        .max(0.01_f64.min(row_h));
    let gap_x = (0.10_f64).min(card_w * 0.06);
    let label_x = pad_x + swatch_w + gap_x;
    let label_w = (card_w - label_x - pad_x).max(0.01_f64.min(card_w));
    let label_font_pt = (8.5 * scale_y).clamp(5.5, 8.5);

    for (idx, item) in items.iter().enumerate() {
        let row_y = (card_h - header_h - pad_y - ((idx + 1) as f64) * row_h).max(0.0);

        let swatch_id = id_alloc.next()?;
        let swatch_y = row_y + (row_h - swatch_h) * 0.5;
        let mut swatch = Shape::new_rect(swatch_id, pad_x, swatch_y, swatch_w, swatch_h);
        swatch.name = format!("Legend.Swatch.{}", idx + 1);
        swatch.connection_points.clear();
        swatch.style.fill = Some(match item.fill_rgba {
            Some(c) => Fill::Solid(Color::Rgba(c)),
            None => Fill::None,
        });
        let stroke_col = item
            .stroke_rgba
            .unwrap_or_else(|| rgb(0x94, 0xA3, 0xB8));
        swatch.style.stroke = Some(Stroke {
            color: Some(Color::Rgba(stroke_col)),
            width_pt: 0.75,
            dash: item.dash.clone(),
            rounding_in: 0.025_f64.min(swatch_w * 0.2).min(swatch_h * 0.2),
            ..Default::default()
        });
        children.push(swatch);

        let label_id = id_alloc.next()?;
        let mut lbl = Shape::new_rect(label_id, label_x, row_y, label_w, row_h);
        lbl.name = format!("Legend.Item.{}", idx + 1);
        lbl.connection_points.clear();
        lbl.geoms = vec![GeomSection::unit_rect()];
        lbl.style.fill = Some(Fill::None);
        lbl.style.stroke = Some(Stroke::none());
        lbl.style.v_align = Some(VAlign::Middle);
        lbl.style.text_margin_in = Some([0.02, 0.01, 0.02, 0.01]);
        lbl.text = styled_text(
            &format!("{} ({})", item.label, item.count),
            label_font_pt,
            Color::rgb(0x1E, 0x29, 0x3B),
            false,
            HAlign::Left,
        );
        children.push(lbl);
    }

    Ok(build_group_insert_ops(page, id_alloc.next_id(), group, children))
}

fn collect_legend_items(doc: &Diagram, page: &Page, page_idx: usize) -> Vec<LegendItem> {
    let mut buckets: BTreeMap<LegendGroupKey, LegendBucket> = BTreeMap::new();

    for &sid in page.top_level.iter().take(MAX_SHAPES_PER_PAGE) {
        let Some(shape) = page.shape(sid) else {
            continue;
        };
        if !is_eligible_foreground_2d(page, shape) {
            continue;
        }

        let style = resolve_style(doc, shape, None);
        let fill_rgba = representative_fill_rgba(doc, &style.fill);
        let stroke_rgba = style.stroke.color.map(|c| c.resolve(&doc.theme, &doc.palette));
        let dash = style.stroke.dash.clone();

        // 1. Data Graphic `ColorByValue` / `IconSet` category.
        if let Some((dg_label, dg_fill)) = extract_data_graphic_category(doc, shape) {
            let key = LegendGroupKey::DataGraphic {
                label_lower: dg_label.to_ascii_lowercase(),
                fill_rgba: Some(dg_fill),
            };
            let entry = buckets.entry(key).or_insert_with(|| LegendBucket {
                label: dg_label,
                fill_rgba: Some(dg_fill),
                stroke_rgba: stroke_rgba.or(Some(rgb(0x47, 0x55, 0x69))),
                dash: DashPattern::Solid,
                count: 0,
                master_names: BTreeSet::new(),
                semantic_prop_vals: BTreeMap::new(),
            });
            entry.count = entry.count.saturating_add(1);
            continue;
        }

        // 2. Named active/visible non-default layer category.
        if let Some((layer_name, layer_color)) = extract_named_layer(page, shape) {
            let swatch_fill = match (fill_rgba, layer_color) {
                (Some(f), Some(lc)) if f == rgb(0xFF, 0xFF, 0xFF) => Some((lc << 8) | 0xFF),
                (None, Some(lc)) => Some((lc << 8) | 0xFF),
                (Some(f), _) => Some(f),
                (None, None) => None,
            };
            let key = LegendGroupKey::Layer {
                name_lower: layer_name.to_ascii_lowercase(),
            };
            let entry = buckets.entry(key).or_insert_with(|| LegendBucket {
                label: layer_name,
                fill_rgba: swatch_fill,
                stroke_rgba,
                dash: dash.clone(),
                count: 0,
                master_names: BTreeSet::new(),
                semantic_prop_vals: BTreeMap::new(),
            });
            entry.count = entry.count.saturating_add(1);
            continue;
        }

        // 3. Visual fill/stroke style category.
        let dash_tag = dash_discriminant(&dash);
        let key = LegendGroupKey::Style {
            fill_rgba,
            stroke_rgba,
            dash_tag,
        };
        let entry = buckets.entry(key).or_insert_with(|| LegendBucket {
            label: String::new(),
            fill_rgba,
            stroke_rgba,
            dash: dash.clone(),
            count: 0,
            master_names: BTreeSet::new(),
            semantic_prop_vals: BTreeMap::new(),
        });
        entry.count = entry.count.saturating_add(1);

        if let Some(mid) = shape.master_id {
            if let Some(m) = doc.master(mid) {
                let mn = collapse_ws(&m.name);
                if !mn.is_empty() {
                    entry.master_names.insert(mn);
                }
            }
        }
        for sem_key in ["Category", "Type", "Tier", "Role", "Status"] {
            if let Some(val) = lookup_shape_prop(shape, sem_key) {
                let v = collapse_ws(val.as_ref());
                if !v.is_empty() {
                    entry
                        .semantic_prop_vals
                        .entry(sem_key.to_string())
                        .or_default()
                        .insert(v);
                }
            }
        }
        // Keep `page_idx` used for any future text fallback if needed.
        let _ = page_idx;
    }

    let mut items: Vec<LegendItem> = buckets
        .into_values()
        .map(|b| {
            let label = if !b.label.is_empty() {
                truncate_chars(&b.label, 42)
            } else if b.master_names.len() == 1 {
                truncate_chars(b.master_names.iter().next().map(String::as_str).unwrap_or(""), 42)
            } else if let Some(sem_label) = pick_unique_semantic_label(&b.semantic_prop_vals) {
                truncate_chars(&sem_label, 42)
            } else {
                describe_style_label(b.fill_rgba, b.stroke_rgba, &b.dash)
            };
            LegendItem {
                label,
                fill_rgba: b.fill_rgba,
                stroke_rgba: b.stroke_rgba,
                dash: b.dash,
                count: b.count,
            }
        })
        .collect();

    items.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.label.to_ascii_lowercase().cmp(&b.label.to_ascii_lowercase()))
            .then_with(|| a.fill_rgba.cmp(&b.fill_rgba))
    });
    items.truncate(MAX_LEGEND_ITEMS);
    items
}

fn pick_unique_semantic_label(
    map: &BTreeMap<String, BTreeSet<String>>,
) -> Option<String> {
    for key in ["Category", "Type", "Tier", "Role", "Status"] {
        if let Some(vals) = map.get(key) {
            if vals.len() == 1 {
                if let Some(v) = vals.iter().next() {
                    return Some(v.clone());
                }
            }
        }
    }
    None
}

fn extract_data_graphic_category(doc: &Diagram, shape: &Shape) -> Option<(String, Rgba)> {
    let dg = shape.data_graphic.as_ref()?;
    for rule in dg.rules.iter().take(MAX_DG_RULES) {
        match rule {
            DataGraphicRule::ColorByValue { prop, rules } => {
                if let Some(raw) = lookup_shape_prop(shape, prop) {
                    if let Some((matched_label, col)) = match_color_by_value(raw.as_ref(), rules) {
                        let resolved = col.resolve(&doc.theme, &doc.palette);
                        let label = format!("{}: {}", prop.trim(), matched_label);
                        return Some((label, resolved));
                    }
                }
            }
            DataGraphicRule::IconSet { prop, thresholds } => {
                if let Some(raw) = lookup_shape_prop(shape, prop) {
                    if let Some(icon) = select_icon_for_value(raw.as_ref(), thresholds) {
                        let (icon_name, col) = icon_legend_appearance(icon);
                        let label = format!("{}: {}", prop.trim(), icon_name);
                        return Some((label, col));
                    }
                }
            }
            DataGraphicRule::TextCallout { .. } | DataGraphicRule::DataBar { .. } => {}
        }
    }
    None
}

fn icon_legend_appearance(icon: DataGraphicIcon) -> (&'static str, Rgba) {
    match icon {
        DataGraphicIcon::Check => ("OK", rgb(0x16, 0xA3, 0x4A)),
        DataGraphicIcon::Warn => ("Warning", rgb(0xD9, 0x77, 0x06)),
        DataGraphicIcon::Error => ("Critical", rgb(0xDC, 0x26, 0x26)),
        DataGraphicIcon::Star => ("Star", rgb(0xEA, 0xB3, 0x08)),
        DataGraphicIcon::ArrowUp => ("Up", rgb(0x16, 0xA3, 0x4A)),
        DataGraphicIcon::ArrowDown => ("Down", rgb(0xDC, 0x26, 0x26)),
    }
}

fn match_color_by_value(raw_val: &str, rules: &[(String, Color)]) -> Option<(String, Color)> {
    let val_trim = raw_val.trim();
    let val_num = parse_numeric_value(val_trim).map(|p| p.value);
    let mut wildcard_fallback: Option<(String, Color)> = None;

    for (expected, col) in rules.iter().take(MAX_COLOR_RULES) {
        let exp = expected.trim();
        if exp == "*" || exp.eq_ignore_ascii_case("default") {
            if wildcard_fallback.is_none() {
                wildcard_fallback = Some(("Other".into(), *col));
            }
            continue;
        }
        if val_trim.eq_ignore_ascii_case(exp) {
            return Some((exp.to_string(), *col));
        }
        if let Some(v) = val_num {
            if let Some(rhs) = exp.strip_prefix(">=").and_then(parse_plain_f64) {
                if v >= rhs {
                    return Some((exp.to_string(), *col));
                }
                continue;
            }
            if let Some(rhs) = exp.strip_prefix("<=").and_then(parse_plain_f64) {
                if v <= rhs {
                    return Some((exp.to_string(), *col));
                }
                continue;
            }
            if let Some(rhs) = exp.strip_prefix('>').and_then(parse_plain_f64) {
                if v > rhs {
                    return Some((exp.to_string(), *col));
                }
                continue;
            }
            if let Some(rhs) = exp.strip_prefix('<').and_then(parse_plain_f64) {
                if v < rhs {
                    return Some((exp.to_string(), *col));
                }
                continue;
            }
            if let Some(rhs) = exp
                .strip_prefix("==")
                .or_else(|| exp.strip_prefix('='))
                .and_then(parse_plain_f64)
            {
                if (v - rhs).abs() < 1e-9 {
                    return Some((exp.to_string(), *col));
                }
                continue;
            }
            if let Some((lo_s, hi_s)) = exp.split_once("..=") {
                if let (Some(lo), Some(hi)) = (parse_plain_f64(lo_s), parse_plain_f64(hi_s)) {
                    if lo <= hi && v >= lo && v <= hi {
                        return Some((exp.to_string(), *col));
                    }
                    continue;
                }
            }
            if let Some((lo_s, hi_s)) = exp.split_once("..") {
                if let (Some(lo), Some(hi)) = (parse_plain_f64(lo_s), parse_plain_f64(hi_s)) {
                    if lo <= hi && v >= lo && v < hi {
                        return Some((exp.to_string(), *col));
                    }
                    continue;
                }
            }
            if let Some(exact) = parse_plain_f64(exp) {
                if (v - exact).abs() < 1e-9 {
                    return Some((exp.to_string(), *col));
                }
            }
        }
    }
    wildcard_fallback
}

fn extract_named_layer(page: &Page, shape: &Shape) -> Option<(String, Option<u32>)> {
    for &lid in &shape.layer_members {
        if let Some(layer) = page.layers.iter().find(|l| l.id == lid && l.visible) {
            let name = collapse_ws(&layer.name);
            if !name.is_empty() && !name.eq_ignore_ascii_case("default") {
                return Some((name, layer.color));
            }
        }
    }
    None
}

// ── Auto-Generated Bill-of-Materials (BOM) Summary Table ─────────────────────

#[derive(Debug, Clone)]
struct BomColumn {
    name: String,
    key_lower: String,
    is_numeric: bool,
    currency: Option<char>,
    is_percent: bool,
}

#[derive(Debug, Clone)]
struct BomRowData {
    component: String,
    qty: usize,
    cells: Vec<String>,
    numeric_sums: Vec<Option<f64>>,
}

struct BomAggregation {
    columns: Vec<BomColumn>,
    rows: Vec<BomRowData>,
    truncated: bool,
    total_qty: usize,
    grand_totals: Vec<Option<f64>>,
}

/// Scans foreground 2D shapes on `doc.pages[page_idx]`, aggregates components by
/// label / master name along with top deterministic `ShapeProperty` columns
/// (summing numeric columns such as `Cost`), and builds an atomic undoable
/// transaction inserting a native vector **BOM Summary Table** group inside page bounds.
///
/// Excludes connectors, containers, lists, swimlanes, callouts, dimension lines,
/// guides, hidden shapes, legend cards (`User.AtriumLegend = "1"`), and existing
/// BOM tables (`User.AtriumBom = "1"`).
pub fn generate_bom_table_ops(
    doc: &Diagram,
    page_idx: usize,
    title: &str,
) -> Result<Vec<DiagramOp>, String> {
    let page = validate_page_and_title(doc, page_idx, title)?;
    let table_title = if title.trim().is_empty() {
        "Bill of Materials".to_string()
    } else {
        title.trim().to_string()
    };

    let agg = aggregate_bom(doc, page, page_idx);
    if agg.rows.is_empty() {
        return Err("no eligible foreground 2D shapes found on page for BOM table".into());
    }

    let num_cols = 2usize.saturating_add(agg.columns.len());
    // 1 group + 1 title banner + (1 header + rows + 1 footer) * num_cols cells.
    let num_grid_rows = agg.rows.len().saturating_add(2);
    let needed_shapes = 2usize.saturating_add(num_grid_rows.saturating_mul(num_cols));
    if page.shapes.len().saturating_add(needed_shapes) > MAX_SHAPES_PER_PAGE {
        return Err("adding BOM table would exceed MAX_SHAPES_PER_PAGE".into());
    }

    let mut id_alloc = IdAlloc::new(doc, page);
    let group_id = id_alloc.next()?;

    // Compute natural column widths & row heights, then clamp proportionally to page bounds.
    let mut col_widths = Vec::with_capacity(num_cols);
    let max_comp_chars = agg
        .rows
        .iter()
        .map(|r| r.component.chars().count())
        .max()
        .unwrap_or(9)
        .max("Component".len())
        .min(28);
    col_widths.push((0.30 + (max_comp_chars as f64) * 0.068).clamp(1.35, 2.4));
    col_widths.push(0.55); // Qty column

    for (ci, col) in agg.columns.iter().enumerate() {
        let mut max_ch = col.name.chars().count();
        for r in &agg.rows {
            if let Some(cell_txt) = r.cells.get(ci) {
                max_ch = max_ch.max(cell_txt.chars().count());
            }
        }
        if let Some(Some(tot)) = agg.grand_totals.get(ci) {
            max_ch = max_ch.max(format_bom_number(*tot, col).chars().count());
        }
        let w = (0.24 + (max_ch.min(22) as f64) * 0.064).clamp(0.85, 1.75);
        col_widths.push(w);
    }

    let natural_w: f64 = col_widths.iter().sum();
    let title_h_nat = 0.34;
    let header_h_nat = 0.28;
    let row_h_nat = 0.26;
    let footer_h_nat = 0.28;
    let natural_h = title_h_nat
        + header_h_nat
        + (agg.rows.len() as f64) * row_h_nat
        + footer_h_nat;

    let max_w = (page.width_in - 0.5).max(page.width_in * 0.92).min(page.width_in);
    let max_h = (page.height_in - 0.5).max(page.height_in * 0.92).min(page.height_in);
    let scale_x = if natural_w > max_w && natural_w > 0.0 {
        max_w / natural_w
    } else {
        1.0
    };
    let scale_y = if natural_h > max_h && natural_h > 0.0 {
        max_h / natural_h
    } else {
        1.0
    };

    for w in &mut col_widths {
        *w *= scale_x;
    }
    let table_w: f64 = col_widths.iter().sum::<f64>().min(page.width_in);
    let title_h = title_h_nat * scale_y;
    let header_h = header_h_nat * scale_y;
    let row_h = row_h_nat * scale_y;
    let footer_h = footer_h_nat * scale_y;
    let table_h = (title_h + header_h + (agg.rows.len() as f64) * row_h + footer_h)
        .min(page.height_in);

    let (origin_x, origin_y) = place_card_on_page(page, table_w, table_h);

    let mut group = make_group_shape(group_id, &table_title, origin_x, origin_y, table_w, table_h);
    group.cells.insert(CELL_BOM_TAG.into(), Cell::str("1"));

    let mut children: Vec<Shape> = Vec::with_capacity(needed_shapes.saturating_sub(1));
    let font_scale = scale_x.min(scale_y);
    let title_pt = (9.5 * font_scale).clamp(5.5, 9.5);
    let cell_pt = (8.25 * font_scale).clamp(5.0, 8.25);

    // 1. Title banner at top of table.
    let title_id = id_alloc.next()?;
    let mut title_box = Shape::new_rect(title_id, 0.0, table_h - title_h, table_w, title_h);
    title_box.name = "BOM.Title".into();
    title_box.connection_points.clear();
    title_box.style.fill = Some(Fill::Solid(Color::rgb(0x1E, 0x29, 0x3B)));
    title_box.style.stroke = Some(Stroke {
        color: Some(Color::rgb(0x1E, 0x29, 0x3B)),
        width_pt: 0.75,
        ..Default::default()
    });
    title_box.style.v_align = Some(VAlign::Middle);
    title_box.style.text_margin_in = Some([0.10, 0.02, 0.08, 0.02]);
    title_box.text = styled_text(
        &table_title,
        title_pt,
        Color::rgb(0xFF, 0xFF, 0xFF),
        true,
        HAlign::Left,
    );
    children.push(title_box);

    // 2. Column header row.
    let header_y = (table_h - title_h - header_h).max(0.0);
    let mut col_x = 0.0;
    let mut header_labels: Vec<String> = Vec::with_capacity(num_cols);
    header_labels.push("Component".into());
    header_labels.push("Qty".into());
    for col in &agg.columns {
        header_labels.push(col.name.clone());
    }

    for (ci, (lbl, &cw)) in header_labels.iter().zip(col_widths.iter()).enumerate() {
        let align = if ci == 1 || (ci >= 2 && agg.columns[ci - 2].is_numeric) {
            HAlign::Right
        } else {
            HAlign::Left
        };
        let cid = id_alloc.next()?;
        children.push(make_table_cell(
            cid,
            &format!("BOM.Header.{}", ci + 1),
            col_x,
            header_y,
            cw,
            header_h,
            Color::rgb(0xE2, 0xE8, 0xF0),
            Color::rgb(0x94, 0xA3, 0xB8),
            0.5,
            lbl,
            cell_pt,
            Color::rgb(0x0F, 0x17, 0x2A),
            true,
            align,
        ));
        col_x += cw;
    }

    // 3. Alternating tinted data rows.
    for (ri, row) in agg.rows.iter().enumerate() {
        let ry = (header_y - ((ri + 1) as f64) * row_h).max(0.0);
        let row_fill = if ri % 2 == 0 {
            Color::rgb(0xFF, 0xFF, 0xFF)
        } else {
            Color::rgb(0xF8, 0xFA, 0xFC)
        };
        let mut rx = 0.0;

        // Col 0: Component name
        let c0 = id_alloc.next()?;
        children.push(make_table_cell(
            c0,
            &format!("BOM.Row.{}.Component", ri + 1),
            rx,
            ry,
            col_widths[0],
            row_h,
            row_fill,
            Color::rgb(0xCB, 0xD5, 0xE1),
            0.5,
            &row.component,
            cell_pt,
            Color::rgb(0x1E, 0x29, 0x3B),
            false,
            HAlign::Left,
        ));
        rx += col_widths[0];

        // Col 1: Qty
        let c1 = id_alloc.next()?;
        children.push(make_table_cell(
            c1,
            &format!("BOM.Row.{}.Qty", ri + 1),
            rx,
            ry,
            col_widths[1],
            row_h,
            row_fill,
            Color::rgb(0xCB, 0xD5, 0xE1),
            0.5,
            &row.qty.to_string(),
            cell_pt,
            Color::rgb(0x1E, 0x29, 0x3B),
            false,
            HAlign::Right,
        ));
        rx += col_widths[1];

        // Cols 2..: Property columns
        for (pi, col) in agg.columns.iter().enumerate() {
            let cw = col_widths[pi + 2];
            let txt = row.cells.get(pi).map(String::as_str).unwrap_or("");
            let align = if col.is_numeric {
                HAlign::Right
            } else {
                HAlign::Left
            };
            let cid = id_alloc.next()?;
            children.push(make_table_cell(
                cid,
                &format!("BOM.Row.{}.Col.{}", ri + 1, pi + 1),
                rx,
                ry,
                cw,
                row_h,
                row_fill,
                Color::rgb(0xCB, 0xD5, 0xE1),
                0.5,
                txt,
                cell_pt,
                Color::rgb(0x1E, 0x29, 0x3B),
                false,
                align,
            ));
            rx += cw;
        }
    }

    // 4. Total footer row at bottom (`y = 0.0`).
    let footer_label = if agg.truncated {
        format!("Total (top {MAX_BOM_ROWS})")
    } else {
        "Total".to_string()
    };
    let footer_fill = Color::rgb(0xEF, 0xF6, 0xFF);
    let footer_border = Color::rgb(0x94, 0xA3, 0xB8);
    let mut fx = 0.0;

    let f0 = id_alloc.next()?;
    children.push(make_table_cell(
        f0,
        "BOM.Total.Label",
        fx,
        0.0,
        col_widths[0],
        footer_h,
        footer_fill,
        footer_border,
        0.75,
        &footer_label,
        cell_pt,
        Color::rgb(0x0F, 0x17, 0x2A),
        true,
        HAlign::Left,
    ));
    fx += col_widths[0];

    let f1 = id_alloc.next()?;
    children.push(make_table_cell(
        f1,
        "BOM.Total.Qty",
        fx,
        0.0,
        col_widths[1],
        footer_h,
        footer_fill,
        footer_border,
        0.75,
        &agg.total_qty.to_string(),
        cell_pt,
        Color::rgb(0x0F, 0x17, 0x2A),
        true,
        HAlign::Right,
    ));
    fx += col_widths[1];

    for (pi, col) in agg.columns.iter().enumerate() {
        let cw = col_widths[pi + 2];
        let txt = match agg.grand_totals.get(pi).copied().flatten() {
            Some(total) => format_bom_number(total, col),
            None => String::new(),
        };
        let fid = id_alloc.next()?;
        children.push(make_table_cell(
            fid,
            &format!("BOM.Total.Col.{}", pi + 1),
            fx,
            0.0,
            cw,
            footer_h,
            footer_fill,
            footer_border,
            0.75,
            &txt,
            cell_pt,
            Color::rgb(0x0F, 0x17, 0x2A),
            true,
            if col.is_numeric {
                HAlign::Right
            } else {
                HAlign::Left
            },
        ));
        fx += cw;
    }

    Ok(build_group_insert_ops(page, id_alloc.next_id(), group, children))
}

struct PropColStats {
    display_name: String,
    count: usize,
    non_empty_vals: usize,
    numeric_vals: usize,
    numeric_hint: bool,
    currency: Option<char>,
    percent_count: usize,
}

fn aggregate_bom(doc: &Diagram, page: &Page, page_idx: usize) -> BomAggregation {
    let mut eligible: Vec<&Shape> = Vec::new();
    for &sid in page.top_level.iter().take(MAX_SHAPES_PER_PAGE) {
        if let Some(s) = page.shape(sid) {
            if is_eligible_foreground_2d(page, s) {
                eligible.push(s);
            }
        }
    }

    if eligible.is_empty() {
        return BomAggregation {
            columns: Vec::new(),
            rows: Vec::new(),
            truncated: false,
            total_qty: 0,
            grand_totals: Vec::new(),
        };
    }

    // 1. Discover top deterministic ShapeProperty columns across eligible shapes.
    let mut prop_stats: BTreeMap<String, PropColStats> = BTreeMap::new();
    for &s in &eligible {
        let mut seen_on_shape: BTreeSet<String> = BTreeSet::new();
        for p in s.properties.iter().take(MAX_PROPS_PER_SHAPE) {
            if p.invisible {
                continue;
            }
            let raw_key = if !p.label.trim().is_empty() {
                p.label.trim()
            } else {
                p.name.trim()
            };
            if raw_key.is_empty() {
                continue;
            }
            let key_lower = raw_key.to_ascii_lowercase();
            if !seen_on_shape.insert(key_lower.clone()) {
                continue;
            }
            let val_trim = p.value.trim();
            if val_trim.is_empty() {
                continue;
            }
            let stat = prop_stats.entry(key_lower).or_insert_with(|| PropColStats {
                display_name: truncate_chars(raw_key, 24),
                count: 0,
                non_empty_vals: 0,
                numeric_vals: 0,
                numeric_hint: matches!(p.prop_type, PropType::Number | PropType::Currency),
                currency: None,
                percent_count: 0,
            });
            stat.count += 1;
            stat.non_empty_vals += 1;
            if matches!(p.prop_type, PropType::Number | PropType::Currency) {
                stat.numeric_hint = true;
            }
            if let Some(parsed) = parse_numeric_value(val_trim) {
                stat.numeric_vals += 1;
                if stat.currency.is_none() {
                    stat.currency = parsed.currency;
                }
                if parsed.is_percent {
                    stat.percent_count += 1;
                }
            }
        }
    }

    let mut candidate_cols: Vec<(String, PropColStats)> = prop_stats.into_iter().collect();
    candidate_cols.sort_by(|(ka, sa), (kb, sb)| {
        sb.count
            .cmp(&sa.count)
            .then_with(|| bom_priority_rank(ka).cmp(&bom_priority_rank(kb)))
            .then_with(|| ka.cmp(kb))
    });
    candidate_cols.truncate(MAX_BOM_PROP_COLS);

    // Order selected columns cleanly by priority rank (putting Cost/numeric totals on the right).
    candidate_cols.sort_by(|(ka, sa), (kb, sb)| {
        let a_num = sa.non_empty_vals > 0 && sa.numeric_vals == sa.non_empty_vals;
        let b_num = sb.non_empty_vals > 0 && sb.numeric_vals == sb.non_empty_vals;
        a_num
            .cmp(&b_num)
            .then_with(|| bom_priority_rank(ka).cmp(&bom_priority_rank(kb)))
            .then_with(|| ka.cmp(kb))
    });

    let columns: Vec<BomColumn> = candidate_cols
        .into_iter()
        .map(|(key_lower, st)| {
            let is_numeric = st.non_empty_vals > 0
                && st.numeric_vals == st.non_empty_vals
                && (st.numeric_hint || st.currency.is_some() || st.numeric_vals > 0);
            let is_percent = is_numeric && st.percent_count == st.numeric_vals;
            BomColumn {
                name: st.display_name,
                key_lower,
                is_numeric,
                currency: st.currency,
                is_percent,
            }
        })
        .collect();

    // 2. Group shapes by component label / master name.
    struct GroupAcc {
        component: String,
        qty: usize,
        text_vals: Vec<BTreeSet<String>>,
        num_sums: Vec<f64>,
        num_present: Vec<bool>,
    }

    let mut groups: BTreeMap<String, GroupAcc> = BTreeMap::new();
    for &s in &eligible {
        let comp = component_name_for_shape(doc, page_idx, s);
        let key = comp.to_ascii_lowercase();
        let acc = groups.entry(key).or_insert_with(|| GroupAcc {
            component: comp,
            qty: 0,
            text_vals: vec![BTreeSet::new(); columns.len()],
            num_sums: vec![0.0; columns.len()],
            num_present: vec![false; columns.len()],
        });
        acc.qty = acc.qty.saturating_add(1);

        for (ci, col) in columns.iter().enumerate() {
            if let Some(raw) = lookup_visible_prop_ci(s, &col.key_lower) {
                let v = collapse_ws(raw);
                if v.is_empty() {
                    continue;
                }
                if col.is_numeric {
                    if let Some(parsed) = parse_numeric_value(&v) {
                        let next = acc.num_sums[ci] + parsed.value;
                        if next.is_finite() && next.abs() <= MAX_BOM_NUMERIC_VAL {
                            acc.num_sums[ci] = next;
                            acc.num_present[ci] = true;
                        }
                    }
                } else {
                    acc.text_vals[ci].insert(truncate_chars(&v, 28));
                }
            }
        }
    }

    let mut rows: Vec<BomRowData> = groups
        .into_values()
        .map(|acc| {
            let mut cells = Vec::with_capacity(columns.len());
            let mut numeric_sums = Vec::with_capacity(columns.len());
            for (ci, col) in columns.iter().enumerate() {
                if col.is_numeric {
                    if acc.num_present[ci] {
                        let sum = clean_zero(acc.num_sums[ci]);
                        cells.push(format_bom_number(sum, col));
                        numeric_sums.push(Some(sum));
                    } else {
                        cells.push("-".into());
                        numeric_sums.push(None);
                    }
                } else {
                    cells.push(format_distinct_values(&acc.text_vals[ci]));
                    numeric_sums.push(None);
                }
            }
            BomRowData {
                component: acc.component,
                qty: acc.qty,
                cells,
                numeric_sums,
            }
        })
        .collect();

    rows.sort_by(|a, b| {
        b.qty
            .cmp(&a.qty)
            .then_with(|| a.component.to_ascii_lowercase().cmp(&b.component.to_ascii_lowercase()))
    });

    let truncated = rows.len() > MAX_BOM_ROWS;
    rows.truncate(MAX_BOM_ROWS);

    let total_qty: usize = rows.iter().map(|r| r.qty).sum();
    let mut grand_totals: Vec<Option<f64>> = vec![None; columns.len()];
    for (ci, col) in columns.iter().enumerate() {
        if !col.is_numeric || col.is_percent {
            continue;
        }
        let mut sum = 0.0;
        let mut any = false;
        for r in &rows {
            if let Some(v) = r.numeric_sums.get(ci).copied().flatten() {
                let next = sum + v;
                if next.is_finite() && next.abs() <= MAX_BOM_NUMERIC_VAL {
                    sum = next;
                    any = true;
                }
            }
        }
        if any {
            grand_totals[ci] = Some(clean_zero(sum));
        }
    }

    BomAggregation {
        columns,
        rows,
        truncated,
        total_qty,
        grand_totals,
    }
}

fn bom_priority_rank(key_lower: &str) -> usize {
    BOM_PRIORITY_PROPS
        .iter()
        .position(|&p| p == key_lower)
        .unwrap_or(BOM_PRIORITY_PROPS.len())
}

fn component_name_for_shape(doc: &Diagram, page_idx: usize, shape: &Shape) -> String {
    let text = if shape.text.fields.is_empty() {
        shape.text.plain_string()
    } else {
        resolve_shape_fields(doc, page_idx, shape).plain_string()
    };
    let clean_text = collapse_ws(&text);
    if !clean_text.is_empty() {
        return truncate_chars(&clean_text, 40);
    }
    if let Some(mid) = shape.master_id {
        if let Some(m) = doc.master(mid) {
            let mn = collapse_ws(&m.name);
            if !mn.is_empty() {
                return truncate_chars(&mn, 40);
            }
        }
    }
    let clean_name = collapse_ws(&shape.name);
    if !clean_name.is_empty() {
        truncate_chars(&clean_name, 40)
    } else {
        format!("Shape.{}", shape.id)
    }
}

fn lookup_visible_prop_ci<'a>(shape: &'a Shape, key_lower: &str) -> Option<&'a str> {
    for p in shape.properties.iter().take(MAX_PROPS_PER_SHAPE) {
        if p.invisible {
            continue;
        }
        if p.label.trim().eq_ignore_ascii_case(key_lower)
            || p.name.trim().eq_ignore_ascii_case(key_lower)
        {
            return Some(p.value.as_str());
        }
    }
    None
}

fn format_distinct_values(vals: &BTreeSet<String>) -> String {
    if vals.is_empty() {
        return "-".into();
    }
    let mut iter = vals.iter();
    let Some(first) = iter.next() else {
        return "-".into();
    };
    let Some(second) = iter.next() else {
        return first.clone();
    };
    let remaining = vals.len().saturating_sub(2);
    if remaining == 0 {
        format!("{first}, {second}")
    } else {
        format!("{first}, {second} (+{remaining})")
    }
}

fn format_bom_number(val: f64, col: &BomColumn) -> String {
    let v = clean_zero(val);
    if let Some(sym) = col.currency {
        if v < 0.0 {
            format!("-{sym}{:.2}", v.abs())
        } else {
            format!("{sym}{v:.2}")
        }
    } else if col.is_percent {
        if (v - v.round()).abs() < 1e-6 {
            format!("{:.0}%", v.round())
        } else {
            format!("{v:.1}%")
        }
    } else if (v - v.round()).abs() < 1e-6 {
        format!("{:.0}", v.round())
    } else {
        format!("{v:.2}")
    }
}

// ── Shared Eligibility, Placement, Geometry & Transaction Helpers ────────────

fn validate_page_and_title<'a>(
    doc: &'a Diagram,
    page_idx: usize,
    title: &str,
) -> Result<&'a Page, String> {
    if title.len() > MAX_NAME_BYTES {
        return Err(format!(
            "title exceeds MAX_NAME_BYTES ({} > {MAX_NAME_BYTES})",
            title.len()
        ));
    }
    let page = doc
        .pages
        .get(page_idx)
        .ok_or_else(|| format!("page index {page_idx} out of range"))?;
    if !page.width_in.is_finite()
        || !page.height_in.is_finite()
        || page.width_in <= 0.0
        || page.height_in <= 0.0
        || page.width_in > MAX_COORD_IN
        || page.height_in > MAX_COORD_IN
    {
        return Err("page dimensions must be finite, positive, and within bounds".into());
    }
    Ok(page)
}

fn is_eligible_foreground_2d(page: &Page, shape: &Shape) -> bool {
    if shape.is_1d || shape.kind == ShapeKind::Guide {
        return false;
    }
    if shape.cells.contains_key(CELL_DIM_KIND) {
        return false;
    }
    if is_tagged_generated_card(shape) {
        return false;
    }
    if !matches!(shape.structure.kind, StructureKind::None) {
        return false;
    }
    if let Some(st) = shape
        .cells
        .get(CELL_STRUCTURE_TYPE)
        .and_then(|c| c.val.as_str())
    {
        let lower = st.trim().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "container" | "list" | "swimlane" | "callout"
        ) {
            return false;
        }
    }
    let (visible, ..) = page.effective_layer_state(&shape.layer_members);
    if !visible {
        return false;
    }
    true
}

fn is_tagged_generated_card(shape: &Shape) -> bool {
    let has_tag = |key: &str| {
        shape
            .cells
            .get(key)
            .is_some_and(|c| c.val.as_bool() || c.val.as_str().is_some_and(|s| s.trim() == "1"))
    };
    has_tag(CELL_LEGEND_TAG) || has_tag(CELL_BOM_TAG)
}

/// Picks a clean `(x, y)` bottom-left position inside `[0, page.width_in] x [0, page.height_in]`
/// preferring free margin space with minimum overlap against existing visible shapes.
fn place_card_on_page(page: &Page, card_w: f64, card_h: f64) -> (f64, f64) {
    let pw = page.width_in;
    let ph = page.height_in;
    let margin = 0.25_f64.min(pw * 0.04).min(ph * 0.04);
    let max_x = (pw - card_w).max(0.0);
    let max_y = (ph - card_h).max(0.0);

    let mut obstacles: Vec<[f64; 4]> = Vec::new();
    let mut content_min_x = f64::INFINITY;
    let mut content_min_y = f64::INFINITY;
    let mut content_max_x = f64::NEG_INFINITY;
    let mut content_max_y = f64::NEG_INFINITY;

    for &sid in page.top_level.iter().take(MAX_SHAPES_PER_PAGE) {
        let Some(s) = page.shape(sid) else {
            continue;
        };
        if s.kind == ShapeKind::Guide {
            continue;
        }
        let (vis, ..) = page.effective_layer_state(&s.layer_members);
        if !vis {
            continue;
        }
        if let Some(bb) = shape_page_aabb(page, sid) {
            if bb.iter().all(|v| v.is_finite() && v.abs() <= MAX_COORD_IN) {
                content_min_x = content_min_x.min(bb[0]);
                content_min_y = content_min_y.min(bb[1]);
                content_max_x = content_max_x.max(bb[2]);
                content_max_y = content_max_y.max(bb[3]);
                obstacles.push(bb);
            }
        }
    }

    let left_x = margin.min(max_x);
    let right_x = (pw - margin - card_w).clamp(0.0, max_x);
    let bottom_y = margin.min(max_y);
    let top_y = (ph - margin - card_h).clamp(0.0, max_y);

    let mut candidates = vec![
        (right_x, bottom_y),
        (right_x, top_y),
        (left_x, bottom_y),
        (left_x, top_y),
    ];

    if content_max_x.is_finite() && content_max_y.is_finite() {
        let right_of_content = (content_max_x + 0.25).clamp(0.0, max_x);
        let below_content = (content_min_y - 0.25 - card_h).clamp(0.0, max_y);
        let align_top = (content_max_y - card_h).clamp(0.0, max_y);
        candidates.push((right_of_content, align_top));
        candidates.push((content_min_x.clamp(0.0, max_x), below_content));
    }

    let mut best = (right_x, bottom_y);
    let mut best_overlap = f64::INFINITY;

    for (cx, cy) in candidates {
        let x = cx.clamp(0.0, max_x);
        let y = cy.clamp(0.0, max_y);
        let box_bb = [x, y, x + card_w, y + card_h];
        let mut overlap = 0.0;
        for &obs in &obstacles {
            overlap += rect_overlap_area(box_bb, obs);
            if overlap >= best_overlap {
                break;
            }
        }
        if overlap < best_overlap {
            best_overlap = overlap;
            best = (x, y);
            if overlap <= 1e-9 {
                break;
            }
        }
    }

    (best.0.clamp(0.0, max_x), best.1.clamp(0.0, max_y))
}

fn rect_overlap_area(a: [f64; 4], b: [f64; 4]) -> f64 {
    let ix = (a[2].min(b[2]) - a[0].max(b[0])).max(0.0);
    let iy = (a[3].min(b[3]) - a[1].max(b[1])).max(0.0);
    ix * iy
}

struct IdAlloc {
    next: u32,
}

impl IdAlloc {
    fn new(doc: &Diagram, page: &Page) -> Self {
        let max_page_id = page.shapes.iter().map(|s| s.id).max().unwrap_or(0);
        let start = doc.next_id.max(1).max(max_page_id.saturating_add(1));
        IdAlloc { next: start }
    }

    fn next(&mut self) -> Result<ShapeId, String> {
        let id = self.next;
        self.next = id
            .checked_add(1)
            .ok_or_else(|| "shape ID space exhausted".to_string())?;
        Ok(id)
    }

    fn next_id(&self) -> u32 {
        self.next
    }
}

fn make_group_shape(id: ShapeId, name: &str, x: f64, y: f64, w: f64, h: f64) -> Shape {
    let mut g = Shape::new_rect(id, x, y, w, h);
    g.name = name.to_string();
    g.kind = ShapeKind::Group;
    g.geoms.clear();
    g.style = ShapeStyle::default();
    g.connection_points.clear();
    g.children.clear();
    g
}

fn build_group_insert_ops(
    page: &Page,
    final_next_id: u32,
    group: Shape,
    children: Vec<Shape>,
) -> Vec<DiagramOp> {
    let gid = group.id;
    let mut ops = Vec::with_capacity(2 + children.len());
    ops.push(DiagramOp::SetNextId {
        next_id: final_next_id,
    });
    ops.push(DiagramOp::InsertShape {
        page_id: page.id,
        shape: Box::new(group),
        parent: None,
        z_index: page.top_level.len(),
    });
    for (zi, child) in children.into_iter().enumerate() {
        ops.push(DiagramOp::InsertShape {
            page_id: page.id,
            shape: Box::new(child),
            parent: Some(gid),
            z_index: zi,
        });
    }
    ops
}

#[allow(clippy::too_many_arguments)]
fn make_table_cell(
    id: ShapeId,
    name: &str,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    fill: Color,
    border: Color,
    border_pt: f64,
    text: &str,
    font_pt: f64,
    text_color: Color,
    bold: bool,
    align: HAlign,
) -> Shape {
    let mut cell = Shape::new_rect(id, x, y, w, h);
    cell.name = name.to_string();
    cell.connection_points.clear();
    cell.style.fill = Some(Fill::Solid(fill));
    cell.style.stroke = Some(Stroke {
        color: Some(border),
        width_pt: border_pt,
        ..Default::default()
    });
    cell.style.v_align = Some(VAlign::Middle);
    cell.style.text_margin_in = Some([0.06, 0.015, 0.06, 0.015]);
    if !text.is_empty() {
        cell.text = styled_text(text, font_pt, text_color, bold, align);
    }
    cell
}

fn styled_text(
    text: &str,
    size_pt: f64,
    color: Color,
    bold: bool,
    align: HAlign,
) -> ShapeText {
    if text.is_empty() {
        return ShapeText::default();
    }
    ShapeText {
        runs: vec![TextRun {
            text: text.to_string(),
            char_ix: 0,
            para_ix: 0,
            field_ix: None,
        }],
        char_styles: vec![CharStyle {
            ix: 0,
            size_pt,
            color,
            bold,
            ..CharStyle::default()
        }],
        para_styles: vec![ParaStyle {
            ix: 0,
            align,
            ..ParaStyle::default()
        }],
        tabs: Vec::new(),
        fields: Vec::new(),
        xform: None,
    }
}

fn representative_fill_rgba(doc: &Diagram, fill: &Fill) -> Option<Rgba> {
    match fill {
        Fill::None | Fill::Picture { .. } => None,
        Fill::Solid(c) => Some(c.resolve(&doc.theme, &doc.palette)),
        Fill::Linear { stops, .. } | Fill::Radial { stops, .. } => {
            stops.first().map(|s| s.color.resolve(&doc.theme, &doc.palette))
        }
        Fill::Hatch { fg, .. } => Some(fg.resolve(&doc.theme, &doc.palette)),
    }
}

fn dash_discriminant(d: &DashPattern) -> u8 {
    match d {
        DashPattern::Solid => 0,
        DashPattern::Dash => 1,
        DashPattern::Dot => 2,
        DashPattern::DashDot => 3,
        DashPattern::DashDotDot => 4,
        DashPattern::LongDash => 5,
        DashPattern::Custom(_, _) => 6,
    }
}

fn describe_style_label(
    fill_rgba: Option<Rgba>,
    stroke_rgba: Option<Rgba>,
    dash: &DashPattern,
) -> String {
    let dash_suffix = match dash {
        DashPattern::Solid => "",
        DashPattern::Dash | DashPattern::LongDash => " (Dashed)",
        DashPattern::Dot => " (Dotted)",
        DashPattern::DashDot | DashPattern::DashDotDot => " (Dash-Dot)",
        DashPattern::Custom(_, _) => " (Pattern)",
    };
    match fill_rgba {
        Some(c) => {
            let name = approx_color_name(c);
            format!("{name} (#{:06X}){dash_suffix}", c >> 8)
        }
        None => match stroke_rgba {
            Some(sc) => format!("Outline (#{:06X}){dash_suffix}", sc >> 8),
            None => format!("Unstyled{dash_suffix}"),
        },
    }
}

fn approx_color_name(c: Rgba) -> &'static str {
    let r = ((c >> 24) & 0xFF) as u16;
    let g = ((c >> 16) & 0xFF) as u16;
    let b = ((c >> 8) & 0xFF) as u16;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    if max - min <= 20 {
        if max >= 240 {
            return "White";
        }
        if max <= 45 {
            return "Dark";
        }
        return "Gray";
    }
    if r >= g && r >= b {
        if g > 140 && b < 90 {
            "Amber"
        } else if b > 140 {
            "Magenta"
        } else {
            "Red"
        }
    } else if g >= r && g >= b {
        if b > 140 && r < 100 {
            "Teal"
        } else {
            "Green"
        }
    } else if r > 120 && g < 110 {
        "Purple"
    } else if g > 150 {
        "Cyan"
    } else {
        "Blue"
    }
}

fn lookup_shape_prop<'a>(shape: &'a Shape, prop_name: &str) -> Option<Cow<'a, str>> {
    let needle = prop_name.trim();
    if let Some(p) = shape
        .properties
        .iter()
        .take(MAX_PROPS_PER_SHAPE)
        .find(|p| p.name.eq_ignore_ascii_case(needle) || p.label.eq_ignore_ascii_case(needle))
    {
        return Some(Cow::Borrowed(p.value.as_str()));
    }
    let cell_key = format!("Prop.{needle}");
    for (k, c) in &shape.cells {
        if k.eq_ignore_ascii_case(&cell_key) || k.eq_ignore_ascii_case(needle) {
            match &c.val {
                CellVal::Str(s) => return Some(Cow::Borrowed(s.as_str())),
                CellVal::Num(n) if n.is_finite() => return Some(Cow::Owned(format!("{n}"))),
                CellVal::Bool(b) => return Some(Cow::Borrowed(if *b { "true" } else { "false" })),
                _ => {}
            }
        }
    }
    None
}

struct ParsedNum {
    value: f64,
    currency: Option<char>,
    is_percent: bool,
}

fn parse_numeric_value(raw: &str) -> Option<ParsedNum> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut s = trimmed;
    let mut neg = false;
    let mut saw_sign = false;
    if let Some(rest) = s.strip_prefix('-') {
        neg = true;
        saw_sign = true;
        s = rest.trim_start();
    } else if let Some(rest) = s.strip_prefix('+') {
        saw_sign = true;
        s = rest.trim_start();
    }
    let mut currency = None;
    if let Some(first) = s.chars().next() {
        if matches!(first, '$' | '€' | '£') {
            currency = Some(first);
            s = &s[first.len_utf8()..];
            if !saw_sign {
                if let Some(rest) = s.trim_start().strip_prefix('-') {
                    neg = true;
                    s = rest.trim_start();
                } else if let Some(rest) = s.trim_start().strip_prefix('+') {
                    s = rest.trim_start();
                }
            }
        }
    }
    let mut is_percent = false;
    if let Some(rest) = s.strip_suffix('%') {
        is_percent = true;
        s = rest.trim_end();
    }
    let cleaned = s.trim().replace(',', "");
    if cleaned.starts_with(['+', '-']) {
        return None;
    }
    let parsed = cleaned.parse::<f64>().ok()?;
    if !parsed.is_finite() || parsed.abs() > MAX_BOM_NUMERIC_VAL {
        return None;
    }
    let value = if neg { -parsed } else { parsed };
    Some(ParsedNum {
        value,
        currency,
        is_percent,
    })
}

fn parse_plain_f64(raw: &str) -> Option<f64> {
    parse_numeric_value(raw).map(|p| p.value)
}

fn clean_zero(v: f64) -> f64 {
    if !v.is_finite() || v.abs() < 1e-12 {
        0.0
    } else {
        v
    }
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::new();
    let mut prev_ws = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}
