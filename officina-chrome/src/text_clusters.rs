//! `FontCluster` & `ParagraphCluster` — shared typography & paragraph formatting
//! clusters (`docs/spec/officina-ui.md` §5.1).
//!
//! Designed to drop cleanly into a `40 px` Ribbon Tier-2 strip (`28 px` tall)
//! or a `248 px` Inspector row (`24 px` compact), emitting generic [`FontAction`]
//! and [`ParagraphAction`] callbacks without coupling to any document engine.

use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use pergola::reactive::Mutable;
use pergola::text_edit::TextEdit;
use pergola::theme::{size, space};
use pergola::view::{Ctx, View, Widget};
use pergola::widgets::{
    phosphor, ColorSwatch, ColorWell, MenuButton, MenuItem, MenuState, SegmentItem, Segmented,
    Stepper,
};
use pergola::Color;

use crate::drawing_pickers::officina_palette;
use crate::ribbon::RIBBON_CONTROL_H;

/// Curated system font families surfaced by [`FontCluster`].
pub const DEFAULT_FONT_FAMILIES: &[&str] = &[
    "IBM Plex Sans",
    "IBM Plex Serif",
    "IBM Plex Mono",
    "Inter",
    "Georgia",
    "Times New Roman",
    "Courier New",
];

/// Standard line-spacing presets surfaced by [`ParagraphCluster`].
pub const DEFAULT_LINE_SPACINGS: &[f32] = &[1.0, 1.15, 1.5, 2.0];

/// Read-only snapshot of current character formatting shown by [`FontCluster`].
#[derive(Debug, Clone, PartialEq)]
pub struct FontFormat {
    pub family: String,
    pub size: f64,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub text_color: Option<Color>,
    pub highlight_color: Option<Color>,
}

impl Default for FontFormat {
    fn default() -> Self {
        Self {
            family: "IBM Plex Sans".into(),
            size: 11.0,
            bold: false,
            italic: false,
            underline: false,
            strikethrough: false,
            text_color: None,
            highlight_color: None,
        }
    }
}

/// Generic actions emitted by [`FontCluster`].
#[derive(Debug, Clone, PartialEq)]
pub enum FontAction {
    SetFamily(String),
    SetSize(f64),
    ToggleBold(bool),
    ToggleItalic(bool),
    ToggleUnderline(bool),
    ToggleStrikethrough(bool),
    ApplyTextColor(Option<Color>),
    ApplyHighlightColor(Option<Color>),
}

/// Persistent interactive popup/edit state for [`FontCluster`].
#[derive(Clone)]
pub struct FontClusterState {
    pub family_menu: Mutable<MenuState>,
    pub size_edit: Mutable<TextEdit>,
    pub size_editing: Mutable<bool>,
    pub text_color_menu: Mutable<MenuState>,
    pub highlight_menu: Mutable<MenuState>,
}

impl FontClusterState {
    pub fn new() -> Self {
        Self {
            family_menu: Mutable::new(MenuState::default()),
            size_edit: Mutable::new(TextEdit::new("11")),
            size_editing: Mutable::new(false),
            text_color_menu: Mutable::new(MenuState::default()),
            highlight_menu: Mutable::new(MenuState::default()),
        }
    }

    pub fn with_dirty(dirty: Arc<AtomicBool>) -> Self {
        Self {
            family_menu: Mutable::with_dirty(MenuState::default(), dirty.clone()),
            size_edit: Mutable::with_dirty(TextEdit::new("11"), dirty.clone()),
            size_editing: Mutable::with_dirty(false, dirty.clone()),
            text_color_menu: Mutable::with_dirty(MenuState::default(), dirty.clone()),
            highlight_menu: Mutable::with_dirty(MenuState::default(), dirty),
        }
    }
}

impl Default for FontClusterState {
    fn default() -> Self {
        Self::new()
    }
}

/// Shared Ribbon/Inspector font cluster:
/// Font Family `MenuButton` + Size `Stepper` + `B I U S` `Segmented::multi` +
/// Text Color `ColorWell` + optional Highlight `ColorWell`.
pub struct FontCluster {
    pub format: FontFormat,
    pub state: FontClusterState,
    pub families: Vec<String>,
    pub palette: Vec<ColorSwatch>,
    pub x: f32,
    pub y: f32,
    pub height: f32,
    pub family_width: f32,
    pub size_width: f32,
    pub show_family: bool,
    pub show_strikethrough: bool,
    pub show_highlight: bool,
    pub enabled: bool,
    on_action: Rc<dyn Fn(FontAction)>,
}

impl FontCluster {
    pub fn new(
        format: FontFormat,
        state: FontClusterState,
        on_action: impl Fn(FontAction) + 'static,
    ) -> Self {
        Self {
            format,
            state,
            families: DEFAULT_FONT_FAMILIES.iter().map(|s| (*s).to_string()).collect(),
            palette: officina_palette(),
            x: 0.0,
            y: 0.0,
            height: RIBBON_CONTROL_H,
            family_width: 112.0,
            size_width: 68.0,
            show_family: true,
            show_strikethrough: true,
            show_highlight: true,
            enabled: true,
            on_action: Rc::new(on_action),
        }
    }

    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.x = x;
        self.y = y;
        self
    }

    pub fn height(mut self, h: f32) -> Self {
        self.height = h.max(20.0);
        self
    }

    pub fn compact(mut self) -> Self {
        self.height = size::button_height_compact();
        self
    }

    pub fn families(mut self, families: Vec<String>) -> Self {
        if !families.is_empty() {
            self.families = families;
        }
        self
    }

    pub fn palette(mut self, swatches: Vec<ColorSwatch>) -> Self {
        if !swatches.is_empty() {
            self.palette = swatches;
        }
        self
    }

    pub fn family_width(mut self, w: f32) -> Self {
        self.family_width = w.max(72.0);
        self
    }

    pub fn show_family(mut self, on: bool) -> Self {
        self.show_family = on;
        self
    }

    pub fn show_strikethrough(mut self, on: bool) -> Self {
        self.show_strikethrough = on;
        self
    }

    pub fn show_highlight(mut self, on: bool) -> Self {
        self.show_highlight = on;
        self
    }

    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    fn is_compact(&self) -> bool {
        self.height <= size::button_height_compact() + 1.0
    }

    fn icon_size(&self) -> f32 {
        if self.is_compact() { 14.0 } else { 16.0 }
    }

    fn style_seg_width(&self) -> f32 {
        let count = if self.show_strikethrough { 4 } else { 3 };
        let each = if self.is_compact() { 24.0 } else { 26.0 };
        count as f32 * each + 4.0
    }

    fn color_well_width(&self) -> f32 {
        let w = ColorWell::split(
            phosphor::TEXT_A_UNDERLINE,
            self.format.text_color,
            self.state.text_color_menu.clone(),
            Vec::new(),
            || {},
            |_| {},
        )
        .icon_size(self.icon_size());
        let w = if self.is_compact() { w.compact() } else { w };
        w.natural_size().w
    }

    /// Exact horizontal footprint of this cluster so it fits into a [`crate::RibbonGroup`].
    pub fn natural_width(&self) -> f32 {
        let gap = space::XXS;
        let mut total = 0.0;
        let mut parts = 0usize;
        if self.show_family {
            total += self.family_width;
            parts += 1;
        }
        total += self.size_width;
        parts += 1;
        total += self.style_seg_width();
        parts += 1;
        let well_w = self.color_well_width();
        total += well_w;
        parts += 1;
        if self.show_highlight {
            total += well_w;
            parts += 1;
        }
        total + gap * parts.saturating_sub(1) as f32
    }
}

impl View for FontCluster {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let gap = space::XXS;
        let mut x = self.x;
        let y = self.y;
        let h = self.height;
        let icon_sz = self.icon_size();

        // 1. Font Family MenuButton (label truncated to strictly fit `family_width`)
        if self.show_family {
            let items: Vec<MenuItem> = self
                .families
                .iter()
                .map(|fam| {
                    MenuItem::new(fam.clone()).radio(fam.eq_ignore_ascii_case(&self.format.family))
                })
                .collect();
            let families = self.families.clone();
            let cb = self.on_action.clone();
            let raw_label = if self.format.family.is_empty() {
                "Font".to_string()
            } else {
                self.format.family.clone()
            };
            let display_label = truncate_menu_label(&raw_label, self.family_width, h);
            let tooltip = if display_label != raw_label {
                format!("Font Family: {raw_label}")
            } else {
                "Font Family".to_string()
            };
            let mb = MenuButton::new(display_label, self.state.family_menu.clone(), items, move |idx| {
                if let Some(fam) = families.get(idx) {
                    cb(FontAction::SetFamily(fam.clone()));
                }
            })
            .at(x, y)
            .width(self.family_width)
            .height(h)
            .max_height(220.0)
            .enabled(self.enabled)
            .tooltip(tooltip);
            mb.render(ctx);
            x += self.family_width + gap;
        }

        // 2. Font Size Stepper (compact & editable)
        let cb_size = self.on_action.clone();
        let safe_size = if self.format.size.is_finite() {
            self.format.size.clamp(6.0, 144.0)
        } else {
            11.0
        };
        Stepper::stateless(safe_size, 6.0, 144.0, 1.0, move |v| {
            cb_size(FontAction::SetSize(v));
        })
        .at(x, y)
        .width(self.size_width)
        .height(h)
        .precision(0)
        .editable(self.state.size_edit.clone(), self.state.size_editing.clone())
        .enabled(self.enabled)
        .tooltip("Font Size")
        .render(ctx);
        x += self.size_width + gap;

        // 3. B | I | U | S multi-Segmented toggle group
        let mut seg_items = vec![
            SegmentItem::icon(phosphor::TEXT_B)
                .tooltip("Bold  Ctrl+B")
                .active(self.format.bold),
            SegmentItem::icon(phosphor::TEXT_ITALIC)
                .tooltip("Italic  Ctrl+I")
                .active(self.format.italic),
            SegmentItem::icon(phosphor::TEXT_UNDERLINE)
                .tooltip("Underline  Ctrl+U")
                .active(self.format.underline),
        ];
        if self.show_strikethrough {
            seg_items.push(
                SegmentItem::icon(phosphor::TEXT_STRIKETHROUGH)
                    .tooltip("Strikethrough")
                    .active(self.format.strikethrough),
            );
        }
        let seg_w = self.style_seg_width();
        let cb_seg = self.on_action.clone();
        Segmented::multi(seg_items)
            .at(x, y)
            .width(seg_w)
            .height(h)
            .icon_size(icon_sz)
            .enabled(self.enabled)
            .on_toggle(move |idx, next| match idx {
                0 => cb_seg(FontAction::ToggleBold(next)),
                1 => cb_seg(FontAction::ToggleItalic(next)),
                2 => cb_seg(FontAction::ToggleUnderline(next)),
                3 => cb_seg(FontAction::ToggleStrikethrough(next)),
                _ => {}
            })
            .render(ctx);
        x += seg_w + gap;

        // 4. Text Color ColorWell (split icon + bottom color bar)
        let cur_tc = self.format.text_color;
        let cb_tc_primary = self.on_action.clone();
        let cb_tc_pick = self.on_action.clone();
        let mut tc_well = ColorWell::split(
            phosphor::TEXT_A_UNDERLINE,
            cur_tc,
            self.state.text_color_menu.clone(),
            self.palette.clone(),
            move || cb_tc_primary(FontAction::ApplyTextColor(cur_tc)),
            move |c| cb_tc_pick(FontAction::ApplyTextColor(c)),
        )
        .at(x, y)
        .icon_size(icon_sz)
        .enabled(self.enabled)
        .tooltip("Text Color");
        if self.is_compact() {
            tc_well = tc_well.compact();
        }
        let well_w = tc_well.natural_size().w;
        tc_well.render(ctx);
        x += well_w + gap;

        // 5. Optional Highlight / Fill ColorWell
        if self.show_highlight {
            let cur_hl = self.format.highlight_color;
            let cb_hl_primary = self.on_action.clone();
            let cb_hl_pick = self.on_action.clone();
            let mut hl_well = ColorWell::split(
                phosphor::HIGHLIGHTER,
                cur_hl,
                self.state.highlight_menu.clone(),
                self.palette.clone(),
                move || cb_hl_primary(FontAction::ApplyHighlightColor(cur_hl)),
                move |c| cb_hl_pick(FontAction::ApplyHighlightColor(c)),
            )
            .at(x, y)
            .icon_size(icon_sz)
            .enabled(self.enabled)
            .tooltip("Highlight Color");
            if self.is_compact() {
                hl_well = hl_well.compact();
            }
            hl_well.render(ctx);
        }
    }
}

/// Truncates `label` with an ellipsis so a `MenuButton` of height `h` fits
/// strictly inside `max_w` without expanding past `family_width`.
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

/// Horizontal text alignment options for [`ParagraphCluster`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextAlign {
    #[default]
    Left,
    Center,
    Right,
    Justify,
}

impl TextAlign {
    pub fn index(self) -> usize {
        match self {
            Self::Left => 0,
            Self::Center => 1,
            Self::Right => 2,
            Self::Justify => 3,
        }
    }

    pub fn from_index(i: usize) -> Self {
        match i {
            1 => Self::Center,
            2 => Self::Right,
            3 => Self::Justify,
            _ => Self::Left,
        }
    }
}

/// List style active on the current paragraph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ListKind {
    #[default]
    None,
    Bullet,
    Numbered,
}

/// Read-only snapshot of paragraph formatting shown by [`ParagraphCluster`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParagraphFormat {
    pub align: TextAlign,
    pub list: ListKind,
    pub line_spacing: f32,
}

impl Default for ParagraphFormat {
    fn default() -> Self {
        Self {
            align: TextAlign::Left,
            list: ListKind::None,
            line_spacing: 1.15,
        }
    }
}

/// Generic actions emitted by [`ParagraphCluster`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ParagraphAction {
    SetAlign(TextAlign),
    ToggleBulletList,
    ToggleNumberedList,
    SetLineSpacing(f32),
    Indent,
    Outdent,
}

/// Persistent interactive menu state for [`ParagraphCluster`].
#[derive(Clone)]
pub struct ParagraphClusterState {
    pub spacing_menu: Mutable<MenuState>,
}

impl ParagraphClusterState {
    pub fn new() -> Self {
        Self {
            spacing_menu: Mutable::new(MenuState::default()),
        }
    }

    pub fn with_dirty(dirty: Arc<AtomicBool>) -> Self {
        Self {
            spacing_menu: Mutable::with_dirty(MenuState::default(), dirty),
        }
    }
}

impl Default for ParagraphClusterState {
    fn default() -> Self {
        Self::new()
    }
}

/// Shared Ribbon/Inspector paragraph cluster:
/// Align Left/Center/Right/Justify icon `Segmented` + Bullet/Numbered list icons
/// + Line-spacing / Indent menu.
pub struct ParagraphCluster {
    pub format: ParagraphFormat,
    pub state: ParagraphClusterState,
    pub x: f32,
    pub y: f32,
    pub height: f32,
    pub show_justify: bool,
    pub show_lists: bool,
    pub show_spacing_indent: bool,
    pub enabled: bool,
    on_action: Rc<dyn Fn(ParagraphAction)>,
}

impl ParagraphCluster {
    pub fn new(
        format: ParagraphFormat,
        state: ParagraphClusterState,
        on_action: impl Fn(ParagraphAction) + 'static,
    ) -> Self {
        Self {
            format,
            state,
            x: 0.0,
            y: 0.0,
            height: RIBBON_CONTROL_H,
            show_justify: true,
            show_lists: true,
            show_spacing_indent: true,
            enabled: true,
            on_action: Rc::new(on_action),
        }
    }

    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.x = x;
        self.y = y;
        self
    }

    pub fn height(mut self, h: f32) -> Self {
        self.height = h.max(20.0);
        self
    }

    pub fn compact(mut self) -> Self {
        self.height = size::button_height_compact();
        self
    }

    pub fn show_justify(mut self, on: bool) -> Self {
        self.show_justify = on;
        self
    }

    pub fn show_lists(mut self, on: bool) -> Self {
        self.show_lists = on;
        self
    }

    pub fn show_spacing_indent(mut self, on: bool) -> Self {
        self.show_spacing_indent = on;
        self
    }

    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    fn is_compact(&self) -> bool {
        self.height <= size::button_height_compact() + 1.0
    }

    fn icon_size(&self) -> f32 {
        if self.is_compact() { 14.0 } else { 16.0 }
    }

    fn align_seg_width(&self) -> f32 {
        let count = if self.show_justify { 4 } else { 3 };
        let each = if self.is_compact() { 24.0 } else { 26.0 };
        count as f32 * each + 4.0
    }

    /// Exact horizontal footprint of this cluster so it fits into a [`crate::RibbonGroup`].
    pub fn natural_width(&self) -> f32 {
        let gap = space::XXS;
        let btn_w = self.height;
        let mut total = self.align_seg_width();
        let mut parts = 1usize;
        if self.show_lists {
            total += btn_w * 2.0;
            parts += 2;
        }
        if self.show_spacing_indent {
            total += btn_w;
            parts += 1;
        }
        total + gap * parts.saturating_sub(1) as f32
    }
}

impl View for ParagraphCluster {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let gap = space::XXS;
        let mut x = self.x;
        let y = self.y;
        let h = self.height;
        let icon_sz = self.icon_size();

        // 1. Align radio Segmented
        let mut align_items = vec![
            SegmentItem::icon(phosphor::TEXT_ALIGN_LEFT).tooltip("Align Left"),
            SegmentItem::icon(phosphor::TEXT_ALIGN_CENTER).tooltip("Align Center"),
            SegmentItem::icon(phosphor::TEXT_ALIGN_RIGHT).tooltip("Align Right"),
        ];
        if self.show_justify {
            align_items.push(SegmentItem::icon(phosphor::TEXT_ALIGN_JUSTIFY).tooltip("Justify"));
        }
        let align_idx = self.format.align.index().min(align_items.len() - 1);
        let align_w = self.align_seg_width();
        let cb_align = self.on_action.clone();
        Segmented::items(Mutable::new(align_idx), align_items)
            .at(x, y)
            .width(align_w)
            .height(h)
            .icon_size(icon_sz)
            .enabled(self.enabled)
            .on_change(move |i| cb_align(ParagraphAction::SetAlign(TextAlign::from_index(i))))
            .render(ctx);
        x += align_w + gap;

        // 2. Bullet & Numbered list icon toggles
        if self.show_lists {
            let cb_bul = self.on_action.clone();
            // Multi-select Segmented pairs Bullet and Numbered list icon toggles cleanly.
            let list_w = h * 2.0 + gap;
            Segmented::multi(vec![
                SegmentItem::icon(phosphor::LIST_BULLETS)
                    .tooltip("Bulleted List")
                    .active(self.format.list == ListKind::Bullet),
                SegmentItem::icon(phosphor::LIST_NUMBERS)
                    .tooltip("Numbered List")
                    .active(self.format.list == ListKind::Numbered),
            ])
            .at(x, y)
            .width(list_w)
            .height(h)
            .icon_size(icon_sz)
            .enabled(self.enabled)
            .on_toggle(move |idx, _| match idx {
                0 => cb_bul(ParagraphAction::ToggleBulletList),
                1 => cb_bul(ParagraphAction::ToggleNumberedList),
                _ => {}
            })
            .render(ctx);
            x += list_w + gap;
        }

        // 3. Line Spacing & Indent MenuButton
        if self.show_spacing_indent {
            let mut items: Vec<MenuItem> = DEFAULT_LINE_SPACINGS
                .iter()
                .map(|&sp| {
                    MenuItem::new(format!("Line Spacing {sp:.2}×"))
                        .radio((self.format.line_spacing - sp).abs() < 0.02)
                })
                .collect();
            let indent_idx = items.len();
            items.push(MenuItem::new("Increase Indent").separated());
            items.push(MenuItem::new("Decrease Indent"));

            let cb_menu = self.on_action.clone();
            MenuButton::new(
                "Line Spacing & Indent",
                self.state.spacing_menu.clone(),
                items,
                move |idx| {
                    if let Some(&sp) = DEFAULT_LINE_SPACINGS.get(idx) {
                        cb_menu(ParagraphAction::SetLineSpacing(sp));
                    } else if idx == indent_idx {
                        cb_menu(ParagraphAction::Indent);
                    } else if idx == indent_idx + 1 {
                        cb_menu(ParagraphAction::Outdent);
                    }
                },
            )
            .icon(phosphor::ARROWS_VERTICAL, icon_sz, None)
            .at(x, y)
            .width(h)
            .height(h)
            .enabled(self.enabled)
            .tooltip("Line Spacing & Indent")
            .render(ctx);
        }
    }
}
