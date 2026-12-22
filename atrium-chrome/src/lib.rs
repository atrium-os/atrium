//! # `atrium-chrome` — Shared Atrium Desktop App Chrome
//!
//! OS-wide Atrium Signature chrome widgets shared by every Atrium GUI
//! application (both single-tier desktop apps such as PDF, Calendar, Mail,
//! Files, Media Player, Settings, and Navigator, and 2-tier authoring suites
//! via `officina-chrome`).
//!
//! ## Hard Dependency Boundary
//! Depends **strictly** on `pergola` (and its underlying `fresco-client` /
//! `fresco-protocol` crates for raw-Fresco [`draw_raw_app_mark`]) — zero
//! `officina-core`, zero format parsers, zero network/IPC crates.
//!
//! ## Modules
//! - [`header`]: [`AppMark`], [`draw_raw_app_mark`], [`CapsuleTab`], [`CapsuleTabs`], [`QuickAction`]
//!   (alias [`QuickAccessAction`]), [`QuickAccessBar`], [`PrimaryCta`], and
//!   [`HeaderBar`] (`38 px` default / `36 px` compact single-tier desktop
//!   header).
//! - [`inspector`]: [`InspectorShell`] (alias [`InspectorTabs`]),
//!   [`InspectorState`], [`InspectorTab`], and [`InspectorSection`].
//! - [`status_bar`]: [`StatusBar`] (quiet left/right status bar for non-zoom
//!   apps), [`ZoomStatusBar`], [`ZoomState`], [`ZoomAction`], and
//!   [`StatusToggle`].
//! - [`command_palette`]: [`CommandPalette`], [`CommandPaletteState`],
//!   [`PaletteEntry`], [`palette_trigger_hit`], and [`fuzzy_score`].
//! - [`wizard`]: [`StepRail`], [`StepRailState`], [`StepItem`], [`StepState`],
//!   [`HardwareCheckRow`], [`HardwareStatus`], [`PartitionBar`],
//!   [`PartitionSegment`], [`PartitionKind`], [`PartitionResizeConfig`],
//!   [`RecoveryKeyCard`], [`RecoveryKeyCardState`], and [`RecoveryConfirmMode`].

pub mod command_palette;
pub mod header;
pub mod inspector;
pub mod status_bar;
pub mod wizard;

pub use command_palette::{
    fuzzy_score, palette_trigger_hit, CommandPalette, CommandPaletteState, PaletteEntry,
    DEFAULT_MAX_VISIBLE, MAX_QUERY_CHARS,
};
pub use header::{
    draw_raw_app_mark, render_palette_trigger, truncate_to_width, AppMark, CapsuleTab, CapsuleTabs,
    HeaderBar, PrimaryCta, QuickAccessAction, QuickAccessBar, QuickAction, APP_MARK_BAR_W,
    APP_MARK_RADIUS, APP_MARK_SIZE, CAPSULE_H, CAPSULE_MIN_GAP, HEADER_BAR_COMPACT_H,
    HEADER_BAR_H, HEADER_BTN_GAP, HEADER_BTN_SIZE, SEARCH_PILL_W,
};
pub use inspector::{
    InspectorSection, InspectorShell, InspectorState, InspectorTab, InspectorTabs,
    INSPECTOR_HEADER_H, INSPECTOR_WIDTH,
};
pub use status_bar::{
    StatusBar, StatusToggle, ZoomAction, ZoomState, ZoomStatusBar, DEFAULT_ZOOM_PRESETS,
    STATUS_BAR_COMPACT_H, STATUS_BAR_H,
};
pub use wizard::{
    compute_segment_widths, format_bytes_binary, is_valid_crockford_6x5, normalize_crockford,
    split_recovery_groups, HardwareCheckRow, HardwareStatus, PartitionBar, PartitionKind,
    PartitionResizeConfig, PartitionSegment, RecoveryConfirmMode, RecoveryKeyCard,
    RecoveryKeyCardState, StepItem, StepRail, StepRailState, StepState, HARDWARE_ROW_H,
    PARTITION_BAR_H, PARTITION_MIN_SLIVER_PX, STEP_RAIL_COMPACT_WIDTH, STEP_RAIL_ROW_H,
    STEP_RAIL_WIDTH,
};

/// Whether `c` is a bidirectional control (U+061C, U+200E-200F,
/// U+202A-202E, U+2066-2069). Names from elsewhere drop them before they
/// are shown, so `evil\u{202E}txt.exe` can't read as another name.
pub fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// `s` as a terminal may show it: control characters as `^X` or
/// `\u{..}`, bidirectional controls as `\u{..}`, newlines and tabs kept.
/// For command lines that print what someone else wrote (notes, cards).
pub fn visible(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' | '\t' => out.push(c),
            c if u32::from(c) < 0x20 => {
                out.push('^');
                out.push(char::from_u32(u32::from(c) + 0x40).unwrap_or('?'));
            }
            c if c.is_control() || is_bidi_control(c) => out.push_str(&format!("\\u{{{:x}}}", u32::from(c))),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod bidi_tests {
    #[test]
    fn bidi_controls() {
        for c in ['\u{202E}', '\u{2066}', '\u{2069}', '\u{200F}', '\u{061C}'] {
            assert!(super::is_bidi_control(c), "{c:?}");
        }
        for c in ['a', 'é', '\u{2070}', '\u{202F}', 'ש'] {
            assert!(!super::is_bidi_control(c), "{c:?}");
        }
        assert_eq!(super::visible("a\x1b[2Jb\u{202E}c\u{85}\n"), "a^[[2Jb\\u{202e}c\\u{85}\n");
    }
}
