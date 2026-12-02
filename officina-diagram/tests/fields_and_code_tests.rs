//! Wave 4 Track 1 integration tests:
//! 1. Live dynamic `<fld>` text fields (`resolve_shape_fields`, `draw_page_in_viewport`, `recalc_page`).
//! 2. Extended ShapeSheet Visio functions (`THEMEVAL`, `THEMEGUARD`, `RGB`, `HSL`, `PNT`/`PNTX`/`PNTY`/`PAR`/`LOCTOPAR`/`PARTOLOC`).
//! 3. Clean-room Mermaid and Graphviz DOT serializers (`code_export`).

use std::f64::consts::FRAC_PI_2;

use officina_diagram::code_export::{
    export_page_dot, export_page_dot_with_options, export_page_mermaid,
    export_page_mermaid_with_options, DotExportOptions, FlowDirection, MermaidExportOptions,
    MAX_CODE_EXPORT_BYTES,
};
use officina_diagram::draw::{draw_page, draw_page_in_viewport, DrawItem, DrawOptions};
use officina_diagram::model::{
    Cell, CellVal, CharStyle, Color, Connect, DashPattern, Diagram, Fill, GeomRow, GeomSection,
    GradientStop, Layer, Page, ParaStyle, PropType, Shape, ShapeKind, ShapeProperty, ShapeText,
    Stroke, StructureKind, TextField, TextRun, Theme, Xform2D, FROM_PART_BEGIN, FROM_PART_END,
    MAX_FIELDS_PER_SHAPE, MAX_TEXT_PER_SHAPE, TO_PART_WHOLE_SHAPE,
};
use officina_diagram::shapesheet::{
    eval_expr, parse_formula, recalc_dirty, recalc_page, resolve_shape_fields, FormulaError,
};
use officina_diagram::stencils::{find_builtin_stencil, instantiate_master};
use officina_diagram::units::Unit;
use officina_text::layout::FixedFonts;

fn make_field_text(parts: Vec<(&str, Option<u32>)>, fields: Vec<(&str, &str, &str)>) -> ShapeText {
    let runs = parts
        .into_iter()
        .map(|(text, field_ix)| TextRun {
            text: text.to_string(),
            char_ix: 0,
            para_ix: 0,
            field_ix,
        })
        .collect();
    let fields = fields
        .into_iter()
        .enumerate()
        .map(|(ix, (formula, format, cached))| TextField {
            ix: ix as u32,
            formula: formula.to_string(),
            format: format.to_string(),
            cached: cached.to_string(),
        })
        .collect();
    ShapeText {
        runs,
        char_styles: vec![CharStyle::default()],
        para_styles: vec![ParaStyle::default()],
        tabs: Vec::new(),
        fields,
        xform: None,
    }
}

fn find_drawn_text(items: &[DrawItem], shape_id: u32) -> Option<String> {
    items.iter().find_map(|item| match item {
        DrawItem::Text {
            shape_id: sid,
            plain_text,
            ..
        } if *sid == shape_id => Some(plain_text.clone()),
        _ => None,
    })
}

fn connect_shapes(page: &mut Page, conn_id: u32, src: u32, dst: u32) {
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

// ── 1. Live Dynamic Text Fields (`<fld>`) ────────────────────────────────────

#[test]
fn live_fields_page_number_count_reorder_and_background_title_block() {
    let mut doc = Diagram::new();
    doc.title = "Atrium Core Spec".into();

    // Background page with a title block shape containing PageName, PageNumber, NumberOfPages,
    // DocumentTitle, and its own Shape Data `Prop.Dept`.
    let mut bg = Page::new(100, "Master Title Block");
    bg.is_background = true;
    let mut tb = Shape::new_rect(10, 0.5, 0.5, 10.0, 0.8);
    tb.properties.push(ShapeProperty {
        name: "Dept".into(),
        label: "Department Name".into(),
        prop_type: PropType::String,
        value: "Platform".into(),
        ..Default::default()
    });
    tb.text = make_field_text(
        vec![
            ("", Some(0)),
            (" | ", None),
            ("", Some(1)),
            (" | Page ", None),
            ("", Some(2)),
            (" of ", None),
            ("", Some(3)),
            (" [", None),
            ("", Some(4)),
            ("]", None),
        ],
        vec![
            ("DocumentTitle", "", "stale-doc"),
            ("PageName", "", "stale-page"),
            ("PageNumber", "", "99"),
            ("NumberOfPages", "", "99"),
            ("Prop.Department Name", "", "stale-dept"),
        ],
    );
    bg.add_shape(tb);

    let mut fg1 = Page::new(1, "Overview");
    fg1.back_page = Some(100);
    let mut fg2 = Page::new(2, "Architecture");
    fg2.back_page = Some(100);
    let mut fg3 = Page::new(3, "Deployment");
    fg3.back_page = Some(100);

    // Put a foreground shape on fg2 referencing PageNumber / NumberOfPages directly.
    let mut fg_badge = Shape::new_rect(20, 2.0, 3.0, 3.0, 1.0);
    fg_badge.text = make_field_text(
        vec![("Sheet ", None), ("", Some(0)), ("/", None), ("", Some(1))],
        vec![("PageNumber", "", "0"), ("NumberOfPages", "", "0")],
    );
    fg2.add_shape(fg_badge);

    // Deliberately place the background page in the middle of `doc.pages` so 1-based foreground
    // indexing MUST skip background pages!
    doc.pages = vec![fg1, bg, fg2, fg3];

    let opts = DrawOptions::default();

    // Render fg1 (index 0 -> foreground #1 of 3).
    let items_fg1 = draw_page_in_viewport(&doc, 0, &FixedFonts, &opts, None, None);
    assert_eq!(
        find_drawn_text(&items_fg1, 10).as_deref(),
        Some("Atrium Core Spec | Overview | Page 1 of 3 [Platform]")
    );

    // Render fg2 (index 2 -> foreground #2 of 3, skipping bg at index 1!).
    let items_fg2 = draw_page_in_viewport(&doc, 2, &FixedFonts, &opts, None, None);
    assert_eq!(
        find_drawn_text(&items_fg2, 10).as_deref(),
        Some("Atrium Core Spec | Architecture | Page 2 of 3 [Platform]")
    );
    assert_eq!(find_drawn_text(&items_fg2, 20).as_deref(), Some("Sheet 2/3"));

    // Render fg3 (index 3 -> foreground #3 of 3).
    let items_fg3 = draw_page(&doc, 3, &FixedFonts, &opts);
    assert_eq!(
        find_drawn_text(&items_fg3, 10).as_deref(),
        Some("Atrium Core Spec | Deployment | Page 3 of 3 [Platform]")
    );

    // Reorder foreground pages: move fg3 to front & add a 4th foreground page.
    let p_deploy = doc.pages.remove(3);
    doc.pages.insert(0, p_deploy);
    let mut fg4 = Page::new(4, "Appendix");
    fg4.back_page = Some(100);
    doc.pages.push(fg4);
    // Order is now: [Deployment(0), Overview(1), BG(2), Architecture(3), Appendix(4)] -> 4 fg pages.
    let items_deploy = draw_page(&doc, 0, &FixedFonts, &opts);
    assert_eq!(
        find_drawn_text(&items_deploy, 10).as_deref(),
        Some("Atrium Core Spec | Deployment | Page 1 of 4 [Platform]")
    );
    let items_arch = draw_page(&doc, 3, &FixedFonts, &opts);
    assert_eq!(
        find_drawn_text(&items_arch, 10).as_deref(),
        Some("Atrium Core Spec | Architecture | Page 3 of 4 [Platform]")
    );
    assert_eq!(find_drawn_text(&items_arch, 20).as_deref(), Some("Sheet 3/4"));

    // Calling recalc_page on Architecture (idx 3) updates its cached fields in-place.
    recalc_page(&mut doc, 3);
    let cached_badge = doc.pages[3].shape(20).unwrap().text.plain_string();
    assert_eq!(cached_badge, "Sheet 3/4");
}

#[test]
fn live_fields_prop_user_geometry_and_fallback_safety() {
    let mut doc = Diagram::new();
    let mut s = Shape::new_rect(1, 2.0, 3.0, 4.0, 2.5);
    // PinX = 2.0 + 2.0 = 4.0, PinY = 3.0 + 1.25 = 4.25
    s.properties.push(ShapeProperty {
        name: "Owner".into(),
        label: "Service Owner".into(),
        prop_type: PropType::String,
        value: "Alice".into(),
        ..Default::default()
    });
    s.cells.insert("User.Tier".into(), Cell::str("Gold"));
    s.text = make_field_text(
        vec![
            ("Owner=", None),
            ("", Some(0)),
            (" (", None),
            ("", Some(1)),
            (") Tier=", None),
            ("", Some(2)),
            (" Size=", None),
            ("", Some(3)),
            ("x", None),
            ("", Some(4)),
            (" @(", None),
            ("", Some(5)),
            (",", None),
            ("", Some(6)),
            (") Missing=", None),
            ("", Some(7)),
            (" BadIx=", None),
            ("fallback-run", Some(999)),
        ],
        vec![
            ("Prop.Owner", "", "stale"),
            ("Prop.Service Owner", "", "stale"),
            ("User.Tier", "", "stale"),
            ("Width", "", "0"),
            ("Height", "0.00", "0"),
            ("PinX", "", "0"),
            ("PinY", "", "0"),
            ("Prop.DoesNotExist", "", "cached-ok"),
        ],
    );
    doc.pages[0].add_shape(s);

    let resolved = resolve_shape_fields(&doc, 0, doc.pages[0].shape(1).unwrap());
    assert_eq!(
        resolved.plain_string(),
        "Owner=Alice (Alice) Tier=Gold Size=4x2.50 @(4,4.25) Missing=cached-ok BadIx=fallback-run"
    );

    // Mutate Shape Data live -> `draw_page` reflects the change immediately without recalc!
    doc.pages[0].shape_mut(1).unwrap().properties[0].value = "Bob".into();
    doc.pages[0].shape_mut(1).unwrap().xform.width = 6.0;
    doc.pages[0]
        .shape_mut(1)
        .unwrap()
        .cells
        .insert("User.Tier".into(), Cell::str("Platinum"));

    let items = draw_page(&doc, 0, &FixedFonts, &DrawOptions::default());
    assert_eq!(
        find_drawn_text(&items, 1).as_deref(),
        Some("Owner=Bob (Bob) Tier=Platinum Size=6x2.50 @(4,4.25) Missing=cached-ok BadIx=fallback-run")
    );

    // `recalc_page` persists live field updates into `field.cached` while keeping formulas intact.
    recalc_page(&mut doc, 0);
    let shape_after = doc.pages[0].shape(1).unwrap();
    assert_eq!(shape_after.text.fields[0].cached, "Bob");
    assert_eq!(shape_after.text.fields[0].formula, "Prop.Owner");
    assert_eq!(shape_after.text.fields[7].cached, "cached-ok");
}

#[test]
fn live_fields_enforce_max_text_per_shape_and_utf8_boundaries() {
    let mut doc = Diagram::new();
    let mut s = Shape::new_rect(1, 0.0, 0.0, 2.0, 1.0);
    // Multi-byte UTF-8 property value repeated across multiple field runs exceeding 256 KiB.
    let big_utf8 = "é🚀漢字".repeat(8_000); // ~88 KiB per field
    s.properties.push(ShapeProperty {
        name: "Big".into(),
        value: big_utf8,
        ..Default::default()
    });
    s.text = make_field_text(
        vec![
            ("", Some(0)),
            ("", Some(0)),
            ("", Some(0)),
            ("", Some(0)),
            ("", Some(0)),
        ],
        vec![("Prop.Big", "", "")],
    );
    // Also add > MAX_FIELDS_PER_SHAPE extra fields to ensure bounded evaluation.
    for i in 1..=(MAX_FIELDS_PER_SHAPE + 20) as u32 {
        s.text.fields.push(TextField {
            ix: i,
            formula: "PageNumber".into(),
            format: String::new(),
            cached: "old".into(),
        });
    }
    doc.pages[0].add_shape(s);

    let resolved = resolve_shape_fields(&doc, 0, doc.pages[0].shape(1).unwrap());
    let plain = resolved.plain_string();
    assert!(
        plain.len() <= MAX_TEXT_PER_SHAPE,
        "resolved field text {} exceeded MAX_TEXT_PER_SHAPE {}",
        plain.len(),
        MAX_TEXT_PER_SHAPE
    );
    assert!(!plain.is_empty());
    // Extra fields beyond MAX_FIELDS_PER_SHAPE remain untouched (bounded).
    assert_eq!(resolved.fields[MAX_FIELDS_PER_SHAPE + 5].cached, "old");

    // Regression: a run pointing at a field past MAX_FIELDS_PER_SHAPE with huge cached text
    // (> 64 KiB / > MAX_TEXT_PER_SHAPE) must detach `field_ix` so `plain_string()` and `draw_page`
    // cannot pull in untruncated cached text past `MAX_TEXT_PER_SHAPE`.
    let mut s2 = Shape::new_rect(2, 0.0, 0.0, 2.0, 1.0);
    let mut fields2 = Vec::with_capacity(MAX_FIELDS_PER_SHAPE + 2);
    for i in 0..MAX_FIELDS_PER_SHAPE as u32 {
        fields2.push(TextField {
            ix: i,
            formula: "PageNumber".into(),
            format: String::new(),
            cached: "1".into(),
        });
    }
    let extra_ix = (MAX_FIELDS_PER_SHAPE + 1) as u32;
    fields2.push(TextField {
        ix: extra_ix,
        formula: "PageName".into(),
        format: String::new(),
        cached: "Z".repeat(300_000),
    });
    s2.text = ShapeText {
        runs: vec![
            TextRun { text: "OK:".into(), char_ix: 0, para_ix: 0, field_ix: None },
            TextRun { text: String::new(), char_ix: 0, para_ix: 0, field_ix: Some(extra_ix) },
        ],
        char_styles: vec![CharStyle::default()],
        para_styles: vec![ParaStyle::default()],
        tabs: Vec::new(),
        fields: fields2,
        xform: None,
    };
    doc.pages[0].add_shape(s2);

    let resolved2 = resolve_shape_fields(&doc, 0, doc.pages[0].shape(2).unwrap());
    assert_eq!(resolved2.runs[1].field_ix, None);
    let plain2 = resolved2.plain_string();
    assert!(plain2.len() <= MAX_TEXT_PER_SHAPE);
    assert_eq!(plain2, "OK:");

    let drawn2 = draw_page(&doc, 0, &FixedFonts, &DrawOptions::default());
    let drawn_txt2 = find_drawn_text(&drawn2, 2).unwrap();
    assert!(drawn_txt2.len() <= MAX_TEXT_PER_SHAPE);
    assert_eq!(drawn_txt2, "OK:");
}

#[test]
fn shapesheet_format_edge_cases_long_decimals_and_large_numbers() {
    let mut doc = Diagram::new();
    doc.pages[0].add_shape(Shape::new_rect(1, 0.0, 0.0, 2.0, 1.0));
    let eval = |f: &str| eval_expr(&doc, 0, 1, &parse_formula(f).unwrap()).unwrap();

    // >8 decimal places must not leak trailing zeros into suffix or break `%` detection.
    assert_eq!(
        eval("FORMAT(0.123456789123, \"0.0000000000%\")"),
        CellVal::Str("12.34567891%".into())
    );
    // Overflow on `* 100.0` must never emit `"inf%"` or saturate to `i64::MAX`.
    assert_eq!(eval("FORMAT(1e308, \"0.0%\")"), CellVal::Str(String::new()));
    assert_eq!(eval("FORMAT(1e308, \"0%\")"), CellVal::Str(String::new()));
    // Large finite integer beyond 1e15 must not saturate to `i64::MAX` (`9223372036854775807`).
    let large = eval("FORMAT(1e20, \"0\")");
    assert_eq!(large, CellVal::Str("100000000000000000000".into()));
}

// ── 2. Extended ShapeSheet Functions ─────────────────────────────────────────

#[test]
fn shapesheet_themeval_themeguard_rgb_hsl_functions() {
    let mut doc = Diagram::new();
    doc.theme = Theme {
        name: "Solar".into(),
        colors: [
            0x111111, // 0: dk1 (FontColor)
            0xFEFEFE, // 1: lt1 (BackgroundColor)
            0x222222, // 2: dk2 (LineColor)
            0xEEEEEE, // 3: lt2
            0xAA1100, // 4: accent1 (FillColor)
            0xBB2200, // 5: accent2
            0xCC3300, // 6: accent3
            0xDD4400, // 7: accent4
            0xEE5500, // 8: accent5
            0xFF6600, // 9: accent6
            0x0044FF, // 10: hlink
            0x8800FF, // 11: folHlink
        ],
        major_font: "Space Grotesk".into(),
        minor_font: "IBM Plex Sans".into(),
    };
    let s = Shape::new_rect(1, 0.0, 0.0, 2.0, 1.0);
    doc.pages[0].add_shape(s);

    let eval = |f: &str| eval_expr(&doc, 0, 1, &parse_formula(f).unwrap()).unwrap();

    assert_eq!(eval("THEMEVAL(\"FillColor\")"), CellVal::Num(0xAA1100 as f64));
    assert_eq!(eval("THEMEVAL(\"LineColor\", 0)"), CellVal::Num(0x222222 as f64));
    assert_eq!(eval("THEMEVAL(\"FontColor\")"), CellVal::Num(0x111111 as f64));
    assert_eq!(eval("THEMEVAL(\"BackgroundColor\")"), CellVal::Num(0xFEFEFE as f64));
    assert_eq!(eval("THEMEVAL(\"AccentColor1\")"), CellVal::Num(0xAA1100 as f64));
    assert_eq!(eval("THEMEVAL(\"AccentColor2\")"), CellVal::Num(0xBB2200 as f64));
    assert_eq!(eval("THEMEVAL(\"AccentColor3\")"), CellVal::Num(0xCC3300 as f64));
    assert_eq!(eval("THEMEVAL(\"AccentColor4\")"), CellVal::Num(0xDD4400 as f64));
    assert_eq!(eval("THEMEVAL(\"AccentColor5\")"), CellVal::Num(0xEE5500 as f64));
    assert_eq!(eval("THEMEVAL(\"AccentColor6\")"), CellVal::Num(0xFF6600 as f64));
    assert_eq!(eval("THEMEVAL(\"AccentColor\", 7)"), CellVal::Num(0xDD4400 as f64));
    assert_eq!(eval("THEMEVAL(\"MajorFont\")"), CellVal::Str("Space Grotesk".into()));
    assert_eq!(eval("THEMEVAL(\"UnknownKey\", RGB(1, 2, 3))"), CellVal::Num(0x010203 as f64));
    assert_eq!(eval("THEMEGUARD(THEMEVAL(\"AccentColor4\"))"), CellVal::Num(0xDD4400 as f64));

    // RGB clamping & packing.
    assert_eq!(eval("RGB(255, 128, 0)"), CellVal::Num(0xFF8000 as f64));
    assert_eq!(eval("RGB(300, -10, 15.6)"), CellVal::Num(0xFF0010 as f64));

    // Visio HSL (hue 0..255, sat 0..240, lum 0..240).
    assert_eq!(eval("HSL(0, 240, 120)"), CellVal::Num(0xFF0000 as f64));   // pure red
    assert_eq!(eval("HSL(85, 240, 120)"), CellVal::Num(0x00FF00 as f64));  // pure green
    assert_eq!(eval("HSL(170, 240, 120)"), CellVal::Num(0x0000FF as f64)); // pure blue
    assert_eq!(eval("HSL(0, 0, 240)"), CellVal::Num(0xFFFFFF as f64));     // white
    assert_eq!(eval("HSL(0, 0, 0)"), CellVal::Num(0x000000 as f64));       // black
    assert_eq!(eval("HSL(255, 240, 120)"), CellVal::Num(0xFF0000 as f64)); // hue wrap
}

#[test]
fn shapesheet_point_par_loctopar_partoloc_with_rotation_and_groups() {
    let mut doc = Diagram::new();

    // Top-level Shape 10: bottom-left (2, 3), size 4x2, rotated 90° CCW about center (4, 4).
    let mut s10 = Shape::new_rect(10, 2.0, 3.0, 4.0, 2.0);
    s10.xform.angle = FRAC_PI_2;
    doc.pages[0].add_shape(s10);

    // Top-level Shape 11: plain box at (1, 1), size 2x2.
    let s11 = Shape::new_rect(11, 1.0, 1.0, 2.0, 2.0);
    doc.pages[0].add_shape(s11);

    // Group 20 at bottom-left (10, 20), size 5x5, containing child Shape 21 at local (1, 2), size 2x1.
    let mut grp = Shape::new_rect(20, 10.0, 20.0, 5.0, 5.0);
    grp.kind = ShapeKind::Group;
    grp.children = vec![21];
    doc.pages[0].add_shape(grp);

    let child = Shape::new_rect(21, 1.0, 2.0, 2.0, 1.0);
    doc.pages[0].shapes.push(child); // child of group 20, NOT top-level

    let eval_f64 = |sid: u32, f: &str| {
        eval_expr(&doc, 0, sid, &parse_formula(f).unwrap())
            .unwrap()
            .as_f64()
            .unwrap()
    };

    // PNT / PNTX / PNTY.
    assert!((eval_f64(10, "PNTX(PNT(3.5, 7.25))") - 3.5).abs() < 1e-9);
    assert!((eval_f64(10, "PNTY(PNT(3.5, 7.25))") - 7.25).abs() < 1e-9);

    // PAR on rotated Shape 10: local (4, 1) is +2 along local X from center (2, 1).
    // Rotated 90° CCW around Pin (4, 4) -> page (4, 6).
    assert!((eval_f64(10, "PNTX(PAR(PNT(4, 1)))") - 4.0).abs() < 1e-9);
    assert!((eval_f64(10, "PNTY(PAR(PNT(4, 1)))") - 6.0).abs() < 1e-9);

    // LOCTOPAR from Shape 10 local -> Shape 11 parent (page coords).
    assert!((eval_f64(11, "PNTX(LOCTOPAR(PNT(4, 1), Sheet.10!EventXFMod, EventXFMod))") - 4.0).abs() < 1e-9);
    assert!((eval_f64(11, "PNTY(LOCTOPAR(PNT(4, 1), Sheet.10!EventXFMod, EventXFMod))") - 6.0).abs() < 1e-9);

    // PARTOLOC inverse: page (4, 6) in Shape 11's parent -> Shape 10 local (4, 1).
    assert!((eval_f64(11, "PNTX(PARTOLOC(PNT(4, 6), EventXFMod, Sheet.10!EventXFMod))") - 4.0).abs() < 1e-9);
    assert!((eval_f64(11, "PNTY(PARTOLOC(PNT(4, 6), EventXFMod, Sheet.10!EventXFMod))") - 1.0).abs() < 1e-9);

    // Nested Group child 21: local (0, 0) -> Group 20 local (1, 2) -> Page (11, 22).
    assert!((eval_f64(21, "PNTX(PAR(PNT(0, 0)))") - 1.0).abs() < 1e-9);
    assert!((eval_f64(21, "PNTY(PAR(PNT(0, 0)))") - 2.0).abs() < 1e-9);
    assert!((eval_f64(11, "PNTX(LOCTOPAR(PNT(0, 0), Sheet.21!PinX, PinX))") - 11.0).abs() < 1e-9);
    assert!((eval_f64(11, "PNTY(LOCTOPAR(PNT(0, 0), Sheet.21!PinX, PinX))") - 22.0).abs() < 1e-9);
    assert!((eval_f64(11, "PNTX(PARTOLOC(PNT(11, 22), PinX, Sheet.21!PinX))") - 0.0).abs() < 1e-9);
    assert!((eval_f64(11, "PNTY(PARTOLOC(PNT(11, 22), PinX, Sheet.21!PinX))") - 0.0).abs() < 1e-9);

    // Reactive incremental recalculation tracks LOCTOPAR dependencies when Shape 10 moves.
    doc.pages[0]
        .shape_mut(11)
        .unwrap()
        .cells
        .insert(
            "User.TrackedX".into(),
            Cell::formula(0.0, Unit::In, "PNTX(LOCTOPAR(PNT(2, 1), Sheet.10!PinX, PinX))"),
        );
    recalc_page(&mut doc, 0);
    assert!((doc.pages[0].shape(11).unwrap().cells["User.TrackedX"].val.as_f64().unwrap() - 4.0).abs() < 1e-9);

    doc.pages[0].shape_mut(10).unwrap().xform.pin_x = 9.0;
    recalc_dirty(&mut doc, 0, &[(10, "PinX".into())]);
    assert!((doc.pages[0].shape(11).unwrap().cells["User.TrackedX"].val.as_f64().unwrap() - 9.0).abs() < 1e-9);
}

#[test]
fn shapesheet_guards_cycles_depth_fuel_and_non_finite() {
    let mut doc = Diagram::new();
    let mut s1 = Shape::new_rect(1, 0.0, 0.0, 1.0, 1.0);
    s1.cells.insert("User.A".into(), Cell::formula(1.0, Unit::Num, "User.B + 1"));
    s1.cells.insert("User.B".into(), Cell::formula(2.0, Unit::Num, "User.A + 1"));
    doc.pages[0].add_shape(s1);

    // Cycle detection terminates cleanly and reports cycles.
    let stats = recalc_page(&mut doc, 0);
    assert_eq!(stats.cycles, 2);

    // AST depth limit rejected.
    let deep = format!("{}1{}", "(".repeat(80), ")".repeat(80));
    assert_eq!(parse_formula(&deep), Err(FormulaError::TooDeep));

    // Formula byte-length limit rejected.
    let too_long = "1+".repeat(3_000);
    assert_eq!(parse_formula(&too_long), Err(FormulaError::TooLong));

    // Evaluation fuel budget rejected cleanly (build an AST with > 4_096 nodes).
    let mut big_args = Vec::with_capacity(5_000);
    for _ in 0..5_000 {
        big_args.push(officina_diagram::shapesheet::Expr::Num(1.0));
    }
    let big_call = officina_diagram::shapesheet::Expr::Call {
        name: "MAX".into(),
        args: big_args,
    };
    assert_eq!(eval_expr(&doc, 0, 1, &big_call), Err(FormulaError::BudgetExceeded));

    // Non-finite errors rejected cleanly across math, color, and point functions.
    for bad in [
        "1 / 0",
        "SQRT(-4)",
        "RGB(1 / 0, 0, 0)",
        "HSL(1 / 0, 120, 120)",
        "PNT(1 / 0, 2)",
        "PNTX(PNT(SQRT(-1), 0))",
    ] {
        let expr = parse_formula(bad).unwrap();
        assert_eq!(eval_expr(&doc, 0, 1, &expr), Err(FormulaError::NonFinite), "expected NonFinite for `{bad}`");
    }

    // Non-finite shape xform rejected cleanly by PAR / PARTOLOC.
    let mut s_bad = Shape::new_rect(2, 0.0, 0.0, 1.0, 1.0);
    s_bad.xform = Xform2D {
        pin_x: f64::NAN,
        ..Xform2D::default()
    };
    doc.pages[0].add_shape(s_bad);
    let expr_par = parse_formula("PNTX(PAR(PNT(1, 1)))").unwrap();
    assert_eq!(eval_expr(&doc, 0, 2, &expr_par), Err(FormulaError::NonFinite));
}

// ── 3. Clean-Room Mermaid & Graphviz DOT Serializers ─────────────────────────

#[test]
fn mermaid_and_dot_export_multi_shape_containers_connectors_and_escaping() {
    let mut doc = Diagram::new();
    doc.pages[0].name = "Checkout \"Flow\"\nV1".into();

    // Hidden layer & guide shape should be excluded cleanly.
    doc.pages[0].layers.push(Layer {
        id: 1,
        name: "Hidden".into(),
        visible: false,
        ..Default::default()
    });
    let mut hidden = Shape::new_rect(90, 0.0, 0.0, 1.0, 1.0);
    hidden.text = ShapeText::plain("Secret Hidden Node");
    hidden.layer_members = vec![1];
    doc.pages[0].add_shape(hidden);

    let mut guide = Shape::new_rect(91, 0.0, 0.0, 1.0, 1.0);
    guide.kind = ShapeKind::Guide;
    guide.text = ShapeText::plain("Alignment Guide");
    doc.pages[0].add_shape(guide);

    // Outer Swimlane pool containing a Container, which contains Flowchart shapes.
    let mut swimlane = Shape::new_rect(1, 0.5, 0.5, 9.0, 6.0);
    swimlane.text = ShapeText::plain("Backend Pool \"Core\"");
    swimlane.structure.kind = StructureKind::Swimlane {
        horizontal: true,
        header_in: 0.4,
    };
    swimlane.structure.members = vec![2, 6];
    doc.pages[0].add_shape(swimlane);

    let mut container = Shape::new_rect(2, 1.0, 1.0, 6.0, 4.5);
    container.text = ShapeText::plain("API Tier [v2] {prod}");
    container.structure.kind = StructureKind::Container {
        margin_in: 0.25,
        lock_membership: false,
    };
    container.structure.members = vec![3, 4, 5];
    container.style.fill = Some(Fill::Solid(Color::rgb(0xF8, 0xFA, 0xFC)));
    doc.pages[0].add_shape(container);

    // Node 3: Rounded / Terminator shape with live `<fld>` label + solid fill.
    let flowchart = find_builtin_stencil("Flowchart").unwrap();
    let term_master = flowchart.masters.iter().find(|m| m.name == "Terminator").unwrap();
    let n3_id = instantiate_master(&mut doc, 0, term_master, 2.0, 4.5).unwrap();
    // Remap to deterministic shapes for readable assertions by setting properties & fill.
    {
        let s3 = doc.pages[0].shape_mut(n3_id).unwrap();
        s3.properties.push(ShapeProperty {
            name: "Stage".into(),
            value: "Ingress".into(),
            ..Default::default()
        });
        s3.text = make_field_text(
            vec![("Start ", None), ("", Some(0))],
            vec![("Prop.Stage", "", "stale")],
        );
        s3.style.fill = Some(Fill::Solid(Color::rgb(0xDB, 0xEA, 0xFE)));
        s3.style.stroke = Some(Stroke {
            color: Some(Color::rgb(0x1D, 0x4E, 0xD8)),
            width_pt: 1.0,
            ..Default::default()
        });
    }
    // Put n3 inside container instead of placeholder id 3.
    doc.pages[0].shape_mut(2).unwrap().structure.members = vec![n3_id, 4, 5];

    // Node 4: Diamond (decision) with special chars `" \n ] } %% <script>` + linear gradient fill.
    let mut n4 = Shape::new_rect(4, 3.5, 3.0, 2.0, 1.2);
    n4.name = "Decision".into();
    n4.geoms = vec![GeomSection {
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
    n4.text = ShapeText::plain("Valid \"Auth\"?\nCheck ] } %%{init}%% <script>");
    n4.style.fill = Some(Fill::Linear {
        stops: vec![
            GradientStop { pos: 0.0, color: Color::rgb(0xFE, 0xF3, 0xC7) },
            GradientStop { pos: 1.0, color: Color::rgb(0xFD, 0xE6, 0x8A) },
        ],
        angle_deg: 90.0,
    });
    n4.style.stroke = Some(Stroke {
        color: Some(Color::rgb(0xB4, 0x53, 0x09)),
        width_pt: 1.0,
        ..Default::default()
    });
    doc.pages[0].add_shape(n4);

    // Node 5: Cylinder / Database.
    let mut n5 = Shape::new_rect(5, 5.5, 2.0, 1.6, 1.2);
    n5.name = "Database".into();
    n5.text = ShapeText::plain("Orders DB");
    n5.style.fill = Some(Fill::Solid(Color::rgb(0xDC, 0xFC, 0xE7)));
    doc.pages[0].add_shape(n5);

    // Node 6: Circle (Ellipse geometry).
    let mut n6 = Shape::new_rect(6, 7.5, 3.0, 1.0, 1.0);
    n6.geoms = vec![GeomSection::unit_ellipse(1.0, 1.0)];
    n6.text = ShapeText::plain("Done");
    doc.pages[0].add_shape(n6);

    // Node 7: Standalone Hexagon outside swimlane.
    let mut n7 = Shape::new_rect(7, 9.8, 3.0, 1.4, 1.0);
    n7.name = "Hexagon Prep".into();
    n7.text = ShapeText::plain("Audit Prep");
    doc.pages[0].add_shape(n7);

    // Connectors:
    // c10: n3 --> n4 (solid directed, labeled)
    let mut c10 = Shape::new_connector(10, 2.0, 4.5, 3.5, 3.0);
    c10.text = ShapeText::plain("HTTP \"POST\"");
    doc.pages[0].add_shape(c10);
    connect_shapes(&mut doc.pages[0], 10, n3_id, 4);

    // c11: n4 -.-> n5 (dashed directed, labeled)
    let mut c11 = Shape::new_connector(11, 3.5, 3.0, 5.5, 2.0);
    c11.style.stroke = Some(Stroke {
        color: Some(Color::rgb(0x05, 0x96, 0x69)),
        width_pt: 1.0,
        dash: DashPattern::Dash,
        end_arrow: 4,
        ..Default::default()
    });
    c11.text = ShapeText::plain("Yes | Write");
    doc.pages[0].add_shape(c11);
    connect_shapes(&mut doc.pages[0], 11, 4, 5);

    // c12: n5 ==> n6 (thick directed)
    let mut c12 = Shape::new_connector(12, 5.5, 2.0, 7.5, 3.0);
    c12.style.stroke = Some(Stroke {
        color: Some(Color::rgb(0x25, 0x63, 0xEB)),
        width_pt: 3.0,
        end_arrow: 4,
        ..Default::default()
    });
    c12.text = ShapeText::plain("Commit");
    doc.pages[0].add_shape(c12);
    connect_shapes(&mut doc.pages[0], 12, 5, 6);

    // c13: n4 <--> n7 (bidirectional)
    let mut c13 = Shape::new_connector(13, 3.5, 3.0, 9.8, 3.0);
    c13.style.stroke = Some(Stroke {
        color: Some(Color::rgb(0x7C, 0x3A, 0xED)),
        width_pt: 1.0,
        begin_arrow: 4,
        end_arrow: 4,
        ..Default::default()
    });
    c13.text = ShapeText::plain("Sync");
    doc.pages[0].add_shape(c13);
    connect_shapes(&mut doc.pages[0], 13, 4, 7);

    // c14: n6 --- n7 (arrowless)
    let mut c14 = Shape::new_connector(14, 7.5, 3.0, 9.8, 3.0);
    c14.style.stroke = Some(Stroke {
        color: Some(Color::rgb(0x64, 0x74, 0x8B)),
        width_pt: 1.0,
        begin_arrow: 0,
        end_arrow: 0,
        ..Default::default()
    });
    doc.pages[0].add_shape(c14);
    connect_shapes(&mut doc.pages[0], 14, 6, 7);

    // ── Verify Mermaid export ────────────────────────────────────────────────
    let mmd = export_page_mermaid(&doc, 0);
    assert!(mmd.len() <= MAX_CODE_EXPORT_BYTES);
    assert!(mmd.starts_with("flowchart TD\n"));
    assert_eq!(mmd, export_page_mermaid(&doc, 0), "Mermaid export must be deterministic");

    // LR option.
    let mmd_lr = export_page_mermaid_with_options(
        &doc,
        0,
        &MermaidExportOptions {
            dir: FlowDirection::LR,
        },
    );
    assert!(mmd_lr.starts_with("flowchart LR\n"));

    // Hidden & guide shapes excluded.
    assert!(!mmd.contains("Secret Hidden Node"));
    assert!(!mmd.contains("Alignment Guide"));

    // Nested subgraphs for Swimlane & Container with escaped titles.
    assert!(mmd.contains("subgraph sg_1[\"Backend Pool #quot;Core#quot;\"]"));
    assert!(mmd.contains("subgraph sg_2[\"API Tier #91;v2#93; #123;prod#125;\"]"));
    assert!(mmd.contains("end\n"));

    // Node shapes + live `<fld>` evaluation (`Start Ingress`).
    assert!(mmd.contains(&format!("n{n3_id}([\"Start Ingress\"])")));
    assert!(mmd.contains("n4{\"Valid #quot;Auth#quot;?<br/>Check #93; #125; #37;#37;#123;init#125;#37;#37; &lt;script&gt;\"}"));
    assert!(mmd.contains("n5[(\"Orders DB\")]"));
    assert!(mmd.contains("n6((\"Done\"))"));
    assert!(mmd.contains("n7{{\"Audit Prep\"}}"));

    // Hostile tokens neutralized.
    assert!(!mmd.contains("<script>"));
    assert!(!mmd.contains("%%{init}%%"));

    // Edge kinds + escaped labels.
    assert!(mmd.contains(&format!("n{n3_id} -->|\"HTTP #quot;POST#quot;\"| n4")));
    assert!(mmd.contains("n4 -.->|\"Yes #124; Write\"| n5"));
    assert!(mmd.contains("n5 ==>|\"Commit\"| n6"));
    assert!(mmd.contains("n4 <-->|\"Sync\"| n7"));
    assert!(mmd.contains("n6 --- n7"));

    // Solid and gradient-start fill + stroke styles.
    assert!(mmd.contains(&format!("style n{n3_id} fill:#dbeafe,stroke:#1d4ed8")));
    assert!(mmd.contains("style n4 fill:#fef3c7,stroke:#b45309"));
    assert!(mmd.contains("style n5 fill:#dcfce7,stroke:"));

    // ── Verify Graphviz DOT export ───────────────────────────────────────────
    let dot = export_page_dot(&doc, 0);
    assert!(dot.len() <= MAX_CODE_EXPORT_BYTES);
    assert!(dot.starts_with("digraph \"Checkout \\\"Flow\\\"\\nV1\" {\n    rankdir=TB;\n"));
    assert!(dot.ends_with("}\n"));
    assert_eq!(dot, export_page_dot(&doc, 0), "DOT export must be deterministic");

    let dot_lr = export_page_dot_with_options(
        &doc,
        0,
        &DotExportOptions {
            dir: FlowDirection::LR,
        },
    );
    assert!(dot_lr.contains("rankdir=LR;"));

    // Hidden & guide shapes excluded.
    assert!(!dot.contains("Secret Hidden Node"));
    assert!(!dot.contains("Alignment Guide"));

    // Nested clusters for Swimlane & Container.
    assert!(dot.contains("subgraph cluster_1 {"));
    assert!(dot.contains("label=\"Backend Pool \\\"Core\\\"\";"));
    assert!(dot.contains("subgraph cluster_2 {"));

    // Nodes with DOT shapes, escaping, fills, and strokes.
    assert!(dot.contains(&format!(
        "n{n3_id} [shape=box, label=\"Start Ingress\", style=\"filled,rounded\", fillcolor=\"#dbeafe\", color=\"#1d4ed8\"];"
    )));
    assert!(dot.contains("n4 [shape=diamond, label=\"Valid \\\"Auth\\\"?\\nCheck ] } %%{init}%% <script>\", style=filled, fillcolor=\"#fef3c7\", color=\"#b45309\"];"));
    assert!(dot.contains("n5 [shape=cylinder, label=\"Orders DB\", style=filled, fillcolor=\"#dcfce7\""));
    assert!(dot.contains("n6 [shape=circle, label=\"Done\""));
    assert!(dot.contains("n7 [shape=hexagon, label=\"Audit Prep\""));

    // Edges with label, dashed, bidirectional, undirected, and color.
    assert!(dot.contains(&format!("n{n3_id} -> n4 [label=\"HTTP \\\"POST\\\"\"")));
    assert!(dot.contains("n4 -> n5 [label=\"Yes | Write\", style=dashed, color=\"#059669\"];"));
    assert!(dot.contains("n5 -> n6 [label=\"Commit\", penwidth=3.00, color=\"#2563eb\"];"));
    assert!(dot.contains("n4 -> n7 [label=\"Sync\", dir=both, color=\"#7c3aed\"];"));
    assert!(dot.contains("n6 -> n7 [dir=none, color=\"#64748b\"];"));

    // Out-of-bounds page index returns empty cleanly without panicking.
    assert!(export_page_mermaid(&doc, 99).is_empty());
    assert!(export_page_dot(&doc, 99).is_empty());
}
