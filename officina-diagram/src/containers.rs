//! Containers, ordered lists, cross-functional swimlanes, callouts, and Data Graphics
//! (`docs/spec/officina-diagram.md` §5.6, D2).

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;

use officina_text::layout::{layout_para, Fonts};
use officina_text::model::{Align, CharAttrs, LineSpacing, ParaProps, TextDoc};
use officina_text::paint::paint_para;

use crate::draw::{DrawItem, DrawPaint, DrawStroke};
use crate::geom::{apply, invert, mul, Affine2D, FillRule, PathStep};
use crate::model::{
    rgb, Cell, CellVal, Color, ControlHandle, DataGraphicRule, DashPattern, Diagram, GeomRow,
    GeomSection, LineCap, LineJoin, Page, Shape, ShapeId, StructureKind, MAX_GROUP_DEPTH,
};
use crate::routing::{shape_page_aabb, shape_page_affine};
use crate::units::PT_PER_IN;

/// Default inner padding (inches) when auto-fitting a container around its members.
pub const DEFAULT_CONTAINER_MARGIN_IN: f64 = 0.25;

/// Visio ShapeSheet cell storing structured diagram role (`"Container"`, `"List"`, `"Callout"`).
pub const CELL_STRUCTURE_TYPE: &str = "User.msvStructureType";
/// Visio ShapeSheet cell storing `DEPENDSON(...)` membership / callout relationships.
pub const CELL_RELATIONSHIPS: &str = "Relationships";

/// `DEPENDSON` role code for container membership.
pub const DEPENDSON_CONTAINED_BY: i32 = 1;
/// `DEPENDSON` role code for callout -> target attachment.
pub const DEPENDSON_CALLOUT_TARGET: i32 = 2;
/// `DEPENDSON` role code for ordered list / swimlane membership.
pub const DEPENDSON_LIST_MEMBER: i32 = 4;

/// Formats a Visio-compatible `Relationships` formula referencing `target_id`.
pub fn format_relationships_formula(role_code: i32, target_id: ShapeId) -> String {
    format!("SUM(DEPENDSON({role_code},Sheet.{target_id}!SheetRef()))")
}

/// Parses `(role_code, sheet_id)` pairs from a Visio `Relationships` `DEPENDSON(...)` formula.
pub fn parse_depends_on_refs(formula: &str) -> Vec<(i32, ShapeId)> {
    let mut out = Vec::new();
    let upper = formula.to_ascii_uppercase();
    let bytes = upper.as_bytes();
    let needle = b"DEPENDSON(";
    let mut pos = 0usize;
    while pos + needle.len() <= bytes.len() && out.len() < 64 {
        if &bytes[pos..pos + needle.len()] == needle {
            let start = pos + needle.len();
            // Find matching closing paren at depth 1 (nested `SheetRef()` allowed).
            let mut depth = 1i32;
            let mut end = start;
            while end < bytes.len() && depth > 0 {
                match bytes[end] {
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
                end += 1;
            }
            if depth == 0 && end > start {
                let inner = &upper[start..end - 1];
                if let Some((code_part, ref_part)) = inner.split_once(',') {
                    if let Ok(code) = code_part.trim().parse::<i32>() {
                        if let Some(sheet_pos) = ref_part.find("SHEET.") {
                            let digits: String = ref_part[sheet_pos + 6..]
                                .chars()
                                .take_while(|c| c.is_ascii_digit())
                                .collect();
                            if let Ok(sid) = digits.parse::<ShapeId>() {
                                out.push((code, sid));
                            }
                        }
                    }
                }
            }
            pos = end;
        } else {
            pos += 1;
        }
    }
    out
}

/// Synchronizes `Shape::structure` (`kind`, `members`, callout `target`) from Visio
/// `User.msvStructureType` and `Relationships` (`DEPENDSON`) cells across `page`.
pub fn sync_structure_from_cells(page: &mut Page) {
    // Pass 1: infer `StructureKind` from `User.msvStructureType` when currently `None`.
    for s in &mut page.shapes {
        if matches!(s.structure.kind, StructureKind::None) {
            if let Some(st) = s.cells.get(CELL_STRUCTURE_TYPE).and_then(|c| c.val.as_str()) {
                match st.trim().to_ascii_lowercase().as_str() {
                    "container" => {
                        s.structure.kind = StructureKind::Container {
                            margin_in: DEFAULT_CONTAINER_MARGIN_IN,
                            lock_membership: false,
                        };
                    }
                    "list" => {
                        s.structure.kind = StructureKind::List {
                            horizontal: false,
                            spacing_in: 0.15,
                        };
                    }
                    "swimlane" => {
                        s.structure.kind = StructureKind::Swimlane {
                            horizontal: true,
                            header_in: 0.4,
                        };
                    }
                    "callout" => {
                        s.structure.kind = StructureKind::Callout { target: None };
                    }
                    _ => {}
                }
            }
        }
    }

    // Pass 2: collect `DEPENDSON` edges from each shape's `structure.relationships` or cell.
    let mut edges: Vec<(ShapeId, i32, ShapeId)> = Vec::new();
    for s in &page.shapes {
        let rel_str = s
            .structure
            .relationships
            .as_deref()
            .or_else(|| s.cells.get(CELL_RELATIONSHIPS).and_then(|c| c.formula.as_deref()))
            .or_else(|| s.cells.get(CELL_RELATIONSHIPS).and_then(|c| c.val.as_str()));
        if let Some(rel) = rel_str {
            for (code, target_id) in parse_depends_on_refs(rel) {
                if target_id != s.id {
                    edges.push((s.id, code, target_id));
                }
            }
        }
    }

    for (src_id, code, target_id) in edges {
        if code == DEPENDSON_CALLOUT_TARGET {
            if let Some(src) = page.shape_mut(src_id) {
                if matches!(src.structure.kind, StructureKind::Callout { .. } | StructureKind::None) {
                    src.structure.kind = StructureKind::Callout { target: Some(target_id) };
                }
            }
        } else if code == DEPENDSON_CONTAINED_BY || code == DEPENDSON_LIST_MEMBER {
            if let Some(container) = page.shape_mut(target_id) {
                if matches!(
                    container.structure.kind,
                    StructureKind::Container { .. }
                        | StructureKind::List { .. }
                        | StructureKind::Swimlane { .. }
                ) && !container.structure.members.contains(&src_id)
                {
                    container.structure.members.push(src_id);
                }
            }
        }
    }
}

/// Writes `User.msvStructureType` and `Relationships` cells on `page` from `Shape::structure`.
pub fn sync_cells_from_structure(page: &mut Page) {
    let mut rel_updates: Vec<(ShapeId, String)> = Vec::new();
    for s in &mut page.shapes {
        match s.structure.kind {
            StructureKind::None => {}
            StructureKind::Container { .. } => {
                s.cells.insert(CELL_STRUCTURE_TYPE.into(), Cell::str("Container"));
                for &m in &s.structure.members {
                    rel_updates.push((m, format_relationships_formula(DEPENDSON_CONTAINED_BY, s.id)));
                }
            }
            StructureKind::List { .. } => {
                s.cells.insert(CELL_STRUCTURE_TYPE.into(), Cell::str("List"));
                for &m in &s.structure.members {
                    rel_updates.push((m, format_relationships_formula(DEPENDSON_LIST_MEMBER, s.id)));
                }
            }
            StructureKind::Swimlane { .. } => {
                s.cells.insert(CELL_STRUCTURE_TYPE.into(), Cell::str("Swimlane"));
                for &m in &s.structure.members {
                    rel_updates.push((m, format_relationships_formula(DEPENDSON_LIST_MEMBER, s.id)));
                }
            }
            StructureKind::Callout { target } => {
                s.cells.insert(CELL_STRUCTURE_TYPE.into(), Cell::str("Callout"));
                if let Some(tid) = target {
                    let f = format_relationships_formula(DEPENDSON_CALLOUT_TARGET, tid);
                    s.structure.relationships = Some(f.clone());
                    s.cells.insert(CELL_RELATIONSHIPS.into(), Cell::str(f));
                }
            }
        }
    }
    for (mid, rel) in rel_updates {
        if let Some(m) = page.shape_mut(mid) {
            m.structure.relationships = Some(rel.clone());
            m.cells.insert(CELL_RELATIONSHIPS.into(), Cell::str(rel));
        }
    }
}

/// Returns `true` if `candidate` is an ancestor container of `node` (cycle guard).
fn is_container_ancestor(page: &Page, candidate: ShapeId, node: ShapeId) -> bool {
    let mut stack = vec![candidate];
    let mut seen = HashSet::new();
    seen.insert(candidate);
    while let Some(cur) = stack.pop() {
        if seen.len() > 512 {
            break;
        }
        if let Some(s) = page.shape(cur) {
            for &m in &s.structure.members {
                if m == node {
                    return true;
                }
                if seen.insert(m) {
                    stack.push(m);
                }
            }
        }
    }
    false
}

/// Adds `member_id` to `container_id`, updates `Relationships`, and auto-resizes or
/// reflows the container/list/swimlane. Returns `false` if locked, missing, or cyclic.
pub fn add_member_to_container(page: &mut Page, container_id: ShapeId, member_id: ShapeId) -> bool {
    if container_id == member_id || page.shape(member_id).is_none() {
        return false;
    }
    if is_container_ancestor(page, member_id, container_id) {
        return false;
    }
    let (kind, role_code) = match page.shape(container_id) {
        Some(c) => match c.structure.kind {
            StructureKind::Container { lock_membership: true, .. } => return false,
            StructureKind::Container { margin_in, .. } => (StructureKind::Container { margin_in, lock_membership: false }, DEPENDSON_CONTAINED_BY),
            StructureKind::List { horizontal, spacing_in } => (StructureKind::List { horizontal, spacing_in }, DEPENDSON_LIST_MEMBER),
            StructureKind::Swimlane { horizontal, header_in } => (StructureKind::Swimlane { horizontal, header_in }, DEPENDSON_LIST_MEMBER),
            _ => return false,
        },
        None => return false,
    };

    if let Some(c) = page.shape_mut(container_id) {
        if !c.structure.members.contains(&member_id) {
            c.structure.members.push(member_id);
        }
        let st_name = match kind {
            StructureKind::Container { .. } => "Container",
            StructureKind::List { .. } => "List",
            StructureKind::Swimlane { .. } => "Swimlane",
            _ => "",
        };
        if !st_name.is_empty() {
            c.cells.insert(CELL_STRUCTURE_TYPE.into(), Cell::str(st_name));
        }
    }

    let rel = format_relationships_formula(role_code, container_id);
    if let Some(m) = page.shape_mut(member_id) {
        m.structure.relationships = Some(rel.clone());
        m.cells.insert(CELL_RELATIONSHIPS.into(), Cell::str(rel));
    }

    match kind {
        StructureKind::Container { margin_in, .. } => {
            update_container_bounds(page, container_id, margin_in);
        }
        StructureKind::List { .. } => {
            layout_list(page, container_id);
        }
        StructureKind::Swimlane { .. } => {
            update_container_bounds(page, container_id, DEFAULT_CONTAINER_MARGIN_IN);
        }
        _ => {}
    }
    true
}

/// Removes `member_id` from `container_id` (unless locked) and clears its `Relationships` ref.
pub fn remove_member_from_container(page: &mut Page, container_id: ShapeId, member_id: ShapeId) -> bool {
    let is_list = match page.shape(container_id) {
        Some(c) => match c.structure.kind {
            StructureKind::Container { lock_membership: true, .. } => return false,
            StructureKind::List { .. } => true,
            StructureKind::Container { .. } | StructureKind::Swimlane { .. } => false,
            _ => return false,
        },
        None => return false,
    };
    let removed = if let Some(c) = page.shape_mut(container_id) {
        let before = c.structure.members.len();
        c.structure.members.retain(|&id| id != member_id);
        c.structure.members.len() < before
    } else {
        false
    };
    if removed {
        if let Some(m) = page.shape_mut(member_id) {
            m.structure.relationships = None;
            m.cells.remove(CELL_RELATIONSHIPS);
        }
        if is_list {
            layout_list(page, container_id);
        }
    }
    removed
}

/// Scans top-level shapes whose centers fall inside unlocked `container_id`, registers
/// them as members, and expands `container_id` around all members.
pub fn sync_container_membership_by_geometry(page: &mut Page, container_id: ShapeId) -> bool {
    let margin = match page.shape(container_id) {
        Some(c) => match c.structure.kind {
            StructureKind::Container { margin_in, lock_membership } if !lock_membership => margin_in,
            StructureKind::Swimlane { .. } => DEFAULT_CONTAINER_MARGIN_IN,
            _ => return false,
        },
        None => return false,
    };
    let Some(caabb) = shape_page_aabb(page, container_id) else { return false };

    let candidates: Vec<ShapeId> = page
        .top_level
        .iter()
        .copied()
        .filter(|&sid| {
            if sid == container_id {
                return false;
            }
            let Some(s) = page.shape(sid) else { return false };
            if s.is_1d || matches!(s.structure.kind, StructureKind::Callout { .. }) {
                return false;
            }
            let Some(b) = shape_page_aabb(page, sid) else { return false };
            let cx = (b[0] + b[2]) * 0.5;
            let cy = (b[1] + b[3]) * 0.5;
            cx >= caabb[0] && cx <= caabb[2] && cy >= caabb[1] && cy <= caabb[3]
        })
        .collect();

    let mut changed = false;
    for sid in candidates {
        let already = page
            .shape(container_id)
            .is_some_and(|c| c.structure.members.contains(&sid));
        if !already && add_member_to_container(page, container_id, sid) {
            changed = true;
        }
    }
    if update_container_bounds(page, container_id, margin) {
        changed = true;
    }
    changed
}

/// Translates `container_id` and all of its recursive members by `(dx, dy)` inches.
/// Returns all moved `ShapeId`s (suitable for passing straight to `reroute_connected`).
pub fn move_container_with_members(page: &mut Page, container_id: ShapeId, dx: f64, dy: f64) -> Vec<ShapeId> {
    if !dx.is_finite() || !dy.is_finite() || page.shape(container_id).is_none() {
        return Vec::new();
    }
    let mut to_move = Vec::new();
    let mut seen = HashSet::new();
    let mut stack = vec![(container_id, 0usize)];
    seen.insert(container_id);
    while let Some((sid, depth)) = stack.pop() {
        to_move.push(sid);
        if depth >= MAX_GROUP_DEPTH {
            continue;
        }
        if let Some(s) = page.shape(sid) {
            for &mid in &s.structure.members {
                if seen.insert(mid) {
                    stack.push((mid, depth + 1));
                }
            }
        }
    }

    for &sid in &to_move {
        if let Some(s) = page.shape_mut(sid) {
            s.xform.pin_x += dx;
            s.xform.pin_y += dy;
            if let Some(l) = s.line_1d.as_mut() {
                l.begin_x += dx;
                l.begin_y += dy;
                l.end_x += dx;
                l.end_y += dy;
            }
        }
    }
    to_move
}

/// Auto-expands a container shape's bounding box so all its member shapes stay
/// inside with `margin_in` padding. Returns `true` if bounds changed.
pub fn update_container_bounds(page: &mut Page, container_id: ShapeId, margin_in: f64) -> bool {
    let margin = if margin_in.is_finite() && margin_in >= 0.0 {
        margin_in
    } else {
        DEFAULT_CONTAINER_MARGIN_IN
    };
    let (members, header_left, header_top) = match page.shape(container_id) {
        Some(s) => match s.structure.kind {
            StructureKind::Container { .. } | StructureKind::List { .. } => {
                (s.structure.members.clone(), 0.0, 0.0)
            }
            StructureKind::Swimlane { horizontal, header_in } => {
                let h = header_in.max(0.0);
                if horizontal {
                    (s.structure.members.clone(), h, 0.0)
                } else {
                    (s.structure.members.clone(), 0.0, h)
                }
            }
            _ => return false,
        },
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
    if !(min_x.is_finite() && max_x.is_finite() && min_y.is_finite() && max_y.is_finite()) {
        return false;
    }
    let Some(c) = page.shape_mut(container_id) else { return false };
    let cur_x0 = c.xform.pin_x - c.xform.loc_pin_x;
    let cur_y0 = c.xform.pin_y - c.xform.loc_pin_y;
    let cur_x1 = cur_x0 + c.xform.width;
    let cur_y1 = cur_y0 + c.xform.height;

    let cx0 = cur_x0.min(min_x - margin - header_left);
    let cy0 = cur_y0.min(min_y - margin);
    let cx1 = cur_x1.max(max_x + margin);
    let cy1 = cur_y1.max(max_y + margin + header_top);

    let new_w = (cx1 - cx0).max(0.25);
    let new_h = (cy1 - cy0).max(0.25);
    let new_pin_x = cx0 + new_w * 0.5;
    let new_pin_y = cy0 + new_h * 0.5;
    let changed = (c.xform.width - new_w).abs() > 1e-6
        || (c.xform.height - new_h).abs() > 1e-6
        || (c.xform.pin_x - new_pin_x).abs() > 1e-6
        || (c.xform.pin_y - new_pin_y).abs() > 1e-6;
    if changed {
        c.xform.width = new_w;
        c.xform.height = new_h;
        c.xform.loc_pin_x = new_w * 0.5;
        c.xform.loc_pin_y = new_h * 0.5;
        c.xform.pin_x = new_pin_x;
        c.xform.pin_y = new_pin_y;
    }
    changed
}

/// Reflows an ordered `StructureKind::List` container sequentially along its primary
/// axis (`horizontal` left-to-right or vertical top-to-bottom), resizing the container
/// tightly around its members. Returns `true` if any geometry changed.
pub fn layout_list(page: &mut Page, list_id: ShapeId) -> bool {
    let (horizontal, spacing, members, anchor_x0, anchor_y1) = match page.shape(list_id) {
        Some(s) => match s.structure.kind {
            StructureKind::List { horizontal, spacing_in } => {
                let x0 = s.xform.pin_x - s.xform.loc_pin_x;
                let y1 = s.xform.pin_y - s.xform.loc_pin_y + s.xform.height;
                let sp = if spacing_in.is_finite() && spacing_in >= 0.0 { spacing_in } else { 0.15 };
                (horizontal, sp, s.structure.members.clone(), x0, y1)
            }
            _ => return false,
        },
        None => return false,
    };

    let dims: Vec<(ShapeId, f64, f64)> = members
        .iter()
        .filter_map(|&mid| {
            let m = page.shape(mid)?;
            Some((mid, m.xform.width.max(0.1), m.xform.height.max(0.1)))
        })
        .collect();
    if dims.is_empty() {
        return false;
    }

    let pad = spacing.max(0.15);
    let mut changed = false;

    if horizontal {
        let max_h = dims.iter().map(|d| d.2).fold(0.0_f64, f64::max);
        let total_h = max_h + 2.0 * pad;
        let center_y = anchor_y1 - total_h * 0.5;
        let mut cursor_x = anchor_x0 + pad;
        for &(mid, w, _) in &dims {
            let target_px = cursor_x + w * 0.5;
            let target_py = center_y;
            if let Some(m) = page.shape_mut(mid) {
                let new_px = target_px - m.xform.width * 0.5 + m.xform.loc_pin_x;
                let new_py = target_py - m.xform.height * 0.5 + m.xform.loc_pin_y;
                if (m.xform.pin_x - new_px).abs() > 1e-6 || (m.xform.pin_y - new_py).abs() > 1e-6 {
                    m.xform.pin_x = new_px;
                    m.xform.pin_y = new_py;
                    changed = true;
                }
            }
            cursor_x += w + spacing;
        }
        let total_w = (cursor_x - spacing + pad - anchor_x0).max(0.25);
        let new_px = anchor_x0 + total_w * 0.5;
        let new_py = anchor_y1 - total_h * 0.5;
        if let Some(c) = page.shape_mut(list_id) {
            if (c.xform.width - total_w).abs() > 1e-6
                || (c.xform.height - total_h).abs() > 1e-6
                || (c.xform.pin_x - new_px).abs() > 1e-6
                || (c.xform.pin_y - new_py).abs() > 1e-6
            {
                c.xform.width = total_w;
                c.xform.height = total_h;
                c.xform.loc_pin_x = total_w * 0.5;
                c.xform.loc_pin_y = total_h * 0.5;
                c.xform.pin_x = new_px;
                c.xform.pin_y = new_py;
                changed = true;
            }
        }
    } else {
        let max_w = dims.iter().map(|d| d.1).fold(0.0_f64, f64::max);
        let total_w = max_w + 2.0 * pad;
        let center_x = anchor_x0 + total_w * 0.5;
        let mut cursor_top = anchor_y1 - pad;
        for &(mid, _, h) in &dims {
            let target_px = center_x;
            let target_py = cursor_top - h * 0.5;
            if let Some(m) = page.shape_mut(mid) {
                let new_px = target_px - m.xform.width * 0.5 + m.xform.loc_pin_x;
                let new_py = target_py - m.xform.height * 0.5 + m.xform.loc_pin_y;
                if (m.xform.pin_x - new_px).abs() > 1e-6 || (m.xform.pin_y - new_py).abs() > 1e-6 {
                    m.xform.pin_x = new_px;
                    m.xform.pin_y = new_py;
                    changed = true;
                }
            }
            cursor_top -= h + spacing;
        }
        let total_h = (anchor_y1 - (cursor_top + spacing - pad)).max(0.25);
        let new_px = anchor_x0 + total_w * 0.5;
        let new_py = anchor_y1 - total_h * 0.5;
        if let Some(c) = page.shape_mut(list_id) {
            if (c.xform.width - total_w).abs() > 1e-6
                || (c.xform.height - total_h).abs() > 1e-6
                || (c.xform.pin_x - new_px).abs() > 1e-6
                || (c.xform.pin_y - new_py).abs() > 1e-6
            {
                c.xform.width = total_w;
                c.xform.height = total_h;
                c.xform.loc_pin_x = total_w * 0.5;
                c.xform.loc_pin_y = total_h * 0.5;
                c.xform.pin_x = new_px;
                c.xform.pin_y = new_py;
                changed = true;
            }
        }
    }

    changed
}

/// Moves `member_id` to `new_index` inside an ordered `List` or `Swimlane` pool and reflows it.
pub fn reorder_list_member(
    page: &mut Page,
    list_id: ShapeId,
    member_id: ShapeId,
    new_index: usize,
) -> bool {
    let is_swimlane = match page.shape_mut(list_id) {
        Some(c) => {
            let Some(pos) = c.structure.members.iter().position(|&id| id == member_id) else {
                return false;
            };
            let item = c.structure.members.remove(pos);
            let idx = new_index.min(c.structure.members.len());
            c.structure.members.insert(idx, item);
            matches!(c.structure.kind, StructureKind::Swimlane { .. })
        }
        None => return false,
    };
    if is_swimlane {
        layout_swimlane_pool(page, list_id)
    } else {
        layout_list(page, list_id)
    }
}

/// Lays out a cross-functional `Swimlane` pool and its ordered child lanes contiguously
/// (zero gaps, uniform cross-axis size, inner lane members translated with their lane).
pub fn layout_swimlane_pool(page: &mut Page, pool_id: ShapeId) -> bool {
    let (horizontal, header_in, lanes, pool_x0, pool_y1) = match page.shape(pool_id) {
        Some(p) => match p.structure.kind {
            StructureKind::Swimlane { horizontal, header_in } => {
                let x0 = p.xform.pin_x - p.xform.loc_pin_x;
                let y1 = p.xform.pin_y - p.xform.loc_pin_y + p.xform.height;
                (horizontal, header_in.max(0.0), p.structure.members.clone(), x0, y1)
            }
            _ => return false,
        },
        None => return false,
    };
    if lanes.is_empty() {
        return false;
    }

    let mut changed = false;
    // First auto-expand each child lane around any shapes inside it.
    for &lid in &lanes {
        if update_container_bounds(page, lid, DEFAULT_CONTAINER_MARGIN_IN) {
            changed = true;
        }
    }

    let lane_info: Vec<(ShapeId, f64, f64, f64, f64)> = lanes
        .iter()
        .filter_map(|&lid| {
            let l = page.shape(lid)?;
            let lx0 = l.xform.pin_x - l.xform.loc_pin_x;
            let ly0 = l.xform.pin_y - l.xform.loc_pin_y;
            Some((lid, lx0, ly0, l.xform.width.max(0.5), l.xform.height.max(0.5)))
        })
        .collect();
    if lane_info.is_empty() {
        return changed;
    }

    if horizontal {
        // Horizontal pool: header band on the left (`header_in`), lanes stacked top-to-bottom.
        let lane_w = lane_info.iter().map(|x| x.3).fold(0.0_f64, f64::max);
        let lane_x0 = pool_x0 + header_in;
        let mut cursor_top = pool_y1;
        for &(lid, old_x0, old_y0, _, lh) in &lane_info {
            let new_x0 = lane_x0;
            let new_y0 = cursor_top - lh;
            let dx = new_x0 - old_x0;
            let dy = new_y0 - old_y0;
            if dx.abs() > 1e-6 || dy.abs() > 1e-6 {
                let members: Vec<ShapeId> = page
                    .shape(lid)
                    .map(|l| l.structure.members.clone())
                    .unwrap_or_default();
                for mid in members {
                    move_container_with_members(page, mid, dx, dy);
                }
                changed = true;
            }
            if let Some(l) = page.shape_mut(lid) {
                let new_px = new_x0 + lane_w * 0.5;
                let new_py = new_y0 + lh * 0.5;
                if (l.xform.width - lane_w).abs() > 1e-6
                    || (l.xform.height - lh).abs() > 1e-6
                    || (l.xform.pin_x - new_px).abs() > 1e-6
                    || (l.xform.pin_y - new_py).abs() > 1e-6
                {
                    l.xform.width = lane_w;
                    l.xform.height = lh;
                    l.xform.loc_pin_x = lane_w * 0.5;
                    l.xform.loc_pin_y = lh * 0.5;
                    l.xform.pin_x = new_px;
                    l.xform.pin_y = new_py;
                    changed = true;
                }
            }
            cursor_top -= lh;
        }
        let total_w = header_in + lane_w;
        let total_h = (pool_y1 - cursor_top).max(0.5);
        if let Some(p) = page.shape_mut(pool_id) {
            let new_px = pool_x0 + total_w * 0.5;
            let new_py = pool_y1 - total_h * 0.5;
            if (p.xform.width - total_w).abs() > 1e-6
                || (p.xform.height - total_h).abs() > 1e-6
                || (p.xform.pin_x - new_px).abs() > 1e-6
                || (p.xform.pin_y - new_py).abs() > 1e-6
            {
                p.xform.width = total_w;
                p.xform.height = total_h;
                p.xform.loc_pin_x = total_w * 0.5;
                p.xform.loc_pin_y = total_h * 0.5;
                p.xform.pin_x = new_px;
                p.xform.pin_y = new_py;
                changed = true;
            }
        }
    } else {
        // Vertical pool: header band at the top (`header_in`), lanes placed left-to-right.
        let lane_h = lane_info.iter().map(|x| x.4).fold(0.0_f64, f64::max);
        let lane_top = pool_y1 - header_in;
        let mut cursor_x = pool_x0;
        for &(lid, old_x0, old_y0, lw, _) in &lane_info {
            let new_x0 = cursor_x;
            let new_y0 = lane_top - lane_h;
            let dx = new_x0 - old_x0;
            let dy = new_y0 - old_y0;
            if dx.abs() > 1e-6 || dy.abs() > 1e-6 {
                let members: Vec<ShapeId> = page
                    .shape(lid)
                    .map(|l| l.structure.members.clone())
                    .unwrap_or_default();
                for mid in members {
                    move_container_with_members(page, mid, dx, dy);
                }
                changed = true;
            }
            if let Some(l) = page.shape_mut(lid) {
                let new_px = new_x0 + lw * 0.5;
                let new_py = new_y0 + lane_h * 0.5;
                if (l.xform.width - lw).abs() > 1e-6
                    || (l.xform.height - lane_h).abs() > 1e-6
                    || (l.xform.pin_x - new_px).abs() > 1e-6
                    || (l.xform.pin_y - new_py).abs() > 1e-6
                {
                    l.xform.width = lw;
                    l.xform.height = lane_h;
                    l.xform.loc_pin_x = lw * 0.5;
                    l.xform.loc_pin_y = lane_h * 0.5;
                    l.xform.pin_x = new_px;
                    l.xform.pin_y = new_py;
                    changed = true;
                }
            }
            cursor_x += lw;
        }
        let total_w = (cursor_x - pool_x0).max(0.5);
        let total_h = header_in + lane_h;
        if let Some(p) = page.shape_mut(pool_id) {
            let new_px = pool_x0 + total_w * 0.5;
            let new_py = pool_y1 - total_h * 0.5;
            if (p.xform.width - total_w).abs() > 1e-6
                || (p.xform.height - total_h).abs() > 1e-6
                || (p.xform.pin_x - new_px).abs() > 1e-6
                || (p.xform.pin_y - new_py).abs() > 1e-6
            {
                p.xform.width = total_w;
                p.xform.height = total_h;
                p.xform.loc_pin_x = total_w * 0.5;
                p.xform.loc_pin_y = total_h * 0.5;
                p.xform.pin_x = new_px;
                p.xform.pin_y = new_py;
                changed = true;
            }
        }
    }
    changed
}

// ── Callouts anchored to target shapes ───────────────────────────────────────

/// Anchors `callout_id` to `target_id`, updating `User.msvStructureType`, `Relationships`,
/// the `"CalloutTail"` control handle, and the callout leader line geometry.
pub fn attach_callout(page: &mut Page, callout_id: ShapeId, target_id: ShapeId) -> bool {
    if callout_id == target_id || page.shape(callout_id).is_none() || page.shape(target_id).is_none() {
        return false;
    }
    let rel = format_relationships_formula(DEPENDSON_CALLOUT_TARGET, target_id);
    if let Some(c) = page.shape_mut(callout_id) {
        c.structure.kind = StructureKind::Callout { target: Some(target_id) };
        c.structure.relationships = Some(rel.clone());
        c.cells.insert(CELL_STRUCTURE_TYPE.into(), Cell::str("Callout"));
        c.cells.insert(CELL_RELATIONSHIPS.into(), Cell::str(rel));
    }
    update_callout_anchor(page, callout_id)
}

/// Recomputes the tail anchor point (nearest target perimeter point) for every callout
/// attached to any shape in `moved_ids` (or moved itself). Returns count updated.
pub fn update_callouts_for_target(page: &mut Page, moved_ids: &[ShapeId]) -> usize {
    if moved_ids.is_empty() {
        return 0;
    }
    let moved_set: HashSet<ShapeId> = moved_ids.iter().copied().collect();
    let affected: Vec<ShapeId> = page
        .shapes
        .iter()
        .filter_map(|s| match s.structure.kind {
            StructureKind::Callout { target: Some(tid) }
                if moved_set.contains(&tid) || moved_set.contains(&s.id) =>
            {
                Some(s.id)
            }
            _ => None,
        })
        .collect();

    let mut updated = 0usize;
    for cid in affected {
        if update_callout_anchor(page, cid) {
            updated += 1;
        }
    }
    updated
}

/// Updates one callout's tail control handle (`"CalloutTail"`) and leader geometry
/// (`GeomSection` with `ix == 1`) to point cleanly at the nearest point on its target's perimeter.
pub fn update_callout_anchor(page: &mut Page, callout_id: ShapeId) -> bool {
    let target_id = match page.shape(callout_id) {
        Some(c) => match c.structure.kind {
            StructureKind::Callout { target: Some(tid) } => tid,
            _ => return false,
        },
        None => return false,
    };
    let Some(c_aabb) = shape_page_aabb(page, callout_id) else { return false };
    let Some(t_aabb) = shape_page_aabb(page, target_id) else { return false };

    let c_center = ((c_aabb[0] + c_aabb[2]) * 0.5, (c_aabb[1] + c_aabb[3]) * 0.5);
    // Clamp callout center onto target AABB boundary to get the nearest perimeter anchor point.
    let anchor_page = nearest_point_on_aabb_border(c_center, t_aabb);

    let Some(c_xf) = shape_page_affine(page, callout_id) else { return false };
    let Some(inv_c) = invert(&c_xf) else { return false };
    let Some(c_shape) = page.shape(callout_id) else { return false };
    let tail_local = apply(&inv_c, anchor_page.0, anchor_page.1);
    let w = c_shape.xform.width;
    let h = c_shape.xform.height;
    let body_exit = nearest_point_on_aabb_border(tail_local, [0.0, 0.0, w, h]);

    let Some(c_mut) = page.shape_mut(callout_id) else { return false };
    if let Some(ctrl) = c_mut.controls.iter_mut().find(|h| h.name == "CalloutTail") {
        ctrl.x = tail_local.0;
        ctrl.y = tail_local.1;
        ctrl.x_dyn = tail_local.0;
        ctrl.y_dyn = tail_local.1;
    } else {
        c_mut.controls.push(ControlHandle {
            name: "CalloutTail".into(),
            x: tail_local.0,
            y: tail_local.1,
            x_dyn: tail_local.0,
            y_dyn: tail_local.1,
            prompt: "Move callout anchor".into(),
        });
    }

    // Maintain leader line in `GeomSection` with `ix == 1` (`no_fill = true`).
    let leader = GeomSection {
        ix: 1,
        no_fill: true,
        rows: vec![
            GeomRow::MoveTo { x: body_exit.0, y: body_exit.1 },
            GeomRow::LineTo { x: tail_local.0, y: tail_local.1 },
        ],
        ..Default::default()
    };
    if let Some(sec) = c_mut.geoms.iter_mut().find(|g| g.ix == 1) {
        *sec = leader;
    } else {
        c_mut.geoms.push(leader);
    }
    true
}

fn nearest_point_on_aabb_border(pt: (f64, f64), aabb: [f64; 4]) -> (f64, f64) {
    let cx = pt.0.clamp(aabb[0], aabb[2]);
    let cy = pt.1.clamp(aabb[1], aabb[3]);
    // If `pt` is strictly inside `aabb`, project onto the nearest edge.
    if pt.0 > aabb[0] && pt.0 < aabb[2] && pt.1 > aabb[1] && pt.1 < aabb[3] {
        let dl = pt.0 - aabb[0];
        let dr = aabb[2] - pt.0;
        let db = pt.1 - aabb[1];
        let dt = aabb[3] - pt.1;
        let m = dl.min(dr).min(db).min(dt);
        if (m - dl).abs() < 1e-9 {
            (aabb[0], pt.1)
        } else if (m - dr).abs() < 1e-9 {
            (aabb[2], pt.1)
        } else if (m - db).abs() < 1e-9 {
            (pt.0, aabb[1])
        } else {
            (pt.0, aabb[3])
        }
    } else {
        (cx, cy)
    }
}

// ── Data Graphics Lowering (ColorByValue, TextCallout, DataBar, IconSet) ─────

/// Result of evaluating a shape's [`crate::model::DataGraphic`] rules against its Shape Data.
#[derive(Debug, Clone, Default)]
pub struct DataGraphicLowered {
    /// Optional fill colour override from a matching `DataGraphicRule::ColorByValue`.
    pub fill_override: Option<Color>,
    /// Additional display-list overlay items (`TextCallout`, `DataBar`, `IconSet`) in page points.
    pub overlays: Vec<DrawItem>,
}

/// Evaluates `shape.data_graphic` rules against `shape.properties` (and `Prop.*` cells)
/// and lowers `ColorByValue`, `TextCallout`, `DataBar`, and `IconSet` into [`DrawItem`]s.
pub fn lower_data_graphic(
    doc: &Diagram,
    shape: &Shape,
    m_pt: &Affine2D,
    fonts: &dyn Fonts,
) -> DataGraphicLowered {
    let mut out = DataGraphicLowered::default();
    let Some(dg) = shape.data_graphic.as_ref() else {
        return out;
    };
    let w = shape.xform.width.max(0.25);
    let h = shape.xform.height.max(0.2);

    let mut callout_slot = 0usize;
    let mut bar_slot = 0usize;
    let mut icon_slot = 0usize;

    for rule in &dg.rules {
        match rule {
            DataGraphicRule::ColorByValue { prop, rules } => {
                if let Some(val) = lookup_shape_prop(shape, prop) {
                    let val_trim = val.trim();
                    let val_num = parse_numeric_prop(val_trim);
                    for (expected, col) in rules {
                        let exp_trim = expected.trim();
                        let matched = val_trim.eq_ignore_ascii_case(exp_trim)
                            || match (val_num, parse_numeric_prop(exp_trim)) {
                                (Some(a), Some(b)) => (a - b).abs() < 1e-9,
                                _ => false,
                            };
                        if matched {
                            out.fill_override = Some(*col);
                            break;
                        }
                    }
                }
            }
            DataGraphicRule::TextCallout { prop, label } => {
                let Some(val) = lookup_shape_prop(shape, prop) else { continue };
                let text = if label.is_empty() {
                    val.trim().to_string()
                } else {
                    format!("{}: {}", label.trim(), val.trim())
                };
                if text.is_empty() {
                    continue;
                }
                let badge_h = 0.22;
                let badge_w = ((text.chars().count() as f64) * 0.068 + 0.16).clamp(0.45, w.max(1.8));
                let x0 = (w - badge_w).max(0.0);
                let y0 = h + 0.04 + (callout_slot as f64) * (badge_h + 0.04);
                callout_slot += 1;

                // Badge background rounded-ish rect.
                let steps = local_rect_steps(x0, y0, badge_w, badge_h, m_pt);
                out.overlays.push(DrawItem::Path {
                    shape_id: Some(shape.id),
                    steps,
                    fill_rule: FillRule::NonZero,
                    fill: Some(DrawPaint::Solid(rgb(0xFF, 0xFB, 0xEB))),
                    stroke: Some(DrawStroke {
                        color: rgb(0xD9, 0x77, 0x06),
                        width_pt: 0.75,
                        cap: LineCap::Butt,
                        join: LineJoin::Round,
                        miter_limit: 4.0,
                        dash: DashPattern::Solid,
                    }),
                });

                if let Some(txt_item) =
                    build_badge_text(shape.id, &text, x0 + 0.04, y0, badge_w - 0.08, badge_h, 7.5, rgb(0x1F, 0x29, 0x37), m_pt, fonts)
                {
                    out.overlays.push(txt_item);
                }
            }
            DataGraphicRule::DataBar { prop, min, max, color } => {
                let Some(raw) = lookup_shape_prop(shape, prop) else { continue };
                let Some(v) = parse_numeric_prop(raw.as_ref()) else { continue };
                let span = max - min;
                if !span.is_finite() || span.abs() < 1e-12 {
                    continue;
                }
                let frac = ((v - min) / span).clamp(0.0, 1.0);
                let pad_x = 0.08_f64.min(w * 0.1);
                let bar_w = (w - 2.0 * pad_x).max(0.1);
                let bar_h = 0.10_f64.min(h * 0.22).max(0.05);
                let y0 = 0.06 + (bar_slot as f64) * (bar_h + 0.04);
                bar_slot += 1;

                // Track background.
                out.overlays.push(DrawItem::Path {
                    shape_id: Some(shape.id),
                    steps: local_rect_steps(pad_x, y0, bar_w, bar_h, m_pt),
                    fill_rule: FillRule::NonZero,
                    fill: Some(DrawPaint::Solid(rgb(0xE5, 0xE7, 0xEB))),
                    stroke: Some(DrawStroke {
                        color: rgb(0x9C, 0xA3, 0xAF),
                        width_pt: 0.5,
                        cap: LineCap::Butt,
                        join: LineJoin::Miter,
                        miter_limit: 4.0,
                        dash: DashPattern::Solid,
                    }),
                });

                // Filled value bar.
                let fill_w = bar_w * frac;
                if fill_w > 1e-4 {
                    let col = color.resolve(&doc.theme, &doc.palette);
                    out.overlays.push(DrawItem::Path {
                        shape_id: Some(shape.id),
                        steps: local_rect_steps(pad_x, y0, fill_w, bar_h, m_pt),
                        fill_rule: FillRule::NonZero,
                        fill: Some(DrawPaint::Solid(col)),
                        stroke: None,
                    });
                }
            }
            DataGraphicRule::IconSet { prop, thresholds } => {
                let Some(raw) = lookup_shape_prop(shape, prop) else { continue };
                let Some(v) = parse_numeric_prop(raw.as_ref()) else { continue };
                let mut sorted: Vec<f64> = thresholds.iter().copied().filter(|t| t.is_finite()).collect();
                sorted.sort_by(|a, b| a.total_cmp(b));
                let level = sorted.iter().filter(|&&th| v >= th).count();
                let max_level = sorted.len().max(1);

                let badge_col = if level == 0 {
                    rgb(0xDC, 0x26, 0x26) // Red
                } else if level >= max_level {
                    rgb(0x16, 0xA3, 0x4A) // Green
                } else {
                    rgb(0xD9, 0x77, 0x06) // Amber
                };

                let r = 0.095_f64.min(w.min(h) * 0.25).max(0.05);
                let cx = r + 0.04 + (icon_slot as f64) * (2.0 * r + 0.05);
                let cy = h - r - 0.04;
                icon_slot += 1;

                // Circular status badge.
                let circ = local_circle_steps(cx, cy, r, m_pt);
                out.overlays.push(DrawItem::Path {
                    shape_id: Some(shape.id),
                    steps: circ,
                    fill_rule: FillRule::NonZero,
                    fill: Some(DrawPaint::Solid(badge_col)),
                    stroke: Some(DrawStroke {
                        color: rgb(0xFF, 0xFF, 0xFF),
                        width_pt: 0.75,
                        cap: LineCap::Round,
                        join: LineJoin::Round,
                        miter_limit: 4.0,
                        dash: DashPattern::Solid,
                    }),
                });

                // Inner crisp status glyph (check / ! / X).
                let glyph_steps = if level >= max_level {
                    // Check mark.
                    vec![
                        apply_step(m_pt, PathStep::MoveTo(cx - r * 0.45, cy - r * 0.05)),
                        apply_step(m_pt, PathStep::LineTo(cx - r * 0.12, cy - r * 0.38)),
                        apply_step(m_pt, PathStep::LineTo(cx + r * 0.48, cy + r * 0.35)),
                    ]
                } else if level == 0 {
                    // X mark.
                    vec![
                        apply_step(m_pt, PathStep::MoveTo(cx - r * 0.38, cy - r * 0.38)),
                        apply_step(m_pt, PathStep::LineTo(cx + r * 0.38, cy + r * 0.38)),
                        apply_step(m_pt, PathStep::MoveTo(cx - r * 0.38, cy + r * 0.38)),
                        apply_step(m_pt, PathStep::LineTo(cx + r * 0.38, cy - r * 0.38)),
                    ]
                } else {
                    // Exclamation mark.
                    vec![
                        apply_step(m_pt, PathStep::MoveTo(cx, cy + r * 0.45)),
                        apply_step(m_pt, PathStep::LineTo(cx, cy - r * 0.08)),
                        apply_step(m_pt, PathStep::MoveTo(cx, cy - r * 0.32)),
                        apply_step(m_pt, PathStep::LineTo(cx, cy - r * 0.44)),
                    ]
                };
                out.overlays.push(DrawItem::Path {
                    shape_id: Some(shape.id),
                    steps: glyph_steps,
                    fill_rule: FillRule::EvenOdd,
                    fill: None,
                    stroke: Some(DrawStroke {
                        color: rgb(0xFF, 0xFF, 0xFF),
                        width_pt: 1.1,
                        cap: LineCap::Round,
                        join: LineJoin::Round,
                        miter_limit: 4.0,
                        dash: DashPattern::Solid,
                    }),
                });
            }
        }
    }

    out
}

fn lookup_shape_prop<'a>(shape: &'a Shape, prop_name: &str) -> Option<Cow<'a, str>> {
    let needle = prop_name.trim();
    if let Some(p) = shape
        .properties
        .iter()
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

fn parse_numeric_prop(raw: &str) -> Option<f64> {
    let cleaned = raw
        .trim()
        .trim_start_matches(['$', '€', '£'])
        .trim_end_matches('%')
        .replace(',', "");
    cleaned.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn local_rect_steps(x: f64, y: f64, w: f64, h: f64, m_pt: &Affine2D) -> Vec<PathStep> {
    let pts = [
        apply(m_pt, x, y),
        apply(m_pt, x + w, y),
        apply(m_pt, x + w, y + h),
        apply(m_pt, x, y + h),
    ];
    vec![
        PathStep::MoveTo(pts[0].0, pts[0].1),
        PathStep::LineTo(pts[1].0, pts[1].1),
        PathStep::LineTo(pts[2].0, pts[2].1),
        PathStep::LineTo(pts[3].0, pts[3].1),
        PathStep::Close,
    ]
}

fn local_circle_steps(cx: f64, cy: f64, r: f64, m_pt: &Affine2D) -> Vec<PathStep> {
    const K: f64 = 0.552_284_749_830_793_6;
    let k = K * r;
    let steps = [
        PathStep::MoveTo(cx + r, cy),
        PathStep::CubicTo(cx + r, cy + k, cx + k, cy + r, cx, cy + r),
        PathStep::CubicTo(cx - k, cy + r, cx - r, cy + k, cx - r, cy),
        PathStep::CubicTo(cx - r, cy - k, cx - k, cy - r, cx, cy - r),
        PathStep::CubicTo(cx + k, cy - r, cx + r, cy - k, cx + r, cy),
        PathStep::Close,
    ];
    steps.into_iter().map(|s| apply_step(m_pt, s)).collect()
}

fn apply_step(m: &Affine2D, st: PathStep) -> PathStep {
    match st {
        PathStep::MoveTo(x, y) => {
            let (nx, ny) = apply(m, x, y);
            PathStep::MoveTo(nx, ny)
        }
        PathStep::LineTo(x, y) => {
            let (nx, ny) = apply(m, x, y);
            PathStep::LineTo(nx, ny)
        }
        PathStep::CubicTo(x1, y1, x2, y2, x3, y3) => {
            let (a, b) = apply(m, x1, y1);
            let (c, d) = apply(m, x2, y2);
            let (e, f) = apply(m, x3, y3);
            PathStep::CubicTo(a, b, c, d, e, f)
        }
        PathStep::Close => PathStep::Close,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_badge_text(
    shape_id: ShapeId,
    text: &str,
    x_in: f64,
    y_in: f64,
    w_in: f64,
    h_in: f64,
    size_pt: f64,
    color_rgba: u32,
    m_pt: &Affine2D,
    fonts: &dyn Fonts,
) -> Option<DrawItem> {
    let mut tdoc = TextDoc::new();
    let attr_id = tdoc.attrs.intern(CharAttrs {
        size: Some((size_pt * 2.0).round().clamp(2.0, 200.0) as u16),
        color: Some(color_rgba >> 8),
        family: Some(Arc::from("IBM Plex Sans")),
        ..CharAttrs::default()
    });
    let bi = tdoc.push_para(text, 0, vec![(0, attr_id)]);
    tdoc.blocks.update(bi, |b| {
        if let Some(p) = b.as_para_mut() {
            p.props = ParaProps {
                align: Some(Align::Center),
                line_spacing: Some(LineSpacing::Multiple(100)),
                ..ParaProps::default()
            };
        }
    });
    let width_lu = (w_in.max(0.1) * PT_PER_IN * officina_text::LU as f64).round() as i64;
    let avail_h_lu = (h_in.max(0.1) * PT_PER_IN * officina_text::LU as f64).round() as i64;
    let p = tdoc.para(bi)?;
    let pl = layout_para(&tdoc, p, width_lu, fonts);
    let dy_lu = (avail_h_lu - pl.height) / 2;
    let mut items = Vec::new();
    paint_para(&mut items, &tdoc, fonts, &pl, &p.text, 0, dy_lu, None);
    if items.is_empty() {
        return None;
    }
    let lu_to_in = 1.0 / (PT_PER_IN * officina_text::LU as f64);
    let lu_to_local: Affine2D = [lu_to_in, 0.0, 0.0, -lu_to_in, x_in, y_in + h_in];
    let text_xf = mul(m_pt, &lu_to_local);
    Some(DrawItem::Text {
        shape_id,
        xf: text_xf,
        items,
        plain_text: text.to_string(),
    })
}
