//! Phase D1 integration, property, adversarial, and export tests for `officina-diagram`.

use std::collections::BTreeMap;

use officina_core::container::{ContainerWriter, DocKind};
use officina_core::history::History;
use officina_core::wire::Writer;
use officina_diagram::draw::{draw_page, DrawItem, DrawOptions};
use officina_diagram::geom::{lower_section, PathStep};
use officina_diagram::journal::{replay, DiagramJournal, JournalRecord};
use officina_diagram::model::*;
use officina_diagram::native::{
    read_diagram, read_preview, read_stencil, write_diagram, write_stencil, LazyDiagram,
    NativeError, CHUNK_DOC_META, CHUNK_PAGE,
};
use officina_diagram::ops::{reorder_op, DiagramOp, ZOrderAction};
use officina_diagram::shapesheet::{recalc_dirty, recalc_page, resolve_cell, resolve_style};
use officina_diagram::stencils::{builtin_stencils, instantiate_master};
use officina_diagram::svg::write_page_svg;
use officina_diagram::units::Unit;
use officina_text::layout::FixedFonts;

struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed ^ 0x9E37_79B9_7F4A_7C15 | 1)
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn usize(&mut self, bound: usize) -> usize {
        if bound == 0 { 0 } else { (self.next_u64() as usize) % bound }
    }
    fn f64_range(&mut self, lo: f64, hi: f64) -> f64 {
        let t = ((self.next_u64() >> 11) as f64) / ((1u64 << 53) as f64);
        lo + (hi - lo) * t
    }
}

/// 1,000-seed randomized property test covering:
/// 1. Undo/redo exact round-trip;
/// 2. Journal replay byte-exactness (including torn-tail recovery);
/// 3. Incremental (`recalc_dirty`) vs full (`recalc_page`) ShapeSheet equivalence.
#[test]
fn property_1000_seeds_undo_journal_recalc() {
    for seed in 0..1_000u64 {
        let mut rng = Rng::new(seed);
        let mut doc = Diagram::new();
        let pid = doc.pages[0].id;
        doc.next_id = 100;

        // Seed 3 interconnected shapes so formulas & connects are exercised every seed.
        let mut s1 = Shape::new_rect(10, 1.0, 1.0, 2.0, 1.0);
        s1.cells.insert("Width".into(), Cell::num(2.0, Unit::In));
        s1.cells.insert("Height".into(), Cell::num(1.0, Unit::In));
        let mut s2 = Shape::new_rect(11, 4.0, 1.0, 2.0, 1.0);
        s2.cells.insert("PinX".into(), Cell::formula(0.0, Unit::In, "Sheet.10!PinX + Sheet.10!Width + 1"));
        s2.cells.insert("Width".into(), Cell::formula(0.0, Unit::In, "Sheet.10!Width * 0.75"));
        let mut s3 = Shape::new_rect(12, 7.0, 1.0, 1.5, 1.0);
        s3.cells.insert("PinX".into(), Cell::formula(0.0, Unit::In, "Sheet.11!PinX + Sheet.11!Width + 0.5"));
        s3.cells.insert("Height".into(), Cell::formula(0.0, Unit::In, "MAX(0.5, Sheet.10!Height * 1.25)"));
        doc.pages[0].add_shape(s1);
        doc.pages[0].add_shape(s2);
        doc.pages[0].add_shape(s3);
        recalc_page(&mut doc, 0);

        let base = doc.clone();
        let mut hist = History::<DiagramOp>::new();
        let mut jw = DiagramJournal::new(Vec::new());
        let mut applied_steps = 0usize;

        let n_ops = 5 + rng.usize(10);
        for step in 0..n_ops {
            let action = rng.usize(10);
            match action {
                0 => {
                    // Insert a new shape.
                    let nid = doc.next_id;
                    let mut sh = Shape::new_rect(
                        nid,
                        rng.f64_range(0.5, 8.0),
                        rng.f64_range(0.5, 6.0),
                        rng.f64_range(0.5, 2.5),
                        rng.f64_range(0.5, 2.0),
                    );
                    sh.text = ShapeText::plain(format!("S{seed}-{step}"));
                    let ops = vec![
                        DiagramOp::SetNextId { next_id: nid + 1 },
                        DiagramOp::InsertShape {
                            page_id: pid,
                            shape: Box::new(sh),
                            parent: None,
                            z_index: doc.pages[0].top_level.len(),
                        },
                    ];
                    jw.append(&JournalRecord::Run { label: "ins".into(), ops: ops.clone() }).unwrap();
                    hist.run(&mut doc, "ins", ops);
                    applied_steps += 1;
                }
                1 | 2 => {
                    // Mutate a random shape's transform.
                    if let Some(&sid) = doc.pages[0].top_level.get(rng.usize(doc.pages[0].top_level.len())) {
                        let mut xf = doc.pages[0].shape(sid).unwrap().xform;
                        xf.pin_x = rng.f64_range(0.5, 9.0);
                        xf.pin_y = rng.f64_range(0.5, 7.0);
                        xf.width = rng.f64_range(0.5, 3.0);
                        xf.height = rng.f64_range(0.5, 2.5);
                        let ops = vec![DiagramOp::SetShapeXform { page_id: pid, shape_id: sid, xform: xf }];
                        jw.append(&JournalRecord::Run { label: "xf".into(), ops: ops.clone() }).unwrap();
                        hist.run(&mut doc, "xf", ops);
                        applied_steps += 1;
                    }
                }
                3 => {
                    // Mutate a ShapeSheet cell on shape 10.
                    let w = rng.f64_range(0.5, 3.5);
                    let ops = vec![DiagramOp::SetShapeCell {
                        page_id: pid,
                        shape_id: 10,
                        name: "Width".into(),
                        cell: Some(Cell::num(w, Unit::In)),
                    }];
                    jw.append(&JournalRecord::Run { label: "cell".into(), ops: ops.clone() }).unwrap();
                    hist.run(&mut doc, "cell", ops);
                    applied_steps += 1;
                }
                4 => {
                    // Reorder top-level z-order.
                    if let Some(&sid) = doc.pages[0].top_level.get(rng.usize(doc.pages[0].top_level.len())) {
                        let acts = [
                            ZOrderAction::BringToFront,
                            ZOrderAction::SendToBack,
                            ZOrderAction::BringForward,
                            ZOrderAction::SendBackward,
                        ];
                        if let Some(op) = reorder_op(&doc, pid, sid, acts[rng.usize(acts.len())]) {
                            let ops = vec![op];
                            jw.append(&JournalRecord::Run { label: "z".into(), ops: ops.clone() }).unwrap();
                            hist.run(&mut doc, "z", ops);
                            applied_steps += 1;
                        }
                    }
                }
                5 => {
                    // Insert or remove a connect.
                    if doc.pages[0].connects.is_empty() || rng.usize(2) == 0 {
                        let c = Connect {
                            from_sheet: 12,
                            from_cell: "BeginX".into(),
                            from_part: FROM_PART_BEGIN,
                            to_sheet: 10,
                            to_cell: "Connections.X1".into(),
                            to_part: TO_PART_CONNECTION_BASE,
                        };
                        let ops = vec![DiagramOp::InsertConnect {
                            page_id: pid,
                            index: doc.pages[0].connects.len(),
                            connect: c,
                        }];
                        jw.append(&JournalRecord::Run { label: "conn".into(), ops: ops.clone() }).unwrap();
                        hist.run(&mut doc, "conn", ops);
                        applied_steps += 1;
                    } else {
                        let idx = rng.usize(doc.pages[0].connects.len());
                        let ops = vec![DiagramOp::RemoveConnect { page_id: pid, index: idx }];
                        jw.append(&JournalRecord::Run { label: "unconn".into(), ops: ops.clone() }).unwrap();
                        hist.run(&mut doc, "unconn", ops);
                        applied_steps += 1;
                    }
                }
                6 => {
                    // Set shape text.
                    if let Some(&sid) = doc.pages[0].top_level.get(rng.usize(doc.pages[0].top_level.len())) {
                        let ops = vec![DiagramOp::SetShapeText {
                            page_id: pid,
                            shape_id: sid,
                            text: Box::new(ShapeText::plain(format!("Text-{seed}-{step}"))),
                        }];
                        jw.append(&JournalRecord::Run { label: "txt".into(), ops: ops.clone() }).unwrap();
                        hist.run(&mut doc, "txt", ops);
                        applied_steps += 1;
                    }
                }
                7 => {
                    // Remove a non-seed shape if present.
                    if let Some(&sid) = doc.pages[0].top_level.iter().find(|&&id| id >= 100) {
                        let ops = vec![DiagramOp::RemoveShape { page_id: pid, shape_id: sid }];
                        jw.append(&JournalRecord::Run { label: "del".into(), ops: ops.clone() }).unwrap();
                        hist.run(&mut doc, "del", ops);
                        applied_steps += 1;
                    }
                }
                8 => {
                    // Undo.
                    if hist.undo(&mut doc).is_some() {
                        jw.append(&JournalRecord::Undo).unwrap();
                        applied_steps -= 1;
                    }
                }
                _ => {
                    // Redo.
                    if hist.redo(&mut doc).is_some() {
                        jw.append(&JournalRecord::Redo).unwrap();
                        applied_steps += 1;
                    }
                }
            }
        }

        // Check 1: Journal replay produces byte-exact .odiagram container!
        let jbytes = jw.into_inner();
        let replayed = replay(&base, &jbytes);
        assert_eq!(replayed.torn_bytes, 0, "seed {seed}: clean journal has 0 torn bytes");
        let live_bytes = write_diagram(&doc, None).unwrap();
        let replayed_bytes = write_diagram(&replayed.doc, None).unwrap();
        assert_eq!(live_bytes, replayed_bytes, "seed {seed}: journal replay byte-exactness");

        // Also check torn-tail tolerance on a subset of seeds.
        if seed < 50 && jbytes.len() > 8 {
            let mut torn = jbytes.clone();
            torn.extend_from_slice(&[0x10, 0x00, 0x00, 0x00, 0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02]);
            let r_torn = replay(&base, &torn);
            assert_eq!(r_torn.torn_bytes, 10);
            assert_eq!(write_diagram(&r_torn.doc, None).unwrap(), live_bytes);
        }

        // Check 2: Incremental recalc_dirty == full recalc_page after mutating shape 10.
        let mut inc_doc = doc.clone();
        let mut full_doc = doc.clone();
        let new_w = rng.f64_range(1.0, 4.0);
        let new_h = rng.f64_range(0.5, 3.0);
        for d in [&mut inc_doc, &mut full_doc] {
            if let Some(s) = d.pages[0].shape_mut(10) {
                s.xform.pin_x = rng.f64_range(1.0, 5.0);
                s.cells.insert("Width".into(), Cell::num(new_w, Unit::In));
                s.cells.insert("Height".into(), Cell::num(new_h, Unit::In));
            }
        }
        // Make sure both got the exact same PinX mutation.
        let px_sync = inc_doc.pages[0].shape(10).unwrap().xform.pin_x;
        full_doc.pages[0].shape_mut(10).unwrap().xform.pin_x = px_sync;
        recalc_page(&mut full_doc, 0);
        // Prime inc_doc from full state, then mutate again and run recalc_dirty.
        let mut inc_base = full_doc.clone();
        let mut full_after = full_doc.clone();
        let w2 = rng.f64_range(0.8, 3.8);
        let px2 = rng.f64_range(0.5, 6.0);
        for d in [&mut inc_base, &mut full_after] {
            let s = d.pages[0].shape_mut(10).unwrap();
            s.xform.pin_x = px2;
            s.xform.width = w2;
        }
        recalc_dirty(
            &mut inc_base,
            0,
            &[(10, "PinX".into()), (10, "Width".into()), (10, "Height".into())],
        );
        recalc_page(&mut full_after, 0);
        for sid in [10u32, 11, 12] {
            let a = inc_base.pages[0].shape(sid).unwrap();
            let b = full_after.pages[0].shape(sid).unwrap();
            assert!((a.xform.pin_x - b.xform.pin_x).abs() < 1e-9, "seed {seed} shape {sid} PinX");
            assert!((a.xform.width - b.xform.width).abs() < 1e-9, "seed {seed} shape {sid} Width");
            assert!((a.xform.height - b.xform.height).abs() < 1e-9, "seed {seed} shape {sid} Height");
        }

        // Check 3: Full undo restores exact base, full redo restores exact final doc.
        let final_snapshot = doc.clone();
        let mut undone = 0usize;
        while hist.undo(&mut doc).is_some() {
            undone += 1;
        }
        assert_eq!(undone, applied_steps, "seed {seed}: undo count matches applied_steps");
        assert_eq!(doc, base, "seed {seed}: full undo restores exact base");
        for _ in 0..undone {
            assert!(hist.redo(&mut doc).is_some(), "seed {seed}: redo step missing");
        }
        assert_eq!(doc, final_snapshot, "seed {seed}: full redo restores exact final state");
    }
}

/// Adversarial native `.odiagram` and `.ostencil` inputs: NaN/Inf, oversized counts,
/// truncated streams, corrupt CRCs, bad OPC paths, cyclic StyleSheets/BackPages,
/// and degree-99 NURBS. Zero panics allowed.
#[test]
fn adversarial_native_containers_never_panic() {
    // 1. Valid baseline diagram.
    let mut doc = Diagram::new();
    doc.pages[0].add_shape(Shape::new_rect(10, 1.0, 1.0, 2.0, 1.0));
    let good = write_diagram(&doc, Some(b"\x89PNG\r\n\x1a\nfake")).unwrap();
    assert_eq!(read_diagram(&good).unwrap(), doc);

    // 2. Truncated at every single byte offset -> Err, 0 panics.
    for cut in 0..good.len() {
        assert!(read_diagram(&good[..cut]).is_err(), "truncated at {cut} must fail");
    }

    // 3. Bit-flip CRC corruption inside payload -> Err, 0 panics.
    let mut flipped = good.clone();
    let mid = flipped.len() / 2;
    flipped[mid] ^= 0xFF;
    assert!(read_diagram(&flipped).is_err());

    // 4. Wrong DocKind rejected.
    let stencil_bytes = write_stencil(&builtin_stencils()[0]).unwrap();
    assert!(matches!(
        read_diagram(&stencil_bytes),
        Err(NativeError::WrongKind { expected: DocKind::Diagram, got: DocKind::Stencil })
    ));
    assert!(matches!(
        read_stencil(&good),
        Err(NativeError::WrongKind { expected: DocKind::Stencil, got: DocKind::Diagram })
    ));

    // 5. Hostile NaN / Infinity injected into PAGE chunk -> rejected before returning.
    for bad_float in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut cw = ContainerWriter::new(Vec::new(), DocKind::Diagram).unwrap();
        let mut mw = Writer::new();
        mw.u16(1);
        mw.str("bad");
        mw.str("t");
        for _ in 0..12 { mw.u32(0); }
        mw.str("f");
        mw.str("f");
        mw.var(0);
        mw.var(0);
        mw.var(0);
        mw.var(0);
        mw.u32(1);
        cw.add(CHUNK_DOC_META, &mw.into_bytes()).unwrap();

        let mut pw = Writer::new();
        pw.u16(1);
        pw.u32(1);
        pw.str("P1");
        pw.f64(bad_float); // hostile width_in
        pw.f64(8.5);
        cw.add(CHUNK_PAGE, &pw.into_bytes()).unwrap();
        let bad_bytes = cw.finish().unwrap();
        assert!(read_diagram(&bad_bytes).is_err(), "non-finite {bad_float:?} must fail");
    }

    // 6. Oversized varint count rejected before allocation (no OOM).
    {
        let mut cw = ContainerWriter::new(Vec::new(), DocKind::Diagram).unwrap();
        let mut mw = Writer::new();
        mw.u16(1);
        mw.str("huge");
        mw.str("t");
        for _ in 0..12 { mw.u32(0); }
        mw.str("f");
        mw.str("f");
        mw.var(u64::MAX); // absurd palette count
        cw.add(CHUNK_DOC_META, &mw.into_bytes()).unwrap();
        let huge_bytes = cw.finish().unwrap();
        assert!(read_diagram(&huge_bytes).is_err());
    }

    // 7. Bad opaque OPC paths rejected on write & read.
    for bad_path in ["", "/etc/passwd", "../escape.bin", "visio/../../evil", "visio\\back.bin"] {
        let mut d = Diagram::new();
        d.opaque_parts.push(OpaquePart {
            path: bad_path.into(),
            content_type: "application/octet-stream".into(),
            data: vec![1, 2, 3],
        });
        assert!(write_diagram(&d, None).is_err(), "bad path {bad_path:?} must be refused");
    }

    // 8. Cyclic StyleSheets + Cyclic BackPages + degree-99 NURBS terminate cleanly.
    let mut cyc = Diagram::new();
    cyc.style_sheets.push(StyleSheet {
        id: 1,
        name: "S1".into(),
        line_style: Some(2),
        fill_style: Some(2),
        text_style: Some(2),
        style: ShapeStyle::default(),
        cells: BTreeMap::new(),
    });
    cyc.style_sheets.push(StyleSheet {
        id: 2,
        name: "S2".into(),
        line_style: Some(1),
        fill_style: Some(1),
        text_style: Some(1),
        style: ShapeStyle::default(),
        cells: BTreeMap::new(),
    });
    let mut p2 = Page::new(2, "BackCycle");
    p2.is_background = true;
    p2.back_page = Some(1);
    cyc.pages[0].back_page = Some(2);
    cyc.pages.push(p2);

    let mut weird = Shape::new_rect(50, 1.0, 1.0, 2.0, 1.0);
    weird.style.line_style = Some(1);
    weird.style.fill_style = Some(1);
    weird.style.text_style = Some(1);
    weird.geoms = vec![GeomSection {
        ix: 0,
        rows: vec![
            GeomRow::MoveTo { x: 0.0, y: 0.0 },
            GeomRow::NurbsTo {
                x: 2.0,
                y: 1.0,
                a: 1.0,
                b: 1.0,
                c: 0.0,
                d: 1.0,
                degree: 99,
                x_rel: false,
                y_rel: false,
                pts: vec![],
            },
        ],
        ..Default::default()
    }];
    cyc.pages[0].add_shape(weird);

    let cyc_bytes = write_diagram(&cyc, None).unwrap();
    let mut cyc_rt = read_diagram(&cyc_bytes).unwrap();
    recalc_page(&mut cyc_rt, 0);
    let _ = resolve_style(&cyc_rt, cyc_rt.pages[0].shape(50).unwrap(), None);
    let mut budget = MAX_SHAPE_SEGMENTS;
    let vp = lower_section(&cyc_rt.pages[0].shape(50).unwrap().geoms[0], 2.0, 1.0, &mut budget);
    assert_eq!(vp.len(), 1);
    assert!(vp[0].steps.iter().any(|s| matches!(s, PathStep::LineTo(..))));

    let fonts = FixedFonts;
    let items = draw_page(&cyc_rt, 0, &fonts, &DrawOptions::default());
    assert!(!items.is_empty());
    let svg = write_page_svg(&cyc_rt, 0, &fonts, &DrawOptions::default());
    assert!(svg.contains("</svg>"));
}

#[test]
fn lazy_diagram_loads_pages_on_demand_and_reads_preview() {
    let mut doc = Diagram::new();
    for i in 2..=5u32 {
        let mut p = Page::new(i, format!("Page-{i}"));
        p.add_shape(Shape::new_rect(100 + i, i as f64, 1.0, 1.5, 1.0));
        doc.pages.push(p);
    }
    let thumb = b"\x89PNG\r\n\x1a\nPREVIEW_PAYLOAD";
    let bytes = write_diagram(&doc, Some(thumb)).unwrap();

    assert_eq!(read_preview(&bytes).unwrap().as_deref(), Some(&thumb[..]));
    let mut lazy = LazyDiagram::open(bytes).unwrap();
    assert_eq!(lazy.page_count(), 5);
    assert_eq!(lazy.load_page(3).unwrap().name, "Page-4");
    assert_eq!(lazy.into_diagram().unwrap(), doc);
}

#[test]
fn stencil_roundtrip_and_master_stylesheet_inheritance() {
    let stencils = builtin_stencils();
    assert!(stencils.len() >= 2);
    for st in &stencils {
        let raw = write_stencil(st).unwrap();
        let back = read_stencil(&raw).unwrap();
        assert_eq!(&back, st);
    }

    let mut doc = Diagram::new();
    // Base StyleSheet 1 sets fill, StyleSheet 2 sets stroke.
    doc.style_sheets.push(StyleSheet {
        id: 1,
        name: "FillBase".into(),
        style: ShapeStyle {
            fill: Some(Fill::Solid(Color::rgb(0x11, 0x22, 0x33))),
            ..Default::default()
        },
        cells: BTreeMap::from([("User.Tag".into(), Cell::str("from-style"))]),
        ..Default::default()
    });
    doc.style_sheets.push(StyleSheet {
        id: 2,
        name: "LineBase".into(),
        style: ShapeStyle {
            stroke: Some(Stroke { color: Some(Color::rgb(0xAA, 0xBB, 0xCC)), width_pt: 2.5, ..Default::default() }),
            ..Default::default()
        },
        ..Default::default()
    });

    let sid = instantiate_master(&mut doc, 0, &stencils[0].masters[0], 3.0, 4.0).unwrap();
    // Clear local fill/stroke on master & instance so style_sheet inheritance resolves them.
    let mid = doc.pages[0].shape(sid).unwrap().master_id.unwrap();
    if let Some(m) = doc.masters.iter_mut().find(|m| m.id == mid) {
        m.shapes[0].style.fill = None;
        m.shapes[0].style.stroke = None;
        m.shapes[0].cells.insert("User.Tag".into(), Cell::str("from-master"));
    }
    let sh = doc.pages[0].shape_mut(sid).unwrap();
    sh.style.fill = None;
    sh.style.stroke = None;
    sh.style.fill_style = Some(1);
    sh.style.line_style = Some(2);
    sh.cells.insert("User.Tag".into(), Cell::inherited());
    sh.cells.insert(
        "User.Deleted".into(),
        Cell { val: CellVal::Empty, unit: Unit::Num, formula: None, del: true, err: None },
    );

    let resolved = resolve_style(&doc, doc.pages[0].shape(sid).unwrap(), None);
    assert_eq!(resolved.fill, Fill::Solid(Color::rgb(0x11, 0x22, 0x33)));
    assert_eq!(resolved.stroke.width_pt, 2.5);
    assert_eq!(
        resolve_cell(&doc, doc.pages[0].shape(sid).unwrap(), "User.Tag", None).and_then(|c| c.val.as_str()),
        Some("from-master")
    );
    assert!(resolve_cell(&doc, doc.pages[0].shape(sid).unwrap(), "User.Deleted", None).is_none());
}

#[test]
fn svg_and_png_export_complex_diagram() {
    let mut doc = Diagram::new();
    // Background page with different height (bottom-left alignment test).
    let mut bg = Page::new(2, "TitleBlock");
    bg.is_background = true;
    bg.width_in = 11.0;
    bg.height_in = 2.0;
    let mut border = Shape::new_rect(1, 0.25, 0.25, 10.5, 1.5);
    border.style.fill = Some(Fill::Solid(Color::rgb(0xF8, 0xFA, 0xFC)));
    bg.add_shape(border);
    doc.pages[0].back_page = Some(2);
    doc.pages.push(bg);

    // Layers: 0 = visible+print, 1 = screen-only (no print), 2 = color override.
    doc.pages[0].layers = vec![
        Layer { id: 0, name: "Main".into(), ..Default::default() },
        Layer { id: 1, name: "Notes".into(), visible: true, print: false, ..Default::default() },
        Layer { id: 2, name: "Highlight".into(), color: Some(0xDC2626), ..Default::default() },
    ];

    // Linear gradient box with shadow & text.
    let mut s1 = Shape::new_rect(10, 1.0, 4.0, 2.5, 1.2);
    s1.style.fill = Some(Fill::Linear {
        angle_deg: 45.0,
        stops: vec![
            GradientStop { pos: 0.0, color: Color::rgb(0x25, 0x63, 0xEB) },
            GradientStop { pos: 1.0, color: Color::rgb(0x60, 0xA5, 0xFA) },
        ],
    });
    s1.style.shadow = Some(Shadow {
        color: Color::rgb(0, 0, 0),
        offset_x_in: 0.05,
        offset_y_in: -0.05,
        blur_pt: 2.0,
        opacity: 0.25,
    });
    s1.text = ShapeText::plain("Gateway");
    s1.layer_members = vec![0];

    // Radial gradient + flipped shape with text (must un-mirror text).
    let mut s2 = Shape::new_rect(11, 5.0, 4.0, 2.5, 1.2);
    s2.xform.flip_x = true;
    s2.style.fill = Some(Fill::Radial {
        cx: 0.5,
        cy: 0.5,
        radius: 0.6,
        stops: vec![
            GradientStop { pos: 0.0, color: Color::rgb(0xFF, 0xFF, 0xFF) },
            GradientStop { pos: 1.0, color: Color::rgb(0x16, 0xA3, 0x4A) },
        ],
    });
    s2.text = ShapeText::plain("Backend");

    // Analytical hatch shape on color-override layer.
    let mut s3 = Shape::new_rect(12, 1.0, 1.5, 2.0, 1.2);
    s3.style.fill = Some(Fill::Hatch {
        pattern: HatchPattern::Diag45,
        fg: Color::rgb(0x11, 0x11, 0x11),
        bg: Some(Color::rgb(0xFF, 0xFF, 0xEE)),
        spacing_in: 0.2,
    });
    s3.layer_members = vec![2];

    // Dashed connector with arrowheads.
    let mut conn = Shape::new_connector(13, 3.5, 4.6, 5.0, 4.6);
    if let Some(st) = conn.style.stroke.as_mut() {
        st.dash = DashPattern::Dash;
        st.begin_arrow = 10;
        st.end_arrow = 4;
        st.width_pt = 1.5;
    }

    // Screen-only note shape (should vanish when for_print = true).
    let mut note = Shape::new_rect(14, 8.0, 6.0, 2.0, 1.0);
    note.text = ShapeText::plain("DO NOT PRINT");
    note.layer_members = vec![1];

    // Construction guide (should vanish when for_print = true).
    let mut guide = Shape::new_rect(15, 0.0, 0.0, 1.0, 1.0);
    guide.kind = ShapeKind::Guide;
    guide.geoms = vec![GeomSection {
        ix: 0,
        rows: vec![GeomRow::InfiniteLine { x: 2.0, y: 0.0, a: 2.0, b: 8.0 }],
        ..Default::default()
    }];

    for sh in [s1, s2, s3, conn, note, guide] {
        doc.pages[0].add_shape(sh);
    }

    let fonts = FixedFonts;
    let screen_items = draw_page(&doc, 0, &fonts, &DrawOptions::default());
    assert!(screen_items.iter().any(|i| matches!(i, DrawItem::Text { plain_text, .. } if plain_text == "DO NOT PRINT")));
    let print_items = draw_page(&doc, 0, &fonts, &DrawOptions { for_print: true, ..Default::default() });
    assert!(!print_items.iter().any(|i| matches!(i, DrawItem::Text { plain_text, .. } if plain_text == "DO NOT PRINT")));

    let svg = write_page_svg(&doc, 0, &fonts, &DrawOptions { for_print: true, ..Default::default() });
    assert!(svg.starts_with("<?xml version=\"1.0\""));
    assert!(svg.contains("<linearGradient"));
    assert!(svg.contains("<radialGradient"));
    assert!(svg.contains("stroke-dasharray="));
    assert!(svg.contains("Gateway"));
    assert!(svg.contains("Backend"));
    assert!(!svg.contains("DO NOT PRINT"));
    assert!(svg.contains("</svg>"));

    #[cfg(feature = "png")]
    {
        use officina_diagram::png::{render_page_png, MAX_PNG_DIM};
        let png = render_page_png(&doc, 0, &fonts, &DrawOptions::default(), 72.0, |_| None, |_| None).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(&png[12..16], b"IHDR");
        let w = u32::from_be_bytes(png[16..20].try_into().unwrap());
        let h = u32::from_be_bytes(png[20..24].try_into().unwrap());
        assert_eq!(w, 792); // 11 in * 72 dpi
        assert_eq!(h, 612); // 8.5 in * 72 dpi
        assert!(png.windows(4).any(|c| c == b"IDAT"));
        assert!(png.ends_with(b"IEND\xae\x42\x60\x82"));

        // Huge page must clamp safely to <= MAX_PNG_DIM.
        let mut huge = Diagram::new();
        huge.pages[0].width_in = 500.0;
        huge.pages[0].height_in = 250.0;
        let clamped = render_page_png(&huge, 0, &fonts, &DrawOptions::default(), 96.0, |_| None, |_| None).unwrap();
        let cw = u32::from_be_bytes(clamped[16..20].try_into().unwrap());
        let ch = u32::from_be_bytes(clamped[20..24].try_into().unwrap());
        assert!(cw <= MAX_PNG_DIM && ch <= MAX_PNG_DIM);
        assert_eq!(cw, MAX_PNG_DIM);
    }
}

/// Explicit regression tests for every Phase D1 adversarial review finding.
#[test]
fn reviewer_findings_regressions() {
    use officina_diagram::geom::{clip_hatch_to_path, hit_test_page};
    use officina_diagram::ops::ungroup_shape_ops;
    use officina_diagram::shapesheet::{parse_formula, FormulaError};

    // 1. parse_pow respects MAX_FORMULA_DEPTH (no stack overflow on deep right-associative ^).
    let deep_pow = format!("{}1", "1^".repeat(200));
    assert_eq!(parse_formula(&deep_pow), Err(FormulaError::TooDeep));

    // 2. Exponential `&` concat across 30 shapes is capped at MAX_FORMULA_BYTES (no 1 GiB OOM).
    {
        let mut doc = Diagram::new();
        let mut s0 = Shape::new_rect(1, 0.0, 0.0, 1.0, 1.0);
        s0.cells.insert("User.S".into(), Cell::str("0123456789abcdef"));
        doc.pages[0].add_shape(s0);
        for i in 2..=30u32 {
            let mut s = Shape::new_rect(i, 0.0, 0.0, 1.0, 1.0);
            s.cells.insert(
                "User.S".into(),
                Cell {
                    val: CellVal::Str(String::new()),
                    unit: Unit::Str,
                    formula: Some(format!("Sheet.{}!User.S & Sheet.{}!User.S", i - 1, i - 1)),
                    del: false,
                    err: None,
                },
            );
            doc.pages[0].add_shape(s);
        }
        let stats = recalc_page(&mut doc, 0);
        assert!(stats.approximate > 0, "concat cap must trip FormulaError::TooLong");
        for s in &doc.pages[0].shapes {
            if let Some(c) = s.cells.get("User.S") {
                if let Some(txt) = c.val.as_str() {
                    assert!(txt.len() <= MAX_FORMULA_BYTES);
                }
            }
        }
    }

    // 3. Case-insensitive dependency graph (`WIDTH * 0.5`) + authoritative `s.xform.width`
    //    over pre-existing stale `s.cells["Width"]`.
    {
        let mut doc = Diagram::new();
        let mut s = Shape::new_rect(10, 0.0, 0.0, 4.0, 2.0);
        s.cells.insert("Width".into(), Cell::num(999.0, Unit::In)); // stale cached value
        s.cells.insert("LocPinX".into(), Cell::formula(0.0, Unit::In, "WIDTH * 0.5"));
        doc.pages[0].add_shape(s);

        let mut full = doc.clone();
        recalc_dirty(&mut doc, 0, &[(10, "Width".into())]);
        recalc_page(&mut full, 0);
        assert!((doc.pages[0].shape(10).unwrap().xform.loc_pin_x - 2.0).abs() < 1e-9);
        assert!((full.pages[0].shape(10).unwrap().xform.loc_pin_x - 2.0).abs() < 1e-9);
    }

    // 4. Extreme 1e18 coordinates in clip_hatch_to_path and GeomRow::Preset never panic/hang.
    {
        let mut budget = MAX_SHAPE_SEGMENTS;
        let rect_sec = GeomSection::unit_rect();
        let vps = lower_section(&rect_sec, 1e18, 1e18, &mut budget);
        let segs = clip_hatch_to_path(&vps[0], HatchPattern::Diag45, 0.25, 256);
        assert!(segs.len() <= 256);

        let mut budget2 = MAX_SHAPE_SEGMENTS;
        let preset_sec = GeomSection {
            ix: 0,
            rows: vec![GeomRow::Preset { name: "roundRect".into(), adj: vec![] }],
            ..Default::default()
        };
        let pv = lower_section(&preset_sec, 1e18, 1e18, &mut budget2);
        assert!(!pv.is_empty());
    }

    // 5. Native reader enforces MAX_OPAQUE_BYTES_PER_SHAPE on opaque_cells and rejects duplicate ShapeIds.
    {
        let mut doc = Diagram::new();
        let mut s = Shape::new_rect(1, 0.0, 0.0, 1.0, 1.0);
        // 100 opaque cells * 3,000 bytes each = ~300 KiB > MAX_OPAQUE_BYTES_PER_SHAPE (256 KiB).
        let payload = "x".repeat(3_000);
        for i in 0..100 {
            s.opaque_cells.insert(format!("Opaque.{i}"), Cell::str(payload.clone()));
        }
        doc.pages[0].add_shape(s);
        let bytes = write_diagram(&doc, None).unwrap();
        assert!(read_diagram(&bytes).is_err(), "oversized opaque_cells must be rejected");

        // Duplicate ShapeIds in wire stream rejected; unsorted unique ShapeIds sorted canonically.
        let mut d_unsorted = Diagram::new();
        d_unsorted.pages[0].shapes.push(Shape::new_rect(20, 0.0, 0.0, 1.0, 1.0));
        d_unsorted.pages[0].shapes.push(Shape::new_rect(10, 0.0, 0.0, 1.0, 1.0));
        d_unsorted.pages[0].top_level = vec![20, 10];
        let raw_unsorted = write_diagram(&d_unsorted, None).unwrap();
        let rt = read_diagram(&raw_unsorted).unwrap();
        assert_eq!(rt.pages[0].shapes.iter().map(|s| s.id).collect::<Vec<_>>(), vec![10, 20]);

        let mut d_dup = Diagram::new();
        d_dup.pages[0].shapes.push(Shape::new_rect(10, 0.0, 0.0, 1.0, 1.0));
        d_dup.pages[0].shapes.push(Shape::new_rect(10, 1.0, 1.0, 1.0, 1.0));
        d_dup.pages[0].top_level = vec![10];
        let raw_dup = write_diagram(&d_dup, None).unwrap();
        assert!(read_diagram(&raw_dup).is_err(), "duplicate ShapeIds must be rejected");
    }

    // 6a. Ungroup angle under reflection (flip_x = true): angle becomes group.angle - child.angle.
    {
        let mut doc = Diagram::new();
        let pid = doc.pages[0].id;
        let mut g = Shape::new_rect(1, 0.0, 0.0, 4.0, 4.0);
        g.kind = ShapeKind::Group;
        g.xform.flip_x = true;
        g.xform.angle = 0.5;
        g.children = vec![2];
        let mut c = Shape::new_rect(2, 1.0, 1.0, 1.0, 1.0);
        c.xform.angle = 0.2;
        doc.pages[0].shapes = vec![g, c];
        doc.pages[0].top_level = vec![1];
        let ops = ungroup_shape_ops(&doc, pid, 1).unwrap();
        let mut hist = History::new();
        hist.run(&mut doc, "ungroup", ops);
        let child = doc.pages[0].shape(2).unwrap();
        assert!((child.xform.angle - 0.3).abs() < 1e-9, "got {}", child.xform.angle);
        assert!(child.xform.flip_x);
    }

    // 6b. Foreign image shape with empty geoms is hit-testable inside (0..w, 0..h).
    {
        let mut page = Page::new(1, "Images");
        let mut img = Shape::new_rect(5, 2.0, 3.0, 2.0, 1.5);
        img.kind = ShapeKind::Foreign { media: Some(1) };
        img.geoms.clear();
        page.add_shape(img);
        let hit = hit_test_page(&page, 3.0, 3.75, 96.0).expect("Foreign image must hit");
        assert_eq!(hit.shape_id, 5);
        assert!(!hit.hit_stroke);
        assert!(hit_test_page(&page, 1.0, 1.0, 96.0).is_none());
    }
}
