//! Atrium Signature Header Primitives & Unified [`HeaderBar`]
//! (`docs/design/atrium-visual-language.md` §17).
//!
//! Shared OS-wide header vocabulary used both by single-tier Atrium desktop
//! apps ([`HeaderBar`]: `38 px` default / `36 px` compact) and by 2-tier
//! authoring suites (`officina-chrome::OfficinaRibbon` Tier 1):
//!
//! - [`AppMark`]: `22×22` deep-teal architectural emblem (`brand_bg` +
//!   `brand_border` + `2 px` left `brand_fg` bar + `14 pt` Phosphor glyph +
//!   tooltip).
//! - [`CapsuleTab`] & [`CapsuleTabs`]: `24 px` recessed Architectural Stone
//!   Capsule Mode Switcher (`bg_surface`, `1 px border_default`, `radius=6`,
//!   active `bg_elevated` pill + `border_control` + `accent_fg` Medium +
//!   `14×2 px` `accent_mark` bottom micro-bar, contextual `accent_bg` /
//!   `accent_mark` support, invariant per-tab `NodeId`s, click + optional
//!   double-click + keyboard Left/Right navigation).
//! - [`QuickAction`] (alias [`QuickAccessAction`]) & [`QuickAccessBar`]:
//!   compact `24×24` icon buttons with optional dirty dot, active/disabled
//!   states, tooltips, and optional leading `File ▾` menu.
//! - [`PrimaryCta`]: at most one solid `accent_fill` primary CTA per window.
//! - [`HeaderBar`]: unified single-tier desktop app header composing Left
//!   (`AppMark` + truncated title + divider + `QuickAccessBar` / custom left
//!   slot), Center (centered `CapsuleTabs` OR centered custom widget closure),
//!   and Right (`Search…` Command Palette pill, Inspector toggle, custom icon
//!   actions, optional single `PrimaryCta`) with guaranteed centering at
//!   `1280 px` and zero overlap at `1024 px`.

use std::rc::Rc;
use std::sync::Arc;

use pergola::event::{Event, Key, KeyEventKind};
use pergola::geom::Rect;
use pergola::node::{Node, TextStyle};
use pergola::reactive::Mutable;
use pergola::theme::{font, radius, space, stroke, type_size, Semantic, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{phosphor, Button, Divider, MenuButton, MenuItem, MenuState, TabItem};
use pergola::Color;

/// Default height of [`HeaderBar`] (`38 px`, aligned with Forum Bar).
pub const HEADER_BAR_H: f32 = 38.0;
/// Compact height of [`HeaderBar`] (`36 px`).
pub const HEADER_BAR_COMPACT_H: f32 = 36.0;

/// Standard `22×22` size of [`AppMark`].
pub const APP_MARK_SIZE: f32 = 22.0;
/// Corner radius of [`AppMark`] (`5 px`).
pub const APP_MARK_RADIUS: f32 = 5.0;
/// Left architectural accent bar width inside [`AppMark`] (`2 px`).
pub const APP_MARK_BAR_W: f32 = 2.0;

/// Standard height of the Architectural Stone Capsule track (`24 px`).
pub const CAPSULE_H: f32 = 24.0;
/// Minimum horizontal breathing gap on each side of the center slot (`8 px`).
pub const CAPSULE_MIN_GAP: f32 = 8.0;

/// Standard compact header icon button size (`24×24`).
pub const HEADER_BTN_SIZE: f32 = 24.0;
/// Standard gap between compact header buttons (`4 px`).
pub const HEADER_BTN_GAP: f32 = 4.0;
/// Width of the expanded right-hand `Search…` Command Palette pill (`104 px`).
pub const SEARCH_PILL_W: f32 = 104.0;

const CAPSULE_PAD: f32 = 2.0;
const CAPSULE_PILL_H: f32 = CAPSULE_H - 2.0 * CAPSULE_PAD;
const CAPSULE_PILL_RADIUS: f32 = 4.5;
const CAPSULE_TAB_PAD_X: f32 = 10.0;
const CAPSULE_TAB_MIN_PAD_X: f32 = 4.0;
const CAPSULE_TAB_GAP: f32 = 2.0;
const CAPSULE_MICRO_BAR_W: f32 = 14.0;
const CAPSULE_MICRO_BAR_H: f32 = 2.0;

const TITLE_MAX_W: f32 = 220.0;
const TITLE_MIN_W: f32 = 44.0;

/// Far-left architectural brand emblem (`22×22` deep-teal badge with `2 px`
/// left `brand_fg` bar and `14 pt` Phosphor glyph).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppMark {
    pub icon: char,
    pub label: &'static str,
}

impl AppMark {
    pub const fn new(icon: char, label: &'static str) -> Self {
        Self { icon, label }
    }

    /// Renders this `22×22` emblem at `(x, y)` using theme `brand_*` tokens.
    pub fn render_at(&self, ctx: &mut Ctx, x: f32, y: f32) {
        let t = ctx.theme;
        let mark_r = Rect::new(x, y, APP_MARK_SIZE, APP_MARK_SIZE);
        let mark_edge = ctx.add(Node::Rect {
            rect: mark_r,
            fill: t.brand_border(),
            radius: APP_MARK_RADIUS,
        });
        ctx.tree.insert(
            Some(mark_edge),
            Node::Rect {
                rect: Rect::new(
                    mark_r.x() + stroke::DEFAULT,
                    mark_r.y() + stroke::DEFAULT,
                    APP_MARK_SIZE - 2.0 * stroke::DEFAULT,
                    APP_MARK_SIZE - 2.0 * stroke::DEFAULT,
                ),
                fill: t.brand_bg(),
                radius: (APP_MARK_RADIUS - stroke::DEFAULT).max(0.0),
            },
        );
        // Subtle 2 px left vertical architectural bar in brand_fg
        ctx.tree.insert(
            Some(mark_edge),
            Node::Rect {
                rect: Rect::new(
                    mark_r.x() + stroke::DEFAULT,
                    mark_r.y() + 4.0,
                    APP_MARK_BAR_W,
                    APP_MARK_SIZE - 8.0,
                ),
                fill: t.brand_fg(),
                radius: 1.0,
            },
        );
        let ic_st = TextStyle {
            family: font::ICONS.into(),
            size: 14.0,
            weight: Weight::Regular,
            color: t.brand_fg(),
        };
        let ic_s = self.icon.to_string();
        let ic_m = Node::measure_text(&ic_s, &ic_st);
        let inner_x = mark_r.x() + stroke::DEFAULT + APP_MARK_BAR_W;
        let inner_w = APP_MARK_SIZE - 2.0 * stroke::DEFAULT - APP_MARK_BAR_W;
        ctx.tree.insert(
            Some(mark_edge),
            Node::Text {
                rect: Rect::new(
                    inner_x + (inner_w - ic_m.w) * 0.5,
                    mark_r.y() + (APP_MARK_SIZE - ic_m.h) * 0.5,
                    ic_m.w,
                    ic_m.h,
                ),
                content: ic_s,
                style: ic_st,
            },
        );
        ctx.tooltip(mark_edge, self.label);
    }
}

/// Draws the pixel-identical `22×22` Atrium [`AppMark`] emblem directly into a
/// raw `fresco_client::FrameBuilder` for security-critical system sheets
/// (`opifex-sheet`, `arca-ui`, `sigillum-ui`, `monstrator`) that drive Fresco
/// without Pergola's event loop.
///
/// `(x, y)` are in logical points; `scale` is the window's device pixels per
/// point (`Connection::window_scale` / `Resized.scale`; non-finite or `<= 0`
/// falls back to `1.0`). When `icon_font` is `Some(fid)` with `fid != 0`, emits
/// the centered `14 pt` Phosphor `icon` glyph in `brand_fg`; when `None` (or
/// `Some(0)`), the glyph is gracefully omitted without panicking.
#[allow(clippy::too_many_arguments)]
pub fn draw_raw_app_mark(
    fb: &mut fresco_client::FrameBuilder<'_>,
    icon_font: Option<u32>,
    theme: Semantic,
    x: f32,
    y: f32,
    scale: f32,
    icon: char,
) -> std::io::Result<()> {
    let k = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let (ox, oy, ow, oh) = pergola::surface::snap_rect(x, y, APP_MARK_SIZE, APP_MARK_SIZE, k);
    let b = pergola::surface::hairline(k);

    let rect_params = |rx: f32, ry: f32, rw: f32, rh: f32, c: Color, rad_pt: f32| {
        fresco_protocol::RectParams {
            x: rx,
            y: ry,
            w: rw.max(0.0),
            h: rh.max(0.0),
            r: c.r,
            g: c.g,
            b: c.b,
            a: c.a,
            radius: (rad_pt * k).max(0.0),
        }
    };

    // 1. 22x22 outer border rect (`brand_border`, radius = 5.0 pt)
    fb.rect(rect_params(
        ox,
        oy,
        ow,
        oh,
        theme.brand_border(),
        APP_MARK_RADIUS,
    ))?;

    // 2. 20x20 inner fill rect (`brand_bg`, radius = 4.0 pt)
    fb.rect(rect_params(
        ox + b,
        oy + b,
        (ow - 2.0 * b).max(0.0),
        (oh - 2.0 * b).max(0.0),
        theme.brand_bg(),
        (APP_MARK_RADIUS - stroke::DEFAULT).max(0.0),
    ))?;

    // 3. 2x14 left vertical architectural bar (`brand_fg`, radius = 1.0 pt)
    let bar_w = (APP_MARK_BAR_W * k).round().max(1.0);
    let (bar_y, bar_h) = pergola::surface::snap_span(y + 4.0, APP_MARK_SIZE - 8.0, k);
    fb.rect(rect_params(ox + b, bar_y, bar_w, bar_h, theme.brand_fg(), 1.0))?;

    // 4. Centered 14 pt Phosphor glyph in `brand_fg` (skipped if no icon font)
    if let Some(fid) = icon_font.filter(|&id| id != 0) {
        const ICON_PT: f32 = 14.0;
        let inner_x = x + stroke::DEFAULT + APP_MARK_BAR_W;
        let inner_w = APP_MARK_SIZE - 2.0 * stroke::DEFAULT - APP_MARK_BAR_W;
        let gx = ((inner_x + (inner_w - ICON_PT) * 0.5) * k).round();
        let gy = ((y + (APP_MARK_SIZE - ICON_PT) * 0.5) * k).round();
        let fg = theme.brand_fg();
        fb.text_run(
            fid,
            ICON_PT * k,
            gx,
            gy,
            [fg.r, fg.g, fg.b, fg.a],
            icon.to_string(),
        )?;
    }

    Ok(())
}

/// One tab pill inside [`CapsuleTabs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapsuleTab {
    pub label: String,
    pub icon: Option<char>,
    pub tooltip: Option<String>,
    pub contextual: bool,
}

impl CapsuleTab {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            icon: None,
            tooltip: None,
            contextual: false,
        }
    }

    /// A contextual tab (e.g. `Table`, `Chart`, `Image`) rendered with a subtle
    /// `accent_bg()` pill and `accent_fg()` label.
    pub fn contextual(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            icon: None,
            tooltip: None,
            contextual: true,
        }
    }

    pub fn icon(mut self, ch: char) -> Self {
        self.icon = Some(ch);
        self
    }

    pub fn tooltip(mut self, tip: impl Into<String>) -> Self {
        self.tooltip = Some(tip.into());
        self
    }
}

impl From<TabItem> for CapsuleTab {
    fn from(item: TabItem) -> Self {
        Self {
            label: item.label,
            icon: item.icon,
            tooltip: item.tooltip,
            contextual: item.contextual,
        }
    }
}

impl From<&TabItem> for CapsuleTab {
    fn from(item: &TabItem) -> Self {
        Self {
            label: item.label.clone(),
            icon: item.icon,
            tooltip: item.tooltip.clone(),
            contextual: item.contextual,
        }
    }
}

/// `24 px` Architectural Stone Capsule Mode Switcher (`bg_surface`,
/// `1 px border_default`, `radius = 6`, active `bg_elevated` pill with
/// `border_control` + `accent_fg` Medium + `14×2 px` `accent_mark` bottom
/// micro-bar, stable per-tab `NodeId`s, click + optional double-click +
/// keyboard Left/Right navigation).
pub struct CapsuleTabs {
    pub active: Mutable<usize>,
    pub tabs: Vec<CapsuleTab>,
    pub x: f32,
    pub y: f32,
    pub max_width: Option<f32>,
    on_change: Option<Rc<dyn Fn(usize)>>,
    on_double_click: Option<Rc<dyn Fn()>>,
}

impl CapsuleTabs {
    pub fn new(active: Mutable<usize>, tabs: Vec<CapsuleTab>) -> Self {
        Self {
            active,
            tabs,
            x: 0.0,
            y: 0.0,
            max_width: None,
            on_change: None,
            on_double_click: None,
        }
    }

    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.x = x;
        self.y = y;
        self
    }

    pub fn max_width(mut self, max_w: f32) -> Self {
        self.max_width = Some(max_w.max(0.0));
        self
    }

    pub fn on_change(mut self, f: impl Fn(usize) + 'static) -> Self {
        self.on_change = Some(Rc::new(f));
        self
    }

    pub fn on_double_click(mut self, f: impl Fn() + 'static) -> Self {
        self.on_double_click = Some(Rc::new(f));
        self
    }

    /// Natural width of `tabs` with full `10 px` per-side pill padding.
    pub fn measure_tabs_width(tabs: &[CapsuleTab]) -> f32 {
        let content_ws: Vec<f32> = tabs.iter().map(measure_capsule_tab_content).collect();
        measure_capsule_width(&content_ws, CAPSULE_TAB_PAD_X)
    }

    /// Natural width of this capsule switcher at full horizontal padding.
    pub fn natural_width(&self) -> f32 {
        Self::measure_tabs_width(&self.tabs)
    }

    /// Renders this capsule centered inside `[bar_x, bar_x + bar_w]` while
    /// clamping strictly between `left_end + CAPSULE_MIN_GAP` and
    /// `right_start - CAPSULE_MIN_GAP` (compressing pill padding from `10 px`
    /// down to `4 px` if space is tight).
    #[allow(clippy::too_many_arguments)]
    pub fn render_centered(
        &self,
        ctx: &mut Ctx,
        bar_x: f32,
        bar_y: f32,
        bar_w: f32,
        bar_h: f32,
        left_end: f32,
        right_start: f32,
    ) {
        if self.tabs.is_empty() {
            return;
        }
        let content_ws: Vec<f32> = self.tabs.iter().map(measure_capsule_tab_content).collect();
        let natural_w = measure_capsule_width(&content_ws, CAPSULE_TAB_PAD_X);
        let avail_between = (right_start - left_end - 2.0 * CAPSULE_MIN_GAP).max(0.0);
        let pad_x = fit_capsule_pad_x(natural_w, avail_between, self.tabs.len());
        let capsule_w = measure_capsule_width(&content_ws, pad_x);

        let min_cx = left_end + CAPSULE_MIN_GAP;
        let max_cx = right_start - CAPSULE_MIN_GAP - capsule_w;
        let (cx, final_w) = if min_cx <= max_cx {
            let centered = (bar_x + (bar_w - capsule_w) * 0.5).clamp(min_cx, max_cx);
            (centered, capsule_w)
        } else {
            let tight_avail = (right_start - left_end - 2.0 * space::XXS).max(0.0);
            (left_end + space::XXS, capsule_w.min(tight_avail))
        };
        let cy = bar_y + (bar_h - CAPSULE_H) * 0.5;
        self.render_inner(ctx, cx, cy, final_w, pad_x, &content_ws);
    }

    fn render_inner(
        &self,
        ctx: &mut Ctx,
        cx: f32,
        cy: f32,
        final_capsule_w: f32,
        pad_x: f32,
        tab_content_ws: &[f32],
    ) {
        if final_capsule_w < 16.0 || self.tabs.is_empty() {
            return;
        }
        let t = ctx.theme;
        let track_r = Rect::new(cx, cy, final_capsule_w, CAPSULE_H);
        let track_edge = ctx.add(Node::Rect {
            rect: track_r,
            fill: t.border_default(),
            radius: radius::SM,
        });
        let track_inner = ctx.tree.insert(
            Some(track_edge),
            Node::Rect {
                rect: Rect::new(
                    track_r.x() + stroke::DEFAULT,
                    track_r.y() + stroke::DEFAULT,
                    (track_r.w() - 2.0 * stroke::DEFAULT).max(1.0),
                    (track_r.h() - 2.0 * stroke::DEFAULT).max(1.0),
                ),
                fill: t.bg_surface(),
                radius: (radius::SM - stroke::DEFAULT).max(0.0),
            },
        );

        let active_tab = self.active.get().min(self.tabs.len().saturating_sub(1));
        let pill_y = cy + CAPSULE_PAD;
        let max_pill_right = track_r.x() + track_r.w() - CAPSULE_PAD;
        let mut px = cx + CAPSULE_PAD;

        for (i, (item, &content_w)) in self.tabs.iter().zip(tab_content_ws).enumerate() {
            let pill_w = (content_w + 2.0 * pad_x).ceil();
            if px + pill_w > max_pill_right + 0.5 && i > 0 {
                break;
            }
            let clamped_pill_w = pill_w.min((max_pill_right - px).max(1.0));
            let pill_r = Rect::new(px, pill_y, clamped_pill_w, CAPSULE_PILL_H);
            let on = i == active_tab;

            // Outer pill node (border when active, transparent hit area when inactive)
            let outer_fill = if on {
                if item.contextual {
                    t.accent_mark()
                } else {
                    t.border_control()
                }
            } else {
                Color::TRANSPARENT
            };
            let hit = ctx.tree.insert(
                Some(track_inner),
                Node::Rect {
                    rect: pill_r,
                    fill: outer_fill,
                    radius: CAPSULE_PILL_RADIUS,
                },
            );
            let hovered = ctx.is_hovered(hit);
            let pressed = ctx.is_pressed(hit);

            // Inner fill node (always emitted so per-tab NodeIds stay invariant
            // across active-tab switches for reliable double-click tracking).
            let (inner_rect, inner_radius, inner_fill) = if on {
                (
                    Rect::new(
                        pill_r.x() + stroke::DEFAULT,
                        pill_r.y() + stroke::DEFAULT,
                        (pill_r.w() - 2.0 * stroke::DEFAULT).max(1.0),
                        (pill_r.h() - 2.0 * stroke::DEFAULT).max(1.0),
                    ),
                    (CAPSULE_PILL_RADIUS - stroke::DEFAULT).max(0.0),
                    if item.contextual {
                        t.accent_bg()
                    } else {
                        t.bg_elevated()
                    },
                )
            } else {
                let fill = if item.contextual {
                    if pressed {
                        t.state_pressed().over(t.accent_bg())
                    } else if hovered {
                        t.state_hover().over(t.accent_bg())
                    } else {
                        t.accent_bg()
                    }
                } else if pressed {
                    t.state_pressed()
                } else if hovered {
                    t.state_hover()
                } else {
                    Color::TRANSPARENT
                };
                (pill_r, CAPSULE_PILL_RADIUS, fill)
            };
            ctx.tree.insert(
                Some(hit),
                Node::Rect {
                    rect: inner_rect,
                    fill: inner_fill,
                    radius: inner_radius,
                },
            );

            // Label & optional leading icon
            let fg = if item.contextual || on {
                t.accent_fg()
            } else if hovered {
                t.text_primary()
            } else {
                t.text_secondary()
            };
            let lbl_weight = if on { Weight::Medium } else { Weight::Regular };
            let lbl_st = TextStyle {
                family: font::SANS.into(),
                size: type_size::SM,
                weight: lbl_weight,
                color: fg,
            };
            let lbl_m = Node::measure_text(&item.label, &lbl_st);
            let ic_part = item.icon.map(|ch| {
                let ic_st = TextStyle {
                    family: font::ICONS.into(),
                    size: 14.0,
                    weight: Weight::Regular,
                    color: fg,
                };
                let ic_s = ch.to_string();
                let ic_m = Node::measure_text(&ic_s, &ic_st);
                (ic_s, ic_st, ic_m)
            });
            let actual_content_w =
                ic_part.as_ref().map_or(0.0, |p| p.2.w + space::XXS) + lbl_m.w;
            let mut tx = pill_r.x() + ((pill_r.w() - actual_content_w) * 0.5).max(2.0);
            if let Some((ic_s, ic_st, ic_m)) = ic_part {
                ctx.tree.insert(
                    Some(hit),
                    Node::Text {
                        rect: Rect::new(
                            tx,
                            pill_r.y() + (pill_r.h() - ic_m.h) * 0.5,
                            ic_m.w,
                            ic_m.h,
                        ),
                        content: ic_s,
                        style: ic_st,
                    },
                );
                tx += ic_m.w + space::XXS;
            }
            ctx.tree.insert(
                Some(hit),
                Node::Text {
                    rect: Rect::new(
                        tx,
                        pill_r.y() + (pill_r.h() - lbl_m.h) * 0.5,
                        lbl_m.w,
                        lbl_m.h,
                    ),
                    content: item.label.clone(),
                    style: lbl_st,
                },
            );

            // Refined 14×2 px micro-accent bar tucked along bottom inner edge of active pill
            let bar_w = CAPSULE_MICRO_BAR_W.min((pill_r.w() - 6.0).max(4.0));
            ctx.tree.insert(
                Some(hit),
                Node::Rect {
                    rect: Rect::new(
                        pill_r.x() + (pill_r.w() - bar_w) * 0.5,
                        pill_r.y() + pill_r.h() - stroke::DEFAULT - CAPSULE_MICRO_BAR_H,
                        bar_w,
                        CAPSULE_MICRO_BAR_H,
                    ),
                    fill: if on {
                        t.accent_mark()
                    } else {
                        Color::TRANSPARENT
                    },
                    radius: CAPSULE_MICRO_BAR_H * 0.5,
                },
            );

            // Click switches active tab
            let active_mut = self.active.clone();
            let user_cb = self.on_change.clone();
            ctx.on_click(hit, move || {
                active_mut.set(i);
                if let Some(cb) = &user_cb {
                    cb(i);
                }
            });
            // Optional double-click callback (e.g. Ribbon fold/unfold)
            if let Some(dbl) = &self.on_double_click {
                let dbl_cb = dbl.clone();
                ctx.on_double_click(hit, move || dbl_cb());
            }
            if let Some(tip) = &item.tooltip {
                ctx.tooltip(hit, tip.clone());
            }

            px += clamped_pill_w + CAPSULE_TAB_GAP;
        }

        // Keyboard Left/Right navigation on the capsule track
        ctx.focusable(track_edge);
        let nav_active = self.active.clone();
        let nav_cb = self.on_change.clone();
        let tab_count = self.tabs.len();
        ctx.on_key(track_edge, move |ev| {
            let Event::Key {
                kind: KeyEventKind::Down,
                key,
                ..
            } = ev
            else {
                return;
            };
            let delta: isize = match key {
                Key::Right => 1,
                Key::Left => -1,
                _ => return,
            };
            if tab_count == 0 {
                return;
            }
            let next = (nav_active.get() as isize + delta).rem_euclid(tab_count as isize) as usize;
            nav_active.set(next);
            if let Some(cb) = &nav_cb {
                cb(next);
            }
        });
    }
}

impl View for CapsuleTabs {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        if self.tabs.is_empty() {
            return;
        }
        let content_ws: Vec<f32> = self.tabs.iter().map(measure_capsule_tab_content).collect();
        let natural_w = measure_capsule_width(&content_ws, CAPSULE_TAB_PAD_X);
        let (pad_x, final_w) = if let Some(max_w) = self.max_width {
            let pad = fit_capsule_pad_x(natural_w, max_w, self.tabs.len());
            let w = measure_capsule_width(&content_ws, pad).min(max_w);
            (pad, w)
        } else {
            (CAPSULE_TAB_PAD_X, natural_w)
        };
        self.render_inner(ctx, self.x, self.y, final_w, pad_x, &content_ws);
    }
}

/// One compact `24×24` icon-only action in a header's left [`QuickAccessBar`]
/// or right utility cluster.
#[derive(Clone)]
pub struct QuickAction {
    pub label: String,
    pub icon: char,
    pub tooltip: String,
    pub enabled: bool,
    pub active: bool,
    pub dirty_dot: bool,
    on_click: Arc<dyn Fn() + Send + Sync>,
}

/// Backward-compatible alias used by `officina-chrome`.
pub type QuickAccessAction = QuickAction;

impl QuickAction {
    pub fn new(
        label: impl Into<String>,
        icon: char,
        tooltip: impl Into<String>,
        on_click: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            label: label.into(),
            icon,
            tooltip: tooltip.into(),
            enabled: true,
            active: false,
            dirty_dot: false,
            on_click: Arc::new(on_click),
        }
    }

    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    pub fn active(mut self, on: bool) -> Self {
        self.active = on;
        self
    }

    /// Shows a small `accent_mark` dirty indicator dot in the top-right corner
    /// (used on Save when a document has unsaved edits).
    pub fn dirty_dot(mut self, dirty: bool) -> Self {
        self.dirty_dot = dirty;
        self
    }

    /// Renders this compact `24×24` ghost icon button at `(x, y)`.
    pub fn render_at(&self, ctx: &mut Ctx, x: f32, y: f32) {
        let t = ctx.theme;
        let cb = self.on_click.clone();
        Button::ghost(self.label.clone())
            .icon(self.icon)
            .icon_size(14.0)
            .at(x, y)
            .width(HEADER_BTN_SIZE)
            .height(HEADER_BTN_SIZE)
            .active(self.active)
            .enabled(self.enabled)
            .tooltip(self.tooltip.clone())
            .on_click(move || cb())
            .render(ctx);
        if self.dirty_dot {
            ctx.add(Node::Rect {
                rect: Rect::new(x + HEADER_BTN_SIZE - 6.0, y + 2.0, 5.0, 5.0),
                fill: t.accent_mark(),
                radius: radius::PILL,
            });
        }
    }
}

struct FileMenuSpec {
    label: String,
    open: Mutable<MenuState>,
    items: Vec<MenuItem>,
    on_pick: Rc<dyn Fn(usize)>,
}

/// Compact Quick Access strip for [`HeaderBar`] and `OfficinaRibbon` Tier 1
/// (`File ▾`, `Open`, `Save`, `Undo`, `Redo`, `Back`, `Forward`, `Refresh`,
/// `Print`, and app-specific [`QuickAction`]s).
#[derive(Default)]
pub struct QuickAccessBar {
    file_menu: Option<FileMenuSpec>,
    pub actions: Vec<QuickAction>,
}

impl QuickAccessBar {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a leading `File ▾` compact icon+label menu button.
    pub fn file_menu(
        mut self,
        open: Mutable<MenuState>,
        items: Vec<MenuItem>,
        on_pick: impl Fn(usize) + 'static,
    ) -> Self {
        self.file_menu = Some(FileMenuSpec {
            label: "File".into(),
            open,
            items,
            on_pick: Rc::new(on_pick),
        });
        self
    }

    pub fn open(mut self, on_click: impl Fn() + Send + Sync + 'static) -> Self {
        self.actions.push(QuickAction::new(
            "Open",
            phosphor::FOLDER_OPEN,
            "Open  Ctrl+O",
            on_click,
        ));
        self
    }

    pub fn save(mut self, dirty: bool, on_click: impl Fn() + Send + Sync + 'static) -> Self {
        self.actions.push(
            QuickAction::new("Save", phosphor::FLOPPY_DISK, "Save  Ctrl+S", on_click)
                .dirty_dot(dirty),
        );
        self
    }

    pub fn undo(
        mut self,
        enabled: bool,
        label: Option<&str>,
        on_click: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let tip = match label {
            Some(l) if !l.is_empty() => format!("Undo {l}  Ctrl+Z"),
            _ => "Undo  Ctrl+Z".into(),
        };
        self.actions.push(
            QuickAction::new("Undo", phosphor::ARROW_COUNTER_CLOCKWISE, tip, on_click)
                .enabled(enabled),
        );
        self
    }

    pub fn redo(mut self, enabled: bool, on_click: impl Fn() + Send + Sync + 'static) -> Self {
        self.actions.push(
            QuickAction::new(
                "Redo",
                phosphor::ARROW_CLOCKWISE,
                "Redo  Ctrl+Shift+Z",
                on_click,
            )
            .enabled(enabled),
        );
        self
    }

    pub fn save_as(mut self, on_click: impl Fn() + Send + Sync + 'static) -> Self {
        self.actions.push(QuickAction::new(
            "Save As",
            phosphor::DOWNLOAD_SIMPLE,
            "Save As…  Ctrl+Shift+S",
            on_click,
        ));
        self
    }

    pub fn print(mut self, on_click: impl Fn() + Send + Sync + 'static) -> Self {
        self.actions.push(QuickAction::new(
            "Print",
            phosphor::PRINTER,
            "Print…  Ctrl+P",
            on_click,
        ));
        self
    }

    pub fn back(mut self, enabled: bool, on_click: impl Fn() + Send + Sync + 'static) -> Self {
        self.actions.push(
            QuickAction::new("Back", phosphor::ARROW_LEFT, "Back  Alt+Left", on_click)
                .enabled(enabled),
        );
        self
    }

    pub fn forward(mut self, enabled: bool, on_click: impl Fn() + Send + Sync + 'static) -> Self {
        self.actions.push(
            QuickAction::new(
                "Forward",
                phosphor::ARROW_RIGHT,
                "Forward  Alt+Right",
                on_click,
            )
            .enabled(enabled),
        );
        self
    }

    pub fn refresh(mut self, on_click: impl Fn() + Send + Sync + 'static) -> Self {
        self.actions.push(QuickAction::new(
            "Refresh",
            phosphor::ARROWS_CLOCKWISE,
            "Refresh  Ctrl+R",
            on_click,
        ));
        self
    }

    pub fn action(mut self, action: QuickAction) -> Self {
        self.actions.push(action);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.file_menu.is_none() && self.actions.is_empty()
    }

    /// Exact horizontal width occupied by the file menu + icon actions.
    pub fn natural_width(&self) -> f32 {
        let file_menu_w = self.file_menu.as_ref().map(|fm| {
            MenuButton::new(fm.label.clone(), fm.open.clone(), Vec::new(), |_| {})
                .compact()
                .lead(phosphor::FILE_TEXT)
                .natural_width()
        });
        let qa_n = self.actions.len();
        let mut acc = 0.0;
        if let Some(mw) = file_menu_w {
            acc += mw;
            if qa_n > 0 {
                acc += HEADER_BTN_GAP;
            }
        }
        if qa_n > 0 {
            acc += qa_n as f32 * HEADER_BTN_SIZE
                + qa_n.saturating_sub(1) as f32 * HEADER_BTN_GAP;
        }
        acc
    }

    /// Renders all items left-to-right starting at `(x, y)` and returns the
    /// resulting right edge `x`.
    pub fn render_at(&self, ctx: &mut Ctx, mut x: f32, y: f32) -> f32 {
        if let Some(fm) = &self.file_menu {
            let pick = fm.on_pick.clone();
            let mb = MenuButton::new(
                fm.label.clone(),
                fm.open.clone(),
                fm.items.clone(),
                move |i| pick(i),
            )
            .at(x, y)
            .compact()
            .lead(phosphor::FILE_TEXT)
            .tooltip("File menu");
            let mw = mb.natural_width();
            mb.render(ctx);
            x += mw;
            if !self.actions.is_empty() {
                x += HEADER_BTN_GAP;
            }
        }

        for (idx, act) in self.actions.iter().enumerate() {
            act.render_at(ctx, x, y);
            x += HEADER_BTN_SIZE;
            if idx + 1 < self.actions.len() {
                x += HEADER_BTN_GAP;
            }
        }
        x
    }
}

/// Optional single primary CTA on the right of a window header (e.g.,
/// `Present` in Slides, `Compose` in Mail, `+ Event` in Calendar).
/// At most **one** `accent_fill` CTA is allowed per window.
#[derive(Clone)]
pub struct PrimaryCta {
    pub label: String,
    pub icon: Option<char>,
    pub tooltip: Option<String>,
    pub enabled: bool,
    on_click: Arc<dyn Fn() + Send + Sync>,
}

impl PrimaryCta {
    pub fn new(
        label: impl Into<String>,
        icon: Option<char>,
        on_click: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            label: label.into(),
            icon,
            tooltip: None,
            enabled: true,
            on_click: Arc::new(on_click),
        }
    }

    pub fn tooltip(mut self, tip: impl Into<String>) -> Self {
        self.tooltip = Some(tip.into());
        self
    }

    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    /// Exact width needed to render this primary CTA without clipping.
    pub fn natural_width(&self) -> f32 {
        let st = TextStyle {
            family: font::SANS.into(),
            size: type_size::SM,
            weight: Weight::Medium,
            color: Color::TRANSPARENT,
        };
        let lw = Node::measure_text(&self.label, &st).w;
        let iw = self.icon.map_or(0.0, |_| 14.0 + space::XXS);
        (16.0 + iw + lw).ceil().max(64.0)
    }

    /// Renders this primary CTA at `(x, y)` with width `w` and height `h`.
    pub fn render_at(&self, ctx: &mut Ctx, x: f32, y: f32, w: f32, h: f32) {
        let cb = self.on_click.clone();
        let mut b = Button::primary(self.label.clone())
            .at(x, y)
            .width(w)
            .height(h)
            .enabled(self.enabled)
            .on_click(move || cb());
        if let Some(ic) = self.icon {
            b = b.lead(ic).icon_size(14.0);
        }
        if let Some(tip) = &self.tooltip {
            b = b.tooltip(tip.clone());
        }
        b.render(ctx);
    }
}

/// Truncates `text` cleanly with an ellipsis so it fits inside `max_w`.
pub fn truncate_to_width(text: &str, style: &TextStyle, max_w: f32) -> String {
    if !max_w.is_finite() || max_w <= 0.0 || text.is_empty() {
        return String::new();
    }
    if Node::measure_text(text, style).w <= max_w {
        return text.to_string();
    }
    let ell_w = Node::measure_text("…", style).w;
    if ell_w >= max_w {
        return String::new();
    }
    let mut out = String::new();
    for ch in text.chars() {
        out.push(ch);
        if Node::measure_text(&out, style).w + ell_w > max_w {
            out.pop();
            break;
        }
    }
    if out.is_empty() {
        return String::new();
    }
    out.push('…');
    out
}

/// Renders the right-hand Command Palette trigger (`104 px` `Search…` pill when
/// `show_pill` is `true`, otherwise a `24×24` `MAGNIFYING_GLASS` ghost icon
/// button), aligned right-to-left ending at `right_x`. Returns the left edge of
/// the rendered trigger.
pub fn render_palette_trigger(
    ctx: &mut Ctx,
    right_x: f32,
    y: f32,
    show_pill: bool,
    on_click: Arc<dyn Fn() + Send + Sync>,
) -> f32 {
    let t = ctx.theme;
    if show_pill {
        let x = right_x - SEARCH_PILL_W;
        let pill_r = Rect::new(x, y, SEARCH_PILL_W, HEADER_BTN_SIZE);
        let edge = ctx.add(Node::Rect {
            rect: pill_r,
            fill: t.border_default(),
            radius: radius::SM,
        });
        let hov = ctx.is_hovered(edge);
        let prs = ctx.is_pressed(edge);
        let fill = if prs {
            t.state_pressed().over(t.bg_canvas())
        } else if hov {
            t.state_hover().over(t.bg_canvas())
        } else {
            t.bg_canvas()
        };
        ctx.tree.insert(
            Some(edge),
            Node::Rect {
                rect: Rect::new(
                    pill_r.x() + stroke::DEFAULT,
                    pill_r.y() + stroke::DEFAULT,
                    (pill_r.w() - 2.0 * stroke::DEFAULT).max(1.0),
                    (pill_r.h() - 2.0 * stroke::DEFAULT).max(1.0),
                ),
                fill,
                radius: (radius::SM - stroke::DEFAULT).max(0.0),
            },
        );
        let ic_st = TextStyle {
            family: font::ICONS.into(),
            size: 14.0,
            weight: Weight::Regular,
            color: t.text_tertiary(),
        };
        let ic_m = Node::measure_text(&phosphor::MAGNIFYING_GLASS.to_string(), &ic_st);
        ctx.tree.insert(
            Some(edge),
            Node::Text {
                rect: Rect::new(
                    pill_r.x() + space::XS,
                    pill_r.y() + (pill_r.h() - ic_m.h) / 2.0,
                    ic_m.w,
                    ic_m.h,
                ),
                content: phosphor::MAGNIFYING_GLASS.to_string(),
                style: ic_st,
            },
        );
        let lbl_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::SM,
            weight: Weight::Regular,
            color: t.text_tertiary(),
        };
        let lbl_m = Node::measure_text("Search…", &lbl_st);
        ctx.tree.insert(
            Some(edge),
            Node::Text {
                rect: Rect::new(
                    pill_r.x() + space::XS + ic_m.w + space::XXS,
                    pill_r.y() + (pill_r.h() - lbl_m.h) / 2.0,
                    lbl_m.w,
                    lbl_m.h,
                ),
                content: "Search…".into(),
                style: lbl_st,
            },
        );
        ctx.on_click(edge, move || on_click());
        ctx.focusable(edge);
        ctx.tooltip(edge, "Command Palette  Ctrl+Shift+P");
        x
    } else {
        let x = right_x - HEADER_BTN_SIZE;
        Button::ghost("Command Palette")
            .icon(phosphor::MAGNIFYING_GLASS)
            .icon_size(14.0)
            .at(x, y)
            .width(HEADER_BTN_SIZE)
            .height(HEADER_BTN_SIZE)
            .tooltip("Command Palette  Ctrl+Shift+P")
            .on_click(move || on_click())
            .render(ctx);
        x
    }
}

enum HeaderCenter {
    None,
    Capsule {
        active: Mutable<usize>,
        tabs: Vec<CapsuleTab>,
        on_change: Option<Rc<dyn Fn(usize)>>,
    },
    Custom {
        preferred_w: f32,
        min_w: f32,
        draw: Rc<dyn Fn(&mut Ctx, Rect)>,
    },
}

/// Unified single-tier Atrium desktop app header (`38 px` default / `36 px`
/// compact) for non-ribbon applications (PDF Viewer, Calendar, Mail, Files,
/// Media Player, Settings, Navigator).
///
/// - **Left slot:** [`AppMark`] + truncated title + optional divider +
///   [`QuickAccessBar`] and/or custom left controls.
/// - **Center slot:** either centered [`CapsuleTabs`] OR a centered custom
///   widget closure (breadcrumb bar, search bar, address bar) — guaranteed
///   centered at `1280 px` and clamped with zero overlap at `1024 px`.
/// - **Right slot:** optional `Search…` Command Palette pill, optional
///   Inspector toggle, optional custom [`QuickAction`]s, and at most one
///   [`PrimaryCta`].
pub struct HeaderBar {
    pub rect: Rect,
    pub app_mark: Option<AppMark>,
    pub title: Option<String>,
    pub title_dirty: bool,
    pub quick_access: QuickAccessBar,
    left_slot: Option<(f32, Rc<dyn Fn(&mut Ctx, Rect)>)>,
    center: HeaderCenter,
    command_palette: Option<Arc<dyn Fn() + Send + Sync>>,
    inspector_toggle: Option<(bool, String, Arc<dyn Fn() + Send + Sync>)>,
    right_actions: Vec<QuickAction>,
    primary_cta: Option<PrimaryCta>,
}

impl HeaderBar {
    pub fn new(width: f32) -> Self {
        Self {
            rect: Rect::new(0.0, 0.0, width.max(0.0), HEADER_BAR_H),
            app_mark: None,
            title: None,
            title_dirty: false,
            quick_access: QuickAccessBar::new(),
            left_slot: None,
            center: HeaderCenter::None,
            command_palette: None,
            inspector_toggle: None,
            right_actions: Vec::new(),
            primary_cta: None,
        }
    }

    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.rect.origin.x = x;
        self.rect.origin.y = y;
        self
    }

    /// Compact `36 px` header height variant.
    pub fn compact(mut self) -> Self {
        self.rect.size.h = HEADER_BAR_COMPACT_H;
        self
    }

    /// Explicit header height override (clamped to `>= 32 px`).
    pub fn height(mut self, h: f32) -> Self {
        self.rect.size.h = h.max(32.0);
        self
    }

    /// Current height of this header bar (`38 px` default, `36 px` compact).
    pub fn height_px(&self) -> f32 {
        self.rect.h()
    }

    /// Sets the far-left architectural brand emblem (`22×22` deep-teal badge).
    pub fn app_mark(mut self, mark: AppMark) -> Self {
        self.app_mark = Some(mark);
        self
    }

    /// Optional truncated title displayed immediately after [`AppMark`].
    pub fn title(mut self, title: impl Into<String>, dirty: bool) -> Self {
        self.title = Some(title.into());
        self.title_dirty = dirty;
        self
    }

    /// Sets the left [`QuickAccessBar`] (e.g. Back/Forward, Open/Save/Print).
    pub fn quick_access(mut self, qa: QuickAccessBar) -> Self {
        self.quick_access = qa;
        self
    }

    /// Adds a custom fixed-width control group on the left (rendered after any
    /// [`QuickAccessBar`] items).
    pub fn left_slot(mut self, width: f32, draw: impl Fn(&mut Ctx, Rect) + 'static) -> Self {
        self.left_slot = Some((width.max(0.0), Rc::new(draw)));
        self
    }

    /// Places a centered Architectural Stone [`CapsuleTabs`] switcher in the
    /// center slot (e.g. Calendar `Day | Week | Month | Agenda` or Files
    /// `List | Grid | Columns`).
    pub fn capsule_tabs(mut self, active: Mutable<usize>, tabs: Vec<CapsuleTab>) -> Self {
        self.center = HeaderCenter::Capsule {
            active,
            tabs,
            on_change: None,
        };
        self
    }

    /// Wires a change callback on the centered [`CapsuleTabs`].
    pub fn on_tab_change(mut self, f: impl Fn(usize) + 'static) -> Self {
        if let HeaderCenter::Capsule { on_change, .. } = &mut self.center {
            *on_change = Some(Rc::new(f));
        }
        self
    }

    /// Places a centered custom widget closure in the center slot (e.g.
    /// Scrinium breadcrumb bar, Navigator address bar, Mail search bar).
    ///
    /// Centered at `preferred_w` whenever space allows, smoothly shrinking down
    /// to `min_w` (and clamping strictly between left and right clusters) when
    /// the window narrows.
    pub fn center_slot(
        mut self,
        preferred_w: f32,
        min_w: f32,
        draw: impl Fn(&mut Ctx, Rect) + 'static,
    ) -> Self {
        let pref = preferred_w.max(0.0);
        self.center = HeaderCenter::Custom {
            preferred_w: pref,
            min_w: min_w.clamp(0.0, pref),
            draw: Rc::new(draw),
        };
        self
    }

    /// Wires the right-hand `Search…` Command Palette trigger (`Ctrl+Shift+P`).
    pub fn on_command_palette(mut self, f: impl Fn() + Send + Sync + 'static) -> Self {
        self.command_palette = Some(Arc::new(f));
        self
    }

    /// Wires the right-hand Inspector toggle (`SIDEBAR_SIMPLE`, `Ctrl+Alt+I`).
    pub fn inspector_toggle(
        mut self,
        open: bool,
        on_toggle: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        self.inspector_toggle = Some((
            open,
            "Toggle Inspector  Ctrl+Alt+I".into(),
            Arc::new(on_toggle),
        ));
        self
    }

    /// Same as [`Self::inspector_toggle`] with a custom tooltip.
    pub fn inspector_toggle_tooltip(
        mut self,
        open: bool,
        tooltip: impl Into<String>,
        on_toggle: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        self.inspector_toggle = Some((open, tooltip.into(), Arc::new(on_toggle)));
        self
    }

    /// Appends one compact icon action to the right utility cluster (ordered
    /// left-to-right between the Inspector toggle and any [`PrimaryCta`]).
    pub fn right_action(mut self, action: QuickAction) -> Self {
        self.right_actions.push(action);
        self
    }

    /// Sets the right utility cluster icon actions (ordered left-to-right).
    pub fn right_actions(mut self, actions: Vec<QuickAction>) -> Self {
        self.right_actions = actions;
        self
    }

    /// Optional single primary CTA on the far right (e.g., `Compose`, `+ Event`).
    pub fn primary_cta(mut self, cta: PrimaryCta) -> Self {
        self.primary_cta = Some(cta);
        self
    }
}

impl View for HeaderBar {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let x0 = self.rect.x();
        let y0 = self.rect.y();
        let w = self.rect.w().max(0.0);
        let h = self.rect.h().max(0.0);
        if w <= 0.0 || h <= 0.0 {
            return;
        }

        // Background (`bg_surface`) + 1 px bottom hairline (`border_default`).
        ctx.add(Node::Rect {
            rect: self.rect,
            fill: t.bg_surface(),
            radius: 0.0,
        });
        ctx.add(Node::Rect {
            rect: Rect::new(x0, y0 + h - stroke::DEFAULT, w, stroke::DEFAULT),
            fill: t.border_default(),
            radius: 0.0,
        });

        let btn_y = y0 + (h - HEADER_BTN_SIZE) * 0.5;

        // Pre-measure center slot natural width for symmetry & Search pill fit.
        let center_pref_w = match &self.center {
            HeaderCenter::None => 0.0,
            HeaderCenter::Capsule { tabs, .. } => CapsuleTabs::measure_tabs_width(tabs),
            HeaderCenter::Custom { preferred_w, .. } => *preferred_w,
        };

        // Pre-measure left fixed controls (everything except the shrinkable title).
        let qa_w = self.quick_access.natural_width();
        let left_slot_w = self.left_slot.as_ref().map_or(0.0, |(sw, _)| *sw);
        let has_left_controls = !self.quick_access.is_empty() || left_slot_w > 0.0;
        let left_controls_w = qa_w
            + if !self.quick_access.is_empty() && left_slot_w > 0.0 {
                HEADER_BTN_GAP + left_slot_w
            } else {
                left_slot_w
            };
        let min_left_w = space::XS
            + if self.app_mark.is_some() {
                APP_MARK_SIZE
            } else {
                0.0
            }
            + if self.app_mark.is_some() && has_left_controls {
                space::XS + stroke::DEFAULT + space::XS
            } else {
                0.0
            }
            + left_controls_w;

        // Pre-measure right cluster (everything except Command Palette trigger).
        let cta_w = self.primary_cta.as_ref().map(PrimaryCta::natural_width);
        let mut right_base_w = space::XS;
        let mut has_right_item = false;
        if let Some(cw) = cta_w {
            right_base_w += cw;
            has_right_item = true;
        }
        if !self.right_actions.is_empty() {
            if has_right_item {
                right_base_w += HEADER_BTN_GAP;
            }
            let n = self.right_actions.len();
            right_base_w +=
                n as f32 * HEADER_BTN_SIZE + n.saturating_sub(1) as f32 * HEADER_BTN_GAP;
            has_right_item = true;
        }
        if self.inspector_toggle.is_some() {
            if has_right_item {
                right_base_w += HEADER_BTN_GAP;
            }
            right_base_w += HEADER_BTN_SIZE;
            has_right_item = true;
        }

        let show_search_pill = self.command_palette.is_some() && {
            let pill_extra = if has_right_item {
                HEADER_BTN_GAP + SEARCH_PILL_W
            } else {
                SEARCH_PILL_W
            };
            let right_with_pill = right_base_w + pill_extra;
            let right_edge_with_pill = x0 + w - right_with_pill;
            let ideal_center_right = x0 + (w + center_pref_w) * 0.5;
            (w - min_left_w - right_with_pill - center_pref_w) >= 2.0 * CAPSULE_MIN_GAP
                && (center_pref_w <= 0.0
                    || (ideal_center_right + CAPSULE_MIN_GAP) <= right_edge_with_pill)
        };

        // ── Right cluster (allocated right-to-left so it never clips) ──
        let mut rx = x0 + w - space::XS;
        let mut right_start = rx;
        let mut drew_right = false;

        // 1. Optional single PrimaryCta (far right)
        if let (Some(cta), Some(cw)) = (&self.primary_cta, cta_w) {
            rx -= cw;
            right_start = rx;
            cta.render_at(ctx, rx, btn_y, cw, HEADER_BTN_SIZE);
            drew_right = true;
        }

        // 2. Optional custom right icon actions (rendered in reverse so caller's
        //    order reads left-to-right)
        for act in self.right_actions.iter().rev() {
            if drew_right {
                rx -= HEADER_BTN_GAP;
            }
            rx -= HEADER_BTN_SIZE;
            right_start = rx;
            act.render_at(ctx, rx, btn_y);
            drew_right = true;
        }

        // 3. Optional Inspector toggle
        if let Some((insp_open, tip, on_toggle)) = &self.inspector_toggle {
            if drew_right {
                rx -= HEADER_BTN_GAP;
            }
            rx -= HEADER_BTN_SIZE;
            right_start = rx;
            let cb = on_toggle.clone();
            Button::ghost("Inspector")
                .icon(phosphor::SIDEBAR_SIMPLE)
                .icon_size(14.0)
                .at(rx, btn_y)
                .width(HEADER_BTN_SIZE)
                .height(HEADER_BTN_SIZE)
                .active(*insp_open)
                .tooltip(tip.clone())
                .on_click(move || cb())
                .render(ctx);
            drew_right = true;
        }

        // 4. Optional Command Palette trigger
        if let Some(on_pal) = &self.command_palette {
            if drew_right {
                rx -= HEADER_BTN_GAP;
            }
            right_start = render_palette_trigger(ctx, rx, btn_y, show_search_pill, on_pal.clone());
        }

        // ── Left cluster: AppMark + truncated title + Divider + QuickAccess + left_slot ──
        let ideal_cx = x0 + (w - center_pref_w) * 0.5;
        let target_cx = if center_pref_w > 0.0 {
            ideal_cx.min(right_start - CAPSULE_MIN_GAP - center_pref_w)
        } else {
            right_start - CAPSULE_MIN_GAP
        };
        let title_overhead = space::XS
            + if self.app_mark.is_some() {
                APP_MARK_SIZE + space::XS
            } else {
                0.0
            }
            + if has_left_controls {
                space::XS + stroke::DEFAULT + space::XS + left_controls_w
            } else {
                0.0
            };
        let avail_title_w = (target_cx - 2.0 * CAPSULE_MIN_GAP) - (x0 + title_overhead);
        let rendered_title = self.title.as_ref().and_then(|title| {
            if avail_title_w < TITLE_MIN_W {
                return None;
            }
            let display = if self.title_dirty {
                format!("{title} •")
            } else {
                title.clone()
            };
            let style = TextStyle {
                family: font::SANS.into(),
                size: type_size::SM,
                weight: Weight::Medium,
                color: t.text_primary(),
            };
            let truncated = truncate_to_width(&display, &style, avail_title_w.min(TITLE_MAX_W));
            if truncated.is_empty() {
                return None;
            }
            let m = Node::measure_text(&truncated, &style);
            Some((truncated, m, style))
        });

        let mut lx = x0 + space::XS;
        let mut drew_identity = false;

        if let Some(mark) = self.app_mark {
            let mark_y = y0 + (h - APP_MARK_SIZE) * 0.5;
            mark.render_at(ctx, lx, mark_y);
            lx += APP_MARK_SIZE;
            drew_identity = true;
        }

        if let Some((truncated, m, style)) = rendered_title {
            if drew_identity {
                lx += space::XS;
            }
            ctx.add(Node::Text {
                rect: Rect::new(lx, y0 + (h - m.h) * 0.5, m.w, m.h),
                content: truncated,
                style,
            });
            lx += m.w.ceil();
            drew_identity = true;
        }

        if drew_identity && has_left_controls {
            lx += space::XS;
            Divider::vertical(16.0)
                .at(lx, y0 + (h - 16.0) * 0.5)
                .render(ctx);
            lx += stroke::DEFAULT + space::XS;
        }

        if !self.quick_access.is_empty() {
            lx = self.quick_access.render_at(ctx, lx, btn_y);
            if left_slot_w > 0.0 {
                lx += HEADER_BTN_GAP;
            }
        }

        if let Some((sw, draw_left)) = &self.left_slot {
            if *sw > 0.0 {
                let slot_h = 28.0_f32.min((h - 6.0).max(HEADER_BTN_SIZE));
                let slot_y = y0 + (h - slot_h) * 0.5;
                draw_left(ctx, Rect::new(lx, slot_y, *sw, slot_h));
                lx += *sw;
            }
        }
        let left_end = lx;

        // ── Center slot (CapsuleTabs OR Custom widget closure) ──
        match &self.center {
            HeaderCenter::None => {}
            HeaderCenter::Capsule {
                active,
                tabs,
                on_change,
            } => {
                let mut cap = CapsuleTabs::new(active.clone(), tabs.clone());
                if let Some(cb) = on_change {
                    let cb = cb.clone();
                    cap = cap.on_change(move |i| cb(i));
                }
                cap.render_centered(ctx, x0, y0, w, h, left_end, right_start);
            }
            HeaderCenter::Custom {
                preferred_w,
                min_w,
                draw,
            } => {
                let avail_between = (right_start - left_end - 2.0 * CAPSULE_MIN_GAP).max(0.0);
                let cw = preferred_w.min(avail_between);
                if cw >= *min_w && cw >= 16.0 {
                    let min_cx = left_end + CAPSULE_MIN_GAP;
                    let max_cx = (right_start - CAPSULE_MIN_GAP - cw).max(min_cx);
                    let cx = (x0 + (w - cw) * 0.5).clamp(min_cx, max_cx);
                    let slot_h = 28.0_f32.min((h - 6.0).max(HEADER_BTN_SIZE));
                    let slot_y = y0 + (h - slot_h) * 0.5;
                    draw(ctx, Rect::new(cx, slot_y, cw, slot_h));
                }
            }
        }
    }
}

fn fit_capsule_pad_x(natural_w: f32, avail_w: f32, tab_count: usize) -> f32 {
    if natural_w <= avail_w || tab_count == 0 {
        CAPSULE_TAB_PAD_X
    } else {
        let extra = natural_w - avail_w;
        let per_side = extra / (2.0 * tab_count as f32);
        (CAPSULE_TAB_PAD_X - per_side).clamp(CAPSULE_TAB_MIN_PAD_X, CAPSULE_TAB_PAD_X)
    }
}

fn measure_capsule_tab_content(item: &CapsuleTab) -> f32 {
    let st = TextStyle {
        family: font::SANS.into(),
        size: type_size::SM,
        weight: Weight::Medium,
        color: Color::TRANSPARENT,
    };
    let ic_st = TextStyle {
        family: font::ICONS.into(),
        size: 14.0,
        weight: Weight::Regular,
        color: Color::TRANSPARENT,
    };
    let lw = Node::measure_text(&item.label, &st).w;
    let iw = item
        .icon
        .map_or(0.0, |ch| Node::measure_text(&ch.to_string(), &ic_st).w + space::XXS);
    iw + lw
}

fn measure_capsule_width(content_ws: &[f32], pad_x: f32) -> f32 {
    if content_ws.is_empty() {
        return 0.0;
    }
    let pills_w: f32 = content_ws.iter().map(|&cw| (cw + 2.0 * pad_x).ceil()).sum();
    let gaps_w = CAPSULE_TAB_GAP * content_ws.len().saturating_sub(1) as f32;
    (2.0 * CAPSULE_PAD + pills_w + gaps_w).ceil()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn capture_raw_app_mark(
        icon_font: Option<u32>,
        theme: Semantic,
        x: f32,
        y: f32,
        scale: f32,
        icon: char,
    ) -> (
        Vec<fresco_protocol::RectParams>,
        Vec<fresco_protocol::TextRunInstallPayload>,
    ) {
        let (client_sock, server_sock) = UnixStream::pair().expect("UnixStream::pair");
        let mut conn = fresco_client::Connection::wrap(client_sock).expect("wrap client");
        let mut server = aqueduct::Connection::wrap(server_sock).expect("wrap server");

        let mut fb = conn.frame().expect("frame begin");
        draw_raw_app_mark(&mut fb, icon_font, theme, x, y, scale, icon).expect("draw_raw_app_mark");
        fb.finish().expect("frame finish");
        drop(conn);

        let mut rects = Vec::new();
        let mut texts = Vec::new();
        while let Ok(msg) = server.recv_message() {
            match msg.op {
                fresco_protocol::control::OP_SCENE_NODE_SET => {
                    let set: fresco_protocol::SceneNodeSetPayload =
                        fresco_protocol::decode(&msg.payload).expect("decode SceneNodeSetPayload");
                    assert_eq!(set.op_id, fresco_protocol::scene_ops::ATRIUM_CORE_RECT);
                    let rp: fresco_protocol::RectParams =
                        fresco_protocol::decode(&set.params).expect("decode RectParams");
                    rects.push(rp);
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

    fn assert_rgba(actual: [f32; 4], expected: Color) {
        assert!((actual[0] - expected.r).abs() < 1e-4, "r mismatch");
        assert!((actual[1] - expected.g).abs() < 1e-4, "g mismatch");
        assert!((actual[2] - expected.b).abs() < 1e-4, "b mismatch");
        assert!((actual[3] - expected.a).abs() < 1e-4, "a mismatch");
    }

    #[test]
    fn draw_raw_app_mark_emits_valid_nodes_in_light_and_dark_themes() {
        for theme in [Semantic::LIGHT, Semantic::DARK] {
            // With valid icon font at 1x scale: 3 rects + 1 centered 14 pt glyph
            let (rects, texts) =
                capture_raw_app_mark(Some(7), theme, 20.0, 16.0, 1.0, phosphor::CERTIFICATE);
            assert_eq!(rects.len(), 3);
            assert_eq!(texts.len(), 1);

            // Outer 22x22 border rect (radius = 5.0)
            assert_eq!((rects[0].x, rects[0].y, rects[0].w, rects[0].h), (20.0, 16.0, 22.0, 22.0));
            assert_eq!(rects[0].radius, 5.0);
            assert_rgba([rects[0].r, rects[0].g, rects[0].b, rects[0].a], theme.brand_border());

            // Inner 20x20 fill rect (radius = 4.0)
            assert_eq!((rects[1].x, rects[1].y, rects[1].w, rects[1].h), (21.0, 17.0, 20.0, 20.0));
            assert_eq!(rects[1].radius, 4.0);
            assert_rgba([rects[1].r, rects[1].g, rects[1].b, rects[1].a], theme.brand_bg());

            // Left 2x14 vertical architectural bar (radius = 1.0)
            assert_eq!((rects[2].x, rects[2].y, rects[2].w, rects[2].h), (21.0, 20.0, 2.0, 14.0));
            assert_eq!(rects[2].radius, 1.0);
            assert_rgba([rects[2].r, rects[2].g, rects[2].b, rects[2].a], theme.brand_fg());

            // Centered 14 pt Phosphor glyph in brand_fg
            assert_eq!(texts[0].font_id, 7);
            assert_eq!(texts[0].size_px, 14.0);
            assert_eq!((texts[0].x, texts[0].y), (25.0, 20.0));
            assert_eq!(texts[0].text, phosphor::CERTIFICATE.to_string());
            assert_rgba([texts[0].r, texts[0].g, texts[0].b, texts[0].a], theme.brand_fg());

            // Without icon font (None) and sentinel Some(0): 3 rects, 0 text runs, never panics
            for missing_font in [None, Some(0)] {
                let (rects, texts) =
                    capture_raw_app_mark(missing_font, theme, 10.0, 12.0, 1.0, phosphor::SQUARE);
                assert_eq!(rects.len(), 3);
                assert!(texts.is_empty());
            }
        }

        // HiDPI 2x scaling check
        let (rects, texts) =
            capture_raw_app_mark(Some(3), Semantic::DARK, 10.0, 8.0, 2.0, phosphor::PACKAGE);
        assert_eq!(rects.len(), 3);
        assert_eq!(texts.len(), 1);
        assert_eq!((rects[0].x, rects[0].y, rects[0].w, rects[0].h, rects[0].radius), (20.0, 16.0, 44.0, 44.0, 10.0));
        assert_eq!((rects[1].x, rects[1].y, rects[1].w, rects[1].h, rects[1].radius), (22.0, 18.0, 40.0, 40.0, 8.0));
        assert_eq!((rects[2].x, rects[2].y, rects[2].w, rects[2].h, rects[2].radius), (22.0, 24.0, 4.0, 28.0, 2.0));
        assert_eq!((texts[0].size_px, texts[0].x, texts[0].y), (28.0, 30.0, 24.0));
    }
}
