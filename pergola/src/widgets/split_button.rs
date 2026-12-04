//! `SplitButton` — two-zone action button (docs/spec/officina-ui.md §4.3.1).
//!
//! Left primary half triggers the default action (`on_primary`); narrow right
//! chevron half (`16 px`) opens either a [`Menu`] or a [`PanelContent`]
//! popover. Shares outer hover/focus styling, tooltip, active/disabled states,
//! and supports `.side(popup::Side)` / `.align(popup::Align)` in both native
//! pop-up window and headless overlay modes.

use std::rc::Rc;

use crate::event::{Event, Key, KeyEventKind};
use crate::geom::{Rect, Size};
use crate::node::{Node, TextStyle};
use crate::reactive::Mutable;
use crate::theme::{font, radius, size, space, stroke, type_size, Weight};
use crate::view::{Ctx, View, Widget};
use crate::widgets::popup::{open_menu_anchored, open_panel_anchored, Menu, MenuItem, MenuState, PanelContent};
use crate::Color;

/// Default height of a split button (28 pt at 100%).
pub const SPLIT_BUTTON_H: f32 = 28.0;
/// Width of the right-hand chevron trigger zone.
pub const SPLIT_CARET_W: f32 = 16.0;

enum DropKind {
    Menu {
        items: Vec<MenuItem>,
        on_pick: Rc<dyn Fn(usize)>,
        max_height: Option<f32>,
    },
    Panel {
        size: Size,
        content: PanelContent,
    },
}

fn inflate(r: Rect, d: f32) -> Rect {
    Rect::new(r.x() - d, r.y() - d, r.w() + 2.0 * d, r.h() + 2.0 * d)
}

fn text_style(color: Color, sz: f32, family: &str, weight: Weight) -> TextStyle {
    TextStyle { family: family.into(), size: sz, weight, color }
}

/// Two-zone control: primary action half + narrow chevron half opening a menu
/// or arbitrary popover panel.
pub struct SplitButton {
    pub label: String,
    pub open: Mutable<MenuState>,
    pub rect: Rect,
    pub icon: Option<char>,
    pub icon_size: Option<f32>,
    pub show_label: bool,
    pub primary_style: bool,
    /// Optional 3 px live color indicator bar rendered beneath the icon
    /// (used by ribbon color controls such as Font Color / Fill Color).
    pub indicator: Option<Option<Color>>,
    pub active: bool,
    pub enabled: bool,
    pub tooltip: Option<String>,
    pub align: crate::popup::Align,
    pub side: crate::popup::Side,
    on_primary: Rc<dyn Fn()>,
    drop: DropKind,
}

impl SplitButton {
    /// Split button whose chevron half opens a [`Menu`].
    pub fn menu(
        label: impl Into<String>,
        open: Mutable<MenuState>,
        items: Vec<MenuItem>,
        on_primary: impl Fn() + 'static,
        on_pick: impl Fn(usize) + 'static,
    ) -> Self {
        Self {
            label: label.into(),
            open,
            rect: Rect::new(0.0, 0.0, 0.0, size::em(SPLIT_BUTTON_H)),
            icon: None,
            icon_size: None,
            show_label: true,
            primary_style: false,
            indicator: None,
            active: false,
            enabled: true,
            tooltip: None,
            align: crate::popup::Align::Start,
            side: crate::popup::Side::Below,
            on_primary: Rc::new(on_primary),
            drop: DropKind::Menu { items, on_pick: Rc::new(on_pick), max_height: None },
        }
    }

    /// Split button whose chevron half opens a custom [`PanelContent`] popover.
    pub fn panel(
        label: impl Into<String>,
        open: Mutable<MenuState>,
        panel_size: Size,
        on_primary: impl Fn() + 'static,
        content: impl Fn(&mut Ctx, Rect) + 'static,
    ) -> Self {
        Self {
            label: label.into(),
            open,
            rect: Rect::new(0.0, 0.0, 0.0, size::em(SPLIT_BUTTON_H)),
            icon: None,
            icon_size: None,
            show_label: true,
            primary_style: false,
            indicator: None,
            active: false,
            enabled: true,
            tooltip: None,
            align: crate::popup::Align::Start,
            side: crate::popup::Side::Below,
            on_primary: Rc::new(on_primary),
            drop: DropKind::Panel { size: panel_size, content: Rc::new(content) },
        }
    }

    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.rect.origin.x = x;
        self.rect.origin.y = y;
        self
    }

    pub fn width(mut self, w: f32) -> Self {
        self.rect.size.w = w;
        self
    }

    pub fn height(mut self, h: f32) -> Self {
        self.rect.size.h = h;
        self
    }

    /// Compact height (`size::button_height_compact()`, `24 pt` at 100%).
    pub fn compact(mut self) -> Self {
        self.rect.size.h = size::button_height_compact();
        self
    }

    /// Phosphor glyph drawn in the primary half. Hides the label by default
    /// (call `.show_label(true)` to show both icon and label) and uses the
    /// label as tooltip if none is set.
    pub fn icon(mut self, ch: char) -> Self {
        self.icon = Some(ch);
        self.show_label = false;
        if self.tooltip.is_none() && !self.label.is_empty() {
            self.tooltip = Some(self.label.clone());
        }
        self
    }

    /// Pin the icon glyph size (`14.0` / `16.0` / `20.0`).
    pub fn icon_size(mut self, sz: f32) -> Self {
        self.icon_size = Some(sz);
        self
    }

    /// Show or hide the text label next to the icon.
    pub fn show_label(mut self, show: bool) -> Self {
        self.show_label = show;
        self
    }

    /// Filled primary CTA style (`accent_fill` + `text_on_accent`, at most
    /// one per window per Atrium visual language).
    pub fn primary(mut self) -> Self {
        self.primary_style = true;
        self
    }

    /// Draw a 3 px live color indicator bar under the icon (`Some(color)` for
    /// a solid swatch, `None` for transparent/"None").
    pub fn indicator(mut self, color: Option<Color>) -> Self {
        self.indicator = Some(color);
        self
    }

    /// Toggled-on appearance (`accent_bg()` + `accent_fg()`).
    pub fn active(mut self, on: bool) -> Self {
        self.active = on;
        self
    }

    /// Enable or disable interaction and muted disabled appearance.
    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    pub fn tooltip(mut self, tip: impl Into<String>) -> Self {
        self.tooltip = Some(tip.into());
        self
    }

    pub fn align(mut self, align: crate::popup::Align) -> Self {
        self.align = align;
        self
    }

    pub fn side(mut self, side: crate::popup::Side) -> Self {
        self.side = side;
        self
    }

    /// Maximum height for menu-mode popovers.
    pub fn max_height(mut self, h: f32) -> Self {
        if let DropKind::Menu { max_height, .. } = &mut self.drop {
            *max_height = Some(h);
        }
        self
    }

    fn is_compact(&self) -> bool {
        self.rect.h() > 0.0 && self.rect.h() <= size::button_height_compact() + 1.0
    }

    fn resolved_icon_size(&self) -> f32 {
        self.icon_size.unwrap_or(if self.is_compact() { 14.0 } else { 16.0 })
    }

    /// Minimum width covering the primary half + 1 px seam + 16 px caret half.
    pub fn natural_width(&self) -> f32 {
        if self.rect.w() > 0.0 {
            return self.rect.w();
        }
        let icon_sz = self.resolved_icon_size();
        let pad = if self.is_compact() { 6.0 } else { space::XS };
        let icon_w = self.icon.map_or(0.0, |_| icon_sz);
        let label_w = if self.show_label && !self.label.is_empty() {
            Node::measure_text(&self.label, &text_style(Color::TRANSPARENT, type_size::SM, font::SANS, Weight::Medium)).w
        } else {
            0.0
        };
        let gap = if icon_w > 0.0 && label_w > 0.0 { space::XXS } else { 0.0 };
        let primary_w = (pad + icon_w + gap + label_w + pad).max(if self.is_compact() { 24.0 } else { 28.0 });
        (primary_w + stroke::DEFAULT + SPLIT_CARET_W).ceil()
    }
}

impl Widget for SplitButton {
    fn natural_size(&self) -> Size {
        let h = if self.rect.h() > 0.0 { self.rect.h() } else { size::em(SPLIT_BUTTON_H) };
        Size::new(self.natural_width(), h)
    }

    fn framed(mut self, r: Rect) -> Self {
        self.rect = r;
        self
    }

    fn baseline(&self, s: Size) -> Option<f32> {
        Some(crate::text::baseline(s.h, &text_style(Color::TRANSPARENT, type_size::SM, font::SANS, Weight::Medium)))
    }
}

impl View for SplitButton {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let h = if self.rect.h() > 0.0 { self.rect.h() } else { size::em(SPLIT_BUTTON_H) };
        let w = self.natural_width();
        let r = Rect::new(self.rect.x(), self.rect.y(), w, h);
        let caret_w = SPLIT_CARET_W.min((w * 0.4).max(12.0));
        let primary_w = (w - caret_w - stroke::DEFAULT).max(1.0);
        let primary_r = Rect::new(r.x(), r.y(), primary_w, r.h());
        let seam_x = r.x() + primary_w;
        let caret_r = Rect::new(seam_x + stroke::DEFAULT, r.y(), caret_w, r.h());

        let halo = ctx.add(Node::Rect { rect: inflate(r, 3.0), fill: Color::TRANSPARENT, radius: radius::SM + 3.0 });
        let ring = ctx.add(Node::Rect { rect: inflate(r, 1.0), fill: Color::TRANSPARENT, radius: radius::SM + 1.0 });
        let outer = ctx.add(Node::Rect { rect: r, fill: Color::TRANSPARENT, radius: radius::SM });
        let inner = ctx.tree.insert(Some(outer), Node::Rect {
            rect: inflate(r, -stroke::DEFAULT),
            fill: Color::TRANSPARENT,
            radius: (radius::SM - stroke::DEFAULT).max(0.0),
        });
        let primary_hit = ctx.tree.insert(Some(outer), Node::Rect {
            rect: primary_r,
            fill: Color::TRANSPARENT,
            radius: radius::SM,
        });
        let caret_hit = ctx.tree.insert(Some(outer), Node::Rect {
            rect: caret_r,
            fill: Color::TRANSPARENT,
            radius: radius::SM,
        });

        let open = self.enabled && self.open.get().open;
        let p_hov = self.enabled && ctx.is_hovered(primary_hit);
        let p_prs = self.enabled && ctx.is_pressed(primary_hit);
        let c_hov = self.enabled && ctx.is_hovered(caret_hit);
        let c_prs = self.enabled && ctx.is_pressed(caret_hit);
        let any_hov = p_hov || c_hov || open;
        let any_focus = self.enabled && (ctx.is_focus_visible(primary_hit) || ctx.is_focus_visible(caret_hit));

        let (outer_fill, inner_fill, fg, seam_color) = if !self.enabled {
            if self.primary_style {
                (t.bg_surface(), Color::TRANSPARENT, t.text_disabled(), t.border_default())
            } else {
                (t.border_default(), t.bg_surface(), t.text_disabled(), t.border_default())
            }
        } else if self.primary_style {
            let base = t.accent_fill();
            (base, Color::TRANSPARENT, t.text_on_accent(), t.text_on_accent().with_alpha(0.30))
        } else if self.active {
            (t.accent_mark(), t.accent_bg(), t.accent_fg(), t.accent_mark())
        } else if any_hov {
            (t.border_default(), t.bg_elevated(), t.text_primary(), t.border_default())
        } else {
            (Color::TRANSPARENT, Color::TRANSPARENT, t.text_secondary(), Color::TRANSPARENT)
        };

        if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(outer) {
            *fill = outer_fill;
        }
        if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(inner) {
            *fill = inner_fill;
        }
        let half_overlay = |hovered: bool, pressed: bool, force_press: bool| -> Color {
            if !self.enabled {
                return Color::TRANSPARENT;
            }
            if self.primary_style {
                if pressed || force_press {
                    t.accent_fill_pressed()
                } else if hovered {
                    t.accent_fill_hover()
                } else {
                    Color::TRANSPARENT
                }
            } else if pressed || force_press {
                t.state_pressed()
            } else if hovered {
                t.state_hover()
            } else {
                Color::TRANSPARENT
            }
        };
        if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(primary_hit) {
            *fill = half_overlay(p_hov, p_prs, false);
        }
        if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(caret_hit) {
            *fill = half_overlay(c_hov, c_prs, open);
        }

        // 1 px hover/active seam between primary and chevron halves.
        ctx.tree.insert(Some(outer), Node::Rect {
            rect: Rect::new(seam_x, r.y() + 3.0, stroke::DEFAULT, (r.h() - 6.0).max(1.0)),
            fill: seam_color,
            radius: 0.0,
        });

        // Primary content (icon, optional label, optional 3 px color indicator bar).
        let icon_sz = self.resolved_icon_size();
        let has_indicator = self.indicator.is_some();
        let content_y_shift = if has_indicator { -2.0 } else { 0.0 };
        let icon_part = self.icon.map(|ch| {
            let st = text_style(fg, icon_sz, font::ICONS, Weight::Regular);
            let sz = Node::measure_text(&ch.to_string(), &st);
            (ch, st, sz)
        });
        let label_part = (self.show_label && !self.label.is_empty()).then(|| {
            let st = text_style(fg, type_size::SM, font::SANS, Weight::Medium);
            let sz = Node::measure_text(&self.label, &st);
            (st, sz)
        });
        let gap = if icon_part.is_some() && label_part.is_some() { space::XXS } else { 0.0 };
        let total_w = icon_part.as_ref().map_or(0.0, |p| p.2.w)
            + gap
            + label_part.as_ref().map_or(0.0, |p| p.1.w);
        let mut cx = primary_r.x() + (primary_r.w() - total_w) / 2.0;
        if let Some((ch, st, sz)) = icon_part {
            ctx.tree.insert(Some(primary_hit), Node::Text {
                rect: Rect::new(cx, primary_r.y() + (primary_r.h() - sz.h) / 2.0 + content_y_shift, sz.w, sz.h),
                content: ch.to_string(),
                style: st,
            });
            cx += sz.w + gap;
        }
        if let Some((st, sz)) = label_part {
            ctx.tree.insert(Some(primary_hit), Node::Text {
                rect: Rect::new(cx, primary_r.y() + (primary_r.h() - sz.h) / 2.0 + content_y_shift, sz.w, sz.h),
                content: self.label.clone(),
                style: st,
            });
        }
        if let Some(ind) = self.indicator {
            let bar_w = (primary_r.w() - 8.0).clamp(10.0, 16.0);
            let bar_x = primary_r.x() + (primary_r.w() - bar_w) / 2.0;
            let bar_y = primary_r.y() + primary_r.h() - 5.0;
            let bar_r = Rect::new(bar_x, bar_y, bar_w, 3.0);
            match ind {
                Some(col) => {
                    ctx.tree.insert(Some(primary_hit), Node::Rect { rect: bar_r, fill: col, radius: 1.0 });
                }
                None => {
                    ctx.tree.insert(Some(primary_hit), Node::Rect { rect: bar_r, fill: t.border_control(), radius: 1.0 });
                    ctx.tree.insert(Some(primary_hit), Node::Path {
                        p0: (bar_r.x(), bar_r.y() + bar_r.h()),
                        p1: (bar_r.x() + bar_r.w(), bar_r.y()),
                        width: 1.0,
                        color: t.danger_fg(),
                    });
                }
            }
        }

        // Right-hand chevron strokes (flipped up when open).
        let (kx, ky) = (caret_r.x() + caret_r.w() / 2.0, caret_r.y() + caret_r.h() / 2.0);
        let d = if open { -1.75 } else { 1.75 };
        ctx.tree.insert(Some(caret_hit), Node::Path { p0: (kx - 3.0, ky - d), p1: (kx, ky + d), width: 1.5, color: fg });
        ctx.tree.insert(Some(caret_hit), Node::Path { p0: (kx, ky + d), p1: (kx + 3.0, ky - d), width: 1.5, color: fg });

        if any_focus {
            if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(halo) {
                *fill = t.accent_bg();
            }
            if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(ring) {
                *fill = t.focus_ring();
            }
        }

        if self.enabled {
            let p = self.on_primary.clone();
            ctx.on_click(primary_hit, move || p());
            ctx.focusable(primary_hit);

            let m = self.open.clone();
            ctx.on_click(caret_hit, move || {
                let is_open = m.get().open;
                m.set(if is_open { MenuState::default() } else { MenuState::opened(None) });
            });
            let m = self.open.clone();
            ctx.on_key(caret_hit, move |ev| {
                if let Event::Key { kind: KeyEventKind::Down, key, chars, .. } = ev {
                    if matches!(key, Key::Down | Key::Up | Key::Enter) || (*key == Key::Char && chars == " ") {
                        m.set(MenuState::opened(Some(0)));
                    }
                }
            });
            ctx.focusable(caret_hit);
        }

        if let Some(tip) = &self.tooltip {
            ctx.tooltip(primary_hit, tip.clone());
            ctx.tooltip(caret_hit, tip.clone());
        }

        if open {
            match &self.drop {
                DropKind::Menu { items, on_pick, max_height } => {
                    let pick = on_pick.clone();
                    let mut m = Menu::new(self.open.clone(), items.clone(), move |i| pick(i));
                    if let Some(mh) = max_height {
                        m = m.max_height(*mh);
                    }
                    open_menu_anchored(ctx, m, r, false, self.side, self.align, None);
                }
                DropKind::Panel { size: ps, content } => {
                    open_panel_anchored(ctx, r, *ps, false, self.side, self.align, None, self.open.clone(), content.clone());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::geom::Point;
    use crate::theme::Semantic;
    use crate::widgets::phosphor;
    use std::cell::Cell;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    fn click(app: &mut App<impl View>, x: f32, y: f32) {
        app.handle_event(Event::PointerDown { at: Point::new(x, y) });
        app.handle_event(Event::PointerUp { at: Point::new(x, y) });
        app.tick();
    }

    #[test]
    fn split_button_fires_primary_and_opens_menu_on_chevron() {
        let dirty = Arc::new(AtomicBool::new(true));
        let open = Mutable::with_dirty(MenuState::default(), dirty.clone());
        let primary_hits = Rc::new(Cell::new(0usize));
        let picked = Rc::new(Cell::new(None));

        struct Harness {
            open: Mutable<MenuState>,
            primary_hits: Rc<Cell<usize>>,
            picked: Rc<Cell<Option<usize>>>,
        }
        impl View for Harness {
            fn render(&self, ctx: &mut Ctx) {
                let p = self.primary_hits.clone();
                let pk = self.picked.clone();
                SplitButton::menu(
                    "Insert Shape",
                    self.open.clone(),
                    vec![MenuItem::new("Rectangle"), MenuItem::new("Ellipse")],
                    move || p.set(p.get() + 1),
                    move |i| pk.set(Some(i)),
                )
                .icon(phosphor::SHAPES)
                .at(20.0, 20.0)
                .render(ctx);
            }
        }

        let mut app = App::new_with_flag(
            Harness { open: open.clone(), primary_hits: primary_hits.clone(), picked: picked.clone() },
            dirty,
        );
        app.tick();

        // Click left primary half (x = 28, y = 34).
        click(&mut app, 28.0, 34.0);
        assert_eq!(primary_hits.get(), 1);
        assert!(!open.get().open);

        // Click right chevron half (natural width = 28 + 1 + 16 = 45 -> chevron at 49..65).
        click(&mut app, 56.0, 34.0);
        assert!(open.get().open, "chevron must open the menu");
        assert_eq!(primary_hits.get(), 1);

        // Pick second item below trigger.
        let y = 20.0 + SPLIT_BUTTON_H + crate::widgets::popup::MENU_GAP + crate::widgets::popup::MENU_INSET + size::menu_item() * 1.5;
        click(&mut app, 40.0, y);
        assert_eq!(picked.get(), Some(1));
        assert!(!open.get().open);
    }

    #[test]
    fn split_button_side_above_places_panel_overlay_above_trigger() {
        let dirty = Arc::new(AtomicBool::new(true));
        let open = Mutable::with_dirty(MenuState::opened(None), dirty.clone());

        struct Harness(Mutable<MenuState>);
        impl View for Harness {
            fn render(&self, ctx: &mut Ctx) {
                SplitButton::panel(
                    "Zoom",
                    self.0.clone(),
                    Size::new(140.0, 80.0),
                    || {},
                    |ctx, inner| {
                        ctx.add(Node::Rect { rect: inner, fill: ctx.theme.bg_canvas(), radius: 0.0 });
                    },
                )
                .compact()
                .side(crate::popup::Side::Above)
                .at(100.0, 680.0)
                .render(ctx);
            }
        }

        let mut app = App::new_with_flag(Harness(open), dirty);
        app.set_theme(Semantic::DARK);
        app.tick();

        // Panel edge should sit at y = 680 - 4 - 80 = 596.
        let panel = app.tree().iter().find_map(|(_, n)| match n {
            Node::Rect { rect, .. } if (rect.w() - 140.0).abs() < 0.5 && (rect.h() - 80.0).abs() < 0.5 => Some(*rect),
            _ => None,
        }).expect("panel overlay must render");
        assert!((panel.y() - 596.0).abs() < 0.5, "expected Side::Above panel at y=596, got {panel:?}");
    }

    #[test]
    fn disabled_split_button_suppresses_primary_and_popover() {
        let dirty = Arc::new(AtomicBool::new(true));
        let open = Mutable::with_dirty(MenuState::default(), dirty.clone());
        let hits = Rc::new(Cell::new(0usize));

        struct Harness(Mutable<MenuState>, Rc<Cell<usize>>);
        impl View for Harness {
            fn render(&self, ctx: &mut Ctx) {
                let h = self.1.clone();
                SplitButton::menu("Paste", self.0.clone(), vec![MenuItem::new("Plain")], move || h.set(h.get() + 1), |_| {})
                    .icon(phosphor::CLIPBOARD_TEXT)
                    .enabled(false)
                    .at(10.0, 10.0)
                    .render(ctx);
            }
        }
        let mut app = App::new_with_flag(Harness(open.clone(), hits.clone()), dirty);
        app.tick();
        click(&mut app, 20.0, 20.0);
        click(&mut app, 45.0, 20.0);
        assert_eq!(hits.get(), 0);
        assert!(!open.get().open);
    }
}
