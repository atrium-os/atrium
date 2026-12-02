//! A slide's display list ([`officina_slides::draw`]) as Pergola nodes, at a
//! scale and place on the window: the editor's canvas, the slide strip's
//! thumbnails and presenting all use it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use fresco_protocol::TextureXfParams;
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
        self.tick = self.tick.saturating_add(1);
        let tick = self.tick;
        self.map.get_mut(key).map(|e| {
            e.2 = tick;
            e.0.clone()
        })
    }

    fn put(&mut self, key: (u64, MediaId, u32, u32), image: Option<Image>) {
        let n = image.as_ref().map_or(0, |i| i.data().rgba.len());
        let mut evicted = false;
        while self.bytes.saturating_add(n) > BUDGET && !self.map.is_empty() {
            let Some(k) = self.map.iter().min_by_key(|(_, e)| e.2).map(|(&k, _)| k) else {
                break;
            };
            if let Some(e) = self.map.remove(&k) {
                self.bytes = self.bytes.saturating_sub(e.1);
                evicted = true;
            }
        }
        self.tick = self.tick.saturating_add(1);
        self.bytes = self.bytes.saturating_add(n);
        if let Some(old) = self.map.insert(key, (image, n, self.tick)) {
            self.bytes = self.bytes.saturating_sub(old.1);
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
    nodes_with_opacity(deck, deck_key, items, at, scale, 1.0, out);
}

/// Same as [`nodes`], applying a straight-alpha `opacity` in `0.0..=1.0` to
/// emitted items (folding picture translucency directly into native
/// [`Node::ImageXf`] without an isolated offscreen group).
pub fn nodes_with_opacity(
    deck: &Deck,
    deck_key: u64,
    items: &[DrawItem],
    at: Place,
    scale: f64,
    opacity: f32,
    out: &mut Vec<Node>,
) {
    if !opacity.is_finite() {
        return;
    }
    let eff_opacity = opacity.clamp(0.0, 1.0);
    if eff_opacity <= 0.0 {
        return;
    }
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
                            picture_box(deck, deck_key, *media, &m, *w, *h, [0; 4], scale, eff_opacity, out);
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
                    let mut sh = Shape::new(data).opacity(eff_opacity);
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
            DrawItem::Picture { xf, w, h, media, crop } => {
                picture_box(deck, deck_key, *media, &draw::mul(&base, xf), *w, *h, *crop, scale, eff_opacity, out);
            }
            DrawItem::Video { xf, w, h, poster, .. } => {
                let m = draw::mul(&base, xf);
                match poster {
                    Some(p) => picture_box(deck, deck_key, *p, &m, *w, *h, [0; 4], scale, eff_opacity, out),
                    None => {
                        let r = bounds(&m, *w, *h);
                        out.push(Node::Rect { rect: r, fill: Color::rgba(0.0, 0.0, 0.0, eff_opacity), radius: 0.0 });
                    }
                }
                // A play mark in the middle.
                let r = bounds(&m, *w, *h);
                let s = (r.w().min(r.h()) * 0.18).clamp(8.0, 64.0);
                let (cx, cy) = (r.x() + r.w() / 2.0, r.y() + r.h() / 2.0);
                let tri = PathData::new().move_to(cx - s * 0.35, cy - s * 0.5).line_to(cx + s * 0.55, cy).line_to(cx - s * 0.35, cy + s * 0.5).close();
                out.extend(Shape::new(PathData::ellipse(Point::new(cx, cy), s, s)).fill(Paint::Solid(Color::rgba(0.0, 0.0, 0.0, 0.55 * eff_opacity))).fills().into_iter().map(|f| Node::Fill(Arc::new(f))));
                out.extend(Shape::new(tri).fill(Paint::Solid(Color::rgba(1.0, 1.0, 1.0, 0.95 * eff_opacity))).fills().into_iter().map(|f| Node::Fill(Arc::new(f))));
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
                            let mut col = rgb(r.color);
                            col.a *= eff_opacity;
                            out.push(Node::Glyphs { origin: Point::new(x as f32, y as f32), face: face.clone(), size: (r.size as f64 * s) as f32, color: col, glyphs: Arc::from(run), turn });
                        }
                        Item::Rect { x, y, w, h, color } if turned => {
                            // An underline or highlight, turned with the words.
                            let c = [(*x, *y), (*x + *w, *y), (*x + *w, *y + *h), (*x, *y + *h)].map(|(a, b)| draw::apply(&m, a as f64, b as f64));
                            let p = PathData::new().move_to(c[0].0 as f32, c[0].1 as f32).line_to(c[1].0 as f32, c[1].1 as f32).line_to(c[2].0 as f32, c[2].1 as f32).line_to(c[3].0 as f32, c[3].1 as f32).close();
                            let mut col = rgb(*color);
                            col.a *= eff_opacity;
                            out.extend(Shape::new(p).fill(Paint::Solid(col)).fills().into_iter().map(|f| Node::Fill(Arc::new(f))));
                        }
                        Item::Rect { x, y, w, h, color } => {
                            let (px, py) = draw::apply(&m, *x as f64, *y as f64);
                            let mut col = rgb(*color);
                            col.a *= eff_opacity;
                            out.push(Node::Rect { rect: Rect::new(px as f32, py as f32, ((*w as f64 * s) as f32).max(1.0), ((*h as f64 * s) as f32).max(1.0)), fill: col, radius: 0.0 });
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

fn crop_to_uv_rect(c: [i32; 4]) -> [f32; 4] {
    let u0 = (c[0] as f64 / 100_000.0).clamp(0.0, 0.99);
    let v0 = (c[1] as f64 / 100_000.0).clamp(0.0, 0.99);
    let u1 = ((100_000 - c[2]) as f64 / 100_000.0).clamp(u0, 1.0);
    let v1 = ((100_000 - c[3]) as f64 / 100_000.0).clamp(v0, 1.0);
    [u0 as f32, v0 as f32, u1 as f32, v1 as f32]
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
    if x0 >= w || y0 >= h || x1 <= x0 || y1 <= y0 {
        return img;
    }
    let (cw, ch) = (x1 - x0, y1 - y0);
    let Some(out_bytes) = (cw as usize).checked_mul(ch as usize).and_then(|n| n.checked_mul(4)) else {
        return img;
    };
    let mut rgba = Vec::with_capacity(out_bytes);
    let stride = (w as usize).saturating_mul(4);
    let row_bytes = (cw as usize).saturating_mul(4);
    let start_col = (x0 as usize).saturating_mul(4);
    for y in y0..y1 {
        let row_start = (y as usize).saturating_mul(stride).saturating_add(start_col);
        let Some(row_end) = row_start.checked_add(row_bytes) else {
            return img;
        };
        let Some(slice) = d.rgba.get(row_start..row_end) else {
            return img;
        };
        rgba.extend_from_slice(slice);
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

enum PictureEmitPlan {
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
        crop: [i32; 4],
    },
    FallbackPlain {
        rect: Rect,
        crop: [i32; 4],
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

fn plan_picture_emit(
    m: &Xform,
    w: f64,
    h: f64,
    crop: [i32; 4],
    opacity: f32,
    scale: f64,
) -> PictureEmitPlan {
    if !(w.is_finite()
        && h.is_finite()
        && w > 0.0
        && h > 0.0
        && m.iter().all(|v| v.is_finite())
        && opacity.is_finite())
    {
        return PictureEmitPlan::Skip;
    }

    let opacity = opacity.clamp(0.0, 1.0);
    if opacity <= 0.0 {
        return PictureEmitPlan::Skip;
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
        return PictureEmitPlan::Skip;
    }

    // Normalise linear columns first so determinant and axis-alignment checks
    // are independent of EMU-to-px scale `k` (~1e-5).
    let ux = m[0] / sx;
    let uy = m[1] / sx;
    let vx = m[2] / sy;
    let vy = m[3] / sy;
    let unit_det = ux * vy - uy * vx;
    if !unit_det.is_finite() || unit_det.abs() < f64::from(TextureXfParams::MIN_DET) {
        return PictureEmitPlan::Skip;
    }

    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (lx, ly) in [(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)] {
        let (x, y) = draw::apply(m, lx, ly);
        if !x.is_finite() || !y.is_finite() {
            return PictureEmitPlan::Skip;
        }
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    let bounds_rect = Rect::new(
        min_x as f32,
        min_y as f32,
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
        return PictureEmitPlan::Skip;
    }

    let c = clamp_crop(crop);
    let has_crop = c != [0; 4];
    let is_axis_aligned_unflipped =
        uy.abs() <= 1e-6 && vx.abs() <= 1e-6 && ux > 0.0 && vy > 0.0;
    let is_opaque = opacity >= 1.0 - 1e-6;

    if is_axis_aligned_unflipped && !has_crop && is_opaque {
        return PictureEmitPlan::Plain {
            rect: bounds_rect,
            w_screen,
            h_screen,
        };
    }

    let uv_rect = crop_to_uv_rect(c);
    // Factor out excess scale if local quad exceeds 8,192 logical px so 1× and
    // 2× HiDPI wire coordinates stay well within `TextureXfParams::MAX_COORD` (32,768).
    let q = (w_screen.max(h_screen) / 8_192.0).max(1.0);
    let transform = [
        (ux * q) as f32,
        (uy * q) as f32,
        (vx * q) as f32,
        (vy * q) as f32,
        m[4] as f32,
        m[5] as f32,
    ];
    let w_out = (w_screen / q) as f32;
    let h_out = (h_screen / q) as f32;

    let eff_scale = if scale.is_finite() && scale > 0.0 {
        scale as f32
    } else {
        1.0
    };
    let valid_wire = validate_texture_xf_at_scale(transform, w_out, h_out, uv_rect, opacity, 1.0)
        && validate_texture_xf_at_scale(transform, w_out, h_out, uv_rect, opacity, 2.0)
        && validate_texture_xf_at_scale(transform, w_out, h_out, uv_rect, opacity, eff_scale);

    if valid_wire {
        PictureEmitPlan::TextureXf {
            transform,
            w: w_out,
            h: h_out,
            uv_rect,
            opacity,
            bounds_rect,
            w_screen,
            h_screen,
            crop: c,
        }
    } else {
        PictureEmitPlan::FallbackPlain {
            rect: bounds_rect,
            crop: c,
            w_screen,
            h_screen,
            opacity,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn picture_box(
    deck: &Deck,
    deck_key: u64,
    media: MediaId,
    m: &Xform,
    w: f64,
    h: f64,
    crop: [i32; 4],
    scale: f64,
    opacity: f32,
    out: &mut Vec<Node>,
) {
    let eff_scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let req_dims = |w_screen: f64, h_screen: f64, c: [i32; 4]| -> (f64, f64) {
        let vw = (100_000 - c[0] - c[2]).max(1_000) as f64 / 100_000.0;
        let vh = (100_000 - c[1] - c[3]).max(1_000) as f64 / 100_000.0;
        (
            (w_screen * eff_scale / vw).min(4096.0),
            (h_screen * eff_scale / vh).min(4096.0),
        )
    };
    match plan_picture_emit(m, w, h, crop, opacity, eff_scale) {
        PictureEmitPlan::Skip => {}
        PictureEmitPlan::Plain { rect, w_screen, h_screen } => {
            let (req_w, req_h) = req_dims(w_screen, h_screen, [0; 4]);
            match picture(deck, deck_key, media, req_w, req_h) {
                Some(image) => out.push(Node::Image { rect, image }),
                None => out.push(Node::Rect { rect, fill: Color::rgba(0.85, 0.86, 0.88, 1.0), radius: 0.0 }),
            }
        }
        PictureEmitPlan::TextureXf {
            transform,
            w: w_out,
            h: h_out,
            uv_rect,
            opacity: op,
            bounds_rect,
            w_screen,
            h_screen,
            crop: c,
        } => {
            let (req_w, req_h) = req_dims(w_screen, h_screen, c);
            match picture(deck, deck_key, media, req_w, req_h) {
                Some(image) => out.push(Node::ImageXf {
                    image,
                    transform,
                    w: w_out,
                    h: h_out,
                    uv_rect,
                    opacity: op,
                    clip: None,
                }),
                None => out.push(Node::Rect {
                    rect: bounds_rect,
                    fill: Color::rgba(0.85, 0.86, 0.88, op),
                    radius: 0.0,
                }),
            }
        }
        PictureEmitPlan::FallbackPlain { rect, crop: c, w_screen, h_screen, opacity: op } => {
            let (req_w, req_h) = req_dims(w_screen, h_screen, c);
            match picture(deck, deck_key, media, req_w, req_h) {
                Some(image) => out.push(Node::Image { rect, image: crop_image(image, c) }),
                None => out.push(Node::Rect { rect, fill: Color::rgba(0.85, 0.86, 0.88, op), radius: 0.0 }),
            }
        }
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

        // Uncropped opaque axis-aligned picture stays plain Node::Image.
        let Node::Image { rect: full_rect, image: full } = &out_full[0] else {
            panic!("expected plain Node::Image for uncropped opaque picture")
        };
        assert_eq!(*full_rect, Rect::new(0.0, 0.0, 128.0, 128.0));

        // Cropped pictures emit native Node::ImageXf with UV sub-rect (no CPU pixel slicing).
        let Node::ImageXf { image: crop_img, transform: crop_xf, w: cw, h: ch, uv_rect: crop_uv, opacity: crop_op, clip: crop_clip } = &out_crop[0] else {
            panic!("expected Node::ImageXf for cropped picture")
        };
        assert_eq!((crop_img.data().width, crop_img.data().height), (128, 128));
        assert_eq!(*crop_xf, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        assert_eq!((*cw, *ch), (128.0, 128.0));
        assert_eq!(*crop_uv, [0.5, 0.25, 1.0, 0.75]);
        assert_eq!(*crop_op, 1.0);
        assert_eq!(*crop_clip, None);
        assert!(validate_texture_xf_at_scale(*crop_xf, *cw, *ch, *crop_uv, *crop_op, 1.0));
        assert!(validate_texture_xf_at_scale(*crop_xf, *cw, *ch, *crop_uv, *crop_op, 2.0));

        let Node::ImageXf { transform: ext_xf, w: ew, h: eh, uv_rect: ext_uv, opacity: ext_op, .. } = &out_extreme[0] else {
            panic!("expected Node::ImageXf for extreme cropped picture")
        };
        assert!((ext_uv[0] - 0.99).abs() < 1e-6 && ext_uv[1] == 0.0 && ext_uv[2] == 1.0 && (ext_uv[3] - 0.20).abs() < 1e-6);
        assert!(validate_texture_xf_at_scale(*ext_xf, *ew, *eh, *ext_uv, *ext_op, 1.0));
        assert!(validate_texture_xf_at_scale(*ext_xf, *ew, *eh, *ext_uv, *ext_op, 2.0));

        // Fallback CPU crop helper still slices pixels accurately and clamps extreme bounds.
        let cpu_cropped = crop_image(full.clone(), [50_000, 25_000, 0, 25_000]);
        let cpu_extreme = crop_image(full.clone(), [120_000, -5_000, 80_000, 80_000]);
        assert_eq!(cpu_cropped.data().width, full.data().width / 2);
        assert_eq!(cpu_cropped.data().height, full.data().height / 2);
        assert!(cpu_cropped.data().rgba[0] >= 64, "expected right-half R >= 64, got {}", cpu_cropped.data().rgba[0]);
        assert!(cpu_cropped.data().rgba[1] >= 32, "expected quarter-down G >= 32, got {}", cpu_cropped.data().rgba[1]);
        assert!(cpu_extreme.data().width >= 1 && cpu_extreme.data().height >= 1);
    }

    #[test]
    fn rotated_flipped_cropped_translucent_pictures_emit_native_image_xf() {
        use officina_slides::model::Rect as SRect;

        let mut deck = Deck::new();
        let m = deck.add_media("image/png", &png(128, 64, 255));
        let key = 0x7e60;
        let place = Place { k: 960.0 / deck.size.0 as f64, x: 40.0, y: 20.0 };
        let frame = SRect::new(914_400, 914_400, 3_657_600, 1_828_800);
        let (w_emu, h_emu) = (frame.w as f64, frame.h as f64);

        let assert_corners_match = |m_xf: &Xform, t: [f32; 6], w_out: f32, h_out: f32| {
            let expected = [
                draw::apply(m_xf, 0.0, 0.0),
                draw::apply(m_xf, w_emu, 0.0),
                draw::apply(m_xf, w_emu, h_emu),
                draw::apply(m_xf, 0.0, h_emu),
            ];
            let actual = [
                (0.0f32, 0.0f32),
                (w_out, 0.0),
                (w_out, h_out),
                (0.0, h_out),
            ]
            .map(|(qx, qy)| {
                (
                    f64::from(t[0]) * f64::from(qx) + f64::from(t[2]) * f64::from(qy) + f64::from(t[4]),
                    f64::from(t[1]) * f64::from(qx) + f64::from(t[3]) * f64::from(qy) + f64::from(t[5]),
                )
            });
            for (a, b) in actual.iter().zip(expected.iter()) {
                assert!(
                    (a.0 - b.0).abs() < 1e-2 && (a.1 - b.1).abs() < 1e-2,
                    "corner mismatch: actual={a:?} expected={b:?}"
                );
            }
        };

        // 1. 30-degree clockwise rotation (in Y-down EMU slide coordinates).
        let xf_rot30 = draw::shape_xform(frame, 30 * 60_000, false, false);
        let m_rot30 = draw::mul(&place.xform(), &xf_rot30);
        let mut out_rot = Vec::new();
        nodes(
            &deck,
            key,
            &[DrawItem::Picture { xf: xf_rot30, w: w_emu, h: h_emu, media: m, crop: [0; 4] }],
            place,
            1.0,
            &mut out_rot,
        );
        assert_eq!(out_rot.len(), 1);
        let Node::ImageXf { image: img_rot, transform: t_rot, w: w_rot, h: h_rot, uv_rect: uv_rot, opacity: op_rot, clip: clip_rot } = &out_rot[0] else {
            panic!("expected Node::ImageXf for 30-degree rotated picture")
        };
        let (sin30, cos30) = 30.0f32.to_radians().sin_cos();
        assert!((t_rot[0] - cos30).abs() < 1e-4);
        assert!((t_rot[1] - sin30).abs() < 1e-4);
        assert!((t_rot[2] + sin30).abs() < 1e-4);
        assert!((t_rot[3] - cos30).abs() < 1e-4);
        assert_corners_match(&m_rot30, *t_rot, *w_rot, *h_rot);
        assert_eq!(*uv_rot, [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(*op_rot, 1.0);
        assert_eq!(*clip_rot, None);
        assert!(validate_texture_xf_at_scale(*t_rot, *w_rot, *h_rot, *uv_rot, *op_rot, 1.0));
        assert!(validate_texture_xf_at_scale(*t_rot, *w_rot, *h_rot, *uv_rot, *op_rot, 2.0));
        let cached_id = img_rot.data().id;
        assert_eq!((img_rot.data().width, img_rot.data().height), (128, 64));

        // 2. Horizontal flip, vertical flip, and both flipped reuse the exact same cached ImageId.
        for (flip_h, flip_v, exp_lin) in [
            (true, false, [-1.0f32, 0.0, 0.0, 1.0]),
            (false, true, [1.0f32, 0.0, 0.0, -1.0]),
            (true, true, [-1.0f32, 0.0, 0.0, -1.0]),
        ] {
            let xf_flip = draw::shape_xform(frame, 0, flip_h, flip_v);
            let m_flip = draw::mul(&place.xform(), &xf_flip);
            let mut out_flip = Vec::new();
            nodes(
                &deck,
                key,
                &[DrawItem::Picture { xf: xf_flip, w: w_emu, h: h_emu, media: m, crop: [0; 4] }],
                place,
                1.0,
                &mut out_flip,
            );
            assert_eq!(out_flip.len(), 1);
            let Node::ImageXf { image, transform, w, h, uv_rect, opacity, .. } = &out_flip[0] else {
                panic!("expected Node::ImageXf for flipped ({flip_h},{flip_v}) picture")
            };
            assert_eq!(image.data().id, cached_id, "flip must reuse cached ImageId with zero re-upload");
            for i in 0..4 {
                assert!((transform[i] - exp_lin[i]).abs() < 1e-4, "linear[{i}]: got {} expected {}", transform[i], exp_lin[i]);
            }
            assert_corners_match(&m_flip, *transform, *w, *h);
            assert!(validate_texture_xf_at_scale(*transform, *w, *h, *uv_rect, *opacity, 1.0));
            assert!(validate_texture_xf_at_scale(*transform, *w, *h, *uv_rect, *opacity, 2.0));
        }

        // 3. Semi-transparent (0.6 opacity) axis-aligned picture emits Node::ImageXf and reuses cached ImageId.
        let xf_plain = draw::shape_xform(frame, 0, false, false);
        let mut out_alpha = Vec::new();
        nodes_with_opacity(
            &deck,
            key,
            &[DrawItem::Picture { xf: xf_plain, w: w_emu, h: h_emu, media: m, crop: [0; 4] }],
            place,
            1.0,
            0.6,
            &mut out_alpha,
        );
        assert_eq!(out_alpha.len(), 1);
        let Node::ImageXf { image: img_op, transform: t_op, w: w_op, h: h_op, uv_rect: uv_op, opacity: op_val, .. } = &out_alpha[0] else {
            panic!("expected Node::ImageXf for 0.6 opacity picture")
        };
        assert_eq!(img_op.data().id, cached_id, "opacity change must reuse cached ImageId");
        assert!((*op_val - 0.6).abs() < 1e-6);
        assert_eq!(*uv_op, [0.0, 0.0, 1.0, 1.0]);
        assert!((t_op[0] - 1.0).abs() < 1e-5 && t_op[1].abs() < 1e-5 && t_op[2].abs() < 1e-5 && (t_op[3] - 1.0).abs() < 1e-5);
        assert!(validate_texture_xf_at_scale(*t_op, *w_op, *h_op, *uv_op, *op_val, 1.0));
        assert!(validate_texture_xf_at_scale(*t_op, *w_op, *h_op, *uv_op, *op_val, 2.0));

        // 4. Combined 30° rotation + horizontal flip + UV crop + 0.6 opacity -> single Node::ImageXf,
        // and changing rotation/flip reuses the exact same cached ImageId without populating CROP_CACHE.
        CROP_CACHE.with(|c| c.borrow_mut().clear());
        let crop = [10_000, 20_000, 15_000, 5_000];
        let xf_combo1 = draw::shape_xform(frame, 30 * 60_000, true, false);
        let m_combo1 = draw::mul(&place.xform(), &xf_combo1);
        let mut out_combo1 = Vec::new();
        nodes_with_opacity(
            &deck,
            key,
            &[DrawItem::Picture { xf: xf_combo1, w: w_emu, h: h_emu, media: m, crop }],
            place,
            1.0,
            0.6,
            &mut out_combo1,
        );
        let Node::ImageXf { image: img_c1, transform: t_c1, w: w_c1, h: h_c1, uv_rect: uv_c1, opacity: op_c1, .. } = &out_combo1[0] else {
            panic!("expected Node::ImageXf for combined rotated+flipped+cropped+translucent picture")
        };
        assert!((uv_c1[0] - 0.10).abs() < 1e-5);
        assert!((uv_c1[1] - 0.20).abs() < 1e-5);
        assert!((uv_c1[2] - 0.85).abs() < 1e-5);
        assert!((uv_c1[3] - 0.95).abs() < 1e-5);
        assert!((*op_c1 - 0.6).abs() < 1e-6);
        assert_corners_match(&m_combo1, *t_c1, *w_c1, *h_c1);
        assert!(validate_texture_xf_at_scale(*t_c1, *w_c1, *h_c1, *uv_c1, *op_c1, 1.0));
        assert!(validate_texture_xf_at_scale(*t_c1, *w_c1, *h_c1, *uv_c1, *op_c1, 2.0));

        let xf_combo2 = draw::shape_xform(frame, 75 * 60_000, false, true);
        let m_combo2 = draw::mul(&place.xform(), &xf_combo2);
        let mut out_combo2 = Vec::new();
        nodes_with_opacity(
            &deck,
            key,
            &[DrawItem::Picture { xf: xf_combo2, w: w_emu, h: h_emu, media: m, crop }],
            place,
            1.0,
            0.6,
            &mut out_combo2,
        );
        let Node::ImageXf { image: img_c2, transform: t_c2, w: w_c2, h: h_c2, uv_rect: uv_c2, opacity: op_c2, .. } = &out_combo2[0] else {
            panic!("expected Node::ImageXf after transform change")
        };
        assert_eq!(img_c2.data().id, img_c1.data().id, "transform change must not trigger CPU crop/rotate re-upload");
        assert_eq!(*uv_c2, *uv_c1);
        assert_corners_match(&m_combo2, *t_c2, *w_c2, *h_c2);
        assert!(validate_texture_xf_at_scale(*t_c2, *w_c2, *h_c2, *uv_c2, *op_c2, 1.0));
        assert!(validate_texture_xf_at_scale(*t_c2, *w_c2, *h_c2, *uv_c2, *op_c2, 2.0));
        assert_eq!(CROP_CACHE.with(|c| c.borrow().len()), 0, "ImageXf path must bypass CPU CROP_CACHE");
    }

    #[test]
    fn singular_and_degenerate_picture_transforms_skip_safely() {
        let mut deck = Deck::new();
        let m = deck.add_media("image/png", &png(64, 64, 255));
        let key = 0x7e61;
        let place = Place { k: 1.0, x: 0.0, y: 0.0 };

        let bad_items = [
            // Zero matrix (det == 0).
            DrawItem::Picture { xf: [0.0, 0.0, 0.0, 0.0, 50.0, 50.0], w: 100.0, h: 80.0, media: m, crop: [0; 4] },
            // Rank-1 collinear columns (det == 0).
            DrawItem::Picture { xf: [1.0, 2.0, 2.0, 4.0, 10.0, 20.0], w: 100.0, h: 80.0, media: m, crop: [0; 4] },
            // Near-singular shear with |unit_det| < MIN_DET (1/4096).
            DrawItem::Picture { xf: [1.0, 0.0, 1.0, 1e-5, 10.0, 20.0], w: 100.0, h: 80.0, media: m, crop: [0; 4] },
            // Non-finite transform entries.
            DrawItem::Picture { xf: [f64::NAN, 0.0, 0.0, 1.0, 0.0, 0.0], w: 100.0, h: 80.0, media: m, crop: [0; 4] },
            DrawItem::Picture { xf: [1.0, 0.0, 0.0, 1.0, f64::INFINITY, 0.0], w: 100.0, h: 80.0, media: m, crop: [0; 4] },
            // Zero or negative dimensions.
            DrawItem::Picture { xf: [1.0, 0.0, 0.0, 1.0, 10.0, 10.0], w: 0.0, h: 80.0, media: m, crop: [0; 4] },
            DrawItem::Picture { xf: [1.0, 0.0, 0.0, 1.0, 10.0, 10.0], w: 100.0, h: -5.0, media: m, crop: [0; 4] },
            // Translation that overflows f32.
            DrawItem::Picture { xf: [1.0, 0.0, 0.0, 1.0, 1e300, 0.0], w: 100.0, h: 80.0, media: m, crop: [0; 4] },
        ];

        for (idx, item) in bad_items.into_iter().enumerate() {
            let mut out = Vec::new();
            nodes(&deck, key, &[item], place, 2.0, &mut out);
            assert!(out.is_empty(), "bad item #{idx} should skip cleanly, got {out:?}");
        }

        // Zero, negative, and NaN opacity skip cleanly.
        let good = DrawItem::Picture { xf: [1.0, 0.0, 0.0, 1.0, 10.0, 10.0], w: 100.0, h: 80.0, media: m, crop: [0; 4] };
        for op in [0.0f32, -0.5, f32::NAN] {
            let mut out = Vec::new();
            nodes_with_opacity(&deck, key, std::slice::from_ref(&good), place, 2.0, op, &mut out);
            assert!(out.is_empty(), "opacity {op} should skip cleanly, got {out:?}");
        }
    }

    #[test]
    fn out_of_wire_bounds_falls_back_and_large_quad_factors_scale_cleanly() {
        let mut deck = Deck::new();
        let m = deck.add_media("image/png", &png(128, 128, 255));
        let key = 0x7e62;
        let place = Place { k: 1.0, x: 0.0, y: 0.0 };

        // Translation x = 20_000 is inside 1x MAX_COORD (32,768) but exceeds 2x HiDPI MAX_COORD (40,000 > 32,768):
        // must fall back cleanly to CPU-cropped Node::Image rather than emitting an invalid 2x ImageXf.
        let (s, c) = 30.0f64.to_radians().sin_cos();
        let out_of_2x = DrawItem::Picture {
            xf: [c, s, -s, c, 20_000.0, 100.0],
            w: 128.0,
            h: 128.0,
            media: m,
            crop: [50_000, 25_000, 0, 25_000],
        };
        let mut out_fb = Vec::new();
        nodes(&deck, key, &[out_of_2x], place, 2.0, &mut out_fb);
        assert_eq!(out_fb.len(), 1);
        let Node::Image { image: fb_img, .. } = &out_fb[0] else {
            panic!("expected fallback Node::Image when 2x HiDPI exceeds TextureXfParams::MAX_COORD")
        };
        assert_eq!((fb_img.data().width, fb_img.data().height), (64, 64));

        // Large local quad (12,000 x 12,000 logical px, rotated 30°) factors excess scale `q` so
        // w_out/h_out stay <= 8,192 and validate cleanly at both 1x and 2x HiDPI.
        let large = DrawItem::Picture {
            xf: [c, s, -s, c, 100.0, 100.0],
            w: 12_000.0,
            h: 12_000.0,
            media: m,
            crop: [0; 4],
        };
        let mut out_large = Vec::new();
        nodes(&deck, key, &[large], place, 2.0, &mut out_large);
        assert_eq!(out_large.len(), 1);
        let Node::ImageXf { transform, w, h, uv_rect, opacity, .. } = &out_large[0] else {
            panic!("expected Node::ImageXf with factored scale for 12,000px quad")
        };
        assert!(*w <= 8_192.01 && *h <= 8_192.01);
        assert!(validate_texture_xf_at_scale(*transform, *w, *h, *uv_rect, *opacity, 1.0));
        assert!(validate_texture_xf_at_scale(*transform, *w, *h, *uv_rect, *opacity, 2.0));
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
