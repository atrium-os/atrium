//! Wave 11 integration tests:
//! - Interactive radial Mind Map smart builder (create, add child, add sibling,
//!   rebalance, cycle/bound guards, undo/redo, `.odiagram` round-trip).
//! - Project Timeline / Milestone smart builder (create, append & redistribute,
//!   contextual bar detection, bound guards, undo/redo, `.odiagram` round-trip).
//! - All 8 built-in starter templates (including `product-mind-map` & `project-timeline`).
//! - Interactive SVG export (`<desc>`, `<g data-shape-id/data-shape-name/data-layer/data-prop-*>`,
//!   `<title>`, safe allowlisted `<a href>`, hostile link omission, `for_print` suppression,
//!   balanced tag nesting).
//! - High-DPI PNG export (`export_png_at_dpi` under `--features png`, DPI clamping, `4_096` cap).

use officina_core::history::History;
use officina_diagram::comments::add_comment_ops;
use officina_diagram::draw::{draw_page, DrawOptions};
use officina_diagram::guides::add_guide_ops;
use officina_diagram::mindmap::{
    add_mind_map_child_ops, add_mind_map_sibling_ops, create_mind_map_ops, is_mind_map_shape,
    relayout_mind_map_ops, CELL_MINDMAP_COLOR, CELL_MINDMAP_PARENT, CELL_MINDMAP_ROLE,
    CELL_MINDMAP_SIDE, MAX_MINDMAP_NODES,
};
use officina_diagram::model::{
    Cell, Diagram, GeomRow, GuideAxis, Hyperlink, Layer, PropType, Shape, ShapeId, ShapeProperty,
    ShapeText, MAX_NAME_BYTES,
};
use officina_diagram::native::{read_diagram, write_diagram};
use officina_diagram::routing::{shape_page_aabb, LineRouteExt};
use officina_diagram::svg::write_page_svg;
use officina_diagram::templates::{builtin_templates, instantiate_template};
use officina_diagram::timeline::{
    add_timeline_milestone_ops, create_timeline_ops, find_timeline_bar_for_shape,
    is_timeline_shape, CELL_TIMELINE_BAR, CELL_TIMELINE_DATE, CELL_TIMELINE_ROLE,
    MAX_TIMELINE_MILESTONES,
};
use officina_text::layout::FixedFonts;

fn aabbs_strictly_overlap(a: [f64; 4], b: [f64; 4]) -> bool {
    let eps = 1e-4;
    a[0] + eps < b[2] && b[0] + eps < a[2] && a[1] + eps < b[3] && b[1] + eps < a[3]
}

// ── 1. Interactive Mind Map Engine ───────────────────────────────────────────

#[test]
fn mind_map_create_grow_sibling_undo_redo_and_roundtrip() {
    let mut doc = Diagram::new();
    let initial = doc.clone();
    let mut history = History::new();

    // 1. Create balanced radial Mind Map in one atomic transaction.
    let create_ops = create_mind_map_ops(&doc, 0, "Atrium Vision").expect("create mind map");
    history.run(&mut doc, "Create Mind Map", create_ops);

    let nodes: Vec<&Shape> = doc.pages[0]
        .shapes
        .iter()
        .filter(|s| is_mind_map_shape(s))
        .collect();
    assert_eq!(nodes.len(), 5, "1 root + 4 branches expected");

    let root = nodes
        .iter()
        .find(|s| s.cells.get(CELL_MINDMAP_ROLE).and_then(|c| c.val.as_str()) == Some("root"))
        .expect("root node");
    let root_id = root.id;
    assert_eq!(root.text.plain_string(), "Atrium Vision");

    let right_branches: Vec<ShapeId> = nodes
        .iter()
        .filter(|s| {
            s.cells.get(CELL_MINDMAP_ROLE).and_then(|c| c.val.as_str()) == Some("branch")
                && s.cells.get(CELL_MINDMAP_SIDE).and_then(|c| c.val.as_str()) == Some("right")
        })
        .map(|s| s.id)
        .collect();
    let left_branches: Vec<ShapeId> = nodes
        .iter()
        .filter(|s| {
            s.cells.get(CELL_MINDMAP_ROLE).and_then(|c| c.val.as_str()) == Some("branch")
                && s.cells.get(CELL_MINDMAP_SIDE).and_then(|c| c.val.as_str()) == Some("left")
        })
        .map(|s| s.id)
        .collect();
    assert_eq!(right_branches.len(), 2);
    assert_eq!(left_branches.len(), 2);

    // Every connector must use smooth curved Bézier routing (`LineRouteExt::Curved` + `RelCubBezTo`).
    let connectors: Vec<&Shape> = doc.pages[0].shapes.iter().filter(|s| s.is_1d).collect();
    assert_eq!(connectors.len(), 4);
    for c in &connectors {
        let l1d = c.line_1d.expect("connector line_1d");
        assert_eq!(LineRouteExt::from_u8(l1d.route_ext), LineRouteExt::Curved);
        assert!(
            c.geoms
                .iter()
                .flat_map(|g| &g.rows)
                .any(|r| matches!(r, GeomRow::RelCubBezTo { .. })),
            "mind map connector must emit cubic Bézier curve geometry"
        );
    }

    // Non-mind-map shapes report false for `is_mind_map_shape`.
    let plain = Shape::new_rect(999, 0.5, 0.5, 1.0, 0.5);
    assert!(!is_mind_map_shape(&plain));

    // 2. Add children under a right branch and a left branch -> inherit side & color.
    let rb0 = right_branches[0];
    let rb0_color = doc.pages[0]
        .shape(rb0)
        .unwrap()
        .cells
        .get(CELL_MINDMAP_COLOR)
        .and_then(|c| c.val.as_str())
        .unwrap()
        .to_string();

    let (c1_id, ops_c1) =
        add_mind_map_child_ops(&doc, 0, rb0, "Core Kernel").expect("add child 1");
    history.run(&mut doc, "Add Child 1", ops_c1);

    let (c2_id, ops_c2) =
        add_mind_map_sibling_ops(&doc, 0, c1_id, "Fresco Compositor").expect("add sibling");
    history.run(&mut doc, "Add Sibling", ops_c2);

    for cid in [c1_id, c2_id] {
        let s = doc.pages[0].shape(cid).expect("child shape");
        assert_eq!(
            s.cells.get(CELL_MINDMAP_ROLE).and_then(|c| c.val.as_str()),
            Some("child")
        );
        assert_eq!(
            s.cells.get(CELL_MINDMAP_PARENT).and_then(|c| c.val.as_str()),
            Some(rb0.to_string().as_str())
        );
        assert_eq!(
            s.cells.get(CELL_MINDMAP_SIDE).and_then(|c| c.val.as_str()),
            Some("right")
        );
        assert_eq!(
            s.cells.get(CELL_MINDMAP_COLOR).and_then(|c| c.val.as_str()),
            Some(rb0_color.as_str())
        );
    }

    // 3. `add_mind_map_sibling_ops` on root cleanly falls back to adding a new branch.
    let (b5_id, ops_b5) =
        add_mind_map_sibling_ops(&doc, 0, root_id, "Security").expect("root sibling -> child");
    history.run(&mut doc, "Add Root Branch 5", ops_b5);
    let b5 = doc.pages[0].shape(b5_id).expect("branch 5");
    assert_eq!(
        b5.cells.get(CELL_MINDMAP_ROLE).and_then(|c| c.val.as_str()),
        Some("branch")
    );
    assert_eq!(
        b5.cells.get(CELL_MINDMAP_SIDE).and_then(|c| c.val.as_str()),
        Some("right"),
        "2 right vs 2 left -> 5th branch balances to right"
    );

    // 6th branch balances to left.
    let (b6_id, ops_b6) =
        add_mind_map_child_ops(&doc, 0, root_id, "Community").expect("add branch 6");
    history.run(&mut doc, "Add Root Branch 6", ops_b6);
    assert_eq!(
        doc.pages[0]
            .shape(b6_id)
            .unwrap()
            .cells
            .get(CELL_MINDMAP_SIDE)
            .and_then(|c| c.val.as_str()),
        Some("left"),
        "3 right vs 2 left -> 6th branch balances to left"
    );

    // All mind map nodes must be finite, within page bounds, and mutually non-overlapping!
    let page = &doc.pages[0];
    let all_nodes: Vec<ShapeId> = page
        .shapes
        .iter()
        .filter(|s| is_mind_map_shape(s))
        .map(|s| s.id)
        .collect();
    assert_eq!(all_nodes.len(), 9);
    let mut aabbs = Vec::new();
    for &nid in &all_nodes {
        let s = page.shape(nid).unwrap();
        assert!(s.xform.is_finite());
        let bb = shape_page_aabb(page, nid).expect("node aabb");
        assert!(
            bb[0] >= -1e-4 && bb[1] >= -1e-4 && bb[2] <= page.width_in + 1e-4 && bb[3] <= page.height_in + 1e-4,
            "node {nid} out of page bounds: {bb:?}"
        );
        aabbs.push((nid, bb));
    }
    for i in 0..aabbs.len() {
        for j in (i + 1)..aabbs.len() {
            assert!(
                !aabbs_strictly_overlap(aabbs[i].1, aabbs[j].1),
                "mind map nodes {} and {} overlap: {:?} vs {:?}",
                aabbs[i].0,
                aabbs[j].0,
                aabbs[i].1,
                aabbs[j].1
            );
        }
    }

    // 4. Native `.odiagram` round-trip preserves all Mind Map metadata & curved geometry.
    let bytes = write_diagram(&doc, None).expect("write_diagram mind map");
    let rt = read_diagram(&bytes).expect("read_diagram mind map");
    assert_eq!(rt, doc);

    // 5. Undo all 5 steps back to the exact initial empty Diagram, then Redo all 5.
    let grown = doc.clone();
    for _ in 0..5 {
        assert!(history.undo(&mut doc).is_some());
    }
    assert_eq!(doc, initial);
    for _ in 0..5 {
        assert!(history.redo(&mut doc).is_some());
    }
    assert_eq!(doc, grown);
}

#[test]
fn mind_map_cycle_and_bound_guards() {
    // 1. Cycle guard: A -> B -> A must return Err cleanly (never hang).
    let mut doc = Diagram::new();
    let a_id = doc.alloc_id();
    let b_id = doc.alloc_id();
    let mut a = Shape::new_rect(a_id, 2.0, 2.0, 1.5, 0.5);
    a.cells.insert(CELL_MINDMAP_ROLE.into(), Cell::str("child"));
    a.cells
        .insert(CELL_MINDMAP_PARENT.into(), Cell::str(b_id.to_string()));
    let mut b = Shape::new_rect(b_id, 4.0, 2.0, 1.5, 0.5);
    b.cells.insert(CELL_MINDMAP_ROLE.into(), Cell::str("child"));
    b.cells
        .insert(CELL_MINDMAP_PARENT.into(), Cell::str(a_id.to_string()));
    doc.pages[0].add_shape(a);
    doc.pages[0].add_shape(b);

    assert!(add_mind_map_child_ops(&doc, 0, a_id, "X").is_err());
    assert!(add_mind_map_sibling_ops(&doc, 0, a_id, "Y").is_err());
    assert!(relayout_mind_map_ops(&doc, 0, a_id).is_err());

    // Self-parent cycle guard.
    let c_id = doc.alloc_id();
    let mut c = Shape::new_rect(c_id, 6.0, 2.0, 1.5, 0.5);
    c.cells.insert(CELL_MINDMAP_ROLE.into(), Cell::str("branch"));
    c.cells
        .insert(CELL_MINDMAP_PARENT.into(), Cell::str(c_id.to_string()));
    doc.pages[0].add_shape(c);
    assert!(add_mind_map_child_ops(&doc, 0, c_id, "Self").is_err());
    assert!(add_mind_map_sibling_ops(&doc, 0, c_id, "Self").is_err());

    // 2. MAX_MINDMAP_NODES bound guard: 256 nodes present -> 257th refused.
    let mut full = Diagram::new();
    let root_id = full.alloc_id();
    let mut root = Shape::new_rect(root_id, 4.5, 4.0, 2.0, 0.7);
    root.cells
        .insert(CELL_MINDMAP_ROLE.into(), Cell::str("root"));
    full.pages[0].add_shape(root);
    for i in 1..MAX_MINDMAP_NODES {
        let nid = full.alloc_id();
        let mut s = Shape::new_rect(nid, 1.0, 1.0, 1.2, 0.4);
        s.cells
            .insert(CELL_MINDMAP_ROLE.into(), Cell::str("branch"));
        s.cells
            .insert(CELL_MINDMAP_PARENT.into(), Cell::str(root_id.to_string()));
        s.cells.insert(
            CELL_MINDMAP_SIDE.into(),
            Cell::str(if i % 2 == 0 { "right" } else { "left" }),
        );
        full.pages[0].add_shape(s);
    }
    assert!(
        add_mind_map_child_ops(&full, 0, root_id, "Overflow").is_err(),
        "node #257 must be rejected by MAX_MINDMAP_NODES"
    );

    // 3. Oversized title & non-mind-map shape rejected cleanly.
    let huge = "a".repeat(MAX_NAME_BYTES + 1);
    assert!(create_mind_map_ops(&full, 0, &huge).is_err());
    assert!(create_mind_map_ops(&full, 99, "OOB page").is_err());
}

// ── 2. Project Timeline / Milestone Smart Builder ────────────────────────────

#[test]
fn timeline_create_append_redistribute_undo_redo_and_roundtrip() {
    let mut doc = Diagram::new();
    let initial = doc.clone();
    let mut history = History::new();

    let (bar_id, create_ops) = create_timeline_ops(
        &doc,
        0,
        "Atrium 2026 Delivery",
        &[
            ("Q1", "Spec Freeze"),
            ("Q2", "Engine Alpha"),
            ("Q3", "Public Beta"),
        ],
    )
    .expect("create timeline");
    history.run(&mut doc, "Create Timeline", create_ops);

    let page = &doc.pages[0];
    assert!(is_timeline_shape(page.shape(bar_id).unwrap()));
    assert_eq!(find_timeline_bar_for_shape(page, bar_id), Some(bar_id));

    let markers_3: Vec<&Shape> = page
        .shapes
        .iter()
        .filter(|s| {
            s.cells.get(CELL_TIMELINE_ROLE).and_then(|c| c.val.as_str()) == Some("milestone")
                && s.cells.get(CELL_TIMELINE_BAR).and_then(|c| c.val.as_str())
                    == Some(bar_id.to_string().as_str())
        })
        .collect();
    assert_eq!(markers_3.len(), 3);
    for m in &markers_3 {
        assert_eq!(find_timeline_bar_for_shape(page, m.id), Some(bar_id));
        assert!(m.cells.contains_key(CELL_TIMELINE_DATE));
    }

    // Cards & stems also resolve back to `bar_id`.
    let cards_3: Vec<&Shape> = page
        .shapes
        .iter()
        .filter(|s| s.cells.get(CELL_TIMELINE_ROLE).and_then(|c| c.val.as_str()) == Some("card"))
        .collect();
    let stems_3: Vec<&Shape> = page
        .shapes
        .iter()
        .filter(|s| s.cells.get(CELL_TIMELINE_ROLE).and_then(|c| c.val.as_str()) == Some("stem"))
        .collect();
    assert_eq!(cards_3.len(), 3);
    assert_eq!(stems_3.len(), 3);
    for s in cards_3.iter().chain(stems_3.iter()) {
        assert_eq!(find_timeline_bar_for_shape(page, s.id), Some(bar_id));
    }

    // Append a 4th milestone and verify ALL 4 markers are evenly redistributed along the bar!
    let (m4_id, append_ops) =
        add_timeline_milestone_ops(&doc, 0, bar_id, "Q4", "General Release")
            .expect("append milestone 4");
    history.run(&mut doc, "Add Milestone 4", append_ops);

    let page = &doc.pages[0];
    assert_eq!(find_timeline_bar_for_shape(page, m4_id), Some(bar_id));
    let mut marker_xs: Vec<f64> = page
        .shapes
        .iter()
        .filter(|s| s.cells.get(CELL_TIMELINE_ROLE).and_then(|c| c.val.as_str()) == Some("milestone"))
        .map(|s| s.xform.pin_x)
        .collect();
    assert_eq!(marker_xs.len(), 4);
    marker_xs.sort_by(f64::total_cmp);
    let step0 = marker_xs[1] - marker_xs[0];
    let step1 = marker_xs[2] - marker_xs[1];
    let step2 = marker_xs[3] - marker_xs[2];
    assert!(step0 > 1.0, "markers should span the bar cleanly");
    assert!((step0 - step1).abs() < 1e-4, "uneven spacing: {step0} vs {step1}");
    assert!((step1 - step2).abs() < 1e-4, "uneven spacing: {step1} vs {step2}");

    // Verify alternating above/below callout cards relative to the bar centerline.
    let bar_y = page.shape(bar_id).unwrap().xform.pin_y;
    let mut cards_4: Vec<(f64, f64)> = page
        .shapes
        .iter()
        .filter(|s| s.cells.get(CELL_TIMELINE_ROLE).and_then(|c| c.val.as_str()) == Some("card"))
        .map(|s| (s.xform.pin_x, s.xform.pin_y))
        .collect();
    cards_4.sort_by(|a, b| a.0.total_cmp(&b.0));
    assert_eq!(cards_4.len(), 4);
    assert!(cards_4[0].1 > bar_y, "card 0 above bar");
    assert!(cards_4[1].1 < bar_y, "card 1 below bar");
    assert!(cards_4[2].1 > bar_y, "card 2 above bar");
    assert!(cards_4[3].1 < bar_y, "card 3 below bar");

    // Native `.odiagram` round-trip.
    let bytes = write_diagram(&doc, None).expect("write_diagram timeline");
    let rt = read_diagram(&bytes).expect("read_diagram timeline");
    assert_eq!(rt, doc);

    // Undo / Redo symmetry.
    let with_4 = doc.clone();
    assert!(history.undo(&mut doc).is_some());
    assert_eq!(
        doc.pages[0]
            .shapes
            .iter()
            .filter(|s| s.cells.get(CELL_TIMELINE_ROLE).and_then(|c| c.val.as_str()) == Some("milestone"))
            .count(),
        3
    );
    assert!(history.undo(&mut doc).is_some());
    assert_eq!(doc, initial);
    assert!(history.redo(&mut doc).is_some());
    assert!(history.redo(&mut doc).is_some());
    assert_eq!(doc, with_4);
}

#[test]
fn timeline_bounds_and_hostile_inputs() {
    let mut doc = Diagram::new();
    let too_many: Vec<(&str, &str)> = (0..=MAX_TIMELINE_MILESTONES)
        .map(|_| ("D", "M"))
        .collect();
    assert!(create_timeline_ops(&doc, 0, "Overflow", &too_many).is_err());

    let max_ok: Vec<(&str, &str)> = (0..MAX_TIMELINE_MILESTONES)
        .map(|_| ("2026", "Step"))
        .collect();
    let (bar_id, ops) = create_timeline_ops(&doc, 0, "Full", &max_ok).expect("32 milestones ok");
    let mut history = History::new();
    history.run(&mut doc, "Full timeline", ops);

    // 33rd milestone must be rejected.
    assert!(add_timeline_milestone_ops(&doc, 0, bar_id, "2027", "Too Many").is_err());

    // Unrelated shape must not resolve as a timeline bar.
    let other_id = doc.alloc_id();
    doc.pages[0].add_shape(Shape::new_rect(other_id, 1.0, 1.0, 1.0, 1.0));
    assert_eq!(find_timeline_bar_for_shape(&doc.pages[0], other_id), None);
    assert!(add_timeline_milestone_ops(&doc, 0, other_id, "D", "T").is_err());
}

// ── 3. All 8 Built-in Starter Templates ──────────────────────────────────────

#[test]
fn all_eight_builtin_templates_instantiate_roundtrip_and_render_svg() {
    let templates = builtin_templates();
    assert_eq!(templates.len(), 8);

    let expected = [
        ("blank-architecture", "System Architecture"),
        ("microservices", "Microservices Topology"),
        ("cross-functional-bpmn", "Cross-Functional Process"),
        ("org-chart", "Engineering Org Chart"),
        ("er-schema", "Database ER Schema"),
        ("office-floor-plan", "Office Floor Plan"),
        ("product-mind-map", "Product Mind Map"),
        ("project-timeline", "Project Timeline"),
    ];
    for (info, (exp_id, exp_name)) in templates.iter().zip(expected.iter()) {
        assert_eq!(info.id, *exp_id);
        assert_eq!(info.name, *exp_name);

        let doc = instantiate_template(info.id)
            .unwrap_or_else(|e| panic!("template '{}' failed: {e}", info.id));
        assert!(!doc.pages.is_empty() && !doc.pages[0].shapes.is_empty());

        // Lossless `.odiagram` round-trip.
        let bytes = write_diagram(&doc, None)
            .unwrap_or_else(|e| panic!("template '{}' write failed: {e}", info.id));
        let rt = read_diagram(&bytes)
            .unwrap_or_else(|e| panic!("template '{}' read failed: {e}", info.id));
        assert_eq!(rt, doc, "template '{}' round-trip mismatch", info.id);

        // Non-empty display list and clean interactive SVG.
        let items = draw_page(&doc, 0, &FixedFonts, &DrawOptions::default());
        assert!(items.len() > 4);
        let svg = write_page_svg(
            &doc,
            0,
            &FixedFonts,
            &DrawOptions {
                for_print: true,
                ..Default::default()
            },
        );
        assert!(svg.contains("<svg ") && svg.trim_end().ends_with("</svg>"));
        assert!(svg.contains("<desc>"), "template '{}' should emit <desc>", info.id);
        assert!(
            svg.contains("data-shape-id="),
            "template '{}' should emit semantic shape groups",
            info.id
        );
        assert!(svg.contains("<path ") && svg.contains("<text "));
        assert!(!svg.contains("NaN") && !svg.contains("inf"));
    }
}

// ── 4. Interactive SVG Export & Security Hardening ───────────────────────────

#[test]
fn interactive_svg_semantics_escaping_hyperlinks_and_print_filtering() {
    let mut doc = Diagram::new();
    doc.title = "Edge <Gateway> & \"Core\"".into();
    doc.pages[0].layers.push(Layer {
        id: 1,
        name: "Network & Edge".into(),
        ..Default::default()
    });

    // Shape 1: layer + properties (including hostile characters & duplicate slug) + safe https link.
    let s1_id = doc.alloc_id();
    let mut s1 = Shape::new_rect(s1_id, 1.0, 4.0, 2.5, 1.2);
    s1.name = "API <Gateway>".into();
    s1.text = ShapeText::plain("Public Gateway & Proxy");
    s1.layer_members.push(1);
    s1.style.opacity = Some(0.85);
    s1.properties.push(ShapeProperty {
        name: "Owner Team".into(),
        prop_type: PropType::String,
        value: "Platform & \"Core\" <1>".into(),
        ..Default::default()
    });
    s1.properties.push(ShapeProperty {
        name: "Owner_Team".into(), // collides with slug `owner-team` -> must not emit duplicate attr!
        prop_type: PropType::String,
        value: "Duplicate".into(),
        ..Default::default()
    });
    s1.properties.push(ShapeProperty {
        name: "Secret".into(),
        prop_type: PropType::String,
        value: "Hidden".into(),
        invisible: true,
        ..Default::default()
    });
    s1.hyperlinks.push(Hyperlink {
        name: "Row_1".into(),
        description: "Docs".into(),
        address: "https://docs.example.com/api?a=1&b=2".into(),
        ..Default::default()
    });
    doc.pages[0].add_shape(s1);

    // Shape 2: hostile javascript: and file: hyperlinks MUST be strictly omitted.
    let s2_id = doc.alloc_id();
    let mut s2 = Shape::new_rect(s2_id, 5.0, 4.0, 2.5, 1.2);
    s2.name = "HostileLink".into();
    s2.text = ShapeText::plain("Untrusted Node");
    s2.hyperlinks.push(Hyperlink {
        address: "javascript:alert(1)".into(),
        ..Default::default()
    });
    s2.hyperlinks.push(Hyperlink {
        address: "file:///etc/passwd".into(),
        ..Default::default()
    });
    s2.hyperlinks.push(Hyperlink {
        address: "data:text/html,<script>evil()</script>".into(),
        ..Default::default()
    });
    doc.pages[0].add_shape(s2);

    // Add a review comment pin and a ruler guide to verify `for_print: true` omits both.
    let page_id = doc.pages[0].id;
    let (_, c_ops) = add_comment_ops(
        &doc,
        page_id,
        Some(s1_id),
        "Reviewer",
        "RV",
        1.5,
        4.5,
        "2026-12-04T00:00:00Z",
        "Check TLS config",
    )
    .expect("add comment");
    let (_, g_ops) = add_guide_ops(&doc, page_id, GuideAxis::Vertical, 3.25).expect("add guide");
    let mut history = History::new();
    history.run(&mut doc, "Comment", c_ops);
    history.run(&mut doc, "Guide", g_ops);

    let svg_print = write_page_svg(
        &doc,
        0,
        &FixedFonts,
        &DrawOptions {
            for_print: true,
            ..Default::default()
        },
    );

    // `<desc>` metadata properly XML-escaped.
    assert!(svg_print.contains("<desc>Edge &lt;Gateway&gt; &amp; &quot;Core&quot;</desc>"));

    // Semantic `<g>` attributes & `<title>` label.
    assert!(svg_print.contains(&format!("data-shape-id=\"{s1_id}\"")));
    assert!(svg_print.contains("data-shape-name=\"API &lt;Gateway&gt;\""));
    assert!(svg_print.contains("data-layer=\"Network &amp; Edge\""));
    assert!(svg_print.contains("data-prop-owner-team=\"Platform &amp; &quot;Core&quot; &lt;1&gt;\""));
    assert!(!svg_print.contains("Duplicate"), "duplicate slug must be skipped");
    assert!(!svg_print.contains("data-prop-secret="), "invisible property must be skipped");
    assert!(svg_print.contains("<title>Public Gateway &amp; Proxy</title>"));

    // Safe https:// link wrapped properly; hostile schemes completely absent!
    assert!(svg_print.contains(
        "<a href=\"https://docs.example.com/api?a=1&amp;b=2\" target=\"_blank\" rel=\"noopener noreferrer\">"
    ));
    assert!(!svg_print.contains("javascript:"));
    assert!(!svg_print.contains("file:///"));
    assert!(!svg_print.contains("data:text/html"));

    // Balanced `<g` / `</g>` and `<a ` / `</a>` tags across opacity groups.
    assert_eq!(svg_print.matches("<g ").count(), svg_print.matches("</g>").count());
    assert_eq!(svg_print.matches("<a ").count(), 1);
    assert_eq!(svg_print.matches("</a>").count(), 1);

    // `for_print: true` omits review comment pins & cyan ruler guides; screen mode includes them.
    let svg_screen = write_page_svg(&doc, 0, &FixedFonts, &DrawOptions::default());
    assert!(svg_screen.contains("#0ea5e9"), "screen SVG includes cyan ruler guide");
    assert!(!svg_print.contains("#0ea5e9"), "print SVG omits cyan ruler guide");
    assert!(svg_screen.contains("#f59e0b"), "screen SVG includes amber comment pin");
    assert!(!svg_print.contains("#f59e0b"), "print SVG omits amber comment pin");
}

// ── 5. High-DPI PNG Export (`--features png`) ────────────────────────────────

#[cfg(feature = "png")]
#[test]
fn export_png_at_dpi_scales_clamps_and_caps_at_4096() {
    use officina_diagram::{export_png_at_dpi, MAX_EXPORT_PNG_DIM};

    let doc = instantiate_template("product-mind-map").expect("mind map template");

    let png_96 = export_png_at_dpi(&doc, 0, 96.0).expect("96 dpi png");
    let png_150 = export_png_at_dpi(&doc, 0, 150.0).expect("150 dpi png");
    let png_300 = export_png_at_dpi(&doc, 0, 300.0).expect("300 dpi png");

    let parse_dims = |bytes: &[u8]| -> (u32, u32) {
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(&bytes[12..16], b"IHDR");
        assert!(bytes.windows(4).any(|w| w == b"IDAT"));
        assert!(bytes.ends_with(b"IEND\xae\x42\x60\x82"));
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        (w, h)
    };

    let (w96, h96) = parse_dims(&png_96);
    let (w150, h150) = parse_dims(&png_150);
    let (w300, h300) = parse_dims(&png_300);

    assert_eq!((w96, h96), (1056, 816));
    assert_eq!((w150, h150), (1650, 1275));
    assert_eq!((w300, h300), (3300, 2550));
    assert!(w150 > w96 && h150 > h96);
    assert!(w300 <= MAX_EXPORT_PNG_DIM && h300 <= MAX_EXPORT_PNG_DIM);

    // DPI clamping: low clamps to 72.0, extreme clamps to 300.0, NaN falls back to 96.0.
    assert_eq!(parse_dims(&export_png_at_dpi(&doc, 0, 10.0).unwrap()), (792, 612));
    assert_eq!(parse_dims(&export_png_at_dpi(&doc, 0, 999.0).unwrap()), (3300, 2550));
    assert_eq!(parse_dims(&export_png_at_dpi(&doc, 0, f64::NAN).unwrap()), (1056, 816));

    // Huge page must cap cleanly at `MAX_EXPORT_PNG_DIM = 4_096`.
    let mut huge = Diagram::new();
    huge.pages[0].width_in = 500.0;
    huge.pages[0].height_in = 250.0;
    let (hw, hh) = parse_dims(&export_png_at_dpi(&huge, 0, 300.0).unwrap());
    assert_eq!(hw, MAX_EXPORT_PNG_DIM);
    assert!(hh <= MAX_EXPORT_PNG_DIM);
    assert_eq!(MAX_EXPORT_PNG_DIM, 4_096);

    // Out-of-bounds page index returns Err.
    assert!(export_png_at_dpi(&doc, 99, 150.0).is_err());
}

// ── 6. Verifier Wave 11 Regression Tests ─────────────────────────────────────

#[test]
fn verifier_w11_regressions_nan_mindmap_depth_cap_and_extreme_timeline_bar() {
    // 1. NaN coordinates on a Mind Map parent must be repaired by `relayout_mind_map_ops`
    //    and must NEVER poison `add_mind_map_child_ops`.
    let mut doc = Diagram::new();
    let mut history = History::new();
    let ops = create_mind_map_ops(&doc, 0, "Root").expect("create mind map");
    history.run(&mut doc, "Create", ops);

    let branch_id = doc.pages[0]
        .shapes
        .iter()
        .find(|s| s.cells.get(CELL_MINDMAP_ROLE).and_then(|c| c.val.as_str()) == Some("branch"))
        .unwrap()
        .id;
    {
        let b = doc.pages[0].shape_mut(branch_id).unwrap();
        b.xform.pin_x = f64::NAN;
        b.xform.pin_y = f64::NAN;
    }

    // Relayout alone must repair NaN back to finite in-page coordinates.
    let mut relayout_doc = doc.clone();
    let rel_ops = relayout_mind_map_ops(&relayout_doc, 0, branch_id).expect("relayout NaN branch");
    assert!(!rel_ops.is_empty(), "relayout must emit SetShapeXform to repair NaN");
    history.run(&mut relayout_doc, "Relayout", rel_ops);
    for s in &relayout_doc.pages[0].shapes {
        assert!(s.xform.is_finite(), "shape {} still has non-finite xform", s.id);
    }

    // Adding a child directly under a NaN-positioned parent must also yield 100% finite coords.
    let (child_id, add_ops) =
        add_mind_map_child_ops(&doc, 0, branch_id, "Recovered").expect("add child to NaN parent");
    history.run(&mut doc, "Add Child", add_ops);
    for s in &doc.pages[0].shapes {
        assert!(s.xform.is_finite(), "shape {} has non-finite xform after add", s.id);
        if let Some(l1d) = s.line_1d {
            assert!(l1d.is_finite(), "connector {} has non-finite line_1d", s.id);
        }
    }
    assert!(doc.pages[0].shape(child_id).unwrap().xform.is_finite());

    // 2. Imported Mind Map chain deeper than MAX_MINDMAP_DEPTH (32) must be rejected
    //    (cannot bypass depth cap via unwrap_or(0) when absent from BFS depth_of).
    let mut deep = Diagram::new();
    let root_id = deep.alloc_id();
    let mut root = Shape::new_rect(root_id, 5.0, 4.0, 2.0, 0.7);
    root.cells.insert(CELL_MINDMAP_ROLE.into(), Cell::str("root"));
    deep.pages[0].add_shape(root);

    let mut parent = root_id;
    for depth in 1..=33 {
        let nid = deep.alloc_id();
        let mut s = Shape::new_rect(nid, 5.0 + depth as f64 * 0.1, 4.0, 1.2, 0.4);
        s.cells.insert(
            CELL_MINDMAP_ROLE.into(),
            Cell::str(if depth == 1 { "branch" } else { "child" }),
        );
        s.cells
            .insert(CELL_MINDMAP_PARENT.into(), Cell::str(parent.to_string()));
        s.cells.insert(CELL_MINDMAP_SIDE.into(), Cell::str("right"));
        deep.pages[0].add_shape(s);
        parent = nid;
    }
    assert!(
        add_mind_map_child_ops(&deep, 0, parent, "Depth 34").is_err(),
        "node at depth 33 (> MAX_MINDMAP_DEPTH) must not bypass depth cap"
    );

    // 3. Extreme finite `bar.xform.pin_y = 1e200` must clamp safely inside page bounds
    //    when appending a milestone.
    let mut tdoc = Diagram::new();
    let (bar_id, tops) =
        create_timeline_ops(&tdoc, 0, "Extreme", &[("Q1", "Kickoff")]).expect("create timeline");
    let mut thist = History::new();
    thist.run(&mut tdoc, "Create", tops);
    tdoc.pages[0].shape_mut(bar_id).unwrap().xform.pin_y = 1e200;

    let (m2_id, append_ops) =
        add_timeline_milestone_ops(&tdoc, 0, bar_id, "Q2", "Launch").expect("append milestone");
    thist.run(&mut tdoc, "Append", append_ops);

    let page = &tdoc.pages[0];
    let m2 = page.shape(m2_id).unwrap();
    assert!(m2.xform.is_finite());
    assert!(
        m2.xform.pin_y >= 0.0 && m2.xform.pin_y <= page.height_in,
        "marker pin_y must stay clamped within page height, got {}",
        m2.xform.pin_y
    );
    for s in &page.shapes {
        if s.id == bar_id {
            continue;
        }
        assert!(s.xform.is_finite());
        assert!(
            s.xform.pin_y >= -1e-4 && s.xform.pin_y <= page.height_in + 1e-4,
            "timeline shape {} pin_y {} out of page bounds",
            s.id,
            s.xform.pin_y
        );
        if let Some(l1d) = s.line_1d {
            assert!(l1d.is_finite());
            assert!(
                l1d.begin_y >= -1e-4
                    && l1d.begin_y <= page.height_in + 1e-4
                    && l1d.end_y >= -1e-4
                    && l1d.end_y <= page.height_in + 1e-4,
                "stem {} endpoints out of page bounds: {:?}",
                s.id,
                l1d
            );
        }
    }
}
