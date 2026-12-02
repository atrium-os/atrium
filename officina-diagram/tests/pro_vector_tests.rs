//! Wave 5 Track 1 (`vector-pro-engine`) comprehensive integration tests:
//! 1. 2D Boolean shape operations (`Union`, `Subtract`, `Intersect`, `Exclude`, `Fragment`)
//!    with exact area conservation, compound/concave/disjoint/touching/rotated edge cases,
//!    atomic Undo/Redo, and hostile bounds.
//! 2. Freehand cubic Bézier fitting (circle, S-curve, straight-line collapse, NaN/100k rejection)
//!    and interactive vertex path editing (extract, move anchor/Ctrl1/Ctrl2, insert, delete, Undo/Redo).
//! 3. Live architectural / engineering dimension lines across all units, kinds, custom
//!    `DrawingScale`/`PageScale`, and live endpoint reactivity.
//! 4. All 9 clean-room built-in stencil packs including Floor Plan & Architecture and
//!    UI Wireframe & Mobile instantiating and rendering cleanly to SVG.

use std::f64::consts::{FRAC_PI_4, PI, TAU};

use officina_core::history::History;
use officina_diagram::boolean::{
    boolean_polygons, boolean_shapes_ops, extract_shape_rings_page, polygon_area, BoolOp,
    BooleanError, MAX_BOOL_SHAPES, MAX_BOOL_VERTICES,
};
use officina_diagram::dimension::{
    create_dimension_line_ops, format_dimension_length, sync_dimension_geometry, DimensionKind,
    DimensionUnit, CELL_DIM_UNIT,
};
use officina_diagram::draw::{draw_page, DrawItem, DrawOptions};
use officina_diagram::geom::{flatten_rings, lower_shape_geoms, shape_to_parent, PathStep};
use officina_diagram::model::{
    Cell, Color, Diagram, Fill, GeomRow, GeomSection, Shape, ShapeId, ShapeProperty, Stroke,
};
use officina_diagram::native::{read_stencil, write_stencil};
use officina_diagram::path_edit::{
    delete_vertex_ops, extract_editable_vertices, fit_freehand_to_shape_ops, insert_vertex_ops,
    move_vertex_ops, HandleKind, PathEditError, MAX_FREEHAND_POINTS,
};
use officina_diagram::shapesheet::{recalc_page, resolve_shape_fields};
use officina_diagram::stencils::{
    builtin_stencils, find_builtin_stencil, instantiate_master, BUILTIN_STENCIL_NAMES,
};
use officina_diagram::svg::write_page_svg;
use officina_diagram::units::Unit;
use officina_text::layout::FixedFonts;

fn make_circle_shape(id: ShapeId, cx: f64, cy: f64, r: f64) -> Shape {
    let w = r * 2.0;
    let h = r * 2.0;
    let mut s = Shape::new_rect(id, cx - r, cy - r, w, h);
    s.geoms = vec![GeomSection::unit_ellipse(w, h)];
    s
}

fn shape_area_on_page(doc: &Diagram, page_idx: usize, shape_id: ShapeId) -> f64 {
    let page = &doc.pages[page_idx];
    let (rings, _) = extract_shape_rings_page(doc, page, shape_id).expect("extract rings");
    polygon_area(&rings)
}

// ── 1. 2D Boolean Shape Operations ───────────────────────────────────────────

#[test]
fn boolean_all_five_ops_overlapping_rectangles_exact_area_and_undo() {
    let mut base = Diagram::new();
    base.next_id = 100;
    // A = [1..4] x [1..4] (area = 9.0)
    // B = [2.5..5.5] x [2..5] (area = 9.0)
    // A ∩ B = [2.5..4] x [2..4] (area = 1.5 * 2.0 = 3.0)
    // A ∪ B = 15.0, A \ B = 6.0, A ⊕ B = 12.0
    let mut a = Shape::new_rect(1, 1.0, 1.0, 3.0, 3.0);
    a.style.fill = Some(Fill::Solid(Color::rgb(0x25, 0x63, 0xEB)));
    a.layer_members = vec![7];
    a.properties.push(ShapeProperty {
        name: "Owner".into(),
        value: "Primary".into(),
        ..Default::default()
    });
    let b = Shape::new_rect(2, 2.5, 2.0, 3.0, 3.0);
    base.pages[0].add_shape(a);
    base.pages[0].add_shape(b);

    let area_a = shape_area_on_page(&base, 0, 1);
    let area_b = shape_area_on_page(&base, 0, 2);
    assert!((area_a - 9.0).abs() < 1e-6);
    assert!((area_b - 9.0).abs() < 1e-6);

    let run_single = |op: BoolOp| -> (Diagram, ShapeId, f64) {
        let mut doc = base.clone();
        let mut hist = History::new();
        let ops = boolean_shapes_ops(&doc, 0, &[1, 2], op).expect("boolean op");
        hist.run(&mut doc, "bool", ops);
        assert_eq!(doc.pages[0].top_level.len(), 1);
        let rid = doc.pages[0].top_level[0];
        let res_shape = doc.pages[0].shape(rid).expect("result shape");
        assert!(!res_shape.geoms[0].no_fill, "result must have NoFill=false");
        assert_eq!(res_shape.layer_members, vec![7], "inherits primary layer");
        assert_eq!(res_shape.properties.len(), 1, "inherits primary properties");
        assert_eq!(
            res_shape.style.fill,
            Some(Fill::Solid(Color::rgb(0x25, 0x63, 0xEB)))
        );
        // Tight bounding box: local rows are MoveTo/LineTo only.
        for row in &res_shape.geoms[0].rows {
            assert!(
                matches!(row, GeomRow::MoveTo { .. } | GeomRow::LineTo { .. }),
                "expected MoveTo/LineTo row, got {row:?}"
            );
        }
        let area = shape_area_on_page(&doc, 0, rid);

        // Verify atomic Undo/Redo round-trip!
        let after = doc.clone();
        hist.undo(&mut doc);
        assert_eq!(doc, base, "undo must restore exact pre-boolean Diagram");
        hist.redo(&mut doc);
        assert_eq!(doc, after, "redo must reproduce exact post-boolean Diagram");
        (doc, rid, area)
    };

    let (_, _, area_union) = run_single(BoolOp::Union);
    let (_, _, area_inter) = run_single(BoolOp::Intersect);
    let (_, _, area_sub) = run_single(BoolOp::Subtract);
    let (_, _, area_xor) = run_single(BoolOp::Exclude);

    assert!((area_union - 15.0).abs() < 1e-5, "union area {area_union}");
    assert!((area_inter - 3.0).abs() < 1e-5, "intersect area {area_inter}");
    assert!((area_sub - 6.0).abs() < 1e-5, "subtract area {area_sub}");
    assert!((area_xor - 12.0).abs() < 1e-5, "exclude area {area_xor}");

    // Exact area conservation identities:
    assert!(((area_union + area_inter) - (area_a + area_b)).abs() < 1e-5);
    assert!((area_sub - (area_a - area_inter)).abs() < 1e-5);
    assert!((area_xor - (area_union - area_inter)).abs() < 1e-5);

    // Fragment produces 3 non-overlapping regions summing to Area(A ∪ B).
    let mut frag_doc = base.clone();
    let mut hist = History::new();
    let fops = boolean_shapes_ops(&frag_doc, 0, &[1, 2], BoolOp::Fragment).expect("fragment");
    hist.run(&mut frag_doc, "fragment", fops);
    assert_eq!(frag_doc.pages[0].top_level.len(), 3);
    let mut frag_areas: Vec<f64> = frag_doc.pages[0]
        .top_level
        .iter()
        .map(|&sid| shape_area_on_page(&frag_doc, 0, sid))
        .collect();
    frag_areas.sort_by(|x, y| x.total_cmp(y));
    assert!((frag_areas[0] - 3.0).abs() < 1e-5);
    assert!((frag_areas[1] - 6.0).abs() < 1e-5);
    assert!((frag_areas[2] - 6.0).abs() < 1e-5);
    let frag_sum: f64 = frag_areas.iter().sum();
    assert!((frag_sum - area_union).abs() < 1e-5);

    hist.undo(&mut frag_doc);
    assert_eq!(frag_doc, base);
}

#[test]
fn boolean_overlapping_circles_area_conservation_and_three_crescent_lens_fragments() {
    let mut base = Diagram::new();
    base.next_id = 50;
    // Two unit-radius circles centered at (3, 3) and (4, 3): distance d = 1 = R.
    // Exact intersection lens area = 2*R^2*acos(d/(2R)) - (d/2)*sqrt(4R^2 - d^2)
    // = 2*(pi/3) - 0.5*sqrt(3) ≈ 1.2283696986.
    let c1 = make_circle_shape(10, 3.0, 3.0, 1.0);
    let c2 = make_circle_shape(11, 4.0, 3.0, 1.0);
    base.pages[0].add_shape(c1);
    base.pages[0].add_shape(c2);

    let area_a = shape_area_on_page(&base, 0, 10);
    let area_b = shape_area_on_page(&base, 0, 11);
    let exact_circle = PI;
    assert!((area_a - exact_circle).abs() < 0.02, "flattened circle area {area_a}");
    assert!((area_b - exact_circle).abs() < 0.02);

    let run = |op: BoolOp| -> f64 {
        let mut doc = base.clone();
        let mut hist = History::new();
        let ops = boolean_shapes_ops(&doc, 0, &[10, 11], op).expect("circle bool");
        hist.run(&mut doc, "op", ops);
        let rid = doc.pages[0].top_level[0];
        shape_area_on_page(&doc, 0, rid)
    };

    let area_u = run(BoolOp::Union);
    let area_i = run(BoolOp::Intersect);
    let area_s = run(BoolOp::Subtract);
    let area_x = run(BoolOp::Exclude);

    let exact_lens = 2.0 * (PI / 3.0) - 0.5 * 3.0f64.sqrt();
    assert!((area_i - exact_lens).abs() < 0.02, "lens area {area_i} vs {exact_lens}");
    assert!(
        ((area_u + area_i) - (area_a + area_b)).abs() < 1e-4,
        "Area(A∪B)+Area(A∩B)={} != Area(A)+Area(B)={}",
        area_u + area_i,
        area_a + area_b
    );
    assert!((area_s - (area_a - area_i)).abs() < 1e-4);
    assert!((area_x - (area_u - area_i)).abs() < 1e-4);

    // Fragment produces 3 distinct non-overlapping regions: left crescent, center lens, right crescent!
    let mut frag_doc = base.clone();
    let mut hist = History::new();
    let fops = boolean_shapes_ops(&frag_doc, 0, &[10, 11], BoolOp::Fragment).expect("circle fragment");
    hist.run(&mut frag_doc, "frag", fops);
    assert_eq!(frag_doc.pages[0].top_level.len(), 3, "two overlapping circles -> 3 fragments");

    let mut frag_rings = Vec::new();
    let mut total_frag_area = 0.0;
    for &sid in &frag_doc.pages[0].top_level {
        let (rings, _) = extract_shape_rings_page(&frag_doc, &frag_doc.pages[0], sid).unwrap();
        total_frag_area += polygon_area(&rings);
        frag_rings.push(rings);
    }
    assert!((total_frag_area - area_u).abs() < 1e-4);

    // Every pair of fragments must be strictly non-overlapping.
    for i in 0..frag_rings.len() {
        for j in (i + 1)..frag_rings.len() {
            let overlap = boolean_polygons(&[frag_rings[i].clone(), frag_rings[j].clone()], BoolOp::Intersect);
            assert_eq!(
                overlap,
                Err(BooleanError::EmptyResult),
                "fragments {i} and {j} must not overlap"
            );
        }
    }

    // Fragment output renders cleanly to valid SVG.
    let svg = write_page_svg(&frag_doc, 0, &FixedFonts, &DrawOptions::default());
    assert!(svg.contains("<svg ") && svg.contains("</svg>") && !svg.contains("NaN"));
}

#[test]
fn boolean_compound_hole_concave_disjoint_touching_and_rotated_edge_cases() {
    // 1. Concentric Subtract & Exclude (hole inside square -> compound EvenOdd ring!)
    let mut doc = Diagram::new();
    doc.next_id = 20;
    doc.pages[0].add_shape(Shape::new_rect(1, 1.0, 1.0, 4.0, 4.0)); // area 16
    doc.pages[0].add_shape(Shape::new_rect(2, 2.0, 2.0, 2.0, 2.0)); // area 4
    let mut sub_doc = doc.clone();
    let mut hist = History::new();
    let sub_ops = boolean_shapes_ops(&sub_doc, 0, &[1, 2], BoolOp::Subtract).unwrap();
    hist.run(&mut sub_doc, "sub_hole", sub_ops);
    let rid = sub_doc.pages[0].top_level[0];
    let (rings, _) = extract_shape_rings_page(&sub_doc, &sub_doc.pages[0], rid).unwrap();
    assert_eq!(rings.len(), 2, "subtracting inner square must emit outer + hole rings");
    assert!((polygon_area(&rings) - 12.0).abs() < 1e-5);
    let svg = write_page_svg(&sub_doc, 0, &FixedFonts, &DrawOptions::default());
    assert!(svg.contains("fill-rule=\"evenodd\""), "compound hole must render with evenodd fill rule");

    // 2. Concave L-shape intersected with rectangle.
    let mut concave_doc = Diagram::new();
    concave_doc.next_id = 30;
    let mut l_shape = Shape::new_rect(1, 0.0, 0.0, 3.0, 3.0);
    l_shape.geoms = vec![GeomSection {
        ix: 0,
        rows: vec![
            GeomRow::MoveTo { x: 0.0, y: 0.0 },
            GeomRow::LineTo { x: 3.0, y: 0.0 },
            GeomRow::LineTo { x: 3.0, y: 1.0 },
            GeomRow::LineTo { x: 1.0, y: 1.0 },
            GeomRow::LineTo { x: 1.0, y: 3.0 },
            GeomRow::LineTo { x: 0.0, y: 3.0 },
            GeomRow::LineTo { x: 0.0, y: 0.0 },
        ],
        ..Default::default()
    }]; // L-shape area = 5.0
    let box_b = Shape::new_rect(2, 0.5, 0.5, 2.0, 2.0); // overlaps L in two strips: [0.5..2.5]x[0.5..1] (1.0) + [0.5..1]x[1..2.5] (0.75) = 1.75
    concave_doc.pages[0].add_shape(l_shape);
    concave_doc.pages[0].add_shape(box_b);
    let mut hist = History::new();
    let conc_ops = boolean_shapes_ops(&concave_doc, 0, &[1, 2], BoolOp::Intersect).unwrap();
    hist.run(&mut concave_doc, "inter_concave", conc_ops);
    let cid = concave_doc.pages[0].top_level[0];
    assert!((shape_area_on_page(&concave_doc, 0, cid) - 1.75).abs() < 1e-5);

    // 3. Touching collinear rectangles dissolve shared edge cleanly into 4 vertices!
    let mut touch_doc = Diagram::new();
    touch_doc.next_id = 40;
    touch_doc.pages[0].add_shape(Shape::new_rect(1, 1.0, 1.0, 2.0, 2.0));
    touch_doc.pages[0].add_shape(Shape::new_rect(2, 3.0, 1.0, 2.0, 2.0));
    let mut hist = History::new();
    let touch_ops = boolean_shapes_ops(&touch_doc, 0, &[1, 2], BoolOp::Union).unwrap();
    hist.run(&mut touch_doc, "union_touch", touch_ops);
    let tid = touch_doc.pages[0].top_level[0];
    let (trings, _) = extract_shape_rings_page(&touch_doc, &touch_doc.pages[0], tid).unwrap();
    assert_eq!(trings.len(), 1);
    assert_eq!(trings[0].len(), 4, "collinear edges must merge into 4-vertex rectangle");
    assert!((polygon_area(&trings) - 8.0).abs() < 1e-5);

    // 4. Disjoint shapes: Intersect -> EmptyResult; Union -> 2 rings in 1 shape; Fragment -> 2 shapes.
    let mut disj_doc = Diagram::new();
    disj_doc.next_id = 50;
    disj_doc.pages[0].add_shape(Shape::new_rect(1, 0.0, 0.0, 1.0, 1.0));
    disj_doc.pages[0].add_shape(Shape::new_rect(2, 5.0, 5.0, 1.0, 1.0));
    assert_eq!(
        boolean_shapes_ops(&disj_doc, 0, &[1, 2], BoolOp::Intersect),
        Err(BooleanError::EmptyResult)
    );
    let mut udoc = disj_doc.clone();
    let mut hist = History::new();
    let u_disj_ops = boolean_shapes_ops(&udoc, 0, &[1, 2], BoolOp::Union).unwrap();
    hist.run(&mut udoc, "union_disj", u_disj_ops);
    assert_eq!(udoc.pages[0].top_level.len(), 1);
    assert!((shape_area_on_page(&udoc, 0, udoc.pages[0].top_level[0]) - 2.0).abs() < 1e-5);

    // 5. Rotated 45° + flipped square intersected with axis-aligned square.
    let mut rot_doc = Diagram::new();
    rot_doc.next_id = 60;
    let a = Shape::new_rect(1, 2.0, 2.0, 2.0, 2.0);
    let mut b = Shape::new_rect(2, 2.0, 2.0, 2.0, 2.0);
    b.xform.angle = FRAC_PI_4;
    b.xform.flip_x = true;
    rot_doc.pages[0].add_shape(a);
    rot_doc.pages[0].add_shape(b);
    let mut hist = History::new();
    let u_ops = boolean_shapes_ops(&rot_doc, 0, &[1, 2], BoolOp::Union).unwrap();
    let i_ops = boolean_shapes_ops(&rot_doc, 0, &[1, 2], BoolOp::Intersect).unwrap();
    let mut d_u = rot_doc.clone();
    let mut d_i = rot_doc.clone();
    hist.run(&mut d_u, "u", u_ops);
    hist.run(&mut d_i, "i", i_ops);
    let au = shape_area_on_page(&d_u, 0, d_u.pages[0].top_level[0]);
    let ai = shape_area_on_page(&d_i, 0, d_i.pages[0].top_level[0]);
    assert!(((au + ai) - 8.0).abs() < 1e-4, "rotated conservation: {au} + {ai} != 8");
}

#[test]
fn boolean_adversarial_bounds_and_degenerate_inputs() {
    // Insufficient shapes
    let mut doc = Diagram::new();
    doc.pages[0].add_shape(Shape::new_rect(1, 0.0, 0.0, 1.0, 1.0));
    assert_eq!(
        boolean_shapes_ops(&doc, 0, &[1], BoolOp::Union),
        Err(BooleanError::InsufficientShapes)
    );

    // Too many shapes (> MAX_BOOL_SHAPES)
    let mut many_doc = Diagram::new();
    let mut ids = Vec::new();
    for i in 1..=(MAX_BOOL_SHAPES as u32 + 2) {
        many_doc.pages[0].add_shape(Shape::new_rect(i, i as f64, 0.0, 0.5, 0.5));
        ids.push(i);
    }
    assert_eq!(
        boolean_shapes_ops(&many_doc, 0, &ids, BoolOp::Union),
        Err(BooleanError::TooManyShapes)
    );

    // Too many vertices (> MAX_BOOL_VERTICES)
    let big_ring: Vec<(f64, f64)> = (0..(MAX_BOOL_VERTICES + 10))
        .map(|i| {
            let a = (i as f64) * TAU / ((MAX_BOOL_VERTICES + 10) as f64);
            (a.cos(), a.sin())
        })
        .collect();
    let sq = vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
    assert_eq!(
        boolean_polygons(&[vec![big_ring], vec![sq]], BoolOp::Union),
        Err(BooleanError::TooManyVertices)
    );

    // Non-finite coordinates rejected cleanly
    let bad_ring = vec![(0.0, 0.0), (f64::NAN, 0.0), (1.0, 1.0)];
    let ok_ring = vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
    assert_eq!(
        boolean_polygons(&[vec![bad_ring], vec![ok_ring]], BoolOp::Union),
        Err(BooleanError::NonFiniteGeometry)
    );

    // Open connector / non-closed geometry rejected cleanly
    let mut open_doc = Diagram::new();
    open_doc.pages[0].add_shape(Shape::new_rect(1, 0.0, 0.0, 2.0, 2.0));
    open_doc.pages[0].add_shape(Shape::new_connector(2, 0.0, 0.0, 2.0, 2.0));
    assert_eq!(
        boolean_shapes_ops(&open_doc, 0, &[1, 2], BoolOp::Union),
        Err(BooleanError::NoClosedGeometry(2))
    );

    // Exceeding MAX_BOOL_INTERSECTIONS via orthogonal dense comb polygons (300 horizontal x 300 vertical teeth -> > 65536 crossings)
    let build_comb = |horizontal: bool, teeth: usize| -> Vec<(f64, f64)> {
        let mut pts = Vec::with_capacity(teeth * 4 + 2);
        let step = 10.0 / (teeth as f64 * 2.0);
        if horizontal {
            pts.push((-1.0, -1.0));
            for i in 0..teeth {
                let y0 = i as f64 * 2.0 * step;
                let y1 = y0 + step * 0.5;
                pts.push((11.0, y0));
                pts.push((11.0, y1));
                pts.push((0.0, y1));
                pts.push((0.0, y0 + step * 1.5));
            }
            pts.push((-1.0, 11.0));
        } else {
            pts.push((-1.0, -1.0));
            for i in 0..teeth {
                let x0 = i as f64 * 2.0 * step;
                let x1 = x0 + step * 0.5;
                pts.push((x0, 11.0));
                pts.push((x1, 11.0));
                pts.push((x1, 0.0));
                pts.push((x0 + step * 1.5, 0.0));
            }
            pts.push((11.0, -1.0));
        }
        pts
    };
    let h_comb = build_comb(true, 150); // 602 verts
    let v_comb = build_comb(false, 150); // 602 verts -> 300 * 300 = 90,000 crossings > 65,536!
    assert_eq!(
        boolean_polygons(&[vec![h_comb], vec![v_comb]], BoolOp::Intersect),
        Err(BooleanError::TooManyIntersections)
    );
}

// ── 2. Freehand Cubic Bézier Fitting & Interactive Vertex Path Editing ───────

#[test]
fn freehand_bezier_fitting_circle_s_curve_straight_line_and_bounds() {
    let mut doc = Diagram::new();
    doc.next_id = 10;

    // 1. Circle (96 samples, radius 1.5 around (4, 4), closed = true).
    let cx = 4.0;
    let cy = 4.0;
    let radius = 1.5;
    let circle_pts: Vec<(f64, f64)> = (0..96)
        .map(|i| {
            let a = (i as f64) * TAU / 96.0;
            (cx + radius * a.cos(), cy + radius * a.sin())
        })
        .collect();
    let (cid, cops) = fit_freehand_to_shape_ops(
        &doc,
        0,
        &circle_pts,
        true,
        Stroke::default(),
        Fill::Solid(Color::rgb(0xDB, 0xEA, 0xFE)),
    )
    .expect("fit circle");
    let mut hist = History::new();
    hist.run(&mut doc, "freehand circle", cops);

    let cshape = doc.pages[0].shape(cid).unwrap();
    let rows = &cshape.geoms[0].rows;
    assert!(matches!(rows[0], GeomRow::MoveTo { .. }));
    assert!(
        rows.iter().any(|r| matches!(r, GeomRow::RelCubBezTo { .. })),
        "circle must emit RelCubBezTo segments"
    );
    assert!(rows.len() < 32, "expected compact cubic fit, got {} rows", rows.len());
    // Lower and check radial accuracy against true circle.
    let m = shape_to_parent(&cshape.xform);
    let lowered = lower_shape_geoms(&cshape.geoms, cshape.xform.width, cshape.xform.height);
    let rings = flatten_rings(&lowered[0].transform(&m), 0.005);
    assert!(!rings.is_empty());
    let mut max_rad_err = 0.0f64;
    for &(px, py) in &rings[0] {
        let r = (px - cx).hypot(py - cy);
        max_rad_err = max_rad_err.max((r - radius).abs());
    }
    assert!(
        max_rad_err < 0.025,
        "fitted circle radial error {max_rad_err} exceeded 0.025 in"
    );

    // 2. Open S-curve (80 samples along y = 2 + sin(x)).
    let s_pts: Vec<(f64, f64)> = (0..80)
        .map(|i| {
            let t = (i as f64) / 79.0;
            let x = 1.0 + t * TAU;
            let y = 2.0 + 0.8 * (t * TAU).sin();
            (x, y)
        })
        .collect();
    let (sid, sops) = fit_freehand_to_shape_ops(
        &doc,
        0,
        &s_pts,
        false,
        Stroke::default(),
        Fill::None,
    )
    .expect("fit S-curve");
    hist.run(&mut doc, "freehand S", sops);
    let sshape = doc.pages[0].shape(sid).unwrap();
    assert!(sshape.geoms[0].no_fill, "open stroke must have no_fill=true");
    assert!(
        sshape.geoms[0]
            .rows
            .iter()
            .any(|r| matches!(r, GeomRow::RelCubBezTo { .. })),
        "S-curve must emit RelCubBezTo"
    );
    let sm = shape_to_parent(&sshape.xform);
    let slower = lower_shape_geoms(&sshape.geoms, sshape.xform.width, sshape.xform.height);
    let srings = flatten_rings(&slower[0].transform(&sm), 0.005);
    let mut max_s_err = 0.0f64;
    for &(px, py) in &srings[0] {
        let t = (px - 1.0) / TAU;
        let expected_y = 2.0 + 0.8 * (t * TAU).sin();
        max_s_err = max_s_err.max((py - expected_y).abs());
    }
    assert!(max_s_err < 0.025, "S-curve error {max_s_err} exceeded 0.025 in");

    // 3. Straight line collapses cleanly to MoveTo + 1 LineTo (zero cubics!).
    let line_pts: Vec<(f64, f64)> = (0..60)
        .map(|i| {
            let t = i as f64 / 59.0;
            (1.0 + 5.0 * t, 2.0 + 2.5 * t)
        })
        .collect();
    let (lid, lops) = fit_freehand_to_shape_ops(
        &doc,
        0,
        &line_pts,
        false,
        Stroke::default(),
        Fill::None,
    )
    .expect("fit straight line");
    hist.run(&mut doc, "freehand line", lops);
    let lshape = doc.pages[0].shape(lid).unwrap();
    assert_eq!(lshape.geoms[0].rows.len(), 2, "straight run must collapse to 2 rows");
    assert!(matches!(lshape.geoms[0].rows[0], GeomRow::MoveTo { .. }));
    assert!(matches!(lshape.geoms[0].rows[1], GeomRow::LineTo { .. }));

    // 4. Adversarial NaN and > MAX_FREEHAND_POINTS (100k points) rejected cleanly.
    assert_eq!(
        fit_freehand_to_shape_ops(
            &doc,
            0,
            &[(0.0, 0.0), (f64::NAN, 1.0), (2.0, 2.0)],
            false,
            Stroke::default(),
            Fill::None,
        ),
        Err(PathEditError::NonFiniteInput)
    );
    let huge: Vec<(f64, f64)> = (0..100_000).map(|i| (i as f64 * 0.001, 0.0)).collect();
    assert!(huge.len() > MAX_FREEHAND_POINTS);
    assert_eq!(
        fit_freehand_to_shape_ops(&doc, 0, &huge, false, Stroke::default(), Fill::None),
        Err(PathEditError::TooManyPoints)
    );
}

#[test]
fn interactive_vertex_edit_extract_move_insert_delete_and_undo_redo() {
    let mut doc = Diagram::new();
    doc.next_id = 20;
    let mut s = Shape::new_rect(1, 2.0, 2.0, 2.0, 2.0);
    // Custom shape with MoveTo, LineTo, RelCubBezTo, RelQuadBezTo, closing to start.
    s.geoms = vec![GeomSection {
        ix: 0,
        rows: vec![
            GeomRow::RelMoveTo { x: 0.0, y: 0.0 },
            GeomRow::RelLineTo { x: 1.0, y: 0.0 },
            GeomRow::RelCubBezTo { x: 1.0, y: 1.0, a: 1.2, b: 0.3, c: 1.2, d: 0.7 },
            GeomRow::RelQuadBezTo { x: 0.0, y: 1.0, a: 0.5, b: 1.25 },
            GeomRow::RelLineTo { x: 0.0, y: 0.0 },
        ],
        ..Default::default()
    }];
    doc.pages[0].add_shape(s);
    let initial = doc.clone();

    let verts = extract_editable_vertices(&doc.pages[0], 1);
    // Row 0: 1 anchor, Row 1: 1 anchor, Row 2: Ctrl1+Ctrl2+Anchor (3), Row 3: Ctrl1+Anchor (2), Row 4: 1 anchor = 8 handles.
    assert_eq!(verts.len(), 8);
    let ctrl1 = verts
        .iter()
        .find(|v| v.row_ix == 2 && v.handle == HandleKind::Ctrl1)
        .expect("Ctrl1 handle");
    assert!((ctrl1.page_pos.0 - (2.0 + 2.4)).abs() < 1e-6);
    assert!((ctrl1.page_pos.1 - (2.0 + 0.6)).abs() < 1e-6);

    let mut hist = History::new();

    // 1. Move Bézier Ctrl1 handle to (5.0, 3.0) in page space.
    let m_ctrl = move_vertex_ops(&doc, 0, 1, 0, 2, HandleKind::Ctrl1, (5.0, 3.0)).expect("move ctrl1");
    hist.run(&mut doc, "move ctrl1", m_ctrl);
    let v2 = extract_editable_vertices(&doc.pages[0], 1);
    let ctrl1_after = v2.iter().find(|v| v.row_ix == 2 && v.handle == HandleKind::Ctrl1).unwrap();
    assert!((ctrl1_after.page_pos.0 - 5.0).abs() < 1e-6);
    assert!((ctrl1_after.page_pos.1 - 3.0).abs() < 1e-6);

    // 2. Move closed seam anchor row 0 -> closing row 4 stays synced!
    let m_seam = move_vertex_ops(&doc, 0, 1, 0, 0, HandleKind::Anchor, (1.5, 1.5)).expect("move seam");
    hist.run(&mut doc, "move seam", m_seam);
    let v3 = extract_editable_vertices(&doc.pages[0], 1);
    let a0 = v3.iter().find(|v| v.row_ix == 0 && v.handle == HandleKind::Anchor).unwrap();
    let a4 = v3.iter().find(|v| v.row_ix == 4 && v.handle == HandleKind::Anchor).unwrap();
    assert!((a0.page_pos.0 - 1.5).abs() < 1e-6 && (a0.page_pos.1 - 1.5).abs() < 1e-6);
    assert!((a4.page_pos.0 - 1.5).abs() < 1e-6 && (a4.page_pos.1 - 1.5).abs() < 1e-6);

    // 3. Insert a new vertex after row 1 at (4.5, 2.25).
    let ins = insert_vertex_ops(&doc, 0, 1, 0, 1, (4.5, 2.25)).expect("insert vertex");
    hist.run(&mut doc, "insert", ins);
    assert_eq!(doc.pages[0].shape(1).unwrap().geoms[0].rows.len(), 6);
    let v4 = extract_editable_vertices(&doc.pages[0], 1);
    let inserted = v4.iter().find(|v| v.row_ix == 2 && v.handle == HandleKind::Anchor).unwrap();
    assert!((inserted.page_pos.0 - 4.5).abs() < 1e-6 && (inserted.page_pos.1 - 2.25).abs() < 1e-6);

    // 4. Delete the newly inserted vertex + delete seam vertex cleanly.
    let del = delete_vertex_ops(&doc, 0, 1, 0, 2).expect("delete vertex");
    hist.run(&mut doc, "delete", del);
    assert_eq!(doc.pages[0].shape(1).unwrap().geoms[0].rows.len(), 5);

    let del_seam = delete_vertex_ops(&doc, 0, 1, 0, 0).expect("delete seam");
    hist.run(&mut doc, "delete seam", del_seam);
    let sh = doc.pages[0].shape(1).unwrap();
    assert_eq!(sh.geoms[0].rows.len(), 4, "deleting seam from quad leaves closed triangle");
    // Now deleting another vertex from a closed triangle (4 rows) must refuse!
    assert_eq!(
        delete_vertex_ops(&doc, 0, 1, 0, 1),
        Err(PathEditError::CannotDeleteVertex)
    );

    // 5. Undo all 5 edits -> byte-for-byte identical initial diagram, then redo all 5!
    let final_state = doc.clone();
    for _ in 0..5 {
        assert!(hist.undo(&mut doc).is_some());
    }
    assert_eq!(doc, initial);
    for _ in 0..5 {
        assert!(hist.redo(&mut doc).is_some());
    }
    assert_eq!(doc, final_state);
}

// ── 3. Live Architectural / Engineering Dimension Lines ──────────────────────

#[test]
fn dimension_lines_units_custom_scale_and_live_endpoint_updates() {
    // Unit formatting spot checks.
    assert_eq!(format_dimension_length(3.25, DimensionUnit::Inches), "3.25 in");
    assert_eq!(format_dimension_length(150.0, DimensionUnit::FeetInches), "12' 6\"");
    assert_eq!(format_dimension_length(120.0, DimensionUnit::FeetInches), "10' 0\"");
    assert_eq!(format_dimension_length(120.0 / 25.4, DimensionUnit::Millimeters), "120.0 mm");
    assert_eq!(format_dimension_length(25.4 / 2.54, DimensionUnit::Centimeters), "25.40 cm");
    assert_eq!(format_dimension_length(4.50 / 0.0254, DimensionUnit::Meters), "4.50 m");

    // Page with custom architectural scale: 1 in = 4 ft (DrawingScale = 48 in, PageScale = 1 in).
    let mut doc = Diagram::new();
    doc.next_id = 100;
    doc.pages[0].page_scale = 1.0;
    doc.pages[0].drawing_scale = 48.0;
    doc.pages[0].unit = Unit::Ft;

    let before = doc.clone();
    let (dim_id, ops) = create_dimension_line_ops(
        &doc,
        0,
        (1.0, 2.0),
        (3.5, 2.0),
        0.5,
        DimensionKind::Horizontal,
        DimensionUnit::FeetInches,
    )
    .expect("create dimension");
    let mut hist = History::new();
    hist.run(&mut doc, "add dim", ops);

    let dim = doc.pages[0].shape(dim_id).unwrap();
    assert!(dim.is_1d);
    assert_eq!(dim.style.stroke.as_ref().unwrap().begin_arrow, 4);
    assert_eq!(dim.style.stroke.as_ref().unwrap().end_arrow, 4);
    assert_eq!(dim.style.text_bkgnd, Some(Color::rgb(0xFF, 0xFF, 0xFF)));
    assert_eq!(dim.geoms.len(), 2, "main bar + extension tick lines");

    // 2.5 in * 4 ft/in = 10' 0" live!
    let resolved = resolve_shape_fields(&doc, 0, dim);
    assert_eq!(resolved.plain_string(), "10' 0\"");

    // Move EndX from 3.5 -> 4.125 (3.125 in * 4 ft/in = 12.5 ft = 12' 6") and verify live update!
    {
        let s = doc.pages[0].shape_mut(dim_id).unwrap();
        s.line_1d.as_mut().unwrap().end_x = 4.125;
        sync_dimension_geometry(s);
    }
    let resolved_moved = resolve_shape_fields(&doc, 0, doc.pages[0].shape(dim_id).unwrap());
    assert_eq!(resolved_moved.plain_string(), "12' 6\"");

    // Verify draw_page & SVG reflect the live updated text immediately without manual recalc!
    let items = draw_page(&doc, 0, &FixedFonts, &DrawOptions::default());
    let has_live_text = items.iter().any(|it| match it {
        DrawItem::Text { plain_text, .. } => plain_text == "12' 6\"",
        _ => false,
    });
    assert!(has_live_text, "draw_page must render live updated dimension text");
    let svg = write_page_svg(&doc, 0, &FixedFonts, &DrawOptions::default());
    assert!(svg.contains("12&apos; 6&quot;"), "SVG must contain live label");

    // Change page DrawingScale to 1:100 metric and User.DimUnit to Meters -> updates live!
    doc.pages[0].drawing_scale = 100.0;
    doc.pages[0].page_scale = 1.0;
    doc.pages[0]
        .shape_mut(dim_id)
        .unwrap()
        .cells
        .insert(CELL_DIM_UNIT.into(), Cell::str("Meters"));
    recalc_page(&mut doc, 0);
    // 3.125 in * 100 = 312.5 in * 0.0254 m/in = 7.9375 m -> "7.94 m"
    assert_eq!(
        doc.pages[0].shape(dim_id).unwrap().text.plain_string(),
        "7.94 m"
    );

    // Also test Vertical, Aligned (3-4-5 triangle -> 5.00 in), Inches, Millimeters, and AutoPageScale.
    let mut doc2 = Diagram::new();
    doc2.next_id = 200;
    doc2.pages[0].unit = Unit::Mm;
    let mut h2 = History::new();
    let (v_id, v_ops) = create_dimension_line_ops(
        &doc2,
        0,
        (2.0, 1.0),
        (2.0, 3.0),
        0.4,
        DimensionKind::Vertical,
        DimensionUnit::AutoPageScale,
    )
    .unwrap();
    h2.run(&mut doc2, "v", v_ops);
    let (a_id, a_ops) = create_dimension_line_ops(
        &doc2,
        0,
        (0.0, 0.0),
        (3.0, 4.0),
        0.5,
        DimensionKind::Aligned,
        DimensionUnit::Inches,
    )
    .unwrap();
    h2.run(&mut doc2, "a", a_ops);
    assert_eq!(
        resolve_shape_fields(&doc2, 0, doc2.pages[0].shape(v_id).unwrap()).plain_string(),
        "50.8 mm"
    );
    assert_eq!(
        resolve_shape_fields(&doc2, 0, doc2.pages[0].shape(a_id).unwrap()).plain_string(),
        "5.00 in"
    );

    // Non-finite input rejected cleanly.
    assert!(create_dimension_line_ops(
        &doc2,
        0,
        (f64::NAN, 0.0),
        (1.0, 0.0),
        0.5,
        DimensionKind::Horizontal,
        DimensionUnit::Inches,
    )
    .is_err());

    // Undo restores original diagram.
    let mut doc_undo = before.clone();
    let (_, uops) = create_dimension_line_ops(
        &doc_undo,
        0,
        (1.0, 2.0),
        (3.5, 2.0),
        0.5,
        DimensionKind::Horizontal,
        DimensionUnit::FeetInches,
    )
    .unwrap();
    let mut hu = History::new();
    hu.run(&mut doc_undo, "dim", uops);
    hu.undo(&mut doc_undo);
    assert_eq!(doc_undo, before);
}

// ── 4. All 9 Built-in Stencil Packs (including Floor Plan & UI Wireframe) ───

#[test]
fn all_nine_stencil_packs_instantiate_roundtrip_and_render_valid_svg() {
    let packs = builtin_stencils();
    assert_eq!(packs.len(), 9);
    assert_eq!(BUILTIN_STENCIL_NAMES.len(), 9);
    assert_eq!(packs[7].name, "Floor Plan & Architecture");
    assert_eq!(packs[8].name, "UI Wireframe & Mobile");
    assert!(find_builtin_stencil("Floor Plan & Architecture").is_some());
    assert!(find_builtin_stencil("UI Wireframe & Mobile").is_some());

    let expected_floorplan = [
        "Wall Segment",
        "Single Door Swing",
        "Double Door",
        "Window",
        "Office Desk",
        "Conference Table",
        "Chair",
        "Server Rack Footprint",
        "Staircase",
        "Dimension Line",
    ];
    let fp_names: Vec<&str> = packs[7].masters.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(fp_names, expected_floorplan);

    let expected_wireframe = [
        "Browser Window",
        "Mobile Frame",
        "Primary Button",
        "Text Input",
        "Modal Dialog",
        "Content Card",
        "Sidebar Nav",
        "User Avatar",
        "Chart Widget",
        "Toggle Switch",
    ];
    let wf_names: Vec<&str> = packs[8].masters.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(wf_names, expected_wireframe);

    // Every single pack round-trips through `.ostencil`, instantiates every master,
    // and renders to valid finite SVG.
    for pack in &packs {
        let raw = write_stencil(pack).expect("write_stencil");
        let rt = read_stencil(&raw).expect("read_stencil");
        assert_eq!(&rt, pack);

        let mut doc = Diagram::new();
        doc.pages[0].width_in = 20.0;
        doc.pages[0].height_in = 14.0;
        for (mi, master) in pack.masters.iter().enumerate() {
            let col = (mi % 5) as f64;
            let row = (mi / 5) as f64;
            let sid = instantiate_master(&mut doc, 0, master, 2.0 + col * 3.5, 2.0 + row * 3.5)
                .expect("instantiate master");
            let sh = doc.pages[0].shape(sid).expect("instantiated shape");
            let paths = lower_shape_geoms(&sh.geoms, sh.xform.width, sh.xform.height);
            assert!(!paths.is_empty(), "master {} lowered empty", master.name);
            for vp in &paths {
                for step in &vp.steps {
                    match *step {
                        PathStep::MoveTo(x, y) | PathStep::LineTo(x, y) => {
                            assert!(x.is_finite() && y.is_finite());
                        }
                        PathStep::CubicTo(a, b, c, d, e, f) => {
                            assert!(
                                a.is_finite()
                                    && b.is_finite()
                                    && c.is_finite()
                                    && d.is_finite()
                                    && e.is_finite()
                                    && f.is_finite()
                            );
                        }
                        PathStep::Close => {}
                    }
                }
            }
        }
        let svg = write_page_svg(&doc, 0, &FixedFonts, &DrawOptions::default());
        assert!(svg.contains("<svg ") && svg.contains("</svg>") && svg.contains("<path "));
        assert!(!svg.contains("NaN") && !svg.contains("inf"));
    }

    // Verify Floor Plan's Dimension Line master is genuinely live when instantiated
    // and stays invariant under `sync_dimension_geometry` (zero vertical jump).
    let mut fp_doc = Diagram::new();
    fp_doc.pages[0].drawing_scale = 12.0; // 1 in = 1 ft
    fp_doc.pages[0].page_scale = 1.0;
    fp_doc.pages[0].unit = Unit::Ft;
    let dim_master = packs[7]
        .masters
        .iter()
        .find(|m| m.name == "Dimension Line")
        .unwrap();
    let dsid = instantiate_master(&mut fp_doc, 0, dim_master, 4.0, 3.0).unwrap();
    // Master width is 2.0 in -> at 1 in = 1 ft -> "2' 0"" live!
    let before_sync = fp_doc.pages[0].shape(dsid).unwrap().clone();
    sync_dimension_geometry(fp_doc.pages[0].shape_mut(dsid).unwrap());
    let after_sync = fp_doc.pages[0].shape(dsid).unwrap();
    assert!((after_sync.xform.pin_x - before_sync.xform.pin_x).abs() < 1e-9);
    assert!((after_sync.xform.pin_y - before_sync.xform.pin_y).abs() < 1e-9);
    assert_eq!(after_sync.geoms, before_sync.geoms);
    let txt = resolve_shape_fields(&fp_doc, 0, after_sync);
    assert_eq!(txt.plain_string(), "2' 0\"");
}

// ── 5. Reviewer-w5 Regression Suite ──────────────────────────────────────────

#[test]
fn reviewer_w5_regressions_boolean_path_edit_and_dimension() {
    use officina_diagram::model::{ShapeKind, MAX_GEOM_ROWS};
    use std::time::{Duration, Instant};

    // 1. High-vertex smooth unit circle (N=5000) must NOT vanish during collinear cleanup.
    let n_circle = 5_000usize;
    let circle_5k: Vec<(f64, f64)> = (0..n_circle)
        .map(|i| {
            let a = (i as f64) * TAU / (n_circle as f64);
            (a.cos(), a.sin())
        })
        .collect();
    let inner_sq = vec![(-0.2, -0.2), (0.2, -0.2), (0.2, 0.2), (-0.2, 0.2)];
    let u_5k = boolean_polygons(&[vec![circle_5k], vec![inner_sq]], BoolOp::Union)
        .expect("5000-vert circle union must not return EmptyResult");
    assert_eq!(u_5k.len(), 1);
    let area_5k = polygon_area(&u_5k[0]);
    assert!(
        (area_5k - PI).abs() < 1e-3,
        "5000-vert unit circle area drifted or vanished: {area_5k}"
    );

    // 2. Stencil shapes with closed `detail_sec` (`Office Desk` & `Mobile Frame`) must NOT
    //    punch spurious holes from `no_fill: true` detail boxes during Boolean ops.
    let fp_pack = find_builtin_stencil("Floor Plan & Architecture").unwrap();
    let wf_pack = find_builtin_stencil("UI Wireframe & Mobile").unwrap();
    let desk_m = fp_pack.masters.iter().find(|m| m.name == "Office Desk").unwrap();
    let mobile_m = wf_pack.masters.iter().find(|m| m.name == "Mobile Frame").unwrap();
    let mut st_doc = Diagram::new();
    let desk_id = instantiate_master(&mut st_doc, 0, desk_m, 3.0, 3.0).unwrap();
    let mob_id = instantiate_master(&mut st_doc, 0, mobile_m, 6.0, 3.0).unwrap();
    let mut box_s = Shape::new_rect(st_doc.alloc_id(), 2.5, 2.5, 1.0, 1.0);
    box_s.style.fill = Some(Fill::Solid(Color::rgb(0xEF, 0xF6, 0xFF)));
    let box_id = st_doc.pages[0].add_shape(box_s);

    let (desk_rings, _) = extract_shape_rings_page(&st_doc, &st_doc.pages[0], desk_id).unwrap();
    assert_eq!(desk_rings.len(), 1, "Office Desk must only extract its filled body, not detail_sec boxes");
    let (mob_rings, _) = extract_shape_rings_page(&st_doc, &st_doc.pages[0], mob_id).unwrap();
    assert_eq!(mob_rings.len(), 1, "Mobile Frame must only extract its filled bezel, not inner screen detail_sec");
    let u_desk = boolean_shapes_ops(&st_doc, 0, &[desk_id, box_id], BoolOp::Union).unwrap();
    let mut st_u = st_doc.clone();
    let mut hist = History::new();
    hist.run(&mut st_u, "desk_union", u_desk);
    let urid = st_u.pages[0].top_level.last().copied().unwrap();
    let (u_rings, _) = extract_shape_rings_page(&st_u, &st_u.pages[0], urid).unwrap();
    assert_eq!(u_rings.len(), 1, "desk union must have 0 spurious interior holes");

    // Multi-GeomSection filled shapes union their sections rather than XORing overlapping sections.
    let mut multi_doc = Diagram::new();
    multi_doc.next_id = 50;
    let mut multi = Shape::new_rect(1, 0.0, 0.0, 4.0, 4.0);
    multi.geoms = vec![
        GeomSection {
            ix: 0,
            no_fill: false,
            rows: vec![
                GeomRow::MoveTo { x: 0.0, y: 0.0 },
                GeomRow::LineTo { x: 3.0, y: 0.0 },
                GeomRow::LineTo { x: 3.0, y: 3.0 },
                GeomRow::LineTo { x: 0.0, y: 3.0 },
                GeomRow::LineTo { x: 0.0, y: 0.0 },
            ],
            ..Default::default()
        },
        GeomSection {
            ix: 1,
            no_fill: false,
            rows: vec![
                GeomRow::MoveTo { x: 1.0, y: 1.0 },
                GeomRow::LineTo { x: 2.0, y: 1.0 },
                GeomRow::LineTo { x: 2.0, y: 2.0 },
                GeomRow::LineTo { x: 1.0, y: 2.0 },
                GeomRow::LineTo { x: 1.0, y: 1.0 },
            ],
            ..Default::default()
        },
    ];
    let other = Shape::new_rect(2, 2.0, 0.0, 2.0, 3.0);
    multi_doc.pages[0].add_shape(multi);
    multi_doc.pages[0].add_shape(other);
    let m_ops = boolean_shapes_ops(&multi_doc, 0, &[1, 2], BoolOp::Union).unwrap();
    hist.run(&mut multi_doc, "multi", m_ops);
    let mrid = multi_doc.pages[0].top_level[0];
    // [0..4] x [0..3] solid rectangle = area 12.0 (NOT 11.0 from XORing section 1!).
    assert!((shape_area_on_page(&multi_doc, 0, mrid) - 12.0).abs() < 1e-5);

    // 3. Output exceeding MAX_GEOM_ROWS (8_192) rejected cleanly so `.odiagram` save/reload never fails.
    let mut big_out_doc = Diagram::new();
    big_out_doc.next_id = 100;
    let n_big = MAX_GEOM_ROWS + 50; // 8_242 vertices < MAX_BOOL_VERTICES (16_384)
    let mut big_rows = Vec::with_capacity(n_big + 1);
    for i in 0..n_big {
        let a = (i as f64) * TAU / (n_big as f64);
        // Slightly radial sawtooth so vertices are NOT collinear and survive cleanup.
        let r = if i % 2 == 0 { 10.0 } else { 9.8 };
        let x = 10.0 + r * a.cos();
        let y = 10.0 + r * a.sin();
        if i == 0 {
            big_rows.push(GeomRow::MoveTo { x, y });
        } else {
            big_rows.push(GeomRow::LineTo { x, y });
        }
    }
    big_rows.push(GeomRow::LineTo { x: 20.0, y: 10.0 });
    let mut big_sh = Shape::new_rect(1, 0.0, 0.0, 20.0, 20.0);
    big_sh.geoms = vec![GeomSection { ix: 0, rows: big_rows, ..Default::default() }];
    let small_sh = Shape::new_rect(2, 9.0, 9.0, 2.0, 2.0);
    big_out_doc.pages[0].add_shape(big_sh);
    big_out_doc.pages[0].add_shape(small_sh);
    assert_eq!(
        boolean_shapes_ops(&big_out_doc, 0, &[1, 2], BoolOp::Union),
        Err(BooleanError::TooManyVertices)
    );

    // 4. Hostile O(N^2) overlapping-AABB non-intersecting long diagonal strips must trigger MAX_BOOL_PAIR_CHECKS fast.
    let mut diag_polys = Vec::with_capacity(60);
    // 60 polygons × 25 disjoint long thin diagonal triangles each = 1500 triangles (4500 verts,
    // ~10M pairwise overlapping AABBs, 0 intersections) -> must hit MAX_BOOL_PAIR_CHECKS cleanly!
    for p in 0..60usize {
        let mut rings = Vec::with_capacity(25);
        for k in 0..25usize {
            let idx = (p * 25 + k) as f64;
            let off = idx * 0.004;
            rings.push(vec![
                (off, 0.0),
                (off + 0.001, 0.0),
                (off + 10.0, 10.0),
            ]);
        }
        diag_polys.push(rings);
    }
    let t0 = Instant::now();
    let diag_res = boolean_polygons(&diag_polys, BoolOp::Union);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "hostile overlapping-AABB diagonals took {:?}",
        t0.elapsed()
    );
    assert_eq!(
        diag_res,
        Err(BooleanError::TooManyIntersections),
        "MAX_BOOL_PAIR_CHECKS must bound non-intersecting overlapping-AABB O(N^2) inputs"
    );

    // 5. Self-intersecting symmetric bowtie [(0,0),(2,2),(2,0),(0,2)] planarizes cleanly (area = 2.0).
    let bowtie = vec![(0.0, 0.0), (2.0, 2.0), (2.0, 0.0), (0.0, 2.0)];
    let far_sq = vec![(10.0, 10.0), (11.0, 10.0), (11.0, 11.0), (10.0, 11.0)];
    let bow_res = boolean_polygons(&[vec![bowtie], vec![far_sq]], BoolOp::Union)
        .expect("symmetric bowtie must planarize instead of rejecting as NoClosedGeometry");
    assert!((polygon_area(&bow_res[0]) - 3.0).abs() < 1e-5);

    // 6. Scale-independent T-junction on long segment (len = 1e6, touch at x = 0.01).
    let long_a = vec![(0.0, 0.0), (1_000_000.0, 0.0), (1_000_000.0, 10.0), (0.0, 10.0)];
    let tip_b = vec![(0.01, -1.0), (0.02, -1.0), (0.02, 0.0), (0.01, 0.0)];
    let long_u = boolean_polygons(&[vec![long_a], vec![tip_b]], BoolOp::Union).unwrap();
    assert!((polygon_area(&long_u[0]) - (10_000_000.0 + 0.01)).abs() < 1e-3);

    // 7. Group with non-empty children rejected cleanly by `boolean_shapes_ops`.
    let mut grp_doc = Diagram::new();
    let mut grp = Shape::new_rect(1, 0.0, 0.0, 2.0, 2.0);
    grp.kind = ShapeKind::Group;
    grp.children = vec![3];
    grp_doc.pages[0].add_shape(grp);
    grp_doc.pages[0].add_shape(Shape::new_rect(2, 1.0, 1.0, 2.0, 2.0));
    grp_doc.pages[0].shapes.push(Shape::new_rect(3, 0.0, 0.0, 1.0, 1.0));
    assert_eq!(
        boolean_shapes_ops(&grp_doc, 0, &[1, 2], BoolOp::Union),
        Err(BooleanError::NoClosedGeometry(1))
    );

    // 8. `insert_vertex_ops` with `after_row_ix == sub_end - 1` keeps closed polygon closed!
    let mut ins_doc = Diagram::new();
    ins_doc.pages[0].add_shape(Shape::new_rect(1, 1.0, 1.0, 2.0, 2.0)); // 5 rows: 0..=4
    let ins_ops = insert_vertex_ops(&ins_doc, 0, 1, 0, 4, (1.0, 2.0)).expect("insert at seam");
    let mut ihist = History::new();
    ihist.run(&mut ins_doc, "ins_seam", ins_ops);
    let ish = ins_doc.pages[0].shape(1).unwrap();
    assert_eq!(ish.geoms[0].rows.len(), 6);
    let ipaths = lower_shape_geoms(&ish.geoms, ish.xform.width, ish.xform.height);
    assert!(ipaths[0].filled, "polygon must stay filled after inserting at closing seam");
    assert!(
        ipaths[0].steps.iter().any(|s| matches!(s, PathStep::Close)),
        "polygon must emit PathStep::Close after inserting at closing seam"
    );

    // 9. Degenerate 2-point closed freehand stroke rejected cleanly.
    assert_eq!(
        fit_freehand_to_shape_ops(
            &ins_doc,
            0,
            &[(0.0, 0.0), (1.0, 0.0)],
            true,
            Stroke::default(),
            Fill::None,
        ),
        Err(PathEditError::InsufficientPoints)
    );

    // 10. FeetInches carry-over rounding & overflow guards (never emits "inf mm"!).
    assert_eq!(format_dimension_length(11.995, DimensionUnit::FeetInches), "1' 0\"");
    assert_eq!(format_dimension_length(11.9999, DimensionUnit::FeetInches), "1' 0\"");
    assert_eq!(format_dimension_length(23.996, DimensionUnit::FeetInches), "2' 0\"");
    assert_eq!(format_dimension_length(11.99, DimensionUnit::FeetInches), "0' 11.99\"");
    assert_eq!(format_dimension_length(0.0, DimensionUnit::FeetInches), "0' 0\"");
    assert_eq!(format_dimension_length(f64::NAN, DimensionUnit::FeetInches), "");
    for unit in [
        DimensionUnit::Inches,
        DimensionUnit::FeetInches,
        DimensionUnit::Millimeters,
        DimensionUnit::Centimeters,
        DimensionUnit::Meters,
    ] {
        let s = format_dimension_length(f64::MAX, unit);
        assert!(
            !s.to_ascii_lowercase().contains("inf") && !s.contains("NaN"),
            "f64::MAX produced non-finite label for {unit:?}: {s}"
        );
    }
}
