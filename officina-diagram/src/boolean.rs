//! Clean-room, zero-dependency 2D planar Boolean engine over closed shapes
//! (Visio Developer -> Operations equivalents: `Union`, `Subtract`, `Intersect`,
//! `Exclude`, and `Fragment`).
//!
//! Lowers each selected shape's page-space geometry into bounded polygon rings
//! (cubic flattening tolerance `0.005 in`), builds a bounded planar subdivision
//! (arrangement) enforcing hard ceilings on shape count, total vertices,
//! intersections, and output fragments, classifies every elementary face against
//! every input shape, dissolves interior shared edges via half-edge twin
//! cancellation, and emits an atomic, undoable `Vec<DiagramOp>`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;

use crate::geom::{
    apply, lower_shape_geoms, point_in_rings, FillRule, PathStep, VecPath, CLOSE_TOL_IN,
};
use crate::model::{
    default_box_ports, Diagram, Fill, GeomRow, GeomSection, Page, Shape, ShapeId, ShapeKind,
    ShapeStyle, Xform2D, MAX_GEOM_ROWS, MAX_GROUP_DEPTH,
};
use crate::ops::DiagramOp;
use crate::routing::shape_page_affine;
use crate::shapesheet::{resolve_geoms, resolve_style};

// ── Hostile-input bounds ─────────────────────────────────────────────────────

/// Maximum number of input shapes allowed in a single Boolean operation.
pub const MAX_BOOL_SHAPES: usize = 64;
/// Maximum total flattened input vertices across all shapes in a Boolean op.
pub const MAX_BOOL_VERTICES: usize = 16_384;
/// Maximum segment-segment intersections allowed during planar subdivision.
pub const MAX_BOOL_INTERSECTIONS: usize = 65_536;
/// Hard ceiling on candidate AABB-overlapping segment pair checks during subdivision.
pub const MAX_BOOL_PAIR_CHECKS: usize = 1_000_000;
/// Maximum output regions emitted by `BoolOp::Fragment`.
pub const MAX_BOOL_FRAGMENTS: usize = 256;
/// Cubic Bézier flattening tolerance in inches.
pub const FLATTEN_TOL_IN: f64 = 0.005;

const SNAP_EPS: f64 = 2e-6;
const MERGE_EPS: f64 = 1e-6;
const AREA_EPS: f64 = 1e-9;
const COLLINEAR_EPS: f64 = 1e-6;
const MAX_COORD_ABS: f64 = 1e9;
const VERTEX_CELL: f64 = 1e-4;

/// 2D Boolean operation kind (Visio Developer -> Operations).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoolOp {
    /// Logical OR: merges all selected shapes into one unified shape.
    Union,
    /// Difference: subtracts shapes `1..N` from primary shape `0`.
    Subtract,
    /// Logical AND: keeps only the region common to ALL selected shapes.
    Intersect,
    /// Logical XOR (EvenOdd): keeps regions covered by an odd number of shapes.
    Exclude,
    /// Splits overlapping shapes into separate non-overlapping region shapes.
    Fragment,
}

/// Bounded failure modes for 2D Boolean operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BooleanError {
    InvalidPage,
    InsufficientShapes,
    TooManyShapes,
    ShapeNotFound(ShapeId),
    NoClosedGeometry(ShapeId),
    NonFiniteGeometry,
    TooManyVertices,
    TooManyIntersections,
    TooManyFragments,
    EmptyResult,
}

impl fmt::Display for BooleanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BooleanError::InvalidPage => write!(f, "page index out of range"),
            BooleanError::InsufficientShapes => write!(f, "boolean operation requires at least 2 shapes"),
            BooleanError::TooManyShapes => {
                write!(f, "boolean operation exceeds MAX_BOOL_SHAPES ({MAX_BOOL_SHAPES})")
            }
            BooleanError::ShapeNotFound(id) => write!(f, "shape {id} not found on page"),
            BooleanError::NoClosedGeometry(id) => write!(f, "shape {id} has no closed geometry"),
            BooleanError::NonFiniteGeometry => write!(f, "shape contains non-finite or out-of-range coordinates"),
            BooleanError::TooManyVertices => {
                write!(f, "boolean input exceeds MAX_BOOL_VERTICES ({MAX_BOOL_VERTICES})")
            }
            BooleanError::TooManyIntersections => {
                write!(f, "boolean subdivision exceeds MAX_BOOL_INTERSECTIONS ({MAX_BOOL_INTERSECTIONS})")
            }
            BooleanError::TooManyFragments => {
                write!(f, "boolean fragment exceeds MAX_BOOL_FRAGMENTS ({MAX_BOOL_FRAGMENTS})")
            }
            BooleanError::EmptyResult => write!(f, "boolean operation produced empty geometry"),
        }
    }
}

impl std::error::Error for BooleanError {}

// ── Public geometry helpers ──────────────────────────────────────────────────

/// Signed area of a closed polygon ring (positive = CCW, negative = CW).
pub fn ring_signed_area(ring: &[(f64, f64)]) -> f64 {
    let n = ring.len();
    if n < 3 {
        return 0.0;
    }
    let mut sum = 0.0;
    for i in 0..n {
        let (x0, y0) = ring[i];
        let (x1, y1) = ring[(i + 1) % n];
        sum += x0 * y1 - x1 * y0;
    }
    0.5 * sum
}

/// Total unsigned area of a compound polygon represented by oriented rings
/// (CCW outer boundaries positive, CW holes negative).
pub fn polygon_area(rings: &[Vec<(f64, f64)>]) -> f64 {
    let total: f64 = rings.iter().map(|r| ring_signed_area(r)).sum();
    total.abs()
}

/// Lowers `shape_id` on `page` into finite, cleaned, page-space closed polygon rings.
///
/// When a shape has any filled closed geometry sections, `no_fill: true` closed detail
/// paths (such as decorative screen/monitor outlines on stencil shapes) are excluded so
/// they do not punch spurious holes in Boolean results.
pub fn extract_shape_rings_page(
    doc: &Diagram,
    page: &Page,
    shape_id: ShapeId,
) -> Result<(Vec<Vec<(f64, f64)>>, FillRule), BooleanError> {
    let poly = extract_shape_input_polygon(doc, page, shape_id)?;
    let mut rings = Vec::new();
    let mut rule = FillRule::NonZero;
    for path in poly.paths {
        if path.rule == FillRule::EvenOdd {
            rule = FillRule::EvenOdd;
        }
        rings.extend(path.rings);
    }
    if rings.len() > 1 && rule == FillRule::NonZero {
        // Preserve per-path semantics when there is a single multi-ring compound path.
        rule = FillRule::EvenOdd;
    }
    Ok((rings, rule))
}

fn extract_shape_input_polygon(
    doc: &Diagram,
    page: &Page,
    shape_id: ShapeId,
) -> Result<InputPolygon, BooleanError> {
    let shape = page.shape(shape_id).ok_or(BooleanError::ShapeNotFound(shape_id))?;
    if shape.kind == ShapeKind::Group && !shape.children.is_empty() {
        return Err(BooleanError::NoClosedGeometry(shape_id));
    }
    let m = shape_page_affine(page, shape_id).ok_or(BooleanError::ShapeNotFound(shape_id))?;
    if !m.iter().all(|v| v.is_finite()) {
        return Err(BooleanError::NonFiniteGeometry);
    }
    let inherited_master = find_inherited_master(page, shape_id);
    let geoms = resolve_geoms(doc, shape, inherited_master);
    let local_paths = lower_shape_geoms(&geoms, shape.xform.width, shape.xform.height);
    let mut filled_paths: Vec<InputPath> = Vec::new();
    let mut unfilled_paths: Vec<InputPath> = Vec::new();
    let mut total_verts = 0usize;

    for vp in &local_paths {
        let page_vp = vp.transform(&m);
        let has_close = page_vp.steps.iter().any(|s| matches!(s, PathStep::Close));
        if !page_vp.filled && !has_close {
            continue;
        }
        let extracted = flatten_closed_rings_bounded(&page_vp, FLATTEN_TOL_IN, &mut total_verts)?;
        let mut path_rings = Vec::new();
        for r in extracted {
            let cleaned = clean_ring(&r);
            if is_ring_non_degenerate(&cleaned) {
                path_rings.push(cleaned);
            }
        }
        if path_rings.is_empty() {
            continue;
        }
        let aabb = rings_aabb(&path_rings);
        let rule = if path_rings.len() > 1 {
            FillRule::EvenOdd
        } else {
            page_vp.fill_rule
        };
        let ip = InputPath {
            rings: path_rings,
            rule,
            aabb,
        };
        if page_vp.filled {
            filled_paths.push(ip);
        } else {
            unfilled_paths.push(ip);
        }
    }

    let paths = if !filled_paths.is_empty() {
        filled_paths
    } else {
        unfilled_paths
    };
    if paths.is_empty() {
        return Err(BooleanError::NoClosedGeometry(shape_id));
    }
    let aabb = merge_path_aabbs(&paths);
    Ok(InputPolygon { paths, aabb })
}

/// Runs a 2D Boolean operation directly on `polygons` (each polygon is a list of
/// closed rings in page inches).
///
/// Returns:
/// - `1` compound polygon (`Vec<Vec<(f64, f64)>>`) for `Union`, `Subtract`,
///   `Intersect`, and `Exclude`.
/// - `1..=MAX_BOOL_FRAGMENTS` non-overlapping region polygons for `Fragment`.
pub fn boolean_polygons(
    polygons: &[Vec<Vec<(f64, f64)>>],
    op: BoolOp,
) -> Result<Vec<Vec<Vec<(f64, f64)>>>, BooleanError> {
    let inputs: Vec<InputPolygon> = polygons
        .iter()
        .map(|rings| {
            let aabb = rings_aabb(rings);
            let rule = if rings.len() > 1 {
                FillRule::EvenOdd
            } else {
                FillRule::NonZero
            };
            InputPolygon {
                paths: vec![InputPath {
                    rings: rings.clone(),
                    rule,
                    aabb,
                }],
                aabb,
            }
        })
        .collect();
    run_boolean_arrangement(&inputs, op)
}

/// Applies `op` to `shape_ids` on `doc.pages[page_idx]` and returns a single atomic,
/// undoable `Vec<DiagramOp>` transaction replacing the input shapes with the
/// Boolean result(s).
///
/// - For `Union`, `Subtract` (first shape minus rest), `Intersect`, and `Exclude`:
///   replaces the input shapes with 1 resultant shape inheriting the primary
///   shape's resolved style, layers, and properties, transformed cleanly into its
///   tight bounding box with `MoveTo`/`LineTo` rows and `no_fill = false`.
/// - For `Fragment`: replaces the input shapes with up to `MAX_BOOL_FRAGMENTS`
///   non-overlapping region shapes.
pub fn boolean_shapes_ops(
    doc: &Diagram,
    page_idx: usize,
    shape_ids: &[ShapeId],
    op: BoolOp,
) -> Result<Vec<DiagramOp>, BooleanError> {
    let page = doc.pages.get(page_idx).ok_or(BooleanError::InvalidPage)?;

    // Deduplicate shape_ids while preserving input order (first shape is primary).
    let mut ordered_ids: Vec<ShapeId> = Vec::with_capacity(shape_ids.len());
    let mut seen_ids: HashSet<ShapeId> = HashSet::with_capacity(shape_ids.len());
    for &sid in shape_ids {
        if seen_ids.insert(sid) {
            ordered_ids.push(sid);
        }
    }
    if ordered_ids.len() < 2 {
        return Err(BooleanError::InsufficientShapes);
    }
    if ordered_ids.len() > MAX_BOOL_SHAPES {
        return Err(BooleanError::TooManyShapes);
    }

    let mut inputs: Vec<InputPolygon> = Vec::with_capacity(ordered_ids.len());
    let mut total_vertices = 0usize;
    for &sid in &ordered_ids {
        let poly = extract_shape_input_polygon(doc, page, sid)?;
        for path in &poly.paths {
            for r in &path.rings {
                total_vertices = total_vertices.saturating_add(r.len());
                if total_vertices > MAX_BOOL_VERTICES {
                    return Err(BooleanError::TooManyVertices);
                }
            }
        }
        inputs.push(poly);
    }

    let result_regions = run_boolean_arrangement(&inputs, op)?;
    if result_regions.is_empty() {
        return Err(BooleanError::EmptyResult);
    }

    let primary_id = ordered_ids[0];
    let primary = page
        .shape(primary_id)
        .ok_or(BooleanError::ShapeNotFound(primary_id))?;
    let primary_master = find_inherited_master(page, primary_id);
    let resolved = resolve_style(doc, primary, primary_master);

    // Inherit primary shape's visual style explicitly (clearing master link since
    // the Boolean output has bespoke geometry).
    let inherited_style = ShapeStyle {
        fill: Some(match resolved.fill {
            Fill::None => primary
                .style
                .fill
                .clone()
                .unwrap_or_else(|| Fill::Solid(crate::model::Color::rgb(0xFF, 0xFF, 0xFF))),
            other => other,
        }),
        stroke: Some(resolved.stroke),
        shadow: resolved.shadow,
        opacity: Some(resolved.opacity),
        text_bkgnd: resolved.text_bkgnd,
        text_margin_in: Some(resolved.text_margin_in),
        v_align: Some(resolved.v_align),
        line_style: None,
        fill_style: None,
        text_style: None,
    };

    // Determine insertion parent and z-index from the primary shape.
    let (insert_parent, insert_z) = find_shape_parent_and_z(page, primary_id);
    // Compute how many removed shapes precede `insert_z` in the same container
    // so the replacement lands at the primary shape's visual z-slot.
    let removed_set: HashSet<ShapeId> = ordered_ids.iter().copied().collect();
    if let Some(gid) = insert_parent {
        if removed_set.contains(&gid) {
            return Err(BooleanError::NoClosedGeometry(gid));
        }
    }
    let adjusted_z = if let Some(gid) = insert_parent {
        if let Some(grp) = page.shape(gid) {
            grp.children
                .iter()
                .take(insert_z)
                .filter(|id| !removed_set.contains(id))
                .count()
        } else {
            0
        }
    } else {
        page.top_level
            .iter()
            .take(insert_z)
            .filter(|id| !removed_set.contains(id))
            .count()
    };

    let mut ops: Vec<DiagramOp> = Vec::new();
    let page_id = page.id;

    // Remove any connects attached to the replaced input shapes (reverse order so
    // indices stay valid during apply and exact undo).
    for (ci, c) in page.connects.iter().enumerate().rev() {
        if removed_set.contains(&c.from_sheet) || removed_set.contains(&c.to_sheet) {
            ops.push(DiagramOp::RemoveConnect { page_id, index: ci });
        }
    }

    // Remove all input shapes.
    for &sid in &ordered_ids {
        ops.push(DiagramOp::RemoveShape { page_id, shape_id: sid });
    }

    // Allocate fresh ShapeIds for output shape(s).
    let mut next_id = doc.next_id.max(1);
    let mut new_shapes: Vec<Shape> = Vec::with_capacity(result_regions.len());
    let op_label = match op {
        BoolOp::Union => "Union",
        BoolOp::Subtract => "Subtract",
        BoolOp::Intersect => "Intersect",
        BoolOp::Exclude => "Exclude",
        BoolOp::Fragment => "Fragment",
    };

    for (ri, rings) in result_regions.into_iter().enumerate() {
        let sid = next_id;
        next_id = next_id.saturating_add(1);
        let shape = build_result_shape(
            sid,
            if op == BoolOp::Fragment {
                format!("{op_label}.{}.{sid}", ri + 1)
            } else {
                format!("{op_label}.{sid}")
            },
            &rings,
            &inherited_style,
            &primary.layer_members,
            &primary.properties,
            insert_parent.and_then(|gid| shape_page_affine(page, gid)),
        )?;
        new_shapes.push(shape);
    }

    ops.push(DiagramOp::SetNextId { next_id });
    for (i, shape) in new_shapes.into_iter().enumerate() {
        ops.push(DiagramOp::InsertShape {
            page_id,
            shape: Box::new(shape),
            parent: insert_parent,
            z_index: adjusted_z + i,
        });
    }

    Ok(ops)
}

fn build_result_shape(
    id: ShapeId,
    name: String,
    page_rings: &[Vec<(f64, f64)>],
    style: &ShapeStyle,
    layers: &[u32],
    properties: &[crate::model::ShapeProperty],
    parent_page_xf: Option<crate::geom::Affine2D>,
) -> Result<Shape, BooleanError> {
    // Convert page-space rings into parent-space if inserting inside a Group.
    let inv_parent = match parent_page_xf {
        Some(pm) => Some(crate::geom::invert(&pm).ok_or(BooleanError::NonFiniteGeometry)?),
        None => None,
    };
    let mut rings: Vec<Vec<(f64, f64)>> = Vec::with_capacity(page_rings.len());
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;

    for ring in page_rings {
        let mut pts = Vec::with_capacity(ring.len());
        for &(gx, gy) in ring {
            let (px, py) = match inv_parent {
                Some(ref inv) => apply(inv, gx, gy),
                None => (gx, gy),
            };
            if !px.is_finite() || !py.is_finite() {
                return Err(BooleanError::NonFiniteGeometry);
            }
            min_x = min_x.min(px);
            min_y = min_y.min(py);
            max_x = max_x.max(px);
            max_y = max_y.max(py);
            pts.push((px, py));
        }
        if pts.len() >= 3 {
            rings.push(pts);
        }
    }

    if rings.is_empty() || !min_x.is_finite() || !max_x.is_finite() {
        return Err(BooleanError::EmptyResult);
    }

    let w = (max_x - min_x).max(1e-6);
    let h = (max_y - min_y).max(1e-6);

    let mut rows: Vec<GeomRow> = Vec::new();
    for ring in &rings {
        let needed = ring.len().saturating_add(1);
        if rows.len().saturating_add(needed) > MAX_GEOM_ROWS {
            return Err(BooleanError::TooManyVertices);
        }
        let first = ring[0];
        rows.push(GeomRow::MoveTo {
            x: first.0 - min_x,
            y: first.1 - min_y,
        });
        for &(px, py) in &ring[1..] {
            rows.push(GeomRow::LineTo {
                x: px - min_x,
                y: py - min_y,
            });
        }
        rows.push(GeomRow::LineTo {
            x: first.0 - min_x,
            y: first.1 - min_y,
        });
    }

    let mut shape = Shape::new_rect(id, min_x, min_y, w, h);
    shape.name = name;
    shape.xform = Xform2D::rect(min_x, min_y, w, h);
    shape.geoms = vec![GeomSection {
        ix: 0,
        no_fill: false,
        no_line: false,
        rows,
        ..Default::default()
    }];
    shape.style = style.clone();
    shape.layer_members = layers.to_vec();
    shape.properties = properties.to_vec();
    shape.connection_points = default_box_ports(w, h);
    Ok(shape)
}

fn find_inherited_master(page: &Page, shape_id: ShapeId) -> Option<u32> {
    if let Some(s) = page.shape(shape_id) {
        if s.master_id.is_some() {
            return s.master_id;
        }
    }
    let mut cur = shape_id;
    let mut seen = HashSet::new();
    for _ in 0..MAX_GROUP_DEPTH {
        if !seen.insert(cur) {
            break;
        }
        let parent = page
            .shapes
            .iter()
            .find(|g| g.kind == ShapeKind::Group && g.children.contains(&cur));
        match parent {
            Some(p) => {
                if p.master_id.is_some() {
                    return p.master_id;
                }
                cur = p.id;
            }
            None => break,
        }
    }
    None
}

fn find_shape_parent_and_z(page: &Page, shape_id: ShapeId) -> (Option<ShapeId>, usize) {
    if let Some(pos) = page.top_level.iter().position(|&id| id == shape_id) {
        return (None, pos);
    }
    for s in &page.shapes {
        if s.kind == ShapeKind::Group {
            if let Some(pos) = s.children.iter().position(|&id| id == shape_id) {
                return (Some(s.id), pos);
            }
        }
    }
    (None, page.top_level.len())
}

// ── Bounded closed-ring flattening ───────────────────────────────────────────

fn flatten_closed_rings_bounded(
    path: &VecPath,
    tol: f64,
    total_verts: &mut usize,
) -> Result<Vec<Vec<(f64, f64)>>, BooleanError> {
    let mut rings: Vec<Vec<(f64, f64)>> = Vec::new();
    let mut cur: Vec<(f64, f64)> = Vec::new();
    let mut pen = (0.0, 0.0);
    let mut start: Option<(f64, f64)> = None;

    let push_pt = |cur: &mut Vec<(f64, f64)>, pt: (f64, f64), total: &mut usize| -> Result<(), BooleanError> {
        if !pt.0.is_finite() || !pt.1.is_finite() || pt.0.abs() > MAX_COORD_ABS || pt.1.abs() > MAX_COORD_ABS {
            return Err(BooleanError::NonFiniteGeometry);
        }
        *total = total.saturating_add(1);
        if *total > MAX_BOOL_VERTICES {
            return Err(BooleanError::TooManyVertices);
        }
        cur.push(pt);
        Ok(())
    };

    let finish_if_closed = |cur: &mut Vec<(f64, f64)>, start_pt: Option<(f64, f64)>, rings: &mut Vec<Vec<(f64, f64)>>| {
        if cur.len() >= 3 {
            if let (Some(s), Some(&last)) = (start_pt, cur.last()) {
                if (last.0 - s.0).hypot(last.1 - s.1) <= CLOSE_TOL_IN {
                    rings.push(std::mem::take(cur));
                    return;
                }
            }
        }
        cur.clear();
    };

    for &step in &path.steps {
        match step {
            PathStep::MoveTo(x, y) => {
                finish_if_closed(&mut cur, start, &mut rings);
                push_pt(&mut cur, (x, y), total_verts)?;
                pen = (x, y);
                start = Some((x, y));
            }
            PathStep::LineTo(x, y) => {
                if start.is_none() {
                    push_pt(&mut cur, pen, total_verts)?;
                    start = Some(pen);
                }
                push_pt(&mut cur, (x, y), total_verts)?;
                pen = (x, y);
            }
            PathStep::CubicTo(x1, y1, x2, y2, x3, y3) => {
                if !x1.is_finite()
                    || !y1.is_finite()
                    || !x2.is_finite()
                    || !y2.is_finite()
                    || !x3.is_finite()
                    || !y3.is_finite()
                {
                    return Err(BooleanError::NonFiniteGeometry);
                }
                if start.is_none() {
                    push_pt(&mut cur, pen, total_verts)?;
                    start = Some(pen);
                }
                flatten_cubic_bounded(
                    pen,
                    (x1, y1),
                    (x2, y2),
                    (x3, y3),
                    tol.max(1e-4),
                    0,
                    &mut cur,
                    total_verts,
                )?;
                pen = (x3, y3);
            }
            PathStep::Close => {
                if cur.len() >= 3 {
                    rings.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
                start = None;
            }
        }
    }
    finish_if_closed(&mut cur, start, &mut rings);
    Ok(rings)
}

#[allow(clippy::too_many_arguments)]
fn flatten_cubic_bounded(
    p0: (f64, f64),
    p1: (f64, f64),
    p2: (f64, f64),
    p3: (f64, f64),
    tol: f64,
    depth: u8,
    out: &mut Vec<(f64, f64)>,
    total_verts: &mut usize,
) -> Result<(), BooleanError> {
    let d1 = point_line_dist(p1, p0, p3);
    let d2 = point_line_dist(p2, p0, p3);
    if depth >= 9 || d1.max(d2) <= tol {
        if !p3.0.is_finite() || !p3.1.is_finite() || p3.0.abs() > MAX_COORD_ABS || p3.1.abs() > MAX_COORD_ABS {
            return Err(BooleanError::NonFiniteGeometry);
        }
        *total_verts = total_verts.saturating_add(1);
        if *total_verts > MAX_BOOL_VERTICES {
            return Err(BooleanError::TooManyVertices);
        }
        out.push(p3);
        return Ok(());
    }
    let m01 = mid(p0, p1);
    let m12 = mid(p1, p2);
    let m23 = mid(p2, p3);
    let m012 = mid(m01, m12);
    let m123 = mid(m12, m23);
    let m = mid(m012, m123);
    flatten_cubic_bounded(p0, m01, m012, m, tol, depth + 1, out, total_verts)?;
    flatten_cubic_bounded(m, m123, m23, p3, tol, depth + 1, out, total_verts)
}

#[inline]
fn mid(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    ((a.0 + b.0) * 0.5, (a.1 + b.1) * 0.5)
}

fn point_line_dist(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let len = dx.hypot(dy);
    if len < 1e-12 {
        return (p.0 - a.0).hypot(p.1 - a.1);
    }
    ((p.0 - a.0) * dy - (p.1 - a.1) * dx).abs() / len
}

// ── Planar Arrangement / DCEL Boolean Engine ─────────────────────────────────

struct InputPath {
    rings: Vec<Vec<(f64, f64)>>,
    rule: FillRule,
    aabb: [f64; 4],
}

struct InputPolygon {
    paths: Vec<InputPath>,
    aabb: [f64; 4],
}

impl InputPolygon {
    fn contains_point(&self, px: f64, py: f64) -> bool {
        if !aabb_contains_point(self.aabb, px, py) {
            return false;
        }
        for path in &self.paths {
            if aabb_contains_point(path.aabb, px, py)
                && point_in_rings(&path.rings, px, py, path.rule)
            {
                return true;
            }
        }
        false
    }
}

fn ring_aabb(ring: &[(f64, f64)]) -> [f64; 4] {
    let mut x0 = f64::INFINITY;
    let mut y0 = f64::INFINITY;
    let mut x1 = f64::NEG_INFINITY;
    let mut y1 = f64::NEG_INFINITY;
    for &(x, y) in ring {
        if x.is_finite() && y.is_finite() {
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
    }
    [x0, y0, x1, y1]
}

fn rings_aabb(rings: &[Vec<(f64, f64)>]) -> [f64; 4] {
    let mut bb = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    for r in rings {
        let rb = ring_aabb(r);
        bb[0] = bb[0].min(rb[0]);
        bb[1] = bb[1].min(rb[1]);
        bb[2] = bb[2].max(rb[2]);
        bb[3] = bb[3].max(rb[3]);
    }
    bb
}

fn merge_path_aabbs(paths: &[InputPath]) -> [f64; 4] {
    let mut bb = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    for p in paths {
        bb[0] = bb[0].min(p.aabb[0]);
        bb[1] = bb[1].min(p.aabb[1]);
        bb[2] = bb[2].max(p.aabb[2]);
        bb[3] = bb[3].max(p.aabb[3]);
    }
    bb
}

#[inline]
fn aabb_contains_point(bb: [f64; 4], x: f64, y: f64) -> bool {
    x >= bb[0] - MERGE_EPS
        && x <= bb[2] + MERGE_EPS
        && y >= bb[1] - MERGE_EPS
        && y <= bb[3] + MERGE_EPS
}

/// Returns `true` when `ring` has at least 3 vertices that are not all collinear.
/// Unlike `ring_signed_area(ring).abs() > AREA_EPS`, this accepts self-intersecting
/// symmetric bowties (whose signed lobe areas cancel to 0) while still rejecting
/// degenerate 1D collinear loops.
fn is_ring_non_degenerate(ring: &[(f64, f64)]) -> bool {
    if ring.len() < 3 {
        return false;
    }
    if ring_signed_area(ring).abs() > AREA_EPS {
        return true;
    }
    let p0 = ring[0];
    let mut farthest = p0;
    let mut best_d = 0.0f64;
    for &p in &ring[1..] {
        let d = (p.0 - p0.0).hypot(p.1 - p0.1);
        if d > best_d {
            best_d = d;
            farthest = p;
        }
    }
    if best_d <= MERGE_EPS {
        return false;
    }
    ring.iter()
        .any(|&p| point_line_dist(p, p0, farthest) > MERGE_EPS)
}

#[derive(Clone, Copy)]
struct RawSeg {
    a: (f64, f64),
    b: (f64, f64),
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
}

impl RawSeg {
    fn new(a: (f64, f64), b: (f64, f64)) -> Self {
        RawSeg {
            a,
            b,
            min_x: a.0.min(b.0),
            min_y: a.1.min(b.1),
            max_x: a.0.max(b.0),
            max_y: a.1.max(b.1),
        }
    }
}

struct VertexPool {
    pts: Vec<(f64, f64)>,
    grid: HashMap<(i64, i64), Vec<usize>>,
}

impl VertexPool {
    fn new() -> Self {
        VertexPool {
            pts: Vec::new(),
            grid: HashMap::new(),
        }
    }

    fn intern(&mut self, p: (f64, f64)) -> Result<usize, BooleanError> {
        if !p.0.is_finite() || !p.1.is_finite() || p.0.abs() > MAX_COORD_ABS || p.1.abs() > MAX_COORD_ABS {
            return Err(BooleanError::NonFiniteGeometry);
        }
        let cx = (p.0 / VERTEX_CELL).floor() as i64;
        let cy = (p.1 / VERTEX_CELL).floor() as i64;
        let mut best: Option<(usize, f64)> = None;
        for dx in -1..=1 {
            for dy in -1..=1 {
                if let Some(bucket) = self.grid.get(&(cx + dx, cy + dy)) {
                    for &vid in bucket {
                        let q = self.pts[vid];
                        let d = (p.0 - q.0).hypot(p.1 - q.1);
                        if d <= MERGE_EPS && best.map_or(true, |(_, bd)| d < bd) {
                            best = Some((vid, d));
                        }
                    }
                }
            }
        }
        if let Some((vid, _)) = best {
            return Ok(vid);
        }
        let vid = self.pts.len();
        self.pts.push(p);
        self.grid.entry((cx, cy)).or_default().push(vid);
        Ok(vid)
    }
}

struct BoundedFace {
    /// Directed half-edges of the CCW outer boundary cycle.
    outer_hes: Vec<usize>,
    /// Outer cycle vertices (for PIP tests).
    outer_pts: Vec<(f64, f64)>,
    /// Axis-aligned bounding box of `outer_pts`.
    aabb: [f64; 4],
    /// Directed half-edges of every attached CW inner hole cycle.
    hole_hes: Vec<Vec<usize>>,
    /// Hole vertex rings (for interior sample verification).
    hole_pts: Vec<Vec<(f64, f64)>>,
    /// Positive area of `outer_pts`.
    outer_area: f64,
    /// Bitmask of input shapes containing this elementary face (`bit k` = shape `k`).
    mask: u64,
}

fn run_boolean_arrangement(
    inputs: &[InputPolygon],
    op: BoolOp,
) -> Result<Vec<Vec<Vec<(f64, f64)>>>, BooleanError> {
    if inputs.len() < 2 {
        return Err(BooleanError::InsufficientShapes);
    }
    if inputs.len() > MAX_BOOL_SHAPES {
        return Err(BooleanError::TooManyShapes);
    }

    // 1. Validate inputs and collect raw segments.
    let mut segs: Vec<RawSeg> = Vec::new();
    let mut total_verts = 0usize;
    let mut clean_inputs: Vec<InputPolygon> = Vec::with_capacity(inputs.len());
    for (idx, poly) in inputs.iter().enumerate() {
        let mut cleaned_paths: Vec<InputPath> = Vec::with_capacity(poly.paths.len());
        for path in &poly.paths {
            let mut cleaned_rings = Vec::new();
            for ring in &path.rings {
                for &(x, y) in ring {
                    if !x.is_finite()
                        || !y.is_finite()
                        || x.abs() > MAX_COORD_ABS
                        || y.abs() > MAX_COORD_ABS
                    {
                        return Err(BooleanError::NonFiniteGeometry);
                    }
                }
                let c = clean_ring(ring);
                if is_ring_non_degenerate(&c) {
                    total_verts = total_verts.saturating_add(c.len());
                    if total_verts > MAX_BOOL_VERTICES {
                        return Err(BooleanError::TooManyVertices);
                    }
                    for i in 0..c.len() {
                        let a = c[i];
                        let b = c[(i + 1) % c.len()];
                        if (b.0 - a.0).hypot(b.1 - a.1) > MERGE_EPS {
                            segs.push(RawSeg::new(a, b));
                        }
                    }
                    cleaned_rings.push(c);
                }
            }
            if !cleaned_rings.is_empty() {
                let aabb = rings_aabb(&cleaned_rings);
                cleaned_paths.push(InputPath {
                    rings: cleaned_rings,
                    rule: path.rule,
                    aabb,
                });
            }
        }
        if cleaned_paths.is_empty() {
            return Err(BooleanError::NoClosedGeometry(idx as ShapeId));
        }
        let aabb = merge_path_aabbs(&cleaned_paths);
        clean_inputs.push(InputPolygon {
            paths: cleaned_paths,
            aabb,
        });
    }

    if segs.is_empty() {
        return Err(BooleanError::EmptyResult);
    }

    // 2. Sweep-and-prune along X with hard pair-check & intersection ceilings.
    let mut order: Vec<usize> = (0..segs.len()).collect();
    order.sort_by(|&i, &j| segs[i].min_x.total_cmp(&segs[j].min_x));

    let mut splits: Vec<Vec<f64>> = vec![Vec::new(); segs.len()];
    let mut intersections = 0usize;
    let mut pair_checks = 0usize;

    for oi in 0..order.len() {
        let i = order[oi];
        let sa = segs[i];
        let limit_x = sa.max_x + SNAP_EPS;
        for &j in &order[(oi + 1)..] {
            let sb = segs[j];
            if sb.min_x > limit_x {
                break;
            }
            if sb.max_y < sa.min_y - SNAP_EPS || sb.min_y > sa.max_y + SNAP_EPS {
                continue;
            }
            pair_checks = pair_checks.saturating_add(1);
            if pair_checks > MAX_BOOL_PAIR_CHECKS {
                return Err(BooleanError::TooManyIntersections);
            }
            let added = if i < j {
                let (left, right) = splits.split_at_mut(j);
                intersect_segments(sa.a, sa.b, sb.a, sb.b, &mut left[i], &mut right[0])
            } else {
                let (left, right) = splits.split_at_mut(i);
                intersect_segments(sa.a, sa.b, sb.a, sb.b, &mut right[0], &mut left[j])
            };
            if added > 0 {
                intersections = intersections.saturating_add(added);
                if intersections > MAX_BOOL_INTERSECTIONS {
                    return Err(BooleanError::TooManyIntersections);
                }
            }
        }
    }

    // 3. Split segments into atomic sub-segments and snap endpoints into planar graph G=(V,E).
    let mut pool = VertexPool::new();
    let mut edge_set: HashSet<(usize, usize)> = HashSet::new();

    for (si, seg) in segs.iter().enumerate() {
        let mut ts = std::mem::take(&mut splits[si]);
        ts.push(0.0);
        ts.push(1.0);
        ts.sort_by(|a, b| a.total_cmp(b));
        let mut dedup_t: Vec<f64> = Vec::with_capacity(ts.len());
        for t in ts {
            let tc = t.clamp(0.0, 1.0);
            if dedup_t.last().map_or(true, |&prev| (tc - prev).abs() > 1e-9) {
                dedup_t.push(tc);
            }
        }
        for w in dedup_t.windows(2) {
            let t0 = w[0];
            let t1 = w[1];
            let p0 = (
                seg.a.0 + (seg.b.0 - seg.a.0) * t0,
                seg.a.1 + (seg.b.1 - seg.a.1) * t0,
            );
            let p1 = (
                seg.a.0 + (seg.b.0 - seg.a.0) * t1,
                seg.a.1 + (seg.b.1 - seg.a.1) * t1,
            );
            let u = pool.intern(p0)?;
            let v = pool.intern(p1)?;
            if u != v {
                let key = if u < v { (u, v) } else { (v, u) };
                edge_set.insert(key);
            }
        }
    }

    if edge_set.is_empty() {
        return Err(BooleanError::EmptyResult);
    }

    // Prune any dangling degree-1 vertices iteratively so only closed cycles remain.
    let num_verts = pool.pts.len();
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); num_verts];
    for &(u, v) in &edge_set {
        adj[u].push(v);
        adj[v].push(u);
    }
    let mut deg: Vec<usize> = adj.iter().map(Vec::len).collect();
    let mut prune_q: VecDeque<usize> = (0..num_verts).filter(|&v| deg[v] == 1).collect();
    while let Some(u) = prune_q.pop_front() {
        if deg[u] != 1 {
            continue;
        }
        deg[u] = 0;
        let neighbors = adj[u].clone();
        for w in neighbors {
            let key = if u < w { (u, w) } else { (w, u) };
            if edge_set.remove(&key) && deg[w] > 0 {
                deg[w] -= 1;
                if deg[w] == 1 {
                    prune_q.push_back(w);
                }
            }
        }
    }

    if edge_set.is_empty() {
        return Err(BooleanError::EmptyResult);
    }

    // 4. Build directed half-edges and trace all minimal DCEL face cycles.
    let mut edges: Vec<(usize, usize)> = edge_set.into_iter().collect();
    edges.sort_unstable();
    let num_hes = edges.len() * 2;
    let mut he_from: Vec<usize> = Vec::with_capacity(num_hes);
    let mut he_to: Vec<usize> = Vec::with_capacity(num_hes);
    let mut outgoing: Vec<Vec<usize>> = vec![Vec::new(); num_verts];

    for (ei, &(u, v)) in edges.iter().enumerate() {
        let h0 = ei * 2;
        let h1 = ei * 2 + 1;
        he_from.push(u);
        he_to.push(v);
        he_from.push(v);
        he_to.push(u);
        outgoing[u].push(h0);
        outgoing[v].push(h1);
    }

    // Sort outgoing half-edges CCW by angle around each vertex and record index.
    let mut out_pos: Vec<usize> = vec![0; num_hes];
    for (u, list) in outgoing.iter_mut().enumerate() {
        let pu = pool.pts[u];
        list.sort_by(|&ha, &hb| {
            let pa = pool.pts[he_to[ha]];
            let pb = pool.pts[he_to[hb]];
            let aa = (pa.1 - pu.1).atan2(pa.0 - pu.0);
            let ab = (pb.1 - pu.1).atan2(pb.0 - pu.0);
            aa.total_cmp(&ab)
        });
        for (idx, &h) in list.iter().enumerate() {
            out_pos[h] = idx;
        }
    }

    // Next half-edge turning sharpest LEFT (traces bounded faces CCW, outer/holes CW).
    let mut next_he: Vec<usize> = vec![0; num_hes];
    for h in 0..num_hes {
        let v = he_to[h];
        let twin = h ^ 1;
        let list = &outgoing[v];
        let d = list.len();
        if d > 0 {
            let idx = out_pos[twin];
            let prev_idx = if idx == 0 { d - 1 } else { idx - 1 };
            next_he[h] = list[prev_idx];
        }
    }

    let mut visited_he = vec![false; num_hes];
    let mut faces: Vec<BoundedFace> = Vec::new();
    let mut cw_holes: Vec<(Vec<usize>, Vec<(f64, f64)>, f64)> = Vec::new();

    for start_h in 0..num_hes {
        if visited_he[start_h] {
            continue;
        }
        let mut cyc_hes = Vec::new();
        let mut cyc_pts = Vec::new();
        let mut cur = start_h;
        for _ in 0..=num_hes {
            if visited_he[cur] {
                break;
            }
            visited_he[cur] = true;
            cyc_hes.push(cur);
            cyc_pts.push(pool.pts[he_from[cur]]);
            cur = next_he[cur];
            if cur == start_h {
                break;
            }
        }
        if cyc_pts.len() < 3 {
            continue;
        }
        let area = ring_signed_area(&cyc_pts);
        if area > AREA_EPS {
            let aabb = ring_aabb(&cyc_pts);
            faces.push(BoundedFace {
                outer_hes: cyc_hes,
                outer_pts: cyc_pts,
                aabb,
                hole_hes: Vec::new(),
                hole_pts: Vec::new(),
                outer_area: area,
                mask: 0,
            });
        } else if area < -AREA_EPS {
            cw_holes.push((cyc_hes, cyc_pts, -area));
        }
    }

    if faces.is_empty() {
        return Err(BooleanError::EmptyResult);
    }

    // Attach each CW hole cycle to its immediate enclosing CCW face (smallest strictly-larger area).
    for (h_hes, h_pts, h_area) in cw_holes {
        let Some(&probe) = h_pts.first() else {
            continue;
        };
        let mut best_face: Option<(usize, f64)> = None;
        for (fi, face) in faces.iter().enumerate() {
            if h_area + AREA_EPS < face.outer_area
                && aabb_contains_point(face.aabb, probe.0, probe.1)
                && !point_on_ring_boundary(&face.outer_pts, probe)
                && point_in_simple_ring(&face.outer_pts, probe)
                && best_face.map_or(true, |(_, ba)| face.outer_area < ba)
            {
                best_face = Some((fi, face.outer_area));
            }
        }
        if let Some((fi, _)) = best_face {
            faces[fi].hole_hes.push(h_hes);
            faces[fi].hole_pts.push(h_pts);
        }
    }

    // 5. Find a guaranteed strictly-interior sample point for each bounded face
    //    and classify it against every input polygon.
    let graph_segs: Vec<RawSeg> = edges
        .iter()
        .map(|&(u, v)| RawSeg::new(pool.pts[u], pool.pts[v]))
        .collect();

    let n_shapes = clean_inputs.len();
    for face in &mut faces {
        let Some(sample) = find_face_interior_point(&face.outer_pts, &face.hole_pts, &graph_segs) else {
            continue;
        };
        let mut mask = 0u64;
        for (k, poly) in clean_inputs.iter().enumerate() {
            if poly.contains_point(sample.0, sample.1) {
                mask |= 1u64 << k;
            }
        }
        face.mask = mask;
    }

    // 6. Select faces & reconstruct dissolved boundary rings.
    match op {
        BoolOp::Union | BoolOp::Subtract | BoolOp::Intersect | BoolOp::Exclude => {
            let full_mask: u64 = if n_shapes == 64 {
                u64::MAX
            } else {
                (1u64 << n_shapes) - 1
            };
            let selected: Vec<usize> = faces
                .iter()
                .enumerate()
                .filter(|(_, f)| match op {
                    BoolOp::Union => f.mask != 0,
                    BoolOp::Subtract => (f.mask & 1) != 0 && (f.mask & !1u64) == 0,
                    BoolOp::Intersect => f.mask == full_mask,
                    BoolOp::Exclude => f.mask.count_ones() % 2 == 1,
                    BoolOp::Fragment => false,
                })
                .map(|(fi, _)| fi)
                .collect();

            if selected.is_empty() {
                return Err(BooleanError::EmptyResult);
            }
            let rings = reconstruct_region_rings(
                &faces,
                &selected,
                num_hes,
                &he_from,
                &he_to,
                &outgoing,
                &out_pos,
                &pool.pts,
            );
            if rings.is_empty() {
                return Err(BooleanError::EmptyResult);
            }
            Ok(vec![rings])
        }
        BoolOp::Fragment => {
            // Map each half-edge to the bounded face owning it (outer or hole).
            let mut he_owner: Vec<Option<usize>> = vec![None; num_hes];
            for (fi, face) in faces.iter().enumerate() {
                for &h in &face.outer_hes {
                    he_owner[h] = Some(fi);
                }
                for hole in &face.hole_hes {
                    for &h in hole {
                        he_owner[h] = Some(fi);
                    }
                }
            }

            // Connected components of non-empty faces with identical membership mask.
            let mut visited_face = vec![false; faces.len()];
            let mut fragments: Vec<Vec<Vec<(f64, f64)>>> = Vec::new();
            for start_f in 0..faces.len() {
                if visited_face[start_f] || faces[start_f].mask == 0 {
                    continue;
                }
                let target_mask = faces[start_f].mask;
                let mut comp = Vec::new();
                let mut q = VecDeque::new();
                visited_face[start_f] = true;
                q.push_back(start_f);
                while let Some(fi) = q.pop_front() {
                    comp.push(fi);
                    let f_ref = &faces[fi];
                    for &h in f_ref
                        .outer_hes
                        .iter()
                        .chain(f_ref.hole_hes.iter().flat_map(|v| v.iter()))
                    {
                        if let Some(nbr) = he_owner[h ^ 1] {
                            if !visited_face[nbr] && faces[nbr].mask == target_mask {
                                visited_face[nbr] = true;
                                q.push_back(nbr);
                            }
                        }
                    }
                }
                let rings = reconstruct_region_rings(
                    &faces,
                    &comp,
                    num_hes,
                    &he_from,
                    &he_to,
                    &outgoing,
                    &out_pos,
                    &pool.pts,
                );
                if !rings.is_empty() {
                    if fragments.len() >= MAX_BOOL_FRAGMENTS {
                        return Err(BooleanError::TooManyFragments);
                    }
                    fragments.push(rings);
                }
            }

            if fragments.is_empty() {
                return Err(BooleanError::EmptyResult);
            }
            Ok(fragments)
        }
    }
}

/// Dissolves shared edges among `selected_faces` via half-edge twin cancellation
/// and traces clean, simplified closed boundary rings.
#[allow(clippy::too_many_arguments)]
fn reconstruct_region_rings(
    faces: &[BoundedFace],
    selected_faces: &[usize],
    num_hes: usize,
    he_from: &[usize],
    he_to: &[usize],
    outgoing: &[Vec<usize>],
    out_pos: &[usize],
    pts: &[(f64, f64)],
) -> Vec<Vec<(f64, f64)>> {
    let mut in_region = vec![false; num_hes];
    for &fi in selected_faces {
        let f = &faces[fi];
        for &h in &f.outer_hes {
            in_region[h] = true;
        }
        for hole in &f.hole_hes {
            for &h in hole {
                in_region[h] = true;
            }
        }
    }

    // Cancel any half-edge whose twin is also inside the selected region.
    let mut alive = vec![false; num_hes];
    for h in 0..num_hes {
        if in_region[h] && !in_region[h ^ 1] {
            alive[h] = true;
        }
    }

    let mut used = vec![false; num_hes];
    let mut rings: Vec<Vec<(f64, f64)>> = Vec::new();

    for start_h in 0..num_hes {
        if !alive[start_h] || used[start_h] {
            continue;
        }
        let mut ring_pts = Vec::new();
        let mut cur = start_h;
        for _ in 0..=num_hes {
            if used[cur] {
                break;
            }
            used[cur] = true;
            ring_pts.push(pts[he_from[cur]]);
            let v = he_to[cur];
            let twin = cur ^ 1;
            let list = &outgoing[v];
            let d = list.len();
            if d == 0 {
                break;
            }
            // Pick the sharpest-left surviving outgoing half-edge from `v` relative to `twin`.
            let start_idx = out_pos[twin];
            let mut next_opt = None;
            for step in 1..=d {
                let cand_idx = (start_idx + d - step) % d;
                let cand_h = list[cand_idx];
                if alive[cand_h] && !used[cand_h] {
                    next_opt = Some(cand_h);
                    break;
                }
            }
            match next_opt {
                Some(nh) => {
                    cur = nh;
                    if cur == start_h {
                        break;
                    }
                }
                None => break,
            }
        }

        let cleaned = simplify_collinear_ring(&clean_ring(&ring_pts));
        if cleaned.len() >= 3 && ring_signed_area(&cleaned).abs() > AREA_EPS {
            rings.push(cleaned);
        }
    }

    // Order outer CCW rings before CW hole rings deterministically (largest outer first).
    rings.sort_by(|a, b| {
        let aa = ring_signed_area(a);
        let ab = ring_signed_area(b);
        let a_outer = aa > 0.0;
        let b_outer = ab > 0.0;
        b_outer
            .cmp(&a_outer)
            .then_with(|| ab.abs().total_cmp(&aa.abs()))
    });
    rings
}

// ── Segment intersection, interior sampling & ring cleanup ───────────────────

/// Computes proper crossings, collinear overlaps, and endpoint T-junction splits
/// between segments `(a0, a1)` and `(b0, b1)`, appending split parameters `t in (0, 1)`
/// to `splits_a` and `u in (0, 1)` to `splits_b`. Returns the number of splits recorded.
fn intersect_segments(
    a0: (f64, f64),
    a1: (f64, f64),
    b0: (f64, f64),
    b1: (f64, f64),
    splits_a: &mut Vec<f64>,
    splits_b: &mut Vec<f64>,
) -> usize {
    let dax = a1.0 - a0.0;
    let day = a1.1 - a0.1;
    let dbx = b1.0 - b0.0;
    let dby = b1.1 - b0.1;
    let len_a2 = dax * dax + day * day;
    let len_b2 = dbx * dbx + dby * dby;
    if len_a2 < 1e-18 || len_b2 < 1e-18 {
        return 0;
    }
    let len_a = len_a2.sqrt();
    let len_b = len_b2.sqrt();
    // Scale-independent endpoint parameter margins derived from spatial MERGE_EPS.
    let eps_a = (MERGE_EPS / len_a).clamp(1e-12, 0.25);
    let eps_b = (MERGE_EPS / len_b).clamp(1e-12, 0.25);

    let mut count = 0usize;
    let mut push_t = |vec: &mut Vec<f64>, param: f64, eps: f64| {
        if param > eps && param < 1.0 - eps {
            vec.push(param);
            count += 1;
        }
    };

    // Endpoint-on-segment checks (handles collinear overlaps & exact/near T-junctions).
    for &q in &[b0, b1] {
        let t = ((q.0 - a0.0) * dax + (q.1 - a0.1) * day) / len_a2;
        if t > eps_a && t < 1.0 - eps_a {
            let px = a0.0 + t * dax;
            let py = a0.1 + t * day;
            if (q.0 - px).hypot(q.1 - py) <= SNAP_EPS {
                push_t(splits_a, t, eps_a);
            }
        }
    }
    for &p in &[a0, a1] {
        let u = ((p.0 - b0.0) * dbx + (p.1 - b0.1) * dby) / len_b2;
        if u > eps_b && u < 1.0 - eps_b {
            let qx = b0.0 + u * dbx;
            let qy = b0.1 + u * dby;
            if (p.0 - qx).hypot(p.1 - qy) <= SNAP_EPS {
                push_t(splits_b, u, eps_b);
            }
        }
    }

    // Proper line-line crossing.
    let denom = dax * dby - day * dbx;
    let scale = len_a * len_b;
    if denom.abs() > 1e-12 * scale {
        let rx = b0.0 - a0.0;
        let ry = b0.1 - a0.1;
        let t = (rx * dby - ry * dbx) / denom;
        let u = (rx * day - ry * dax) / denom;
        if t >= -eps_a && t <= 1.0 + eps_a && u >= -eps_b && u <= 1.0 + eps_b {
            let tc = t.clamp(0.0, 1.0);
            let uc = u.clamp(0.0, 1.0);
            push_t(splits_a, tc, eps_a);
            push_t(splits_b, uc, eps_b);
        }
    }

    count
}

/// Finds a guaranteed strictly-interior point of CCW face `outer` avoiding all
/// inner `holes` and every edge of the planar arrangement `graph_segs`.
fn find_face_interior_point(
    outer: &[(f64, f64)],
    holes: &[Vec<(f64, f64)>],
    graph_segs: &[RawSeg],
) -> Option<(f64, f64)> {
    let n = outer.len();
    if n < 3 {
        return None;
    }

    // Sort candidate edges by length descending so the longest, best-conditioned edge runs first.
    let mut edge_indices: Vec<(usize, f64)> = (0..n)
        .map(|i| {
            let a = outer[i];
            let b = outer[(i + 1) % n];
            (i, (b.0 - a.0).hypot(b.1 - a.1))
        })
        .filter(|&(_, len)| len > 1e-7)
        .collect();
    edge_indices.sort_by(|a, b| b.1.total_cmp(&a.1));

    for &(ei, len) in edge_indices.iter().take(16) {
        let a = outer[ei];
        let b = outer[(ei + 1) % n];
        let nx = -(b.1 - a.1) / len;
        let ny = (b.0 - a.0) / len;

        for &frac in &[0.5, 0.37, 0.63, 0.23, 0.77] {
            let mx = a.0 + (b.0 - a.0) * frac;
            let my = a.1 + (b.1 - a.1) * frac;
            let mut t_min = f64::INFINITY;

            for seg in graph_segs {
                // Fast half-space & current-best AABB rejection before solving ray intersection.
                if (nx >= 0.0 && seg.max_x < mx - SNAP_EPS)
                    || (nx <= 0.0 && seg.min_x > mx + SNAP_EPS)
                    || (ny >= 0.0 && seg.max_y < my - SNAP_EPS)
                    || (ny <= 0.0 && seg.min_y > my + SNAP_EPS)
                {
                    continue;
                }
                if t_min.is_finite() {
                    let bx = mx + t_min * nx;
                    let by = my + t_min * ny;
                    let r_min_x = mx.min(bx) - SNAP_EPS;
                    let r_max_x = mx.max(bx) + SNAP_EPS;
                    let r_min_y = my.min(by) - SNAP_EPS;
                    let r_max_y = my.max(by) + SNAP_EPS;
                    if seg.max_x < r_min_x
                        || seg.min_x > r_max_x
                        || seg.max_y < r_min_y
                        || seg.min_y > r_max_y
                    {
                        continue;
                    }
                }
                if let Some(t) = ray_segment_hit((mx, my), (nx, ny), seg.a, seg.b) {
                    if t > 1e-8 && t < t_min {
                        t_min = t;
                    }
                }
            }

            if t_min.is_finite() && t_min > 1e-8 {
                let cand = (mx + 0.5 * t_min * nx, my + 0.5 * t_min * ny);
                if point_in_simple_ring(outer, cand)
                    && !holes.iter().any(|h| point_in_simple_ring(h, cand))
                {
                    return Some(cand);
                }
            }
        }
    }

    // Fallback: test midpoint of ear triangles.
    for i in 0..n {
        let prev = outer[(i + n - 1) % n];
        let curr = outer[i];
        let next = outer[(i + 1) % n];
        let cross = (curr.0 - prev.0) * (next.1 - curr.1) - (curr.1 - prev.1) * (next.0 - curr.0);
        if cross > 1e-12 {
            let cand = (
                (prev.0 + curr.0 + next.0) / 3.0,
                (prev.1 + curr.1 + next.1) / 3.0,
            );
            if point_in_simple_ring(outer, cand)
                && !holes.iter().any(|h| point_in_simple_ring(h, cand))
            {
                return Some(cand);
            }
        }
    }
    None
}

/// Ray `o + t * d` (`t > 0`) vs segment `p -> q` intersection parameter `t`.
fn ray_segment_hit(
    o: (f64, f64),
    d: (f64, f64),
    p: (f64, f64),
    q: (f64, f64),
) -> Option<f64> {
    let sx = q.0 - p.0;
    let sy = q.1 - p.1;
    let denom = d.0 * sy - d.1 * sx;
    if denom.abs() < 1e-12 {
        // Ray parallel to segment: check if segment lies on the ray line ahead of `o`.
        let vx = p.0 - o.0;
        let vy = p.1 - o.1;
        let perp = (vx * d.1 - vy * d.0).abs();
        if perp <= 1e-9 {
            let t0 = vx * d.0 + vy * d.1;
            let t1 = (q.0 - o.0) * d.0 + (q.1 - o.1) * d.1;
            let mut best = f64::INFINITY;
            if t0 > 1e-8 {
                best = best.min(t0);
            }
            if t1 > 1e-8 {
                best = best.min(t1);
            }
            return best.is_finite().then_some(best);
        }
        return None;
    }
    let rx = p.0 - o.0;
    let ry = p.1 - o.1;
    let t = (rx * sy - ry * sx) / denom;
    let u = (rx * d.1 - ry * d.0) / denom;
    if t > 1e-8 && u >= -1e-7 && u <= 1.0 + 1e-7 {
        Some(t)
    } else {
        None
    }
}

fn point_on_ring_boundary(ring: &[(f64, f64)], p: (f64, f64)) -> bool {
    let n = ring.len();
    for i in 0..n {
        let a = ring[i];
        let b = ring[(i + 1) % n];
        let dx = b.0 - a.0;
        let dy = b.1 - a.1;
        let l2 = dx * dx + dy * dy;
        let t = if l2 < 1e-18 {
            0.0
        } else {
            (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / l2).clamp(0.0, 1.0)
        };
        let qx = a.0 + t * dx;
        let qy = a.1 + t * dy;
        if (p.0 - qx).hypot(p.1 - qy) <= MERGE_EPS * 2.0 {
            return true;
        }
    }
    false
}

fn point_in_simple_ring(ring: &[(f64, f64)], p: (f64, f64)) -> bool {
    let n = ring.len();
    if n < 3 {
        return false;
    }
    let mut inside = false;
    for i in 0..n {
        let (x0, y0) = ring[i];
        let (x1, y1) = ring[(i + 1) % n];
        if (y0 > p.1) != (y1 > p.1) {
            let x_int = x0 + (p.1 - y0) * (x1 - x0) / (y1 - y0);
            if p.0 < x_int {
                inside = !inside;
            }
        }
    }
    inside
}

/// Removes consecutive coincident points (including wrap-around).
fn clean_ring(ring: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let mut out: Vec<(f64, f64)> = Vec::with_capacity(ring.len());
    for &p in ring {
        if !p.0.is_finite() || !p.1.is_finite() {
            continue;
        }
        if out
            .last()
            .map_or(true, |&prev| (p.0 - prev.0).hypot(p.1 - prev.1) > MERGE_EPS)
        {
            out.push(p);
        }
    }
    while out.len() >= 2 {
        let first = out[0];
        let Some(&last) = out.last() else { break };
        if (first.0 - last.0).hypot(first.1 - last.1) <= MERGE_EPS {
            out.pop();
        } else {
            break;
        }
    }
    out
}

/// Sequentially collapses collinear intermediate vertices along straight boundary
/// runs without accumulating curve drift or dropping below 3 vertices.
fn simplify_collinear_ring(ring: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let n = ring.len();
    if n < 4 {
        return ring.to_vec();
    }

    let mut out: Vec<(f64, f64)> = Vec::with_capacity(n);
    out.push(ring[0]);
    let mut skipped: Vec<(f64, f64)> = Vec::new();

    for i in 1..n {
        let p = ring[i];
        let nxt = ring[(i + 1) % n];
        let Some(&anchor) = out.last() else {
            out.push(p);
            continue;
        };
        let remaining_after = n - 1 - i;
        let can_skip = out.len() + remaining_after >= 3
            && (p.0 - anchor.0) * (nxt.0 - p.0) + (p.1 - anchor.1) * (nxt.1 - p.1) >= 0.0
            && point_line_dist(p, anchor, nxt) <= COLLINEAR_EPS
            && skipped
                .iter()
                .all(|&sp| point_line_dist(sp, anchor, nxt) <= COLLINEAR_EPS);

        if can_skip {
            skipped.push(p);
        } else {
            out.push(p);
            skipped.clear();
        }
    }

    // Check wrap-around seam: test if `out[0]` is redundant between `out.last()` and `out[1]`
    // (only when all tail skipped points also stay within `COLLINEAR_EPS` of the chord).
    if out.len() > 3 {
        let last = out[out.len() - 1];
        let first = out[0];
        let second = out[1];
        let dot0 = (first.0 - last.0) * (second.0 - first.0)
            + (first.1 - last.1) * (second.1 - first.1);
        if dot0 >= 0.0
            && point_line_dist(first, last, second) <= COLLINEAR_EPS
            && skipped
                .iter()
                .all(|&sp| point_line_dist(sp, last, second) <= COLLINEAR_EPS)
        {
            out.remove(0);
        }
    }
    if out.len() > 3 {
        let prev = out[out.len() - 2];
        let last = out[out.len() - 1];
        let first = out[0];
        let dot_last = (last.0 - prev.0) * (first.0 - last.0)
            + (last.1 - prev.1) * (first.1 - last.1);
        if dot_last >= 0.0 && point_line_dist(last, prev, first) <= COLLINEAR_EPS {
            out.pop();
        }
    }

    out
}
