//! Drawing the install sheet. Laid out in points, sized from the system
//! text size, drawn in device pixels at the window's scale
//! (resolution-independence.md §3, §6), as Monstrator's sheet is.

use std::io;

use atrium_chrome::{draw_raw_app_mark, APP_MARK_SIZE};
use fresco_client::{Connection, FrameBuilder};
use fresco_protocol::RectParams;
use pergola::surface::{hairline, snap_rect};
use pergola::theme::{font, Semantic};
use pergola::widgets::phosphor;

use crate::sheet::{Row, Sheet, Tone, ROWS};

/// The sheet's width in points at text size 1.
pub const W: f32 = 460.0;
const PAD: f32 = 20.0;
const ROW_GAP: f32 = 8.0;
const TITLE_PT: f32 = 17.0;
const BODY_PT: f32 = 13.0;
const LINE: f32 = 1.6;
const ROW_H: f32 = 32.0;
const CHAR_PT: f32 = 7.0;
const ICON_PT: f32 = 14.0;
const MARK_GAP: f32 = 10.0;
const ROW_PAD_X: f32 = 12.0;
const ROW_ICON_GAP: f32 = 8.0;
const FOCUS_HALO: f32 = 3.0;
const FOCUS_RING: f32 = 2.0;
const FOCUS_GAP: f32 = 1.0;

/// Resolve a Fresco appearance scheme (`APPEARANCE_LIGHT` / `APPEARANCE_DARK`)
/// into its Pergola [`Semantic`] token table.
pub fn theme_for_scheme(scheme: u32) -> Semantic {
    if scheme == fresco_protocol::APPEARANCE_DARK {
        Semantic::DARK
    } else {
        Semantic::LIGHT
    }
}

/// The Phosphor icon shown inside the sheet's [`atrium_chrome::AppMark`] emblem.
pub fn app_mark_icon(s: &Sheet) -> char {
    if s.adding.is_some() {
        phosphor::GLOBE
    } else {
        phosphor::PACKAGE
    }
}

/// Open the Phosphor icon font (`font::ICONS`), returning `None` when
/// unavailable so callers degrade gracefully without failing sheet presentation.
pub fn open_icon_font(conn: &mut Connection) -> Option<u32> {
    conn.font_open(font::ICONS)
        .ok()
        .map(|f| f.font_id)
        .filter(|&id| id != 0)
}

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

    fn inflate(&self, d: f32) -> Rect {
        Rect { x: self.x - d, y: self.y - d, w: self.w + 2.0 * d, h: self.h + 2.0 * d }
    }
}

/// The text's height above the rows, for `lines` lines under the title.
fn head(lines: usize, t: f32) -> f32 {
    PAD + TITLE_PT * t + lines as f32 * BODY_PT * t * LINE + 16.0
}

/// The sheet's size in points, for `lines` lines and `row_count` action rows at text size `text`.
pub fn size_for(lines: usize, row_count: usize, text: f32) -> (f32, f32) {
    let t = text.max(0.5);
    let n = row_count as f32;
    let gaps = row_count.saturating_sub(1) as f32 * ROW_GAP;
    ((W - 2.0 * PAD) * t + 2.0 * PAD, head(lines, t) + n * ROW_H * t + gaps + PAD)
}

/// The sheet's size in points, for `lines` lines (2-row layout) at text size `text`.
pub fn size(lines: usize, text: f32) -> (f32, f32) {
    size_for(lines, ROWS.len(), text)
}

/// The action rows' rects in points, top down, for `row_count` rows.
pub fn rows_for(lines: usize, row_count: usize, w: f32, text: f32) -> Vec<Rect> {
    let t = text.max(0.5);
    (0..row_count)
        .map(|i| Rect {
            x: PAD,
            y: head(lines, t) + i as f32 * (ROW_H * t + ROW_GAP),
            w: w - 2.0 * PAD,
            h: ROW_H * t,
        })
        .collect()
}

/// The rows' rects in points, top down (2-row layout).
pub fn rows(lines: usize, w: f32, text: f32) -> Vec<Rect> {
    rows_for(lines, ROWS.len(), w, text)
}

/// All action rows: the window's guard. Its height is fixed by `lines` and
/// `row_count`, so the notice (one more line) is counted in from the start:
/// the guard never moves after it is set.
pub fn guard_for(lines: usize, row_count: usize, w: f32, text: f32) -> Rect {
    let r = rows_for(lines, row_count, w, text);
    let (Some(&a), Some(&b)) = (r.first(), r.last()) else {
        return Rect { x: PAD, y: head(lines, text.max(0.5)), w: (w - 2.0 * PAD).max(0.0), h: 0.0 };
    };
    Rect { x: a.x, y: a.y, w: a.w, h: b.y + b.h - a.y }
}

/// Both rows (2-row layout): the window's guard.
pub fn guard(lines: usize, w: f32, text: f32) -> Rect {
    guard_for(lines, ROWS.len(), w, text)
}

/// Hit-test a pointer position against `row_count` action rows.
pub fn hit_for(lines: usize, row_count: usize, w: f32, text: f32, x: f32, y: f32) -> Option<usize> {
    rows_for(lines, row_count, w, text).iter().position(|r| r.contains(x, y))
}

pub fn hit(lines: usize, w: f32, text: f32, x: f32, y: f32) -> Option<usize> {
    hit_for(lines, ROWS.len(), w, text, x, y)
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

struct Px<'f, 'a> {
    fr: &'f mut FrameBuilder<'a>,
    k: f32,
}

impl Px<'_, '_> {
    fn params(&self, x: f32, y: f32, w: f32, h: f32, c: pergola::Color, radius: f32) -> RectParams {
        RectParams { x, y, w: w.max(0.0), h: h.max(0.0), r: c.r, g: c.g, b: c.b, a: c.a, radius: radius * self.k }
    }

    fn fill(&mut self, r: Rect, fill: pergola::Color, radius: f32) -> io::Result<()> {
        let (x, y, w, h) = snap_rect(r.x, r.y, r.w, r.h, self.k);
        let p = self.params(x, y, w, h, fill, radius);
        self.fr.rect(p).map(drop)
    }

    fn boxed(&mut self, r: Rect, edge: pergola::Color, fill: pergola::Color, radius: f32) -> io::Result<()> {
        let (x, y, w, h) = snap_rect(r.x, r.y, r.w, r.h, self.k);
        let b = hairline(self.k);
        let p = self.params(x, y, w, h, edge, radius);
        self.fr.rect(p)?;
        let p = self.params(x + b, y + b, w - 2.0 * b, h - 2.0 * b, fill, (radius - 1.0).max(0.0));
        self.fr.rect(p).map(drop)
    }

    fn focus_ring(&mut self, r: Rect, th: Semantic, radius: f32) -> io::Result<()> {
        self.fill(r.inflate(FOCUS_HALO), th.accent_bg(), radius + FOCUS_HALO)?;
        self.fill(r.inflate(FOCUS_RING), th.focus_ring(), radius + FOCUS_RING)?;
        self.fill(r.inflate(FOCUS_GAP), th.bg_elevated(), radius + FOCUS_GAP)
    }

    fn text(&mut self, font: Font, size: f32, x: f32, y: f32, c: pergola::Color, s: String) -> io::Result<()> {
        let px = size * self.k;
        let top = (y * self.k).round() - font.ascent * px;
        self.fr.text_run(font.id, px, (x * self.k).round(), top, [c.r, c.g, c.b, c.a], s).map(drop)
    }

    fn icon(&mut self, icon_font: Option<u32>, size: f32, x: f32, top_y: f32, c: pergola::Color, ch: char) -> io::Result<()> {
        if let Some(fid) = icon_font.filter(|&id| id != 0) {
            let px = size * self.k;
            self.fr
                .text_run(fid, px, (x * self.k).round(), (top_y * self.k).round(), [c.r, c.g, c.b, c.a], ch.to_string())
                .map(drop)?;
        }
        Ok(())
    }
}

/// Draw `s`, laid out for `lines` lines, in a `w` x `h` pt window at scale
/// `k` and text size `text`, following the live `theme`.
#[allow(clippy::too_many_arguments)]
pub fn draw(
    conn: &mut Connection,
    font: Font,
    icon_font: Option<u32>,
    theme: Semantic,
    s: &Sheet,
    lines: usize,
    w: f32,
    h: f32,
    k: f32,
    text: f32,
) -> io::Result<()> {
    let th = theme;
    let t = text.max(0.5);
    let (title_pt, body_pt) = (TITLE_PT * t, BODY_PT * t);
    let has_icon = icon_font.is_some_and(|id| id != 0);
    let mut fr = conn.frame()?;
    let mut px = Px { fr: &mut fr, k };
    px.boxed(Rect { x: 0.0, y: 0.0, w, h }, th.border_strong(), th.bg_elevated(), 10.0)?;
    let mark_y = (PAD + (title_pt - APP_MARK_SIZE) * 0.5).max(8.0);
    draw_raw_app_mark(px.fr, icon_font, th, PAD, mark_y, k, app_mark_icon(s))?;
    if font.id != 0 {
        let mut y = PAD + title_pt;
        let title_x = PAD + APP_MARK_SIZE + MARK_GAP;
        px.text(
            font,
            title_pt,
            title_x,
            y,
            th.text_primary(),
            truncate(&s.title(), (w - title_x - PAD).max(1.0), title_pt),
        )?;
        for (l, tone) in s.lines().into_iter().take(lines) {
            y += body_pt * LINE;
            let c = match tone {
                Tone::Body => th.text_primary(),
                Tone::Quiet => th.text_secondary(),
                Tone::Marked => th.danger_fg(),
            };
            let text_x = if tone == Tone::Marked && has_icon {
                let icon_y = y - body_pt * 0.35 - ICON_PT * 0.5;
                px.icon(icon_font, ICON_PT, PAD, icon_y, c, phosphor::SHIELD_WARNING)?;
                PAD + ICON_PT + if l.starts_with("  ") { 2.0 } else { 6.0 }
            } else {
                PAD
            };
            px.text(
                font,
                body_pt,
                text_x,
                y,
                c,
                truncate(&l, (w - text_x - PAD).max(1.0), body_pt),
            )?;
        }
    }
    let sheet_rows = s.rows();
    let focus = s.focus.min(sheet_rows.len().saturating_sub(1));
    for (i, (row, r)) in sheet_rows.iter().zip(rows_for(lines, sheet_rows.len(), w, t)).enumerate() {
        if i == focus {
            px.focus_ring(r, th, 6.0)?;
        }
        let is_primary = *row == Row::Install;
        let label_fg = if is_primary {
            px.fill(r, th.accent_fill(), 6.0)?;
            th.text_on_accent()
        } else {
            px.boxed(r, th.border_strong(), th.bg_canvas(), 6.0)?;
            th.text_primary()
        };
        let row_icon = match row {
            Row::Install => Some(phosphor::DOWNLOAD_SIMPLE),
            Row::RebuildFromSource => Some(phosphor::HAMMER),
            Row::NotNow => None,
        };
        let label_x = if let (Some(ch), true) = (row_icon, has_icon) {
            let icon_y = r.y + (r.h - ICON_PT) * 0.5;
            px.icon(icon_font, ICON_PT, r.x + ROW_PAD_X, icon_y, label_fg, ch)?;
            r.x + ROW_PAD_X + ICON_PT + ROW_ICON_GAP
        } else {
            r.x + ROW_PAD_X
        };
        if font.id != 0 {
            px.text(font, body_pt, label_x, r.y + r.h / 2.0 + body_pt * 0.35, label_fg, s.label(*row).into())?;
        }
    }
    drop(px);
    fr.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    use crate::sheet::{described, Adding};
    use opifex::proto::Described;

    fn same_rgba(actual: [f32; 4], expected: pergola::Color) -> bool {
        (actual[0] - expected.r).abs() < 1e-4
            && (actual[1] - expected.g).abs() < 1e-4
            && (actual[2] - expected.b).abs() < 1e-4
            && (actual[3] - expected.a).abs() < 1e-4
    }

    fn capture_draw(
        icon_font: Option<u32>,
        theme: Semantic,
        s: &Sheet,
        lines: usize,
        k: f32,
        text: f32,
    ) -> (Vec<RectParams>, Vec<fresco_protocol::TextRunInstallPayload>) {
        let (client_sock, server_sock) = UnixStream::pair().expect("UnixStream::pair");
        let mut conn = Connection::wrap(client_sock).expect("wrap client");
        let mut server = aqueduct::Connection::wrap(server_sock).expect("wrap server");
        let (w, h) = size_for(lines, s.rows().len(), text);
        let sans = Font { id: 1, ascent: 1.025 };
        draw(&mut conn, sans, icon_font, theme, s, lines, w, h, k, text).expect("draw");
        drop(conn);

        let mut rects = Vec::new();
        let mut texts = Vec::new();
        while let Ok(msg) = server.recv_message() {
            match msg.op {
                fresco_protocol::control::OP_SCENE_NODE_SET => {
                    let set: fresco_protocol::SceneNodeSetPayload =
                        fresco_protocol::decode(&msg.payload).expect("decode SceneNodeSetPayload");
                    assert_eq!(set.op_id, fresco_protocol::scene_ops::ATRIUM_CORE_RECT);
                    let rp: RectParams = fresco_protocol::decode(&set.params).expect("decode RectParams");
                    rects.push(rp);
                }
                fresco_protocol::control::OP_TEXT_RUN_INSTALL => {
                    let tr: fresco_protocol::TextRunInstallPayload =
                        fresco_protocol::decode(&msg.payload).expect("decode TextRunInstallPayload");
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
    fn rows_sit_under_the_text_and_clicks_hit_them() {
        for text in [0.85, 1.0, 2.0] {
            let lines = 8;
            let (w, h) = size(lines, text);
            let r = rows(lines, w, text);
            assert!(r[0].y >= PAD + TITLE_PT * text + lines as f32 * BODY_PT * text * LINE);
            assert!(r[1].y + r[1].h <= h - PAD + 0.01);
            for (i, q) in r.iter().enumerate() {
                assert_eq!(hit(lines, w, text, q.x + 3.0, q.y + q.h / 2.0), Some(i));
            }
            let g = guard(lines, w, text);
            assert!(g.contains(r[0].x + 1.0, r[0].y + 1.0) && g.contains(r[1].x + 1.0, r[1].y + r[1].h - 1.0));
        }
        assert_eq!(hit(8, W, 1.0, 1.0, 1.0), None);
    }

    #[test]
    fn geometry_rows_guard_hit_and_size_match_exact_contract() {
        // Exact pre-polish contract for lines=8, text=1.0:
        // head = 20 + 17 + 8*13*1.6 + 16
        let expected_y0 = 20.0_f32 + 17.0 + 8.0 * 13.0 * 1.6 + 16.0;
        let expected_y1 = expected_y0 + 32.0 + 8.0;
        let (w, h) = size(8, 1.0);
        assert!((w - 460.0).abs() < 1e-4);
        assert!((h - (expected_y0 + 2.0 * 32.0 + 8.0 + 20.0)).abs() < 1e-3);

        let r = rows(8, w, 1.0);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0], Rect { x: 20.0, y: expected_y0, w: 420.0, h: 32.0 });
        assert_eq!(r[1], Rect { x: 20.0, y: expected_y1, w: 420.0, h: 32.0 });

        let g = guard(8, w, 1.0);
        assert_eq!(g, Rect { x: 20.0, y: expected_y0, w: 420.0, h: expected_y1 + 32.0 - expected_y0 });

        assert_eq!(hit(8, w, 1.0, 20.0, expected_y0), Some(0));
        assert_eq!(hit(8, w, 1.0, 20.0, expected_y0 + 35.0), None); // inside ROW_GAP
        assert_eq!(hit(8, w, 1.0, 20.0, expected_y1), Some(1));
        assert_eq!(hit(8, w, 1.0, 19.9, expected_y1), None);
    }

    #[test]
    fn theme_for_scheme_follows_light_and_dark() {
        assert_eq!(theme_for_scheme(fresco_protocol::APPEARANCE_LIGHT), Semantic::LIGHT);
        assert_eq!(theme_for_scheme(fresco_protocol::APPEARANCE_DARK), Semantic::DARK);
    }

    #[test]
    fn draw_follows_light_and_dark_themes_emits_app_mark_icons_and_single_cta() {
        let app_sheet = Sheet::new(described(None));
        let catalog_sheet = Sheet::catalog(Adding {
            name: "Example Apps".into(),
            url: "https://apps.example.com/cat/".into(),
            root_sha256: "ab".repeat(32),
            warning: "Apps from this catalog are checked by nobody.".into(),
        });
        assert_eq!(app_mark_icon(&app_sheet), phosphor::PACKAGE);
        assert_eq!(app_mark_icon(&catalog_sheet), phosphor::GLOBE);

        let app_lines = app_sheet.lines().len() + 1;
        let expected_marked = app_sheet.lines().iter().filter(|(_, t)| *t == Tone::Marked).count();
        assert!(expected_marked >= 1, "fixture must include a Tone::Marked line");

        for theme in [Semantic::LIGHT, Semantic::DARK] {
            // App install with icon font available
            let (rects, texts) = capture_draw(Some(7), theme, &app_sheet, app_lines, 1.0, 1.0);

            // Outer frame uses theme border_strong + bg_elevated
            assert!(same_rgba([rects[0].r, rects[0].g, rects[0].b, rects[0].a], theme.border_strong()));
            assert!(same_rgba([rects[1].r, rects[1].g, rects[1].b, rects[1].a], theme.bg_elevated()));

            // AppMark emits 3 brand rects (brand_border, brand_bg, brand_fg bar)
            assert!(same_rgba([rects[2].r, rects[2].g, rects[2].b, rects[2].a], theme.brand_border()));
            assert!(same_rgba([rects[3].r, rects[3].g, rects[3].b, rects[3].a], theme.brand_bg()));
            assert!(same_rgba([rects[4].r, rects[4].g, rects[4].b, rects[4].a], theme.brand_fg()));
            assert_eq!((rects[2].w, rects[2].h), (APP_MARK_SIZE, APP_MARK_SIZE));

            // Strictly <= 1 solid accent_fill CTA per sheet, placed on rows()[0]
            let r = rows(app_lines, size(app_lines, 1.0).0, 1.0);
            let cta_rects: Vec<_> = rects
                .iter()
                .filter(|rp| same_rgba([rp.r, rp.g, rp.b, rp.a], theme.accent_fill()))
                .collect();
            assert_eq!(cta_rects.len(), 1, "at most 1 solid accent_fill CTA per sheet");
            assert_eq!(
                (cta_rects[0].x, cta_rects[0].y, cta_rects[0].w, cta_rects[0].h),
                snap_rect(r[0].x, r[0].y, r[0].w, r[0].h, 1.0)
            );

            // Unmistakable focus ring on default focus = 1 (Not now)
            let focus_rects: Vec<_> = rects
                .iter()
                .filter(|rp| same_rgba([rp.r, rp.g, rp.b, rp.a], theme.focus_ring()))
                .collect();
            assert_eq!(focus_rects.len(), 1);
            let fr1 = r[1].inflate(FOCUS_RING);
            assert_eq!(
                (focus_rects[0].x, focus_rects[0].y, focus_rects[0].w, focus_rects[0].h),
                snap_rect(fr1.x, fr1.y, fr1.w, fr1.h, 1.0)
            );

            // Verified Phosphor icons at 14 pt on icon font id 7
            let icon_runs: Vec<_> = texts.iter().filter(|tr| tr.font_id == 7).collect();
            assert!(icon_runs.iter().all(|tr| (tr.size_px - ICON_PT).abs() < 1e-4));
            assert_eq!(
                icon_runs.iter().filter(|tr| tr.text == phosphor::PACKAGE.to_string() && same_rgba([tr.r, tr.g, tr.b, tr.a], theme.brand_fg())).count(),
                1
            );
            assert_eq!(
                icon_runs.iter().filter(|tr| tr.text == phosphor::SHIELD_WARNING.to_string() && same_rgba([tr.r, tr.g, tr.b, tr.a], theme.danger_fg())).count(),
                expected_marked
            );
            assert_eq!(
                icon_runs.iter().filter(|tr| tr.text == phosphor::DOWNLOAD_SIMPLE.to_string() && same_rgba([tr.r, tr.g, tr.b, tr.a], theme.text_on_accent())).count(),
                1
            );

            // Catalog install uses GLOBE in AppMark
            let cat_lines = catalog_sheet.lines().len() + 1;
            let (_, cat_texts) = capture_draw(Some(7), theme, &catalog_sheet, cat_lines, 1.0, 1.0);
            assert_eq!(
                cat_texts.iter().filter(|tr| tr.font_id == 7 && tr.text == phosphor::GLOBE.to_string()).count(),
                1
            );

            // Graceful fallback when icon_font is None or Some(0): AppMark rects still drawn, 0 icon text runs
            for missing in [None, Some(0)] {
                let (m_rects, m_texts) = capture_draw(missing, theme, &app_sheet, app_lines, 1.0, 1.0);
                assert!(same_rgba([m_rects[2].r, m_rects[2].g, m_rects[2].b, m_rects[2].a], theme.brand_border()));
                assert!(same_rgba([m_rects[3].r, m_rects[3].g, m_rects[3].b, m_rects[3].a], theme.brand_bg()));
                assert!(same_rgba([m_rects[4].r, m_rects[4].g, m_rects[4].b, m_rects[4].a], theme.brand_fg()));
                assert!(m_texts.iter().all(|tr| tr.font_id == 1), "no icon font text runs emitted when unavailable");
                assert!(m_texts.iter().any(|tr| tr.text == "Install"));
                assert!(m_texts.iter().any(|tr| tr.text == "Not now"));
            }
        }

        // Focus ring moves to Install row when focus = 0
        let mut focused_install = Sheet::new(described(None));
        focused_install.focus = 0;
        let r = rows(app_lines, size(app_lines, 1.0).0, 1.0);
        let (rects, _) = capture_draw(Some(7), Semantic::DARK, &focused_install, app_lines, 1.0, 1.0);
        let focus_rects: Vec<_> = rects
            .iter()
            .filter(|rp| same_rgba([rp.r, rp.g, rp.b, rp.a], Semantic::DARK.focus_ring()))
            .collect();
        assert_eq!(focus_rects.len(), 1);
        let fr0 = r[0].inflate(FOCUS_RING);
        assert_eq!(
            (focus_rects[0].x, focus_rects[0].y, focus_rects[0].w, focus_rects[0].h),
            snap_rect(fr0.x, fr0.y, fr0.w, fr0.h, 1.0)
        );
    }

    #[test]
    fn runtime_pin_lines_are_not_truncated_with_marked_icon_inset() {
        let pin = "0123456789abcdef".repeat(3); // exactly 48 chars
        let app = Described {
            runtime_updates: vec![pin.clone()],
            ..described(None)
        };
        let sheet = Sheet::new(app);
        let lines = sheet.lines().len() + 1;
        for text in [0.85, 1.0, 2.0] {
            let (_, texts) = capture_draw(Some(7), Semantic::LIGHT, &sheet, lines, 1.0, text);
            assert!(
                texts.iter().any(|tr| tr.font_id == 1 && tr.text == pin),
                "48-char runtime pin must remain untruncated at text scale {text}"
            );
        }
    }

    #[test]
    fn source_provenance_renders_quiet_without_breaking_cta_or_guard_geometry() {
        let published_line = "Source: github.com/atrium-os/atrium@a1b2c3d4e5f6 (cargo)";
        let with_src = Sheet::new(Described {
            source_summary: Some(published_line.into()),
            ..described(None)
        });
        let without_src = Sheet::new(described(None));

        assert_eq!(without_src.rows().len(), 2);
        assert_eq!(with_src.rows().len(), 3);

        for (sheet, expected) in [
            (&with_src, published_line),
            (&without_src, opifex::proto::SOURCE_NOT_PUBLISHED),
        ] {
            let lines = sheet.lines().len() + 1;
            let n = sheet.rows().len();
            let (w, h) = size_for(lines, n, 1.0);
            let r = rows_for(lines, n, w, 1.0);
            let g = guard_for(lines, n, w, 1.0);
            assert_eq!(r.len(), n);
            assert!(r[n - 1].y + r[n - 1].h <= h - PAD + 0.01);
            for (i, rect) in r.iter().enumerate() {
                assert_eq!(hit_for(lines, n, w, 1.0, rect.x + 5.0, rect.y + 5.0), Some(i));
            }
            assert!(g.contains(r[0].x + 1.0, r[0].y + 1.0));
            assert!(g.contains(r[n - 1].x + 1.0, r[n - 1].y + r[n - 1].h - 1.0));

            for theme in [Semantic::LIGHT, Semantic::DARK] {
                let (rects, texts) = capture_draw(Some(7), theme, sheet, lines, 1.0, 1.0);
                // Published or absent source line renders in text_secondary (Tone::Quiet).
                assert!(
                    texts.iter().any(|tr| {
                        tr.font_id == 1
                            && tr.text == expected
                            && same_rgba([tr.r, tr.g, tr.b, tr.a], theme.text_secondary())
                    }),
                    "expected quiet source provenance text {expected:?} to render"
                );
                // Strictly <= 1 solid accent_fill CTA per sheet, always on Install (r[0]).
                let cta_rects: Vec<_> = rects
                    .iter()
                    .filter(|rp| same_rgba([rp.r, rp.g, rp.b, rp.a], theme.accent_fill()))
                    .collect();
                assert_eq!(cta_rects.len(), 1);
                assert_eq!(
                    (cta_rects[0].x, cta_rects[0].y, cta_rects[0].w, cta_rects[0].h),
                    snap_rect(r[0].x, r[0].y, r[0].w, r[0].h, 1.0)
                );
            }
        }
    }

    #[test]
    fn three_row_rebuild_from_source_layout_hits_all_rows_and_keeps_single_cta() {
        let with_src = Sheet::new(Described {
            source_summary: Some("Source: github.com/atrium-os/atrium@a1b2c3d4e5f6 (cargo)".into()),
            ..described(None)
        });
        let lines = with_src.lines().len() + 1;

        for text in [0.85, 1.0, 2.0] {
            let (w, h) = size_for(lines, 3, text);
            let r = rows_for(lines, 3, w, text);
            assert_eq!(r.len(), 3);
            assert!(r[0].y >= PAD + TITLE_PT * text + lines as f32 * BODY_PT * text * LINE);
            assert!(r[2].y + r[2].h <= h - PAD + 0.01);
            for (i, q) in r.iter().enumerate() {
                assert_eq!(hit_for(lines, 3, w, text, q.x + 4.0, q.y + q.h / 2.0), Some(i));
            }
            // Gaps between rows hit nothing.
            assert_eq!(hit_for(lines, 3, w, text, r[0].x + 4.0, r[0].y + r[0].h + 2.0), None);
            assert_eq!(hit_for(lines, 3, w, text, r[1].x + 4.0, r[1].y + r[1].h + 2.0), None);
            let g = guard_for(lines, 3, w, text);
            for q in &r {
                assert!(g.contains(q.x + 1.0, q.y + 1.0));
                assert!(g.contains(q.x + q.w - 1.0, q.y + q.h - 1.0));
            }
        }

        let (w, _) = size_for(lines, 3, 1.0);
        let r = rows_for(lines, 3, w, 1.0);
        for theme in [Semantic::LIGHT, Semantic::DARK] {
            let (rects, texts) = capture_draw(Some(7), theme, &with_src, lines, 1.0, 1.0);
            // Strictly 1 accent_fill CTA (Install = r[0]), RebuildFromSource = r[1] is secondary.
            let cta_rects: Vec<_> = rects
                .iter()
                .filter(|rp| same_rgba([rp.r, rp.g, rp.b, rp.a], theme.accent_fill()))
                .collect();
            assert_eq!(cta_rects.len(), 1);
            assert_eq!(
                (cta_rects[0].x, cta_rects[0].y, cta_rects[0].w, cta_rects[0].h),
                snap_rect(r[0].x, r[0].y, r[0].w, r[0].h, 1.0)
            );
            // Default focus ring sits on r[2] (Not now), NEVER on Install or RebuildFromSource.
            let focus_rects: Vec<_> = rects
                .iter()
                .filter(|rp| same_rgba([rp.r, rp.g, rp.b, rp.a], theme.focus_ring()))
                .collect();
            assert_eq!(focus_rects.len(), 1);
            let fr2 = r[2].inflate(FOCUS_RING);
            assert_eq!(
                (focus_rects[0].x, focus_rects[0].y, focus_rects[0].w, focus_rects[0].h),
                snap_rect(fr2.x, fr2.y, fr2.w, fr2.h, 1.0)
            );
            // All three labels and both verified Phosphor row icons render cleanly.
            assert!(texts.iter().any(|tr| tr.font_id == 1 && tr.text == "Install"));
            assert!(texts.iter().any(|tr| tr.font_id == 1 && tr.text == "Rebuild from source" && same_rgba([tr.r, tr.g, tr.b, tr.a], theme.text_primary())));
            assert!(texts.iter().any(|tr| tr.font_id == 1 && tr.text == "Not now" && same_rgba([tr.r, tr.g, tr.b, tr.a], theme.text_primary())));
            assert_eq!(
                texts.iter().filter(|tr| tr.font_id == 7 && tr.text == phosphor::HAMMER.to_string() && same_rgba([tr.r, tr.g, tr.b, tr.a], theme.text_primary())).count(),
                1
            );
            // Graceful fallback with no icon font: all 3 labels still render, 0 icon runs.
            let (_, m_texts) = capture_draw(None, theme, &with_src, lines, 1.0, 1.0);
            assert!(m_texts.iter().all(|tr| tr.font_id == 1));
            assert!(m_texts.iter().any(|tr| tr.text == "Rebuild from source"));
        }
    }
}
