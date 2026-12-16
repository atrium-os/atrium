//! `OfficinaRibbon` — exact 72 px Compact 2-Tier Ribbon
//! (`docs/spec/officina-ui.md` §3.1, §5.1).
//!
//! - **Tier 1 (`32 px`, `bg_surface`):** Delegates far-left architectural
//!   [`AppMark`], truncated document title, [`QuickAccessBar`], centered
//!   Architectural Stone [`CapsuleTabs`], right `Search…` Command Palette
//!   trigger, Inspector toggle, and optional single [`PrimaryCta`] directly to
//!   [`atrium_chrome::header`], adding the Ribbon fold/unfold chevron (`Ctrl+F1`)
//!   and double-click fold behavior.
//! - **Tier 2 (`40 px`, `bg_elevated`, `0 px` when collapsed):** Grouped
//!   clusters separated by `Divider::vertical`, with priority-based overflow
//!   into a trailing `DOTS_THREE` `MenuButton` ("More") when the window width
//!   shrinks below the total group width.

use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub use atrium_chrome::header::{
    AppMark, CapsuleTab, CapsuleTabs, PrimaryCta, QuickAccessAction, QuickAccessBar, QuickAction,
};
use atrium_chrome::header::{
    render_palette_trigger, truncate_to_width, APP_MARK_SIZE, CAPSULE_MIN_GAP, HEADER_BTN_GAP,
    HEADER_BTN_SIZE, SEARCH_PILL_W,
};
use officina_core::history::History;
use pergola::event::{Event, Key, KeyEventKind};
use pergola::geom::Rect;
use pergola::node::{Node, TextStyle};
use pergola::popup::Align as PopupAlign;
use pergola::reactive::Mutable;
use pergola::theme::{font, space, stroke, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{
    phosphor, toolbar, Button, Divider, MenuButton, MenuItem, MenuState, TabItem,
};
use pergola::Color;

/// Tier 1 height: Quick Access, Tabs, right utility slot (`32 px`).
pub const RIBBON_TIER1_H: f32 = 32.0;
/// Tier 2 height: Single-line icon-first action strip (`40 px`).
pub const RIBBON_TIER2_H: f32 = 40.0;
/// Expanded 2-tier Ribbon height (`72 px`).
pub const RIBBON_EXPANDED_H: f32 = RIBBON_TIER1_H + RIBBON_TIER2_H;
/// Collapsed Ribbon height (`32 px`, Tier 1 only).
pub const RIBBON_COLLAPSED_H: f32 = RIBBON_TIER1_H;
/// Standard height of controls centered inside Tier 2 (`28 px`, `y + 6`).
pub const RIBBON_CONTROL_H: f32 = 28.0;

const GROUP_DIVIDER_TOTAL: f32 = 17.0; // 8 px + 1 px divider + 8 px
const MORE_BTN_W: f32 = 28.0;
const TITLE_MAX_W: f32 = 220.0;
const TITLE_MIN_W: f32 = 44.0;

/// Extension trait wiring [`QuickAccessBar`] directly to an
/// [`officina_core::history::History`] without introducing `officina-core`
/// into `atrium-chrome`.
pub trait QuickAccessHistoryExt {
    fn undo_redo_from_history<O>(
        self,
        history: &History<O>,
        on_undo: impl Fn() + Send + Sync + 'static,
        on_redo: impl Fn() + Send + Sync + 'static,
    ) -> Self;
}

impl QuickAccessHistoryExt for QuickAccessBar {
    fn undo_redo_from_history<O>(
        self,
        history: &History<O>,
        on_undo: impl Fn() + Send + Sync + 'static,
        on_redo: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        self.undo(history.can_undo(), history.undo_label(), on_undo)
            .redo(history.can_redo(), on_redo)
    }
}

/// Persistent UI state for [`OfficinaRibbon`].
#[derive(Clone)]
pub struct RibbonState {
    pub active_tab: Mutable<usize>,
    pub collapsed: Mutable<bool>,
    pub overflow_menu: Mutable<MenuState>,
}

impl RibbonState {
    pub fn new() -> Self {
        Self {
            active_tab: Mutable::new(0),
            collapsed: Mutable::new(false),
            overflow_menu: Mutable::new(MenuState::default()),
        }
    }

    pub fn with_dirty(dirty: Arc<AtomicBool>) -> Self {
        Self {
            active_tab: Mutable::with_dirty(0, dirty.clone()),
            collapsed: Mutable::with_dirty(false, dirty.clone()),
            overflow_menu: Mutable::with_dirty(MenuState::default(), dirty),
        }
    }

    /// Current vertical height occupied by the Ribbon (`72.0` expanded or `32.0` collapsed).
    pub fn height(&self) -> f32 {
        if self.collapsed.get() {
            RIBBON_COLLAPSED_H
        } else {
            RIBBON_EXPANDED_H
        }
    }

    pub fn is_collapsed(&self) -> bool {
        self.collapsed.get()
    }

    pub fn set_collapsed(&self, collapsed: bool) {
        self.collapsed.set(collapsed);
        if collapsed {
            self.overflow_menu.set(MenuState::default());
        }
    }

    pub fn toggle_collapsed(&self) {
        self.set_collapsed(!self.collapsed.get());
    }

    pub fn select_tab(&self, idx: usize) {
        self.active_tab.set(idx);
        self.overflow_menu.set(MenuState::default());
    }

    /// Handles `Ctrl+F1` / `Cmd+F1` to fold or unfold Tier 2. Returns `true` if handled.
    pub fn handle_shortcut(&self, ev: &Event) -> bool {
        let Event::Key {
            kind: KeyEventKind::Down,
            key: Key::F(1),
            modifiers,
            ..
        } = ev
        else {
            return false;
        };
        if (modifiers.ctrl || modifiers.meta) && !modifiers.alt {
            self.toggle_collapsed();
            return true;
        }
        false
    }
}

impl Default for RibbonState {
    fn default() -> Self {
        Self::new()
    }
}

/// Entry surfaced inside the Tier-2 trailing `"More"` overflow menu when its
/// parent [`RibbonGroup`] does not fit horizontally.
#[derive(Clone)]
pub struct RibbonOverflowItem {
    pub label: String,
    pub shortcut: Option<String>,
    pub enabled: bool,
    on_click: Arc<dyn Fn() + Send + Sync>,
}

impl RibbonOverflowItem {
    pub fn new(
        label: impl Into<String>,
        on_click: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            label: label.into(),
            shortcut: None,
            enabled: true,
            on_click: Arc::new(on_click),
        }
    }

    pub fn shortcut(mut self, s: impl Into<String>) -> Self {
        self.shortcut = Some(s.into());
        self
    }

    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }
}

/// Declarative Tier-2 button/toggle control inside a [`RibbonGroup`].
#[derive(Clone)]
pub struct RibbonControl {
    pub label: String,
    pub icon: Option<char>,
    pub show_label: bool,
    pub tooltip: String,
    pub active: bool,
    pub enabled: bool,
    pub shortcut: Option<String>,
    on_click: Arc<dyn Fn() + Send + Sync>,
}

impl RibbonControl {
    /// Icon-only ghost action (`28×28`, `16 pt` Phosphor glyph + tooltip).
    pub fn icon(
        label: impl Into<String>,
        icon: char,
        tooltip: impl Into<String>,
        on_click: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            label: label.into(),
            icon: Some(icon),
            show_label: false,
            tooltip: tooltip.into(),
            active: false,
            enabled: true,
            shortcut: None,
            on_click: Arc::new(on_click),
        }
    }

    /// Compact icon + short label button (`28 px` tall).
    pub fn icon_label(
        label: impl Into<String>,
        icon: char,
        tooltip: impl Into<String>,
        on_click: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            label: label.into(),
            icon: Some(icon),
            show_label: true,
            tooltip: tooltip.into(),
            active: false,
            enabled: true,
            shortcut: None,
            on_click: Arc::new(on_click),
        }
    }

    pub fn active(mut self, on: bool) -> Self {
        self.active = on;
        self
    }

    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    pub fn shortcut(mut self, s: impl Into<String>) -> Self {
        self.shortcut = Some(s.into());
        self
    }

    fn natural_width(&self) -> f32 {
        if let (Some(_), false) = (self.icon, self.show_label) {
            return RIBBON_CONTROL_H;
        }
        let st = TextStyle {
            family: font::SANS.into(),
            size: type_size::SM,
            weight: Weight::Medium,
            color: Color::TRANSPARENT,
        };
        let lw = Node::measure_text(&self.label, &st).w;
        let iw = self.icon.map_or(0.0, |_| 16.0 + space::XXS);
        (16.0 + iw + lw).ceil().max(RIBBON_CONTROL_H)
    }

    fn to_overflow(&self) -> RibbonOverflowItem {
        RibbonOverflowItem {
            label: self.label.clone(),
            shortcut: self.shortcut.clone(),
            enabled: self.enabled,
            on_click: self.on_click.clone(),
        }
    }
}

/// One clustered group inside the 40 px Tier-2 action strip.
///
/// Groups are separated by `Divider::vertical` and participate in priority-based
/// overflow: higher `priority` stays visible longer; equal priorities overflow
/// right-to-left into the trailing `DOTS_THREE` `"More"` menu.
pub struct RibbonGroup {
    pub id: String,
    pub priority: i32,
    pub width: f32,
    pub overflow_items: Vec<RibbonOverflowItem>,
    draw: Rc<dyn Fn(&mut Ctx, Rect)>,
}

impl RibbonGroup {
    /// Creates a custom-rendered Tier-2 group (ideal for hosting `FontCluster`,
    /// `ParagraphCluster`, `FillStrokePopover`, `ThemePaletteCard` chips, etc.).
    pub fn custom(
        id: impl Into<String>,
        width: f32,
        draw: impl Fn(&mut Ctx, Rect) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            priority: 0,
            width: width.max(1.0),
            overflow_items: Vec::new(),
            draw: Rc::new(draw),
        }
    }

    /// Creates a declarative Tier-2 group from a list of [`RibbonControl`]s.
    pub fn controls(id: impl Into<String>, controls: Vec<RibbonControl>) -> Self {
        let gap = space::XXS;
        let widths: Vec<f32> = controls.iter().map(|c| c.natural_width()).collect();
        let total_w =
            widths.iter().sum::<f32>() + gap * controls.len().saturating_sub(1) as f32;
        let overflow_items: Vec<RibbonOverflowItem> =
            controls.iter().map(RibbonControl::to_overflow).collect();
        let draw = move |ctx: &mut Ctx, r: Rect| {
            let mut x = r.x();
            for (ctrl, &w) in controls.iter().zip(&widths) {
                let mut b = Button::ghost(ctrl.label.clone())
                    .at(x, r.y())
                    .width(w)
                    .height(r.h())
                    .active(ctrl.active)
                    .enabled(ctrl.enabled)
                    .tooltip(ctrl.tooltip.clone());
                if let Some(ch) = ctrl.icon {
                    if ctrl.show_label {
                        b = b.lead(ch).icon_size(16.0);
                    } else {
                        b = b.icon(ch).icon_size(16.0);
                    }
                }
                let cb = ctrl.on_click.clone();
                b = b.on_click(move || cb());
                b.render(ctx);
                x += w + gap;
            }
        };
        Self {
            id: id.into(),
            priority: 0,
            width: total_w.max(1.0),
            overflow_items,
            draw: Rc::new(draw),
        }
    }

    pub fn priority(mut self, p: i32) -> Self {
        self.priority = p;
        self
    }

    pub fn overflow_item(mut self, item: RibbonOverflowItem) -> Self {
        self.overflow_items.push(item);
        self
    }

    pub fn overflow_items(mut self, items: Vec<RibbonOverflowItem>) -> Self {
        self.overflow_items = items;
        self
    }
}

/// One tab in [`OfficinaRibbon`], with its Tier-1 header metadata and Tier-2 groups.
pub struct RibbonTab {
    pub item: TabItem,
    pub groups: Vec<RibbonGroup>,
}

impl RibbonTab {
    pub fn new(label: impl Into<String>, groups: Vec<RibbonGroup>) -> Self {
        Self {
            item: TabItem::new(label),
            groups,
        }
    }

    /// A contextual tab (e.g. `Table`, `Chart`, `Image`) rendered with a subtle
    /// `accent_bg()` pill and `accent_fg()` label.
    pub fn contextual(label: impl Into<String>, groups: Vec<RibbonGroup>) -> Self {
        Self {
            item: TabItem::contextual(label),
            groups,
        }
    }

    pub fn icon(mut self, ch: char) -> Self {
        self.item = self.item.icon(ch);
        self
    }

    pub fn tooltip(mut self, tip: impl Into<String>) -> Self {
        self.item = self.item.tooltip(tip);
        self
    }
}

/// Computes which Tier-2 groups fit inside `avail_w` (leaving room for group
/// dividers and the trailing `"More"` overflow button when needed).
pub fn fit_ribbon_groups(widths: &[f32], priorities: &[i32], avail_w: f32) -> Vec<bool> {
    toolbar::fit(widths, priorities, avail_w, GROUP_DIVIDER_TOTAL, MORE_BTN_W)
}

/// Normalizes a ribbon width to a finite, non-negative value (`0.0` for NaN/Inf/negative).
pub fn checked_ribbon_width(width: f32) -> f32 {
    if !width.is_finite() || width < 0.0 {
        0.0
    } else {
        width
    }
}

/// Clamps `idx` to `0..tab_count`, returning `None` when there are no tabs.
pub fn clamp_active_tab(idx: usize, tab_count: usize) -> Option<usize> {
    if tab_count == 0 {
        None
    } else {
        Some(idx.min(tab_count - 1))
    }
}

/// Clamps `avail` for document title truncation, returning `0.0` for non-finite
/// values or widths below [`TITLE_MIN_W`].
pub fn checked_title_width(avail: f32) -> f32 {
    if !avail.is_finite() || avail < TITLE_MIN_W {
        0.0
    } else {
        avail.min(TITLE_MAX_W)
    }
}

/// Unified 72 px Compact 2-Tier Officina Ribbon (`32 px` Tier 1 + `40 px` Tier 2,
/// collapsible to `32 px`).
pub struct OfficinaRibbon {
    pub state: RibbonState,
    pub rect: Rect,
    pub app_mark: Option<AppMark>,
    pub quick_access: QuickAccessBar,
    pub tabs: Vec<RibbonTab>,
    pub title: Option<String>,
    pub title_dirty: bool,
    command_palette: Option<Arc<dyn Fn() + Send + Sync>>,
    inspector_toggle: Option<(bool, Arc<dyn Fn() + Send + Sync>)>,
    primary_cta: Option<PrimaryCta>,
    on_tab_change: Option<Rc<dyn Fn(usize)>>,
}

impl OfficinaRibbon {
    pub fn new(state: RibbonState, width: f32, tabs: Vec<RibbonTab>) -> Self {
        let h = state.height();
        Self {
            state,
            rect: Rect::new(0.0, 0.0, checked_ribbon_width(width), h),
            app_mark: None,
            quick_access: QuickAccessBar::new(),
            tabs,
            title: None,
            title_dirty: false,
            command_palette: None,
            inspector_toggle: None,
            primary_cta: None,
            on_tab_change: None,
        }
    }

    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.rect.origin.x = x;
        self.rect.origin.y = y;
        self
    }

    /// Sets the far-left architectural brand emblem (`22×22` deep-teal badge).
    pub fn app_mark(mut self, mark: AppMark) -> Self {
        self.app_mark = Some(mark);
        self
    }

    pub fn quick_access(mut self, qa: QuickAccessBar) -> Self {
        self.quick_access = qa;
        self
    }

    /// Optional truncated document title displayed immediately after [`AppMark`].
    pub fn title(mut self, title: impl Into<String>, dirty: bool) -> Self {
        self.title = Some(title.into());
        self.title_dirty = dirty;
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
        self.inspector_toggle = Some((open, Arc::new(on_toggle)));
        self
    }

    /// Optional single primary CTA on Tier 1 right (e.g., `Present` in Slides).
    pub fn primary_cta(mut self, cta: PrimaryCta) -> Self {
        self.primary_cta = Some(cta);
        self
    }

    pub fn on_tab_change(mut self, f: impl Fn(usize) + 'static) -> Self {
        self.on_tab_change = Some(Rc::new(f));
        self
    }

    /// Total height currently occupied (`72 px` expanded, `32 px` collapsed).
    pub fn height(&self) -> f32 {
        self.state.height()
    }
}

impl View for OfficinaRibbon {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let x0 = self.rect.x();
        let y0 = self.rect.y();
        let w = checked_ribbon_width(self.rect.w());
        let collapsed = self.state.collapsed.get();

        // ── Tier 1 (32 px, bg_surface + 1 px border_default bottom hairline) ──
        let tier1 = Rect::new(x0, y0, w, RIBBON_TIER1_H);
        ctx.add(Node::Rect {
            rect: tier1,
            fill: t.bg_surface(),
            radius: 0.0,
        });
        ctx.add(Node::Rect {
            rect: Rect::new(x0, y0 + RIBBON_TIER1_H - stroke::DEFAULT, w, stroke::DEFAULT),
            fill: t.border_default(),
            radius: 0.0,
        });

        let qa_y = y0 + (RIBBON_TIER1_H - HEADER_BTN_SIZE) / 2.0;

        // Pre-measure capsule mode switcher & left/right fixed clusters so the
        // capsule stays truly centered with zero overlap at 1280 px and 1024 px.
        let capsule_tabs: Vec<CapsuleTab> = self.tabs.iter().map(|tb| (&tb.item).into()).collect();
        let natural_capsule_w = CapsuleTabs::measure_tabs_width(&capsule_tabs);

        let has_qa = !self.quick_access.is_empty();
        let qa_w = self.quick_access.natural_width();
        let min_left_w = space::XS
            + if self.app_mark.is_some() { APP_MARK_SIZE } else { 0.0 }
            + if self.app_mark.is_some() && has_qa {
                space::XS + stroke::DEFAULT + space::XS
            } else {
                0.0
            }
            + qa_w;

        // Measure right utility base width (everything except Command Palette).
        let cta_w = self.primary_cta.as_ref().map(PrimaryCta::natural_width);
        let mut right_base_w = space::XS + HEADER_BTN_SIZE; // outer pad + fold chevron
        if let Some(cw) = cta_w {
            right_base_w += cw + HEADER_BTN_GAP;
        }
        if self.inspector_toggle.is_some() {
            right_base_w += HEADER_BTN_GAP + HEADER_BTN_SIZE;
        }
        let show_search_pill = self.command_palette.is_some() && {
            let right_with_pill = right_base_w + HEADER_BTN_GAP + SEARCH_PILL_W;
            let right_edge_with_pill = x0 + w - right_with_pill;
            let ideal_capsule_right = x0 + (w + natural_capsule_w) * 0.5;
            (w - min_left_w - right_with_pill - natural_capsule_w) >= 2.0 * CAPSULE_MIN_GAP
                && (natural_capsule_w <= 0.0
                    || (ideal_capsule_right + CAPSULE_MIN_GAP) <= right_edge_with_pill)
        };

        // ── Right utility slot (allocated right-to-left so it never clips) ──
        let mut rx = x0 + w - space::XS;

        // 1. Optional single primary CTA (e.g. Present)
        if let (Some(cta), Some(cw)) = (&self.primary_cta, cta_w) {
            rx -= cw;
            cta.render_at(ctx, rx, qa_y, cw, HEADER_BTN_SIZE);
            rx -= HEADER_BTN_GAP;
        }

        // 2. Collapse / Expand chevron
        rx -= HEADER_BTN_SIZE;
        let mut right_start = rx;
        let fold_state = self.state.clone();
        let (fold_icon, fold_tip) = if collapsed {
            (phosphor::CARET_DOWN, "Expand Ribbon  Ctrl+F1")
        } else {
            (phosphor::CARET_UP, "Collapse Ribbon  Ctrl+F1")
        };
        Button::ghost(fold_tip)
            .icon(fold_icon)
            .icon_size(14.0)
            .at(rx, qa_y)
            .width(HEADER_BTN_SIZE)
            .height(HEADER_BTN_SIZE)
            .tooltip(fold_tip)
            .on_click(move || fold_state.toggle_collapsed())
            .render(ctx);
        rx -= HEADER_BTN_GAP;

        // 3. Optional Inspector toggle
        if let Some((insp_open, on_toggle)) = &self.inspector_toggle {
            rx -= HEADER_BTN_SIZE;
            right_start = rx;
            let cb = on_toggle.clone();
            Button::ghost("Inspector")
                .icon(phosphor::SIDEBAR_SIMPLE)
                .icon_size(14.0)
                .at(rx, qa_y)
                .width(HEADER_BTN_SIZE)
                .height(HEADER_BTN_SIZE)
                .active(*insp_open)
                .tooltip("Toggle Inspector  Ctrl+Alt+I")
                .on_click(move || cb())
                .render(ctx);
            rx -= HEADER_BTN_GAP;
        }

        // 4. Optional Command Palette search trigger (shared with atrium-chrome)
        if let Some(on_pal) = &self.command_palette {
            right_start =
                render_palette_trigger(ctx, rx, qa_y, show_search_pill, on_pal.clone());
        }

        // ── Left cluster: AppMark + truncated title + Divider + Quick Access ──
        let ideal_cx = x0 + (w - natural_capsule_w) * 0.5;
        let target_cx = if natural_capsule_w > 0.0 {
            ideal_cx.min(right_start - CAPSULE_MIN_GAP - natural_capsule_w)
        } else {
            right_start - CAPSULE_MIN_GAP
        };
        let title_overhead = space::XS
            + if self.app_mark.is_some() {
                APP_MARK_SIZE + space::XS
            } else {
                0.0
            }
            + if has_qa {
                space::XS + stroke::DEFAULT + space::XS + qa_w
            } else {
                0.0
            };
        let avail_title_w = (target_cx - 2.0 * CAPSULE_MIN_GAP) - (x0 + title_overhead);
        let rendered_title = self.title.as_ref().and_then(|title| {
            let max_title_w = checked_title_width(avail_title_w);
            if max_title_w <= 0.0 {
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
            let truncated = truncate_to_width(&display, &style, max_title_w);
            if truncated.is_empty() {
                return None;
            }
            let m = Node::measure_text(&truncated, &style);
            Some((truncated, m, style))
        });

        let mut lx = x0 + space::XS;
        let mut drew_identity = false;

        // 1. Far-left architectural AppMark (delegated to atrium-chrome)
        if let Some(mark) = self.app_mark {
            let mark_y = y0 + (RIBBON_TIER1_H - APP_MARK_SIZE) * 0.5;
            mark.render_at(ctx, lx, mark_y);
            lx += APP_MARK_SIZE;
            drew_identity = true;
        }

        // 2. Truncated document title
        if let Some((truncated, m, style)) = rendered_title {
            if drew_identity {
                lx += space::XS;
            }
            ctx.add(Node::Text {
                rect: Rect::new(lx, y0 + (RIBBON_TIER1_H - m.h) * 0.5, m.w, m.h),
                content: truncated,
                style,
            });
            lx += m.w.ceil();
            drew_identity = true;
        }

        // 3. Subtle vertical divider before Quick Access
        if drew_identity && has_qa {
            lx += space::XS;
            Divider::vertical(16.0).at(lx, y0 + 8.0).render(ctx);
            lx += stroke::DEFAULT + space::XS;
        }

        // 4. Quick Access strip (delegated to atrium-chrome)
        if has_qa {
            lx = self.quick_access.render_at(ctx, lx, qa_y);
        }
        let left_end = lx;

        // ── Centered Architectural Stone Capsule (delegated to atrium-chrome) ──
        if let Some(active_before) = clamp_active_tab(self.state.active_tab.get(), capsule_tabs.len()) {
            let state_change = self.state.clone();
            let user_cb = self.on_tab_change.clone();
            let was_collapsed = collapsed;
            let fold_on_dbl = self.state.clone();
            CapsuleTabs::new(self.state.active_tab.clone(), capsule_tabs)
                .on_change(move |i| {
                    state_change.overflow_menu.set(MenuState::default());
                    if was_collapsed && i != active_before {
                        state_change.set_collapsed(false);
                    }
                    if let Some(cb) = &user_cb {
                        cb(i);
                    }
                })
                .on_double_click(move || {
                    fold_on_dbl.toggle_collapsed();
                })
                .render_centered(ctx, x0, y0, w, RIBBON_TIER1_H, left_end, right_start);
        }

        // ── Tier 2 (40 px, bg_elevated, 0 px when collapsed) ──
        if collapsed {
            return;
        }
        let tier2_y = y0 + RIBBON_TIER1_H;
        let tier2 = Rect::new(x0, tier2_y, w, RIBBON_TIER2_H);
        ctx.add(Node::Rect {
            rect: tier2,
            fill: t.bg_elevated(),
            radius: 0.0,
        });
        ctx.add(Node::Rect {
            rect: Rect::new(
                x0,
                tier2_y + RIBBON_TIER2_H - stroke::DEFAULT,
                w,
                stroke::DEFAULT,
            ),
            fill: t.border_default(),
            radius: 0.0,
        });

        let Some(active_idx) = clamp_active_tab(self.state.active_tab.get(), self.tabs.len())
        else {
            return;
        };
        let Some(tab) = self.tabs.get(active_idx) else {
            return;
        };
        if tab.groups.is_empty() {
            return;
        }

        let avail_w = (w - 2.0 * space::XS).max(0.0);
        let widths: Vec<f32> = tab.groups.iter().map(|g| g.width).collect();
        let priorities: Vec<i32> = tab.groups.iter().map(|g| g.priority).collect();
        let shown = fit_ribbon_groups(&widths, &priorities, avail_w);

        let ctrl_y = tier2_y + (RIBBON_TIER2_H - RIBBON_CONTROL_H) / 2.0;
        let mut gx = x0 + space::XS;
        let mut drawn_any = false;

        for (group, &is_shown) in tab.groups.iter().zip(&shown) {
            if !is_shown {
                continue;
            }
            if drawn_any {
                gx += space::XS;
                Divider::vertical(20.0).at(gx, tier2_y + 10.0).render(ctx);
                gx += stroke::DEFAULT + space::XS;
            }
            let group_r = Rect::new(gx, ctrl_y, group.width, RIBBON_CONTROL_H);
            (group.draw)(ctx, group_r);
            gx += group.width;
            drawn_any = true;
        }

        // Collect hidden groups' actions into the trailing DOTS_THREE overflow MenuButton.
        let mut hidden_entries: Vec<MenuItem> = Vec::new();
        let mut hidden_actions: Vec<Option<Arc<dyn Fn() + Send + Sync>>> = Vec::new();
        let mut any_hidden = false;

        for (group, &is_shown) in tab.groups.iter().zip(&shown) {
            if is_shown {
                continue;
            }
            any_hidden = true;
            let mut need_sep = !hidden_entries.is_empty();
            for item in &group.overflow_items {
                let mut mi = MenuItem::new(item.label.clone()).enabled(item.enabled);
                if need_sep {
                    mi = mi.separated();
                    need_sep = false;
                }
                if let Some(sc) = &item.shortcut {
                    mi = mi.shortcut(sc.clone());
                }
                hidden_entries.push(mi);
                hidden_actions.push(Some(item.on_click.clone()));
            }
        }

        if any_hidden {
            if hidden_entries.is_empty() {
                hidden_entries.push(MenuItem::new("No extra actions").enabled(false));
                hidden_actions.push(None);
            }
            let more_x = (x0 + w - space::XS - MORE_BTN_W).max(x0 + space::XS);
            MenuButton::new(
                "More",
                self.state.overflow_menu.clone(),
                hidden_entries,
                move |idx| {
                    if let Some(Some(cb)) = hidden_actions.get(idx) {
                        cb();
                    }
                },
            )
            .icon(phosphor::DOTS_THREE, 16.0, None)
            .at(more_x, ctrl_y)
            .width(MORE_BTN_W)
            .height(RIBBON_CONTROL_H)
            .align(PopupAlign::End)
            .tooltip("More tools")
            .render(ctx);
        }
    }
}

#[cfg(test)]
mod w20_tests {
    use super::*;

    #[test]
    fn width_and_tab_clamping_handle_degenerate_inputs() {
        assert_eq!(checked_ribbon_width(f32::NAN), 0.0);
        assert_eq!(checked_ribbon_width(f32::INFINITY), 0.0);
        assert_eq!(checked_ribbon_width(-10.0), 0.0);
        assert_eq!(checked_ribbon_width(1280.0), 1280.0);

        assert_eq!(clamp_active_tab(3, 0), None);
        assert_eq!(clamp_active_tab(99, 4), Some(3));
        assert_eq!(clamp_active_tab(1, 4), Some(1));

        assert_eq!(checked_title_width(f32::NAN), 0.0);
        assert_eq!(checked_title_width(TITLE_MIN_W - 1.0), 0.0);
        assert_eq!(checked_title_width(TITLE_MAX_W + 50.0), TITLE_MAX_W);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_checked_ribbon_width_finite_non_neg() {
        let w: f32 = kani::any();
        let out = checked_ribbon_width(w);
        assert!(out.is_finite());
        assert!(out >= 0.0);
    }

    #[kani::proof]
    fn verify_clamp_active_tab_in_bounds() {
        let idx: usize = kani::any();
        let count: usize = kani::any();
        match clamp_active_tab(idx, count) {
            Some(i) => {
                assert!(count > 0);
                assert!(i < count);
            }
            None => {
                assert!(count == 0);
            }
        }
    }

    #[kani::proof]
    fn verify_checked_title_width_bounded() {
        let avail: f32 = kani::any();
        let out = checked_title_width(avail);
        assert!(out.is_finite());
        assert!(out >= 0.0);
        assert!(out <= TITLE_MAX_W);
    }
}
