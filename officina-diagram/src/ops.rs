//! Invertible document operations, interactive `LivePreview`, and clipboard
//! copy/paste/duplicate (`docs/spec/officina-diagram.md` §5.2, §5.4).

use std::collections::{BTreeMap, HashMap, HashSet};

use officina_core::history::{History, Op};

use crate::geom::{apply, mul, shape_to_parent};
use crate::model::*;

/// Atomic, invertible edit operation on a [`Diagram`].
#[derive(Debug, Clone, PartialEq)]
pub enum DiagramOp {
    Noop,
    InsertShape {
        page_id: PageId,
        shape: Box<Shape>,
        parent: Option<ShapeId>,
        z_index: usize,
    },
    RemoveShape {
        page_id: PageId,
        shape_id: ShapeId,
    },
    SetShape {
        page_id: PageId,
        shape: Box<Shape>,
    },
    SetShapeXform {
        page_id: PageId,
        shape_id: ShapeId,
        xform: Xform2D,
    },
    SetShapeLine1D {
        page_id: PageId,
        shape_id: ShapeId,
        line_1d: Option<Line1D>,
    },
    SetShapeStyle {
        page_id: PageId,
        shape_id: ShapeId,
        style: Box<ShapeStyle>,
    },
    SetShapeText {
        page_id: PageId,
        shape_id: ShapeId,
        text: Box<ShapeText>,
    },
    SetShapeCell {
        page_id: PageId,
        shape_id: ShapeId,
        name: String,
        cell: Option<Cell>,
    },
    SetShapeLayerMembers {
        page_id: PageId,
        shape_id: ShapeId,
        layers: Vec<LayerId>,
    },
    ReorderTopLevel {
        page_id: PageId,
        shape_id: ShapeId,
        to_index: usize,
    },
    InsertConnect {
        page_id: PageId,
        index: usize,
        connect: Connect,
    },
    RemoveConnect {
        page_id: PageId,
        index: usize,
    },
    AddPage {
        index: usize,
        page: Box<Page>,
    },
    RemovePage {
        index: usize,
    },
    SetPageMeta {
        page_id: PageId,
        name: String,
        width_in: f64,
        height_in: f64,
        is_background: bool,
        back_page: Option<PageId>,
        auto_expand: bool,
        grid_spacing_in: f64,
        routing: PageRouting,
    },
    SetLayer {
        page_id: PageId,
        layer: Layer,
    },
    RemoveLayer {
        page_id: PageId,
        layer_id: LayerId,
    },
    AddMaster {
        index: usize,
        master: Box<Master>,
    },
    RemoveMaster {
        index: usize,
    },
    SetNextId {
        next_id: u32,
    },
    SetTheme {
        theme: Theme,
    },
    AddComment {
        index: usize,
        comment: CommentEntry,
    },
    EditComment {
        comment_id: u32,
        text: String,
    },
    SetCommentResolved {
        comment_id: u32,
        resolved: bool,
    },
    DeleteComment {
        comment_id: u32,
    },
    SetCommentAuthor {
        author: CommentAuthor,
    },
    RemoveCommentAuthor {
        author_id: u32,
    },
    SetGuide {
        page_id: PageId,
        guide: Guide,
    },
    RemoveGuide {
        page_id: PageId,
        guide_id: u32,
    },
    SetMaster {
        master: Box<Master>,
    },
}

impl Op<Diagram> for DiagramOp {
    fn apply(self, doc: &mut Diagram) -> Self {
        match self {
            DiagramOp::Noop => DiagramOp::Noop,
            DiagramOp::InsertShape { page_id, shape, parent, z_index } => {
                let Some(page) = doc.page_mut(page_id) else {
                    return DiagramOp::Noop;
                };
                let sid = shape.id;
                match page.shapes.binary_search_by_key(&sid, |s| s.id) {
                    Ok(_) => return DiagramOp::Noop,
                    Err(pos) => page.shapes.insert(pos, *shape),
                }
                match parent {
                    None => {
                        let idx = z_index.min(page.top_level.len());
                        page.top_level.insert(idx, sid);
                    }
                    Some(gid) => {
                        if let Some(g) = page.shape_mut(gid) {
                            let idx = z_index.min(g.children.len());
                            g.children.insert(idx, sid);
                        } else {
                            let idx = z_index.min(page.top_level.len());
                            page.top_level.insert(idx, sid);
                        }
                    }
                }
                DiagramOp::RemoveShape { page_id, shape_id: sid }
            }
            DiagramOp::RemoveShape { page_id, shape_id } => {
                let Some(page) = doc.page_mut(page_id) else {
                    return DiagramOp::Noop;
                };
                let Some(pos) = page.shapes.iter().position(|s| s.id == shape_id) else {
                    return DiagramOp::Noop;
                };
                let mut parent = None;
                let mut z_index = 0usize;
                if let Some(idx) = page.top_level.iter().position(|&id| id == shape_id) {
                    page.top_level.remove(idx);
                    z_index = idx;
                } else {
                    for s in &mut page.shapes {
                        if let Some(idx) = s.children.iter().position(|&id| id == shape_id) {
                            parent = Some(s.id);
                            z_index = idx;
                            s.children.remove(idx);
                            break;
                        }
                    }
                }
                let removed = page.shapes.remove(pos);
                DiagramOp::InsertShape {
                    page_id,
                    shape: Box::new(removed),
                    parent,
                    z_index,
                }
            }
            DiagramOp::SetShape { page_id, shape } => {
                let Some(page) = doc.page_mut(page_id) else {
                    return DiagramOp::Noop;
                };
                let Some(slot) = page.shape_mut(shape.id) else {
                    return DiagramOp::Noop;
                };
                let prev = std::mem::replace(slot, *shape);
                DiagramOp::SetShape { page_id, shape: Box::new(prev) }
            }
            DiagramOp::SetShapeXform { page_id, shape_id, xform } => {
                let Some(s) = doc.page_mut(page_id).and_then(|p| p.shape_mut(shape_id)) else {
                    return DiagramOp::Noop;
                };
                let prev = std::mem::replace(&mut s.xform, xform);
                DiagramOp::SetShapeXform { page_id, shape_id, xform: prev }
            }
            DiagramOp::SetShapeLine1D { page_id, shape_id, line_1d } => {
                let Some(s) = doc.page_mut(page_id).and_then(|p| p.shape_mut(shape_id)) else {
                    return DiagramOp::Noop;
                };
                let prev = std::mem::replace(&mut s.line_1d, line_1d);
                DiagramOp::SetShapeLine1D { page_id, shape_id, line_1d: prev }
            }
            DiagramOp::SetShapeStyle { page_id, shape_id, style } => {
                let Some(s) = doc.page_mut(page_id).and_then(|p| p.shape_mut(shape_id)) else {
                    return DiagramOp::Noop;
                };
                let prev = std::mem::replace(&mut s.style, *style);
                DiagramOp::SetShapeStyle { page_id, shape_id, style: Box::new(prev) }
            }
            DiagramOp::SetShapeText { page_id, shape_id, text } => {
                let Some(s) = doc.page_mut(page_id).and_then(|p| p.shape_mut(shape_id)) else {
                    return DiagramOp::Noop;
                };
                let prev = std::mem::replace(&mut s.text, *text);
                DiagramOp::SetShapeText { page_id, shape_id, text: Box::new(prev) }
            }
            DiagramOp::SetShapeCell { page_id, shape_id, name, cell } => {
                let Some(s) = doc.page_mut(page_id).and_then(|p| p.shape_mut(shape_id)) else {
                    return DiagramOp::Noop;
                };
                let prev = match cell {
                    Some(c) => s.cells.insert(name.clone(), c),
                    None => s.cells.remove(&name),
                };
                DiagramOp::SetShapeCell { page_id, shape_id, name, cell: prev }
            }
            DiagramOp::SetShapeLayerMembers { page_id, shape_id, layers } => {
                let Some(s) = doc.page_mut(page_id).and_then(|p| p.shape_mut(shape_id)) else {
                    return DiagramOp::Noop;
                };
                let prev = std::mem::replace(&mut s.layer_members, layers);
                DiagramOp::SetShapeLayerMembers { page_id, shape_id, layers: prev }
            }
            DiagramOp::ReorderTopLevel { page_id, shape_id, to_index } => {
                let Some(page) = doc.page_mut(page_id) else {
                    return DiagramOp::Noop;
                };
                let Some(old_idx) = page.top_level.iter().position(|&id| id == shape_id) else {
                    return DiagramOp::Noop;
                };
                page.top_level.remove(old_idx);
                let idx = to_index.min(page.top_level.len());
                page.top_level.insert(idx, shape_id);
                DiagramOp::ReorderTopLevel { page_id, shape_id, to_index: old_idx }
            }
            DiagramOp::InsertConnect { page_id, index, connect } => {
                let Some(page) = doc.page_mut(page_id) else {
                    return DiagramOp::Noop;
                };
                let idx = index.min(page.connects.len());
                page.connects.insert(idx, connect);
                DiagramOp::RemoveConnect { page_id, index: idx }
            }
            DiagramOp::RemoveConnect { page_id, index } => {
                let Some(page) = doc.page_mut(page_id) else {
                    return DiagramOp::Noop;
                };
                if index >= page.connects.len() {
                    return DiagramOp::Noop;
                }
                let connect = page.connects.remove(index);
                DiagramOp::InsertConnect { page_id, index, connect }
            }
            DiagramOp::AddPage { index, page } => {
                let idx = index.min(doc.pages.len());
                doc.pages.insert(idx, *page);
                DiagramOp::RemovePage { index: idx }
            }
            DiagramOp::RemovePage { index } => {
                if index >= doc.pages.len() {
                    return DiagramOp::Noop;
                }
                let page = doc.pages.remove(index);
                DiagramOp::AddPage { index, page: Box::new(page) }
            }
            DiagramOp::SetPageMeta {
                page_id,
                name,
                width_in,
                height_in,
                is_background,
                back_page,
                auto_expand,
                grid_spacing_in,
                routing,
            } => {
                let Some(page) = doc.page_mut(page_id) else {
                    return DiagramOp::Noop;
                };
                let prev = DiagramOp::SetPageMeta {
                    page_id,
                    name: std::mem::replace(&mut page.name, name),
                    width_in: std::mem::replace(&mut page.width_in, width_in),
                    height_in: std::mem::replace(&mut page.height_in, height_in),
                    is_background: std::mem::replace(&mut page.is_background, is_background),
                    back_page: std::mem::replace(&mut page.back_page, back_page),
                    auto_expand: std::mem::replace(&mut page.auto_expand, auto_expand),
                    grid_spacing_in: std::mem::replace(&mut page.grid_spacing_in, grid_spacing_in),
                    routing: std::mem::replace(&mut page.routing, routing),
                };
                prev
            }
            DiagramOp::SetLayer { page_id, layer } => {
                let Some(page) = doc.page_mut(page_id) else {
                    return DiagramOp::Noop;
                };
                let lid = layer.id;
                if let Some(existing) = page.layers.iter_mut().find(|l| l.id == lid) {
                    let prev = std::mem::replace(existing, layer);
                    DiagramOp::SetLayer { page_id, layer: prev }
                } else {
                    page.layers.push(layer);
                    DiagramOp::RemoveLayer { page_id, layer_id: lid }
                }
            }
            DiagramOp::RemoveLayer { page_id, layer_id } => {
                let Some(page) = doc.page_mut(page_id) else {
                    return DiagramOp::Noop;
                };
                let Some(pos) = page.layers.iter().position(|l| l.id == layer_id) else {
                    return DiagramOp::Noop;
                };
                let layer = page.layers.remove(pos);
                DiagramOp::SetLayer { page_id, layer }
            }
            DiagramOp::AddMaster { index, master } => {
                if doc.masters.len() >= MAX_MASTERS {
                    return DiagramOp::Noop;
                }
                let idx = index.min(doc.masters.len());
                doc.masters.insert(idx, *master);
                DiagramOp::RemoveMaster { index: idx }
            }
            DiagramOp::RemoveMaster { index } => {
                if index >= doc.masters.len() {
                    return DiagramOp::Noop;
                }
                let master = doc.masters.remove(index);
                DiagramOp::AddMaster { index, master: Box::new(master) }
            }
            DiagramOp::SetNextId { next_id } => {
                let prev = std::mem::replace(&mut doc.next_id, next_id);
                DiagramOp::SetNextId { next_id: prev }
            }
            DiagramOp::SetTheme { theme } => {
                let prev = std::mem::replace(&mut doc.theme, theme);
                DiagramOp::SetTheme { theme: prev }
            }
            DiagramOp::AddComment { index, comment } => {
                if !comment.x_in.is_finite()
                    || !comment.y_in.is_finite()
                    || comment.text.len() > MAX_COMMENT_BYTES
                    || comment.date_iso.len() > MAX_NAME_BYTES
                {
                    return DiagramOp::Noop;
                }
                if doc.comments.iter().any(|c| c.id == comment.id) {
                    return DiagramOp::Noop;
                }
                let page_count = doc
                    .comments
                    .iter()
                    .filter(|c| c.page_id == comment.page_id)
                    .count();
                if page_count >= MAX_COMMENTS_PER_PAGE {
                    return DiagramOp::Noop;
                }
                let cid = comment.id;
                let idx = index.min(doc.comments.len());
                doc.comments.insert(idx, comment);
                DiagramOp::DeleteComment { comment_id: cid }
            }
            DiagramOp::EditComment { comment_id, text } => {
                if text.len() > MAX_COMMENT_BYTES {
                    return DiagramOp::Noop;
                }
                let Some(c) = doc.comments.iter_mut().find(|c| c.id == comment_id) else {
                    return DiagramOp::Noop;
                };
                let prev = std::mem::replace(&mut c.text, text);
                DiagramOp::EditComment { comment_id, text: prev }
            }
            DiagramOp::SetCommentResolved { comment_id, resolved } => {
                let Some(c) = doc.comments.iter_mut().find(|c| c.id == comment_id) else {
                    return DiagramOp::Noop;
                };
                let prev = std::mem::replace(&mut c.resolved, resolved);
                DiagramOp::SetCommentResolved { comment_id, resolved: prev }
            }
            DiagramOp::DeleteComment { comment_id } => {
                let Some(pos) = doc.comments.iter().position(|c| c.id == comment_id) else {
                    return DiagramOp::Noop;
                };
                let comment = doc.comments.remove(pos);
                DiagramOp::AddComment { index: pos, comment }
            }
            DiagramOp::SetCommentAuthor { author } => {
                if author.name.len() > MAX_NAME_BYTES || author.initials.len() > MAX_NAME_BYTES {
                    return DiagramOp::Noop;
                }
                let aid = author.id;
                if let Some(existing) = doc.comment_authors.iter_mut().find(|a| a.id == aid) {
                    let prev = std::mem::replace(existing, author);
                    DiagramOp::SetCommentAuthor { author: prev }
                } else {
                    if doc.comment_authors.len() >= MAX_COMMENT_AUTHORS {
                        return DiagramOp::Noop;
                    }
                    doc.comment_authors.push(author);
                    DiagramOp::RemoveCommentAuthor { author_id: aid }
                }
            }
            DiagramOp::RemoveCommentAuthor { author_id } => {
                let Some(pos) = doc.comment_authors.iter().position(|a| a.id == author_id) else {
                    return DiagramOp::Noop;
                };
                let author = doc.comment_authors.remove(pos);
                DiagramOp::SetCommentAuthor { author }
            }
            DiagramOp::SetGuide { page_id, guide } => {
                if !guide.pos_in.is_finite() {
                    return DiagramOp::Noop;
                }
                let Some(page) = doc.page_mut(page_id) else {
                    return DiagramOp::Noop;
                };
                let gid = guide.id;
                if let Some(existing) = page.guides.iter_mut().find(|g| g.id == gid) {
                    let prev = std::mem::replace(existing, guide);
                    DiagramOp::SetGuide { page_id, guide: prev }
                } else {
                    if page.guides.len() >= MAX_GUIDES_PER_PAGE {
                        return DiagramOp::Noop;
                    }
                    page.guides.push(guide);
                    DiagramOp::RemoveGuide { page_id, guide_id: gid }
                }
            }
            DiagramOp::RemoveGuide { page_id, guide_id } => {
                let Some(page) = doc.page_mut(page_id) else {
                    return DiagramOp::Noop;
                };
                let Some(pos) = page.guides.iter().position(|g| g.id == guide_id) else {
                    return DiagramOp::Noop;
                };
                let guide = page.guides.remove(pos);
                DiagramOp::SetGuide { page_id, guide }
            }
            DiagramOp::SetMaster { master } => {
                if master.name.len() > MAX_NAME_BYTES
                    || master.prompt.len() > MAX_NAME_BYTES
                    || master.unique_id.len() > MAX_NAME_BYTES
                {
                    return DiagramOp::Noop;
                }
                let mid = master.id;
                if let Some(existing) = doc.masters.iter_mut().find(|m| m.id == mid) {
                    let prev = std::mem::replace(existing, *master);
                    DiagramOp::SetMaster { master: Box::new(prev) }
                } else {
                    if doc.masters.len() >= MAX_MASTERS {
                        return DiagramOp::Noop;
                    }
                    let idx = doc.masters.len();
                    doc.masters.push(*master);
                    DiagramOp::RemoveMaster { index: idx }
                }
            }
        }
    }
}

/// Builds a z-order reorder op for `shape_id` on `page_id`:
/// `BringToFront`, `SendToBack`, `BringForward`, `SendBackward`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZOrderAction {
    BringToFront,
    SendToBack,
    BringForward,
    SendBackward,
}

pub fn reorder_op(doc: &Diagram, page_id: PageId, shape_id: ShapeId, action: ZOrderAction) -> Option<DiagramOp> {
    let page = doc.page(page_id)?;
    let idx = page.top_level.iter().position(|&id| id == shape_id)?;
    let last = page.top_level.len().saturating_sub(1);
    let to_index = match action {
        ZOrderAction::BringToFront => last,
        ZOrderAction::SendToBack => 0,
        ZOrderAction::BringForward => (idx + 1).min(last),
        ZOrderAction::SendBackward => idx.saturating_sub(1),
    };
    if to_index == idx {
        return None;
    }
    Some(DiagramOp::ReorderTopLevel { page_id, shape_id, to_index })
}

/// Builds an atomic transaction that groups `member_ids` (top-level shapes on `page_id`)
/// into a new `ShapeKind::Group`, converting children into group-local coordinates.
pub fn group_shapes_ops(doc: &mut Diagram, page_id: PageId, member_ids: &[ShapeId]) -> Option<(ShapeId, Vec<DiagramOp>)> {
    let page = doc.page(page_id)?;
    let members: Vec<ShapeId> = page
        .top_level
        .iter()
        .copied()
        .filter(|id| member_ids.contains(id))
        .collect();
    if members.len() < 2 {
        return None;
    }
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut first_z = page.top_level.len();
    for &sid in &members {
        if let Some(pos) = page.top_level.iter().position(|&x| x == sid) {
            first_z = first_z.min(pos);
        }
        let s = page.shape(sid)?;
        let xf = shape_to_parent(&s.xform);
        for &(lx, ly) in &[(0.0, 0.0), (s.xform.width, 0.0), (s.xform.width, s.xform.height), (0.0, s.xform.height)] {
            let (gx, gy) = apply(&xf, lx, ly);
            min_x = min_x.min(gx);
            min_y = min_y.min(gy);
            max_x = max_x.max(gx);
            max_y = max_y.max(gy);
        }
    }
    if !(min_x.is_finite() && max_x.is_finite()) {
        return None;
    }
    let gw = (max_x - min_x).max(0.01);
    let gh = (max_y - min_y).max(0.01);
    let old_next = doc.next_id;
    let gid = old_next.max(1);
    let new_next = gid.saturating_add(1);

    let mut group = Shape::new_rect(gid, min_x, min_y, gw, gh);
    group.name = format!("Group.{gid}");
    group.kind = ShapeKind::Group;
    group.geoms.clear();
    group.style = ShapeStyle::default();
    group.connection_points.clear();

    let mut ops = Vec::new();
    ops.push(DiagramOp::SetNextId { next_id: new_next });
    ops.push(DiagramOp::InsertShape {
        page_id,
        shape: Box::new(group),
        parent: None,
        z_index: first_z,
    });

    // Move each member out of top_level and into the group with group-local pin coords.
    let page_snapshot = doc.page(page_id)?.clone();
    for (ci, &sid) in members.iter().enumerate() {
        let mut child = page_snapshot.shape(sid)?.clone();
        child.xform.pin_x -= min_x;
        child.xform.pin_y -= min_y;
        ops.push(DiagramOp::RemoveShape { page_id, shape_id: sid });
        ops.push(DiagramOp::InsertShape {
            page_id,
            shape: Box::new(child),
            parent: Some(gid),
            z_index: ci,
        });
    }
    Some((gid, ops))
}

/// Builds an atomic transaction that ungroups `group_id` on `page_id`, promoting
/// its children back to `top_level` in page coordinates while preserving `<Connects>`.
pub fn ungroup_shape_ops(doc: &Diagram, page_id: PageId, group_id: ShapeId) -> Option<Vec<DiagramOp>> {
    let page = doc.page(page_id)?;
    let group = page.shape(group_id)?;
    if group.kind != ShapeKind::Group {
        return None;
    }
    let gz = page.top_level.iter().position(|&id| id == group_id)?;
    let g_xf = shape_to_parent(&group.xform);
    let mut ops = Vec::new();
    let children = group.children.clone();
    for (idx, &cid) in children.iter().enumerate() {
        let mut child = page.shape(cid)?.clone();
        let c_xf = mul(&g_xf, &shape_to_parent(&child.xform));
        // Convert child pin into page coordinates; accumulate angle (negating under reflection).
        let (px, py) = apply(&c_xf, child.xform.loc_pin_x, child.xform.loc_pin_y);
        child.xform.pin_x = px;
        child.xform.pin_y = py;
        if group.xform.flip_x ^ group.xform.flip_y {
            child.xform.angle = group.xform.angle - child.xform.angle;
        } else {
            child.xform.angle += group.xform.angle;
        }
        child.xform.flip_x ^= group.xform.flip_x;
        child.xform.flip_y ^= group.xform.flip_y;
        ops.push(DiagramOp::RemoveShape { page_id, shape_id: cid });
        ops.push(DiagramOp::InsertShape {
            page_id,
            shape: Box::new(child),
            parent: None,
            z_index: gz + idx,
        });
    }
    ops.push(DiagramOp::RemoveShape { page_id, shape_id: group_id });
    Some(ops)
}

// ── LivePreview (interactive drag without polluting History / Journal) ────────

#[derive(Debug, Clone)]
struct PreviewSnapshot {
    shape_id: ShapeId,
    xform: Xform2D,
    line_1d: Option<Line1D>,
    geoms: Vec<GeomSection>,
}

/// Transient interactive drag/resize preview (§5.2): mutates `Diagram` directly
/// on `PointerMove` without touching `History` or `Journal`, then either commits
/// a single atomic `Transaction<DiagramOp>` on `PointerUp` or cancels cleanly on
/// `Escape` without clearing the redo stack.
#[derive(Debug, Clone)]
pub struct LivePreview {
    page_id: PageId,
    snapshots: Vec<PreviewSnapshot>,
}

impl LivePreview {
    /// Captures the pre-drag state of `shape_ids` on `page_id`.
    pub fn begin(doc: &Diagram, page_id: PageId, shape_ids: &[ShapeId]) -> Option<Self> {
        let page = doc.page(page_id)?;
        let mut snapshots = Vec::with_capacity(shape_ids.len());
        let mut seen = HashSet::new();
        for &sid in shape_ids {
            if !seen.insert(sid) {
                continue;
            }
            if let Some(s) = page.shape(sid) {
                snapshots.push(PreviewSnapshot {
                    shape_id: sid,
                    xform: s.xform,
                    line_1d: s.line_1d,
                    geoms: s.geoms.clone(),
                });
            }
        }
        (!snapshots.is_empty()).then_some(LivePreview { page_id, snapshots })
    }

    pub fn page_id(&self) -> PageId {
        self.page_id
    }

    /// Commits the current post-drag state on `doc` as ONE transaction in `history`
    /// and returns the forward `Vec<DiagramOp>` for journal persistence.
    pub fn commit(
        self,
        doc: &mut Diagram,
        history: &mut History<DiagramOp>,
        label: &str,
    ) -> Vec<DiagramOp> {
        let mut forward = Vec::new();
        let mut inverse = Vec::new();
        if let Some(page) = doc.page(self.page_id) {
            for snap in &self.snapshots {
                let Some(cur) = page.shape(snap.shape_id) else { continue };
                if cur.geoms != snap.geoms {
                    let mut old_shape = cur.clone();
                    old_shape.xform = snap.xform;
                    old_shape.line_1d = snap.line_1d;
                    old_shape.geoms = snap.geoms.clone();
                    forward.push(DiagramOp::SetShape {
                        page_id: self.page_id,
                        shape: Box::new(cur.clone()),
                    });
                    inverse.push(DiagramOp::SetShape {
                        page_id: self.page_id,
                        shape: Box::new(old_shape),
                    });
                } else {
                    if cur.xform != snap.xform {
                        forward.push(DiagramOp::SetShapeXform {
                            page_id: self.page_id,
                            shape_id: snap.shape_id,
                            xform: cur.xform,
                        });
                        inverse.push(DiagramOp::SetShapeXform {
                            page_id: self.page_id,
                            shape_id: snap.shape_id,
                            xform: snap.xform,
                        });
                    }
                    if cur.line_1d != snap.line_1d {
                        forward.push(DiagramOp::SetShapeLine1D {
                            page_id: self.page_id,
                            shape_id: snap.shape_id,
                            line_1d: cur.line_1d,
                        });
                        inverse.push(DiagramOp::SetShapeLine1D {
                            page_id: self.page_id,
                            shape_id: snap.shape_id,
                            line_1d: snap.line_1d,
                        });
                    }
                }
            }
        }
        if !inverse.is_empty() {
            history.record_applied(label, inverse);
        }
        forward
    }

    /// Cancels the preview, restoring pre-drag state without touching `History` or redo.
    pub fn cancel(self, doc: &mut Diagram) {
        if let Some(page) = doc.page_mut(self.page_id) {
            for snap in self.snapshots {
                if let Some(s) = page.shape_mut(snap.shape_id) {
                    s.xform = snap.xform;
                    s.line_1d = snap.line_1d;
                    s.geoms = snap.geoms;
                }
            }
        }
    }
}

// ── Copy / Paste / Duplicate (§5.4) ──────────────────────────────────────────

/// Self-contained selection payload for copy/paste/duplicate across pages or documents.
#[derive(Debug, Clone, PartialEq)]
pub struct ClipboardBundle {
    pub shapes: Vec<Shape>,
    pub top_level: Vec<ShapeId>,
    pub connects: Vec<Connect>,
    pub masters: Vec<Master>,
}

/// Copies `selected` shapes (including nested group children, internal connects,
/// and referenced masters) from `page_id`.
pub fn copy_selection(doc: &Diagram, page_id: PageId, selected: &[ShapeId]) -> Option<ClipboardBundle> {
    let page = doc.page(page_id)?;
    let mut included: HashSet<ShapeId> = HashSet::new();
    let mut top_level = Vec::new();
    for &sid in &page.top_level {
        if selected.contains(&sid) {
            top_level.push(sid);
            collect_subtree(page, sid, &mut included, 0);
        }
    }
    // Also allow selecting a shape inside a group directly.
    for &sid in selected {
        if !included.contains(&sid) && page.shape(sid).is_some() {
            top_level.push(sid);
            collect_subtree(page, sid, &mut included, 0);
        }
    }
    if included.is_empty() {
        return None;
    }

    let mut shapes = Vec::new();
    let mut master_ids = HashSet::new();
    for s in &page.shapes {
        if included.contains(&s.id) {
            if let Some(mid) = s.master_id {
                master_ids.insert(mid);
            }
            shapes.push(s.clone());
        }
    }
    // Preserve internal connects only; external glue detaches to free coordinates on paste.
    let connects: Vec<Connect> = page
        .connects
        .iter()
        .filter(|c| included.contains(&c.from_sheet) && included.contains(&c.to_sheet))
        .cloned()
        .collect();
    let masters: Vec<Master> = doc
        .masters
        .iter()
        .filter(|m| master_ids.contains(&m.id))
        .cloned()
        .collect();

    Some(ClipboardBundle { shapes, top_level, connects, masters })
}

fn collect_subtree(page: &Page, sid: ShapeId, out: &mut HashSet<ShapeId>, depth: usize) {
    if depth > MAX_GROUP_DEPTH || !out.insert(sid) {
        return;
    }
    if let Some(s) = page.shape(sid) {
        for &cid in &s.children {
            collect_subtree(page, cid, out, depth + 1);
        }
    }
}

/// Builds a `Vec<DiagramOp>` transaction pasting `bundle` onto `page_id` shifted by
/// `(dx, dy)` inches, allocating fresh `ShapeId`s, remapping internal `<Connects>`,
/// `Sheet.N!` formulas, group `children`, and `Structure` member/callout refs, and
/// embedding any missing `Master`s.
pub fn paste_selection_ops(
    doc: &Diagram,
    page_id: PageId,
    bundle: &ClipboardBundle,
    offset: (f64, f64),
) -> Option<(Vec<ShapeId>, Vec<DiagramOp>)> {
    let page = doc.page(page_id)?;
    let mut next_id = doc.next_id.max(1);
    let mut ops = Vec::new();

    // 1. Embed missing masters and build master_id remap.
    let mut master_map: HashMap<MasterId, MasterId> = HashMap::new();
    let mut master_insert_idx = doc.masters.len();
    for m in &bundle.masters {
        if let Some(existing) = doc.masters.iter().find(|em| {
            (!m.unique_id.is_empty() && em.unique_id == m.unique_id) || em.id == m.id
        }) {
            master_map.insert(m.id, existing.id);
        } else {
            let new_mid = next_id;
            next_id = next_id.saturating_add(1);
            master_map.insert(m.id, new_mid);
            let mut cloned = m.clone();
            cloned.id = new_mid;
            ops.push(DiagramOp::AddMaster { index: master_insert_idx, master: Box::new(cloned) });
            master_insert_idx += 1;
        }
    }

    // 2. Allocate fresh ShapeIds for every copied shape.
    let mut id_map: HashMap<ShapeId, ShapeId> = HashMap::new();
    for s in &bundle.shapes {
        let nid = next_id;
        next_id = next_id.saturating_add(1);
        id_map.insert(s.id, nid);
    }
    ops.push(DiagramOp::SetNextId { next_id });

    // 3. Emit remapped shapes (parents first so children can attach cleanly).
    let by_old: BTreeMap<ShapeId, &Shape> = bundle.shapes.iter().map(|s| (s.id, s)).collect();
    let mut inserted_new_top = Vec::new();
    let mut base_z = page.top_level.len();

    for &old_top in &bundle.top_level {
        emit_pasted_subtree(
            page_id,
            old_top,
            None,
            base_z,
            offset,
            &by_old,
            &id_map,
            &master_map,
            &mut ops,
            0,
        );
        if let Some(&new_id) = id_map.get(&old_top) {
            inserted_new_top.push(new_id);
        }
        base_z += 1;
    }

    // 4. Emit remapped internal connects.
    let mut conn_idx = page.connects.len();
    for c in &bundle.connects {
        if let (Some(&nf), Some(&nt)) = (id_map.get(&c.from_sheet), id_map.get(&c.to_sheet)) {
            let mut nc = c.clone();
            nc.from_sheet = nf;
            nc.to_sheet = nt;
            ops.push(DiagramOp::InsertConnect { page_id, index: conn_idx, connect: nc });
            conn_idx += 1;
        }
    }

    Some((inserted_new_top, ops))
}

#[allow(clippy::too_many_arguments)]
fn emit_pasted_subtree(
    page_id: PageId,
    old_id: ShapeId,
    new_parent: Option<ShapeId>,
    z_index: usize,
    offset: (f64, f64),
    by_old: &BTreeMap<ShapeId, &Shape>,
    id_map: &HashMap<ShapeId, ShapeId>,
    master_map: &HashMap<MasterId, MasterId>,
    ops: &mut Vec<DiagramOp>,
    depth: usize,
) {
    if depth > MAX_GROUP_DEPTH {
        return;
    }
    let Some(&orig) = by_old.get(&old_id) else { return };
    let Some(&new_id) = id_map.get(&old_id) else { return };
    let mut s = orig.clone();
    s.id = new_id;
    s.children.clear();
    if let Some(mid) = s.master_id {
        if let Some(&nmid) = master_map.get(&mid) {
            s.master_id = Some(nmid);
        }
    }
    // Offset top-level pasted shapes (children are in group-local coords).
    if new_parent.is_none() {
        s.xform.pin_x += offset.0;
        s.xform.pin_y += offset.1;
        if let Some(l) = s.line_1d.as_mut() {
            l.begin_x += offset.0;
            l.begin_y += offset.1;
            l.end_x += offset.0;
            l.end_y += offset.1;
        }
    }
    // Remap Structure members and Callout target.
    s.structure.members = s
        .structure
        .members
        .iter()
        .filter_map(|old_m| id_map.get(old_m).copied())
        .collect();
    if let StructureKind::Callout { ref mut target } = s.structure.kind {
        *target = target.and_then(|old_t| id_map.get(&old_t).copied());
    }
    // Remap Sheet.N! references in ShapeSheet formulas.
    for cell in s.cells.values_mut() {
        if let Some(ref mut f) = cell.formula {
            *f = remap_sheet_refs(f, id_map);
        }
    }
    ops.push(DiagramOp::InsertShape {
        page_id,
        shape: Box::new(s),
        parent: new_parent,
        z_index,
    });
    for (ci, &old_child) in orig.children.iter().enumerate() {
        emit_pasted_subtree(
            page_id,
            old_child,
            Some(new_id),
            ci,
            offset,
            by_old,
            id_map,
            master_map,
            ops,
            depth + 1,
        );
    }
}

/// Convenience helper: duplicates `selected` on `page_id` shifted by `offset`.
pub fn duplicate_selection_ops(
    doc: &Diagram,
    page_id: PageId,
    selected: &[ShapeId],
    offset: (f64, f64),
) -> Option<(Vec<ShapeId>, Vec<DiagramOp>)> {
    let bundle = copy_selection(doc, page_id, selected)?;
    paste_selection_ops(doc, page_id, &bundle, offset)
}

/// Rewrites `Sheet.<old>!` references inside a formula to `Sheet.<new>!` for remapped IDs.
fn remap_sheet_refs(formula: &str, id_map: &HashMap<ShapeId, ShapeId>) -> String {
    let mut out = String::with_capacity(formula.len());
    let bytes = formula.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].len() >= 7 && bytes[i..i + 6].eq_ignore_ascii_case(b"Sheet.") {
            let start = i + 6;
            let mut j = start;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > start && j < bytes.len() && bytes[j] == b'!' {
                if let Ok(old_id) = formula[start..j].parse::<ShapeId>() {
                    if let Some(&new_id) = id_map.get(&old_id) {
                        out.push_str(&formula[i..start]);
                        out.push_str(&new_id.to_string());
                        out.push('!');
                        i = j + 1;
                        continue;
                    }
                }
            }
        }
        if let Some(ch) = formula[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_preview_commit_and_cancel() {
        let mut doc = Diagram::new();
        let pid = doc.pages[0].id;
        let s = Shape::new_rect(10, 1.0, 1.0, 2.0, 1.0);
        let mut hist = History::new();
        hist.run(&mut doc, "add", vec![DiagramOp::InsertShape {
            page_id: pid,
            shape: Box::new(s),
            parent: None,
            z_index: 0,
        }]);
        let orig_x = doc.page(pid).unwrap().shape(10).unwrap().xform.pin_x;

        // Drag preview + cancel does not touch history or redo.
        let p = LivePreview::begin(&doc, pid, &[10]).unwrap();
        doc.page_mut(pid).unwrap().shape_mut(10).unwrap().xform.pin_x = 9.0;
        p.cancel(&mut doc);
        assert_eq!(doc.page(pid).unwrap().shape(10).unwrap().xform.pin_x, orig_x);
        assert!(!hist.can_redo());

        // Drag preview + commit creates one undoable transaction.
        let p = LivePreview::begin(&doc, pid, &[10]).unwrap();
        doc.page_mut(pid).unwrap().shape_mut(10).unwrap().xform.pin_x = 5.0;
        let fwd = p.commit(&mut doc, &mut hist, "move");
        assert_eq!(fwd.len(), 1);
        assert_eq!(doc.page(pid).unwrap().shape(10).unwrap().xform.pin_x, 5.0);
        hist.undo(&mut doc);
        assert_eq!(doc.page(pid).unwrap().shape(10).unwrap().xform.pin_x, orig_x);
        hist.redo(&mut doc);
        assert_eq!(doc.page(pid).unwrap().shape(10).unwrap().xform.pin_x, 5.0);
    }

    #[test]
    fn copy_paste_remaps_ids_connects_and_formulas() {
        let mut doc = Diagram::new();
        let pid = doc.pages[0].id;
        let mut a = Shape::new_rect(10, 1.0, 1.0, 1.0, 1.0);
        let mut b = Shape::new_rect(11, 4.0, 1.0, 1.0, 1.0);
        b.cells.insert("PinX".into(), Cell::formula(4.5, crate::units::Unit::In, "Sheet.10!PinX + 3"));
        let c = Shape::new_connector(12, 2.0, 1.5, 4.0, 1.5);
        a.name = "A".into();
        doc.next_id = 20;
        doc.pages[0].add_shape(a);
        doc.pages[0].add_shape(b);
        doc.pages[0].add_shape(c);
        doc.pages[0].connects.push(Connect {
            from_sheet: 12,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: 10,
            to_cell: "Connections.X2".into(),
            to_part: TO_PART_CONNECTION_BASE + 1,
        });
        doc.pages[0].connects.push(Connect {
            from_sheet: 12,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: 11,
            to_cell: "Connections.X4".into(),
            to_part: TO_PART_CONNECTION_BASE + 3,
        });

        let (new_ids, ops) = duplicate_selection_ops(&doc, pid, &[10, 11, 12], (0.5, 0.5)).unwrap();
        assert_eq!(new_ids.len(), 3);
        let mut hist = History::new();
        hist.run(&mut doc, "dup", ops);
        let p = doc.page(pid).unwrap();
        assert_eq!(p.shapes.len(), 6);
        assert_eq!(p.connects.len(), 4);
        let nb = p.shape(new_ids[1]).unwrap();
        let f = nb.cells.get("PinX").unwrap().formula.as_deref().unwrap();
        assert!(f.contains(&format!("Sheet.{}!PinX", new_ids[0])), "remapped formula: {f}");
        hist.undo(&mut doc);
        assert_eq!(doc.page(pid).unwrap().shapes.len(), 3);
        assert_eq!(doc.page(pid).unwrap().connects.len(), 2);
    }

    #[test]
    fn group_and_ungroup_round_trip() {
        let mut doc = Diagram::new();
        let pid = doc.pages[0].id;
        doc.next_id = 10;
        doc.pages[0].add_shape(Shape::new_rect(1, 1.0, 1.0, 1.0, 1.0));
        doc.pages[0].add_shape(Shape::new_rect(2, 3.0, 2.0, 1.0, 1.0));
        let before = doc.clone();

        let (gid, gops) = group_shapes_ops(&mut doc, pid, &[1, 2]).unwrap();
        let mut hist = History::new();
        hist.run(&mut doc, "group", gops);
        assert_eq!(doc.pages[0].top_level, vec![gid]);
        assert_eq!(doc.pages[0].shape(gid).unwrap().children, vec![1, 2]);

        let uops = ungroup_shape_ops(&doc, pid, gid).unwrap();
        hist.run(&mut doc, "ungroup", uops);
        assert_eq!(doc.pages[0].top_level, vec![1, 2]);
        assert!((doc.pages[0].shape(2).unwrap().xform.pin_x - 3.5).abs() < 1e-9);

        hist.undo(&mut doc);
        hist.undo(&mut doc);
        assert_eq!(doc, before);
    }
}
