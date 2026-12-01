//! Right-hand contextual **Inspector Panel**
//! (`docs/spec/officina-diagram.md` §5.3, §5.6, §6.4).
//!
//! Covers Style, Geometry/Transform, Connector/Routing, Layers, typed Shape Data
//! (`Property`) CRUD, and an optional collapsible ShapeSheet cell viewer/editor
//! drawer with live reactive recalculation.

use officina_diagram::model::{
    Cell, Color, DashPattern, Fill, Page, PropType, ShapeId, ShapeProperty, Stroke,
};
use officina_diagram::ops::DiagramOp;
use officina_diagram::routing::{LineRouteExt, RouteStyle};
use officina_diagram::shapesheet;
use officina_diagram::units::Unit;
use pergola::geom::Rect;
use pergola::node::{Node, TextStyle};
use pergola::theme::{font, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::Button;

use crate::doc::Doc;

pub const INSPECTOR_W: f32 = 248.0;

#[derive(Debug, Clone, PartialEq)]
pub enum InspectorAction {
    SetFill(Option<(u8, u8, u8)>),
    SetStrokeColor((u8, u8, u8)),
    SetStrokeWidth(f64),
    CycleDash,
    CycleEndArrow,
    SetOpacity(f32),
    NudgeGeom {
        dx: f64,
        dy: f64,
        dw: f64,
        dh: f64,
        dangle_deg: f64,
    },
    FlipX,
    FlipY,
    SetRouteStyle(RouteStyle, LineRouteExt),
    CycleLineJump,
    ToggleShapeLayer(u32),
    AddShapeProperty,
    DeleteShapeProperty(usize),
    ToggleShapeSheet,
}

/// Adds or updates a typed Shape Data (`Property`) row on `shape_id` via an undoable op.
pub fn upsert_shape_property(
    doc: &mut Doc,
    shape_id: ShapeId,
    prop: ShapeProperty,
) -> bool {
    let Some(page_id) = doc.current_page_id() else {
        return false;
    };
    let Some(mut shape) = doc.current_page().and_then(|p| p.shape(shape_id)).cloned() else {
        return false;
    };
    if let Some(existing) = shape.properties.iter_mut().find(|p| p.name == prop.name) {
        *existing = prop;
    } else {
        shape.properties.push(prop);
    }
    doc.run(
        "Edit Shape Data",
        vec![DiagramOp::SetShape {
            page_id,
            shape: Box::new(shape),
        }],
    );
    true
}

/// Removes Shape Data property at `index` on `shape_id` via an undoable op.
pub fn remove_shape_property(doc: &mut Doc, shape_id: ShapeId, index: usize) -> bool {
    let Some(page_id) = doc.current_page_id() else {
        return false;
    };
    let Some(mut shape) = doc.current_page().and_then(|p| p.shape(shape_id)).cloned() else {
        return false;
    };
    if index >= shape.properties.len() {
        return false;
    }
    shape.properties.remove(index);
    doc.run(
        "Delete Shape Data",
        vec![DiagramOp::SetShape {
            page_id,
            shape: Box::new(shape),
        }],
    );
    true
}

/// Sets a ShapeSheet cell formula on `shape_id` via an undoable `SetShapeCell` op
/// and runs reactive dirty recalculation on the page.
pub fn set_shapesheet_formula(
    doc: &mut Doc,
    shape_id: ShapeId,
    cell_name: &str,
    formula: &str,
) -> bool {
    let Some(page_id) = doc.current_page_id() else {
        return false;
    };
    let cell = Cell::formula(0.0, Unit::In, formula);
    doc.run(
        "Edit ShapeSheet Cell",
        vec![DiagramOp::SetShapeCell {
            page_id,
            shape_id,
            name: cell_name.to_string(),
            cell: Some(cell),
        }],
    );
    let _ = shapesheet::recalc_dirty(
        &mut doc.diagram,
        doc.page_idx,
        &[(shape_id, cell_name.to_string())],
    );
    true
}

/// Applies an [`InspectorAction`] to the currently selected shapes on the active page.
pub fn apply_action(
    doc: &mut Doc,
    selected: &[ShapeId],
    action: InspectorAction,
    shapesheet_open: &mut bool,
) -> bool {
    if matches!(action, InspectorAction::ToggleShapeSheet) {
        *shapesheet_open = !*shapesheet_open;
        return true;
    }
    let Some(page_id) = doc.current_page_id() else {
        return false;
    };
    if selected.is_empty() {
        if let InspectorAction::CycleLineJump = action {
            if let Some(page) = doc.current_page().cloned() {
                let mut r = page.routing;
                r.line_jump_code = (r.line_jump_code + 1) % 4;
                doc.run(
                    "Line Jumps",
                    vec![DiagramOp::SetPageMeta {
                        page_id,
                        name: page.name,
                        width_in: page.width_in,
                        height_in: page.height_in,
                        is_background: page.is_background,
                        back_page: page.back_page,
                        auto_expand: page.auto_expand,
                        grid_spacing_in: page.grid_spacing_in,
                        routing: r,
                    }],
                );
                return true;
            }
        }
        return false;
    }

    let mut ops = Vec::new();
    let Some(page) = doc.current_page().cloned() else {
        return false;
    };

    for &sid in selected {
        let Some(sh) = page.shape(sid) else { continue };
        match &action {
            InspectorAction::SetFill(col_opt) => {
                let mut st = sh.style.clone();
                st.fill = Some(match *col_opt {
                    Some((r, g, b)) => Fill::Solid(Color::rgb(r, g, b)),
                    None => Fill::None,
                });
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::SetStrokeColor((r, g, b)) => {
                let mut st = sh.style.clone();
                let mut stroke = st.stroke.clone().unwrap_or_else(Stroke::default);
                stroke.color = Some(Color::rgb(*r, *g, *b));
                st.stroke = Some(stroke);
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::SetStrokeWidth(w) => {
                let mut st = sh.style.clone();
                let mut stroke = st.stroke.clone().unwrap_or_else(Stroke::default);
                stroke.width_pt = *w;
                st.stroke = Some(stroke);
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::CycleDash => {
                let mut st = sh.style.clone();
                let mut stroke = st.stroke.clone().unwrap_or_else(Stroke::default);
                stroke.dash = match stroke.dash {
                    DashPattern::Solid => DashPattern::Dash,
                    DashPattern::Dash => DashPattern::Dot,
                    DashPattern::Dot => DashPattern::DashDot,
                    _ => DashPattern::Solid,
                };
                st.stroke = Some(stroke);
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::CycleEndArrow => {
                let mut st = sh.style.clone();
                let mut stroke = st.stroke.clone().unwrap_or_else(Stroke::default);
                stroke.end_arrow = match stroke.end_arrow {
                    0 => 4,
                    4 => 13,
                    13 => 22,
                    22 => 27,
                    _ => 0,
                };
                st.stroke = Some(stroke);
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::SetOpacity(op) => {
                let mut st = sh.style.clone();
                st.opacity = Some(op.clamp(0.05, 1.0));
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(st),
                });
            }
            InspectorAction::NudgeGeom {
                dx,
                dy,
                dw,
                dh,
                dangle_deg,
            } => {
                let mut xf = sh.xform;
                xf.pin_x += *dx;
                xf.pin_y += *dy;
                xf.width = (xf.width + *dw).max(0.15);
                xf.height = (xf.height + *dh).max(0.15);
                xf.loc_pin_x = xf.width * 0.5;
                xf.loc_pin_y = xf.height * 0.5;
                xf.angle += dangle_deg.to_radians();
                ops.push(DiagramOp::SetShapeXform {
                    page_id,
                    shape_id: sid,
                    xform: xf,
                });
            }
            InspectorAction::FlipX => {
                let mut xf = sh.xform;
                xf.flip_x = !xf.flip_x;
                ops.push(DiagramOp::SetShapeXform {
                    page_id,
                    shape_id: sid,
                    xform: xf,
                });
            }
            InspectorAction::FlipY => {
                let mut xf = sh.xform;
                xf.flip_y = !xf.flip_y;
                ops.push(DiagramOp::SetShapeXform {
                    page_id,
                    shape_id: sid,
                    xform: xf,
                });
            }
            InspectorAction::SetRouteStyle(style, ext) => {
                if let Some(mut l) = sh.line_1d {
                    l.route_style = *style as u8;
                    l.route_ext = *ext as u8;
                    ops.push(DiagramOp::SetShapeLine1D {
                        page_id,
                        shape_id: sid,
                        line_1d: Some(l),
                    });
                }
            }
            InspectorAction::CycleLineJump => {
                if let Some(mut l) = sh.line_1d {
                    l.line_jump_code = Some((l.line_jump_code.unwrap_or(0) + 1) % 4);
                    ops.push(DiagramOp::SetShapeLine1D {
                        page_id,
                        shape_id: sid,
                        line_1d: Some(l),
                    });
                }
            }
            InspectorAction::ToggleShapeLayer(lid) => {
                let mut members = sh.layer_members.clone();
                if let Some(pos) = members.iter().position(|&id| id == *lid) {
                    members.remove(pos);
                } else {
                    members.push(*lid);
                }
                ops.push(DiagramOp::SetShapeLayerMembers {
                    page_id,
                    shape_id: sid,
                    layers: members,
                });
            }
            InspectorAction::AddShapeProperty => {
                let mut cloned = sh.clone();
                let idx = cloned.properties.len() + 1;
                cloned.properties.push(ShapeProperty {
                    name: format!("Prop{idx}"),
                    label: format!("Property {idx}"),
                    prop_type: PropType::String,
                    value: String::new(),
                    ..Default::default()
                });
                ops.push(DiagramOp::SetShape {
                    page_id,
                    shape: Box::new(cloned),
                });
            }
            InspectorAction::DeleteShapeProperty(idx) => {
                let mut cloned = sh.clone();
                if *idx < cloned.properties.len() {
                    cloned.properties.remove(*idx);
                    ops.push(DiagramOp::SetShape {
                        page_id,
                        shape: Box::new(cloned),
                    });
                }
            }
            InspectorAction::ToggleShapeSheet => {}
        }
    }

    if ops.is_empty() {
        return false;
    }
    doc.run_with_reroute("Inspector Edit", ops, selected);
    true
}

/// Renders the contextual right-hand Inspector panel.
pub fn render_inspector(
    ctx: &mut Ctx,
    rect: Rect,
    page: Option<&Page>,
    selected: &[ShapeId],
    shapesheet_open: bool,
    emit: impl Fn(InspectorAction) + Clone + Send + Sync + 'static,
) {
    let t = ctx.theme;
    ctx.add(Node::Rect {
        rect,
        fill: t.bg_surface(),
        radius: 0.0,
    });
    ctx.add(Node::Path {
        p0: (rect.x(), rect.y()),
        p1: (rect.x(), rect.y() + rect.h()),
        width: 1.0,
        color: t.border_default(),
    });

    let pad = 10.0;
    let inner_w = (rect.w() - pad * 2.0).max(60.0);
    let mut y = rect.y() + pad;
    let h_style = TextStyle {
        family: font::SANS.into(),
        size: type_size::XS,
        weight: Weight::Semibold,
        color: t.text_secondary(),
    };
    let val_style = TextStyle {
        family: font::MONO.into(),
        size: type_size::SM,
        weight: Weight::Regular,
        color: t.text_primary(),
    };

    let Some(page) = page else { return };
    let first_shape = selected.first().and_then(|&id| page.shape(id));

    let Some(sh) = first_shape else {
        ctx.add(Node::Text {
            rect: Rect::new(rect.x() + pad, y, inner_w, 16.0),
            content: "PAGE PROPERTIES".into(),
            style: h_style.clone(),
        });
        y += 22.0;
        ctx.add(Node::Text {
            rect: Rect::new(rect.x() + pad, y, inner_w, 18.0),
            content: format!("Name: {}", page.name),
            style: val_style.clone(),
        });
        y += 20.0;
        ctx.add(Node::Text {
            rect: Rect::new(rect.x() + pad, y, inner_w, 18.0),
            content: format!("Size: {:.2} x {:.2} in", page.width_in, page.height_in),
            style: val_style.clone(),
        });
        y += 20.0;
        ctx.add(Node::Text {
            rect: Rect::new(rect.x() + pad, y, inner_w, 18.0),
            content: format!("Grid: {:.2} in | Shapes: {}", page.grid_spacing_in, page.shapes.len()),
            style: val_style,
        });
        y += 26.0;
        let e = emit;
        Button::secondary(format!("Line Jumps: mode {}", page.routing.line_jump_code))
            .at(rect.x() + pad, y)
            .width(inner_w)
            .on_click(move || e(InspectorAction::CycleLineJump))
            .render(ctx);
        return;
    };

    // 1. Geometry / Transform.
    ctx.add(Node::Text {
        rect: Rect::new(rect.x() + pad, y, inner_w, 16.0),
        content: format!("GEOMETRY — {}", sh.name),
        style: h_style.clone(),
    });
    y += 18.0;
    ctx.add(Node::Text {
        rect: Rect::new(rect.x() + pad, y, inner_w, 18.0),
        content: format!(
            "X:{:.2} Y:{:.2} W:{:.2} H:{:.2}",
            sh.xform.pin_x, sh.xform.pin_y, sh.xform.width, sh.xform.height
        ),
        style: val_style.clone(),
    });
    y += 18.0;
    ctx.add(Node::Text {
        rect: Rect::new(rect.x() + pad, y, inner_w, 18.0),
        content: format!("Angle: {:.1}°", sh.xform.angle.to_degrees()),
        style: val_style.clone(),
    });
    y += 22.0;

    let qw = (inner_w - 8.0) / 3.0;
    let e_rot = emit.clone();
    Button::secondary("+15°")
        .at(rect.x() + pad, y)
        .width(qw)
        .on_click(move || {
            e_rot(InspectorAction::NudgeGeom {
                dx: 0.0,
                dy: 0.0,
                dw: 0.0,
                dh: 0.0,
                dangle_deg: 15.0,
            })
        })
        .render(ctx);
    let e_fx = emit.clone();
    Button::secondary("Flip X")
        .at(rect.x() + pad + qw + 4.0, y)
        .width(qw)
        .on_click(move || e_fx(InspectorAction::FlipX))
        .render(ctx);
    let e_fy = emit.clone();
    Button::secondary("Flip Y")
        .at(rect.x() + pad + (qw + 4.0) * 2.0, y)
        .width(qw)
        .on_click(move || e_fy(InspectorAction::FlipY))
        .render(ctx);
    y += 38.0;

    // 2. Style (Fill swatches, Stroke width, Dash, Arrow, Opacity).
    ctx.add(Node::Text {
        rect: Rect::new(rect.x() + pad, y, inner_w, 16.0),
        content: "STYLE".into(),
        style: h_style.clone(),
    });
    y += 18.0;
    let swatches: [(&str, Option<(u8, u8, u8)>); 5] = [
        ("None", None),
        ("Blue", Some((0xDB, 0xEA, 0xFE))),
        ("Green", Some((0xDC, 0xFC, 0xE7))),
        ("Amber", Some((0xFE, 0xF3, 0xC7))),
        ("Rose", Some((0xFF, 0xE4, 0xE6))),
    ];
    let sw = ((inner_w - 16.0) / 5.0).max(32.0);
    for (i, &(lbl, col)) in swatches.iter().enumerate() {
        let e = emit.clone();
        Button::secondary(lbl)
            .at(rect.x() + pad + i as f32 * (sw + 4.0), y)
            .width(sw)
            .on_click(move || e(InspectorAction::SetFill(col)))
            .render(ctx);
    }
    y += 34.0;

    let bw3 = (inner_w - 8.0) / 3.0;
    let e_w = emit.clone();
    Button::secondary("1.5pt")
        .at(rect.x() + pad, y)
        .width(bw3)
        .on_click(move || e_w(InspectorAction::SetStrokeWidth(1.5)))
        .render(ctx);
    let e_d = emit.clone();
    Button::secondary("Dash")
        .at(rect.x() + pad + bw3 + 4.0, y)
        .width(bw3)
        .on_click(move || e_d(InspectorAction::CycleDash))
        .render(ctx);
    let e_a = emit.clone();
    Button::secondary("Arrow")
        .at(rect.x() + pad + (bw3 + 4.0) * 2.0, y)
        .width(bw3)
        .on_click(move || e_a(InspectorAction::CycleEndArrow))
        .render(ctx);
    y += 36.0;

    // 3. Connector / Routing section if 1D.
    if sh.is_1d {
        ctx.add(Node::Text {
            rect: Rect::new(rect.x() + pad, y, inner_w, 16.0),
            content: "CONNECTOR ROUTING".into(),
            style: h_style.clone(),
        });
        y += 18.0;
        let e1 = emit.clone();
        Button::secondary("Ortho")
            .at(rect.x() + pad, y)
            .width(bw3)
            .on_click(move || e1(InspectorAction::SetRouteStyle(RouteStyle::RightAngle, LineRouteExt::Straight)))
            .render(ctx);
        let e2 = emit.clone();
        Button::secondary("Straight")
            .at(rect.x() + pad + bw3 + 4.0, y)
            .width(bw3)
            .on_click(move || e2(InspectorAction::SetRouteStyle(RouteStyle::Straight, LineRouteExt::Straight)))
            .render(ctx);
        let e3 = emit.clone();
        Button::secondary("Curved")
            .at(rect.x() + pad + (bw3 + 4.0) * 2.0, y)
            .width(bw3)
            .on_click(move || e3(InspectorAction::SetRouteStyle(RouteStyle::RightAngle, LineRouteExt::Curved)))
            .render(ctx);
        y += 36.0;
    }

    // 4. Layers assignment.
    if !page.layers.is_empty() && y + 48.0 < rect.y() + rect.h() {
        ctx.add(Node::Text {
            rect: Rect::new(rect.x() + pad, y, inner_w, 16.0),
            content: "LAYERS".into(),
            style: h_style.clone(),
        });
        y += 18.0;
        for layer in page.layers.iter().take(4) {
            if y + 30.0 > rect.y() + rect.h() {
                break;
            }
            let assigned = sh.layer_members.contains(&layer.id);
            let lid = layer.id;
            let e = emit.clone();
            let btn = if assigned {
                Button::primary(&layer.name)
            } else {
                Button::secondary(&layer.name)
            };
            btn.at(rect.x() + pad, y)
                .width(inner_w)
                .on_click(move || e(InspectorAction::ToggleShapeLayer(lid)))
                .render(ctx);
            y += 30.0;
        }
        y += 4.0;
    }

    // 5. Shape Data (Property) CRUD.
    if y + 48.0 < rect.y() + rect.h() {
        ctx.add(Node::Text {
            rect: Rect::new(rect.x() + pad, y, inner_w, 16.0),
            content: format!("SHAPE DATA ({})", sh.properties.len()),
            style: h_style.clone(),
        });
        y += 18.0;
        for (pi, prop) in sh.properties.iter().take(4).enumerate() {
            if y + 24.0 > rect.y() + rect.h() - 40.0 {
                break;
            }
            ctx.add(Node::Text {
                rect: Rect::new(rect.x() + pad, y + 4.0, inner_w - 34.0, 18.0),
                content: format!("{}: {}", prop.label, prop.value),
                style: val_style.clone(),
            });
            let e_del = emit.clone();
            Button::ghost("x")
                .at(rect.x() + pad + inner_w - 28.0, y)
                .width(28.0)
                .on_click(move || e_del(InspectorAction::DeleteShapeProperty(pi)))
                .render(ctx);
            y += 28.0;
        }
        let e_add = emit.clone();
        Button::secondary("+ Add Property")
            .at(rect.x() + pad, y)
            .width(inner_w)
            .on_click(move || e_add(InspectorAction::AddShapeProperty))
            .render(ctx);
        y += 36.0;
    }

    // 6. Optional ShapeSheet drawer.
    if y + 32.0 < rect.y() + rect.h() {
        let e_ss = emit;
        Button::ghost(if shapesheet_open {
            "▾ ShapeSheet Cells"
        } else {
            "▸ ShapeSheet Cells"
        })
        .at(rect.x() + pad, y)
        .width(inner_w)
        .on_click(move || e_ss(InspectorAction::ToggleShapeSheet))
        .render(ctx);
        y += 32.0;
        if shapesheet_open {
            for (k, cell) in sh.cells.iter().take(6) {
                if y + 18.0 > rect.y() + rect.h() {
                    break;
                }
                let f = cell.formula.as_deref().unwrap_or("");
                ctx.add(Node::Text {
                    rect: Rect::new(rect.x() + pad, y, inner_w, 16.0),
                    content: format!("{k} = {:?} {f}", cell.val),
                    style: val_style.clone(),
                });
                y += 18.0;
            }
        }
    }
}
