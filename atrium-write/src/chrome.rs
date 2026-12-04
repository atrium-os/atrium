//! Unified Officina UI chrome for `atrium-write` (`docs/spec/officina-ui.md` §6.3):
//!
//! - [`OfficinaRibbon`] (`72 px` expanded / `32 px` folded) with 6 task tabs
//!   (`Format | Insert | Page | Cite | Review | View`) plus contextual
//!   `Table` / `Image` / `Shape` tabs.
//! - Visual popovers: `GridSizePopover` (`8×6` Table picker), Visual Shape
//!   Picker (`VisualPickerGrid` with mini vector previews for all 12 shapes),
//!   and Quick Styles live-preview gallery (`Normal`, `Heading 1–3`, `Quote`,
//!   `Code`, plus all document styles).
//! - Collapsible scrollable Right Inspector (`InspectorShell`, `248 px`, hidden
//!   by default) with `Format | Styles | Outline` tabs.
//! - Unified bottom `ZoomStatusBar` (`28 px`) with live status readout, view
//!   mode toggles, and interactive Zoom HUD (`Side::Above`).
//! - Universal `CommandPalette` on `Ctrl+Shift+P` (strictly preserving `Ctrl+K`
//!   for Hyperlink and `Ctrl+P` for Print).

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use officina_chrome::{
    officina_palette, AppMark, ArrowEnd, ArrowheadKind, ArrowheadPicker, BorderPreset,
    BorderZonePicker, CommandPalette, CommandPaletteState, DashPatternPicker, DashStyle,
    FontAction, FontCluster, FontClusterState, FontFormat, GridSizePopover, GridSizeState,
    InspectorSection, InspectorShell, InspectorState, InspectorTab, ListKind as ChromeListKind,
    OfficinaRibbon, PaletteEntry, ParagraphAction, ParagraphCluster, ParagraphClusterState,
    ParagraphFormat, QuickAccessAction, QuickAccessBar, RibbonControl, RibbonGroup,
    RibbonOverflowItem, RibbonState, RibbonTab, StatusToggle, StrokeWeightPicker, TextAlign,
    ZoomAction, ZoomState, ZoomStatusBar, INSPECTOR_WIDTH, RIBBON_CONTROL_H, STATUS_BAR_H,
};
use officina_text::model::{
    Align, ArrowEnd as DocArrowEnd, Caps, CaptionKind, Dash as DocDash, HAlign, LineSpacing,
    ListKind, NoteKind, Rel, SectionStart, TextAnchor, VertAlign, Wrap,
};
use pergola::event::{Event, Key, KeyEventKind};
use pergola::geom::{Axis, Point, Rect, Size};
use pergola::layout::{Align as FlexAlign, FlexStyle};
use pergola::node::{Node, TextStyle};
use pergola::popup::Align as PopupAlign;
use pergola::reactive::Mutable;
use pergola::shape::{Paint, PathData, Shape};
use pergola::theme::{font, radius, space, stroke, type_size, Weight};
use pergola::view::{Ctx, View, Widget};
use pergola::widgets::{
    phosphor, Button, ColorWell, MenuButton, MenuItem, MenuState, PanelButton, PickerCard,
    SegmentItem, Segmented, Stepper, TextField, VisualPickerGrid, PANEL_PADDING,
};
use pergola::Color;
use pergola_richtext::editor::{Case, Toggle};

use crate::app::{
    fit_text, group, pane_rows, Cmd, PageCmd, PaneRow, Write, FONT_EFFECTS, FONT_WIDTHS,
    LANGS_EA, OUTLINE_INDENT, OUTLINE_ROW_H, PANE_ROW_H, SHAPES, STYLE_FONTS,
};
use crate::para::{ParaCmd, ParaField, ParaKind};
use crate::refs::RefCmd;
use crate::table::TableCmd;
use crate::tools_bar::ToolCmd;

/// Quick style presets shown at the top of the Quick Styles preview gallery.
pub const QUICK_STYLE_PRESETS: [&str; 6] = [
    "Normal",
    "Heading 1",
    "Heading 2",
    "Heading 3",
    "Quote",
    "Code",
];

/// Persistent UI state for all `officina-chrome` widgets in `atrium-write`.
#[derive(Clone)]
pub struct ChromeState {
    pub ribbon: RibbonState,
    pub inspector: InspectorState,
    pub zoom_hud: ZoomState,
    pub palette: CommandPaletteState,
    pub font_cluster: FontClusterState,
    pub para_cluster: ParagraphClusterState,
    // Ribbon popovers & menus
    pub table_grid_open: Mutable<MenuState>,
    pub table_grid: GridSizeState,
    pub shape_picker_open: Mutable<MenuState>,
    pub shape_picker_cursor: Mutable<usize>,
    pub quick_styles_open: Mutable<MenuState>,
    pub more_font_menu: Mutable<MenuState>,
    pub table_ops_menu: Mutable<MenuState>,
    pub breaks_menu: Mutable<MenuState>,
    pub header_footer_menu: Mutable<MenuState>,
    pub notes_menu: Mutable<MenuState>,
    pub margins_menu: Mutable<MenuState>,
    pub page_size_menu: Mutable<MenuState>,
    pub wrap_menu: Mutable<MenuState>,
    pub lang_ea_menu: Mutable<MenuState>,
    pub layout_more_menu: Mutable<MenuState>,
    pub captions_menu: Mutable<MenuState>,
    pub compare_menu: Mutable<MenuState>,
    pub protect_menu: Mutable<MenuState>,
    pub cell_borders_open: Mutable<MenuState>,
    pub cell_borders_cursor: Mutable<usize>,
    pub cell_shade_open: Mutable<MenuState>,
    // Inspector sections & controls
    pub insp_text_collapsed: Mutable<bool>,
    pub insp_para_collapsed: Mutable<bool>,
    pub insp_shape_collapsed: Mutable<bool>,
    pub insp_page_collapsed: Mutable<bool>,
    pub insp_font_family_menu: Mutable<MenuState>,
    pub insp_font_width_menu: Mutable<MenuState>,
    pub insp_line_spacing_menu: Mutable<MenuState>,
    pub insp_lang_ea_menu: Mutable<MenuState>,
    pub insp_text_color_open: Mutable<MenuState>,
    pub insp_highlight_open: Mutable<MenuState>,
    pub insp_para_shade_open: Mutable<MenuState>,
    pub insp_shape_fill_open: Mutable<MenuState>,
    pub insp_shape_line_open: Mutable<MenuState>,
    pub insp_stroke_weight_open: Mutable<MenuState>,
    pub insp_stroke_weight_cursor: Mutable<usize>,
    pub insp_dash_open: Mutable<MenuState>,
    pub insp_dash_cursor: Mutable<usize>,
    pub insp_arrow_start_open: Mutable<MenuState>,
    pub insp_arrow_start_cursor: Mutable<usize>,
    pub insp_arrow_end_open: Mutable<MenuState>,
    pub insp_arrow_end_cursor: Mutable<usize>,
    /// Show formatting marks (`¶`) toggle on the View tab.
    pub show_marks: Mutable<bool>,
}

impl ChromeState {
    pub fn new() -> Self {
        Self::with_dirty(Arc::new(AtomicBool::new(false)))
    }

    /// Constructs every chrome [`Mutable`] as a sibling of `rev` so any UI
    /// interaction (tab switch, ribbon fold, popover open, zoom drag, inspector
    /// scroll, palette typing) marks the window's dirty flag automatically.
    pub fn from_sibling<T: 'static>(rev: &Mutable<T>) -> Self {
        let m_menu = || rev.sibling(MenuState::default());
        let m_bool = |v| rev.sibling(v);
        let m_usize = |v| rev.sibling(v);
        Self {
            ribbon: RibbonState {
                active_tab: rev.sibling(0),
                collapsed: rev.sibling(false),
                overflow_menu: rev.sibling(MenuState::default()),
            },
            inspector: InspectorState {
                open: rev.sibling(false),
                active_tab: rev.sibling(0),
                scroll: rev.sibling(pergola::widgets::ScrollState::default()),
            },
            zoom_hud: ZoomState {
                zoom: rev.sibling(1.0),
                menu: rev.sibling(MenuState::default()),
                min: 0.25,
                max: 4.0,
                step: 0.05,
            },
            palette: CommandPaletteState {
                open: rev.sibling(false),
                query: rev.sibling(pergola::text_edit::TextEdit::new("")),
                selected: rev.sibling(0),
            },
            font_cluster: FontClusterState {
                family_menu: rev.sibling(MenuState::default()),
                size_edit: rev.sibling(pergola::text_edit::TextEdit::new("11")),
                size_editing: rev.sibling(false),
                text_color_menu: rev.sibling(MenuState::default()),
                highlight_menu: rev.sibling(MenuState::default()),
            },
            para_cluster: ParagraphClusterState {
                spacing_menu: rev.sibling(MenuState::default()),
            },
            table_grid_open: m_menu(),
            table_grid: GridSizeState { cursor: rev.sibling((0, 0)) },
            shape_picker_open: m_menu(),
            shape_picker_cursor: m_usize(0),
            quick_styles_open: m_menu(),
            more_font_menu: m_menu(),
            table_ops_menu: m_menu(),
            breaks_menu: m_menu(),
            header_footer_menu: m_menu(),
            notes_menu: m_menu(),
            margins_menu: m_menu(),
            page_size_menu: m_menu(),
            wrap_menu: m_menu(),
            lang_ea_menu: m_menu(),
            layout_more_menu: m_menu(),
            captions_menu: m_menu(),
            compare_menu: m_menu(),
            protect_menu: m_menu(),
            cell_borders_open: m_menu(),
            cell_borders_cursor: m_usize(0),
            cell_shade_open: m_menu(),
            insp_text_collapsed: m_bool(false),
            insp_para_collapsed: m_bool(false),
            insp_shape_collapsed: m_bool(false),
            insp_page_collapsed: m_bool(false),
            insp_font_family_menu: m_menu(),
            insp_font_width_menu: m_menu(),
            insp_line_spacing_menu: m_menu(),
            insp_lang_ea_menu: m_menu(),
            insp_text_color_open: m_menu(),
            insp_highlight_open: m_menu(),
            insp_para_shade_open: m_menu(),
            insp_shape_fill_open: m_menu(),
            insp_shape_line_open: m_menu(),
            insp_stroke_weight_open: m_menu(),
            insp_stroke_weight_cursor: m_usize(0),
            insp_dash_open: m_menu(),
            insp_dash_cursor: m_usize(0),
            insp_arrow_start_open: m_menu(),
            insp_arrow_start_cursor: m_usize(0),
            insp_arrow_end_open: m_menu(),
            insp_arrow_end_cursor: m_usize(0),
            show_marks: m_bool(false),
        }
    }

    pub fn with_dirty(dirty: Arc<AtomicBool>) -> Self {
        let m_menu = || Mutable::with_dirty(MenuState::default(), dirty.clone());
        let m_bool = |v| Mutable::with_dirty(v, dirty.clone());
        let m_usize = |v| Mutable::with_dirty(v, dirty.clone());
        Self {
            ribbon: RibbonState::with_dirty(dirty.clone()),
            inspector: InspectorState::with_dirty(false, dirty.clone()),
            zoom_hud: ZoomState::with_dirty(1.0, dirty.clone()),
            palette: CommandPaletteState::with_dirty(dirty.clone()),
            font_cluster: FontClusterState::with_dirty(dirty.clone()),
            para_cluster: ParagraphClusterState::with_dirty(dirty.clone()),
            table_grid_open: m_menu(),
            table_grid: GridSizeState::with_dirty(dirty.clone()),
            shape_picker_open: m_menu(),
            shape_picker_cursor: m_usize(0),
            quick_styles_open: m_menu(),
            more_font_menu: m_menu(),
            table_ops_menu: m_menu(),
            breaks_menu: m_menu(),
            header_footer_menu: m_menu(),
            notes_menu: m_menu(),
            margins_menu: m_menu(),
            page_size_menu: m_menu(),
            wrap_menu: m_menu(),
            lang_ea_menu: m_menu(),
            layout_more_menu: m_menu(),
            captions_menu: m_menu(),
            compare_menu: m_menu(),
            protect_menu: m_menu(),
            cell_borders_open: m_menu(),
            cell_borders_cursor: m_usize(0),
            cell_shade_open: m_menu(),
            insp_text_collapsed: m_bool(false),
            insp_para_collapsed: m_bool(false),
            insp_shape_collapsed: m_bool(false),
            insp_page_collapsed: m_bool(false),
            insp_font_family_menu: m_menu(),
            insp_font_width_menu: m_menu(),
            insp_line_spacing_menu: m_menu(),
            insp_lang_ea_menu: m_menu(),
            insp_text_color_open: m_menu(),
            insp_highlight_open: m_menu(),
            insp_para_shade_open: m_menu(),
            insp_shape_fill_open: m_menu(),
            insp_shape_line_open: m_menu(),
            insp_stroke_weight_open: m_menu(),
            insp_stroke_weight_cursor: m_usize(0),
            insp_dash_open: m_menu(),
            insp_dash_cursor: m_usize(0),
            insp_arrow_start_open: m_menu(),
            insp_arrow_start_cursor: m_usize(0),
            insp_arrow_end_open: m_menu(),
            insp_arrow_end_cursor: m_usize(0),
            show_marks: m_bool(false),
        }
    }
}

impl Default for ChromeState {
    fn default() -> Self {
        Self::new()
    }
}

/// Converts a 24-bit `0xRRGGBB` document color into a Pergola `Color`.
pub fn rgb_u32_to_color(rgb: u32) -> Color {
    Color::from_srgb8(((rgb >> 16) & 0xFF) as u8, ((rgb >> 8) & 0xFF) as u8, (rgb & 0xFF) as u8)
}

/// Converts a Pergola `Color` into a 24-bit `0xRRGGBB` document color.
pub fn color_to_rgb_u32(c: Color) -> u32 {
    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    (ch(c.r) << 16) | (ch(c.g) << 8) | ch(c.b)
}

fn push_cmd_fn(cmds: &Arc<std::sync::Mutex<Vec<Cmd>>>, cmd: Cmd) -> impl Fn() + Send + Sync + 'static {
    let cmds = cmds.clone();
    move || {
        if let Ok(mut q) = cmds.lock() {
            q.push(cmd);
        }
    }
}

fn push_cmd_now(cmds: &Arc<std::sync::Mutex<Vec<Cmd>>>, cmd: Cmd) {
    if let Ok(mut q) = cmds.lock() {
        q.push(cmd);
    }
}

fn align_to_chrome(a: Align) -> TextAlign {
    match a {
        Align::Start => TextAlign::Left,
        Align::Center => TextAlign::Center,
        Align::End => TextAlign::Right,
        Align::Justify => TextAlign::Justify,
    }
}

fn align_from_chrome(a: TextAlign) -> Align {
    match a {
        TextAlign::Left => Align::Start,
        TextAlign::Center => Align::Center,
        TextAlign::Right => Align::End,
        TextAlign::Justify => Align::Justify,
    }
}

fn line_spacing_to_f32(ls: LineSpacing) -> f32 {
    match ls {
        LineSpacing::Multiple(pct) => (pct as f32) / 100.0,
        _ => 1.15,
    }
}

fn doc_dash_to_chrome(d: DocDash) -> DashStyle {
    match d {
        DocDash::Solid => DashStyle::Solid,
        DocDash::Dash => DashStyle::Dash,
        DocDash::Dot => DashStyle::Dot,
        DocDash::DashDot => DashStyle::DashDot,
        DocDash::LongDash => DashStyle::LongDash,
    }
}

pub fn dash_index_to_doc(idx: u8) -> DocDash {
    match idx {
        1 => DocDash::Dash,
        2 => DocDash::Dot,
        3 => DocDash::DashDot,
        4 => DocDash::LongDash,
        _ => DocDash::Solid,
    }
}

fn dash_chrome_to_index(d: DashStyle) -> u8 {
    match d {
        DashStyle::Solid => 0,
        DashStyle::Dash => 1,
        DashStyle::Dot => 2,
        DashStyle::DashDot => 3,
        DashStyle::LongDash => 4,
    }
}

fn doc_arrow_to_chrome(a: DocArrowEnd) -> ArrowheadKind {
    match a {
        DocArrowEnd::None => ArrowheadKind::None,
        DocArrowEnd::Triangle => ArrowheadKind::SolidTriangle,
        DocArrowEnd::Stealth => ArrowheadKind::Stealth,
        DocArrowEnd::Open => ArrowheadKind::OpenChevron,
        DocArrowEnd::Diamond => ArrowheadKind::Diamond,
        DocArrowEnd::Oval => ArrowheadKind::Circle,
    }
}

pub fn arrow_index_to_doc(idx: u8) -> DocArrowEnd {
    match idx {
        1 => DocArrowEnd::Open,
        2 => DocArrowEnd::Triangle,
        3 => DocArrowEnd::Stealth,
        4 => DocArrowEnd::Diamond,
        5 => DocArrowEnd::Oval,
        _ => DocArrowEnd::None,
    }
}

fn arrow_chrome_to_index(k: ArrowheadKind) -> u8 {
    match k {
        ArrowheadKind::None => 0,
        ArrowheadKind::OpenChevron => 1,
        ArrowheadKind::SolidTriangle => 2,
        ArrowheadKind::Stealth => 3,
        ArrowheadKind::Diamond => 4,
        ArrowheadKind::Circle => 5,
        ArrowheadKind::Bar | ArrowheadKind::CrowsFoot => 1,
    }
}

/// Exact rendered width of a Tier-2 labeled `MenuButton` / `PanelButton` at `h = RIBBON_CONTROL_H`.
fn trigger_width(label: &str, lead: Option<char>) -> f32 {
    let mut mb = MenuButton::new(label, Mutable::new(MenuState::default()), Vec::new(), |_| {})
        .height(RIBBON_CONTROL_H);
    if let Some(ch) = lead {
        mb = mb.lead(ch);
    }
    mb.natural_width()
}

/// Exact rendered width of a Tier-2 ghost button with optional leading 16 pt Phosphor icon.
fn ghost_btn_width(label: &str, lead: Option<char>) -> f32 {
    let st = TextStyle {
        family: font::SANS.into(),
        size: type_size::MD,
        weight: Weight::Medium,
        color: Color::TRANSPARENT,
    };
    let lw = Node::measure_text(label, &st).w;
    let iw = lead.map_or(0.0, |_| 16.0 + space::XXS);
    (18.0 + iw + lw).ceil().max(RIBBON_CONTROL_H)
}

/// Truncates `label` with an ellipsis so a `MenuButton` / `PanelButton` of
/// height `h` and optional leading icon fits strictly inside `max_w`.
fn truncate_trigger_label(label: &str, lead: Option<char>, max_w: f32, h: f32) -> String {
    let fits = |cand: &str| {
        let mut mb = MenuButton::new(cand, Mutable::new(MenuState::default()), Vec::new(), |_| {})
            .width(max_w)
            .height(h);
        if let Some(ch) = lead {
            mb = mb.lead(ch);
        }
        mb.natural_width() <= max_w + 0.5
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

/// Maps [`BorderPreset`] to a stable `u8` index for [`Cmd::CellBorderPreset`].
pub fn border_preset_to_u8(p: BorderPreset) -> u8 {
    match p {
        BorderPreset::All => 0,
        BorderPreset::Outer => 1,
        BorderPreset::Inner => 2,
        BorderPreset::Top => 3,
        BorderPreset::Bottom => 4,
        BorderPreset::Left => 5,
        BorderPreset::Right => 6,
        BorderPreset::ThickOuter => 7,
        BorderPreset::None => 8,
    }
}

/// Draws a crisp mini vector preview of `SHAPES[idx]` inside `r` for the
/// Visual Shape Picker (`VisualPickerGrid`).
fn draw_shape_thumbnail(ctx: &mut Ctx, r: Rect, idx: usize) {
    let t = ctx.theme;
    let stroke_col = t.text_primary();
    let fill_col = t.accent_bg();
    let cx = r.x() + r.w() * 0.5;
    let cy = r.y() + r.h() * 0.5;
    let pad = 4.0;
    let x0 = r.x() + pad;
    let y0 = r.y() + pad;
    let x1 = (r.x() + r.w() - pad).max(x0 + 6.0);
    let y1 = (r.y() + r.h() - pad).max(y0 + 6.0);
    let bw = x1 - x0;
    let bh = y1 - y0;

    let emit_poly = |ctx: &mut Ctx, pts: &[(f32, f32)]| {
        if pts.len() < 3 {
            return;
        }
        let mut p = PathData::new().move_to(pts[0].0, pts[0].1);
        for &(px, py) in &pts[1..] {
            p = p.line_to(px, py);
        }
        p = p.close();
        let shape = Shape::new(p).fill(Paint::Solid(fill_col));
        for fp in shape.fills() {
            ctx.add(Node::Fill(Arc::new(fp)));
        }
        for i in 0..pts.len() {
            let a = pts[i];
            let b = pts[(i + 1) % pts.len()];
            ctx.add(Node::Path { p0: a, p1: b, width: 1.4, color: stroke_col });
        }
    };

    match SHAPES.get(idx).map(|s| s.1).unwrap_or("rect") {
        "rect" => {
            ctx.add(Node::Rect { rect: Rect::new(x0, y0, bw, bh), fill: stroke_col, radius: 1.0 });
            ctx.add(Node::Rect {
                rect: Rect::new(x0 + 1.5, y0 + 1.5, (bw - 3.0).max(1.0), (bh - 3.0).max(1.0)),
                fill: fill_col,
                radius: 0.0,
            });
        }
        "roundRect" => {
            ctx.add(Node::Rect { rect: Rect::new(x0, y0, bw, bh), fill: stroke_col, radius: 5.0 });
            ctx.add(Node::Rect {
                rect: Rect::new(x0 + 1.5, y0 + 1.5, (bw - 3.0).max(1.0), (bh - 3.0).max(1.0)),
                fill: fill_col,
                radius: 3.5,
            });
        }
        "ellipse" => {
            let rx = bw * 0.5;
            let ry = bh * 0.45;
            let outer = Shape::new(PathData::ellipse(Point::new(cx, cy), rx, ry))
                .fill(Paint::Solid(stroke_col));
            for fp in outer.fills() {
                ctx.add(Node::Fill(Arc::new(fp)));
            }
            let inner = Shape::new(PathData::ellipse(
                Point::new(cx, cy),
                (rx - 1.5).max(1.0),
                (ry - 1.5).max(1.0),
            ))
            .fill(Paint::Solid(fill_col));
            for fp in inner.fills() {
                ctx.add(Node::Fill(Arc::new(fp)));
            }
        }
        "triangle" => {
            emit_poly(ctx, &[(cx, y0), (x1, y1), (x0, y1)]);
        }
        "diamond" => {
            emit_poly(ctx, &[(cx, y0), (x1, cy), (cx, y1), (x0, cy)]);
        }
        "rightArrow" => {
            let ym1 = y0 + bh * 0.28;
            let ym2 = y0 + bh * 0.72;
            let xm = x0 + bw * 0.56;
            emit_poly(
                ctx,
                &[(x0, ym1), (xm, ym1), (xm, y0), (x1, cy), (xm, y1), (xm, ym2), (x0, ym2)],
            );
        }
        "star5" => {
            let mut pts = Vec::with_capacity(10);
            let r_out = bw.min(bh) * 0.5;
            let r_in = r_out * 0.42;
            for k in 0..10 {
                let ang = -std::f32::consts::FRAC_PI_2 + (k as f32) * std::f32::consts::PI / 5.0;
                let rad = if k % 2 == 0 { r_out } else { r_in };
                pts.push((cx + rad * ang.cos(), cy + rad * ang.sin()));
            }
            emit_poly(ctx, &pts);
        }
        "wedgeRectCallout" => {
            let yb = y0 + bh * 0.72;
            emit_poly(
                ctx,
                &[
                    (x0, y0),
                    (x1, y0),
                    (x1, yb),
                    (x0 + bw * 0.48, yb),
                    (x0 + bw * 0.22, y1),
                    (x0 + bw * 0.28, yb),
                    (x0, yb),
                ],
            );
        }
        "heart" => {
            emit_poly(
                ctx,
                &[
                    (cx, y0 + bh * 0.28),
                    (x0 + bw * 0.72, y0),
                    (x1, y0 + bh * 0.30),
                    (cx, y1),
                    (x0, y0 + bh * 0.30),
                    (x0 + bw * 0.28, y0),
                ],
            );
        }
        "line" => {
            ctx.add(Node::Path { p0: (x0, y1), p1: (x1, y0), width: 1.8, color: stroke_col });
        }
        "arrow" => {
            ctx.add(Node::Path { p0: (x0, y1), p1: (x1, y0), width: 1.6, color: stroke_col });
            ctx.add(Node::Path {
                p0: (x1 - 7.0, y0 + 1.0),
                p1: (x1, y0),
                width: 1.6,
                color: stroke_col,
            });
            ctx.add(Node::Path {
                p0: (x1 - 1.0, y0 + 7.0),
                p1: (x1, y0),
                width: 1.6,
                color: stroke_col,
            });
        }
        _ => {
            // Text Box: dashed-look frame + "T" glyph
            ctx.add(Node::Rect { rect: Rect::new(x0, y0, bw, bh), fill: t.border_strong(), radius: 2.0 });
            ctx.add(Node::Rect {
                rect: Rect::new(x0 + 1.0, y0 + 1.0, (bw - 2.0).max(1.0), (bh - 2.0).max(1.0)),
                fill: t.bg_canvas(),
                radius: 1.0,
            });
            let ts = TextStyle {
                family: font::SANS.into(),
                size: type_size::SM,
                weight: Weight::Semibold,
                color: stroke_col,
            };
            let m = Node::measure_text("T", &ts);
            ctx.add(Node::Text {
                rect: Rect::new(cx - m.w * 0.5, cy - m.h * 0.5, m.w, m.h),
                content: "T".into(),
                style: ts,
            });
        }
    }
}

impl Write {
    /// Current vertical height occupied by the top Ribbon (`72 px` expanded,
    /// `32 px` folded).
    pub fn ribbon_height(&self) -> f32 {
        self.chrome.ribbon.height()
    }

    /// Whether the unified Right Inspector (`Format | Styles | Outline`) is
    /// currently visible.
    pub fn inspector_open(&self) -> bool {
        self.chrome.inspector.is_open() || self.pane.get() || self.outline.get()
    }

    /// Keeps `chrome.zoom_hud` synchronized with `self.zoom`.
    pub(crate) fn sync_zoom_hud(&self) {
        let z = self.zoom.get() as f64;
        if (self.chrome.zoom_hud.zoom.get() - z).abs() > 1e-4 {
            self.chrome.zoom_hud.zoom.set(z);
        }
    }

    /// Computes and applies `Fit Width` or `Fit Page` zoom based on viewport
    /// and current section page dimensions.
    pub(crate) fn apply_zoom_fit(&self, fit_page: bool) {
        let (w, h) = self.size.get();
        let pr = self.pages_rect(w, h);
        let setup = self.doc.borrow().ed.borrow().section_page();
        // Twips to CSS px at 96 dpi: 1 pt = 20 twips, 96/72 = 4/3 => twips / 15.0.
        let page_w_px = (setup.width.max(1440) as f32) / 15.0;
        let page_h_px = (setup.height.max(1440) as f32) / 15.0;
        let zw = ((pr.w() - 48.0).max(100.0) / page_w_px).clamp(0.25, 4.0);
        let z = if fit_page {
            let zh = ((pr.h() - 32.0).max(100.0) / page_h_px).clamp(0.25, 4.0);
            zw.min(zh).clamp(0.25, 4.0)
        } else {
            zw
        };
        let rounded = ((z * 20.0).round() / 20.0).clamp(0.25, 4.0);
        self.zoom.set(rounded);
        self.sync_zoom_hud();
        let pct = (rounded * 100.0).round() as u32;
        self.status(&format!("Zoom {pct}% ({})", if fit_page { "Fit Page" } else { "Fit Width" }));
    }

    /// Command Palette entries exposing every Write command cleanly.
    pub fn palette_entries(&self) -> Vec<PaletteEntry<Cmd>> {
        vec![
            // File
            PaletteEntry::new("Open Document…", Cmd::Open).category("File").shortcut("Ctrl+O"),
            PaletteEntry::new("Save", Cmd::Save).category("File").shortcut("Ctrl+S"),
            PaletteEntry::new("Save As…", Cmd::SaveAs).category("File").shortcut("Ctrl+Shift+S"),
            PaletteEntry::new("Export PDF…", Cmd::ExportPdf).category("File"),
            PaletteEntry::new("PDF Export Options…", Cmd::Tool(ToolCmd::PdfOptsOpen)).category("File"),
            PaletteEntry::new("Print…", Cmd::Print).category("File").shortcut("Ctrl+P"),
            PaletteEntry::new("Document Properties…", Cmd::Tool(ToolCmd::PropsOpen)).category("File"),
            // Edit & History
            PaletteEntry::new("Undo", Cmd::Undo).category("Edit").shortcut("Ctrl+Z"),
            PaletteEntry::new("Redo", Cmd::Redo).category("Edit").shortcut("Ctrl+Shift+Z"),
            PaletteEntry::new("Find and Replace", Cmd::FindOpen).category("Edit").shortcut("Ctrl+F"),
            PaletteEntry::new("Go To…", Cmd::Tool(ToolCmd::GoToOpen)).category("Edit").shortcut("Ctrl+G"),
            // Format
            PaletteEntry::new("Bold", Cmd::Toggle(Toggle::Bold)).category("Format").shortcut("Ctrl+B"),
            PaletteEntry::new("Italic", Cmd::Toggle(Toggle::Italic)).category("Format").shortcut("Ctrl+I"),
            PaletteEntry::new("Underline", Cmd::Toggle(Toggle::Underline)).category("Format").shortcut("Ctrl+U"),
            PaletteEntry::new("Strikethrough", Cmd::Toggle(Toggle::Strike)).category("Format"),
            PaletteEntry::new("Superscript", Cmd::Toggle(Toggle::Superscript)).category("Format"),
            PaletteEntry::new("Subscript", Cmd::Toggle(Toggle::Subscript)).category("Format"),
            PaletteEntry::new("Clear Formatting", Cmd::ClearFormatting).category("Format"),
            PaletteEntry::new("Format Painter", Cmd::FormatPainter).category("Format"),
            PaletteEntry::new("Font Options…", Cmd::FontOpen).category("Format").shortcut("Ctrl+D"),
            PaletteEntry::new("Paragraph Options…", Cmd::Para(ParaCmd::Open(ParaKind::Paragraph))).category("Format"),
            PaletteEntry::new("Borders and Shading…", Cmd::Para(ParaCmd::Open(ParaKind::Borders))).category("Format"),
            PaletteEntry::new("Tabs…", Cmd::Para(ParaCmd::Open(ParaKind::Tabs))).category("Format"),
            PaletteEntry::new("Bullets and Numbering…", Cmd::Para(ParaCmd::Open(ParaKind::Lists))).category("Format"),
            PaletteEntry::new("Bulleted List", Cmd::List(ListKind::Bullet)).category("Format"),
            PaletteEntry::new("Numbered List", Cmd::List(ListKind::Numbered)).category("Format"),
            PaletteEntry::new("Align Left", Cmd::Align(Align::Start)).category("Format"),
            PaletteEntry::new("Align Center", Cmd::Align(Align::Center)).category("Format"),
            PaletteEntry::new("Align Right", Cmd::Align(Align::End)).category("Format"),
            PaletteEntry::new("Justify", Cmd::Align(Align::Justify)).category("Format"),
            PaletteEntry::new("Style: Normal", Cmd::QuickStylePreset(0)).category("Styles"),
            PaletteEntry::new("Style: Heading 1", Cmd::QuickStylePreset(1)).category("Styles"),
            PaletteEntry::new("Style: Heading 2", Cmd::QuickStylePreset(2)).category("Styles"),
            PaletteEntry::new("Style: Heading 3", Cmd::QuickStylePreset(3)).category("Styles"),
            PaletteEntry::new("Style: Quote", Cmd::QuickStylePreset(4)).category("Styles"),
            PaletteEntry::new("Style: Code", Cmd::QuickStylePreset(5)).category("Styles"),
            PaletteEntry::new("Edit Styles…", Cmd::StyleOpen).category("Styles"),
            // Insert
            PaletteEntry::new("Insert Table (3×3)", Cmd::InsertTable(3, 3)).category("Insert"),
            PaletteEntry::new("Insert Picture…", Cmd::InsertPicture).category("Insert"),
            PaletteEntry::new("Insert Shape…", Cmd::ShapeOpen).category("Insert"),
            PaletteEntry::new("Insert Text Box", Cmd::ShapeInsert(SHAPES.len() - 1)).category("Insert"),
            PaletteEntry::new("Insert Hyperlink…", Cmd::Refs(RefCmd::LinkOpen)).category("Insert").shortcut("Ctrl+K"),
            PaletteEntry::new("Insert Page Break", Cmd::PageBreak).category("Insert").shortcut("Ctrl+Enter"),
            PaletteEntry::new("Insert Column Break", Cmd::ColumnBreak).category("Insert"),
            PaletteEntry::new("Insert Section Break", Cmd::SectionBreak(SectionStart::NextPage)).category("Insert"),
            PaletteEntry::new("Header and Footer…", Cmd::MarginOpen).category("Insert"),
            PaletteEntry::new("Toggle Page Numbers", Cmd::PageNumbers).category("Insert"),
            PaletteEntry::new("Insert Equation…", Cmd::Refs(RefCmd::EquationOpen)).category("Insert").shortcut("Alt+="),
            PaletteEntry::new("Insert Comment", Cmd::CommentAdd).category("Insert"),
            PaletteEntry::new("Table Tools…", Cmd::Para(ParaCmd::Open(ParaKind::Table))).category("Insert"),
            // Layout
            PaletteEntry::new("Orientation: Portrait", Cmd::Page(PageCmd::Portrait)).category("Layout"),
            PaletteEntry::new("Orientation: Landscape", Cmd::Page(PageCmd::Landscape)).category("Layout"),
            PaletteEntry::new("Page Size: A4", Cmd::Page(PageCmd::A4)).category("Layout"),
            PaletteEntry::new("Page Size: Letter", Cmd::Page(PageCmd::Letter)).category("Layout"),
            PaletteEntry::new("Margins: Normal (1 in)", Cmd::Page(PageCmd::Margins(1440))).category("Layout"),
            PaletteEntry::new("Margins: Narrow (0.5 in)", Cmd::Page(PageCmd::Margins(720))).category("Layout"),
            PaletteEntry::new("One Column", Cmd::Columns(1)).category("Layout"),
            PaletteEntry::new("Two Columns", Cmd::Columns(2)).category("Layout"),
            PaletteEntry::new("Three Columns", Cmd::Columns(3)).category("Layout"),
            PaletteEntry::new("Page Background…", Cmd::Para(ParaCmd::Open(ParaKind::Page))).category("Layout"),
            PaletteEntry::new("Toggle Line Numbers", Cmd::Para(ParaCmd::LineNumbers)).category("Layout"),
            PaletteEntry::new("Toggle Hyphenation", Cmd::Para(ParaCmd::Hyphenation)).category("Layout"),
            // References
            PaletteEntry::new("Insert / Update Table of Contents", Cmd::Toc).category("References"),
            PaletteEntry::new("Table of Contents Options…", Cmd::Refs(RefCmd::TocOpen)).category("References"),
            PaletteEntry::new("Insert Footnote", Cmd::NoteInsert(NoteKind::Foot)).category("References"),
            PaletteEntry::new("Insert Endnote", Cmd::NoteInsert(NoteKind::End)).category("References"),
            PaletteEntry::new("Note Settings…", Cmd::Refs(RefCmd::NoteSettingsOpen)).category("References"),
            PaletteEntry::new("Cross-Reference…", Cmd::XrefOpen).category("References"),
            PaletteEntry::new("Bookmark…", Cmd::Refs(RefCmd::BookmarkOpen)).category("References"),
            PaletteEntry::new("Figure Caption", Cmd::Caption(CaptionKind::Figure)).category("References"),
            PaletteEntry::new("Table Caption", Cmd::Caption(CaptionKind::Table)).category("References"),
            PaletteEntry::new("Citation…", Cmd::Refs(RefCmd::CitationOpen)).category("References"),
            PaletteEntry::new("Bibliography…", Cmd::Refs(RefCmd::BibOpen)).category("References"),
            PaletteEntry::new("Index…", Cmd::Refs(RefCmd::IndexOpen)).category("References"),
            // Review
            PaletteEntry::new("Spell Check", Cmd::SpellOpen).category("Review"),
            PaletteEntry::new("Word Count…", Cmd::Tool(ToolCmd::WordCountOpen)).category("Review"),
            PaletteEntry::new("AutoCorrect…", Cmd::Tool(ToolCmd::AutoCorrectOpen)).category("Review"),
            PaletteEntry::new("Toggle Track Changes", Cmd::TrackToggle).category("Review").shortcut("Ctrl+Shift+E"),
            PaletteEntry::new("Review Changes", Cmd::ReviewOpen).category("Review"),
            PaletteEntry::new("Accept Change", Cmd::ReviewAccept).category("Review"),
            PaletteEntry::new("Reject Change", Cmd::ReviewReject).category("Review"),
            PaletteEntry::new("Compare with…", Cmd::CompareWith).category("Review"),
            PaletteEntry::new("Merge with…", Cmd::MergeWith).category("Review"),
            PaletteEntry::new("Three-Way Merge…", Cmd::MergeWithBase).category("Review"),
            PaletteEntry::new("Mail Merge…", Cmd::Tool(ToolCmd::MailMergeOpen)).category("Review"),
            PaletteEntry::new("Password / Protect…", Cmd::PasswordOpen).category("Review"),
            PaletteEntry::new("Restrict Editing…", Cmd::Tool(ToolCmd::RestrictOpen)).category("Review"),
            PaletteEntry::new("Mark as Final", Cmd::Tool(ToolCmd::MarkFinalToggle)).category("Review"),
            PaletteEntry::new("Accessibility Checker…", Cmd::Tool(ToolCmd::AccessibilityOpen)).category("Review"),
            PaletteEntry::new("Document Inspector…", Cmd::Tool(ToolCmd::InspectorOpen)).category("Review"),
            // View
            PaletteEntry::new("Toggle Inspector", Cmd::InspectorToggle).category("View").shortcut("Ctrl+Alt+I"),
            PaletteEntry::new("Format Inspector", Cmd::InspectorTab(0)).category("View"),
            PaletteEntry::new("Styles Pane", Cmd::StylesPane).category("View"),
            PaletteEntry::new("Outline Pane", Cmd::OutlinePane).category("View"),
            PaletteEntry::new("Toggle Ruler", Cmd::Para(ParaCmd::Ruler)).category("View"),
            PaletteEntry::new("Show Formatting Marks (¶)", Cmd::FormattingMarksToggle).category("View"),
            PaletteEntry::new("Continuous View", Cmd::Continuous).category("View"),
            PaletteEntry::new("Read Mode", Cmd::ReadMode).category("View"),
            PaletteEntry::new("Zoom 100%", Cmd::Tool(ToolCmd::ZoomReset)).category("View").shortcut("Ctrl+0"),
            PaletteEntry::new("Zoom Fit Width", Cmd::ZoomFitWidth).category("View"),
            PaletteEntry::new("Zoom Fit Page", Cmd::ZoomFitPage).category("View").shortcut("Ctrl+Shift+0"),
        ]
    }

    /// Handles global Officina chrome keyboard shortcuts (`Ctrl+Shift+P` Command
    /// Palette before `Ctrl+P` Print, `Ctrl+F1` Ribbon fold, `Ctrl+Alt+I`
    /// Inspector, `Ctrl+=/-/0/Shift+0` Zoom) while strictly preserving `Ctrl+K`
    /// for Hyperlink.
    ///
    /// Returns `true` if the event was consumed.
    pub fn handle_key_event(&self, ev: &Event) -> bool {
        // 1. If Command Palette is open, let it handle Up/Down/Enter/Escape first.
        if self.chrome.palette.is_open() {
            let entries = self.palette_entries();
            if let Some(maybe_cmd) = self.chrome.palette.handle_key(ev, &entries) {
                if let Some(cmd) = maybe_cmd {
                    push_cmd_now(&self.cmds, cmd);
                }
                self.changed();
                return true;
            }
            // Ctrl+Shift+P while open closes it cleanly.
            if CommandPaletteState::is_trigger_shortcut(ev) {
                self.chrome.palette.close();
                self.changed();
                return true;
            }
            return false;
        }

        // 2. Universal Command Palette trigger: Ctrl+Shift+P / Cmd+Shift+P
        //    Matched strictly BEFORE Ctrl+P Print!
        if CommandPaletteState::is_trigger_shortcut(ev) {
            self.chrome.palette.open();
            self.changed();
            return true;
        }

        // 3. Ribbon fold / unfold: Ctrl+F1 / Cmd+F1
        if self.chrome.ribbon.handle_shortcut(ev) {
            self.changed();
            return true;
        }

        let Event::Key {
            kind: KeyEventKind::Down,
            key,
            modifiers,
            chars,
        } = ev
        else {
            return false;
        };

        let accel = modifiers.ctrl || modifiers.meta;
        if !accel {
            return false;
        }

        // 4. Print: Ctrl+P / Cmd+P strictly with !modifiers.shift && !modifiers.alt
        if *key == Key::Char && !modifiers.shift && !modifiers.alt && chars.eq_ignore_ascii_case("p") {
            push_cmd_now(&self.cmds, Cmd::Print);
            self.changed();
            return true;
        }

        // 5. Toggle Inspector: Ctrl+Alt+I / Cmd+Alt+I
        if *key == Key::Char && modifiers.alt && !modifiers.shift && chars.eq_ignore_ascii_case("i") {
            push_cmd_now(&self.cmds, Cmd::InspectorToggle);
            self.changed();
            return true;
        }

        // 6. Zoom shortcuts (Ctrl+=, Ctrl+-, Ctrl+0, Ctrl+Shift+0)
        if *key == Key::Char && !modifiers.alt {
            if chars == "=" || chars == "+" {
                push_cmd_now(&self.cmds, Cmd::Tool(ToolCmd::ZoomIn));
                self.changed();
                return true;
            }
            if chars == "-" || chars == "_" {
                push_cmd_now(&self.cmds, Cmd::Tool(ToolCmd::ZoomOut));
                self.changed();
                return true;
            }
            if chars == "0" || chars == ")" {
                if modifiers.shift {
                    push_cmd_now(&self.cmds, Cmd::ZoomFitPage);
                } else {
                    push_cmd_now(&self.cmds, Cmd::Tool(ToolCmd::ZoomReset));
                }
                self.changed();
                return true;
            }
        }

        // Note: Ctrl+K is NEVER intercepted here so it reaches Hyperlink cleanly!
        false
    }

    /// Renders the unified 72 px (32 px collapsed) [`OfficinaRibbon`].
    pub(crate) fn render_ribbon(&self, ctx: &mut Ctx, w: f32) {
        let cmds = self.cmds.clone();
        let (
            doc_name,
            doc_dirty,
            can_undo,
            undo_label,
            can_redo,
            cf,
            pf,
            style_name,
            para_styles,
            list_kind,
            painting,
            in_table,
            on_note,
            has_toc,
            caption_lists,
            sec,
            page,
            pic,
            shape_on,
            tracking,
            continuous,
            reading,
            line_numbers,
            hyphenate,
            cell_shade,
            cell_header,
        ) = {
            let d = self.doc.borrow();
            let e = d.ed.borrow();
            let cf = e.format_at_caret();
            let pf = e.para_format_at_caret();
            let para_styles = e.para_styles();
            let p = e.doc.para(e.caret.block);
            let style_name = p
                .and_then(|p| e.doc.styles.styles.get(p.style as usize))
                .map(|s| s.name.to_string())
                .unwrap_or_else(|| "Normal".into());
            let list_kind = match e.list_of(e.caret.block).map(|l| l.kind) {
                Some(ListKind::Bullet) => ChromeListKind::Bullet,
                Some(ListKind::Numbered) => ChromeListKind::Numbered,
                None => ChromeListKind::None,
            };
            let cell = e.doc.cell(e.caret.block);
            let in_table = cell.is_some();
            let cell_shade = cell.and_then(|c| c.look.shading.flatten());
            let cell_header = cell.is_some_and(|c| c.row_look.header);
            let on_note = e.note_at_caret().is_some();
            let mut has_toc = false;
            let mut caption_lists = [false; 3];
            for para in e.doc.blocks.iter().filter_map(|b| b.as_para()) {
                has_toc |= para.props.toc.is_some();
                if let Some(kind) = para.props.figure_list {
                    caption_lists[kind as usize] = true;
                }
            }
            let sec = e.section();
            let page = e.section_page();
            let pic = e.picture_at_caret().map(|x| x.2.float);
            let shape_on = e.shape_at_caret().is_some();
            (
                d.name.clone(),
                d.dirty,
                e.history.can_undo(),
                e.history.undo_label().map(str::to_string),
                e.history.can_redo(),
                cf,
                pf,
                style_name,
                para_styles,
                list_kind,
                e.painter.is_some(),
                in_table,
                on_note,
                has_toc,
                caption_lists,
                sec,
                page,
                pic,
                shape_on,
                e.doc.tracking,
                e.continuous,
                e.reading,
                e.doc.settings.line_numbers.is_some(),
                e.doc.settings.hyphenate,
                cell_shade,
                cell_header,
            )
        };

        let qa = QuickAccessBar::new()
            .open(push_cmd_fn(&cmds, Cmd::Open))
            .save(doc_dirty, push_cmd_fn(&cmds, Cmd::Save))
            .save_as(push_cmd_fn(&cmds, Cmd::SaveAs))
            .action(QuickAccessAction::new(
                "Export PDF",
                phosphor::FILE_PDF,
                "Export PDF…",
                push_cmd_fn(&cmds, Cmd::ExportPdf),
            ))
            .print(push_cmd_fn(&cmds, Cmd::Print))
            .undo(can_undo, undo_label.as_deref(), push_cmd_fn(&cmds, Cmd::Undo))
            .redo(can_redo, push_cmd_fn(&cmds, Cmd::Redo));

        // ── Tab 0: Home ──────────────────────────────────────────────────────
        let font_fmt = FontFormat {
            family: cf.family.to_string(),
            size: cf.size as f64 / 2.0,
            bold: cf.bold,
            italic: cf.italic,
            underline: cf.underline,
            strikethrough: cf.strike || cf.dstrike,
            text_color: if cf.color == 0 { None } else { Some(rgb_u32_to_color(cf.color)) },
            highlight_color: cf.highlight.map(rgb_u32_to_color),
        };
        let families: Vec<String> = STYLE_FONTS.iter().map(|s| (*s).to_string()).collect();
        let fc_probe = FontCluster::new(font_fmt.clone(), self.chrome.font_cluster.clone(), |_| {})
            .families(families.clone());
        let fc_w = fc_probe.natural_width();
        let fc_state = self.chrome.font_cluster.clone();
        let fc_cmds = cmds.clone();
        let font_group = RibbonGroup::custom("font", fc_w, move |ctx, r| {
            let cmds_inner = fc_cmds.clone();
            FontCluster::new(font_fmt.clone(), fc_state.clone(), move |act| match act {
                FontAction::SetFamily(fam) => {
                    if let Some(pos) = STYLE_FONTS.iter().position(|f| f.eq_ignore_ascii_case(&fam)) {
                        push_cmd_now(&cmds_inner, Cmd::FontFamily(pos + 1));
                    }
                }
                FontAction::SetSize(pt) => {
                    let hp = (pt.clamp(6.0, 144.0) * 2.0).round() as u16;
                    push_cmd_now(&cmds_inner, Cmd::FontSizeHalfPt(hp));
                }
                FontAction::ToggleBold(_) => push_cmd_now(&cmds_inner, Cmd::Toggle(Toggle::Bold)),
                FontAction::ToggleItalic(_) => push_cmd_now(&cmds_inner, Cmd::Toggle(Toggle::Italic)),
                FontAction::ToggleUnderline(_) => push_cmd_now(&cmds_inner, Cmd::Toggle(Toggle::Underline)),
                FontAction::ToggleStrikethrough(_) => push_cmd_now(&cmds_inner, Cmd::Toggle(Toggle::Strike)),
                FontAction::ApplyTextColor(c) => {
                    push_cmd_now(&cmds_inner, Cmd::FontColorRgb(c.map(color_to_rgb_u32)));
                }
                FontAction::ApplyHighlightColor(c) => {
                    push_cmd_now(&cmds_inner, Cmd::FontHighlightRgb(c.map(color_to_rgb_u32)));
                }
            })
            .families(families.clone())
            .at(r.x(), r.y())
            .height(r.h())
            .render(ctx);
        })
        .priority(10)
        .overflow_items(vec![
            RibbonOverflowItem::new("Bold", push_cmd_fn(&cmds, Cmd::Toggle(Toggle::Bold))).shortcut("Ctrl+B"),
            RibbonOverflowItem::new("Italic", push_cmd_fn(&cmds, Cmd::Toggle(Toggle::Italic))).shortcut("Ctrl+I"),
            RibbonOverflowItem::new("Underline", push_cmd_fn(&cmds, Cmd::Toggle(Toggle::Underline))).shortcut("Ctrl+U"),
            RibbonOverflowItem::new("Font Inspector", push_cmd_fn(&cmds, Cmd::InspectorTab(0))),
        ]);

        let para_fmt = ParagraphFormat {
            align: align_to_chrome(pf.align),
            list: list_kind,
            line_spacing: line_spacing_to_f32(pf.line_spacing),
        };
        let pc_probe = ParagraphCluster::new(para_fmt, self.chrome.para_cluster.clone(), |_| {});
        let pc_w = pc_probe.natural_width();
        let pc_state = self.chrome.para_cluster.clone();
        let pc_cmds = cmds.clone();
        let para_group = RibbonGroup::custom("paragraph", pc_w, move |ctx, r| {
            let cmds_inner = pc_cmds.clone();
            ParagraphCluster::new(para_fmt, pc_state.clone(), move |act| match act {
                ParagraphAction::SetAlign(a) => push_cmd_now(&cmds_inner, Cmd::Align(align_from_chrome(a))),
                ParagraphAction::ToggleBulletList => push_cmd_now(&cmds_inner, Cmd::List(ListKind::Bullet)),
                ParagraphAction::ToggleNumberedList => push_cmd_now(&cmds_inner, Cmd::List(ListKind::Numbered)),
                ParagraphAction::SetLineSpacing(sp) => {
                    let pct = (sp * 100.0).round().clamp(50.0, 400.0) as u16;
                    push_cmd_now(&cmds_inner, Cmd::LineSpacingPct(pct));
                }
                ParagraphAction::Indent => push_cmd_now(&cmds_inner, Cmd::ParaIndent(true)),
                ParagraphAction::Outdent => push_cmd_now(&cmds_inner, Cmd::ParaIndent(false)),
            })
            .at(r.x(), r.y())
            .height(r.h())
            .render(ctx);
        })
        .priority(9)
        .overflow_items(vec![
            RibbonOverflowItem::new("Align Left", push_cmd_fn(&cmds, Cmd::Align(Align::Start))),
            RibbonOverflowItem::new("Align Center", push_cmd_fn(&cmds, Cmd::Align(Align::Center))),
            RibbonOverflowItem::new("Align Right", push_cmd_fn(&cmds, Cmd::Align(Align::End))),
            RibbonOverflowItem::new("Justify", push_cmd_fn(&cmds, Cmd::Align(Align::Justify))),
            RibbonOverflowItem::new("Bulleted List", push_cmd_fn(&cmds, Cmd::List(ListKind::Bullet))),
            RibbonOverflowItem::new("Numbered List", push_cmd_fn(&cmds, Cmd::List(ListKind::Numbered))),
        ]);

        // Quick Styles preview gallery PanelButton
        let qs_open = self.chrome.quick_styles_open.clone();
        let qs_cmds = cmds.clone();
        let qs_cur = style_name.clone();
        let qs_doc_styles = para_styles.clone();
        let styles_group = RibbonGroup::custom("styles", 136.0, move |ctx, r| {
            render_quick_styles_popover(
                ctx,
                r,
                &qs_cur,
                &qs_doc_styles,
                qs_open.clone(),
                qs_cmds.clone(),
            );
        })
        .priority(8)
        .overflow_items(vec![
            RibbonOverflowItem::new("Normal", push_cmd_fn(&cmds, Cmd::QuickStylePreset(0))),
            RibbonOverflowItem::new("Heading 1", push_cmd_fn(&cmds, Cmd::QuickStylePreset(1))),
            RibbonOverflowItem::new("Heading 2", push_cmd_fn(&cmds, Cmd::QuickStylePreset(2))),
            RibbonOverflowItem::new("Heading 3", push_cmd_fn(&cmds, Cmd::QuickStylePreset(3))),
            RibbonOverflowItem::new("Styles Inspector", push_cmd_fn(&cmds, Cmd::InspectorTab(1))),
        ]);

        // Sub/Super + More Character Formatting (Case, Small Caps, All Caps, Double Strike, Hidden)
        let more_font_menu = self.chrome.more_font_menu.clone();
        let mf_cmds = cmds.clone();
        let is_sub = cf.vert == VertAlign::Sub;
        let is_sup = cf.vert == VertAlign::Super;
        let is_dstrike = cf.dstrike;
        let is_small_caps = cf.caps == Caps::Small;
        let is_all_caps = cf.caps == Caps::All;
        let is_hidden = cf.hidden;
        let sub_sup_group = RibbonGroup::custom("scripts", 92.0, move |ctx, r| {
            let gap = space::XXS;
            let mut x = r.x();
            let c1 = mf_cmds.clone();
            Button::ghost("Subscript")
                .icon(phosphor::TEXT_SUBSCRIPT)
                .icon_size(16.0)
                .at(x, r.y())
                .width(RIBBON_CONTROL_H)
                .height(r.h())
                .active(is_sub)
                .tooltip("Subscript")
                .on_click(move || push_cmd_now(&c1, Cmd::Toggle(Toggle::Subscript)))
                .render(ctx);
            x += RIBBON_CONTROL_H + gap;
            let c2 = mf_cmds.clone();
            Button::ghost("Superscript")
                .icon(phosphor::TEXT_SUPERSCRIPT)
                .icon_size(16.0)
                .at(x, r.y())
                .width(RIBBON_CONTROL_H)
                .height(r.h())
                .active(is_sup)
                .tooltip("Superscript")
                .on_click(move || push_cmd_now(&c2, Cmd::Toggle(Toggle::Superscript)))
                .render(ctx);
            x += RIBBON_CONTROL_H + gap;
            let items = vec![
                MenuItem::new("Sentence case."),
                MenuItem::new("lowercase"),
                MenuItem::new("UPPERCASE"),
                MenuItem::new("Capitalize Each Word"),
                MenuItem::new("tOGGLE cASE"),
                MenuItem::new("Double Strikethrough").checked(is_dstrike).separated(),
                MenuItem::new("Small Caps").checked(is_small_caps),
                MenuItem::new("All Caps").checked(is_all_caps),
                MenuItem::new("Hidden").checked(is_hidden),
                MenuItem::new("Grow Font").separated(),
                MenuItem::new("Shrink Font"),
                MenuItem::new("More Format (Inspector)").separated(),
            ];
            let c3 = mf_cmds.clone();
            MenuButton::new("Case & Effects", more_font_menu.clone(), items, move |idx| {
                let cmd = match idx {
                    0 => Cmd::Case(Case::Sentence),
                    1 => Cmd::Case(Case::Lower),
                    2 => Cmd::Case(Case::Upper),
                    3 => Cmd::Case(Case::Title),
                    4 => Cmd::Case(Case::Toggle),
                    5 => Cmd::Toggle(Toggle::DoubleStrike),
                    6 => Cmd::Toggle(Toggle::SmallCaps),
                    7 => Cmd::Toggle(Toggle::AllCaps),
                    8 => Cmd::Toggle(Toggle::Hidden),
                    9 => Cmd::Grow(true),
                    10 => Cmd::Grow(false),
                    _ => Cmd::InspectorTab(0),
                };
                push_cmd_now(&c3, cmd);
            })
            .icon(phosphor::TEXT_AA, 16.0, None)
            .at(x, r.y())
            .width(RIBBON_CONTROL_H)
            .height(r.h())
            .tooltip("Case & Character Effects")
            .render(ctx);
        })
        .priority(6)
        .overflow_items(vec![
            RibbonOverflowItem::new("Subscript", push_cmd_fn(&cmds, Cmd::Toggle(Toggle::Subscript))),
            RibbonOverflowItem::new("Superscript", push_cmd_fn(&cmds, Cmd::Toggle(Toggle::Superscript))),
            RibbonOverflowItem::new("UPPERCASE", push_cmd_fn(&cmds, Cmd::Case(Case::Upper))),
            RibbonOverflowItem::new("lowercase", push_cmd_fn(&cmds, Cmd::Case(Case::Lower))),
        ]);

        // Format Painter, Clear Formatting, Find
        let painter_group = RibbonGroup::controls(
            "painter",
            vec![
                RibbonControl::icon(
                    "Format Painter",
                    phosphor::PAINT_ROLLER,
                    "Format Painter",
                    push_cmd_fn(&cmds, Cmd::FormatPainter),
                )
                .active(painting),
                RibbonControl::icon(
                    "Clear Formatting",
                    phosphor::ERASER,
                    "Clear Formatting",
                    push_cmd_fn(&cmds, Cmd::ClearFormatting),
                ),
                RibbonControl::icon(
                    "Find",
                    phosphor::MAGNIFYING_GLASS,
                    "Find & Replace  Ctrl+F",
                    push_cmd_fn(&cmds, Cmd::FindOpen),
                )
                .shortcut("Ctrl+F"),
            ],
        )
        .priority(7);

        let home_tab = RibbonTab::new(
            "Format",
            vec![font_group, para_group, styles_group, sub_sup_group, painter_group],
        );

        // ── Tab 1: Insert ────────────────────────────────────────────────────
        let tg_open = self.chrome.table_grid_open.clone();
        let tg_state = self.chrome.table_grid.clone();
        let tg_ops_menu = self.chrome.table_ops_menu.clone();
        let tg_cmds = cmds.clone();
        let table_btn_w = trigger_width("Table", None);
        let table_group_w = table_btn_w + space::XXS + RIBBON_CONTROL_H;
        let table_group = RibbonGroup::custom("insert-table", table_group_w, move |ctx, r| {
            let c1 = tg_cmds.clone();
            GridSizePopover::new("Table", tg_open.clone(), tg_state.clone(), move |cols, rows| {
                push_cmd_now(&c1, Cmd::InsertTable(rows.clamp(1, 16) as u8, cols.clamp(1, 16) as u8));
            })
            .dimensions(8, 6)
            .at(r.x(), r.y())
            .tooltip("Insert Table (drag/click R×C)")
            .render(ctx);

            let c2 = tg_cmds.clone();
            let items = vec![
                MenuItem::new("Row Above").enabled(in_table),
                MenuItem::new("Row Below").enabled(in_table),
                MenuItem::new("Column Left").enabled(in_table),
                MenuItem::new("Column Right").enabled(in_table),
                MenuItem::new("Delete Row").enabled(in_table).separated(),
                MenuItem::new("Delete Column").enabled(in_table),
                MenuItem::new("Delete Table").enabled(in_table),
                MenuItem::new("Table Tools…").separated(),
            ];
            MenuButton::new("Table Actions", tg_ops_menu.clone(), items, move |i| {
                let cmd = match i {
                    0 => Cmd::Para(ParaCmd::Table(TableCmd::RowAbove)),
                    1 => Cmd::RowBelow,
                    2 => Cmd::Para(ParaCmd::Table(TableCmd::ColumnLeft)),
                    3 => Cmd::ColumnRight,
                    4 => Cmd::DeleteRow,
                    5 => Cmd::DeleteColumn,
                    6 => Cmd::Para(ParaCmd::Table(TableCmd::DeleteTable)),
                    _ => Cmd::Para(ParaCmd::Open(ParaKind::Table)),
                };
                push_cmd_now(&c2, cmd);
            })
            .icon(phosphor::TABLE, 16.0, None)
            .at(r.x() + table_btn_w + space::XXS, r.y())
            .width(RIBBON_CONTROL_H)
            .height(r.h())
            .tooltip("Table Operations")
            .render(ctx);
        })
        .priority(10)
        .overflow_items(vec![
            RibbonOverflowItem::new("Insert 3×3 Table", push_cmd_fn(&cmds, Cmd::InsertTable(3, 3))),
            RibbonOverflowItem::new("Table Tools…", push_cmd_fn(&cmds, Cmd::Para(ParaCmd::Open(ParaKind::Table)))),
        ]);

        // Visual Shape Picker (`PanelButton` + `VisualPickerGrid` drawing mini vector previews)
        let sp_open = self.chrome.shape_picker_open.clone();
        let sp_cursor = self.chrome.shape_picker_cursor.clone();
        let sp_cmds = cmds.clone();
        let shapes_w = trigger_width("Shapes", Some(phosphor::SHAPES));
        let pic_w = ghost_btn_width("Picture…", Some(phosphor::IMAGE));
        let tbox_w = ghost_btn_width("Text Box", Some(phosphor::TEXTBOX));
        let media_group_w = shapes_w + space::XXS + pic_w + space::XXS + tbox_w;
        let media_group = RibbonGroup::custom("insert-media", media_group_w, move |ctx, r| {
            let mut x = r.x();
            let gap = space::XXS;

            // 1. Visual Shape Picker popover
            let open_inner = sp_open.clone();
            let cur_inner = sp_cursor.clone();
            let cmds_shape = sp_cmds.clone();
            let card_sz = Size::new(56.0, 38.0);
            let cards_probe: Vec<PickerCard> = SHAPES
                .iter()
                .map(|(lbl, _)| PickerCard::new().caption(*lbl).tooltip(*lbl))
                .collect();
            let grid_sz = VisualPickerGrid::new(cards_probe, 4, card_sz, |_, _, _| {})
                .gap(space::XS)
                .grid_size();
            let panel_sz = Size::new(
                grid_sz.w + 2.0 * PANEL_PADDING,
                grid_sz.h + 2.0 * PANEL_PADDING,
            );
            let pb = PanelButton::new("Shapes", sp_open.clone(), panel_sz, move |ctx, inner| {
                let cards: Vec<PickerCard> = SHAPES
                    .iter()
                    .map(|(lbl, _)| PickerCard::new().caption(*lbl).tooltip(*lbl))
                    .collect();
                let o = open_inner.clone();
                let cs = cmds_shape.clone();
                VisualPickerGrid::new(cards, 4, card_sz, draw_shape_thumbnail)
                    .at(inner.x(), inner.y())
                    .gap(space::XS)
                    .cursor(cur_inner.clone())
                    .on_select(move |idx| {
                        o.set(MenuState::default());
                        push_cmd_now(&cs, Cmd::ShapeInsert(idx));
                    })
                    .render(ctx);
            })
            .lead(phosphor::SHAPES)
            .at(x, r.y())
            .width(shapes_w)
            .height(r.h())
            .tooltip("Insert Shape");
            pb.render(ctx);
            x += shapes_w + gap;

            // 2. Picture…
            let c_pic = sp_cmds.clone();
            Button::ghost("Picture…")
                .lead(phosphor::IMAGE)
                .icon_size(16.0)
                .at(x, r.y())
                .width(pic_w)
                .height(r.h())
                .tooltip("Insert Picture…")
                .on_click(move || push_cmd_now(&c_pic, Cmd::InsertPicture))
                .render(ctx);
            x += pic_w + gap;

            // 3. Text Box
            let c_tb = sp_cmds.clone();
            Button::ghost("Text Box")
                .lead(phosphor::TEXTBOX)
                .icon_size(16.0)
                .at(x, r.y())
                .width(tbox_w)
                .height(r.h())
                .tooltip("Insert Text Box")
                .on_click(move || push_cmd_now(&c_tb, Cmd::ShapeInsert(SHAPES.len() - 1)))
                .render(ctx);
        })
        .priority(9)
        .overflow_items(vec![
            RibbonOverflowItem::new("Insert Picture…", push_cmd_fn(&cmds, Cmd::InsertPicture)),
            RibbonOverflowItem::new("Insert Shape…", push_cmd_fn(&cmds, Cmd::ShapeOpen)),
            RibbonOverflowItem::new("Insert Text Box", push_cmd_fn(&cmds, Cmd::ShapeInsert(SHAPES.len() - 1))),
        ]);

        // Links, Breaks, Header & Footer, Equation, Comment
        let brk_menu = self.chrome.breaks_menu.clone();
        let hf_menu = self.chrome.header_footer_menu.clone();
        let ins_cmds = cmds.clone();
        let link_w = ghost_btn_width("Link", Some(phosphor::LINK));
        let brk_w = trigger_width("Breaks", None);
        let hf_w = trigger_width("Header", None);
        let eq_w = ghost_btn_width("Equation", Some(phosphor::SIGMA));
        let cmt_w = ghost_btn_width("Comment", Some(phosphor::CHAT_TEXT));
        let insert_extras_w = link_w + brk_w + hf_w + eq_w + cmt_w + 4.0 * space::XXS;
        let insert_extras_group = RibbonGroup::custom("insert-extras", insert_extras_w, move |ctx, r| {
            let mut x = r.x();
            let gap = space::XXS;

            // Hyperlink (Ctrl+K)
            let c_link = ins_cmds.clone();
            Button::ghost("Link")
                .lead(phosphor::LINK)
                .icon_size(16.0)
                .at(x, r.y())
                .width(link_w)
                .height(r.h())
                .tooltip("Insert Hyperlink  Ctrl+K")
                .on_click(move || push_cmd_now(&c_link, Cmd::Refs(RefCmd::LinkOpen)))
                .render(ctx);
            x += link_w + gap;

            // Breaks menu
            let brk_items = vec![
                MenuItem::new("Page Break").shortcut("Ctrl+Enter"),
                MenuItem::new("Column Break").shortcut("Ctrl+Shift+Enter"),
                MenuItem::new("Section Break (Next Page)").enabled(!in_table).separated(),
                MenuItem::new("Continuous Section Break").enabled(!in_table),
                MenuItem::new("Section Break (Odd Page)").enabled(!in_table),
                MenuItem::new("Section Break (Even Page)").enabled(!in_table),
            ];
            let c_brk = ins_cmds.clone();
            MenuButton::new("Breaks", brk_menu.clone(), brk_items, move |i| {
                let cmd = match i {
                    0 => Cmd::PageBreak,
                    1 => Cmd::ColumnBreak,
                    2 => Cmd::SectionBreak(SectionStart::NextPage),
                    3 => Cmd::SectionBreak(SectionStart::Continuous),
                    4 => Cmd::SectionBreak(SectionStart::OddPage),
                    _ => Cmd::SectionBreak(SectionStart::EvenPage),
                };
                push_cmd_now(&c_brk, cmd);
            })
            .at(x, r.y())
            .width(brk_w)
            .height(r.h())
            .tooltip("Page, Column & Section Breaks")
            .render(ctx);
            x += brk_w + gap;

            // Header & Footer menu
            let hf_items = vec![
                MenuItem::new("Header and Footer…"),
                MenuItem::new("Toggle Page Numbers"),
                MenuItem::new("Page Background / Watermark…").separated(),
            ];
            let c_hf = ins_cmds.clone();
            MenuButton::new("Header", hf_menu.clone(), hf_items, move |i| {
                let cmd = match i {
                    0 => Cmd::MarginOpen,
                    1 => Cmd::PageNumbers,
                    _ => Cmd::Para(ParaCmd::Open(ParaKind::Page)),
                };
                push_cmd_now(&c_hf, cmd);
            })
            .at(x, r.y())
            .width(hf_w)
            .height(r.h())
            .tooltip("Header, Footer & Page Numbers")
            .render(ctx);
            x += hf_w + gap;

            // Equation / Symbols
            let c_eq = ins_cmds.clone();
            Button::ghost("Equation")
                .lead(phosphor::SIGMA)
                .icon_size(16.0)
                .at(x, r.y())
                .width(eq_w)
                .height(r.h())
                .tooltip("Insert Equation / Symbols  Alt+=")
                .on_click(move || push_cmd_now(&c_eq, Cmd::Refs(RefCmd::EquationOpen)))
                .render(ctx);
            x += eq_w + gap;

            // Comment
            let c_cmt = ins_cmds.clone();
            Button::ghost("Comment")
                .lead(phosphor::CHAT_TEXT)
                .icon_size(16.0)
                .at(x, r.y())
                .width(cmt_w)
                .height(r.h())
                .tooltip("Add Comment")
                .on_click(move || push_cmd_now(&c_cmt, Cmd::CommentAdd))
                .render(ctx);
        })
        .priority(8)
        .overflow_items(vec![
            RibbonOverflowItem::new("Hyperlink…", push_cmd_fn(&cmds, Cmd::Refs(RefCmd::LinkOpen))).shortcut("Ctrl+K"),
            RibbonOverflowItem::new("Page Break", push_cmd_fn(&cmds, Cmd::PageBreak)).shortcut("Ctrl+Enter"),
            RibbonOverflowItem::new("Column Break", push_cmd_fn(&cmds, Cmd::ColumnBreak)),
            RibbonOverflowItem::new("Header and Footer…", push_cmd_fn(&cmds, Cmd::MarginOpen)),
            RibbonOverflowItem::new("Equation…", push_cmd_fn(&cmds, Cmd::Refs(RefCmd::EquationOpen))),
            RibbonOverflowItem::new("Comment", push_cmd_fn(&cmds, Cmd::CommentAdd)),
        ]);

        let insert_tab = RibbonTab::new("Insert", vec![table_group, media_group, insert_extras_group]);

        // ── Tab 2: Layout ────────────────────────────────────────────────────
        let m_menu = self.chrome.margins_menu.clone();
        let ps_menu = self.chrome.page_size_menu.clone();
        let lay_cmds = cmds.clone();
        let is_landscape = PageCmd::Landscape.is(&page);
        let is_a4 = PageCmd::A4.is(&page);
        let is_letter = PageCmd::Letter.is(&page);
        let is_m_norm = PageCmd::Margins(1440).is(&page);
        let is_m_narrow = PageCmd::Margins(720).is(&page);
        let is_m_wide = PageCmd::Margins(2160).is(&page);
        let ps_lbl = if is_a4 { "A4" } else if is_letter { "Letter" } else { "Size" };
        let margins_w = trigger_width("Margins", None);
        let orient_w = 152.0;
        let ps_w = trigger_width(ps_lbl, None);
        let page_setup_w = margins_w + space::XXS + orient_w + space::XXS + ps_w;
        let page_setup_group = RibbonGroup::custom("page-setup", page_setup_w, move |ctx, r| {
            let mut x = r.x();
            let gap = space::XXS;

            // Margins preset menu
            let m_items = vec![
                MenuItem::new("Normal (1 in)").radio(is_m_norm),
                MenuItem::new("Narrow (0.5 in)").radio(is_m_narrow),
                MenuItem::new("Wide (1.5 in)").radio(is_m_wide),
                MenuItem::new("Custom Margins (Inspector)").separated(),
            ];
            let cm = lay_cmds.clone();
            MenuButton::new("Margins", m_menu.clone(), m_items, move |i| {
                let cmd = match i {
                    0 => Cmd::Page(PageCmd::Margins(1440)),
                    1 => Cmd::Page(PageCmd::Margins(720)),
                    2 => Cmd::Page(PageCmd::Margins(2160)),
                    _ => Cmd::InspectorTab(0),
                };
                push_cmd_now(&cm, cmd);
            })
            .at(x, r.y())
            .width(margins_w)
            .height(r.h())
            .tooltip("Page Margins")
            .render(ctx);
            x += margins_w + gap;

            // Orientation Segmented (Portrait | Landscape)
            let co = lay_cmds.clone();
            Segmented::items(
                Mutable::new(if is_landscape { 1 } else { 0 }),
                vec![
                    SegmentItem::label("Portrait").tooltip("Portrait Orientation"),
                    SegmentItem::label("Landscape").tooltip("Landscape Orientation"),
                ],
            )
            .at(x, r.y())
            .width(orient_w)
            .height(r.h())
            .on_change(move |idx| {
                push_cmd_now(
                    &co,
                    Cmd::Page(if idx == 1 { PageCmd::Landscape } else { PageCmd::Portrait }),
                );
            })
            .render(ctx);
            x += orient_w + gap;

            // Page Size menu
            let ps_items = vec![
                MenuItem::new("A4").radio(is_a4),
                MenuItem::new("Letter").radio(is_letter),
            ];
            let cps = lay_cmds.clone();
            MenuButton::new(ps_lbl, ps_menu.clone(), ps_items, move |i| {
                push_cmd_now(&cps, Cmd::Page(if i == 0 { PageCmd::A4 } else { PageCmd::Letter }));
            })
            .at(x, r.y())
            .width(ps_w)
            .height(r.h())
            .tooltip("Paper Size")
            .render(ctx);
        })
        .priority(10)
        .overflow_items(vec![
            RibbonOverflowItem::new("Normal Margins", push_cmd_fn(&cmds, Cmd::Page(PageCmd::Margins(1440)))),
            RibbonOverflowItem::new("Narrow Margins", push_cmd_fn(&cmds, Cmd::Page(PageCmd::Margins(720)))),
            RibbonOverflowItem::new("Portrait", push_cmd_fn(&cmds, Cmd::Page(PageCmd::Portrait))),
            RibbonOverflowItem::new("Landscape", push_cmd_fn(&cmds, Cmd::Page(PageCmd::Landscape))),
        ]);

        // Columns Segmented (1 | 2 | 3) + Column Rule
        let col_cmds = cmds.clone();
        let cur_cols = sec.columns.clamp(1, 3);
        let has_rule = sec.rule;
        let columns_group = RibbonGroup::custom("columns", 136.0, move |ctx, r| {
            let c1 = col_cmds.clone();
            Segmented::items(
                Mutable::new((cur_cols - 1) as usize),
                vec![
                    SegmentItem::label("1").tooltip("One Column"),
                    SegmentItem::label("2").tooltip("Two Columns"),
                    SegmentItem::label("3").tooltip("Three Columns"),
                ],
            )
            .at(r.x(), r.y())
            .width(100.0)
            .height(r.h())
            .on_change(move |idx| push_cmd_now(&c1, Cmd::Columns((idx + 1) as u8)))
            .render(ctx);

            let c2 = col_cmds.clone();
            Button::ghost("Column Rule")
                .icon(phosphor::TEXT_COLUMNS)
                .icon_size(16.0)
                .at(r.x() + 104.0, r.y())
                .width(RIBBON_CONTROL_H)
                .height(r.h())
                .active(has_rule)
                .enabled(cur_cols > 1)
                .tooltip("Line Between Columns")
                .on_click(move || push_cmd_now(&c2, Cmd::ColumnRule))
                .render(ctx);
        })
        .priority(9)
        .overflow_items(vec![
            RibbonOverflowItem::new("One Column", push_cmd_fn(&cmds, Cmd::Columns(1))),
            RibbonOverflowItem::new("Two Columns", push_cmd_fn(&cmds, Cmd::Columns(2))),
            RibbonOverflowItem::new("Three Columns", push_cmd_fn(&cmds, Cmd::Columns(3))),
        ]);

        // Text Wrap & Direction (LTR/RTL + East Asian Language cleanly split out of Align)
        let wr_menu = self.chrome.wrap_menu.clone();
        let ea_menu = self.chrome.lang_ea_menu.clone();
        let cur_dir = pf.rtl;
        let cur_ea = cf.lang_ea.clone();
        let dir_cmds = cmds.clone();
        let ea_lbl = cur_ea.as_deref().unwrap_or("Asian Lang").to_string();
        let wrap_w = trigger_width("Wrap", None);
        let dir_seg_w = 126.0;
        let ea_w = trigger_width(&ea_lbl, None);
        let wrap_dir_w = wrap_w + space::XXS + dir_seg_w + space::XXS + ea_w;
        let wrap_dir_group = RibbonGroup::custom("wrap-direction", wrap_dir_w, move |ctx, r| {
            let mut x = r.x();
            let gap = space::XXS;

            // Text Wrap menu
            let wraps = [None, Some(Wrap::Square), Some(Wrap::TopBottom), Some(Wrap::Behind), Some(Wrap::InFront)];
            let aligns = [HAlign::Start, HAlign::Center, HAlign::End];
            let wr_items = vec![
                MenuItem::new("In Line with Text").enabled(pic.is_some()).radio(pic.is_some_and(|f| f.is_none())),
                MenuItem::new("Wrap Square").enabled(pic.is_some()).radio(pic.flatten().is_some_and(|f| f.wrap == Wrap::Square)),
                MenuItem::new("Wrap Top and Bottom").enabled(pic.is_some()).radio(pic.flatten().is_some_and(|f| f.wrap == Wrap::TopBottom)),
                MenuItem::new("Behind Text").enabled(pic.is_some()).radio(pic.flatten().is_some_and(|f| f.wrap == Wrap::Behind)),
                MenuItem::new("In Front of Text").enabled(pic.is_some()).radio(pic.flatten().is_some_and(|f| f.wrap == Wrap::InFront)),
                MenuItem::new("Picture Left").enabled(pic.flatten().is_some()).radio(pic.flatten().is_some_and(|f| f.h_rel == Rel::Text && f.h_align == HAlign::Start)).separated(),
                MenuItem::new("Picture Centre").enabled(pic.flatten().is_some()).radio(pic.flatten().is_some_and(|f| f.h_rel == Rel::Text && f.h_align == HAlign::Center)),
                MenuItem::new("Picture Right").enabled(pic.flatten().is_some()).radio(pic.flatten().is_some_and(|f| f.h_rel == Rel::Text && f.h_align == HAlign::End)),
            ];
            let cw = dir_cmds.clone();
            MenuButton::new("Wrap", wr_menu.clone(), wr_items, move |i| {
                if i < wraps.len() {
                    push_cmd_now(&cw, Cmd::Wrap(wraps[i]));
                } else if let Some(&a) = aligns.get(i - wraps.len()) {
                    push_cmd_now(&cw, Cmd::FloatAlign(a));
                }
            })
            .at(x, r.y())
            .width(wrap_w)
            .height(r.h())
            .enabled(pic.is_some())
            .tooltip("Picture Text Wrap & Position")
            .render(ctx);
            x += wrap_w + gap;

            // Direction Segmented: Auto | LTR | RTL
            let dir_idx = match cur_dir {
                None => 0,
                Some(false) => 1,
                Some(true) => 2,
            };
            let cd = dir_cmds.clone();
            Segmented::items(
                Mutable::new(dir_idx),
                vec![
                    SegmentItem::label("Auto").tooltip("Direction from Text"),
                    SegmentItem::label("LTR").tooltip("Left to Right"),
                    SegmentItem::label("RTL").tooltip("Right to Left"),
                ],
            )
            .at(x, r.y())
            .width(dir_seg_w)
            .height(r.h())
            .on_change(move |idx| {
                let d = match idx {
                    1 => Some(false),
                    2 => Some(true),
                    _ => None,
                };
                push_cmd_now(&cd, Cmd::Direction(d));
            })
            .render(ctx);
            x += dir_seg_w + gap;

            // East Asian Language menu
            let ea_items: Vec<MenuItem> = LANGS_EA
                .iter()
                .map(|(l, tag)| MenuItem::new(*l).radio(cur_ea.as_deref() == *tag))
                .collect();
            let cea = dir_cmds.clone();
            MenuButton::new(ea_lbl.clone(), ea_menu.clone(), ea_items, move |i| {
                push_cmd_now(&cea, Cmd::LangEa(i));
            })
            .at(x, r.y())
            .width(ea_w)
            .height(r.h())
            .tooltip("East Asian Language")
            .render(ctx);
        })
        .priority(8)
        .overflow_items(vec![
            RibbonOverflowItem::new("Left to Right", push_cmd_fn(&cmds, Cmd::Direction(Some(false)))),
            RibbonOverflowItem::new("Right to Left", push_cmd_fn(&cmds, Cmd::Direction(Some(true)))),
        ]);

        // Layout extra options (Borders, Tabs, Page Background, Line Numbers, Hyphenation)
        let lm_menu = self.chrome.layout_more_menu.clone();
        let lm_cmds = cmds.clone();
        let lm_w = trigger_width("More Layout", None);
        let layout_more_group = RibbonGroup::custom("layout-more", lm_w, move |ctx, r| {
            let items = vec![
                MenuItem::new("Paragraph & Margins (Inspector)"),
                MenuItem::new("Borders and Shading…").separated(),
                MenuItem::new("Tabs…"),
                MenuItem::new("Bullets and Numbering…"),
                MenuItem::new("Page Background / Watermark…").separated(),
                MenuItem::new("Line Numbers").checked(line_numbers).separated(),
                MenuItem::new("Hyphenation").checked(hyphenate),
            ];
            let c = lm_cmds.clone();
            MenuButton::new("More Layout", lm_menu.clone(), items, move |i| {
                let cmd = match i {
                    0 => Cmd::InspectorTab(0),
                    1 => Cmd::Para(ParaCmd::Open(ParaKind::Borders)),
                    2 => Cmd::Para(ParaCmd::Open(ParaKind::Tabs)),
                    3 => Cmd::Para(ParaCmd::Open(ParaKind::Lists)),
                    4 => Cmd::Para(ParaCmd::Open(ParaKind::Page)),
                    5 => Cmd::Para(ParaCmd::LineNumbers),
                    _ => Cmd::Para(ParaCmd::Hyphenation),
                };
                push_cmd_now(&c, cmd);
            })
            .at(r.x(), r.y())
            .width(lm_w)
            .height(r.h())
            .tooltip("Page Background, Borders, Line Numbers & Hyphenation")
            .render(ctx);
        })
        .priority(6)
        .overflow_items(vec![
            RibbonOverflowItem::new("Borders and Shading…", push_cmd_fn(&cmds, Cmd::Para(ParaCmd::Open(ParaKind::Borders)))),
            RibbonOverflowItem::new("Page Background…", push_cmd_fn(&cmds, Cmd::Para(ParaCmd::Open(ParaKind::Page)))),
            RibbonOverflowItem::new("Line Numbers", push_cmd_fn(&cmds, Cmd::Para(ParaCmd::LineNumbers))),
            RibbonOverflowItem::new("Hyphenation", push_cmd_fn(&cmds, Cmd::Para(ParaCmd::Hyphenation))),
        ]);

        let layout_tab = RibbonTab::new(
            "Page",
            vec![page_setup_group, columns_group, wrap_dir_group, layout_more_group],
        );

        // ── Tab 3: References ────────────────────────────────────────────────
        let toc_group = RibbonGroup::controls(
            "toc",
            vec![
                RibbonControl::icon_label(
                    if has_toc { "Update TOC" } else { "Table of Contents" },
                    phosphor::LIST_DASHES,
                    "Insert or Update Table of Contents",
                    push_cmd_fn(&cmds, Cmd::Toc),
                ),
                RibbonControl::icon(
                    "TOC Options…",
                    phosphor::SLIDERS_HORIZONTAL,
                    "Table of Contents Options…",
                    push_cmd_fn(&cmds, Cmd::Refs(RefCmd::TocOpen)),
                ),
            ],
        )
        .priority(10);

        let notes_menu = self.chrome.notes_menu.clone();
        let n_cmds = cmds.clone();
        let fn_w = ghost_btn_width("Footnote", Some(phosphor::NOTE_PENCIL));
        let en_w = ghost_btn_width("Endnote", None);
        let notes_btn_w = trigger_width("Notes", None);
        let notes_group_w = fn_w + space::XXS + en_w + space::XXS + notes_btn_w;
        let notes_group = RibbonGroup::custom("notes", notes_group_w, move |ctx, r| {
            let mut x = r.x();
            let gap = space::XXS;
            let c1 = n_cmds.clone();
            Button::ghost("Footnote")
                .lead(phosphor::NOTE_PENCIL)
                .icon_size(16.0)
                .at(x, r.y())
                .width(fn_w)
                .height(r.h())
                .tooltip("Insert Footnote")
                .on_click(move || push_cmd_now(&c1, Cmd::NoteInsert(NoteKind::Foot)))
                .render(ctx);
            x += fn_w + gap;
            let c2 = n_cmds.clone();
            Button::ghost("Endnote")
                .icon_size(16.0)
                .at(x, r.y())
                .width(en_w)
                .height(r.h())
                .tooltip("Insert Endnote")
                .on_click(move || push_cmd_now(&c2, Cmd::NoteInsert(NoteKind::End)))
                .render(ctx);
            x += en_w + gap;
            let items = vec![
                MenuItem::new("Edit Note at Caret").enabled(on_note),
                MenuItem::new("Note Settings…"),
            ];
            let c3 = n_cmds.clone();
            MenuButton::new("Notes", notes_menu.clone(), items, move |i| {
                push_cmd_now(&c3, if i == 0 { Cmd::NoteEdit } else { Cmd::Refs(RefCmd::NoteSettingsOpen) });
            })
            .at(x, r.y())
            .width(notes_btn_w)
            .height(r.h())
            .tooltip("Footnote & Endnote Options")
            .render(ctx);
        })
        .priority(9)
        .overflow_items(vec![
            RibbonOverflowItem::new("Insert Footnote", push_cmd_fn(&cmds, Cmd::NoteInsert(NoteKind::Foot))),
            RibbonOverflowItem::new("Insert Endnote", push_cmd_fn(&cmds, Cmd::NoteInsert(NoteKind::End))),
            RibbonOverflowItem::new("Note Settings…", push_cmd_fn(&cmds, Cmd::Refs(RefCmd::NoteSettingsOpen))),
        ]);

        let cap_menu = self.chrome.captions_menu.clone();
        let cap_cmds = cmds.clone();
        let xr_w = ghost_btn_width("Cross-Ref", Some(phosphor::LINK));
        let cap_w = trigger_width("Caption", None);
        let bm_w = ghost_btn_width("Bookmark", Some(phosphor::BOOKMARK_SIMPLE));
        let idx_w = ghost_btn_width("Index", Some(phosphor::BOOK_OPEN));
        let ref_links_w = xr_w + cap_w + bm_w + idx_w + 3.0 * space::XXS;
        let ref_links_group = RibbonGroup::custom("ref-links", ref_links_w, move |ctx, r| {
            let mut x = r.x();
            let gap = space::XXS;
            let c_xr = cap_cmds.clone();
            Button::ghost("Cross-Ref")
                .lead(phosphor::LINK)
                .icon_size(16.0)
                .at(x, r.y())
                .width(xr_w)
                .height(r.h())
                .tooltip("Insert Cross-Reference…")
                .on_click(move || push_cmd_now(&c_xr, Cmd::XrefOpen))
                .render(ctx);
            x += xr_w + gap;

            let cap_items = vec![
                MenuItem::new("Figure Caption"),
                MenuItem::new("Table Caption"),
                MenuItem::new("Equation Caption"),
                MenuItem::new(if caption_lists[0] { "Update Table of Figures" } else { "Table of Figures" }).separated(),
                MenuItem::new(if caption_lists[1] { "Update List of Tables" } else { "List of Tables" }),
                MenuItem::new(if caption_lists[2] { "Update List of Equations" } else { "List of Equations" }),
            ];
            let c_cap = cap_cmds.clone();
            MenuButton::new("Caption", cap_menu.clone(), cap_items, move |i| {
                let cmd = match i {
                    0 => Cmd::Caption(CaptionKind::Figure),
                    1 => Cmd::Caption(CaptionKind::Table),
                    2 => Cmd::Caption(CaptionKind::Equation),
                    3 => Cmd::CaptionList(CaptionKind::Figure),
                    4 => Cmd::CaptionList(CaptionKind::Table),
                    _ => Cmd::CaptionList(CaptionKind::Equation),
                };
                push_cmd_now(&c_cap, cmd);
            })
            .at(x, r.y())
            .width(cap_w)
            .height(r.h())
            .tooltip("Captions & Lists of Figures")
            .render(ctx);
            x += cap_w + gap;

            let c_bm = cap_cmds.clone();
            Button::ghost("Bookmark")
                .lead(phosphor::BOOKMARK_SIMPLE)
                .icon_size(16.0)
                .at(x, r.y())
                .width(bm_w)
                .height(r.h())
                .tooltip("Manage Bookmarks…")
                .on_click(move || push_cmd_now(&c_bm, Cmd::Refs(RefCmd::BookmarkOpen)))
                .render(ctx);
            x += bm_w + gap;

            let c_idx = cap_cmds.clone();
            Button::ghost("Index")
                .lead(phosphor::BOOK_OPEN)
                .icon_size(16.0)
                .at(x, r.y())
                .width(idx_w)
                .height(r.h())
                .tooltip("Index Entries & Index…")
                .on_click(move || push_cmd_now(&c_idx, Cmd::Refs(RefCmd::IndexOpen)))
                .render(ctx);
        })
        .priority(8)
        .overflow_items(vec![
            RibbonOverflowItem::new("Cross-Reference…", push_cmd_fn(&cmds, Cmd::XrefOpen)),
            RibbonOverflowItem::new("Figure Caption", push_cmd_fn(&cmds, Cmd::Caption(CaptionKind::Figure))),
            RibbonOverflowItem::new("Bookmark…", push_cmd_fn(&cmds, Cmd::Refs(RefCmd::BookmarkOpen))),
            RibbonOverflowItem::new("Index…", push_cmd_fn(&cmds, Cmd::Refs(RefCmd::IndexOpen))),
        ]);

        let bib_group = RibbonGroup::controls(
            "bibliography",
            vec![
                RibbonControl::icon_label(
                    "Citation",
                    phosphor::FILE_TEXT,
                    "Insert Citation / Manage Sources…",
                    push_cmd_fn(&cmds, Cmd::Refs(RefCmd::CitationOpen)),
                ),
                RibbonControl::icon_label(
                    "Bibliography",
                    phosphor::FILES,
                    "Insert or Update Bibliography…",
                    push_cmd_fn(&cmds, Cmd::Refs(RefCmd::BibOpen)),
                ),
            ],
        )
        .priority(7);

        let references_tab = RibbonTab::new(
            "Cite",
            vec![toc_group, notes_group, ref_links_group, bib_group],
        );

        // ── Tab 4: Review ────────────────────────────────────────────────────
        let proofing_group = RibbonGroup::controls(
            "proofing",
            vec![
                RibbonControl::icon_label(
                    "Find",
                    phosphor::MAGNIFYING_GLASS,
                    "Find & Replace  Ctrl+F",
                    push_cmd_fn(&cmds, Cmd::FindOpen),
                )
                .shortcut("Ctrl+F"),
                RibbonControl::icon_label(
                    "Spelling",
                    phosphor::CHECK_CIRCLE,
                    "Spell Check",
                    push_cmd_fn(&cmds, Cmd::SpellOpen),
                ),
                RibbonControl::icon_label(
                    "Words",
                    phosphor::HASH,
                    "Word Count…",
                    push_cmd_fn(&cmds, Cmd::Tool(ToolCmd::WordCountOpen)),
                ),
            ],
        )
        .priority(10);

        let tracking_group = RibbonGroup::controls(
            "tracking",
            vec![
                RibbonControl::icon_label(
                    "Track Changes",
                    phosphor::NOTE_PENCIL,
                    "Toggle Track Changes  Ctrl+Shift+E",
                    push_cmd_fn(&cmds, Cmd::TrackToggle),
                )
                .active(tracking)
                .shortcut("Ctrl+Shift+E"),
                RibbonControl::icon(
                    "Review Bar",
                    phosphor::GIT_DIFF,
                    "Review Tracked Changes",
                    push_cmd_fn(&cmds, Cmd::ReviewOpen),
                ),
                RibbonControl::icon(
                    "Previous Change",
                    phosphor::ARROW_LEFT,
                    "Previous Change",
                    push_cmd_fn(&cmds, Cmd::ReviewPrevious),
                ),
                RibbonControl::icon(
                    "Next Change",
                    phosphor::ARROW_RIGHT,
                    "Next Change",
                    push_cmd_fn(&cmds, Cmd::ReviewNext),
                ),
                RibbonControl::icon(
                    "Accept Change",
                    phosphor::CHECK,
                    "Accept Change",
                    push_cmd_fn(&cmds, Cmd::ReviewAccept),
                ),
                RibbonControl::icon(
                    "Reject Change",
                    phosphor::X,
                    "Reject Change",
                    push_cmd_fn(&cmds, Cmd::ReviewReject),
                ),
                RibbonControl::icon(
                    "New Comment",
                    phosphor::CHAT_TEXT,
                    "New Comment",
                    push_cmd_fn(&cmds, Cmd::CommentAdd),
                ),
            ],
        )
        .priority(9);

        let cmp_menu = self.chrome.compare_menu.clone();
        let prt_menu = self.chrome.protect_menu.clone();
        let compare_split = self.tools.get_cloned().compare_split;
        let marked_final = self.doc.borrow().ed.borrow().doc.props.marked_final;
        let rev_cmds = cmds.clone();
        let cmp_w = trigger_width("Compare", None);
        let prt_w = trigger_width("Protect", Some(phosphor::LOCK_KEY));
        let protect_group_w = cmp_w + space::XXS + prt_w;
        let protect_group = RibbonGroup::custom("review-protect", protect_group_w, move |ctx, r| {
            let mut x = r.x();
            let gap = space::XXS;

            let cmp_items = vec![
                MenuItem::new("Compare with…"),
                MenuItem::new("Side-by-Side Compare").checked(compare_split),
                MenuItem::new("Merge with…").separated(),
                MenuItem::new("Three-Way Merge…"),
                MenuItem::new("Mail Merge…").separated(),
                MenuItem::new("Go To…").shortcut("Ctrl+G").separated(),
                MenuItem::new("AutoCorrect…"),
            ];
            let cc = rev_cmds.clone();
            MenuButton::new("Compare", cmp_menu.clone(), cmp_items, move |i| {
                let cmd = match i {
                    0 => Cmd::CompareWith,
                    1 => Cmd::Tool(ToolCmd::CompareSplitToggle),
                    2 => Cmd::MergeWith,
                    3 => Cmd::MergeWithBase,
                    4 => Cmd::Tool(ToolCmd::MailMergeOpen),
                    5 => Cmd::Tool(ToolCmd::GoToOpen),
                    _ => Cmd::Tool(ToolCmd::AutoCorrectOpen),
                };
                push_cmd_now(&cc, cmd);
            })
            .at(x, r.y())
            .width(cmp_w)
            .height(r.h())
            .tooltip("Compare, Merge & Mail Merge")
            .render(ctx);
            x += cmp_w + gap;

            let prt_items = vec![
                MenuItem::new("Password…"),
                MenuItem::new("Restrict Editing…"),
                MenuItem::new("Mark as Final").checked(marked_final),
                MenuItem::new("Accessibility Checker…").separated(),
                MenuItem::new("Document Inspector…"),
                MenuItem::new("Document Properties…"),
                MenuItem::new("PDF Export Options…").separated(),
            ];
            let cp = rev_cmds.clone();
            MenuButton::new("Protect", prt_menu.clone(), prt_items, move |i| {
                let cmd = match i {
                    0 => Cmd::PasswordOpen,
                    1 => Cmd::Tool(ToolCmd::RestrictOpen),
                    2 => Cmd::Tool(ToolCmd::MarkFinalToggle),
                    3 => Cmd::Tool(ToolCmd::AccessibilityOpen),
                    4 => Cmd::Tool(ToolCmd::InspectorOpen),
                    5 => Cmd::Tool(ToolCmd::PropsOpen),
                    _ => Cmd::Tool(ToolCmd::PdfOptsOpen),
                };
                push_cmd_now(&cp, cmd);
            })
            .lead(phosphor::LOCK_KEY)
            .at(x, r.y())
            .width(prt_w)
            .height(r.h())
            .tooltip("Password, Protection & Document Inspection")
            .render(ctx);
        })
        .priority(7)
        .overflow_items(vec![
            RibbonOverflowItem::new("Password…", push_cmd_fn(&cmds, Cmd::PasswordOpen)),
            RibbonOverflowItem::new("Restrict Editing…", push_cmd_fn(&cmds, Cmd::Tool(ToolCmd::RestrictOpen))),
            RibbonOverflowItem::new("Compare with…", push_cmd_fn(&cmds, Cmd::CompareWith)),
        ]);

        let review_tab = RibbonTab::new("Review", vec![proofing_group, tracking_group, protect_group]);

        // ── Tab 5: View ──────────────────────────────────────────────────────
        let vm_cmds = cmds.clone();
        let vm_idx = if reading {
            2
        } else if continuous {
            1
        } else {
            0
        };
        let view_mode_group = RibbonGroup::custom("view-mode", 216.0, move |ctx, r| {
            let c = vm_cmds.clone();
            let was_cont = continuous;
            Segmented::items(
                Mutable::new(vm_idx),
                vec![
                    SegmentItem::label("Page").tooltip("Page View"),
                    SegmentItem::label("Continuous").tooltip("Continuous View"),
                    SegmentItem::label("Read").tooltip("Read Mode"),
                ],
            )
            .at(r.x(), r.y())
            .width(216.0)
            .height(r.h())
            .on_change(move |idx| match idx {
                0 if was_cont => push_cmd_now(&c, Cmd::Continuous),
                1 if !was_cont => push_cmd_now(&c, Cmd::Continuous),
                2 => push_cmd_now(&c, Cmd::ReadMode),
                _ => {}
            })
            .render(ctx);
        })
        .priority(10)
        .overflow_items(vec![
            RibbonOverflowItem::new("Continuous View", push_cmd_fn(&cmds, Cmd::Continuous)),
            RibbonOverflowItem::new("Read Mode", push_cmd_fn(&cmds, Cmd::ReadMode)),
        ]);

        let insp_open = self.inspector_open();
        let insp_tab = self.chrome.inspector.active_tab.get();
        let outline_active = self.outline.get() || (insp_open && insp_tab == 2);
        let styles_active = self.pane.get() || (insp_open && insp_tab == 1);
        let ruler_active = self.ruler.get();
        let marks_active = self.chrome.show_marks.get();

        let panes_group = RibbonGroup::controls(
            "view-panes",
            vec![
                RibbonControl::icon_label(
                    "Outline",
                    phosphor::LIST_BULLETS,
                    "Toggle Document Outline Pane",
                    push_cmd_fn(&cmds, Cmd::OutlinePane),
                )
                .active(outline_active),
                RibbonControl::icon_label(
                    "Styles",
                    phosphor::SWATCHES,
                    "Toggle Styles Pane",
                    push_cmd_fn(&cmds, Cmd::StylesPane),
                )
                .active(styles_active),
                RibbonControl::icon_label(
                    "Ruler",
                    phosphor::RULER,
                    "Toggle Ruler",
                    push_cmd_fn(&cmds, Cmd::Para(ParaCmd::Ruler)),
                )
                .active(ruler_active),
                RibbonControl::icon(
                    "Formatting Marks",
                    phosphor::PARAGRAPH,
                    "Show Formatting Marks (¶)",
                    push_cmd_fn(&cmds, Cmd::FormattingMarksToggle),
                )
                .active(marks_active),
            ],
        )
        .priority(9);

        let zoom_group = RibbonGroup::controls(
            "view-zoom",
            vec![
                RibbonControl::icon_label(
                    "Fit Width",
                    phosphor::ARROWS_HORIZONTAL,
                    "Zoom to Fit Page Width",
                    push_cmd_fn(&cmds, Cmd::ZoomFitWidth),
                ),
                RibbonControl::icon_label(
                    "Fit Page",
                    phosphor::CORNERS_OUT,
                    "Zoom to Fit Whole Page  Ctrl+Shift+0",
                    push_cmd_fn(&cmds, Cmd::ZoomFitPage),
                )
                .shortcut("Ctrl+Shift+0"),
                RibbonControl::icon_label(
                    "100%",
                    phosphor::MAGNIFYING_GLASS_PLUS,
                    "Reset Zoom to 100%  Ctrl+0",
                    push_cmd_fn(&cmds, Cmd::Tool(ToolCmd::ZoomReset)),
                )
                .shortcut("Ctrl+0"),
            ],
        )
        .priority(8);

        let view_tab = RibbonTab::new("View", vec![view_mode_group, panes_group, zoom_group]);

        let mut tabs = vec![
            home_tab,
            insert_tab,
            layout_tab,
            references_tab,
            review_tab,
            view_tab,
        ];

        // ── Contextual Tab (at most 1: Table > Image > Shape) ────────────────
        if in_table {
            let tbl_struct = RibbonGroup::controls(
                "ctx-table-struct",
                vec![
                    RibbonControl::icon_label("Row +", phosphor::ROWS, "Insert Row Below", push_cmd_fn(&cmds, Cmd::RowBelow)),
                    RibbonControl::icon_label("Col +", phosphor::COLUMNS, "Insert Column Right", push_cmd_fn(&cmds, Cmd::ColumnRight)),
                    RibbonControl::icon("Delete Row", phosphor::TRASH_SIMPLE, "Delete Row", push_cmd_fn(&cmds, Cmd::DeleteRow)),
                    RibbonControl::icon("Merge", phosphor::ARROWS_MERGE, "Merge Cells", push_cmd_fn(&cmds, Cmd::Para(ParaCmd::Table(TableCmd::Merge)))),
                    RibbonControl::icon("Split", phosphor::ARROWS_SPLIT, "Split Cell", push_cmd_fn(&cmds, Cmd::Para(ParaCmd::Table(TableCmd::Split)))),
                    RibbonControl::icon_label("Header", phosphor::CHECK_SQUARE, "Repeat Header Row", push_cmd_fn(&cmds, Cmd::Para(ParaCmd::Table(TableCmd::Header)))).active(cell_header),
                ],
            )
            .priority(10);

            let cs_open = self.chrome.cell_shade_open.clone();
            let cb_open = self.chrome.cell_borders_open.clone();
            let cb_cur = self.chrome.cell_borders_cursor.clone();
            let tc_cmds = cmds.clone();
            let shade_well_w = pergola::view::Widget::natural_size(&ColorWell::split(
                phosphor::PAINT_BUCKET,
                None,
                cs_open.clone(),
                Vec::new(),
                || {},
                |_| {},
            ))
            .w;
            let borders_w = trigger_width("Borders", Some(phosphor::GRID_FOUR));
            let tbl_look_w = shade_well_w + space::XXS + borders_w;
            let tbl_look = RibbonGroup::custom("ctx-table-look", tbl_look_w, move |ctx, r| {
                let mut x = r.x();
                let gap = space::XXS;
                let cur_col = cell_shade.map(rgb_u32_to_color);
                let c1 = tc_cmds.clone();
                let c2 = tc_cmds.clone();
                ColorWell::split(
                    phosphor::PAINT_BUCKET,
                    cur_col,
                    cs_open.clone(),
                    officina_palette(),
                    move || push_cmd_now(&c1, Cmd::CellShadingRgb(cell_shade)),
                    move |col| push_cmd_now(&c2, Cmd::CellShadingRgb(col.map(color_to_rgb_u32))),
                )
                .at(x, r.y())
                .tooltip("Cell Shading")
                .render(ctx);
                x += shade_well_w + gap;

                let bz_probe = BorderZonePicker::new(None, cb_cur.clone(), |_| {}).natural_size();
                let bz_panel = Size::new(bz_probe.w + 2.0 * PANEL_PADDING, bz_probe.h + 2.0 * PANEL_PADDING);
                let c3 = tc_cmds.clone();
                let o_close = cb_open.clone();
                let cb_cur_inner = cb_cur.clone();
                PanelButton::new("Borders", cb_open.clone(), bz_panel, move |ctx, inner| {
                    let cc = c3.clone();
                    let oc = o_close.clone();
                    BorderZonePicker::new(None, cb_cur_inner.clone(), move |preset| {
                        oc.set(MenuState::default());
                        push_cmd_now(&cc, Cmd::CellBorderPreset(border_preset_to_u8(preset)));
                    })
                    .at(inner.x(), inner.y())
                    .render(ctx);
                })
                .lead(phosphor::GRID_FOUR)
                .at(x, r.y())
                .width(borders_w)
                .height(r.h())
                .tooltip("Cell Borders")
                .render(ctx);
            })
            .priority(9);

            tabs.push(RibbonTab::contextual("Table", vec![tbl_struct, tbl_look]));
        } else if pic.is_some() {
            let cur_wrap = pic.flatten().map(|f| f.wrap);
            let cur_h = pic.flatten().map(|f| f.h_align);
            let img_wrap = RibbonGroup::controls(
                "ctx-img-wrap",
                vec![
                    RibbonControl::icon_label("Inline", phosphor::TEXT_ALIGN_LEFT, "In Line with Text", push_cmd_fn(&cmds, Cmd::Wrap(None))).active(cur_wrap.is_none()),
                    RibbonControl::icon_label("Square", phosphor::SELECTION, "Wrap Square", push_cmd_fn(&cmds, Cmd::Wrap(Some(Wrap::Square)))).active(cur_wrap == Some(Wrap::Square)),
                    RibbonControl::icon_label("Top/Bot", phosphor::ROWS, "Wrap Top and Bottom", push_cmd_fn(&cmds, Cmd::Wrap(Some(Wrap::TopBottom)))).active(cur_wrap == Some(Wrap::TopBottom)),
                    RibbonControl::icon_label("Behind", phosphor::SELECTION_BACKGROUND, "Behind Text", push_cmd_fn(&cmds, Cmd::Wrap(Some(Wrap::Behind)))).active(cur_wrap == Some(Wrap::Behind)),
                    RibbonControl::icon_label("In Front", phosphor::SELECTION_FOREGROUND, "In Front of Text", push_cmd_fn(&cmds, Cmd::Wrap(Some(Wrap::InFront)))).active(cur_wrap == Some(Wrap::InFront)),
                ],
            )
            .priority(10);
            let img_align = RibbonGroup::controls(
                "ctx-img-align",
                vec![
                    RibbonControl::icon("Align Left", phosphor::ALIGN_LEFT, "Picture Left", push_cmd_fn(&cmds, Cmd::FloatAlign(HAlign::Start))).enabled(pic.flatten().is_some()).active(cur_h == Some(HAlign::Start)),
                    RibbonControl::icon("Align Center", phosphor::ALIGN_CENTER_HORIZONTAL, "Picture Centre", push_cmd_fn(&cmds, Cmd::FloatAlign(HAlign::Center))).enabled(pic.flatten().is_some()).active(cur_h == Some(HAlign::Center)),
                    RibbonControl::icon("Align Right", phosphor::ALIGN_RIGHT, "Picture Right", push_cmd_fn(&cmds, Cmd::FloatAlign(HAlign::End))).enabled(pic.flatten().is_some()).active(cur_h == Some(HAlign::End)),
                ],
            )
            .priority(9);
            tabs.push(RibbonTab::contextual("Image", vec![img_wrap, img_align]));
        } else if shape_on {
            let shp_group = RibbonGroup::controls(
                "ctx-shape",
                vec![
                    RibbonControl::icon_label("Format Shape", phosphor::SLIDERS, "Open Shape Format Inspector", push_cmd_fn(&cmds, Cmd::InspectorTab(0))),
                    RibbonControl::icon("Rotate Left", phosphor::ARROW_COUNTER_CLOCKWISE, "Rotate −15°", push_cmd_fn(&cmds, Cmd::ShapeTurn(-15))),
                    RibbonControl::icon("Rotate Right", phosphor::ARROW_CLOCKWISE, "Rotate +15°", push_cmd_fn(&cmds, Cmd::ShapeTurn(15))),
                ],
            )
            .priority(10);
            tabs.push(RibbonTab::contextual("Shape", vec![shp_group]));
        }

        let pal_state = self.chrome.palette.clone();
        let rev_pal = self.rev.clone();
        let ribbon = OfficinaRibbon::new(self.chrome.ribbon.clone(), w, tabs)
            .app_mark(AppMark {
                icon: phosphor::FILE_TEXT,
                label: "Officina Write",
            })
            .quick_access(qa)
            .title(doc_name, doc_dirty)
            .on_command_palette(move || {
                pal_state.open();
                rev_pal.set(rev_pal.get().wrapping_add(1));
            })
            .inspector_toggle(insp_open, push_cmd_fn(&cmds, Cmd::InspectorToggle));
        ribbon.render(ctx);
    }

    /// Renders the collapsible scrollable Right Inspector (`InspectorShell`,
    /// `248 px`) with **`Format` | `Styles` | `Outline`** tabs.
    pub(crate) fn render_inspector(&self, ctx: &mut Ctx, w: f32, h: f32) {
        // Keep inspector state synchronized if legacy `pane`/`outline` flags were toggled directly.
        let open = self.inspector_open();
        if !open {
            return;
        }
        if !self.chrome.inspector.is_open() {
            self.chrome.inspector.set_open(true);
            if self.outline.get() {
                self.chrome.inspector.active_tab.set(2);
            } else if self.pane.get() {
                self.chrome.inspector.active_tab.set(1);
            }
        }

        let pr = self.pages_rect(w, h);
        let x0 = pr.x() + pr.w();
        let y0 = pr.y();
        let pw = (w - x0).max(INSPECTOR_WIDTH).min(w);
        let ph = pr.h();
        let rect = Rect::new(x0, y0, pw, ph);

        let w_fmt = self.clone();
        let w_sty = self.clone();
        let w_out = self.clone();

        let tabs = vec![
            InspectorTab::new("Format", move |ctx, inner_w| {
                w_fmt.render_inspector_format_tab(ctx, inner_w);
            }),
            InspectorTab::new("Styles", move |ctx, inner_w| {
                w_sty.render_inspector_styles_tab(ctx, inner_w);
            }),
            InspectorTab::new("Outline", move |ctx, inner_w| {
                w_out.render_inspector_outline_tab(ctx, inner_w);
            }),
        ];

        let pane_close = self.pane.clone();
        let out_close = self.outline.clone();
        let rev_close = self.rev.clone();

        let pane_tab = self.pane.clone();
        let out_tab = self.outline.clone();
        let rev_tab = self.rev.clone();

        InspectorShell::new(self.chrome.inspector.clone(), rect, tabs)
            .on_close(move || {
                pane_close.set(false);
                out_close.set(false);
                rev_close.set(rev_close.get().wrapping_add(1));
            })
            .on_tab_change(move |idx| {
                pane_tab.set(idx == 1);
                out_tab.set(idx == 2);
                rev_tab.set(rev_tab.get().wrapping_add(1));
            })
            .render(ctx);
    }

    fn render_inspector_format_tab(&self, ctx: &mut Ctx, inner_w: f32) {
        let ed = self.doc.borrow().ed.clone();
        let (cf, pf, shape_data, page, sec) = {
            let e = ed.borrow();
            (
                e.format_at_caret(),
                e.para_format_at_caret(),
                e.shape_at_caret(),
                e.section_page(),
                e.section(),
            )
        };
        let cmds = self.cmds.clone();
        let h_c = pergola::theme::size::button_height_compact();
        let gap = space::XS;
        let half_w = ((inner_w - gap) * 0.5).floor().max(80.0);
        let cw_sz = ColorWell::chip(
            None,
            self.chrome.insp_text_color_open.clone(),
            officina_palette(),
            |_| {},
        )
        .natural_size();
        let well_row_h = cw_sz.h.max(h_c);

        // ── Section 1: Text / Font ───────────────────────────────────────────
        InspectorSection::new("Text", inner_w)
            .collapsible(self.chrome.insp_text_collapsed.clone())
            .show(ctx, |ctx| {
                let y0 = 0.0;
                let y1 = y0 + h_c + gap;
                let y2 = y1 + well_row_h + gap;
                let y3 = y2 + h_c + gap;
                let y4 = y3 + h_c + gap;
                let sec_h = y4 + h_c;

                inspector_box(ctx, inner_w, sec_h, |ctx| {
                    // Row 0: Family dropdown
                    let fam_items: Vec<MenuItem> = std::iter::once(MenuItem::new("Paragraph's"))
                        .chain(STYLE_FONTS.iter().map(|f| MenuItem::new(*f).radio(*cf.family == **f)))
                        .collect();
                    let c_fam = cmds.clone();
                    let fam_lbl = truncate_trigger_label(&cf.family, None, inner_w, h_c);
                    MenuButton::new(fam_lbl, self.chrome.insp_font_family_menu.clone(), fam_items, move |i| {
                        push_cmd_now(&c_fam, Cmd::FontFamily(i));
                    })
                    .at(0.0, y0)
                    .width(inner_w)
                    .compact()
                    .max_height(220.0)
                    .render(ctx);

                    // Row 1: Size Stepper + Text Color + Highlight
                    let sz_w = (inner_w - 2.0 * cw_sz.w - 2.0 * gap).max(80.0);
                    let c_sz = cmds.clone();
                    Stepper::stateless(cf.size as f64 / 2.0, 6.0, 144.0, 1.0, move |v| {
                        push_cmd_now(&c_sz, Cmd::FontSizeHalfPt((v * 2.0).round() as u16));
                    })
                    .at(0.0, y1 + (well_row_h - h_c) * 0.5)
                    .width(sz_w)
                    .compact()
                    .precision(0)
                    .suffix("pt")
                    .tooltip("Font Size")
                    .render(ctx);

                    let x_tc = sz_w + gap;
                    let c_tc = cmds.clone();
                    let cur_tc = if cf.color == 0 { None } else { Some(rgb_u32_to_color(cf.color)) };
                    ColorWell::chip(
                        cur_tc,
                        self.chrome.insp_text_color_open.clone(),
                        officina_palette(),
                        move |col| push_cmd_now(&c_tc, Cmd::FontColorRgb(col.map(color_to_rgb_u32))),
                    )
                    .at(x_tc, y1 + (well_row_h - cw_sz.h) * 0.5)
                    .align(PopupAlign::End)
                    .tooltip("Text Color")
                    .render(ctx);

                    let x_hl = x_tc + cw_sz.w + gap;
                    let c_hl = cmds.clone();
                    ColorWell::chip(
                        cf.highlight.map(rgb_u32_to_color),
                        self.chrome.insp_highlight_open.clone(),
                        officina_palette(),
                        move |col| push_cmd_now(&c_hl, Cmd::FontHighlightRgb(col.map(color_to_rgb_u32))),
                    )
                    .at(x_hl, y1 + (well_row_h - cw_sz.h) * 0.5)
                    .align(PopupAlign::End)
                    .tooltip("Highlight Color")
                    .render(ctx);

                    // Row 2: Style toggles: B | I | U | S | x² | x₂
                    let c_tog = cmds.clone();
                    Segmented::multi(vec![
                        SegmentItem::icon(phosphor::TEXT_B).tooltip("Bold").active(cf.bold),
                        SegmentItem::icon(phosphor::TEXT_ITALIC).tooltip("Italic").active(cf.italic),
                        SegmentItem::icon(phosphor::TEXT_UNDERLINE).tooltip("Underline").active(cf.underline),
                        SegmentItem::icon(phosphor::TEXT_STRIKETHROUGH).tooltip("Strikethrough").active(cf.strike || cf.dstrike),
                        SegmentItem::icon(phosphor::TEXT_SUPERSCRIPT).tooltip("Superscript").active(cf.vert == VertAlign::Super),
                        SegmentItem::icon(phosphor::TEXT_SUBSCRIPT).tooltip("Subscript").active(cf.vert == VertAlign::Sub),
                    ])
                    .at(0.0, y2)
                    .width(inner_w)
                    .compact()
                    .icon_size(14.0)
                    .on_toggle(move |idx, _| {
                        let tog = match idx {
                            0 => Toggle::Bold,
                            1 => Toggle::Italic,
                            2 => Toggle::Underline,
                            3 => Toggle::Strike,
                            4 => Toggle::Superscript,
                            _ => Toggle::Subscript,
                        };
                        push_cmd_now(&c_tog, Cmd::Toggle(tog));
                    })
                    .render(ctx);

                    // Row 3: Spacing & Width
                    let sp_w = 108.0_f32.min(half_w);
                    let wd_w = (inner_w - sp_w - gap).max(60.0);
                    let cur_sp_pt = cf.spacing as f64 / 20.0;
                    let c_sp = cmds.clone();
                    Stepper::stateless(cur_sp_pt, -5.0, 20.0, 0.5, move |next| {
                        push_cmd_now(&c_sp, Cmd::FontSpacing(next > cur_sp_pt));
                    })
                    .at(0.0, y3)
                    .width(sp_w)
                    .compact()
                    .precision(1)
                    .suffix("pt")
                    .tooltip("Letter Spacing")
                    .render(ctx);

                    let width_items: Vec<MenuItem> = FONT_WIDTHS
                        .iter()
                        .map(|p| MenuItem::new(format!("{p}%")).radio(cf.scale == *p))
                        .collect();
                    let wd_lbl = truncate_trigger_label(&format!("{}%", cf.scale), None, wd_w, h_c);
                    let c_wd = cmds.clone();
                    MenuButton::new(wd_lbl, self.chrome.insp_font_width_menu.clone(), width_items, move |i| {
                        push_cmd_now(&c_wd, Cmd::FontWidth(i));
                    })
                    .at(sp_w + gap, y3)
                    .width(wd_w)
                    .compact()
                    .tooltip("Character Width Scale")
                    .render(ctx);

                    // Row 4: Effects (Outline, Shadow, Emboss, Engrave)
                    let c_eff = cmds.clone();
                    Segmented::multi(
                        FONT_EFFECTS
                            .iter()
                            .map(|(lbl, bit)| SegmentItem::label(*lbl).active(cf.effects & bit != 0))
                            .collect::<Vec<_>>(),
                    )
                    .at(0.0, y4)
                    .width(inner_w)
                    .compact()
                    .on_toggle(move |idx, _| {
                        if let Some(&(_, bit)) = FONT_EFFECTS.get(idx) {
                            push_cmd_now(&c_eff, Cmd::FontEffect(bit));
                        }
                    })
                    .render(ctx);
                });
            });

        // ── Section 2: Paragraph ─────────────────────────────────────────────
        InspectorSection::new("Paragraph", inner_w)
            .collapsible(self.chrome.insp_para_collapsed.clone())
            .show(ctx, |ctx| {
                let y0 = 0.0;
                let y1 = y0 + h_c + gap;
                let y2 = y1 + h_c + gap;
                let y3 = y2 + h_c + gap;
                let sec_h = y3 + well_row_h;

                inspector_box(ctx, inner_w, sec_h, |ctx| {
                    // Row 0: Alignment Segmented
                    let c_al = cmds.clone();
                    Segmented::items(
                        Mutable::new(align_to_chrome(pf.align).index()),
                        vec![
                            SegmentItem::icon(phosphor::TEXT_ALIGN_LEFT).tooltip("Align Left"),
                            SegmentItem::icon(phosphor::TEXT_ALIGN_CENTER).tooltip("Align Center"),
                            SegmentItem::icon(phosphor::TEXT_ALIGN_RIGHT).tooltip("Align Right"),
                            SegmentItem::icon(phosphor::TEXT_ALIGN_JUSTIFY).tooltip("Justify"),
                        ],
                    )
                    .at(0.0, y0)
                    .width(inner_w)
                    .compact()
                    .icon_size(14.0)
                    .on_change(move |i| push_cmd_now(&c_al, Cmd::Align(align_from_chrome(TextAlign::from_index(i)))))
                    .render(ctx);

                    // Row 1: Indents (Left / Right) steppers
                    let ind_l = pf.indent_start as f64 / 1440.0;
                    let c_il = cmds.clone();
                    Stepper::stateless(ind_l, 0.0, 6.0, 0.25, move |v| {
                        push_cmd_now(&c_il, Cmd::Para(ParaCmd::Step(ParaField::IndentStart, v > ind_l)));
                    })
                    .at(0.0, y1)
                    .width(half_w)
                    .compact()
                    .precision(2)
                    .suffix("\"")
                    .tooltip("Left Indent")
                    .render(ctx);

                    let ind_r = pf.indent_end as f64 / 1440.0;
                    let c_ir = cmds.clone();
                    Stepper::stateless(ind_r, 0.0, 6.0, 0.25, move |v| {
                        push_cmd_now(&c_ir, Cmd::Para(ParaCmd::Step(ParaField::IndentEnd, v > ind_r)));
                    })
                    .at(half_w + gap, y1)
                    .width(half_w)
                    .compact()
                    .precision(2)
                    .suffix("\"")
                    .tooltip("Right Indent")
                    .render(ctx);

                    // Row 2: Space Before / After steppers
                    let sb_pt = pf.space_before as f64 / 20.0;
                    let c_sb = cmds.clone();
                    Stepper::stateless(sb_pt, 0.0, 144.0, 6.0, move |v| {
                        push_cmd_now(&c_sb, Cmd::Para(ParaCmd::Step(ParaField::SpaceBefore, v > sb_pt)));
                    })
                    .at(0.0, y2)
                    .width(half_w)
                    .compact()
                    .precision(0)
                    .suffix("pt")
                    .tooltip("Space Before")
                    .render(ctx);

                    let sa_pt = pf.space_after as f64 / 20.0;
                    let c_sa = cmds.clone();
                    Stepper::stateless(sa_pt, 0.0, 144.0, 6.0, move |v| {
                        push_cmd_now(&c_sa, Cmd::Para(ParaCmd::Step(ParaField::SpaceAfter, v > sa_pt)));
                    })
                    .at(half_w + gap, y2)
                    .width(half_w)
                    .compact()
                    .precision(0)
                    .suffix("pt")
                    .tooltip("Space After")
                    .render(ctx);

                    // Row 3: Line Spacing + Paragraph Shading ColorWell
                    let ls_w = (inner_w - cw_sz.w - gap).max(80.0);
                    let cur_ls = line_spacing_to_f32(pf.line_spacing);
                    let ls_presets: &[(f32, &str)] = &[(1.0, "1.0×"), (1.15, "1.15×"), (1.5, "1.5×"), (2.0, "2.0×")];
                    let ls_items: Vec<MenuItem> = ls_presets
                        .iter()
                        .map(|&(v, lbl)| MenuItem::new(format!("Spacing {lbl}")).radio((cur_ls - v).abs() < 0.03))
                        .collect();
                    let ls_lbl = truncate_trigger_label(&format!("Line {cur_ls:.2}×"), None, ls_w, h_c);
                    let c_ls = cmds.clone();
                    MenuButton::new(ls_lbl, self.chrome.insp_line_spacing_menu.clone(), ls_items, move |i| {
                        if let Some(&(v, _)) = ls_presets.get(i) {
                            push_cmd_now(&c_ls, Cmd::LineSpacingPct((v * 100.0).round() as u16));
                        }
                    })
                    .at(0.0, y3 + (well_row_h - h_c) * 0.5)
                    .width(ls_w)
                    .compact()
                    .tooltip("Line Spacing")
                    .render(ctx);

                    let c_sh = cmds.clone();
                    ColorWell::chip(
                        pf.shading.map(rgb_u32_to_color),
                        self.chrome.insp_para_shade_open.clone(),
                        officina_palette(),
                        move |col| push_cmd_now(&c_sh, Cmd::ParaShadingRgb(col.map(color_to_rgb_u32))),
                    )
                    .at(ls_w + gap, y3 + (well_row_h - cw_sz.h) * 0.5)
                    .align(PopupAlign::End)
                    .tooltip("Paragraph Shading")
                    .render(ctx);
                });
            });

        // ── Section 3: Shape (when caret is on a shape) ──────────────────────
        if let Some((_, _, sd)) = shape_data {
            InspectorSection::new("Shape", inner_w)
                .collapsible(self.chrome.insp_shape_collapsed.clone())
                .show(ctx, |ctx| {
                    let tf_h = pergola::theme::size::input_height();
                    let y0 = 0.0;
                    let y1 = y0 + well_row_h + gap;
                    let y2 = y1 + h_c + gap;
                    let y3 = y2 + h_c + gap;
                    let y4 = y3 + h_c + gap;
                    let y5 = y4 + h_c + gap;
                    let sec_h = y5 + tf_h;

                    inspector_box(ctx, inner_w, sec_h, |ctx| {
                        // Row 0: Fill + Line ColorWells
                        let lbl_st = TextStyle {
                            family: font::SANS.into(),
                            size: type_size::XS,
                            weight: Weight::Medium,
                            color: ctx.theme.text_secondary(),
                        };
                        ctx.add(Node::Text {
                            rect: Rect::new(0.0, y0 + (well_row_h - 14.0) * 0.5, 28.0, 14.0),
                            content: "Fill".into(),
                            style: lbl_st.clone(),
                        });
                        let c_fl = cmds.clone();
                        ColorWell::chip(
                            sd.fill.map(rgb_u32_to_color),
                            self.chrome.insp_shape_fill_open.clone(),
                            officina_palette(),
                            move |col| push_cmd_now(&c_fl, Cmd::ShapeFillRgb(col.map(color_to_rgb_u32))),
                        )
                        .at(32.0, y0 + (well_row_h - cw_sz.h) * 0.5)
                        .align(PopupAlign::End)
                        .tooltip("Shape Fill Color")
                        .render(ctx);

                        let line_lbl_x = half_w + gap;
                        ctx.add(Node::Text {
                            rect: Rect::new(line_lbl_x, y0 + (well_row_h - 14.0) * 0.5, 32.0, 14.0),
                            content: "Line".into(),
                            style: lbl_st,
                        });
                        let c_ln = cmds.clone();
                        ColorWell::chip(
                            sd.line.map(|l| rgb_u32_to_color(l.color)),
                            self.chrome.insp_shape_line_open.clone(),
                            officina_palette(),
                            move |col| push_cmd_now(&c_ln, Cmd::ShapeLineRgb(col.map(color_to_rgb_u32))),
                        )
                        .at(line_lbl_x + 36.0, y0 + (well_row_h - cw_sz.h) * 0.5)
                        .align(PopupAlign::End)
                        .tooltip("Shape Line Color")
                        .render(ctx);

                        // Row 1: StrokeWeightPicker + DashPatternPicker popovers
                        let line_wt_pt = sd.line.map_or(0.75_f32, |l| l.width as f32 / 20.0);
                        let line_dash = sd.line.map_or(DashStyle::Solid, |l| doc_dash_to_chrome(l.dash));

                        let sw_cur = self.chrome.insp_stroke_weight_cursor.clone();
                        let sw_open = self.chrome.insp_stroke_weight_open.clone();
                        let sw_probe = StrokeWeightPicker::new(line_wt_pt, sw_cur.clone(), |_| {}).width(164.0).natural_size();
                        let sw_panel = Size::new(sw_probe.w + 2.0 * PANEL_PADDING, sw_probe.h + 2.0 * PANEL_PADDING);
                        let c_sw = cmds.clone();
                        let sw_close = sw_open.clone();
                        let sw_lbl = truncate_trigger_label(&format!("{line_wt_pt:.1} pt"), None, half_w, h_c);
                        PanelButton::new(sw_lbl, sw_open, sw_panel, move |ctx, inner| {
                            let cc = c_sw.clone();
                            let oc = sw_close.clone();
                            StrokeWeightPicker::new(line_wt_pt, sw_cur.clone(), move |wt| {
                                oc.set(MenuState::default());
                                push_cmd_now(&cc, Cmd::ShapeLineWeightPt((wt * 10.0).round() as u16));
                            })
                            .at(inner.x(), inner.y())
                            .width(164.0)
                            .render(ctx);
                        })
                        .at(0.0, y1)
                        .width(half_w)
                        .compact()
                        .align(PopupAlign::End)
                        .tooltip("Stroke Weight")
                        .render(ctx);

                        let ds_cur = self.chrome.insp_dash_cursor.clone();
                        let ds_open = self.chrome.insp_dash_open.clone();
                        let ds_probe = DashPatternPicker::new(line_dash, ds_cur.clone(), |_| {}).width(152.0).natural_size();
                        let ds_panel = Size::new(ds_probe.w + 2.0 * PANEL_PADDING, ds_probe.h + 2.0 * PANEL_PADDING);
                        let c_ds = cmds.clone();
                        let ds_close = ds_open.clone();
                        let ds_lbl = truncate_trigger_label(line_dash.label(), None, half_w, h_c);
                        PanelButton::new(ds_lbl, ds_open, ds_panel, move |ctx, inner| {
                            let cc = c_ds.clone();
                            let oc = ds_close.clone();
                            DashPatternPicker::new(line_dash, ds_cur.clone(), move |d| {
                                oc.set(MenuState::default());
                                push_cmd_now(&cc, Cmd::ShapeLineDash(dash_chrome_to_index(d)));
                            })
                            .at(inner.x(), inner.y())
                            .width(152.0)
                            .render(ctx);
                        })
                        .at(half_w + gap, y1)
                        .width(half_w)
                        .compact()
                        .align(PopupAlign::End)
                        .tooltip("Dash Pattern")
                        .render(ctx);

                        // Row 2: ArrowheadPicker popovers (Start & End)
                        let head_k = sd.line.map_or(ArrowheadKind::None, |l| doc_arrow_to_chrome(l.head));
                        let tail_k = sd.line.map_or(ArrowheadKind::None, |l| doc_arrow_to_chrome(l.tail));
                        let as_cur = self.chrome.insp_arrow_start_cursor.clone();
                        let as_open = self.chrome.insp_arrow_start_open.clone();
                        let as_probe = ArrowheadPicker::new(ArrowEnd::Start, head_k, as_cur.clone(), |_| {}).natural_size();
                        let as_panel = Size::new(as_probe.w + 2.0 * PANEL_PADDING, as_probe.h + 2.0 * PANEL_PADDING);
                        let c_as = cmds.clone();
                        let as_close = as_open.clone();
                        PanelButton::new(truncate_trigger_label("Start", None, half_w, h_c), as_open, as_panel, move |ctx, inner| {
                            let cc = c_as.clone();
                            let oc = as_close.clone();
                            ArrowheadPicker::new(ArrowEnd::Start, head_k, as_cur.clone(), move |k| {
                                oc.set(MenuState::default());
                                push_cmd_now(&cc, Cmd::ShapeArrowHead(false, arrow_chrome_to_index(k)));
                            })
                            .at(inner.x(), inner.y())
                            .render(ctx);
                        })
                        .at(0.0, y2)
                        .width(half_w)
                        .compact()
                        .align(PopupAlign::End)
                        .tooltip("Start Arrowhead")
                        .render(ctx);

                        let ae_cur = self.chrome.insp_arrow_end_cursor.clone();
                        let ae_open = self.chrome.insp_arrow_end_open.clone();
                        let ae_probe = ArrowheadPicker::new(ArrowEnd::End, tail_k, ae_cur.clone(), |_| {}).natural_size();
                        let ae_panel = Size::new(ae_probe.w + 2.0 * PANEL_PADDING, ae_probe.h + 2.0 * PANEL_PADDING);
                        let c_ae = cmds.clone();
                        let ae_close = ae_open.clone();
                        PanelButton::new(truncate_trigger_label("End", None, half_w, h_c), ae_open, ae_panel, move |ctx, inner| {
                            let cc = c_ae.clone();
                            let oc = ae_close.clone();
                            ArrowheadPicker::new(ArrowEnd::End, tail_k, ae_cur.clone(), move |k| {
                                oc.set(MenuState::default());
                                push_cmd_now(&cc, Cmd::ShapeArrowHead(true, arrow_chrome_to_index(k)));
                            })
                            .at(inner.x(), inner.y())
                            .render(ctx);
                        })
                        .at(half_w + gap, y2)
                        .width(half_w)
                        .compact()
                        .align(PopupAlign::End)
                        .tooltip("End Arrowhead")
                        .render(ctx);

                        // Row 3: Rotation Stepper
                        let rot_deg = (sd.rot / 60_000) as f64;
                        let c_rot = cmds.clone();
                        Stepper::stateless(rot_deg, 0.0, 345.0, 15.0, move |v| {
                            push_cmd_now(&c_rot, Cmd::ShapeRotDeg(v.round() as i32));
                        })
                        .at(0.0, y3)
                        .width(inner_w)
                        .compact()
                        .precision(0)
                        .suffix("°")
                        .tooltip("Rotation")
                        .render(ctx);

                        // Row 4: Text Anchor Segmented
                        let anc_idx = match sd.anchor {
                            TextAnchor::Top => 0,
                            TextAnchor::Middle => 1,
                            TextAnchor::Bottom => 2,
                        };
                        let c_anc = cmds.clone();
                        Segmented::items(
                            Mutable::new(anc_idx),
                            vec![
                                SegmentItem::label("Top"),
                                SegmentItem::label("Middle"),
                                SegmentItem::label("Bottom"),
                            ],
                        )
                        .at(0.0, y4)
                        .width(inner_w)
                        .compact()
                        .on_change(move |i| push_cmd_now(&c_anc, Cmd::ShapeAnchorSet(i as u8)))
                        .render(ctx);

                        // Row 5: Shape text quick edit
                        let c_st = cmds.clone();
                        TextField::new(self.shape_text.clone())
                            .at(0.0, y5)
                            .placeholder("Shape text…")
                            .width(inner_w)
                            .on_submit(move |_| push_cmd_now(&c_st, Cmd::ShapeDone))
                            .render(ctx);
                    });
                });
        }

        // ── Section 4: Page & Margins ────────────────────────────────────────
        InspectorSection::new("Page & Margins", inner_w)
            .collapsible(self.chrome.insp_page_collapsed.clone())
            .show_divider(false)
            .show(ctx, |ctx| {
                let y0 = 0.0;
                let y1 = y0 + h_c + gap;
                let y2 = y1 + h_c + gap;
                let y3 = y2 + h_c + gap;
                let y4 = y3 + h_c + gap;
                let y5 = y4 + h_c + gap;
                let sec_h = y5 + h_c;

                inspector_box(ctx, inner_w, sec_h, |ctx| {
                    // Row 0: Orientation Segmented
                    let c_or = cmds.clone();
                    Segmented::items(
                        Mutable::new(if PageCmd::Landscape.is(&page) { 1 } else { 0 }),
                        vec![SegmentItem::label("Portrait"), SegmentItem::label("Landscape")],
                    )
                    .at(0.0, y0)
                    .width(inner_w)
                    .compact()
                    .on_change(move |i| {
                        push_cmd_now(&c_or, Cmd::Page(if i == 1 { PageCmd::Landscape } else { PageCmd::Portrait }));
                    })
                    .render(ctx);

                    // Row 1: Paper size Segmented
                    let c_sz = cmds.clone();
                    Segmented::items(
                        Mutable::new(if PageCmd::Letter.is(&page) { 1 } else { 0 }),
                        vec![SegmentItem::label("A4"), SegmentItem::label("Letter")],
                    )
                    .at(0.0, y1)
                    .width(inner_w)
                    .compact()
                    .on_change(move |i| {
                        push_cmd_now(&c_sz, Cmd::Page(if i == 1 { PageCmd::Letter } else { PageCmd::A4 }));
                    })
                    .render(ctx);

                    // Row 2: Top / Bottom margins steppers (inches)
                    let c_mt = cmds.clone();
                    Stepper::stateless(page.margin_top as f64 / 1440.0, 0.25, 3.0, 0.25, move |v| {
                        push_cmd_now(&c_mt, Cmd::PageMarginSide(0, (v * 1440.0).round() as i32));
                    })
                    .at(0.0, y2)
                    .width(half_w)
                    .compact()
                    .precision(2)
                    .suffix("\"")
                    .tooltip("Top Margin (in)")
                    .render(ctx);

                    let c_mb = cmds.clone();
                    Stepper::stateless(page.margin_bottom as f64 / 1440.0, 0.25, 3.0, 0.25, move |v| {
                        push_cmd_now(&c_mb, Cmd::PageMarginSide(1, (v * 1440.0).round() as i32));
                    })
                    .at(half_w + gap, y2)
                    .width(half_w)
                    .compact()
                    .precision(2)
                    .suffix("\"")
                    .tooltip("Bottom Margin (in)")
                    .render(ctx);

                    // Row 3: Left / Right margins steppers (inches)
                    let c_ml = cmds.clone();
                    Stepper::stateless(page.margin_start as f64 / 1440.0, 0.25, 3.0, 0.25, move |v| {
                        push_cmd_now(&c_ml, Cmd::PageMarginSide(2, (v * 1440.0).round() as i32));
                    })
                    .at(0.0, y3)
                    .width(half_w)
                    .compact()
                    .precision(2)
                    .suffix("\"")
                    .tooltip("Left Margin (in)")
                    .render(ctx);

                    let c_mr = cmds.clone();
                    Stepper::stateless(page.margin_end as f64 / 1440.0, 0.25, 3.0, 0.25, move |v| {
                        push_cmd_now(&c_mr, Cmd::PageMarginSide(3, (v * 1440.0).round() as i32));
                    })
                    .at(half_w + gap, y3)
                    .width(half_w)
                    .compact()
                    .precision(2)
                    .suffix("\"")
                    .tooltip("Right Margin (in)")
                    .render(ctx);

                    // Row 4: Columns Segmented
                    let c_col = cmds.clone();
                    Segmented::items(
                        Mutable::new((sec.columns.clamp(1, 3) - 1) as usize),
                        vec![
                            SegmentItem::label("1 Col"),
                            SegmentItem::label("2 Col"),
                            SegmentItem::label("3 Col"),
                        ],
                    )
                    .at(0.0, y4)
                    .width(inner_w)
                    .compact()
                    .on_change(move |i| push_cmd_now(&c_col, Cmd::Columns((i + 1) as u8)))
                    .render(ctx);

                    // Row 5: East Asian Language dropdown
                    let ea_items: Vec<MenuItem> = LANGS_EA
                        .iter()
                        .map(|(l, tag)| MenuItem::new(*l).radio(cf.lang_ea.as_deref() == *tag))
                        .collect();
                    let ea_raw = LANGS_EA
                        .iter()
                        .find(|(_, tag)| *tag == cf.lang_ea.as_deref())
                        .map_or("Asian Text as Document", |(l, _)| *l);
                    let ea_lbl = truncate_trigger_label(ea_raw, None, inner_w, h_c);
                    let c_ea = cmds.clone();
                    MenuButton::new(ea_lbl, self.chrome.insp_lang_ea_menu.clone(), ea_items, move |i| {
                        push_cmd_now(&c_ea, Cmd::LangEa(i));
                    })
                    .at(0.0, y5)
                    .width(inner_w)
                    .compact()
                    .tooltip("East Asian Language")
                    .render(ctx);
                });
            });
    }

    fn render_inspector_styles_tab(&self, ctx: &mut Ctx, inner_w: f32) {
        let ed = self.doc.borrow().ed.clone();
        let (rows, looks, cur, cur_char) = {
            let e = ed.borrow();
            let rows = pane_rows(&e);
            let looks: Vec<(String, f32, bool, bool, bool)> = rows
                .iter()
                .map(|r| match *r {
                    PaneRow::Heading(h) => (h.to_string(), 0.0, false, false, false),
                    PaneRow::Char(None) => ("No Character Style".into(), 0.0, false, false, false),
                    PaneRow::Para(id) | PaneRow::Char(Some(id)) => {
                        let s = &e.doc.styles.styles[id as usize];
                        let (_, base) = e.doc.styles.para_format(0, &Default::default());
                        let cf = if matches!(r, PaneRow::Para(_)) {
                            e.doc.styles.para_format(id, &Default::default()).1
                        } else {
                            e.doc.styles.char_format(
                                &base,
                                &officina_text::model::CharAttrs {
                                    style: Some(id),
                                    ..Default::default()
                                },
                            )
                        };
                        let mono = ["Mono", "Code", "Courier", "Consolas"]
                            .iter()
                            .any(|m| cf.family.contains(m));
                        (s.name.to_string(), cf.size as f32 / 2.0, cf.bold, cf.italic, mono)
                    }
                })
                .collect();
            (rows, looks, e.style_at_caret(), e.char_style_at_caret())
        };

        let t = ctx.theme;
        let list_stack = ctx.push(Node::stack(Axis::Vertical, Rect::new(0.0, 0.0, inner_w, 0.0), 0.0));
        ctx.set_flex(list_stack, FlexStyle { align: FlexAlign::Stretch, ..FlexStyle::default() });

        for (k, r) in rows.iter().enumerate() {
            let (name, pt, bold, italic, mono) = looks[k].clone();
            match *r {
                PaneRow::Heading(_) => {
                    let hdr = ctx.push(Node::Rect {
                        rect: Rect::new(0.0, 0.0, inner_w, PANE_ROW_H),
                        fill: Color::TRANSPARENT,
                        radius: 0.0,
                    });
                    ctx.tree.insert(
                        Some(hdr),
                        Node::Text {
                            rect: Rect::new(2.0, 12.0, (inner_w - 4.0).max(1.0), 16.0),
                            content: name,
                            style: TextStyle {
                                family: font::SANS.into(),
                                size: type_size::XS,
                                weight: Weight::Semibold,
                                color: t.text_secondary(),
                            },
                        },
                    );
                    ctx.pop();
                }
                row => {
                    let on = match row {
                        PaneRow::Para(id) => id == cur,
                        PaneRow::Char(c) => c == cur_char,
                        _ => false,
                    };
                    let cmd = match row {
                        PaneRow::Para(id) => Cmd::PaneStyle(id),
                        PaneRow::Char(c) => Cmd::PaneChar(c),
                        _ => Cmd::StylesPane,
                    };
                    let hit = ctx.add(Node::Rect {
                        rect: Rect::new(0.0, 0.0, inner_w, PANE_ROW_H),
                        fill: if on { t.accent_bg() } else { Color::TRANSPARENT },
                        radius: radius::SM,
                    });
                    let hov = ctx.is_hovered(hit);
                    if !on && hov {
                        if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(hit) {
                            *fill = t.state_hover();
                        }
                    }
                    let cmds = self.cmds.clone();
                    ctx.on_click(hit, move || push_cmd_now(&cmds, cmd));
                    // Pin preview sizes to the 3 chrome font atlas tiers (XS=11, SM=13, MD=15).
                    let px = if pt >= 15.0 {
                        type_size::MD
                    } else if pt > 0.0 && pt <= 10.0 {
                        type_size::XS
                    } else {
                        type_size::SM
                    };
                    let shown = if italic { format!("{name}  (italic)") } else { name };
                    let text_col = if on { t.accent_fg() } else { t.text_primary() };
                    ctx.tree.insert(
                        Some(hit),
                        Node::Text {
                            rect: Rect::new(
                                8.0,
                                (PANE_ROW_H - px * 1.25) * 0.5,
                                (inner_w - 56.0).max(40.0),
                                px * 1.25,
                            ),
                            content: shown,
                            style: TextStyle {
                                family: if mono { font::MONO.into() } else { font::SANS.into() },
                                size: px,
                                weight: if bold { Weight::Bold } else { Weight::Regular },
                                color: text_col,
                            },
                        },
                    );
                    if pt > 0.0 {
                        ctx.tree.insert(
                            Some(hit),
                            Node::Text {
                                rect: Rect::new(
                                    (inner_w - 44.0).max(4.0),
                                    (PANE_ROW_H - 14.0) * 0.5,
                                    40.0,
                                    14.0,
                                ),
                                content: format!("{pt:.0} pt"),
                                style: TextStyle {
                                    family: font::SANS.into(),
                                    size: type_size::XS,
                                    weight: Weight::Regular,
                                    color: if on { t.accent_fg() } else { t.text_tertiary() },
                                },
                            },
                        );
                    }
                }
            }
        }

        ctx.pop();

        // Footer button to open full Style Editor (wrapped in free-layout box
        // so sibling halo/ring/bg nodes stay stacked instead of expanding flex).
        let h_c = pergola::theme::size::button_height_compact();
        let cmds_edit = self.cmds.clone();
        inspector_box(ctx, inner_w, h_c, |ctx| {
            Button::secondary("Edit Styles…")
                .at(0.0, 0.0)
                .width(inner_w)
                .compact()
                .on_click(move || push_cmd_now(&cmds_edit, Cmd::StyleOpen))
                .render(ctx);
        });
    }

    fn render_inspector_outline_tab(&self, ctx: &mut Ctx, inner_w: f32) {
        let ed = self.doc.borrow().ed.clone();
        let (heads, cur) = {
            let e = ed.borrow();
            (e.headings(), e.heading_at_caret())
        };
        let t = ctx.theme;
        let cmds = self.cmds.clone();

        // Compact 4-button action strip (height 28 px; with 12 px inspector padding + 12 px stack gap => headings start at y = 32+12+28+12 = 84 = OUTLINE_TOP!)
        let gap = 4.0;
        let h_c = pergola::theme::size::button_height_compact();
        let btn_y = (28.0 - h_c) * 0.5;
        let avail = (inner_w - 3.0 * gap).max(160.0);
        // Proportional widths so "Promote" & "Demote" never clip while summing to `inner_w`.
        let w_up = (avail * 0.16).floor().max(30.0);
        let w_dn = (avail * 0.23).floor().max(44.0);
        let w_pr = (avail * 0.31).floor().max(58.0);
        let w_dm = (avail - w_up - w_dn - w_pr).max(54.0);
        inspector_box(ctx, inner_w, 28.0, |ctx| {
            let mut x = 0.0;
            for (label, bw, c) in [
                ("Up", w_up, Cmd::OutlineMove(true)),
                ("Down", w_dn, Cmd::OutlineMove(false)),
                ("Promote", w_pr, Cmd::OutlineLevel(false)),
                ("Demote", w_dm, Cmd::OutlineLevel(true)),
            ] {
                let cc = cmds.clone();
                Button::secondary(label)
                    .at(x, btn_y)
                    .width(bw)
                    .compact()
                    .on_click(move || push_cmd_now(&cc, c))
                    .render(ctx);
                x += bw + gap;
            }
        });

        let list = ctx.push(Node::stack(Axis::Vertical, Rect::new(0.0, 0.0, inner_w, 0.0), 0.0));
        ctx.set_flex(list, FlexStyle { align: FlexAlign::Stretch, ..FlexStyle::default() });
        if heads.is_empty() {
            ctx.add(Node::Text {
                rect: Rect::new(0.0, 0.0, inner_w, 20.0),
                content: "No headings".into(),
                style: TextStyle {
                    family: font::SANS.into(),
                    size: type_size::SM,
                    weight: Weight::Regular,
                    color: t.text_tertiary(),
                },
            });
        } else {
            for (b, level, text) in heads {
                let is_cur = cur == Some(b);
                let hit = ctx.add(Node::Rect {
                    rect: Rect::new(0.0, 0.0, inner_w, OUTLINE_ROW_H),
                    fill: if is_cur { t.accent_bg() } else { Color::TRANSPARENT },
                    radius: radius::XS,
                });
                let hov = ctx.is_hovered(hit);
                if !is_cur && hov {
                    if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(hit) {
                        *fill = t.state_hover();
                    }
                }
                let cc = cmds.clone();
                ctx.on_click(hit, move || push_cmd_now(&cc, Cmd::OutlineGo(b)));
                let indent = 6.0 + (level.saturating_sub(1)) as f32 * OUTLINE_INDENT;
                let shown = if text.trim().is_empty() {
                    "(empty heading)".to_string()
                } else {
                    text.chars()
                        .filter(|c| *c != officina_text::model::OBJECT_CHAR)
                        .collect()
                };
                ctx.tree.insert(
                    Some(hit),
                    Node::Text {
                        rect: Rect::new(
                            indent,
                            (OUTLINE_ROW_H - 16.0) * 0.5,
                            (inner_w - indent - 6.0).max(20.0),
                            16.0,
                        ),
                        content: shown,
                        style: TextStyle {
                            family: font::SANS.into(),
                            size: type_size::SM,
                            weight: if level == 1 { Weight::Semibold } else { Weight::Regular },
                            color: if is_cur { t.accent_fg() } else { t.text_primary() },
                        },
                    },
                );
            }
        }
        ctx.pop();
    }

    /// Renders the unified `28 px` bottom [`ZoomStatusBar`].
    pub(crate) fn render_zoom_status_bar(&self, ctx: &mut Ctx, w: f32, h: f32, status: &str) {
        self.sync_zoom_hud();
        let ed = self.doc.borrow().ed.clone();
        let (line, continuous, reading) = {
            let mut e = ed.borrow_mut();
            let c = e.caret;
            let page = e.spot(c).page + 1;
            let n = e.pages.pages().len();
            let total = if e.pages.done() { format!("{n}") } else { format!("≈{n}+") };
            let words = if e.has_selection() {
                format!("{} of {} words", group(e.counts().words), group(e.words.total().words))
            } else {
                let cnt = e.words.total();
                format!("{} words, {} characters", group(cnt.words), group(cnt.chars))
            };
            let mut pos = format!("Page {page} of {total} · {words}");
            let all_scoped = e.doc.scoped_edits();
            if !all_scoped.is_empty() {
                let mut people: Vec<officina_text::model::RevId> = Vec::new();
                let mut names: Vec<&str> = Vec::new();
                for x in all_scoped.iter() {
                    if !people.contains(&x.edit.rev) {
                        people.push(x.edit.rev);
                        if let Some(r) = e.doc.revisions.get(x.edit.rev) {
                            if !names.contains(&&*r.author) {
                                names.push(&r.author);
                            }
                        }
                    }
                }
                let en = all_scoped.len();
                let things = if en == 1 { "1 edit".to_string() } else { format!("{en} edits") };
                pos += &if names.len() > 1 {
                    format!(" · {things} by {} people", names.len())
                } else {
                    format!(" · {things}")
                };
            }
            if e.doc.tracking {
                pos += " · Tracking";
            }
            if !status.is_empty() {
                pos.push_str(" · ");
                pos.push_str(status);
            }
            (pos, e.continuous, e.reading)
        };

        let cmds = self.cmds.clone();
        let toggles = vec![
            StatusToggle::new(
                "Page View",
                phosphor::FILE_TEXT,
                "Page View",
                !continuous && !reading,
                {
                    let c = cmds.clone();
                    move || {
                        if continuous {
                            push_cmd_now(&c, Cmd::Continuous);
                        }
                    }
                },
            ),
            StatusToggle::new(
                "Continuous View",
                phosphor::ROWS,
                "Continuous View",
                continuous && !reading,
                {
                    let c = cmds.clone();
                    move || {
                        if !continuous {
                            push_cmd_now(&c, Cmd::Continuous);
                        }
                    }
                },
            ),
            StatusToggle::new(
                "Read Mode",
                phosphor::BOOK_OPEN,
                "Read Mode",
                reading,
                push_cmd_fn(&cmds, Cmd::ReadMode),
            ),
        ];

        let sy = h - STATUS_BAR_H;
        let z_cmds = cmds.clone();
        ZoomStatusBar::new(
            Rect::new(0.0, sy, w, STATUS_BAR_H),
            self.chrome.zoom_hud.clone(),
            move |act| match act {
                ZoomAction::SetZoom(z) => {
                    let pct = (z * 100.0).round().clamp(25.0, 400.0) as u16;
                    push_cmd_now(&z_cmds, Cmd::Tool(ToolCmd::ZoomSet(pct)));
                }
                ZoomAction::ZoomIn => push_cmd_now(&z_cmds, Cmd::Tool(ToolCmd::ZoomIn)),
                ZoomAction::ZoomOut => push_cmd_now(&z_cmds, Cmd::Tool(ToolCmd::ZoomOut)),
                ZoomAction::FitPage => push_cmd_now(&z_cmds, Cmd::ZoomFitPage),
                ZoomAction::FitWidth => push_cmd_now(&z_cmds, Cmd::ZoomFitWidth),
            },
        )
        .toggles(toggles)
        .left_slot(move |ctx, left_r| {
            let style = TextStyle {
                family: font::SANS.into(),
                size: type_size::XS,
                weight: Weight::Regular,
                color: ctx.theme.text_secondary(),
            };
            let clipped = fit_text(&line, left_r.w(), &style);
            let m = Node::measure_text(&clipped, &style);
            ctx.add(Node::Text {
                rect: Rect::new(
                    left_r.x(),
                    left_r.y() + (left_r.h() - m.h) * 0.5,
                    m.w.min(left_r.w()),
                    m.h,
                ),
                content: clipped,
                style,
            });
        })
        .render(ctx);
    }

    /// Renders the modal [`CommandPalette`] overlay when open (`Ctrl+Shift+P`).
    pub(crate) fn render_command_palette(&self, ctx: &mut Ctx, w: f32, h: f32) {
        if !self.chrome.palette.is_open() {
            return;
        }
        let entries = self.palette_entries();
        let cmds = self.cmds.clone();
        let rev = self.rev.clone();
        let rev_close = self.rev.clone();
        CommandPalette::new(self.chrome.palette.clone(), &entries, w, h, move |cmd| {
            push_cmd_now(&cmds, cmd);
            rev.set(rev.get().wrapping_add(1));
        })
        .on_close(move || rev_close.set(rev_close.get().wrapping_add(1)))
        .render(ctx);
    }
}

/// Fixed-size free-layout container inside `InspectorSection` / Inspector tabs
/// so multi-node `.at(x, y)` widgets (`MenuButton`, `Stepper`, `ColorWell`,
/// `Segmented`, `PanelButton`, `Button`, `TextField`) keep their sibling
/// `halo`/`ring`/`bg` layers aligned instead of being spread as separate flex
/// children.
fn inspector_box(ctx: &mut Ctx, w: f32, h: f32, draw: impl FnOnce(&mut Ctx)) {
    let container = ctx.push(Node::vstack(Rect::new(0.0, 0.0, w, h), 0.0));
    ctx.set_flex(container, FlexStyle { free: true, ..FlexStyle::default() });
    draw(ctx);
    ctx.pop();
}

/// Renders the Quick Styles `PanelButton` + live styled preview rows popover
/// (`Normal`, `Heading 1`, `Heading 2`, `Heading 3`, `Quote`, `Code` + custom
/// document styles + `"Edit Styles…"` / `"Styles Inspector"`).
fn render_quick_styles_popover(
    ctx: &mut Ctx,
    r: Rect,
    current_style: &str,
    doc_styles: &[(officina_text::model::StyleId, std::sync::Arc<str>)],
    open: Mutable<MenuState>,
    cmds: Arc<std::sync::Mutex<Vec<Cmd>>>,
) {
    let row_h = 28.0;
    let footer_h = 30.0;
    let panel_w = 212.0;
    let total_rows = QUICK_STYLE_PRESETS.len();
    let panel_h = total_rows as f32 * row_h + 10.0 + footer_h + 2.0 * PANEL_PADDING;

    let raw = if current_style.is_empty() { "Normal" } else { current_style };
    let label = truncate_trigger_label(raw, None, r.w(), r.h());

    let cur_owned = current_style.to_string();
    let open_close = open.clone();
    let _ = doc_styles;

    PanelButton::new(label, open, Size::new(panel_w, panel_h), move |ctx, inner| {
        let t = ctx.theme;
        let mut y = inner.y();
        for (i, &preset) in QUICK_STYLE_PRESETS.iter().enumerate() {
            let row_r = Rect::new(inner.x(), y, inner.w(), row_h);
            let is_active = cur_owned.eq_ignore_ascii_case(preset);
            let hit = ctx.add(Node::Rect {
                rect: row_r,
                fill: if is_active { t.accent_bg() } else { Color::TRANSPARENT },
                radius: radius::XS,
            });
            if !is_active && ctx.is_hovered(hit) {
                if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(hit) {
                    *fill = t.state_hover();
                }
            }
            let c_pick = cmds.clone();
            let o_pick = open_close.clone();
            ctx.on_click(hit, move || {
                o_pick.set(MenuState::default());
                push_cmd_now(&c_pick, Cmd::QuickStylePreset(i as u8));
            });

            // Live styled preview typography (pinned to XS/SM/MD atlas tiers)
            let (fam, sz, wt, text_col, prefix_bar) = match i {
                1 => (font::SANS, type_size::MD, Weight::Bold, t.text_primary(), false),
                2 => (font::SANS, type_size::SM, Weight::Bold, t.text_primary(), false),
                3 => (font::SANS, type_size::SM, Weight::Semibold, t.text_secondary(), false),
                4 => (font::SANS, type_size::SM, Weight::Regular, t.text_secondary(), true),
                5 => (font::MONO, type_size::SM, Weight::Regular, t.text_primary(), false),
                _ => (font::SANS, type_size::SM, Weight::Regular, t.text_primary(), false),
            };
            let fg = if is_active { t.accent_fg() } else { text_col };
            let mut tx = row_r.x() + space::XS;
            if prefix_bar {
                ctx.tree.insert(
                    Some(hit),
                    Node::Rect {
                        rect: Rect::new(tx, row_r.y() + 6.0, 2.0, row_r.h() - 12.0),
                        fill: t.accent_mark(),
                        radius: 1.0,
                    },
                );
                tx += 8.0;
            }
            let style = TextStyle { family: fam.into(), size: sz, weight: wt, color: fg };
            let m = Node::measure_text(preset, &style);
            ctx.tree.insert(
                Some(hit),
                Node::Text {
                    rect: Rect::new(tx, row_r.y() + (row_r.h() - m.h) * 0.5, m.w.min(row_r.w() - 16.0), m.h),
                    content: preset.into(),
                    style,
                },
            );
            y += row_h;
        }

        // Divider + Styles Inspector / Edit Styles footer
        ctx.add(Node::Rect {
            rect: Rect::new(inner.x(), y + 4.0, inner.w(), stroke::DEFAULT),
            fill: t.border_default(),
            radius: 0.0,
        });
        let fy = y + 10.0;
        let half = ((inner.w() - space::XXS) * 0.5).max(60.0);
        let c_insp = cmds.clone();
        let o_insp = open_close.clone();
        Button::ghost("All Styles")
            .at(inner.x(), fy)
            .width(half)
            .compact()
            .on_click(move || {
                o_insp.set(MenuState::default());
                push_cmd_now(&c_insp, Cmd::InspectorTab(1));
            })
            .render(ctx);

        let c_ed = cmds.clone();
        let o_ed = open_close.clone();
        Button::ghost("Edit Styles…")
            .at(inner.x() + half + space::XXS, fy)
            .width(half)
            .compact()
            .on_click(move || {
                o_ed.set(MenuState::default());
                push_cmd_now(&c_ed, Cmd::StyleOpen);
            })
            .render(ctx);
    })
    .at(r.x(), r.y())
    .width(r.w())
    .height(r.h())
    .tooltip("Quick Styles Gallery")
    .render(ctx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Ui, Write};
    use crate::doc::Doc;
    use crate::refs::RefBarKind;
    use pergola::event::{Event, Key, KeyEventKind, Modifiers};
    use pergola::geom::Point;
    use pergola::interaction::Interactions;
    use pergola::node::NodeTree;
    use pergola::theme::Semantic;
    use pergola::widgets::ScrollState;

    fn mk_write(text: &str, name: &str) -> Write {
        let doc = Doc::from_text(name, text.as_bytes()).unwrap();
        Write::new(
            doc,
            Mutable::new(ScrollState::default()),
            Mutable::new(Ui::default()),
            Mutable::new(0),
            (1280.0, 720.0),
        )
    }

    fn run(w: &Write, c: Cmd) -> Vec<Cmd> {
        w.cmds.lock().unwrap().push(c);
        w.take_cmds()
    }

    fn render_tree(w: &Write, theme: Semantic) -> NodeTree {
        pergola::view::render(w, theme).0
    }

    fn colors_equal(a: Color, b: Color) -> bool {
        (a.r - b.r).abs() < 0.005
            && (a.g - b.g).abs() < 0.005
            && (a.b - b.b).abs() < 0.005
            && (a.a - b.a).abs() < 0.005
    }

    fn count_accent_fill_nodes(tree: &NodeTree, theme: Semantic) -> usize {
        let af = theme.accent_fill();
        tree.iter()
            .filter(|(_, n)| matches!(n, Node::Rect { fill, .. } if colors_equal(*fill, af)))
            .count()
    }

    #[test]
    fn default_1280x720_canvas_budget_title_width_zero_accent_fill_and_op_count() {
        let w = mk_write("Hello Atrium Write.", "Quarterly-Report.owrite");
        assert!(!w.inspector_open(), "inspector must be closed by default");

        // 1. Default 1280×720 canvas >= 75.0% (exact target: 1280 × 620 = 793,600 px² = 86.1%)
        let pr = w.pages_rect(1280.0, 720.0);
        assert_eq!(pr, Rect::new(0.0, 72.0, 1280.0, 620.0));
        let area = pr.w() * pr.h();
        let pct = area / (1280.0 * 720.0) * 100.0;
        assert!(pct >= 75.0, "default canvas {pct:.1}% must be >= 75.0%");
        assert!((pct - 86.11).abs() < 0.2, "expected ~86.1%, got {pct:.2}%");

        // Folded ribbon (32 px) increases canvas to 1280 × 660 = 91.7%
        w.chrome.ribbon.set_collapsed(true);
        let pr_folded = w.pages_rect(1280.0, 720.0);
        assert_eq!(pr_folded, Rect::new(0.0, 32.0, 1280.0, 660.0));
        w.chrome.ribbon.set_collapsed(false);

        // 2. Title width > 0 px at 1280×720 (fixing old 0 px overflow bug)
        for theme in [Semantic::LIGHT, Semantic::DARK] {
            let tree = render_tree(&w, theme);
            let title_node = tree.iter().find_map(|(_, n)| match n {
                Node::Text { rect, content, .. } if content.contains("Quarterly-Report") => Some(*rect),
                _ => None,
            });
            let tr = title_node.expect("document title must render in Tier 1 at 1280×720");
            assert!(tr.w() > 0.0, "title width must be > 0 px, got {:?}", tr);
            assert!(tr.x() + tr.w() <= 1280.0, "title must not overflow right edge: {:?}", tr);

            // 3. Zero solid accent_fill nodes in default chrome across all 6 tabs
            for tab_idx in 0..6 {
                w.chrome.ribbon.select_tab(tab_idx);
                let tab_tree = render_tree(&w, theme);
                let af_count = count_accent_fill_nodes(&tab_tree, theme);
                assert_eq!(
                    af_count, 0,
                    "tab {tab_idx} must have 0 solid accent_fill nodes in default chrome"
                );
            }
        }
        w.chrome.ribbon.select_tab(0);

        // 4. Persistent chrome op count (Ribbon + ZoomStatusBar) < 600
        let (mut chrome_tree, mut inter) = (NodeTree::new(), Interactions::new());
        {
            let mut ctx = Ctx::new(&mut chrome_tree, &mut inter, Semantic::LIGHT);
            w.render_ribbon(&mut ctx, 1280.0);
            w.render_zoom_status_bar(&mut ctx, 1280.0, 720.0, "");
        }
        let chrome_ops = chrome_tree.iter().count();
        assert!(
            chrome_ops < 600,
            "persistent chrome op count must be < 600, got {chrome_ops}"
        );
    }

    #[test]
    fn shortcuts_command_palette_ctrl_shift_p_preserves_ctrl_k_and_ctrl_p() {
        let w = mk_write("Link target text.", "doc.owrite");
        let ctrl_shift = Modifiers { ctrl: true, shift: true, alt: false, meta: false };
        let ctrl_only = Modifiers { ctrl: true, shift: false, alt: false, meta: false };
        let ctrl_alt = Modifiers { ctrl: true, shift: false, alt: true, meta: false };

        // 1. Ctrl+Shift+P opens Command Palette and does NOT queue Print
        let ev_pal = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Char,
            modifiers: ctrl_shift,
            chars: "P".into(),
        };
        assert!(w.handle_key_event(&ev_pal));
        assert!(w.chrome.palette.is_open(), "Ctrl+Shift+P must open Command Palette");
        assert!(w.take_cmds().is_empty(), "Ctrl+Shift+P must not trigger Print");

        // Render palette overlay and run a command via fuzzy query + Enter
        w.chrome.palette.query.set(pergola::text_edit::TextEdit::new("Word Count"));
        let pal_tree = render_tree(&w, Semantic::LIGHT);
        let pal_texts: Vec<String> = pal_tree
            .iter()
            .filter_map(|(_, n)| match n {
                Node::Text { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect();
        assert!(pal_texts.iter().any(|s| s.contains("Word Count")), "palette should list Word Count");

        let ev_enter = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Enter,
            modifiers: Modifiers::default(),
            chars: String::new(),
        };
        assert!(w.handle_key_event(&ev_enter));
        assert!(!w.chrome.palette.is_open(), "Enter closes palette");
        w.take_cmds();
        assert!(w.tools.get_cloned().word_count.open, "palette executed Word Count");

        // 2. Ctrl+P (with !shift) queues Print and does NOT open Command Palette
        let ev_print = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Char,
            modifiers: ctrl_only,
            chars: "p".into(),
        };
        assert!(w.handle_key_event(&ev_print));
        assert!(!w.chrome.palette.is_open(), "Ctrl+P must not open Command Palette");
        assert_eq!(w.take_cmds(), vec![Cmd::Print]);

        // 3. Ctrl+K is NOT intercepted by Command Palette; reaches RichTextView Hyperlink!
        let ev_k = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Char,
            modifiers: ctrl_only,
            chars: "k".into(),
        };
        assert!(!w.handle_key_event(&ev_k), "Ctrl+K must not be stolen by Command Palette");
        assert!(!w.chrome.palette.is_open());

        let mut app = pergola::app::App::new(w.clone());
        app.tick();
        // Focus the RichTextView canvas and send Ctrl+K
        let pt = Point::new(640.0, 320.0);
        app.handle_event(Event::PointerDown { at: pt });
        app.handle_event(Event::PointerUp { at: pt });
        app.tick();
        app.handle_event(ev_k);
        app.tick();
        w.take_cmds();
        assert_eq!(
            w.refs.get_cloned().open,
            Some(RefBarKind::Hyperlink),
            "Ctrl+K must still open Hyperlink bar"
        );
        assert!(!w.chrome.palette.is_open());

        // 4. Ctrl+F1 folds/unfolds Ribbon; Ctrl+Alt+I toggles Inspector
        let ev_f1 = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::F(1),
            modifiers: ctrl_only,
            chars: String::new(),
        };
        assert!(w.handle_key_event(&ev_f1));
        assert!(w.chrome.ribbon.is_collapsed());
        assert!(w.handle_key_event(&ev_f1));
        assert!(!w.chrome.ribbon.is_collapsed());

        let ev_insp = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Char,
            modifiers: ctrl_alt,
            chars: "i".into(),
        };
        assert!(w.handle_key_event(&ev_insp));
        w.take_cmds();
        assert!(w.inspector_open());
        assert!(w.handle_key_event(&ev_insp));
        w.take_cmds();
        assert!(!w.inspector_open());
    }

    #[test]
    fn table_grid_popover_shape_picker_quick_styles_and_zoom_slider() {
        let w = mk_write("First paragraph.", "report.owrite");

        // 1. Insert tab: open Table GridSizePopover -> verify grid + insert R×C table
        w.chrome.ribbon.select_tab(1); // Insert
        w.chrome.table_grid_open.set(MenuState::opened(None));
        let tree = render_tree(&w, Semantic::LIGHT);
        let texts: Vec<String> = tree
            .iter()
            .filter_map(|(_, n)| match n {
                Node::Text { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|s| s == "Table"), "Insert tab must show Table trigger");
        assert!(
            texts.iter().any(|s| s.contains("Table") && s.contains('×')),
            "open GridSizePopover must show live C × R Table readout: {texts:?}"
        );

        // Click directly on cell (col=4, row=3) inside the open GridSizePopover overlay!
        let grid_cell_rects: Vec<Rect> = tree
            .iter()
            .filter_map(|(_, n)| match n {
                Node::Rect { rect, .. }
                    if rect.y() < 300.0
                        && (rect.w() - officina_chrome::GRID_CELL_SIZE).abs() < 0.5
                        && (rect.h() - officina_chrome::GRID_CELL_SIZE).abs() < 0.5 =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .collect();
        assert_eq!(grid_cell_rects.len(), 48, "8×6 GridSizePopover must emit 48 direct Node::Rect cells");
        // Cell at row=2 (3rd row), col=3 (4th col) => 0-based index 2 * 8 + 3 = 19 -> 3 rows × 4 cols!
        let target_cell = grid_cell_rects[2 * 8 + 3];
        let cell_pt = Point::new(
            target_cell.x() + target_cell.w() * 0.5,
            target_cell.y() + target_cell.h() * 0.5,
        );
        let mut app = pergola::app::App::new(w.clone());
        app.tick();
        app.handle_event(Event::PointerDown { at: cell_pt });
        app.handle_event(Event::PointerUp { at: cell_pt });
        app.tick();
        w.take_cmds();
        assert!(!w.chrome.table_grid_open.get().open, "picking a cell closes GridSizePopover");
        let (in_table, max_row, max_col) = {
            let d = w.doc.borrow();
            let e = d.ed.borrow();
            let in_t = e.doc.cell(e.caret.block).is_some();
            let mut mr = 0usize;
            let mut mc = 0usize;
            for b in 0..e.doc.blocks.len() {
                if let Some(c) = e.doc.cell(b) {
                    mr = mr.max((c.row + 1) as usize);
                    mc = mc.max((c.col + 1) as usize);
                }
            }
            (in_t, mr, mc)
        };
        assert!(in_table, "clicking GridSizePopover cell must place caret inside the new table");
        assert_eq!((max_row, max_col), (3, 4), "cell (r=2,c=3) must insert a 3×4 table");
        // Verify contextual [Table] tab appears when caret is inside table
        let tbl_tree = render_tree(&w, Semantic::LIGHT);
        let tbl_texts: Vec<String> = tbl_tree
            .iter()
            .filter_map(|(_, n)| match n {
                Node::Text { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect();
        assert!(tbl_texts.iter().any(|s| s == "Table"), "contextual Table tab must appear");

        // 2. Visual Shape Picker renders mini vector previews and inserts shape
        w.chrome.shape_picker_open.set(MenuState::opened(None));
        let shp_tree = render_tree(&w, Semantic::LIGHT);
        let has_vector_preview = shp_tree
            .iter()
            .any(|(_, n)| matches!(n, Node::Fill(_) | Node::Path { .. }));
        assert!(has_vector_preview, "Visual Shape Picker must render vector shape previews");
        w.chrome.shape_picker_open.set(MenuState::default());

        // 3. Home tab Quick Styles preview gallery renders Normal, H1-H3, Quote, Code
        w.chrome.ribbon.select_tab(0);
        w.chrome.quick_styles_open.set(MenuState::opened(None));
        let qs_tree = render_tree(&w, Semantic::LIGHT);
        let qs_texts: Vec<String> = qs_tree
            .iter()
            .filter_map(|(_, n)| match n {
                Node::Text { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect();
        for want in QUICK_STYLE_PRESETS {
            assert!(
                qs_texts.iter().any(|s| s == want),
                "Quick Styles popover missing {want}: {qs_texts:?}"
            );
        }
        w.chrome.quick_styles_open.set(MenuState::default());

        // 4. Zoom slider & status bar presets stay in sync
        run(&w, Cmd::Tool(ToolCmd::ZoomSet(150)));
        assert!((w.zoom.get() - 1.5).abs() < 1e-4);
        assert!((w.chrome.zoom_hud.zoom.get() - 1.5).abs() < 1e-4);
        let z_tree = render_tree(&w, Semantic::LIGHT);
        let z_texts: Vec<String> = z_tree
            .iter()
            .filter_map(|(_, n)| match n {
                Node::Text { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect();
        assert!(z_texts.iter().any(|s| s == "150%"), "ZoomStatusBar must display 150%");

        run(&w, Cmd::ZoomFitWidth);
        assert!(w.zoom.get() >= 0.25 && w.zoom.get() <= 4.0);
        assert!((w.chrome.zoom_hud.zoom.get() - w.zoom.get() as f64).abs() < 1e-4);

        run(&w, Cmd::ZoomFitPage);
        assert!(w.zoom.get() >= 0.25 && w.zoom.get() <= 4.0);
        assert!((w.chrome.zoom_hud.zoom.get() - w.zoom.get() as f64).abs() < 1e-4);

        // 5. Right Inspector tabs (Format | Styles | Outline) + Shape pickers when on shape
        run(&w, Cmd::ShapeInsert(0));
        run(&w, Cmd::InspectorTab(0));
        assert!(w.inspector_open());
        assert_eq!(w.pages_rect(1280.0, 720.0).w(), 1280.0 - INSPECTOR_WIDTH);
        let fmt_tree = render_tree(&w, Semantic::LIGHT);
        let fmt_texts: Vec<String> = fmt_tree
            .iter()
            .filter_map(|(_, n)| match n {
                Node::Text { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect();
        for want in ["Format", "Styles", "Outline", "TEXT", "PARAGRAPH", "SHAPE", "PAGE & MARGINS"] {
            assert!(
                fmt_texts.iter().any(|s| s == want),
                "Inspector Format tab missing {want}: {fmt_texts:?}"
            );
        }
        // Shape controls via inspector commands
        run(&w, Cmd::ShapeLineWeightPt(20)); // 2.0 pt = 40 twips
        run(&w, Cmd::ShapeLineDash(2)); // Dot
        run(&w, Cmd::ShapeArrowHead(true, 2)); // Triangle
        {
            let d = w.doc.borrow();
            let e = d.ed.borrow();
            let line = e.shape_at_caret().unwrap().2.line.unwrap();
            assert_eq!(line.width, 40);
            assert_eq!(line.dash, officina_text::model::Dash::Dot);
            assert_eq!(line.tail, officina_text::model::ArrowEnd::Triangle);
        }
    }

    #[test]
    fn chrome_mutables_propagate_dirty_flag_with_app_new_with_flag() {
        use std::sync::atomic::Ordering;
        let dirty = Arc::new(AtomicBool::new(false));
        let doc = Doc::from_text("live.owrite", b"Hello live dirty test.").unwrap();
        let w = Write::new(
            doc,
            Mutable::with_dirty(ScrollState::default(), dirty.clone()),
            Mutable::with_dirty(Ui::default(), dirty.clone()),
            Mutable::with_dirty(0u64, dirty.clone()),
            (1280.0, 720.0),
        );
        let mut app = pergola::app::App::new_with_flag(w.clone(), dirty.clone());
        app.tick();
        let clear = || dirty.store(false, Ordering::SeqCst);
        let is_dirty = || dirty.load(Ordering::SeqCst);

        clear();
        w.chrome.ribbon.select_tab(1);
        assert!(is_dirty(), "switching ribbon tab must mark dirty");

        clear();
        w.chrome.ribbon.toggle_collapsed();
        assert!(is_dirty(), "folding ribbon must mark dirty");
        w.chrome.ribbon.toggle_collapsed();

        clear();
        w.chrome.table_grid_open.set(MenuState::opened(None));
        assert!(is_dirty(), "opening Table GridSizePopover must mark dirty");
        w.chrome.table_grid_open.set(MenuState::default());

        clear();
        w.chrome.shape_picker_open.set(MenuState::opened(None));
        assert!(is_dirty(), "opening Shape picker popover must mark dirty");
        w.chrome.shape_picker_open.set(MenuState::default());

        clear();
        w.chrome.quick_styles_open.set(MenuState::opened(None));
        assert!(is_dirty(), "opening Quick Styles popover must mark dirty");
        w.chrome.quick_styles_open.set(MenuState::default());

        clear();
        w.chrome.zoom_hud.zoom.set(1.25);
        assert!(is_dirty(), "updating Zoom slider state must mark dirty");

        clear();
        w.chrome.inspector.set_open(true);
        assert!(is_dirty(), "opening Inspector must mark dirty");

        clear();
        let mut sc = w.chrome.inspector.scroll.get();
        sc.physics.set_position(40.0);
        w.chrome.inspector.scroll.set(sc);
        assert!(is_dirty(), "scrolling Inspector must mark dirty");

        clear();
        w.chrome.palette.open();
        assert!(is_dirty(), "opening Command Palette must mark dirty");

        clear();
        w.chrome.palette.query.set(pergola::text_edit::TextEdit::new("bold"));
        assert!(is_dirty(), "typing in Command Palette must mark dirty");
    }

    #[test]
    fn tier2_ribbon_controls_have_zero_horizontal_overlap_across_all_tabs() {
        let w = mk_write("Overlap check.", "layout.owrite");

        let check_tab = |w: &Write, tab_idx: usize, label: &str| {
            w.chrome.ribbon.select_tab(tab_idx);
            let (mut tree, mut inter) = (NodeTree::new(), Interactions::new());
            {
                let mut ctx = Ctx::new(&mut tree, &mut inter, Semantic::LIGHT);
                w.render_ribbon(&mut ctx, 1280.0);
            }
            // Collect outer Tier-2 controls (h == 28 px) & vertical group dividers (1×20 px).
            // Excludes Tier-2 backdrop (w > 1000), transparent focus halos (h > 28),
            // and nested child fills (h < 28, parent_of != None).
            let mut spans: Vec<(f32, f32)> = Vec::new();
            for (id, node) in tree.iter() {
                if tree.parent_of(id).is_some() {
                    continue;
                }
                let Node::Rect { rect, .. } = node else { continue };
                let is_control = (rect.h() - RIBBON_CONTROL_H).abs() < 0.5
                    && rect.y() >= 32.0
                    && rect.y() + rect.h() <= 72.0
                    && rect.w() < 1000.0;
                let is_divider = rect.w() <= 2.0
                    && (rect.h() - 20.0).abs() < 0.5
                    && rect.y() >= 32.0
                    && rect.y() + rect.h() <= 72.0;
                if is_control || is_divider {
                    assert!(
                        rect.x() >= 0.0 && rect.x() + rect.w() <= 1280.0 + 0.5,
                        "tab {label}: Tier-2 control overflows 1280 px: {rect:?}"
                    );
                    spans.push((rect.x(), rect.x() + rect.w()));
                }
            }
            assert!(!spans.is_empty(), "tab {label} must emit Tier-2 controls");
            spans.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
            // Deduplicate identical outer rects (e.g. border + hit box on same rect).
            spans.dedup_by(|a, b| (a.0 - b.0).abs() < 0.5 && (a.1 - b.1).abs() < 0.5);
            for pair in spans.windows(2) {
                let (a0, a1) = pair[0];
                let (b0, b1) = pair[1];
                assert!(
                    a1 <= b0 + 0.5,
                    "tab {label}: Tier-2 horizontal overlap between [{a0:.1}..{a1:.1}] and [{b0:.1}..{b1:.1}]"
                );
            }
        };

        for (i, name) in ["Format", "Insert", "Page", "Cite", "Review", "View"].iter().enumerate() {
            check_tab(&w, i, name);
        }

        // Contextual [Table] tab (index 6)
        run(&w, Cmd::InsertTable(2, 2));
        check_tab(&w, 6, "Table (contextual)");

        // Contextual [Shape] tab (index 6)
        let w2 = mk_write("Shape check.", "shape.owrite");
        run(&w2, Cmd::ShapeInsert(0));
        check_tab(&w2, 6, "Shape (contextual)");
    }

    #[test]
    fn inspector_tabs_have_clean_layout_without_flex_explosion() {
        let w = mk_write("Intro\nHeading A\nBody A\nHeading B\nBody B", "insp.owrite");
        {
            let d = w.doc.borrow();
            let mut e = d.ed.borrow_mut();
            let h1 = e.doc.styles.by_name("Heading 1").unwrap();
            for b in [1, 3] {
                e.set_caret(pergola_richtext::Pos::new(b, 0), false);
                e.set_paragraphs("Style", Some(h1), |_| {});
            }
            e.set_caret(pergola_richtext::Pos::new(0, 0), false);
        }
        run(&w, Cmd::ShapeInsert(0));

        let insp_x = 1280.0 - INSPECTOR_WIDTH;

        // Check all 3 Inspector tabs: Format (0), Styles (1), Outline (2)
        // Run full `render_tree` (including taffy flex layout!) so flex-explosion regressions are caught.
        for (tab_idx, tab_name) in [(0usize, "Format"), (1, "Styles"), (2, "Outline")] {
            run(&w, Cmd::InspectorTab(tab_idx));
            assert!(w.inspector_open());
            let tree = render_tree(&w, Semantic::LIGHT);

            // Every node rendered inside the Inspector column (x >= insp_x - 4, y in inspector body)
            // must stay horizontally within the 248 px column (allowing 3 px focus halo).
            for (_, node) in tree.iter() {
                if let Node::Rect { rect, .. } | Node::Text { rect, .. } = node {
                    if rect.w() <= 0.0 || rect.h() <= 0.0 {
                        continue;
                    }
                    if rect.y() >= 72.0 && rect.y() < 720.0 - STATUS_BAR_H && rect.x() >= insp_x - 4.0 {
                        assert!(
                            rect.x() + rect.w() <= 1280.0 + 4.0,
                            "Inspector tab {tab_name}: node rect overflows 1280 px right edge: {rect:?}"
                        );
                    }
                }
            }

            if tab_idx == 0 {
                // Format tab with Shape selected: "Fill" & "Line" share a row, "Start" & "End" share a row,
                // and total height stays compact (no halo/ring flex explosion).
                let find_text = |needle: &str| -> Rect {
                    tree.iter()
                        .find_map(|(_, n)| match n {
                            Node::Text { rect, content, .. } if content == needle && rect.x() >= insp_x => Some(*rect),
                            _ => None,
                        })
                        .unwrap_or_else(|| panic!("Format tab missing inspector label {needle:?}"))
                };
                let r_fill = find_text("Fill");
                let r_line = find_text("Line");
                assert!(
                    (r_fill.y() - r_line.y()).abs() < 2.0 && r_fill.x() + r_fill.w() < r_line.x(),
                    "Fill {r_fill:?} and Line {r_line:?} must sit side-by-side on one row"
                );
                let r_start = find_text("Start");
                let r_end = find_text("End");
                assert!(
                    (r_start.y() - r_end.y()).abs() < 2.0 && r_start.x() + r_start.w() < r_end.x(),
                    "Start {r_start:?} and End {r_end:?} must sit side-by-side on one row"
                );
            }

            if tab_idx == 2 {
                // Outline tab: "Up", "Down", "Promote", "Demote" must all share one horizontal row!
                let mut btn_ys = Vec::new();
                for (_, node) in tree.iter() {
                    if let Node::Text { rect, content, .. } = node {
                        if matches!(content.as_str(), "Up" | "Down" | "Promote" | "Demote") && rect.x() >= insp_x {
                            btn_ys.push((content.clone(), rect.x(), rect.y(), rect.w()));
                        }
                    }
                }
                assert_eq!(btn_ys.len(), 4, "Outline tab must show 4 action buttons: {btn_ys:?}");
                let y0 = btn_ys[0].2;
                for (lbl, x, y, width) in &btn_ys {
                    assert!(
                        (*y - y0).abs() < 1.5,
                        "Outline button {lbl} drifted vertically (flex explosion?): y={y:.1} vs y0={y0:.1}"
                    );
                    assert!(
                        *x >= insp_x && *x + *width <= 1280.0,
                        "Outline button {lbl} overflows inspector column: x={x:.1}, w={width:.1}"
                    );
                }
            }
        }
    }
}
