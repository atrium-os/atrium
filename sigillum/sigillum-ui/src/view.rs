//! Drawing a sheet. PIN and passcode bullets are rects, never glyphs, so
//! frescod never receives what was typed, not even as glyph ids.
//!
//! Layout is in points and grows with the system text size; only what is
//! drawn is in device pixels, at the window's scale
//! (resolution-independence.md §3, §6).

use std::io;

use fresco_client::{Connection, FrameBuilder};
use fresco_protocol::RectParams;
use pergola::surface::{hairline, snap_rect};
use pergola::theme::{font, Semantic};
use pergola::widgets::phosphor;
use sigillum_proto::ui::{Choice, Sheet};

use crate::sheet::{Stage, State};

/// The sheet's least size in points at text size 1.
pub const W: f32 = 440.0;
pub const H: f32 = 260.0;
/// Gutters stay put; everything below is sized from text.
const PAD: f32 = 20.0;
const ROW_GAP: f32 = 8.0;
const TITLE_PT: f32 = 17.0;
const TITLE_GAP: f32 = 10.0;
const BODY_PT: f32 = 13.0;
const ROW_H: f32 = 32.0;
const ROW_ICON_PT: f32 = 14.0;
const ROW_ICON_GAP: f32 = 8.0;
const BULLET: f32 = 8.0;
const CHAR_PT: f32 = 7.0;

/// Device px per pt (the window's scale) and the system text size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Scale {
    pub k: f32,
    pub text: f32,
}

impl Default for Scale {
    fn default() -> Self {
        Scale { k: 1.0, text: 1.0 }
    }
}

/// The font the sheet's text is drawn in, its ascender in em, and the
/// optional Phosphor icon font id (`pergola::theme::font::ICONS`).
/// frescod places a text run by the top of its em box, one ascender above
/// the baseline (fresco-protocol's `TextRunInstallPayload`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Font {
    pub id: u32,
    pub ascent: f32,
    pub icons: Option<u32>,
}

impl Font {
    /// IBM Plex Sans's, should frescod not say.
    const ASCENT: f32 = 1.025;

    pub fn open(conn: &mut Connection) -> Font {
        let (id, ascent) = match conn.font_open(font::SANS) {
            Ok(f) if f.units_per_em > 0 && f.ascent_units > 0 => (f.font_id, f.ascent_units as f32 / f.units_per_em as f32),
            Ok(f) => (f.font_id, Self::ASCENT),
            Err(_) => (0, Self::ASCENT),
        };
        let icons = conn.font_open(font::ICONS).ok().map(|f| f.font_id).filter(|&fid| fid != 0);
        Font { id, ascent, icons }
    }
}

/// Verified Phosphor Regular glyph for the sheet's `AppMark` emblem.
pub fn sheet_icon(sheet: &Sheet) -> char {
    match sheet {
        Sheet::Register { .. } | Sheet::Assert { .. } | Sheet::Verify { .. } => phosphor::FINGERPRINT,
        Sheet::EnrolKey { .. } | Sheet::RemoveKey { .. } => phosphor::KEY,
        Sheet::Certificates { .. } => phosphor::CERTIFICATE,
    }
}

/// Verified Phosphor Regular glyph drawn as a horizontal inset inside an
/// existing row rect (`None` for Cancel).
pub fn row_icon(choice: Choice) -> Option<char> {
    match choice {
        Choice::Device(_) => Some(phosphor::USB),
        Choice::Platform | Choice::Passkey(_) => Some(phosphor::FINGERPRINT),
        Choice::Passcode => Some(phosphor::PASSWORD),
        Choice::Certificate(_) => Some(phosphor::CERTIFICATE),
        Choice::Cancel => None,
    }
}

/// Logical-point `y` for the `22×22` `AppMark` emblem left of the title
/// baseline `title_y`: centered on the title's cap box while clearing the
/// first body line below it even at clamped small text scales.
fn app_mark_y(title_y: f32, title_pt: f32, body_pt: f32) -> f32 {
    let ideal = title_y - title_pt * 0.36 - atrium_chrome::APP_MARK_SIZE * 0.5;
    let first_line_y = title_y + body_pt * 1.6;
    let max_y = first_line_y - body_pt - atrium_chrome::APP_MARK_SIZE - 2.0;
    ideal.min(max_y).max(6.0)
}

/// The status line under the sheet's text, if its stage has one.
fn status(s: &State) -> Option<&'static str> {
    match &s.stage {
        Stage::Touch { .. } => Some("Touch your security key now."),
        Stage::Working { .. } => Some("Waiting for your security key\u{2026}"),
        Stage::Arca => Some("Using the passkey on this device\u{2026}"),
        Stage::Pin { .. } => Some("Enter the PIN of your security key, then press Enter."),
        Stage::Passcode => Some("Enter your passcode, then press Enter."),
        Stage::Choose => None,
    }
}

/// The height the sheet's content takes at text size `t`: its text from
/// the top (a notice and a status line when `extra`, else as the stage
/// has them), the secret field when it takes one (or `extra`), then the
/// rows from the foot.
fn need(s: &State, t: f32, extra: bool) -> f32 {
    let lines = s.text().1.len() as f32;
    let n = s.rows.len() as f32;
    let notes = if extra { 2.0 } else { s.notice.is_some() as u8 as f32 + status(s).is_some() as u8 as f32 };
    let field = if extra || s.takes_secret() { 12.0 + ROW_H * t } else { BODY_PT * t * 0.3 };
    let top = PAD + TITLE_PT * t + lines * BODY_PT * t * 1.6 + notes * BODY_PT * t * 1.8 + field;
    top + ROW_GAP + n * ROW_H * t + (n - 1.0).max(0.0) * ROW_GAP + PAD
}

/// The sheet's least size in points at text size `text`: only the gutters
/// don't grow with it, and it is tall enough for any of its stages.
pub fn size(s: &State, text: f32) -> (f32, f32) {
    let t = text.max(0.5);
    ((W - 2.0 * PAD) * t + 2.0 * PAD, ((H - 2.0 * PAD) * t + 2.0 * PAD).max(need(s, t, true).ceil()))
}

/// The text size the sheet lays out at in a window `h` pt tall: the
/// system's, or less when the window is too short for its content at that
/// size (the WM keeps a window inside the screen's free area, which can be
/// shorter than the sheet's least size), so the text never runs into the
/// rows.
pub fn fit(s: &State, h: f32, text: f32) -> f32 {
    let a = need(s, 0.0, false);
    let b = need(s, 1.0, false) - a;
    ((h - a) / b).min(text).max(0.5)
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
}

/// The rows' rects in points, bottom-up from the sheet's foot (Cancel last).
pub fn rows(s: &State, w: f32, h: f32, text: f32) -> Vec<Rect> {
    let n = s.rows.len() as f32;
    let row_h = ROW_H * text;
    let top = h - PAD - n * row_h - (n - 1.0) * ROW_GAP;
    (0..s.rows.len()).map(|i| Rect { x: PAD, y: top + i as f32 * (row_h + ROW_GAP), w: w - 2.0 * PAD, h: row_h }).collect()
}

/// Which row a click at (x, y), in points, hit.
pub fn hit(s: &State, w: f32, h: f32, text: f32, x: f32, y: f32) -> Option<usize> {
    if s.takes_secret() {
        return None;
    }
    rows(s, w, h, fit(s, h, text)).iter().position(|r| r.contains(x, y))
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

fn rgba(c: pergola::Color) -> [f32; 4] {
    [c.r, c.g, c.b, c.a]
}

/// Emits points as device pixels.
struct Px<'f, 'a> {
    fr: &'f mut FrameBuilder<'a>,
    k: f32,
}

impl Px<'_, '_> {
    fn params(&self, x: f32, y: f32, w: f32, h: f32, c: pergola::Color, radius: f32) -> RectParams {
        RectParams { x, y, w: w.max(0.0), h: h.max(0.0), r: c.r, g: c.g, b: c.b, a: c.a, radius: radius * self.k }
    }

    fn rect(&mut self, r: Rect, c: pergola::Color, radius: f32) -> io::Result<()> {
        let (x, y, w, h) = snap_rect(r.x, r.y, r.w, r.h, self.k);
        let p = self.params(x, y, w, h, c, radius);
        self.fr.rect(p).map(drop)
    }

    /// A box with a 1 pt edge: the edge is a whole number of device
    /// pixels on every side.
    fn boxed(&mut self, r: Rect, edge: pergola::Color, fill: pergola::Color, radius: f32) -> io::Result<()> {
        let (x, y, w, h) = snap_rect(r.x, r.y, r.w, r.h, self.k);
        let b = hairline(self.k);
        let p = self.params(x, y, w, h, edge, radius);
        self.fr.rect(p)?;
        let p = self.params(x + b, y + b, w - 2.0 * b, h - 2.0 * b, fill, (radius - 1.0).max(0.0));
        self.fr.rect(p).map(drop)
    }

    /// A run with its baseline at `y` (pt), on a device pixel. The wire
    /// takes the top of the em box, one ascender above the baseline.
    fn text(&mut self, font: Font, size: f32, x: f32, y: f32, c: pergola::Color, s: String) -> io::Result<()> {
        let px = size * self.k;
        let top = (y * self.k).round() - font.ascent * px;
        self.fr.text_run(font.id, px, (x * self.k).round(), top, rgba(c), s).map(drop)
    }

    /// A Phosphor Regular glyph (`font::ICONS`), placed by its em-box top `(x, y)` in pt.
    fn icon(&mut self, font_id: u32, size: f32, x: f32, y: f32, c: pergola::Color, ch: char) -> io::Result<()> {
        let px = size * self.k;
        self.fr.text_run(font_id, px, (x * self.k).round(), (y * self.k).round(), rgba(c), ch.to_string()).map(drop)
    }
}

/// Draw the sheet laid out in a `w` x `h` pt window using the live system theme.
pub fn draw(conn: &mut Connection, font: Font, theme: Semantic, s: &State, w: f32, h: f32, sc: Scale) -> io::Result<()> {
    let t = theme;
    let tx = fit(s, h, sc.text);
    let (title_pt, body_pt) = (TITLE_PT * tx, BODY_PT * tx);
    let mut fr = conn.frame()?;
    let mut px = Px { fr: &mut fr, k: sc.k };
    px.boxed(Rect { x: 0.0, y: 0.0, w, h }, t.border_strong(), t.bg_elevated(), 10.0)?;
    let (title, lines) = s.text();
    let mut y = PAD + title_pt;
    let mark_y = app_mark_y(y, title_pt, body_pt);
    atrium_chrome::draw_raw_app_mark(px.fr, font.icons, t, PAD, mark_y, sc.k, sheet_icon(&s.sheet))?;
    let title_x = PAD + atrium_chrome::APP_MARK_SIZE + TITLE_GAP;
    if font.id != 0 {
        px.text(font, title_pt, title_x, y, t.text_primary(), truncate(&title, (w - title_x - PAD).max(1.0), title_pt))?;
        for l in &lines {
            y += body_pt * 1.6;
            px.text(font, body_pt, PAD, y, t.text_secondary(), truncate(l, w - 2.0 * PAD, body_pt))?;
        }
        let status = status(s);
        if let Some(n) = s.notice {
            y += body_pt * 1.8;
            px.text(font, body_pt, PAD, y, t.danger_fg(), n.to_string())?;
        }
        if let Some(st) = status {
            y += body_pt * 1.8;
            px.text(font, body_pt, PAD, y, t.text_primary(), st.to_string())?;
        }
    }
    if s.takes_secret() {
        // The secret field: an outlined box with one bullet rect per byte
        // (never glyphs, so frescod never receives typed characters).
        let field = Rect { x: PAD, y: y + 12.0, w: w - 2.0 * PAD, h: ROW_H * tx };
        px.boxed(field, t.focus_ring(), t.bg_canvas(), 5.0)?;
        let (bullet, step) = (BULLET * tx, (BULLET + 4.0) * tx);
        let max = ((field.w - 2.0 * PAD) / step).floor() as usize;
        let cy = field.y + (field.h - bullet) / 2.0;
        for i in 0..s.bullets().min(max) {
            px.rect(Rect { x: field.x + 10.0 + i as f32 * step, y: cy, w: bullet, h: bullet }, t.text_primary(), bullet / 2.0)?;
        }
    }
    for (i, (row, r)) in s.rows.iter().zip(rows(s, w, h, tx)).enumerate() {
        let focused = i == s.focus && !s.takes_secret();
        let edge = if focused { t.focus_ring() } else { t.border_default() };
        px.boxed(r, edge, t.bg_canvas(), 6.0)?;
        let mut label_x = r.x + 12.0;
        let mut label_w = (r.w - 24.0).max(1.0);
        if let (Some(fid), Some(glyph)) = (font.icons.filter(|&id| id != 0), row_icon(row.choice)) {
            let ic_color = if focused { t.accent_fg() } else { t.text_secondary() };
            let ic_y = r.y + (r.h - ROW_ICON_PT) * 0.5;
            px.icon(fid, ROW_ICON_PT, label_x, ic_y, ic_color, glyph)?;
            let inset = ROW_ICON_PT + ROW_ICON_GAP;
            label_x += inset;
            label_w = (label_w - inset).max(1.0);
        }
        if font.id != 0 {
            px.text(font, body_pt, label_x, r.y + r.h / 2.0 + body_pt * 0.35, t.text_primary(), truncate(&row.label, label_w, body_pt))?;
        }
    }
    drop(px);
    fr.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sigillum_proto::client::Purpose;
    use sigillum_proto::ui::{DeviceView, Sheet, ToUi};

    fn sheet() -> State {
        let key = DeviceView { id: 9, name: "YubiKey".into() };
        State::new(1, Sheet::Verify { requester: "Lock screen".into(), user: "alice".into(), purpose: Purpose::Unlock, key: true }, vec![key])
    }

    #[test]
    fn rows_grow_with_the_text_size_and_stay_inside_the_sheet() {
        let s = sheet();
        for text in [0.85, 1.0, 1.5, 2.0] {
            let (w, h) = size(&s, text);
            let rows = rows(&s, w, h, text);
            assert_eq!(rows[0].h, ROW_H * text);
            // Below the title, the body and the status line.
            let body_end = PAD + TITLE_PT * text + 2.0 * BODY_PT * text * 1.8;
            assert!(rows[0].y > body_end, "text {text}: rows start at {} under text ending {body_end}", rows[0].y);
            assert!(rows.last().unwrap().y + rows.last().unwrap().h <= h - PAD + 0.01);
        }
        assert!(size(&s, 1.0).0 == W && size(&s, 1.0).1 >= H);
    }

    #[test]
    fn every_stage_fits_its_least_size_at_the_full_text_size() {
        let mut s = sheet();
        for text in [0.85, 1.0, 2.0] {
            let (_, h) = size(&s, text);
            for m in [ToUi::AskPin { key: 1, device: 9, retries: 1, wrong: true }, ToUi::AskPasscode { key: 1, wrong: true }] {
                s.from_broker(&m);
                assert_eq!(fit(&s, h, text), text, "text {text}");
            }
            s = sheet();
            assert_eq!(fit(&s, h, text), text);
        }
    }

    #[test]
    fn a_window_too_short_lays_out_at_a_smaller_text_size_without_overlap() {
        let mut s = sheet();
        s.from_broker(&ToUi::AskPin { key: 1, device: 9, retries: 8, wrong: false });
        // UI size 2 and text 200% on a 1080p monitor: the WM gave 200 pt.
        let (w, h) = (840.0, 200.0);
        let t = fit(&s, h, 2.0);
        assert!(t < 2.0 && t >= 0.5, "{t}");
        let field_end = PAD + TITLE_PT * t + 2.0 * BODY_PT * t * 1.6 + BODY_PT * t * 1.8 + 12.0 + ROW_H * t;
        let rows = rows(&s, w, h, t);
        assert!(rows[0].y >= field_end + ROW_GAP - 0.01, "rows start at {} under a field ending {field_end}", rows[0].y);
    }

    #[test]
    fn a_click_in_points_hits_the_row_under_it_at_any_text_size() {
        let s = sheet();
        for text in [1.0, 2.0] {
            let (w, h) = size(&s, text);
            for (i, r) in rows(&s, w, h, text).iter().enumerate() {
                assert_eq!(hit(&s, w, h, text, r.x + 5.0, r.y + r.h / 2.0), Some(i));
            }
        }
    }

    fn capture_draw(
        font: Font,
        theme: Semantic,
        s: &State,
        w: f32,
        h: f32,
        sc: Scale,
    ) -> (Vec<RectParams>, Vec<fresco_protocol::TextRunInstallPayload>) {
        use std::os::unix::net::UnixStream;
        let (client_sock, server_sock) = UnixStream::pair().expect("UnixStream::pair");
        let mut conn = Connection::wrap(client_sock).expect("wrap client");
        let mut server = aqueduct::Connection::wrap(server_sock).expect("wrap server");

        draw(&mut conn, font, theme, s, w, h, sc).expect("draw");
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
                fresco_protocol::control::OP_SCENE_FRAME_BEGIN | fresco_protocol::control::OP_SCENE_FRAME_END => {}
                other => panic!("unexpected wire op {other:#x}"),
            }
        }
        (rects, texts)
    }

    fn rgba_eq(actual: [f32; 4], expected: pergola::Color) -> bool {
        (actual[0] - expected.r).abs() < 1e-4
            && (actual[1] - expected.g).abs() < 1e-4
            && (actual[2] - expected.b).abs() < 1e-4
            && (actual[3] - expected.a).abs() < 1e-4
    }

    fn assert_rgba(actual: [f32; 4], expected: pergola::Color) {
        assert!(rgba_eq(actual, expected), "color mismatch: got {actual:?}, expected {expected:?}");
    }

    #[test]
    fn sheet_and_row_icons_match_phosphor_regular_mapping() {
        use sigillum_proto::client::CertPurpose;
        use sigillum_proto::ui::{CertView, PasskeyView};

        assert_eq!(
            sheet_icon(&Sheet::Register { requester: "Nav".into(), rp_id: "a.com".into(), user_name: "u".into(), platform: true }),
            phosphor::FINGERPRINT
        );
        assert_eq!(
            sheet_icon(&Sheet::Assert {
                requester: "Nav".into(),
                rp_id: "a.com".into(),
                passkeys: vec![PasskeyView { id: [1; 16], name: "u".into(), display_name: "U".into() }],
            }),
            phosphor::FINGERPRINT
        );
        assert_eq!(
            sheet_icon(&Sheet::Verify { requester: "Lock".into(), user: "alice".into(), purpose: Purpose::Unlock, key: true }),
            phosphor::FINGERPRINT
        );
        assert_eq!(
            sheet_icon(&Sheet::EnrolKey { requester: "Lock".into(), user: "alice".into(), name: "Blue".into() }),
            phosphor::KEY
        );
        assert_eq!(
            sheet_icon(&Sheet::Certificates {
                requester: "Nav".into(),
                purpose: CertPurpose::TlsClient { host: "a.com".into(), port: 443 },
                sign: true,
                certs: vec![CertView { id: 1, subject: "S".into(), issuer: "I".into(), not_after: "2027-01-01".into(), token: "T".into() }],
            }),
            phosphor::CERTIFICATE
        );

        assert_eq!(row_icon(Choice::Device(1)), Some(phosphor::USB));
        assert_eq!(row_icon(Choice::Platform), Some(phosphor::FINGERPRINT));
        assert_eq!(row_icon(Choice::Passkey([2; 16])), Some(phosphor::FINGERPRINT));
        assert_eq!(row_icon(Choice::Passcode), Some(phosphor::PASSWORD));
        assert_eq!(row_icon(Choice::Certificate(3)), Some(phosphor::CERTIFICATE));
        assert_eq!(row_icon(Choice::Cancel), None);
    }

    #[test]
    fn draw_follows_light_and_dark_theme_with_app_mark_row_icons_and_cta_budget() {
        let s = sheet(); // Passcode (focused), Device(9), Cancel
        let (w, h) = size(&s, 1.0);
        let font = Font { id: 1, ascent: Font::ASCENT, icons: Some(2) };
        let row_rects = rows(&s, w, h, 1.0);

        for theme in [Semantic::LIGHT, Semantic::DARK] {
            let (rects, texts) = capture_draw(font, theme, &s, w, h, Scale::default());

            // Sheet frame uses live theme border_strong + bg_elevated.
            assert_rgba([rects[0].r, rects[0].g, rects[0].b, rects[0].a], theme.border_strong());
            assert_rgba([rects[1].r, rects[1].g, rects[1].b, rects[1].a], theme.bg_elevated());

            // Next 3 rects come from atrium_chrome::draw_raw_app_mark (22x22 outer, 20x20 fill, 2x14 bar).
            assert_eq!((rects[2].x, rects[2].w, rects[2].h), (PAD, atrium_chrome::APP_MARK_SIZE, atrium_chrome::APP_MARK_SIZE));
            assert_rgba([rects[2].r, rects[2].g, rects[2].b, rects[2].a], theme.brand_border());
            assert_rgba([rects[3].r, rects[3].g, rects[3].b, rects[3].a], theme.brand_bg());
            assert_rgba([rects[4].r, rects[4].g, rects[4].b, rects[4].a], theme.brand_fg());

            // AppMark glyph + 2 row icons (PASSWORD on Passcode, USB on Device; none on Cancel).
            let icon_runs: Vec<_> = texts.iter().filter(|tr| tr.font_id == 2).collect();
            assert_eq!(icon_runs.len(), 3);
            assert_eq!(icon_runs[0].text, phosphor::FINGERPRINT.to_string());
            assert_eq!(icon_runs[0].size_px, 14.0);
            assert_rgba([icon_runs[0].r, icon_runs[0].g, icon_runs[0].b, icon_runs[0].a], theme.brand_fg());

            // Focused Passcode row icon (accent_fg) and unfocused Device row icon (text_secondary),
            // both strictly inside their rows() rects.
            assert_eq!(icon_runs[1].text, phosphor::PASSWORD.to_string());
            assert_eq!(icon_runs[1].size_px, ROW_ICON_PT);
            assert_rgba([icon_runs[1].r, icon_runs[1].g, icon_runs[1].b, icon_runs[1].a], theme.accent_fg());
            assert!(row_rects[0].contains(icon_runs[1].x, icon_runs[1].y));

            assert_eq!(icon_runs[2].text, phosphor::USB.to_string());
            assert_eq!(icon_runs[2].size_px, ROW_ICON_PT);
            assert_rgba([icon_runs[2].r, icon_runs[2].g, icon_runs[2].b, icon_runs[2].a], theme.text_secondary());
            assert!(row_rects[1].contains(icon_runs[2].x, icon_runs[2].y));

            // Title sits right of AppMark.
            let title_run = texts.iter().find(|tr| tr.font_id == 1 && tr.text.contains("Confirm")).expect("title run");
            assert_eq!(title_run.x, PAD + atrium_chrome::APP_MARK_SIZE + TITLE_GAP);
            assert_rgba([title_run.r, title_run.g, title_run.b, title_run.a], theme.text_primary());

            // Row labels sit horizontally inset past the icon for Passcode/Device, and un-inset for Cancel.
            let passcode_lbl = texts.iter().find(|tr| tr.text == "Use your passcode").expect("passcode label");
            assert_eq!(passcode_lbl.x, row_rects[0].x + 12.0 + ROW_ICON_PT + ROW_ICON_GAP);
            let cancel_lbl = texts.iter().find(|tr| tr.text == "Cancel").expect("cancel label");
            assert_eq!(cancel_lbl.x, row_rects[2].x + 12.0);

            // Restraint budget: <= 1 accent_fill CTA rect (0 for choice rows).
            let accent_fill_count = rects
                .iter()
                .filter(|r| rgba_eq([r.r, r.g, r.b, r.a], theme.accent_fill()))
                .count();
            assert!(accent_fill_count <= 1, "expected <= 1 accent_fill CTA, got {accent_fill_count}");
        }

        // Light vs Dark background fills actually differ.
        let (light_rects, _) = capture_draw(font, Semantic::LIGHT, &s, w, h, Scale::default());
        let (dark_rects, _) = capture_draw(font, Semantic::DARK, &s, w, h, Scale::default());
        assert!(!rgba_eq([light_rects[1].r, light_rects[1].g, light_rects[1].b, light_rects[1].a], Semantic::DARK.bg_elevated()));
        assert!(rgba_eq([dark_rects[1].r, dark_rects[1].g, dark_rects[1].b, dark_rects[1].a], Semantic::DARK.bg_elevated()));
    }

    #[test]
    fn missing_icon_font_falls_back_gracefully_without_wasted_inset() {
        let s = sheet();
        let (w, h) = size(&s, 1.0);
        let row_rects = rows(&s, w, h, 1.0);
        for missing in [None, Some(0)] {
            let font = Font { id: 1, ascent: Font::ASCENT, icons: missing };
            let (rects, texts) = capture_draw(font, Semantic::LIGHT, &s, w, h, Scale::default());
            // AppMark still emits its 3 brand rects cleanly.
            assert_rgba([rects[2].r, rects[2].g, rects[2].b, rects[2].a], Semantic::LIGHT.brand_border());
            assert_rgba([rects[3].r, rects[3].g, rects[3].b, rects[3].a], Semantic::LIGHT.brand_bg());
            assert_rgba([rects[4].r, rects[4].g, rects[4].b, rects[4].a], Semantic::LIGHT.brand_fg());
            // No icon text runs are emitted; row labels stay at x + 12.0.
            assert!(texts.iter().all(|tr| tr.font_id == 1));
            let passcode_lbl = texts.iter().find(|tr| tr.text == "Use your passcode").expect("passcode label");
            assert_eq!(passcode_lbl.x, row_rects[0].x + 12.0);
        }
    }

    #[test]
    fn pin_and_passcode_bullets_remain_rects_and_never_emit_glyphs() {
        use crate::keymap::Key;
        let font = Font { id: 1, ascent: Font::ASCENT, icons: Some(2) };
        let secret = b"948271";

        for (msg, label) in [
            (ToUi::AskPin { key: 1, device: 9, retries: 8, wrong: false }, "pin"),
            (ToUi::AskPasscode { key: 1, wrong: false }, "passcode"),
        ] {
            let mut s = sheet();
            s.from_broker(&msg);
            for &b in secret {
                s.key(Key::Char(b), [0; 16]);
            }
            assert!(s.takes_secret(), "{label}");
            assert_eq!(s.bullets(), secret.len(), "{label}");

            let (w, h) = size(&s, 1.0);
            // Pointer clicks remain ignored while taking a secret.
            for r in rows(&s, w, h, 1.0) {
                assert_eq!(hit(&s, w, h, 1.0, r.x + 5.0, r.y + r.h / 2.0), None);
            }

            let (rects, texts) = capture_draw(font, Semantic::DARK, &s, w, h, Scale::default());
            let bullet_rects: Vec<_> = rects
                .iter()
                .filter(|r| {
                    (r.w - BULLET).abs() < 1e-3
                        && (r.h - BULLET).abs() < 1e-3
                        && (r.radius - BULLET / 2.0).abs() < 1e-3
                        && rgba_eq([r.r, r.g, r.b, r.a], Semantic::DARK.text_primary())
                })
                .collect();
            assert_eq!(bullet_rects.len(), secret.len(), "{label}: expected one rect bullet per secret byte");

            // No text run may contain any secret digit or bullet character.
            for tr in &texts {
                assert!(!tr.text.contains("948271"), "{label}: secret leaked into text run {:?}", tr.text);
                assert!(!tr.text.contains('\u{2022}'), "{label}: bullet glyph emitted instead of rect");
                for &b in secret {
                    assert!(!tr.text.contains(b as char), "{label}: secret byte leaked into {:?}", tr.text);
                }
            }
        }
    }

    #[test]
    fn geometry_invariants_hold_unchanged_across_all_system_text_scales() {
        let s = sheet();
        for text in [0.85, 1.0, 1.15, 1.3, 1.5, 1.75, 2.0] {
            let expected_w = (W - 2.0 * PAD) * text + 2.0 * PAD;
            let (w, h) = size(&s, text);
            assert_eq!(w, expected_w);
            assert_eq!(fit(&s, h, text), text);
            let rs = rows(&s, w, h, text);
            assert_eq!(rs.len(), s.rows.len());
            let row_h = ROW_H * text;
            let expected_top = h - PAD - rs.len() as f32 * row_h - (rs.len() as f32 - 1.0) * ROW_GAP;
            for (i, r) in rs.iter().enumerate() {
                assert_eq!(r.x, PAD);
                assert_eq!(r.w, w - 2.0 * PAD);
                assert_eq!(r.h, row_h);
                assert!((r.y - (expected_top + i as f32 * (row_h + ROW_GAP))).abs() < 1e-4);
                assert_eq!(hit(&s, w, h, text, r.x + 1.0, r.y + r.h * 0.5), Some(i));
            }
            // AppMark clears the first body line at every scale.
            let title_pt = TITLE_PT * text;
            let body_pt = BODY_PT * text;
            let title_y = PAD + title_pt;
            let my = app_mark_y(title_y, title_pt, body_pt);
            assert!(my >= 6.0);
            let first_line_top = title_y + body_pt * 1.6 - Font::ASCENT * body_pt;
            assert!(my + atrium_chrome::APP_MARK_SIZE < first_line_top, "text {text}: AppMark bottom collides with body");
        }
    }
}
