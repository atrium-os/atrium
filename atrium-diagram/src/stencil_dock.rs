//! Collapsible left **Visual Stencil & Layer Dock** + compact bottom **Page Tabs**
//! (`docs/spec/officina-ui.md` §3.1, §3.2, §6.1; `docs/spec/officina-diagram.md` §5.5, §5.6).
//!
//! - `DOCK_W = 164 px` collapsible rail with compact `Segmented` (`Stencils | Layers`).
//! - Stencils tab: compact `MenuButton` pack selector (9 built-in packs + `My Masters`
//!   + custom `.ostencil`/`.vssx` packs), search `TextField`, and a `ScrollView`-backed
//!   3-column `VisualPickerGrid` (`44×44 px` tiles) rendering cached `Arc<FillParams>`
//!   miniature vector previews of every stencil master + tooltips.
//! - Layers tab: scrollable rows with crisp Phosphor icon toggles (`EYE`, `LOCK_SIMPLE`,
//!   `PRINTER`, `CHECK_CIRCLE`, color swatch dot) and zero `accent_fill` overload.
//! - Compact Page Tabs rendered inline inside the unified `28 px` `ZoomStatusBar`
//!   with `+` and a `Side::Above` `⋯` page-actions menu.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use officina_diagram::dimension::{sync_dimension_geometry, CELL_DIM_KIND, CELL_DIM_OFFSET};
use officina_diagram::geom::{lower_shape_geoms, PathStep};
use officina_diagram::model::{Fill, Master, Page, ShapeId, Stencil};
use officina_diagram::ops::DiagramOp;
use officina_diagram::stencils;
use pergola::geom::{Axis, Rect, Size};
use pergola::layout::{Align, FlexStyle};
use pergola::node::{Node, TextStyle};
use pergola::popup::{Align as PopupAlign, Side as PopupSide};
use pergola::reactive::Mutable;
use pergola::shape::{Cap, Join, Paint, PathData, Shape as PShape, Stroke as PStroke};
use pergola::text_edit::TextEdit;
use pergola::theme::{font, radius, space, stroke, type_size, Weight};
use pergola::view::{Ctx, Draw, View};
use pergola::widgets::{
    phosphor, Button, MenuButton, MenuItem, MenuState, PickerCard, ScrollState, ScrollView,
    SegmentItem, Segmented, TextField, VisualPickerGrid,
};
use pergola::Color;

use crate::doc::Doc;

/// Width of the collapsible left Stencil & Layer rail (`164 px` per `officina-ui.md` §3.2).
pub const DOCK_W: f32 = 164.0;
/// Page tabs are now integrated inside the unified `28 px` `ZoomStatusBar` (`0 px` extra bar).
pub const TABS_H: f32 = 0.0;
/// Sentinel `active_pack` index selecting the live document `My Masters` pack.
pub const MY_MASTERS_PACK: usize = usize::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DockTab {
    #[default]
    Stencils,
    Layers,
}

/// Persistent Pergola UI state for the left Stencil/Layer dock and bottom page menu.
#[derive(Clone)]
pub struct DockUiState {
    pub pack_menu: Mutable<MenuState>,
    pub stencil_scroll: Mutable<ScrollState>,
    pub layer_scroll: Mutable<ScrollState>,
    pub grid_cursor: Mutable<usize>,
    pub page_ops_menu: Mutable<MenuState>,
}

impl DockUiState {
    pub fn with_dirty(dirty: Arc<AtomicBool>) -> Self {
        let mut st_scroll = ScrollState::default();
        st_scroll.fixed_zoom = true;
        let mut ly_scroll = ScrollState::default();
        ly_scroll.fixed_zoom = true;
        Self {
            pack_menu: Mutable::with_dirty(MenuState::default(), dirty.clone()),
            stencil_scroll: Mutable::with_dirty(st_scroll, dirty.clone()),
            layer_scroll: Mutable::with_dirty(ly_scroll, dirty.clone()),
            grid_cursor: Mutable::with_dirty(0, dirty.clone()),
            page_ops_menu: Mutable::with_dirty(MenuState::default(), dirty),
        }
    }
}

/// Actions emitted by the stencil dock, layer list, or page tabs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockAction {
    SwitchTab(DockTab),
    SelectPack(usize),
    SelectMyMasters,
    PlaceMaster { pack_idx: usize, master_idx: usize },
    PlaceDocMaster(usize),
    SaveSelectionAsMaster,
    ExportDocStencil,
    LoadCustomStencil,
    AddLayer,
    BeginRenameLayer(u32),
    RenameLayerTo(u32, String),
    CancelRenameLayer,
    DeleteLayer(u32),
    ToggleLayerVisible(u32),
    ToggleLayerLock(u32),
    ToggleLayerPrint(u32),
    ToggleLayerActive(u32),
    ToggleLayerColor(u32),
    SelectPage(usize),
    AddPage,
    RenamePage(usize),
    BeginRenamePage(usize),
    RenamePageTo(usize, String),
    CancelRenamePage,
    DuplicatePage(usize),
    DeletePage(usize),
    MovePageLeft(usize),
    MovePageRight(usize),
    TogglePageBackground(usize),
    AssignBackPage(usize),
}

/// Returns all 9 clean-room built-in stencil packs from `officina-diagram`.
pub fn all_builtin_stencils() -> Vec<Stencil> {
    stencils::builtin_stencils()
}

/// Instantiates `master` on the active page centered at `(pin_x, pin_y)` via
/// a single atomic undoable `Doc::run` transaction.
pub fn place_master(
    doc: &mut Doc,
    master: &Master,
    pin_x: f64,
    pin_y: f64,
) -> Option<ShapeId> {
    let page_id = doc.current_page_id()?;
    let root = master.root_shape()?.clone();
    let mut next_id = doc.diagram.next_id.max(1);
    let mut ops = Vec::new();

    // Match existing document master strictly by `unique_id` when present so
    // stencil-local numeric `master.id`s never collide with `doc.diagram.next_id`.
    let existing_mid = if !master.unique_id.is_empty() {
        doc.diagram
            .masters
            .iter()
            .find(|m| m.unique_id == master.unique_id)
            .map(|m| m.id)
    } else {
        doc.diagram
            .masters
            .iter()
            .find(|m| m.unique_id.is_empty() && m.id == master.id && m.name == master.name)
            .map(|m| m.id)
    };

    let master_id = if let Some(mid) = existing_mid {
        mid
    } else {
        let mid = next_id;
        next_id = next_id.saturating_add(1);
        let mut cloned = master.clone();
        cloned.id = mid;
        ops.push(DiagramOp::AddMaster {
            index: doc.diagram.masters.len(),
            master: Box::new(cloned),
        });
        mid
    };

    let active_layers: Vec<u32> = doc
        .current_page()
        .map(|p| p.layers.iter().filter(|l| l.active).map(|l| l.id).collect())
        .unwrap_or_default();

    let sid = next_id;
    next_id = next_id.saturating_add(1);
    let mut inst = root.clone();
    inst.id = sid;
    inst.master_id = Some(master_id);
    inst.master_shape_id = Some(root.id);
    inst.xform.pin_x = pin_x;
    inst.xform.pin_y = pin_y;
    let is_dim = inst.cells.contains_key(CELL_DIM_KIND);
    let dim_offset = if is_dim {
        inst.cells
            .get(CELL_DIM_OFFSET)
            .and_then(|c| c.val.as_f64())
            .filter(|v| v.is_finite())
            .unwrap_or(0.35)
    } else {
        0.0
    };
    if let Some(l) = inst.line_1d.as_mut() {
        let hw = inst.xform.width * 0.5;
        l.begin_x = pin_x - hw;
        l.begin_y = pin_y - dim_offset;
        l.end_x = pin_x + hw;
        l.end_y = pin_y - dim_offset;
    }
    if is_dim {
        sync_dimension_geometry(&mut inst);
    }
    inst.children.clear();
    if !active_layers.is_empty() {
        inst.layer_members = active_layers;
    }

    let is_1d = inst.is_1d;
    let z_index = doc.current_page().map_or(0, |p| p.top_level.len());
    let mut shape_ops = Vec::new();
    shape_ops.push(DiagramOp::InsertShape {
        page_id,
        shape: Box::new(inst),
        parent: None,
        z_index,
    });
    clone_master_children(
        master,
        &root.children,
        page_id,
        sid,
        master_id,
        &mut next_id,
        &mut shape_ops,
        0,
    );

    ops.push(DiagramOp::SetNextId { next_id });
    ops.extend(shape_ops);
    let label = format!("Place {}", master.name);
    if is_1d {
        doc.run(&label, ops);
    } else {
        let _ = doc.run_with_split_insert(&label, ops, sid);
    }
    Some(sid)
}

#[allow(clippy::too_many_arguments)]
fn clone_master_children(
    master: &Master,
    child_ids: &[ShapeId],
    page_id: u32,
    parent_id: ShapeId,
    master_id: u32,
    next_id: &mut u32,
    ops: &mut Vec<DiagramOp>,
    depth: usize,
) {
    if depth >= officina_diagram::model::MAX_GROUP_DEPTH {
        return;
    }
    for (ci, &orig_cid) in child_ids.iter().enumerate() {
        let Some(orig_child) = master.find_shape(orig_cid) else {
            continue;
        };
        let new_cid = *next_id;
        *next_id = next_id.saturating_add(1);
        let mut cloned = orig_child.clone();
        cloned.id = new_cid;
        cloned.master_id = Some(master_id);
        cloned.master_shape_id = Some(orig_child.id);
        cloned.children.clear();
        ops.push(DiagramOp::InsertShape {
            page_id,
            shape: Box::new(cloned),
            parent: Some(parent_id),
            z_index: ci,
        });
        if !orig_child.children.is_empty() {
            clone_master_children(
                master,
                &orig_child.children,
                page_id,
                new_cid,
                master_id,
                next_id,
                ops,
                depth + 1,
            );
        }
    }
}

/// Adds a new page to `doc` as an undoable transaction and switches to it.
pub fn add_page(doc: &mut Doc) -> usize {
    let idx = doc.diagram.pages.len();
    let pid = doc.diagram.next_id.max(1);
    let name = format!("Page-{}", idx + 1);
    let page = Page::new(pid, name);
    doc.run(
        "Add Page",
        vec![
            DiagramOp::SetNextId {
                next_id: pid.saturating_add(1),
            },
            DiagramOp::AddPage {
                index: idx,
                page: Box::new(page),
            },
        ],
    );
    doc.select_page(idx);
    idx
}

/// Renames page `idx` to `new_name` via an undoable `DiagramOp::SetPageMeta`.
pub fn rename_page(doc: &mut Doc, idx: usize, new_name: &str) -> bool {
    let trimmed = new_name.trim();
    if trimmed.is_empty() || trimmed.len() > officina_diagram::model::MAX_NAME_BYTES {
        return false;
    }
    let Some(p) = doc.diagram.pages.get(idx).cloned() else {
        return false;
    };
    if p.name == trimmed {
        return false;
    }
    doc.run(
        "Rename Page",
        vec![DiagramOp::SetPageMeta {
            page_id: p.id,
            name: trimmed.to_string(),
            width_in: p.width_in,
            height_in: p.height_in,
            is_background: p.is_background,
            back_page: p.back_page,
            auto_expand: p.auto_expand,
            grid_spacing_in: p.grid_spacing_in,
            routing: p.routing,
        }],
    );
    true
}

/// Duplicates page `idx` immediately after it as a single undoable transaction and switches to it.
pub fn duplicate_page(doc: &mut Doc, idx: usize) -> Option<usize> {
    if doc.diagram.pages.len() >= officina_diagram::model::MAX_PAGES {
        return None;
    }
    let orig = doc.diagram.pages.get(idx)?.clone();
    let max_pid = doc.diagram.pages.iter().map(|p| p.id).max().unwrap_or(0);
    let pid = doc.diagram.next_id.max(max_pid.saturating_add(1)).max(1);
    let mut copy = orig;
    copy.id = pid;
    let raw_name = format!("{} Copy", copy.name);
    copy.name = truncate_utf8(&raw_name, officina_diagram::model::MAX_NAME_BYTES);
    let insert_at = idx.saturating_add(1);
    doc.run(
        "Duplicate Page",
        vec![
            DiagramOp::SetNextId {
                next_id: pid.saturating_add(1),
            },
            DiagramOp::AddPage {
                index: insert_at,
                page: Box::new(copy),
            },
        ],
    );
    doc.select_page(insert_at);
    Some(insert_at)
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Deletes page `idx` as a single undoable transaction (refusing to delete the last remaining page).
pub fn delete_page(doc: &mut Doc, idx: usize) -> bool {
    if doc.diagram.pages.len() <= 1 || idx >= doc.diagram.pages.len() {
        return false;
    }
    let del_id = doc.diagram.pages[idx].id;
    let mut ops = Vec::new();
    for p in &doc.diagram.pages {
        if p.id != del_id && p.back_page == Some(del_id) {
            ops.push(DiagramOp::SetPageMeta {
                page_id: p.id,
                name: p.name.clone(),
                width_in: p.width_in,
                height_in: p.height_in,
                is_background: p.is_background,
                back_page: None,
                auto_expand: p.auto_expand,
                grid_spacing_in: p.grid_spacing_in,
                routing: p.routing,
            });
        }
    }
    ops.push(DiagramOp::RemovePage { index: idx });
    doc.run("Delete Page", ops);
    if doc.page_idx >= doc.diagram.pages.len() {
        doc.page_idx = doc.diagram.pages.len().saturating_sub(1);
    }
    true
}

/// Adds a new layer to the active page via an undoable `DiagramOp::SetLayer`.
pub fn add_layer(doc: &mut Doc, name: impl Into<String>) -> Option<u32> {
    doc.add_layer(name)
}

/// Renames layer `layer_id` on the active page via an undoable `DiagramOp::SetLayer`.
pub fn rename_layer(doc: &mut Doc, layer_id: u32, new_name: &str) -> bool {
    doc.rename_layer(layer_id, new_name)
}

/// Deletes layer `layer_id` on the active page atomically (stripping memberships too).
pub fn delete_layer(doc: &mut Doc, layer_id: u32) -> bool {
    doc.delete_layer(layer_id)
}

/// Toggles / cycles a layer's color override via an undoable `DiagramOp::SetLayer`.
pub fn toggle_layer_color(doc: &mut Doc, layer_id: u32) -> bool {
    doc.toggle_layer_color_override(layer_id)
}

// ── Cached Miniature Vector Stencil Preview Engine ──────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ThumbCacheKey {
    master_hash: u64,
    x_q: i32,
    y_q: i32,
    w_q: i32,
    h_q: i32,
    fill_rgba: u32,
    stroke_rgba: u32,
    border_rgba: u32,
    glyph_rgba: u32,
}

const THUMB_CACHE_MAX: usize = 256;

thread_local! {
    static STENCIL_THUMB_CACHE: RefCell<HashMap<ThumbCacheKey, Vec<Node>>> =
        RefCell::new(HashMap::new());
}

fn pack_color_key(c: Color) -> u32 {
    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    (ch(c.r) << 24) | (ch(c.g) << 16) | (ch(c.b) << 8) | ch(c.a)
}

fn master_fingerprint(m: &Master) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    m.id.hash(&mut h);
    m.unique_id.hash(&mut h);
    m.name.hash(&mut h);
    if let Some(root) = m.root_shape() {
        root.geoms.len().hash(&mut h);
        ((root.xform.width * 100.0).round() as i64).hash(&mut h);
        ((root.xform.height * 100.0).round() as i64).hash(&mut h);
        root.is_1d.hash(&mut h);
    }
    h.finish()
}

fn master_preview_colors(m: &Master, fallback_fill: Color, fallback_stroke: Color) -> (Color, Color) {
    let Some(root) = m.root_shape() else {
        return (fallback_fill, fallback_stroke);
    };
    let theme = officina_diagram::model::Theme::default();
    let resolve = |c: officina_diagram::model::Color| crate::render::rgba(c.resolve(&theme, &[]));
    let fill = match root.style.fill.as_ref() {
        Some(Fill::Solid(c)) => resolve(*c),
        Some(Fill::Linear { stops, .. }) | Some(Fill::Radial { stops, .. }) => {
            stops.first().map(|s| resolve(s.color)).unwrap_or(fallback_fill)
        }
        Some(Fill::Hatch { fg, .. }) => resolve(*fg),
        Some(Fill::None) => Color::TRANSPARENT,
        Some(Fill::Picture { .. }) | None => fallback_fill,
    };
    let stroke_col = match root.style.stroke.as_ref() {
        Some(s) => match s.color {
            Some(c) => resolve(c),
            None => Color::TRANSPARENT,
        },
        None => fallback_stroke,
    };
    (fill, stroke_col)
}

fn build_text_box_fallback_nodes(inner: Rect, border_col: Color, glyph_col: Color) -> Vec<Node> {
    let mut nodes = Vec::with_capacity(2);
    let x0 = inner.x() + 1.0;
    let y0 = inner.y() + 1.0;
    let x1 = (inner.x() + inner.w() - 1.0).max(x0 + 4.0);
    let y1 = (inner.y() + inner.h() - 1.0).max(y0 + 4.0);
    let frame_path = PathData::new()
        .move_to(x0, y0)
        .line_to(x1, y0)
        .line_to(x1, y1)
        .line_to(x0, y1)
        .close();
    let mut st = PStroke::new(Paint::Solid(border_col), 1.0);
    st.cap = Cap::Round;
    st.join = Join::Round;
    st.dash = Some((vec![3.0, 2.5], 0.0));
    let shape = PShape::new(frame_path).stroke(st);
    for fp in shape.fills() {
        nodes.push(Node::Fill(Arc::new(fp)));
    }
    let ic_st = TextStyle {
        family: font::ICONS.into(),
        size: 16.0,
        weight: Weight::Regular,
        color: glyph_col,
    };
    let glyph = phosphor::TEXT_T.to_string();
    let gm = Node::measure_text(&glyph, &ic_st);
    nodes.push(Node::Text {
        rect: Rect::new(
            inner.x() + (inner.w() - gm.w) * 0.5,
            inner.y() + (inner.h() - gm.h) * 0.5,
            gm.w,
            gm.h,
        ),
        content: glyph,
        style: ic_st,
    });
    nodes
}

fn build_master_thumbnail_nodes(
    master: &Master,
    rect: Rect,
    fill_col: Color,
    stroke_col: Color,
    border_col: Color,
    glyph_col: Color,
) -> Vec<Node> {
    let pad = 3.0_f32;
    let inner = Rect::new(
        rect.x() + pad,
        rect.y() + pad,
        (rect.w() - 2.0 * pad).max(6.0),
        (rect.h() - 2.0 * pad).max(6.0),
    );
    let Some(root) = master.root_shape() else {
        if fill_col.a > 0.01 {
            return vec![Node::Rect {
                rect: inner,
                fill: fill_col,
                radius: radius::XS,
            }];
        }
        return build_text_box_fallback_nodes(inner, border_col, glyph_col);
    };

    let w = root.xform.width.abs().max(0.1);
    let h = root.xform.height.abs().max(0.1);
    let vpaths = lower_shape_geoms(&root.geoms, w, h);

    // Compute combined AABB across all lowered geometry paths (falling back to shape box).
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for vp in &vpaths {
        if let Some([x0, y0, x1, y1]) = vp.aabb() {
            min_x = min_x.min(x0);
            min_y = min_y.min(y0);
            max_x = max_x.max(x1);
            max_y = max_y.max(y1);
        }
    }
    if !(min_x.is_finite() && max_x.is_finite() && min_y.is_finite() && max_y.is_finite()) {
        min_x = 0.0;
        min_y = 0.0;
        max_x = w;
        max_y = h;
    }

    let bw = (max_x - min_x).max(1e-4);
    let bh = (max_y - min_y).max(1e-4);
    let scale = (inner.w() as f64 / bw).min(inner.h() as f64 / bh);
    let ox = inner.x() as f64 + (inner.w() as f64 - bw * scale) * 0.5;
    let oy = inner.y() as f64 + (inner.h() as f64 - bh * scale) * 0.5;
    let map_pt = |x: f64, y: f64| -> (f32, f32) {
        let sx = (ox + (x - min_x) * scale) as f32;
        let sy = (oy + (max_y - y) * scale) as f32;
        (sx, sy)
    };

    if vpaths.is_empty() {
        if fill_col.a > 0.01 {
            return vec![Node::Rect {
                rect: inner,
                fill: fill_col,
                radius: radius::XS,
            }];
        }
        return build_text_box_fallback_nodes(inner, border_col, glyph_col);
    }

    // Batch filled subpaths into a single `PathData` and stroked subpaths into one `PathData`
    // so every stencil thumbnail emits at most 2 `Node::Fill` ops (keeping dock op count low!).
    let mut fill_path = PathData::new();
    let mut stroke_path = PathData::new();
    let mut has_fill = false;
    let mut has_stroke = false;

    for vp in vpaths.iter().take(12) {
        if vp.steps.is_empty() {
            continue;
        }
        let target_fill = vp.filled && fill_col.a > 0.01;
        let target_stroke = vp.stroked && stroke_col.a > 0.01;
        for &step in &vp.steps {
            match step {
                PathStep::MoveTo(x, y) => {
                    let (sx, sy) = map_pt(x, y);
                    if target_fill {
                        fill_path = fill_path.move_to(sx, sy);
                        has_fill = true;
                    }
                    if target_stroke {
                        stroke_path = stroke_path.move_to(sx, sy);
                        has_stroke = true;
                    }
                }
                PathStep::LineTo(x, y) => {
                    let (sx, sy) = map_pt(x, y);
                    if target_fill {
                        fill_path = fill_path.line_to(sx, sy);
                    }
                    if target_stroke {
                        stroke_path = stroke_path.line_to(sx, sy);
                    }
                }
                PathStep::CubicTo(x1, y1, x2, y2, x, y) => {
                    let (a, b) = map_pt(x1, y1);
                    let (c, d) = map_pt(x2, y2);
                    let (e, f) = map_pt(x, y);
                    if target_fill {
                        fill_path = fill_path.cubic_to(a, b, c, d, e, f);
                    }
                    if target_stroke {
                        stroke_path = stroke_path.cubic_to(a, b, c, d, e, f);
                    }
                }
                PathStep::Close => {
                    if target_fill {
                        fill_path = fill_path.close();
                    }
                    if target_stroke {
                        stroke_path = stroke_path.close();
                    }
                }
            }
        }
    }

    let mut nodes = Vec::with_capacity(2);
    if has_fill {
        let shape = PShape::new(fill_path).fill(Paint::Solid(fill_col));
        for fp in shape.fills() {
            nodes.push(Node::Fill(Arc::new(fp)));
        }
    }
    if has_stroke {
        let mut st = PStroke::new(Paint::Solid(stroke_col), 1.25);
        st.cap = Cap::Round;
        st.join = Join::Round;
        let shape = PShape::new(stroke_path).stroke(st);
        for fp in shape.fills() {
            nodes.push(Node::Fill(Arc::new(fp)));
        }
    }
    if nodes.is_empty() {
        if fill_col.a > 0.01 {
            nodes.push(Node::Rect {
                rect: inner,
                fill: fill_col,
                radius: radius::XS,
            });
        } else {
            nodes.extend(build_text_box_fallback_nodes(inner, border_col, glyph_col));
        }
    }
    nodes
}

fn draw_cached_master_thumbnail(ctx: &mut Ctx, master: &Master, rect: Rect) {
    let t = ctx.theme;
    let (fill_col, stroke_col) = master_preview_colors(master, t.bg_surface(), t.text_secondary());
    let border_col = t.border_strong();
    let glyph_col = t.text_secondary();
    let key = ThumbCacheKey {
        master_hash: master_fingerprint(master),
        x_q: (rect.x() * 2.0).round() as i32,
        y_q: (rect.y() * 2.0).round() as i32,
        w_q: (rect.w() * 2.0).round() as i32,
        h_q: (rect.h() * 2.0).round() as i32,
        fill_rgba: pack_color_key(fill_col),
        stroke_rgba: pack_color_key(stroke_col),
        border_rgba: pack_color_key(border_col),
        glyph_rgba: pack_color_key(glyph_col),
    };
    let nodes: Vec<Node> = STENCIL_THUMB_CACHE.with(|cell| {
        let mut map = cell.borrow_mut();
        if let Some(cached) = map.get(&key) {
            return cached.clone();
        }
        if map.len() >= THUMB_CACHE_MAX {
            map.clear();
        }
        let built = build_master_thumbnail_nodes(
            master,
            rect,
            fill_col,
            stroke_col,
            border_col,
            glyph_col,
        );
        map.insert(key, built.clone());
        built
    });
    for n in nodes {
        ctx.add(n);
    }
}

/// Renders the collapsible `164 px` left Stencil & Layer Dock.
#[allow(clippy::too_many_arguments)]
pub fn render_dock(
    ctx: &mut Ctx,
    rect: Rect,
    tab: DockTab,
    packs: &[Stencil],
    doc_masters: &[Master],
    active_pack: usize,
    search: Mutable<TextEdit>,
    page: Option<&Page>,
    renaming_layer: Option<(u32, Mutable<TextEdit>)>,
    ui: &DockUiState,
    emit: impl Fn(DockAction) + Clone + Send + Sync + 'static,
) {
    let t = ctx.theme;
    ctx.add(Node::Rect {
        rect,
        fill: t.bg_surface(),
        radius: 0.0,
    });
    ctx.add(Node::Rect {
        rect: Rect::new(rect.x() + rect.w() - stroke::DEFAULT, rect.y(), stroke::DEFAULT, rect.h()),
        fill: t.border_default(),
        radius: 0.0,
    });

    let pad = space::XS;
    let x0 = rect.x() + pad;
    let inner_w = (rect.w() - pad * 2.0).max(40.0);
    let mut y = rect.y() + pad;

    // Compact Segmented switcher (`Stencils | Layers`) — zero accent_fill!
    let e_tab = emit.clone();
    let tab_val = Mutable::new(match tab {
        DockTab::Stencils => 0,
        DockTab::Layers => 1,
    });
    Segmented::items(
        tab_val,
        vec![
            SegmentItem::label("Stencils").tooltip("Stencil Shapes"),
            SegmentItem::label("Layers").tooltip("Page Layers"),
        ],
    )
    .compact()
    .at(x0, y)
    .width(inner_w)
    .on_change(move |idx| {
        let next = if idx == 1 {
            DockTab::Layers
        } else {
            DockTab::Stencils
        };
        e_tab(DockAction::SwitchTab(next));
    })
    .render(ctx);
    y += 28.0 + space::XXS;

    match tab {
        DockTab::Stencils => {
            // Compact pack selector `MenuButton` (label truncated to fit strictly inside `inner_w`).
            let raw_pack_label = if active_pack == MY_MASTERS_PACK {
                format!("My Masters ({})", doc_masters.len())
            } else {
                packs
                    .get(active_pack)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| "Shapes".into())
            };
            let pack_label = truncate_dock_menu_label(&raw_pack_label, inner_w);
            let mut pack_items = Vec::with_capacity(packs.len() + 1);
            pack_items.push(
                MenuItem::new(format!("My Masters ({})", doc_masters.len()))
                    .radio(active_pack == MY_MASTERS_PACK),
            );
            for (pi, pack) in packs.iter().enumerate() {
                pack_items.push(MenuItem::new(&pack.name).radio(pi == active_pack));
            }
            let e_pack = emit.clone();
            MenuButton::new(pack_label, ui.pack_menu.clone(), pack_items, move |idx| {
                if idx == 0 {
                    e_pack(DockAction::SelectMyMasters);
                } else {
                    e_pack(DockAction::SelectPack(idx - 1));
                }
            })
            .compact()
            .at(x0, y)
            .width(inner_w)
            .max_height(260.0)
            .tooltip("Select Stencil Pack")
            .render(ctx);
            y += 26.0 + space::XXS;

            // Search TextField.
            let query = search.get_cloned().text().trim().to_ascii_lowercase();
            TextField::new(search)
                .placeholder("Search shapes…")
                .at(x0, y)
                .width(inner_w)
                .render(ctx);
            y += 32.0 + space::XXS;

            // Collect visible masters + their click actions.
            let mut items: Vec<(Master, DockAction)> = Vec::new();
            if query.is_empty() {
                if active_pack == MY_MASTERS_PACK {
                    for (mi, m) in doc_masters.iter().enumerate() {
                        items.push((m.clone(), DockAction::PlaceDocMaster(mi)));
                    }
                } else if let Some(pack) = packs.get(active_pack) {
                    for (mi, m) in pack.masters.iter().enumerate() {
                        items.push((
                            m.clone(),
                            DockAction::PlaceMaster {
                                pack_idx: active_pack,
                                master_idx: mi,
                            },
                        ));
                    }
                }
            } else {
                for (mi, m) in doc_masters.iter().enumerate() {
                    if m.name.to_ascii_lowercase().contains(&query) {
                        items.push((m.clone(), DockAction::PlaceDocMaster(mi)));
                    }
                }
                for (pi, pack) in packs.iter().enumerate() {
                    for (mi, m) in pack.masters.iter().enumerate() {
                        if m.name.to_ascii_lowercase().contains(&query) {
                            items.push((
                                m.clone(),
                                DockAction::PlaceMaster {
                                    pack_idx: pi,
                                    master_idx: mi,
                                },
                            ));
                        }
                    }
                }
            }

            // Compact icon footer (`+ Master`, `Export .ostencil`, `Load .vssx/.ostencil`).
            let footer_h = 30.0;
            let scroll_h = (rect.y() + rect.h() - footer_h - space::XXS - y).max(48.0);
            let scroll_r = Rect::new(rect.x(), y, rect.w() - stroke::DEFAULT, scroll_h);

            if items.is_empty() {
                let empty_msg = if !query.is_empty() {
                    "No matching shapes."
                } else if active_pack == MY_MASTERS_PACK {
                    "No custom masters yet.\nSelect a shape & click +."
                } else {
                    "Pack is empty."
                };
                ctx.add(Node::Text {
                    rect: Rect::new(x0, y + 8.0, inner_w, 32.0),
                    content: empty_msg.into(),
                    style: TextStyle {
                        family: font::SANS.into(),
                        size: type_size::XS,
                        weight: Weight::Regular,
                        color: t.text_secondary(),
                    },
                });
            } else {
                let cols = 3usize;
                let gap = 6.0_f32;
                let tile = ((inner_w - gap * (cols - 1) as f32) / cols as f32)
                    .floor()
                    .clamp(36.0, 48.0);
                let grid_cursor = ui.grid_cursor.clone();
                let emit_grid = emit.clone();
                let content_w = scroll_r.w();

                let content_view = Draw(move |ctx: &mut Ctx| {
                    let cards: Vec<PickerCard> = items
                        .iter()
                        .map(|(m, _)| PickerCard::new().tooltip(m.name.clone()))
                        .collect();
                    let actions: Vec<DockAction> =
                        items.iter().map(|(_, a)| a.clone()).collect();
                    let masters: Vec<Master> = items.iter().map(|(m, _)| m.clone()).collect();

                    let probe = VisualPickerGrid::new(
                        cards.clone(),
                        cols,
                        Size::new(tile, tile),
                        |_, _, _| {},
                    )
                    .gap(gap)
                    .grid_size();

                    let box_h = probe.h + pad * 2.0;
                    let container = ctx.push(Node::Rect {
                        rect: Rect::new(0.0, 0.0, content_w, box_h),
                        fill: Color::TRANSPARENT,
                        radius: 0.0,
                    });
                    ctx.set_flex(
                        container,
                        FlexStyle {
                            free: true,
                            ..FlexStyle::default()
                        },
                    );

                    let emit_sel = emit_grid.clone();
                    VisualPickerGrid::new(cards, cols, Size::new(tile, tile), move |ctx, r, idx| {
                        if let Some(m) = masters.get(idx) {
                            draw_cached_master_thumbnail(ctx, m, r);
                        }
                    })
                    .at(pad, 2.0)
                    .gap(gap)
                    .cursor(grid_cursor.clone())
                    .on_select(move |idx| {
                        if let Some(act) = actions.get(idx) {
                            emit_sel(act.clone());
                        }
                    })
                    .render(ctx);

                    ctx.pop();
                });

                ScrollView::new(ui.stencil_scroll.clone(), scroll_r, content_view)
                    .backdrop(t.bg_surface())
                    .render(ctx);
            }

            // Bottom hairline + 3 compact icon footer buttons.
            let footer_y = rect.y() + rect.h() - footer_h;
            ctx.add(Node::Rect {
                rect: Rect::new(rect.x(), footer_y, rect.w() - stroke::DEFAULT, stroke::DEFAULT),
                fill: t.border_default(),
                radius: 0.0,
            });
            let bw3 = ((inner_w - 8.0) / 3.0).floor().max(24.0);
            let fy = footer_y + 3.0;
            let e_save_m = emit.clone();
            Button::ghost("+ Master")
                .icon(phosphor::PLUS)
                .icon_size(14.0)
                .tooltip("Save current selection as custom Master")
                .at(x0, fy)
                .width(bw3)
                .height(24.0)
                .on_click(move || e_save_m(DockAction::SaveSelectionAsMaster))
                .render(ctx);
            let e_exp = emit.clone();
            Button::ghost("Export Stencil")
                .icon(phosphor::EXPORT)
                .icon_size(14.0)
                .tooltip("Export Document Stencil (.ostencil)")
                .at(x0 + bw3 + 4.0, fy)
                .width(bw3)
                .height(24.0)
                .on_click(move || e_exp(DockAction::ExportDocStencil))
                .render(ctx);
            let e_load = emit;
            Button::ghost("Load Stencil")
                .icon(phosphor::FOLDER_OPEN)
                .icon_size(14.0)
                .tooltip("Load custom .vssx / .ostencil pack")
                .at(x0 + (bw3 + 4.0) * 2.0, fy)
                .width(bw3)
                .height(24.0)
                .on_click(move || e_load(DockAction::LoadCustomStencil))
                .render(ctx);
        }
        DockTab::Layers => {
            let e_add = emit.clone();
            Button::secondary("Add Layer")
                .lead(phosphor::PLUS)
                .icon_size(14.0)
                .compact()
                .at(x0, y)
                .width(inner_w)
                .on_click(move || e_add(DockAction::AddLayer))
                .render(ctx);
            y += 28.0 + space::XXS;

            let scroll_h = (rect.y() + rect.h() - y).max(48.0);
            let scroll_r = Rect::new(rect.x(), y, rect.w() - stroke::DEFAULT, scroll_h);
            let layers_vec: Vec<officina_diagram::model::Layer> =
                page.map(|p| p.layers.clone()).unwrap_or_default();

            if layers_vec.is_empty() {
                ctx.add(Node::Text {
                    rect: Rect::new(x0, y + 6.0, inner_w, 28.0),
                    content: "No layers yet.\nAll shapes visible.".into(),
                    style: TextStyle {
                        family: font::SANS.into(),
                        size: type_size::XS,
                        weight: Weight::Regular,
                        color: t.text_secondary(),
                    },
                });
                return;
            }

            let content_w = scroll_r.w();
            let emit_layers = emit.clone();
            let content_view = Draw(move |ctx: &mut Ctx| {
                let t = ctx.theme;
                let stack = ctx.push(Node::stack(
                    Axis::Vertical,
                    Rect::new(0.0, 0.0, content_w, 0.0),
                    space::XS,
                ));
                ctx.set_flex(
                    stack,
                    FlexStyle {
                        padding: pad,
                        align: Align::Stretch,
                        ..FlexStyle::default()
                    },
                );

                let lbl_style = TextStyle {
                    family: font::SANS.into(),
                    size: type_size::SM,
                    weight: Weight::Medium,
                    color: t.text_primary(),
                };

                for layer in &layers_vec {
                    let lid = layer.id;
                    let card_h = if renaming_layer.as_ref().is_some_and(|(id, _)| *id == lid) {
                        62.0
                    } else {
                        54.0
                    };
                    let row_box = ctx.push(Node::Rect {
                        rect: Rect::new(0.0, 0.0, inner_w, card_h),
                        fill: t.bg_elevated(),
                        radius: radius::SM,
                    });
                    ctx.set_flex(
                        row_box,
                        FlexStyle {
                            free: true,
                            ..FlexStyle::default()
                        },
                    );

                    if let Some((ren_lid, ref edit_state)) = renaming_layer {
                        if ren_lid == lid {
                            let fw = (inner_w - 50.0).max(60.0);
                            let e_sub = emit_layers.clone();
                            let edit_ok = edit_state.clone();
                            TextField::new(edit_state.clone())
                                .placeholder("Layer name…")
                                .autofocus(true)
                                .at(4.0, 4.0)
                                .width(fw)
                                .on_submit(move |txt| {
                                    e_sub(DockAction::RenameLayerTo(lid, txt.to_string()))
                                })
                                .render(ctx);
                            let e_ok = emit_layers.clone();
                            Button::ghost("Save")
                                .icon(phosphor::CHECK)
                                .icon_size(14.0)
                                .at(4.0 + fw + 2.0, 4.0)
                                .width(20.0)
                                .height(24.0)
                                .on_click(move || {
                                    let txt = edit_ok.get_cloned().text().to_string();
                                    e_ok(DockAction::RenameLayerTo(lid, txt));
                                })
                                .render(ctx);
                            let e_cx = emit_layers.clone();
                            Button::ghost("Cancel")
                                .icon(phosphor::X)
                                .icon_size(14.0)
                                .at(4.0 + fw + 24.0, 4.0)
                                .width(20.0)
                                .height(24.0)
                                .on_click(move || e_cx(DockAction::CancelRenameLayer))
                                .render(ctx);
                        } else {
                            render_layer_header_row(
                                ctx,
                                6.0,
                                4.0,
                                inner_w - 12.0,
                                layer,
                                &lbl_style,
                                &emit_layers,
                            );
                        }
                    } else {
                        render_layer_header_row(
                            ctx,
                            6.0,
                            4.0,
                            inner_w - 12.0,
                            layer,
                            &lbl_style,
                            &emit_layers,
                        );
                    }

                    // 5 crisp Phosphor icon toggles (zero `accent_fill` / zero `V/L/P/A/C` text!).
                    let btn_y = card_h - 26.0;
                    let bw = ((inner_w - 12.0 - 16.0) / 5.0).floor().max(22.0);
                    let mut bx = 6.0;

                    let e1 = emit_layers.clone();
                    Button::ghost("Visible")
                        .icon(if layer.visible {
                            phosphor::EYE
                        } else {
                            phosphor::EYE_SLASH
                        })
                        .icon_size(14.0)
                        .active(layer.visible)
                        .tooltip("Toggle visibility")
                        .at(bx, btn_y)
                        .width(bw)
                        .height(22.0)
                        .on_click(move || e1(DockAction::ToggleLayerVisible(lid)))
                        .render(ctx);
                    bx += bw + 4.0;

                    let e2 = emit_layers.clone();
                    Button::ghost("Lock")
                        .icon(if layer.lock {
                            phosphor::LOCK_SIMPLE
                        } else {
                            phosphor::LOCK_SIMPLE_OPEN
                        })
                        .icon_size(14.0)
                        .active(layer.lock)
                        .tooltip("Toggle lock")
                        .at(bx, btn_y)
                        .width(bw)
                        .height(22.0)
                        .on_click(move || e2(DockAction::ToggleLayerLock(lid)))
                        .render(ctx);
                    bx += bw + 4.0;

                    let e3 = emit_layers.clone();
                    Button::ghost("Print")
                        .icon(phosphor::PRINTER)
                        .icon_size(14.0)
                        .active(layer.print)
                        .tooltip("Toggle print")
                        .at(bx, btn_y)
                        .width(bw)
                        .height(22.0)
                        .on_click(move || e3(DockAction::ToggleLayerPrint(lid)))
                        .render(ctx);
                    bx += bw + 4.0;

                    let e4 = emit_layers.clone();
                    Button::ghost("Active")
                        .icon(phosphor::CHECK_CIRCLE)
                        .icon_size(14.0)
                        .active(layer.active)
                        .tooltip("Toggle active layer")
                        .at(bx, btn_y)
                        .width(bw)
                        .height(22.0)
                        .on_click(move || e4(DockAction::ToggleLayerActive(lid)))
                        .render(ctx);
                    bx += bw + 4.0;

                    let e5 = emit_layers.clone();
                    Button::ghost("Color")
                        .icon(phosphor::PALETTE)
                        .icon_size(14.0)
                        .active(layer.color.is_some())
                        .tooltip("Toggle / cycle layer color override")
                        .at(bx, btn_y)
                        .width(bw)
                        .height(22.0)
                        .on_click(move || e5(DockAction::ToggleLayerColor(lid)))
                        .render(ctx);

                    ctx.pop();
                }

                ctx.pop();
            });

            ScrollView::new(ui.layer_scroll.clone(), scroll_r, content_view)
                .backdrop(t.bg_surface())
                .render(ctx);
        }
    }
}

fn truncate_dock_menu_label(label: &str, max_w: f32) -> String {
    let fits = |cand: &str| {
        MenuButton::new(cand, Mutable::new(MenuState::default()), Vec::new(), |_| {})
            .compact()
            .width(max_w)
            .natural_width()
            <= max_w + 0.5
    };
    if fits(label) {
        return label.to_string();
    }
    let mut out = String::new();
    for ch in label.chars() {
        out.push(ch);
        let cand = format!("{out}…");
        if !fits(&cand) {
            out.pop();
            break;
        }
    }
    if out.is_empty() {
        "…".to_string()
    } else {
        format!("{out}…")
    }
}

fn render_layer_header_row(
    ctx: &mut Ctx,
    x0: f32,
    y: f32,
    inner_w: f32,
    layer: &officina_diagram::model::Layer,
    lbl_style: &TextStyle,
    emit: &(impl Fn(DockAction) + Clone + Send + Sync + 'static),
) {
    let lid = layer.id;
    let mut name_x = x0;
    let mut name_w = (inner_w - 44.0).max(32.0);
    if let Some(rgb24) = layer.color {
        ctx.add(Node::Rect {
            rect: Rect::new(x0, y + 6.0, 9.0, 9.0),
            fill: crate::render::rgb(rgb24),
            radius: radius::PILL,
        });
        name_x += 13.0;
        name_w = (name_w - 13.0).max(24.0);
    }
    ctx.add(Node::Text {
        rect: Rect::new(name_x, y + 3.0, name_w, 16.0),
        content: layer.name.clone(),
        style: lbl_style.clone(),
    });
    let e_ren = emit.clone();
    Button::ghost("Rename")
        .icon(phosphor::PENCIL_SIMPLE)
        .icon_size(14.0)
        .tooltip("Rename layer")
        .at(x0 + inner_w - 42.0, y)
        .width(20.0)
        .height(20.0)
        .on_click(move || e_ren(DockAction::BeginRenameLayer(lid)))
        .render(ctx);
    let e_del = emit.clone();
    Button::ghost("Delete")
        .icon(phosphor::TRASH_SIMPLE)
        .icon_size(14.0)
        .tooltip("Delete layer")
        .at(x0 + inner_w - 20.0, y)
        .width(20.0)
        .height(20.0)
        .on_click(move || e_del(DockAction::DeleteLayer(lid)))
        .render(ctx);
}

/// Renders compact Page Tabs + `+` + `⋯` (`Side::Above` page-actions menu) +
/// quiet status text directly inside the left flexible slot of `ZoomStatusBar`
/// (`28 px` unified bottom bar, ZERO solid `accent_fill` controls).
#[allow(clippy::too_many_arguments)]
pub fn render_page_tabs_inline(
    ctx: &mut Ctx,
    rect: Rect,
    pages: &[Page],
    active_idx: usize,
    renaming: Option<(usize, Mutable<TextEdit>)>,
    page_ops_menu: Mutable<MenuState>,
    quiet_status: &str,
    emit: impl Fn(DockAction) + Clone + Send + Sync + 'static,
) {
    let t = ctx.theme;
    let mut x = rect.x();
    let max_x = rect.x() + rect.w();
    let btn_h = 22.0_f32;
    let y = rect.y() + (rect.h() - btn_h) / 2.0;

    // Reserve space for `+` and `⋯` buttons (and inline rename if active).
    let actions_reserve = if renaming.is_some() { 210.0 } else { 54.0 };
    let tabs_limit = (max_x - actions_reserve).max(rect.x() + 120.0);

    for (i, p) in pages.iter().enumerate() {
        let label = if p.is_background {
            format!("[BG] {}", p.name)
        } else {
            p.name.clone()
        };
        let is_active = i == active_idx;
        let st = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: if is_active {
                Weight::Semibold
            } else {
                Weight::Medium
            },
            color: if is_active {
                t.accent_fg()
            } else {
                t.text_secondary()
            },
        };
        let lm = Node::measure_text(&label, &st);
        let w = (lm.w + 16.0).clamp(48.0, 148.0);
        if x + w > tabs_limit && i > 0 {
            break;
        }
        let tab_r = Rect::new(x, y, w, btn_h);
        let hit = ctx.add(Node::Rect {
            rect: tab_r,
            fill: Color::TRANSPARENT,
            radius: radius::XS,
        });
        let hov = ctx.is_hovered(hit);
        let prs = ctx.is_pressed(hit);
        let bg = if is_active {
            let base = t.accent_bg();
            if prs {
                t.state_pressed().over(base)
            } else if hov {
                t.state_hover().over(base)
            } else {
                base
            }
        } else if prs {
            t.state_pressed()
        } else if hov {
            t.state_hover()
        } else {
            Color::TRANSPARENT
        };
        if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(hit) {
            *fill = bg;
        }
        ctx.tree.insert(
            Some(hit),
            Node::Text {
                rect: Rect::new(
                    tab_r.x() + 8.0,
                    tab_r.y() + (tab_r.h() - lm.h) / 2.0,
                    (tab_r.w() - 16.0).max(8.0),
                    lm.h,
                ),
                content: label,
                style: st,
            },
        );
        if is_active {
            ctx.tree.insert(
                Some(hit),
                Node::Rect {
                    rect: Rect::new(tab_r.x() + 4.0, tab_r.y() + tab_r.h() - 2.0, (tab_r.w() - 8.0).max(4.0), 2.0),
                    fill: t.accent_mark(),
                    radius: 1.0,
                },
            );
        }
        let e = emit.clone();
        ctx.on_click(hit, move || e(DockAction::SelectPage(i)));
        ctx.focusable(hit);
        x += w + 3.0;
    }

    // `+` New Page compact icon button.
    if x + btn_h <= max_x {
        let e_add = emit.clone();
        Button::ghost("New Page")
            .icon(phosphor::PLUS)
            .icon_size(14.0)
            .tooltip("New Page")
            .at(x, y)
            .width(btn_h)
            .height(btn_h)
            .on_click(move || e_add(DockAction::AddPage))
            .render(ctx);
        x += btn_h + 2.0;
    }

    // Inline Page Rename editor if active.
    if let Some((ren_idx, edit_state)) = renaming {
        let field_w = (max_x - x - 52.0).clamp(72.0, 150.0);
        let e_sub = emit.clone();
        let edit_ok = edit_state.clone();
        let mut tf = TextField::new(edit_state)
            .placeholder("Page name…")
            .autofocus(true)
            .at(x, rect.y() + 2.0)
            .width(field_w)
            .on_submit(move |txt| e_sub(DockAction::RenamePageTo(ren_idx, txt.to_string())));
        tf.rect.size.h = 22.0;
        tf.render(ctx);
        x += field_w + 2.0;
        let e_ok = emit.clone();
        Button::ghost("Save")
            .icon(phosphor::CHECK)
            .icon_size(14.0)
            .at(x, y)
            .width(22.0)
            .height(btn_h)
            .on_click(move || {
                let txt = edit_ok.get_cloned().text().to_string();
                e_ok(DockAction::RenamePageTo(ren_idx, txt));
            })
            .render(ctx);
        x += 24.0;
        let e_cancel = emit;
        Button::ghost("Cancel")
            .icon(phosphor::X)
            .icon_size(14.0)
            .at(x, y)
            .width(22.0)
            .height(btn_h)
            .on_click(move || e_cancel(DockAction::CancelRenamePage))
            .render(ctx);
        return;
    }

    // `⋯` Page Actions `MenuButton` opening `Side::Above` (replaces inline Rename/Dup/Del/BG/Link BG).
    if x + btn_h <= max_x {
        let is_bg = pages.get(active_idx).is_some_and(|p| p.is_background);
        let has_bg = pages.iter().any(|p| p.is_background);
        let has_linked_bg = pages.get(active_idx).is_some_and(|p| p.back_page.is_some());
        let can_delete = pages.len() > 1;
        let mut menu_items = vec![
            MenuItem::new("Rename Page…"),
            MenuItem::new("Duplicate Page"),
            MenuItem::new("Delete Page").enabled(can_delete),
            MenuItem::new(if is_bg {
                "Unset Background Page"
            } else {
                "Mark as Background Page"
            })
            .separated(),
        ];
        if !is_bg && has_bg {
            menu_items.push(MenuItem::new(if has_linked_bg {
                "Unlink Background Page"
            } else {
                "Link Background Page"
            }));
        }
        let e_ops = emit;
        MenuButton::new("Page Actions", page_ops_menu, menu_items, move |idx| match idx {
            0 => e_ops(DockAction::BeginRenamePage(active_idx)),
            1 => e_ops(DockAction::DuplicatePage(active_idx)),
            2 if can_delete => e_ops(DockAction::DeletePage(active_idx)),
            3 => e_ops(DockAction::TogglePageBackground(active_idx)),
            4 if !is_bg && has_bg => e_ops(DockAction::AssignBackPage(active_idx)),
            _ => {}
        })
        .icon(phosphor::DOTS_THREE, 14.0, None)
        .at(x, y)
        .width(btn_h)
        .height(btn_h)
        .side(PopupSide::Above)
        .align(PopupAlign::Start)
        .tooltip("Page Actions (Rename, Duplicate, Delete, Background)")
        .render(ctx);
        x += btn_h + space::XS;
    }

    // Quiet status summary in remaining left-slot width.
    let rem_w = max_x - x;
    if rem_w > 60.0 && !quiet_status.is_empty() {
        let st = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Regular,
            color: t.text_secondary(),
        };
        let sm = Node::measure_text(quiet_status, &st);
        ctx.add(Node::Text {
            rect: Rect::new(
                x,
                rect.y() + (rect.h() - sm.h) / 2.0,
                sm.w.min(rem_w),
                sm.h,
            ),
            content: quiet_status.to_string(),
            style: st,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pergola::theme::Semantic;

    #[test]
    fn text_box_master_and_all_builtin_stencils_render_visible_thumbnails() {
        let t = Semantic::LIGHT;
        let tile = Rect::new(8.0, 8.0, 44.0, 44.0);
        let packs = all_builtin_stencils();
        let text_box = packs[0]
            .masters
            .iter()
            .find(|m| m.id == 11 && m.name == "Text Box")
            .expect("Basic Shapes pack must include Text Box master id 11");

        let (fill_col, stroke_col) =
            master_preview_colors(text_box, t.bg_surface(), t.text_secondary());
        let nodes = build_master_thumbnail_nodes(
            text_box,
            tile,
            fill_col,
            stroke_col,
            t.border_strong(),
            t.text_secondary(),
        );
        assert!(
            nodes.len() >= 2,
            "Text Box thumbnail should emit dashed frame + TEXT_T glyph, got {}",
            nodes.len()
        );
        assert!(
            nodes
                .iter()
                .any(|n| matches!(n, Node::Fill(fp) if !fp.verbs.is_empty() && !fp.points.is_empty())),
            "Text Box thumbnail must include a visible dashed border frame"
        );
        assert!(
            nodes.iter().any(|n| matches!(
                n,
                Node::Text { content, style, .. }
                    if content == &phosphor::TEXT_T.to_string()
                        && style.family == font::ICONS
                        && (style.size - 16.0).abs() < 0.01
                        && style.color.a > 0.1
            )),
            "Text Box thumbnail must include a centered 16pt phosphor::TEXT_T glyph"
        );

        // Every built-in master across all 9 packs must produce at least one visible preview node.
        for pack in &packs {
            for master in &pack.masters {
                let (fc, sc) = master_preview_colors(master, t.bg_surface(), t.text_secondary());
                let preview = build_master_thumbnail_nodes(
                    master,
                    tile,
                    fc,
                    sc,
                    t.border_strong(),
                    t.text_secondary(),
                );
                let has_visible = preview.iter().any(|n| match n {
                    Node::Fill(fp) => !fp.verbs.is_empty() && !fp.points.is_empty(),
                    Node::Rect { fill, .. } => fill.a > 0.01,
                    Node::Text { content, style, .. } => !content.is_empty() && style.color.a > 0.01,
                    _ => true,
                });
                assert!(
                    has_visible,
                    "master '{}' (id {}) in pack '{}' produced a blank thumbnail",
                    master.name, master.id, pack.name
                );
            }
        }
    }
}
