//! Visual presentation studio chrome for `atrium-slides` built on
//! `officina-chrome` (`docs/spec/officina-ui.md` §6.2).
//!
//! Owns:
//! - Cached vector thumbnail drawers for the Visual Slide Layout Picker and
//!   Visual Shape Picker (zero per-frame path re-tessellation).
//! - Mapping between `officina_chrome::ThemePaletteSpec` and
//!   `officina_slides::model::Theme`.
//! - Command Palette entries (`Ctrl+Shift+P`).
//! - Builders for the 5-tab `OfficinaRibbon`, scrollable 3-tab
//!   `InspectorShell` (`Slide | Format | Arrange`), and `28 px`
//!   `ZoomStatusBar`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use officina_chrome::{
    officina_palette, officina_theme_presets, AlignAction, AlignDistributeGrid, AppMark,
    DashPatternPicker, DashStyle, FillMode, FillStrokePanel, FillStrokePopover,
    FontAction, FontCluster, FontFormat, GridSizePopover, InspectorSection, InspectorShell,
    InspectorTab, OfficinaRibbon, PaletteEntry, ParagraphCluster,
    ParagraphFormat, PrimaryCta, QuickAccessBar, RibbonControl, RibbonGroup, RibbonOverflowItem,
    RibbonTab, StatusToggle, StrokeWeightPicker, ThemePaletteCard, ThemePaletteSpec, ZoomAction,
    ZoomStatusBar, INSPECTOR_WIDTH, RIBBON_CONTROL_H, STATUS_BAR_H,
};
use officina_pdf::slides::PrintLayout;
use officina_slides::model::{
    Deck, Fill, Layout, PhKind, Shape, ShapeKind, Slot, Theme, CHROME_DATE, CHROME_FOOTER,
    CHROME_SLIDE_NUM,
};
use officina_slides::resolve::{self, Owner};
use pergola::geom::{Point, Rect as PRect, Size};
use pergola::layout::FlexStyle;
use pergola::node::{Node, TextStyle};
use pergola::popup::Align as PopupAlign;
use pergola::reactive::Mutable;
use pergola::shape::{Paint, PathData, Shape as PShape, Stroke as PStroke};
use pergola::theme::{font, space, type_size, Weight};
use pergola::view::{Ctx, View, Widget};
use pergola::widgets::{
    phosphor, Button, Check, Checkbox, ColorWell, MenuButton, MenuItem, MenuState, PanelButton,
    PickerCard, SegmentItem, Segmented, SplitButton, Stepper, VisualPickerGrid, PANEL_PADDING,
};
use pergola::Color;

use crate::app::{Cmd, Slides, SHAPES};

/// High-level action executed from the `Ctrl+Shift+P` Command Palette.
#[derive(Debug, Clone, PartialEq)]
pub enum PaletteCmd {
    App(Cmd),
    ApplyTheme(usize),
    SlideSize16x9,
    SlideSize4x3,
    InsertTable(usize, usize),
    InsertLink,
    ToggleLock,
    ToggleInspector,
    ToggleRibbon,
    ToggleSlideRail,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    ZoomFit,
}

/// Converts a Pergola sRGB `Color` to a packed `0xRRGGBB` integer.
pub fn pergola_to_rgb(c: Color) -> u32 {
    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    (ch(c.r) << 16) | (ch(c.g) << 8) | ch(c.b)
}

/// Converts a packed `0xRRGGBB` integer (and optional alpha `0..=1`) to a Pergola `Color`.
pub fn rgb_to_pergola(rgb: u32, alpha: f32) -> Color {
    let r = ((rgb >> 16) & 0xFF) as f32 / 255.0;
    let g = ((rgb >> 8) & 0xFF) as f32 / 255.0;
    let b = (rgb & 0xFF) as f32 / 255.0;
    Color::rgba(r, g, b, alpha.clamp(0.0, 1.0))
}

/// Converts a resolved `0xRRGGBBAA` color to a Pergola `Color`.
pub fn rgba_to_pergola(rgba: u32) -> Color {
    let r = ((rgba >> 24) & 0xFF) as f32 / 255.0;
    let g = ((rgba >> 16) & 0xFF) as f32 / 255.0;
    let b = ((rgba >> 8) & 0xFF) as f32 / 255.0;
    let a = (rgba & 0xFF) as f32 / 255.0;
    Color::rgba(r, g, b, a)
}

/// Relative luminance in `[0, 1]` used to choose high-contrast theme ink slots.
fn luminance(c: Color) -> f32 {
    0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b
}

/// Maps an [`officina_chrome::ThemePaletteSpec`] to an [`officina_slides::model::Theme`].
pub fn slide_theme_from_spec(spec: &ThemePaletteSpec) -> Theme {
    let bg_rgb = pergola_to_rgb(spec.background);
    let dark_bg = luminance(spec.background) < 0.42;
    let dk1 = if dark_bg { 0xF8F9FA } else { 0x1A1D24 };
    let lt1 = bg_rgb;
    let dk2 = if dark_bg { 0xCBD5E1 } else { 0x44546A };
    let lt2 = if dark_bg { 0x1D3557 } else { 0xE7E6E6 };
    let sw = |i: usize, fallback: u32| {
        spec.swatches
            .get(i)
            .copied()
            .map(pergola_to_rgb)
            .unwrap_or(fallback)
    };
    let a1 = sw(0, 0x9E6628);
    let a2 = sw(1, 0x0A808C);
    let a3 = sw(2, 0x2B5B84);
    let a4 = sw(3, 0x2E8B57);
    let a5 = sw(4, a2);
    let a6 = sw(5, a3);
    Theme {
        name: spec.name.clone().into(),
        colors: [dk1, lt1, dk2, lt2, a1, a2, a3, a4, a5, a6, a1, a3],
        major: "IBM Plex Sans".into(),
        minor: "IBM Plex Sans".into(),
    }
}

/// Returns the index in [`officina_theme_presets`] matching `theme`, if any.
pub fn active_theme_index(theme: &Theme) -> Option<usize> {
    let presets = officina_theme_presets();
    presets.iter().position(|p| {
        p.name.eq_ignore_ascii_case(&theme.name)
            || (pergola_to_rgb(p.background) == (theme.colors[Slot::Lt1 as usize] & 0xFF_FFFF)
                && p.swatches
                    .first()
                    .is_some_and(|c| pergola_to_rgb(*c) == (theme.colors[Slot::Accent1 as usize] & 0xFF_FFFF)))
    })
}

/// Converts `officina_slides::model::Dash` to `officina_chrome::DashStyle`.
pub fn model_to_dash_style(d: officina_slides::model::Dash) -> DashStyle {
    match d {
        officina_slides::model::Dash::Solid => DashStyle::Solid,
        officina_slides::model::Dash::Dot => DashStyle::Dot,
        officina_slides::model::Dash::Dash => DashStyle::Dash,
        officina_slides::model::Dash::DashDot => DashStyle::DashDot,
        officina_slides::model::Dash::LongDash => DashStyle::LongDash,
    }
}

/// Converts `officina_chrome::DashStyle` to `officina_slides::model::Dash`.
pub fn dash_style_to_model(d: DashStyle) -> officina_slides::model::Dash {
    match d {
        DashStyle::Solid => officina_slides::model::Dash::Solid,
        DashStyle::Dot => officina_slides::model::Dash::Dot,
        DashStyle::Dash => officina_slides::model::Dash::Dash,
        DashStyle::DashDot => officina_slides::model::Dash::DashDot,
        DashStyle::LongDash => officina_slides::model::Dash::LongDash,
    }
}

// ── Cached Vector Shape Previews (0 B/frame re-tessellation) ────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ShapePreviewKey {
    idx: usize,
    x_q: i32,
    y_q: i32,
    w_q: i32,
    h_q: i32,
    stroke_rgba: u32,
    fill_rgba: u32,
}

const SHAPE_CACHE_MAX: usize = 256;

thread_local! {
    static SHAPE_PREVIEW_CACHE: RefCell<HashMap<ShapePreviewKey, Vec<Node>>> =
        RefCell::new(HashMap::new());
}

fn color_key(c: Color) -> u32 {
    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    (ch(c.r) << 24) | (ch(c.g) << 16) | (ch(c.b) << 8) | ch(c.a)
}

fn build_shape_preview_nodes(preset: &str, r: PRect, fill_col: Color, stroke_col: Color) -> Vec<Node> {
    let pad = 6.0;
    let bx = PRect::new(
        r.x() + pad,
        r.y() + pad,
        (r.w() - 2.0 * pad).max(8.0),
        (r.h() - 2.0 * pad).max(8.0),
    );
    let x0 = bx.x();
    let y0 = bx.y();
    let x1 = bx.x() + bx.w();
    let y1 = bx.y() + bx.h();
    let cx = (x0 + x1) * 0.5;
    let cy = (y0 + y1) * 0.5;

    let mut nodes = Vec::with_capacity(4);
    let add_shape = |nodes: &mut Vec<Node>, path: PathData| {
        let sh = PShape::new(path)
            .fill(Paint::Solid(fill_col))
            .stroke(PStroke::new(Paint::Solid(stroke_col), 1.5));
        for fp in sh.fills() {
            nodes.push(Node::Fill(Arc::new(fp)));
        }
    };

    match preset {
        "rect" => {
            nodes.push(Node::Rect { rect: bx, fill: stroke_col, radius: 1.0 });
            nodes.push(Node::Rect {
                rect: PRect::new(x0 + 1.5, y0 + 1.5, (bx.w() - 3.0).max(1.0), (bx.h() - 3.0).max(1.0)),
                fill: fill_col,
                radius: 0.5,
            });
        }
        "roundRect" => {
            nodes.push(Node::Rect { rect: bx, fill: stroke_col, radius: 6.0 });
            nodes.push(Node::Rect {
                rect: PRect::new(x0 + 1.5, y0 + 1.5, (bx.w() - 3.0).max(1.0), (bx.h() - 3.0).max(1.0)),
                fill: fill_col,
                radius: 4.5,
            });
        }
        "ellipse" => {
            add_shape(&mut nodes, PathData::ellipse(Point::new(cx, cy), bx.w() * 0.48, bx.h() * 0.44));
        }
        "triangle" => {
            let p = PathData::new()
                .move_to(cx, y0 + 1.0)
                .line_to(x1 - 1.0, y1 - 1.0)
                .line_to(x0 + 1.0, y1 - 1.0)
                .close();
            add_shape(&mut nodes, p);
        }
        "diamond" => {
            let p = PathData::new()
                .move_to(cx, y0 + 1.0)
                .line_to(x1 - 1.0, cy)
                .line_to(cx, y1 - 1.0)
                .line_to(x0 + 1.0, cy)
                .close();
            add_shape(&mut nodes, p);
        }
        "rightArrow" => {
            let shaft_top = y0 + bx.h() * 0.28;
            let shaft_bot = y1 - bx.h() * 0.28;
            let head_x = x0 + bx.w() * 0.56;
            let p = PathData::new()
                .move_to(x0 + 1.0, shaft_top)
                .line_to(head_x, shaft_top)
                .line_to(head_x, y0 + 2.0)
                .line_to(x1 - 1.0, cy)
                .line_to(head_x, y1 - 2.0)
                .line_to(head_x, shaft_bot)
                .line_to(x0 + 1.0, shaft_bot)
                .close();
            add_shape(&mut nodes, p);
        }
        "star5" => {
            let r_out = bx.w().min(bx.h()) * 0.48;
            let r_in = r_out * 0.42;
            let mut p = PathData::new();
            for i in 0..10 {
                let ang = -std::f32::consts::FRAC_PI_2 + (i as f32) * std::f32::consts::PI / 5.0;
                let rad = if i % 2 == 0 { r_out } else { r_in };
                let px = cx + rad * ang.cos();
                let py = cy + rad * ang.sin();
                if i == 0 {
                    p = p.move_to(px, py);
                } else {
                    p = p.line_to(px, py);
                }
            }
            add_shape(&mut nodes, p.close());
        }
        "line" => {
            nodes.push(Node::Path {
                p0: (x0 + 2.0, y1 - 3.0),
                p1: (x1 - 2.0, y0 + 3.0),
                width: 2.0,
                color: stroke_col,
            });
        }
        "wedgeRectCallout" => {
            let body_bot = y1 - bx.h() * 0.26;
            let p = PathData::new()
                .move_to(x0 + 1.0, y0 + 1.0)
                .line_to(x1 - 1.0, y0 + 1.0)
                .line_to(x1 - 1.0, body_bot)
                .line_to(x0 + bx.w() * 0.48, body_bot)
                .line_to(x0 + bx.w() * 0.24, y1 - 1.0)
                .line_to(x0 + bx.w() * 0.28, body_bot)
                .line_to(x0 + 1.0, body_bot)
                .close();
            add_shape(&mut nodes, p);
        }
        _ => {
            nodes.push(Node::Rect { rect: bx, fill: stroke_col, radius: 2.0 });
        }
    }
    nodes
}

/// Renders a cached mini vector shape thumbnail inside `r`.
pub fn draw_shape_preview(ctx: &mut Ctx, r: PRect, idx: usize) {
    let Some(&(_, preset)) = SHAPES.get(idx) else { return };
    let t = ctx.theme;
    let fill_col = t.accent_bg();
    let stroke_col = t.text_primary();
    let key = ShapePreviewKey {
        idx,
        x_q: (r.x() * 2.0).round() as i32,
        y_q: (r.y() * 2.0).round() as i32,
        w_q: (r.w() * 2.0).round() as i32,
        h_q: (r.h() * 2.0).round() as i32,
        stroke_rgba: color_key(stroke_col),
        fill_rgba: color_key(fill_col),
    };
    let nodes = SHAPE_PREVIEW_CACHE.with(|cell| {
        let mut map = cell.borrow_mut();
        if let Some(cached) = map.get(&key) {
            return cached.clone();
        }
        if map.len() >= SHAPE_CACHE_MAX {
            map.clear();
        }
        let built = build_shape_preview_nodes(preset, r, fill_col, stroke_col);
        map.insert(key, built.clone());
        built
    });
    for nd in nodes {
        ctx.add(nd);
    }
}

/// Snapshot of one slide layout for wireframe thumbnail rendering.
#[derive(Clone)]
pub struct LayoutThumbSpec {
    pub name: String,
    pub kind: String,
    /// Normalized `(x, y, w, h, is_title)` placeholder boxes in `[0, 1]`.
    pub boxes: Vec<(f32, f32, f32, f32, bool)>,
}

/// Extracts normalized placeholder wireframe boxes from a deck's layouts.
pub fn layout_thumb_specs(deck: &Deck) -> Vec<LayoutThumbSpec> {
    let sw = deck.size.0.max(1) as f32;
    let sh = deck.size.1.max(1) as f32;
    deck.layouts
        .iter()
        .map(|l: &Layout| {
            let mut boxes = Vec::new();
            for s in &l.shapes {
                let Some(ph) = s.ph else { continue };
                if ph.kind.chrome_bit() != 0 {
                    continue;
                }
                let f = resolve::resolve(deck, Owner::Layout(l.master), s).frame;
                if f.w <= 0 || f.h <= 0 {
                    continue;
                }
                let is_title = matches!(ph.kind, PhKind::Title | PhKind::CtrTitle);
                boxes.push((
                    (f.x as f32 / sw).clamp(0.0, 0.95),
                    (f.y as f32 / sh).clamp(0.0, 0.95),
                    (f.w as f32 / sw).clamp(0.05, 1.0),
                    (f.h as f32 / sh).clamp(0.05, 1.0),
                    is_title,
                ));
            }
            LayoutThumbSpec {
                name: l.name.to_string(),
                kind: l.kind.to_string(),
                boxes,
            }
        })
        .collect()
}

/// Draws a mini 16:9 slide wireframe preview of a layout inside `r` using pure
/// `Node::Rect` primitives (ultra-low op count, Light & Dark theme aware).
pub fn draw_layout_wireframe(ctx: &mut Ctx, r: PRect, spec: &LayoutThumbSpec) {
    let t = ctx.theme;
    let pad = 4.0;
    let slide_r = PRect::new(
        r.x() + pad,
        r.y() + pad,
        (r.w() - 2.0 * pad).max(12.0),
        (r.h() - 2.0 * pad).max(8.0),
    );
    // Mini slide page background + hairline border.
    ctx.add(Node::Rect {
        rect: slide_r,
        fill: t.border_default(),
        radius: 2.0,
    });
    let inner = PRect::new(
        slide_r.x() + 1.0,
        slide_r.y() + 1.0,
        (slide_r.w() - 2.0).max(4.0),
        (slide_r.h() - 2.0).max(4.0),
    );
    ctx.add(Node::Rect {
        rect: inner,
        fill: t.bg_canvas(),
        radius: 1.0,
    });

    if spec.boxes.is_empty() {
        // Blank layout: subtle centered corner indicator.
        let bw = (inner.w() * 0.28).max(8.0);
        let bh = 2.0;
        ctx.add(Node::Rect {
            rect: PRect::new(
                inner.x() + (inner.w() - bw) * 0.5,
                inner.y() + (inner.h() - bh) * 0.5,
                bw,
                bh,
            ),
            fill: t.border_default(),
            radius: 1.0,
        });
        return;
    }

    for &(nx, ny, nw, nh, is_title) in &spec.boxes {
        let bx = inner.x() + nx * inner.w();
        let by = inner.y() + ny * inner.h();
        let bw = (nw * inner.w()).max(4.0).min(inner.x() + inner.w() - bx);
        let bh = (nh * inner.h()).max(3.0).min(inner.y() + inner.h() - by);
        if bw <= 1.0 || bh <= 1.0 {
            continue;
        }
        let border_col = if is_title { t.accent_mark() } else { t.border_strong() };
        let fill_col = if is_title { t.accent_bg() } else { t.bg_surface() };
        ctx.add(Node::Rect {
            rect: PRect::new(bx, by, bw, bh),
            fill: border_col,
            radius: 1.5,
        });
        if bw > 2.5 && bh > 2.5 {
            ctx.add(Node::Rect {
                rect: PRect::new(bx + 1.0, by + 1.0, bw - 2.0, bh - 2.0),
                fill: fill_col,
                radius: 0.5,
            });
            // Mini wireframe text lines inside the box.
            let line_w = (bw * 0.58).min(bw - 4.0);
            if line_w >= 4.0 && bh >= 6.0 {
                let ly = by + (bh - 2.0) * 0.5;
                ctx.add(Node::Rect {
                    rect: PRect::new(bx + 2.5, ly, line_w, if is_title { 2.5 } else { 1.5 }),
                    fill: if is_title { t.text_secondary() } else { t.border_strong() },
                    radius: 0.5,
                });
            }
        }
    }
}

/// Renders a visual layout thumbnail grid (2 or 3 columns).
pub fn render_layout_picker_grid(
    ctx: &mut Ctx,
    at: Point,
    specs: Vec<LayoutThumbSpec>,
    cols: usize,
    card_size: Size,
    selected: Option<usize>,
    cursor: Mutable<usize>,
    on_pick: impl Fn(usize) + 'static,
) {
    let cards: Vec<PickerCard> = specs
        .iter()
        .map(|s| PickerCard::new().caption(short_layout_name(&s.name)).tooltip(s.name.clone()))
        .collect();
    VisualPickerGrid::new(cards, cols, card_size, move |ctx, r, idx| {
        if let Some(spec) = specs.get(idx) {
            draw_layout_wireframe(ctx, r, spec);
        }
    })
    .at(at.x, at.y)
    .gap(space::XS)
    .selected(selected)
    .cursor(cursor)
    .on_select(on_pick)
    .render(ctx);
}

fn short_layout_name(name: &str) -> String {
    match name {
        "Title and Content" => "Title + Body".into(),
        "Section Header" => "Section".into(),
        "Two Content" => "Two Column".into(),
        other if other.chars().count() > 14 => {
            let mut s: String = other.chars().take(13).collect();
            s.push('…');
            s
        }
        other => other.into(),
    }
}

/// Renders the visual 3×3 Shape Picker grid inside a popover.
pub fn render_shape_picker_grid(
    ctx: &mut Ctx,
    at: Point,
    cursor: Mutable<usize>,
    on_pick: impl Fn(usize) + 'static,
) {
    let cards: Vec<PickerCard> = SHAPES
        .iter()
        .map(|(label, _)| PickerCard::new().caption(short_shape_name(label)).tooltip(*label))
        .collect();
    VisualPickerGrid::new(cards, 3, Size::new(56.0, 40.0), |ctx, r, idx| {
        draw_shape_preview(ctx, r, idx);
    })
    .at(at.x, at.y)
    .gap(space::XS)
    .cursor(cursor)
    .on_select(on_pick)
    .render(ctx);
}

fn short_shape_name(label: &str) -> &'static str {
    match label {
        "Rectangle" => "Rect",
        "Rounded Rectangle" => "Rounded",
        "Ellipse" => "Ellipse",
        "Triangle" => "Triangle",
        "Diamond" => "Diamond",
        "Right Arrow" => "Arrow",
        "Star" => "Star",
        "Line" => "Line",
        "Callout" => "Callout",
        _ => "Shape",
    }
}

/// Computes the exact popover panel size needed for the Visual Layout Grid.
pub fn layout_popover_size(count: usize) -> Size {
    let cols = 3usize.min(count.max(1));
    let cards: Vec<PickerCard> = (0..count.max(1)).map(|_| PickerCard::new().caption("Layout")).collect();
    let g = VisualPickerGrid::new(cards, cols, Size::new(88.0, 50.0), |_, _, _| {})
        .gap(space::XS)
        .grid_size();
    Size::new(g.w + 2.0 * PANEL_PADDING, g.h + 2.0 * PANEL_PADDING)
}

/// Computes the exact popover panel size needed for the Visual Shape Grid.
pub fn shape_popover_size() -> Size {
    let cards: Vec<PickerCard> = SHAPES.iter().map(|(l, _)| PickerCard::new().caption(*l)).collect();
    let g = VisualPickerGrid::new(cards, 3, Size::new(56.0, 40.0), |_, _, _| {})
        .gap(space::XS)
        .grid_size();
    Size::new(g.w + 2.0 * PANEL_PADDING, g.h + 2.0 * PANEL_PADDING)
}

/// Builds the full list of commands surfaced by `Ctrl+Shift+P` Command Palette.
pub fn build_palette_entries(deck: &Deck) -> Vec<PaletteEntry<PaletteCmd>> {
    let mut out = vec![
        // File
        PaletteEntry::new("Open Presentation…", PaletteCmd::App(Cmd::Open))
            .category("File")
            .shortcut("Ctrl+O"),
        PaletteEntry::new("Save", PaletteCmd::App(Cmd::Save))
            .category("File")
            .shortcut("Ctrl+S"),
        PaletteEntry::new("Save As…", PaletteCmd::App(Cmd::SaveAs))
            .category("File")
            .shortcut("Ctrl+Shift+S"),
        PaletteEntry::new("Print Slides…", PaletteCmd::App(Cmd::Print(PrintLayout::Slides)))
            .category("File")
            .shortcut("Ctrl+P"),
        PaletteEntry::new("Print Speaker Notes…", PaletteCmd::App(Cmd::Print(PrintLayout::SpeakerNotes)))
            .category("File"),
        PaletteEntry::new("Print Handout (2 Slides)…", PaletteCmd::App(Cmd::Print(PrintLayout::HandoutTwo)))
            .category("File"),
        PaletteEntry::new("Print Handout (4 Slides)…", PaletteCmd::App(Cmd::Print(PrintLayout::HandoutFour)))
            .category("File"),
        PaletteEntry::new("Print Handout (6 Slides)…", PaletteCmd::App(Cmd::Print(PrintLayout::HandoutSix)))
            .category("File"),
        PaletteEntry::new("Reduce File Size…", PaletteCmd::App(Cmd::Reduce))
            .category("File"),
        PaletteEntry::new("Protect with Password…", PaletteCmd::App(Cmd::PasswordOpen))
            .category("File"),
        // Edit
        PaletteEntry::new("Undo", PaletteCmd::App(Cmd::Undo))
            .category("Edit")
            .shortcut("Ctrl+Z"),
        PaletteEntry::new("Redo", PaletteCmd::App(Cmd::Redo))
            .category("Edit")
            .shortcut("Ctrl+Shift+Z"),
        PaletteEntry::new("Select All Shapes", PaletteCmd::App(Cmd::SelectAll))
            .category("Edit")
            .shortcut("Ctrl+A"),
        PaletteEntry::new("Delete Selected Shape", PaletteCmd::App(Cmd::DeleteShape))
            .category("Edit")
            .shortcut("Del"),
        // Slide
        PaletteEntry::new(
            "New Slide",
            PaletteCmd::App(Cmd::NewSlide(
                deck.layouts.iter().position(|l| &*l.kind == "obj").unwrap_or(0),
            )),
        )
        .category("Slide")
        .shortcut("Ctrl+M"),
        PaletteEntry::new("Duplicate Slide", PaletteCmd::App(Cmd::DuplicateSlide))
            .category("Slide")
            .shortcut("Ctrl+D"),
        PaletteEntry::new("Delete Slide", PaletteCmd::App(Cmd::DeleteSlide))
            .category("Slide"),
        PaletteEntry::new("Move Slide Up", PaletteCmd::App(Cmd::MoveSlideUp))
            .category("Slide")
            .shortcut("Ctrl+Shift+Up"),
        PaletteEntry::new("Move Slide Down", PaletteCmd::App(Cmd::MoveSlideDown))
            .category("Slide")
            .shortcut("Ctrl+Shift+Down"),
        PaletteEntry::new("Hide / Show Slide", PaletteCmd::App(Cmd::ToggleHideSlide))
            .category("Slide"),
        PaletteEntry::new("Toggle Layout Shapes", PaletteCmd::App(Cmd::ToggleHideLayoutShapes))
            .category("Slide"),
        PaletteEntry::new("Reset Placeholders", PaletteCmd::App(Cmd::ResetPlaceholders))
            .category("Slide"),
        PaletteEntry::new("Toggle Slide Numbers", PaletteCmd::App(Cmd::ToggleSlideNumber))
            .category("Slide"),
        PaletteEntry::new("Toggle Footer", PaletteCmd::App(Cmd::ToggleFooter))
            .category("Slide"),
        PaletteEntry::new("Toggle Date", PaletteCmd::App(Cmd::ToggleDate))
            .category("Slide"),
        PaletteEntry::new("Apply Chrome to All Slides", PaletteCmd::App(Cmd::ApplyChromeToAll))
            .category("Slide"),
        // Insert
        PaletteEntry::new("Insert Text Box", PaletteCmd::App(Cmd::TextBox))
            .category("Insert"),
        PaletteEntry::new("Insert Picture…", PaletteCmd::App(Cmd::Picture))
            .category("Insert"),
        PaletteEntry::new("Insert Table (3 × 3)", PaletteCmd::InsertTable(3, 3))
            .category("Insert"),
        PaletteEntry::new("Insert Link", PaletteCmd::InsertLink)
            .category("Insert")
            .shortcut("Ctrl+K"),
        PaletteEntry::new("Toggle Speaker Notes", PaletteCmd::App(Cmd::ToggleNotes))
            .category("Insert"),
        // Arrange
        PaletteEntry::new("Align Left", PaletteCmd::App(Cmd::Align(0)))
            .category("Arrange"),
        PaletteEntry::new("Align Center Horizontally", PaletteCmd::App(Cmd::Align(1)))
            .category("Arrange"),
        PaletteEntry::new("Align Right", PaletteCmd::App(Cmd::Align(2)))
            .category("Arrange"),
        PaletteEntry::new("Align Top", PaletteCmd::App(Cmd::Align(3)))
            .category("Arrange"),
        PaletteEntry::new("Align Middle Vertically", PaletteCmd::App(Cmd::Align(4)))
            .category("Arrange"),
        PaletteEntry::new("Align Bottom", PaletteCmd::App(Cmd::Align(5)))
            .category("Arrange"),
        PaletteEntry::new("Distribute Horizontally", PaletteCmd::App(Cmd::Distribute(true)))
            .category("Arrange"),
        PaletteEntry::new("Distribute Vertically", PaletteCmd::App(Cmd::Distribute(false)))
            .category("Arrange"),
        PaletteEntry::new("Bring Forward", PaletteCmd::App(Cmd::BringForward))
            .category("Arrange")
            .shortcut("Ctrl+]"),
        PaletteEntry::new("Send Backward", PaletteCmd::App(Cmd::SendBackward))
            .category("Arrange")
            .shortcut("Ctrl+["),
        PaletteEntry::new("Bring to Front", PaletteCmd::App(Cmd::BringToFront))
            .category("Arrange")
            .shortcut("Ctrl+Shift+]"),
        PaletteEntry::new("Send to Back", PaletteCmd::App(Cmd::SendToBack))
            .category("Arrange")
            .shortcut("Ctrl+Shift+["),
        PaletteEntry::new("Group Shapes", PaletteCmd::App(Cmd::Group))
            .category("Arrange")
            .shortcut("Ctrl+G"),
        PaletteEntry::new("Ungroup Shapes", PaletteCmd::App(Cmd::Ungroup))
            .category("Arrange")
            .shortcut("Ctrl+Shift+G"),
        PaletteEntry::new("Flip Horizontal", PaletteCmd::App(Cmd::Flip(true)))
            .category("Arrange"),
        PaletteEntry::new("Flip Vertical", PaletteCmd::App(Cmd::Flip(false)))
            .category("Arrange"),
        PaletteEntry::new("Rotate 90° Clockwise", PaletteCmd::App(Cmd::Rotate(5_400_000)))
            .category("Arrange"),
        PaletteEntry::new("Rotate 90° Counter-Clockwise", PaletteCmd::App(Cmd::Rotate(-5_400_000)))
            .category("Arrange"),
        PaletteEntry::new("Lock / Unlock Selection", PaletteCmd::ToggleLock)
            .category("Arrange"),
        PaletteEntry::new("Reset Picture Crop", PaletteCmd::App(Cmd::Crop([0; 4])))
            .category("Arrange"),
        // Design
        PaletteEntry::new("Slide Size: Widescreen 16:9", PaletteCmd::SlideSize16x9)
            .category("Design"),
        PaletteEntry::new("Slide Size: Standard 4:3", PaletteCmd::SlideSize4x3)
            .category("Design"),
        // Slide Show
        PaletteEntry::new("Present from Start", PaletteCmd::App(Cmd::Present(false)))
            .category("Slide Show")
            .shortcut("F5"),
        PaletteEntry::new("Present from Current Slide", PaletteCmd::App(Cmd::Present(true)))
            .category("Slide Show")
            .shortcut("Shift+F5"),
        PaletteEntry::new("Rehearse Timings", PaletteCmd::App(Cmd::Rehearse))
            .category("Slide Show"),
        // View
        PaletteEntry::new("Toggle Inspector", PaletteCmd::ToggleInspector)
            .category("View")
            .shortcut("Ctrl+Alt+I"),
        PaletteEntry::new("Collapse / Expand Ribbon", PaletteCmd::ToggleRibbon)
            .category("View")
            .shortcut("Ctrl+F1"),
        PaletteEntry::new("Toggle Slide Rail", PaletteCmd::ToggleSlideRail)
            .category("View"),
        PaletteEntry::new("Zoom In", PaletteCmd::ZoomIn)
            .category("View")
            .shortcut("Ctrl+="),
        PaletteEntry::new("Zoom Out", PaletteCmd::ZoomOut)
            .category("View")
            .shortcut("Ctrl+-"),
        PaletteEntry::new("Zoom 100% / Fit Slide", PaletteCmd::ZoomReset)
            .category("View")
            .shortcut("Ctrl+0"),
    ];

    for (i, (label, _)) in SHAPES.iter().enumerate() {
        out.push(
            PaletteEntry::new(format!("Insert Shape: {label}"), PaletteCmd::App(Cmd::Shape(i)))
                .category("Insert"),
        );
    }
    for (i, l) in deck.layouts.iter().enumerate() {
        out.push(
            PaletteEntry::new(format!("Apply Layout: {}", l.name), PaletteCmd::App(Cmd::SetLayout(i)))
                .category("Layout"),
        );
    }
    for (i, preset) in officina_theme_presets().iter().enumerate() {
        out.push(
            PaletteEntry::new(format!("Apply Theme: {}", preset.name), PaletteCmd::ApplyTheme(i))
                .category("Design"),
        );
    }
    out
}

/// Snapshot of slide & selection state read once per frame for chrome rendering.
pub struct ChromeSnapshot {
    pub name: String,
    pub dirty: bool,
    pub status: String,
    pub slide_count: usize,
    pub current: usize,
    pub can_undo: bool,
    pub undo_label: Option<String>,
    pub can_redo: bool,
    pub layout_specs: Vec<LayoutThumbSpec>,
    pub current_layout_idx: Option<usize>,
    pub default_new_layout: usize,
    pub slide_hidden: bool,
    pub hide_layout_shapes: bool,
    pub show_slide_num: bool,
    pub show_footer: bool,
    pub show_date: bool,
    pub is_widescreen: bool,
    pub active_theme: Option<usize>,
    pub slide_bg_color: Option<Color>,
    pub slide_bg_mode: FillMode,
    pub font_format: FontFormat,
    pub para_format: ParagraphFormat,
    pub has_selection: bool,
    pub multi_selection: bool,
    pub selection_locked: bool,
    pub shape_fill_color: Option<Color>,
    pub shape_fill_mode: FillMode,
    pub shape_stroke_color: Option<Color>,
    pub shape_stroke_weight_pt: f32,
    pub shape_stroke_dash: DashStyle,
    pub geom_pt: Option<(f64, f64, f64, f64, f64)>, // x, y, w, h, rot_deg
}

/// Extracts a consistent per-frame [`ChromeSnapshot`] from `slides`.
pub fn snapshot(slides: &Slides) -> ChromeSnapshot {
    let mut d = slides.doc.borrow_mut();
    let cur = d.current;
    let slide_count = d.deck.slide_count();
    let name = d.name.clone();
    let dirty = d.dirty;
    let status = d.status.clone();
    let can_undo = d.history.can_undo();
    let undo_label = d.history.undo_label().map(|s| s.to_string());
    let can_redo = d.history.can_redo();
    let layout_specs = layout_thumb_specs(&d.deck);
    let default_new_layout = d
        .deck
        .layouts
        .iter()
        .position(|l| &*l.kind == "obj")
        .unwrap_or(0);
    let (sw, sh) = d.deck.size;
    let is_widescreen = (sw as f64 / sh.max(1) as f64) > 1.5;
    let active_theme = active_theme_index(&d.deck.theme);
    let theme_clone = d.deck.theme.clone();

    let (
        current_layout_idx,
        slide_hidden,
        hide_layout_shapes,
        show_slide_num,
        show_footer,
        show_date,
        slide_bg_color,
        slide_bg_mode,
        sel_shape_cloned,
        owner_opt,
    ) = if let Ok(s) = d.deck.slide(cur) {
        let s_clone = s.clone();
        let lid = s_clone.layout;
        let lidx = d.deck.layouts.iter().position(|l| l.id == lid);
        let is_on = |b: u8| (s_clone.chrome_show & b) != 0 && (s_clone.chrome_hide & b) == 0;
        let (bg_col, bg_mode) = extract_fill_ui(&theme_clone, s_clone.background.as_ref());
        let sel_id = slides.sel.borrow().shape;
        let sel_sh = sel_id.and_then(|id| officina_slides::model::find(&s_clone.shapes, id).cloned());
        (
            lidx,
            s_clone.hidden,
            s_clone.hide_layout_shapes,
            is_on(CHROME_SLIDE_NUM),
            is_on(CHROME_FOOTER),
            is_on(CHROME_DATE),
            bg_col,
            bg_mode,
            sel_sh,
            Some(Owner::Slide(lid)),
        )
    } else {
        (None, false, false, false, false, false, None, FillMode::Solid, None, None)
    };

    let chosen = slides.sel.borrow().all();
    let has_selection = !chosen.is_empty();
    let multi_selection = chosen.len() > 1;
    let selection_locked = slides.is_selection_locked();

    let (shape_fill_color, shape_fill_mode, shape_stroke_color, shape_stroke_weight_pt, shape_stroke_dash, geom_pt) =
        if let (Some(sh), Some(owner)) = (&sel_shape_cloned, owner_opt) {
            let resolved = resolve::resolve(&d.deck, owner, sh);
            let (fc, fm) = extract_fill_ui(&theme_clone, Some(&resolved.fill));
            let sc = resolved
                .line
                .color
                .as_ref()
                .map(|c| rgba_to_pergola(resolve::color(&theme_clone, c)));
            let sw_pt = (resolved.line.width as f32 / officina_slides::EMU_PER_PT as f32)
                .clamp(0.5, 12.0);
            let dash = model_to_dash_style(resolved.line.dash);
            let pt = officina_slides::EMU_PER_PT as f64;
            let f = resolved.frame;
            let rot_deg = (resolved.rot as f64 / 60_000.0).rem_euclid(360.0);
            (
                fc,
                fm,
                sc,
                sw_pt,
                dash,
                Some((
                    f.x as f64 / pt,
                    f.y as f64 / pt,
                    f.w as f64 / pt,
                    f.h as f64 / pt,
                    rot_deg,
                )),
            )
        } else {
            (None, FillMode::Solid, None, 1.5, DashStyle::Solid, None)
        };

    drop(d);
    let font_format = slides.current_font_format();
    let para_format = slides.current_paragraph_format();

    ChromeSnapshot {
        name,
        dirty,
        status,
        slide_count,
        current: cur,
        can_undo,
        undo_label,
        can_redo,
        layout_specs,
        current_layout_idx,
        default_new_layout,
        slide_hidden,
        hide_layout_shapes,
        show_slide_num,
        show_footer,
        show_date,
        is_widescreen,
        active_theme,
        slide_bg_color,
        slide_bg_mode,
        font_format,
        para_format,
        has_selection,
        multi_selection,
        selection_locked,
        shape_fill_color,
        shape_fill_mode,
        shape_stroke_color,
        shape_stroke_weight_pt,
        shape_stroke_dash,
        geom_pt,
    }
}

fn extract_fill_ui(theme: &Theme, fill: Option<&Fill>) -> (Option<Color>, FillMode) {
    match fill {
        None | Some(Fill::None) => (None, FillMode::None),
        Some(Fill::Solid(c)) => (Some(rgba_to_pergola(resolve::color(theme, c))), FillMode::Solid),
        Some(Fill::Gradient { stops, radial, .. }) => {
            let col = stops
                .first()
                .map(|s| rgba_to_pergola(resolve::color(theme, &s.color)));
            (col, if *radial { FillMode::Radial } else { FillMode::Linear })
        }
        Some(Fill::Picture(_)) => (None, FillMode::Solid),
    }
}

/// Renders the 5-tab `OfficinaRibbon` (`Format | Insert | Theme | Arrange | Deck`).
pub fn render_ribbon(slides: &Slides, ctx: &mut Ctx, w: f32, snap: &ChromeSnapshot) {
    let qa = QuickAccessBar::new()
        .open(slides.cmd_cb(Cmd::Open))
        .save(snap.dirty, slides.cmd_cb(Cmd::Save))
        .save_as(slides.cmd_cb(Cmd::SaveAs))
        .undo(snap.can_undo, snap.undo_label.as_deref(), slides.cmd_cb(Cmd::Undo))
        .redo(snap.can_redo, slides.cmd_cb(Cmd::Redo));

    let tabs = vec![
        build_home_tab(slides, snap),
        build_insert_tab(slides, snap),
        build_design_tab(slides, snap),
        build_arrange_tab(slides, snap),
        build_slideshow_tab(slides, snap),
    ];

    let pal_state = slides.palette_state.clone();
    let rev_pal = slides.rev.clone();
    let insp_state = slides.inspector_state.clone();
    let rev_insp = slides.rev.clone();
    let insp_open = insp_state.is_open();

    let present_cta = PrimaryCta::new("Present", Some(phosphor::PLAY), slides.cmd_cb(Cmd::Present(false)))
        .tooltip("Present from Start  F5");

    OfficinaRibbon::new(slides.ribbon_state.clone(), w, tabs)
        .app_mark(AppMark {
            icon: phosphor::PRESENTATION_CHART,
            label: "Officina Slides",
        })
        .quick_access(qa)
        .title(snap.name.clone(), snap.dirty)
        .on_command_palette(move || {
            pal_state.open();
            rev_pal.set(rev_pal.get().wrapping_add(1));
        })
        .inspector_toggle(insp_open, move || {
            insp_state.toggle();
            rev_insp.set(rev_insp.get().wrapping_add(1));
        })
        .primary_cta(present_cta)
        .render(ctx);
}

fn panel_lead_width(label: &str, lead: char, h: f32) -> f32 {
    PanelButton::new(label, Mutable::new(MenuState::default()), Size::new(1.0, 1.0), |_, _| {})
        .lead(lead)
        .height(h)
        .natural_width()
}

fn panel_icon_width(label: &str, icon: char, icon_sz: f32, h: f32) -> f32 {
    PanelButton::new(label, Mutable::new(MenuState::default()), Size::new(1.0, 1.0), |_, _| {})
        .icon(icon, icon_sz, None)
        .height(h)
        .natural_width()
}

fn menu_lead_width(label: &str, lead: char, h: f32) -> f32 {
    MenuButton::new(label, Mutable::new(MenuState::default()), Vec::new(), |_| {})
        .lead(lead)
        .height(h)
        .natural_width()
}

fn truncate_menu_label(label: &str, max_w: f32, h: f32) -> String {
    let fits = |cand: &str| {
        MenuButton::new(cand, Mutable::new(MenuState::default()), Vec::new(), |_| {})
            .width(max_w)
            .height(h)
            .natural_width()
            <= max_w + 0.5
    };
    if fits(label) {
        return label.to_string();
    }
    let mut out = String::new();
    for ch in label.chars() {
        out.push(ch);
        let cand = format!("{out}…");
        if !fits(&cand) {
            out.pop();
            break;
        }
    }
    if out.is_empty() {
        "…".to_string()
    } else {
        format!("{out}…")
    }
}

fn build_home_tab(slides: &Slides, snap: &ChromeSnapshot) -> RibbonTab {
    // Group 1: + Slide SplitButton (Visual Layout Thumbnail Grid) + Duplicate + Delete
    let new_layout = snap.default_new_layout;
    let layout_specs = snap.layout_specs.clone();
    let cur_layout = snap.current_layout_idx;
    let layout_menu = slides.layout_menu.clone();
    let layout_cursor = slides.layout_cursor.clone();
    let me_slide = slides.clone();
    let slide_panel_sz = layout_popover_size(layout_specs.len());
    let slide_btn_w = SplitButton::panel(
        "Slide",
        Mutable::new(MenuState::default()),
        slide_panel_sz,
        || {},
        |_, _| {},
    )
    .icon(phosphor::PLUS)
    .icon_size(16.0)
    .show_label(true)
    .height(RIBBON_CONTROL_H)
    .natural_size()
    .w;
    let g_slides_w = slide_btn_w + 2.0 * (RIBBON_CONTROL_H + space::XXS);
    let g_slides = RibbonGroup::custom("slides", g_slides_w, move |ctx, r| {
        let mut x = r.x();
        let specs = layout_specs.clone();
        let lm = layout_menu.clone();
        let lm_close = layout_menu.clone();
        let cur_l = cur_layout;
        let lcur = layout_cursor.clone();
        let me_pri = me_slide.clone();
        let me_pick = me_slide.clone();
        let split = SplitButton::panel(
            "Slide",
            lm,
            slide_panel_sz,
            move || {
                me_pri.run_cmd(Cmd::NewSlide(new_layout));
            },
            move |ctx, inner| {
                let cols = 3usize.min(specs.len().max(1));
                let lm2 = lm_close.clone();
                let me2 = me_pick.clone();
                render_layout_picker_grid(
                    ctx,
                    Point::new(inner.x(), inner.y()),
                    specs.clone(),
                    cols,
                    Size::new(88.0, 50.0),
                    cur_l,
                    lcur.clone(),
                    move |idx| {
                        lm2.set(MenuState::default());
                        me2.run_cmd(Cmd::NewSlide(idx));
                    },
                );
            },
        )
        .icon(phosphor::PLUS)
        .icon_size(16.0)
        .show_label(true)
        .at(x, r.y())
        .width(slide_btn_w)
        .height(r.h())
        .tooltip("New Slide (click) / Choose Layout (arrow)  Ctrl+M");
        split.render(ctx);
        x += slide_btn_w + space::XXS;

        Button::ghost("Duplicate Slide")
            .icon(phosphor::COPY)
            .icon_size(16.0)
            .at(x, r.y())
            .width(RIBBON_CONTROL_H)
            .height(r.h())
            .tooltip("Duplicate Slide  Ctrl+D")
            .on_click(me_slide.cmd_cb(Cmd::DuplicateSlide))
            .render(ctx);
        x += RIBBON_CONTROL_H + space::XXS;

        Button::ghost("Delete Slide")
            .icon(phosphor::TRASH_SIMPLE)
            .icon_size(16.0)
            .at(x, r.y())
            .width(RIBBON_CONTROL_H)
            .height(r.h())
            .tooltip("Delete Slide")
            .on_click(me_slide.cmd_cb(Cmd::DeleteSlide))
            .render(ctx);
    })
    .priority(4)
    .overflow_items(vec![
        RibbonOverflowItem::new("New Slide", slides.cmd_cb(Cmd::NewSlide(new_layout))).shortcut("Ctrl+M"),
        RibbonOverflowItem::new("Duplicate Slide", slides.cmd_cb(Cmd::DuplicateSlide)).shortcut("Ctrl+D"),
        RibbonOverflowItem::new("Delete Slide", slides.cmd_cb(Cmd::DeleteSlide)),
    ]);

    // Group 2: FontCluster (Family, Size Stepper, B I U S, Text ColorWell)
    let ff = snap.font_format.clone();
    let fstate = slides.font_cluster.clone();
    let me_font = slides.clone();
    let font_w = FontCluster::new(ff.clone(), fstate.clone(), |_| {})
        .family_width(104.0)
        .show_highlight(false)
        .natural_width();
    let g_font = RibbonGroup::custom("font", font_w, move |ctx, r| {
        let me = me_font.clone();
        FontCluster::new(ff.clone(), fstate.clone(), move |act| {
            me.apply_font_action(act);
        })
        .at(r.x(), r.y())
        .height(r.h())
        .family_width(104.0)
        .show_highlight(false)
        .render(ctx);
    })
    .priority(3)
    .overflow_items(vec![
        RibbonOverflowItem::new("Bold", slides.cmd_cb(Cmd::ToggleBold)).shortcut("Ctrl+B"),
        RibbonOverflowItem::new("Italic", slides.cmd_cb(Cmd::ToggleItalic)).shortcut("Ctrl+I"),
        RibbonOverflowItem::new("Underline", slides.cmd_cb(Cmd::ToggleUnderline)).shortcut("Ctrl+U"),
    ]);

    // Group 3: ParagraphCluster (Align + Bullets/Numbered)
    let pf = snap.para_format;
    let pstate = slides.para_cluster.clone();
    let me_para = slides.clone();
    let para_w = ParagraphCluster::new(pf, pstate.clone(), |_| {})
        .show_justify(false)
        .show_spacing_indent(false)
        .natural_width();
    let g_para = RibbonGroup::custom("para", para_w, move |ctx, r| {
        let me = me_para.clone();
        ParagraphCluster::new(pf, pstate.clone(), move |act| {
            me.apply_paragraph_action(act);
        })
        .at(r.x(), r.y())
        .height(r.h())
        .show_justify(false)
        .show_spacing_indent(false)
        .render(ctx);
    })
    .priority(2);

    // Group 4: Quick Shape + Fill & Stroke ColorWells
    let fill_col = snap.shape_fill_color;
    let stroke_col = snap.shape_stroke_color;
    let has_sel = snap.has_selection;
    let shape_menu = slides.home_shape_menu.clone();
    let shape_cursor = slides.shape_cursor.clone();
    let fill_menu = slides.quick_fill_menu.clone();
    let stroke_menu = slides.quick_stroke_menu.clone();
    let me_qs = slides.clone();
    let shape_sz = shape_popover_size();
    let qshape_w = panel_icon_width("Shape", phosphor::SHAPES, 16.0, RIBBON_CONTROL_H);
    let well_w = ColorWell::split(
        phosphor::PAINT_BUCKET,
        fill_col,
        Mutable::new(MenuState::default()),
        Vec::new(),
        || {},
        |_| {},
    )
    .icon_size(16.0)
    .natural_size()
    .w;
    let g_draw_w = qshape_w + space::XXS + well_w + space::XXS + well_w;
    let g_draw = RibbonGroup::custom("quick_draw", g_draw_w, move |ctx, r| {
        let mut x = r.x();
        let sm = shape_menu.clone();
        let sm_close = shape_menu.clone();
        let sc = shape_cursor.clone();
        let me_sh = me_qs.clone();
        PanelButton::new("Shape", sm, shape_sz, move |ctx, inner| {
            let sm2 = sm_close.clone();
            let me2 = me_sh.clone();
            render_shape_picker_grid(ctx, Point::new(inner.x(), inner.y()), sc.clone(), move |idx| {
                sm2.set(MenuState::default());
                me2.run_cmd(Cmd::Shape(idx));
            });
        })
        .icon(phosphor::SHAPES, 16.0, None)
        .at(x, r.y())
        .width(qshape_w)
        .height(r.h())
        .align(PopupAlign::Start)
        .tooltip("Insert Shape")
        .render(ctx);
        x += qshape_w + space::XXS;

        let me_f1 = me_qs.clone();
        let me_f2 = me_qs.clone();
        let fw = ColorWell::split(
            phosphor::PAINT_BUCKET,
            fill_col,
            fill_menu.clone(),
            officina_palette(),
            move || me_f1.set_shape_fill(fill_col, FillMode::Solid, 1.0),
            move |c| me_f2.set_shape_fill(c, if c.is_some() { FillMode::Solid } else { FillMode::None }, 1.0),
        )
        .at(x, r.y())
        .icon_size(16.0)
        .enabled(has_sel)
        .tooltip("Shape Fill Color");
        let fww = fw.natural_size().w;
        fw.render(ctx);
        x += fww + space::XXS;

        let me_s1 = me_qs.clone();
        let me_s2 = me_qs.clone();
        ColorWell::split(
            phosphor::PEN_NIB,
            stroke_col,
            stroke_menu.clone(),
            officina_palette(),
            move || me_s1.set_shape_stroke_color(stroke_col),
            move |c| me_s2.set_shape_stroke_color(c),
        )
        .at(x, r.y())
        .icon_size(16.0)
        .enabled(has_sel)
        .tooltip("Shape Outline Color")
        .render(ctx);
    })
    .priority(1)
    .overflow_items(vec![
        RibbonOverflowItem::new("Insert Rectangle", slides.cmd_cb(Cmd::Shape(0))),
        RibbonOverflowItem::new("Insert Ellipse", slides.cmd_cb(Cmd::Shape(2))),
    ]);

    RibbonTab::new("Format", vec![g_slides, g_font, g_para, g_draw])
}

fn build_insert_tab(slides: &Slides, snap: &ChromeSnapshot) -> RibbonTab {
    let g_text = RibbonGroup::controls(
        "insert_text",
        vec![RibbonControl::icon_label(
            "Text Box",
            phosphor::TEXTBOX,
            "Insert Text Box",
            slides.cmd_cb(Cmd::TextBox),
        )],
    )
    .priority(4);

    // Visual Shape Picker (PanelButton + VisualPickerGrid)
    let sm = slides.shape_menu.clone();
    let sc = slides.shape_cursor.clone();
    let me_sh = slides.clone();
    let shape_sz = shape_popover_size();
    let shape_btn_w = panel_lead_width("Shape", phosphor::SHAPES, RIBBON_CONTROL_H);
    let g_shapes = RibbonGroup::custom("insert_shape", shape_btn_w, move |ctx, r| {
        let sm_close = sm.clone();
        let me2 = me_sh.clone();
        let sc2 = sc.clone();
        PanelButton::new("Shape", sm.clone(), shape_sz, move |ctx, inner| {
            let sm3 = sm_close.clone();
            let me3 = me2.clone();
            render_shape_picker_grid(ctx, Point::new(inner.x(), inner.y()), sc2.clone(), move |idx| {
                sm3.set(MenuState::default());
                me3.run_cmd(Cmd::Shape(idx));
            });
        })
        .lead(phosphor::SHAPES)
        .at(r.x(), r.y())
        .width(shape_btn_w)
        .height(r.h())
        .align(PopupAlign::Start)
        .tooltip("Insert Shape (Visual Gallery)")
        .render(ctx);
    })
    .priority(4)
    .overflow_items(
        SHAPES
            .iter()
            .enumerate()
            .map(|(i, (label, _))| RibbonOverflowItem::new(format!("Shape: {label}"), slides.cmd_cb(Cmd::Shape(i))))
            .collect(),
    );

    // Picture + Table (GridSizePopover R×C picker)
    let tbl_open = slides.table_menu.clone();
    let tbl_grid = slides.table_grid.clone();
    let me_tbl = slides.clone();
    let pic_btn_w = 94.0_f32;
    let tbl_btn_w = panel_icon_width("Table", phosphor::TABLE, 16.0, RIBBON_CONTROL_H);
    let g_media_w = pic_btn_w + space::XXS + tbl_btn_w;
    let g_media = RibbonGroup::custom("insert_media", g_media_w, move |ctx, r| {
        let mut x = r.x();
        Button::ghost("Picture…")
            .lead(phosphor::IMAGE)
            .icon_size(16.0)
            .at(x, r.y())
            .width(pic_btn_w)
            .height(r.h())
            .tooltip("Insert Picture…")
            .on_click(me_tbl.cmd_cb(Cmd::Picture))
            .render(ctx);
        x += pic_btn_w + space::XXS;

        let me_t = me_tbl.clone();
        GridSizePopover::new("Table", tbl_open.clone(), tbl_grid.clone(), move |cols, rows| {
            me_t.insert_table(cols, rows);
        })
        .dimensions(6, 5)
        .at(x, r.y())
        .icon(phosphor::TABLE, 16.0)
        .tooltip("Insert Table (Columns × Rows)")
        .render(ctx);
    })
    .priority(3)
    .overflow_items(vec![
        RibbonOverflowItem::new("Insert Picture…", slides.cmd_cb(Cmd::Picture)),
        RibbonOverflowItem::new("Insert 3 × 3 Table", slides.cmd_cb(Cmd::InsertTable(3, 3))),
    ]);

    // Link + Speaker Notes
    let notes_open = slides.notes_open();
    let g_extras = RibbonGroup::controls(
        "insert_extras",
        vec![
            RibbonControl::icon_label(
                "Link",
                phosphor::LINK,
                "Insert Hyperlink  Ctrl+K",
                slides.cmd_cb(Cmd::InsertLink),
            )
            .shortcut("Ctrl+K"),
            RibbonControl::icon_label(
                "Notes",
                phosphor::NOTE_PENCIL,
                "Toggle Speaker Notes",
                slides.cmd_cb(Cmd::ToggleNotes),
            )
            .active(notes_open),
        ],
    )
    .priority(2);

    let _ = snap;
    RibbonTab::new("Insert", vec![g_text, g_shapes, g_media, g_extras])
}

fn build_design_tab(slides: &Slides, snap: &ChromeSnapshot) -> RibbonTab {
    // Group 1: Visual Theme Palette Cards (3 inline chips + "Themes ▾" full 6-card gallery)
    let presets = officina_theme_presets();
    let active_idx = snap.active_theme;
    let theme_menu = slides.theme_menu.clone();
    let me_theme = slides.clone();
    let chip_widths: Vec<f32> = presets.iter().take(3).map(|p| ThemePaletteCard::chip(p.clone()).natural_width()).collect();
    let themes_btn_w = panel_lead_width("Themes", phosphor::SWATCHES, RIBBON_CONTROL_H);
    let chips_w: f32 = chip_widths.iter().sum::<f32>() + space::XXS * 3.0 + themes_btn_w;
    let g_themes = RibbonGroup::custom("design_themes", chips_w, move |ctx, r| {
        let mut x = r.x();
        for (idx, (spec, &cw)) in presets.iter().take(3).zip(&chip_widths).enumerate() {
            let me = me_theme.clone();
            ThemePaletteCard::chip(spec.clone())
                .at(x, r.y())
                .width(cw)
                .height(r.h())
                .selected(active_idx == Some(idx))
                .tooltip(format!("Apply theme “{}”", spec.name))
                .on_click(move || me.apply_theme_preset(idx))
                .render(ctx);
            x += cw + space::XXS;
        }
        let all_presets = presets.clone();
        let tm_close = theme_menu.clone();
        let me_gal = me_theme.clone();
        let panel_sz = Size::new(
            2.0 * 116.0 + space::XS + 2.0 * PANEL_PADDING,
            3.0 * 64.0 + 2.0 * space::XS + 2.0 * PANEL_PADDING,
        );
        PanelButton::new("Themes", theme_menu.clone(), panel_sz, move |ctx, inner| {
            for (idx, spec) in all_presets.iter().enumerate() {
                let col = idx % 2;
                let row = idx / 2;
                let cx = inner.x() + col as f32 * (116.0 + space::XS);
                let cy = inner.y() + row as f32 * (64.0 + space::XS);
                let me = me_gal.clone();
                let tm = tm_close.clone();
                ThemePaletteCard::card(spec.clone())
                    .at(cx, cy)
                    .width(116.0)
                    .height(64.0)
                    .selected(active_idx == Some(idx))
                    .on_click(move || {
                        tm.set(MenuState::default());
                        me.apply_theme_preset(idx);
                    })
                    .render(ctx);
            }
        })
        .lead(phosphor::SWATCHES)
        .at(x, r.y())
        .width(themes_btn_w)
        .height(r.h())
        .align(PopupAlign::Start)
        .tooltip("All Presentation Themes")
        .render(ctx);
    })
    .priority(4)
    .overflow_items(
        officina_theme_presets()
            .into_iter()
            .enumerate()
            .map(|(i, p)| {
                RibbonOverflowItem::new(format!("Theme: {}", p.name), slides.cmd_cb(Cmd::ApplyTheme(i)))
            })
            .collect(),
    );

    // Group 2: Slide Background FillStrokePopover
    let bg_col = snap.slide_bg_color;
    let bg_mode = snap.slide_bg_mode;
    let bg_state = slides.bg_fill_state.clone();
    let me_bg = slides.clone();
    let bg_btn_w = panel_lead_width("Background", phosphor::PAINT_BUCKET, RIBBON_CONTROL_H);
    let g_bg = RibbonGroup::custom("design_bg", bg_btn_w, move |ctx, r| {
        let me_c = me_bg.clone();
        let me_o = me_bg.clone();
        let me_m = me_bg.clone();
        let st_c = bg_state.clone();
        let st_m = bg_state.clone();
        FillStrokePopover::new("Background", bg_col, bg_state.clone(), move |c| {
            let op = st_c.opacity.get() as f32;
            let mode = if c.is_none() {
                FillMode::None
            } else {
                FillMode::from_tab_index(st_c.mode_tab.get())
            };
            me_c.set_slide_background(c, mode, op);
        })
        .mode(bg_mode)
        .lead(phosphor::PAINT_BUCKET)
        .at(r.x(), r.y())
        .width(bg_btn_w)
        .height(r.h())
        .tooltip("Slide Background Fill")
        .on_opacity(move |op| {
            me_o.set_slide_background_opacity(op);
        })
        .on_mode(move |mode| {
            let op = st_m.opacity.get() as f32;
            me_m.set_slide_background(bg_col, mode, op);
        })
        .render(ctx);
    })
    .priority(3);

    // Group 3: Slide Size (16:9 | 4:3)
    let wide = snap.is_widescreen;
    let me_sz = slides.clone();
    let g_size = RibbonGroup::custom("design_size", 94.0, move |ctx, r| {
        let me = me_sz.clone();
        Segmented::items(
            Mutable::new(if wide { 0 } else { 1 }),
            vec![
                SegmentItem::label("16:9").tooltip("Widescreen 16:9"),
                SegmentItem::label("4:3").tooltip("Standard 4:3"),
            ],
        )
        .at(r.x(), r.y())
        .width(94.0)
        .height(r.h())
        .on_change(move |idx| {
            if idx == 0 {
                me.set_slide_size(12_192_000, 6_858_000);
            } else {
                me.set_slide_size(9_144_000, 6_858_000);
            }
        })
        .render(ctx);
    })
    .priority(2);

    // Group 4: Slide Chrome & Master toggles
    let g_chrome = RibbonGroup::controls(
        "design_chrome",
        vec![
            RibbonControl::icon(
                "Slide Numbers",
                phosphor::HASH,
                "Toggle Slide Numbers",
                slides.cmd_cb(Cmd::ToggleSlideNumber),
            )
            .active(snap.show_slide_num),
            RibbonControl::icon(
                "Footer",
                phosphor::ROWS,
                "Toggle Slide Footer",
                slides.cmd_cb(Cmd::ToggleFooter),
            )
            .active(snap.show_footer),
            RibbonControl::icon(
                "Date",
                phosphor::CLOCK,
                "Toggle Slide Date",
                slides.cmd_cb(Cmd::ToggleDate),
            )
            .active(snap.show_date),
            RibbonControl::icon(
                "Hide Slide",
                phosphor::EYE_SLASH,
                "Hide / Show Slide in Presentation",
                slides.cmd_cb(Cmd::ToggleHideSlide),
            )
            .active(snap.slide_hidden),
            RibbonControl::icon(
                "Hide Layout Shapes",
                phosphor::STACK_SIMPLE,
                "Toggle Master/Layout Shapes",
                slides.cmd_cb(Cmd::ToggleHideLayoutShapes),
            )
            .active(snap.hide_layout_shapes),
            RibbonControl::icon_label(
                "Apply All",
                phosphor::CHECK_CIRCLE,
                "Apply Slide Numbers & Footer to All Slides",
                slides.cmd_cb(Cmd::ApplyChromeToAll),
            ),
        ],
    )
    .priority(1);

    RibbonTab::new("Theme", vec![g_themes, g_bg, g_size, g_chrome])
}

fn build_arrange_tab(slides: &Slides, snap: &ChromeSnapshot) -> RibbonTab {
    let has_sel = snap.has_selection;
    let multi = snap.multi_selection;

    // Group 1: AlignDistributeGrid Popover (replaces the flat 21-item Arrange menu!)
    let align_menu = slides.align_menu.clone();
    let me_align = slides.clone();
    let grid_sz = AlignDistributeGrid::new(|_| {}).natural_size();
    let align_panel_sz = Size::new(
        grid_sz.w + 2.0 * PANEL_PADDING,
        grid_sz.h + 2.0 * PANEL_PADDING,
    );
    let align_btn_w = panel_lead_width("Align", phosphor::ALIGN_LEFT, RIBBON_CONTROL_H);
    let g_align = RibbonGroup::custom("arrange_align", align_btn_w, move |ctx, r| {
        let am_close = align_menu.clone();
        let me2 = me_align.clone();
        PanelButton::new("Align", align_menu.clone(), align_panel_sz, move |ctx, inner| {
            let am3 = am_close.clone();
            let me3 = me2.clone();
            AlignDistributeGrid::new(move |act| {
                am3.set(MenuState::default());
                me3.apply_align_action(act);
            })
            .at(inner.x(), inner.y())
            .enabled(has_sel)
            .render(ctx);
        })
        .lead(phosphor::ALIGN_LEFT)
        .at(r.x(), r.y())
        .width(align_btn_w)
        .height(r.h())
        .align(PopupAlign::Start)
        .tooltip("Align & Distribute Objects")
        .render(ctx);
    })
    .priority(4)
    .overflow_items(vec![
        RibbonOverflowItem::new("Align Left", slides.cmd_cb(Cmd::Align(0))),
        RibbonOverflowItem::new("Align Center", slides.cmd_cb(Cmd::Align(1))),
        RibbonOverflowItem::new("Align Right", slides.cmd_cb(Cmd::Align(2))),
        RibbonOverflowItem::new("Align Top", slides.cmd_cb(Cmd::Align(3))),
        RibbonOverflowItem::new("Align Middle", slides.cmd_cb(Cmd::Align(4))),
        RibbonOverflowItem::new("Align Bottom", slides.cmd_cb(Cmd::Align(5))),
        RibbonOverflowItem::new("Distribute Horizontally", slides.cmd_cb(Cmd::Distribute(true))),
        RibbonOverflowItem::new("Distribute Vertically", slides.cmd_cb(Cmd::Distribute(false))),
    ]);

    // Group 2: Group / Ungroup
    let g_group = RibbonGroup::controls(
        "arrange_group",
        vec![
            RibbonControl::icon_label(
                "Group",
                phosphor::SELECTION_PLUS,
                "Group Selected Shapes  Ctrl+G",
                slides.cmd_cb(Cmd::Group),
            )
            .enabled(multi)
            .shortcut("Ctrl+G"),
            RibbonControl::icon_label(
                "Ungroup",
                phosphor::SELECTION_SLASH,
                "Ungroup Selected Group  Ctrl+Shift+G",
                slides.cmd_cb(Cmd::Ungroup),
            )
            .enabled(has_sel)
            .shortcut("Ctrl+Shift+G"),
        ],
    )
    .priority(3);

    // Group 3: Z-order 4-icon strip (Front / Forward / Backward / Back)
    let g_order = RibbonGroup::controls(
        "arrange_order",
        vec![
            RibbonControl::icon(
                "Bring to Front",
                phosphor::SELECTION_FOREGROUND,
                "Bring to Front  Ctrl+Shift+]",
                slides.cmd_cb(Cmd::BringToFront),
            )
            .enabled(has_sel)
            .shortcut("Ctrl+Shift+]"),
            RibbonControl::icon(
                "Bring Forward",
                phosphor::ARROW_UP,
                "Bring Forward  Ctrl+]",
                slides.cmd_cb(Cmd::BringForward),
            )
            .enabled(has_sel)
            .shortcut("Ctrl+]"),
            RibbonControl::icon(
                "Send Backward",
                phosphor::ARROW_DOWN,
                "Send Backward  Ctrl+[",
                slides.cmd_cb(Cmd::SendBackward),
            )
            .enabled(has_sel)
            .shortcut("Ctrl+["),
            RibbonControl::icon(
                "Send to Back",
                phosphor::SELECTION_BACKGROUND,
                "Send to Back  Ctrl+Shift+[",
                slides.cmd_cb(Cmd::SendToBack),
            )
            .enabled(has_sel)
            .shortcut("Ctrl+Shift+["),
        ],
    )
    .priority(3);

    // Group 4: Flip H/V, Rotate CW/CCW, Lock
    let locked = snap.selection_locked;
    let g_xform = RibbonGroup::controls(
        "arrange_xform",
        vec![
            RibbonControl::icon(
                "Flip Horizontal",
                phosphor::FLIP_HORIZONTAL,
                "Flip Horizontal",
                slides.cmd_cb(Cmd::Flip(true)),
            )
            .enabled(has_sel),
            RibbonControl::icon(
                "Flip Vertical",
                phosphor::FLIP_VERTICAL,
                "Flip Vertical",
                slides.cmd_cb(Cmd::Flip(false)),
            )
            .enabled(has_sel),
            RibbonControl::icon(
                "Rotate 90° CW",
                phosphor::ARROWS_CLOCKWISE,
                "Rotate 90° Clockwise",
                slides.cmd_cb(Cmd::Rotate(5_400_000)),
            )
            .enabled(has_sel),
            RibbonControl::icon(
                "Rotate 90° CCW",
                phosphor::ARROW_COUNTER_CLOCKWISE,
                "Rotate 90° Counter-Clockwise",
                slides.cmd_cb(Cmd::Rotate(-5_400_000)),
            )
            .enabled(has_sel),
            RibbonControl::icon(
                if locked { "Unlock" } else { "Lock" },
                if locked { phosphor::LOCK_SIMPLE } else { phosphor::LOCK_SIMPLE_OPEN },
                if locked { "Unlock Selected Shape" } else { "Lock Selected Shape" },
                slides.cmd_cb(Cmd::ToggleLock),
            )
            .active(locked)
            .enabled(has_sel),
        ],
    )
    .priority(2);

    // Group 5: Reset Crop / Select All / Delete
    let g_util = RibbonGroup::controls(
        "arrange_util",
        vec![
            RibbonControl::icon(
                "Select All",
                phosphor::SELECTION,
                "Select All Shapes  Ctrl+A",
                slides.cmd_cb(Cmd::SelectAll),
            )
            .shortcut("Ctrl+A"),
            RibbonControl::icon(
                "Reset Placeholders",
                phosphor::ERASER,
                "Reset Placeholders to Layout",
                slides.cmd_cb(Cmd::ResetPlaceholders),
            ),
            RibbonControl::icon(
                "Delete",
                phosphor::TRASH_SIMPLE,
                "Delete Selected Shapes  Del",
                slides.cmd_cb(Cmd::DeleteShape),
            )
            .enabled(has_sel),
        ],
    )
    .priority(1);

    RibbonTab::new("Arrange", vec![g_align, g_group, g_order, g_xform, g_util])
}

fn build_slideshow_tab(slides: &Slides, snap: &ChromeSnapshot) -> RibbonTab {
    let g_play = RibbonGroup::controls(
        "show_play",
        vec![
            RibbonControl::icon_label(
                "From Start",
                phosphor::PLAY,
                "Start Slide Show from First Slide  F5",
                slides.cmd_cb(Cmd::Present(false)),
            )
            .shortcut("F5"),
            RibbonControl::icon_label(
                "From Current",
                phosphor::SLIDESHOW,
                "Start Slide Show from Current Slide  Shift+F5",
                slides.cmd_cb(Cmd::Present(true)),
            )
            .shortcut("Shift+F5"),
        ],
    )
    .priority(4);

    let g_rehearse = RibbonGroup::controls(
        "show_rehearse",
        vec![
            RibbonControl::icon_label(
                "Rehearse Timings",
                phosphor::CLOCK,
                "Decode & Time Every Shown Slide",
                slides.cmd_cb(Cmd::Rehearse),
            ),
            RibbonControl::icon_label(
                "Speaker Notes",
                phosphor::NOTE_PENCIL,
                "Toggle Speaker Notes Drawer",
                slides.cmd_cb(Cmd::ToggleNotes),
            )
            .active(slides.notes_open()),
            RibbonControl::icon_label(
                "Hide Slide",
                phosphor::EYE_SLASH,
                "Skip Current Slide During Presentation",
                slides.cmd_cb(Cmd::ToggleHideSlide),
            )
            .active(snap.slide_hidden),
        ],
    )
    .priority(3);

    // Export / Print menu (cleanly replaces cramped 64 px Print ▾ menu)
    let print_menu = slides.print_menu.clone();
    let print_hidden = slides.print_hidden.clone();
    let inc_hidden = slides.include_hidden_in_print();
    let cmds = slides.cmds.clone();
    let export_btn_w = menu_lead_width("Export / Print", phosphor::PRINTER, RIBBON_CONTROL_H);
    let g_export = RibbonGroup::custom("show_export", export_btn_w, move |ctx, r| {
        let layouts = [
            ("Print Slides (1 per page)", PrintLayout::Slides),
            ("Print Speaker Notes", PrintLayout::SpeakerNotes),
            ("Handout (2 Slides)", PrintLayout::HandoutTwo),
            ("Handout (3 Slides)", PrintLayout::HandoutThree),
            ("Handout (4 Slides)", PrintLayout::HandoutFour),
            ("Handout (6 Slides)", PrintLayout::HandoutSix),
            ("Handout (9 Slides)", PrintLayout::HandoutNine),
        ];
        let mut items: Vec<MenuItem> = layouts.iter().map(|(l, _)| MenuItem::new(*l)).collect();
        items.push(MenuItem::new("Include Hidden Slides").checked(inc_hidden).separated());
        items.push(MenuItem::new("Reduce File Size…").separated());
        items.push(MenuItem::new("Protect with Password…"));
        let cmds_cb = cmds.clone();
        let ph_cb = print_hidden.clone();
        let n_layouts = layouts.len();
        MenuButton::new("Export / Print", print_menu.clone(), items, move |i| {
            if let Some(&(_, layout)) = layouts.get(i) {
                if let Ok(mut q) = cmds_cb.lock() {
                    q.push(Cmd::Print(layout));
                }
            } else if i == n_layouts {
                ph_cb.set(!ph_cb.get());
            } else if i == n_layouts + 1 {
                if let Ok(mut q) = cmds_cb.lock() {
                    q.push(Cmd::Reduce);
                }
            } else if i == n_layouts + 2 {
                if let Ok(mut q) = cmds_cb.lock() {
                    q.push(Cmd::PasswordOpen);
                }
            }
        })
        .lead(phosphor::PRINTER)
        .at(r.x(), r.y())
        .width(export_btn_w)
        .height(r.h())
        .tooltip("Export PDF, Print Handouts, Reduce Size, or Set Password  Ctrl+P")
        .render(ctx);
    })
    .priority(3)
    .overflow_items(vec![
        RibbonOverflowItem::new("Print Slides…", slides.cmd_cb(Cmd::Print(PrintLayout::Slides)))
            .shortcut("Ctrl+P"),
        RibbonOverflowItem::new("Reduce File Size…", slides.cmd_cb(Cmd::Reduce)),
        RibbonOverflowItem::new("Protect with Password…", slides.cmd_cb(Cmd::PasswordOpen)),
    ]);

    RibbonTab::new("Deck", vec![g_play, g_rehearse, g_export])
}

/// Fixed-size free-layout container inside `InspectorSection` so multi-node
/// `.at(x, y)` widgets scroll smoothly without flex fighting their offsets.
fn inspector_box(ctx: &mut Ctx, w: f32, h: f32, draw: impl FnOnce(&mut Ctx)) {
    let container = ctx.push(Node::vstack(PRect::new(0.0, 0.0, w, h), 0.0));
    ctx.set_flex(container, FlexStyle { free: true, ..FlexStyle::default() });
    draw(ctx);
    ctx.pop();
}

/// Renders the `248 px` scrollable right Inspector (`Slide | Format | Arrange`).
pub fn render_inspector(
    slides: &Slides,
    ctx: &mut Ctx,
    win_w: f32,
    win_h: f32,
    top_y: f32,
    snap: &ChromeSnapshot,
) {
    if !slides.inspector_state.is_open() {
        return;
    }
    let insp_h = (win_h - top_y - STATUS_BAR_H).max(120.0);
    let insp_r = PRect::new(win_w - INSPECTOR_WIDTH, top_y, INSPECTOR_WIDTH, insp_h);

    // ── Slide Tab ────────────────────────────────────────────────────────
    let slide_tab = {
        let specs = snap.layout_specs.clone();
        let cur_layout = snap.current_layout_idx;
        let layout_cursor = slides.insp_layout_cursor.clone();
        let bg_col = snap.slide_bg_color;
        let bg_mode = snap.slide_bg_mode;
        let bg_state = slides.insp_bg_state.clone();
        let show_num = snap.show_slide_num;
        let show_ftr = snap.show_footer;
        let show_date = snap.show_date;
        let hidden = snap.slide_hidden;
        let hide_ls = snap.hide_layout_shapes;
        let notes_open = slides.notes_open();
        let me = slides.clone();
        InspectorTab::new("Slide", move |ctx, inner_w| {
            // 1. Visual Layout Switcher Grid (2 columns)
            let specs_c = specs.clone();
            let lcur = layout_cursor.clone();
            let me_l = me.clone();
            InspectorSection::new("Layout", inner_w).show(ctx, |ctx| {
                let card_w = ((inner_w - space::XS) * 0.5).floor().max(64.0);
                let card_h = (card_w * 9.0 / 16.0).round().max(38.0);
                let cards_probe: Vec<PickerCard> = specs_c
                    .iter()
                    .map(|s| PickerCard::new().caption(short_layout_name(&s.name)))
                    .collect();
                let gsz = VisualPickerGrid::new(cards_probe, 2, Size::new(card_w, card_h), |_, _, _| {})
                    .gap(space::XS)
                    .grid_size();
                inspector_box(ctx, inner_w, gsz.h, |ctx| {
                    render_layout_picker_grid(
                        ctx,
                        Point::new(0.0, 0.0),
                        specs_c,
                        2,
                        Size::new(card_w, card_h),
                        cur_layout,
                        lcur,
                        move |idx| {
                            me_l.run_cmd(Cmd::SetLayout(idx));
                        },
                    );
                });
            });

            // 2. Slide Background FillStrokePanel
            let bg_st = bg_state.clone();
            let me_bg = me.clone();
            InspectorSection::new("Background", inner_w).show(ctx, |ctx| {
                let st_c = bg_st.clone();
                let st_m = bg_st.clone();
                let me_c = me_bg.clone();
                let me_o = me_bg.clone();
                let me_m = me_bg.clone();
                let panel = FillStrokePanel::new(bg_col, bg_st.clone(), move |c| {
                    let op = st_c.opacity.get() as f32;
                    let mode = if c.is_none() {
                        FillMode::None
                    } else {
                        FillMode::from_tab_index(st_c.mode_tab.get())
                    };
                    me_c.set_slide_background(c, mode, op);
                })
                .mode(bg_mode)
                .on_opacity(move |op| me_o.set_slide_background_opacity(op))
                .on_mode(move |mode| {
                    let op = st_m.opacity.get() as f32;
                    me_m.set_slide_background(bg_col, mode, op);
                });
                let psz = panel.natural_size();
                inspector_box(ctx, inner_w, psz.h, |ctx| {
                    panel.at(0.0, 0.0).render(ctx);
                });
            });

            // 3. Slide Chrome Checkboxes + Notes / Rehearse Quick Toggles
            let me_ch = me.clone();
            InspectorSection::new("Slide Options", inner_w)
                .show_divider(false)
                .show(ctx, |ctx| {
                    let row_h = 24.0;
                    let total_h = row_h * 5.0 + space::XS + 28.0 + space::XS + 28.0;
                    inspector_box(ctx, inner_w, total_h, |ctx| {
                        let checks: [(&str, bool, Cmd); 5] = [
                            ("Show Slide Number", show_num, Cmd::ToggleSlideNumber),
                            ("Show Footer", show_ftr, Cmd::ToggleFooter),
                            ("Show Date", show_date, Cmd::ToggleDate),
                            ("Skip Slide in Show", hidden, Cmd::ToggleHideSlide),
                            ("Hide Layout Shapes", hide_ls, Cmd::ToggleHideLayoutShapes),
                        ];
                        for (i, (lbl, on, cmd)) in checks.into_iter().enumerate() {
                            let me_i = me_ch.clone();
                            Checkbox::new(
                                Mutable::new(if on { Check::On } else { Check::Off }),
                                lbl,
                            )
                            .at(0.0, i as f32 * row_h)
                            .on_change(move |_| {
                                me_i.run_cmd(cmd);
                            })
                            .render(ctx);
                        }
                        let by = row_h * 5.0 + space::XS;
                        let half = ((inner_w - space::XS) * 0.5).floor();
                        Button::secondary("Notes")
                            .lead(phosphor::NOTE_PENCIL)
                            .icon_size(14.0)
                            .compact()
                            .active(notes_open)
                            .at(0.0, by)
                            .width(half)
                            .tooltip("Toggle Speaker Notes")
                            .on_click(me_ch.cmd_cb(Cmd::ToggleNotes))
                            .render(ctx);
                        Button::secondary("Rehearse")
                            .lead(phosphor::CLOCK)
                            .icon_size(14.0)
                            .compact()
                            .at(half + space::XS, by)
                            .width(half)
                            .tooltip("Rehearse Timings")
                            .on_click(me_ch.cmd_cb(Cmd::Rehearse))
                            .render(ctx);

                        let by2 = by + 28.0 + space::XS;
                        Button::secondary("Apply All")
                            .compact()
                            .at(0.0, by2)
                            .width(half)
                            .tooltip("Apply Chrome to All Slides")
                            .on_click(me_ch.cmd_cb(Cmd::ApplyChromeToAll))
                            .render(ctx);
                        Button::secondary("Reset PH")
                            .compact()
                            .at(half + space::XS, by2)
                            .width(half)
                            .tooltip("Reset Placeholders")
                            .on_click(me_ch.cmd_cb(Cmd::ResetPlaceholders))
                            .render(ctx);
                    });
                });
        })
    };

    // ── Format Tab ───────────────────────────────────────────────────────
    let format_tab = {
        let ff = snap.font_format.clone();
        let pf = snap.para_format;
        let fstate = slides.insp_font_cluster.clone();
        let pstate = slides.insp_para_cluster.clone();
        let fill_col = snap.shape_fill_color;
        let fill_mode = snap.shape_fill_mode;
        let fill_state = slides.insp_fill_state.clone();
        let stroke_col = snap.shape_stroke_color;
        let stroke_menu = slides.insp_stroke_menu.clone();
        let stroke_wt = snap.shape_stroke_weight_pt;
        let stroke_dash = snap.shape_stroke_dash;
        let wt_cursor = slides.stroke_weight_cursor.clone();
        let dash_cursor = slides.dash_cursor.clone();
        let has_sel = snap.has_selection;
        let me = slides.clone();
        InspectorTab::new("Format", move |ctx, inner_w| {
            // 1. Typography (compact FontCluster + ParagraphCluster)
            let ff_c = ff.clone();
            let fs_c = fstate.clone();
            let ps_c = pstate.clone();
            let me_t = me.clone();
            InspectorSection::new("Text", inner_w).show(ctx, |ctx| {
                let h = 24.0 + space::XS + 24.0 + space::XS + 24.0;
                inspector_box(ctx, inner_w, h, |ctx| {
                    // Row 1: Font Family dropdown + Size Stepper
                    let fam_w = (inner_w - 72.0 - space::XXS).max(80.0);
                    let fams: Vec<String> = officina_chrome::DEFAULT_FONT_FAMILIES
                        .iter()
                        .map(|s| (*s).to_string())
                        .collect();
                    let fam_items: Vec<MenuItem> = fams
                        .iter()
                        .map(|f| MenuItem::new(f.clone()).radio(f.eq_ignore_ascii_case(&ff_c.family)))
                        .collect();
                    let me_f = me_t.clone();
                    let fams_cb = fams.clone();
                    let fam_label = truncate_menu_label(
                        &ff_c.family,
                        fam_w,
                        pergola::theme::size::button_height_compact(),
                    );
                    MenuButton::new(fam_label, fs_c.family_menu.clone(), fam_items, move |idx| {
                        if let Some(f) = fams_cb.get(idx) {
                            me_f.apply_font_action(FontAction::SetFamily(f.clone()));
                        }
                    })
                    .at(0.0, 0.0)
                    .width(fam_w)
                    .compact()
                    .tooltip(format!("Font Family: {}", ff_c.family))
                    .render(ctx);

                    let me_sz = me_t.clone();
                    Stepper::stateless(ff_c.size, 6.0, 144.0, 1.0, move |v| {
                        me_sz.apply_font_action(FontAction::SetSize(v));
                    })
                    .at(fam_w + space::XXS, 0.0)
                    .width(72.0)
                    .compact()
                    .suffix("pt")
                    .editable(fs_c.size_edit.clone(), fs_c.size_editing.clone())
                    .tooltip("Font Size")
                    .render(ctx);

                    // Row 2: B I U S + Text ColorWell (via compact FontCluster without family/size)
                    let y2 = 24.0 + space::XS;
                    let me_b = me_t.clone();
                    Segmented::multi(vec![
                        SegmentItem::icon(phosphor::TEXT_B).tooltip("Bold").active(ff_c.bold),
                        SegmentItem::icon(phosphor::TEXT_ITALIC).tooltip("Italic").active(ff_c.italic),
                        SegmentItem::icon(phosphor::TEXT_UNDERLINE).tooltip("Underline").active(ff_c.underline),
                        SegmentItem::icon(phosphor::TEXT_STRIKETHROUGH).tooltip("Strike").active(ff_c.strikethrough),
                    ])
                    .at(0.0, y2)
                    .width(108.0)
                    .compact()
                    .icon_size(14.0)
                    .on_toggle(move |idx, next| match idx {
                        0 => me_b.apply_font_action(FontAction::ToggleBold(next)),
                        1 => me_b.apply_font_action(FontAction::ToggleItalic(next)),
                        2 => me_b.apply_font_action(FontAction::ToggleUnderline(next)),
                        3 => me_b.apply_font_action(FontAction::ToggleStrikethrough(next)),
                        _ => {}
                    })
                    .render(ctx);

                    let cur_tc = ff_c.text_color;
                    let me_tc1 = me_t.clone();
                    let me_tc2 = me_t.clone();
                    ColorWell::split(
                        phosphor::TEXT_A_UNDERLINE,
                        cur_tc,
                        fs_c.text_color_menu.clone(),
                        officina_palette(),
                        move || me_tc1.apply_font_action(FontAction::ApplyTextColor(cur_tc)),
                        move |c| me_tc2.apply_font_action(FontAction::ApplyTextColor(c)),
                    )
                    .at(114.0, y2)
                    .compact()
                    .icon_size(14.0)
                    .tooltip("Text Color")
                    .render(ctx);

                    // Row 3: ParagraphCluster (Align + Bullets)
                    let y3 = y2 + 24.0 + space::XS;
                    let me_p = me_t.clone();
                    ParagraphCluster::new(pf, ps_c, move |act| {
                        me_p.apply_paragraph_action(act);
                    })
                    .at(0.0, y3)
                    .compact()
                    .show_justify(false)
                    .show_spacing_indent(false)
                    .render(ctx);
                });
            });

            // 2. Shape Fill (`FillStrokePanel`)
            let fl_st = fill_state.clone();
            let me_fl = me.clone();
            InspectorSection::new("Shape Fill", inner_w).show(ctx, |ctx| {
                let st_c = fl_st.clone();
                let st_m = fl_st.clone();
                let me_c = me_fl.clone();
                let me_o = me_fl.clone();
                let me_m = me_fl.clone();
                let panel = FillStrokePanel::new(fill_col, fl_st.clone(), move |c| {
                    let op = st_c.opacity.get() as f32;
                    let mode = if c.is_none() {
                        FillMode::None
                    } else {
                        FillMode::from_tab_index(st_c.mode_tab.get())
                    };
                    me_c.set_shape_fill(c, mode, op);
                })
                .mode(fill_mode)
                .on_opacity(move |op| me_o.set_shape_fill_opacity(op))
                .on_mode(move |mode| {
                    let op = st_m.opacity.get() as f32;
                    me_m.set_shape_fill(fill_col, mode, op);
                });
                let psz = panel.natural_size();
                inspector_box(ctx, inner_w, psz.h, |ctx| {
                    panel.at(0.0, 0.0).render(ctx);
                });
            });

            // 3. Shape Outline (`ColorWell` + `StrokeWeightPicker` + `DashPatternPicker`)
            let me_st = me.clone();
            let sm = stroke_menu.clone();
            let wcur = wt_cursor.clone();
            let dcur = dash_cursor.clone();
            InspectorSection::new("Outline", inner_w)
                .show_divider(false)
                .show(ctx, |ctx| {
                    let wp = StrokeWeightPicker::new(stroke_wt, wcur.clone(), |_| {}).width(inner_w);
                    let dp = DashPatternPicker::new(stroke_dash, dcur.clone(), |_| {}).width(inner_w);
                    let w_h = wp.natural_size().h;
                    let d_h = dp.natural_size().h;
                    let total_h = 26.0 + space::XS + w_h + space::XS + d_h;
                    inspector_box(ctx, inner_w, total_h, |ctx| {
                        let lbl_st = TextStyle {
                            family: font::SANS.into(),
                            size: type_size::XS,
                            weight: Weight::Medium,
                            color: ctx.theme.text_secondary(),
                        };
                        ctx.add(Node::Text {
                            rect: PRect::new(0.0, 4.0, 96.0, 16.0),
                            content: "Stroke Color".into(),
                            style: lbl_st,
                        });
                        let me_sc = me_st.clone();
                        ColorWell::chip(stroke_col, sm.clone(), officina_palette(), move |c| {
                            me_sc.set_shape_stroke_color(c);
                        })
                        .at(inner_w - 22.0, 2.0)
                        .enabled(has_sel)
                        .tooltip("Stroke Color")
                        .render(ctx);

                        let wy = 26.0 + space::XS;
                        let me_w = me_st.clone();
                        StrokeWeightPicker::new(stroke_wt, wcur, move |pt| {
                            me_w.set_shape_stroke_weight(pt);
                        })
                        .at(0.0, wy)
                        .width(inner_w)
                        .render(ctx);

                        let dy = wy + w_h + space::XS;
                        let me_d = me_st.clone();
                        DashPatternPicker::new(stroke_dash, dcur, move |dash| {
                            me_d.set_shape_stroke_dash(dash);
                        })
                        .at(0.0, dy)
                        .width(inner_w)
                        .render(ctx);
                    });
                });
        })
    };

    // ── Arrange Tab ──────────────────────────────────────────────────────
    let arrange_tab = {
        let has_sel = snap.has_selection;
        let multi = snap.multi_selection;
        let locked = snap.selection_locked;
        let geom = snap.geom_pt;
        let gx_edit = slides.geom_x_edit.clone();
        let gx_ed = slides.geom_x_editing.clone();
        let gy_edit = slides.geom_y_edit.clone();
        let gy_ed = slides.geom_y_editing.clone();
        let gw_edit = slides.geom_w_edit.clone();
        let gw_ed = slides.geom_w_editing.clone();
        let gh_edit = slides.geom_h_edit.clone();
        let gh_ed = slides.geom_h_editing.clone();
        let gr_edit = slides.geom_rot_edit.clone();
        let gr_ed = slides.geom_rot_editing.clone();
        let me = slides.clone();
        InspectorTab::new("Arrange", move |ctx, inner_w| {
            // 1. AlignDistributeGrid
            let me_al = me.clone();
            InspectorSection::new("Align & Distribute", inner_w).show(ctx, |ctx| {
                let grid = AlignDistributeGrid::new(move |act| me_al.apply_align_action(act))
                    .enabled(has_sel);
                let gsz = grid.natural_size();
                inspector_box(ctx, inner_w, gsz.h, |ctx| {
                    grid.at(0.0, 0.0).render(ctx);
                });
            });

            // 2. Z-Order + Group / Ungroup + Lock
            let me_ord = me.clone();
            InspectorSection::new("Order & Grouping", inner_w).show(ctx, |ctx| {
                let total_h = 28.0 + space::XS + 24.0;
                inspector_box(ctx, inner_w, total_h, |ctx| {
                    let z_btns: [(char, &str, Cmd); 4] = [
                        (phosphor::SELECTION_FOREGROUND, "Bring to Front", Cmd::BringToFront),
                        (phosphor::ARROW_UP, "Bring Forward", Cmd::BringForward),
                        (phosphor::ARROW_DOWN, "Send Backward", Cmd::SendBackward),
                        (phosphor::SELECTION_BACKGROUND, "Send to Back", Cmd::SendToBack),
                    ];
                    let mut x = 0.0;
                    for (ic, tip, cmd) in z_btns {
                        Button::secondary(tip)
                            .icon(ic)
                            .icon_size(14.0)
                            .compact()
                            .enabled(has_sel)
                            .at(x, 0.0)
                            .width(28.0)
                            .tooltip(tip)
                            .on_click(me_ord.cmd_cb(cmd))
                            .render(ctx);
                        x += 28.0 + space::XXS;
                    }
                    let me_fl1 = me_ord.clone();
                    Button::secondary("Flip H")
                        .icon(phosphor::FLIP_HORIZONTAL)
                        .icon_size(14.0)
                        .compact()
                        .enabled(has_sel)
                        .at(x + 4.0, 0.0)
                        .width(28.0)
                        .tooltip("Flip Horizontal")
                        .on_click(me_fl1.cmd_cb(Cmd::Flip(true)))
                        .render(ctx);
                    x += 32.0 + space::XXS;
                    Button::secondary("Flip V")
                        .icon(phosphor::FLIP_VERTICAL)
                        .icon_size(14.0)
                        .compact()
                        .enabled(has_sel)
                        .at(x, 0.0)
                        .width(28.0)
                        .tooltip("Flip Vertical")
                        .on_click(me_ord.cmd_cb(Cmd::Flip(false)))
                        .render(ctx);

                    let y2 = 28.0 + space::XS;
                    let w3 = ((inner_w - 2.0 * space::XXS) / 3.0).floor();
                    Button::secondary("Group")
                        .compact()
                        .enabled(multi)
                        .at(0.0, y2)
                        .width(w3)
                        .on_click(me_ord.cmd_cb(Cmd::Group))
                        .render(ctx);
                    Button::secondary("Ungroup")
                        .compact()
                        .enabled(has_sel)
                        .at(w3 + space::XXS, y2)
                        .width(w3)
                        .on_click(me_ord.cmd_cb(Cmd::Ungroup))
                        .render(ctx);
                    Button::secondary(if locked { "Unlock" } else { "Lock" })
                        .compact()
                        .active(locked)
                        .enabled(has_sel)
                        .at(2.0 * (w3 + space::XXS), y2)
                        .width(w3)
                        .on_click(me_ord.cmd_cb(Cmd::ToggleLock))
                        .render(ctx);
                });
            });

            // 3. Position / Size / Rotation Steppers (`X`, `Y`, `W`, `H`, `Rot`)
            let me_g = me.clone();
            let gxe = gx_edit.clone();
            let gxd = gx_ed.clone();
            let gye = gy_edit.clone();
            let gyd = gy_ed.clone();
            let gwe = gw_edit.clone();
            let gwd = gw_ed.clone();
            let ghe = gh_edit.clone();
            let ghd = gh_ed.clone();
            let gre = gr_edit.clone();
            let grd = gr_ed.clone();
            InspectorSection::new("Position & Size", inner_w)
                .show_divider(false)
                .show(ctx, |ctx| {
                    let (vx, vy, vw, vh, vrot) = geom.unwrap_or((0.0, 0.0, 0.0, 0.0, 0.0));
                    let total_h = 3.0 * (16.0 + 24.0 + space::XS);
                    inspector_box(ctx, inner_w, total_h, |ctx| {
                        let half = ((inner_w - space::XS) * 0.5).floor();
                        let lbl_st = TextStyle {
                            family: font::SANS.into(),
                            size: type_size::XS,
                            weight: Weight::Medium,
                            color: ctx.theme.text_secondary(),
                        };
                        let draw_lbl = |ctx: &mut Ctx, x: f32, y: f32, text: &str| {
                            ctx.add(Node::Text {
                                rect: PRect::new(x, y, half, 14.0),
                                content: text.into(),
                                style: lbl_st.clone(),
                            });
                        };

                        // Row 0: X, Y
                        draw_lbl(ctx, 0.0, 0.0, "X");
                        draw_lbl(ctx, half + space::XS, 0.0, "Y");
                        let me_x = me_g.clone();
                        Stepper::stateless(vx, -2000.0, 4000.0, 4.0, move |v| {
                            me_x.set_shape_geometry(Some(v), None, None, None, None);
                        })
                        .at(0.0, 16.0)
                        .width(half)
                        .compact()
                        .suffix("pt")
                        .enabled(has_sel && !locked)
                        .editable(gxe, gxd)
                        .tooltip("Horizontal Position (pt)")
                        .render(ctx);

                        let me_y = me_g.clone();
                        Stepper::stateless(vy, -2000.0, 4000.0, 4.0, move |v| {
                            me_y.set_shape_geometry(None, Some(v), None, None, None);
                        })
                        .at(half + space::XS, 16.0)
                        .width(half)
                        .compact()
                        .suffix("pt")
                        .enabled(has_sel && !locked)
                        .editable(gye, gyd)
                        .tooltip("Vertical Position (pt)")
                        .render(ctx);

                        // Row 1: W, H
                        let r1 = 40.0 + space::XS;
                        draw_lbl(ctx, 0.0, r1, "W");
                        draw_lbl(ctx, half + space::XS, r1, "H");
                        let me_w = me_g.clone();
                        Stepper::stateless(vw, 4.0, 4000.0, 4.0, move |v| {
                            me_w.set_shape_geometry(None, None, Some(v), None, None);
                        })
                        .at(0.0, r1 + 16.0)
                        .width(half)
                        .compact()
                        .suffix("pt")
                        .enabled(has_sel && !locked)
                        .editable(gwe, gwd)
                        .tooltip("Width (pt)")
                        .render(ctx);

                        let me_h = me_g.clone();
                        Stepper::stateless(vh, 0.0, 4000.0, 4.0, move |v| {
                            me_h.set_shape_geometry(None, None, None, Some(v), None);
                        })
                        .at(half + space::XS, r1 + 16.0)
                        .width(half)
                        .compact()
                        .suffix("pt")
                        .enabled(has_sel && !locked)
                        .editable(ghe, ghd)
                        .tooltip("Height (pt)")
                        .render(ctx);

                        // Row 2: Rotation
                        let r2 = 2.0 * (40.0 + space::XS);
                        draw_lbl(ctx, 0.0, r2, "Rot");
                        let me_r = me_g.clone();
                        Stepper::stateless(vrot, 0.0, 359.0, 15.0, move |v| {
                            me_r.set_shape_geometry(None, None, None, None, Some(v));
                        })
                        .at(0.0, r2 + 16.0)
                        .width(half)
                        .compact()
                        .suffix("°")
                        .enabled(has_sel && !locked)
                        .editable(gre, grd)
                        .tooltip("Rotation (degrees)")
                        .render(ctx);
                    });
                });
        })
    };

    let rev_close = slides.rev.clone();
    InspectorShell::new(slides.inspector_state.clone(), insp_r, vec![slide_tab, format_tab, arrange_tab])
        .on_close(move || {
            rev_close.set(rev_close.get().wrapping_add(1));
        })
        .render(ctx);
}

/// Renders the unified `28 px` bottom [`ZoomStatusBar`].
pub fn render_status_bar(slides: &Slides, ctx: &mut Ctx, w: f32, h: f32, snap: &ChromeSnapshot) {
    let sy = h - STATUS_BAR_H;
    let status_line = if snap.status.is_empty() {
        format!("Slide {} of {}", snap.current + 1, snap.slide_count)
    } else {
        format!("Slide {} of {} · {}", snap.current + 1, snap.slide_count, snap.status)
    };
    let notes_open = slides.notes_open();
    let me_zoom = slides.clone();

    ZoomStatusBar::new(
        PRect::new(0.0, sy, w, STATUS_BAR_H),
        slides.zoom_state.clone(),
        move |act| {
            me_zoom.apply_zoom_action(act);
        },
    )
    .status_text(status_line)
    .toggle(StatusToggle::new(
        "Notes",
        phosphor::NOTE_PENCIL,
        "Toggle Speaker Notes",
        notes_open,
        slides.cmd_cb(Cmd::ToggleNotes),
    ))
    .toggle(StatusToggle::new(
        "Slide Rail",
        phosphor::SIDEBAR_SIMPLE,
        "Toggle Left Slide Rail",
        slides.strip_open.get(),
        {
            let so = slides.strip_open.clone();
            let rev = slides.rev.clone();
            move || {
                so.set(!so.get());
                rev.set(rev.get().wrapping_add(1));
            }
        },
    ))
    .render(ctx);
}

/// Converts a `ZoomAction` on `slides` into the corresponding canvas zoom update.
pub fn handle_zoom_action(slides: &Slides, act: ZoomAction) {
    match act {
        ZoomAction::SetZoom(z) => {
            if z.is_finite() {
                slides.zoom_state.zoom.set(z.clamp(slides.zoom_state.min, slides.zoom_state.max));
            }
        }
        ZoomAction::ZoomIn | ZoomAction::ZoomOut => {
            // ZoomStatusBar already updated zoom_state.zoom before invoking callback.
        }
        ZoomAction::FitPage => {
            slides.zoom_state.zoom.set(1.0);
        }
        ZoomAction::FitWidth => {
            let (w, h) = slides.size.get();
            let c = slides.canvas_rect_for(w, h);
            let (sw, sh) = slides.doc.borrow().deck.size;
            let k_w = (c.w() as f64 - 56.0) / sw.max(1) as f64;
            let k_h = (c.h() as f64 - 56.0) / sh.max(1) as f64;
            let k_fit = k_w.min(k_h).max(1e-7);
            let ratio = (k_w / k_fit).clamp(slides.zoom_state.min, slides.zoom_state.max);
            slides.zoom_state.zoom.set(ratio);
        }
    }
    slides.changed();
}

/// Maps `officina_chrome::AlignAction` to `Cmd::Align` / `Cmd::Distribute`.
pub fn align_action_to_cmd(act: AlignAction) -> Cmd {
    match act {
        AlignAction::Left => Cmd::Align(0),
        AlignAction::CenterH => Cmd::Align(1),
        AlignAction::Right => Cmd::Align(2),
        AlignAction::Top => Cmd::Align(3),
        AlignAction::MiddleV => Cmd::Align(4),
        AlignAction::Bottom => Cmd::Align(5),
        AlignAction::DistributeH => Cmd::Distribute(true),
        AlignAction::DistributeV => Cmd::Distribute(false),
    }
}

/// Builds a native grouped `cols × rows` table shape (`ShapeKind::Group`) so
/// tables render, save, print, and undo cleanly inside `officina-slides`.
pub fn make_table_shape(deck: &mut Deck, cols: usize, rows: usize) -> Shape {
    let cols = cols.clamp(1, 12);
    let rows = rows.clamp(1, 12);
    let (sw, sh) = deck.size;
    let tw = sw * 7 / 10;
    let th = sh * 5 / 10;
    let x0 = (sw - tw) / 2;
    let y0 = (sh - th) / 2;
    let cw = tw / cols as i64;
    let ch = th / rows as i64;
    let mut cells = Vec::with_capacity(cols * rows);
    for r in 0..rows {
        for c in 0..cols {
            let cid = deck.new_id();
            let fill = if r == 0 {
                Fill::Solid(officina_slides::model::Color::theme(Slot::Accent1))
            } else if r % 2 == 1 {
                Fill::Solid(officina_slides::model::Color::theme(Slot::Lt2))
            } else {
                Fill::Solid(officina_slides::model::Color::theme(Slot::Lt1))
            };
            let stroke = officina_slides::model::Stroke::solid(
                officina_slides::model::Color::theme(Slot::Dk2),
                9_525,
            );
            let mut cell = Shape::new(
                cid,
                officina_slides::model::Rect::new(
                    x0 + c as i64 * cw,
                    y0 + r as i64 * ch,
                    cw,
                    ch,
                ),
                ShapeKind::Geom {
                    geom: Some(officina_slides::model::Geom::preset("rect")),
                    fill: Some(fill),
                    line: Some(stroke),
                    text: Some(officina_slides::model::TextBody::plain("")),
                },
            );
            cell.name = format!("Cell {r},{c}").into();
            if let Some(t) = cell.text_mut() {
                t.anchor = Some(officina_slides::model::Anchor::Middle);
                let txt_col = if r == 0 {
                    officina_slides::model::Color::theme(Slot::Lt1)
                } else {
                    officina_slides::model::Color::theme(Slot::Dk1)
                };
                t.levels = vec![officina_slides::model::LevelStyle {
                    chars: officina_text::model::CharAttrs {
                        size: Some(28),
                        bold: if r == 0 { Some(true) } else { None },
                        ..Default::default()
                    },
                    color: Some(txt_col),
                    ..Default::default()
                }];
            }
            cells.push(cell);
        }
    }
    let frame = officina_slides::model::Rect::new(x0, y0, cw * cols as i64, ch * rows as i64);
    let gid = deck.new_id();
    let mut g = Shape::new(gid, frame, ShapeKind::Group { child: frame, shapes: cells });
    g.name = format!("Table {cols}×{rows}").into();
    g
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Slides, Ui, STATUS_H, STRIP_W, THUMB_W, TOOLBAR_H};
    use crate::doc::Doc;
    use officina_chrome::{ListKind, ParagraphAction, TextAlign, RIBBON_COLLAPSED_H, RIBBON_EXPANDED_H};
    use pergola::event::{Event, Key, KeyEventKind, Modifiers};
    use pergola::theme::Semantic;
    use pergola::App;

    fn make_slides_1280() -> Slides {
        Slides::new(Doc::new("Studio Deck"), Mutable::new(Ui::default()), Mutable::new(0), (1280.0, 720.0))
    }

    fn key_down(key: Key, chars: &str, modifiers: Modifiers) -> Event {
        Event::Key {
            kind: KeyEventKind::Down,
            key,
            modifiers,
            chars: chars.into(),
        }
    }

    fn colors_equal(a: Color, b: Color) -> bool {
        (a.r - b.r).abs() < 0.01
            && (a.g - b.g).abs() < 0.01
            && (a.b - b.b).abs() < 0.01
            && (a.a - b.a).abs() < 0.01
    }

    fn count_accent_fill_ctas(tree: &pergola::NodeTree, theme: Semantic) -> usize {
        let acc = theme.accent_fill();
        // Exclude tiny <= 10 px document-theme color swatch dots (e.g. Atrium Classic #9E6628).
        tree.iter()
            .filter(|(_, n)| {
                matches!(
                    n,
                    Node::Rect { rect, fill, .. }
                        if colors_equal(*fill, acc) && (rect.w() > 12.0 || rect.h() > 12.0)
                )
            })
            .count()
    }

    #[test]
    fn default_1280x720_canvas_exceeds_75_percent_and_ribbon_folds() {
        let s = make_slides_1280();
        assert_eq!(TOOLBAR_H, RIBBON_EXPANDED_H);
        assert_eq!(STATUS_H, STATUS_BAR_H);
        assert_eq!(STRIP_W, 164.0);
        assert_eq!(THUMB_W, 128.0);
        assert!(!s.inspector_state.is_open(), "inspector must be closed by default");
        assert!(!s.notes_open(), "notes drawer must be closed by default");

        let c_static = Slides::canvas_rect(1280.0, 720.0);
        let c_dyn = s.canvas_rect_for(1280.0, 720.0);
        assert_eq!(c_static, c_dyn);
        let total = 1280.0 * 720.0;
        let area = c_dyn.w() * c_dyn.h();
        let pct = area / total * 100.0;
        assert!(
            pct >= 75.0,
            "default 1280×720 canvas area must be >= 75.0%, got {pct:.2}% ({}×{})",
            c_dyn.w(),
            c_dyn.h()
        );

        // Ctrl+F1 folds Ribbon from 72 px to 32 px.
        let ctrl_f1 = key_down(Key::F(1), "", Modifiers { ctrl: true, ..Default::default() });
        assert!(s.handle_key_event(&ctrl_f1));
        assert!(s.ribbon_state.is_collapsed());
        assert_eq!(s.ribbon_state.height(), RIBBON_COLLAPSED_H);
        let c_folded = s.canvas_rect_for(1280.0, 720.0);
        assert!(c_folded.h() > c_dyn.h() + 39.0);
        assert!(c_folded.w() * c_folded.h() / total * 100.0 >= 79.5);
    }

    #[test]
    fn single_accent_fill_cta_and_op_budget_under_600_in_light_and_dark() {
        let s = make_slides_1280();
        // Start with a blank slide so we measure pure persistent chrome + empty slide.
        let blank = s.doc.borrow().deck.layouts.iter().position(|l| &*l.kind == "blank").unwrap();
        s.run_cmd(Cmd::SetLayout(blank));

        for theme in [Semantic::LIGHT, Semantic::DARK] {
            for tab in 0..5 {
                s.ribbon_state.select_tab(tab);
                let (tree, _) = pergola::view::render(&s, theme);
                let accent_rects = count_accent_fill_ctas(&tree, theme);
                assert!(
                    accent_rects <= 1,
                    "tab {tab} must have <= 1 solid accent_fill CTA (Present), found {accent_rects}"
                );
                assert_eq!(
                    accent_rects, 1,
                    "tab {tab} should surface the single Present primary CTA"
                );
                let node_count = tree.len();
                assert!(
                    node_count < 600,
                    "tab {tab} persistent chrome node count {node_count} must stay < 600"
                );
                // Verify no 10 pt XXS captions or rogue icon sizes.
                for (_, n) in tree.iter() {
                    if let Node::Text { style, .. } = n {
                        if style.family == font::ICONS {
                            assert!(
                                [14.0, 16.0, 20.0].contains(&style.size),
                                "unexpected icon size {} on tab {tab}",
                                style.size
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn command_palette_ctrl_shift_p_precedes_ctrl_p_print_and_executes() {
        let s = make_slides_1280();
        let mut app = App::new(s.clone());
        app.tick();

        // Ctrl+Shift+P opens Command Palette and does NOT queue Print.
        let ctrl_shift_p = key_down(
            Key::Char,
            "P",
            Modifiers { ctrl: true, shift: true, ..Default::default() },
        );
        assert!(s.handle_key_event(&ctrl_shift_p));
        assert!(s.palette_state.is_open());
        assert!(s.take_cmds().is_empty(), "Ctrl+Shift+P must not trigger Print");

        // Render with palette open (verifies overlay builds cleanly).
        app.tick();
        assert!(
            app.tree().iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content.contains("Present"))),
            "palette should surface commands"
        );

        // Filter to "Toggle Inspector" and execute via Enter.
        s.palette_state.query.set(pergola::text_edit::TextEdit::new("Toggle Inspector"));
        let enter = key_down(Key::Enter, "", Modifiers::default());
        assert!(s.handle_key_event(&enter));
        assert!(!s.palette_state.is_open());
        assert!(s.inspector_state.is_open(), "palette Enter should toggle Inspector open");

        // Plain Ctrl+P (no Shift) queues Print and does NOT open Command Palette.
        let ctrl_p = key_down(Key::Char, "p", Modifiers { ctrl: true, ..Default::default() });
        assert!(s.handle_key_event(&ctrl_p));
        assert!(!s.palette_state.is_open());
        assert_eq!(s.take_cmds(), vec![Cmd::Print(PrintLayout::Slides)]);
    }

    #[test]
    fn zoom_slider_presets_fit_and_keyboard_shortcuts_scale_canvas() {
        let s = make_slides_1280();
        let k_base = s.slide_place(&s.doc.borrow().deck).k;

        // Preset 150% via ZoomAction::SetZoom
        s.apply_zoom_action(ZoomAction::SetZoom(1.5));
        let k_150 = s.slide_place(&s.doc.borrow().deck).k;
        assert!((k_150 / k_base - 1.5).abs() < 1e-3, "expected 1.5x zoom, got {}", k_150 / k_base);

        // FitPage resets to 100%
        s.apply_zoom_action(ZoomAction::FitPage);
        assert!((s.zoom_state.current_clamped() - 1.0).abs() < 1e-6);

        // Keyboard Ctrl+=, Ctrl+-, Ctrl+0
        let ctrl = Modifiers { ctrl: true, ..Default::default() };
        assert!(s.handle_key_event(&key_down(Key::Char, "=", ctrl)));
        assert!(s.zoom_state.current_clamped() > 1.05);
        assert!(s.handle_key_event(&key_down(Key::Char, "-", ctrl)));
        assert!((s.zoom_state.current_clamped() - 1.0).abs() < 1e-6);
        assert!(s.handle_key_event(&key_down(Key::Char, "-", ctrl)));
        assert!(s.zoom_state.current_clamped() < 0.95);
        assert!(s.handle_key_event(&key_down(Key::Char, "0", ctrl)));
        assert!((s.zoom_state.current_clamped() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn inspector_toggle_renders_all_three_tabs_and_adjusts_canvas_rect() {
        let s = make_slides_1280();
        s.run_cmd(Cmd::Shape(0));
        let w_closed = s.canvas_rect_for(1280.0, 720.0).w();

        // Ctrl+Alt+I toggles Inspector open.
        let ctrl_alt_i = key_down(
            Key::Char,
            "i",
            Modifiers { ctrl: true, alt: true, ..Default::default() },
        );
        assert!(s.handle_key_event(&ctrl_alt_i));
        assert!(s.inspector_state.is_open());
        let w_open = s.canvas_rect_for(1280.0, 720.0).w();
        assert!((w_closed - w_open - INSPECTOR_WIDTH).abs() < 0.5);

        // Render Slide, Format, and Arrange tabs in both Light and Dark themes.
        for theme in [Semantic::LIGHT, Semantic::DARK] {
            for (idx, expected_header) in [(0, "LAYOUT"), (1, "TEXT"), (2, "ALIGN & DISTRIBUTE")] {
                s.inspector_state.select_tab(idx);
                let (tree, _) = pergola::view::render(&s, theme);
                assert!(
                    tree.iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content == expected_header)),
                    "Inspector tab {idx} missing section {expected_header}"
                );
            }
        }

        // Toggle closed again.
        assert!(s.handle_key_event(&ctrl_alt_i));
        assert!(!s.inspector_state.is_open());
    }

    #[test]
    fn themes_fill_stroke_text_formatting_table_and_lock_undo_cleanly() {
        let s = make_slides_1280();
        let orig_theme = s.doc.borrow().deck.theme.clone();

        // Theme preset + undo
        s.apply_theme_preset(3); // Blueprint
        assert_eq!(active_theme_index(&s.doc.borrow().deck.theme), Some(3));
        s.run_cmd(Cmd::Undo);
        assert_eq!(s.doc.borrow().deck.theme, orig_theme);

        // Slide background + size
        s.set_slide_background(Some(Color::from_hex("#2B5B84")), FillMode::Linear, 0.85);
        assert!(matches!(s.doc.borrow_mut().deck.slide(0).unwrap().background, Some(Fill::Gradient { radial: false, .. })));
        s.set_slide_size(9_144_000, 6_858_000);
        assert_eq!(s.doc.borrow().deck.size, (9_144_000, 6_858_000));

        // Insert shape -> style fill, stroke color, weight, dash, geometry -> lock blocks delete
        s.run_cmd(Cmd::Shape(8)); // Callout preset
        s.set_shape_fill(Some(Color::from_hex("#9E6628")), FillMode::Solid, 1.0);
        s.set_shape_stroke_color(Some(Color::from_hex("#111418")));
        s.set_shape_stroke_weight(3.0);
        s.set_shape_stroke_dash(DashStyle::Dash);
        s.set_shape_geometry(Some(100.0), Some(80.0), Some(240.0), Some(120.0), Some(45.0));

        let sid = s.sel.borrow().shape.unwrap();
        {
            let mut d = s.doc.borrow_mut();
            let sh = officina_slides::model::find(&d.deck.slide(0).unwrap().shapes, sid).unwrap();
            assert_eq!(sh.rot, 45 * 60_000);
            if let ShapeKind::Geom { line: Some(st), .. } = &sh.kind {
                assert_eq!(st.dash, officina_slides::model::Dash::Dash);
                assert_eq!(st.width, 3 * officina_slides::EMU_PER_PT);
            } else {
                panic!("expected styled geometry shape");
            }
        }

        // Lock blocks delete; unlock allows delete.
        s.toggle_lock_selection();
        assert!(s.is_selection_locked());
        s.run_cmd(Cmd::DeleteShape);
        assert!(officina_slides::model::find(&s.doc.borrow_mut().deck.slide(0).unwrap().shapes, sid).is_some());
        s.toggle_lock_selection();
        s.run_cmd(Cmd::DeleteShape);
        assert!(officina_slides::model::find(&s.doc.borrow_mut().deck.slide(0).unwrap().shapes, sid).is_none());

        // Rich text formatting (FontCluster + ParagraphCluster)
        s.run_cmd(Cmd::TextBox);
        if let Some(e) = s.sel.borrow_mut().edit.as_mut() {
            let mut d = s.doc.borrow_mut();
            e.insert(&mut d, "Hello Studio", false);
            e.select_all(&mut d.deck);
        }
        s.apply_font_action(FontAction::ToggleBold(true));
        s.apply_font_action(FontAction::SetSize(28.0));
        s.apply_font_action(FontAction::SetFamily("IBM Plex Serif".into()));
        s.apply_paragraph_action(ParagraphAction::SetAlign(TextAlign::Center));
        s.apply_paragraph_action(ParagraphAction::ToggleBulletList);
        let ff = s.current_font_format();
        assert!(ff.bold);
        assert!((ff.size - 28.0).abs() < 0.5);
        assert_eq!(ff.family, "IBM Plex Serif");
        let pf = s.current_paragraph_format();
        assert_eq!(pf.align, TextAlign::Center);
        assert_eq!(pf.list, ListKind::Bullet);

        // Insert 3×4 grouped table + undo
        let count_before = s.doc.borrow_mut().deck.slide(0).unwrap().shapes.len();
        s.insert_table(3, 4);
        let tbl_id = s.sel.borrow().shape.unwrap();
        {
            let mut d = s.doc.borrow_mut();
            let sh = officina_slides::model::find(&d.deck.slide(0).unwrap().shapes, tbl_id).unwrap();
            assert!(matches!(&sh.kind, ShapeKind::Group { shapes, .. } if shapes.len() == 12));
        }
        s.run_cmd(Cmd::Undo);
        assert_eq!(s.doc.borrow_mut().deck.slide(0).unwrap().shapes.len(), count_before);
    }

    #[test]
    fn visual_layout_and_shape_pickers_render_all_cards() {
        let s = make_slides_1280();
        let specs = layout_thumb_specs(&s.doc.borrow().deck);
        assert!(specs.len() >= 6, "default master has 6 layouts");
        let mut app_l = App::new(pergola::view::Draw(move |ctx: &mut Ctx| {
            render_layout_picker_grid(
                ctx,
                Point::new(0.0, 0.0),
                specs.clone(),
                3,
                Size::new(88.0, 50.0),
                Some(0),
                Mutable::new(0),
                |_| {},
            );
        }));
        app_l.tick();
        assert!(app_l.tree().len() > 20);

        let mut app_s = App::new(pergola::view::Draw(|ctx: &mut Ctx| {
            render_shape_picker_grid(ctx, Point::new(0.0, 0.0), Mutable::new(0), |_| {});
        }));
        app_s.tick();
        assert!(app_s.tree().len() > 20);
    }

    #[test]
    fn chrome_mutables_wired_to_app_dirty_flag() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dirty = Arc::new(AtomicBool::new(true));
        let s = Slides::new(
            Doc::new("DirtyCheck"),
            Mutable::with_dirty(Ui::default(), dirty.clone()),
            Mutable::with_dirty(0u64, dirty.clone()),
            (1280.0, 720.0),
        );
        let mut app = App::new_with_flag(s.clone(), dirty.clone());
        app.tick();
        assert!(!dirty.load(Ordering::Acquire), "tick should clear dirty flag");

        // 1. Ribbon tab switch
        s.ribbon_state.select_tab(2);
        assert!(dirty.load(Ordering::Acquire), "ribbon tab switch must set dirty");
        app.tick();

        // 2. Ribbon fold
        s.ribbon_state.toggle_collapsed();
        assert!(dirty.load(Ordering::Acquire), "ribbon collapse must set dirty");
        app.tick();
        s.ribbon_state.toggle_collapsed();
        app.tick();

        // 3. Popover open (shape_menu, layout_menu, print_menu, table_menu, bg_fill_state)
        let open_state = MenuState { open: true, ..MenuState::default() };
        for (name, m) in [
            ("shape_menu", &s.shape_menu),
            ("layout_menu", &s.layout_menu),
            ("print_menu", &s.print_menu),
            ("table_menu", &s.table_menu),
            ("bg_fill_state.open", &s.bg_fill_state.open),
        ] {
            dirty.store(false, Ordering::Release);
            m.set(open_state);
            assert!(dirty.load(Ordering::Acquire), "{name} open must set dirty");
            m.set(MenuState::default());
        }
        app.tick();

        // 4. Zoom slider update
        dirty.store(false, Ordering::Release);
        s.zoom_state.zoom.set(1.25);
        assert!(dirty.load(Ordering::Acquire), "zoom slider change must set dirty");
        app.tick();

        // 5. Inspector toggle + tab switch + scroll
        dirty.store(false, Ordering::Release);
        s.inspector_state.toggle();
        assert!(dirty.load(Ordering::Acquire), "inspector toggle must set dirty");
        app.tick();
        dirty.store(false, Ordering::Release);
        s.inspector_state.select_tab(1);
        assert!(dirty.load(Ordering::Acquire), "inspector tab switch must set dirty");
        app.tick();

        // 6. Command Palette open + typing query
        dirty.store(false, Ordering::Release);
        s.palette_state.open();
        assert!(dirty.load(Ordering::Acquire), "palette open must set dirty");
        app.tick();
        dirty.store(false, Ordering::Release);
        s.palette_state.query.set(pergola::text_edit::TextEdit::new("Theme"));
        assert!(dirty.load(Ordering::Acquire), "palette query typing must set dirty");
        app.tick();
    }

    #[test]
    fn tier2_controls_and_dividers_have_zero_horizontal_overlap_across_all_tabs() {
        let s = make_slides_1280();
        for tab in 0..5 {
            s.ribbon_state.select_tab(tab);
            let (tree, _) = pergola::view::render(&s, Semantic::LIGHT);
            let root = tree.roots().next();

            // Collect true Tier-2 Ribbon group dividers (direct children of root
            // inside y in [32, 72), excluding internal seams inside Stepper/SplitButton).
            let dividers: Vec<PRect> = tree
                .iter()
                .filter_map(|(id, n)| match n {
                    Node::Rect { rect, .. }
                        if tree.parent_of(id) == root
                            && rect.y() >= 32.0
                            && rect.y() + rect.h() <= 72.0
                            && rect.w() <= 2.0
                            && rect.h() >= 16.0 =>
                    {
                        Some(*rect)
                    }
                    _ => None,
                })
                .collect();
            assert!(!dividers.is_empty(), "tab {tab} should have Tier-2 group dividers");

            // Assert no Tier-2 control rect or text label crosses any group divider or overflows 1280 px.
            for (_, n) in tree.iter() {
                match n {
                    Node::Rect { rect, fill, .. }
                        if rect.y() >= 34.0
                            && rect.y() + rect.h() <= 71.0
                            && rect.h() >= 20.0
                            && rect.h() <= 32.0
                            && rect.w() >= 14.0
                            && rect.w() < 400.0
                            && fill.a > 0.0 =>
                    {
                        assert!(
                            rect.x() + rect.w() <= 1280.0,
                            "tab {tab}: Tier-2 rect {rect:?} overflows 1280 px"
                        );
                        for d in &dividers {
                            let overlaps_x = rect.x() < d.x() + d.w() && rect.x() + rect.w() > d.x();
                            assert!(
                                !overlaps_x,
                                "tab {tab}: Tier-2 rect {rect:?} overlaps group divider {d:?}"
                            );
                        }
                    }
                    Node::Text { rect, content, .. }
                        if rect.y() >= 34.0 && rect.y() + rect.h() <= 71.0 =>
                    {
                        assert!(
                            rect.x() + rect.w() <= 1280.0,
                            "tab {tab}: Tier-2 text '{content}' ({rect:?}) overflows 1280 px"
                        );
                        for d in &dividers {
                            let overlaps_x = rect.x() < d.x() + d.w() && rect.x() + rect.w() > d.x();
                            assert!(
                                !overlaps_x,
                                "tab {tab}: Tier-2 text '{content}' ({rect:?}) overlaps group divider {d:?}"
                            );
                        }
                    }
                    _ => {}
                }
            }
        }

        // Also verify long font family name in Format Inspector truncates without overlapping Size Stepper.
        s.run_cmd(Cmd::TextBox);
        s.apply_font_action(FontAction::SetFamily(
            "Super Long Presentation Display Family Condensed".into(),
        ));
        s.inspector_state.set_open(true);
        s.inspector_state.select_tab(1);
        let (tree, _) = pergola::view::render(&s, Semantic::LIGHT);
        let insp_x = 1280.0 - INSPECTOR_WIDTH;
        let inner_w = INSPECTOR_WIDTH - 1.0 - 2.0 * space::SM;
        let fam_w = (inner_w - 72.0 - space::XXS).max(80.0);
        let stepper_left = insp_x + 1.0 + space::SM + fam_w + space::XXS;
        for (_, n) in tree.iter() {
            if let Node::Text { rect, content, .. } = n {
                if content.starts_with("Super") && rect.x() >= insp_x {
                    assert!(
                        rect.x() + rect.w() <= stepper_left,
                        "truncated inspector font label '{content}' ({rect:?}) overlaps stepper at x={stepper_left}"
                    );
                }
            }
        }
    }
}
