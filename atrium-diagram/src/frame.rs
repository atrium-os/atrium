//! Inline rich text editing on shapes and connectors
//! (`docs/spec/officina-diagram.md` §5.6, §6.4).
//!
//! Mutates the active shape's [`ShapeText`] live for immediate visual feedback,
//! then commits a single undoable transaction when editing ends. For 1D
//! connectors, inline editing automatically applies a crisp white halo
//! background (`text_bkgnd`) and centered midpoint text block so connector
//! labels sit cleanly over lines.

use officina_diagram::geom::{apply, invert, shape_to_parent};
use officina_diagram::model::{
    CharStyle, Color, Page, PageId, ParaStyle, Shape, ShapeId, ShapeText, TextTransform,
};
use officina_diagram::ops::DiagramOp;
use officina_diagram::richtext::{format_inline_rich_text, parse_inline_rich_text, MAX_TEXT_BYTES};
use pergola::event::{Event, Key, KeyEventKind};
use pergola::geom::Point;

use crate::doc::Doc;
use crate::render::{composed_shape_xform, connector_polyline_in, Camera};

/// Crisp white halo color applied to 1D connector labels (`TextBkgnd`).
pub const CONNECTOR_HALO_WHITE: Color = Color::rgb(255, 255, 255);

/// Active inline text editor on a single shape or connector.
#[derive(Debug, Clone)]
pub struct FrameEdit {
    pub page_id: PageId,
    pub shape_id: ShapeId,
    pub original: ShapeText,
    pub is_1d: bool,
    pub original_text_bkgnd: Option<Color>,
    pub auto_halo: bool,
    pub connector_text_xform: Option<TextTransform>,
    pub text: String,
    initial_text: String,
    pub caret: usize,
    pub anchor: usize,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    initial_bold: bool,
    initial_italic: bool,
    initial_underline: bool,
}

impl FrameEdit {
    /// Starts editing `shape_id` on `page_id`, loading lightweight inline rich-text
    /// markup (`**bold**`, `*italic*`, `` `mono` ``, `- bullets`) and placing the caret at the end.
    pub fn begin(doc: &Doc, page_id: PageId, shape_id: ShapeId) -> Self {
        let shape_opt = doc.diagram.page(page_id).and_then(|p| p.shape(shape_id));
        let original = shape_opt.map(|s| s.text.clone()).unwrap_or_default();
        let is_1d = shape_opt.is_some_and(|s| s.is_1d);
        let original_text_bkgnd = shape_opt.and_then(|s| s.style.text_bkgnd);
        let auto_halo = is_1d && original_text_bkgnd.is_none();
        let connector_text_xform = shape_opt
            .filter(|s| s.is_1d && s.text.xform.is_none())
            .map(default_connector_text_xform);
        let text = format_inline_rich_text(&original);
        let end = text.len();
        let cs = original
            .char_styles
            .iter()
            .find(|c| c.ix == 0)
            .or_else(|| original.char_styles.first())
            .cloned()
            .unwrap_or_default();
        // Existing bold/italic runs are represented directly in `text` via `**...**` / `*...*`,
        // so base bold/italic flags only activate when toggled live during editing (or when the
        // shape started empty with an explicit base style).
        let base_bold = if original.runs.is_empty() { cs.bold } else { false };
        let base_italic = if original.runs.is_empty() { cs.italic } else { false };
        FrameEdit {
            page_id,
            shape_id,
            original,
            is_1d,
            original_text_bkgnd,
            auto_halo,
            connector_text_xform,
            initial_text: text.clone(),
            text,
            caret: end,
            anchor: end,
            bold: base_bold,
            italic: base_italic,
            underline: cs.underline,
            initial_bold: base_bold,
            initial_italic: base_italic,
            initial_underline: cs.underline,
        }
    }

    /// Commits changes as a single undoable transaction (including white halo
    /// `text_bkgnd` for 1D connectors), or no-ops if unchanged.
    pub fn finish(self, doc: &mut Doc) -> bool {
        let apply_halo = self.auto_halo && !self.text.is_empty();
        let unchanged = self.text == self.initial_text
            && self.bold == self.initial_bold
            && self.italic == self.initial_italic
            && self.underline == self.initial_underline;
        let new_text = self.build_shape_text();
        if (unchanged || new_text == self.original) && !apply_halo {
            // Restore original live state if any transient preview happened.
            if let Some(sh) = doc
                .diagram
                .page_mut(self.page_id)
                .and_then(|p| p.shape_mut(self.shape_id))
            {
                sh.text = self.original;
                sh.style.text_bkgnd = self.original_text_bkgnd;
            }
            return false;
        }

        // Restore original momentarily so `doc.run` records the exact inverse.
        let mut next_style = None;
        if let Some(sh) = doc
            .diagram
            .page_mut(self.page_id)
            .and_then(|p| p.shape_mut(self.shape_id))
        {
            sh.text = self.original;
            sh.style.text_bkgnd = self.original_text_bkgnd;
            if apply_halo {
                let mut st = sh.style.clone();
                st.text_bkgnd = Some(CONNECTOR_HALO_WHITE);
                next_style = Some(st);
            }
        }

        let mut ops = vec![DiagramOp::SetShapeText {
            page_id: self.page_id,
            shape_id: self.shape_id,
            text: Box::new(new_text),
        }];
        if let Some(st) = next_style {
            ops.push(DiagramOp::SetShapeStyle {
                page_id: self.page_id,
                shape_id: self.shape_id,
                style: Box::new(st),
            });
        }
        doc.run("Edit Text", ops);
        true
    }

    /// Cancels inline editing, restoring the original `ShapeText` and `text_bkgnd`
    /// without touching history.
    pub fn cancel(self, doc: &mut Doc) {
        if let Some(sh) = doc
            .diagram
            .page_mut(self.page_id)
            .and_then(|p| p.shape_mut(self.shape_id))
        {
            sh.text = self.original;
            sh.style.text_bkgnd = self.original_text_bkgnd;
        }
        doc.generation = doc.generation.saturating_add(1);
    }

    pub fn selection(&self) -> (usize, usize) {
        if self.caret <= self.anchor {
            (self.caret, self.anchor)
        } else {
            (self.anchor, self.caret)
        }
    }

    pub fn has_selection(&self) -> bool {
        self.caret != self.anchor
    }

    pub fn insert_str(&mut self, doc: &mut Doc, s: &str) {
        let (sel_a, sel_b) = self.selection();
        let next_len = self
            .text
            .len()
            .saturating_sub(sel_b.saturating_sub(sel_a))
            .saturating_add(s.len());
        if next_len > MAX_TEXT_BYTES {
            return;
        }
        self.delete_selected_range();
        let at = self.caret.min(self.text.len());
        if self.text.is_char_boundary(at) {
            self.text.insert_str(at, s);
            self.caret = at + s.len();
            self.anchor = self.caret;
            self.sync_live(doc);
        }
    }

    pub fn backspace(&mut self, doc: &mut Doc) {
        if self.has_selection() {
            self.delete_selected_range();
            self.sync_live(doc);
            return;
        }
        if self.caret == 0 {
            return;
        }
        let prev = prev_char_boundary(&self.text, self.caret);
        self.text.drain(prev..self.caret);
        self.caret = prev;
        self.anchor = prev;
        self.sync_live(doc);
    }

    pub fn delete_forward(&mut self, doc: &mut Doc) {
        if self.has_selection() {
            self.delete_selected_range();
            self.sync_live(doc);
            return;
        }
        if self.caret >= self.text.len() {
            return;
        }
        let next = next_char_boundary(&self.text, self.caret);
        self.text.drain(self.caret..next);
        self.anchor = self.caret;
        self.sync_live(doc);
    }

    pub fn toggle_bold(&mut self, doc: &mut Doc) {
        self.bold = !self.bold;
        self.sync_live(doc);
    }

    pub fn toggle_italic(&mut self, doc: &mut Doc) {
        self.italic = !self.italic;
        self.sync_live(doc);
    }

    pub fn toggle_underline(&mut self, doc: &mut Doc) {
        self.underline = !self.underline;
        self.sync_live(doc);
    }

    /// Handles a keyboard event while inline editing is active.
    /// Returns `Ok(true)` if consumed, `Ok(false)` if not handled, or `Err(true)` to commit / `Err(false)` to cancel.
    pub fn handle_key(&mut self, doc: &mut Doc, ev: &Event) -> Result<bool, bool> {
        let Event::Key {
            kind,
            key,
            modifiers,
            chars,
        } = ev
        else {
            return Ok(false);
        };
        if !kind.pressed() {
            return Ok(false);
        }
        let cmd = modifiers.ctrl || modifiers.meta;
        match key {
            Key::Escape => return Err(false),
            Key::Enter if modifiers.shift => {
                self.insert_str(doc, "\n");
                return Ok(true);
            }
            Key::Enter => return Err(true),
            Key::Backspace => {
                self.backspace(doc);
                return Ok(true);
            }
            Key::Delete => {
                self.delete_forward(doc);
                return Ok(true);
            }
            Key::Left => {
                self.caret = prev_char_boundary(&self.text, self.caret);
                if !modifiers.shift {
                    self.anchor = self.caret;
                }
                return Ok(true);
            }
            Key::Right => {
                self.caret = next_char_boundary(&self.text, self.caret);
                if !modifiers.shift {
                    self.anchor = self.caret;
                }
                return Ok(true);
            }
            Key::Home => {
                self.caret = 0;
                if !modifiers.shift {
                    self.anchor = 0;
                }
                return Ok(true);
            }
            Key::End => {
                self.caret = self.text.len();
                if !modifiers.shift {
                    self.anchor = self.caret;
                }
                return Ok(true);
            }
            Key::Char if cmd => match chars.to_ascii_lowercase().as_str() {
                "b" => {
                    self.toggle_bold(doc);
                    return Ok(true);
                }
                "i" => {
                    self.toggle_italic(doc);
                    return Ok(true);
                }
                "u" => {
                    self.toggle_underline(doc);
                    return Ok(true);
                }
                "a" => {
                    self.anchor = 0;
                    self.caret = self.text.len();
                    return Ok(true);
                }
                _ => return Ok(false),
            },
            Key::Char => {
                let clean: String = chars.chars().filter(|c| !c.is_control()).collect();
                if !clean.is_empty() {
                    self.insert_str(doc, &clean);
                    return Ok(true);
                }
            }
            _ => {}
        }
        if *kind == KeyEventKind::Down {
            Ok(false)
        } else {
            Ok(false)
        }
    }

    /// Approximate screen-space caret position and line height for rendering the caret overlay.
    pub fn caret_screen(&self, page: &Page, cam: &Camera) -> Option<(Point, f32)> {
        let sh = page.shape(self.shape_id)?;
        let xf = composed_shape_xform(page, self.shape_id);
        let center_in = if let Some(tx) = sh.text.xform.or(self.connector_text_xform) {
            apply(&xf, tx.pin_x, tx.pin_y)
        } else if sh.is_1d {
            polyline_midpoint(&connector_polyline_in(sh))
        } else {
            apply(&xf, sh.xform.width * 0.5, sh.xform.height * 0.5)
        };
        let sp = cam.in_to_screen(page.height_in, center_in.0, center_in.1);
        let h = (14.0 * cam.zoom as f32).clamp(10.0, 64.0);
        let safe_caret = self.caret.min(self.text.len());
        let prefix = if self.text.is_char_boundary(safe_caret) {
            &self.text[..safe_caret]
        } else {
            &self.text
        };
        let line_len = prefix.rsplit('\n').next().map_or(0, |l| l.chars().count());
        let total_len = self
            .text
            .rsplit('\n')
            .next()
            .map_or(0, |l| l.chars().count());
        let char_w = h * 0.52;
        let x_off = (line_len as f32 - total_len as f32 * 0.5) * char_w;
        Some((Point::new(sp.x + x_off, sp.y - h * 0.5), h))
    }

    fn delete_selected_range(&mut self) {
        let (a, b) = self.selection();
        if a < b && b <= self.text.len() && self.text.is_char_boundary(a) && self.text.is_char_boundary(b) {
            self.text.drain(a..b);
            self.caret = a;
            self.anchor = a;
        }
    }

    fn build_shape_text(&self) -> ShapeText {
        let mut cs = self
            .original
            .char_styles
            .iter()
            .find(|c| c.ix == 0)
            .or_else(|| self.original.char_styles.first())
            .cloned()
            .unwrap_or_else(CharStyle::default);
        cs.ix = 0;
        cs.bold = self.bold;
        cs.italic = self.italic;
        cs.underline = self.underline;

        let ps = self
            .original
            .para_styles
            .iter()
            .find(|p| p.ix == 0)
            .or_else(|| self.original.para_styles.first())
            .cloned()
            .unwrap_or_else(ParaStyle::default);

        let mut parsed = parse_inline_rich_text(&self.text, &cs, &ps);
        parsed.tabs = self.original.tabs.clone();
        parsed.xform = if self.text.is_empty() {
            self.original.xform
        } else {
            self.original.xform.or(self.connector_text_xform)
        };
        parsed
    }

    fn sync_live(&self, doc: &mut Doc) {
        let updated = self.build_shape_text();
        if let Some(sh) = doc
            .diagram
            .page_mut(self.page_id)
            .and_then(|p| p.shape_mut(self.shape_id))
        {
            sh.text = updated;
            if self.auto_halo {
                sh.style.text_bkgnd = if self.text.is_empty() {
                    self.original_text_bkgnd
                } else {
                    Some(CONNECTOR_HALO_WHITE)
                };
            }
        }
        doc.generation = doc.generation.saturating_add(1);
    }
}

/// Computes the arc-length midpoint of a 1D connector polyline in page inches.
pub fn polyline_midpoint(poly: &[(f64, f64)]) -> (f64, f64) {
    if poly.is_empty() {
        return (0.0, 0.0);
    }
    if poly.len() == 1 {
        return poly[0];
    }
    let total: f64 = poly
        .windows(2)
        .map(|w| (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1))
        .sum();
    if total <= 1e-9 {
        return poly[0];
    }
    let half = total * 0.5;
    let mut acc = 0.0;
    for w in poly.windows(2) {
        let seg = (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1);
        if acc + seg >= half && seg > 1e-9 {
            let t = ((half - acc) / seg).clamp(0.0, 1.0);
            return (w[0].0 + (w[1].0 - w[0].0) * t, w[0].1 + (w[1].1 - w[0].1) * t);
        }
        acc += seg;
    }
    poly[poly.len() / 2]
}

fn default_connector_text_xform(sh: &Shape) -> TextTransform {
    let poly = connector_polyline_in(sh);
    let mid_page = polyline_midpoint(&poly);
    let local = invert(&shape_to_parent(&sh.xform))
        .map(|inv| apply(&inv, mid_page.0, mid_page.1))
        .unwrap_or((sh.xform.width * 0.5, sh.xform.height * 0.5));
    let w = 1.4;
    let h = 0.30;
    TextTransform {
        pin_x: local.0,
        pin_y: local.1,
        loc_pin_x: w * 0.5,
        loc_pin_y: h * 0.5,
        width: w,
        height: h,
        angle: -sh.xform.angle,
    }
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    let i = idx.min(s.len());
    s[..i].char_indices().next_back().map_or(0, |(pos, _)| pos)
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    let i = idx.min(s.len());
    s[i..].chars().next().map_or(i, |c| i + c.len_utf8())
}
