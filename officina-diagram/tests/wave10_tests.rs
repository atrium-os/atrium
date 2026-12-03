//! Wave 10 Phase A Track 1 integration tests for `officina-diagram`:
//! - Structural & Visual Diagram Diff Engine (`diff.rs`):
//!   `diff_diagrams`, `diff_summary_markdown`, `page_diff_highlights`,
//!   cross-ID case-insensitive page matching, guides/comments counts,
//!   `MAX_DIFF_ENTRIES` & `MAX_DIFF_MD_BYTES` caps, removed ghost bboxes,
//!   and non-finite coordinate resilience.
//! - Auto-Generated Legend Card & Bill-of-Materials (BOM) Summary Table (`legend.rs`):
//!   `generate_legend_ops` and `generate_bom_table_ops`, DataGraphic/layer/style
//!   categorization, ShapeProperty aggregation & numeric Cost totaling,
//!   exclusion of connectors/containers/callouts/dimensions/existing cards,
//!   free-margin placement inside page bounds, atomic undo/redo,
//!   `draw_page` + SVG export + `.odiagram` round-trip.

use officina_core::history::History;
use officina_diagram::containers::{
    add_member_to_container, attach_callout, attach_color_by_value_ops, attach_icon_set_ops,
};
use officina_diagram::diff::{
    diff_diagrams, diff_summary_markdown, page_diff_highlights, ChangeKind, DiagramDiff,
    PageDiffSummary, ShapeChangeDetail, ShapeDiff, MAX_DIFF_ENTRIES, MAX_DIFF_MD_BYTES,
};
use officina_diagram::dimension::{create_dimension_line_ops, DimensionKind, DimensionUnit};
use officina_diagram::draw::{draw_page, DrawItem, DrawOptions};
use officina_diagram::legend::{
    generate_bom_table_ops, generate_legend_ops, CELL_BOM_TAG, CELL_LEGEND_TAG, MAX_BOM_ROWS,
    MAX_LEGEND_ITEMS,
};
use officina_diagram::model::{
    Color, CommentAuthor, CommentEntry, Connect, DashPattern, Diagram, Fill, Guide, GuideAxis,
    Layer, Master, MasterType, Page, PropType, Shape, ShapeKind, ShapeProperty, ShapeText, Stroke,
    StructureKind, Xform2D, FROM_PART_BEGIN, FROM_PART_END, MAX_NAME_BYTES,
    TO_PART_CONNECTION_BASE, TO_PART_WHOLE_SHAPE,
};
use officina_diagram::native::{read_diagram, write_diagram};
use officina_diagram::ops::DiagramOp;
use officina_diagram::routing::shape_page_aabb;
use officina_diagram::svg::write_page_svg;
use officina_diagram::validate::{validate_page, RuleSet};
use officina_text::layout::FixedFonts;

fn make_prop(name: &str, value: &str, prop_type: PropType) -> ShapeProperty {
    ShapeProperty {
        name: name.into(),
        label: name.into(),
        prop_type,
        value: value.into(),
        ..Default::default()
    }
}

fn glue_connector(page: &mut Page, conn_id: u32, src: u32, dst: u32) {
    page.connects.push(Connect {
        from_sheet: conn_id,
        from_cell: "BeginX".into(),
        from_part: FROM_PART_BEGIN,
        to_sheet: src,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });
    page.connects.push(Connect {
        from_sheet: conn_id,
        from_cell: "EndX".into(),
        from_part: FROM_PART_END,
        to_sheet: dst,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });
}

fn collect_group_texts(page: &Page, group_id: u32) -> Vec<String> {
    let mut texts = Vec::new();
    if let Some(g) = page.shape(group_id) {
        for &cid in &g.children {
            if let Some(c) = page.shape(cid) {
                let s = c.text.plain_string();
                if !s.is_empty() {
                    texts.push(s);
                }
            }
        }
    }
    texts
}

// ── 1. Structural & Visual Diagram Diff Engine ───────────────────────────────

#[test]
fn diff_identical_and_sub_epsilon_jitter_produces_empty_diff() {
    let mut base = Diagram::new();
    let mut s1 = Shape::new_rect(10, 1.0, 2.0, 2.0, 1.0);
    s1.text = ShapeText::plain("API Gateway");
    base.pages[0].add_shape(s1);

    let mut target = base.clone();
    // Sub-epsilon (< 1e-3 in) floating-point noise must not trigger a diff.
    if let Some(s) = target.pages[0].shape_mut(10) {
        s.xform.pin_x += 0.0004;
        s.xform.pin_y -= 0.0003;
    }

    let diff = diff_diagrams(&base, &target);
    assert!(diff.pages.is_empty());
    assert!(diff.shape_diffs.is_empty());
    assert!(!diff.truncated);

    let md = diff_summary_markdown(&diff);
    assert!(md.contains("No changes detected"));
    assert!(page_diff_highlights(&diff, 0).is_empty());
}

#[test]
fn diff_detects_all_shape_change_kinds_and_highlights_removed_ghosts() {
    let mut base = Diagram::new();
    base.masters.push(Master {
        id: 1,
        name: "Service".into(),
        prompt: String::new(),
        unique_id: "{M1}".into(),
        master_type: MasterType::Normal,
        shapes: vec![Shape::new_rect(1, 0.0, 0.0, 1.5, 0.8)],
        root_shapes: vec![1],
        icon_png: None,
    });
    base.masters.push(Master {
        id: 2,
        name: "Database".into(),
        prompt: String::new(),
        unique_id: "{M2}".into(),
        master_type: MasterType::Normal,
        shapes: vec![Shape::new_rect(1, 0.0, 0.0, 1.5, 0.8)],
        root_shapes: vec![1],
        icon_png: None,
    });

    // Shape 10: will be moved & resized.
    let mut s_move = Shape::new_rect(10, 1.0, 2.0, 1.5, 0.8);
    s_move.name = "Auth".into();
    s_move.text = ShapeText::plain("Auth");
    base.pages[0].add_shape(s_move);

    // Shape 11: will be re-labeled only (text change, no false style change).
    let mut s_text = Shape::new_rect(11, 3.0, 2.0, 1.5, 0.8);
    s_text.name = "Orders".into();
    base.pages[0].add_shape(s_text);

    // Shape 12: will be re-styled (fill + stroke dash).
    let mut s_style = Shape::new_rect(12, 5.0, 2.0, 1.5, 0.8);
    s_style.name = "Cache".into();
    s_style.style.fill = Some(Fill::Solid(Color::rgb(0xFF, 0xFF, 0xFF)));
    base.pages[0].add_shape(s_style);

    // Shape 13: ShapeProperty data changed.
    let mut s_data = Shape::new_rect(13, 1.0, 4.0, 1.5, 0.8);
    s_data.name = "Billing".into();
    s_data.properties = vec![
        make_prop("Tier", "Gold", PropType::String),
        make_prop("Cost", "$200", PropType::Currency),
        make_prop("Legacy", "yes", PropType::String),
    ];
    base.pages[0].add_shape(s_data);

    // Shape 14: Master changed.
    let mut s_master = Shape::new_rect(14, 3.0, 4.0, 1.5, 0.8);
    s_master.name = "Store".into();
    s_master.master_id = Some(1);
    base.pages[0].add_shape(s_master);

    // Shape 15: Removed in target (must emit red ghost bbox from `base`!).
    let mut s_removed = Shape::new_rect(15, 7.0, 5.0, 1.8, 0.9);
    s_removed.text = ShapeText::plain("Deprecated Proxy");
    base.pages[0].add_shape(s_removed);

    // Connector 20: glued 10 -> 11 in base, rewired 10 -> 12 in target.
    let c20 = Shape::new_connector(20, 2.5, 2.4, 3.0, 2.4);
    base.pages[0].add_shape(c20);
    glue_connector(&mut base.pages[0], 20, 10, 11);

    let mut target = base.clone();
    // Apply mutations to target:
    // 10: move (+0.5, +1.0) and resize (+0.4, +0.2).
    if let Some(s) = target.pages[0].shape_mut(10) {
        s.xform = Xform2D::rect(1.5, 3.0, 1.9, 1.0);
    }
    // 11: add plain text only.
    if let Some(s) = target.pages[0].shape_mut(11) {
        s.text = ShapeText::plain("Order Service v2");
    }
    // 12: change fill color and stroke dash.
    if let Some(s) = target.pages[0].shape_mut(12) {
        s.style.fill = Some(Fill::Solid(Color::rgb(0x25, 0x63, 0xEB)));
        s.style.stroke = Some(Stroke {
            dash: DashPattern::Dash,
            ..Default::default()
        });
    }
    // 13: modify Cost, remove Legacy, add Owner.
    if let Some(s) = target.pages[0].shape_mut(13) {
        s.properties = vec![
            make_prop("Tier", "Gold", PropType::String),
            make_prop("Cost", "$350", PropType::Currency),
            make_prop("Owner", "Platform", PropType::String),
        ];
    }
    // 14: switch master 1 -> 2.
    if let Some(s) = target.pages[0].shape_mut(14) {
        s.master_id = Some(2);
    }
    // 15: remove shape 15.
    target.pages[0].shapes.retain(|s| s.id != 15);
    target.pages[0].top_level.retain(|&id| id != 15);
    // 20: rewire EndX from 11 -> 12.
    for c in &mut target.pages[0].connects {
        if c.from_sheet == 20 && c.from_part == FROM_PART_END {
            c.to_sheet = 12;
            c.to_part = TO_PART_CONNECTION_BASE + 3;
        }
    }
    // 16: newly added shape.
    let mut s_added = Shape::new_rect(16, 8.0, 1.0, 1.6, 0.8);
    s_added.text = ShapeText::plain("Audit Log");
    target.pages[0].add_shape(s_added);

    let diff = diff_diagrams(&base, &target);
    assert!(!diff.truncated);
    assert_eq!(diff.pages.len(), 1);
    assert_eq!(diff.pages[0].status, ChangeKind::Modified);
    assert_eq!(diff.pages[0].added, 1);
    assert_eq!(diff.pages[0].removed, 1);
    assert_eq!(diff.pages[0].modified, 6);

    let find = |id: u32| -> &ShapeDiff {
        diff.shape_diffs
            .iter()
            .find(|sd| sd.shape_id == id)
            .expect("shape diff present")
    };

    // Moved/resized
    let d10 = find(10);
    assert_eq!(d10.kind, ChangeKind::Modified);
    assert!(d10.details.iter().any(|d| matches!(
        d,
        ShapeChangeDetail::MovedResized { dx_in, dy_in, dw_in, dh_in }
            if (*dx_in - 0.5).abs() < 1e-6
                && (*dy_in - 1.0).abs() < 1e-6
                && (*dw_in - 0.4).abs() < 1e-6
                && (*dh_in - 0.2).abs() < 1e-6
    )));

    // TextChanged only (no spurious StyleChanged when plain text was set on default empty shape)
    let d11 = find(11);
    assert_eq!(
        d11.details,
        vec![ShapeChangeDetail::TextChanged {
            before: String::new(),
            after: "Order Service v2".into(),
        }]
    );

    // StyleChanged
    let d12 = find(12);
    assert!(d12.details.contains(&ShapeChangeDetail::StyleChanged));

    // DataChanged (deterministic sorted keys: Cost, Legacy, Owner)
    let d13 = find(13);
    assert_eq!(
        d13.details,
        vec![ShapeChangeDetail::DataChanged {
            keys: vec!["Cost".into(), "Legacy".into(), "Owner".into()],
        }]
    );

    // MasterChanged
    let d14 = find(14);
    assert!(d14.details.contains(&ShapeChangeDetail::MasterChanged));

    // ConnectorRewired
    let d20 = find(20);
    assert!(d20.details.contains(&ShapeChangeDetail::ConnectorRewired));

    // Added shape
    let d16 = find(16);
    assert_eq!(d16.kind, ChangeKind::Added);
    assert_eq!(d16.shape_name, "Audit Log");
    let bb16 = d16.bbox_in.expect("added bbox");
    for (got, want) in bb16.iter().zip([8.0, 1.0, 9.6, 1.8].iter()) {
        assert!((got - want).abs() < 1e-9, "got {got}, want {want}");
    }

    // Removed shape retains ghost bbox from `base`!
    let d15 = find(15);
    assert_eq!(d15.kind, ChangeKind::Removed);
    assert_eq!(d15.shape_name, "Deprecated Proxy");
    let bb15 = d15.bbox_in.expect("removed bbox");
    for (got, want) in bb15.iter().zip([7.0, 5.0, 8.8, 5.9].iter()) {
        assert!((got - want).abs() < 1e-9, "got {got}, want {want}");
    }

    // Highlights include removed ghost box on page 0.
    let highlights = page_diff_highlights(&diff, 0);
    assert_eq!(highlights.len(), 8);
    let ghost = highlights
        .iter()
        .find(|h| h.shape_id == 15)
        .expect("removed ghost highlight");
    assert_eq!(ghost.kind, ChangeKind::Removed);
    for (got, want) in ghost.bbox_in.iter().zip([7.0, 5.0, 8.8, 5.9].iter()) {
        assert!((got - want).abs() < 1e-9, "got {got}, want {want}");
    }
    assert!(ghost.label.contains("Removed"));
    assert!(ghost.label.contains("Deprecated Proxy"));

    // Markdown changelog is deterministic and includes all key sections.
    let md1 = diff_summary_markdown(&diff);
    let md2 = diff_summary_markdown(&diff);
    assert_eq!(md1, md2);
    assert!(md1.len() <= MAX_DIFF_MD_BYTES);
    assert!(md1.contains("# Diagram Diff Summary"));
    assert!(md1.contains("**[Added]** `Audit Log`"));
    assert!(md1.contains("**[Removed]** `Deprecated Proxy`"));
    assert!(md1.contains("connector rewired"));
    assert!(md1.contains("master changed"));
    assert!(md1.contains("Cost, Legacy, Owner"));
}

#[test]
fn diff_cross_id_name_matched_pages_and_guides_comments() {
    let mut base = Diagram::new();
    base.pages[0].id = 1;
    base.pages[0].name = "System Architecture".into();
    let mut s1 = Shape::new_rect(10, 1.0, 1.0, 2.0, 1.0);
    s1.text = ShapeText::plain("Edge");
    base.pages[0].add_shape(s1);
    base.pages[0].guides = vec![
        Guide { id: 1, axis: GuideAxis::Vertical, pos_in: 2.0 },
        Guide { id: 2, axis: GuideAxis::Horizontal, pos_in: 4.0 },
    ];
    base.comment_authors.push(CommentAuthor {
        id: 1,
        name: "Alice".into(),
        initials: "AL".into(),
    });
    base.comments.push(CommentEntry {
        id: 100,
        page_id: 1,
        shape_id: Some(10),
        author_id: 1,
        x_in: 1.0,
        y_in: 2.0,
        date_iso: "2026-01-01".into(),
        text: "Check TLS".into(),
        resolved: false,
    });
    // Second page in base that will be removed.
    let mut removed_pg = Page::new(2, "Legacy Flow");
    removed_pg.add_shape(Shape::new_rect(50, 2.0, 2.0, 1.0, 1.0));
    base.pages.push(removed_pg);

    // Re-imported target: PageId changed (1 -> 77) and casing changed ("system architecture"),
    // plus a newly added page "Security".
    let mut target = Diagram::new();
    target.pages[0].id = 77;
    target.pages[0].name = "system architecture".into();
    let mut t1 = Shape::new_rect(10, 1.0, 1.0, 2.0, 1.0);
    t1.text = ShapeText::plain("Edge Gateway");
    target.pages[0].add_shape(t1);
    // Guide 1 moved, guide 2 removed, guide 3 added => 3 guide changes.
    target.pages[0].guides = vec![
        Guide { id: 1, axis: GuideAxis::Vertical, pos_in: 3.5 },
        Guide { id: 3, axis: GuideAxis::Horizontal, pos_in: 6.0 },
    ];
    target.comment_authors = base.comment_authors.clone();
    // Comment 100 resolved + comment 101 added => 2 comment changes.
    target.comments = vec![
        CommentEntry {
            id: 100,
            page_id: 77,
            shape_id: Some(10),
            author_id: 1,
            x_in: 1.0,
            y_in: 2.0,
            date_iso: "2026-01-01".into(),
            text: "Check TLS".into(),
            resolved: true,
        },
        CommentEntry {
            id: 101,
            page_id: 77,
            shape_id: None,
            author_id: 1,
            x_in: 4.0,
            y_in: 4.0,
            date_iso: "2026-01-02".into(),
            text: "Looks good".into(),
            resolved: false,
        },
    ];
    let mut added_pg = Page::new(88, "Security");
    added_pg.add_shape(Shape::new_rect(60, 1.0, 1.0, 1.5, 0.8));
    target.pages.push(added_pg);

    let diff = diff_diagrams(&base, &target);
    assert_eq!(diff.pages.len(), 3);

    // Page 0 matched across PageId 1 -> 77 via case-insensitive name fallback!
    assert_eq!(diff.pages[0].page_idx, 0);
    assert_eq!(diff.pages[0].status, ChangeKind::Modified);
    assert_eq!(diff.pages[0].modified, 1);
    assert_eq!(diff.pages[0].added, 0);
    assert_eq!(diff.pages[0].removed, 0);
    assert_eq!(diff.pages[0].guides_changed, 3);
    assert_eq!(diff.pages[0].comments_changed, 2);

    // Page 1 is the newly added "Security" page.
    assert_eq!(diff.pages[1].page_idx, 1);
    assert_eq!(diff.pages[1].status, ChangeKind::Added);
    assert_eq!(diff.pages[1].added, 1);

    // Page 2 (synthetic index 2, never colliding with target page 0/1) is removed "Legacy Flow".
    assert_eq!(diff.pages[2].page_idx, 2);
    assert_eq!(diff.pages[2].status, ChangeKind::Removed);
    assert_eq!(diff.pages[2].removed, 1);

    // Highlights for target page 0 contain ONLY shape 10, not removed page's shape 50.
    let hl0 = page_diff_highlights(&diff, 0);
    assert_eq!(hl0.len(), 1);
    assert_eq!(hl0[0].shape_id, 10);
}

#[test]
fn diff_enforces_max_entries_and_max_markdown_bytes_and_non_finite_safety() {
    let base = Diagram::new();
    let mut target = Diagram::new();
    // Insert MAX_DIFF_ENTRIES + 50 shapes to verify strict cap.
    for i in 0..(MAX_DIFF_ENTRIES + 50) {
        let id = (i as u32) + 10;
        let mut s = Shape::new_rect(id, (i % 50) as f64 * 0.2, (i / 50) as f64 * 0.2, 0.15, 0.15);
        s.text = ShapeText::plain(format!("Node-{i}-{}", "X".repeat(120)));
        target.pages[0].add_shape(s);
    }
    // Also inject a hostile non-finite shape coordinate.
    let mut bad = Shape::new_rect(999_999, 1.0, 1.0, 1.0, 1.0);
    bad.xform.pin_x = f64::NAN;
    target.pages[0].add_shape(bad);

    let diff = diff_diagrams(&base, &target);
    assert!(diff.truncated);
    assert_eq!(diff.shape_diffs.len(), MAX_DIFF_ENTRIES);

    let md = diff_summary_markdown(&diff);
    assert!(md.len() <= MAX_DIFF_MD_BYTES);
    assert!(md.contains("MAX_DIFF_ENTRIES"));

    // Synthetic huge diff to verify MAX_DIFF_MD_BYTES truncation directly.
    let big_entry = ShapeDiff {
        page_idx: 0,
        page_name: "BigPage".into(),
        shape_id: 1,
        shape_name: "HugeShape".into(),
        kind: ChangeKind::Modified,
        details: vec![ShapeChangeDetail::TextChanged {
            before: "A".repeat(200),
            after: "B".repeat(200),
        }],
        bbox_in: Some([0.0, 0.0, 1.0, 1.0]),
    };
    let huge_diff = DiagramDiff {
        pages: vec![PageDiffSummary {
            page_idx: 0,
            page_name: "BigPage".into(),
            status: ChangeKind::Modified,
            added: 0,
            removed: 0,
            modified: 6_000,
            guides_changed: 0,
            comments_changed: 0,
        }],
        shape_diffs: vec![big_entry; 6_000],
        truncated: false,
    };
    let big_md = diff_summary_markdown(&huge_diff);
    assert!(big_md.len() <= MAX_DIFF_MD_BYTES);
    assert!(big_md.contains("truncated at 512 KiB limit"));

    // Verify non-finite bbox is skipped cleanly by page_diff_highlights.
    let nan_diff = DiagramDiff {
        pages: vec![],
        shape_diffs: vec![
            ShapeDiff {
                page_idx: 0,
                page_name: "P".into(),
                shape_id: 1,
                shape_name: "Bad".into(),
                kind: ChangeKind::Added,
                details: vec![],
                bbox_in: Some([f64::NAN, 0.0, 1.0, 1.0]),
            },
            ShapeDiff {
                page_idx: 0,
                page_name: "P".into(),
                shape_id: 2,
                shape_name: "Good".into(),
                kind: ChangeKind::Added,
                details: vec![],
                bbox_in: Some([1.0, 1.0, 2.0, 2.0]),
            },
        ],
        truncated: false,
    };
    let hl = page_diff_highlights(&nan_diff, 0);
    assert_eq!(hl.len(), 1);
    assert_eq!(hl[0].shape_id, 2);
}

// ── 2. Auto-Generated Legend Card ────────────────────────────────────────────

#[test]
fn legend_card_categorizes_styled_layered_datagraphic_undo_redo_draw_svg_roundtrip() {
    let mut doc = Diagram::new();
    let mut history: History<DiagramOp> = History::new();
    doc.pages[0].width_in = 11.0;
    doc.pages[0].height_in = 8.5;

    // Layers: Compute (visible), HiddenLayer (invisible).
    doc.pages[0].layers.push(Layer {
        id: 1,
        name: "Compute".into(),
        color: Some(0x2563EB),
        visible: true,
        ..Default::default()
    });
    doc.pages[0].layers.push(Layer {
        id: 2,
        name: "HiddenDraft".into(),
        color: None,
        visible: false,
        ..Default::default()
    });

    // Two shapes on named layer "Compute".
    let mut s1 = Shape::new_rect(10, 0.8, 5.5, 1.6, 0.8);
    s1.text = ShapeText::plain("Web-1");
    s1.layer_members = vec![1];
    s1.style.fill = Some(Fill::Solid(Color::rgb(0x25, 0x63, 0xEB)));
    doc.pages[0].add_shape(s1);

    let mut s2 = Shape::new_rect(11, 2.8, 5.5, 1.6, 0.8);
    s2.text = ShapeText::plain("Web-2");
    s2.layer_members = vec![1];
    s2.style.fill = Some(Fill::Solid(Color::rgb(0x25, 0x63, 0xEB)));
    doc.pages[0].add_shape(s2);

    // One DataGraphic ColorByValue shape (Env = Prod).
    let mut s3 = Shape::new_rect(12, 0.8, 3.8, 1.6, 0.8);
    s3.text = ShapeText::plain("Payments DB");
    s3.properties.push(make_prop("Env", "Prod", PropType::String));
    doc.pages[0].add_shape(s3);

    // One DataGraphic IconSet shape (Health = 95 => Check / OK).
    let mut s4 = Shape::new_rect(13, 2.8, 3.8, 1.6, 0.8);
    s4.text = ShapeText::plain("Search");
    s4.properties.push(make_prop("Health", "95", PropType::Number));
    doc.pages[0].add_shape(s4);

    // One plain styled shape (amber fill, no layer, no data graphic).
    let mut s5 = Shape::new_rect(14, 0.8, 2.2, 1.6, 0.8);
    s5.text = ShapeText::plain("Queue");
    s5.style.fill = Some(Fill::Solid(Color::rgb(0xD9, 0x77, 0x06)));
    doc.pages[0].add_shape(s5);

    // Exclusions that MUST NOT appear in the legend:
    // - Hidden layer shape
    let mut s_hidden = Shape::new_rect(15, 5.0, 5.5, 1.2, 0.6);
    s_hidden.layer_members = vec![2];
    s_hidden.style.fill = Some(Fill::Solid(Color::rgb(0x7C, 0x3A, 0xED)));
    doc.pages[0].add_shape(s_hidden);

    // - 1D connector
    let conn = Shape::new_connector(16, 2.4, 5.9, 2.8, 5.9);
    doc.pages[0].add_shape(conn);
    glue_connector(&mut doc.pages[0], 16, 10, 11);

    doc.next_id = 30;

    // Attach DataGraphics via atomic ops.
    let cbv_ops = attach_color_by_value_ops(
        &doc,
        0,
        12,
        "Env",
        vec![
            ("Prod".into(), Color::rgb(0xDC, 0x26, 0x26)),
            ("Dev".into(), Color::rgb(0x16, 0xA3, 0x4A)),
        ],
    )
    .expect("attach color_by_value");
    history.run(&mut doc, "Attach CBV", cbv_ops);

    let icon_ops = attach_icon_set_ops(&doc, 0, 13, "Health", vec![50.0, 80.0])
        .expect("attach icon_set");
    history.run(&mut doc, "Attach IconSet", icon_ops);

    // Add container, callout, and dimension line (all must be excluded from legend!).
    let mut cont = Shape::new_rect(25, 0.5, 5.2, 4.2, 1.4);
    cont.text = ShapeText::plain("Web Tier");
    cont.structure.kind = StructureKind::Container {
        margin_in: 0.25,
        lock_membership: false,
    };
    doc.pages[0].add_shape(cont);
    add_member_to_container(&mut doc.pages[0], 25, 10);
    add_member_to_container(&mut doc.pages[0], 25, 11);

    let mut callout = Shape::new_rect(26, 4.8, 4.0, 1.2, 0.5);
    callout.text = ShapeText::plain("Primary DB");
    callout.structure.kind = StructureKind::Callout { target: Some(12) };
    doc.pages[0].add_shape(callout);
    attach_callout(&mut doc.pages[0], 26, 12);

    let (_, dim_ops) = create_dimension_line_ops(
        &doc,
        0,
        (0.8, 2.2),
        (2.4, 2.2),
        -0.4,
        DimensionKind::Horizontal,
        DimensionUnit::Inches,
    )
    .expect("dimension");
    history.run(&mut doc, "Dim", dim_ops);

    let before_legend = doc.clone();

    // Generate Legend Card as a single atomic undoable transaction.
    let legend_ops = generate_legend_ops(&doc, 0, "Architecture Legend").expect("legend ops");
    assert!(legend_ops.len() >= 5);
    history.run(&mut doc, "Generate Legend", legend_ops);

    // Find the generated legend group tagged `User.AtriumLegend = "1"`.
    let legend_group = doc.pages[0]
        .shapes
        .iter()
        .find(|s| {
            s.kind == ShapeKind::Group
                && s.cells
                    .get(CELL_LEGEND_TAG)
                    .and_then(|c| c.val.as_str())
                    == Some("1")
        })
        .expect("legend group present");
    let legend_id = legend_group.id;

    // Must be placed strictly inside page bounds with finite coords.
    let bb = shape_page_aabb(&doc.pages[0], legend_id).expect("legend bbox");
    assert!(bb[0] >= 0.0 && bb[1] >= 0.0);
    assert!(bb[2] <= doc.pages[0].width_in + 1e-6);
    assert!(bb[3] <= doc.pages[0].height_in + 1e-6);
    // Must not overlap the content shapes on the left half of the page.
    let s1_bb = shape_page_aabb(&doc.pages[0], 10).expect("s1 bbox");
    let overlap_x = (bb[2].min(s1_bb[2]) - bb[0].max(s1_bb[0])).max(0.0);
    let overlap_y = (bb[3].min(s1_bb[3]) - bb[1].max(s1_bb[1])).max(0.0);
    assert_eq!(overlap_x * overlap_y, 0.0, "legend should pick free margin space");

    // Inspect legend texts: title + 4 categories (Compute (2), Env: Prod (1), Health: OK (1), Amber ... (1)).
    let texts = collect_group_texts(&doc.pages[0], legend_id);
    assert!(texts.iter().any(|t| t == "Architecture Legend"));
    assert!(texts.iter().any(|t| t == "Compute (2)"));
    assert!(texts.iter().any(|t| t == "Env: Prod (1)"));
    assert!(texts.iter().any(|t| t == "Health: OK (1)"));
    assert!(texts.iter().any(|t| t.contains("D97706") && t.contains("(1)")));
    // Hidden draft layer must NOT appear.
    assert!(!texts.iter().any(|t| t.contains("HiddenDraft")));
    // Exactly 1 panel + 1 header + 4 * 2 (swatch + label) = 10 children.
    assert_eq!(legend_group.children.len(), 10);

    // Generating a second legend ignores the existing `User.AtriumLegend = "1"` card!
    let second_ops = generate_legend_ops(&doc, 0, "Second Legend").expect("second legend");
    let mut doc2 = doc.clone();
    let mut h2: History<DiagramOp> = History::new();
    h2.run(&mut doc2, "Second", second_ops);
    let second_group = doc2.pages[0]
        .shapes
        .iter()
        .find(|s| s.kind == ShapeKind::Group && s.name == "Second Legend")
        .expect("second legend group");
    assert_eq!(second_group.children.len(), 10);

    // Draw items (both screen & print/PDF paths) + SVG export.
    let fonts = FixedFonts;
    let items_screen = draw_page(&doc, 0, &fonts, &DrawOptions::default());
    let items_print = draw_page(
        &doc,
        0,
        &fonts,
        &DrawOptions {
            for_print: true,
            ..DrawOptions::default()
        },
    );
    assert!(items_screen.iter().any(|it| matches!(
        it,
        DrawItem::Text { plain_text, .. } if plain_text == "Architecture Legend"
    )));
    assert!(items_print.iter().any(|it| matches!(
        it,
        DrawItem::Text { plain_text, .. } if plain_text == "Compute (2)"
    )));
    let svg = write_page_svg(&doc, 0, &fonts, &DrawOptions::default());
    assert!(svg.contains("Architecture Legend"));
    assert!(svg.contains("Env: Prod (1)"));

    // `.odiagram` native round-trip preserves the legend group & tag identically.
    let bytes = write_diagram(&doc, None).expect("write .odiagram");
    let rt = read_diagram(&bytes).expect("read .odiagram");
    assert_eq!(rt.pages[0].shape(legend_id), doc.pages[0].shape(legend_id));

    // Single undo restores the exact pre-legend document; redo restores the legend.
    assert!(history.undo(&mut doc).is_some());
    assert_eq!(doc, before_legend);
    assert!(history.redo(&mut doc).is_some());
    assert!(doc.pages[0].shape(legend_id).is_some());

    // Integrity validator finds zero out-of-bounds issues for the legend group.
    let issues = validate_page(&doc, 0, RuleSet::Integrity);
    assert!(
        !issues
            .iter()
            .any(|i| i.rule_id == "INTEG_OUT_OF_BOUNDS" && i.shape_id == Some(legend_id)),
        "legend card must stay within page bounds"
    );
}

#[test]
fn legend_enforces_max_items_and_rejects_invalid_inputs() {
    let mut doc = Diagram::new();
    // Add 40 distinctly colored shapes (more than MAX_LEGEND_ITEMS = 32).
    for i in 0..40u32 {
        let mut s = Shape::new_rect(10 + i, 0.5, 0.5, 0.4, 0.3);
        let r = ((i * 37) % 250) as u8;
        let g = ((i * 73) % 250) as u8;
        let b = ((i * 113) % 250) as u8;
        s.style.fill = Some(Fill::Solid(Color::rgb(r, g, b)));
        doc.pages[0].add_shape(s);
    }
    let ops = generate_legend_ops(&doc, 0, "Capped").expect("capped legend");
    let mut h: History<DiagramOp> = History::new();
    h.run(&mut doc, "Capped", ops);
    let lg = doc.pages[0]
        .shapes
        .iter()
        .find(|s| s.kind == ShapeKind::Group && s.cells.contains_key(CELL_LEGEND_TAG))
        .expect("legend group");
    // 1 panel + 1 header + MAX_LEGEND_ITEMS * 2 children.
    assert_eq!(lg.children.len(), 2 + MAX_LEGEND_ITEMS * 2);

    // Invalid inputs rejected cleanly.
    let empty = Diagram::new();
    assert!(generate_legend_ops(&empty, 0, "Legend").is_err());
    assert!(generate_legend_ops(&doc, 9, "Legend").is_err());
    assert!(generate_legend_ops(&doc, 0, &"A".repeat(MAX_NAME_BYTES + 1)).is_err());
}

// ── 3. Auto-Generated Bill-of-Materials (BOM) Summary Table ──────────────────

#[test]
fn bom_table_aggregates_components_totals_cost_undo_redo_svg_and_roundtrip() {
    let mut doc = Diagram::new();
    let mut history: History<DiagramOp> = History::new();
    doc.pages[0].width_in = 14.0;
    doc.pages[0].height_in = 10.0;

    // Master for shapes without explicit text labels.
    doc.masters.push(Master {
        id: 1,
        name: "Load Balancer".into(),
        prompt: String::new(),
        unique_id: "{LB}".into(),
        master_type: MasterType::Normal,
        shapes: vec![Shape::new_rect(1, 0.0, 0.0, 1.2, 0.7)],
        root_shapes: vec![1],
        icon_png: None,
    });

    // 3x "App Server" ($120.50 each => $361.50).
    for i in 0..3u32 {
        let mut s = Shape::new_rect(10 + i, 0.5 + (i as f64) * 1.6, 7.5, 1.3, 0.7);
        s.text = ShapeText::plain("App Server");
        s.properties = vec![
            make_prop("Tier", "Compute", PropType::String),
            make_prop("Owner", "Core", PropType::String),
            make_prop("Status", "Active", PropType::String),
            make_prop("Cost", "$120.50", PropType::Currency),
        ];
        doc.pages[0].add_shape(s);
    }

    // 2x "Primary DB" ($450 each => $900.00).
    for i in 0..2u32 {
        let mut s = Shape::new_rect(20 + i, 0.5 + (i as f64) * 1.6, 5.8, 1.3, 0.7);
        s.text = ShapeText::plain("Primary DB");
        s.properties = vec![
            make_prop("Tier", "Data", PropType::String),
            make_prop("Owner", "DBA", PropType::String),
            make_prop("Status", "Active", PropType::String),
            make_prop("Cost", "$450", PropType::Currency),
        ];
        doc.pages[0].add_shape(s);
    }

    // 1x unlabeled shape backed by Master "Load Balancer" ($88.50).
    let mut lb = Shape::new_rect(30, 0.5, 4.2, 1.3, 0.7);
    lb.master_id = Some(1);
    lb.properties = vec![
        make_prop("Tier", "Edge", PropType::String),
        make_prop("Owner", "NetOps", PropType::String),
        make_prop("Status", "Standby", PropType::String),
        make_prop("Cost", "$88.50", PropType::Currency),
    ];
    doc.pages[0].add_shape(lb);

    // Exclusions: connector, container, legend card (must NOT be counted in BOM!).
    let conn = Shape::new_connector(40, 1.8, 7.85, 2.1, 7.85);
    doc.pages[0].add_shape(conn);
    glue_connector(&mut doc.pages[0], 40, 10, 11);
    doc.next_id = 50;

    let mut cont = Shape::new_rect(45, 0.2, 7.2, 5.2, 1.3);
    cont.text = ShapeText::plain("Compute Cluster");
    cont.structure.kind = StructureKind::Container {
        margin_in: 0.25,
        lock_membership: false,
    };
    doc.pages[0].add_shape(cont);
    add_member_to_container(&mut doc.pages[0], 45, 10);
    add_member_to_container(&mut doc.pages[0], 45, 11);
    add_member_to_container(&mut doc.pages[0], 45, 12);

    let leg_ops = generate_legend_ops(&doc, 0, "Legend").expect("legend");
    history.run(&mut doc, "Legend", leg_ops);

    let before_bom = doc.clone();

    // Generate BOM Summary Table as a single atomic undoable transaction.
    let bom_ops = generate_bom_table_ops(&doc, 0, "Infrastructure BOM").expect("bom ops");
    history.run(&mut doc, "Generate BOM", bom_ops);

    let bom_group = doc.pages[0]
        .shapes
        .iter()
        .find(|s| {
            s.kind == ShapeKind::Group
                && s.cells
                    .get(CELL_BOM_TAG)
                    .and_then(|c| c.val.as_str())
                    == Some("1")
        })
        .expect("BOM group present");
    let bom_id = bom_group.id;

    // Placed strictly within page bounds with finite coords.
    let bb = shape_page_aabb(&doc.pages[0], bom_id).expect("bom bbox");
    assert!(bb[0] >= 0.0 && bb[1] >= 0.0);
    assert!(bb[2] <= doc.pages[0].width_in + 1e-6);
    assert!(bb[3] <= doc.pages[0].height_in + 1e-6);

    // Check aggregated rows, header, alternating tint, and numeric totals:
    // Total Qty = 3 + 2 + 1 = 6; Total Cost = $361.50 + $900.00 + $88.50 = $1350.00!
    let texts = collect_group_texts(&doc.pages[0], bom_id);
    assert!(texts.iter().any(|t| t == "Infrastructure BOM"));
    assert!(texts.iter().any(|t| t == "Component"));
    assert!(texts.iter().any(|t| t == "Qty"));
    assert!(texts.iter().any(|t| t == "Tier"));
    assert!(texts.iter().any(|t| t == "Owner"));
    assert!(texts.iter().any(|t| t == "Status"));
    assert!(texts.iter().any(|t| t == "Cost"));
    assert!(texts.iter().any(|t| t == "App Server"));
    assert!(texts.iter().any(|t| t == "Primary DB"));
    assert!(texts.iter().any(|t| t == "Load Balancer"));
    assert!(texts.iter().any(|t| t == "$361.50"));
    assert!(texts.iter().any(|t| t == "$900.00"));
    assert!(texts.iter().any(|t| t == "$88.50"));
    assert!(texts.iter().any(|t| t == "Total"));
    assert!(texts.iter().any(|t| t == "6"));
    assert!(texts.iter().any(|t| t == "$1350.00"));

    // Verify alternating row tints on data rows 1 and 2.
    let row1_cell = bom_group
        .children
        .iter()
        .filter_map(|&cid| doc.pages[0].shape(cid))
        .find(|s| s.name == "BOM.Row.1.Component")
        .expect("row 1");
    let row2_cell = bom_group
        .children
        .iter()
        .filter_map(|&cid| doc.pages[0].shape(cid))
        .find(|s| s.name == "BOM.Row.2.Component")
        .expect("row 2");
    assert_ne!(
        row1_cell.style.fill, row2_cell.style.fill,
        "adjacent BOM data rows should use alternating tints"
    );

    // Re-running BOM generation ignores the existing `User.AtriumBom = "1"` group!
    let bom_ops2 = generate_bom_table_ops(&doc, 0, "BOM v2").expect("second bom");
    let mut doc2 = doc.clone();
    let mut h2: History<DiagramOp> = History::new();
    h2.run(&mut doc2, "BOM v2", bom_ops2);
    let bom2 = doc2.pages[0]
        .shapes
        .iter()
        .find(|s| s.kind == ShapeKind::Group && s.name == "BOM v2")
        .expect("bom2");
    assert_eq!(bom2.children.len(), bom_group.children.len());

    // Render display list & SVG, then `.odiagram` round-trip.
    let fonts = FixedFonts;
    let items = draw_page(
        &doc,
        0,
        &fonts,
        &DrawOptions {
            for_print: true,
            ..DrawOptions::default()
        },
    );
    assert!(items.iter().any(|it| matches!(
        it,
        DrawItem::Text { plain_text, .. } if plain_text == "$1350.00"
    )));
    let svg = write_page_svg(&doc, 0, &fonts, &DrawOptions::default());
    assert!(svg.contains("Infrastructure BOM"));
    assert!(svg.contains("$1350.00"));

    let bytes = write_diagram(&doc, None).expect("write .odiagram");
    let rt = read_diagram(&bytes).expect("read .odiagram");
    assert_eq!(rt.pages[0].shape(bom_id), doc.pages[0].shape(bom_id));

    // Single atomic undo restores exact prior document; redo restores BOM table.
    assert!(history.undo(&mut doc).is_some());
    assert_eq!(doc, before_bom);
    assert!(history.redo(&mut doc).is_some());
    assert!(doc.pages[0].shape(bom_id).is_some());
}

#[test]
fn bom_enforces_max_rows_and_rejects_invalid_inputs() {
    let mut doc = Diagram::new();
    doc.pages[0].width_in = 11.0;
    doc.pages[0].height_in = 8.5;
    for i in 0..(MAX_BOM_ROWS + 16) {
        let mut s = Shape::new_rect(10 + i as u32, 0.5, 0.5, 0.6, 0.4);
        s.text = ShapeText::plain(format!("Component-{i:03}"));
        s.properties.push(make_prop("Cost", "10", PropType::Number));
        doc.pages[0].add_shape(s);
    }
    let ops = generate_bom_table_ops(&doc, 0, "Large BOM").expect("large bom");
    let mut h: History<DiagramOp> = History::new();
    h.run(&mut doc, "Large BOM", ops);

    let bom = doc.pages[0]
        .shapes
        .iter()
        .find(|s| s.kind == ShapeKind::Group && s.cells.contains_key(CELL_BOM_TAG))
        .expect("bom group");
    // 1 title + (1 header + MAX_BOM_ROWS data + 1 footer) * 3 cols (Component, Qty, Cost).
    assert_eq!(bom.children.len(), 1 + (MAX_BOM_ROWS + 2) * 3);
    let texts = collect_group_texts(&doc.pages[0], bom.id);
    assert!(texts.iter().any(|t| t == "Total (top 64)"));
    assert!(texts.iter().any(|t| t == "640"));

    // Strictly within page bounds even with 64 rows!
    let bb = shape_page_aabb(&doc.pages[0], bom.id).expect("large bom bbox");
    assert!(bb[0] >= 0.0 && bb[1] >= 0.0);
    assert!(bb[2] <= doc.pages[0].width_in + 1e-6);
    assert!(bb[3] <= doc.pages[0].height_in + 1e-6);

    // Invalid inputs rejected cleanly.
    let mut bad_page = Diagram::new();
    bad_page.pages[0].width_in = f64::NAN;
    bad_page.pages[0].add_shape(Shape::new_rect(1, 0.0, 0.0, 1.0, 1.0));
    assert!(generate_bom_table_ops(&bad_page, 0, "BOM").is_err());

    let empty = Diagram::new();
    assert!(generate_bom_table_ops(&empty, 0, "BOM").is_err());
    assert!(generate_bom_table_ops(&doc, 4, "BOM").is_err());
    assert!(generate_bom_table_ops(&doc, 0, &"B".repeat(MAX_NAME_BYTES + 1)).is_err());
}

#[test]
fn verifier_w10_regressions_dg_fallthrough_double_sign_and_saturating_md_totals() {
    // 1. Missing property on first DataGraphic rule must NOT skip a matching second rule.
    let mut doc = Diagram::new();
    let mut history: History<DiagramOp> = History::new();
    let mut s = Shape::new_rect(10, 1.0, 1.0, 1.5, 0.8);
    s.text = ShapeText::plain("Worker");
    s.properties.push(make_prop("Health", "95", PropType::Number));
    doc.pages[0].add_shape(s);
    doc.next_id = 20;

    let r1 = attach_color_by_value_ops(
        &doc,
        0,
        10,
        "MissingProp",
        vec![("Prod".into(), Color::rgb(0xDC, 0x26, 0x26))],
    )
    .expect("rule 1");
    history.run(&mut doc, "R1", r1);
    let r2 = attach_icon_set_ops(&doc, 0, 10, "Health", vec![50.0, 80.0]).expect("rule 2");
    history.run(&mut doc, "R2", r2);

    let leg_ops = generate_legend_ops(&doc, 0, "Fallback Legend").expect("legend");
    history.run(&mut doc, "Legend", leg_ops);
    let lg = doc.pages[0]
        .shapes
        .iter()
        .find(|sh| sh.kind == ShapeKind::Group && sh.cells.contains_key(CELL_LEGEND_TAG))
        .expect("legend group");
    let leg_texts = collect_group_texts(&doc.pages[0], lg.id);
    assert!(
        leg_texts.iter().any(|t| t == "Health: OK (1)"),
        "second matching DataGraphic rule must be picked even if first rule's prop is missing; got {leg_texts:?}"
    );

    // 2. Double-signed inputs like "--5" / "+-5" / "-$ -5" must not parse as numeric totals in BOM.
    let mut bom_doc = Diagram::new();
    let mut bh: History<DiagramOp> = History::new();
    for (i, val) in ["--5", "+-5", "-$ -5"].iter().enumerate() {
        let mut sh = Shape::new_rect(10 + i as u32, 1.0 + i as f64, 1.0, 0.8, 0.5);
        sh.text = ShapeText::plain("Node");
        sh.properties
            .push(make_prop("Code", val, PropType::String));
        bom_doc.pages[0].add_shape(sh);
    }
    let bom_ops = generate_bom_table_ops(&bom_doc, 0, "Sign BOM").expect("bom");
    bh.run(&mut bom_doc, "BOM", bom_ops);
    let bg = bom_doc.pages[0]
        .shapes
        .iter()
        .find(|sh| sh.kind == ShapeKind::Group && sh.cells.contains_key(CELL_BOM_TAG))
        .expect("bom group");
    let bom_texts = collect_group_texts(&bom_doc.pages[0], bg.id);
    assert!(
        bom_texts.iter().any(|t| t == "+-5, -$ -5 (+1)"),
        "double-signed values must remain non-numeric text, not parsed to +5; got {bom_texts:?}"
    );
    // Total footer cell for the non-numeric "Code" column must be empty (no numeric grand total).
    let total_col = bg
        .children
        .iter()
        .filter_map(|&cid| bom_doc.pages[0].shape(cid))
        .find(|sh| sh.name == "BOM.Total.Col.1")
        .expect("total col 1");
    assert!(total_col.text.plain_string().is_empty());

    // 3. Caller-crafted DiagramDiff with usize::MAX totals must saturate without overflow.
    let crafted = DiagramDiff {
        pages: vec![
            PageDiffSummary {
                page_idx: 0,
                page_name: "P1".into(),
                status: ChangeKind::Modified,
                added: usize::MAX,
                removed: usize::MAX,
                modified: usize::MAX,
                guides_changed: usize::MAX,
                comments_changed: usize::MAX,
            },
            PageDiffSummary {
                page_idx: 1,
                page_name: "P2".into(),
                status: ChangeKind::Modified,
                added: 10,
                removed: 10,
                modified: 10,
                guides_changed: 10,
                comments_changed: 10,
            },
        ],
        shape_diffs: vec![],
        truncated: false,
    };
    let md = diff_summary_markdown(&crafted);
    assert!(md.contains(&usize::MAX.to_string()));
}
