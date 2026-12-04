//! Wave 6 Track 1 integration tests for `officina-diagram`:
//! 1. Built-in Color & Typography Themes (`themes.rs`, `DiagramOp::SetTheme`, journal round-trip)
//! 2. Live Data Graphics Lowering & Builders (`containers.rs`, `draw.rs`, `svg.rs`)
//! 3. Visio Connector Split-Insert (`routing.rs::find_connector_at_shape`, `split_connector_with_shape_ops`)

use officina_core::history::History;
use officina_text::layout::FixedFonts;

use officina_diagram::containers::{
    attach_color_by_value_ops, attach_data_bar_ops, attach_icon_set_ops, attach_text_callout_ops,
    clear_data_graphic_ops, lower_data_graphic, lower_icon_badge, select_icon_for_value,
    DataGraphicIcon, MAX_COORD,
};
use officina_diagram::dimension::{create_dimension_line_ops, DimensionKind, DimensionUnit};
use officina_diagram::draw::{draw_page, DrawItem, DrawOptions, DrawPaint};
use officina_diagram::geom::PathStep;
use officina_diagram::journal::{replay, DiagramJournal, JournalRecord};
use officina_diagram::model::{
    rgb, Cell, Color, Connect, DashPattern, DataGraphic, DataGraphicRule, Diagram, Fill, GeomRow,
    GeomSection, Layer, Line1D, Page, Shape, ShapeProperty, ShapeText, Stroke, TextField, TextRun,
    FROM_PART_BEGIN, FROM_PART_END, MAX_NAME_BYTES, TO_PART_WHOLE_SHAPE,
};
use officina_diagram::native::{read_diagram, write_diagram};
use officina_diagram::routing::{
    find_connector_at_shape, reroute_connected, split_connector_with_shape_ops,
};
use officina_diagram::shapesheet::recalc_page;
use officina_diagram::svg::write_page_svg;
use officina_diagram::themes::{
    apply_theme_by_name_ops, apply_theme_ops, builtin_themes, find_builtin_theme,
    BUILTIN_THEME_NAMES,
};
use officina_diagram::units::Unit;

fn all_draw_items_finite_and_bounded(items: &[DrawItem]) -> bool {
    let ok = |v: f64| v.is_finite() && v.abs() <= MAX_COORD;
    items.iter().all(|it| match it {
        DrawItem::Path { steps, .. } => steps.iter().all(|&st| match st {
            PathStep::MoveTo(x, y) | PathStep::LineTo(x, y) => ok(x) && ok(y),
            PathStep::CubicTo(x1, y1, x2, y2, x3, y3) => {
                ok(x1) && ok(y1) && ok(x2) && ok(y2) && ok(x3) && ok(y3)
            }
            PathStep::Close => true,
        }),
        DrawItem::Text { xf, .. } => xf.iter().all(|&v| ok(v)),
        DrawItem::Image { xf, w_pt, h_pt, .. } => {
            xf.iter().all(|&v| ok(v)) && ok(*w_pt) && ok(*h_pt)
        }
        DrawItem::PushGroup { opacity, .. } => opacity.is_finite(),
        DrawItem::PopGroup => true,
    })
}

fn build_themed_two_page_diagram() -> Diagram {
    let mut doc = Diagram::new();
    doc.pages.push(Page::new(2, "Page-2"));

    // Page 0, Shape 10: driven by `THEMEVAL` / `THEMEGUARD` ShapeSheet formulas.
    let mut s1 = Shape::new_rect(10, 1.0, 2.0, 2.5, 1.2);
    s1.text = ShapeText {
        runs: vec![TextRun {
            text: "Init".into(),
            char_ix: 0,
            para_ix: 0,
            field_ix: Some(0),
        }],
        char_styles: vec![Default::default()],
        para_styles: vec![Default::default()],
        tabs: Vec::new(),
        fields: vec![TextField {
            ix: 0,
            formula: "THEMEVAL(\"ThemeName\")".into(),
            format: String::new(),
            cached: "Init".into(),
        }],
        xform: None,
    };
    s1.cells.insert(
        "FillForegnd".into(),
        Cell::formula(0.0, Unit::Num, "THEMEGUARD(THEMEVAL(\"FillColor\"))"),
    );
    s1.cells.insert(
        "LineColor".into(),
        Cell::formula(0.0, Unit::Num, "THEMEVAL(\"LineColor\")"),
    );
    s1.cells.insert(
        "Char.Color".into(),
        Cell::formula(0.0, Unit::Num, "THEMEVAL(\"FontColor\")"),
    );
    s1.cells.insert(
        "Char.Font".into(),
        Cell::formula(0.0, Unit::Str, "THEMEVAL(\"MajorFont\")"),
    );
    s1.cells.insert(
        "User.Accent2".into(),
        Cell::formula(0.0, Unit::Num, "THEMEVAL(\"AccentColor2\")"),
    );
    doc.pages[0].add_shape(s1);

    // Page 0, Shape 11: styled directly with DrawingML `Color::ThemeSlot`.
    let mut s2 = Shape::new_rect(11, 4.5, 2.0, 2.0, 1.2);
    s2.style.fill = Some(Fill::Solid(Color::ThemeSlot {
        slot: 4, // accent1
        tint: 0,
        shade: 0,
        alpha: 0xFF,
    }));
    doc.pages[0].add_shape(s2);

    // Page 1, Shape 20: second page also updates atomically.
    let mut s3 = Shape::new_rect(20, 2.0, 3.0, 2.0, 1.0);
    s3.cells.insert(
        "FillForegnd".into(),
        Cell::formula(0.0, Unit::Num, "THEMEGUARD(THEMEVAL(\"AccentColor4\"))"),
    );
    doc.pages[1].add_shape(s3);
    doc.next_id = 30;
    doc
}

// ── 1. Built-in Color & Typography Themes ────────────────────────────────────

#[test]
fn all_six_builtin_themes_apply_recolor_undo_redo_and_journal_roundtrip() {
    let presets = builtin_themes();
    assert_eq!(presets.len(), 6);
    for (idx, preset) in presets.iter().enumerate() {
        assert_eq!(preset.name, BUILTIN_THEME_NAMES[idx]);
        assert_eq!(preset.theme.name, preset.name);
        assert!(!preset.theme.major_font.is_empty());
        assert!(!preset.theme.minor_font.is_empty());
        assert!(find_builtin_theme(preset.name).is_some());
        assert!(find_builtin_theme(preset.id).is_some());
        // Every palette slot must be a clean 24-bit RGB color.
        for &c in &preset.theme.colors {
            assert!(c <= 0x00FF_FFFF, "invalid rgb24 slot in {}", preset.name);
        }
    }

    let base_doc = build_themed_two_page_diagram();
    let mut doc = base_doc.clone();
    let mut history = History::new();
    let mut journal_buf = Vec::new();
    let mut journal = DiagramJournal::new(&mut journal_buf);

    for preset in &presets {
        let before = doc.clone();
        let ops = apply_theme_ops(&doc, preset);
        assert!(!ops.is_empty());

        journal
            .append(&JournalRecord::Run {
                label: format!("Apply {}", preset.name),
                ops: ops.clone(),
            })
            .unwrap();
        history.run(&mut doc, &format!("Apply {}", preset.name), ops);

        // Theme metadata updated.
        assert_eq!(doc.theme, preset.theme);

        // Page 0 THEMEVAL / THEMEGUARD cells + styles updated live.
        let expected_fill_rgba = (preset.theme.colors[4] << 8) | 0xFF;
        let expected_line_rgba = (preset.theme.colors[2] << 8) | 0xFF;
        let expected_font_rgba = (preset.theme.colors[0] << 8) | 0xFF;
        let s1 = doc.pages[0].shape(10).unwrap();
        assert_eq!(
            s1.cells["FillForegnd"].val.as_f64(),
            Some(preset.theme.colors[4] as f64)
        );
        assert_eq!(
            s1.cells["User.Accent2"].val.as_f64(),
            Some(preset.theme.colors[5] as f64)
        );
        assert_eq!(
            s1.style.fill,
            Some(Fill::Solid(Color::Rgba(expected_fill_rgba)))
        );
        assert_eq!(
            s1.style.stroke.as_ref().and_then(|st| st.color),
            Some(Color::Rgba(expected_line_rgba))
        );
        assert_eq!(s1.text.char_styles[0].color, Color::Rgba(expected_font_rgba));
        assert_eq!(s1.text.char_styles[0].font, preset.theme.major_font);
        assert_eq!(s1.text.plain_string(), preset.name);

        // Page 1 THEMEGUARD(THEMEVAL("AccentColor4")) updated live too.
        let expected_p2_rgba = (preset.theme.colors[7] << 8) | 0xFF;
        let s3 = doc.pages[1].shape(20).unwrap();
        assert_eq!(
            s3.style.fill,
            Some(Fill::Solid(Color::Rgba(expected_p2_rgba)))
        );

        // Lowering page 0 emits both Shape 10 (formula) and Shape 11 (ThemeSlot) in new accent1.
        let items = draw_page(&doc, 0, &FixedFonts, &DrawOptions::default());
        assert!(items.iter().any(|it| matches!(
            it,
            DrawItem::Path { shape_id: Some(10), fill: Some(DrawPaint::Solid(c)), .. }
                if *c == expected_fill_rgba
        )));
        assert!(items.iter().any(|it| matches!(
            it,
            DrawItem::Path { shape_id: Some(11), fill: Some(DrawPaint::Solid(c)), .. }
                if *c == expected_fill_rgba
        )));

        // Single Undo restores byte-exact previous state; Redo restores themed state.
        let themed_snapshot = doc.clone();
        assert!(history.undo(&mut doc).is_some());
        assert_eq!(doc, before, "undo after {} must be byte-exact", preset.name);
        assert!(history.redo(&mut doc).is_some());
        assert_eq!(
            doc, themed_snapshot,
            "redo after {} must be byte-exact",
            preset.name
        );

        // Native `.odiagram` round-trip preserves theme byte-exact.
        let encoded = write_diagram(&doc, None).unwrap();
        let decoded = read_diagram(&encoded).unwrap();
        assert_eq!(decoded.theme, preset.theme);
    }

    // Journal replay from `base_doc` reproduces final state byte-exact!
    journal.flush().unwrap();
    drop(journal);
    let outcome = replay(&base_doc, &journal_buf);
    assert_eq!(outcome.torn_bytes, 0);
    assert_eq!(outcome.replayed_records, 6);
    assert_eq!(outcome.doc, doc);

    // Undo all 6 transactions via replayed history returns to `base_doc` byte-exact.
    let mut replayed_doc = outcome.doc;
    let mut replayed_hist = outcome.history;
    for _ in 0..6 {
        assert!(replayed_hist.undo(&mut replayed_doc).is_some());
    }
    assert_eq!(replayed_doc, base_doc);

    // Convenience name/slug lookup works and rejects unknown names.
    assert!(apply_theme_by_name_ops(&base_doc, "blueprint-technical").is_some());
    assert!(apply_theme_by_name_ops(&base_doc, "Nonexistent Theme").is_none());
}

// ── 2. Live Data Graphics Lowering & Builders ────────────────────────────────

#[test]
fn all_four_data_graphics_emit_live_update_handle_edge_cases_and_export_svg() {
    let mut doc = Diagram::new();
    let mut s = Shape::new_rect(100, 1.5, 2.5, 2.4, 1.3);
    s.text = ShapeText::plain("API Gateway");
    s.properties = vec![
        ShapeProperty {
            name: "Latency".into(),
            value: "42".into(),
            ..Default::default()
        },
        ShapeProperty {
            name: "Completion".into(),
            value: "75%".into(),
            ..Default::default()
        },
        ShapeProperty {
            name: "Health".into(),
            value: "95".into(),
            ..Default::default()
        },
        ShapeProperty {
            name: "Owner".into(),
            value: "Platform".into(),
            ..Default::default()
        },
    ];
    doc.pages[0].add_shape(s);
    let base_before_dg = doc.clone();

    // Build all 4 Data Graphics via atomic undoable helpers.
    let mut hist = History::new();
    let ops1 = attach_color_by_value_ops(
        &doc,
        0,
        100,
        "Latency",
        vec![
            ("<50".into(), Color::rgb(0xDC, 0xFC, 0xE7)),
            ("50..=150".into(), Color::rgb(0xFE, 0xF3, 0xC7)),
            (">150".into(), Color::rgb(0xFE, 0xE2, 0xE2)),
        ],
    )
    .unwrap();
    hist.run(&mut doc, "ColorByValue", ops1);

    let ops2 = attach_data_bar_ops(
        &doc,
        0,
        100,
        "Completion",
        0.0,
        100.0,
        Color::rgb(0x25, 0x63, 0xEB),
    )
    .unwrap();
    hist.run(&mut doc, "DataBar", ops2);

    let ops3 = attach_icon_set_ops(&doc, 0, 100, "Health", vec![20.0, 40.0, 60.0, 80.0]).unwrap();
    hist.run(&mut doc, "IconSet", ops3);

    let ops4 = attach_text_callout_ops(&doc, 0, 100, "Owner", "Team").unwrap();
    hist.run(&mut doc, "TextCallout", ops4);

    let items = draw_page(&doc, 0, &FixedFonts, &DrawOptions::default());
    assert!(all_draw_items_finite_and_bounded(&items));

    // 1) ColorByValue: Latency=42 (<50) -> green tint #DCFCE7.
    assert!(items.iter().any(|it| matches!(
        it,
        DrawItem::Path { shape_id: Some(100), fill: Some(DrawPaint::Solid(c)), .. }
            if *c == rgb(0xDC, 0xFC, 0xE7)
    )));
    // 2) DataBar: blue fill #2563EB + numeric readout "75%".
    assert!(items.iter().any(|it| matches!(
        it,
        DrawItem::Path { shape_id: Some(100), fill: Some(DrawPaint::Solid(c)), .. }
            if *c == rgb(0x25, 0x63, 0xEB)
    )));
    assert!(items.iter().any(|it| matches!(
        it,
        DrawItem::Text { shape_id: 100, plain_text, .. } if plain_text == "75%"
    )));
    // 3) IconSet: Health=95 >= 80 (5-tier) -> Gold Star (#EAB308).
    assert!(items.iter().any(|it| matches!(
        it,
        DrawItem::Path { shape_id: Some(100), fill: Some(DrawPaint::Solid(c)), .. }
            if *c == rgb(0xEA, 0xB3, 0x08)
    )));
    // 4) TextCallout: pill badge "Team: Platform" positioned ABOVE shape top edge (never overlapping shape text).
    // Shape is at y in [2.5, 3.8] in on 8.5 in page => screen top of shape is (8.5 - 3.8) * 72 = 338.4 pt.
    let shape_top_pt = (doc.pages[0].height_in - 3.8) * 72.0;
    let callout_text_item = items.iter().find(|it| matches!(
        it,
        DrawItem::Text { shape_id: 100, plain_text, .. } if plain_text == "Team: Platform"
    ));
    assert!(callout_text_item.is_some(), "expected TextCallout DrawItem::Text");
    if let Some(DrawItem::Text { xf, .. }) = callout_text_item {
        assert!(
            xf[5] < shape_top_pt,
            "TextCallout (y={}) must sit above shape top ({shape_top_pt}) without overlapping shape text",
            xf[5]
        );
    }

    // SVG export includes fill, DataBar, readout, IconSet, and TextCallout cleanly.
    let svg = write_page_svg(&doc, 0, &FixedFonts, &DrawOptions::default());
    assert!(svg.contains("<svg") && svg.contains("</svg>"));
    assert!(svg.contains("#dcfce7"));
    assert!(svg.contains("#2563eb"));
    assert!(svg.contains("#eab308"));
    assert!(svg.contains("75%"));
    assert!(svg.contains("Team: Platform"));
    assert!(!svg.contains("NaN") && !svg.contains("inf"));

    // Live property updates dynamically change every visual!
    {
        let s_mut = doc.pages[0].shape_mut(100).unwrap();
        s_mut.properties[0].value = "210".into(); // >150 -> #FEE2E2
        s_mut.properties[1].value = "25".into(); // 25%
        s_mut.properties[2].value = "50".into(); // 5-tier level 2 -> Amber Warn triangle (#D97706)
        s_mut.properties[3].value = "SRE".into();
    }
    let items2 = draw_page(&doc, 0, &FixedFonts, &DrawOptions::default());
    assert!(all_draw_items_finite_and_bounded(&items2));
    assert!(items2.iter().any(|it| matches!(
        it,
        DrawItem::Path { shape_id: Some(100), fill: Some(DrawPaint::Solid(c)), .. }
            if *c == rgb(0xFE, 0xE2, 0xE2)
    )));
    assert!(items2.iter().any(|it| matches!(
        it,
        DrawItem::Text { shape_id: 100, plain_text, .. } if plain_text == "25%"
    )));
    assert!(items2.iter().any(|it| matches!(
        it,
        DrawItem::Path { shape_id: Some(100), fill: Some(DrawPaint::Solid(c)), steps, .. }
            if *c == rgb(0xD9, 0x77, 0x06) && steps.len() == 4 // Closed 3-vertex triangle!
    )));
    assert!(items2.iter().any(|it| matches!(
        it,
        DrawItem::Text { shape_id: 100, plain_text, .. } if plain_text == "Team: SRE"
    )));

    // Verify all 6 IconSet vector icons render distinctly.
    let th4 = [20.0, 40.0, 60.0, 80.0];
    assert_eq!(select_icon_for_value("10", &th4), Some(DataGraphicIcon::Error));
    assert_eq!(select_icon_for_value("30", &th4), Some(DataGraphicIcon::ArrowDown));
    assert_eq!(select_icon_for_value("50", &th4), Some(DataGraphicIcon::Warn));
    assert_eq!(select_icon_for_value("70", &th4), Some(DataGraphicIcon::ArrowUp));
    assert_eq!(select_icon_for_value("90", &th4), Some(DataGraphicIcon::Star));
    assert_eq!(select_icon_for_value("check", &[]), Some(DataGraphicIcon::Check));

    for keyword in ["check", "warn", "error", "star", "arrowup", "arrowdown"] {
        doc.pages[0].shape_mut(100).unwrap().properties[2].value = keyword.into();
        let ditems = draw_page(&doc, 0, &FixedFonts, &DrawOptions::default());
        assert!(all_draw_items_finite_and_bounded(&ditems));
        let ksvg = write_page_svg(&doc, 0, &FixedFonts, &DrawOptions::default());
        assert!(!ksvg.contains("NaN") && !ksvg.contains("inf"));
    }

    // Clear Data Graphics cleanly and Undo restores them!
    let clear_ops = clear_data_graphic_ops(&doc, 0, 100).unwrap();
    assert_eq!(clear_ops.len(), 1);
    hist.run(&mut doc, "Clear DG", clear_ops);
    assert!(doc.pages[0].shape(100).unwrap().data_graphic.is_none());
    assert!(hist.undo(&mut doc).is_some());
    assert!(doc.pages[0].shape(100).unwrap().data_graphic.is_some());

    // Undo all 4 attach steps restores original shape properties/data_graphic (after restoring props).
    for _ in 0..4 {
        assert!(hist.undo(&mut doc).is_some());
    }
    assert!(doc.pages[0].shape(100).unwrap().data_graphic.is_none());
    assert_eq!(
        doc.pages[0].shape(100).unwrap().data_graphic,
        base_before_dg.pages[0].shape(100).unwrap().data_graphic
    );
}

#[test]
fn data_graphics_handle_nan_out_of_range_and_missing_properties_safely() {
    let mut doc = Diagram::new();
    let mut s = Shape::new_rect(101, 1.0, 1.0, 2.0, 1.0);
    s.properties = vec![
        ShapeProperty {
            name: "BadNum".into(),
            value: "NaN".into(),
            ..Default::default()
        },
        ShapeProperty {
            name: "InfNum".into(),
            value: "inf".into(),
            ..Default::default()
        },
        ShapeProperty {
            name: "OverMax".into(),
            value: "99999".into(),
            ..Default::default()
        },
        ShapeProperty {
            name: "UnderMin".into(),
            value: "-500".into(),
            ..Default::default()
        },
    ];
    s.data_graphic = Some(DataGraphic {
        master_id: None,
        rules: vec![
            DataGraphicRule::ColorByValue {
                prop: "BadNum".into(),
                rules: vec![(">=0".into(), Color::rgb(0xFF, 0x00, 0x00))],
            },
            DataGraphicRule::DataBar {
                prop: "BadNum".into(),
                min: 0.0,
                max: 100.0,
                color: Color::rgb(0x25, 0x63, 0xEB),
            },
            DataGraphicRule::DataBar {
                prop: "InfNum".into(),
                min: 0.0,
                max: 100.0,
                color: Color::rgb(0x25, 0x63, 0xEB),
            },
            DataGraphicRule::DataBar {
                prop: "OverMax".into(),
                min: 0.0,
                max: 100.0,
                color: Color::rgb(0x16, 0xA3, 0x4A),
            },
            DataGraphicRule::DataBar {
                prop: "UnderMin".into(),
                min: 0.0,
                max: 100.0,
                color: Color::rgb(0xDC, 0x26, 0x26),
            },
            DataGraphicRule::DataBar {
                prop: "Missing".into(),
                min: 0.0,
                max: 100.0,
                color: Color::rgb(0x00, 0x00, 0x00),
            },
            DataGraphicRule::DataBar {
                prop: "OverMax".into(),
                min: f64::NAN,
                max: 100.0,
                color: Color::rgb(0x00, 0x00, 0x00),
            },
            DataGraphicRule::IconSet {
                prop: "BadNum".into(),
                thresholds: vec![f64::NAN, 50.0, 80.0],
            },
            DataGraphicRule::IconSet {
                prop: "Missing".into(),
                thresholds: vec![50.0, 80.0],
            },
            DataGraphicRule::TextCallout {
                prop: "Missing".into(),
                label: "Nope".into(),
            },
        ],
    });
    doc.pages[0].add_shape(s);

    let items = draw_page(&doc, 0, &FixedFonts, &DrawOptions::default());
    assert!(all_draw_items_finite_and_bounded(&items));
    // OverMax clamps cleanly to 100%, UnderMin clamps cleanly to 0%.
    assert!(items.iter().any(|it| matches!(
        it,
        DrawItem::Text { shape_id: 101, plain_text, .. } if plain_text == "100%"
    )));
    assert!(items.iter().any(|it| matches!(
        it,
        DrawItem::Text { shape_id: 101, plain_text, .. } if plain_text == "0%"
    )));

    // Lowering with non-finite transform produces zero overlays safely.
    let dg_nan = lower_data_graphic(
        &doc,
        doc.pages[0].shape(101).unwrap(),
        &[f64::NAN, 0.0, 0.0, 1.0, 0.0, 0.0],
        &FixedFonts,
    );
    assert!(dg_nan.overlays.is_empty());

    // Builder helpers reject invalid inputs cleanly.
    assert!(attach_data_bar_ops(&doc, 0, 101, "X", f64::NAN, 100.0, Color::rgb(0, 0, 0)).is_err());
    assert!(attach_data_bar_ops(&doc, 0, 101, "X", 100.0, 50.0, Color::rgb(0, 0, 0)).is_err());
    assert!(attach_data_bar_ops(&doc, 0, 101, "X", 0.0, MAX_COORD * 2.0, Color::rgb(0, 0, 0)).is_err());
    assert!(attach_icon_set_ops(&doc, 0, 101, "X", vec![f64::INFINITY]).is_err());
    assert!(attach_text_callout_ops(&doc, 0, 101, "   ", "Label").is_err());
    assert!(attach_color_by_value_ops(&doc, 0, 101, "X", vec![]).is_err());
    assert!(clear_data_graphic_ops(&doc, 99, 101).is_err());

    let svg = write_page_svg(&doc, 0, &FixedFonts, &DrawOptions::default());
    // Verify no non-finite coordinates leaked into rendered SVG geometry/transforms/text
    // (semantic `data-prop-*` attributes intentionally carry the literal test property values).
    for line in svg.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("<svg ")
            || trimmed.starts_with("<path ")
            || trimmed.starts_with("<rect ")
            || trimmed.starts_with("<text ")
            || trimmed.starts_with("<g opacity=")
            || trimmed.starts_with("<g transform=")
        {
            assert!(
                !trimmed.contains("NaN") && !trimmed.contains("inf"),
                "non-finite SVG output line: {trimmed}"
            );
        }
    }
}

// ── 3. Visio Connector Split-Insert ──────────────────────────────────────────

#[test]
fn connector_split_insert_rewires_reroutes_preserves_style_and_undoes_cleanly() {
    let mut doc = Diagram::new();
    doc.pages[0].layers.push(Layer {
        id: 1,
        name: "Flow".into(),
        ..Default::default()
    });
    doc.pages[0].layers.push(Layer {
        id: 2,
        name: "Locked".into(),
        lock: true,
        ..Default::default()
    });

    // Shape A (left) and Shape B (right) connected by Connector 10.
    let a = Shape::new_rect(1, 1.0, 3.0, 1.5, 1.0); // x: 1.0..2.5, y: 3.0..4.0 (center y=3.5)
    let b = Shape::new_rect(2, 7.5, 3.0, 1.5, 1.0); // x: 7.5..9.0, y: 3.0..4.0 (center y=3.5)
    let mut conn = Shape::new_connector(10, 2.5, 3.5, 7.5, 3.5);
    conn.style.stroke = Some(Stroke {
        color: Some(Color::rgb(0x03, 0x69, 0xA1)),
        width_pt: 1.75,
        dash: DashPattern::Dash,
        begin_arrow: 2,
        end_arrow: 5,
        begin_arrow_size: 3,
        end_arrow_size: 4,
        ..Default::default()
    });
    conn.line_1d = Some(Line1D {
        begin_x: 2.5,
        begin_y: 3.5,
        end_x: 7.5,
        end_y: 3.5,
        obj_type: 2,
        route_style: 1, // RightAngle
        route_ext: 1,   // Straight
        ..Default::default()
    });
    conn.layer_members = vec![1];

    doc.pages[0].add_shape(a);
    doc.pages[0].add_shape(b);
    doc.pages[0].add_shape(conn);
    doc.pages[0].connects.push(Connect {
        from_sheet: 10,
        from_cell: "BeginX".into(),
        from_part: FROM_PART_BEGIN,
        to_sheet: 1,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });
    doc.pages[0].connects.push(Connect {
        from_sheet: 10,
        from_cell: "EndX".into(),
        from_part: FROM_PART_END,
        to_sheet: 2,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });
    reroute_connected(&mut doc.pages[0], &[1, 2]);

    // Drop Mid shape (ID 3) squarely on top of connector 10, and an unrelated Off shape (ID 4) away.
    let mid = Shape::new_rect(3, 4.25, 3.0, 1.5, 1.0); // x: 4.25..5.75, y: 3.0..4.0
    let off = Shape::new_rect(4, 4.25, 6.0, 1.5, 1.0); // well above connector
    // Obstacle between Mid and B slightly offset to verify obstacle-aware routing.
    let obs = Shape::new_rect(5, 6.2, 3.05, 0.7, 0.9);
    doc.pages[0].add_shape(mid);
    doc.pages[0].add_shape(off);
    doc.pages[0].add_shape(obs);
    doc.next_id = 20;

    // Detection: Mid hits connector 10; Off does not; A & B (already glued) are excluded!
    assert_eq!(find_connector_at_shape(&doc.pages[0], 3), Some(10));
    assert_eq!(find_connector_at_shape(&doc.pages[0], 4), None);
    assert_eq!(find_connector_at_shape(&doc.pages[0], 1), None);
    assert_eq!(find_connector_at_shape(&doc.pages[0], 2), None);

    let before_split = doc.clone();
    let (new_conn_id, ops) = split_connector_with_shape_ops(&doc, 0, 10, 3).unwrap();
    assert_eq!(new_conn_id, 20);
    assert!(!ops.is_empty());

    let mut hist = History::new();
    let mut journal_buf = Vec::new();
    let mut journal = DiagramJournal::new(&mut journal_buf);
    journal
        .append(&JournalRecord::Run {
            label: "Split Connector".into(),
            ops: ops.clone(),
        })
        .unwrap();
    journal.flush().unwrap();
    drop(journal);

    hist.run(&mut doc, "Split Connector", ops);

    // Verify A -> Mid (conn 10) and Mid -> B (new_conn_id 20) glue with dynamic `ToPart = 3`.
    let page = &doc.pages[0];
    let c1_begin = page
        .connects
        .iter()
        .find(|c| c.from_sheet == 10 && c.from_part == FROM_PART_BEGIN)
        .unwrap();
    let c1_end = page
        .connects
        .iter()
        .find(|c| c.from_sheet == 10 && c.from_part == FROM_PART_END)
        .unwrap();
    let c2_begin = page
        .connects
        .iter()
        .find(|c| c.from_sheet == new_conn_id && c.from_part == FROM_PART_BEGIN)
        .unwrap();
    let c2_end = page
        .connects
        .iter()
        .find(|c| c.from_sheet == new_conn_id && c.from_part == FROM_PART_END)
        .unwrap();

    assert_eq!(c1_begin.to_sheet, 1);
    assert_eq!(c1_end.to_sheet, 3);
    assert_eq!(c1_end.to_part, TO_PART_WHOLE_SHAPE);
    assert_eq!(c2_begin.to_sheet, 3);
    assert_eq!(c2_begin.to_part, TO_PART_WHOLE_SHAPE);
    assert_eq!(c2_end.to_sheet, 2);
    assert_eq!(c2_end.to_part, TO_PART_WHOLE_SHAPE);

    // Verify cloned connector preserved style, arrows, routing mode, and layer membership!
    let orig_after = page.shape(10).unwrap();
    let cloned = page.shape(new_conn_id).unwrap();
    assert_eq!(cloned.style, orig_after.style);
    assert_eq!(cloned.layer_members, vec![1]);
    let l1 = orig_after.line_1d.unwrap();
    let l2 = cloned.line_1d.unwrap();
    assert_eq!(l2.route_style, 1);
    assert_eq!(l2.route_ext, 1);
    // Endpoints snapped cleanly to A (x=2.5), Mid (x=4.25 / 5.75), and B (x=7.5).
    assert!((l1.begin_x - 2.5).abs() < 0.05);
    assert!((l1.end_x - 4.25).abs() < 0.05);
    assert!((l2.begin_x - 5.75).abs() < 0.05 || (l2.begin_y - 4.0).abs() < 0.05 || (l2.begin_y - 3.0).abs() < 0.05);
    assert!((l2.end_x - 7.5).abs() < 0.05 || (l2.end_y - 4.0).abs() < 0.05 || (l2.end_y - 3.0).abs() < 0.05);
    assert!(!orig_after.geoms.is_empty() && orig_after.geoms[0].rows.len() >= 2);
    assert!(!cloned.geoms.is_empty() && cloned.geoms[0].rows.len() >= 2);

    // After splitting, Mid is now glued to both connectors so find_connector_at_shape returns None.
    assert_eq!(find_connector_at_shape(page, 3), None);

    // Journal replay reproduces split state byte-exact!
    let replayed = replay(&before_split, &journal_buf);
    assert_eq!(replayed.torn_bytes, 0);
    assert_eq!(replayed.doc, doc);

    // Single Undo restores original `A -> B` byte-exact; Redo restores split byte-exact!
    let split_snapshot = doc.clone();
    assert!(hist.undo(&mut doc).is_some());
    assert_eq!(doc, before_split);
    assert!(hist.redo(&mut doc).is_some());
    assert_eq!(doc, split_snapshot);
}

#[test]
fn connector_split_insert_rejects_invalid_self_locked_and_nonsplittable_cases() {
    let mut doc = Diagram::new();
    doc.pages[0].layers.push(Layer {
        id: 2,
        name: "Locked".into(),
        lock: true,
        ..Default::default()
    });

    let a = Shape::new_rect(1, 1.0, 2.0, 1.0, 1.0);
    let b = Shape::new_rect(2, 6.0, 2.0, 1.0, 1.0);
    let mid = Shape::new_rect(3, 3.5, 2.0, 1.0, 1.0);
    let conn = Shape::new_connector(10, 2.0, 2.5, 6.0, 2.5);

    let mut locked_conn = Shape::new_connector(11, 2.0, 2.5, 6.0, 2.5);
    locked_conn.layer_members = vec![2];

    let mut unsplittable = Shape::new_connector(12, 2.0, 2.5, 6.0, 2.5);
    if let Some(l) = unsplittable.line_1d.as_mut() {
        l.shape_splittable = false;
    }

    doc.pages[0].add_shape(a);
    doc.pages[0].add_shape(b);
    doc.pages[0].add_shape(mid);
    doc.pages[0].add_shape(conn);
    doc.pages[0].add_shape(locked_conn);
    doc.pages[0].add_shape(unsplittable);
    doc.pages[0].connects.push(Connect {
        from_sheet: 10,
        from_cell: "BeginX".into(),
        from_part: FROM_PART_BEGIN,
        to_sheet: 1,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });
    doc.pages[0].connects.push(Connect {
        from_sheet: 10,
        from_cell: "EndX".into(),
        from_part: FROM_PART_END,
        to_sheet: 2,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });
    doc.next_id = 30;

    // Also insert a dimension line right across Mid to verify dimension lines are excluded.
    let (dim_id, dim_ops) = create_dimension_line_ops(
        &doc,
        0,
        (2.0, 2.5),
        (6.0, 2.5),
        0.0,
        DimensionKind::Horizontal,
        DimensionUnit::Inches,
    )
    .unwrap();
    let mut hist = History::new();
    hist.run(&mut doc, "Dim", dim_ops);

    // Self-split, source/target split, locked, non-splittable, 1D target, dimension line, missing ids.
    assert!(split_connector_with_shape_ops(&doc, 0, 10, 10).is_err());
    assert!(split_connector_with_shape_ops(&doc, 0, 10, 1).is_err());
    assert!(split_connector_with_shape_ops(&doc, 0, 10, 2).is_err());
    assert!(split_connector_with_shape_ops(&doc, 0, 11, 3).is_err());
    assert!(split_connector_with_shape_ops(&doc, 0, 12, 3).is_err());
    assert!(split_connector_with_shape_ops(&doc, 0, 1, 3).is_err());
    assert!(split_connector_with_shape_ops(&doc, 0, 10, 11).is_err());
    assert!(split_connector_with_shape_ops(&doc, 0, dim_id, 3).is_err());
    assert!(split_connector_with_shape_ops(&doc, 99, 10, 3).is_err());
    assert!(split_connector_with_shape_ops(&doc, 0, 999, 3).is_err());

    // `find_connector_at_shape` ignores locked (11), non-splittable (12), and dimension line, finding only 10.
    assert_eq!(find_connector_at_shape(&doc.pages[0], 3), Some(10));

    // Group-child connector cannot be split and is ignored by `find_connector_at_shape`.
    let mut grouped_conn = Shape::new_connector(40, 0.0, 0.5, 4.0, 0.5);
    grouped_conn.name = "GroupedConn".into();
    let mut grp = Shape::new_rect(41, 2.0, 2.0, 4.0, 1.0);
    grp.kind = officina_diagram::model::ShapeKind::Group;
    grp.children = vec![40];
    doc.pages[0].shapes.push(grouped_conn);
    doc.pages[0].add_shape(grp);
    assert!(split_connector_with_shape_ops(&doc, 0, 40, 3).is_err());
    assert_eq!(find_connector_at_shape(&doc.pages[0], 3), Some(10));

    // Splitting a top-level connector onto a 2D child inside a group works cleanly & undoes byte-exact.
    let mut child_mid = Shape::new_rect(50, 0.5, 0.0, 1.0, 1.0); // page x: 3.5..4.5, y: 2.0..3.0
    child_mid.name = "GroupChildMid".into();
    let mut host_grp = Shape::new_rect(51, 3.0, 2.0, 2.0, 1.0);
    host_grp.kind = officina_diagram::model::ShapeKind::Group;
    host_grp.geoms.clear();
    host_grp.children = vec![50];
    doc.pages[0].shapes.push(child_mid);
    doc.pages[0].add_shape(host_grp);
    assert_eq!(find_connector_at_shape(&doc.pages[0], 50), Some(10));
    let before_group_split = doc.clone();
    let (split_id, split_ops) = split_connector_with_shape_ops(&doc, 0, 10, 50).unwrap();
    hist.run(&mut doc, "Split onto group child", split_ops);
    assert!(doc.pages[0]
        .connects
        .iter()
        .any(|c| c.from_sheet == 10 && c.to_sheet == 50 && c.to_part == TO_PART_WHOLE_SHAPE));
    assert!(doc.pages[0]
        .connects
        .iter()
        .any(|c| c.from_sheet == split_id && c.to_sheet == 50 && c.to_part == TO_PART_WHOLE_SHAPE));
    assert!(hist.undo(&mut doc).is_some());
    assert_eq!(doc, before_group_split);
}

#[test]
fn verifier_w6_regressions_bounds_ids_rel_geom_and_stale_glue_cells() {
    // 1. Whitespace-padded property name exceeding MAX_NAME_BYTES is rejected cleanly.
    let mut doc = Diagram::new();
    doc.pages[0].add_shape(Shape::new_rect(1, 1.0, 1.0, 2.0, 1.0));
    let padded = format!("{}Prop{}", " ".repeat(MAX_NAME_BYTES), " ".repeat(16));
    assert!(attach_data_bar_ops(&doc, 0, 1, padded.clone(), 0.0, 100.0, Color::rgb(0, 0, 0)).is_err());
    assert!(attach_icon_set_ops(&doc, 0, 1, padded.clone(), vec![50.0]).is_err());
    assert!(attach_text_callout_ops(&doc, 0, 1, padded.clone(), "L").is_err());
    assert!(attach_color_by_value_ops(&doc, 0, 1, padded, vec![("A".into(), Color::rgb(1, 2, 3))]).is_err());

    // 2. Direct `lower_icon_badge` rejects non-finite and out-of-bounds affines.
    assert!(lower_icon_badge(1, DataGraphicIcon::Star, 0.5, 0.5, 0.1, &[f64::NAN, 0.0, 0.0, 1.0, 0.0, 0.0]).is_empty());
    assert!(lower_icon_badge(1, DataGraphicIcon::Warn, 0.5, 0.5, 0.1, &[1e8, 0.0, 0.0, 1e8, 5e8, 5e8]).iter().all(|it| all_draw_items_finite_and_bounded(std::slice::from_ref(it))));
    assert!(lower_icon_badge(1, DataGraphicIcon::Check, 0.5, 0.5, 0.1, &[MAX_COORD * 2.0, 0.0, 0.0, 1.0, 0.0, 0.0]).is_empty());

    // 3a. `u32::MAX` shape ID overflow is rejected cleanly instead of colliding.
    let mut overflow_doc = Diagram::new();
    overflow_doc.pages[0].add_shape(Shape::new_rect(1, 1.0, 2.0, 1.0, 1.0));
    overflow_doc.pages[0].add_shape(Shape::new_rect(2, 6.0, 2.0, 1.0, 1.0));
    overflow_doc.pages[0].add_shape(Shape::new_rect(3, 3.5, 2.0, 1.0, 1.0));
    overflow_doc.pages[0].add_shape(Shape::new_connector(u32::MAX, 2.0, 2.5, 6.0, 2.5));
    overflow_doc.next_id = u32::MAX;
    assert!(split_connector_with_shape_ops(&overflow_doc, 0, u32::MAX, 3).is_err());

    // 3b. Detoured connector using `RelMoveTo`/`RelLineTo` is detected by `find_connector_at_shape`.
    let mut rel_doc = Diagram::new();
    let mut rel_conn = Shape::new_connector(10, 1.0, 1.0, 7.0, 1.0);
    rel_conn.xform.pin_x = 1.0;
    rel_conn.xform.pin_y = 1.0;
    rel_conn.xform.loc_pin_x = 0.0;
    rel_conn.xform.loc_pin_y = 0.0;
    rel_conn.xform.width = 6.0;
    rel_conn.xform.height = 4.0;
    rel_conn.xform.angle = 0.0;
    // Detours upward to y = 1.0 + 1.0 * 4.0 = 5.0 (well outside begin/end y=1.0!).
    rel_conn.geoms = vec![GeomSection {
        ix: 0,
        no_fill: true,
        rows: vec![
            GeomRow::RelMoveTo { x: 0.0, y: 0.0 },
            GeomRow::RelLineTo { x: 0.0, y: 1.0 },
            GeomRow::RelLineTo { x: 1.0, y: 1.0 },
            GeomRow::RelLineTo { x: 1.0, y: 0.0 },
        ],
        ..Default::default()
    }];
    let detoured_mid = Shape::new_rect(20, 3.5, 4.5, 1.0, 1.0); // centered on y=5.0 detour
    rel_doc.pages[0].add_shape(rel_conn);
    rel_doc.pages[0].add_shape(detoured_mid);
    assert_eq!(find_connector_at_shape(&rel_doc.pages[0], 20), Some(10));

    // 4. Stale ShapeSheet `BeginX`/`BeginY`/`EndX`/`EndY` glue formulas are stripped on split
    //    so subsequent `recalc_page` / theme switch never snaps endpoints back to pre-split targets.
    let mut glue_doc = Diagram::new();
    glue_doc.pages[0].add_shape(Shape::new_rect(1, 1.0, 2.0, 1.0, 1.0)); // x: 1..2, center (1.5, 2.5)
    glue_doc.pages[0].add_shape(Shape::new_rect(2, 7.0, 2.0, 1.0, 1.0)); // x: 7..8, center (7.5, 2.5)
    glue_doc.pages[0].add_shape(Shape::new_rect(3, 4.0, 2.0, 1.0, 1.0)); // x: 4..5, center (4.5, 2.5)
    let mut c = Shape::new_connector(10, 2.0, 2.5, 7.0, 2.5);
    c.cells.insert("BeginX".into(), Cell::formula(2.0, Unit::In, "Sheet.1!PinX + 0.5"));
    c.cells.insert("BeginY".into(), Cell::formula(2.5, Unit::In, "Sheet.1!PinY"));
    c.cells.insert("EndX".into(), Cell::formula(7.0, Unit::In, "Sheet.2!PinX - 0.5"));
    c.cells.insert("EndY".into(), Cell::formula(2.5, Unit::In, "Sheet.2!PinY"));
    glue_doc.pages[0].add_shape(c);
    glue_doc.pages[0].connects.push(Connect {
        from_sheet: 10,
        from_cell: "BeginX".into(),
        from_part: FROM_PART_BEGIN,
        to_sheet: 1,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });
    glue_doc.pages[0].connects.push(Connect {
        from_sheet: 10,
        from_cell: "EndX".into(),
        from_part: FROM_PART_END,
        to_sheet: 2,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    });
    glue_doc.next_id = 20;

    let (new_id, ops) = split_connector_with_shape_ops(&glue_doc, 0, 10, 3).unwrap();
    let mut hist = History::new();
    hist.run(&mut glue_doc, "Split with cells", ops);

    let c1_end_before = glue_doc.pages[0].shape(10).unwrap().line_1d.unwrap().end_x;
    let c2_begin_before = glue_doc.pages[0].shape(new_id).unwrap().line_1d.unwrap().begin_x;
    assert!((c1_end_before - 4.0).abs() < 0.05);
    assert!((c2_begin_before - 5.0).abs() < 0.05);

    // Trigger full ShapeSheet recalculation and confirm neither split endpoint snaps back!
    let _ = recalc_page(&mut glue_doc, 0);
    let c1 = glue_doc.pages[0].shape(10).unwrap();
    let c2 = glue_doc.pages[0].shape(new_id).unwrap();
    assert!(!c1.cells.contains_key("EndX") && !c1.cells.contains_key("EndY"));
    assert!(!c2.cells.contains_key("BeginX") && !c2.cells.contains_key("BeginY"));
    assert!((c1.line_1d.unwrap().end_x - c1_end_before).abs() < 1e-6);
    assert!((c2.line_1d.unwrap().begin_x - c2_begin_before).abs() < 1e-6);
}
