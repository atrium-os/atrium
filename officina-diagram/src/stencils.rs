//! Built-in clean-room stencils and master instantiation
//! (`docs/spec/officina-diagram.md` §5.5, D2).
//!
//! Ships 9 clean-room MIT/Apache-2.0 stencil packs:
//! 1. `Basic Shapes`
//! 2. `Flowchart`
//! 3. `UML`
//! 4. `Network & Cloud`
//! 5. `Org Chart`
//! 6. `Entity-Relationship`
//! 7. `BPMN & Swimlanes`
//! 8. `Floor Plan & Architecture`
//! 9. `UI Wireframe & Mobile`

use std::collections::HashSet;
use std::f64::consts::TAU;

use crate::containers::CELL_STRUCTURE_TYPE;
use crate::dimension::{build_dimension_master_shape, sync_dimension_geometry, CELL_DIM_KIND, CELL_DIM_OFFSET};
use crate::model::{
    default_box_ports, Cell, Color, ConnectionPoint, ControlHandle, DashPattern, Diagram, Fill,
    GeomRow, GeomSection, HatchPattern, Line1D, LineCap, LineJoin, Master, MasterType, PropType,
    Shape, ShapeId, ShapeProperty, ShapeStyle, ShapeText, Stencil, Stroke, Structure,
    StructureKind, Theme, MAX_GROUP_DEPTH,
};

/// Canonical names of the 9 built-in stencil packs.
pub const BUILTIN_STENCIL_NAMES: [&str; 9] = [
    "Basic Shapes",
    "Flowchart",
    "UML",
    "Network & Cloud",
    "Org Chart",
    "Entity-Relationship",
    "BPMN & Swimlanes",
    "Floor Plan & Architecture",
    "UI Wireframe & Mobile",
];

/// Returns all 9 clean-room built-in stencil packs shipped with Officina Diagram.
pub fn builtin_stencils() -> Vec<Stencil> {
    vec![
        basic_shapes_stencil(),
        flowchart_stencil(),
        uml_stencil(),
        network_cloud_stencil(),
        org_chart_stencil(),
        er_stencil(),
        bpmn_swimlanes_stencil(),
        floor_plan_stencil(),
        ui_wireframe_stencil(),
    ]
}

/// Returns a single built-in stencil pack by case-insensitive name.
pub fn find_builtin_stencil(name: &str) -> Option<Stencil> {
    let needle = name.trim();
    builtin_stencils()
        .into_iter()
        .find(|s| s.name.eq_ignore_ascii_case(needle))
}

// ── Shared geometry & master builders ────────────────────────────────────────

struct MasterSpec<'a> {
    id: u32,
    pack: &'a str,
    name: &'a str,
    prompt: &'a str,
    w: f64,
    h: f64,
    fill: Fill,
    stroke: Stroke,
    geoms: Vec<GeomSection>,
    label: &'a str,
}

fn build_master(spec: MasterSpec<'_>) -> Master {
    let mut s = Shape::new_rect(1, 0.0, 0.0, spec.w, spec.h);
    s.name = spec.name.into();
    s.geoms = spec.geoms;
    s.style = ShapeStyle {
        fill: Some(spec.fill),
        stroke: Some(spec.stroke),
        ..Default::default()
    };
    if !spec.label.is_empty() {
        s.text = ShapeText::plain(spec.label);
    }
    s.connection_points = default_box_ports(spec.w, spec.h);
    Master {
        id: spec.id,
        name: spec.name.into(),
        prompt: spec.prompt.into(),
        unique_id: format!("officina:builtin:{}:{}", spec.pack, spec.name),
        master_type: MasterType::Normal,
        shapes: vec![s],
        root_shapes: vec![1],
        icon_png: None,
    }
}

fn closed_sec(ix: u32, rows: Vec<GeomRow>) -> GeomSection {
    GeomSection { ix, rows, ..Default::default() }
}

fn detail_sec(ix: u32, rows: Vec<GeomRow>) -> GeomSection {
    GeomSection { ix, no_fill: true, rows, ..Default::default() }
}

fn rel_poly(pts: &[(f64, f64)]) -> Vec<GeomRow> {
    let mut rows = Vec::with_capacity(pts.len() + 1);
    if let Some(&(x0, y0)) = pts.first() {
        rows.push(GeomRow::RelMoveTo { x: x0, y: y0 });
        for &(x, y) in &pts[1..] {
            rows.push(GeomRow::RelLineTo { x, y });
        }
        rows.push(GeomRow::RelLineTo { x: x0, y: y0 });
    }
    rows
}

fn rel_rect(x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<GeomRow> {
    rel_poly(&[(x0, y0), (x1, y0), (x1, y1), (x0, y1)])
}

fn regular_polygon_rows(sides: usize, phase_rad: f64) -> Vec<GeomRow> {
    let mut pts = Vec::with_capacity(sides);
    for i in 0..sides {
        let a = phase_rad + (i as f64) * TAU / (sides as f64);
        pts.push((0.5 + 0.5 * a.cos(), 0.5 + 0.5 * a.sin()));
    }
    rel_poly(&pts)
}

fn star_rows(points: usize, inner_ratio: f64) -> Vec<GeomRow> {
    let total = points * 2;
    let mut pts = Vec::with_capacity(total);
    let start = std::f64::consts::FRAC_PI_2;
    for i in 0..total {
        let a = start + (i as f64) * TAU / (total as f64);
        let r = if i % 2 == 0 { 0.5 } else { 0.5 * inner_ratio };
        pts.push((0.5 + r * a.cos(), 0.5 + r * a.sin()));
    }
    rel_poly(&pts)
}

fn rounded_rect_rows(rx: f64, ry: f64) -> Vec<GeomRow> {
    let k = 0.552_284_749_830_793_6;
    let kx = rx * k;
    let ky = ry * k;
    vec![
        GeomRow::RelMoveTo { x: rx, y: 0.0 },
        GeomRow::RelLineTo { x: 1.0 - rx, y: 0.0 },
        GeomRow::RelCubBezTo { x: 1.0, y: ry, a: 1.0 - rx + kx, b: 0.0, c: 1.0, d: ry - ky },
        GeomRow::RelLineTo { x: 1.0, y: 1.0 - ry },
        GeomRow::RelCubBezTo { x: 1.0 - rx, y: 1.0, a: 1.0, b: 1.0 - ry + ky, c: 1.0 - rx + kx, d: 1.0 },
        GeomRow::RelLineTo { x: rx, y: 1.0 },
        GeomRow::RelCubBezTo { x: 0.0, y: 1.0 - ry, a: rx - kx, b: 1.0, c: 0.0, d: 1.0 - ry + ky },
        GeomRow::RelLineTo { x: 0.0, y: ry },
        GeomRow::RelCubBezTo { x: rx, y: 0.0, a: 0.0, b: ry - ky, c: rx - kx, d: 0.0 },
    ]
}

fn cylinder_geoms(w: f64, h: f64) -> Vec<GeomSection> {
    let ry = 0.14;
    let k = 0.552_284_749_830_793_6;
    let body = vec![
        GeomRow::RelMoveTo { x: 0.0, y: 1.0 - ry },
        GeomRow::RelCubBezTo {
            x: 0.5,
            y: 1.0,
            a: 0.0,
            b: 1.0 - ry + ry * k,
            c: 0.5 - 0.5 * k,
            d: 1.0,
        },
        GeomRow::RelCubBezTo {
            x: 1.0,
            y: 1.0 - ry,
            a: 0.5 + 0.5 * k,
            b: 1.0,
            c: 1.0,
            d: 1.0 - ry + ry * k,
        },
        GeomRow::RelLineTo { x: 1.0, y: ry },
        GeomRow::RelCubBezTo {
            x: 0.5,
            y: 0.0,
            a: 1.0,
            b: ry - ry * k,
            c: 0.5 + 0.5 * k,
            d: 0.0,
        },
        GeomRow::RelCubBezTo {
            x: 0.0,
            y: ry,
            a: 0.5 - 0.5 * k,
            b: 0.0,
            c: 0.0,
            d: ry - ry * k,
        },
        GeomRow::RelLineTo { x: 0.0, y: 1.0 - ry },
    ];
    let top_rim = vec![
        GeomRow::RelMoveTo { x: 0.0, y: 1.0 - ry },
        GeomRow::RelCubBezTo {
            x: 0.5,
            y: 1.0 - 2.0 * ry,
            a: 0.0,
            b: 1.0 - ry - ry * k,
            c: 0.5 - 0.5 * k,
            d: 1.0 - 2.0 * ry,
        },
        GeomRow::RelCubBezTo {
            x: 1.0,
            y: 1.0 - ry,
            a: 0.5 + 0.5 * k,
            b: 1.0 - 2.0 * ry,
            c: 1.0,
            d: 1.0 - ry - ry * k,
        },
    ];
    let _ = (w, h);
    vec![closed_sec(0, body), detail_sec(1, top_rim)]
}

fn dog_ear_geoms(fold: f64) -> Vec<GeomSection> {
    let body = rel_poly(&[
        (0.0, 0.0),
        (1.0, 0.0),
        (1.0, 1.0 - fold),
        (1.0 - fold, 1.0),
        (0.0, 1.0),
    ]);
    let crease = vec![
        GeomRow::RelMoveTo { x: 1.0 - fold, y: 1.0 },
        GeomRow::RelLineTo { x: 1.0 - fold, y: 1.0 - fold },
        GeomRow::RelLineTo { x: 1.0, y: 1.0 - fold },
    ];
    vec![closed_sec(0, body), detail_sec(1, crease)]
}

fn fill_rgb(r: u8, g: u8, b: u8) -> Fill {
    Fill::Solid(Color::rgb(r, g, b))
}

fn stroke_rgb(r: u8, g: u8, b: u8, width_pt: f64) -> Stroke {
    Stroke {
        color: Some(Color::rgb(r, g, b)),
        width_pt,
        ..Default::default()
    }
}

// ── Pack 1: Basic Shapes (12 masters) ────────────────────────────────────────

fn basic_shapes_stencil() -> Stencil {
    let f = || fill_rgb(0xE8, 0xF0, 0xFE);
    let st = || stroke_rgb(0x1A, 0x73, 0xE8, 1.0);
    let pack = "basic";

    // Callout master with `StructureKind::Callout` and a tail control handle.
    let mut callout = build_master(MasterSpec {
        id: 10,
        pack,
        name: "Callout",
        prompt: "Anchored annotation callout",
        w: 1.6,
        h: 0.85,
        fill: fill_rgb(0xFF, 0xFB, 0xEB),
        stroke: stroke_rgb(0xD9, 0x77, 0x06, 1.0),
        geoms: vec![
            closed_sec(0, rounded_rect_rows(0.08, 0.14)),
            detail_sec(1, vec![GeomRow::MoveTo { x: 0.4, y: 0.0 }, GeomRow::LineTo { x: -0.2, y: -0.35 }]),
        ],
        label: "Note",
    });
    if let Some(s) = callout.shapes.first_mut() {
        s.structure = Structure {
            kind: StructureKind::Callout { target: None },
            ..Default::default()
        };
        s.cells.insert(CELL_STRUCTURE_TYPE.into(), Cell::str("Callout"));
        s.controls.push(ControlHandle {
            name: "CalloutTail".into(),
            x: -0.2,
            y: -0.35,
            x_dyn: -0.2,
            y_dyn: -0.35,
            prompt: "Anchor point on target shape".into(),
        });
    }

    // Text Box master (no fill, no stroke).
    let text_box = build_master(MasterSpec {
        id: 11,
        pack,
        name: "Text Box",
        prompt: "Borderless text block",
        w: 1.8,
        h: 0.5,
        fill: Fill::None,
        stroke: Stroke::none(),
        geoms: vec![GeomSection {
            ix: 0,
            no_fill: true,
            no_line: true,
            rows: GeomSection::unit_rect().rows,
            ..Default::default()
        }],
        label: "Text",
    });

    // Dynamic Connector master (1D shape).
    let mut conn_shape = Shape::new_connector(1, 0.0, 0.0, 1.5, 0.0);
    conn_shape.name = "Connector".into();
    conn_shape.line_1d = Some(Line1D {
        begin_x: 0.0,
        begin_y: 0.0,
        end_x: 1.5,
        end_y: 0.0,
        obj_type: 2,
        route_style: 1,
        route_ext: 1,
        ..Default::default()
    });
    conn_shape.style.stroke = Some(Stroke {
        color: Some(Color::rgb(0x37, 0x41, 0x51)),
        width_pt: 1.25,
        end_arrow: 4,
        ..Default::default()
    });
    let connector = Master {
        id: 12,
        name: "Connector".into(),
        prompt: "Dynamic orthogonal connector".into(),
        unique_id: format!("officina:builtin:{pack}:Connector"),
        master_type: MasterType::Normal,
        shapes: vec![conn_shape],
        root_shapes: vec![1],
        icon_png: None,
    };

    Stencil {
        name: "Basic Shapes".into(),
        theme: Theme::default(),
        masters: vec![
            build_master(MasterSpec {
                id: 1,
                pack,
                name: "Rectangle",
                prompt: "Standard rectangle",
                w: 1.5,
                h: 1.0,
                fill: f(),
                stroke: st(),
                geoms: vec![GeomSection::unit_rect()],
                label: "",
            }),
            build_master(MasterSpec {
                id: 2,
                pack,
                name: "Rounded Rectangle",
                prompt: "Rectangle with rounded corners",
                w: 1.5,
                h: 1.0,
                fill: f(),
                stroke: st(),
                geoms: vec![closed_sec(0, rounded_rect_rows(0.12, 0.18))],
                label: "",
            }),
            build_master(MasterSpec {
                id: 3,
                pack,
                name: "Circle / Ellipse",
                prompt: "Circle or ellipse",
                w: 1.25,
                h: 1.25,
                fill: f(),
                stroke: st(),
                geoms: vec![GeomSection::unit_ellipse(1.25, 1.25)],
                label: "",
            }),
            build_master(MasterSpec {
                id: 4,
                pack,
                name: "Diamond",
                prompt: "Four-sided diamond",
                w: 1.4,
                h: 1.0,
                fill: f(),
                stroke: st(),
                geoms: vec![closed_sec(0, rel_poly(&[(0.5, 0.0), (1.0, 0.5), (0.5, 1.0), (0.0, 0.5)]))],
                label: "",
            }),
            build_master(MasterSpec {
                id: 5,
                pack,
                name: "Triangle",
                prompt: "Isosceles triangle",
                w: 1.3,
                h: 1.1,
                fill: f(),
                stroke: st(),
                geoms: vec![closed_sec(0, rel_poly(&[(0.0, 0.0), (1.0, 0.0), (0.5, 1.0)]))],
                label: "",
            }),
            build_master(MasterSpec {
                id: 6,
                pack,
                name: "Pentagon",
                prompt: "Regular five-sided pentagon",
                w: 1.3,
                h: 1.25,
                fill: f(),
                stroke: st(),
                geoms: vec![closed_sec(0, regular_polygon_rows(5, std::f64::consts::FRAC_PI_2))],
                label: "",
            }),
            build_master(MasterSpec {
                id: 7,
                pack,
                name: "Hexagon",
                prompt: "Regular six-sided hexagon",
                w: 1.4,
                h: 1.2,
                fill: f(),
                stroke: st(),
                geoms: vec![closed_sec(0, regular_polygon_rows(6, 0.0))],
                label: "",
            }),
            build_master(MasterSpec {
                id: 8,
                pack,
                name: "Star",
                prompt: "Five-point star",
                w: 1.3,
                h: 1.3,
                fill: fill_rgb(0xFE, 0xF3, 0xC7),
                stroke: stroke_rgb(0xD9, 0x77, 0x06, 1.0),
                geoms: vec![closed_sec(0, star_rows(5, 0.382))],
                label: "",
            }),
            build_master(MasterSpec {
                id: 9,
                pack,
                name: "Cylinder",
                prompt: "3D cylinder / storage drum",
                w: 1.1,
                h: 1.35,
                fill: f(),
                stroke: st(),
                geoms: cylinder_geoms(1.1, 1.35),
                label: "",
            }),
            callout,
            text_box,
            connector,
        ],
        media: Vec::new(),
    }
}

// ── Pack 2: Flowchart (12 masters) ───────────────────────────────────────────

fn flowchart_stencil() -> Stencil {
    let pack = "flowchart";
    let proc_f = || fill_rgb(0xDB, 0xEA, 0xFE);
    let proc_s = || stroke_rgb(0x25, 0x63, 0xEB, 1.0);

    // Wavy document bottom.
    let doc_rows = vec![
        GeomRow::RelMoveTo { x: 0.0, y: 0.14 },
        GeomRow::RelCubBezTo { x: 0.5, y: 0.14, a: 0.18, b: 0.0, c: 0.34, d: 0.0 },
        GeomRow::RelCubBezTo { x: 1.0, y: 0.18, a: 0.66, b: 0.28, c: 0.84, d: 0.28 },
        GeomRow::RelLineTo { x: 1.0, y: 1.0 },
        GeomRow::RelLineTo { x: 0.0, y: 1.0 },
        GeomRow::RelLineTo { x: 0.0, y: 0.14 },
    ];

    // Multi-document (front sheet + back offsets).
    let multi_back = vec![
        GeomRow::RelMoveTo { x: 0.08, y: 0.92 },
        GeomRow::RelLineTo { x: 0.08, y: 1.0 },
        GeomRow::RelLineTo { x: 1.0, y: 1.0 },
        GeomRow::RelLineTo { x: 1.0, y: 0.26 },
        GeomRow::RelLineTo { x: 0.92, y: 0.26 },
    ];
    let multi_front = vec![
        GeomRow::RelMoveTo { x: 0.0, y: 0.12 },
        GeomRow::RelCubBezTo { x: 0.46, y: 0.12, a: 0.16, b: 0.0, c: 0.30, d: 0.0 },
        GeomRow::RelCubBezTo { x: 0.92, y: 0.16, a: 0.62, b: 0.24, c: 0.78, d: 0.24 },
        GeomRow::RelLineTo { x: 0.92, y: 0.92 },
        GeomRow::RelLineTo { x: 0.0, y: 0.92 },
        GeomRow::RelLineTo { x: 0.0, y: 0.12 },
    ];

    // Delay (D-shape: flat left, semicircular right).
    let k = 0.552_284_749_830_793_6;
    let delay_rows = vec![
        GeomRow::RelMoveTo { x: 0.0, y: 0.0 },
        GeomRow::RelLineTo { x: 0.65, y: 0.0 },
        GeomRow::RelCubBezTo { x: 1.0, y: 0.5, a: 0.65 + 0.35 * k, b: 0.0, c: 1.0, d: 0.5 - 0.5 * k },
        GeomRow::RelCubBezTo { x: 0.65, y: 1.0, a: 1.0, b: 0.5 + 0.5 * k, c: 0.65 + 0.35 * k, d: 1.0 },
        GeomRow::RelLineTo { x: 0.0, y: 1.0 },
        GeomRow::RelLineTo { x: 0.0, y: 0.0 },
    ];

    Stencil {
        name: "Flowchart".into(),
        theme: Theme::default(),
        masters: vec![
            build_master(MasterSpec {
                id: 101,
                pack,
                name: "Process",
                prompt: "Process step or operation",
                w: 1.5,
                h: 0.85,
                fill: proc_f(),
                stroke: proc_s(),
                geoms: vec![GeomSection::unit_rect()],
                label: "Process",
            }),
            build_master(MasterSpec {
                id: 102,
                pack,
                name: "Decision",
                prompt: "Conditional branch point",
                w: 1.45,
                h: 0.95,
                fill: fill_rgb(0xFE, 0xF3, 0xC7),
                stroke: stroke_rgb(0xD9, 0x77, 0x06, 1.0),
                geoms: vec![closed_sec(0, rel_poly(&[(0.5, 0.0), (1.0, 0.5), (0.5, 1.0), (0.0, 0.5)]))],
                label: "Decision?",
            }),
            build_master(MasterSpec {
                id: 103,
                pack,
                name: "Terminator",
                prompt: "Start or end point",
                w: 1.5,
                h: 0.7,
                fill: fill_rgb(0xDC, 0xFC, 0xE7),
                stroke: stroke_rgb(0x16, 0xA3, 0x4A, 1.0),
                geoms: vec![closed_sec(0, rounded_rect_rows(0.24, 0.5))],
                label: "Start / End",
            }),
            build_master(MasterSpec {
                id: 104,
                pack,
                name: "Data / IO",
                prompt: "Input or output data",
                w: 1.55,
                h: 0.85,
                fill: fill_rgb(0xE0, 0xF2, 0xFE),
                stroke: stroke_rgb(0x02, 0x84, 0xC7, 1.0),
                geoms: vec![closed_sec(0, rel_poly(&[(0.0, 0.0), (0.84, 0.0), (1.0, 1.0), (0.16, 1.0)]))],
                label: "Data",
            }),
            build_master(MasterSpec {
                id: 105,
                pack,
                name: "Document",
                prompt: "Printed or electronic document",
                w: 1.5,
                h: 0.95,
                fill: fill_rgb(0xF3, 0xE8, 0xFF),
                stroke: stroke_rgb(0x7C, 0x3A, 0xED, 1.0),
                geoms: vec![closed_sec(0, doc_rows)],
                label: "Document",
            }),
            build_master(MasterSpec {
                id: 106,
                pack,
                name: "Multi-Document",
                prompt: "Multiple documents",
                w: 1.55,
                h: 1.0,
                fill: fill_rgb(0xF3, 0xE8, 0xFF),
                stroke: stroke_rgb(0x7C, 0x3A, 0xED, 1.0),
                geoms: vec![closed_sec(0, multi_front), detail_sec(1, multi_back)],
                label: "Documents",
            }),
            build_master(MasterSpec {
                id: 107,
                pack,
                name: "Subprocess",
                prompt: "Predefined subroutine / subprocess",
                w: 1.55,
                h: 0.85,
                fill: proc_f(),
                stroke: proc_s(),
                geoms: vec![
                    GeomSection::unit_rect(),
                    detail_sec(
                        1,
                        vec![
                            GeomRow::RelMoveTo { x: 0.12, y: 0.0 },
                            GeomRow::RelLineTo { x: 0.12, y: 1.0 },
                            GeomRow::RelMoveTo { x: 0.88, y: 0.0 },
                            GeomRow::RelLineTo { x: 0.88, y: 1.0 },
                        ],
                    ),
                ],
                label: "Subprocess",
            }),
            build_master(MasterSpec {
                id: 108,
                pack,
                name: "Database",
                prompt: "Magnetic disk / database store",
                w: 1.15,
                h: 1.25,
                fill: fill_rgb(0xEC, 0xFE, 0xFF),
                stroke: stroke_rgb(0x08, 0x91, 0xB2, 1.0),
                geoms: cylinder_geoms(1.15, 1.25),
                label: "Database",
            }),
            build_master(MasterSpec {
                id: 109,
                pack,
                name: "Manual Input",
                prompt: "Manual keyboard / operator entry",
                w: 1.5,
                h: 0.9,
                fill: proc_f(),
                stroke: proc_s(),
                geoms: vec![closed_sec(0, rel_poly(&[(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 0.72)]))],
                label: "Manual Input",
            }),
            build_master(MasterSpec {
                id: 110,
                pack,
                name: "Preparation",
                prompt: "Setup or initialization step",
                w: 1.55,
                h: 0.85,
                fill: fill_rgb(0xFF, 0xED, 0xD5),
                stroke: stroke_rgb(0xEA, 0x58, 0x0C, 1.0),
                geoms: vec![closed_sec(
                    0,
                    rel_poly(&[(0.18, 0.0), (0.82, 0.0), (1.0, 0.5), (0.82, 1.0), (0.18, 1.0), (0.0, 0.5)]),
                )],
                label: "Preparation",
            }),
            build_master(MasterSpec {
                id: 111,
                pack,
                name: "On-Page / Off-Page Reference",
                prompt: "Flow continuation reference",
                w: 1.0,
                h: 1.0,
                fill: fill_rgb(0xF1, 0xF5, 0xF9),
                stroke: stroke_rgb(0x47, 0x55, 0x69, 1.0),
                geoms: vec![closed_sec(
                    0,
                    rel_poly(&[(0.5, 0.0), (1.0, 0.38), (1.0, 1.0), (0.0, 1.0), (0.0, 0.38)]),
                )],
                label: "Ref",
            }),
            build_master(MasterSpec {
                id: 112,
                pack,
                name: "Delay",
                prompt: "Wait / delay stage",
                w: 1.45,
                h: 0.8,
                fill: fill_rgb(0xFE, 0xE2, 0xE2),
                stroke: stroke_rgb(0xDC, 0x26, 0x26, 1.0),
                geoms: vec![closed_sec(0, delay_rows)],
                label: "Delay",
            }),
        ],
        media: Vec::new(),
    }
}

// ── Pack 3: UML (12 masters) ─────────────────────────────────────────────────

fn uml_stencil() -> Stencil {
    let pack = "uml";
    let f = || fill_rgb(0xFF, 0xFF, 0xFF);
    let st = || stroke_rgb(0x1E, 0x29, 0x3B, 1.0);

    // Fork / Join bar with multiple top & bottom connection points.
    let mut fork_bar = build_master(MasterSpec {
        id: 210,
        pack,
        name: "Fork / Join Bar",
        prompt: "UML activity synchronization bar",
        w: 1.8,
        h: 0.14,
        fill: fill_rgb(0x1E, 0x29, 0x3B),
        stroke: stroke_rgb(0x1E, 0x29, 0x3B, 1.0),
        geoms: vec![GeomSection::unit_rect()],
        label: "",
    });
    if let Some(s) = fork_bar.shapes.first_mut() {
        s.connection_points = vec![
            ConnectionPoint { ix: Some(0), name: None, x: 0.45, y: 0.14, dir_x: 0.0, dir_y: 1.0, kind: 2, del: false },
            ConnectionPoint { ix: Some(1), name: None, x: 0.90, y: 0.14, dir_x: 0.0, dir_y: 1.0, kind: 2, del: false },
            ConnectionPoint { ix: Some(2), name: None, x: 1.35, y: 0.14, dir_x: 0.0, dir_y: 1.0, kind: 2, del: false },
            ConnectionPoint { ix: Some(3), name: None, x: 0.45, y: 0.0, dir_x: 0.0, dir_y: -1.0, kind: 2, del: false },
            ConnectionPoint { ix: Some(4), name: None, x: 0.90, y: 0.0, dir_x: 0.0, dir_y: -1.0, kind: 2, del: false },
            ConnectionPoint { ix: Some(5), name: None, x: 1.35, y: 0.0, dir_x: 0.0, dir_y: -1.0, kind: 2, del: false },
        ];
    }

    // UML Actor stick figure.
    let actor_geoms = vec![
        closed_sec(0, vec![GeomRow::Ellipse { x: 0.4, y: 0.98, a: 0.56, b: 0.98, c: 0.4, d: 1.14 }]),
        detail_sec(
            1,
            vec![
                // Torso
                GeomRow::RelMoveTo { x: 0.5, y: 0.72 },
                GeomRow::RelLineTo { x: 0.5, y: 0.34 },
                // Arms
                GeomRow::RelMoveTo { x: 0.12, y: 0.58 },
                GeomRow::RelLineTo { x: 0.88, y: 0.58 },
                // Legs
                GeomRow::RelMoveTo { x: 0.5, y: 0.34 },
                GeomRow::RelLineTo { x: 0.18, y: 0.0 },
                GeomRow::RelMoveTo { x: 0.5, y: 0.34 },
                GeomRow::RelLineTo { x: 0.82, y: 0.0 },
            ],
        ),
    ];

    // UML 3D Node cube.
    let node_geoms = vec![
        closed_sec(0, rel_poly(&[(0.0, 0.0), (0.84, 0.0), (1.0, 0.16), (1.0, 1.0), (0.16, 1.0), (0.0, 0.84)])),
        detail_sec(
            1,
            vec![
                GeomRow::RelMoveTo { x: 0.0, y: 0.84 },
                GeomRow::RelLineTo { x: 0.84, y: 0.84 },
                GeomRow::RelLineTo { x: 0.84, y: 0.0 },
                GeomRow::RelMoveTo { x: 0.84, y: 0.84 },
                GeomRow::RelLineTo { x: 1.0, y: 1.0 },
            ],
        ),
    ];

    // UML Lifeline (header box + dashed vertical line).
    let mut lifeline = build_master(MasterSpec {
        id: 211,
        pack,
        name: "Lifeline",
        prompt: "UML sequence diagram lifeline",
        w: 1.3,
        h: 2.6,
        fill: fill_rgb(0xF8, 0xFA, 0xFC),
        stroke: Stroke {
            color: Some(Color::rgb(0x1E, 0x29, 0x3B)),
            width_pt: 1.0,
            dash: DashPattern::Dash,
            ..Default::default()
        },
        geoms: vec![
            closed_sec(0, rel_rect(0.0, 0.8, 1.0, 1.0)),
            detail_sec(1, vec![GeomRow::RelMoveTo { x: 0.5, y: 0.8 }, GeomRow::RelLineTo { x: 0.5, y: 0.0 }]),
        ],
        label: ":Object",
    });
    if let Some(s) = lifeline.shapes.first_mut() {
        s.connection_points = vec![
            ConnectionPoint { ix: Some(0), name: None, x: 0.65, y: 1.8, dir_x: 1.0, dir_y: 0.0, kind: 2, del: false },
            ConnectionPoint { ix: Some(1), name: None, x: 0.65, y: 1.2, dir_x: 1.0, dir_y: 0.0, kind: 2, del: false },
            ConnectionPoint { ix: Some(2), name: None, x: 0.65, y: 0.6, dir_x: 1.0, dir_y: 0.0, kind: 2, del: false },
            ConnectionPoint { ix: Some(3), name: None, x: 0.65, y: 1.8, dir_x: -1.0, dir_y: 0.0, kind: 2, del: false },
        ];
    }

    Stencil {
        name: "UML".into(),
        theme: Theme::default(),
        masters: vec![
            build_master(MasterSpec {
                id: 201,
                pack,
                name: "Class",
                prompt: "UML class box (name, attributes, methods)",
                w: 1.75,
                h: 1.35,
                fill: f(),
                stroke: st(),
                geoms: vec![
                    GeomSection::unit_rect(),
                    detail_sec(
                        1,
                        vec![
                            GeomRow::RelMoveTo { x: 0.0, y: 0.75 },
                            GeomRow::RelLineTo { x: 1.0, y: 0.75 },
                            GeomRow::RelMoveTo { x: 0.0, y: 0.38 },
                            GeomRow::RelLineTo { x: 1.0, y: 0.38 },
                        ],
                    ),
                ],
                label: "ClassName",
            }),
            build_master(MasterSpec {
                id: 202,
                pack,
                name: "Interface",
                prompt: "UML interface classifier",
                w: 1.75,
                h: 1.15,
                fill: fill_rgb(0xF0, 0xFD, 0xF4),
                stroke: stroke_rgb(0x15, 0x80, 0x3D, 1.0),
                geoms: vec![
                    GeomSection::unit_rect(),
                    detail_sec(1, vec![GeomRow::RelMoveTo { x: 0.0, y: 0.65 }, GeomRow::RelLineTo { x: 1.0, y: 0.65 }]),
                ],
                label: "<<interface>>\nInterface",
            }),
            build_master(MasterSpec {
                id: 203,
                pack,
                name: "Package",
                prompt: "UML namespace package",
                w: 1.85,
                h: 1.25,
                fill: fill_rgb(0xF8, 0xFA, 0xFC),
                stroke: st(),
                geoms: vec![
                    closed_sec(0, rel_poly(&[(0.0, 0.0), (1.0, 0.0), (1.0, 0.8), (0.4, 0.8), (0.36, 1.0), (0.0, 1.0)])),
                    detail_sec(1, vec![GeomRow::RelMoveTo { x: 0.0, y: 0.8 }, GeomRow::RelLineTo { x: 0.4, y: 0.8 }]),
                ],
                label: "Package",
            }),
            build_master(MasterSpec {
                id: 204,
                pack,
                name: "Component",
                prompt: "UML modular software component",
                w: 1.75,
                h: 1.05,
                fill: fill_rgb(0xEF, 0xF6, 0xFF),
                stroke: stroke_rgb(0x1D, 0x4E, 0xD8, 1.0),
                geoms: vec![
                    closed_sec(0, rel_rect(0.1, 0.0, 1.0, 1.0)),
                    closed_sec(1, rel_rect(0.0, 0.62, 0.22, 0.8)),
                    closed_sec(2, rel_rect(0.0, 0.2, 0.22, 0.38)),
                ],
                label: "Component",
            }),
            build_master(MasterSpec {
                id: 205,
                pack,
                name: "Node",
                prompt: "UML 3D deployment node",
                w: 1.65,
                h: 1.35,
                fill: fill_rgb(0xF1, 0xF5, 0xF9),
                stroke: st(),
                geoms: node_geoms,
                label: "Node",
            }),
            build_master(MasterSpec {
                id: 206,
                pack,
                name: "Actor",
                prompt: "UML use-case actor",
                w: 0.8,
                h: 1.2,
                fill: f(),
                stroke: st(),
                geoms: actor_geoms,
                label: "Actor",
            }),
            build_master(MasterSpec {
                id: 207,
                pack,
                name: "Use Case",
                prompt: "UML use case ellipse",
                w: 1.7,
                h: 0.9,
                fill: fill_rgb(0xEF, 0xF6, 0xFF),
                stroke: stroke_rgb(0x25, 0x63, 0xEB, 1.0),
                geoms: vec![GeomSection::unit_ellipse(1.7, 0.9)],
                label: "Use Case",
            }),
            build_master(MasterSpec {
                id: 208,
                pack,
                name: "Activity",
                prompt: "UML activity action node",
                w: 1.6,
                h: 0.8,
                fill: fill_rgb(0xFE, 0xF9, 0xC3),
                stroke: stroke_rgb(0xCA, 0x8A, 0x04, 1.0),
                geoms: vec![closed_sec(0, rounded_rect_rows(0.16, 0.32))],
                label: "Activity",
            }),
            build_master(MasterSpec {
                id: 209,
                pack,
                name: "State",
                prompt: "UML state machine state",
                w: 1.65,
                h: 1.0,
                fill: fill_rgb(0xFA, 0xF5, 0xFF),
                stroke: stroke_rgb(0x7C, 0x3A, 0xED, 1.0),
                geoms: vec![
                    closed_sec(0, rounded_rect_rows(0.1, 0.16)),
                    detail_sec(1, vec![GeomRow::RelMoveTo { x: 0.0, y: 0.7 }, GeomRow::RelLineTo { x: 1.0, y: 0.7 }]),
                ],
                label: "State",
            }),
            fork_bar,
            lifeline,
            build_master(MasterSpec {
                id: 212,
                pack,
                name: "Note",
                prompt: "UML comment note",
                w: 1.6,
                h: 0.95,
                fill: fill_rgb(0xFF, 0xFB, 0xEB),
                stroke: stroke_rgb(0xB4, 0x53, 0x09, 1.0),
                geoms: dog_ear_geoms(0.22),
                label: "Note",
            }),
        ],
        media: Vec::new(),
    }
}

// ── Pack 4: Network & Cloud (13 masters) ─────────────────────────────────────

fn network_cloud_stencil() -> Stencil {
    let pack = "network";
    let f = || fill_rgb(0xF1, 0xF5, 0xF9);
    let st = || stroke_rgb(0x33, 0x41, 0x55, 1.0);

    // Smooth cloud silhouette using cubic arcs.
    let cloud_rows = vec![
        GeomRow::RelMoveTo { x: 0.22, y: 0.15 },
        GeomRow::RelLineTo { x: 0.78, y: 0.15 },
        GeomRow::RelCubBezTo { x: 0.96, y: 0.42, a: 0.92, b: 0.15, c: 1.0, d: 0.28 },
        GeomRow::RelCubBezTo { x: 0.76, y: 0.72, a: 0.94, b: 0.58, c: 0.88, d: 0.72 },
        GeomRow::RelCubBezTo { x: 0.48, y: 0.96, a: 0.74, b: 0.90, c: 0.62, d: 0.98 },
        GeomRow::RelCubBezTo { x: 0.22, y: 0.74, a: 0.32, b: 0.94, c: 0.22, d: 0.86 },
        GeomRow::RelCubBezTo { x: 0.04, y: 0.42, a: 0.08, b: 0.72, c: 0.0, d: 0.58 },
        GeomRow::RelCubBezTo { x: 0.22, y: 0.15, a: 0.06, b: 0.24, c: 0.12, d: 0.15 },
    ];

    // Database cluster: 3 stacked cylinder bands.
    let mut db_cluster = cylinder_geoms(1.2, 1.45);
    db_cluster.push(detail_sec(
        2,
        vec![
            GeomRow::RelMoveTo { x: 0.0, y: 0.58 },
            GeomRow::RelCubBezTo { x: 1.0, y: 0.58, a: 0.25, b: 0.46, c: 0.75, d: 0.46 },
            GeomRow::RelMoveTo { x: 0.0, y: 0.32 },
            GeomRow::RelCubBezTo { x: 1.0, y: 0.32, a: 0.25, b: 0.20, c: 0.75, d: 0.20 },
        ],
    ));

    // Firewall brick pattern.
    let fw_bricks = detail_sec(
        1,
        vec![
            GeomRow::RelMoveTo { x: 0.0, y: 0.33 },
            GeomRow::RelLineTo { x: 1.0, y: 0.33 },
            GeomRow::RelMoveTo { x: 0.0, y: 0.67 },
            GeomRow::RelLineTo { x: 1.0, y: 0.67 },
            GeomRow::RelMoveTo { x: 0.33, y: 0.0 },
            GeomRow::RelLineTo { x: 0.33, y: 0.33 },
            GeomRow::RelMoveTo { x: 0.67, y: 0.0 },
            GeomRow::RelLineTo { x: 0.67, y: 0.33 },
            GeomRow::RelMoveTo { x: 0.5, y: 0.33 },
            GeomRow::RelLineTo { x: 0.5, y: 0.67 },
            GeomRow::RelMoveTo { x: 0.33, y: 0.67 },
            GeomRow::RelLineTo { x: 0.33, y: 1.0 },
            GeomRow::RelMoveTo { x: 0.67, y: 0.67 },
            GeomRow::RelLineTo { x: 0.67, y: 1.0 },
        ],
    );

    // Server rack 5-slot detail lines.
    let mut rack_lines = Vec::new();
    for i in 1..5 {
        let y = i as f64 * 0.2;
        rack_lines.push(GeomRow::RelMoveTo { x: 0.08, y });
        rack_lines.push(GeomRow::RelLineTo { x: 0.92, y });
    }

    Stencil {
        name: "Network & Cloud".into(),
        theme: Theme::default(),
        masters: vec![
            build_master(MasterSpec {
                id: 301,
                pack,
                name: "Server",
                prompt: "Application or compute server",
                w: 0.95,
                h: 1.35,
                fill: f(),
                stroke: st(),
                geoms: vec![
                    closed_sec(0, rounded_rect_rows(0.08, 0.06)),
                    detail_sec(
                        1,
                        vec![
                            GeomRow::RelMoveTo { x: 0.16, y: 0.8 },
                            GeomRow::RelLineTo { x: 0.84, y: 0.8 },
                            GeomRow::RelMoveTo { x: 0.16, y: 0.64 },
                            GeomRow::RelLineTo { x: 0.84, y: 0.64 },
                            GeomRow::RelMoveTo { x: 0.16, y: 0.48 },
                            GeomRow::RelLineTo { x: 0.84, y: 0.48 },
                            GeomRow::RelMoveTo { x: 0.22, y: 0.2 },
                            GeomRow::RelLineTo { x: 0.32, y: 0.2 },
                        ],
                    ),
                ],
                label: "Server",
            }),
            build_master(MasterSpec {
                id: 302,
                pack,
                name: "Rack",
                prompt: "Data-center server rack",
                w: 1.0,
                h: 1.75,
                fill: fill_rgb(0xE2, 0xE8, 0xF0),
                stroke: st(),
                geoms: vec![GeomSection::unit_rect(), detail_sec(1, rack_lines)],
                label: "Rack",
            }),
            build_master(MasterSpec {
                id: 303,
                pack,
                name: "Database Cluster",
                prompt: "Replicated database cluster",
                w: 1.2,
                h: 1.45,
                fill: fill_rgb(0xEC, 0xFE, 0xFF),
                stroke: stroke_rgb(0x0E, 0x74, 0x90, 1.0),
                geoms: db_cluster,
                label: "DB Cluster",
            }),
            build_master(MasterSpec {
                id: 304,
                pack,
                name: "Router",
                prompt: "L3 network router",
                w: 1.15,
                h: 1.15,
                fill: fill_rgb(0xDB, 0xEA, 0xFE),
                stroke: stroke_rgb(0x1D, 0x4E, 0xD8, 1.0),
                geoms: vec![
                    GeomSection::unit_ellipse(1.15, 1.15),
                    detail_sec(
                        1,
                        vec![
                            GeomRow::RelMoveTo { x: 0.22, y: 0.5 },
                            GeomRow::RelLineTo { x: 0.78, y: 0.5 },
                            GeomRow::RelMoveTo { x: 0.5, y: 0.22 },
                            GeomRow::RelLineTo { x: 0.5, y: 0.78 },
                            GeomRow::RelMoveTo { x: 0.68, y: 0.58 },
                            GeomRow::RelLineTo { x: 0.78, y: 0.5 },
                            GeomRow::RelLineTo { x: 0.68, y: 0.42 },
                            GeomRow::RelMoveTo { x: 0.32, y: 0.58 },
                            GeomRow::RelLineTo { x: 0.22, y: 0.5 },
                            GeomRow::RelLineTo { x: 0.32, y: 0.42 },
                        ],
                    ),
                ],
                label: "Router",
            }),
            build_master(MasterSpec {
                id: 305,
                pack,
                name: "Switch",
                prompt: "L2 Ethernet network switch",
                w: 1.5,
                h: 0.75,
                fill: fill_rgb(0xE0, 0xF2, 0xFE),
                stroke: stroke_rgb(0x03, 0x69, 0xA1, 1.0),
                geoms: vec![
                    closed_sec(0, rounded_rect_rows(0.08, 0.14)),
                    detail_sec(
                        1,
                        vec![
                            GeomRow::RelMoveTo { x: 0.16, y: 0.66 },
                            GeomRow::RelLineTo { x: 0.84, y: 0.66 },
                            GeomRow::RelMoveTo { x: 0.72, y: 0.78 },
                            GeomRow::RelLineTo { x: 0.84, y: 0.66 },
                            GeomRow::RelLineTo { x: 0.72, y: 0.54 },
                            GeomRow::RelMoveTo { x: 0.84, y: 0.34 },
                            GeomRow::RelLineTo { x: 0.16, y: 0.34 },
                            GeomRow::RelMoveTo { x: 0.28, y: 0.46 },
                            GeomRow::RelLineTo { x: 0.16, y: 0.34 },
                            GeomRow::RelLineTo { x: 0.28, y: 0.22 },
                        ],
                    ),
                ],
                label: "Switch",
            }),
            build_master(MasterSpec {
                id: 306,
                pack,
                name: "Firewall",
                prompt: "Security firewall / packet filter",
                w: 1.35,
                h: 0.95,
                fill: fill_rgb(0xFE, 0xE2, 0xE2),
                stroke: stroke_rgb(0xB9, 0x1C, 0x1C, 1.0),
                geoms: vec![GeomSection::unit_rect(), fw_bricks],
                label: "Firewall",
            }),
            build_master(MasterSpec {
                id: 307,
                pack,
                name: "Load Balancer",
                prompt: "Traffic load balancer / reverse proxy",
                w: 1.35,
                h: 1.05,
                fill: fill_rgb(0xDC, 0xFC, 0xE7),
                stroke: stroke_rgb(0x15, 0x80, 0x3D, 1.0),
                geoms: vec![
                    closed_sec(0, rounded_rect_rows(0.12, 0.16)),
                    detail_sec(
                        1,
                        vec![
                            GeomRow::RelMoveTo { x: 0.16, y: 0.5 },
                            GeomRow::RelLineTo { x: 0.45, y: 0.5 },
                            GeomRow::RelLineTo { x: 0.84, y: 0.78 },
                            GeomRow::RelMoveTo { x: 0.45, y: 0.5 },
                            GeomRow::RelLineTo { x: 0.84, y: 0.5 },
                            GeomRow::RelMoveTo { x: 0.45, y: 0.5 },
                            GeomRow::RelLineTo { x: 0.84, y: 0.22 },
                        ],
                    ),
                ],
                label: "Load Balancer",
            }),
            build_master(MasterSpec {
                id: 308,
                pack,
                name: "Cloud",
                prompt: "Cloud region or VPC boundary",
                w: 2.0,
                h: 1.25,
                fill: fill_rgb(0xF0, 0xF9, 0xFF),
                stroke: stroke_rgb(0x02, 0x84, 0xC7, 1.1),
                geoms: vec![closed_sec(0, cloud_rows)],
                label: "Cloud",
            }),
            build_master(MasterSpec {
                id: 309,
                pack,
                name: "Workstation",
                prompt: "Desktop workstation",
                w: 1.35,
                h: 1.1,
                fill: f(),
                stroke: st(),
                geoms: vec![
                    closed_sec(0, rel_rect(0.05, 0.25, 0.95, 1.0)),
                    detail_sec(
                        1,
                        vec![
                            GeomRow::RelMoveTo { x: 0.5, y: 0.25 },
                            GeomRow::RelLineTo { x: 0.5, y: 0.05 },
                            GeomRow::RelMoveTo { x: 0.25, y: 0.05 },
                            GeomRow::RelLineTo { x: 0.75, y: 0.05 },
                        ],
                    ),
                ],
                label: "Workstation",
            }),
            build_master(MasterSpec {
                id: 310,
                pack,
                name: "Laptop",
                prompt: "Client laptop computer",
                w: 1.45,
                h: 0.95,
                fill: f(),
                stroke: st(),
                geoms: vec![
                    closed_sec(0, rel_rect(0.14, 0.24, 0.86, 1.0)),
                    closed_sec(1, rel_poly(&[(0.0, 0.0), (1.0, 0.0), (0.88, 0.24), (0.12, 0.24)])),
                ],
                label: "Laptop",
            }),
            build_master(MasterSpec {
                id: 311,
                pack,
                name: "Mobile",
                prompt: "Mobile phone / handheld client",
                w: 0.7,
                h: 1.2,
                fill: f(),
                stroke: st(),
                geoms: vec![
                    closed_sec(0, rounded_rect_rows(0.16, 0.1)),
                    detail_sec(
                        1,
                        vec![
                            GeomRow::RelMoveTo { x: 0.12, y: 0.18 },
                            GeomRow::RelLineTo { x: 0.88, y: 0.18 },
                            GeomRow::RelMoveTo { x: 0.12, y: 0.86 },
                            GeomRow::RelLineTo { x: 0.88, y: 0.86 },
                            GeomRow::RelMoveTo { x: 0.42, y: 0.09 },
                            GeomRow::RelLineTo { x: 0.58, y: 0.09 },
                        ],
                    ),
                ],
                label: "Mobile",
            }),
            build_master(MasterSpec {
                id: 312,
                pack,
                name: "Container / Pod",
                prompt: "Application container or pod",
                w: 1.3,
                h: 1.15,
                fill: fill_rgb(0xED, 0xE9, 0xFE),
                stroke: stroke_rgb(0x6D, 0x28, 0xD9, 1.0),
                geoms: vec![
                    closed_sec(0, regular_polygon_rows(6, 0.0)),
                    detail_sec(
                        1,
                        vec![
                            GeomRow::RelMoveTo { x: 0.5, y: 0.22 },
                            GeomRow::RelLineTo { x: 0.5, y: 0.5 },
                            GeomRow::RelLineTo { x: 0.26, y: 0.65 },
                            GeomRow::RelMoveTo { x: 0.5, y: 0.5 },
                            GeomRow::RelLineTo { x: 0.74, y: 0.65 },
                        ],
                    ),
                ],
                label: "Pod",
            }),
            build_master(MasterSpec {
                id: 313,
                pack,
                name: "Internet",
                prompt: "Public Internet / external WAN",
                w: 1.2,
                h: 1.2,
                fill: fill_rgb(0xE0, 0xF2, 0xFE),
                stroke: stroke_rgb(0x03, 0x69, 0xA1, 1.0),
                geoms: vec![
                    GeomSection::unit_ellipse(1.2, 1.2),
                    detail_sec(
                        1,
                        vec![
                            GeomRow::Ellipse { x: 0.6, y: 0.6, a: 0.88, b: 0.6, c: 0.6, d: 1.2 },
                            GeomRow::RelMoveTo { x: 0.05, y: 0.5 },
                            GeomRow::RelLineTo { x: 0.95, y: 0.5 },
                            GeomRow::RelMoveTo { x: 0.14, y: 0.72 },
                            GeomRow::RelLineTo { x: 0.86, y: 0.72 },
                            GeomRow::RelMoveTo { x: 0.14, y: 0.28 },
                            GeomRow::RelLineTo { x: 0.86, y: 0.28 },
                        ],
                    ),
                ],
                label: "Internet",
            }),
        ],
        media: Vec::new(),
    }
}

// ── Pack 5: Org Chart (6 masters) ────────────────────────────────────────────

fn org_chart_stencil() -> Stencil {
    let pack = "orgchart";

    let person_props = |role: &str| {
        vec![
            ShapeProperty {
                name: "Title".into(),
                label: "Title".into(),
                prop_type: PropType::String,
                value: role.into(),
                ..Default::default()
            },
            ShapeProperty {
                name: "Department".into(),
                label: "Department".into(),
                prop_type: PropType::String,
                value: String::new(),
                ..Default::default()
            },
        ]
    };

    let mut executive = build_master(MasterSpec {
        id: 401,
        pack,
        name: "Executive",
        prompt: "Executive / C-level role",
        w: 1.85,
        h: 0.95,
        fill: fill_rgb(0x1E, 0x3A, 0x8A),
        stroke: stroke_rgb(0x17, 0x25, 0x54, 1.25),
        geoms: vec![closed_sec(0, rounded_rect_rows(0.06, 0.12))],
        label: "Executive",
    });
    if let Some(s) = executive.shapes.first_mut() {
        s.properties = person_props("Executive");
        if let Some(cs) = s.text.char_styles.first_mut() {
            cs.color = Color::rgb(0xFF, 0xFF, 0xFF);
            cs.bold = true;
        }
    }

    let mut manager = build_master(MasterSpec {
        id: 402,
        pack,
        name: "Manager",
        prompt: "Department or team manager",
        w: 1.75,
        h: 0.85,
        fill: fill_rgb(0xDB, 0xEA, 0xFE),
        stroke: stroke_rgb(0x25, 0x63, 0xEB, 1.2),
        geoms: vec![
            closed_sec(0, rounded_rect_rows(0.06, 0.12)),
            detail_sec(1, vec![GeomRow::RelMoveTo { x: 0.0, y: 0.72 }, GeomRow::RelLineTo { x: 1.0, y: 0.72 }]),
        ],
        label: "Manager",
    });
    if let Some(s) = manager.shapes.first_mut() {
        s.properties = person_props("Manager");
    }

    let mut position = build_master(MasterSpec {
        id: 403,
        pack,
        name: "Position",
        prompt: "Individual contributor / staff role",
        w: 1.65,
        h: 0.8,
        fill: fill_rgb(0xFF, 0xFF, 0xFF),
        stroke: stroke_rgb(0x47, 0x55, 0x69, 1.0),
        geoms: vec![closed_sec(0, rounded_rect_rows(0.06, 0.12))],
        label: "Position",
    });
    if let Some(s) = position.shapes.first_mut() {
        s.properties = person_props("Staff");
    }

    let mut assistant = build_master(MasterSpec {
        id: 404,
        pack,
        name: "Assistant",
        prompt: "Executive or team assistant",
        w: 1.65,
        h: 0.78,
        fill: fill_rgb(0xEE, 0xF2, 0xFF),
        stroke: stroke_rgb(0x4F, 0x46, 0xE5, 1.0),
        geoms: vec![
            closed_sec(0, rounded_rect_rows(0.06, 0.12)),
            detail_sec(1, vec![GeomRow::RelMoveTo { x: 0.06, y: 0.0 }, GeomRow::RelLineTo { x: 0.06, y: 1.0 }]),
        ],
        label: "Assistant",
    });
    if let Some(s) = assistant.shapes.first_mut() {
        s.properties = person_props("Assistant");
    }

    let vacancy = build_master(MasterSpec {
        id: 405,
        pack,
        name: "Vacancy",
        prompt: "Open / hiring position",
        w: 1.65,
        h: 0.8,
        fill: fill_rgb(0xF8, 0xFA, 0xFC),
        stroke: Stroke {
            color: Some(Color::rgb(0x64, 0x74, 0x8B)),
            width_pt: 1.0,
            dash: DashPattern::Dash,
            ..Default::default()
        },
        geoms: vec![closed_sec(0, rounded_rect_rows(0.06, 0.12))],
        label: "Open Role",
    });

    let mut team_frame = build_master(MasterSpec {
        id: 406,
        pack,
        name: "Team Frame",
        prompt: "Auto-resizing team container frame",
        w: 4.2,
        h: 2.6,
        fill: fill_rgb(0xF8, 0xFA, 0xFC),
        stroke: Stroke {
            color: Some(Color::rgb(0x64, 0x74, 0x8B)),
            width_pt: 1.0,
            dash: DashPattern::Dash,
            ..Default::default()
        },
        geoms: vec![
            closed_sec(0, rounded_rect_rows(0.03, 0.05)),
            detail_sec(1, vec![GeomRow::RelMoveTo { x: 0.0, y: 0.86 }, GeomRow::RelLineTo { x: 1.0, y: 0.86 }]),
        ],
        label: "Team",
    });
    if let Some(s) = team_frame.shapes.first_mut() {
        s.structure = Structure {
            kind: StructureKind::Container {
                margin_in: 0.25,
                lock_membership: false,
            },
            ..Default::default()
        };
        s.cells.insert(CELL_STRUCTURE_TYPE.into(), Cell::str("Container"));
    }

    Stencil {
        name: "Org Chart".into(),
        theme: Theme::default(),
        masters: vec![executive, manager, position, assistant, vacancy, team_frame],
        media: Vec::new(),
    }
}

// ── Pack 6: Entity-Relationship (6 masters) ──────────────────────────────────

fn er_stencil() -> Stencil {
    let pack = "er";

    let mut table = build_master(MasterSpec {
        id: 506,
        pack,
        name: "Table / Columns",
        prompt: "Relational database table with PK and columns",
        w: 1.9,
        h: 1.5,
        fill: fill_rgb(0xFF, 0xFF, 0xFF),
        stroke: stroke_rgb(0x1E, 0x29, 0x3B, 1.0),
        geoms: vec![
            GeomSection::unit_rect(),
            detail_sec(
                1,
                vec![
                    // Header band divider
                    GeomRow::RelMoveTo { x: 0.0, y: 0.78 },
                    GeomRow::RelLineTo { x: 1.0, y: 0.78 },
                    // PK separator
                    GeomRow::RelMoveTo { x: 0.0, y: 0.56 },
                    GeomRow::RelLineTo { x: 1.0, y: 0.56 },
                    // Key column vertical gutter
                    GeomRow::RelMoveTo { x: 0.22, y: 0.0 },
                    GeomRow::RelLineTo { x: 0.22, y: 0.78 },
                ],
            ),
        ],
        label: "TableName\nPK  id\n    name",
    });
    if let Some(s) = table.shapes.first_mut() {
        s.properties = vec![
            ShapeProperty {
                name: "TableName".into(),
                label: "Table Name".into(),
                prop_type: PropType::String,
                value: "TableName".into(),
                ..Default::default()
            },
            ShapeProperty {
                name: "PrimaryKey".into(),
                label: "Primary Key".into(),
                prop_type: PropType::String,
                value: "id".into(),
                ..Default::default()
            },
        ];
    }

    Stencil {
        name: "Entity-Relationship".into(),
        theme: Theme::default(),
        masters: vec![
            build_master(MasterSpec {
                id: 501,
                pack,
                name: "Entity",
                prompt: "Strong ER entity",
                w: 1.5,
                h: 0.85,
                fill: fill_rgb(0xDB, 0xEA, 0xFE),
                stroke: stroke_rgb(0x1D, 0x4E, 0xD8, 1.1),
                geoms: vec![GeomSection::unit_rect()],
                label: "Entity",
            }),
            build_master(MasterSpec {
                id: 502,
                pack,
                name: "Weak Entity",
                prompt: "Dependent / weak ER entity (double border)",
                w: 1.55,
                h: 0.9,
                fill: fill_rgb(0xEF, 0xF6, 0xFF),
                stroke: stroke_rgb(0x1D, 0x4E, 0xD8, 1.0),
                geoms: vec![
                    GeomSection::unit_rect(),
                    detail_sec(1, rel_rect(0.06, 0.1, 0.94, 0.9)),
                ],
                label: "Weak Entity",
            }),
            build_master(MasterSpec {
                id: 503,
                pack,
                name: "Attribute",
                prompt: "Entity attribute ellipse",
                w: 1.35,
                h: 0.75,
                fill: fill_rgb(0xF0, 0xFD, 0xF4),
                stroke: stroke_rgb(0x15, 0x80, 0x3D, 1.0),
                geoms: vec![GeomSection::unit_ellipse(1.35, 0.75)],
                label: "Attribute",
            }),
            build_master(MasterSpec {
                id: 504,
                pack,
                name: "Derived Attribute",
                prompt: "Computed / derived ER attribute (dashed)",
                w: 1.4,
                h: 0.75,
                fill: fill_rgb(0xF0, 0xFD, 0xF4),
                stroke: Stroke {
                    color: Some(Color::rgb(0x15, 0x80, 0x3D)),
                    width_pt: 1.0,
                    dash: DashPattern::Dash,
                    ..Default::default()
                },
                geoms: vec![GeomSection::unit_ellipse(1.4, 0.75)],
                label: "Derived",
            }),
            build_master(MasterSpec {
                id: 505,
                pack,
                name: "Relationship",
                prompt: "ER relationship diamond",
                w: 1.45,
                h: 0.9,
                fill: fill_rgb(0xFE, 0xF3, 0xC7),
                stroke: stroke_rgb(0xB4, 0x53, 0x09, 1.0),
                geoms: vec![closed_sec(0, rel_poly(&[(0.5, 0.0), (1.0, 0.5), (0.5, 1.0), (0.0, 0.5)]))],
                label: "Relates",
            }),
            table,
        ],
        media: Vec::new(),
    }
}

// ── Pack 7: BPMN & Swimlanes (12 masters) ────────────────────────────────────

fn bpmn_swimlanes_stencil() -> Stencil {
    let pack = "bpmn";

    let mut pool = build_master(MasterSpec {
        id: 609,
        pack,
        name: "Pool",
        prompt: "BPMN participant pool",
        w: 7.0,
        h: 3.0,
        fill: fill_rgb(0xFF, 0xFF, 0xFF),
        stroke: stroke_rgb(0x33, 0x41, 0x55, 1.25),
        geoms: vec![
            GeomSection::unit_rect(),
            detail_sec(1, vec![GeomRow::MoveTo { x: 0.45, y: 0.0 }, GeomRow::LineTo { x: 0.45, y: 3.0 }]),
        ],
        label: "Pool",
    });
    if let Some(s) = pool.shapes.first_mut() {
        s.structure = Structure {
            kind: StructureKind::Swimlane {
                horizontal: true,
                header_in: 0.45,
            },
            ..Default::default()
        };
        s.cells.insert(CELL_STRUCTURE_TYPE.into(), Cell::str("Swimlane"));
    }

    let mut swimlane = build_master(MasterSpec {
        id: 610,
        pack,
        name: "Swimlane",
        prompt: "Cross-functional swimlane band",
        w: 6.55,
        h: 1.5,
        fill: fill_rgb(0xF8, 0xFA, 0xFC),
        stroke: stroke_rgb(0x64, 0x74, 0x8B, 1.0),
        geoms: vec![
            GeomSection::unit_rect(),
            detail_sec(1, vec![GeomRow::MoveTo { x: 0.35, y: 0.0 }, GeomRow::LineTo { x: 0.35, y: 1.5 }]),
        ],
        label: "Lane",
    });
    if let Some(s) = swimlane.shapes.first_mut() {
        s.structure = Structure {
            kind: StructureKind::Swimlane {
                horizontal: true,
                header_in: 0.35,
            },
            ..Default::default()
        };
        s.cells.insert(CELL_STRUCTURE_TYPE.into(), Cell::str("Swimlane"));
    }

    let diamond = || rel_poly(&[(0.5, 0.0), (1.0, 0.5), (0.5, 1.0), (0.0, 0.5)]);

    Stencil {
        name: "BPMN & Swimlanes".into(),
        theme: Theme::default(),
        masters: vec![
            build_master(MasterSpec {
                id: 601,
                pack,
                name: "Start Event",
                prompt: "BPMN start event",
                w: 0.6,
                h: 0.6,
                fill: fill_rgb(0xDC, 0xFC, 0xE7),
                stroke: stroke_rgb(0x16, 0xA3, 0x4A, 1.25),
                geoms: vec![GeomSection::unit_ellipse(0.6, 0.6)],
                label: "",
            }),
            build_master(MasterSpec {
                id: 602,
                pack,
                name: "Intermediate Event",
                prompt: "BPMN intermediate event (double ring)",
                w: 0.6,
                h: 0.6,
                fill: fill_rgb(0xFE, 0xF3, 0xC7),
                stroke: stroke_rgb(0xD9, 0x77, 0x06, 1.0),
                geoms: vec![
                    GeomSection::unit_ellipse(0.6, 0.6),
                    detail_sec(1, vec![GeomRow::Ellipse { x: 0.3, y: 0.3, a: 0.54, b: 0.3, c: 0.3, d: 0.54 }]),
                ],
                label: "",
            }),
            build_master(MasterSpec {
                id: 603,
                pack,
                name: "End Event",
                prompt: "BPMN end event (thick border)",
                w: 0.6,
                h: 0.6,
                fill: fill_rgb(0xFE, 0xE2, 0xE2),
                stroke: stroke_rgb(0xDC, 0x26, 0x26, 2.75),
                geoms: vec![GeomSection::unit_ellipse(0.6, 0.6)],
                label: "",
            }),
            build_master(MasterSpec {
                id: 604,
                pack,
                name: "Task",
                prompt: "BPMN atomic activity task",
                w: 1.55,
                h: 0.9,
                fill: fill_rgb(0xEF, 0xF6, 0xFF),
                stroke: stroke_rgb(0x25, 0x63, 0xEB, 1.1),
                geoms: vec![closed_sec(0, rounded_rect_rows(0.08, 0.14))],
                label: "Task",
            }),
            build_master(MasterSpec {
                id: 605,
                pack,
                name: "Sub-Process",
                prompt: "BPMN collapsed sub-process",
                w: 1.65,
                h: 1.0,
                fill: fill_rgb(0xEF, 0xF6, 0xFF),
                stroke: stroke_rgb(0x25, 0x63, 0xEB, 1.1),
                geoms: vec![
                    closed_sec(0, rounded_rect_rows(0.08, 0.14)),
                    detail_sec(
                        1,
                        vec![
                            // Small `[+]` marker box at bottom center.
                            GeomRow::RelMoveTo { x: 0.43, y: 0.04 },
                            GeomRow::RelLineTo { x: 0.57, y: 0.04 },
                            GeomRow::RelLineTo { x: 0.57, y: 0.22 },
                            GeomRow::RelLineTo { x: 0.43, y: 0.22 },
                            GeomRow::RelLineTo { x: 0.43, y: 0.04 },
                            GeomRow::RelMoveTo { x: 0.5, y: 0.07 },
                            GeomRow::RelLineTo { x: 0.5, y: 0.19 },
                            GeomRow::RelMoveTo { x: 0.46, y: 0.13 },
                            GeomRow::RelLineTo { x: 0.54, y: 0.13 },
                        ],
                    ),
                ],
                label: "Sub-Process",
            }),
            build_master(MasterSpec {
                id: 606,
                pack,
                name: "Exclusive Gateway",
                prompt: "BPMN XOR exclusive gateway",
                w: 0.8,
                h: 0.8,
                fill: fill_rgb(0xFE, 0xF9, 0xC3),
                stroke: Stroke {
                    color: Some(Color::rgb(0xB4, 0x53, 0x09)),
                    width_pt: 1.25,
                    cap: LineCap::Round,
                    join: LineJoin::Miter,
                    ..Default::default()
                },
                geoms: vec![
                    closed_sec(0, diamond()),
                    detail_sec(
                        1,
                        vec![
                            GeomRow::RelMoveTo { x: 0.34, y: 0.34 },
                            GeomRow::RelLineTo { x: 0.66, y: 0.66 },
                            GeomRow::RelMoveTo { x: 0.34, y: 0.66 },
                            GeomRow::RelLineTo { x: 0.66, y: 0.34 },
                        ],
                    ),
                ],
                label: "",
            }),
            build_master(MasterSpec {
                id: 607,
                pack,
                name: "Parallel Gateway",
                prompt: "BPMN AND parallel gateway",
                w: 0.8,
                h: 0.8,
                fill: fill_rgb(0xFE, 0xF9, 0xC3),
                stroke: stroke_rgb(0xB4, 0x53, 0x09, 1.25),
                geoms: vec![
                    closed_sec(0, diamond()),
                    detail_sec(
                        1,
                        vec![
                            GeomRow::RelMoveTo { x: 0.5, y: 0.26 },
                            GeomRow::RelLineTo { x: 0.5, y: 0.74 },
                            GeomRow::RelMoveTo { x: 0.26, y: 0.5 },
                            GeomRow::RelLineTo { x: 0.74, y: 0.5 },
                        ],
                    ),
                ],
                label: "",
            }),
            build_master(MasterSpec {
                id: 608,
                pack,
                name: "Inclusive Gateway",
                prompt: "BPMN OR inclusive gateway",
                w: 0.8,
                h: 0.8,
                fill: fill_rgb(0xFE, 0xF9, 0xC3),
                stroke: stroke_rgb(0xB4, 0x53, 0x09, 1.25),
                geoms: vec![
                    closed_sec(0, diamond()),
                    detail_sec(1, vec![GeomRow::Ellipse { x: 0.4, y: 0.4, a: 0.56, b: 0.4, c: 0.4, d: 0.56 }]),
                ],
                label: "",
            }),
            pool,
            swimlane,
            build_master(MasterSpec {
                id: 611,
                pack,
                name: "Data Object",
                prompt: "BPMN data artifact",
                w: 0.75,
                h: 0.95,
                fill: fill_rgb(0xFF, 0xFF, 0xFF),
                stroke: stroke_rgb(0x33, 0x41, 0x55, 1.0),
                geoms: dog_ear_geoms(0.24),
                label: "Data",
            }),
            build_master(MasterSpec {
                id: 612,
                pack,
                name: "Message",
                prompt: "BPMN message envelope",
                w: 0.95,
                h: 0.65,
                fill: fill_rgb(0xFF, 0xFF, 0xFF),
                stroke: stroke_rgb(0x33, 0x41, 0x55, 1.0),
                geoms: vec![
                    GeomSection::unit_rect(),
                    detail_sec(
                        1,
                        vec![
                            GeomRow::RelMoveTo { x: 0.0, y: 1.0 },
                            GeomRow::RelLineTo { x: 0.5, y: 0.48 },
                            GeomRow::RelLineTo { x: 1.0, y: 1.0 },
                        ],
                    ),
                ],
                label: "",
            }),
        ],
        media: Vec::new(),
    }
}

// ── Pack 8: Floor Plan & Architecture (10 masters) ───────────────────────────

fn floor_plan_stencil() -> Stencil {
    let pack = "floorplan";
    let k = 0.552_284_749_830_793_6;
    let arch_stroke = || stroke_rgb(0x1E, 0x29, 0x3B, 1.0);
    let furn_fill = || fill_rgb(0xF8, 0xFA, 0xFC);

    // 1. Structural Wall Segment with architectural diagonal hatch.
    let mut wall = build_master(MasterSpec {
        id: 701,
        pack,
        name: "Wall Segment",
        prompt: "Structural architectural wall segment",
        w: 2.5,
        h: 0.2,
        fill: Fill::Hatch {
            pattern: HatchPattern::Diag45,
            fg: Color::rgb(0x47, 0x55, 0x69),
            bg: Some(Color::rgb(0xE2, 0xE8, 0xF0)),
            spacing_in: 0.1,
        },
        stroke: stroke_rgb(0x0F, 0x17, 0x2A, 1.5),
        geoms: vec![GeomSection::unit_rect()],
        label: "",
    });
    if let Some(s) = wall.shapes.first_mut() {
        s.connection_points = vec![
            ConnectionPoint { ix: Some(0), name: None, x: 0.0, y: 0.1, dir_x: -1.0, dir_y: 0.0, kind: 2, del: false },
            ConnectionPoint { ix: Some(1), name: None, x: 2.5, y: 0.1, dir_x: 1.0, dir_y: 0.0, kind: 2, del: false },
            ConnectionPoint { ix: Some(2), name: None, x: 1.25, y: 0.2, dir_x: 0.0, dir_y: 1.0, kind: 2, del: false },
            ConnectionPoint { ix: Some(3), name: None, x: 1.25, y: 0.0, dir_x: 0.0, dir_y: -1.0, kind: 2, del: false },
        ];
    }

    // 2. Single Door Swing (wall jambs + door leaf + 90° quarter-circle swing arc).
    let single_door = build_master(MasterSpec {
        id: 702,
        pack,
        name: "Single Door Swing",
        prompt: "Single architectural hinged door with 90-degree swing arc",
        w: 0.9,
        h: 0.9,
        fill: Fill::None,
        stroke: arch_stroke(),
        geoms: vec![
            // Door leaf panel along left edge (hinge at bottom-left (0, 0.08)).
            closed_sec(0, rel_rect(0.0, 0.08, 0.08, 1.0)),
            // 90° quarter-circle swing arc + threshold jamb ticks.
            detail_sec(
                1,
                vec![
                    GeomRow::RelMoveTo { x: 0.04, y: 1.0 },
                    GeomRow::RelCubBezTo {
                        x: 1.0,
                        y: 0.08,
                        a: 0.04 + 0.96 * k,
                        b: 1.0,
                        c: 1.0,
                        d: 0.08 + 0.92 * k,
                    },
                    GeomRow::RelMoveTo { x: 0.0, y: 0.0 },
                    GeomRow::RelLineTo { x: 0.0, y: 0.14 },
                    GeomRow::RelMoveTo { x: 1.0, y: 0.0 },
                    GeomRow::RelLineTo { x: 1.0, y: 0.14 },
                ],
            ),
        ],
        label: "",
    });

    // 3. Double Door (twin opposing leaves + twin quarter-circle swing arcs).
    let double_door = build_master(MasterSpec {
        id: 703,
        pack,
        name: "Double Door",
        prompt: "Double architectural hinged door with symmetric swing arcs",
        w: 1.8,
        h: 0.9,
        fill: Fill::None,
        stroke: arch_stroke(),
        geoms: vec![
            closed_sec(
                0,
                vec![
                    // Left leaf
                    GeomRow::RelMoveTo { x: 0.0, y: 0.08 },
                    GeomRow::RelLineTo { x: 0.04, y: 0.08 },
                    GeomRow::RelLineTo { x: 0.04, y: 1.0 },
                    GeomRow::RelLineTo { x: 0.0, y: 1.0 },
                    GeomRow::RelLineTo { x: 0.0, y: 0.08 },
                    // Right leaf
                    GeomRow::RelMoveTo { x: 0.96, y: 0.08 },
                    GeomRow::RelLineTo { x: 1.0, y: 0.08 },
                    GeomRow::RelLineTo { x: 1.0, y: 1.0 },
                    GeomRow::RelLineTo { x: 0.96, y: 1.0 },
                    GeomRow::RelLineTo { x: 0.96, y: 0.08 },
                ],
            ),
            detail_sec(
                1,
                vec![
                    // Left swing arc to center
                    GeomRow::RelMoveTo { x: 0.02, y: 1.0 },
                    GeomRow::RelCubBezTo {
                        x: 0.5,
                        y: 0.08,
                        a: 0.02 + 0.48 * k,
                        b: 1.0,
                        c: 0.5,
                        d: 0.08 + 0.92 * k,
                    },
                    // Right swing arc to center
                    GeomRow::RelMoveTo { x: 0.98, y: 1.0 },
                    GeomRow::RelCubBezTo {
                        x: 0.5,
                        y: 0.08,
                        a: 0.98 - 0.48 * k,
                        b: 1.0,
                        c: 0.5,
                        d: 0.08 + 0.92 * k,
                    },
                ],
            ),
        ],
        label: "",
    });

    // 4. Window (architectural glazed wall opening).
    let window = build_master(MasterSpec {
        id: 704,
        pack,
        name: "Window",
        prompt: "Architectural double-glazed window opening",
        w: 1.4,
        h: 0.22,
        fill: fill_rgb(0xE0, 0xF2, 0xFE),
        stroke: arch_stroke(),
        geoms: vec![
            GeomSection::unit_rect(),
            detail_sec(
                1,
                vec![
                    // Double glazing panes + end mullions
                    GeomRow::RelMoveTo { x: 0.0, y: 0.36 },
                    GeomRow::RelLineTo { x: 1.0, y: 0.36 },
                    GeomRow::RelMoveTo { x: 0.0, y: 0.64 },
                    GeomRow::RelLineTo { x: 1.0, y: 0.64 },
                    GeomRow::RelMoveTo { x: 0.06, y: 0.0 },
                    GeomRow::RelLineTo { x: 0.06, y: 1.0 },
                    GeomRow::RelMoveTo { x: 0.94, y: 0.0 },
                    GeomRow::RelLineTo { x: 0.94, y: 1.0 },
                ],
            ),
        ],
        label: "",
    });

    // 5. Office Desk (workstation surface with monitor & keyboard silhouette).
    let desk = build_master(MasterSpec {
        id: 705,
        pack,
        name: "Office Desk",
        prompt: "Office workstation desk with monitor footprint",
        w: 1.6,
        h: 0.85,
        fill: furn_fill(),
        stroke: arch_stroke(),
        geoms: vec![
            closed_sec(0, rounded_rect_rows(0.03, 0.06)),
            detail_sec(
                1,
                vec![
                    // Monitor bar near back edge
                    GeomRow::RelMoveTo { x: 0.30, y: 0.82 },
                    GeomRow::RelLineTo { x: 0.70, y: 0.82 },
                    GeomRow::RelLineTo { x: 0.70, y: 0.72 },
                    GeomRow::RelLineTo { x: 0.30, y: 0.72 },
                    GeomRow::RelLineTo { x: 0.30, y: 0.82 },
                    // Keyboard outline
                    GeomRow::RelMoveTo { x: 0.34, y: 0.34 },
                    GeomRow::RelLineTo { x: 0.66, y: 0.34 },
                    GeomRow::RelLineTo { x: 0.66, y: 0.18 },
                    GeomRow::RelLineTo { x: 0.34, y: 0.18 },
                    GeomRow::RelLineTo { x: 0.34, y: 0.34 },
                ],
            ),
        ],
        label: "Desk",
    });

    // 6. Conference Table (rounded meeting table with 6 chair seat ticks).
    let conf_table = build_master(MasterSpec {
        id: 706,
        pack,
        name: "Conference Table",
        prompt: "Meeting room conference table with seating positions",
        w: 2.6,
        h: 1.2,
        fill: furn_fill(),
        stroke: arch_stroke(),
        geoms: vec![
            closed_sec(0, rounded_rect_rows(0.14, 0.28)),
            detail_sec(
                1,
                vec![
                    // Top 3 seating markers
                    GeomRow::RelMoveTo { x: 0.22, y: 1.0 },
                    GeomRow::RelLineTo { x: 0.34, y: 1.0 },
                    GeomRow::RelMoveTo { x: 0.44, y: 1.0 },
                    GeomRow::RelLineTo { x: 0.56, y: 1.0 },
                    GeomRow::RelMoveTo { x: 0.66, y: 1.0 },
                    GeomRow::RelLineTo { x: 0.78, y: 1.0 },
                    // Center cable grommet rectangle
                    GeomRow::RelMoveTo { x: 0.36, y: 0.44 },
                    GeomRow::RelLineTo { x: 0.64, y: 0.44 },
                    GeomRow::RelLineTo { x: 0.64, y: 0.56 },
                    GeomRow::RelLineTo { x: 0.36, y: 0.56 },
                    GeomRow::RelLineTo { x: 0.36, y: 0.44 },
                ],
            ),
        ],
        label: "Conference",
    });

    // 7. Chair (task chair plan view: seat cushion + curved backrest).
    let chair = build_master(MasterSpec {
        id: 707,
        pack,
        name: "Chair",
        prompt: "Office task chair floor-plan footprint",
        w: 0.6,
        h: 0.6,
        fill: furn_fill(),
        stroke: arch_stroke(),
        geoms: vec![
            closed_sec(0, rounded_rect_rows(0.18, 0.18)),
            detail_sec(
                1,
                vec![
                    // Backrest band along top
                    GeomRow::RelMoveTo { x: 0.14, y: 0.78 },
                    GeomRow::RelCubBezTo { x: 0.86, y: 0.78, a: 0.32, b: 0.92, c: 0.68, d: 0.92 },
                ],
            ),
        ],
        label: "",
    });

    // 8. Server Rack Footprint (42U data-center cabinet plan view).
    let mut rack = build_master(MasterSpec {
        id: 708,
        pack,
        name: "Server Rack Footprint",
        prompt: "42U data-center server cabinet floor-plan footprint",
        w: 0.85,
        h: 1.15,
        fill: fill_rgb(0xF1, 0xF5, 0xF9),
        stroke: stroke_rgb(0x0F, 0x17, 0x2A, 1.2),
        geoms: vec![
            GeomSection::unit_rect(),
            detail_sec(
                1,
                vec![
                    // Diagonal X footprint + front perforated door band
                    GeomRow::RelMoveTo { x: 0.0, y: 0.12 },
                    GeomRow::RelLineTo { x: 1.0, y: 0.12 },
                    GeomRow::RelMoveTo { x: 0.0, y: 0.12 },
                    GeomRow::RelLineTo { x: 1.0, y: 1.0 },
                    GeomRow::RelMoveTo { x: 1.0, y: 0.12 },
                    GeomRow::RelLineTo { x: 0.0, y: 1.0 },
                ],
            ),
        ],
        label: "Rack",
    });
    if let Some(s) = rack.shapes.first_mut() {
        s.properties.push(ShapeProperty {
            name: "RackUnits".into(),
            label: "Rack Units".into(),
            prop_type: PropType::String,
            value: "42U".into(),
            ..Default::default()
        });
    }

    // 9. Staircase (architectural stair flight with treads and UP direction arrow).
    let staircase = build_master(MasterSpec {
        id: 709,
        pack,
        name: "Staircase",
        prompt: "Architectural staircase flight with treads and direction arrow",
        w: 2.2,
        h: 1.0,
        fill: fill_rgb(0xFF, 0xFF, 0xFF),
        stroke: arch_stroke(),
        geoms: vec![
            GeomSection::unit_rect(),
            detail_sec(
                1,
                vec![
                    // 7 stair treads
                    GeomRow::RelMoveTo { x: 0.125, y: 0.0 },
                    GeomRow::RelLineTo { x: 0.125, y: 1.0 },
                    GeomRow::RelMoveTo { x: 0.25, y: 0.0 },
                    GeomRow::RelLineTo { x: 0.25, y: 1.0 },
                    GeomRow::RelMoveTo { x: 0.375, y: 0.0 },
                    GeomRow::RelLineTo { x: 0.375, y: 1.0 },
                    GeomRow::RelMoveTo { x: 0.50, y: 0.0 },
                    GeomRow::RelLineTo { x: 0.50, y: 1.0 },
                    GeomRow::RelMoveTo { x: 0.625, y: 0.0 },
                    GeomRow::RelLineTo { x: 0.625, y: 1.0 },
                    GeomRow::RelMoveTo { x: 0.75, y: 0.0 },
                    GeomRow::RelLineTo { x: 0.75, y: 1.0 },
                    GeomRow::RelMoveTo { x: 0.875, y: 0.0 },
                    GeomRow::RelLineTo { x: 0.875, y: 1.0 },
                    // Center walk-line and arrow chevron
                    GeomRow::RelMoveTo { x: 0.08, y: 0.5 },
                    GeomRow::RelLineTo { x: 0.92, y: 0.5 },
                    GeomRow::RelMoveTo { x: 0.82, y: 0.66 },
                    GeomRow::RelLineTo { x: 0.92, y: 0.5 },
                    GeomRow::RelLineTo { x: 0.82, y: 0.34 },
                ],
            ),
        ],
        label: "",
    });

    // 10. Live Dimension Line (genuine 1D dimension shape with live ShapeSheet `<fld>`).
    let dim_shape = build_dimension_master_shape(1, 2.0, 0.35);
    let dim_master = Master {
        id: 710,
        name: "Dimension Line".into(),
        prompt: "Live architectural dimension line with scale-aware measurement".into(),
        unique_id: format!("officina:builtin:{pack}:Dimension Line"),
        master_type: MasterType::Normal,
        shapes: vec![dim_shape],
        root_shapes: vec![1],
        icon_png: None,
    };

    Stencil {
        name: "Floor Plan & Architecture".into(),
        theme: Theme::default(),
        masters: vec![
            wall,
            single_door,
            double_door,
            window,
            desk,
            conf_table,
            chair,
            rack,
            staircase,
            dim_master,
        ],
        media: Vec::new(),
    }
}

// ── Pack 9: UI Wireframe & Mobile (10 masters) ───────────────────────────────

fn ui_wireframe_stencil() -> Stencil {
    let pack = "wireframe";
    let ui_border = || stroke_rgb(0x47, 0x55, 0x69, 1.0);
    let ui_surface = || fill_rgb(0xFF, 0xFF, 0xFF);

    Stencil {
        name: "UI Wireframe & Mobile".into(),
        theme: Theme::default(),
        masters: vec![
            // 1. Browser Window
            build_master(MasterSpec {
                id: 801,
                pack,
                name: "Browser Window",
                prompt: "Desktop web browser wireframe chrome",
                w: 3.6,
                h: 2.4,
                fill: ui_surface(),
                stroke: ui_border(),
                geoms: vec![
                    closed_sec(0, rounded_rect_rows(0.025, 0.038)),
                    detail_sec(
                        1,
                        vec![
                            // Top chrome bar divider
                            GeomRow::RelMoveTo { x: 0.0, y: 0.86 },
                            GeomRow::RelLineTo { x: 1.0, y: 0.86 },
                            // Traffic-light window dots
                            GeomRow::Ellipse { x: 0.16, y: 2.23, a: 0.20, b: 2.23, c: 0.16, d: 2.27 },
                            GeomRow::Ellipse { x: 0.30, y: 2.23, a: 0.34, b: 2.23, c: 0.30, d: 2.27 },
                            GeomRow::Ellipse { x: 0.44, y: 2.23, a: 0.48, b: 2.23, c: 0.44, d: 2.27 },
                            // URL address bar box
                            GeomRow::RelMoveTo { x: 0.18, y: 0.89 },
                            GeomRow::RelLineTo { x: 0.88, y: 0.89 },
                            GeomRow::RelLineTo { x: 0.88, y: 0.96 },
                            GeomRow::RelLineTo { x: 0.18, y: 0.96 },
                            GeomRow::RelLineTo { x: 0.18, y: 0.89 },
                        ],
                    ),
                ],
                label: "",
            }),
            // 2. Mobile Frame
            build_master(MasterSpec {
                id: 802,
                pack,
                name: "Mobile Frame",
                prompt: "Smartphone device wireframe bezel",
                w: 1.55,
                h: 3.0,
                fill: ui_surface(),
                stroke: stroke_rgb(0x1E, 0x29, 0x3B, 1.4),
                geoms: vec![
                    closed_sec(0, rounded_rect_rows(0.12, 0.06)),
                    detail_sec(
                        1,
                        vec![
                            // Inner screen viewport
                            GeomRow::RelMoveTo { x: 0.06, y: 0.08 },
                            GeomRow::RelLineTo { x: 0.94, y: 0.08 },
                            GeomRow::RelLineTo { x: 0.94, y: 0.91 },
                            GeomRow::RelLineTo { x: 0.06, y: 0.91 },
                            GeomRow::RelLineTo { x: 0.06, y: 0.08 },
                            // Speaker notch pill
                            GeomRow::RelMoveTo { x: 0.38, y: 0.95 },
                            GeomRow::RelLineTo { x: 0.62, y: 0.95 },
                            // Home indicator bar
                            GeomRow::RelMoveTo { x: 0.34, y: 0.04 },
                            GeomRow::RelLineTo { x: 0.66, y: 0.04 },
                        ],
                    ),
                ],
                label: "",
            }),
            // 3. Primary Button
            build_master(MasterSpec {
                id: 803,
                pack,
                name: "Primary Button",
                prompt: "Primary call-to-action UI button",
                w: 1.25,
                h: 0.42,
                fill: fill_rgb(0x25, 0x63, 0xEB),
                stroke: stroke_rgb(0x1D, 0x4E, 0xD8, 1.0),
                geoms: vec![closed_sec(0, rounded_rect_rows(0.10, 0.28))],
                label: "Button",
            }),
            // 4. Text Input
            build_master(MasterSpec {
                id: 804,
                pack,
                name: "Text Input",
                prompt: "Form text input field",
                w: 2.1,
                h: 0.42,
                fill: ui_surface(),
                stroke: stroke_rgb(0x94, 0xA3, 0xB8, 1.0),
                geoms: vec![closed_sec(0, rounded_rect_rows(0.05, 0.22))],
                label: "Enter text...",
            }),
            // 5. Modal Dialog
            build_master(MasterSpec {
                id: 805,
                pack,
                name: "Modal Dialog",
                prompt: "Overlay modal dialog card",
                w: 2.6,
                h: 1.75,
                fill: ui_surface(),
                stroke: stroke_rgb(0x33, 0x41, 0x55, 1.1),
                geoms: vec![
                    closed_sec(0, rounded_rect_rows(0.04, 0.06)),
                    detail_sec(
                        1,
                        vec![
                            // Header separator
                            GeomRow::RelMoveTo { x: 0.0, y: 0.78 },
                            GeomRow::RelLineTo { x: 1.0, y: 0.78 },
                            // Close 'x' icon top-right
                            GeomRow::RelMoveTo { x: 0.90, y: 0.85 },
                            GeomRow::RelLineTo { x: 0.95, y: 0.93 },
                            GeomRow::RelMoveTo { x: 0.90, y: 0.93 },
                            GeomRow::RelLineTo { x: 0.95, y: 0.85 },
                            // Footer separator + confirm button outline
                            GeomRow::RelMoveTo { x: 0.0, y: 0.24 },
                            GeomRow::RelLineTo { x: 1.0, y: 0.24 },
                            GeomRow::RelMoveTo { x: 0.68, y: 0.06 },
                            GeomRow::RelLineTo { x: 0.94, y: 0.06 },
                            GeomRow::RelLineTo { x: 0.94, y: 0.18 },
                            GeomRow::RelLineTo { x: 0.68, y: 0.18 },
                            GeomRow::RelLineTo { x: 0.68, y: 0.06 },
                        ],
                    ),
                ],
                label: "Modal Title",
            }),
            // 6. Content Card
            build_master(MasterSpec {
                id: 806,
                pack,
                name: "Content Card",
                prompt: "Wireframe content card with media placeholder",
                w: 1.9,
                h: 2.1,
                fill: ui_surface(),
                stroke: ui_border(),
                geoms: vec![
                    closed_sec(0, rounded_rect_rows(0.05, 0.045)),
                    detail_sec(
                        1,
                        vec![
                            // Top image placeholder with diagonal X
                            GeomRow::RelMoveTo { x: 0.0, y: 0.50 },
                            GeomRow::RelLineTo { x: 1.0, y: 0.50 },
                            GeomRow::RelMoveTo { x: 0.0, y: 0.50 },
                            GeomRow::RelLineTo { x: 1.0, y: 1.0 },
                            GeomRow::RelMoveTo { x: 1.0, y: 0.50 },
                            GeomRow::RelLineTo { x: 0.0, y: 1.0 },
                            // Skeleton text bars
                            GeomRow::RelMoveTo { x: 0.10, y: 0.34 },
                            GeomRow::RelLineTo { x: 0.72, y: 0.34 },
                            GeomRow::RelMoveTo { x: 0.10, y: 0.22 },
                            GeomRow::RelLineTo { x: 0.88, y: 0.22 },
                            GeomRow::RelMoveTo { x: 0.10, y: 0.12 },
                            GeomRow::RelLineTo { x: 0.60, y: 0.12 },
                        ],
                    ),
                ],
                label: "",
            }),
            // 7. Sidebar Nav
            build_master(MasterSpec {
                id: 807,
                pack,
                name: "Sidebar Nav",
                prompt: "Vertical application navigation sidebar",
                w: 1.15,
                h: 2.6,
                fill: fill_rgb(0xF8, 0xFA, 0xFC),
                stroke: ui_border(),
                geoms: vec![
                    GeomSection::unit_rect(),
                    detail_sec(
                        1,
                        vec![
                            // Active item highlight box
                            GeomRow::RelMoveTo { x: 0.10, y: 0.78 },
                            GeomRow::RelLineTo { x: 0.90, y: 0.78 },
                            GeomRow::RelLineTo { x: 0.90, y: 0.88 },
                            GeomRow::RelLineTo { x: 0.10, y: 0.88 },
                            GeomRow::RelLineTo { x: 0.10, y: 0.78 },
                            // Menu item lines
                            GeomRow::RelMoveTo { x: 0.16, y: 0.68 },
                            GeomRow::RelLineTo { x: 0.78, y: 0.68 },
                            GeomRow::RelMoveTo { x: 0.16, y: 0.56 },
                            GeomRow::RelLineTo { x: 0.72, y: 0.56 },
                            GeomRow::RelMoveTo { x: 0.16, y: 0.44 },
                            GeomRow::RelLineTo { x: 0.80, y: 0.44 },
                            GeomRow::RelMoveTo { x: 0.16, y: 0.32 },
                            GeomRow::RelLineTo { x: 0.64, y: 0.32 },
                        ],
                    ),
                ],
                label: "",
            }),
            // 8. User Avatar
            build_master(MasterSpec {
                id: 808,
                pack,
                name: "User Avatar",
                prompt: "Circular user profile avatar placeholder",
                w: 0.65,
                h: 0.65,
                fill: fill_rgb(0xE2, 0xE8, 0xF0),
                stroke: ui_border(),
                geoms: vec![
                    GeomSection::unit_ellipse(0.65, 0.65),
                    detail_sec(
                        1,
                        vec![
                            // Head circle
                            GeomRow::Ellipse { x: 0.325, y: 0.42, a: 0.435, b: 0.42, c: 0.325, d: 0.53 },
                            // Shoulders arc
                            GeomRow::RelMoveTo { x: 0.20, y: 0.16 },
                            GeomRow::RelCubBezTo { x: 0.80, y: 0.16, a: 0.28, b: 0.40, c: 0.72, d: 0.40 },
                        ],
                    ),
                ],
                label: "",
            }),
            // 9. Chart Widget
            build_master(MasterSpec {
                id: 809,
                pack,
                name: "Chart Widget",
                prompt: "Dashboard analytics bar chart widget",
                w: 2.2,
                h: 1.45,
                fill: ui_surface(),
                stroke: ui_border(),
                geoms: vec![
                    closed_sec(0, rounded_rect_rows(0.04, 0.06)),
                    detail_sec(
                        1,
                        vec![
                            // Axes
                            GeomRow::RelMoveTo { x: 0.12, y: 0.86 },
                            GeomRow::RelLineTo { x: 0.12, y: 0.16 },
                            GeomRow::RelLineTo { x: 0.90, y: 0.16 },
                            // 4 ascending bar columns
                            GeomRow::RelMoveTo { x: 0.20, y: 0.16 },
                            GeomRow::RelLineTo { x: 0.20, y: 0.44 },
                            GeomRow::RelLineTo { x: 0.30, y: 0.44 },
                            GeomRow::RelLineTo { x: 0.30, y: 0.16 },
                            GeomRow::RelMoveTo { x: 0.38, y: 0.16 },
                            GeomRow::RelLineTo { x: 0.38, y: 0.64 },
                            GeomRow::RelLineTo { x: 0.48, y: 0.64 },
                            GeomRow::RelLineTo { x: 0.48, y: 0.16 },
                            GeomRow::RelMoveTo { x: 0.56, y: 0.16 },
                            GeomRow::RelLineTo { x: 0.56, y: 0.52 },
                            GeomRow::RelLineTo { x: 0.66, y: 0.52 },
                            GeomRow::RelLineTo { x: 0.66, y: 0.16 },
                            GeomRow::RelMoveTo { x: 0.74, y: 0.16 },
                            GeomRow::RelLineTo { x: 0.74, y: 0.80 },
                            GeomRow::RelLineTo { x: 0.84, y: 0.80 },
                            GeomRow::RelLineTo { x: 0.84, y: 0.16 },
                        ],
                    ),
                ],
                label: "",
            }),
            // 10. Toggle Switch
            build_master(MasterSpec {
                id: 810,
                pack,
                name: "Toggle Switch",
                prompt: "On/off pill toggle switch control",
                w: 0.68,
                h: 0.36,
                fill: fill_rgb(0x25, 0x63, 0xEB),
                stroke: stroke_rgb(0x1D, 0x4E, 0xD8, 1.0),
                geoms: vec![
                    closed_sec(0, rounded_rect_rows(0.26, 0.50)),
                    detail_sec(
                        1,
                        vec![GeomRow::Ellipse { x: 0.50, y: 0.18, a: 0.63, b: 0.18, c: 0.50, d: 0.31 }],
                    ),
                ],
                label: "",
            }),
        ],
        media: Vec::new(),
    }
}

/// Ensures `master` is embedded in `doc.masters` and instantiates a new shape
/// (or grouped shape subtree) on `doc.pages[page_idx]` centered at `(pin_x, pin_y)`.
pub fn instantiate_master(
    doc: &mut Diagram,
    page_idx: usize,
    master: &Master,
    pin_x: f64,
    pin_y: f64,
) -> Option<ShapeId> {
    if page_idx >= doc.pages.len() || !pin_x.is_finite() || !pin_y.is_finite() {
        return None;
    }
    let root = master.root_shape()?.clone();
    let master_id = if let Some(existing) = doc.masters.iter().find(|m| {
        if !master.unique_id.is_empty() {
            m.unique_id == master.unique_id
        } else {
            m.unique_id.is_empty() && m.id == master.id && m.name == master.name
        }
    }) {
        existing.id
    } else {
        let next_id = doc.alloc_id();
        let mut m = master.clone();
        m.id = next_id;
        doc.masters.push(m);
        next_id
    };

    let mut visited = HashSet::new();
    let mut extra_children: Vec<Shape> = Vec::new();
    let mut inst = clone_master_subtree(doc, master, &root, master_id, 0, &mut visited, &mut extra_children);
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
    let sid = inst.id;
    let page = &mut doc.pages[page_idx];
    for child in extra_children {
        let cid = child.id;
        match page.shapes.binary_search_by_key(&cid, |s| s.id) {
            Ok(pos) => page.shapes[pos] = child,
            Err(pos) => page.shapes.insert(pos, child),
        }
    }
    page.add_shape(inst);
    Some(sid)
}

fn clone_master_subtree(
    doc: &mut Diagram,
    master: &Master,
    orig: &Shape,
    master_id: u32,
    depth: usize,
    visited: &mut HashSet<ShapeId>,
    out_children: &mut Vec<Shape>,
) -> Shape {
    let sid = doc.alloc_id();
    let mut inst = orig.clone();
    inst.id = sid;
    inst.master_id = Some(master_id);
    inst.master_shape_id = Some(orig.id);
    inst.children.clear();

    if depth < MAX_GROUP_DEPTH && !orig.children.is_empty() && visited.insert(orig.id) {
        let mut new_children = Vec::with_capacity(orig.children.len());
        for &cid in &orig.children {
            if let Some(orig_child) = master.find_shape(cid) {
                let cloned = clone_master_subtree(
                    doc,
                    master,
                    orig_child,
                    master_id,
                    depth + 1,
                    visited,
                    out_children,
                );
                new_children.push(cloned.id);
                out_children.push(cloned);
            }
        }
        inst.children = new_children;
    }
    inst
}
