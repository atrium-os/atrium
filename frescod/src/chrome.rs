//! Trusted chrome (F4d, docs/spec/fresco-f4-split.md; threat model §2.5.2):
//! a scene frescod builds itself, from its own state, composed above every
//! window. No client and no renderer contributes to it, so an app cannot
//! draw over it or fake it.
//!
//! Two parts, both for the focused window only:
//!
//! - **the strip**: the top [`STRIP_PT`] points of the screen, opaque and
//!   always the top layer, so no app pixel ever shows there. It names the
//!   focused window's origin, when the Navigator set one over the chrome
//!   channel. An app can paint a look-alike anywhere in its own window, but
//!   never in the strip, so "what the strip says" is the one thing a user
//!   can rely on (the browser's line of death, held by the compositor).
//! - **a focus ring** just inside the focused window's edge, so the strip's
//!   claim is tied to a window on screen.
//!
//! Under each panel an app hangs from the bar by the bar's grant
//! (forum-status-items.md §4) it draws a tab naming the app, from the
//! launch registry: the app draws the panel, but not who it says it is.
//!
//! It also frames each credential slot that is fit to fill right now
//! (arca-autofill.md §5): a ring and a key tab no app or Arca draws, so a
//! look-alike field drawn by an app has none.
//!
//! Clicks on chrome pixels go to the WM, never to a window under them.
//!
//! Text is IBM Plex Mono, rasterized at build time (build.rs) for exactly
//! the characters an origin may hold (`fresco_split::chrome::origin_char`):
//! frescod parses no font file, and a look-alike letter has no glyph.
//!
//! Sizes are in points, drawn at the scale of the monitor at the desktop's
//! origin ([`Px`], resolution-independence.md §8): the strip is 24 pt, so
//! it is as tall on a 4K monitor at 2.0 as on a 1080p one at 1.0, and its
//! text is rasterized for that scale.

use fresco_scene_server::window::CHROME_LAYER;
use fresco_vulkan::SceneNode;

use crate::pack::WindowFrame;

/// The chrome layer's id: reserved, never a window's.
pub const CHROME_ID: u32 = CHROME_LAYER as u32;

const PAD: i32 = 4;
const RING: i32 = 2;

/// The scale the chrome draws at: sizes below are points, turned into
/// device pixels here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Px {
    pub scale_milli: u32,
}

impl Px {
    pub const ONE: Px = Px { scale_milli: 1000 };

    pub fn new(scale_milli: u32) -> Self {
        Px { scale_milli: scale_milli.clamp(500, 4000) }
    }

    /// `pt` in device pixels, rounded; a size that is not 0 stays at least 1.
    pub fn p(self, pt: i32) -> i32 {
        let v = (i64::from(pt) * i64::from(self.scale_milli) + 500).div_euclid(1000) as i32;
        if pt > 0 { v.max(1) } else { v }
    }

    /// The glyph table for this scale: the largest not above it.
    fn font(self) -> &'static glyphs::Font {
        glyphs::FONTS.iter().rev().find(|f| f.scale_milli <= self.scale_milli).unwrap_or(&glyphs::FONTS[0])
    }

    /// The strip's height, device pixels.
    pub fn strip(self) -> i32 {
        fresco_protocol::pt_to_device(STRIP_PT as f32, self.scale_milli) as i32
    }
}

/// Focused-window ring and origin tie: Atrium signature Deep Teal (`#0A808C`)
/// in linear sRGB, sitting opposite Arca's gold credential slot (`SLOT_COLOR`)
/// and Navigator's amber live-code island (`ISLAND_COLOR`).
const RING_COLOR: [f32; 4] = [0.00304, 0.21586, 0.26225, 1.0];
const TEXT_COLOR: [f32; 4] = [0.95597, 0.96469, 0.97345, 1.0];

/// The chrome's glyphs: IBM Plex Mono, rasterized by build.rs.
mod glyphs {
    include!(concat!(env!("OUT_DIR"), "/chrome_glyphs.rs"));
}

/// A character's glyph in `font`: left bearing, top above the baseline,
/// size, coverage.
fn glyph(font: &glyphs::Font, c: u8) -> Option<(i32, i32, u32, u32, &'static [u8])> {
    font.glyphs.iter().find(|g| g.0 == c).map(|g| (g.1, g.2, g.3, g.4, g.5))
}

fn rect(x: i32, y: i32, w: i32, h: i32, color: [f32; 4]) -> SceneNode {
    SceneNode { position: [x as f32, y as f32], size: [w as f32, h as f32], color, radius: 0.0, _pad: [0.0; 3] }
}

const SLOT_COLOR: [f32; 4] = [0.95, 0.75, 0.2, 1.0];
const KEY_COLOR: [f32; 4] = [0.1, 0.1, 0.12, 1.0];
/// The key tab's width, left of the slot.
const TAB: i32 = 18;

/// A credential slot's frame: a ring just outside `[x0, y0, x1, y1]` and
/// a tab on its left with a key drawn in it. Returns its bottom edge.
fn slot_frame(out: &mut Vec<SceneNode>, s: Px, [x0, y0, x1, y1]: [i32; 4]) -> i32 {
    let (w, h) = (x1 - x0, y1 - y0);
    let (ring, tab) = (s.p(RING), s.p(TAB));
    out.push(rect(x0 - ring, y0 - ring, w + 2 * ring, ring, SLOT_COLOR));
    out.push(rect(x0 - ring, y1, w + 2 * ring, ring, SLOT_COLOR));
    out.push(rect(x1, y0, ring, h, SLOT_COLOR));
    let tx = x0 - ring - tab;
    out.push(rect(tx, y0 - ring, tab + ring, h + 2 * ring, SLOT_COLOR));
    // The key: a round bow, a shaft and two teeth, centred in the tab.
    let cy = y0 + h / 2;
    let mut bow = rect(tx + s.p(3), cy - s.p(4), s.p(8), s.p(8), KEY_COLOR);
    bow.radius = s.p(4) as f32;
    out.push(bow);
    out.push(rect(tx + s.p(10), cy - s.p(1), s.p(6), s.p(2), KEY_COLOR));
    out.push(rect(tx + s.p(13), cy + s.p(1), s.p(2), s.p(3), KEY_COLOR));
    out.push(rect(tx + s.p(15), cy + s.p(1), s.p(1), s.p(2), KEY_COLOR));
    y1 + ring
}

/// `text` with its line's top at (`x`, `y`), at most `max_w` pixels wide:
/// each glyph's coverage as runs of rects of one (quantized) alpha.
/// Characters without a glyph are not drawn (origins are checked before
/// they get here, so there are none).
fn text(out: &mut Vec<SceneNode>, px: Px, s: &str, x: i32, y: i32, max_w: i32) {
    let font = px.font();
    let base = y + font.ascent;
    for (i, c) in s.bytes().enumerate() {
        let pen = x + i as i32 * font.advance;
        if pen + font.advance > x + max_w {
            break;
        }
        let Some((left, top, w, h, cov)) = glyph(font, c) else { continue };
        let level = |a: u8| (a as u32 + 8) / 17; // 0..=15
        for r in 0..h as usize {
            let row = &cov[r * w as usize..(r + 1) * w as usize];
            let mut col = 0;
            while col < row.len() {
                let l = level(row[col]);
                let start = col;
                while col < row.len() && level(row[col]) == l {
                    col += 1;
                }
                if l == 0 {
                    continue;
                }
                let mut c = TEXT_COLOR;
                c[3] = l as f32 / 15.0;
                out.push(rect(pen + left + start as i32, base - top + r as i32, (col - start) as i32, 1, c));
            }
        }
    }
}

/// Width of `s` in the chrome's font.
fn text_width(px: Px, s: &str) -> i32 {
    s.len() as i32 * px.font().advance
}

/// The text's line height, device pixels.
fn line(px: Px) -> i32 {
    px.font().line
}

/// Height of the compositor's trusted identity strip/capsule, in points.
pub const STRIP_PT: u32 = 24;

/// Height of the unified system top bar (`forum-bar`) when merged with
/// frescod's centered trusted capsule, in points. Matches `shell::BAR_H`.
pub const UNIFIED_BAR_PT: u32 = 38;

/// Width reserved in the center of `forum-bar` for `frescod`'s
/// compositor-sealed trusted capsule, in points.
pub const TRUSTED_SLOT_PT: u32 = 240;

/// Trusted identity strip / capsule fill (`neutral-950` `#0E1114` in linear sRGB).
const STRIP_COLOR: [f32; 4] = [0.00439, 0.00561, 0.00700, 1.0];

/// Screen rectangle `[x0, y0, x1, y1]` (device px) reserved for `frescod`'s
/// centered trusted origin capsule inside the unified `38 pt` top bar.
pub fn trusted_capsule_rect(px: Px, screen_w: u32) -> [i32; 4] {
    let sw = screen_w as i32;
    let bar_h = px.p(UNIFIED_BAR_PT as i32).max(px.strip());
    let cap_h = px.strip().min(bar_h);
    let cy0 = (bar_h - cap_h) / 2;
    let max_frac = (sw * 28 / 100).max(px.p(80));
    let cap_w = px.p(TRUSTED_SLOT_PT as i32).min(max_frac).min(sw - px.p(16)).max(1);
    let cx0 = ((sw - cap_w) / 2).max(0);
    [cx0, cy0, (cx0 + cap_w).min(sw), cy0 + cap_h]
}

/// True when a top-edge shell bar cover (such as `forum-bar`) is present at
/// `y <= 2 pt`, wide across the display, and at least `28 pt` tall, so
/// `frescod` renders its compact centered trusted capsule inside that bar
/// instead of a separate full-width top strip.
pub fn has_unified_bar(px: Px, screen_w: u32, covers: &[[i32; 4]]) -> bool {
    let sw = screen_w as i32;
    let top_tol = px.p(2);
    let min_h = px.p(28);
    covers.iter().any(|&[x0, y0, x1, y1]| {
        y0 <= top_tol && (x1 - x0) >= sw / 2 && (y1 - y0) >= min_h
    })
}

/// The chrome for this frame, on a `screen_w`-wide screen, given the
/// focused window and where each window is (`shown`: id and screen rect,
/// as composed). It is in screen coordinates (a layer at (0, 0)), down to
/// the bottom of the focused window's ring.
///
/// `covers`: the shell's own windows (the bar, its menus, notifications),
/// which stack above every app; the ring is left out where they are, so
/// it does not cut across an open bar menu. No app window is a cover.
///
/// `hosted`: the panels apps hang from the bar (screen rects), the app
/// each is, and whether it opened below its icon; a label in the gap
/// frescod leaves between the icon and the panel names it.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
pub fn build(px: Px, screen_w: u32, focus: Option<u16>, origin: impl Fn(u16) -> Option<String>, note: Option<&str>, shown: &[(u32, [i32; 4])], slots: &[[i32; 4]], covers: &[[i32; 4]], hosted: &[([i32; 4], String, bool)], islands: &[Island]) -> WindowFrame {
    build_with(px, screen_w, focus, origin, note, shown, slots, covers, hosted, islands, None)
}

/// [`build`] with the persona chip (personas.md §7): the focused window's
/// persona and its colour, at the strip's left end before the origin.
/// `None`: no named persona is in use, so no chip.
#[allow(clippy::too_many_arguments)]
pub fn build_with(px: Px, screen_w: u32, focus: Option<u16>, origin: impl Fn(u16) -> Option<String>, note: Option<&str>, shown: &[(u32, [i32; 4])], slots: &[[i32; 4]], covers: &[[i32; 4]], hosted: &[([i32; 4], String, bool)], islands: &[Island], chip: Option<(&str, [u8; 3])>) -> WindowFrame {
    let sw = screen_w as i32;
    let unified = has_unified_bar(px, screen_w, covers);
    let strip = if unified { px.p(UNIFIED_BAR_PT as i32) } else { px.strip() };
    let ring = px.p(RING);
    let mut rects = if unified {
        Vec::new()
    } else {
        vec![rect(0, 0, sw, strip, STRIP_COLOR)]
    };
    let mut bottom = strip;
    for i in islands {
        bottom = bottom.max(island_frame(&mut rects, px, i, strip));
    }
    for (r, name, below) in hosted {
        bottom = bottom.max(hosted_label(&mut rects, px, *r, name, *below));
    }
    for &s in slots {
        bottom = bottom.max(slot_frame(&mut rects, px, s));
    }
    let focused = focus.filter(|&f| f != 0).and_then(|f| shown.iter().find(|(id, _)| *id == f as u32).map(|&(_, r)| (f, r)));
    if let Some((_, [x0, y0, x1, y1])) = focused {
        // The ring clipped to the screen, letting `uncovered` keep it
        // below the bar (`forum-bar`) and any open shell menu.
        let (x0, x1) = (x0.max(0), x1.min(sw));
        let y0 = if unified { y0.max(0) } else { y0.max(strip) };
        let (w, h) = (x1 - x0, y1 - y0);
        if w > 2 * ring && h > 2 * ring {
            let sides = [
                [x0, y0, x1, y0 + ring],
                [x0, y1 - ring, x1, y1],
                [x0, y0 + ring, x0 + ring, y1 - ring],
                [x1 - ring, y0 + ring, x1, y1 - ring],
            ];
            for side in sides {
                for [a, b, c, d] in uncovered(side, covers) {
                    rects.push(rect(a, b, c - a, d - b, RING_COLOR));
                }
            }
            bottom = bottom.max(y1);
        }
    }

    if unified {
        // Compositor-owned `#0E1114` trusted origin capsule centered inside
        // `forum-bar`'s reserved slot, always drawn above `WmRole::Chrome`.
        let [cx0, cy0, cx1, cy1] = trusted_capsule_rect(px, screen_w);
        let cw = cx1 - cx0;
        let ch = cy1 - cy0;
        let seal = px.p(1).max(1);
        let mut outer = rect(cx0, cy0, cw, ch, RING_COLOR);
        outer.radius = px.p(6) as f32;
        rects.push(outer);
        let mut inner = rect(cx0 + seal, cy0 + seal, (cw - 2 * seal).max(1), (ch - 2 * seal).max(1), STRIP_COLOR);
        inner.radius = px.p(5) as f32;
        rects.push(inner);

        let mut tx = cx0 + px.p(2 * PAD);
        let max_x = cx1 - px.p(2 * PAD);
        let text_y = cy0 + (ch - line(px)) / 2;

        if let Some((name, colour)) = chip.filter(|_| focused.is_some()) {
            let ph = ch - 2 * px.p(3);
            let pw = (text_width(px, name) + px.p(4 * PAD)).min((max_x - tx) / 2);
            if pw > px.p(16) && ph > 2 {
                let mut pill = rect(tx, cy0 + px.p(3), pw, ph, rgb(colour));
                pill.radius = ph as f32 / 2.0;
                rects.push(pill);
                text(&mut rects, px, name, tx + px.p(2 * PAD), text_y, pw - px.p(3 * PAD));
                tx += pw + px.p(PAD);
            }
        }
        let orig = focused
            .and_then(|(f, _)| origin(f))
            .filter(|o| !o.is_empty())
            .unwrap_or_else(|| "atrium".to_string());
        rects.push(rect(tx, cy0 + px.p(4), ring, (ch - 2 * px.p(4)).max(2), RING_COLOR));
        tx += ring + px.p(2 * PAD);
        if max_x > tx {
            text(&mut rects, px, &orig, tx, text_y, max_x - tx);
        }
        if let Some(n) = note.filter(|_| focused.is_some()) {
            let nw = text_width(px, n) + px.p(6 * PAD);
            let nx = (sw - px.p(3 * PAD) - nw).max(cx1 + px.p(2 * PAD));
            if nx + px.p(4 * PAD) < sw {
                let mut warn_bg = rect(nx, cy0, (sw - px.p(2 * PAD) - nx).min(nw), ch, STRIP_COLOR);
                warn_bg.radius = px.p(5) as f32;
                rects.push(warn_bg);
                rects.push(rect(nx + px.p(PAD), cy0 + px.p(4), ring, (ch - 2 * px.p(4)).max(2), SLOT_COLOR));
                text(&mut rects, px, n, nx + ring + px.p(3 * PAD), text_y, (sw - px.p(3 * PAD)) - (nx + ring + px.p(3 * PAD)));
            }
        }
    } else if let Some((f, _)) = focused {
        // The persona chip: a pill in the persona's colour with its name.
        let mut left = 0;
        if let Some((name, colour)) = chip {
            let h = strip - 2 * px.p(3);
            let w = text_width(px, name) + px.p(4 * PAD);
            let mut pill = rect(px.p(PAD), px.p(3), w, h, rgb(colour));
            pill.radius = h as f32 / 2.0;
            rects.push(pill);
            text(&mut rects, px, name, px.p(3 * PAD), (strip - line(px)) / 2, w);
            left = w + px.p(PAD);
        }
        if let Some(o) = origin(f).filter(|o| !o.is_empty()) {
            rects.push(rect(left + px.p(PAD), px.p(3), ring, strip - 2 * px.p(3), RING_COLOR)); // ties the text to the ring
            let room = note.map_or(0, |n| text_width(px, n) + px.p(6 * PAD));
            text(&mut rects, px, &o, left + px.p(3 * PAD), (strip - line(px)) / 2, sw - left - px.p(4 * PAD) - room);
        }
        // A note over the focused window (`activation::Notes`, frescod's
        // words), at the strip's right end in the warning colour.
        if let Some(n) = note {
            let w = text_width(px, n);
            let x = (sw - px.p(3 * PAD) - w).max(px.p(3 * PAD));
            rects.push(rect(x - px.p(2 * PAD), px.p(3), ring, strip - 2 * px.p(3), SLOT_COLOR));
            text(&mut rects, px, n, x, (strip - line(px)) / 2, sw - x);
        }
    }
    WindowFrame {
        id: CHROME_ID,
        pos: (0.0, 0.0),
        size: (screen_w, bottom.clamp(strip, i32::MAX) as u32),
        rects,
        ..Default::default()
    }
}

/// The label naming the app whose panel `[x0, y0, x1, y1]` hangs from
/// the bar: a pill in the strip's colours, with the ring's dot, in the gap
/// above the panel (`below`: it opened below its icon) or under it. It
/// covers none of the app's pixels. Returns its bottom edge.
fn hosted_label(out: &mut Vec<SceneNode>, px: Px, [x0, y0, x1, y1]: [i32; 4], name: &str, below: bool) -> i32 {
    let h = px.p(LABEL_H);
    let gap = fresco_protocol::pt_to_device(fresco_scene_server::window::HOSTED_LABEL_GAP, px.scale_milli) as i32;
    let y = if below { y0 - gap + (gap - h) / 2 } else { y1 + (gap - h) / 2 };
    // The dot, a space, the name, the pill's round end.
    let tx = x0 + px.p(PAD + 1 + 6 + 6);
    let w = (tx - x0 + text_width(px, name) + 2 * px.p(PAD)).min((x1 - x0).max(h));
    let mut pill = rect(x0, y, w, h, STRIP_COLOR);
    pill.radius = h as f32 / 2.0;
    out.push(pill);
    let mut dot = rect(x0 + px.p(PAD + 1), y + h / 2 - px.p(3), px.p(6), px.p(6), RING_COLOR);
    dot.radius = px.p(3) as f32;
    out.push(dot);
    text(out, px, name, tx, y + (h - line(px)) / 2, x0 + w - px.p(PAD) - tx);
    y + h
}

/// The label's height.
const LABEL_H: i32 = 20;

/// An island slot as composed (navigator-ui.md §6.3): its screen rect,
/// whether anything above it overlaps it, and its origin if the window's
/// broker named one over the chrome channel.
#[derive(Clone, Debug, PartialEq)]
pub struct Island {
    pub rect: [i32; 4],
    pub covered: bool,
    /// Higher windows in compositor coordinates, including those covering only the tag.
    pub covers: Vec<[i32; 4]>,
    pub can_stop: bool,
    pub origin: Option<String>,
}

impl Island {
    /// What its tag says, in the characters the chrome font draws.
    pub fn tag(&self) -> String {
        match self.origin.as_deref().filter(|o| !o.is_empty()) {
            Some(o) => format!("live code: {o}"),
            None => "live code".into(),
        }
    }
}

/// The island frame's colour: the tier indicator's amber (§6.3).
const ISLAND_COLOR: [f32; 4] = [0.96, 0.62, 0.12, 1.0];
/// A covered island's frame: dashes this long, gaps this long.
const DASH: i32 = 6;
const GAP: i32 = 4;

/// Top-right control inside the visible frame, clear of the trusted strip.
pub fn island_stop_rect(px: Px, [left, top, right, bottom]: [i32; 4]) -> Option<[i32; 4]> {
    let (w, h) = (px.p(44), px.p(LABEL_H));
    let top = top.max(px.strip());
    (right - left >= w && bottom - top >= h).then_some([right - w, top, right, top + h])
}

/// A 1 px frame just outside the island, dashed while it is covered,
/// and its tag in a pill above its top left corner (below it when there
/// is no room above `top`). Returns the bottom edge drawn.
fn island_frame(out: &mut Vec<SceneNode>, px: Px, i: &Island, top: i32) -> i32 {
    let [x0, y0, x1, y1] = i.rect;
    let t = px.p(1);
    let (fx0, fy0, fx1, fy1) = (x0 - t, y0 - t, x1 + t, y1 + t);
    let (dash, gap, label_h) = (px.p(DASH), px.p(GAP), px.p(LABEL_H));
    let mut edge = |a: i32, b: i32, horizontal: bool, at: i32| {
        let side = if horizontal { [a, at, b, at + t] } else { [at, a, at + t, b] };
        for [x, y, r, bottom] in uncovered(side, &i.covers) {
            if !i.covered {
                out.push(rect(x, y, r - x, bottom - y, ISLAND_COLOR));
                continue;
            }
            let (start, end) = if horizontal { (x, r) } else { (y, bottom) };
            // Anchor the pattern to the original edge across occluded spans.
            let mut p = start - (start - a) % (dash + gap);
            while p < end {
                let (lo, hi) = (p.max(start), (p + dash).min(end));
                if lo < hi {
                    out.push(if horizontal { rect(lo, y, hi - lo, bottom - y, ISLAND_COLOR) }
                        else { rect(x, lo, r - x, hi - lo, ISLAND_COLOR) });
                }
                p += dash + gap;
            }
        }
    };
    edge(fx0, fx1, true, fy0);
    edge(fx0, fx1, true, fy1 - t);
    edge(fy0 + t, fy1 - t, false, fx0);
    edge(fy0 + t, fy1 - t, false, fx1 - t);
    if i.can_stop && !i.covered {
        if let Some([x, y, r, b]) = island_stop_rect(px, i.rect) {
            out.push(rect(x, y, r-x, b-y, ISLAND_COLOR));
            text(out, px, "stop", x + px.p(PAD), y + (b-y-line(px))/2, r-x-px.p(PAD));
        }
    }
    let tag = i.tag();
    let w = text_width(px, &tag) + px.p(2 * PAD + 6);
    let above = fy0 - label_h;
    let y = if above >= top { above } else { fy1 };
    if i.covers.iter().any(|&[l, t, r, b]| fx0 < r && l < fx0 + w && y < b && t < y + label_h) {
        return fy1;
    }
    let mut pill = rect(fx0, y, w, label_h, ISLAND_COLOR);
    pill.radius = px.p(3) as f32;
    out.push(pill);
    text(out, px, &tag, fx0 + px.p(PAD + 3), y + (label_h - line(px)) / 2, w - px.p(2 * PAD));
    fy1.max(y + label_h)
}

/// What the label over a granted panel names its app by: the launch
/// registry's id for `uid` (`uid-N` when it has none), in the characters
/// the chrome font draws. The registry is read again every few seconds.
pub fn app_label(uid: u32) -> String {
    registered_app(uid).unwrap_or_else(|| format!("uid-{uid}"))
}

/// Launch-registry app id for `uid`, filtered to origin characters (`None`
/// if `uid` is not in `FRESCOD_APP_REGISTRY`).
pub fn registered_app(uid: u32) -> Option<String> {
    with_registry(uid, |r| r.resolve(uid).map(|(_, app)| {
        app.to_ascii_lowercase().bytes().filter(|&c| fresco_split::chrome::origin_char(c)).map(char::from).collect()
    }))
}

/// Whether the dev build `app` (as [`app_label`] gives it) runs under the
/// debugger: portcullisd keeps a file named for it in [`DEBUGGING_DIR`] while
/// it does (dev-tools.md §7.3). Read again at most every second.
pub fn debugging(app: &str) -> bool {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static SEEN: Mutex<Option<(Instant, Vec<String>)>> = Mutex::new(None);
    let mut g = SEEN.lock().unwrap();
    if g.as_ref().is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(1)) {
        let dir = std::env::var("FRESCOD_DEBUGGING_DIR").unwrap_or_else(|_| DEBUGGING_DIR.into());
        let names = std::fs::read_dir(dir).map(|d| d.flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .map(|n| n.to_ascii_lowercase().bytes().filter(|&c| fresco_split::chrome::origin_char(c)).map(char::from).collect())
            .collect()).unwrap_or_default();
        *g = Some((Instant::now(), names));
    }
    g.as_ref().is_some_and(|(_, n)| n.iter().any(|x| x == app))
}

/// portcullisd's marks for dev builds under the debugger (in the
/// read-only /var/db/atrium frescod already has).
pub const DEBUGGING_DIR: &str = "/var/db/atrium/debugging";

/// `f` on the launch registry, read again every 5 s, and sooner (at most
/// every 200 ms) for a uid it doesn't know: a window composed once, just
/// after its app was registered, must not keep the stale answer.
fn with_registry<T>(uid: u32, f: impl FnOnce(&portcullis_peer::AppRegistry) -> Option<T>) -> Option<T> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static REG: Mutex<Option<(Instant, portcullis_peer::AppRegistry)>> = Mutex::new(None);
    let mut g = REG.lock().unwrap();
    let stale = g.as_ref().is_none_or(|(at, r)| at.elapsed() > Duration::from_secs(5)
        || (r.resolve(uid).is_none() && at.elapsed() > Duration::from_millis(200)));
    if stale {
        let path = std::env::var("FRESCOD_APP_REGISTRY").unwrap_or_else(|_| portcullis_peer::DEFAULT_REGISTRY.into());
        *g = Some((Instant::now(), portcullis_peer::AppRegistry::load(&path).unwrap_or_default()));
    }
    f(&g.as_ref()?.1)
}

/// The parts of `r` (`[x0, y0, x1, y1]`) outside every rect of `covers`.
fn uncovered(r: [i32; 4], covers: &[[i32; 4]]) -> Vec<[i32; 4]> {
    let mut parts = vec![r];
    for &[cx0, cy0, cx1, cy1] in covers {
        let mut next = Vec::new();
        for [x0, y0, x1, y1] in parts {
            if cx1 <= x0 || cx0 >= x1 || cy1 <= y0 || cy0 >= y1 {
                next.push([x0, y0, x1, y1]);
                continue;
            }
            // Above, below, then left and right of the cover, within r.
            if cy0 > y0 { next.push([x0, y0, x1, cy0]); }
            if cy1 < y1 { next.push([x0, cy1, x1, y1]); }
            let (my0, my1) = (y0.max(cy0), y1.min(cy1));
            if cx0 > x0 { next.push([x0, my0, cx0, my1]); }
            if cx1 < x1 { next.push([cx1, my0, x1, my1]); }
        }
        parts = next;
    }
    parts
}

/// Direct mode has no strip, so only the slots' frames go on top: a layer
/// at (0, 0) as wide and tall as the lowest, rightmost frame needs.
pub fn slot_frames(px: Px, slots: &[[i32; 4]], islands: &[Island]) -> Option<WindowFrame> {
    if slots.is_empty() && islands.is_empty() {
        return None;
    }
    let mut rects = Vec::new();
    let (mut right, mut bottom) = (0, 0);
    for i in islands {
        bottom = bottom.max(island_frame(&mut rects, px, i, 0));
        right = right.max(i.rect[2] + px.p(1)).max(i.rect[0] + text_width(px, &i.tag()) + px.p(4 * PAD));
    }
    for &s in slots {
        bottom = bottom.max(slot_frame(&mut rects, px, s));
        right = right.max(s[2] + px.p(RING));
    }
    Some(WindowFrame {
        id: CHROME_ID,
        pos: (0.0, 0.0),
        size: (right.max(1) as u32, bottom.max(1) as u32),
        rects,
        ..Default::default()
    })
}

/// A sheet as composed (scrinium.md §4.4): its screen rect and the app
/// it is, by the launch registry.
#[derive(Clone, Debug, PartialEq)]
pub struct Sheet {
    pub rect: [i32; 4],
    pub app: String,
    /// Not a sheet: a window of a dev build (homes.md §5.3, W5), framed
    /// the same way in amber so it is never taken for the real app.
    pub dev: bool,
    /// A dev build started under the debugger (dev-tools.md §7.3, M10):
    /// its tag says so.
    pub debugging: bool,
    /// Not a sheet: a window of a named persona (personas.md §7), framed
    /// in that persona's colour and tagged with its name (`app` holds the
    /// name). No app draws it: the persona is the launch registry's.
    pub persona: Option<[u8; 3]>,
}

impl Sheet {
    /// What its tag says, in the characters the chrome font draws.
    pub fn tag(&self) -> String {
        if self.persona.is_some() {
            self.app.clone()
        } else if self.dev {
            // dev.<person>.<workspace>.<id>
            let rest = self.app.strip_prefix("dev.").unwrap_or(&self.app);
            let what = if self.debugging { "dev build, debugging" } else { "dev build" };
            match rest.splitn(3, '.').collect::<Vec<_>>()[..] {
                [_, ws, id] => format!("{what}: {id} from {ws}"),
                _ => format!("{what}: {rest}"),
            }
        } else {
            format!("system: {}", self.app)
        }
    }

    fn color(&self) -> [f32; 4] {
        match self.persona {
            Some(c) => rgb(c),
            None if self.dev => ISLAND_COLOR,
            None => SHEET_COLOR,
        }
    }

    /// Its frame's width in points: a persona's is 3 (personas.md §7).
    fn ring_pt(&self) -> i32 {
        if self.persona.is_some() { PERSONA_RING } else { RING }
    }
}

/// A persona frame's width, points.
const PERSONA_RING: i32 = 3;

/// An sRGB colour as the renderer takes it: linear light (it encodes to
/// sRGB on output), so `#2563eb` shows as `#2563eb`.
fn rgb([r, g, b]: [u8; 3]) -> [f32; 4] {
    let lin = |c: u8| {
        let c = c as f32 / 255.0;
        if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    };
    [lin(r), lin(g), lin(b), 1.0]
}

/// The colour frescod draws a persona in when its own colour isn't known
/// (the colours file is missing): still framed, in grey.
const PERSONA_UNKNOWN: [u8; 3] = [0x9c, 0xa3, 0xaf];

/// The named persona `uid` runs in, from the launch registry, and its
/// colour from portcullisd's colours file (personas.md §7): `None` for
/// Personal and for a uid the registry doesn't know.
pub fn persona_of(uid: u32) -> Option<(String, [u8; 3])> {
    let (user, name) = with_registry(uid, |r| {
        let p = r.persona(uid)??.to_string();
        Some((r.resolve(uid)?.0.to_string(), p))
    })?;
    let colour = persona_colour(&user, &name).unwrap_or(PERSONA_UNKNOWN);
    Some((name, colour))
}

/// The person `uid` belongs to, from the launch registry.
pub fn person_of(uid: u32) -> Option<String> {
    with_registry(uid, |r| Some(r.resolve(uid)?.0.to_string()))
}

/// The colour of `user`'s persona `name`, from the file portcullisd keeps
/// (`/var/run/atrium/persona-colours`, `<user> <persona> <colour>` lines;
/// `FRESCOD_PERSONA_COLOURS` overrides), read again every 2 s.
fn persona_colour(user: &str, name: &str) -> Option<[u8; 3]> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static FILE: Mutex<Option<(Instant, String)>> = Mutex::new(None);
    let mut g = FILE.lock().unwrap();
    if g.as_ref().is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(2)) {
        let path = std::env::var("FRESCOD_PERSONA_COLOURS").unwrap_or_else(|_| "/var/run/atrium/persona-colours".into());
        *g = Some((Instant::now(), std::fs::read_to_string(path).unwrap_or_default()));
    }
    let text = &g.as_ref()?.1;
    text.lines().find_map(|l| {
        let f: Vec<&str> = l.split(' ').collect();
        (f.len() == 3 && f[0] == user && f[1] == name).then(|| fresco_protocol::persona::rgb(f[2])).flatten()
    })
}

/// A sheet's frame: the focus ring's blue, which no window may draw over.
const SHEET_COLOR: [f32; 4] = RING_COLOR;
/// The dim laid over a sheet's parent, under the sheet.
const DIM_COLOR: [f32; 4] = [0.0, 0.0, 0.0, 0.38];

/// The layer that dims a sheet's parent: its own id (`dim_id`), the
/// parent's screen rect, laid just under the sheet so neither the sheet
/// nor anything above the parent is dimmed. It takes no input; the
/// compositor holds the parent's anyway.
pub fn dim_layer(id: u32, [x0, y0, x1, y1]: [i32; 4]) -> WindowFrame {
    WindowFrame {
        id,
        pos: (x0 as f32, y0 as f32),
        size: ((x1 - x0).max(1) as u32, (y1 - y0).max(1) as u32),
        rects: vec![rect(0, 0, x1 - x0, y1 - y0, DIM_COLOR)],
        ..Default::default()
    }
}

/// The dim layer's id for the sheet `sheet`: outside the windows' u16
/// ids and far above the video layers' (`video::FIRST_ID` up).
pub fn dim_id(sheet: u32) -> u32 {
    0xfffe_0000 | (sheet & 0xffff)
}

/// A frame of `RING` just outside each sheet and its tag in a pill above
/// its top left corner (below its bottom when there is no room above
/// `top`), added to the chrome layer `c`. Where a sheet reaches the edge of
/// the `screen` (w, h) the frame is pulled inside it, over the window's own
/// edge, and the tag goes inside its top left corner when there is room
/// neither above nor below: a window that fills the screen is still marked
/// (a dev build is never taken for the real app).
pub fn sheet_frames(c: &mut WindowFrame, px: Px, sheets: &[Sheet], top: i32, screen: (i32, i32)) {
    let (mut right, mut bottom) = (c.size.0 as i32, c.size.1 as i32);
    let label_h = px.p(LABEL_H);
    let (sw, sh_) = (screen.0.max(1), screen.1.max(1));
    for sh in sheets {
        let ring = px.p(sh.ring_pt());
        let [x0, y0, x1, y1] = sh.rect;
        // The frame's outer box, on screen; each side `ring` thick inside it.
        let (fx0, fy0) = ((x0 - ring).max(0), (y0 - ring).max(0));
        let (fx1, fy1) = ((x1 + ring).min(sw), (y1 + ring).min(sh_));
        if fx1 - fx0 < 2 * ring || fy1 - fy0 < 2 * ring {
            continue;
        }
        let (w, h) = (fx1 - fx0, fy1 - fy0);
        let col = sh.color();
        c.rects.push(rect(fx0, fy0, w, ring, col));
        c.rects.push(rect(fx0, fy1 - ring, w, ring, col));
        c.rects.push(rect(fx0, fy0 + ring, ring, h - 2 * ring, col));
        c.rects.push(rect(fx1 - ring, fy0 + ring, ring, h - 2 * ring, col));
        let tag = sh.tag();
        let tw = (text_width(px, &tag) + px.p(2 * PAD + 6)).min(w);
        let above = fy0 - label_h;
        let y = if above >= top {
            above
        } else if fy1 + label_h <= sh_ {
            fy1
        } else {
            (fy0 + ring).max(top)
        };
        let mut pill = rect(fx0, y, tw, label_h, col);
        pill.radius = px.p(3) as f32;
        c.rects.push(pill);
        text(&mut c.rects, px, &tag, fx0 + px.p(PAD + 3), y + (label_h - line(px)) / 2, tw - px.p(2 * PAD));
        right = right.max(fx1).max(fx0 + tw);
        bottom = bottom.max(fy1).max(y + label_h);
    }
    c.size = (right.max(1) as u32, bottom.max(1) as u32);
}

/// The indicator a live seat (`FRESCOD_FENESTRA_LIVE=1`, fenestra.md
/// §11.4) shows while viewed: at the strip's right end on each monitor
/// (`outputs`, desktop rects), `label` on the viewed colour and a
/// Disconnect beside it, over anything else there. Returns the Disconnect
/// rects, desktop pixels.
pub fn viewed_pills(c: &mut WindowFrame, px: Px, outputs: &[[i32; 4]], label: &str) -> Vec<[i32; 4]> {
    let (mut right, mut bottom) = (c.size.0 as i32, c.size.1 as i32);
    let h = px.strip() - 2 * px.p(3);
    let mut hits = Vec::new();
    for &[ox, oy, ow, _] in outputs {
        let bw = text_width(px, "disconnect") + px.p(4 * PAD);
        let lw = text_width(px, label) + px.p(4 * PAD);
        let y = oy + px.p(3);
        let bx = (ox + ow - px.p(PAD) - bw).max(ox);
        let lx = (bx - px.p(PAD) - lw).max(ox);
        let mut pill = rect(lx, y, lw, h, VIEWED_COLOR);
        pill.radius = h as f32 / 2.0;
        c.rects.push(pill);
        text(&mut c.rects, px, label, lx + px.p(2 * PAD), y + (h - line(px)) / 2, lw - px.p(2 * PAD));
        let mut b = rect(bx, y, bw, h, RING_COLOR);
        b.radius = h as f32 / 2.0;
        c.rects.push(b);
        text(&mut c.rects, px, "disconnect", bx + px.p(2 * PAD), y + (h - line(px)) / 2, bw - px.p(2 * PAD));
        hits.push([bx, y, bx + bw, y + h]);
        right = right.max(bx + bw);
        bottom = bottom.max(y + h);
    }
    c.size = (right.max(1) as u32, bottom.max(1) as u32);
    hits
}

/// The live indicator's colour: a red no app's chrome uses.
const VIEWED_COLOR: [f32; 4] = [0.85, 0.15, 0.2, 1.0];

/// The host's own monitors while a viewer has the session (fenestra.md
/// §11.4, decision 3): `lines` centred on a plain field, a `button` under
/// them when there is one, and the seat's pointer at `cursor` when it is
/// on screen. Returns the nodes, in screen coordinates, and the button's
/// rect. Everything here is frescod's own: no app is shown or drawn.
pub fn viewed_screen(px: Px, w: u32, h: u32, lines: &[&str], button: Option<&str>, cursor: Option<(i32, i32)>) -> (Vec<SceneNode>, Option<[i32; 4]>) {
    let (w, h) = (w as i32, h as i32);
    let mut out = vec![rect(0, 0, w, h, VIEWED_FIELD)];
    let lh = line(px) + px.p(8);
    let bh = line(px) + 2 * px.p(10);
    let total = lines.len() as i32 * lh + button.map_or(0, |_| px.p(16) + bh);
    let mut y = (h - total) / 2;
    for l in lines {
        let tw = text_width(px, l).min(w);
        text(&mut out, px, l, (w - tw) / 2, y, w);
        y += lh;
    }
    let hit = button.map(|b| {
        y += px.p(16);
        let bw = text_width(px, b) + 2 * px.p(24);
        let r = [(w - bw) / 2, y, (w + bw) / 2, y + bh];
        out.push(rect(r[0], r[1], bw, bh, RING_COLOR));
        text(&mut out, px, b, r[0] + px.p(24), y + px.p(10), bw);
        r
    });
    if let Some((cx, cy)) = cursor {
        let s = px.p(10);
        for i in 0..s {
            out.push(rect(cx, cy + i, (i + 1).min(s / 2 + 1), 1, TEXT_COLOR));
        }
    }
    (out, hit)
}

const VIEWED_FIELD: [f32; 4] = [0.06, 0.07, 0.09, 1.0];

/// `nodes` (square rects, over each other in order) painted on a black
/// `w` x `h` BGRA screen: the host's own monitors are scanned out from
/// this while it is viewed, with no renderer involved.
pub fn paint(nodes: &[SceneNode], w: u32, h: u32) -> Vec<u8> {
    let mut px = vec![0u8; w as usize * h as usize * 4];
    for i in 0..(w as usize * h as usize) {
        px[i * 4 + 3] = 255;
    }
    for n in nodes {
        let x0 = (n.position[0].max(0.0) as u32).min(w);
        let y0 = (n.position[1].max(0.0) as u32).min(h);
        let x1 = ((n.position[0] + n.size[0]).max(0.0) as u32).min(w);
        let y1 = ((n.position[1] + n.size[1]).max(0.0) as u32).min(h);
        let a = n.color[3].clamp(0.0, 1.0);
        let c = [n.color[2], n.color[1], n.color[0]].map(|v| v.clamp(0.0, 1.0) * 255.0);
        for y in y0..y1 {
            for x in x0..x1 {
                let o = (y as usize * w as usize + x as usize) * 4;
                for k in 0..3 {
                    px[o + k] = (f32::from(px[o + k]) * (1.0 - a) + c[k] * a).round() as u8;
                }
            }
        }
    }
    px
}

/// A name as the chrome's font can show it: lower case, its characters
/// only (others dropped), at most 32.
pub fn chrome_name(s: &str) -> String {
    s.chars().map(|c| c.to_ascii_lowercase()).filter(|c| c.is_ascii() && fresco_split::chrome::origin_char(*c as u8)).take(32).collect()
}

/// The characters the chrome has glyphs for: an origin's, and `@` and `+`
/// for a viewer's label (an SSH key's comment, `user@host`).
pub fn viewer_char(c: u8) -> bool {
    fresco_split::chrome::origin_char(c) || c == b'@' || c == b'+'
}

/// A viewer's label as the chrome can draw it: lowercased, spaces kept
/// (as gaps), anything else dropped, at most 40 characters.
pub fn viewer_name(s: &str) -> String {
    let n: String = s.chars().map(|c| c.to_ascii_lowercase()).filter(|c| c.is_ascii() && (*c == ' ' || viewer_char(*c as u8))).take(40).collect();
    n.split(' ').filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dev_build_is_tagged_with_its_workspace() {
        let d = Sheet { rect: [0, 40, 100, 100], app: "dev.alice.scratch.org.example.hello".into(), dev: true, debugging: false, persona: None };
        assert_eq!(d.tag(), "dev build: org.example.hello from scratch");
        let d = Sheet { debugging: true, ..d };
        assert_eq!(d.tag(), "dev build, debugging: org.example.hello from scratch");
        assert_eq!(d.color(), ISLAND_COLOR);
    }

    #[test]
    fn the_ring_goes_under_the_shells_own_windows() {
        let shown = [(5u32, [0, 62, 1280, 670])];
        let lit = |f: &WindowFrame, x: i32, y: i32| {
            f.rects.iter().any(|n| n.color == RING_COLOR && (n.position[0] as i32..(n.position[0] + n.size[0]) as i32).contains(&x)
                && (n.position[1] as i32..(n.position[1] + n.size[1]) as i32).contains(&y))
        };
        let open = build(Px::ONE, 1280, Some(5), |_| None, None, &shown, &[], &[], &[], &[]);
        assert!(lit(&open, 800, 62) && lit(&open, 600, 62));
        // A bar menu over the window's top edge hides the ring under it only.
        let menu = [679, 56, 975, 92];
        let under = build(Px::ONE, 1280, Some(5), |_| None, None, &shown, &[], &[menu], &[], &[]);
        assert!(!lit(&under, 800, 62) && !lit(&under, 679, 63) && !lit(&under, 974, 62));
        assert!(lit(&under, 678, 62) && lit(&under, 975, 62) && lit(&under, 0, 300) && lit(&under, 640, 669));
        assert_eq!(uncovered([0, 0, 10, 10], &[[2, 2, 4, 4]]).iter().map(|[a, b, c, d]| (c - a) * (d - b)).sum::<i32>(), 96);
    }

    #[test]
    fn a_granted_panel_gets_a_label_naming_its_app() {
        let gap = fresco_scene_server::window::HOSTED_LABEL_GAP as i32;
        let f = build(Px::ONE, 1280, None, |_| None, None, &[], &[], &[], &[([900, 62 + gap, 1200, 362], "org.example.clip".into(), true)], &[]);
        let pill = f.rects.iter().find(|n| n.color == STRIP_COLOR && n.position[0] == 900.0 && n.radius > 0.0).expect("a label");
        let (top, bottom) = (pill.position[1] as i32, (pill.position[1] + pill.size[1]) as i32);
        assert!(top >= 62 && bottom <= 62 + gap, "in the gap above the panel: {top}..{bottom}");
        assert!(pill.size[0] < 300.0, "a pill, not the panel's width");
        let text: Vec<_> = f.rects.iter().filter(|n| n.color[..3] == TEXT_COLOR[..3]).collect();
        assert!(text.len() > 20, "the name is drawn");
        assert!(text.iter().all(|n| n.position[1] >= top as f32 && n.position[1] < bottom as f32), "inside the label");
        assert!(text.iter().any(|n| n.color[3] < 1.0), "anti-aliased");
        assert_eq!(app_label(4_000_000_000), "uid-4000000000");
    }

    #[test]
    fn slot_frames_cover_each_slot_and_its_tab() {
        assert!(super::slot_frames(Px::ONE, &[], &[]).is_none());
        let f = super::slot_frames(Px::ONE, &[[120, 320, 320, 360]], &[]).unwrap();
        assert!(f.size.0 >= 320 && f.size.1 >= 360);
        assert!(f.rects.iter().any(|r| r.position[0] < 120.0 - super::TAB as f32 + 1.0));
    }

    #[test]
    fn every_origin_character_has_a_glyph() {
        for font in glyphs::FONTS {
            for c in 0u8..=127 {
                assert_eq!(super::glyph(font, c).is_some(), super::viewer_char(c), "{:?}", c as char);
            }
            // Every glyph fits the strip's line, at every scale.
            let strip = Px::new(font.scale_milli).strip();
            for g in font.glyphs {
                assert_eq!(g.5.len(), (g.3 * g.4) as usize);
                assert!(font.ascent - g.2 >= -1 && font.ascent - g.2 + g.4 as i32 <= strip, "{:?} at {}", g.0 as char, font.scale_milli);
            }
        }
    }

    /// The strip and its text are in points (resolution-independence.md
    /// §8): at 2.0 the strip is 48 px and the text is drawn from glyphs
    /// rasterized for 2.0, not 14 px ones.
    #[test]
    fn the_strip_and_its_text_follow_the_scale() {
        assert_eq!((Px::ONE.strip(), Px::new(1500).strip(), Px::new(2000).strip()), (24, 36, 48));
        assert_eq!(Px::new(1125).font().scale_milli, 1000, "the largest table not above the scale");
        assert_eq!(Px::new(2000).font().scale_milli, 2000);
        let shown = [(5u32, [0, 100, 1280, 600])];
        let at = |px: Px| build(px, 3840, Some(5), |_| Some("example.org".into()), None, &shown, &[], &[], &[], &[]);
        let (one, two) = (at(Px::ONE), at(Px::new(2000)));
        assert_eq!(two.rects[0].size[1], 48.0, "the strip");
        let glyph_h = |f: &WindowFrame| {
            let t: Vec<_> = f.rects.iter().filter(|n| n.color[..3] == TEXT_COLOR[..3]).collect();
            let top = t.iter().map(|n| n.position[1] as i32).min().unwrap();
            let bottom = t.iter().map(|n| (n.position[1] + n.size[1]) as i32).max().unwrap();
            bottom - top
        };
        let (h1, h2) = (glyph_h(&one), glyph_h(&two));
        assert!((2 * h1 - h2).abs() <= 2, "text twice as tall: {h1} vs {h2}");
        assert!(two.rects.iter().filter(|n| n.color[..3] == TEXT_COLOR[..3]).all(|n| n.position[1] + n.size[1] <= 48.0), "inside the strip");
    }

    #[test]
    fn a_note_sits_at_the_strips_right_end_over_the_focused_window() {
        let shown = [(5u32, [0, 100, 1280, 600])];
        let text_x = |f: &WindowFrame| f.rects.iter().filter(|n| n.color[..3] == TEXT_COLOR[..3]).map(|n| n.position[0] as i32).max();
        let plain = build(Px::ONE, 1280, Some(5), |_| Some("example.org".into()), None, &shown, &[], &[], &[], &[]);
        let noted = build(Px::ONE, 1280, Some(5), |_| Some("example.org".into()), Some("paste refused: copied in work"), &shown, &[], &[], &[], &[]);
        assert!(text_x(&plain).unwrap() < 400, "the origin alone, at the left");
        let x = text_x(&noted).unwrap();
        assert!(x > 1280 - 40 && x < 1280, "the note ends at the right: {x}");
        assert!(noted.rects.iter().any(|n| n.color == SLOT_COLOR && n.position[1] < 24.0), "its mark");
        assert!(noted.rects.iter().filter(|n| n.color[..3] == TEXT_COLOR[..3]).all(|n| n.position[1] + n.size[1] <= 24.0), "inside the strip");
    }

    #[test]
    fn an_island_is_framed_and_tagged_and_dashed_while_covered() {
        let at = [200, 300, 600, 500];
        let clear = Island { rect: at, covered: false, covers: vec![], can_stop: false, origin: Some("media.example".into()) };
        assert_eq!(clear.tag(), "live code: media.example");
        assert_eq!(Island { origin: None, ..clear.clone() }.tag(), "live code");
        let sides = |f: &WindowFrame| f.rects.iter().filter(|n| n.color == ISLAND_COLOR && n.radius == 0.0).count();
        let f = build(Px::ONE, 1280, None, |_| None, None, &[], &[], &[], &[], &[clear.clone()]);
        assert_eq!(sides(&f), 4, "four solid sides");
        // The frame is just outside the island: none of its pixels.
        assert!(f.rects.iter().filter(|n| n.color == ISLAND_COLOR && n.radius == 0.0).all(|n| {
            let (x, y, w, h) = (n.position[0] as i32, n.position[1] as i32, n.size[0] as i32, n.size[1] as i32);
            x + w <= at[0] || x >= at[2] || y + h <= at[1] || y >= at[3]
        }));
        let pill = f.rects.iter().find(|n| n.color == ISLAND_COLOR && n.radius > 0.0).expect("a tag");
        assert_eq!(pill.position[1] as i32, at[1] - 1 - LABEL_H, "above the island");
        let covered = build(Px::ONE, 1280, None, |_| None, None, &[], &[], &[], &[], &[Island { covered: true, ..clear.clone() }]);
        assert!(sides(&covered) > 20, "dashed");
        // A foreground sheet crosses the bottom edge. The exposed portion
        // stays dashed and none of those dashes may paint on the sheet.
        let front = [at[0] + 50, at[3] - 20, at[2] + 5, at[3] + 20];
        let partial = Island { covered: true, covers: vec![front], ..clear.clone() };
        let frame = super::slot_frames(Px::ONE, &[], &[partial]).unwrap();
        assert!(frame.rects.iter().any(|n| n.color == ISLAND_COLOR && n.position[1] == at[3] as f32));
        for n in &frame.rects {
            let [x, y] = n.position;
            let [w, h] = n.size;
            assert!(x + w <= front[0] as f32 || y + h <= front[1] as f32
                || x >= front[2] as f32 || y >= front[3] as f32);
        }
        // No room above, under the strip: the tag goes below.
        let high = build(Px::ONE, 1280, None, |_| None, None, &[], &[], &[], &[], &[Island { rect: [10, 30, 200, 100], ..clear.clone() }]);
        let pill = high.rects.iter().find(|n| n.color == ISLAND_COLOR && n.radius > 0.0).unwrap();
        assert_eq!(pill.position[1] as i32, 101);
        assert!(super::slot_frames(Px::ONE, &[], &[clear]).is_some(), "direct mode frames islands too");
    }

    #[test]
    fn a_sheet_is_framed_and_tagged_above_and_its_parent_dimmed() {
        let sh = Sheet { rect: [160, 200, 800, 640], app: "org.atrium.scrinium".into(), dev: false, debugging: false, persona: None };
        assert_eq!(sh.tag(), "system: org.atrium.scrinium");
        let mut c = build(Px::ONE, 1280, None, |_| None, None, &[], &[], &[], &[], &[]);
        let before = c.rects.len();
        sheet_frames(&mut c, Px::ONE, &[sh.clone()], 24, (1280, 720));
        let added = &c.rects[before..];
        assert_eq!(added.iter().filter(|n| n.color == SHEET_COLOR && n.radius == 0.0).count(), 4, "four sides");
        // No frame pixel inside the sheet.
        assert!(added.iter().filter(|n| n.radius == 0.0 && n.color == SHEET_COLOR).all(|n| {
            let (x0, y0, x1, y1) = (n.position[0] as i32, n.position[1] as i32, (n.position[0] + n.size[0]) as i32, (n.position[1] + n.size[1]) as i32);
            x1 <= 160 || x0 >= 800 || y1 <= 200 || y0 >= 640
        }));
        let pill = added.iter().find(|n| n.radius > 0.0).expect("a tag");
        assert_eq!(pill.position[1] as i32, 200 - RING - LABEL_H, "above the sheet");
        // No room above: below it.
        let mut c = build(Px::ONE, 1280, None, |_| None, None, &[], &[], &[], &[], &[]);
        sheet_frames(&mut c, Px::ONE, &[Sheet { rect: [10, 30, 300, 200], ..sh.clone() }], 24, (1280, 720));
        assert!(c.rects.iter().any(|n| n.radius > 0.0 && n.color == SHEET_COLOR && n.position[1] as i32 == 200 + RING));
        let d = dim_layer(dim_id(7), [0, 24, 760, 564]);
        assert_eq!((d.pos, d.size), ((0.0, 24.0), (760, 540)));
        assert!(d.rects[0].color[3] > 0.0 && d.rects[0].color[3] < 1.0, "see-through");
        assert!(dim_id(1) > u16::MAX as u32 && dim_id(1) != CHROME_ID, "never a window's id, nor the chrome's");
    }

    #[test]
    fn a_dev_window_that_fills_the_screen_is_still_framed_and_tagged_on_it() {
        let dev = Sheet { rect: [0, 0, 1280, 720], app: "dev.alice.scratch.org.example.gui".into(), dev: true, debugging: false, persona: None };
        let mut c = build(Px::ONE, 1280, None, |_| None, None, &[], &[], &[], &[], &[]);
        let before = c.rects.len();
        sheet_frames(&mut c, Px::ONE, &[dev], 0, (1280, 720));
        let added = &c.rects[before..];
        let on = |n: &&SceneNode| n.position[0] >= 0.0 && n.position[1] >= 0.0
            && n.position[0] + n.size[0] <= 1280.0 && n.position[1] + n.size[1] <= 720.0;
        let sides: Vec<_> = added.iter().filter(|n| n.color == ISLAND_COLOR && n.radius == 0.0).collect();
        assert_eq!(sides.len(), 4, "four sides");
        assert!(sides.iter().all(on), "every side on screen");
        assert!(sides.iter().any(|n| n.position[1] as i32 == 720 - RING && n.size[0] as i32 == 1280), "the bottom edge, inside");
        let pill = added.iter().find(|n| n.color == ISLAND_COLOR && n.radius > 0.0).expect("a tag");
        assert!(on(&pill), "the tag on screen");
        assert_eq!(pill.position[1] as i32, RING, "inside the top left corner");
        // Larger than the screen: framed at the screen's edges.
        let mut c = build(Px::ONE, 1280, None, |_| None, None, &[], &[], &[], &[], &[]);
        let big = Sheet { rect: [-40, -40, 1400, 800], app: "dev.alice.scratch.org.example.gui".into(), dev: true, debugging: false, persona: None };
        sheet_frames(&mut c, Px::ONE, &[big], 0, (1280, 720));
        assert!(c.rects.iter().filter(|n| n.color == ISLAND_COLOR).all(|n| on(&n)));
        assert!(c.size.0 <= 1280 && c.size.1 <= 720);
    }

    #[test]
    fn a_persona_window_is_framed_in_its_colour_and_the_strip_names_it() {
        let blue = [0x25, 0x63, 0xeb];
        let w = Sheet { rect: [100, 200, 700, 600], app: "work".into(), dev: false, debugging: false, persona: Some(blue) };
        assert_eq!(w.tag(), "work");
        let mut c = build(Px::ONE, 1280, None, |_| None, None, &[], &[], &[], &[], &[]);
        let before = c.rects.len();
        sheet_frames(&mut c, Px::ONE, &[w], 24, (1280, 720));
        let sides: Vec<_> = c.rects[before..].iter().filter(|n| n.color == rgb(blue) && n.radius == 0.0).collect();
        assert_eq!(sides.len(), 4);
        assert!(sides.iter().any(|n| n.size[1] as i32 == PERSONA_RING), "3 pt wide");
        assert!(sides.iter().all(|n| {
            let (x0, y0, x1, y1) = (n.position[0] as i32, n.position[1] as i32, (n.position[0] + n.size[0]) as i32, (n.position[1] + n.size[1]) as i32);
            x1 <= 100 || x0 >= 700 || y1 <= 200 || y0 >= 600
        }), "outside the window");
        // The chip: a pill in the strip, in the colour, before the origin.
        let shown = [(5u32, [100, 200, 700, 600])];
        let f = build_with(Px::ONE, 1280, Some(5), |_| Some("mail.example".into()), None, &shown, &[], &[], &[], &[], Some(("work", blue)));
        let pill = f.rects.iter().find(|n| n.color == rgb(blue) && n.radius > 0.0).expect("a chip");
        assert!((pill.position[1] + pill.size[1]) as i32 <= Px::ONE.strip(), "in the strip");
        let tie = f.rects.iter().find(|n| n.color == RING_COLOR && n.position[1] as i32 == 3 && n.size[0] as i32 == RING).expect("the origin's tie");
        assert!(tie.position[0] > pill.position[0] + pill.size[0], "origin after the chip");
        let none = build(Px::ONE, 1280, Some(5), |_| Some("mail.example".into()), None, &shown, &[], &[], &[], &[]);
        assert!(!none.rects.iter().any(|n| n.color == rgb(blue)));
    }

    #[test]
    fn the_viewed_screen_shows_its_words_and_a_button_and_no_more() {
        let (w, h) = (640u32, 360u32);
        let (nodes, hit) = viewed_screen(Px::ONE, w, h, &["this screen is being viewed remotely", "by shankar"], Some("disconnect"), None);
        let [x0, y0, x1, y1] = hit.expect("a button");
        assert!(x0 > 0 && y0 > h as i32 / 2 && x1 < w as i32 && y1 < h as i32, "{:?}", hit);
        let px = paint(&nodes, w, h);
        let at = |x: i32, y: i32| { let o = (y as usize * w as usize + x as usize) * 4; [px[o], px[o + 1], px[o + 2]] };
        let field = at(2, 2);
        // The button's colour inside it, the field's at the corners, and
        // the words lighter than the field somewhere above the button.
        assert_ne!(at(x0 + 2, y0 + 2), field);
        assert_eq!(at(w as i32 - 2, h as i32 - 2), field);
        let lit = (0..y0).flat_map(|y| (0..w as i32).map(move |x| (x, y))).filter(|&(x, y)| at(x, y)[0] > 128).count();
        assert!(lit > 200, "{lit} lit pixels of text");
        // No button, no hit; a pointer draws.
        let (n2, none) = viewed_screen(Px::ONE, w, h, &["locking"], None, Some((10, 10)));
        assert!(none.is_none());
        assert!(paint(&n2, w, h)[(12 * w as usize + 10) * 4] > 128);
        assert_eq!(chrome_name("Shankar G\u{202e}iri!"), "shankargiri");
    }

    #[test]
    fn unified_bar_draws_centered_trusted_capsule_without_full_width_strip() {
        let bar = [0, 0, 1280, 38];
        let shown = [(5u32, [0, 38, 1280, 648])];
        let blue = [0x25, 0x63, 0xeb];
        let f = build_with(
            Px::ONE,
            1280,
            Some(5),
            |_| Some("org.atrium.curia".into()),
            None,
            &shown,
            &[],
            &[bar],
            &[],
            &[],
            Some(("work", blue)),
        );
        // No full-width black strip when unified bar cover is present.
        assert!(!f.rects.iter().any(|n| n.color == STRIP_COLOR && n.size[0] >= 640.0));
        // Centered `#0E1114` capsule inside `trusted_capsule_rect` with `RING_COLOR` seal.
        let cap = trusted_capsule_rect(Px::ONE, 1280);
        let inner = f.rects.iter().find(|n| n.color == STRIP_COLOR && n.radius > 0.0).expect("trusted capsule fill");
        assert!(inner.position[0] >= cap[0] as f32 && inner.position[1] >= cap[1] as f32);
        assert!(inner.position[0] + inner.size[0] <= cap[2] as f32 && inner.position[1] + inner.size[1] <= cap[3] as f32);
        assert!(f.rects.iter().any(|n| n.color == RING_COLOR && n.radius > 0.0));
        // Focus ring starts at `y = 38` and never crosses into `forum-bar` (`y < 38`).
        let ring_rects: Vec<_> = f.rects.iter().filter(|n| n.color == RING_COLOR && n.radius == 0.0 && n.size[0] > 10.0).collect();
        assert!(!ring_rects.is_empty());
        assert!(ring_rects.iter().all(|n| n.position[1] >= 38.0));
    }
}
