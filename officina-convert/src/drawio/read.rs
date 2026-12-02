//! Hardened draw.io / diagrams.net (`.drawio` `mxfile`) reader.
//!
//! Runs exclusively under `feature = "read"` inside the sandboxed
//! `officina-convert` worker. Enforces every §4.3 hostile-input ceiling before
//! allocation, refuses all XML DTDs (`Event::DocType`) in both outer `<mxfile>`
//! and inner decompressed `<mxGraphModel>` documents, defends against
//! raw-deflate decompression bombs (`MAX_DRAWIO_MODEL_BYTES = 32 MiB`,
//! `MAX_INFLATE_RATIO = 1000×`), guards against cyclic `parent` chains and deep
//! nesting (`> MAX_GROUP_DEPTH`), strips HTML labels in strict O(N) time while
//! dropping `<script>` tags with `Kind::Inert`, and allocates unique shape IDs
//! in amortized O(N) time.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use officina_diagram::model::*;
use officina_diagram::routing::set_manual_waypoints;
use officina_diagram::units::{Unit, PT_PER_IN};
use quick_xml::events::{BytesStart, Event};
use quick_xml::NsReader;

use super::*;
use crate::report::{Kind, Report};
use crate::xml;

/// Maximum attributes accepted on a single `<object>`/`<UserObject>` wrapper
/// (`MAX_PROPS_PER_SHAPE` custom properties plus reserved wrapper attributes).
const MAX_WRAPPER_ATTRS: usize = MAX_PROPS_PER_SHAPE + 16;

/// Maximum attributes accepted on any non-wrapper XML element.
const MAX_ELEMENT_ATTRS: usize = 256;

/// Maximum total text bytes accumulated inside one parsed XML document.
const MAX_XML_TEXT_BYTES: usize = MAX_DRAWIO_INPUT_BYTES;

/// Maximum total decompressed `<mxGraphModel>` bytes across all pages in one file (128 MiB).
const MAX_DRAWIO_TOTAL_MODEL_BYTES: usize = 128 << 20;

/// Default draw.io page width in CSS pixels (`850 px` ≈ US Letter width).
const DEFAULT_PAGE_W_PX: f64 = 850.0;

/// Default draw.io page height in CSS pixels (`1100 px` ≈ US Letter height).
const DEFAULT_PAGE_H_PX: f64 = 1100.0;

/// Default draw.io grid size in CSS pixels.
const DEFAULT_GRID_PX: f64 = 10.0;

#[derive(Debug)]
pub enum DrawioError {
    Xml(String),
    Bad(String),
    Limit(String),
}

impl fmt::Display for DrawioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DrawioError::Xml(e) => write!(f, "damaged draw.io XML: {e}"),
            DrawioError::Bad(e) => write!(f, "not a draw.io diagram this can read: {e}"),
            DrawioError::Limit(e) => write!(f, "draw.io limit exceeded: {e}"),
        }
    }
}

impl std::error::Error for DrawioError {}

/// Import statistics and structured fidelity report returned alongside a read diagram.
#[derive(Debug, Default)]
pub struct Loaded {
    pub report: Report,
    pub pages: u64,
    pub shapes: u64,
    pub layers: u64,
    pub connects: u64,
}

// ── Bounded namespace-aware XML tree (`quick_xml::NsReader`) ─────────────────

#[derive(Debug, Clone)]
struct NsAttr {
    local: String,
    val: String,
}

#[derive(Debug, Clone, Default)]
struct NsEl {
    local: String,
    attrs: Vec<NsAttr>,
    kids: Vec<NsNode>,
}

#[derive(Debug, Clone)]
enum NsNode {
    El(NsEl),
    Text(String),
}

impl NsEl {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| a.local == name)
            .map(|a| a.val.as_str())
    }

    fn els(&self) -> impl Iterator<Item = &NsEl> {
        self.kids.iter().filter_map(|n| match n {
            NsNode::El(e) => Some(e),
            NsNode::Text(_) => None,
        })
    }

    fn child(&self, name: &str) -> Option<&NsEl> {
        self.els().find(|e| e.local == name)
    }

    fn children<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a NsEl> + 'a {
        self.els().filter(move |e| e.local == name)
    }

    fn direct_text(&self, cap: usize) -> Result<String, DrawioError> {
        let mut s = String::new();
        for k in &self.kids {
            if let NsNode::Text(t) = k {
                if s.len().saturating_add(t.len()) > cap {
                    return Err(DrawioError::Limit("diagram text payload exceeds limit".into()));
                }
                s.push_str(t);
            }
        }
        Ok(s)
    }
}

fn parse_ns_start(e: &BytesStart<'_>, part: &str) -> Result<NsEl, DrawioError> {
    let local = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
    let is_wrapper = local == "object" || local == "UserObject";
    let max_attrs = if is_wrapper { MAX_WRAPPER_ATTRS } else { MAX_ELEMENT_ATTRS };
    let mut attrs = Vec::new();
    for a in e.attributes() {
        let a = a.map_err(|err| DrawioError::Xml(format!("{part}: {err}")))?;
        if attrs.len() >= max_attrs {
            return Err(DrawioError::Limit(format!(
                "{part}: too many attributes on <{local}>"
            )));
        }
        let a_local = String::from_utf8_lossy(a.key.local_name().as_ref()).into_owned();
        let val = a
            .unescape_value()
            .map_err(|err| DrawioError::Xml(format!("{part}: {err}")))?
            .into_owned();
        attrs.push(NsAttr { local: a_local, val });
    }
    Ok(NsEl { local, attrs, kids: Vec::new() })
}

fn parse_xml_doc(data: &[u8], part: &str) -> Result<NsEl, DrawioError> {
    let mut r = NsReader::from_reader(data);
    r.config_mut().trim_text(false);
    let mut stack: Vec<NsEl> = vec![NsEl { local: "#document".into(), ..Default::default() }];
    let mut count = 0usize;
    let mut text_bytes = 0usize;
    let mut buf = Vec::new();

    loop {
        let (_ns, ev) = r
            .read_resolved_event_into(&mut buf)
            .map_err(|e| DrawioError::Xml(format!("{part}: {e}")))?;
        match ev {
            Event::DocType(_) => {
                return Err(DrawioError::Xml(format!("{part}: DOCTYPE is not permitted")));
            }
            Event::Start(e) => {
                count += 1;
                if count > xml::MAX_ELEMENTS || stack.len() > xml::MAX_DEPTH {
                    return Err(DrawioError::Limit(format!(
                        "{part}: XML exceeds element/depth limit"
                    )));
                }
                stack.push(parse_ns_start(&e, part)?);
            }
            Event::Empty(e) => {
                count += 1;
                if count > xml::MAX_ELEMENTS {
                    return Err(DrawioError::Limit(format!("{part}: XML exceeds element limit")));
                }
                let el = parse_ns_start(&e, part)?;
                let parent = stack
                    .last_mut()
                    .ok_or_else(|| DrawioError::Xml(format!("{part}: malformed XML stack")))?;
                parent.kids.push(NsNode::El(el));
            }
            Event::End(_) => {
                if stack.len() < 2 {
                    return Err(DrawioError::Xml(format!("{part}: unbalanced end tag")));
                }
                let el = stack
                    .pop()
                    .ok_or_else(|| DrawioError::Xml(format!("{part}: unbalanced end tag")))?;
                let parent = stack
                    .last_mut()
                    .ok_or_else(|| DrawioError::Xml(format!("{part}: malformed XML stack")))?;
                parent.kids.push(NsNode::El(el));
            }
            Event::Text(t) => {
                let s = t
                    .unescape()
                    .map_err(|e| DrawioError::Xml(format!("{part}: {e}")))?;
                text_bytes = text_bytes.saturating_add(s.len());
                if text_bytes > MAX_XML_TEXT_BYTES {
                    return Err(DrawioError::Limit(format!("{part}: XML text exceeds limit")));
                }
                if stack.len() > 1 {
                    if let Some(parent) = stack.last_mut() {
                        parent.kids.push(NsNode::Text(s.into_owned()));
                    }
                }
            }
            Event::CData(t) => {
                let s = String::from_utf8_lossy(&t.into_inner()).into_owned();
                text_bytes = text_bytes.saturating_add(s.len());
                if text_bytes > MAX_XML_TEXT_BYTES {
                    return Err(DrawioError::Limit(format!("{part}: XML CDATA exceeds limit")));
                }
                if stack.len() > 1 {
                    if let Some(parent) = stack.last_mut() {
                        parent.kids.push(NsNode::Text(s));
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }

    if stack.len() != 1 {
        return Err(DrawioError::Xml(format!("{part}: unclosed XML element")));
    }
    let doc = stack
        .pop()
        .ok_or_else(|| DrawioError::Xml(format!("{part}: empty XML document")))?;
    doc.kids
        .into_iter()
        .find_map(|n| match n {
            NsNode::El(e) => Some(e),
            NsNode::Text(_) => None,
        })
        .ok_or_else(|| DrawioError::Xml(format!("{part}: no root element")))
}

// ── Compressed `<diagram>` decoding (base64 -> raw inflate -> percent-decode) ─

fn decode_b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
    }
}

fn decode_base64_bounded(input: &str, max_out: usize) -> Result<Vec<u8>, DrawioError> {
    let mut out = Vec::with_capacity((input.len() / 4 * 3).min(max_out).min(64 * 1024));
    let mut quad = [0u8; 4];
    let mut qlen = 0usize;
    let mut seen_pad = false;

    for &b in input.as_bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            seen_pad = true;
            continue;
        }
        if seen_pad {
            return Err(DrawioError::Bad("trailing base64 data after padding".into()));
        }
        let v = decode_b64_val(b)
            .ok_or_else(|| DrawioError::Bad("invalid base64 byte in compressed <diagram>".into()))?;
        quad[qlen] = v;
        qlen += 1;
        if qlen == 4 {
            if out.len().saturating_add(3) > max_out {
                return Err(DrawioError::Limit(
                    "base64 <diagram> payload exceeds MAX_DRAWIO_MODEL_BYTES".into(),
                ));
            }
            out.push((quad[0] << 2) | (quad[1] >> 4));
            out.push((quad[1] << 4) | (quad[2] >> 2));
            out.push((quad[2] << 6) | quad[3]);
            qlen = 0;
        }
    }

    match qlen {
        0 => {}
        2 => {
            if out.len().saturating_add(1) > max_out {
                return Err(DrawioError::Limit(
                    "base64 <diagram> payload exceeds MAX_DRAWIO_MODEL_BYTES".into(),
                ));
            }
            out.push((quad[0] << 2) | (quad[1] >> 4));
        }
        3 => {
            if out.len().saturating_add(2) > max_out {
                return Err(DrawioError::Limit(
                    "base64 <diagram> payload exceeds MAX_DRAWIO_MODEL_BYTES".into(),
                ));
            }
            out.push((quad[0] << 2) | (quad[1] >> 4));
            out.push((quad[1] << 4) | (quad[2] >> 2));
        }
        _ => {
            return Err(DrawioError::Bad(
                "truncated base64 quantum in compressed <diagram>".into(),
            ));
        }
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_utf8_bounded(input: &[u8], max_out: usize) -> Result<String, DrawioError> {
    // Some producers omit `encodeURIComponent` and deflate raw XML directly.
    let first_non_ws = input.iter().copied().find(|b| !b.is_ascii_whitespace());
    if first_non_ws == Some(b'<') {
        if input.len() > max_out {
            return Err(DrawioError::Limit(
                "decompressed <diagram> exceeds MAX_DRAWIO_MODEL_BYTES".into(),
            ));
        }
        return std::str::from_utf8(input)
            .map(|s| s.to_string())
            .map_err(|_| DrawioError::Bad("decompressed <diagram> XML is not valid UTF-8".into()));
    }

    let mut out = Vec::with_capacity(input.len().min(max_out).min(64 * 1024));
    let mut i = 0usize;
    while i < input.len() {
        let b = input[i];
        if b == b'%' && i + 2 < input.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(input[i + 1]), hex_nibble(input[i + 2])) {
                if out.len() >= max_out {
                    return Err(DrawioError::Limit(
                        "percent-decoded <diagram> exceeds MAX_DRAWIO_MODEL_BYTES".into(),
                    ));
                }
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        if out.len() >= max_out {
            return Err(DrawioError::Limit(
                "percent-decoded <diagram> exceeds MAX_DRAWIO_MODEL_BYTES".into(),
            ));
        }
        out.push(b);
        i += 1;
    }

    String::from_utf8(out)
        .map_err(|_| DrawioError::Bad("percent-decoded <diagram> payload is not valid UTF-8".into()))
}

fn decode_compressed_diagram(payload: &str, remaining_budget: &mut usize) -> Result<NsEl, DrawioError> {
    let compressed = decode_base64_bounded(payload, MAX_DRAWIO_MODEL_BYTES)?;
    if compressed.is_empty() {
        return Err(DrawioError::Bad("empty compressed <diagram> payload".into()));
    }
    let ratio_cap = compressed.len().max(1).saturating_mul(MAX_INFLATE_RATIO);
    let max_out = MAX_DRAWIO_MODEL_BYTES.min(ratio_cap).min(*remaining_budget);
    if max_out == 0 {
        return Err(DrawioError::Limit(
            "cumulative decompressed draw.io pages exceed total budget".into(),
        ));
    }
    let inflated = miniz_oxide::inflate::decompress_to_vec_with_limit(&compressed, max_out)
        .map_err(|e| match e.status {
            miniz_oxide::inflate::TINFLStatus::HasMoreOutput => DrawioError::Limit(
                "compressed <diagram> exceeds decompression size or 1000x ratio cap".into(),
            ),
            _ => DrawioError::Bad("invalid raw-deflate stream in compressed <diagram>".into()),
        })?;
    *remaining_budget = remaining_budget.saturating_sub(inflated.len());
    let xml_str = percent_decode_utf8_bounded(&inflated, MAX_DRAWIO_MODEL_BYTES)?;
    parse_xml_doc(xml_str.as_bytes(), "compressed <diagram>")
}

// ── String, HTML, color, and style helpers ───────────────────────────────────

fn truncate_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn parse_finite_f64(raw: &str, field: &str) -> Result<f64, DrawioError> {
    let t = raw.trim();
    if t.is_empty() {
        return Err(DrawioError::Bad(format!("empty numeric value for {field}")));
    }
    let v = t
        .parse::<f64>()
        .map_err(|_| DrawioError::Bad(format!("invalid number '{t}' for {field}")))?;
    if !v.is_finite() {
        return Err(DrawioError::Bad(format!("non-finite number '{t}' for {field}")));
    }
    Ok(v)
}

fn parse_coord_px(raw: &str, field: &str) -> Result<f64, DrawioError> {
    let v = parse_finite_f64(raw, field)?;
    if v.abs() > MAX_COORD_PX {
        return Err(DrawioError::Bad(format!(
            "coordinate/dimension {v} exceeds ceiling for {field}"
        )));
    }
    Ok(v)
}

fn parse_opt_coord_px(el: &NsEl, attr: &str) -> Result<Option<f64>, DrawioError> {
    match el.attr(attr) {
        Some(v) if !v.trim().is_empty() => parse_coord_px(v, attr).map(Some),
        _ => Ok(None),
    }
}

fn decode_html_entity(ent: &str) -> Option<char> {
    match ent {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        "mdash" => Some('\u{2014}'),
        "ndash" => Some('\u{2013}'),
        "hellip" => Some('\u{2026}'),
        "copy" => Some('\u{00A9}'),
        "rarr" => Some('\u{2192}'),
        "larr" => Some('\u{2190}'),
        _ => {
            if let Some(rest) = ent.strip_prefix('#') {
                let code = if let Some(hex) = rest.strip_prefix('x').or_else(|| rest.strip_prefix('X')) {
                    u32::from_str_radix(hex, 16).ok()?
                } else {
                    rest.parse::<u32>().ok()?
                };
                if code == 0 {
                    return None;
                }
                char::from_u32(code)
            } else {
                None
            }
        }
    }
}

/// Strips HTML markup from a draw.io label in strict O(N) time:
/// - `<script>...</script>` blocks (including unclosed `<script>`) are dropped and
///   recorded as `Kind::Inert`.
/// - `<style>...</style>` blocks are dropped.
/// - `<br>`, `<div>`, `</div>`, `<p>`, `</p>`, `<li>`, `</tr>` emit `\n` (normalized).
/// - Standard & numeric HTML entities are decoded with a 16-byte lookahead bound.
/// - Output is capped at `MAX_TEXT_PER_SHAPE`.
fn strip_html_label(raw: &str, is_html: bool, report: &mut Report) -> String {
    if raw.is_empty() {
        return String::new();
    }
    // Even if `html=1` is not set in style, detect `<script` defensively and strip HTML tags
    // when `is_html` is true or the label clearly contains HTML block/script markup.
    let lower_has_script = contains_ascii_ci(raw.as_bytes(), b"<script");
    let treat_as_html = is_html || lower_has_script || contains_html_tag(raw);
    if !treat_as_html {
        if raw.len() > MAX_TEXT_PER_SHAPE {
            report.note(Kind::Dropped, "oversized draw.io shape label truncated");
            return truncate_bytes(raw, MAX_TEXT_PER_SHAPE);
        }
        return raw.to_string();
    }

    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len.min(MAX_TEXT_PER_SHAPE).min(4096));
    let mut i = 0usize;
    let mut truncated = false;

    while i < len {
        if out.len() >= MAX_TEXT_PER_SHAPE {
            truncated = true;
            break;
        }
        if bytes[i] == b'<' {
            // Bounded scan for closing `>` (up to 4096 bytes) so unclosed `<` stays O(1) amortized.
            let scan_end = (i + 4096).min(len);
            let mut close = None;
            let mut j = i + 1;
            while j < scan_end {
                if bytes[j] == b'>' {
                    close = Some(j);
                    break;
                }
                if bytes[j] == b'<' {
                    break;
                }
                j += 1;
            }
            if let Some(gt) = close {
                let tag_body = &raw[i + 1..gt];
                let trimmed = tag_body.trim();
                let is_closing = trimmed.starts_with('/');
                let name_start = if is_closing { 1 } else { 0 };
                let tag_name: String = trimmed[name_start..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == ':')
                    .map(|c| c.to_ascii_lowercase())
                    .collect();

                if !is_closing && tag_name == "script" {
                    report.note(Kind::Inert, "script element removed from draw.io HTML label");
                    // Advance past `</script>` (case-insensitive) or to end of string if unclosed.
                    let rest = &bytes[gt + 1..];
                    if let Some(rel_end) = find_ascii_ci(rest, b"</script") {
                        let after_open = gt + 1 + rel_end + 8;
                        if let Some(rel_gt) = bytes[after_open..].iter().position(|&b| b == b'>') {
                            i = after_open + rel_gt + 1;
                        } else {
                            i = len;
                        }
                    } else {
                        i = len;
                    }
                    continue;
                }
                if !is_closing && tag_name == "style" {
                    let rest = &bytes[gt + 1..];
                    if let Some(rel_end) = find_ascii_ci(rest, b"</style") {
                        let after_open = gt + 1 + rel_end + 7;
                        if let Some(rel_gt) = bytes[after_open..].iter().position(|&b| b == b'>') {
                            i = after_open + rel_gt + 1;
                        } else {
                            i = len;
                        }
                    } else {
                        i = len;
                    }
                    continue;
                }
                if tag_name == "br"
                    || (is_closing && matches!(tag_name.as_str(), "div" | "p" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"))
                    || (!is_closing && matches!(tag_name.as_str(), "div" | "p" | "li" | "tr") && !out.is_empty() && !out.ends_with('\n'))
                {
                    if out.len() < MAX_TEXT_PER_SHAPE {
                        out.push('\n');
                    }
                }
                i = gt + 1;
                continue;
            } else if i + 7 <= len && bytes[i..i + 7].eq_ignore_ascii_case(b"<script") {
                // Unclosed `<script` without `>`: drop remainder as inert!
                report.note(Kind::Inert, "script element removed from draw.io HTML label");
                break;
            }
            // Literal `<` with no valid closing `>` nearby.
            out.push('<');
            i += 1;
            continue;
        }

        if bytes[i] == b'&' {
            // Bounded 16-byte entity scan guarantees strict O(N) on `&` storms.
            let ent_limit = (i + 16).min(len);
            let mut semi = None;
            let mut k = i + 1;
            while k < ent_limit {
                if bytes[k] == b';' {
                    semi = Some(k);
                    break;
                }
                if bytes[k] == b'&' || bytes[k] == b'<' || bytes[k].is_ascii_whitespace() {
                    break;
                }
                k += 1;
            }
            if let Some(end_semi) = semi {
                let ent = &raw[i + 1..end_semi];
                if let Some(ch) = decode_html_entity(ent) {
                    if out.len() + ch.len_utf8() <= MAX_TEXT_PER_SHAPE {
                        out.push(ch);
                        i = end_semi + 1;
                        continue;
                    } else {
                        truncated = true;
                        break;
                    }
                }
            }
            out.push('&');
            i += 1;
            continue;
        }

        // Copy next valid UTF-8 char.
        if let Some(ch) = raw[i..].chars().next() {
            if out.len() + ch.len_utf8() > MAX_TEXT_PER_SHAPE {
                truncated = true;
                break;
            }
            if ch != '\r' {
                out.push(ch);
            }
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    if truncated {
        report.note(Kind::Dropped, "oversized draw.io shape label truncated");
    }
    // Trim a single trailing newline produced by closing `</div>`/`</p>` at end of label.
    while out.ends_with('\n') && !raw.trim_end().ends_with("<br>") && !raw.trim_end().ends_with("<br/>") {
        out.pop();
    }
    out
}

fn contains_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    find_ascii_ci(haystack, needle_lower).is_some()
}

fn find_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> Option<usize> {
    if needle_lower.is_empty() || haystack.len() < needle_lower.len() {
        return None;
    }
    haystack
        .windows(needle_lower.len())
        .position(|w| w.iter().zip(needle_lower).all(|(a, b)| a.to_ascii_lowercase() == *b))
}

fn contains_html_tag(s: &str) -> bool {
    let b = s.as_bytes();
    for tag in [b"<br" as &[u8], b"<div", b"</div", b"<p>", b"<p ", b"</p>", b"<b>", b"<i>", b"<span", b"<font", b"<style"] {
        if contains_ascii_ci(b, tag) {
            return true;
        }
    }
    false
}

/// Parses a CSS/draw.io color string (`#RGB`, `#RRGGBB`, `#RRGGBBAA`, `rgb(...)`, or named color).
/// Returns `Ok(None)` for `"none"` / `"transparent"`, `Ok(Some(Color))` for valid colors, `Err(())` for unknown.
fn parse_drawio_color(raw: &str) -> Result<Option<Color>, ()> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(());
    }
    let lower = s.to_ascii_lowercase();
    if lower == "none" || lower == "transparent" {
        return Ok(None);
    }
    if lower == "default" {
        return Err(());
    }
    if let Some(hex) = lower.strip_prefix('#') {
        if !hex.is_ascii() {
            return Err(());
        }
        match hex.len() {
            3 => {
                let r = u8::from_str_radix(&hex[0..1], 16).map_err(|_| ())? * 17;
                let g = u8::from_str_radix(&hex[1..2], 16).map_err(|_| ())? * 17;
                let b = u8::from_str_radix(&hex[2..3], 16).map_err(|_| ())? * 17;
                return Ok(Some(Color::rgb(r, g, b)));
            }
            6 => {
                let r = u8::from_str_radix(&hex[0..2], 16).map_err(|_| ())?;
                let g = u8::from_str_radix(&hex[2..4], 16).map_err(|_| ())?;
                let b = u8::from_str_radix(&hex[4..6], 16).map_err(|_| ())?;
                return Ok(Some(Color::rgb(r, g, b)));
            }
            8 => {
                let r = u8::from_str_radix(&hex[0..2], 16).map_err(|_| ())?;
                let g = u8::from_str_radix(&hex[2..4], 16).map_err(|_| ())?;
                let b = u8::from_str_radix(&hex[4..6], 16).map_err(|_| ())?;
                let a = u8::from_str_radix(&hex[6..8], 16).map_err(|_| ())?;
                return Ok(Some(Color::Rgba(rgba(r, g, b, a))));
            }
            _ => return Err(()),
        }
    }
    if let Some(inner) = lower.strip_prefix("rgb(").and_then(|x| x.strip_suffix(')')) {
        let mut parts = inner.split(',');
        let r = parts.next().and_then(|p| p.trim().parse::<u8>().ok()).ok_or(())?;
        let g = parts.next().and_then(|p| p.trim().parse::<u8>().ok()).ok_or(())?;
        let b = parts.next().and_then(|p| p.trim().parse::<u8>().ok()).ok_or(())?;
        return Ok(Some(Color::rgb(r, g, b)));
    }
    let named = match lower.as_str() {
        "black" => (0x00, 0x00, 0x00),
        "white" => (0xFF, 0xFF, 0xFF),
        "red" => (0xFF, 0x00, 0x00),
        "green" => (0x00, 0x80, 0x00),
        "blue" => (0x00, 0x00, 0xFF),
        "yellow" => (0xFF, 0xFF, 0x00),
        "cyan" | "aqua" => (0x00, 0xFF, 0xFF),
        "magenta" | "fuchsia" => (0xFF, 0x00, 0xFF),
        "gray" | "grey" => (0x80, 0x80, 0x80),
        "lightgray" | "lightgrey" => (0xD3, 0xD3, 0xD3),
        "darkgray" | "darkgrey" => (0xA9, 0xA9, 0xA9),
        "silver" => (0xC0, 0xC0, 0xC0),
        "orange" => (0xFF, 0xA5, 0x00),
        "purple" => (0x80, 0x00, 0x80),
        "navy" => (0x00, 0x00, 0x80),
        "teal" => (0x00, 0x80, 0x80),
        "maroon" => (0x80, 0x00, 0x00),
        "olive" => (0x80, 0x80, 0x00),
        "lime" => (0x00, 0xFF, 0x00),
        "pink" => (0xFF, 0xC0, 0xCB),
        "brown" => (0xA5, 0x2A, 0x2A),
        _ => return Err(()),
    };
    Ok(Some(Color::rgb(named.0, named.1, named.2)))
}

#[derive(Debug, Default)]
struct ParsedStyle {
    base_tokens: Vec<String>,
    kv: HashMap<String, String>,
}

impl ParsedStyle {
    fn parse(raw: &str, report: &mut Report) -> Self {
        let mut out = ParsedStyle::default();
        if raw.is_empty() {
            return out;
        }
        let slice = if raw.len() > MAX_STYLE_BYTES {
            report.note(Kind::Dropped, "oversized draw.io style string truncated");
            let mut end = MAX_STYLE_BYTES;
            while end > 0 && !raw.is_char_boundary(end) {
                end -= 1;
            }
            &raw[..end]
        } else {
            raw
        };

        let mut count = 0usize;
        for part in slice.split(';') {
            let t = part.trim();
            if t.is_empty() {
                continue;
            }
            count += 1;
            if count > MAX_STYLE_ENTRIES {
                report.note(Kind::Dropped, "excess draw.io style entries truncated");
                break;
            }
            if let Some((k, v)) = t.split_once('=') {
                let key = k.trim().to_string();
                let val = v.trim().to_string();
                if !key.is_empty() {
                    out.kv.insert(key, val);
                }
            } else {
                out.base_tokens.push(t.to_string());
            }
        }
        out
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.kv.get(key).map(|s| s.as_str())
    }

    fn has_token(&self, tok: &str) -> bool {
        self.base_tokens.iter().any(|t| t.eq_ignore_ascii_case(tok))
    }

    fn flag(&self, key: &str) -> Option<bool> {
        self.get(key).map(|v| matches!(v, "1" | "true" | "True" | "TRUE"))
    }

    fn f64_opt(&self, key: &str) -> Option<f64> {
        self.get(key)
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite())
    }

    fn shape_kind(&self) -> Option<&str> {
        if let Some(sh) = self.get("shape") {
            if !sh.is_empty() {
                return Some(sh);
            }
        }
        for tok in &self.base_tokens {
            let l = tok.to_ascii_lowercase();
            if matches!(
                l.as_str(),
                "ellipse"
                    | "rhombus"
                    | "cylinder"
                    | "cylinder3"
                    | "hexagon"
                    | "triangle"
                    | "cloud"
                    | "actor"
                    | "umlactor"
                    | "parallelogram"
                    | "trapezoid"
                    | "swimlane"
                    | "text"
                    | "group"
                    | "edgelabel"
            ) {
                return Some(tok.as_str());
            }
        }
        None
    }

    fn is_swimlane(&self) -> bool {
        self.has_token("swimlane")
            || self
                .get("shape")
                .is_some_and(|s| s.eq_ignore_ascii_case("swimlane"))
    }

    fn is_container(&self) -> bool {
        self.is_swimlane() || self.flag("container") == Some(true)
    }

    fn is_edge_label(&self) -> bool {
        self.has_token("edgeLabel")
    }
}

fn is_safe_hyperlink(uri: &str) -> bool {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    // Strip ASCII whitespace/controls when checking scheme to defeat obfuscation.
    let compact: String = lower.chars().filter(|c| !c.is_ascii_control() && !c.is_ascii_whitespace()).collect();
    !(compact.starts_with("javascript:")
        || compact.starts_with("vbscript:")
        || compact.starts_with("data:"))
}

// ── Raw cell extraction before hierarchy & coordinate resolution ─────────────

#[derive(Debug, Clone, Default)]
struct RawGeom {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    relative: bool,
    source_point: Option<(f64, f64)>,
    target_point: Option<(f64, f64)>,
    offset: Option<(f64, f64)>,
    waypoints: Vec<(f64, f64)>,
}

#[derive(Debug, Clone)]
struct RawCell {
    raw_id: String,
    parent: Option<String>,
    value: String,
    style_raw: String,
    vertex: bool,
    edge: bool,
    connectable: Option<bool>,
    visible: Option<bool>,
    source: Option<String>,
    target: Option<String>,
    geom: Option<RawGeom>,
    link: Option<String>,
    props: Vec<(String, String)>,
}

fn parse_mx_geometry(el: &NsEl, report: &mut Report) -> Result<RawGeom, DrawioError> {
    let x = parse_opt_coord_px(el, "x")?.unwrap_or(0.0);
    let y = parse_opt_coord_px(el, "y")?.unwrap_or(0.0);
    let width = parse_opt_coord_px(el, "width")?.unwrap_or(0.0);
    let height = parse_opt_coord_px(el, "height")?.unwrap_or(0.0);
    if width < 0.0 || height < 0.0 {
        return Err(DrawioError::Bad("negative width or height in <mxGeometry>".into()));
    }
    let relative = el.attr("relative").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let mut source_point = None;
    let mut target_point = None;
    let mut offset = None;
    let mut waypoints = Vec::new();

    for kid in el.els() {
        match kid.local.as_str() {
            "mxPoint" => {
                let px = parse_opt_coord_px(kid, "x")?.unwrap_or(0.0);
                let py = parse_opt_coord_px(kid, "y")?.unwrap_or(0.0);
                match kid.attr("as") {
                    Some("sourcePoint") => source_point = Some((px, py)),
                    Some("targetPoint") => target_point = Some((px, py)),
                    Some("offset") => offset = Some((px, py)),
                    _ => {}
                }
            }
            "Array" if kid.attr("as") == Some("points") => {
                for pt in kid.children("mxPoint") {
                    if waypoints.len() >= MAX_WAYPOINTS {
                        report.note(Kind::Dropped, "excess connector waypoints truncated");
                        break;
                    }
                    let px = parse_opt_coord_px(pt, "x")?.unwrap_or(0.0);
                    let py = parse_opt_coord_px(pt, "y")?.unwrap_or(0.0);
                    waypoints.push((px, py));
                }
            }
            _ => {}
        }
    }

    Ok(RawGeom { x, y, width, height, relative, source_point, target_point, offset, waypoints })
}

fn extract_raw_cell(el: &NsEl, report: &mut Report) -> Result<Option<RawCell>, DrawioError> {
    let (cell_el, raw_id, value, link, props) = match el.local.as_str() {
        "mxCell" => {
            let raw_id = el.attr("id").unwrap_or("").to_string();
            let value = el.attr("value").unwrap_or("").to_string();
            (el, raw_id, value, None, Vec::new())
        }
        "object" | "UserObject" => {
            let Some(inner) = el.child("mxCell") else {
                report.note(Kind::Dropped, "draw.io <UserObject>/<object> without <mxCell>");
                return Ok(None);
            };
            let raw_id = el
                .attr("id")
                .or_else(|| inner.attr("id"))
                .unwrap_or("")
                .to_string();
            let value = el
                .attr("label")
                .or_else(|| inner.attr("value"))
                .unwrap_or("")
                .to_string();
            let mut link = None;
            let mut props = Vec::new();
            for a in &el.attrs {
                match a.local.as_str() {
                    "id" | "label" | "placeholders" => {}
                    "link" => {
                        if !a.val.trim().is_empty() {
                            link = Some(a.val.clone());
                        }
                    }
                    _ => {
                        if props.len() >= MAX_PROPS_PER_SHAPE {
                            return Err(DrawioError::Limit(
                                "shape properties exceed MAX_PROPS_PER_SHAPE".into(),
                            ));
                        }
                        if a.val.len() > MAX_FORMULA_BYTES {
                            report.note(
                                Kind::Dropped,
                                "oversized draw.io property value truncated to MAX_FORMULA_BYTES",
                            );
                        }
                        props.push((
                            truncate_bytes(&a.local, MAX_NAME_BYTES),
                            truncate_bytes(&a.val, MAX_FORMULA_BYTES),
                        ));
                    }
                }
            }
            (inner, raw_id, value, link, props)
        }
        _ => return Ok(None),
    };

    let parent = cell_el.attr("parent").map(|s| s.to_string());
    let style_raw = cell_el.attr("style").unwrap_or("").to_string();
    let vertex = cell_el.attr("vertex") == Some("1");
    let edge = cell_el.attr("edge") == Some("1");
    let connectable = cell_el.attr("connectable").map(|v| v != "0");
    let visible = cell_el.attr("visible").map(|v| v != "0");
    let source = cell_el.attr("source").filter(|s| !s.is_empty()).map(|s| s.to_string());
    let target = cell_el.attr("target").filter(|s| !s.is_empty()).map(|s| s.to_string());
    let geom = match cell_el.child("mxGeometry") {
        Some(g) => Some(parse_mx_geometry(g, report)?),
        None => None,
    };

    Ok(Some(RawCell {
        raw_id,
        parent,
        value,
        style_raw,
        vertex,
        edge,
        connectable,
        visible,
        source,
        target,
        geom,
        link,
        props,
    }))
}

// ── Shape geometry & styling builders ────────────────────────────────────────

fn build_actor_geoms(w_in: f64, h_in: f64) -> Vec<GeomSection> {
    // Clean stick-figure UML actor: local-inch head ellipse + relative torso/arms/legs.
    vec![
        GeomSection {
            ix: 0,
            rows: vec![GeomRow::Ellipse {
                x: w_in * 0.5,
                y: h_in * 0.85,
                a: w_in * 0.68,
                b: h_in * 0.85,
                c: w_in * 0.5,
                d: h_in * 0.99,
            }],
            ..Default::default()
        },
        GeomSection {
            ix: 1,
            no_fill: true,
            rows: vec![
                // Torso
                GeomRow::RelMoveTo { x: 0.5, y: 0.71 },
                GeomRow::RelLineTo { x: 0.5, y: 0.34 },
                // Arms
                GeomRow::RelMoveTo { x: 0.12, y: 0.58 },
                GeomRow::RelLineTo { x: 0.88, y: 0.58 },
                // Left leg
                GeomRow::RelMoveTo { x: 0.5, y: 0.34 },
                GeomRow::RelLineTo { x: 0.16, y: 0.02 },
                // Right leg
                GeomRow::RelMoveTo { x: 0.5, y: 0.34 },
                GeomRow::RelLineTo { x: 0.84, y: 0.02 },
            ],
            ..Default::default()
        },
    ]
}

fn build_vertex_geoms(
    style: &ParsedStyle,
    w_in: f64,
    h_in: f64,
    stroke: &mut Stroke,
    cells: &mut BTreeMap<String, Cell>,
    report: &mut Report,
) -> Vec<GeomSection> {
    let rounded = style.flag("rounded") == Some(true);
    if let Some(kind) = style.shape_kind() {
        let lower = kind.to_ascii_lowercase();
        match lower.as_str() {
            "ellipse" => return vec![GeomSection::unit_ellipse(w_in, h_in)],
            "rhombus" => {
                return vec![GeomSection {
                    ix: 0,
                    rows: vec![GeomRow::Preset { name: "diamond".into(), adj: Vec::new() }],
                    ..Default::default()
                }];
            }
            "cylinder" | "cylinder3" | "datastore" => {
                return vec![GeomSection {
                    ix: 0,
                    rows: vec![GeomRow::Preset { name: "can".into(), adj: Vec::new() }],
                    ..Default::default()
                }];
            }
            "hexagon" => {
                return vec![GeomSection {
                    ix: 0,
                    rows: vec![GeomRow::Preset { name: "hexagon".into(), adj: Vec::new() }],
                    ..Default::default()
                }];
            }
            "triangle" => {
                return vec![GeomSection {
                    ix: 0,
                    rows: vec![GeomRow::Preset { name: "triangle".into(), adj: Vec::new() }],
                    ..Default::default()
                }];
            }
            "cloud" => {
                return vec![GeomSection {
                    ix: 0,
                    rows: vec![GeomRow::Preset { name: "cloud".into(), adj: Vec::new() }],
                    ..Default::default()
                }];
            }
            "actor" | "umlactor" => {
                cells.insert(CELL_DRAWIO_SHAPE.into(), Cell::str("actor"));
                return build_actor_geoms(w_in, h_in);
            }
            "parallelogram" => {
                return vec![GeomSection {
                    ix: 0,
                    rows: vec![GeomRow::Preset { name: "parallelogram".into(), adj: Vec::new() }],
                    ..Default::default()
                }];
            }
            "trapezoid" => {
                return vec![GeomSection {
                    ix: 0,
                    rows: vec![GeomRow::Preset { name: "trapezoid".into(), adj: Vec::new() }],
                    ..Default::default()
                }];
            }
            "swimlane" | "text" | "group" | "edgelabel" | "rectangle" | "rect" => {}
            other => {
                report.note_at(Kind::Approximate, "unsupported draw.io shape mapped to rectangle", || {
                    truncate_bytes(other, 64)
                });
            }
        }
    }

    if rounded {
        let arc_pct = style
            .f64_opt("arcSize")
            .unwrap_or(15.0)
            .clamp(0.0, 50.0);
        let min_dim = w_in.min(h_in).max(0.01);
        stroke.rounding_in = (min_dim * (arc_pct / 100.0)).max(0.02);
        let adj_val = (arc_pct * 1000.0).round().clamp(0.0, 50_000.0) as i64;
        return vec![GeomSection {
            ix: 0,
            rows: vec![GeomRow::Preset {
                name: "roundRect".into(),
                adj: vec![("adj".into(), adj_val)],
            }],
            ..Default::default()
        }];
    }

    vec![GeomSection::unit_rect()]
}

fn apply_fill_opacity(color: Color, fill_opacity_pct: Option<f64>) -> Color {
    let Some(pct) = fill_opacity_pct else {
        return color;
    };
    let a = ((pct.clamp(0.0, 100.0) / 100.0) * 255.0).round() as u8;
    match color {
        Color::Rgba(v) => Color::Rgba((v & 0xFFFF_FF00) | (a as u32)),
        other => other,
    }
}

fn parse_dash_pattern(style: &ParsedStyle) -> DashPattern {
    let dashed = style.flag("dashed") == Some(true);
    if let Some(pat) = style.get("dashPattern") {
        let vals: Vec<f64> = pat
            .split_whitespace()
            .take(16)
            .filter_map(|t| t.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|px| (px * (PT_PER_IN / PX_PER_IN)).clamp(0.25, 200.0))
            .collect();
        if !vals.is_empty() {
            return DashPattern::Custom(vals, 0.0);
        }
    }
    if dashed {
        DashPattern::Dash
    } else {
        DashPattern::Solid
    }
}

fn build_shape_style(
    style: &ParsedStyle,
    is_edge: bool,
    report: &mut Report,
) -> (ShapeStyle, CharStyle, ParaStyle) {
    let is_text_only = style.has_token("text") || style.has_token("group");
    let fill_opacity = style.f64_opt("fillOpacity");

    // Fill
    let fill = if is_edge {
        Fill::None
    } else {
        let base_color = match style.get("fillColor") {
            Some(v) => match parse_drawio_color(v) {
                Ok(Some(c)) => Some(apply_fill_opacity(c, fill_opacity)),
                Ok(None) => None,
                Err(()) => Some(apply_fill_opacity(Color::rgb(0xFF, 0xFF, 0xFF), fill_opacity)),
            },
            None if is_text_only => None,
            None => Some(apply_fill_opacity(Color::rgb(0xFF, 0xFF, 0xFF), fill_opacity)),
        };

        let grad_color = style.get("gradientColor").and_then(|v| match parse_drawio_color(v) {
            Ok(Some(c)) => Some(apply_fill_opacity(c, fill_opacity)),
            _ => None,
        });

        match (base_color, grad_color) {
            (Some(c0), Some(c1)) => {
                let dir = style
                    .get("gradientDirection")
                    .unwrap_or("south")
                    .to_ascii_lowercase();
                if dir == "radial" {
                    Fill::Radial {
                        stops: vec![
                            GradientStop { pos: 0.0, color: c0 },
                            GradientStop { pos: 1.0, color: c1 },
                        ],
                        cx: 0.5,
                        cy: 0.5,
                        radius: 0.5,
                    }
                } else {
                    let angle_deg = match dir.as_str() {
                        "east" => 0.0,
                        "north" => 90.0,
                        "west" => 180.0,
                        _ => 270.0, // "south" (top -> bottom in Visio Y-up)
                    };
                    Fill::Linear {
                        stops: vec![
                            GradientStop { pos: 0.0, color: c0 },
                            GradientStop { pos: 1.0, color: c1 },
                        ],
                        angle_deg,
                    }
                }
            }
            (Some(c0), None) => Fill::Solid(c0),
            (None, _) => Fill::None,
        }
    };

    // Stroke
    let mut stroke = Stroke::default();
    stroke.color = match style.get("strokeColor") {
        Some(v) => match parse_drawio_color(v) {
            Ok(c) => c,
            Err(()) => Some(Color::rgb(0x00, 0x00, 0x00)),
        },
        None if is_text_only => None,
        None => Some(Color::rgb(0x00, 0x00, 0x00)),
    };
    if let Some(sw_px) = style.f64_opt("strokeWidth") {
        stroke.width_pt = (sw_px.max(0.0) * (PT_PER_IN / PX_PER_IN)).clamp(0.0, 144.0);
    } else {
        stroke.width_pt = 1.0 * (PT_PER_IN / PX_PER_IN); // 1 CSS px = 0.75 pt
    }
    stroke.dash = parse_dash_pattern(style);

    if is_edge {
        let start_fill = style.flag("startFill").unwrap_or(true);
        let end_fill = style.flag("endFill").unwrap_or(true);
        // draw.io defaults: startArrow=none, endArrow=classic
        let start_name = style.get("startArrow").unwrap_or("none");
        let end_name = style.get("endArrow").unwrap_or("classic");
        stroke.begin_arrow = match drawio_arrow_to_visio(start_name, start_fill) {
            Some(a) => a,
            None => {
                report.note_at(Kind::Approximate, "unrecognized draw.io startArrow", || {
                    truncate_bytes(start_name, 48)
                });
                3
            }
        };
        stroke.end_arrow = match drawio_arrow_to_visio(end_name, end_fill) {
            Some(a) => a,
            None => {
                report.note_at(Kind::Approximate, "unrecognized draw.io endArrow", || {
                    truncate_bytes(end_name, 48)
                });
                3
            }
        };
        if let Some(sz) = style.f64_opt("startSize") {
            stroke.begin_arrow_size = drawio_arrow_size_to_visio(sz);
        }
        if let Some(sz) = style.f64_opt("endSize") {
            stroke.end_arrow_size = drawio_arrow_size_to_visio(sz);
        }
    }

    // Opacity & shadow
    let opacity = style
        .f64_opt("opacity")
        .map(|o| (o.clamp(0.0, 100.0) / 100.0) as f32)
        .filter(|&o| o < 0.9999);
    let shadow = (style.flag("shadow") == Some(true)).then_some(Shadow {
        color: Color::Rgba(rgba(0, 0, 0, 0x48)),
        offset_x_in: 0.03,
        offset_y_in: -0.03,
        blur_pt: 3.0,
        opacity: 0.35,
    });

    let v_align = match style.get("verticalAlign").map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("top") => Some(VAlign::Top),
        Some("bottom") => Some(VAlign::Bottom),
        Some("middle") => Some(VAlign::Middle),
        _ => None,
    };

    let text_bkgnd = style.get("labelBackgroundColor").and_then(|v| {
        if v.eq_ignore_ascii_case("default") {
            Some(Color::rgb(0xFF, 0xFF, 0xFF))
        } else {
            parse_drawio_color(v).ok().flatten()
        }
    });

    // Character & paragraph styles
    let mut cs = CharStyle::default();
    if let Some(fam) = style.get("fontFamily") {
        if !fam.is_empty() {
            cs.font = truncate_bytes(fam, MAX_NAME_BYTES);
        }
    }
    if let Some(fs_px) = style.f64_opt("fontSize") {
        cs.size_pt = (fs_px * (PT_PER_IN / PX_PER_IN)).clamp(1.0, 400.0);
    } else {
        cs.size_pt = 12.0 * (PT_PER_IN / PX_PER_IN); // 12 px = 9 pt
    }
    if let Some(fc) = style.get("fontColor") {
        if let Ok(Some(col)) = parse_drawio_color(fc) {
            cs.color = col;
        }
    }
    if let Some(bits) = style.get("fontStyle").and_then(|v| v.parse::<u32>().ok()) {
        cs.bold = (bits & 1) != 0;
        cs.italic = (bits & 2) != 0;
        cs.underline = (bits & 4) != 0;
        cs.strike = (bits & 8) != 0;
    }

    let mut ps = ParaStyle::default();
    ps.align = match style.get("align").map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("left") => HAlign::Left,
        Some("right") => HAlign::Right,
        _ => HAlign::Center,
    };

    let shape_style = ShapeStyle {
        fill: Some(fill),
        stroke: Some(stroke),
        shadow,
        opacity,
        text_bkgnd,
        v_align,
        ..Default::default()
    };

    (shape_style, cs, ps)
}

fn make_shape_text(text: String, cs: CharStyle, ps: ParaStyle) -> ShapeText {
    if text.is_empty() {
        return ShapeText {
            runs: Vec::new(),
            char_styles: vec![cs],
            para_styles: vec![ps],
            tabs: Vec::new(),
            fields: Vec::new(),
            xform: None,
        };
    }
    ShapeText {
        runs: vec![TextRun { text, char_ix: 0, para_ix: 0, field_ix: None }],
        char_styles: vec![cs],
        para_styles: vec![ps],
        tabs: Vec::new(),
        fields: Vec::new(),
        xform: None,
    }
}

// ── Page parsing (`<mxGraphModel>`) ──────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
struct ResolvedRect {
    x_px: f64,
    y_px: f64,
    w_px: f64,
    h_px: f64,
    layer_id: Option<LayerId>,
    depth: usize,
}

fn parse_graph_model(
    model_el: &NsEl,
    page_id: PageId,
    page_name: String,
    doc: &mut Diagram,
    loaded: &mut Loaded,
) -> Result<Page, DrawioError> {
    let mut page = Page::new(page_id, truncate_bytes(&page_name, MAX_NAME_BYTES));

    let page_w_px = match model_el.attr("pageWidth") {
        Some(v) if !v.trim().is_empty() => {
            let w = parse_coord_px(v, "pageWidth")?;
            if w <= 0.0 {
                return Err(DrawioError::Bad("non-positive pageWidth".into()));
            }
            w
        }
        _ => DEFAULT_PAGE_W_PX,
    };
    let page_h_px = match model_el.attr("pageHeight") {
        Some(v) if !v.trim().is_empty() => {
            let h = parse_coord_px(v, "pageHeight")?;
            if h <= 0.0 {
                return Err(DrawioError::Bad("non-positive pageHeight".into()));
            }
            h
        }
        _ => DEFAULT_PAGE_H_PX,
    };
    let grid_px = match model_el.attr("gridSize") {
        Some(v) if !v.trim().is_empty() => {
            let g = parse_coord_px(v, "gridSize")?;
            if g <= 0.0 {
                DEFAULT_GRID_PX
            } else {
                g
            }
        }
        _ => DEFAULT_GRID_PX,
    };

    page.width_in = page_w_px / PX_PER_IN;
    page.height_in = page_h_px / PX_PER_IN;
    page.grid_spacing_in = grid_px / PX_PER_IN;

    if let Some(bg) = model_el.attr("background") {
        let t = bg.trim();
        if !t.is_empty() {
            page.cells
                .insert(CELL_DRAWIO_BG.into(), Cell::str(truncate_bytes(t, 64)));
        }
    }

    let Some(root_el) = model_el.child("root") else {
        return Ok(page);
    };

    // Pass 1: Extract raw cells and identify root (`id="0"`), layers (`parent="0"`),
    // and drawable cells (vertices, edges, edge labels).
    let mut raw_cells: Vec<RawCell> = Vec::new();
    let mut root_id: Option<String> = None;

    for child in root_el.els() {
        if let Some(rc) = extract_raw_cell(child, &mut loaded.report)? {
            if rc.parent.is_none() && !rc.vertex && !rc.edge {
                if root_id.is_none() && !rc.raw_id.is_empty() {
                    root_id = Some(rc.raw_id.clone());
                }
            }
            raw_cells.push(rc);
        }
    }
    let root_id = root_id.unwrap_or_else(|| "0".to_string());

    // Build index of raw_id -> first index in `raw_cells` (for parent/source/target lookup),
    // and collect layers (`parent == root_id` and not explicitly `vertex="1"` / `edge="1"`).
    let mut layer_map: HashMap<String, LayerId> = HashMap::new();
    let mut first_idx_by_raw_id: HashMap<String, usize> = HashMap::new();
    let mut duplicate_ids = 0u64;
    let mut drawable_indices: Vec<usize> = Vec::new();

    for (idx, rc) in raw_cells.iter().enumerate() {
        if rc.raw_id == root_id && rc.parent.is_none() && !rc.vertex && !rc.edge {
            first_idx_by_raw_id.entry(rc.raw_id.clone()).or_insert(idx);
            continue;
        }
        if rc.parent.as_deref() == Some(root_id.as_str()) && !rc.vertex && !rc.edge {
            if page.layers.len() >= MAX_LAYERS {
                return Err(DrawioError::Limit("draw.io layers exceed MAX_LAYERS".into()));
            }
            let lid = page.layers.len() as LayerId;
            let style = ParsedStyle::parse(&rc.style_raw, &mut loaded.report);
            let raw_name = strip_html_label(&rc.value, style.flag("html") == Some(true), &mut loaded.report);
            let name = if raw_name.trim().is_empty() {
                if lid == 0 { "Background".to_string() } else { format!("Layer {}", lid + 1) }
            } else {
                truncate_bytes(raw_name.trim(), MAX_NAME_BYTES)
            };
            let lock = style.flag("locked") == Some(true);
            let visible = rc.visible.unwrap_or(true);
            page.layers.push(Layer {
                id: lid,
                name,
                color: None,
                visible,
                print: visible,
                active: lid == 0,
                lock,
                snap: true,
                glue: true,
            });
            loaded.layers += 1;
            if !rc.raw_id.is_empty() {
                layer_map.entry(rc.raw_id.clone()).or_insert(lid);
                first_idx_by_raw_id.entry(rc.raw_id.clone()).or_insert(idx);
            }
            continue;
        }

        if drawable_indices.len() >= MAX_SHAPES_PER_PAGE {
            return Err(DrawioError::Limit(
                "draw.io cells exceed MAX_SHAPES_PER_PAGE".into(),
            ));
        }
        if !rc.raw_id.is_empty() {
            if first_idx_by_raw_id.contains_key(&rc.raw_id) {
                duplicate_ids += 1;
            } else {
                first_idx_by_raw_id.insert(rc.raw_id.clone(), idx);
            }
        }
        drawable_indices.push(idx);
    }

    if duplicate_ids > 0 {
        loaded.report.note_n(
            Kind::Approximate,
            "duplicate draw.io cell IDs reassigned to unique shape IDs",
            duplicate_ids,
        );
    }

    // Pass 2: Validate parent chains for EVERY drawable cell (cycle + MAX_GROUP_DEPTH guard)
    // and compute resolved absolute pixel rects for all 2D cells via memoized iterative resolution.
    let mut parsed_styles: Vec<Option<ParsedStyle>> = (0..raw_cells.len()).map(|_| None).collect();
    for &idx in &drawable_indices {
        parsed_styles[idx] = Some(ParsedStyle::parse(&raw_cells[idx].style_raw, &mut loaded.report));
    }

    // Identify edge-label child cells (parent is an edge, and either `edgeLabel` style,
    // `connectable="0"`, or `relative="1"` vertex).
    let mut edge_label_children: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut is_edge_label_idx: HashSet<usize> = HashSet::new();
    for &idx in &drawable_indices {
        let rc = &raw_cells[idx];
        if rc.edge {
            continue;
        }
        if let Some(pid) = rc.parent.as_deref() {
            if let Some(&pidx) = first_idx_by_raw_id.get(pid) {
                if raw_cells[pidx].edge {
                    let st_is_el = parsed_styles[idx].as_ref().is_some_and(|s| s.is_edge_label());
                    let rel = rc.geom.as_ref().is_some_and(|g| g.relative);
                    if st_is_el || rc.connectable == Some(false) || rel {
                        edge_label_children.entry(pidx).or_default().push(idx);
                        is_edge_label_idx.insert(idx);
                    }
                }
            }
        }
    }

    // Assign unique ShapeIds in O(1) amortized per shape (`doc.alloc_id()` is strictly monotonic).
    let mut shape_id_by_idx: HashMap<usize, ShapeId> = HashMap::with_capacity(drawable_indices.len());
    let mut shape_id_by_raw_id: HashMap<String, ShapeId> = HashMap::with_capacity(drawable_indices.len());
    for &idx in &drawable_indices {
        if is_edge_label_idx.contains(&idx) {
            continue;
        }
        let sid = doc.alloc_id();
        shape_id_by_idx.insert(idx, sid);
        let rid = &raw_cells[idx].raw_id;
        if !rid.is_empty() {
            shape_id_by_raw_id.entry(rid.clone()).or_insert(sid);
        }
    }

    // Memoized iterative parent-chain resolution: checks cycles and `MAX_GROUP_DEPTH` (32),
    // computes absolute top-left CSS pixel `(x_px, y_px, w_px, h_px)` and inherited `LayerId`.
    let mut resolved_rects: HashMap<usize, ResolvedRect> = HashMap::with_capacity(drawable_indices.len());
    for &idx in &drawable_indices {
        if is_edge_label_idx.contains(&idx) || raw_cells[idx].edge {
            continue;
        }
        resolve_vertex_rect(
            idx,
            &raw_cells,
            &root_id,
            &layer_map,
            &first_idx_by_raw_id,
            &mut resolved_rects,
        )?;
    }

    // Also validate parent chains for edges (cycle & depth guard).
    for &idx in &drawable_indices {
        if !raw_cells[idx].edge {
            continue;
        }
        validate_parent_chain(idx, &raw_cells, &root_id, &layer_map, &first_idx_by_raw_id)?;
    }

    // Collect container membership (`parent` -> direct 2D children ShapeIds).
    let mut container_members: HashMap<ShapeId, Vec<ShapeId>> = HashMap::new();
    for &idx in &drawable_indices {
        if is_edge_label_idx.contains(&idx) || raw_cells[idx].edge {
            continue;
        }
        let Some(&child_sid) = shape_id_by_idx.get(&idx) else {
            continue;
        };
        if let Some(pid) = raw_cells[idx].parent.as_deref() {
            if let Some(&pidx) = first_idx_by_raw_id.get(pid) {
                if !raw_cells[pidx].edge && !layer_map.contains_key(pid) && pid != root_id {
                    if let Some(&parent_sid) = shape_id_by_idx.get(&pidx) {
                        if parsed_styles[pidx].as_ref().is_some_and(|s| s.is_container()) {
                            container_members.entry(parent_sid).or_default().push(child_sid);
                        }
                    }
                }
            }
        }
    }

    // Pass 3: Materialize shapes in ascending `ShapeId` order directly into `page.shapes`
    // and `page.top_level` (O(N), avoiding `Page::add_shape`'s O(N) `top_level.contains`).
    let mut created_shapes: Vec<Shape> = Vec::with_capacity(shape_id_by_idx.len());
    let mut top_level_ids: Vec<ShapeId> = Vec::with_capacity(shape_id_by_idx.len());

    for &idx in &drawable_indices {
        if is_edge_label_idx.contains(&idx) {
            continue;
        }
        let Some(&sid) = shape_id_by_idx.get(&idx) else {
            continue;
        };
        let rc = &raw_cells[idx];
        let style = parsed_styles[idx]
            .as_ref()
            .ok_or_else(|| DrawioError::Bad("missing parsed style".into()))?;

        if rc.edge {
            let edge_shape = build_edge_shape(
                idx,
                sid,
                rc,
                style,
                page.height_in,
                &raw_cells,
                &parsed_styles,
                &edge_label_children,
                &root_id,
                &layer_map,
                &first_idx_by_raw_id,
                &shape_id_by_raw_id,
                &resolved_rects,
                &mut page.connects,
                loaded,
            )?;
            created_shapes.push(edge_shape);
            top_level_ids.push(sid);
            loaded.shapes += 1;
        } else {
            let rect = resolved_rects
                .get(&idx)
                .copied()
                .ok_or_else(|| DrawioError::Bad("missing resolved vertex rect".into()))?;
            let w_in = (rect.w_px / PX_PER_IN).max(0.0);
            let h_in = (rect.h_px / PX_PER_IN).max(0.0);
            let left_in = rect.x_px / PX_PER_IN;
            let bottom_in = page.height_in - (rect.y_px + rect.h_px) / PX_PER_IN;

            let mut sh = Shape::new_rect(sid, left_in, bottom_in, w_in, h_in);
            sh.name = if rc.raw_id.is_empty() {
                format!("Shape.{sid}")
            } else {
                truncate_bytes(&rc.raw_id, MAX_NAME_BYTES)
            };

            // Rotation (draw.io CW screen deg -> Visio CCW Y-up rad) & flips.
            if let Some(rot_deg) = style.f64_opt("rotation") {
                sh.xform.angle = -(rot_deg.rem_euclid(360.0)).to_radians();
            }
            sh.xform.flip_x = style.flag("flipH") == Some(true);
            sh.xform.flip_y = style.flag("flipV") == Some(true);

            let (mut sh_style, cs, ps) = build_shape_style(style, false, &mut loaded.report);
            let stroke_ref = sh_style.stroke.get_or_insert_with(Stroke::default);
            sh.geoms = build_vertex_geoms(
                style,
                w_in,
                h_in,
                stroke_ref,
                &mut sh.cells,
                &mut loaded.report,
            );
            sh.style = sh_style;

            // Text label (HTML-stripped).
            let label = strip_html_label(&rc.value, style.flag("html") == Some(true), &mut loaded.report);
            sh.text = make_shape_text(label, cs, ps);

            // Layer membership.
            if let Some(lid) = rect.layer_id {
                sh.layer_members.push(lid);
            }

            // Container / swimlane semantics.
            if style.is_container() {
                let start_size_px = style.f64_opt("startSize").unwrap_or(23.0).clamp(0.0, 2000.0);
                let members = container_members.remove(&sid).unwrap_or_default();
                sh.structure = Structure {
                    kind: StructureKind::Container {
                        margin_in: 0.15,
                        lock_membership: false,
                    },
                    members,
                    relationships: None,
                };
                if style.is_swimlane() {
                    sh.cells.insert(
                        CELL_DRAWIO_SWIMLANE.into(),
                        Cell::num(start_size_px, Unit::Num),
                    );
                }
            }

            // Custom Shape Data properties & hyperlink from `<object>`/`<UserObject>`.
            attach_object_metadata(&mut sh, rc, &mut loaded.report);

            created_shapes.push(sh);
            top_level_ids.push(sid);
            loaded.shapes += 1;
        }
    }

    // `doc.alloc_id()` produced strictly ascending IDs, so `created_shapes` is already sorted by `id`.
    page.shapes = created_shapes;
    page.top_level = top_level_ids;
    Ok(page)
}

fn attach_object_metadata(sh: &mut Shape, rc: &RawCell, report: &mut Report) {
    for (k, v) in &rc.props {
        if sh.properties.len() >= MAX_PROPS_PER_SHAPE {
            report.note(Kind::Dropped, "excess draw.io object attributes truncated");
            break;
        }
        sh.properties.push(ShapeProperty {
            name: k.clone(),
            label: k.clone(),
            value: v.clone(),
            prop_type: PropType::String,
            ..Default::default()
        });
    }
    if let Some(href) = rc.link.as_deref() {
        if is_safe_hyperlink(href) {
            let trimmed = href.trim();
            if trimmed.len() > MAX_FORMULA_BYTES {
                report.note(
                    Kind::Dropped,
                    "oversized draw.io hyperlink truncated to MAX_FORMULA_BYTES",
                );
            }
            sh.hyperlinks.push(Hyperlink {
                name: "Link1".into(),
                description: String::new(),
                address: truncate_bytes(trimmed, MAX_FORMULA_BYTES),
                sub_address: String::new(),
                new_window: true,
            });
        } else {
            report.note(Kind::Inert, "unsafe hyperlink scheme removed from draw.io object");
        }
    }
}

fn validate_parent_chain(
    start_idx: usize,
    raw_cells: &[RawCell],
    root_id: &str,
    layer_map: &HashMap<String, LayerId>,
    first_idx_by_raw_id: &HashMap<String, usize>,
) -> Result<(Option<LayerId>, usize), DrawioError> {
    let mut visited: HashSet<usize> = HashSet::new();
    visited.insert(start_idx);
    let mut cur = start_idx;
    let mut depth = 0usize;

    loop {
        let Some(pid) = raw_cells[cur].parent.as_deref() else {
            return Ok((None, depth));
        };
        if pid == root_id {
            return Ok((None, depth));
        }
        if let Some(&lid) = layer_map.get(pid) {
            return Ok((Some(lid), depth));
        }
        let Some(&pidx) = first_idx_by_raw_id.get(pid) else {
            return Ok((None, depth));
        };
        if !visited.insert(pidx) {
            return Err(DrawioError::Bad("cyclic parent chain in draw.io model".into()));
        }
        depth += 1;
        if depth > MAX_GROUP_DEPTH {
            return Err(DrawioError::Limit(
                "draw.io parent nesting exceeds MAX_GROUP_DEPTH".into(),
            ));
        }
        cur = pidx;
    }
}

fn resolve_vertex_rect(
    start_idx: usize,
    raw_cells: &[RawCell],
    root_id: &str,
    layer_map: &HashMap<String, LayerId>,
    first_idx_by_raw_id: &HashMap<String, usize>,
    memo: &mut HashMap<usize, ResolvedRect>,
) -> Result<ResolvedRect, DrawioError> {
    if let Some(&cached) = memo.get(&start_idx) {
        return Ok(cached);
    }

    // Walk up the ancestor chain iteratively so deeply nested trees never overflow the Rust stack.
    let mut chain: Vec<usize> = Vec::new();
    let mut visited: HashSet<usize> = HashSet::new();
    let mut cur = start_idx;
    let mut base_layer: Option<LayerId> = None;
    let mut base_origin = (0.0f64, 0.0f64);
    let mut base_size = (0.0f64, 0.0f64);
    let mut base_depth: Option<usize> = None;

    loop {
        if let Some(&cached) = memo.get(&cur) {
            base_layer = cached.layer_id;
            base_origin = (cached.x_px, cached.y_px);
            base_size = (cached.w_px, cached.h_px);
            base_depth = Some(cached.depth);
            break;
        }
        if !visited.insert(cur) {
            return Err(DrawioError::Bad("cyclic parent chain in draw.io model".into()));
        }
        chain.push(cur);
        if chain.len() > MAX_GROUP_DEPTH + 1 {
            return Err(DrawioError::Limit(
                "draw.io parent nesting exceeds MAX_GROUP_DEPTH".into(),
            ));
        }

        let Some(pid) = raw_cells[cur].parent.as_deref() else {
            break;
        };
        if pid == root_id {
            break;
        }
        if let Some(&lid) = layer_map.get(pid) {
            base_layer = Some(lid);
            break;
        }
        let Some(&pidx) = first_idx_by_raw_id.get(pid) else {
            break;
        };
        if raw_cells[pidx].edge {
            // Parent is an edge: keep validating the edge's chain for cycles & combined depth.
            let (l, edge_depth) =
                validate_parent_chain(pidx, raw_cells, root_id, layer_map, first_idx_by_raw_id)?;
            base_layer = l;
            base_depth = Some(edge_depth);
            break;
        }
        cur = pidx;
    }

    // Resolve top-down from highest unresolved ancestor down to `start_idx`, checking total depth.
    let mut parent_x = base_origin.0;
    let mut parent_y = base_origin.1;
    let mut parent_w = base_size.0;
    let mut parent_h = base_size.1;
    let mut cur_depth = base_depth;
    let mut last_rect = ResolvedRect {
        x_px: 0.0,
        y_px: 0.0,
        w_px: 0.0,
        h_px: 0.0,
        layer_id: base_layer,
        depth: 0,
    };

    for &node_idx in chain.iter().rev() {
        let next_depth = match cur_depth {
            None => 0,
            Some(d) => d + 1,
        };
        if next_depth > MAX_GROUP_DEPTH {
            return Err(DrawioError::Limit(
                "draw.io parent nesting exceeds MAX_GROUP_DEPTH".into(),
            ));
        }
        let g = raw_cells[node_idx].geom.as_ref();
        let (gx, gy, gw, gh, rel, off) = match g {
            Some(rg) => (rg.x, rg.y, rg.width, rg.height, rg.relative, rg.offset.unwrap_or((0.0, 0.0))),
            None => (0.0, 0.0, 0.0, 0.0, false, (0.0, 0.0)),
        };
        let (abs_x, abs_y) = if rel && (parent_w > 0.0 || parent_h > 0.0) {
            (parent_x + gx * parent_w + off.0, parent_y + gy * parent_h + off.1)
        } else {
            (parent_x + gx, parent_y + gy)
        };
        if !abs_x.is_finite() || !abs_y.is_finite() || abs_x.abs() > MAX_COORD_PX * 4.0 || abs_y.abs() > MAX_COORD_PX * 4.0 {
            return Err(DrawioError::Bad("resolved draw.io coordinates overflow ceiling".into()));
        }
        let rect = ResolvedRect {
            x_px: abs_x,
            y_px: abs_y,
            w_px: gw,
            h_px: gh,
            layer_id: base_layer,
            depth: next_depth,
        };
        memo.insert(node_idx, rect);
        parent_x = abs_x;
        parent_y = abs_y;
        parent_w = gw;
        parent_h = gh;
        cur_depth = Some(next_depth);
        last_rect = rect;
    }

    Ok(last_rect)
}

#[allow(clippy::too_many_arguments)]
fn build_edge_shape(
    idx: usize,
    sid: ShapeId,
    rc: &RawCell,
    style: &ParsedStyle,
    page_h_in: f64,
    raw_cells: &[RawCell],
    parsed_styles: &[Option<ParsedStyle>],
    edge_label_children: &HashMap<usize, Vec<usize>>,
    root_id: &str,
    layer_map: &HashMap<String, LayerId>,
    first_idx_by_raw_id: &HashMap<String, usize>,
    shape_id_by_raw_id: &HashMap<String, ShapeId>,
    resolved_rects: &HashMap<usize, ResolvedRect>,
    connects: &mut Vec<Connect>,
    loaded: &mut Loaded,
) -> Result<Shape, DrawioError> {
    // Parent offset if the edge itself is nested inside a container/swimlane.
    let (parent_off_x, parent_off_y, layer_id) = match rc.parent.as_deref() {
        Some(pid) if pid == root_id => (0.0, 0.0, None),
        Some(pid) => {
            if let Some(&lid) = layer_map.get(pid) {
                (0.0, 0.0, Some(lid))
            } else if let Some(&pidx) = first_idx_by_raw_id.get(pid) {
                if let Some(prect) = resolved_rects.get(&pidx) {
                    (prect.x_px, prect.y_px, prect.layer_id)
                } else {
                    (0.0, 0.0, None)
                }
            } else {
                (0.0, 0.0, None)
            }
        }
        None => (0.0, 0.0, None),
    };

    let px_to_in = |px: f64, py: f64| -> (f64, f64) {
        ((px + parent_off_x) / PX_PER_IN, page_h_in - (py + parent_off_y) / PX_PER_IN)
    };

    // Resolve source/target ShapeIds and anchor coordinates.
    let src_sid = rc
        .source
        .as_deref()
        .and_then(|s| shape_id_by_raw_id.get(s).copied());
    let dst_sid = rc
        .target
        .as_deref()
        .and_then(|t| shape_id_by_raw_id.get(t).copied());

    let anchor_on_rect = |raw_ref: Option<&str>, x_key: &str, y_key: &str| -> Option<(f64, f64)> {
        let rid = raw_ref?;
        let &ridx = first_idx_by_raw_id.get(rid)?;
        let rect = resolved_rects.get(&ridx)?;
        let fx = style.f64_opt(x_key).unwrap_or(0.5).clamp(0.0, 1.0);
        let fy = style.f64_opt(y_key).unwrap_or(0.5).clamp(0.0, 1.0);
        let ax = rect.x_px + rect.w_px * fx;
        let ay = rect.y_px + rect.h_px * fy;
        Some((ax / PX_PER_IN, page_h_in - ay / PX_PER_IN))
    };

    let geom_ref = rc.geom.as_ref();
    let p_start = geom_ref
        .and_then(|g| g.source_point)
        .map(|(x, y)| px_to_in(x, y))
        .or_else(|| anchor_on_rect(rc.source.as_deref(), "exitX", "exitY"))
        .unwrap_or((0.0, page_h_in));
    let p_end = geom_ref
        .and_then(|g| g.target_point)
        .map(|(x, y)| px_to_in(x, y))
        .or_else(|| anchor_on_rect(rc.target.as_deref(), "entryX", "entryY"))
        .unwrap_or((1.0, page_h_in));

    let waypoints_in: Vec<(f64, f64)> = geom_ref
        .map(|g| g.waypoints.iter().map(|&(x, y)| px_to_in(x, y)).collect())
        .unwrap_or_default();

    let mut sh = Shape::new_connector(sid, p_start.0, p_start.1, p_end.0, p_end.1);
    sh.name = if rc.raw_id.is_empty() {
        format!("Connector.{sid}")
    } else {
        truncate_bytes(&rc.raw_id, MAX_NAME_BYTES)
    };

    // Routing style.
    let curved = style.flag("curved") == Some(true);
    let edge_style_name = style.get("edgeStyle").unwrap_or("").to_ascii_lowercase();
    let route_style = match edge_style_name.as_str() {
        "orthogonaledgestyle"
        | "elbowedgestyle"
        | "entityrelationedgestyle"
        | "segmentedgestyle"
        | "isometricedgestyle" => 1u8, // RightAngle
        "" | "none" => {
            if curved {
                1u8
            } else {
                2u8 // Straight
            }
        }
        _ => 1u8,
    };
    let route_ext = if curved { 2u8 } else { 1u8 };

    if let Some(l1d) = sh.line_1d.as_mut() {
        l1d.begin_x = p_start.0;
        l1d.begin_y = p_start.1;
        l1d.end_x = p_end.0;
        l1d.end_y = p_end.1;
        l1d.route_style = route_style;
        l1d.route_ext = route_ext;
    }

    // Build page-aligned polyline geometry (exact start -> waypoints -> end).
    let mut poly: Vec<(f64, f64)> = Vec::with_capacity(waypoints_in.len() + 2);
    poly.push(p_start);
    poly.extend_from_slice(&waypoints_in);
    poly.push(p_end);

    let len = (p_end.0 - p_start.0).hypot(p_end.1 - p_start.1).max(1e-6);
    sh.xform = Xform2D {
        pin_x: p_start.0,
        pin_y: p_start.1,
        loc_pin_x: 0.0,
        loc_pin_y: 0.0,
        width: len,
        height: 0.0,
        angle: 0.0,
        flip_x: false,
        flip_y: false,
    };
    let rows: Vec<GeomRow> = poly
        .iter()
        .enumerate()
        .map(|(k, &(px, py))| {
            let lx = px - p_start.0;
            let ly = py - p_start.1;
            if k == 0 {
                GeomRow::MoveTo { x: lx, y: ly }
            } else {
                GeomRow::LineTo { x: lx, y: ly }
            }
        })
        .collect();
    sh.geoms = vec![GeomSection { ix: 0, no_fill: true, rows, ..Default::default() }];

    if !waypoints_in.is_empty() {
        set_manual_waypoints(&mut sh, &waypoints_in);
    }

    let (mut sh_style, mut cs, mut ps) = build_shape_style(style, true, &mut loaded.report);

    // Direct edge label or edgeLabel child cell(s) with white halo background.
    let mut label = strip_html_label(&rc.value, style.flag("html") == Some(true), &mut loaded.report);
    let mut explicit_no_halo = style
        .get("labelBackgroundColor")
        .is_some_and(|v| v.eq_ignore_ascii_case("none"));

    if let Some(child_idxs) = edge_label_children.get(&idx) {
        for &cidx in child_idxs {
            let crc = &raw_cells[cidx];
            let cstyle = parsed_styles[cidx].as_ref();
            let c_html = cstyle.is_some_and(|s| s.flag("html") == Some(true));
            let ctext = strip_html_label(&crc.value, c_html, &mut loaded.report);
            if !ctext.is_empty() {
                if label.len() >= MAX_TEXT_PER_SHAPE {
                    loaded.report.note(Kind::Dropped, "oversized draw.io edge label truncated");
                } else {
                    let sep_len = usize::from(!label.is_empty());
                    if label.len() + sep_len >= MAX_TEXT_PER_SHAPE {
                        loaded.report.note(Kind::Dropped, "oversized draw.io edge label truncated");
                    } else {
                        if sep_len > 0 {
                            label.push('\n');
                        }
                        let remain = MAX_TEXT_PER_SHAPE - label.len();
                        if ctext.len() <= remain {
                            label.push_str(&ctext);
                        } else {
                            label.push_str(&truncate_bytes(&ctext, remain));
                            loaded.report.note(Kind::Dropped, "oversized draw.io edge label truncated");
                        }
                    }
                }
            }
            if let Some(cst) = cstyle {
                let (c_sh_style, c_cs, c_ps) = build_shape_style(cst, false, &mut loaded.report);
                if cst.get("fontFamily").is_some() {
                    cs.font = c_cs.font;
                }
                if cst.get("fontSize").is_some() {
                    cs.size_pt = c_cs.size_pt;
                }
                if cst.get("fontColor").is_some() {
                    cs.color = c_cs.color;
                }
                if cst.get("fontStyle").is_some() {
                    cs.bold = c_cs.bold;
                    cs.italic = c_cs.italic;
                    cs.underline = c_cs.underline;
                    cs.strike = c_cs.strike;
                }
                if cst.get("align").is_some() {
                    ps.align = c_ps.align;
                }
                if let Some(tb) = c_sh_style.text_bkgnd {
                    sh_style.text_bkgnd = Some(tb);
                } else if cst
                    .get("labelBackgroundColor")
                    .is_some_and(|v| v.eq_ignore_ascii_case("none"))
                {
                    explicit_no_halo = true;
                }
            }
        }
    }

    if !label.is_empty() && sh_style.text_bkgnd.is_none() && !explicit_no_halo {
        // Default white halo background behind connector labels so text stays legible over the line.
        sh_style.text_bkgnd = Some(Color::rgb(0xFF, 0xFF, 0xFF));
    }

    sh.style = sh_style;
    sh.text = make_shape_text(label, cs, ps);

    if let Some(lid) = layer_id {
        sh.layer_members.push(lid);
    }

    attach_object_metadata(&mut sh, rc, &mut loaded.report);

    // Emit native `<Connect>` glue records for source & target.
    if let Some(src) = src_sid {
        if connects.len() >= MAX_CONNECTS {
            return Err(DrawioError::Limit("draw.io connections exceed MAX_CONNECTS".into()));
        }
        connects.push(Connect {
            from_sheet: sid,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: src,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        loaded.connects += 1;
    }
    if let Some(dst) = dst_sid {
        if connects.len() >= MAX_CONNECTS {
            return Err(DrawioError::Limit("draw.io connections exceed MAX_CONNECTS".into()));
        }
        connects.push(Connect {
            from_sheet: sid,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: dst,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        loaded.connects += 1;
    }

    Ok(sh)
}

// ── Public entry point ───────────────────────────────────────────────────────

/// Parses a `.drawio` (`<mxfile>` or bare `<mxGraphModel>`) document into an
/// [`officina_diagram::model::Diagram`] plus a structured [`Loaded`] fidelity report.
pub fn read(data: &[u8]) -> Result<(Diagram, Loaded), DrawioError> {
    if data.len() > MAX_DRAWIO_INPUT_BYTES {
        return Err(DrawioError::Limit(
            "draw.io input exceeds MAX_DRAWIO_INPUT_BYTES (64 MiB)".into(),
        ));
    }
    if data.is_empty() {
        return Err(DrawioError::Bad("empty draw.io input".into()));
    }

    let root = parse_xml_doc(data, "mxfile")?;
    let mut doc = Diagram::new();
    doc.pages.clear();
    let mut loaded = Loaded::default();

    match root.local.as_str() {
        "mxfile" => {
            let diagrams: Vec<&NsEl> = root.children("diagram").collect();
            if diagrams.len() > MAX_PAGES {
                return Err(DrawioError::Limit("draw.io pages exceed MAX_PAGES".into()));
            }
            if diagrams.is_empty() {
                // Empty `<mxfile/>`: produce one clean blank page.
                let pid = doc.alloc_id();
                doc.pages.push(Page::new(pid, "Page-1"));
                loaded.pages = 1;
                return Ok((doc, loaded));
            }

            let mut total_model_budget = MAX_DRAWIO_TOTAL_MODEL_BYTES;
            for (idx, diag_el) in diagrams.into_iter().enumerate() {
                let page_name = diag_el
                    .attr("name")
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| format!("Page-{}", idx + 1));
                let pid = doc.alloc_id();

                if let Some(model_el) = diag_el.child("mxGraphModel") {
                    let page = parse_graph_model(model_el, pid, page_name, &mut doc, &mut loaded)?;
                    doc.pages.push(page);
                } else {
                    let text = diag_el.direct_text(MAX_DRAWIO_MODEL_BYTES * 2)?;
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        doc.pages.push(Page::new(pid, truncate_bytes(&page_name, MAX_NAME_BYTES)));
                    } else {
                        let inner_root = decode_compressed_diagram(trimmed, &mut total_model_budget)?;
                        let model_el = if inner_root.local == "mxGraphModel" {
                            &inner_root
                        } else if let Some(m) = inner_root.child("mxGraphModel") {
                            m
                        } else {
                            return Err(DrawioError::Bad(
                                "compressed <diagram> does not contain <mxGraphModel>".into(),
                            ));
                        };
                        let page = parse_graph_model(model_el, pid, page_name, &mut doc, &mut loaded)?;
                        doc.pages.push(page);
                    }
                }
                loaded.pages += 1;
            }
        }
        "mxGraphModel" => {
            let pid = doc.alloc_id();
            let page = parse_graph_model(&root, pid, "Page-1".into(), &mut doc, &mut loaded)?;
            doc.pages.push(page);
            loaded.pages = 1;
        }
        other => {
            return Err(DrawioError::Bad(format!(
                "expected <mxfile> or <mxGraphModel> root element, found <{other}>"
            )));
        }
    }

    Ok((doc, loaded))
}
