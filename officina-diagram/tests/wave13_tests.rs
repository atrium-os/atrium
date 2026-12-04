//! Wave 13 integration tests:
//! - Rich-text per-run inline formatting & Markdown runs engine (`richtext.rs`):
//!   `parse_inline_rich_text`, `format_inline_rich_text`, `apply_rich_text_style_ops`,
//!   `set_shape_rich_text_ops`, UTF-8 multi-byte safety, `MAX_TEXT_BYTES`/`MAX_TEXT_RUNS`
//!   ceilings, NaN/Inf guards, bullet idempotency, undo/redo, `.odiagram`, DrawItems, SVG.
//! - Interactive Table shape engine (`table.rs`):
//!   `create_table_ops`, `set_table_cell_ops`, `add_table_row_ops`, `add_table_col_ops`,
//!   `find_table_for_shape`, `read_table_grid`, `is_table_shape`, `MAX_TABLE_*` bounds,
//!   page-bounds clamping, undo/redo, `.odiagram` round-trip, DrawItems/SVG, validation.

use officina_core::history::History;
use officina_diagram::draw::{draw_page, DrawItem, DrawOptions};
use officina_diagram::model::{
    Cell, CharStyle, Color, Diagram, Fill, HAlign, ParaStyle, Shape, ShapeKind, ShapeText,
    TabStop, TextTransform,
};
use officina_diagram::native::{read_diagram, write_diagram};
use officina_diagram::richtext::{
    apply_rich_text_style_ops, format_inline_rich_text, parse_inline_rich_text,
    set_shape_rich_text_ops, RichTextPatch, BULLET_PREFIX, MAX_FONT_SIZE_PT, MAX_TEXT_BYTES,
    MAX_TEXT_RUNS, MIN_FONT_SIZE_PT, MONO_FONT_FAMILY,
};
use officina_diagram::routing::shape_page_aabb;
use officina_diagram::svg::write_page_svg;
use officina_diagram::table::{
    add_table_col_ops, add_table_row_ops, create_table_ops, find_table_for_shape, is_table_shape,
    read_table_grid, set_table_cell_ops, CELL_TABLE_COL, CELL_TABLE_COLS, CELL_TABLE_ID,
    CELL_TABLE_ROLE, CELL_TABLE_ROW, CELL_TABLE_ROWS, MAX_TABLE_CELLS, MAX_TABLE_COLS,
    MAX_TABLE_ROWS,
};
use officina_diagram::validate::{validate_diagram, RuleSet};
use officina_text::layout::FixedFonts;
use officina_text::paint::Item as TextPaintItem;

fn aabbs_strictly_overlap(a: [f64; 4], b: [f64; 4]) -> bool {
    let eps = 1e-4;
    a[0] + eps < b[2] && b[0] + eps < a[2] && a[1] + eps < b[3] && b[1] + eps < a[3]
}

// ── 1. Rich-Text Inline Parsing & Formatting ─────────────────────────────────

#[test]
fn inline_rich_text_roundtrip_bold_italic_mono_and_bullets() {
    let base_char = CharStyle::default();
    let base_para = ParaStyle::default();

    let cases = [
        "Plain sentence with no markup",
        "Hello **bold** world",
        "Some *italic* emphasis",
        "Use `cargo test` for checks",
        "Mix **bold**, *italic*, ***both***, and `mono` together",
        "- First item\n- Second **bold** item\n- Third *italic* and `code` item",
        "- **日本語** と *ééé* と `コード` 🚀\n- 次の行",
    ];

    for &src in &cases {
        let block = parse_inline_rich_text(src, &base_char, &base_para);
        assert!(
            !block.runs.is_empty(),
            "parsed runs must be non-empty for {src:?}"
        );
        let formatted = format_inline_rich_text(&block);
        assert_eq!(
            formatted, src,
            "round-trip mismatch for input {src:?}: block={block:?}"
        );
    }

    // Verify native multi-run styles directly on mixed input.
    let mixed = parse_inline_rich_text(
        "**Bold** and *Italic* and `Mono`",
        &base_char,
        &base_para,
    );
    assert_eq!(mixed.plain_string(), "Bold and Italic and Mono");
    let find_style = |needle: &str| -> &CharStyle {
        let run = mixed
            .runs
            .iter()
            .find(|r| r.text == needle)
            .unwrap_or_else(|| panic!("missing run {needle:?} in {:?}", mixed.runs));
        mixed
            .char_styles
            .iter()
            .find(|c| c.ix == run.char_ix)
            .expect("matching char style")
    };
    assert!(find_style("Bold").bold);
    assert!(!find_style("Bold").italic);
    assert!(find_style("Italic").italic);
    assert!(!find_style("Italic").bold);
    assert_eq!(find_style("Mono").font, MONO_FONT_FAMILY);

    // Bullet lines convert `- ` to canonical `• ` matching `.vsdx`/`.odg`.
    let bulleted = parse_inline_rich_text("- Alpha\n- **Beta**", &base_char, &base_para);
    assert_eq!(
        bulleted.plain_string(),
        format!("{BULLET_PREFIX}Alpha\n{BULLET_PREFIX}Beta")
    );
}

#[test]
fn inline_rich_text_handles_unbalanced_markers_control_chars_utf8_and_bounds() {
    let base_char = CharStyle::default();
    let base_para = ParaStyle::default();

    // Unbalanced markers must never panic or drop literal characters.
    let unbalanced = [
        "*",
        "**",
        "***",
        "****",
        "`",
        "``",
        "2 * 3 = 6",
        "a * b * c",
        "start **unclosed bold",
        "start *unclosed italic",
        "start `unclosed code",
        "**bold with `unclosed**",
        "日本語 **未閉じ *イタリック* ééé",
    ];
    for &src in &unbalanced {
        let block = parse_inline_rich_text(src, &base_char, &base_para);
        assert!(!block.plain_string().is_empty(), "must retain text for {src:?}");
        let _ = format_inline_rich_text(&block);
    }

    // Control characters stripped; CRLF normalized to LF.
    let ctrl = parse_inline_rich_text("A\x00B\x07C\r\nD\x1BE\rF\tG", &base_char, &base_para);
    assert_eq!(ctrl.plain_string(), "ABC\nDE\nF\tG");

    // Multi-byte UTF-8 input exceeding MAX_TEXT_BYTES truncates safely on char boundary.
    let huge_utf8 = "日本語ééé".repeat((MAX_TEXT_BYTES / 6) + 512);
    assert!(huge_utf8.len() > MAX_TEXT_BYTES);
    let bounded = parse_inline_rich_text(&huge_utf8, &base_char, &base_para);
    let total_bytes: usize = bounded.runs.iter().map(|r| r.text.len()).sum();
    assert!(total_bytes <= MAX_TEXT_BYTES);
    assert!(total_bytes >= MAX_TEXT_BYTES - 16);
    assert!(bounded.runs.len() <= MAX_TEXT_RUNS);

    // Excessive run count is strictly capped at MAX_TEXT_RUNS.
    let many_runs = "**a** *b* ".repeat(MAX_TEXT_RUNS + 200);
    let capped = parse_inline_rich_text(&many_runs, &base_char, &base_para);
    assert!(capped.runs.len() <= MAX_TEXT_RUNS);
    let capped_bytes: usize = capped.runs.iter().map(|r| r.text.len()).sum();
    assert!(capped_bytes <= MAX_TEXT_BYTES);

    // Pathological unmatched delimiter input must complete linearly (no O(n^2) hang).
    let adversarial = "*a ".repeat(20_000);
    let adv_block = parse_inline_rich_text(&adversarial, &base_char, &base_para);
    assert_eq!(adv_block.plain_string().len(), adversarial.len());
}

// ── 2. Rich-Text Style Patches, Set Rich Text, Undo/Redo, Draw & SVG ─────────

#[test]
fn rich_text_style_patch_clamps_guards_toggles_bullets_undo_redo_and_renders() {
    let mut doc = Diagram::new();
    let shape_id = doc.alloc_id();
    let mut s = Shape::new_rect(shape_id, 1.0, 2.0, 3.5, 1.8);
    s.text = ShapeText::plain("Overview\n\nNext steps");
    doc.pages[0].add_shape(s);

    let initial = doc.clone();
    let mut history = History::new();

    // Non-finite font sizes and deltas must be rejected cleanly without mutating doc.
    assert!(apply_rich_text_style_ops(
        &doc,
        0,
        shape_id,
        &RichTextPatch {
            font_size_pt: Some(f64::NAN),
            ..Default::default()
        },
    )
    .is_err());
    assert!(apply_rich_text_style_ops(
        &doc,
        0,
        shape_id,
        &RichTextPatch {
            font_size_pt: Some(f64::INFINITY),
            ..Default::default()
        },
    )
    .is_err());
    assert!(apply_rich_text_style_ops(
        &doc,
        0,
        shape_id,
        &RichTextPatch {
            font_size_delta_pt: Some(f64::NEG_INFINITY),
            ..Default::default()
        },
    )
    .is_err());
    assert!(apply_rich_text_style_ops(&doc, 99, shape_id, &RichTextPatch::default()).is_err());
    assert!(apply_rich_text_style_ops(&doc, 0, 9999, &RichTextPatch::default()).is_err());

    // Apply bold + italic + underline + color + clamped size + bullets + left align.
    let accent = Color::rgb(0xDC, 0x26, 0x26);
    let ops = apply_rich_text_style_ops(
        &doc,
        0,
        shape_id,
        &RichTextPatch {
            bold: Some(true),
            italic: Some(true),
            underline: Some(true),
            color: Some(accent),
            font_size_pt: Some(500.0), // must clamp to MAX_FONT_SIZE_PT (144.0)
            font_size_delta_pt: None,
            bullet: Some(true),
            align: Some(HAlign::Left),
        },
    )
    .expect("apply patch");
    history.run(&mut doc, "Rich Text Style", ops);

    let styled = doc.pages[0].shape(shape_id).expect("shape");
    assert_eq!(
        styled.text.plain_string(),
        format!("{BULLET_PREFIX}Overview\n\n{BULLET_PREFIX}Next steps"),
        "bullets should prefix non-empty paragraphs and leave blank line empty"
    );
    let cs = &styled.text.char_styles[0];
    assert!(cs.bold && cs.italic && cs.underline);
    assert_eq!(cs.color, accent);
    assert!((cs.size_pt - MAX_FONT_SIZE_PT).abs() < 1e-9);
    assert_eq!(styled.text.para_styles[0].align, HAlign::Left);

    // Re-enabling bullets is strictly idempotent (never duplicates `• `).
    let ops_dup = apply_rich_text_style_ops(
        &doc,
        0,
        shape_id,
        &RichTextPatch {
            bullet: Some(true),
            font_size_delta_pt: Some(-1000.0), // clamps down to MIN_FONT_SIZE_PT (4.0)
            ..Default::default()
        },
    )
    .expect("idempotent bullets + min clamp");
    history.run(&mut doc, "Clamp Min & Idempotent Bullet", ops_dup);
    let after_min = doc.pages[0].shape(shape_id).expect("shape");
    assert_eq!(
        after_min.text.plain_string(),
        format!("{BULLET_PREFIX}Overview\n\n{BULLET_PREFIX}Next steps")
    );
    assert!((after_min.text.char_styles[0].size_pt - MIN_FONT_SIZE_PT).abs() < 1e-9);

    // Set readable font size for rendering verification and verify DrawItems + SVG.
    let ops_vis = apply_rich_text_style_ops(
        &doc,
        0,
        shape_id,
        &RichTextPatch {
            font_size_pt: Some(14.0),
            ..Default::default()
        },
    )
    .expect("set 14pt");
    history.run(&mut doc, "Set 14pt", ops_vis);

    let items = draw_page(&doc, 0, &FixedFonts, &DrawOptions::default());
    let text_item = items
        .iter()
        .find_map(|it| match it {
            DrawItem::Text {
                shape_id: sid,
                items: titems,
                plain_text,
                ..
            } if *sid == shape_id => Some((titems, plain_text)),
            _ => None,
        })
        .expect("DrawItem::Text emitted");
    assert!(text_item.1.contains("Overview"));
    assert!(
        text_item
            .0
            .iter()
            .any(|ti| matches!(ti, TextPaintItem::Rect { .. })),
        "underlined text must emit underline Rect paint item"
    );
    assert!(
        text_item
            .0
            .iter()
            .any(|ti| matches!(ti, TextPaintItem::Glyphs(g) if (g.color & 0x00FF_FFFF) == 0xDC_2626)),
        "colored text must propagate RGB #dc2626 into GlyphRun"
    );

    let svg = write_page_svg(&doc, 0, &FixedFonts, &DrawOptions::default());
    assert!(svg.contains("<svg") && svg.contains("</svg>"));
    assert!(svg.contains("#dc2626"));
    assert!(svg.contains("Overview"));

    // Toggle bullets OFF cleanly removes `• ` without touching text.
    let ops_off = apply_rich_text_style_ops(
        &doc,
        0,
        shape_id,
        &RichTextPatch {
            bullet: Some(false),
            ..Default::default()
        },
    )
    .expect("bullets off");
    history.run(&mut doc, "Bullets Off", ops_off);
    assert_eq!(
        doc.pages[0].shape(shape_id).unwrap().text.plain_string(),
        "Overview\n\nNext steps"
    );

    // Undo all 4 transactions back to bit-exact initial document, then redo.
    for _ in 0..4 {
        assert!(history.undo(&mut doc).is_some());
    }
    assert_eq!(doc, initial);
    for _ in 0..4 {
        assert!(history.redo(&mut doc).is_some());
    }
    assert_eq!(
        doc.pages[0].shape(shape_id).unwrap().text.plain_string(),
        "Overview\n\nNext steps"
    );
}

#[test]
fn set_shape_rich_text_preserves_base_style_and_roundtrips_odiagram() {
    let mut doc = Diagram::new();
    let sid = doc.alloc_id();
    let mut s = Shape::new_rect(sid, 1.0, 1.0, 4.0, 1.5);
    let custom_color = Color::rgb(0x1D, 0x4E, 0xD8);
    s.text = ShapeText {
        runs: Vec::new(),
        char_styles: vec![CharStyle {
            ix: 0,
            font: "Inter".into(),
            size_pt: 13.0,
            color: custom_color,
            ..CharStyle::default()
        }],
        para_styles: vec![ParaStyle {
            ix: 0,
            align: HAlign::Right,
            ..ParaStyle::default()
        }],
        tabs: vec![TabStop {
            pos_in: 1.5,
            align: HAlign::Left,
        }],
        fields: Vec::new(),
        xform: Some(TextTransform {
            pin_x: 2.0,
            pin_y: 0.75,
            loc_pin_x: 2.0,
            loc_pin_y: 0.75,
            width: 3.8,
            height: 1.2,
            angle: 0.0,
        }),
    };
    doc.pages[0].add_shape(s);

    let mut history = History::new();
    let ops = set_shape_rich_text_ops(
        &doc,
        0,
        sid,
        "- **Launch** `v1.0`\n- *Verify* metrics",
    )
    .expect("set rich text");
    history.run(&mut doc, "Set Rich Text", ops);

    let updated = doc.pages[0].shape(sid).expect("shape");
    assert_eq!(updated.text.char_styles[0].font, "Inter");
    assert!((updated.text.char_styles[0].size_pt - 13.0).abs() < 1e-9);
    assert_eq!(updated.text.char_styles[0].color, custom_color);
    assert!(!updated.text.char_styles[0].bold);
    assert_eq!(updated.text.para_styles[0].align, HAlign::Right);
    assert_eq!(updated.text.tabs.len(), 1);
    assert!(updated.text.xform.is_some());
    assert_eq!(
        format_inline_rich_text(&updated.text),
        "- **Launch** `v1.0`\n- *Verify* metrics"
    );

    // Repeating set_shape_rich_text_ops with plain text must NOT inherit stale bold from prior runs.
    let ops_plain = set_shape_rich_text_ops(&doc, 0, sid, "Plain follow-up").expect("plain");
    history.run(&mut doc, "Set Plain", ops_plain);
    let plain_shape = doc.pages[0].shape(sid).unwrap();
    assert!(!plain_shape.text.char_styles[0].bold);
    assert_eq!(plain_shape.text.char_styles[0].font, "Inter");
    assert_eq!(plain_shape.text.char_styles[0].color, custom_color);

    // Undo back to rich text, then `.odiagram` binary round-trip.
    assert!(history.undo(&mut doc).is_some());
    let bytes = write_diagram(&doc, None).expect("write odiagram");
    let decoded = read_diagram(&bytes).expect("read odiagram");
    let rt_shape = decoded.pages[0].shape(sid).expect("round-trip shape");
    assert_eq!(
        format_inline_rich_text(&rt_shape.text),
        "- **Launch** `v1.0`\n- *Verify* metrics"
    );
    assert_eq!(rt_shape.text.char_styles[0].font, "Inter");
}

// ── 3. Interactive Table Shape Engine ────────────────────────────────────────

#[test]
fn table_create_edit_grow_lookup_undo_redo_roundtrip_and_render() {
    let mut doc = Diagram::new();
    let initial = doc.clone();
    let mut history = History::new();

    // 1. Create a 3x3 table with explicit headers.
    let (table_id, create_ops) =
        create_table_ops(&doc, 0, 3, 3, &["Service", "Owner", "Status"]).expect("create table");
    history.run(&mut doc, "Create Table", create_ops);

    let page = &doc.pages[0];
    let table = page.shape(table_id).expect("table root");
    assert_eq!(table.kind, ShapeKind::Group);
    assert!(is_table_shape(table));
    assert_eq!(
        table.cells.get(CELL_TABLE_ROLE).and_then(|c| c.val.as_str()),
        Some("table")
    );
    assert_eq!(
        table.cells.get(CELL_TABLE_ROWS).and_then(|c| c.val.as_str()),
        Some("3")
    );
    assert_eq!(
        table.cells.get(CELL_TABLE_COLS).and_then(|c| c.val.as_str()),
        Some("3")
    );
    assert_eq!(table.children.len(), 9);
    assert_eq!(find_table_for_shape(page, table_id), Some((table_id, None)));

    // Verify header bold styling, alternating data row striping, uniform borders, and metadata.
    let mut header_fill = None;
    let mut odd_fill = None;
    let mut even_fill = None;
    let mut cell_aabbs = Vec::new();
    for &cid in &table.children {
        let c = page.shape(cid).expect("cell");
        assert!(is_table_shape(c));
        let (tid, coords) = find_table_for_shape(page, cid).expect("find_table_for_shape cell");
        assert_eq!(tid, table_id);
        let (r, col) = coords.expect("cell coords");
        assert_eq!(
            c.cells.get(CELL_TABLE_ID).and_then(|v| v.val.as_str()),
            Some(table_id.to_string().as_str())
        );
        assert_eq!(
            c.cells.get(CELL_TABLE_ROW).and_then(|v| v.val.as_str()),
            Some(r.to_string().as_str())
        );
        assert_eq!(
            c.cells.get(CELL_TABLE_COL).and_then(|v| v.val.as_str()),
            Some(col.to_string().as_str())
        );
        if r == 0 {
            assert!(c.text.char_styles[0].bold, "header cell must be bold");
            header_fill = c.style.fill.clone();
        } else if r % 2 == 1 {
            assert!(!c.text.char_styles[0].bold);
            odd_fill = c.style.fill.clone();
        } else {
            assert!(!c.text.char_styles[0].bold);
            even_fill = c.style.fill.clone();
        }
        assert!(c.style.stroke.as_ref().and_then(|s| s.color).is_some());
        let bb = shape_page_aabb(page, cid).expect("cell aabb");
        assert!(bb[0] >= -1e-6 && bb[1] >= -1e-6);
        assert!(bb[2] <= page.width_in + 1e-6 && bb[3] <= page.height_in + 1e-6);
        cell_aabbs.push(bb);
    }
    assert_ne!(header_fill, odd_fill);
    assert_ne!(odd_fill, even_fill);
    assert!(matches!(header_fill, Some(Fill::Solid(_))));
    for i in 0..cell_aabbs.len() {
        for j in (i + 1)..cell_aabbs.len() {
            assert!(
                !aabbs_strictly_overlap(cell_aabbs[i], cell_aabbs[j]),
                "table cells must not overlap: {:?} vs {:?}",
                cell_aabbs[i],
                cell_aabbs[j]
            );
        }
    }

    let (rows, cols, grid) = read_table_grid(page, table_id).expect("read_table_grid");
    assert_eq!((rows, cols), (3, 3));
    assert_eq!(grid[0], vec!["Service", "Owner", "Status"]);
    assert_eq!(grid[1], vec!["", "", ""]);
    assert_eq!(grid[2], vec!["", "", ""]);

    // 2. Edit a single cell with inline rich text without disturbing siblings.
    let edit_ops = set_table_cell_ops(&doc, 0, table_id, 1, 0, "**frescod** (`gpu`)")
        .expect("set cell (1,0)");
    history.run(&mut doc, "Edit Cell", edit_ops);
    let edit_ops2 =
        set_table_cell_ops(&doc, 0, table_id, 1, 2, "*Ready*").expect("set cell (1,2)");
    history.run(&mut doc, "Edit Cell 2", edit_ops2);

    let (_, _, grid_after_edit) = read_table_grid(&doc.pages[0], table_id).expect("grid");
    assert_eq!(grid_after_edit[0], vec!["Service", "Owner", "Status"]);
    assert_eq!(grid_after_edit[1], vec!["frescod (gpu)", "", "Ready"]);
    assert_eq!(grid_after_edit[2], vec!["", "", ""]);

    // Verify rich runs landed on cell (1, 0).
    let cell_1_0 = doc.pages[0]
        .shapes
        .iter()
        .find(|s| {
            find_table_for_shape(&doc.pages[0], s.id) == Some((table_id, Some((1, 0))))
        })
        .expect("cell (1,0)");
    assert_eq!(
        format_inline_rich_text(&cell_1_0.text),
        "**frescod** (`gpu`)"
    );

    // 3. Add a row (3x3 -> 4x3) and add a column (4x3 -> 4x4).
    let row_ops = add_table_row_ops(&doc, 0, table_id).expect("add row");
    history.run(&mut doc, "Add Table Row", row_ops);
    let col_ops = add_table_col_ops(&doc, 0, table_id).expect("add col");
    history.run(&mut doc, "Add Table Col", col_ops);

    let (r4, c4, grid4) = read_table_grid(&doc.pages[0], table_id).expect("grid 4x4");
    assert_eq!((r4, c4), (4, 4));
    assert_eq!(grid4[0], vec!["Service", "Owner", "Status", "Column 4"]);
    assert_eq!(grid4[1], vec!["frescod (gpu)", "", "Ready", ""]);
    assert_eq!(grid4[3], vec!["", "", "", ""]);
    assert_eq!(doc.pages[0].shape(table_id).unwrap().children.len(), 16);

    // Every cell after growth must remain non-overlapping and inside page bounds.
    let page = &doc.pages[0];
    let table_aabb = shape_page_aabb(page, table_id).expect("table aabb");
    assert!(table_aabb[0] >= -1e-6 && table_aabb[1] >= -1e-6);
    assert!(table_aabb[2] <= page.width_in + 1e-6 && table_aabb[3] <= page.height_in + 1e-6);
    let grown_bbs: Vec<[f64; 4]> = page
        .shape(table_id)
        .unwrap()
        .children
        .iter()
        .map(|&cid| shape_page_aabb(page, cid).expect("grown cell aabb"))
        .collect();
    for i in 0..grown_bbs.len() {
        assert!(grown_bbs[i][0] >= -1e-6 && grown_bbs[i][1] >= -1e-6);
        assert!(grown_bbs[i][2] <= page.width_in + 1e-6 && grown_bbs[i][3] <= page.height_in + 1e-6);
        for j in (i + 1)..grown_bbs.len() {
            assert!(!aabbs_strictly_overlap(grown_bbs[i], grown_bbs[j]));
        }
    }

    // 4. Verify DrawItems, SVG export, and Diagram Validation.
    let draw_items = draw_page(&doc, 0, &FixedFonts, &DrawOptions::default());
    let path_count = draw_items
        .iter()
        .filter(|it| matches!(it, DrawItem::Path { shape_id: Some(_), .. }))
        .count();
    let text_count = draw_items
        .iter()
        .filter(|it| matches!(it, DrawItem::Text { .. }))
        .count();
    assert!(path_count >= 16, "all 16 table cells must emit vector paths");
    assert!(text_count >= 6, "populated headers and edited cells must emit DrawItem::Text");

    let svg = write_page_svg(&doc, 0, &FixedFonts, &DrawOptions::default());
    assert!(svg.contains("<svg") && svg.contains("</svg>"));
    assert!(svg.contains("Service"));
    assert!(svg.contains("frescod"));
    assert!(svg.contains("Ready"));

    let issues = validate_diagram(&doc, RuleSet::All);
    assert!(
        !issues
            .iter()
            .any(|i| i.rule_id == "SHAPE_OUT_OF_PAGE_BOUNDS" || i.rule_id == "SHAPE_EMPTY_LABEL"),
        "table must pass bounds and label validation: {issues:?}"
    );

    // 5. `.odiagram` binary round-trip preserves full table & rich cell text.
    let bytes = write_diagram(&doc, None).expect("write odiagram");
    let decoded = read_diagram(&bytes).expect("read odiagram");
    assert_eq!(
        read_table_grid(&decoded.pages[0], table_id),
        Some((4, 4, grid4.clone()))
    );

    // 6. Undo/Redo back to empty initial diagram and forward again.
    for _ in 0..5 {
        assert!(history.undo(&mut doc).is_some());
    }
    assert_eq!(doc, initial);
    for _ in 0..5 {
        assert!(history.redo(&mut doc).is_some());
    }
    assert_eq!(read_table_grid(&doc.pages[0], table_id), Some((4, 4, grid4)));
}

#[test]
fn table_enforces_hard_bounds_tiny_pages_and_hostile_metadata() {
    let mut doc = Diagram::new();

    // Dimension bounds on creation.
    assert!(create_table_ops(&doc, 0, 0, 3, &[]).is_err());
    assert!(create_table_ops(&doc, 0, 3, 0, &[]).is_err());
    assert!(create_table_ops(&doc, 0, MAX_TABLE_ROWS + 1, 1, &[]).is_err());
    assert!(create_table_ops(&doc, 0, 1, MAX_TABLE_COLS + 1, &[]).is_err());
    assert!(create_table_ops(&doc, 0, 17, 16, &[]).is_err()); // 272 > MAX_TABLE_CELLS (256)
    assert!(create_table_ops(&doc, 99, 2, 2, &[]).is_err());

    // Exact ceiling (16x16 = 256 cells) succeeds, and subsequent add_row/add_col are rejected!
    let mut history = History::new();
    let (max_tid, ops_max) =
        create_table_ops(&doc, 0, 16, 16, &["A"]).expect("16x16 = MAX_TABLE_CELLS");
    history.run(&mut doc, "Create Max Table", ops_max);
    assert_eq!(
        doc.pages[0].shape(max_tid).unwrap().children.len(),
        MAX_TABLE_CELLS
    );
    assert!(add_table_row_ops(&doc, 0, max_tid).is_err());
    assert!(add_table_col_ops(&doc, 0, max_tid).is_err());
    assert!(set_table_cell_ops(&doc, 0, max_tid, 16, 0, "oob").is_err());
    assert!(set_table_cell_ops(&doc, 0, max_tid, 0, 16, "oob").is_err());

    // Exact MAX_TABLE_ROWS (32x1) rejects add_row; exact MAX_TABLE_COLS (1x16) rejects add_col.
    let mut doc_r = Diagram::new();
    let (tid_r, ops_r) = create_table_ops(&doc_r, 0, MAX_TABLE_ROWS, 1, &[]).expect("32x1");
    history.run(&mut doc_r, "32x1", ops_r);
    assert!(add_table_row_ops(&doc_r, 0, tid_r).is_err());

    let mut doc_c = Diagram::new();
    let (tid_c, ops_c) = create_table_ops(&doc_c, 0, 1, MAX_TABLE_COLS, &[]).expect("1x16");
    history.run(&mut doc_c, "1x16", ops_c);
    assert!(add_table_col_ops(&doc_c, 0, tid_c).is_err());

    // Tiny page clamping: table and added rows/cols stay strictly inside tiny page bounds.
    let mut tiny = Diagram::new();
    tiny.pages[0].width_in = 2.0;
    tiny.pages[0].height_in = 1.5;
    let (tiny_tid, tiny_ops) =
        create_table_ops(&tiny, 0, 6, 4, &["A", "B", "C", "D"]).expect("tiny page table");
    history.run(&mut tiny, "Tiny Table", tiny_ops);
    let r_ops = add_table_row_ops(&tiny, 0, tiny_tid).expect("tiny add row");
    history.run(&mut tiny, "Tiny Add Row", r_ops);
    let c_ops = add_table_col_ops(&tiny, 0, tiny_tid).expect("tiny add col");
    history.run(&mut tiny, "Tiny Add Col", c_ops);
    let bb = shape_page_aabb(&tiny.pages[0], tiny_tid).expect("tiny aabb");
    assert!(bb[0] >= -1e-6 && bb[1] >= -1e-6);
    assert!(bb[2] <= 2.0 + 1e-6 && bb[3] <= 1.5 + 1e-6);

    // Hostile/corrupted metadata returns None / Err safely without panic or huge alloc.
    let mut hostile = Diagram::new();
    let bogus_id = hostile.alloc_id();
    let mut bogus = Shape::new_rect(bogus_id, 1.0, 1.0, 2.0, 2.0);
    bogus.kind = ShapeKind::Group;
    bogus
        .cells
        .insert(CELL_TABLE_ROLE.into(), Cell::str("table"));
    bogus
        .cells
        .insert(CELL_TABLE_ROWS.into(), Cell::str("999999"));
    bogus
        .cells
        .insert(CELL_TABLE_COLS.into(), Cell::str("999999"));
    hostile.pages[0].add_shape(bogus);
    assert!(read_table_grid(&hostile.pages[0], bogus_id).is_none());
    assert!(find_table_for_shape(&hostile.pages[0], bogus_id).is_none());
    assert!(add_table_row_ops(&hostile, 0, bogus_id).is_err());

    let orphan_id = hostile.alloc_id();
    let mut orphan = Shape::new_rect(orphan_id, 1.0, 1.0, 1.0, 1.0);
    orphan
        .cells
        .insert(CELL_TABLE_ROLE.into(), Cell::str("cell"));
    orphan
        .cells
        .insert(CELL_TABLE_ID.into(), Cell::str("424242"));
    orphan.cells.insert(CELL_TABLE_ROW.into(), Cell::str("0"));
    orphan.cells.insert(CELL_TABLE_COL.into(), Cell::str("0"));
    hostile.pages[0].add_shape(orphan);
    assert!(find_table_for_shape(&hostile.pages[0], orphan_id).is_none());

    let plain_id = hostile.alloc_id();
    let plain = Shape::new_rect(plain_id, 1.0, 1.0, 1.0, 1.0);
    assert!(!is_table_shape(&plain));
    hostile.pages[0].add_shape(plain);
    assert!(find_table_for_shape(&hostile.pages[0], plain_id).is_none());
    assert!(set_table_cell_ops(&hostile, 0, plain_id, 0, 0, "x").is_err());
}
