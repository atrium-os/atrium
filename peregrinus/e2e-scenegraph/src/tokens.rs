//! Canonical Atrium Light & Dark `Semantic` token reference, §5/§8/§14/§17
//! visual metrics, IEC 61966-2-1 color math, WCAG 2.2 contrast ratios, and
//! live parity verification against `pergola/src/theme/tokens.rs` and
//! `pergola/src/color.rs`.

use std::collections::HashMap;

/// Live source of `pergola/src/theme/tokens.rs` checked at test time so token
/// drift fails immediately without pulling 110 extra crates into `Cargo.lock`.
pub const PERGOLA_TOKENS_SRC: &str =
    include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../pergola/src/theme/tokens.rs"));

/// Live source of `pergola/src/color.rs` checked for exact IEC 61966-2-1 constants.
pub const PERGOLA_COLOR_SRC: &str =
    include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../pergola/src/color.rs"));

/// Legacy Windows 10/11 tech-blue explicitly banned by `atrium-visual-language.md` §1.
pub const FORBIDDEN_WIN_BLUE_SRGB: [u8; 4] = [0x00, 0x78, 0xD7, 0xFF];

/// Canonical §5 shape radii (logical px).
pub mod radius {
    pub const XS: f32 = 4.0;
    pub const SM: f32 = 6.0;
    pub const MD: f32 = 8.0;
    pub const TILE: f32 = 10.0;
    pub const LG: f32 = 12.0;
    pub const XL: f32 = 16.0;
    pub const PILL: f32 = 9999.0;
}

/// Canonical §8 & §17 control and chrome metrics (logical px).
pub mod metrics {
    pub const STROKE_DEFAULT: f32 = 1.0;
    pub const BUTTON_HEIGHT_DEFAULT: f32 = 32.0;
    pub const BUTTON_HEIGHT_COMPACT: f32 = 24.0;
    pub const BUTTON_HEIGHT_LARGE: f32 = 40.0;
    pub const INPUT_HEIGHT_DEFAULT: f32 = 32.0;
    pub const LIST_ROW_DEFAULT: f32 = 32.0;
    pub const LIST_ROW_DENSE: f32 = 24.0;
    pub const MENU_ITEM_HEIGHT: f32 = 28.0;
    pub const TOOLBAR_HEIGHT: f32 = 40.0;
    pub const TITLE_BAR_HEIGHT: f32 = 32.0;
    pub const FORUM_BAR_HEIGHT: f32 = 38.0;
    pub const STATUS_BAR_HEIGHT: f32 = 28.0;
    pub const STATUS_BAR_COMPACT: f32 = 26.0;
    pub const SEAM_HEIGHT: f32 = 28.0;
    pub const FOCUS_RING_STROKE_OFFSET: f32 = 1.0;
    pub const FOCUS_RING_HALO_OFFSET: f32 = 3.0;
    pub const CARET_WIDTH: f32 = 1.5;
    pub const SCROLLBAR_REST_WIDTH: f32 = 6.0;
    pub const SCROLLBAR_HOVER_WIDTH: f32 = 10.0;
    pub const MAX_PRIMARY_CTAS_PER_WINDOW: usize = 1;
}

/// Canonical Atrium font aliases (`pergola/src/theme/tokens.rs` §2).
pub mod font_alias {
    pub const SANS: &str = "system-sans";
    pub const MONO: &str = "system-mono";
    pub const ICONS: &str = "system-icons";
}

/// IEC 61966-2-1 sRGB byte to linear `f32` transfer (matches `pergola/src/color.rs`).
pub fn srgb_to_linear(byte: u8) -> f32 {
    let v = f32::from(byte) / 255.0;
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// Convert wire sRGB RGBA8 `[r, g, b, a]` to Fresco linear RGBA `[f32; 4]`
/// (for `RectParams`, `FillPaint::Solid`, and `TextRunInstallPayload`).
pub fn srgb8_to_linear_rgba(rgba: [u8; 4]) -> [f32; 4] {
    [
        srgb_to_linear(rgba[0]),
        srgb_to_linear(rgba[1]),
        srgb_to_linear(rgba[2]),
        f32::from(rgba[3]) / 255.0,
    ]
}

/// Convert wire sRGB RGBA8 `[r, g, b, a]` to Fresco unlinearized sRGB `[f32; 4]`
/// (for `GradientStop`, which stays in sRGB per `peregrinus.md` §12.4).
pub fn srgb8_to_srgb_f32(rgba: [u8; 4]) -> [f32; 4] {
    [
        f32::from(rgba[0]) / 255.0,
        f32::from(rgba[1]) / 255.0,
        f32::from(rgba[2]) / 255.0,
        f32::from(rgba[3]) / 255.0,
    ]
}

/// Parse `#RRGGBB` into `[r, g, b, a]`.
pub fn parse_hex_rgb(hex: &str, alpha_u8: u8) -> Result<[u8; 4], String> {
    let s = hex.strip_prefix('#').ok_or_else(|| format!("missing # in {hex}"))?;
    if !s.is_ascii() || s.len() != 6 {
        return Err(format!("expected 6 ASCII hex digits, got {hex}"));
    }
    let r = u8::from_str_radix(&s[0..2], 16).map_err(|e| format!("bad hex r in {hex}: {e}"))?;
    let g = u8::from_str_radix(&s[2..4], 16).map_err(|e| format!("bad hex g in {hex}: {e}"))?;
    let b = u8::from_str_radix(&s[4..6], 16).map_err(|e| format!("bad hex b in {hex}: {e}"))?;
    Ok([r, g, b, alpha_u8])
}

/// WCAG 2.x relative luminance from linear RGB.
pub fn relative_luminance(linear_rgb: [f32; 3]) -> f32 {
    0.2126 * linear_rgb[0] + 0.7152 * linear_rgb[1] + 0.0722 * linear_rgb[2]
}

/// WCAG 2.x contrast ratio between two opaque sRGB colors (`1.0..=21.0`).
pub fn contrast_ratio_srgb(a: [u8; 4], b: [u8; 4]) -> f32 {
    let la = relative_luminance([
        srgb_to_linear(a[0]),
        srgb_to_linear(a[1]),
        srgb_to_linear(a[2]),
    ]);
    let lb = relative_luminance([
        srgb_to_linear(b[0]),
        srgb_to_linear(b[1]),
        srgb_to_linear(b[2]),
    ]);
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// Check if an `[f32; 4]` matches `expected` within `eps` per channel.
pub fn approx_rgba(actual: [f32; 4], expected: [f32; 4], eps: f32) -> bool {
    (actual[0] - expected[0]).abs() <= eps
        && (actual[1] - expected[1]).abs() <= eps
        && (actual[2] - expected[2]).abs() <= eps
        && (actual[3] - expected[3]).abs() <= eps
}

/// Detect forbidden Windows `#0078D7` tech-blue in sRGB bytes.
pub fn is_forbidden_win_blue_srgb(rgba: [u8; 4]) -> bool {
    rgba[0] == FORBIDDEN_WIN_BLUE_SRGB[0]
        && rgba[1] == FORBIDDEN_WIN_BLUE_SRGB[1]
        && rgba[2] == FORBIDDEN_WIN_BLUE_SRGB[2]
}

/// Detect forbidden Windows `#0078D7` tech-blue in linear `[f32; 4]` (or unlinearized sRGB).
pub fn is_forbidden_win_blue_f32(rgba: [f32; 4]) -> bool {
    let lin = srgb8_to_linear_rgba(FORBIDDEN_WIN_BLUE_SRGB);
    let srgb = srgb8_to_srgb_f32(FORBIDDEN_WIN_BLUE_SRGB);
    let close_lin = (rgba[0] - lin[0]).abs() < 0.015
        && (rgba[1] - lin[1]).abs() < 0.015
        && (rgba[2] - lin[2]).abs() < 0.015;
    let close_srgb = (rgba[0] - srgb[0]).abs() < 0.015
        && (rgba[1] - srgb[1]).abs() < 0.015
        && (rgba[2] - srgb[2]).abs() < 0.015;
    close_lin || close_srgb
}

/// One canonical semantic token entry matching `pergola::theme::tokens::Semantic`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SemanticTokenSpec {
    pub name: &'static str,
    pub light_hex: &'static str,
    pub light_alpha: f32,
    pub light_srgb: [u8; 4],
    pub dark_hex: &'static str,
    pub dark_alpha: f32,
    pub dark_srgb: [u8; 4],
}

impl SemanticTokenSpec {
    pub fn light_linear(&self) -> [f32; 4] {
        [
            srgb_to_linear(self.light_srgb[0]),
            srgb_to_linear(self.light_srgb[1]),
            srgb_to_linear(self.light_srgb[2]),
            self.light_alpha,
        ]
    }

    pub fn dark_linear(&self) -> [f32; 4] {
        [
            srgb_to_linear(self.dark_srgb[0]),
            srgb_to_linear(self.dark_srgb[1]),
            srgb_to_linear(self.dark_srgb[2]),
            self.dark_alpha,
        ]
    }
}

/// All 37 canonical Atrium Light & Dark `Semantic` tokens from `pergola/src/theme/tokens.rs`.
pub const SEMANTIC_TOKENS: &[SemanticTokenSpec] = &[
    SemanticTokenSpec { name: "brand_bg", light_hex: "#E4F2F4", light_alpha: 1.0, light_srgb: [0xE4, 0xF2, 0xF4, 0xFF], dark_hex: "#133036", dark_alpha: 1.0, dark_srgb: [0x13, 0x30, 0x36, 0xFF] },
    SemanticTokenSpec { name: "brand_fg", light_hex: "#076570", light_alpha: 1.0, light_srgb: [0x07, 0x65, 0x70, 0xFF], dark_hex: "#62CDD9", dark_alpha: 1.0, dark_srgb: [0x62, 0xCD, 0xD9, 0xFF] },
    SemanticTokenSpec { name: "brand_border", light_hex: "#B6DCE0", light_alpha: 1.0, light_srgb: [0xB6, 0xDC, 0xE0, 0xFF], dark_hex: "#1F4E56", dark_alpha: 1.0, dark_srgb: [0x1F, 0x4E, 0x56, 0xFF] },
    SemanticTokenSpec { name: "bg_window", light_hex: "#0A808C", light_alpha: 1.0, light_srgb: [0x0A, 0x80, 0x8C, 0xFF], dark_hex: "#0E1114", dark_alpha: 1.0, dark_srgb: [0x0E, 0x11, 0x14, 0xFF] },
    SemanticTokenSpec { name: "bg_canvas", light_hex: "#FAFBFC", light_alpha: 1.0, light_srgb: [0xFA, 0xFB, 0xFC, 0xFF], dark_hex: "#12161A", dark_alpha: 1.0, dark_srgb: [0x12, 0x16, 0x1A, 0xFF] },
    SemanticTokenSpec { name: "bg_surface", light_hex: "#F2F4F6", light_alpha: 1.0, light_srgb: [0xF2, 0xF4, 0xF6, 0xFF], dark_hex: "#181C20", dark_alpha: 1.0, dark_srgb: [0x18, 0x1C, 0x20, 0xFF] },
    SemanticTokenSpec { name: "bg_elevated", light_hex: "#FFFFFF", light_alpha: 1.0, light_srgb: [0xFF, 0xFF, 0xFF, 0xFF], dark_hex: "#22282E", dark_alpha: 1.0, dark_srgb: [0x22, 0x28, 0x2E, 0xFF] },
    SemanticTokenSpec { name: "border_default", light_hex: "#E4E8EC", light_alpha: 1.0, light_srgb: [0xE4, 0xE8, 0xEC, 0xFF], dark_hex: "#2A3137", dark_alpha: 1.0, dark_srgb: [0x2A, 0x31, 0x37, 0xFF] },
    SemanticTokenSpec { name: "border_strong", light_hex: "#CFD5DA", light_alpha: 1.0, light_srgb: [0xCF, 0xD5, 0xDA, 0xFF], dark_hex: "#3F484F", dark_alpha: 1.0, dark_srgb: [0x3F, 0x48, 0x4F, 0xFF] },
    SemanticTokenSpec { name: "border_control", light_hex: "#7C858E", light_alpha: 1.0, light_srgb: [0x7C, 0x85, 0x8E, 0xFF], dark_hex: "#7C858E", dark_alpha: 1.0, dark_srgb: [0x7C, 0x85, 0x8E, 0xFF] },
    SemanticTokenSpec { name: "text_primary", light_hex: "#181C20", light_alpha: 1.0, light_srgb: [0x18, 0x1C, 0x20, 0xFF], dark_hex: "#FAFBFC", dark_alpha: 1.0, dark_srgb: [0xFA, 0xFB, 0xFC, 0xFF] },
    SemanticTokenSpec { name: "text_secondary", light_hex: "#5A636C", light_alpha: 1.0, light_srgb: [0x5A, 0x63, 0x6C, 0xFF], dark_hex: "#A8B0B8", dark_alpha: 1.0, dark_srgb: [0xA8, 0xB0, 0xB8, 0xFF] },
    SemanticTokenSpec { name: "text_tertiary", light_hex: "#7C858E", light_alpha: 1.0, light_srgb: [0x7C, 0x85, 0x8E, 0xFF], dark_hex: "#7C858E", dark_alpha: 1.0, dark_srgb: [0x7C, 0x85, 0x8E, 0xFF] },
    SemanticTokenSpec { name: "text_disabled", light_hex: "#A8B0B8", light_alpha: 1.0, light_srgb: [0xA8, 0xB0, 0xB8, 0xFF], dark_hex: "#5A636C", dark_alpha: 1.0, dark_srgb: [0x5A, 0x63, 0x6C, 0xFF] },
    SemanticTokenSpec { name: "accent_fg", light_hex: "#7B4F1E", light_alpha: 1.0, light_srgb: [0x7B, 0x4F, 0x1E, 0xFF], dark_hex: "#D69E5C", dark_alpha: 1.0, dark_srgb: [0xD6, 0x9E, 0x5C, 0xFF] },
    SemanticTokenSpec { name: "accent_mark", light_hex: "#BD7F3A", light_alpha: 1.0, light_srgb: [0xBD, 0x7F, 0x3A, 0xFF], dark_hex: "#D69E5C", dark_alpha: 1.0, dark_srgb: [0xD6, 0x9E, 0x5C, 0xFF] },
    SemanticTokenSpec { name: "accent_fill", light_hex: "#9E6628", light_alpha: 1.0, light_srgb: [0x9E, 0x66, 0x28, 0xFF], dark_hex: "#9E6628", dark_alpha: 1.0, dark_srgb: [0x9E, 0x66, 0x28, 0xFF] },
    SemanticTokenSpec { name: "accent_fill_hover", light_hex: "#7B4F1E", light_alpha: 1.0, light_srgb: [0x7B, 0x4F, 0x1E, 0xFF], dark_hex: "#7B4F1E", dark_alpha: 1.0, dark_srgb: [0x7B, 0x4F, 0x1E, 0xFF] },
    SemanticTokenSpec { name: "accent_fill_pressed", light_hex: "#4A3212", light_alpha: 1.0, light_srgb: [0x4A, 0x32, 0x12, 0xFF], dark_hex: "#4A3212", dark_alpha: 1.0, dark_srgb: [0x4A, 0x32, 0x12, 0xFF] },
    SemanticTokenSpec { name: "danger_fill", light_hex: "#B23A3A", light_alpha: 1.0, light_srgb: [0xB2, 0x3A, 0x3A, 0xFF], dark_hex: "#B23A3A", dark_alpha: 1.0, dark_srgb: [0xB2, 0x3A, 0x3A, 0xFF] },
    SemanticTokenSpec { name: "accent_bg", light_hex: "#F4DEC0", light_alpha: 1.0, light_srgb: [0xF4, 0xDE, 0xC0, 0xFF], dark_hex: "#4A3212", dark_alpha: 1.0, dark_srgb: [0x4A, 0x32, 0x12, 0xFF] },
    SemanticTokenSpec { name: "accent_strong", light_hex: "#7B4F1E", light_alpha: 1.0, light_srgb: [0x7B, 0x4F, 0x1E, 0xFF], dark_hex: "#E8BE8C", dark_alpha: 1.0, dark_srgb: [0xE8, 0xBE, 0x8C, 0xFF] },
    SemanticTokenSpec { name: "focus_ring", light_hex: "#BD7F3A", light_alpha: 1.0, light_srgb: [0xBD, 0x7F, 0x3A, 0xFF], dark_hex: "#D69E5C", dark_alpha: 1.0, dark_srgb: [0xD6, 0x9E, 0x5C, 0xFF] },
    SemanticTokenSpec { name: "text_on_accent", light_hex: "#FAFBFC", light_alpha: 1.0, light_srgb: [0xFA, 0xFB, 0xFC, 0xFF], dark_hex: "#FAFBFC", dark_alpha: 1.0, dark_srgb: [0xFA, 0xFB, 0xFC, 0xFF] },
    SemanticTokenSpec { name: "terminal_bg", light_hex: "#181C20", light_alpha: 1.0, light_srgb: [0x18, 0x1C, 0x20, 0xFF], dark_hex: "#0E1114", dark_alpha: 1.0, dark_srgb: [0x0E, 0x11, 0x14, 0xFF] },
    SemanticTokenSpec { name: "terminal_text", light_hex: "#E4E8EC", light_alpha: 1.0, light_srgb: [0xE4, 0xE8, 0xEC, 0xFF], dark_hex: "#CFD5DA", dark_alpha: 1.0, dark_srgb: [0xCF, 0xD5, 0xDA, 0xFF] },
    SemanticTokenSpec { name: "scrim", light_hex: "#0E1114", light_alpha: 0.45, light_srgb: [0x0E, 0x11, 0x14, 115], dark_hex: "#040608", dark_alpha: 0.62, dark_srgb: [0x04, 0x06, 0x08, 158] },
    SemanticTokenSpec { name: "state_hover", light_hex: "#181C20", light_alpha: 0.06, light_srgb: [0x18, 0x1C, 0x20, 15], dark_hex: "#FAFBFC", dark_alpha: 0.08, dark_srgb: [0xFA, 0xFB, 0xFC, 20] },
    SemanticTokenSpec { name: "state_pressed", light_hex: "#181C20", light_alpha: 0.10, light_srgb: [0x18, 0x1C, 0x20, 26], dark_hex: "#FAFBFC", dark_alpha: 0.12, dark_srgb: [0xFA, 0xFB, 0xFC, 31] },
    SemanticTokenSpec { name: "selection_bg", light_hex: "#F4DEC0", light_alpha: 1.0, light_srgb: [0xF4, 0xDE, 0xC0, 0xFF], dark_hex: "#4A3212", dark_alpha: 1.0, dark_srgb: [0x4A, 0x32, 0x12, 0xFF] },
    SemanticTokenSpec { name: "selection_idle", light_hex: "#E4E8EC", light_alpha: 1.0, light_srgb: [0xE4, 0xE8, 0xEC, 0xFF], dark_hex: "#2A3137", dark_alpha: 1.0, dark_srgb: [0x2A, 0x31, 0x37, 0xFF] },
    SemanticTokenSpec { name: "bg_inverse", light_hex: "#181C20", light_alpha: 1.0, light_srgb: [0x18, 0x1C, 0x20, 0xFF], dark_hex: "#F2F4F6", dark_alpha: 1.0, dark_srgb: [0xF2, 0xF4, 0xF6, 0xFF] },
    SemanticTokenSpec { name: "text_inverse", light_hex: "#FAFBFC", light_alpha: 1.0, light_srgb: [0xFA, 0xFB, 0xFC, 0xFF], dark_hex: "#181C20", dark_alpha: 1.0, dark_srgb: [0x18, 0x1C, 0x20, 0xFF] },
    SemanticTokenSpec { name: "danger_fg", light_hex: "#962E2E", light_alpha: 1.0, light_srgb: [0x96, 0x2E, 0x2E, 0xFF], dark_hex: "#E58A84", dark_alpha: 1.0, dark_srgb: [0xE5, 0x8A, 0x84, 0xFF] },
    SemanticTokenSpec { name: "warning_fg", light_hex: "#8A5E14", light_alpha: 1.0, light_srgb: [0x8A, 0x5E, 0x14, 0xFF], dark_hex: "#E2B45C", dark_alpha: 1.0, dark_srgb: [0xE2, 0xB4, 0x5C, 0xFF] },
    SemanticTokenSpec { name: "success_fg", light_hex: "#226B43", light_alpha: 1.0, light_srgb: [0x22, 0x6B, 0x43, 0xFF], dark_hex: "#5DBE88", dark_alpha: 1.0, dark_srgb: [0x5D, 0xBE, 0x88, 0xFF] },
    SemanticTokenSpec { name: "info_fg", light_hex: "#3B6690", light_alpha: 1.0, light_srgb: [0x3B, 0x66, 0x90, 0xFF], dark_hex: "#86AEDA", dark_alpha: 1.0, dark_srgb: [0x86, 0xAE, 0xDA, 0xFF] },
];

/// Look up a canonical semantic token by name.
pub fn token(name: &str) -> SemanticTokenSpec {
    SEMANTIC_TOKENS
        .iter()
        .copied()
        .find(|t| t.name == name)
        .unwrap_or_else(|| panic!("unknown canonical token {name:?}"))
}

/// Resolve a `pergola/src/theme/tokens.rs` color expression (`palette::foo()`,
/// `Color::from_hex("#XXXXXX")`, with optional `.with_alpha(N)`) into `(hex, alpha)`.
fn resolve_pergola_color_expr(
    expr: &str,
    palette_map: &HashMap<String, String>,
) -> Result<(String, f32), String> {
    let trimmed = expr.trim().trim_end_matches(',').trim();
    let (base, alpha) = if let Some(idx) = trimmed.find(".with_alpha(") {
        let rest = &trimmed[idx + ".with_alpha(".len()..];
        let end = rest
            .find(')')
            .ok_or_else(|| format!("unterminated with_alpha in {trimmed:?}"))?;
        let a: f32 = rest[..end]
            .trim()
            .parse()
            .map_err(|e| format!("bad alpha in {trimmed:?}: {e}"))?;
        (&trimmed[..idx], a)
    } else {
        (trimmed, 1.0)
    };
    let base = base.trim();
    if let Some(rest) = base.strip_prefix("palette::") {
        let fn_name = rest.trim_end_matches("()").trim();
        let hex = palette_map
            .get(fn_name)
            .ok_or_else(|| format!("unknown palette fn {fn_name:?}"))?;
        Ok((hex.clone(), alpha))
    } else if let Some(rest) = base.strip_prefix("Color::from_hex(\"") {
        let end = rest
            .find('"')
            .ok_or_else(|| format!("unterminated from_hex in {base:?}"))?;
        Ok((rest[..end].to_string(), alpha))
    } else {
        Err(format!("unsupported pergola color expression: {trimmed:?}"))
    }
}

/// Strip Rust `//` line comments and `/* ... */` block comments while
/// respecting double-quoted string literals (`"..."` with `\"` / `\\` escapes),
/// preserving newlines so line-oriented scanners stay intact.
fn strip_rust_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut block_depth = 0usize;

    while i < bytes.len() {
        if block_depth > 0 {
            if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                block_depth += 1;
                i += 2;
            } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                block_depth -= 1;
                out.push(' ');
                i += 2;
            } else {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }

        if in_string {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                if let Some(ch) = src[i..].chars().next() {
                    out.push(ch);
                    i += ch.len_utf8();
                }
                if let Some(ch) = src[i..].chars().next() {
                    out.push(ch);
                    i += ch.len_utf8();
                }
                continue;
            }
            if bytes[i] == b'"' {
                in_string = false;
                out.push('"');
                i += 1;
                continue;
            }
            if let Some(ch) = src[i..].chars().next() {
                out.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
            continue;
        }

        if bytes[i] == b'"' {
            in_string = true;
            out.push('"');
            i += 1;
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            block_depth = 1;
            i += 2;
            continue;
        }
        if let Some(ch) = src[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Extract the body inside balanced braces `{ ... }` starting at `open_brace_idx`
/// in comment-stripped Rust source, skipping double-quoted string literals.
fn extract_brace_body(src: &str, open_brace_idx: usize) -> Result<&str, String> {
    let bytes = src.as_bytes();
    if bytes.get(open_brace_idx) != Some(&b'{') {
        return Err("expected '{'".to_string());
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut i = open_brace_idx;
    while i < bytes.len() {
        let ch = bytes[i];
        if in_string {
            if ch == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if ch == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match ch {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Ok(&src[open_brace_idx + 1..i]);
                }
            }
            _ => {}
        }
        i += 1;
    }
    Err("unbalanced braces in pergola source".to_string())
}

/// Count all `pub fn <name>(&self) -> Color` token methods declared in
/// comment-stripped `impl Semantic` body so an unpinned extra token fails parity.
fn count_semantic_color_methods(sem_body: &str) -> usize {
    let mut count = 0usize;
    let mut rest = sem_body;
    while let Some(idx) = rest.find("pub fn ") {
        let after = &rest[idx + "pub fn ".len()..];
        if let Some(paren) = after.find('(') {
            let ident = after[..paren].trim();
            let valid_ident = !ident.is_empty()
                && ident
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_');
            let sig_tail = &after[paren..];
            if valid_ident {
                if let Some(brace_pos) = sig_tail.find('{') {
                    let sig: String = sig_tail[..brace_pos]
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    if sig == "(&self) -> Color" {
                        count += 1;
                    }
                }
            }
        }
        rest = after;
    }
    count
}

/// Verify live parity between `SEMANTIC_TOKENS` / `radius` / `metrics` /
/// IEC 61966-2-1 constants and the live `pergola/src/theme/tokens.rs` +
/// `pergola/src/color.rs` sources in this repository.
pub fn verify_live_pergola_parity() -> Result<(), String> {
    let tokens_clean = strip_rust_comments(PERGOLA_TOKENS_SRC);
    let color_clean = strip_rust_comments(PERGOLA_COLOR_SRC);

    // 1. Parse `pub mod palette { ... }`.
    let pal_start = tokens_clean
        .find("pub mod palette")
        .ok_or_else(|| "missing pub mod palette in pergola/src/theme/tokens.rs".to_string())?;
    let pal_brace = tokens_clean[pal_start..]
        .find('{')
        .map(|i| pal_start + i)
        .ok_or_else(|| "missing palette brace".to_string())?;
    let pal_body = extract_brace_body(&tokens_clean, pal_brace)?;

    let mut palette_map = HashMap::new();
    for line in pal_body.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("pub fn ") {
            if let Some(name_end) = rest.find("()") {
                let name = rest[..name_end].trim();
                if let Some(hex_start) = rest.find("Color::from_hex(\"") {
                    let h = &rest[hex_start + "Color::from_hex(\"".len()..];
                    if let Some(hex_end) = h.find('"') {
                        palette_map.insert(name.to_string(), h[..hex_end].to_string());
                    }
                }
            }
        }
    }
    if palette_map.len() < 30 {
        return Err(format!(
            "parsed too few palette entries from pergola: {}",
            palette_map.len()
        ));
    }

    // 2. Parse `impl Semantic { ... }`, verify exact method count, and check all 37 tokens.
    let sem_start = tokens_clean
        .find("impl Semantic")
        .ok_or_else(|| "missing impl Semantic in pergola/src/theme/tokens.rs".to_string())?;
    let sem_brace = tokens_clean[sem_start..]
        .find('{')
        .map(|i| sem_start + i)
        .ok_or_else(|| "missing impl Semantic brace".to_string())?;
    let sem_body = extract_brace_body(&tokens_clean, sem_brace)?;

    let actual_method_count = count_semantic_color_methods(sem_body);
    if actual_method_count != SEMANTIC_TOKENS.len() {
        return Err(format!(
            "Semantic token count mismatch: pergola impl Semantic has {actual_method_count} `pub fn <name>(&self) -> Color` methods, expected {}",
            SEMANTIC_TOKENS.len()
        ));
    }

    for spec in SEMANTIC_TOKENS {
        let needle = format!("pub fn {}(&self) -> Color", spec.name);
        let fn_pos = sem_body
            .find(&needle)
            .ok_or_else(|| format!("missing Semantic::{} in pergola tokens.rs", spec.name))?;
        let fn_brace = sem_body[fn_pos..]
            .find('{')
            .map(|i| fn_pos + i)
            .ok_or_else(|| format!("missing body brace for Semantic::{}", spec.name))?;
        let fn_body = extract_brace_body(sem_body, fn_brace)?;

        let (light_expr, dark_expr) = if let Some(m_pos) = fn_body.find("match self.mode") {
            let m_brace = fn_body[m_pos..]
                .find('{')
                .map(|i| m_pos + i)
                .ok_or_else(|| format!("missing match brace in {}", spec.name))?;
            let m_body = extract_brace_body(fn_body, m_brace)?;
            let l_pos = m_body
                .find("Mode::Light =>")
                .ok_or_else(|| format!("missing Mode::Light arm in {}", spec.name))?;
            let d_pos = m_body
                .find("Mode::Dark =>")
                .ok_or_else(|| format!("missing Mode::Dark arm in {}", spec.name))?;
            let (l_slice, d_slice) = if l_pos < d_pos {
                (
                    &m_body[l_pos + "Mode::Light =>".len()..d_pos],
                    &m_body[d_pos + "Mode::Dark =>".len()..],
                )
            } else {
                (
                    &m_body[l_pos + "Mode::Light =>".len()..],
                    &m_body[d_pos + "Mode::Dark =>".len()..l_pos],
                )
            };
            let l_clean = l_slice.split_whitespace().collect::<Vec<_>>().join(" ");
            let d_clean = d_slice.split_whitespace().collect::<Vec<_>>().join(" ");
            (l_clean, d_clean)
        } else {
            let clean = fn_body.split_whitespace().collect::<Vec<_>>().join(" ");
            (clean.clone(), clean)
        };

        let (l_hex, l_alpha) = resolve_pergola_color_expr(&light_expr, &palette_map)?;
        let (d_hex, d_alpha) = resolve_pergola_color_expr(&dark_expr, &palette_map)?;

        if l_hex != spec.light_hex || (l_alpha - spec.light_alpha).abs() > 1e-4 {
            return Err(format!(
                "Light parity mismatch for {}: pergola=({}, {}) vs spec=({}, {})",
                spec.name, l_hex, l_alpha, spec.light_hex, spec.light_alpha
            ));
        }
        if d_hex != spec.dark_hex || (d_alpha - spec.dark_alpha).abs() > 1e-4 {
            return Err(format!(
                "Dark parity mismatch for {}: pergola=({}, {}) vs spec=({}, {})",
                spec.name, d_hex, d_alpha, spec.dark_hex, spec.dark_alpha
            ));
        }
        let parsed_l = parse_hex_rgb(&l_hex, (l_alpha * 255.0).round() as u8)?;
        let parsed_d = parse_hex_rgb(&d_hex, (d_alpha * 255.0).round() as u8)?;
        if parsed_l != spec.light_srgb {
            return Err(format!(
                "Light srgb array mismatch for {}: {:?} vs {:?}",
                spec.name, parsed_l, spec.light_srgb
            ));
        }
        if parsed_d != spec.dark_srgb {
            return Err(format!(
                "Dark srgb array mismatch for {}: {:?} vs {:?}",
                spec.name, parsed_d, spec.dark_srgb
            ));
        }
    }

    // 3. Verify §2 font aliases, §5 radii, §8 sizes, and IEC 61966-2-1 constants
    //    strictly against comment-stripped source so comments cannot spoof constants.
    for required in [
        "pub const SANS: &str = \"system-sans\";",
        "pub const MONO: &str = \"system-mono\";",
        "pub const ICONS: &str = \"system-icons\";",
        "pub const XS: f32 = 4.0;",
        "pub const SM: f32 = 6.0;",
        "pub const MD: f32 = 8.0;",
        "pub const TILE: f32 = 10.0;",
        "pub const LG: f32 = 12.0;",
        "pub const XL: f32 = 16.0;",
        "pub const PILL: f32 = 9999.0;",
        "pub const DEFAULT: f32 = 1.0;",
        "pub const BUTTON_HEIGHT_DEFAULT: f32 = 32.0;",
        "pub const BUTTON_HEIGHT_COMPACT: f32 = 24.0;",
        "pub const BUTTON_HEIGHT_LARGE: f32 = 40.0;",
        "pub const INPUT_HEIGHT_DEFAULT: f32 = 32.0;",
        "pub const LIST_ROW_DEFAULT: f32 = 32.0;",
        "pub const LIST_ROW_DENSE: f32 = 24.0;",
        "pub const MENU_ITEM: f32 = 28.0;",
        "pub const TOOLBAR: f32 = 40.0;",
        "pub const TITLE_BAR: f32 = 32.0;",
        "pub const BAR_H: f32 = 38.0;",
        "pub const SEAM_H: f32 = 28.0;",
    ] {
        if !tokens_clean.contains(required) {
            return Err(format!(
                "missing expected pergola token constant: {required}"
            ));
        }
    }

    for required in ["0.04045", "12.92", "0.055", "1.055", "2.4", "0.2126", "0.7152", "0.0722"] {
        if !color_clean.contains(required) {
            return Err(format!(
                "missing expected IEC 61966-2-1 / WCAG constant in pergola/src/color.rs: {required}"
            ));
        }
    }

    Ok(())
}
