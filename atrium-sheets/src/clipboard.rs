//! Sheets sends Tabula a native range with HTML and plain text alternatives.
//! The native range contains typed values, styles and comments. The source document can
//! match its own offer to use the original formulas and one-shot cut state.
//!
//! On paste, Sheets also accepts live vector `application/vnd.atrium.officina-diagram`
//! payloads from `atrium-diagram` (`docs/spec/officina-diagram.md` §7.2, §9 D6)
//! before HTML or plain-text fallbacks, handling both `ClipboardBundle` selection
//! slices (tight-cropped to content bounds) and full `.odiagram` containers under
//! strict size, CRC, schema, finite-matrix, and DAG visit-cap ceilings.

use std::collections::HashSet;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use officina_convert::html_clipboard::{self, MAX_HTML_BYTES, MAX_NATIVE_BYTES, MIME as HTML};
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
use officina_grid::addr::Rect;
use officina_grid::clip::Clip;
use officina_grid::diagram::MAX_DIAGRAM_BYTES;
use pergola::clipboard::{self, MAX_FORMAT_BYTES};

/// Native live-vector diagram MIME published by `atrium-diagram` on Tabula.
pub const MIME_DIAGRAM: &str = "application/vnd.atrium.officina-diagram";
pub const MIME_CELLS: &str = "application/vnd.atrium.sheets.cells";
pub const MIME_HTML: &str = HTML;
pub const MIME_TEXT: &str = "text/plain";

/// Ordered Tabula MIME preference for rich paste into a sheet.
pub const PASTE_ACCEPT: &[&str] = &[MIME_DIAGRAM, MIME_CELLS, MIME_HTML, MIME_TEXT];

const CELLS: &str = MIME_CELLS;
const TEXT: &str = MIME_TEXT;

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

/// Hard byte ceiling for clipboard diagram payloads in Sheets.
#[inline]
pub fn max_diagram_bytes() -> usize {
    (MAX_DIAGRAM_BYTES as usize).min(MAX_FORMAT_BYTES)
}

/// Validates and normalizes `application/vnd.atrium.officina-diagram` clipboard bytes.
///
/// Accepts both:
/// - `atrium-diagram` selection slices (`title == "clipboard"`, single page `"Clipboard"`),
///   which are cropped tightly to their shapes' bounding box plus a small margin;
/// - raw full `.odiagram` containers (`OFFICINA\0\0\x04\0`), which keep their page layout
///   after verifying finite page dimensions and bounded group-DAG visit complexity.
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
        // Guard full `.odiagram` payloads (including referenced `back_page` chains)
        // against exponential group-DAG bombs before entering the workbook.
        crate::diagram_render::verify_page_chain_dag_budget(&diag, 0)?;
        let width_in = page.width_in.clamp(MIN_DIAGRAM_IN, MAX_DIAGRAM_IN);
        let height_in = page.height_in.clamp(MIN_DIAGRAM_IN, MAX_DIAGRAM_IN);
        Ok(PreparedDiagram { bytes: bytes.to_vec(), width_in, height_in })
    }
}

/// Wraps a decoded [`ClipboardBundle`] selection slice into a bounded, tight-fitted
/// 1-page `.odiagram` container ready to embed via [`crate::doc::Doc::insert_diagram`].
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

/// Validates and pastes an `application/vnd.atrium.officina-diagram` payload at
/// the active cell `(area.r0, area.c0)` via an undoable `GridOp::Diagrams` op.
pub fn paste_diagram_payload(
    doc: &mut crate::doc::Doc,
    area: Rect,
    bytes: &[u8],
) -> Result<usize, String> {
    let prepared = prepare_diagram_bytes(bytes)?;
    let idx = doc.insert_diagram(
        prepared.bytes,
        0,
        area.r0,
        area.c0,
        prepared.width_in,
        prepared.height_in,
        None,
    )?;
    doc.status = "Diagram pasted.".into();
    Ok(idx)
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
        page.back_page = None;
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

pub fn copy(doc: &mut crate::doc::Doc, rect: Rect, cut: bool) {
    if cut && doc.wb.sheet_protected(rect.sheet) {
        doc.status = crate::sheet_protection::REFUSED.into();
        return;
    }
    let clip = Clip::take(&doc.wb, rect, cut);
    let Some(text) = doc.copy_tsv_bounded(clip.from, MAX_FORMAT_BYTES) else {
        doc.status = "Selection exceeds the system clipboard size limit.".into();
        return;
    };
    let mut id = [0u8; 16];
    // SAFETY: the writable buffer is exactly 16 bytes, within getentropy's limit.
    if unsafe { libc::getentropy(id.as_mut_ptr().cast(), id.len()) } != 0 {
        doc.status = "Couldn't create a clipboard copy ID.".into();
        return;
    }
    let rich = clip.encode_system(&id, MAX_FORMAT_BYTES);
    if cut && rich.is_none() {
        doc.status = "That is too large to cut. Select a smaller range.".into();
        return;
    }

    let mut formats = vec![(TEXT, text.as_bytes())];
    if let Some(ref bytes) = rich {
        formats.push((CELLS, bytes));
    }
    let html = html_clipboard::write(&doc.wb, clip.from);
    if let Some(html) = &html {
        formats.push((HTML, html.as_bytes()));
    }
    match clipboard::copy_formats(&formats, false) {
        Ok(()) => doc.keep_system_clip(clip, rich),
        Err(e) => doc.status = format!("Couldn't copy: {e:?}"),
    }
}

pub fn paste(doc: &mut crate::doc::Doc, area: Rect, plain: bool) {
    if plain {
        doc.html_paste = None;
    } else if doc.html_paste.is_some() {
        doc.status = "An HTML clipboard paste is already being prepared.".into();
        return;
    }
    let accept: &[&str] = if plain { &[TEXT] } else { PASTE_ACCEPT };
    match clipboard::paste_format(accept) {
        Ok(Some((mime, bytes))) if mime == MIME_DIAGRAM => {
            if let Err(e) = paste_diagram_payload(doc, area, &bytes) {
                doc.status = e;
            }
        }
        Ok(Some((mime, bytes))) if mime == CELLS => doc.paste_system(area, &bytes, MAX_FORMAT_BYTES),
        Ok(Some((mime, bytes))) if mime == HTML => start_html(doc, area, bytes),
        Ok(Some((mime, bytes))) if mime == TEXT => {
            doc.paste_tsv(area.r0, area.c0, &String::from_utf8_lossy(&bytes));
        }
        Ok(_) => doc.status = "The clipboard holds no diagram, cells, or text.".into(),
        Err(e) => doc.status = format!("Couldn't paste: {e:?}"),
    }
}

pub(crate) struct PendingHtml {
    area: Rect,
    edits: u64,
    rx: Receiver<Result<Vec<u8>, String>>,
}

fn start_html(doc: &mut crate::doc::Doc, area: Rect, bytes: Vec<u8>) {
    if bytes.len() > MAX_HTML_BYTES {
        doc.status = "HTML clipboard data exceeds 1 MiB. Ctrl+Shift+V pastes plain text.".into();
        return;
    }
    let (tx, rx) = mpsc::channel();
    let worker = std::thread::Builder::new().name("paste-html".into()).spawn(move || {
        let _ = tx.send(crate::files::convert(html_clipboard::WORKER_KIND, &bytes).map(|(range, _)| range));
    });
    match worker {
        Ok(_) => {
            doc.html_paste = Some(PendingHtml { area, edits: doc.edits, rx });
            doc.status = "Reading the clipboard table…".into();
        }
        Err(e) => doc.status = format!("Couldn't start HTML paste: {e}"),
    }
}

/// Finish the pending paste at the original selection only if its sheet and
/// edit revision still match. The activation was already spent on Tabula GET.
pub(crate) fn poll_html(doc: &mut crate::doc::Doc) -> bool {
    let Some(pending) = &doc.html_paste else { return false; };
    let got = match pending.rx.try_recv() {
        Ok(result) => result,
        Err(TryRecvError::Empty) => return false,
        Err(TryRecvError::Disconnected) => Err("Clipboard conversion stopped.".into()),
    };
    let (area, edits) = (pending.area, pending.edits);
    doc.html_paste = None;
    if doc.sheet != area.sheet || doc.edits != edits {
        doc.status = "Clipboard paste canceled because the sheet changed.".into();
    } else {
        match got {
            Ok(bytes) => doc.paste_external(area, &bytes, MAX_NATIVE_BYTES),
            Err(e) => doc.status = format!("{e} Ctrl+Shift+V pastes plain text."),
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use fresco_protocol::FILL_MAX_COORD;
    use officina_diagram::model::{
        rgb as drgb, Color as DColor, Connect, Diagram, Fill as DFill, Page, Shape as DShape,
        ShapeText, Stroke as DStroke, FROM_PART_BEGIN, FROM_PART_END, TO_PART_WHOLE_SHAPE,
    };
    use officina_diagram::native::write_diagram;
    use officina_diagram::ops::copy_selection;
    use officina_diagram::routing::reroute_connected;
    use officina_grid::addr::Rect as GridRect;
    use officina_grid::native;
    use pergola::clipboard::{Backend, Error as ClipError, Token};
    use pergola::event::{Event, Key, KeyEventKind, Modifiers};
    use pergola::geom::{Point, Rect};
    use pergola::node::Node;
    use pergola::theme::Semantic;
    use pergola::view::{Ctx, View};
    use pergola::widgets::GridSource;
    use pergola::{App, Color as PergolaColor};

    use super::*;
    use crate::doc::Doc;
    use crate::source::{SheetSource, KEY_DIAGRAM};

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
        diag.title = "Data Pipeline".into();
        diag.pages[0].width_in = page_w;
        diag.pages[0].height_in = page_h;
        let a_id = diag.alloc_id();
        let b_id = diag.alloc_id();
        let c_id = diag.alloc_id();

        let mut a = DShape::new_rect(a_id, 2.0, 5.0, 2.0, 1.0);
        a.style.fill = Some(DFill::Solid(DColor::Rgba(drgb(0x44, 0x72, 0xC4))));
        a.text = ShapeText::plain("Ingest");

        let mut b = DShape::new_rect(b_id, 6.0, 5.0, 2.0, 1.0);
        b.style.fill = Some(DFill::Solid(DColor::Rgba(drgb(0x70, 0xAD, 0x47))));
        b.text = ShapeText::plain("Warehouse");

        let mut conn = DShape::new_connector(c_id, 3.0, 5.0, 5.0, 5.0);
        let mut cst = conn.style.stroke.unwrap_or_else(DStroke::default);
        cst.end_arrow = 4; // stealth arrowhead
        cst.width_pt = 2.0;
        conn.style.stroke = Some(cst);
        conn.text = ShapeText::plain("Stream");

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

    struct MockClipboard {
        formats: Vec<(String, Vec<u8>)>,
        last_accept: Rc<RefCell<Vec<String>>>,
    }

    impl Backend for MockClipboard {
        fn set(
            &mut self,
            _token: Token,
            formats: &[(&str, &[u8])],
            _sensitive: bool,
        ) -> Result<(), ClipError> {
            self.formats = formats.iter().map(|(m, b)| ((*m).to_string(), b.to_vec())).collect();
            Ok(())
        }
        fn get(
            &mut self,
            _token: Token,
            accept: &[&str],
        ) -> Result<Option<(String, Vec<u8>)>, ClipError> {
            *self.last_accept.borrow_mut() = accept.iter().map(|s| (*s).to_string()).collect();
            for want in accept {
                if let Some((m, b)) = self.formats.iter().find(|(m, _)| m == want) {
                    return Ok(Some((m.clone(), b.clone())));
                }
            }
            Ok(None)
        }
        fn drop_get(
            &mut self,
            token: Token,
            accept: &[&str],
        ) -> Result<Option<(String, Vec<u8>)>, ClipError> {
            self.get(token, accept)
        }
    }

    /// Minimal Pergola view to invoke `clipboard::paste` under a real
    /// `App::handle_event_activated` press token.
    struct PasteHarness {
        doc: Rc<RefCell<Doc>>,
        area: GridRect,
        plain: bool,
    }

    impl View for PasteHarness {
        fn render(&self, ctx: &mut Ctx) {
            let id = ctx.add(Node::Rect {
                rect: Rect::new(0.0, 0.0, 200.0, 200.0),
                fill: PergolaColor::TRANSPARENT,
                radius: 0.0,
            });
            ctx.focusable(id);
            let doc = self.doc.clone();
            let area = self.area;
            let plain = self.plain;
            ctx.on_key(id, move |_| {
                paste(&mut doc.borrow_mut(), area, plain);
            });
        }
    }

    fn trigger_tabula_paste(doc: &Rc<RefCell<Doc>>, area: GridRect, plain: bool) {
        let mut app = App::new(PasteHarness { doc: doc.clone(), area, plain });
        app.tick();
        app.handle_event(Event::PointerDown { at: Point::new(10.0, 10.0) });
        app.handle_event(Event::PointerUp { at: Point::new(10.0, 10.0) });
        app.handle_event_activated(
            Event::Key {
                kind: KeyEventKind::Down,
                key: Key::Char,
                modifiers: Modifiers { ctrl: true, shift: plain, alt: false, meta: false },
                chars: "v".into(),
            },
            Some([0x55; 16]),
        );
    }

    fn assert_renders_pergola_vectors_and_exports_pdf(doc: &Rc<RefCell<Doc>>) {
        let src = SheetSource::new(doc.clone());
        let theme = Semantic::LIGHT;
        let floats = src.floats([0.0, 0.0, 2000.0, 2000.0], &theme);
        let diag_float = floats
            .iter()
            .find(|f| f.key & KEY_DIAGRAM != 0)
            .expect("expected KEY_DIAGRAM GridFloat");
        let mut fill_nodes = 0usize;
        let mut glyph_nodes = 0usize;
        for node in diag_float.nodes.iter() {
            match node {
                Node::Fill(fp) => {
                    assert!(fp.validate().is_ok(), "FillParams must pass Fresco wire validation");
                    for &[x, y] in &fp.points {
                        assert!(
                            x.abs() <= FILL_MAX_COORD && y.abs() <= FILL_MAX_COORD,
                            "FillParams point ({x}, {y}) exceeded FILL_MAX_COORD"
                        );
                    }
                    fill_nodes += 1;
                }
                Node::Glyphs { glyphs, .. } => {
                    assert!(!glyphs.is_empty());
                    glyph_nodes += 1;
                }
                _ => {}
            }
        }
        assert!(
            fill_nodes >= 4,
            "expected Pergola vector Node::Fills (boxes + shaft + arrowhead), got {fill_nodes}"
        );
        assert!(
            glyph_nodes >= 1,
            "expected Pergola Node::Glyphs for diagram text labels, got {glyph_nodes}"
        );

        let snap = crate::print::snapshot(doc).unwrap();
        assert!(
            snap.drawings
                .iter()
                .any(|d| matches!(d.content, officina_pdf::sheet::DrawingContent::Diagram { .. })),
            "print snapshot must include embedded Diagram drawing"
        );
        let pdf = crate::print::pdf(&snap, 612.0, 792.0, "Sheets Diagram").unwrap();
        assert!(pdf.starts_with(b"%PDF"));
    }

    #[test]
    fn embed_glued_diagram_round_trips_osheets_renders_vectors_exports_pdf_and_undoes() {
        let (diag, _ids) = sample_glued_diagram(8.0, 3.0);
        let raw = write_diagram(&diag, None).unwrap();

        let doc = Rc::new(RefCell::new(Doc::new("pipeline.osheets")));
        let idx = doc
            .borrow_mut()
            .insert_diagram(raw.clone(), 0, 2, 1, 8.0, 3.0, Some("Data Pipeline".into()))
            .unwrap();
        assert_eq!(idx, 0);
        assert_eq!(doc.borrow().wb.diagrams().len(), 1);
        assert_eq!(doc.borrow().wb.diagrams()[0].anchor.from, (2, 1, 0.0, 0.0));

        // Round-trip through .osheets native container and reload via Doc::from_native.
        let saved = native::save_to_vec(&doc.borrow().wb);
        let reloaded = Rc::new(RefCell::new(Doc::from_native("pipeline.osheets", &saved).unwrap()));
        assert_eq!(reloaded.borrow().wb.diagrams().len(), 1);
        assert_eq!(reloaded.borrow().wb.diagrams()[0].data.bytes(), raw.as_slice());
        assert_eq!(reloaded.borrow().wb.diagrams()[0].alt.as_deref(), Some("Data Pipeline"));

        assert_renders_pergola_vectors_and_exports_pdf(&reloaded);

        // Undo removes the diagram cleanly and redo restores it.
        {
            let mut d = doc.borrow_mut();
            d.undo();
            assert!(d.wb.diagrams().is_empty(), "undo must remove embedded diagram");
            d.redo();
            assert_eq!(d.wb.diagrams().len(), 1, "redo must restore embedded diagram");
        }
    }

    #[test]
    fn tabula_paste_prefers_clipboard_bundle_diagram_renders_vectors_exports_pdf_and_undoes() {
        let (diag, ids) = sample_glued_diagram(11.0, 8.5);
        let bundle = copy_selection(&diag, diag.pages[0].id, &ids).unwrap();
        let bundle_bytes = encode_diagram_clipboard_bundle(&bundle);

        let last_accept = Rc::new(RefCell::new(Vec::new()));
        pergola::clipboard::set_backend(Box::new(MockClipboard {
            formats: vec![
                (MIME_TEXT.into(), b"Ingest\nWarehouse\nStream".to_vec()),
                (MIME_HTML.into(), b"<table><tr><td>fallback</td></tr></table>".to_vec()),
                (MIME_DIAGRAM.into(), bundle_bytes),
            ],
            last_accept: last_accept.clone(),
        }));

        let doc = Rc::new(RefCell::new(Doc::new("paste-test.osheets")));
        let area = GridRect { sheet: 0, r0: 3, c0: 2, r1: 3, c1: 2 };
        trigger_tabula_paste(&doc, area, false);

        assert_eq!(
            last_accept.borrow().as_slice(),
            &[
                MIME_DIAGRAM.to_string(),
                MIME_CELLS.to_string(),
                MIME_HTML.to_string(),
                MIME_TEXT.to_string()
            ],
            "must request application/vnd.atrium.officina-diagram before HTML and text fallbacks"
        );
        assert_eq!(doc.borrow().wb.diagrams().len(), 1, "status: {}", doc.borrow().status);
        let anchor = doc.borrow().wb.diagrams()[0].anchor;
        assert_eq!(anchor.sheet, 0);
        assert_eq!(anchor.from, (3, 2, 0.0, 0.0), "must anchor at active cell C4");

        // Tight-cropped wide selection (6 in x ~1 in) must stay wide on the grid!
        let src = SheetSource::new(doc.clone());
        let floats = src.floats([0.0, 0.0, 2000.0, 2000.0], &Semantic::LIGHT);
        let df = floats.iter().find(|f| f.key & KEY_DIAGRAM != 0).unwrap();
        assert!(df.at[2] > df.at[3] * 2.0, "cropped selection should stay wide: {:?}", df.at);

        assert_renders_pergola_vectors_and_exports_pdf(&doc);

        // Undo removes pasted diagram cleanly, redo restores it.
        {
            let mut d = doc.borrow_mut();
            d.undo();
            assert!(d.wb.diagrams().is_empty());
            d.redo();
            assert_eq!(d.wb.diagrams().len(), 1);
        }
    }

    #[test]
    fn paste_raw_odiagram_wrap_bundle_and_text_fallback_work() {
        let (diag, ids) = sample_glued_diagram(12.0, 3.0);
        let raw = write_diagram(&diag, None).unwrap();

        let doc = Rc::new(RefCell::new(Doc::new("raw-paste.osheets")));
        let area = GridRect { sheet: 0, r0: 1, c0: 1, r1: 1, c1: 1 };
        let idx = paste_diagram_payload(&mut doc.borrow_mut(), area, &raw).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(doc.borrow().wb.diagrams()[0].anchor.from, (1, 1, 0.0, 0.0));

        // 4:1 natural aspect ratio preserved in anchored pixel box.
        let src = SheetSource::new(doc.clone());
        let floats = src.floats([0.0, 0.0, 2000.0, 2000.0], &Semantic::LIGHT);
        let df = floats.iter().find(|f| f.key & KEY_DIAGRAM != 0).unwrap();
        let ratio = df.at[2] / df.at[3];
        assert!((ratio - 4.0).abs() < 0.1, "4:1 aspect ratio must be preserved, got {ratio}");

        assert_renders_pergola_vectors_and_exports_pdf(&doc);

        // Direct wrap_clipboard_bundle works too.
        let bundle = copy_selection(&diag, diag.pages[0].id, &ids).unwrap();
        let wrapped = wrap_clipboard_bundle(&bundle).unwrap();
        assert!(wrapped.width_in > wrapped.height_in * 2.0);
        assert!(wrapped.bytes.starts_with(b"OFFICINA"));
        assert!(paste_diagram_payload(&mut doc.borrow_mut(), area, &wrapped.bytes).is_ok());
        assert_eq!(doc.borrow().wb.diagrams().len(), 2);

        // Text fallback when clipboard only holds text/plain.
        pergola::clipboard::set_backend(Box::new(MockClipboard {
            formats: vec![(MIME_TEXT.into(), b"CellValue".to_vec())],
            last_accept: Rc::new(RefCell::new(Vec::new())),
        }));
        let tdoc = Rc::new(RefCell::new(Doc::new("text.osheets")));
        trigger_tabula_paste(&tdoc, GridRect { sheet: 0, r0: 0, c0: 0, r1: 0, c1: 0 }, false);
        assert!(tdoc.borrow().wb.diagrams().is_empty());
        assert_eq!(
            tdoc.borrow().wb.value(0, 0, 0).display(),
            "CellValue"
        );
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

        let mut empty_clip = Diagram::new();
        empty_clip.title = "clipboard".into();
        empty_clip.pages = vec![Page::new(1, "Clipboard")];
        let empty_clip_bytes = write_diagram(&empty_clip, None).unwrap();

        let oversized = vec![0u8; max_diagram_bytes() + 1];

        let mut doc = Doc::new("bad-paste.osheets");
        let area = GridRect { sheet: 0, r0: 0, c0: 0, r1: 0, c1: 0 };
        for (name, bad) in [
            ("empty", Vec::new()),
            ("garbage", b"not an odiagram".to_vec()),
            ("crc_flipped", crc_flipped),
            ("wrong_kind", wrong_kind),
            ("truncated", truncated),
            ("empty_slice", empty_clip_bytes),
            ("oversized", oversized),
        ] {
            let res = paste_diagram_payload(&mut doc, area, &bad);
            assert!(res.is_err(), "expected Err for malformed clipboard payload '{name}'");
        }
        assert!(doc.wb.diagrams().is_empty(), "malformed pastes must leave workbook untouched");
    }

    #[test]
    fn exponential_group_dag_clipboard_bomb_is_rejected_promptly() {
        // 32 chained doubling groups -> 2^32 paths if unbounded.
        let make_bomb_page = |id: u32, name: &str, is_bg: bool| {
            let mut page = Page::new(id, name);
            page.is_background = is_bg;
            let depth = 32u32;
            for i in 1..=depth {
                let mut g = DShape::new_rect(i, 2.0, 2.0, 1.0, 1.0);
                if i < depth {
                    g.kind = ShapeKind::Group;
                    g.children = vec![i + 1, i + 1];
                }
                page.shapes.push(g);
            }
            page.top_level = vec![1];
            page
        };
        let build_bomb = |title: &str, page_name: &str| {
            let mut bomb = Diagram::new();
            bomb.title = title.into();
            bomb.pages = vec![make_bomb_page(1, page_name, false)];
            write_diagram(&bomb, None).unwrap()
        };

        let clip_bomb = build_bomb("clipboard", "Clipboard");
        let raw_bomb = build_bomb("Innocent Title", "Page-1");

        // Empty foreground page referencing a 2^32 DAG background page via `back_page`.
        let mut back_bomb = Diagram::new();
        back_bomb.title = "Background Chain Bomb".into();
        let mut front = Page::new(1, "Front");
        front.back_page = Some(2);
        back_bomb.pages = vec![front, make_bomb_page(2, "BackBomb", true)];
        let back_bomb_bytes = write_diagram(&back_bomb, None).unwrap();

        let mut doc = Doc::new("bomb-test.osheets");
        let area = GridRect { sheet: 0, r0: 0, c0: 0, r1: 0, c1: 0 };
        assert!(
            paste_diagram_payload(&mut doc, area, &clip_bomb).is_err(),
            "exponential group DAG clipboard slice bomb must be rejected promptly"
        );
        assert!(
            paste_diagram_payload(&mut doc, area, &raw_bomb).is_err(),
            "exponential group DAG raw .odiagram bomb must be rejected promptly"
        );
        assert!(
            paste_diagram_payload(&mut doc, area, &back_bomb_bytes).is_err(),
            "exponential group DAG back_page chain bomb must be rejected promptly"
        );
        assert!(doc.wb.diagrams().is_empty());

        // Craft a raw .osheets container containing a 2^32 DAG DIAGRAM chunk directly
        // (bypassing clipboard) and verify Doc::from_native refuses it promptly!
        let craft_osheets_with_diagram = |diag_bytes: &[u8]| {
            let mut base = officina_grid::Workbook::new();
            base.add_sheet("Sheet1").unwrap();
            let base_bytes = native::save_to_vec(&base);
            let reader = officina_core::container::ContainerReader::open(
                &base_bytes,
                officina_core::container::Limits::default(),
            )
            .unwrap();
            let mut cw = officina_core::container::ContainerWriter::new(
                Vec::new(),
                officina_core::container::DocKind::Sheets,
            )
            .unwrap();
            for (i, entry) in reader.entries().iter().enumerate() {
                cw.add(entry.kind, reader.chunk(i).unwrap()).unwrap();
            }
            let mut w = officina_core::wire::Writer::new();
            w.u8(0); // flags: no alt
            w.u16(0); // sheet 0
            for (r, c, x, y) in [(0u32, 0u32, 0.0f64, 0.0f64), (5, 4, 0.0, 0.0)] {
                w.u32(r);
                w.u32(c);
                w.f64(x);
                w.f64(y);
            }
            w.u32(0); // page_index 0
            w.bytes(diag_bytes);
            cw.add(native::DIAGRAM, &w.into_bytes()).unwrap();
            cw.finish().unwrap()
        };

        let hostile_osheets_fg = craft_osheets_with_diagram(&raw_bomb);
        assert!(
            Doc::from_native("hostile-fg.osheets", &hostile_osheets_fg).is_err(),
            "Doc::from_native must reject embedded 2^32 DAG bomb .odiagram"
        );
        let hostile_osheets_bg = craft_osheets_with_diagram(&back_bomb_bytes);
        assert!(
            Doc::from_native("hostile-bg.osheets", &hostile_osheets_bg).is_err(),
            "Doc::from_native must reject embedded back_page 2^32 DAG bomb .odiagram"
        );

        // Even if diagram_nodes is called directly on a 2^32 DAG bomb, it returns
        // promptly with a placeholder instead of hanging.
        let nodes = crate::diagram_render::diagram_nodes(
            &back_bomb_bytes,
            0,
            240.0,
            160.0,
            &Semantic::LIGHT,
        );
        assert!(!nodes.is_empty());
    }

    #[test]
    fn insert_diagram_rejects_invalid_alt_without_recording_noop_undo() {
        let (diag, _ids) = sample_glued_diagram(6.0, 3.0);
        let raw = write_diagram(&diag, None).unwrap();

        let mut doc = Doc::new("alt-check.osheets");
        let edits0 = doc.edits;
        // Empty alt text and control-char alt text are both rejected before run_action.
        assert!(doc.insert_diagram(raw.clone(), 0, 0, 0, 6.0, 3.0, Some("".into())).is_err());
        assert!(doc.insert_diagram(raw, 0, 0, 0, 6.0, 3.0, Some("bad\x07alt".into())).is_err());
        assert!(doc.wb.diagrams().is_empty());
        assert_eq!(doc.edits, edits0, "rejected insert_diagram must not record a no-op undo step");
    }

    #[test]
    fn sheet_protection_blocks_diagram_paste_when_objects_locked() {
        let (diag, _ids) = sample_glued_diagram(6.0, 3.0);
        let raw = write_diagram(&diag, None).unwrap();

        let mut doc = Doc::new("protected.osheets");
        let prot = officina_grid::protection::SheetProtection::new(
            officina_grid::protection::ProtectionFormat::Excel,
        );
        doc.run(
            "Protect Sheet",
            vec![officina_grid::ops::GridOp::Protection { sheet: 0, protection: Some(prot) }],
        );
        let area = GridRect { sheet: 0, r0: 0, c0: 0, r1: 0, c1: 0 };
        assert!(paste_diagram_payload(&mut doc, area, &raw).is_err());
        assert!(doc.wb.diagrams().is_empty());
    }
}
