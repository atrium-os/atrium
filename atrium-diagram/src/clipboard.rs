//! Tabula multi-format clipboard for `atrium-diagram`
//! (`docs/spec/officina-diagram.md` §5.7, §7.2).
//!
//! Copying selected shapes publishes simultaneously:
//! 1. `application/vnd.atrium.officina-diagram` (lossless `ClipboardBundle`
//!    encoded via `officina_diagram::native` container with CRC-32 validation),
//! 2. `image/svg+xml` (vector SVG of the selection),
//! 3. `image/png` (raster PNG fallback via `officina_diagram::png`),
//! 4. `text/plain` (extracted shape labels).
//!
//! Pasting accepts native bundles (remapping IDs, internal `<Connects>`, and
//! `Sheet.N!` formulas while detaching external glue), external SVG/PNG
//! (routed through `officina-convert` / picture decode worker), or plain text.

use officina_diagram::draw::DrawOptions;
use officina_diagram::model::{Diagram, Page, Shape, ShapeId, ShapeKind, ShapeText};
use officina_diagram::ops::{copy_selection, paste_selection_ops, ClipboardBundle, DiagramOp};
use officina_diagram::{native, png, svg};
use officina_text::layout::Fonts;
use pergola::clipboard::{self, MAX_FORMAT_BYTES};

pub const MIME_DIAGRAM: &str = "application/vnd.atrium.officina-diagram";
pub const MIME_SVG: &str = "image/svg+xml";
pub const MIME_PNG: &str = "image/png";
pub const MIME_TEXT: &str = "text/plain";

/// Serializes a [`ClipboardBundle`] using `officina-diagram`'s bounded CRC-32
/// container codec so paste enforces every hostile-input ceiling automatically.
pub fn encode_bundle(bundle: &ClipboardBundle) -> Option<Vec<u8>> {
    let mut mini = Diagram::new();
    mini.title = "clipboard".into();
    mini.masters = bundle.masters.clone();
    let mut page = Page::new(1, "Clipboard");
    page.shapes = bundle.shapes.clone();
    page.top_level = bundle.top_level.clone();
    page.connects = bundle.connects.clone();
    mini.pages = vec![page];
    let bytes = native::write_diagram(&mini, None).ok()?;
    (bytes.len() <= MAX_FORMAT_BYTES).then_some(bytes)
}

/// Decodes a [`ClipboardBundle`] from bounded `application/vnd.atrium.officina-diagram` bytes.
pub fn decode_bundle(bytes: &[u8]) -> Option<ClipboardBundle> {
    if bytes.len() > MAX_FORMAT_BYTES {
        return None;
    }
    let mini = native::read_diagram(bytes).ok()?;
    let page = mini.pages.first()?;
    Some(ClipboardBundle {
        shapes: page.shapes.clone(),
        top_level: page.top_level.clone(),
        connects: page.connects.clone(),
        masters: mini.masters,
    })
}

/// Builds a mini-diagram containing just `bundle` for SVG/PNG clipboard rendering.
fn bundle_preview_diagram(src: &Diagram, bundle: &ClipboardBundle) -> Diagram {
    let mut mini = Diagram::new();
    mini.theme = src.theme.clone();
    mini.palette = src.palette.clone();
    mini.style_sheets = src.style_sheets.clone();
    mini.masters = bundle.masters.clone();
    let mut page = Page::new(1, "Clipboard");
    page.shapes = bundle.shapes.clone();
    page.top_level = bundle.top_level.clone();
    page.connects = bundle.connects.clone();
    mini.pages = vec![page];
    mini
}

/// Extracts plain text labels from the selected shapes.
pub fn extract_plain_text(bundle: &ClipboardBundle) -> String {
    let mut lines = Vec::new();
    for s in &bundle.shapes {
        let t = s.text.plain_string();
        let trimmed = t.trim();
        if !trimmed.is_empty() {
            lines.push(trimmed.to_string());
        }
    }
    lines.join("\n")
}

/// Publishes `selected` shapes to Tabula in all 4 formats (native + SVG + PNG + text).
pub fn copy_selected(
    doc: &mut crate::doc::Doc,
    selected: &[ShapeId],
    fonts: &dyn Fonts,
) -> Result<(), String> {
    let Some(page_id) = doc.current_page_id() else {
        return Err("No active page.".into());
    };
    let Some(bundle) = copy_selection(&doc.diagram, page_id, selected) else {
        return Err("Nothing selected to copy.".into());
    };
    let native_bytes = encode_bundle(&bundle)
        .ok_or_else(|| "Selection exceeds the system clipboard size limit.".to_string())?;
    let mini = bundle_preview_diagram(&doc.diagram, &bundle);
    let draw_opts = DrawOptions {
        for_print: true,
        include_background: false,
        page_fill: None,
    };
    let svg_str = svg::write_page_svg(&mini, 0, fonts, &draw_opts);
    let png_bytes = png::render_page_png(&mini, 0, fonts, &draw_opts, 96.0, |_| None, |_| None).ok();
    let text_str = extract_plain_text(&bundle);

    let mut formats: Vec<(&str, &[u8])> = vec![(MIME_DIAGRAM, &native_bytes)];
    if svg_str.len() <= MAX_FORMAT_BYTES {
        formats.push((MIME_SVG, svg_str.as_bytes()));
    }
    if let Some(ref pb) = png_bytes {
        if pb.len() <= MAX_FORMAT_BYTES {
            formats.push((MIME_PNG, pb));
        }
    }
    if text_str.len() <= MAX_FORMAT_BYTES {
        formats.push((MIME_TEXT, text_str.as_bytes()));
    }

    clipboard::copy_formats(&formats, false).map_err(|e| format!("Couldn't copy: {e:?}"))?;
    doc.status = format!("Copied {} shape(s).", selected.len());
    Ok(())
}

/// Pastes from Tabula onto the current page, returning newly inserted top-level `ShapeId`s.
pub fn paste_into(
    doc: &mut crate::doc::Doc,
    offset: (f64, f64),
) -> Result<Vec<ShapeId>, String> {
    let Some(page_id) = doc.current_page_id() else {
        return Err("No active page.".into());
    };
    let accept = &[MIME_DIAGRAM, MIME_SVG, MIME_PNG, MIME_TEXT];
    let got = clipboard::paste_format(accept).map_err(|e| format!("Couldn't paste: {e:?}"))?;
    let Some((mime, bytes)) = got else {
        return Err("Clipboard is empty.".into());
    };
    match mime.as_str() {
        MIME_DIAGRAM => {
            let bundle = decode_bundle(&bytes)
                .ok_or_else(|| "Clipboard diagram data is invalid.".to_string())?;
            let (new_ids, ops) = paste_selection_ops(&doc.diagram, page_id, &bundle, offset)
                .ok_or_else(|| "Could not paste shapes onto active page.".to_string())?;
            doc.run("Paste", ops);
            doc.status = format!("Pasted {} shape(s).", new_ids.len());
            Ok(new_ids)
        }
        MIME_SVG => {
            // Untrusted SVG bytes route exclusively through the jailed `officina-convert` worker.
            let (converted, _notes) = crate::files::convert("svg", &bytes, None)
                .map_err(|e| format!("Couldn't import clipboard SVG: {e}"))?;
            let imported = native::read_diagram(&converted)
                .map_err(|e| format!("Couldn't load converted SVG: {e}"))?;
            let Some(src_page) = imported.pages.first() else {
                return Err("Clipboard SVG had no shapes.".into());
            };
            let bundle = ClipboardBundle {
                shapes: src_page.shapes.clone(),
                top_level: src_page.top_level.clone(),
                connects: src_page.connects.clone(),
                masters: imported.masters,
            };
            let (new_ids, ops) = paste_selection_ops(&doc.diagram, page_id, &bundle, offset)
                .ok_or_else(|| "Could not paste SVG shapes.".to_string())?;
            doc.run("Paste SVG", ops);
            doc.status = format!("Pasted {} SVG shape(s).", new_ids.len());
            Ok(new_ids)
        }
        MIME_PNG => {
            let (nw, nh) = crate::decode::natural_size(&bytes).unwrap_or((320, 240));
            let media_id = doc
                .diagram
                .add_media(MIME_PNG, bytes, nw, nh)
                .map_err(|e| format!("Couldn't embed pasted image: {e}"))?;
            let w_in = (nw as f64 / 96.0).clamp(0.5, 6.0);
            let h_in = (nh as f64 / 96.0).clamp(0.5, 6.0);
            let next_id = doc.diagram.next_id.max(1);
            let mut shape = Shape::new_rect(next_id, 2.0 + offset.0, 2.0 + offset.1, w_in, h_in);
            shape.name = format!("Picture.{next_id}");
            shape.kind = ShapeKind::Foreign { media: Some(media_id) };
            let z = doc.current_page().map_or(0, |p| p.top_level.len());
            doc.run(
                "Paste Image",
                vec![
                    DiagramOp::SetNextId {
                        next_id: next_id.saturating_add(1),
                    },
                    DiagramOp::InsertShape {
                        page_id,
                        shape: Box::new(shape),
                        parent: None,
                        z_index: z,
                    },
                ],
            );
            doc.status = "Pasted image.".into();
            Ok(vec![next_id])
        }
        _ => {
            let raw_text = String::from_utf8_lossy(&bytes);
            let trimmed = raw_text.trim();
            if trimmed.is_empty() {
                return Err("Clipboard text is empty.".into());
            }
            let cap = officina_diagram::model::MAX_TEXT_PER_SHAPE;
            let text = if trimmed.len() > cap {
                let mut end = cap;
                while end > 0 && !trimmed.is_char_boundary(end) {
                    end -= 1;
                }
                trimmed[..end].to_string()
            } else {
                trimmed.to_string()
            };
            let next_id = doc.diagram.next_id.max(1);
            let mut shape = Shape::new_rect(next_id, 2.0 + offset.0, 4.0 + offset.1, 2.2, 0.9);
            shape.name = format!("Text.{next_id}");
            shape.text = ShapeText::plain(text);
            let z = doc.current_page().map_or(0, |p| p.top_level.len());
            doc.run(
                "Paste Text",
                vec![
                    DiagramOp::SetNextId {
                        next_id: next_id.saturating_add(1),
                    },
                    DiagramOp::InsertShape {
                        page_id,
                        shape: Box::new(shape),
                        parent: None,
                        z_index: z,
                    },
                ],
            );
            doc.status = "Pasted text shape.".into();
            Ok(vec![next_id])
        }
    }
}
