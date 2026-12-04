//! # `officina-chrome` — Shared Officina UI Chrome
//!
//! Shared desktop UI components for all four Officina apps (`atrium-write`,
//! `atrium-sheets`, `atrium-slides`, `atrium-diagram`) per
//! `docs/spec/officina-ui.md` §5.
//!
//! Generic OS-wide desktop chrome (`AppMark`, `HeaderBar`, `CapsuleTabs`,
//! `QuickAccessBar`, `PrimaryCta`, `InspectorShell`, `StatusBar`,
//! `ZoomStatusBar`, `CommandPalette`) is owned by [`atrium_chrome`] and
//! re-exported here for 100% backward compatibility.
//!
//! ## Hard Dependency Boundary
//! Depends **strictly** on `atrium-chrome`, `pergola`, and `officina-core` —
//! zero format parsers, zero XML/SVG/image/ZIP crates.
//!
//! ## Modules
//! - [`ribbon`]: [`OfficinaRibbon`] (`72 px` compact 2-tier ribbon, foldable to `32 px`, priority overflow).
//! - [`text_clusters`]: [`FontCluster`] & [`ParagraphCluster`].
//! - [`drawing_pickers`]: [`officina_palette`], [`FillStrokePopover`], [`FillStrokePanel`],
//!   [`StrokeWeightPicker`], [`DashPatternPicker`], [`ArrowheadPicker`],
//!   [`AlignDistributeGrid`], and [`BorderZonePicker`].
//! - [`galleries`]: [`GridSizePicker`], [`GridSizePopover`], and [`ThemePaletteCard`].
//! - [`status_bar`]: re-exported [`StatusBar`] & [`ZoomStatusBar`] (`28 px` / `26 px` compact).
//! - [`command_palette`]: re-exported [`CommandPalette`] (`Ctrl+Shift+P` fuzzy command overlay).
//! - [`inspector`]: re-exported [`InspectorShell`] / [`InspectorTabs`] and [`InspectorSection`].

pub mod command_palette;
pub mod drawing_pickers;
pub mod galleries;
pub mod inspector;
pub mod ribbon;
pub mod status_bar;
pub mod text_clusters;

pub use atrium_chrome::header::{
    AppMark, CapsuleTab, CapsuleTabs, HeaderBar, PrimaryCta, QuickAccessAction, QuickAccessBar,
    QuickAction, HEADER_BAR_COMPACT_H, HEADER_BAR_H,
};
pub use command_palette::{
    fuzzy_score, palette_trigger_hit, CommandPalette, CommandPaletteState, PaletteEntry,
    DEFAULT_MAX_VISIBLE, MAX_QUERY_CHARS,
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
    fit_ribbon_groups, OfficinaRibbon, QuickAccessHistoryExt, RibbonControl, RibbonGroup,
    RibbonOverflowItem, RibbonState, RibbonTab, RIBBON_COLLAPSED_H, RIBBON_CONTROL_H,
    RIBBON_EXPANDED_H, RIBBON_TIER1_H, RIBBON_TIER2_H,
};
pub use status_bar::{
    StatusBar, StatusToggle, ZoomAction, ZoomState, ZoomStatusBar, DEFAULT_ZOOM_PRESETS,
    STATUS_BAR_COMPACT_H, STATUS_BAR_H,
};
pub use text_clusters::{
    FontAction, FontCluster, FontClusterState, FontFormat, ListKind, ParagraphAction,
    ParagraphCluster, ParagraphClusterState, ParagraphFormat, TextAlign, DEFAULT_FONT_FAMILIES,
    DEFAULT_LINE_SPACINGS,
};
