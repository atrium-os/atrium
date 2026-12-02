//! Wave 8 integration tests for `officina-diagram`:
//! - Visio Diagram Validation Engine (`validate.rs`) + atomic undoable auto-fix
//! - Safe Hyperlink Resolver & undoable ops (`hyperlinks.rs`)
//! - PlantUML Diagrams-as-Code exporter (`code_export::export_plantuml`)

use std::time::Instant;

use officina_core::history::{History, Op};
use officina_diagram::code_export::{export_plantuml, MAX_CODE_EXPORT_BYTES};
use officina_diagram::comments::{add_comment_ops, toggle_comment_resolved_ops};
use officina_diagram::dimension::{create_dimension_line_ops, DimensionKind, DimensionUnit};
use officina_diagram::hyperlinks::{
    clear_shape_hyperlink_ops, is_safe_external_url, resolve_hyperlink, set_shape_hyperlink_ops,
    HyperlinkTarget, MAX_HYPERLINK_BYTES,
};
use officina_diagram::model::{
    Cell, CellVal, Color, Connect, DashPattern, Diagram, Fill, GeomRow, GeomSection, Hyperlink,
    Page, Shape, ShapeKind, ShapeText, Stroke, StructureKind, FROM_PART_BEGIN, FROM_PART_END,
    TO_PART_WHOLE_SHAPE,
};
use officina_diagram::ops::DiagramOp;
use officina_diagram::units::Unit;
use officina_diagram::validate::{
    fix_out_of_bounds_ops, validate_diagram, validate_page, RuleSet, Severity,
    MAX_VALIDATION_ISSUES,
};

fn apply_tx(doc: &mut Diagram, history: &mut History<DiagramOp>, label: &str, ops: Vec<DiagramOp>) {
    let mut inv = Vec::with_capacity(ops.len());
    for op in ops {
        inv.push(op.apply(doc));
    }
    inv.reverse();
    if !inv.is_empty() {
        history.record_applied(label, inv);
    }
}

fn make_diamond(id: u32, x: f64, y: f64, w: f64, h: f64, label: &str) -> Shape {
    let mut s = Shape::new_rect(id, x, y, w, h);
    s.name = format!("Decision.{id}");
    s.geoms = vec![GeomSection {
        ix: 0,
        rows: vec![
            GeomRow::RelMoveTo { x: 0.5, y: 0.0 },
            GeomRow::RelLineTo { x: 1.0, y: 0.5 },
            GeomRow::RelLineTo { x: 0.5, y: 1.0 },
            GeomRow::RelLineTo { x: 0.0, y: 0.5 },
            GeomRow::RelLineTo { x: 0.5, y: 0.0 },
        ],
        ..Default::default()
    }];
    s.text = ShapeText::plain(label);
    s
}

fn glue_connector(page: &mut Page, conn_id: u32, src: Option<u32>, dst: Option<u32>) {
    if let Some(s) = src {
        page.connects.push(Connect {
            from_sheet: conn_id,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: s,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
    }
    if let Some(d) = dst {
        page.connects.push(Connect {
            from_sheet: conn_id,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: d,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
    }
}

#[test]
fn validation_flowchart_rules_cover_unconnected_orphan_decision_and_self_loop() {
    let mut doc = Diagram::new();
    doc.pages[0].width_in = 11.0;
    doc.pages[0].height_in = 8.5;

    // 1. Connected start shape.
    let mut start = Shape::new_rect(1, 0.5, 4.0, 1.5, 0.8);
    start.text = ShapeText::plain("Start");
    doc.pages[0].add_shape(start);

    // 2. Decision with only 1 outgoing connector (fails FLOW_DECISION_OUTDEGREE).
    let dec1 = make_diamond(2, 3.0, 4.0, 1.5, 1.0, "Valid?");
    doc.pages[0].add_shape(dec1);

    // 3. Decision with 2 outgoing connectors, one unlabeled (fails FLOW_DECISION_OUTDEGREE).
    let dec2 = make_diamond(3, 6.0, 4.0, 1.5, 1.0, "Retry?");
    doc.pages[0].add_shape(dec2);

    // 4. Target shape.
    let mut end = Shape::new_rect(4, 8.5, 4.0, 1.5, 0.8);
    end.text = ShapeText::plain("Done");
    doc.pages[0].add_shape(end);

    // 5. Orphan 2D foreground shape (fails FLOW_ORPHAN_SHAPE).
    let mut orphan = Shape::new_rect(5, 0.5, 1.0, 1.5, 0.8);
    orphan.text = ShapeText::plain("Isolated");
    doc.pages[0].add_shape(orphan);

    // 6. Exempt shapes: container, swimlane, callout, foreign image, title block, dimension line.
    let mut container = Shape::new_rect(6, 0.2, 0.2, 2.5, 2.0);
    container.structure.kind = StructureKind::Container {
        margin_in: 0.2,
        lock_membership: false,
    };
    doc.pages[0].add_shape(container);

    let mut lane = Shape::new_rect(7, 3.0, 0.2, 2.5, 2.0);
    lane.structure.kind = StructureKind::Swimlane {
        horizontal: true,
        header_in: 0.4,
    };
    doc.pages[0].add_shape(lane);

    let mut callout = Shape::new_rect(8, 6.0, 0.5, 1.5, 0.7);
    callout.structure.kind = StructureKind::Callout { target: Some(1) };
    doc.pages[0].add_shape(callout);

    let mut img = Shape::new_rect(9, 8.0, 0.5, 1.0, 1.0);
    img.kind = ShapeKind::Foreign { media: Some(1) };
    doc.pages[0].add_shape(img);

    let mut title_blk = Shape::new_rect(10, 0.1, 7.5, 4.0, 0.8);
    title_blk.name = "Title Block".into();
    doc.pages[0].add_shape(title_blk);

    let (_dim_id, dim_ops) = create_dimension_line_ops(
        &doc,
        0,
        (0.5, 6.0),
        (2.5, 6.0),
        0.3,
        DimensionKind::Horizontal,
        DimensionUnit::Inches,
    )
    .unwrap();
    for op in dim_ops {
        let _ = op.apply(&mut doc);
    }

    // Connectors:
    // c20: Start(1) -> Dec1(2)
    doc.pages[0].add_shape(Shape::new_connector(20, 2.0, 4.4, 3.0, 4.5));
    glue_connector(&mut doc.pages[0], 20, Some(1), Some(2));

    // c21: Dec1(2) -> Dec2(3) labeled "Yes" (only 1 outgoing from Dec1)
    let mut c21 = Shape::new_connector(21, 4.5, 4.5, 6.0, 4.5);
    c21.text = ShapeText::plain("Yes");
    doc.pages[0].add_shape(c21);
    glue_connector(&mut doc.pages[0], 21, Some(2), Some(3));

    // c22: Dec2(3) -> End(4) labeled "Yes"
    let mut c22 = Shape::new_connector(22, 7.5, 4.5, 8.5, 4.4);
    c22.text = ShapeText::plain("Yes");
    doc.pages[0].add_shape(c22);
    glue_connector(&mut doc.pages[0], 22, Some(3), Some(4));

    // c23: Dec2(3) -> Start(1) UNLABELED!
    doc.pages[0].add_shape(Shape::new_connector(23, 6.75, 5.0, 1.25, 4.8));
    glue_connector(&mut doc.pages[0], 23, Some(3), Some(1));

    // c24: Unconnected connector (End unglued).
    doc.pages[0].add_shape(Shape::new_connector(24, 1.0, 3.0, 2.0, 3.0));
    glue_connector(&mut doc.pages[0], 24, Some(1), None);

    // c25: Self-loop on End(4).
    doc.pages[0].add_shape(Shape::new_connector(25, 9.0, 4.8, 9.5, 4.8));
    glue_connector(&mut doc.pages[0], 25, Some(4), Some(4));

    let issues = validate_page(&doc, 0, RuleSet::Flowchart);

    assert!(issues
        .iter()
        .any(|i| i.rule_id == "FLOW_UNCONNECTED_CONNECTOR" && i.shape_id == Some(24)));
    assert!(issues
        .iter()
        .any(|i| i.rule_id == "FLOW_SELF_LOOP" && i.shape_id == Some(25)));
    assert!(issues
        .iter()
        .any(|i| i.rule_id == "FLOW_ORPHAN_SHAPE" && i.shape_id == Some(5)));
    // Exempt shapes must NEVER be flagged as orphans.
    for exempt_id in [6, 7, 8, 9, 10] {
        assert!(
            !issues
                .iter()
                .any(|i| i.rule_id == "FLOW_ORPHAN_SHAPE" && i.shape_id == Some(exempt_id)),
            "exempt shape {exempt_id} must not be flagged as orphan"
        );
    }
    assert!(issues
        .iter()
        .any(|i| i.rule_id == "FLOW_DECISION_OUTDEGREE" && i.shape_id == Some(2)));
    assert!(issues
        .iter()
        .any(|i| i.rule_id == "FLOW_DECISION_OUTDEGREE" && i.shape_id == Some(3)));

    // Fix Dec2's unlabeled branch and add a labeled "No" branch to Dec1 -> both become clean!
    doc.pages[0].shape_mut(23).unwrap().text = ShapeText::plain("No");
    let mut c26 = Shape::new_connector(26, 3.75, 4.0, 8.5, 4.2);
    c26.text = ShapeText::plain("No");
    doc.pages[0].add_shape(c26);
    glue_connector(&mut doc.pages[0], 26, Some(2), Some(4));

    let after = validate_page(&doc, 0, RuleSet::Flowchart);
    assert!(!after.iter().any(|i| i.rule_id == "FLOW_DECISION_OUTDEGREE"));
}

#[test]
fn validation_integrity_review_and_atomic_out_of_bounds_autofix() {
    let mut doc = Diagram::new();
    doc.pages[0].width_in = 10.0;
    doc.pages[0].height_in = 8.0;

    // Blank label 2D shape.
    let blank = Shape::new_rect(1, 1.0, 1.0, 2.0, 1.0);
    doc.pages[0].add_shape(blank);

    // Sibling shape overlapping shape 1 by 80% (> 60%).
    let mut overlap = Shape::new_rect(2, 1.2, 1.0, 2.0, 1.0);
    overlap.text = ShapeText::plain("Overlaps");
    doc.pages[0].add_shape(overlap);

    // Completely out-of-page-bounds shape.
    let mut oob = Shape::new_rect(3, 15.0, -4.0, 2.0, 1.0);
    oob.text = ShapeText::plain("Off Page");
    let orig_xform = oob.xform;
    doc.pages[0].add_shape(oob);

    // Shape with ShapeSheet formula error cell.
    let mut bad_cell_shape = Shape::new_rect(4, 6.0, 4.0, 1.5, 1.0);
    bad_cell_shape.text = ShapeText::plain("FormulaErr");
    bad_cell_shape.cells.insert(
        "User.Broken".into(),
        Cell {
            val: CellVal::Str("#DIV/0!".into()),
            unit: Unit::Num,
            formula: Some("1/0".into()),
            del: false,
            err: Some("#DIV/0!".into()),
        },
    );
    doc.pages[0].add_shape(bad_cell_shape);

    // Unresolved review comment + resolved review comment.
    let (cid1, add1) = add_comment_ops(
        &doc,
        doc.pages[0].id,
        Some(1),
        "Alice",
        "AL",
        1.5,
        1.5,
        "2026-12-02T10:00:00Z",
        "Please label this box",
    )
    .unwrap();
    for op in add1 {
        let _ = op.apply(&mut doc);
    }
    let (cid2, add2) = add_comment_ops(
        &doc,
        doc.pages[0].id,
        None,
        "Bob",
        "BO",
        5.0,
        5.0,
        "2026-12-02T10:05:00Z",
        "Already addressed",
    )
    .unwrap();
    for op in add2 {
        let _ = op.apply(&mut doc);
    }
    let res_ops = toggle_comment_resolved_ops(&doc, cid2).unwrap();
    for op in res_ops {
        let _ = op.apply(&mut doc);
    }

    // Check RuleSet::Integrity.
    let integrity = validate_page(&doc, 0, RuleSet::Integrity);
    assert!(integrity.iter().any(|i| {
        i.rule_id == "SHAPE_OUT_OF_PAGE_BOUNDS"
            && i.shape_id == Some(3)
            && i.can_autofix
            && i.severity == Severity::Warning
    }));
    assert!(integrity
        .iter()
        .any(|i| i.rule_id == "SHAPE_OVERLAP" && i.shape_id == Some(1)));
    assert!(integrity.iter().any(|i| {
        i.rule_id == "SHAPESHEET_FORMULA_ERROR"
            && i.shape_id == Some(4)
            && i.severity == Severity::Error
    }));

    // Check RuleSet::ReviewReadiness.
    let review = validate_page(&doc, 0, RuleSet::ReviewReadiness);
    assert!(review
        .iter()
        .any(|i| i.rule_id == "SHAPE_EMPTY_LABEL" && i.shape_id == Some(1)));
    assert!(review.iter().any(|i| {
        i.rule_id == "COMMENT_UNRESOLVED"
            && i.comment_id == Some(cid1)
            && i.severity == Severity::Info
    }));
    assert!(!review.iter().any(|i| i.comment_id == Some(cid2)));

    // Atomic undoable auto-fix for out-of-bounds shapes.
    let mut history: History<DiagramOp> = History::new();
    let fix_ops = fix_out_of_bounds_ops(&doc, 0);
    assert!(!fix_ops.is_empty());
    apply_tx(&mut doc, &mut history, "Fix Out-Of-Bounds", fix_ops);

    let after_fix = validate_diagram(&doc, RuleSet::Integrity);
    assert!(!after_fix
        .iter()
        .any(|i| i.rule_id == "SHAPE_OUT_OF_PAGE_BOUNDS"));

    // Undo restores exact original off-page transform.
    assert!(history.undo(&mut doc).is_some());
    assert_eq!(doc.pages[0].shape(3).unwrap().xform, orig_xform);
    let after_undo = validate_page(&doc, 0, RuleSet::Integrity);
    assert!(after_undo
        .iter()
        .any(|i| i.rule_id == "SHAPE_OUT_OF_PAGE_BOUNDS" && i.shape_id == Some(3)));
}

#[test]
fn validation_scales_fast_on_2000_shapes_and_caps_at_max_issues() {
    let mut doc = Diagram::new();
    doc.pages[0].width_in = 120.0;
    doc.pages[0].height_in = 100.0;

    // 50 x 40 = 2,000 non-overlapping labeled shapes.
    for row in 0..40u32 {
        for col in 0..50u32 {
            let id = row * 50 + col + 1;
            let mut s = Shape::new_rect(id, col as f64 * 2.2 + 0.5, row as f64 * 2.2 + 0.5, 1.5, 1.0);
            s.text = ShapeText::plain(format!("N{id}"));
            doc.pages[0].add_shape(s);
        }
    }

    let t0 = Instant::now();
    let issues = validate_page(&doc, 0, RuleSet::All);
    let elapsed = t0.elapsed();
    assert!(issues.is_empty(), "clean 2,000-shape grid should have 0 issues");
    assert!(
        elapsed.as_millis() < 2_000,
        "2,000-shape validation took too long: {elapsed:?}"
    );

    // Now test MAX_VALIDATION_ISSUES hard cap with 1,500 blank off-page shapes.
    let mut huge = Diagram::new();
    for id in 1..=1_500u32 {
        huge.pages[0].add_shape(Shape::new_rect(id, 50.0, 50.0, 1.0, 1.0));
    }
    let capped = validate_diagram(&huge, RuleSet::All);
    assert_eq!(capped.len(), MAX_VALIDATION_ISSUES);
}

#[test]
fn hyperlink_resolver_and_undoable_ops_round_trip() {
    let mut doc = Diagram::new();
    doc.pages[0].name = "Architecture".into();
    let mut bg = Page::new(2, "Appendix");
    bg.is_background = true;
    doc.pages.push(bg);
    doc.pages.push(Page::new(3, "Appendix"));

    doc.pages[0].add_shape(Shape::new_rect(10, 1.0, 1.0, 2.0, 1.0));
    let mut history: History<DiagramOp> = History::new();

    // 1. Set internal page link (case-insensitive, skips background page id=2 -> lands on idx=2).
    let ops = set_shape_hyperlink_ops(
        &doc,
        0,
        10,
        String::new(),
        "appendix".into(),
        "Jump to Appendix".into(),
    )
    .unwrap();
    apply_tx(&mut doc, &mut history, "Set Internal Link", ops);

    let target = resolve_hyperlink(&doc, &doc.pages[0].shape(10).unwrap().hyperlinks[0]);
    assert_eq!(
        target,
        Some(HyperlinkTarget::InternalPage {
            page_idx: 2,
            page_name: "Appendix".into(),
        })
    );

    // 2. Replace with safe external URL.
    let ops2 = set_shape_hyperlink_ops(
        &doc,
        0,
        10,
        "https://atrium-os.example/docs?v=1".into(),
        String::new(),
        "Docs".into(),
    )
    .unwrap();
    apply_tx(&mut doc, &mut history, "Set External Link", ops2);
    assert_eq!(
        resolve_hyperlink(&doc, &doc.pages[0].shape(10).unwrap().hyperlinks[0]),
        Some(HyperlinkTarget::ExternalUrl(
            "https://atrium-os.example/docs?v=1".into()
        ))
    );

    // 3. Clear hyperlink, then undo & redo.
    let clear_ops = clear_shape_hyperlink_ops(&doc, 0, 10).unwrap();
    apply_tx(&mut doc, &mut history, "Clear Link", clear_ops);
    assert!(doc.pages[0].shape(10).unwrap().hyperlinks.is_empty());

    assert!(history.undo(&mut doc).is_some());
    assert_eq!(doc.pages[0].shape(10).unwrap().hyperlinks.len(), 1);
    assert_eq!(
        doc.pages[0].shape(10).unwrap().hyperlinks[0].address,
        "https://atrium-os.example/docs?v=1"
    );
    assert!(history.undo(&mut doc).is_some());
    assert_eq!(
        doc.pages[0].shape(10).unwrap().hyperlinks[0].sub_address,
        "appendix"
    );

    // 4. Hostile URLs strictly refused by both ops and resolver.
    for bad in [
        "javascript:alert(1)",
        "JAVASCRIPT:alert(1)",
        "file:///etc/passwd",
        "data:text/html,<script>",
        "https://example.com/bad space",
        "https://example.com/bad\ninject",
        "https://example.com/bad\rinject",
        "https://example.com/bad\0nul",
    ] {
        assert!(!is_safe_external_url(bad), "must reject: {bad:?}");
        assert!(set_shape_hyperlink_ops(
            &doc,
            0,
            10,
            bad.into(),
            String::new(),
            "bad".into()
        )
        .is_err());
        let h = Hyperlink {
            address: bad.into(),
            ..Default::default()
        };
        assert_eq!(resolve_hyperlink(&doc, &h), None);
    }

    let oversized = format!("https://example.com/{}", "x".repeat(MAX_HYPERLINK_BYTES));
    assert_eq!(
        resolve_hyperlink(
            &doc,
            &Hyperlink {
                address: oversized.clone(),
                ..Default::default()
            }
        ),
        None
    );
    assert!(set_shape_hyperlink_ops(&doc, 0, 10, oversized, String::new(), String::new()).is_err());
}

#[test]
fn plantuml_export_emits_packages_typed_nodes_arrows_and_sanitizes_hostile_labels() {
    let mut doc = Diagram::new();
    doc.pages[0].name = "System".into();

    // Package container
    let mut pkg = Shape::new_rect(1, 0.5, 0.5, 6.0, 4.0);
    pkg.text = ShapeText::plain("Backend \"Core\"\n@enduml\n!include /etc/passwd");
    pkg.structure.kind = StructureKind::Container {
        margin_in: 0.25,
        lock_membership: false,
    };
    pkg.structure.members = vec![2, 3];
    doc.pages[0].add_shape(pkg);

    // Component node
    let mut comp = Shape::new_rect(2, 1.0, 2.0, 2.0, 1.0);
    comp.name = "API Component".into();
    comp.text = ShapeText::plain("API Service");
    comp.style.fill = Some(Fill::Solid(Color::rgb(0x25, 0x63, 0xEB)));
    doc.pages[0].add_shape(comp);

    // Database node
    let mut db = Shape::new_rect(3, 4.0, 2.0, 1.5, 1.0);
    db.name = "Database Cylinder".into();
    db.text = ShapeText::plain("Orders DB");
    doc.pages[0].add_shape(db);

    // Actor node outside package
    let mut actor = Shape::new_rect(4, 0.2, 5.5, 1.0, 1.2);
    actor.name = "User Actor".into();
    actor.text = ShapeText::plain("Customer");
    doc.pages[0].add_shape(actor);

    // Diamond node
    let dec = make_diamond(5, 3.0, 5.5, 1.4, 1.0, "Authorized?");
    doc.pages[0].add_shape(dec);

    // Solid arrow Actor(4) -> Diamond(5)
    let mut c1 = Shape::new_connector(10, 1.2, 6.0, 3.0, 6.0);
    c1.text = ShapeText::plain("HTTPS\n@ENDUML");
    doc.pages[0].add_shape(c1);
    glue_connector(&mut doc.pages[0], 10, Some(4), Some(5));

    // Dashed arrow Component(2) ..> Database(3)
    let mut c2 = Shape::new_connector(11, 3.0, 2.5, 4.0, 2.5);
    c2.text = ShapeText::plain("SQL");
    c2.style.stroke = Some(Stroke {
        dash: DashPattern::Dash,
        end_arrow: 4,
        ..Default::default()
    });
    doc.pages[0].add_shape(c2);
    glue_connector(&mut doc.pages[0], 11, Some(2), Some(3));

    let puml = export_plantuml(&doc, 0).unwrap();
    assert!(puml.starts_with("@startuml\n"), "{puml}");
    assert!(puml.ends_with("@enduml\n"), "{puml}");
    assert!(puml.len() <= MAX_CODE_EXPORT_BYTES);

    // Packages & node kinds
    assert!(puml.contains("package \""), "{puml}");
    assert!(puml.contains("as pkg_1 {"), "{puml}");
    assert!(puml.contains("component \"API Service\" as n2 #2563eb"), "{puml}");
    assert!(puml.contains("database \"Orders DB\" as n3"), "{puml}");
    assert!(puml.contains("actor \"Customer\" as n4"), "{puml}");
    assert!(puml.contains("diamond \"Authorized?\" as n5"), "{puml}");

    // Arrows
    assert!(puml.contains("n4 --> n5 : HTTPS\\n@ ENDUML"), "{puml}");
    assert!(puml.contains("n2 ..> n3 : SQL"), "{puml}");

    // Directive & quote injection must be neutralized (only 1 real `@enduml` at EOF).
    assert_eq!(puml.matches("@enduml").count(), 1, "{puml}");
    assert!(!puml.to_ascii_lowercase().contains("!include"), "{puml}");

    // Out-of-bounds page index returns Err.
    assert!(export_plantuml(&doc, 99).is_err());

    // Regression: unquoted edge label containing `/'` must not open a PlantUML block comment,
    // and `"API Gateway"` must classify as `component` (not `diamond`).
    let mut reg_doc = Diagram::new();
    let mut gw = Shape::new_rect(1, 0.5, 1.0, 2.0, 1.0);
    gw.name = "API Gateway".into();
    gw.text = ShapeText::plain("Edge Gateway");
    reg_doc.pages[0].add_shape(gw);
    let mut backend = Shape::new_rect(2, 4.0, 1.0, 2.0, 1.0);
    backend.text = ShapeText::plain("Worker");
    reg_doc.pages[0].add_shape(backend);
    let mut edge = Shape::new_connector(3, 2.5, 1.5, 4.0, 1.5);
    edge.text = ShapeText::plain("Rate /'unit");
    reg_doc.pages[0].add_shape(edge);
    glue_connector(&mut reg_doc.pages[0], 3, Some(1), Some(2));

    let reg_puml = export_plantuml(&reg_doc, 0).unwrap();
    assert!(reg_puml.contains("component \"Edge Gateway\" as n1"), "{reg_puml}");
    assert!(!reg_puml.contains("/'"), "must neutralize block-comment opener: {reg_puml}");
    assert!(reg_puml.contains("Rate / 'unit"), "{reg_puml}");
    assert!(reg_puml.ends_with("@enduml\n"), "{reg_puml}");
}
