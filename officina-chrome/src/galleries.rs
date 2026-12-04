//! Visual galleries & dimension pickers (`docs/spec/officina-ui.md` §5.1):
//!
//! - [`GridSizePicker`] & [`GridSizePopover`]: interactive `R × C` (default
//!   `8 × 8`) hover table-dimension picker drawn with direct `Node::Rect`s
//!   (1 op/cell, never `Button`s!), live `"4 × 3 Table"` readout, and keyboard
//!   arrow + Enter support.
//! - [`ThemePaletteCard`]: compact `28 px`-tall horizontal swatch chip
//!   `[●●●● Name]` AND larger gallery card variant showing 4–5 mini color
//!   swatches + `11 pt` (`type_size::XS`) name + `2 px accent_mark` selection
//!   ring.

use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use pergola::event::{Event, Key, KeyEventKind};
use pergola::geom::{Rect, Size};
use pergola::node::{Node, NodeId, TextStyle};
use pergola::popup::{Align as PopupAlign, Side as PopupSide};
use pergola::reactive::Mutable;
use pergola::theme::{font, radius, space, stroke, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{MenuState, PanelButton, PANEL_PADDING};
use pergola::Color;

/// Default cell square size in [`GridSizePicker`].
pub const GRID_CELL_SIZE: f32 = 16.0;
/// Default gap between cells in [`GridSizePicker`].
pub const GRID_CELL_GAP: f32 = 2.0;
/// Compact horizontal [`ThemePaletteCard`] chip height (`28 px`).
pub const THEME_CHIP_H: f32 = 28.0;

/// Persistent keyboard/hover state for [`GridSizePicker`].
#[derive(Clone)]
pub struct GridSizeState {
    /// Active `(row_idx, col_idx)` (0-based) for keyboard navigation.
    pub cursor: Mutable<(usize, usize)>,
}

impl GridSizeState {
    pub fn new() -> Self {
        Self {
            cursor: Mutable::new((0, 0)),
        }
    }

    pub fn with_dirty(dirty: Arc<AtomicBool>) -> Self {
        Self {
            cursor: Mutable::with_dirty((0, 0), dirty),
        }
    }
}

impl Default for GridSizeState {
    fn default() -> Self {
        Self::new()
    }
}

/// Interactive `R × C` hover table-dimension picker drawn with direct
/// `Node::Rect` cells (1 op/cell, never `Button` widgets), live `"C × R Table"`
/// readout, and keyboard arrow + Enter/Space selection.
pub struct GridSizePicker {
    pub rows: usize,
    pub cols: usize,
    pub cell_size: f32,
    pub gap: f32,
    pub x: f32,
    pub y: f32,
    pub state: GridSizeState,
    on_pick: Rc<dyn Fn(usize, usize)>,
}

impl GridSizePicker {
    /// Creates an `8 × 8` table-dimension picker. `on_pick(cols, rows)` receives
    /// 1-based `(columns, rows)` matching the live `"4 × 3 Table"` readout.
    pub fn new(state: GridSizeState, on_pick: impl Fn(usize, usize) + 'static) -> Self {
        Self {
            rows: 8,
            cols: 8,
            cell_size: GRID_CELL_SIZE,
            gap: GRID_CELL_GAP,
            x: 0.0,
            y: 0.0,
            state,
            on_pick: Rc::new(on_pick),
        }
    }

    pub fn dimensions(mut self, cols: usize, rows: usize) -> Self {
        self.cols = cols.clamp(1, 16);
        self.rows = rows.clamp(1, 16);
        self
    }

    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.x = x;
        self.y = y;
        self
    }

    pub fn cell_size(mut self, sz: f32) -> Self {
        self.cell_size = sz.clamp(12.0, 24.0);
        self
    }

    pub fn gap(mut self, gap: f32) -> Self {
        self.gap = gap.clamp(1.0, 4.0);
        self
    }

    pub fn natural_size(&self) -> Size {
        let grid_w =
            self.cols as f32 * self.cell_size + (self.cols.saturating_sub(1)) as f32 * self.gap;
        let grid_h =
            self.rows as f32 * self.cell_size + (self.rows.saturating_sub(1)) as f32 * self.gap;
        // 2 px outer frame on each side + 8 px gap + 18 px readout row
        Size::new(grid_w + 4.0, grid_h + 4.0 + space::XS + 18.0)
    }
}

impl View for GridSizePicker {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let rows = self.rows.clamp(1, 16);
        let cols = self.cols.clamp(1, 16);
        let total = self.natural_size();
        let grid_w = cols as f32 * self.cell_size + (cols.saturating_sub(1)) as f32 * self.gap;
        let grid_h = rows as f32 * self.cell_size + (rows.saturating_sub(1)) as f32 * self.gap;

        let container = ctx.add(Node::Rect {
            rect: Rect::new(self.x, self.y, total.w, total.h),
            fill: Color::TRANSPARENT,
            radius: 0.0,
        });

        let focus_visible = ctx.is_focus_visible(container);
        // Single grid backdrop rect provides crisp 1–2 px dividers between all
        // cells without needing per-cell border nodes (strictly 1 op/cell!).
        let grid_bg = ctx.tree.insert(
            Some(container),
            Node::Rect {
                rect: Rect::new(self.x, self.y, grid_w + 4.0, grid_h + 4.0),
                fill: if focus_visible { t.focus_ring() } else { t.border_default() },
                radius: radius::XS,
            },
        );

        let mut cells: Vec<(NodeId, usize, usize)> = Vec::with_capacity(rows * cols);
        let mut hovered_rc: Option<(usize, usize)> = None;

        for r in 0..rows {
            for c in 0..cols {
                let cx = self.x + 2.0 + c as f32 * (self.cell_size + self.gap);
                let cy = self.y + 2.0 + r as f32 * (self.cell_size + self.gap);
                let cell_id = ctx.tree.insert(
                    Some(grid_bg),
                    Node::Rect {
                        rect: Rect::new(cx, cy, self.cell_size, self.cell_size),
                        fill: t.bg_canvas(),
                        radius: 2.0,
                    },
                );
                if ctx.is_hovered(cell_id) {
                    hovered_rc = Some((r, c));
                }
                let pick = self.on_pick.clone();
                let cursor = self.state.cursor.clone();
                ctx.on_click(cell_id, move || {
                    cursor.set((r, c));
                    pick(c + 1, r + 1);
                });
                cells.push((cell_id, r, c));
            }
        }

        let (cur_r, cur_c) = self.state.cursor.get();
        let (active_r, active_c) = hovered_rc.unwrap_or((
            cur_r.min(rows - 1),
            cur_c.min(cols - 1),
        ));

        for (cell_id, r, c) in cells {
            let selected = r <= active_r && c <= active_c;
            let fill_col = if selected {
                if r == active_r && c == active_c {
                    t.accent_mark()
                } else {
                    t.accent_bg()
                }
            } else {
                t.bg_canvas()
            };
            if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(cell_id) {
                *fill = fill_col;
            }
        }

        // Live "C × R Table" readout below grid (13 pt SM, pinned atlas size)
        let readout = format!("{} × {} Table", active_c + 1, active_r + 1);
        let st = TextStyle {
            family: font::SANS.into(),
            size: type_size::SM,
            weight: Weight::Medium,
            color: t.text_primary(),
        };
        let rm = Node::measure_text(&readout, &st);
        let ry = self.y + grid_h + 4.0 + space::XS + (18.0 - rm.h) / 2.0;
        let rx = self.x + ((total.w - rm.w) / 2.0).max(0.0);
        ctx.tree.insert(
            Some(container),
            Node::Text {
                rect: Rect::new(rx, ry, rm.w, rm.h),
                content: readout,
                style: st,
            },
        );

        // Keyboard arrow navigation + Enter/Space confirmation
        ctx.focusable(container);
        let cursor = self.state.cursor.clone();
        let pick = self.on_pick.clone();
        ctx.on_key(container, move |ev| {
            let Event::Key {
                kind, key, chars, ..
            } = ev
            else {
                return;
            };
            if !kind.pressed() {
                return;
            }
            let (r, c) = cursor.get();
            let r = r.min(rows - 1);
            let c = c.min(cols - 1);
            match key {
                Key::Right => cursor.set((r, (c + 1).min(cols - 1))),
                Key::Left => cursor.set((r, c.saturating_sub(1))),
                Key::Down => cursor.set(((r + 1).min(rows - 1), c)),
                Key::Up => cursor.set((r.saturating_sub(1), c)),
                Key::Enter if *kind == KeyEventKind::Down => pick(c + 1, r + 1),
                Key::Char if *kind == KeyEventKind::Down && chars == " " => pick(c + 1, r + 1),
                _ => {}
            }
        });
    }
}

/// Convenience [`PanelButton`] hosting a [`GridSizePicker`] popover for Ribbon
/// `Insert Table` triggers.
pub struct GridSizePopover {
    pub label: String,
    pub open: Mutable<MenuState>,
    pub grid_state: GridSizeState,
    pub cols: usize,
    pub rows: usize,
    pub rect: Rect,
    pub icon: Option<(char, f32)>,
    pub tooltip: Option<String>,
    pub side: PopupSide,
    pub align: PopupAlign,
    on_pick: Rc<dyn Fn(usize, usize)>,
}

impl GridSizePopover {
    pub fn new(
        label: impl Into<String>,
        open: Mutable<MenuState>,
        grid_state: GridSizeState,
        on_pick: impl Fn(usize, usize) + 'static,
    ) -> Self {
        Self {
            label: label.into(),
            open,
            grid_state,
            cols: 8,
            rows: 8,
            rect: Rect::new(0.0, 0.0, 0.0, 28.0),
            icon: None,
            tooltip: None,
            side: PopupSide::Below,
            align: PopupAlign::Start,
            on_pick: Rc::new(on_pick),
        }
    }

    pub fn dimensions(mut self, cols: usize, rows: usize) -> Self {
        self.cols = cols.clamp(1, 16);
        self.rows = rows.clamp(1, 16);
        self
    }

    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.rect.origin.x = x;
        self.rect.origin.y = y;
        self
    }

    pub fn icon(mut self, glyph: char, sz: f32) -> Self {
        self.icon = Some((glyph, sz));
        self
    }

    pub fn tooltip(mut self, tip: impl Into<String>) -> Self {
        self.tooltip = Some(tip.into());
        self
    }

    pub fn side(mut self, side: PopupSide) -> Self {
        self.side = side;
        self
    }

    pub fn align(mut self, align: PopupAlign) -> Self {
        self.align = align;
        self
    }
}

impl View for GridSizePopover {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let probe = GridSizePicker::new(self.grid_state.clone(), |_, _| {})
            .dimensions(self.cols, self.rows)
            .natural_size();
        let panel_sz = Size::new(
            probe.w + 2.0 * PANEL_PADDING,
            probe.h + 2.0 * PANEL_PADDING,
        );
        let cols = self.cols;
        let rows = self.rows;
        let gs = self.grid_state.clone();
        let open = self.open.clone();
        let on_pick = self.on_pick.clone();
        let mut pb = PanelButton::new(
            self.label.clone(),
            self.open.clone(),
            panel_sz,
            move |ctx, inner| {
                let o = open.clone();
                let cb = on_pick.clone();
                GridSizePicker::new(gs.clone(), move |c, r| {
                    o.set(MenuState::default());
                    cb(c, r);
                })
                .dimensions(cols, rows)
                .at(inner.x(), inner.y())
                .render(ctx);
            },
        )
        .at(self.rect.x(), self.rect.y())
        .side(self.side)
        .align(self.align);

        if let Some((ic, sz)) = self.icon {
            pb = pb.icon(ic, sz, None);
        }
        if self.rect.h() > 0.0 {
            pb = pb.height(self.rect.h());
        }
        if let Some(tip) = &self.tooltip {
            pb = pb.tooltip(tip.clone());
        }
        pb.render(ctx);
    }
}

// ── ThemePaletteCard ────────────────────────────────────────────────────────

/// Document color-theme swatch specification rendered by [`ThemePaletteCard`].
/// Note: document theme swatch colors represent user document ink/fills
/// (permitted per `docs/spec/officina-ui.md` §2.1).
#[derive(Debug, Clone, PartialEq)]
pub struct ThemePaletteSpec {
    pub name: String,
    pub background: Color,
    pub swatches: Vec<Color>,
}

impl ThemePaletteSpec {
    pub fn new(name: impl Into<String>, background: Color, swatches: Vec<Color>) -> Self {
        Self {
            name: name.into(),
            background,
            swatches,
        }
    }
}

/// Curated 6-theme Officina document palette presets (`docs/spec/officina-ui.md` §6.1).
pub fn officina_theme_presets() -> Vec<ThemePaletteSpec> {
    let h = Color::from_hex;
    vec![
        ThemePaletteSpec::new(
            "Atrium Classic",
            h("#FAFBFC"),
            vec![h("#9E6628"), h("#0A808C"), h("#2B5B84"), h("#2E8B57")],
        ),
        ThemePaletteSpec::new(
            "Nordic Slate",
            h("#F4F6F8"),
            vec![h("#3B5978"), h("#5A7D9A"), h("#8AA6BF"), h("#2C3E50")],
        ),
        ThemePaletteSpec::new(
            "Terracotta",
            h("#FBF7F2"),
            vec![h("#B85038"), h("#D9822B"), h("#7B4F1E"), h("#3F6B5C")],
        ),
        ThemePaletteSpec::new(
            "Blueprint",
            h("#102A43"),
            vec![h("#4895EF"), h("#90E0EF"), h("#F8F9FA"), h("#F4A261")],
        ),
        ThemePaletteSpec::new(
            "Forest Edit.",
            h("#F5F8F5"),
            vec![h("#226B43"), h("#4F8A5B"), h("#8A5E14"), h("#1F3A2E")],
        ),
        ThemePaletteSpec::new(
            "High-Contrast",
            h("#FFFFFF"),
            vec![h("#111418"), h("#495057"), h("#9E6628"), h("#0A808C")],
        ),
    ]
}

/// Layout variant of [`ThemePaletteCard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeCardVariant {
    /// Compact `28 px`-tall horizontal swatch chip `[●●●● Name]` for Ribbon `Design` strip.
    Chip,
    /// Larger gallery card with theme background preview, 4–5 mini swatches, and `11 pt` (`XS`) name.
    Card,
}

/// Visual theme swatch card/chip with 4–5 mini color swatches, `11 pt`
/// (`type_size::XS`) name, and `2 px accent_mark` active selection ring.
pub struct ThemePaletteCard {
    pub spec: ThemePaletteSpec,
    pub variant: ThemeCardVariant,
    pub selected: bool,
    pub rect: Rect,
    pub tooltip: Option<String>,
    on_click: Option<Rc<dyn Fn()>>,
}

impl ThemePaletteCard {
    /// Compact `28 px`-tall horizontal swatch chip `[●●●● Name]`.
    pub fn chip(spec: ThemePaletteSpec) -> Self {
        let mut s = Self {
            spec,
            variant: ThemeCardVariant::Chip,
            selected: false,
            rect: Rect::new(0.0, 0.0, 0.0, THEME_CHIP_H),
            tooltip: None,
            on_click: None,
        };
        s.rect.size.w = s.natural_width();
        s
    }

    /// Larger gallery card (`112 × 64` default) showing theme surface, 4–5
    /// swatches, and `11 pt` (`type_size::XS`) name.
    pub fn card(spec: ThemePaletteSpec) -> Self {
        Self {
            spec,
            variant: ThemeCardVariant::Card,
            selected: false,
            rect: Rect::new(0.0, 0.0, 112.0, 64.0),
            tooltip: None,
            on_click: None,
        }
    }

    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.rect.origin.x = x;
        self.rect.origin.y = y;
        self
    }

    pub fn width(mut self, w: f32) -> Self {
        self.rect.size.w = w.max(48.0);
        self
    }

    pub fn height(mut self, h: f32) -> Self {
        self.rect.size.h = h.max(24.0);
        self
    }

    pub fn selected(mut self, on: bool) -> Self {
        self.selected = on;
        self
    }

    pub fn tooltip(mut self, tip: impl Into<String>) -> Self {
        self.tooltip = Some(tip.into());
        self
    }

    pub fn on_click(mut self, f: impl Fn() + 'static) -> Self {
        self.on_click = Some(Rc::new(f));
        self
    }

    pub fn natural_width(&self) -> f32 {
        if self.rect.w() > 0.0 {
            return self.rect.w();
        }
        match self.variant {
            ThemeCardVariant::Chip => {
                let count = self.spec.swatches.len().clamp(1, 5);
                let dots_w = count as f32 * 8.0 + (count - 1) as f32 * 2.0;
                let st = TextStyle {
                    family: font::SANS.into(),
                    size: type_size::XS,
                    weight: Weight::Medium,
                    color: Color::TRANSPARENT,
                };
                let lw = Node::measure_text(&self.spec.name, &st).w;
                (8.0 + dots_w + 6.0 + lw + 8.0).ceil().max(84.0)
            }
            ThemeCardVariant::Card => 112.0,
        }
    }
}

impl View for ThemePaletteCard {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let w = self.natural_width();
        let h = self.rect.h();
        let r = Rect::new(self.rect.x(), self.rect.y(), w, h);

        let border_w = if self.selected { 2.0 } else { stroke::DEFAULT };
        let outer = ctx.add(Node::Rect {
            rect: r,
            fill: t.border_default(),
            radius: radius::SM,
        });
        let hovered = ctx.is_hovered(outer);
        let pressed = ctx.is_pressed(outer);
        let border_col = if self.selected {
            t.accent_mark()
        } else if hovered {
            t.border_strong()
        } else {
            t.border_default()
        };
        if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(outer) {
            *fill = border_col;
        }

        let inner = Rect::new(
            r.x() + border_w,
            r.y() + border_w,
            (r.w() - 2.0 * border_w).max(1.0),
            (r.h() - 2.0 * border_w).max(1.0),
        );
        let base_bg = if self.selected {
            t.accent_bg()
        } else {
            t.bg_elevated()
        };
        let bg = if pressed {
            t.state_pressed().over(base_bg)
        } else if hovered {
            t.state_hover().over(base_bg)
        } else {
            base_bg
        };
        ctx.tree.insert(
            Some(outer),
            Node::Rect {
                rect: inner,
                fill: bg,
                radius: (radius::SM - border_w).max(0.0),
            },
        );

        let shown_swatches: &[Color] = &self.spec.swatches[..self.spec.swatches.len().min(5)];

        match self.variant {
            ThemeCardVariant::Chip => {
                // [●●●● Name] centered vertically in 28 px
                let dot = 8.0;
                let dot_gap = 2.0;
                let mut cx = inner.x() + 6.0;
                let dy = inner.y() + (inner.h() - dot) / 2.0;
                for &col in shown_swatches {
                    ctx.tree.insert(
                        Some(outer),
                        Node::Rect {
                            rect: Rect::new(cx, dy, dot, dot),
                            fill: col,
                            radius: radius::PILL,
                        },
                    );
                    cx += dot + dot_gap;
                }
                cx += 4.0;
                let st = TextStyle {
                    family: font::SANS.into(),
                    size: type_size::XS,
                    weight: if self.selected {
                        Weight::Semibold
                    } else {
                        Weight::Medium
                    },
                    color: if self.selected {
                        t.accent_fg()
                    } else {
                        t.text_primary()
                    },
                };
                let lm = Node::measure_text(&self.spec.name, &st);
                let max_lw = (inner.x() + inner.w() - 6.0 - cx).max(1.0);
                ctx.tree.insert(
                    Some(outer),
                    Node::Text {
                        rect: Rect::new(
                            cx,
                            inner.y() + (inner.h() - lm.h) / 2.0,
                            lm.w.min(max_lw),
                            lm.h,
                        ),
                        content: self.spec.name.clone(),
                        style: st,
                    },
                );
            }
            ThemeCardVariant::Card => {
                // Top theme preview surface with 4–5 mini swatch bars + bottom 11 pt XS name
                let pad = 6.0;
                let label_h = 16.0;
                let preview_h = (inner.h() - pad * 2.0 - label_h - 4.0).max(18.0);
                let preview_r = Rect::new(
                    inner.x() + pad,
                    inner.y() + pad,
                    (inner.w() - 2.0 * pad).max(12.0),
                    preview_h,
                );
                ctx.tree.insert(
                    Some(outer),
                    Node::Rect {
                        rect: preview_r,
                        fill: self.spec.background,
                        radius: radius::XS,
                    },
                );
                let n = shown_swatches.len().max(1);
                let sw_gap = 3.0;
                let sw_pad = 4.0;
                let sw_w = ((preview_r.w() - 2.0 * sw_pad - (n - 1) as f32 * sw_gap) / n as f32)
                    .max(6.0);
                let sw_h = (preview_r.h() - 2.0 * sw_pad).clamp(8.0, 18.0);
                let sw_y = preview_r.y() + (preview_r.h() - sw_h) / 2.0;
                for (i, &col) in shown_swatches.iter().enumerate() {
                    let sx = preview_r.x() + sw_pad + i as f32 * (sw_w + sw_gap);
                    ctx.tree.insert(
                        Some(outer),
                        Node::Rect {
                            rect: Rect::new(sx, sw_y, sw_w, sw_h),
                            fill: col,
                            radius: 2.0,
                        },
                    );
                }

                // 11 pt (type_size::XS) theme name below preview
                let st = TextStyle {
                    family: font::SANS.into(),
                    size: type_size::XS,
                    weight: if self.selected {
                        Weight::Semibold
                    } else {
                        Weight::Medium
                    },
                    color: if self.selected {
                        t.accent_fg()
                    } else {
                        t.text_primary()
                    },
                };
                let lm = Node::measure_text(&self.spec.name, &st);
                let ly = preview_r.y() + preview_r.h() + 4.0 + (label_h - lm.h) / 2.0;
                let lx = inner.x() + ((inner.w() - lm.w) / 2.0).max(pad);
                ctx.tree.insert(
                    Some(outer),
                    Node::Text {
                        rect: Rect::new(lx, ly, lm.w.min((inner.w() - 2.0 * pad).max(1.0)), lm.h),
                        content: self.spec.name.clone(),
                        style: st,
                    },
                );
            }
        }

        if let Some(cb) = &self.on_click {
            let cb = cb.clone();
            ctx.on_click(outer, move || cb());
            ctx.focusable(outer);
        }
        let tip = self
            .tooltip
            .clone()
            .unwrap_or_else(|| format!("Theme: {}", self.spec.name));
        ctx.tooltip(outer, tip);
    }
}
