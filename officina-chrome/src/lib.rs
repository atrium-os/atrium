//! # `officina-chrome` — Shared Officina UI Chrome
//!
//! Shared desktop UI components for all four Officina apps (`atrium-write`,
//! `atrium-sheets`, `atrium-slides`, `atrium-diagram`) per
//! `docs/spec/officina-ui.md` §5.
//!
//! ## Hard Dependency Boundary
//! Depends **strictly** on `pergola` and `officina-core` — zero format parsers,
//! zero XML/SVG/image/ZIP crates.
//!
//! ## Modules
//! - [`ribbon`]: [`OfficinaRibbon`] (`72 px` compact 2-tier ribbon, foldable to `32 px`, priority overflow).
//! - [`text_clusters`]: [`FontCluster`] & [`ParagraphCluster`].
//! - [`drawing_pickers`]: [`officina_palette`], [`FillStrokePopover`], [`FillStrokePanel`],
//!   [`StrokeWeightPicker`], [`DashPatternPicker`], [`ArrowheadPicker`],
//!   [`AlignDistributeGrid`], and [`BorderZonePicker`].
//! - [`galleries`]: [`GridSizePicker`], [`GridSizePopover`], and [`ThemePaletteCard`].
//! - [`status_bar`]: [`ZoomStatusBar`] (`28 px` / `26 px` compact, `Side::Above` zoom menu).
//! - [`command_palette`]: [`CommandPalette`] (`Ctrl+Shift+P` fuzzy command overlay).
//! - [`inspector`]: [`InspectorTabs`] / [`InspectorShell`] and [`InspectorSection`].

pub mod command_palette;
pub mod drawing_pickers;
pub mod galleries;
pub mod inspector;
pub mod ribbon;
pub mod status_bar;
pub mod text_clusters;

pub use command_palette::{
    fuzzy_score, CommandPalette, CommandPaletteState, PaletteEntry, DEFAULT_MAX_VISIBLE,
    MAX_QUERY_CHARS,
};
pub use drawing_pickers::{
    draw_cached_arrowhead_preview, officina_palette, AlignAction, AlignDistributeGrid, ArrowEnd,
    ArrowheadKind, ArrowheadPicker, BorderPreset, BorderZonePicker, DashPatternPicker, DashStyle,
    FillMode, FillStrokePanel, FillStrokePopover, FillStrokeState, StrokeWeightPicker,
    DEFAULT_STROKE_WEIGHTS,
};
pub use galleries::{
    officina_theme_presets, GridSizePicker, GridSizePopover, GridSizeState, ThemeCardVariant,
    ThemePaletteCard, ThemePaletteSpec, GRID_CELL_GAP, GRID_CELL_SIZE, THEME_CHIP_H,
};
pub use inspector::{
    InspectorSection, InspectorShell, InspectorState, InspectorTab, InspectorTabs,
    INSPECTOR_HEADER_H, INSPECTOR_WIDTH,
};
pub use ribbon::{
    fit_ribbon_groups, AppMark, OfficinaRibbon, PrimaryCta, QuickAccessAction, QuickAccessBar,
    RibbonControl, RibbonGroup, RibbonOverflowItem, RibbonState, RibbonTab, RIBBON_COLLAPSED_H,
    RIBBON_CONTROL_H, RIBBON_EXPANDED_H, RIBBON_TIER1_H, RIBBON_TIER2_H,
};
pub use status_bar::{
    StatusToggle, ZoomAction, ZoomState, ZoomStatusBar, DEFAULT_ZOOM_PRESETS,
    STATUS_BAR_COMPACT_H, STATUS_BAR_H,
};
pub use text_clusters::{
    FontAction, FontCluster, FontClusterState, FontFormat, ListKind, ParagraphAction,
    ParagraphCluster, ParagraphClusterState, ParagraphFormat, TextAlign, DEFAULT_FONT_FAMILIES,
    DEFAULT_LINE_SPACINGS,
};
