//! Automatic diagram layout engine and Align / Distribute / Match-Size / Fit-Page
//! operations (`docs/spec/officina-diagram.md`).
//!
//! Provides:
//! - Deterministic graph extraction from top-level 2D shapes and glued 1D connectors
//!   (excluding guides and locked shapes, respecting containers cleanly).
//! - Three bounded, deterministic, `NaN`-free layout algorithms:
//!   1. [`LayoutAlgorithm::Hierarchical`]: Sugiyama layered layout (DFS cycle breaking,
//!      longest-path layering, bounded barycenter crossing minimization, centered
//!      overlap-free coordinate assignment) in all 4 directions.
//!   2. [`LayoutAlgorithm::Tree`]: Reingold-Tilford contour-based compact tree / org-chart
//!      layout spanning multi-root forests cleanly with parents centered over children.
//!   3. [`LayoutAlgorithm::Network`]: Deterministic seeded Fruchterman-Reingold
//!      force-directed layout with bounded cooling and guaranteed post-pass AABB
//!      overlap separation.
//! - [`align_shapes_ops`], [`distribute_shapes_ops`], [`match_size_ops`], and
//!   [`fit_page_to_content_ops`].
//! - All operations return a single undoable `Vec<DiagramOp>` transaction with live
//!   connector rerouting (`routing::reroute_connected`) and container auto-resize.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, VecDeque};
use std::fmt;

use crate::containers::{
    layout_list, layout_swimlane_pool, update_callouts_for_target, update_container_bounds,
    DEFAULT_CONTAINER_MARGIN_IN,
};
use crate::geom::{apply, shape_to_parent, transformed_box_aabb};
use crate::model::{
    Diagram, GeomRow, Page, PageId, Shape, ShapeId, ShapeKind, StructureKind, Xform2D,
    FROM_PART_BEGIN, FROM_PART_END, MAX_GROUP_DEPTH,
};
use crate::ops::DiagramOp;
use crate::routing::{
    manual_waypoints, reroute_connector_batch, set_manual_waypoints, shape_page_aabb,
};

// ── Bounded safety limits ────────────────────────────────────────────────────

pub const MAX_LAYOUT_SHAPES: usize = 4_096;
pub const MAX_LAYOUT_EDGES: usize = 16_384;
pub const MAX_BARYCENTER_SWEEPS: usize = 16;
pub const MAX_FORCE_ITERATIONS: usize = 120;

/// Maximum virtual dummy nodes inserted for long edges in Sugiyama crossing minimization.
const MAX_DUMMY_NODES: usize = 4_096;
/// Maximum iterative overlap-separation passes before deterministic scanline sweep fallback.
const MAX_OVERLAP_PASSES: usize = 256;
/// Maximum allowed layout gap or margin option (inches) to prevent float overflow.
const MAX_OPTION_IN: f64 = 10_000.0;
/// Minimum effective box side (inches) used for spacing/forces to avoid zero-size singularities.
const MIN_EFFECTIVE_SIDE_IN: f64 = 1e-3;
/// Epsilon for comparing coordinates when deciding whether a shape actually moved.
const CHANGE_EPS_IN: f64 = 1e-9;

// ── Public configuration & error types ───────────────────────────────────────

/// Primary flow direction for [`LayoutAlgorithm::Hierarchical`] and [`LayoutAlgorithm::Tree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LayoutDir {
    #[default]
    TopToBottom,
    LeftToRight,
    BottomToTop,
    RightToLeft,
}

impl LayoutDir {
    /// Returns `true` when layers/levels progress along the vertical (Y) axis.
    #[inline]
    fn is_vertical(self) -> bool {
        matches!(self, LayoutDir::TopToBottom | LayoutDir::BottomToTop)
    }
}

/// Supported automatic diagram layout algorithms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LayoutAlgorithm {
    /// Sugiyama layered layout for flowcharts, state machines, and DAGs.
    Hierarchical(LayoutDir),
    /// Compact Reingold-Tilford tree / org-chart / mind-map layout.
    Tree(LayoutDir),
    /// Deterministic Fruchterman-Reingold force-directed layout for network / ER graphs.
    Network,
}

impl Default for LayoutAlgorithm {
    fn default() -> Self {
        LayoutAlgorithm::Hierarchical(LayoutDir::TopToBottom)
    }
}

/// Spacing and connector-routing options for [`auto_layout_ops`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutOptions {
    /// Minimum horizontal gap between adjacent shapes (inches).
    pub h_gap_in: f64,
    /// Minimum vertical gap between adjacent shapes (inches).
    pub v_gap_in: f64,
    /// Margin from page edges (inches).
    pub margin_in: f64,
    /// Whether to reroute affected glued connectors via [`crate::routing::reroute_connected`].
    pub route_connectors: bool,
}

impl Default for LayoutOptions {
    fn default() -> Self {
        LayoutOptions {
            h_gap_in: 0.5,
            v_gap_in: 0.6,
            margin_in: 0.5,
            route_connectors: true,
        }
    }
}

/// Alignment edge/axis for [`align_shapes_ops`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlignMode {
    Left,
    CenterX,
    Right,
    Top,
    MiddleY,
    Bottom,
}

/// Distribution axis for [`distribute_shapes_ops`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DistributeAxis {
    Horizontal,
    Vertical,
}

/// Dimension matching mode for [`match_size_ops`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MatchSizeMode {
    Width,
    Height,
    Both,
}

/// Error returned by [`auto_layout_ops`] on invalid arguments or exceeded bounds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutError {
    PageOutOfBounds { page_idx: usize, page_count: usize },
    TooManyShapes { count: usize, max: usize },
    TooManyEdges { count: usize, max: usize },
    InvalidOption(&'static str),
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LayoutError::PageOutOfBounds { page_idx, page_count } => {
                write!(f, "page index {page_idx} out of bounds (page count {page_count})")
            }
            LayoutError::TooManyShapes { count, max } => {
                write!(f, "layout shape count {count} exceeds limit {max}")
            }
            LayoutError::TooManyEdges { count, max } => {
                write!(f, "layout edge count {count} exceeds limit {max}")
            }
            LayoutError::InvalidOption(msg) => write!(f, "invalid layout option: {msg}"),
        }
    }
}

impl std::error::Error for LayoutError {}

// ── Internal graph representation ────────────────────────────────────────────

#[derive(Debug, Clone)]
struct LayoutNode {
    id: ShapeId,
    /// Visual AABB width in page inches (guarded to `>= MIN_EFFECTIVE_SIDE_IN`).
    w: f64,
    /// Visual AABB height in page inches (guarded to `>= MIN_EFFECTIVE_SIDE_IN`).
    h: f64,
}

#[derive(Debug, Clone)]
struct LayoutGraph {
    nodes: Vec<LayoutNode>,
    /// Directed edges `(u_idx, v_idx)` with `u_idx != v_idx`, sorted deterministically.
    edges: Vec<(usize, usize)>,
}

// ── Public Entry Points ──────────────────────────────────────────────────────

/// Computes a single atomic, undoable list of [`DiagramOp`]s that automatically lays out
/// all movable top-level 2D shapes on `doc.pages[page_idx]`, auto-resizes containers,
/// updates attached callouts, and (when `opts.route_connectors` is true) reroutes every
/// affected glued connector via [`crate::routing::reroute_connected`].
pub fn auto_layout_ops(
    doc: &Diagram,
    page_idx: usize,
    algo: LayoutAlgorithm,
    opts: LayoutOptions,
) -> Result<Vec<DiagramOp>, LayoutError> {
    validate_options(&opts)?;
    let Some(orig_page) = doc.pages.get(page_idx) else {
        return Err(LayoutError::PageOutOfBounds {
            page_idx,
            page_count: doc.pages.len(),
        });
    };

    let mut work_page = orig_page.clone();

    // 1. Identify container hierarchy (top-level containers and their owned members).
    let container_map = build_container_ownership(&work_page);

    // Count total movable 2D shapes upfront to enforce MAX_LAYOUT_SHAPES strictly.
    let movable_all: Vec<ShapeId> = collect_movable_top_level(&work_page);
    if movable_all.len() > MAX_LAYOUT_SHAPES {
        return Err(LayoutError::TooManyShapes {
            count: movable_all.len(),
            max: MAX_LAYOUT_SHAPES,
        });
    }
    if movable_all.is_empty() {
        return Ok(Vec::new());
    }

    // Build mapping from any shape (including nested group children) -> enclosing top-level ID.
    let top_ancestor = build_top_level_ancestor_map(&work_page);

    // Validate total raw glued edge count against MAX_LAYOUT_EDGES upfront.
    let raw_edges = extract_raw_top_level_edges(&work_page, &top_ancestor);
    if raw_edges.len() > MAX_LAYOUT_EDGES {
        return Err(LayoutError::TooManyEdges {
            count: raw_edges.len(),
            max: MAX_LAYOUT_EDGES,
        });
    }

    let mut moved_2d: BTreeSet<ShapeId> = BTreeSet::new();

    // 2. Lay out containers bottom-up (innermost first) so each container gets its exact
    //    fitted `(w, h)` before participating as a single supernode in the outer layout.
    let containers_bottom_up = order_containers_bottom_up(&work_page, &container_map);
    for cid in containers_bottom_up {
        if container_has_locked_subtree(&work_page, cid, &container_map) {
            continue;
        }
        let kind = match work_page.shape(cid) {
            Some(s) => s.structure.kind.clone(),
            None => continue,
        };
        match kind {
            StructureKind::List { .. } => {
                if layout_list(&mut work_page, cid) {
                    record_subtree_moved(cid, &container_map, &mut moved_2d);
                }
            }
            StructureKind::Swimlane { .. } => {
                if layout_swimlane_pool(&mut work_page, cid) {
                    record_subtree_moved(cid, &container_map, &mut moved_2d);
                }
            }
            StructureKind::Container { margin_in, .. } => {
                let members: Vec<ShapeId> = container_direct_members(&container_map, cid)
                    .into_iter()
                    .filter(|&mid| is_layoutable_top_shape(&work_page, mid))
                    .collect();
                if members.is_empty() {
                    continue;
                }
                let inner_opts = LayoutOptions {
                    h_gap_in: opts.h_gap_in,
                    v_gap_in: opts.v_gap_in,
                    margin_in: 0.0,
                    route_connectors: false,
                };
                let member_set: BTreeSet<ShapeId> = members.iter().copied().collect();
                let sub_graph =
                    build_subgraph(&work_page, &members, &raw_edges, &container_map, Some(&member_set))?;
                let inner_centers = compute_layout_centers(&sub_graph, algo, inner_opts, 0.0, 0.0);
                for (node, &(cx, cy)) in sub_graph.nodes.iter().zip(inner_centers.iter()) {
                    if move_node_or_container_to_center(&mut work_page, node.id, cx, cy, &container_map) {
                        record_subtree_moved(node.id, &container_map, &mut moved_2d);
                    }
                }
                if fit_container_tight(&mut work_page, cid, margin_in) {
                    moved_2d.insert(cid);
                }
            }
            _ => {}
        }
    }

    // 3. Lay out top-level roots (movable shapes not owned by any unlocked container).
    let outer_ids: Vec<ShapeId> = movable_all
        .iter()
        .copied()
        .filter(|sid| {
            // Exclude shapes owned by a container that will move them as a rigid unit.
            let Some(owner) = container_map.member_to_owner.get(sid).copied() else {
                return true;
            };
            // If the owning container itself is locked, keep the unlocked member untouched
            // rather than pulling it out of its locked container.
            let _ = owner;
            false
        })
        .filter(|&sid| !container_has_locked_subtree(&work_page, sid, &container_map))
        .collect();

    if !outer_ids.is_empty() {
        let outer_graph = build_subgraph(&work_page, &outer_ids, &raw_edges, &container_map, None)?;
        let page_w = sanitize_page_dim(work_page.width_in, 11.0);
        let page_h = sanitize_page_dim(work_page.height_in, 8.5);
        let centers = compute_layout_centers(&outer_graph, algo, opts, page_w, page_h);

        for (node, &(cx, cy)) in outer_graph.nodes.iter().zip(centers.iter()) {
            if move_node_or_container_to_center(&mut work_page, node.id, cx, cy, &container_map) {
                record_subtree_moved(node.id, &container_map, &mut moved_2d);
            }
        }
    }

    // 4. Expand moved set to include any nested Group children so connectors/callouts
    //    glued to subshapes inside moved groups also update cleanly.
    let moved_vec = expand_group_descendants(&work_page, &moved_2d);
    if !moved_vec.is_empty() {
        update_callouts_for_target(&mut work_page, &moved_vec);
    }

    // 5. Reroute every affected glued connector via `routing::reroute_connected`.
    if opts.route_connectors && !moved_vec.is_empty() {
        reroute_all_affected(&mut work_page, &moved_vec);
    }

    Ok(diff_page_ops(orig_page, &work_page))
}

/// Aligns the selected `ids` on `doc.pages[page_idx]` along `mode`, auto-expands enclosing
/// containers, updates attached callouts, and reroutes affected glued connectors.
pub fn align_shapes_ops(
    doc: &Diagram,
    page_idx: usize,
    ids: &[ShapeId],
    mode: AlignMode,
) -> Vec<DiagramOp> {
    let Some(orig_page) = doc.pages.get(page_idx) else {
        return Vec::new();
    };
    let selected = collect_unique_valid_2d_ids(orig_page, ids);
    if selected.len() < 2 {
        return Vec::new();
    }

    let mut boxes: Vec<(ShapeId, [f64; 4])> = Vec::with_capacity(selected.len());
    for sid in selected {
        if let Some(aabb) = shape_page_aabb(orig_page, sid) {
            boxes.push((sid, aabb));
        }
    }
    if boxes.len() < 2 {
        return Vec::new();
    }

    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &(_, b) in &boxes {
        min_x = min_x.min(b[0]);
        min_y = min_y.min(b[1]);
        max_x = max_x.max(b[2]);
        max_y = max_y.max(b[3]);
    }
    if !(min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite()) {
        return Vec::new();
    }

    let target = match mode {
        AlignMode::Left => min_x,
        AlignMode::CenterX => (min_x + max_x) * 0.5,
        AlignMode::Right => max_x,
        AlignMode::Bottom => min_y,
        AlignMode::MiddleY => (min_y + max_y) * 0.5,
        AlignMode::Top => max_y,
    };

    let mut work_page = orig_page.clone();
    let container_map = build_container_ownership(&work_page);
    let selected_set: BTreeSet<ShapeId> = boxes.iter().map(|&(id, _)| id).collect();
    let mut moved: BTreeSet<ShapeId> = BTreeSet::new();

    for (sid, b) in boxes {
        if is_shape_move_locked(&work_page, sid) {
            continue;
        }
        let (dx, dy) = match mode {
            AlignMode::Left => (target - b[0], 0.0),
            AlignMode::CenterX => (target - (b[0] + b[2]) * 0.5, 0.0),
            AlignMode::Right => (target - b[2], 0.0),
            AlignMode::Bottom => (0.0, target - b[1]),
            AlignMode::MiddleY => (0.0, target - (b[1] + b[3]) * 0.5),
            AlignMode::Top => (0.0, target - b[3]),
        };
        if !dx.is_finite() || !dy.is_finite() {
            continue;
        }
        if dx.abs() > CHANGE_EPS_IN || dy.abs() > CHANGE_EPS_IN {
            shift_shape_and_unselected_members(
                &mut work_page,
                sid,
                dx,
                dy,
                &selected_set,
                &container_map,
                &mut moved,
            );
        }
    }

    finalize_post_edit(orig_page, &mut work_page, &moved)
}

/// Distributes 3 or more selected shapes evenly (equal edge-to-edge gaps) along `axis`,
/// keeping the two outermost shapes anchored, auto-expanding containers, and rerouting
/// affected glued connectors.
pub fn distribute_shapes_ops(
    doc: &Diagram,
    page_idx: usize,
    ids: &[ShapeId],
    axis: DistributeAxis,
) -> Vec<DiagramOp> {
    let Some(orig_page) = doc.pages.get(page_idx) else {
        return Vec::new();
    };
    let selected = collect_unique_valid_2d_ids(orig_page, ids);
    if selected.len() < 3 {
        return Vec::new();
    }

    let mut items: Vec<(ShapeId, [f64; 4])> = Vec::with_capacity(selected.len());
    for sid in selected {
        if let Some(aabb) = shape_page_aabb(orig_page, sid) {
            items.push((sid, aabb));
        }
    }
    if items.len() < 3 {
        return Vec::new();
    }

    items.sort_by(|a, b| {
        let ca = match axis {
            DistributeAxis::Horizontal => (a.1[0] + a.1[2]) * 0.5,
            DistributeAxis::Vertical => (a.1[1] + a.1[3]) * 0.5,
        };
        let cb = match axis {
            DistributeAxis::Horizontal => (b.1[0] + b.1[2]) * 0.5,
            DistributeAxis::Vertical => (b.1[1] + b.1[3]) * 0.5,
        };
        ca.total_cmp(&cb).then_with(|| a.0.cmp(&b.0))
    });

    let Some(first) = items.first() else {
        return Vec::new();
    };
    let Some(last) = items.last() else {
        return Vec::new();
    };
    let (lo_idx, hi_idx) = match axis {
        DistributeAxis::Horizontal => (0, 2),
        DistributeAxis::Vertical => (1, 3),
    };

    let span = last.1[hi_idx] - first.1[lo_idx];
    let sum_sizes: f64 = items.iter().map(|(_, b)| (b[hi_idx] - b[lo_idx]).max(0.0)).sum();
    let intervals = (items.len() - 1) as f64;
    let gap = (span - sum_sizes) / intervals;
    if !gap.is_finite() {
        return Vec::new();
    }

    let mut work_page = orig_page.clone();
    let container_map = build_container_ownership(&work_page);
    let selected_set: BTreeSet<ShapeId> = items.iter().map(|&(id, _)| id).collect();
    let mut moved: BTreeSet<ShapeId> = BTreeSet::new();

    let mut cursor = first.1[hi_idx] + gap;
    for &(sid, b) in &items[1..items.len() - 1] {
        let sz = (b[hi_idx] - b[lo_idx]).max(0.0);
        if !is_shape_move_locked(&work_page, sid) {
            let delta = cursor - b[lo_idx];
            if delta.is_finite() && delta.abs() > CHANGE_EPS_IN {
                let (dx, dy) = match axis {
                    DistributeAxis::Horizontal => (delta, 0.0),
                    DistributeAxis::Vertical => (0.0, delta),
                };
                shift_shape_and_unselected_members(
                    &mut work_page,
                    sid,
                    dx,
                    dy,
                    &selected_set,
                    &container_map,
                    &mut moved,
                );
            }
        }
        cursor += sz + gap;
    }

    finalize_post_edit(orig_page, &mut work_page, &moved)
}

/// Resizes all selected shapes in `ids` to match the first valid selected shape's width,
/// height, or both, keeping each shape centered, scaling connection points proportionally,
/// auto-expanding enclosing containers, and rerouting affected glued connectors.
pub fn match_size_ops(
    doc: &Diagram,
    page_idx: usize,
    ids: &[ShapeId],
    mode: MatchSizeMode,
) -> Vec<DiagramOp> {
    let Some(orig_page) = doc.pages.get(page_idx) else {
        return Vec::new();
    };
    // Preserve caller order so `ids[0]` (the primary selection) defines the target size.
    let selected = collect_unique_valid_2d_ids_in_order(orig_page, ids);
    if selected.len() < 2 {
        return Vec::new();
    }

    let Some(ref_shape) = orig_page.shape(selected[0]) else {
        return Vec::new();
    };
    let target_w = ref_shape.xform.width;
    let target_h = ref_shape.xform.height;
    if !target_w.is_finite() || !target_h.is_finite() || target_w <= 1e-6 || target_h <= 1e-6 {
        return Vec::new();
    }

    let mut work_page = orig_page.clone();
    let mut moved: BTreeSet<ShapeId> = BTreeSet::new();

    for &sid in &selected[1..] {
        let (lock_w, lock_h) = shape_size_locks(&work_page, sid);
        let Some(s) = work_page.shape_mut(sid) else {
            continue;
        };
        let old_w = s.xform.width;
        let old_h = s.xform.height;
        let new_w = match mode {
            MatchSizeMode::Width | MatchSizeMode::Both if !lock_w => target_w,
            _ => old_w,
        };
        let new_h = match mode {
            MatchSizeMode::Height | MatchSizeMode::Both if !lock_h => target_h,
            _ => old_h,
        };
        if (new_w - old_w).abs() <= CHANGE_EPS_IN && (new_h - old_h).abs() <= CHANGE_EPS_IN {
            continue;
        }

        // Preserve visual center in parent coordinates across arbitrary rotation/flip/loc_pin,
        // validating every candidate value is finite before mutating the shape.
        let old_xf = shape_to_parent(&s.xform);
        let old_center = apply(&old_xf, old_w * 0.5, old_h * 0.5);
        if !old_center.0.is_finite() || !old_center.1.is_finite() {
            continue;
        }
        let rx = if old_w.abs() > 1e-9 { s.xform.loc_pin_x / old_w } else { 0.5 };
        let ry = if old_h.abs() > 1e-9 { s.xform.loc_pin_y / old_h } else { 0.5 };
        let new_loc_x = if rx.is_finite() && (rx * new_w).is_finite() {
            rx * new_w
        } else {
            new_w * 0.5
        };
        let new_loc_y = if ry.is_finite() && (ry * new_h).is_finite() {
            ry * new_h
        } else {
            new_h * 0.5
        };

        let mut cand_xf = s.xform;
        cand_xf.width = new_w;
        cand_xf.height = new_h;
        cand_xf.loc_pin_x = new_loc_x;
        cand_xf.loc_pin_y = new_loc_y;
        if !cand_xf.is_finite() {
            continue;
        }

        let new_xf_mat = shape_to_parent(&cand_xf);
        let new_center = apply(&new_xf_mat, new_w * 0.5, new_h * 0.5);
        if !new_center.0.is_finite() || !new_center.1.is_finite() {
            continue;
        }
        let next_pin_x = cand_xf.pin_x + (old_center.0 - new_center.0);
        let next_pin_y = cand_xf.pin_y + (old_center.1 - new_center.1);
        if !next_pin_x.is_finite() || !next_pin_y.is_finite() {
            continue;
        }
        cand_xf.pin_x = next_pin_x;
        cand_xf.pin_y = next_pin_y;
        s.xform = cand_xf;

        // Scale connection points proportionally so glued connectors stay on the perimeter.
        let sx = if old_w.abs() > 1e-9 { new_w / old_w } else { 1.0 };
        let sy = if old_h.abs() > 1e-9 { new_h / old_h } else { 1.0 };
        for cp in &mut s.connection_points {
            if cp.x.is_finite() && sx.is_finite() {
                let nx = cp.x * sx;
                if nx.is_finite() {
                    cp.x = nx;
                }
            }
            if cp.y.is_finite() && sy.is_finite() {
                let ny = cp.y * sy;
                if ny.is_finite() {
                    cp.y = ny;
                }
            }
        }
        moved.insert(sid);
    }

    finalize_post_edit(orig_page, &mut work_page, &moved)
}

/// Shifts all page content and resizes `Page::width_in` / `Page::height_in` so all visible
/// shapes and routed connectors fit cleanly with exact `margin_in` around every side.
pub fn fit_page_to_content_ops(doc: &Diagram, page_idx: usize, margin_in: f64) -> Vec<DiagramOp> {
    if !margin_in.is_finite() || margin_in < 0.0 || margin_in > MAX_OPTION_IN {
        return Vec::new();
    }
    let Some(orig_page) = doc.pages.get(page_idx) else {
        return Vec::new();
    };

    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut any = false;

    for &sid in &orig_page.top_level {
        let Some(s) = orig_page.shape(sid) else {
            continue;
        };
        if s.kind == ShapeKind::Guide {
            continue;
        }
        let (visible, ..) = orig_page.effective_layer_state(&s.layer_members);
        if !visible {
            continue;
        }
        if let Some(b) = top_shape_content_aabb(orig_page, s) {
            min_x = min_x.min(b[0]);
            min_y = min_y.min(b[1]);
            max_x = max_x.max(b[2]);
            max_y = max_y.max(b[3]);
            any = true;
        }
    }

    if !any || !(min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite()) {
        return Vec::new();
    }

    let content_w = (max_x - min_x).max(0.0);
    let content_h = (max_y - min_y).max(0.0);
    let new_w = (content_w + 2.0 * margin_in).max(0.5);
    let new_h = (content_h + 2.0 * margin_in).max(0.5);
    if !new_w.is_finite() || !new_h.is_finite() {
        return Vec::new();
    }

    let dx = margin_in - min_x;
    let dy = margin_in - min_y;
    if !dx.is_finite() || !dy.is_finite() {
        return Vec::new();
    }

    let mut work_page = orig_page.clone();

    if dx.abs() > CHANGE_EPS_IN || dy.abs() > CHANGE_EPS_IN {
        for &sid in &orig_page.top_level {
            let Some(s) = work_page.shape_mut(sid) else {
                continue;
            };
            if s.kind == ShapeKind::Guide || !s.xform.is_finite() {
                continue;
            }
            // Compute `(coord - min) + margin` to avoid cancellation for extreme origins,
            // guarding every candidate coordinate against `Inf`/`NaN` (e.g. extreme hidden shapes).
            let npx = (s.xform.pin_x - min_x) + margin_in;
            let npy = (s.xform.pin_y - min_y) + margin_in;
            if !npx.is_finite() || !npy.is_finite() {
                continue;
            }
            let next_line = if let Some(l) = s.line_1d {
                if l.is_finite() {
                    let bx = (l.begin_x - min_x) + margin_in;
                    let by = (l.begin_y - min_y) + margin_in;
                    let ex = (l.end_x - min_x) + margin_in;
                    let ey = (l.end_y - min_y) + margin_in;
                    if bx.is_finite() && by.is_finite() && ex.is_finite() && ey.is_finite() {
                        Some(crate::model::Line1D {
                            begin_x: bx,
                            begin_y: by,
                            end_x: ex,
                            end_y: ey,
                            ..l
                        })
                    } else {
                        continue;
                    }
                } else {
                    Some(l)
                }
            } else {
                None
            };
            s.xform.pin_x = npx;
            s.xform.pin_y = npy;
            if let Some(nl) = next_line {
                s.line_1d = Some(nl);
            }
            let wps = manual_waypoints(s);
            if !wps.is_empty() {
                let shifted: Vec<(f64, f64)> = wps
                    .iter()
                    .map(|&(wx, wy)| ((wx - min_x) + margin_in, (wy - min_y) + margin_in))
                    .collect();
                if shifted.iter().all(|&(x, y)| x.is_finite() && y.is_finite()) {
                    set_manual_waypoints(s, &shifted);
                }
            }
        }
    }

    let mut ops = diff_page_ops(orig_page, &work_page);
    if (orig_page.width_in - new_w).abs() > CHANGE_EPS_IN
        || (orig_page.height_in - new_h).abs() > CHANGE_EPS_IN
    {
        ops.push(DiagramOp::SetPageMeta {
            page_id: orig_page.id,
            name: orig_page.name.clone(),
            width_in: new_w,
            height_in: new_h,
            is_background: orig_page.is_background,
            back_page: orig_page.back_page,
            auto_expand: orig_page.auto_expand,
            grid_spacing_in: orig_page.grid_spacing_in,
            routing: orig_page.routing,
        });
    }
    ops
}

// ── Validation & Graph Extraction Helpers ────────────────────────────────────

fn validate_options(opts: &LayoutOptions) -> Result<(), LayoutError> {
    if !opts.h_gap_in.is_finite() || opts.h_gap_in < 0.0 || opts.h_gap_in > MAX_OPTION_IN {
        return Err(LayoutError::InvalidOption("h_gap_in must be finite and in [0, 10000]"));
    }
    if !opts.v_gap_in.is_finite() || opts.v_gap_in < 0.0 || opts.v_gap_in > MAX_OPTION_IN {
        return Err(LayoutError::InvalidOption("v_gap_in must be finite and in [0, 10000]"));
    }
    if !opts.margin_in.is_finite() || opts.margin_in < 0.0 || opts.margin_in > MAX_OPTION_IN {
        return Err(LayoutError::InvalidOption("margin_in must be finite and in [0, 10000]"));
    }
    Ok(())
}

fn sanitize_page_dim(v: f64, fallback: f64) -> f64 {
    if v.is_finite() && v > 0.1 {
        v
    } else {
        fallback
    }
}

fn is_shape_move_locked(page: &Page, sid: ShapeId) -> bool {
    let Some(s) = page.shape(sid) else {
        return true;
    };
    let (_vis, _, _, _, layer_locked, _) = page.effective_layer_state(&s.layer_members);
    if layer_locked {
        return true;
    }
    let lock_x = s.cells.get("LockMoveX").is_some_and(|c| c.val.as_bool());
    let lock_y = s.cells.get("LockMoveY").is_some_and(|c| c.val.as_bool());
    lock_x || lock_y
}

fn shape_size_locks(page: &Page, sid: ShapeId) -> (bool, bool) {
    let Some(s) = page.shape(sid) else {
        return (true, true);
    };
    let (_vis, _, _, _, layer_locked, _) = page.effective_layer_state(&s.layer_members);
    if layer_locked {
        return (true, true);
    }
    let lock_w = s.cells.get("LockWidth").is_some_and(|c| c.val.as_bool());
    let lock_h = s.cells.get("LockHeight").is_some_and(|c| c.val.as_bool());
    (lock_w, lock_h)
}

fn is_layoutable_top_shape(page: &Page, sid: ShapeId) -> bool {
    let Some(s) = page.shape(sid) else {
        return false;
    };
    if s.is_1d || s.line_1d.is_some() || s.kind == ShapeKind::Guide || !s.xform.is_finite() {
        return false;
    }
    let (visible, _, _, _, layer_locked, _) = page.effective_layer_state(&s.layer_members);
    if !visible || layer_locked {
        return false;
    }
    !is_shape_move_locked(page, sid)
}

fn collect_movable_top_level(page: &Page) -> Vec<ShapeId> {
    let mut ids: Vec<ShapeId> = page
        .top_level
        .iter()
        .copied()
        .filter(|&sid| is_layoutable_top_shape(page, sid))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn collect_unique_valid_2d_ids(page: &Page, ids: &[ShapeId]) -> Vec<ShapeId> {
    let mut out = collect_unique_valid_2d_ids_in_order(page, ids);
    out.sort_unstable();
    out
}

fn collect_unique_valid_2d_ids_in_order(page: &Page, ids: &[ShapeId]) -> Vec<ShapeId> {
    let top_set: BTreeSet<ShapeId> = page.top_level.iter().copied().collect();
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(ids.len());
    for &sid in ids {
        if !top_set.contains(&sid) || !seen.insert(sid) {
            continue;
        }
        let Some(s) = page.shape(sid) else {
            continue;
        };
        if s.is_1d || s.line_1d.is_some() || s.kind == ShapeKind::Guide || !s.xform.is_finite() {
            continue;
        }
        out.push(sid);
    }
    out
}

/// Maps every shape on `page` (including nested `Group` children) to its enclosing
/// top-level `ShapeId`.
fn build_top_level_ancestor_map(page: &Page) -> BTreeMap<ShapeId, ShapeId> {
    let top_set: BTreeSet<ShapeId> = page.top_level.iter().copied().collect();
    let mut parent_of: BTreeMap<ShapeId, ShapeId> = BTreeMap::new();
    for s in &page.shapes {
        if s.kind == ShapeKind::Group {
            for &cid in &s.children {
                parent_of.entry(cid).or_insert(s.id);
            }
        }
    }
    let mut out = BTreeMap::new();
    for s in &page.shapes {
        let mut cur = s.id;
        let mut visited = BTreeSet::new();
        visited.insert(cur);
        for _ in 0..MAX_GROUP_DEPTH {
            if top_set.contains(&cur) {
                break;
            }
            let Some(&pid) = parent_of.get(&cur) else {
                break;
            };
            if !visited.insert(pid) {
                break;
            }
            cur = pid;
        }
        out.insert(s.id, cur);
    }
    out
}

/// Extracts directed `(begin_top_id, end_top_id)` edges from all 1D connectors on `page`,
/// ordered deterministically by `(begin, end, connector_id)`.
fn extract_raw_top_level_edges(
    page: &Page,
    top_ancestor: &BTreeMap<ShapeId, ShapeId>,
) -> Vec<(ShapeId, ShapeId)> {
    let mut begin_of: BTreeMap<ShapeId, ShapeId> = BTreeMap::new();
    let mut end_of: BTreeMap<ShapeId, ShapeId> = BTreeMap::new();

    for c in &page.connects {
        let Some(conn_shape) = page.shape(c.from_sheet) else {
            continue;
        };
        if !conn_shape.is_1d && conn_shape.line_1d.is_none() {
            continue;
        }
        let target_top = top_ancestor.get(&c.to_sheet).copied().unwrap_or(c.to_sheet);
        if c.from_part == FROM_PART_BEGIN || c.from_cell.eq_ignore_ascii_case("BeginX") {
            begin_of.entry(c.from_sheet).or_insert(target_top);
        } else if c.from_part == FROM_PART_END || c.from_cell.eq_ignore_ascii_case("EndX") {
            end_of.entry(c.from_sheet).or_insert(target_top);
        }
    }

    let mut edges = Vec::new();
    for (&cid, &u) in &begin_of {
        if let Some(&v) = end_of.get(&cid) {
            if u != v {
                edges.push((u, v));
            }
        }
    }
    edges.sort_unstable();
    edges
}

#[derive(Debug, Default)]
struct ContainerOwnership {
    /// `member_id -> direct owning container_id` (unique per member, cycle-free).
    member_to_owner: BTreeMap<ShapeId, ShapeId>,
    /// `container_id -> owned direct members` (sorted by `ShapeId` for containers, or preserved order for lists/swimlanes).
    owner_to_members: BTreeMap<ShapeId, Vec<ShapeId>>,
}

fn is_container_kind(kind: &StructureKind) -> bool {
    matches!(
        kind,
        StructureKind::Container { .. }
            | StructureKind::List { .. }
            | StructureKind::Swimlane { .. }
    )
}

fn build_container_ownership(page: &Page) -> ContainerOwnership {
    let top_set: BTreeSet<ShapeId> = page.top_level.iter().copied().collect();
    let mut containers: Vec<ShapeId> = page
        .top_level
        .iter()
        .copied()
        .filter(|&sid| {
            page.shape(sid)
                .is_some_and(|s| is_container_kind(&s.structure.kind) && !s.structure.members.is_empty())
        })
        .collect();
    containers.sort_unstable();
    containers.dedup();

    let mut ownership = ContainerOwnership::default();
    for cid in containers {
        let Some(c) = page.shape(cid) else {
            continue;
        };
        let mut owned = Vec::new();
        for &mid in &c.structure.members {
            if mid == cid || !top_set.contains(&mid) || ownership.member_to_owner.contains_key(&mid) {
                continue;
            }
            // Cycle guard: ensure `cid` is not already inside `mid`.
            if is_owned_ancestor(&ownership, mid, cid) {
                continue;
            }
            ownership.member_to_owner.insert(mid, cid);
            owned.push(mid);
        }
        if !owned.is_empty() {
            ownership.owner_to_members.insert(cid, owned);
        }
    }
    ownership
}

fn is_owned_ancestor(ownership: &ContainerOwnership, ancestor: ShapeId, node: ShapeId) -> bool {
    let mut cur = node;
    for _ in 0..MAX_GROUP_DEPTH {
        let Some(&p) = ownership.member_to_owner.get(&cur) else {
            return false;
        };
        if p == ancestor {
            return true;
        }
        cur = p;
    }
    false
}

fn container_direct_members(ownership: &ContainerOwnership, cid: ShapeId) -> Vec<ShapeId> {
    ownership.owner_to_members.get(&cid).cloned().unwrap_or_default()
}

fn outermost_container_or_self(ownership: &ContainerOwnership, sid: ShapeId) -> ShapeId {
    let mut cur = sid;
    for _ in 0..MAX_GROUP_DEPTH {
        let Some(&owner) = ownership.member_to_owner.get(&cur) else {
            break;
        };
        cur = owner;
    }
    cur
}

fn order_containers_bottom_up(page: &Page, ownership: &ContainerOwnership) -> Vec<ShapeId> {
    let mut depth_list: Vec<(usize, ShapeId)> = Vec::new();
    for &cid in ownership.owner_to_members.keys() {
        if page.shape(cid).is_none() {
            continue;
        }
        let mut d = 0usize;
        let mut cur = cid;
        for _ in 0..MAX_GROUP_DEPTH {
            if let Some(&p) = ownership.member_to_owner.get(&cur) {
                d += 1;
                cur = p;
            } else {
                break;
            }
        }
        depth_list.push((d, cid));
    }
    // Deepest (innermost) containers first, deterministic tie-break by ShapeId.
    depth_list.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    depth_list.into_iter().map(|(_, cid)| cid).collect()
}

fn container_has_locked_subtree(
    page: &Page,
    root: ShapeId,
    ownership: &ContainerOwnership,
) -> bool {
    let mut stack = vec![(root, 0usize)];
    let mut seen = BTreeSet::new();
    while let Some((cur, depth)) = stack.pop() {
        if !seen.insert(cur) || depth > MAX_GROUP_DEPTH {
            continue;
        }
        if is_shape_move_locked(page, cur) {
            return true;
        }
        if let Some(members) = ownership.owner_to_members.get(&cur) {
            for &m in members {
                stack.push((m, depth + 1));
            }
        }
    }
    false
}

fn record_subtree_moved(
    root: ShapeId,
    ownership: &ContainerOwnership,
    moved: &mut BTreeSet<ShapeId>,
) {
    let mut stack = vec![(root, 0usize)];
    while let Some((cur, depth)) = stack.pop() {
        if !moved.insert(cur) || depth > MAX_GROUP_DEPTH {
            continue;
        }
        if let Some(members) = ownership.owner_to_members.get(&cur) {
            for &m in members {
                stack.push((m, depth + 1));
            }
        }
    }
}

fn build_subgraph(
    page: &Page,
    node_ids: &[ShapeId],
    raw_edges: &[(ShapeId, ShapeId)],
    ownership: &ContainerOwnership,
    restrict_to: Option<&BTreeSet<ShapeId>>,
) -> Result<LayoutGraph, LayoutError> {
    let mut sorted_ids = node_ids.to_vec();
    sorted_ids.sort_unstable();
    sorted_ids.dedup();
    if sorted_ids.len() > MAX_LAYOUT_SHAPES {
        return Err(LayoutError::TooManyShapes {
            count: sorted_ids.len(),
            max: MAX_LAYOUT_SHAPES,
        });
    }

    let mut id_to_idx: BTreeMap<ShapeId, usize> = BTreeMap::new();
    let mut nodes = Vec::with_capacity(sorted_ids.len());
    for (idx, &sid) in sorted_ids.iter().enumerate() {
        let (w, h) = shape_effective_size(page, sid);
        id_to_idx.insert(sid, idx);
        nodes.push(LayoutNode { id: sid, w, h });
    }

    let mut edges_set: BTreeSet<(usize, usize)> = BTreeSet::new();
    for &(raw_u, raw_v) in raw_edges {
        let (mu, mv) = if let Some(allowed) = restrict_to {
            // Map descendant members up to the member inside `allowed`.
            let u = map_up_into_set(ownership, raw_u, allowed);
            let v = map_up_into_set(ownership, raw_v, allowed);
            match (u, v) {
                (Some(a), Some(b)) => (a, b),
                _ => continue,
            }
        } else {
            (
                outermost_container_or_self(ownership, raw_u),
                outermost_container_or_self(ownership, raw_v),
            )
        };
        if mu == mv {
            continue;
        }
        if let (Some(&ui), Some(&vi)) = (id_to_idx.get(&mu), id_to_idx.get(&mv)) {
            edges_set.insert((ui, vi));
            if edges_set.len() > MAX_LAYOUT_EDGES {
                return Err(LayoutError::TooManyEdges {
                    count: edges_set.len(),
                    max: MAX_LAYOUT_EDGES,
                });
            }
        }
    }

    let edges: Vec<(usize, usize)> = edges_set.into_iter().collect();
    Ok(LayoutGraph { nodes, edges })
}

fn map_up_into_set(
    ownership: &ContainerOwnership,
    sid: ShapeId,
    allowed: &BTreeSet<ShapeId>,
) -> Option<ShapeId> {
    let mut cur = sid;
    for _ in 0..=MAX_GROUP_DEPTH {
        if allowed.contains(&cur) {
            return Some(cur);
        }
        let Some(&p) = ownership.member_to_owner.get(&cur) else {
            return None;
        };
        cur = p;
    }
    None
}

fn shape_effective_size(page: &Page, sid: ShapeId) -> (f64, f64) {
    let Some(s) = page.shape(sid) else {
        return (1.0, 0.5);
    };
    let origin_xf = Xform2D { pin_x: 0.0, pin_y: 0.0, ..s.xform };
    let aabb = transformed_box_aabb(&shape_to_parent(&origin_xf), s.xform.width, s.xform.height);
    let w = (aabb[2] - aabb[0]).abs();
    let h = (aabb[3] - aabb[1]).abs();
    let w = if w.is_finite() { w.max(MIN_EFFECTIVE_SIDE_IN) } else { 1.0 };
    let h = if h.is_finite() { h.max(MIN_EFFECTIVE_SIDE_IN) } else { 0.5 };
    (w, h)
}

/// Computes the exact `(pin_x, pin_y)` needed to place `shape`'s page AABB center at `(cx, cy)`
/// without floating-point cancellation even if the shape started at extreme coordinates.
fn pin_for_aabb_center(xform: &Xform2D, cx: f64, cy: f64) -> (f64, f64) {
    let origin_xf = Xform2D { pin_x: 0.0, pin_y: 0.0, ..*xform };
    let aabb = transformed_box_aabb(&shape_to_parent(&origin_xf), xform.width, xform.height);
    let ox = (aabb[0] + aabb[2]) * 0.5;
    let oy = (aabb[1] + aabb[3]) * 0.5;
    (cx - ox, cy - oy)
}

fn move_node_or_container_to_center(
    page: &mut Page,
    sid: ShapeId,
    cx: f64,
    cy: f64,
    ownership: &ContainerOwnership,
) -> bool {
    if !cx.is_finite() || !cy.is_finite() {
        return false;
    }
    let Some(old_aabb) = shape_page_aabb(page, sid) else {
        return false;
    };
    let old_cx = (old_aabb[0] + old_aabb[2]) * 0.5;
    let old_cy = (old_aabb[1] + old_aabb[3]) * 0.5;
    let dx = cx - old_cx;
    let dy = cy - old_cy;
    if !dx.is_finite() || !dy.is_finite() {
        return false;
    }
    if dx.abs() <= CHANGE_EPS_IN && dy.abs() <= CHANGE_EPS_IN {
        return false;
    }

    if let Some(s) = page.shape_mut(sid) {
        let (npx, npy) = pin_for_aabb_center(&s.xform, cx, cy);
        if npx.is_finite() && npy.is_finite() {
            s.xform.pin_x = npx;
            s.xform.pin_y = npy;
        }
    }

    // Translate all owned recursive container members rigidly by `(dx, dy)`.
    if ownership.owner_to_members.contains_key(&sid) {
        let mut stack: Vec<(ShapeId, usize)> = ownership
            .owner_to_members
            .get(&sid)
            .map(|v| v.iter().copied().map(|m| (m, 1usize)).collect())
            .unwrap_or_default();
        let mut seen = BTreeSet::new();
        seen.insert(sid);
        while let Some((mid, depth)) = stack.pop() {
            if !seen.insert(mid) || depth > MAX_GROUP_DEPTH {
                continue;
            }
            if let Some(m) = page.shape_mut(mid) {
                if let Some(maabb) = {
                    let xf = shape_to_parent(&m.xform);
                    let b = transformed_box_aabb(&xf, m.xform.width, m.xform.height);
                    b.iter().all(|v| v.is_finite()).then_some(b)
                } {
                    let mcx = (maabb[0] + maabb[2]) * 0.5 + dx;
                    let mcy = (maabb[1] + maabb[3]) * 0.5 + dy;
                    let (npx, npy) = pin_for_aabb_center(&m.xform, mcx, mcy);
                    if npx.is_finite() && npy.is_finite() {
                        m.xform.pin_x = npx;
                        m.xform.pin_y = npy;
                    }
                }
            }
            if let Some(children) = ownership.owner_to_members.get(&mid) {
                for &ch in children {
                    stack.push((ch, depth + 1));
                }
            }
        }
    }
    true
}

/// Resizes a `Container` tightly around its members with `margin_in` padding.
fn fit_container_tight(page: &mut Page, container_id: ShapeId, margin_in: f64) -> bool {
    let margin = if margin_in.is_finite() && margin_in >= 0.0 {
        margin_in
    } else {
        DEFAULT_CONTAINER_MARGIN_IN
    };
    let members = match page.shape(container_id) {
        Some(s) => s.structure.members.clone(),
        None => return false,
    };
    if members.is_empty() {
        return false;
    }
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for mid in members {
        if let Some(b) = shape_page_aabb(page, mid) {
            min_x = min_x.min(b[0]);
            min_y = min_y.min(b[1]);
            max_x = max_x.max(b[2]);
            max_y = max_y.max(b[3]);
        }
    }
    if !(min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite()) {
        return false;
    }
    let cx0 = min_x - margin;
    let cy0 = min_y - margin;
    let new_w = ((max_x + margin) - cx0).max(0.25);
    let new_h = ((max_y + margin) - cy0).max(0.25);
    let new_px = cx0 + new_w * 0.5;
    let new_py = cy0 + new_h * 0.5;
    let Some(c) = page.shape_mut(container_id) else {
        return false;
    };
    let changed = (c.xform.width - new_w).abs() > CHANGE_EPS_IN
        || (c.xform.height - new_h).abs() > CHANGE_EPS_IN
        || (c.xform.pin_x - new_px).abs() > CHANGE_EPS_IN
        || (c.xform.pin_y - new_py).abs() > CHANGE_EPS_IN;
    if changed {
        c.xform.width = new_w;
        c.xform.height = new_h;
        c.xform.loc_pin_x = new_w * 0.5;
        c.xform.loc_pin_y = new_h * 0.5;
        c.xform.pin_x = new_px;
        c.xform.pin_y = new_py;
    }
    changed
}

// ── Layout Dispatch ──────────────────────────────────────────────────────────

fn compute_layout_centers(
    graph: &LayoutGraph,
    algo: LayoutAlgorithm,
    opts: LayoutOptions,
    page_w: f64,
    page_h: f64,
) -> Vec<(f64, f64)> {
    if graph.nodes.is_empty() {
        return Vec::new();
    }
    match algo {
        LayoutAlgorithm::Hierarchical(dir) => {
            layout_hierarchical(graph, dir, opts, page_w, page_h)
        }
        LayoutAlgorithm::Tree(dir) => layout_tree(graph, dir, opts, page_w, page_h),
        LayoutAlgorithm::Network => layout_network(graph, opts, page_w, page_h),
    }
}

// ── Algorithm 1: Sugiyama Hierarchical Layered Layout ────────────────────────

fn layout_hierarchical(
    graph: &LayoutGraph,
    dir: LayoutDir,
    opts: LayoutOptions,
    page_w: f64,
    page_h: f64,
) -> Vec<(f64, f64)> {
    let n = graph.nodes.len();
    let (layer_gap, node_gap) = if dir.is_vertical() {
        (opts.v_gap_in, opts.h_gap_in)
    } else {
        (opts.h_gap_in, opts.v_gap_in)
    };
    let primary_size = |i: usize| -> f64 {
        if dir.is_vertical() {
            graph.nodes[i].h
        } else {
            graph.nodes[i].w
        }
    };
    let cross_size = |i: usize| -> f64 {
        if dir.is_vertical() {
            graph.nodes[i].w
        } else {
            graph.nodes[i].h
        }
    };

    // Split into weakly connected components (deterministic ascending smallest node index).
    let components = weakly_connected_components(n, &graph.edges);
    let mut comp_boxes: Vec<(Vec<(usize, f64, f64)>, f64, f64)> = Vec::new();
    let mut singletons: Vec<usize> = Vec::new();

    for comp in components {
        if comp.len() == 1 {
            singletons.push(comp[0]);
            continue;
        }
        let (coords, comp_p, comp_c) =
            layout_hierarchical_component(graph, &comp, &primary_size, &cross_size, layer_gap, node_gap);
        comp_boxes.push((coords, comp_p, comp_c));
    }

    // Group singletons cleanly into a compact shelf/grid so isolated nodes never stretch wildly.
    if !singletons.is_empty() {
        let cols = if singletons.len() <= 6 {
            singletons.len()
        } else {
            (singletons.len() as f64).sqrt().ceil() as usize
        }
        .max(1);

        let mut rows: Vec<Vec<usize>> = Vec::new();
        for chunk in singletons.chunks(cols) {
            rows.push(chunk.to_vec());
        }
        let mut row_breadths = Vec::with_capacity(rows.len());
        let mut row_thicks = Vec::with_capacity(rows.len());
        let mut max_c = 0.0_f64;
        for row in &rows {
            let b: f64 = row.iter().map(|&u| cross_size(u)).sum::<f64>()
                + (row.len().saturating_sub(1) as f64) * node_gap;
            let t: f64 = row.iter().map(|&u| primary_size(u)).fold(0.0_f64, f64::max);
            max_c = max_c.max(b);
            row_breadths.push(b);
            row_thicks.push(t);
        }
        let mut coords = Vec::with_capacity(singletons.len());
        let mut p_cursor = 0.0;
        for (ri, row) in rows.iter().enumerate() {
            let p_center = p_cursor + row_thicks[ri] * 0.5;
            let mut c_cursor = (max_c - row_breadths[ri]) * 0.5;
            for &u in row {
                let cw = cross_size(u);
                coords.push((u, p_center, c_cursor + cw * 0.5));
                c_cursor += cw + node_gap;
            }
            p_cursor += row_thicks[ri] + layer_gap;
        }
        let total_p = (p_cursor - layer_gap).max(0.0);
        comp_boxes.push((coords, total_p, max_c));
    }

    // Pack all components cleanly side-by-side along the cross-axis.
    let comp_gap = node_gap.max(0.25);
    let mut placed_pc = vec![(0.0_f64, 0.0_f64); n];
    let mut c_offset = 0.0_f64;
    let mut total_p = 0.0_f64;

    for (ci, (coords, comp_p, comp_c)) in comp_boxes.into_iter().enumerate() {
        if ci > 0 {
            c_offset += comp_gap;
        }
        for (u, p, c) in coords {
            placed_pc[u] = (p, c_offset + c);
        }
        c_offset += comp_c;
        total_p = total_p.max(comp_p);
    }
    let total_c = c_offset;

    map_pc_to_page(&placed_pc, dir, total_p, total_c, opts.margin_in, page_w, page_h)
}

fn layout_hierarchical_component<F1, F2>(
    graph: &LayoutGraph,
    comp: &[usize],
    primary_size: &F1,
    cross_size: &F2,
    layer_gap: f64,
    node_gap: f64,
) -> (Vec<(usize, f64, f64)>, f64, f64)
where
    F1: Fn(usize) -> f64,
    F2: Fn(usize) -> f64,
{
    let m = comp.len();
    let mut global_to_local: BTreeMap<usize, usize> = BTreeMap::new();
    for (li, &g) in comp.iter().enumerate() {
        global_to_local.insert(g, li);
    }

    let mut local_edges: Vec<(usize, usize)> = Vec::new();
    for &(gu, gv) in &graph.edges {
        if let (Some(&u), Some(&v)) = (global_to_local.get(&gu), global_to_local.get(&gv)) {
            if u != v {
                local_edges.push((u, v));
            }
        }
    }
    local_edges.sort_unstable();
    local_edges.dedup();

    // Step 1: Iterative DFS cycle breaking (reverses back-edges without altering connector semantics).
    let dag_edges = break_cycles_dfs(m, &local_edges);

    // Step 2: Longest-path layering via deterministic Kahn topological sort.
    let layer_of = assign_longest_path_layers(m, &dag_edges);
    let num_layers = layer_of.iter().copied().max().unwrap_or(0) + 1;

    // Step 3: Optionally insert virtual dummy nodes for long edges spanning > 1 layer
    //         (bounded by MAX_DUMMY_NODES), then run bounded barycenter sweeps.
    let total_extra_dummies: usize = dag_edges
        .iter()
        .map(|&(u, v)| layer_of[v].saturating_sub(layer_of[u] + 1))
        .sum();
    let use_dummies = total_extra_dummies <= MAX_DUMMY_NODES;

    let total_nodes = if use_dummies { m + total_extra_dummies } else { m };
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); num_layers];
    for u in 0..m {
        layers[layer_of[u]].push(u);
    }

    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); total_nodes];
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); total_nodes];

    if use_dummies {
        let mut next_dummy = m;
        for &(u, v) in &dag_edges {
            let lu = layer_of[u];
            let lv = layer_of[v];
            if lv <= lu {
                continue;
            }
            let mut prev = u;
            for l in (lu + 1)..lv {
                let d = next_dummy;
                next_dummy += 1;
                layers[l].push(d);
                succs[prev].push(d);
                preds[d].push(prev);
                prev = d;
            }
            succs[prev].push(v);
            preds[v].push(prev);
        }
    } else {
        for &(u, v) in &dag_edges {
            if layer_of[v] > layer_of[u] {
                succs[u].push(v);
                preds[v].push(u);
            }
        }
    }

    // Bounded barycenter crossing minimization (alternating top-down & bottom-up sweeps).
    let mut pos = vec![0usize; total_nodes];
    for layer in &layers {
        for (i, &u) in layer.iter().enumerate() {
            pos[u] = i;
        }
    }

    for sweep in 0..MAX_BARYCENTER_SWEEPS {
        let mut changed = false;
        if sweep % 2 == 0 {
            for l in 1..num_layers {
                if reorder_layer_by_barycenter(&mut layers[l], &preds, &pos) {
                    changed = true;
                }
                for (i, &u) in layers[l].iter().enumerate() {
                    pos[u] = i;
                }
            }
        } else {
            for l in (0..num_layers.saturating_sub(1)).rev() {
                if reorder_layer_by_barycenter(&mut layers[l], &succs, &pos) {
                    changed = true;
                }
                for (i, &u) in layers[l].iter().enumerate() {
                    pos[u] = i;
                }
            }
        }
        if !changed && sweep >= 1 {
            break;
        }
    }

    // Step 4: Coordinate assignment — center each layer cleanly with guaranteed zero overlap.
    let mut real_layers: Vec<Vec<usize>> = Vec::with_capacity(num_layers);
    let mut layer_breadths: Vec<f64> = Vec::with_capacity(num_layers);
    let mut layer_thicks: Vec<f64> = Vec::with_capacity(num_layers);
    let mut max_breadth = 0.0_f64;

    for layer in &layers {
        let real: Vec<usize> = layer.iter().copied().filter(|&u| u < m).collect();
        if real.is_empty() {
            continue;
        }
        let breadth: f64 = real.iter().map(|&u| cross_size(comp[u])).sum::<f64>()
            + (real.len().saturating_sub(1) as f64) * node_gap;
        let thick: f64 = real.iter().map(|&u| primary_size(comp[u])).fold(0.0_f64, f64::max);
        max_breadth = max_breadth.max(breadth);
        real_layers.push(real);
        layer_breadths.push(breadth);
        layer_thicks.push(thick);
    }

    let mut coords = Vec::with_capacity(m);
    let mut p_cursor = 0.0_f64;
    for (li, real) in real_layers.iter().enumerate() {
        let p_center = p_cursor + layer_thicks[li] * 0.5;
        let mut c_cursor = (max_breadth - layer_breadths[li]) * 0.5;
        for &u in real {
            let g = comp[u];
            let cw = cross_size(g);
            coords.push((g, p_center, c_cursor + cw * 0.5));
            c_cursor += cw + node_gap;
        }
        p_cursor += layer_thicks[li] + layer_gap;
    }
    let total_p = (p_cursor - layer_gap).max(0.0);
    (coords, total_p, max_breadth)
}

/// Iterative DFS feedback-arc cycle breaker: reverses back-edges without stack overflow.
fn break_cycles_dfs(n: usize, edges: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut in_deg = vec![0usize; n];
    for &(u, v) in edges {
        if u < n && v < n && u != v {
            adj[u].push(v);
            in_deg[v] += 1;
        }
    }
    for list in &mut adj {
        list.sort_unstable();
        list.dedup();
    }

    // Visit zero-in-degree roots first, then remaining nodes in deterministic order.
    let mut start_order: Vec<usize> = (0..n).filter(|&u| in_deg[u] == 0).collect();
    for u in 0..n {
        if in_deg[u] > 0 {
            start_order.push(u);
        }
    }

    let mut state = vec![0u8; n]; // 0 = unvisited, 1 = on stack, 2 = finished
    let mut reversed_edges: BTreeSet<(usize, usize)> = BTreeSet::new();

    for root in start_order {
        if state[root] != 0 {
            continue;
        }
        state[root] = 1;
        let mut stack: Vec<(usize, usize)> = vec![(root, 0)];
        while let Some((u, next_idx)) = stack.last_mut() {
            let u_val = *u;
            if *next_idx < adj[u_val].len() {
                let v = adj[u_val][*next_idx];
                *next_idx += 1;
                match state[v] {
                    0 => {
                        state[v] = 1;
                        stack.push((v, 0));
                    }
                    1 => {
                        // Back-edge to ancestor on current DFS stack: mark for reversal.
                        reversed_edges.insert((u_val, v));
                    }
                    _ => {}
                }
            } else {
                state[u_val] = 2;
                stack.pop();
            }
        }
    }

    let mut dag: BTreeSet<(usize, usize)> = BTreeSet::new();
    for &(u, v) in edges {
        if u >= n || v >= n || u == v {
            continue;
        }
        if reversed_edges.contains(&(u, v)) {
            dag.insert((v, u));
        } else {
            dag.insert((u, v));
        }
    }

    // Safety pass: verify acyclicity (e.g. if reversing created a 2-cycle with an existing edge).
    // Remove any remaining back-edge greedily using DFS finish order.
    let mut out: Vec<(usize, usize)> = dag.into_iter().collect();
    if has_cycle_kahn(n, &out) {
        let mut adj2: Vec<Vec<usize>> = vec![Vec::new(); n];
        for &(u, v) in &out {
            adj2[u].push(v);
        }
        let mut st = vec![0u8; n];
        let mut drop_set: BTreeSet<(usize, usize)> = BTreeSet::new();
        for root in 0..n {
            if st[root] != 0 {
                continue;
            }
            st[root] = 1;
            let mut stack = vec![(root, 0usize)];
            while let Some((u, idx)) = stack.last_mut() {
                let uv = *u;
                if *idx < adj2[uv].len() {
                    let v = adj2[uv][*idx];
                    *idx += 1;
                    if st[v] == 0 {
                        st[v] = 1;
                        stack.push((v, 0));
                    } else if st[v] == 1 {
                        drop_set.insert((uv, v));
                    }
                } else {
                    st[uv] = 2;
                    stack.pop();
                }
            }
        }
        out.retain(|e| !drop_set.contains(e));
    }
    out
}

fn has_cycle_kahn(n: usize, edges: &[(usize, usize)]) -> bool {
    let mut in_deg = vec![0usize; n];
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &(u, v) in edges {
        adj[u].push(v);
        in_deg[v] += 1;
    }
    let mut q = VecDeque::new();
    for (u, &deg) in in_deg.iter().enumerate() {
        if deg == 0 {
            q.push_back(u);
        }
    }
    let mut visited = 0usize;
    while let Some(u) = q.pop_front() {
        visited += 1;
        for &v in &adj[u] {
            in_deg[v] = in_deg[v].saturating_sub(1);
            if in_deg[v] == 0 {
                q.push_back(v);
            }
        }
    }
    visited < n
}

fn assign_longest_path_layers(n: usize, dag_edges: &[(usize, usize)]) -> Vec<usize> {
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut in_deg = vec![0usize; n];
    for &(u, v) in dag_edges {
        if u < n && v < n && u != v {
            adj[u].push(v);
            in_deg[v] += 1;
        }
    }

    let mut heap: BinaryHeap<Reverse<usize>> = BinaryHeap::new();
    for (u, &deg) in in_deg.iter().enumerate() {
        if deg == 0 {
            heap.push(Reverse(u));
        }
    }

    let mut layer = vec![0usize; n];
    while let Some(Reverse(u)) = heap.pop() {
        let next_layer = layer[u].saturating_add(1);
        for &v in &adj[u] {
            if next_layer > layer[v] {
                layer[v] = next_layer;
            }
            in_deg[v] = in_deg[v].saturating_sub(1);
            if in_deg[v] == 0 {
                heap.push(Reverse(v));
            }
        }
    }
    layer
}

fn reorder_layer_by_barycenter(
    layer: &mut [usize],
    neighbors: &[Vec<usize>],
    pos: &[usize],
) -> bool {
    if layer.len() <= 1 {
        return false;
    }
    let before: Vec<usize> = layer.to_vec();
    let mut keyed: Vec<(f64, usize)> = Vec::with_capacity(layer.len());
    for (idx, &u) in layer.iter().enumerate() {
        let nb = &neighbors[u];
        let key = if nb.is_empty() {
            idx as f64
        } else {
            let sum: f64 = nb.iter().map(|&v| pos[v] as f64).sum();
            sum / (nb.len() as f64)
        };
        keyed.push((key, u));
    }
    keyed.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (slot, (_, u)) in layer.iter_mut().zip(keyed.into_iter()) {
        *slot = u;
    }
    layer != before.as_slice()
}

fn weakly_connected_components(n: usize, edges: &[(usize, usize)]) -> Vec<Vec<usize>> {
    let mut undir: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &(u, v) in edges {
        if u < n && v < n && u != v {
            undir[u].push(v);
            undir[v].push(u);
        }
    }
    for list in &mut undir {
        list.sort_unstable();
        list.dedup();
    }

    let mut visited = vec![false; n];
    let mut comps = Vec::new();
    let mut q = VecDeque::new();

    for start in 0..n {
        if visited[start] {
            continue;
        }
        visited[start] = true;
        q.push_back(start);
        let mut comp = Vec::new();
        while let Some(u) = q.pop_front() {
            comp.push(u);
            for &v in &undir[u] {
                if !visited[v] {
                    visited[v] = true;
                    q.push_back(v);
                }
            }
        }
        comp.sort_unstable();
        comps.push(comp);
    }
    comps
}

// ── Algorithm 2: Compact Reingold-Tilford Tree / Org-Chart Layout ────────────

fn layout_tree(
    graph: &LayoutGraph,
    dir: LayoutDir,
    opts: LayoutOptions,
    page_w: f64,
    page_h: f64,
) -> Vec<(f64, f64)> {
    let n = graph.nodes.len();
    let (layer_gap, node_gap) = if dir.is_vertical() {
        (opts.v_gap_in, opts.h_gap_in)
    } else {
        (opts.h_gap_in, opts.v_gap_in)
    };
    let primary_size = |i: usize| -> f64 {
        if dir.is_vertical() {
            graph.nodes[i].h
        } else {
            graph.nodes[i].w
        }
    };
    let cross_size = |i: usize| -> f64 {
        if dir.is_vertical() {
            graph.nodes[i].w
        } else {
            graph.nodes[i].h
        }
    };

    // 1. Extract a deterministic minimum-depth spanning forest covering all `n` nodes.
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut in_deg = vec![0usize; n];
    for &(u, v) in &graph.edges {
        if u < n && v < n && u != v {
            adj[u].push(v);
            in_deg[v] += 1;
        }
    }
    for list in &mut adj {
        list.sort_unstable();
        list.dedup();
    }

    let mut visited = vec![false; n];
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut depth = vec![0usize; n];
    let mut roots: Vec<usize> = Vec::new();

    // Seed roots with zero in-degree first, then any remaining cycle components.
    let mut candidates: Vec<usize> = (0..n).filter(|&u| in_deg[u] == 0).collect();
    for u in 0..n {
        if in_deg[u] > 0 {
            candidates.push(u);
        }
    }

    let mut q = VecDeque::new();
    for start in candidates {
        if visited[start] {
            continue;
        }
        visited[start] = true;
        roots.push(start);
        depth[start] = 0;
        q.push_back(start);
        while let Some(u) = q.pop_front() {
            for &v in &adj[u] {
                if !visited[v] {
                    visited[v] = true;
                    depth[v] = depth[u] + 1;
                    children[u].push(v);
                    q.push_back(v);
                }
            }
        }
    }

    // 2. Compute uniform primary thickness per tree depth so all siblings/cousins align cleanly.
    let max_depth = depth.iter().copied().max().unwrap_or(0);
    let mut level_thick = vec![0.0_f64; max_depth + 1];
    for u in 0..n {
        level_thick[depth[u]] = level_thick[depth[u]].max(primary_size(u));
    }
    let mut level_center_p = vec![0.0_f64; max_depth + 1];
    let mut p_cursor = 0.0_f64;
    for d in 0..=max_depth {
        level_center_p[d] = p_cursor + level_thick[d] * 0.5;
        p_cursor += level_thick[d] + layer_gap;
    }
    let total_p = (p_cursor - layer_gap).max(0.0);

    // 3. Build iterative post-order over the forest for bottom-up contour merging.
    let mut post_order: Vec<usize> = Vec::with_capacity(n);
    for &r in &roots {
        let mut stack = vec![(r, false)];
        while let Some((u, expanded)) = stack.pop() {
            if expanded {
                post_order.push(u);
            } else {
                stack.push((u, true));
                for &c in children[u].iter().rev() {
                    stack.push((c, false));
                }
            }
        }
    }

    let mut rel_c = vec![0.0_f64; n];
    // Deepest-first contours (`contour[len - 1 - d] + contour_off[u]` is relative depth `d`),
    // merged small-to-large with `std::mem::take` for O(N) time and O(N) peak memory even on
    // 4,096-node chains.
    let mut left_contour: Vec<Vec<f64>> = vec![Vec::new(); n];
    let mut right_contour: Vec<Vec<f64>> = vec![Vec::new(); n];
    let mut contour_off = vec![0.0_f64; n];

    for &u in &post_order {
        let half_w = cross_size(u) * 0.5;
        let ch = &children[u];
        if ch.is_empty() {
            left_contour[u] = vec![-half_w];
            right_contour[u] = vec![half_w];
            contour_off[u] = 0.0;
            continue;
        }

        let first_c = ch[0];
        let mut ml = std::mem::take(&mut left_contour[first_c]);
        let mut mr = std::mem::take(&mut right_contour[first_c]);
        let mut m_off = contour_off[first_c];

        if ch.len() == 1 {
            // Fast path for unary chains: O(1) push with zero shifts or copies.
            rel_c[first_c] = 0.0;
            ml.push(-half_w - m_off);
            mr.push(half_w - m_off);
            left_contour[u] = ml;
            right_contour[u] = mr;
            contour_off[u] = m_off;
            continue;
        }

        let mut offsets = vec![0.0_f64; ch.len()];
        for i in 1..ch.len() {
            let ci = ch[i];
            let cl = std::mem::take(&mut left_contour[ci]);
            let cr = std::mem::take(&mut right_contour[ci]);
            let c_off = contour_off[ci];

            let ml_len = ml.len();
            let cl_len = cl.len();
            let overlap = ml_len.min(cl_len);
            let mut shift = f64::NEG_INFINITY;
            for d in 0..overlap {
                let r_val = mr[ml_len - 1 - d] + m_off;
                let l_val = cl[cl_len - 1 - d] + c_off;
                let req = r_val + node_gap - l_val;
                if req > shift {
                    shift = req;
                }
            }
            if !shift.is_finite() {
                shift = 0.0;
            }
            offsets[i] = shift;

            // Small-to-large merge: always mutate the longer contour in O(min(ml_len, cl_len)).
            if ml_len >= cl_len {
                let delta = c_off + shift - m_off;
                for d in 0..cl_len {
                    let mi = ml_len - 1 - d;
                    let ci_idx = cl_len - 1 - d;
                    ml[mi] = ml[mi].min(cl[ci_idx] + delta);
                    mr[mi] = mr[mi].max(cr[ci_idx] + delta);
                }
            } else {
                let new_off = c_off + shift;
                let delta = m_off - new_off;
                let mut nl = cl;
                let mut nr = cr;
                for d in 0..ml_len {
                    let ni = cl_len - 1 - d;
                    let mi = ml_len - 1 - d;
                    nl[ni] = nl[ni].min(ml[mi] + delta);
                    nr[ni] = nr[ni].max(mr[mi] + delta);
                }
                ml = nl;
                mr = nr;
                m_off = new_off;
            }
        }

        // Center parent at exact midpoint of its first and last child.
        let mid = (offsets[0] + offsets[ch.len() - 1]) * 0.5;
        for (i, &c) in ch.iter().enumerate() {
            rel_c[c] = offsets[i] - mid;
        }
        m_off -= mid;
        ml.push(-half_w - m_off);
        mr.push(half_w - m_off);
        left_contour[u] = ml;
        right_contour[u] = mr;
        contour_off[u] = m_off;
    }

    // 4. Pack distinct forest roots cleanly side-by-side (non-interleaving subtree bboxes).
    let forest_gap = node_gap.max(0.25) * 1.25;
    let mut abs_c = vec![0.0_f64; n];
    let mut c_cursor = 0.0_f64;

    for (ri, &r) in roots.iter().enumerate() {
        let rl = std::mem::take(&mut left_contour[r]);
        let rr = std::mem::take(&mut right_contour[r]);
        let r_off = contour_off[r];
        let min_l = rl.iter().copied().fold(f64::INFINITY, f64::min) + r_off;
        let max_r = rr.iter().copied().fold(f64::NEG_INFINITY, f64::max) + r_off;
        let min_l = if min_l.is_finite() { min_l } else { -cross_size(r) * 0.5 };
        let max_r = if max_r.is_finite() { max_r } else { cross_size(r) * 0.5 };

        if ri > 0 {
            c_cursor += forest_gap;
        }
        let root_c = c_cursor - min_l;
        c_cursor = root_c + max_r;

        // Iterative top-down propagation of absolute cross-axis coordinates.
        abs_c[r] = root_c;
        let mut stack = vec![r];
        while let Some(u) = stack.pop() {
            let uc = abs_c[u];
            for &c in &children[u] {
                abs_c[c] = uc + rel_c[c];
                stack.push(c);
            }
        }
    }

    let total_c = c_cursor.max(0.0);
    let mut placed_pc = vec![(0.0_f64, 0.0_f64); n];
    for u in 0..n {
        placed_pc[u] = (level_center_p[depth[u]], abs_c[u]);
    }

    map_pc_to_page(&placed_pc, dir, total_p, total_c, opts.margin_in, page_w, page_h)
}

/// Maps canonical `(primary, cross)` centers into Visio Y-up page inches for all 4 directions.
fn map_pc_to_page(
    placed_pc: &[(f64, f64)],
    dir: LayoutDir,
    total_p: f64,
    total_c: f64,
    margin: f64,
    page_w: f64,
    page_h: f64,
) -> Vec<(f64, f64)> {
    let mut out = Vec::with_capacity(placed_pc.len());
    match dir {
        LayoutDir::TopToBottom => {
            let origin_x = ((page_w - total_c) * 0.5).max(margin);
            let top_y = (page_h - margin).max(margin + total_p);
            for &(p, c) in placed_pc {
                out.push((origin_x + c, top_y - p));
            }
        }
        LayoutDir::BottomToTop => {
            let origin_x = ((page_w - total_c) * 0.5).max(margin);
            let bottom_y = margin;
            for &(p, c) in placed_pc {
                out.push((origin_x + c, bottom_y + p));
            }
        }
        LayoutDir::LeftToRight => {
            let left_x = margin;
            let origin_y = ((page_h - total_c) * 0.5).max(margin);
            for &(p, c) in placed_pc {
                out.push((left_x + p, origin_y + (total_c - c)));
            }
        }
        LayoutDir::RightToLeft => {
            let right_x = (page_w - margin).max(margin + total_p);
            let origin_y = ((page_h - total_c) * 0.5).max(margin);
            for &(p, c) in placed_pc {
                out.push((right_x - p, origin_y + (total_c - c)));
            }
        }
    }
    out
}

// ── Algorithm 3: Deterministic Fruchterman-Reingold Force-Directed Network ───

fn layout_network(
    graph: &LayoutGraph,
    opts: LayoutOptions,
    page_w: f64,
    page_h: f64,
) -> Vec<(f64, f64)> {
    let n = graph.nodes.len();
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        let w = graph.nodes[0].w;
        let h = graph.nodes[0].h;
        let cx = (page_w * 0.5).max(opts.margin_in + w * 0.5);
        let cy = (page_h * 0.5).max(opts.margin_in + h * 0.5);
        return vec![(cx, cy)];
    }

    let pad_x = opts.h_gap_in.max(0.05);
    let pad_y = opts.v_gap_in.max(0.05);
    let avg_w: f64 = graph.nodes.iter().map(|nd| nd.w).sum::<f64>() / (n as f64);
    let avg_h: f64 = graph.nodes.iter().map(|nd| nd.h).sum::<f64>() / (n as f64);
    let avg_size = avg_w.max(avg_h).max(0.25);
    let k = ((avg_size + pad_x.max(pad_y)) * 1.25).clamp(0.4, 8.0);

    // Build deduplicated undirected edges for spring attraction.
    let mut undir_set: BTreeSet<(usize, usize)> = BTreeSet::new();
    for &(u, v) in &graph.edges {
        if u < n && v < n && u != v {
            let pair = if u < v { (u, v) } else { (v, u) };
            undir_set.insert(pair);
        }
    }
    let undir_edges: Vec<(usize, usize)> = undir_set.into_iter().collect();

    // Deterministic golden-angle spiral initialization (zero duplicate positions).
    const GOLDEN_ANGLE: f64 = 2.399_963_229_728_653;
    let mut pos: Vec<(f64, f64)> = Vec::with_capacity(n);
    for i in 0..n {
        let r = k * 0.55 * ((i as f64) + 1.0).sqrt();
        let theta = (i as f64) * GOLDEN_ANGLE;
        pos.push((r * theta.cos(), r * theta.sin()));
    }

    let radii: Vec<f64> = graph
        .nodes
        .iter()
        .map(|nd| 0.5 * nd.w.hypot(nd.h))
        .collect();

    let side = ((n as f64).sqrt() * k * 1.1).max(2.0);
    let initial_temp = (side * 0.25).max(k);
    let use_grid = n > 192;
    let cell_size = (k * 3.0).max(1.0);

    let mut disp = vec![(0.0_f64, 0.0_f64); n];

    for iter in 0..MAX_FORCE_ITERATIONS {
        let temp = initial_temp * (1.0 - (iter as f64) / (MAX_FORCE_ITERATIONS as f64));
        if temp <= 1e-6 {
            break;
        }
        for d in &mut disp {
            *d = (0.0, 0.0);
        }

        // 1. Repulsive forces (exact O(n^2) for n <= 192; deterministic spatial grid for larger graphs).
        if !use_grid {
            for i in 0..n {
                for j in (i + 1)..n {
                    apply_repulsion(&pos, &radii, k, i, j, &mut disp);
                }
            }
        } else {
            let mut grid: BTreeMap<(i64, i64), Vec<usize>> = BTreeMap::new();
            for (i, &(x, y)) in pos.iter().enumerate() {
                let cx = (x / cell_size).floor().clamp(-1e9, 1e9) as i64;
                let cy = (y / cell_size).floor().clamp(-1e9, 1e9) as i64;
                grid.entry((cx, cy)).or_default().push(i);
            }
            for (&(cx, cy), bucket) in &grid {
                // Pairs within the same cell.
                for a in 0..bucket.len() {
                    for b in (a + 1)..bucket.len() {
                        apply_repulsion(&pos, &radii, k, bucket[a], bucket[b], &mut disp);
                    }
                }
                // Pairs with half-neighborhood cells so every pair is visited once.
                for &(dx, dy) in &[(1, 0), (-1, 1), (0, 1), (1, 1)] {
                    if let Some(other) = grid.get(&(cx + dx, cy + dy)) {
                        for &i in bucket {
                            for &j in other {
                                apply_repulsion(&pos, &radii, k, i, j, &mut disp);
                            }
                        }
                    }
                }
            }
        }

        // 2. Attractive spring forces along edges.
        let max_attr = 8.0 * k;
        for &(u, v) in &undir_edges {
            let dx = pos[u].0 - pos[v].0;
            let dy = pos[u].1 - pos[v].1;
            let dist = dx.hypot(dy);
            if dist > 1e-6 && dist.is_finite() {
                let f = ((dist * dist) / k).min(max_attr);
                let fx = (dx / dist) * f;
                let fy = (dy / dist) * f;
                disp[u].0 -= fx;
                disp[u].1 -= fy;
                disp[v].0 += fx;
                disp[v].1 += fy;
            }
        }

        // 3. Mild gravity keeps disconnected islands compact around the origin.
        let grav = 0.04;
        for i in 0..n {
            disp[i].0 -= pos[i].0 * grav;
            disp[i].1 -= pos[i].1 * grav;
        }

        // 4. Temperature-bounded integration with strict finite guard.
        let mut max_step = 0.0_f64;
        for i in 0..n {
            let (dx, dy) = disp[i];
            let len = dx.hypot(dy);
            if len > 1e-9 && len.is_finite() {
                let step = len.min(temp);
                let nx = pos[i].0 + (dx / len) * step;
                let ny = pos[i].1 + (dy / len) * step;
                if nx.is_finite() && ny.is_finite() {
                    pos[i] = (nx, ny);
                    max_step = max_step.max(step);
                }
            }
        }
        if max_step < 1e-4 {
            break;
        }
    }

    // Check whether the total shape footprint can comfortably fit within the page bounds.
    let margin = opts.margin_in;
    let avail_w = (page_w - 2.0 * margin).max(0.0);
    let avail_h = (page_h - 2.0 * margin).max(0.0);
    let max_node_w = graph.nodes.iter().map(|nd| nd.w).fold(0.0_f64, f64::max);
    let max_node_h = graph.nodes.iter().map(|nd| nd.h).fold(0.0_f64, f64::max);
    let padded_area: f64 = graph
        .nodes
        .iter()
        .map(|nd| (nd.w + pad_x) * (nd.h + pad_y))
        .sum();
    let fits_page_budget = avail_w >= max_node_w
        && avail_h >= max_node_h
        && padded_area * 1.25 <= avail_w * avail_h;

    if fits_page_budget {
        // Fit initial FR coordinates softly into the page box before overlap separation.
        fit_centers_into_box(&mut pos, &graph.nodes, margin, page_w - margin, margin, page_h - margin);
        let page_bounds = Some([margin, margin, page_w - margin, page_h - margin]);
        if !separate_overlaps_sweep(&mut pos, &graph.nodes, pad_x, pad_y, page_bounds) {
            // Clamping prevented full convergence; relax outer page bound to guarantee zero overlap.
            separate_overlaps_unbounded(&mut pos, &graph.nodes, pad_x, pad_y);
            position_network_on_page(&mut pos, &graph.nodes, margin, page_w, page_h);
        }
    } else {
        separate_overlaps_unbounded(&mut pos, &graph.nodes, pad_x, pad_y);
        position_network_on_page(&mut pos, &graph.nodes, margin, page_w, page_h);
    }

    pos
}

#[inline]
fn apply_repulsion(
    pos: &[(f64, f64)],
    radii: &[f64],
    k: f64,
    i: usize,
    j: usize,
    disp: &mut [(f64, f64)],
) {
    let mut dx = pos[i].0 - pos[j].0;
    let mut dy = pos[i].1 - pos[j].1;
    let dist_sq = dx * dx + dy * dy;
    let dist = if dist_sq < 1e-8 || !dist_sq.is_finite() {
        // Deterministic tie-break vector for coincident points.
        let angle = ((i.wrapping_mul(31) ^ j.wrapping_mul(17)) as f64) * 0.618_033_988_75;
        dx = angle.cos() * 1e-4;
        dy = angle.sin() * 1e-4;
        1e-4
    } else {
        dist_sq.sqrt()
    };
    let eff_dist = (dist - (radii[i] + radii[j]) * 0.45).max(0.05);
    let f = ((k * k) / eff_dist).min(12.0 * k);
    let fx = (dx / dist) * f;
    let fy = (dy / dist) * f;
    if fx.is_finite() && fy.is_finite() {
        disp[i].0 += fx;
        disp[i].1 += fy;
        disp[j].0 -= fx;
        disp[j].1 -= fy;
    }
}

fn fit_centers_into_box(
    pos: &mut [(f64, f64)],
    nodes: &[LayoutNode],
    x_min: f64,
    x_max: f64,
    y_min: f64,
    y_max: f64,
) {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (p, nd) in pos.iter().zip(nodes.iter()) {
        min_x = min_x.min(p.0 - nd.w * 0.5);
        max_x = max_x.max(p.0 + nd.w * 0.5);
        min_y = min_y.min(p.1 - nd.h * 0.5);
        max_y = max_y.max(p.1 + nd.h * 0.5);
    }
    let bw = (max_x - min_x).max(1e-6);
    let bh = (max_y - min_y).max(1e-6);
    let avail_w = (x_max - x_min).max(1e-6);
    let avail_h = (y_max - y_min).max(1e-6);
    let scale = (avail_w / bw).min(avail_h / bh).min(1.0);
    let src_cx = (min_x + max_x) * 0.5;
    let src_cy = (min_y + max_y) * 0.5;
    let dst_cx = (x_min + x_max) * 0.5;
    let dst_cy = (y_min + y_max) * 0.5;

    for (p, nd) in pos.iter_mut().zip(nodes.iter()) {
        let lo_x = x_min + nd.w * 0.5;
        let hi_x = (x_max - nd.w * 0.5).max(lo_x);
        let lo_y = y_min + nd.h * 0.5;
        let hi_y = (y_max - nd.h * 0.5).max(lo_y);
        p.0 = (dst_cx + (p.0 - src_cx) * scale).clamp(lo_x, hi_x);
        p.1 = (dst_cy + (p.1 - src_cy) * scale).clamp(lo_y, hi_y);
    }
}

/// Sweep-and-prune iterative AABB overlap resolver. Returns `true` when zero overlaps remain.
fn separate_overlaps_sweep(
    pos: &mut [(f64, f64)],
    nodes: &[LayoutNode],
    pad_x: f64,
    pad_y: f64,
    clamp_bounds: Option<[f64; 4]>,
) -> bool {
    let n = pos.len();
    if n <= 1 {
        return true;
    }
    let mut order: Vec<usize> = (0..n).collect();
    let mut delta = vec![(0.0_f64, 0.0_f64); n];

    for _pass in 0..MAX_OVERLAP_PASSES {
        order.sort_by(|&a, &b| {
            let la = pos[a].0 - nodes[a].w * 0.5;
            let lb = pos[b].0 - nodes[b].w * 0.5;
            la.total_cmp(&lb).then_with(|| a.cmp(&b))
        });

        for d in &mut delta {
            *d = (0.0, 0.0);
        }
        let mut any_overlap = false;

        for idx_a in 0..n {
            let i = order[idx_a];
            let right_i = pos[i].0 + nodes[i].w * 0.5 + pad_x;
            for &j in &order[(idx_a + 1)..] {
                let left_j = pos[j].0 - nodes[j].w * 0.5;
                if left_j >= right_i {
                    break;
                }
                let dx = pos[j].0 - pos[i].0;
                let dy = pos[j].1 - pos[i].1;
                let need_x = (nodes[i].w + nodes[j].w) * 0.5 + pad_x;
                let need_y = (nodes[i].h + nodes[j].h) * 0.5 + pad_y;
                let ox = need_x - dx.abs();
                let oy = need_y - dy.abs();
                if ox > 1e-6 && oy > 1e-6 {
                    any_overlap = true;
                    if ox <= oy {
                        let sign = if dx > 1e-9 || (dx.abs() <= 1e-9 && i < j) {
                            1.0
                        } else {
                            -1.0
                        };
                        let push = (ox * 0.5) + 1e-3;
                        delta[i].0 -= sign * push;
                        delta[j].0 += sign * push;
                    } else {
                        let sign = if dy > 1e-9 || (dy.abs() <= 1e-9 && i < j) {
                            1.0
                        } else {
                            -1.0
                        };
                        let push = (oy * 0.5) + 1e-3;
                        delta[i].1 -= sign * push;
                        delta[j].1 += sign * push;
                    }
                }
            }
        }

        if !any_overlap {
            return true;
        }

        for i in 0..n {
            let mut nx = pos[i].0 + delta[i].0;
            let mut ny = pos[i].1 + delta[i].1;
            if let Some(b) = clamp_bounds {
                let lo_x = b[0] + nodes[i].w * 0.5;
                let hi_x = (b[2] - nodes[i].w * 0.5).max(lo_x);
                let lo_y = b[1] + nodes[i].h * 0.5;
                let hi_y = (b[3] - nodes[i].h * 0.5).max(lo_y);
                nx = nx.clamp(lo_x, hi_x);
                ny = ny.clamp(lo_y, hi_y);
            }
            if nx.is_finite() && ny.is_finite() {
                pos[i] = (nx, ny);
            }
        }
    }

    // Final verification pass.
    !has_any_overlap(pos, nodes, 0.0, 0.0)
}

fn separate_overlaps_unbounded(
    pos: &mut [(f64, f64)],
    nodes: &[LayoutNode],
    pad_x: f64,
    pad_y: f64,
) {
    if separate_overlaps_sweep(pos, nodes, pad_x, pad_y, None) {
        return;
    }
    // Guaranteed deterministic scanline fallback: resolves any residual overlap in a single pass.
    let n = pos.len();
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| {
        pos[a]
            .0
            .total_cmp(&pos[b].0)
            .then_with(|| pos[a].1.total_cmp(&pos[b].1))
            .then_with(|| a.cmp(&b))
    });
    for idx_b in 1..n {
        let j = order[idx_b];
        let mut min_x_for_j = pos[j].0;
        for &i in &order[..idx_b] {
            let dy = (pos[j].1 - pos[i].1).abs();
            let need_y = (nodes[i].h + nodes[j].h) * 0.5 + pad_y;
            if dy < need_y - 1e-6 {
                let req_x = pos[i].0 + (nodes[i].w + nodes[j].w) * 0.5 + pad_x + 1e-3;
                if req_x > min_x_for_j {
                    min_x_for_j = req_x;
                }
            }
        }
        if min_x_for_j.is_finite() {
            pos[j].0 = min_x_for_j;
        }
    }
}

fn has_any_overlap(pos: &[(f64, f64)], nodes: &[LayoutNode], pad_x: f64, pad_y: f64) -> bool {
    let n = pos.len();
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| {
        (pos[a].0 - nodes[a].w * 0.5)
            .total_cmp(&(pos[b].0 - nodes[b].w * 0.5))
            .then_with(|| a.cmp(&b))
    });
    for idx_a in 0..n {
        let i = order[idx_a];
        let right_i = pos[i].0 + nodes[i].w * 0.5 + pad_x;
        for &j in &order[(idx_a + 1)..] {
            let left_j = pos[j].0 - nodes[j].w * 0.5;
            if left_j >= right_i {
                break;
            }
            let ox = (nodes[i].w + nodes[j].w) * 0.5 + pad_x - (pos[j].0 - pos[i].0).abs();
            let oy = (nodes[i].h + nodes[j].h) * 0.5 + pad_y - (pos[j].1 - pos[i].1).abs();
            if ox > 1e-6 && oy > 1e-6 {
                return true;
            }
        }
    }
    false
}

fn position_network_on_page(
    pos: &mut [(f64, f64)],
    nodes: &[LayoutNode],
    margin: f64,
    page_w: f64,
    page_h: f64,
) {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (p, nd) in pos.iter().zip(nodes.iter()) {
        min_x = min_x.min(p.0 - nd.w * 0.5);
        max_x = max_x.max(p.0 + nd.w * 0.5);
        min_y = min_y.min(p.1 - nd.h * 0.5);
        max_y = max_y.max(p.1 + nd.h * 0.5);
    }
    if !(min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite()) {
        return;
    }
    let bw = max_x - min_x;
    let bh = max_y - min_y;
    let target_x0 = ((page_w - bw) * 0.5).max(margin);
    let target_y0 = ((page_h - bh) * 0.5).max(margin);
    let dx = target_x0 - min_x;
    let dy = target_y0 - min_y;
    for p in pos.iter_mut() {
        p.0 += dx;
        p.1 += dy;
    }
}

// ── Shared Post-Edit, Container, Rerouting & Diff Helpers ────────────────────

fn shift_shape_and_unselected_members(
    page: &mut Page,
    sid: ShapeId,
    dx: f64,
    dy: f64,
    selected_set: &BTreeSet<ShapeId>,
    ownership: &ContainerOwnership,
    moved: &mut BTreeSet<ShapeId>,
) {
    if let Some(s) = page.shape_mut(sid) {
        let npx = s.xform.pin_x + dx;
        let npy = s.xform.pin_y + dy;
        if npx.is_finite() && npy.is_finite() {
            s.xform.pin_x = npx;
            s.xform.pin_y = npy;
            moved.insert(sid);
        } else {
            return;
        }
    }
    if ownership.owner_to_members.contains_key(&sid) {
        let mut stack: Vec<(ShapeId, usize)> = ownership
            .owner_to_members
            .get(&sid)
            .map(|v| v.iter().copied().map(|m| (m, 1usize)).collect())
            .unwrap_or_default();
        let mut seen = BTreeSet::new();
        seen.insert(sid);
        while let Some((mid, depth)) = stack.pop() {
            if !seen.insert(mid) || depth > MAX_GROUP_DEPTH || selected_set.contains(&mid) {
                continue;
            }
            if !is_shape_move_locked(page, mid) {
                if let Some(m) = page.shape_mut(mid) {
                    let npx = m.xform.pin_x + dx;
                    let npy = m.xform.pin_y + dy;
                    if npx.is_finite() && npy.is_finite() {
                        m.xform.pin_x = npx;
                        m.xform.pin_y = npy;
                        moved.insert(mid);
                    }
                }
            }
            if let Some(children) = ownership.owner_to_members.get(&mid) {
                for &ch in children {
                    stack.push((ch, depth + 1));
                }
            }
        }
    }
}

fn finalize_post_edit(
    orig_page: &Page,
    work_page: &mut Page,
    moved: &BTreeSet<ShapeId>,
) -> Vec<DiagramOp> {
    if moved.is_empty() {
        return Vec::new();
    }

    // Auto-expand any enclosing container whose member moved/resized.
    let containers: Vec<(ShapeId, f64)> = work_page
        .shapes
        .iter()
        .filter_map(|s| {
            let margin = match s.structure.kind {
                StructureKind::Container { margin_in, .. } => margin_in,
                StructureKind::Swimlane { .. } | StructureKind::List { .. } => {
                    DEFAULT_CONTAINER_MARGIN_IN
                }
                _ => return None,
            };
            if s.structure.members.iter().any(|m| moved.contains(m)) {
                Some((s.id, margin))
            } else {
                None
            }
        })
        .collect();
    for (cid, margin) in containers {
        update_container_bounds(work_page, cid, margin);
    }

    let moved_vec = expand_group_descendants(work_page, moved);
    update_callouts_for_target(work_page, &moved_vec);
    reroute_all_affected(work_page, &moved_vec);

    diff_page_ops(orig_page, work_page)
}

/// Expands `ids` to include all recursive `Group` children (cycle-guarded to `MAX_GROUP_DEPTH`)
/// so connectors and callouts attached to group subshapes are always updated.
fn expand_group_descendants(page: &Page, ids: &BTreeSet<ShapeId>) -> Vec<ShapeId> {
    let mut expanded = BTreeSet::new();
    let mut stack: Vec<(ShapeId, usize)> = ids.iter().copied().map(|id| (id, 0)).collect();
    while let Some((sid, depth)) = stack.pop() {
        if !expanded.insert(sid) || depth >= MAX_GROUP_DEPTH {
            continue;
        }
        if let Some(s) = page.shape(sid) {
            for &cid in &s.children {
                stack.push((cid, depth + 1));
            }
        }
    }
    expanded.into_iter().collect()
}

/// Reroutes every connector glued to (or intersecting) `moved_ids` in a single
/// obstacle-index pass via [`crate::routing::reroute_connector_batch`], prioritizing
/// all glued connectors so unglued overlapping connectors can never evict them.
fn reroute_all_affected(page: &mut Page, moved_ids: &[ShapeId]) {
    if moved_ids.is_empty() {
        return;
    }
    let moved_set: BTreeSet<ShapeId> = moved_ids.iter().copied().collect();
    let mut glued: Vec<ShapeId> = page
        .connects
        .iter()
        .filter(|c| moved_set.contains(&c.to_sheet) || moved_set.contains(&c.from_sheet))
        .map(|c| c.from_sheet)
        .filter(|&cid| page.shape(cid).is_some_and(|s| s.is_1d && s.line_1d.is_some()))
        .collect();
    for s in &page.shapes {
        if s.is_1d && s.line_1d.is_some() && moved_set.contains(&s.id) {
            glued.push(s.id);
        }
    }
    glued.sort_unstable();
    glued.dedup();
    glued.truncate(MAX_LAYOUT_EDGES);

    let glued_set: BTreeSet<ShapeId> = glued.iter().copied().collect();

    // Also collect non-glued connectors whose current AABB overlaps any moved obstacle,
    // appending them after all glued connectors up to `MAX_LAYOUT_EDGES`.
    if glued.len() < MAX_LAYOUT_EDGES {
        let clearance = (page.routing.avenue_size_x.min(page.routing.avenue_size_y) * 0.4)
            .clamp(0.08, 0.35);
        let moved_aabbs: Vec<[f64; 4]> = moved_ids
            .iter()
            .filter_map(|&id| {
                let b = shape_page_aabb(page, id)?;
                Some([b[0] - clearance, b[1] - clearance, b[2] + clearance, b[3] + clearance])
            })
            .collect();
        if !moved_aabbs.is_empty() {
            let mut overlapping: Vec<ShapeId> = Vec::new();
            for s in &page.shapes {
                if !s.is_1d || s.line_1d.is_none() || glued_set.contains(&s.id) {
                    continue;
                }
                if let Some(cb) = top_shape_content_aabb(page, s) {
                    if moved_aabbs.iter().any(|&mb| {
                        cb[0] <= mb[2] && cb[2] >= mb[0] && cb[1] <= mb[3] && cb[3] >= mb[1]
                    }) {
                        overlapping.push(s.id);
                    }
                }
            }
            overlapping.sort_unstable();
            let remaining = MAX_LAYOUT_EDGES.saturating_sub(glued.len());
            glued.extend(overlapping.into_iter().take(remaining));
        }
    }

    reroute_connector_batch(page, &glued);
}

fn top_shape_content_aabb(page: &Page, s: &Shape) -> Option<[f64; 4]> {
    if !s.is_1d {
        return shape_page_aabb(page, s.id);
    }
    let l = s.line_1d?;
    if !l.is_finite() {
        return None;
    }
    let mut x0 = l.begin_x.min(l.end_x);
    let mut y0 = l.begin_y.min(l.end_y);
    let mut x1 = l.begin_x.max(l.end_x);
    let mut y1 = l.begin_y.max(l.end_y);
    let xf = shape_to_parent(&s.xform);
    for sec in &s.geoms {
        if sec.del || sec.no_show {
            continue;
        }
        for row in &sec.rows {
            match *row {
                GeomRow::MoveTo { x, y } | GeomRow::LineTo { x, y } => {
                    let (px, py) = apply(&xf, x, y);
                    if px.is_finite() && py.is_finite() {
                        x0 = x0.min(px);
                        y0 = y0.min(py);
                        x1 = x1.max(px);
                        y1 = y1.max(py);
                    }
                }
                GeomRow::RelCubBezTo { x, y, a, b, c, d } => {
                    for (lx, ly) in [
                        (a * s.xform.width, b * s.xform.height),
                        (c * s.xform.width, d * s.xform.height),
                        (x * s.xform.width, y * s.xform.height),
                    ] {
                        let (px, py) = apply(&xf, lx, ly);
                        if px.is_finite() && py.is_finite() {
                            x0 = x0.min(px);
                            y0 = y0.min(py);
                            x1 = x1.max(px);
                            y1 = y1.max(py);
                        }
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

/// Emits minimal deterministic [`DiagramOp`]s transforming `orig_page` into `work_page`.
fn diff_page_ops(orig_page: &Page, work_page: &Page) -> Vec<DiagramOp> {
    let page_id: PageId = orig_page.id;
    let mut ops = Vec::new();
    for cur in &work_page.shapes {
        let Some(old) = orig_page.shape(cur.id) else {
            continue;
        };
        if cur == old {
            continue;
        }
        if cur.geoms != old.geoms
            || cur.connection_points != old.connection_points
            || cur.controls != old.controls
            || cur.cells != old.cells
        {
            ops.push(DiagramOp::SetShape {
                page_id,
                shape: Box::new(cur.clone()),
            });
        } else {
            if cur.xform != old.xform {
                ops.push(DiagramOp::SetShapeXform {
                    page_id,
                    shape_id: cur.id,
                    xform: cur.xform,
                });
            }
            if cur.line_1d != old.line_1d {
                ops.push(DiagramOp::SetShapeLine1D {
                    page_id,
                    shape_id: cur.id,
                    line_1d: cur.line_1d,
                });
            }
        }
    }
    ops
}
