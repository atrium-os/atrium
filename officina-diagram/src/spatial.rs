//! Bounded flat-BVH spatial index for O(log N) viewport culling and hit-testing
//! on large diagram pages (docs/spec/officina-diagram.md §6.2, §6.4, §8).
//!
//! Zero external dependencies, zero `unsafe`, bounded tree depth and entry count.
//! Coordinates live in Visio page-space inches (bottom-left origin, Y-up).

use std::collections::{HashMap, HashSet};

use crate::geom::{
    apply, hit_test_shape_local, lower_section, mul, shape_to_parent, text_to_parent,
    transformed_box_aabb, Affine2D, HitResult, IDENTITY,
};
use crate::model::{
    DataGraphicRule, Diagram, GeomRow, GeomSection, LayerId, MasterId, Page, Shape, ShapeId,
    ShapeKind, MAX_CTRL_PTS, MAX_GROUP_DEPTH, MAX_SHAPES_PER_PAGE, MAX_SHAPE_SEGMENTS,
};
use crate::shapesheet::{resolve_geoms, resolve_style};
use crate::units::PT_PER_IN;

/// Hard maximum BVH depth (bounds stack & guards pathological identical-centroid inputs).
const MAX_BVH_DEPTH: usize = 32;
/// Maximum entries in a single BVH leaf before partitioning.
const BVH_LEAF_CAP: usize = 8;
/// Hard ceiling on total indexed entries (guards hostile DAG/cyclic group graphs).
const MAX_INDEXED_ENTRIES: usize = MAX_SHAPES_PER_PAGE * 2;
/// Empty AABB sentinel (`min > max`).
const EMPTY_AABB: [f64; 4] = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];

#[derive(Debug, Clone)]
pub(crate) struct IndexedEntry {
    pub shape_id: ShapeId,
    pub shape_idx: usize,
    pub top_level_order: u32,
    pub paint_order: u32,
    pub draw_aabb: [f64; 4],
    pub hit_aabb: [f64; 4],
    pub page_xf: Affine2D,
    pub hit_eligible: bool,
    pub is_1d: bool,
}

#[derive(Debug, Clone, Copy)]
struct BvhNode {
    draw_aabb: [f64; 4],
    hit_aabb: [f64; 4],
    /// Internal node (`count == 0`): right child index in `nodes` (left child is `idx + 1`).
    /// Leaf node (`count > 0`): start offset in `order`.
    right_or_start: u32,
    count: u32,
}

/// Bounded flat-BVH spatial index over all shapes on a [`Page`] in page-space inches.
///
/// Supports O(log N + k) viewport rectangle queries ([`PageSpatialIndex::query_rect`])
/// and O(log N + k) point hit-test candidate queries ([`PageSpatialIndex::hit_test_point`]
/// / [`hit_test_page_indexed`]) without scanning all N shapes.
#[derive(Debug, Clone)]
pub struct PageSpatialIndex {
    entries: Vec<IndexedEntry>,
    /// Permutation of indices into `entries` arranged by BVH leaves.
    order: Vec<u32>,
    nodes: Vec<BvhNode>,
    /// Indices into `entries` for shapes with unbounded geometry (e.g. `InfiniteLine` guides).
    unbounded: Vec<u32>,
    /// Top-level order indices containing shapes with Master or StyleSheet inheritance
    /// that could not be resolved when built without `&Diagram`. Empty when built via
    /// [`PageSpatialIndex::build_for_doc`].
    unresolved_inherited_top_levels: Vec<u32>,
    /// Fast lookup from `ShapeId` to entry index in `entries`.
    id_to_entry: HashMap<ShapeId, u32>,
    /// Maximum linear scale factor across all indexed `page_xf` matrices (1.0 for rigid shapes).
    max_page_scale: f64,
}

impl PageSpatialIndex {
    /// Builds a spatial index for `page` (without document Master/StyleSheet context).
    pub fn build(page: &Page) -> Self {
        Self::build_internal(page, None)
    }

    /// Builds a spatial index for `doc.pages[page_idx]` resolving Master geometry and
    /// StyleSheet strokes/shadows so `draw_aabb` bounds are exact for inherited shapes too.
    pub fn build_for_doc(doc: &Diagram, page_idx: usize) -> Option<Self> {
        let page = doc.pages.get(page_idx)?;
        Some(Self::build_internal(page, Some(doc)))
    }

    fn build_internal(page: &Page, doc: Option<&Diagram>) -> Self {
        let mut shape_lookup: HashMap<ShapeId, usize> = HashMap::with_capacity(page.shapes.len());
        for (idx, s) in page.shapes.iter().enumerate() {
            shape_lookup.entry(s.id).or_insert(idx);
        }

        let mut entries: Vec<IndexedEntry> = Vec::with_capacity(page.shapes.len().min(MAX_INDEXED_ENTRIES));
        let mut unbounded: Vec<u32> = Vec::new();
        let mut unresolved_inherited_top_levels: Vec<u32> = Vec::new();
        let mut next_paint_order = 0u32;
        let mut max_page_scale = 1.0_f64;

        for (tl_idx, &sid) in page.top_level.iter().enumerate() {
            let mut tl_has_unresolved = false;
            collect_entries(
                doc,
                page,
                &shape_lookup,
                sid,
                tl_idx as u32,
                &IDENTITY,
                &[],
                None,
                true,
                0,
                &mut next_paint_order,
                &mut max_page_scale,
                &mut tl_has_unresolved,
                &mut entries,
                &mut unbounded,
            );
            if tl_has_unresolved {
                unresolved_inherited_top_levels.push(tl_idx as u32);
            }
            if entries.len() >= MAX_INDEXED_ENTRIES {
                break;
            }
        }

        let mut id_to_entry: HashMap<ShapeId, u32> = HashMap::with_capacity(entries.len());
        for (i, e) in entries.iter().enumerate() {
            id_to_entry.entry(e.shape_id).or_insert(i as u32);
        }

        let n = entries.len();
        let mut order: Vec<u32> = (0..n as u32).collect();
        let mut nodes: Vec<BvhNode> = Vec::with_capacity((n / (BVH_LEAF_CAP / 2).max(1)).saturating_mul(2).max(1));
        if !order.is_empty() {
            build_bvh_node(&mut nodes, &entries, &mut order, 0, n, 0);
        }

        PageSpatialIndex {
            entries,
            order,
            nodes,
            unbounded,
            unresolved_inherited_top_levels,
            id_to_entry,
            max_page_scale,
        }
    }

    /// Number of indexed shapes (including nested group children).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no finite shapes were indexed.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Overall conservative page-space drawing bounds `[min_x, min_y, max_x, max_y]` in inches.
    pub fn bounds(&self) -> Option<[f64; 4]> {
        let root = self.nodes.first()?;
        aabb_valid(root.draw_aabb).then_some(root.draw_aabb)
    }

    /// Returns the indexed conservative page-space drawing AABB `[min_x, min_y, max_x, max_y]`
    /// in inches for `shape_id`, if indexed.
    pub fn shape_bounds(&self, shape_id: ShapeId) -> Option<[f64; 4]> {
        let &ei = self.id_to_entry.get(&shape_id)?;
        let b = self.entries.get(ei as usize)?.draw_aabb;
        aabb_valid(b).then_some(b)
    }

    /// Queries all candidate `ShapeId`s whose conservative page-space bounding box intersects
    /// `rect_in = [min_x, min_y, max_x, max_y]` (Visio inches), plus any unbounded guide shapes.
    ///
    /// Results are deduplicated and ordered in ascending paint (z) order.
    pub fn query_rect(&self, rect_in: [f64; 4]) -> Vec<ShapeId> {
        let Some(q) = normalize_rect(rect_in) else {
            return Vec::new();
        };
        let mut hits: Vec<u32> = Vec::new();
        self.collect_draw_hits(q, &mut hits);
        hits.sort_unstable_by_key(|&ei| self.entries[ei as usize].paint_order);
        hits.dedup();
        hits.into_iter()
            .map(|ei| self.entries[ei as usize].shape_id)
            .collect()
    }

    /// Queries hit-eligible candidate `ShapeId`s whose hit-test bounds lie within `slop_in`
    /// inches of `(px, py)` (Visio page inches).
    ///
    /// Results are ordered in descending paint order (front-to-back z-order), ready for
    /// exact geometry verification.
    pub fn hit_test_point(&self, px: f64, py: f64, slop_in: f64) -> Vec<ShapeId> {
        if !px.is_finite() || !py.is_finite() || !slop_in.is_finite() || slop_in < 0.0 {
            return Vec::new();
        }
        let mut hits: Vec<u32> = Vec::new();
        self.collect_hit_candidates(px, py, slop_in, &mut hits);
        hits.sort_unstable_by(|&a, &b| {
            self.entries[b as usize]
                .paint_order
                .cmp(&self.entries[a as usize].paint_order)
        });
        hits.dedup();
        hits.into_iter()
            .map(|ei| self.entries[ei as usize].shape_id)
            .collect()
    }

    /// Top-level order indices with unresolved Master/StyleSheet inheritance (empty if built via `build_for_doc`).
    pub(crate) fn unresolved_inherited_top_levels(&self) -> &[u32] {
        &self.unresolved_inherited_top_levels
    }

    /// Internal fast query for `draw_page_in_viewport`: returns
    /// `(visible_top_level_indices_in_z_order, visible_shape_ids)`.
    pub(crate) fn query_visible_for_draw(&self, rect_in: [f64; 4]) -> (Vec<u32>, HashSet<ShapeId>) {
        let Some(q) = normalize_rect(rect_in) else {
            return (Vec::new(), HashSet::new());
        };
        let mut hits: Vec<u32> = Vec::new();
        self.collect_draw_hits(q, &mut hits);
        let mut top_orders: Vec<u32> = Vec::with_capacity(hits.len());
        let mut shape_ids: HashSet<ShapeId> = HashSet::with_capacity(hits.len());
        for ei in hits {
            let e = &self.entries[ei as usize];
            top_orders.push(e.top_level_order);
            shape_ids.insert(e.shape_id);
        }
        top_orders.sort_unstable();
        top_orders.dedup();
        (top_orders, shape_ids)
    }

    /// Internal fast query for viewport-culled line-jump collection: returns
    /// `visible_top_level_indices` containing at least one 1D connector overlapping `rect_in`.
    pub(crate) fn query_visible_1d_top_level(&self, rect_in: [f64; 4]) -> (Vec<u32>, HashSet<ShapeId>) {
        let Some(q) = normalize_rect(rect_in) else {
            return (Vec::new(), HashSet::new());
        };
        let mut hits: Vec<u32> = Vec::new();
        self.collect_draw_hits(q, &mut hits);
        let mut top_orders: Vec<u32> = Vec::new();
        let mut shape_ids: HashSet<ShapeId> = HashSet::new();
        for ei in hits {
            let e = &self.entries[ei as usize];
            if e.is_1d {
                top_orders.push(e.top_level_order);
                shape_ids.insert(e.shape_id);
            }
        }
        top_orders.sort_unstable();
        top_orders.dedup();
        (top_orders, shape_ids)
    }

    fn collect_draw_hits(&self, q: [f64; 4], out: &mut Vec<u32>) {
        if !self.nodes.is_empty() {
            let mut stack = [0u32; 64];
            let mut sp = 1usize;
            stack[0] = 0;
            while sp > 0 {
                sp -= 1;
                let ni = stack[sp] as usize;
                let Some(&node) = self.nodes.get(ni) else { continue };
                if !aabbs_intersect(node.draw_aabb, q) {
                    continue;
                }
                if node.count > 0 {
                    let start = node.right_or_start as usize;
                    let end = start.saturating_add(node.count as usize).min(self.order.len());
                    for &ei in &self.order[start..end] {
                        if aabbs_intersect(self.entries[ei as usize].draw_aabb, q) {
                            out.push(ei);
                        }
                    }
                } else {
                    let left = (ni + 1) as u32;
                    let right = node.right_or_start;
                    if sp < stack.len() {
                        stack[sp] = right;
                        sp += 1;
                    }
                    if sp < stack.len() {
                        stack[sp] = left;
                        sp += 1;
                    }
                }
            }
        }
        for &ei in &self.unbounded {
            out.push(ei);
        }
    }

    fn collect_hit_candidates(&self, px: f64, py: f64, slop_in: f64, out: &mut Vec<u32>) {
        if self.nodes.is_empty() {
            return;
        }
        let pad = slop_in * self.max_page_scale + 1e-6;
        let q = [px - pad, py - pad, px + pad, py + pad];
        let mut stack = [0u32; 64];
        let mut sp = 1usize;
        stack[0] = 0;
        while sp > 0 {
            sp -= 1;
            let ni = stack[sp] as usize;
            let Some(&node) = self.nodes.get(ni) else { continue };
            if !aabbs_intersect(node.hit_aabb, q) {
                continue;
            }
            if node.count > 0 {
                let start = node.right_or_start as usize;
                let end = start.saturating_add(node.count as usize).min(self.order.len());
                for &ei in &self.order[start..end] {
                    let e = &self.entries[ei as usize];
                    if e.hit_eligible && aabbs_intersect(e.hit_aabb, q) {
                        out.push(ei);
                    }
                }
            } else {
                let left = (ni + 1) as u32;
                let right = node.right_or_start;
                if sp < stack.len() {
                    stack[sp] = right;
                    sp += 1;
                }
                if sp < stack.len() {
                    stack[sp] = left;
                    sp += 1;
                }
            }
        }
    }
}

/// Builds a [`PageSpatialIndex`] for `page` (O(N log N)).
pub fn build_page_index(page: &Page) -> PageSpatialIndex {
    PageSpatialIndex::build(page)
}

/// Builds a [`PageSpatialIndex`] for `doc.pages[page_idx]` with full Master geometry and
/// StyleSheet resolution for viewport culling (O(N log N)).
pub fn build_page_index_for_doc(doc: &Diagram, page_idx: usize) -> Option<PageSpatialIndex> {
    PageSpatialIndex::build_for_doc(doc, page_idx)
}

/// O(log N) indexed hit-test equivalent to [`crate::geom::hit_test_page`].
///
/// Uses `index` to prune non-overlapping shapes in O(log N) and then runs the exact
/// same reverse z-order geometry/stroke/NoFill test as [`crate::geom::hit_test_page`].
pub fn hit_test_page_indexed(
    page: &Page,
    index: &PageSpatialIndex,
    px: f64,
    py: f64,
    px_per_in: f64,
) -> Option<HitResult> {
    if page.is_background || !px.is_finite() || !py.is_finite() || !px_per_in.is_finite() || px_per_in <= 0.0 {
        return None;
    }
    let slop_in = 5.0 / px_per_in;
    let mut candidates: Vec<u32> = Vec::new();
    index.collect_hit_candidates(px, py, slop_in, &mut candidates);
    if candidates.is_empty() {
        return None;
    }
    // Sort descending by pre-order paint rank = exact reverse z-order (children before parent group).
    candidates.sort_unstable_by(|&a, &b| {
        index.entries[b as usize]
            .paint_order
            .cmp(&index.entries[a as usize].paint_order)
    });

    for ei in candidates {
        let e = &index.entries[ei as usize];
        let shape = page
            .shapes
            .get(e.shape_idx)
            .filter(|s| s.id == e.shape_id)
            .or_else(|| page.shape(e.shape_id));
        let Some(s) = shape else { continue };
        if let Some(hit) = hit_test_shape_local(s, &e.page_xf, px, py, slop_in) {
            return Some(hit);
        }
    }
    None
}

// ── Entry collection & conservative AABB calculation ─────────────────────────

#[inline]
pub(crate) fn shape_has_doc_inheritance(s: &Shape, inherited_master: Option<MasterId>) -> bool {
    inherited_master.is_some()
        || s.master_id.is_some()
        || s.master_shape_id.is_some()
        || s.style.line_style.is_some()
        || s.style.fill_style.is_some()
        || s.style.text_style.is_some()
}

#[allow(clippy::too_many_arguments)]
fn collect_entries(
    doc: Option<&Diagram>,
    page: &Page,
    shape_lookup: &HashMap<ShapeId, usize>,
    sid: ShapeId,
    top_level_order: u32,
    parent_xf: &Affine2D,
    inherited_layers: &[LayerId],
    inherited_master: Option<MasterId>,
    parent_hit_eligible: bool,
    depth: usize,
    next_paint_order: &mut u32,
    max_page_scale: &mut f64,
    tl_has_unresolved: &mut bool,
    entries: &mut Vec<IndexedEntry>,
    unbounded: &mut Vec<u32>,
) {
    if depth > MAX_GROUP_DEPTH || entries.len() >= MAX_INDEXED_ENTRIES {
        return;
    }
    let Some(&shape_idx) = shape_lookup.get(&sid) else { return };
    let Some(s) = page.shapes.get(shape_idx) else { return };

    let eff_layers = if s.layer_members.is_empty() {
        inherited_layers
    } else {
        &s.layer_members
    };
    let (visible, _, _, _, locked, _) = page.effective_layer_state(eff_layers);
    // Matches `geom::hit_test_shape`: a hidden or locked ancestor Group suppresses all descendants.
    let hit_eligible = parent_hit_eligible && visible && !locked;

    let page_xf = mul(parent_xf, &shape_to_parent(&s.xform));
    if !page_xf.iter().all(|v| v.is_finite()) {
        return;
    }
    let scale = max_linear_scale(&page_xf);
    if scale.is_finite() && scale > *max_page_scale {
        *max_page_scale = scale;
    }

    let eff_master = s.master_id.or(inherited_master);
    if doc.is_none() && shape_has_doc_inheritance(s, inherited_master) {
        *tl_has_unresolved = true;
    }

    let paint_order = *next_paint_order;
    *next_paint_order = next_paint_order.saturating_add(1);

    let (draw_aabb, hit_aabb, is_unbounded) =
        compute_shape_aabbs_resolved(doc, eff_master, s, &page_xf, scale);
    let entry_idx = entries.len() as u32;
    entries.push(IndexedEntry {
        shape_id: sid,
        shape_idx,
        top_level_order,
        paint_order,
        draw_aabb,
        hit_aabb: if hit_eligible { hit_aabb } else { EMPTY_AABB },
        page_xf,
        hit_eligible,
        is_1d: s.is_1d,
    });
    if is_unbounded {
        unbounded.push(entry_idx);
    }

    if s.kind == ShapeKind::Group {
        for &cid in &s.children {
            collect_entries(
                doc,
                page,
                shape_lookup,
                cid,
                top_level_order,
                &page_xf,
                eff_layers,
                eff_master,
                hit_eligible,
                depth + 1,
                next_paint_order,
                max_page_scale,
                tl_has_unresolved,
                entries,
                unbounded,
            );
            if entries.len() >= MAX_INDEXED_ENTRIES {
                break;
            }
        }
    }
}

/// Computes `(draw_aabb, hit_aabb, is_unbounded)` for `s` under composed `page_xf`
/// in Visio page-space inches. When `doc` is `Some`, Master geometry and StyleSheet
/// stroke/shadow inheritance are resolved into `draw_aabb` and `is_unbounded`.
pub(crate) fn compute_shape_aabbs_resolved(
    doc: Option<&Diagram>,
    eff_master: Option<MasterId>,
    s: &Shape,
    page_xf: &Affine2D,
    linear_scale: f64,
) -> ([f64; 4], [f64; 4], bool) {
    let w = s.xform.width;
    let h = s.xform.height;
    let scale = if linear_scale.is_finite() && linear_scale > 0.0 {
        linear_scale
    } else {
        1.0
    };

    let (raw_geom_local, raw_has_infinite) = local_geoms_aabb(&s.geoms, w, h);
    let raw_geom_page = raw_geom_local.and_then(|lb| transform_local_aabb(page_xf, lb));

    let (draw_geom_page, has_infinite) = match (doc, eff_master) {
        (Some(d), Some(_)) => {
            let resolved = resolve_geoms(d, s, eff_master);
            let (gl, inf) = local_geoms_aabb(&resolved, w, h);
            (gl.and_then(|lb| transform_local_aabb(page_xf, lb)), inf)
        }
        _ => (raw_geom_page, raw_has_infinite),
    };

    let box_page = if w.is_finite() && h.is_finite() {
        let b = transformed_box_aabb(page_xf, w, h);
        aabb_valid(b).then_some(b)
    } else {
        None
    };

    // 1. Hit-test AABB (exact conservative envelope for `hit_test_shape_local`).
    //    For `ShapeKind::Foreign`, unconditionally union `box_page` so non-empty geoms
    //    that lower to zero paths (`no_show`, `del`, degenerate `MoveTo`) still match
    //    `hit_test_shape_local`'s `paths.is_empty()` box fallback.
    let raw_stroke_half_in = s.style.stroke.as_ref().map_or(0.0, |st| {
        if st.width_pt.is_finite() && st.width_pt > 0.0 {
            (st.width_pt / PT_PER_IN) * 0.5
        } else {
            0.0
        }
    });
    let hit_base = match (raw_geom_page, matches!(s.kind, ShapeKind::Foreign { .. })) {
        (Some(gp), true) => Some(box_page.map_or(gp, |bp| union_aabb(gp, bp))),
        (None, true) => box_page,
        (Some(gp), false) => Some(gp),
        (None, false) => None,
    };
    let hit_aabb = match hit_base {
        Some(b) => inflate_aabb(b, raw_stroke_half_in * scale + 1e-6),
        None => EMPTY_AABB,
    };

    // 2. Draw AABB (covers box, resolved geometry, 1D endpoints, stroke/miter/arrows/jumps,
    //    drop shadow, text block, and Data Graphic overlays).
    let mut draw = EMPTY_AABB;
    if let Some(b) = box_page {
        draw = union_aabb(draw, b);
    }
    if let Some(gp) = draw_geom_page {
        draw = union_aabb(draw, gp);
    }
    if let Some(l) = s.line_1d {
        if l.begin_x.is_finite() && l.begin_y.is_finite() {
            draw = expand_point(draw, l.begin_x, l.begin_y);
        }
        if l.end_x.is_finite() && l.end_y.is_finite() {
            draw = expand_point(draw, l.end_x, l.end_y);
        }
    }

    let resolved_style = match doc {
        Some(d) if shape_has_doc_inheritance(s, eff_master) => Some(resolve_style(d, s, eff_master)),
        _ => None,
    };
    let eff_stroke = resolved_style
        .as_ref()
        .map(|rs| &rs.stroke)
        .or(s.style.stroke.as_ref());
    let eff_shadow = resolved_style
        .as_ref()
        .map_or(s.style.shadow, |rs| rs.shadow);

    // Stroke, miter, arrowhead, and line-jump margin.
    let stroke_w_in = eff_stroke.map_or(1.0 / 72.0, |st| {
        if st.width_pt.is_finite() && st.width_pt > 0.0 {
            (st.width_pt / PT_PER_IN).max(1.0 / 72.0)
        } else {
            1.0 / 72.0
        }
    });
    let miter = eff_stroke.map_or(4.0, |st| {
        if st.miter_limit.is_finite() {
            st.miter_limit.clamp(1.0, 10.0)
        } else {
            4.0
        }
    });
    let has_arrow = s.is_1d
        || eff_stroke.is_some_and(|st| st.begin_arrow > 0 || st.end_arrow > 0);
    let arrow_pad = if has_arrow {
        (stroke_w_in * 14.0).max(0.35)
    } else {
        0.0
    };
    let jump_pad = if s.is_1d { 0.25 } else { 0.0 };
    let draw_pad = (stroke_w_in * miter * 0.5 + arrow_pad + jump_pad + 0.05) * scale;
    if aabb_valid(draw) {
        draw = inflate_aabb(draw, draw_pad);
    }

    // Optional drop shadow offset.
    if let Some(sh) = eff_shadow {
        if aabb_valid(draw) && sh.offset_x_in.is_finite() && sh.offset_y_in.is_finite() {
            let shifted = [
                draw[0] + sh.offset_x_in,
                draw[1] + sh.offset_y_in,
                draw[2] + sh.offset_x_in,
                draw[3] + sh.offset_y_in,
            ];
            draw = union_aabb(draw, shifted);
        }
    }

    // Optional shape text block (including custom `TxtPinX`/`TxtAngle` outside shape box).
    if !s.text.is_empty() && w.is_finite() && h.is_finite() {
        let tw = s.text.xform.map_or(w, |t| t.width).abs().max(0.25);
        let th = s.text.xform.map_or(h, |t| t.height).abs().max(0.15);
        let m_txt = match s.text.xform.as_ref() {
            Some(t) => text_to_parent(page_xf, t),
            None => *page_xf,
        };
        if m_txt.iter().all(|v| v.is_finite()) {
            let tb = transformed_box_aabb(&m_txt, tw, th);
            if aabb_valid(tb) {
                draw = union_aabb(draw, inflate_aabb(tb, 0.15 * scale));
            }
        }
    }

    // Optional Data Graphic overlays (`TextCallout` sits above the shape box).
    if let Some(dg) = s.data_graphic.as_ref() {
        if w.is_finite() && h.is_finite() {
            let callout_count = dg
                .rules
                .iter()
                .filter(|r| matches!(r, DataGraphicRule::TextCallout { .. }))
                .count();
            let dg_w = w.max(1.8);
            let dg_h = h.max(0.2) + 0.04 + (callout_count as f64) * 0.26 + 0.25;
            if let Some(dgb) = transform_local_aabb(page_xf, [0.0, 0.0, dg_w, dg_h]) {
                draw = union_aabb(draw, dgb);
            }
        }
    }

    (draw, hit_aabb, has_infinite)
}

/// Computes local-space conservative AABB over all visible `GeomSection`s without
/// allocating `VecPath` for common linear/cubic/ellipse geometry.
fn local_geoms_aabb(geoms: &[GeomSection], w: f64, h: f64) -> (Option<[f64; 4]>, bool) {
    if !w.is_finite() || !h.is_finite() {
        return (None, false);
    }
    let mut bb = EMPTY_AABB;
    let mut has_infinite = false;
    let mut budget = MAX_SHAPE_SEGMENTS;

    for sec in geoms {
        if sec.del || sec.no_show {
            continue;
        }
        let mut needs_lowering = false;
        for row in &sec.rows {
            match row {
                GeomRow::InfiniteLine { x, y, a, b } => {
                    if x.is_finite() && y.is_finite() && a.is_finite() && b.is_finite() && (a - x).hypot(b - y) > 1e-9 {
                        has_infinite = true;
                    }
                }
                GeomRow::ArcTo { .. }
                | GeomRow::EllipticalArcTo { .. }
                | GeomRow::RelEllipticalArcTo { .. }
                | GeomRow::NurbsTo { .. }
                | GeomRow::SplineStart { .. }
                | GeomRow::Preset { .. } => {
                    needs_lowering = true;
                }
                _ => {}
            }
        }

        if needs_lowering {
            if budget > 0 {
                let paths = lower_section(sec, w, h, &mut budget);
                for vp in &paths {
                    if let Some(pbb) = vp.aabb() {
                        bb = union_aabb(bb, pbb);
                    }
                }
            }
            continue;
        }

        let mut has_sub_start = false;
        let mut pen = (0.0_f64, 0.0_f64);
        for row in &sec.rows {
            match row {
                GeomRow::MoveTo { x, y } if x.is_finite() && y.is_finite() => {
                    bb = expand_point(bb, *x, *y);
                    pen = (*x, *y);
                    has_sub_start = true;
                }
                GeomRow::RelMoveTo { x, y } if x.is_finite() && y.is_finite() => {
                    let p = (x * w, y * h);
                    bb = expand_point(bb, p.0, p.1);
                    pen = p;
                    has_sub_start = true;
                }
                GeomRow::LineTo { x, y } if x.is_finite() && y.is_finite() => {
                    if !has_sub_start {
                        bb = expand_point(bb, pen.0, pen.1);
                        has_sub_start = true;
                    }
                    bb = expand_point(bb, *x, *y);
                    pen = (*x, *y);
                }
                GeomRow::RelLineTo { x, y } if x.is_finite() && y.is_finite() => {
                    if !has_sub_start {
                        bb = expand_point(bb, pen.0, pen.1);
                        has_sub_start = true;
                    }
                    let p = (x * w, y * h);
                    bb = expand_point(bb, p.0, p.1);
                    pen = p;
                }
                GeomRow::RelCubBezTo { x, y, a, b, c, d }
                    if x.is_finite()
                        && y.is_finite()
                        && a.is_finite()
                        && b.is_finite()
                        && c.is_finite()
                        && d.is_finite() =>
                {
                    if !has_sub_start {
                        bb = expand_point(bb, pen.0, pen.1);
                        has_sub_start = true;
                    }
                    bb = expand_point(bb, a * w, b * h);
                    bb = expand_point(bb, c * w, d * h);
                    let end = (x * w, y * h);
                    bb = expand_point(bb, end.0, end.1);
                    pen = end;
                }
                GeomRow::RelQuadBezTo { x, y, a, b }
                    if x.is_finite() && y.is_finite() && a.is_finite() && b.is_finite() =>
                {
                    if !has_sub_start {
                        bb = expand_point(bb, pen.0, pen.1);
                        has_sub_start = true;
                    }
                    bb = expand_point(bb, a * w, b * h);
                    let end = (x * w, y * h);
                    bb = expand_point(bb, end.0, end.1);
                    pen = end;
                }
                GeomRow::PolylineTo { x, y, x_rel, y_rel, pts } if x.is_finite() && y.is_finite() => {
                    if !has_sub_start {
                        bb = expand_point(bb, pen.0, pen.1);
                        has_sub_start = true;
                    }
                    let sx = if *x_rel { w } else { 1.0 };
                    let sy = if *y_rel { h } else { 1.0 };
                    for &(px, py) in pts.iter().take(MAX_CTRL_PTS) {
                        if px.is_finite() && py.is_finite() {
                            let p = (px * sx, py * sy);
                            bb = expand_point(bb, p.0, p.1);
                        }
                    }
                    bb = expand_point(bb, *x, *y);
                    pen = (*x, *y);
                }
                GeomRow::Ellipse { x, y, a, b, c, d }
                    if x.is_finite()
                        && y.is_finite()
                        && a.is_finite()
                        && b.is_finite()
                        && c.is_finite()
                        && d.is_finite() =>
                {
                    let ux = a - x;
                    let uy = b - y;
                    let vx = c - x;
                    let vy = d - y;
                    for sx in [-1.0, 1.0] {
                        for sy in [-1.0, 1.0] {
                            bb = expand_point(bb, x + sx * ux + sy * vx, y + sx * uy + sy * vy);
                        }
                    }
                    pen = (*a, *b);
                    has_sub_start = false;
                }
                _ => {}
            }
        }
    }

    (aabb_valid(bb).then_some(bb), has_infinite)
}

// ── Flat BVH builder ─────────────────────────────────────────────────────────

fn build_bvh_node(
    nodes: &mut Vec<BvhNode>,
    entries: &[IndexedEntry],
    order: &mut [u32],
    start: usize,
    end: usize,
    depth: usize,
) {
    let mut draw_aabb = EMPTY_AABB;
    let mut hit_aabb = EMPTY_AABB;
    let mut c_min_x = f64::INFINITY;
    let mut c_min_y = f64::INFINITY;
    let mut c_max_x = f64::NEG_INFINITY;
    let mut c_max_y = f64::NEG_INFINITY;

    for &ei in &order[start..end] {
        let e = &entries[ei as usize];
        draw_aabb = union_aabb(draw_aabb, e.draw_aabb);
        hit_aabb = union_aabb(hit_aabb, e.hit_aabb);
        if aabb_valid(e.draw_aabb) {
            let cx = (e.draw_aabb[0] + e.draw_aabb[2]) * 0.5;
            let cy = (e.draw_aabb[1] + e.draw_aabb[3]) * 0.5;
            c_min_x = c_min_x.min(cx);
            c_min_y = c_min_y.min(cy);
            c_max_x = c_max_x.max(cx);
            c_max_y = c_max_y.max(cy);
        }
    }

    let count = end - start;
    let span_x = c_max_x - c_min_x;
    let span_y = c_max_y - c_min_y;
    let can_split = count > BVH_LEAF_CAP
        && depth < MAX_BVH_DEPTH
        && ((span_x.is_finite() && span_x > 1e-12) || (span_y.is_finite() && span_y > 1e-12));

    if !can_split {
        nodes.push(BvhNode {
            draw_aabb,
            hit_aabb,
            right_or_start: start as u32,
            count: count as u32,
        });
        return;
    }

    let split_x = span_x >= span_y;
    let mid_rel = count / 2;
    order[start..end].select_nth_unstable_by(mid_rel, |&a, &b| {
        let ba = entries[a as usize].draw_aabb;
        let bb = entries[b as usize].draw_aabb;
        let ca = if split_x {
            if aabb_valid(ba) { (ba[0] + ba[2]) * 0.5 } else { f64::NEG_INFINITY }
        } else if aabb_valid(ba) {
            (ba[1] + ba[3]) * 0.5
        } else {
            f64::NEG_INFINITY
        };
        let cb = if split_x {
            if aabb_valid(bb) { (bb[0] + bb[2]) * 0.5 } else { f64::NEG_INFINITY }
        } else if aabb_valid(bb) {
            (bb[1] + bb[3]) * 0.5
        } else {
            f64::NEG_INFINITY
        };
        ca.total_cmp(&cb).then_with(|| a.cmp(&b))
    });

    let my_idx = nodes.len();
    nodes.push(BvhNode {
        draw_aabb,
        hit_aabb,
        right_or_start: 0,
        count: 0,
    });

    let mid = start + mid_rel;
    build_bvh_node(nodes, entries, order, start, mid, depth + 1);
    let right_idx = nodes.len() as u32;
    build_bvh_node(nodes, entries, order, mid, end, depth + 1);
    nodes[my_idx].right_or_start = right_idx;
}

// ── AABB & linear algebra helpers ────────────────────────────────────────────

/// Exact largest singular value (spectral norm) of the 2×2 linear part of `m`.
#[inline]
pub(crate) fn max_linear_scale(m: &Affine2D) -> f64 {
    let s1 = m[0] * m[0] + m[1] * m[1] + m[2] * m[2] + m[3] * m[3];
    let det = m[0] * m[3] - m[1] * m[2];
    let disc = (s1 * s1 - 4.0 * det * det).max(0.0).sqrt();
    ((s1 + disc) * 0.5).sqrt()
}

#[inline]
pub(crate) fn normalize_rect(r: [f64; 4]) -> Option<[f64; 4]> {
    if !r.iter().all(|v| v.is_finite()) {
        return None;
    }
    Some([r[0].min(r[2]), r[1].min(r[3]), r[0].max(r[2]), r[1].max(r[3])])
}

#[inline]
pub(crate) fn aabb_valid(b: [f64; 4]) -> bool {
    b[0].is_finite() && b[1].is_finite() && b[2].is_finite() && b[3].is_finite() && b[0] <= b[2] && b[1] <= b[3]
}

#[inline]
pub(crate) fn aabbs_intersect(a: [f64; 4], b: [f64; 4]) -> bool {
    a[0] <= b[2] && a[2] >= b[0] && a[1] <= b[3] && a[3] >= b[1]
}

#[inline]
fn union_aabb(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    if !aabb_valid(b) {
        return a;
    }
    if !aabb_valid(a) {
        return b;
    }
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

#[inline]
fn expand_point(a: [f64; 4], x: f64, y: f64) -> [f64; 4] {
    if !x.is_finite() || !y.is_finite() {
        return a;
    }
    [a[0].min(x), a[1].min(y), a[2].max(x), a[3].max(y)]
}

#[inline]
fn inflate_aabb(b: [f64; 4], pad: f64) -> [f64; 4] {
    if !aabb_valid(b) || !pad.is_finite() || pad <= 0.0 {
        return b;
    }
    [b[0] - pad, b[1] - pad, b[2] + pad, b[3] + pad]
}

fn transform_local_aabb(m: &Affine2D, lb: [f64; 4]) -> Option<[f64; 4]> {
    let corners = [
        apply(m, lb[0], lb[1]),
        apply(m, lb[2], lb[1]),
        apply(m, lb[0], lb[3]),
        apply(m, lb[2], lb[3]),
    ];
    let mut bb = EMPTY_AABB;
    for (x, y) in corners {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        bb = expand_point(bb, x, y);
    }
    aabb_valid(bb).then_some(bb)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::FRAC_PI_4;

    use crate::geom::hit_test_page;
    use crate::model::{Color, Fill, Layer, Stroke};

    #[test]
    fn query_rect_and_indexed_hit_test_match_rotated_groups_and_connectors() {
        let mut page = Page::new(1, "Spatial");
        page.width_in = 30.0;
        page.height_in = 20.0;
        page.layers.push(Layer { id: 0, name: "Hidden".into(), visible: false, ..Default::default() });
        page.layers.push(Layer { id: 1, name: "Locked".into(), visible: true, lock: true, ..Default::default() });

        // Normal rect
        let mut r1 = Shape::new_rect(1, 2.0, 2.0, 2.0, 1.5);
        r1.style.fill = Some(Fill::Solid(Color::rgb(0x25, 0x63, 0xEB)));
        page.add_shape(r1);

        // Rotated & flipped shape
        let mut r2 = Shape::new_rect(2, 6.0, 3.0, 2.0, 1.0);
        r2.xform.angle = FRAC_PI_4;
        r2.xform.flip_x = true;
        r2.style.fill = Some(Fill::Solid(Color::rgb(0xEA, 0x58, 0x0C)));
        page.add_shape(r2);

        // NoFill frame overlapping r1
        let mut r3 = Shape::new_rect(3, 2.5, 2.2, 2.5, 2.0);
        r3.style.fill = Some(Fill::None);
        r3.style.stroke = Some(Stroke { width_pt: 2.0, ..Default::default() });
        page.add_shape(r3);

        // Routed orthogonal 1D connector whose geometry bends far outside its (w x 0) box
        let mut conn = Shape::new_connector(4, 1.0, 1.0, 10.0, 1.0);
        conn.xform.pin_x = 1.0;
        conn.xform.pin_y = 1.0;
        conn.xform.loc_pin_x = 0.0;
        conn.xform.loc_pin_y = 0.0;
        conn.xform.angle = 0.0;
        conn.geoms = vec![GeomSection {
            ix: 0,
            no_fill: true,
            rows: vec![
                GeomRow::MoveTo { x: 0.0, y: 0.0 },
                GeomRow::LineTo { x: 0.0, y: 8.0 },
                GeomRow::LineTo { x: 9.0, y: 8.0 },
                GeomRow::LineTo { x: 9.0, y: 0.0 },
            ],
            ..Default::default()
        }];
        page.add_shape(conn);

        // Group with child extending outside group bounds
        let mut child = Shape::new_rect(11, 2.5, 2.5, 1.5, 1.0);
        child.style.fill = Some(Fill::Solid(Color::rgb(0x16, 0xA3, 0x4A)));
        let mut grp = Shape::new_rect(10, 12.0, 5.0, 2.0, 2.0);
        grp.kind = ShapeKind::Group;
        grp.geoms.clear();
        grp.children = vec![11];
        page.shapes.push(child);
        page.add_shape(grp);

        // Hidden & locked shapes (must never hit)
        let mut hid = Shape::new_rect(12, 2.0, 2.0, 2.0, 2.0);
        hid.layer_members = vec![0];
        page.add_shape(hid);
        let mut lck = Shape::new_rect(13, 2.0, 2.0, 2.0, 2.0);
        lck.layer_members = vec![1];
        page.add_shape(lck);

        // InfiniteLine guide must always appear in query_rect
        let mut guide = Shape::new_rect(14, 0.0, 0.0, 1.0, 1.0);
        guide.kind = ShapeKind::Guide;
        guide.geoms = vec![GeomSection {
            ix: 0,
            rows: vec![GeomRow::InfiniteLine { x: 0.0, y: 5.0, a: 10.0, b: 5.0 }],
            ..Default::default()
        }];
        page.add_shape(guide);

        let idx = build_page_index(&page);
        assert_eq!(idx.len(), 9);

        // Connector top horizontal leg at y = 9.0 in (page coords: 1 + 8 = 9) must be found by query_rect & hit-test!
        let top_leg_ids = idx.query_rect([4.0, 8.5, 6.0, 9.5]);
        assert!(top_leg_ids.contains(&4), "routed connector bend found in viewport: {top_leg_ids:?}");
        assert!(top_leg_ids.contains(&14), "InfiniteLine guide always returned: {top_leg_ids:?}");
        assert!(!top_leg_ids.contains(&1), "off-screen rect culled");

        // Group child at page (14.5..16.0, 7.5..8.5) must be found even though outside parent group's (12..14, 5..7) box!
        let child_hits = idx.query_rect([14.8, 7.8, 15.2, 8.2]);
        assert!(child_hits.contains(&11), "group child extending past group box found: {child_hits:?}");

        // Exact parity with brute-force `hit_test_page` across a dense sample grid at 10%, 100%, 800% zoom!
        for zoom in [0.1, 1.0, 8.0] {
            let px_per_in = 96.0 * zoom;
            for ix in 0..20 {
                for iy in 0..14 {
                    let px = ix as f64 * 0.9 + 0.5;
                    let py = iy as f64 * 0.8 + 0.5;
                    let brute = hit_test_page(&page, px, py, px_per_in);
                    let fast = hit_test_page_indexed(&page, &idx, px, py, px_per_in);
                    assert_eq!(
                        fast, brute,
                        "mismatch at ({px:.2}, {py:.2}) zoom={zoom}: fast={fast:?} brute={brute:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn hostile_non_finite_and_identical_centroid_shapes_never_panic() {
        let mut page = Page::new(1, "Hostile");
        // 30 identical-centroid stacked shapes (tests flat-BVH zero-span split guard).
        for id in 1..=30 {
            page.add_shape(Shape::new_rect(id, 1.0, 1.0, 2.0, 1.0));
        }
        let mut nan_shape = Shape::new_rect(31, f64::NAN, 1.0, 2.0, 1.0);
        nan_shape.xform.pin_x = f64::NAN;
        page.add_shape(nan_shape);

        let idx = build_page_index(&page);
        assert_eq!(idx.len(), 30);
        assert!(idx.query_rect([f64::NAN, 0.0, 5.0, 5.0]).is_empty());
        assert!(idx.hit_test_point(f64::INFINITY, 1.0, 0.1).is_empty());
        let top = hit_test_page_indexed(&page, &idx, 2.0, 1.5, 96.0).unwrap();
        assert_eq!(top.shape_id, 30);
    }

    #[test]
    fn hidden_or_locked_parent_group_blocks_visible_child_hit_test() {
        let mut page = Page::new(1, "GroupLayerParity");
        page.layers.push(Layer { id: 0, name: "Visible".into(), visible: true, lock: false, ..Default::default() });
        page.layers.push(Layer { id: 1, name: "Hidden".into(), visible: false, lock: false, ..Default::default() });
        page.layers.push(Layer { id: 2, name: "Locked".into(), visible: true, lock: true, ..Default::default() });

        // Hidden Group containing a child explicitly assigned to the Visible+Unlocked layer!
        let mut child1 = Shape::new_rect(11, 0.0, 0.0, 2.0, 2.0);
        child1.layer_members = vec![0];
        let mut grp_hidden = Shape::new_rect(10, 1.0, 1.0, 2.0, 2.0);
        grp_hidden.kind = ShapeKind::Group;
        grp_hidden.geoms.clear();
        grp_hidden.layer_members = vec![1];
        grp_hidden.children = vec![11];
        page.shapes.push(child1);
        page.add_shape(grp_hidden);

        // Locked Group containing a child explicitly assigned to the Visible+Unlocked layer!
        let mut child2 = Shape::new_rect(21, 0.0, 0.0, 2.0, 2.0);
        child2.layer_members = vec![0];
        let mut grp_locked = Shape::new_rect(20, 5.0, 1.0, 2.0, 2.0);
        grp_locked.kind = ShapeKind::Group;
        grp_locked.geoms.clear();
        grp_locked.layer_members = vec![2];
        grp_locked.children = vec![21];
        page.shapes.push(child2);
        page.add_shape(grp_locked);

        let idx = build_page_index(&page);
        assert_eq!(hit_test_page(&page, 2.0, 2.0, 96.0), None);
        assert_eq!(hit_test_page_indexed(&page, &idx, 2.0, 2.0, 96.0), None);
        assert_eq!(hit_test_page(&page, 6.0, 2.0, 96.0), None);
        assert_eq!(hit_test_page_indexed(&page, &idx, 6.0, 2.0, 96.0), None);
    }

    #[test]
    fn foreign_shape_with_empty_lowering_geoms_matches_brute_force_hit_test() {
        let mut page = Page::new(1, "ForeignGeoms");

        // Foreign with `no_show: true` section
        let mut f1 = Shape::new_rect(1, 1.0, 1.0, 2.0, 1.5);
        f1.kind = ShapeKind::Foreign { media: Some(1) };
        f1.geoms = vec![GeomSection { ix: 0, no_show: true, ..GeomSection::unit_rect() }];
        page.add_shape(f1);

        // Foreign with `del: true` section
        let mut f2 = Shape::new_rect(2, 4.0, 1.0, 2.0, 1.5);
        f2.kind = ShapeKind::Foreign { media: Some(2) };
        f2.geoms = vec![GeomSection { ix: 0, del: true, ..GeomSection::unit_rect() }];
        page.add_shape(f2);

        // Foreign with degenerate `InfiniteLine`-only section (lowers to 0 VecPaths)
        let mut f3 = Shape::new_rect(3, 7.0, 1.0, 2.0, 1.5);
        f3.kind = ShapeKind::Foreign { media: Some(3) };
        f3.geoms = vec![GeomSection {
            ix: 0,
            rows: vec![GeomRow::InfiniteLine { x: 0.0, y: 0.0, a: 1.0, b: 0.0 }],
            ..Default::default()
        }];
        page.add_shape(f3);

        let idx = build_page_index(&page);
        for (px, py, expected_id) in [(2.0, 1.75, 1), (5.0, 1.75, 2), (8.0, 1.75, 3)] {
            let brute = hit_test_page(&page, px, py, 96.0);
            let fast = hit_test_page_indexed(&page, &idx, px, py, 96.0);
            assert_eq!(fast, brute);
            assert_eq!(fast, Some(HitResult { shape_id: expected_id, hit_stroke: false }));
        }
    }

    #[test]
    fn master_overhang_and_stylesheet_shadow_not_culled_at_viewport_edge() {
        use crate::draw::{draw_page_in_viewport, DrawItem, DrawOptions};
        use crate::model::{Master, MasterType, Shadow, StyleSheet};
        use officina_text::layout::PinnedFonts;

        let fonts = PinnedFonts::new().unwrap();
        let mut doc = Diagram::new();
        doc.pages[0].width_in = 12.0;
        doc.pages[0].height_in = 8.0;

        // Master #1 whose geometry overhangs right to x = 4.0 (while instance box is only w = 1.0).
        let mut m_root = Shape::new_rect(1, 0.0, 0.0, 1.0, 1.0);
        m_root.geoms = vec![GeomSection {
            ix: 0,
            rows: vec![
                GeomRow::MoveTo { x: 0.0, y: 0.0 },
                GeomRow::LineTo { x: 4.0, y: 0.0 },
                GeomRow::LineTo { x: 4.0, y: 1.0 },
                GeomRow::LineTo { x: 0.0, y: 1.0 },
                GeomRow::LineTo { x: 0.0, y: 0.0 },
            ],
            ..Default::default()
        }];
        doc.masters.push(Master {
            id: 1,
            name: "Overhang".into(),
            prompt: String::new(),
            unique_id: String::new(),
            master_type: MasterType::Normal,
            shapes: vec![m_root],
            root_shapes: vec![1],
            icon_png: None,
        });

        // StyleSheet #10 with a large +3.0 in X drop shadow.
        let mut ss = StyleSheet { id: 10, name: "BigShadow".into(), ..Default::default() };
        ss.style.shadow = Some(Shadow {
            color: Color::rgb(0x00, 0x00, 0x00),
            offset_x_in: 3.0,
            offset_y_in: 0.0,
            blur_pt: 0.0,
            opacity: 0.4,
        });
        doc.style_sheets.push(ss);

        // Shape #50: Master instance at (1..2, 1..2), overhanging to (1..5, 1..2).
        let mut inst = Shape::new_rect(50, 1.0, 1.0, 1.0, 1.0);
        inst.master_id = Some(1);
        inst.geoms.clear();
        doc.pages[0].add_shape(inst);

        // Shape #60: StyleSheet shape at (1..2, 4..5), shadow reaches (4..5, 4..5).
        let mut sh_shape = Shape::new_rect(60, 1.0, 4.0, 1.0, 1.0);
        sh_shape.style.fill_style = Some(10);
        doc.pages[0].add_shape(sh_shape);

        let plain_idx = build_page_index(&doc.pages[0]);
        let doc_idx = build_page_index_for_doc(&doc, 0).unwrap();
        let opts = DrawOptions::default();

        let has_id = |items: &[DrawItem], target: u32| {
            items.iter().any(|it| matches!(it, DrawItem::Path { shape_id: Some(id), .. } if *id == target))
        };

        // Viewport covers ONLY the overhang/shadow band x = 4.2..5.5, well past x = 2.0!
        let vp = [4.2, 0.5, 5.5, 5.5];
        for (label, idx_opt) in [
            ("plain_idx", Some(&plain_idx)),
            ("doc_idx", Some(&doc_idx)),
            ("unindexed", None),
        ] {
            let items = draw_page_in_viewport(&doc, 0, &fonts, &opts, Some(vp), idx_opt);
            assert!(has_id(&items, 50), "{label}: master overhanging geometry must not be culled");
            assert!(has_id(&items, 60), "{label}: stylesheet drop shadow must not be culled");
        }
    }
}
