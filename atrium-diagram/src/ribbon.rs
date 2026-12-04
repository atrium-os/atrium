//! 5-Tab Compact `OfficinaRibbon` (`72 px` = `32 px` Tier 1 + `40 px` Tier 2,
//! foldable to `32 px` via `Ctrl+F1`, collapse chevron, or tab double-click)
//! for `atrium-diagram` (`docs/spec/officina-ui.md` §3.1, §6.1).
//!
//! Zero solid `accent_fill` buttons in default state; every active tool/toggle
//! uses soft `accent_bg()` + `accent_fg()`.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use officina_chrome::{
    officina_palette, officina_theme_presets, AlignAction, AlignDistributeGrid, AppMark, ArrowEnd,
    ArrowheadKind, ArrowheadPicker, DashPatternPicker, DashStyle, FillMode, FillStrokePopover,
    FillStrokeState, FontAction, FontCluster, FontClusterState, FontFormat, GridSizePopover,
    GridSizeState, OfficinaRibbon, QuickAccessAction, QuickAccessBar, RibbonControl, RibbonGroup,
    RibbonOverflowItem, RibbonState, RibbonTab, StrokeWeightPicker, ThemePaletteCard,
    RIBBON_CONTROL_H,
};
use officina_diagram::boolean::BoolOp;
use officina_diagram::routing::{LineRouteExt, RouteStyle};
use officina_diagram::themes::builtin_themes;
use pergola::geom::{Rect, Size};
use pergola::node::{Node, TextStyle};
use pergola::popup::Align as PopupAlign;
use pergola::reactive::Mutable;
use pergola::theme::{font, radius, space, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{
    phosphor, Button, MenuButton, MenuItem, MenuState, PanelButton, PickerCard, SegmentItem,
    Segmented, VisualPickerGrid, PANEL_PADDING,
};
use pergola::Color;

use crate::app::Cmd;
use crate::canvas::Tool;
use crate::inspector::{
    arrow_to_chrome, chrome_to_arrow, chrome_to_dash, dash_to_chrome, fill_to_chrome,
    model_color_to_pergola, pergola_to_srgb, InspectorAction,
};

/// Persistent reactive UI state for all Ribbon tabs, popovers, and visual galleries.
#[derive(Clone)]
pub struct DiagramRibbonState {
    pub ribbon: RibbonState,
    pub fill_popover: FillStrokeState,
    pub stroke_popover: FillStrokeState,
    pub stroke_style_open: Mutable<MenuState>,
    pub stroke_w_cursor: Mutable<usize>,
    pub dash_cursor: Mutable<usize>,
    pub arrow_open: Mutable<MenuState>,
    pub beg_arrow_cursor: Mutable<usize>,
    pub end_arrow_cursor: Mutable<usize>,
    pub font_cluster: FontClusterState,
    pub table_grid_open: Mutable<MenuState>,
    pub table_grid: GridSizeState,
    pub builders_open: Mutable<MenuState>,
    pub builders_cursor: Mutable<usize>,
    pub align_open: Mutable<MenuState>,
    pub bool_menu: Mutable<MenuState>,
    pub layout_open: Mutable<MenuState>,
    pub layout_cursor: Mutable<usize>,
    pub theme_gallery_open: Mutable<MenuState>,
    pub page_menu: Mutable<MenuState>,
    pub export_menu: Mutable<MenuState>,
}

impl DiagramRibbonState {
    pub fn with_dirty(dirty: Arc<AtomicBool>) -> Self {
        Self {
            ribbon: RibbonState::with_dirty(dirty.clone()),
            fill_popover: FillStrokeState::with_dirty(1.0, dirty.clone()),
            stroke_popover: FillStrokeState::with_dirty(1.0, dirty.clone()),
            stroke_style_open: Mutable::with_dirty(MenuState::default(), dirty.clone()),
            stroke_w_cursor: Mutable::with_dirty(1, dirty.clone()),
            dash_cursor: Mutable::with_dirty(0, dirty.clone()),
            arrow_open: Mutable::with_dirty(MenuState::default(), dirty.clone()),
            beg_arrow_cursor: Mutable::with_dirty(0, dirty.clone()),
            end_arrow_cursor: Mutable::with_dirty(0, dirty.clone()),
            font_cluster: FontClusterState::with_dirty(dirty.clone()),
            table_grid_open: Mutable::with_dirty(MenuState::default(), dirty.clone()),
            table_grid: GridSizeState::with_dirty(dirty.clone()),
            builders_open: Mutable::with_dirty(MenuState::default(), dirty.clone()),
            builders_cursor: Mutable::with_dirty(0, dirty.clone()),
            align_open: Mutable::with_dirty(MenuState::default(), dirty.clone()),
            bool_menu: Mutable::with_dirty(MenuState::default(), dirty.clone()),
            layout_open: Mutable::with_dirty(MenuState::default(), dirty.clone()),
            layout_cursor: Mutable::with_dirty(0, dirty.clone()),
            theme_gallery_open: Mutable::with_dirty(MenuState::default(), dirty.clone()),
            page_menu: Mutable::with_dirty(MenuState::default(), dirty.clone()),
            export_menu: Mutable::with_dirty(MenuState::default(), dirty),
        }
    }
}

/// Snapshot of document & canvas state needed to render the Ribbon.
pub struct RibbonSnapshot {
    pub doc_title: String,
    pub doc_dirty: bool,
    pub can_undo: bool,
    pub can_redo: bool,
    pub undo_label: Option<String>,
    pub active_tool: Tool,
    pub format_painter_armed: bool,
    pub dock_open: bool,
    pub inspector_open: bool,
    pub show_grid: bool,
    pub snap_to_grid: bool,
    pub rulers_open: bool,
    pub minimap_open: bool,
    pub find_open: bool,
    pub comments_open: bool,
    pub validation_open: bool,
    pub validation_count: usize,
    pub diff_open: bool,
    pub history_open: bool,
    pub shortcuts_open: bool,
    pub templates_open: bool,
    pub active_theme_name: String,
    pub page_jump_code: u8,
    pub page_is_landscape: bool,
    pub sel_count: usize,
    pub has_table_selected: bool,
    pub is_connector_selected: bool,
    pub fill_mode: FillMode,
    pub fill_color: Option<Color>,
    pub stroke_color: Option<Color>,
    pub stroke_width_pt: f32,
    pub dash_style: DashStyle,
    pub begin_arrow: ArrowheadKind,
    pub end_arrow: ArrowheadKind,
    pub opacity: f32,
    pub font_format: FontFormat,
    pub conn_route_idx: usize,
    pub conn_waypoints: usize,
}

impl RibbonSnapshot {
    pub fn from_shape(
        sh: Option<&officina_diagram::model::Shape>,
        base: RibbonSnapshot,
    ) -> Self {
        let Some(sh) = sh else { return base };
        let (fill_mode, fill_color) = fill_to_chrome(sh.style.fill.as_ref());
        let st = sh.style.stroke.as_ref();
        let stroke_color = st.and_then(|s| s.color).map(model_color_to_pergola);
        let stroke_width_pt = st.map_or(0.75, |s| s.width_pt) as f32;
        let dash_style = st.map_or(DashStyle::Solid, |s| dash_to_chrome(&s.dash));
        let begin_arrow = arrow_to_chrome(st.map_or(0, |s| s.begin_arrow));
        let end_arrow = arrow_to_chrome(st.map_or(0, |s| s.end_arrow));
        let opacity = sh.style.opacity.unwrap_or(1.0).clamp(0.05, 1.0);

        let cs = sh.text.char_styles.first();
        let font_format = FontFormat {
            family: cs
                .map(|c| c.font.clone())
                .filter(|f| !f.is_empty())
                .unwrap_or_else(|| "IBM Plex Sans".into()),
            size: cs
                .map(|c| c.size_pt)
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(11.0),
            bold: cs.is_some_and(|c| c.bold),
            italic: cs.is_some_and(|c| c.italic),
            underline: cs.is_some_and(|c| c.underline),
            strikethrough: false,
            text_color: cs.map(|c| model_color_to_pergola(c.color)),
            highlight_color: None,
        };

        let cur_line = sh.line_1d.unwrap_or_default();
        let is_curved = cur_line.route_ext == LineRouteExt::Curved as u8;
        let is_straight = !is_curved
            && matches!(
                RouteStyle::from_u8(cur_line.route_style),
                RouteStyle::Straight | RouteStyle::CenterToCenter
            );
        let conn_route_idx = if is_curved {
            2
        } else if is_straight {
            1
        } else {
            0
        };
        let conn_waypoints = officina_diagram::routing::manual_waypoints(sh).len();

        RibbonSnapshot {
            is_connector_selected: sh.is_1d,
            fill_mode,
            fill_color,
            stroke_color,
            stroke_width_pt,
            dash_style,
            begin_arrow,
            end_arrow,
            opacity,
            font_format,
            conn_route_idx,
            conn_waypoints,
            ..base
        }
    }
}

/// Actions emitted from the Ribbon back into `DiagramApp`.
#[derive(Debug, Clone)]
pub enum RibbonDispatch {
    Cmd(Cmd),
    Inspector(InspectorAction),
    InsertTableSized { rows: usize, cols: usize },
    SetPageSize { width_in: f64, height_in: f64 },
}

fn tool_seg_index(tool: Tool) -> usize {
    match tool {
        Tool::Select | Tool::Pan | Tool::QuickShape(_) => 0,
        Tool::Connector { .. } => 1,
        Tool::Pen => 2,
        Tool::Text => 3,
        Tool::Dimension => 4,
        Tool::VertexEdit => 5,
    }
}

fn line_jump_seg(code: u8) -> usize {
    match code {
        0 => 2,
        2 => 1,
        _ => 0,
    }
}

fn seg_to_line_jump(idx: usize) -> u8 {
    match idx {
        0 => 1,
        1 => 2,
        _ => 0,
    }
}

/// Renders the complete 5-tab `OfficinaRibbon` at `(0, 0)` across `win_w`.
pub fn render_ribbon(
    ctx: &mut Ctx,
    win_w: f32,
    state: &DiagramRibbonState,
    snap: &RibbonSnapshot,
    emit: impl Fn(RibbonDispatch) + Clone + Send + Sync + 'static,
) {
    // Sync FillStrokePopover opacity slider with selected shape.
    let op_f64 = snap.opacity as f64;
    if (state.fill_popover.opacity.get() - op_f64).abs() > 0.01 {
        state.fill_popover.opacity.set(op_f64);
    }

    // ── Tier 1 Quick Access (Open, Save w/ dirty dot, Save As, Undo, Redo, Stencils) ──
    let e_open = emit.clone();
    let e_save = emit.clone();
    let e_save_as = emit.clone();
    let e_undo = emit.clone();
    let e_redo = emit.clone();
    let e_dock = emit.clone();
    let qa = QuickAccessBar::new()
        .open(move || e_open(RibbonDispatch::Cmd(Cmd::Open)))
        .save(snap.doc_dirty, move || e_save(RibbonDispatch::Cmd(Cmd::Save)))
        .save_as(move || e_save_as(RibbonDispatch::Cmd(Cmd::SaveAs)))
        .undo(snap.can_undo, snap.undo_label.as_deref(), move || {
            e_undo(RibbonDispatch::Cmd(Cmd::Undo))
        })
        .redo(snap.can_redo, move || e_redo(RibbonDispatch::Cmd(Cmd::Redo)))
        .action(
            QuickAccessAction::new(
                "Stencils",
                phosphor::SHAPES,
                "Toggle Stencil Dock",
                move || e_dock(RibbonDispatch::Cmd(Cmd::ToggleDock)),
            )
            .active(snap.dock_open),
        );

    // ── Tab 0: Home ─────────────────────────────────────────────────────────
    let home_tab = build_home_tab(state, snap, &emit);
    // ── Tab 1: Insert ───────────────────────────────────────────────────────
    let insert_tab = build_insert_tab(state, snap, &emit);
    // ── Tab 2: Arrange ──────────────────────────────────────────────────────
    let arrange_tab = build_arrange_tab(state, snap, &emit);
    // ── Tab 3: Design ───────────────────────────────────────────────────────
    let design_tab = build_design_tab(state, snap, &emit);
    // ── Tab 4: Review ───────────────────────────────────────────────────────
    let review_tab = build_review_tab(state, snap, &emit);

    let mut tabs = vec![home_tab, insert_tab, arrange_tab, design_tab, review_tab];

    // Optional single Contextual Tab (`Table` or `Connector`).
    if snap.has_table_selected {
        tabs.push(build_table_contextual_tab(&emit));
    } else if snap.is_connector_selected {
        tabs.push(build_connector_contextual_tab(snap, &emit));
    }

    // Keep active_tab in bounds if a contextual tab disappears.
    if state.ribbon.active_tab.get() >= tabs.len() {
        state.ribbon.active_tab.set(0);
    }

    let e_pal = emit.clone();
    let e_insp = emit;
    OfficinaRibbon::new(state.ribbon.clone(), win_w, tabs)
        .app_mark(AppMark {
            icon: phosphor::FLOW_ARROW,
            label: "Officina Diagram",
        })
        .quick_access(qa)
        .title(snap.doc_title.clone(), snap.doc_dirty)
        .on_command_palette(move || e_pal(RibbonDispatch::Cmd(Cmd::TogglePalette)))
        .inspector_toggle(snap.inspector_open, move || {
            e_insp(RibbonDispatch::Cmd(Cmd::ToggleInspector))
        })
        .render(ctx);
}

fn build_home_tab(
    state: &DiagramRibbonState,
    snap: &RibbonSnapshot,
    emit: &(impl Fn(RibbonDispatch) + Clone + Send + Sync + 'static),
) -> RibbonTab {
    // Group 1: Tool Segmented (Select / Connector / Pen / Text / Dimension / Vertex)
    let cur_tool_idx = tool_seg_index(snap.active_tool);
    let e_tool = emit.clone();
    let e_ov_sel = emit.clone();
    let e_ov_con = emit.clone();
    let e_ov_pen = emit.clone();
    let e_ov_txt = emit.clone();
    let e_ov_dim = emit.clone();
    let e_ov_vrt = emit.clone();
    let tools_group = RibbonGroup::custom("tools", 172.0, move |ctx, r| {
        let cb = e_tool.clone();
        Segmented::items(
            Mutable::new(cur_tool_idx),
            vec![
                SegmentItem::icon(phosphor::CURSOR).tooltip("Select Tool  V"),
                SegmentItem::icon(phosphor::FLOW_ARROW).tooltip("Connector Tool  C"),
                SegmentItem::icon(phosphor::PEN_NIB).tooltip("Pen / Freehand  P"),
                SegmentItem::icon(phosphor::TEXT_T).tooltip("Text Tool  T"),
                SegmentItem::icon(phosphor::RULER).tooltip("Dimension Line  D"),
                SegmentItem::icon(phosphor::POLYGON).tooltip("Vertex Edit  V"),
            ],
        )
        .at(r.x(), r.y())
        .width(r.w())
        .height(r.h())
        .icon_size(16.0)
        .on_change(move |idx| {
            let c = match idx {
                1 => Cmd::ToolConnectorOrtho,
                2 => Cmd::ToolPen,
                3 => Cmd::ToolText,
                4 => Cmd::ToolDimension,
                5 => Cmd::ToggleVertexEdit,
                _ => Cmd::ToolSelect,
            };
            cb(RibbonDispatch::Cmd(c));
        })
        .render(ctx);
    })
    .priority(10)
    .overflow_items(vec![
        RibbonOverflowItem::new("Select Tool", move || e_ov_sel(RibbonDispatch::Cmd(Cmd::ToolSelect))).shortcut("V"),
        RibbonOverflowItem::new("Connector Tool", move || e_ov_con(RibbonDispatch::Cmd(Cmd::ToolConnectorOrtho))).shortcut("C"),
        RibbonOverflowItem::new("Pen Tool", move || e_ov_pen(RibbonDispatch::Cmd(Cmd::ToolPen))).shortcut("P"),
        RibbonOverflowItem::new("Text Tool", move || e_ov_txt(RibbonDispatch::Cmd(Cmd::ToolText))).shortcut("T"),
        RibbonOverflowItem::new("Dimension Tool", move || e_ov_dim(RibbonDispatch::Cmd(Cmd::ToolDimension))).shortcut("D"),
        RibbonOverflowItem::new("Vertex Edit", move || e_ov_vrt(RibbonDispatch::Cmd(Cmd::ToggleVertexEdit))),
    ]);

    // Group 2: Format Painter
    let e_fp = emit.clone();
    let painter_group = RibbonGroup::controls(
        "painter",
        vec![RibbonControl::icon(
            "Format Painter",
            phosphor::PAINT_ROLLER,
            "Format Painter  Ctrl+Shift+C / V",
            move || e_fp(RibbonDispatch::Cmd(Cmd::FormatPainter)),
        )
        .active(snap.format_painter_armed)],
    )
    .priority(9);

    // Group 3: Quick FillStrokePopover + Stroke Color + StrokeWeight/Dash + Arrowheads
    let fill_st = state.fill_popover.clone();
    let stroke_st = state.stroke_popover.clone();
    let stroke_style_open = state.stroke_style_open.clone();
    let stroke_w_cur = state.stroke_w_cursor.clone();
    let dash_cur = state.dash_cursor.clone();
    let arrow_open = state.arrow_open.clone();
    let beg_cur = state.beg_arrow_cursor.clone();
    let end_cur = state.end_arrow_cursor.clone();
    let fill_mode = snap.fill_mode;
    let fill_col = snap.fill_color;
    let stroke_col = snap.stroke_color;
    let sw_pt = snap.stroke_width_pt;
    let dash = snap.dash_style;
    let beg_arr = snap.begin_arrow;
    let end_arr = snap.end_arrow;
    let has_sel = snap.sel_count > 0;
    let e_st = emit.clone();
    let style_group = RibbonGroup::custom("style", 136.0, move |ctx, r| {
        let gap = space::XXS;
        let mut x = r.x();

        // Fill Popover (30×28 icon)
        let cb_fc = e_st.clone();
        let cb_fo = e_st.clone();
        let cb_fm = e_st.clone();
        FillStrokePopover::new("Fill", fill_col, fill_st.clone(), move |c| {
            cb_fc(RibbonDispatch::Inspector(InspectorAction::SetFill(
                c.map(pergola_to_srgb),
            )));
        })
        .icon(phosphor::PAINT_BUCKET, 16.0)
        .at(x, r.y())
        .width(30.0)
        .height(r.h())
        .mode(fill_mode)
        .enabled(has_sel)
        .tooltip("Fill Color & Opacity")
        .on_opacity(move |v| cb_fo(RibbonDispatch::Inspector(InspectorAction::SetOpacity(v))))
        .on_mode(move |m| cb_fm(RibbonDispatch::Inspector(InspectorAction::SetFillMode(m))))
        .render(ctx);
        x += 30.0 + gap;

        // Stroke Color Popover (30×28 icon)
        let cb_sc = e_st.clone();
        FillStrokePopover::new("Stroke", stroke_col, stroke_st.clone(), move |c| {
            if let Some(col) = c {
                cb_sc(RibbonDispatch::Inspector(InspectorAction::SetStrokeColor(
                    pergola_to_srgb(col),
                )));
            }
        })
        .icon(phosphor::PENCIL_SIMPLE, 16.0)
        .at(x, r.y())
        .width(30.0)
        .height(r.h())
        .show_modes(false)
        .enabled(has_sel)
        .tooltip("Stroke Color")
        .render(ctx);
        x += 30.0 + gap;

        // Stroke Weight & Dash Popover (30×28 icon)
        let wp_probe = StrokeWeightPicker::new(sw_pt, stroke_w_cur.clone(), |_| {}).width(180.0);
        let dp_probe = DashPatternPicker::new(dash, dash_cur.clone(), |_| {}).width(180.0);
        let wp_h = wp_probe.natural_size().h;
        let dp_h = dp_probe.natural_size().h;
        let panel_sz = Size::new(
            180.0 + 2.0 * PANEL_PADDING,
            wp_h + space::XS + dp_h + 2.0 * PANEL_PADDING,
        );
        let cb_sw = e_st.clone();
        let sw_c = stroke_w_cur.clone();
        let ds_c = dash_cur.clone();
        PanelButton::new("Stroke Style", stroke_style_open.clone(), panel_sz, move |ctx, inner| {
            let cb_w = cb_sw.clone();
            StrokeWeightPicker::new(sw_pt, sw_c.clone(), move |w| {
                cb_w(RibbonDispatch::Inspector(InspectorAction::SetStrokeWidth(
                    w as f64,
                )));
            })
            .at(inner.x(), inner.y())
            .width(180.0)
            .render(ctx);

            let cb_d = cb_sw.clone();
            DashPatternPicker::new(dash, ds_c.clone(), move |d| {
                cb_d(RibbonDispatch::Inspector(InspectorAction::SetDash(
                    chrome_to_dash(d),
                )));
            })
            .at(inner.x(), inner.y() + wp_h + space::XS)
            .width(180.0)
            .render(ctx);
        })
        .icon(phosphor::LINE_SEGMENT, 16.0, None)
        .at(x, r.y())
        .width(30.0)
        .height(r.h())
        .align(PopupAlign::Start)
        .enabled(has_sel)
        .tooltip("Stroke Weight & Dash Pattern")
        .render(ctx);
        x += 30.0 + gap;

        // Arrowheads Popover (30×28 icon)
        let ap_probe = ArrowheadPicker::new(ArrowEnd::End, end_arr, end_cur.clone(), |_| {})
            .cols(2)
            .card_size(Size::new(72.0, 24.0));
        let ap_sz = ap_probe.natural_size();
        let arrow_panel_sz = Size::new(
            ap_sz.w * 2.0 + space::SM + 2.0 * PANEL_PADDING,
            18.0 + ap_sz.h + 2.0 * PANEL_PADDING,
        );
        let cb_arr = e_st.clone();
        let bc = beg_cur.clone();
        let ec = end_cur.clone();
        PanelButton::new("Arrowheads", arrow_open.clone(), arrow_panel_sz, move |ctx, inner| {
            let t = ctx.theme;
            let hdr_st = TextStyle {
                family: font::SANS.into(),
                size: type_size::XS,
                weight: Weight::Semibold,
                color: t.text_secondary(),
            };
            ctx.add(Node::Text {
                rect: Rect::new(inner.x(), inner.y(), ap_sz.w, 14.0),
                content: "START ARROW".into(),
                style: hdr_st.clone(),
            });
            let cb_b = cb_arr.clone();
            ArrowheadPicker::new(ArrowEnd::Start, beg_arr, bc.clone(), move |k| {
                cb_b(RibbonDispatch::Inspector(InspectorAction::SetBeginArrow(
                    chrome_to_arrow(k),
                )));
            })
            .at(inner.x(), inner.y() + 18.0)
            .cols(2)
            .card_size(Size::new(72.0, 24.0))
            .render(ctx);

            let rx = inner.x() + ap_sz.w + space::SM;
            ctx.add(Node::Text {
                rect: Rect::new(rx, inner.y(), ap_sz.w, 14.0),
                content: "END ARROW".into(),
                style: hdr_st,
            });
            let cb_e = cb_arr.clone();
            ArrowheadPicker::new(ArrowEnd::End, end_arr, ec.clone(), move |k| {
                cb_e(RibbonDispatch::Inspector(InspectorAction::SetEndArrow(
                    chrome_to_arrow(k),
                )));
            })
            .at(rx, inner.y() + 18.0)
            .cols(2)
            .card_size(Size::new(72.0, 24.0))
            .render(ctx);
        })
        .icon(phosphor::ARROWS_HORIZONTAL, 16.0, None)
        .at(x, r.y())
        .width(30.0)
        .height(r.h())
        .align(PopupAlign::Start)
        .enabled(has_sel)
        .tooltip("Connector Arrowheads")
        .render(ctx);
    })
    .priority(8);

    // Group 4: Quick FontCluster (Size Stepper + B I U + Text Color)
    let font_fmt = snap.font_format.clone();
    let font_st = state.font_cluster.clone();
    let fc_w = FontCluster::new(font_fmt.clone(), font_st.clone(), |_| {})
        .height(RIBBON_CONTROL_H)
        .show_family(false)
        .show_strikethrough(false)
        .show_highlight(false)
        .natural_width();
    let e_font = emit.clone();
    let e_ov_b = emit.clone();
    let e_ov_i = emit.clone();
    let e_ov_u = emit.clone();
    let font_group = RibbonGroup::custom("font", fc_w, move |ctx, r| {
        let cb = e_font.clone();
        FontCluster::new(font_fmt.clone(), font_st.clone(), move |act| match act {
            FontAction::ToggleBold(_) => cb(RibbonDispatch::Cmd(Cmd::RichTextBold)),
            FontAction::ToggleItalic(_) => cb(RibbonDispatch::Cmd(Cmd::RichTextItalic)),
            FontAction::ToggleUnderline(_) => cb(RibbonDispatch::Cmd(Cmd::RichTextUnderline)),
            FontAction::SetSize(sz) => {
                cb(RibbonDispatch::Inspector(InspectorAction::RichTextSetFontSize(sz)))
            }
            FontAction::ApplyTextColor(Some(c)) => cb(RibbonDispatch::Inspector(
                InspectorAction::RichTextSetColor(pergola_to_srgb(c)),
            )),
            _ => {}
        })
        .at(r.x(), r.y())
        .height(r.h())
        .show_family(false)
        .show_strikethrough(false)
        .show_highlight(false)
        .palette(officina_palette())
        .enabled(has_sel)
        .render(ctx);
    })
    .priority(7)
    .overflow_items(vec![
        RibbonOverflowItem::new("Bold", move || e_ov_b(RibbonDispatch::Cmd(Cmd::RichTextBold))).shortcut("Ctrl+B"),
        RibbonOverflowItem::new("Italic", move || e_ov_i(RibbonDispatch::Cmd(Cmd::RichTextItalic))).shortcut("Ctrl+I"),
        RibbonOverflowItem::new("Underline", move || e_ov_u(RibbonDispatch::Cmd(Cmd::RichTextUnderline))).shortcut("Ctrl+U"),
    ]);

    // Group 5: Quick Insert (Rectangle, Text, Group)
    let e_rect = emit.clone();
    let e_grp = emit.clone();
    let quick_group = RibbonGroup::controls(
        "quick",
        vec![
            RibbonControl::icon("Rectangle", phosphor::RECTANGLE, "Insert Rectangle", move || {
                e_rect(RibbonDispatch::Cmd(Cmd::InsertRect))
            }),
            RibbonControl::icon("Group", phosphor::SELECTION_PLUS, "Group Selected  Ctrl+G", move || {
                e_grp(RibbonDispatch::Cmd(Cmd::Group))
            })
            .enabled(snap.sel_count >= 2),
        ],
    )
    .priority(5);

    RibbonTab::new(
        "Draw",
        vec![tools_group, painter_group, style_group, font_group, quick_group],
    )
}

fn build_insert_tab(
    state: &DiagramRibbonState,
    snap: &RibbonSnapshot,
    emit: &(impl Fn(RibbonDispatch) + Clone + Send + Sync + 'static),
) -> RibbonTab {
    // Group 1: Quick shapes + Table GridSizePopover
    let e_r = emit.clone();
    let e_rr = emit.clone();
    let e_dm = emit.clone();
    let e_el = emit.clone();
    let e_tx = emit.clone();
    let shapes_group = RibbonGroup::controls(
        "quick_shapes",
        vec![
            RibbonControl::icon("Rectangle", phosphor::RECTANGLE, "Insert Rectangle", move || {
                e_r(RibbonDispatch::Cmd(Cmd::InsertRect))
            }),
            RibbonControl::icon("Rounded Rect", phosphor::SQUARES_FOUR, "Insert Rounded Rectangle", move || {
                e_rr(RibbonDispatch::Cmd(Cmd::InsertRoundRect))
            }),
            RibbonControl::icon("Diamond", phosphor::DIAMOND, "Insert Diamond", move || {
                e_dm(RibbonDispatch::Cmd(Cmd::InsertDiamond))
            }),
            RibbonControl::icon("Ellipse", phosphor::CIRCLE, "Insert Ellipse", move || {
                e_el(RibbonDispatch::Cmd(Cmd::InsertEllipse))
            }),
            RibbonControl::icon("Text Box", phosphor::TEXTBOX, "Text Tool  T", move || {
                e_tx(RibbonDispatch::Cmd(Cmd::ToolText))
            }),
        ],
    )
    .priority(10);

    // Table R×C visual hover GridSizePopover
    let tbl_open = state.table_grid_open.clone();
    let tbl_state = state.table_grid.clone();
    let e_tbl = emit.clone();
    let e_tbl_ov = emit.clone();
    let table_group = RibbonGroup::custom("table", 30.0, move |ctx, r| {
        let cb = e_tbl.clone();
        GridSizePopover::new("Table", tbl_open.clone(), tbl_state.clone(), move |cols, rows| {
            cb(RibbonDispatch::InsertTableSized { rows, cols });
        })
        .dimensions(8, 6)
        .icon(phosphor::TABLE, 16.0)
        .at(r.x(), r.y())
        .align(PopupAlign::Start)
        .tooltip("Insert Table (R × C)")
        .render(ctx);
    })
    .priority(9)
    .overflow_item(RibbonOverflowItem::new("Insert Table (3×3)", move || {
        e_tbl_ov(RibbonDispatch::Cmd(Cmd::InsertTable))
    }));

    // Group 2: Smart Builders visual gallery PanelButton (sized to exact `natural_width()`)
    let builders_w = PanelButton::new(
        "Builders",
        state.builders_open.clone(),
        Size::new(64.0, 64.0),
        |_, _| {},
    )
    .lead(phosphor::SPARKLE)
    .height(RIBBON_CONTROL_H)
    .natural_width();
    let b_open = state.builders_open.clone();
    let b_cur = state.builders_cursor.clone();
    let e_bld = emit.clone();
    let e_ov_sw = emit.clone();
    let e_ov_mm = emit.clone();
    let e_ov_tl = emit.clone();
    let builders_group = RibbonGroup::custom("builders", builders_w, move |ctx, r| {
        let cards = vec![
            PickerCard::new().caption("Swimlane H").tooltip("Insert Horizontal Swimlane"),
            PickerCard::new().caption("Swimlane V").tooltip("Insert Vertical Swimlane"),
            PickerCard::new().caption("Org Node").tooltip("Add Org Chart Subordinate"),
            PickerCard::new().caption("Mind Map").tooltip("Insert Radial Mind Map"),
            PickerCard::new().caption("Timeline").tooltip("Insert Project Timeline"),
            PickerCard::new().caption("Legend").tooltip("Insert Legend Card"),
            PickerCard::new().caption("BOM Table").tooltip("Insert BOM Summary Table"),
            PickerCard::new().caption("+ Lane").tooltip("Add Swimlane to Pool"),
        ];
        let grid_sz = VisualPickerGrid::new(cards.clone(), 2, Size::new(88.0, 40.0), |_, _, _| {})
            .gap(space::XS)
            .grid_size();
        let panel_sz = Size::new(
            grid_sz.w + 2.0 * PANEL_PADDING,
            grid_sz.h + 2.0 * PANEL_PADDING,
        );
        let open_mut = b_open.clone();
        let cur_mut = b_cur.clone();
        let cb = e_bld.clone();
        PanelButton::new("Builders", b_open.clone(), panel_sz, move |ctx, inner| {
            let o = open_mut.clone();
            let cb_s = cb.clone();
            VisualPickerGrid::new(cards.clone(), 2, Size::new(88.0, 40.0), draw_builder_glyph)
                .at(inner.x(), inner.y())
                .gap(space::XS)
                .cursor(cur_mut.clone())
                .on_select(move |idx| {
                    o.set(MenuState::default());
                    let cmd = match idx {
                        0 => Cmd::InsertSwimlaneHorizontal,
                        1 => Cmd::InsertSwimlaneVertical,
                        2 => Cmd::AddOrgSubordinate,
                        3 => Cmd::InsertMindMap,
                        4 => Cmd::InsertTimeline,
                        5 => Cmd::InsertLegend,
                        6 => Cmd::InsertBomTable,
                        _ => Cmd::AddSwimlane,
                    };
                    cb_s(RibbonDispatch::Cmd(cmd));
                })
                .render(ctx);
        })
        .lead(phosphor::SPARKLE)
        .at(r.x(), r.y())
        .width(r.w())
        .height(r.h())
        .align(PopupAlign::Start)
        .tooltip("Smart Builders Gallery (Swimlanes, Org Chart, Mind Map, Timeline, Architecture)")
        .render(ctx);
    })
    .priority(9)
    .overflow_items(vec![
        RibbonOverflowItem::new("Insert Swimlane (H)", move || e_ov_sw(RibbonDispatch::Cmd(Cmd::InsertSwimlaneHorizontal))),
        RibbonOverflowItem::new("Insert Mind Map", move || e_ov_mm(RibbonDispatch::Cmd(Cmd::InsertMindMap))),
        RibbonOverflowItem::new("Insert Timeline", move || e_ov_tl(RibbonDispatch::Cmd(Cmd::InsertTimeline))),
    ]);

    // Group 3: Templates + Hyperlink + Comment + Guides
    let e_tmpl = emit.clone();
    let e_lnk = emit.clone();
    let e_cmt = emit.clone();
    let e_hg = emit.clone();
    let e_vg = emit.clone();
    let e_cg = emit.clone();
    let extras_group = RibbonGroup::controls(
        "insert_extras",
        vec![
            RibbonControl::icon_label(
                "Templates",
                phosphor::BOOK_OPEN,
                "New from Template Gallery…",
                move || e_tmpl(RibbonDispatch::Cmd(Cmd::ToggleTemplates)),
            )
            .active(snap.templates_open),
            RibbonControl::icon("Hyperlink", phosphor::LINK, "Set Hyperlink on Selected Shape", move || {
                e_lnk(RibbonDispatch::Inspector(InspectorAction::BeginEditHyperlink))
            })
            .enabled(snap.sel_count > 0),
            RibbonControl::icon("Comment", phosphor::CHAT_TEXT, "Add Review Comment", move || {
                e_cmt(RibbonDispatch::Cmd(Cmd::AddComment))
            }),
            RibbonControl::icon("H Guide", phosphor::ROWS, "Add Horizontal Guide", move || {
                e_hg(RibbonDispatch::Cmd(Cmd::AddHorizontalGuide))
            }),
            RibbonControl::icon("V Guide", phosphor::COLUMNS, "Add Vertical Guide", move || {
                e_vg(RibbonDispatch::Cmd(Cmd::AddVerticalGuide))
            }),
            RibbonControl::icon("Clear Guides", phosphor::ERASER, "Clear Page Guides", move || {
                e_cg(RibbonDispatch::Cmd(Cmd::ClearGuides))
            }),
        ],
    )
    .priority(7);

    RibbonTab::new(
        "Insert",
        vec![shapes_group, table_group, builders_group, extras_group],
    )
}

fn draw_builder_glyph(ctx: &mut Ctx, r: Rect, idx: usize) {
    let t = ctx.theme;
    let accent = t.accent_mark();
    let fg = t.text_secondary();
    let x = r.x() + 6.0;
    let y = r.y() + 4.0;
    let w = (r.w() - 12.0).max(16.0);
    let h = (r.h() - 8.0).max(12.0);
    match idx {
        0 => {
            // Swimlane H: 2 horizontal bands
            ctx.add(Node::Rect { rect: Rect::new(x, y, w, h * 0.45), fill: t.bg_surface(), radius: 2.0 });
            ctx.add(Node::Rect { rect: Rect::new(x, y, 8.0, h * 0.45), fill: accent, radius: 2.0 });
            ctx.add(Node::Rect { rect: Rect::new(x, y + h * 0.55, w, h * 0.45), fill: t.bg_surface(), radius: 2.0 });
            ctx.add(Node::Rect { rect: Rect::new(x, y + h * 0.55, 8.0, h * 0.45), fill: fg, radius: 2.0 });
        }
        1 => {
            // Swimlane V: 2 vertical lanes
            ctx.add(Node::Rect { rect: Rect::new(x, y, w * 0.46, h), fill: t.bg_surface(), radius: 2.0 });
            ctx.add(Node::Rect { rect: Rect::new(x, y, w * 0.46, 6.0), fill: accent, radius: 2.0 });
            ctx.add(Node::Rect { rect: Rect::new(x + w * 0.54, y, w * 0.46, h), fill: t.bg_surface(), radius: 2.0 });
            ctx.add(Node::Rect { rect: Rect::new(x + w * 0.54, y, w * 0.46, 6.0), fill: fg, radius: 2.0 });
        }
        2 => {
            // Org tree
            let nw = w * 0.32;
            ctx.add(Node::Rect { rect: Rect::new(x + (w - nw) * 0.5, y, nw, h * 0.34), fill: accent, radius: 2.0 });
            ctx.add(Node::Rect { rect: Rect::new(x + 2.0, y + h * 0.64, nw, h * 0.34), fill: fg, radius: 2.0 });
            ctx.add(Node::Rect { rect: Rect::new(x + w - nw - 2.0, y + h * 0.64, nw, h * 0.34), fill: fg, radius: 2.0 });
            ctx.add(Node::Path { p0: (x + w * 0.5, y + h * 0.34), p1: (x + w * 0.5, y + h * 0.52), width: 1.2, color: fg });
            ctx.add(Node::Path { p0: (x + 2.0 + nw * 0.5, y + h * 0.52), p1: (x + w - 2.0 - nw * 0.5, y + h * 0.52), width: 1.2, color: fg });
        }
        3 => {
            // Mind map radial
            let cx = x + w * 0.5;
            let cy = y + h * 0.5;
            ctx.add(Node::Path { p0: (cx, cy), p1: (x + 8.0, y + 6.0), width: 1.2, color: fg });
            ctx.add(Node::Path { p0: (cx, cy), p1: (x + w - 8.0, y + 6.0), width: 1.2, color: fg });
            ctx.add(Node::Path { p0: (cx, cy), p1: (x + 8.0, y + h - 6.0), width: 1.2, color: fg });
            ctx.add(Node::Path { p0: (cx, cy), p1: (x + w - 8.0, y + h - 6.0), width: 1.2, color: fg });
            ctx.add(Node::Rect { rect: Rect::new(cx - 10.0, cy - 5.0, 20.0, 10.0), fill: accent, radius: radius::PILL });
        }
        4 => {
            // Timeline bar + 3 milestones
            let cy = y + h * 0.5;
            ctx.add(Node::Rect { rect: Rect::new(x, cy - 1.5, w, 3.0), fill: accent, radius: 1.5 });
            for frac in [0.15_f32, 0.5, 0.85] {
                let mx = x + w * frac;
                ctx.add(Node::Rect { rect: Rect::new(mx - 3.5, cy - 3.5, 7.0, 7.0), fill: fg, radius: radius::PILL });
            }
        }
        5 => {
            // Legend card
            for row in 0..3 {
                let ry = y + row as f32 * (h / 3.0);
                ctx.add(Node::Rect { rect: Rect::new(x + 2.0, ry + 1.0, 6.0, 6.0), fill: if row == 0 { accent } else { fg }, radius: 1.5 });
                ctx.add(Node::Rect { rect: Rect::new(x + 12.0, ry + 2.5, w - 16.0, 3.0), fill: t.border_strong(), radius: 1.5 });
            }
        }
        6 => {
            // BOM Table
            ctx.add(Node::Rect { rect: Rect::new(x, y, w, h * 0.3), fill: accent, radius: 2.0 });
            ctx.add(Node::Rect { rect: Rect::new(x, y + h * 0.36, w, h * 0.28), fill: t.bg_surface(), radius: 1.0 });
            ctx.add(Node::Rect { rect: Rect::new(x, y + h * 0.70, w, h * 0.28), fill: t.bg_surface(), radius: 1.0 });
        }
        _ => {
            // + Lane
            ctx.add(Node::Rect { rect: Rect::new(x, y, w, h * 0.45), fill: t.bg_surface(), radius: 2.0 });
            ctx.add(Node::Rect { rect: Rect::new(x, y + h * 0.55, w, h * 0.45), fill: t.accent_bg(), radius: 2.0 });
        }
    }
}

fn build_arrange_tab(
    state: &DiagramRibbonState,
    snap: &RibbonSnapshot,
    emit: &(impl Fn(RibbonDispatch) + Clone + Send + Sync + 'static),
) -> RibbonTab {
    let has_multi = snap.sel_count >= 2;
    let has_sel = snap.sel_count > 0;

    // Group 1: AlignDistributeGrid PanelButton + Match W/H/Size (sized to exact `natural_width()`)
    let align_w = PanelButton::new(
        "Align",
        state.align_open.clone(),
        Size::new(64.0, 64.0),
        |_, _| {},
    )
    .lead(phosphor::ALIGN_LEFT)
    .height(RIBBON_CONTROL_H)
    .natural_width();
    let al_open = state.align_open.clone();
    let e_al = emit.clone();
    let e_ov_al = emit.clone();
    let align_group = RibbonGroup::custom("align", align_w, move |ctx, r| {
        let g_probe = AlignDistributeGrid::new(|_| {}).cell_size(28.0).natural_size();
        let panel_sz = Size::new(
            g_probe.w.max(156.0) + 2.0 * PANEL_PADDING,
            g_probe.h + space::XS + 26.0 + 2.0 * PANEL_PADDING,
        );
        let open_mut = al_open.clone();
        let cb = e_al.clone();
        PanelButton::new("Align", al_open.clone(), panel_sz, move |ctx, inner| {
            let o1 = open_mut.clone();
            let cb_g = cb.clone();
            AlignDistributeGrid::new(move |act| {
                o1.set(MenuState::default());
                let cmd = match act {
                    AlignAction::Left => Cmd::AlignLeft,
                    AlignAction::CenterH => Cmd::AlignCenter,
                    AlignAction::Right => Cmd::AlignRight,
                    AlignAction::Top => Cmd::AlignTop,
                    AlignAction::MiddleV => Cmd::AlignMiddle,
                    AlignAction::Bottom => Cmd::AlignBottom,
                    AlignAction::DistributeH => Cmd::DistributeH,
                    AlignAction::DistributeV => Cmd::DistributeV,
                };
                cb_g(RibbonDispatch::Cmd(cmd));
            })
            .at(inner.x(), inner.y())
            .cell_size(28.0)
            .enabled(has_multi)
            .render(ctx);

            let my = inner.y() + g_probe.h + space::XS;
            let mw = ((inner.w() - 8.0) / 3.0).floor().max(44.0);
            for (i, &(lbl, cmd)) in [
                ("Match W", Cmd::MatchWidth),
                ("Match H", Cmd::MatchHeight),
                ("Match Sz", Cmd::MatchSize),
            ]
            .iter()
            .enumerate()
            {
                let o2 = open_mut.clone();
                let cb_m = cb.clone();
                Button::secondary(lbl)
                    .compact()
                    .enabled(has_multi)
                    .at(inner.x() + i as f32 * (mw + 4.0), my)
                    .width(mw)
                    .on_click(move || {
                        o2.set(MenuState::default());
                        cb_m(RibbonDispatch::Cmd(cmd));
                    })
                    .render(ctx);
            }
        })
        .lead(phosphor::ALIGN_LEFT)
        .at(r.x(), r.y())
        .width(r.w())
        .height(r.h())
        .align(PopupAlign::Start)
        .tooltip("Align, Distribute & Match Size")
        .render(ctx);
    })
    .priority(10)
    .overflow_item(RibbonOverflowItem::new("Align Left", move || {
        e_ov_al(RibbonDispatch::Cmd(Cmd::AlignLeft))
    }));

    // Group 2: Group / Ungroup + Z-Order
    let e_grp = emit.clone();
    let e_ugrp = emit.clone();
    let e_fr = emit.clone();
    let e_fw = emit.clone();
    let e_bw = emit.clone();
    let e_bk = emit.clone();
    let order_group = RibbonGroup::controls(
        "order",
        vec![
            RibbonControl::icon("Group", phosphor::SELECTION_PLUS, "Group  Ctrl+G", move || {
                e_grp(RibbonDispatch::Cmd(Cmd::Group))
            })
            .enabled(has_multi),
            RibbonControl::icon("Ungroup", phosphor::SELECTION_SLASH, "Ungroup  Ctrl+Shift+G", move || {
                e_ugrp(RibbonDispatch::Cmd(Cmd::Ungroup))
            })
            .enabled(has_sel),
            RibbonControl::icon("Bring to Front", phosphor::SELECTION_FOREGROUND, "Bring to Front", move || {
                e_fr(RibbonDispatch::Cmd(Cmd::BringToFront))
            })
            .enabled(has_sel),
            RibbonControl::icon("Bring Forward", phosphor::ARROW_UP, "Bring Forward", move || {
                e_fw(RibbonDispatch::Cmd(Cmd::BringForward))
            })
            .enabled(has_sel),
            RibbonControl::icon("Send Backward", phosphor::ARROW_DOWN, "Send Backward", move || {
                e_bw(RibbonDispatch::Cmd(Cmd::SendBackward))
            })
            .enabled(has_sel),
            RibbonControl::icon("Send to Back", phosphor::SELECTION_BACKGROUND, "Send to Back", move || {
                e_bk(RibbonDispatch::Cmd(Cmd::SendToBack))
            })
            .enabled(has_sel),
        ],
    )
    .priority(8);

    // Group 3: Flip H/V + Boolean Ops MenuButton (sized to exact `natural_width()`)
    let bool_w = MenuButton::new("Boolean", state.bool_menu.clone(), Vec::new(), |_| {})
        .lead(phosphor::UNITE)
        .height(RIBBON_CONTROL_H)
        .natural_width();
    let bool_menu = state.bool_menu.clone();
    let e_fl = emit.clone();
    let transform_group = RibbonGroup::custom("transform", 64.0 + bool_w, move |ctx, r| {
        let mut x = r.x();
        let cb_fh = e_fl.clone();
        Button::ghost("Flip H")
            .icon(phosphor::FLIP_HORIZONTAL)
            .icon_size(16.0)
            .enabled(has_sel)
            .tooltip("Flip Horizontal")
            .at(x, r.y())
            .width(28.0)
            .height(r.h())
            .on_click(move || cb_fh(RibbonDispatch::Inspector(InspectorAction::FlipX)))
            .render(ctx);
        x += 32.0;
        let cb_fv = e_fl.clone();
        Button::ghost("Flip V")
            .icon(phosphor::FLIP_VERTICAL)
            .icon_size(16.0)
            .enabled(has_sel)
            .tooltip("Flip Vertical")
            .at(x, r.y())
            .width(28.0)
            .height(r.h())
            .on_click(move || cb_fv(RibbonDispatch::Inspector(InspectorAction::FlipY)))
            .render(ctx);
        x += 32.0;

        let cb_b = e_fl.clone();
        MenuButton::new(
            "Boolean",
            bool_menu.clone(),
            vec![
                MenuItem::new("Union"),
                MenuItem::new("Subtract"),
                MenuItem::new("Intersect"),
                MenuItem::new("Exclude"),
                MenuItem::new("Fragment"),
            ],
            move |idx| {
                let op = match idx {
                    0 => BoolOp::Union,
                    1 => BoolOp::Subtract,
                    2 => BoolOp::Intersect,
                    3 => BoolOp::Exclude,
                    _ => BoolOp::Fragment,
                };
                cb_b(RibbonDispatch::Inspector(InspectorAction::Boolean(op)));
            },
        )
        .lead(phosphor::UNITE)
        .at(x, r.y())
        .width(bool_w)
        .height(r.h())
        .enabled(has_multi)
        .tooltip("2D Boolean Geometry Operations")
        .render(ctx);
    })
    .priority(7);

    // Group 4: Auto Layout visual gallery PanelButton + Fit Page (sized to exact `natural_width()`)
    let layout_btn_w = PanelButton::new(
        "Layout",
        state.layout_open.clone(),
        Size::new(64.0, 64.0),
        |_, _| {},
    )
    .lead(phosphor::GRAPH)
    .height(RIBBON_CONTROL_H)
    .natural_width();
    let lo_open = state.layout_open.clone();
    let lo_cur = state.layout_cursor.clone();
    let e_lo = emit.clone();
    let e_fit = emit.clone();
    let layout_group = RibbonGroup::custom("auto_layout", layout_btn_w + 4.0 + 28.0, move |ctx, r| {
        let cards = vec![
            PickerCard::new().caption("Top-Down").tooltip("Hierarchical Top-Down Layout"),
            PickerCard::new().caption("Left-Right").tooltip("Hierarchical Left-Right Layout"),
            PickerCard::new().caption("Bottom-Up").tooltip("Hierarchical Bottom-Up Layout"),
            PickerCard::new().caption("Right-Left").tooltip("Hierarchical Right-Left Layout"),
            PickerCard::new().caption("Org Tree").tooltip("Org Chart Tree Layout"),
            PickerCard::new().caption("Force Net").tooltip("Force-Directed Network Layout"),
        ];
        let gsz = VisualPickerGrid::new(cards.clone(), 3, Size::new(72.0, 42.0), |_, _, _| {})
            .gap(space::XS)
            .grid_size();
        let panel_sz = Size::new(
            gsz.w + 2.0 * PANEL_PADDING,
            gsz.h + 2.0 * PANEL_PADDING,
        );
        let open_mut = lo_open.clone();
        let cur_mut = lo_cur.clone();
        let cb = e_lo.clone();
        PanelButton::new("Layout", lo_open.clone(), panel_sz, move |ctx, inner| {
            let o = open_mut.clone();
            let cb_s = cb.clone();
            VisualPickerGrid::new(cards.clone(), 3, Size::new(72.0, 42.0), draw_layout_glyph)
                .at(inner.x(), inner.y())
                .gap(space::XS)
                .cursor(cur_mut.clone())
                .on_select(move |idx| {
                    o.set(MenuState::default());
                    let cmd = match idx {
                        0 => Cmd::LayoutTopDown,
                        1 => Cmd::LayoutLeftRight,
                        2 => Cmd::LayoutBottomUp,
                        3 => Cmd::LayoutRightLeft,
                        4 => Cmd::LayoutOrgTree,
                        _ => Cmd::LayoutNetwork,
                    };
                    cb_s(RibbonDispatch::Cmd(cmd));
                })
                .render(ctx);
        })
        .lead(phosphor::GRAPH)
        .at(r.x(), r.y())
        .width(layout_btn_w)
        .height(r.h())
        .align(PopupAlign::Start)
        .tooltip("Auto Layout Gallery")
        .render(ctx);

        let cb_fit = e_fit.clone();
        Button::ghost("Fit Page")
            .icon(phosphor::CORNERS_OUT)
            .icon_size(16.0)
            .tooltip("Fit Page to Content")
            .at(r.x() + layout_btn_w + 4.0, r.y())
            .width(28.0)
            .height(r.h())
            .on_click(move || cb_fit(RibbonDispatch::Cmd(Cmd::FitPageToContent)))
            .render(ctx);
    })
    .priority(9);

    RibbonTab::new(
        "Arrange",
        vec![align_group, order_group, transform_group, layout_group],
    )
}

fn draw_layout_glyph(ctx: &mut Ctx, r: Rect, idx: usize) {
    let t = ctx.theme;
    let accent = t.accent_mark();
    let fg = t.text_secondary();
    let x = r.x() + 8.0;
    let y = r.y() + 6.0;
    let w = (r.w() - 16.0).max(16.0);
    let h = (r.h() - 12.0).max(12.0);
    match idx {
        0 => {
            // Top-Down
            ctx.add(Node::Rect { rect: Rect::new(x + w * 0.32, y, w * 0.36, 7.0), fill: accent, radius: 2.0 });
            ctx.add(Node::Rect { rect: Rect::new(x, y + h - 7.0, w * 0.4, 7.0), fill: fg, radius: 2.0 });
            ctx.add(Node::Rect { rect: Rect::new(x + w * 0.6, y + h - 7.0, w * 0.4, 7.0), fill: fg, radius: 2.0 });
            ctx.add(Node::Path { p0: (x + w * 0.5, y + 7.0), p1: (x + w * 0.2, y + h - 7.0), width: 1.2, color: fg });
            ctx.add(Node::Path { p0: (x + w * 0.5, y + 7.0), p1: (x + w * 0.8, y + h - 7.0), width: 1.2, color: fg });
        }
        1 => {
            // Left-Right
            ctx.add(Node::Rect { rect: Rect::new(x, y + h * 0.3, 10.0, h * 0.4), fill: accent, radius: 2.0 });
            ctx.add(Node::Rect { rect: Rect::new(x + w - 12.0, y, 12.0, h * 0.36), fill: fg, radius: 2.0 });
            ctx.add(Node::Rect { rect: Rect::new(x + w - 12.0, y + h * 0.64, 12.0, h * 0.36), fill: fg, radius: 2.0 });
            ctx.add(Node::Path { p0: (x + 10.0, y + h * 0.5), p1: (x + w - 12.0, y + h * 0.18), width: 1.2, color: fg });
            ctx.add(Node::Path { p0: (x + 10.0, y + h * 0.5), p1: (x + w - 12.0, y + h * 0.82), width: 1.2, color: fg });
        }
        2 => {
            // Bottom-Up
            ctx.add(Node::Rect { rect: Rect::new(x + w * 0.32, y + h - 7.0, w * 0.36, 7.0), fill: accent, radius: 2.0 });
            ctx.add(Node::Rect { rect: Rect::new(x, y, w * 0.4, 7.0), fill: fg, radius: 2.0 });
            ctx.add(Node::Rect { rect: Rect::new(x + w * 0.6, y, w * 0.4, 7.0), fill: fg, radius: 2.0 });
            ctx.add(Node::Path { p0: (x + w * 0.5, y + h - 7.0), p1: (x + w * 0.2, y + 7.0), width: 1.2, color: fg });
            ctx.add(Node::Path { p0: (x + w * 0.5, y + h - 7.0), p1: (x + w * 0.8, y + 7.0), width: 1.2, color: fg });
        }
        3 => {
            // Right-Left
            ctx.add(Node::Rect { rect: Rect::new(x + w - 10.0, y + h * 0.3, 10.0, h * 0.4), fill: accent, radius: 2.0 });
            ctx.add(Node::Rect { rect: Rect::new(x, y, 12.0, h * 0.36), fill: fg, radius: 2.0 });
            ctx.add(Node::Rect { rect: Rect::new(x, y + h * 0.64, 12.0, h * 0.36), fill: fg, radius: 2.0 });
            ctx.add(Node::Path { p0: (x + w - 10.0, y + h * 0.5), p1: (x + 12.0, y + h * 0.18), width: 1.2, color: fg });
            ctx.add(Node::Path { p0: (x + w - 10.0, y + h * 0.5), p1: (x + 12.0, y + h * 0.82), width: 1.2, color: fg });
        }
        4 => {
            // Org Tree (orthogonal elbow)
            ctx.add(Node::Rect { rect: Rect::new(x + w * 0.32, y, w * 0.36, 6.0), fill: accent, radius: 2.0 });
            ctx.add(Node::Path { p0: (x + w * 0.5, y + 6.0), p1: (x + w * 0.5, y + h * 0.5), width: 1.2, color: fg });
            ctx.add(Node::Path { p0: (x + 6.0, y + h * 0.5), p1: (x + w - 6.0, y + h * 0.5), width: 1.2, color: fg });
            for fx in [0.12_f32, 0.5, 0.88] {
                ctx.add(Node::Rect { rect: Rect::new(x + w * fx - 5.0, y + h - 6.0, 10.0, 6.0), fill: fg, radius: 2.0 });
            }
        }
        _ => {
            // Force network
            let pts = [
                (x + w * 0.5, y + h * 0.5),
                (x + 6.0, y + 4.0),
                (x + w - 6.0, y + 5.0),
                (x + 8.0, y + h - 4.0),
                (x + w - 8.0, y + h - 4.0),
            ];
            for &(px, py) in &pts[1..] {
                ctx.add(Node::Path { p0: pts[0], p1: (px, py), width: 1.1, color: fg });
                ctx.add(Node::Rect { rect: Rect::new(px - 3.5, py - 3.5, 7.0, 7.0), fill: fg, radius: radius::PILL });
            }
            ctx.add(Node::Rect { rect: Rect::new(pts[0].0 - 4.5, pts[0].1 - 4.5, 9.0, 9.0), fill: accent, radius: radius::PILL });
        }
    }
}

fn build_design_tab(
    state: &DiagramRibbonState,
    snap: &RibbonSnapshot,
    emit: &(impl Fn(RibbonDispatch) + Clone + Send + Sync + 'static),
) -> RibbonTab {
    // Group 1: 4 inline 28 px ThemePaletteCard chips + `▾` full 6-theme gallery
    let specs = officina_theme_presets();
    let presets = builtin_themes();
    let inline_widths: Vec<f32> = specs
        .iter()
        .take(4)
        .map(|s| ThemePaletteCard::chip(s.clone()).natural_width())
        .collect();
    let chips_total_w: f32 = inline_widths.iter().sum::<f32>()
        + space::XXS * 4.0
        + 26.0; // trailing `▾` gallery trigger
    let active_theme = snap.active_theme_name.clone();
    let tg_open = state.theme_gallery_open.clone();
    let e_th = emit.clone();
    let themes_group = RibbonGroup::custom("themes", chips_total_w, move |ctx, r| {
        let mut x = r.x();
        for i in 0..4 {
            let Some(spec) = specs.get(i).cloned() else { continue };
            let Some(preset) = presets.get(i) else { continue };
            let w = inline_widths[i];
            let pid = preset.id;
            let is_sel = active_theme.eq_ignore_ascii_case(preset.name);
            let cb = e_th.clone();
            ThemePaletteCard::chip(spec)
                .at(x, r.y())
                .width(w)
                .selected(is_sel)
                .tooltip(preset.name)
                .on_click(move || cb(RibbonDispatch::Inspector(InspectorAction::ApplyTheme(pid))))
                .render(ctx);
            x += w + space::XXS;
        }

        // Trailing `▾` 6-theme gallery popover
        let card_w = 112.0;
        let card_h = 64.0;
        let gap = space::XS;
        let panel_sz = Size::new(
            card_w * 3.0 + gap * 2.0 + 2.0 * PANEL_PADDING,
            card_h * 2.0 + gap + 2.0 * PANEL_PADDING,
        );
        let specs_all = specs.clone();
        let active_all = active_theme.clone();
        let open_mut = tg_open.clone();
        let cb_all = e_th.clone();
        PanelButton::new("All Themes", tg_open.clone(), panel_sz, move |ctx, inner| {
            let presets_in = builtin_themes();
            for (idx, (preset, spec)) in presets_in.iter().zip(specs_all.iter()).enumerate() {
                let col = (idx % 3) as f32;
                let row = (idx / 3) as f32;
                let pid = preset.id;
                let is_sel = active_all.eq_ignore_ascii_case(preset.name);
                let o = open_mut.clone();
                let cb_c = cb_all.clone();
                ThemePaletteCard::card(spec.clone())
                    .at(inner.x() + col * (card_w + gap), inner.y() + row * (card_h + gap))
                    .width(card_w)
                    .height(card_h)
                    .selected(is_sel)
                    .tooltip(preset.name)
                    .on_click(move || {
                        o.set(MenuState::default());
                        cb_c(RibbonDispatch::Inspector(InspectorAction::ApplyTheme(pid)));
                    })
                    .render(ctx);
            }
        })
        .icon(phosphor::CARET_DOWN, 14.0, None)
        .at(x, r.y())
        .width(26.0)
        .height(r.h())
        .align(PopupAlign::End)
        .tooltip("All 6 Diagram Themes")
        .render(ctx);
    })
    .priority(10);

    // Group 2: Page Setup Menu (sized to exact `natural_width()`)
    let page_w = MenuButton::new("Page", state.page_menu.clone(), Vec::new(), |_| {})
        .lead(phosphor::FILE)
        .height(RIBBON_CONTROL_H)
        .natural_width();
    let page_menu = state.page_menu.clone();
    let is_land = snap.page_is_landscape;
    let e_pg = emit.clone();
    let page_group = RibbonGroup::custom("page_setup", page_w, move |ctx, r| {
        let cb = e_pg.clone();
        MenuButton::new(
            "Page",
            page_menu.clone(),
            vec![
                MenuItem::new("Landscape (11 × 8.5 in)").radio(is_land),
                MenuItem::new("Portrait (8.5 × 11 in)").radio(!is_land),
                MenuItem::new("A4 Landscape (11.69 × 8.27 in)"),
                MenuItem::new("A4 Portrait (8.27 × 11.69 in)"),
                MenuItem::new("Fit Page to Content").separated(),
            ],
            move |idx| match idx {
                0 => cb(RibbonDispatch::SetPageSize { width_in: 11.0, height_in: 8.5 }),
                1 => cb(RibbonDispatch::SetPageSize { width_in: 8.5, height_in: 11.0 }),
                2 => cb(RibbonDispatch::SetPageSize { width_in: 11.69, height_in: 8.27 }),
                3 => cb(RibbonDispatch::SetPageSize { width_in: 8.27, height_in: 11.69 }),
                _ => cb(RibbonDispatch::Cmd(Cmd::FitPageToContent)),
            },
        )
        .lead(phosphor::FILE)
        .at(r.x(), r.y())
        .width(r.w())
        .height(r.h())
        .tooltip("Page Orientation & Size")
        .render(ctx);
    })
    .priority(8);

    // Group 3: Grid / Snap / Rulers / Minimap toggles (soft accent_bg/accent_fg, NEVER accent_fill!)
    let e_gr = emit.clone();
    let e_sn = emit.clone();
    let e_rl = emit.clone();
    let e_mm = emit.clone();
    let view_group = RibbonGroup::controls(
        "view_toggles",
        vec![
            RibbonControl::icon("Grid", phosphor::GRID_NINE, "Toggle Snap Grid", move || {
                e_gr(RibbonDispatch::Cmd(Cmd::ToggleGrid))
            })
            .active(snap.show_grid),
            RibbonControl::icon("Snap", phosphor::MAGNET, "Toggle Snap to Grid", move || {
                e_sn(RibbonDispatch::Cmd(Cmd::ToggleSnap))
            })
            .active(snap.snap_to_grid),
            RibbonControl::icon("Rulers", phosphor::RULER, "Toggle Rulers", move || {
                e_rl(RibbonDispatch::Cmd(Cmd::ToggleRulers))
            })
            .active(snap.rulers_open),
            RibbonControl::icon("Minimap", phosphor::MAP_TRIFOLD, "Toggle Mini-map  M", move || {
                e_mm(RibbonDispatch::Cmd(Cmd::ToggleMinimap))
            })
            .active(snap.minimap_open),
        ],
    )
    .priority(9);

    // Group 4: Line Jumps & Connector Routing Segmented
    let cur_jmp = line_jump_seg(snap.page_jump_code);
    let cur_rt = match snap.active_tool {
        Tool::Connector { style: RouteStyle::Straight, .. } => 1,
        Tool::Connector { ext: LineRouteExt::Curved, .. } => 2,
        _ => snap.conn_route_idx,
    };
    let e_rt = emit.clone();
    let routing_group = RibbonGroup::custom("routing", 274.0, move |ctx, r| {
        let cb_j = e_rt.clone();
        Segmented::items(
            Mutable::new(cur_jmp),
            vec![
                SegmentItem::label("Arc").tooltip("Arc Line Jumps"),
                SegmentItem::label("Gap").tooltip("Gap Line Jumps"),
                SegmentItem::label("None").tooltip("No Line Jumps"),
            ],
        )
        .at(r.x(), r.y())
        .width(120.0)
        .height(r.h())
        .on_change(move |idx| {
            cb_j(RibbonDispatch::Inspector(InspectorAction::SetLineJump(Some(
                seg_to_line_jump(idx),
            ))));
        })
        .render(ctx);

        let cb_r = e_rt.clone();
        Segmented::items(
            Mutable::new(cur_rt),
            vec![
                SegmentItem::label("Ortho").tooltip("Orthogonal Connector"),
                SegmentItem::label("Straight").tooltip("Straight Connector"),
                SegmentItem::label("Curved").tooltip("Curved Connector"),
            ],
        )
        .at(r.x() + 126.0, r.y())
        .width(148.0)
        .height(r.h())
        .on_change(move |idx| match idx {
            1 => cb_r(RibbonDispatch::Cmd(Cmd::ToolConnectorStraight)),
            2 => cb_r(RibbonDispatch::Cmd(Cmd::ToolConnectorCurved)),
            _ => cb_r(RibbonDispatch::Cmd(Cmd::ToolConnectorOrtho)),
        })
        .render(ctx);
    })
    .priority(6);

    RibbonTab::new(
        "Canvas",
        vec![themes_group, page_group, view_group, routing_group],
    )
}

fn build_review_tab(
    state: &DiagramRibbonState,
    snap: &RibbonSnapshot,
    emit: &(impl Fn(RibbonDispatch) + Clone + Send + Sync + 'static),
) -> RibbonTab {
    let e_find = emit.clone();
    let e_cmts = emit.clone();
    let e_add_cmt = emit.clone();
    let e_chk = emit.clone();
    let e_diff = emit.clone();
    let e_hist = emit.clone();
    let e_keys = emit.clone();

    let chk_label = if snap.validation_count > 0 {
        format!("Check ({})", snap.validation_count)
    } else {
        "Check".to_string()
    };

    let review_group = RibbonGroup::controls(
        "review_tools",
        vec![
            RibbonControl::icon_label(
                "Find",
                phosphor::MAGNIFYING_GLASS,
                "Find & Replace  Ctrl+F",
                move || e_find(RibbonDispatch::Cmd(Cmd::ToggleFind)),
            )
            .active(snap.find_open),
            RibbonControl::icon_label(
                "Comments",
                phosphor::CHAT_TEXT,
                "Toggle Comments Review Panel",
                move || e_cmts(RibbonDispatch::Cmd(Cmd::ToggleComments)),
            )
            .active(snap.comments_open),
            RibbonControl::icon(
                "Add Comment",
                phosphor::NOTE_PENCIL,
                "Add Review Comment",
                move || e_add_cmt(RibbonDispatch::Cmd(Cmd::AddComment)),
            ),
            RibbonControl::icon_label(
                chk_label,
                phosphor::SEAL_CHECK,
                "Check Diagram Validation",
                move || e_chk(RibbonDispatch::Cmd(Cmd::CheckDiagram)),
            )
            .active(snap.validation_open),
            RibbonControl::icon_label(
                "Diff",
                phosphor::GIT_DIFF,
                "Compare with Baseline (Diff)",
                move || e_diff(RibbonDispatch::Cmd(Cmd::CompareWithBaseline)),
            )
            .active(snap.diff_open),
            RibbonControl::icon(
                "History",
                phosphor::CLOCK_COUNTER_CLOCKWISE,
                "Show Undo History",
                move || e_hist(RibbonDispatch::Cmd(Cmd::ToggleHistory)),
            )
            .active(snap.history_open),
            RibbonControl::icon(
                "Shortcuts",
                phosphor::QUESTION,
                "Keyboard Shortcuts  ?",
                move || e_keys(RibbonDispatch::Cmd(Cmd::ToggleShortcuts)),
            )
            .active(snap.shortcuts_open),
        ],
    )
    .priority(10);

    // Present (F5) + Export MenuButton (sized to exact `natural_width()`)
    let present_w = Button::secondary("Present")
        .lead(phosphor::PLAY)
        .icon_size(14.0)
        .height(RIBBON_CONTROL_H)
        .natural_width();
    let export_w = MenuButton::new("Export", state.export_menu.clone(), Vec::new(), |_| {})
        .lead(phosphor::EXPORT)
        .height(RIBBON_CONTROL_H)
        .natural_width();
    let e_pres = emit.clone();
    let exp_menu = state.export_menu.clone();
    let e_exp = emit.clone();
    let share_group = RibbonGroup::custom("present_export", present_w + 4.0 + export_w, move |ctx, r| {
        let cb_p = e_pres.clone();
        Button::secondary("Present")
            .lead(phosphor::PLAY)
            .icon_size(14.0)
            .tooltip("Presentation Mode  F5")
            .at(r.x(), r.y())
            .width(present_w)
            .height(r.h())
            .on_click(move || cb_p(RibbonDispatch::Cmd(Cmd::TogglePresentation)))
            .render(ctx);

        let cb_e = e_exp.clone();
        MenuButton::new(
            "Export",
            exp_menu.clone(),
            vec![
                MenuItem::new("Export SVG…"),
                MenuItem::new("Export PNG…"),
                MenuItem::new("Export PNG (150 DPI)…"),
                MenuItem::new("Export PDF…"),
                MenuItem::new("Print…").shortcut("Ctrl+P").separated(),
                MenuItem::new("Export ODG (.odg)…").separated(),
                MenuItem::new("Export draw.io (.drawio)…"),
                MenuItem::new("Export Excalidraw (.excalidraw)…"),
                MenuItem::new("Export Mermaid (.mmd)…"),
                MenuItem::new("Export Graphviz DOT (.dot)…"),
                MenuItem::new("Export PlantUML (.puml)…"),
                MenuItem::new("Export D2 (.d2)…"),
            ],
            move |idx| {
                let c = match idx {
                    0 => Cmd::ExportSvg,
                    1 => Cmd::ExportPng,
                    2 => Cmd::ExportPngHighDpi,
                    3 => Cmd::ExportPdf,
                    4 => Cmd::Print,
                    5 => Cmd::ExportOdg,
                    6 => Cmd::ExportDrawio,
                    7 => Cmd::ExportExcalidraw,
                    8 => Cmd::ExportMermaid,
                    9 => Cmd::ExportDot,
                    10 => Cmd::ExportPlantUml,
                    _ => Cmd::ExportD2,
                };
                cb_e(RibbonDispatch::Cmd(c));
            },
        )
        .lead(phosphor::EXPORT)
        .at(r.x() + present_w + 4.0, r.y())
        .width(export_w)
        .height(r.h())
        .max_height(300.0)
        .tooltip("Export SVG, PNG, PDF, Print & Interop Formats")
        .render(ctx);
    })
    .priority(9);

    RibbonTab::new("Review", vec![review_group, share_group])
}

fn build_table_contextual_tab(
    emit: &(impl Fn(RibbonDispatch) + Clone + Send + Sync + 'static),
) -> RibbonTab {
    let e_r = emit.clone();
    let e_c = emit.clone();
    RibbonTab::contextual(
        "Table",
        vec![RibbonGroup::controls(
            "table_ctx",
            vec![
                RibbonControl::icon_label("+ Row", phosphor::ROWS, "Add Table Row", move || {
                    e_r(RibbonDispatch::Cmd(Cmd::AddTableRow))
                }),
                RibbonControl::icon_label("+ Col", phosphor::COLUMNS, "Add Table Column", move || {
                    e_c(RibbonDispatch::Cmd(Cmd::AddTableCol))
                }),
            ],
        )
        .priority(10)],
    )
}

fn build_connector_contextual_tab(
    snap: &RibbonSnapshot,
    emit: &(impl Fn(RibbonDispatch) + Clone + Send + Sync + 'static),
) -> RibbonTab {
    let cur_rt = snap.conn_route_idx;
    let wp = snap.conn_waypoints;
    let e_rt = emit.clone();
    let e_clr = emit.clone();
    RibbonTab::contextual(
        "Connector",
        vec![
            RibbonGroup::custom("conn_route", 152.0, move |ctx, r| {
                let cb = e_rt.clone();
                Segmented::items(
                    Mutable::new(cur_rt),
                    vec![
                        SegmentItem::label("Ortho"),
                        SegmentItem::label("Straight"),
                        SegmentItem::label("Curved"),
                    ],
                )
                .at(r.x(), r.y())
                .width(r.w())
                .height(r.h())
                .on_change(move |idx| {
                    let (st, ext) = match idx {
                        1 => (RouteStyle::Straight, LineRouteExt::Straight),
                        2 => (RouteStyle::RightAngle, LineRouteExt::Curved),
                        _ => (RouteStyle::RightAngle, LineRouteExt::Straight),
                    };
                    cb(RibbonDispatch::Inspector(InspectorAction::SetRouteStyle(st, ext)));
                })
                .render(ctx);
            })
            .priority(10),
            RibbonGroup::controls(
                "conn_wp",
                vec![RibbonControl::icon_label(
                    format!("Clear WPs ({wp})"),
                    phosphor::ERASER,
                    "Clear Manual Connector Waypoints",
                    move || {
                        e_clr(RibbonDispatch::Inspector(
                            InspectorAction::ClearManualWaypoints,
                        ))
                    },
                )
                .enabled(wp > 0)],
            )
            .priority(9),
        ],
    )
}
