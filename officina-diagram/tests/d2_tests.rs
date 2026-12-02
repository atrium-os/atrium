//! Phase D2 tests for `officina-diagram`:
//! - Static & dynamic glue (including rotated shapes and nested Groups)
//! - Orthogonal obstacle-avoiding A* routing, clearance, L/Z fallback, parallel nudge,
//!   overlapping-shape fallback, self-loops, straight/curved routing, manual waypoints,
//!   and 20-connector live reroute benchmark (< 8 ms in release mode)
//! - Sweep-line line jumps (`LineJumpCode` 0..=5, per-shape overrides, `Arc`/`Gap`/`Square`,
//!   `MAX_JUMPS_PER_CONNECTOR`, `MAX_JUMPS_PER_PAGE`, wired into `draw.rs`)
//! - All 45 Visio arrowheads (0..=45), sizes 0..=6, shaft trimming, and 24 dash patterns (0..=23)
//! - Containers, ordered Lists, cross-functional Swimlanes, anchored Callouts,
//!   `User.msvStructureType` / `DEPENDSON`, and Data Graphics lowering in `draw.rs`
//! - All 7 built-in clean-room stencil packs (geometry, round-trip, instantiation, SVG)

use std::time::Instant;

use officina_diagram::arrows::{
    arrow_name, build_arrow, is_visio_line_none, trim_polyline, visio_dash_lengths_pt,
    visio_dash_name, visio_dash_pattern, MAX_ARROW_STYLE, VISIO_LINE_PATTERN_COUNT,
};
use officina_diagram::containers::{
    add_member_to_container, attach_callout, format_relationships_formula, layout_list,
    layout_swimlane_pool, move_container_with_members, parse_depends_on_refs,
    remove_member_from_container, reorder_list_member, sync_cells_from_structure,
    sync_structure_from_cells, update_callouts_for_target, update_container_bounds,
    CELL_RELATIONSHIPS, CELL_STRUCTURE_TYPE, DEPENDSON_CALLOUT_TARGET, DEPENDSON_CONTAINED_BY,
};
use officina_diagram::draw::{draw_page, DrawItem, DrawOptions, DrawPaint};
use officina_diagram::geom::{lower_shape_geoms, PathStep};
use officina_diagram::jumps::{
    apply_jumps_to_polyline, find_line_jumps, find_line_jumps_with_meta, ConnectorJumpMeta,
    JumpCode, JumpOptions, JumpStyle,
};
use officina_diagram::model::*;
use officina_diagram::native::{read_stencil, write_stencil};
use officina_diagram::routing::{
    clear_manual_waypoints, manual_waypoints, reroute_connected, resolve_glue_endpoint,
    route_connector, route_connector_steps, set_manual_waypoints, shape_page_aabb, LineRouteExt,
    RouteOptions, RouteStyle,
};
use officina_diagram::stencils::{builtin_stencils, find_builtin_stencil, instantiate_master, BUILTIN_STENCIL_NAMES};
use officina_diagram::svg::write_page_svg;
use officina_text::layout::FixedFonts;

fn make_connect(from_sheet: ShapeId, from_part: i32, to_sheet: ShapeId, to_part: i32) -> Connect {
    Connect {
        from_sheet,
        from_cell: if from_part == FROM_PART_BEGIN { "BeginX".into() } else { "EndX".into() },
        from_part,
        to_sheet,
        to_cell: if to_part == TO_PART_WHOLE_SHAPE {
            "PinX".into()
        } else {
            format!("Connections.X{}", (to_part - TO_PART_CONNECTION_BASE) + 1)
        },
        to_part,
    }
}

fn seg_intersects_box_interior(p0: (f64, f64), p1: (f64, f64), b: [f64; 4]) -> bool {
    let eps = 1e-4;
    let x0 = p0.0.min(p1.0);
    let x1 = p0.0.max(p1.0);
    let y0 = p0.1.min(p1.1);
    let y1 = p0.1.max(p1.1);
    x1 > b[0] + eps && x0 < b[2] - eps && y1 > b[1] + eps && y0 < b[3] - eps
}

// ── 1. Static & Dynamic Glue (Rotated + Grouped Subshapes) ───────────────────

#[test]
fn static_and_dynamic_glue_with_rotation_and_groups() {
    let mut page = Page::new(1, "Glue");

    // Group at (2.0, 2.0) size 4x4 containing child box 2 at local (1.0, 1.0) size 1x1.
    let mut grp = Shape::new_rect(1, 2.0, 2.0, 4.0, 4.0);
    grp.kind = ShapeKind::Group;
    grp.children = vec![2];
    let child = Shape::new_rect(2, 1.0, 1.0, 1.0, 1.0);
    // Target box 3 rotated 90 degrees CCW at (7.0, 3.0) size 2x1.
    let mut target = Shape::new_rect(3, 7.0, 3.0, 2.0, 1.0);
    target.xform.angle = std::f64::consts::FRAC_PI_2;

    page.shapes = vec![grp, child, target];
    page.top_level = vec![1, 3];

    // Static glue to child's East port (index 1: local (1.0, 0.5) -> group (2.0, 1.5) -> page (4.0, 3.5)).
    let c_static = make_connect(10, FROM_PART_BEGIN, 2, TO_PART_CONNECTION_BASE + 1);
    let p_static = resolve_glue_endpoint(&page, &c_static, None).unwrap();
    assert!((p_static.pos.0 - 4.0).abs() < 1e-6, "got {:?}", p_static.pos);
    assert!((p_static.pos.1 - 3.5).abs() < 1e-6, "got {:?}", p_static.pos);
    assert!((p_static.dir.0 - 1.0).abs() < 1e-6 && p_static.dir.1.abs() < 1e-6);
    assert!(!p_static.is_dynamic);

    // Static glue to rotated target's local East port (index 1) -> rotated 90° CCW points North (0, 1)!
    let c_rot = make_connect(10, FROM_PART_END, 3, TO_PART_CONNECTION_BASE + 1);
    let p_rot = resolve_glue_endpoint(&page, &c_rot, None).unwrap();
    assert!(p_rot.dir.0.abs() < 1e-6 && (p_rot.dir.1 - 1.0).abs() < 1e-6, "rotated dir {:?}", p_rot.dir);

    // Dynamic glue (`ToPart == 3`) tracks nearest facing port as target moves N/S/E/W.
    let mut page2 = Page::new(1, "DynGlue");
    let a = Shape::new_rect(1, 4.0, 4.0, 1.5, 1.0); // center (4.75, 4.5)
    let b = Shape::new_rect(2, 8.0, 4.0, 1.5, 1.0); // East of A
    let conn = Shape::new_connector(3, 0.0, 0.0, 1.0, 0.0);
    page2.add_shape(a);
    page2.add_shape(b);
    page2.add_shape(conn);
    page2.connects.push(make_connect(3, FROM_PART_BEGIN, 1, TO_PART_WHOLE_SHAPE));
    page2.connects.push(make_connect(3, FROM_PART_END, 2, TO_PART_WHOLE_SHAPE));

    reroute_connected(&mut page2, &[2]);
    let l_east = page2.shape(3).unwrap().line_1d.unwrap();
    assert!((l_east.begin_x - 5.5).abs() < 1e-6, "East port x=5.5, got {}", l_east.begin_x);
    assert!((l_east.end_x - 8.0).abs() < 1e-6, "West port x=8.0, got {}", l_east.end_x);

    // Move B directly North of A -> should dynamically switch to North/South ports!
    page2.shape_mut(2).unwrap().xform = Xform2D::rect(4.0, 7.0, 1.5, 1.0);
    reroute_connected(&mut page2, &[2]);
    let l_north = page2.shape(3).unwrap().line_1d.unwrap();
    assert!((l_north.begin_y - 5.0).abs() < 1e-6, "North port y=5.0, got {}", l_north.begin_y);
    assert!((l_north.end_y - 7.0).abs() < 1e-6, "South port y=7.0, got {}", l_north.end_y);

    // Dynamic glue on a shape with NO connection points uses exact boundary intersection.
    page2.shape_mut(2).unwrap().connection_points.clear();
    let dyn_no_ports = make_connect(3, FROM_PART_END, 2, TO_PART_WHOLE_SHAPE);
    let res = resolve_glue_endpoint(&page2, &dyn_no_ports, Some((4.75, 4.5))).unwrap();
    assert!((res.pos.0 - 4.75).abs() < 1e-6 && (res.pos.1 - 7.0).abs() < 1e-6, "got {:?}", res.pos);
    assert!(res.dir.1 < -0.5);
}

// ── 2. Orthogonal A* Obstacle Avoidance, Fallback, Self-Loop, Parallel Nudge ─

#[test]
fn orthogonal_astar_avoids_obstacles_and_handles_edge_cases() {
    let mut page = Page::new(1, "Routing");
    let src = Shape::new_rect(1, 1.0, 4.0, 1.2, 1.0); // East port (2.2, 4.5)
    let dst = Shape::new_rect(2, 7.0, 4.0, 1.2, 1.0); // West port (7.0, 4.5)
    let obs = Shape::new_rect(3, 3.8, 3.2, 1.6, 2.6); // Directly blocking y=4.5!
    let conn = Shape::new_connector(10, 2.2, 4.5, 7.0, 4.5);

    page.add_shape(src);
    page.add_shape(dst);
    page.add_shape(obs);
    page.add_shape(conn);
    page.connects.push(make_connect(10, FROM_PART_BEGIN, 1, TO_PART_CONNECTION_BASE + 1));
    page.connects.push(make_connect(10, FROM_PART_END, 2, TO_PART_CONNECTION_BASE + 3));

    let opts = RouteOptions::default();
    let pts = route_connector(&page, 10, &opts).unwrap();
    assert!(pts.len() >= 4, "must detour around obstacle, got {:?}", pts);
    assert!((pts[0].0 - 2.2).abs() < 1e-5 && (pts[0].1 - 4.5).abs() < 1e-5);
    assert!((pts.last().unwrap().0 - 7.0).abs() < 1e-5 && (pts.last().unwrap().1 - 4.5).abs() < 1e-5);

    let obs_aabb = shape_page_aabb(&page, 3).unwrap();
    for w in pts.windows(2) {
        let is_ortho = (w[0].0 - w[1].0).abs() < 1e-4 || (w[0].1 - w[1].1).abs() < 1e-4;
        assert!(is_ortho, "non-orthogonal segment {:?} -> {:?}", w[0], w[1]);
        assert!(
            !seg_intersects_box_interior(w[0], w[1], obs_aabb),
            "segment {:?} -> {:?} cut through obstacle {:?}",
            w[0],
            w[1],
            obs_aabb
        );
    }

    // Bounded expansion cap (`max_expansions = 1`) must fall back deterministically to L/Z.
    let tiny_opts = RouteOptions { max_expansions: 1, ..Default::default() };
    let fb = route_connector(&page, 10, &tiny_opts).unwrap();
    assert!(fb.len() >= 2);
    assert!((fb[0].0 - 2.2).abs() < 1e-5);
    assert!((fb.last().unwrap().0 - 7.0).abs() < 1e-5);

    // Overlapping-shape fallback.
    let mut ov_page = Page::new(1, "Overlap");
    ov_page.add_shape(Shape::new_rect(1, 2.0, 2.0, 2.0, 2.0));
    ov_page.add_shape(Shape::new_rect(2, 3.0, 2.5, 2.0, 2.0)); // Overlaps shape 1
    ov_page.add_shape(Shape::new_connector(3, 0.0, 0.0, 1.0, 0.0));
    ov_page.connects.push(make_connect(3, FROM_PART_BEGIN, 1, TO_PART_CONNECTION_BASE + 1));
    ov_page.connects.push(make_connect(3, FROM_PART_END, 2, TO_PART_CONNECTION_BASE + 0));
    let ov_pts = route_connector(&ov_page, 3, &RouteOptions::default()).unwrap();
    assert!(ov_pts.len() >= 2);

    // Self-loop routing (`from_sheet == to_sheet`) stays outside the shape interior!
    let mut loop_page = Page::new(1, "SelfLoop");
    let box_s = Shape::new_rect(1, 3.0, 3.0, 2.0, 1.2);
    loop_page.add_shape(box_s);
    loop_page.add_shape(Shape::new_connector(2, 0.0, 0.0, 1.0, 0.0));
    loop_page.connects.push(make_connect(2, FROM_PART_BEGIN, 1, TO_PART_WHOLE_SHAPE));
    loop_page.connects.push(make_connect(2, FROM_PART_END, 1, TO_PART_WHOLE_SHAPE));
    let loop_pts = route_connector(&loop_page, 2, &RouteOptions::default()).unwrap();
    assert!(loop_pts.len() >= 4, "self-loop needs external perimeter vertices: {:?}", loop_pts);
    let saabb = shape_page_aabb(&loop_page, 1).unwrap();
    let goes_outside = loop_pts
        .iter()
        .any(|&(x, y)| x > saabb[2] + 0.1 || y > saabb[3] + 0.1 || x < saabb[0] - 0.1 || y < saabb[1] - 0.1);
    assert!(goes_outside, "self-loop must loop outside shape AABB: {:?}", loop_pts);
    for w in loop_pts.windows(2) {
        assert!(!seg_intersects_box_interior(w[0], w[1], saabb), "self-loop cut shape interior!");
    }
}

#[test]
fn parallel_nudge_straight_curved_and_manual_waypoints() {
    let mut page = Page::new(1, "ParallelAndModes");
    // Two stacked source/target pairs sharing the exact same vertical midpoint corridor x=4.0.
    page.add_shape(Shape::new_rect(1, 1.0, 5.0, 1.0, 1.0));
    page.add_shape(Shape::new_rect(2, 6.0, 3.0, 1.0, 1.0));
    page.add_shape(Shape::new_rect(3, 1.0, 2.0, 1.0, 1.0));
    page.add_shape(Shape::new_rect(4, 6.0, 6.0, 1.0, 1.0));
    page.add_shape(Shape::new_connector(10, 0.0, 0.0, 1.0, 0.0));
    page.add_shape(Shape::new_connector(11, 0.0, 0.0, 1.0, 0.0));
    page.connects.push(make_connect(10, FROM_PART_BEGIN, 1, TO_PART_CONNECTION_BASE + 1));
    page.connects.push(make_connect(10, FROM_PART_END, 2, TO_PART_CONNECTION_BASE + 3));
    page.connects.push(make_connect(11, FROM_PART_BEGIN, 3, TO_PART_CONNECTION_BASE + 1));
    page.connects.push(make_connect(11, FROM_PART_END, 4, TO_PART_CONNECTION_BASE + 3));

    assert_eq!(reroute_connected(&mut page, &[1, 3]), 2);
    // Extract vertical trunk X coordinates for connectors 10 and 11; they must be separated!
    let trunk_x = |sid: ShapeId| -> f64 {
        let s = page.shape(sid).unwrap();
        let px = s.xform.pin_x;
        s.geoms[0]
            .rows
            .iter()
            .filter_map(|r| match *r {
                GeomRow::LineTo { x, .. } => Some(px + x),
                _ => None,
            })
            .next()
            .unwrap()
    };
    let x10 = trunk_x(10);
    let x11 = trunk_x(11);
    assert!((x10 - x11).abs() > 0.04, "parallel trunks must separate: x10={x10}, x11={x11}");

    // Curved mode emits genuine cubic Bézier geometry and draws with arrowheads.
    let mut doc = Diagram::new();
    doc.pages[0].add_shape(Shape::new_rect(1, 1.0, 2.0, 1.2, 0.8));
    doc.pages[0].add_shape(Shape::new_rect(2, 5.0, 4.5, 1.2, 0.8));
    let mut curved = Shape::new_connector(3, 2.2, 2.4, 5.0, 4.9);
    curved.line_1d.as_mut().unwrap().route_ext = LineRouteExt::Curved as u8;
    curved.style.stroke.as_mut().unwrap().end_arrow = 4;
    doc.pages[0].add_shape(curved);
    doc.pages[0].connects.push(make_connect(3, FROM_PART_BEGIN, 1, TO_PART_CONNECTION_BASE + 1));
    doc.pages[0].connects.push(make_connect(3, FROM_PART_END, 2, TO_PART_CONNECTION_BASE + 3));
    reroute_connected(&mut doc.pages[0], &[1]);

    let steps = route_connector_steps(&doc.pages[0], 3, &RouteOptions::default()).unwrap();
    assert!(steps.iter().any(|s| matches!(s, PathStep::CubicTo(..))));
    let items = draw_page(&doc, 0, &FixedFonts, &DrawOptions::default());
    let has_curved_shaft = items.iter().any(|it| {
        matches!(it, DrawItem::Path { shape_id: Some(3), steps, stroke: Some(_), .. }
            if steps.iter().any(|s| matches!(s, PathStep::CubicTo(..))))
    });
    let has_arrow_head = items.iter().any(|it| {
        matches!(it, DrawItem::Path { shape_id: Some(3), fill: Some(_), stroke: None, .. })
    });
    assert!(has_curved_shaft && has_arrow_head, "curved connector must emit cubic shaft + filled arrowhead");

    // Manual waypoint overrides preserved on partial edits.
    let mut wp_page = Page::new(1, "ManualWP");
    wp_page.add_shape(Shape::new_rect(1, 1.0, 1.0, 1.0, 1.0));
    wp_page.add_shape(Shape::new_rect(2, 6.0, 1.0, 1.0, 1.0));
    let mut mc = Shape::new_connector(3, 2.0, 1.5, 6.0, 1.5);
    set_manual_waypoints(&mut mc, &[(4.0, 5.0)]);
    assert_eq!(manual_waypoints(&mc), vec![(4.0, 5.0)]);
    wp_page.add_shape(mc);
    wp_page.connects.push(make_connect(3, FROM_PART_BEGIN, 1, TO_PART_CONNECTION_BASE + 1));
    wp_page.connects.push(make_connect(3, FROM_PART_END, 2, TO_PART_CONNECTION_BASE + 3));

    wp_page.shape_mut(2).unwrap().xform.pin_y += 1.5;
    reroute_connected(&mut wp_page, &[2]);
    let routed = route_connector(&wp_page, 3, &RouteOptions::default()).unwrap();
    assert!(
        routed.iter().any(|&(x, y)| (x - 4.0).abs() < 1e-4 && (y - 5.0).abs() < 1e-4),
        "manual waypoint (4, 5) must be preserved: {:?}",
        routed
    );
    clear_manual_waypoints(wp_page.shape_mut(3).unwrap());
    assert!(manual_waypoints(wp_page.shape(3).unwrap()).is_empty());

    // Straight mode returns exact 2-point segment.
    let s_pts = route_connector(
        &wp_page,
        3,
        &RouteOptions { style: RouteStyle::Straight, ..Default::default() },
    )
    .unwrap();
    assert_eq!(s_pts.len(), 2);
}

#[test]
fn live_reroute_20_glued_orthogonal_connectors_under_8ms() {
    let mut page = Page::new(1, "Bench20");
    page.width_in = 20.0;
    page.height_in = 16.0;

    // Central hub shape (ID 1) glued to 20 surrounding targets with 12 obstacles in between.
    page.add_shape(Shape::new_rect(1, 9.0, 7.0, 1.6, 1.0));

    for i in 0..20u32 {
        let angle = (i as f64) * std::f64::consts::TAU / 20.0;
        let tx = 9.8 + angle.cos() * 5.5 - 0.6;
        let ty = 7.5 + angle.sin() * 4.5 - 0.4;
        let tid = 10 + i;
        let cid = 100 + i;
        page.add_shape(Shape::new_rect(tid, tx, ty, 1.2, 0.8));
        page.add_shape(Shape::new_connector(cid, 9.8, 7.5, tx + 0.6, ty + 0.4));
        page.connects.push(make_connect(cid, FROM_PART_BEGIN, 1, TO_PART_WHOLE_SHAPE));
        page.connects.push(make_connect(cid, FROM_PART_END, tid, TO_PART_WHOLE_SHAPE));
    }

    // 12 obstacle boxes scattered across the ring between hub and targets.
    for i in 0..12u32 {
        let angle = (i as f64) * std::f64::consts::TAU / 12.0 + 0.15;
        let ox = 9.8 + angle.cos() * 2.8 - 0.4;
        let oy = 7.5 + angle.sin() * 2.3 - 0.35;
        page.add_shape(Shape::new_rect(200 + i, ox, oy, 0.8, 0.7));
    }

    // Warm up once.
    assert_eq!(reroute_connected(&mut page, &[1]), 20);

    // Measure 5 consecutive live drag moves of the central hub shape.
    let mut timings_ms = Vec::new();
    for step in 0..5 {
        let hub = page.shape_mut(1).unwrap();
        hub.xform.pin_x += if step % 2 == 0 { 0.35 } else { -0.25 };
        hub.xform.pin_y += if step % 2 == 0 { 0.2 } else { -0.15 };
        let t0 = Instant::now();
        let rerouted = reroute_connected(&mut page, &[1]);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(rerouted, 20);
        timings_ms.push(ms);
    }
    timings_ms.sort_by(|a, b| a.total_cmp(b));
    let median_ms = timings_ms[timings_ms.len() / 2];
    eprintln!("20-connector orthogonal live reroute timings (ms): {:?}, median = {:.3} ms", timings_ms, median_ms);

    #[cfg(not(debug_assertions))]
    assert!(
        median_ms < 8.0,
        "20-connector live reroute median {:.3} ms exceeded 8.0 ms gate!",
        median_ms
    );
}

// ── 3. Line Jumps / Bridges (Sweep-Line, Codes 0..=5, Bounds, Draw Integration)

#[test]
fn line_jumps_sweep_line_codes_styles_bounds_and_draw_wiring() {
    let h_line = [(1.0, 5.0), (9.0, 5.0)];
    let v_line = [(5.0, 1.0), (5.0, 9.0)];
    let polys: Vec<&[(f64, f64)]> = vec![&h_line, &v_line];

    // 0: None
    assert!(find_line_jumps(&polys, &JumpOptions { code: JumpCode::None, ..Default::default() }).is_empty());

    // 1: Horizontal jumps (connector 0)
    let j_h = find_line_jumps(&polys, &JumpOptions { code: JumpCode::Horizontal, ..Default::default() });
    assert_eq!(j_h.len(), 1);
    assert_eq!(j_h[0].connector_idx, 0);
    assert!((j_h[0].x - 5.0).abs() < 1e-6 && (j_h[0].y - 5.0).abs() < 1e-6);

    // 2: Vertical jumps (connector 1)
    let j_v = find_line_jumps(&polys, &JumpOptions { code: JumpCode::Vertical, ..Default::default() });
    assert_eq!(j_v.len(), 1);
    assert_eq!(j_v[0].connector_idx, 1);

    // 3: LastRouted respects `route_order`
    let meta_lr = [
        ConnectorJumpMeta { route_order: 10, ..Default::default() },
        ConnectorJumpMeta { route_order: 2, ..Default::default() },
    ];
    let j_lr = find_line_jumps_with_meta(&polys, &meta_lr, &JumpOptions { code: JumpCode::LastRouted, ..Default::default() });
    assert_eq!(j_lr.len(), 1);
    assert_eq!(j_lr[0].connector_idx, 0);

    // 4: Top z-order (`DisplayOrder`) -> connector 1 jumps
    let j_top = find_line_jumps(&polys, &JumpOptions { code: JumpCode::DisplayOrder, ..Default::default() });
    assert_eq!(j_top.len(), 1);
    assert_eq!(j_top[0].connector_idx, 1);

    // 5: Bottom z-order (`BottomDisplayOrder`) -> connector 0 jumps
    let j_bot = find_line_jumps(&polys, &JumpOptions { code: JumpCode::BottomDisplayOrder, ..Default::default() });
    assert_eq!(j_bot.len(), 1);
    assert_eq!(j_bot[0].connector_idx, 0);

    // Per-shape override `Some(0)` disables jump on connector 0.
    let meta_off = [
        ConnectorJumpMeta { code_override: Some(0), ..Default::default() },
        ConnectorJumpMeta::default(),
    ];
    let j_off = find_line_jumps_with_meta(&polys, &meta_off, &JumpOptions { code: JumpCode::Horizontal, ..Default::default() });
    assert!(j_off.is_empty());

    // Styles: Arc emits CubicTo, Gap emits MoveTo mid-path, Square emits 4+ LineTo bridge steps.
    let arc_steps = apply_jumps_to_polyline(&h_line, &j_h, JumpStyle::Arc, 0.08);
    assert!(arc_steps.iter().any(|s| matches!(s, PathStep::CubicTo(..))));
    let gap_steps = apply_jumps_to_polyline(&h_line, &j_h, JumpStyle::Gap, 0.08);
    assert_eq!(gap_steps.iter().filter(|s| matches!(s, PathStep::MoveTo(..))).count(), 2);
    let sq_steps = apply_jumps_to_polyline(&h_line, &j_h, JumpStyle::Square, 0.08);
    assert!(sq_steps.len() >= 6);

    // Hard bounds: 80 horizontal x 80 vertical = 6,400 crossings (> MAX_JUMPS_PER_PAGE = 4_096,
    // and 80/connector > MAX_JUMPS_PER_CONNECTOR = 64).
    let mut grid_polys: Vec<Vec<(f64, f64)>> = Vec::with_capacity(160);
    for i in 0..80 {
        let y = 1.0 + i as f64 * 0.1;
        grid_polys.push(vec![(0.0, y), (10.0, y)]);
    }
    for i in 0..80 {
        let x = 1.0 + i as f64 * 0.1;
        grid_polys.push(vec![(x, 0.0), (x, 10.0)]);
    }
    let refs: Vec<&[(f64, f64)]> = grid_polys.iter().map(|v| v.as_slice()).collect();
    let bounded = find_line_jumps(&refs, &JumpOptions { code: JumpCode::Horizontal, ..Default::default() });
    assert_eq!(bounded.len(), MAX_JUMPS_PER_PAGE);
    let mut counts = vec![0usize; refs.len()];
    for j in &bounded {
        counts[j.connector_idx] += 1;
    }
    assert!(counts.iter().all(|&c| c <= MAX_JUMPS_PER_CONNECTOR));

    // End-to-end wiring into `draw_page` + `write_page_svg`.
    let mut doc = Diagram::new();
    doc.pages[0].routing.line_jump_code = JumpCode::Horizontal as u8;
    doc.pages[0].routing.line_jump_style = JumpStyle::Arc as u8;
    doc.pages[0].add_shape(Shape::new_connector(1, 1.0, 4.0, 7.0, 4.0));
    doc.pages[0].add_shape(Shape::new_connector(2, 4.0, 1.0, 4.0, 7.0));
    let items = draw_page(&doc, 0, &FixedFonts, &DrawOptions::default());
    let c1_has_arc = items.iter().any(|it| {
        matches!(it, DrawItem::Path { shape_id: Some(1), steps, stroke: Some(_), .. }
            if steps.iter().any(|s| matches!(s, PathStep::CubicTo(..))))
    });
    assert!(c1_has_arc, "draw_page must emit arc jump on crossing horizontal connector");
    let svg = write_page_svg(&doc, 0, &FixedFonts, &DrawOptions::default());
    assert!(svg.contains("C") && svg.contains("</svg>"));
}

// ── 4. All 45 Visio Arrowheads + Shaft Trimming + 24 Dash Patterns ───────────

#[test]
fn all_45_arrowheads_shaft_trimming_and_24_dash_patterns() {
    assert!(build_arrow(0, 2, (2.0, 1.0), (1.0, 0.0), 0.02).is_none());
    assert_eq!(arrow_name(0), "None");

    // Verify every style 1..=45 across all sizes 0..=6.
    for style in 1..=MAX_ARROW_STYLE {
        assert!(!arrow_name(style).is_empty());
        let g_small = build_arrow(style, 0, (3.0, 2.0), (1.0, 0.0), 0.03).expect("style valid");
        let g_large = build_arrow(style, 6, (3.0, 2.0), (1.0, 0.0), 0.03).expect("style valid");
        assert!(g_small.fill.is_some() || g_small.stroke.is_some(), "style {style} empty");
        assert!(g_small.trim_in.is_finite() && g_small.trim_in >= 0.0);
        assert!(g_large.trim_in >= g_small.trim_in - 1e-9, "style {style} trim must scale with size");

        for size in 0..=6u8 {
            let g = build_arrow(style, size, (3.0, 2.0), (0.6, 0.8), 0.02).unwrap();
            for vp in g.fill.iter().chain(g.stroke.iter()) {
                assert!(!vp.steps.is_empty());
                let aabb = vp.aabb().expect("finite aabb");
                assert!(aabb.iter().all(|v| v.is_finite()));
            }
        }
    }

    // Thick-stroke shaft trimming check: sharp filled/hollow arrows & UML diamonds trim back from tip!
    for sharp in [2u8, 3, 4, 5, 11, 16, 20, 22, 33, 34, 45] {
        let g = build_arrow(sharp, 2, (5.0, 2.0), (1.0, 0.0), 4.0 / 72.0).unwrap();
        assert!(g.trim_in > 0.05, "sharp/hollow style {sharp} must trim thick shaft: got {}", g.trim_in);
        let trimmed = trim_polyline(&[(0.0, 2.0), (5.0, 2.0)], 0.0, g.trim_in);
        assert!(trimmed.last().unwrap().0 < 5.0 - 0.05);
    }

    // Render all 45 arrowheads on a gallery page -> valid SVG (and PNG if enabled).
    let mut gallery = Diagram::new();
    gallery.pages[0].width_in = 14.0;
    gallery.pages[0].height_in = 14.0;
    gallery.pages[0].routing.line_jump_code = 0;
    for style in 1..=MAX_ARROW_STYLE {
        let row = ((style - 1) / 5) as f64;
        let col = ((style - 1) % 5) as f64;
        let x = 0.6 + col * 2.6;
        let y = 13.0 - row * 1.3;
        let mut c = Shape::new_connector(style as u32, x, y, x + 1.8, y);
        if let Some(st) = c.style.stroke.as_mut() {
            st.width_pt = 1.5;
            st.begin_arrow = style;
            st.end_arrow = style;
        }
        gallery.pages[0].add_shape(c);
    }
    let svg = write_page_svg(&gallery, 0, &FixedFonts, &DrawOptions::default());
    assert!(svg.starts_with("<?xml") && svg.contains("</svg>"));
    assert!(svg.matches("<path ").count() >= 90, "expected shaft + arrowhead paths for all 45 styles");

    // Verify all 24 Visio line dash patterns (0..=23).
    assert!(is_visio_line_none(0));
    assert!(!is_visio_line_none(1));
    assert!(visio_dash_lengths_pt(0, 1.0).is_none());
    assert!(visio_dash_lengths_pt(1, 1.0).is_none());
    assert_eq!(visio_dash_pattern(1, 1.0), DashPattern::Solid);
    for pid in 0..(VISIO_LINE_PATTERN_COUNT as u8) {
        assert!(!visio_dash_name(pid).is_empty());
        if pid >= 2 {
            let l1 = visio_dash_lengths_pt(pid, 1.0).expect("dash lengths");
            let l2 = visio_dash_lengths_pt(pid, 2.0).expect("dash lengths");
            assert!(l1.len() >= 2 && l1.len() % 2 == 0, "pattern {pid} must have even dash/gap pairs");
            for (&a, &b) in l1.iter().zip(l2.iter()) {
                assert!(a > 0.0 && (b - a * 2.0).abs() < 1e-9, "pattern {pid} must scale linearly with width");
            }
            let dp = visio_dash_pattern(pid, 1.5);
            assert_ne!(dp, DashPattern::Solid, "pattern {pid} must not map to Solid");
        }
    }
}

// ── 5. Containers, Lists/Swimlanes, Callouts & Data Graphics ─────────────────

#[test]
fn containers_lists_swimlanes_callouts_and_data_graphics() {
    // DEPENDSON parsing + cell sync.
    let f = format_relationships_formula(DEPENDSON_CONTAINED_BY, 42);
    assert_eq!(parse_depends_on_refs(&f), vec![(DEPENDSON_CONTAINED_BY, 42)]);

    let mut page = Page::new(1, "Structures");
    let mut box_c = Shape::new_rect(1, 1.0, 1.0, 2.0, 2.0);
    box_c.cells.insert(CELL_STRUCTURE_TYPE.into(), Cell::str("Container"));
    let mut m1 = Shape::new_rect(2, 1.5, 1.5, 1.0, 0.8);
    m1.cells.insert(CELL_RELATIONSHIPS.into(), Cell::str(format_relationships_formula(DEPENDSON_CONTAINED_BY, 1)));
    let m2 = Shape::new_rect(3, 5.0, 4.0, 1.2, 1.0);
    page.add_shape(box_c);
    page.add_shape(m1);
    page.add_shape(m2);

    sync_structure_from_cells(&mut page);
    assert_eq!(page.shape(1).unwrap().structure.members, vec![2]);

    // Adding m2 outside container bounds auto-expands container 1.
    assert!(add_member_to_container(&mut page, 1, 3));
    let caabb = shape_page_aabb(&page, 1).unwrap();
    let m2_aabb = shape_page_aabb(&page, 3).unwrap();
    assert!(caabb[2] >= m2_aabb[2] + 0.2 && caabb[3] >= m2_aabb[3] + 0.2);

    // Moving container moves all members together.
    let moved = move_container_with_members(&mut page, 1, 1.0, 0.5);
    assert!(moved.contains(&1) && moved.contains(&2) && moved.contains(&3));
    assert!((shape_page_aabb(&page, 3).unwrap()[0] - (m2_aabb[0] + 1.0)).abs() < 1e-6);

    // Locked container rejects add/remove.
    if let StructureKind::Container { ref mut lock_membership, .. } = page.shape_mut(1).unwrap().structure.kind {
        *lock_membership = true;
    }
    assert!(!remove_member_from_container(&mut page, 1, 3));

    // Ordered List layout & reorder.
    let mut list = Shape::new_rect(20, 1.0, 6.0, 2.0, 1.0);
    list.structure.kind = StructureKind::List { horizontal: true, spacing_in: 0.2 };
    page.add_shape(list);
    page.add_shape(Shape::new_rect(21, 0.0, 0.0, 1.0, 0.8));
    page.add_shape(Shape::new_rect(22, 0.0, 0.0, 1.5, 0.8));
    assert!(add_member_to_container(&mut page, 20, 21));
    assert!(add_member_to_container(&mut page, 20, 22));
    assert!(page.shape(21).unwrap().xform.pin_x < page.shape(22).unwrap().xform.pin_x);
    assert!(reorder_list_member(&mut page, 20, 22, 0));
    assert!(page.shape(22).unwrap().xform.pin_x < page.shape(21).unwrap().xform.pin_x);
    assert!(!layout_list(&mut page, 20)); // Already laid out cleanly -> idempotent.

    // Cross-functional Swimlane pool + 2 lanes + inner task.
    let mut pool = Shape::new_rect(30, 0.5, 1.0, 6.0, 3.0);
    pool.structure.kind = StructureKind::Swimlane { horizontal: true, header_in: 0.4 };
    let mut lane_a = Shape::new_rect(31, 0.9, 2.5, 5.0, 1.2);
    lane_a.structure.kind = StructureKind::Swimlane { horizontal: true, header_in: 0.3 };
    let mut lane_b = Shape::new_rect(32, 0.9, 1.0, 4.0, 1.5);
    lane_b.structure.kind = StructureKind::Swimlane { horizontal: true, header_in: 0.3 };
    let task = Shape::new_rect(33, 2.0, 1.4, 1.2, 0.6);
    lane_b.structure.members = vec![33];
    pool.structure.members = vec![31, 32];
    for s in [pool, lane_a, lane_b, task] {
        page.add_shape(s);
    }
    assert!(layout_swimlane_pool(&mut page, 30));
    let la = shape_page_aabb(&page, 31).unwrap();
    let lb = shape_page_aabb(&page, 32).unwrap();
    assert!((la[2] - lb[2]).abs() < 1e-6, "swimlanes must align uniform right edge");
    assert!((la[1] - lb[3]).abs() < 1e-6, "swimlanes must stack contiguously with zero gap");

    // Callout anchored to target tracks target moves.
    let target = Shape::new_rect(40, 2.0, 2.0, 1.5, 1.0);
    let callout = Shape::new_rect(41, 5.0, 4.0, 1.6, 0.8);
    page.add_shape(target);
    page.add_shape(callout);
    assert!(attach_callout(&mut page, 41, 40));
    let tail_before = page.shape(41).unwrap().controls[0].x;
    assert_eq!(
        parse_depends_on_refs(page.shape(41).unwrap().structure.relationships.as_deref().unwrap()),
        vec![(DEPENDSON_CALLOUT_TARGET, 40)]
    );
    page.shape_mut(40).unwrap().xform.pin_x += 4.0;
    assert_eq!(update_callouts_for_target(&mut page, &[40]), 1);
    let tail_after = page.shape(41).unwrap().controls[0].x;
    assert!((tail_after - tail_before).abs() > 1.0, "callout tail must follow moved target");
    sync_cells_from_structure(&mut page);
    let _ = update_container_bounds(&mut page, 1, 0.25);

    // Data Graphics lowering (`ColorByValue`, `TextCallout`, `DataBar`, `IconSet`) in `draw.rs`.
    let mut doc = Diagram::new();
    let mut s = Shape::new_rect(50, 2.0, 3.0, 2.0, 1.2);
    s.properties = vec![
        ShapeProperty { name: "Status".into(), value: "Healthy".into(), ..Default::default() },
        ShapeProperty { name: "Progress".into(), value: "75%".into(), ..Default::default() },
        ShapeProperty { name: "Score".into(), value: "92".into(), ..Default::default() },
    ];
    s.data_graphic = Some(DataGraphic {
        master_id: None,
        rules: vec![
            DataGraphicRule::ColorByValue {
                prop: "Status".into(),
                rules: vec![("Healthy".into(), Color::rgb(0xBB, 0xF7, 0xD0))],
            },
            DataGraphicRule::TextCallout {
                prop: "Status".into(),
                label: "State".into(),
            },
            DataGraphicRule::DataBar {
                prop: "Progress".into(),
                min: 0.0,
                max: 100.0,
                color: Color::rgb(0x25, 0x63, 0xEB),
            },
            DataGraphicRule::IconSet {
                prop: "Score".into(),
                thresholds: vec![50.0, 80.0],
            },
        ],
    });
    doc.pages[0].add_shape(s);

    let items = draw_page(&doc, 0, &FixedFonts, &DrawOptions::default());
    // ColorByValue overrode shape fill to #BBF7D0.
    assert!(items.iter().any(|it| matches!(
        it,
        DrawItem::Path { shape_id: Some(50), fill: Some(DrawPaint::Solid(c)), .. } if *c == rgb(0xBB, 0xF7, 0xD0)
    )));
    // TextCallout emitted badge text "State: Healthy".
    assert!(items.iter().any(|it| matches!(
        it,
        DrawItem::Text { shape_id: 50, plain_text, .. } if plain_text == "State: Healthy"
    )));
    // DataBar emitted blue progress bar fill (#2563EB).
    assert!(items.iter().any(|it| matches!(
        it,
        DrawItem::Path { shape_id: Some(50), fill: Some(DrawPaint::Solid(c)), .. } if *c == rgb(0x25, 0x63, 0xEB)
    )));
    // IconSet emitted green status circle (#16A34A for score 92 >= 80).
    assert!(items.iter().any(|it| matches!(
        it,
        DrawItem::Path { shape_id: Some(50), fill: Some(DrawPaint::Solid(c)), .. } if *c == rgb(0x16, 0xA3, 0x4A)
    )));
    let svg = write_page_svg(&doc, 0, &FixedFonts, &DrawOptions::default());
    assert!(svg.contains("State: Healthy") && svg.contains("#bbf7d0") && svg.contains("#2563eb"));
}

// ── 6. All 9 Built-in Clean-Room Stencil Packs ───────────────────────────────

#[test]
fn nine_builtin_stencil_packs_valid_roundtrip_and_render() {
    let packs = builtin_stencils();
    assert_eq!(packs.len(), 9);
    let expected_min = [
        ("Basic Shapes", 12usize),
        ("Flowchart", 12),
        ("UML", 12),
        ("Network & Cloud", 13),
        ("Org Chart", 6),
        ("Entity-Relationship", 6),
        ("BPMN & Swimlanes", 12),
        ("Floor Plan & Architecture", 10),
        ("UI Wireframe & Mobile", 10),
    ];
    let mut seen_ids = std::collections::HashSet::new();
    let mut seen_uids = std::collections::HashSet::new();

    for (idx, ((exp_name, min_count), pack)) in expected_min.iter().zip(packs.iter()).enumerate() {
        assert_eq!(pack.name, *exp_name);
        assert_eq!(BUILTIN_STENCIL_NAMES[idx], *exp_name);
        assert!(find_builtin_stencil(exp_name).is_some());
        assert!(
            pack.masters.len() >= *min_count,
            "pack {} has {} masters, expected >= {}",
            pack.name,
            pack.masters.len(),
            min_count
        );

        // Native `.ostencil` container round-trip must be byte-for-byte lossless.
        let bytes = write_stencil(pack).expect("write_stencil");
        let rt = read_stencil(&bytes).expect("read_stencil");
        assert_eq!(&rt, pack, "stencil {} round-trip mismatch", pack.name);

        // Instantiate every master onto a showcase page and render to SVG.
        let mut doc = Diagram::new();
        doc.pages[0].width_in = 16.0;
        doc.pages[0].height_in = 12.0;
        for (mi, m) in pack.masters.iter().enumerate() {
            assert!(seen_ids.insert(m.id), "duplicate master id {}", m.id);
            assert!(seen_uids.insert(m.unique_id.clone()), "duplicate unique_id {}", m.unique_id);
            assert!(!m.name.is_empty() && !m.prompt.is_empty());

            let root = m.root_shape().expect("master root shape");
            let paths = lower_shape_geoms(&root.geoms, root.xform.width, root.xform.height);
            assert!(!paths.is_empty(), "master {} lowered to 0 paths", m.name);
            for vp in &paths {
                let aabb = vp.aabb().expect("finite path aabb");
                assert!(aabb.iter().all(|v| v.is_finite()));
            }

            let col = (mi % 4) as f64;
            let row = (mi / 4) as f64;
            let sid = instantiate_master(&mut doc, 0, m, 2.0 + col * 3.5, 10.0 - row * 2.5)
                .expect("instantiate_master");
            assert!(doc.pages[0].shape(sid).is_some());
        }

        let svg = write_page_svg(&doc, 0, &FixedFonts, &DrawOptions::default());
        assert!(svg.starts_with("<?xml") && svg.contains("</svg>"));
        assert!(svg.matches("<path ").count() >= pack.masters.len());
    }
}

// ── 7. Regressions for Phase D2 Spec-Reviewer Findings ───────────────────────

#[test]
fn reviewer_findings_d2_regressions() {
    use officina_diagram::containers::update_callout_anchor;
    use officina_diagram::geom::{apply, shape_to_parent};
    use officina_diagram::routing::shape_page_affine;
    use officina_diagram::units::Unit;

    // 1. Must-fix #1: instantiate_master must never collide on numeric `m.id` when `unique_id` differs.
    {
        let basic = &builtin_stencils()[0];
        let mut doc = Diagram::new();
        let s0 = instantiate_master(&mut doc, 0, &basic.masters[0], 1.0, 1.0).unwrap();
        let s1 = instantiate_master(&mut doc, 0, &basic.masters[1], 3.0, 1.0).unwrap();
        let s2 = instantiate_master(&mut doc, 0, &basic.masters[2], 5.0, 1.0).unwrap();
        let s3 = instantiate_master(&mut doc, 0, &basic.masters[3], 7.0, 1.0).unwrap();

        // Also craft a master whose numeric `id` collides directly with `doc.masters[1].id`
        // but has a distinct `unique_id`.
        let mut colliding = basic.masters[4].clone();
        colliding.id = doc.masters[1].id;
        colliding.unique_id = "officina:test:colliding-id".into();
        let s4 = instantiate_master(&mut doc, 0, &colliding, 9.0, 1.0).unwrap();

        assert_eq!(doc.masters.len(), 5, "all 5 distinct masters must be embedded");
        let expected_names = [
            (s0, "Rectangle"),
            (s1, "Rounded Rectangle"),
            (s2, "Circle / Ellipse"),
            (s3, "Diamond"),
            (s4, colliding.name.as_str()),
        ];
        for (sid, exp_name) in expected_names {
            let mid = doc.pages[0].shape(sid).unwrap().master_id.unwrap();
            let master = doc.master(mid).unwrap();
            assert_eq!(master.name, exp_name, "shape {sid} bound to wrong master");
        }
    }

    // 2. Must-fix #2: 2,000 overlapping non-crossing horizontal segments stay strictly bounded.
    {
        let mut polys: Vec<Vec<(f64, f64)>> = Vec::with_capacity(2_000);
        for i in 0..2_000 {
            let y = 1.0 + (i as f64) * 0.005;
            polys.push(vec![(0.0, y), (10.0, y)]);
        }
        let refs: Vec<&[(f64, f64)]> = polys.iter().map(|v| v.as_slice()).collect();
        let t0 = Instant::now();
        let jumps = find_line_jumps(&refs, &JumpOptions { code: JumpCode::Horizontal, ..Default::default() });
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(jumps.is_empty());
        assert!(elapsed_ms < 500.0, "bounded sweep-line took {elapsed_ms:.2} ms");
    }

    // 3. Should-fix #3: Callout inside a translated Group resolves anchor in true local space.
    {
        let mut page = Page::new(1, "GroupedCallout");
        let mut grp = Shape::new_rect(1, 3.0, 2.0, 4.0, 4.0);
        grp.kind = ShapeKind::Group;
        grp.children = vec![2];
        let callout = Shape::new_rect(2, 1.0, 1.0, 1.5, 0.8); // page box: [4..5.5, 3..3.8]
        let target = Shape::new_rect(3, 8.0, 3.0, 1.0, 1.0);  // page box: [8..9, 3..4]
        page.shapes = vec![grp, callout, target];
        page.top_level = vec![1, 3];
        assert!(attach_callout(&mut page, 2, 3));
        assert!(update_callout_anchor(&mut page, 2));

        let c_xf = shape_page_affine(&page, 2).unwrap();
        let ctrl = &page.shape(2).unwrap().controls[0];
        let tail_page = apply(&c_xf, ctrl.x, ctrl.y);
        assert!((tail_page.0 - 8.0).abs() < 1e-5, "expected x=8.0 on target border, got {:?}", tail_page);
        assert!(tail_page.1 >= 3.0 - 1e-5 && tail_page.1 <= 4.0 + 1e-5);
        let _ = shape_to_parent(&page.shape(2).unwrap().xform);
    }

    // 4. Should-fix #5: Grouped master instantiates and remaps all child shapes cleanly.
    {
        let mut grp = Shape::new_rect(10, 0.0, 0.0, 2.0, 1.5);
        grp.kind = ShapeKind::Group;
        grp.children = vec![11, 12];
        let c1 = Shape::new_rect(11, 0.1, 0.1, 0.8, 0.8);
        let c2 = Shape::new_rect(12, 1.1, 0.1, 0.8, 0.8);
        let master = Master {
            id: 777,
            name: "GroupedWidget".into(),
            prompt: "Grouped master".into(),
            unique_id: "officina:test:grouped-widget".into(),
            master_type: MasterType::Normal,
            shapes: vec![grp, c1, c2],
            root_shapes: vec![10],
            icon_png: None,
        };
        let mut doc = Diagram::new();
        let root_id = instantiate_master(&mut doc, 0, &master, 4.0, 4.0).unwrap();
        let page = &doc.pages[0];
        assert_eq!(page.top_level, vec![root_id], "only group root is top-level");
        let inst_root = page.shape(root_id).unwrap();
        assert_eq!(inst_root.children.len(), 2);
        for &cid in &inst_root.children {
            assert_ne!(cid, 11);
            assert_ne!(cid, 12);
            let child = page.shape(cid).expect("cloned child must exist on page");
            assert_eq!(child.master_id, inst_root.master_id);
            assert!(matches!(child.master_shape_id, Some(11) | Some(12)));
        }
    }

    // 5. Minor #6: Data Graphics reads numeric `CellVal::Num` from `Prop.*` cells.
    {
        let mut doc = Diagram::new();
        let mut s = Shape::new_rect(1, 1.0, 1.0, 2.0, 1.0);
        s.cells.insert("Prop.Load".into(), Cell::num(85.0, Unit::Num));
        s.data_graphic = Some(DataGraphic {
            master_id: None,
            rules: vec![DataGraphicRule::DataBar {
                prop: "Load".into(),
                min: 0.0,
                max: 100.0,
                color: Color::rgb(0x16, 0xA3, 0x4A),
            }],
        });
        doc.pages[0].add_shape(s);
        let items = draw_page(&doc, 0, &FixedFonts, &DrawOptions::default());
        assert!(items.iter().any(|it| matches!(
            it,
            DrawItem::Path { shape_id: Some(1), fill: Some(DrawPaint::Solid(c)), .. } if *c == rgb(0x16, 0xA3, 0x4A)
        )));
    }
}
