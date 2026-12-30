//! Atrium visual-language token parity, §14/§17 control metrics, WCAG contrast,
//! IEC 61966-2-1 sRGB→linear bit parity, and zero tech-blue regression lock.
//!
//! Pins every canonical Light and Dark token in `pergola::theme::tokens` so
//! `pergola`, `peregrinus-bridge`, and Vaahana stay strictly locked to
//! `docs/design/atrium-visual-language.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use pergola::theme::{
    duration, easing, font, icon, letter_spacing, line_height, palette, radius, shell, size,
    space, spring, stroke, type_size, Mode, Semantic, Weight,
};
use pergola::Color;

/// Exact IEC 61966-2-1 sRGB byte -> linear `f32` formula mirrored by
/// `peregrinus-bridge/src/scene_v2.rs::srgb_byte_to_linear` and
/// `pergola/src/color.rs::srgb_to_linear`.
fn iec_srgb_to_linear(byte: u8) -> f32 {
    let v = f32::from(byte) / 255.0;
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

fn assert_color_bits_eq(label: &str, actual: Color, expected: Color) {
    assert_eq!(
        (
            actual.r.to_bits(),
            actual.g.to_bits(),
            actual.b.to_bits(),
            actual.a.to_bits(),
        ),
        (
            expected.r.to_bits(),
            expected.g.to_bits(),
            expected.b.to_bits(),
            expected.a.to_bits(),
        ),
        "{label}: actual={actual:?} != expected={expected:?}"
    );
    assert_eq!(actual, expected, "{label}: PartialEq mismatch");
}

struct SemanticSpec {
    name: &'static str,
    get: fn(&Semantic) -> Color,
    light_hex: &'static str,
    light_alpha: f32,
    light_wire_a: u8,
    dark_hex: &'static str,
    dark_alpha: f32,
    dark_wire_a: u8,
}

const SEMANTIC_SPECS: &[SemanticSpec] = &[
    SemanticSpec {
        name: "brand_bg",
        get: Semantic::brand_bg,
        light_hex: "#E4F2F4",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#133036",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "brand_fg",
        get: Semantic::brand_fg,
        light_hex: "#076570",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#62CDD9",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "brand_border",
        get: Semantic::brand_border,
        light_hex: "#B6DCE0",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#1F4E56",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "bg_window",
        get: Semantic::bg_window,
        light_hex: "#0A808C",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#0E1114",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "bg_canvas",
        get: Semantic::bg_canvas,
        light_hex: "#FAFBFC",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#12161A",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "bg_surface",
        get: Semantic::bg_surface,
        light_hex: "#F2F4F6",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#181C20",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "bg_elevated",
        get: Semantic::bg_elevated,
        light_hex: "#FFFFFF",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#22282E",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "border_default",
        get: Semantic::border_default,
        light_hex: "#E4E8EC",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#2A3137",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "border_strong",
        get: Semantic::border_strong,
        light_hex: "#CFD5DA",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#3F484F",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "border_control",
        get: Semantic::border_control,
        light_hex: "#7C858E",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#7C858E",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "text_primary",
        get: Semantic::text_primary,
        light_hex: "#181C20",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#FAFBFC",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "text_secondary",
        get: Semantic::text_secondary,
        light_hex: "#5A636C",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#A8B0B8",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "text_tertiary",
        get: Semantic::text_tertiary,
        light_hex: "#7C858E",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#7C858E",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "text_disabled",
        get: Semantic::text_disabled,
        light_hex: "#A8B0B8",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#5A636C",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "accent_fg",
        get: Semantic::accent_fg,
        light_hex: "#7B4F1E",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#D69E5C",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "accent_mark",
        get: Semantic::accent_mark,
        light_hex: "#BD7F3A",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#D69E5C",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "accent_fill",
        get: Semantic::accent_fill,
        light_hex: "#9E6628",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#9E6628",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "accent_fill_hover",
        get: Semantic::accent_fill_hover,
        light_hex: "#7B4F1E",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#7B4F1E",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "accent_fill_pressed",
        get: Semantic::accent_fill_pressed,
        light_hex: "#4A3212",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#4A3212",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "danger_fill",
        get: Semantic::danger_fill,
        light_hex: "#B23A3A",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#B23A3A",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "accent_bg",
        get: Semantic::accent_bg,
        light_hex: "#F4DEC0",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#4A3212",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "accent_strong",
        get: Semantic::accent_strong,
        light_hex: "#7B4F1E",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#E8BE8C",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "focus_ring",
        get: Semantic::focus_ring,
        light_hex: "#BD7F3A",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#D69E5C",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "text_on_accent",
        get: Semantic::text_on_accent,
        light_hex: "#FAFBFC",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#FAFBFC",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "terminal_bg",
        get: Semantic::terminal_bg,
        light_hex: "#181C20",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#0E1114",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "terminal_text",
        get: Semantic::terminal_text,
        light_hex: "#E4E8EC",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#CFD5DA",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "scrim",
        get: Semantic::scrim,
        light_hex: "#0E1114",
        light_alpha: 0.45,
        light_wire_a: 115,
        dark_hex: "#040608",
        dark_alpha: 0.62,
        dark_wire_a: 158,
    },
    SemanticSpec {
        name: "state_hover",
        get: Semantic::state_hover,
        light_hex: "#181C20",
        light_alpha: 0.06,
        light_wire_a: 15,
        dark_hex: "#FAFBFC",
        dark_alpha: 0.08,
        dark_wire_a: 20,
    },
    SemanticSpec {
        name: "state_pressed",
        get: Semantic::state_pressed,
        light_hex: "#181C20",
        light_alpha: 0.10,
        light_wire_a: 26,
        dark_hex: "#FAFBFC",
        dark_alpha: 0.12,
        dark_wire_a: 31,
    },
    SemanticSpec {
        name: "selection_bg",
        get: Semantic::selection_bg,
        light_hex: "#F4DEC0",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#4A3212",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "selection_idle",
        get: Semantic::selection_idle,
        light_hex: "#E4E8EC",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#2A3137",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "bg_inverse",
        get: Semantic::bg_inverse,
        light_hex: "#181C20",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#F2F4F6",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "text_inverse",
        get: Semantic::text_inverse,
        light_hex: "#FAFBFC",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#181C20",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "danger_fg",
        get: Semantic::danger_fg,
        light_hex: "#962E2E",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#E58A84",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "warning_fg",
        get: Semantic::warning_fg,
        light_hex: "#8A5E14",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#E2B45C",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "success_fg",
        get: Semantic::success_fg,
        light_hex: "#226B43",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#5DBE88",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
    SemanticSpec {
        name: "info_fg",
        get: Semantic::info_fg,
        light_hex: "#3B6690",
        light_alpha: 1.0,
        light_wire_a: 255,
        dark_hex: "#86AEDA",
        dark_alpha: 1.0,
        dark_wire_a: 255,
    },
];

const PALETTE_SPECS: &[(&str, fn() -> Color, &str)] = &[
    // Cool slate neutrals (14)
    ("neutral_0", palette::neutral_0, "#FFFFFF"),
    ("neutral_50", palette::neutral_50, "#FAFBFC"),
    ("neutral_100", palette::neutral_100, "#F2F4F6"),
    ("neutral_200", palette::neutral_200, "#E4E8EC"),
    ("neutral_300", palette::neutral_300, "#CFD5DA"),
    ("neutral_400", palette::neutral_400, "#A8B0B8"),
    ("neutral_500", palette::neutral_500, "#7C858E"),
    ("neutral_600", palette::neutral_600, "#5A636C"),
    ("neutral_700", palette::neutral_700, "#3F484F"),
    ("neutral_800", palette::neutral_800, "#2A3137"),
    ("neutral_850", palette::neutral_850, "#22282E"),
    ("neutral_900", palette::neutral_900, "#181C20"),
    ("neutral_925", palette::neutral_925, "#12161A"),
    ("neutral_950", palette::neutral_950, "#0E1114"),
    // Brand teal (7)
    ("deep_teal", palette::deep_teal, "#0A808C"),
    ("teal_50", palette::teal_50, "#E4F2F4"),
    ("teal_100", palette::teal_100, "#B6DCE0"),
    ("teal_300", palette::teal_300, "#62CDD9"),
    ("teal_700", palette::teal_700, "#076570"),
    ("teal_850", palette::teal_850, "#1F4E56"),
    ("teal_900", palette::teal_900, "#133036"),
    // Accent amber-bronze (9)
    ("accent_50", palette::accent_50, "#FBF1E5"),
    ("accent_100", palette::accent_100, "#F4DEC0"),
    ("accent_200", palette::accent_200, "#E8BE8C"),
    ("accent_300", palette::accent_300, "#D69E5C"),
    ("accent_400", palette::accent_400, "#BD7F3A"),
    ("accent_500", palette::accent_500, "#9E6628"),
    ("accent_600", palette::accent_600, "#7B4F1E"),
    ("accent_700", palette::accent_700, "#4A3212"),
    ("accent_800", palette::accent_800, "#2A2013"),
    // Status (12)
    ("success_500", palette::success_500, "#2E8B57"),
    ("warning_500", palette::warning_500, "#C99030"),
    ("danger_500", palette::danger_500, "#B23A3A"),
    ("info_500", palette::info_500, "#4A7BAB"),
    ("danger_300", palette::danger_300, "#E58A84"),
    ("danger_600", palette::danger_600, "#962E2E"),
    ("warning_300", palette::warning_300, "#E2B45C"),
    ("warning_700", palette::warning_700, "#8A5E14"),
    ("success_300", palette::success_300, "#5DBE88"),
    ("success_700", palette::success_700, "#226B43"),
    ("info_300", palette::info_300, "#86AEDA"),
    ("info_600", palette::info_600, "#3B6690"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum RustTok {
    Ident(String),
    Punct(char),
    Str(String),
    ByteStr(String),
    Literal,
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Tokenize Rust source into identifiers, single-character punctuation, decoded
/// string literals (`Str` for `"..."`/`r#"..."#`, `ByteStr` for `b"..."`/
/// `br#"..."#`/`c"..."`/`cr#"..."#`), and opaque literal placeholders while
/// stripping `//` line comments and nested `/* ... */` block comments.
/// Distinguishes char literals (`'{'`, `'\''`, `b'}'`, `'\u{1234}'`) from
/// lifetimes (`'a`, `'static`, `'_`).
fn tokenize_rust(src: &str) -> Vec<RustTok> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < len {
        let b = bytes[i];

        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // Line comment: `// ...`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Nested block comment: `/* ... /* ... */ ... */`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            assert_eq!(depth, 0, "unterminated block comment in Rust source");
            continue;
        }

        // Raw string literals: `r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`.
        let raw_prefix_len = if (b == b'b' || b == b'c') && i + 1 < len && bytes[i + 1] == b'r' {
            2
        } else if b == b'r' {
            1
        } else {
            0
        };
        if raw_prefix_len > 0 {
            let mut j = i + raw_prefix_len;
            let mut hashes = 0usize;
            while j < len && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                j += 1;
                let content_start = j;
                let mut content_end = j;
                let mut closed = false;
                while j < len {
                    if bytes[j] == b'"' {
                        let mut k = 0usize;
                        while k < hashes && j + 1 + k < len && bytes[j + 1 + k] == b'#' {
                            k += 1;
                        }
                        if k == hashes {
                            content_end = j;
                            j += 1 + hashes;
                            closed = true;
                            break;
                        }
                    }
                    j += 1;
                }
                assert!(closed, "unterminated raw string literal in Rust source");
                let content = src[content_start..content_end].to_owned();
                if raw_prefix_len == 1 {
                    out.push(RustTok::Str(content));
                } else {
                    out.push(RustTok::ByteStr(content));
                }
                i = j;
                continue;
            }
        }

        // Regular, byte, and C string literals: `"..."`, `b"..."`, `c"..."`.
        let str_prefix_len = if (b == b'b' || b == b'c') && i + 1 < len && bytes[i + 1] == b'"' {
            2
        } else if b == b'"' {
            1
        } else {
            0
        };
        if str_prefix_len > 0 {
            let mut j = i + str_prefix_len;
            let mut closed = false;
            let mut val = String::new();
            let mut seg_start = j;
            while j < len {
                if bytes[j] == b'\\' {
                    val.push_str(&src[seg_start..j]);
                    j += 1;
                    assert!(j < len, "unterminated escape in string literal");
                    match bytes[j] {
                        b'n' => {
                            val.push('\n');
                            j += 1;
                        }
                        b'r' => {
                            val.push('\r');
                            j += 1;
                        }
                        b't' => {
                            val.push('\t');
                            j += 1;
                        }
                        b'"' => {
                            val.push('"');
                            j += 1;
                        }
                        b'\'' => {
                            val.push('\'');
                            j += 1;
                        }
                        b'\\' => {
                            val.push('\\');
                            j += 1;
                        }
                        b'0' => {
                            val.push('\0');
                            j += 1;
                        }
                        b'\n' => {
                            j += 1;
                            while j < len && matches!(bytes[j], b' ' | b'\t' | b'\n' | b'\r') {
                                j += 1;
                            }
                        }
                        b'\r' if j + 1 < len && bytes[j + 1] == b'\n' => {
                            j += 2;
                            while j < len && matches!(bytes[j], b' ' | b'\t' | b'\n' | b'\r') {
                                j += 1;
                            }
                        }
                        b'x' => {
                            assert!(j + 2 < len, "truncated \\x escape in string literal");
                            let hex = &src[j + 1..j + 3];
                            let byte = u8::from_str_radix(hex, 16)
                                .unwrap_or_else(|e| panic!("invalid \\x escape {hex:?}: {e}"));
                            val.push(char::from(byte));
                            j += 3;
                        }
                        b'u' if b != b'b' && j + 1 < len && bytes[j + 1] == b'{' => {
                            let start_hex = j + 2;
                            let mut end_hex = start_hex;
                            while end_hex < len && bytes[end_hex] != b'}' {
                                end_hex += 1;
                            }
                            assert!(end_hex < len, "unterminated \\u{{...}} escape");
                            let hex: String = src[start_hex..end_hex]
                                .chars()
                                .filter(|c| *c != '_')
                                .collect();
                            let cp = u32::from_str_radix(&hex, 16)
                                .unwrap_or_else(|e| panic!("invalid \\u escape {hex:?}: {e}"));
                            let ch = char::from_u32(cp)
                                .unwrap_or_else(|| panic!("invalid Unicode scalar U+{cp:X}"));
                            val.push(ch);
                            j = end_hex + 1;
                        }
                        other => {
                            val.push(char::from(other));
                            j += 1;
                        }
                    }
                    seg_start = j;
                    continue;
                }
                if bytes[j] == b'"' {
                    val.push_str(&src[seg_start..j]);
                    j += 1;
                    closed = true;
                    break;
                }
                j += 1;
            }
            assert!(closed, "unterminated string literal in Rust source");
            if str_prefix_len == 1 {
                out.push(RustTok::Str(val));
            } else {
                out.push(RustTok::ByteStr(val));
            }
            i = j;
            continue;
        }

        // Char / byte-char literal (`'a'`, `'{'`, `'\''`, `b'}'`, `'\u{1234}'`)
        // vs lifetime (`'a`, `'static`, `'_`).
        let char_quote_pos = if b == b'b' && i + 1 < len && bytes[i + 1] == b'\'' {
            Some(i + 1)
        } else if b == b'\'' {
            Some(i)
        } else {
            None
        };
        if let Some(qpos) = char_quote_pos {
            let after_q = qpos + 1;
            if after_q < len && bytes[after_q] == b'\\' {
                let mut j = after_q + 2;
                let mut closed = false;
                while j < len {
                    if bytes[j] == b'\'' {
                        j += 1;
                        closed = true;
                        break;
                    }
                    j += 1;
                }
                assert!(closed, "unterminated escaped char literal in Rust source");
                out.push(RustTok::Literal);
                i = j;
                continue;
            } else if after_q < len {
                if let Some(ch) = src[after_q..].chars().next() {
                    let end_ch = after_q + ch.len_utf8();
                    if ch != '\''
                        && ch != '\n'
                        && ch != '\r'
                        && end_ch < len
                        && bytes[end_ch] == b'\''
                    {
                        out.push(RustTok::Literal);
                        i = end_ch + 1;
                        continue;
                    }
                }
            }
            if qpos == i {
                out.push(RustTok::Punct('\''));
                i += 1;
                continue;
            }
        }

        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            out.push(RustTok::Ident(src[start..i].to_owned()));
            continue;
        }

        if b.is_ascii_digit() {
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(RustTok::Literal);
            continue;
        }

        if let Some(ch) = src[i..].chars().next() {
            if !ch.is_whitespace() {
                out.push(RustTok::Punct(ch));
            }
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    out
}

/// Extract the token body of EVERY top-level block matching `header` followed
/// by `{ ... }` (does not stop at the first block).
fn extract_all_blocks<'a>(tokens: &'a [RustTok], header: &[RustTok]) -> Vec<&'a [RustTok]> {
    let mut blocks = Vec::new();
    let mut brace_depth = 0usize;
    let mut i = 0usize;

    while i < tokens.len() {
        if brace_depth == 0
            && tokens[i..].len() > header.len()
            && tokens[i..i + header.len()] == *header
            && tokens[i + header.len()] == RustTok::Punct('{')
        {
            let body_start = i + header.len() + 1;
            let mut depth = 1usize;
            let mut j = body_start;
            while j < tokens.len() && depth > 0 {
                match tokens[j] {
                    RustTok::Punct('{') => depth += 1,
                    RustTok::Punct('}') => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            assert_eq!(depth, 0, "unbalanced braces in matched block");
            let body_end = j - 1;
            blocks.push(&tokens[body_start..body_end]);
            i = j;
            continue;
        }

        match tokens[i] {
            RustTok::Punct('{') => brace_depth += 1,
            RustTok::Punct('}') => brace_depth = brace_depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }

    blocks
}

struct PubFnSig<'a> {
    name: &'a str,
    params: &'a [RustTok],
    ret: &'a [RustTok],
}

/// Scan all direct `pub [const|async|unsafe|extern] fn <name>(...) [-> Ret]`
/// items at brace depth 0 inside `block` (ignoring local `fn` inside bodies).
fn scan_direct_pub_fns<'a>(block: &'a [RustTok]) -> Vec<PubFnSig<'a>> {
    let mut fns = Vec::new();
    let mut brace_depth = 0usize;
    let mut i = 0usize;

    while i < block.len() {
        if brace_depth == 0 && matches!(&block[i], RustTok::Ident(s) if s == "pub") {
            let mut j = i + 1;
            // Restricted visibility (`pub(crate)`, `pub(super)`, ...) is not bare `pub`.
            if !matches!(block.get(j), Some(RustTok::Punct('('))) {
                while let Some(RustTok::Ident(q)) = block.get(j) {
                    match q.as_str() {
                        "const" | "async" | "unsafe" => j += 1,
                        "extern" => {
                            j += 1;
                            if matches!(
                                block.get(j),
                                Some(RustTok::Literal | RustTok::Str(_))
                            ) {
                                j += 1;
                            }
                        }
                        _ => break,
                    }
                }

                if matches!(block.get(j), Some(RustTok::Ident(s)) if s == "fn") {
                    j += 1;
                    let name = match block.get(j) {
                        Some(RustTok::Ident(n)) => n.as_str(),
                        other => panic!("expected function name after `pub fn`, got {other:?}"),
                    };
                    j += 1;
                    if matches!(block.get(j), Some(RustTok::Punct('<'))) {
                        let mut gdepth = 1usize;
                        j += 1;
                        while j < block.len() && gdepth > 0 {
                            if block[j] == RustTok::Punct('<') {
                                gdepth += 1;
                            } else if block[j] == RustTok::Punct('>')
                                && !(j > 0 && block[j - 1] == RustTok::Punct('-'))
                            {
                                gdepth -= 1;
                            }
                            j += 1;
                        }
                    }
                    assert_eq!(
                        block.get(j),
                        Some(&RustTok::Punct('(')),
                        "expected `(` for pub fn {name}"
                    );
                    let params_start = j + 1;
                    let mut pdepth = 1usize;
                    j += 1;
                    while j < block.len() && pdepth > 0 {
                        match block[j] {
                            RustTok::Punct('(') => pdepth += 1,
                            RustTok::Punct(')') => pdepth -= 1,
                            _ => {}
                        }
                        j += 1;
                    }
                    assert_eq!(pdepth, 0, "unbalanced `(` in pub fn {name}");
                    let params_end = j - 1;
                    let params = &block[params_start..params_end];

                    let ret_start = j;
                    while j < block.len() {
                        match &block[j] {
                            RustTok::Punct('{') | RustTok::Punct(';') => break,
                            RustTok::Ident(s) if s == "where" => break,
                            _ => j += 1,
                        }
                    }
                    let ret = &block[ret_start..j];
                    fns.push(PubFnSig { name, params, ret });
                    i = j;
                    continue;
                }
            }
        }

        match block[i] {
            RustTok::Punct('{') => brace_depth += 1,
            RustTok::Punct('}') => brace_depth = brace_depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }

    fns
}

fn is_zero_arg_semantic_color_fn(sig: &PubFnSig<'_>) -> bool {
    let params_ok = matches!(
        sig.params,
        [RustTok::Punct('&'), RustTok::Ident(s)]
            | [RustTok::Punct('&'), RustTok::Ident(s), RustTok::Punct(',')]
            if s == "self"
    );
    let ret_ok = matches!(
        sig.ret,
        [RustTok::Punct('-'), RustTok::Punct('>'), RustTok::Ident(r)] if r == "Color"
    );
    params_ok && ret_ok
}

fn collect_semantic_methods(src: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let tokens = tokenize_rust(src);
    let header = [
        RustTok::Ident("impl".to_owned()),
        RustTok::Ident("Semantic".to_owned()),
    ];
    let blocks = extract_all_blocks(&tokens, &header);
    assert!(
        !blocks.is_empty(),
        "failed to locate any `impl Semantic {{ ... }}` block"
    );

    let mut zero_arg_methods = BTreeSet::new();
    let mut other_methods = BTreeSet::new();
    for block in blocks {
        for sig in scan_direct_pub_fns(block) {
            if is_zero_arg_semantic_color_fn(&sig) {
                assert!(
                    zero_arg_methods.insert(sig.name.to_owned()),
                    "duplicate pub fn {} in impl Semantic",
                    sig.name
                );
            } else {
                other_methods.insert(sig.name.to_owned());
            }
        }
    }
    (zero_arg_methods, other_methods)
}

fn collect_palette_fns(src: &str) -> BTreeSet<String> {
    let tokens = tokenize_rust(src);
    let header = [
        RustTok::Ident("pub".to_owned()),
        RustTok::Ident("mod".to_owned()),
        RustTok::Ident("palette".to_owned()),
    ];
    let blocks = extract_all_blocks(&tokens, &header);
    assert!(
        !blocks.is_empty(),
        "failed to locate any `pub mod palette {{ ... }}` block"
    );

    let mut palette_fns = BTreeSet::new();
    for block in blocks {
        for sig in scan_direct_pub_fns(block) {
            assert!(
                palette_fns.insert(sig.name.to_owned()),
                "duplicate pub fn {} in pub mod palette",
                sig.name
            );
        }
    }
    palette_fns
}

#[test]
fn all_37_semantic_tokens_match_canonical_light_and_dark_values() {
    assert_eq!(SEMANTIC_SPECS.len(), 37);
    assert_eq!(Semantic::default(), Semantic::LIGHT);
    assert_eq!(Semantic { mode: Mode::Light }, Semantic::LIGHT);
    assert_eq!(Semantic { mode: Mode::Dark }, Semantic::DARK);

    let light = Semantic::LIGHT;
    let dark = Semantic::DARK;

    for spec in SEMANTIC_SPECS {
        let actual_light = (spec.get)(&light);
        let expected_light = Color::from_hex(spec.light_hex).with_alpha(spec.light_alpha);
        assert_color_bits_eq(
            &format!("Semantic::LIGHT.{}", spec.name),
            actual_light,
            expected_light,
        );
        let quantized_light_a = (actual_light.a * 255.0).round() as u8;
        assert_eq!(
            quantized_light_a, spec.light_wire_a,
            "Semantic::LIGHT.{} wire alpha mismatch",
            spec.name
        );
        assert!(
            (f32::from(spec.light_wire_a) / 255.0 - actual_light.a).abs() <= 0.002,
            "Semantic::LIGHT.{} wire alpha quantization error > 0.002",
            spec.name
        );

        let actual_dark = (spec.get)(&dark);
        let expected_dark = Color::from_hex(spec.dark_hex).with_alpha(spec.dark_alpha);
        assert_color_bits_eq(
            &format!("Semantic::DARK.{}", spec.name),
            actual_dark,
            expected_dark,
        );
        let quantized_dark_a = (actual_dark.a * 255.0).round() as u8;
        assert_eq!(
            quantized_dark_a, spec.dark_wire_a,
            "Semantic::DARK.{} wire alpha mismatch",
            spec.name
        );
        assert!(
            (f32::from(spec.dark_wire_a) / 255.0 - actual_dark.a).abs() <= 0.002,
            "Semantic::DARK.{} wire alpha quantization error > 0.002",
            spec.name
        );
    }

    // Verify translucent token wire-quantized alpha set explicitly.
    assert_eq!((light.scrim().a * 255.0).round() as u8, 115);
    assert_eq!((dark.scrim().a * 255.0).round() as u8, 158);
    assert_eq!((light.state_hover().a * 255.0).round() as u8, 15);
    assert_eq!((dark.state_hover().a * 255.0).round() as u8, 20);
    assert_eq!((light.state_pressed().a * 255.0).round() as u8, 26);
    assert_eq!((dark.state_pressed().a * 255.0).round() as u8, 31);

    // Parametric `text_auto_on` delegates to `Color::auto_on`.
    for bg in [
        light.bg_canvas(),
        dark.bg_canvas(),
        light.bg_window(),
        dark.bg_window(),
        light.accent_fill(),
        palette::neutral_0(),
        palette::neutral_950(),
    ] {
        assert_color_bits_eq("light.text_auto_on", light.text_auto_on(bg), Color::auto_on(bg));
        assert_color_bits_eq("dark.text_auto_on", dark.text_auto_on(bg), Color::auto_on(bg));
    }
    assert_color_bits_eq(
        "auto_on light canvas -> black",
        light.text_auto_on(light.bg_canvas()),
        Color::rgba(0.0, 0.0, 0.0, 1.0),
    );
    assert_color_bits_eq(
        "auto_on dark canvas -> white",
        dark.text_auto_on(dark.bg_canvas()),
        Color::rgba(1.0, 1.0, 1.0, 1.0),
    );
    assert_color_bits_eq(
        "auto_on deep_teal -> white",
        light.text_auto_on(light.bg_window()),
        Color::rgba(1.0, 1.0, 1.0, 1.0),
    );
}

#[test]
fn semantic_token_list_is_exhaustive() {
    // Self-check: verify the Rust-aware scanner cannot be bypassed or confused
    // by nested block comments, string/char literals, lifetimes, inline
    // attributes, `pub const fn`, multiline signatures, or multiple `impl` blocks.
    let synthetic = r###"
        impl Semantic {
            /*
             * /* nested block comment containing } and fake item: */
             * pub fn fake_in_comment(&self) -> Color { todo!() }
             */
            /* } */
            const STR_TRAP: &str = "/* } */ pub fn fake_in_str(&self) -> Color";
            const RAW_TRAP: &str = r#"/* } */ pub fn fake_in_raw(&self) -> Color"#;
            const CHAR_TRAPS: [char; 3] = ['{', '}', '\''];
            const BYTE_CHAR: u8 = b'}';
            /* doc */ pub fn hidden_tok(&self) -> Color { Color::from_hex("#000000") }
            #[inline] pub fn inlined_tok(&self) -> Color { Color::from_hex("#000000") }
            pub const fn const_tok(&self) -> Color { Color::rgba(0.0, 0.0, 0.0, 1.0) }
            pub fn multiline_tok(
                &self,
            ) -> Color {
                fn nested_local() {}
                Color::from_hex("#000000")
            }
            pub fn with_lifetime<'a>(&'a self, _s: &'static str) -> &'a str { "" }
        }
        impl Semantic {
            pub fn second_block_tok(&self) -> Color { Color::from_hex("#000000") }
        }
    "###;
    let (syn_zero, syn_other) = collect_semantic_methods(synthetic);
    assert_eq!(
        syn_zero,
        BTreeSet::from([
            "const_tok".to_owned(),
            "hidden_tok".to_owned(),
            "inlined_tok".to_owned(),
            "multiline_tok".to_owned(),
            "second_block_tok".to_owned(),
        ]),
        "synthetic adversarial scanner self-check failed: zero={syn_zero:?}, other={syn_other:?}"
    );
    assert_eq!(
        syn_other,
        BTreeSet::from(["with_lifetime".to_owned()]),
        "synthetic adversarial non-zero-arg self-check failed"
    );

    let tokens_src = include_str!("../src/theme/tokens.rs");
    let (zero_arg_methods, other_methods) = collect_semantic_methods(tokens_src);

    let pinned: BTreeSet<String> = SEMANTIC_SPECS
        .iter()
        .map(|spec| spec.name.to_owned())
        .collect();

    assert_eq!(
        zero_arg_methods.len(),
        37,
        "impl Semantic zero-arg Color token count drifted: found={zero_arg_methods:?}"
    );
    assert_eq!(
        zero_arg_methods, pinned,
        "unpinned or removed Semantic tokens detected"
    );
    assert_eq!(
        other_methods,
        BTreeSet::from(["text_auto_on".to_owned()]),
        "unexpected non-zero-arg methods in impl Semantic: {other_methods:?}"
    );
}

#[test]
fn all_palette_ramps_and_shell_tokens_match_canonical_hex() {
    assert_eq!(PALETTE_SPECS.len(), 42);

    for &(name, func, hex) in PALETTE_SPECS {
        assert_color_bits_eq(
            &format!("palette::{name}"),
            func(),
            Color::from_hex(hex),
        );
    }

    // Source completeness guard for all `pub mod palette` blocks (42 functions).
    let tokens_src = include_str!("../src/theme/tokens.rs");
    let palette_fns = collect_palette_fns(tokens_src);
    let pinned_palette: BTreeSet<String> = PALETTE_SPECS
        .iter()
        .map(|&(name, _, _)| name.to_owned())
        .collect();
    assert_eq!(palette_fns.len(), 42, "palette function count drifted");
    assert_eq!(palette_fns, pinned_palette, "palette functions drifted");

    // Shell wallpaper & grid-line tokens.
    assert_eq!(
        shell::wallpaper_stops(Mode::Light),
        &[(0.0, "#F4F5F7"), (0.62, "#E9EDF0"), (1.0, "#DFE4E9")]
    );
    assert_eq!(
        shell::wallpaper_stops(Mode::Dark),
        &[(0.0, "#14181D"), (1.0, "#0E1114")]
    );
    assert_color_bits_eq(
        "shell::wallpaper_flat(Light)",
        shell::wallpaper_flat(Mode::Light),
        Color::from_hex("#E9EDF0"),
    );
    assert_color_bits_eq(
        "shell::wallpaper_flat(Dark)",
        shell::wallpaper_flat(Mode::Dark),
        Color::from_hex("#111519"),
    );
    assert_color_bits_eq(
        "shell::grid_line(Light)",
        shell::grid_line(Mode::Light),
        Color::from_hex("#5A636C").with_alpha(0.055),
    );
    assert_color_bits_eq(
        "shell::grid_line(Dark)",
        shell::grid_line(Mode::Dark),
        Color::from_hex("#A8B0B8").with_alpha(0.045),
    );
}

#[test]
fn section_14_and_17_control_metrics_match_visual_language() {
    // §3 Spacing (8pt grid)
    assert_eq!(space::XXS, 4.0);
    assert_eq!(space::XS, 8.0);
    assert_eq!(space::SM, 12.0);
    assert_eq!(space::MD, 16.0);
    assert_eq!(space::LG, 24.0);
    assert_eq!(space::XL, 32.0);
    assert_eq!(space::XXL, 48.0);
    assert_eq!(space::XXXL, 64.0);

    // §2 Typography
    assert_eq!(font::SANS, "system-sans");
    assert_eq!(font::MONO, "system-mono");
    assert_eq!(font::ICONS, "system-icons");

    assert_eq!(type_size::XXS, 10.0);
    assert_eq!(type_size::XS, 11.0);
    assert_eq!(type_size::SM, 13.0);
    assert_eq!(type_size::MD, 15.0);
    assert_eq!(type_size::LG, 18.0);
    assert_eq!(type_size::XL, 22.0);
    assert_eq!(type_size::XXL, 28.0);
    assert_eq!(type_size::XXXL, 36.0);
    assert_eq!(type_size::XXXXL, 48.0);

    assert_eq!(line_height::BODY, 1.45);
    assert_eq!(line_height::HEADING, 1.25);
    assert_eq!(line_height::UI_SINGLE_LINE, 1.0);

    assert_eq!(Weight::Regular as u16, 400);
    assert_eq!(Weight::Medium as u16, 500);
    assert_eq!(Weight::Semibold as u16, 600);
    assert_eq!(Weight::Bold as u16, 700);

    assert_eq!(letter_spacing::TIGHT, -0.02);
    assert_eq!(letter_spacing::NORMAL, 0.0);
    assert_eq!(letter_spacing::LOOSE, 0.01);

    // §5 & §14.2 Shape & Stroke
    assert_eq!(radius::XS, 4.0);
    assert_eq!(radius::SM, 6.0);
    assert_eq!(radius::MD, 8.0);
    assert_eq!(radius::TILE, 10.0);
    assert_eq!(radius::LG, 12.0);
    assert_eq!(radius::XL, 16.0);
    assert_eq!(radius::PILL, 9999.0);
    assert_eq!(stroke::DEFAULT, 1.0);

    // §6 Motion
    assert_eq!(spring::SNAPPY.stiffness, 400.0);
    assert_eq!(spring::SNAPPY.damping, 30.0);
    assert_eq!(spring::SNAPPY.mass, 1.0);
    assert_eq!(spring::GENTLE.stiffness, 200.0);
    assert_eq!(spring::GENTLE.damping, 22.0);
    assert_eq!(spring::GENTLE.mass, 1.0);

    assert_eq!(easing::STANDARD.0, 0.2);
    assert_eq!(easing::STANDARD.1, 0.0);
    assert_eq!(easing::STANDARD.2, 0.2);
    assert_eq!(easing::STANDARD.3, 1.0);
    assert_eq!(easing::EMPHASIZED.0, 0.05);
    assert_eq!(easing::EMPHASIZED.1, 0.7);
    assert_eq!(easing::EMPHASIZED.2, 0.1);
    assert_eq!(easing::EMPHASIZED.3, 1.0);

    assert_eq!(duration::FAST, 120);
    assert_eq!(duration::MEDIUM, 200);
    assert_eq!(duration::SLOW, 350);
    assert_eq!(duration::XSLOW, 600);

    // §8 & §14.2 Control Sizes + em() scaling helpers
    assert_eq!(size::BUTTON_HEIGHT_DEFAULT, 32.0);
    assert_eq!(size::BUTTON_HEIGHT_COMPACT, 24.0);
    assert_eq!(size::BUTTON_HEIGHT_LARGE, 40.0);
    assert_eq!(size::INPUT_HEIGHT_DEFAULT, 32.0);
    assert_eq!(size::LIST_ROW_DEFAULT, 32.0);
    assert_eq!(size::LIST_ROW_DENSE, 24.0);
    assert_eq!(size::MENU_ITEM, 28.0);
    assert_eq!(size::TOOLBAR, 40.0);
    assert_eq!(size::TITLE_BAR, 32.0);
    assert_eq!(size::TOUCH_SCALE, 1.25);

    let scale = pergola::text::text_scale();
    assert_eq!(size::em(16.0), 16.0 * scale);
    assert_eq!(size::button_height(), size::em(size::BUTTON_HEIGHT_DEFAULT));
    assert_eq!(
        size::button_height_compact(),
        size::em(size::BUTTON_HEIGHT_COMPACT)
    );
    assert_eq!(
        size::button_height_large(),
        size::em(size::BUTTON_HEIGHT_LARGE)
    );
    assert_eq!(size::input_height(), size::em(size::INPUT_HEIGHT_DEFAULT));
    assert_eq!(size::list_row(), size::em(size::LIST_ROW_DEFAULT));
    assert_eq!(size::list_row_dense(), size::em(size::LIST_ROW_DENSE));
    assert_eq!(size::menu_item(), size::em(size::MENU_ITEM));
    assert_eq!(size::toolbar(), size::em(size::TOOLBAR));

    // §8 / §17 Shell Chrome landmarks
    assert_eq!(shell::BAR_H, 38.0);
    assert_eq!(shell::bar_h(), (shell::BAR_H * scale).round());
    assert_eq!(shell::SEAM_H, 28.0);
    assert_eq!(shell::DOCK_W, 56.0);
    assert_eq!(shell::DOCK_TILE, 40.0);
    assert_eq!(shell::SURFACE_CHIP_H, 24.0);
    assert_eq!(shell::SPACE_CHIP_H, 26.0);
    assert_eq!(shell::BUTTON_H, 28.0);
    assert_eq!(shell::GRID_STEP, 64.0);

    // §9 Iconography
    assert_eq!(icon::XS, 12.0);
    assert_eq!(icon::SM, 16.0);
    assert_eq!(icon::MD, 20.0);
    assert_eq!(icon::LG, 24.0);
    assert_eq!(icon::XL, 32.0);
    assert_eq!(icon::XXL, 48.0);
    assert_eq!(icon::STROKE, 1.5);
}

#[test]
fn iec_61966_2_1_srgb_to_linear_exact_bit_parity_all_256_values() {
    let mut prev_lin = -1.0f32;
    for b in 0u8..=255u8 {
        let expected_lin = iec_srgb_to_linear(b);
        let expected_alpha = f32::from(b) / 255.0;

        // Strict monotonicity across all 256 sRGB steps.
        assert!(
            expected_lin > prev_lin,
            "IEC sRGB->linear not strictly monotonic at byte {b}: {prev_lin} vs {expected_lin}"
        );
        prev_lin = expected_lin;

        let from_srgb = Color::from_srgb8(b, b, b);
        assert_eq!(from_srgb.r.to_bits(), expected_lin.to_bits());
        assert_eq!(from_srgb.g.to_bits(), expected_lin.to_bits());
        assert_eq!(from_srgb.b.to_bits(), expected_lin.to_bits());
        assert_eq!(from_srgb.a.to_bits(), 1.0f32.to_bits());

        let hex6 = format!("#{b:02X}{b:02X}{b:02X}");
        let from_hex6 = Color::from_hex(&hex6);
        assert_color_bits_eq(&hex6, from_hex6, from_srgb);

        let hex8 = format!("#{b:02X}{b:02X}{b:02X}{b:02X}");
        let from_hex8 = Color::from_hex(&hex8);
        assert_eq!(from_hex8.r.to_bits(), expected_lin.to_bits());
        assert_eq!(from_hex8.g.to_bits(), expected_lin.to_bits());
        assert_eq!(from_hex8.b.to_bits(), expected_lin.to_bits());
        assert_eq!(from_hex8.a.to_bits(), expected_alpha.to_bits());
    }

    // Explicit boundary & knee checks (0, linear toe 10, gamma knee 11, midpoint 128, 255).
    assert_eq!(Color::from_srgb8(0, 0, 0).r, 0.0);
    assert_eq!(Color::from_srgb8(255, 255, 255).r, 1.0);

    let c10 = Color::from_srgb8(10, 10, 10).r;
    assert_eq!(c10.to_bits(), ((10.0f32 / 255.0) / 12.92).to_bits());

    let c11 = Color::from_srgb8(11, 11, 11).r;
    assert_eq!(
        c11.to_bits(),
        (((11.0f32 / 255.0 + 0.055) / 1.055).powf(2.4)).to_bits()
    );

    let c128 = Color::from_srgb8(128, 128, 128).r;
    assert!((c128 - 0.215_860_5).abs() < 1e-6);
    assert!(
        (c128 - (128.0 / 255.0)).abs() > 0.25,
        "mid-gray must be gamma-linearized, not naive byte/255"
    );
}

#[test]
fn wcag_contrast_floor_holds_in_light_and_dark() {
    for (mode_name, sem) in [("Light", Semantic::LIGHT), ("Dark", Semantic::DARK)] {
        let text_pairs: &[(&str, Color, Color, f32)] = &[
            ("text_primary / bg_canvas", sem.text_primary(), sem.bg_canvas(), 4.5),
            ("text_secondary / bg_canvas", sem.text_secondary(), sem.bg_canvas(), 4.5),
            ("text_on_accent / accent_fill", sem.text_on_accent(), sem.accent_fill(), 4.5),
            ("text_on_accent / danger_fill", sem.text_on_accent(), sem.danger_fill(), 4.5),
            ("accent_fg / bg_canvas", sem.accent_fg(), sem.bg_canvas(), 4.5),
            ("danger_fg / bg_canvas", sem.danger_fg(), sem.bg_canvas(), 4.5),
            ("warning_fg / bg_canvas", sem.warning_fg(), sem.bg_canvas(), 4.5),
            ("success_fg / bg_canvas", sem.success_fg(), sem.bg_canvas(), 4.5),
            ("info_fg / bg_canvas", sem.info_fg(), sem.bg_canvas(), 4.5),
            ("text_inverse / bg_inverse", sem.text_inverse(), sem.bg_inverse(), 4.5),
            ("terminal_text / terminal_bg", sem.terminal_text(), sem.terminal_bg(), 4.5),
            ("brand_fg / brand_bg", sem.brand_fg(), sem.brand_bg(), 5.0),
            ("border_control / bg_canvas", sem.border_control(), sem.bg_canvas(), 3.0),
            ("focus_ring / bg_canvas", sem.focus_ring(), sem.bg_canvas(), 3.0),
        ];

        for &(label, fg, bg, min_ratio) in text_pairs {
            let ratio = fg.contrast(bg);
            assert!(
                ratio >= min_ratio,
                "{mode_name} {label}: contrast {ratio:.2}:1 < {min_ratio:.1}:1"
            );
        }

        for (bg_name, bg) in [
            ("bg_canvas", sem.bg_canvas()),
            ("bg_window", sem.bg_window()),
            ("bg_elevated", sem.bg_elevated()),
            ("accent_fill", sem.accent_fill()),
        ] {
            let auto = sem.text_auto_on(bg);
            let ratio = auto.contrast(bg);
            assert!(
                ratio >= 4.5,
                "{mode_name} text_auto_on({bg_name}): contrast {ratio:.2}:1 < 4.5:1"
            );
        }
    }
}

#[test]
fn zero_tech_blue_regression_and_warm_bronze_accent_invariant() {
    // Forbidden Windows 10/11 & generic tech-blue accents (both linear and naive sRGB).
    // Note: `#005499` (dark pressed Win10 blue) sits at linear max-channel distance 0.0442
    // from muted slate `info_600` (`#3B6690`, whose sRGB distance is 0.2314 because gamma
    // compresses 0x3B/255 = 0.231 -> 0.0437), so `#005499` uses a 0.04 linear floor on
    // `info_600`/`info_fg` and strict 0.05 everywhere else.
    const FORBIDDEN_HEXES: &[(&str, [u8; 3], bool)] = &[
        ("#0078D7", [0x00, 0x78, 0xD7], false),
        ("#005499", [0x00, 0x54, 0x99], true),
        ("#007AD9", [0x00, 0x7A, 0xD9], false),
        ("#268CFF", [0x26, 0x8C, 0xFF], false),
    ];

    let check_not_tech_blue = |label: &str, c: Color| {
        let is_info_600 = label.ends_with("info_fg") || label.ends_with("info_600");
        for &(hex, [sr, sg, sb], is_dark_win_blue) in FORBIDDEN_HEXES {
            let min_lin = if is_dark_win_blue && is_info_600 {
                0.04
            } else {
                0.05
            };
            let bad_lin = Color::from_hex(hex);
            let dist_lin = (c.r - bad_lin.r)
                .abs()
                .max((c.g - bad_lin.g).abs())
                .max((c.b - bad_lin.b).abs());
            assert!(
                dist_lin > min_lin,
                "{label} drifted within {dist_lin:.4} (floor {min_lin}) of forbidden linear tech-blue {hex}: {c:?}"
            );

            let bad_srgb = Color::rgba(
                f32::from(sr) / 255.0,
                f32::from(sg) / 255.0,
                f32::from(sb) / 255.0,
                1.0,
            );
            let dist_srgb = (c.r - bad_srgb.r)
                .abs()
                .max((c.g - bad_srgb.g).abs())
                .max((c.b - bad_srgb.b).abs());
            assert!(
                dist_srgb > 0.05,
                "{label} drifted within {dist_srgb:.4} of forbidden sRGB tech-blue {hex}: {c:?}"
            );
        }
    };

    // All 37 Light + 37 Dark Semantic tokens.
    for spec in SEMANTIC_SPECS {
        check_not_tech_blue(
            &format!("Semantic::LIGHT.{}", spec.name),
            (spec.get)(&Semantic::LIGHT),
        );
        check_not_tech_blue(
            &format!("Semantic::DARK.{}", spec.name),
            (spec.get)(&Semantic::DARK),
        );
    }

    // All 42 palette functions.
    for &(name, func, _) in PALETTE_SPECS {
        check_not_tech_blue(&format!("palette::{name}"), func());
    }

    // All shell colors (Light & Dark).
    for (mode_name, mode) in [("Light", Mode::Light), ("Dark", Mode::Dark)] {
        check_not_tech_blue(
            &format!("shell::wallpaper_flat({mode_name})"),
            shell::wallpaper_flat(mode),
        );
        check_not_tech_blue(
            &format!("shell::grid_line({mode_name})"),
            shell::grid_line(mode),
        );
        for &(pos, hex) in shell::wallpaper_stops(mode) {
            check_not_tech_blue(
                &format!("shell::wallpaper_stops({mode_name}@{pos})"),
                Color::from_hex(hex),
            );
        }
    }

    // Warm amber-bronze invariant: r > g > b strictly on every accent_* and focus_ring token.
    let accent_getters: &[(&str, fn(&Semantic) -> Color)] = &[
        ("accent_fg", Semantic::accent_fg),
        ("accent_mark", Semantic::accent_mark),
        ("accent_fill", Semantic::accent_fill),
        ("accent_fill_hover", Semantic::accent_fill_hover),
        ("accent_fill_pressed", Semantic::accent_fill_pressed),
        ("accent_bg", Semantic::accent_bg),
        ("accent_strong", Semantic::accent_strong),
        ("focus_ring", Semantic::focus_ring),
    ];
    for (mode_name, sem) in [("Light", Semantic::LIGHT), ("Dark", Semantic::DARK)] {
        for &(name, getter) in accent_getters {
            let c = getter(&sem);
            assert!(
                c.r > c.g && c.g > c.b,
                "{mode_name}.{name} must satisfy warm amber-bronze invariant r > g > b, got {c:?}"
            );
        }
    }
}

struct GtkTokenSpec {
    const_name: &'static str,
    light_hex: &'static str,
    dark_hex: &'static str,
    light_color: fn() -> Color,
    dark_color: fn() -> Color,
}

const GTK_TOKEN_SPECS: &[GtkTokenSpec] = &[
    GtkTokenSpec {
        const_name: "BG_WINDOW",
        light_hex: "#0A808C",
        dark_hex: "#0E1114",
        light_color: || Semantic::LIGHT.bg_window(),
        dark_color: || Semantic::DARK.bg_window(),
    },
    GtkTokenSpec {
        const_name: "BG_CANVAS",
        light_hex: "#FAFBFC",
        dark_hex: "#12161A",
        light_color: || Semantic::LIGHT.bg_canvas(),
        dark_color: || Semantic::DARK.bg_canvas(),
    },
    GtkTokenSpec {
        const_name: "BG_SURFACE",
        light_hex: "#F2F4F6",
        dark_hex: "#181C20",
        light_color: || Semantic::LIGHT.bg_surface(),
        dark_color: || Semantic::DARK.bg_surface(),
    },
    GtkTokenSpec {
        const_name: "BG_ELEVATED",
        light_hex: "#FFFFFF",
        dark_hex: "#22282E",
        light_color: || Semantic::LIGHT.bg_elevated(),
        dark_color: || Semantic::DARK.bg_elevated(),
    },
    GtkTokenSpec {
        const_name: "BORDER_DEFAULT",
        light_hex: "#E4E8EC",
        dark_hex: "#2A3137",
        light_color: || Semantic::LIGHT.border_default(),
        dark_color: || Semantic::DARK.border_default(),
    },
    GtkTokenSpec {
        const_name: "BORDER_STRONG",
        light_hex: "#CFD5DA",
        dark_hex: "#3F484F",
        light_color: || Semantic::LIGHT.border_strong(),
        dark_color: || Semantic::DARK.border_strong(),
    },
    GtkTokenSpec {
        const_name: "BORDER_CONTROL",
        light_hex: "#7C858E",
        dark_hex: "#7C858E",
        light_color: || Semantic::LIGHT.border_control(),
        dark_color: || Semantic::DARK.border_control(),
    },
    GtkTokenSpec {
        const_name: "TEXT_PRIMARY",
        light_hex: "#181C20",
        dark_hex: "#FAFBFC",
        light_color: || Semantic::LIGHT.text_primary(),
        dark_color: || Semantic::DARK.text_primary(),
    },
    GtkTokenSpec {
        const_name: "TEXT_SECONDARY",
        light_hex: "#5A636C",
        dark_hex: "#A8B0B8",
        light_color: || Semantic::LIGHT.text_secondary(),
        dark_color: || Semantic::DARK.text_secondary(),
    },
    GtkTokenSpec {
        const_name: "TEXT_TERTIARY",
        light_hex: "#7C858E",
        dark_hex: "#7C858E",
        light_color: || Semantic::LIGHT.text_tertiary(),
        dark_color: || Semantic::DARK.text_tertiary(),
    },
    GtkTokenSpec {
        const_name: "TEXT_DISABLED",
        light_hex: "#A8B0B8",
        dark_hex: "#5A636C",
        light_color: || Semantic::LIGHT.text_disabled(),
        dark_color: || Semantic::DARK.text_disabled(),
    },
    GtkTokenSpec {
        const_name: "ACCENT_FG",
        light_hex: "#7B4F1E",
        dark_hex: "#D69E5C",
        light_color: || Semantic::LIGHT.accent_fg(),
        dark_color: || Semantic::DARK.accent_fg(),
    },
    GtkTokenSpec {
        const_name: "ACCENT_MARK",
        light_hex: "#BD7F3A",
        dark_hex: "#D69E5C",
        light_color: || Semantic::LIGHT.accent_mark(),
        dark_color: || Semantic::DARK.accent_mark(),
    },
    GtkTokenSpec {
        const_name: "ACCENT_FILL",
        light_hex: "#9E6628",
        dark_hex: "#9E6628",
        light_color: || Semantic::LIGHT.accent_fill(),
        dark_color: || Semantic::DARK.accent_fill(),
    },
    GtkTokenSpec {
        const_name: "ACCENT_FILL_HOVER",
        light_hex: "#7B4F1E",
        dark_hex: "#7B4F1E",
        light_color: || Semantic::LIGHT.accent_fill_hover(),
        dark_color: || Semantic::DARK.accent_fill_hover(),
    },
    GtkTokenSpec {
        const_name: "ACCENT_FILL_PRESSED",
        light_hex: "#4A3212",
        dark_hex: "#4A3212",
        light_color: || Semantic::LIGHT.accent_fill_pressed(),
        dark_color: || Semantic::DARK.accent_fill_pressed(),
    },
    GtkTokenSpec {
        const_name: "ACCENT_BG",
        light_hex: "#F4DEC0",
        dark_hex: "#4A3212",
        light_color: || Semantic::LIGHT.accent_bg(),
        dark_color: || Semantic::DARK.accent_bg(),
    },
    GtkTokenSpec {
        const_name: "ACCENT_STRONG",
        light_hex: "#7B4F1E",
        dark_hex: "#E8BE8C",
        light_color: || Semantic::LIGHT.accent_strong(),
        dark_color: || Semantic::DARK.accent_strong(),
    },
    GtkTokenSpec {
        const_name: "FOCUS_RING",
        light_hex: "#BD7F3A",
        dark_hex: "#D69E5C",
        light_color: || Semantic::LIGHT.focus_ring(),
        dark_color: || Semantic::DARK.focus_ring(),
    },
    GtkTokenSpec {
        const_name: "TEXT_ON_ACCENT",
        light_hex: "#FAFBFC",
        dark_hex: "#FAFBFC",
        light_color: || Semantic::LIGHT.text_on_accent(),
        dark_color: || Semantic::DARK.text_on_accent(),
    },
    GtkTokenSpec {
        const_name: "SELECTION_BG",
        light_hex: "#F4DEC0",
        dark_hex: "#4A3212",
        light_color: || Semantic::LIGHT.selection_bg(),
        dark_color: || Semantic::DARK.selection_bg(),
    },
    GtkTokenSpec {
        const_name: "SELECTION_IDLE",
        light_hex: "#E4E8EC",
        dark_hex: "#2A3137",
        light_color: || Semantic::LIGHT.selection_idle(),
        dark_color: || Semantic::DARK.selection_idle(),
    },
    GtkTokenSpec {
        const_name: "BG_INVERSE",
        light_hex: "#181C20",
        dark_hex: "#F2F4F6",
        light_color: || Semantic::LIGHT.bg_inverse(),
        dark_color: || Semantic::DARK.bg_inverse(),
    },
    GtkTokenSpec {
        const_name: "TEXT_INVERSE",
        light_hex: "#FAFBFC",
        dark_hex: "#181C20",
        light_color: || Semantic::LIGHT.text_inverse(),
        dark_color: || Semantic::DARK.text_inverse(),
    },
    GtkTokenSpec {
        const_name: "DANGER_FILL",
        light_hex: "#B23A3A",
        dark_hex: "#B23A3A",
        light_color: || Semantic::LIGHT.danger_fill(),
        dark_color: || Semantic::DARK.danger_fill(),
    },
    GtkTokenSpec {
        const_name: "DANGER_FG",
        light_hex: "#962E2E",
        dark_hex: "#E58A84",
        light_color: || Semantic::LIGHT.danger_fg(),
        dark_color: || Semantic::DARK.danger_fg(),
    },
    GtkTokenSpec {
        const_name: "WARNING_FG",
        light_hex: "#8A5E14",
        dark_hex: "#E2B45C",
        light_color: || Semantic::LIGHT.warning_fg(),
        dark_color: || Semantic::DARK.warning_fg(),
    },
    GtkTokenSpec {
        const_name: "SUCCESS_FG",
        light_hex: "#226B43",
        dark_hex: "#5DBE88",
        light_color: || Semantic::LIGHT.success_fg(),
        dark_color: || Semantic::DARK.success_fg(),
    },
    GtkTokenSpec {
        const_name: "INFO_FG",
        light_hex: "#3B6690",
        dark_hex: "#86AEDA",
        light_color: || Semantic::LIGHT.info_fg(),
        dark_color: || Semantic::DARK.info_fg(),
    },
    GtkTokenSpec {
        const_name: "SUCCESS_FILL",
        light_hex: "#2E8B57",
        dark_hex: "#2E8B57",
        light_color: palette::success_500,
        dark_color: palette::success_500,
    },
    GtkTokenSpec {
        const_name: "WARNING_FILL",
        light_hex: "#C99030",
        dark_hex: "#C99030",
        light_color: palette::warning_500,
        dark_color: palette::warning_500,
    },
];

const FORBIDDEN_GTK_TECH_BLUE_HEXES: &[&str] =
    &["#0078d7", "#005499", "#007ad9", "#268cff", "#3584e4"];

fn is_strict_upper_hex6(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() == 7
        && bytes[0] == b'#'
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(b))
}

fn parse_str_type_and_value(tokens: &[RustTok], mut j: usize, ctx: &str) -> (String, usize) {
    assert_eq!(
        tokens.get(j),
        Some(&RustTok::Punct(':')),
        "{ctx}: expected `:` after const name"
    );
    j += 1;
    assert_eq!(
        tokens.get(j),
        Some(&RustTok::Punct('&')),
        "{ctx}: expected `&str` or `&'static str`"
    );
    j += 1;
    if tokens.get(j) == Some(&RustTok::Punct('\'')) {
        j += 1;
        assert!(
            matches!(tokens.get(j), Some(RustTok::Ident(s)) if s == "static"),
            "{ctx}: expected `'static` lifetime"
        );
        j += 1;
    }
    assert!(
        matches!(tokens.get(j), Some(RustTok::Ident(s)) if s == "str"),
        "{ctx}: expected `str` type"
    );
    j += 1;
    assert_eq!(
        tokens.get(j),
        Some(&RustTok::Punct('=')),
        "{ctx}: expected `=` in const declaration"
    );
    j += 1;
    let val = match tokens.get(j) {
        Some(RustTok::Str(s)) => s.clone(),
        other => panic!("{ctx}: expected string literal value, got {other:?}"),
    };
    j += 1;
    assert_eq!(
        tokens.get(j),
        Some(&RustTok::Punct(';')),
        "{ctx}: expected `;` terminating const declaration"
    );
    (val, j + 1)
}

/// Strictly parse every `pub const <NAME>: &[<'static>] str = "...";` inside
/// `pub mod <mod_name> { ... }`, failing loudly on any hidden non-`pub` `const`
/// or unexpected syntax so a constant can never be silently skipped.
fn parse_pub_str_consts_in_mod(src: &str, mod_name: &str) -> BTreeMap<String, String> {
    let tokens = tokenize_rust(src);
    let header = [
        RustTok::Ident("pub".to_owned()),
        RustTok::Ident("mod".to_owned()),
        RustTok::Ident(mod_name.to_owned()),
    ];
    let blocks = extract_all_blocks(&tokens, &header);
    assert_eq!(
        blocks.len(),
        1,
        "expected exactly one `pub mod {mod_name}` block, found {}",
        blocks.len()
    );
    let block = blocks[0];
    let mut map = BTreeMap::new();
    let mut brace_depth = 0usize;
    let mut i = 0usize;

    while i < block.len() {
        if brace_depth == 0 {
            if matches!(&block[i], RustTok::Ident(s) if s == "pub")
                && matches!(block.get(i + 1), Some(RustTok::Ident(s)) if s == "const")
            {
                let name = match block.get(i + 2) {
                    Some(RustTok::Ident(n)) => n.clone(),
                    other => panic!("pub mod {mod_name}: expected const name, got {other:?}"),
                };
                let ctx = format!("pub mod {mod_name}::const {name}");
                let (val, next) = parse_str_type_and_value(block, i + 3, &ctx);
                assert!(
                    map.insert(name.clone(), val).is_none(),
                    "duplicate const `{name}` in pub mod {mod_name}"
                );
                i = next;
                continue;
            }
            if matches!(&block[i], RustTok::Ident(s) if s == "const") {
                panic!("unexpected non-pub `const` inside `pub mod {mod_name}` at token {i}");
            }
        }
        match block[i] {
            RustTok::Punct('{') => brace_depth += 1,
            RustTok::Punct('}') => brace_depth = brace_depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }

    map
}

/// Extract a top-level `[pub] const <const_name>: &[<'static>] str = "...";`.
fn parse_const_str_value(tokens: &[RustTok], const_name: &str) -> String {
    let mut found = Vec::new();
    let mut brace_depth = 0usize;
    let mut i = 0usize;

    while i < tokens.len() {
        if brace_depth == 0
            && matches!(&tokens[i], RustTok::Ident(s) if s == "const")
            && matches!(tokens.get(i + 1), Some(RustTok::Ident(n)) if n == const_name)
        {
            let ctx = format!("const {const_name}");
            let (val, next) = parse_str_type_and_value(tokens, i + 2, &ctx);
            found.push(val);
            i = next;
            continue;
        }
        match tokens[i] {
            RustTok::Punct('{') => brace_depth += 1,
            RustTok::Punct('}') => brace_depth = brace_depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }

    assert_eq!(
        found.len(),
        1,
        "expected exactly one top-level `const {const_name}: &str`, found {}",
        found.len()
    );
    found.pop().unwrap()
}

/// Parse `const <const_name>: Palette = Palette { ... };`, verifying that every
/// hex color field binds to `<expected_mod>::<UPPER_FIELD>` and returning
/// `(hover_overlay, pressed_overlay)`.
fn parse_palette_overlays(
    tokens: &[RustTok],
    const_name: &str,
    expected_mod: &str,
) -> (String, String) {
    let header = [
        RustTok::Ident("const".to_owned()),
        RustTok::Ident(const_name.to_owned()),
        RustTok::Punct(':'),
        RustTok::Ident("Palette".to_owned()),
        RustTok::Punct('='),
        RustTok::Ident("Palette".to_owned()),
    ];
    let blocks = extract_all_blocks(tokens, &header);
    assert_eq!(
        blocks.len(),
        1,
        "expected exactly one `const {const_name}: Palette = Palette {{ ... }}`, found {}",
        blocks.len()
    );
    let body = blocks[0];
    let mut hover: Option<String> = None;
    let mut pressed: Option<String> = None;
    let mut hex_field_count = 0usize;
    let mut i = 0usize;

    while i < body.len() {
        let field = match &body[i] {
            RustTok::Ident(name) => name.as_str(),
            other => panic!("{const_name}: expected field name, got {other:?}"),
        };
        assert_eq!(
            body.get(i + 1),
            Some(&RustTok::Punct(':')),
            "{const_name}.{field}: expected `:`"
        );
        i += 2;
        if field == "hover_overlay" || field == "pressed_overlay" {
            let val = match body.get(i) {
                Some(RustTok::Str(s)) => s.clone(),
                other => panic!("{const_name}.{field}: expected string literal, got {other:?}"),
            };
            i += 1;
            if field == "hover_overlay" {
                assert!(hover.replace(val).is_none(), "{const_name}: duplicate hover_overlay");
            } else {
                assert!(
                    pressed.replace(val).is_none(),
                    "{const_name}: duplicate pressed_overlay"
                );
            }
        } else {
            let expected_const = field.to_ascii_uppercase();
            assert!(
                matches!(body.get(i), Some(RustTok::Ident(m)) if m == expected_mod),
                "{const_name}.{field}: expected `{expected_mod}::{expected_const}`"
            );
            assert_eq!(body.get(i + 1), Some(&RustTok::Punct(':')));
            assert_eq!(body.get(i + 2), Some(&RustTok::Punct(':')));
            assert!(
                matches!(body.get(i + 3), Some(RustTok::Ident(c)) if *c == expected_const),
                "{const_name}.{field}: expected `{expected_mod}::{expected_const}`, got {:?}",
                body.get(i + 3)
            );
            hex_field_count += 1;
            i += 4;
        }
        if body.get(i) == Some(&RustTok::Punct(',')) {
            i += 1;
        }
    }

    assert_eq!(
        hex_field_count,
        GTK_TOKEN_SPECS.len(),
        "{const_name} must bind all {} canonical hex tokens",
        GTK_TOKEN_SPECS.len()
    );
    (
        hover.unwrap_or_else(|| panic!("{const_name}: missing hover_overlay")),
        pressed.unwrap_or_else(|| panic!("{const_name}: missing pressed_overlay")),
    )
}

/// Extract all `RustTok::Str` values and `RustTok::Ident` names inside the body
/// of a top-level `[pub] fn <fn_name>(...) [-> ...] { ... }`.
fn extract_fn_string_literals(tokens: &[RustTok], fn_name: &str) -> (Vec<String>, Vec<String>) {
    let mut matched = Vec::new();
    let mut brace_depth = 0usize;
    let mut i = 0usize;

    while i < tokens.len() {
        if brace_depth == 0
            && matches!(&tokens[i], RustTok::Ident(s) if s == "fn")
            && matches!(tokens.get(i + 1), Some(RustTok::Ident(n)) if n == fn_name)
        {
            let mut j = i + 2;
            while j < tokens.len() && tokens[j] != RustTok::Punct('{') {
                j += 1;
            }
            assert_eq!(
                tokens.get(j),
                Some(&RustTok::Punct('{')),
                "fn {fn_name}: missing body `{{`"
            );
            let body_start = j + 1;
            let mut depth = 1usize;
            j = body_start;
            while j < tokens.len() && depth > 0 {
                match tokens[j] {
                    RustTok::Punct('{') => depth += 1,
                    RustTok::Punct('}') => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            assert_eq!(depth, 0, "fn {fn_name}: unbalanced braces");
            let body = &tokens[body_start..j - 1];
            let mut strs = Vec::new();
            let mut idents = Vec::new();
            for tok in body {
                match tok {
                    RustTok::Str(s) | RustTok::ByteStr(s) => strs.push(s.clone()),
                    RustTok::Ident(id) => idents.push(id.clone()),
                    _ => {}
                }
            }
            matched.push((strs, idents));
            i = j;
            continue;
        }
        match tokens[i] {
            RustTok::Punct('{') => brace_depth += 1,
            RustTok::Punct('}') => brace_depth = brace_depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }

    assert_eq!(
        matched.len(),
        1,
        "expected exactly one top-level `fn {fn_name}`, found {}",
        matched.len()
    );
    matched.pop().unwrap()
}

/// Collect all `RustTok::Str` and `RustTok::ByteStr` literals outside `mod tests { ... }`.
fn collect_production_string_literals(tokens: &[RustTok]) -> Vec<String> {
    let mut out = Vec::new();
    let mut brace_depth = 0usize;
    let mut i = 0usize;

    while i < tokens.len() {
        if brace_depth == 0
            && matches!(&tokens[i], RustTok::Ident(s) if s == "mod")
            && matches!(tokens.get(i + 1), Some(RustTok::Ident(n)) if n == "tests")
            && tokens.get(i + 2) == Some(&RustTok::Punct('{'))
        {
            let mut depth = 1usize;
            i += 3;
            while i < tokens.len() && depth > 0 {
                match tokens[i] {
                    RustTok::Punct('{') => depth += 1,
                    RustTok::Punct('}') => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            assert_eq!(depth, 0, "unbalanced braces in mod tests");
            continue;
        }

        match &tokens[i] {
            RustTok::Str(s) | RustTok::ByteStr(s) => out.push(s.clone()),
            RustTok::Punct('{') => brace_depth += 1,
            RustTok::Punct('}') => brace_depth = brace_depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }

    out
}

/// Strictly parse CSS `"rgba(r, g, b, a)"` into a linear `Color` via
/// `Color::from_srgb8(r, g, b).with_alpha(a)`.
fn parse_css_rgba(s: &str) -> Color {
    let inner = s
        .strip_prefix("rgba(")
        .and_then(|rest| rest.strip_suffix(')'))
        .unwrap_or_else(|| panic!("expected CSS `rgba(r, g, b, a)`, got {s:?}"));
    let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
    assert_eq!(
        parts.len(),
        4,
        "expected 4 comma-separated components in {s:?}, got {}",
        parts.len()
    );
    let r: u8 = parts[0]
        .parse()
        .unwrap_or_else(|e| panic!("invalid red channel in {s:?}: {e}"));
    let g: u8 = parts[1]
        .parse()
        .unwrap_or_else(|e| panic!("invalid green channel in {s:?}: {e}"));
    let b: u8 = parts[2]
        .parse()
        .unwrap_or_else(|e| panic!("invalid blue channel in {s:?}: {e}"));
    let a: f32 = parts[3]
        .parse()
        .unwrap_or_else(|e| panic!("invalid alpha channel in {s:?}: {e}"));
    assert!(
        a.is_finite() && (0.0..=1.0).contains(&a),
        "alpha out of [0.0, 1.0] in {s:?}: {a}"
    );
    Color::from_srgb8(r, g, b).with_alpha(a)
}

fn resolve_vaahana_atrium_theme_path() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("VAAHANA_ATRIUM_THEME_RS") {
        if !explicit.is_empty() {
            return Some(PathBuf::from(explicit));
        }
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let candidates = [
        manifest.join("../../../girivs82/vaahana/crates/vaahana-agent/src/atrium_theme.rs"),
        manifest.join("../../vaahana/crates/vaahana-agent/src/atrium_theme.rs"),
        PathBuf::from("/home/antigravity/girivs82/vaahana/crates/vaahana-agent/src/atrium_theme.rs"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

#[test]
fn gtk_atrium_theme_token_parity() {
    // 1. Parser self-check on synthetic adversarial Rust source (nested block comments,
    // fake `pub const` inside comments and strings, `&str` + `&'static str`, line continuation,
    // raw strings `r"..."`/`r#"..."#`, and byte/C strings `b"..."`/`br#"..."#`/`c"..."`/`cr#"..."#`).
    let synthetic = r###"
        /* outer /* pub const FAKE_COMMENT: &str = "#0078D7"; */ still comment */
        // pub const FAKE_LINE_COMMENT: &str = "#0078D7";
        const DECOY: &str = "pub const FAKE_IN_STR: &str = \"#0078D7\";";
        const CONTINUATION: &str = "line1\n\
            line2";
        const RAW_RULES: &str = r#"box-shadow: none; content: "ok";"#;
        const RAW_PLAIN: &str = r"filter: none;";
        pub mod synth {
            /* pub const SKIPPED: &str = "#000000"; */
            pub const A: &str = "#112233";
            pub const B: &'static str = r#"#445566"#;
        }
        fn sneaky_literals() {
            let _r = r#"raw @media #0078D7"#;
            let _b = b"byte \x230078D7 @media";
            let _br = br#"raw-byte #0078D7 --window-bg-color"#;
            let _c = c"cstr \u{0023}0078D7";
            let _cr = cr#"raw-cstr #0078D7 @media"#;
        }
    "###;
    let parsed_synth = parse_pub_str_consts_in_mod(synthetic, "synth");
    assert_eq!(parsed_synth.len(), 2);
    assert_eq!(parsed_synth.get("A").map(String::as_str), Some("#112233"));
    assert_eq!(parsed_synth.get("B").map(String::as_str), Some("#445566"));
    let synth_tokens = tokenize_rust(synthetic);
    assert_eq!(
        parse_const_str_value(&synth_tokens, "CONTINUATION"),
        "line1\nline2"
    );
    assert_eq!(
        parse_const_str_value(&synth_tokens, "RAW_RULES"),
        "box-shadow: none; content: \"ok\";"
    );
    assert_eq!(
        parse_const_str_value(&synth_tokens, "RAW_PLAIN"),
        "filter: none;"
    );
    let synth_prod_strs = collect_production_string_literals(&synth_tokens);
    let (synth_fn_strs, _) = extract_fn_string_literals(&synth_tokens, "sneaky_literals");
    for expected_sneaky in [
        "raw @media #0078D7",
        "byte #0078D7 @media",
        "raw-byte #0078D7 --window-bg-color",
        "cstr #0078D7",
        "raw-cstr #0078D7 @media",
    ] {
        assert!(
            synth_prod_strs.iter().any(|s| s == expected_sneaky),
            "collect_production_string_literals missed {expected_sneaky:?}"
        );
        assert!(
            synth_fn_strs.iter().any(|s| s == expected_sneaky),
            "extract_fn_string_literals missed {expected_sneaky:?}"
        );
    }
    assert!(
        synth_prod_strs
            .iter()
            .any(|s| s == "box-shadow: none; content: \"ok\";"),
        "collect_production_string_literals missed raw const string"
    );
    // Verify byte/C strings remain distinct (`ByteStr`) so `&str` const parsing rejects them.
    let byte_const_tokens = tokenize_rust(r##"const B: &[u8] = b"#0078D7"; const BR: &[u8] = br#"ok"#;"##);
    assert!(byte_const_tokens.contains(&RustTok::ByteStr("#0078D7".to_owned())));
    assert!(byte_const_tokens.contains(&RustTok::ByteStr("ok".to_owned())));
    assert!(
        !byte_const_tokens.iter().any(|t| matches!(t, RustTok::Str(_))),
        "byte strings must tokenize as ByteStr, never Str"
    );

    // 2. Unconditional canonical Atrium GTK token table (31 Light + 31 Dark tokens),
    // 4 rgba() state overlays, §14/§17 geometry metrics, and zero tech-blue invariant.
    assert_eq!(GTK_TOKEN_SPECS.len(), 31);
    let mut expected_keys = BTreeSet::new();
    for spec in GTK_TOKEN_SPECS {
        assert!(
            expected_keys.insert(spec.const_name.to_owned()),
            "duplicate key in GTK_TOKEN_SPECS: {}",
            spec.const_name
        );
        for (mode, hex, color_fn) in [
            ("light", spec.light_hex, spec.light_color),
            ("dark", spec.dark_hex, spec.dark_color),
        ] {
            assert!(
                is_strict_upper_hex6(hex),
                "canonical {mode}::{} must be uppercase #RRGGBB, got {hex:?}",
                spec.const_name
            );
            let from_hex = Color::from_hex(hex);
            let canonical = color_fn();
            assert_color_bits_eq(
                &format!("GTK canonical {mode}::{}", spec.const_name),
                from_hex,
                canonical,
            );
            let r = u8::from_str_radix(&hex[1..3], 16).unwrap();
            let g = u8::from_str_radix(&hex[3..5], 16).unwrap();
            let b = u8::from_str_radix(&hex[5..7], 16).unwrap();
            let manual = Color::rgba(
                iec_srgb_to_linear(r),
                iec_srgb_to_linear(g),
                iec_srgb_to_linear(b),
                1.0,
            );
            assert_color_bits_eq(
                &format!("GTK IEC sRGB->linear {mode}::{}", spec.const_name),
                from_hex,
                manual,
            );
            let lower = hex.to_ascii_lowercase();
            for forbidden in FORBIDDEN_GTK_TECH_BLUE_HEXES {
                assert_ne!(
                    lower, *forbidden,
                    "GTK token {mode}::{} matched forbidden tech-blue {forbidden}",
                    spec.const_name
                );
            }
        }
    }

    assert_color_bits_eq(
        "GTK LIGHT hover_overlay",
        parse_css_rgba("rgba(24, 28, 32, 0.06)"),
        Semantic::LIGHT.state_hover(),
    );
    assert_color_bits_eq(
        "GTK LIGHT pressed_overlay",
        parse_css_rgba("rgba(24, 28, 32, 0.10)"),
        Semantic::LIGHT.state_pressed(),
    );
    assert_color_bits_eq(
        "GTK DARK hover_overlay",
        parse_css_rgba("rgba(250, 251, 252, 0.08)"),
        Semantic::DARK.state_hover(),
    );
    assert_color_bits_eq(
        "GTK DARK pressed_overlay",
        parse_css_rgba("rgba(250, 251, 252, 0.12)"),
        Semantic::DARK.state_pressed(),
    );

    assert_eq!(radius::SM, 6.0);
    assert_eq!(radius::MD, 8.0);
    assert_eq!(size::BUTTON_HEIGHT_DEFAULT, 32.0);
    assert_eq!(size::TOOLBAR, 40.0);

    // 3. Cross-repo sibling verification against Vaahana `atrium_theme.rs` when present.
    let Some(theme_path) = resolve_vaahana_atrium_theme_path() else {
        return;
    };
    let src = std::fs::read_to_string(&theme_path).unwrap_or_else(|e| {
        panic!(
            "failed to read Vaahana atrium_theme.rs at {}: {e}",
            theme_path.display()
        )
    });

    let light_map = parse_pub_str_consts_in_mod(&src, "light");
    let dark_map = parse_pub_str_consts_in_mod(&src, "dark");
    assert_eq!(
        light_map.len(),
        31,
        "atrium_theme.rs pub mod light must define exactly 31 tokens"
    );
    assert_eq!(
        dark_map.len(),
        31,
        "atrium_theme.rs pub mod dark must define exactly 31 tokens"
    );
    let light_keys: BTreeSet<String> = light_map.keys().cloned().collect();
    let dark_keys: BTreeSet<String> = dark_map.keys().cloned().collect();
    assert_eq!(
        light_keys, expected_keys,
        "atrium_theme.rs pub mod light key set drifted from canonical GTK_TOKEN_SPECS"
    );
    assert_eq!(
        dark_keys, expected_keys,
        "atrium_theme.rs pub mod dark key set drifted from canonical GTK_TOKEN_SPECS"
    );

    for spec in GTK_TOKEN_SPECS {
        let actual_light = &light_map[spec.const_name];
        let actual_dark = &dark_map[spec.const_name];
        assert_eq!(
            actual_light, spec.light_hex,
            "atrium_theme.rs light::{} drifted from pergola canonical hex",
            spec.const_name
        );
        assert_eq!(
            actual_dark, spec.dark_hex,
            "atrium_theme.rs dark::{} drifted from pergola canonical hex",
            spec.const_name
        );
        assert_color_bits_eq(
            &format!("atrium_theme.rs light::{}", spec.const_name),
            Color::from_hex(actual_light),
            (spec.light_color)(),
        );
        assert_color_bits_eq(
            &format!("atrium_theme.rs dark::{}", spec.const_name),
            Color::from_hex(actual_dark),
            (spec.dark_color)(),
        );
    }

    let tokens = tokenize_rust(&src);
    let (light_hover, light_pressed) = parse_palette_overlays(&tokens, "LIGHT_PALETTE", "light");
    let (dark_hover, dark_pressed) = parse_palette_overlays(&tokens, "DARK_PALETTE", "dark");
    assert_color_bits_eq(
        "atrium_theme.rs LIGHT_PALETTE.hover_overlay",
        parse_css_rgba(&light_hover),
        Semantic::LIGHT.state_hover(),
    );
    assert_color_bits_eq(
        "atrium_theme.rs LIGHT_PALETTE.pressed_overlay",
        parse_css_rgba(&light_pressed),
        Semantic::LIGHT.state_pressed(),
    );
    assert_color_bits_eq(
        "atrium_theme.rs DARK_PALETTE.hover_overlay",
        parse_css_rgba(&dark_hover),
        Semantic::DARK.state_hover(),
    );
    assert_color_bits_eq(
        "atrium_theme.rs DARK_PALETTE.pressed_overlay",
        parse_css_rgba(&dark_pressed),
        Semantic::DARK.state_pressed(),
    );

    let geom = parse_const_str_value(&tokens, "GTK4_GEOMETRY_RULES");
    for required_rule in [
        "box-shadow: none;",
        "filter: none;",
        "border-radius: 6px;",
        "border-radius: 8px;",
        "min-height: 32px;",
        "min-height: 40px;",
    ] {
        assert!(
            geom.contains(required_rule),
            "atrium_theme.rs GTK4_GEOMETRY_RULES missing required rule `{required_rule}`"
        );
    }

    let (gtk4_strs, gtk4_idents) = extract_fn_string_literals(&tokens, "gtk4_css");
    assert!(
        gtk4_strs
            .iter()
            .any(|s| s.contains("@media (prefers-color-scheme: dark)")),
        "atrium_theme.rs gtk4_css must emit `@media (prefers-color-scheme: dark)`"
    );
    for req_ident in ["GTK4_GEOMETRY_RULES", "LIGHT_PALETTE", "DARK_PALETTE"] {
        assert!(
            gtk4_idents.iter().any(|id| id == req_ident),
            "atrium_theme.rs gtk4_css must reference `{req_ident}`"
        );
    }

    let (_gtk4_dark_strs, gtk4_dark_idents) = extract_fn_string_literals(&tokens, "gtk4_dark_css");
    for req_ident in ["GTK4_GEOMETRY_RULES", "DARK_PALETTE"] {
        assert!(
            gtk4_dark_idents.iter().any(|id| id == req_ident),
            "atrium_theme.rs gtk4_dark_css must reference `{req_ident}`"
        );
    }

    let (gtk3_strs, _gtk3_idents) = extract_fn_string_literals(&tokens, "gtk3_css_for");
    let gtk3_joined = gtk3_strs.join("\n");
    for req_rule in [
        "box-shadow: none;",
        "border-radius: 6px;",
        "border-radius: 8px;",
    ] {
        assert!(
            gtk3_joined.contains(req_rule),
            "atrium_theme.rs gtk3_css_for missing required rule `{req_rule}`"
        );
    }
    for forbidden_gtk3 in ["@media", "--window-bg-color"] {
        assert!(
            !gtk3_joined.contains(forbidden_gtk3),
            "atrium_theme.rs gtk3_css_for must not contain GTK4-only `{forbidden_gtk3}`"
        );
    }

    // Production string-literal scan outside `mod tests`: zero forbidden tech-blue hexes.
    for prod_str in collect_production_string_literals(&tokens) {
        let lower = prod_str.to_ascii_lowercase();
        for forbidden in FORBIDDEN_GTK_TECH_BLUE_HEXES {
            assert!(
                !lower.contains(forbidden),
                "atrium_theme.rs production string literal contains forbidden tech-blue `{forbidden}`"
            );
        }
    }
}

/// Canonical Qt / KDE forbidden tech-blue hexes (Fusion/Breeze/Windows/Adwaita blues).
const FORBIDDEN_QT_TECH_BLUE_HEXES: &[&str] = &[
    "#308cc6", "#0078d7", "#3584e4", "#3daee9", "#1d99f3", "#0067c0",
];

#[test]
fn qt_atrium_theme_token_parity() {
    // 1. Verify canonical Light & Dark Qt QPalette / QtQuick / KColorScheme RGB mappings
    //    stay locked to `pergola::theme::tokens::Semantic`.
    let light_pairs: &[(&str, Color, &str)] = &[
        ("Window", Semantic::LIGHT.bg_canvas(), "#FAFBFC"),
        ("WindowText", Semantic::LIGHT.text_primary(), "#181C20"),
        ("Base", Semantic::LIGHT.bg_elevated(), "#FFFFFF"),
        ("AlternateBase", Semantic::LIGHT.bg_surface(), "#F2F4F6"),
        ("Highlight", Semantic::LIGHT.accent_fill(), "#9E6628"),
        ("HighlightedText", Semantic::LIGHT.text_on_accent(), "#FAFBFC"),
        ("Link", Semantic::LIGHT.accent_fg(), "#7B4F1E"),
        ("LinkVisited", Semantic::LIGHT.accent_strong(), "#7B4F1E"),
        ("ToolTipBase", Semantic::LIGHT.bg_inverse(), "#181C20"),
        ("ToolTipText", Semantic::LIGHT.text_inverse(), "#FAFBFC"),
        ("PlaceholderText", Semantic::LIGHT.text_tertiary(), "#7C858E"),
        ("Mid", Semantic::LIGHT.border_default(), "#E4E8EC"),
        ("Dark", Semantic::LIGHT.border_strong(), "#CFD5DA"),
    ];
    let dark_pairs: &[(&str, Color, &str)] = &[
        ("Window", Semantic::DARK.bg_canvas(), "#12161A"),
        ("WindowText", Semantic::DARK.text_primary(), "#FAFBFC"),
        ("Base", Semantic::DARK.bg_elevated(), "#22282E"),
        ("AlternateBase", Semantic::DARK.bg_surface(), "#181C20"),
        ("Highlight", Semantic::DARK.accent_fill(), "#9E6628"),
        ("HighlightedText", Semantic::DARK.text_on_accent(), "#FAFBFC"),
        ("Link", Semantic::DARK.accent_fg(), "#D69E5C"),
        ("LinkVisited", Semantic::DARK.accent_strong(), "#E8BE8C"),
        ("ToolTipBase", Semantic::DARK.bg_inverse(), "#F2F4F6"),
        ("ToolTipText", Semantic::DARK.text_inverse(), "#181C20"),
        ("PlaceholderText", Semantic::DARK.text_tertiary(), "#7C858E"),
        ("Mid", Semantic::DARK.border_default(), "#2A3137"),
        ("Dark", Semantic::DARK.border_strong(), "#3F484F"),
    ];
    for (mode, pairs) in [("light", light_pairs), ("dark", dark_pairs)] {
        for &(role, canonical, hex) in pairs {
            assert_color_bits_eq(
                &format!("Qt {mode} QPalette::{role}"),
                Color::from_hex(hex),
                canonical,
            );
            let low = hex.to_ascii_lowercase();
            for forbidden in FORBIDDEN_QT_TECH_BLUE_HEXES {
                assert_ne!(
                    low, *forbidden,
                    "Qt {mode} QPalette::{role} matched forbidden tech-blue {forbidden}"
                );
            }
        }
    }

    // 2. Cross-repo sibling verification against Vaahana `atrium_qt_theme.rs` when present.
    let Some(theme_path) = resolve_vaahana_atrium_theme_path() else {
        return;
    };
    let qt_path = theme_path.with_file_name("atrium_qt_theme.rs");
    let src = std::fs::read_to_string(&qt_path).unwrap_or_else(|e| {
        panic!(
            "failed to read Vaahana atrium_qt_theme.rs at {}: {e}",
            qt_path.display()
        )
    });
    let tokens = tokenize_rust(&src);

    // Must consume single-source-of-truth LIGHT_PALETTE & DARK_PALETTE from atrium_theme.
    let (_stage_strs, stage_idents) = extract_fn_string_literals(&tokens, "stage_at");
    for req in ["LIGHT_PALETTE", "DARK_PALETTE", "qtct_color_scheme", "qt_qss"] {
        assert!(
            stage_idents.iter().any(|id| id == req),
            "atrium_qt_theme.rs stage_at must reference `{req}`"
        );
    }

    // QSS must enforce flat Atrium geometry (6 px controls, 8 px popups/menus, 1 px hairlines).
    let (qss_strs, _) = extract_fn_string_literals(&tokens, "qt_qss");
    let qss_joined = qss_strs.join("\n");
    for req_rule in [
        "border-radius: 6px;",
        "border-radius: 8px;",
        "QPushButton:default",
        "QCheckBox::indicator:checked",
        "QRadioButton::indicator:checked",
        "QComboBox::down-arrow",
        "image: url(",
        "QProgressBar::chunk",
        "QSlider::sub-page:horizontal",
        "QTabBar::tab:selected",
    ] {
        assert!(
            qss_joined.contains(req_rule),
            "atrium_qt_theme.rs qt_qss missing required Atrium rule `{req_rule}`"
        );
    }

    // qtct_conf, qtquickcontrols2_conf, and kdeglobals_conf must enforce Fusion + IBM Plex + Phosphor.
    let (qtct_strs, _) = extract_fn_string_literals(&tokens, "qtct_conf");
    let qtct_joined = qtct_strs.join("\n");
    assert!(qtct_joined.contains("style=Fusion"));
    assert!(qtct_joined.contains("custom_palette=true"));
    assert!(qtct_joined.contains("stylesheets="));

    let (qc_strs, _) = extract_fn_string_literals(&tokens, "qtquickcontrols2_conf");
    let qc_joined = qc_strs.join("\n");
    assert!(qc_joined.contains("Style=Fusion"));
    assert!(qc_joined.contains("[Fusion\\Palette]"));

    let (kde_strs, _) = extract_fn_string_literals(&tokens, "kdeglobals_conf");
    let kde_joined = kde_strs.join("\n");
    assert!(kde_joined.contains("widgetStyle=Fusion"));
    assert!(kde_joined.contains("[Colors:Window]"));
    assert!(kde_joined.contains("[Colors:Selection]"));

    assert_eq!(
        parse_const_str_value(&tokens, "QT_FONT_SANS"),
        "IBM Plex Sans,10.5,-1,5,50,0,0,0,0,0"
    );
    assert_eq!(
        parse_const_str_value(&tokens, "QT_FONT_MONO"),
        "IBM Plex Mono,10,-1,5,50,0,0,0,0,0"
    );

    // Zero tech-blue hexes and zero Qt CSS gradients in production string literals.
    for prod_str in collect_production_string_literals(&tokens) {
        let lower = prod_str.to_ascii_lowercase();
        for forbidden in FORBIDDEN_QT_TECH_BLUE_HEXES {
            assert!(
                !lower.contains(forbidden),
                "atrium_qt_theme.rs production string contains forbidden tech-blue `{forbidden}`"
            );
        }
        for forbidden_fx in ["qlineargradient", "qradialgradient", "qconicalgradient"] {
            assert!(
                !lower.contains(forbidden_fx),
                "atrium_qt_theme.rs production string contains forbidden gradient `{forbidden_fx}`"
            );
        }
    }
}

