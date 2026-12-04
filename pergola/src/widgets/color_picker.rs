//! `ColorWell` and `ColorSwatchGrid` (docs/spec/officina-ui.md §4.3.2).
//!
//! `ColorSwatchGrid` renders swatch cells using direct `Node::Rect` primitives
//! (1 op per swatch + selection/hover frame — never `Button` widgets), keeping
//! an 8×6 palette around ~55–65 ops inside its own popup window (0 ops when
//! closed). Supports `"None"` swatches with a `Semantic::danger_fg()` diagonal
//! slash, keyboard arrow navigation, hover hex readout (`MONO 13 pt`), and an
//! optional `#RRGGBB` `TextField`.

use std::rc::Rc;

use crate::event::{Event, Key, KeyEventKind};
use crate::geom::{Rect, Size};
use crate::node::{Node, NodeId, TextStyle};
use crate::reactive::Mutable;
use crate::text_edit::TextEdit;
use crate::theme::{font, radius, size, space, stroke, type_size, Weight};
use crate::view::{Ctx, View, Widget};
use crate::widgets::popup::{open_panel_anchored, MenuState, PANEL_PADDING};
use crate::widgets::split_button::SplitButton;
use crate::widgets::text_field::TextField;
use crate::Color;

/// Default swatch tile size in logical points.
pub const SWATCH_SIZE: f32 = 18.0;
/// Default gap between swatch tiles.
pub const SWATCH_GAP: f32 = 4.0;
/// Default chip trigger side length (`22×22`).
pub const CHIP_SIZE: f32 = 22.0;

/// One color choice in a [`ColorSwatchGrid`]. `color: None` represents
/// "None / Automatic" and renders a diagonal `Semantic::danger_fg()` slash.
#[derive(Debug, Clone, PartialEq)]
pub struct ColorSwatch {
    pub color: Option<Color>,
    pub name: String,
}

impl ColorSwatch {
    pub fn color(color: Color, name: impl Into<String>) -> Self {
        Self { color: Some(color), name: name.into() }
    }

    pub fn rgb(r: u8, g: u8, b: u8, name: impl Into<String>) -> Self {
        Self {
            color: Some(Color::rgba(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0)),
            name: name.into(),
        }
    }

    pub fn none(name: impl Into<String>) -> Self {
        Self { color: None, name: name.into() }
    }
}

fn colors_close(a: Option<Color>, b: Option<Color>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            (x.r - y.r).abs() < 0.01
                && (x.g - y.g).abs() < 0.01
                && (x.b - y.b).abs() < 0.01
                && (x.a - y.a).abs() < 0.01
        }
        _ => false,
    }
}

/// Format an `Option<Color>` as `"#RRGGBB"` or `"None"`.
pub fn format_hex(color: Option<Color>) -> String {
    match color {
        Some(c) => {
            let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
            format!("#{:02X}{:02X}{:02X}", to_u8(c.r), to_u8(c.g), to_u8(c.b))
        }
        None => "None".into(),
    }
}

/// Parse a `#RRGGBB` or `RRGGBB` string into a [`Color`].
pub fn parse_hex(s: &str) -> Option<Color> {
    let hex = s.trim().strip_prefix('#').unwrap_or(s.trim());
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some(Color::rgba(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0))
}

fn draw_none_swatch(ctx: &mut Ctx, parent: Option<NodeId>, rect: Rect) {
    let t = ctx.theme;
    ctx.tree.insert(parent, Node::Rect { rect, fill: t.bg_elevated(), radius: radius::XS - 1.0 });
    ctx.tree.insert(parent, Node::Path {
        p0: (rect.x() + 2.0, rect.y() + rect.h() - 2.0),
        p1: (rect.x() + rect.w() - 2.0, rect.y() + 2.0),
        width: 1.5,
        color: t.danger_fg(),
    });
}

/// Lightweight direct-`Node::Rect` swatch grid (1 op/swatch, never `Button`s).
pub struct ColorSwatchGrid {
    pub swatches: Vec<ColorSwatch>,
    pub cols: usize,
    pub swatch_size: f32,
    pub gap: f32,
    pub selected: Option<Color>,
    pub x: f32,
    pub y: f32,
    pub show_hex_preview: bool,
    pub hex_input: Option<Mutable<TextEdit>>,
    cursor: Mutable<usize>,
    on_cursor: Option<Rc<dyn Fn(usize)>>,
    on_pick: Rc<dyn Fn(Option<Color>)>,
}

impl ColorSwatchGrid {
    pub fn new(
        swatches: Vec<ColorSwatch>,
        cols: usize,
        selected: Option<Color>,
        on_pick: impl Fn(Option<Color>) + 'static,
    ) -> Self {
        let init_cursor = swatches
            .iter()
            .position(|s| colors_close(s.color, selected))
            .unwrap_or(0);
        Self {
            swatches,
            cols: cols.max(1),
            swatch_size: SWATCH_SIZE,
            gap: SWATCH_GAP,
            selected,
            x: 0.0,
            y: 0.0,
            show_hex_preview: true,
            hex_input: None,
            cursor: Mutable::new(init_cursor),
            on_cursor: None,
            on_pick: Rc::new(on_pick),
        }
    }

    /// Standard 8×6 document-ink palette (48 swatches: None + neutrals + 5
    /// tinted ramps for document content fills/strokes).
    pub fn default_palette() -> Vec<ColorSwatch> {
        let hex = |h: &str, name: &str| ColorSwatch::color(Color::from_hex(h), name);
        vec![
            ColorSwatch::none("None"),
            hex("#FFFFFF", "White"),
            hex("#F2F4F6", "Gray 100"),
            hex("#CFD5DA", "Gray 300"),
            hex("#7C858E", "Gray 500"),
            hex("#3F484F", "Gray 700"),
            hex("#181C20", "Gray 900"),
            hex("#000000", "Black"),
            // Row 2: deep saturated
            hex("#962E2E", "Crimson"),
            hex("#9E6628", "Amber"),
            hex("#8A5E14", "Ochre"),
            hex("#226B43", "Forest"),
            hex("#0A808C", "Teal"),
            hex("#2B5B84", "Cobalt"),
            hex("#4C438A", "Indigo"),
            hex("#7A3E65", "Plum"),
            // Row 3: mid tones
            hex("#D64545", "Red"),
            hex("#D9822B", "Orange"),
            hex("#D4A72C", "Gold"),
            hex("#2E8B57", "Green"),
            hex("#1C9AA8", "Cyan"),
            hex("#4A7BAB", "Blue"),
            hex("#6B5CA5", "Violet"),
            hex("#A65486", "Magenta"),
            // Row 4: soft tones
            hex("#E58A84", "Coral"),
            hex("#E8BE8C", "Sand"),
            hex("#E8CF74", "Wheat"),
            hex("#5DBE88", "Mint"),
            hex("#68C2CC", "Aqua"),
            hex("#86AEDA", "Sky"),
            hex("#9B8FD1", "Lavender"),
            hex("#CC8EB5", "Rose"),
            // Row 5: pale tints
            hex("#F9DFDD", "Blush"),
            hex("#FBF1E5", "Cream"),
            hex("#FAF3D3", "Ivory"),
            hex("#DAF0E3", "Sage Tint"),
            hex("#D8F0F3", "Ice"),
            hex("#DCE9F6", "Mist"),
            hex("#E6E2F6", "Lilac"),
            hex("#F3DFEC", "Pink Tint"),
            // Row 6: dark shades
            hex("#5E1B1B", "Burgundy"),
            hex("#5E3B12", "Bronze"),
            hex("#563B0A", "Umber"),
            hex("#144229", "Pine"),
            hex("#064D54", "Deep Teal"),
            hex("#1A3954", "Navy"),
            hex("#2F2859", "Midnight"),
            hex("#4A223B", "Mulberry"),
        ]
    }

    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.x = x;
        self.y = y;
        self
    }

    pub fn swatch_size(mut self, sz: f32) -> Self {
        self.swatch_size = sz.max(12.0);
        self
    }

    pub fn gap(mut self, gap: f32) -> Self {
        self.gap = gap.max(1.0);
        self
    }

    pub fn show_hex_preview(mut self, on: bool) -> Self {
        self.show_hex_preview = on;
        self
    }

    /// Attach a `#RRGGBB` [`TextField`] below the grid; pressing Enter with a
    /// valid 6-digit hex color triggers `on_pick`.
    pub fn hex_input(mut self, edit: Mutable<TextEdit>) -> Self {
        self.hex_input = Some(edit);
        self
    }

    /// Persist keyboard focus cursor across frames and trigger dirty redraws
    /// when arrow keys move the cursor.
    pub fn cursor(mut self, cursor: Mutable<usize>) -> Self {
        self.cursor = cursor;
        self
    }

    fn on_cursor(mut self, f: impl Fn(usize) + 'static) -> Self {
        self.on_cursor = Some(Rc::new(f));
        self
    }

    pub fn grid_size(&self) -> Size {
        let cols = self.cols.max(1);
        let rows = self.swatches.len().div_ceil(cols).max(1);
        let w = cols as f32 * self.swatch_size + (cols.saturating_sub(1)) as f32 * self.gap;
        let mut h = rows as f32 * self.swatch_size + (rows.saturating_sub(1)) as f32 * self.gap;
        if self.show_hex_preview {
            h += space::XS + 18.0;
        }
        if self.hex_input.is_some() {
            h += space::XS + size::button_height_compact();
        }
        Size::new(w, h)
    }
}

impl Widget for ColorSwatchGrid {
    fn natural_size(&self) -> Size {
        self.grid_size()
    }

    fn framed(mut self, r: Rect) -> Self {
        self.x = r.x();
        self.y = r.y();
        self
    }
}

impl View for ColorSwatchGrid {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let cols = self.cols.max(1);
        let total = self.grid_size();
        let container = ctx.add(Node::Rect {
            rect: Rect::new(self.x, self.y, total.w, total.h),
            fill: Color::TRANSPARENT,
            radius: 0.0,
        });

        // Pre-insert two fixed ring placeholders BEFORE swatch cells so they
        // sit behind the cells (zero hit-test occlusion, zero hover flicker,
        // zero NodeId shifts across swatches, and still 1 op per swatch).
        let sel_ring = ctx.tree.insert(Some(container), Node::Rect {
            rect: Rect::ZERO_SIZED,
            fill: Color::TRANSPARENT,
            radius: radius::XS,
        });
        let hov_ring = ctx.tree.insert(Some(container), Node::Rect {
            rect: Rect::ZERO_SIZED,
            fill: Color::TRANSPARENT,
            radius: radius::XS,
        });

        let mut hovered_swatch: Option<&ColorSwatch> = None;
        let cursor_idx = self.cursor.get().min(self.swatches.len().saturating_sub(1));
        let focus_visible = ctx.is_focus_visible(container);

        for (i, swatch) in self.swatches.iter().enumerate() {
            let row = i / cols;
            let col = i % cols;
            let sx = self.x + col as f32 * (self.swatch_size + self.gap);
            let sy = self.y + row as f32 * (self.swatch_size + self.gap);
            let sr = Rect::new(sx, sy, self.swatch_size, self.swatch_size);
            let is_selected = colors_close(swatch.color, self.selected);

            // Emit the swatch cell directly as a Node::Rect (1 op per swatch).
            let cell_id = match swatch.color {
                Some(col_val) => ctx.tree.insert(Some(container), Node::Rect {
                    rect: sr,
                    fill: col_val,
                    radius: radius::XS - 1.0,
                }),
                None => {
                    let id = ctx.tree.insert(Some(container), Node::Rect {
                        rect: sr,
                        fill: t.border_control(),
                        radius: radius::XS - 1.0,
                    });
                    let inner = Rect::new(sr.x() + 1.0, sr.y() + 1.0, sr.w() - 2.0, sr.h() - 2.0);
                    draw_none_swatch(ctx, Some(id), inner);
                    id
                }
            };

            let hovered = ctx.is_hovered(cell_id);
            if hovered {
                hovered_swatch = Some(swatch);
            }
            let is_cursor = focus_visible && i == cursor_idx;

            if is_selected {
                if let Some(Node::Rect { rect, fill, .. }) = ctx.tree.get_mut(sel_ring) {
                    *rect = Rect::new(sr.x() - 2.0, sr.y() - 2.0, sr.w() + 4.0, sr.h() + 4.0);
                    *fill = t.accent_mark();
                }
            }
            if is_cursor || hovered {
                let pad = if is_selected { 3.0 } else { 2.0 };
                let col = if is_cursor { t.focus_ring() } else { t.border_strong() };
                if let Some(Node::Rect { rect, fill, .. }) = ctx.tree.get_mut(hov_ring) {
                    *rect = Rect::new(sr.x() - pad, sr.y() - pad, sr.w() + 2.0 * pad, sr.h() + 2.0 * pad);
                    *fill = col;
                }
            }

            let pick = self.on_pick.clone();
            let chosen = swatch.color;
            let cursor = self.cursor.clone();
            let on_cur = self.on_cursor.clone();
            ctx.on_click(cell_id, move || {
                cursor.set(i);
                if let Some(f) = &on_cur {
                    f(i);
                }
                pick(chosen);
            });
            if !swatch.name.is_empty() {
                ctx.tooltip(cell_id, format!("{}  {}", swatch.name, format_hex(swatch.color)));
            }
        }

        // Keyboard arrow navigation across the grid.
        if !self.swatches.is_empty() {
            ctx.focusable(container);
            let n = self.swatches.len();
            let colors: Vec<Option<Color>> = self.swatches.iter().map(|s| s.color).collect();
            let cursor = self.cursor.clone();
            let on_cur = self.on_cursor.clone();
            let pick = self.on_pick.clone();
            ctx.on_key(container, move |ev| {
                let Event::Key { kind, key, chars, .. } = ev else { return };
                if !kind.pressed() {
                    return;
                }
                let cur = cursor.get().min(n - 1);
                let move_to = |next: usize| {
                    cursor.set(next);
                    if let Some(f) = &on_cur {
                        f(next);
                    }
                };
                match key {
                    Key::Right => move_to((cur + 1) % n),
                    Key::Left => move_to((cur + n - 1) % n),
                    Key::Down => move_to((cur + cols).min(n - 1)),
                    Key::Up => move_to(cur.saturating_sub(cols)),
                    Key::Enter if *kind == KeyEventKind::Down => {
                        if let Some(&c) = colors.get(cur) {
                            pick(c);
                        }
                    }
                    Key::Char if *kind == KeyEventKind::Down && chars == " " => {
                        if let Some(&c) = colors.get(cur) {
                            pick(c);
                        }
                    }
                    _ => {}
                }
            });
        }

        let rows = self.swatches.len().div_ceil(cols).max(1);
        let mut y = self.y + rows as f32 * self.swatch_size + (rows.saturating_sub(1)) as f32 * self.gap;

        if self.show_hex_preview {
            y += space::XS;
            let preview_color = hovered_swatch.map(|s| s.color).unwrap_or(self.selected);
            let label = match hovered_swatch {
                Some(s) if !s.name.is_empty() => format!("{} {}", format_hex(s.color), s.name),
                _ => format_hex(preview_color),
            };
            let style = TextStyle {
                family: font::MONO.into(),
                size: type_size::SM,
                weight: Weight::Regular,
                color: t.text_secondary(),
            };
            let m = Node::measure_text(&label, &style);
            ctx.tree.insert(Some(container), Node::Text {
                rect: Rect::new(self.x, y + (18.0 - m.h) / 2.0, total.w, m.h),
                content: label,
                style,
            });
            y += 18.0;
        }

        if let Some(edit) = &self.hex_input {
            y += space::XS;
            let pick = self.on_pick.clone();
            let mut tf = TextField::new(edit.clone())
                .placeholder("#RRGGBB")
                .at(self.x, y)
                .width(total.w)
                .on_submit(move |val| {
                    if let Some(c) = parse_hex(&val) {
                        pick(Some(c));
                    }
                });
            tf.rect.size.h = size::button_height_compact();
            tf.render(ctx);
        }
    }
}

enum WellMode {
    Chip,
    Split {
        icon: char,
        icon_size: Option<f32>,
        on_primary: Rc<dyn Fn()>,
    },
}

/// Color picker trigger: either a standalone `22×22` color chip (Inspector
/// rows) or a [`SplitButton`] with a Phosphor icon + 3 px live color bar
/// (Ribbon Font/Fill/Stroke color), opening a [`ColorSwatchGrid`] popover.
pub struct ColorWell {
    pub color: Option<Color>,
    pub open: Mutable<MenuState>,
    pub swatches: Vec<ColorSwatch>,
    pub cols: usize,
    pub rect: Rect,
    pub tooltip: Option<String>,
    pub side: crate::popup::Side,
    pub align: crate::popup::Align,
    pub enabled: bool,
    pub hex_input: Option<Mutable<TextEdit>>,
    mode: WellMode,
    on_pick: Rc<dyn Fn(Option<Color>)>,
}

impl ColorWell {
    /// Standalone `22×22` swatch chip trigger opening a [`ColorSwatchGrid`].
    pub fn chip(
        color: Option<Color>,
        open: Mutable<MenuState>,
        swatches: Vec<ColorSwatch>,
        on_pick: impl Fn(Option<Color>) + 'static,
    ) -> Self {
        Self {
            color,
            open,
            swatches,
            cols: 8,
            rect: Rect::new(0.0, 0.0, CHIP_SIZE, CHIP_SIZE),
            tooltip: None,
            side: crate::popup::Side::Below,
            align: crate::popup::Align::Start,
            enabled: true,
            hex_input: None,
            mode: WellMode::Chip,
            on_pick: Rc::new(on_pick),
        }
    }

    /// Ribbon split trigger: icon + 3 px live color underline on the primary
    /// half (`on_primary`) + narrow chevron opening the [`ColorSwatchGrid`].
    pub fn split(
        icon: char,
        color: Option<Color>,
        open: Mutable<MenuState>,
        swatches: Vec<ColorSwatch>,
        on_primary: impl Fn() + 'static,
        on_pick: impl Fn(Option<Color>) + 'static,
    ) -> Self {
        Self {
            color,
            open,
            swatches,
            cols: 8,
            rect: Rect::new(0.0, 0.0, 0.0, size::em(crate::widgets::split_button::SPLIT_BUTTON_H)),
            tooltip: None,
            side: crate::popup::Side::Below,
            align: crate::popup::Align::Start,
            enabled: true,
            hex_input: None,
            mode: WellMode::Split { icon, icon_size: None, on_primary: Rc::new(on_primary) },
            on_pick: Rc::new(on_pick),
        }
    }

    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.rect.origin.x = x;
        self.rect.origin.y = y;
        self
    }

    pub fn size(mut self, w: f32, h: f32) -> Self {
        self.rect.size = Size::new(w, h);
        self
    }

    pub fn compact(mut self) -> Self {
        if matches!(self.mode, WellMode::Split { .. }) {
            self.rect.size.h = size::button_height_compact();
        }
        self
    }

    pub fn cols(mut self, cols: usize) -> Self {
        self.cols = cols.max(1);
        self
    }

    pub fn icon_size(mut self, sz: f32) -> Self {
        if let WellMode::Split { icon_size, .. } = &mut self.mode {
            *icon_size = Some(sz);
        }
        self
    }

    pub fn tooltip(mut self, tip: impl Into<String>) -> Self {
        self.tooltip = Some(tip.into());
        self
    }

    pub fn side(mut self, side: crate::popup::Side) -> Self {
        self.side = side;
        self
    }

    pub fn align(mut self, align: crate::popup::Align) -> Self {
        self.align = align;
        self
    }

    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    pub fn hex_input(mut self, edit: Mutable<TextEdit>) -> Self {
        self.hex_input = Some(edit);
        self
    }

    fn panel_size(&self) -> Size {
        let mut grid = ColorSwatchGrid::new(self.swatches.clone(), self.cols, self.color, |_| {});
        if let Some(edit) = &self.hex_input {
            grid = grid.hex_input(edit.clone());
        }
        let g = grid.grid_size();
        Size::new(g.w + 2.0 * PANEL_PADDING, g.h + 2.0 * PANEL_PADDING)
    }

    fn build_panel_content(&self) -> crate::widgets::popup::PanelContent {
        let swatches = self.swatches.clone();
        let cols = self.cols;
        let selected = self.color;
        let on_pick = self.on_pick.clone();
        let open = self.open.clone();
        let hex_input = self.hex_input.clone();
        Rc::new(move |ctx: &mut Ctx, inner: Rect| {
            let pick = on_pick.clone();
            let o_pick = open.clone();
            let o_cur = open.clone();
            let init_cur = open
                .get()
                .highlight
                .unwrap_or_else(|| swatches.iter().position(|s| colors_close(s.color, selected)).unwrap_or(0));
            let mut grid = ColorSwatchGrid::new(swatches.clone(), cols, selected, move |c| {
                o_pick.set(MenuState::default());
                pick(c);
            })
            .at(inner.x(), inner.y())
            .cursor(Mutable::new(init_cur))
            .on_cursor(move |idx| {
                let st = o_cur.get();
                if st.open {
                    o_cur.set(MenuState { highlight: Some(idx), ..st });
                }
            });
            if let Some(edit) = &hex_input {
                grid = grid.hex_input(edit.clone());
            }
            grid.render(ctx);
        })
    }
}

impl Widget for ColorWell {
    fn natural_size(&self) -> Size {
        match &self.mode {
            WellMode::Chip => self.rect.size,
            WellMode::Split { icon, icon_size, .. } => {
                let mut sb = SplitButton::panel("", self.open.clone(), self.panel_size(), || {}, |_, _| {})
                    .icon(*icon)
                    .height(self.rect.h());
                if self.rect.w() > 0.0 {
                    sb = sb.width(self.rect.w());
                }
                if let Some(sz) = icon_size {
                    sb = sb.icon_size(*sz);
                }
                sb.natural_size()
            }
        }
    }

    fn framed(mut self, r: Rect) -> Self {
        self.rect = r;
        self
    }
}

impl View for ColorWell {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let panel_size = self.panel_size();
        let content = self.build_panel_content();

        match &self.mode {
            WellMode::Split { icon, icon_size, on_primary } => {
                let p = on_primary.clone();
                let c = content.clone();
                let mut sb = SplitButton::panel(
                    "",
                    self.open.clone(),
                    panel_size,
                    move || p(),
                    move |ctx, inner| c(ctx, inner),
                )
                .icon(*icon)
                .indicator(self.color)
                .at(self.rect.x(), self.rect.y())
                .height(self.rect.h())
                .side(self.side)
                .align(self.align)
                .enabled(self.enabled);
                if self.rect.w() > 0.0 {
                    sb = sb.width(self.rect.w());
                }
                if let Some(sz) = icon_size {
                    sb = sb.icon_size(*sz);
                }
                if let Some(tip) = &self.tooltip {
                    sb = sb.tooltip(tip.clone());
                }
                sb.render(ctx);
            }
            WellMode::Chip => {
                let t = ctx.theme;
                let r = self.rect;
                let halo = ctx.add(Node::Rect {
                    rect: Rect::new(r.x() - 3.0, r.y() - 3.0, r.w() + 6.0, r.h() + 6.0),
                    fill: Color::TRANSPARENT,
                    radius: radius::XS + 3.0,
                });
                let ring = ctx.add(Node::Rect {
                    rect: Rect::new(r.x() - 1.0, r.y() - 1.0, r.w() + 2.0, r.h() + 2.0),
                    fill: Color::TRANSPARENT,
                    radius: radius::XS + 1.0,
                });
                let edge_col = if !self.enabled {
                    t.border_default()
                } else if self.open.get().open {
                    t.accent_mark()
                } else {
                    t.border_control()
                };
                let edge = ctx.add(Node::Rect { rect: r, fill: edge_col, radius: radius::XS });
                let inner = Rect::new(r.x() + stroke::DEFAULT, r.y() + stroke::DEFAULT, r.w() - 2.0 * stroke::DEFAULT, r.h() - 2.0 * stroke::DEFAULT);
                match self.color {
                    Some(col) => {
                        ctx.tree.insert(Some(edge), Node::Rect { rect: inner, fill: col, radius: (radius::XS - stroke::DEFAULT).max(0.0) });
                    }
                    None => {
                        draw_none_swatch(ctx, Some(edge), inner);
                    }
                }
                if self.enabled && ctx.is_focus_visible(edge) {
                    if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(halo) {
                        *fill = t.accent_bg();
                    }
                    if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(ring) {
                        *fill = t.focus_ring();
                    }
                }
                if self.enabled {
                    let o = self.open.clone();
                    ctx.on_click(edge, move || {
                        let is_open = o.get().open;
                        o.set(if is_open { MenuState::default() } else { MenuState::opened(None) });
                    });
                    let o = self.open.clone();
                    ctx.on_key(edge, move |ev| {
                        if let Event::Key { kind: KeyEventKind::Down, key, chars, .. } = ev {
                            if matches!(key, Key::Down | Key::Up | Key::Enter) || (*key == Key::Char && chars == " ") {
                                o.set(MenuState::opened(Some(0)));
                            }
                        }
                    });
                    ctx.focusable(edge);
                }
                if let Some(tip) = &self.tooltip {
                    ctx.tooltip(edge, tip.clone());
                }
                if self.enabled && self.open.get().open {
                    open_panel_anchored(ctx, r, panel_size, false, self.side, self.align, None, self.open.clone(), content);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::event::Modifiers;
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
    fn swatch_grid_8x6_stays_within_lightweight_op_budget_and_hover_click_works() {
        let picked = Rc::new(Cell::new(None));
        let p = picked.clone();

        struct GridView(Rc<Cell<Option<Option<Color>>>>);
        impl View for GridView {
            fn render(&self, ctx: &mut Ctx) {
                let p = self.0.clone();
                ColorSwatchGrid::new(
                    ColorSwatchGrid::default_palette(),
                    8,
                    Some(Color::from_hex("#D64545")),
                    move |c| p.set(Some(c)),
                )
                .at(10.0, 10.0)
                .render(ctx);
            }
        }

        let mut app = App::new(GridView(p));
        app.tick();
        let node_count = app.tree().iter().count();
        // 48 swatches (1 rect each + 2 extra for None + 2 fixed ring placeholders + 1 container + 1 hex preview) ~ 54 ops.
        assert!(node_count <= 70, "8x6 ColorSwatchGrid must stay lightweight (<= 70 nodes), got {node_count}");

        // Verify the "None" swatch slash uses Semantic::danger_fg() (never raw palette::danger_500).
        let t = app.theme;
        assert!(
            app.tree().iter().any(|(_, n)| matches!(n, Node::Path { color, .. } if *color == t.danger_fg())),
            "None swatch diagonal slash must use Semantic::danger_fg()"
        );

        // Hover over cell (0, 0) ("None"), tick (so hov_ring renders), then click: must NOT occlude click!
        app.handle_event(Event::PointerMove { at: Point::new(19.0, 19.0) });
        app.tick();
        click(&mut app, 19.0, 19.0);
        assert_eq!(picked.get(), Some(None), "hovering before clicking must not occlude swatch click");

        // Hover and click the ALREADY-SELECTED swatch (#D64545, row 2 col 0): must NOT occlude click!
        let sel_y = 10.0 + 2.0 * (SWATCH_SIZE + SWATCH_GAP) + 9.0;
        app.handle_event(Event::PointerMove { at: Point::new(19.0, sel_y) });
        app.tick();
        click(&mut app, 19.0, sel_y);
        assert_eq!(picked.get(), Some(Some(Color::from_hex("#D64545"))), "selected swatch ring must not occlude clicks");
    }

    #[test]
    fn swatch_grid_keyboard_cursor_persists_across_rerenders_and_moves_focus_ring() {
        let dirty = Arc::new(AtomicBool::new(true));
        let cursor = Mutable::with_dirty(0usize, dirty.clone());
        let picked = Rc::new(Cell::new(None));
        let swatches = vec![
            ColorSwatch::none("None"),
            ColorSwatch::rgb(255, 0, 0, "Red"),
            ColorSwatch::rgb(0, 255, 0, "Green"),
            ColorSwatch::rgb(0, 0, 255, "Blue"),
        ];

        struct KeyGrid(Vec<ColorSwatch>, Mutable<usize>, Rc<Cell<Option<Option<Color>>>>);
        impl View for KeyGrid {
            fn render(&self, ctx: &mut Ctx) {
                let p = self.2.clone();
                ColorSwatchGrid::new(self.0.clone(), 2, None, move |c| p.set(Some(c)))
                    .cursor(self.1.clone())
                    .at(10.0, 10.0)
                    .render(ctx);
            }
        }

        let mut app = App::new_with_flag(KeyGrid(swatches.clone(), cursor.clone(), picked.clone()), dirty);
        app.tick();

        let focus_ring_rects = |app: &App<KeyGrid>| -> Vec<Rect> {
            let fg = app.theme.focus_ring();
            app.tree().iter().filter_map(|(_, n)| match n {
                Node::Rect { rect, fill, .. } if *fill == fg && rect.w() > 0.0 => Some(*rect),
                _ => None,
            }).collect()
        };

        // Tab focuses grid container -> focus ring on cell 0 (x = 8, y = 8).
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Tab, modifiers: Modifiers::default(), chars: String::new() });
        app.tick();
        let before = focus_ring_rects(&app);
        let cell1_x = 10.0 + SWATCH_SIZE + SWATCH_GAP - 2.0;
        let cell3_y = 10.0 + SWATCH_SIZE + SWATCH_GAP - 2.0;
        assert!(!before.iter().any(|r| (r.x() - cell1_x).abs() < 0.5), "cell 1 should not have focus ring initially: {before:?}");

        // Press Right -> marks dirty, moves cursor 0 -> 1, focus ring shifts right to cell 1.
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Right, modifiers: Modifiers::default(), chars: String::new() });
        assert!(app.is_dirty(), "moving keyboard cursor must mark App dirty");
        app.tick();
        // Force an extra full re-render between arrow presses to verify cursor persistence.
        app.invalidate();
        app.tick();
        assert_eq!(cursor.get(), 1);
        let after_right = focus_ring_rects(&app);
        assert!(
            after_right.iter().any(|r| (r.x() - cell1_x).abs() < 0.5 && (r.y() - 8.0).abs() < 0.5),
            "focus ring must move to cell 1 (x={cell1_x}, y=8) and persist after re-render: {after_right:?}"
        );

        // Press Down -> moves 1 -> 3 (Blue), re-render, Enter picks Blue.
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Down, modifiers: Modifiers::default(), chars: String::new() });
        app.tick();
        assert_eq!(cursor.get(), 3);
        let after_down = focus_ring_rects(&app);
        assert!(
            after_down.iter().any(|r| (r.x() - cell1_x).abs() < 0.5 && (r.y() - cell3_y).abs() < 0.5),
            "focus ring must move vertically to cell 3 (x={cell1_x}, y={cell3_y}): {after_down:?}"
        );

        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Enter, modifiers: Modifiers::default(), chars: String::new() });
        app.tick();
        assert_eq!(picked.get(), Some(swatches[3].color));
    }

    #[test]
    fn color_well_chip_and_split_open_popover_and_respect_side_above() {
        let dirty = Arc::new(AtomicBool::new(true));
        let open = Mutable::with_dirty(MenuState::default(), dirty.clone());
        let chosen = Rc::new(Cell::new(None));

        struct ChipView(Mutable<MenuState>, Rc<Cell<Option<Option<Color>>>>);
        impl View for ChipView {
            fn render(&self, ctx: &mut Ctx) {
                let c = self.1.clone();
                ColorWell::chip(None, self.0.clone(), ColorSwatchGrid::default_palette(), move |col| c.set(Some(col)))
                    .side(crate::popup::Side::Above)
                    .at(40.0, 680.0)
                    .render(ctx);
            }
        }

        let mut app = App::new_with_flag(ChipView(open.clone(), chosen.clone()), dirty);
        app.set_theme(Semantic::DARK);
        app.tick();
        click(&mut app, 50.0, 690.0);
        assert!(open.get().open);

        // Popover must sit above y = 680.
        let popover_top = app.tree().iter().filter_map(|(_, n)| match n {
            Node::Rect { rect, .. } if rect.w() > 150.0 && rect.w() < 1000.0 && rect.h() > 100.0 => Some(rect.y() + rect.h()),
            _ => None,
        }).next().expect("color popover should render");
        assert!(popover_top <= 680.0, "Side::Above color popover must sit above trigger (bottom={popover_top})");

        // Split mode renders icon + 3px indicator bar cleanly.
        let dirty2 = Arc::new(AtomicBool::new(true));
        let open2 = Mutable::with_dirty(MenuState::default(), dirty2.clone());
        let prim = Rc::new(Cell::new(0usize));
        struct SplitView(Mutable<MenuState>, Rc<Cell<usize>>);
        impl View for SplitView {
            fn render(&self, ctx: &mut Ctx) {
                let p = self.1.clone();
                ColorWell::split(
                    phosphor::TEXT_A_UNDERLINE,
                    Some(Color::from_hex("#9E6628")),
                    self.0.clone(),
                    ColorSwatchGrid::default_palette(),
                    move || p.set(p.get() + 1),
                    |_| {},
                )
                .at(10.0, 10.0)
                .render(ctx);
            }
        }
        let mut app2 = App::new_with_flag(SplitView(open2, prim.clone()), dirty2);
        app2.tick();
        click(&mut app2, 20.0, 22.0);
        assert_eq!(prim.get(), 1);
    }

    #[test]
    fn parse_and_format_hex_roundtrip() {
        let c = parse_hex("#1A2B3C").expect("valid hex");
        assert_eq!(format_hex(Some(c)), "#1A2B3C");
        assert_eq!(parse_hex("bad"), None);
        assert_eq!(format_hex(None), "None");
    }
}
