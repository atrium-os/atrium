//! Built-in stencils and master instantiation (`docs/spec/officina-diagram.md` §5.6, D2).
//!
//! Provides master instantiation onto a page and a starter built-in Basic/Flowchart
//! stencil pack. D2 expands this to all 7 built-in stencil packs.

use crate::model::{
    default_box_ports, Color, Diagram, Fill, GeomRow, GeomSection, Master, MasterType, Shape,
    ShapeId, ShapeStyle, Stencil, Stroke, Theme,
};

/// Returns the built-in stencil packs shipped with Officina Diagram.
pub fn builtin_stencils() -> Vec<Stencil> {
    vec![basic_shapes_stencil(), flowchart_stencil()]
}

fn starter_master(id: u32, name: &str, w: f64, h: f64, rows: Vec<GeomRow>) -> Master {
    let mut s = Shape::new_rect(1, 0.0, 0.0, w, h);
    s.name = name.into();
    s.geoms = vec![GeomSection { ix: 0, rows, ..Default::default() }];
    s.style = ShapeStyle {
        fill: Some(Fill::Solid(Color::rgb(0xE8, 0xF0, 0xFE))),
        stroke: Some(Stroke { color: Some(Color::rgb(0x1A, 0x73, 0xE8)), width_pt: 1.0, ..Default::default() }),
        ..Default::default()
    };
    s.connection_points = default_box_ports(w, h);
    Master {
        id,
        name: name.into(),
        prompt: String::new(),
        unique_id: format!("officina:builtin:{name}"),
        master_type: MasterType::Normal,
        shapes: vec![s],
        root_shapes: vec![1],
        icon_png: None,
    }
}

fn basic_shapes_stencil() -> Stencil {
    Stencil {
        name: "Basic Shapes".into(),
        theme: Theme::default(),
        masters: vec![
            starter_master(1, "Rectangle", 1.5, 1.0, GeomSection::unit_rect().rows),
            starter_master(
                2,
                "Rounded Rectangle",
                1.5,
                1.0,
                vec![GeomRow::Preset { name: "roundRect".into(), adj: vec![("adj".into(), 16_667)] }],
            ),
            starter_master(
                3,
                "Ellipse",
                1.5,
                1.0,
                vec![GeomRow::Ellipse { x: 0.75, y: 0.5, a: 1.5, b: 0.5, c: 0.75, d: 1.0 }],
            ),
            starter_master(
                4,
                "Diamond",
                1.5,
                1.0,
                vec![
                    GeomRow::RelMoveTo { x: 0.5, y: 0.0 },
                    GeomRow::RelLineTo { x: 1.0, y: 0.5 },
                    GeomRow::RelLineTo { x: 0.5, y: 1.0 },
                    GeomRow::RelLineTo { x: 0.0, y: 0.5 },
                    GeomRow::RelLineTo { x: 0.5, y: 0.0 },
                ],
            ),
        ],
        media: Vec::new(),
    }
}

fn flowchart_stencil() -> Stencil {
    Stencil {
        name: "Flowchart".into(),
        theme: Theme::default(),
        masters: vec![
            starter_master(101, "Process", 1.5, 0.9, GeomSection::unit_rect().rows),
            starter_master(
                102,
                "Decision",
                1.5,
                1.0,
                vec![
                    GeomRow::RelMoveTo { x: 0.5, y: 0.0 },
                    GeomRow::RelLineTo { x: 1.0, y: 0.5 },
                    GeomRow::RelLineTo { x: 0.5, y: 1.0 },
                    GeomRow::RelLineTo { x: 0.0, y: 0.5 },
                    GeomRow::RelLineTo { x: 0.5, y: 0.0 },
                ],
            ),
            starter_master(
                103,
                "Terminator",
                1.5,
                0.75,
                vec![GeomRow::Preset { name: "flowChartTerminator".into(), adj: vec![] }],
            ),
            starter_master(
                104,
                "Data",
                1.5,
                0.9,
                vec![
                    GeomRow::RelMoveTo { x: 0.15, y: 0.0 },
                    GeomRow::RelLineTo { x: 1.0, y: 0.0 },
                    GeomRow::RelLineTo { x: 0.85, y: 1.0 },
                    GeomRow::RelLineTo { x: 0.0, y: 1.0 },
                    GeomRow::RelLineTo { x: 0.15, y: 0.0 },
                ],
            ),
        ],
        media: Vec::new(),
    }
}

/// Ensures `master` is embedded in `doc.masters` and instantiates a new shape
/// instance on `doc.pages[page_idx]` centered at `(pin_x, pin_y)`.
pub fn instantiate_master(
    doc: &mut Diagram,
    page_idx: usize,
    master: &Master,
    pin_x: f64,
    pin_y: f64,
) -> Option<ShapeId> {
    if page_idx >= doc.pages.len() {
        return None;
    }
    let root = master.root_shape()?.clone();
    let master_id = if let Some(existing) = doc.masters.iter().find(|m| {
        (!master.unique_id.is_empty() && m.unique_id == master.unique_id) || m.id == master.id
    }) {
        existing.id
    } else {
        let next_id = doc.alloc_id();
        let mut m = master.clone();
        m.id = next_id;
        doc.masters.push(m);
        next_id
    };
    let sid = doc.alloc_id();
    let mut inst = root;
    inst.id = sid;
    inst.master_id = Some(master_id);
    inst.master_shape_id = Some(master.root_shapes[0]);
    inst.xform.pin_x = pin_x;
    inst.xform.pin_y = pin_y;
    doc.pages[page_idx].add_shape(inst);
    Some(sid)
}
