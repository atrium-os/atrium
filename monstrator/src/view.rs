//! Drawing Monstrator's sheet. Laid out in points, sized from the system
//! text size; drawn in device pixels at the window's scale
//! (resolution-independence.md §3, §6), as Sigillum's sheets are.

use std::io;

use atrium_chrome::{draw_raw_app_mark, APP_MARK_SIZE};
use fresco_client::{Connection, FrameBuilder};
use fresco_protocol::RectParams;
use pergola::surface::{hairline, snap_rect};
use pergola::theme::{font, Semantic};
use pergola::widgets::phosphor;

use crate::sheet::{Row, Sheet};

/// The sheet's width in points at text size 1.
pub const W: f32 = 440.0;
const PAD: f32 = 20.0;
const ROW_GAP: f32 = 8.0;
const TITLE_PT: f32 = 17.0;
const BODY_PT: f32 = 13.0;
const ROW_H: f32 = 32.0;
const CHAR_PT: f32 = 7.0;
const MARK_GAP: f32 = 10.0;
const ROW_PAD_X: f32 = 12.0;
const ROW_ICON_PT: f32 = 14.0;
const ROW_ICON_GAP: f32 = 8.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// The text block's height above the rows.
fn head(t: f32) -> f32 {
    PAD + TITLE_PT * t + 2.0 * BODY_PT * t * 1.8 + 12.0
}

pub(crate) fn clamp_text_scale(text: f32) -> f32 {
    if text.is_finite() { text.clamp(0.5, 4.0) } else { 1.0 }
}

pub(crate) fn checked_sheet_size(rows: usize, text: f32) -> (f32, f32) {
    let t = clamp_text_scale(text);
    let n = (rows.min(1024)) as f32;
    (
        (W - 2.0 * PAD) * t + 2.0 * PAD,
        head(t) + n * ROW_H * t + (n - 1.0).max(0.0) * ROW_GAP + PAD,
    )
}

pub(crate) fn checked_guard_rect(n: usize, w: f32, text: f32) -> Rect {
    let t = clamp_text_scale(text);
    let inner_w = if w.is_finite() { (w - 2.0 * PAD).max(0.0) } else { 0.0 };
    if n == 0 {
        return Rect { x: PAD, y: head(t), w: inner_w, h: 0.0 };
    }
    let clamped_n = n.min(1024);
    let step = ROW_H * t + ROW_GAP;
    let first_y = head(t);
    let last_y = first_y + ((clamped_n - 1) as f32) * step;
    Rect { x: PAD, y: first_y, w: inner_w, h: (last_y + ROW_H * t - first_y).max(0.0) }
}

/// The sheet's size in points for `rows` rows at text size `text`.
pub fn size(rows: usize, text: f32) -> (f32, f32) {
    checked_sheet_size(rows, text)
}

/// The rows' rects in points, top down.
pub fn rows(n: usize, w: f32, text: f32) -> Vec<Rect> {
    let t = text.max(0.5);
    (0..n).map(|i| Rect { x: PAD, y: head(t) + i as f32 * (ROW_H * t + ROW_GAP), w: w - 2.0 * PAD, h: ROW_H * t }).collect()
}

/// All the rows together: the window's guard (frescod counts a press only
/// once it saw this whole, uncovered and still).
pub fn guard(n: usize, w: f32, text: f32) -> Rect {
    if n == 0 {
        return checked_guard_rect(0, w, text);
    }
    let r = rows(n, w, text);
    let (a, b) = (r[0], r[r.len() - 1]);
    Rect { x: a.x, y: a.y, w: a.w, h: b.y + b.h - a.y }
}

/// Which row a click at (x, y), in points, hit.
pub fn hit(n: usize, w: f32, text: f32, x: f32, y: f32) -> Option<usize> {
    rows(n, w, text).iter().position(|r| r.contains(x, y))
}

fn truncate(s: &str, width: f32, size: f32) -> String {
    let max = (width / (CHAR_PT * size / BODY_PT)).floor().max(1.0) as usize;
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
    t.push('\u{2026}');
    t
}

/// The sheet's font and its ascender in em (frescod places a run by the
/// top of its em box).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Font {
    pub id: u32,
    pub ascent: f32,
}

impl Font {
    pub fn open(conn: &mut Connection) -> Font {
        match conn.font_open(font::SANS) {
            Ok(f) if f.units_per_em > 0 && f.ascent_units > 0 => Font { id: f.font_id, ascent: f.ascent_units as f32 / f.units_per_em as f32 },
            Ok(f) => Font { id: f.font_id, ascent: 1.025 },
            Err(_) => Font { id: 0, ascent: 1.025 },
        }
    }
}

/// Open the Phosphor icon font (`font::ICONS`), returning `None` if unavailable
/// so the sheet falls back gracefully to text-only rendering.
pub fn open_icon_font(conn: &mut Connection) -> Option<u32> {
    conn.font_open(font::ICONS)
        .ok()
        .map(|f| f.font_id)
        .filter(|&id| id != 0)
}

fn row_icon(s: &Sheet, row: &Row) -> Option<char> {
    match row {
        Row::App(_) => Some(phosphor::ARROW_SQUARE_OUT),
        Row::Persona => Some(phosphor::USERS),
        Row::Copy => Some(phosphor::COPY),
        Row::Always => Some(if s.always {
            phosphor::CHECK_SQUARE
        } else {
            phosphor::SQUARE
        }),
        Row::Cancel => None,
    }
}

fn display_label(s: &Sheet, row: &Row, has_icon_font: bool) -> String {
    let raw = s.label(row);
    if has_icon_font && matches!(row, Row::Always) {
        raw.strip_prefix("[x] ")
            .or_else(|| raw.strip_prefix("[ ] "))
            .unwrap_or(&raw)
            .to_string()
    } else {
        raw
    }
}

struct Px<'f, 'a> {
    fr: &'f mut FrameBuilder<'a>,
    k: f32,
}

impl Px<'_, '_> {
    fn params(&self, x: f32, y: f32, w: f32, h: f32, c: pergola::Color, radius: f32) -> RectParams {
        RectParams { x, y, w: w.max(0.0), h: h.max(0.0), r: c.r, g: c.g, b: c.b, a: c.a, radius: radius * self.k }
    }

    fn boxed(&mut self, r: Rect, edge: pergola::Color, fill: pergola::Color, radius: f32) -> io::Result<()> {
        let (x, y, w, h) = snap_rect(r.x, r.y, r.w, r.h, self.k);
        let b = hairline(self.k);
        let p = self.params(x, y, w, h, edge, radius);
        self.fr.rect(p)?;
        let p = self.params(x + b, y + b, w - 2.0 * b, h - 2.0 * b, fill, (radius - 1.0).max(0.0));
        self.fr.rect(p).map(drop)
    }

    fn text(&mut self, font: Font, size: f32, x: f32, y: f32, c: pergola::Color, s: String) -> io::Result<()> {
        let px = size * self.k;
        let top = (y * self.k).round() - font.ascent * px;
        self.fr.text_run(font.id, px, (x * self.k).round(), top, [c.r, c.g, c.b, c.a], s).map(drop)
    }

    fn icon(&mut self, icon_font: u32, size: f32, x: f32, y: f32, c: pergola::Color, ch: char) -> io::Result<()> {
        self.fr
            .text_run(
                icon_font,
                size * self.k,
                (x * self.k).round(),
                (y * self.k).round(),
                [c.r, c.g, c.b, c.a],
                ch.to_string(),
            )
            .map(drop)
    }
}

/// Draw `s` in a `w` pt wide window at scale `k`, text size `text`, and live `theme`.
#[allow(clippy::too_many_arguments)]
pub fn draw(
    conn: &mut Connection,
    font: Font,
    icon_font: Option<u32>,
    theme: Semantic,
    s: &Sheet,
    w: f32,
    h: f32,
    k: f32,
    text: f32,
) -> io::Result<()> {
    let th = theme;
    let k = if k.is_finite() && k > 0.0 { k } else { 1.0 };
    let t = text.max(0.5);
    let icon_fid = icon_font.filter(|&id| id != 0);
    let (title_pt, body_pt) = (TITLE_PT * t, BODY_PT * t);
    let mut fr = conn.frame()?;
    let mut px = Px { fr: &mut fr, k };
    px.boxed(Rect { x: 0.0, y: 0.0, w, h }, th.border_strong(), th.bg_elevated(), 10.0)?;

    let mark_x = PAD;
    let mark_y = (PAD + (title_pt - APP_MARK_SIZE) * 0.5).max(PAD - 3.0);
    draw_raw_app_mark(px.fr, icon_fid, th, mark_x, mark_y, k, phosphor::ARROW_SQUARE_OUT)?;

    let rows = s.rows();
    if font.id != 0 {
        let (title, line) = s.text();
        let title_x = mark_x + APP_MARK_SIZE + MARK_GAP;
        let title_w = (w - title_x - PAD).max(1.0);
        let mut y = PAD + title_pt;
        px.text(font, title_pt, title_x, y, th.text_primary(), truncate(&title, title_w, title_pt))?;
        y += body_pt * 1.8;
        px.text(font, body_pt, PAD, y, th.text_secondary(), truncate(&line, w - 2.0 * PAD, body_pt))?;
        if let Some(n) = &s.notice {
            y += body_pt * 1.8;
            px.text(font, body_pt, PAD, y, th.danger_fg(), truncate(n, w - 2.0 * PAD, body_pt))?;
        }
    }
    for (i, (row, r)) in rows.iter().zip(self::rows(rows.len(), w, t)).enumerate() {
        let focused = i == s.focus;
        let edge = if focused { th.focus_ring() } else { th.border_default() };
        let fill = if focused {
            th.selection_bg()
        } else if matches!(row, Row::Cancel) {
            th.bg_surface()
        } else {
            th.bg_canvas()
        };
        px.boxed(r, edge, fill, 6.0)?;

        let glyph = icon_fid.and_then(|fid| row_icon(s, row).map(|ch| (fid, ch)));
        if let Some((fid, ch)) = glyph {
            let icon_color = match row {
                Row::Always if s.always => th.accent_fg(),
                _ if focused => th.accent_fg(),
                _ => th.text_secondary(),
            };
            let icon_x = r.x + ROW_PAD_X;
            let icon_y = r.y + (r.h - ROW_ICON_PT) * 0.5;
            px.icon(fid, ROW_ICON_PT, icon_x, icon_y, icon_color, ch)?;
        }

        if font.id != 0 {
            let text_x = if glyph.is_some() {
                r.x + ROW_PAD_X + ROW_ICON_PT + ROW_ICON_GAP
            } else {
                r.x + ROW_PAD_X
            };
            let text_w = (r.x + r.w - ROW_PAD_X - text_x).max(1.0);
            let text_color = if matches!(row, Row::Cancel) && !focused {
                th.text_secondary()
            } else {
                th.text_primary()
            };
            let label = display_label(s, row, icon_fid.is_some());
            px.text(
                font,
                body_pt,
                text_x,
                r.y + r.h / 2.0 + body_pt * 0.35,
                text_color,
                truncate(&label, text_w, body_pt),
            )?;
        }
    }
    drop(px);
    fr.finish()
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use portcullis_ipc::{LinkChoice, PersonaChoice};

    use super::*;

    fn rgba_eq(actual: [f32; 4], expected: pergola::Color) -> bool {
        (actual[0] - expected.r).abs() < 1e-4
            && (actual[1] - expected.g).abs() < 1e-4
            && (actual[2] - expected.b).abs() < 1e-4
            && (actual[3] - expected.a).abs() < 1e-4
    }

    fn full_sheet(always: bool) -> Sheet {
        let mut s = Sheet::with_personas(
            "https://atlas.example/wiki",
            "https",
            vec![
                LinkChoice { id: "org.atrium.navigator".into(), name: "Navigator".into(), default: false },
                LinkChoice { id: "org.example.browser".into(), name: "Other".into(), default: false },
            ],
            vec![
                PersonaChoice { name: "work".into(), colour: None, here: true, allowed: true, also: vec![] },
                PersonaChoice { name: "personal".into(), colour: None, here: false, allowed: true, also: vec![] },
            ],
        );
        s.always = always;
        s.notice = Some("That press didn't count.".into());
        s
    }

    fn capture_draw(
        font: Font,
        icon_font: Option<u32>,
        theme: Semantic,
        s: &Sheet,
        k: f32,
        text: f32,
    ) -> (Vec<RectParams>, Vec<fresco_protocol::TextRunInstallPayload>) {
        let (w, h) = size(s.rows().len(), text);
        let (client_sock, server_sock) = UnixStream::pair().expect("UnixStream::pair");
        let mut conn = Connection::wrap(client_sock).expect("wrap client");
        let mut server = aqueduct::Connection::wrap(server_sock).expect("wrap server");

        draw(&mut conn, font, icon_font, theme, s, w, h, k, text).expect("view::draw");
        drop(conn);

        let mut rects = Vec::new();
        let mut texts = Vec::new();
        while let Ok(msg) = server.recv_message() {
            match msg.op {
                fresco_protocol::control::OP_SCENE_NODE_SET => {
                    let set: fresco_protocol::SceneNodeSetPayload =
                        fresco_protocol::decode(&msg.payload).expect("decode SceneNodeSetPayload");
                    if set.op_id == fresco_protocol::scene_ops::ATRIUM_CORE_RECT {
                        let rp: RectParams =
                            fresco_protocol::decode(&set.params).expect("decode RectParams");
                        rects.push(rp);
                    }
                }
                fresco_protocol::control::OP_TEXT_RUN_INSTALL => {
                    let tr: fresco_protocol::TextRunInstallPayload =
                        fresco_protocol::decode(&msg.payload)
                            .expect("decode TextRunInstallPayload");
                    texts.push(tr);
                }
                fresco_protocol::control::OP_SCENE_FRAME_BEGIN
                | fresco_protocol::control::OP_SCENE_FRAME_END => {}
                other => panic!("unexpected wire op {other:#x}"),
            }
        }
        (rects, texts)
    }

    #[test]
    fn rows_fit_the_sheet_and_clicks_hit_them_at_any_text_size() {
        for text in [0.85, 1.0, 2.0] {
            let (w, h) = size(4, text);
            let r = rows(4, w, text);
            assert!(r[0].y >= PAD + TITLE_PT * text + 2.0 * BODY_PT * text * 1.8, "under the text");
            assert!(r[3].y + r[3].h <= h - PAD + 0.01, "inside the sheet");
            for (i, q) in r.iter().enumerate() {
                assert_eq!(hit(4, w, text, q.x + 3.0, q.y + q.h / 2.0), Some(i));
            }
            let g = guard(4, w, text);
            assert!(g.contains(r[0].x + 1.0, r[0].y + 1.0) && g.contains(r[3].x + 1.0, r[3].y + r[3].h - 1.0));
        }
        assert_eq!(hit(4, W, 1.0, 1.0, 1.0), None);
    }

    #[test]
    fn geometry_head_size_rows_guard_hit_are_unchanged() {
        for text in [0.85_f32, 1.0, 1.5, 2.0] {
            let expected_head = 20.0 + 17.0 * text + 2.0 * 13.0 * text * 1.8 + 12.0;
            assert!((head(text) - expected_head).abs() < 1e-5);
            for n in [3_usize, 4, 6] {
                let (w, h) = size(n, text);
                let expected_w = (440.0 - 40.0) * text + 40.0;
                let expected_h = expected_head + n as f32 * 32.0 * text + (n - 1) as f32 * 8.0 + 20.0;
                assert!((w - expected_w).abs() < 1e-5);
                assert!((h - expected_h).abs() < 1e-5);

                let rs = rows(n, w, text);
                assert_eq!(rs.len(), n);
                for (i, r) in rs.iter().enumerate() {
                    let expected_y = expected_head + i as f32 * (32.0 * text + 8.0);
                    assert_eq!((r.x, r.w, r.h), (20.0, w - 40.0, 32.0 * text));
                    assert!((r.y - expected_y).abs() < 1e-5);
                    assert_eq!(hit(n, w, text, r.x + 1.0, r.y + r.h * 0.5), Some(i));
                }
                let g = guard(n, w, text);
                assert_eq!(g.x, rs[0].x);
                assert_eq!(g.y, rs[0].y);
                assert_eq!(g.w, rs[0].w);
                assert!((g.h - (rs[n - 1].y + rs[n - 1].h - rs[0].y)).abs() < 1e-5);
            }
        }
    }

    #[test]
    fn draw_follows_light_and_dark_themes_and_draws_app_mark() {
        let s = full_sheet(false);
        let font = Font { id: 4, ascent: 1.0 };

        for theme in [Semantic::LIGHT, Semantic::DARK] {
            for k in [1.0_f32, 2.0] {
                let (rects, texts) = capture_draw(font, Some(9), theme, &s, k, 1.0);

                // Outer frame uses theme border_strong and bg_elevated.
                assert!(rgba_eq([rects[0].r, rects[0].g, rects[0].b, rects[0].a], theme.border_strong()));
                assert!(rgba_eq([rects[1].r, rects[1].g, rects[1].b, rects[1].a], theme.bg_elevated()));

                // AppMark emblem sits immediately after the outer frame (3 rects: border, bg, bar).
                assert!(rgba_eq([rects[2].r, rects[2].g, rects[2].b, rects[2].a], theme.brand_border()));
                assert_eq!((rects[2].x, rects[2].w, rects[2].h), (PAD * k, APP_MARK_SIZE * k, APP_MARK_SIZE * k));
                assert!(rgba_eq([rects[3].r, rects[3].g, rects[3].b, rects[3].a], theme.brand_bg()));
                assert!(rgba_eq([rects[4].r, rects[4].g, rects[4].b, rects[4].a], theme.brand_fg()));

                // AppMark glyph is ARROW_SQUARE_OUT at 14 pt in brand_fg.
                let mark_glyph = texts
                    .iter()
                    .find(|t| t.font_id == 9 && t.text == phosphor::ARROW_SQUARE_OUT.to_string() && rgba_eq([t.r, t.g, t.b, t.a], theme.brand_fg()))
                    .expect("AppMark ARROW_SQUARE_OUT glyph in brand_fg");
                assert_eq!(mark_glyph.size_px, 14.0 * k);

                // Title sits to the right of the 22x22 AppMark emblem in text_primary.
                let title = texts
                    .iter()
                    .find(|t| t.font_id == font.id && t.text.starts_with("Open this link"))
                    .expect("title text run");
                assert!(title.x >= (PAD + APP_MARK_SIZE) * k, "title must clear AppMark");
                assert!(rgba_eq([title.r, title.g, title.b, title.a], theme.text_primary()));

                // Notice uses danger_fg.
                let notice = texts
                    .iter()
                    .find(|t| t.font_id == font.id && t.text.contains("didn't count"))
                    .expect("notice text run");
                assert!(rgba_eq([notice.r, notice.g, notice.b, notice.a], theme.danger_fg()));

                // Focused row (index 0) uses focus_ring edge and selection_bg fill.
                assert!(rects.iter().any(|r| rgba_eq([r.r, r.g, r.b, r.a], theme.focus_ring())));
                assert!(rects.iter().any(|r| rgba_eq([r.r, r.g, r.b, r.a], theme.selection_bg())));

                // Restraint: <= 1 accent_fill CTA rect in the entire window (0 for chooser sheet).
                let accent_fill_count = rects
                    .iter()
                    .filter(|r| rgba_eq([r.r, r.g, r.b, r.a], theme.accent_fill()))
                    .count();
                assert!(accent_fill_count <= 1, "expected <= 1 accent_fill rect, got {accent_fill_count}");
            }
        }

        // Confirm Light and Dark themes actually emit distinct window backgrounds.
        let (light_rects, _) = capture_draw(font, Some(9), Semantic::LIGHT, &s, 1.0, 1.0);
        let (dark_rects, _) = capture_draw(font, Some(9), Semantic::DARK, &s, 1.0, 1.0);
        assert!(!rgba_eq(
            [light_rects[1].r, light_rects[1].g, light_rects[1].b, light_rects[1].a],
            Semantic::DARK.bg_elevated(),
        ));
        assert!(rgba_eq(
            [dark_rects[1].r, dark_rects[1].g, dark_rects[1].b, dark_rects[1].a],
            Semantic::DARK.bg_elevated(),
        ));
    }

    #[test]
    fn draw_renders_phosphor_row_glyphs_and_falls_back_cleanly_without_icon_font() {
        let font = Font { id: 4, ascent: 1.0 };
        let theme = Semantic::LIGHT;

        // Unchecked Row::Always + App + Persona + Copy + Cancel with icon font present.
        let s_unchecked = full_sheet(false);
        assert!(s_unchecked.label(&Row::Always).starts_with("[ ] "), "sheet::label must keep [ ] prefix");
        let (w, _) = size(s_unchecked.rows().len(), 1.0);
        let row_rects = rows(s_unchecked.rows().len(), w, 1.0);
        let (_, texts) = capture_draw(font, Some(9), theme, &s_unchecked, 1.0, 1.0);

        let row_icons: Vec<_> = texts
            .iter()
            .filter(|t| t.font_id == 9 && !rgba_eq([t.r, t.g, t.b, t.a], theme.brand_fg()))
            .collect();
        // Rows: App(0), App(1), Persona, Copy, Always (5 icons; Cancel has none).
        assert_eq!(row_icons.len(), 5);
        assert_eq!(row_icons[0].text, phosphor::ARROW_SQUARE_OUT.to_string());
        assert_eq!(row_icons[1].text, phosphor::ARROW_SQUARE_OUT.to_string());
        assert_eq!(row_icons[2].text, phosphor::USERS.to_string());
        assert_eq!(row_icons[3].text, phosphor::COPY.to_string());
        assert_eq!(row_icons[4].text, phosphor::SQUARE.to_string());
        for (ic, r) in row_icons.iter().zip(row_rects.iter()) {
            assert_eq!(ic.size_px, 14.0);
            assert!(ic.x >= r.x && ic.x + 14.0 <= r.x + r.w, "icon inside row x bounds");
            assert!(ic.y >= r.y && ic.y + 14.0 <= r.y + r.h, "icon inside row y bounds");
        }

        // Row::Always drawn text strips "[ ] " when icon font is present.
        let always_text = texts
            .iter()
            .find(|t| t.font_id == font.id && t.text.contains("Always use this app"))
            .expect("Row::Always text");
        assert!(always_text.text.starts_with("Always use this app"), "stripped [ ] prefix: {}", always_text.text);
        assert!(always_text.x > row_icons[4].x + 14.0, "label clears row glyph");

        // Checked Row::Always renders CHECK_SQUARE in accent_fg and strips "[x] ".
        let s_checked = full_sheet(true);
        assert!(s_checked.label(&Row::Always).starts_with("[x] "), "sheet::label must keep [x] prefix");
        let (_, checked_texts) = capture_draw(font, Some(9), theme, &s_checked, 1.0, 1.0);
        let check_glyph = checked_texts
            .iter()
            .find(|t| t.font_id == 9 && t.text == phosphor::CHECK_SQUARE.to_string())
            .expect("CHECK_SQUARE glyph when always=true");
        assert!(rgba_eq([check_glyph.r, check_glyph.g, check_glyph.b, check_glyph.a], theme.accent_fg()));
        let checked_always_text = checked_texts
            .iter()
            .find(|t| t.font_id == font.id && t.text.contains("Always use this app"))
            .expect("checked Row::Always text");
        assert!(checked_always_text.text.starts_with("Always use this app"));

        // Fallback when icon_font is None or Some(0): never panics, 0 icon runs, keeps ASCII [x] / [ ].
        for missing in [None, Some(0)] {
            let (rects, fb_texts) = capture_draw(font, missing, Semantic::DARK, &s_checked, 1.0, 1.0);
            assert!(rects.len() >= 5, "outer frame + AppMark rects still drawn");
            assert!(fb_texts.iter().all(|t| t.font_id == font.id), "no icon text runs when icon font absent");
            let fb_always = fb_texts
                .iter()
                .find(|t| t.text.contains("Always use this app"))
                .expect("fallback Row::Always text");
            assert!(fb_always.text.starts_with("[x] "), "fallback preserves [x] prefix: {}", fb_always.text);
        }
    }
}
