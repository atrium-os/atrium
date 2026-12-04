//! Interactive radial Mind Map smart builder (`docs/spec/officina-diagram.md`).
//!
//! Creates and incrementally grows balanced radial Mind Maps with color-coded
//! branches, smooth cubic Bézier curved connectors (`LineRouteExt::Curved`),
//! automatic non-overlapping sibling relayout, and atomic single-undoable
//! [`DiagramOp`] transactions.

use std::collections::{HashMap, HashSet};

use officina_core::history::Op;

use crate::model::{
    Cell, CharStyle, Color, Connect, Diagram, Fill, GeomRow, GeomSection, HAlign, Line1D, LineCap,
    LineJoin, Page, ParaStyle, Shape, ShapeId, ShapeStyle, ShapeText, Stroke, TextRun, VAlign,
    FROM_PART_BEGIN, FROM_PART_END, MAX_CONNECTS, MAX_NAME_BYTES, MAX_SHAPES_PER_PAGE,
    TO_PART_WHOLE_SHAPE,
};
use crate::ops::DiagramOp;
use crate::routing::{LineRouteExt, RouteStyle};

/// ShapeSheet `User.*` tag storing the Mind Map node role (`"root"`, `"branch"`, `"child"`).
pub const CELL_MINDMAP_ROLE: &str = "User.AtriumMindMapRole";

/// ShapeSheet `User.*` tag storing the parent node's [`ShapeId`] (decimal string).
pub const CELL_MINDMAP_PARENT: &str = "User.AtriumMindMapParent";

/// ShapeSheet `User.*` tag storing the radial branch side (`"left"` or `"right"`).
pub const CELL_MINDMAP_SIDE: &str = "User.AtriumMindMapSide";

/// ShapeSheet `User.*` tag storing the branch accent color (`"#RRGGBB"`).
pub const CELL_MINDMAP_COLOR: &str = "User.AtriumMindMapColor";

/// Hard ceiling on nodes in a single Mind Map tree.
pub const MAX_MINDMAP_NODES: usize = 256;

/// Hard ceiling on tree depth during traversal/relayout.
const MAX_MINDMAP_DEPTH: usize = 32;

const ROLE_ROOT: &str = "root";
const ROLE_BRANCH: &str = "branch";
const ROLE_CHILD: &str = "child";

const SIDE_LEFT: &str = "left";
const SIDE_RIGHT: &str = "right";

const ROOT_W_IN: f64 = 2.10;
const ROOT_H_IN: f64 = 0.72;
const BRANCH_W_IN: f64 = 1.62;
const BRANCH_H_IN: f64 = 0.50;
const CHILD_W_IN: f64 = 1.44;
const CHILD_H_IN: f64 = 0.42;

const LEVEL_GAP_X_IN: f64 = 0.58;
const BRANCH_GAP_Y_IN: f64 = 0.24;
const CHILD_GAP_Y_IN: f64 = 0.16;
const PAGE_MARGIN_IN: f64 = 0.35;

/// Branch color theme entry `(hex_tag, stroke_rgb, fill_rgb, text_rgb)`.
#[derive(Debug, Clone, Copy)]
struct BranchPalette {
    hex: &'static str,
    stroke: (u8, u8, u8),
    fill: (u8, u8, u8),
    text: (u8, u8, u8),
}

const BRANCH_PALETTE: [BranchPalette; 6] = [
    BranchPalette {
        hex: "#2563EB",
        stroke: (0x25, 0x63, 0xEB),
        fill: (0xEF, 0xF6, 0xFF),
        text: (0x1E, 0x3A, 0x8A),
    },
    BranchPalette {
        hex: "#059669",
        stroke: (0x05, 0x96, 0x69),
        fill: (0xEC, 0xFD, 0xF5),
        text: (0x06, 0x4E, 0x3B),
    },
    BranchPalette {
        hex: "#D97706",
        stroke: (0xD9, 0x77, 0x06),
        fill: (0xFF, 0xFB, 0xEB),
        text: (0x78, 0x35, 0x0F),
    },
    BranchPalette {
        hex: "#7C3AED",
        stroke: (0x7C, 0x3A, 0xED),
        fill: (0xF5, 0xF3, 0xFF),
        text: (0x4C, 0x1D, 0x95),
    },
    BranchPalette {
        hex: "#0891B2",
        stroke: (0x08, 0x91, 0xB2),
        fill: (0xEC, 0xFE, 0xFF),
        text: (0x16, 0x4E, 0x63),
    },
    BranchPalette {
        hex: "#E11D48",
        stroke: (0xE1, 0x1D, 0x48),
        fill: (0xFF, 0xF1, 0xF2),
        text: (0x88, 0x13, 0x37),
    },
];

/// Returns `true` iff `shape` is a Mind Map node (`"root"`, `"branch"`, or `"child"`).
pub fn is_mind_map_shape(shape: &Shape) -> bool {
    matches!(
        mind_map_role(shape),
        Some(ROLE_ROOT | ROLE_BRANCH | ROLE_CHILD)
    )
}

fn mind_map_role(shape: &Shape) -> Option<&str> {
    shape
        .cells
        .get(CELL_MINDMAP_ROLE)
        .and_then(|c| c.val.as_str())
        .map(str::trim)
}

fn mind_map_parent(shape: &Shape) -> Option<ShapeId> {
    let cell = shape.cells.get(CELL_MINDMAP_PARENT)?;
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

fn mind_map_side(shape: &Shape) -> Option<&str> {
    match shape
        .cells
        .get(CELL_MINDMAP_SIDE)
        .and_then(|c| c.val.as_str())
        .map(str::trim)
    {
        Some(SIDE_LEFT) => Some(SIDE_LEFT),
        Some(SIDE_RIGHT) => Some(SIDE_RIGHT),
        _ => None,
    }
}

fn mind_map_color_hex(shape: &Shape) -> Option<&str> {
    shape
        .cells
        .get(CELL_MINDMAP_COLOR)
        .and_then(|c| c.val.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn palette_from_hex(hex: &str) -> BranchPalette {
    for &p in &BRANCH_PALETTE {
        if p.hex.eq_ignore_ascii_case(hex) {
            return p;
        }
    }
    if let Some((r, g, b)) = parse_hex_rgb(hex) {
        // Derive a soft pastel fill and dark legible text from a custom hex hue.
        let fill = (
            ((r as u16 + 255 * 7) / 8) as u8,
            ((g as u16 + 255 * 7) / 8) as u8,
            ((b as u16 + 255 * 7) / 8) as u8,
        );
        let text = (
            ((r as u16) * 45 / 100) as u8,
            ((g as u16) * 45 / 100) as u8,
            ((b as u16) * 45 / 100) as u8,
        );
        return BranchPalette {
            hex: BRANCH_PALETTE[0].hex,
            stroke: (r, g, b),
            fill,
            text,
        };
    }
    BRANCH_PALETTE[0]
}

fn parse_hex_rgb(s: &str) -> Option<(u8, u8, u8)> {
    let raw = s.trim().strip_prefix('#').unwrap_or(s.trim());
    if raw.len() != 6 || !raw.is_ascii() {
        return None;
    }
    let r = u8::from_str_radix(&raw[0..2], 16).ok()?;
    let g = u8::from_str_radix(&raw[2..4], 16).ok()?;
    let b = u8::from_str_radix(&raw[4..6], 16).ok()?;
    Some((r, g, b))
}

fn validate_label(label: &str, kind: &str) -> Result<String, String> {
    if label.len() > MAX_NAME_BYTES {
        return Err(format!(
            "{kind} exceeds MAX_NAME_BYTES ({} > {MAX_NAME_BYTES})",
            label.len()
        ));
    }
    if label.chars().any(|c| c.is_control() && c != '\n') {
        return Err(format!("{kind} contains unsupported control characters"));
    }
    Ok(label.trim().to_string())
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

fn safe_shape_dims(shape: &Shape, fallback_w: f64, fallback_h: f64) -> (f64, f64) {
    let w = if shape.xform.width.is_finite() && shape.xform.width > 0.05 {
        shape.xform.width.clamp(0.25, 24.0)
    } else {
        fallback_w
    };
    let h = if shape.xform.height.is_finite() && shape.xform.height > 0.05 {
        shape.xform.height.clamp(0.18, 12.0)
    } else {
        fallback_h
    };
    (w, h)
}

fn clamp_center_to_page(
    cx: f64,
    cy: f64,
    w: f64,
    h: f64,
    page_w: f64,
    page_h: f64,
) -> (f64, f64) {
    let cx = if cx.is_finite() { cx } else { page_w * 0.5 };
    let cy = if cy.is_finite() { cy } else { page_h * 0.5 };
    let margin_x = PAGE_MARGIN_IN.min(page_w * 0.08);
    let margin_y = PAGE_MARGIN_IN.min(page_h * 0.08);
    let min_x = margin_x + w * 0.5;
    let max_x = page_w - margin_x - w * 0.5;
    let min_y = margin_y + h * 0.5;
    let max_y = page_h - margin_y - h * 0.5;
    let clamped_x = if min_x <= max_x {
        cx.clamp(min_x, max_x)
    } else {
        page_w * 0.5
    };
    let clamped_y = if min_y <= max_y {
        cy.clamp(min_y, max_y)
    } else {
        page_h * 0.5
    };
    (clamped_x, clamped_y)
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

fn pill_rows(w: f64, h: f64, radius_frac_h: f64) -> Vec<GeomRow> {
    let ry = radius_frac_h.clamp(0.05, 0.49);
    let rx = if w > 1e-6 && h > 1e-6 {
        (ry * h / w).clamp(0.03, 0.49)
    } else {
        0.15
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

fn styled_node_text(label: &str, size_pt: f64, color: Color, bold: bool) -> ShapeText {
    ShapeText {
        runs: vec![TextRun {
            text: label.to_string(),
            char_ix: 0,
            para_ix: 0,
            field_ix: None,
        }],
        char_styles: vec![CharStyle {
            ix: 0,
            size_pt,
            color,
            bold,
            ..Default::default()
        }],
        para_styles: vec![ParaStyle {
            ix: 0,
            align: HAlign::Center,
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn build_root_shape(id: ShapeId, cx: f64, cy: f64, title: &str) -> Shape {
    let w = ROOT_W_IN;
    let h = ROOT_H_IN;
    let mut s = Shape::new_rect(id, cx - w * 0.5, cy - h * 0.5, w, h);
    s.name = format!("MindMap.Root.{id}");
    s.geoms = vec![GeomSection {
        ix: 0,
        rows: pill_rows(w, h, 0.49),
        ..Default::default()
    }];
    s.style = ShapeStyle {
        fill: Some(Fill::Solid(Color::rgb(0x1E, 0x3A, 0x8A))),
        stroke: Some(Stroke {
            color: Some(Color::rgb(0x1D, 0x4E, 0xD8)),
            width_pt: 1.6,
            ..Default::default()
        }),
        v_align: Some(VAlign::Middle),
        text_margin_in: Some([0.14, 0.06, 0.14, 0.06]),
        ..Default::default()
    };
    s.text = styled_node_text(title, 10.5, Color::rgb(0xFF, 0xFF, 0xFF), true);
    s.cells.insert(CELL_MINDMAP_ROLE.into(), Cell::str(ROLE_ROOT));
    s.cells
        .insert(CELL_MINDMAP_COLOR.into(), Cell::str("#1E3A8A"));
    s
}

fn build_branch_or_child_shape(
    id: ShapeId,
    cx: f64,
    cy: f64,
    label: &str,
    role: &str,
    parent_id: ShapeId,
    side: &str,
    color_hex: &str,
) -> Shape {
    let is_branch = role == ROLE_BRANCH;
    let (w, h) = if is_branch {
        (BRANCH_W_IN, BRANCH_H_IN)
    } else {
        (CHILD_W_IN, CHILD_H_IN)
    };
    let pal = palette_from_hex(color_hex);
    let mut s = Shape::new_rect(id, cx - w * 0.5, cy - h * 0.5, w, h);
    s.name = if is_branch {
        format!("MindMap.Branch.{id}")
    } else {
        format!("MindMap.Child.{id}")
    };
    s.geoms = vec![GeomSection {
        ix: 0,
        rows: pill_rows(w, h, if is_branch { 0.42 } else { 0.28 }),
        ..Default::default()
    }];
    s.style = ShapeStyle {
        fill: Some(Fill::Solid(if is_branch {
            Color::rgb(pal.fill.0, pal.fill.1, pal.fill.2)
        } else {
            Color::rgb(0xFF, 0xFF, 0xFF)
        })),
        stroke: Some(Stroke {
            color: Some(Color::rgb(pal.stroke.0, pal.stroke.1, pal.stroke.2)),
            width_pt: if is_branch { 1.45 } else { 1.1 },
            ..Default::default()
        }),
        v_align: Some(VAlign::Middle),
        text_margin_in: Some([0.10, 0.04, 0.10, 0.04]),
        ..Default::default()
    };
    s.text = styled_node_text(
        label,
        if is_branch { 9.2 } else { 8.4 },
        Color::rgb(pal.text.0, pal.text.1, pal.text.2),
        is_branch,
    );
    s.cells.insert(CELL_MINDMAP_ROLE.into(), Cell::str(role));
    s.cells
        .insert(CELL_MINDMAP_PARENT.into(), Cell::str(parent_id.to_string()));
    s.cells.insert(CELL_MINDMAP_SIDE.into(), Cell::str(side));
    s.cells
        .insert(CELL_MINDMAP_COLOR.into(), Cell::str(color_hex));
    s
}

fn build_curved_connector(
    id: ShapeId,
    parent: &Shape,
    child: &Shape,
    side: &str,
    color_hex: &str,
    is_primary_branch: bool,
) -> Shape {
    let pal = palette_from_hex(color_hex);
    let mut conn = Shape::new_connector(id, 0.0, 0.0, 1.0, 0.0);
    conn.name = format!("MindMap.Edge.{id}");
    conn.style = ShapeStyle {
        fill: Some(Fill::None),
        stroke: Some(Stroke {
            color: Some(Color::rgb(pal.stroke.0, pal.stroke.1, pal.stroke.2)),
            width_pt: if is_primary_branch { 1.85 } else { 1.3 },
            cap: LineCap::Round,
            join: LineJoin::Round,
            begin_arrow: 0,
            end_arrow: 0,
            ..Default::default()
        }),
        ..Default::default()
    };
    update_curved_connector_geom(&mut conn, parent, child, side);
    conn
}

fn update_curved_connector_geom(conn: &mut Shape, parent: &Shape, child: &Shape, side: &str) {
    let (pw, _) = safe_shape_dims(parent, ROOT_W_IN, ROOT_H_IN);
    let (cw, _) = safe_shape_dims(child, CHILD_W_IN, CHILD_H_IN);
    let p_cx = if parent.xform.pin_x.is_finite() {
        parent.xform.pin_x
    } else {
        5.5
    };
    let p_cy = if parent.xform.pin_y.is_finite() {
        parent.xform.pin_y
    } else {
        4.25
    };
    let c_cx = if child.xform.pin_x.is_finite() {
        child.xform.pin_x
    } else {
        p_cx + 2.0
    };
    let c_cy = if child.xform.pin_y.is_finite() {
        child.xform.pin_y
    } else {
        p_cy
    };

    let (x0, y0, x1, y1) = if side == SIDE_LEFT {
        (p_cx - pw * 0.5, p_cy, c_cx + cw * 0.5, c_cy)
    } else {
        (p_cx + pw * 0.5, p_cy, c_cx - cw * 0.5, c_cy)
    };
    let dx = x1 - x0;
    let dy = y1 - y0;

    conn.is_1d = true;
    conn.xform.pin_x = x0;
    conn.xform.pin_y = y0;
    conn.xform.loc_pin_x = 0.0;
    conn.xform.loc_pin_y = 0.0;
    // Width = 1.0, Height = 1.0 so `RelCubBezTo` coordinates map 1:1 in local inches.
    conn.xform.width = 1.0;
    conn.xform.height = 1.0;
    conn.xform.angle = 0.0;
    conn.xform.flip_x = false;
    conn.xform.flip_y = false;
    conn.line_1d = Some(Line1D {
        begin_x: x0,
        begin_y: y0,
        end_x: x1,
        end_y: y1,
        obj_type: 2,
        route_style: RouteStyle::Straight as u8,
        route_ext: LineRouteExt::Curved as u8,
        ..Default::default()
    });
    conn.geoms = vec![GeomSection {
        ix: 0,
        no_fill: true,
        rows: vec![
            GeomRow::MoveTo { x: 0.0, y: 0.0 },
            GeomRow::RelCubBezTo {
                x: dx,
                y: dy,
                a: dx * 0.48,
                b: 0.0,
                c: dx * 0.52,
                d: dy,
            },
        ],
        ..Default::default()
    }];
}

fn edge_connects(conn_id: ShapeId, parent_id: ShapeId, child_id: ShapeId) -> [Connect; 2] {
    [
        Connect {
            from_sheet: conn_id,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: parent_id,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        },
        Connect {
            from_sheet: conn_id,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: child_id,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        },
    ]
}

/// Walks `CELL_MINDMAP_PARENT` upward from `start_id` with cycle protection to find the
/// Mind Map's root shape ID.
fn find_mind_map_root(page: &Page, start_id: ShapeId) -> Result<ShapeId, String> {
    let mut cur = start_id;
    let mut visited = HashSet::new();
    for _ in 0..=MAX_MINDMAP_NODES {
        if !visited.insert(cur) {
            return Err("cycle detected in mind map parent chain".into());
        }
        let shape = page
            .shape(cur)
            .ok_or_else(|| format!("mind map node {cur} not found on page"))?;
        match mind_map_role(shape) {
            Some(ROLE_ROOT) => return Ok(cur),
            Some(ROLE_BRANCH | ROLE_CHILD) => {
                let parent_id = mind_map_parent(shape).ok_or_else(|| {
                    format!("mind map node {cur} is missing a valid {CELL_MINDMAP_PARENT}")
                })?;
                if parent_id == cur {
                    return Err("cycle detected: mind map node references itself as parent".into());
                }
                cur = parent_id;
            }
            _ => return Err(format!("shape {cur} is not a mind map node")),
        }
    }
    Err("mind map parent chain exceeds MAX_MINDMAP_NODES".into())
}

struct MindMapTree {
    root_id: ShapeId,
    nodes: Vec<ShapeId>,
    children: HashMap<ShapeId, Vec<ShapeId>>,
    node_side: HashMap<ShapeId, &'static str>,
    depth_of: HashMap<ShapeId, usize>,
}

/// Collects the cycle-guarded Mind Map tree rooted at `root_id`, bounded to
/// [`MAX_MINDMAP_NODES`] nodes and [`MAX_MINDMAP_DEPTH`] levels.
fn collect_mind_map_tree(page: &Page, root_id: ShapeId) -> Result<MindMapTree, String> {
    let root = page
        .shape(root_id)
        .ok_or_else(|| format!("mind map root {root_id} not found on page"))?;
    if !is_mind_map_shape(root) {
        return Err(format!("shape {root_id} is not a mind map node"));
    }

    // Build parent -> direct children map from all mind-map nodes on the page.
    let mut raw_children: HashMap<ShapeId, Vec<ShapeId>> = HashMap::new();
    for s in &page.shapes {
        if !is_mind_map_shape(s) || s.id == root_id {
            continue;
        }
        if let Some(pid) = mind_map_parent(s) {
            if pid != s.id {
                raw_children.entry(pid).or_default().push(s.id);
            }
        }
    }

    // Deterministic top-to-bottom ordering by existing `pin_y` descending, then ascending `ShapeId`.
    for list in raw_children.values_mut() {
        list.sort_by(|&a, &b| {
            let ya = page
                .shape(a)
                .map(|s| s.xform.pin_y)
                .filter(|v| v.is_finite())
                .unwrap_or(0.0);
            let yb = page
                .shape(b)
                .map(|s| s.xform.pin_y)
                .filter(|v| v.is_finite())
                .unwrap_or(0.0);
            yb.total_cmp(&ya).then_with(|| a.cmp(&b))
        });
    }

    // Cycle-guarded BFS from `root_id`.
    let mut visited = HashSet::new();
    visited.insert(root_id);
    let mut nodes = vec![root_id];
    let mut children: HashMap<ShapeId, Vec<ShapeId>> = HashMap::new();
    let mut node_side: HashMap<ShapeId, &'static str> = HashMap::new();
    let mut depth_of: HashMap<ShapeId, usize> = HashMap::new();
    depth_of.insert(root_id, 0);

    let mut queue = std::collections::VecDeque::new();
    queue.push_back((root_id, 0usize));

    while let Some((uid, depth)) = queue.pop_front() {
        if depth >= MAX_MINDMAP_DEPTH {
            continue;
        }
        let Some(kids) = raw_children.get(&uid) else {
            continue;
        };
        for &cid in kids {
            if nodes.len() >= MAX_MINDMAP_NODES {
                break;
            }
            if !visited.insert(cid) {
                continue;
            }
            let side = if uid == root_id {
                match page.shape(cid).and_then(mind_map_side) {
                    Some(SIDE_LEFT) => SIDE_LEFT,
                    _ => SIDE_RIGHT,
                }
            } else {
                node_side.get(&uid).copied().unwrap_or(SIDE_RIGHT)
            };
            node_side.insert(cid, side);
            depth_of.insert(cid, depth + 1);
            children.entry(uid).or_default().push(cid);
            nodes.push(cid);
            queue.push_back((cid, depth + 1));
        }
    }

    Ok(MindMapTree {
        root_id,
        nodes,
        children,
        node_side,
        depth_of,
    })
}

fn compute_subtree_span(
    nid: ShapeId,
    page: &Page,
    tree: &MindMapTree,
    gap_y: f64,
    memo: &mut HashMap<ShapeId, f64>,
    active: &mut HashSet<ShapeId>,
) -> f64 {
    if let Some(&cached) = memo.get(&nid) {
        return cached;
    }
    if !active.insert(nid) {
        return CHILD_H_IN + gap_y;
    }
    let (_, h) = page
        .shape(nid)
        .map(|s| safe_shape_dims(s, CHILD_W_IN, CHILD_H_IN))
        .unwrap_or((CHILD_W_IN, CHILD_H_IN));
    let own = h + gap_y;
    let span = match tree.children.get(&nid) {
        Some(kids) if !kids.is_empty() => {
            let sum: f64 = kids
                .iter()
                .map(|&k| compute_subtree_span(k, page, tree, gap_y, memo, active))
                .sum();
            own.max(sum)
        }
        _ => own,
    };
    active.remove(&nid);
    memo.insert(nid, span);
    span
}

/// Computes non-overlapping, page-bounded target `(pin_x, pin_y)` centers for every node in `tree`.
fn layout_tree_positions(page: &Page, tree: &MindMapTree) -> HashMap<ShapeId, (f64, f64)> {
    let (page_w, page_h) = safe_page_dims(page);
    let margin = PAGE_MARGIN_IN.min(page_w * 0.06).min(page_h * 0.06);
    let usable_h = (page_h - 2.0 * margin).max(0.5);

    let root_shape = page.shape(tree.root_id);
    let (root_w, root_h) = root_shape
        .map(|s| safe_shape_dims(s, ROOT_W_IN, ROOT_H_IN))
        .unwrap_or((ROOT_W_IN, ROOT_H_IN));
    let raw_rx = root_shape
        .map(|s| s.xform.pin_x)
        .filter(|v| v.is_finite())
        .unwrap_or(page_w * 0.5);
    let raw_ry = root_shape
        .map(|s| s.xform.pin_y)
        .filter(|v| v.is_finite())
        .unwrap_or(page_h * 0.5);
    let (root_x, root_y) = clamp_center_to_page(raw_rx, raw_ry, root_w, root_h, page_w, page_h);

    let mut positions: HashMap<ShapeId, (f64, f64)> = HashMap::with_capacity(tree.nodes.len());
    positions.insert(tree.root_id, (root_x, root_y));

    let root_kids = tree
        .children
        .get(&tree.root_id)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut right_branches = Vec::new();
    let mut left_branches = Vec::new();
    for &cid in root_kids {
        if tree.node_side.get(&cid).copied() == Some(SIDE_LEFT) {
            left_branches.push(cid);
        } else {
            right_branches.push(cid);
        }
    }

    for (side_branches, dir) in [(&right_branches, 1.0_f64), (&left_branches, -1.0_f64)] {
        if side_branches.is_empty() {
            continue;
        }
        // Compute max horizontal extent needed on this side to adapt horizontal gap cleanly.
        let mut max_depth_on_side = 1usize;
        let mut depth_max_w: HashMap<usize, f64> = HashMap::new();
        let mut stack: Vec<ShapeId> = side_branches.to_vec();
        let mut seen = HashSet::new();
        while let Some(u) = stack.pop() {
            if !seen.insert(u) {
                continue;
            }
            let d = tree.depth_of.get(&u).copied().unwrap_or(1);
            max_depth_on_side = max_depth_on_side.max(d);
            let (uw, _) = page
                .shape(u)
                .map(|s| safe_shape_dims(s, CHILD_W_IN, CHILD_H_IN))
                .unwrap_or((CHILD_W_IN, CHILD_H_IN));
            let entry = depth_max_w.entry(d).or_insert(0.0);
            if uw > *entry {
                *entry = uw;
            }
            if let Some(kids) = tree.children.get(&u) {
                stack.extend_from_slice(kids);
            }
        }
        let avail_x = if dir > 0.0 {
            (page_w - margin - (root_x + root_w * 0.5)).max(0.5)
        } else {
            ((root_x - root_w * 0.5) - margin).max(0.5)
        };
        let total_node_w: f64 = (1..=max_depth_on_side)
            .map(|d| depth_max_w.get(&d).copied().unwrap_or(CHILD_W_IN))
            .sum();
        let gap_x = if max_depth_on_side > 0 {
            let room = (avail_x - total_node_w) / (max_depth_on_side as f64);
            room.clamp(0.18, LEVEL_GAP_X_IN)
        } else {
            LEVEL_GAP_X_IN
        };

        // Compute subtree spans with comfortable spacing; compact if taller than usable page.
        let mut memo = HashMap::new();
        let mut active = HashSet::new();
        let gap_y = if side_branches.len() > 3 {
            CHILD_GAP_Y_IN
        } else {
            BRANCH_GAP_Y_IN
        };
        let raw_total_h: f64 = side_branches
            .iter()
            .map(|&b| compute_subtree_span(b, page, tree, gap_y, &mut memo, &mut active))
            .sum();
        let y_scale = if raw_total_h > usable_h && raw_total_h > 1e-6 {
            usable_h / raw_total_h
        } else {
            1.0
        };
        let total_h = raw_total_h * y_scale;
        let top_y = (root_y + total_h * 0.5).min(page_h - margin);
        let top_y = if top_y - total_h < margin {
            (margin + total_h).min(page_h - margin)
        } else {
            top_y
        };

        let mut cursor_y = top_y;
        let parent_edge_x = root_x + dir * (root_w * 0.5);
        for &bid in side_branches {
            let span = memo.get(&bid).copied().unwrap_or(BRANCH_H_IN + gap_y) * y_scale;
            place_subtree(
                bid,
                parent_edge_x,
                cursor_y,
                span,
                dir,
                gap_x,
                y_scale,
                page,
                page_w,
                page_h,
                tree,
                &memo,
                &mut positions,
                &mut HashSet::new(),
            );
            cursor_y -= span;
        }
    }

    positions
}

#[allow(clippy::too_many_arguments)]
fn place_subtree(
    nid: ShapeId,
    parent_edge_x: f64,
    slot_top_y: f64,
    slot_h: f64,
    dir: f64,
    gap_x: f64,
    y_scale: f64,
    page: &Page,
    page_w: f64,
    page_h: f64,
    tree: &MindMapTree,
    memo: &HashMap<ShapeId, f64>,
    positions: &mut HashMap<ShapeId, (f64, f64)>,
    visited: &mut HashSet<ShapeId>,
) {
    if !visited.insert(nid) {
        return;
    }
    let (w, h) = page
        .shape(nid)
        .map(|s| safe_shape_dims(s, CHILD_W_IN, CHILD_H_IN))
        .unwrap_or((CHILD_W_IN, CHILD_H_IN));
    let raw_cx = parent_edge_x + dir * (gap_x + w * 0.5);
    let raw_cy = slot_top_y - slot_h * 0.5;
    let (cx, cy) = clamp_center_to_page(raw_cx, raw_cy, w, h, page_w, page_h);
    positions.insert(nid, (cx, cy));

    let Some(kids) = tree.children.get(&nid) else {
        return;
    };
    if kids.is_empty() {
        return;
    }

    let kids_total: f64 = kids
        .iter()
        .map(|k| memo.get(k).copied().unwrap_or(CHILD_H_IN + CHILD_GAP_Y_IN) * y_scale)
        .sum();
    let mut cursor_y = slot_top_y - ((slot_h - kids_total).max(0.0) * 0.5);
    let my_edge_x = cx + dir * (w * 0.5);

    for &kid in kids {
        let kspan = memo
            .get(&kid)
            .copied()
            .unwrap_or(CHILD_H_IN + CHILD_GAP_Y_IN)
            * y_scale;
        place_subtree(
            kid,
            my_edge_x,
            cursor_y,
            kspan,
            dir,
            gap_x,
            y_scale,
            page,
            page_w,
            page_h,
            tree,
            memo,
            positions,
            visited,
        );
        cursor_y -= kspan;
    }
}

/// Finds every 1D connector glued between a parent and child in `tree`, returning
/// `(connector_id, parent_id, child_id)`.
fn find_tree_connectors(page: &Page, tree: &MindMapTree) -> Vec<(ShapeId, ShapeId, ShapeId)> {
    let mut begin_to: HashMap<ShapeId, ShapeId> = HashMap::new();
    let mut end_to: HashMap<ShapeId, ShapeId> = HashMap::new();
    for c in &page.connects {
        if c.from_part == FROM_PART_BEGIN {
            begin_to.insert(c.from_sheet, c.to_sheet);
        } else if c.from_part == FROM_PART_END {
            end_to.insert(c.from_sheet, c.to_sheet);
        }
    }

    let mut edges = Vec::new();
    for (&conn_id, &from_id) in &begin_to {
        let Some(&to_id) = end_to.get(&conn_id) else {
            continue;
        };
        if let Some(kids) = tree.children.get(&from_id) {
            if kids.contains(&to_id) {
                edges.push((conn_id, from_id, to_id));
            }
        }
    }
    edges.sort_by_key(|&(cid, _, _)| cid);
    edges
}

/// Builds an atomic, undoable [`DiagramOp`] transaction creating a balanced radial Mind Map
/// with a pill central topic and 4 color-coded branches (2 right, 2 left) joined by smooth
/// curved Bézier connectors (`LineRouteExt::Curved`).
pub fn create_mind_map_ops(
    doc: &Diagram,
    page_idx: usize,
    root_title: &str,
) -> Result<Vec<DiagramOp>, String> {
    let page = doc
        .pages
        .get(page_idx)
        .ok_or_else(|| format!("page index {page_idx} out of range"))?;
    let clean_title = validate_label(root_title, "mind map root title")?;
    let title = if clean_title.is_empty() {
        "Central Topic".to_string()
    } else {
        clean_title
    };

    // 1 root + 4 branches + 4 curved connectors = 9 shapes; 8 connects.
    if page.shapes.len().saturating_add(9) > MAX_SHAPES_PER_PAGE {
        return Err("creating mind map would exceed MAX_SHAPES_PER_PAGE".into());
    }
    if page.connects.len().saturating_add(8) > MAX_CONNECTS {
        return Err("creating mind map would exceed MAX_CONNECTS".into());
    }

    let (page_w, page_h) = safe_page_dims(page);
    let mut alloc = IdAlloc::new(doc, page);
    let root_id = alloc.alloc()?;

    let root = build_root_shape(root_id, page_w * 0.5, page_h * 0.5, &title);

    let default_branches: [(&str, &str, &str); 4] = [
        ("Strategy", SIDE_RIGHT, BRANCH_PALETTE[0].hex),
        ("Execution", SIDE_RIGHT, BRANCH_PALETTE[1].hex),
        ("Research", SIDE_LEFT, BRANCH_PALETTE[2].hex),
        ("Metrics", SIDE_LEFT, BRANCH_PALETTE[3].hex),
    ];

    // Assemble in a simulated page so the exact same radial layout engine positions every node
    // and routes every smooth curved Bézier connector.
    let mut sim_page = page.clone();
    sim_page.add_shape(root);

    let mut branch_ids = Vec::with_capacity(4);
    let mut conn_specs: Vec<(ShapeId, ShapeId, &str, &str)> = Vec::with_capacity(4);

    for (idx, &(label, side, hex)) in default_branches.iter().enumerate() {
        let bid = alloc.alloc()?;
        let cid = alloc.alloc()?;
        // Seed descending Y so initial top-to-bottom order matches `default_branches`.
        let seed_y = page_h * 0.5 + (2.0 - idx as f64);
        let seed_x = if side == SIDE_LEFT {
            page_w * 0.5 - 2.2
        } else {
            page_w * 0.5 + 2.2
        };
        let bshape =
            build_branch_or_child_shape(bid, seed_x, seed_y, label, ROLE_BRANCH, root_id, side, hex);
        sim_page.add_shape(bshape);
        branch_ids.push((bid, side, hex));
        conn_specs.push((cid, bid, side, hex));
    }

    let tree = collect_mind_map_tree(&sim_page, root_id)?;
    let positions = layout_tree_positions(&sim_page, &tree);
    for (&nid, &(cx, cy)) in &positions {
        if let Some(s) = sim_page.shape_mut(nid) {
            s.xform.pin_x = cx;
            s.xform.pin_y = cy;
        }
    }

    let page_id = page.id;
    let mut z_cursor = page.top_level.len();
    let mut connect_idx = page.connects.len();
    let mut ops: Vec<DiagramOp> = Vec::with_capacity(18);

    // Insert curved connectors underneath nodes so node pills sit cleanly on top of curve ends.
    let root_final = sim_page
        .shape(root_id)
        .cloned()
        .ok_or_else(|| "internal error: root missing from simulated page".to_string())?;
    for &(cid, bid, side, hex) in &conn_specs {
        let branch_final = sim_page
            .shape(bid)
            .ok_or_else(|| "internal error: branch missing from simulated page".to_string())?;
        let conn = build_curved_connector(cid, &root_final, branch_final, side, hex, true);
        ops.push(DiagramOp::InsertShape {
            page_id,
            shape: Box::new(conn),
            parent: None,
            z_index: z_cursor,
        });
        z_cursor += 1;
    }

    // Insert root and branch nodes.
    ops.push(DiagramOp::InsertShape {
        page_id,
        shape: Box::new(root_final),
        parent: None,
        z_index: z_cursor,
    });
    z_cursor += 1;

    for &(bid, _, _) in &branch_ids {
        let bshape = sim_page
            .shape(bid)
            .cloned()
            .ok_or_else(|| "internal error: branch missing from simulated page".to_string())?;
        ops.push(DiagramOp::InsertShape {
            page_id,
            shape: Box::new(bshape),
            parent: None,
            z_index: z_cursor,
        });
        z_cursor += 1;
    }

    // Glue connectors to root and branch shapes.
    for &(cid, bid, _, _) in &conn_specs {
        for connect in edge_connects(cid, root_id, bid) {
            ops.push(DiagramOp::InsertConnect {
                page_id,
                index: connect_idx,
                connect,
            });
            connect_idx += 1;
        }
    }

    ops.push(DiagramOp::SetNextId {
        next_id: alloc.next_id,
    });
    Ok(ops)
}

/// Recomputes non-overlapping radial positions and smooth curved Bézier connectors for the
/// Mind Map containing `node_id` on `doc.pages[page_idx]`.
pub fn relayout_mind_map_ops(
    doc: &Diagram,
    page_idx: usize,
    node_id: ShapeId,
) -> Result<Vec<DiagramOp>, String> {
    let page = doc
        .pages
        .get(page_idx)
        .ok_or_else(|| format!("page index {page_idx} out of range"))?;
    let root_id = find_mind_map_root(page, node_id)?;
    let tree = collect_mind_map_tree(page, root_id)?;
    let positions = layout_tree_positions(page, &tree);

    let mut sim_page = page.clone();
    let mut ops = Vec::new();
    for &nid in &tree.nodes {
        let Some(&(cx, cy)) = positions.get(&nid) else {
            continue;
        };
        let Some(orig) = page.shape(nid) else {
            continue;
        };
        let needs_update = !orig.xform.is_finite()
            || (orig.xform.pin_x - cx).abs() > 1e-6
            || (orig.xform.pin_y - cy).abs() > 1e-6;
        if needs_update {
            let (fallback_w, fallback_h) = if mind_map_role(orig) == Some(ROLE_ROOT) {
                (ROOT_W_IN, ROOT_H_IN)
            } else if mind_map_role(orig) == Some(ROLE_BRANCH) {
                (BRANCH_W_IN, BRANCH_H_IN)
            } else {
                (CHILD_W_IN, CHILD_H_IN)
            };
            let (safe_w, safe_h) = safe_shape_dims(orig, fallback_w, fallback_h);
            let mut next_xf = orig.xform;
            next_xf.pin_x = cx;
            next_xf.pin_y = cy;
            if !next_xf.width.is_finite() || next_xf.width <= 0.05 {
                next_xf.width = safe_w;
            }
            if !next_xf.height.is_finite() || next_xf.height <= 0.05 {
                next_xf.height = safe_h;
            }
            if !next_xf.loc_pin_x.is_finite() {
                next_xf.loc_pin_x = next_xf.width * 0.5;
            }
            if !next_xf.loc_pin_y.is_finite() {
                next_xf.loc_pin_y = next_xf.height * 0.5;
            }
            if !next_xf.angle.is_finite() {
                next_xf.angle = 0.0;
            }
            if let Some(s) = sim_page.shape_mut(nid) {
                s.xform = next_xf;
            }
            ops.push(DiagramOp::SetShapeXform {
                page_id: page.id,
                shape_id: nid,
                xform: next_xf,
            });
        }
    }

    for (conn_id, pid, cid) in find_tree_connectors(&sim_page, &tree) {
        let (Some(parent), Some(child), Some(orig_conn)) = (
            sim_page.shape(pid),
            sim_page.shape(cid),
            page.shape(conn_id),
        ) else {
            continue;
        };
        let side = tree.node_side.get(&cid).copied().unwrap_or(SIDE_RIGHT);
        let mut updated = orig_conn.clone();
        update_curved_connector_geom(&mut updated, parent, child, side);
        if updated != *orig_conn {
            ops.push(DiagramOp::SetShape {
                page_id: page.id,
                shape: Box::new(updated),
            });
        }
    }

    Ok(ops)
}

/// Adds a child node under `parent_id`, inheriting its branch accent hue and side (or picking
/// the balanced side and next palette hue when `parent_id` is the central root), connects it
/// with a smooth curved Bézier connector, and relayouts the Mind Map so siblings stay cleanly
/// spaced without overlap — all in one atomic undoable transaction.
pub fn add_mind_map_child_ops(
    doc: &Diagram,
    page_idx: usize,
    parent_id: ShapeId,
    label: &str,
) -> Result<(ShapeId, Vec<DiagramOp>), String> {
    let page = doc
        .pages
        .get(page_idx)
        .ok_or_else(|| format!("page index {page_idx} out of range"))?;
    let parent = page
        .shape(parent_id)
        .ok_or_else(|| format!("parent shape {parent_id} not found on page {page_idx}"))?;
    if !is_mind_map_shape(parent) {
        return Err(format!("shape {parent_id} is not a mind map node"));
    }

    let clean_label = validate_label(label, "mind map node label")?;
    let node_label = if clean_label.is_empty() {
        "Topic".to_string()
    } else {
        clean_label
    };

    let root_id = find_mind_map_root(page, parent_id)?;
    let existing_tree = collect_mind_map_tree(page, root_id)?;
    if existing_tree.nodes.len() >= MAX_MINDMAP_NODES {
        return Err(format!(
            "mind map already at MAX_MINDMAP_NODES ({MAX_MINDMAP_NODES})"
        ));
    }
    let parent_depth = existing_tree
        .depth_of
        .get(&parent_id)
        .copied()
        .ok_or_else(|| {
            format!(
                "mind map node {parent_id} exceeds MAX_MINDMAP_DEPTH ({MAX_MINDMAP_DEPTH}) or is unreachable from root"
            )
        })?;
    if parent_depth >= MAX_MINDMAP_DEPTH {
        return Err(format!(
            "mind map depth limit ({MAX_MINDMAP_DEPTH}) reached"
        ));
    }

    if page.shapes.len().saturating_add(2) > MAX_SHAPES_PER_PAGE {
        return Err("adding mind map child would exceed MAX_SHAPES_PER_PAGE".into());
    }
    if page.connects.len().saturating_add(2) > MAX_CONNECTS {
        return Err("adding mind map child would exceed MAX_CONNECTS".into());
    }

    let is_parent_root = mind_map_role(parent) == Some(ROLE_ROOT);
    let (role, side, color_hex) = if is_parent_root {
        let root_kids = existing_tree
            .children
            .get(&root_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let right_count = root_kids
            .iter()
            .filter(|&&cid| existing_tree.node_side.get(&cid).copied() != Some(SIDE_LEFT))
            .count();
        let left_count = root_kids.len().saturating_sub(right_count);
        let chosen_side = if right_count <= left_count {
            SIDE_RIGHT
        } else {
            SIDE_LEFT
        };
        let pal = BRANCH_PALETTE[root_kids.len() % BRANCH_PALETTE.len()];
        (ROLE_BRANCH, chosen_side, pal.hex.to_string())
    } else {
        let inherited_side = existing_tree
            .node_side
            .get(&parent_id)
            .copied()
            .or_else(|| mind_map_side(parent))
            .unwrap_or(SIDE_RIGHT);
        let inherited_color = mind_map_color_hex(parent)
            .unwrap_or(BRANCH_PALETTE[0].hex)
            .to_string();
        (ROLE_CHILD, inherited_side, inherited_color)
    };

    let mut alloc = IdAlloc::new(doc, page);
    let new_node_id = alloc.alloc()?;
    let new_conn_id = alloc.alloc()?;

    // Seed below existing siblings so the new node appends cleanly at the bottom of its group.
    let (page_w, page_h) = safe_page_dims(page);
    let safe_parent_x = if parent.xform.pin_x.is_finite() {
        parent.xform.pin_x
    } else {
        page_w * 0.5
    };
    let safe_parent_y = if parent.xform.pin_y.is_finite() {
        parent.xform.pin_y
    } else {
        page_h * 0.5
    };
    let lowest_sibling_y = existing_tree
        .children
        .get(&parent_id)
        .and_then(|kids| {
            kids.iter()
                .filter_map(|&k| page.shape(k).map(|s| s.xform.pin_y))
                .filter(|v| v.is_finite())
                .reduce(f64::min)
        })
        .unwrap_or(safe_parent_y);
    let seed_y = lowest_sibling_y - 1.0;
    let seed_x = if side == SIDE_LEFT {
        safe_parent_x - 2.0
    } else {
        safe_parent_x + 2.0
    };

    let new_node = build_branch_or_child_shape(
        new_node_id,
        seed_x,
        seed_y,
        &node_label,
        role,
        parent_id,
        side,
        &color_hex,
    );
    let new_conn = build_curved_connector(
        new_conn_id,
        parent,
        &new_node,
        side,
        &color_hex,
        is_parent_root,
    );

    // Simulate insertion and run the full radial relayout so every op in the returned
    // transaction is atomic and cleanly undoable.
    let mut sim_doc = doc.clone();
    let page_id = page.id;
    let base_z = page.top_level.len();
    let base_conn = page.connects.len();

    let mut ops = vec![
        DiagramOp::InsertShape {
            page_id,
            shape: Box::new(new_conn),
            parent: None,
            z_index: base_z,
        },
        DiagramOp::InsertShape {
            page_id,
            shape: Box::new(new_node),
            parent: None,
            z_index: base_z + 1,
        },
    ];
    for (idx, connect) in edge_connects(new_conn_id, parent_id, new_node_id)
        .into_iter()
        .enumerate()
    {
        ops.push(DiagramOp::InsertConnect {
            page_id,
            index: base_conn + idx,
            connect,
        });
    }

    for op in ops.clone() {
        let _ = op.apply(&mut sim_doc);
    }

    let relayout_ops = relayout_mind_map_ops(&sim_doc, page_idx, root_id)?;
    ops.extend(relayout_ops);
    ops.push(DiagramOp::SetNextId {
        next_id: alloc.next_id,
    });
    Ok((new_node_id, ops))
}

/// Inserts a sibling node under `node_id`'s parent (cleanly falling back to adding a child if
/// `node_id` is the central root) and rebalances the Mind Map in one atomic undoable transaction.
pub fn add_mind_map_sibling_ops(
    doc: &Diagram,
    page_idx: usize,
    node_id: ShapeId,
    label: &str,
) -> Result<(ShapeId, Vec<DiagramOp>), String> {
    let page = doc
        .pages
        .get(page_idx)
        .ok_or_else(|| format!("page index {page_idx} out of range"))?;
    let node = page
        .shape(node_id)
        .ok_or_else(|| format!("shape {node_id} not found on page {page_idx}"))?;
    if !is_mind_map_shape(node) {
        return Err(format!("shape {node_id} is not a mind map node"));
    }

    if mind_map_role(node) == Some(ROLE_ROOT) {
        return add_mind_map_child_ops(doc, page_idx, node_id, label);
    }

    let parent_id = mind_map_parent(node)
        .ok_or_else(|| format!("mind map node {node_id} is missing {CELL_MINDMAP_PARENT}"))?;
    if parent_id == node_id {
        return Err("cycle detected: mind map node references itself as parent".into());
    }
    // Verify parent chain is acyclic before mutating.
    let _ = find_mind_map_root(page, parent_id)?;
    add_mind_map_child_ops(doc, page_idx, parent_id, label)
}
