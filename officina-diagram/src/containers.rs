//! Containers, lists, swimlanes, and callouts (`docs/spec/officina-diagram.md` §4.2, D2).

use crate::model::{Page, ShapeId, StructureKind};

/// Default inner padding (inches) when auto-fitting a container around its members.
pub const DEFAULT_CONTAINER_MARGIN_IN: f64 = 0.25;

/// Auto-expands a container shape's bounding box so all its member shapes stay
/// inside with `margin_in` padding. Returns `true` if bounds changed.
pub fn update_container_bounds(page: &mut Page, container_id: ShapeId, margin_in: f64) -> bool {
    let margin = if margin_in.is_finite() && margin_in >= 0.0 { margin_in } else { DEFAULT_CONTAINER_MARGIN_IN };
    let members: Vec<ShapeId> = match page.shape(container_id) {
        Some(s)
            if matches!(
                s.structure.kind,
                StructureKind::Container { .. } | StructureKind::List { .. } | StructureKind::Swimlane { .. }
            ) =>
        {
            s.structure.members.clone()
        }
        _ => return false,
    };
    if members.is_empty() {
        return false;
    }
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for mid in members {
        if let Some(m) = page.shape(mid) {
            let x0 = m.xform.pin_x - m.xform.loc_pin_x;
            let y0 = m.xform.pin_y - m.xform.loc_pin_y;
            let x1 = x0 + m.xform.width;
            let y1 = y0 + m.xform.height;
            min_x = min_x.min(x0);
            min_y = min_y.min(y0);
            max_x = max_x.max(x1);
            max_y = max_y.max(y1);
        }
    }
    if !(min_x.is_finite() && max_x.is_finite()) {
        return false;
    }
    let Some(c) = page.shape_mut(container_id) else { return false };
    let cx0 = (c.xform.pin_x - c.xform.loc_pin_x).min(min_x - margin);
    let cy0 = (c.xform.pin_y - c.xform.loc_pin_y).min(min_y - margin);
    let cx1 = (c.xform.pin_x - c.xform.loc_pin_x + c.xform.width).max(max_x + margin);
    let cy1 = (c.xform.pin_y - c.xform.loc_pin_y + c.xform.height).max(max_y + margin);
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
