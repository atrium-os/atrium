//! A slide's display list ([`officina_slides::draw`]) as Pergola nodes, at a
//! scale and place on the window: the editor's canvas, the slide strip's
//! thumbnails and presenting all use it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use officina_slides::draw::{self, DrawItem, Paint as DPaint, Xform};
use officina_slides::model::{Dash, Deck, MediaId};
use officina_text::paint::Item;
use pergola::geom::{Point, Rect};
use pergola::glyphs::Glyph as PGlyph;
use pergola::node::{Image, Node};
use pergola::shape::{Paint, PathData, Shape, Stroke};
use pergola::Color;
use pergola_document::Faces;

/// sRGB 0xRRGGBBAA to Pergola's linear colour.
pub fn rgba(c: u32) -> Color {
    let l = |v: u32| {
        let v = v as f32 / 255.0;
        if v <= 0.040_45 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    Color::rgba(l(c >> 24), l((c >> 16) & 255), l((c >> 8) & 255), (c & 255) as f32 / 255.0)
}

/// sRGB 0xRRGGBB to Pergola's colour.
pub fn rgb(c: u32) -> Color {
    rgba((c << 8) | 0xFF)
}

/// Where a slide goes: `k` px per EMU, its top-left at (`x`, `y`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Place {
    pub k: f64,
    pub x: f64,
    pub y: f64,
}

impl Place {
    pub fn xform(&self) -> Xform {
        [self.k, 0.0, 0.0, self.k, self.x, self.y]
    }
    pub fn to_px(&self, x: f64, y: f64) -> (f32, f32) {
        ((self.x + x * self.k) as f32, (self.y + y * self.k) as f32)
    }
    /// Window px to slide EMU.
    pub fn to_emu(&self, x: f32, y: f32) -> (i64, i64) {
        (((x as f64 - self.x) / self.k).round() as i64, ((y as f64 - self.y) / self.k).round() as i64)
    }
}

/// A path's commands in window px: its own box mapped onto the shape's
/// (`w` × `h`), then `m`. Fresco takes coordinates within ±32,768, so EMU
/// never go on the wire; the path is placed here and drawn untransformed.
fn path_data(p: &officina_slides::model::Path, w: f64, h: f64, m: &Xform) -> PathData {
    use officina_slides::model::PathCmd;
    let sx = if p.w > 0 { w / p.w as f64 } else { 1.0 };
    let sy = if p.h > 0 { h / p.h as f64 } else { 1.0 };
    let pt = |x: i64, y: i64| {
        let (x, y) = draw::apply(m, x as f64 * sx, y as f64 * sy);
        (x as f32, y as f32)
    };
    let mut d = PathData::new();
    for c in &p.cmds {
        d = match *c {
            PathCmd::Move(x, y) => {
                let (x, y) = pt(x, y);
                d.move_to(x, y)
            }
            PathCmd::Line(x, y) => {
                let (x, y) = pt(x, y);
                d.line_to(x, y)
            }
            PathCmd::Cubic(a, b, c, e, f, g) => {
                let (a, b) = pt(a, b);
                let (c, e) = pt(c, e);
                let (f, g) = pt(f, g);
                d.cubic_to(a, b, c, e, f, g)
            }
            PathCmd::Close => d.close(),
        };
    }
    d
}

/// The paint in window px (gradient geometry through `m`).
fn paint(p: &DPaint, m: &Xform) -> Option<Paint> {
    let stops = |s: &[(f32, u32)]| s.iter().map(|(o, c)| (*o, rgba(*c))).collect();
    let pt = |x: f64, y: f64| {
        let (x, y) = draw::apply(m, x, y);
        Point::new(x as f32, y as f32)
    };
    let k = (m[0] * m[3] - m[1] * m[2]).abs().sqrt();
    Some(match p {
        DPaint::Solid(c) => Paint::Solid(rgba(*c)),
        DPaint::Linear { stops: s, from, to } => Paint::Linear { from: pt(from.0, from.1), to: pt(to.0, to.1), stops: stops(s) },
        DPaint::Radial { stops: s, center, radius } => Paint::Radial { center: pt(center.0, center.1), radius: (*radius * k) as f32, stops: stops(s) },
        DPaint::Picture(_) => return None,
    })
}

/// Decoded pictures, by deck, media and drawn size, with a byte budget.
#[derive(Default)]
struct Cache {
    map: HashMap<(u64, MediaId, u32, u32), (Option<Image>, usize, u64)>,
    /// Full decodes asked of the workers and not back yet.
    asked: std::collections::HashSet<(u64, MediaId, u32, u32)>,
    bytes: usize,
    tick: u64,
}

/// Decoded bytes kept for pictures across the app.
pub const BUDGET: usize = 256 << 20;

/// The size key a preview's own decode is cached under.
const PREVIEW_KEY: u32 = u32::MAX;

// Deliberately process-wide even though `CACHE` is thread-local: an epoch
// bump from another thread safely over-invalidates downstream node caches.
static CACHE_EPOCH: AtomicU64 = AtomicU64::new(1);

/// Monotonic generation bumped when [`pump`] inserts or evicts cached
/// decoded pictures, so downstream node caches stay coherent.
pub fn cache_epoch() -> u64 {
    CACHE_EPOCH.load(Ordering::Relaxed)
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
}

fn bucket(v: f64) -> u32 {
    (v.ceil().max(1.0) as u32).div_ceil(32) * 32
}

impl Cache {
    fn get(&mut self, key: &(u64, MediaId, u32, u32)) -> Option<Option<Image>> {
        self.tick += 1;
        let tick = self.tick;
        self.map.get_mut(key).map(|e| {
            e.2 = tick;
            e.0.clone()
        })
    }

    fn put(&mut self, key: (u64, MediaId, u32, u32), image: Option<Image>) {
        let n = image.as_ref().map_or(0, |i| i.data().rgba.len());
        let mut evicted = false;
        while self.bytes + n > BUDGET && !self.map.is_empty() {
            let (&k, _) = self.map.iter().min_by_key(|(_, e)| e.2).expect("not empty");
            let e = self.map.remove(&k).expect("present");
            self.bytes -= e.1;
            evicted = true;
        }
        self.tick += 1;
        self.bytes += n;
        if let Some(old) = self.map.insert(key, (image, n, self.tick)) {
            self.bytes -= old.1;
        }
        if evicted {
            CACHE_EPOCH.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn image_of(px: crate::decode::Pixels) -> Image {
    Image::new(px.width, px.height, px.rgba)
}

/// `media` of `deck` (known to the app as `deck_key`) decoded for drawing at
/// about `w` × `h` device px: decoded at that size, never bigger (§9.3).
///
/// A picture with a preview in the deck draws from it when the preview is
/// big enough (thumbnails, the sorter); when it is not, the full decode goes
/// to a worker ([`crate::decode`]) and the preview is drawn meanwhile: a
/// slide shows at once and sharpens when [`pump`] brings the decode back.
/// A picture without a preview decodes here, as it is drawn.
pub fn picture(deck: &Deck, deck_key: u64, media: MediaId, w: f64, h: f64) -> Option<Image> {
    let (tw, th) = (bucket(w), bucket(h));
    let key = (deck_key, media, tw, th);
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if let Some(i) = c.get(&key) {
            return i;
        }
        if let Some((pw, ph)) = deck.preview(media) {
            let pkey = (deck_key, media, PREVIEW_KEY, PREVIEW_KEY);
            let small = match c.get(&pkey) {
                Some(i) => i,
                None => {
                    let i = deck.preview_bytes(media).and_then(|b| b.ok()).and_then(|b| crate::decode::decode(&b, pw, ph)).map(image_of);
                    c.put(pkey, i.clone());
                    i
                }
            };
            // Big enough: the preview is what this size would decode to.
            if small.is_some() && (pw >= tw || ph >= th) {
                return small;
            }
            if small.is_some() {
                if c.asked.insert(key) {
                    match deck.media_bytes(media) {
                        Ok(b) => crate::decode::want_decode(key, b),
                        Err(_) => {
                            c.asked.remove(&key);
                            c.put(key, small.clone());
                        }
                    }
                }
                return small;
            }
        }
        let image = deck.media_bytes(media).ok().and_then(|b| crate::decode::decode(&b, tw, th)).map(image_of);
        c.put(key, image.clone());
        image
    })
}

/// Brings back the decodes the workers finished: true when any did (the
/// window paints again to show them).
pub fn pump(done: Vec<crate::decode::Done>) -> bool {
    let any = CACHE.with(|c| {
        let mut c = c.borrow_mut();
        let mut any = false;
        for d in done {
            if let crate::decode::Done::Decoded(key, px) = d {
                if c.asked.remove(&key) {
                    c.put(key, px.map(image_of));
                    any = true;
                }
            }
        }
        any
    });
    if any {
        CACHE_EPOCH.fetch_add(1, Ordering::Relaxed);
    }
    any
}

thread_local! {
    /// Previews asked for and not back: (deck key, media).
    static PREVIEWS_ASKED: RefCell<std::collections::HashSet<(u64, MediaId)>> = RefCell::new(Default::default());
}

/// The window's idle work for `deck` (known as `deck_key`): brings back
/// decodes and previews, and asks for previews of the pictures without one,
/// a few at a time so decodes for the screen never wait long behind them.
/// True when the window should paint again.
pub fn tend(deck: &mut Deck, deck_key: u64) -> bool {
    let mut decoded = Vec::new();
    for d in crate::decode::take() {
        match d {
            crate::decode::Done::Preview(k, media, made) => {
                PREVIEWS_ASKED.with(|a| a.borrow_mut().remove(&(k, media)));
                if let (true, Some((mime, w, h, bytes))) = (k == deck_key, made) {
                    deck.set_preview(media, mime, w, h, &bytes);
                }
            }
            d => decoded.push(d),
        }
    }
    let repaint = pump(decoded);
    if crate::decode::pending().0 == 0 {
        let want: Vec<MediaId> = PREVIEWS_ASKED.with(|a| {
            let a = a.borrow();
            deck.pictures_without_preview().into_iter().filter(|m| !a.contains(&(deck_key, *m))).take(8).collect()
        });
        for m in want {
            if let Ok(b) = deck.media_bytes(m) {
                PREVIEWS_ASKED.with(|a| a.borrow_mut().insert((deck_key, m)));
                crate::decode::want_preview(deck_key, m, b);
            }
        }
    }
    repaint
}

/// Previews asked for and not back.
pub fn previewing() -> usize {
    PREVIEWS_ASKED.with(|a| a.borrow().len())
}

/// Full decodes asked for and not back.
pub fn decoding() -> usize {
    CACHE.with(|c| c.borrow().asked.len())
}

/// Pergola nodes for `items` placed at `at`; `scale` is the display's
/// device px per point (pictures decode for it).
pub fn nodes(deck: &Deck, deck_key: u64, items: &[DrawItem], at: Place, scale: f64, out: &mut Vec<Node>) {
    let mut faces: Option<Option<&Faces>> = None;
    let base = at.xform();
    for it in items {
        match it {
            DrawItem::Path { xf, w, h, paths, fill, stroke } => {
                let m = draw::mul(&base, xf);
                // Window px per EMU along the shape (for stroke widths).
                let k = (m[0] * m[3] - m[1] * m[2]).abs().sqrt();
                for p in paths {
                    if p.filled {
                        if let Some(DPaint::Picture(media)) = fill {
                            picture_box(deck, deck_key, *media, &m, *w, *h, [0; 4], scale, out);
                        }
                    }
                    let shape_fill = if p.filled {
                        match fill {
                            Some(DPaint::Picture(_)) | None => None,
                            Some(f) => paint(f, &m),
                        }
                    } else {
                        None
                    };
                    let has_stroke = stroke.is_some() && p.stroked;
                    if shape_fill.is_none() && !has_stroke {
                        continue;
                    }
                    let data = path_data(p, *w, *h, &m);
                    let mut sh = Shape::new(data);
                    if let Some(pt) = shape_fill {
                        sh = sh.fill(pt);
                    }
                    if let (Some(s), true) = (stroke, p.stroked) {
                        // Hairlines stay a device pixel wide.
                        let wd = (s.width * k).max(0.75 / scale.max(1.0)) as f32;
                        let mut st = Stroke::new(Paint::Solid(rgba(s.color)), wd);
                        st.dash = match s.dash {
                            Dash::Solid => None,
                            Dash::Dot => Some((vec![wd, wd], 0.0)),
                            Dash::Dash => Some((vec![4.0 * wd, 3.0 * wd], 0.0)),
                            Dash::DashDot => Some((vec![4.0 * wd, 3.0 * wd, wd, 3.0 * wd], 0.0)),
                            Dash::LongDash => Some((vec![8.0 * wd, 3.0 * wd], 0.0)),
                        };
                        sh = sh.stroke(st);
                    }
                    out.extend(sh.fills().into_iter().map(|f| Node::Fill(Arc::new(f))));
                }
            }
            DrawItem::Picture { xf, w, h, media, crop } => picture_box(deck, deck_key, *media, &draw::mul(&base, xf), *w, *h, *crop, scale, out),
            DrawItem::Video { xf, w, h, poster, .. } => {
                let m = draw::mul(&base, xf);
                match poster {
                    Some(p) => picture_box(deck, deck_key, *p, &m, *w, *h, [0; 4], scale, out),
                    None => {
                        let r = bounds(&m, *w, *h);
                        out.push(Node::Rect { rect: r, fill: Color::rgba(0.0, 0.0, 0.0, 1.0), radius: 0.0 });
                    }
                }
                // A play mark in the middle.
                let r = bounds(&m, *w, *h);
                let s = (r.w().min(r.h()) * 0.18).clamp(8.0, 64.0);
                let (cx, cy) = (r.x() + r.w() / 2.0, r.y() + r.h() / 2.0);
                let tri = PathData::new().move_to(cx - s * 0.35, cy - s * 0.5).line_to(cx + s * 0.55, cy).line_to(cx - s * 0.35, cy + s * 0.5).close();
                out.extend(Shape::new(PathData::ellipse(Point::new(cx, cy), s, s)).fill(Paint::Solid(Color::rgba(0.0, 0.0, 0.0, 0.55))).fills().into_iter().map(|f| Node::Fill(Arc::new(f))));
                out.extend(Shape::new(tri).fill(Paint::Solid(Color::rgba(1.0, 1.0, 1.0, 0.95))).fills().into_iter().map(|f| Node::Fill(Arc::new(f))));
            }
            DrawItem::Text { xf, items, .. } => {
                let m = draw::mul(&base, xf);
                // Turned frames turn their runs about each run's origin
                // (Fresco's turned glyph runs); a mirrored map (a flipped
                // group) keeps them upright at their place.
                let s = (m[0] * m[0] + m[1] * m[1]).sqrt();
                let det = m[0] * m[3] - m[1] * m[2];
                let turned = det > 0.0 && s > 0.0 && (m[1].abs() > 1e-9 || m[0] < 0.0);
                let turn = turned.then(|| [(m[0] / s) as f32, (m[1] / s) as f32, (m[2] / s) as f32, (m[3] / s) as f32]);
                for t in items {
                    match t {
                        Item::Glyphs(r) => {
                            let Some(face) = (*faces.get_or_insert_with(|| Faces::shared().ok())).and_then(|fs| fs.get(r.face as usize)) else { continue };
                            let (x, y) = draw::apply(&m, r.x as f64, r.y as f64);
                            let run: Vec<PGlyph> = r.glyphs.iter().map(|g| PGlyph { id: g.id, dx: (g.x as f64 * s) as f32, dy: (g.dy as f64 * s) as f32 }).collect();
                            out.push(Node::Glyphs { origin: Point::new(x as f32, y as f32), face: face.clone(), size: (r.size as f64 * s) as f32, color: rgb(r.color), glyphs: Arc::from(run), turn });
                        }
                        Item::Rect { x, y, w, h, color } if turned => {
                            // An underline or highlight, turned with the words.
                            let c = [(*x, *y), (*x + *w, *y), (*x + *w, *y + *h), (*x, *y + *h)].map(|(a, b)| draw::apply(&m, a as f64, b as f64));
                            let p = PathData::new().move_to(c[0].0 as f32, c[0].1 as f32).line_to(c[1].0 as f32, c[1].1 as f32).line_to(c[2].0 as f32, c[2].1 as f32).line_to(c[3].0 as f32, c[3].1 as f32).close();
                            out.extend(Shape::new(p).fill(Paint::Solid(rgb(*color))).fills().into_iter().map(|f| Node::Fill(Arc::new(f))));
                        }
                        Item::Rect { x, y, w, h, color } => {
                            let (px, py) = draw::apply(&m, *x as f64, *y as f64);
                            out.push(Node::Rect { rect: Rect::new(px as f32, py as f32, ((*w as f64 * s) as f32).max(1.0), ((*h as f64 * s) as f32).max(1.0)), fill: rgb(*color), radius: 0.0 });
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

/// The axis-aligned box `0..w`, `0..h` under `m` covers.
pub fn bounds(m: &Xform, w: f64, h: f64) -> Rect {
    let pts = [draw::apply(m, 0.0, 0.0), draw::apply(m, w, 0.0), draw::apply(m, 0.0, h), draw::apply(m, w, h)];
    let (x0, x1) = pts.iter().fold((f64::MAX, f64::MIN), |a, p| (a.0.min(p.0), a.1.max(p.0)));
    let (y0, y1) = pts.iter().fold((f64::MAX, f64::MIN), |a, p| (a.0.min(p.1), a.1.max(p.1)));
    Rect::new(x0 as f32, y0 as f32, (x1 - x0) as f32, (y1 - y0) as f32)
}

thread_local! {
    static CROP_CACHE: RefCell<HashMap<(u32, [i32; 4]), Image>> = RefCell::new(HashMap::new());
}

fn clamp_crop(crop: [i32; 4]) -> [i32; 4] {
    let l = crop[0].clamp(0, 99_000);
    let t = crop[1].clamp(0, 99_000);
    let r = crop[2].clamp(0, 99_000 - l);
    let b = crop[3].clamp(0, 99_000 - t);
    [l, t, r, b]
}

fn crop_image(img: Image, crop: [i32; 4]) -> Image {
    let crop = clamp_crop(crop);
    if crop == [0; 4] {
        return img;
    }
    let key = (img.data().id, crop);
    if let Some(cached) = CROP_CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return cached;
    }
    let d = img.data();
    let (w, h) = (d.width, d.height);
    if w == 0 || h == 0 {
        return img;
    }
    let x0 = ((w as u64 * crop[0] as u64) / 100_000) as u32;
    let y0 = ((h as u64 * crop[1] as u64) / 100_000) as u32;
    let x1 = w.saturating_sub(((w as u64 * crop[2] as u64) / 100_000) as u32).max(x0.saturating_add(1)).min(w);
    let y1 = h.saturating_sub(((h as u64 * crop[3] as u64) / 100_000) as u32).max(y0.saturating_add(1)).min(h);
    let (cw, ch) = (x1 - x0, y1 - y0);
    let mut rgba = Vec::with_capacity((cw as usize) * (ch as usize) * 4);
    let stride = (w as usize) * 4;
    let row_bytes = (cw as usize) * 4;
    let start_col = (x0 as usize) * 4;
    for y in y0..y1 {
        let row_start = (y as usize) * stride + start_col;
        rgba.extend_from_slice(&d.rgba[row_start..row_start + row_bytes]);
    }
    let out = Image::new(cw, ch, rgba).with_density(d.density);
    CROP_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= 64 {
            c.clear();
        }
        c.insert(key, out.clone());
    });
    out
}

#[allow(clippy::too_many_arguments)]
fn picture_box(deck: &Deck, deck_key: u64, media: MediaId, m: &Xform, w: f64, h: f64, crop: [i32; 4], scale: f64, out: &mut Vec<Node>) {
    let r = bounds(m, w, h);
    let c = clamp_crop(crop);
    let vw = (100_000 - c[0] - c[2]).max(1_000) as f64 / 100_000.0;
    let vh = (100_000 - c[1] - c[3]).max(1_000) as f64 / 100_000.0;
    let req_w = (r.w() as f64 * scale / vw).min(4096.0);
    let req_h = (r.h() as f64 * scale / vh).min(4096.0);
    match picture(deck, deck_key, media, req_w, req_h) {
        Some(image) => out.push(Node::Image { rect: r, image: crop_image(image, c) }),
        None => out.push(Node::Rect { rect: r, fill: Color::rgba(0.85, 0.86, 0.88, 1.0), radius: 0.0 }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32, alpha: u8) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut e = png::Encoder::new(&mut out, w, h);
            e.set_color(png::ColorType::Rgba);
            e.set_depth(png::BitDepth::Eight);
            let px: Vec<u8> = (0..w * h).flat_map(|i| [(i % w) as u8, (i / w) as u8, 90, alpha]).collect();
            e.write_header().unwrap().write_image_data(&px).unwrap();
        }
        out
    }

    #[test]
    fn a_turned_frames_words_are_turned_runs() {
        use officina_text::paint::{GlyphRun, Item, PaintGlyph};
        let deck = Deck::new();
        let g = PaintGlyph { id: 36, x: 0, dy: 0, text: 0..1 };
        let run = Item::Glyphs(GlyphRun { face: 0, size: 2_000, color: 0, x: 100, y: 200, glyphs: vec![g], text: "A".into(), turn: None });
        let ul = Item::Rect { x: 100, y: 220, w: 500, h: 10, color: 0 };
        let quarter = [0.0, 1.0, -1.0, 0.0, 5_000.0, 1_000.0];
        let items = [DrawItem::Text { xf: quarter, shape: 1, items: vec![run.clone(), ul.clone()] }, DrawItem::Text { xf: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], shape: 2, items: vec![run, ul] }];
        let mut out = Vec::new();
        nodes(&deck, 1, &items, Place { k: 1.0, x: 0.0, y: 0.0 }, 1.0, &mut out);
        let turns: Vec<Option<[f32; 4]>> = out.iter().filter_map(|n| if let Node::Glyphs { turn, .. } = n { Some(*turn) } else { None }).collect();
        if turns.is_empty() {
            return; // no system faces here
        }
        assert_eq!(turns, [Some([0.0, 1.0, -1.0, 0.0]), None]);
        // The turned underline is an outline; the upright one a rectangle.
        assert_eq!(out.iter().filter(|n| matches!(n, Node::Rect { .. })).count(), 1);
        assert!(out.iter().any(|n| matches!(n, Node::Fill(_))));
    }

    #[test]
    fn previews_are_small_jpegs_or_pngs() {
        let (mime, w, h, b) = crate::decode::make_preview(&png(2000, 1000, 255)).unwrap();
        assert_eq!((mime, w, h), ("image/jpeg", 512, 256));
        assert!(b.len() < 100_000, "{}", b.len());
        let (mime, w, h, _) = crate::decode::make_preview(&png(150, 300, 128)).unwrap();
        assert_eq!((mime, w, h), ("image/png", 150, 300), "never enlarged; transparency kept");
        assert!(crate::decode::make_preview(b"not a picture").is_none());
    }

    #[test]
    fn a_picture_shows_its_preview_and_sharpens() {
        let mut deck = Deck::new();
        let m = deck.add_media("image/png", &png(1600, 1000, 255));
        let (mime, w, h, b) = crate::decode::make_preview(&deck.media_bytes(m).unwrap()).unwrap();
        assert!(deck.set_preview(m, mime, w, h, &b));
        let key = 0x7e57;
        // A thumbnail draws from the preview, decoding nothing else.
        let t = picture(&deck, key, m, 200.0, 125.0).unwrap();
        assert_eq!((t.data().width, t.data().height), (512, 320));
        assert_eq!(decoding(), 0);
        // Full screen: the preview at once, the full decode on a worker.
        let first = picture(&deck, key, m, 1280.0, 800.0).unwrap();
        assert_eq!(first.data().width, 512);
        assert_eq!(decoding(), 1);
        let t0 = std::time::Instant::now();
        while !pump(crate::decode::take_decoded()) {
            assert!(t0.elapsed().as_secs() < 20, "the decode never came back");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let sharp = picture(&deck, key, m, 1280.0, 800.0).unwrap();
        assert_eq!((sharp.data().width, sharp.data().height), (1280, 800));
        assert_eq!(decoding(), 0);
    }

    #[test]
    fn pump_advances_cache_epoch_and_picture_fill_skips_unused_shape() {
        let mut deck = Deck::new();
        let m = deck.add_media("image/png", &png(640, 400, 255));
        let (mime, w, h, b) = crate::decode::make_preview(&deck.media_bytes(m).unwrap()).unwrap();
        assert!(deck.set_preview(m, mime, w, h, &b));
        let key = 0x7e58;
        let epoch0 = cache_epoch();
        let _ = picture(&deck, key, m, 1280.0, 800.0).unwrap();
        let t0 = std::time::Instant::now();
        while !pump(crate::decode::take_decoded()) {
            assert!(t0.elapsed().as_secs() < 20, "the decode never came back");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(cache_epoch() > epoch0, "pump must bump cache_epoch when decoded image arrives");

        let item = DrawItem::Path {
            xf: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            w: 100.0,
            h: 80.0,
            paths: vec![officina_slides::model::Path {
                w: 100,
                h: 80,
                cmds: vec![
                    officina_slides::model::PathCmd::Move(0, 0),
                    officina_slides::model::PathCmd::Line(100, 0),
                    officina_slides::model::PathCmd::Line(100, 80),
                    officina_slides::model::PathCmd::Close,
                ],
                filled: true,
                stroked: false,
            }],
            fill: Some(DPaint::Picture(m)),
            stroke: None,
        };
        let mut out = Vec::new();
        nodes(&deck, key, &[item], Place { k: 1.0, x: 0.0, y: 0.0 }, 1.0, &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], Node::Image { .. }));
    }

    #[test]
    fn picture_crop_slices_visible_region_and_clamps_bounds() {
        let mut deck = Deck::new();
        // 128x128 where left half (x < 64) has R<64 and right half (x >= 64) has R>=64.
        let m = deck.add_media("image/png", &png(128, 128, 255));
        let key = 0x7e59;
        let item_full = DrawItem::Picture {
            xf: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            w: 128.0,
            h: 128.0,
            media: m,
            crop: [0; 4],
        };
        let item_crop = DrawItem::Picture {
            xf: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            w: 128.0,
            h: 128.0,
            media: m,
            crop: [50_000, 25_000, 0, 25_000],
        };
        let item_extreme = DrawItem::Picture {
            xf: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            w: 128.0,
            h: 128.0,
            media: m,
            crop: [120_000, -5_000, 80_000, 80_000],
        };
        let mut out_full = Vec::new();
        let mut out_crop = Vec::new();
        let mut out_extreme = Vec::new();
        nodes(&deck, key, &[item_full], Place { k: 1.0, x: 0.0, y: 0.0 }, 1.0, &mut out_full);
        nodes(&deck, key, &[item_crop], Place { k: 1.0, x: 0.0, y: 0.0 }, 1.0, &mut out_crop);
        nodes(&deck, key, &[item_extreme], Place { k: 1.0, x: 0.0, y: 0.0 }, 1.0, &mut out_extreme);
        let Node::Image { image: full, .. } = &out_full[0] else { panic!("expected image") };
        let Node::Image { image: cropped, .. } = &out_crop[0] else { panic!("expected cropped image") };
        let Node::Image { image: extreme, .. } = &out_extreme[0] else { panic!("expected extreme cropped image") };
        assert_eq!(cropped.data().width, full.data().width / 2);
        assert_eq!(cropped.data().height, full.data().height / 2);
        // Top-left pixel of cropped (left=50%, top=25%) comes from right half, not (0, 0).
        assert!(cropped.data().rgba[0] >= 64, "expected right-half R >= 64, got {}", cropped.data().rgba[0]);
        assert!(cropped.data().rgba[1] >= 32, "expected quarter-down G >= 32, got {}", cropped.data().rgba[1]);
        assert!(extreme.data().width >= 1 && extreme.data().height >= 1);
    }

    #[test]
    fn embedded_diagram_renders_to_pergola_nodes_and_pdfs() {
        use officina_diagram::model::{
            rgb as drgb, Color as DColor, Connect, Diagram, Fill as DFill, Shape as DShape,
            ShapeText, Stroke as DStroke, FROM_PART_BEGIN, FROM_PART_END, TO_PART_WHOLE_SHAPE,
        };
        use officina_diagram::native::write_diagram;
        use officina_diagram::routing::reroute_connected;
        use officina_core::history::Op;
        use officina_slides::draw::{draw_slide, Notes};
        use officina_slides::model::{Rect, Shape, Slide};
        use officina_slides::ops::DeckOp;
        use officina_text::layout::PinnedFonts;

        let mut diag = Diagram::new();
        let a_id = diag.alloc_id();
        let b_id = diag.alloc_id();
        let c_id = diag.alloc_id();
        let mut a = DShape::new_rect(a_id, 1.5, 4.0, 2.0, 1.0);
        a.style.fill = Some(DFill::Solid(DColor::Rgba(drgb(0x2B, 0x57, 0x9A))));
        a.text = ShapeText::plain("Start");
        let mut b = DShape::new_rect(b_id, 5.5, 4.0, 2.0, 1.0);
        b.style.fill = Some(DFill::Solid(DColor::Rgba(drgb(0x10, 0x7C, 0x10))));
        b.text = ShapeText::plain("Finish");
        let mut conn = DShape::new_connector(c_id, 2.5, 4.0, 4.5, 4.0);
        let mut cst = conn.style.stroke.unwrap_or_else(DStroke::default);
        cst.end_arrow = 4;
        cst.width_pt = 2.0;
        conn.style.stroke = Some(cst);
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
        let odiagram = write_diagram(&diag, None).unwrap();

        let mut deck = Deck::new();
        let layout = deck.layouts[0].id;
        let sid = deck.new_id();
        DeckOp::InsertSlide { at: 0, slide: Box::new(Slide::new(sid, layout)) }.apply(&mut deck);
        let id = deck.new_id();
        let sh = Shape::diagram(id, Rect::new(914_400, 914_400, 7_315_200, 4_572_000), odiagram.clone(), 0).unwrap();
        deck.slide_mut(0).unwrap().shapes.push(sh);

        let fonts = PinnedFonts::new().unwrap();
        let items = draw_slide(&mut deck, 0, &fonts, &mut Notes::default()).unwrap();
        let mut scene = Vec::new();
        let place = Place { k: 960.0 / deck.size.0 as f64, x: 0.0, y: 0.0 };
        nodes(&deck, 0xD601, &items, place, 1.0, &mut scene);
        let fill_nodes = scene.iter().filter(|n| matches!(n, Node::Fill(_))).count();
        assert!(fill_nodes >= 5, "expected Pergola vector fills for embedded diagram, got {fill_nodes}");

        // Verify Slides PDF export handles the embedded diagram cleanly.
        let (pdf_bytes, printed) = officina_pdf::slides::print(&mut deck, None, "Diagram Deck").unwrap();
        assert!(pdf_bytes.starts_with(b"%PDF"));
        assert_eq!(printed.stats.pages, 1);
        assert_eq!(printed.damaged, 0);

        // Verify Slides::insert_diagram rejects corrupt bytes cleanly.
        let app = crate::app::Slides::new(
            crate::doc::Doc::new("deck.oslides"),
            pergola::Mutable::new(crate::app::Ui::default()),
            pergola::Mutable::new(0),
            (960.0, 540.0),
        );
        assert!(app.insert_diagram(odiagram, 0).is_ok());
        assert!(app.insert_diagram(b"bad bytes".to_vec(), 0).is_err());
    }
}
