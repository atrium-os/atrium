//! Custom master authoring, style propagation, and document stencil extraction
//! (`docs/spec/officina-diagram.md` §5.5).
//!
//! Provides:
//! - [`create_master_from_selection_ops`]: converts selected page shape(s) into a
//!   self-contained, normalized `[0, w] × [0, h]` [`Master`] via undoable ops,
//! - [`update_master_style_ops`]: updates a [`Master`]'s default fill, line, and/or
//!   text colour via `DiagramOp::SetMaster` and propagates changes to all
//!   non-overridden instances across every page while preserving local overrides,
//! - [`extract_document_stencil`]: builds a standalone stencil [`Diagram`] containing
//!   `doc.masters` (and any media referenced by them) ready to save as `.ostencil`
//!   or `.vssx` (paired with [`diagram_to_stencil`]).

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::model::{
    default_box_ports, CharStyle, Color, Diagram, Fill, Master, MasterId, MasterType, MediaId,
    MediaItem, Page, Shape, ShapeId, ShapeKind, ShapeStyle, Stencil, Stroke, Xform2D,
    MAX_GROUP_DEPTH, MAX_MASTERS, MAX_NAME_BYTES,
};
use crate::ops::DiagramOp;
use crate::routing::shape_page_aabb;
use crate::shapesheet::{resolve_geoms, resolve_style};

/// Hard cap on total shapes inside a single custom master built from selection.
pub const MAX_SHAPES_PER_MASTER: usize = 256;

/// Builds an atomic undoable transaction that creates a reusable [`Master`] from
/// `shape_ids` on `doc.pages[page_idx]`, normalizing the selected shape(s) to local
/// `[0, w] × [0, h]` coordinates.
///
/// For a single selected shape, links that shape on the page to the newly created
/// master (`master_id = Some(new_master_id)`, `master_shape_id = Some(1)`).
/// For a multi-shape selection, wraps the normalized shapes in a `ShapeKind::Group`
/// master root so [`crate::stencils::instantiate_master`] drops the entire composite
/// cleanly while keeping the existing page selection untouched.
///
/// Returns `(new_master_id, ops)`.
pub fn create_master_from_selection_ops(
    doc: &Diagram,
    page_idx: usize,
    shape_ids: &[ShapeId],
    name: &str,
) -> Result<(MasterId, Vec<DiagramOp>), String> {
    let Some(page) = doc.pages.get(page_idx) else {
        return Err(format!("page index {page_idx} out of bounds"));
    };
    let clean_name = name.trim();
    if clean_name.is_empty() {
        return Err("master name must not be empty".into());
    }
    if clean_name.len() > MAX_NAME_BYTES {
        return Err(format!(
            "master name exceeds MAX_NAME_BYTES ({} > {MAX_NAME_BYTES})",
            clean_name.len()
        ));
    }
    if doc.masters.len() >= MAX_MASTERS {
        return Err(format!("document reached MAX_MASTERS ({MAX_MASTERS})"));
    }

    // Deduplicate valid selected shapes while preserving caller order, skipping any
    // shape already enclosed by another selected group to avoid double-cloning.
    let mut raw_roots: Vec<ShapeId> = Vec::new();
    let mut seen_roots: HashSet<ShapeId> = HashSet::new();
    for &sid in shape_ids {
        if seen_roots.insert(sid) && page.shape(sid).is_some() {
            raw_roots.push(sid);
        }
    }
    let mut enclosed_descendants: HashSet<ShapeId> = HashSet::new();
    for &sid in &raw_roots {
        if let Some(s) = page.shape(sid) {
            for &cid in &s.children {
                collect_descendants(page, cid, 0, &mut enclosed_descendants);
            }
        }
    }
    let selected_roots: Vec<ShapeId> = raw_roots
        .into_iter()
        .filter(|sid| !enclosed_descendants.contains(sid))
        .collect();
    if selected_roots.is_empty() {
        return Err("selection contains no valid shapes on the target page".into());
    }

    // Validate dimensions, finiteness, and bounding box across selected shapes.
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;

    for &sid in &selected_roots {
        let Some(s) = page.shape(sid) else {
            return Err(format!("shape {sid} not found"));
        };
        validate_shape_tree_bounds(page, s, 0, &mut HashSet::new())?;
        let Some(aabb) = shape_page_aabb(page, sid) else {
            return Err(format!("shape {sid} has non-finite bounds"));
        };
        if !aabb.iter().all(|v| v.is_finite()) {
            return Err(format!("shape {sid} has non-finite bounds"));
        }
        min_x = min_x.min(aabb[0].min(aabb[2]));
        min_y = min_y.min(aabb[1].min(aabb[3]));
        max_x = max_x.max(aabb[0].max(aabb[2]));
        max_y = max_y.max(aabb[1].max(aabb[3]));
    }

    if !(min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite()) {
        return Err("selection bounds are non-finite".into());
    }
    let span_w = max_x - min_x;
    let span_h = max_y - min_y;
    if !span_w.is_finite() || !span_h.is_finite() || (span_w <= 0.0 && span_h <= 0.0) {
        return Err("selection must have positive finite dimensions".into());
    }

    // Clone and normalize shapes into master-local IDs `1..=k` and `[0, w] × [0, h]`.
    let mut master_shapes: Vec<Shape> = Vec::new();
    let mut next_local_id: ShapeId = 1;

    if selected_roots.len() == 1 {
        let root_sid = selected_roots[0];
        let Some(orig) = page.shape(root_sid) else {
            return Err(format!("shape {root_sid} not found"));
        };
        let mut visited = HashSet::new();
        let root_local_id = clone_into_master(
            doc,
            page,
            orig,
            Some((-min_x, -min_y)),
            0,
            &mut next_local_id,
            &mut visited,
            &mut master_shapes,
        )?;
        if let Some(root_m) = master_shapes.iter_mut().find(|s| s.id == root_local_id) {
            root_m.name = clean_name.to_string();
        }
    } else {
        let gw = span_w.max(0.01);
        let gh = span_h.max(0.01);
        let group_id = next_local_id;
        next_local_id = next_local_id.saturating_add(1);

        let mut group = Shape::new_rect(group_id, 0.0, 0.0, gw, gh);
        group.name = clean_name.to_string();
        group.kind = ShapeKind::Group;
        group.geoms.clear();
        group.style = ShapeStyle::default();
        group.connection_points = default_box_ports(gw, gh);
        master_shapes.push(group);

        let mut child_ids = Vec::with_capacity(selected_roots.len());
        for &sid in &selected_roots {
            let Some(orig) = page.shape(sid) else {
                return Err(format!("shape {sid} not found"));
            };
            let mut visited = HashSet::new();
            let cid = clone_into_master(
                doc,
                page,
                orig,
                Some((-min_x, -min_y)),
                1,
                &mut next_local_id,
                &mut visited,
                &mut master_shapes,
            )?;
            child_ids.push(cid);
        }
        if let Some(root_group) = master_shapes.first_mut() {
            root_group.children = child_ids;
        }
    }

    if master_shapes.len() > MAX_SHAPES_PER_MASTER {
        return Err(format!(
            "master shape count exceeds MAX_SHAPES_PER_MASTER ({} > {MAX_SHAPES_PER_MASTER})",
            master_shapes.len()
        ));
    }

    let max_mid = doc.masters.iter().map(|m| m.id).max().unwrap_or(0);
    let new_master_id = doc.next_id.max(1).max(max_mid.saturating_add(1));
    let new_next_id = new_master_id.saturating_add(1);
    let raw_uid = format!("officina:custom:{new_master_id}:{clean_name}");
    let unique_id = clip_utf8(&raw_uid, MAX_NAME_BYTES).to_string();

    let master = Master {
        id: new_master_id,
        name: clean_name.to_string(),
        prompt: String::new(),
        unique_id,
        master_type: MasterType::Normal,
        shapes: master_shapes,
        root_shapes: vec![1],
        icon_png: None,
    };

    let mut ops = Vec::with_capacity(3);
    ops.push(DiagramOp::SetNextId { next_id: new_next_id });
    ops.push(DiagramOp::AddMaster {
        index: doc.masters.len(),
        master: Box::new(master),
    });

    // For a single-shape selection, link the page shape directly to the new master.
    if selected_roots.len() == 1 {
        if let Some(orig) = page.shape(selected_roots[0]) {
            let mut linked = orig.clone();
            linked.master_id = Some(new_master_id);
            linked.master_shape_id = Some(1);
            ops.push(DiagramOp::SetShape {
                page_id: page.id,
                shape: Box::new(linked),
            });
        }
    }

    Ok((new_master_id, ops))
}

/// Builds an atomic undoable transaction that updates `master_id`'s default fill,
/// line colour, and/or text colour via [`DiagramOp::SetMaster`] and propagates those
/// style updates to all non-overridden instances across every page in `doc`.
///
/// An instance property is considered non-overridden when it either inherits (`None`)
/// or still equals the master's previous default value; instances with explicit local
/// overrides are preserved untouched.
pub fn update_master_style_ops(
    doc: &Diagram,
    master_id: MasterId,
    fill: Option<Color>,
    line_color: Option<Color>,
    text_color: Option<Color>,
) -> Result<Vec<DiagramOp>, String> {
    let Some(old_master) = doc.master(master_id) else {
        return Err(format!("master {master_id} not found"));
    };
    if fill.is_none() && line_color.is_none() && text_color.is_none() {
        return Ok(Vec::new());
    }

    let mut new_master = old_master.clone();
    for ms in &mut new_master.shapes {
        let is_empty_group = ms.kind == ShapeKind::Group && ms.geoms.is_empty();
        if !is_empty_group {
            if let Some(fc) = fill {
                ms.style.fill = Some(Fill::Solid(fc));
            }
            if let Some(lc) = line_color {
                let st = ms.style.stroke.get_or_insert_with(Stroke::default);
                st.color = Some(lc);
            }
        }
        if let Some(tc) = text_color {
            if !is_empty_group || !ms.text.is_empty() {
                if ms.text.char_styles.is_empty() {
                    ms.text
                        .char_styles
                        .push(CharStyle { color: tc, ..Default::default() });
                } else {
                    for cs in &mut ms.text.char_styles {
                        cs.color = tc;
                    }
                }
            }
        }
    }

    let mut ops: Vec<DiagramOp> = Vec::new();
    ops.push(DiagramOp::SetMaster {
        master: Box::new(new_master),
    });

    // Propagate updates to all non-overridden instances across all pages.
    for page in &doc.pages {
        // Build child -> parent map so group subshapes inherit their ancestor's master_id.
        let mut parent_of: HashMap<ShapeId, ShapeId> = HashMap::new();
        for s in &page.shapes {
            for &cid in &s.children {
                parent_of.entry(cid).or_insert(s.id);
            }
        }

        for shape in &page.shapes {
            let eff_master = effective_master_id(page, shape, &parent_of);
            if eff_master != Some(master_id) {
                continue;
            }
            let is_empty_group = shape.kind == ShapeKind::Group && shape.geoms.is_empty();
            let old_ms = shape
                .master_shape_id
                .and_then(|msid| old_master.find_shape(msid))
                .or_else(|| old_master.root_shape());
            let Some(old_ms) = old_ms else {
                continue;
            };

            // 1. Fill & line colour propagation.
            if !is_empty_group && (fill.is_some() || line_color.is_some()) {
                let mut new_style = shape.style.clone();
                let mut style_changed = false;

                if let Some(fc) = fill {
                    // `None` already inherits dynamically from `SetMaster` via `resolve_style`.
                    if new_style.fill.is_some() && new_style.fill == old_ms.style.fill {
                        new_style.fill = Some(Fill::Solid(fc));
                        style_changed = true;
                    }
                }
                if let Some(lc) = line_color {
                    let old_master_lc = old_ms.style.stroke.as_ref().and_then(|st| st.color);
                    if let Some(ref mut st) = new_style.stroke {
                        if st.color == old_master_lc {
                            st.color = Some(lc);
                            style_changed = true;
                        }
                    }
                }
                if style_changed && new_style != shape.style {
                    ops.push(DiagramOp::SetShapeStyle {
                        page_id: page.id,
                        shape_id: shape.id,
                        style: Box::new(new_style),
                    });
                }
            }

            // 2. Text colour propagation.
            if let Some(tc) = text_color {
                let old_master_tc = old_ms
                    .text
                    .char_styles
                    .first()
                    .map(|c| c.color)
                    .unwrap_or_else(|| CharStyle::default().color);
                let mut new_text = shape.text.clone();
                let mut text_changed = false;
                if new_text.char_styles.is_empty() {
                    if !new_text.runs.is_empty() {
                        new_text
                            .char_styles
                            .push(CharStyle { color: tc, ..Default::default() });
                        text_changed = true;
                    }
                } else {
                    for cs in &mut new_text.char_styles {
                        if cs.color == old_master_tc {
                            cs.color = tc;
                            text_changed = true;
                        }
                    }
                }
                if text_changed && new_text != shape.text {
                    ops.push(DiagramOp::SetShapeText {
                        page_id: page.id,
                        shape_id: shape.id,
                        text: Box::new(new_text),
                    });
                }
            }
        }
    }

    Ok(ops)
}

/// Builds a standalone stencil [`Diagram`] (`pages` empty) containing `doc.masters`
/// and any embedded media referenced by those masters, ready to serialize as
/// `.ostencil` (via [`diagram_to_stencil`] + [`crate::native::write_stencil`]) or
/// `.vssx`.
pub fn extract_document_stencil(doc: &Diagram, title: &str) -> Diagram {
    let clean_title = title.trim();
    let final_title = if clean_title.is_empty() {
        if doc.title.trim().is_empty() {
            "Document Stencil".to_string()
        } else {
            clip_utf8(doc.title.trim(), MAX_NAME_BYTES).to_string()
        }
    } else {
        clip_utf8(clean_title, MAX_NAME_BYTES).to_string()
    };

    let masters: Vec<Master> = doc.masters.iter().take(MAX_MASTERS).cloned().collect();

    // Retain only media assets referenced by masters so the stencil stays lean and self-contained.
    let mut used_media: HashSet<MediaId> = HashSet::new();
    let mut max_id: u32 = 0;
    for m in &masters {
        max_id = max_id.max(m.id);
        for s in &m.shapes {
            if let Some(Fill::Picture { media, .. }) = s.style.fill {
                used_media.insert(media);
            }
            if let ShapeKind::Foreign { media: Some(mid) } = s.kind {
                used_media.insert(mid);
            }
        }
    }
    let media: Vec<MediaItem> = doc
        .media
        .iter()
        .filter(|item| used_media.contains(&item.id))
        .cloned()
        .collect();
    for item in &media {
        max_id = max_id.max(item.id);
    }

    Diagram {
        title: final_title,
        theme: doc.theme.clone(),
        palette: doc.palette.clone(),
        face_names: doc.face_names.clone(),
        style_sheets: doc.style_sheets.clone(),
        masters,
        pages: Vec::new(),
        media,
        opaque_parts: Vec::new(),
        doc_cells: BTreeMap::new(),
        next_id: max_id.saturating_add(1).max(1),
        comment_authors: Vec::new(),
        comments: Vec::new(),
    }
}

/// Converts a stencil [`Diagram`] (such as one returned by [`extract_document_stencil`])
/// into a [`Stencil`] container ready for [`crate::native::write_stencil`] (`DocKind::Stencil`).
pub fn diagram_to_stencil(doc: &Diagram) -> Stencil {
    Stencil {
        name: clip_utf8(&doc.title, MAX_NAME_BYTES).to_string(),
        theme: doc.theme.clone(),
        masters: doc.masters.iter().take(MAX_MASTERS).cloned().collect(),
        media: doc.media.clone(),
    }
}

// ── Internal helpers ─────────────────────────────────────────────────────────

fn collect_descendants(page: &Page, sid: ShapeId, depth: usize, out: &mut HashSet<ShapeId>) {
    if depth > MAX_GROUP_DEPTH || !out.insert(sid) {
        return;
    }
    if let Some(s) = page.shape(sid) {
        for &cid in &s.children {
            collect_descendants(page, cid, depth + 1, out);
        }
    }
}

fn validate_shape_tree_bounds(
    page: &Page,
    shape: &Shape,
    depth: usize,
    visited: &mut HashSet<ShapeId>,
) -> Result<(), String> {
    if depth > MAX_GROUP_DEPTH {
        return Err("selection exceeds MAX_GROUP_DEPTH".into());
    }
    if !visited.insert(shape.id) {
        return Ok(());
    }
    if !shape.xform.is_finite() {
        return Err(format!("shape {} has non-finite transform", shape.id));
    }
    if shape.is_1d {
        if let Some(l) = shape.line_1d {
            if !l.is_finite() {
                return Err(format!("connector {} has non-finite endpoints", shape.id));
            }
        }
    } else if shape.xform.width <= 0.0 || shape.xform.height <= 0.0 {
        return Err(format!("shape {} must have positive width and height", shape.id));
    }
    for &cid in &shape.children {
        if let Some(child) = page.shape(cid) {
            validate_shape_tree_bounds(page, child, depth + 1, visited)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn clone_into_master(
    doc: &Diagram,
    page: &Page,
    orig: &Shape,
    shift_xy: Option<(f64, f64)>,
    depth: usize,
    next_local_id: &mut ShapeId,
    visited: &mut HashSet<ShapeId>,
    out_shapes: &mut Vec<Shape>,
) -> Result<ShapeId, String> {
    if depth > MAX_GROUP_DEPTH {
        return Err("selection exceeds MAX_GROUP_DEPTH".into());
    }
    if out_shapes.len() >= MAX_SHAPES_PER_MASTER {
        return Err(format!(
            "master shape count exceeds MAX_SHAPES_PER_MASTER ({MAX_SHAPES_PER_MASTER})"
        ));
    }
    let local_id = *next_local_id;
    *next_local_id = next_local_id.saturating_add(1);

    let mut cloned = orig.clone();
    cloned.id = local_id;
    // Materialize inherited fill/stroke/geoms so the custom master is self-contained.
    let resolved_style = resolve_style(doc, orig, None);
    if cloned.kind != ShapeKind::Group || !cloned.geoms.is_empty() {
        if cloned.style.fill.is_none() {
            cloned.style.fill = Some(resolved_style.fill);
        }
        if cloned.style.stroke.is_none() {
            cloned.style.stroke = Some(resolved_style.stroke);
        }
    }
    if cloned.geoms.is_empty() && cloned.kind != ShapeKind::Group {
        cloned.geoms = resolve_geoms(doc, orig, None);
    }
    cloned.master_id = None;
    cloned.master_shape_id = None;
    cloned.children.clear();

    if let Some((dx, dy)) = shift_xy {
        cloned.xform = Xform2D {
            pin_x: cloned.xform.pin_x + dx,
            pin_y: cloned.xform.pin_y + dy,
            ..cloned.xform
        };
        if let Some(ref mut l) = cloned.line_1d {
            l.begin_x += dx;
            l.begin_y += dy;
            l.end_x += dx;
            l.end_y += dy;
        }
    }

    let slot_idx = out_shapes.len();
    out_shapes.push(cloned);

    if !orig.children.is_empty() && visited.insert(orig.id) {
        let mut new_children = Vec::with_capacity(orig.children.len());
        for &cid in &orig.children {
            if let Some(child) = page.shape(cid) {
                // Group children already live in group-local coordinates, so no page shift.
                let new_cid = clone_into_master(
                    doc,
                    page,
                    child,
                    None,
                    depth + 1,
                    next_local_id,
                    visited,
                    out_shapes,
                )?;
                new_children.push(new_cid);
            }
        }
        if let Some(parent_slot) = out_shapes.get_mut(slot_idx) {
            parent_slot.children = new_children;
        }
    }

    Ok(local_id)
}

fn effective_master_id(
    page: &Page,
    shape: &Shape,
    parent_of: &HashMap<ShapeId, ShapeId>,
) -> Option<MasterId> {
    if let Some(mid) = shape.master_id {
        return Some(mid);
    }
    let mut cur = shape.id;
    for _ in 0..MAX_GROUP_DEPTH {
        let Some(&pid) = parent_of.get(&cur) else {
            return None;
        };
        if let Some(parent) = page.shape(pid) {
            if let Some(mid) = parent.master_id {
                return Some(mid);
            }
        }
        cur = pid;
    }
    None
}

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
