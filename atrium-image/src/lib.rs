//! Image's model (docs/spec/image-viewer.md): the pictures opened in this
//! window, which one is shown, how big, and which way up. No window, no
//! decoder, no files here, so all of it is tested on the host.
//!
//! The pixels kept here come only from the system's image decoder through
//! `atrium_assets`, which has already checked that each answer fits the box
//! asked for and is exactly width × height × 4 bytes ([`Pixels::new`]
//! checks again, since the turn and the cache rely on it).

use std::collections::VecDeque;

pub mod ui;

/// The box every picture is decoded into: the decoder's own largest
/// (`atrium_assets::MAX_SIDE`). A picture larger than this is reduced to it.
pub const DECODE_SIDE: u32 = 4096;

/// Most pictures one window keeps on its list. Opening one more drops the
/// oldest, and with it its descriptor.
pub const MAX_PICTURES: usize = 64;

/// Most decoded pictures held at once (64 MiB each at the largest box): the
/// one shown and its neighbours.
pub const MAX_DECODED: usize = 3;

/// The zoom steps Zoom In and Zoom Out move between.
pub const ZOOM_STEPS: [f64; 16] = [0.05, 0.1, 0.17, 0.25, 0.33, 0.5, 0.67, 0.75, 1.0, 1.25, 1.5, 2.0, 3.0, 4.0, 6.0, 8.0];
pub const ZOOM_MIN: f64 = ZOOM_STEPS[0];
pub const ZOOM_MAX: f64 = ZOOM_STEPS[ZOOM_STEPS.len() - 1];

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
    pub fn into_parts(self) -> (u32, u32, Vec<u8>) {
        (self.width, self.height, self.rgba)
    }

    /// Turned clockwise by `quarters` quarter turns.
    pub fn turned(&self, quarters: u8) -> Pixels {
        let q = quarters % 4;
        if q == 0 {
            return self.clone();
        }
        let (w, h) = (self.width as usize, self.height as usize);
        let (nw, nh) = if q % 2 == 1 { (h, w) } else { (w, h) };
        let mut out = vec![0u8; self.rgba.len()];
        for y in 0..h {
            for x in 0..w {
                let (nx, ny) = match q {
                    1 => (h - 1 - y, x),
                    2 => (w - 1 - x, h - 1 - y),
                    _ => (y, w - 1 - x),
                };
                let s = (y * w + x) * 4;
                let d = (ny * nw + nx) * 4;
                out[d..d + 4].copy_from_slice(&self.rgba[s..s + 4]);
            }
        }
        // nw, nh are the sides swapped or not; both were checked by `new`.
        Pixels { width: nw as u32, height: nh as u32, rgba: out }
    }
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
    /// The scale in effect (points per pixel).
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
    s.clamp(ZOOM_MIN, 1.0)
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

/// One picture on the list.
#[derive(Debug)]
pub struct Entry<F> {
    pub name: String,
    pub mime: String,
    /// The descriptor, kept so the picture can be decoded again after it
    /// leaves the cache.
    pub file: F,
    /// Quarter turns clockwise, for this window only.
    pub quarters: u8,
    pub state: State,
}

#[derive(Debug, Clone, PartialEq)]
pub enum State {
    /// Not decoded, or dropped from the cache.
    Waiting,
    /// Sent to the decoder.
    Decoding,
    Shown(Pixels),
    /// The decoder refused it; its words.
    Failed(String),
}

/// The pictures opened in this window, which one is shown and how.
#[derive(Debug)]
pub struct Viewer<F> {
    entries: VecDeque<Entry<F>>,
    current: usize,
    pub zoom: Zoom,
    /// Bumped on any change the window draws.
    pub generation: u64,
}

impl<F> Default for Viewer<F> {
    fn default() -> Self {
        Viewer { entries: VecDeque::new(), current: 0, zoom: Zoom::Fit, generation: 0 }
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

    /// Add a picture the person opened and show it. Past [`MAX_PICTURES`]
    /// the oldest goes.
    pub fn open(&mut self, name: String, mime: String, file: F) {
        if self.entries.len() >= MAX_PICTURES {
            self.entries.pop_front();
        }
        self.entries.push_back(Entry { name, mime, file, quarters: 0, state: State::Waiting });
        self.current = self.entries.len() - 1;
        self.zoom = Zoom::Fit;
        self.bump();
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
        self.bump();
        true
    }

    pub fn turn(&mut self, quarters: u8) {
        if let Some(e) = self.entries.get_mut(self.current) {
            e.quarters = (e.quarters + quarters) % 4;
            if let State::Shown(p) = &e.state {
                e.state = State::Shown(p.turned(quarters));
            }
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

    /// The entries to decode now: the one shown first, then its neighbours,
    /// each marked [`State::Decoding`].
    pub fn want(&mut self) -> Vec<usize> {
        let mut out = Vec::new();
        for i in self.near() {
            if let Some(e) = self.entries.get_mut(i) {
                if e.state == State::Waiting {
                    e.state = State::Decoding;
                    out.push(i);
                }
            }
        }
        out
    }

    /// What came back for entry `i`, which must still be the descriptor it
    /// was asked for (`name` matches). Pictures far from the one shown are
    /// dropped back to [`State::Waiting`] so at most [`MAX_DECODED`] stay.
    pub fn decoded(&mut self, i: usize, name: &str, got: Result<Pixels, String>) {
        let Some(e) = self.entries.get_mut(i) else { return };
        if e.name != name || e.state != State::Decoding {
            return;
        }
        e.state = match got {
            Ok(p) => State::Shown(p.turned(e.quarters)),
            Err(why) => State::Failed(why),
        };
        let near = self.near();
        for (j, e) in self.entries.iter_mut().enumerate() {
            if matches!(e.state, State::Shown(_)) && !near.contains(&j) {
                e.state = State::Waiting;
            }
        }
        self.bump();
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
        match &e.state {
            State::Shown(p) => {
                let mut s = format!("{} × {}", p.width, p.height);
                if p.width == DECODE_SIDE || p.height == DECODE_SIDE {
                    s.push_str(" (reduced)");
                }
                parts.push(s);
            }
            State::Waiting | State::Decoding => parts.push("Opening…".into()),
            State::Failed(_) => parts.push("Can't be shown".into()),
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
        let r = p.turned(1);
        assert_eq!((r.width(), r.height()), (2, 3));
        // Clockwise: the top-left goes to the top-right.
        assert_eq!(at(&r, 1, 0), at(&p, 0, 0));
        // The bottom-left goes to the top-left.
        assert_eq!(at(&r, 0, 0), at(&p, 0, 1));
        let h = p.turned(2);
        assert_eq!(at(&h, 0, 0), at(&p, 2, 1));
        let l = p.turned(3);
        assert_eq!(at(&l, 0, 2), at(&p, 0, 0));
        assert_eq!(p.turned(1).turned(3), p);
        assert_eq!(p.turned(4), p);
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
        assert_eq!((big.content_w, big.content_h), (1000.0, 600.0));
        let bigger = place(400, 200, Zoom::Scale(4.0), 1000.0, 600.0);
        assert_eq!((bigger.content_w, bigger.content_h, bigger.x), (1600.0, 800.0, 0.0));
        assert_eq!(fit_scale(0, 10, 10.0, 10.0), 1.0);
        assert_eq!(clamp_zoom(f64::NAN), 1.0);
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
        // Middle of a 500-long view at offset 250 is 500 of 1000; doubled it is 1000 of 2000.
        assert_eq!(keep_centre(250.0, 500.0, 1000.0, 2000.0), 750.0);
        assert_eq!(keep_centre(0.0, 500.0, 1000.0, 400.0), 0.0);
        assert_eq!(keep_centre(10.0, 500.0, 0.0, 400.0), 0.0);
    }

    #[test]
    fn a_list_of_pictures_with_a_bounded_cache() {
        let mut v: Viewer<u32> = Viewer::default();
        assert_eq!(v.status(), "No picture");
        for i in 0..5 {
            v.open(format!("p{i}.png"), "image/png".into(), i);
        }
        assert_eq!(v.index(), 4);
        // The shown one first, then the next (wrapping) and the previous.
        assert_eq!(v.want(), vec![4, 0, 3]);
        assert!(v.want().is_empty());
        v.decoded(4, "p4.png", Ok(px(4, 2)));
        v.decoded(0, "p0.png", Ok(px(4, 2)));
        v.decoded(3, "p3.png", Err("not a picture".into()));
        assert_eq!(v.status(), "5 of 5 · 4 × 2 · PNG image");
        // Moving on drops what is no longer near.
        v.go(-2);
        assert_eq!(v.index(), 2);
        assert_eq!(v.want(), vec![2, 1]);
        v.decoded(2, "p2.png", Ok(px(1, 1)));
        let shown = (0..5).filter(|&i| matches!(v.entry(i).unwrap().state, State::Shown(_))).count();
        assert!(shown <= MAX_DECODED);
        assert_eq!(v.entry(4).unwrap().state, State::Waiting);
        // An answer for a descriptor that is not the one asked for is ignored.
        v.decoded(1, "other.png", Ok(px(1, 1)));
        assert_eq!(v.entry(1).unwrap().state, State::Decoding);
    }

    #[test]
    fn the_list_is_bounded() {
        let mut v: Viewer<usize> = Viewer::default();
        for i in 0..MAX_PICTURES + 3 {
            v.open(format!("{i}"), "image/gif".into(), i);
        }
        assert_eq!(v.len(), MAX_PICTURES);
        assert_eq!(v.entry(0).unwrap().file, 3);
    }

    #[test]
    fn a_turn_is_kept_across_decodes() {
        let mut v: Viewer<()> = Viewer::default();
        v.open("a.jpg".into(), "image/jpeg".into(), ());
        v.turn(1);
        assert_eq!(v.want(), vec![0]);
        v.decoded(0, "a.jpg", Ok(px(3, 2)));
        match &v.current().unwrap().state {
            State::Shown(p) => assert_eq!((p.width(), p.height()), (2, 3)),
            s => panic!("{s:?}"),
        }
        assert_eq!(v.status(), "2 × 3 · JPEG image · turned 90°");
        v.turn(3);
        assert!(v.status().ends_with("JPEG image"));
    }

    #[test]
    fn a_reduced_picture_says_so() {
        let mut v: Viewer<()> = Viewer::default();
        v.open("big.png".into(), "image/png".into(), ());
        v.want();
        v.decoded(0, "big.png", Ok(Pixels::new(DECODE_SIDE, 1, vec![0; DECODE_SIDE as usize * 4]).unwrap()));
        assert!(v.status().contains("(reduced)"));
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
