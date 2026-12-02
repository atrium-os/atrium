//! Tabula clipboard handling for `atrium-slides` (`docs/spec/officina-diagram.md` §7.2, §9 D6).
//!
//! Prefers live vector `application/vnd.atrium.officina-diagram` payloads from
//! `atrium-diagram` before falling back to `image/png` or `text/plain`. Both
//! selection slices (`ClipboardBundle` wrapped in a 1-page `"Clipboard"`
//! container by `atrium-diagram`) and full `.odiagram` containers are accepted,
//! validated under strict byte/CRC/schema bounds before allocation, and
//! embedded via `Slides::insert_diagram` keeping their natural aspect ratio.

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
use officina_slides::model::MAX_DIAGRAM_BYTES;
use pergola::clipboard::MAX_FORMAT_BYTES;

/// Native live-vector diagram MIME published by `atrium-diagram` on Tabula.
pub const MIME_DIAGRAM: &str = "application/vnd.atrium.officina-diagram";
/// Raster PNG clipboard fallback.
pub const MIME_PNG: &str = "image/png";
/// Plain text clipboard fallback.
pub const MIME_TEXT: &str = "text/plain";

/// Ordered Tabula MIME preference for pasting onto a slide.
pub const PASTE_ACCEPT: &[&str] = &[MIME_DIAGRAM, MIME_PNG, MIME_TEXT];

/// Maximum plain-text clipboard payload accepted before UTF-8 decoding (16 MiB).
pub const MAX_PASTE_TEXT_BYTES: usize = 16 << 20;

const CLIPBOARD_MARGIN_IN: f64 = 0.15;
const MIN_DIAGRAM_IN: f64 = 0.5;
const MAX_DIAGRAM_IN: f64 = 100.0;
const ODIAGRAM_MAGIC: &[u8; 8] = b"OFFICINA";
const DOC_KIND_DIAGRAM_LE: [u8; 2] = [4, 0];

/// A validated, embed-ready `.odiagram` payload and its natural physical size.
#[derive(Debug, Clone)]
pub struct PreparedDiagram {
    pub bytes: Vec<u8>,
    pub width_in: f64,
    pub height_in: f64,
}

/// Hard byte ceiling for clipboard diagram payloads in Slides.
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
/// 1-page `.odiagram` container ready to embed via `Slides::insert_diagram`.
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

    use officina_diagram::model::{
        rgb as drgb, Color as DColor, Connect, Diagram, Fill as DFill, Page, Shape as DShape,
        ShapeText, Stroke as DStroke, FROM_PART_BEGIN, FROM_PART_END, TO_PART_WHOLE_SHAPE,
    };
    use officina_diagram::native::write_diagram;
    use officina_diagram::ops::copy_selection;
    use officina_diagram::routing::reroute_connected;
    use officina_slides::draw::{draw_slide, Notes};
    use officina_slides::model::ShapeKind as SShapeKind;
    use officina_text::layout::PinnedFonts;
    use pergola::clipboard::{Backend, Error as ClipError, Token};
    use pergola::event::{Event, Key, KeyEventKind, Modifiers};
    use pergola::geom::Point;
    use pergola::node::Node;
    use pergola::{App, Mutable};

    use super::*;
    use crate::app::{Cmd, PasteOutcome, Slides, Ui};
    use crate::doc::Doc;
    use crate::render::{nodes, Place};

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

    fn sample_glued_diagram(page_w: f64, page_h: f64) -> (Diagram, Vec<ShapeId>) {
        let mut diag = Diagram::new();
        diag.title = "Cluster Topology".into();
        diag.pages[0].width_in = page_w;
        diag.pages[0].height_in = page_h;
        let a_id = diag.alloc_id();
        let b_id = diag.alloc_id();
        let c_id = diag.alloc_id();

        let mut a = DShape::new_rect(a_id, 2.0, 5.0, 2.0, 1.0);
        a.style.fill = Some(DFill::Solid(DColor::Rgba(drgb(0x44, 0x72, 0xC4))));
        a.text = ShapeText::plain("Ingress");

        let mut b = DShape::new_rect(b_id, 6.0, 5.0, 2.0, 1.0);
        b.style.fill = Some(DFill::Solid(DColor::Rgba(drgb(0x70, 0xAD, 0x47))));
        b.text = ShapeText::plain("Worker");

        let mut conn = DShape::new_connector(c_id, 3.0, 5.0, 5.0, 5.0);
        let mut cst = conn.style.stroke.unwrap_or_else(DStroke::default);
        cst.end_arrow = 4;
        cst.width_pt = 2.0;
        conn.style.stroke = Some(cst);
        conn.text = ShapeText::plain("HTTP");

        let pg = &mut diag.pages[0];
        pg.add_shape(a);
        pg.add_shape(b);
        pg.add_shape(conn);
        pg.connects.push(Connect {
            from_sheet: c_id,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: a_id,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        pg.connects.push(Connect {
            from_sheet: c_id,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: b_id,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        let _ = reroute_connected(pg, &[a_id, b_id]);
        (diag, vec![a_id, b_id, c_id])
    }

    fn make_slides() -> Slides {
        Slides::new(Doc::new("paste-deck.oslides"), Mutable::new(Ui::default()), Mutable::new(0), (960.0, 540.0))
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

    fn assert_slide_renders_vector_fills_and_prints_pdf(slides: &Slides) {
        let mut deck = slides.doc.borrow().deck.clone();
        let fonts = PinnedFonts::new().unwrap();
        let items = draw_slide(&mut deck, 0, &fonts, &mut Notes::default()).unwrap();
        let mut scene = Vec::new();
        let place = Place { k: 960.0 / deck.size.0 as f64, x: 0.0, y: 0.0 };
        nodes(&deck, 0xD602, &items, place, 1.0, &mut scene);
        let fill_nodes = scene.iter().filter(|n| matches!(n, Node::Fill(_))).count();
        assert!(fill_nodes >= 5, "expected Pergola vector Node::Fills for pasted diagram, got {fill_nodes}");

        let (pdf_bytes, printed) = officina_pdf::slides::print(&mut deck, None, "Pasted Diagram Deck").unwrap();
        assert!(pdf_bytes.starts_with(b"%PDF"));
        assert_eq!(printed.stats.pages, 1);
        assert_eq!(printed.damaged, 0);
    }

    #[test]
    fn ctrl_v_pastes_clipboard_bundle_as_vector_diagram_not_raster_renders_pdfs_and_undoes() {
        let (diag, ids) = sample_glued_diagram(11.0, 8.5);
        let bundle = copy_selection(&diag, diag.pages[0].id, &ids).unwrap();
        let bundle_bytes = encode_diagram_clipboard_bundle(&bundle);

        let last_accept = Rc::new(RefCell::new(Vec::new()));
        pergola::clipboard::set_backend(Box::new(MockClipboard {
            formats: vec![
                (MIME_TEXT.into(), b"Ingress\nWorker\nHTTP".to_vec()),
                (MIME_PNG.into(), b"\x89PNG\r\n\x1a\nfake".to_vec()),
                (MIME_DIAGRAM.into(), bundle_bytes),
            ],
            last_accept: last_accept.clone(),
        }));

        let slides = make_slides();
        let initial_shapes = slides.doc.borrow_mut().deck.slide(0).unwrap().shapes.len();

        // Drive real Pergola App + focus canvas + Ctrl+V with activation token.
        let mut app = App::new(slides.clone());
        app.tick();
        app.handle_event(Event::PointerDown { at: Point::new(500.0, 300.0) });
        app.handle_event(Event::PointerUp { at: Point::new(500.0, 300.0) });
        app.handle_event_activated(
            Event::Key {
                kind: KeyEventKind::Down,
                key: Key::Char,
                modifiers: Modifiers { ctrl: true, shift: false, alt: false, meta: false },
                chars: "v".into(),
            },
            Some([0x42; 16]),
        );

        assert_eq!(
            last_accept.borrow().as_slice(),
            &[MIME_DIAGRAM.to_string(), MIME_PNG.to_string(), MIME_TEXT.to_string()],
            "must request application/vnd.atrium.officina-diagram before image/png and text/plain"
        );

        // Verify ShapeKind::Diagram was inserted (NOT ShapeKind::Picture raster fallback!).
        let inserted = {
            let mut d = slides.doc.borrow_mut();
            let s = d.deck.slide(0).unwrap();
            assert_eq!(s.shapes.len(), initial_shapes + 1);
            s.shapes.last().unwrap().clone()
        };
        assert!(
            matches!(inserted.kind, SShapeKind::Diagram { .. }),
            "expected ShapeKind::Diagram, got {:?}",
            inserted.kind
        );
        let frame = inserted.frame.expect("pasted diagram must have explicit frame");
        let (sw, sh) = slides.doc.borrow().deck.size;
        assert!(frame.w > frame.h * 2, "cropped wide selection should keep wide aspect ratio: {frame:?}");
        // Centered on slide within rounding tolerance.
        assert!(((frame.x + frame.w / 2) - sw / 2).abs() <= 2);
        assert!(((frame.y + frame.h / 2) - sh / 2).abs() <= 2);

        assert_slide_renders_vector_fills_and_prints_pdf(&slides);

        // Undo removes the diagram cleanly.
        assert!(slides.run_cmd(Cmd::Undo));
        assert_eq!(slides.doc.borrow_mut().deck.slide(0).unwrap().shapes.len(), initial_shapes);
    }

    #[test]
    fn paste_raw_odiagram_and_text_edit_mode_diagram_paste_work_and_undo() {
        let (diag, _ids) = sample_glued_diagram(8.0, 2.0);
        let raw_odiagram = write_diagram(&diag, None).unwrap();

        let slides = make_slides();
        let initial_shapes = slides.doc.borrow_mut().deck.slide(0).unwrap().shapes.len();

        let PasteOutcome::Diagram(did) =
            slides.paste_clipboard_payload(MIME_DIAGRAM, &raw_odiagram).unwrap()
        else {
            panic!("expected Diagram outcome for raw .odiagram");
        };

        let frame = {
            let mut d = slides.doc.borrow_mut();
            let s = d.deck.slide(0).unwrap();
            let sh = s.shapes.iter().find(|x| x.id == did).expect("inserted diagram shape");
            assert!(matches!(sh.kind, SShapeKind::Diagram { .. }));
            sh.frame.unwrap()
        };
        let ratio = frame.w as f64 / frame.h as f64;
        assert!((ratio - 4.0).abs() < 0.05, "natural 4:1 aspect ratio must be preserved, got {ratio}");

        assert_slide_renders_vector_fills_and_prints_pdf(&slides);

        assert!(slides.run_cmd(Cmd::Undo));
        assert_eq!(slides.doc.borrow_mut().deck.slide(0).unwrap().shapes.len(), initial_shapes);

        // Also verify Ctrl+V while actively editing a text box:
        // First focus the canvas, then insert a TextBox (which enters edit mode while
        // keeping focus on the slide canvas).
        let mut app = App::new(slides.clone());
        app.tick();
        app.handle_event(Event::PointerDown { at: Point::new(500.0, 300.0) });
        app.handle_event(Event::PointerUp { at: Point::new(500.0, 300.0) });
        assert!(slides.run_cmd(Cmd::TextBox));
        assert!(slides.sel.borrow().edit.is_some());
        let shapes_with_tb = slides.doc.borrow_mut().deck.slide(0).unwrap().shapes.len();

        // 1) Plain text paste while editing stays in text edit mode and inserts text.
        pergola::clipboard::set_backend(Box::new(MockClipboard {
            formats: vec![(MIME_TEXT.into(), b"Slide Title".to_vec())],
            last_accept: Rc::new(RefCell::new(Vec::new())),
        }));
        app.handle_event_activated(
            Event::Key {
                kind: KeyEventKind::Down,
                key: Key::Char,
                modifiers: Modifiers { ctrl: true, shift: false, alt: false, meta: false },
                chars: "v".into(),
            },
            Some([0x43; 16]),
        );
        assert!(slides.sel.borrow().edit.is_some(), "text paste should stay in text edit mode");
        assert_eq!(slides.doc.borrow_mut().deck.slide(0).unwrap().shapes.len(), shapes_with_tb);
        let tb_text = slides
            .doc
            .borrow_mut()
            .deck
            .slide(0)
            .unwrap()
            .shapes
            .last()
            .and_then(|s| s.text())
            .map(|t| t.text())
            .unwrap_or_default();
        assert!(tb_text.contains("Slide Title"), "expected pasted text in textbox, got {tb_text:?}");

        // 2) Diagram paste while editing exits edit mode cleanly (no RefCell double-borrow)
        //    and embeds ShapeKind::Diagram instead of falling back to plain text!
        pergola::clipboard::set_backend(Box::new(MockClipboard {
            formats: vec![
                (MIME_TEXT.into(), b"fallback text".to_vec()),
                (MIME_DIAGRAM.into(), raw_odiagram),
            ],
            last_accept: Rc::new(RefCell::new(Vec::new())),
        }));
        app.handle_event_activated(
            Event::Key {
                kind: KeyEventKind::Down,
                key: Key::Char,
                modifiers: Modifiers { ctrl: true, shift: false, alt: false, meta: false },
                chars: "v".into(),
            },
            Some([0x44; 16]),
        );
        assert!(slides.sel.borrow().edit.is_none(), "diagram paste should exit text edit mode");
        assert_eq!(slides.doc.borrow_mut().deck.slide(0).unwrap().shapes.len(), shapes_with_tb + 1);
        assert!(matches!(
            slides.doc.borrow_mut().deck.slide(0).unwrap().shapes.last().unwrap().kind,
            SShapeKind::Diagram { .. }
        ));

        // 3) Verify wrap_clipboard_bundle directly as well.
        let (diag2, ids2) = sample_glued_diagram(10.0, 6.0);
        let bundle2 = copy_selection(&diag2, diag2.pages[0].id, &ids2).unwrap();
        let wrapped = wrap_clipboard_bundle(&bundle2).unwrap();
        assert!(wrapped.width_in > wrapped.height_in * 2.0);
        assert!(slides.paste_clipboard_payload(MIME_DIAGRAM, &wrapped.bytes).is_ok());
        assert_eq!(slides.doc.borrow_mut().deck.slide(0).unwrap().shapes.len(), shapes_with_tb + 2);
    }

    #[test]
    fn corrupt_and_oversized_clipboard_bytes_fail_safely_without_panic() {
        let (diag, _ids) = sample_glued_diagram(8.5, 5.5);
        let valid = write_diagram(&diag, None).unwrap();

        let mut crc_flipped = valid.clone();
        crc_flipped[24] ^= 0xFF;

        let mut wrong_kind = valid.clone();
        wrong_kind[10] = 5; // DocKind::Stencil

        let truncated = valid[..20].to_vec();

        let mut empty_clip = Diagram::new();
        empty_clip.title = "clipboard".into();
        empty_clip.pages = vec![Page::new(1, "Clipboard")];
        let empty_clip_bytes = write_diagram(&empty_clip, None).unwrap();

        let oversized = vec![0u8; max_diagram_bytes() + 1];

        let slides = make_slides();
        let initial_shapes = slides.doc.borrow_mut().deck.slide(0).unwrap().shapes.len();

        for (name, bad) in [
            ("empty", Vec::new()),
            ("garbage", b"corrupt diagram bytes".to_vec()),
            ("crc_flipped", crc_flipped),
            ("wrong_kind", wrong_kind),
            ("truncated", truncated),
            ("empty_slice", empty_clip_bytes),
            ("oversized", oversized),
        ] {
            let res = slides.paste_clipboard_payload(MIME_DIAGRAM, &bad);
            assert!(res.is_err(), "expected Err for malformed clipboard payload '{name}'");
        }

        assert_eq!(
            slides.doc.borrow_mut().deck.slide(0).unwrap().shapes.len(),
            initial_shapes,
            "malformed pastes must leave slide untouched"
        );
    }

    #[test]
    fn exponential_group_dag_clipboard_bomb_is_rejected_promptly() {
        // 30 chained doubling groups -> 2^30 paths if unbounded.
        let mut bomb = Diagram::new();
        bomb.title = "clipboard".into();
        let mut page = Page::new(1, "Clipboard");
        let depth = 30u32;
        for i in 1..=depth {
            let mut g = DShape::new_rect(i, 2.0, 2.0, 1.0, 1.0);
            if i < depth {
                g.kind = ShapeKind::Group;
                g.children = vec![i + 1, i + 1];
            }
            page.shapes.push(g);
        }
        page.top_level = vec![1];
        bomb.pages = vec![page];
        let payload = write_diagram(&bomb, None).unwrap();

        let slides = make_slides();
        let initial_shapes = slides.doc.borrow_mut().deck.slide(0).unwrap().shapes.len();
        let res = slides.paste_clipboard_payload(MIME_DIAGRAM, &payload);
        assert!(res.is_err(), "exponential group DAG bomb must be rejected cleanly");
        assert_eq!(slides.doc.borrow_mut().deck.slide(0).unwrap().shapes.len(), initial_shapes);
    }
}
