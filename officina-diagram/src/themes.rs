//! Built-in clean-room color & typography themes (`docs/spec/officina-diagram.md`).
//!
//! Provides 6 curated DrawingML/Visio-compatible 12-slot [`Theme`] presets
//! (`dk1`, `lt1`, `dk2`, `lt2`, `accent1..accent6`, `hlink`, `folHlink` plus
//! major/minor fonts) and an atomic undoable [`apply_theme_ops`] helper that
//! updates `doc.theme`, recalculates `THEMEVAL`/`THEMEGUARD` ShapeSheet cells
//! across all pages, and synchronizes theme-driven visual styles and text fields.

use crate::model::{
    CellVal, CharStyle, Color, Diagram, Fill, Shape, Theme,
};
use crate::ops::DiagramOp;
use crate::shapesheet::recalc_dirty;

/// Canonical names of all 6 built-in themes in display order.
pub const BUILTIN_THEME_NAMES: [&str; 6] = [
    "Atrium Classic",
    "Nordic Slate",
    "Terracotta Warm",
    "Blueprint Technical",
    "Forest Editorial",
    "High-Contrast Monochrome",
];

/// Curated built-in color and typography theme preset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemePreset {
    /// Stable lowercase slug identifier (e.g. `"atrium-classic"`).
    pub id: &'static str,
    /// Human-readable display name (e.g. `"Atrium Classic"`).
    pub name: &'static str,
    /// Short one-line description of the theme palette and typography.
    pub description: &'static str,
    /// Full DrawingML/Visio-compatible 12-slot color palette and major/minor fonts.
    pub theme: Theme,
}

/// Returns all 6 clean-room curated built-in theme presets.
pub fn builtin_themes() -> Vec<ThemePreset> {
    vec![
        ThemePreset {
            id: "atrium-classic",
            name: "Atrium Classic",
            description: "Crisp cobalt and warm amber accents on clean neutral ink with IBM Plex Sans.",
            theme: Theme {
                name: "Atrium Classic".into(),
                colors: [
                    0x1A1D21, // dk1
                    0xFFFFFF, // lt1
                    0x374151, // dk2
                    0xF3F4F6, // lt2
                    0x2563EB, // accent1
                    0xEA580C, // accent2
                    0x64748B, // accent3
                    0xD97706, // accent4
                    0x0891B2, // accent5
                    0x16A34A, // accent6
                    0x1D4ED8, // hlink
                    0x7C3AED, // folHlink
                ],
                major_font: "IBM Plex Sans".into(),
                minor_font: "IBM Plex Sans".into(),
            },
        },
        ThemePreset {
            id: "nordic-slate",
            name: "Nordic Slate",
            description: "Cool fjord blue, glacier teal, and frosted slate tones with Inter headings.",
            theme: Theme {
                name: "Nordic Slate".into(),
                colors: [
                    0x1E293B, // dk1
                    0xF8FAFC, // lt1
                    0x334155, // dk2
                    0xE2E8F0, // lt2
                    0x3B82F6, // accent1
                    0x0EA5E9, // accent2
                    0x64748B, // accent3
                    0x14B8A6, // accent4
                    0x6366F1, // accent5
                    0x0D9488, // accent6
                    0x0284C7, // hlink
                    0x4F46E5, // folHlink
                ],
                major_font: "Inter".into(),
                minor_font: "IBM Plex Sans".into(),
            },
        },
        ThemePreset {
            id: "terracotta-warm",
            name: "Terracotta Warm",
            description: "Sunlit clay, ochre, and olive accents over warm parchment with Source Serif 4 headings.",
            theme: Theme {
                name: "Terracotta Warm".into(),
                colors: [
                    0x292524, // dk1
                    0xFFFBF5, // lt1
                    0x44403C, // dk2
                    0xF5EFE6, // lt2
                    0xC2410C, // accent1
                    0xB45309, // accent2
                    0x78716C, // accent3
                    0x65A30D, // accent4
                    0x0F766E, // accent5
                    0x9F1239, // accent6
                    0xB45309, // hlink
                    0x9A3412, // folHlink
                ],
                major_font: "Source Serif 4".into(),
                minor_font: "IBM Plex Sans".into(),
            },
        },
        ThemePreset {
            id: "blueprint-technical",
            name: "Blueprint Technical",
            description: "Engineering cyanotype navy, drafting blue, and redline markup with IBM Plex Mono headings.",
            theme: Theme {
                name: "Blueprint Technical".into(),
                colors: [
                    0x0F172A, // dk1
                    0xF0F7FF, // lt1
                    0x1E3A5F, // dk2
                    0xDBEAFE, // lt2
                    0x0369A1, // accent1
                    0x0284C7, // accent2
                    0x475569, // accent3
                    0x0891B2, // accent4
                    0x1D4ED8, // accent5
                    0xE11D48, // accent6
                    0x0369A1, // hlink
                    0x4338CA, // folHlink
                ],
                major_font: "IBM Plex Mono".into(),
                minor_font: "IBM Plex Sans".into(),
            },
        },
        ThemePreset {
            id: "forest-editorial",
            name: "Forest Editorial",
            description: "Botanical spruce, moss, and harvest gold over ivory paper with Newsreader headings.",
            theme: Theme {
                name: "Forest Editorial".into(),
                colors: [
                    0x14261C, // dk1
                    0xFAFAF7, // lt1
                    0x2D4739, // dk2
                    0xEAF0EC, // lt2
                    0x15803D, // accent1
                    0x4D7C0F, // accent2
                    0x577063, // accent3
                    0xCA8A04, // accent4
                    0x0F766E, // accent5
                    0x92400E, // accent6
                    0x166534, // hlink
                    0x6B4C35, // folHlink
                ],
                major_font: "Newsreader".into(),
                minor_font: "IBM Plex Sans".into(),
            },
        },
        ThemePreset {
            id: "high-contrast-monochrome",
            name: "High-Contrast Monochrome",
            description: "Print-ready WCAG AAA grayscale hierarchy with crisp black ink and pure white canvas.",
            theme: Theme {
                name: "High-Contrast Monochrome".into(),
                colors: [
                    0x000000, // dk1
                    0xFFFFFF, // lt1
                    0x262626, // dk2
                    0xE5E5E5, // lt2
                    0x171717, // accent1
                    0x404040, // accent2
                    0x525252, // accent3
                    0x737373, // accent4
                    0xA3A3A3, // accent5
                    0x2E2E2E, // accent6
                    0x000000, // hlink
                    0x404040, // folHlink
                ],
                major_font: "IBM Plex Sans".into(),
                minor_font: "IBM Plex Sans".into(),
            },
        },
    ]
}

/// Finds a built-in [`ThemePreset`] by display name or slug id (case-insensitive).
pub fn find_builtin_theme(name_or_id: &str) -> Option<ThemePreset> {
    let needle = name_or_id.trim();
    builtin_themes()
        .into_iter()
        .find(|p| p.name.eq_ignore_ascii_case(needle) || p.id.eq_ignore_ascii_case(needle))
}

/// Builds a single atomic undoable transaction (`Vec<DiagramOp>`) that applies `preset`
/// to `doc`:
///
/// 1. Updates `doc.theme` via [`DiagramOp::SetTheme`].
/// 2. Recalculates every `THEMEVAL`/`THEMEGUARD` ShapeSheet formula cell (and its
///    transitive dependents) across all pages.
/// 3. Synchronizes theme-driven style cells (`FillForegnd`, `LineColor`, `TextBkgnd`,
///    `Char.Color`, `Char.Font`) into the shape's resolved `ShapeStyle`/`ShapeText` and
///    refreshes any live `<fld>` text fields referencing theme values.
pub fn apply_theme_ops(doc: &Diagram, preset: &ThemePreset) -> Vec<DiagramOp> {
    let mut ops = Vec::new();
    ops.push(DiagramOp::SetTheme {
        theme: preset.theme.clone(),
    });

    // Lightweight scratch clone excluding potentially large `media` / `opaque_parts` blobs,
    // which ShapeSheet formula evaluation never accesses.
    let mut sim = Diagram {
        title: doc.title.clone(),
        theme: preset.theme.clone(),
        palette: doc.palette.clone(),
        face_names: doc.face_names.clone(),
        style_sheets: doc.style_sheets.clone(),
        masters: doc.masters.clone(),
        pages: doc.pages.clone(),
        media: Vec::new(),
        opaque_parts: Vec::new(),
        doc_cells: doc.doc_cells.clone(),
        next_id: doc.next_id,
        comment_authors: Vec::new(),
        comments: Vec::new(),
    };

    for page_idx in 0..sim.pages.len() {
        let seeds: Vec<(u32, String)> = sim.pages[page_idx]
            .shapes
            .iter()
            .flat_map(|s| {
                let sid = s.id;
                s.cells.iter().filter_map(move |(name, cell)| {
                    if cell.del {
                        return None;
                    }
                    let f = cell.formula.as_deref()?;
                    if formula_references_theme(f) {
                        Some((sid, name.clone()))
                    } else {
                        None
                    }
                })
            })
            .collect();

        let has_theme_fields = sim.pages[page_idx].shapes.iter().any(|s| {
            s.text
                .fields
                .iter()
                .any(|fld| formula_references_theme(&fld.formula))
        });

        if seeds.is_empty() && !has_theme_fields {
            continue;
        }

        // Recalculates all `THEMEVAL`/`THEMEGUARD` seeds, their transitive dependents,
        // and refreshes `<fld>` cached text on the page.
        let _ = recalc_dirty(&mut sim, page_idx, &seeds);

        let page_id = sim.pages[page_idx].id;
        let orig_page = &doc.pages[page_idx];

        for shape_idx in 0..sim.pages[page_idx].shapes.len() {
            let sid = sim.pages[page_idx].shapes[shape_idx].id;
            let Some(orig_shape) = orig_page.shape(sid) else {
                continue;
            };

            // Identify cells that changed (or are theme-driven style cells) and synchronize
            // style/text fields on the simulated shape before emitting minimal diff ops.
            let mut style_updates: Vec<(String, CellVal)> = Vec::new();
            for (name, new_cell) in &sim.pages[page_idx].shapes[shape_idx].cells {
                let changed = orig_shape.cells.get(name) != Some(new_cell);
                let is_theme_formula = !new_cell.del
                    && new_cell
                        .formula
                        .as_deref()
                        .is_some_and(formula_references_theme);
                if changed {
                    ops.push(DiagramOp::SetShapeCell {
                        page_id,
                        shape_id: sid,
                        name: name.clone(),
                        cell: Some(new_cell.clone()),
                    });
                }
                if changed || is_theme_formula {
                    style_updates.push((name.clone(), new_cell.val.clone()));
                }
            }

            let sim_shape = &mut sim.pages[page_idx].shapes[shape_idx];
            for (name, val) in &style_updates {
                sync_theme_cell_to_visuals(sim_shape, name, val);
            }

            if sim_shape.style != orig_shape.style {
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(sim_shape.style.clone()),
                });
            }
            if sim_shape.text != orig_shape.text {
                ops.push(DiagramOp::SetShapeText {
                    page_id,
                    shape_id: sid,
                    text: Box::new(sim_shape.text.clone()),
                });
            }
            if sim_shape.xform != orig_shape.xform {
                ops.push(DiagramOp::SetShapeXform {
                    page_id,
                    shape_id: sid,
                    xform: sim_shape.xform,
                });
            }
            if sim_shape.line_1d != orig_shape.line_1d {
                ops.push(DiagramOp::SetShapeLine1D {
                    page_id,
                    shape_id: sid,
                    line_1d: sim_shape.line_1d,
                });
            }
        }
    }

    ops
}

/// Convenience wrapper for [`apply_theme_ops`] looking up a built-in preset by name or slug id.
pub fn apply_theme_by_name_ops(doc: &Diagram, name_or_id: &str) -> Option<Vec<DiagramOp>> {
    let preset = find_builtin_theme(name_or_id)?;
    Some(apply_theme_ops(doc, &preset))
}

fn formula_references_theme(formula: &str) -> bool {
    let upper = formula.to_ascii_uppercase();
    upper.contains("THEMEVAL") || upper.contains("THEMEGUARD")
}

fn cell_val_as_rgb24(val: &CellVal) -> Option<u32> {
    let n = val.as_f64()?;
    if !n.is_finite() || !(0.0..=16_777_215.0).contains(&n) {
        return None;
    }
    Some((n.round() as u32) & 0x00FF_FFFF)
}

fn preserve_alpha(existing: Option<Color>) -> u8 {
    match existing {
        Some(Color::Rgba(c)) => (c & 0xFF) as u8,
        Some(Color::ThemeSlot { alpha, .. }) => alpha,
        _ => 0xFF,
    }
}

fn sync_theme_cell_to_visuals(shape: &mut Shape, cell_name: &str, val: &CellVal) {
    match cell_name.to_ascii_lowercase().as_str() {
        "fillforegnd" | "fillcolor" => {
            if let Some(rgb24) = cell_val_as_rgb24(val) {
                if !matches!(shape.style.fill, Some(Fill::None)) {
                    let existing = match shape.style.fill {
                        Some(Fill::Solid(c)) => Some(c),
                        _ => None,
                    };
                    let alpha = preserve_alpha(existing);
                    shape.style.fill = Some(Fill::Solid(Color::Rgba((rgb24 << 8) | alpha as u32)));
                }
            }
        }
        "linecolor" => {
            if let Some(rgb24) = cell_val_as_rgb24(val) {
                let mut stroke = shape.style.stroke.clone().unwrap_or_default();
                let alpha = preserve_alpha(stroke.color);
                stroke.color = Some(Color::Rgba((rgb24 << 8) | alpha as u32));
                shape.style.stroke = Some(stroke);
            }
        }
        "textbkgnd" => {
            if let Some(rgb24) = cell_val_as_rgb24(val) {
                let alpha = preserve_alpha(shape.style.text_bkgnd);
                shape.style.text_bkgnd = Some(Color::Rgba((rgb24 << 8) | alpha as u32));
            }
        }
        "char.color" | "fontcolor" | "textcolor" => {
            if let Some(rgb24) = cell_val_as_rgb24(val) {
                if shape.text.char_styles.is_empty() && !shape.text.is_empty() {
                    shape.text.char_styles.push(CharStyle::default());
                }
                for cs in &mut shape.text.char_styles {
                    let alpha = preserve_alpha(Some(cs.color));
                    cs.color = Color::Rgba((rgb24 << 8) | alpha as u32);
                }
            }
        }
        "char.font" | "font" => {
            if let Some(font) = val.as_str() {
                let trimmed = font.trim();
                if !trimmed.is_empty() {
                    if shape.text.char_styles.is_empty() && !shape.text.is_empty() {
                        shape.text.char_styles.push(CharStyle::default());
                    }
                    for cs in &mut shape.text.char_styles {
                        cs.font = trimmed.to_string();
                    }
                }
            }
        }
        _ => {}
    }
}
