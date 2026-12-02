//! Wave 7 integration tests:
//! - Native review comments CRUD, `.odiagram` round-trip, backwards-compatibility,
//!   undo/redo, journal replay, hostile bounds, and `for_print` pin suppression.
//! - Visio Cross-Functional Swimlane & Org-Chart smart builders with atomic Undo/Redo.
//! - All 6 clean-room built-in starter templates (instantiation, `.odiagram` round-trip,
//!   display-list lowering, and valid SVG export).

use officina_core::container::{ContainerWriter, DocKind};
use officina_core::history::History;
use officina_core::wire::Writer;
use officina_diagram::comments::{
    add_comment_ops, delete_comment_ops, edit_comment_ops, page_comments,
    toggle_comment_resolved_ops,
};
use officina_diagram::draw::{draw_page, DrawItem, DrawOptions, DrawPaint};
use officina_diagram::journal::{replay, DiagramJournal, JournalRecord};
use officina_diagram::model::{
    rgb, CommentAuthor, CommentEntry, DataGraphicRule, Diagram, Shape, StructureKind,
    MAX_COMMENTS_PER_PAGE, MAX_COMMENT_AUTHORS, MAX_COMMENT_BYTES,
};
use officina_diagram::native::{
    read_diagram, write_diagram, CHUNK_COMMENTS, CHUNK_DOC_META, CHUNK_PAGE,
};
use officina_diagram::routing::shape_page_aabb;
use officina_diagram::svg::write_page_svg;
use officina_diagram::swimlanes::{
    add_org_subordinate_ops, add_swimlane_ops, create_cross_functional_flowchart_ops,
    SwimlaneOrientation, MAX_PHASES, MAX_SWIMLANES,
};
use officina_diagram::templates::{builtin_templates, instantiate_template};
use officina_diagram::units::Unit;
use officina_text::layout::FixedFonts;

// ── 1. Review Comments: CRUD, Undo/Redo, Journal Replay, .odiagram Round-trip ─

#[test]
fn comments_crud_undo_redo_journal_and_native_roundtrip() {
    let mut doc = Diagram::new();
    let page_id = doc.pages[0].id;
    let s1_id = doc.alloc_id();
    let s1 = Shape::new_rect(s1_id, 2.0, 4.0, 2.0, 1.0);
    doc.pages[0].add_shape(s1);

    let base = doc.clone();
    let mut history = History::new();
    let mut journal = DiagramJournal::new(Vec::new());

    // Add free-standing comment + shape-attached comment.
    let (c1, ops1) = add_comment_ops(
        &doc,
        page_id,
        None,
        "Ada Lovelace",
        "AL",
        1.5,
        6.5,
        "2026-12-02T10:00:00Z",
        "Check ingress latency budget.",
    )
    .expect("add c1");
    journal
        .append(&JournalRecord::Run {
            label: "Add comment 1".into(),
            ops: ops1.clone(),
        })
        .expect("journal append 1");
    history.run(&mut doc, "Add comment 1", ops1);

    let (c2, ops2) = add_comment_ops(
        &doc,
        page_id,
        Some(s1_id),
        "Ada Lovelace",
        "AL",
        0.0,
        0.0,
        "2026-12-02T10:05:00Z",
        "Confirm shape sizing.",
    )
    .expect("add c2");
    journal
        .append(&JournalRecord::Run {
            label: "Add comment 2".into(),
            ops: ops2.clone(),
        })
        .expect("journal append 2");
    history.run(&mut doc, "Add comment 2", ops2);

    // Same author reused rather than duplicated.
    assert_eq!(doc.comment_authors.len(), 1);
    assert_eq!(page_comments(&doc, page_id).len(), 2);

    // Edit c1 text.
    let edit_ops =
        edit_comment_ops(&doc, c1, "Updated: check p99 ingress latency budget.").expect("edit c1");
    journal
        .append(&JournalRecord::Run {
            label: "Edit comment 1".into(),
            ops: edit_ops.clone(),
        })
        .expect("journal append edit");
    history.run(&mut doc, "Edit comment 1", edit_ops);
    assert_eq!(
        doc.comments.iter().find(|c| c.id == c1).unwrap().text,
        "Updated: check p99 ingress latency budget."
    );

    // Toggle resolved on c2.
    let resolve_ops = toggle_comment_resolved_ops(&doc, c2).expect("resolve c2");
    journal
        .append(&JournalRecord::Run {
            label: "Resolve comment 2".into(),
            ops: resolve_ops.clone(),
        })
        .expect("journal append resolve");
    history.run(&mut doc, "Resolve comment 2", resolve_ops);
    assert!(doc.comments.iter().find(|c| c.id == c2).unwrap().resolved);

    // Native `.odiagram` round-trip preserves authors, comments, resolved state, and coords.
    let bytes = write_diagram(&doc, None).expect("write_diagram with comments");
    let rt = read_diagram(&bytes).expect("read_diagram with comments");
    assert_eq!(rt, doc);

    // Delete c1, then Undo and Redo.
    let pre_delete = doc.clone();
    let del_ops = delete_comment_ops(&doc, c1).expect("delete c1");
    journal
        .append(&JournalRecord::Run {
            label: "Delete comment 1".into(),
            ops: del_ops.clone(),
        })
        .expect("journal append delete");
    history.run(&mut doc, "Delete comment 1", del_ops);
    assert_eq!(doc.comments.len(), 1);

    journal
        .append(&JournalRecord::Undo)
        .expect("journal append undo");
    assert!(history.undo(&mut doc).is_some());
    assert_eq!(doc, pre_delete);

    journal
        .append(&JournalRecord::Redo)
        .expect("journal append redo");
    assert!(history.redo(&mut doc).is_some());
    assert_eq!(doc.comments.len(), 1);
    assert_eq!(doc.comments[0].id, c2);

    // Replay journal from `base` matches `doc` bit-for-bit.
    let jbytes = journal.into_inner();
    let outcome = replay(&base, &jbytes);
    assert_eq!(outcome.torn_bytes, 0);
    assert_eq!(outcome.doc, doc);

    // Full undo unwinds cleanly back to `base`.
    while history.undo(&mut doc).is_some() {}
    assert_eq!(doc, base);
}

#[test]
fn comments_native_backwards_compat_without_chunk_8() {
    // A diagram with no comments does not require CHUNK_COMMENTS and reads back cleanly.
    let doc = Diagram::new();
    let bytes = write_diagram(&doc, None).expect("write empty-comment diagram");
    let rt = read_diagram(&bytes).expect("read older-style diagram without chunk 8");
    assert!(rt.comment_authors.is_empty());
    assert!(rt.comments.is_empty());
    assert_eq!(rt, doc);
}

#[test]
fn comments_pin_rendering_and_for_print_omission() {
    let mut doc = Diagram::new();
    let page_id = doc.pages[0].id;
    let sid = doc.alloc_id();
    doc.pages[0].add_shape(Shape::new_rect(sid, 3.0, 3.0, 2.0, 1.0));

    let mut history = History::new();
    let (_c1, ops1) = add_comment_ops(
        &doc,
        page_id,
        None,
        "Reviewer",
        "RV",
        1.5,
        6.0,
        "2026-12-02",
        "Open comment",
    )
    .expect("add open comment");
    history.run(&mut doc, "c1", ops1);

    let (c2, ops2) = add_comment_ops(
        &doc,
        page_id,
        Some(sid),
        "Reviewer",
        "RV",
        0.0,
        0.0,
        "2026-12-02",
        "Resolved comment",
    )
    .expect("add shape comment");
    history.run(&mut doc, "c2", ops2);
    let rops = toggle_comment_resolved_ops(&doc, c2).expect("toggle resolved");
    history.run(&mut doc, "resolve", rops);

    let screen_items = draw_page(&doc, 0, &FixedFonts, &DrawOptions::default());
    let print_items = draw_page(
        &doc,
        0,
        &FixedFonts,
        &DrawOptions {
            for_print: true,
            ..Default::default()
        },
    );

    let amber = rgb(0xF5, 0x9E, 0x0B);
    let green = rgb(0x16, 0xA3, 0x4A);

    let has_amber_pin = screen_items.iter().any(|it| {
        matches!(
            it,
            DrawItem::Path {
                shape_id: None,
                fill: Some(DrawPaint::Solid(c)),
                ..
            } if *c == amber
        )
    });
    let has_green_pin = screen_items.iter().any(|it| {
        matches!(
            it,
            DrawItem::Path {
                shape_id: None,
                fill: Some(DrawPaint::Solid(c)),
                ..
            } if *c == green
        )
    });
    let has_pin_label_1 = screen_items
        .iter()
        .any(|it| matches!(it, DrawItem::Text { plain_text, .. } if plain_text == "1"));
    let has_pin_label_2 = screen_items
        .iter()
        .any(|it| matches!(it, DrawItem::Text { plain_text, .. } if plain_text == "2"));

    assert!(has_amber_pin, "expected amber open comment pin on screen");
    assert!(has_green_pin, "expected green resolved comment pin on screen");
    assert!(has_pin_label_1, "expected '1' badge text on screen");
    assert!(has_pin_label_2, "expected '2' badge text on screen");

    // Print / PDF / SVG export with `for_print: true` must omit all comment pins.
    let print_has_pin_color = print_items.iter().any(|it| {
        matches!(
            it,
            DrawItem::Path {
                shape_id: None,
                fill: Some(DrawPaint::Solid(c)),
                ..
            } if *c == amber || *c == green
        )
    });
    let print_has_pin_text = print_items
        .iter()
        .any(|it| matches!(it, DrawItem::Text { plain_text, .. } if plain_text == "1" || plain_text == "2"));
    assert!(
        !print_has_pin_color && !print_has_pin_text,
        "comment pins must be omitted when for_print is true"
    );

    let svg_print = write_page_svg(
        &doc,
        0,
        &FixedFonts,
        &DrawOptions {
            for_print: true,
            ..Default::default()
        },
    );
    assert!(!svg_print.contains("#f59e0b"));
    assert!(!svg_print.contains("#16a34a"));
}

#[test]
fn comments_hostile_bounds_rejected() {
    let doc = Diagram::new();
    let page_id = doc.pages[0].id;

    // 1. Oversized comment text (> MAX_COMMENT_BYTES).
    let huge = "x".repeat(MAX_COMMENT_BYTES + 1);
    assert!(add_comment_ops(&doc, page_id, None, "A", "A", 1.0, 1.0, "", &huge).is_err());

    // 2. Non-finite coordinates (`NaN` / `Inf`).
    assert!(add_comment_ops(&doc, page_id, None, "A", "A", f64::NAN, 1.0, "", "hi").is_err());
    assert!(
        add_comment_ops(&doc, page_id, None, "A", "A", 1.0, f64::INFINITY, "", "hi").is_err()
    );
    assert!(
        add_comment_ops(&doc, page_id, None, "A", "A", f64::NEG_INFINITY, 1.0, "", "hi").is_err()
    );

    // 3. Writer rejects non-finite coords and oversized comment directly.
    let mut bad_nan = Diagram::new();
    bad_nan.comments.push(CommentEntry {
        id: 1,
        page_id,
        shape_id: None,
        author_id: 1,
        x_in: f64::NAN,
        y_in: 1.0,
        date_iso: String::new(),
        text: "bad".into(),
        resolved: false,
    });
    assert!(write_diagram(&bad_nan, None).is_err());

    let mut bad_len = Diagram::new();
    bad_len.comments.push(CommentEntry {
        id: 1,
        page_id,
        shape_id: None,
        author_id: 1,
        x_in: 1.0,
        y_in: 1.0,
        date_iso: String::new(),
        text: huge.clone(),
        resolved: false,
    });
    assert!(write_diagram(&bad_len, None).is_err());

    // 4. MAX_COMMENTS_PER_PAGE ceiling.
    let mut full = Diagram::new();
    full.comment_authors.push(CommentAuthor {
        id: 1,
        name: "A".into(),
        initials: "A".into(),
    });
    for i in 0..MAX_COMMENTS_PER_PAGE {
        full.comments.push(CommentEntry {
            id: (i + 1) as u32,
            page_id,
            shape_id: None,
            author_id: 1,
            x_in: 1.0,
            y_in: 1.0,
            date_iso: String::new(),
            text: "ok".into(),
            resolved: false,
        });
    }
    assert!(add_comment_ops(&full, page_id, None, "A", "A", 1.0, 1.0, "", "overflow").is_err());
    full.comments.push(CommentEntry {
        id: (MAX_COMMENTS_PER_PAGE + 1) as u32,
        page_id,
        shape_id: None,
        author_id: 1,
        x_in: 1.0,
        y_in: 1.0,
        date_iso: String::new(),
        text: "overflow".into(),
        resolved: false,
    });
    assert!(write_diagram(&full, None).is_err());

    // 5. MAX_COMMENT_AUTHORS ceiling.
    let mut full_auth = Diagram::new();
    for i in 0..MAX_COMMENT_AUTHORS {
        full_auth.comment_authors.push(CommentAuthor {
            id: (i + 1) as u32,
            name: format!("Author {i}"),
            initials: "AU".into(),
        });
    }
    assert!(
        add_comment_ops(&full_auth, page_id, None, "Brand New Author", "BN", 1.0, 1.0, "", "hi")
            .is_err()
    );
    full_auth.comment_authors.push(CommentAuthor {
        id: (MAX_COMMENT_AUTHORS + 1) as u32,
        name: "Overflow".into(),
        initials: "OV".into(),
    });
    assert!(write_diagram(&full_auth, None).is_err());

    // 6. Craft hostile binary CHUNK_COMMENTS with NaN coordinate & bogus pre-alloc count.
    let base_bytes = write_diagram(&Diagram::new(), None).expect("base bytes");
    let reader = officina_core::container::ContainerReader::open(
        &base_bytes,
        officina_core::container::Limits {
            max_chunk: 64 << 20,
            max_chunks: 1024,
        },
    )
    .expect("open base");
    let meta = reader
        .entries()
        .iter()
        .enumerate()
        .find(|(_, e)| e.kind == CHUNK_DOC_META)
        .map(|(i, _)| reader.chunk(i).unwrap().to_vec())
        .unwrap();
    let page_chunk = reader
        .entries()
        .iter()
        .enumerate()
        .find(|(_, e)| e.kind == CHUNK_PAGE)
        .map(|(i, _)| reader.chunk(i).unwrap().to_vec())
        .unwrap();

    // 6a: NaN x_in inside CHUNK_COMMENTS.
    let mut cw = ContainerWriter::new(Vec::new(), DocKind::Diagram).unwrap();
    cw.add(CHUNK_DOC_META, &meta).unwrap();
    cw.add(CHUNK_PAGE, &page_chunk).unwrap();
    let mut nan_payload = Writer::new();
    nan_payload.u16(1);
    nan_payload.var(0); // 0 authors
    nan_payload.var(1); // 1 comment
    nan_payload.u32(1);
    nan_payload.u32(page_id);
    nan_payload.u8(0); // shape_id = None
    nan_payload.u32(1);
    nan_payload.f64(f64::NAN);
    nan_payload.f64(2.0);
    nan_payload.str("");
    nan_payload.str("hello");
    nan_payload.u8(0);
    cw.add(CHUNK_COMMENTS, &nan_payload.into_bytes()).unwrap();
    let raw_nan = cw.finish().unwrap();
    assert!(read_diagram(&raw_nan).is_err(), "NaN in CHUNK_COMMENTS must fail");

    // 6b: Bogus huge count claiming 1_000_000 authors in tiny buffer (pre-allocation bomb).
    let mut cw2 = ContainerWriter::new(Vec::new(), DocKind::Diagram).unwrap();
    cw2.add(CHUNK_DOC_META, &meta).unwrap();
    cw2.add(CHUNK_PAGE, &page_chunk).unwrap();
    let mut bomb = Writer::new();
    bomb.u16(1);
    bomb.var(1_000_000);
    cw2.add(CHUNK_COMMENTS, &bomb.into_bytes()).unwrap();
    let raw_bomb = cw2.finish().unwrap();
    assert!(read_diagram(&raw_bomb).is_err(), "pre-alloc bomb in CHUNK_COMMENTS must fail");

    // 6c: Duplicate CHUNK_COMMENTS chunks must be rejected.
    let mut cw3 = ContainerWriter::new(Vec::new(), DocKind::Diagram).unwrap();
    cw3.add(CHUNK_DOC_META, &meta).unwrap();
    cw3.add(CHUNK_PAGE, &page_chunk).unwrap();
    let mut empty_c = Writer::new();
    empty_c.u16(1);
    empty_c.var(0);
    empty_c.var(0);
    let ec_bytes = empty_c.into_bytes();
    cw3.add(CHUNK_COMMENTS, &ec_bytes).unwrap();
    cw3.add(CHUNK_COMMENTS, &ec_bytes).unwrap();
    let raw_dup = cw3.finish().unwrap();
    assert!(read_diagram(&raw_dup).is_err(), "duplicate CHUNK_COMMENTS must fail");

    // 6d: Oversized comment text inside CHUNK_COMMENTS must be rejected on read.
    let mut cw4 = ContainerWriter::new(Vec::new(), DocKind::Diagram).unwrap();
    cw4.add(CHUNK_DOC_META, &meta).unwrap();
    cw4.add(CHUNK_PAGE, &page_chunk).unwrap();
    let mut big_payload = Writer::new();
    big_payload.u16(1);
    big_payload.var(0);
    big_payload.var(1);
    big_payload.u32(1);
    big_payload.u32(page_id);
    big_payload.u8(0);
    big_payload.u32(1);
    big_payload.f64(1.0);
    big_payload.f64(1.0);
    big_payload.str("");
    big_payload.str(&huge);
    big_payload.u8(0);
    cw4.add(CHUNK_COMMENTS, &big_payload.into_bytes()).unwrap();
    let raw_big = cw4.finish().unwrap();
    assert!(read_diagram(&raw_big).is_err(), "oversized comment in CHUNK_COMMENTS must fail");
}

// ── 2. Cross-Functional Swimlanes & Org-Chart Smart Builders ─────────────────

#[test]
fn swimlane_pool_add_lane_and_undo_redo() {
    let mut doc = Diagram::new();
    let before_pool = doc.clone();
    let mut history = History::new();

    let (pool_id, pool_ops) = create_cross_functional_flowchart_ops(
        &doc,
        0,
        "Order Fulfillment",
        &["Customer", "Engineering", "Ops"],
        &["Intake", "Build", "Ship"],
        SwimlaneOrientation::Horizontal,
    )
    .expect("create horizontal pool");
    history.run(&mut doc, "Create Pool", pool_ops);

    let pool = doc.pages[0].shape(pool_id).expect("pool exists");
    assert!(matches!(
        pool.structure.kind,
        StructureKind::Swimlane {
            horizontal: true,
            ..
        }
    ));
    assert_eq!(pool.structure.members.len(), 3);
    let height_before_add = pool.xform.height;

    // Append a 4th swimlane and verify auto-resize + single Undo/Redo.
    let pre_add = doc.clone();
    let (lane4_id, add_ops) = add_swimlane_ops(&doc, 0, pool_id, "Security").expect("add lane 4");
    history.run(&mut doc, "Add Security Lane", add_ops);

    let pool_after = doc.pages[0].shape(pool_id).expect("pool after add");
    assert_eq!(pool_after.structure.members.len(), 4);
    assert!(pool_after.structure.members.contains(&lane4_id));
    assert!(
        pool_after.xform.height > height_before_add + 0.5,
        "pool height must grow when a new horizontal lane is appended"
    );
    assert!(doc.pages[0].shape(lane4_id).is_some());

    // Single Undo removes lane 4 and restores exact pool geometry.
    assert!(history.undo(&mut doc).is_some());
    assert_eq!(doc, pre_add);

    // Redo restores lane 4 cleanly.
    assert!(history.redo(&mut doc).is_some());
    assert_eq!(doc.pages[0].shape(pool_id).unwrap().structure.members.len(), 4);

    // Undo twice unwinds all the way back to empty document.
    assert!(history.undo(&mut doc).is_some());
    assert!(history.undo(&mut doc).is_some());
    assert_eq!(doc, before_pool);

    // Vertical orientation + bounds checks.
    let (vpool_id, vops) = create_cross_functional_flowchart_ops(
        &doc,
        0,
        "Vertical Flow",
        &["Phase A", "Phase B"],
        &["Q1", "Q2"],
        SwimlaneOrientation::Vertical,
    )
    .expect("create vertical pool");
    history.run(&mut doc, "Create Vertical Pool", vops);
    let v_w_before = doc.pages[0].shape(vpool_id).unwrap().xform.width;
    let (_v3, vadd) = add_swimlane_ops(&doc, 0, vpool_id, "Phase C").expect("add vertical lane");
    history.run(&mut doc, "Add Vertical Lane", vadd);
    assert!(doc.pages[0].shape(vpool_id).unwrap().xform.width > v_w_before + 0.5);

    // Error bounds: empty lanes, > MAX_SWIMLANES, > MAX_PHASES.
    assert!(create_cross_functional_flowchart_ops(
        &doc,
        0,
        "Bad",
        &[],
        &[],
        SwimlaneOrientation::Horizontal
    )
    .is_err());
    let too_many_lanes: Vec<&str> = vec!["L"; MAX_SWIMLANES + 1];
    assert!(create_cross_functional_flowchart_ops(
        &doc,
        0,
        "Bad",
        &too_many_lanes,
        &[],
        SwimlaneOrientation::Horizontal
    )
    .is_err());
    let too_many_phases: Vec<&str> = vec!["P"; MAX_PHASES + 1];
    assert!(create_cross_functional_flowchart_ops(
        &doc,
        0,
        "Bad",
        &["A"],
        &too_many_phases,
        SwimlaneOrientation::Horizontal
    )
    .is_err());
}

#[test]
fn org_subordinate_builder_layout_glue_and_single_undo_redo() {
    let mut doc = Diagram::new();
    let mgr_id = doc.alloc_id();
    doc.pages[0].add_shape(Shape::new_rect(mgr_id, 4.5, 6.5, 1.8, 0.85));

    let pre_sub = doc.clone();
    let mut history = History::new();

    let (sub1, ops1) =
        add_org_subordinate_ops(&doc, 0, mgr_id, "Alice Lin", "Staff Engineer").expect("sub 1");
    history.run(&mut doc, "Add Subordinate 1", ops1);

    let sub_shape = doc.pages[0].shape(sub1).expect("subordinate exists");
    assert!(sub_shape
        .properties
        .iter()
        .any(|p| p.name == "Name" && p.value == "Alice Lin"));
    assert!(sub_shape
        .properties
        .iter()
        .any(|p| p.name == "Role" && p.value == "Staff Engineer"));
    assert_eq!(doc.pages[0].connects.len(), 2);

    let mgr_aabb = shape_page_aabb(&doc.pages[0], mgr_id).expect("mgr aabb");
    let sub_aabb = shape_page_aabb(&doc.pages[0], sub1).expect("sub aabb");
    assert!(
        mgr_aabb[1] >= sub_aabb[3] - 1e-6,
        "Tree(TopToBottom) must place subordinate strictly below manager"
    );

    let post_sub1 = doc.clone();

    // Add a second sibling subordinate and verify no overlap.
    let (sub2, ops2) =
        add_org_subordinate_ops(&doc, 0, mgr_id, "Bob Tran", "Senior Engineer").expect("sub 2");
    history.run(&mut doc, "Add Subordinate 2", ops2);
    let b1 = shape_page_aabb(&doc.pages[0], sub1).unwrap();
    let b2 = shape_page_aabb(&doc.pages[0], sub2).unwrap();
    let separated_x = b1[2] <= b2[0] + 1e-6 || b2[2] <= b1[0] + 1e-6;
    assert!(separated_x, "siblings must not overlap horizontally");

    // Single Undo reverts sub2 + connector + tree reflow cleanly.
    assert!(history.undo(&mut doc).is_some());
    assert_eq!(doc, post_sub1);

    // Another single Undo reverts sub1 back to original single-manager doc.
    assert!(history.undo(&mut doc).is_some());
    assert_eq!(doc, pre_sub);

    // Redo restores sub1 cleanly.
    assert!(history.redo(&mut doc).is_some());
    assert_eq!(doc, post_sub1);
}

// ── 3. All 6 Built-in Starter Templates ──────────────────────────────────────

#[test]
fn all_six_builtin_templates_instantiate_roundtrip_and_render_svg() {
    let templates = builtin_templates();
    assert_eq!(templates.len(), 6);

    let expected_ids = [
        "blank-architecture",
        "microservices",
        "cross-functional-bpmn",
        "org-chart",
        "er-schema",
        "office-floor-plan",
    ];
    for (info, expected) in templates.iter().zip(expected_ids.iter()) {
        assert_eq!(info.id, *expected);
        assert!(!info.name.is_empty());
        assert!(!info.category.is_empty());
        assert!(!info.description.is_empty());

        let doc = instantiate_template(info.id)
            .unwrap_or_else(|e| panic!("template '{}' failed to instantiate: {e}", info.id));
        assert!(
            !doc.pages.is_empty() && !doc.pages[0].shapes.is_empty(),
            "template '{}' must have shapes on page 0",
            info.id
        );

        // Native `.odiagram` round-trip.
        let bytes = write_diagram(&doc, None)
            .unwrap_or_else(|e| panic!("template '{}' write_diagram failed: {e}", info.id));
        let rt = read_diagram(&bytes)
            .unwrap_or_else(|e| panic!("template '{}' read_diagram failed: {e}", info.id));
        assert_eq!(rt, doc, "template '{}' must round-trip losslessly", info.id);

        // Display-list lowering.
        let items = draw_page(&doc, 0, &FixedFonts, &DrawOptions::default());
        assert!(
            items.len() > 4,
            "template '{}' must lower to non-empty DrawItems",
            info.id
        );

        // Valid SVG export.
        let svg = write_page_svg(
            &doc,
            0,
            &FixedFonts,
            &DrawOptions {
                for_print: true,
                ..Default::default()
            },
        );
        assert!(
            svg.contains("<svg ") && svg.trim_end().ends_with("</svg>"),
            "template '{}' must export well-formed SVG",
            info.id
        );
        assert!(
            svg.contains("<path ") && svg.contains("<text "),
            "template '{}' SVG must include paths and text",
            info.id
        );
        assert!(
            !svg.contains("NaN") && !svg.contains("inf"),
            "template '{}' SVG must contain no NaN/inf",
            info.id
        );
    }

    assert!(instantiate_template("nonexistent-template").is_err());
}

#[test]
fn templates_domain_specific_features_verified() {
    // 1. blank-architecture: linked background title block with `<fld>`, DataBar + IconSet Data Graphics.
    let arch = instantiate_template("blank-architecture").unwrap();
    assert_eq!(arch.pages.len(), 2);
    assert!(arch.pages[0].back_page.is_some());
    assert!(arch.pages[1].is_background);
    assert!(arch.pages[1].shapes.iter().any(|s| !s.text.fields.is_empty()));
    assert!(arch.pages[0].shapes.iter().any(|s| {
        s.data_graphic.as_ref().is_some_and(|dg| {
            dg.rules
                .iter()
                .any(|r| matches!(r, DataGraphicRule::DataBar { .. }))
        })
    }));
    assert!(arch.pages[0].shapes.iter().any(|s| {
        s.data_graphic.as_ref().is_some_and(|dg| {
            dg.rules
                .iter()
                .any(|r| matches!(r, DataGraphicRule::IconSet { .. }))
        })
    }));

    // 2. microservices: all 7 named services + glued routed connectors.
    let ms = instantiate_template("microservices").unwrap();
    for svc in [
        "API Gateway",
        "Auth",
        "Orders",
        "Inventory",
        "Event Bus",
        "Postgres",
        "Redis",
    ] {
        assert!(
            ms.pages[0]
                .shapes
                .iter()
                .any(|s| s.text.plain_string().contains(svc)),
            "microservices template missing '{svc}'"
        );
    }
    assert!(ms.pages[0].connects.len() >= 16);

    // 3. cross-functional-bpmn: 3 swimlanes (Customer, Engineering, Ops).
    let bpmn = instantiate_template("cross-functional-bpmn").unwrap();
    for lane in ["Customer", "Engineering", "Ops"] {
        assert!(
            bpmn.pages[0]
                .shapes
                .iter()
                .any(|s| s.text.plain_string().contains(lane)),
            "cross-functional-bpmn missing lane '{lane}'"
        );
    }

    // 4. org-chart: Role Shape Data + tree layout.
    let org = instantiate_template("org-chart").unwrap();
    let role_count = org.pages[0]
        .shapes
        .iter()
        .filter(|s| s.properties.iter().any(|p| p.name == "Role"))
        .count();
    assert!(role_count >= 7, "org-chart should have >= 7 people with Role property");

    // 5. er-schema: 4 tables + crow's-foot ERD cardinality arrowheads.
    let er = instantiate_template("er-schema").unwrap();
    for tbl in ["Users", "Orders", "LineItems", "Products"] {
        assert!(
            er.pages[0].shapes.iter().any(|s| s.name == tbl),
            "er-schema missing table '{tbl}'"
        );
    }
    let er_arrows = er.pages[0]
        .shapes
        .iter()
        .filter(|s| {
            s.is_1d
                && s.style
                    .stroke
                    .as_ref()
                    .is_some_and(|st| st.begin_arrow == 25 && (st.end_arrow == 27 || st.end_arrow == 29))
        })
        .count();
    assert_eq!(er_arrows, 3, "expected 3 crow's-foot ER connectors");

    // 6. office-floor-plan: DrawingScale + live FeetInches architectural Dimension Lines.
    let fp = instantiate_template("office-floor-plan").unwrap();
    assert_eq!(fp.pages[0].unit, Unit::Ft);
    assert!((fp.pages[0].drawing_scale - 48.0).abs() < 1e-6);
    let dim_labels: Vec<String> = fp.pages[0]
        .shapes
        .iter()
        .filter(|s| s.name.starts_with("Dimension."))
        .map(|s| s.text.plain_string())
        .collect();
    assert_eq!(dim_labels.len(), 2);
    assert!(dim_labels.iter().any(|t| t == "28' 0\""));
    assert!(dim_labels.iter().any(|t| t == "20' 0\""));
}
