//! Drawing & visual property pickers (`docs/spec/officina-ui.md` §5.1):
//!
//! - [`officina_palette`]: curated 8×6 Light/Dark-compatible document ink palette
//!   (including a `"None"` swatch).
//! - [`FillStrokePanel`] & [`FillStrokePopover`]: `PanelButton` hosting
//!   `ColorSwatchGrid`, Opacity `Slider`, and optional `Solid | Linear | Radial`
//!   mode tabs.
//! - [`StrokeWeightPicker`], [`DashPatternPicker`], [`ArrowheadPicker`]:
//!   graphical preview pickers rendered with `Node::Rect` / `Node::Path` and
//!   cached `Arc<FillParams>` (`Node::Fill`) — zero per-frame path
//!   re-tessellation and zero cryptic numeric labels (`"BegArrow: 0"`).
//! - [`AlignDistributeGrid`]: compact `2×3` + Distribute Phosphor icon grid.
//! - [`BorderZonePicker`]: interactive `3×3` cell-border visual picker.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use pergola::geom::{Point, Rect, Size};
use pergola::node::{Node, TextStyle};
use pergola::popup::{Align as PopupAlign, Side as PopupSide};
use pergola::reactive::Mutable;
use pergola::shape::{Paint, PathData, Shape};
use pergola::text_edit::TextEdit;
use pergola::theme::{font, radius, size, space, stroke, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{
    phosphor, ColorSwatch, ColorSwatchGrid, MenuState, PanelButton, PickerCard, SegmentItem,
    Segmented, Slider, VisualPickerGrid, PANEL_PADDING,
};
use pergola::Color;

/// Standard Officina curated 8×6 Light/Dark-compatible document palette
/// (48 swatches: `"None"` + 7 cool-slate neutrals + 5 luminance ramps across 8 hues).
pub fn officina_palette() -> Vec<ColorSwatch> {
    ColorSwatchGrid::default_palette()
}

/// Fill style mode tabs for [`FillStrokePanel`] / [`FillStrokePopover`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FillMode {
    #[default]
    Solid,
    Linear,
    Radial,
    None,
}

impl FillMode {
    pub fn tab_index(self) -> usize {
        match self {
            Self::Solid | Self::None => 0,
            Self::Linear => 1,
            Self::Radial => 2,
        }
    }

    pub fn from_tab_index(idx: usize) -> Self {
        match idx {
            1 => Self::Linear,
            2 => Self::Radial,
            _ => Self::Solid,
        }
    }
}

/// Persistent interactive state for [`FillStrokePanel`] and [`FillStrokePopover`].
#[derive(Clone)]
pub struct FillStrokeState {
    pub open: Mutable<MenuState>,
    pub mode_tab: Mutable<usize>,
    pub opacity: Mutable<f64>,
    pub swatch_cursor: Mutable<usize>,
    pub hex_edit: Mutable<TextEdit>,
}

impl FillStrokeState {
    pub fn new(initial_opacity: f64) -> Self {
        let op = if initial_opacity.is_finite() {
            initial_opacity.clamp(0.0, 1.0)
        } else {
            1.0
        };
        Self {
            open: Mutable::new(MenuState::default()),
            mode_tab: Mutable::new(0),
            opacity: Mutable::new(op),
            swatch_cursor: Mutable::new(0),
            hex_edit: Mutable::new(TextEdit::new("")),
        }
    }

    pub fn with_dirty(initial_opacity: f64, dirty: Arc<AtomicBool>) -> Self {
        let op = if initial_opacity.is_finite() {
            initial_opacity.clamp(0.0, 1.0)
        } else {
            1.0
        };
        Self {
            open: Mutable::with_dirty(MenuState::default(), dirty.clone()),
            mode_tab: Mutable::with_dirty(0, dirty.clone()),
            opacity: Mutable::with_dirty(op, dirty.clone()),
            swatch_cursor: Mutable::with_dirty(0, dirty.clone()),
            hex_edit: Mutable::with_dirty(TextEdit::new(""), dirty),
        }
    }
}

impl Default for FillStrokeState {
    fn default() -> Self {
        Self::new(1.0)
    }
}

/// Inline Fill/Stroke visual panel (`Solid | Linear | Radial` optional mode tabs +
/// 8×6 [`ColorSwatchGrid`] + Opacity [`Slider`]). Embeddable inside an Inspector
/// or hosted inside [`FillStrokePopover`].
pub struct FillStrokePanel {
    pub color: Option<Color>,
    pub mode: Option<FillMode>,
    pub state: FillStrokeState,
    pub swatches: Vec<ColorSwatch>,
    pub show_modes: bool,
    pub show_hex_input: bool,
    pub x: f32,
    pub y: f32,
    on_color: Rc<dyn Fn(Option<Color>)>,
    on_opacity: Option<Rc<dyn Fn(f32)>>,
    on_mode: Option<Rc<dyn Fn(FillMode)>>,
}

impl FillStrokePanel {
    pub fn new(
        color: Option<Color>,
        state: FillStrokeState,
        on_color: impl Fn(Option<Color>) + 'static,
    ) -> Self {
        Self {
            color,
            mode: None,
            state,
            swatches: officina_palette(),
            show_modes: true,
            show_hex_input: false,
            x: 0.0,
            y: 0.0,
            on_color: Rc::new(on_color),
            on_opacity: None,
            on_mode: None,
        }
    }

    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.x = x;
        self.y = y;
        self
    }

    /// Explicitly drives the active `Solid | Linear | Radial` tab from caller
    /// state (when unset, `FillStrokeState::mode_tab` owns the active tab).
    pub fn mode(mut self, mode: FillMode) -> Self {
        self.mode = Some(mode);
        self
    }

    pub fn show_modes(mut self, on: bool) -> Self {
        self.show_modes = on;
        self
    }

    pub fn show_hex_input(mut self, on: bool) -> Self {
        self.show_hex_input = on;
        self
    }

    pub fn swatches(mut self, swatches: Vec<ColorSwatch>) -> Self {
        if !swatches.is_empty() {
            self.swatches = swatches;
        }
        self
    }

    pub fn on_opacity(mut self, f: impl Fn(f32) + 'static) -> Self {
        self.on_opacity = Some(Rc::new(f));
        self
    }

    pub fn on_mode(mut self, f: impl Fn(FillMode) + 'static) -> Self {
        self.on_mode = Some(Rc::new(f));
        self
    }

    pub fn natural_size(&self) -> Size {
        let mut grid = ColorSwatchGrid::new(self.swatches.clone(), 8, self.color, |_| {});
        if self.show_hex_input {
            grid = grid.hex_input(self.state.hex_edit.clone());
        }
        let g = grid.grid_size();
        let mut h = g.h;
        if self.show_modes {
            h += size::button_height_compact() + space::XS;
        }
        // Opacity row: XS label + Slider + MONO 13 pt readout
        h += space::XS + 20.0;
        Size::new(g.w.max(172.0), h)
    }
}

impl View for FillStrokePanel {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let total = self.natural_size();
        let mut y = self.y;

        if self.show_modes {
            let cb_mode = self.on_mode.clone();
            let mode_tab_state = self.state.mode_tab.clone();
            let seg_value = match self.mode {
                Some(m) => Mutable::new(m.tab_index()),
                None => self.state.mode_tab.clone(),
            };
            Segmented::items(
                seg_value,
                vec![
                    SegmentItem::label("Solid"),
                    SegmentItem::label("Linear"),
                    SegmentItem::label("Radial"),
                ],
            )
            .at(self.x, y)
            .width(total.w)
            .compact()
            .on_change(move |idx| {
                mode_tab_state.set(idx);
                if let Some(f) = &cb_mode {
                    f(FillMode::from_tab_index(idx));
                }
            })
            .render(ctx);
            y += size::button_height_compact() + space::XS;
        }

        let pick = self.on_color.clone();
        let mut grid = ColorSwatchGrid::new(self.swatches.clone(), 8, self.color, move |c| pick(c))
            .at(self.x, y)
            .cursor(self.state.swatch_cursor.clone());
        if self.show_hex_input {
            grid = grid.hex_input(self.state.hex_edit.clone());
        }
        let gsz = grid.grid_size();
        grid.render(ctx);
        y += gsz.h + space::XS;

        // Opacity slider row (11 pt XS label + Slider + 13 pt MONO percentage)
        let lbl_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Medium,
            color: t.text_secondary(),
        };
        let lbl_m = Node::measure_text("Opacity", &lbl_st);
        ctx.add(Node::Text {
            rect: Rect::new(self.x, y + (20.0 - lbl_m.h) / 2.0, lbl_m.w, lbl_m.h),
            content: "Opacity".into(),
            style: lbl_st,
        });

        let raw_op = self.state.opacity.get();
        let op = if raw_op.is_finite() {
            raw_op.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let pct_str = format!("{:.0}%", (op * 100.0).round());
        let pct_st = TextStyle {
            family: font::MONO.into(),
            size: type_size::SM,
            weight: Weight::Regular,
            color: t.text_primary(),
        };
        let pct_m = Node::measure_text(&pct_str, &pct_st);
        let pct_w = 40.0_f32.max(pct_m.w);
        ctx.add(Node::Text {
            rect: Rect::new(
                self.x + total.w - pct_m.w,
                y + (20.0 - pct_m.h) / 2.0,
                pct_m.w,
                pct_m.h,
            ),
            content: pct_str,
            style: pct_st,
        });

        let slider_x = self.x + lbl_m.w + space::XS;
        let slider_w = (total.w - lbl_m.w - pct_w - 2.0 * space::XS).max(48.0);
        let cb_op = self.on_opacity.clone();
        Slider::new(self.state.opacity.clone(), 0.0, 1.0)
            .at(slider_x, y + 2.0)
            .width(slider_w)
            .step(0.05)
            .on_change(move |v| {
                if let Some(f) = &cb_op {
                    f(v as f32);
                }
            })
            .render(ctx);
    }
}

/// [`PanelButton`] hosting a [`FillStrokePanel`] (`ColorSwatchGrid` + Opacity
/// `Slider` + optional `Solid | Linear | Radial` mode tabs).
pub struct FillStrokePopover {
    pub label: String,
    pub color: Option<Color>,
    pub mode: Option<FillMode>,
    pub state: FillStrokeState,
    pub swatches: Vec<ColorSwatch>,
    pub show_modes: bool,
    pub show_hex_input: bool,
    pub rect: Rect,
    pub icon: Option<(char, f32)>,
    pub lead: Option<char>,
    pub tooltip: Option<String>,
    pub side: PopupSide,
    pub align: PopupAlign,
    pub enabled: bool,
    on_color: Rc<dyn Fn(Option<Color>)>,
    on_opacity: Option<Rc<dyn Fn(f32)>>,
    on_mode: Option<Rc<dyn Fn(FillMode)>>,
}

impl FillStrokePopover {
    pub fn new(
        label: impl Into<String>,
        color: Option<Color>,
        state: FillStrokeState,
        on_color: impl Fn(Option<Color>) + 'static,
    ) -> Self {
        Self {
            label: label.into(),
            color,
            mode: None,
            state,
            swatches: officina_palette(),
            show_modes: true,
            show_hex_input: false,
            rect: Rect::new(0.0, 0.0, 0.0, size::button_height_compact()),
            icon: None,
            lead: None,
            tooltip: None,
            side: PopupSide::Below,
            align: PopupAlign::Start,
            enabled: true,
            on_color: Rc::new(on_color),
            on_opacity: None,
            on_mode: None,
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

    pub fn icon(mut self, glyph: char, size: f32) -> Self {
        self.icon = Some((glyph, size));
        self
    }

    pub fn lead(mut self, glyph: char) -> Self {
        self.lead = Some(glyph);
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

    pub fn mode(mut self, mode: FillMode) -> Self {
        self.mode = Some(mode);
        self
    }

    pub fn show_modes(mut self, on: bool) -> Self {
        self.show_modes = on;
        self
    }

    pub fn show_hex_input(mut self, on: bool) -> Self {
        self.show_hex_input = on;
        self
    }

    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    pub fn on_opacity(mut self, f: impl Fn(f32) + 'static) -> Self {
        self.on_opacity = Some(Rc::new(f));
        self
    }

    pub fn on_mode(mut self, f: impl Fn(FillMode) + 'static) -> Self {
        self.on_mode = Some(Rc::new(f));
        self
    }
}

impl View for FillStrokePopover {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let probe = FillStrokePanel::new(self.color, self.state.clone(), |_| {})
            .show_modes(self.show_modes)
            .show_hex_input(self.show_hex_input)
            .swatches(self.swatches.clone());
        let inner_sz = probe.natural_size();
        let panel_sz = Size::new(
            inner_sz.w + 2.0 * PANEL_PADDING,
            inner_sz.h + 2.0 * PANEL_PADDING,
        );

        let color = self.color;
        let mode = self.mode;
        let st = self.state.clone();
        let swatches = self.swatches.clone();
        let show_modes = self.show_modes;
        let show_hex = self.show_hex_input;
        let on_color = self.on_color.clone();
        let on_opacity = self.on_opacity.clone();
        let on_mode = self.on_mode.clone();

        let mut pb = PanelButton::new(
            self.label.clone(),
            self.state.open.clone(),
            panel_sz,
            move |ctx, inner| {
                let cb_c = on_color.clone();
                let mut panel = FillStrokePanel::new(color, st.clone(), move |c| cb_c(c))
                    .at(inner.x(), inner.y())
                    .swatches(swatches.clone())
                    .show_modes(show_modes)
                    .show_hex_input(show_hex);
                if let Some(m) = mode {
                    panel = panel.mode(m);
                }
                if let Some(op) = &on_opacity {
                    let op = op.clone();
                    panel = panel.on_opacity(move |v| op(v));
                }
                if let Some(m) = &on_mode {
                    let m = m.clone();
                    panel = panel.on_mode(move |md| m(md));
                }
                panel.render(ctx);
            },
        )
        .at(self.rect.x(), self.rect.y())
        .side(self.side)
        .align(self.align)
        .enabled(self.enabled);

        if let Some((ic, sz)) = self.icon {
            pb = pb.icon(ic, sz, None);
        } else if let Some(ld) = self.lead {
            pb = pb.lead(ld);
        }
        if self.rect.w() > 0.0 {
            pb = pb.width(self.rect.w());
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

// ── Graphical Line Preview Pickers ──────────────────────────────────────────

/// Standard visual stroke weights (in points).
pub const DEFAULT_STROKE_WEIGHTS: &[f32] = &[0.5, 1.0, 1.5, 2.0, 3.0, 4.0, 6.0];

/// Graphical stroke-weight picker rendering true-thickness horizontal preview
/// bars (`Node::Rect`, zero per-frame path re-tessellation).
pub struct StrokeWeightPicker {
    pub weights: Vec<f32>,
    pub selected: f32,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub cursor: Mutable<usize>,
    on_select: Rc<dyn Fn(f32)>,
}

impl StrokeWeightPicker {
    pub fn new(
        selected: f32,
        cursor: Mutable<usize>,
        on_select: impl Fn(f32) + 'static,
    ) -> Self {
        Self {
            weights: DEFAULT_STROKE_WEIGHTS.to_vec(),
            selected,
            x: 0.0,
            y: 0.0,
            width: 180.0,
            cursor,
            on_select: Rc::new(on_select),
        }
    }

    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.x = x;
        self.y = y;
        self
    }

    pub fn width(mut self, w: f32) -> Self {
        self.width = w.max(100.0);
        self
    }

    pub fn weights(mut self, weights: Vec<f32>) -> Self {
        if !weights.is_empty() {
            self.weights = weights;
        }
        self
    }

    pub fn natural_size(&self) -> Size {
        let cards: Vec<PickerCard> = self.weights.iter().map(|_| PickerCard::new()).collect();
        VisualPickerGrid::new(cards, 1, Size::new(self.width, 22.0), |_, _, _| {})
            .gap(space::XXS)
            .grid_size()
    }
}

impl View for StrokeWeightPicker {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let weights = self.weights.clone();
        let selected_idx = weights
            .iter()
            .position(|&w| (w - self.selected).abs() < 0.05);
        let cards: Vec<PickerCard> = weights
            .iter()
            .map(|&w| PickerCard::new().tooltip(format!("Stroke {w:.1} pt")))
            .collect();
        let cb = self.on_select.clone();
        let w_draw = weights.clone();
        VisualPickerGrid::new(cards, 1, Size::new(self.width, 22.0), move |ctx, r, idx| {
            let Some(&wt) = w_draw.get(idx) else { return };
            let t = ctx.theme;
            let lbl = if (wt - wt.round()).abs() < 0.05 {
                format!("{:.0} pt", wt)
            } else {
                format!("{:.1} pt", wt)
            };
            let st = TextStyle {
                family: font::MONO.into(),
                size: type_size::SM,
                weight: Weight::Regular,
                color: t.text_secondary(),
            };
            let lm = Node::measure_text(&lbl, &st);
            let lbl_w = 42.0_f32.max(lm.w);
            let bar_w = (r.w() - lbl_w - space::XS).max(16.0);
            let bar_h = wt.clamp(1.0, 6.0);
            ctx.add(Node::Rect {
                rect: Rect::new(r.x() + 2.0, r.y() + (r.h() - bar_h) / 2.0, bar_w, bar_h),
                fill: t.text_primary(),
                radius: bar_h * 0.5,
            });
            ctx.add(Node::Text {
                rect: Rect::new(
                    r.x() + r.w() - lm.w - 2.0,
                    r.y() + (r.h() - lm.h) / 2.0,
                    lm.w,
                    lm.h,
                ),
                content: lbl,
                style: st,
            });
        })
        .at(self.x, self.y)
        .gap(space::XXS)
        .selected(selected_idx)
        .cursor(self.cursor.clone())
        .on_select(move |idx| {
            if let Some(&w) = weights.get(idx) {
                cb(w);
            }
        })
        .render(ctx);
    }
}

/// Dash pattern variants for [`DashPatternPicker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DashStyle {
    Solid,
    Dash,
    Dot,
    DashDot,
    LongDash,
}

impl DashStyle {
    pub const ALL: &'static [DashStyle] = &[
        Self::Solid,
        Self::Dash,
        Self::Dot,
        Self::DashDot,
        Self::LongDash,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Solid => "Solid",
            Self::Dash => "Dashed",
            Self::Dot => "Dotted",
            Self::DashDot => "Dash-Dot",
            Self::LongDash => "Long Dash",
        }
    }

    fn pattern(self) -> &'static [(f32, f32)] {
        match self {
            Self::Solid => &[],
            Self::Dash => &[(10.0, 5.0)],
            Self::Dot => &[(2.5, 4.5)],
            Self::DashDot => &[(10.0, 4.0), (2.5, 4.0)],
            Self::LongDash => &[(18.0, 6.0)],
        }
    }
}

/// Graphical dash-pattern picker rendering true vector dash segments
/// (`Node::Rect` segments, zero path re-tessellation).
pub struct DashPatternPicker {
    pub selected: DashStyle,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub cursor: Mutable<usize>,
    on_select: Rc<dyn Fn(DashStyle)>,
}

impl DashPatternPicker {
    pub fn new(
        selected: DashStyle,
        cursor: Mutable<usize>,
        on_select: impl Fn(DashStyle) + 'static,
    ) -> Self {
        Self {
            selected,
            x: 0.0,
            y: 0.0,
            width: 160.0,
            cursor,
            on_select: Rc::new(on_select),
        }
    }

    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.x = x;
        self.y = y;
        self
    }

    pub fn width(mut self, w: f32) -> Self {
        self.width = w.max(80.0);
        self
    }

    pub fn natural_size(&self) -> Size {
        let cards: Vec<PickerCard> = DashStyle::ALL.iter().map(|_| PickerCard::new()).collect();
        VisualPickerGrid::new(cards, 1, Size::new(self.width, 22.0), |_, _, _| {})
            .gap(space::XXS)
            .grid_size()
    }
}

impl View for DashPatternPicker {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let selected_idx = DashStyle::ALL.iter().position(|&d| d == self.selected);
        let cards: Vec<PickerCard> = DashStyle::ALL
            .iter()
            .map(|&d| PickerCard::new().tooltip(d.label()))
            .collect();
        let cb = self.on_select.clone();
        VisualPickerGrid::new(cards, 1, Size::new(self.width, 22.0), move |ctx, r, idx| {
            let Some(&dash) = DashStyle::ALL.get(idx) else { return };
            let col = ctx.theme.text_primary();
            let cy = r.y() + (r.h() - 2.0) / 2.0;
            let x_start = r.x() + 4.0;
            let x_end = r.x() + r.w() - 4.0;
            let pat = dash.pattern();
            if pat.is_empty() {
                ctx.add(Node::Rect {
                    rect: Rect::new(x_start, cy, (x_end - x_start).max(1.0), 2.0),
                    fill: col,
                    radius: 1.0,
                });
            } else {
                let mut cx = x_start;
                let mut step = 0usize;
                while cx < x_end {
                    let (on, off) = pat[step % pat.len()];
                    let seg_w = on.min(x_end - cx);
                    if seg_w >= 1.0 {
                        ctx.add(Node::Rect {
                            rect: Rect::new(cx, cy, seg_w, 2.0),
                            fill: col,
                            radius: 1.0,
                        });
                    }
                    cx += on + off;
                    step += 1;
                }
            }
        })
        .at(self.x, self.y)
        .gap(space::XXS)
        .selected(selected_idx)
        .cursor(self.cursor.clone())
        .on_select(move |idx| {
            if let Some(&d) = DashStyle::ALL.get(idx) {
                cb(d);
            }
        })
        .render(ctx);
    }
}

/// Which end of a connector an [`ArrowheadPicker`] previews.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArrowEnd {
    Start,
    End,
}

/// Visual arrowhead styles (replaces numeric `"BegArrow: 0"` cyclers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArrowheadKind {
    None,
    OpenChevron,
    SolidTriangle,
    Stealth,
    Diamond,
    Circle,
    Bar,
    CrowsFoot,
}

impl ArrowheadKind {
    pub const ALL: &'static [ArrowheadKind] = &[
        Self::None,
        Self::OpenChevron,
        Self::SolidTriangle,
        Self::Stealth,
        Self::Diamond,
        Self::Circle,
        Self::Bar,
        Self::CrowsFoot,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::OpenChevron => "Open Arrow",
            Self::SolidTriangle => "Solid Arrow",
            Self::Stealth => "Stealth Arrow",
            Self::Diamond => "Diamond",
            Self::Circle => "Circle",
            Self::Bar => "Perpendicular Bar",
            Self::CrowsFoot => "Crow's Foot",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ArrowCacheKey {
    kind: ArrowheadKind,
    end: ArrowEnd,
    x_q: i32,
    y_q: i32,
    w_q: i32,
    h_q: i32,
    color_rgba: u32,
}

const ARROW_CACHE_MAX: usize = 128;

thread_local! {
    static ARROW_FILL_CACHE: RefCell<HashMap<ArrowCacheKey, Vec<Node>>> =
        RefCell::new(HashMap::new());
}

fn color_key(c: Color) -> u32 {
    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    (ch(c.r) << 24) | (ch(c.g) << 16) | (ch(c.b) << 8) | ch(c.a)
}

fn build_arrowhead_nodes(kind: ArrowheadKind, end: ArrowEnd, r: Rect, color: Color) -> Vec<Node> {
    let cy = r.y() + r.h() / 2.0;
    let pad = 4.0;
    let x_left = r.x() + pad;
    let x_right = (r.x() + r.w() - pad).max(x_left + 8.0);
    let head_len = 9.0_f32.min((x_right - x_left) * 0.42);
    let half_h = 4.5_f32.min(r.h() * 0.36);

    let (tip_x, dir) = match end {
        ArrowEnd::End => (x_right, -1.0_f32),
        ArrowEnd::Start => (x_left, 1.0_f32),
    };
    let back_x = tip_x + dir * head_len;

    let mut nodes = Vec::with_capacity(4);

    // Shaft segment (Node::Path — 1 op, crisp subpixel alignment).
    let shaft_a = match end {
        ArrowEnd::End => x_left,
        ArrowEnd::Start => match kind {
            ArrowheadKind::SolidTriangle | ArrowheadKind::Stealth | ArrowheadKind::Diamond => back_x,
            ArrowheadKind::Circle => tip_x + dir * (half_h * 2.0),
            _ => tip_x,
        },
    };
    let shaft_b = match end {
        ArrowEnd::Start => x_right,
        ArrowEnd::End => match kind {
            ArrowheadKind::SolidTriangle | ArrowheadKind::Stealth | ArrowheadKind::Diamond => back_x,
            ArrowheadKind::Circle => tip_x + dir * (half_h * 2.0),
            _ => tip_x,
        },
    };
    nodes.push(Node::Path {
        p0: (shaft_a, cy),
        p1: (shaft_b, cy),
        width: 1.5,
        color,
    });

    match kind {
        ArrowheadKind::None => {}
        ArrowheadKind::OpenChevron => {
            nodes.push(Node::Path {
                p0: (back_x, cy - half_h),
                p1: (tip_x, cy),
                width: 1.5,
                color,
            });
            nodes.push(Node::Path {
                p0: (back_x, cy + half_h),
                p1: (tip_x, cy),
                width: 1.5,
                color,
            });
        }
        ArrowheadKind::SolidTriangle => {
            let path = PathData::new()
                .move_to(tip_x, cy)
                .line_to(back_x, cy - half_h)
                .line_to(back_x, cy + half_h)
                .close();
            let shape = Shape::new(path).fill(Paint::Solid(color));
            for fp in shape.fills() {
                nodes.push(Node::Fill(Arc::new(fp)));
            }
        }
        ArrowheadKind::Stealth => {
            let notch_x = tip_x + dir * (head_len * 0.65);
            let path = PathData::new()
                .move_to(tip_x, cy)
                .line_to(back_x, cy - half_h)
                .line_to(notch_x, cy)
                .line_to(back_x, cy + half_h)
                .close();
            let shape = Shape::new(path).fill(Paint::Solid(color));
            for fp in shape.fills() {
                nodes.push(Node::Fill(Arc::new(fp)));
            }
        }
        ArrowheadKind::Diamond => {
            let mid_x = (tip_x + back_x) * 0.5;
            let path = PathData::new()
                .move_to(tip_x, cy)
                .line_to(mid_x, cy - half_h)
                .line_to(back_x, cy)
                .line_to(mid_x, cy + half_h)
                .close();
            let shape = Shape::new(path).fill(Paint::Solid(color));
            for fp in shape.fills() {
                nodes.push(Node::Fill(Arc::new(fp)));
            }
        }
        ArrowheadKind::Circle => {
            let cx = tip_x + dir * half_h;
            let path = PathData::ellipse(Point::new(cx, cy), half_h, half_h);
            let shape = Shape::new(path).fill(Paint::Solid(color));
            for fp in shape.fills() {
                nodes.push(Node::Fill(Arc::new(fp)));
            }
        }
        ArrowheadKind::Bar => {
            nodes.push(Node::Path {
                p0: (tip_x, cy - half_h),
                p1: (tip_x, cy + half_h),
                width: 1.5,
                color,
            });
        }
        ArrowheadKind::CrowsFoot => {
            // Crow's foot fans toward the tip from `back_x`.
            nodes.push(Node::Path {
                p0: (back_x, cy),
                p1: (tip_x, cy - half_h),
                width: 1.5,
                color,
            });
            nodes.push(Node::Path {
                p0: (back_x, cy),
                p1: (tip_x, cy + half_h),
                width: 1.5,
                color,
            });
        }
    }

    nodes
}

/// Emits cached vector arrowhead preview nodes (`Arc<FillParams>` fast path —
/// zero per-frame path re-tessellation).
pub fn draw_cached_arrowhead_preview(
    ctx: &mut Ctx,
    kind: ArrowheadKind,
    end: ArrowEnd,
    r: Rect,
    color: Color,
) {
    let key = ArrowCacheKey {
        kind,
        end,
        x_q: (r.x() * 2.0).round() as i32,
        y_q: (r.y() * 2.0).round() as i32,
        w_q: (r.w() * 2.0).round() as i32,
        h_q: (r.h() * 2.0).round() as i32,
        color_rgba: color_key(color),
    };
    let cached: Vec<Node> = ARROW_FILL_CACHE.with(|cell| {
        let mut map = cell.borrow_mut();
        if let Some(nodes) = map.get(&key) {
            return nodes.clone();
        }
        if map.len() >= ARROW_CACHE_MAX {
            map.clear();
        }
        let built = build_arrowhead_nodes(kind, end, r, color);
        map.insert(key, built.clone());
        built
    });
    for node in cached {
        ctx.add(node);
    }
}

/// Graphical arrowhead picker rendering cached vector line + head thumbnails
/// inside a 2-column [`VisualPickerGrid`] (zero numeric `"BegArrow: 0"` labels).
pub struct ArrowheadPicker {
    pub end: ArrowEnd,
    pub selected: ArrowheadKind,
    pub cols: usize,
    pub card_size: Size,
    pub x: f32,
    pub y: f32,
    pub cursor: Mutable<usize>,
    on_select: Rc<dyn Fn(ArrowheadKind)>,
}

impl ArrowheadPicker {
    pub fn new(
        end: ArrowEnd,
        selected: ArrowheadKind,
        cursor: Mutable<usize>,
        on_select: impl Fn(ArrowheadKind) + 'static,
    ) -> Self {
        Self {
            end,
            selected,
            cols: 2,
            card_size: Size::new(72.0, 26.0),
            x: 0.0,
            y: 0.0,
            cursor,
            on_select: Rc::new(on_select),
        }
    }

    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.x = x;
        self.y = y;
        self
    }

    pub fn cols(mut self, cols: usize) -> Self {
        self.cols = cols.max(1);
        self
    }

    pub fn card_size(mut self, size: Size) -> Self {
        self.card_size = size;
        self
    }

    pub fn natural_size(&self) -> Size {
        let cards: Vec<PickerCard> = ArrowheadKind::ALL.iter().map(|_| PickerCard::new()).collect();
        VisualPickerGrid::new(cards, self.cols, self.card_size, |_, _, _| {})
            .gap(space::XXS)
            .grid_size()
    }
}

impl View for ArrowheadPicker {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let selected_idx = ArrowheadKind::ALL.iter().position(|&k| k == self.selected);
        let cards: Vec<PickerCard> = ArrowheadKind::ALL
            .iter()
            .map(|&k| PickerCard::new().tooltip(k.label()))
            .collect();
        let end = self.end;
        let cb = self.on_select.clone();
        VisualPickerGrid::new(cards, self.cols, self.card_size, move |ctx, r, idx| {
            let Some(&kind) = ArrowheadKind::ALL.get(idx) else { return };
            let col = ctx.theme.text_primary();
            draw_cached_arrowhead_preview(ctx, kind, end, r, col);
        })
        .at(self.x, self.y)
        .gap(space::XXS)
        .selected(selected_idx)
        .cursor(self.cursor.clone())
        .on_select(move |idx| {
            if let Some(&k) = ArrowheadKind::ALL.get(idx) {
                cb(k);
            }
        })
        .render(ctx);
    }
}

// ── Align & Distribute Icon Grid ────────────────────────────────────────────

/// Alignment & distribution action emitted by [`AlignDistributeGrid`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlignAction {
    Left,
    CenterH,
    Right,
    Top,
    MiddleV,
    Bottom,
    DistributeH,
    DistributeV,
}

/// Compact `2×3` (6 Align) + optional Distribute icon grid using verified
/// Phosphor icons + tooltips.
pub struct AlignDistributeGrid {
    pub x: f32,
    pub y: f32,
    pub cell_size: f32,
    pub show_distribute: bool,
    pub enabled: bool,
    on_action: Rc<dyn Fn(AlignAction)>,
}

impl AlignDistributeGrid {
    pub fn new(on_action: impl Fn(AlignAction) + 'static) -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            cell_size: 28.0,
            show_distribute: true,
            enabled: true,
            on_action: Rc::new(on_action),
        }
    }

    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.x = x;
        self.y = y;
        self
    }

    pub fn cell_size(mut self, sz: f32) -> Self {
        self.cell_size = sz.clamp(22.0, 36.0);
        self
    }

    pub fn show_distribute(mut self, on: bool) -> Self {
        self.show_distribute = on;
        self
    }

    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    pub fn natural_size(&self) -> Size {
        let gap = space::XXS;
        let cols = if self.show_distribute { 4 } else { 3 };
        let w = cols as f32 * self.cell_size + (cols - 1) as f32 * gap;
        let h = 2.0 * self.cell_size + gap;
        Size::new(w, h)
    }
}

impl View for AlignDistributeGrid {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let gap = space::XXS;
        let cs = self.cell_size;
        let icon_sz = if cs <= 24.0 { 14.0 } else { 16.0 };

        let row0: &[(char, &str, AlignAction)] = if self.show_distribute {
            &[
                (phosphor::ALIGN_LEFT, "Align Left", AlignAction::Left),
                (
                    phosphor::ALIGN_CENTER_HORIZONTAL,
                    "Align Center Horizontally",
                    AlignAction::CenterH,
                ),
                (phosphor::ALIGN_RIGHT, "Align Right", AlignAction::Right),
                (
                    phosphor::ARROWS_OUT_LINE_HORIZONTAL,
                    "Distribute Horizontally",
                    AlignAction::DistributeH,
                ),
            ]
        } else {
            &[
                (phosphor::ALIGN_LEFT, "Align Left", AlignAction::Left),
                (
                    phosphor::ALIGN_CENTER_HORIZONTAL,
                    "Align Center Horizontally",
                    AlignAction::CenterH,
                ),
                (phosphor::ALIGN_RIGHT, "Align Right", AlignAction::Right),
            ]
        };
        let row1: &[(char, &str, AlignAction)] = if self.show_distribute {
            &[
                (phosphor::ALIGN_TOP, "Align Top", AlignAction::Top),
                (
                    phosphor::ALIGN_CENTER_VERTICAL,
                    "Align Middle Vertically",
                    AlignAction::MiddleV,
                ),
                (phosphor::ALIGN_BOTTOM, "Align Bottom", AlignAction::Bottom),
                (
                    phosphor::ARROWS_OUT_LINE_VERTICAL,
                    "Distribute Vertically",
                    AlignAction::DistributeV,
                ),
            ]
        } else {
            &[
                (phosphor::ALIGN_TOP, "Align Top", AlignAction::Top),
                (
                    phosphor::ALIGN_CENTER_VERTICAL,
                    "Align Middle Vertically",
                    AlignAction::MiddleV,
                ),
                (phosphor::ALIGN_BOTTOM, "Align Bottom", AlignAction::Bottom),
            ]
        };

        for (ri, row) in [row0, row1].iter().enumerate() {
            let ry = self.y + ri as f32 * (cs + gap);
            for (ci, &(icon, tip, action)) in row.iter().enumerate() {
                let rx = self.x + ci as f32 * (cs + gap);
                let cell_r = Rect::new(rx, ry, cs, cs);
                let hit = ctx.add(Node::Rect {
                    rect: cell_r,
                    fill: Color::TRANSPARENT,
                    radius: radius::XS,
                });
                let hov = self.enabled && ctx.is_hovered(hit);
                let prs = self.enabled && ctx.is_pressed(hit);
                let bg = if !self.enabled {
                    Color::TRANSPARENT
                } else if prs {
                    t.state_pressed()
                } else if hov {
                    t.state_hover()
                } else {
                    Color::TRANSPARENT
                };
                if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(hit) {
                    *fill = bg;
                }
                let fg = if !self.enabled {
                    t.text_disabled()
                } else if hov || prs {
                    t.text_primary()
                } else {
                    t.text_secondary()
                };
                let st = TextStyle {
                    family: font::ICONS.into(),
                    size: icon_sz,
                    weight: Weight::Regular,
                    color: fg,
                };
                let gm = Node::measure_text(&icon.to_string(), &st);
                ctx.tree.insert(
                    Some(hit),
                    Node::Text {
                        rect: Rect::new(
                            rx + (cs - gm.w) / 2.0,
                            ry + (cs - gm.h) / 2.0,
                            gm.w,
                            gm.h,
                        ),
                        content: icon.to_string(),
                        style: st,
                    },
                );
                if self.enabled {
                    let cb = self.on_action.clone();
                    ctx.on_click(hit, move || cb(action));
                    ctx.focusable(hit);
                }
                ctx.tooltip(hit, tip);
            }
        }
    }
}

// ── BorderZonePicker (9-zone cell-border diagram, spec §5.1) ────────────────

/// Preset cell-border zones surfaced by [`BorderZonePicker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BorderPreset {
    All,
    Outer,
    Inner,
    Top,
    Bottom,
    Left,
    Right,
    ThickOuter,
    None,
}

impl BorderPreset {
    pub const ALL: &'static [BorderPreset] = &[
        Self::All,
        Self::Outer,
        Self::Inner,
        Self::Top,
        Self::Bottom,
        Self::Left,
        Self::Right,
        Self::ThickOuter,
        Self::None,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All Borders",
            Self::Outer => "Outside Borders",
            Self::Inner => "Inside Borders",
            Self::Top => "Top Border",
            Self::Bottom => "Bottom Border",
            Self::Left => "Left Border",
            Self::Right => "Right Border",
            Self::ThickOuter => "Thick Box Border",
            Self::None => "No Border",
        }
    }
}

/// Interactive `3×3` visual cell-border picker drawn with direct `Node::Rect`s.
pub struct BorderZonePicker {
    pub selected: Option<BorderPreset>,
    pub x: f32,
    pub y: f32,
    pub cursor: Mutable<usize>,
    on_select: Rc<dyn Fn(BorderPreset)>,
}

impl BorderZonePicker {
    pub fn new(
        selected: Option<BorderPreset>,
        cursor: Mutable<usize>,
        on_select: impl Fn(BorderPreset) + 'static,
    ) -> Self {
        Self {
            selected,
            x: 0.0,
            y: 0.0,
            cursor,
            on_select: Rc::new(on_select),
        }
    }

    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.x = x;
        self.y = y;
        self
    }

    pub fn natural_size(&self) -> Size {
        let cards: Vec<PickerCard> = BorderPreset::ALL.iter().map(|_| PickerCard::new()).collect();
        VisualPickerGrid::new(cards, 3, Size::new(30.0, 30.0), |_, _, _| {})
            .gap(space::XXS)
            .grid_size()
    }
}

impl View for BorderZonePicker {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let selected_idx = self
            .selected
            .and_then(|s| BorderPreset::ALL.iter().position(|&p| p == s));
        let cards: Vec<PickerCard> = BorderPreset::ALL
            .iter()
            .map(|&p| PickerCard::new().tooltip(p.label()))
            .collect();
        let cb = self.on_select.clone();
        VisualPickerGrid::new(cards, 3, Size::new(30.0, 30.0), move |ctx, r, idx| {
            let Some(&preset) = BorderPreset::ALL.get(idx) else { return };
            let t = ctx.theme;
            let muted = t.border_default();
            let active = t.text_primary();
            let box_r = Rect::new(r.x() + 2.0, r.y() + 2.0, (r.w() - 4.0).max(6.0), (r.h() - 4.0).max(6.0));
            let thick = if preset == BorderPreset::ThickOuter { 2.0 } else { 1.5 };
            let top = matches!(preset, BorderPreset::All | BorderPreset::Outer | BorderPreset::Top | BorderPreset::ThickOuter);
            let bot = matches!(preset, BorderPreset::All | BorderPreset::Outer | BorderPreset::Bottom | BorderPreset::ThickOuter);
            let left = matches!(preset, BorderPreset::All | BorderPreset::Outer | BorderPreset::Left | BorderPreset::ThickOuter);
            let right = matches!(preset, BorderPreset::All | BorderPreset::Outer | BorderPreset::Right | BorderPreset::ThickOuter);
            let inner = matches!(preset, BorderPreset::All | BorderPreset::Inner);

            // Top / Bottom / Left / Right edges
            ctx.add(Node::Rect {
                rect: Rect::new(box_r.x(), box_r.y(), box_r.w(), if top { thick } else { stroke::DEFAULT }),
                fill: if top { active } else { muted },
                radius: 0.0,
            });
            ctx.add(Node::Rect {
                rect: Rect::new(box_r.x(), box_r.y() + box_r.h() - if bot { thick } else { stroke::DEFAULT }, box_r.w(), if bot { thick } else { stroke::DEFAULT }),
                fill: if bot { active } else { muted },
                radius: 0.0,
            });
            ctx.add(Node::Rect {
                rect: Rect::new(box_r.x(), box_r.y(), if left { thick } else { stroke::DEFAULT }, box_r.h()),
                fill: if left { active } else { muted },
                radius: 0.0,
            });
            ctx.add(Node::Rect {
                rect: Rect::new(box_r.x() + box_r.w() - if right { thick } else { stroke::DEFAULT }, box_r.y(), if right { thick } else { stroke::DEFAULT }, box_r.h()),
                fill: if right { active } else { muted },
                radius: 0.0,
            });
            // Inner cross hairlines
            let mx = box_r.x() + box_r.w() / 2.0;
            let my = box_r.y() + box_r.h() / 2.0;
            ctx.add(Node::Rect {
                rect: Rect::new(mx, box_r.y() + 1.0, stroke::DEFAULT, (box_r.h() - 2.0).max(1.0)),
                fill: if inner { active } else { muted },
                radius: 0.0,
            });
            ctx.add(Node::Rect {
                rect: Rect::new(box_r.x() + 1.0, my, (box_r.w() - 2.0).max(1.0), stroke::DEFAULT),
                fill: if inner { active } else { muted },
                radius: 0.0,
            });
        })
        .at(self.x, self.y)
        .gap(space::XXS)
        .selected(selected_idx)
        .cursor(self.cursor.clone())
        .on_select(move |idx| {
            if let Some(&p) = BorderPreset::ALL.get(idx) {
                cb(p);
            }
        })
        .render(ctx);
    }
}
