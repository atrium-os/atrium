//! Image's model (docs/spec/image-viewer.md): the pictures opened in this
//! window, which one is shown, how big, which way up, and what to ask the
//! decoder for. No window, no decoder, no files here, so all of it is
//! tested on the host.
//!
//! Pictures are decoded for the screen, not for the file: the box asked
//! for is what the picture covers on screen at the zoom in effect, in
//! device pixels, never more than the picture has and never more than
//! [`MAX_DECODED_PIXELS`]. The window draws them in tiles of at most
//! [`TILE`] a side, so no one upload comes near frescod's message limit.
//!
//! The pixels kept here come only from the system's image decoder through
//! `atrium_assets`, which has already checked that each answer fits the box
//! asked for and is exactly width × height × 4 bytes ([`Pixels::new`]
//! checks again, since turning and tiling rely on it).

use std::collections::VecDeque;

pub mod ui;

/// The decoder's largest box, per side (`atrium_assets::MAX_SIDE`).
pub const DECODE_SIDE: u32 = 4096;

/// Most pixels one decoded picture may have: 8 Mpx, 32 MiB of RGBA. With
/// the picture before it still bound while the next is uploaded, a window
/// stays under frescod's 96 MiB texture budget.
pub const MAX_DECODED_PIXELS: u64 = 8 << 20;

/// Tile side: 1024 × 1024 RGBA is 4 MiB, well under Aqueduct's 16 MiB
/// payload limit.
pub const TILE: u32 = 1024;

/// Most pictures one window keeps on its list. Opening one more drops the
/// oldest, and with it its descriptor.
pub const MAX_PICTURES: usize = 64;

/// Most decoded pictures held at once: the one shown and its neighbours.
pub const MAX_DECODED: usize = 3;

/// The zoom steps Zoom In and Zoom Out move between (points per picture
/// pixel).
pub const ZOOM_STEPS: [f64; 16] = [0.05, 0.1, 0.17, 0.25, 0.33, 0.5, 0.67, 0.75, 1.0, 1.25, 1.5, 2.0, 3.0, 4.0, 6.0, 8.0];
pub const ZOOM_MIN: f64 = ZOOM_STEPS[0];
pub const ZOOM_MAX: f64 = ZOOM_STEPS[ZOOM_STEPS.len() - 1];

/// Most characters of the decoder's own words shown in the window.
pub const MAX_WORDS: usize = 200;

/// Decoded RGBA pixels whose length is their size.
#[derive(Clone, PartialEq, Eq)]
pub struct Pixels {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl std::fmt::Debug for Pixels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pixels({}x{})", self.width, self.height)
    }
}

impl Pixels {
    /// `None` unless `rgba` is exactly `width × height × 4` bytes and both
    /// sides are within `1..=DECODE_SIDE`.
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Option<Pixels> {
        if width == 0 || height == 0 || width > DECODE_SIDE || height > DECODE_SIDE {
            return None;
        }
        let len = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
        (rgba.len() == len).then_some(Pixels { width, height, rgba })
    }

    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    /// Turned clockwise by `quarters` quarter turns. No copy for none.
    pub fn turned(self, quarters: u8) -> Pixels {
        let q = quarters % 4;
        if q == 0 {
            return self;
        }
        let (w, h) = (self.width as usize, self.height as usize);
        let nw = if q % 2 == 1 { h } else { w };
        let mut out = vec![0u8; self.rgba.len()];
        for (y, row) in self.rgba.chunks_exact(w * 4).enumerate() {
            for (x, px) in row.chunks_exact(4).enumerate() {
                let (nx, ny) = match q {
                    1 => (h - 1 - y, x),
                    2 => (w - 1 - x, h - 1 - y),
                    _ => (y, w - 1 - x),
                };
                let d = (ny * nw + nx) * 4;
                out[d..d + 4].copy_from_slice(px);
            }
        }
        let (width, height) = if q % 2 == 1 { (self.height, self.width) } else { (self.width, self.height) };
        Pixels { width, height, rgba: out }
    }

    /// The tiles, row by row: each one's place in these pixels and its own
    /// RGBA, at most [`TILE`] a side.
    pub fn tiles(&self) -> Vec<Tile> {
        let mut out = Vec::new();
        let stride = self.width as usize * 4;
        let mut y = 0;
        while y < self.height {
            let th = TILE.min(self.height - y);
            let mut x = 0;
            while x < self.width {
                let tw = TILE.min(self.width - x);
                let mut rgba = Vec::with_capacity(tw as usize * th as usize * 4);
                for row in y..y + th {
                    let s = row as usize * stride + x as usize * 4;
                    rgba.extend_from_slice(&self.rgba[s..s + tw as usize * 4]);
                }
                out.push(Tile { x, y, width: tw, height: th, rgba });
                x += tw;
            }
            y += th;
        }
        out
    }
}

/// One tile of a picture's pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tile {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// How the picture is sized in the window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Zoom {
    /// As large as fits, never larger than the picture itself.
    Fit,
    /// This many window points per picture pixel.
    Scale(f64),
}

/// Where the picture goes in a viewport of `vw × vh` points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    /// The scale in effect (points per picture pixel).
    pub scale: f64,
    /// The picture's drawn size.
    pub w: f32,
    pub h: f32,
    /// Its top-left corner in the scrolled content.
    pub x: f32,
    pub y: f32,
    /// The scrolled content's size: the picture, or the viewport when the
    /// picture is smaller, so a small picture sits in the middle.
    pub content_w: f32,
    pub content_h: f32,
}

/// The scale that fits `pw × ph` into `vw × vh`, never above 1.
pub fn fit_scale(pw: u32, ph: u32, vw: f32, vh: f32) -> f64 {
    if pw == 0 || ph == 0 || !(vw > 0.0 && vh > 0.0) {
        return 1.0;
    }
    let s = (vw as f64 / pw as f64).min(vh as f64 / ph as f64);
    s.min(1.0)
}

pub fn place(pw: u32, ph: u32, zoom: Zoom, vw: f32, vh: f32) -> Placement {
    let scale = match zoom {
        Zoom::Fit => fit_scale(pw, ph, vw, vh),
        Zoom::Scale(s) => clamp_zoom(s),
    };
    let (w, h) = ((pw as f64 * scale) as f32, (ph as f64 * scale) as f32);
    let (cw, ch) = (w.max(vw.max(0.0)), h.max(vh.max(0.0)));
    Placement { scale, w, h, x: (cw - w) / 2.0, y: (ch - h) / 2.0, content_w: cw, content_h: ch }
}

pub fn clamp_zoom(s: f64) -> f64 {
    if s.is_finite() {
        s.clamp(ZOOM_MIN, ZOOM_MAX)
    } else {
        1.0
    }
}

/// The next step above (`dir > 0`) or below the scale `s`.
pub fn step_zoom(s: f64, dir: i32) -> f64 {
    let s = clamp_zoom(s);
    if dir > 0 {
        ZOOM_STEPS.iter().copied().find(|&z| z > s + 1e-6).unwrap_or(ZOOM_MAX)
    } else {
        ZOOM_STEPS.iter().rev().copied().find(|&z| z < s - 1e-6).unwrap_or(ZOOM_MIN)
    }
}

/// The scroll offset that keeps the point at the middle of a viewport `v`
/// long in the same place when the content goes from `old` to `new` long.
pub fn keep_centre(offset: f32, v: f32, old: f32, new: f32) -> f32 {
    if !(old > 0.0) || !(new > 0.0) {
        return 0.0;
    }
    let centre = (offset + v / 2.0) / old;
    (centre * new - v / 2.0).clamp(0.0, (new - v).max(0.0))
}

/// `w × h` made smaller, keeping its shape, until it has at most
/// [`MAX_DECODED_PIXELS`] and no side over [`DECODE_SIDE`].
pub fn capped(w: u32, h: u32) -> (u32, u32) {
    let (w, h) = (w.max(1) as f64, h.max(1) as f64);
    let k = (MAX_DECODED_PIXELS as f64 / (w * h)).sqrt().min(1.0).min(DECODE_SIDE as f64 / w).min(DECODE_SIDE as f64 / h);
    (((w * k).floor() as u32).clamp(1, DECODE_SIDE), ((h * k).floor() as u32).clamp(1, DECODE_SIDE))
}

/// The screen: the viewport in points and device pixels per point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Screen {
    pub w: f32,
    pub h: f32,
    pub density: f32,
}

impl Screen {
    /// The viewport in device pixels, capped: the box for a picture whose
    /// size isn't known yet.
    pub fn fit_box(&self) -> (u32, u32) {
        let d = self.density.clamp(0.5, 4.0) as f64;
        let side = |v: f32| ((v.max(1.0) as f64 * d).ceil().min(DECODE_SIDE as f64)) as u32;
        capped(side(self.w), side(self.h))
    }
}

/// The box to decode a picture of natural size `nw × nh` into, to show it
/// at `zoom` on `screen`: what it covers in device pixels, at most what it
/// has, capped.
pub fn needed_box(nw: u32, nh: u32, zoom: Zoom, screen: Screen) -> (u32, u32) {
    let pl = place(nw, nh, zoom, screen.w, screen.h);
    let d = screen.density.clamp(0.5, 4.0) as f64;
    let cover = |n: u32| ((n as f64 * pl.scale * d).ceil().max(1.0).min(n as f64)) as u32;
    capped(cover(nw), cover(nh))
}

/// Whether pixels `have` are enough for a box `need` (the decoder fits the
/// picture's shape inside the box, so one side may come out a little short).
pub fn enough(have: (u32, u32), need: (u32, u32)) -> bool {
    have.0 as f64 >= need.0 as f64 * 0.95 || have.1 as f64 >= need.1 as f64 * 0.95
}

/// The decoder's words, made safe to show: no control characters, at most
/// [`MAX_WORDS`] characters.
pub fn clean_words(s: &str) -> String {
    let mut kept = s.chars().filter(|c| !c.is_control() && !atrium_chrome::is_bidi_control(*c));
    let mut out: String = kept.by_ref().take(MAX_WORDS).collect();
    if kept.next().is_some() {
        out.push('…');
    }
    out
}

/// One picture on the list.
#[derive(Debug)]
pub struct Entry<F> {
    /// Never reused in this window: decoder answers are matched by it.
    pub id: u64,
    pub name: String,
    pub mime: String,
    /// The descriptor, kept so the picture can be decoded again.
    pub file: F,
    /// Quarter turns clockwise, for this window only.
    pub quarters: u8,
    /// Its own size, unturned, once the decoder has said.
    pub natural: Option<(u32, u32)>,
    /// The best pixels so far, turned.
    pub pixels: Option<Pixels>,
    /// The box a decode in flight was asked for.
    pub asked: Option<(u32, u32)>,
    /// The decoder refused it; its words, cleaned.
    pub failed: Option<String>,
}

impl<F> Entry<F> {
    /// Its own size as shown, turned.
    pub fn natural_turned(&self) -> Option<(u32, u32)> {
        self.natural.map(|(w, h)| if self.quarters % 2 == 1 { (h, w) } else { (w, h) })
    }
}

/// One request for the decoder: the box is for the unturned picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Want {
    pub id: u64,
    pub index: usize,
    pub max_width: u32,
    pub max_height: u32,
}

/// What the decoder sent back for one picture.
#[derive(Debug)]
pub struct Answer {
    pub pixels: Pixels,
    pub natural: (u32, u32),
}

/// The pictures opened in this window, which one is shown and how.
#[derive(Debug)]
pub struct Viewer<F> {
    entries: VecDeque<Entry<F>>,
    current: usize,
    next_id: u64,
    pub zoom: Zoom,
    /// Bumped on any change the window draws.
    pub generation: u64,
}

impl<F> Default for Viewer<F> {
    fn default() -> Self {
        Viewer { entries: VecDeque::new(), current: 0, next_id: 1, zoom: Zoom::Fit, generation: 0 }
    }
}

impl<F> Viewer<F> {
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn index(&self) -> usize {
        self.current
    }
    pub fn current(&self) -> Option<&Entry<F>> {
        self.entries.get(self.current)
    }
    pub fn entry(&self, i: usize) -> Option<&Entry<F>> {
        self.entries.get(i)
    }
    pub fn position(&self, id: u64) -> Option<usize> {
        self.entries.iter().position(|e| e.id == id)
    }

    /// Add a picture the person opened and show it. Past [`MAX_PICTURES`]
    /// the oldest goes. Returns its id.
    pub fn open(&mut self, name: String, mime: String, file: F) -> u64 {
        if self.entries.len() >= MAX_PICTURES {
            self.entries.pop_front();
        }
        let id = self.next_id;
        self.next_id += 1;
        self.entries.push_back(Entry { id, name, mime, file, quarters: 0, natural: None, pixels: None, asked: None, failed: None });
        self.current = self.entries.len() - 1;
        self.zoom = Zoom::Fit;
        self.let_go();
        self.bump();
        id
    }

    pub fn go(&mut self, by: isize) -> bool {
        let n = self.entries.len();
        if n < 2 {
            return false;
        }
        let i = (self.current as isize + by).rem_euclid(n as isize) as usize;
        if i == self.current {
            return false;
        }
        self.current = i;
        self.zoom = Zoom::Fit;
        self.let_go();
        self.bump();
        true
    }

    pub fn turn(&mut self, quarters: u8) {
        if let Some(e) = self.entries.get_mut(self.current) {
            e.quarters = (e.quarters + quarters) % 4;
            e.pixels = e.pixels.take().map(|p| p.turned(quarters));
            self.bump();
        }
    }

    pub fn set_zoom(&mut self, z: Zoom) {
        let z = match z {
            Zoom::Scale(s) => Zoom::Scale(clamp_zoom(s)),
            f => f,
        };
        if z != self.zoom {
            self.zoom = z;
            self.bump();
        }
    }

    /// The ids of the shown entry and its neighbours: the decoder skips a
    /// job for any other.
    pub fn near_ids(&self) -> Vec<u64> {
        self.near().into_iter().filter_map(|i| self.entries.get(i).map(|e| e.id)).collect()
    }

    /// The decodes to start now: the shown picture at the size the screen
    /// needs, then its neighbours fitted, each marked as asked. A picture
    /// with a decode in flight, or that failed, is not asked again.
    pub fn want(&mut self, screen: Screen) -> Vec<Want> {
        let (zoom, current) = (self.zoom, self.current);
        let mut out = Vec::new();
        for i in self.near() {
            let Some(e) = self.entries.get_mut(i) else { continue };
            if e.asked.is_some() || e.failed.is_some() {
                continue;
            }
            let odd = e.quarters % 2 == 1;
            let swap = |(a, b): (u32, u32)| if odd { (b, a) } else { (a, b) };
            // Work in the turned picture's terms (what the screen shows),
            // then turn the box back for the decoder.
            let need = match e.natural_turned() {
                Some((w, h)) => needed_box(w, h, if i == current { zoom } else { Zoom::Fit }, screen),
                None => screen.fit_box(),
            };
            let have = e.pixels.as_ref().map(|p| (p.width, p.height));
            let at_natural = matches!((have, e.natural_turned()), (Some(h), Some(n)) if h.0 >= n.0 || h.1 >= n.1);
            if have.is_some_and(|h| at_natural || enough(h, need)) {
                continue;
            }
            let ask = swap(need);
            e.asked = Some(ask);
            out.push(Want { id: e.id, index: i, max_width: ask.0, max_height: ask.1 });
        }
        out
    }

    /// What came back for picture `id`. Ignored when it is no longer on
    /// the list.
    pub fn decoded(&mut self, id: u64, got: Result<Answer, String>) {
        let Some(i) = self.position(id) else { return };
        let e = &mut self.entries[i];
        e.asked = None;
        match got {
            Ok(a) => {
                e.natural = Some(a.natural);
                // A smaller answer (asked before a zoom out) never replaces
                // sharper pixels of the shown picture.
                let area = |w: u32, h: u32| w as u64 * h as u64;
                let keep_old = i == self.current && e.pixels.as_ref().is_some_and(|p| area(p.width, p.height) > area(a.pixels.width, a.pixels.height));
                if !keep_old {
                    e.pixels = Some(a.pixels.turned(e.quarters));
                }
                e.failed = None;
            }
            Err(why) => {
                // A larger decode that failed leaves the smaller one shown.
                if e.pixels.is_none() {
                    e.failed = Some(clean_words(&why));
                }
            }
        }
        self.let_go();
        self.bump();
    }

    /// The decoder passed over picture `id` (no longer near): ask again
    /// when it is.
    pub fn skipped(&mut self, id: u64) {
        if let Some(i) = self.position(id) {
            self.entries[i].asked = None;
        }
    }

    /// Pictures far from the one shown let go of their pixels, so at most
    /// [`MAX_DECODED`] are held.
    fn let_go(&mut self) {
        let near = self.near();
        for (j, e) in self.entries.iter_mut().enumerate() {
            if !near.contains(&j) {
                e.pixels = None;
            }
        }
    }

    /// The shown entry and its neighbours, at most [`MAX_DECODED`].
    fn near(&self) -> Vec<usize> {
        let n = self.entries.len();
        if n == 0 {
            return Vec::new();
        }
        let mut v = vec![self.current];
        for i in [self.current + 1, self.current + n - 1] {
            let i = i % n;
            if !v.contains(&i) && v.len() < MAX_DECODED {
                v.push(i);
            }
        }
        v
    }

    fn bump(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    /// The status bar's words: "2 of 5 · 4032 × 3024 · JPEG image".
    pub fn status(&self) -> String {
        let Some(e) = self.current() else { return "No picture".into() };
        let mut parts = Vec::new();
        if self.entries.len() > 1 {
            parts.push(format!("{} of {}", self.current + 1, self.entries.len()));
        }
        match (&e.failed, e.natural_turned()) {
            (Some(_), _) => parts.push("Can't be shown".into()),
            (None, Some((w, h))) => parts.push(format!("{w} × {h}")),
            (None, None) => parts.push("Opening…".into()),
        }
        parts.push(kind_words(&e.mime).into());
        if e.quarters != 0 {
            parts.push(format!("turned {}°", u32::from(e.quarters) * 90));
        }
        parts.join(" · ")
    }
}

/// The words for a picture type, as the status bar says them.
pub fn kind_words(mime: &str) -> &'static str {
    match mime {
        "image/png" => "PNG image",
        "image/jpeg" => "JPEG image",
        "image/gif" => "GIF image",
        "image/webp" => "WebP image",
        "image/svg+xml" => "SVG image",
        _ => "Picture",
    }
}

/// The type of a file named `name` with first bytes `head`, for a picture
/// opened from the command line (in a workspace); Files says it otherwise.
pub fn sniff(name: &str, head: &[u8]) -> &'static str {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if head.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        "image/gif"
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        "image/webp"
    } else if name.to_ascii_lowercase().ends_with(".svg") {
        "image/svg+xml"
    } else {
        "application/octet-stream"
    }
}

/// What a key press asks for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    Previous,
    Next,
    ZoomIn,
    ZoomOut,
    /// Ctrl+0: one picture pixel per point.
    ActualSize,
    /// Ctrl+9: as large as fits.
    Fit,
    SetZoom(f64),
    TurnLeft,
    TurnRight,
}

/// The keys: Left/Right, Ctrl+= Ctrl+- Ctrl+0 Ctrl+9, R and Shift+R.
pub fn key_action(ev: &pergola::event::Event) -> Option<Action> {
    use pergola::event::{Event, Key};
    let Event::Key { kind, key, modifiers: m, chars } = ev else { return None };
    if !kind.pressed() {
        return None;
    }
    let primary = m.ctrl || m.meta;
    match key {
        Key::Left | Key::PageUp if !primary && !m.alt => return Some(Action::Previous),
        Key::Right | Key::PageDown if !primary && !m.alt => return Some(Action::Next),
        Key::Char if primary && !m.alt => {
            return match chars.as_str() {
                "=" | "+" => Some(Action::ZoomIn),
                "-" | "_" => Some(Action::ZoomOut),
                "0" => Some(Action::ActualSize),
                "9" => Some(Action::Fit),
                _ => None,
            }
        }
        Key::Char if !primary && !m.alt => {
            return match chars.as_str() {
                "r" if !m.shift => Some(Action::TurnRight),
                "R" => Some(Action::TurnLeft),
                _ => None,
            }
        }
        _ => {}
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use pergola::event::{Event, Key, KeyEventKind, Modifiers};

    const SCREEN: Screen = Screen { w: 1000.0, h: 600.0, density: 1.0 };

    fn px(w: u32, h: u32) -> Pixels {
        let mut v = Vec::new();
        for i in 0..w * h {
            v.extend_from_slice(&[i as u8, (i >> 8) as u8, 7, 255]);
        }
        Pixels::new(w, h, v).unwrap()
    }

    fn at(p: &Pixels, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * p.width() + x) * 4) as usize;
        p.rgba()[i..i + 4].try_into().unwrap()
    }

    fn answer(w: u32, h: u32, nw: u32, nh: u32) -> Result<Answer, String> {
        Ok(Answer { pixels: px(w, h), natural: (nw, nh) })
    }

    #[test]
    fn pixels_must_be_their_size() {
        assert!(Pixels::new(2, 2, vec![0; 16]).is_some());
        assert!(Pixels::new(2, 2, vec![0; 15]).is_none());
        assert!(Pixels::new(0, 2, vec![]).is_none());
        assert!(Pixels::new(DECODE_SIDE + 1, 1, vec![0; (DECODE_SIDE as usize + 1) * 4]).is_none());
    }

    #[test]
    fn a_turn_moves_each_pixel() {
        // 3 wide, 2 high: pixel i at (i % 3, i / 3).
        let p = px(3, 2);
        let r = p.clone().turned(1);
        assert_eq!((r.width(), r.height()), (2, 3));
        // Clockwise: the top-left goes to the top-right.
        assert_eq!(at(&r, 1, 0), at(&p, 0, 0));
        // The bottom-left goes to the top-left.
        assert_eq!(at(&r, 0, 0), at(&p, 0, 1));
        let h = p.clone().turned(2);
        assert_eq!(at(&h, 0, 0), at(&p, 2, 1));
        let l = p.clone().turned(3);
        assert_eq!(at(&l, 0, 2), at(&p, 0, 0));
        assert_eq!(p.clone().turned(1).turned(3), p);
        assert_eq!(p.clone().turned(4), p);
    }

    #[test]
    fn tiles_cover_the_pixels_and_stay_small() {
        let p = px(TILE + 5, 3);
        let t = p.tiles();
        assert_eq!(t.len(), 2);
        assert_eq!((t[0].x, t[0].width, t[1].x, t[1].width), (0, TILE, TILE, 5));
        // The second tile's first pixel is the picture's pixel at (TILE, 0),
        // and its second row starts at (TILE, 1).
        assert_eq!(&t[1].rgba[..4], &at(&p, TILE, 0));
        assert_eq!(&t[1].rgba[20..24], &at(&p, TILE, 1));
        let big = Pixels::new(4096, 2048, vec![0; 4096 * 2048 * 4]).unwrap();
        let tiles = big.tiles();
        assert_eq!(tiles.len(), 8);
        assert!(tiles.iter().all(|t| t.rgba.len() <= 4 << 20 && t.rgba.len() == (t.width * t.height * 4) as usize));
    }

    #[test]
    fn fit_never_enlarges_and_small_pictures_sit_in_the_middle() {
        let pl = place(4000, 3000, Zoom::Fit, 1000.0, 600.0);
        assert!((pl.scale - 0.2).abs() < 1e-9);
        assert_eq!((pl.w, pl.h), (800.0, 600.0));
        assert_eq!((pl.x, pl.y), (100.0, 0.0));
        let small = place(100, 50, Zoom::Fit, 1000.0, 600.0);
        assert_eq!(small.scale, 1.0);
        assert_eq!((small.x, small.y), (450.0, 275.0));
        assert_eq!((small.content_w, small.content_h), (1000.0, 600.0));
        let big = place(100, 50, Zoom::Scale(20.0), 1000.0, 600.0);
        assert_eq!(big.scale, ZOOM_MAX);
        let bigger = place(400, 200, Zoom::Scale(4.0), 1000.0, 600.0);
        assert_eq!((bigger.content_w, bigger.content_h, bigger.x), (1600.0, 800.0, 0.0));
        assert_eq!(fit_scale(0, 10, 10.0, 10.0), 1.0);
        assert_eq!(clamp_zoom(f64::NAN), 1.0);
        // A very wide picture still fits, below the least zoom step.
        let wide = place(100_000, 100, Zoom::Fit, 1000.0, 600.0);
        assert!(wide.w <= 1000.0);
    }

    #[test]
    fn boxes_follow_the_screen_not_the_file() {
        // A 12 MP photo fitted on a 1000 × 600 screen: 800 × 600.
        assert_eq!(needed_box(4000, 3000, Zoom::Fit, SCREEN), (800, 600));
        // Twice the density, twice the pixels.
        assert_eq!(needed_box(4000, 3000, Zoom::Fit, Screen { density: 2.0, ..SCREEN }), (1600, 1200));
        // Actual size wants it all, but no more than 8 Mpx.
        let (w, h) = needed_box(4000, 3000, Zoom::Scale(1.0), SCREEN);
        assert!(w as u64 * h as u64 <= MAX_DECODED_PIXELS && w > 3000, "{w}x{h}");
        // Never more than the picture has.
        assert_eq!(needed_box(300, 200, Zoom::Scale(4.0), SCREEN), (300, 200));
        assert_eq!(SCREEN.fit_box(), (1000, 600));
        assert_eq!(capped(10_000, 10), (4096, 4));
        assert!(enough((799, 600), (800, 600)));
        assert!(!enough((400, 300), (800, 600)));
    }

    #[test]
    fn zoom_steps() {
        assert_eq!(step_zoom(1.0, 1), 1.25);
        assert_eq!(step_zoom(1.0, -1), 0.75);
        assert_eq!(step_zoom(0.2, -1), 0.17);
        assert_eq!(step_zoom(ZOOM_MAX, 1), ZOOM_MAX);
        assert_eq!(step_zoom(ZOOM_MIN, -1), ZOOM_MIN);
    }

    #[test]
    fn zooming_keeps_the_middle() {
        assert_eq!(keep_centre(250.0, 500.0, 1000.0, 2000.0), 750.0);
        assert_eq!(keep_centre(0.0, 500.0, 1000.0, 400.0), 0.0);
        assert_eq!(keep_centre(10.0, 500.0, 0.0, 400.0), 0.0);
    }

    #[test]
    fn first_fitted_then_sharper_when_zoomed() {
        let mut v: Viewer<()> = Viewer::default();
        let id = v.open("p.jpg".into(), "image/jpeg".into(), ());
        assert_eq!(v.status(), "Opening… · JPEG image");
        let w = v.want(SCREEN);
        assert_eq!(w, vec![Want { id, index: 0, max_width: 1000, max_height: 600 }]);
        // In flight: not asked again.
        assert!(v.want(SCREEN).is_empty());
        v.decoded(id, answer(800, 600, 4000, 3000));
        assert_eq!(v.status(), "4000 × 3000 · JPEG image");
        // Fitted pixels are enough while fitted.
        assert!(v.want(SCREEN).is_empty());
        v.set_zoom(Zoom::Scale(0.5));
        let w = v.want(SCREEN);
        assert_eq!((w[0].max_width, w[0].max_height), (2000, 1500));
        v.decoded(id, answer(2000, 1500, 4000, 3000));
        assert_eq!(v.current().unwrap().pixels.as_ref().unwrap().width(), 2000);
        // Back to fit: the sharper pixels serve; nothing is asked.
        v.set_zoom(Zoom::Fit);
        assert!(v.want(SCREEN).is_empty());
        // A late smaller answer doesn't replace them.
        v.decoded(id, answer(800, 600, 4000, 3000));
        assert_eq!(v.current().unwrap().pixels.as_ref().unwrap().width(), 2000);
    }

    #[test]
    fn a_picture_at_its_own_size_is_never_asked_again() {
        let mut v: Viewer<()> = Viewer::default();
        let id = v.open("s.png".into(), "image/png".into(), ());
        v.want(SCREEN);
        v.decoded(id, answer(300, 200, 300, 200));
        v.set_zoom(Zoom::Scale(8.0));
        assert!(v.want(SCREEN).is_empty());
    }

    #[test]
    fn answers_go_by_id_even_as_the_list_shifts() {
        let mut v: Viewer<usize> = Viewer::default();
        for i in 0..MAX_PICTURES {
            v.open("IMG_0001.JPG".into(), "image/jpeg".into(), i);
        }
        let asked = v.want(SCREEN);
        assert_eq!(asked.len(), 3);
        // One more, same name: the list shifts by one; the answers still land.
        v.open("IMG_0001.JPG".into(), "image/jpeg".into(), 99);
        for a in &asked {
            v.decoded(a.id, answer(10, 10, 10, 10));
        }
        // The one shown before is now the shown one's neighbour, decoded,
        // and nothing is left in flight for it.
        let before = v.entry(MAX_PICTURES - 2).unwrap();
        assert_eq!(before.id, asked[0].id);
        assert!(before.pixels.is_some() && before.asked.is_none());
        // The new one is asked for.
        assert!(v.want(SCREEN).iter().any(|w| w.index == MAX_PICTURES - 1));
        // A dropped picture's answer is ignored.
        v.decoded(1, answer(1, 1, 1, 1));
        assert_eq!(v.len(), MAX_PICTURES);
        assert_eq!(v.entry(0).unwrap().file, 1);
    }

    #[test]
    fn a_skipped_picture_is_asked_again_and_far_ones_let_go() {
        let mut v: Viewer<()> = Viewer::default();
        let ids: Vec<u64> = (0..5).map(|i| v.open(format!("{i}"), "image/png".into(), ())).collect();
        let w = v.want(SCREEN);
        assert_eq!(w.iter().map(|w| w.index).collect::<Vec<_>>(), vec![4, 0, 3]);
        for w in &w {
            v.decoded(w.id, answer(10, 10, 10, 10));
        }
        v.go(-2);
        assert_eq!(v.near_ids(), vec![ids[2], ids[3], ids[1]]);
        assert!(v.entry(4).unwrap().pixels.is_none());
        assert!(v.entry(0).unwrap().pixels.is_none());
        let w = v.want(SCREEN);
        assert_eq!(w.iter().map(|w| w.index).collect::<Vec<_>>(), vec![2, 1]);
        v.skipped(w[0].id);
        assert_eq!(v.want(SCREEN).len(), 1);
    }

    #[test]
    fn a_failure_is_cleaned_and_bounded() {
        let mut v: Viewer<()> = Viewer::default();
        let id = v.open("x.png".into(), "image/png".into(), ());
        v.want(SCREEN);
        v.decoded(id, Err(format!("bad\u{1b}[2J{}", "y".repeat(1000))));
        let why = v.current().unwrap().failed.clone().unwrap();
        assert!(!why.contains('\u{1b}'));
        assert_eq!(why.chars().count(), MAX_WORDS + 1);
        assert_eq!(v.status(), "Can't be shown · PNG image");
        // Not asked again.
        assert!(v.want(SCREEN).is_empty());
        assert_eq!(clean_words("short"), "short");
        assert_eq!(clean_words("evil\u{202E}gnp.exe"), "evilgnp.exe", "bidi controls dropped");
    }

    #[test]
    fn a_turn_is_kept_and_the_box_turns_with_it() {
        let mut v: Viewer<()> = Viewer::default();
        let id = v.open("a.jpg".into(), "image/jpeg".into(), ());
        v.turn(1);
        // Unknown size, turned: the screen's box, turned back for the decoder.
        let w = v.want(SCREEN);
        assert_eq!((w[0].max_width, w[0].max_height), (600, 1000));
        v.decoded(id, answer(3, 2, 3, 2));
        let p = v.current().unwrap().pixels.as_ref().unwrap();
        assert_eq!((p.width(), p.height()), (2, 3));
        assert_eq!(v.status(), "2 × 3 · JPEG image · turned 90°");
        v.turn(3);
        assert_eq!(v.status(), "3 × 2 · JPEG image");
    }

    #[test]
    fn keys() {
        let k = |key: Key, chars: &str, m: Modifiers| key_action(&Event::Key { kind: KeyEventKind::Down, key, modifiers: m, chars: chars.into() });
        let none = Modifiers::default();
        let ctrl = Modifiers { ctrl: true, ..none };
        let shift = Modifiers { shift: true, ..none };
        assert_eq!(k(Key::Left, "", none), Some(Action::Previous));
        assert_eq!(k(Key::Right, "", none), Some(Action::Next));
        assert_eq!(k(Key::Char, "=", ctrl), Some(Action::ZoomIn));
        assert_eq!(k(Key::Char, "-", ctrl), Some(Action::ZoomOut));
        assert_eq!(k(Key::Char, "0", ctrl), Some(Action::ActualSize));
        assert_eq!(k(Key::Char, "9", ctrl), Some(Action::Fit));
        assert_eq!(k(Key::Char, "r", none), Some(Action::TurnRight));
        assert_eq!(k(Key::Char, "R", shift), Some(Action::TurnLeft));
        assert_eq!(k(Key::Char, "x", none), None);
        assert_eq!(k(Key::Left, "", ctrl), None);
        let up = Event::Key { kind: KeyEventKind::Up, key: Key::Left, modifiers: none, chars: String::new() };
        assert_eq!(key_action(&up), None);
    }

    #[test]
    fn sniffing_a_command_line_picture() {
        assert_eq!(sniff("a", b"\x89PNG\r\n\x1a\n...."), "image/png");
        assert_eq!(sniff("a", b"\xff\xd8\xff\xe0"), "image/jpeg");
        assert_eq!(sniff("a", b"GIF89a"), "image/gif");
        assert_eq!(sniff("a", b"RIFF\0\0\0\0WEBPVP8 "), "image/webp");
        assert_eq!(sniff("A.SVG", b"<?xml"), "image/svg+xml");
        assert_eq!(sniff("a.txt", b"hello"), "application/octet-stream");
    }
}
