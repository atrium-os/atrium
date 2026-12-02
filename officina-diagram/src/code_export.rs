//! Clean-room Diagrams-as-Code serializers for Mermaid (`flowchart`), Graphviz
//! (`digraph`), PlantUML (`@startuml`..`@enduml`), and D2 (`export_d2`).
//!
//! Exports a [`Diagram`] page deterministically to bounded, properly escaped UTF-8
//! Mermaid, Graphviz DOT, PlantUML, or D2 source, preserving:
//! - Containers, Swimlanes, and Lists as nested subgraphs/packages (`subgraph sg_<id>`, `subgraph cluster_<id>`, `package "..." as pkg_<id>`),
//! - Shape geometry and master hints (`rect`, `rounded`, `diamond`, `cylinder`, `circle`, `hexagon`, plus PlantUML `component`/`database`/`actor`/`diamond`/`rectangle`),
//! - Live `<fld>` text resolution via [`crate::shapesheet::resolve_shape_fields`],
//! - Glued 1D connectors with arrow direction, dash style, line weight, colour, and labels,
//! - Solid and gradient-start fills plus stroke colours.
//!
//! All output is strictly bounded to [`MAX_CODE_EXPORT_BYTES`] (`16 MiB`) and sanitizes
//! quotes, newlines, brackets/braces, control characters, and directive/HTML injection tokens.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use crate::model::{
    DashPattern, Diagram, Fill, GeomRow, GeomSection, Page, Rgba, Shape, ShapeId, ShapeKind,
    StructureKind, FROM_PART_BEGIN, FROM_PART_END, MAX_CONNECTS, MAX_GROUP_DEPTH,
    MAX_SHAPES_PER_PAGE,
};
use crate::shapesheet::{resolve_geoms, resolve_shape_fields, resolve_style};

/// Hard ceiling on generated Mermaid / Graphviz DOT output (`16 MiB`).
pub const MAX_CODE_EXPORT_BYTES: usize = 16 << 20;

/// Per-label ceiling (in raw UTF-8 bytes before escaping) to keep output well-behaved.
const MAX_LABEL_BYTES: usize = 4_096;

/// Stroke thickness threshold (points) above which a Mermaid edge is rendered as thick (`==>`).
const THICK_STROKE_PT: f64 = 2.0;

/// Flow layout direction for Mermaid (`TD`/`LR`/`BT`/`RL`) and Graphviz DOT (`rankdir`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FlowDirection {
    #[default]
    TD,
    LR,
    BT,
    RL,
}

impl FlowDirection {
    /// Returns the Mermaid `flowchart` direction keyword.
    pub const fn as_mermaid(self) -> &'static str {
        match self {
            FlowDirection::TD => "TD",
            FlowDirection::LR => "LR",
            FlowDirection::BT => "BT",
            FlowDirection::RL => "RL",
        }
    }

    /// Returns the Graphviz DOT `rankdir` value.
    pub const fn as_dot_rankdir(self) -> &'static str {
        match self {
            FlowDirection::TD => "TB",
            FlowDirection::LR => "LR",
            FlowDirection::BT => "BT",
            FlowDirection::RL => "RL",
        }
    }
}

/// Options controlling Mermaid `flowchart` export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MermaidExportOptions {
    pub dir: FlowDirection,
}

/// Options controlling Graphviz DOT `digraph` export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DotExportOptions {
    pub dir: FlowDirection,
}

/// Exports `doc.pages[page_idx]` as a clean, deterministic Mermaid `flowchart TD` string.
pub fn export_page_mermaid(doc: &Diagram, page_idx: usize) -> String {
    export_page_mermaid_with_options(doc, page_idx, &MermaidExportOptions::default())
}

/// Exports `doc.pages[page_idx]` as a clean, deterministic Mermaid `flowchart` string with custom options.
pub fn export_page_mermaid_with_options(
    doc: &Diagram,
    page_idx: usize,
    opts: &MermaidExportOptions,
) -> String {
    export_page_mermaid_bounded(doc, page_idx, opts, MAX_CODE_EXPORT_BYTES)
}

/// Exports `doc.pages[page_idx]` as a clean, deterministic Graphviz DOT `digraph` string.
pub fn export_page_dot(doc: &Diagram, page_idx: usize) -> String {
    export_page_dot_with_options(doc, page_idx, &DotExportOptions::default())
}

/// Exports `doc.pages[page_idx]` as a clean, deterministic Graphviz DOT `digraph` string with custom options.
pub fn export_page_dot_with_options(
    doc: &Diagram,
    page_idx: usize,
    opts: &DotExportOptions,
) -> String {
    export_page_dot_bounded(doc, page_idx, opts, MAX_CODE_EXPORT_BYTES)
}

/// Exports `doc.pages[page_idx]` as a clean, deterministic PlantUML `@startuml`..`@enduml`
/// string bounded to [`MAX_CODE_EXPORT_BYTES`].
pub fn export_plantuml(doc: &Diagram, page_idx: usize) -> Result<String, String> {
    export_plantuml_bounded(doc, page_idx, MAX_CODE_EXPORT_BYTES)
}

/// Exports `doc.pages[page_idx]` as clean, idiomatic, deterministic D2 source
/// (`direction: right|down`, nested containers `{ ... }`, typed `shape:` kinds,
/// styled fills/strokes, labeled arrows, escaped identifiers & quoted labels)
/// bounded to [`MAX_CODE_EXPORT_BYTES`].
pub fn export_d2(doc: &Diagram, page_idx: usize) -> Result<String, String> {
    export_d2_bounded(doc, page_idx, MAX_CODE_EXPORT_BYTES)
}

// ── Bounded UTF-8 output buffer ──────────────────────────────────────────────

struct BoundedWriter {
    buf: String,
    limit: usize,
    truncated: bool,
}

impl BoundedWriter {
    fn new(limit: usize) -> Self {
        BoundedWriter {
            buf: String::with_capacity(limit.min(4_096)),
            limit,
            truncated: false,
        }
    }

    fn push_str(&mut self, s: &str) -> bool {
        if self.truncated {
            return false;
        }
        if self.buf.len().saturating_add(s.len()) > self.limit {
            self.truncated = true;
            return false;
        }
        self.buf.push_str(s);
        true
    }

    fn finish(self) -> String {
        self.buf
    }
}

// ── Extracted deterministic graph representation ─────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeShapeKind {
    Rect,
    Rounded,
    Diamond,
    Cylinder,
    Circle,
    Hexagon,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlantUmlNodeKind {
    Rectangle,
    Component,
    Database,
    Actor,
    Diamond,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum D2NodeKind {
    Rectangle,
    Cylinder,
    Diamond,
    Oval,
    Person,
    Cloud,
    Hexagon,
}

impl D2NodeKind {
    const fn as_d2_shape(self) -> Option<&'static str> {
        match self {
            D2NodeKind::Rectangle => None,
            D2NodeKind::Cylinder => Some("cylinder"),
            D2NodeKind::Diamond => Some("diamond"),
            D2NodeKind::Oval => Some("oval"),
            D2NodeKind::Person => Some("person"),
            D2NodeKind::Cloud => Some("cloud"),
            D2NodeKind::Hexagon => Some("hexagon"),
        }
    }
}

#[derive(Debug, Clone)]
struct ExportNode {
    label: String,
    kind: NodeShapeKind,
    puml_kind: PlantUmlNodeKind,
    d2_kind: D2NodeKind,
    fill_rgb: Option<u32>,
    stroke_rgb: Option<u32>,
}

#[derive(Debug, Clone)]
struct ExportContainer {
    title: String,
    children: Vec<ShapeId>,
    fill_rgb: Option<u32>,
    stroke_rgb: Option<u32>,
}

#[derive(Debug, Clone)]
struct ExportEdge {
    src: ShapeId,
    dst: ShapeId,
    label: String,
    has_begin: bool,
    has_end: bool,
    is_dashed: bool,
    is_thick: bool,
    width_pt: f64,
    stroke_rgb: Option<u32>,
}

struct PageGraph {
    /// Ordered top-level items (containers and standalone 2D nodes).
    roots: Vec<ShapeId>,
    nodes: BTreeMap<ShapeId, ExportNode>,
    containers: BTreeMap<ShapeId, ExportContainer>,
    edges: Vec<ExportEdge>,
}

fn is_container_kind(kind: &StructureKind) -> bool {
    matches!(
        kind,
        StructureKind::Container { .. } | StructureKind::Swimlane { .. } | StructureKind::List { .. }
    )
}

fn rgba_to_rgb24(c: Rgba) -> u32 {
    (c >> 8) & 0x00FF_FFFF
}

fn format_hex_rgb(rgb24: u32) -> String {
    format!("#{:06x}", rgb24 & 0x00FF_FFFF)
}

fn extract_fill_stroke_colors(doc: &Diagram, shape: &Shape) -> (Option<u32>, Option<u32>) {
    let style = resolve_style(doc, shape, None);
    let visible_rgb = |c: Rgba| -> Option<u32> { ((c & 0xFF) > 0).then(|| rgba_to_rgb24(c)) };
    let fill_rgb = match &style.fill {
        Fill::Solid(c) => visible_rgb(c.resolve(&doc.theme, &doc.palette)),
        Fill::Linear { stops, .. } | Fill::Radial { stops, .. } => stops
            .first()
            .and_then(|s| visible_rgb(s.color.resolve(&doc.theme, &doc.palette))),
        Fill::Hatch { bg: Some(c), .. } => visible_rgb(c.resolve(&doc.theme, &doc.palette)),
        _ => None,
    };
    let stroke_rgb = if style.stroke.width_pt.is_finite() && style.stroke.width_pt > 0.0 {
        style
            .stroke
            .color
            .and_then(|c| visible_rgb(c.resolve(&doc.theme, &doc.palette)))
    } else {
        None
    };
    (fill_rgb, stroke_rgb)
}

fn resolved_shape_label(doc: &Diagram, page: &Page, page_idx: usize, shape: &Shape) -> String {
    let text = resolve_shape_fields(doc, page_idx, shape).plain_string();
    let trimmed = text.trim();
    if !trimmed.is_empty() {
        return trimmed.to_string();
    }
    // For non-container groups whose own text is empty, collect child text deterministically.
    if shape.kind == ShapeKind::Group && !is_container_kind(&shape.structure.kind) {
        let mut parts = Vec::new();
        let mut seen = BTreeSet::new();
        collect_group_text(doc, page, page_idx, shape, 0, &mut seen, &mut parts);
        if !parts.is_empty() {
            return parts.join(" ");
        }
    }
    let name = shape.name.trim();
    if !name.is_empty() {
        name.to_string()
    } else {
        format!("Shape {}", shape.id)
    }
}

fn collect_group_text(
    doc: &Diagram,
    page: &Page,
    page_idx: usize,
    group: &Shape,
    depth: usize,
    seen: &mut BTreeSet<ShapeId>,
    out: &mut Vec<String>,
) {
    if depth >= MAX_GROUP_DEPTH || out.len() >= 16 {
        return;
    }
    for &cid in &group.children {
        if !seen.insert(cid) {
            continue;
        }
        let Some(child) = page.shape(cid) else {
            continue;
        };
        let t = resolve_shape_fields(doc, page_idx, child).plain_string();
        let tr = t.trim();
        if !tr.is_empty() {
            out.push(tr.to_string());
        }
        if child.kind == ShapeKind::Group {
            collect_group_text(doc, page, page_idx, child, depth + 1, seen, out);
        }
    }
}

fn classify_node_shape(doc: &Diagram, shape: &Shape) -> NodeShapeKind {
    let geoms = resolve_geoms(doc, shape, None);

    // 1. Explicit OOXML preset geometry hints.
    for g in &geoms {
        if g.no_show || g.del {
            continue;
        }
        for row in &g.rows {
            if let GeomRow::Preset { name, .. } = row {
                let lower = name.to_ascii_lowercase();
                if lower.contains("diamond") || lower.contains("decision") {
                    return NodeShapeKind::Diamond;
                }
                if lower == "can" || lower.contains("cylinder") || lower.contains("magneticdisk") {
                    return NodeShapeKind::Cylinder;
                }
                if lower.contains("ellipse") || lower.contains("oval") || lower.contains("circle") || lower.contains("connector") {
                    return NodeShapeKind::Circle;
                }
                if lower.contains("hexagon") || lower.contains("preparation") {
                    return NodeShapeKind::Hexagon;
                }
                if lower.contains("round") || lower.contains("terminator") || lower.contains("alternateprocess") {
                    return NodeShapeKind::Rounded;
                }
            }
        }
    }

    // 2. Master name and shape name hints.
    let master_name = shape
        .master_id
        .and_then(|mid| doc.master(mid))
        .map(|m| m.name.as_str())
        .unwrap_or("");
    for candidate in [master_name, shape.name.as_str()] {
        if candidate.is_empty() {
            continue;
        }
        if let Some(kind) = classify_by_name(candidate) {
            return kind;
        }
    }

    // 3. Geometric structure inspection (works for hand-built shapes without masters).
    if let Some(kind) = classify_by_geometry(&geoms, shape.xform.width, shape.xform.height) {
        return kind;
    }

    // 4. Stroke corner rounding hint (`Rounding > 0`).
    let style = resolve_style(doc, shape, None);
    if style.stroke.rounding_in.is_finite() && style.stroke.rounding_in > 1e-4 {
        return NodeShapeKind::Rounded;
    }

    NodeShapeKind::Rect
}

fn classify_by_name(raw: &str) -> Option<NodeShapeKind> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("decision") || lower.contains("diamond") || lower.contains("gateway") || lower.contains("rhombus") {
        return Some(NodeShapeKind::Diamond);
    }
    if lower.contains("database") || lower.contains("cylinder") || lower.contains("storage") || lower.contains("magnetic disk") {
        return Some(NodeShapeKind::Cylinder);
    }
    if lower.contains("hexagon") || lower.contains("preparation") {
        return Some(NodeShapeKind::Hexagon);
    }
    if lower.contains("terminator") || lower.contains("rounded") || lower.contains("stadium") || lower.contains("pill") || lower.contains("start/end") {
        return Some(NodeShapeKind::Rounded);
    }
    if lower.contains("circle") || lower.contains("ellipse") || lower.contains("oval") || lower.contains("start event") || lower.contains("end event") || lower.contains("intermediate event") || lower.contains("on-page") {
        return Some(NodeShapeKind::Circle);
    }
    None
}

fn classify_by_geometry(geoms: &[GeomSection], width: f64, height: f64) -> Option<NodeShapeKind> {
    let visible: Vec<&GeomSection> = geoms.iter().filter(|g| !g.no_show && !g.del && !g.rows.is_empty()).collect();
    let first = *visible.first()?;

    // Standalone Ellipse row -> Circle.
    if first.rows.iter().any(|r| matches!(r, GeomRow::Ellipse { .. })) {
        return Some(NodeShapeKind::Circle);
    }

    // Cylinder heuristic: closed curved body + top-rim detail section (matching built-in cylinder/database stencil).
    if visible.len() >= 2 {
        let body_cubics = first.rows.iter().filter(|r| matches!(r, GeomRow::RelCubBezTo { .. })).count();
        let body_lines = first.rows.iter().filter(|r| matches!(r, GeomRow::RelLineTo { .. })).count();
        let rim = visible[1];
        let rim_cubics = rim.rows.iter().filter(|r| matches!(r, GeomRow::RelCubBezTo { .. })).count();
        if body_cubics == 4 && body_lines == 2 && rim.no_fill && rim_cubics == 2 {
            return Some(NodeShapeKind::Cylinder);
        }
    }

    // Rounded rectangle / stadium heuristic: 4 lines + 4 cubic corners (or 4 arcs).
    let cubics = first.rows.iter().filter(|r| matches!(r, GeomRow::RelCubBezTo { .. })).count();
    let arcs = first.rows.iter().filter(|r| matches!(r, GeomRow::ArcTo { .. } | GeomRow::EllipticalArcTo { .. } | GeomRow::RelEllipticalArcTo { .. })).count();
    let lines = first.rows.iter().filter(|r| matches!(r, GeomRow::RelLineTo { .. } | GeomRow::LineTo { .. })).count();
    if (cubics == 4 || arcs == 4) && lines == 4 && first.rows.len() <= 10 {
        return Some(NodeShapeKind::Rounded);
    }

    // Pure polygon inspection: normalize vertices into `[0, 1] x [0, 1]`.
    let w = if width.is_finite() && width.abs() > 1e-6 { width.abs() } else { 1.0 };
    let h = if height.is_finite() && height.abs() > 1e-6 { height.abs() } else { 1.0 };
    let mut pts: Vec<(f64, f64)> = Vec::new();
    for row in &first.rows {
        let p = match *row {
            GeomRow::RelMoveTo { x, y } | GeomRow::RelLineTo { x, y } => Some((x, y)),
            GeomRow::MoveTo { x, y } | GeomRow::LineTo { x, y } => Some((x / w, y / h)),
            _ => return None,
        };
        if let Some((px, py)) = p {
            if !px.is_finite() || !py.is_finite() {
                return None;
            }
            pts.push((px, py));
        }
    }
    // Strip closing duplicate vertex.
    if pts.len() >= 2 {
        let first_p = pts[0];
        if let Some(&last_p) = pts.last() {
            if (first_p.0 - last_p.0).abs() < 1e-4 && (first_p.1 - last_p.1).abs() < 1e-4 {
                pts.pop();
            }
        }
    }
    if pts.len() == 4 {
        // Diamond: vertices lie near the 4 edge midpoints `(0.5, 0)`, `(1, 0.5)`, `(0.5, 1)`, `(0, 0.5)`.
        let midpoints = [(0.5, 0.0), (1.0, 0.5), (0.5, 1.0), (0.0, 0.5)];
        let is_diamond = midpoints.iter().all(|&(mx, my)| {
            pts.iter().any(|&(px, py)| (px - mx).abs() < 0.08 && (py - my).abs() < 0.08)
        });
        if is_diamond {
            return Some(NodeShapeKind::Diamond);
        }
    } else if pts.len() == 6 {
        return Some(NodeShapeKind::Hexagon);
    }
    None
}

fn extract_page_graph(doc: &Diagram, page_idx: usize) -> Option<PageGraph> {
    let page = doc.pages.get(page_idx)?;

    // Build deterministic ordered list of top-level shape IDs (capped at `MAX_SHAPES_PER_PAGE`).
    let mut ordered_top: Vec<ShapeId> = Vec::new();
    let mut top_seen: BTreeSet<ShapeId> = BTreeSet::new();
    for &sid in &page.top_level {
        if ordered_top.len() >= MAX_SHAPES_PER_PAGE {
            break;
        }
        if top_seen.insert(sid) {
            ordered_top.push(sid);
        }
    }

    // Track visible 2D candidates (containers + nodes).
    let mut nodes: BTreeMap<ShapeId, ExportNode> = BTreeMap::new();
    let mut containers: BTreeMap<ShapeId, ExportContainer> = BTreeMap::new();
    let mut shape_to_target: BTreeMap<ShapeId, ShapeId> = BTreeMap::new();
    let mut connectors: Vec<ShapeId> = Vec::new();

    for &sid in &ordered_top {
        let Some(s) = page.shape(sid) else {
            continue;
        };
        if s.kind == ShapeKind::Guide {
            continue;
        }
        let (visible, ..) = page.effective_layer_state(&s.layer_members);
        if !visible {
            continue;
        }
        if s.is_1d {
            connectors.push(sid);
            continue;
        }
        let (fill_rgb, stroke_rgb) = extract_fill_stroke_colors(doc, s);
        let label = resolved_shape_label(doc, page, page_idx, s);
        if is_container_kind(&s.structure.kind) {
            containers.insert(
                sid,
                ExportContainer {
                    title: label,
                    children: Vec::new(),
                    fill_rgb,
                    stroke_rgb,
                },
            );
            shape_to_target.insert(sid, sid);
        } else {
            let kind = classify_node_shape(doc, s);
            let puml_kind = classify_plantuml_kind(doc, s, kind);
            let d2_kind = classify_d2_kind(doc, s, kind);
            nodes.insert(
                sid,
                ExportNode {
                    label,
                    kind,
                    puml_kind,
                    d2_kind,
                    fill_rgb,
                    stroke_rgb,
                },
            );
            shape_to_target.insert(sid, sid);
            if s.kind == ShapeKind::Group {
                map_group_descendants(page, s, sid, 0, &mut shape_to_target);
            }
        }
    }

    // Build cycle-free parent ownership for containers / swimlanes / lists.
    let mut child_to_owner: BTreeMap<ShapeId, ShapeId> = BTreeMap::new();
    let container_ids: Vec<ShapeId> = ordered_top
        .iter()
        .copied()
        .filter(|id| containers.contains_key(id))
        .collect();

    for cid in &container_ids {
        let Some(c_shape) = page.shape(*cid) else {
            continue;
        };
        let mut owned = Vec::new();
        for &mid in &c_shape.structure.members {
            if mid == *cid || (!nodes.contains_key(&mid) && !containers.contains_key(&mid)) {
                continue;
            }
            if child_to_owner.contains_key(&mid) {
                continue;
            }
            // Cycle guard: reject if `mid` is already an ancestor of `*cid`.
            if would_create_container_cycle(*cid, mid, &child_to_owner) {
                continue;
            }
            child_to_owner.insert(mid, *cid);
            owned.push(mid);
        }
        if let Some(c) = containers.get_mut(cid) {
            c.children = owned;
        }
    }

    let roots: Vec<ShapeId> = ordered_top
        .iter()
        .copied()
        .filter(|id| (nodes.contains_key(id) || containers.contains_key(id)) && !child_to_owner.contains_key(id))
        .collect();

    // Extract glued 1D connectors as deterministic edges.
    let mut edges: Vec<ExportEdge> = Vec::new();
    for conn_id in connectors {
        if edges.len() >= MAX_CONNECTS {
            break;
        }
        let Some(conn) = page.shape(conn_id) else {
            continue;
        };
        let mut begin_to: Option<ShapeId> = None;
        let mut end_to: Option<ShapeId> = None;
        for c in &page.connects {
            if c.from_sheet != conn_id {
                continue;
            }
            if c.from_part == FROM_PART_BEGIN || c.from_cell.eq_ignore_ascii_case("BeginX") {
                begin_to = Some(c.to_sheet);
            } else if c.from_part == FROM_PART_END || c.from_cell.eq_ignore_ascii_case("EndX") {
                end_to = Some(c.to_sheet);
            }
        }
        let (Some(raw_src), Some(raw_dst)) = (begin_to, end_to) else {
            continue;
        };
        let (Some(&src), Some(&dst)) = (shape_to_target.get(&raw_src), shape_to_target.get(&raw_dst)) else {
            continue;
        };

        let style = resolve_style(doc, conn, None);
        let st = &style.stroke;
        let has_begin = st.begin_arrow > 0;
        let has_end = st.end_arrow > 0;
        let is_dashed = !matches!(st.dash, DashPattern::Solid);
        let width_pt = if st.width_pt.is_finite() && st.width_pt > 0.0 {
            st.width_pt
        } else {
            0.75
        };
        let is_thick = width_pt >= THICK_STROKE_PT;
        let stroke_rgb = st
            .color
            .map(|c| rgba_to_rgb24(c.resolve(&doc.theme, &doc.palette)));
        let raw_label = resolve_shape_fields(doc, page_idx, conn).plain_string();
        let label = raw_label.trim().to_string();

        edges.push(ExportEdge {
            src,
            dst,
            label,
            has_begin,
            has_end,
            is_dashed,
            is_thick,
            width_pt,
            stroke_rgb,
        });
    }

    Some(PageGraph {
        roots,
        nodes,
        containers,
        edges,
    })
}

fn map_group_descendants(
    page: &Page,
    group: &Shape,
    root_id: ShapeId,
    depth: usize,
    map: &mut BTreeMap<ShapeId, ShapeId>,
) {
    if depth >= MAX_GROUP_DEPTH {
        return;
    }
    for &cid in &group.children {
        if map.contains_key(&cid) {
            continue;
        }
        map.insert(cid, root_id);
        if let Some(child) = page.shape(cid) {
            if child.kind == ShapeKind::Group {
                map_group_descendants(page, child, root_id, depth + 1, map);
            }
        }
    }
}

fn would_create_container_cycle(
    parent: ShapeId,
    child: ShapeId,
    child_to_owner: &BTreeMap<ShapeId, ShapeId>,
) -> bool {
    let mut cur = parent;
    for _ in 0..=MAX_GROUP_DEPTH {
        if cur == child {
            return true;
        }
        match child_to_owner.get(&cur) {
            Some(&next) => cur = next,
            None => return false,
        }
    }
    true
}

// ── Escaping / sanitization ──────────────────────────────────────────────────

fn clip_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Sanitizes a label for Mermaid double-quoted strings (`"..."`), neutralizing quotes,
/// newlines, closing brackets/braces, pipe delimiters, HTML tags, `%%` directives, and
/// control characters.
fn escape_mermaid_label(raw: &str) -> String {
    let clipped = clip_utf8(raw, MAX_LABEL_BYTES);
    let mut out = String::with_capacity(clipped.len());
    let mut chars = clipped.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push_str("<br/>");
            }
            '\n' => out.push_str("<br/>"),
            '"' => out.push_str("#quot;"),
            '[' => out.push_str("#91;"),
            ']' => out.push_str("#93;"),
            '{' => out.push_str("#123;"),
            '}' => out.push_str("#125;"),
            '(' => out.push_str("#40;"),
            ')' => out.push_str("#41;"),
            '|' => out.push_str("#124;"),
            '#' => out.push_str("#35;"),
            '%' => out.push_str("#37;"),
            '`' => out.push_str("#96;"),
            '\\' => out.push_str("#92;"),
            ';' => out.push_str("#59;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Escapes a string for Graphviz DOT double-quoted literals (`"..."`).
fn escape_dot_string(raw: &str) -> String {
    let clipped = clip_utf8(raw, MAX_LABEL_BYTES);
    let mut out = String::with_capacity(clipped.len());
    let mut chars = clipped.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push_str("\\n");
            }
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

// ── Mermaid serializer ───────────────────────────────────────────────────────

fn export_page_mermaid_bounded(
    doc: &Diagram,
    page_idx: usize,
    opts: &MermaidExportOptions,
    max_bytes: usize,
) -> String {
    let Some(graph) = extract_page_graph(doc, page_idx) else {
        return String::new();
    };
    let mut w = BoundedWriter::new(max_bytes);
    if !w.push_str(&format!("flowchart {}\n", opts.dir.as_mermaid())) {
        return w.finish();
    }

    let mut emitted_nodes: BTreeSet<ShapeId> = BTreeSet::new();
    let mut emitted_containers: BTreeSet<ShapeId> = BTreeSet::new();

    for &root_id in &graph.roots {
        if w.truncated {
            break;
        }
        emit_mermaid_item(
            &graph,
            root_id,
            1,
            &mut emitted_nodes,
            &mut emitted_containers,
            &mut w,
        );
    }

    // Emit glued 1D connector edges.
    for edge in &graph.edges {
        if w.truncated {
            break;
        }
        let src_ref = mermaid_endpoint_ref(&graph, edge.src, &emitted_nodes, &emitted_containers);
        let dst_ref = mermaid_endpoint_ref(&graph, edge.dst, &emitted_nodes, &emitted_containers);
        let (Some(src_name), Some(dst_name)) = (src_ref, dst_ref) else {
            continue;
        };

        let (a_name, b_name, arrow) = if edge.has_begin && edge.has_end {
            let arr = if edge.is_dashed {
                "<-.->"
            } else if edge.is_thick {
                "<==>"
            } else {
                "<-->"
            };
            (src_name, dst_name, arr)
        } else if !edge.has_begin && !edge.has_end {
            let arr = if edge.is_dashed {
                "-.-"
            } else if edge.is_thick {
                "==="
            } else {
                "---"
            };
            (src_name, dst_name, arr)
        } else if edge.has_begin && !edge.has_end {
            // Mermaid has no `<--` arrow; swap endpoints to preserve visual arrow direction.
            let arr = if edge.is_dashed {
                "-.->"
            } else if edge.is_thick {
                "==>"
            } else {
                "-->"
            };
            (dst_name, src_name, arr)
        } else {
            let arr = if edge.is_dashed {
                "-.->"
            } else if edge.is_thick {
                "==>"
            } else {
                "-->"
            };
            (src_name, dst_name, arr)
        };

        let line = if edge.label.is_empty() {
            format!("    {a_name} {arrow} {b_name}\n")
        } else {
            let esc = escape_mermaid_label(&edge.label);
            format!("    {a_name} {arrow}|\"{esc}\"| {b_name}\n")
        };
        w.push_str(&line);
    }

    // Emit deterministic `style` lines for exported nodes with solid/gradient-start fills.
    for &nid in &emitted_nodes {
        if w.truncated {
            break;
        }
        let Some(node) = graph.nodes.get(&nid) else {
            continue;
        };
        if let Some(fill) = node.fill_rgb {
            let fill_hex = format_hex_rgb(fill);
            let line = if let Some(stroke) = node.stroke_rgb {
                format!("    style n{nid} fill:{fill_hex},stroke:{}\n", format_hex_rgb(stroke))
            } else {
                format!("    style n{nid} fill:{fill_hex}\n")
            };
            w.push_str(&line);
        }
    }

    w.finish()
}

fn mermaid_endpoint_ref(
    graph: &PageGraph,
    id: ShapeId,
    emitted_nodes: &BTreeSet<ShapeId>,
    emitted_containers: &BTreeSet<ShapeId>,
) -> Option<String> {
    if emitted_nodes.contains(&id) && graph.nodes.contains_key(&id) {
        Some(format!("n{id}"))
    } else if emitted_containers.contains(&id) && graph.containers.contains_key(&id) {
        Some(format!("sg_{id}"))
    } else {
        None
    }
}

fn emit_mermaid_item(
    graph: &PageGraph,
    id: ShapeId,
    indent_level: usize,
    emitted_nodes: &mut BTreeSet<ShapeId>,
    emitted_containers: &mut BTreeSet<ShapeId>,
    w: &mut BoundedWriter,
) {
    if w.truncated || indent_level > MAX_GROUP_DEPTH + 1 {
        return;
    }
    let indent = "    ".repeat(indent_level);
    if let Some(c) = graph.containers.get(&id) {
        if !emitted_containers.insert(id) {
            return;
        }
        let title = escape_mermaid_label(&c.title);
        if !w.push_str(&format!("{indent}subgraph sg_{id}[\"{title}\"]\n")) {
            return;
        }
        for &child_id in &c.children {
            if w.truncated {
                break;
            }
            emit_mermaid_item(
                graph,
                child_id,
                indent_level + 1,
                emitted_nodes,
                emitted_containers,
                w,
            );
        }
        let _ = w.push_str(&format!("{indent}end\n"));
        return;
    }
    if let Some(node) = graph.nodes.get(&id) {
        if !emitted_nodes.insert(id) {
            return;
        }
        let label = escape_mermaid_label(&node.label);
        let line = match node.kind {
            NodeShapeKind::Rect => format!("{indent}n{id}[\"{label}\"]\n"),
            NodeShapeKind::Rounded => format!("{indent}n{id}([\"{label}\"])\n"),
            NodeShapeKind::Diamond => format!("{indent}n{id}{{\"{label}\"}}\n"),
            NodeShapeKind::Cylinder => format!("{indent}n{id}[(\"{label}\")]\n"),
            NodeShapeKind::Circle => format!("{indent}n{id}((\"{label}\"))\n"),
            NodeShapeKind::Hexagon => format!("{indent}n{id}{{{{\"{label}\"}}}}\n"),
        };
        let _ = w.push_str(&line);
    }
}

// ── Graphviz DOT serializer ──────────────────────────────────────────────────

fn export_page_dot_bounded(
    doc: &Diagram,
    page_idx: usize,
    opts: &DotExportOptions,
    max_bytes: usize,
) -> String {
    let Some(page) = doc.pages.get(page_idx) else {
        return String::new();
    };
    let Some(graph) = extract_page_graph(doc, page_idx) else {
        return String::new();
    };
    let mut w = BoundedWriter::new(max_bytes);
    let page_title = if page.name.trim().is_empty() {
        "diagram"
    } else {
        page.name.trim()
    };
    let esc_title = escape_dot_string(page_title);
    if !w.push_str(&format!(
        "digraph \"{esc_title}\" {{\n    rankdir={};\n",
        opts.dir.as_dot_rankdir()
    )) {
        return w.finish();
    }

    let mut emitted_nodes: BTreeSet<ShapeId> = BTreeSet::new();
    let mut emitted_containers: BTreeSet<ShapeId> = BTreeSet::new();

    for &root_id in &graph.roots {
        if w.truncated {
            break;
        }
        emit_dot_item(
            &graph,
            root_id,
            1,
            &mut emitted_nodes,
            &mut emitted_containers,
            &mut w,
        );
    }

    for edge in &graph.edges {
        if w.truncated {
            break;
        }
        let Some(src_nid) = resolve_dot_node(&graph, edge.src, &emitted_nodes, 0) else {
            continue;
        };
        let Some(dst_nid) = resolve_dot_node(&graph, edge.dst, &emitted_nodes, 0) else {
            continue;
        };

        let mut attrs: Vec<String> = Vec::new();
        if !edge.label.is_empty() {
            attrs.push(format!("label=\"{}\"", escape_dot_string(&edge.label)));
        }
        if edge.is_dashed {
            attrs.push("style=dashed".to_string());
        }
        if edge.is_thick {
            attrs.push(format!("penwidth={:.2}", edge.width_pt));
        }
        if edge.has_begin && edge.has_end {
            attrs.push("dir=both".to_string());
        } else if !edge.has_begin && !edge.has_end {
            attrs.push("dir=none".to_string());
        } else if edge.has_begin && !edge.has_end {
            attrs.push("dir=back".to_string());
        }
        if let Some(rgb) = edge.stroke_rgb {
            attrs.push(format!("color=\"{}\"", format_hex_rgb(rgb)));
        }

        let mut line = format!("    n{src_nid} -> n{dst_nid}");
        if !attrs.is_empty() {
            let _ = write!(line, " [{}]", attrs.join(", "));
        }
        line.push_str(";\n");
        w.push_str(&line);
    }

    let _ = w.push_str("}\n");
    w.finish()
}

fn resolve_dot_node(
    graph: &PageGraph,
    id: ShapeId,
    emitted_nodes: &BTreeSet<ShapeId>,
    depth: usize,
) -> Option<ShapeId> {
    if depth > MAX_GROUP_DEPTH {
        return None;
    }
    if emitted_nodes.contains(&id) {
        return Some(id);
    }
    if let Some(c) = graph.containers.get(&id) {
        for &cid in &c.children {
            if let Some(found) = resolve_dot_node(graph, cid, emitted_nodes, depth + 1) {
                return Some(found);
            }
        }
    }
    None
}

fn emit_dot_item(
    graph: &PageGraph,
    id: ShapeId,
    indent_level: usize,
    emitted_nodes: &mut BTreeSet<ShapeId>,
    emitted_containers: &mut BTreeSet<ShapeId>,
    w: &mut BoundedWriter,
) {
    if w.truncated || indent_level > MAX_GROUP_DEPTH + 1 {
        return;
    }
    let indent = "    ".repeat(indent_level);
    let inner_indent = "    ".repeat(indent_level + 1);
    if let Some(c) = graph.containers.get(&id) {
        if !emitted_containers.insert(id) {
            return;
        }
        let title = escape_dot_string(&c.title);
        if !w.push_str(&format!("{indent}subgraph cluster_{id} {{\n{inner_indent}label=\"{title}\";\n")) {
            return;
        }
        if let Some(fill) = c.fill_rgb {
            let _ = w.push_str(&format!(
                "{inner_indent}style=filled;\n{inner_indent}fillcolor=\"{}\";\n",
                format_hex_rgb(fill)
            ));
        }
        if let Some(stroke) = c.stroke_rgb {
            let _ = w.push_str(&format!("{inner_indent}color=\"{}\";\n", format_hex_rgb(stroke)));
        }
        for &child_id in &c.children {
            if w.truncated {
                break;
            }
            emit_dot_item(
                graph,
                child_id,
                indent_level + 1,
                emitted_nodes,
                emitted_containers,
                w,
            );
        }
        let _ = w.push_str(&format!("{indent}}}\n"));
        return;
    }
    if let Some(node) = graph.nodes.get(&id) {
        if !emitted_nodes.insert(id) {
            return;
        }
        let shape_attr = match node.kind {
            NodeShapeKind::Rect | NodeShapeKind::Rounded => "box",
            NodeShapeKind::Diamond => "diamond",
            NodeShapeKind::Cylinder => "cylinder",
            NodeShapeKind::Circle => "circle",
            NodeShapeKind::Hexagon => "hexagon",
        };
        let label = escape_dot_string(&node.label);
        let mut attrs = vec![
            format!("shape={shape_attr}"),
            format!("label=\"{label}\""),
        ];
        match (node.kind == NodeShapeKind::Rounded, node.fill_rgb) {
            (true, Some(fill)) => {
                attrs.push("style=\"filled,rounded\"".to_string());
                attrs.push(format!("fillcolor=\"{}\"", format_hex_rgb(fill)));
            }
            (true, None) => {
                attrs.push("style=rounded".to_string());
            }
            (false, Some(fill)) => {
                attrs.push("style=filled".to_string());
                attrs.push(format!("fillcolor=\"{}\"", format_hex_rgb(fill)));
            }
            (false, None) => {}
        }
        if let Some(stroke) = node.stroke_rgb {
            attrs.push(format!("color=\"{}\"", format_hex_rgb(stroke)));
        }
        let _ = w.push_str(&format!("{indent}n{id} [{}];\n", attrs.join(", ")));
    }
}

// ── PlantUML serializer ──────────────────────────────────────────────────────

fn classify_plantuml_kind(doc: &Diagram, shape: &Shape, kind: NodeShapeKind) -> PlantUmlNodeKind {
    let master_name = shape
        .master_id
        .and_then(|mid| doc.master(mid))
        .map(|m| m.name.as_str())
        .unwrap_or("");
    for candidate in [master_name, shape.name.as_str()] {
        let lower = candidate.trim().to_ascii_lowercase();
        if lower.is_empty() {
            continue;
        }
        if lower.contains("actor") || lower.contains("person") || lower.contains("user") {
            return PlantUmlNodeKind::Actor;
        }
        if lower.contains("database") || lower.contains("cylinder") || lower.contains("storage") {
            return PlantUmlNodeKind::Database;
        }
        if lower.contains("api gateway")
            || lower.contains("component")
            || lower.contains("service")
            || lower.contains("module")
            || lower.contains("api")
        {
            return PlantUmlNodeKind::Component;
        }
        if lower.contains("decision") || lower.contains("diamond") || lower.contains("gateway") {
            return PlantUmlNodeKind::Diamond;
        }
    }
    match kind {
        NodeShapeKind::Diamond => PlantUmlNodeKind::Diamond,
        NodeShapeKind::Cylinder => PlantUmlNodeKind::Database,
        _ => PlantUmlNodeKind::Rectangle,
    }
}

/// Case-insensitively neutralizes embedded PlantUML terminator/preprocessor tokens
/// (`@enduml`, `@startuml`, `!include`, `!pragma`, `!define`) inside label strings.
fn neutralize_plantuml_directives(input: String) -> String {
    const TOKENS: [&str; 5] = ["@enduml", "@startuml", "!include", "!pragma", "!define"];
    let mut cur = input;
    for tok in TOKENS {
        let mut out = String::with_capacity(cur.len());
        let mut pos = 0usize;
        while pos < cur.len() {
            let rem = &cur[pos..];
            if rem.len() >= tok.len()
                && rem.is_char_boundary(tok.len())
                && rem[..tok.len()].eq_ignore_ascii_case(tok)
            {
                // Split the leading sigil (`@` or `!`) from the keyword with a space.
                out.push_str(&rem[..1]);
                out.push(' ');
                out.push_str(&rem[1..tok.len()]);
                pos += tok.len();
            } else if let Some(ch) = rem.chars().next() {
                out.push(ch);
                pos += ch.len_utf8();
            } else {
                break;
            }
        }
        cur = out;
    }
    cur
}

/// Sanitizes a PlantUML double-quoted label (`"..."`), collapsing raw newlines to `\\n`,
/// neutralizing quotes, backslashes, control characters, and directive tokens.
fn escape_plantuml_quoted(raw: &str) -> String {
    let clipped = clip_utf8(raw, MAX_LABEL_BYTES);
    let mut out = String::with_capacity(clipped.len());
    let mut chars = clipped.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push_str("\\n");
            }
            '\n' => out.push_str("\\n"),
            '\t' => out.push(' '),
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    neutralize_plantuml_directives(out).replace("/'", "/ '")
}

/// Sanitizes a single-line PlantUML edge label (`a --> b : label`).
fn escape_plantuml_edge_label(raw: &str) -> String {
    let clipped = clip_utf8(raw, MAX_LABEL_BYTES);
    let mut out = String::with_capacity(clipped.len());
    let mut chars = clipped.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push_str("\\n");
            }
            '\n' => out.push_str("\\n"),
            '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    neutralize_plantuml_directives(out).replace("/'", "/ '")
}

fn export_plantuml_bounded(
    doc: &Diagram,
    page_idx: usize,
    max_bytes: usize,
) -> Result<String, String> {
    if page_idx >= doc.pages.len() {
        return Err(format!("page index {page_idx} out of bounds"));
    }
    let Some(graph) = extract_page_graph(doc, page_idx) else {
        return Err(format!("page index {page_idx} out of bounds"));
    };

    const HEADER: &str = "@startuml\n";
    const FOOTER: &str = "@enduml\n";
    if max_bytes < HEADER.len() + FOOTER.len() {
        return Err(format!(
            "PlantUML output limit {max_bytes} too small for header/footer"
        ));
    }

    // Reserve footer bytes so even truncated output always closes cleanly with `@enduml\n`.
    let body_limit = max_bytes - FOOTER.len();
    let mut w = BoundedWriter::new(body_limit);
    let _ = w.push_str(HEADER);

    let mut emitted_nodes: BTreeSet<ShapeId> = BTreeSet::new();
    let mut emitted_containers: BTreeSet<ShapeId> = BTreeSet::new();

    for &root_id in &graph.roots {
        if w.truncated {
            break;
        }
        emit_plantuml_item(
            &graph,
            root_id,
            0,
            &mut emitted_nodes,
            &mut emitted_containers,
            &mut w,
        );
    }

    for edge in &graph.edges {
        if w.truncated {
            break;
        }
        let src_ref = plantuml_endpoint_ref(&graph, edge.src, &emitted_nodes, &emitted_containers);
        let dst_ref = plantuml_endpoint_ref(&graph, edge.dst, &emitted_nodes, &emitted_containers);
        let (Some(src_name), Some(dst_name)) = (src_ref, dst_ref) else {
            continue;
        };

        let arrow = if edge.has_begin && edge.has_end {
            if edge.is_dashed { "<..>" } else { "<-->" }
        } else if !edge.has_begin && !edge.has_end {
            if edge.is_dashed { ".." } else { "--" }
        } else if edge.has_begin && !edge.has_end {
            if edge.is_dashed { "<.." } else { "<--" }
        } else if edge.is_dashed {
            "..>"
        } else {
            "-->"
        };

        let line = if edge.label.is_empty() {
            format!("{src_name} {arrow} {dst_name}\n")
        } else {
            let esc = escape_plantuml_edge_label(&edge.label);
            format!("{src_name} {arrow} {dst_name} : {esc}\n")
        };
        w.push_str(&line);
    }

    let mut out = w.finish();
    out.push_str(FOOTER);
    Ok(out)
}

fn plantuml_endpoint_ref(
    graph: &PageGraph,
    id: ShapeId,
    emitted_nodes: &BTreeSet<ShapeId>,
    emitted_containers: &BTreeSet<ShapeId>,
) -> Option<String> {
    if emitted_nodes.contains(&id) && graph.nodes.contains_key(&id) {
        Some(format!("n{id}"))
    } else if emitted_containers.contains(&id) && graph.containers.contains_key(&id) {
        Some(format!("pkg_{id}"))
    } else {
        None
    }
}

fn emit_plantuml_item(
    graph: &PageGraph,
    id: ShapeId,
    indent_level: usize,
    emitted_nodes: &mut BTreeSet<ShapeId>,
    emitted_containers: &mut BTreeSet<ShapeId>,
    w: &mut BoundedWriter,
) {
    if w.truncated || indent_level > MAX_GROUP_DEPTH + 1 {
        return;
    }
    let indent = "    ".repeat(indent_level);
    if let Some(c) = graph.containers.get(&id) {
        if !emitted_containers.insert(id) {
            return;
        }
        let title = escape_plantuml_quoted(&c.title);
        let close = format!("{indent}}}\n");
        let open = format!("{indent}package \"{title}\" as pkg_{id} {{\n");
        // Ensure we have room for at least the opening and closing lines of the package.
        if w.buf.len().saturating_add(open.len()).saturating_add(close.len()) > w.limit {
            w.truncated = true;
            return;
        }
        if !w.push_str(&open) {
            return;
        }
        // Temporarily reserve `close.len()` while emitting children so the package always closes cleanly.
        let saved_limit = w.limit;
        w.limit = saved_limit.saturating_sub(close.len());
        for &child_id in &c.children {
            if w.truncated {
                break;
            }
            emit_plantuml_item(
                graph,
                child_id,
                indent_level + 1,
                emitted_nodes,
                emitted_containers,
                w,
            );
        }
        let was_truncated = w.truncated;
        w.limit = saved_limit;
        w.truncated = false;
        let _ = w.push_str(&close);
        if was_truncated {
            w.truncated = true;
        }
        return;
    }
    if let Some(node) = graph.nodes.get(&id) {
        if !emitted_nodes.insert(id) {
            return;
        }
        let kw = match node.puml_kind {
            PlantUmlNodeKind::Rectangle => "rectangle",
            PlantUmlNodeKind::Component => "component",
            PlantUmlNodeKind::Database => "database",
            PlantUmlNodeKind::Actor => "actor",
            PlantUmlNodeKind::Diamond => "diamond",
        };
        let label = escape_plantuml_quoted(&node.label);
        let color_suffix = node
            .fill_rgb
            .map(|rgb| format!(" {}", format_hex_rgb(rgb)))
            .unwrap_or_default();
        let line = format!("{indent}{kw} \"{label}\" as n{id}{color_suffix}\n");
        let _ = w.push_str(&line);
    }
}

// ── D2 serializer ────────────────────────────────────────────────────────────

fn classify_d2_kind(doc: &Diagram, shape: &Shape, kind: NodeShapeKind) -> D2NodeKind {
    let geoms = resolve_geoms(doc, shape, None);
    for g in &geoms {
        if g.no_show || g.del {
            continue;
        }
        for row in &g.rows {
            if let GeomRow::Preset { name, .. } = row {
                let lower = name.to_ascii_lowercase();
                if lower.contains("cloud") {
                    return D2NodeKind::Cloud;
                }
                if lower.contains("person") || lower.contains("actor") {
                    return D2NodeKind::Person;
                }
                if lower == "can" || lower.contains("cylinder") || lower.contains("magneticdisk") {
                    return D2NodeKind::Cylinder;
                }
                if lower.contains("diamond") || lower.contains("decision") {
                    return D2NodeKind::Diamond;
                }
                if lower.contains("oval") || lower.contains("ellipse") || lower.contains("circle") {
                    return D2NodeKind::Oval;
                }
                if lower.contains("hexagon") || lower.contains("preparation") {
                    return D2NodeKind::Hexagon;
                }
            }
        }
    }

    let master_name = shape
        .master_id
        .and_then(|mid| doc.master(mid))
        .map(|m| m.name.as_str())
        .unwrap_or("");
    for candidate in [master_name, shape.name.as_str()] {
        let lower = candidate.trim().to_ascii_lowercase();
        if lower.is_empty() {
            continue;
        }
        if lower.contains("cloud") {
            return D2NodeKind::Cloud;
        }
        if lower.contains("person") || lower.contains("actor") || lower.contains("user") {
            return D2NodeKind::Person;
        }
        if lower.contains("database") || lower.contains("cylinder") || lower.contains("storage") {
            return D2NodeKind::Cylinder;
        }
        if lower.contains("decision")
            || lower.contains("diamond")
            || lower.contains("gateway")
            || lower.contains("rhombus")
        {
            return D2NodeKind::Diamond;
        }
        if lower.contains("oval")
            || lower.contains("ellipse")
            || lower.contains("circle")
            || lower.contains("start event")
            || lower.contains("end event")
        {
            return D2NodeKind::Oval;
        }
        if lower.contains("hexagon") || lower.contains("preparation") {
            return D2NodeKind::Hexagon;
        }
    }

    match kind {
        NodeShapeKind::Cylinder => D2NodeKind::Cylinder,
        NodeShapeKind::Diamond => D2NodeKind::Diamond,
        NodeShapeKind::Circle => D2NodeKind::Oval,
        NodeShapeKind::Hexagon => D2NodeKind::Hexagon,
        NodeShapeKind::Rect | NodeShapeKind::Rounded => D2NodeKind::Rectangle,
    }
}

/// Escapes a string for D2 double-quoted literals (`"..."`), neutralizing backslashes,
/// quotes, `${var}` interpolation sigils, newlines, and control characters so hostile
/// labels can never break out of a string or inject D2 statements.
fn escape_d2_string(raw: &str) -> String {
    let clipped = clip_utf8(raw, MAX_LABEL_BYTES);
    let mut out = String::with_capacity(clipped.len());
    let mut chars = clipped.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '$' => out.push_str("\\$"),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push_str("\\n");
            }
            '\n' => out.push_str("\\n"),
            '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Infers idiomatic D2 flow direction (`"right"` vs `"down"`) from node layout spread.
fn infer_d2_direction(page: &Page, graph: &PageGraph) -> &'static str {
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut count = 0usize;

    for &nid in graph.nodes.keys() {
        let Some(s) = page.shape(nid) else {
            continue;
        };
        if s.xform.pin_x.is_finite() && s.xform.pin_y.is_finite() {
            min_x = min_x.min(s.xform.pin_x);
            max_x = max_x.max(s.xform.pin_x);
            min_y = min_y.min(s.xform.pin_y);
            max_y = max_y.max(s.xform.pin_y);
            count += 1;
        }
    }

    if count >= 2 {
        if (max_x - min_x) > (max_y - min_y) {
            "right"
        } else {
            "down"
        }
    } else if page.width_in >= page.height_in {
        "right"
    } else {
        "down"
    }
}

fn export_d2_bounded(
    doc: &Diagram,
    page_idx: usize,
    max_bytes: usize,
) -> Result<String, String> {
    let Some(page) = doc.pages.get(page_idx) else {
        return Err(format!("page index {page_idx} out of bounds"));
    };
    let Some(graph) = extract_page_graph(doc, page_idx) else {
        return Err(format!("page index {page_idx} out of bounds"));
    };

    let dir = infer_d2_direction(page, &graph);
    let header = format!("direction: {dir}\n");
    if max_bytes < header.len() {
        return Err(format!("D2 output limit {max_bytes} too small for header"));
    }

    let mut w = BoundedWriter::new(max_bytes);
    let _ = w.push_str(&header);

    let mut emitted_nodes: BTreeSet<ShapeId> = BTreeSet::new();
    let mut emitted_containers: BTreeSet<ShapeId> = BTreeSet::new();
    let mut full_paths: BTreeMap<ShapeId, String> = BTreeMap::new();

    for &root_id in &graph.roots {
        if w.truncated {
            break;
        }
        emit_d2_item(
            &graph,
            root_id,
            "",
            0,
            &mut emitted_nodes,
            &mut emitted_containers,
            &mut full_paths,
            &mut w,
        );
    }

    for edge in &graph.edges {
        if w.truncated {
            break;
        }
        let (Some(src_path), Some(dst_path)) =
            (full_paths.get(&edge.src), full_paths.get(&edge.dst))
        else {
            continue;
        };

        let arrow = if edge.has_begin && edge.has_end {
            "<->"
        } else if !edge.has_begin && !edge.has_end {
            "--"
        } else if edge.has_begin && !edge.has_end {
            "<-"
        } else {
            "->"
        };

        let label_part = if edge.label.is_empty() {
            String::new()
        } else {
            format!(": \"{}\"", escape_d2_string(&edge.label))
        };

        let mut style_lines: Vec<String> = Vec::new();
        if edge.is_dashed {
            style_lines.push("  style.stroke-dash: 4\n".to_string());
        }
        if edge.is_thick {
            style_lines.push("  style.stroke-width: 3\n".to_string());
        }
        if let Some(rgb) = edge.stroke_rgb {
            style_lines.push(format!("  style.stroke: \"{}\"\n", format_hex_rgb(rgb)));
        }

        if style_lines.is_empty() {
            let line = format!("{src_path} {arrow} {dst_path}{label_part}\n");
            let _ = w.push_str(&line);
        } else {
            let mut block = format!("{src_path} {arrow} {dst_path}{label_part} {{\n");
            for sl in &style_lines {
                block.push_str(sl);
            }
            block.push_str("}\n");
            let _ = w.push_str(&block);
        }
    }

    Ok(w.finish())
}

#[allow(clippy::too_many_arguments)]
fn emit_d2_item(
    graph: &PageGraph,
    id: ShapeId,
    prefix: &str,
    indent_level: usize,
    emitted_nodes: &mut BTreeSet<ShapeId>,
    emitted_containers: &mut BTreeSet<ShapeId>,
    full_paths: &mut BTreeMap<ShapeId, String>,
    w: &mut BoundedWriter,
) {
    if w.truncated || indent_level > MAX_GROUP_DEPTH + 1 {
        return;
    }
    let indent = "  ".repeat(indent_level);
    let inner_indent = "  ".repeat(indent_level + 1);

    if let Some(c) = graph.containers.get(&id) {
        if !emitted_containers.insert(id) {
            return;
        }
        let local_id = format!("c{id}");
        let qualified = if prefix.is_empty() {
            local_id.clone()
        } else {
            format!("{prefix}.{local_id}")
        };
        let title = escape_d2_string(&c.title);
        let open = format!("{indent}{local_id}: \"{title}\" {{\n");
        let close = format!("{indent}}}\n");
        if w.buf.len().saturating_add(open.len()).saturating_add(close.len()) > w.limit {
            w.truncated = true;
            return;
        }
        if !w.push_str(&open) {
            return;
        }
        full_paths.insert(id, qualified.clone());

        let saved_limit = w.limit;
        w.limit = saved_limit.saturating_sub(close.len());
        if let Some(fill) = c.fill_rgb {
            let _ = w.push_str(&format!(
                "{inner_indent}style.fill: \"{}\"\n",
                format_hex_rgb(fill)
            ));
        }
        if let Some(stroke) = c.stroke_rgb {
            let _ = w.push_str(&format!(
                "{inner_indent}style.stroke: \"{}\"\n",
                format_hex_rgb(stroke)
            ));
        }
        for &child_id in &c.children {
            if w.truncated {
                break;
            }
            emit_d2_item(
                graph,
                child_id,
                &qualified,
                indent_level + 1,
                emitted_nodes,
                emitted_containers,
                full_paths,
                w,
            );
        }
        let was_truncated = w.truncated;
        w.limit = saved_limit;
        w.truncated = false;
        let _ = w.push_str(&close);
        if was_truncated {
            w.truncated = true;
        }
        return;
    }

    if let Some(node) = graph.nodes.get(&id) {
        if !emitted_nodes.insert(id) {
            return;
        }
        let local_id = format!("n{id}");
        let qualified = if prefix.is_empty() {
            local_id.clone()
        } else {
            format!("{prefix}.{local_id}")
        };
        let label = escape_d2_string(&node.label);

        let mut props: Vec<String> = Vec::new();
        if let Some(shape_kw) = node.d2_kind.as_d2_shape() {
            props.push(format!("{inner_indent}shape: {shape_kw}\n"));
        }
        if let Some(fill) = node.fill_rgb {
            props.push(format!(
                "{inner_indent}style.fill: \"{}\"\n",
                format_hex_rgb(fill)
            ));
        }
        if let Some(stroke) = node.stroke_rgb {
            props.push(format!(
                "{inner_indent}style.stroke: \"{}\"\n",
                format_hex_rgb(stroke)
            ));
        }
        if node.kind == NodeShapeKind::Rounded {
            props.push(format!("{inner_indent}style.border-radius: 8\n"));
        }

        if props.is_empty() {
            let line = format!("{indent}{local_id}: \"{label}\"\n");
            if w.push_str(&line) {
                full_paths.insert(id, qualified);
            }
        } else {
            let mut block = format!("{indent}{local_id}: \"{label}\" {{\n");
            for p in &props {
                block.push_str(p);
            }
            block.push_str(&format!("{indent}}}\n"));
            if w.push_str(&block) {
                full_paths.insert(id, qualified);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Color, Connect, ShapeText, TO_PART_WHOLE_SHAPE};

    #[test]
    fn bounded_writer_respects_custom_small_limit_without_utf8_panic() {
        let mut doc = Diagram::new();
        for i in 1..=20u32 {
            let mut s = Shape::new_rect(i, i as f64, 1.0, 1.5, 0.8);
            s.text = ShapeText::plain(format!("Node {i} — 日本語 🚀"));
            doc.pages[0].add_shape(s);
        }
        let mmd = export_page_mermaid_bounded(&doc, 0, &MermaidExportOptions::default(), 120);
        assert!(mmd.len() <= 120);
        assert!(mmd.starts_with("flowchart TD\n"));

        let dot = export_page_dot_bounded(&doc, 0, &DotExportOptions::default(), 120);
        assert!(dot.len() <= 120);
        assert!(dot.starts_with("digraph "));

        let d2 = export_d2_bounded(&doc, 0, 120).expect("bounded d2");
        assert!(d2.len() <= 120);
        assert!(d2.starts_with("direction: "));
        assert_eq!(
            d2.bytes().filter(|&b| b == b'{').count(),
            d2.bytes().filter(|&b| b == b'}').count(),
            "truncated D2 must keep balanced braces"
        );
    }

    #[test]
    fn cyclic_containers_never_infinite_loop() {
        let mut doc = Diagram::new();
        let mut c1 = Shape::new_rect(1, 0.0, 0.0, 4.0, 4.0);
        c1.text = ShapeText::plain("C1");
        c1.structure.kind = StructureKind::Container { margin_in: 0.25, lock_membership: false };
        c1.structure.members = vec![2, 3];

        let mut c2 = Shape::new_rect(2, 0.5, 0.5, 3.0, 3.0);
        c2.text = ShapeText::plain("C2");
        c2.structure.kind = StructureKind::Container { margin_in: 0.25, lock_membership: false };
        c2.structure.members = vec![1, 3];

        let mut leaf = Shape::new_rect(3, 1.0, 1.0, 1.0, 1.0);
        leaf.text = ShapeText::plain("Leaf");
        leaf.style.fill = Some(Fill::Solid(Color::rgb(0x25, 0x63, 0xEB)));

        doc.pages[0].add_shape(c1);
        doc.pages[0].add_shape(c2);
        doc.pages[0].add_shape(leaf);

        let conn = Shape::new_connector(4, 1.0, 1.0, 2.0, 1.0);
        doc.pages[0].add_shape(conn);
        doc.pages[0].connects.push(Connect {
            from_sheet: 4,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: 3,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        doc.pages[0].connects.push(Connect {
            from_sheet: 4,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: 3,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });

        let mmd = export_page_mermaid(&doc, 0);
        assert!(mmd.contains("subgraph sg_1[\"C1\"]"));
        assert!(mmd.contains("subgraph sg_2[\"C2\"]"));
        assert!(mmd.contains("n3[\"Leaf\"]"));
        assert!(mmd.contains("n3 --> n3"));

        let dot = export_page_dot(&doc, 0);
        assert!(dot.contains("subgraph cluster_1"));
        assert!(dot.contains("subgraph cluster_2"));
        assert!(dot.contains("n3 -> n3"));
    }
}
