//! `OfficinaRibbon` — exact 72 px Compact 2-Tier Ribbon
//! (`docs/spec/officina-ui.md` §3.1, §5.1).
//!
//! - **Tier 1 (`32 px`, `bg_surface`):** Far-left architectural [`AppMark`]
//!   (`22×22` deep-teal emblem) + truncated document title + `Divider::vertical`
//!   + compact Quick Access icon buttons (`Open`, `Save` w/ dirty dot, `Undo`,
//!   `Redo`, optional `File ▾` menu); centered Architectural Stone Capsule Mode
//!   Switcher (`24 px` track, elevated active pill with `14×2 px` bottom
//!   `accent_mark` bar, contextual `accent_bg` pill support, double-click fold
//!   toggle); and far-right utility slot (`Ctrl+Shift+P` `Search…` pill,
//!   optional Inspector toggle, collapse/expand chevron, and optional single
//!   `Button::primary` CTA).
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

const QA_BTN_SIZE: f32 = 24.0;
const QA_GAP: f32 = 4.0;
const GROUP_DIVIDER_TOTAL: f32 = 17.0; // 8 px + 1 px divider + 8 px
const MORE_BTN_W: f32 = 28.0;

const APP_MARK_SIZE: f32 = 22.0;
const APP_MARK_RADIUS: f32 = 5.0;
const APP_MARK_BAR_W: f32 = 2.0;

const CAPSULE_H: f32 = 24.0;
const CAPSULE_PAD: f32 = 2.0;
const CAPSULE_PILL_H: f32 = CAPSULE_H - 2.0 * CAPSULE_PAD;
const CAPSULE_PILL_RADIUS: f32 = 4.5;
const CAPSULE_TAB_PAD_X: f32 = 10.0;
const CAPSULE_TAB_MIN_PAD_X: f32 = 4.0;
const CAPSULE_TAB_GAP: f32 = 2.0;
const CAPSULE_MIN_GAP: f32 = 8.0;
const CAPSULE_MICRO_BAR_W: f32 = 14.0;
const CAPSULE_MICRO_BAR_H: f32 = 2.0;

const TITLE_MAX_W: f32 = 220.0;
const TITLE_MIN_W: f32 = 44.0;

/// Far-left architectural brand emblem (`22×22` deep-teal badge) for Tier 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppMark {
    pub icon: char,
    pub label: &'static str,
}

impl AppMark {
    pub const fn new(icon: char, label: &'static str) -> Self {
        Self { icon, label }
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
            rect: Rect::new(0.0, 0.0, width.max(0.0), h),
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

        // Pre-measure capsule mode switcher & left/right fixed clusters so the
        // capsule stays truly centered with zero overlap at 1280 px and 1024 px.
        let tab_items: Vec<TabItem> = self.tabs.iter().map(|tb| tb.item.clone()).collect();
        let tab_content_ws: Vec<f32> = tab_items.iter().map(measure_capsule_tab_content).collect();
        let natural_capsule_w = measure_capsule_width(&tab_content_ws, CAPSULE_TAB_PAD_X);

        let file_menu_w = self.quick_access.file_menu.as_ref().map(|fm| {
            MenuButton::new(fm.label.clone(), fm.open.clone(), Vec::new(), |_| {})
                .compact()
                .lead(phosphor::FILE_TEXT)
                .natural_width()
        });
        let qa_n = self.quick_access.actions.len();
        let has_qa = file_menu_w.is_some() || qa_n > 0;
        let qa_w = {
            let mut acc = 0.0;
            if let Some(mw) = file_menu_w {
                acc += mw;
                if qa_n > 0 {
                    acc += QA_GAP;
                }
            }
            if qa_n > 0 {
                acc += qa_n as f32 * QA_BTN_SIZE + qa_n.saturating_sub(1) as f32 * QA_GAP;
            }
            acc
        };
        let min_left_w = space::XS
            + if self.app_mark.is_some() { APP_MARK_SIZE } else { 0.0 }
            + if self.app_mark.is_some() && has_qa {
                space::XS + stroke::DEFAULT + space::XS
            } else {
                0.0
            }
            + qa_w;

        // Measure right utility base width (everything except Command Palette)
        let cta_w = self.primary_cta.as_ref().map(|cta| {
            let st = TextStyle {
                family: font::SANS.into(),
                size: type_size::SM,
                weight: Weight::Medium,
                color: Color::TRANSPARENT,
            };
            let lw = Node::measure_text(&cta.label, &st).w;
            let iw = cta.icon.map_or(0.0, |_| 14.0 + space::XXS);
            (16.0 + iw + lw).ceil().max(64.0)
        });
        let mut right_base_w = space::XS + QA_BTN_SIZE; // outer pad + fold chevron
        if let Some(cw) = cta_w {
            right_base_w += cw + QA_GAP;
        }
        if self.inspector_toggle.is_some() {
            right_base_w += QA_GAP + QA_BTN_SIZE;
        }
        let search_pill_w = 104.0;
        let show_search_pill = self.command_palette.is_some() && {
            let right_with_pill = right_base_w + QA_GAP + search_pill_w;
            let right_edge_with_pill = x0 + w - right_with_pill;
            let ideal_capsule_right = x0 + (w + natural_capsule_w) * 0.5;
            (w - min_left_w - right_with_pill - natural_capsule_w) >= 2.0 * CAPSULE_MIN_GAP
                && (ideal_capsule_right + CAPSULE_MIN_GAP) <= right_edge_with_pill
        };

        // ── Right utility slot (allocated right-to-left so it never clips) ──
        let mut rx = x0 + w - space::XS;

        // 1. Optional single primary CTA (e.g. Present)
        if let (Some(cta), Some(cw)) = (&self.primary_cta, cta_w) {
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
            .width(QA_BTN_SIZE)
            .height(QA_BTN_SIZE)
            .tooltip(fold_tip)
            .on_click(move || fold_state.toggle_collapsed())
            .render(ctx);
        rx -= QA_GAP;

        // 3. Optional Inspector toggle
        if let Some((insp_open, on_toggle)) = &self.inspector_toggle {
            rx -= QA_BTN_SIZE;
            right_start = rx;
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
            if show_search_pill {
                rx -= search_pill_w;
                right_start = rx;
                let pill_r = Rect::new(rx, qa_y, search_pill_w, QA_BTN_SIZE);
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
            } else {
                rx -= QA_BTN_SIZE;
                right_start = rx;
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
            }
        }

        // ── Left cluster: AppMark + truncated title + Divider + Quick Access ──
        // Shrink or omit the document title before clamping so the centered
        // capsule keeps generous breathing room on both sides.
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

        // 1. Far-left architectural AppMark (22×22)
        if let Some(mark) = self.app_mark {
            let mark_y = y0 + (RIBBON_TIER1_H - APP_MARK_SIZE) * 0.5;
            let mark_r = Rect::new(lx, mark_y, APP_MARK_SIZE, APP_MARK_SIZE);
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
            let ic_s = mark.icon.to_string();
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
            ctx.tooltip(mark_edge, mark.label);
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

        // 4. Optional File menu button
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
            lx += mw;
            if !self.quick_access.actions.is_empty() {
                lx += QA_GAP;
            }
        }

        // 5. Quick Access icon buttons
        for (idx, act) in self.quick_access.actions.iter().enumerate() {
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
            lx += QA_BTN_SIZE;
            if idx + 1 < self.quick_access.actions.len() {
                lx += QA_GAP;
            }
        }
        let left_end = lx;

        // ── Centered Architectural Stone Capsule Mode Switcher ──
        if !tab_items.is_empty() {
            let avail_between = (right_start - left_end - 2.0 * CAPSULE_MIN_GAP).max(0.0);
            let pad_x = if natural_capsule_w <= avail_between || tab_items.is_empty() {
                CAPSULE_TAB_PAD_X
            } else {
                let extra = natural_capsule_w - avail_between;
                let per_side = extra / (2.0 * tab_items.len() as f32);
                (CAPSULE_TAB_PAD_X - per_side).clamp(CAPSULE_TAB_MIN_PAD_X, CAPSULE_TAB_PAD_X)
            };
            let capsule_w = measure_capsule_width(&tab_content_ws, pad_x);
            let min_cx = left_end + CAPSULE_MIN_GAP;
            let max_cx = right_start - CAPSULE_MIN_GAP - capsule_w;
            let (cx, final_capsule_w) = if min_cx <= max_cx {
                let centered = (x0 + (w - capsule_w) * 0.5).clamp(min_cx, max_cx);
                (centered, capsule_w)
            } else {
                let tight_avail = (right_start - left_end - 2.0 * space::XXS).max(0.0);
                (left_end + space::XXS, capsule_w.min(tight_avail))
            };

            if final_capsule_w >= 16.0 {
                let cy = y0 + (RIBBON_TIER1_H - CAPSULE_H) * 0.5;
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

                let active_tab = self
                    .state
                    .active_tab
                    .get()
                    .min(tab_items.len().saturating_sub(1));
                let pill_y = cy + CAPSULE_PAD;
                let max_pill_right = track_r.x() + track_r.w() - CAPSULE_PAD;
                let mut px = cx + CAPSULE_PAD;

                for (i, (item, &content_w)) in tab_items.iter().zip(&tab_content_ws).enumerate() {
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
                    let actual_content_w = ic_part.as_ref().map_or(0.0, |p| p.2.w + space::XXS) + lbl_m.w;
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

                    // Click switches tab (unfolding Tier 2 if collapsed & switching to a different tab)
                    let state_click = self.state.clone();
                    let user_cb = self.on_tab_change.clone();
                    let was_collapsed = collapsed;
                    let prev_tab = active_tab;
                    ctx.on_click(hit, move || {
                        state_click.active_tab.set(i);
                        state_click.overflow_menu.set(MenuState::default());
                        if was_collapsed && i != prev_tab {
                            state_click.set_collapsed(false);
                        }
                        if let Some(cb) = &user_cb {
                            cb(i);
                        }
                    });
                    // Double-click folds/unfolds Tier 2
                    let fold_on_dbl = self.state.clone();
                    ctx.on_double_click(hit, move || {
                        fold_on_dbl.toggle_collapsed();
                    });
                    if let Some(tip) = &item.tooltip {
                        ctx.tooltip(hit, tip.clone());
                    }

                    px += clamped_pill_w + CAPSULE_TAB_GAP;
                }

                // Keyboard Left/Right navigation on the capsule track
                ctx.focusable(track_edge);
                let nav_state = self.state.clone();
                let nav_cb = self.on_tab_change.clone();
                let tab_count = tab_items.len();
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
                    let next = (nav_state.active_tab.get() as isize + delta)
                        .rem_euclid(tab_count as isize) as usize;
                    nav_state.select_tab(next);
                    if let Some(cb) = &nav_cb {
                        cb(next);
                    }
                });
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

fn measure_capsule_tab_content(item: &TabItem) -> f32 {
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
