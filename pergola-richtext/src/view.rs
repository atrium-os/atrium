//! The paged view: pages stacked down a scroll view, each a scene group keyed
//! by its page number, sent only for the pages near the viewport (so a
//! 1,500-page document holds as many nodes as a 3-page one, officina.md §7.4).
//! Text is drawn as shaped glyph runs from the paragraph layouts; the selection
//! and the caret sit in an overlay group, so moving the caret sends no page.
//!
//! The content scrolls in `f64` and is placed relative to a base that moves in
//! steps of [`REBASE`] (as `GridView` does), so node coordinates stay small at
//! page 1,500.
//!
//! Zoom 1 shows a point as 4/3 Pergola units (the 96-dpi convention of other
//! word processors' 100%).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use fresco_protocol::TextureXfParams;
use officina_text::model::CommentId;
use officina_text::paint::{paint_page, ImageSource, Item};
use officina_text::twips;
use pergola::event::{Event, Key, KeyEventKind};
use pergola::geom::{Point, Rect};
use pergola::glyphs::Glyph as PGlyph;
use pergola::interaction::{DragPhase, ScrollInput};
use pergola::layout::FlexStyle;
use pergola::node::{Node, NodeId};
use pergola::reactive::Mutable;
use pergola::view::{Ctx, View};
use pergola::widgets::scroll_view::ScrollState;
use pergola::Color;
use pergola_document::Faces;

use officina_text::track::{Edit, EditKind};

use crate::editor::{DragKind, Follow, ObjectDrag, Editor, Outcome, Pos};

/// Space between pages and around them, in units.
pub const GAP: f32 = 16.0;
/// The base for node coordinates moves in steps of this many units.
pub const REBASE: f64 = 8192.0;
/// Pagination per frame while it runs in the background.
pub const FRAME_BUDGET: Duration = Duration::from_millis(6);

/// The geometry one render used, for the handlers.
#[derive(Debug, Clone)]
struct Geom {
    rect: Rect,
    /// Units per layout unit.
    k: f64,
    /// The document's page: its size, where it sits across, its margins.
    page_w: f64,
    page_h: f64,
    left: f64,
    margin_x: f64,
    margin_y: f64,
    /// Pages of other sizes (sections with their own): each page laid out so
    /// far, when any differs; pages past them are the document's.
    boxes: std::rc::Rc<[PageBox]>,
    /// The widest page.
    max_w: f64,
    /// Space between pages (a hairline in continuous view).
    gap: f64,
    /// What continuous view cuts from the document page's top and bottom.
    ct: f64,
    cb: f64,
}

/// One page's place in the view: its top, size and margins (view units).
#[derive(Debug, Clone, Copy)]
struct PageBox {
    top: f64,
    w: f64,
    h: f64,
    mx: f64,
    my: f64,
    /// Cut from the top and bottom in continuous view (else 0): the page
    /// shows from `top + ct` to `top + h - cb`.
    ct: f64,
    cb: f64,
}

/// The line between pages in continuous view.
pub const SEAM: f32 = 6.0;

impl Geom {
    fn of(ed: &Editor, rect: Rect, zoom: f32) -> Geom {
        let g = &ed.doc.page;
        let zoom = if ed.reading {
            // The whole page in the view.
            let (pw, ph) = (twips(g.width as i64) as f64 * 4.0 / 3.0 / officina_text::LU as f64, twips(g.height as i64) as f64 * 4.0 / 3.0 / officina_text::LU as f64);
            (((rect.h() as f64 - 2.0 * GAP as f64) / ph).min((rect.w() as f64 - 2.0 * GAP as f64) / pw)).clamp(0.25, 5.0) as f32
        } else {
            zoom
        };
        let k = zoom as f64 * 4.0 / 3.0 / officina_text::LU as f64;
        let trim = ed.continuous && !ed.reading;
        let gap = if trim { SEAM as f64 } else { GAP as f64 };
        let cut = |s: &officina_text::model::PageSetup| if trim { (twips(s.margin_top as i64) as f64 * k, twips(s.margin_bottom as i64) as f64 * k) } else { (0.0, 0.0) };
        let page_w = twips(g.width as i64) as f64 * k;
        let page_h = twips(g.height as i64) as f64 * k;
        // With comments, the page and the balloon column are centred together
        // when both fit.
        let side = BALLOON_W as f64 + 16.0;
        let left = if ed.review {
            // The review lane takes the right of the view.
            ((rect.w() as f64 - LANE_W as f64 - page_w) / 2.0).max(GAP as f64)
        } else if !ed.doc.comments.is_empty() && rect.w() as f64 >= page_w + side + 2.0 * GAP as f64 {
            ((rect.w() as f64 - page_w - side) / 2.0).max(GAP as f64)
        } else {
            ((rect.w() as f64 - page_w) / 2.0).max(GAP as f64)
        };
        let pages = ed.pages.pages();
        let (mut boxes, mut max_w) = (Vec::new(), page_w);
        if pages.iter().any(|p| p.setup != *g) {
            // Where the next page starts showing.
            let mut vt = gap;
            for p in pages {
                let s = &p.setup;
                let (ct, cb) = cut(s);
                let b = PageBox { top: vt - ct, w: twips(s.width as i64) as f64 * k, h: twips(s.height as i64) as f64 * k, mx: twips(s.margin_start as i64) as f64 * k, my: twips(s.margin_top as i64) as f64 * k, ct, cb };
                max_w = max_w.max(b.w);
                vt += b.h - ct - cb + gap;
                boxes.push(b);
            }
        }
        let (ct, cb) = cut(g);
        Geom { rect, k, page_w, page_h, left, margin_x: twips(g.margin_start as i64) as f64 * k, margin_y: twips(g.margin_top as i64) as f64 * k, boxes: boxes.into(), max_w, gap, ct, cb }
    }
    /// Page `i`'s place: its own, or the document page's.
    fn page(&self, i: usize) -> PageBox {
        match self.boxes.get(i) {
            Some(b) => *b,
            None => {
                // Where the first page past the boxes starts showing.
                let (vt, n) = match self.boxes.last() {
                    Some(b) => (b.top + b.h - b.cb + self.gap, self.boxes.len()),
                    None => (self.gap, 0),
                };
                PageBox { top: vt + (i - n) as f64 * self.pitch() - self.ct, w: self.page_w, h: self.page_h, mx: self.margin_x, my: self.margin_y, ct: self.ct, cb: self.cb }
            }
        }
    }
    /// From one document page's shown top to the next's.
    fn pitch(&self) -> f64 {
        self.page_h - self.ct - self.cb + self.gap
    }
    /// Where page `i` starts showing.
    fn page_top(&self, i: usize) -> f64 {
        let p = self.page(i);
        p.top + p.ct
    }
    /// Where page `i`'s left edge sits: pages of other widths centred on the
    /// document's.
    fn left_of(&self, i: usize) -> f64 {
        let w = self.page(i).w;
        (self.left + (self.page_w - w) / 2.0).max(GAP as f64)
    }
    /// The page at content y (nearest).
    fn page_at(&self, y: f64, pages: usize) -> usize {
        let n = self.boxes.len();
        let half = self.gap / 2.0;
        if n > 0 && y < self.page_top(n) - half {
            return self.boxes.partition_point(|b| b.top + b.h - b.cb + half <= y).min(pages.saturating_sub(1));
        }
        let top = self.page_top(n);
        (n + ((y - top + half) / self.pitch()).floor().max(0.0) as usize).min(pages.saturating_sub(1))
    }
}

/// A rich-text editor showing pages.
pub struct RichTextView {
    pub editor: Rc<RefCell<Editor>>,
    pub scroll: Mutable<ScrollState>,
    /// Bumped by the view when it needs another render: an edit, or
    /// pagination still running in the background.
    pub rev: Mutable<u64>,
    pub rect: Rect,
    pub zoom: f32,
    key: u64,
    on_find: Option<Rc<dyn Fn()>>,
    /// Ctrl+D: the app's Font… bar.
    on_font: Option<Rc<dyn Fn()>>,
    /// Ctrl+K: the app's Hyperlink… bar.
    on_hyperlink: Option<Rc<dyn Fn()>>,
    /// Alt+= or clicking an equation: the app's Equation… bar.
    on_equation: Option<Rc<dyn Fn()>>,
    /// Clicking an external hyperlink in the document.
    on_link: Option<Rc<dyn Fn(String)>>,
    on_comment: Option<Rc<dyn Fn(CommentId)>>,
}

/// A comment balloon's width beside the page, and the room it needs.
pub const BALLOON_W: f32 = 200.0;
/// The review lane's width (officina.md §16.22).
pub const LANE_W: f32 = 280.0;
/// One edit's row in the review lane.
const LANE_ROW: f32 = 44.0;

/// Colours for authors' changes, in the order authors first edited.
const AUTHOR_COLORS: [u32; 8] = [0x2f6fdf, 0xc2410c, 0x15803d, 0x9333ea, 0x0e7490, 0xa16207, 0xbe185d, 0x4b5563];

/// The colour of `author`'s changes in `ed`'s document: the n-th author to
/// edit gets the n-th colour, so two people never share one (up to eight).
pub fn author_color(ed: &Editor, author: &str) -> Color {
    let mut seen: Vec<&str> = Vec::new();
    for (_, r) in ed.doc.revisions.iter() {
        if !seen.contains(&&*r.author) {
            seen.push(&r.author);
        }
    }
    let i = seen.iter().position(|a| *a == author).unwrap_or(seen.len());
    rgb(AUTHOR_COLORS[i % AUTHOR_COLORS.len()])
}

fn rev_author(ed: &Editor, rev: officina_text::model::RevId) -> String {
    ed.doc.revisions.get(rev).map_or_else(|| "?".to_string(), |r| r.author.to_string())
}

/// Whether text `block`, `start..end` lies in one of `e`'s ranges.
fn in_edit(e: &Edit, block: usize, start: u32, end: u32) -> bool {
    e.ranges.iter().any(|&(a, b)| (block, start) < b.max((b.0, b.1 + 1)) && (block, end) > a)
}

impl RichTextView {
    pub fn new(editor: Rc<RefCell<Editor>>, scroll: Mutable<ScrollState>, rev: Mutable<u64>, rect: Rect) -> Self {
        RichTextView { editor, scroll, rev, rect, zoom: 1.0, key: 0x7274_6578, on_find: None, on_font: None, on_hyperlink: None, on_equation: None, on_link: None, on_comment: None }
    }
    pub fn zoom(mut self, z: f32) -> Self {
        self.zoom = z.clamp(0.25, 5.0);
        self
    }
    pub fn key(mut self, k: u64) -> Self {
        self.key = k;
        self
    }
    /// Called on Ctrl+F (and Ctrl+H) in the text.
    pub fn on_font(mut self, f: impl Fn() + 'static) -> Self {
        self.on_font = Some(Rc::new(f));
        self
    }

    /// Called on Ctrl+K in the text.
    pub fn on_hyperlink(mut self, f: impl Fn() + 'static) -> Self {
        self.on_hyperlink = Some(Rc::new(f));
        self
    }

    /// Called on Alt+= or clicking an equation in the document.
    pub fn on_equation(mut self, f: impl Fn() + 'static) -> Self {
        self.on_equation = Some(Rc::new(f));
        self
    }

    /// Called when an external hyperlink in the document is clicked.
    pub fn on_link(mut self, f: impl Fn(String) + 'static) -> Self {
        self.on_link = Some(Rc::new(f));
        self
    }

    pub fn on_find(mut self, f: impl Fn() + 'static) -> Self {
        self.on_find = Some(Rc::new(f));
        self
    }

    /// Called when a comment's balloon is clicked (the caret has moved to
    /// the comment's text).
    pub fn on_comment(mut self, f: impl Fn(CommentId) + 'static) -> Self {
        self.on_comment = Some(Rc::new(f));
        self
    }

    /// Pages laid out so far, and an estimate of the whole count while
    /// pagination is behind (from the characters it has reached).
    fn page_count(ed: &Editor) -> (usize, usize) {
        let n = ed.pages.pages().len().max(1);
        if ed.pages.done() {
            return (n, n);
        }
        let reached = ed.pages.pages().last().map_or(0, |p| ed.doc.blocks.char_of_block(p.start.block)).max(1);
        let total = ed.doc.blocks.counts().chars.max(1);
        (n, ((n as f64 * total as f64 / reached as f64).ceil() as usize).max(n))
    }

    /// The page read mode shows (the one in the middle of the view).
    pub fn shown_page(&self) -> usize {
        let e = self.editor.borrow();
        let g = Geom::of(&e, self.rect, self.zoom);
        g.page_at(self.scroll.get().physics.y + self.rect.h() as f64 / 2.0, e.pages.pages().len().max(1))
    }

    /// Where a ruler over the caret's page puts its marks: the view x of
    /// the page's start margin, view units per twip, and the width between
    /// the margins (twips).
    pub fn ruler(&self) -> (f32, f32, i32) {
        let mut e = self.editor.borrow_mut();
        let g = Geom::of(&e, self.rect, self.zoom);
        let c = e.caret;
        let pg = e.spot(c).page;
        let b = g.page(pg);
        let s = e.pages.pages().get(pg).map_or(e.doc.page, |p| p.setup);
        let per = twips(1440) as f64 * g.k / 1440.0;
        (self.rect.x() + (g.left_of(pg) + b.mx) as f32, per as f32, (s.width - s.margin_start - s.margin_end).max(0))
    }

    /// Scrolls so the editor's caret shows (after a command moved it: find,
    /// go to); in read mode, to the top of the caret's page.
    pub fn reveal_caret(&self) {
        let mut e = self.editor.borrow_mut();
        let g = Geom::of(&e, self.rect, self.zoom);
        let mut st = self.scroll.get();
        if e.reading {
            let c = e.caret;
            let pg = e.spot(c).page;
            show_page(&g, &mut st, pg);
        } else {
            reveal(&mut e, &g, &mut st);
        }
        if st != self.scroll.get() {
            self.scroll.set(st);
        }
    }

    pub fn emit(&self, ctx: &mut Ctx) -> NodeId {
        let t = ctx.theme;
        let faces = Faces::shared().ok();
        let mut ed = self.editor.borrow_mut();
        if !ed.pages.done() && !ed.paginate(FRAME_BUDGET) {
            // Another frame for the rest.
            self.rev.set(self.rev.get().wrapping_add(1));
        }
        let g = Geom::of(&ed, self.rect, self.zoom);
        let (known, est) = Self::page_count(&ed);
        let ext_h = g.page_top(est);
        let ext_w = (g.max_w + 2.0 * GAP as f64).max(self.rect.w() as f64);
        let mut st = self.scroll.get();
        if st.extent != Some([ext_w, ext_h]) || !st.fixed_zoom {
            st.extent = Some([ext_w, ext_h]);
            st.fixed_zoom = true;
            st.physics.set_max(ext_h - self.rect.h() as f64);
            st.physics_x.set_max(ext_w - self.rect.w() as f64);
            self.scroll.set(st);
        }
        let (x, y) = (st.physics_x.y, st.physics.y);
        let by = (y / REBASE).floor() * REBASE;
        let r = self.rect;
        let at = |cx: f64, cy: f64| (q(r.x() as f64 + cx - x), q(r.y() as f64 + cy - by));

        ctx.key(self.key);
        let body = ctx.push(Node::Scroll { rect: r, offset: (y - by) as f32, zoom: 1.0, stretch: 1.0, backdrop: Some(t.bg_surface()), content_h: 0.0, offset_x: 0.0, content_w: 0.0 });
        {
            ctx.key(1);
            let local = Rect::new(r.x(), r.y(), r.w(), ((ext_h - by).clamp(0.0, 3.0 * REBASE)) as f32);
            let content = ctx.push(Node::vstack(local, 0.0));
            ctx.set_flex(content, FlexStyle { free: true, ..FlexStyle::default() });
            let first = g.page_at(y, known).saturating_sub(1);
            let last = (g.page_at(y + r.h() as f64, known) + 1).min(known - 1);
            let paper = Color::rgba(1.0, 1.0, 1.0, 1.0);
            let picked = if ed.review { ed.review_edit() } else { None };
            for i in first..=last {
                let pb = g.page(i);
                let (px, py) = at(g.left_of(i), pb.top);
                ctx.key(2 + i as u64);
                // In continuous view only the part between the margins shows.
                let (grp_ox, grp_oy) = if pb.ct > 0.0 || pb.cb > 0.0 {
                    (px - 1.0, py + pb.ct as f32)
                } else {
                    (px, py)
                };
                let grp = if pb.ct > 0.0 || pb.cb > 0.0 {
                    ctx.push(Node::layer(Rect::new(grp_ox, grp_oy, pb.w as f32 + 2.0, (pb.h - pb.ct - pb.cb) as f32), 1.0, true))
                } else {
                    ctx.push(Node::vstack(Rect::new(grp_ox, grp_oy, pb.w as f32, pb.h as f32), 0.0))
                };
                ctx.set_flex(grp, FlexStyle { free: true, ..FlexStyle::default() });
                ctx.add(Node::Rect { rect: Rect::new(px - 1.0, py - 1.0, pb.w as f32 + 2.0, pb.h as f32 + 2.0), fill: t.border_default(), radius: 0.0 });
                ctx.add(Node::Rect { rect: Rect::new(px, py, pb.w as f32, pb.h as f32), fill: paper, radius: 0.0 });
                let numbering = ed.numbering();
                let pages_text = if ed.pages.done() { known.to_string() } else { format!("{est}") };
                let col_w = ed.pages.width();
                let white_paper = ed.doc.settings.page_color.is_none_or(|c| (c & 0x00FF_FFFF) == 0x00FF_FFFF);
                // The selection, on the paper and under the text.
                let (a, b) = ed.selection();
                if a != b {
                    let sel = t.selection_bg();
                    for (_, rx, ry, rw, rh) in selection_rects(&mut ed, a, b, i, i) {
                        let (sx, sy) = at(g.left_of(i) + pb.mx + rx as f64 * g.k, pb.top + pb.my + ry as f64 * g.k);
                        ctx.add(Node::Rect { rect: Rect::new(sx, sy, (rw as f64 * g.k) as f32, (rh as f64 * g.k) as f32), fill: sel, radius: 0.0 });
                    }
                }
                let items = {
                    let e = &mut *ed;
                    let fonts = e.fonts_rc();
                    paint_page(&e.doc, e.pages.pages(), i, col_w, &mut e.cache, &*fonts, &numbering, &pages_text)
                };
                let (ox, oy) = (px as f64, py as f64);
                let mut balloons: Vec<(CommentId, f64)> = Vec::new();
                let mut bars: Vec<(i64, String)> = Vec::new();
                let mut labels: Vec<(f64, f64, String)> = Vec::new();
                let mut skip_next_veil = false;
                for (item_idx, it) in items.iter().enumerate() {
                    if skip_next_veil {
                        skip_next_veil = false;
                        continue;
                    }
                    match it {
                        &Item::Rect { x, y, w, h, color } => {
                            ctx.add(Node::Rect { rect: Rect::new(q(ox + x as f64 * g.k), q(oy + y as f64 * g.k), (w as f64 * g.k).max(1.0) as f32, (h as f64 * g.k).max(1.0) as f32), fill: rgb(color), radius: 0.0 });
                        }
                        &Item::Veil { x, y, w, h, color, alpha } => {
                            ctx.add(Node::Rect { rect: Rect::new(q(ox + x as f64 * g.k), q(oy + y as f64 * g.k), (w as f64 * g.k).max(1.0) as f32, (h as f64 * g.k).max(1.0) as f32), fill: rgb(color).with_alpha(alpha as f32 / 255.0), radius: 0.0 });
                        }
                        Item::Glyphs(r) => {
                            if let Some(face) = faces.and_then(|fs| fs.get(r.face as usize)) {
                                let run: Vec<PGlyph> = r.glyphs.iter().map(|gl| PGlyph { id: gl.id, dx: (gl.x as f64 * g.k) as f32, dy: (gl.dy as f64 * g.k) as f32 }).collect();
                                ctx.add(Node::Glyphs { origin: Point::new(q(ox + r.x as f64 * g.k), q(oy + r.y as f64 * g.k)), face: face.clone(), size: (r.size as f64 * g.k) as f32, color: rgb(r.color), glyphs: Arc::from(run), turn: r.turn.map(|t| t.map(|v| v as f32)) });
                            }
                        }
                        &Item::Image { image, x, y, w, h } => {
                            let (wf, hf) = (w as f64 * g.k, h as f64 * g.k);
                            let sx = ox + x as f64 * g.k;
                            let sy = oy + y as f64 * g.k;
                            // Washed-out picture watermark on white paper: fold the white
                            // veil directly into native `Node::ImageXf::opacity` to avoid
                            // double-overdraw whenever wire bounds pass 1×/2× validation.
                            let washout_alpha = if white_paper {
                                match items.get(item_idx + 1) {
                                    Some(&Item::Veil { x: vx, y: vy, w: vw, h: vh, color: 0x00FF_FFFF, alpha })
                                        if vx == x && vy == y && vw == w && vh == h =>
                                    {
                                        Some(alpha)
                                    }
                                    _ => None,
                                }
                            } else {
                                None
                            };
                            if let Some(alpha) = washout_alpha {
                                let opacity = ((255.0 - f32::from(alpha)) / 255.0).clamp(0.0, 1.0);
                                let m = [1.0, 0.0, 0.0, 1.0, sx, sy];
                                let plan = plan_image_xf_emit(
                                    &m,
                                    wf,
                                    hf,
                                    TextureXfParams::FULL_UV,
                                    opacity,
                                    (grp_ox, grp_oy),
                                    f64::from(self.zoom),
                                );
                                match plan {
                                    ImageXfEmitPlan::Skip => {
                                        skip_next_veil = true;
                                    }
                                    ImageXfEmitPlan::TextureXf {
                                        transform,
                                        w: w_out,
                                        h: h_out,
                                        uv_rect,
                                        opacity: op,
                                        bounds_rect,
                                        w_screen,
                                        h_screen,
                                    } => {
                                        skip_next_veil = true;
                                        match ed.doc.images.get(image).and_then(|d| crate::pictures::picture(d, w_screen * 2.0, h_screen * 2.0)) {
                                            Some(img) => {
                                                ctx.add(Node::ImageXf {
                                                    image: img,
                                                    transform,
                                                    w: w_out,
                                                    h: h_out,
                                                    uv_rect,
                                                    opacity: op,
                                                    clip: None,
                                                });
                                            }
                                            None => {
                                                ctx.add(Node::Rect {
                                                    rect: bounds_rect,
                                                    fill: Color::rgba(0.85, 0.86, 0.88, op),
                                                    radius: 0.0,
                                                });
                                            }
                                        }
                                    }
                                    ImageXfEmitPlan::Plain { rect, w_screen, h_screen }
                                    | ImageXfEmitPlan::FallbackPlain { rect, w_screen, h_screen, .. } => {
                                        // Leave the following `Item::Veil` in place when falling back to plain `Node::Image`.
                                        match ed.doc.images.get(image).and_then(|d| crate::pictures::picture(d, w_screen * 2.0, h_screen * 2.0)) {
                                            Some(img) => {
                                                ctx.add(Node::Image { rect, image: img });
                                            }
                                            None => {
                                                ctx.add(Node::Rect { rect, fill: Color::rgba(0.85, 0.86, 0.88, 1.0), radius: 0.0 });
                                            }
                                        }
                                    }
                                }
                            } else {
                                let rect = Rect::new(q(sx), q(sy), wf as f32, hf as f32);
                                // A placeholder until it decodes.
                                match ed.doc.images.get(image).and_then(|d| crate::pictures::picture(d, wf * 2.0, hf * 2.0)) {
                                    Some(image) => {
                                        ctx.add(Node::Image { rect, image });
                                    }
                                    None => {
                                        ctx.add(Node::Rect { rect, fill: Color::rgba(0.85, 0.86, 0.88, 1.0), radius: 0.0 });
                                    }
                                }
                            }
                        }
                        Item::ImageXf { source, transform, w, h, uv_rect, opacity } => {
                            let m = [
                                transform[0] * g.k,
                                transform[1] * g.k,
                                transform[2] * g.k,
                                transform[3] * g.k,
                                ox + transform[4] * g.k,
                                oy + transform[5] * g.k,
                            ];
                            emit_image_xf_item(
                                ctx,
                                &ed.doc.images,
                                source,
                                &m,
                                *w,
                                *h,
                                *uv_rect,
                                *opacity,
                                (grp_ox, grp_oy),
                                f64::from(self.zoom),
                            );
                        }
                        Item::Path { cmds, fill, line } => {
                            use officina_text::model::{Dash, PathCmd};
                            use pergola::shape::{Paint, PathData, Shape, Stroke};
                            let p = |x: i64, y: i64| ((ox + x as f64 * g.k) as f32, (oy + y as f64 * g.k) as f32);
                            let mut d = PathData::new();
                            for c in cmds {
                                d = match *c {
                                    PathCmd::Move(x, y) => {
                                        let (x, y) = p(x, y);
                                        d.move_to(x, y)
                                    }
                                    PathCmd::Line(x, y) => {
                                        let (x, y) = p(x, y);
                                        d.line_to(x, y)
                                    }
                                    PathCmd::Cubic(a, b, c, e, f, h) => {
                                        let ((a, b), (c, e), (f, h)) = (p(a, b), p(c, e), p(f, h));
                                        d.cubic_to(a, b, c, e, f, h)
                                    }
                                    PathCmd::Close => d.close(),
                                };
                            }
                            let mut sh = Shape::new(d);
                            if let Some(f) = *fill {
                                sh = sh.fill(Paint::Solid(rgb(f)));
                            }
                            if let Some((color, width, dash)) = *line {
                                let wd = ((width as f64 * g.k) as f32).max(0.75);
                                let mut st = Stroke::new(Paint::Solid(rgb(color)), wd);
                                st.dash = match dash {
                                    Dash::Solid => None,
                                    Dash::Dot => Some((vec![wd, wd], 0.0)),
                                    Dash::Dash => Some((vec![4.0 * wd, 3.0 * wd], 0.0)),
                                    Dash::DashDot => Some((vec![4.0 * wd, 3.0 * wd, wd, 3.0 * wd], 0.0)),
                                    Dash::LongDash => Some((vec![8.0 * wd, 3.0 * wd], 0.0)),
                                };
                                sh = sh.stroke(st);
                            }
                            for f in sh.fills() {
                                ctx.add(Node::Fill(Arc::new(f)));
                            }
                        }
                        Item::Shape { .. } => {}
                        Item::Mark { x, y, w, h, comments } => {
                            let (x, y, w, h) = (*x, *y, *w, *h);
                            let done = comments.iter().all(|&c| ed.doc.comments.get(c).is_none_or(|c| c.done));
                            let fill = if done { Color::rgba(0.55, 0.57, 0.6, 0.12) } else { Color::rgba(1.0, 0.78, 0.15, 0.32) };
                            ctx.add(Node::Rect { rect: Rect::new(q(ox + x as f64 * g.k), q(oy + y as f64 * g.k), (w as f64 * g.k).max(1.0) as f32, (h as f64 * g.k).max(1.0) as f32), fill, radius: 0.0 });
                            for &c in comments.iter() {
                                let root = ed.thread_root(c);
                                if !balloons.iter().any(|b: &(CommentId, f64)| b.0 == root) {
                                    balloons.push((root, oy + y as f64 * g.k));
                                }
                            }
                        }
                        &Item::Change { x, y, w, h, block, start, end, rev } => {
                            // The page reads clean: a bar in the left margin
                            // says a line has changes, in its author's colour.
                            let author = rev_author(&ed, rev);
                            let col = author_color(&ed, &author);
                            // Two people on one line: two bars side by side.
                            if !bars.iter().any(|b| b.0 == y && b.1 == author) {
                                let n = bars.iter().filter(|b| b.0 == y).count() as f64;
                                bars.push((y, author.clone()));
                                ctx.add(Node::Rect { rect: Rect::new(q(ox + pb.mx * 0.5 - 1.5 - 5.0 * n), q(oy + y as f64 * g.k), 3.0, (h as f64 * g.k).max(2.0) as f32), fill: col, radius: 1.5 });
                            }
                            // In review, the picked edit is shown in place.
                            let Some(e) = picked.as_ref().filter(|e| in_edit(e, block, start, end)) else { continue };
                            let (rx, ry, rh) = (ox + x as f64 * g.k, oy + y as f64 * g.k, (h as f64 * g.k) as f32);
                            if w == 0 {
                                ctx.add(Node::Rect { rect: Rect::new(q(rx - 1.0), q(ry), 2.0, rh), fill: Color::from_srgb8(0xc0, 0x26, 0x26), radius: 0.0 });
                                let old = e.old.trim();
                                let other;
                                let old = if let EditKind::Conflict(_) = e.kind {
                                    // A conflict shows the other version where it waits.
                                    other = format!("or: {}", e.new.trim());
                                    other.as_str()
                                } else {
                                    old
                                };
                                let text = if e.kind == EditKind::Move {
                                    "moved from here".to_string()
                                } else if old.chars().count() > 60 {
                                    old.chars().take(59).chain(std::iter::once('…')).collect()
                                } else {
                                    old.to_string()
                                };
                                if !text.is_empty() && !labels.iter().any(|l| l.2 == text) {
                                    labels.push((rx, ry, text));
                                }
                            } else {
                                let fill = match e.kind {
                                    EditKind::Format => Color::rgba(0.2, 0.45, 0.95, 0.18),
                                    EditKind::Conflict(_) => Color::rgba(0.95, 0.6, 0.1, 0.25),
                                    _ => Color::rgba(0.1, 0.65, 0.3, 0.2),
                                };
                                ctx.add(Node::Rect { rect: Rect::new(q(rx), q(ry), (w as f64 * g.k).max(1.0) as f32, rh), fill, radius: 0.0 });
                            }
                        }
                        Item::Link { .. } => {}
                    }
                }
                if let Some((epos, _)) = ed.equation_at_caret() {
                    if let Some((_, x, y, w, h)) = ed.equation_box(epos.block, epos.at).filter(|bx| bx.0 == i) {
                        let accent = t.accent_fg();
                        let (fx, fy) = (ox + pb.mx + x as f64 * g.k, oy + pb.my + y as f64 * g.k);
                        let (fw, fh) = ((w as f64 * g.k).max(2.0) as f32, (h as f64 * g.k).max(2.0) as f32);
                        let (fx, fy) = (q(fx - 2.0), q(fy - 2.0));
                        for r in [Rect::new(fx, fy, fw + 4.0, 1.0), Rect::new(fx, fy + fh + 3.0, fw + 4.0, 1.0), Rect::new(fx, fy, 1.0, fh + 4.0), Rect::new(fx + fw + 3.0, fy, 1.0, fh + 4.0)] {
                            ctx.add(Node::Rect { rect: r, fill: accent, radius: 0.0 });
                        }
                    }
                }
                // The picked floating object: a frame round it, and where a
                // drag would put it.
                if let Some((b, at, o)) = ed.picture_at_caret() {
                    let drag = ed.dragging.filter(|d| d.block == b && d.at == at && d.page == i);
                    let accent = t.accent_fg();
                    let ghost = Color::rgba(0.2, 0.45, 0.95, 0.6);
                    let frame = |ctx: &mut Ctx, x: i64, y: i64, w: i64, h: i64, c: Color| {
                        let (fx, fy) = (ox + pb.mx + x as f64 * g.k, oy + pb.my + y as f64 * g.k);
                        let (fw, fh) = ((w as f64 * g.k).max(2.0) as f32, (h as f64 * g.k).max(2.0) as f32);
                        let (fx, fy) = (q(fx - 2.0), q(fy - 2.0));
                        for r in [Rect::new(fx, fy, fw + 4.0, 1.5), Rect::new(fx, fy + fh + 2.5, fw + 4.0, 1.5), Rect::new(fx, fy, 1.5, fh + 4.0), Rect::new(fx + fw + 2.5, fy, 1.5, fh + 4.0)] {
                            ctx.add(Node::Rect { rect: r, fill: c, radius: 0.0 });
                        }
                    };
                    if let Some(f) = ed.pages.pages().get(i).and_then(|pg| pg.floats.iter().find(|f| f.block == b && f.at == at)).cloned() {
                        frame(ctx, f.x, f.y, f.w, f.h, accent);
                        // The corner handle that sizes it.
                        let (hx, hy) = (ox + pb.mx + (f.x + f.w) as f64 * g.k, oy + pb.my + (f.y + f.h) as f64 * g.k);
                        ctx.add(Node::Rect { rect: Rect::new(q(hx - HANDLE as f64 + 2.0), q(hy - HANDLE as f64 + 2.0), HANDLE, HANDLE), fill: accent, radius: 2.0 });
                        if o.shape {
                            // The turn handle above its middle, on a stalk.
                            let (tx, ty) = (ox + pb.mx + (f.x + f.w / 2) as f64 * g.k, oy + pb.my + f.y as f64 * g.k);
                            ctx.add(Node::Rect { rect: Rect::new(q(tx - 0.75), q(ty - TURN_LIFT as f64), 1.5, TURN_LIFT - 2.0), fill: accent, radius: 0.0 });
                            ctx.add(Node::Rect { rect: Rect::new(q(tx - HANDLE as f64 / 2.0), q(ty - TURN_LIFT as f64 - HANDLE as f64 / 2.0), HANDLE, HANDLE), fill: accent, radius: HANDLE / 2.0 });
                            // Its yellow handles: what shapes its outline.
                            for (hx, hy) in ed.shape_handles(b, at, i) {
                                let (px, py) = (ox + pb.mx + hx as f64 * g.k, oy + pb.my + hy as f64 * g.k);
                                ctx.add(Node::Rect { rect: Rect::new(q(px - HANDLE as f64 / 2.0 - 1.0), q(py - HANDLE as f64 / 2.0 - 1.0), HANDLE + 2.0, HANDLE + 2.0), fill: Color::from_srgb8(0x5c, 0x47, 0x00), radius: HANDLE / 2.0 + 1.0 });
                                ctx.add(Node::Rect { rect: Rect::new(q(px - HANDLE as f64 / 2.0), q(py - HANDLE as f64 / 2.0), HANDLE, HANDLE), fill: Color::from_srgb8(0xf5, 0xc5, 0x18), radius: HANDLE / 2.0 });
                            }
                        }
                        if let Some(d) = drag {
                            match d.kind {
                                DragKind::Size => frame(ctx, f.x, f.y, f.w + d.dx, f.h + d.dy, ghost),
                                DragKind::Move => frame(ctx, f.x + d.dx, f.y + d.dy, f.w, f.h, ghost),
                                DragKind::Turn => {
                                    // Where the handle is pulled to.
                                    let (px, py) = (ox + pb.mx + (d.sx + d.dx) as f64 * g.k, oy + pb.my + (d.sy + d.dy) as f64 * g.k);
                                    ctx.add(Node::Rect { rect: Rect::new(q(px - HANDLE as f64 / 2.0), q(py - HANDLE as f64 / 2.0), HANDLE, HANDLE), fill: ghost, radius: HANDLE / 2.0 });
                                }
                                DragKind::Adjust(_) => {
                                    let (px, py) = (ox + pb.mx + (d.sx + d.dx) as f64 * g.k, oy + pb.my + (d.sy + d.dy) as f64 * g.k);
                                    ctx.add(Node::Rect { rect: Rect::new(q(px - HANDLE as f64 / 2.0), q(py - HANDLE as f64 / 2.0), HANDLE, HANDLE), fill: ghost, radius: HANDLE / 2.0 });
                                }
                                DragKind::Inline => {}
                            }
                        }
                    } else if let Some((_, x, y, w, h)) = ed.inline_box(b, at).filter(|bx| bx.0 == i) {
                        frame(ctx, x, y, w, h, accent);
                        // The corner handle that sizes it.
                        let (hx, hy) = (ox + pb.mx + (x + w) as f64 * g.k, oy + pb.my + (y + h) as f64 * g.k);
                        ctx.add(Node::Rect { rect: Rect::new(q(hx - HANDLE as f64 + 2.0), q(hy - HANDLE as f64 + 2.0), HANDLE, HANDLE), fill: accent, radius: 2.0 });
                        if o.shape {
                            for (hx, hy) in ed.shape_handles(b, at, i) {
                                let (px, py) = (ox + pb.mx + hx as f64 * g.k, oy + pb.my + hy as f64 * g.k);
                                ctx.add(Node::Rect { rect: Rect::new(q(px - HANDLE as f64 / 2.0 - 1.0), q(py - HANDLE as f64 / 2.0 - 1.0), HANDLE + 2.0, HANDLE + 2.0), fill: Color::from_srgb8(0x5c, 0x47, 0x00), radius: HANDLE / 2.0 + 1.0 });
                                ctx.add(Node::Rect { rect: Rect::new(q(px - HANDLE as f64 / 2.0), q(py - HANDLE as f64 / 2.0), HANDLE, HANDLE), fill: Color::from_srgb8(0xf5, 0xc5, 0x18), radius: HANDLE / 2.0 });
                            }
                        }
                        match drag.map(|d| (d.kind, d)) {
                            Some((DragKind::Size, d)) => frame(ctx, x, y, w + d.dx, h + d.dy, ghost),
                            Some((DragKind::Adjust(_), d)) => {
                                let (px, py) = (ox + pb.mx + (d.sx + d.dx) as f64 * g.k, oy + pb.my + (d.sy + d.dy) as f64 * g.k);
                                ctx.add(Node::Rect { rect: Rect::new(q(px - HANDLE as f64 / 2.0), q(py - HANDLE as f64 / 2.0), HANDLE, HANDLE), fill: ghost, radius: HANDLE / 2.0 });
                            }
                            _ => {}
                        }
                    }
                }
                // Where an object in line being dragged would go.
                if let Some(to) = ed.dragging.and_then(|d| d.drop) {
                    let s = ed.spot(to);
                    if s.page == i {
                        let (cx, cy) = (ox + pb.mx + s.x as f64 * g.k, oy + pb.my + s.y as f64 * g.k);
                        ctx.add(Node::Rect { rect: Rect::new(q(cx - 1.0), q(cy), 2.0, (s.h as f64 * g.k).max(4.0) as f32), fill: Color::rgba(0.2, 0.45, 0.95, 0.9), radius: 0.0 });
                    }
                }
                // What a deletion took away, struck through, over its place.
                // A conflict's other version, in amber, not struck.
                for (lx, ly, text) in labels {
                    let alt = text.starts_with("or: ");
                    let ink = if alt { Color::from_srgb8(0x8a, 0x4b, 0x08) } else { Color::from_srgb8(0x99, 0x1b, 0x1b) };
                    let style = pergola::TextStyle { family: pergola::theme::font::SANS.into(), size: pergola::theme::type_size::XS, weight: pergola::theme::Weight::Regular, color: ink };
                    let tw = Node::measure_text(&text, &style).w + 12.0;
                    let (bx, by) = (q(lx - 6.0), q(ly - 20.0));
                    let back = if alt { Color::rgba(1.0, 0.95, 0.85, 1.0) } else { Color::rgba(1.0, 0.93, 0.93, 1.0) };
                    ctx.add(Node::Rect { rect: Rect::new(bx, by, tw, 18.0), fill: back, radius: 4.0 });
                    ctx.add(Node::Text { rect: Rect::new(bx + 6.0, by + 1.0, tw - 8.0, 16.0), content: text, style });
                    if !alt {
                        ctx.add(Node::Rect { rect: Rect::new(bx + 6.0, by + 9.0, tw - 12.0, 1.0), fill: ink, radius: 0.0 });
                    }
                }
                // Comment balloons in the space right of the page, each at its
                // text's first line on this page, pushed down so none overlap.
                let room = r.w() as f64 - (g.left_of(i) + pb.w);
                if !ed.review && !balloons.is_empty() && room >= BALLOON_W as f64 + 16.0 {
                    let at_caret = ed.comment_at_caret();
                    let bx = px + pb.w as f32 + 8.0;
                    let mut next_y = f64::MIN;
                    let small = |c: Color, wt| pergola::TextStyle { family: pergola::theme::font::SANS.into(), size: pergola::theme::type_size::XS, weight: wt, color: c };
                    for (id, y) in std::mem::take(&mut balloons) {
                        let thread = ed.thread(id);
                        let Some(first) = ed.doc.comments.get(id).cloned() else { continue };
                        let y = y.max(next_y);
                        let lines: Vec<String> = first.text.lines().take(3).map(|l| l.to_string()).collect();
                        let h = 22.0 + 16.0 * lines.len().max(1) as f32 + if thread.len() > 1 { 16.0 } else { 0.0 };
                        let rect = Rect::new(bx, q(y), BALLOON_W, h);
                        let border = if at_caret == Some(id) { t.accent_fg() } else { t.border_default() };
                        ctx.add(Node::Rect { rect: Rect::new(bx - 1.0, q(y) - 1.0, BALLOON_W + 2.0, h + 2.0), fill: border, radius: 6.0 });
                        let bg = if first.done { Color::rgba(0.96, 0.96, 0.97, 1.0) } else { Color::rgba(1.0, 0.98, 0.9, 1.0) };
                        let node = ctx.add(Node::Rect { rect, fill: bg, radius: 5.0 });
                        let head = if first.done { format!("{} · resolved", first.author) } else { first.author.to_string() };
                        ctx.add(Node::Text { rect: Rect::new(bx + 8.0, q(y) + 5.0, BALLOON_W - 16.0, 16.0), content: head, style: small(t.text_secondary(), pergola::theme::Weight::Semibold) });
                        for (k, l) in lines.iter().enumerate() {
                            ctx.add(Node::Text { rect: Rect::new(bx + 8.0, q(y) + 22.0 + 16.0 * k as f32, BALLOON_W - 16.0, 16.0), content: l.clone(), style: small(t.text_primary(), pergola::theme::Weight::Regular) });
                        }
                        if thread.len() > 1 {
                            let n = thread.len() - 1;
                            ctx.add(Node::Text { rect: Rect::new(bx + 8.0, q(y) + h - 19.0, BALLOON_W - 16.0, 16.0), content: if n == 1 { "1 reply".into() } else { format!("{n} replies") }, style: small(t.text_secondary(), pergola::theme::Weight::Regular) });
                        }
                        let (edc, cb) = (self.editor.clone(), self.on_comment.clone());
                        ctx.on_click(node, move || {
                            let start = edc.borrow().doc.comment_ranges().into_iter().find(|r| r.0 == id).map(|r| r.1);
                            if let Some((b, at)) = start {
                                edc.borrow_mut().set_caret(Pos::new(b, at), false);
                            }
                            if let Some(f) = &cb {
                                f(id);
                            }
                        });
                        next_y = y + h as f64 + 6.0;
                    }
                }
                // Spelling: a red dotted line under each misspelled word, but
                // not the one being typed.
                // (Pages can be empty for a frame while pagination restarts at
                // the top, e.g. when fields near the start change.)
                if let (true, Some(page)) = (ed.checker.is_some(), ed.pages.pages().get(i).cloned()) {
                    let red = Color::from_srgb8(0xd0, 0x20, 0x20);
                    let caret = ed.caret;
                    for s in &page.slices {
                        let bad = ed.misspelled(s.block);
                        if bad.is_empty() {
                            continue;
                        }
                        let l = ed.layout(s.block);
                        let mut top = s.y;
                        for li in s.lines.clone() {
                            let line = &l.lines[li];
                            let natural = line.ascent + line.descent;
                            let base = top + line.skip + line.ascent + (line.height - line.skip - natural).max(0) / 2;
                            for &(a, b) in bad.iter() {
                                if b <= line.start || a >= line.end.max(line.start + 1) || (caret.block == s.block && caret.at == b) {
                                    continue;
                                }
                                let x0 = ed.x_in_line(s.block, &l, line, a.max(line.start));
                                let x1 = ed.x_in_line(s.block, &l, line, b.min(line.end));
                                let y = py as f64 + pb.my + (base + line.descent / 2) as f64 * g.k;
                                let (sx0, sx1) = (px as f64 + pb.mx + (s.x + x0) as f64 * g.k, px as f64 + pb.mx + (s.x + x1) as f64 * g.k);
                                let mut x = sx0;
                                while x < sx1 {
                                    ctx.add(Node::Rect { rect: Rect::new(q(x), q(y), 2.0f32.min((sx1 - x) as f32), 1.5), fill: red, radius: 0.0 });
                                    x += 3.5;
                                }
                            }
                            top += line.height;
                        }
                    }
                }
                ctx.pop();
            }
            // The overlay: selection and caret.
            ctx.key(u64::MAX);
            let over = ctx.push(Node::vstack(local, 0.0));
            ctx.set_flex(over, FlexStyle { free: true, ..FlexStyle::default() });
            let c = ed.caret;
            let s = ed.spot(c);
            if s.page >= first && s.page <= last && !ed.reading {
                let pb = g.page(s.page);
                let (px, py) = at(g.left_of(s.page) + pb.mx + s.x as f64 * g.k, pb.top + pb.my + s.y as f64 * g.k);
                ctx.add(Node::Rect { rect: Rect::new(px, py, 1.5, (s.h as f64 * g.k) as f32), fill: t.accent_fg(), radius: 0.0 });
            }
            ctx.pop();
            ctx.pop();
        }
        ctx.pop();
        if ed.review {
            self.lane(ctx, &mut ed);
        }
        drop(ed);
        ctx.focusable(body);

        let s = self.scroll.clone();
        ctx.on_scroll(body, move |inp: &ScrollInput| {
            let mut st = s.get();
            st.input(inp.kind, inp.t, inp.node);
            s.set(st);
        });
        let s = self.scroll.clone();
        ctx.on_frame(body, move |t, node| {
            let mut st = s.get();
            let more = st.frame(t, node);
            if st != s.get() {
                s.set(st);
            }
            more
        });
        {
            let (ed, sc, rev, find, font, hyperlink, equation) = (self.editor.clone(), self.scroll.clone(), self.rev.clone(), self.on_find.clone(), self.on_font.clone(), self.on_hyperlink.clone(), self.on_equation.clone());
            let g = g.clone();
            ctx.on_key(body, move |ev| {
                let Event::Key { kind, key, modifiers, chars } = ev else { return };
                if *kind == KeyEventKind::Up {
                    return;
                }
                let mut e = ed.borrow_mut();
                if e.reading {
                    // Keys turn pages; Escape leaves.
                    let mut st = sc.get();
                    if *key == Key::Escape {
                        // Back where the reading got to.
                        let n = e.pages.pages().len().max(1);
                        let pg = g.page_at(st.physics.y + g.rect.h() as f64 / 2.0, n);
                        if let Some(b) = e.pages.pages().get(pg).map(|p| p.start.block) {
                            e.set_caret(Pos::new(b, 0), false);
                        }
                        e.reading = false;
                    } else if !turn_page(&e, &g, &mut st, *key, modifiers.shift, chars) {
                        return;
                    }
                    if st != sc.get() {
                        sc.set(st);
                    }
                    rev.set(rev.get().wrapping_add(1));
                    return;
                }
                let page_h = ((g.rect.h() as f64 - 2.0 * GAP as f64) / g.k).max(1.0) as i64;
                let out = e.key(*key, *modifiers, chars, page_h);
                match out {
                    Outcome::Ignored => return,
                    Outcome::Find => {
                        drop(e);
                        if let Some(f) = &find {
                            f();
                        }
                        return;
                    }
                    Outcome::Font => {
                        drop(e);
                        if let Some(f) = &font {
                            f();
                        }
                        return;
                    }
                    Outcome::Hyperlink => {
                        drop(e);
                        if let Some(f) = &hyperlink {
                            f();
                        }
                        return;
                    }
                    Outcome::Equation => {
                        drop(e);
                        if let Some(f) = &equation {
                            f();
                        }
                        return;
                    }
                    Outcome::Copy(t) => {
                        let _ = pergola::clipboard::copy_text(&t, false);
                    }
                    Outcome::Paste => {
                        if let Ok(Some(t)) = pergola::clipboard::paste_text() {
                            e.insert(&t);
                        }
                    }
                    Outcome::Edited | Outcome::Moved => {}
                }
                let mut st = sc.get();
                reveal(&mut e, &g, &mut st);
                if st != sc.get() {
                    sc.set(st);
                }
                rev.set(rev.get().wrapping_add(1));
            });
        }
        {
            let (ed, sc, rev, on_link, on_equation) = (self.editor.clone(), self.scroll.clone(), self.rev.clone(), self.on_link.clone(), self.on_equation.clone());
            let g = g.clone();
            let start = std::cell::Cell::new((0usize, 0i64, 0i64));
            let press_pt = std::cell::Cell::new(Point::new(0.0, 0.0));
            ctx.on_drag(body, move |phase, p| {
                let st = sc.get();
                let mut e = ed.borrow_mut();
                let (pg, lx, ly) = local(&e, &g, st.physics.y, p);
                if e.reading {
                    // Nothing edits in read mode, but clicking TOC entries and links still follows them.
                    match phase {
                        DragPhase::Start => press_pt.set(p),
                        DragPhase::End => {
                            let sp = press_pt.get();
                            if (p.x - sp.x).abs() + (p.y - sp.y).abs() <= 4.0 {
                                let pos = e.hit(pg, lx, ly);
                                let follow = e
                                    .link_at_point(pg, lx, ly)
                                    .and_then(|u| e.follow_link(&u))
                                    .or_else(|| e.field_at_point(pg, lx, ly).and_then(|f| e.follow_field(f)))
                                    .or_else(|| e.follow_toc_at(pos.block).then(|| Follow::Toc(e.caret.block)))
                                    .or_else(|| e.follow_index_at(pos.block).then(|| Follow::Index(e.caret.block)));
                                match follow {
                                    Some(Follow::Toc(_)) | Some(Follow::Bookmark(_)) | Some(Follow::Xref(_)) | Some(Follow::Index(_)) | Some(Follow::Bibliography(_)) => {
                                        let c = e.caret;
                                        let target_pg = e.spot(c).page;
                                        let mut st = sc.get();
                                        show_page(&g, &mut st, target_pg);
                                        if st != sc.get() {
                                            sc.set(st);
                                        }
                                        rev.set(rev.get().wrapping_add(1));
                                    }
                                    Some(Follow::External(u)) => {
                                        drop(e);
                                        if let Some(f) = &on_link {
                                            f(u);
                                        }
                                    }
                                    None => {}
                                }
                            }
                        }
                        DragPhase::Move => {}
                    }
                    return;
                }
                // A press on a floating picture or shape picks it; a drag
                // moves it (one undo step when let go).
                match phase {
                    DragPhase::Start => {
                        press_pt.set(p);
                        let picked = e.picture_at_caret().map(|(b, at, _)| (b, at));
                        let grip = (HANDLE as f64 / g.k) as i64;
                        let lift = (TURN_LIFT as f64 / g.k) as i64;
                        // The picked shape's turn handle, above its middle.
                        let turn = picked.and_then(|(b, at)| e.pages.pages().get(pg).and_then(|p| p.floats.iter().find(|f| f.block == b && f.at == at && f.object.shape)).cloned()).filter(|f| (lx - (f.x + f.w / 2)).abs() <= grip && (ly - (f.y - lift)).abs() <= grip);
                        // The picked shape's yellow handles come first.
                        let adjust = picked.and_then(|(b, at)| e.shape_handles(b, at, pg).into_iter().enumerate().find(|&(_, (hx, hy))| (lx - hx).abs() <= grip && (ly - hy).abs() <= grip).map(|(n, h)| (b, at, n, h)));
                        let float = if turn.is_some() { turn.clone() } else { e.float_at(pg, lx, ly) };
                        if let Some((b, at, n, (hx, hy))) = adjust.filter(|a| a.2 <= u8::MAX as usize) {
                            // Measured from the handle itself, so it doesn't jump.
                            e.dragging = Some(ObjectDrag { block: b, at, page: pg, dx: 0, dy: 0, kind: DragKind::Adjust(n as u8), sx: hx, sy: hy, drop: None });
                            start.set((pg, lx, ly));
                        } else if let Some(f) = float {
                            // Its corner handle (shown when picked) sizes it.
                            let is_picked = picked == Some((f.block, f.at));
                            let kind = if turn.is_some() {
                                DragKind::Turn
                            } else if is_picked && lx >= f.x + f.w - grip && ly >= f.y + f.h - grip {
                                DragKind::Size
                            } else {
                                DragKind::Move
                            };
                            e.set_caret(Pos::new(f.block, f.at), false);
                            e.dragging = Some(ObjectDrag { block: f.block, at: f.at, page: pg, dx: 0, dy: 0, kind, sx: lx, sy: ly, drop: None });
                            start.set((pg, lx, ly));
                        } else if let Some((b, at)) = picked.filter(|&(b, at)| e.inline_box(b, at).is_some_and(|(p, x, y, w, h)| p == pg && (lx - (x + w)).abs() <= grip && (ly - (y + h)).abs() <= grip)) {
                            // The picked object in line's corner sizes it.
                            e.dragging = Some(ObjectDrag { block: b, at, page: pg, dx: 0, dy: 0, kind: DragKind::Size, sx: lx, sy: ly, drop: None });
                            start.set((pg, lx, ly));
                        } else if let Some((b, at)) = e.inline_object_at(pg, lx, ly) {
                            // A picture or shape in line: picked, and a drag
                            // takes it elsewhere in the text.
                            e.set_caret(Pos::new(b, at), false);
                            e.dragging = Some(ObjectDrag { block: b, at, page: pg, dx: 0, dy: 0, kind: DragKind::Inline, sx: lx, sy: ly, drop: None });
                            start.set((pg, lx, ly));
                        } else {
                            e.dragging = None;
                            let pos = e.hit(pg, lx, ly);
                            e.set_caret(pos, false);
                        }
                    }
                    DragPhase::Move => {
                        if let Some(d) = e.dragging {
                            let (spg, sx, sy) = start.get();
                            // Across pages: the distance as if on its own.
                            let (mx, my) = if pg == spg { (lx, ly) } else { local_on(&g, st.physics.y, p, spg) };
                            let drop = if d.kind == DragKind::Inline { Some(e.hit(pg, lx, ly)) } else { None };
                            e.dragging = Some(ObjectDrag { dx: mx - sx, dy: my - sy, drop, ..d });
                        } else {
                            let pos = e.hit(pg, lx, ly);
                            e.set_caret(pos, true);
                        }
                    }
                    DragPhase::End => {
                        // Format Painter: the selection just made takes the look.
                        if e.dragging.is_none() && e.painter.is_some() && e.paint_format(false) {
                            return rev.set(rev.get().wrapping_add(1));
                        }
                        if e.dragging.is_none() && !e.has_selection() {
                            let sp = press_pt.get();
                            if (p.x - sp.x).abs() + (p.y - sp.y).abs() <= 4.0 {
                                let pos = e.caret;
                                let follow = e
                                    .link_at_point(pg, lx, ly)
                                    .and_then(|u| e.follow_link(&u))
                                    .or_else(|| e.field_at_point(pg, lx, ly).and_then(|f| e.follow_field(f)))
                                    .or_else(|| e.follow_toc_at(pos.block).then(|| Follow::Toc(e.caret.block)))
                                    .or_else(|| e.follow_index_at(pos.block).then(|| Follow::Index(e.caret.block)));
                                match follow {
                                    Some(Follow::Toc(_)) | Some(Follow::Bookmark(_)) | Some(Follow::Xref(_)) | Some(Follow::Index(_)) | Some(Follow::Bibliography(_)) => {
                                        let mut st = sc.get();
                                        reveal(&mut e, &g, &mut st);
                                        if st != sc.get() {
                                            sc.set(st);
                                        }
                                        return rev.set(rev.get().wrapping_add(1));
                                    }
                                    Some(Follow::External(u)) => {
                                        drop(e);
                                        if let Some(f) = &on_link {
                                            f(u);
                                        }
                                        return rev.set(rev.get().wrapping_add(1));
                                    }
                                    None => {
                                        if let Some((epos, _)) = e.equation_at_point(pg, lx, ly) {
                                            e.set_caret(epos, false);
                                            drop(e);
                                            if let Some(f) = &on_equation {
                                                f();
                                            }
                                            return rev.set(rev.get().wrapping_add(1));
                                        }
                                    }
                                }
                            }
                        }
                        let Some(d) = e.dragging.take() else { return };
                        // A press that hardly moved only picks.
                        if d.dx.abs() + d.dy.abs() > officina_text::LU * 2 {
                            match d.kind {
                                DragKind::Size => {
                                    e.resize_by_drag(d.block, d.at, d.page, d.dx, d.dy);
                                }
                                DragKind::Move => {
                                    e.move_float(d.block, d.at, d.page, d.dx, d.dy);
                                }
                                DragKind::Turn => {
                                    e.turn_by_drag(d.block, d.at, d.page, d.sx, d.sy, d.sx + d.dx, d.sy + d.dy);
                                }
                                DragKind::Adjust(n) => {
                                    e.adjust_by_drag(d.block, d.at, d.page, n as usize, d.sx + d.dx, d.sy + d.dy);
                                }
                                DragKind::Inline => {
                                    if let Some(to) = d.drop {
                                        e.move_inline(d.block, d.at, to);
                                    }
                                    return rev.set(rev.get().wrapping_add(1));
                                }
                            }
                            e.set_caret(Pos::new(d.block, d.at), false);
                        }
                    }
                }
                rev.set(rev.get().wrapping_add(1));
            });
        }
        body
    }
}

impl RichTextView {
    /// The review lane at the right: the document's edits in order, each in
    /// a sentence, the picked one marked; a click picks one.
    fn lane(&self, ctx: &mut Ctx, ed: &mut Editor) {
        let t = ctx.theme;
        let r = self.rect;
        let edits = ed.edits();
        let picked = ed.review_at;
        let lx = r.x() + r.w() - LANE_W;
        ctx.add(Node::Rect { rect: Rect::new(lx - 1.0, r.y(), 1.0, r.h()), fill: t.border_default(), radius: 0.0 });
        ctx.add(Node::Rect { rect: Rect::new(lx, r.y(), LANE_W, r.h()), fill: t.bg_surface(), radius: 0.0 });
        let text = |c: Color, wt, size| pergola::TextStyle { family: pergola::theme::font::SANS.into(), size, weight: wt, color: c };
        let xs = pergola::theme::type_size::XS;
        let sm = pergola::theme::type_size::SM;
        let mut authors: Vec<String> = Vec::new();
        for e in edits.iter() {
            let a = rev_author(ed, e.rev);
            if !authors.contains(&a) {
                authors.push(a);
            }
        }
        let head = match (edits.len(), authors.len()) {
            (0, _) => "No changes".to_string(),
            (1, _) => "1 edit".to_string(),
            (n, 1) => format!("{n} edits"),
            (n, m) => format!("{n} edits by {m} people"),
        };
        ctx.add(Node::Text { rect: Rect::new(lx + 12.0, r.y() + 10.0, LANE_W - 24.0, 20.0), content: head, style: text(t.text_primary(), pergola::theme::Weight::Semibold, sm) });
        // Who changed what, one line per author.
        let mut y = r.y() + 34.0;
        for a in &authors {
            let n = edits.iter().filter(|e| rev_author(ed, e.rev) == *a).count();
            ctx.add(Node::Rect { rect: Rect::new(lx + 12.0, y + 5.0, 8.0, 8.0), fill: author_color(ed, a), radius: 4.0 });
            ctx.add(Node::Text { rect: Rect::new(lx + 26.0, y, LANE_W - 38.0, 18.0), content: format!("{a} · {n}"), style: text(t.text_secondary(), pergola::theme::Weight::Regular, xs) });
            y += 18.0;
        }
        y += 8.0;
        ctx.add(Node::Rect { rect: Rect::new(lx + 12.0, y, LANE_W - 24.0, 1.0), fill: t.border_default(), radius: 0.0 });
        y += 6.0;
        // The rows, scrolled so the picked one shows.
        let fit = (((r.y() + r.h() - y) / LANE_ROW).floor() as usize).max(1);
        let first = picked.saturating_sub(fit / 2).min(edits.len().saturating_sub(fit));
        for (i, e) in edits.iter().enumerate().skip(first).take(fit) {
            let a = rev_author(ed, e.rev);
            let row = Rect::new(lx + 6.0, y, LANE_W - 12.0, LANE_ROW - 4.0);
            let bg = if i == picked { t.selection_bg() } else { t.bg_surface() };
            let node = ctx.add(Node::Rect { rect: row, fill: bg, radius: 6.0 });
            ctx.add(Node::Rect { rect: Rect::new(lx + 10.0, y + 6.0, 3.0, LANE_ROW - 16.0), fill: author_color(ed, &a), radius: 1.5 });
            let kind = match e.kind {
                EditKind::Insert => "Insertion",
                EditKind::Delete => "Deletion",
                EditKind::Replace => "Replacement",
                EditKind::Move => "Move",
                EditKind::Break => "Paragraph",
                EditKind::Format => "Formatting",
                EditKind::Conflict(_) => "Conflict",
            };
            let meta = if e.minor { format!("{a} · {kind} · minor") } else { format!("{a} · {kind}") };
            ctx.add(Node::Text { rect: Rect::new(lx + 20.0, y + 3.0, LANE_W - 36.0, 16.0), content: meta, style: text(t.text_secondary(), pergola::theme::Weight::Regular, xs) });
            let summary: String = if e.summary.chars().count() > 38 { e.summary.chars().take(37).chain(std::iter::once('…')).collect() } else { e.summary.clone() };
            ctx.add(Node::Text { rect: Rect::new(lx + 20.0, y + 19.0, LANE_W - 36.0, 18.0), content: summary, style: text(t.text_primary(), pergola::theme::Weight::Regular, xs) });
            let (edc, rev, sc) = (self.editor.clone(), self.rev.clone(), self.scroll.clone());
            let (rect, zoom) = (self.rect, self.zoom);
            ctx.on_click(node, move || {
                let mut e = edc.borrow_mut();
                e.review_select(i);
                let g = Geom::of(&e, rect, zoom);
                let mut st = sc.get();
                reveal(&mut e, &g, &mut st);
                if st != sc.get() {
                    sc.set(st);
                }
                rev.set(rev.get().wrapping_add(1));
            });
            y += LANE_ROW;
        }
    }
}

impl View for RichTextView {
    fn render(&self, ctx: &mut Ctx) {
        self.emit(ctx);
    }
}

/// The side of a picked object's corner handle (px).
const HANDLE: f32 = 9.0;
/// How far above a picked shape its turn handle sits (px).
const TURN_LIFT: f32 = 22.0;

/// The page under window point `p` and the point in layout units from
/// that page's content box.
fn local(e: &Editor, g: &Geom, scroll_y: f64, p: Point) -> (usize, i64, i64) {
    let cy = scroll_y + (p.y - g.rect.y()) as f64;
    let pg = g.page_at(cy, e.pages.pages().len());
    let (lx, ly) = local_on(g, scroll_y, p, pg);
    (pg, lx, ly)
}

/// Window point `p` in layout units from page `pg`'s content box.
fn local_on(g: &Geom, scroll_y: f64, p: Point, pg: usize) -> (i64, i64) {
    let cy = scroll_y + (p.y - g.rect.y()) as f64;
    let pb = g.page(pg);
    let lx = ((p.x - g.rect.x()) as f64 - g.left_of(pg) - pb.mx) / g.k;
    let ly = (cy - pb.top - pb.my) / g.k;
    (lx as i64, ly as i64)
}

/// The text position under window point `p`.
#[allow(dead_code)]
fn hit(e: &mut Editor, g: &Geom, scroll_y: f64, p: Point) -> Pos {
    let (pg, lx, ly) = local(e, g, scroll_y, p);
    e.hit(pg, lx, ly)
}

/// Read mode's page turn for `key`: the next page (Page Down, Space,
/// Right, Down), the one before (Page Up, Shift+Space, Backspace, Left,
/// Up), the first or last (Home, End). False for any other key.
fn turn_page(e: &Editor, g: &Geom, st: &mut ScrollState, key: Key, shift: bool, chars: &str) -> bool {
    let n = e.pages.pages().len().max(1);
    let cur = g.page_at(st.physics.y + g.rect.h() as f64 / 2.0, n);
    let to = match key {
        Key::PageDown | Key::Right | Key::Down => cur + 1,
        Key::Char if chars == " " && !shift => cur + 1,
        Key::Char if chars == " " => cur.saturating_sub(1),
        Key::PageUp | Key::Left | Key::Up | Key::Backspace => cur.saturating_sub(1),
        Key::Home => 0,
        Key::End => n - 1,
        _ => return false,
    }
    .min(n - 1);
    show_page(g, st, to);
    true
}

/// Scrolls so page `i` fills the view from its top.
fn show_page(g: &Geom, st: &mut ScrollState, i: usize) {
    st.physics.stop();
    st.physics.set_position((g.page_top(i) - g.gap).max(0.0));
}

/// Scrolls so the caret shows.
fn reveal(e: &mut Editor, g: &Geom, st: &mut ScrollState) {
    let c = e.caret;
    let s = e.spot(c);
    let pb = g.page(s.page);
    let top = pb.top + pb.my + s.y as f64 * g.k;
    let bottom = top + s.h as f64 * g.k;
    let h = g.rect.h() as f64;
    let margin = (s.h as f64 * g.k * 2.0).min(h / 4.0);
    if top - margin < st.physics.y {
        st.physics.stop();
        st.physics.set_position((top - margin).max(0.0));
    } else if bottom + margin > st.physics.y + h {
        st.physics.stop();
        st.physics.set_position(bottom + margin - h);
    }
}

/// Rects (page, x, y, w, h in layout units from the page's content box) that
/// cover a..b on pages first..=last.
fn selection_rects(e: &mut Editor, a: Pos, b: Pos, first: usize, last: usize) -> Vec<(usize, i64, i64, i64, i64)> {
    let mut out = Vec::new();
    for pg in first..=last {
        let Some(page) = e.pages.pages().get(pg).cloned() else { continue };
        for s in &page.slices {
            if s.block < a.block || s.block > b.block {
                continue;
            }
            let l = e.layout(s.block);
            let width = s.w;
            let mut y = s.y;
            for li in s.lines.clone() {
                let line = &l.lines[li];
                let (ls, le) = (Pos::new(s.block, line.start), Pos::new(s.block, line.end));
                let last_line = li + 1 == l.lines.len();
                let (from, to) = (a.max(ls), b.min(le));
                // A line is covered where the selection meets it; a paragraph's
                // last line also when the selection runs on past its mark.
                if !line.visual.is_empty() && (from < to || (last_line && from == le && b > le)) {
                    // Right-to-left text in the line: the selected stretches
                    // as drawn, and the paragraph mark at the line's end side.
                    let text = e.text(s.block).to_string();
                    for (x0, x1) in l.range_spans(li, from.at, to.at.max(from.at), &text) {
                        out.push((pg, s.x + x0, y + line.skip, x1 - x0, line.height - line.skip));
                    }
                    if b > le && last_line {
                        let (x0, x1) = if l.rtl { ((line.x - 320).max(0), line.x) } else { (line.x + line.width, (line.x + line.width + 320).min(width.max(line.x + line.width))) };
                        if x1 > x0 {
                            out.push((pg, s.x + x0, y + line.skip, x1 - x0, line.height - line.skip));
                        }
                    }
                } else if from < to || (last_line && from == le && b > le) {
                    let x0 = if from > ls { e.x_in_line(s.block, &l, line, from.at) } else { line.x };
                    let x1 = if b > le {
                        let end = e.x_in_line(s.block, &l, line, line.end);
                        // The paragraph mark: a little past the text.
                        if last_line { (end + 320).min(width.max(end)) } else { end }
                    } else {
                        e.x_in_line(s.block, &l, line, to.at)
                    };
                    if x1 > x0 {
                        out.push((pg, s.x + x0, y + line.skip, x1 - x0, line.height - line.skip));
                    }
                }
                y += line.height;
            }
        }
    }
    out
}

fn rgb(c: u32) -> Color {
    Color::from_srgb8((c >> 16) as u8, (c >> 8) as u8, c as u8)
}

/// A coordinate snapped to 1/64 unit (see `GridView`).
fn q(v: f64) -> f32 {
    ((v * 64.0).round() / 64.0) as f32
}

enum ImageXfEmitPlan {
    Skip,
    Plain {
        rect: Rect,
        w_screen: f64,
        h_screen: f64,
    },
    TextureXf {
        transform: [f32; 6],
        w: f32,
        h: f32,
        uv_rect: [f32; 4],
        opacity: f32,
        bounds_rect: Rect,
        w_screen: f64,
        h_screen: f64,
    },
    FallbackPlain {
        rect: Rect,
        w_screen: f64,
        h_screen: f64,
        opacity: f32,
    },
}

fn validate_texture_xf_at_scale(
    transform: [f32; 6],
    w: f32,
    h: f32,
    uv_rect: [f32; 4],
    opacity: f32,
    scale: f32,
) -> bool {
    if !scale.is_finite() || scale <= 0.0 {
        return false;
    }
    TextureXfParams {
        slot_id: 1,
        transform: [
            transform[0],
            transform[1],
            transform[2],
            transform[3],
            transform[4] * scale,
            transform[5] * scale,
        ],
        w: w * scale,
        h: h * scale,
        uv_rect,
        opacity,
        clip: None,
    }
    .validate()
    .is_ok()
}

fn plan_image_xf_emit(
    m: &[f64; 6],
    w: f64,
    h: f64,
    uv_rect: [f32; 4],
    opacity: f32,
    grp_origin: (f32, f32),
    scale: f64,
) -> ImageXfEmitPlan {
    if !(w.is_finite()
        && h.is_finite()
        && w > 0.0
        && h > 0.0
        && m.iter().all(|v| v.is_finite())
        && uv_rect.iter().all(|v| v.is_finite())
        && opacity.is_finite()
        && grp_origin.0.is_finite()
        && grp_origin.1.is_finite())
    {
        return ImageXfEmitPlan::Skip;
    }

    let opacity = opacity.clamp(0.0, 1.0);
    if opacity <= 0.0 {
        return ImageXfEmitPlan::Skip;
    }

    let sx = m[0].hypot(m[1]);
    let sy = m[2].hypot(m[3]);
    let w_screen = w * sx;
    let h_screen = h * sy;
    if !(sx.is_finite()
        && sy.is_finite()
        && sx > 0.0
        && sy > 0.0
        && w_screen.is_finite()
        && h_screen.is_finite()
        && w_screen > 0.0
        && h_screen > 0.0)
    {
        return ImageXfEmitPlan::Skip;
    }

    let ux = m[0] / sx;
    let uy = m[1] / sx;
    let vx = m[2] / sy;
    let vy = m[3] / sy;
    let unit_det = ux * vy - uy * vx;
    if !unit_det.is_finite() || unit_det.abs() < f64::from(TextureXfParams::MIN_DET) {
        return ImageXfEmitPlan::Skip;
    }

    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (lx, ly) in [(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)] {
        let x = m[0] * lx + m[2] * ly + m[4];
        let y = m[1] * lx + m[3] * ly + m[5];
        if !x.is_finite() || !y.is_finite() {
            return ImageXfEmitPlan::Skip;
        }
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    let bounds_rect = Rect::new(
        q(min_x),
        q(min_y),
        (max_x - min_x) as f32,
        (max_y - min_y) as f32,
    );
    if !(bounds_rect.x().is_finite()
        && bounds_rect.y().is_finite()
        && bounds_rect.w().is_finite()
        && bounds_rect.h().is_finite()
        && bounds_rect.w() > 0.0
        && bounds_rect.h() > 0.0)
    {
        return ImageXfEmitPlan::Skip;
    }

    let u0 = uv_rect[0].clamp(0.0, 1.0);
    let v0 = uv_rect[1].clamp(0.0, 1.0);
    let u1 = uv_rect[2].clamp(u0, 1.0);
    let v1 = uv_rect[3].clamp(v0, 1.0);
    let uv = [u0, v0, u1, v1];

    let has_crop =
        uv[0] > 1e-5 || uv[1] > 1e-5 || uv[2] < 1.0 - 1e-5 || uv[3] < 1.0 - 1e-5;
    let is_axis_aligned_unflipped =
        uy.abs() <= 1e-6 && vx.abs() <= 1e-6 && ux > 0.0 && vy > 0.0;
    let is_opaque = opacity >= 1.0 - 1e-6;

    if is_axis_aligned_unflipped && !has_crop && is_opaque {
        return ImageXfEmitPlan::Plain {
            rect: bounds_rect,
            w_screen,
            h_screen,
        };
    }

    // Factor out excess scale if local quad exceeds 8,192 logical px so 1× and
    // 2× HiDPI wire coordinates stay well within `TextureXfParams::MAX_COORD` (32,768).
    let factor = (w_screen.max(h_screen) / 8_192.0).max(1.0);
    let transform = [
        (ux * factor) as f32,
        (uy * factor) as f32,
        (vx * factor) as f32,
        (vy * factor) as f32,
        q(m[4]),
        q(m[5]),
    ];
    let w_out = (w_screen / factor) as f32;
    let h_out = (h_screen / factor) as f32;
    // `Node::to_group` subtracts the page Stack's origin before sending on the wire.
    let wire_xf = [
        transform[0],
        transform[1],
        transform[2],
        transform[3],
        transform[4] - grp_origin.0,
        transform[5] - grp_origin.1,
    ];

    let eff_scale = if scale.is_finite() && scale > 0.0 {
        scale as f32
    } else {
        1.0
    };
    let valid_wire = transform.iter().all(|v| v.is_finite())
        && validate_texture_xf_at_scale(wire_xf, w_out, h_out, uv, opacity, 1.0)
        && validate_texture_xf_at_scale(wire_xf, w_out, h_out, uv, opacity, 2.0)
        && validate_texture_xf_at_scale(wire_xf, w_out, h_out, uv, opacity, eff_scale);

    if valid_wire {
        ImageXfEmitPlan::TextureXf {
            transform,
            w: w_out,
            h: h_out,
            uv_rect: uv,
            opacity,
            bounds_rect,
            w_screen,
            h_screen,
        }
    } else {
        ImageXfEmitPlan::FallbackPlain {
            rect: bounds_rect,
            w_screen,
            h_screen,
            opacity,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_image_xf_item(
    ctx: &mut Ctx,
    doc_images: &officina_text::model::Images,
    source: &ImageSource,
    m: &[f64; 6],
    w: f64,
    h: f64,
    uv_rect: [f32; 4],
    opacity: f32,
    grp_origin: (f32, f32),
    eff_scale: f64,
) {
    let decode_src = |w_screen: f64, h_screen: f64, uv: [f32; 4]| {
        let vw = f64::from(uv[2] - uv[0]).max(0.01);
        let vh = f64::from(uv[3] - uv[1]).max(0.01);
        let req_w = (w_screen * 2.0 / vw).min(4096.0);
        let req_h = (h_screen * 2.0 / vh).min(4096.0);
        match source {
            ImageSource::Doc(id) => doc_images
                .get(*id)
                .and_then(|d| crate::pictures::picture(d, req_w, req_h)),
            ImageSource::Inline(data) => crate::pictures::picture_inline(data, req_w, req_h),
        }
    };
    match plan_image_xf_emit(m, w, h, uv_rect, opacity, grp_origin, eff_scale) {
        ImageXfEmitPlan::Skip => {}
        ImageXfEmitPlan::Plain { rect, w_screen, h_screen } => {
            match decode_src(w_screen, h_screen, TextureXfParams::FULL_UV) {
                Some(image) => {
                    ctx.add(Node::Image { rect, image });
                }
                None => {
                    ctx.add(Node::Rect {
                        rect,
                        fill: Color::rgba(0.85, 0.86, 0.88, 1.0),
                        radius: 0.0,
                    });
                }
            }
        }
        ImageXfEmitPlan::TextureXf {
            transform,
            w: w_out,
            h: h_out,
            uv_rect: uv,
            opacity: op,
            bounds_rect,
            w_screen,
            h_screen,
        } => match decode_src(w_screen, h_screen, uv) {
            Some(image) => {
                ctx.add(Node::ImageXf {
                    image,
                    transform,
                    w: w_out,
                    h: h_out,
                    uv_rect: uv,
                    opacity: op,
                    clip: None,
                });
            }
            None => {
                ctx.add(Node::Rect {
                    rect: bounds_rect,
                    fill: Color::rgba(0.85, 0.86, 0.88, op),
                    radius: 0.0,
                });
            }
        },
        ImageXfEmitPlan::FallbackPlain {
            rect,
            w_screen,
            h_screen,
            opacity: op,
        } => match decode_src(w_screen, h_screen, uv_rect) {
            Some(image) => {
                ctx.add(Node::Image { rect, image });
            }
            None => {
                ctx.add(Node::Rect {
                    rect,
                    fill: Color::rgba(0.85, 0.86, 0.88, op),
                    radius: 0.0,
                });
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use officina_text::layout::FixedFonts;
    use officina_text::model::TextDoc;
    use pergola::app::App;
    use pergola::event::Modifiers;
    use pergola::node::NodeDelta;
    use std::sync::atomic::AtomicBool;

    struct Host {
        v: RichTextView,
    }
    impl View for Host {
        fn render(&self, ctx: &mut Ctx) {
            RichTextView { editor: self.v.editor.clone(), scroll: self.v.scroll.clone(), rev: self.v.rev.clone(), rect: self.v.rect, zoom: 1.0, key: 7, on_find: None, on_font: None, on_hyperlink: None, on_equation: None, on_link: None, on_comment: None }.emit(ctx);
        }
    }

    fn host(paras: usize) -> (App<Host>, Rc<RefCell<Editor>>, Mutable<ScrollState>) {
        let mut d = TextDoc::new();
        d.blocks.remove(0);
        for i in 0..paras {
            d.push_para(&format!("{i} {}", "lorem ipsum dolor sit amet ".repeat(8)), 0, vec![]);
        }
        let mut e = Editor::new(d, Rc::new(FixedFonts));
        while !e.paginate(Duration::from_secs(5)) {}
        let ed = Rc::new(RefCell::new(e));
        let dirty = Arc::new(AtomicBool::new(true));
        let scroll = Mutable::with_dirty(ScrollState::default(), dirty.clone());
        let rev = Mutable::with_dirty(0u64, dirty.clone());
        let v = RichTextView::new(ed.clone(), scroll.clone(), rev, Rect::new(0.0, 0.0, 900.0, 700.0));
        (App::new_with_flag(Host { v }, dirty), ed, scroll)
    }

    fn added(d: &[NodeDelta]) -> usize {
        d.iter().filter(|d| matches!(d, NodeDelta::Added { .. })).count()
    }

    #[test]
    fn pictures_decode_once_and_only_near_the_view() {
        use officina_text::model::ImageData;
        let (mut app, ed, scroll) = host(3000);
        {
            let mut e = ed.borrow_mut();
            // A picture on the first page and one far down.
            for b in [0usize, 2900] {
                e.set_caret(Pos::new(b, 0), false);
                e.insert_image(ImageData { bytes: crate::editor::tests::png(64, 32).into(), width: 64, height: 32 });
            }
            while !e.paginate(Duration::from_secs(5)) {}
        }
        let before = crate::pictures::decodes();
        let d = app.tick();
        let images = |d: &[NodeDelta]| d.iter().filter(|x| matches!(x, NodeDelta::Added { node: Node::Image { .. }, .. })).count();
        assert_eq!(images(&d), 1, "only the picture near the view");
        assert_eq!(crate::pictures::decodes() - before, 1, "the same bytes decode once");
        let mut st = scroll.get();
        st.physics.set_position(40.0);
        scroll.set(st);
        app.tick();
        assert_eq!(crate::pictures::decodes() - before, 1, "scrolling reuses the decode");
    }

    #[test]
    fn contents_inserted_at_the_top_repaginate_without_a_gap() {
        struct NoWords;
        impl crate::editor::Checker for NoWords {
            fn misspelled(&self, _: &str) -> Vec<(u32, u32)> {
                Vec::new()
            }
        }
        let (mut app, ed, _) = host(3000);
        {
            let mut e = ed.borrow_mut();
            let h1 = e.doc.styles.by_name("Heading 1").unwrap();
            for b in (0..3000).step_by(50) {
                e.doc.blocks.update(b, |x| x.as_para_mut().unwrap().style = h1);
            }
            let d = e.doc.clone();
            e.pages.reset(&d);
            while !e.paginate(Duration::from_secs(5)) {}
            e.checker = Some(Rc::new(NoWords));
            e.set_caret(Pos::new(0, 0), false);
            assert!(e.insert_toc());
        }
        // Frames while pagination and fields settle (the page list restarts
        // at the top): every frame draws.
        for _ in 0..200 {
            app.tick();
            if ed.borrow().pages.done() {
                break;
            }
        }
        assert!(ed.borrow().pages.done());
    }

    #[test]
    fn a_long_document_sends_only_pages_near_the_view() {
        let (mut app, ed, scroll) = host(16000);
        let pages = ed.borrow().pages.pages().len();
        assert!(pages >= 1000, "{pages} pages");
        let first = app.tick();
        let n0 = added(&first);
        assert!(n0 > 50 && n0 < 4000, "{n0} nodes");
        // Far down: about the same number of nodes, at small coordinates.
        let mut st = scroll.get();
        let g = Geom::of(&ed.borrow(), Rect::new(0.0, 0.0, 900.0, 700.0), 1.0);
        st.physics.set_position(g.page_top(pages - 10));
        scroll.set(st);
        let d = app.tick();
        assert!(added(&d) < 4000);
        for x in &d {
            if let NodeDelta::Added { node: Node::Glyphs { origin, .. }, .. } = x {
                assert!(origin.y.abs() < 3.0 * REBASE as f32 + 2000.0, "rebased: {}", origin.y);
            }
        }
    }

    /// Continuous view drops the margins and gaps; read mode fits a page,
    /// turns pages by key and edits nothing.
    #[test]
    fn continuous_and_read_views() {
        let (mut app, ed, scroll) = host(400);
        let r = Rect::new(0.0, 0.0, 900.0, 700.0);
        let n = ed.borrow().pages.pages().len();
        let paged = Geom::of(&ed.borrow(), r, 1.0);
        ed.borrow_mut().continuous = true;
        app.tick();
        let g = Geom::of(&ed.borrow(), r, 1.0);
        let body = paged.page_h - g.ct - g.cb;
        assert!(g.ct > 0.0 && g.cb > 0.0);
        for i in 0..n - 1 {
            let (a, b) = (g.page(i), g.page(i + 1));
            assert!((g.page_top(i + 1) - (a.top + a.h - a.cb + SEAM as f64)).abs() < 1e-6, "page {i} runs on");
            assert!((b.top + b.ct - g.page_top(i + 1)).abs() < 1e-6);
            assert_eq!(g.page_at(g.page_top(i) + body / 2.0, n), i);
        }
        assert!(g.page_top(n) < paged.page_top(n) * 0.85, "shorter: {} vs {}", g.page_top(n), paged.page_top(n));
        // A click on page 3's first line lands on page 3's text.
        let mut st = scroll.get();
        st.physics.set_position(g.page_top(3) - 20.0);
        scroll.set(st);
        app.tick();
        let first = ed.borrow().pages.pages()[3].start.block;
        let y = (g.page_top(3) + 4.0 - scroll.get().physics.y) as f32;
        let x = (g.left_of(3) + g.margin_x + 30.0) as f32;
        app.handle_event(Event::PointerDown { at: Point::new(x, y) });
        app.handle_event(Event::PointerUp { at: Point::new(x, y) });
        app.tick();
        assert_eq!(ed.borrow().caret.block, first);

        // Read mode: a whole page shows; keys turn pages and type nothing.
        {
            let mut e = ed.borrow_mut();
            e.continuous = false;
            e.reading = true;
        }
        let g = Geom::of(&ed.borrow(), r, 1.0);
        assert!(g.page_h <= 700.0 - 2.0 * GAP as f64 + 0.01 && g.page_h > 600.0, "fits: {}", g.page_h);
        let mut st = scroll.get();
        st.physics.set_position(0.0);
        scroll.set(st);
        app.tick();
        let key = |app: &mut App<Host>, k: Key, c: &str| {
            app.handle_event(Event::Key { kind: KeyEventKind::Down, key: k, modifiers: Modifiers::default(), chars: c.into() });
            app.tick();
        };
        let text = ed.borrow().doc.para(0).unwrap().text.clone();
        let shown = |s: &Mutable<ScrollState>| g.page_at(s.get().physics.y + 350.0, n);
        key(&mut app, Key::PageDown, "");
        assert_eq!(shown(&scroll), 1);
        key(&mut app, Key::Char, " ");
        assert_eq!(shown(&scroll), 2);
        key(&mut app, Key::Left, "");
        assert_eq!(shown(&scroll), 1);
        key(&mut app, Key::End, "");
        assert_eq!(shown(&scroll), n - 1);
        key(&mut app, Key::Char, "x");
        key(&mut app, Key::Backspace, "");
        assert_eq!(shown(&scroll), n - 2);
        assert_eq!(ed.borrow().doc.para(0).unwrap().text, text, "nothing typed");
        key(&mut app, Key::Escape, "");
        assert!(!ed.borrow().reading);
        let start = ed.borrow().pages.pages()[n - 2].start.block;
        assert_eq!(ed.borrow().caret.block, start, "the caret where the reading got to");
    }

    /// Pages of a section with a landscape page of its own sit at their own
    /// size, one under another, and clicks land on the page under them.
    #[test]
    fn pages_of_other_sizes_stack_and_take_clicks() {
        use officina_text::model::{PageSetup, Section};
        let (mut app, ed, scroll) = host(400);
        {
            let mut guard = ed.borrow_mut();
            let e = &mut *guard;
            let g = e.doc.page;
            let wide = PageSetup { width: g.height, height: g.width, ..g };
            e.doc.blocks.update(200, |b| b.as_para_mut().unwrap().props.section = Some(Section { page: Some(wide), ..Section::default() }));
            e.pages.reset(&e.doc);
            while !e.paginate(Duration::from_secs(5)) {}
        }
        app.tick();
        let g = Geom::of(&ed.borrow(), Rect::new(0.0, 0.0, 900.0, 700.0), 1.0);
        let n = ed.borrow().pages.pages().len();
        let k = ed.borrow().pages.page_of(200, 0);
        assert!(k > 0 && k + 1 < n, "the landscape section is in the middle");
        let (a, b) = (g.page(k - 1), g.page(k));
        assert!(b.w > a.w && b.h < a.h, "landscape: {a:?} then {b:?}");
        for i in 0..n {
            let p = g.page(i);
            assert_eq!(g.page_at(p.top + p.h / 2.0, n), i, "page {i}");
            if i + 1 < n {
                assert!((g.page(i + 1).top - (p.top + p.h + GAP as f64)).abs() < 1e-6);
            }
        }
        // Scrolled to it, a click on the landscape page's first line, 10
        // characters in.
        let mut st = scroll.get();
        st.physics.set_position(b.top - 20.0);
        scroll.set(st);
        app.tick();
        let x = (g.left_of(k) + b.mx + (10.0 * 352.0 + 100.0) * g.k) as f32;
        let y = (b.top + b.my + (0.5 * 11.0 * 64.0 * 1.15) * g.k - scroll.get().physics.y) as f32;
        app.handle_event(Event::PointerDown { at: Point::new(x, y) });
        app.handle_event(Event::PointerUp { at: Point::new(x, y) });
        app.tick();
        let c = ed.borrow().caret;
        assert_eq!((c.block, ed.borrow_mut().spot(c).page), (200, k), "{c:?}");
    }

    #[test]
    fn a_floating_shape_is_picked_by_a_click_and_moved_by_a_drag() {
        let (mut app, ed, _) = host(20);
        {
            let mut e = ed.borrow_mut();
            e.set_caret(Pos::new(2, 0), false);
            assert!(e.insert_shape("rect"));
            while !e.paginate(Duration::from_secs(5)) {}
            e.set_caret(Pos::new(0, 0), false);
        }
        app.tick();
        let g = Geom::of(&ed.borrow(), Rect::new(0.0, 0.0, 900.0, 700.0), 1.0);
        let f = ed.borrow().pages.pages()[0].floats[0].clone();
        let pb = g.page(0);
        let win = |x: i64, y: i64| Point::new((g.left_of(0) + pb.mx + x as f64 * g.k) as f32, (pb.top + pb.my + y as f64 * g.k) as f32);
        // A click in its middle picks it: the caret goes to its anchor.
        let mid = win(f.x + f.w / 2, f.y + f.h / 2);
        app.handle_event(Event::PointerDown { at: mid });
        app.handle_event(Event::PointerUp { at: mid });
        app.tick();
        assert_eq!(ed.borrow().shape_at_caret().map(|s| s.0), Some(0), "picked");
        // A drag 40 px left and 30 px down moves it that far.
        let to = Point::new(mid.x - 40.0, mid.y + 30.0);
        app.handle_event(Event::PointerDown { at: mid });
        app.handle_event(Event::PointerMove { at: Point::new(mid.x - 20.0, mid.y + 15.0) });
        app.handle_event(Event::PointerMove { at: to });
        app.tick();
        assert!(ed.borrow().dragging.is_some(), "dragging");
        app.handle_event(Event::PointerUp { at: to });
        app.tick();
        assert!(ed.borrow().dragging.is_none());
        {
            let mut e = ed.borrow_mut();
            while !e.paginate(Duration::from_secs(5)) {}
        }
        let moved = ed.borrow().pages.pages()[0].floats[0].clone();
        let (dx, dy) = ((moved.x - f.x) as f64 * g.k, (moved.y - f.y) as f64 * g.k);
        assert!((dx + 40.0).abs() <= 2.0 && (dy - 30.0).abs() <= 2.0, "moved by {dx}, {dy}");
        assert_eq!(ed.borrow().shape_at_caret().map(|s| s.0), Some(0), "still picked");
        // One undo puts it back.
        ed.borrow_mut().undo();
        {
            let mut e = ed.borrow_mut();
            while !e.paginate(Duration::from_secs(5)) {}
        }
        let back = ed.borrow().pages.pages()[0].floats[0].clone();
        assert_eq!((back.x, back.y), (f.x, f.y));
        // Picked again, its corner handle sizes it: 50 px wider, 20 px shorter.
        app.handle_event(Event::PointerDown { at: mid });
        app.handle_event(Event::PointerUp { at: mid });
        let corner = win(f.x + f.w - 4, f.y + f.h - 4);
        app.handle_event(Event::PointerDown { at: corner });
        app.handle_event(Event::PointerMove { at: Point::new(corner.x + 25.0, corner.y - 10.0) });
        app.handle_event(Event::PointerMove { at: Point::new(corner.x + 50.0, corner.y - 20.0) });
        app.handle_event(Event::PointerUp { at: Point::new(corner.x + 50.0, corner.y - 20.0) });
        {
            let mut e = ed.borrow_mut();
            while !e.paginate(Duration::from_secs(5)) {}
        }
        let sized = ed.borrow().pages.pages()[0].floats[0].clone();
        let (dw, dh) = ((sized.w - f.w) as f64 * g.k, (sized.h - f.h) as f64 * g.k);
        assert!((dw - 50.0).abs() <= 2.0 && (dh + 20.0).abs() <= 2.0, "sized by {dw}, {dh}");
        assert_eq!((sized.x, sized.y), (f.x, f.y), "the corner moves, not the shape");
        // Its turn handle, pulled from above its middle round to its right,
        // turns it a quarter (to the whole degree, snapped near 90).
        let (cx, cy) = (sized.x + sized.w / 2, sized.y + sized.h / 2);
        let handle = Point::new(win(cx, sized.y).x, win(cx, sized.y).y - TURN_LIFT);
        let right = Point::new(win(cx, cy).x + 60.0, win(cx, cy).y + 2.0);
        app.handle_event(Event::PointerDown { at: handle });
        app.handle_event(Event::PointerMove { at: Point::new(handle.x + 30.0, handle.y + 10.0) });
        app.handle_event(Event::PointerMove { at: right });
        app.tick();
        assert_eq!(ed.borrow().dragging.map(|d| d.kind), Some(DragKind::Turn));
        app.handle_event(Event::PointerUp { at: right });
        assert_eq!(ed.borrow().shape_at_caret().map(|s| s.2.rot), Some(90 * 60_000));
    }

    #[test]
    fn a_shape_in_line_takes_its_yellow_and_corner_handles() {
        let (mut app, ed, _) = host(20);
        let (b, at) = {
            let mut e = ed.borrow_mut();
            e.set_caret(Pos::new(2, 0), false);
            assert!(e.insert_shape("rightArrow"));
            assert!(e.set_wrap(None), "in line");
            while !e.paginate(Duration::from_secs(5)) {}
            let (b, at, o) = e.picture_at_caret().expect("picked");
            assert!(o.float.is_none() && o.shape);
            (b, at)
        };
        app.tick();
        let g = Geom::of(&ed.borrow(), Rect::new(0.0, 0.0, 900.0, 700.0), 1.0);
        let pb = g.page(0);
        let win = |x: i64, y: i64| Point::new((g.left_of(0) + pb.mx + x as f64 * g.k) as f32, (pb.top + pb.my + y as f64 * g.k) as f32);
        let hs = ed.borrow_mut().shape_handles(b, at, 0);
        assert_eq!(hs.len(), 2, "an arrow's body and head");
        let (_, bx, by, bw, bh) = ed.borrow_mut().inline_box(b, at).unwrap();
        assert!(hs.iter().all(|&(x, y)| x >= bx && x <= bx + bw && y >= by && y <= by + bh), "on the shape: {hs:?}");
        // The head's handle pulled 30 px left: a longer head, one undo step.
        let (hx, hy) = hs[1];
        let at_ = win(hx, hy);
        let to = Point::new(at_.x - 30.0, at_.y);
        app.handle_event(Event::PointerDown { at: at_ });
        app.handle_event(Event::PointerMove { at: Point::new(at_.x - 15.0, at_.y) });
        app.handle_event(Event::PointerMove { at: to });
        app.tick();
        assert_eq!(ed.borrow().dragging.map(|d| d.kind), Some(DragKind::Adjust(1)));
        app.handle_event(Event::PointerUp { at: to });
        app.tick();
        let (nx, _) = ed.borrow_mut().shape_handles(b, at, 0)[1];
        assert!(((hx - nx) as f64 * g.k - 30.0).abs() <= 2.0, "{hx} -> {nx}");
        ed.borrow_mut().undo();
        assert_eq!(ed.borrow_mut().shape_handles(b, at, 0)[1], (hx, hy));
        // Its corner handle sizes it.
        ed.borrow_mut().set_caret(Pos::new(b, at), false);
        app.tick();
        let w0 = ed.borrow().picture_at_caret().unwrap().2.width;
        let corner = win(bx + bw, by + bh);
        let to = Point::new(corner.x + 40.0, corner.y + 20.0);
        app.handle_event(Event::PointerDown { at: corner });
        app.handle_event(Event::PointerMove { at: Point::new(corner.x + 20.0, corner.y + 10.0) });
        app.handle_event(Event::PointerMove { at: to });
        app.tick();
        assert_eq!(ed.borrow().dragging.map(|d| d.kind), Some(DragKind::Size));
        app.handle_event(Event::PointerUp { at: to });
        app.tick();
        let o = ed.borrow().picture_at_caret().unwrap().2;
        assert!(o.width > w0 && o.float.is_none(), "{} -> {}", w0, o.width);
    }

    #[test]
    fn a_shapes_yellow_handle_changes_its_outline_even_when_turned() {
        let (mut app, ed, _) = host(20);
        {
            let mut e = ed.borrow_mut();
            e.set_caret(Pos::new(2, 0), false);
            assert!(e.insert_shape("rightArrow"));
            while !e.paginate(Duration::from_secs(5)) {}
        }
        app.tick();
        let g = Geom::of(&ed.borrow(), Rect::new(0.0, 0.0, 900.0, 700.0), 1.0);
        let f = ed.borrow().pages.pages()[0].floats[0].clone();
        let pb = g.page(0);
        let win = |x: i64, y: i64| Point::new((g.left_of(0) + pb.mx + x as f64 * g.k) as f32, (pb.top + pb.my + y as f64 * g.k) as f32);
        let hs = ed.borrow_mut().shape_handles(f.block, f.at, 0);
        assert_eq!(hs.len(), 2, "an arrow's body and head");
        // The head's handle, on the top edge, pulled 30 px left: a longer head.
        let (hx, hy) = hs[1];
        let at = win(hx, hy);
        let to = Point::new(at.x - 30.0, at.y + 5.0);
        app.handle_event(Event::PointerDown { at });
        app.handle_event(Event::PointerMove { at: Point::new(at.x - 15.0, at.y) });
        app.handle_event(Event::PointerMove { at: to });
        app.tick();
        assert_eq!(ed.borrow().dragging.map(|d| d.kind), Some(DragKind::Adjust(1)));
        app.handle_event(Event::PointerUp { at: to });
        {
            let mut e = ed.borrow_mut();
            while !e.paginate(Duration::from_secs(5)) {}
        }
        let (nx, ny) = ed.borrow_mut().shape_handles(f.block, f.at, 0)[1];
        assert!(((hx - nx) as f64 * g.k - 30.0).abs() <= 2.0 && ny == hy, "({hx}, {hy}) -> ({nx}, {ny})");
        let adj = match ed.borrow().shape_at_caret().map(|s| s.2.geom) {
            Some(officina_text::model::Geom::Preset { adj, .. }) => adj,
            g => panic!("{g:?}"),
        };
        assert!(adj.iter().any(|(n, v)| &**n == "adj2" && *v > 50_000), "{adj:?}");
        // One undo puts the outline back.
        ed.borrow_mut().undo();
        assert_eq!(ed.borrow_mut().shape_handles(f.block, f.at, 0)[1], (hx, hy));
        // Turned a quarter, the handle is drawn turned, and a drag to a
        // point is read back in the shape's own box.
        {
            let mut e = ed.borrow_mut();
            e.set_caret(Pos::new(f.block, f.at), false);
            assert!(e.set_shape("Turn", |s| s.rot = 90 * 60_000));
            while !e.paginate(Duration::from_secs(5)) {}
        }
        let (cx, cy) = (f.x + f.w / 2, f.y + f.h / 2);
        let (tx, ty) = ed.borrow_mut().shape_handles(f.block, f.at, 0)[1];
        // Turned clockwise: the top edge is now on the right, the head down.
        let (lx, ly) = (hx - cx, hy - cy);
        assert!((tx - (cx - ly)).abs() <= 1 && (ty - (cy + lx)).abs() <= 1, "({tx}, {ty})");
        let d = officina_text::LU * 10;
        assert!(ed.borrow_mut().adjust_by_drag(f.block, f.at, 0, 1, tx, ty - d));
        let (ux, uy) = ed.borrow_mut().shape_handles(f.block, f.at, 0)[1];
        assert!((ux - tx).abs() <= 2 && (uy - (ty - d)).abs() <= 2, "({ux}, {uy})");
    }

    #[test]
    fn a_picture_in_line_is_dragged_to_another_place_in_the_text() {
        use officina_text::model::{ImageData, OBJECT_CHAR};
        let (mut app, ed, _) = host(6);
        {
            let mut e = ed.borrow_mut();
            e.set_caret(Pos::new(0, 2), false);
            assert!(e.insert_image(ImageData { bytes: Arc::from(crate::editor::tests::png(64, 48)), width: 64, height: 48 }));
            while !e.paginate(Duration::from_secs(5)) {}
            e.set_caret(Pos::new(3, 0), false);
        }
        app.tick();
        let g = Geom::of(&ed.borrow(), Rect::new(0.0, 0.0, 900.0, 700.0), 1.0);
        let pb = g.page(0);
        let win = |x: i64, y: i64| Point::new((g.left_of(0) + pb.mx + x as f64 * g.k) as f32, (pb.top + pb.my + y as f64 * g.k) as f32);
        let (pg, x, y, w, h) = ed.borrow_mut().inline_box(0, 2).expect("drawn in line");
        assert_eq!(pg, 0);
        let mid = win(x + w / 2, y + h / 2);
        // A click picks it.
        app.handle_event(Event::PointerDown { at: mid });
        app.handle_event(Event::PointerUp { at: mid });
        assert_eq!(ed.borrow().picture_at_caret().map(|p| (p.0, p.1)), Some((0, 2)));
        // Dragged to the start of the fourth paragraph's first line.
        let s = ed.borrow_mut().spot(Pos::new(3, 0));
        let to = win(s.x + 8, s.y + s.h / 2);
        app.handle_event(Event::PointerDown { at: mid });
        app.handle_event(Event::PointerMove { at: Point::new(mid.x, mid.y + 20.0) });
        app.handle_event(Event::PointerMove { at: to });
        app.tick();
        assert_eq!(ed.borrow().dragging.map(|d| d.kind), Some(DragKind::Inline));
        app.handle_event(Event::PointerUp { at: to });
        let e = ed.borrow();
        assert!(!e.doc.para(0).unwrap().text.contains(OBJECT_CHAR), "gone from where it was");
        assert!(e.doc.para(3).unwrap().text.starts_with(OBJECT_CHAR), "{:?}", e.doc.para(3).unwrap().text);
        drop(e);
        ed.borrow_mut().undo();
        assert!(ed.borrow().doc.para(0).unwrap().text[2..].starts_with(OBJECT_CHAR), "one undo puts it back");
    }

    #[test]
    fn clicking_places_the_caret_and_typing_changes_one_page() {
        let (mut app, ed, _) = host(200);
        app.tick();
        let g = Geom::of(&ed.borrow(), Rect::new(0.0, 0.0, 900.0, 700.0), 1.0);
        // Click on the third line of the first page, 10 characters in.
        let x = (g.left + g.margin_x + (10.0 * 352.0 + 100.0) * g.k) as f32;
        let lh = 11.0 * 64.0 * 1.15;
        let y = (g.page_top(0) + g.margin_y + (2.5 * lh) * g.k) as f32;
        app.handle_event(Event::PointerDown { at: Point::new(x, y) });
        app.handle_event(Event::PointerUp { at: Point::new(x, y) });
        app.tick();
        let c = ed.borrow().caret;
        let s = ed.borrow_mut().spot(c);
        assert_eq!(s.page, 0);
        assert_eq!(s.x, 10 * 352, "{c:?}");
        // Type: the caret's page and the overlay change; no other page.
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Char, modifiers: Modifiers::default(), chars: "Z".into() });
        let d = app.tick();
        assert!(ed.borrow().doc.para(c.block).unwrap().text.contains('Z'));
        assert!(!d.is_empty());
        assert!(added(&d) < 200, "{} nodes added for one key", added(&d));
        // Arrow keys move only the overlay.
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Right, modifiers: Modifiers::default(), chars: String::new() });
        let d = app.tick();
        assert!(added(&d) <= 3, "{d:?}");
    }

    #[test]
    fn clicking_toc_entry_and_bookmark_link_jumps_caret_and_scroll() {
        let (mut app, ed, scroll) = host(220);
        {
            let mut e = ed.borrow_mut();
            let h1 = e.doc.styles.by_name("Heading 1").unwrap();
            let target_heading = 180;
            let target_bm = 150;
            e.doc.blocks.update(target_heading, |b| {
                let p = b.as_para_mut().unwrap();
                p.style = h1;
                p.text = "Distant Chapter".into();
                p.runs = vec![(0, 0)];
            });
            let d = e.doc.clone();
            e.pages.reset(&d);
            while !e.paginate(Duration::from_secs(5)) {}
            e.set_caret(Pos::new(target_bm, 5), false);
            assert!(e.insert_bookmark("far_mark"));
            e.set_caret(Pos::new(0, 0), false);
            assert!(e.insert_toc());
            // Insert an internal bookmark link right after the TOC on page 0.
            e.set_caret(Pos::new(1, 0), false);
            assert!(e.set_link("#far_mark", Some("JumpFar")));
            while !e.paginate(Duration::from_secs(5)) {}
        }
        app.tick();
        assert_eq!(scroll.get().physics.y, 0.0);

        let g = Geom::of(&ed.borrow(), Rect::new(0.0, 0.0, 900.0, 700.0), 1.0);
        let pb = g.page(0);
        let win = |x: i64, y: i64| Point::new((g.left_of(0) + pb.mx + x as f64 * g.k) as f32, (pb.top + pb.my + y as f64 * g.k) as f32);

        // 1. Click the TOC entry on block 0 -> jumps to Distant Chapter and scrolls down.
        let s = ed.borrow_mut().spot(Pos::new(0, 2));
        let toc_pt = win(s.x + 100, s.y + s.h / 2);
        app.handle_event(Event::PointerDown { at: toc_pt });
        app.handle_event(Event::PointerUp { at: toc_pt });
        app.tick();
        assert_eq!(ed.borrow().doc.para(ed.borrow().caret.block).unwrap().text, "Distant Chapter");
        assert!(scroll.get().physics.y > 500.0, "scrolled down to heading: {}", scroll.get().physics.y);

        // 2. Scroll back to top and click the internal #far_mark link on block 1.
        let mut st = scroll.get();
        st.physics.set_position(0.0);
        scroll.set(st);
        app.tick();
        let s = ed.borrow_mut().spot(Pos::new(1, 2));
        let link_pt = win(s.x + 100, s.y + s.h / 2);
        app.handle_event(Event::PointerDown { at: link_pt });
        app.handle_event(Event::PointerUp { at: link_pt });
        app.tick();
        assert_eq!(ed.borrow().caret, Pos::new(151, 5), "jumped to bookmark block (shifted +1 by TOC) and offset");
        assert!(scroll.get().physics.y > 400.0, "scrolled down to bookmark: {}", scroll.get().physics.y);

        // 3. Dragging across the link selects text without jumping.
        let mut st = scroll.get();
        st.physics.set_position(0.0);
        scroll.set(st);
        app.tick();
        let s0 = ed.borrow_mut().spot(Pos::new(1, 0));
        let s1 = ed.borrow_mut().spot(Pos::new(1, 7));
        app.handle_event(Event::PointerDown { at: win(s0.x, s0.y + s0.h / 2) });
        app.handle_event(Event::PointerMove { at: win(s1.x, s1.y + s1.h / 2) });
        app.handle_event(Event::PointerUp { at: win(s1.x, s1.y + s1.h / 2) });
        app.tick();
        assert!(ed.borrow().has_selection());
        assert_eq!(ed.borrow().caret.block, 1);
    }

    #[test]
    fn clicking_cross_reference_field_jumps_caret_and_scroll_while_margin_click_places_caret() {
        use officina_text::model::{Field, NoteKind};

        let (mut app, ed, scroll) = host(220);
        let (target_blk, fn_anchor) = {
            let mut e = ed.borrow_mut();
            let target_blk = 175;
            e.set_caret(Pos::new(target_blk, 0), false);
            e.toggle_list(officina_text::model::ListKind::Numbered);
            let target_id = e.doc.para(target_blk).unwrap().id;
            e.set_caret(Pos::new(190, 6), false);
            let fn_id = e.insert_note(NoteKind::Foot, "Distant note").unwrap();
            let fn_anchor = e.doc.anchor_of(fn_id).unwrap();

            // Put two cross-reference fields on block 0: NumRef and NoteRef.
            e.set_caret(Pos::new(0, 0), false);
            e.insert("Ref ");
            assert!(e.insert_field(Field::NumRef(target_id)));
            e.insert(" and ");
            assert!(e.insert_field(Field::NoteRef(fn_id)));
            while !e.paginate(Duration::from_secs(5)) {}
            (target_blk, fn_anchor)
        };
        app.tick();
        assert_eq!(scroll.get().physics.y, 0.0);

        let g = Geom::of(&ed.borrow(), Rect::new(0.0, 0.0, 900.0, 700.0), 1.0);
        let pb = g.page(0);
        let win = |x: i64, y: i64| Point::new((g.left_of(0) + pb.mx + x as f64 * g.k) as f32, (pb.top + pb.my + y as f64 * g.k) as f32);

        // 1. Click directly on the NumRef field at offset 4 of block 0 -> jumps to block 175 and scrolls.
        let s = ed.borrow_mut().spot(Pos::new(0, 4));
        let pt = win(s.x + 20, s.y + s.h / 2);
        app.handle_event(Event::PointerDown { at: pt });
        app.handle_event(Event::PointerUp { at: pt });
        app.tick();
        assert_eq!(ed.borrow().caret, Pos::new(target_blk, 0));
        assert!(scroll.get().physics.y > 400.0, "scrolled down to numbered item: {}", scroll.get().physics.y);

        // 2. Scroll back to top and click directly on the NoteRef field (offset 12 of block 0).
        let mut st = scroll.get();
        st.physics.set_position(0.0);
        scroll.set(st);
        app.tick();
        let note_ref_off = ed.borrow().doc.fields_in(ed.borrow().doc.para(0).unwrap())[1].0;
        let s = ed.borrow_mut().spot(Pos::new(0, note_ref_off));
        let pt = win(s.x + 20, s.y + s.h / 2);
        app.handle_event(Event::PointerDown { at: pt });
        app.handle_event(Event::PointerUp { at: pt });
        app.tick();
        assert_eq!(ed.borrow().caret, Pos::new(fn_anchor.0, fn_anchor.1));
        assert!(scroll.get().physics.y > 400.0, "scrolled down to footnote anchor: {}", scroll.get().physics.y);

        // 3. Scroll back to top and click in trailing whitespace on block 0 (past the fields, inside the page) -> stays on block 0.
        let mut st = scroll.get();
        st.physics.set_position(0.0);
        scroll.set(st);
        app.tick();
        let s_end = ed.borrow_mut().spot(Pos::new(0, 0));
        let trailing = win(s_end.x + 20_000, s_end.y + s_end.h / 2);
        app.handle_event(Event::PointerDown { at: trailing });
        app.handle_event(Event::PointerUp { at: trailing });
        app.tick();
        assert_eq!(ed.borrow().caret.block, 0, "whitespace click must not jump away");
    }

    #[test]
    fn clicking_index_entry_and_citation_jumps_caret_and_scrolls() {
        use officina_text::model::{BibSource, BibStyle, SourceKind};
        let (mut app, ed, scroll) = host(200);
        let (marked_blk, index_entry_blk, bib_blk) = {
            let mut e = ed.borrow_mut();
            let marked_blk = 160;
            e.set_caret(Pos::new(marked_blk, 5), false);
            assert!(e.mark_index_entry("Scheduling", None));
            let sid = e
                .add_source(BibSource {
                    tag: "Lam78".into(),
                    kind: SourceKind::Article,
                    author: "Lamport, Leslie".into(),
                    title: "Time, Clocks".into(),
                    year: "1978".into(),
                    publisher: "ACM".into(),
                    journal: "CACM".into(),
                    url: "".into(),
                })
                .unwrap();
            e.set_bib_style(BibStyle::Apa);
            // Insert index at top of document (block 0) so it's visible on page 0.
            e.set_caret(Pos::new(0, 0), false);
            assert!(e.insert_index());
            // Insert citation at block 2 (right after index: "S", "Scheduling\tpage").
            let after_idx = officina_text::fields::index_list_range(&e.doc, None).unwrap().1;
            e.set_caret(Pos::new(after_idx, 0), false);
            assert!(e.insert_citation(sid));
            // Insert bibliography at the very bottom of the document (distant page).
            let end_blk = e.doc.blocks.len() - 1;
            e.set_caret(Pos::new(end_blk, 0), false);
            assert!(e.insert_bibliography());
            while !e.paginate(Duration::from_secs(5)) {}
            let (idx_first, _) = officina_text::fields::index_list_range(&e.doc, None).unwrap();
            let (bib_first, _) = officina_text::fields::bib_range(&e.doc, None).unwrap();
            // Marked block shifted down by 2 (the 2 index paragraphs inserted at block 0).
            (marked_blk + 2, idx_first + 1, bib_first)
        };
        app.tick();
        assert_eq!(scroll.get().physics.y, 0.0);

        let g = Geom::of(&ed.borrow(), Rect::new(0.0, 0.0, 900.0, 700.0), 1.0);
        let pb = g.page(0);
        let win = |x: i64, y: i64| Point::new((g.left_of(0) + pb.mx + x as f64 * g.k) as f32, (pb.top + pb.my + y as f64 * g.k) as f32);

        // 1. Click on the Index entry ("Scheduling") on page 0 -> jumps to marked_blk and scrolls down.
        let s = ed.borrow_mut().spot(Pos::new(index_entry_blk, 2));
        let pt = win(s.x + 10, s.y + s.h / 2);
        app.handle_event(Event::PointerDown { at: pt });
        app.handle_event(Event::PointerUp { at: pt });
        app.tick();
        assert_eq!(ed.borrow().caret.block, marked_blk);
        assert!(scroll.get().physics.y > 400.0, "scrolled to marked index entry: {}", scroll.get().physics.y);

        // 2. Scroll back to top and click directly on the inline citation -> jumps to bib_blk.
        let mut st = scroll.get();
        st.physics.set_position(0.0);
        scroll.set(st);
        app.tick();
        let cite_blk = index_entry_blk + 1;
        let s = ed.borrow_mut().spot(Pos::new(cite_blk, 0));
        let pt = win(s.x + 20, s.y + s.h / 2);
        app.handle_event(Event::PointerDown { at: pt });
        app.handle_event(Event::PointerUp { at: pt });
        app.tick();
        assert_eq!(ed.borrow().caret.block, bib_blk);
        assert!(scroll.get().physics.y > 400.0, "scrolled to bibliography entry: {}", scroll.get().physics.y);
    }

    #[test]
    fn washed_out_watermark_emits_native_image_xf_and_plain_stays_image() {
        use officina_text::model::ImageData;
        let png_bytes: Arc<[u8]> = crate::editor::tests::png(64, 32).into();

        // 1. Washed-out watermark on default white paper -> native Node::ImageXf.
        let (mut app, ed, _) = host(1);
        {
            let mut e = ed.borrow_mut();
            e.set_picture_watermark(ImageData { bytes: png_bytes.clone(), width: 64, height: 32 }, 80, true);
            while !e.paginate(Duration::from_secs(5)) {}
        }
        let d = app.tick();
        let xfs: Vec<_> = d
            .iter()
            .filter_map(|delta| match delta {
                NodeDelta::Added { node: Node::ImageXf { image, transform, w, h, uv_rect, opacity, clip }, .. } => {
                    Some((image.clone(), *transform, *w, *h, *uv_rect, *opacity, *clip))
                }
                _ => None,
            })
            .collect();
        assert_eq!(xfs.len(), 1, "washed-out watermark must emit exactly one Node::ImageXf");
        let (img_xf, xf, w, h, uv, op, clip) = &xfs[0];
        assert_eq!(*uv, TextureXfParams::FULL_UV);
        assert!((*op - (255.0 - 179.0) / 255.0).abs() < 1e-3, "expected washout opacity ~0.298, got {op}");
        assert!(clip.is_none());
        assert!(validate_texture_xf_at_scale(*xf, *w, *h, *uv, *op, 1.0));
        assert!(validate_texture_xf_at_scale(*xf, *w, *h, *uv, *op, 2.0));
        assert!(!d.iter().any(|delta| matches!(delta, NodeDelta::Added { node: Node::Image { .. }, .. })));

        // 2. Non-washed-out watermark -> plain Node::Image, reusing the cached raw ImageId.
        let (mut app2, ed2, _) = host(1);
        {
            let mut e = ed2.borrow_mut();
            e.set_picture_watermark(ImageData { bytes: png_bytes.clone(), width: 64, height: 32 }, 80, false);
            while !e.paginate(Duration::from_secs(5)) {}
        }
        let d2 = app2.tick();
        let plain_img = d2.iter().find_map(|delta| match delta {
            NodeDelta::Added { node: Node::Image { image, .. }, .. } => Some(image.clone()),
            _ => None,
        });
        let plain_img = plain_img.expect("non-washed-out watermark must emit plain Node::Image");
        assert_eq!(plain_img.data().id, img_xf.data().id, "plain and ImageXf share cached ImageId");
        assert!(!d2.iter().any(|delta| matches!(delta, NodeDelta::Added { node: Node::ImageXf { .. }, .. })));

        // 3. Colored page background keeps plain Node::Image + white veil rect.
        let (mut app3, ed3, _) = host(1);
        {
            let mut e = ed3.borrow_mut();
            e.doc.settings.page_color = Some(0xFFF4D0);
            e.set_picture_watermark(ImageData { bytes: png_bytes, width: 64, height: 32 }, 80, true);
            while !e.paginate(Duration::from_secs(5)) {}
        }
        let d3 = app3.tick();
        assert!(d3.iter().any(|delta| matches!(delta, NodeDelta::Added { node: Node::Image { .. }, .. })));
        assert!(!d3.iter().any(|delta| matches!(delta, NodeDelta::Added { node: Node::ImageXf { .. }, .. })));
    }

    #[test]
    fn image_xf_planner_covers_transforms_singular_skip_factoring_and_2x_fallback() {
        let full = TextureXfParams::FULL_UV;

        // Axis-aligned unflipped opaque uncropped -> Plain.
        assert!(matches!(
            plan_image_xf_emit(&[1.0, 0.0, 0.0, 1.0, 40.0, 50.0], 100.0, 80.0, full, 1.0, (10.0, 10.0), 1.0),
            ImageXfEmitPlan::Plain { .. }
        ));

        // 30° rotation + UV crop + 0.6 opacity -> TextureXf valid at 1x and 2x.
        let (s, c) = 30.0_f64.to_radians().sin_cos();
        let uv = [0.1f32, 0.15, 0.85, 0.9];
        match plan_image_xf_emit(&[c, s, -s, c, 120.0, 140.0], 200.0, 120.0, uv, 0.6, (20.0, 20.0), 1.5) {
            ImageXfEmitPlan::TextureXf { transform, w, h, uv_rect, opacity, .. } => {
                let wire = [transform[0], transform[1], transform[2], transform[3], transform[4] - 20.0, transform[5] - 20.0];
                assert!(validate_texture_xf_at_scale(wire, w, h, uv_rect, opacity, 1.0));
                assert!(validate_texture_xf_at_scale(wire, w, h, uv_rect, opacity, 2.0));
                assert!(validate_texture_xf_at_scale(wire, w, h, uv_rect, opacity, 1.5));
                assert_eq!(uv_rect, uv);
                assert!((opacity - 0.6).abs() < 1e-6);
            }
            _ => panic!("expected TextureXf for rotated cropped translucent image"),
        }

        // Flips emit TextureXf.
        for m in [
            [-1.0, 0.0, 0.0, 1.0, 120.0, 20.0],
            [1.0, 0.0, 0.0, -1.0, 20.0, 120.0],
            [-1.0, 0.0, 0.0, -1.0, 120.0, 120.0],
        ] {
            assert!(matches!(
                plan_image_xf_emit(&m, 100.0, 80.0, full, 1.0, (0.0, 0.0), 1.0),
                ImageXfEmitPlan::TextureXf { .. }
            ));
        }

        // Singular / degenerate / non-finite / zero-opacity -> Skip.
        let bad_cases = [
            ([0.0, 0.0, 0.0, 0.0, 10.0, 10.0], 100.0, 80.0, full, 1.0),
            ([1.0, 2.0, 2.0, 4.0, 10.0, 10.0], 100.0, 80.0, full, 1.0),
            ([1.0, 0.0, 1.0, 1e-5, 10.0, 10.0], 100.0, 80.0, full, 1.0),
            ([f64::NAN, 0.0, 0.0, 1.0, 10.0, 10.0], 100.0, 80.0, full, 1.0),
            ([1.0, 0.0, 0.0, 1.0, f64::INFINITY, 10.0], 100.0, 80.0, full, 1.0),
            ([1.0, 0.0, 0.0, 1.0, 10.0, 10.0], 0.0, 80.0, full, 1.0),
            ([1.0, 0.0, 0.0, 1.0, 10.0, 10.0], 100.0, -5.0, full, 1.0),
            ([1.0, 0.0, 0.0, 1.0, 10.0, 10.0], 100.0, 80.0, full, 0.0),
            ([1.0, 0.0, 0.0, 1.0, 10.0, 10.0], 100.0, 80.0, [f32::NAN, 0.0, 1.0, 1.0], 0.5),
        ];
        for (m, w, h, uv_c, op) in bad_cases {
            assert!(
                matches!(plan_image_xf_emit(&m, w, h, uv_c, op, (0.0, 0.0), 1.0), ImageXfEmitPlan::Skip),
                "expected Skip for {m:?} {w}x{h} op={op}"
            );
        }

        // Large 12,000 × 9,000 quad factors scale into transform so 1× and 2× both validate.
        match plan_image_xf_emit(&[1.0, 0.0, 0.0, 1.0, 10.0, 10.0], 12_000.0, 9_000.0, [0.1, 0.1, 0.9, 0.9], 0.8, (0.0, 0.0), 1.0) {
            ImageXfEmitPlan::TextureXf { transform, w, h, uv_rect, opacity, .. } => {
                assert!(w <= 8_192.5 && h <= 8_192.5);
                assert!(validate_texture_xf_at_scale(transform, w, h, uv_rect, opacity, 1.0));
                assert!(validate_texture_xf_at_scale(transform, w, h, uv_rect, opacity, 2.0));
            }
            _ => panic!("expected factored TextureXf for 12,000px quad"),
        }

        // Translation valid at 1× (20,000 <= 32,768) but invalid at 2× (40,000 > 32,768) -> FallbackPlain.
        assert!(matches!(
            plan_image_xf_emit(&[1.0, 0.0, 0.0, 1.0, 20_000.0, 10.0], 100.0, 80.0, [0.1, 0.1, 0.9, 0.9], 0.8, (0.0, 0.0), 1.0),
            ImageXfEmitPlan::FallbackPlain { .. }
        ));
    }

    #[test]
    fn inline_image_xf_reuses_cached_image_id_across_fresh_arcs() {
        use officina_text::model::{ImageData, Images};
        struct InlineTestView {
            imgs: Images,
            src1: ImageSource,
            src2: ImageSource,
        }
        impl View for InlineTestView {
            fn render(&self, ctx: &mut Ctx) {
                let (s, c) = 25.0_f64.to_radians().sin_cos();
                emit_image_xf_item(ctx, &self.imgs, &self.src1, &[c, s, -s, c, 80.0, 60.0], 96.0, 64.0, [0.1, 0.1, 0.9, 0.9], 0.7, (0.0, 0.0), 1.0);
                emit_image_xf_item(ctx, &self.imgs, &self.src2, &[-c, s, -s, -c, 240.0, 90.0], 96.0, 64.0, [0.2, 0.0, 0.8, 1.0], 0.5, (0.0, 0.0), 1.0);
            }
        }
        let raw = crate::editor::tests::png(48, 32);
        let view = InlineTestView {
            imgs: Images::default(),
            src1: ImageSource::Inline(Arc::new(ImageData { bytes: Arc::from(raw.as_slice()), width: 48, height: 32 })),
            src2: ImageSource::Inline(Arc::new(ImageData { bytes: Arc::from(raw.as_slice()), width: 48, height: 32 })),
        };
        let before = crate::pictures::decodes();
        let (tree, _) = pergola::view::render(&view, pergola::theme::Semantic::LIGHT);
        let after = crate::pictures::decodes();

        let ids: Vec<u32> = tree
            .iter()
            .filter_map(|(_, n)| match n {
                Node::ImageXf { image, .. } => Some(image.data().id),
                _ => None,
            })
            .collect();
        assert_eq!(ids.len(), 2, "expected two Node::ImageXf nodes");
        assert_eq!(ids[0], ids[1], "both transformed placements must share one cached raw ImageId");
        assert_eq!(after - before, 1, "inline bytes decoded once across fresh Arcs");
    }
}
