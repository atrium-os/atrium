//! Wave 9 integration tests for `officina-diagram`:
//! - Persistent Page Guides CRUD, undo/redo, journal replay, `CHUNK_GUIDES = 9`
//!   round-trip / backwards-compat / hostile bounds, and `!for_print` vs `for_print` rendering
//! - Dynamic Smart Alignment & Equal-Spacing Guides (`compute_smart_guides`)
//! - Custom Masters & Document Stencil Authoring (`masters.rs`) + style propagation
//! - D2 Diagrams-as-Code export (`code_export::export_d2`)

use officina_core::container::{ContainerReader, ContainerWriter, DocKind, Limits};
use officina_core::history::History;
use officina_core::wire::Writer;
use officina_diagram::code_export::{export_d2, MAX_CODE_EXPORT_BYTES};
use officina_diagram::draw::{draw_page, DrawItem, DrawOptions};
use officina_diagram::guides::{
    add_guide_ops, clear_guides_ops, compute_smart_guides, move_guide_ops, remove_guide_ops,
    GuideLine, GUIDE_COLOR, GUIDE_DASH_PT, GUIDE_WIDTH_PT, MAX_GUIDE_CANDIDATES,
};
use officina_diagram::journal::{replay, DiagramJournal, JournalRecord};
use officina_diagram::masters::{
    create_master_from_selection_ops, diagram_to_stencil, extract_document_stencil,
    update_master_style_ops, MAX_SHAPES_PER_MASTER,
};
use officina_diagram::model::{
    CharStyle, Color, Connect, DashPattern, Diagram, Fill, GeomSection, Guide, GuideAxis, Page,
    Shape, ShapeKind, ShapeText, Stroke, StructureKind, FROM_PART_BEGIN, FROM_PART_END,
    MAX_GUIDES_PER_PAGE, MAX_NAME_BYTES, TO_PART_WHOLE_SHAPE,
};
use officina_diagram::native::{
    read_diagram, read_stencil, write_diagram, write_stencil, LazyDiagram, CHUNK_GUIDES,
};
use officina_diagram::ops::DiagramOp;
use officina_diagram::shapesheet::resolve_style;
use officina_diagram::stencils::instantiate_master;
use officina_diagram::svg::write_page_svg;
use officina_text::layout::FixedFonts;

fn run_tx(doc: &mut Diagram, history: &mut History<DiagramOp>, label: &str, ops: Vec<DiagramOp>) {
    history.run(doc, label, ops);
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

// ── (a) Persistent Page Guides ───────────────────────────────────────────────

#[test]
fn guides_crud_undo_redo_and_journal_replay() {
    let base = Diagram::new();
    let mut doc = base.clone();
    let mut history: History<DiagramOp> = History::new();
    let mut journal = DiagramJournal::new(Vec::new());
    let pid = doc.pages[0].id;

    // Add vertical and horizontal guides.
    let (g1, ops1) = add_guide_ops(&doc, pid, GuideAxis::Vertical, 2.5).expect("add v guide");
    journal
        .append(&JournalRecord::Run { label: "Add V Guide".into(), ops: ops1.clone() })
        .expect("append");
    run_tx(&mut doc, &mut history, "Add V Guide", ops1);

    let (g2, ops2) = add_guide_ops(&doc, pid, GuideAxis::Horizontal, 4.25).expect("add h guide");
    journal
        .append(&JournalRecord::Run { label: "Add H Guide".into(), ops: ops2.clone() })
        .expect("append");
    run_tx(&mut doc, &mut history, "Add H Guide", ops2);
    assert_eq!(doc.pages[0].guides.len(), 2);

    // Move g1 to 3.75 in.
    let move_ops = move_guide_ops(&doc, pid, g1, 3.75).expect("move guide");
    journal
        .append(&JournalRecord::Run { label: "Move Guide".into(), ops: move_ops.clone() })
        .expect("append");
    run_tx(&mut doc, &mut history, "Move Guide", move_ops);
    assert_eq!(
        doc.pages[0].guides.iter().find(|g| g.id == g1).map(|g| g.pos_in),
        Some(3.75)
    );

    // Remove g2.
    let rem_ops = remove_guide_ops(&doc, pid, g2).expect("remove guide");
    journal
        .append(&JournalRecord::Run { label: "Remove Guide".into(), ops: rem_ops.clone() })
        .expect("append");
    run_tx(&mut doc, &mut history, "Remove Guide", rem_ops);
    assert_eq!(doc.pages[0].guides.len(), 1);

    // Undo remove, undo move, redo move.
    assert!(history.undo(&mut doc).is_some());
    assert_eq!(doc.pages[0].guides.len(), 2);
    assert!(history.undo(&mut doc).is_some());
    assert_eq!(
        doc.pages[0].guides.iter().find(|g| g.id == g1).map(|g| g.pos_in),
        Some(2.5)
    );
    assert!(history.redo(&mut doc).is_some());
    assert_eq!(
        doc.pages[0].guides.iter().find(|g| g.id == g1).map(|g| g.pos_in),
        Some(3.75)
    );

    // Clear all guides and undo to restore both.
    let clear_ops = clear_guides_ops(&doc, pid).expect("clear guides");
    run_tx(&mut doc, &mut history, "Clear Guides", clear_ops);
    assert!(doc.pages[0].guides.is_empty());
    assert!(history.undo(&mut doc).is_some());
    assert_eq!(doc.pages[0].guides.len(), 2);

    // Journal replay matches the pre-undo state (g1 moved to 3.75, g2 removed).
    let jbytes = journal.into_inner();
    let replayed = replay(&base, &jbytes);
    assert_eq!(replayed.replayed_records, 4);
    assert_eq!(replayed.doc.pages[0].guides.len(), 1);
    assert_eq!(
        replayed.doc.pages[0].guides[0],
        Guide { id: g1, axis: GuideAxis::Vertical, pos_in: 3.75 }
    );

    // Reject NaN/Inf positions.
    assert!(add_guide_ops(&doc, pid, GuideAxis::Vertical, f64::NAN).is_err());
    assert!(add_guide_ops(&doc, pid, GuideAxis::Horizontal, f64::INFINITY).is_err());
    assert!(move_guide_ops(&doc, pid, g1, f64::NEG_INFINITY).is_err());
}

#[test]
fn guides_chunk9_roundtrip_backwards_compat_and_hostile_rejection() {
    // 1. Backwards compatibility: empty guides omits CHUNK_GUIDES completely.
    let empty_doc = Diagram::new();
    let empty_bytes = write_diagram(&empty_doc, None).expect("write empty");
    let reader = ContainerReader::open(&empty_bytes, Limits::default()).expect("open container");
    assert!(
        !reader.entries().iter().any(|e| e.kind == CHUNK_GUIDES),
        "CHUNK_GUIDES must be omitted when all pages have empty guides"
    );
    let rt_empty = read_diagram(&empty_bytes).expect("read empty");
    assert!(rt_empty.pages[0].guides.is_empty());

    // 2. Populated multi-page guides round-trip (both eager and LazyDiagram).
    let mut doc = Diagram::new();
    doc.pages.push(Page::new(2, "Page-2"));
    doc.pages[0].guides = vec![
        Guide { id: 10, axis: GuideAxis::Vertical, pos_in: 1.5 },
        Guide { id: 11, axis: GuideAxis::Horizontal, pos_in: 6.25 },
    ];
    doc.pages[1].guides = vec![Guide { id: 20, axis: GuideAxis::Vertical, pos_in: 5.5 }];

    let bytes = write_diagram(&doc, None).expect("write with guides");
    let cr = ContainerReader::open(&bytes, Limits::default()).expect("open");
    assert_eq!(
        cr.entries().iter().filter(|e| e.kind == CHUNK_GUIDES).count(),
        1
    );

    let rt = read_diagram(&bytes).expect("eager read");
    assert_eq!(rt.pages[0].guides, doc.pages[0].guides);
    assert_eq!(rt.pages[1].guides, doc.pages[1].guides);

    let mut lazy = LazyDiagram::open(bytes.clone()).expect("lazy open");
    assert_eq!(lazy.load_page(1).expect("load p1").guides, doc.pages[1].guides);
    assert_eq!(lazy.load_page(0).expect("load p0").guides, doc.pages[0].guides);

    // 3. Writer rejects NaN/Inf and > MAX_GUIDES_PER_PAGE.
    let mut nan_doc = Diagram::new();
    nan_doc.pages[0].guides.push(Guide {
        id: 1,
        axis: GuideAxis::Vertical,
        pos_in: f64::NAN,
    });
    assert!(write_diagram(&nan_doc, None).is_err());

    let mut over_doc = Diagram::new();
    for i in 0..=MAX_GUIDES_PER_PAGE {
        over_doc.pages[0].guides.push(Guide {
            id: (i as u32) + 1,
            axis: GuideAxis::Horizontal,
            pos_in: i as f64 * 0.1,
        });
    }
    assert!(write_diagram(&over_doc, None).is_err());

    // 4. Reader rejects hostile CHUNK_GUIDES: NaN, > MAX_GUIDES_PER_PAGE, duplicate CHUNK_GUIDES.
    let copy_base_chunks = |src: &[u8]| -> ContainerWriter<Vec<u8>> {
        let r = ContainerReader::open(src, Limits::default()).expect("open src");
        let mut cw = ContainerWriter::new(Vec::new(), DocKind::Diagram).expect("cw");
        for (i, e) in r.entries().iter().enumerate() {
            if e.kind != CHUNK_GUIDES {
                cw.add(e.kind, r.chunk(i).expect("chunk")).expect("add");
            }
        }
        cw
    };

    // Hostile NaN inside CHUNK_GUIDES.
    let mut cw_nan = copy_base_chunks(&empty_bytes);
    let mut w = Writer::new();
    w.u16(1); // FORMAT_VERSION
    w.var(1); // 1 page
    w.u32(1); // page_id = 1
    w.var(1); // 1 guide
    w.u32(1);
    w.u8(0);
    w.f64(f64::NAN);
    cw_nan.add(CHUNK_GUIDES, &w.into_bytes()).expect("add nan");
    assert!(read_diagram(&cw_nan.finish().expect("finish")).is_err());

    // Hostile count > MAX_GUIDES_PER_PAGE (and claimed huge count with small payload).
    let mut cw_over = copy_base_chunks(&empty_bytes);
    let mut w = Writer::new();
    w.u16(1);
    w.var(1);
    w.u32(1);
    w.var((MAX_GUIDES_PER_PAGE + 1) as u64);
    for i in 0..=MAX_GUIDES_PER_PAGE {
        w.u32((i as u32) + 1);
        w.u8(1);
        w.f64(i as f64);
    }
    cw_over.add(CHUNK_GUIDES, &w.into_bytes()).expect("add over");
    assert!(read_diagram(&cw_over.finish().expect("finish")).is_err());

    // Duplicate CHUNK_GUIDES chunks.
    let mut cw_dup = copy_base_chunks(&empty_bytes);
    let mut w1 = Writer::new();
    w1.u16(1);
    w1.var(1);
    w1.u32(1);
    w1.var(1);
    w1.u32(1);
    w1.u8(0);
    w1.f64(2.0);
    let p = w1.into_bytes();
    cw_dup.add(CHUNK_GUIDES, &p).expect("add 1");
    cw_dup.add(CHUNK_GUIDES, &p).expect("add 2");
    assert!(read_diagram(&cw_dup.finish().expect("finish")).is_err());
}

#[test]
fn guides_render_cyan_dashed_on_screen_and_omitted_for_print_and_svg() {
    let mut doc = Diagram::new();
    doc.pages[0].guides = vec![
        Guide { id: 1, axis: GuideAxis::Vertical, pos_in: 3.0 },
        Guide { id: 2, axis: GuideAxis::Horizontal, pos_in: 4.0 },
    ];
    let fonts = FixedFonts;

    let screen_opts = DrawOptions { for_print: false, ..Default::default() };
    let screen_items = draw_page(&doc, 0, &fonts, &screen_opts);
    let guide_paths: Vec<_> = screen_items
        .iter()
        .filter(|it| match it {
            DrawItem::Path { shape_id: None, fill: None, stroke: Some(st), .. } => {
                st.color == GUIDE_COLOR
                    && (st.width_pt - GUIDE_WIDTH_PT).abs() < 1e-6
                    && st.dash == DashPattern::Custom(GUIDE_DASH_PT.to_vec(), 0.0)
            }
            _ => false,
        })
        .collect();
    assert_eq!(guide_paths.len(), 2, "expected 2 cyan dashed guide paths on screen");

    let print_opts = DrawOptions { for_print: true, ..Default::default() };
    let print_items = draw_page(&doc, 0, &fonts, &print_opts);
    let print_guide_paths = print_items
        .iter()
        .filter(|it| matches!(it, DrawItem::Path { stroke: Some(st), .. } if st.color == GUIDE_COLOR))
        .count();
    assert_eq!(print_guide_paths, 0, "guides must be omitted when for_print is true");

    let svg = write_page_svg(&doc, 0, &fonts, &print_opts);
    assert!(
        !svg.to_ascii_lowercase().contains("#0ea5e9"),
        "print SVG export must not contain guide colour #0ea5e9"
    );
}

// ── (b) Dynamic Smart Alignment & Equal-Spacing Guides ───────────────────────

#[test]
fn smart_guides_snap_edges_centers_page_guides_and_skip_non_candidates() {
    let mut page = Page::new(1, "Page-1");
    // Sibling box at x=[2.0, 4.0] (center 3.0), y=[2.0, 3.0] (middle 2.5).
    page.add_shape(Shape::new_rect(1, 2.0, 2.0, 2.0, 1.0));
    // Moving box (should be skipped even if its old position is right next to candidate).
    page.add_shape(Shape::new_rect(2, 5.0, 5.0, 1.0, 1.0));
    // Container & connector (must be skipped as snap candidates).
    let mut container = Shape::new_rect(3, 6.0, 1.0, 3.0, 3.0);
    container.structure.kind = StructureKind::Container {
        margin_in: 0.2,
        lock_membership: false,
    };
    page.add_shape(container);
    page.add_shape(Shape::new_connector(4, 6.05, 1.0, 6.05, 4.0));
    // Persistent vertical page guide at x=7.5 and horizontal guide at y=5.5.
    page.guides.push(Guide { id: 100, axis: GuideAxis::Vertical, pos_in: 7.5 });
    page.guides.push(Guide { id: 101, axis: GuideAxis::Horizontal, pos_in: 5.5 });

    // 1. Left-edge & middle snap to sibling shape #1.
    let res = compute_smart_guides(&page, &[2], [2.04, 2.03, 3.04, 3.03], 0.1);
    assert!((res.dx_in - (-0.04)).abs() < 1e-6, "dx={}", res.dx_in);
    assert!((res.dy_in - (-0.03)).abs() < 1e-6, "dy={}", res.dy_in);
    assert!(res.guides.iter().any(|g| matches!(
        g,
        GuideLine::Align { axis: GuideAxis::Vertical, pos_in, .. } if (*pos_in - 2.0).abs() < 1e-5
    )));
    assert!(res.guides.iter().any(|g| matches!(
        g,
        GuideLine::Align { axis: GuideAxis::Horizontal, pos_in, .. } if (*pos_in - 2.0).abs() < 1e-5
    )));

    // 2. Center-to-center snap to sibling #1 (center x=3.0) and top edge to horizontal guide (y=5.5).
    // Candidate x=[2.55, 3.55] (center 3.05 -> dx=-0.05), y=[4.46, 5.46] (top 5.46 -> dy=+0.04 to 5.5).
    let res2 = compute_smart_guides(&page, &[2], [2.55, 4.46, 3.55, 5.46], 0.1);
    assert!((res2.dx_in - (-0.05)).abs() < 1e-6, "dx2={}", res2.dx_in);
    assert!((res2.dy_in - 0.04).abs() < 1e-6, "dy2={}", res2.dy_in);

    // 3. Snap against vertical page guide at x=7.5, while NOT snapping to skipped container/connector at x=6.0.
    let res_skip = compute_smart_guides(&page, &[2], [6.03, 6.2, 7.03, 7.2], 0.08);
    assert!((res_skip.dx_in).abs() < 1e-9, "container/connector at 6.0 must be skipped");
    let res_guide = compute_smart_guides(&page, &[2], [7.45, 6.2, 8.45, 7.2], 0.08);
    assert!((res_guide.dx_in - 0.05).abs() < 1e-6, "expected snap to vertical guide at 7.5");

    // 4. Non-finite inputs return zero delta and no guides safely.
    let res_nan = compute_smart_guides(&page, &[2], [f64::NAN, 0.0, 1.0, 1.0], 0.1);
    assert_eq!(res_nan.dx_in, 0.0);
    assert_eq!(res_nan.dy_in, 0.0);
    assert!(res_nan.guides.is_empty());
}

#[test]
fn smart_guides_detect_horizontal_and_vertical_equal_spacing_and_respect_cap() {
    let mut page = Page::new(1, "Page-1");
    // Two side-by-side shapes with gap = 1.0 in: A=[1,2], B=[3,4], y=[2,3].
    page.add_shape(Shape::new_rect(1, 1.0, 2.0, 1.0, 1.0));
    page.add_shape(Shape::new_rect(2, 3.0, 2.0, 1.0, 1.0));

    // Dragging C near [5.04, 6.04] at y=[2, 3]: should snap dx=-0.04 to x=5.0 (gap 1.0).
    let res = compute_smart_guides(&page, &[], [5.04, 2.0, 6.04, 3.0], 0.1);
    assert!((res.dx_in - (-0.04)).abs() < 1e-6, "eq horizontal dx={}", res.dx_in);
    assert!(res.guides.iter().any(|g| matches!(
        g,
        GuideLine::EqualSpacing { axis: GuideAxis::Horizontal, gap_in, spans }
        if (*gap_in - 1.0).abs() < 1e-4 && spans.len() == 2
    )));

    // Between two neighbors: L=[1,2], R=[5,6], moving C (w=1) near [3.05, 4.05] -> snaps to 3.0 (gaps 1.0, 1.0).
    let mut page_mid = Page::new(1, "Mid");
    page_mid.add_shape(Shape::new_rect(1, 1.0, 2.0, 1.0, 1.0));
    page_mid.add_shape(Shape::new_rect(2, 5.0, 2.0, 1.0, 1.0));
    let res_mid = compute_smart_guides(&page_mid, &[], [3.05, 2.0, 4.05, 3.0], 0.1);
    assert!((res_mid.dx_in - (-0.05)).abs() < 1e-6);
    assert!(res_mid.guides.iter().any(|g| matches!(
        g,
        GuideLine::EqualSpacing { axis: GuideAxis::Horizontal, gap_in, spans }
        if (*gap_in - 1.0).abs() < 1e-4 && spans.len() == 2
    )));

    // Vertical equal spacing: stacked shapes at y=[1,2] and y=[2.5,3.5] (gap 0.5), drag C near y=[4.03,5.03].
    let mut page_v = Page::new(1, "Vert");
    page_v.add_shape(Shape::new_rect(1, 2.0, 1.0, 1.0, 1.0));
    page_v.add_shape(Shape::new_rect(2, 2.0, 2.5, 1.0, 1.0));
    let res_v = compute_smart_guides(&page_v, &[], [2.0, 4.03, 3.0, 5.03], 0.1);
    assert!((res_v.dy_in - (-0.03)).abs() < 1e-6);
    assert!(res_v.guides.iter().any(|g| matches!(
        g,
        GuideLine::EqualSpacing { axis: GuideAxis::Vertical, gap_in, spans }
        if (*gap_in - 0.5).abs() < 1e-4 && spans.len() == 2
    )));

    // Candidate cap: shape beyond MAX_GUIDE_CANDIDATES is ignored.
    let mut big_page = Page::new(1, "Big");
    for i in 0..MAX_GUIDE_CANDIDATES {
        big_page.add_shape(Shape::new_rect((i as u32) + 1, 0.0, 0.0, 0.5, 0.5));
    }
    // 257th shape sits at x=9.0; candidate near x=9.03 must NOT snap to it.
    big_page.add_shape(Shape::new_rect((MAX_GUIDE_CANDIDATES as u32) + 1, 9.0, 5.0, 1.0, 1.0));
    let res_cap = compute_smart_guides(&big_page, &[], [9.03, 5.0, 10.03, 6.0], 0.1);
    assert_eq!(res_cap.dx_in, 0.0);
}

// ── (c) Custom Masters & Document Stencil Authoring ──────────────────────────

#[test]
fn custom_master_creation_style_propagation_undo_redo_and_stencil_extraction() {
    let mut doc = Diagram::new();
    doc.pages.push(Page::new(2, "Page-2"));
    doc.next_id = 100;
    let mut history: History<DiagramOp> = History::new();
    let mut journal = DiagramJournal::new(Vec::new());

    let blue = Color::rgb(0x25, 0x63, 0xEB);
    let dark = Color::rgb(0x11, 0x18, 0x27);
    let red = Color::rgb(0xDC, 0x26, 0x26);
    let green = Color::rgb(0x16, 0xA3, 0x4A);
    let purple = Color::rgb(0x7C, 0x3A, 0xED);
    let white = Color::rgb(0xFF, 0xFF, 0xFF);

    let mut s1 = Shape::new_rect(10, 3.0, 4.0, 2.0, 1.0);
    s1.text = ShapeText::plain("Service Box");
    s1.style.fill = Some(Fill::Solid(blue));
    s1.style.stroke = Some(Stroke { color: Some(dark), ..Default::default() });
    doc.pages[0].add_shape(s1);

    let base = doc.clone();

    // 1. Create custom master from single selected shape.
    let (mid, create_ops) =
        create_master_from_selection_ops(&doc, 0, &[10], "Microservice").expect("create master");
    journal
        .append(&JournalRecord::Run { label: "Create Master".into(), ops: create_ops.clone() })
        .expect("append");
    run_tx(&mut doc, &mut history, "Create Master", create_ops);

    let master = doc.master(mid).expect("master exists").clone();
    assert_eq!(master.name, "Microservice");
    let mroot = master.root_shape().expect("master root");
    assert!((mroot.xform.pin_x - 1.0).abs() < 1e-6);
    assert!((mroot.xform.pin_y - 0.5).abs() < 1e-6);
    assert!((mroot.xform.width - 2.0).abs() < 1e-6);
    assert!((mroot.xform.height - 1.0).abs() < 1e-6);
    // Original single shape is now linked to the new master.
    assert_eq!(doc.pages[0].shape(10).and_then(|s| s.master_id), Some(mid));

    // 2. Instantiate master on Page 1 (unmodified clone), Page 2 (inheriting `None`),
    //    and Page 2 (explicit local fill override -> must NOT be overwritten).
    let inst_p1 = instantiate_master(&mut doc, 0, &master, 7.0, 4.0).expect("inst p1");
    let inst_p2_inh = instantiate_master(&mut doc, 1, &master, 2.0, 2.0).expect("inst p2 inh");
    if let Some(s) = doc.pages[1].shape_mut(inst_p2_inh) {
        s.style.fill = None;
        s.style.stroke = None;
    }
    let inst_p2_ovr = instantiate_master(&mut doc, 1, &master, 6.0, 2.0).expect("inst p2 ovr");
    if let Some(s) = doc.pages[1].shape_mut(inst_p2_ovr) {
        s.style.fill = Some(Fill::Solid(red));
        s.text.char_styles = vec![CharStyle { color: red, ..Default::default() }];
    }

    // 3. Update master style -> propagates across pages to non-overridden instances only!
    let update_ops =
        update_master_style_ops(&doc, mid, Some(green), Some(purple), Some(white))
            .expect("update master style");
    journal
        .append(&JournalRecord::Run {
            label: "Update Master Style".into(),
            ops: update_ops.clone(),
        })
        .expect("append");
    run_tx(&mut doc, &mut history, "Update Master Style", update_ops);

    // Master updated.
    let updated_m = doc.master(mid).expect("updated master");
    let updated_root = updated_m.root_shape().expect("updated root");
    assert_eq!(updated_root.style.fill, Some(Fill::Solid(green)));
    assert_eq!(
        updated_root.style.stroke.as_ref().and_then(|s| s.color),
        Some(purple)
    );
    assert_eq!(updated_root.text.char_styles[0].color, white);

    // Original linked shape (10) & cloned instance on Page 1 updated.
    assert_eq!(
        doc.pages[0].shape(10).expect("s10").style.fill,
        Some(Fill::Solid(green))
    );
    assert_eq!(
        doc.pages[0].shape(inst_p1).expect("inst_p1").style.fill,
        Some(Fill::Solid(green))
    );
    assert_eq!(
        doc.pages[0].shape(inst_p1).expect("inst_p1").text.char_styles[0].color,
        white
    );

    // Inheriting (`None`) instance on Page 2 resolves dynamically to the updated master style.
    let resolved_inh = resolve_style(&doc, doc.pages[1].shape(inst_p2_inh).expect("inh"), None);
    assert_eq!(resolved_inh.fill, Fill::Solid(green));
    assert_eq!(resolved_inh.stroke.color, Some(purple));

    // Overridden instance on Page 2 preserves its red fill & red text, while updating non-overridden line colour.
    let ovr = doc.pages[1].shape(inst_p2_ovr).expect("ovr");
    assert_eq!(ovr.style.fill, Some(Fill::Solid(red)));
    assert_eq!(ovr.text.char_styles[0].color, red);
    assert_eq!(ovr.style.stroke.as_ref().and_then(|s| s.color), Some(purple));

    // 4. Undo & Redo style update cleanly.
    assert!(history.undo(&mut doc).is_some());
    assert_eq!(
        doc.master(mid).expect("m").root_shape().expect("r").style.fill,
        Some(Fill::Solid(blue))
    );
    assert_eq!(
        doc.pages[0].shape(inst_p1).expect("inst_p1").style.fill,
        Some(Fill::Solid(blue))
    );
    assert!(history.redo(&mut doc).is_some());
    assert_eq!(
        doc.master(mid).expect("m").root_shape().expect("r").style.fill,
        Some(Fill::Solid(green))
    );

    // 5. Journal replay of Create Master + SetMaster works cleanly.
    let replayed = replay(&base, &journal.into_inner());
    assert_eq!(replayed.replayed_records, 2);
    assert_eq!(
        replayed.doc.master(mid).expect("m").root_shape().expect("r").style.fill,
        Some(Fill::Solid(green))
    );

    // 6. Multi-shape selection creates a normalized group master.
    let s_a = Shape::new_rect(50, 2.0, 2.0, 1.0, 1.0);
    let s_b = Shape::new_rect(51, 4.0, 3.0, 1.0, 1.0);
    doc.pages[0].add_shape(s_a);
    doc.pages[0].add_shape(s_b);
    let (mid2, multi_ops) =
        create_master_from_selection_ops(&doc, 0, &[50, 51], "Pair Group").expect("multi master");
    run_tx(&mut doc, &mut history, "Create Pair Master", multi_ops);
    let m2 = doc.master(mid2).expect("m2");
    assert_eq!(m2.shapes.len(), 3);
    let g_root = m2.root_shape().expect("g_root");
    assert_eq!(g_root.kind, ShapeKind::Group);
    assert!((g_root.xform.width - 3.0).abs() < 1e-6);
    assert!((g_root.xform.height - 2.0).abs() < 1e-6);

    // 7. Extract document stencil (retains masters + master-referenced media only) & round-trip `.ostencil`.
    let unused_mid = doc
        .add_media("image/png", vec![1, 2, 3, 4], 1, 1)
        .expect("unused media");
    let used_mid = doc
        .add_media("image/png", vec![9, 8, 7, 6], 2, 2)
        .expect("used media");
    if let Some(m) = doc.masters.first_mut() {
        if let Some(s) = m.shapes.first_mut() {
            s.style.fill = Some(Fill::Picture { media: used_mid, crop: [0.0; 4] });
        }
    }
    let stencil_doc = extract_document_stencil(&doc, "Custom Pack");
    assert_eq!(stencil_doc.title, "Custom Pack");
    assert!(stencil_doc.pages.is_empty());
    assert_eq!(stencil_doc.masters.len(), 2);
    assert_eq!(stencil_doc.media.len(), 1);
    assert_eq!(stencil_doc.media[0].id, used_mid);
    assert_ne!(stencil_doc.media[0].id, unused_mid);

    let ostencil_bytes = write_stencil(&diagram_to_stencil(&stencil_doc)).expect("write ostencil");
    let loaded_stencil = read_stencil(&ostencil_bytes).expect("read ostencil");
    assert_eq!(loaded_stencil.name, "Custom Pack");
    assert_eq!(loaded_stencil.masters.len(), 2);
    assert_eq!(loaded_stencil.media.len(), 1);
}

#[test]
fn custom_master_rejects_invalid_and_oversized_inputs() {
    let mut doc = Diagram::new();
    doc.pages[0].add_shape(Shape::new_rect(1, 1.0, 1.0, 1.0, 1.0));

    // Empty & oversized names.
    assert!(create_master_from_selection_ops(&doc, 0, &[1], "   ").is_err());
    let long_name = "x".repeat(MAX_NAME_BYTES + 1);
    assert!(create_master_from_selection_ops(&doc, 0, &[1], &long_name).is_err());

    // Out-of-bounds page & empty selection.
    assert!(create_master_from_selection_ops(&doc, 5, &[1], "Ok").is_err());
    assert!(create_master_from_selection_ops(&doc, 0, &[], "Ok").is_err());

    // Non-finite dimensions.
    let mut bad_s = Shape::new_rect(2, 1.0, 1.0, f64::NAN, 1.0);
    bad_s.xform.width = f64::NAN;
    doc.pages[0].add_shape(bad_s);
    assert!(create_master_from_selection_ops(&doc, 0, &[2], "Bad").is_err());

    // Exceeding MAX_SHAPES_PER_MASTER.
    let mut many_ids = Vec::new();
    for i in 0..=(MAX_SHAPES_PER_MASTER as u32) {
        let sid = 100 + i;
        doc.pages[0].add_shape(Shape::new_rect(sid, i as f64, 1.0, 0.5, 0.5));
        many_ids.push(sid);
    }
    assert!(create_master_from_selection_ops(&doc, 0, &many_ids, "TooMany").is_err());
}

// ── (d) D2 Code Export ───────────────────────────────────────────────────────

#[test]
fn d2_export_containers_shapes_styles_arrows_and_hostile_escaping() {
    let mut doc = Diagram::new();
    doc.pages[0].width_in = 11.0;
    doc.pages[0].height_in = 8.5;

    // Nested containers: VPC (1) -> Backend (2) -> API (3) & DB (4).
    let mut vpc = Shape::new_rect(1, 2.0, 1.0, 7.0, 6.0);
    vpc.text = ShapeText::plain("Prod VPC");
    vpc.structure.kind = StructureKind::Container { margin_in: 0.2, lock_membership: false };
    vpc.structure.members = vec![2];
    vpc.style.fill = Some(Fill::Solid(Color::rgb(0xF8, 0xFA, 0xFC)));
    doc.pages[0].add_shape(vpc);

    let mut backend = Shape::new_rect(2, 2.5, 1.5, 6.0, 5.0);
    backend.text = ShapeText::plain("Backend");
    backend.structure.kind = StructureKind::Container { margin_in: 0.2, lock_membership: false };
    backend.structure.members = vec![3, 4];
    doc.pages[0].add_shape(backend);

    // Typed shapes: person (5), cloud (6), diamond (3), cylinder (4), oval (7).
    let mut user = Shape::new_rect(5, 0.5, 4.0, 1.0, 1.0);
    user.name = "User Actor".into();
    user.text = ShapeText::plain("End User");
    doc.pages[0].add_shape(user);

    let mut cloud = Shape::new_rect(6, 0.5, 1.5, 1.2, 0.8);
    cloud.name = "Cloud CDN".into();
    cloud.text = ShapeText::plain("Edge CDN");
    doc.pages[0].add_shape(cloud);

    let mut dec = Shape::new_rect(3, 3.5, 4.0, 1.5, 1.0);
    dec.name = "Decision".into();
    dec.text = ShapeText::plain("Auth Check?");
    dec.style.fill = Some(Fill::Solid(Color::rgb(0xFE, 0xF3, 0xC7)));
    dec.style.stroke = Some(Stroke { color: Some(Color::rgb(0xD9, 0x77, 0x06)), ..Default::default() });
    doc.pages[0].add_shape(dec);

    let mut db = Shape::new_rect(4, 6.5, 4.0, 1.5, 1.0);
    db.name = "Database".into();
    db.text = ShapeText::plain("Primary DB");
    db.style.fill = Some(Fill::Solid(Color::rgb(0xDB, 0xEA, 0xFE)));
    doc.pages[0].add_shape(db);

    let mut done = Shape::new_rect(7, 9.5, 4.0, 1.0, 0.8);
    done.geoms = vec![GeomSection::unit_ellipse(1.0, 0.8)];
    // Hostile label attempting quote breakout, newline injection, variable interpolation, and control chars.
    done.text = ShapeText::plain("Done \"ok\"\n${evil} \\ \x07-> pwn");
    doc.pages[0].add_shape(done);

    // Glued connectors: user -> decision ("HTTPS"), decision -> db ("SQL", dashed).
    let mut c1 = Shape::new_connector(10, 1.5, 4.5, 3.5, 4.5);
    c1.text = ShapeText::plain("HTTPS \"TLS\"");
    doc.pages[0].add_shape(c1);
    glue_connector(&mut doc.pages[0], 10, 5, 3);

    let mut c2 = Shape::new_connector(11, 5.0, 4.5, 6.5, 4.5);
    c2.text = ShapeText::plain("SQL\nQuery");
    c2.style.stroke = Some(Stroke {
        dash: DashPattern::Dash,
        end_arrow: 4,
        color: Some(Color::rgb(0x25, 0x63, 0xEB)),
        ..Default::default()
    });
    doc.pages[0].add_shape(c2);
    glue_connector(&mut doc.pages[0], 11, 3, 4);

    let d2 = export_d2(&doc, 0).expect("export_d2");
    assert!(d2.len() <= MAX_CODE_EXPORT_BYTES);
    assert!(
        d2.starts_with("direction: right\n"),
        "expected landscape direction: right, got:\n{d2}"
    );
    // Nested containers & typed shapes.
    assert!(d2.contains("c1: \"Prod VPC\" {"));
    assert!(d2.contains("c2: \"Backend\" {"));
    assert!(d2.contains("shape: person"));
    assert!(d2.contains("shape: cloud"));
    assert!(d2.contains("shape: diamond"));
    assert!(d2.contains("shape: cylinder"));
    assert!(d2.contains("shape: oval"));
    // Styled fills/strokes.
    assert!(d2.contains("style.fill: \"#fef3c7\""));
    assert!(d2.contains("style.stroke: \"#d97706\""));
    assert!(d2.contains("style.fill: \"#dbeafe\""));
    // Qualified cross-container & intra-container arrows.
    assert!(d2.contains("n5 -> c1.c2.n3: \"HTTPS \\\"TLS\\\"\""));
    assert!(d2.contains("c1.c2.n3 -> c1.c2.n4: \"SQL\\nQuery\" {"));
    assert!(d2.contains("style.stroke-dash: 4"));
    assert!(d2.contains("style.stroke: \"#2563eb\""));
    // Hostile label safely escaped (no raw newline breakout, no unescaped $, no bell char).
    assert!(d2.contains("Done \\\"ok\\\"\\n\\${evil} \\\\ -> pwn"));
    assert!(!d2.contains('\x07'));

    // Out-of-bounds page returns Err.
    assert!(export_d2(&doc, 99).is_err());

    // Vertical layout infers `direction: down`.
    let mut vdoc = Diagram::new();
    vdoc.pages[0].add_shape(Shape::new_rect(1, 2.0, 7.0, 1.5, 0.8));
    vdoc.pages[0].add_shape(Shape::new_rect(2, 2.0, 1.0, 1.5, 0.8));
    let vd2 = export_d2(&vdoc, 0).expect("vertical d2");
    assert!(vd2.starts_with("direction: down\n"), "got:\n{vd2}");
}
