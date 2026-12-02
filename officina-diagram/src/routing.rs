//! Connector routing & glue resolution (`docs/spec/officina-diagram.md` §5.4, D2).
//!
//! Provides:
//! - Static glue (`ToPart >= 100`, pinned to a `ConnectionPoint` in parent/group coords)
//!   and dynamic glue (`ToPart == 3`, nearest edge/port with inferred outward direction).
//! - Spatial-windowed orthogonal (right-angle) obstacle-avoiding A* router on a bounded
//!   Hanan visibility grid (`<= MAX_ROUTE_GRID × MAX_ROUTE_GRID`, `MAX_ROUTE_EXPANSIONS = 4_096`)
//!   with bend penalty, clearance margin, deterministic L/Z fallback, parallel-segment nudge,
//!   overlapping-shape fallback, and self-loop routing (`from_sheet == to_sheet`).
//! - Straight, Center-to-Center, Tree/Hierarchy, and Curved (smooth C1 cubic Bézier) modes.
//! - Manual waypoint overrides preserved on partial edits, and fast live rerouting
//!   (`reroute_connected` / `reroute_affected`).

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};

use crate::geom::{apply, invert, mul, shape_to_parent, transformed_box_aabb, Affine2D, PathStep, IDENTITY};
use crate::model::{
    Cell, Connect, Diagram, GeomRow, GeomSection, Page, Shape, ShapeId, ShapeKind, ShapeText,
    StructureKind, FROM_PART_BEGIN, FROM_PART_END, MAX_CONNECTS, MAX_GROUP_DEPTH,
    MAX_REROUTES_PER_FRAME, MAX_ROUTE_EXPANSIONS, MAX_ROUTE_GRID, MAX_SHAPES_PER_PAGE,
    TO_PART_CONNECTION_BASE, TO_PART_WHOLE_SHAPE,
};
use crate::ops::DiagramOp;

/// ShapeSheet `User.*` cell storing optional manual interior waypoints (`"x1,y1;x2,y2;..."`).
pub const MANUAL_WAYPOINTS_CELL: &str = "User.AtriumManualWaypoints";

/// Bend cost penalty in inches for orthogonal A* (prefers fewer 90° turns).
const BEND_PENALTY_IN: f64 = 0.35;
/// Soft penalty when a grid segment runs very close to an obstacle margin.
const PROXIMITY_PENALTY_IN: f64 = 0.04;
/// Parallel trunk nudge step in inches.
const PARALLEL_NUDGE_IN: f64 = 0.08;
/// Maximum windowed obstacles considered per connector for fast Hanan grid construction.
const MAX_WINDOW_OBSTACLES: usize = 96;

/// Connector routing style (`RouteStyle` / `ShapeRouteStyle`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum RouteStyle {
    #[default]
    RightAngle = 1,
    Straight = 2,
    Flowchart = 3,
    Tree = 4,
    Network = 5,
    CenterToCenter = 16,
}

impl RouteStyle {
    pub fn from_u8(v: u8) -> Self {
        match v {
            2 => Self::Straight,
            3 => Self::Flowchart,
            4..=15 => Self::Tree,
            16 => Self::CenterToCenter,
            17..=22 => Self::Network,
            _ => Self::RightAngle,
        }
    }
}

/// Connector segment appearance (`LineRouteExt` / `ConLineRouteExt`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum LineRouteExt {
    #[default]
    Straight = 1,
    Curved = 2,
}

impl LineRouteExt {
    pub fn from_u8(v: u8) -> Self {
        match v {
            2 => Self::Curved,
            _ => Self::Straight,
        }
    }
}

/// Routing configuration for a single connector pass.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RouteOptions {
    pub style: RouteStyle,
    pub ext: LineRouteExt,
    pub max_expansions: usize,
    pub clearance_in: f64,
}

impl Default for RouteOptions {
    fn default() -> Self {
        RouteOptions {
            style: RouteStyle::RightAngle,
            ext: LineRouteExt::Straight,
            max_expansions: MAX_ROUTE_EXPANSIONS,
            clearance_in: 0.15,
        }
    }
}

/// Resolved page-space glue endpoint with its preferred outward exit direction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResolvedPort {
    pub pos: (f64, f64),
    /// Unit outward exit direction in page inches (e.g. `(1, 0)` for East).
    pub dir: (f64, f64),
    pub is_dynamic: bool,
}

/// Computes the composed local-to-page affine transform for `shape_id`, walking
/// enclosing `Group` ancestors (cycle-guarded to `MAX_GROUP_DEPTH`).
pub fn shape_page_affine(page: &Page, shape_id: ShapeId) -> Option<Affine2D> {
    let shape = page.shape(shape_id)?;
    let local = shape_to_parent(&shape.xform);
    if page.top_level.contains(&shape_id) {
        return Some(local);
    }
    // Walk parent groups from child upward.
    let mut chain = vec![local];
    let mut cur = shape_id;
    let mut seen = HashSet::new();
    seen.insert(cur);
    for _ in 0..MAX_GROUP_DEPTH {
        let parent = page
            .shapes
            .iter()
            .find(|g| g.kind == ShapeKind::Group && g.children.contains(&cur));
        let Some(p) = parent else { break };
        if !seen.insert(p.id) {
            break;
        }
        chain.push(shape_to_parent(&p.xform));
        cur = p.id;
        if page.top_level.contains(&cur) {
            break;
        }
    }
    let mut acc = IDENTITY;
    for m in chain.into_iter().rev() {
        acc = mul(&acc, &m);
    }
    Some(acc)
}

/// Computes the page-space axis-aligned bounding box `[x0, y0, x1, y1]` of `shape_id`.
pub fn shape_page_aabb(page: &Page, shape_id: ShapeId) -> Option<[f64; 4]> {
    let s = page.shape(shape_id)?;
    let xf = shape_page_affine(page, shape_id)?;
    let aabb = transformed_box_aabb(&xf, s.xform.width, s.xform.height);
    if aabb.iter().all(|v| v.is_finite()) {
        Some(aabb)
    } else {
        None
    }
}

/// Stores manual interior waypoints on a connector so partial edits preserve user bends.
pub fn set_manual_waypoints(shape: &mut Shape, waypoints: &[(f64, f64)]) {
    let valid: Vec<String> = waypoints
        .iter()
        .filter(|(x, y)| x.is_finite() && y.is_finite())
        .take(64)
        .map(|(x, y)| format!("{x:.6},{y:.6}"))
        .collect();
    if valid.is_empty() {
        shape.cells.remove(MANUAL_WAYPOINTS_CELL);
    } else {
        shape.cells.insert(MANUAL_WAYPOINTS_CELL.into(), Cell::str(valid.join(";")));
    }
}

/// Reads any manual interior waypoints attached to `shape`.
pub fn manual_waypoints(shape: &Shape) -> Vec<(f64, f64)> {
    let Some(cell) = shape.cells.get(MANUAL_WAYPOINTS_CELL) else {
        return Vec::new();
    };
    let Some(raw) = cell.val.as_str() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for pair in raw.split(';').take(64) {
        let mut it = pair.split(',');
        if let (Some(xs), Some(ys)) = (it.next(), it.next()) {
            if let (Ok(x), Ok(y)) = (xs.trim().parse::<f64>(), ys.trim().parse::<f64>()) {
                if x.is_finite() && y.is_finite() {
                    out.push((x, y));
                }
            }
        }
    }
    out
}

/// Clears manual interior waypoint overrides on `shape`, returning it to full auto-routing.
pub fn clear_manual_waypoints(shape: &mut Shape) {
    shape.cells.remove(MANUAL_WAYPOINTS_CELL);
}

/// Resolves the page-space endpoint position for a glue connection `conn`.
///
/// For static glue (`ToPart >= 100`), resolves the pinned `ConnectionPoint` in page space
/// (including nested group subshapes). For dynamic glue (`ToPart == 3`), resolves the
/// target center when no opposite reference point is supplied; prefer
/// [`resolve_glue_endpoint`] when routing between two endpoints.
pub fn resolve_connect_point(page: &Page, conn: &Connect) -> Option<(f64, f64)> {
    resolve_glue_endpoint(page, conn, None).map(|p| p.pos)
}

/// Resolves a static (`ToPart >= 100`) or dynamic (`ToPart == 3`) glue connection in page
/// coordinates along with its inferred outward exit direction.
pub fn resolve_glue_endpoint(
    page: &Page,
    conn: &Connect,
    toward: Option<(f64, f64)>,
) -> Option<ResolvedPort> {
    let target = page.shape(conn.to_sheet)?;
    let xf = shape_page_affine(page, conn.to_sheet)?;
    let center = apply(&xf, target.xform.width * 0.5, target.xform.height * 0.5);
    if !center.0.is_finite() || !center.1.is_finite() {
        return None;
    }

    // Static glue: pinned to a specific ConnectionPoint (`ToPart >= 100`).
    if conn.to_part >= TO_PART_CONNECTION_BASE {
        let idx = (conn.to_part - TO_PART_CONNECTION_BASE) as u32;
        let cp = target
            .connection_points
            .iter()
            .find(|p| !p.del && p.ix == Some(idx))
            .or_else(|| target.connection_points.get(idx as usize).filter(|p| !p.del));
        if let Some(cp) = cp {
            let pos = apply(&xf, cp.x, cp.y);
            if !pos.0.is_finite() || !pos.1.is_finite() {
                return None;
            }
            let dir = transform_or_infer_dir(&xf, cp.dir_x, cp.dir_y, center, pos);
            return Some(ResolvedPort { pos, dir, is_dynamic: false });
        }
        return Some(ResolvedPort {
            pos: center,
            dir: infer_dir_toward(center, toward),
            is_dynamic: false,
        });
    }

    // Dynamic glue (`ToPart == 3`, `visWholeShape`): nearest facing perimeter port or box edge.
    if conn.to_part == TO_PART_WHOLE_SHAPE {
        let Some(ref_pt) = toward else {
            return Some(ResolvedPort { pos: center, dir: (1.0, 0.0), is_dynamic: true });
        };
        if !ref_pt.0.is_finite() || !ref_pt.1.is_finite() {
            return Some(ResolvedPort { pos: center, dir: (1.0, 0.0), is_dynamic: true });
        }
        return Some(resolve_dynamic_port(target, &xf, center, ref_pt));
    }

    Some(ResolvedPort {
        pos: center,
        dir: infer_dir_toward(center, toward),
        is_dynamic: false,
    })
}

fn resolve_dynamic_port(target: &Shape, xf: &Affine2D, center: (f64, f64), toward: (f64, f64)) -> ResolvedPort {
    let vx = toward.0 - center.0;
    let vy = toward.1 - center.1;
    let vlen = vx.hypot(vy);
    let u_to = if vlen > 1e-9 { (vx / vlen, vy / vlen) } else { (1.0, 0.0) };

    let active_ports: Vec<_> = target.connection_points.iter().filter(|p| !p.del).collect();
    if !active_ports.is_empty() {
        let mut best: Option<(f64, ResolvedPort)> = None;
        for cp in active_ports {
            let pos = apply(xf, cp.x, cp.y);
            if !pos.0.is_finite() || !pos.1.is_finite() {
                continue;
            }
            let dir = transform_or_infer_dir(xf, cp.dir_x, cp.dir_y, center, pos);
            let dist = (toward.0 - pos.0).hypot(toward.1 - pos.1);
            let align = dir.0 * u_to.0 + dir.1 * u_to.1;
            // Prefer ports that face toward the target and minimize travel distance.
            let score = dist - align * 0.35;
            if best.is_none_or(|(bs, _)| score < bs) {
                best = Some((score, ResolvedPort { pos, dir, is_dynamic: true }));
            }
        }
        if let Some((_, port)) = best {
            return port;
        }
    }

    // No connection points: intersect ray `center -> toward` with shape's local box `(0..w, 0..h)`.
    if let Some(inv) = invert(xf) {
        let local_c = (target.xform.width * 0.5, target.xform.height * 0.5);
        let local_t = apply(&inv, toward.0, toward.1);
        let dx = local_t.0 - local_c.0;
        let dy = local_t.1 - local_c.1;
        let hw = (target.xform.width * 0.5).max(1e-6);
        let hh = (target.xform.height * 0.5).max(1e-6);
        let tx = if dx.abs() > 1e-9 { hw / dx.abs() } else { f64::INFINITY };
        let ty = if dy.abs() > 1e-9 { hh / dy.abs() } else { f64::INFINITY };
        let t = tx.min(ty);
        if t.is_finite() && t > 0.0 {
            let hit_local = (local_c.0 + dx * t, local_c.1 + dy * t);
            let pos = apply(xf, hit_local.0, hit_local.1);
            let local_n = if tx <= ty {
                (dx.signum(), 0.0)
            } else {
                (0.0, dy.signum())
            };
            let dir = transform_or_infer_dir(xf, local_n.0, local_n.1, center, pos);
            return ResolvedPort { pos, dir, is_dynamic: true };
        }
    }

    ResolvedPort {
        pos: center,
        dir: cardinal_snap(u_to.0, u_to.1),
        is_dynamic: true,
    }
}

fn transform_or_infer_dir(
    xf: &Affine2D,
    dir_x: f64,
    dir_y: f64,
    center: (f64, f64),
    pos: (f64, f64),
) -> (f64, f64) {
    let mut dx = xf[0] * dir_x + xf[2] * dir_y;
    let mut dy = xf[1] * dir_x + xf[3] * dir_y;
    let len = dx.hypot(dy);
    if len > 1e-6 && len.is_finite() {
        dx /= len;
        dy /= len;
        return (dx, dy);
    }
    let rx = pos.0 - center.0;
    let ry = pos.1 - center.1;
    let rlen = rx.hypot(ry);
    if rlen > 1e-6 {
        cardinal_snap(rx / rlen, ry / rlen)
    } else {
        (1.0, 0.0)
    }
}

fn infer_dir_toward(origin: (f64, f64), toward: Option<(f64, f64)>) -> (f64, f64) {
    let Some(t) = toward else { return (1.0, 0.0) };
    let dx = t.0 - origin.0;
    let dy = t.1 - origin.1;
    if dx.hypot(dy) < 1e-9 {
        (1.0, 0.0)
    } else {
        cardinal_snap(dx, dy)
    }
}

#[inline]
fn cardinal_snap(dx: f64, dy: f64) -> (f64, f64) {
    if dx.abs() >= dy.abs() {
        (if dx >= 0.0 { 1.0 } else { -1.0 }, 0.0)
    } else {
        (0.0, if dy >= 0.0 { 1.0 } else { -1.0 })
    }
}

#[derive(Debug, Clone)]
struct EndpointPlan {
    start: ResolvedPort,
    end: ResolvedPort,
    begin_sheet: Option<ShapeId>,
    end_sheet: Option<ShapeId>,
}

fn resolve_connector_endpoints(page: &Page, connector_id: ShapeId) -> Option<EndpointPlan> {
    let shape = page.shape(connector_id)?;
    let line = shape.line_1d?;
    let mut begin_conn: Option<&Connect> = None;
    let mut end_conn: Option<&Connect> = None;
    for c in &page.connects {
        if c.from_sheet != connector_id {
            continue;
        }
        if c.from_part == FROM_PART_BEGIN {
            begin_conn = Some(c);
        } else if c.from_part == FROM_PART_END {
            end_conn = Some(c);
        }
    }

    let free_start = (line.begin_x, line.begin_y);
    let free_end = (line.end_x, line.end_y);

    // Self-loop where both ends dynamically glue to the same shape: pick distinct adjacent ports.
    if let (Some(bc), Some(ec)) = (begin_conn, end_conn) {
        if bc.to_sheet == ec.to_sheet && bc.is_dynamic() && ec.is_dynamic() {
            if let (Some(target), Some(xf)) = (page.shape(bc.to_sheet), shape_page_affine(page, bc.to_sheet)) {
                let center = apply(&xf, target.xform.width * 0.5, target.xform.height * 0.5);
                let p_north = resolve_dynamic_port(target, &xf, center, (center.0, center.1 + 10.0));
                let p_east = resolve_dynamic_port(target, &xf, center, (center.0 + 10.0, center.1));
                return Some(EndpointPlan {
                    start: p_north,
                    end: p_east,
                    begin_sheet: Some(bc.to_sheet),
                    end_sheet: Some(ec.to_sheet),
                });
            }
        }
    }

    let raw_start = match begin_conn {
        Some(bc) if bc.is_static() => resolve_glue_endpoint(page, bc, Some(free_end)),
        Some(bc) => {
            let end_ref = end_conn
                .and_then(|ec| resolve_glue_endpoint(page, ec, Some(free_start)).map(|p| p.pos))
                .unwrap_or(free_end);
            resolve_glue_endpoint(page, bc, Some(end_ref))
        }
        None => None,
    };

    let mut start = raw_start.unwrap_or(ResolvedPort {
        pos: free_start,
        dir: infer_dir_toward(free_start, Some(free_end)),
        is_dynamic: false,
    });

    let end = match end_conn {
        Some(ec) => resolve_glue_endpoint(page, ec, Some(start.pos)).unwrap_or(ResolvedPort {
            pos: free_end,
            dir: infer_dir_toward(free_end, Some(start.pos)),
            is_dynamic: false,
        }),
        None => ResolvedPort {
            pos: free_end,
            dir: infer_dir_toward(free_end, Some(start.pos)),
            is_dynamic: false,
        },
    };

    // Refine dynamic start now that `end.pos` is known.
    if let Some(bc) = begin_conn {
        if bc.is_dynamic() {
            if let Some(refined) = resolve_glue_endpoint(page, bc, Some(end.pos)) {
                start = refined;
            }
        }
    }

    if !start.pos.0.is_finite() || !start.pos.1.is_finite() || !end.pos.0.is_finite() || !end.pos.1.is_finite() {
        return None;
    }

    Some(EndpointPlan {
        start,
        end,
        begin_sheet: begin_conn.map(|c| c.to_sheet),
        end_sheet: end_conn.map(|c| c.to_sheet),
    })
}

#[derive(Debug, Clone, Copy)]
struct Obstacle {
    id: ShapeId,
    aabb: [f64; 4],
}

fn collect_page_obstacles(page: &Page) -> Vec<Obstacle> {
    let mut parent_of: HashMap<ShapeId, ShapeId> = HashMap::new();
    for s in &page.shapes {
        if s.kind == ShapeKind::Group {
            for &cid in &s.children {
                parent_of.entry(cid).or_insert(s.id);
            }
        }
    }

    let mut out = Vec::with_capacity(page.shapes.len());
    for s in &page.shapes {
        if s.is_1d || s.kind == ShapeKind::Guide {
            continue;
        }
        if matches!(
            s.structure.kind,
            StructureKind::Container { .. }
                | StructureKind::List { .. }
                | StructureKind::Swimlane { .. }
        ) {
            continue;
        }
        // Skip hidden shapes.
        let (visible, ..) = page.effective_layer_state(&s.layer_members);
        if !visible {
            continue;
        }
        // Skip empty-box groups if they have children (children represent actual obstacles).
        if s.kind == ShapeKind::Group && !s.children.is_empty() {
            continue;
        }
        let xf = if parent_of.is_empty() || !parent_of.contains_key(&s.id) {
            shape_to_parent(&s.xform)
        } else {
            let mut chain = vec![shape_to_parent(&s.xform)];
            let mut cur = s.id;
            let mut seen = HashSet::new();
            seen.insert(cur);
            for _ in 0..MAX_GROUP_DEPTH {
                let Some(&pid) = parent_of.get(&cur) else { break };
                if !seen.insert(pid) {
                    break;
                }
                if let Some(p) = page.shape(pid) {
                    chain.push(shape_to_parent(&p.xform));
                    cur = pid;
                } else {
                    break;
                }
            }
            let mut acc = IDENTITY;
            for m in chain.into_iter().rev() {
                acc = mul(&acc, &m);
            }
            acc
        };
        let aabb = transformed_box_aabb(&xf, s.xform.width, s.xform.height);
        if aabb.iter().all(|v| v.is_finite()) && (aabb[2] - aabb[0]) > 1e-4 && (aabb[3] - aabb[1]) > 1e-4 {
            out.push(Obstacle { id: s.id, aabb });
        }
    }
    out
}

fn related_ids(page: &Page, root: Option<ShapeId>) -> HashSet<ShapeId> {
    let mut set = HashSet::new();
    let Some(id) = root else { return set };
    set.insert(id);
    // Include descendants if `id` is a Group.
    let mut stack = vec![id];
    while let Some(cur) = stack.pop() {
        if set.len() > 256 {
            break;
        }
        if let Some(s) = page.shape(cur) {
            for &c in &s.children {
                if set.insert(c) {
                    stack.push(c);
                }
            }
        }
    }
    // Include ancestors up to MAX_GROUP_DEPTH.
    let mut cur = id;
    for _ in 0..MAX_GROUP_DEPTH {
        if let Some(g) = page
            .shapes
            .iter()
            .find(|g| g.kind == ShapeKind::Group && g.children.contains(&cur))
        {
            if !set.insert(g.id) {
                break;
            }
            cur = g.id;
        } else {
            break;
        }
    }
    set
}

/// Computes a routed polyline (in page inches) for connector `connector_id`.
///
/// Resolves static (`ToPart >= 100`) and dynamic (`ToPart == 3`) glue, honors
/// manual waypoint overrides, handles self-loops (`from_sheet == to_sheet`) and
/// overlapping shapes, and runs spatial-windowed obstacle-avoiding orthogonal A*
/// (`MAX_ROUTE_EXPANSIONS = 4_096`) with deterministic L/Z fallback.
pub fn route_connector(page: &Page, connector_id: ShapeId, opts: &RouteOptions) -> Option<Vec<(f64, f64)>> {
    let obstacles = collect_page_obstacles(page);
    route_connector_with_obstacles(page, connector_id, opts, &obstacles).map(|(pts, _, _)| pts)
}

/// Computes a smooth cubic Bézier path (in page inches) for a connector when
/// `LineRouteExt::Curved` is selected (or returns the routed polyline as `LineTo`
/// steps for `LineRouteExt::Straight`).
pub fn route_connector_steps(page: &Page, connector_id: ShapeId, opts: &RouteOptions) -> Option<Vec<PathStep>> {
    let obstacles = collect_page_obstacles(page);
    let (pts, start_dir, end_dir) = route_connector_with_obstacles(page, connector_id, opts, &obstacles)?;
    let line = page.shape(connector_id)?.line_1d?;
    let ext = if line.route_ext != 0 {
        LineRouteExt::from_u8(line.route_ext)
    } else {
        opts.ext
    };
    Some(match ext {
        LineRouteExt::Curved => polyline_to_cubic_steps(&pts, start_dir, end_dir),
        LineRouteExt::Straight => polyline_to_line_steps(&pts),
    })
}

fn route_connector_with_obstacles(
    page: &Page,
    connector_id: ShapeId,
    opts: &RouteOptions,
    all_obstacles: &[Obstacle],
) -> Option<(Vec<(f64, f64)>, (f64, f64), (f64, f64))> {
    let shape = page.shape(connector_id)?;
    let line = shape.line_1d?;
    let plan = resolve_connector_endpoints(page, connector_id)?;
    let style = if line.route_style != 0 {
        RouteStyle::from_u8(line.route_style)
    } else {
        opts.style
    };
    let clearance = if opts.clearance_in.is_finite() && opts.clearance_in > 1e-4 {
        opts.clearance_in.clamp(0.02, 1.0)
    } else {
        0.15
    };
    let max_exp = opts.max_expansions.clamp(1, MAX_ROUTE_EXPANSIONS);

    // 1. Manual waypoint override: preserve user interior waypoints while re-attaching endpoints.
    let manual = manual_waypoints(shape);
    if !manual.is_empty() {
        let pts = route_with_manual_waypoints(plan.start.pos, plan.end.pos, &manual, style);
        return Some((pts, plan.start.dir, plan.end.dir));
    }

    // 2. Straight / Center-to-Center mode.
    if matches!(style, RouteStyle::Straight | RouteStyle::CenterToCenter) {
        if plan.begin_sheet.is_some() && plan.begin_sheet == plan.end_sheet {
            let pts = route_self_loop(page, plan.begin_sheet.unwrap_or(0), plan.start, plan.end, clearance);
            return Some((pts, plan.start.dir, plan.end.dir));
        }
        return Some((vec![plan.start.pos, plan.end.pos], plan.start.dir, plan.end.dir));
    }

    // 3. Self-loop (`begin_sheet == end_sheet`): explicit external loop around the shape perimeter.
    if let (Some(bs), Some(es)) = (plan.begin_sheet, plan.end_sheet) {
        if bs == es {
            let pts = route_self_loop(page, bs, plan.start, plan.end, clearance);
            return Some((pts, plan.start.dir, plan.end.dir));
        }
    }

    // 4. Overlapping-shape fallback: clean direct/L bridge without failing A*.
    let start_aabb = plan.begin_sheet.and_then(|id| shape_page_aabb(page, id));
    let end_aabb = plan.end_sheet.and_then(|id| shape_page_aabb(page, id));
    if let (Some(sa), Some(ea)) = (start_aabb, end_aabb) {
        if aabbs_overlap_strict(sa, ea) {
            let pts = simple_lz_fallback(plan.start.pos, plan.end.pos, plan.start.dir, plan.end.dir, &[]);
            return Some((pts, plan.start.dir, plan.end.dir));
        }
    }

    // 5. Tree / Hierarchy shared-bus orthogonal style.
    if style == RouteStyle::Tree {
        let pts = route_tree_bus(plan.start, plan.end, clearance);
        return Some((pts, plan.start.dir, plan.end.dir));
    }

    // 6. Spatial-windowed orthogonal A* obstacle-avoiding router.
    let mut excluded = related_ids(page, plan.begin_sheet);
    excluded.extend(related_ids(page, plan.end_sheet));
    excluded.insert(connector_id);

    let pts = route_orthogonal_astar(
        plan.start,
        plan.end,
        start_aabb,
        end_aabb,
        all_obstacles,
        &excluded,
        clearance,
        max_exp,
    );
    Some((pts, plan.start.dir, plan.end.dir))
}

fn route_with_manual_waypoints(
    start: (f64, f64),
    end: (f64, f64),
    waypoints: &[(f64, f64)],
    style: RouteStyle,
) -> Vec<(f64, f64)> {
    if matches!(style, RouteStyle::Straight | RouteStyle::CenterToCenter) {
        let mut pts = Vec::with_capacity(waypoints.len() + 2);
        pts.push(start);
        pts.extend_from_slice(waypoints);
        pts.push(end);
        return simplify_polyline(&pts);
    }
    let mut pts = Vec::with_capacity(waypoints.len() * 2 + 4);
    pts.push(start);
    let mut cur = start;
    for &wp in waypoints {
        if (cur.0 - wp.0).abs() > 1e-5 && (cur.1 - wp.1).abs() > 1e-5 {
            pts.push((wp.0, cur.1));
        }
        pts.push(wp);
        cur = wp;
    }
    if (cur.0 - end.0).abs() > 1e-5 && (cur.1 - end.1).abs() > 1e-5 {
        pts.push((cur.0, end.1));
    }
    pts.push(end);
    simplify_polyline(&pts)
}

fn route_self_loop(
    page: &Page,
    sheet_id: ShapeId,
    start: ResolvedPort,
    end: ResolvedPort,
    clearance: f64,
) -> Vec<(f64, f64)> {
    let margin = clearance.max(0.25);
    let aabb = shape_page_aabb(page, sheet_id).unwrap_or([
        start.pos.0.min(end.pos.0) - 0.5,
        start.pos.1.min(end.pos.1) - 0.5,
        start.pos.0.max(end.pos.0) + 0.5,
        start.pos.1.max(end.pos.1) + 0.5,
    ]);
    let sdir = cardinal_snap(start.dir.0, start.dir.1);
    let edir = cardinal_snap(end.dir.0, end.dir.1);

    let outer_x_min = aabb[0] - margin;
    let outer_y_min = aabb[1] - margin;
    let outer_x_max = aabb[2] + margin;
    let outer_y_max = aabb[3] + margin;

    let push_out = |p: (f64, f64), d: (f64, f64)| -> (f64, f64) {
        if d.0 > 0.5 {
            (outer_x_max.max(p.0 + margin), p.1)
        } else if d.0 < -0.5 {
            (outer_x_min.min(p.0 - margin), p.1)
        } else if d.1 > 0.5 {
            (p.0, outer_y_max.max(p.1 + margin))
        } else {
            (p.0, outer_y_min.min(p.1 - margin))
        }
    };

    let s_out = push_out(start.pos, sdir);
    let e_out = push_out(end.pos, edir);

    // Same port or same side: make a neat U-shaped loop outside that side.
    if (s_out.0 - e_out.0).hypot(s_out.1 - e_out.1) < 1e-4 {
        let loop_w = margin * 1.2;
        if sdir.0.abs() > 0.5 {
            let y_top = (start.pos.1 + loop_w).max(outer_y_max);
            let x_mid = start.pos.0 + sdir.0 * (margin * 0.45);
            return simplify_polyline(&[
                start.pos,
                s_out,
                (s_out.0, y_top),
                (x_mid, y_top),
                (x_mid, end.pos.1),
                end.pos,
            ]);
        } else {
            let x_side = (start.pos.0 + loop_w).max(outer_x_max);
            let y_mid = start.pos.1 + sdir.1 * (margin * 0.45);
            return simplify_polyline(&[
                start.pos,
                s_out,
                (x_side, s_out.1),
                (x_side, y_mid),
                (end.pos.0, y_mid),
                end.pos,
            ]);
        }
    }

    // Opposite sides (e.g. North & South or East & West): route around the nearest side outside AABB.
    if (sdir.0 + edir.0).abs() < 1e-3 && (sdir.1 + edir.1).abs() < 1e-3 {
        if sdir.1.abs() > 0.5 {
            let side_x = if (start.pos.0 - outer_x_max).abs() <= (start.pos.0 - outer_x_min).abs() {
                outer_x_max
            } else {
                outer_x_min
            };
            return simplify_polyline(&[
                start.pos,
                s_out,
                (side_x, s_out.1),
                (side_x, e_out.1),
                e_out,
                end.pos,
            ]);
        } else {
            let side_y = if (start.pos.1 - outer_y_max).abs() <= (start.pos.1 - outer_y_min).abs() {
                outer_y_max
            } else {
                outer_y_min
            };
            return simplify_polyline(&[
                start.pos,
                s_out,
                (s_out.0, side_y),
                (e_out.0, side_y),
                e_out,
                end.pos,
            ]);
        }
    }

    // Adjacent sides (e.g. North & East): single exterior corner connects `s_out` to `e_out`!
    let corner = if sdir.1.abs() > 0.5 {
        (e_out.0, s_out.1)
    } else {
        (s_out.0, e_out.1)
    };
    simplify_polyline(&[start.pos, s_out, corner, e_out, end.pos])
}

fn route_tree_bus(start: ResolvedPort, end: ResolvedPort, clearance: f64) -> Vec<(f64, f64)> {
    let sdir = cardinal_snap(start.dir.0, start.dir.1);
    if sdir.1.abs() > 0.5 {
        let my = if (end.pos.1 - start.pos.1) * sdir.1 > clearance {
            (start.pos.1 + end.pos.1) * 0.5
        } else {
            start.pos.1 + sdir.1 * clearance
        };
        simplify_polyline(&[start.pos, (start.pos.0, my), (end.pos.0, my), end.pos])
    } else {
        let mx = if (end.pos.0 - start.pos.0) * sdir.0 > clearance {
            (start.pos.0 + end.pos.0) * 0.5
        } else {
            start.pos.0 + sdir.0 * clearance
        };
        simplify_polyline(&[start.pos, (mx, start.pos.1), (mx, end.pos.1), end.pos])
    }
}

#[allow(clippy::too_many_arguments)]
fn route_orthogonal_astar(
    start: ResolvedPort,
    end: ResolvedPort,
    start_aabb: Option<[f64; 4]>,
    end_aabb: Option<[f64; 4]>,
    all_obstacles: &[Obstacle],
    excluded: &HashSet<ShapeId>,
    clearance: f64,
    max_expansions: usize,
) -> Vec<(f64, f64)> {
    let sdir = cardinal_snap(start.dir.0, start.dir.1);
    let edir = cardinal_snap(end.dir.0, end.dir.1);

    let stub_point = |p: (f64, f64), d: (f64, f64), own: Option<[f64; 4]>| -> (f64, f64) {
        let base = (p.0 + d.0 * clearance, p.1 + d.1 * clearance);
        let Some(b) = own else { return base };
        if d.0 > 0.5 {
            (base.0.max(b[2] + clearance), base.1)
        } else if d.0 < -0.5 {
            (base.0.min(b[0] - clearance), base.1)
        } else if d.1 > 0.5 {
            (base.0, base.1.max(b[3] + clearance))
        } else {
            (base.0, base.1.min(b[1] - clearance))
        }
    };

    let s_stub = stub_point(start.pos, sdir, start_aabb);
    let e_stub = stub_point(end.pos, edir, end_aabb);

    // Spatial window around endpoints + stubs.
    let dist = (end.pos.0 - start.pos.0).hypot(end.pos.1 - start.pos.1);
    let pad = (dist * 0.55).max(2.0).min(12.0);
    let mut win = [
        start.pos.0.min(end.pos.0).min(s_stub.0).min(e_stub.0) - pad,
        start.pos.1.min(end.pos.1).min(s_stub.1).min(e_stub.1) - pad,
        start.pos.0.max(end.pos.0).max(s_stub.0).max(e_stub.0) + pad,
        start.pos.1.max(end.pos.1).max(s_stub.1).max(e_stub.1) + pad,
    ];

    let mid_x = (start.pos.0 + end.pos.0) * 0.5;
    let mid_y = (start.pos.1 + end.pos.1) * 0.5;
    let mut windowed: Vec<(f64, [f64; 4])> = Vec::new();
    for obs in all_obstacles {
        if excluded.contains(&obs.id) {
            continue;
        }
        if aabbs_overlap(obs.aabb, win) {
            let cx = (obs.aabb[0] + obs.aabb[2]) * 0.5;
            let cy = (obs.aabb[1] + obs.aabb[3]) * 0.5;
            let d = (cx - mid_x).hypot(cy - mid_y);
            windowed.push((d, obs.aabb));
        }
    }
    if windowed.len() > MAX_WINDOW_OBSTACLES {
        windowed.sort_by(|a, b| a.0.total_cmp(&b.0));
        windowed.truncate(MAX_WINDOW_OBSTACLES);
    }

    // Build blocker list: windowed obstacles (strict) + slightly inset start/end boxes
    // so routes never cut back through their own source or target shape interior.
    let mut blockers: Vec<[f64; 4]> = Vec::with_capacity(windowed.len() + 2);
    for (_, b) in &windowed {
        blockers.push(*b);
        win[0] = win[0].min(b[0] - clearance * 2.0);
        win[1] = win[1].min(b[1] - clearance * 2.0);
        win[2] = win[2].max(b[2] + clearance * 2.0);
        win[3] = win[3].max(b[3] + clearance * 2.0);
    }
    let inset = 2e-3;
    for own in [start_aabb, end_aabb].into_iter().flatten() {
        if own[2] - own[0] > 4.0 * inset && own[3] - own[1] > 4.0 * inset {
            blockers.push([own[0] + inset, own[1] + inset, own[2] - inset, own[3] - inset]);
        }
    }

    // Fast path: if direct 1-segment or clean 2/3-segment Z-route between stubs is completely
    // unobstructed and respects port exit directions, take it immediately without full grid build!
    if let Some(fast) = try_fast_orthogonal(start.pos, s_stub, sdir, end.pos, e_stub, edir, &blockers, clearance) {
        return fast;
    }

    // Construct Hanan / visibility grid coordinates.
    let mut xs = Vec::with_capacity(blockers.len() * 2 + 12);
    let mut ys = Vec::with_capacity(blockers.len() * 2 + 12);

    let mut min_x = s_stub.0.min(e_stub.0).min(start.pos.0).min(end.pos.0);
    let mut max_x = s_stub.0.max(e_stub.0).max(start.pos.0).max(end.pos.0);
    let mut min_y = s_stub.1.min(e_stub.1).min(start.pos.1).min(end.pos.1);
    let mut max_y = s_stub.1.max(e_stub.1).max(start.pos.1).max(end.pos.1);

    xs.extend([start.pos.0, s_stub.0, end.pos.0, e_stub.0, (s_stub.0 + e_stub.0) * 0.5]);
    ys.extend([start.pos.1, s_stub.1, end.pos.1, e_stub.1, (s_stub.1 + e_stub.1) * 0.5]);

    for &b in &blockers {
        let bx0 = b[0] - clearance;
        let bx1 = b[2] + clearance;
        let by0 = b[1] - clearance;
        let by1 = b[3] + clearance;
        min_x = min_x.min(bx0);
        max_x = max_x.max(bx1);
        min_y = min_y.min(by0);
        max_y = max_y.max(by1);
        xs.push(bx0);
        xs.push(bx1);
        ys.push(by0);
        ys.push(by1);
    }
    xs.push(min_x - clearance);
    xs.push(max_x + clearance);
    ys.push(min_y - clearance);
    ys.push(max_y + clearance);

    let xs = dedup_and_bound_coords(xs, &[s_stub.0, e_stub.0], MAX_ROUTE_GRID.min(128));
    let ys = dedup_and_bound_coords(ys, &[s_stub.1, e_stub.1], MAX_ROUTE_GRID.min(128));
    let nx = xs.len();
    let ny = ys.len();
    if nx < 2 || ny < 2 {
        return simple_lz_fallback(start.pos, end.pos, sdir, edir, &blockers);
    }

    let s_ix = nearest_coord_idx(&xs, s_stub.0);
    let s_iy = nearest_coord_idx(&ys, s_stub.1);
    let g_ix = nearest_coord_idx(&xs, e_stub.0);
    let g_iy = nearest_coord_idx(&ys, e_stub.1);

    if s_ix == g_ix && s_iy == g_iy {
        return simplify_polyline(&[start.pos, (xs[s_ix], ys[s_iy]), end.pos]);
    }

    // Flat state-space A*: state = (iy * nx + ix) * 4 + dir (0=E, 1=W, 2=N, 3=S).
    let state_count = nx * ny * 4;
    let mut g_score = vec![f64::INFINITY; state_count];
    let mut parent = vec![u32::MAX; state_count];
    let mut heap: BinaryHeap<AStarNode> = BinaryHeap::new();

    let goal_x = xs[g_ix];
    let goal_y = ys[g_iy];
    let start_dir_idx = dir_to_idx(sdir);
    let goal_entry_dir_idx = dir_to_idx((-edir.0, -edir.1));

    // Seed initial state from `s_stub` with small penalty for non-preferred initial directions.
    for d in 0..4usize {
        // Don't immediately reverse back into the source shape.
        if d == opposite_dir(start_dir_idx) {
            continue;
        }
        let init_g = if d == start_dir_idx { 0.0 } else { BEND_PENALTY_IN * 0.5 };
        let st = ((s_iy * nx + s_ix) * 4 + d) as u32;
        g_score[st as usize] = init_g;
        let h = manhattan_h(xs[s_ix], ys[s_iy], goal_x, goal_y);
        heap.push(AStarNode { f: init_g + h, g: init_g, state: st });
    }

    let mut expansions = 0usize;
    let mut best_goal: Option<(f64, u32)> = None;

    const DIRS: [(isize, isize); 4] = [(1, 0), (-1, 0), (0, 1), (0, -1)];

    while let Some(node) = heap.pop() {
        let st = node.state as usize;
        if node.g > g_score[st] + 1e-9 {
            continue;
        }
        let dir = st & 3;
        let cell = st >> 2;
        let ix = cell % nx;
        let iy = cell / nx;

        if ix == g_ix && iy == g_iy {
            let end_pen = if dir == goal_entry_dir_idx { 0.0 } else { BEND_PENALTY_IN * 0.5 };
            let total = node.g + end_pen;
            if best_goal.is_none_or(|(bg, _)| total < bg) {
                best_goal = Some((total, node.state));
            }
            break;
        }

        expansions += 1;
        if expansions >= max_expansions {
            break;
        }

        let x0 = xs[ix];
        let y0 = ys[iy];

        for ndir in 0..4usize {
            if ndir == opposite_dir(dir) {
                continue;
            }
            let nix_i = ix as isize + DIRS[ndir].0;
            let niy_i = iy as isize + DIRS[ndir].1;
            if nix_i < 0 || nix_i >= nx as isize || niy_i < 0 || niy_i >= ny as isize {
                continue;
            }
            let nix = nix_i as usize;
            let niy = niy_i as usize;
            let x1 = xs[nix];
            let y1 = ys[niy];

            if segment_hits_any_blocker((x0, y0), (x1, y1), &blockers) {
                continue;
            }

            let step_len = (x1 - x0).abs() + (y1 - y0).abs();
            let bend = if ndir != dir { BEND_PENALTY_IN } else { 0.0 };
            let prox = if segment_near_any_blocker((x0, y0), (x1, y1), &blockers, clearance * 0.45) {
                PROXIMITY_PENALTY_IN
            } else {
                0.0
            };
            let ng = node.g + step_len + bend + prox;
            let nst = (niy * nx + nix) * 4 + ndir;
            if ng + 1e-9 < g_score[nst] {
                g_score[nst] = ng;
                parent[nst] = node.state;
                let h = manhattan_h(x1, y1, goal_x, goal_y);
                heap.push(AStarNode { f: ng + h, g: ng, state: nst as u32 });
            }
        }
    }

    if let Some((_, goal_state)) = best_goal {
        let mut rev = Vec::new();
        let mut cur = goal_state;
        let mut guard = 0usize;
        while cur != u32::MAX && guard < state_count {
            guard += 1;
            let cell = (cur as usize) >> 2;
            let ix = cell % nx;
            let iy = cell / nx;
            rev.push((xs[ix], ys[iy]));
            cur = parent[cur as usize];
        }
        rev.reverse();

        let mut pts = Vec::with_capacity(rev.len() + 2);
        pts.push(start.pos);
        pts.extend(rev);
        pts.push(end.pos);
        return simplify_polyline(&pts);
    }

    // Deterministic L/Z fallback if `max_expansions` was reached or endpoints are boxed in.
    simple_lz_fallback(start.pos, end.pos, sdir, edir, &blockers)
}

#[allow(clippy::too_many_arguments)]
fn try_fast_orthogonal(
    start: (f64, f64),
    s_stub: (f64, f64),
    sdir: (f64, f64),
    end: (f64, f64),
    e_stub: (f64, f64),
    edir: (f64, f64),
    blockers: &[[f64; 4]],
    clearance: f64,
) -> Option<Vec<(f64, f64)>> {
    let mut candidates: Vec<Vec<(f64, f64)>> = Vec::with_capacity(4);
    let s_horiz = sdir.0.abs() > 0.5;
    let e_horiz = edir.0.abs() > 0.5;

    // 1. Direct collinear shot if aligned and facing each other.
    if s_horiz && e_horiz && (start.1 - end.1).abs() < 1e-4 && (end.0 - start.0) * sdir.0 > 0.0 && (start.0 - end.0) * edir.0 > 0.0 {
        candidates.push(vec![start, end]);
    } else if !s_horiz && !e_horiz && (start.0 - end.0).abs() < 1e-4 && (end.1 - start.1) * sdir.1 > 0.0 && (start.1 - end.1) * edir.1 > 0.0 {
        candidates.push(vec![start, end]);
    }

    // 2. Clean 1-bend L-shape when ports are perpendicular and facing each other.
    if s_horiz && !e_horiz && (end.0 - start.0) * sdir.0 >= clearance * 0.5 && (start.1 - end.1) * edir.1 >= clearance * 0.5 {
        candidates.push(vec![start, (end.0, start.1), end]);
    } else if !s_horiz && e_horiz && (end.1 - start.1) * sdir.1 >= clearance * 0.5 && (start.0 - end.0) * edir.0 >= clearance * 0.5 {
        candidates.push(vec![start, (start.0, end.1), end]);
    }

    // 3. Clean 2-bend Z-shape when ports are parallel and facing each other.
    if s_horiz && e_horiz && (end.0 - start.0) * sdir.0 >= clearance && (start.0 - end.0) * edir.0 >= clearance {
        let mx = (s_stub.0 + e_stub.0) * 0.5;
        candidates.push(vec![start, (mx, start.1), (mx, end.1), end]);
    } else if !s_horiz && !e_horiz && (end.1 - start.1) * sdir.1 >= clearance && (start.1 - end.1) * edir.1 >= clearance {
        let my = (s_stub.1 + e_stub.1) * 0.5;
        candidates.push(vec![start, (start.0, my), (end.0, my), end]);
    }

    for cand in candidates {
        let simp = simplify_polyline(&cand);
        let clear = simp
            .windows(2)
            .all(|w| !segment_hits_any_blocker(w[0], w[1], blockers));
        if clear {
            return Some(simp);
        }
    }
    None
}

fn simple_lz_fallback(
    start: (f64, f64),
    end: (f64, f64),
    sdir: (f64, f64),
    _edir: (f64, f64),
    blockers: &[[f64; 4]],
) -> Vec<(f64, f64)> {
    if (start.0 - end.0).abs() < 1e-6 || (start.1 - end.1).abs() < 1e-6 {
        return vec![start, end];
    }
    let mx = (start.0 + end.0) * 0.5;
    let my = (start.1 + end.1) * 0.5;
    let cands = [
        vec![start, (mx, start.1), (mx, end.1), end],
        vec![start, (start.0, my), (end.0, my), end],
        vec![start, (end.0, start.1), end],
        vec![start, (start.0, end.1), end],
    ];
    let prefer_horiz = if sdir.0.abs() > 0.5 {
        true
    } else if sdir.1.abs() > 0.5 {
        false
    } else {
        (end.0 - start.0).abs() >= (end.1 - start.1).abs()
    };
    let order = if prefer_horiz { [0, 2, 1, 3] } else { [1, 3, 0, 2] };
    let mut best = (usize::MAX, &cands[order[0]]);
    for &idx in &order {
        let hits = cands[idx]
            .windows(2)
            .filter(|w| segment_hits_any_blocker(w[0], w[1], blockers))
            .count();
        if hits < best.0 {
            best = (hits, &cands[idx]);
        }
    }
    simplify_polyline(best.1)
}

#[derive(Debug, Clone, Copy)]
struct AStarNode {
    f: f64,
    g: f64,
    state: u32,
}

impl PartialEq for AStarNode {
    fn eq(&self, other: &Self) -> bool {
        self.f.to_bits() == other.f.to_bits() && self.state == other.state
    }
}
impl Eq for AStarNode {}
impl PartialOrd for AStarNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for AStarNode {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap: reverse ordering on `f`, deterministic tie-break on `state`.
        other
            .f
            .total_cmp(&self.f)
            .then_with(|| other.state.cmp(&self.state))
    }
}

#[inline]
fn manhattan_h(x: f64, y: f64, gx: f64, gy: f64) -> f64 {
    let dx = (gx - x).abs();
    let dy = (gy - y).abs();
    let bend = if dx > 1e-5 && dy > 1e-5 { BEND_PENALTY_IN } else { 0.0 };
    dx + dy + bend
}

#[inline]
fn dir_to_idx(d: (f64, f64)) -> usize {
    if d.0 > 0.5 {
        0 // East
    } else if d.0 < -0.5 {
        1 // West
    } else if d.1 > 0.5 {
        2 // North
    } else {
        3 // South
    }
}

#[inline]
fn opposite_dir(d: usize) -> usize {
    match d {
        0 => 1,
        1 => 0,
        2 => 3,
        _ => 2,
    }
}

#[inline]
fn aabbs_overlap(a: [f64; 4], b: [f64; 4]) -> bool {
    a[0] <= b[2] && a[2] >= b[0] && a[1] <= b[3] && a[3] >= b[1]
}

#[inline]
fn aabbs_overlap_strict(a: [f64; 4], b: [f64; 4]) -> bool {
    let eps = 1e-4;
    a[0] < b[2] - eps && a[2] > b[0] + eps && a[1] < b[3] - eps && a[3] > b[1] + eps
}

fn segment_hits_any_blocker(p0: (f64, f64), p1: (f64, f64), blockers: &[[f64; 4]]) -> bool {
    let eps = 1e-5;
    let x_lo = p0.0.min(p1.0);
    let x_hi = p0.0.max(p1.0);
    let y_lo = p0.1.min(p1.1);
    let y_hi = p0.1.max(p1.1);
    for b in blockers {
        if x_hi <= b[0] + eps || x_lo >= b[2] - eps || y_hi <= b[1] + eps || y_lo >= b[3] - eps {
            continue;
        }
        return true;
    }
    false
}

fn segment_near_any_blocker(p0: (f64, f64), p1: (f64, f64), blockers: &[[f64; 4]], pad: f64) -> bool {
    let x_lo = p0.0.min(p1.0);
    let x_hi = p0.0.max(p1.0);
    let y_lo = p0.1.min(p1.1);
    let y_hi = p0.1.max(p1.1);
    for b in blockers {
        if x_hi <= b[0] - pad || x_lo >= b[2] + pad || y_hi <= b[1] - pad || y_lo >= b[3] + pad {
            continue;
        }
        return true;
    }
    false
}

fn dedup_and_bound_coords(mut vals: Vec<f64>, mandatory: &[f64], limit: usize) -> Vec<f64> {
    vals.retain(|v| v.is_finite());
    vals.sort_by(|a, b| a.total_cmp(b));
    let mut dedup: Vec<f64> = Vec::with_capacity(vals.len());
    for v in vals {
        if dedup.last().is_none_or(|&prev| (v - prev).abs() > 1e-4) {
            dedup.push(v);
        }
    }
    if dedup.len() <= limit {
        return dedup;
    }
    // Evenly decimate while always preserving mandatory coordinates.
    let mut keep = Vec::with_capacity(limit);
    let step = (dedup.len() as f64) / (limit.saturating_sub(mandatory.len()).max(2) as f64);
    let mut pos = 0.0;
    while (pos as usize) < dedup.len() && keep.len() + mandatory.len() < limit {
        keep.push(dedup[pos as usize]);
        pos += step;
    }
    for &m in mandatory {
        if m.is_finite() {
            keep.push(m);
        }
    }
    keep.sort_by(|a, b| a.total_cmp(b));
    let mut out: Vec<f64> = Vec::with_capacity(keep.len());
    for v in keep {
        if out.last().is_none_or(|&prev| (v - prev).abs() > 1e-4) {
            out.push(v);
        }
    }
    out
}

fn nearest_coord_idx(sorted: &[f64], target: f64) -> usize {
    match sorted.binary_search_by(|v| v.total_cmp(&target)) {
        Ok(i) => i,
        Err(0) => 0,
        Err(i) if i >= sorted.len() => sorted.len() - 1,
        Err(i) => {
            if (sorted[i] - target).abs() < (sorted[i - 1] - target).abs() {
                i
            } else {
                i - 1
            }
        }
    }
}

/// Removes duplicate vertices and merges collinear consecutive segments.
pub fn simplify_polyline(pts: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let mut dedup: Vec<(f64, f64)> = Vec::with_capacity(pts.len());
    for &(x, y) in pts {
        if !x.is_finite() || !y.is_finite() {
            continue;
        }
        if dedup.last().is_none_or(|&(px, py)| (x - px).hypot(y - py) > 1e-5) {
            dedup.push((x, y));
        }
    }
    if dedup.len() <= 2 {
        return dedup;
    }
    let mut out: Vec<(f64, f64)> = Vec::with_capacity(dedup.len());
    out.push(dedup[0]);
    for i in 1..dedup.len() - 1 {
        let a = *out.last().unwrap_or(&dedup[0]);
        let b = dedup[i];
        let c = dedup[i + 1];
        let cross = (b.0 - a.0) * (c.1 - b.1) - (b.1 - a.1) * (c.0 - b.0);
        let dot = (b.0 - a.0) * (c.0 - b.0) + (b.1 - a.1) * (c.1 - b.1);
        // Drop collinear middle vertex when continuing forward along same line.
        if cross.abs() < 1e-7 && dot >= 0.0 {
            continue;
        }
        out.push(b);
    }
    if let Some(&last) = dedup.last() {
        out.push(last);
    }
    out
}

fn polyline_to_line_steps(pts: &[(f64, f64)]) -> Vec<PathStep> {
    if pts.len() < 2 {
        return Vec::new();
    }
    let mut steps = Vec::with_capacity(pts.len());
    steps.push(PathStep::MoveTo(pts[0].0, pts[0].1));
    for &(x, y) in &pts[1..] {
        steps.push(PathStep::LineTo(x, y));
    }
    steps
}

/// Converts a routed control polyline into a smooth C1 cubic Bézier spline
/// (`LineRouteExt::Curved`).
///
/// - For 2-point segments, emits a tangent-matched S/C cubic using `(start_dir, end_dir)`.
/// - For >= 3-point polylines, emits midpoint-interpolated quadratic-elevated cubics
///   that remain strictly inside the convex hull of the obstacle-free polyline.
pub fn polyline_to_cubic_steps(
    pts: &[(f64, f64)],
    start_dir: (f64, f64),
    end_dir: (f64, f64),
) -> Vec<PathStep> {
    if pts.len() < 2 {
        return Vec::new();
    }
    if pts.len() == 2 {
        let p0 = pts[0];
        let p3 = pts[1];
        let dist = (p3.0 - p0.0).hypot(p3.1 - p0.1);
        let h = (dist * 0.35).clamp(0.1, 1.5);
        let sd = normalize_or(start_dir, (p3.0 - p0.0, p3.1 - p0.1));
        let ed = normalize_or(end_dir, (p0.0 - p3.0, p0.1 - p3.1));
        let c1 = (p0.0 + sd.0 * h, p0.1 + sd.1 * h);
        let c2 = (p3.0 + ed.0 * h, p3.1 + ed.1 * h);
        return vec![
            PathStep::MoveTo(p0.0, p0.1),
            PathStep::CubicTo(c1.0, c1.1, c2.0, c2.1, p3.0, p3.1),
        ];
    }

    // Midpoint-interpolated C1 piecewise cubic Bézier (convex-hull preserving).
    let mut steps = Vec::with_capacity(pts.len());
    steps.push(PathStep::MoveTo(pts[0].0, pts[0].1));
    let mut prev = pts[0];
    let n = pts.len();
    for i in 1..(n - 1) {
        let ctrl = pts[i];
        let next = if i + 1 == n - 1 {
            pts[n - 1]
        } else {
            ((ctrl.0 + pts[i + 1].0) * 0.5, (ctrl.1 + pts[i + 1].1) * 0.5)
        };
        let c1 = (
            prev.0 + (2.0 / 3.0) * (ctrl.0 - prev.0),
            prev.1 + (2.0 / 3.0) * (ctrl.1 - prev.1),
        );
        let c2 = (
            next.0 + (2.0 / 3.0) * (ctrl.0 - next.0),
            next.1 + (2.0 / 3.0) * (ctrl.1 - next.1),
        );
        steps.push(PathStep::CubicTo(c1.0, c1.1, c2.0, c2.1, next.0, next.1));
        prev = next;
    }
    steps
}

fn normalize_or(v: (f64, f64), fallback: (f64, f64)) -> (f64, f64) {
    let l = v.0.hypot(v.1);
    if l > 1e-6 && l.is_finite() {
        return (v.0 / l, v.1 / l);
    }
    let fl = fallback.0.hypot(fallback.1);
    if fl > 1e-6 && fl.is_finite() {
        (fallback.0 / fl, fallback.1 / fl)
    } else {
        (1.0, 0.0)
    }
}

/// Nudges overlapping interior orthogonal trunk segments apart from `placed_trunks`
/// while preserving glued endpoints and avoiding obstacles.
fn nudge_parallel_segments(
    pts: &mut Vec<(f64, f64)>,
    placed_trunks: &mut Vec<((f64, f64), (f64, f64))>,
    blockers: &[[f64; 4]],
) {
    if pts.len() < 4 {
        // Only endpoints or single L-corner (no free interior trunk to shift).
        for w in pts.windows(2) {
            placed_trunks.push((w[0], w[1]));
        }
        return;
    }

    let n = pts.len();
    for i in 1..(n - 2) {
        let a = pts[i];
        let b = pts[i + 1];
        let is_horiz = (a.1 - b.1).abs() < 1e-4 && (a.0 - b.0).abs() > 1e-3;
        let is_vert = (a.0 - b.0).abs() < 1e-4 && (a.1 - b.1).abs() > 1e-3;

        if is_horiz {
            let y0 = a.1;
            let x_lo = a.0.min(b.0);
            let x_hi = a.0.max(b.0);
            if overlaps_any_horiz(y0, x_lo, x_hi, placed_trunks) {
                for step in 1..=6 {
                    let delta = PARALLEL_NUDGE_IN * (step as f64);
                    let mut chosen = None;
                    for sign in [1.0, -1.0] {
                        let ny = y0 + sign * delta;
                        let new_a = (a.0, ny);
                        let new_b = (b.0, ny);
                        if !overlaps_any_horiz(ny, x_lo, x_hi, placed_trunks)
                            && !segment_hits_any_blocker(new_a, new_b, blockers)
                            && !segment_hits_any_blocker(pts[i - 1], new_a, blockers)
                            && !segment_hits_any_blocker(new_b, pts[i + 2], blockers)
                        {
                            chosen = Some(ny);
                            break;
                        }
                    }
                    if let Some(ny) = chosen {
                        pts[i].1 = ny;
                        pts[i + 1].1 = ny;
                        break;
                    }
                }
            }
        } else if is_vert {
            let x0 = a.0;
            let y_lo = a.1.min(b.1);
            let y_hi = a.1.max(b.1);
            if overlaps_any_vert(x0, y_lo, y_hi, placed_trunks) {
                for step in 1..=6 {
                    let delta = PARALLEL_NUDGE_IN * (step as f64);
                    let mut chosen = None;
                    for sign in [1.0, -1.0] {
                        let nx = x0 + sign * delta;
                        let new_a = (nx, a.1);
                        let new_b = (nx, b.1);
                        if !overlaps_any_vert(nx, y_lo, y_hi, placed_trunks)
                            && !segment_hits_any_blocker(new_a, new_b, blockers)
                            && !segment_hits_any_blocker(pts[i - 1], new_a, blockers)
                            && !segment_hits_any_blocker(new_b, pts[i + 2], blockers)
                        {
                            chosen = Some(nx);
                            break;
                        }
                    }
                    if let Some(nx) = chosen {
                        pts[i].0 = nx;
                        pts[i + 1].0 = nx;
                        break;
                    }
                }
            }
        }
    }

    for w in pts.windows(2) {
        placed_trunks.push((w[0], w[1]));
    }
}

fn overlaps_any_horiz(y: f64, x_lo: f64, x_hi: f64, trunks: &[((f64, f64), (f64, f64))]) -> bool {
    let tol = PARALLEL_NUDGE_IN * 0.5;
    for &(p0, p1) in trunks {
        if (p0.1 - p1.1).abs() < 1e-4 && (p0.1 - y).abs() < tol {
            let t_lo = p0.0.min(p1.0);
            let t_hi = p0.0.max(p1.0);
            if x_hi > t_lo + 1e-4 && x_lo < t_hi - 1e-4 {
                return true;
            }
        }
    }
    false
}

fn overlaps_any_vert(x: f64, y_lo: f64, y_hi: f64, trunks: &[((f64, f64), (f64, f64))]) -> bool {
    let tol = PARALLEL_NUDGE_IN * 0.5;
    for &(p0, p1) in trunks {
        if (p0.0 - p1.0).abs() < 1e-4 && (p0.0 - x).abs() < tol {
            let t_lo = p0.1.min(p1.1);
            let t_hi = p0.1.max(p1.1);
            if y_hi > t_lo + 1e-4 && y_lo < t_hi - 1e-4 {
                return true;
            }
        }
    }
    false
}

/// Live rerouting of connectors glued to or intersecting `moved_ids` (capped at
/// `MAX_REROUTES_PER_FRAME`), writing updated `Line1D` endpoints and `GeomSection`
/// geometry (orthogonal polylines or smooth cubics) in place.
///
/// Applies parallel-segment nudge separation across routed trunks.
/// Returns the number of connectors rerouted.
pub fn reroute_connected(page: &mut Page, moved_ids: &[ShapeId]) -> usize {
    if moved_ids.is_empty() {
        return 0;
    }
    let moved_set: HashSet<ShapeId> = moved_ids.iter().copied().collect();
    let clearance = (page.routing.avenue_size_x.min(page.routing.avenue_size_y) * 0.4)
        .clamp(0.08, 0.35);

    // 1. Collect moved shape AABBs (expanded by clearance) so we also reroute unrelated
    //    connectors whose current bounding box intersects a moved obstacle.
    let moved_aabbs: Vec<[f64; 4]> = moved_ids
        .iter()
        .filter_map(|&id| {
            let b = shape_page_aabb(page, id)?;
            Some([b[0] - clearance, b[1] - clearance, b[2] + clearance, b[3] + clearance])
        })
        .collect();

    let mut affected: Vec<ShapeId> = page
        .connects
        .iter()
        .filter(|c| moved_set.contains(&c.to_sheet) || moved_set.contains(&c.from_sheet))
        .map(|c| c.from_sheet)
        .collect();

    // Also include any moved connectors themselves, and connectors intersecting moved obstacles.
    for s in &page.shapes {
        if !s.is_1d || s.line_1d.is_none() {
            continue;
        }
        if moved_set.contains(&s.id) {
            affected.push(s.id);
            continue;
        }
        if !moved_aabbs.is_empty() {
            if let Some(cb) = connector_current_aabb(s) {
                if moved_aabbs.iter().any(|&mb| aabbs_overlap(cb, mb)) {
                    affected.push(s.id);
                }
            }
        }
    }

    affected.sort_unstable();
    affected.dedup();
    affected.truncate(MAX_REROUTES_PER_FRAME);

    reroute_connector_batch(page, &affected)
}

/// Reroutes an explicit slice of connector IDs in a single obstacle-index pass without
/// `MAX_REROUTES_PER_FRAME` truncation (used by offline layout operations).
pub(crate) fn reroute_connector_batch(page: &mut Page, affected: &[ShapeId]) -> usize {
    if affected.is_empty() {
        return 0;
    }

    let clearance = (page.routing.avenue_size_x.min(page.routing.avenue_size_y) * 0.4)
        .clamp(0.08, 0.35);
    let opts = RouteOptions {
        style: RouteStyle::from_u8(page.routing.route_style),
        ext: LineRouteExt::from_u8(page.routing.route_ext),
        max_expansions: MAX_ROUTE_EXPANSIONS,
        clearance_in: clearance,
    };

    // Build obstacle index ONCE for the entire batch for < 8 ms live drag performance!
    let obstacles = collect_page_obstacles(page);
    let blocker_aabbs: Vec<[f64; 4]> = obstacles.iter().map(|o| o.aabb).collect();

    // Seed placed trunks from unaffected connectors so newly routed connectors separate from them too.
    let affected_set: HashSet<ShapeId> = affected.iter().copied().collect();
    let mut placed_trunks: Vec<((f64, f64), (f64, f64))> = Vec::new();
    for s in &page.shapes {
        if s.is_1d && !affected_set.contains(&s.id) {
            if let Some(poly) = extract_connector_page_polyline(s) {
                for w in poly.windows(2) {
                    placed_trunks.push((w[0], w[1]));
                }
            }
        }
    }

    // Route all affected connectors first against the immutable snapshot of `page`, then write back.
    let mut planned: Vec<(ShapeId, Vec<(f64, f64)>, (f64, f64), (f64, f64), LineRouteExt)> =
        Vec::with_capacity(affected.len());
    for &cid in affected {
        let Some(s) = page.shape(cid) else { continue };
        let Some(l) = s.line_1d else { continue };
        if !s.is_1d {
            continue;
        }
        let Some((mut pts, sdir, edir)) = route_connector_with_obstacles(page, cid, &opts, &obstacles) else {
            continue;
        };
        if pts.len() < 2 {
            continue;
        }
        let style = if l.route_style != 0 {
            RouteStyle::from_u8(l.route_style)
        } else {
            opts.style
        };
        let ext = if l.route_ext != 0 {
            LineRouteExt::from_u8(l.route_ext)
        } else {
            opts.ext
        };
        if !matches!(style, RouteStyle::Straight | RouteStyle::CenterToCenter) && manual_waypoints(s).is_empty() {
            nudge_parallel_segments(&mut pts, &mut placed_trunks, &blocker_aabbs);
            pts = simplify_polyline(&pts);
        }
        planned.push((cid, pts, sdir, edir, ext));
    }

    let mut count = 0usize;
    for (cid, pts, sdir, edir, ext) in planned {
        if write_routed_connector(page, cid, &pts, sdir, edir, ext) {
            count += 1;
        }
    }
    count
}

/// Reroutes up to `MAX_REROUTES_PER_FRAME` connectors affected by `moved` shapes.
/// Alias of [`reroute_connected`] kept for Phase D1 API compatibility.
pub fn reroute_affected(page: &mut Page, moved: &[ShapeId]) -> usize {
    reroute_connected(page, moved)
}

fn write_routed_connector(
    page: &mut Page,
    cid: ShapeId,
    pts: &[(f64, f64)],
    sdir: (f64, f64),
    edir: (f64, f64),
    ext: LineRouteExt,
) -> bool {
    if pts.len() < 2 {
        return false;
    }
    let p0 = pts[0];
    let Some(&p1) = pts.last() else { return false };
    let dx = p1.0 - p0.0;
    let dy = p1.1 - p0.1;
    let len = dx.hypot(dy).max(1e-6);

    let (rows, w, h) = match ext {
        LineRouteExt::Curved => {
            let steps = polyline_to_cubic_steps(pts, sdir, edir);
            let mut r = Vec::with_capacity(steps.len());
            for st in steps {
                match st {
                    PathStep::MoveTo(x, y) => r.push(GeomRow::MoveTo { x: x - p0.0, y: y - p0.1 }),
                    PathStep::LineTo(x, y) => r.push(GeomRow::LineTo { x: x - p0.0, y: y - p0.1 }),
                    PathStep::CubicTo(x1, y1, x2, y2, x3, y3) => r.push(GeomRow::RelCubBezTo {
                        x: x3 - p0.0,
                        y: y3 - p0.1,
                        a: x1 - p0.0,
                        b: y1 - p0.1,
                        c: x2 - p0.0,
                        d: y2 - p0.1,
                    }),
                    PathStep::Close => {}
                }
            }
            // Width=1.0, Height=1.0 so `RelCubBezTo` coordinates map 1:1 in local inches.
            (r, 1.0, 1.0)
        }
        LineRouteExt::Straight => {
            let r = pts
                .iter()
                .enumerate()
                .map(|(idx, &(x, y))| {
                    let lx = x - p0.0;
                    let ly = y - p0.1;
                    if idx == 0 {
                        GeomRow::MoveTo { x: lx, y: ly }
                    } else {
                        GeomRow::LineTo { x: lx, y: ly }
                    }
                })
                .collect();
            (r, len, 0.0)
        }
    };

    let Some(s) = page.shape_mut(cid) else { return false };
    if let Some(l) = s.line_1d.as_mut() {
        l.begin_x = p0.0;
        l.begin_y = p0.1;
        l.end_x = p1.0;
        l.end_y = p1.1;
    }
    s.xform.pin_x = p0.0;
    s.xform.pin_y = p0.1;
    s.xform.loc_pin_x = 0.0;
    s.xform.loc_pin_y = 0.0;
    s.xform.width = w;
    s.xform.height = h;
    s.xform.angle = 0.0;
    s.xform.flip_x = false;
    s.xform.flip_y = false;
    s.geoms = vec![GeomSection { ix: 0, no_fill: true, rows, ..Default::default() }];
    true
}

fn connector_current_aabb(s: &Shape) -> Option<[f64; 4]> {
    let l = s.line_1d?;
    let mut x0 = l.begin_x.min(l.end_x);
    let mut y0 = l.begin_y.min(l.end_y);
    let mut x1 = l.begin_x.max(l.end_x);
    let mut y1 = l.begin_y.max(l.end_y);
    let xf = shape_to_parent(&s.xform);
    if let Some(sec) = s.geoms.first() {
        for row in &sec.rows {
            match *row {
                GeomRow::MoveTo { x, y } | GeomRow::LineTo { x, y } => {
                    let (px, py) = apply(&xf, x, y);
                    x0 = x0.min(px);
                    y0 = y0.min(py);
                    x1 = x1.max(px);
                    y1 = y1.max(py);
                }
                GeomRow::RelMoveTo { x, y } | GeomRow::RelLineTo { x, y } => {
                    let (px, py) = apply(&xf, x * s.xform.width, y * s.xform.height);
                    x0 = x0.min(px);
                    y0 = y0.min(py);
                    x1 = x1.max(px);
                    y1 = y1.max(py);
                }
                GeomRow::RelCubBezTo { x, y, a, b, c, d } => {
                    for (lx, ly) in [(a * s.xform.width, b * s.xform.height), (c * s.xform.width, d * s.xform.height), (x * s.xform.width, y * s.xform.height)] {
                        let (px, py) = apply(&xf, lx, ly);
                        x0 = x0.min(px);
                        y0 = y0.min(py);
                        x1 = x1.max(px);
                        y1 = y1.max(py);
                    }
                }
                _ => {}
            }
        }
    }
    if x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite() {
        Some([x0, y0, x1, y1])
    } else {
        None
    }
}

fn extract_connector_page_polyline(s: &Shape) -> Option<Vec<(f64, f64)>> {
    let sec = s.geoms.first()?;
    let xf = shape_to_parent(&s.xform);
    let mut out = Vec::with_capacity(sec.rows.len());
    for row in &sec.rows {
        match *row {
            GeomRow::MoveTo { x, y } | GeomRow::LineTo { x, y } => {
                out.push(apply(&xf, x, y));
            }
            _ => return None,
        }
    }
    (out.len() >= 2).then_some(out)
}

// ── Visio Connector Split-Insert ─────────────────────────────────────────────

/// Maximum connector segments inspected per connector during split-insert detection.
const MAX_SPLIT_SEGMENTS: usize = 1_024;

/// Detects whether a 2D shape (`shape_id`) has landed squarely on top of an existing
/// splittable 1D connector segment on `page`, returning the closest matching connector's
/// [`ShapeId`].
///
/// Excludes connectors already glued to `shape_id` (or its group relatives), hidden or
/// locked connectors, non-splittable connectors (`shape_splittable == false`), and
/// dimension lines.
pub fn find_connector_at_shape(page: &Page, shape_id: ShapeId) -> Option<ShapeId> {
    let shape = page.shape(shape_id)?;
    if shape.is_1d || shape.kind == ShapeKind::Guide {
        return None;
    }
    if matches!(
        shape.structure.kind,
        StructureKind::Container { .. }
            | StructureKind::List { .. }
            | StructureKind::Swimlane { .. }
            | StructureKind::Callout { .. }
    ) {
        return None;
    }
    let aabb = shape_page_aabb(page, shape_id)?;
    let w = aabb[2] - aabb[0];
    let h = aabb[3] - aabb[1];
    if !w.is_finite() || !h.is_finite() || w <= 1e-4 || h <= 1e-4 {
        return None;
    }
    let center = ((aabb[0] + aabb[2]) * 0.5, (aabb[1] + aabb[3]) * 0.5);
    // Slightly inset the hit box so a connector merely grazing an outside corner does not split.
    let eps_x = (w * 0.05).min(0.02);
    let eps_y = (h * 0.05).min(0.02);
    let inner_aabb = [aabb[0] + eps_x, aabb[1] + eps_y, aabb[2] - eps_x, aabb[3] - eps_y];

    let related = related_ids(page, Some(shape_id));
    let mut glued_to_shape: HashSet<ShapeId> = HashSet::new();
    for c in &page.connects {
        if related.contains(&c.to_sheet) {
            glued_to_shape.insert(c.from_sheet);
        }
    }

    let top_level_set: HashSet<ShapeId> = page.top_level.iter().copied().collect();
    let mut best: Option<(f64, ShapeId)> = None;
    for s in page.shapes.iter().take(MAX_SHAPES_PER_PAGE) {
        if !s.is_1d
            || s.id == shape_id
            || !top_level_set.contains(&s.id)
            || glued_to_shape.contains(&s.id)
        {
            continue;
        }
        let Some(line) = s.line_1d else { continue };
        if !line.is_finite() || !line.shape_splittable {
            continue;
        }
        if s.cells.contains_key(crate::dimension::CELL_DIM_KIND) {
            continue;
        }
        let (visible, _, _, _, locked, _) = page.effective_layer_state(&s.layer_members);
        if !visible || locked || connector_has_lock_cells(s) {
            continue;
        }
        if let Some(cb) = connector_current_aabb(s) {
            if !aabbs_overlap(cb, aabb) {
                continue;
            }
        }
        let segs = extract_connector_segments(page, s);
        let mut min_dist = f64::INFINITY;
        let mut hit = false;
        for (p0, p1) in segs {
            if segment_intersects_aabb(p0, p1, inner_aabb) {
                hit = true;
                let d = point_to_segment_dist(center, p0, p1);
                if d < min_dist {
                    min_dist = d;
                }
            }
        }
        if hit && min_dist.is_finite() {
            let better = match best {
                None => true,
                Some((bd, bid)) => {
                    min_dist < bd - 1e-6 || ((min_dist - bd).abs() <= 1e-6 && s.id < bid)
                }
            };
            if better {
                best = Some((min_dist, s.id));
            }
        }
    }
    best.map(|(_, cid)| cid)
}

/// Splits an existing 1D connector `conn_id` (`A -> B`) by inserting a 2D shape `shape_id`
/// in the middle: rewires `conn_id` into `A -> shape_id` and inserts a cloned connector
/// `new_conn_id` (`shape_id -> B`) preserving style, arrowheads, routing mode, layer
/// membership, and dynamic glue (`ToPart = 3`), rerouting both halves cleanly around
/// obstacles in a single atomic undoable `Vec<DiagramOp>`.
///
/// Rejects invalid pages/shapes, non-1D connectors, 1D/guide targets, non-splittable or
/// locked connectors, dimension lines, page limits, and splitting a connector onto its own
/// source or target shape.
pub fn split_connector_with_shape_ops(
    doc: &Diagram,
    page_idx: usize,
    conn_id: ShapeId,
    shape_id: ShapeId,
) -> Result<(ShapeId, Vec<DiagramOp>), String> {
    let page = doc
        .pages
        .get(page_idx)
        .ok_or_else(|| format!("page index {page_idx} out of range"))?;
    if conn_id == shape_id {
        return Err("cannot split connector onto itself".into());
    }
    let conn = page
        .shape(conn_id)
        .ok_or_else(|| format!("connector {conn_id} not found on page"))?;
    let target = page
        .shape(shape_id)
        .ok_or_else(|| format!("shape {shape_id} not found on page"))?;

    if !conn.is_1d {
        return Err(format!("shape {conn_id} is not a 1D connector"));
    }
    if !page.top_level.contains(&conn_id) {
        return Err(format!("connector {conn_id} is inside a group and cannot be split"));
    }
    let Some(line) = conn.line_1d else {
        return Err(format!("connector {conn_id} has no Line1D geometry"));
    };
    if !line.is_finite() {
        return Err(format!("connector {conn_id} has non-finite endpoints"));
    }
    if !line.shape_splittable {
        return Err(format!("connector {conn_id} is marked non-splittable"));
    }
    if conn.cells.contains_key(crate::dimension::CELL_DIM_KIND) {
        return Err(format!("dimension line {conn_id} cannot be split"));
    }
    let (_, _, _, _, conn_locked, _) = page.effective_layer_state(&conn.layer_members);
    if conn_locked || connector_has_lock_cells(conn) {
        return Err(format!("connector {conn_id} is locked"));
    }
    if target.is_1d || target.kind == ShapeKind::Guide {
        return Err(format!("split target {shape_id} must be a 2D shape"));
    }
    if page.shapes.len() >= MAX_SHAPES_PER_PAGE {
        return Err("page reached MAX_SHAPES_PER_PAGE".into());
    }
    if page.connects.len().saturating_add(2) > MAX_CONNECTS {
        return Err("page reached MAX_CONNECTS".into());
    }

    let Some(target_aabb) = shape_page_aabb(page, shape_id) else {
        return Err(format!("split target {shape_id} has invalid transform"));
    };
    let target_center = (
        (target_aabb[0] + target_aabb[2]) * 0.5,
        (target_aabb[1] + target_aabb[3]) * 0.5,
    );
    if !target_center.0.is_finite() || !target_center.1.is_finite() {
        return Err(format!("split target {shape_id} has non-finite center"));
    }

    // Reject splitting a connector onto its own source or target (including group relatives).
    let related = related_ids(page, Some(shape_id));
    let mut old_end_indices: Vec<usize> = Vec::new();
    let mut orig_end_conn: Option<Connect> = None;
    for (idx, c) in page.connects.iter().enumerate() {
        if c.from_sheet != conn_id {
            continue;
        }
        if related.contains(&c.to_sheet) {
            return Err(format!(
                "cannot split connector {conn_id} onto already-connected shape {shape_id}"
            ));
        }
        if c.from_part == FROM_PART_END {
            old_end_indices.push(idx);
            if orig_end_conn.is_none() {
                orig_end_conn = Some(c.clone());
            }
        }
    }

    let max_existing = doc
        .pages
        .iter()
        .flat_map(|p| p.shapes.iter())
        .map(|s| s.id)
        .max()
        .unwrap_or(0);
    let next_after_max = max_existing
        .checked_add(1)
        .ok_or_else(|| "shape ID space exhausted".to_string())?;
    let new_conn_id = doc.next_id.max(next_after_max).max(1);
    if page.shape(new_conn_id).is_some() {
        return Err(format!("allocated connector ID {new_conn_id} collides with existing shape"));
    }
    let new_next_id = new_conn_id.saturating_add(1);

    // Clone the original connector preserving style, arrows, routing mode, layer, and master refs.
    let mut cloned_conn = conn.clone();
    cloned_conn.id = new_conn_id;
    cloned_conn.name = format!("Connector.{new_conn_id}");
    cloned_conn.text = ShapeText::default();
    clear_manual_waypoints(&mut cloned_conn);
    remove_cells_ci(&mut cloned_conn.cells, &["BeginX", "BeginY"]);
    if let Some(l) = cloned_conn.line_1d.as_mut() {
        l.begin_x = target_center.0;
        l.begin_y = target_center.1;
        l.end_x = line.end_x;
        l.end_y = line.end_y;
    }

    // Prepare the new glue records (`ToPart = 3` dynamic glue onto `shape_id`).
    let first_end_conn = Connect {
        from_sheet: conn_id,
        from_cell: "EndX".into(),
        from_part: FROM_PART_END,
        to_sheet: shape_id,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    };
    let second_begin_conn = Connect {
        from_sheet: new_conn_id,
        from_cell: "BeginX".into(),
        from_part: FROM_PART_BEGIN,
        to_sheet: shape_id,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    };
    let second_end_conn = orig_end_conn.map(|mut ec| {
        ec.from_sheet = new_conn_id;
        ec
    });

    // Simulate rewiring + rerouting both halves on a scratch clone of `page`.
    let mut sim_page = page.clone();
    if let Some(first_mut) = sim_page.shape_mut(conn_id) {
        clear_manual_waypoints(first_mut);
        remove_cells_ci(&mut first_mut.cells, &["EndX", "EndY"]);
        if let Some(l) = first_mut.line_1d.as_mut() {
            l.end_x = target_center.0;
            l.end_y = target_center.1;
        }
    }
    sim_page.add_shape(cloned_conn);
    for &idx in old_end_indices.iter().rev() {
        if idx < sim_page.connects.len() {
            sim_page.connects.remove(idx);
        }
    }
    sim_page.connects.push(first_end_conn.clone());
    sim_page.connects.push(second_begin_conn.clone());
    if let Some(ref ec) = second_end_conn {
        sim_page.connects.push(ec.clone());
    }

    let _ = reroute_connector_batch(&mut sim_page, &[conn_id, new_conn_id]);

    let routed_first = sim_page
        .shape(conn_id)
        .cloned()
        .ok_or_else(|| format!("connector {conn_id} disappeared during routing"))?;
    let routed_second = sim_page
        .shape(new_conn_id)
        .cloned()
        .ok_or_else(|| format!("cloned connector {new_conn_id} disappeared during routing"))?;

    let z_index = page
        .top_level
        .iter()
        .position(|&id| id == conn_id)
        .map_or(page.top_level.len(), |pos| pos + 1);

    let mut ops = Vec::with_capacity(6 + old_end_indices.len());
    ops.push(DiagramOp::SetNextId {
        next_id: new_next_id,
    });
    ops.push(DiagramOp::SetShape {
        page_id: page.id,
        shape: Box::new(routed_first),
    });
    ops.push(DiagramOp::InsertShape {
        page_id: page.id,
        shape: Box::new(routed_second),
        parent: None,
        z_index,
    });
    for &idx in old_end_indices.iter().rev() {
        ops.push(DiagramOp::RemoveConnect {
            page_id: page.id,
            index: idx,
        });
    }
    let mut ins_idx = page.connects.len().saturating_sub(old_end_indices.len());
    ops.push(DiagramOp::InsertConnect {
        page_id: page.id,
        index: ins_idx,
        connect: first_end_conn,
    });
    ins_idx += 1;
    ops.push(DiagramOp::InsertConnect {
        page_id: page.id,
        index: ins_idx,
        connect: second_begin_conn,
    });
    ins_idx += 1;
    if let Some(ec) = second_end_conn {
        ops.push(DiagramOp::InsertConnect {
            page_id: page.id,
            index: ins_idx,
            connect: ec,
        });
    }

    Ok((new_conn_id, ops))
}

fn remove_cells_ci(cells: &mut std::collections::BTreeMap<String, Cell>, names: &[&str]) {
    cells.retain(|k, _| !names.iter().any(|n| k.eq_ignore_ascii_case(n)));
}

fn connector_has_lock_cells(s: &Shape) -> bool {
    for key in ["LockDelete", "LockBegin", "LockEnd"] {
        if let Some(c) = s.cells.get(key) {
            if !c.del && c.val.as_bool() {
                return true;
            }
        }
    }
    false
}

fn extract_connector_segments(page: &Page, s: &Shape) -> Vec<((f64, f64), (f64, f64))> {
    let mut segs = Vec::new();
    let xf = shape_page_affine(page, s.id).unwrap_or_else(|| shape_to_parent(&s.xform));
    if let Some(sec) = s.geoms.first() {
        let mut pen: Option<(f64, f64)> = None;
        for row in &sec.rows {
            if segs.len() >= MAX_SPLIT_SEGMENTS {
                break;
            }
            match *row {
                GeomRow::MoveTo { x, y } if x.is_finite() && y.is_finite() => {
                    pen = Some(apply(&xf, x, y));
                }
                GeomRow::LineTo { x, y } if x.is_finite() && y.is_finite() => {
                    let p1 = apply(&xf, x, y);
                    if let Some(p0) = pen {
                        if p0.0.is_finite() && p0.1.is_finite() && p1.0.is_finite() && p1.1.is_finite() {
                            segs.push((p0, p1));
                        }
                    }
                    pen = Some(p1);
                }
                GeomRow::RelMoveTo { x, y } if x.is_finite() && y.is_finite() => {
                    pen = Some(apply(&xf, x * s.xform.width, y * s.xform.height));
                }
                GeomRow::RelLineTo { x, y } if x.is_finite() && y.is_finite() => {
                    let p1 = apply(&xf, x * s.xform.width, y * s.xform.height);
                    if let Some(p0) = pen {
                        if p0.0.is_finite() && p0.1.is_finite() && p1.0.is_finite() && p1.1.is_finite() {
                            segs.push((p0, p1));
                        }
                    }
                    pen = Some(p1);
                }
                GeomRow::RelCubBezTo { x, y, a, b, c, d }
                    if x.is_finite()
                        && y.is_finite()
                        && a.is_finite()
                        && b.is_finite()
                        && c.is_finite()
                        && d.is_finite() =>
                {
                    let c1 = apply(&xf, a * s.xform.width, b * s.xform.height);
                    let c2 = apply(&xf, c * s.xform.width, d * s.xform.height);
                    let p3 = apply(&xf, x * s.xform.width, y * s.xform.height);
                    if let Some(p0) = pen {
                        let steps = 16usize;
                        let mut prev = p0;
                        for k in 1..=steps {
                            if segs.len() >= MAX_SPLIT_SEGMENTS {
                                break;
                            }
                            let t = (k as f64) / (steps as f64);
                            let mt = 1.0 - t;
                            let px = mt * mt * mt * p0.0
                                + 3.0 * mt * mt * t * c1.0
                                + 3.0 * mt * t * t * c2.0
                                + t * t * t * p3.0;
                            let py = mt * mt * mt * p0.1
                                + 3.0 * mt * mt * t * c1.1
                                + 3.0 * mt * t * t * c2.1
                                + t * t * t * p3.1;
                            if px.is_finite() && py.is_finite() {
                                segs.push((prev, (px, py)));
                                prev = (px, py);
                            }
                        }
                    }
                    pen = Some(p3);
                }
                _ => {}
            }
        }
    }
    if segs.is_empty() {
        if let Some(l) = s.line_1d {
            if l.is_finite() {
                segs.push(((l.begin_x, l.begin_y), (l.end_x, l.end_y)));
            }
        }
    }
    segs
}

/// Exact Liang-Barsky segment-vs-AABB intersection test.
fn segment_intersects_aabb(p0: (f64, f64), p1: (f64, f64), aabb: [f64; 4]) -> bool {
    let dx = p1.0 - p0.0;
    let dy = p1.1 - p0.1;
    let mut t0 = 0.0_f64;
    let mut t1 = 1.0_f64;
    let checks = [
        (-dx, p0.0 - aabb[0]),
        (dx, aabb[2] - p0.0),
        (-dy, p0.1 - aabb[1]),
        (dy, aabb[3] - p0.1),
    ];
    for (p, q) in checks {
        if p.abs() < 1e-12 {
            if q < 0.0 {
                return false;
            }
        } else {
            let r = q / p;
            if p < 0.0 {
                if r > t1 {
                    return false;
                }
                if r > t0 {
                    t0 = r;
                }
            } else {
                if r < t0 {
                    return false;
                }
                if r < t1 {
                    t1 = r;
                }
            }
        }
    }
    t0 <= t1
}

fn point_to_segment_dist(pt: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let len_sq = dx * dx + dy * dy;
    if len_sq <= 1e-12 {
        return (pt.0 - a.0).hypot(pt.1 - a.1);
    }
    let t = (((pt.0 - a.0) * dx + (pt.1 - a.1) * dy) / len_sq).clamp(0.0, 1.0);
    let proj_x = a.0 + t * dx;
    let proj_y = a.1 + t * dy;
    (pt.0 - proj_x).hypot(pt.1 - proj_y)
}
