//! Eight clean-room built-in starter diagram templates (`docs/spec/officina-diagram.md`).
//!
//! Each template produces a self-contained, themed [`Diagram`] that round-trips
//! cleanly through `.odiagram` (`write_diagram` -> `read_diagram`) and lowers to
//! valid display-list items and SVG.

use std::f64::consts::FRAC_PI_2;

use officina_core::history::Op;

use crate::containers::{
    add_member_to_container, attach_data_bar_ops, attach_icon_set_ops, attach_text_callout_ops,
};
use crate::dimension::{create_dimension_line_ops, DimensionKind, DimensionUnit};
use crate::layout::{auto_layout_ops, LayoutAlgorithm, LayoutDir, LayoutOptions};
use crate::mindmap::{add_mind_map_child_ops, create_mind_map_ops, CELL_MINDMAP_ROLE};
use crate::model::{
    CharStyle, Color, Connect, Diagram, Fill, GeomRow, GeomSection, HAlign, Line1D, Master, Page,
    ParaStyle, PropType, Shape, ShapeId, ShapeProperty, ShapeStyle, ShapeText, Stroke, TextField,
    TextRun, VAlign, FROM_PART_BEGIN, FROM_PART_END, TO_PART_WHOLE_SHAPE,
};
use crate::ops::DiagramOp;
use crate::routing::reroute_connected;
use crate::shapesheet::recalc_page;
use crate::stencils::{find_builtin_stencil, instantiate_master};
use crate::swimlanes::{
    add_org_subordinate_ops, build_org_person_shape, create_cross_functional_flowchart_ops,
    SwimlaneOrientation,
};
use crate::themes::{apply_theme_ops, find_builtin_theme};
use crate::timeline::create_timeline_ops;
use crate::units::Unit;

/// Metadata describing one built-in clean-room starter template.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TemplateInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub category: &'static str,
    pub description: &'static str,
}

const BUILTIN_TEMPLATES: [TemplateInfo; 8] = [
    TemplateInfo {
        id: "blank-architecture",
        name: "System Architecture",
        category: "Architecture",
        description: "Themed 3-tier system architecture with swimlanes, glued connectors, DataBar/IconSet Data Graphics, and live title block background.",
    },
    TemplateInfo {
        id: "microservices",
        name: "Microservices Topology",
        category: "Software",
        description: "API Gateway, Auth, Orders, Inventory, Event Bus, Postgres, and Redis — automatically laid out and orthogonally routed.",
    },
    TemplateInfo {
        id: "cross-functional-bpmn",
        name: "Cross-Functional Process",
        category: "Process",
        description: "3-lane Customer / Engineering / Ops swimlane pool with phase headers and Start/Task/Gateway/End BPMN flow.",
    },
    TemplateInfo {
        id: "org-chart",
        name: "Engineering Org Chart",
        category: "Organization",
        description: "VP -> Directors -> Leads -> ICs engineering hierarchy with Name/Role Shape Data and compact tree layout.",
    },
    TemplateInfo {
        id: "er-schema",
        name: "Database ER Schema",
        category: "Database",
        description: "Users, Orders, LineItems, and Products relational tables with crow's-foot ER cardinality connectors.",
    },
    TemplateInfo {
        id: "office-floor-plan",
        name: "Office Floor Plan",
        category: "Architecture",
        description: "Feet-inches architectural DrawingScale studio layout with hatched walls, swing doors, desks, conference table, and live Dimension Lines.",
    },
    TemplateInfo {
        id: "product-mind-map",
        name: "Product Mind Map",
        category: "Planning",
        description: "Balanced radial Mind Map with central topic, 4 color-coded branches, nested sub-topics, and smooth curved Bézier connectors.",
    },
    TemplateInfo {
        id: "project-timeline",
        name: "Project Timeline",
        category: "Planning",
        description: "Horizontal project roadmap bar with evenly spaced diamond milestone markers, vertical stems, and alternating above/below date cards.",
    },
];

/// Returns metadata for all 8 built-in clean-room starter templates.
pub fn builtin_templates() -> &'static [TemplateInfo] {
    &BUILTIN_TEMPLATES
}

/// Instantiates one of the 8 built-in clean-room starter templates by `id`.
pub fn instantiate_template(id: &str) -> Result<Diagram, String> {
    match id.trim() {
        "blank-architecture" => build_blank_architecture(),
        "microservices" => build_microservices(),
        "cross-functional-bpmn" => build_cross_functional_bpmn(),
        "org-chart" => build_org_chart(),
        "er-schema" => build_er_schema(),
        "office-floor-plan" => build_office_floor_plan(),
        "product-mind-map" => build_product_mind_map(),
        "project-timeline" => build_project_timeline(),
        other => Err(format!("unknown built-in template id: '{other}'")),
    }
}

fn apply_ops(doc: &mut Diagram, ops: Vec<DiagramOp>) {
    for op in ops {
        let _ = op.apply(doc);
    }
}

fn find_master(stencil_name: &str, master_name: &str) -> Option<Master> {
    let stencil = find_builtin_stencil(stencil_name)?;
    stencil
        .masters
        .into_iter()
        .find(|m| m.name.eq_ignore_ascii_case(master_name))
}

fn add_glued_connector(
    doc: &mut Diagram,
    page_idx: usize,
    from_id: ShapeId,
    to_id: ShapeId,
    label: &str,
    begin_arrow: u8,
    end_arrow: u8,
    stroke_color: Color,
) -> Option<ShapeId> {
    let page = doc.pages.get(page_idx)?;
    let s0 = page.shape(from_id)?;
    let s1 = page.shape(to_id)?;
    let (x0, y0) = (s0.xform.pin_x, s0.xform.pin_y);
    let (x1, y1) = (s1.xform.pin_x, s1.xform.pin_y);

    let cid = doc.alloc_id();
    let mut conn = Shape::new_connector(cid, x0, y0, x1, y1);
    conn.line_1d = Some(Line1D {
        begin_x: x0,
        begin_y: y0,
        end_x: x1,
        end_y: y1,
        obj_type: 2,
        route_style: 1,
        route_ext: 1,
        ..Default::default()
    });
    conn.style = ShapeStyle {
        fill: Some(Fill::None),
        stroke: Some(Stroke {
            color: Some(stroke_color),
            width_pt: 1.15,
            begin_arrow,
            end_arrow,
            begin_arrow_size: 2,
            end_arrow_size: 2,
            ..Default::default()
        }),
        text_bkgnd: if label.is_empty() {
            None
        } else {
            Some(Color::rgb(0xFF, 0xFF, 0xFF))
        },
        ..Default::default()
    };
    if !label.is_empty() {
        conn.text = ShapeText {
            runs: vec![TextRun {
                text: label.to_string(),
                char_ix: 0,
                para_ix: 0,
                field_ix: None,
            }],
            char_styles: vec![CharStyle {
                ix: 0,
                size_pt: 8.0,
                color: Color::rgb(0x33, 0x41, 0x55),
                ..Default::default()
            }],
            para_styles: vec![ParaStyle {
                ix: 0,
                align: HAlign::Center,
                ..Default::default()
            }],
            ..Default::default()
        };
    }

    let page = doc.pages.get_mut(page_idx)?;
    page.add_shape(conn);
    page.connects.push(Connect {
        from_sheet: cid,
        from_cell: "BeginX".into(),
        from_part: FROM_PART_BEGIN,
        to_sheet: from_id,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });
    page.connects.push(Connect {
        from_sheet: cid,
        from_cell: "EndX".into(),
        from_part: FROM_PART_END,
        to_sheet: to_id,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });
    Some(cid)
}

fn styled_box(
    id: ShapeId,
    x0: f64,
    y0: f64,
    w: f64,
    h: f64,
    label: &str,
    fill: Color,
    stroke: Color,
    text_color: Color,
) -> Shape {
    let mut s = Shape::new_rect(id, x0, y0, w, h);
    s.name = label.replace('\n', " ");
    s.geoms = vec![GeomSection {
        ix: 0,
        rows: rounded_rect_rows(0.07, 0.14),
        ..Default::default()
    }];
    s.style = ShapeStyle {
        fill: Some(Fill::Solid(fill)),
        stroke: Some(Stroke {
            color: Some(stroke),
            width_pt: 1.15,
            ..Default::default()
        }),
        v_align: Some(VAlign::Middle),
        ..Default::default()
    };
    s.text = ShapeText {
        runs: vec![TextRun {
            text: label.to_string(),
            char_ix: 0,
            para_ix: 0,
            field_ix: None,
        }],
        char_styles: vec![CharStyle {
            ix: 0,
            size_pt: 9.0,
            color: text_color,
            bold: true,
            ..Default::default()
        }],
        para_styles: vec![ParaStyle {
            ix: 0,
            align: HAlign::Center,
            ..Default::default()
        }],
        ..Default::default()
    };
    s
}

// ── 1. System Architecture (`blank-architecture`) ────────────────────────────

fn build_blank_architecture() -> Result<Diagram, String> {
    let mut doc = Diagram::new();
    doc.title = "System Architecture".into();
    if let Some(p) = doc.pages.first_mut() {
        p.name = "Architecture".into();
        p.width_in = 11.0;
        p.height_in = 8.5;
    }

    if let Some(preset) = find_builtin_theme("Atrium Classic") {
        let ops = apply_theme_ops(&doc, &preset);
        apply_ops(&mut doc, ops);
    }

    // Linked background page with a live `<fld>` engineering title block.
    let bg_id = doc.alloc_id();
    let mut bg = Page::new(bg_id, "Title Block");
    bg.width_in = 11.0;
    bg.height_in = 8.5;
    bg.is_background = true;

    let frame_id = doc.alloc_id();
    let mut frame = Shape::new_rect(frame_id, 0.25, 0.25, 10.5, 8.0);
    frame.name = "PageBorder".into();
    frame.style = ShapeStyle {
        fill: Some(Fill::None),
        stroke: Some(Stroke {
            color: Some(Color::rgb(0xCB, 0xD5, 0xE1)),
            width_pt: 0.75,
            ..Default::default()
        }),
        ..Default::default()
    };
    bg.add_shape(frame);

    let tb_id = doc.alloc_id();
    let mut tb = Shape::new_rect(tb_id, 6.25, 0.35, 4.4, 0.55);
    tb.name = "TitleBlock".into();
    tb.style = ShapeStyle {
        fill: Some(Fill::Solid(Color::rgb(0xF8, 0xFA, 0xFC))),
        stroke: Some(Stroke {
            color: Some(Color::rgb(0x94, 0xA3, 0xB8)),
            width_pt: 0.85,
            ..Default::default()
        }),
        v_align: Some(VAlign::Middle),
        ..Default::default()
    };
    tb.text = ShapeText {
        runs: vec![
            TextRun {
                text: "System Architecture".into(),
                char_ix: 0,
                para_ix: 0,
                field_ix: Some(0),
            },
            TextRun {
                text: "  |  Page ".into(),
                char_ix: 1,
                para_ix: 0,
                field_ix: None,
            },
            TextRun {
                text: "1".into(),
                char_ix: 1,
                para_ix: 0,
                field_ix: Some(1),
            },
            TextRun {
                text: " / ".into(),
                char_ix: 1,
                para_ix: 0,
                field_ix: None,
            },
            TextRun {
                text: "1".into(),
                char_ix: 1,
                para_ix: 0,
                field_ix: Some(2),
            },
        ],
        char_styles: vec![
            CharStyle {
                ix: 0,
                size_pt: 9.0,
                color: Color::rgb(0x0F, 0x17, 0x2A),
                bold: true,
                ..Default::default()
            },
            CharStyle {
                ix: 1,
                size_pt: 8.5,
                color: Color::rgb(0x47, 0x55, 0x69),
                ..Default::default()
            },
        ],
        para_styles: vec![ParaStyle {
            ix: 0,
            align: HAlign::Center,
            ..Default::default()
        }],
        tabs: Vec::new(),
        fields: vec![
            TextField {
                ix: 0,
                formula: "PAGENAME()".into(),
                format: String::new(),
                cached: "Architecture".into(),
            },
            TextField {
                ix: 1,
                formula: "PAGENUMBER()".into(),
                format: String::new(),
                cached: "1".into(),
            },
            TextField {
                ix: 2,
                formula: "PAGECOUNT()".into(),
                format: String::new(),
                cached: "1".into(),
            },
        ],
        xform: None,
    };
    bg.add_shape(tb);

    if let Some(fg) = doc.pages.first_mut() {
        fg.back_page = Some(bg_id);
    }
    doc.pages.push(bg);

    // 3-tier swimlane pool on foreground page.
    let (pool_id, pool_ops) = create_cross_functional_flowchart_ops(
        &doc,
        0,
        "3-Tier Platform",
        &["Edge Tier", "Application Tier", "Data Tier"],
        &[],
        SwimlaneOrientation::Horizontal,
    )?;
    apply_ops(&mut doc, pool_ops);

    let lane_ids: Vec<ShapeId> = doc
        .pages
        .first()
        .and_then(|p| p.shape(pool_id))
        .map(|s| s.structure.members.clone())
        .unwrap_or_default();

    let lane_center_y = |d: &Diagram, idx: usize| -> f64 {
        lane_ids
            .get(idx)
            .and_then(|&lid| d.pages.first().and_then(|p| p.shape(lid)))
            .map_or(4.0, |l| l.xform.pin_y)
    };

    let y_edge = lane_center_y(&doc, 0);
    let y_app = lane_center_y(&doc, 1);
    let y_data = lane_center_y(&doc, 2);

    let edge_id = doc.alloc_id();
    let mut edge_box = styled_box(
        edge_id,
        2.3,
        y_edge - 0.42,
        1.9,
        0.84,
        "Edge Ingress",
        Color::rgb(0xDB, 0xEA, 0xFE),
        Color::rgb(0x25, 0x63, 0xEB),
        Color::rgb(0x1E, 0x3A, 0x8A),
    );
    edge_box.properties.push(ShapeProperty {
        name: "Load".into(),
        label: "Load %".into(),
        prop_type: PropType::Number,
        value: "78".into(),
        ..Default::default()
    });
    edge_box.properties.push(ShapeProperty {
        name: "Tier".into(),
        label: "Tier".into(),
        prop_type: PropType::String,
        value: "Edge".into(),
        ..Default::default()
    });

    let app_id = doc.alloc_id();
    let mut app_box = styled_box(
        app_id,
        4.9,
        y_app - 0.42,
        1.95,
        0.84,
        "Core API",
        Color::rgb(0xEC, 0xFD, 0xF5),
        Color::rgb(0x16, 0xA3, 0x4A),
        Color::rgb(0x14, 0x53, 0x2D),
    );
    app_box.properties.push(ShapeProperty {
        name: "Health".into(),
        label: "Health".into(),
        prop_type: PropType::String,
        value: "ok".into(),
        ..Default::default()
    });
    app_box.properties.push(ShapeProperty {
        name: "Load".into(),
        label: "Load %".into(),
        prop_type: PropType::Number,
        value: "64".into(),
        ..Default::default()
    });

    let worker_id = doc.alloc_id();
    let mut worker_box = styled_box(
        worker_id,
        7.55,
        y_app - 0.42,
        1.85,
        0.84,
        "Async Worker",
        Color::rgb(0xFE, 0xF3, 0xC7),
        Color::rgb(0xD9, 0x77, 0x06),
        Color::rgb(0x78, 0x35, 0x0F),
    );
    worker_box.properties.push(ShapeProperty {
        name: "Health".into(),
        label: "Health".into(),
        prop_type: PropType::String,
        value: "warn".into(),
        ..Default::default()
    });

    let db_id = doc.alloc_id();
    let mut db_box = styled_box(
        db_id,
        4.9,
        y_data - 0.42,
        1.95,
        0.84,
        "Primary Store",
        Color::rgb(0xF3, 0xE8, 0xFF),
        Color::rgb(0x7C, 0x3A, 0xED),
        Color::rgb(0x4C, 0x1D, 0x95),
    );
    db_box.properties.push(ShapeProperty {
        name: "Tier".into(),
        label: "Tier".into(),
        prop_type: PropType::String,
        value: "CAS".into(),
        ..Default::default()
    });
    db_box.properties.push(ShapeProperty {
        name: "Load".into(),
        label: "Load %".into(),
        prop_type: PropType::Number,
        value: "42".into(),
        ..Default::default()
    });

    if let Some(p) = doc.pages.first_mut() {
        p.add_shape(edge_box);
        p.add_shape(app_box);
        p.add_shape(worker_box);
        p.add_shape(db_box);
        if let Some(&l0) = lane_ids.first() {
            add_member_to_container(p, l0, edge_id);
        }
        if let Some(&l1) = lane_ids.get(1) {
            add_member_to_container(p, l1, app_id);
            add_member_to_container(p, l1, worker_id);
        }
        if let Some(&l2) = lane_ids.get(2) {
            add_member_to_container(p, l2, db_id);
        }
    }

    let edge_col = Color::rgb(0x33, 0x41, 0x55);
    add_glued_connector(&mut doc, 0, edge_id, app_id, "HTTPS", 0, 4, edge_col);
    add_glued_connector(&mut doc, 0, app_id, worker_id, "Queue", 0, 4, edge_col);
    add_glued_connector(&mut doc, 0, app_id, db_id, "SQL", 0, 4, edge_col);
    add_glued_connector(&mut doc, 0, worker_id, db_id, "Write", 0, 4, edge_col);

    // Attach DataBar, IconSet, and TextCallout Data Graphics.
    if let Ok(ops) = attach_data_bar_ops(
        &doc,
        0,
        edge_id,
        "Load",
        0.0,
        100.0,
        Color::rgb(0x25, 0x63, 0xEB),
    ) {
        apply_ops(&mut doc, ops);
    }
    if let Ok(ops) = attach_icon_set_ops(&doc, 0, app_id, "Health", vec![40.0, 80.0]) {
        apply_ops(&mut doc, ops);
    }
    if let Ok(ops) = attach_icon_set_ops(&doc, 0, worker_id, "Health", vec![40.0, 80.0]) {
        apply_ops(&mut doc, ops);
    }
    if let Ok(ops) = attach_text_callout_ops(&doc, 0, db_id, "Tier", "Store") {
        apply_ops(&mut doc, ops);
    }

    if let Some(p) = doc.pages.first_mut() {
        reroute_connected(p, &[edge_id, app_id, worker_id, db_id]);
    }
    recalc_page(&mut doc, 0);
    recalc_page(&mut doc, 1);

    Ok(doc)
}

// ── 2. Microservices Topology (`microservices`) ──────────────────────────────

fn build_microservices() -> Result<Diagram, String> {
    let mut doc = Diagram::new();
    doc.title = "Microservices Topology".into();
    if let Some(p) = doc.pages.first_mut() {
        p.name = "Microservices".into();
        p.width_in = 11.0;
        p.height_in = 8.5;
    }

    if let Some(preset) = find_builtin_theme("Nordic Slate") {
        let ops = apply_theme_ops(&doc, &preset);
        apply_ops(&mut doc, ops);
    }

    let make_node = |d: &mut Diagram,
                     label: &str,
                     fill: Color,
                     stroke: Color,
                     text: Color,
                     tier: &str,
                     x: f64,
                     y: f64|
     -> ShapeId {
        let id = d.alloc_id();
        let mut s = styled_box(id, x, y, 1.65, 0.82, label, fill, stroke, text);
        s.properties.push(ShapeProperty {
            name: "Tier".into(),
            label: "Tier".into(),
            prop_type: PropType::String,
            value: tier.into(),
            ..Default::default()
        });
        if let Some(p) = d.pages.first_mut() {
            p.add_shape(s);
        }
        id
    };

    let gw = make_node(
        &mut doc,
        "API Gateway",
        Color::rgb(0xDC, 0xFC, 0xE7),
        Color::rgb(0x15, 0x80, 0x3D),
        Color::rgb(0x14, 0x53, 0x2D),
        "Ingress",
        0.8,
        4.0,
    );
    let auth = make_node(
        &mut doc,
        "Auth",
        Color::rgb(0xDB, 0xEA, 0xFE),
        Color::rgb(0x25, 0x63, 0xEB),
        Color::rgb(0x1E, 0x3A, 0x8A),
        "Service",
        3.5,
        6.0,
    );
    let orders = make_node(
        &mut doc,
        "Orders",
        Color::rgb(0xDB, 0xEA, 0xFE),
        Color::rgb(0x25, 0x63, 0xEB),
        Color::rgb(0x1E, 0x3A, 0x8A),
        "Service",
        3.5,
        4.0,
    );
    let inventory = make_node(
        &mut doc,
        "Inventory",
        Color::rgb(0xDB, 0xEA, 0xFE),
        Color::rgb(0x25, 0x63, 0xEB),
        Color::rgb(0x1E, 0x3A, 0x8A),
        "Service",
        3.5,
        2.0,
    );
    let bus = make_node(
        &mut doc,
        "Event Bus",
        Color::rgb(0xFE, 0xF3, 0xC7),
        Color::rgb(0xD9, 0x77, 0x06),
        Color::rgb(0x78, 0x35, 0x0F),
        "Messaging",
        6.5,
        5.5,
    );
    let postgres = make_node(
        &mut doc,
        "Postgres",
        Color::rgb(0xF3, 0xE8, 0xFF),
        Color::rgb(0x7C, 0x3A, 0xED),
        Color::rgb(0x4C, 0x1D, 0x95),
        "Database",
        6.5,
        3.0,
    );
    let redis = make_node(
        &mut doc,
        "Redis",
        Color::rgb(0xFE, 0xE2, 0xE2),
        Color::rgb(0xDC, 0x26, 0x26),
        Color::rgb(0x7F, 0x1D, 0x1D),
        "Cache",
        6.5,
        6.8,
    );

    let edge_col = Color::rgb(0x33, 0x41, 0x55);
    add_glued_connector(&mut doc, 0, gw, auth, "JWT", 0, 4, edge_col);
    add_glued_connector(&mut doc, 0, gw, orders, "REST", 0, 4, edge_col);
    add_glued_connector(&mut doc, 0, gw, inventory, "gRPC", 0, 4, edge_col);
    add_glued_connector(&mut doc, 0, orders, bus, "Events", 0, 4, edge_col);
    add_glued_connector(&mut doc, 0, inventory, bus, "Stock", 0, 4, edge_col);
    add_glued_connector(&mut doc, 0, orders, postgres, "SQL", 0, 4, edge_col);
    add_glued_connector(&mut doc, 0, inventory, postgres, "SQL", 0, 4, edge_col);
    add_glued_connector(&mut doc, 0, auth, redis, "Session", 0, 4, edge_col);

    let layout_ops = auto_layout_ops(
        &doc,
        0,
        LayoutAlgorithm::Hierarchical(LayoutDir::LeftToRight),
        LayoutOptions {
            h_gap_in: 0.9,
            v_gap_in: 0.7,
            margin_in: 0.75,
            route_connectors: true,
        },
    )
    .map_err(|e| e.to_string())?;
    apply_ops(&mut doc, layout_ops);

    Ok(doc)
}

// ── 3. Cross-Functional Process (`cross-functional-bpmn`) ────────────────────

fn build_cross_functional_bpmn() -> Result<Diagram, String> {
    let mut doc = Diagram::new();
    doc.title = "Cross-Functional Process".into();
    if let Some(p) = doc.pages.first_mut() {
        p.name = "Process".into();
        p.width_in = 11.0;
        p.height_in = 8.5;
    }

    let (pool_id, pool_ops) = create_cross_functional_flowchart_ops(
        &doc,
        0,
        "Change Delivery",
        &["Customer", "Engineering", "Ops"],
        &["Intake", "Build", "Release"],
        SwimlaneOrientation::Horizontal,
    )?;
    apply_ops(&mut doc, pool_ops);

    let lane_ids: Vec<ShapeId> = doc
        .pages
        .first()
        .and_then(|p| p.shape(pool_id))
        .map(|s| s.structure.members.clone())
        .unwrap_or_default();

    let lane_y = |d: &Diagram, idx: usize| -> f64 {
        lane_ids
            .get(idx)
            .and_then(|&lid| d.pages.first().and_then(|p| p.shape(lid)))
            .map_or(4.0, |l| l.xform.pin_y)
    };

    let y_cust = lane_y(&doc, 0);
    let y_eng = lane_y(&doc, 1);
    let y_ops = lane_y(&doc, 2);

    let m_start = find_master("BPMN & Swimlanes", "Start Event")
        .ok_or_else(|| "missing BPMN Start Event master".to_string())?;
    let m_task = find_master("BPMN & Swimlanes", "Task")
        .ok_or_else(|| "missing BPMN Task master".to_string())?;
    let m_gw = find_master("BPMN & Swimlanes", "Exclusive Gateway")
        .ok_or_else(|| "missing BPMN Exclusive Gateway master".to_string())?;
    let m_end = find_master("BPMN & Swimlanes", "End Event")
        .ok_or_else(|| "missing BPMN End Event master".to_string())?;

    let start_id = instantiate_master(&mut doc, 0, &m_start, 2.0, y_cust)
        .ok_or_else(|| "failed to instantiate Start Event".to_string())?;
    let submit_id = instantiate_master(&mut doc, 0, &m_task, 3.6, y_cust)
        .ok_or_else(|| "failed to instantiate Submit task".to_string())?;
    let build_id = instantiate_master(&mut doc, 0, &m_task, 3.6, y_eng)
        .ok_or_else(|| "failed to instantiate Build task".to_string())?;
    let gw_id = instantiate_master(&mut doc, 0, &m_gw, 5.7, y_eng)
        .ok_or_else(|| "failed to instantiate Gateway".to_string())?;
    let deploy_id = instantiate_master(&mut doc, 0, &m_task, 7.1, y_ops)
        .ok_or_else(|| "failed to instantiate Deploy task".to_string())?;
    let end_id = instantiate_master(&mut doc, 0, &m_end, 8.6, y_ops)
        .ok_or_else(|| "failed to instantiate End Event".to_string())?;

    if let Some(p) = doc.pages.first_mut() {
        if let Some(s) = p.shape_mut(submit_id) {
            s.text = ShapeText::plain("Submit Request");
        }
        if let Some(s) = p.shape_mut(build_id) {
            s.text = ShapeText::plain("Implement & Test");
        }
        if let Some(s) = p.shape_mut(deploy_id) {
            s.text = ShapeText::plain("Deploy & Monitor");
        }
        if let Some(&l0) = lane_ids.first() {
            add_member_to_container(p, l0, start_id);
            add_member_to_container(p, l0, submit_id);
        }
        if let Some(&l1) = lane_ids.get(1) {
            add_member_to_container(p, l1, build_id);
            add_member_to_container(p, l1, gw_id);
        }
        if let Some(&l2) = lane_ids.get(2) {
            add_member_to_container(p, l2, deploy_id);
            add_member_to_container(p, l2, end_id);
        }
    }

    let col = Color::rgb(0x33, 0x41, 0x55);
    add_glued_connector(&mut doc, 0, start_id, submit_id, "", 0, 4, col);
    add_glued_connector(&mut doc, 0, submit_id, build_id, "", 0, 4, col);
    add_glued_connector(&mut doc, 0, build_id, gw_id, "", 0, 4, col);
    add_glued_connector(&mut doc, 0, gw_id, deploy_id, "Approved", 0, 4, col);
    add_glued_connector(&mut doc, 0, deploy_id, end_id, "", 0, 4, col);

    if let Some(p) = doc.pages.first_mut() {
        reroute_connected(p, &[start_id, submit_id, build_id, gw_id, deploy_id, end_id]);
    }
    Ok(doc)
}

// ── 4. Engineering Org Chart (`org-chart`) ───────────────────────────────────

fn build_org_chart() -> Result<Diagram, String> {
    let mut doc = Diagram::new();
    doc.title = "Engineering Org Chart".into();
    if let Some(p) = doc.pages.first_mut() {
        p.name = "Org Chart".into();
        p.width_in = 11.0;
        p.height_in = 8.5;
    }

    let vp_id = doc.alloc_id();
    let vp = build_org_person_shape(
        vp_id,
        4.55,
        6.8,
        1.9,
        0.9,
        "Elena Rostova",
        "VP of Engineering",
        true,
    );
    if let Some(p) = doc.pages.first_mut() {
        p.add_shape(vp);
    }

    let (dir_plat, ops) =
        add_org_subordinate_ops(&doc, 0, vp_id, "Marcus Chen", "Director, Platform")?;
    apply_ops(&mut doc, ops);
    let (dir_prod, ops) =
        add_org_subordinate_ops(&doc, 0, vp_id, "Priya Nair", "Director, Product")?;
    apply_ops(&mut doc, ops);

    let (lead_core, ops) =
        add_org_subordinate_ops(&doc, 0, dir_plat, "David Kim", "Staff Tech Lead")?;
    apply_ops(&mut doc, ops);
    let (lead_ui, ops) =
        add_org_subordinate_ops(&doc, 0, dir_prod, "Sofia Alvarez", "Frontend Lead")?;
    apply_ops(&mut doc, ops);

    let (_ic1, ops) =
        add_org_subordinate_ops(&doc, 0, lead_core, "Alex Rivera", "Systems Engineer")?;
    apply_ops(&mut doc, ops);
    let (_ic2, ops) =
        add_org_subordinate_ops(&doc, 0, lead_core, "Jordan Lee", "Kernel Engineer")?;
    apply_ops(&mut doc, ops);
    let (_ic3, ops) = add_org_subordinate_ops(&doc, 0, lead_ui, "Maya Patel", "UI Engineer")?;
    apply_ops(&mut doc, ops);

    Ok(doc)
}

// ── 5. Database ER Schema (`er-schema`) ──────────────────────────────────────

fn build_er_schema() -> Result<Diagram, String> {
    let mut doc = Diagram::new();
    doc.title = "Database ER Schema".into();
    if let Some(p) = doc.pages.first_mut() {
        p.name = "ER Schema".into();
        p.width_in = 11.0;
        p.height_in = 8.5;
    }

    let table_master = find_master("Entity-Relationship", "Table / Columns")
        .ok_or_else(|| "missing ER Table / Columns master".to_string())?;

    let add_table = |d: &mut Diagram,
                     name: &str,
                     body: &str,
                     px: f64,
                     py: f64|
     -> Result<ShapeId, String> {
        let sid = instantiate_master(d, 0, &table_master, px, py)
            .ok_or_else(|| format!("failed to instantiate table {name}"))?;
        if let Some(p) = d.pages.first_mut() {
            if let Some(s) = p.shape_mut(sid) {
                s.name = name.to_string();
                s.xform.width = 2.15;
                s.xform.height = 1.65;
                s.xform.loc_pin_x = 1.075;
                s.xform.loc_pin_y = 0.825;
                s.text = ShapeText {
                    runs: vec![TextRun {
                        text: body.to_string(),
                        char_ix: 0,
                        para_ix: 0,
                        field_ix: None,
                    }],
                    char_styles: vec![CharStyle {
                        ix: 0,
                        font: "IBM Plex Mono".into(),
                        size_pt: 8.5,
                        color: Color::rgb(0x0F, 0x17, 0x2A),
                        ..Default::default()
                    }],
                    para_styles: vec![ParaStyle {
                        ix: 0,
                        align: HAlign::Left,
                        line_spacing: 1.25,
                        ..Default::default()
                    }],
                    ..Default::default()
                };
                for prop in &mut s.properties {
                    if prop.name == "TableName" {
                        prop.value = name.to_string();
                    }
                }
            }
        }
        Ok(sid)
    };

    let users = add_table(
        &mut doc,
        "Users",
        "Users\nPK  id\n    email\n    full_name",
        2.1,
        5.8,
    )?;
    let orders = add_table(
        &mut doc,
        "Orders",
        "Orders\nPK  id\nFK  user_id\n    status\n    total_cents",
        5.6,
        5.8,
    )?;
    let line_items = add_table(
        &mut doc,
        "LineItems",
        "LineItems\nPK  id\nFK  order_id\nFK  product_id\n    qty",
        5.6,
        2.6,
    )?;
    let products = add_table(
        &mut doc,
        "Products",
        "Products\nPK  id\n    sku\n    title\n    price_cents",
        9.0,
        2.6,
    )?;

    let er_col = Color::rgb(0x1E, 0x29, 0x3B);
    // Visio ERD arrowhead styles: 25 = One and Only One (||), 27 = One or Many (|<), 29 = Zero or Many (0<).
    add_glued_connector(&mut doc, 0, users, orders, "places", 25, 29, er_col);
    add_glued_connector(&mut doc, 0, orders, line_items, "contains", 25, 27, er_col);
    add_glued_connector(&mut doc, 0, products, line_items, "referenced by", 25, 29, er_col);

    if let Some(p) = doc.pages.first_mut() {
        reroute_connected(p, &[users, orders, line_items, products]);
    }
    Ok(doc)
}

// ── 6. Office Floor Plan (`office-floor-plan`) ───────────────────────────────

fn build_office_floor_plan() -> Result<Diagram, String> {
    let mut doc = Diagram::new();
    doc.title = "Office Floor Plan".into();
    if let Some(p) = doc.pages.first_mut() {
        p.name = "Floor Plan".into();
        p.width_in = 11.0;
        p.height_in = 8.5;
        // 1/4" = 1'-0" architectural scale (1 page inch = 48 real inches = 4 feet).
        p.unit = Unit::Ft;
        p.page_scale = 1.0;
        p.drawing_scale = 48.0;
    }

    let m_wall = find_master("Floor Plan & Architecture", "Wall Segment")
        .ok_or_else(|| "missing Wall Segment master".to_string())?;
    let m_door = find_master("Floor Plan & Architecture", "Single Door Swing")
        .ok_or_else(|| "missing Single Door Swing master".to_string())?;
    let m_window = find_master("Floor Plan & Architecture", "Window")
        .ok_or_else(|| "missing Window master".to_string())?;
    let m_desk = find_master("Floor Plan & Architecture", "Office Desk")
        .ok_or_else(|| "missing Office Desk master".to_string())?;
    let m_conf = find_master("Floor Plan & Architecture", "Conference Table")
        .ok_or_else(|| "missing Conference Table master".to_string())?;
    let m_chair = find_master("Floor Plan & Architecture", "Chair")
        .ok_or_else(|| "missing Chair master".to_string())?;

    let place_wall = |d: &mut Diagram, cx: f64, cy: f64, len: f64, angle: f64| -> Result<(), String> {
        let sid = instantiate_master(d, 0, &m_wall, cx, cy)
            .ok_or_else(|| "failed to place wall".to_string())?;
        if let Some(p) = d.pages.first_mut() {
            if let Some(s) = p.shape_mut(sid) {
                s.xform.width = len;
                s.xform.loc_pin_x = len * 0.5;
                s.xform.angle = angle;
            }
        }
        Ok(())
    };

    // Exterior shell: x in [1.8 .. 8.8] (7.0 in = 28' 0"), y in [1.6 .. 6.6] (5.0 in = 20' 0").
    place_wall(&mut doc, 5.3, 6.6, 7.0, 0.0)?; // North wall
    place_wall(&mut doc, 5.3, 1.6, 7.0, 0.0)?; // South wall
    place_wall(&mut doc, 1.8, 4.1, 5.0, FRAC_PI_2)?; // West wall
    place_wall(&mut doc, 8.8, 4.1, 5.0, FRAC_PI_2)?; // East wall
    // Interior partition dividing workspace & conference room at x = 5.6.
    place_wall(&mut doc, 5.6, 4.7, 3.6, FRAC_PI_2)?;

    // Windows along north wall + doors at main entrance & conference room.
    let _ = instantiate_master(&mut doc, 0, &m_window, 3.4, 6.6);
    let _ = instantiate_master(&mut doc, 0, &m_window, 7.2, 6.6);
    let _ = instantiate_master(&mut doc, 0, &m_door, 2.5, 2.05);
    let _ = instantiate_master(&mut doc, 0, &m_door, 5.6, 2.45);

    // 4 office workstations in open studio.
    for &(dx, dy) in &[(3.0, 5.4), (4.6, 5.4), (3.0, 3.8), (4.6, 3.8)] {
        let _ = instantiate_master(&mut doc, 0, &m_desk, dx, dy);
        let _ = instantiate_master(&mut doc, 0, &m_chair, dx, dy - 0.65);
    }

    // Conference table + chairs in meeting room.
    let _ = instantiate_master(&mut doc, 0, &m_conf, 7.2, 4.5);
    for &(cx, cy) in &[(6.5, 5.35), (7.9, 5.35), (6.5, 3.65), (7.9, 3.65)] {
        let _ = instantiate_master(&mut doc, 0, &m_chair, cx, cy);
    }

    // Live architectural Dimension Lines (feet-inches via Page::drawing_scale = 48).
    let (_dim_w, ops_w) = create_dimension_line_ops(
        &doc,
        0,
        (1.8, 6.6),
        (8.8, 6.6),
        0.55,
        DimensionKind::Horizontal,
        DimensionUnit::FeetInches,
    )?;
    apply_ops(&mut doc, ops_w);

    let (_dim_h, ops_h) = create_dimension_line_ops(
        &doc,
        0,
        (1.8, 1.6),
        (1.8, 6.6),
        -0.55,
        DimensionKind::Vertical,
        DimensionUnit::FeetInches,
    )?;
    apply_ops(&mut doc, ops_h);

    recalc_page(&mut doc, 0);
    Ok(doc)
}

// ── 7. Product Mind Map (`product-mind-map`) ─────────────────────────────────

fn build_product_mind_map() -> Result<Diagram, String> {
    let mut doc = Diagram::new();
    doc.title = "Product Mind Map".into();
    if let Some(p) = doc.pages.first_mut() {
        p.name = "Mind Map".into();
        p.width_in = 11.0;
        p.height_in = 8.5;
    }
    if let Some(preset) = find_builtin_theme("Atrium Classic") {
        let ops = apply_theme_ops(&doc, &preset);
        apply_ops(&mut doc, ops);
    }

    let base_ops = create_mind_map_ops(&doc, 0, "Product Roadmap")?;
    apply_ops(&mut doc, base_ops);

    // Collect the 4 primary branch IDs by label and expand each with 2 realistic sub-topics.
    let branch_ids: Vec<(String, ShapeId)> = doc.pages[0]
        .shapes
        .iter()
        .filter(|s| {
            s.cells
                .get(CELL_MINDMAP_ROLE)
                .and_then(|c| c.val.as_str())
                == Some("branch")
        })
        .map(|s| (s.text.plain_string(), s.id))
        .collect();

    for (label, bid) in branch_ids {
        let children: &[&str] = match label.as_str() {
            "Strategy" => &["Market Fit", "Pricing Tiers"],
            "Execution" => &["Core Engine", "Mobile Client"],
            "Research" => &["User Interviews", "Benchmarks"],
            "Metrics" => &["Activation Rate", "Retention KPI"],
            _ => &["Detail A", "Detail B"],
        };
        for &child_label in children {
            let (_cid, ops) = add_mind_map_child_ops(&doc, 0, bid, child_label)?;
            apply_ops(&mut doc, ops);
        }
    }

    recalc_page(&mut doc, 0);
    Ok(doc)
}

// ── 8. Project Timeline (`project-timeline`) ─────────────────────────────────

fn build_project_timeline() -> Result<Diagram, String> {
    let mut doc = Diagram::new();
    doc.title = "Project Timeline".into();
    if let Some(p) = doc.pages.first_mut() {
        p.name = "Roadmap".into();
        p.width_in = 11.0;
        p.height_in = 8.5;
    }
    if let Some(preset) = find_builtin_theme("Atrium Classic") {
        let ops = apply_theme_ops(&doc, &preset);
        apply_ops(&mut doc, ops);
    }

    let milestones = [
        ("Jan 15", "Discovery & Spec"),
        ("Mar 01", "Alpha Prototype"),
        ("May 20", "Beta Readiness"),
        ("Aug 10", "Security Audit"),
        ("Oct 15", "GA Release"),
    ];
    let (_bar_id, ops) = create_timeline_ops(&doc, 0, "Q1-Q4 Release Roadmap", &milestones)?;
    apply_ops(&mut doc, ops);

    recalc_page(&mut doc, 0);
    Ok(doc)
}

fn rounded_rect_rows(rx: f64, ry: f64) -> Vec<GeomRow> {
    let k = 0.552_284_749_830_793_6;
    let kx = rx * k;
    let ky = ry * k;
    vec![
        GeomRow::RelMoveTo { x: rx, y: 0.0 },
        GeomRow::RelLineTo { x: 1.0 - rx, y: 0.0 },
        GeomRow::RelCubBezTo {
            x: 1.0,
            y: ry,
            a: 1.0 - rx + kx,
            b: 0.0,
            c: 1.0,
            d: ry - ky,
        },
        GeomRow::RelLineTo { x: 1.0, y: 1.0 - ry },
        GeomRow::RelCubBezTo {
            x: 1.0 - rx,
            y: 1.0,
            a: 1.0,
            b: 1.0 - ry + ky,
            c: 1.0 - rx + kx,
            d: 1.0,
        },
        GeomRow::RelLineTo { x: rx, y: 1.0 },
        GeomRow::RelCubBezTo {
            x: 0.0,
            y: 1.0 - ry,
            a: rx - kx,
            b: 1.0,
            c: 0.0,
            d: 1.0 - ry + ky,
        },
        GeomRow::RelLineTo { x: 0.0, y: ry },
        GeomRow::RelCubBezTo {
            x: rx,
            y: 0.0,
            a: 0.0,
            b: ry - ky,
            c: rx - kx,
            d: 0.0,
        },
    ]
}
