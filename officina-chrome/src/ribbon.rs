//! `OfficinaRibbon` — exact 72 px Compact 2-Tier Ribbon
//! (`docs/spec/officina-ui.md` §3.1, §5.1).
//!
//! - **Tier 1 (`32 px`, `bg_surface`):** Left Quick Access strip (icon-only
//!   `Button::ghost` controls + optional `File ▾` menu), `Tabs::compact()`
//!   with optional leading icons, contextual accent tab support, and
//!   `.on_double_click` fold toggle, plus a right utility slot (truncated title,
//!   `Ctrl+Shift+P` Command Palette trigger, optional Inspector toggle,
//!   collapse/expand chevron, and optional single `Button::primary` CTA).
//! - **Tier 2 (`40 px`, `bg_elevated`, `0 px` when collapsed):** Grouped
//!   clusters separated by `Divider::vertical`, with priority-based overflow
//!   into a trailing `DOTS_THREE` `MenuButton` ("More") when the window width
//!   shrinks below the total group width.

use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use officina_core::history::History;
use pergola::event::{Event, Key, KeyEventKind};
use pergola::geom::Rect;
use pergola::node::{Node, TextStyle};
use pergola::popup::Align as PopupAlign;
use pergola::reactive::Mutable;
use pergola::theme::{font, radius, space, stroke, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{
    phosphor, toolbar, Button, Divider, MenuButton, MenuItem, MenuState, TabItem, Tabs,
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

const QA_BTN_SIZE: f32 = 24.0;
const QA_GAP: f32 = 4.0;
const GROUP_DIVIDER_TOTAL: f32 = 17.0; // 8 px + 1 px divider + 8 px
const MORE_BTN_W: f32 = 28.0;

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

/// One compact icon-only Quick Access action on the left of Tier 1.
#[derive(Clone)]
pub struct QuickAccessAction {
    pub label: String,
    pub icon: char,
    pub tooltip: String,
    pub enabled: bool,
    pub active: bool,
    pub dirty_dot: bool,
    on_click: Arc<dyn Fn() + Send + Sync>,
}

impl QuickAccessAction {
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
    /// (used on the Save button when the document has unsaved edits).
    pub fn dirty_dot(mut self, dirty: bool) -> Self {
        self.dirty_dot = dirty;
        self
    }
}

struct FileMenuSpec {
    label: String,
    open: Mutable<MenuState>,
    items: Vec<MenuItem>,
    on_pick: Rc<dyn Fn(usize)>,
}

/// Left Quick Access strip on Tier 1 (`Open`, `Save`, `Undo`, `Redo`, optional
/// `File ▾` menu, `Save As`, `Print`, and app-specific icon actions).
#[derive(Default)]
pub struct QuickAccessBar {
    file_menu: Option<FileMenuSpec>,
    pub actions: Vec<QuickAccessAction>,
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
        self.actions.push(QuickAccessAction::new(
            "Open",
            phosphor::FOLDER_OPEN,
            "Open  Ctrl+O",
            on_click,
        ));
        self
    }

    pub fn save(mut self, dirty: bool, on_click: impl Fn() + Send + Sync + 'static) -> Self {
        self.actions.push(
            QuickAccessAction::new("Save", phosphor::FLOPPY_DISK, "Save  Ctrl+S", on_click)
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
            QuickAccessAction::new("Undo", phosphor::ARROW_COUNTER_CLOCKWISE, tip, on_click)
                .enabled(enabled),
        );
        self
    }

    pub fn redo(
        mut self,
        enabled: bool,
        on_click: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        self.actions.push(
            QuickAccessAction::new(
                "Redo",
                phosphor::ARROW_CLOCKWISE,
                "Redo  Ctrl+Shift+Z",
                on_click,
            )
            .enabled(enabled),
        );
        self
    }

    /// Adds Undo and Redo controls wired directly from an [`officina_core::history::History`].
    pub fn undo_redo_from_history<O>(
        self,
        history: &History<O>,
        on_undo: impl Fn() + Send + Sync + 'static,
        on_redo: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        self.undo(history.can_undo(), history.undo_label(), on_undo)
            .redo(history.can_redo(), on_redo)
    }

    pub fn save_as(mut self, on_click: impl Fn() + Send + Sync + 'static) -> Self {
        self.actions.push(QuickAccessAction::new(
            "Save As",
            phosphor::DOWNLOAD_SIMPLE,
            "Save As…  Ctrl+Shift+S",
            on_click,
        ));
        self
    }

    pub fn print(mut self, on_click: impl Fn() + Send + Sync + 'static) -> Self {
        self.actions.push(QuickAccessAction::new(
            "Print",
            phosphor::PRINTER,
            "Print…  Ctrl+P",
            on_click,
        ));
        self
    }

    pub fn action(mut self, action: QuickAccessAction) -> Self {
        self.actions.push(action);
        self
    }
}

/// Optional single primary CTA on the right of Tier 1 (e.g., `Present` in Slides).
#[derive(Clone)]
pub struct PrimaryCta {
    pub label: String,
    pub icon: Option<char>,
    pub tooltip: Option<String>,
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
            on_click: Arc::new(on_click),
        }
    }

    pub fn tooltip(mut self, tip: impl Into<String>) -> Self {
        self.tooltip = Some(tip.into());
        self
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
        let total_w = widths.iter().sum::<f32>()
            + gap * controls.len().saturating_sub(1) as f32;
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

/// Truncates `text` cleanly with an ellipsis so it fits inside `max_w`.
fn truncate_to_width(text: &str, style: &TextStyle, max_w: f32) -> String {
    if max_w <= 0.0 || text.is_empty() {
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

/// Unified 72 px Compact 2-Tier Officina Ribbon (`32 px` Tier 1 + `40 px` Tier 2,
/// collapsible to `32 px`).
pub struct OfficinaRibbon {
    pub state: RibbonState,
    pub rect: Rect,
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
            rect: Rect::new(0.0, 0.0, width.max(0.0), h),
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

    pub fn quick_access(mut self, qa: QuickAccessBar) -> Self {
        self.quick_access = qa;
        self
    }

    /// Optional truncated document title displayed between Tabs and right utility controls.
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
        let w = self.rect.w().max(0.0);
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

        let qa_y = y0 + (RIBBON_TIER1_H - QA_BTN_SIZE) / 2.0;
        let mut lx = x0 + space::XS;

        // Optional File menu button
        if let Some(fm) = &self.quick_access.file_menu {
            let pick = fm.on_pick.clone();
            let mb = MenuButton::new(fm.label.clone(), fm.open.clone(), fm.items.clone(), move |i| {
                pick(i)
            })
            .at(lx, qa_y)
            .compact()
            .lead(phosphor::FILE_TEXT)
            .tooltip("File menu");
            let mw = mb.natural_width();
            mb.render(ctx);
            lx += mw + QA_GAP;
        }

        // Quick Access icon buttons
        for act in &self.quick_access.actions {
            let cb = act.on_click.clone();
            Button::ghost(act.label.clone())
                .icon(act.icon)
                .icon_size(14.0)
                .at(lx, qa_y)
                .width(QA_BTN_SIZE)
                .height(QA_BTN_SIZE)
                .active(act.active)
                .enabled(act.enabled)
                .tooltip(act.tooltip.clone())
                .on_click(move || cb())
                .render(ctx);
            if act.dirty_dot {
                ctx.add(Node::Rect {
                    rect: Rect::new(lx + QA_BTN_SIZE - 6.0, qa_y + 2.0, 5.0, 5.0),
                    fill: t.accent_mark(),
                    radius: radius::PILL,
                });
            }
            lx += QA_BTN_SIZE + QA_GAP;
        }

        if self.quick_access.file_menu.is_some() || !self.quick_access.actions.is_empty() {
            lx += space::XXS;
            Divider::vertical(16.0).at(lx, y0 + 8.0).render(ctx);
            lx += stroke::DEFAULT + space::XS;
        }

        // Right utility slot (allocated right-to-left so it never clips)
        let mut rx = x0 + w - space::XS;

        // 1. Optional single primary CTA (e.g. Present)
        if let Some(cta) = &self.primary_cta {
            let st = TextStyle {
                family: font::SANS.into(),
                size: type_size::SM,
                weight: Weight::Medium,
                color: Color::TRANSPARENT,
            };
            let lw = Node::measure_text(&cta.label, &st).w;
            let iw = cta.icon.map_or(0.0, |_| 14.0 + space::XXS);
            let cw = (16.0 + iw + lw).ceil().max(64.0);
            rx -= cw;
            let cb = cta.on_click.clone();
            let mut b = Button::primary(cta.label.clone())
                .at(rx, qa_y)
                .width(cw)
                .height(QA_BTN_SIZE)
                .on_click(move || cb());
            if let Some(ic) = cta.icon {
                b = b.lead(ic).icon_size(14.0);
            }
            if let Some(tip) = &cta.tooltip {
                b = b.tooltip(tip.clone());
            }
            b.render(ctx);
            rx -= QA_GAP;
        }

        // 2. Collapse / Expand chevron
        rx -= QA_BTN_SIZE;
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
            .width(QA_BTN_SIZE)
            .height(QA_BTN_SIZE)
            .tooltip(fold_tip)
            .on_click(move || fold_state.toggle_collapsed())
            .render(ctx);
        rx -= QA_GAP;

        // 3. Optional Inspector toggle
        if let Some((insp_open, on_toggle)) = &self.inspector_toggle {
            rx -= QA_BTN_SIZE;
            let cb = on_toggle.clone();
            Button::ghost("Inspector")
                .icon(phosphor::SIDEBAR_SIMPLE)
                .icon_size(14.0)
                .at(rx, qa_y)
                .width(QA_BTN_SIZE)
                .height(QA_BTN_SIZE)
                .active(*insp_open)
                .tooltip("Toggle Inspector  Ctrl+Alt+I")
                .on_click(move || cb())
                .render(ctx);
            rx -= QA_GAP;
        }

        // 4. Optional Command Palette search trigger
        if let Some(on_pal) = &self.command_palette {
            let show_pill = (rx - lx) > 360.0;
            if show_pill {
                let pill_w = 104.0;
                rx -= pill_w;
                let pill_r = Rect::new(rx, qa_y, pill_w, QA_BTN_SIZE);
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
                let cb = on_pal.clone();
                ctx.on_click(edge, move || cb());
                ctx.focusable(edge);
                ctx.tooltip(edge, "Command Palette  Ctrl+Shift+P");
                rx -= QA_GAP;
            } else {
                rx -= QA_BTN_SIZE;
                let cb = on_pal.clone();
                Button::ghost("Command Palette")
                    .icon(phosphor::MAGNIFYING_GLASS)
                    .icon_size(14.0)
                    .at(rx, qa_y)
                    .width(QA_BTN_SIZE)
                    .height(QA_BTN_SIZE)
                    .tooltip("Command Palette  Ctrl+Shift+P")
                    .on_click(move || cb())
                    .render(ctx);
                rx -= QA_GAP;
            }
        }

        // Tabs strip (center-left)
        let tab_items: Vec<TabItem> = self.tabs.iter().map(|tb| tb.item.clone()).collect();
        let tab_w_needed = estimate_tabs_width(&tab_items);
        let avail_center = (rx - lx - space::XS).max(0.0);
        let tabs_w = tab_w_needed.min(avail_center);

        if !tab_items.is_empty() && tabs_w > 0.0 {
            let fold_on_dbl = self.state.clone();
            let ribbon_on_tab = self.state.clone();
            let prev_tab = self.state.active_tab.get();
            let was_collapsed = collapsed;
            let user_on_change = self.on_tab_change.clone();
            let tabs_widget = Tabs::items(self.state.active_tab.clone(), tab_items)
                .compact()
                .at(lx, y0)
                .width(tabs_w)
                .height(RIBBON_TIER1_H)
                .on_change(move |idx| {
                    ribbon_on_tab.overflow_menu.set(MenuState::default());
                    if was_collapsed && idx != prev_tab {
                        ribbon_on_tab.set_collapsed(false);
                    }
                    if let Some(cb) = &user_on_change {
                        cb(idx);
                    }
                })
                .on_double_click(move |_| {
                    fold_on_dbl.toggle_collapsed();
                });
            tabs_widget.render(ctx);
        }

        // Optional truncated document title in remaining gap between Tabs and right utility controls
        if let Some(title) = &self.title {
            let gap_start = lx + tabs_w + space::MD;
            let gap_w = rx - space::XS - gap_start;
            if gap_w >= 48.0 {
                let display = if self.title_dirty {
                    format!("{title} •")
                } else {
                    title.clone()
                };
                let style = TextStyle {
                    family: font::SANS.into(),
                    size: type_size::SM,
                    weight: Weight::Semibold,
                    color: if self.title_dirty {
                        t.text_primary()
                    } else {
                        t.text_secondary()
                    },
                };
                let truncated = truncate_to_width(&display, &style, gap_w);
                if !truncated.is_empty() {
                    let m = Node::measure_text(&truncated, &style);
                    let tx = gap_start + ((gap_w - m.w) / 2.0).max(0.0);
                    ctx.add(Node::Text {
                        rect: Rect::new(tx, y0 + (RIBBON_TIER1_H - m.h) / 2.0, m.w, m.h),
                        content: truncated,
                        style,
                    });
                }
            }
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

        let active_idx = self
            .state
            .active_tab
            .get()
            .min(self.tabs.len().saturating_sub(1));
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

fn estimate_tabs_width(items: &[TabItem]) -> f32 {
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
    let mut total = 0.0;
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            total += space::MD;
        }
        let lw = Node::measure_text(&item.label, &st).w;
        let iw = item
            .icon
            .map_or(0.0, |ch| Node::measure_text(&ch.to_string(), &ic_st).w + space::XXS);
        let pad = if item.contextual { 12.0 } else { 0.0 };
        total += iw + lw + pad;
    }
    total.ceil()
}
