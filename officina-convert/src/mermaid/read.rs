//! Hardened clean-room Mermaid (`.mmd`) parser -> native `officina_diagram::model::Diagram`.
//!
//! Enforces strict hostile-input ceilings before allocation (`MAX_INPUT_BYTES`,
//! `MAX_TOKENS`, `MAX_NODES`, `MAX_EDGES`, `MAX_SUBGRAPH_DEPTH`, valid UTF-8,
//! no control-character bombs), builds native shapes, containers, and glued 1D
//! connectors, and runs `officina_diagram::layout::auto_layout_ops` (or a clean
//! timeline layout for `sequenceDiagram`) so every imported `.mmd` opens as a
//! non-overlapping, orthogonally routed `.odiagram`.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use officina_core::history::Op as _;
use officina_diagram::layout::{
    auto_layout_ops, fit_page_to_content_ops, LayoutAlgorithm, LayoutDir, LayoutOptions,
};
use officina_diagram::model::*;

use crate::report::{Kind, Report};

/// Maximum accepted raw input size (8 MiB).
pub const MAX_INPUT_BYTES: usize = 8 << 20;
/// Maximum lexical tokens processed from one Mermaid file.
pub const MAX_TOKENS: usize = 200_000;
/// Maximum nodes / participants / classes / entities created.
pub const MAX_NODES: usize = 4_096;
/// Maximum edges / messages / relationships created.
pub const MAX_EDGES: usize = 16_384;
/// Maximum nested subgraph / block depth.
pub const MAX_SUBGRAPH_DEPTH: usize = 32;

const MAX_LABEL_BYTES: usize = 4_096;
const MAX_STYLES: usize = 4_096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MermaidError {
    InvalidUtf8,
    ControlChar,
    Limit(String),
    Syntax(String),
}

impl fmt::Display for MermaidError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MermaidError::InvalidUtf8 => write!(f, "Mermaid input is not valid UTF-8"),
            MermaidError::ControlChar => write!(f, "Mermaid input contains disallowed control characters"),
            MermaidError::Limit(m) => write!(f, "Mermaid limit exceeded: {m}"),
            MermaidError::Syntax(m) => write!(f, "Mermaid syntax error: {m}"),
        }
    }
}

impl std::error::Error for MermaidError {}

/// Import statistics and structured fidelity report returned alongside a read diagram.
#[derive(Debug, Default)]
pub struct Loaded {
    pub report: Report,
    pub pages: u64,
    pub shapes: u64,
    pub nodes: u64,
    pub edges: u64,
}

// ── Shared shape, color & layout helpers (reused by `dot::read`) ─────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum NodeShapeKind {
    #[default]
    Rect,
    Rounded,
    Stadium,
    Diamond,
    Cylinder,
    Circle,
    Ellipse,
    Subroutine,
    Hexagon,
    Parallelogram,
    Plaintext,
}

pub(crate) fn truncate_label(raw: &str, max_bytes: usize, report: &mut Report) -> String {
    if raw.len() <= max_bytes {
        return raw.to_string();
    }
    report.note(Kind::Dropped, "oversized diagram label truncated to 4 KiB");
    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    raw[..end].to_string()
}

pub(crate) fn truncate_name(raw: &str) -> String {
    if raw.len() <= MAX_NAME_BYTES {
        return raw.to_string();
    }
    let mut end = MAX_NAME_BYTES;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    raw[..end].to_string()
}

/// Checks UTF-8 validity and rejects NUL / disallowed ASCII control characters.
pub(crate) fn validate_text_input(data: &[u8], max_bytes: usize) -> Result<&str, &'static str> {
    if data.len() > max_bytes {
        return Err("limit");
    }
    let text = std::str::from_utf8(data).map_err(|_| "utf8")?;
    for c in text.chars() {
        if c == '\0' || (c.is_control() && !matches!(c, '\t' | '\n' | '\r' | '\x0c')) {
            return Err("ctrl");
        }
    }
    Ok(text)
}

/// Normalizes `<br>`, `<br/>`, `<br />`, and `\n` escape sequences into real newlines,
/// stopping once `out` exceeds `MAX_LABEL_BYTES` to prevent oversized allocation.
pub(crate) fn normalize_label_breaks(s: &str) -> String {
    let cap = MAX_LABEL_BYTES.saturating_add(16);
    let mut out = String::with_capacity(s.len().min(cap));
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && out.len() < cap {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'n' | b'l' | b'r' => {
                    out.push('\n');
                    i += 2;
                    continue;
                }
                b't' => {
                    out.push('\t');
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        if bytes[i] == b'<' {
            let rem = &s[i..];
            let win = &rem.as_bytes()[..rem.len().min(17)];
            if let Some(close) = win.iter().position(|&b| b == b'>') {
                let tag = rem[1..close].trim().to_ascii_lowercase();
                if tag == "br" || tag == "br/" || tag == "br /" {
                    out.push('\n');
                    i += close + 1;
                    continue;
                }
            }
        }
        if let Some(ch) = s[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Parses CSS hex (`#RGB`, `#RRGGBB`, `#RRGGBBAA`), `rgb(r,g,b)`, or common CSS/X11 named colors.
pub(crate) fn parse_color_value(raw: &str) -> Option<Color> {
    let s = raw.trim().trim_matches('"').trim_matches('\'');
    if s.is_empty() || s.eq_ignore_ascii_case("none") || s.eq_ignore_ascii_case("transparent") {
        return None;
    }
    if let Some(hex) = s.strip_prefix('#') {
        if !hex.is_ascii() {
            return None;
        }
        return match hex.len() {
            3 => {
                let r = u8::from_str_radix(&hex[0..1], 16).ok()?;
                let g = u8::from_str_radix(&hex[1..2], 16).ok()?;
                let b = u8::from_str_radix(&hex[2..3], 16).ok()?;
                Some(Color::rgb(r * 17, g * 17, b * 17))
            }
            6 => {
                let v = u32::from_str_radix(hex, 16).ok()?;
                Some(Color::Rgba((v << 8) | 0xFF))
            }
            8 => {
                let v = u32::from_str_radix(hex, 16).ok()?;
                Some(Color::Rgba(v))
            }
            _ => None,
        };
    }
    let lower = s.to_ascii_lowercase();
    if let Some(inner) = lower
        .strip_prefix("rgb(")
        .and_then(|r| r.strip_suffix(')'))
    {
        let parts: Vec<u8> = inner
            .split(',')
            .filter_map(|p| p.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .map(|v| v.round().clamp(0.0, 255.0) as u8)
            .collect();
        if parts.len() == 3 {
            return Some(Color::rgb(parts[0], parts[1], parts[2]));
        }
    }
    // Strip trailing X11 shade suffix digits (e.g. "lightblue2" -> "lightblue") if exact name not found.
    named_color_rgb(&lower)
        .or_else(|| {
            let trimmed = lower.trim_end_matches(|c: char| c.is_ascii_digit());
            (!trimmed.is_empty() && trimmed.len() < lower.len())
                .then(|| named_color_rgb(trimmed))
                .flatten()
        })
        .map(|rgb| Color::Rgba((rgb << 8) | 0xFF))
}

fn named_color_rgb(name: &str) -> Option<u32> {
    Some(match name {
        "black" => 0x000000,
        "white" => 0xFFFFFF,
        "red" => 0xDC2626,
        "darkred" | "crimson" | "firebrick" | "maroon" => 0x991B1B,
        "lightcoral" | "salmon" | "coral" | "tomato" => 0xF87171,
        "mistyrose" | "pink" | "lightpink" => 0xFBCFE8,
        "orange" | "darkorange" => 0xF97316,
        "peachpuff" | "moccasin" | "bisque" | "wheat" => 0xFED7AA,
        "gold" | "yellow" => 0xFACC15,
        "lightyellow" | "lemonchiffon" | "ivory" | "beige" | "khaki" => 0xFEF9C3,
        "green" | "forestgreen" | "seagreen" => 0x16A34A,
        "darkgreen" | "olive" => 0x166534,
        "lightgreen" | "palegreen" | "mintcream" | "honeydew" | "springgreen" | "lime" | "yellowgreen" => 0xBBF7D0,
        "teal" | "darkcyan" | "cyan" | "aqua" | "turquoise" | "paleturquoise" | "lightcyan" => 0x06B6D4,
        "blue" | "royalblue" | "dodgerblue" | "steelblue" => 0x2563EB,
        "darkblue" | "navy" | "midnightblue" => 0x1E3A8A,
        "lightblue" | "skyblue" | "lightskyblue" | "aliceblue" | "powderblue" | "azure" => 0xDBEAFE,
        "indigo" | "slateblue" => 0x4F46E5,
        "purple" | "darkviolet" | "blueviolet" | "mediumpurple" => 0x7C3AED,
        "lavender" | "plum" | "thistle" | "orchid" | "violet" | "magenta" | "fuchsia" => 0xE9D5FF,
        "brown" | "sienna" | "chocolate" | "tan" => 0x92400E,
        "gray" | "grey" | "dimgray" | "dimgrey" | "slategray" | "slategrey" => 0x6B7280,
        "darkgray" | "darkgrey" | "charcoal" => 0x374151,
        "lightgray" | "lightgrey" | "silver" | "gainsboro" | "whitesmoke" | "snow" => 0xE5E7EB,
        _ => return None,
    })
}

pub(crate) fn estimate_node_size(label: &str, kind: NodeShapeKind) -> (f64, f64) {
    let mut max_chars = 0usize;
    let mut lines = 0usize;
    for line in label.lines() {
        lines += 1;
        max_chars = max_chars.max(line.chars().count());
    }
    let lines = lines.max(1);
    let text_w = (max_chars as f64) * 0.088 + 0.45;
    let text_h = (lines as f64) * 0.21 + 0.32;
    match kind {
        NodeShapeKind::Diamond => (
            (text_w * 1.35).clamp(1.4, 4.8),
            (text_h * 1.45).clamp(0.95, 3.2),
        ),
        NodeShapeKind::Circle => {
            let side = text_w.max(text_h).clamp(0.9, 3.2);
            (side, side)
        }
        NodeShapeKind::Cylinder => (
            text_w.clamp(1.3, 4.2),
            (text_h + 0.25).clamp(0.85, 3.2),
        ),
        NodeShapeKind::Hexagon | NodeShapeKind::Stadium | NodeShapeKind::Parallelogram => (
            (text_w + 0.3).clamp(1.4, 4.5),
            text_h.clamp(0.6, 3.0),
        ),
        NodeShapeKind::Subroutine => (
            (text_w + 0.35).clamp(1.5, 4.6),
            text_h.clamp(0.6, 3.0),
        ),
        _ => (text_w.clamp(1.25, 4.5), text_h.clamp(0.58, 3.5)),
    }
}

pub(crate) fn build_node_shape(
    id: ShapeId,
    name: &str,
    label: &str,
    kind: NodeShapeKind,
    fill_override: Option<Fill>,
    stroke_override: Option<Stroke>,
    text_color: Option<Color>,
) -> Shape {
    let (w, h) = estimate_node_size(label, kind);
    let mut s = Shape::new_rect(id, 0.5, 0.5, w, h);
    s.name = truncate_name(name);

    let default_fill = match kind {
        NodeShapeKind::Plaintext => Fill::None,
        NodeShapeKind::Diamond => Fill::Solid(Color::rgb(0xFE, 0xF3, 0xC7)),
        NodeShapeKind::Cylinder => Fill::Solid(Color::rgb(0xE0, 0xF2, 0xFE)),
        NodeShapeKind::Stadium | NodeShapeKind::Circle => Fill::Solid(Color::rgb(0xEC, 0xFD, 0xF5)),
        NodeShapeKind::Hexagon => Fill::Solid(Color::rgb(0xF3, 0xE8, 0xFF)),
        _ => Fill::Solid(Color::rgb(0xF8, 0xFA, 0xFC)),
    };
    let mut stroke = stroke_override.unwrap_or_else(|| {
        if kind == NodeShapeKind::Plaintext {
            Stroke::none()
        } else {
            Stroke {
                color: Some(Color::rgb(0x33, 0x41, 0x55)),
                width_pt: 1.0,
                ..Default::default()
            }
        }
    });

    match kind {
        NodeShapeKind::Rect | NodeShapeKind::Plaintext => {
            s.geoms = vec![GeomSection::unit_rect()];
        }
        NodeShapeKind::Rounded => {
            s.geoms = vec![GeomSection::unit_rect()];
            if stroke.rounding_in <= 0.0 {
                stroke.rounding_in = 0.14;
            }
        }
        NodeShapeKind::Stadium => {
            s.geoms = vec![GeomSection::unit_rect()];
            stroke.rounding_in = (h * 0.48).max(0.2);
        }
        NodeShapeKind::Diamond => {
            s.geoms = vec![GeomSection {
                ix: 0,
                rows: vec![
                    GeomRow::RelMoveTo { x: 0.5, y: 0.0 },
                    GeomRow::RelLineTo { x: 1.0, y: 0.5 },
                    GeomRow::RelLineTo { x: 0.5, y: 1.0 },
                    GeomRow::RelLineTo { x: 0.0, y: 0.5 },
                    GeomRow::RelLineTo { x: 0.5, y: 0.0 },
                ],
                ..Default::default()
            }];
        }
        NodeShapeKind::Circle | NodeShapeKind::Ellipse => {
            s.geoms = vec![GeomSection::unit_ellipse(w, h)];
        }
        NodeShapeKind::Hexagon => {
            s.geoms = vec![GeomSection {
                ix: 0,
                rows: vec![
                    GeomRow::RelMoveTo { x: 0.15, y: 0.0 },
                    GeomRow::RelLineTo { x: 0.85, y: 0.0 },
                    GeomRow::RelLineTo { x: 1.0, y: 0.5 },
                    GeomRow::RelLineTo { x: 0.85, y: 1.0 },
                    GeomRow::RelLineTo { x: 0.15, y: 1.0 },
                    GeomRow::RelLineTo { x: 0.0, y: 0.5 },
                    GeomRow::RelLineTo { x: 0.15, y: 0.0 },
                ],
                ..Default::default()
            }];
        }
        NodeShapeKind::Parallelogram => {
            s.geoms = vec![GeomSection {
                ix: 0,
                rows: vec![
                    GeomRow::RelMoveTo { x: 0.15, y: 0.0 },
                    GeomRow::RelLineTo { x: 1.0, y: 0.0 },
                    GeomRow::RelLineTo { x: 0.85, y: 1.0 },
                    GeomRow::RelLineTo { x: 0.0, y: 1.0 },
                    GeomRow::RelLineTo { x: 0.15, y: 0.0 },
                ],
                ..Default::default()
            }];
        }
        NodeShapeKind::Subroutine => {
            s.geoms = vec![
                GeomSection::unit_rect(),
                GeomSection {
                    ix: 1,
                    no_fill: true,
                    rows: vec![
                        GeomRow::RelMoveTo { x: 0.1, y: 0.0 },
                        GeomRow::RelLineTo { x: 0.1, y: 1.0 },
                        GeomRow::RelMoveTo { x: 0.9, y: 0.0 },
                        GeomRow::RelLineTo { x: 0.9, y: 1.0 },
                    ],
                    ..Default::default()
                },
            ];
        }
        NodeShapeKind::Cylinder => {
            // Outer cylinder body + top elliptical rim accent.
            let ry = (h * 0.13).clamp(0.06, 0.16);
            s.geoms = vec![
                GeomSection {
                    ix: 0,
                    rows: vec![
                        GeomRow::MoveTo { x: 0.0, y: ry },
                        GeomRow::ArcTo { x: w, y: ry, a: ry },
                        GeomRow::LineTo { x: w, y: h - ry },
                        GeomRow::ArcTo { x: 0.0, y: h - ry, a: ry },
                        GeomRow::LineTo { x: 0.0, y: ry },
                    ],
                    ..Default::default()
                },
                GeomSection {
                    ix: 1,
                    no_fill: true,
                    rows: vec![
                        GeomRow::MoveTo { x: 0.0, y: h - ry },
                        GeomRow::ArcTo { x: w, y: h - ry, a: ry },
                    ],
                    ..Default::default()
                },
            ];
        }
    }

    s.style.fill = Some(fill_override.unwrap_or(default_fill));
    s.style.stroke = Some(stroke);
    let mut stxt = ShapeText::plain(label);
    if let Some(tc) = text_color {
        if let Some(cs) = stxt.char_styles.first_mut() {
            cs.color = tc;
        }
    }
    s.text = stxt;
    s
}

pub(crate) fn make_container_shape(
    id: ShapeId,
    name: &str,
    title: &str,
    depth: usize,
    members: Vec<ShapeId>,
    fill_override: Option<Fill>,
    stroke_override: Option<Stroke>,
    text_color: Option<Color>,
) -> Shape {
    let mut s = Shape::new_rect(id, 0.25, 0.25, 3.0, 2.0);
    s.name = truncate_name(name);
    let bg = match depth % 3 {
        0 => Color::rgb(0xF1, 0xF5, 0xF9),
        1 => Color::rgb(0xEF, 0xF6, 0xFF),
        _ => Color::rgb(0xF5, 0xF3, 0xFF),
    };
    s.style.fill = Some(fill_override.unwrap_or(Fill::Solid(bg)));
    s.style.stroke = Some(stroke_override.unwrap_or(Stroke {
        color: Some(Color::rgb(0x64, 0x74, 0x8B)),
        width_pt: 1.0,
        dash: DashPattern::Dash,
        rounding_in: 0.1,
        ..Default::default()
    }));
    s.style.v_align = Some(VAlign::Top);
    s.structure = Structure {
        kind: StructureKind::Container { margin_in: 0.35, lock_membership: false },
        members,
        relationships: None,
    };
    let mut stxt = ShapeText::plain(title);
    if let Some(cs) = stxt.char_styles.first_mut() {
        cs.bold = true;
        cs.size_pt = 10.5;
        if let Some(tc) = text_color {
            cs.color = tc;
        }
    }
    s.text = stxt;
    s
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn make_glued_connector(
    id: ShapeId,
    src_id: ShapeId,
    dst_id: ShapeId,
    label: &str,
    dash: DashPattern,
    width_pt: f64,
    begin_arrow: u8,
    end_arrow: u8,
    stroke_color: Option<Color>,
    text_color: Option<Color>,
) -> (Shape, Connect, Connect) {
    let mut conn = Shape::new_connector(id, 0.5, 0.5, 2.0, 0.5);
    conn.style.stroke = Some(Stroke {
        color: Some(stroke_color.unwrap_or(Color::rgb(0x33, 0x41, 0x55))),
        width_pt,
        dash,
        begin_arrow,
        end_arrow,
        ..Default::default()
    });
    if !label.is_empty() {
        let mut stxt = ShapeText::plain(label);
        if let Some(cs) = stxt.char_styles.first_mut() {
            cs.size_pt = 9.0;
            if let Some(tc) = text_color {
                cs.color = tc;
            }
        }
        conn.text = stxt;
        conn.style.text_bkgnd = Some(Color::rgb(0xFF, 0xFF, 0xFF));
    }
    let c_begin = Connect {
        from_sheet: id,
        from_cell: "BeginX".into(),
        from_part: FROM_PART_BEGIN,
        to_sheet: src_id,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    };
    let c_end = Connect {
        from_sheet: id,
        from_cell: "EndX".into(),
        from_part: FROM_PART_END,
        to_sheet: dst_id,
        to_cell: "PinX".into(),
        to_part: TO_PART_WHOLE_SHAPE,
    };
    (conn, c_begin, c_end)
}

pub(crate) fn apply_layout_and_fit(doc: &mut Diagram, algo: LayoutAlgorithm) {
    let opts = LayoutOptions {
        h_gap_in: 0.6,
        v_gap_in: 0.65,
        margin_in: 0.6,
        route_connectors: true,
    };
    if let Ok(ops) = auto_layout_ops(doc, 0, algo, opts) {
        for op in ops {
            let _ = op.apply(doc);
        }
    }
    let fit_ops = fit_page_to_content_ops(doc, 0, 0.6);
    for op in fit_ops {
        let _ = op.apply(doc);
    }
}

// ── Public Entry Point ───────────────────────────────────────────────────────

/// Parses a Mermaid diagram (`.mmd`) into a laid-out native [`Diagram`].
pub fn read(data: &[u8]) -> Result<(Diagram, Loaded), MermaidError> {
    let text = validate_text_input(data, MAX_INPUT_BYTES).map_err(|kind| match kind {
        "limit" => MermaidError::Limit(format!("input exceeds {} MiB", MAX_INPUT_BYTES >> 20)),
        "utf8" => MermaidError::InvalidUtf8,
        _ => MermaidError::ControlChar,
    })?;

    let mut budget = TokenBudget::new(MAX_TOKENS);
    let mut loaded = Loaded::default();

    // Strip optional UTF-8 BOM and YAML frontmatter (`--- ... ---`), capturing `title:`.
    let (body, title) = strip_frontmatter(text, &mut budget)?;

    // Collect logical non-empty, non-comment lines while counting tokens.
    let mut lines: Vec<&str> = Vec::new();
    for raw_line in body.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("%%") {
            budget.charge_str(trimmed)?;
            continue;
        }
        let cleaned = strip_inline_comment(trimmed);
        let cleaned = cleaned.trim();
        if cleaned.is_empty() {
            continue;
        }
        budget.charge_str(cleaned)?;
        lines.push(cleaned);
    }

    let Some(&header) = lines.first() else {
        return Err(MermaidError::Syntax("empty Mermaid diagram".into()));
    };

    let mut tokens = header.split_whitespace();
    let kind_kw = tokens.next().unwrap_or("");
    let rest_header: Vec<&str> = tokens.collect();

    let mut doc = match kind_kw {
        "flowchart" | "graph" => {
            let dir = parse_dir(rest_header.first().copied().unwrap_or("TD"));
            parse_flowchart(&lines[1..], dir, &mut budget, &mut loaded)?
        }
        "sequenceDiagram" => parse_sequence(&lines[1..], &mut budget, &mut loaded)?,
        "classDiagram" | "classDiagram-v2" => parse_class_diagram(&lines[1..], &mut budget, &mut loaded)?,
        "erDiagram" => parse_er_diagram(&lines[1..], &mut budget, &mut loaded)?,
        other => {
            return Err(MermaidError::Syntax(format!(
                "unsupported Mermaid diagram header '{other}'"
            )));
        }
    };

    if let Some(t) = title {
        if !t.is_empty() {
            doc.title = truncate_name(&t);
        }
    }

    loaded.pages = doc.pages.len() as u64;
    loaded.shapes = doc.pages.iter().map(|p| p.shapes.len() as u64).sum();
    Ok((doc, loaded))
}

struct TokenBudget {
    used: usize,
    max: usize,
}

impl TokenBudget {
    fn new(max: usize) -> Self {
        Self { used: 0, max }
    }

    fn charge(&mut self, n: usize) -> Result<(), MermaidError> {
        self.used = self.used.saturating_add(n);
        if self.used > self.max {
            return Err(MermaidError::Limit(format!(
                "token count exceeds limit {}",
                self.max
            )));
        }
        Ok(())
    }

    fn charge_str(&mut self, s: &str) -> Result<(), MermaidError> {
        // Count lexical runs (identifiers/numbers/operators/punctuation) without allocating.
        let mut count = 0usize;
        let mut in_word = false;
        for b in s.bytes() {
            if b.is_ascii_whitespace() {
                in_word = false;
            } else if b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80 {
                if !in_word {
                    count += 1;
                    in_word = true;
                }
            } else {
                in_word = false;
                count += 1;
            }
        }
        self.charge(count.max(1))
    }
}

fn strip_frontmatter<'a>(
    text: &'a str,
    budget: &mut TokenBudget,
) -> Result<(&'a str, Option<String>), MermaidError> {
    let s = text.strip_prefix('\u{feff}').unwrap_or(text);
    let trimmed = s.trim_start();
    if let Some(after) = trimmed.strip_prefix("---") {
        if after.starts_with('\n') || after.starts_with("\r\n") {
            let rest = after.trim_start_matches(['\r', '\n']);
            let mut title = None;
            let mut offset = 0usize;
            for line in rest.split_inclusive('\n') {
                budget.charge_str(line)?;
                let lt = line.trim();
                if lt == "---" {
                    offset += line.len();
                    return Ok((&rest[offset..], title));
                }
                if let Some(t) = lt.strip_prefix("title:") {
                    title = Some(t.trim().trim_matches('"').trim_matches('\'').to_string());
                }
                offset += line.len();
            }
        }
    }
    Ok((s, None))
}

fn strip_inline_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_quote = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => in_quote = !in_quote,
            b'%' if !in_quote && i + 1 < bytes.len() && bytes[i + 1] == b'%' => {
                return &line[..i];
            }
            _ => {}
        }
        i += 1;
    }
    line
}

fn parse_dir(s: &str) -> LayoutDir {
    match s.trim().trim_end_matches(';').to_ascii_uppercase().as_str() {
        "LR" => LayoutDir::LeftToRight,
        "RL" => LayoutDir::RightToLeft,
        "BT" => LayoutDir::BottomToTop,
        _ => LayoutDir::TopToBottom,
    }
}

// ── Flowchart / Graph Parser ─────────────────────────────────────────────────

#[derive(Debug, Clone, Default)]
struct FlowStyle {
    fill: Option<Color>,
    stroke: Option<Color>,
    stroke_width_pt: Option<f64>,
    dashed: bool,
    text_color: Option<Color>,
}

impl FlowStyle {
    fn merge_from(&mut self, other: &FlowStyle) {
        if other.fill.is_some() {
            self.fill = other.fill;
        }
        if other.stroke.is_some() {
            self.stroke = other.stroke;
        }
        if other.stroke_width_pt.is_some() {
            self.stroke_width_pt = other.stroke_width_pt;
        }
        if other.dashed {
            self.dashed = true;
        }
        if other.text_color.is_some() {
            self.text_color = other.text_color;
        }
    }
}

#[derive(Debug, Clone)]
struct FlowNode {
    id: String,
    label: String,
    shape: NodeShapeKind,
    classes: Vec<String>,
    owner_subgraph: Option<usize>,
}

#[derive(Debug, Clone)]
struct FlowEdge {
    src: String,
    dst: String,
    label: String,
    dash: DashPattern,
    width_pt: f64,
    begin_arrow: u8,
    end_arrow: u8,
}

#[derive(Debug, Clone)]
struct FlowSubgraph {
    id: String,
    title: String,
    depth: usize,
    members_nodes: Vec<String>,
    members_subgraphs: Vec<usize>,
}

fn parse_flowchart(
    lines: &[&str],
    mut dir: LayoutDir,
    budget: &mut TokenBudget,
    loaded: &mut Loaded,
) -> Result<Diagram, MermaidError> {
    let mut node_order: Vec<String> = Vec::new();
    let mut nodes: HashMap<String, FlowNode> = HashMap::new();
    let mut edges: Vec<FlowEdge> = Vec::new();
    let mut subgraphs: Vec<FlowSubgraph> = Vec::new();
    let mut sg_stack: Vec<usize> = Vec::new();
    let mut class_defs: HashMap<String, FlowStyle> = HashMap::new();
    let mut pending_classes: HashMap<String, Vec<String>> = HashMap::new();
    let mut node_styles: HashMap<String, FlowStyle> = HashMap::new();

    for &line in lines {
        for stmt in split_statements(line) {
            let stmt = stmt.trim();
            if stmt.is_empty() {
                continue;
            }
            budget.charge(1)?;

            if let Some(rest) = strip_keyword(stmt, "direction") {
                if sg_stack.is_empty() {
                    dir = parse_dir(rest);
                }
                continue;
            }
            if let Some(rest) = strip_keyword(stmt, "subgraph") {
                if sg_stack.len() >= MAX_SUBGRAPH_DEPTH {
                    return Err(MermaidError::Limit(format!(
                        "subgraph nesting exceeds MAX_SUBGRAPH_DEPTH ({MAX_SUBGRAPH_DEPTH})"
                    )));
                }
                if subgraphs.len() >= MAX_NODES {
                    return Err(MermaidError::Limit(format!("subgraphs exceed MAX_NODES ({MAX_NODES})")));
                }
                let idx = subgraphs.len();
                let (sg_id, sg_title) = parse_subgraph_header(rest, idx, &mut loaded.report);
                let depth = sg_stack.len();
                if let Some(&p) = sg_stack.last() {
                    if let Some(psg) = subgraphs.get_mut(p) {
                        psg.members_subgraphs.push(idx);
                    }
                }
                subgraphs.push(FlowSubgraph {
                    id: sg_id,
                    title: sg_title,
                    depth,
                    members_nodes: Vec::new(),
                    members_subgraphs: Vec::new(),
                });
                sg_stack.push(idx);
                continue;
            }
            if stmt == "end" {
                sg_stack.pop();
                continue;
            }
            if let Some(rest) = strip_keyword(stmt, "classDef") {
                if let Some((cname, css)) = split_first_word(rest) {
                    let cname = truncate_name(cname.trim());
                    if !cname.is_empty() && (class_defs.contains_key(&cname) || class_defs.len() < MAX_STYLES) {
                        class_defs.insert(cname, parse_css_props(css));
                    }
                }
                continue;
            }
            if let Some(rest) = strip_keyword(stmt, "class") {
                if let Some((ids_str, cname)) = split_last_word(rest) {
                    let cname = truncate_name(cname.trim());
                    if !cname.is_empty() {
                        for raw_id in ids_str.split(',') {
                            let nid = truncate_name(raw_id.trim());
                            if !nid.is_empty()
                                && (pending_classes.contains_key(&nid) || pending_classes.len() < MAX_STYLES)
                            {
                                let list = pending_classes.entry(nid).or_default();
                                if list.len() < 16 && !list.contains(&cname) {
                                    list.push(cname.clone());
                                }
                            }
                        }
                    }
                }
                continue;
            }
            if let Some(rest) = strip_keyword(stmt, "style") {
                if let Some((nid, css)) = split_first_word(rest) {
                    let nid = truncate_name(nid.trim());
                    if !nid.is_empty() && (node_styles.contains_key(&nid) || node_styles.len() < MAX_STYLES) {
                        node_styles
                            .entry(nid)
                            .or_default()
                            .merge_from(&parse_css_props(css));
                    }
                }
                continue;
            }
            if strip_keyword(stmt, "linkStyle").is_some() || strip_keyword(stmt, "click").is_some() {
                continue;
            }

            // Parse node / chained edge statement: `A & B -->|lbl| C --> D`
            parse_flow_chain(
                stmt,
                sg_stack.last().copied(),
                &mut node_order,
                &mut nodes,
                &mut edges,
                &mut subgraphs,
                budget,
                &mut loaded.report,
            )?;
        }
    }

    // Build native Diagram
    let mut doc = Diagram::new();
    doc.title = "Mermaid Flowchart".into();
    let mut page = Page::new(1, "Flowchart");
    doc.next_id = 2;

    let mut sg_shape_ids: Vec<ShapeId> = Vec::with_capacity(subgraphs.len());
    for _ in 0..subgraphs.len() {
        sg_shape_ids.push(doc.alloc_id());
    }
    let mut node_shape_ids: HashMap<String, ShapeId> = HashMap::with_capacity(node_order.len());
    for nid in &node_order {
        node_shape_ids.insert(nid.clone(), doc.alloc_id());
    }

    // Add Container shapes FIRST in top_level (outer before inner) so containers paint behind members.
    for (idx, sg) in subgraphs.iter().enumerate() {
        let sid = sg_shape_ids[idx];
        let mut members: Vec<ShapeId> = Vec::new();
        for &child_sg in &sg.members_subgraphs {
            if let Some(&cid) = sg_shape_ids.get(child_sg) {
                members.push(cid);
            }
        }
        for nid in &sg.members_nodes {
            if let Some(&cid) = node_shape_ids.get(nid) {
                members.push(cid);
            }
        }
        let mut eff = FlowStyle::default();
        if let Some(pcls) = pending_classes.get(&sg.id) {
            for c in pcls {
                if let Some(cs) = class_defs.get(c) {
                    eff.merge_from(cs);
                }
            }
        }
        if let Some(st) = node_styles.get(&sg.id) {
            eff.merge_from(st);
        }
        let fill_ov = eff.fill.map(Fill::Solid);
        let stroke_ov = (eff.stroke.is_some() || eff.stroke_width_pt.is_some() || eff.dashed).then(|| Stroke {
            color: Some(eff.stroke.unwrap_or(Color::rgb(0x64, 0x74, 0x8B))),
            width_pt: eff.stroke_width_pt.unwrap_or(1.0),
            dash: if eff.dashed { DashPattern::Dash } else { DashPattern::Solid },
            rounding_in: 0.1,
            ..Default::default()
        });
        let container = make_container_shape(
            sid,
            &sg.id,
            &sg.title,
            sg.depth,
            members,
            fill_ov,
            stroke_ov,
            eff.text_color,
        );
        page.add_shape(container);
    }

    // Add Node shapes
    for nid in &node_order {
        let Some(node) = nodes.get(nid) else { continue };
        let Some(&sid) = node_shape_ids.get(nid) else { continue };
        let mut eff = FlowStyle::default();
        for c in &node.classes {
            if let Some(cs) = class_defs.get(c) {
                eff.merge_from(cs);
            }
        }
        if let Some(pcls) = pending_classes.get(nid) {
            for c in pcls {
                if let Some(cs) = class_defs.get(c) {
                    eff.merge_from(cs);
                }
            }
        }
        if let Some(st) = node_styles.get(nid) {
            eff.merge_from(st);
        }
        let fill_ov = eff.fill.map(Fill::Solid);
        let stroke_ov = (eff.stroke.is_some() || eff.stroke_width_pt.is_some() || eff.dashed).then(|| {
            Stroke {
                color: Some(eff.stroke.unwrap_or(Color::rgb(0x33, 0x41, 0x55))),
                width_pt: eff.stroke_width_pt.unwrap_or(1.0),
                dash: if eff.dashed { DashPattern::Dash } else { DashPattern::Solid },
                ..Default::default()
            }
        });
        let shape = build_node_shape(
            sid,
            &node.id,
            &node.label,
            node.shape,
            fill_ov,
            stroke_ov,
            eff.text_color,
        );
        page.add_shape(shape);
    }

    // Add glued 1D Connector edges
    for e in &edges {
        let (Some(&src_id), Some(&dst_id)) = (node_shape_ids.get(&e.src), node_shape_ids.get(&e.dst))
        else {
            continue;
        };
        let cid = doc.alloc_id();
        let (conn, cb, ce) = make_glued_connector(
            cid,
            src_id,
            dst_id,
            &e.label,
            e.dash.clone(),
            e.width_pt,
            e.begin_arrow,
            e.end_arrow,
            None,
            None,
        );
        page.add_shape(conn);
        page.connects.push(cb);
        page.connects.push(ce);
    }

    loaded.nodes = node_order.len() as u64;
    loaded.edges = edges.len() as u64;
    doc.pages = vec![page];
    apply_layout_and_fit(&mut doc, LayoutAlgorithm::Hierarchical(dir));
    Ok(doc)
}

fn split_statements(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let mut in_quote = false;
    let mut depth_sq = 0usize;
    let mut depth_par = 0usize;
    let mut depth_cur = 0usize;
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'"' => in_quote = !in_quote,
            b'[' if !in_quote => depth_sq += 1,
            b']' if !in_quote => depth_sq = depth_sq.saturating_sub(1),
            b'(' if !in_quote => depth_par += 1,
            b')' if !in_quote => depth_par = depth_par.saturating_sub(1),
            b'{' if !in_quote => depth_cur += 1,
            b'}' if !in_quote => depth_cur = depth_cur.saturating_sub(1),
            b';' if !in_quote && depth_sq == 0 && depth_par == 0 && depth_cur == 0 => {
                out.push(&line[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < line.len() {
        out.push(&line[start..]);
    }
    out
}

fn strip_keyword<'a>(stmt: &'a str, kw: &str) -> Option<&'a str> {
    let rest = stmt.strip_prefix(kw)?;
    if rest.is_empty() {
        return Some("");
    }
    rest.starts_with(char::is_whitespace).then(|| rest.trim_start())
}

fn split_first_word(s: &str) -> Option<(&str, &str)> {
    let s = s.trim();
    let pos = s.find(char::is_whitespace)?;
    Some((&s[..pos], s[pos..].trim_start()))
}

fn split_last_word(s: &str) -> Option<(&str, &str)> {
    let s = s.trim();
    let pos = s.rfind(char::is_whitespace)?;
    Some((s[..pos].trim_end(), s[pos..].trim_start()))
}

fn parse_subgraph_header(rest: &str, idx: usize, report: &mut Report) -> (String, String) {
    let rest = rest.trim();
    if rest.is_empty() {
        let id = format!("subgraph_{idx}");
        return (id.clone(), id);
    }
    if rest.starts_with('"') {
        let title = rest.trim_matches('"');
        let title = truncate_label(&normalize_label_breaks(title), MAX_LABEL_BYTES, report);
        return (format!("subgraph_{idx}"), title);
    }
    if let Some(open) = rest.find('[') {
        let id = rest[..open].trim();
        let after = &rest[open + 1..];
        let title_raw = after.strip_suffix(']').unwrap_or(after).trim().trim_matches('"');
        let title = truncate_label(&normalize_label_breaks(title_raw), MAX_LABEL_BYTES, report);
        let id = if id.is_empty() { format!("subgraph_{idx}") } else { truncate_name(id) };
        return (id, title);
    }
    let clean = truncate_label(&normalize_label_breaks(rest), MAX_LABEL_BYTES, report);
    let id = rest.split_whitespace().next().unwrap_or("subgraph");
    (truncate_name(id), clean)
}

fn parse_css_props(css: &str) -> FlowStyle {
    let mut st = FlowStyle::default();
    for item in css.split(',') {
        let Some((k, v)) = item.split_once(':') else { continue };
        let k = k.trim().to_ascii_lowercase();
        let v = v.trim();
        match k.as_str() {
            "fill" => st.fill = parse_color_value(v),
            "stroke" => st.stroke = parse_color_value(v),
            "color" => st.text_color = parse_color_value(v),
            "stroke-width" => {
                let num = v.trim_end_matches("px").trim_end_matches("pt").trim();
                if let Ok(px) = num.parse::<f64>() {
                    if px.is_finite() && px > 0.0 {
                        st.stroke_width_pt = Some((px * 0.75).clamp(0.25, 24.0));
                    }
                }
            }
            "stroke-dasharray" => {
                if !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("none") {
                    st.dashed = true;
                }
            }
            _ => {}
        }
    }
    st
}

#[derive(Debug, Clone)]
struct ParsedEdgeOp {
    dash: DashPattern,
    width_pt: f64,
    begin_arrow: u8,
    end_arrow: u8,
    inline_label: String,
    consumed: usize,
}

#[allow(clippy::too_many_arguments)]
fn parse_flow_chain(
    stmt: &str,
    cur_sg: Option<usize>,
    node_order: &mut Vec<String>,
    nodes: &mut HashMap<String, FlowNode>,
    edges: &mut Vec<FlowEdge>,
    subgraphs: &mut [FlowSubgraph],
    budget: &mut TokenBudget,
    report: &mut Report,
) -> Result<(), MermaidError> {
    let mut pos = 0usize;
    let mut prev_group = parse_node_group(
        stmt,
        &mut pos,
        cur_sg,
        node_order,
        nodes,
        subgraphs,
        budget,
        report,
    )?;
    if prev_group.is_empty() {
        return Ok(());
    }

    while pos < stmt.len() {
        skip_ws(stmt, &mut pos);
        if pos >= stmt.len() {
            break;
        }
        let Some(mut op) = parse_edge_op(&stmt[pos..], report) else {
            break;
        };
        pos += op.consumed;
        budget.charge(1)?;
        skip_ws(stmt, &mut pos);

        // Optional pipe label `|label|`
        if stmt[pos..].starts_with('|') {
            let (lbl, next_pos) = read_pipe_label(stmt, pos, report);
            if !lbl.is_empty() {
                op.inline_label = lbl;
            }
            pos = next_pos;
            skip_ws(stmt, &mut pos);
        }

        let next_group = parse_node_group(
            stmt,
            &mut pos,
            cur_sg,
            node_order,
            nodes,
            subgraphs,
            budget,
            report,
        )?;
        if next_group.is_empty() {
            break;
        }

        for src in &prev_group {
            for dst in &next_group {
                if edges.len() >= MAX_EDGES {
                    return Err(MermaidError::Limit(format!(
                        "edge count exceeds MAX_EDGES ({MAX_EDGES})"
                    )));
                }
                edges.push(FlowEdge {
                    src: src.clone(),
                    dst: dst.clone(),
                    label: op.inline_label.clone(),
                    dash: op.dash.clone(),
                    width_pt: op.width_pt,
                    begin_arrow: op.begin_arrow,
                    end_arrow: op.end_arrow,
                });
            }
        }
        prev_group = next_group;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn parse_node_group(
    stmt: &str,
    pos: &mut usize,
    cur_sg: Option<usize>,
    node_order: &mut Vec<String>,
    nodes: &mut HashMap<String, FlowNode>,
    subgraphs: &mut [FlowSubgraph],
    budget: &mut TokenBudget,
    report: &mut Report,
) -> Result<Vec<String>, MermaidError> {
    let mut group = Vec::new();
    loop {
        skip_ws(stmt, pos);
        let Some(nid) = parse_single_node(stmt, pos, cur_sg, node_order, nodes, subgraphs, budget, report)?
        else {
            break;
        };
        group.push(nid);
        skip_ws(stmt, pos);
        if stmt[*pos..].starts_with('&') {
            *pos += 1;
            budget.charge(1)?;
            if group.len() >= 128 {
                return Err(MermaidError::Limit("too many '&' targets in one statement".into()));
            }
        } else {
            break;
        }
    }
    Ok(group)
}

#[allow(clippy::too_many_arguments)]
fn parse_single_node(
    stmt: &str,
    pos: &mut usize,
    cur_sg: Option<usize>,
    node_order: &mut Vec<String>,
    nodes: &mut HashMap<String, FlowNode>,
    subgraphs: &mut [FlowSubgraph],
    budget: &mut TokenBudget,
    report: &mut Report,
) -> Result<Option<String>, MermaidError> {
    skip_ws(stmt, pos);
    let rem = &stmt[*pos..];
    if rem.is_empty() {
        return Ok(None);
    }

    // Read node identifier up to shape delimiter, whitespace, edge start, or `:::`.
    let id_len = read_node_id_len(rem);
    if id_len == 0 {
        return Ok(None);
    }
    let raw_id = &rem[..id_len];
    let id = truncate_name(raw_id);
    *pos += id_len;
    budget.charge(1)?;

    // Optional shape + label immediately following id
    let mut parsed_shape: Option<(NodeShapeKind, String)> = None;
    let after_id = &stmt[*pos..];
    if let Some((kind, label, consumed)) = parse_node_shape_label(after_id, report) {
        *pos += consumed;
        parsed_shape = Some((kind, label));
    }

    // Optional `:::className`
    let mut inline_class: Option<String> = None;
    if let Some(after_cls) = stmt[*pos..].strip_prefix(":::") {
        let clen = read_ident_len(after_cls);
        if clen > 0 {
            inline_class = Some(truncate_name(&after_cls[..clen]));
            *pos += 3 + clen;
        }
    }

    if let Some(existing) = nodes.get_mut(&id) {
        if let Some((kind, label)) = parsed_shape {
            existing.shape = kind;
            existing.label = label;
        }
        if let Some(cls) = inline_class {
            if existing.classes.len() < 16 && !existing.classes.contains(&cls) {
                existing.classes.push(cls);
            }
        }
        if existing.owner_subgraph.is_none() {
            if let Some(sg_idx) = cur_sg {
                existing.owner_subgraph = Some(sg_idx);
                if let Some(sg) = subgraphs.get_mut(sg_idx) {
                    sg.members_nodes.push(id.clone());
                }
            }
        }
    } else {
        if nodes.len() >= MAX_NODES {
            return Err(MermaidError::Limit(format!(
                "node count exceeds MAX_NODES ({MAX_NODES})"
            )));
        }
        let (shape, label) = match parsed_shape {
            Some((k, l)) => (k, l),
            None => (NodeShapeKind::Rect, id.clone()),
        };
        let mut classes = Vec::new();
        if let Some(cls) = inline_class {
            classes.push(cls);
        }
        if let Some(sg_idx) = cur_sg {
            if let Some(sg) = subgraphs.get_mut(sg_idx) {
                sg.members_nodes.push(id.clone());
            }
        }
        node_order.push(id.clone());
        nodes.insert(
            id.clone(),
            FlowNode {
                id: id.clone(),
                label,
                shape,
                classes,
                owner_subgraph: cur_sg,
            },
        );
    }

    Ok(Some(id))
}

fn read_node_id_len(s: &str) -> usize {
    let mut len = 0usize;
    let bytes = s.as_bytes();
    while len < bytes.len() {
        let b = bytes[len];
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b >= 0x80 {
            len += 1;
        } else if b == b'-' {
            // Stop before `--`, `-.`, `->` edge operators.
            if len + 1 < bytes.len() && matches!(bytes[len + 1], b'-' | b'.' | b'>') {
                break;
            }
            if len == 0 {
                break;
            }
            len += 1;
        } else {
            break;
        }
    }
    // Ensure valid UTF-8 boundary
    while len > 0 && !s.is_char_boundary(len) {
        len -= 1;
    }
    len
}

fn read_ident_len(s: &str) -> usize {
    let mut len = 0usize;
    for ch in s.chars() {
        if ch.is_alphanumeric() || ch == '_' || ch == '-' {
            len += ch.len_utf8();
        } else {
            break;
        }
    }
    len
}

fn parse_node_shape_label(s: &str, report: &mut Report) -> Option<(NodeShapeKind, String, usize)> {
    // Check longest multi-character opening delimiters first.
    const DELIMS: &[(&str, &str, NodeShapeKind)] = &[
        ("([", "])", NodeShapeKind::Stadium),
        ("[(", ")]", NodeShapeKind::Cylinder),
        ("((", "))", NodeShapeKind::Circle),
        ("[[", "]]", NodeShapeKind::Subroutine),
        ("{{", "}}", NodeShapeKind::Hexagon),
        ("[/", "/]", NodeShapeKind::Parallelogram),
        ("[\\", "\\]", NodeShapeKind::Parallelogram),
        ("[", "]", NodeShapeKind::Rect),
        ("(", ")", NodeShapeKind::Rounded),
        ("{", "}", NodeShapeKind::Diamond),
        (">", "]", NodeShapeKind::Rect),
    ];
    for &(open, close, kind) in DELIMS {
        if let Some(rest) = s.strip_prefix(open) {
            let (raw_label, body_consumed) = scan_until_delim(rest, close);
            let trimmed = raw_label.trim();
            let unquoted = trimmed
                .strip_prefix('"')
                .and_then(|x| x.strip_suffix('"'))
                .unwrap_or(trimmed);
            let label = truncate_label(&normalize_label_breaks(unquoted), MAX_LABEL_BYTES, report);
            return Some((kind, label, open.len() + body_consumed));
        }
    }
    None
}

/// Scans `s` until `close` outside double quotes; if unclosed, consumes cleanly to end of `s` without panicking.
fn scan_until_delim<'a>(s: &'a str, close: &str) -> (&'a str, usize) {
    let bytes = s.as_bytes();
    let cbytes = close.as_bytes();
    let mut in_quote = false;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            in_quote = !in_quote;
            i += 1;
            continue;
        }
        if !in_quote && i + cbytes.len() <= bytes.len() && &bytes[i..i + cbytes.len()] == cbytes {
            return (&s[..i], i + cbytes.len());
        }
        i += 1;
    }
    (s, s.len())
}

fn read_pipe_label(stmt: &str, start: usize, report: &mut Report) -> (String, usize) {
    let after = &stmt[start + 1..];
    if let Some(end) = after.find('|') {
        let raw = after[..end].trim().trim_matches('"');
        let lbl = truncate_label(&normalize_label_breaks(raw), MAX_LABEL_BYTES, report);
        (lbl, start + 1 + end + 1)
    } else {
        let lbl = truncate_label(&normalize_label_breaks(after.trim()), MAX_LABEL_BYTES, report);
        (lbl, stmt.len())
    }
}

fn parse_edge_op(s: &str, report: &mut Report) -> Option<ParsedEdgeOp> {
    // 1. Direct operator tokens (longest first).
    const DIRECT: &[(&str, bool, f64, u8, u8)] = &[
        ("<-.->", true, 1.0, 4, 4),
        ("<==>", false, 2.25, 4, 4),
        ("<-->", false, 1.0, 4, 4),
        ("-..->", true, 1.0, 0, 4),
        ("-.->", true, 1.0, 0, 4),
        ("o--o", false, 1.0, 10, 10),
        ("x--x", false, 1.0, 24, 24),
        ("-->", false, 1.0, 0, 4),
        ("---", false, 1.0, 0, 0),
        ("==>", false, 2.25, 0, 4),
        ("===", false, 2.25, 0, 0),
        ("-.-", true, 1.0, 0, 0),
        ("--o", false, 1.0, 0, 10),
        ("--x", false, 1.0, 0, 24),
        ("o--", false, 1.0, 10, 0),
        ("x--", false, 1.0, 24, 0),
    ];
    for &(tok, dashed, width_pt, ba, ea) in DIRECT {
        if let Some(after) = s.strip_prefix(tok) {
            // Avoid matching `-- ` when it's an inline label `-- text -->`!
            if tok == "---" && after.starts_with('-') {
                // Extended `---->` or `-----`
                let extra = after.bytes().take_while(|&b| b == b'-').count();
                let tail = &after[extra..];
                let (ea2, extra_arrow) = if tail.starts_with('>') {
                    (4, 1)
                } else if tail.starts_with('o') {
                    (10, 1)
                } else if tail.starts_with('x') {
                    (24, 1)
                } else {
                    (0, 0)
                };
                return Some(ParsedEdgeOp {
                    dash: DashPattern::Solid,
                    width_pt: 1.0,
                    begin_arrow: 0,
                    end_arrow: ea2,
                    inline_label: String::new(),
                    consumed: tok.len() + extra + extra_arrow,
                });
            }
            return Some(ParsedEdgeOp {
                dash: if dashed { DashPattern::Dash } else { DashPattern::Solid },
                width_pt,
                begin_arrow: ba,
                end_arrow: ea,
                inline_label: String::new(),
                consumed: tok.len(),
            });
        }
    }

    // 2. Inline labeled edges: `-- label -->`, `-- label ---`, `-. label .->`, `== label ==>`
    // Search only within a bounded window and pick the earliest closing delimiter so chained
    // edges like `A -- a --- B --> C` never scan O(N^2) or greedily swallow intermediate nodes.
    fn bounded_win(rest: &str) -> &str {
        let mut end = rest.len().min(MAX_LABEL_BYTES + 64);
        while end > 0 && !rest.is_char_boundary(end) {
            end -= 1;
        }
        &rest[..end]
    }

    if let Some(rest) = s.strip_prefix("-- ") {
        let win = bounded_win(rest);
        let best = [("-->", 4u8), ("--o", 10), ("--x", 24), ("---", 0)]
            .into_iter()
            .filter_map(|(tok, ea)| win.find(tok).map(|idx| (idx, tok, ea)))
            .min_by_key(|&(idx, _, _)| idx);
        if let Some((idx, end_tok, ea)) = best {
            let raw = rest[..idx].trim().trim_matches('"');
            let lbl = truncate_label(&normalize_label_breaks(raw), MAX_LABEL_BYTES, report);
            return Some(ParsedEdgeOp {
                dash: DashPattern::Solid,
                width_pt: 1.0,
                begin_arrow: 0,
                end_arrow: ea,
                inline_label: lbl,
                consumed: 3 + idx + end_tok.len(),
            });
        }
    }
    if let Some(rest) = s.strip_prefix("-. ") {
        let win = bounded_win(rest);
        let best = [(".->", 4u8), (".-", 0)]
            .into_iter()
            .filter_map(|(tok, ea)| win.find(tok).map(|idx| (idx, tok, ea)))
            .min_by_key(|&(idx, _, _)| idx);
        if let Some((idx, end_tok, ea)) = best {
            let raw = rest[..idx].trim().trim_matches('"');
            let lbl = truncate_label(&normalize_label_breaks(raw), MAX_LABEL_BYTES, report);
            return Some(ParsedEdgeOp {
                dash: DashPattern::Dash,
                width_pt: 1.0,
                begin_arrow: 0,
                end_arrow: ea,
                inline_label: lbl,
                consumed: 3 + idx + end_tok.len(),
            });
        }
    }
    if let Some(rest) = s.strip_prefix("== ") {
        let win = bounded_win(rest);
        let best = [("==>", 4u8), ("===", 0)]
            .into_iter()
            .filter_map(|(tok, ea)| win.find(tok).map(|idx| (idx, tok, ea)))
            .min_by_key(|&(idx, _, _)| idx);
        if let Some((idx, end_tok, ea)) = best {
            let raw = rest[..idx].trim().trim_matches('"');
            let lbl = truncate_label(&normalize_label_breaks(raw), MAX_LABEL_BYTES, report);
            return Some(ParsedEdgeOp {
                dash: DashPattern::Solid,
                width_pt: 2.25,
                begin_arrow: 0,
                end_arrow: ea,
                inline_label: lbl,
                consumed: 3 + idx + end_tok.len(),
            });
        }
    }
    None
}

fn skip_ws(s: &str, pos: &mut usize) {
    while *pos < s.len() {
        let Some(ch) = s[*pos..].chars().next() else { break };
        if ch.is_whitespace() {
            *pos += ch.len_utf8();
        } else {
            break;
        }
    }
}

// ── Sequence Diagram Parser & Timeline Layout ────────────────────────────────

#[derive(Debug, Clone)]
struct SeqParticipant {
    id: String,
    label: String,
    is_actor: bool,
}

#[derive(Debug, Clone)]
enum SeqEvent {
    Message {
        src: usize,
        dst: usize,
        label: String,
        dashed: bool,
        end_arrow: u8,
    },
    Note {
        col_a: usize,
        col_b: usize,
        text: String,
    },
}

fn parse_sequence(
    lines: &[&str],
    budget: &mut TokenBudget,
    loaded: &mut Loaded,
) -> Result<Diagram, MermaidError> {
    let mut participants: Vec<SeqParticipant> = Vec::new();
    let mut p_idx: HashMap<String, usize> = HashMap::new();
    let mut events: Vec<SeqEvent> = Vec::new();
    let mut block_depth = 0usize;
    let mut title: Option<String> = None;

    let mut ensure_participant = |id: &str, label: Option<String>, is_actor: bool| -> Result<usize, MermaidError> {
        let key = truncate_name(id.trim());
        if let Some(&idx) = p_idx.get(&key) {
            if let Some(l) = label {
                if let Some(p) = participants.get_mut(idx) {
                    p.label = l;
                    if is_actor {
                        p.is_actor = true;
                    }
                }
            }
            return Ok(idx);
        }
        if participants.len() >= MAX_NODES {
            return Err(MermaidError::Limit(format!(
                "sequence participants exceed MAX_NODES ({MAX_NODES})"
            )));
        }
        let idx = participants.len();
        participants.push(SeqParticipant {
            id: key.clone(),
            label: label.unwrap_or_else(|| key.clone()),
            is_actor,
        });
        p_idx.insert(key, idx);
        Ok(idx)
    };

    for &line in lines {
        budget.charge(1)?;
        if let Some(rest) = strip_keyword(line, "title") {
            let t = rest.trim_start_matches(':').trim();
            if !t.is_empty() {
                title = Some(truncate_name(t));
            }
            continue;
        }
        if let Some(rest) = strip_keyword(line, "participant") {
            let (id, alias) = parse_participant_decl(rest, &mut loaded.report);
            if !id.is_empty() {
                let _ = ensure_participant(&id, Some(alias), false)?;
            }
            continue;
        }
        if let Some(rest) = strip_keyword(line, "actor") {
            let (id, alias) = parse_participant_decl(rest, &mut loaded.report);
            if !id.is_empty() {
                let _ = ensure_participant(&id, Some(alias), true)?;
            }
            continue;
        }
        if strip_keyword(line, "loop").is_some()
            || strip_keyword(line, "alt").is_some()
            || strip_keyword(line, "opt").is_some()
            || strip_keyword(line, "par").is_some()
            || strip_keyword(line, "rect").is_some()
            || strip_keyword(line, "critical").is_some()
        {
            block_depth += 1;
            if block_depth > MAX_SUBGRAPH_DEPTH {
                return Err(MermaidError::Limit(format!(
                    "sequence block nesting exceeds MAX_SUBGRAPH_DEPTH ({MAX_SUBGRAPH_DEPTH})"
                )));
            }
            continue;
        }
        if line == "end" {
            block_depth = block_depth.saturating_sub(1);
            continue;
        }
        if strip_keyword(line, "else").is_some()
            || strip_keyword(line, "and").is_some()
            || strip_keyword(line, "activate").is_some()
            || strip_keyword(line, "deactivate").is_some()
            || line == "autonumber"
        {
            continue;
        }
        if let Some(rest) = strip_keyword(line, "Note")
            .or_else(|| strip_keyword(line, "note"))
        {
            if let Some((target_spec, text_raw)) = rest.split_once(':') {
                let target_spec = target_spec.trim();
                let targets = target_spec
                    .strip_prefix("over")
                    .or_else(|| target_spec.strip_prefix("right of"))
                    .or_else(|| target_spec.strip_prefix("left of"))
                    .unwrap_or(target_spec)
                    .trim();
                let mut parts = targets.split(',').map(str::trim).filter(|s| !s.is_empty());
                if let Some(first) = parts.next() {
                    let col_a = ensure_participant(first, None, false)?;
                    let col_b = match parts.next() {
                        Some(second) => ensure_participant(second, None, false)?,
                        None => col_a,
                    };
                    if events.len() >= MAX_EDGES {
                        return Err(MermaidError::Limit(format!(
                            "sequence events exceed MAX_EDGES ({MAX_EDGES})"
                        )));
                    }
                    let txt = truncate_label(
                        &normalize_label_breaks(text_raw.trim()),
                        MAX_LABEL_BYTES,
                        &mut loaded.report,
                    );
                    events.push(SeqEvent::Note { col_a, col_b, text: txt });
                }
            }
            continue;
        }

        // Message line: `Alice->>Bob: Hello`
        if let Some((src_s, dst_s, dashed, end_arrow, msg_text)) = parse_seq_message(line, &mut loaded.report) {
            let src = ensure_participant(src_s, None, false)?;
            let dst = ensure_participant(dst_s, None, false)?;
            if events.len() >= MAX_EDGES {
                return Err(MermaidError::Limit(format!(
                    "sequence messages exceed MAX_EDGES ({MAX_EDGES})"
                )));
            }
            events.push(SeqEvent::Message {
                src,
                dst,
                label: msg_text,
                dashed,
                end_arrow,
            });
        }
    }

    // Build timeline Diagram (Y-up coordinate system: top header at high Y, steps descend).
    let mut doc = Diagram::new();
    doc.title = title.unwrap_or_else(|| "Mermaid Sequence Diagram".into());
    let mut page = Page::new(1, "Sequence");
    doc.next_id = 2;

    let col_w = 1.65;
    let col_gap = 0.85;
    let col_pitch = col_w + col_gap;
    let header_h = 0.56;
    let step_h = 0.65;
    let margin = 0.75;

    let n_steps = events.len().max(1);
    let lifeline_len = (n_steps as f64) * step_h + 0.8;
    let footer_y = margin;
    let header_y = footer_y + header_h + lifeline_len;

    let mut col_cx: Vec<f64> = Vec::with_capacity(participants.len());
    for (i, p) in participants.iter().enumerate() {
        let x = margin + (i as f64) * col_pitch;
        let cx = x + col_w * 0.5;
        col_cx.push(cx);

        // Vertical dashed lifeline (painted first, behind headers/messages).
        let life_id = doc.alloc_id();
        let mut life = Shape::new_connector(life_id, cx, header_y, cx, footer_y + header_h);
        life.name = truncate_name(&format!("Lifeline.{}", p.id));
        if let Some(l) = &mut life.line_1d {
            l.route_style = 2; // straight
        }
        life.style.stroke = Some(Stroke {
            color: Some(Color::rgb(0x94, 0xA3, 0xB8)),
            width_pt: 0.85,
            dash: DashPattern::Dash,
            end_arrow: 0,
            ..Default::default()
        });
        page.add_shape(life);

        // Top participant/actor box
        let kind = if p.is_actor { NodeShapeKind::Stadium } else { NodeShapeKind::Rounded };
        let fill = if p.is_actor {
            Fill::Solid(Color::rgb(0xDB, 0xEA, 0xFE))
        } else {
            Fill::Solid(Color::rgb(0xF8, 0xFA, 0xFC))
        };
        let mut head = build_node_shape(
            doc.alloc_id(),
            &p.id,
            &p.label,
            kind,
            Some(fill.clone()),
            Some(Stroke {
                color: Some(Color::rgb(0x1E, 0x3A, 0x8A)),
                width_pt: 1.1,
                rounding_in: if p.is_actor { header_h * 0.48 } else { 0.1 },
                ..Default::default()
            }),
            None,
        );
        head.xform = Xform2D::rect(x, header_y, col_w, header_h);
        head.connection_points = default_box_ports(col_w, header_h);
        page.add_shape(head);

        // Matching footer box
        let mut foot = build_node_shape(
            doc.alloc_id(),
            &format!("{}_foot", p.id),
            &p.label,
            kind,
            Some(fill),
            Some(Stroke {
                color: Some(Color::rgb(0x64, 0x74, 0x8B)),
                width_pt: 0.9,
                rounding_in: if p.is_actor { header_h * 0.48 } else { 0.1 },
                ..Default::default()
            }),
            None,
        );
        foot.xform = Xform2D::rect(x, footer_y, col_w, header_h);
        foot.connection_points = default_box_ports(col_w, header_h);
        page.add_shape(foot);
    }

    let mut msg_count = 0u64;
    for (step, ev) in events.iter().enumerate() {
        let y = header_y - 0.55 - (step as f64) * step_h;
        match ev {
            SeqEvent::Message { src, dst, label, dashed, end_arrow } => {
                msg_count += 1;
                let x0 = col_cx.get(*src).copied().unwrap_or(margin);
                let x1 = col_cx.get(*dst).copied().unwrap_or(x0 + 1.5);
                let mid = doc.alloc_id();
                let mut conn = if *src == *dst {
                    // Self-message loop extending to the right
                    let loop_w = 0.65;
                    let loop_h = 0.28;
                    let mut c = Shape::new_connector(mid, x0, y, x0, y - loop_h);
                    c.geoms = vec![GeomSection {
                        ix: 0,
                        no_fill: true,
                        rows: vec![
                            GeomRow::MoveTo { x: 0.0, y: 0.0 },
                            GeomRow::LineTo { x: 0.0, y: loop_w },
                            GeomRow::LineTo { x: loop_h, y: loop_w },
                            GeomRow::LineTo { x: loop_h, y: 0.0 },
                        ],
                        ..Default::default()
                    }];
                    c
                } else {
                    Shape::new_connector(mid, x0, y, x1, y)
                };
                if let Some(l) = &mut conn.line_1d {
                    l.route_style = 2; // straight horizontal message arrow
                }
                conn.style.stroke = Some(Stroke {
                    color: Some(Color::rgb(0x1E, 0x29, 0x3B)),
                    width_pt: 1.1,
                    dash: if *dashed { DashPattern::Dash } else { DashPattern::Solid },
                    end_arrow: *end_arrow,
                    ..Default::default()
                });
                if !label.is_empty() {
                    let mut stxt = ShapeText::plain(label.as_str());
                    if let Some(cs) = stxt.char_styles.first_mut() {
                        cs.size_pt = 9.0;
                    }
                    conn.text = stxt;
                    conn.style.text_bkgnd = Some(Color::rgb(0xFF, 0xFF, 0xFF));
                }
                page.add_shape(conn);
            }
            SeqEvent::Note { col_a, col_b, text } => {
                let xa = col_cx.get(*col_a).copied().unwrap_or(margin);
                let xb = col_cx.get(*col_b).copied().unwrap_or(xa);
                let left = xa.min(xb) - 0.7;
                let w = ((xa - xb).abs() + 1.4).max(1.5);
                let h = 0.44;
                let mut note = build_node_shape(
                    doc.alloc_id(),
                    "Note",
                    text,
                    NodeShapeKind::Rect,
                    Some(Fill::Solid(Color::rgb(0xFE, 0xF9, 0xC3))),
                    Some(Stroke {
                        color: Some(Color::rgb(0xCA, 0x8A, 0x04)),
                        width_pt: 0.9,
                        ..Default::default()
                    }),
                    None,
                );
                note.xform = Xform2D::rect(left, y - h * 0.5, w, h);
                page.add_shape(note);
            }
        }
    }

    loaded.nodes = participants.len() as u64;
    loaded.edges = msg_count;
    doc.pages = vec![page];
    let fit_ops = fit_page_to_content_ops(&doc, 0, 0.6);
    for op in fit_ops {
        let _ = op.apply(&mut doc);
    }
    Ok(doc)
}

fn parse_participant_decl(rest: &str, report: &mut Report) -> (String, String) {
    let rest = rest.trim();
    if let Some((id_part, alias_part)) = rest.split_once(" as ") {
        let id = id_part.trim().trim_matches('"');
        let alias = truncate_label(
            &normalize_label_breaks(alias_part.trim().trim_matches('"')),
            MAX_LABEL_BYTES,
            report,
        );
        return (truncate_name(id), alias);
    }
    let clean = rest.trim_matches('"');
    let label = truncate_label(&normalize_label_breaks(clean), MAX_LABEL_BYTES, report);
    (truncate_name(clean), label)
}

fn parse_seq_message<'a>(
    line: &'a str,
    report: &mut Report,
) -> Option<(&'a str, &'a str, bool, u8, String)> {
    const ARROWS: &[(&str, bool, u8)] = &[
        ("-->>", true, 4),
        ("->>", false, 4),
        ("-->", true, 1),
        ("->", false, 1),
        ("--x", true, 24),
        ("-x", false, 24),
        ("--)", true, 1),
        ("-)", false, 1),
    ];
    let (lhs_rhs, msg_raw) = match line.split_once(':') {
        Some((a, b)) => (a.trim(), b.trim()),
        None => (line.trim(), ""),
    };
    for &(op, dashed, arrow) in ARROWS {
        if let Some((src, dst)) = lhs_rhs.split_once(op) {
            let src = src.trim();
            let dst = dst.trim().trim_start_matches(['+', '-']).trim();
            if !src.is_empty() && !dst.is_empty() {
                let lbl = truncate_label(&normalize_label_breaks(msg_raw), MAX_LABEL_BYTES, report);
                return Some((src, dst, dashed, arrow, lbl));
            }
        }
    }
    None
}

// ── Class Diagram & ER Diagram Parsers ───────────────────────────────────────

fn parse_class_diagram(
    lines: &[&str],
    budget: &mut TokenBudget,
    loaded: &mut Loaded,
) -> Result<Diagram, MermaidError> {
    let mut order: Vec<String> = Vec::new();
    let mut members: HashMap<String, Vec<String>> = HashMap::new();
    let mut edges: Vec<FlowEdge> = Vec::new();
    let mut cur_class: Option<String> = None;

    let ensure_cls = |name: &str, order: &mut Vec<String>, members: &mut HashMap<String, Vec<String>>| -> Result<String, MermaidError> {
        let key = truncate_name(name.trim().trim_matches('`').trim_matches('"'));
        if !members.contains_key(&key) {
            if members.len() >= MAX_NODES {
                return Err(MermaidError::Limit(format!(
                    "classes exceed MAX_NODES ({MAX_NODES})"
                )));
            }
            order.push(key.clone());
            members.insert(key.clone(), Vec::new());
        }
        Ok(key)
    };

    for &line in lines {
        budget.charge(1)?;
        if let Some(ref cname) = cur_class {
            if line == "}" {
                cur_class = None;
                continue;
            }
            if let Some(list) = members.get_mut(cname) {
                if list.len() < 64 {
                    list.push(truncate_label(line, 256, &mut loaded.report));
                }
            }
            continue;
        }
        if let Some(rest) = strip_keyword(line, "class") {
            let has_open = rest.contains('{');
            let cname = rest
                .split(['{', ' '])
                .next()
                .unwrap_or("")
                .trim();
            if !cname.is_empty() {
                let key = ensure_cls(cname, &mut order, &mut members)?;
                if has_open && !rest.contains('}') {
                    cur_class = Some(key);
                }
            }
            continue;
        }
        if let Some(edge) = parse_class_relation(line, &mut loaded.report) {
            let src = ensure_cls(&edge.src, &mut order, &mut members)?;
            let dst = ensure_cls(&edge.dst, &mut order, &mut members)?;
            if edges.len() >= MAX_EDGES {
                return Err(MermaidError::Limit(format!(
                    "class relationships exceed MAX_EDGES ({MAX_EDGES})"
                )));
            }
            edges.push(FlowEdge { src, dst, ..edge });
            continue;
        }
        // Single-line member: `Animal : +int age`
        if let Some((cname, mem)) = line.split_once(':') {
            let cname = cname.trim();
            if !cname.is_empty() && !cname.contains(' ') {
                let key = ensure_cls(cname, &mut order, &mut members)?;
                if let Some(list) = members.get_mut(&key) {
                    if list.len() < 64 {
                        list.push(truncate_label(mem.trim(), 256, &mut loaded.report));
                    }
                }
            }
        }
    }

    build_block_graph_diagram(
        "Mermaid Class Diagram",
        "Class Diagram",
        LayoutDir::TopToBottom,
        &order,
        &members,
        &edges,
        Color::rgb(0xEE, 0xF2, 0xFF),
        loaded,
    )
}

fn parse_class_relation(line: &str, report: &mut Report) -> Option<FlowEdge> {
    const OPS: &[(&str, bool, u8, u8)] = &[
        ("<|--", false, 16, 0),
        ("--|>", false, 0, 16),
        ("<|..", true, 16, 0),
        ("..|>", true, 0, 16),
        ("*--", false, 11, 0),
        ("--*", false, 0, 11),
        ("o--", false, 22, 0),
        ("--o", false, 0, 22),
        ("<..", true, 4, 0),
        ("..>", true, 0, 4),
        ("<--", false, 4, 0),
        ("-->", false, 0, 4),
        ("--", false, 0, 0),
        ("..", true, 0, 0),
    ];
    let (rel_part, label_raw) = match line.split_once(':') {
        Some((a, b)) => (a.trim(), b.trim()),
        None => (line.trim(), ""),
    };
    for &(op, dashed, ba, ea) in OPS {
        if let Some((l, r)) = rel_part.split_once(op) {
            let src = l.split_whitespace().next()?.trim_matches('"');
            let dst = r.split_whitespace().last()?.trim_matches('"');
            if !src.is_empty() && !dst.is_empty() {
                let label = truncate_label(&normalize_label_breaks(label_raw), MAX_LABEL_BYTES, report);
                return Some(FlowEdge {
                    src: src.to_string(),
                    dst: dst.to_string(),
                    label,
                    dash: if dashed { DashPattern::Dash } else { DashPattern::Solid },
                    width_pt: 1.0,
                    begin_arrow: ba,
                    end_arrow: ea,
                });
            }
        }
    }
    None
}

fn parse_er_diagram(
    lines: &[&str],
    budget: &mut TokenBudget,
    loaded: &mut Loaded,
) -> Result<Diagram, MermaidError> {
    let mut order: Vec<String> = Vec::new();
    let mut members: HashMap<String, Vec<String>> = HashMap::new();
    let mut edges: Vec<FlowEdge> = Vec::new();
    let mut cur_ent: Option<String> = None;

    let ensure_ent = |name: &str, order: &mut Vec<String>, members: &mut HashMap<String, Vec<String>>| -> Result<String, MermaidError> {
        let key = truncate_name(name.trim().trim_matches('"'));
        if !members.contains_key(&key) {
            if members.len() >= MAX_NODES {
                return Err(MermaidError::Limit(format!(
                    "ER entities exceed MAX_NODES ({MAX_NODES})"
                )));
            }
            order.push(key.clone());
            members.insert(key.clone(), Vec::new());
        }
        Ok(key)
    };

    for &line in lines {
        budget.charge(1)?;
        if let Some(ref ename) = cur_ent {
            if line == "}" {
                cur_ent = None;
                continue;
            }
            if let Some(list) = members.get_mut(ename) {
                if list.len() < 64 {
                    list.push(truncate_label(line, 256, &mut loaded.report));
                }
            }
            continue;
        }
        if line.ends_with('{') {
            let ename = line.trim_end_matches('{').trim();
            if !ename.is_empty() {
                let key = ensure_ent(ename, &mut order, &mut members)?;
                cur_ent = Some(key);
            }
            continue;
        }
        if let Some(edge) = parse_er_relation(line, &mut loaded.report) {
            let src = ensure_ent(&edge.src, &mut order, &mut members)?;
            let dst = ensure_ent(&edge.dst, &mut order, &mut members)?;
            if edges.len() >= MAX_EDGES {
                return Err(MermaidError::Limit(format!(
                    "ER relationships exceed MAX_EDGES ({MAX_EDGES})"
                )));
            }
            edges.push(FlowEdge { src, dst, ..edge });
        }
    }

    build_block_graph_diagram(
        "Mermaid ER Diagram",
        "ER Diagram",
        LayoutDir::LeftToRight,
        &order,
        &members,
        &edges,
        Color::rgb(0xEC, 0xFE, 0xFF),
        loaded,
    )
}

fn parse_er_relation(line: &str, report: &mut Report) -> Option<FlowEdge> {
    let (rel_part, label_raw) = match line.split_once(':') {
        Some((a, b)) => (a.trim(), b.trim().trim_matches('"')),
        None => (line.trim(), ""),
    };
    let parts: Vec<&str> = rel_part.split_whitespace().collect();
    if parts.len() < 3 {
        return None;
    }
    let src = parts[0].trim_matches('"');
    let op = parts[1];
    let dst = parts[2].trim_matches('"');
    if !(op.contains("--") || op.contains("..")) {
        return None;
    }
    let dashed = op.contains("..");
    let begin_arrow = if op.starts_with('}') { 27 } else { 25 };
    let end_arrow = if op.ends_with('{') { 27 } else { 25 };
    let label = truncate_label(&normalize_label_breaks(label_raw), MAX_LABEL_BYTES, report);
    Some(FlowEdge {
        src: src.to_string(),
        dst: dst.to_string(),
        label,
        dash: if dashed { DashPattern::Dash } else { DashPattern::Solid },
        width_pt: 1.0,
        begin_arrow,
        end_arrow,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_block_graph_diagram(
    title: &str,
    page_name: &str,
    dir: LayoutDir,
    order: &[String],
    members: &HashMap<String, Vec<String>>,
    edges: &[FlowEdge],
    fill_color: Color,
    loaded: &mut Loaded,
) -> Result<Diagram, MermaidError> {
    let mut doc = Diagram::new();
    doc.title = title.into();
    let mut page = Page::new(1, page_name);
    doc.next_id = 2;

    let mut id_map: BTreeMap<String, ShapeId> = BTreeMap::new();
    for name in order {
        let sid = doc.alloc_id();
        id_map.insert(name.clone(), sid);
        let mut text = name.clone();
        if let Some(mems) = members.get(name) {
            if !mems.is_empty() {
                text.push_str("\n────────");
                for m in mems {
                    text.push('\n');
                    text.push_str(m);
                }
            }
        }
        let shape = build_node_shape(
            sid,
            name,
            &text,
            NodeShapeKind::Rect,
            Some(Fill::Solid(fill_color)),
            None,
            None,
        );
        page.add_shape(shape);
    }

    for e in edges {
        let (Some(&src_id), Some(&dst_id)) = (id_map.get(&e.src), id_map.get(&e.dst)) else {
            continue;
        };
        let cid = doc.alloc_id();
        let (conn, cb, ce) = make_glued_connector(
            cid,
            src_id,
            dst_id,
            &e.label,
            e.dash.clone(),
            e.width_pt,
            e.begin_arrow,
            e.end_arrow,
            None,
            None,
        );
        page.add_shape(conn);
        page.connects.push(cb);
        page.connects.push(ce);
    }

    loaded.nodes = order.len() as u64;
    loaded.edges = edges.len() as u64;
    doc.pages = vec![page];
    apply_layout_and_fit(&mut doc, LayoutAlgorithm::Hierarchical(dir));
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use officina_diagram::native::{read_diagram, write_diagram};

    #[test]
    fn mermaid_flowchart_shapes_subgraphs_edges_and_styles() {
        let src = br#"
        %% Architecture flowchart
        flowchart LR
            subgraph svc [Backend Services]
                A[API Gateway] --> B(Auth Service)
                B -->|valid| C{Decision}
                C -- yes --> D[(Postgres DB)]
                C -.->|retry| E([Worker])
                E ==> F[[Subroutine]]
                F <--> G((Cache))
                G --o H{{Metrics}}
                H --x A
            end
            classDef accent fill:#dbeafe,stroke:#1d4ed8,stroke-width:2px,color:#1e3a8a
            class A,D accent
            style C fill:#fef3c7,stroke:#d97706
        "#;
        let (doc, loaded) = read(src).expect("parse flowchart");
        assert_eq!(loaded.nodes, 8);
        assert_eq!(loaded.edges, 8);
        let p = &doc.pages[0];
        let container = p
            .shapes
            .iter()
            .find(|s| matches!(s.structure.kind, StructureKind::Container { .. }))
            .expect("subgraph container");
        assert_eq!(container.structure.members.len(), 8);
        let api = p.shapes.iter().find(|s| s.name == "A").expect("node A");
        assert_eq!(api.style.fill, Some(Fill::Solid(Color::rgb(0xDB, 0xEA, 0xFE))));
        let native = write_diagram(&doc, None).expect("write .odiagram");
        let rt = read_diagram(&native).expect("read .odiagram");
        assert_eq!(rt.pages[0].shapes.len(), p.shapes.len());
    }

    #[test]
    fn mermaid_sequence_class_and_er_diagrams() {
        let seq = br#"
        sequenceDiagram
            participant Client as Web Client
            actor Admin
            Client->>+API: POST /login
            API-->>-Client: 200 OK
            Admin->API: Audit
            Note over Client,API: Encrypted channel
        "#;
        let (doc, loaded) = read(seq).expect("parse sequence");
        assert_eq!(loaded.nodes, 3);
        assert_eq!(loaded.edges, 3);
        let native = write_diagram(&doc, None).expect("write sequence .odiagram");
        assert!(read_diagram(&native).is_ok());

        let cls = br#"
        classDiagram
            class Shape {
                +id u32
                +draw()
            }
            Shape <|-- Rect : inherits
            Page *-- Shape : owns
        "#;
        let (cdoc, cloaded) = read(cls).expect("parse classDiagram");
        assert_eq!(cloaded.nodes, 3);
        assert_eq!(cloaded.edges, 2);
        assert!(write_diagram(&cdoc, None).is_ok());

        let er = br#"
        erDiagram
            CUSTOMER ||--o{ ORDER : places
            ORDER {
                int id
                string status
            }
        "#;
        let (edoc, eloaded) = read(er).expect("parse erDiagram");
        assert_eq!(eloaded.nodes, 2);
        assert_eq!(eloaded.edges, 1);
        assert!(write_diagram(&edoc, None).is_ok());
    }

    #[test]
    fn mermaid_adversarial_limits_and_validation() {
        // Invalid UTF-8 & control chars
        assert_eq!(read(b"\xff\xfe flowchart TD").unwrap_err(), MermaidError::InvalidUtf8);
        assert_eq!(read(b"flowchart TD\nA\x00B --> C").unwrap_err(), MermaidError::ControlChar);

        // 40-deep nested subgraphs refused
        let mut deep = String::from("flowchart TD\n");
        for i in 0..40 {
            deep.push_str(&format!("subgraph s{i}\n"));
        }
        deep.push_str("A --> B\n");
        for _ in 0..40 {
            deep.push_str("end\n");
        }
        assert!(matches!(read(deep.as_bytes()), Err(MermaidError::Limit(_))));

        // 300k token bomb refused
        let mut bomb = String::from("flowchart TD\n");
        for _ in 0..100_000 {
            bomb.push_str("A --> B\n");
        }
        assert!(matches!(read(bomb.as_bytes()), Err(MermaidError::Limit(_))));
    }
}
