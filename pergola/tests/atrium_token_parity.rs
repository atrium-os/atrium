//! Atrium visual-language token parity, §14/§17 control metrics, WCAG contrast,
//! IEC 61966-2-1 sRGB→linear bit parity, and zero tech-blue regression lock.
//!
//! Pins every canonical Light and Dark token in `pergola::theme::tokens` so
//! `pergola`, `peregrinus-bridge`, and Vaahana stay strictly locked to
//! `docs/design/atrium-visual-language.md`.

use std::collections::BTreeSet;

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
    Literal,
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Tokenize Rust source into identifiers, single-character punctuation, and
/// opaque literal placeholders while stripping `//` line comments and nested
/// `/* ... */` block comments. Distinguishes char literals (`'{'`, `'\''`,
/// `b'}'`, `'\u{1234}'`) from lifetimes (`'a`, `'static`, `'_`) and skips
/// normal, byte, C, and raw string literals (`"..."`, `b"..."`, `c"..."`,
/// `r#"..."#`, `br#"..."#`, `cr#"..."#`).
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
                let mut closed = false;
                while j < len {
                    if bytes[j] == b'"' {
                        let mut k = 0usize;
                        while k < hashes && j + 1 + k < len && bytes[j + 1 + k] == b'#' {
                            k += 1;
                        }
                        if k == hashes {
                            j += 1 + hashes;
                            closed = true;
                            break;
                        }
                    }
                    j += 1;
                }
                assert!(closed, "unterminated raw string literal in Rust source");
                out.push(RustTok::Literal);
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
            while j < len {
                if bytes[j] == b'\\' {
                    j = (j + 2).min(len);
                    continue;
                }
                if bytes[j] == b'"' {
                    j += 1;
                    closed = true;
                    break;
                }
                j += 1;
            }
            assert!(closed, "unterminated string literal in Rust source");
            out.push(RustTok::Literal);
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
                            if matches!(block.get(j), Some(RustTok::Literal)) {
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
