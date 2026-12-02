//! Tabula clipboard handling for `atrium-write` (`docs/spec/officina-diagram.md` §7.2, §9 D6).
//!
//! Prefers live vector `application/vnd.atrium.officina-diagram` payloads from
//! `atrium-diagram` before falling back to `image/png` or `text/plain`. Both
//! selection slices (`ClipboardBundle` wrapped in a 1-page `"Clipboard"`
//! container by `atrium-diagram`) and full `.odiagram` containers are accepted,
//! validated under strict byte/CRC/schema bounds before allocation, and sized
//! to their natural aspect ratio capped to the active page's printable area.

use std::collections::HashSet;

use officina_diagram::geom::{
    apply, lower_shape_geoms, mul, shape_to_parent, transformed_box_aabb, Affine2D, PathStep,
    IDENTITY,
};
use officina_diagram::model::{
    Diagram, MasterId, Page, ShapeId, ShapeKind, MAX_GROUP_DEPTH, MAX_SHAPES_PER_PAGE,
};
use officina_diagram::native::{read_diagram, write_diagram};
use officina_diagram::ops::ClipboardBundle;
use officina_diagram::shapesheet::{resolve_geoms, resolve_style};
use officina_diagram::units::PT_PER_IN;
use officina_text::diagram::MAX_DIAGRAM_BYTES;
use officina_text::model::MAX_OBJECT_TWIPS;
use pergola::clipboard::MAX_FORMAT_BYTES;

/// Native live-vector diagram MIME published by `atrium-diagram` on Tabula.
pub const MIME_DIAGRAM: &str = "application/vnd.atrium.officina-diagram";
/// Raster PNG clipboard fallback.
pub const MIME_PNG: &str = "image/png";
/// Plain text clipboard fallback.
pub const MIME_TEXT: &str = "text/plain";

/// Ordered Tabula MIME preference for pasting into a Write document body.
pub const PASTE_ACCEPT: &[&str] = &[MIME_DIAGRAM, MIME_PNG, MIME_TEXT];

/// Maximum plain-text clipboard payload accepted before UTF-8 decoding (16 MiB).
pub const MAX_PASTE_TEXT_BYTES: usize = 16 << 20;

const CLIPBOARD_MARGIN_IN: f64 = 0.15;
const MIN_DIAGRAM_IN: f64 = 0.5;
const MAX_DIAGRAM_IN: f64 = 100.0;
const TWIPS_PER_INCH: f64 = 1440.0;
const ODIAGRAM_MAGIC: &[u8; 8] = b"OFFICINA";
const DOC_KIND_DIAGRAM_LE: [u8; 2] = [4, 0];

/// A validated, embed-ready `.odiagram` payload and its natural physical size.
#[derive(Debug, Clone)]
pub struct PreparedDiagram {
    pub bytes: Vec<u8>,
    pub width_in: f64,
    pub height_in: f64,
}

/// Hard byte ceiling for clipboard diagram payloads in Write.
#[inline]
pub fn max_diagram_bytes() -> usize {
    (MAX_DIAGRAM_BYTES as usize).min(MAX_FORMAT_BYTES)
}

/// Validates and normalizes `application/vnd.atrium.officina-diagram` clipboard bytes.
///
/// Accepts both:
/// - `atrium-diagram` selection slices (`title == "clipboard"`, single page `"Clipboard"`),
///   which are cropped tightly to their shapes' bounding box plus a small margin so pasted
///   selections preserve their natural aspect ratio instead of inheriting a full letter page;
/// - raw full `.odiagram` containers (`OFFICINA\0\0\x04\0`), which keep their page layout.
pub fn prepare_diagram_bytes(bytes: &[u8]) -> Result<PreparedDiagram, String> {
    let cap = max_diagram_bytes();
    if bytes.is_empty() {
        return Err("Clipboard diagram payload is empty.".into());
    }
    if bytes.len() > cap {
        return Err("Clipboard diagram payload exceeds the size limit.".into());
    }
    if bytes.get(0..8) != Some(&ODIAGRAM_MAGIC[..])
        || bytes.get(10..12) != Some(&DOC_KIND_DIAGRAM_LE[..])
    {
        return Err("Clipboard diagram data is invalid.".into());
    }

    let mut diag = read_diagram(bytes)
        .map_err(|e| format!("Clipboard diagram data is invalid: {e}"))?;
    if diag.pages.is_empty() {
        return Err("Clipboard diagram has no pages.".into());
    }

    if is_clipboard_slice(&diag) {
        let (width_in, height_in) = fit_clipboard_slice(&mut diag)?;
        let encoded = write_diagram(&diag, None)
            .map_err(|e| format!("Could not normalize clipboard diagram: {e}"))?;
        if encoded.len() > cap {
            return Err("Clipboard diagram payload exceeds the size limit.".into());
        }
        Ok(PreparedDiagram { bytes: encoded, width_in, height_in })
    } else {
        let Some(page) = diag.pages.first() else {
            return Err("Clipboard diagram has no pages.".into());
        };
        if !page.width_in.is_finite()
            || !page.height_in.is_finite()
            || page.width_in <= 0.0
            || page.height_in <= 0.0
        {
            return Err("Clipboard diagram has invalid page dimensions.".into());
        }
        let width_in = page.width_in.clamp(MIN_DIAGRAM_IN, MAX_DIAGRAM_IN);
        let height_in = page.height_in.clamp(MIN_DIAGRAM_IN, MAX_DIAGRAM_IN);
        Ok(PreparedDiagram { bytes: bytes.to_vec(), width_in, height_in })
    }
}

/// Wraps a decoded [`ClipboardBundle`] selection slice into a bounded, tight-fitted
/// 1-page `.odiagram` container ready to embed via `Doc::insert_diagram`.
pub fn wrap_clipboard_bundle(bundle: &ClipboardBundle) -> Result<PreparedDiagram, String> {
    let mut diag = Diagram::new();
    diag.title = "clipboard".into();
    diag.masters = bundle.masters.clone();
    let mut page = Page::new(1, "Clipboard");
    page.shapes = bundle.shapes.clone();
    page.top_level = bundle.top_level.clone();
    page.connects = bundle.connects.clone();
    diag.pages = vec![page];

    let (width_in, height_in) = fit_clipboard_slice(&mut diag)?;
    let encoded = write_diagram(&diag, None)
        .map_err(|e| format!("Could not encode clipboard diagram: {e}"))?;
    if encoded.len() > max_diagram_bytes() {
        return Err("Clipboard diagram payload exceeds the size limit.".into());
    }
    Ok(PreparedDiagram { bytes: encoded, width_in, height_in })
}

/// Computes inline frame dimensions in twips for an embedded diagram, preserving
/// its natural aspect ratio while capping to `(max_width_twips, max_height_twips)`.
pub fn fit_diagram_twips(
    width_in: f64,
    height_in: f64,
    max_width_twips: u32,
    max_height_twips: u32,
) -> (u32, u32) {
    let w_in = if width_in.is_finite() && width_in > 0.0 {
        width_in.clamp(MIN_DIAGRAM_IN, MAX_DIAGRAM_IN)
    } else {
        4.0
    };
    let h_in = if height_in.is_finite() && height_in > 0.0 {
        height_in.clamp(MIN_DIAGRAM_IN, MAX_DIAGRAM_IN)
    } else {
        3.0
    };

    let nat_w = (w_in * TWIPS_PER_INCH).max(20.0);
    let nat_h = (h_in * TWIPS_PER_INCH).max(20.0);
    let max_w = (max_width_twips.min(MAX_OBJECT_TWIPS).max(20)) as f64;
    let max_h = (max_height_twips.min(MAX_OBJECT_TWIPS).max(20)) as f64;

    let scale = (max_w / nat_w).min(max_h / nat_h).min(1.0);
    let w = (nat_w * scale).round().clamp(1.0, max_w) as u32;
    let h = (nat_h * scale).round().clamp(1.0, max_h) as u32;
    (w.max(1), h.max(1))
}

fn is_clipboard_slice(diag: &Diagram) -> bool {
    diag.title == "clipboard"
        && diag.pages.len() == 1
        && diag.pages.first().is_some_and(|p| p.name == "Clipboard")
}

/// Crops a 1-page clipboard diagram to the tight bounding box of its visible
/// shapes plus a small margin, shifting top-level shapes into the cropped frame.
fn fit_clipboard_slice(diag: &mut Diagram) -> Result<(f64, f64), String> {
    let (bounds, max_pad_in) = {
        let Some(page) = diag.pages.first() else {
            return Err("Clipboard diagram has no pages.".into());
        };
        compute_page_content_bounds(diag, page)?
    };

    let margin = (CLIPBOARD_MARGIN_IN + max_pad_in.clamp(0.0, 0.5)).min(1.0);
    let content_w = (bounds[2] - bounds[0]).max(0.0);
    let content_h = (bounds[3] - bounds[1]).max(0.0);
    if !content_w.is_finite() || !content_h.is_finite() {
        return Err("Clipboard diagram has non-finite bounds.".into());
    }

    let page_w = (content_w + 2.0 * margin).clamp(MIN_DIAGRAM_IN, MAX_DIAGRAM_IN);
    let page_h = (content_h + 2.0 * margin).clamp(MIN_DIAGRAM_IN, MAX_DIAGRAM_IN);
    let dx = (page_w - content_w) * 0.5 - bounds[0];
    let dy = (page_h - content_h) * 0.5 - bounds[1];
    if !dx.is_finite() || !dy.is_finite() {
        return Err("Clipboard diagram has non-finite offsets.".into());
    }

    if let Some(page) = diag.pages.first_mut() {
        let top_set: HashSet<ShapeId> = page.top_level.iter().copied().collect();
        for shape in &mut page.shapes {
            if top_set.contains(&shape.id) {
                shape.xform.pin_x += dx;
                shape.xform.pin_y += dy;
                if let Some(l) = shape.line_1d.as_mut() {
                    l.begin_x += dx;
                    l.begin_y += dy;
                    l.end_x += dx;
                    l.end_y += dy;
                }
            }
        }
        page.width_in = page_w;
        page.height_in = page_h;
        page.name = "Diagram".into();
    }
    diag.title = "Embedded Diagram".into();
    Ok((page_w, page_h))
}

fn include_pt(bounds: &mut [f64; 4], x: f64, y: f64) {
    if x.is_finite() && y.is_finite() {
        bounds[0] = bounds[0].min(x);
        bounds[1] = bounds[1].min(y);
        bounds[2] = bounds[2].max(x);
        bounds[3] = bounds[3].max(y);
    }
}

fn compute_page_content_bounds(doc: &Diagram, page: &Page) -> Result<([f64; 4], f64), String> {
    let mut bounds = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    let mut max_pad_in = 0.0_f64;
    let mut remaining_visits = MAX_SHAPES_PER_PAGE;
    for &sid in &page.top_level {
        accumulate_shape_bounds(
            doc,
            page,
            sid,
            &IDENTITY,
            None,
            0,
            &mut remaining_visits,
            &mut bounds,
            &mut max_pad_in,
        )?;
    }
    if bounds.iter().all(|v| v.is_finite()) && bounds[0] <= bounds[2] && bounds[1] <= bounds[3] {
        Ok((bounds, max_pad_in))
    } else {
        Err("Clipboard diagram has no visible shapes.".into())
    }
}

#[allow(clippy::too_many_arguments)]
fn accumulate_shape_bounds(
    doc: &Diagram,
    page: &Page,
    sid: ShapeId,
    parent_xf: &Affine2D,
    inherited_master: Option<MasterId>,
    depth: usize,
    remaining_visits: &mut usize,
    bounds: &mut [f64; 4],
    max_pad_in: &mut f64,
) -> Result<(), String> {
    if depth > MAX_GROUP_DEPTH {
        return Ok(());
    }
    if *remaining_visits == 0 {
        return Err("Clipboard diagram exceeds the shape complexity limit.".into());
    }
    *remaining_visits -= 1;

    let Some(shape) = page.shape(sid) else { return Ok(()) };
    if shape.kind == ShapeKind::Guide {
        return Ok(());
    }

    let eff_master = shape.master_id.or(inherited_master);
    let m = mul(parent_xf, &shape_to_parent(&shape.xform));
    if !m.iter().all(|v| v.is_finite()) {
        return Ok(());
    }

    if depth == 0 {
        if let Some(line) = shape.line_1d {
            include_pt(bounds, line.begin_x, line.begin_y);
            include_pt(bounds, line.end_x, line.end_y);
        }
    }

    let style = resolve_style(doc, shape, eff_master);
    let st = &style.stroke;
    if st.color.is_some() {
        let mut pad = (st.width_pt.max(0.0) / PT_PER_IN) * 0.5;
        if st.begin_arrow != 0 || st.end_arrow != 0 {
            pad = pad.max(((st.width_pt.max(1.0) * 4.0) / PT_PER_IN).max(0.08));
        }
        if pad.is_finite() {
            *max_pad_in = max_pad_in.max(pad);
        }
    }

    let geoms = resolve_geoms(doc, shape, eff_master);
    let paths = lower_shape_geoms(&geoms, shape.xform.width, shape.xform.height);
    let mut had_geom = false;
    for vp in &paths {
        for step in &vp.steps {
            match *step {
                PathStep::MoveTo(x, y) | PathStep::LineTo(x, y) => {
                    let (px, py) = apply(&m, x, y);
                    include_pt(bounds, px, py);
                    had_geom = true;
                }
                PathStep::CubicTo(x1, y1, x2, y2, x, y) => {
                    for (cx, cy) in [(x1, y1), (x2, y2), (x, y)] {
                        let (px, py) = apply(&m, cx, cy);
                        include_pt(bounds, px, py);
                    }
                    had_geom = true;
                }
                PathStep::Close => {}
            }
        }
    }

    if !shape.is_1d && (!had_geom || shape.kind != ShapeKind::Group) {
        let [x0, y0, x1, y1] = transformed_box_aabb(&m, shape.xform.width, shape.xform.height);
        include_pt(bounds, x0, y0);
        include_pt(bounds, x1, y1);
    }

    if shape.kind == ShapeKind::Group {
        for &cid in &shape.children {
            accumulate_shape_bounds(
                doc,
                page,
                cid,
                &m,
                eff_master,
                depth + 1,
                remaining_visits,
                bounds,
                max_pad_in,
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    use officina_diagram::model::{
        rgb, Color, Connect, Diagram, Fill, Page, Shape, ShapeText, FROM_PART_BEGIN,
        FROM_PART_END, TO_PART_WHOLE_SHAPE,
    };
    use officina_diagram::native::write_diagram;
    use officina_diagram::ops::copy_selection;
    use officina_diagram::routing::reroute_connected;
    use officina_text::layout::{LayoutCache, PinnedFonts};
    use officina_text::lists::Numbering;
    use officina_text::model::OBJECT_CHAR;
    use officina_text::paginate::Paginator;
    use officina_text::paint::{paint_page, Item};
    use pergola::clipboard::{Backend, Error as ClipError, Token};
    use pergola::event::{Event, Key, KeyEventKind, Modifiers};
    use pergola::geom::Rect;
    use pergola::node::Node;
    use pergola::view::{Ctx, View};
    use pergola::{App, Color as PergolaColor, Mutable, ScrollState};

    use super::*;
    use crate::app::{PasteOutcome, Ui, Write};
    use crate::doc::Doc;

    /// Matches `atrium-diagram/src/clipboard.rs::encode_bundle` byte-for-byte.
    fn encode_diagram_clipboard_bundle(bundle: &ClipboardBundle) -> Vec<u8> {
        let mut mini = Diagram::new();
        mini.title = "clipboard".into();
        mini.masters = bundle.masters.clone();
        let mut page = Page::new(1, "Clipboard");
        page.shapes = bundle.shapes.clone();
        page.top_level = bundle.top_level.clone();
        page.connects = bundle.connects.clone();
        mini.pages = vec![page];
        write_diagram(&mini, None).unwrap()
    }

    /// Builds a wide multi-shape glued diagram with stealth arrowhead and text labels.
    fn sample_glued_diagram(page_w: f64, page_h: f64) -> (Diagram, Vec<ShapeId>) {
        let mut diag = Diagram::new();
        diag.title = "Service Map".into();
        diag.pages[0].width_in = page_w;
        diag.pages[0].height_in = page_h;
        let a_id = diag.alloc_id();
        let b_id = diag.alloc_id();
        let c_id = diag.alloc_id();

        let mut a = Shape::new_rect(a_id, 2.0, 5.0, 2.0, 1.0);
        a.style.fill = Some(Fill::Solid(Color::Rgba(rgb(0x44, 0x72, 0xC4))));
        a.text = ShapeText::plain("Gateway");

        let mut b = Shape::new_rect(b_id, 6.0, 5.0, 2.0, 1.0);
        b.style.fill = Some(Fill::Solid(Color::Rgba(rgb(0x70, 0xAD, 0x47))));
        b.text = ShapeText::plain("Backend");

        let mut conn = Shape::new_connector(c_id, 3.0, 5.0, 5.0, 5.0);
        let mut cst = conn.style.stroke.unwrap_or_default();
        cst.end_arrow = 4; // stealth arrowhead
        cst.width_pt = 2.0;
        conn.style.stroke = Some(cst);
        conn.text = ShapeText::plain("gRPC");

        let page = &mut diag.pages[0];
        page.add_shape(a);
        page.add_shape(b);
        page.add_shape(conn);
        page.connects.push(Connect {
            from_sheet: c_id,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: a_id,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        page.connects.push(Connect {
            from_sheet: c_id,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: b_id,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        let _ = reroute_connected(page, &[a_id, b_id]);
        (diag, vec![a_id, b_id, c_id])
    }

    fn make_write() -> Write {
        let dirty = Arc::new(AtomicBool::new(true));
        Write::new(
            Doc::new("paste-test.owrite"),
            Mutable::with_dirty(ScrollState::default(), dirty.clone()),
            Mutable::with_dirty(Ui::default(), dirty.clone()),
            Mutable::with_dirty(0u64, dirty),
            (1180.0, 860.0),
        )
    }

    struct MockClipboard {
        formats: Vec<(String, Vec<u8>)>,
        last_accept: Rc<RefCell<Vec<String>>>,
    }

    impl Backend for MockClipboard {
        fn set(&mut self, _token: Token, formats: &[(&str, &[u8])], _sensitive: bool) -> Result<(), ClipError> {
            self.formats = formats.iter().map(|(m, b)| ((*m).to_string(), b.to_vec())).collect();
            Ok(())
        }
        fn get(&mut self, _token: Token, accept: &[&str]) -> Result<Option<(String, Vec<u8>)>, ClipError> {
            *self.last_accept.borrow_mut() = accept.iter().map(|s| (*s).to_string()).collect();
            for want in accept {
                if let Some((m, b)) = self.formats.iter().find(|(m, _)| m == want) {
                    return Ok(Some((m.clone(), b.clone())));
                }
            }
            Ok(None)
        }
        fn drop_get(&mut self, token: Token, accept: &[&str]) -> Result<Option<(String, Vec<u8>)>, ClipError> {
            self.get(token, accept)
        }
    }

    /// Minimal Pergola view to execute `Write::paste_from_clipboard` under a real
    /// `App::handle_event_activated` press token.
    struct PasteHarness {
        write: Write,
        outcome: Rc<RefCell<Option<Result<PasteOutcome, String>>>>,
    }

    impl View for PasteHarness {
        fn render(&self, ctx: &mut Ctx) {
            let id = ctx.add(Node::Rect {
                rect: Rect::new(0.0, 0.0, 200.0, 200.0),
                fill: PergolaColor::TRANSPARENT,
                radius: 0.0,
            });
            ctx.focusable(id);
            let w = self.write.clone();
            let out = self.outcome.clone();
            ctx.on_key(id, move |_| {
                *out.borrow_mut() = Some(w.paste_from_clipboard());
            });
        }
    }

    fn trigger_clipboard_paste(write: &Write) -> Result<PasteOutcome, String> {
        let outcome = Rc::new(RefCell::new(None));
        let mut app = App::new(PasteHarness { write: write.clone(), outcome: outcome.clone() });
        app.tick();
        app.handle_event(Event::PointerDown { at: pergola::geom::Point::new(10.0, 10.0) });
        app.handle_event(Event::PointerUp { at: pergola::geom::Point::new(10.0, 10.0) });
        app.handle_event_activated(
            Event::Key {
                kind: KeyEventKind::Down,
                key: Key::Char,
                modifiers: Modifiers { ctrl: true, shift: false, alt: false, meta: false },
                chars: "v".into(),
            },
            Some([0x11; 16]),
        );
        let res = outcome.borrow_mut().take().unwrap();
        res
    }

    fn assert_renders_vectors_and_exports_pdf(write: &Write, expected_labels: &[&str]) {
        let tdoc = write.doc.borrow().ed.borrow().doc.clone();
        let fonts = PinnedFonts::new().unwrap();
        let mut cache = LayoutCache::default();
        let mut pager = Paginator::new(&tdoc);
        while !pager.run(&tdoc, &mut cache, &fonts, 16) {}
        let pages = pager.pages();
        let numbering = Numbering::build(&tdoc);
        let items = paint_page(&tdoc, pages, 0, pager.width(), &mut cache, &fonts, &numbering, "1");
        let path_count = items.iter().filter(|it| matches!(it, Item::Path { .. })).count();
        let glyph_text: String = items
            .iter()
            .filter_map(|it| match it {
                Item::Glyphs(r) => Some(r.text.as_str()),
                _ => None,
            })
            .collect();
        assert!(path_count >= 4, "expected vector paths (boxes + shaft + arrowhead), got {path_count}");
        for label in expected_labels {
            assert!(glyph_text.contains(label), "missing diagram label '{label}' in {glyph_text:?}");
        }

        let (pdf_bytes, stats) = officina_pdf::export(
            &tdoc,
            &fonts,
            &fonts,
            &officina_pdf::Info { title: "Pasted Diagram".into() },
            Vec::new(),
            &mut |_, _| {},
        )
        .unwrap();
        assert!(pdf_bytes.starts_with(b"%PDF"));
        assert_eq!(stats.pages, 1);
    }

    #[test]
    fn tabula_paste_prefers_clipboard_bundle_diagram_renders_vectors_exports_pdf_and_undoes() {
        let (diag, ids) = sample_glued_diagram(11.0, 8.5);
        let bundle = copy_selection(&diag, diag.pages[0].id, &ids).unwrap();
        let bundle_bytes = encode_diagram_clipboard_bundle(&bundle);

        let last_accept = Rc::new(RefCell::new(Vec::new()));
        pergola::clipboard::set_backend(Box::new(MockClipboard {
            formats: vec![
                (MIME_TEXT.into(), b"Gateway\nBackend\ngRPC".to_vec()),
                (MIME_PNG.into(), b"\x89PNG\r\n\x1a\nfake".to_vec()),
                (MIME_DIAGRAM.into(), bundle_bytes),
            ],
            last_accept: last_accept.clone(),
        }));

        let write = make_write();
        let res = trigger_clipboard_paste(&write).unwrap();
        let PasteOutcome::Diagram(did) = res else {
            panic!("expected live vector diagram paste, got {res:?}");
        };
        assert_eq!(
            last_accept.borrow().as_slice(),
            &[MIME_DIAGRAM.to_string(), MIME_PNG.to_string(), MIME_TEXT.to_string()],
            "must request application/vnd.atrium.officina-diagram before image/png and text/plain"
        );

        // Selection slice (6 in wide x ~1 in tall) must be tightly cropped (wide, not 8.5x11 portrait)
        // and capped cleanly to printable page width.
        let (dref_w, dref_h, content_w) = {
            let d = write.doc.borrow();
            let e = d.ed.borrow();
            let pg = e.section_page();
            let cw = (pg.width - pg.margin_start - pg.margin_end) as u32;
            let p0 = e.doc.para(0).unwrap();
            assert!(p0.text.contains(OBJECT_CHAR));
            let attr = e.doc.attrs.get(p0.attr_at(0));
            let dr = attr.diagram.as_ref().expect("DiagramRef on inserted object");
            assert_eq!(dr.id, did);
            (dr.width, dr.height, cw)
        };
        assert!(dref_w > dref_h * 2, "cropped selection should stay wide, got {dref_w}x{dref_h}");
        assert!(dref_w <= content_w, "pasted width {dref_w} must not exceed printable width {content_w}");

        assert_renders_vectors_and_exports_pdf(&write, &["Gateway", "Backend", "gRPC"]);

        // Undo removes both the inline object char and stored diagram cleanly.
        {
            let d = write.doc.borrow();
            let mut e = d.ed.borrow_mut();
            assert!(e.undo());
            assert!(e.doc.diagrams.get(did).is_none(), "undo must remove DiagramData");
            assert!(!e.doc.para(0).unwrap().text.contains(OBJECT_CHAR), "undo must remove object char");
        }
    }

    #[test]
    fn paste_raw_odiagram_caps_to_printable_width_keeps_aspect_and_undoes() {
        let (diag, _ids) = sample_glued_diagram(12.0, 3.0);
        let raw_odiagram = write_diagram(&diag, None).unwrap();

        let write = make_write();
        let PasteOutcome::Diagram(did) =
            write.paste_clipboard_payload(MIME_DIAGRAM, &raw_odiagram).unwrap()
        else {
            panic!("expected Diagram outcome for raw .odiagram");
        };

        let (dref_w, dref_h, content_w) = {
            let d = write.doc.borrow();
            let e = d.ed.borrow();
            let pg = e.section_page();
            let cw = (pg.width - pg.margin_start - pg.margin_end) as u32;
            let dr = e.doc.attrs.get(e.doc.para(0).unwrap().attr_at(0)).diagram.unwrap();
            (dr.width, dr.height, cw)
        };
        assert_eq!(dref_w, content_w, "12 in diagram should cap cleanly to printable width");
        let ratio = dref_w as f64 / dref_h as f64;
        assert!((ratio - 4.0).abs() < 0.05, "natural 4:1 aspect ratio must be preserved, got {ratio}");

        assert_renders_vectors_and_exports_pdf(&write, &["Gateway", "Backend", "gRPC"]);

        {
            let d = write.doc.borrow();
            let mut e = d.ed.borrow_mut();
            assert!(e.undo());
            assert!(e.doc.diagrams.get(did).is_none());
        }
    }

    #[test]
    fn wrap_clipboard_bundle_and_text_fallback_work() {
        let (diag, ids) = sample_glued_diagram(8.5, 11.0);
        let bundle = copy_selection(&diag, diag.pages[0].id, &ids).unwrap();
        let wrapped = wrap_clipboard_bundle(&bundle).unwrap();
        assert!(wrapped.width_in > wrapped.height_in * 2.0);
        assert!(wrapped.bytes.starts_with(b"OFFICINA"));

        let last_accept = Rc::new(RefCell::new(Vec::new()));
        pergola::clipboard::set_backend(Box::new(MockClipboard {
            formats: vec![(MIME_TEXT.into(), b"Hello Tabula".to_vec())],
            last_accept,
        }));
        let write = make_write();
        assert_eq!(trigger_clipboard_paste(&write).unwrap(), PasteOutcome::Text);
        assert!(write.doc.borrow().plain_text().contains("Hello Tabula"));
    }

    #[test]
    fn corrupt_and_oversized_clipboard_bytes_fail_safely_without_panic() {
        let (diag, _ids) = sample_glued_diagram(8.5, 5.5);
        let valid = write_diagram(&diag, None).unwrap();

        let mut crc_flipped = valid.clone();
        crc_flipped[24] ^= 0xFF;

        let mut wrong_kind = valid.clone();
        wrong_kind[10] = 5; // DocKind::Stencil instead of Diagram

        let truncated = valid[..20].to_vec();

        // Empty clipboard slice (0 shapes).
        let mut empty_clip = Diagram::new();
        empty_clip.title = "clipboard".into();
        empty_clip.pages = vec![Page::new(1, "Clipboard")];
        let empty_clip_bytes = write_diagram(&empty_clip, None).unwrap();

        let oversized = vec![0u8; max_diagram_bytes() + 1];

        let write = make_write();
        for (name, bad) in [
            ("empty", Vec::new()),
            ("garbage", b"not an odiagram".to_vec()),
            ("crc_flipped", crc_flipped),
            ("wrong_kind", wrong_kind),
            ("truncated", truncated),
            ("empty_slice", empty_clip_bytes),
            ("oversized", oversized),
        ] {
            let res = write.paste_clipboard_payload(MIME_DIAGRAM, &bad);
            assert!(res.is_err(), "expected Err for malformed clipboard payload '{name}'");
        }

        // Document must remain clean after all rejected pastes.
        let d = write.doc.borrow();
        let e = d.ed.borrow();
        assert_eq!(e.doc.diagrams.iter().count(), 0);
        assert!(!e.doc.para(0).unwrap().text.contains(OBJECT_CHAR));
    }

    #[test]
    fn exponential_group_dag_clipboard_bomb_is_rejected_promptly() {
        // 30 chained doubling groups -> 2^30 paths if unbounded.
        let mut bomb = Diagram::new();
        bomb.title = "clipboard".into();
        let mut page = Page::new(1, "Clipboard");
        let depth = 30u32;
        for i in 1..=depth {
            let mut g = Shape::new_rect(i, 2.0, 2.0, 1.0, 1.0);
            if i < depth {
                g.kind = ShapeKind::Group;
                g.children = vec![i + 1, i + 1];
            }
            page.shapes.push(g);
        }
        page.top_level = vec![1];
        bomb.pages = vec![page];
        let payload = write_diagram(&bomb, None).unwrap();

        let write = make_write();
        let res = write.paste_clipboard_payload(MIME_DIAGRAM, &payload);
        assert!(res.is_err(), "exponential group DAG bomb must be rejected cleanly");
        assert_eq!(write.doc.borrow().ed.borrow().doc.diagrams.iter().count(), 0);
    }

    struct TestPngDecoder;

    impl officina_text::picture::Decoder for TestPngDecoder {
        fn decode(&self, bytes: &[u8], _target: Option<(u32, u32)>) -> Option<officina_text::picture::Pixels> {
            let mut dec = png::Decoder::new(std::io::Cursor::new(bytes));
            dec.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
            let mut reader = dec.read_info().ok()?;
            let mut buf = vec![0u8; reader.output_buffer_size()];
            let info = reader.next_frame(&mut buf).ok()?;
            let mut rgba = Vec::with_capacity((info.width * info.height * 4) as usize);
            match info.color_type {
                png::ColorType::Rgba => rgba.extend_from_slice(&buf[..info.buffer_size()]),
                png::ColorType::Rgb => {
                    for px in buf[..info.buffer_size()].chunks_exact(3) {
                        rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
                    }
                }
                _ => return None,
            }
            Some(officina_text::picture::Pixels { width: info.width, height: info.height, rgba })
        }

        fn size(&self, bytes: &[u8]) -> Option<(u32, u32)> {
            let dec = png::Decoder::new(std::io::Cursor::new(bytes));
            let reader = dec.read_info().ok()?;
            let info = reader.info();
            Some((info.width, info.height))
        }
    }

    fn test_rgba_png(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, w, h);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let px: Vec<u8> = (0..w * h).flat_map(|i| [(i % 251) as u8, 120, 210, 255]).collect();
            enc.write_header().unwrap().write_image_data(&px).unwrap();
        }
        out
    }

    #[test]
    fn embedded_diagram_rotated_cropped_translucent_image_emits_image_xf_and_skips_singular() {
        use officina_diagram::model::{MediaItem, ShapeStyle, Stroke};
        use pergola::node::NodeDelta;

        let _ = officina_pdf::install_diagram_renderer();
        let _ = officina_text::picture::install(Box::new(TestPngDecoder));

        let raw_png = test_rgba_png(32, 24);
        let mut diag = Diagram::new();
        diag.pages[0].width_in = 6.0;
        diag.pages[0].height_in = 4.0;
        let media_id = 7u32;
        diag.media.push(MediaItem {
            id: media_id,
            mime: "image/png".into(),
            bytes: raw_png,
            natural_w: 32,
            natural_h: 24,
        });

        // 1. Rotated (30 deg) + UV-cropped + translucent (0.65) -> Node::ImageXf.
        let mut s_xf1 = Shape::new_rect(10, 1.5, 2.0, 1.5, 1.0);
        s_xf1.xform.angle = 30.0_f64.to_radians();
        s_xf1.style = ShapeStyle {
            fill: Some(Fill::Picture { media: media_id, crop: [0.1, 0.15, 0.2, 0.05] }),
            stroke: Some(Stroke::none()),
            opacity: Some(0.65),
            ..Default::default()
        };
        diag.pages[0].add_shape(s_xf1);

        // 2. Flipped + rotated (-20 deg) + translucent (0.5) using same MediaId -> Node::ImageXf sharing ImageId.
        let mut s_xf2 = Shape::new_rect(11, 3.5, 2.0, 1.5, 1.0);
        s_xf2.xform.angle = (-20.0_f64).to_radians();
        s_xf2.xform.flip_x = true;
        s_xf2.style = ShapeStyle {
            fill: Some(Fill::Picture { media: media_id, crop: [0.1, 0.15, 0.2, 0.05] }),
            stroke: Some(Stroke::none()),
            opacity: Some(0.5),
            ..Default::default()
        };
        diag.pages[0].add_shape(s_xf2);

        // 3. Axis-aligned opaque uncropped -> plain Node::Image.
        let mut s_plain = Shape::new_rect(12, 5.0, 2.0, 1.0, 1.0);
        s_plain.style = ShapeStyle {
            fill: Some(Fill::Picture { media: media_id, crop: [0.0; 4] }),
            stroke: Some(Stroke::none()),
            opacity: Some(1.0),
            ..Default::default()
        };
        diag.pages[0].add_shape(s_plain);

        // 4. Degenerate zero-width shape (singular) -> skipped cleanly.
        let mut s_singular = Shape::new_rect(13, 2.0, 1.0, 0.0, 1.0);
        s_singular.style = ShapeStyle {
            fill: Some(Fill::Picture { media: media_id, crop: [0.0; 4] }),
            stroke: Some(Stroke::none()),
            opacity: Some(0.8),
            ..Default::default()
        };
        diag.pages[0].add_shape(s_singular);

        let odiagram = write_diagram(&diag, None).unwrap();
        let write = make_write();
        let PasteOutcome::Diagram(_) = write.paste_clipboard_payload(MIME_DIAGRAM, &odiagram).unwrap() else {
            panic!("expected live diagram paste");
        };
        {
            let d = write.doc.borrow();
            let mut e = d.ed.borrow_mut();
            while !e.paginate(std::time::Duration::from_secs(5)) {}
        }

        let mut app = App::new(write.clone());
        let deltas = app.tick();

        let xfs: Vec<_> = deltas
            .iter()
            .filter_map(|delta| match delta {
                NodeDelta::Added { node: Node::ImageXf { image, transform, w, h, uv_rect, opacity, .. }, .. } => {
                    Some((image.data().id, *transform, *w, *h, *uv_rect, *opacity))
                }
                _ => None,
            })
            .collect();
        let plains = deltas
            .iter()
            .filter(|delta| matches!(delta, NodeDelta::Added { node: Node::Image { .. }, .. }))
            .count();

        assert_eq!(xfs.len(), 2, "expected 2 Node::ImageXf for rotated/flipped/cropped/translucent shapes, got {xfs:?}");
        assert_eq!(plains, 1, "axis-aligned opaque uncropped shape stays plain Node::Image");
        assert_eq!(xfs[0].0, xfs[1].0, "both transformed placements must share the same cached raw ImageId");

        // Verify UV crop and opacities survived cleanly into Node::ImageXf.
        for &(_, xf, w, h, uv, op) in &xfs {
            assert!(w > 0.0 && h > 0.0);
            assert!(xf.iter().all(|v| v.is_finite()));
            assert!((uv[0] - 0.1).abs() < 1e-4 && (uv[1] - 0.15).abs() < 1e-4);
            assert!((uv[2] - 0.8).abs() < 1e-4 && (uv[3] - 0.95).abs() < 1e-4);
            assert!((op - 0.65).abs() < 1e-3 || (op - 0.5).abs() < 1e-3, "unexpected opacity {op}");
        }

        // PDF export also succeeds cleanly over Item::ImageXf.
        let tdoc = write.doc.borrow().ed.borrow().doc.clone();
        let fonts = PinnedFonts::new().unwrap();
        let mut pdf = Vec::new();
        let (_, stats) = officina_pdf::export(
            &tdoc,
            &fonts,
            &fonts,
            &officina_pdf::Info { title: "ImageXf Diagram".into() },
            &mut pdf,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(stats.pages, 1);
        assert!(pdf.starts_with(b"%PDF-1.7"));
    }

    #[test]
    fn washed_out_watermark_in_write_emits_native_image_xf() {
        use pergola::node::NodeDelta;

        let _ = officina_text::picture::install(Box::new(TestPngDecoder));
        let write = make_write();
        write.watermark_picture(test_rgba_png(48, 32)).unwrap();
        {
            let d = write.doc.borrow();
            let mut e = d.ed.borrow_mut();
            while !e.paginate(std::time::Duration::from_secs(5)) {}
        }
        let mut app = App::new(write);
        let deltas = app.tick();
        let xf_op = deltas.iter().find_map(|delta| match delta {
            NodeDelta::Added { node: Node::ImageXf { opacity, .. }, .. } => Some(*opacity),
            _ => None,
        });
        let op = xf_op.expect("washed-out watermark in Write must emit native Node::ImageXf");
        assert!(op > 0.0 && op < 1.0, "washed-out watermark opacity should be translucent, got {op}");
    }
}
