//! Rich-text per-run inline formatting and lightweight Markdown runs engine
//! (`docs/spec/officina-diagram.md`).
//!
//! Operates directly on the native [`ShapeText`] / [`TextRun`] / [`CharStyle`] /
//! [`ParaStyle`] model so formatted shapes render identically across Fresco,
//! PDF, SVG, PNG, `.odiagram`, `.vsdx`, and `.odg`.

use crate::model::{
    CharStyle, Color, Diagram, HAlign, ParaStyle, ShapeId, ShapeText, TextRun, MAX_NAME_BYTES,
    MAX_TEXT_PER_SHAPE,
};
use crate::ops::DiagramOp;

/// Hard ceiling on total UTF-8 bytes in a rich-text block (`256 KiB`, matching
/// [`MAX_TEXT_PER_SHAPE`]).
pub const MAX_TEXT_BYTES: usize = MAX_TEXT_PER_SHAPE;

/// Hard ceiling on [`TextRun`] segments emitted for a single shape text block.
pub const MAX_TEXT_RUNS: usize = 1_024;

/// Minimum allowed font size in points.
pub const MIN_FONT_SIZE_PT: f64 = 4.0;

/// Maximum allowed font size in points.
pub const MAX_FONT_SIZE_PT: f64 = 144.0;

/// Monospace font family used for inline `` `code` `` spans.
pub const MONO_FONT_FAMILY: &str = "IBM Plex Mono";

/// Canonical bullet prefix matching `.vsdx` (`Bullet=1`) and `.odg` conventions.
pub const BULLET_PREFIX: &str = "\u{2022} ";

/// Type alias matching [`ParaStyle::align`] for convenience.
pub type TextAlign = HAlign;

/// Canonical bullet characters recognized across `.vsdx`, `.vdx`, and `.odg`.
const BULLET_CHARS: [char; 8] = [
    '\u{2022}', // • (Visio Bullet=1, ODF default)
    '\u{25E6}', // ◦ (Visio Bullet=2)
    '\u{25AA}', // ▪ (Visio Bullet=3)
    '\u{25AB}', // ▫ (Visio Bullet=4)
    '\u{25C6}', // ◆ (Visio Bullet=5)
    '\u{27A2}', // ➢ (Visio Bullet=6)
    '\u{2713}', // ✓ (Visio Bullet=7)
    '\u{2023}', // ‣ (triangular bullet)
];

/// Patch describing atomic rich-text style updates for a shape's [`ShapeText`].
///
/// Any `None` field leaves that attribute unchanged.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RichTextPatch {
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub underline: Option<bool>,
    pub color: Option<Color>,
    pub font_size_pt: Option<f64>,
    pub font_size_delta_pt: Option<f64>,
    pub bullet: Option<bool>,
    pub align: Option<HAlign>,
}

/// Applies `patch` to `shape_id` on `doc.pages[page_idx]` in a single atomic,
/// invertible [`DiagramOp::SetShapeText`] transaction.
///
/// - Rejects non-finite `font_size_pt` / `font_size_delta_pt` values.
/// - Clamps resulting font sizes to `4.0..=144.0 pt`.
/// - Toggles `• ` bullet prefixes across non-empty paragraphs cleanly without
///   duplicating existing bullets, matching `.vsdx`/`.odg` conventions.
/// - Updates paragraph alignment across all paragraph styles.
pub fn apply_rich_text_style_ops(
    doc: &Diagram,
    page_idx: usize,
    shape_id: ShapeId,
    patch: &RichTextPatch,
) -> Result<Vec<DiagramOp>, String> {
    let page = doc
        .pages
        .get(page_idx)
        .ok_or_else(|| format!("page index {page_idx} out of range"))?;
    let shape = page
        .shape(shape_id)
        .ok_or_else(|| format!("shape {shape_id} not found on page {page_idx}"))?;

    if let Some(sz) = patch.font_size_pt {
        if !sz.is_finite() {
            return Err("font_size_pt must be finite".into());
        }
    }
    if let Some(delta) = patch.font_size_delta_pt {
        if !delta.is_finite() {
            return Err("font_size_delta_pt must be finite".into());
        }
    }

    let mut text = shape.text.clone();
    ensure_referenced_styles(&mut text);

    let update_size = patch.font_size_pt.is_some() || patch.font_size_delta_pt.is_some();
    for cs in &mut text.char_styles {
        if let Some(b) = patch.bold {
            cs.bold = b;
        }
        if let Some(i) = patch.italic {
            cs.italic = i;
        }
        if let Some(u) = patch.underline {
            cs.underline = u;
        }
        if let Some(c) = patch.color {
            cs.color = c;
        }
        if update_size {
            let base_sz = match patch.font_size_pt {
                Some(sz) => sz,
                None => finite_font_size(cs.size_pt),
            };
            let next_sz = match patch.font_size_delta_pt {
                Some(delta) => base_sz + delta,
                None => base_sz,
            };
            cs.size_pt = clamp_font_size(next_sz);
        }
    }

    if let Some(align) = patch.align {
        for ps in &mut text.para_styles {
            ps.align = align;
        }
    }

    if let Some(enable_bullets) = patch.bullet {
        let base_char_ix = text.char_styles.first().map_or(0, |c| c.ix);
        apply_bullet_toggle(&mut text, enable_bullets, base_char_ix);
    }

    Ok(vec![DiagramOp::SetShapeText {
        page_id: page.id,
        shape_id,
        text: Box::new(text),
    }])
}

/// Parses lightweight inline markup into a native multi-run [`ShapeText`].
///
/// Supported syntax:
/// - `**bold**`, `*italic*`, `***bold italic***`, `` `mono` `` (with `IBM Plex Mono`)
/// - `- item` (and existing `• item`) bulleted lines
///
/// Strictly bounded by [`MAX_TEXT_BYTES`] and [`MAX_TEXT_RUNS`], UTF-8
/// char-boundary safe, and never panics on unbalanced markers or control
/// characters.
pub fn parse_inline_rich_text(
    input: &str,
    base_char: &CharStyle,
    base_para: &ParaStyle,
) -> ShapeText {
    let clean_base_char = sanitize_char_style(base_char, 0);
    let clean_base_para = sanitize_para_style(base_para, 0);

    let sanitized = sanitize_and_bound_input(input, MAX_TEXT_BYTES);
    if sanitized.is_empty() {
        return ShapeText {
            runs: Vec::new(),
            char_styles: vec![clean_base_char],
            para_styles: vec![clean_base_para],
            tabs: Vec::new(),
            fields: Vec::new(),
            xform: None,
        };
    }

    let mut builder = RunBuilder::new(clean_base_char, clean_base_para);
    let lines: Vec<&str> = sanitized.split('\n').collect();
    let last_line = lines.len().saturating_sub(1);

    for (line_idx, &line) in lines.iter().enumerate() {
        if builder.is_full() {
            break;
        }
        let body = if let Some(rest) = line.strip_prefix("- ") {
            builder.push_span(BULLET_PREFIX, InlineFlags::default());
            rest
        } else if let Some((_, rest)) = strip_bullet_prefix(line) {
            builder.push_span(BULLET_PREFIX, InlineFlags::default());
            rest
        } else {
            line
        };

        parse_inline_line(body, InlineFlags::default(), &mut builder);

        if line_idx < last_line && !builder.is_full() {
            builder.push_newline();
        }
    }

    builder.finish()
}

/// Formats a native [`ShapeText`] back into lightweight inline markup
/// (`**bold**`, `*italic*`, `` `mono` ``, and `- item` bullet lines) suitable
/// for lossless round-tripping through [`parse_inline_rich_text`].
///
/// Output is strictly bounded to [`MAX_TEXT_BYTES`] at a UTF-8 char boundary.
pub fn format_inline_rich_text(block: &ShapeText) -> String {
    if block.runs.is_empty() {
        return String::new();
    }

    let base_is_mono = block
        .char_styles
        .iter()
        .find(|c| c.ix == 0)
        .or_else(|| block.char_styles.first())
        .is_some_and(|c| is_mono_font(&c.font));

    let paragraphs = split_runs_into_paragraphs(block);
    let mut out = String::new();

    for (pi, para) in paragraphs.iter().enumerate() {
        if pi > 0 && !push_bounded_str(&mut out, "\n", MAX_TEXT_BYTES) {
            break;
        }

        let mut spans: Vec<(String, u32)> = Vec::with_capacity(para.runs.len());
        for run in &para.runs {
            let chunk = resolve_run_text(block, run);
            if !chunk.is_empty() {
                spans.push((chunk.to_string(), run.char_ix));
            }
        }

        let mut is_bullet = false;
        if let Some((first_text, _)) = spans.first_mut() {
            if let Some((_, rest)) = strip_bullet_prefix(first_text) {
                is_bullet = true;
                *first_text = rest.to_string();
            }
        }
        if is_bullet {
            if !push_bounded_str(&mut out, "- ", MAX_TEXT_BYTES) {
                break;
            }
            spans.retain(|(s, _)| !s.is_empty());
        }

        for (seg, char_ix) in spans {
            let cs = block
                .char_styles
                .iter()
                .find(|c| c.ix == char_ix)
                .cloned()
                .unwrap_or_default();
            let mono = !base_is_mono && is_mono_font(&cs.font);
            let formatted = format_styled_segment(&seg, cs.bold, cs.italic, mono);
            if !push_bounded_str(&mut out, &formatted, MAX_TEXT_BYTES) {
                break;
            }
        }
    }

    out
}

/// Parses `markup` via [`parse_inline_rich_text`] and applies it onto `shape_id`
/// in one atomic, undoable [`DiagramOp::SetShapeText`] transaction, preserving
/// the shape's existing base font, size, color, paragraph alignment, tab stops,
/// and text box transform.
pub fn set_shape_rich_text_ops(
    doc: &Diagram,
    page_idx: usize,
    shape_id: ShapeId,
    markup: &str,
) -> Result<Vec<DiagramOp>, String> {
    let page = doc
        .pages
        .get(page_idx)
        .ok_or_else(|| format!("page index {page_idx} out of range"))?;
    let shape = page
        .shape(shape_id)
        .ok_or_else(|| format!("shape {shape_id} not found on page {page_idx}"))?;

    let base_char = shape
        .text
        .char_styles
        .iter()
        .find(|c| c.ix == 0)
        .or_else(|| shape.text.char_styles.first())
        .cloned()
        .unwrap_or_default();
    let base_para = shape
        .text
        .para_styles
        .iter()
        .find(|p| p.ix == 0)
        .or_else(|| shape.text.para_styles.first())
        .cloned()
        .unwrap_or_default();

    let mut next_text = parse_inline_rich_text(markup, &base_char, &base_para);
    next_text.tabs = shape.text.tabs.clone();
    next_text.xform = shape.text.xform;

    Ok(vec![DiagramOp::SetShapeText {
        page_id: page.id,
        shape_id,
        text: Box::new(next_text),
    }])
}

// ── Internal helpers ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct InlineFlags {
    bold: bool,
    italic: bool,
    mono: bool,
}

struct RunBuilder {
    char_styles: Vec<CharStyle>,
    para_styles: Vec<ParaStyle>,
    runs: Vec<TextRun>,
    total_bytes: usize,
}

impl RunBuilder {
    fn new(base_char: CharStyle, base_para: ParaStyle) -> Self {
        RunBuilder {
            char_styles: vec![base_char],
            para_styles: vec![base_para],
            runs: Vec::new(),
            total_bytes: 0,
        }
    }

    fn is_full(&self) -> bool {
        self.total_bytes >= MAX_TEXT_BYTES
    }

    fn style_ix(&mut self, flags: InlineFlags) -> u32 {
        let base = &self.char_styles[0];
        let mut target = base.clone();
        if flags.bold {
            target.bold = true;
        }
        if flags.italic {
            target.italic = true;
        }
        if flags.mono {
            target.font = MONO_FONT_FAMILY.to_string();
        }
        for existing in &self.char_styles {
            if char_styles_equal_ignoring_ix(existing, &target) {
                return existing.ix;
            }
        }
        let next_ix = self
            .char_styles
            .iter()
            .map(|c| c.ix)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        target.ix = next_ix;
        self.char_styles.push(target);
        next_ix
    }

    fn push_span(&mut self, text: &str, flags: InlineFlags) {
        if text.is_empty() || self.total_bytes >= MAX_TEXT_BYTES {
            return;
        }
        let remaining = MAX_TEXT_BYTES.saturating_sub(self.total_bytes);
        let bounded = truncate_utf8(text, remaining);
        if bounded.is_empty() {
            return;
        }
        let char_ix = self.style_ix(flags);
        if let Some(last) = self.runs.last_mut() {
            if last.field_ix.is_none() && last.para_ix == 0 && last.char_ix == char_ix {
                last.text.push_str(bounded);
                self.total_bytes = self.total_bytes.saturating_add(bounded.len());
                return;
            }
        }
        if self.runs.len() >= MAX_TEXT_RUNS {
            if let Some(last) = self.runs.last_mut() {
                if last.field_ix.is_none() {
                    last.text.push_str(bounded);
                    self.total_bytes = self.total_bytes.saturating_add(bounded.len());
                }
            }
            return;
        }
        self.runs.push(TextRun {
            text: bounded.to_string(),
            char_ix,
            para_ix: 0,
            field_ix: None,
        });
        self.total_bytes = self.total_bytes.saturating_add(bounded.len());
    }

    fn push_newline(&mut self) {
        if self.total_bytes >= MAX_TEXT_BYTES {
            return;
        }
        if let Some(last) = self.runs.last_mut() {
            if last.field_ix.is_none() && last.para_ix == 0 {
                last.text.push('\n');
                self.total_bytes = self.total_bytes.saturating_add(1);
                return;
            }
        }
        if self.runs.len() < MAX_TEXT_RUNS {
            self.runs.push(TextRun {
                text: "\n".into(),
                char_ix: 0,
                para_ix: 0,
                field_ix: None,
            });
            self.total_bytes = self.total_bytes.saturating_add(1);
        }
    }

    fn finish(self) -> ShapeText {
        ShapeText {
            runs: self.runs,
            char_styles: self.char_styles,
            para_styles: self.para_styles,
            tabs: Vec::new(),
            fields: Vec::new(),
            xform: None,
        }
    }
}

fn char_styles_equal_ignoring_ix(a: &CharStyle, b: &CharStyle) -> bool {
    a.font == b.font
        && a.size_pt.to_bits() == b.size_pt.to_bits()
        && a.color == b.color
        && a.bold == b.bold
        && a.italic == b.italic
        && a.underline == b.underline
        && a.strike == b.strike
}

/// Single-pass O(n) inline parser for one line (no `\n` inside `line`).
///
/// Tracks delimiter exhaustion flags so pathological unbalanced runs of `*`,
/// `**`, `***`, or `` ` `` never cause quadratic rescanning.
fn parse_inline_line(line: &str, flags: InlineFlags, builder: &mut RunBuilder) {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut plain_start = 0usize;

    let mut no_more_backtick = false;
    let mut no_more_triple = false;
    let mut no_more_double = false;
    let mut no_more_single = false;

    while i < len && !builder.is_full() {
        let b = bytes[i];
        if b == b'`' && !flags.mono && !no_more_backtick {
            if let Some(close) = find_next_byte(bytes, i + 1, b'`') {
                if close > i + 1 {
                    if plain_start < i {
                        builder.push_span(&line[plain_start..i], flags);
                    }
                    let inner = &line[(i + 1)..close];
                    let mut inner_flags = flags;
                    inner_flags.mono = true;
                    builder.push_span(inner, inner_flags);
                    i = close + 1;
                    plain_start = i;
                    continue;
                }
            } else {
                no_more_backtick = true;
            }
            i += 1;
            continue;
        }

        if b == b'*' && !flags.mono {
            // 1. Try `***bold italic***`.
            if !flags.bold
                && !flags.italic
                && !no_more_triple
                && line[i..].starts_with("***")
            {
                if let Some(close) = find_closing_delim(line, i + 3, "***") {
                    let inner = &line[(i + 3)..close];
                    if is_valid_emphasis_inner(inner) {
                        if plain_start < i {
                            builder.push_span(&line[plain_start..i], flags);
                        }
                        let mut inner_flags = flags;
                        inner_flags.bold = true;
                        inner_flags.italic = true;
                        parse_inline_line(inner, inner_flags, builder);
                        i = close + 3;
                        plain_start = i;
                        continue;
                    }
                } else {
                    no_more_triple = true;
                }
            }

            // 2. Try `**bold**`.
            if !flags.bold && !no_more_double && line[i..].starts_with("**") {
                if let Some(close) = find_closing_delim(line, i + 2, "**") {
                    let inner = &line[(i + 2)..close];
                    if is_valid_emphasis_inner(inner) {
                        if plain_start < i {
                            builder.push_span(&line[plain_start..i], flags);
                        }
                        let mut inner_flags = flags;
                        inner_flags.bold = true;
                        parse_inline_line(inner, inner_flags, builder);
                        i = close + 2;
                        plain_start = i;
                        continue;
                    }
                } else {
                    no_more_double = true;
                }
            }

            // 3. Try `*italic*` (skip when positioned inside an unmatched `**` pair).
            if !flags.italic && !no_more_single && !line[i..].starts_with("**") {
                if let Some(close) = find_closing_single_star(line, i + 1) {
                    let inner = &line[(i + 1)..close];
                    if is_valid_emphasis_inner(inner) {
                        if plain_start < i {
                            builder.push_span(&line[plain_start..i], flags);
                        }
                        let mut inner_flags = flags;
                        inner_flags.italic = true;
                        parse_inline_line(inner, inner_flags, builder);
                        i = close + 1;
                        plain_start = i;
                        continue;
                    }
                } else {
                    no_more_single = true;
                }
            }

            i += 1;
            continue;
        }

        // Advance by one full UTF-8 character.
        let ch_len = line[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }

    if plain_start < len && !builder.is_full() {
        builder.push_span(&line[plain_start..len], flags);
    }
}

fn find_next_byte(bytes: &[u8], start: usize, needle: u8) -> Option<usize> {
    if start >= bytes.len() {
        return None;
    }
    bytes[start..]
        .iter()
        .position(|&b| b == needle)
        .map(|off| start + off)
}

fn find_closing_delim(line: &str, start: usize, delim: &str) -> Option<usize> {
    if start >= line.len() {
        return None;
    }
    line[start..].find(delim).map(|off| start + off)
}

fn find_closing_single_star(line: &str, start: usize) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut pos = start;
    while pos < bytes.len() {
        if bytes[pos] == b'*' {
            let next_is_star = pos + 1 < bytes.len() && bytes[pos + 1] == b'*';
            let prev_is_star = pos > start && bytes[pos - 1] == b'*';
            if !next_is_star && !prev_is_star {
                return Some(pos);
            }
            // Skip over contiguous `**` run so we don't confuse bold markers with `*`.
            while pos < bytes.len() && bytes[pos] == b'*' {
                pos += 1;
            }
            continue;
        }
        pos += 1;
    }
    None
}

fn is_valid_emphasis_inner(inner: &str) -> bool {
    if inner.is_empty() {
        return false;
    }
    let first = inner.chars().next();
    let last = inner.chars().next_back();
    match (first, last) {
        (Some(f), Some(l)) => !f.is_whitespace() && !l.is_whitespace(),
        _ => false,
    }
}

fn is_mono_font(font: &str) -> bool {
    let lower = font.to_ascii_lowercase();
    lower.contains("mono") || lower.contains("courier") || lower.contains("consolas")
}

fn format_styled_segment(seg: &str, bold: bool, italic: bool, mono: bool) -> String {
    if seg.is_empty() {
        return String::new();
    }
    if mono && !bold && !italic {
        return format!("`{seg}`");
    }
    if !bold && !italic && !mono {
        return seg.to_string();
    }

    // Move leading/trailing whitespace outside emphasis markers so formatting
    // round-trips cleanly through `parse_inline_rich_text`.
    let lead_end = seg
        .char_indices()
        .find(|&(_, c)| !c.is_whitespace())
        .map_or(seg.len(), |(idx, _)| idx);
    if lead_end == seg.len() {
        return seg.to_string();
    }
    let trail_start = seg
        .char_indices()
        .rev()
        .find(|&(_, c)| !c.is_whitespace())
        .map_or(lead_end, |(idx, c)| idx + c.len_utf8());

    let lead = &seg[..lead_end];
    let core = &seg[lead_end..trail_start];
    let trail = &seg[trail_start..];

    let inner = if mono {
        format!("`{core}`")
    } else {
        core.to_string()
    };

    match (bold, italic) {
        (true, true) => format!("{lead}***{inner}***{trail}"),
        (true, false) => format!("{lead}**{inner}**{trail}"),
        (false, true) => format!("{lead}*{inner}*{trail}"),
        (false, false) => format!("{lead}{inner}{trail}"),
    }
}

fn strip_bullet_prefix(s: &str) -> Option<(char, &str)> {
    let mut chars = s.chars();
    let first = chars.next()?;
    if !BULLET_CHARS.contains(&first) {
        return None;
    }
    let rest = chars.as_str();
    if let Some(after) = rest.strip_prefix(' ').or_else(|| rest.strip_prefix('\t')) {
        Some((first, after))
    } else if rest.is_empty() {
        Some((first, ""))
    } else {
        None
    }
}

struct LogicalParagraph {
    orig_para_ix: u32,
    runs: Vec<TextRun>,
    trailing_nl: bool,
}

fn split_runs_into_paragraphs(text: &ShapeText) -> Vec<LogicalParagraph> {
    let mut paras: Vec<LogicalParagraph> = Vec::new();
    let mut cur_runs: Vec<TextRun> = Vec::new();
    let mut cur_para_ix = text.runs.first().map_or(0, |r| r.para_ix);
    let mut seen_bytes = 0usize;

    for run in text.runs.iter().take(65_536) {
        if cur_runs.is_empty() {
            cur_para_ix = run.para_ix;
        }
        if run.field_ix.is_some() {
            cur_runs.push(run.clone());
            continue;
        }
        if seen_bytes >= MAX_TEXT_BYTES {
            break;
        }
        let rem = MAX_TEXT_BYTES.saturating_sub(seen_bytes);
        let bounded = truncate_utf8(&run.text, rem);
        seen_bytes = seen_bytes.saturating_add(bounded.len());
        let mut first = true;
        for seg in bounded.split('\n') {
            if !first {
                paras.push(LogicalParagraph {
                    orig_para_ix: cur_para_ix,
                    runs: std::mem::take(&mut cur_runs),
                    trailing_nl: true,
                });
                cur_para_ix = run.para_ix;
            }
            first = false;
            if !seg.is_empty() {
                cur_runs.push(TextRun {
                    text: seg.to_string(),
                    char_ix: run.char_ix,
                    para_ix: run.para_ix,
                    field_ix: None,
                });
            }
        }
    }

    if !cur_runs.is_empty() || paras.is_empty() {
        paras.push(LogicalParagraph {
            orig_para_ix: cur_para_ix,
            runs: cur_runs,
            trailing_nl: false,
        });
    }

    paras
}

fn apply_bullet_toggle(text: &mut ShapeText, enable: bool, base_char_ix: u32) {
    if text.runs.is_empty() {
        return;
    }
    let mut paras = split_runs_into_paragraphs(text);

    for p in &mut paras {
        if enable {
            let has_content = p.runs.iter().any(|r| {
                r.field_ix.is_some() || r.text.chars().any(|c| !c.is_whitespace())
            });
            if !has_content {
                continue;
            }
            let first_non_empty = p
                .runs
                .iter()
                .position(|r| r.field_ix.is_some() || !r.text.is_empty());
            if let Some(idx) = first_non_empty {
                let already = p.runs[idx].field_ix.is_none()
                    && strip_bullet_prefix(&p.runs[idx].text).is_some();
                if already {
                    continue;
                }
                if p.runs[idx].field_ix.is_none() && p.runs[idx].char_ix == base_char_ix {
                    let mut prefixed =
                        String::with_capacity(BULLET_PREFIX.len() + p.runs[idx].text.len());
                    prefixed.push_str(BULLET_PREFIX);
                    prefixed.push_str(&p.runs[idx].text);
                    p.runs[idx].text = prefixed;
                } else {
                    p.runs.insert(
                        idx,
                        TextRun {
                            text: BULLET_PREFIX.to_string(),
                            char_ix: base_char_ix,
                            para_ix: p.orig_para_ix,
                            field_ix: None,
                        },
                    );
                }
            }
        } else {
            let first_non_empty = p
                .runs
                .iter()
                .position(|r| r.field_ix.is_some() || !r.text.is_empty());
            if let Some(idx) = first_non_empty {
                if p.runs[idx].field_ix.is_none() {
                    if let Some((_, rest)) = strip_bullet_prefix(&p.runs[idx].text) {
                        let owned = rest.to_string();
                        if owned.is_empty() {
                            p.runs.remove(idx);
                        } else {
                            p.runs[idx].text = owned;
                        }
                    }
                }
            }
        }
    }

    // Reassemble runs with coalescing and strict byte/run ceilings.
    let mut out_runs: Vec<TextRun> = Vec::with_capacity(text.runs.len());
    let mut total_bytes = 0usize;

    for p in paras {
        if total_bytes >= MAX_TEXT_BYTES {
            break;
        }
        let had_runs = !p.runs.is_empty();
        for mut run in p.runs {
            if total_bytes >= MAX_TEXT_BYTES {
                break;
            }
            if run.field_ix.is_some() {
                if out_runs.len() < MAX_TEXT_RUNS {
                    out_runs.push(run);
                }
                continue;
            }
            let remaining = MAX_TEXT_BYTES.saturating_sub(total_bytes);
            if run.text.len() > remaining {
                run.text = truncate_utf8(&run.text, remaining).to_string();
            }
            if run.text.is_empty() {
                continue;
            }
            total_bytes = total_bytes.saturating_add(run.text.len());
            if let Some(last) = out_runs.last_mut() {
                if last.field_ix.is_none()
                    && last.char_ix == run.char_ix
                    && last.para_ix == run.para_ix
                {
                    last.text.push_str(&run.text);
                    continue;
                }
            }
            if out_runs.len() < MAX_TEXT_RUNS {
                out_runs.push(run);
            } else if let Some(last) = out_runs.last_mut() {
                if last.field_ix.is_none() {
                    last.text.push_str(&run.text);
                }
            }
        }

        if p.trailing_nl && total_bytes < MAX_TEXT_BYTES {
            if let Some(last) = out_runs.last_mut() {
                if last.field_ix.is_none()
                    && last.para_ix == p.orig_para_ix
                    && (had_runs || last.char_ix == base_char_ix)
                {
                    last.text.push('\n');
                    total_bytes = total_bytes.saturating_add(1);
                    continue;
                }
            }
            if out_runs.len() < MAX_TEXT_RUNS {
                out_runs.push(TextRun {
                    text: "\n".into(),
                    char_ix: base_char_ix,
                    para_ix: p.orig_para_ix,
                    field_ix: None,
                });
                total_bytes = total_bytes.saturating_add(1);
            }
        }
    }

    text.runs = out_runs;
}

fn ensure_referenced_styles(text: &mut ShapeText) {
    if text.char_styles.is_empty() {
        text.char_styles.push(CharStyle::default());
    }
    if text.para_styles.is_empty() {
        text.para_styles.push(ParaStyle::default());
    }
    let default_cs = text.char_styles[0].clone();
    let default_ps = text.para_styles[0].clone();

    let mut missing_cs: Vec<u32> = Vec::new();
    let mut missing_ps: Vec<u32> = Vec::new();
    for run in &text.runs {
        if !text.char_styles.iter().any(|c| c.ix == run.char_ix)
            && !missing_cs.contains(&run.char_ix)
        {
            missing_cs.push(run.char_ix);
        }
        if !text.para_styles.iter().any(|p| p.ix == run.para_ix)
            && !missing_ps.contains(&run.para_ix)
        {
            missing_ps.push(run.para_ix);
        }
    }
    for ix in missing_cs {
        let mut cs = default_cs.clone();
        cs.ix = ix;
        text.char_styles.push(cs);
    }
    for ix in missing_ps {
        let mut ps = default_ps.clone();
        ps.ix = ix;
        text.para_styles.push(ps);
    }
}

fn resolve_run_text<'a>(block: &'a ShapeText, run: &'a TextRun) -> &'a str {
    if let Some(fix) = run.field_ix {
        if let Some(f) = block.fields.iter().find(|f| f.ix == fix) {
            return f.cached.as_str();
        }
    }
    run.text.as_str()
}

fn sanitize_and_bound_input(input: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(input.len().min(max_bytes));
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        let mapped = if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            '\n'
        } else if ch.is_control() && ch != '\n' && ch != '\t' {
            continue;
        } else {
            ch
        };
        let need = mapped.len_utf8();
        if out.len().saturating_add(need) > max_bytes {
            break;
        }
        out.push(mapped);
    }
    out
}

fn sanitize_char_style(cs: &CharStyle, ix: u32) -> CharStyle {
    let font_trimmed = cs.font.trim();
    let font = if font_trimmed.is_empty() {
        CharStyle::default().font
    } else {
        truncate_utf8(font_trimmed, MAX_NAME_BYTES).to_string()
    };
    CharStyle {
        ix,
        font,
        size_pt: clamp_font_size(finite_font_size(cs.size_pt)),
        color: cs.color,
        bold: cs.bold,
        italic: cs.italic,
        underline: cs.underline,
        strike: cs.strike,
    }
}

fn sanitize_para_style(ps: &ParaStyle, ix: u32) -> ParaStyle {
    let finite_or = |v: f64, fallback: f64| if v.is_finite() { v } else { fallback };
    ParaStyle {
        ix,
        align: ps.align,
        indent_first_in: finite_or(ps.indent_first_in, 0.0).clamp(-100.0, 100.0),
        indent_left_in: finite_or(ps.indent_left_in, 0.0).clamp(-100.0, 100.0),
        indent_right_in: finite_or(ps.indent_right_in, 0.0).clamp(-100.0, 100.0),
        space_before_pt: finite_or(ps.space_before_pt, 0.0).clamp(0.0, 1_000.0),
        space_after_pt: finite_or(ps.space_after_pt, 0.0).clamp(0.0, 1_000.0),
        line_spacing: finite_or(ps.line_spacing, 1.2).clamp(0.5, 5.0),
    }
}

fn finite_font_size(sz: f64) -> f64 {
    if sz.is_finite() {
        sz
    } else {
        CharStyle::default().size_pt
    }
}

fn clamp_font_size(sz: f64) -> f64 {
    if sz.is_finite() {
        sz.clamp(MIN_FONT_SIZE_PT, MAX_FONT_SIZE_PT)
    } else {
        CharStyle::default().size_pt
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn push_bounded_str(out: &mut String, s: &str, max_bytes: usize) -> bool {
    if out.len() >= max_bytes {
        return false;
    }
    let rem = max_bytes.saturating_sub(out.len());
    let slice = truncate_utf8(s, rem);
    out.push_str(slice);
    slice.len() == s.len()
}
