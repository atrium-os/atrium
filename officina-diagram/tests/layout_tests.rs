use std::time::Instant;

use officina_core::history::History;
use officina_diagram::containers::{add_member_to_container, attach_callout};
use officina_diagram::journal::{replay, DiagramJournal, JournalRecord};
use officina_diagram::layout::{
    align_shapes_ops, auto_layout_ops, distribute_shapes_ops, fit_page_to_content_ops,
    match_size_ops, AlignMode, DistributeAxis, LayoutAlgorithm, LayoutDir, LayoutError,
    LayoutOptions, MatchSizeMode, MAX_LAYOUT_EDGES, MAX_LAYOUT_SHAPES,
};
use officina_diagram::model::{
    Cell, Connect, Diagram, Layer, Page, Shape, ShapeId, ShapeKind, StructureKind,
    FROM_PART_BEGIN, FROM_PART_END, TO_PART_CONNECTION_BASE, TO_PART_WHOLE_SHAPE,
};
use officina_diagram::routing::{resolve_glue_endpoint, shape_page_aabb};

// ── Test helpers ─────────────────────────────────────────────────────────────

fn add_box(page: &mut Page, id: ShapeId, x: f64, y: f64, w: f64, h: f64) -> ShapeId {
    page.add_shape(Shape::new_rect(id, x, y, w, h))
}

fn connect_dynamic(page: &mut Page, cid: ShapeId, from: ShapeId, to: ShapeId) -> ShapeId {
    let conn = Shape::new_connector(cid, 0.0, 0.0, 1.0, 1.0);
    page.add_shape(conn);
    page.connects.push(Connect {
        from_sheet: cid,
        from_cell: "BeginX".into(),
        from_part: FROM_PART_BEGIN,
        to_sheet: from,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });
    page.connects.push(Connect {
        from_sheet: cid,
        from_cell: "EndX".into(),
        from_part: FROM_PART_END,
        to_sheet: to,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });
    cid
}

fn connect_static(
    page: &mut Page,
    cid: ShapeId,
    from: ShapeId,
    from_port: i32,
    to: ShapeId,
    to_port: i32,
) -> ShapeId {
    let conn = Shape::new_connector(cid, 0.0, 0.0, 1.0, 1.0);
    page.add_shape(conn);
    page.connects.push(Connect {
        from_sheet: cid,
        from_cell: "BeginX".into(),
        from_part: FROM_PART_BEGIN,
        to_sheet: from,
        to_cell: format!("Connections.X{}", from_port + 1),
        to_part: TO_PART_CONNECTION_BASE + from_port,
    });
    page.connects.push(Connect {
        from_sheet: cid,
        from_cell: "EndX".into(),
        from_part: FROM_PART_END,
        to_sheet: to,
        to_cell: format!("Connections.X{}", to_port + 1),
        to_part: TO_PART_CONNECTION_BASE + to_port,
    });
    cid
}

fn aabb_center(b: [f64; 4]) -> (f64, f64) {
    ((b[0] + b[2]) * 0.5, (b[1] + b[3]) * 0.5)
}

/// Asserts strictly zero pairwise AABB overlaps across `ids`, and all coordinates finite.
fn assert_no_overlaps(page: &Page, ids: &[ShapeId], label: &str) {
    let mut boxes: Vec<(ShapeId, [f64; 4])> = Vec::with_capacity(ids.len());
    for &id in ids {
        let s = page.shape(id).expect("shape exists");
        assert!(s.xform.is_finite(), "{label}: shape {id} has non-finite xform");
        let b = shape_page_aabb(page, id).expect("finite aabb");
        assert!(b.iter().all(|v| v.is_finite()), "{label}: shape {id} non-finite aabb");
        boxes.push((id, b));
    }
    let eps = 1e-4;
    for i in 0..boxes.len() {
        for j in (i + 1)..boxes.len() {
            let (id_a, a) = boxes[i];
            let (id_b, b) = boxes[j];
            let overlap_x = a[0] < b[2] - eps && a[2] > b[0] + eps;
            let overlap_y = a[1] < b[3] - eps && a[3] > b[1] + eps;
            assert!(
                !(overlap_x && overlap_y),
                "{label}: shapes {id_a} ({a:?}) and {id_b} ({b:?}) overlap!"
            );
        }
    }
}

/// Verifies every glued connector on `page` has finite geometry and its endpoints match
/// its glued target shape's resolved port (or lie on the target perimeter for dynamic glue).
fn assert_connectors_attached(page: &Page, label: &str) {
    for s in &page.shapes {
        if !s.is_1d {
            continue;
        }
        let l = s.line_1d.expect("1d connector has line_1d");
        assert!(l.is_finite(), "{label}: connector {} non-finite line_1d", s.id);
        assert!(s.xform.is_finite(), "{label}: connector {} non-finite xform", s.id);

        for c in page.connects.iter().filter(|c| c.from_sheet == s.id) {
            let end_pt = if c.from_part == FROM_PART_BEGIN {
                (l.begin_x, l.begin_y)
            } else if c.from_part == FROM_PART_END {
                (l.end_x, l.end_y)
            } else {
                continue;
            };
            if c.is_static() {
                let resolved = resolve_glue_endpoint(page, c, None).expect("static glue resolves");
                let d = (end_pt.0 - resolved.pos.0).hypot(end_pt.1 - resolved.pos.1);
                assert!(
                    d < 1e-3,
                    "{label}: static connector {} drifted {d:.5} in from port {:?} (got {end_pt:?})",
                    s.id,
                    resolved.pos
                );
            } else if c.is_dynamic() {
                let tb = shape_page_aabb(page, c.to_sheet).expect("target aabb");
                let pad = 0.02;
                let inside_or_edge = end_pt.0 >= tb[0] - pad
                    && end_pt.0 <= tb[2] + pad
                    && end_pt.1 >= tb[1] - pad
                    && end_pt.1 <= tb[3] + pad;
                assert!(
                    inside_or_edge,
                    "{label}: dynamic connector {} endpoint {end_pt:?} detached from target {} ({tb:?})",
                    s.id,
                    c.to_sheet
                );
            }
        }
    }
}

fn assert_undo_redo_exact(
    doc: &mut Diagram,
    ops: Vec<officina_diagram::ops::DiagramOp>,
    label: &str,
) {
    assert!(!ops.is_empty(), "{label}: expected non-empty ops");
    let before = doc.clone();
    let mut hist = History::new();
    hist.run(doc, label, ops);
    let after = doc.clone();
    assert_ne!(before, after, "{label}: expected document change");
    assert!(hist.undo(doc).is_some(), "{label}: undo should succeed");
    assert_eq!(*doc, before, "{label}: undo must restore byte-exact before state");
    assert!(hist.redo(doc).is_some(), "{label}: redo should succeed");
    assert_eq!(*doc, after, "{label}: redo must restore byte-exact after state");
}

// ── 1. Hierarchical (Sugiyama) Tests ─────────────────────────────────────────

#[test]
fn hierarchical_all_four_directions_diamond_dag() {
    let dirs = [
        LayoutDir::TopToBottom,
        LayoutDir::LeftToRight,
        LayoutDir::BottomToTop,
        LayoutDir::RightToLeft,
    ];

    for dir in dirs {
        let mut doc = Diagram::new();
        let page = &mut doc.pages[0];
        // Stacked on top of each other initially at (0, 0).
        add_box(page, 1, 0.0, 0.0, 1.4, 0.7); // A (layer 0)
        add_box(page, 2, 0.0, 0.0, 1.2, 0.8); // B (layer 1)
        add_box(page, 3, 0.0, 0.0, 1.6, 0.6); // C (layer 1)
        add_box(page, 4, 0.0, 0.0, 1.4, 0.7); // D (layer 2)
        connect_dynamic(page, 10, 1, 2);
        connect_dynamic(page, 11, 1, 3);
        connect_dynamic(page, 12, 2, 4);
        connect_dynamic(page, 13, 3, 4);

        let opts = LayoutOptions {
            h_gap_in: 0.5,
            v_gap_in: 0.6,
            margin_in: 0.5,
            route_connectors: true,
        };
        let ops = auto_layout_ops(&doc, 0, LayoutAlgorithm::Hierarchical(dir), opts)
            .expect("layout succeeds");

        assert_undo_redo_exact(&mut doc, ops, &format!("hierarchical-{dir:?}"));

        let p = &doc.pages[0];
        assert_no_overlaps(p, &[1, 2, 3, 4], &format!("hierarchical-{dir:?}"));
        assert_connectors_attached(p, &format!("hierarchical-{dir:?}"));

        let a = shape_page_aabb(p, 1).unwrap();
        let b = shape_page_aabb(p, 2).unwrap();
        let c = shape_page_aabb(p, 3).unwrap();
        let d = shape_page_aabb(p, 4).unwrap();
        let (ax, ay) = aabb_center(a);
        let (bx, by) = aabb_center(b);
        let (cx, cy) = aabb_center(c);
        let (dx, dy) = aabb_center(d);

        match dir {
            LayoutDir::TopToBottom => {
                // Y-up: A is highest, B & C share middle layer, D is lowest.
                assert!(a[1] >= b[3] + opts.v_gap_in - 1e-4, "A above B");
                assert!(b[1] >= d[3] + opts.v_gap_in - 1e-4, "B above D");
                assert!((by - cy).abs() < 0.25, "B and C on same horizontal rank");
                assert!(ay > by && by > dy);
            }
            LayoutDir::BottomToTop => {
                assert!(b[1] >= a[3] + opts.v_gap_in - 1e-4, "B above A");
                assert!(d[1] >= b[3] + opts.v_gap_in - 1e-4, "D above B");
                assert!((by - cy).abs() < 0.25, "B and C on same horizontal rank");
                assert!(ay < by && by < dy);
            }
            LayoutDir::LeftToRight => {
                assert!(b[0] >= a[2] + opts.h_gap_in - 1e-4, "B right of A");
                assert!(d[0] >= b[2] + opts.h_gap_in - 1e-4, "D right of B");
                assert!((bx - cx).abs() < 0.25, "B and C on same vertical rank");
                assert!(ax < bx && bx < dx);
            }
            LayoutDir::RightToLeft => {
                assert!(a[0] >= b[2] + opts.h_gap_in - 1e-4, "A right of B");
                assert!(b[0] >= d[2] + opts.h_gap_in - 1e-4, "B right of D");
                assert!((bx - cx).abs() < 0.25, "B and C on same vertical rank");
                assert!(ax > bx && bx > dx);
            }
        }
    }
}

#[test]
fn hierarchical_cycles_and_disconnected_components() {
    let mut doc = Diagram::new();
    let page = &mut doc.pages[0];
    // Component 1: 3-cycle 1 -> 2 -> 3 -> 1 plus 2-cycle 2 <-> 3.
    for id in 1..=3 {
        add_box(page, id, 1.0, 1.0, 1.2, 0.7);
    }
    connect_dynamic(page, 20, 1, 2);
    connect_dynamic(page, 21, 2, 3);
    connect_dynamic(page, 22, 3, 1);
    connect_dynamic(page, 23, 3, 2);

    // Component 2: chain 4 -> 5.
    add_box(page, 4, 1.0, 1.0, 1.2, 0.7);
    add_box(page, 5, 1.0, 1.0, 1.2, 0.7);
    connect_dynamic(page, 24, 4, 5);

    // Isolated singletons 6, 7.
    add_box(page, 6, 1.0, 1.0, 1.0, 0.6);
    add_box(page, 7, 1.0, 1.0, 1.0, 0.6);

    let orig_connects = page.connects.clone();
    let ops = auto_layout_ops(
        &doc,
        0,
        LayoutAlgorithm::Hierarchical(LayoutDir::TopToBottom),
        LayoutOptions::default(),
    )
    .expect("cyclic layout succeeds");
    assert_undo_redo_exact(&mut doc, ops, "hierarchical-cyclic");

    let p = &doc.pages[0];
    assert_no_overlaps(p, &[1, 2, 3, 4, 5, 6, 7], "hierarchical-cyclic");
    assert_connectors_attached(p, "hierarchical-cyclic");
    // Cycle breaking must never mutate connector semantics!
    assert_eq!(p.connects, orig_connects);
}

#[test]
fn hierarchical_respects_guides_locked_shapes_and_containers() {
    let mut doc = Diagram::new();
    let page = &mut doc.pages[0];

    // Locked layer for shape 99.
    page.layers.push(Layer { id: 1, name: "Locked".into(), visible: true, lock: true, ..Default::default() });

    // Guide shape (must never move).
    let mut guide = Shape::new_rect(98, 2.0, 2.0, 0.1, 5.0);
    guide.kind = ShapeKind::Guide;
    page.add_shape(guide);

    // Layer-locked shape (must never move).
    let mut locked_layer_shape = Shape::new_rect(99, 8.0, 6.0, 1.0, 0.6);
    locked_layer_shape.layer_members.push(1);
    page.add_shape(locked_layer_shape);

    // Cell-locked shape (LockMoveX=1, must never move).
    let mut locked_cell_shape = Shape::new_rect(97, 9.0, 1.0, 1.0, 0.6);
    locked_cell_shape.cells.insert("LockMoveX".into(), Cell::num(1.0, officina_diagram::units::Unit::Bool));
    page.add_shape(locked_cell_shape);

    // Normal outer shapes + a Container holding shapes 2 and 3.
    add_box(page, 1, 0.0, 0.0, 1.2, 0.6); // Root
    add_box(page, 2, 0.0, 0.0, 1.2, 0.6); // Inside container
    add_box(page, 3, 0.0, 0.0, 1.2, 0.6); // Inside container
    add_box(page, 4, 0.0, 0.0, 1.2, 0.6); // Leaf

    let mut container = Shape::new_rect(50, 0.0, 0.0, 2.0, 2.0);
    container.structure.kind = StructureKind::Container {
        margin_in: 0.3,
        lock_membership: false,
    };
    page.add_shape(container);
    assert!(add_member_to_container(page, 50, 2));
    assert!(add_member_to_container(page, 50, 3));

    connect_dynamic(page, 60, 1, 2);
    connect_dynamic(page, 61, 2, 3);
    connect_dynamic(page, 62, 3, 4);

    let guide_before = page.shape(98).unwrap().xform;
    let locked_layer_before = page.shape(99).unwrap().xform;
    let locked_cell_before = page.shape(97).unwrap().xform;

    let ops = auto_layout_ops(
        &doc,
        0,
        LayoutAlgorithm::Hierarchical(LayoutDir::TopToBottom),
        LayoutOptions::default(),
    )
    .expect("container layout succeeds");
    assert_undo_redo_exact(&mut doc, ops, "hierarchical-container");

    let p = &doc.pages[0];
    assert_eq!(p.shape(98).unwrap().xform, guide_before, "guide must not move");
    assert_eq!(p.shape(99).unwrap().xform, locked_layer_before, "layer-locked shape must not move");
    assert_eq!(p.shape(97).unwrap().xform, locked_cell_before, "cell-locked shape must not move");

    // Outer nodes (1, container 50, 4) have zero overlap, and inner members (2, 3) have zero overlap.
    assert_no_overlaps(p, &[1, 50, 4], "outer-with-container");
    assert_no_overlaps(p, &[2, 3], "inner-container-members");
    assert_connectors_attached(p, "hierarchical-container");

    // Container 50 must strictly enclose both members 2 and 3 with >= 0.3 in margin!
    let cb = shape_page_aabb(p, 50).unwrap();
    for mid in [2, 3] {
        let mb = shape_page_aabb(p, mid).unwrap();
        assert!(mb[0] >= cb[0] + 0.29, "member {mid} left inside container");
        assert!(mb[1] >= cb[1] + 0.29, "member {mid} bottom inside container");
        assert!(mb[2] <= cb[2] - 0.29, "member {mid} right inside container");
        assert!(mb[3] <= cb[3] - 0.29, "member {mid} top inside container");
    }
}

// ── 2. Tree (Reingold-Tilford) Tests ─────────────────────────────────────────

#[test]
fn tree_deep_unbalanced_org_chart_and_multi_root_forest() {
    let mut doc = Diagram::new();
    let page = &mut doc.pages[0];

    // Tree 1: CEO (1) -> VP1 (2), VP2 (3), VP3 (4)
    // VP1 (2) -> Dir1 (5), Dir2 (6)
    // Dir1 (5) -> Eng1 (7), Eng2 (8), Eng3 (9)
    // Eng2 (8) -> Intern (10)
    // VP3 (4) -> Dir3 (11)
    for id in 1..=11 {
        let w = if id == 1 { 1.8 } else if id % 2 == 0 { 1.3 } else { 1.0 };
        add_box(page, id, 0.0, 0.0, w, 0.6);
    }
    let tree1_edges = [
        (1, 2), (1, 3), (1, 4),
        (2, 5), (2, 6),
        (5, 7), (5, 8), (5, 9),
        (8, 10),
        (4, 11),
    ];
    let mut next_cid = 100;
    for &(u, v) in &tree1_edges {
        connect_dynamic(page, next_cid, u, v);
        next_cid += 1;
    }

    // Tree 2 (second forest root): Advisory (20) -> A1 (21), A2 (22)
    for id in 20..=22 {
        add_box(page, id, 0.0, 0.0, 1.2, 0.6);
    }
    connect_dynamic(page, next_cid, 20, 21);
    next_cid += 1;
    connect_dynamic(page, next_cid, 20, 22);

    let all_ids: Vec<ShapeId> = (1..=11).chain(20..=22).collect();
    let opts = LayoutOptions {
        h_gap_in: 0.4,
        v_gap_in: 0.6,
        margin_in: 0.5,
        route_connectors: true,
    };

    let ops = auto_layout_ops(&doc, 0, LayoutAlgorithm::Tree(LayoutDir::TopToBottom), opts)
        .expect("tree layout succeeds");
    assert_undo_redo_exact(&mut doc, ops, "tree-org-forest");

    let p = &doc.pages[0];
    assert_no_overlaps(p, &all_ids, "tree-org-forest");
    assert_connectors_attached(p, "tree-org-forest");

    // Verify every parent is centered at the exact midpoint of its first and last child (X-axis).
    let check_centered = |parent: ShapeId, first_child: ShapeId, last_child: ShapeId| {
        let px = aabb_center(shape_page_aabb(p, parent).unwrap()).0;
        let c1x = aabb_center(shape_page_aabb(p, first_child).unwrap()).0;
        let c2x = aabb_center(shape_page_aabb(p, last_child).unwrap()).0;
        let mid = (c1x + c2x) * 0.5;
        assert!(
            (px - mid).abs() < 1e-4,
            "parent {parent} x={px:.4} should be centered over children ({first_child}..{last_child}) mid={mid:.4}"
        );
    };
    check_centered(1, 2, 4);
    check_centered(2, 5, 6);
    check_centered(5, 7, 9);
    check_centered(8, 10, 10);
    check_centered(4, 11, 11);
    check_centered(20, 21, 22);

    // Verify parent strictly above child for every tree edge.
    for &(u, v) in tree1_edges.iter().chain(&[(20, 21), (20, 22)]) {
        let bu = shape_page_aabb(p, u).unwrap();
        let bv = shape_page_aabb(p, v).unwrap();
        assert!(bu[1] >= bv[3] + opts.v_gap_in - 1e-4, "parent {u} must sit above child {v}");
    }

    // Also test LeftToRight, BottomToTop, and RightToLeft tree orientations.
    for extra_dir in [LayoutDir::LeftToRight, LayoutDir::BottomToTop, LayoutDir::RightToLeft] {
        let mut copy = doc.clone();
        let ops_dir = auto_layout_ops(&copy, 0, LayoutAlgorithm::Tree(extra_dir), opts)
            .expect("tree extra dir succeeds");
        assert_undo_redo_exact(&mut copy, ops_dir, &format!("tree-org-{extra_dir:?}"));
        assert_no_overlaps(&copy.pages[0], &all_ids, &format!("tree-org-{extra_dir:?}"));
        assert_connectors_attached(&copy.pages[0], &format!("tree-org-{extra_dir:?}"));
    }
}

// ── 3. Network (Fruchterman-Reingold) Tests ──────────────────────────────────

#[test]
fn network_deterministic_bounded_zero_overlap_nan_free() {
    let build_network_doc = || {
        let mut doc = Diagram::new();
        let page = &mut doc.pages[0];
        page.width_in = 12.0;
        page.height_in = 9.0;
        // Cloud/ER mesh: 12 nodes stacked on top of each other initially.
        for id in 1..=12 {
            add_box(page, id, 0.5, 0.5, 1.1, 0.6);
        }
        let edges = [
            (1, 2), (1, 3), (1, 4), (2, 5), (2, 6), (3, 6), (3, 7),
            (4, 7), (4, 8), (5, 9), (6, 9), (6, 10), (7, 10), (8, 11),
            (9, 12), (10, 12), (11, 12),
        ];
        for (idx, &(u, v)) in edges.iter().enumerate() {
            connect_dynamic(page, 100 + idx as ShapeId, u, v);
        }
        doc
    };

    let opts = LayoutOptions {
        h_gap_in: 0.3,
        v_gap_in: 0.3,
        margin_in: 0.5,
        route_connectors: true,
    };

    let mut doc1 = build_network_doc();
    let doc2 = build_network_doc();

    let ops1 = auto_layout_ops(&doc1, 0, LayoutAlgorithm::Network, opts).expect("network 1");
    let ops2 = auto_layout_ops(&doc2, 0, LayoutAlgorithm::Network, opts).expect("network 2");
    assert_eq!(ops1, ops2, "Network layout must be 100% deterministic across runs");

    assert_undo_redo_exact(&mut doc1, ops1, "network-layout");

    let ids: Vec<ShapeId> = (1..=12).collect();
    let p = &doc1.pages[0];
    assert_no_overlaps(p, &ids, "network-layout");
    assert_connectors_attached(p, "network-layout");

    // Verify all 12 nodes stay cleanly within page margins `[margin, page_size - margin]`.
    for id in ids {
        let b = shape_page_aabb(p, id).unwrap();
        assert!(b[0] >= opts.margin_in - 1e-4, "node {id} x0={} < margin", b[0]);
        assert!(b[1] >= opts.margin_in - 1e-4, "node {id} y0={} < margin", b[1]);
        assert!(b[2] <= p.width_in - opts.margin_in + 1e-4, "node {id} x1={} > page_w - margin", b[2]);
        assert!(b[3] <= p.height_in - opts.margin_in + 1e-4, "node {id} y1={} > page_h - margin", b[3]);
    }
}

// ── 4. Align, Distribute, Match-Size & Fit-Page Suite ────────────────────────

#[test]
fn align_all_six_modes_undo_redo_and_glue() {
    let modes = [
        AlignMode::Left,
        AlignMode::CenterX,
        AlignMode::Right,
        AlignMode::Top,
        AlignMode::MiddleY,
        AlignMode::Bottom,
    ];

    for mode in modes {
        let mut doc = Diagram::new();
        let page = &mut doc.pages[0];
        add_box(page, 1, 1.0, 2.0, 1.0, 0.8); // x:[1..2], y:[2..2.8]
        add_box(page, 2, 3.0, 4.0, 2.0, 1.2); // x:[3..5], y:[4..5.2]
        add_box(page, 3, 6.0, 1.0, 1.5, 0.6); // x:[6..7.5], y:[1..1.6]
        connect_static(page, 10, 1, 1, 2, 3);
        connect_dynamic(page, 11, 2, 3);

        let ops = align_shapes_ops(&doc, 0, &[1, 2, 3], mode);
        assert_undo_redo_exact(&mut doc, ops, &format!("align-{mode:?}"));

        let p = &doc.pages[0];
        let b1 = shape_page_aabb(p, 1).unwrap();
        let b2 = shape_page_aabb(p, 2).unwrap();
        let b3 = shape_page_aabb(p, 3).unwrap();

        match mode {
            AlignMode::Left => {
                assert!((b1[0] - 1.0).abs() < 1e-6);
                assert!((b2[0] - 1.0).abs() < 1e-6);
                assert!((b3[0] - 1.0).abs() < 1e-6);
            }
            AlignMode::Right => {
                assert!((b1[2] - 7.5).abs() < 1e-6);
                assert!((b2[2] - 7.5).abs() < 1e-6);
                assert!((b3[2] - 7.5).abs() < 1e-6);
            }
            AlignMode::CenterX => {
                let target = (1.0 + 7.5) * 0.5;
                assert!((aabb_center(b1).0 - target).abs() < 1e-6);
                assert!((aabb_center(b2).0 - target).abs() < 1e-6);
                assert!((aabb_center(b3).0 - target).abs() < 1e-6);
            }
            AlignMode::Bottom => {
                assert!((b1[1] - 1.0).abs() < 1e-6);
                assert!((b2[1] - 1.0).abs() < 1e-6);
                assert!((b3[1] - 1.0).abs() < 1e-6);
            }
            AlignMode::Top => {
                assert!((b1[3] - 5.2).abs() < 1e-6);
                assert!((b2[3] - 5.2).abs() < 1e-6);
                assert!((b3[3] - 5.2).abs() < 1e-6);
            }
            AlignMode::MiddleY => {
                let target = (1.0 + 5.2) * 0.5;
                assert!((aabb_center(b1).1 - target).abs() < 1e-6);
                assert!((aabb_center(b2).1 - target).abs() < 1e-6);
                assert!((aabb_center(b3).1 - target).abs() < 1e-6);
            }
        }
        assert_connectors_attached(p, &format!("align-{mode:?}"));
    }
}

#[test]
fn distribute_horizontal_and_vertical_equal_gaps_undo_redo_and_glue() {
    // Horizontal with unequal widths: 1.0, 2.0, 0.5, 1.0 across x=[0.0 .. 10.5]
    // sum widths = 4.5, total gap = 6.0, 3 intervals => exact gap = 2.0 in!
    let mut doc = Diagram::new();
    let page = &mut doc.pages[0];
    add_box(page, 1, 0.0, 3.0, 1.0, 0.8);
    add_box(page, 2, 1.2, 3.0, 2.0, 0.8);
    add_box(page, 3, 3.5, 3.0, 0.5, 0.8);
    add_box(page, 4, 9.5, 3.0, 1.0, 0.8);
    connect_static(page, 10, 1, 1, 2, 3);
    connect_static(page, 11, 2, 1, 3, 3);
    connect_static(page, 12, 3, 1, 4, 3);

    let ops_h = distribute_shapes_ops(&doc, 0, &[1, 2, 3, 4], DistributeAxis::Horizontal);
    assert_undo_redo_exact(&mut doc, ops_h, "distribute-horizontal");
    let p = &doc.pages[0];
    let boxes: Vec<[f64; 4]> = (1..=4).map(|id| shape_page_aabb(p, id).unwrap()).collect();
    assert!((boxes[0][0] - 0.0).abs() < 1e-6, "first anchored");
    assert!((boxes[3][2] - 10.5).abs() < 1e-6, "last anchored");
    for w in boxes.windows(2) {
        let gap = w[1][0] - w[0][2];
        assert!((gap - 2.0).abs() < 1e-6, "expected 2.0 in gap, got {gap}");
    }
    assert_connectors_attached(p, "distribute-horizontal");

    // Vertical: 3 boxes of heights 1.0, 0.5, 1.5 spanning y=[0.0 .. 7.0] => sum=3.0 => exact gap=2.0!
    let mut doc_v = Diagram::new();
    let pv = &mut doc_v.pages[0];
    add_box(pv, 1, 2.0, 0.0, 1.0, 1.0);
    add_box(pv, 2, 2.0, 1.1, 1.0, 0.5);
    add_box(pv, 3, 2.0, 5.5, 1.0, 1.5);
    connect_dynamic(pv, 10, 1, 2);
    connect_dynamic(pv, 11, 2, 3);

    let ops_v = distribute_shapes_ops(&doc_v, 0, &[1, 2, 3], DistributeAxis::Vertical);
    assert_undo_redo_exact(&mut doc_v, ops_v, "distribute-vertical");
    let pv = &doc_v.pages[0];
    let vb: Vec<[f64; 4]> = (1..=3).map(|id| shape_page_aabb(pv, id).unwrap()).collect();
    assert!((vb[1][1] - vb[0][3] - 2.0).abs() < 1e-6);
    assert!((vb[2][1] - vb[1][3] - 2.0).abs() < 1e-6);
    assert_connectors_attached(pv, "distribute-vertical");
}

#[test]
fn match_size_all_modes_preserves_center_and_glue() {
    for mode in [MatchSizeMode::Width, MatchSizeMode::Height, MatchSizeMode::Both] {
        let mut doc = Diagram::new();
        let page = &mut doc.pages[0];
        // Primary selection shape 1: 2.4 x 1.2
        add_box(page, 1, 1.0, 2.0, 2.4, 1.2);
        // Secondary shape 2: 1.0 x 0.6 at center (6.0, 2.6)
        add_box(page, 2, 5.5, 2.3, 1.0, 0.6);
        connect_static(page, 10, 1, 1, 2, 3);

        let orig_c2 = aabb_center(shape_page_aabb(page, 2).unwrap());
        let ops = match_size_ops(&doc, 0, &[1, 2], mode);
        assert_undo_redo_exact(&mut doc, ops, &format!("match-size-{mode:?}"));

        let p = &doc.pages[0];
        let s2 = p.shape(2).unwrap();
        let new_c2 = aabb_center(shape_page_aabb(p, 2).unwrap());
        assert!((new_c2.0 - orig_c2.0).abs() < 1e-6, "center X preserved");
        assert!((new_c2.1 - orig_c2.1).abs() < 1e-6, "center Y preserved");

        match mode {
            MatchSizeMode::Width => {
                assert!((s2.xform.width - 2.4).abs() < 1e-6);
                assert!((s2.xform.height - 0.6).abs() < 1e-6);
            }
            MatchSizeMode::Height => {
                assert!((s2.xform.width - 1.0).abs() < 1e-6);
                assert!((s2.xform.height - 1.2).abs() < 1e-6);
            }
            MatchSizeMode::Both => {
                assert!((s2.xform.width - 2.4).abs() < 1e-6);
                assert!((s2.xform.height - 1.2).abs() < 1e-6);
            }
        }
        assert_connectors_attached(p, &format!("match-size-{mode:?}"));
    }
}

#[test]
fn fit_page_to_content_shifts_content_resizes_page_and_keeps_glue() {
    let mut doc = Diagram::new();
    let page = &mut doc.pages[0];
    page.width_in = 20.0;
    page.height_in = 15.0;
    // Shapes placed off-origin in [4.0..9.0] x [3.0..7.0].
    add_box(page, 1, 4.0, 3.0, 2.0, 1.0);
    add_box(page, 2, 7.0, 6.0, 2.0, 1.0);
    connect_static(page, 10, 1, 1, 2, 3);
    // Route connector first so its geometry is live.
    officina_diagram::routing::reroute_connected(page, &[1, 2]);

    // Also attach a callout to shape 2.
    add_box(page, 3, 7.5, 4.5, 1.2, 0.5);
    attach_callout(page, 3, 2);

    let margin = 0.75;
    let ops = fit_page_to_content_ops(&doc, 0, margin);
    assert_undo_redo_exact(&mut doc, ops, "fit-page-to-content");

    let p = &doc.pages[0];
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for id in [1, 2, 3] {
        let b = shape_page_aabb(p, id).unwrap();
        min_x = min_x.min(b[0]);
        min_y = min_y.min(b[1]);
        max_x = max_x.max(b[2]);
        max_y = max_y.max(b[3]);
    }
    assert!((min_x - margin).abs() < 1e-4, "left margin exact: {min_x}");
    assert!((min_y - margin).abs() < 1e-4, "bottom margin exact: {min_y}");
    assert!((p.width_in - (max_x + margin)).abs() < 1e-4, "right margin exact: w={}", p.width_in);
    assert!((p.height_in - (max_y + margin)).abs() < 1e-4, "top margin exact: h={}", p.height_in);
    assert_connectors_attached(p, "fit-page-to-content");
}

#[test]
fn auto_layout_ops_round_trip_through_journal_replay() {
    let mut base = Diagram::new();
    add_box(&mut base.pages[0], 1, 0.0, 0.0, 1.2, 0.6);
    add_box(&mut base.pages[0], 2, 0.0, 0.0, 1.2, 0.6);
    connect_dynamic(&mut base.pages[0], 10, 1, 2);

    let ops = auto_layout_ops(
        &base,
        0,
        LayoutAlgorithm::Hierarchical(LayoutDir::LeftToRight),
        LayoutOptions::default(),
    )
    .expect("layout succeeds");

    let mut direct = base.clone();
    let mut hist = History::new();
    hist.run(&mut direct, "auto-layout", ops.clone());

    let mut buf = Vec::new();
    {
        let mut j = DiagramJournal::new(&mut buf);
        j.append(&JournalRecord::Run { label: "auto-layout".into(), ops }).unwrap();
        j.flush().unwrap();
    }
    let out = replay(&base, &buf);
    assert_eq!(out.doc, direct, "journal replay must match direct execution byte-for-byte");
}

// ── 5. Adversarial & Scale Tests ─────────────────────────────────────────────

#[test]
fn adversarial_500_node_dense_cyclic_and_extreme_coords() {
    let mut doc = Diagram::new();
    let page = &mut doc.pages[0];
    let n: u32 = 500;

    // Create 500 nodes with mixed extreme/tiny coordinates, sizes, and rotations.
    for i in 1..=n {
        let (x, y, w, h) = match i % 5 {
            0 => (1e9, -1e9, 1e-6, 1e-6),
            1 => (-5e6, 5e6, 2.2, 0.9),
            2 => (0.0, 0.0, 0.5, 0.5),
            3 => (1e-8, 1e-8, 1.5, 0.75),
            _ => ((i as f64) * 0.01, -(i as f64) * 0.01, 1.0, 0.6),
        };
        let mut s = Shape::new_rect(i, x, y, w, h);
        if i % 11 == 0 {
            s.xform.angle = 0.4;
        }
        page.add_shape(s);
    }

    // Add 1,500 dense cyclic edges (3 outgoing per node, including back-edges & cycles).
    let mut cid = 10_000;
    for i in 1..=n {
        let targets = [
            (i % n) + 1,
            ((i * 7 + 13) % n) + 1,
            ((i + n - 3) % n) + 1,
        ];
        for t in targets {
            if t != i {
                connect_dynamic(page, cid, i, t);
                cid += 1;
            }
        }
    }

    let ids: Vec<ShapeId> = (1..=n).collect();
    let fast_opts = LayoutOptions {
        h_gap_in: 0.25,
        v_gap_in: 0.25,
        margin_in: 0.5,
        route_connectors: false,
    };

    for algo in [
        LayoutAlgorithm::Hierarchical(LayoutDir::TopToBottom),
        LayoutAlgorithm::Tree(LayoutDir::LeftToRight),
        LayoutAlgorithm::Network,
    ] {
        let mut copy = doc.clone();
        let t0 = Instant::now();
        let ops = auto_layout_ops(&copy, 0, algo, fast_opts).expect("500-node layout succeeds");
        let elapsed = t0.elapsed();
        assert!(
            elapsed.as_secs_f64() < 5.0,
            "500-node dense cyclic {algo:?} took too long: {elapsed:?}"
        );
        let mut hist = History::new();
        hist.run(&mut copy, "stress", ops);
        assert_no_overlaps(&copy.pages[0], &ids, &format!("500-node-{algo:?}"));
    }
}

#[test]
fn bounded_limits_and_invalid_options_rejected() {
    let mut doc = Diagram::new();
    // Invalid page index.
    assert_eq!(
        auto_layout_ops(&doc, 5, LayoutAlgorithm::Network, LayoutOptions::default()),
        Err(LayoutError::PageOutOfBounds { page_idx: 5, page_count: 1 })
    );

    // Invalid NaN / Inf / negative options.
    for bad_opts in [
        LayoutOptions { h_gap_in: f64::NAN, ..Default::default() },
        LayoutOptions { v_gap_in: f64::INFINITY, ..Default::default() },
        LayoutOptions { margin_in: -0.5, ..Default::default() },
    ] {
        assert!(matches!(
            auto_layout_ops(&doc, 0, LayoutAlgorithm::Network, bad_opts),
            Err(LayoutError::InvalidOption(_))
        ));
    }

    // Invalid margin in fit_page_to_content_ops returns empty cleanly.
    assert!(fit_page_to_content_ops(&doc, 0, f64::NAN).is_empty());
    assert!(fit_page_to_content_ops(&doc, 0, -1.0).is_empty());

    // Exceeding MAX_LAYOUT_SHAPES returns TooManyShapes.
    let page = &mut doc.pages[0];
    for id in 1..=(MAX_LAYOUT_SHAPES as u32 + 1) {
        page.add_shape(Shape::new_rect(id, 0.0, 0.0, 1.0, 1.0));
    }
    assert_eq!(
        auto_layout_ops(&doc, 0, LayoutAlgorithm::Network, LayoutOptions::default()),
        Err(LayoutError::TooManyShapes {
            count: MAX_LAYOUT_SHAPES + 1,
            max: MAX_LAYOUT_SHAPES,
        })
    );

    // Exceeding MAX_LAYOUT_EDGES returns TooManyEdges.
    let mut doc_e = Diagram::new();
    let pe = &mut doc_e.pages[0];
    add_box(pe, 1, 0.0, 0.0, 1.0, 1.0);
    add_box(pe, 2, 2.0, 0.0, 1.0, 1.0);
    for i in 0..=(MAX_LAYOUT_EDGES as u32) {
        connect_dynamic(pe, 100 + i, 1, 2);
    }
    assert_eq!(
        auto_layout_ops(&doc_e, 0, LayoutAlgorithm::Network, LayoutOptions::default()),
        Err(LayoutError::TooManyEdges {
            count: MAX_LAYOUT_EDGES + 1,
            max: MAX_LAYOUT_EDGES,
        })
    );
}

#[test]
fn reroute_over_256_glued_connectors_all_stay_attached() {
    let mut doc = Diagram::new();
    let page = &mut doc.pages[0];

    // Add 20 low-ID unglued overlapping connectors that previously could evict higher-ID glued
    // connectors under MAX_REROUTES_PER_FRAME truncation.
    for i in 1..=20u32 {
        let c = Shape::new_connector(i, 0.0, 0.0, 10.0, 10.0);
        page.add_shape(c);
    }

    // 301 boxes in a wide tree/DAG with 300 glued connectors (> MAX_REROUTES_PER_FRAME = 256).
    let base_node = 100u32;
    let node_count = 301u32;
    for i in 0..node_count {
        add_box(page, base_node + i, 0.0, 0.0, 1.0, 0.5);
    }
    for i in 1..node_count {
        let parent = base_node + (i - 1) / 3;
        let child = base_node + i;
        connect_dynamic(page, 10_000 + i, parent, child);
    }

    let opts = LayoutOptions {
        h_gap_in: 0.3,
        v_gap_in: 0.5,
        margin_in: 0.5,
        route_connectors: true,
    };
    let ops = auto_layout_ops(&doc, 0, LayoutAlgorithm::Tree(LayoutDir::TopToBottom), opts)
        .expect("300-connector layout succeeds");
    assert_undo_redo_exact(&mut doc, ops, "reroute-300-glued");

    let p = &doc.pages[0];
    let node_ids: Vec<ShapeId> = (0..node_count).map(|i| base_node + i).collect();
    assert_no_overlaps(p, &node_ids, "reroute-300-glued");
    assert_connectors_attached(p, "reroute-300-glued");
}

#[test]
fn extreme_coords_match_size_fit_page_and_align_never_inject_non_finite() {
    // 1. match_size_ops with tiny old_w and huge loc_pin / connection_points.
    let mut doc_m = Diagram::new();
    let pm = &mut doc_m.pages[0];
    add_box(pm, 1, 0.0, 0.0, 1e10, 1e10);
    let mut extreme = Shape::new_rect(2, 0.0, 0.0, 1e-8, 1e-8);
    extreme.xform.loc_pin_x = 1e305;
    extreme.xform.loc_pin_y = 1e305;
    extreme.connection_points[0].x = 1e305;
    extreme.connection_points[0].y = 1e305;
    pm.add_shape(extreme);

    let ops_m = match_size_ops(&doc_m, 0, &[1, 2], MatchSizeMode::Both);
    let mut hm = History::new();
    hm.run(&mut doc_m, "match-extreme", ops_m);
    for s in &doc_m.pages[0].shapes {
        assert!(s.xform.is_finite(), "shape {} xform must stay finite", s.id);
        for cp in &s.connection_points {
            assert!(cp.x.is_finite() && cp.y.is_finite(), "cp must stay finite");
        }
    }

    // 2. fit_page_to_content_ops with hidden shape at -8e307 and visible shape at +1e308
    //    so `(-8e307 - 1e308)` would overflow to `-Inf` without finite guards.
    let mut doc_f = Diagram::new();
    let pf = &mut doc_f.pages[0];
    pf.layers.push(Layer { id: 7, name: "Hidden".into(), visible: false, ..Default::default() });
    let mut hidden_far = Shape::new_rect(1, -8e307, -8e307, 1.0, 1.0);
    hidden_far.layer_members.push(7);
    assert!(hidden_far.xform.is_finite());
    pf.add_shape(hidden_far);
    let mut hidden_conn = Shape::new_connector(2, -8e307, -8e307, -8e307, -8e307);
    hidden_conn.layer_members.push(7);
    assert!(hidden_conn.xform.is_finite());
    pf.add_shape(hidden_conn);
    add_box(pf, 3, 1e308, 1e308, 1.0, 1.0);

    let ops_f = fit_page_to_content_ops(&doc_f, 0, 0.5);
    let mut hf = History::new();
    hf.run(&mut doc_f, "fit-extreme", ops_f);
    assert!(doc_f.pages[0].width_in.is_finite() && doc_f.pages[0].height_in.is_finite());
    for s in &doc_f.pages[0].shapes {
        assert!(s.xform.is_finite(), "shape {} xform must stay finite after fit", s.id);
        if let Some(l) = s.line_1d {
            assert!(l.is_finite(), "connector {} line_1d must stay finite after fit", s.id);
        }
    }

    // 3. align_shapes_ops with extreme opposing coordinates (-1e308 vs +1e308).
    let mut doc_a = Diagram::new();
    let pa = &mut doc_a.pages[0];
    add_box(pa, 1, -1e308, 0.0, 1.0, 1.0);
    add_box(pa, 2, 1e308, 0.0, 1.0, 1.0);
    let ops_a = align_shapes_ops(&doc_a, 0, &[1, 2], AlignMode::Left);
    let mut ha = History::new();
    ha.run(&mut doc_a, "align-extreme", ops_a);
    for s in &doc_a.pages[0].shapes {
        assert!(s.xform.is_finite(), "shape {} xform must stay finite after align", s.id);
    }
}

#[test]
fn tree_deep_4096_chain_runs_in_linear_time_and_memory() {
    let mut doc = Diagram::new();
    let page = &mut doc.pages[0];
    let n = MAX_LAYOUT_SHAPES as u32;
    for i in 1..=n {
        add_box(page, i, 0.0, 0.0, 1.0, 0.4);
    }
    for i in 1..n {
        connect_dynamic(page, 10_000 + i, i, i + 1);
    }

    let opts = LayoutOptions {
        h_gap_in: 0.25,
        v_gap_in: 0.25,
        margin_in: 0.5,
        route_connectors: false,
    };
    let t0 = Instant::now();
    let ops = auto_layout_ops(&doc, 0, LayoutAlgorithm::Tree(LayoutDir::TopToBottom), opts)
        .expect("4096-node chain tree layout succeeds");
    let elapsed = t0.elapsed();
    assert!(
        elapsed.as_secs_f64() < 2.0,
        "4096-node chain tree layout took too long: {elapsed:?}"
    );
    let mut hist = History::new();
    hist.run(&mut doc, "chain-4096", ops);

    // Verify vertical monotonicity and zero NaN along the entire 4,096-deep chain.
    let p = &doc.pages[0];
    let mut prev_y = f64::INFINITY;
    for i in 1..=n {
        let b = shape_page_aabb(p, i).expect("finite aabb");
        assert!(b.iter().all(|v| v.is_finite()));
        let cy = aabb_center(b).1;
        assert!(cy < prev_y, "node {i} must lie strictly below node {}", i - 1);
        prev_y = cy;
    }
}

#[test]
fn align_ignores_group_children_and_swimlane_reroutes_nested_members() {
    // 1. Align ignores nested group children (does not double-shift or apply page delta in local space).
    let mut doc = Diagram::new();
    let pid = doc.pages[0].id;
    doc.next_id = 50;
    add_box(&mut doc.pages[0], 1, 1.0, 1.0, 1.0, 1.0);
    add_box(&mut doc.pages[0], 2, 2.5, 1.0, 1.0, 1.0);
    add_box(&mut doc.pages[0], 3, 6.0, 1.0, 1.0, 1.0);
    let (gid, gops) = officina_diagram::ops::group_shapes_ops(&mut doc, pid, &[1, 2]).unwrap();
    let mut hist = History::new();
    hist.run(&mut doc, "group", gops);

    let child1_before = doc.pages[0].shape(1).unwrap().xform;
    let ops = align_shapes_ops(&doc, 0, &[gid, 1, 3], AlignMode::Right);
    assert_undo_redo_exact(&mut doc, ops, "align-group-and-child");
    // Child 1's group-local xform must be untouched while Group gid aligns to Right = 7.0.
    assert_eq!(doc.pages[0].shape(1).unwrap().xform, child1_before);
    let gb = shape_page_aabb(&doc.pages[0], gid).unwrap();
    assert!((gb[2] - 7.0).abs() < 1e-6, "group right edge should align to 7.0, got {}", gb[2]);

    // 2. Swimlane pool -> lane -> member with glued connector reroutes when pool reflows.
    let mut sdoc = Diagram::new();
    let sp = &mut sdoc.pages[0];
    let mut pool = Shape::new_rect(10, 1.0, 1.0, 6.0, 4.0);
    pool.structure.kind = StructureKind::Swimlane { horizontal: true, header_in: 0.4 };
    sp.add_shape(pool);

    let mut lane = Shape::new_rect(11, 5.0, 6.0, 4.0, 1.5);
    lane.structure.kind = StructureKind::Container { margin_in: 0.25, lock_membership: false };
    sp.add_shape(lane);

    add_box(sp, 12, 5.5, 6.3, 1.0, 0.6);
    add_box(sp, 13, 0.5, 0.5, 1.0, 0.6);
    assert!(add_member_to_container(sp, 11, 12));
    assert!(add_member_to_container(sp, 10, 11));
    connect_dynamic(sp, 20, 12, 13);

    let sops = auto_layout_ops(
        &sdoc,
        0,
        LayoutAlgorithm::Hierarchical(LayoutDir::TopToBottom),
        LayoutOptions::default(),
    )
    .expect("swimlane layout succeeds");
    assert_undo_redo_exact(&mut sdoc, sops, "swimlane-nested-reroute");
    assert_connectors_attached(&sdoc.pages[0], "swimlane-nested-reroute");
}
