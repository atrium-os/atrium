//! `StatusBar` & `ZoomStatusBar` — unified Atrium bottom status bars
//! (`docs/design/atrium-visual-language.md`, `docs/spec/officina-ui.md` §3.1, §5.1).
//!
//! - `28 px` default / `26 px` compact (`bg_surface`, `1 px border_default`
//!   top hairline, **zero** solid `accent_fill` controls).
//! - [`StatusBar`]: quiet left status text (or custom left closure) + optional
//!   right-aligned [`StatusToggle`] icon buttons, right status text, or custom
//!   right closure — for everyday apps without canvas zoom (Mail, Calendar,
//!   Files, Settings).
//! - [`ZoomStatusBar`]: adds the interactive Zoom HUD (`−`, `Slider`, `+`,
//!   `100% ▾` `MenuButton` opening `Side::Above`, and `Fit` icon button) for
//!   document/canvas/media apps (PDF Viewer, Officina apps).

use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use pergola::geom::Rect;
use pergola::node::{Node, TextStyle};
use pergola::popup::{Align as PopupAlign, Side as PopupSide};
use pergola::reactive::Mutable;
use pergola::theme::{font, space, stroke, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{phosphor, Button, Divider, MenuButton, MenuItem, MenuState, Slider};

use crate::header::truncate_to_width;

/// Default height of [`StatusBar`] / [`ZoomStatusBar`] (`28 px`).
pub const STATUS_BAR_H: f32 = 28.0;
/// Compact height of [`StatusBar`] / [`ZoomStatusBar`] (`26 px`).
pub const STATUS_BAR_COMPACT_H: f32 = 26.0;
/// Standard zoom preset percentages surfaced in the `100% ▾` popup menu.
pub const DEFAULT_ZOOM_PRESETS: &[f64] = &[0.50, 0.75, 1.00, 1.25, 1.50, 2.00];

const ICON_BTN_SZ: f32 = 22.0;
const ZOOM_SLIDER_W: f32 = 88.0;
const ZOOM_MENU_W: f32 = 64.0;

/// Persistent state for the bottom-right Zoom HUD.
#[derive(Clone)]
pub struct ZoomState {
    pub zoom: Mutable<f64>,
    pub menu: Mutable<MenuState>,
    pub min: f64,
    pub max: f64,
    pub step: f64,
}

impl ZoomState {
    pub fn new(initial_zoom: f64) -> Self {
        let z = if initial_zoom.is_finite() {
            initial_zoom.clamp(0.25, 4.0)
        } else {
            1.0
        };
        Self {
            zoom: Mutable::new(z),
            menu: Mutable::new(MenuState::default()),
            min: 0.25,
            max: 4.0,
            step: 0.05,
        }
    }

    pub fn with_dirty(initial_zoom: f64, dirty: Arc<AtomicBool>) -> Self {
        let z = if initial_zoom.is_finite() {
            initial_zoom.clamp(0.25, 4.0)
        } else {
            1.0
        };
        Self {
            zoom: Mutable::with_dirty(z, dirty.clone()),
            menu: Mutable::with_dirty(MenuState::default(), dirty),
            min: 0.25,
            max: 4.0,
            step: 0.05,
        }
    }

    pub fn bounds(mut self, min: f64, max: f64, step: f64) -> Self {
        let lo = if min.is_finite() && min > 0.0 { min } else { 0.25 };
        let hi = if max.is_finite() && max > lo {
            max
        } else {
            lo.max(4.0)
        };
        self.min = lo;
        self.max = hi;
        self.step = if step.is_finite() && step > 0.0 {
            step
        } else {
            0.05
        };
        self
    }

    pub fn current_clamped(&self) -> f64 {
        let z = self.zoom.get();
        if z.is_finite() {
            z.clamp(self.min, self.max)
        } else {
            1.0_f64.clamp(self.min, self.max)
        }
    }
}

impl Default for ZoomState {
    fn default() -> Self {
        Self::new(1.0)
    }
}

/// Actions emitted by [`ZoomStatusBar`]'s zoom controls.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ZoomAction {
    SetZoom(f64),
    ZoomIn,
    ZoomOut,
    FitPage,
    FitWidth,
}

/// Quiet monochrome view toggle rendered on the right of [`StatusBar`] or
/// [`ZoomStatusBar`] (e.g. `Grid`, `Snap`, `Minimap`, `Rulers`, `Preview`).
/// Active state uses `accent_bg()` + `accent_fg()`, never solid `accent_fill`.
#[derive(Clone)]
pub struct StatusToggle {
    pub label: String,
    pub icon: char,
    pub tooltip: String,
    pub active: bool,
    pub enabled: bool,
    on_click: Arc<dyn Fn() + Send + Sync>,
}

impl StatusToggle {
    pub fn new(
        label: impl Into<String>,
        icon: char,
        tooltip: impl Into<String>,
        active: bool,
        on_click: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            label: label.into(),
            icon,
            tooltip: tooltip.into(),
            active,
            enabled: true,
            on_click: Arc::new(on_click),
        }
    }

    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }
}

/// Unified bottom status bar (`28 px` default / `26 px` compact) for apps
/// without canvas zoom (Mail, Calendar, Files, Settings, Navigator).
///
/// Renders quiet left status text (or custom left closure), optional right
/// [`StatusToggle`] icon buttons, and optional right status text or custom
/// right closure — with zero `accent_fill` controls and zero overlap.
pub struct StatusBar {
    pub rect: Rect,
    pub status_text: Option<String>,
    pub right_text: Option<String>,
    pub toggles: Vec<StatusToggle>,
    left_slot: Option<Rc<dyn Fn(&mut Ctx, Rect)>>,
    right_slot: Option<(f32, Rc<dyn Fn(&mut Ctx, Rect)>)>,
}

impl StatusBar {
    pub fn new(rect: Rect) -> Self {
        let r = if rect.h() > 0.0 {
            rect
        } else {
            Rect::new(rect.x(), rect.y(), rect.w(), STATUS_BAR_H)
        };
        Self {
            rect: r,
            status_text: None,
            right_text: None,
            toggles: Vec::new(),
            left_slot: None,
            right_slot: None,
        }
    }

    /// Compact `26 px` variant.
    pub fn compact(mut self) -> Self {
        self.rect.size.h = STATUS_BAR_COMPACT_H;
        self
    }

    /// Simple left-aligned status readout (`type_size::XS = 11 pt`, `text_secondary`).
    pub fn status_text(mut self, text: impl Into<String>) -> Self {
        self.status_text = Some(text.into());
        self
    }

    /// Simple right-aligned secondary status readout (`type_size::XS = 11 pt`,
    /// `text_secondary`), rendered cleanly to the right of any [`StatusToggle`]s.
    pub fn right_text(mut self, text: impl Into<String>) -> Self {
        self.right_text = Some(text.into());
        self
    }

    /// Custom left slot renderer receiving the available flexible `Rect`.
    pub fn left_slot(mut self, f: impl Fn(&mut Ctx, Rect) + 'static) -> Self {
        self.left_slot = Some(Rc::new(f));
        self
    }

    /// Custom right slot renderer with fixed width `width`, allocated on the far
    /// right before any [`StatusToggle`]s.
    pub fn right_slot(mut self, width: f32, f: impl Fn(&mut Ctx, Rect) + 'static) -> Self {
        self.right_slot = Some((width.max(0.0), Rc::new(f)));
        self
    }

    pub fn toggle(mut self, toggle: StatusToggle) -> Self {
        self.toggles.push(toggle);
        self
    }

    pub fn toggles(mut self, toggles: Vec<StatusToggle>) -> Self {
        self.toggles = toggles;
        self
    }
}

impl View for StatusBar {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let r = self.rect;
        if r.w() <= 0.0 || r.h() <= 0.0 {
            return;
        }
        paint_status_bar_bg(ctx, r);

        let btn_y = r.y() + (r.h() - ICON_BTN_SZ) / 2.0;
        let inner_y = r.y() + stroke::DEFAULT;
        let inner_h = (r.h() - stroke::DEFAULT).max(1.0);
        let mut rx = r.x() + r.w() - space::XS;
        let mut drew_right = false;

        // 1. Optional custom right slot (far right)
        if let Some((slot_w, draw_right)) = &self.right_slot {
            let clamped_w = slot_w.min((rx - (r.x() + space::XS)).max(0.0));
            if clamped_w > 0.0 {
                rx -= clamped_w;
                draw_right(ctx, Rect::new(rx, inner_y, clamped_w, inner_h));
                drew_right = true;
            }
        }

        // 2. Optional right status text
        if let Some(text) = &self.right_text {
            if !text.is_empty() {
                if drew_right {
                    rx -= space::XS;
                }
                let st = TextStyle {
                    family: font::SANS.into(),
                    size: type_size::XS,
                    weight: Weight::Regular,
                    color: t.text_secondary(),
                };
                let max_rw = ((rx - (r.x() + space::XS)) * 0.5).max(0.0);
                let disp = truncate_to_width(text, &st, max_rw);
                if !disp.is_empty() {
                    let m = Node::measure_text(&disp, &st);
                    rx -= m.w.ceil();
                    ctx.add(Node::Text {
                        rect: Rect::new(rx, inner_y + (inner_h - m.h) / 2.0, m.w, m.h),
                        content: disp,
                        style: st,
                    });
                    drew_right = true;
                }
            }
        }

        // 3. Optional quiet monochrome view toggles
        if !self.toggles.is_empty() {
            rx = render_status_toggles(ctx, r, btn_y, rx, drew_right, &self.toggles);
        }

        // 4. Left flexible slot (never overlaps right cluster)
        render_left_slot(
            ctx,
            r,
            rx,
            self.left_slot.as_deref(),
            self.status_text.as_deref(),
        );
    }
}

/// Unified bottom status bar (`28 px` default / `26 px` compact) with flexible
/// left slot, optional quiet view toggles, and interactive Zoom HUD.
pub struct ZoomStatusBar {
    pub rect: Rect,
    pub zoom_state: ZoomState,
    pub presets: Vec<f64>,
    pub status_text: Option<String>,
    pub toggles: Vec<StatusToggle>,
    pub show_fit_width: bool,
    left_slot: Option<Rc<dyn Fn(&mut Ctx, Rect)>>,
    on_zoom: Rc<dyn Fn(ZoomAction)>,
}

impl ZoomStatusBar {
    pub fn new(
        rect: Rect,
        zoom_state: ZoomState,
        on_zoom: impl Fn(ZoomAction) + 'static,
    ) -> Self {
        let r = if rect.h() > 0.0 {
            rect
        } else {
            Rect::new(rect.x(), rect.y(), rect.w(), STATUS_BAR_H)
        };
        Self {
            rect: r,
            zoom_state,
            presets: DEFAULT_ZOOM_PRESETS.to_vec(),
            status_text: None,
            toggles: Vec::new(),
            show_fit_width: true,
            left_slot: None,
            on_zoom: Rc::new(on_zoom),
        }
    }

    /// Compact `26 px` variant (e.g., for `atrium-sheets`).
    pub fn compact(mut self) -> Self {
        self.rect.size.h = STATUS_BAR_COMPACT_H;
        self
    }

    /// Simple left-aligned status readout (`type_size::XS = 11 pt`, `text_secondary`).
    pub fn status_text(mut self, text: impl Into<String>) -> Self {
        self.status_text = Some(text.into());
        self
    }

    /// Custom left slot renderer receiving the available flexible `Rect` to the
    /// left of the right-hand toggles and Zoom HUD.
    pub fn left_slot(mut self, f: impl Fn(&mut Ctx, Rect) + 'static) -> Self {
        self.left_slot = Some(Rc::new(f));
        self
    }

    pub fn toggle(mut self, toggle: StatusToggle) -> Self {
        self.toggles.push(toggle);
        self
    }

    pub fn toggles(mut self, toggles: Vec<StatusToggle>) -> Self {
        self.toggles = toggles;
        self
    }

    pub fn presets(mut self, presets: Vec<f64>) -> Self {
        if !presets.is_empty() {
            self.presets = presets;
        }
        self
    }

    pub fn show_fit_width(mut self, on: bool) -> Self {
        self.show_fit_width = on;
        self
    }

    /// Width reserved for the right-hand Zoom HUD + toggles.
    pub fn right_cluster_width(&self) -> f32 {
        let gap = space::XXS;
        // Fit + gap + Menu + gap + Plus + gap + Slider + gap + Minus
        let mut w = ICON_BTN_SZ
            + gap
            + ZOOM_MENU_W
            + gap
            + ICON_BTN_SZ
            + gap
            + ZOOM_SLIDER_W
            + gap
            + ICON_BTN_SZ;
        if !self.toggles.is_empty() {
            w += space::XS + stroke::DEFAULT + space::XS;
            w += self.toggles.len() as f32 * ICON_BTN_SZ
                + self.toggles.len().saturating_sub(1) as f32 * gap;
        }
        w + space::XS
    }
}

impl View for ZoomStatusBar {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let r = self.rect;
        if r.w() <= 0.0 || r.h() <= 0.0 {
            return;
        }
        let gap = space::XXS;

        paint_status_bar_bg(ctx, r);

        let cur_zoom = self.zoom_state.current_clamped();
        let btn_y = r.y() + (r.h() - ICON_BTN_SZ) / 2.0;
        let mut rx = r.x() + r.w() - space::XS;

        // 1. Fit icon button (far right)
        rx -= ICON_BTN_SZ;
        let cb_fit = self.on_zoom.clone();
        render_status_icon_btn(
            ctx,
            Rect::new(rx, btn_y, ICON_BTN_SZ, ICON_BTN_SZ),
            phosphor::CORNERS_OUT,
            "Fit Page",
            true,
            false,
            move || cb_fit(ZoomAction::FitPage),
        );
        rx -= gap;

        // 2. "100% ▾" MenuButton with Side::Above
        rx -= ZOOM_MENU_W;
        let zoom_label = format!("{:.0}%", (cur_zoom * 100.0).round());
        let mut items: Vec<MenuItem> = self
            .presets
            .iter()
            .map(|&p| {
                MenuItem::new(format!("{:.0}%", (p * 100.0).round()))
                    .radio((cur_zoom - p).abs() < 0.015)
            })
            .collect();
        let fit_page_idx = items.len();
        items.push(MenuItem::new("Fit Page").separated());
        if self.show_fit_width {
            items.push(MenuItem::new("Fit Width"));
        }
        let presets = self.presets.clone();
        let show_fw = self.show_fit_width;
        let z_mut = self.zoom_state.zoom.clone();
        let cb_menu = self.on_zoom.clone();
        MenuButton::new(zoom_label, self.zoom_state.menu.clone(), items, move |idx| {
            if let Some(&p) = presets.get(idx) {
                z_mut.set(p);
                cb_menu(ZoomAction::SetZoom(p));
            } else if idx == fit_page_idx {
                cb_menu(ZoomAction::FitPage);
            } else if show_fw && idx == fit_page_idx + 1 {
                cb_menu(ZoomAction::FitWidth);
            }
        })
        .at(rx, btn_y)
        .width(ZOOM_MENU_W)
        .height(ICON_BTN_SZ)
        .side(PopupSide::Above)
        .align(PopupAlign::End)
        .tooltip("Zoom Presets")
        .render(ctx);
        rx -= gap;

        // 3. "+" Zoom In icon button
        rx -= ICON_BTN_SZ;
        let can_in = cur_zoom < self.zoom_state.max - 1e-6;
        let z_in = self.zoom_state.zoom.clone();
        let min_z_in = self.zoom_state.min;
        let max_z = self.zoom_state.max;
        let step_z = self.zoom_state.step;
        let cb_in = self.on_zoom.clone();
        render_status_icon_btn(
            ctx,
            Rect::new(rx, btn_y, ICON_BTN_SZ, ICON_BTN_SZ),
            phosphor::PLUS,
            "Zoom In",
            can_in,
            false,
            move || {
                let raw = z_in.get();
                let base = if raw.is_finite() {
                    raw.clamp(min_z_in, max_z)
                } else {
                    1.0_f64.clamp(min_z_in, max_z)
                };
                let next = (base + step_z).min(max_z);
                z_in.set(next);
                cb_in(ZoomAction::ZoomIn);
            },
        );
        rx -= gap;

        // 4. Interactive Zoom Slider (88 px)
        rx -= ZOOM_SLIDER_W;
        let slider_y = r.y() + (r.h() - pergola::widgets::slider::THUMB) / 2.0;
        let cb_slide = self.on_zoom.clone();
        Slider::new(
            self.zoom_state.zoom.clone(),
            self.zoom_state.min,
            self.zoom_state.max,
        )
        .at(rx, slider_y)
        .width(ZOOM_SLIDER_W)
        .step(self.zoom_state.step)
        .on_change(move |v| cb_slide(ZoomAction::SetZoom(v)))
        .render(ctx);
        rx -= gap;

        // 5. "−" Zoom Out icon button
        rx -= ICON_BTN_SZ;
        let can_out = cur_zoom > self.zoom_state.min + 1e-6;
        let z_out = self.zoom_state.zoom.clone();
        let min_z = self.zoom_state.min;
        let max_z_out = self.zoom_state.max;
        let cb_out = self.on_zoom.clone();
        render_status_icon_btn(
            ctx,
            Rect::new(rx, btn_y, ICON_BTN_SZ, ICON_BTN_SZ),
            phosphor::MINUS,
            "Zoom Out",
            can_out,
            false,
            move || {
                let raw = z_out.get();
                let base = if raw.is_finite() {
                    raw.clamp(min_z, max_z_out)
                } else {
                    1.0_f64.clamp(min_z, max_z_out)
                };
                let next = (base - step_z).max(min_z);
                z_out.set(next);
                cb_out(ZoomAction::ZoomOut);
            },
        );

        // 6. Optional quiet monochrome view toggles
        if !self.toggles.is_empty() {
            rx = render_status_toggles(ctx, r, btn_y, rx, true, &self.toggles);
        }

        // 7. Left flexible slot (never overlaps right cluster)
        render_left_slot(
            ctx,
            r,
            rx,
            self.left_slot.as_deref(),
            self.status_text.as_deref(),
        );
    }
}

fn paint_status_bar_bg(ctx: &mut Ctx, r: Rect) {
    let t = ctx.theme;
    ctx.add(Node::Rect {
        rect: r,
        fill: t.bg_surface(),
        radius: 0.0,
    });
    ctx.add(Node::Rect {
        rect: Rect::new(r.x(), r.y(), r.w(), stroke::DEFAULT),
        fill: t.border_default(),
        radius: 0.0,
    });
}

fn render_status_toggles(
    ctx: &mut Ctx,
    r: Rect,
    btn_y: f32,
    mut rx: f32,
    draw_separator: bool,
    toggles: &[StatusToggle],
) -> f32 {
    let gap = space::XXS;
    if draw_separator {
        rx -= space::XS + stroke::DEFAULT;
        Divider::vertical(14.0)
            .at(rx, r.y() + (r.h() - 14.0) / 2.0)
            .render(ctx);
        rx -= space::XS;
    }

    for (idx, toggle) in toggles.iter().rev().enumerate() {
        rx -= ICON_BTN_SZ;
        let cb = toggle.on_click.clone();
        Button::ghost(toggle.label.clone())
            .icon(toggle.icon)
            .icon_size(14.0)
            .at(rx, btn_y)
            .width(ICON_BTN_SZ)
            .height(ICON_BTN_SZ)
            .active(toggle.active)
            .enabled(toggle.enabled)
            .tooltip(toggle.tooltip.clone())
            .on_click(move || cb())
            .render(ctx);
        if idx + 1 < toggles.len() {
            rx -= gap;
        }
    }
    rx
}

fn render_left_slot(
    ctx: &mut Ctx,
    r: Rect,
    right_edge: f32,
    left_slot: Option<&dyn Fn(&mut Ctx, Rect)>,
    status_text: Option<&str>,
) {
    let t = ctx.theme;
    let left_x = r.x() + space::XS;
    let left_w = (right_edge - space::XS - left_x).max(0.0);
    let left_r = Rect::new(
        left_x,
        r.y() + stroke::DEFAULT,
        left_w,
        (r.h() - stroke::DEFAULT).max(1.0),
    );
    if left_w <= 0.0 {
        return;
    }
    if let Some(draw_left) = left_slot {
        draw_left(ctx, left_r);
    } else if let Some(text) = status_text {
        let st = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Regular,
            color: t.text_secondary(),
        };
        let disp = truncate_to_width(text, &st, left_r.w());
        if !disp.is_empty() {
            let m = Node::measure_text(&disp, &st);
            ctx.add(Node::Text {
                rect: Rect::new(
                    left_r.x(),
                    left_r.y() + (left_r.h() - m.h) / 2.0,
                    m.w.min(left_r.w()),
                    m.h,
                ),
                content: disp,
                style: st,
            });
        }
    }
}

fn render_status_icon_btn(
    ctx: &mut Ctx,
    r: Rect,
    icon: char,
    tooltip: &str,
    enabled: bool,
    active: bool,
    on_click: impl Fn() + 'static,
) {
    let t = ctx.theme;
    let hit = ctx.add(Node::Rect {
        rect: r,
        fill: pergola::Color::TRANSPARENT,
        radius: pergola::theme::radius::XS,
    });
    let hov = enabled && ctx.is_hovered(hit);
    let prs = enabled && ctx.is_pressed(hit);
    let bg = if !enabled {
        pergola::Color::TRANSPARENT
    } else if active {
        let base = t.accent_bg();
        if prs {
            t.state_pressed().over(base)
        } else if hov {
            t.state_hover().over(base)
        } else {
            base
        }
    } else if prs {
        t.state_pressed()
    } else if hov {
        t.state_hover()
    } else {
        pergola::Color::TRANSPARENT
    };
    if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(hit) {
        *fill = bg;
    }
    let fg = if !enabled {
        t.text_disabled()
    } else if active {
        t.accent_fg()
    } else if hov || prs {
        t.text_primary()
    } else {
        t.text_secondary()
    };
    let st = TextStyle {
        family: font::ICONS.into(),
        size: 14.0,
        weight: Weight::Regular,
        color: fg,
    };
    let gm = Node::measure_text(&icon.to_string(), &st);
    ctx.tree.insert(
        Some(hit),
        Node::Text {
            rect: Rect::new(
                r.x() + (r.w() - gm.w) / 2.0,
                r.y() + (r.h() - gm.h) / 2.0,
                gm.w,
                gm.h,
            ),
            content: icon.to_string(),
            style: st,
        },
    );
    if enabled {
        ctx.on_click(hit, on_click);
        ctx.focusable(hit);
    }
    ctx.tooltip(hit, tooltip);
}
