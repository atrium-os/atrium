//! The dock row (docs/spec/forum.md §6.1): the §4 architectural wallpaper,
//! and centred at the bottom a bordered floating panel holding the
//! Applications button, the pinned apps, and the running apps that are not
//! pinned. A running app has an accent indicator dot under it.
//!
//! Tile sizing scales relative to the display's height (default `10%`,
//! user-configurable in Settings via `forum-ctl`) and respects the system text
//! scale; the dock tells `forum-wm` how tall it draws (`reserve_pt_for`).

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use pergola::geom::Rect;
use pergola::node::Node;
use pergola::theme::{radius, stroke};
use pergola::view::{Ctx, View};
use pergola::widgets::{phosphor, Glyph};
use pergola::{draw_wallpaper, Color, Mutable};

use crate::apps_view::draw_icon;
use crate::pins::Pins;
use crate::persona_view;
use crate::AppEntry;
use portcullis_ipc::CatalogInstance;

fn em(pt: f32) -> f32 {
    pergola::theme::size::em(pt)
}

/// Legacy baseline constants at 100% text / default metrics.
pub const TILE: f32 = 44.0;
pub const GAP: f32 = 11.0;
pub const PAD: f32 = 9.0;
pub const MARGIN: f32 = 11.0;
pub const GLYPH_PT: f32 = 21.0;

/// Relative dock geometry computed from screen height (in pt) and user
/// percentage setting (`forum_ctl::DOCK_SIZE_PERCENTS`, default `10%`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DockMetrics {
    pub tile: f32,
    pub gap: f32,
    pub pad: f32,
    pub margin: f32,
    pub glyph_pt: f32,
    pub reserve_pt: u32,
}

pub fn normalize_dock_pct(pct: u32) -> u32 {
    if forum_ctl::DOCK_SIZE_PERCENTS.contains(&pct) {
        pct
    } else {
        forum_ctl::DOCK_SIZE_DEFAULT_PCT
    }
}

pub fn metrics(screen_h: f32, dock_size_pct: u32) -> DockMetrics {
    let pct = normalize_dock_pct(dock_size_pct);
    let h = if screen_h.is_finite() && screen_h > 0.0 { screen_h } else { 720.0 };
    let target = (h * pct as f32 / 100.0).max(em(58.0));
    let tile = (target / 1.64).clamp(em(36.0), em(80.0)).round();
    let pad = (tile * 0.20).clamp(em(8.0), em(14.0)).round();
    let margin = (tile * 0.24).clamp(em(10.0), em(18.0)).round();
    let gap = (tile * 0.24).clamp(em(10.0), em(16.0)).round();
    let text_scale = pergola::text::text_scale().max(0.5);
    let glyph_pt = (tile * 0.48 / text_scale).clamp(18.0, 36.0).round();
    let reserve_pt = ((tile + 2.0 * pad + margin).ceil() as u32).min(forum_ctl::MAX_RESERVE_PT);
    DockMetrics { tile, gap, pad, margin, glyph_pt, reserve_pt }
}

/// How tall the dock draws from the bottom of a `screen_h` display at `pct`.
pub fn reserve_pt_for(screen_h: f32, dock_size_pct: u32) -> u32 {
    metrics(screen_h, dock_size_pct).reserve_pt
}

/// Default dock reserve height (10% of 720 pt baseline).
pub fn reserve_pt() -> u32 {
    reserve_pt_for(720.0, forum_ctl::DOCK_SIZE_DEFAULT_PCT)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockAction {
    ToggleApps,
    Launch(String),
    /// An instance's tile (personas.md §7): open or raise it in that persona.
    LaunchIn(String, String),
}

/// What the dock shows.
#[derive(Debug, Clone)]
pub struct DockState {
    /// The listed apps (`apps::listed`).
    pub apps: Vec<AppEntry>,
    pub pins: Pins,
    /// Owner uids of the session's surfaces.
    pub running: HashSet<u32>,
    /// The Applications view is up: its button is lit.
    pub apps_open: bool,
    /// User-chosen dock height as percentage of screen height (`8 | 10 | 12 | 15`).
    pub dock_size_pct: u32,
}

impl Default for DockState {
    fn default() -> Self {
        Self {
            apps: Vec::new(),
            pins: Pins::default(),
            running: HashSet::new(),
            apps_open: false,
            dock_size_pct: forum_ctl::DOCK_SIZE_DEFAULT_PCT,
        }
    }
}

/// One entry in the row.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Apps,
    /// An app's tile: its Personal instance (`persona` none), or its instance
    /// in a named persona, which has a tile of its own while it runs.
    App { app: AppEntry, running: bool, persona: Option<CatalogInstance> },
    Divider,
}

impl DockState {
    pub fn is_running(&self, a: &AppEntry) -> bool {
        a.uid.is_some_and(|u| self.running.contains(&u))
    }

    /// `a`'s named-persona instances with windows up.
    fn running_instances<'a>(&'a self, a: &'a AppEntry) -> impl Iterator<Item = &'a CatalogInstance> {
        a.instances.iter().filter(|i| self.running.contains(&i.uid))
    }

    /// The row, left to right. A pinned app's running instances follow its
    /// tile; an app not pinned shows a tile per running instance.
    pub fn items(&self) -> Vec<Item> {
        let mut v = vec![Item::Apps];
        let pinned = self.pins.resolve(&self.apps);
        for a in &pinned {
            v.push(Item::App { app: (*a).clone(), running: self.is_running(a), persona: None });
            v.extend(self.running_instances(a).map(|i| Item::App { app: (*a).clone(), running: true, persona: Some(i.clone()) }));
        }
        let mut others: Vec<Item> = Vec::new();
        for a in self.apps.iter().filter(|a| !pinned.iter().any(|p| p.id == a.id)) {
            if self.is_running(a) {
                others.push(Item::App { app: a.clone(), running: true, persona: None });
            }
            others.extend(self.running_instances(a).map(|i| Item::App { app: a.clone(), running: true, persona: Some(i.clone()) }));
        }
        if !others.is_empty() {
            v.push(Item::Divider);
            v.extend(others);
        }
        v
    }
}

/// Width of an item in the row at `m`.
fn item_w(i: &Item, m: DockMetrics) -> f32 {
    match i {
        Item::Divider => stroke::DEFAULT,
        _ => m.tile,
    }
}

/// Floating panel size `(width_pt, height_pt, margin_pt)` for `items` on a
/// display of height `screen_h` at `dock_size_pct`.
pub fn panel_size(items: &[Item], screen_h: f32, dock_size_pct: u32) -> (f32, f32, f32) {
    let m = metrics(screen_h, dock_size_pct);
    let inner: f32 = items.iter().map(|i| item_w(i, m)).sum::<f32>() + m.gap * (items.len().saturating_sub(1)) as f32;
    let pw = m.pad * 2.0 + inner;
    let ph = m.pad * 2.0 + m.tile;
    (pw, ph, m.margin)
}

/// The panel's rect for `items` on a `w` x `h` window at `dock_size_pct`.
pub fn panel(items: &[Item], w: f32, h: f32, dock_size_pct: u32) -> Rect {
    let (pw, ph, margin) = panel_size(items, h, dock_size_pct);
    Rect::new((w - pw) / 2.0, h - ph - margin, pw, ph)
}

fn render_dock_panel(
    ctx: &mut Ctx,
    s: &DockState,
    items: &[Item],
    m: DockMetrics,
    p: Rect,
    actions: &Rc<RefCell<Vec<DockAction>>>,
) {
    let t = ctx.theme;
    let push_act = |a: DockAction| {
        let q = actions.clone();
        move || q.borrow_mut().push(a.clone())
    };
    // Floating dock container: 1 px border_default + bg_elevated fill (§5).
    ctx.add(Node::Rect { rect: p, fill: t.border_default(), radius: radius::LG });
    ctx.add(Node::Rect {
        rect: Rect::new(
            p.x() + stroke::DEFAULT,
            p.y() + stroke::DEFAULT,
            (p.w() - 2.0 * stroke::DEFAULT).max(0.0),
            (p.h() - 2.0 * stroke::DEFAULT).max(0.0),
        ),
        fill: t.bg_elevated(),
        radius: (radius::LG - stroke::DEFAULT).max(0.0),
    });

    let tile = m.tile;
    let gs = em(m.glyph_pt);
    let mut x = p.x() + m.pad;
    let y = p.y() + m.pad;
    for (k, it) in items.iter().enumerate() {
        match it {
            Item::Divider => {
                ctx.add(Node::Rect {
                    rect: Rect::new(x, y + (tile * 0.16).round(), stroke::DEFAULT, tile - (tile * 0.32).round()),
                    fill: t.border_default(),
                    radius: 0.0,
                });
            }
            Item::Apps => {
                ctx.key(10);
                let r = Rect::new(x, y, tile, tile);
                let id = ctx.push(Node::Rect { rect: r, fill: Color::TRANSPARENT, radius: radius::TILE });
                let base = if s.apps_open { t.accent_fill() } else { t.bg_surface() };
                let fill = if ctx.is_pressed(id) {
                    t.state_pressed().over(base)
                } else if ctx.is_hovered(id) {
                    t.state_hover().over(base)
                } else {
                    base
                };
                let ink = if s.apps_open { t.text_on_accent() } else { t.text_primary() };
                if !s.apps_open {
                    ctx.add(Node::Rect { rect: r, fill: t.border_default(), radius: radius::TILE });
                    ctx.add(Node::Rect {
                        rect: Rect::new(r.x() + stroke::DEFAULT, r.y() + stroke::DEFAULT, tile - 2.0 * stroke::DEFAULT, tile - 2.0 * stroke::DEFAULT),
                        fill,
                        radius: (radius::TILE - stroke::DEFAULT).max(0.0),
                    });
                } else if let Some(Node::Rect { fill: f, .. }) = ctx.tree.get_mut(id) {
                    *f = fill;
                }
                Glyph::new(phosphor::SQUARES_FOUR)
                    .size(m.glyph_pt)
                    .color(ink)
                    .at(x + (tile - gs) / 2.0, y + (tile - gs) / 2.0)
                    .emit(ctx);
                ctx.on_click(id, push_act(DockAction::ToggleApps));
                ctx.tooltip(id, "Applications (Super+A)");
                ctx.pop();
            }
            Item::App { app, running, persona } => {
                ctx.key(100 + k as u64);
                let r = Rect::new(x, y, tile, tile);
                let id = ctx.push(Node::Rect { rect: r, fill: Color::TRANSPARENT, radius: radius::TILE });
                let hovered = ctx.is_hovered(id);
                let pressed = ctx.is_pressed(id);
                let plate = if pressed {
                    t.state_pressed().over(t.bg_surface())
                } else if hovered {
                    t.state_hover().over(t.bg_surface())
                } else {
                    t.bg_surface()
                };
                draw_icon_sized(ctx, app, x, y, tile, m.glyph_pt, plate, t.text_primary());
                if app.vector.is_some() || matches!(crate::icons::for_app(&app.id, &app.name, app.icon.as_deref()), crate::icons::AppIcon::Letter(..)) {
                    if pressed {
                        ctx.add(Node::Rect { rect: r, fill: t.state_pressed(), radius: radius::TILE });
                    } else if hovered {
                        ctx.add(Node::Rect { rect: r, fill: t.state_hover(), radius: radius::TILE });
                    }
                }
                match persona {
                    None => {
                        ctx.on_click(id, push_act(DockAction::Launch(app.id.clone())));
                        ctx.tooltip(id, app.name.clone());
                    }
                    Some(i) => {
                        ctx.on_click(id, push_act(DockAction::LaunchIn(app.id.clone(), i.persona.clone())));
                        ctx.tooltip(id, format!("{} \u{00b7} {}", app.name, fresco_protocol::persona::label(&i.persona)));
                    }
                }
                ctx.pop();
                if let Some(i) = persona {
                    let fill = i.colour.as_deref().and_then(persona_view::colour).unwrap_or_else(persona_view::unknown_colour);
                    persona_view::badge(ctx, x + tile + em(4.0), y - em(4.0), em(18.0), &i.persona, fill);
                }
                if *running {
                    let d = em(4.0);
                    let dy = (m.pad - d - stroke::DEFAULT).max(2.0) * 0.5;
                    ctx.add(Node::Rect {
                        rect: Rect::new(x + (tile - d) / 2.0, y + tile + dy, d, d),
                        fill: t.accent_mark(),
                        radius: radius::PILL,
                    });
                }
            }
        }
        x += item_w(it, m) + m.gap;
    }
}

pub struct WallpaperView {
    pub size: Mutable<(f32, f32)>,
}

impl View for WallpaperView {
    fn render(&self, ctx: &mut Ctx) {
        let (w, h) = self.size.get();
        let _wp = ctx.push(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: Color::TRANSPARENT, radius: 0.0 });
        draw_wallpaper(ctx, w, h);
        ctx.pop();
    }
}

pub struct DockOverlayView {
    pub state: Mutable<DockState>,
    pub screen_size: Mutable<(f32, f32)>,
    pub actions: Rc<RefCell<Vec<DockAction>>>,
}

impl View for DockOverlayView {
    fn render(&self, ctx: &mut Ctx) {
        let (_sw, sh) = self.screen_size.get();
        let s = self.state.get_cloned();
        let items = s.items();
        let m = metrics(sh, s.dock_size_pct);
        let (pw, ph, _) = panel_size(&items, sh, s.dock_size_pct);
        let root = ctx.push(Node::Rect { rect: Rect::new(0.0, 0.0, pw, ph), fill: Color::TRANSPARENT, radius: 0.0 });
        render_dock_panel(ctx, &s, &items, m, Rect::new(0.0, 0.0, pw, ph), &self.actions);
        let _ = root;
        ctx.pop();
    }
}

pub struct DockView {
    pub state: Mutable<DockState>,
    pub size: Mutable<(f32, f32)>,
    pub actions: Rc<RefCell<Vec<DockAction>>>,
}

impl View for DockView {
    fn render(&self, ctx: &mut Ctx) {
        let (w, h) = self.size.get();
        let s = self.state.get_cloned();

        // §4 architectural cool-stone wallpaper + 64 px grid (flips Light/Dark).
        let wp = ctx.push(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: Color::TRANSPARENT, radius: 0.0 });
        draw_wallpaper(ctx, w, h);

        let items = s.items();
        let m = metrics(h, s.dock_size_pct);
        let p = panel(&items, w, h, s.dock_size_pct);
        render_dock_panel(ctx, &s, &items, m, p, &self.actions);
        let _ = wp;
        ctx.pop();
    }
}

/// An app's icon on a `size` tile (`radius::TILE`), with a `glyph_pt` vector glyph.
fn draw_icon_sized(ctx: &mut Ctx, app: &AppEntry, x: f32, y: f32, size: f32, glyph_pt: f32, plate: Color, ink: Color) {
    let t = ctx.theme;
    if app.vector.is_some() {
        return draw_icon(ctx, app, x, y, size, plate, ink);
    }
    match crate::icons::for_app(&app.id, &app.name, app.icon.as_deref()) {
        crate::icons::AppIcon::Glyph(g) => {
            ctx.add(Node::Rect { rect: Rect::new(x, y, size, size), fill: t.border_default(), radius: radius::TILE });
            ctx.add(Node::Rect {
                rect: Rect::new(x + stroke::DEFAULT, y + stroke::DEFAULT, size - 2.0 * stroke::DEFAULT, size - 2.0 * stroke::DEFAULT),
                fill: plate,
                radius: (radius::TILE - stroke::DEFAULT).max(0.0),
            });
            let gs = em(glyph_pt);
            Glyph::new(g).size(glyph_pt).color(ink).at(x + (size - gs) / 2.0, y + (size - gs) / 2.0).emit(ctx);
        }
        crate::icons::AppIcon::Letter(..) => draw_icon(ctx, app, x, y, size, plate, ink),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(id: &str, uid: Option<u32>) -> AppEntry {
        AppEntry { id: id.into(), name: id.into(), description: None, icon: None, uid, vector: None, console: false, instances: Vec::new() }
    }

    #[test]
    fn the_row_is_apps_then_pins_then_running_others() {
        let s = DockState {
            apps: vec![app("a", Some(1)), app("b", Some(2)), app("c", Some(3)), app("d", None)],
            pins: Pins { ids: vec!["b".into(), "d".into()], from_file: true },
            running: [2, 3].into_iter().collect(),
            apps_open: false,
            dock_size_pct: 10,
        };
        let row = s.items();
        assert_eq!(row[0], Item::Apps);
        assert_eq!(row[1], Item::App { app: app("b", Some(2)), running: true, persona: None });
        assert_eq!(row[2], Item::App { app: app("d", None), running: false, persona: None });
        assert_eq!(row[3], Item::Divider);
        assert_eq!(row[4], Item::App { app: app("c", Some(3)), running: true, persona: None });
        assert_eq!(row.len(), 5);
    }

    #[test]
    fn each_running_persona_instance_has_its_own_tile() {
        let work = |uid| CatalogInstance { persona: "work".into(), uid, colour: Some("blue".into()) };
        let mut b = app("b", Some(2));
        b.instances = vec![work(12)];
        let mut c = app("c", Some(3));
        c.instances = vec![work(13)];
        let mut e = app("e", Some(5));
        e.instances = vec![work(15)];
        let s = DockState {
            apps: vec![b.clone(), c.clone(), e.clone()],
            pins: Pins { ids: vec!["b".into(), "e".into()], from_file: true },
            // b in Work only, c in Work only (not pinned), e not at all.
            running: [12, 13].into_iter().collect(),
            apps_open: false,
            dock_size_pct: 10,
        };
        let row = s.items();
        assert_eq!(row[1], Item::App { app: b.clone(), running: false, persona: None });
        assert_eq!(row[2], Item::App { app: b, running: true, persona: Some(work(12)) });
        assert_eq!(row[3], Item::App { app: e, running: false, persona: None });
        assert_eq!(row[4], Item::Divider);
        // Not pinned and only Work's up: Work's tile alone.
        assert_eq!(row[5], Item::App { app: c, running: true, persona: Some(work(13)) });
        assert_eq!(row.len(), 6);
    }

    #[test]
    fn dock_panel_scales_with_screen_height_and_user_percentage() {
        let s = DockState { apps: vec![app("a", None)], pins: Pins::default(), ..Default::default() };
        let row = s.items();
        assert_eq!(row.len(), 2);
        let p = panel(&row, 1000.0, 600.0, 10);
        let m = metrics(600.0, 10);
        assert!((p.x() + p.w() / 2.0 - 500.0).abs() < 0.01);
        assert!((p.y() + p.h() + m.margin - 600.0).abs() < 0.01);
        let r_small = reserve_pt_for(720.0, 8);
        let r_def = reserve_pt_for(720.0, 10);
        let r_large = reserve_pt_for(720.0, 12);
        let r_xl = reserve_pt_for(720.0, 15);
        assert!(r_small < r_def && r_def < r_large && r_large < r_xl);
        assert!(reserve_pt_for(1440.0, 10) > r_def);
        assert!(r_xl <= forum_ctl::MAX_RESERVE_PT);
    }

    #[test]
    fn dock_renders_architectural_wallpaper_and_bordered_tiles_light_and_dark() {
        let s = DockState {
            apps: vec![app("org.atrium.edit", Some(11))],
            pins: Pins { ids: vec!["org.atrium.edit".into()], from_file: true },
            running: [11].into_iter().collect(),
            apps_open: false,
            dock_size_pct: 10,
        };
        for theme in [pergola::theme::Semantic::LIGHT, pergola::theme::Semantic::DARK] {
            let v = DockView {
                state: Mutable::new(s.clone()),
                size: Mutable::new((1280.0, 720.0)),
                actions: Default::default(),
            };
            let (tree, _) = pergola::view::render(&v, theme);
            assert!(tree.iter().any(|(_, n)| matches!(n, Node::Rect { fill, .. } if *fill == theme.bg_elevated())));
            assert!(tree.iter().any(|(_, n)| matches!(n, Node::Rect { fill, radius, .. } if *fill == theme.accent_mark() && *radius == radius::PILL)));
            assert!(tree.iter().any(|(_, n)| matches!(n, Node::Rect { radius, .. } if *radius == radius::TILE)));

            let ov = DockOverlayView {
                state: Mutable::new(s.clone()),
                screen_size: Mutable::new((1280.0, 720.0)),
                actions: Default::default(),
            };
            let (ov_tree, _) = pergola::view::render(&ov, theme);
            assert!(ov_tree.iter().any(|(_, n)| matches!(n, Node::Rect { fill, radius, .. } if *fill == theme.bg_elevated() && *radius == (radius::LG - stroke::DEFAULT).max(0.0))));
            assert!(ov_tree.iter().any(|(_, n)| matches!(n, Node::Rect { radius, .. } if *radius == radius::TILE)));
        }
    }
}
