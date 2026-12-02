//! Collapsible left **Stencil & Page/Layer Dock**
//! (`docs/spec/officina-diagram.md` §5.5, §5.6, §6.4).
//!
//! Ships all 9 clean-room built-in stencil packs (Basic Shapes, Flowchart, UML,
//! Network & Cloud, Org Chart, Entity-Relationship, BPMN & Swimlanes, Floor Plan
//! & Architecture, UI Wireframe & Mobile) alongside custom `.ostencil`/`.vssx`
//! packs, full Layer CRUD (add, rename, delete, visible/lock/print/active/color
//! override), and page tabs with add/rename/reorder/background-page assignment.

use officina_diagram::dimension::{sync_dimension_geometry, CELL_DIM_KIND, CELL_DIM_OFFSET};
use officina_diagram::model::{Master, Page, ShapeId, Stencil};
use officina_diagram::ops::DiagramOp;
use officina_diagram::stencils;
use pergola::geom::Rect;
use pergola::node::{Node, TextStyle};
use pergola::reactive::Mutable;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{Button, TextField};

use crate::doc::Doc;

pub const DOCK_W: f32 = 220.0;
pub const TABS_H: f32 = 30.0;
/// Sentinel `active_pack` index selecting the live document `My Masters` pack.
pub const MY_MASTERS_PACK: usize = usize::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DockTab {
    #[default]
    Stencils,
    Layers,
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
    // Recursively clone grouped master descendants with freshly allocated IDs.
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
/// Clears any `back_page` links pointing to the deleted page in the same atomic transaction so
/// Undo restores both the page and its background links cleanly.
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

/// Renders the collapsible left Stencil & Layer Dock.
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
    emit: impl Fn(DockAction) + Clone + Send + Sync + 'static,
) {
    let t = ctx.theme;
    ctx.add(Node::Rect {
        rect,
        fill: t.bg_surface(),
        radius: 0.0,
    });
    // Right border divider.
    ctx.add(Node::Path {
        p0: (rect.x() + rect.w() - 1.0, rect.y()),
        p1: (rect.x() + rect.w() - 1.0, rect.y() + rect.h()),
        width: 1.0,
        color: t.border_default(),
    });

    let pad = 8.0;
    let inner_w = (rect.w() - pad * 2.0).max(40.0);
    let half_w = (inner_w - 4.0) * 0.5;
    let mut y = rect.y() + pad;

    // Tab switcher: Stencils | Layers.
    let e_st = emit.clone();
    let st_btn = if tab == DockTab::Stencils {
        Button::primary("Stencils")
    } else {
        Button::secondary("Stencils")
    };
    st_btn
        .at(rect.x() + pad, y)
        .width(half_w)
        .on_click(move || e_st(DockAction::SwitchTab(DockTab::Stencils)))
        .render(ctx);

    let e_ly = emit.clone();
    let ly_btn = if tab == DockTab::Layers {
        Button::primary("Layers")
    } else {
        Button::secondary("Layers")
    };
    ly_btn
        .at(rect.x() + pad + half_w + 4.0, y)
        .width(half_w)
        .on_click(move || e_ly(DockAction::SwitchTab(DockTab::Layers)))
        .render(ctx);
    y += 36.0;

    match tab {
        DockTab::Stencils => {
            let query = search.get_cloned().text().to_ascii_lowercase();
            TextField::new(search)
                .placeholder("Search stencils...")
                .at(rect.x() + pad, y)
                .width(inner_w)
                .render(ctx);
            y += 38.0;

            let header_style = TextStyle {
                family: font::SANS.into(),
                size: type_size::XS,
                weight: Weight::Semibold,
                color: t.text_secondary(),
            };

            let bottom_reserved = 68.0;
            if query.trim().is_empty() {
                // Live document `My Masters` pack selector pill.
                let e_mm = emit.clone();
                let mm_label = format!("My Masters ({})", doc_masters.len());
                let mm_btn = if active_pack == MY_MASTERS_PACK {
                    Button::primary(mm_label)
                } else {
                    Button::ghost(mm_label)
                };
                mm_btn
                    .at(rect.x() + pad, y)
                    .width(inner_w)
                    .on_click(move || e_mm(DockAction::SelectMyMasters))
                    .render(ctx);
                y += 28.0;

                // Built-in & loaded pack selector pills.
                for (pi, pack) in packs.iter().enumerate() {
                    if y + 24.0 > rect.y() + rect.h() - 160.0 {
                        break;
                    }
                    let e = emit.clone();
                    let btn = if pi == active_pack {
                        Button::primary(&pack.name)
                    } else {
                        Button::ghost(&pack.name)
                    };
                    btn.at(rect.x() + pad, y)
                        .width(inner_w)
                        .on_click(move || e(DockAction::SelectPack(pi)))
                        .render(ctx);
                    y += 28.0;
                }
                y += 4.0;
                ctx.add(Node::Text {
                    rect: Rect::new(rect.x() + pad, y, inner_w, 16.0),
                    content: if active_pack == MY_MASTERS_PACK {
                        "My Masters (click to place)".into()
                    } else {
                        "Shapes (click to place)".into()
                    },
                    style: header_style,
                });
                y += 18.0;
                if active_pack == MY_MASTERS_PACK {
                    if doc_masters.is_empty() {
                        ctx.add(Node::Text {
                            rect: Rect::new(rect.x() + pad, y, inner_w, 28.0),
                            content: "Select shape(s) and click + Master.".into(),
                            style: TextStyle {
                                family: font::SANS.into(),
                                size: type_size::XS,
                                weight: Weight::Regular,
                                color: t.text_secondary(),
                            },
                        });
                    } else {
                        for (mi, m) in doc_masters.iter().enumerate() {
                            if y + 28.0 > rect.y() + rect.h() - bottom_reserved {
                                break;
                            }
                            let e = emit.clone();
                            Button::secondary(&m.name)
                                .at(rect.x() + pad, y)
                                .width(inner_w)
                                .on_click(move || e(DockAction::PlaceDocMaster(mi)))
                                .render(ctx);
                            y += 30.0;
                        }
                    }
                } else if let Some(pack) = packs.get(active_pack) {
                    for (mi, m) in pack.masters.iter().enumerate() {
                        if y + 28.0 > rect.y() + rect.h() - bottom_reserved {
                            break;
                        }
                        let e = emit.clone();
                        Button::secondary(&m.name)
                            .at(rect.x() + pad, y)
                            .width(inner_w)
                            .on_click(move || {
                                e(DockAction::PlaceMaster {
                                    pack_idx: active_pack,
                                    master_idx: mi,
                                })
                            })
                            .render(ctx);
                        y += 30.0;
                    }
                }
            } else {
                // Filtered search across `My Masters` and all stencil packs.
                ctx.add(Node::Text {
                    rect: Rect::new(rect.x() + pad, y, inner_w, 16.0),
                    content: "Matching Shapes".into(),
                    style: header_style,
                });
                y += 18.0;
                for (mi, m) in doc_masters.iter().enumerate() {
                    if !m.name.to_ascii_lowercase().contains(query.trim()) {
                        continue;
                    }
                    if y + 28.0 > rect.y() + rect.h() - bottom_reserved {
                        break;
                    }
                    let e = emit.clone();
                    Button::secondary(format!("{} (My Masters)", m.name))
                        .at(rect.x() + pad, y)
                        .width(inner_w)
                        .on_click(move || e(DockAction::PlaceDocMaster(mi)))
                        .render(ctx);
                    y += 30.0;
                }
                for (pi, pack) in packs.iter().enumerate() {
                    for (mi, m) in pack.masters.iter().enumerate() {
                        if !m.name.to_ascii_lowercase().contains(query.trim()) {
                            continue;
                        }
                        if y + 28.0 > rect.y() + rect.h() - bottom_reserved {
                            break;
                        }
                        let e = emit.clone();
                        Button::secondary(format!("{} ({})", m.name, pack.name))
                            .at(rect.x() + pad, y)
                            .width(inner_w)
                            .on_click(move || {
                                e(DockAction::PlaceMaster {
                                    pack_idx: pi,
                                    master_idx: mi,
                                })
                            })
                            .render(ctx);
                        y += 30.0;
                    }
                }
            }

            // Bottom custom master authoring & stencil library buttons.
            let footer_y = (rect.y() + rect.h() - 66.0).max(y);
            let e_save_m = emit.clone();
            Button::secondary("+ Master")
                .tooltip("Save current selection as a custom Master")
                .at(rect.x() + pad, footer_y)
                .width(half_w)
                .on_click(move || e_save_m(DockAction::SaveSelectionAsMaster))
                .render(ctx);
            let e_exp = emit.clone();
            Button::secondary("Export Stcl")
                .tooltip("Export Document Stencil (.ostencil)")
                .at(rect.x() + pad + half_w + 4.0, footer_y)
                .width(half_w)
                .on_click(move || e_exp(DockAction::ExportDocStencil))
                .render(ctx);

            let e_load = emit;
            Button::secondary("+ Load .vssx / .ostencil")
                .at(rect.x() + pad, footer_y + 30.0)
                .width(inner_w)
                .on_click(move || e_load(DockAction::LoadCustomStencil))
                .render(ctx);
        }
        DockTab::Layers => {
            let e_add = emit.clone();
            Button::secondary("+ Add Layer")
                .at(rect.x() + pad, y)
                .width(inner_w)
                .on_click(move || e_add(DockAction::AddLayer))
                .render(ctx);
            y += 36.0;

            let lbl_style = TextStyle {
                family: font::SANS.into(),
                size: type_size::SM,
                weight: Weight::Medium,
                color: t.text_primary(),
            };
            if let Some(p) = page {
                if p.layers.is_empty() {
                    ctx.add(Node::Text {
                        rect: Rect::new(rect.x() + pad, y, inner_w, 18.0),
                        content: "No layers (all shapes visible)".into(),
                        style: TextStyle {
                            color: t.text_secondary(),
                            ..lbl_style.clone()
                        },
                    });
                }
                for layer in &p.layers {
                    if y + 60.0 > rect.y() + rect.h() {
                        break;
                    }
                    let lid = layer.id;
                    if let Some((ren_lid, ref edit_state)) = renaming_layer {
                        if ren_lid == lid {
                            let fw = (inner_w - 58.0).max(72.0);
                            let e_sub = emit.clone();
                            let edit_ok = edit_state.clone();
                            TextField::new(edit_state.clone())
                                .placeholder("Layer name...")
                                .autofocus(true)
                                .at(rect.x() + pad, y)
                                .width(fw)
                                .on_submit(move |txt| {
                                    e_sub(DockAction::RenameLayerTo(lid, txt.to_string()))
                                })
                                .render(ctx);
                            let e_ok = emit.clone();
                            Button::primary("OK")
                                .at(rect.x() + pad + fw + 3.0, y)
                                .width(30.0)
                                .on_click(move || {
                                    let txt = edit_ok.get_cloned().text().to_string();
                                    e_ok(DockAction::RenameLayerTo(lid, txt));
                                })
                                .render(ctx);
                            let e_cx = emit.clone();
                            Button::ghost("x")
                                .at(rect.x() + pad + fw + 36.0, y)
                                .width(22.0)
                                .on_click(move || e_cx(DockAction::CancelRenameLayer))
                                .render(ctx);
                            y += 32.0;
                        } else {
                            render_layer_header_row(
                                ctx,
                                rect.x() + pad,
                                y,
                                inner_w,
                                layer,
                                &lbl_style,
                                &emit,
                            );
                            y += 26.0;
                        }
                    } else {
                        render_layer_header_row(
                            ctx,
                            rect.x() + pad,
                            y,
                            inner_w,
                            layer,
                            &lbl_style,
                            &emit,
                        );
                        y += 26.0;
                    }

                    let bw = ((inner_w - 16.0) / 5.0).max(32.0);
                    let mut bx = rect.x() + pad;

                    let e1 = emit.clone();
                    (if layer.visible {
                        Button::primary("V")
                    } else {
                        Button::secondary("V")
                    })
                    .tooltip("Toggle visibility")
                    .at(bx, y)
                    .width(bw)
                    .on_click(move || e1(DockAction::ToggleLayerVisible(lid)))
                    .render(ctx);
                    bx += bw + 4.0;

                    let e2 = emit.clone();
                    (if layer.lock {
                        Button::destructive("L")
                    } else {
                        Button::secondary("L")
                    })
                    .tooltip("Toggle lock")
                    .at(bx, y)
                    .width(bw)
                    .on_click(move || e2(DockAction::ToggleLayerLock(lid)))
                    .render(ctx);
                    bx += bw + 4.0;

                    let e3 = emit.clone();
                    (if layer.print {
                        Button::primary("P")
                    } else {
                        Button::secondary("P")
                    })
                    .tooltip("Toggle print")
                    .at(bx, y)
                    .width(bw)
                    .on_click(move || e3(DockAction::ToggleLayerPrint(lid)))
                    .render(ctx);
                    bx += bw + 4.0;

                    let e4 = emit.clone();
                    (if layer.active {
                        Button::primary("A")
                    } else {
                        Button::secondary("A")
                    })
                    .tooltip("Toggle active layer")
                    .at(bx, y)
                    .width(bw)
                    .on_click(move || e4(DockAction::ToggleLayerActive(lid)))
                    .render(ctx);
                    bx += bw + 4.0;

                    let e5 = emit.clone();
                    (if layer.color.is_some() {
                        Button::primary("C")
                    } else {
                        Button::secondary("C")
                    })
                    .tooltip("Toggle / cycle layer color override")
                    .at(bx, y)
                    .width(bw)
                    .on_click(move || e5(DockAction::ToggleLayerColor(lid)))
                    .render(ctx);

                    y += 34.0;
                }
            }
        }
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
    let mut name_w = (inner_w - 64.0).max(40.0);
    if let Some(rgb24) = layer.color {
        ctx.add(Node::Rect {
            rect: Rect::new(x0, y + 6.0, 10.0, 10.0),
            fill: crate::render::rgb(rgb24),
            radius: 2.0,
        });
        name_x += 14.0;
        name_w = (name_w - 14.0).max(28.0);
    }
    ctx.add(Node::Text {
        rect: Rect::new(name_x, y + 4.0, name_w, 16.0),
        content: layer.name.clone(),
        style: lbl_style.clone(),
    });
    let e_ren = emit.clone();
    Button::ghost("Ren")
        .tooltip("Rename layer")
        .at(x0 + inner_w - 60.0, y)
        .width(34.0)
        .on_click(move || e_ren(DockAction::BeginRenameLayer(lid)))
        .render(ctx);
    let e_del = emit.clone();
    Button::ghost("x")
        .tooltip("Delete layer")
        .at(x0 + inner_w - 24.0, y)
        .width(24.0)
        .on_click(move || e_del(DockAction::DeleteLayer(lid)))
        .render(ctx);
}

/// Renders the bottom Page Tabs strip (clickable page tabs with `[BG]` badge,
/// `+` New Page, Rename, Duplicate, Delete, Toggle Background, and Link BG).
pub fn render_page_tabs(
    ctx: &mut Ctx,
    rect: Rect,
    pages: &[Page],
    active_idx: usize,
    renaming: Option<(usize, Mutable<TextEdit>)>,
    emit: impl Fn(DockAction) + Clone + Send + Sync + 'static,
) {
    let t = ctx.theme;
    ctx.add(Node::Rect {
        rect,
        fill: t.bg_surface(),
        radius: 0.0,
    });
    ctx.add(Node::Path {
        p0: (rect.x(), rect.y()),
        p1: (rect.x() + rect.w(), rect.y()),
        width: 1.0,
        color: t.border_default(),
    });

    let mut x = rect.x() + 6.0;
    let y = rect.y() + 2.0;

    // Reserve right-side action cluster width so controls remain reachable.
    let actions_reserve = if renaming.is_some() { 260.0 } else { 320.0 };
    let tabs_limit = (rect.x() + rect.w() - actions_reserve).max(rect.x() + 140.0);

    for (i, p) in pages.iter().enumerate() {
        let label = if p.is_background {
            format!("[BG] {}", p.name)
        } else {
            p.name.clone()
        };
        let w = (label.len() as f32 * 7.2 + 22.0).clamp(64.0, 160.0);
        if x + w > tabs_limit && i > 0 {
            break;
        }
        let e = emit.clone();
        let btn = if i == active_idx {
            Button::primary(label)
        } else {
            Button::secondary(label)
        };
        btn.at(x, y)
            .width(w)
            .on_click(move || e(DockAction::SelectPage(i)))
            .render(ctx);
        x += w + 4.0;
    }

    // `+` New Page button right beside the page tabs.
    let e_add = emit.clone();
    Button::secondary("+")
        .tooltip("New Page")
        .at(x, y)
        .width(28.0)
        .on_click(move || e_add(DockAction::AddPage))
        .render(ctx);
    x += 34.0;

    if let Some((ren_idx, edit_state)) = renaming {
        let field_w = (rect.x() + rect.w() - x - 116.0).clamp(80.0, 180.0);
        let e_sub = emit.clone();
        let edit_for_ok = edit_state.clone();
        TextField::new(edit_state)
            .placeholder("Page name...")
            .autofocus(true)
            .at(x, y)
            .width(field_w)
            .on_submit(move |txt| e_sub(DockAction::RenamePageTo(ren_idx, txt.to_string())))
            .render(ctx);
        x += field_w + 4.0;

        let e_ok = emit.clone();
        Button::primary("Save")
            .at(x, y)
            .width(50.0)
            .on_click(move || {
                let txt = edit_for_ok.get_cloned().text().to_string();
                e_ok(DockAction::RenamePageTo(ren_idx, txt));
            })
            .render(ctx);
        x += 54.0;

        let e_cancel = emit;
        Button::ghost("Esc")
            .at(x, y)
            .width(44.0)
            .on_click(move || e_cancel(DockAction::CancelRenamePage))
            .render(ctx);
        return;
    }

    let right_edge = rect.x() + rect.w() - 6.0;

    if x + 58.0 <= right_edge {
        let e_ren = emit.clone();
        Button::ghost("Rename")
            .tooltip("Rename active page")
            .at(x, y)
            .width(58.0)
            .on_click(move || e_ren(DockAction::BeginRenamePage(active_idx)))
            .render(ctx);
        x += 62.0;
    }

    if x + 44.0 <= right_edge {
        let e_dup = emit.clone();
        Button::ghost("Dup")
            .tooltip("Duplicate active page")
            .at(x, y)
            .width(44.0)
            .on_click(move || e_dup(DockAction::DuplicatePage(active_idx)))
            .render(ctx);
        x += 48.0;
    }

    if pages.len() > 1 && x + 44.0 <= right_edge {
        let e_del = emit.clone();
        Button::ghost("Del")
            .tooltip("Delete active page")
            .at(x, y)
            .width(44.0)
            .on_click(move || e_del(DockAction::DeletePage(active_idx)))
            .render(ctx);
        x += 48.0;
    }

    let is_bg = pages.get(active_idx).is_some_and(|p| p.is_background);
    if x + 56.0 <= right_edge {
        let e_bg = emit.clone();
        (if is_bg {
            Button::primary("[BG]")
        } else {
            Button::ghost("BG")
        })
        .tooltip("Toggle Background Page")
        .at(x, y)
        .width(52.0)
        .on_click(move || e_bg(DockAction::TogglePageBackground(active_idx)))
        .render(ctx);
        x += 56.0;
    }

    let has_bg = pages.iter().any(|p| p.is_background);
    let has_linked_bg = pages.get(active_idx).is_some_and(|p| p.back_page.is_some());
    if !is_bg && has_bg && x + 68.0 <= right_edge {
        let e_assign = emit;
        (if has_linked_bg {
            Button::primary("Link BG")
        } else {
            Button::ghost("Link BG")
        })
        .tooltip("Link or unlink Background Page")
        .at(x, y)
        .width(66.0)
        .on_click(move || e_assign(DockAction::AssignBackPage(active_idx)))
        .render(ctx);
    }
}
