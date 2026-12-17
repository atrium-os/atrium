//! forum-overview — Forum's window switcher, drawn with Pergola.
//!
//! Renders over the §4 architectural wallpaper (Light/Dark synced with the
//! system appearance) using Phosphor icons and Atrium's card/focus-ring
//! tokens. Clicking any window card asks `forum-wm` (`Intent::Focus`) to
//! focus it and exits; `Esc` closes without focusing.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use forum_ctl::{Intent, Reply};
use fresco_protocol::WindowHints;
use pergola::geom::Rect;
use pergola::theme::{font, radius, space, stroke, type_size, Semantic, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{phosphor, Glyph};
use pergola::{draw_wallpaper, App, Color, Mutable, SizeSpec, StepResult, TextStyle, Window, WindowDesc};

fn socket() -> std::path::PathBuf {
    forum_ctl::default_socket_path()
}

fn em(pt: f32) -> f32 {
    pergola::theme::size::em(pt)
}

const MAX_OVERVIEW_CARDS: usize = 64;

fn card_count_clamped(len: usize) -> usize {
    len.clamp(1, MAX_OVERVIEW_CARDS)
}

fn focused_surface_index(surface_ids: &[u32], focus_id: u32) -> Option<usize> {
    surface_ids.iter().position(|&id| id == focus_id)
}

fn card_widget_key(idx: usize) -> u64 {
    100u64.saturating_add(idx as u64)
}

/// Verified Phosphor glyph and semantic accent tint for each Atrium app key.
fn app_glyph(key: &str, t: Semantic) -> (char, Color) {
    let s = key.to_ascii_lowercase();
    if s.contains("stoa") || s.contains("term") {
        (phosphor::TERMINAL_WINDOW, t.success_fg())
    } else if s.contains("file") || s.contains("scrinium") || s.contains("folder") {
        (phosphor::FILES, t.accent_fg())
    } else if s.contains("curia") || s.contains("setting") || s.contains("pref") {
        (phosphor::GEAR, t.text_secondary())
    } else if s.contains("nav") || s.contains("brows") || s.contains("web") {
        (phosphor::COMPASS, t.brand_fg())
    } else if s.contains("mail") {
        (phosphor::ENVELOPE, t.info_fg())
    } else if s.contains("cal") || s.contains("fasti") {
        (phosphor::CALENDAR, t.danger_fg())
    } else if s.contains("pdf") {
        (phosphor::FILE_PDF, t.danger_fg())
    } else if s.contains("write") {
        (phosphor::FILE_TEXT, t.brand_fg())
    } else if s.contains("sheet") {
        (phosphor::TABLE, t.success_fg())
    } else if s.contains("slide") {
        (phosphor::PRESENTATION, t.warning_fg())
    } else if s.contains("diag") {
        (phosphor::PRESENTATION_CHART, t.brand_fg())
    } else if s.contains("media") || s.contains("player") {
        (phosphor::FILM_STRIP, t.accent_fg())
    } else if s.contains("edit") || s.contains("artifex") {
        (phosphor::CODE, t.info_fg())
    } else {
        (phosphor::SQUARES_FOUR, t.text_secondary())
    }
}

/// One window in the switcher.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Win {
    surface_id: u32,
    title: String,
    key: String,
    focused: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum OverviewAction {
    Focus(u32),
    Close,
}

struct OverviewView {
    windows: Vec<Win>,
    size: Mutable<(f32, f32)>,
    actions: Rc<RefCell<Vec<OverviewAction>>>,
}

impl View for OverviewView {
    fn render(&self, ctx: &mut Ctx) {
        let t = ctx.theme;
        let (w, h) = self.size.get();

        // §4 architectural cool-stone wallpaper + 64 px grid; clicking backdrop closes.
        ctx.key(1);
        let backdrop = ctx.push(pergola::Node::Rect {
            rect: Rect::new(0.0, 0.0, w, h),
            fill: Color::TRANSPARENT,
            radius: 0.0,
        });
        draw_wallpaper(ctx, w, h);
        let close_q = self.actions.clone();
        ctx.on_click(backdrop, move || close_q.borrow_mut().push(OverviewAction::Close));
        ctx.pop();

        // Heading centered near the top using theme-aware primary text.
        let title_style = TextStyle {
            family: font::SANS.into(),
            size: type_size::XXL,
            weight: Weight::Semibold,
            color: t.text_primary(),
        };
        let title_w = pergola::Node::measure_text("Open Windows", &title_style).w;
        ctx.add(pergola::Node::Text {
            rect: Rect::new((w - title_w) * 0.5, em(72.0), title_w, em(type_size::XXL) * 1.4),
            content: "Open Windows".into(),
            style: title_style,
        });

        let count = card_count_clamped(self.windows.len());
        let gap = space::XL;
        let max_row_w = (w - em(96.0)).max(em(240.0));
        let cw = ((max_row_w - gap * (count - 1) as f32) / count as f32).clamp(em(160.0), em(280.0));
        let ch = (cw * 0.68).round();
        let total = count as f32 * cw + (count - 1) as f32 * gap;
        let x0 = (w - total) * 0.5;
        let y0 = (h - ch) * 0.5 + em(12.0);

        for (i, win) in self.windows.iter().take(MAX_OVERVIEW_CARDS).enumerate() {
            let cx = x0 + i as f32 * (cw + gap);
            ctx.key(card_widget_key(i));

            // Crisp 2 px focus ring around the currently focused window card.
            if win.focused {
                let ring = 2.0;
                ctx.add(pergola::Node::Rect {
                    rect: Rect::new(cx - ring - stroke::DEFAULT, y0 - ring - stroke::DEFAULT, cw + 2.0 * (ring + stroke::DEFAULT), ch + 2.0 * (ring + stroke::DEFAULT)),
                    fill: t.focus_ring(),
                    radius: radius::LG + ring,
                });
                ctx.add(pergola::Node::Rect {
                    rect: Rect::new(cx - stroke::DEFAULT, y0 - stroke::DEFAULT, cw + 2.0 * stroke::DEFAULT, ch + 2.0 * stroke::DEFAULT),
                    fill: t.bg_canvas(),
                    radius: radius::LG + stroke::DEFAULT,
                });
            }

            // Bordered elevated card (`1 px border_default` + `bg_elevated`).
            let outer = Rect::new(cx, y0, cw, ch);
            let card_id = ctx.push(pergola::Node::Rect {
                rect: outer,
                fill: t.border_default(),
                radius: radius::LG,
            });
            let hovered = ctx.is_hovered(card_id);
            let pressed = ctx.is_pressed(card_id);
            let inner_fill = if pressed {
                t.state_pressed().over(t.bg_elevated())
            } else if hovered {
                t.state_hover().over(t.bg_elevated())
            } else {
                t.bg_elevated()
            };
            ctx.add(pergola::Node::Rect {
                rect: Rect::new(cx + stroke::DEFAULT, y0 + stroke::DEFAULT, cw - 2.0 * stroke::DEFAULT, ch - 2.0 * stroke::DEFAULT),
                fill: inner_fill,
                radius: (radius::LG - stroke::DEFAULT).max(0.0),
            });

            // Phosphor icon plate inside card.
            let plate = em(56.0);
            let px = cx + (cw - plate) * 0.5;
            let py = y0 + em(28.0);
            ctx.add(pergola::Node::Rect {
                rect: Rect::new(px, py, plate, plate),
                fill: t.border_default(),
                radius: radius::TILE,
            });
            ctx.add(pergola::Node::Rect {
                rect: Rect::new(px + stroke::DEFAULT, py + stroke::DEFAULT, plate - 2.0 * stroke::DEFAULT, plate - 2.0 * stroke::DEFAULT),
                fill: t.bg_surface(),
                radius: (radius::TILE - stroke::DEFAULT).max(0.0),
            });
            let (glyph, tint) = app_glyph(&win.key, t);
            let glyph_pt = 28.0;
            let gs = em(glyph_pt);
            Glyph::new(glyph)
                .size(glyph_pt)
                .color(tint)
                .at(px + (plate - gs) * 0.5, py + (plate - gs) * 0.5)
                .emit(ctx);

            // Title centered below icon plate.
            let lstyle = TextStyle {
                family: font::SANS.into(),
                size: type_size::MD,
                weight: Weight::Medium,
                color: t.text_primary(),
            };
            let lw = pergola::Node::measure_text(&win.title, &lstyle).w.min(cw - em(24.0));
            ctx.add(pergola::Node::Text {
                rect: Rect::new(cx + (cw - lw) * 0.5, y0 + ch - em(38.0), lw, em(type_size::MD) * 1.4),
                content: win.title.clone(),
                style: lstyle,
            });

            let sid = win.surface_id;
            let q = self.actions.clone();
            ctx.on_click(card_id, move || q.borrow_mut().push(OverviewAction::Focus(sid)));
            ctx.pop();
        }
    }
}

/// Live windows from the WM core, or a sample so it renders standalone.
fn windows() -> Vec<Win> {
    if let Ok(Reply::Surfaces { surfaces, focus }) = forum_ctl::request(socket(), &Intent::ListSurfaces) {
        if !surfaces.is_empty() {
            return surfaces
                .into_iter()
                .map(|s| Win {
                    surface_id: s.surface_id,
                    title: s.owner_app.clone(),
                    key: s.owner_app,
                    focused: s.surface_id == focus,
                })
                .collect();
        }
    }
    [
        (1, "Atrium Edit", "org.atrium.edit", true),
        (2, "Terminal", "org.atrium.terminal", false),
        (3, "Files", "org.atrium.files", false),
    ]
    .iter()
    .map(|(id, t, k, f)| Win {
        surface_id: *id,
        title: (*t).into(),
        key: (*k).into(),
        focused: *f,
    })
    .collect()
}

fn render_overview() -> std::io::Result<()> {
    let mut desc = WindowDesc::new("forum-overview", SizeSpec::FullScreen);
    desc.hints = WindowHints::default();
    let mut win = Window::open(&desc)?;
    let dirty = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let size = Mutable::with_dirty((win.width, win.height), dirty.clone());
    let actions: Rc<RefCell<Vec<OverviewAction>>> = Default::default();
    let view = OverviewView {
        windows: windows(),
        size: size.clone(),
        actions: actions.clone(),
    };
    let mut app = App::new_with_flag(view, dirty);
    win.paint(&mut app)?;
    loop {
        match win.step(&mut app, Some(Duration::from_millis(250)))? {
            StepResult::Closed => return Ok(()),
            StepResult::Event(fresco_client::Event::Key { hid_usage: 0x29, pressed: true, .. }) => return Ok(()),
            _ => {}
        }
        if size.get() != (win.width, win.height) {
            size.set((win.width, win.height));
        }
        for act in std::mem::take(&mut *actions.borrow_mut()) {
            match act {
                OverviewAction::Focus(id) => {
                    let _ = forum_ctl::request(socket(), &Intent::Focus { surface_id: id });
                    return Ok(());
                }
                OverviewAction::Close => return Ok(()),
            }
        }
    }
}

fn print_or_focus(args: &[String]) -> std::io::Result<()> {
    let intent = match args.first().map(String::as_str) {
        Some("focus") => {
            let id: u32 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or_else(|| {
                eprintln!("usage: forum-overview focus <surface_id>");
                std::process::exit(2);
            });
            Intent::Focus { surface_id: id }
        }
        _ => Intent::ListSurfaces,
    };
    match forum_ctl::request(socket(), &intent)? {
        Reply::Surfaces { surfaces, focus } => {
            println!("forum-overview: {} surface(s) (focus={})", surfaces.len(), focus);
            for s in surfaces {
                let star = if s.surface_id == focus { '*' } else { ' ' };
                println!("  {star} #{:<3} {:<24} {:?}", s.surface_id, s.owner_app, s.role);
            }
        }
        Reply::Ack => println!("forum-overview: focus applied"),
        Reply::Err { message } => {
            eprintln!("forum-overview: core refused: {message}");
            std::process::exit(1);
        }
        other => eprintln!("forum-overview: unexpected reply {other:?}"),
    }
    Ok(())
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => render_overview(),
        _ => print_or_focus(&args),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pergola::node::Node;
    use pergola::theme::Semantic;

    #[test]
    fn phosphor_icons_and_bordered_cards_render_in_light_and_dark() {
        for theme in [Semantic::LIGHT, Semantic::DARK] {
            let view = OverviewView {
                windows: vec![
                    Win { surface_id: 1, title: "Mail".into(), key: "org.atrium.mail".into(), focused: true },
                    Win { surface_id: 2, title: "Calendar".into(), key: "org.atrium.calendar".into(), focused: false },
                ],
                size: Mutable::new((1280.0, 720.0)),
                actions: Default::default(),
            };
            let (tree, _) = pergola::view::render(&view, theme);
            assert!(tree.iter().any(|(_, n)| matches!(n, Node::Rect { fill, .. } if *fill == theme.bg_elevated())));
            assert!(tree.iter().any(|(_, n)| matches!(n, Node::Rect { fill, .. } if *fill == theme.focus_ring())));
            assert!(tree.iter().any(|(_, n)| matches!(n, Node::Rect { fill, .. } if *fill == theme.border_default())));
            assert!(tree.iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content == "Open Windows")));
            assert_eq!(app_glyph("org.atrium.mail", theme).0, phosphor::ENVELOPE);
            assert_eq!(app_glyph("org.atrium.calendar", theme).0, phosphor::CALENDAR);
            assert_eq!(app_glyph("org.atrium.curia", theme).0, phosphor::GEAR);
        }
    }
}

#[cfg(test)]
mod w23_tests {
    use super::*;

    #[test]
    fn card_bounds_keys_and_focus_lookup() {
        assert_eq!(card_count_clamped(0), 1);
        assert_eq!(card_count_clamped(5), 5);
        assert_eq!(card_count_clamped(10_000), MAX_OVERVIEW_CARDS);
        assert_eq!(focused_surface_index(&[10, 20, 30], 20), Some(1));
        assert_eq!(focused_surface_index(&[10, 20, 30], 99), None);
        assert_ne!(card_widget_key(0), card_widget_key(1));
        assert!(card_widget_key(0) >= 100);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_card_count_clamped() {
        let n: usize = kani::any();
        let c = card_count_clamped(n);
        assert!(c >= 1 && c <= MAX_OVERVIEW_CARDS);
    }

    #[kani::proof]
    fn verify_focused_surface_index() {
        let ids: [u32; 4] = kani::any();
        let focus: u32 = kani::any();
        match focused_surface_index(&ids, focus) {
            Some(i) => {
                assert!(i < ids.len());
                assert_eq!(ids[i], focus);
            }
            None => {
                assert!(ids[0] != focus && ids[1] != focus && ids[2] != focus && ids[3] != focus);
            }
        }
    }

    #[kani::proof]
    fn verify_card_widget_key_distinct() {
        let a: usize = kani::any();
        let b: usize = kani::any();
        kani::assume(a < MAX_OVERVIEW_CARDS && b < MAX_OVERVIEW_CARDS && a != b);
        let ka = card_widget_key(a);
        let kb = card_widget_key(b);
        assert!(ka != kb && ka >= 100 && kb >= 100);
    }
}
