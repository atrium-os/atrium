//! Hardened, bounded clean-room SVG 1.1 reader (`docs/spec/officina-diagram.md` §4.1, §4.3, §9 D5).
//!
//! Runs exclusively under `feature = "read"` inside the sandboxed `officina-convert`
//! worker with zero `usvg` / `roxmltree` dependency. Enforces:
//! - `MAX_SVG_BYTES` (32 MiB input cap)
//! - `Event::DocType` refusal (zero DTD/XXE)
//! - `<use>` nesting depth `<= 16` + active cycle guard + total expanded elements `<= 10_000`
//! - Explicit stripping of `<script>`, `<foreignObject>`, `<filter>`, `on*` handlers, and
//!   external `href`/`xlink:href` URLs with structured `Report` notes
//! - Strict `NaN`/`Inf` and out-of-range coordinate rejection

use std::collections::HashMap;
use std::fmt;

use officina_diagram::geom::{apply, mul, Affine2D, IDENTITY};
use officina_diagram::model::*;
use officina_diagram::units::PT_PER_IN;
use quick_xml::events::{BytesStart, Event};
use quick_xml::NsReader;

use super::path::{
    check_coord, check_finite, cmds_to_geom_section, ellipse_cmds, parse_color, parse_coord,
    parse_length_in, parse_length_user, parse_path_d, parse_points, parse_transform, rect_cmds,
    transform_cmds, NumCursor, SvgCmd,
};
use crate::report::{Kind, Report};

/// Maximum input SVG size accepted (32 MiB).
pub const MAX_SVG_BYTES: usize = 32 << 20;
/// Maximum `<use>` nesting depth.
pub const MAX_USE_DEPTH: usize = 16;
/// Maximum total expanded elements during rendering (defeats SVG `<use>` billion-laughs).
pub const MAX_EXPANDED_NODES: usize = 10_000;
/// Maximum raw XML elements parsed in one SVG document.
const MAX_XML_ELEMENTS: usize = 100_000;
/// Maximum XML nesting depth.
const MAX_XML_DEPTH: usize = 128;
/// Maximum attributes per XML element.
const MAX_ATTRS: usize = 256;
/// Maximum indexed `id="..."` definitions.
const MAX_DEFS: usize = 4_096;
/// Maximum inline CSS declarations parsed from one `style="..."` attribute.
const MAX_STYLE_DECLS: usize = 128;
/// Maximum gradient stops per gradient definition.
const MAX_GRADIENT_STOPS: usize = 64;
/// Maximum total decoded text bytes in one SVG document.
const MAX_DOC_TEXT: usize = 16 << 20;
/// Wire-compatible text limits matching `officina-diagram/src/native.rs`.
const MAX_TEXT_RUNS: usize = 65_536;
const MAX_TEXT_STYLES: usize = 4_096;

#[derive(Debug)]
pub enum SvgError {
    Xml(String),
    Bad(String),
    Limit(String),
}

impl fmt::Display for SvgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SvgError::Xml(e) => write!(f, "damaged SVG XML: {e}"),
            SvgError::Bad(e) => write!(f, "not an SVG this can read: {e}"),
            SvgError::Limit(e) => write!(f, "SVG limit exceeded: {e}"),
        }
    }
}

impl std::error::Error for SvgError {}

/// Statistics and structured fidelity report returned alongside a read diagram.
#[derive(Debug, Default)]
pub struct Loaded {
    pub report: Report,
    pub pages: u64,
    pub shapes: u64,
    pub expanded_nodes: u64,
}

#[derive(Debug, Clone)]
struct SvgAttr {
    local: String,
    raw: String,
    val: String,
}

#[derive(Debug, Clone, Default)]
struct SvgEl {
    local: String,
    attrs: Vec<SvgAttr>,
    kids: Vec<SvgNode>,
}

#[derive(Debug, Clone)]
enum SvgNode {
    El(SvgEl),
    Text(String),
}

impl SvgEl {
    fn attr(&self, local: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| a.local == local)
            .map(|a| a.val.as_str())
    }

    fn href(&self) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| a.raw == "href" || a.raw == "xlink:href" || a.local == "href")
            .map(|a| a.val.as_str())
    }

    fn els(&self) -> impl Iterator<Item = &SvgEl> {
        self.kids.iter().filter_map(|n| match n {
            SvgNode::El(e) => Some(e),
            SvgNode::Text(_) => None,
        })
    }

    fn text_bounded(&self, cap: usize) -> String {
        let mut out = String::new();
        self.text_into(&mut out, cap);
        out
    }

    fn text_into(&self, out: &mut String, cap: usize) {
        for k in &self.kids {
            if out.len() >= cap {
                break;
            }
            match k {
                SvgNode::Text(t) => push_bounded(out, t, cap),
                SvgNode::El(e) => e.text_into(out, cap),
            }
        }
    }
}

fn push_bounded(out: &mut String, s: &str, cap: usize) {
    if out.len() >= cap {
        return;
    }
    let avail = cap - out.len();
    if s.len() <= avail {
        out.push_str(s);
    } else {
        let mut end = avail;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        out.push_str(&s[..end]);
    }
}

fn truncate_str(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn parse_start(e: &BytesStart<'_>) -> Result<SvgEl, SvgError> {
    let local = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
    let mut attrs = Vec::new();
    for a in e.attributes() {
        let a = a.map_err(|err| SvgError::Xml(err.to_string()))?;
        if attrs.len() >= MAX_ATTRS {
            return Err(SvgError::Limit(format!("too many attributes on <{local}>")));
        }
        let raw = String::from_utf8_lossy(a.key.as_ref()).into_owned();
        let a_local = String::from_utf8_lossy(a.key.local_name().as_ref()).into_owned();
        let val = a
            .unescape_value()
            .map_err(|err| SvgError::Xml(err.to_string()))?
            .into_owned();
        attrs.push(SvgAttr { local: a_local, raw, val });
    }
    Ok(SvgEl { local, attrs, kids: Vec::new() })
}

fn parse_svg_xml(data: &[u8]) -> Result<SvgEl, SvgError> {
    if data.len() > MAX_SVG_BYTES {
        return Err(SvgError::Limit(format!(
            "SVG input exceeds {} MiB limit",
            MAX_SVG_BYTES >> 20
        )));
    }
    let mut r = NsReader::from_reader(data);
    r.config_mut().trim_text(false);
    let mut stack: Vec<SvgEl> = vec![SvgEl { local: "#document".into(), ..Default::default() }];
    let mut count = 0usize;
    let mut text_bytes = 0usize;
    let mut buf = Vec::new();

    loop {
        let (_, ev) = r
            .read_resolved_event_into(&mut buf)
            .map_err(|e| SvgError::Xml(e.to_string()))?;
        match ev {
            Event::DocType(_) => {
                return Err(SvgError::Xml("DOCTYPE is not permitted in SVG".into()));
            }
            Event::Start(e) => {
                count += 1;
                if count > MAX_XML_ELEMENTS {
                    return Err(SvgError::Limit("SVG exceeds element count limit".into()));
                }
                if stack.len() > MAX_XML_DEPTH {
                    return Err(SvgError::Limit("SVG exceeds XML nesting depth limit".into()));
                }
                stack.push(parse_start(&e)?);
            }
            Event::Empty(e) => {
                count += 1;
                if count > MAX_XML_ELEMENTS {
                    return Err(SvgError::Limit("SVG exceeds element count limit".into()));
                }
                let el = parse_start(&e)?;
                let parent = stack
                    .last_mut()
                    .ok_or_else(|| SvgError::Xml("malformed XML stack".into()))?;
                parent.kids.push(SvgNode::El(el));
            }
            Event::End(_) => {
                if stack.len() < 2 {
                    return Err(SvgError::Xml("unbalanced end tag".into()));
                }
                let el = stack
                    .pop()
                    .ok_or_else(|| SvgError::Xml("unbalanced end tag".into()))?;
                let parent = stack
                    .last_mut()
                    .ok_or_else(|| SvgError::Xml("malformed XML stack".into()))?;
                parent.kids.push(SvgNode::El(el));
            }
            Event::Text(t) => {
                let s = t.unescape().map_err(|e| SvgError::Xml(e.to_string()))?;
                text_bytes = text_bytes.saturating_add(s.len());
                if text_bytes > MAX_DOC_TEXT {
                    return Err(SvgError::Limit("SVG text content exceeds limit".into()));
                }
                if stack.len() > 1 {
                    if let Some(parent) = stack.last_mut() {
                        parent.kids.push(SvgNode::Text(s.into_owned()));
                    }
                }
            }
            Event::CData(t) => {
                let s = String::from_utf8_lossy(&t.into_inner()).into_owned();
                text_bytes = text_bytes.saturating_add(s.len());
                if text_bytes > MAX_DOC_TEXT {
                    return Err(SvgError::Limit("SVG text content exceeds limit".into()));
                }
                if stack.len() > 1 {
                    if let Some(parent) = stack.last_mut() {
                        parent.kids.push(SvgNode::Text(s));
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    if stack.len() != 1 {
        return Err(SvgError::Xml("unclosed XML element".into()));
    }
    let root = stack
        .pop()
        .ok_or_else(|| SvgError::Xml("missing root".into()))?;
    root.kids
        .into_iter()
        .find_map(|n| match n {
            SvgNode::El(e) => Some(e),
            SvgNode::Text(_) => None,
        })
        .ok_or_else(|| SvgError::Bad("empty SVG document".into()))
}

// ── Style state & definitions ────────────────────────────────────────────────

#[derive(Debug, Clone)]
enum PaintRef {
    None,
    Solid(Rgba),
    Url(String),
}

#[derive(Debug, Clone)]
struct InheritedStyle {
    fill: PaintRef,
    fill_opacity: f32,
    fill_rule_evenodd: bool,
    stroke: PaintRef,
    stroke_opacity: f32,
    stroke_width_user: f64,
    stroke_cap: LineCap,
    stroke_join: LineJoin,
    stroke_miter: f64,
    stroke_dash: DashPattern,
    opacity: f32,
    color: Rgba,
    font_family: String,
    font_size_user: f64,
    font_bold: bool,
    font_italic: bool,
    font_underline: bool,
    font_strike: bool,
    text_anchor: HAlign,
    marker_start: Option<String>,
    marker_end: Option<String>,
    display_none: bool,
    visibility_hidden: bool,
}

impl Default for InheritedStyle {
    fn default() -> Self {
        Self {
            fill: PaintRef::Solid(rgb(0, 0, 0)),
            fill_opacity: 1.0,
            fill_rule_evenodd: false,
            stroke: PaintRef::None,
            stroke_opacity: 1.0,
            stroke_width_user: 1.0,
            stroke_cap: LineCap::Butt,
            stroke_join: LineJoin::Miter,
            stroke_miter: 4.0,
            stroke_dash: DashPattern::Solid,
            opacity: 1.0,
            color: rgb(0, 0, 0),
            font_family: "IBM Plex Sans".into(),
            font_size_user: 12.0,
            font_bold: false,
            font_italic: false,
            font_underline: false,
            font_strike: false,
            text_anchor: HAlign::Left,
            marker_start: None,
            marker_end: None,
            display_none: false,
            visibility_hidden: false,
        }
    }
}

#[derive(Debug, Clone)]
enum GradientDef {
    Linear {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        stops: Vec<GradientStop>,
        href: Option<String>,
    },
    Radial {
        cx: f64,
        cy: f64,
        r: f64,
        user_space: bool,
        stops: Vec<GradientStop>,
        href: Option<String>,
    },
}

/// Parses a CSS `url(...)` value case-insensitively (even with trailing fallback paint).
/// Returns `Some((is_local, target_or_fragment))`:
/// - `Some((true, frag))` for local `#frag`
/// - `Some((false, url))` for any non-fragment (external/data/relative) URL
/// - `None` if `s` does not start with `url(`.
fn parse_css_url(s: &str) -> Option<(bool, String)> {
    let t = s.trim();
    if t.len() < 5 || !t.is_char_boundary(4) || !t[..4].eq_ignore_ascii_case("url(") {
        return None;
    }
    let rest = &t[4..];
    let close = rest.find(')')?;
    let inner = rest[..close].trim().trim_matches(['"', '\'']).trim();
    if let Some(frag) = inner.strip_prefix('#') {
        Some((true, frag.to_string()))
    } else {
        Some((false, inner.to_string()))
    }
}

fn is_external_url(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty() && !t.starts_with('#')
}

fn parse_inline_style(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for decl in s.split(';').take(MAX_STYLE_DECLS) {
        let Some((k, v)) = decl.split_once(':') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();
        if !key.is_empty() && !val.is_empty() {
            // Strip optional `!important`.
            let val = val
                .strip_suffix("!important")
                .map(str::trim)
                .unwrap_or(val)
                .to_string();
            out.push((key, val));
        }
    }
    out
}

fn apply_opacity(c: Rgba, factor: f32) -> Rgba {
    let a = ((c & 0xFF) as f32 * factor.clamp(0.0, 1.0)).round().clamp(0.0, 255.0) as u32;
    (c & 0xFFFF_FF00) | a
}

fn parse_opacity(s: &str) -> Result<f32, SvgError> {
    let t = s.trim();
    let v = if let Some(p) = t.strip_suffix('%') {
        let n = p
            .trim()
            .parse::<f64>()
            .map_err(|_| SvgError::Bad(format!("invalid opacity '{s}'")))?;
        check_finite(n, "opacity").map_err(SvgError::Bad)? / 100.0
    } else {
        let n = t
            .parse::<f64>()
            .map_err(|_| SvgError::Bad(format!("invalid opacity '{s}'")))?;
        check_finite(n, "opacity").map_err(SvgError::Bad)?
    };
    Ok(v.clamp(0.0, 1.0) as f32)
}

fn parse_stop_offset(s: &str) -> Result<f32, SvgError> {
    let t = s.trim();
    let v = if let Some(p) = t.strip_suffix('%') {
        let n = p
            .trim()
            .parse::<f64>()
            .map_err(|_| SvgError::Bad(format!("invalid stop offset '{s}'")))?;
        check_finite(n, "stop offset").map_err(SvgError::Bad)? / 100.0
    } else {
        let n = t
            .parse::<f64>()
            .map_err(|_| SvgError::Bad(format!("invalid stop offset '{s}'")))?;
        check_finite(n, "stop offset").map_err(SvgError::Bad)?
    };
    Ok(v.clamp(0.0, 1.0) as f32)
}

fn parse_gradient_coord(s: &str, default: f64, user_space: bool) -> Result<f64, SvgError> {
    let t = s.trim();
    if t.is_empty() {
        return Ok(default);
    }
    if let Some(p) = t.strip_suffix('%') {
        let n = p
            .trim()
            .parse::<f64>()
            .map_err(|_| SvgError::Bad(format!("invalid gradient coord '{s}'")))?;
        let n = check_coord(n, "gradient coord").map_err(SvgError::Bad)?;
        return Ok(n / 100.0);
    }
    if user_space {
        let n = parse_length_user(t, 1.0 / 96.0, 1.0).map_err(SvgError::Bad)?;
        Ok(n)
    } else {
        let n = parse_coord(t, "gradient coord").map_err(SvgError::Bad)?;
        Ok(n)
    }
}

fn parse_dasharray(s: &str, scale_pt: f64) -> Result<DashPattern, SvgError> {
    let t = s.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("none") {
        return Ok(DashPattern::Solid);
    }
    let scale_pt = check_coord(scale_pt, "dasharray scale").map_err(SvgError::Bad)?;
    let mut cur = NumCursor::new(t);
    let mut vals = Vec::new();
    while let Some(n) = cur.next_number().map_err(SvgError::Bad)? {
        let n = check_coord(n, "stroke-dasharray").map_err(SvgError::Bad)?;
        if n < 0.0 {
            return Err(SvgError::Bad("negative stroke-dasharray entry".into()));
        }
        if vals.len() >= 64 {
            break;
        }
        let scaled = check_finite(n * scale_pt, "stroke-dasharray scaled").map_err(SvgError::Bad)?;
        vals.push(scaled.clamp(0.0, 10_000.0));
    }
    if vals.is_empty() || vals.iter().all(|&v| v <= 0.0) {
        Ok(DashPattern::Solid)
    } else {
        Ok(DashPattern::Custom(vals, 0.0))
    }
}

fn marker_arrow_code(id: &str) -> u8 {
    let lower = id.to_ascii_lowercase();
    if lower.contains("circle") || lower.contains("dot") || lower.contains("oval") {
        10
    } else if lower.contains("diamond") {
        11
    } else if lower.contains("open") || lower.contains("vee") {
        1
    } else if lower.contains("stealth") || lower.contains("concave") {
        5
    } else {
        4
    }
}

struct SvgConverter<'a> {
    doc: Diagram,
    report: Report,
    id_map: HashMap<String, &'a SvgEl>,
    gradients: HashMap<String, GradientDef>,
    markers: HashMap<String, u8>,
    vb: [f64; 4],
    page_w_in: f64,
    user_unit_in: f64,
    user_to_page_in: Affine2D,
    expanded_nodes: usize,
    use_stack: Vec<String>,
    shapes_added: usize,
}

impl<'a> SvgConverter<'a> {
    fn index_tree(&mut self, el: &'a SvgEl, depth: usize) -> Result<(), SvgError> {
        if depth > MAX_XML_DEPTH {
            return Err(SvgError::Limit("SVG tree depth exceeded".into()));
        }
        // Refuse indexing active/unsupported elements anywhere (including inside <defs>).
        match el.local.as_str() {
            "script" => {
                self.report
                    .note(Kind::Inert, "SVG <script> element stripped");
                return Ok(());
            }
            "foreignObject" => {
                self.report
                    .note(Kind::Dropped, "SVG <foreignObject> element dropped");
                return Ok(());
            }
            "filter" => {
                self.report
                    .note(Kind::Dropped, "SVG <filter> element dropped");
                return Ok(());
            }
            _ => {}
        }
        if let Some(id) = el.attr("id").filter(|s| !s.is_empty()) {
            if self.id_map.len() < MAX_DEFS {
                self.id_map.insert(id.to_string(), el);
            }
            match el.local.as_str() {
                "linearGradient" => {
                    let g = self.parse_linear_gradient(el)?;
                    self.gradients.insert(id.to_string(), g);
                }
                "radialGradient" => {
                    let g = self.parse_radial_gradient(el)?;
                    self.gradients.insert(id.to_string(), g);
                }
                "marker" => {
                    self.markers.insert(id.to_string(), marker_arrow_code(id));
                }
                _ => {}
            }
        }
        for child in el.els() {
            self.index_tree(child, depth + 1)?;
        }
        Ok(())
    }

    fn parse_gradient_stops(&mut self, el: &SvgEl) -> Result<Vec<GradientStop>, SvgError> {
        let mut stops = Vec::new();
        for child in el.els() {
            if child.local != "stop" {
                continue;
            }
            if stops.len() >= MAX_GRADIENT_STOPS {
                self.report
                    .note(Kind::Approximate, "SVG gradient stops beyond 64 truncated");
                break;
            }
            let pos = match child.attr("offset") {
                Some(o) => parse_stop_offset(o)?,
                None => 0.0,
            };
            let mut color_str = child.attr("stop-color").map(str::to_string);
            let mut op = match child.attr("stop-opacity") {
                Some(o) => parse_opacity(o)?,
                None => 1.0,
            };
            if let Some(st) = child.attr("style") {
                for (k, v) in parse_inline_style(st) {
                    if k == "stop-color" {
                        color_str = Some(v);
                    } else if k == "stop-opacity" {
                        op = parse_opacity(&v)?;
                    }
                }
            }
            let base = color_str
                .as_deref()
                .and_then(parse_color)
                .unwrap_or(rgb(0, 0, 0));
            let c = apply_opacity(base, op);
            stops.push(GradientStop {
                pos,
                color: Color::Rgba(c),
            });
        }
        Ok(stops)
    }

    fn parse_linear_gradient(&mut self, el: &SvgEl) -> Result<GradientDef, SvgError> {
        let user_space = el.attr("gradientUnits") == Some("userSpaceOnUse");
        let x1 = el
            .attr("x1")
            .map(|s| parse_gradient_coord(s, 0.0, user_space))
            .transpose()?
            .unwrap_or(0.0);
        let y1 = el
            .attr("y1")
            .map(|s| parse_gradient_coord(s, 0.0, user_space))
            .transpose()?
            .unwrap_or(0.0);
        let x2 = el
            .attr("x2")
            .map(|s| parse_gradient_coord(s, if user_space { self.vb[2] } else { 1.0 }, user_space))
            .transpose()?
            .unwrap_or(if user_space { self.vb[2] } else { 1.0 });
        let y2 = el
            .attr("y2")
            .map(|s| parse_gradient_coord(s, 0.0, user_space))
            .transpose()?
            .unwrap_or(0.0);
        let stops = self.parse_gradient_stops(el)?;
        let href = self.extract_local_href(el, "linearGradient");
        Ok(GradientDef::Linear { x1, y1, x2, y2, stops, href })
    }

    fn parse_radial_gradient(&mut self, el: &SvgEl) -> Result<GradientDef, SvgError> {
        let user_space = el.attr("gradientUnits") == Some("userSpaceOnUse");
        let cx = el
            .attr("cx")
            .map(|s| parse_gradient_coord(s, 0.5, user_space))
            .transpose()?
            .unwrap_or(0.5);
        let cy = el
            .attr("cy")
            .map(|s| parse_gradient_coord(s, 0.5, user_space))
            .transpose()?
            .unwrap_or(0.5);
        let r = el
            .attr("r")
            .map(|s| parse_gradient_coord(s, 0.5, user_space))
            .transpose()?
            .unwrap_or(0.5);
        let stops = self.parse_gradient_stops(el)?;
        let href = self.extract_local_href(el, "radialGradient");
        Ok(GradientDef::Radial { cx, cy, r, user_space, stops, href })
    }

    fn extract_local_href(&mut self, el: &SvgEl, tag: &str) -> Option<String> {
        let h = el.href()?.trim();
        if let Some(frag) = h.strip_prefix('#') {
            (!frag.is_empty()).then(|| frag.to_string())
        } else if is_external_url(h) {
            self.report.note_at(
                Kind::Inert,
                "external SVG href/xlink:href URL refused",
                || format!("<{tag}>"),
            );
            None
        } else {
            None
        }
    }

    fn resolve_gradient(&self, id: &str, bbox_user: [f64; 4]) -> Option<Fill> {
        let mut cur_id = id;
        let mut stops: Vec<GradientStop> = Vec::new();
        let first = self.gradients.get(id)?.clone();
        for _ in 0..MAX_INHERIT_DEPTH {
            let Some(g) = self.gradients.get(cur_id) else {
                break;
            };
            let (st, next) = match g {
                GradientDef::Linear { stops: s, href, .. }
                | GradientDef::Radial { stops: s, href, .. } => (s, href.as_deref()),
            };
            if stops.is_empty() && !st.is_empty() {
                stops = st.clone();
                break;
            }
            if let Some(n) = next {
                cur_id = n;
            } else {
                break;
            }
        }
        if stops.is_empty() {
            return None;
        }
        match first {
            GradientDef::Linear { x1, y1, x2, y2, .. } => {
                let dx = x2 - x1;
                // Convert SVG Y-down delta to Visio Y-up delta.
                let dy = -(y2 - y1);
                let angle_deg = if dx.hypot(dy) < 1e-9 {
                    0.0
                } else {
                    dy.atan2(dx).to_degrees().rem_euclid(360.0)
                };
                Some(Fill::Linear { stops, angle_deg })
            }
            GradientDef::Radial { cx, cy, r, user_space, .. } => {
                let (fcx, fcy, fr) = if user_space {
                    let bw = (bbox_user[2] - bbox_user[0]).abs().max(1e-6);
                    let bh = (bbox_user[3] - bbox_user[1]).abs().max(1e-6);
                    let nx = ((cx - bbox_user[0]) / bw).clamp(-2.0, 3.0);
                    let ny = (1.0 - (cy - bbox_user[1]) / bh).clamp(-2.0, 3.0);
                    let nr = (r / bw.max(bh)).clamp(0.01, 4.0);
                    (nx, ny, nr)
                } else {
                    (cx.clamp(-2.0, 3.0), (1.0 - cy).clamp(-2.0, 3.0), r.clamp(0.01, 4.0))
                };
                Some(Fill::Radial { stops, cx: fcx, cy: fcy, radius: fr })
            }
        }
    }

    fn merge_style(&mut self, el: &SvgEl, parent: &InheritedStyle) -> Result<InheritedStyle, SvgError> {
        let mut st = parent.clone();
        // Group opacity multiplies down cleanly onto leaves.
        // We collect presentation attributes first, then inline `style="..."` which overrides them.
        let mut props: Vec<(String, String)> = Vec::new();
        for a in &el.attrs {
            let key = a.local.to_ascii_lowercase();
            if key.starts_with("on") && key.len() > 2 {
                self.report.note_at(
                    Kind::Inert,
                    "SVG script event handler attribute stripped",
                    || format!("{key} on <{}>", el.local),
                );
                continue;
            }
            if key == "filter" {
                self.report.note_at(
                    Kind::Dropped,
                    "SVG filter attribute dropped",
                    || format!("<{}>", el.local),
                );
                continue;
            }
            if key != "style" {
                props.push((key, a.val.clone()));
            }
        }
        if let Some(inline) = el.attr("style") {
            for (k, v) in parse_inline_style(inline) {
                if k == "filter" {
                    self.report.note_at(
                        Kind::Dropped,
                        "SVG CSS filter property dropped",
                        || format!("<{}>", el.local),
                    );
                    continue;
                }
                props.push((k, v));
            }
        }

        let mut dash_offset_user: Option<f64> = None;
        for (k, v) in props {
            let vt = v.trim();
            if vt.eq_ignore_ascii_case("inherit") {
                continue;
            }
            match k.as_str() {
                "color" => {
                    if let Some(c) = parse_color(vt) {
                        st.color = c;
                    }
                }
                "fill" => {
                    if vt.eq_ignore_ascii_case("none") {
                        st.fill = PaintRef::None;
                    } else if vt.eq_ignore_ascii_case("currentcolor") {
                        st.fill = PaintRef::Solid(st.color);
                    } else if let Some((is_local, target)) = parse_css_url(vt) {
                        if is_local && !target.is_empty() {
                            st.fill = PaintRef::Url(target);
                        } else {
                            self.report.note_at(
                                Kind::Inert,
                                "external SVG paint server URL refused",
                                || format!("fill on <{}>", el.local),
                            );
                            st.fill = PaintRef::None;
                        }
                    } else if let Some(c) = parse_color(vt) {
                        st.fill = PaintRef::Solid(c);
                    }
                }
                "fill-opacity" => {
                    st.fill_opacity = parse_opacity(vt)?;
                }
                "fill-rule" => {
                    st.fill_rule_evenodd = vt.eq_ignore_ascii_case("evenodd");
                }
                "stroke" => {
                    if vt.eq_ignore_ascii_case("none") {
                        st.stroke = PaintRef::None;
                    } else if vt.eq_ignore_ascii_case("currentcolor") {
                        st.stroke = PaintRef::Solid(st.color);
                    } else if let Some((is_local, target)) = parse_css_url(vt) {
                        if is_local && !target.is_empty() {
                            st.stroke = PaintRef::Url(target);
                        } else {
                            self.report.note_at(
                                Kind::Inert,
                                "external SVG paint server URL refused",
                                || format!("stroke on <{}>", el.local),
                            );
                            st.stroke = PaintRef::None;
                        }
                    } else if let Some(c) = parse_color(vt) {
                        st.stroke = PaintRef::Solid(c);
                    }
                }
                "stroke-opacity" => {
                    st.stroke_opacity = parse_opacity(vt)?;
                }
                "stroke-width" => {
                    let w = parse_length_user(vt, self.user_unit_in, self.vb[2])
                        .map_err(SvgError::Bad)?;
                    if w < 0.0 {
                        return Err(SvgError::Bad("negative stroke-width".into()));
                    }
                    st.stroke_width_user = w;
                }
                "stroke-linecap" => {
                    st.stroke_cap = match vt.to_ascii_lowercase().as_str() {
                        "round" => LineCap::Round,
                        "square" => LineCap::Square,
                        _ => LineCap::Butt,
                    };
                }
                "stroke-linejoin" => {
                    st.stroke_join = match vt.to_ascii_lowercase().as_str() {
                        "round" => LineJoin::Round,
                        "bevel" => LineJoin::Bevel,
                        _ => LineJoin::Miter,
                    };
                }
                "stroke-miterlimit" => {
                    let m = parse_coord(vt, "stroke-miterlimit").map_err(SvgError::Bad)?;
                    if m >= 1.0 {
                        st.stroke_miter = m.min(100.0);
                    }
                }
                "stroke-dasharray" => {
                    let scale_pt = self.user_unit_in * PT_PER_IN;
                    st.stroke_dash = parse_dasharray(vt, scale_pt)?;
                }
                "stroke-dashoffset" => {
                    let o = parse_length_user(vt, self.user_unit_in, self.vb[2])
                        .map_err(SvgError::Bad)?;
                    dash_offset_user = Some(o);
                }
                "opacity" => {
                    st.opacity = (st.opacity * parse_opacity(vt)?).clamp(0.0, 1.0);
                }
                "font-family" => {
                    let first = vt
                        .split(',')
                        .next()
                        .unwrap_or(vt)
                        .trim()
                        .trim_matches(['\'', '"']);
                    if !first.is_empty() {
                        st.font_family = truncate_str(first, MAX_NAME_BYTES);
                    }
                }
                "font-size" => {
                    let sz = parse_length_user(vt, self.user_unit_in, st.font_size_user)
                        .map_err(SvgError::Bad)?;
                    if sz > 0.0 {
                        st.font_size_user = sz;
                    }
                }
                "font-weight" => {
                    let l = vt.to_ascii_lowercase();
                    st.font_bold = l == "bold"
                        || l == "bolder"
                        || l.parse::<u32>().is_ok_and(|w| w >= 600);
                }
                "font-style" => {
                    let l = vt.to_ascii_lowercase();
                    st.font_italic = l == "italic" || l == "oblique";
                }
                "text-decoration" => {
                    let l = vt.to_ascii_lowercase();
                    st.font_underline = l.contains("underline");
                    st.font_strike = l.contains("line-through");
                }
                "text-anchor" => {
                    st.text_anchor = match vt.to_ascii_lowercase().as_str() {
                        "middle" => HAlign::Center,
                        "end" => HAlign::Right,
                        _ => HAlign::Left,
                    };
                }
                "marker-start" => {
                    st.marker_start = match parse_css_url(vt) {
                        Some((true, frag)) if !frag.is_empty() => Some(frag),
                        Some((false, _)) => {
                            self.report.note_at(
                                Kind::Inert,
                                "external SVG marker URL refused",
                                || format!("marker-start on <{}>", el.local),
                            );
                            None
                        }
                        _ => None,
                    };
                }
                "marker-end" => {
                    st.marker_end = match parse_css_url(vt) {
                        Some((true, frag)) if !frag.is_empty() => Some(frag),
                        Some((false, _)) => {
                            self.report.note_at(
                                Kind::Inert,
                                "external SVG marker URL refused",
                                || format!("marker-end on <{}>", el.local),
                            );
                            None
                        }
                        _ => None,
                    };
                }
                "display" => {
                    if vt.eq_ignore_ascii_case("none") {
                        st.display_none = true;
                    }
                }
                "visibility" => {
                    st.visibility_hidden = vt.eq_ignore_ascii_case("hidden")
                        || vt.eq_ignore_ascii_case("collapse");
                }
                _ => {}
            }
        }
        if let Some(off) = dash_offset_user {
            if let DashPattern::Custom(ref vals, _) = st.stroke_dash {
                let phase = (off * self.user_unit_in * PT_PER_IN).clamp(-10_000.0, 10_000.0);
                st.stroke_dash = DashPattern::Custom(vals.clone(), phase);
            }
        }
        Ok(st)
    }

    fn build_shape_style(
        &mut self,
        st: &InheritedStyle,
        xf_user: &Affine2D,
        bbox_user: [f64; 4],
        is_line: bool,
    ) -> ShapeStyle {
        let fill = if is_line {
            Fill::None
        } else {
            match &st.fill {
                PaintRef::None => Fill::None,
                PaintRef::Solid(c) => Fill::Solid(Color::Rgba(apply_opacity(*c, st.fill_opacity))),
                PaintRef::Url(id) => self
                    .resolve_gradient(id, bbox_user)
                    .unwrap_or(Fill::None),
            }
        };

        let scale_user = (xf_user[0].hypot(xf_user[1]) + xf_user[2].hypot(xf_user[3])) * 0.5;
        let sx = self.user_to_page_in[0].abs();
        let sy = self.user_to_page_in[3].abs();
        let width_pt = (st.stroke_width_user * scale_user * ((sx + sy) * 0.5) * PT_PER_IN)
            .clamp(0.0, 1_000.0);

        let stroke = match &st.stroke {
            PaintRef::None => Stroke::none(),
            PaintRef::Solid(c) if width_pt > 0.0 => Stroke {
                color: Some(Color::Rgba(apply_opacity(*c, st.stroke_opacity))),
                width_pt,
                cap: st.stroke_cap,
                join: st.stroke_join,
                miter_limit: st.stroke_miter,
                dash: st.stroke_dash.clone(),
                begin_arrow: st
                    .marker_start
                    .as_deref()
                    .and_then(|id| self.markers.get(id).copied())
                    .unwrap_or(0),
                end_arrow: st
                    .marker_end
                    .as_deref()
                    .and_then(|id| self.markers.get(id).copied())
                    .unwrap_or(0),
                ..Default::default()
            },
            PaintRef::Url(id) if width_pt > 0.0 => {
                // Approximate gradient strokes with their first stop color.
                let first_col = self
                    .resolve_gradient(id, bbox_user)
                    .and_then(|f| match f {
                        Fill::Linear { stops, .. } | Fill::Radial { stops, .. } => {
                            stops.first().map(|s| s.color)
                        }
                        _ => None,
                    });
                if let Some(col) = first_col {
                    self.report.note(
                        Kind::Approximate,
                        "SVG gradient strokes drawn using their first stop color",
                    );
                    Stroke {
                        color: Some(col),
                        width_pt,
                        cap: st.stroke_cap,
                        join: st.stroke_join,
                        miter_limit: st.stroke_miter,
                        dash: st.stroke_dash.clone(),
                        ..Default::default()
                    }
                } else {
                    Stroke::none()
                }
            }
            _ => Stroke::none(),
        };

        ShapeStyle {
            fill: Some(fill),
            stroke: Some(stroke),
            opacity: (st.opacity < 0.999).then_some(st.opacity),
            ..Default::default()
        }
    }

    fn emit_path_shape(
        &mut self,
        name: Option<&str>,
        cmds_user: &[SvgCmd],
        xf_user: &Affine2D,
        st: &InheritedStyle,
        is_line: bool,
    ) -> Result<(), SvgError> {
        if cmds_user.is_empty() || st.display_none || st.visibility_hidden {
            return Ok(());
        }
        if self.shapes_added >= MAX_SHAPES_PER_PAGE {
            return Err(SvgError::Limit("SVG exceeds MAX_SHAPES_PER_PAGE".into()));
        }

        // Compute user-space bbox for gradient resolution.
        let (_, user_bb) = transform_cmds(cmds_user, &IDENTITY).map_err(SvgError::Bad)?;
        let bbox_user = user_bb.unwrap_or([0.0, 0.0, 1.0, 1.0]);

        let total_xf = mul(&self.user_to_page_in, xf_user);
        let (cmds_page, page_bb) = transform_cmds(cmds_user, &total_xf).map_err(SvgError::Bad)?;
        let Some([min_x, min_y, max_x, max_y]) = page_bb else {
            return Ok(());
        };

        let has_cubic = cmds_page.iter().any(|c| matches!(c, SvgCmd::CubicTo(..)));
        let raw_w = (max_x - min_x).abs();
        let raw_h = (max_y - min_y).abs();
        let w = if has_cubic { raw_w.max(1e-3) } else { raw_w };
        let h = if has_cubic { raw_h.max(1e-3) } else { raw_h };

        let shape_style = self.build_shape_style(st, xf_user, bbox_user, is_line);
        let no_fill = is_line || matches!(shape_style.fill, Some(Fill::None) | None);
        let no_line = shape_style
            .stroke
            .as_ref()
            .is_none_or(|s| s.color.is_none() || s.width_pt <= 0.0);
        if no_fill && no_line {
            return Ok(());
        }

        let geom = cmds_to_geom_section(&cmds_page, min_x, min_y, w, h, no_fill, no_line);
        if geom.rows.len() > MAX_GEOM_ROWS {
            return Err(SvgError::Limit("SVG path exceeds MAX_GEOM_ROWS".into()));
        }

        let id = self.doc.alloc_id();
        let mut sh = Shape::new_rect(id, min_x, min_y, w, h);
        if let Some(n) = name.filter(|s| !s.is_empty()) {
            sh.name = truncate_str(n, MAX_NAME_BYTES);
        }
        sh.geoms = vec![geom];
        sh.style = shape_style;
        if is_line {
            sh.is_1d = true;
            if let (Some(SvgCmd::MoveTo(x0, y0)), Some(SvgCmd::LineTo(x1, y1))) =
                (cmds_page.first().copied(), cmds_page.last().copied())
            {
                sh.line_1d = Some(Line1D {
                    begin_x: x0,
                    begin_y: y0,
                    end_x: x1,
                    end_y: y1,
                    obj_type: 0,
                    route_style: 2,
                    route_ext: 1,
                    ..Default::default()
                });
            }
            sh.connection_points.clear();
        }
        if let Some(page) = self.doc.pages.first_mut() {
            page.add_shape(sh);
            self.shapes_added += 1;
        }
        Ok(())
    }

    fn emit_text_shape(
        &mut self,
        el: &SvgEl,
        xf_user: &Affine2D,
        st: &InheritedStyle,
    ) -> Result<(), SvgError> {
        if st.display_none || st.visibility_hidden {
            return Ok(());
        }
        if self.shapes_added >= MAX_SHAPES_PER_PAGE {
            return Err(SvgError::Limit("SVG exceeds MAX_SHAPES_PER_PAGE".into()));
        }
        let x = el
            .attr("x")
            .and_then(|v| v.split_whitespace().next())
            .map(|v| parse_length_user(v, self.user_unit_in, self.vb[2]))
            .transpose()
            .map_err(SvgError::Bad)?
            .unwrap_or(0.0);
        let y = el
            .attr("y")
            .and_then(|v| v.split_whitespace().next())
            .map(|v| parse_length_user(v, self.user_unit_in, self.vb[3]))
            .transpose()
            .map_err(SvgError::Bad)?
            .unwrap_or(0.0);

        let mut runs = Vec::new();
        let mut char_styles = Vec::new();
        let mut total_text = 0usize;
        self.collect_text_runs(el, st, xf_user, &mut runs, &mut char_styles, &mut total_text, 0)?;
        if runs.is_empty() {
            return Ok(());
        }

        let total_xf = mul(&self.user_to_page_in, xf_user);
        let (px, py) = apply(&total_xf, x, y);
        let px = check_coord(px, "text x").map_err(SvgError::Bad)?;
        let py = check_coord(py, "text y").map_err(SvgError::Bad)?;

        let scale_user = (xf_user[0].hypot(xf_user[1]) + xf_user[2].hypot(xf_user[3])) * 0.5;
        let sy_in = self.user_to_page_in[3].abs();
        let font_h_in = (st.font_size_user * scale_user * sy_in).clamp(0.05, 20.0);
        let char_count = runs.iter().map(|r| r.text.chars().count()).sum::<usize>().max(1);
        let est_w_in = (char_count as f64 * font_h_in * 0.65).clamp(0.25, self.page_w_in.max(4.0));
        let est_h_in = (font_h_in * 1.4).max(0.2);

        let left_x = match st.text_anchor {
            HAlign::Center => px - est_w_in * 0.5,
            HAlign::Right => px - est_w_in,
            _ => px,
        };
        // SVG text `y` is baseline; place box slightly below baseline up to cap height.
        let bottom_y = py - font_h_in * 0.25;

        let id = self.doc.alloc_id();
        let mut sh = Shape::new_rect(id, left_x, bottom_y, est_w_in, est_h_in);
        if let Some(n) = el.attr("id").filter(|s| !s.is_empty()) {
            sh.name = truncate_str(n, MAX_NAME_BYTES);
        }
        sh.geoms = vec![GeomSection {
            no_fill: true,
            no_line: true,
            ..GeomSection::unit_rect()
        }];
        sh.style = ShapeStyle {
            fill: Some(Fill::None),
            stroke: Some(Stroke::none()),
            opacity: (st.opacity < 0.999).then_some(st.opacity),
            v_align: Some(VAlign::Middle),
            ..Default::default()
        };
        sh.text = ShapeText {
            runs,
            char_styles,
            para_styles: vec![ParaStyle {
                ix: 0,
                align: st.text_anchor,
                ..Default::default()
            }],
            tabs: Vec::new(),
            fields: Vec::new(),
            xform: None,
        };
        if let Some(page) = self.doc.pages.first_mut() {
            page.add_shape(sh);
            self.shapes_added += 1;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_text_runs(
        &mut self,
        el: &SvgEl,
        parent_st: &InheritedStyle,
        xf_user: &Affine2D,
        runs: &mut Vec<TextRun>,
        char_styles: &mut Vec<CharStyle>,
        total_text: &mut usize,
        depth: usize,
    ) -> Result<(), SvgError> {
        if depth > MAX_XML_DEPTH {
            return Err(SvgError::Limit("SVG text nesting depth exceeded".into()));
        }
        if depth > 0 {
            self.expanded_nodes += 1;
            if self.expanded_nodes > MAX_EXPANDED_NODES {
                return Err(SvgError::Limit(format!(
                    "SVG expanded node count exceeds {MAX_EXPANDED_NODES} limit"
                )));
            }
        }
        let st = self.merge_style(el, parent_st)?;
        let scale_user = (xf_user[0].hypot(xf_user[1]) + xf_user[2].hypot(xf_user[3])) * 0.5;
        let sx = self.user_to_page_in[0].abs();
        let sy = self.user_to_page_in[3].abs();
        let size_pt = (st.font_size_user * scale_user * ((sx + sy) * 0.5) * PT_PER_IN)
            .clamp(1.0, 1_000.0);
        let fill_col = match &st.fill {
            PaintRef::Solid(c) => Color::Rgba(apply_opacity(*c, st.fill_opacity)),
            _ => Color::Rgba(st.color),
        };
        let candidate = CharStyle {
            ix: 0,
            font: st.font_family.clone(),
            size_pt,
            color: fill_col,
            bold: st.font_bold,
            italic: st.font_italic,
            underline: st.font_underline,
            strike: st.font_strike,
        };
        let char_ix = if let Some(existing) = char_styles.iter().find(|c| {
            c.font == candidate.font
                && (c.size_pt - candidate.size_pt).abs() < 1e-6
                && c.color == candidate.color
                && c.bold == candidate.bold
                && c.italic == candidate.italic
                && c.underline == candidate.underline
                && c.strike == candidate.strike
        }) {
            existing.ix
        } else if char_styles.len() < MAX_TEXT_STYLES {
            let ix = char_styles.len() as u32;
            char_styles.push(CharStyle { ix, ..candidate });
            ix
        } else {
            self.report.note(
                Kind::Approximate,
                "SVG text character styles beyond 4,096 reused",
            );
            char_styles.last().map_or(0, |c| c.ix)
        };

        for node in &el.kids {
            match node {
                SvgNode::Text(t) => {
                    let cleaned = collapse_svg_ws(t);
                    if cleaned.is_empty() {
                        continue;
                    }
                    *total_text = total_text.saturating_add(cleaned.len());
                    if *total_text > MAX_TEXT_PER_SHAPE {
                        return Err(SvgError::Limit("SVG text exceeds MAX_TEXT_PER_SHAPE".into()));
                    }
                    if runs.len() >= MAX_TEXT_RUNS {
                        return Err(SvgError::Limit("SVG text runs exceed wire limit".into()));
                    }
                    runs.push(TextRun {
                        text: cleaned,
                        char_ix,
                        para_ix: 0,
                        field_ix: None,
                    });
                }
                SvgNode::El(child) => {
                    if child.local == "a" {
                        if let Some(h) = child.href() {
                            if is_external_url(h) {
                                self.report.note_at(
                                    Kind::Inert,
                                    "SVG <a> external hyperlink kept inert",
                                    || truncate_str(h, 64),
                                );
                            }
                        }
                    }
                    if child.local == "tspan" || child.local == "a" {
                        self.collect_text_runs(
                            child,
                            &st,
                            xf_user,
                            runs,
                            char_styles,
                            total_text,
                            depth + 1,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    fn walk(
        &mut self,
        el: &'a SvgEl,
        parent_xf: &Affine2D,
        parent_st: &InheritedStyle,
        use_depth: usize,
        node_depth: usize,
    ) -> Result<(), SvgError> {
        if node_depth > MAX_XML_DEPTH {
            return Err(SvgError::Limit("SVG nesting depth exceeded".into()));
        }
        self.expanded_nodes += 1;
        if self.expanded_nodes > MAX_EXPANDED_NODES {
            return Err(SvgError::Limit(format!(
                "SVG expanded node count exceeds {MAX_EXPANDED_NODES} limit"
            )));
        }

        // Active/unsupported elements already reported once in `index_tree`; skip cleanly without double-counting.
        match el.local.as_str() {
            "script" | "foreignObject" | "filter" => {
                return Ok(());
            }
            "defs" | "metadata" | "title" | "desc" | "style" | "linearGradient"
            | "radialGradient" | "marker" | "clipPath" | "mask" | "pattern" | "symbol" => {
                if el.local == "title" && self.doc.title == "Untitled Diagram" {
                    let t = el.text_bounded(MAX_NAME_BYTES).trim().to_string();
                    if !t.is_empty() {
                        self.doc.title = t;
                    }
                }
                return Ok(());
            }
            _ => {}
        }

        let st = self.merge_style(el, parent_st)?;
        if st.display_none {
            return Ok(());
        }

        let local_xf = match el.attr("transform") {
            Some(tf) => parse_transform(tf).map_err(SvgError::Bad)?,
            None => IDENTITY,
        };
        let xf = mul(parent_xf, &local_xf);
        for v in xf {
            check_coord(v, "composed SVG transform").map_err(SvgError::Bad)?;
        }

        match el.local.as_str() {
            "svg" | "g" => {
                for child in el.els() {
                    self.walk(child, &xf, &st, use_depth, node_depth + 1)?;
                }
            }
            "a" => {
                if let Some(h) = el.href() {
                    if is_external_url(h) {
                        self.report.note_at(
                            Kind::Inert,
                            "SVG <a> external hyperlink kept inert",
                            || truncate_str(h, 64),
                        );
                    }
                }
                for child in el.els() {
                    self.walk(child, &xf, &st, use_depth, node_depth + 1)?;
                }
            }
            "image" => {
                if let Some(h) = el.href() {
                    if is_external_url(h) {
                        self.report.note_at(
                            Kind::Dropped,
                            "SVG external <image> href dropped",
                            || truncate_str(h, 64),
                        );
                    }
                }
            }
            "use" => {
                if use_depth >= MAX_USE_DEPTH {
                    return Err(SvgError::Limit(format!(
                        "SVG <use> nesting depth exceeds {MAX_USE_DEPTH}"
                    )));
                }
                let Some(href) = el.href().map(str::trim) else {
                    return Ok(());
                };
                let Some(target_id) = href.strip_prefix('#') else {
                    self.report.note_at(
                        Kind::Inert,
                        "external SVG <use> href refused",
                        || truncate_str(href, 64),
                    );
                    return Ok(());
                };
                if target_id.is_empty() {
                    return Ok(());
                }
                if self.use_stack.iter().any(|s| s == target_id) {
                    return Err(SvgError::Limit(format!(
                        "cyclic SVG <use> reference '#{target_id}'"
                    )));
                }
                let Some(&target) = self.id_map.get(target_id) else {
                    self.report.note_at(
                        Kind::Dropped,
                        "SVG <use> target id not found",
                        || format!("#{target_id}"),
                    );
                    return Ok(());
                };
                let ux = el
                    .attr("x")
                    .map(|v| parse_length_user(v, self.user_unit_in, self.vb[2]))
                    .transpose()
                    .map_err(SvgError::Bad)?
                    .unwrap_or(0.0);
                let uy = el
                    .attr("y")
                    .map(|v| parse_length_user(v, self.user_unit_in, self.vb[3]))
                    .transpose()
                    .map_err(SvgError::Bad)?
                    .unwrap_or(0.0);
                let use_xf = mul(&xf, &[1.0, 0.0, 0.0, 1.0, ux, uy]);
                self.use_stack.push(target_id.to_string());
                let res = if target.local == "symbol" {
                    // Render `<symbol>` children directly.
                    let mut r = Ok(());
                    for child in target.els() {
                        if let Err(e) = self.walk(child, &use_xf, &st, use_depth + 1, node_depth + 1) {
                            r = Err(e);
                            break;
                        }
                    }
                    r
                } else {
                    self.walk(target, &use_xf, &st, use_depth + 1, node_depth + 1)
                };
                self.use_stack.pop();
                res?;
            }
            "rect" => {
                let x = el
                    .attr("x")
                    .map(|v| parse_length_user(v, self.user_unit_in, self.vb[2]))
                    .transpose()
                    .map_err(SvgError::Bad)?
                    .unwrap_or(0.0);
                let y = el
                    .attr("y")
                    .map(|v| parse_length_user(v, self.user_unit_in, self.vb[3]))
                    .transpose()
                    .map_err(SvgError::Bad)?
                    .unwrap_or(0.0);
                let w = el
                    .attr("width")
                    .map(|v| parse_length_user(v, self.user_unit_in, self.vb[2]))
                    .transpose()
                    .map_err(SvgError::Bad)?
                    .unwrap_or(0.0);
                let h = el
                    .attr("height")
                    .map(|v| parse_length_user(v, self.user_unit_in, self.vb[3]))
                    .transpose()
                    .map_err(SvgError::Bad)?
                    .unwrap_or(0.0);
                if w < 0.0 || h < 0.0 {
                    return Err(SvgError::Bad("negative rect dimension".into()));
                }
                if w > 0.0 && h > 0.0 {
                    let rx_opt = el
                        .attr("rx")
                        .map(|v| parse_length_user(v, self.user_unit_in, self.vb[2]))
                        .transpose()
                        .map_err(SvgError::Bad)?;
                    let ry_opt = el
                        .attr("ry")
                        .map(|v| parse_length_user(v, self.user_unit_in, self.vb[3]))
                        .transpose()
                        .map_err(SvgError::Bad)?;
                    let rx = rx_opt.or(ry_opt).unwrap_or(0.0);
                    let ry = ry_opt.or(rx_opt).unwrap_or(0.0);
                    let cmds = rect_cmds(x, y, w, h, rx, ry);
                    self.emit_path_shape(el.attr("id"), &cmds, &xf, &st, false)?;
                }
            }
            "circle" => {
                let cx = el
                    .attr("cx")
                    .map(|v| parse_length_user(v, self.user_unit_in, self.vb[2]))
                    .transpose()
                    .map_err(SvgError::Bad)?
                    .unwrap_or(0.0);
                let cy = el
                    .attr("cy")
                    .map(|v| parse_length_user(v, self.user_unit_in, self.vb[3]))
                    .transpose()
                    .map_err(SvgError::Bad)?
                    .unwrap_or(0.0);
                let r = el
                    .attr("r")
                    .map(|v| parse_length_user(v, self.user_unit_in, self.vb[2]))
                    .transpose()
                    .map_err(SvgError::Bad)?
                    .unwrap_or(0.0);
                if r < 0.0 {
                    return Err(SvgError::Bad("negative circle radius".into()));
                }
                if r > 0.0 {
                    let cmds = ellipse_cmds(cx, cy, r, r);
                    self.emit_path_shape(el.attr("id"), &cmds, &xf, &st, false)?;
                }
            }
            "ellipse" => {
                let cx = el
                    .attr("cx")
                    .map(|v| parse_length_user(v, self.user_unit_in, self.vb[2]))
                    .transpose()
                    .map_err(SvgError::Bad)?
                    .unwrap_or(0.0);
                let cy = el
                    .attr("cy")
                    .map(|v| parse_length_user(v, self.user_unit_in, self.vb[3]))
                    .transpose()
                    .map_err(SvgError::Bad)?
                    .unwrap_or(0.0);
                let rx = el
                    .attr("rx")
                    .map(|v| parse_length_user(v, self.user_unit_in, self.vb[2]))
                    .transpose()
                    .map_err(SvgError::Bad)?
                    .unwrap_or(0.0);
                let ry = el
                    .attr("ry")
                    .map(|v| parse_length_user(v, self.user_unit_in, self.vb[3]))
                    .transpose()
                    .map_err(SvgError::Bad)?
                    .unwrap_or(0.0);
                if rx < 0.0 || ry < 0.0 {
                    return Err(SvgError::Bad("negative ellipse radius".into()));
                }
                if rx > 0.0 && ry > 0.0 {
                    let cmds = ellipse_cmds(cx, cy, rx, ry);
                    self.emit_path_shape(el.attr("id"), &cmds, &xf, &st, false)?;
                }
            }
            "line" => {
                let x1 = el
                    .attr("x1")
                    .map(|v| parse_length_user(v, self.user_unit_in, self.vb[2]))
                    .transpose()
                    .map_err(SvgError::Bad)?
                    .unwrap_or(0.0);
                let y1 = el
                    .attr("y1")
                    .map(|v| parse_length_user(v, self.user_unit_in, self.vb[3]))
                    .transpose()
                    .map_err(SvgError::Bad)?
                    .unwrap_or(0.0);
                let x2 = el
                    .attr("x2")
                    .map(|v| parse_length_user(v, self.user_unit_in, self.vb[2]))
                    .transpose()
                    .map_err(SvgError::Bad)?
                    .unwrap_or(0.0);
                let y2 = el
                    .attr("y2")
                    .map(|v| parse_length_user(v, self.user_unit_in, self.vb[3]))
                    .transpose()
                    .map_err(SvgError::Bad)?
                    .unwrap_or(0.0);
                let cmds = vec![SvgCmd::MoveTo(x1, y1), SvgCmd::LineTo(x2, y2)];
                self.emit_path_shape(el.attr("id"), &cmds, &xf, &st, true)?;
            }
            "polyline" | "polygon" => {
                let Some(pts_str) = el.attr("points") else {
                    return Ok(());
                };
                let pts = parse_points(pts_str, MAX_GEOM_ROWS).map_err(SvgError::Bad)?;
                if pts.len() >= 2 {
                    let mut cmds = Vec::with_capacity(pts.len() + 1);
                    cmds.push(SvgCmd::MoveTo(pts[0].0, pts[0].1));
                    for &(px, py) in &pts[1..] {
                        cmds.push(SvgCmd::LineTo(px, py));
                    }
                    if el.local == "polygon" {
                        cmds.push(SvgCmd::Close);
                    }
                    let is_line = el.local == "polyline" && matches!(st.fill, PaintRef::None);
                    self.emit_path_shape(el.attr("id"), &cmds, &xf, &st, is_line)?;
                }
            }
            "path" => {
                let Some(d) = el.attr("d") else {
                    return Ok(());
                };
                let cmds = parse_path_d(d, MAX_GEOM_ROWS).map_err(SvgError::Bad)?;
                self.emit_path_shape(el.attr("id"), &cmds, &xf, &st, false)?;
            }
            "text" => {
                self.emit_text_shape(el, &xf, &st)?;
            }
            _ => {
                // Unknown SVG element: walk children conservatively if any, note once.
                for child in el.els() {
                    self.walk(child, &xf, &st, use_depth, node_depth + 1)?;
                }
            }
        }
        Ok(())
    }
}

fn collapse_svg_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for c in s.chars() {
        if c == '\r' || c == '\n' || c == '\t' || c == ' ' {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(c);
            prev_ws = false;
        }
    }
    out.trim().to_string()
}

fn parse_viewbox(s: &str) -> Result<[f64; 4], SvgError> {
    let mut cur = NumCursor::new(s);
    let mut nums = Vec::with_capacity(4);
    while let Some(v) = cur.next_number().map_err(SvgError::Bad)? {
        nums.push(check_coord(v, "viewBox").map_err(SvgError::Bad)?);
        if nums.len() > 4 {
            return Err(SvgError::Bad("viewBox has more than 4 numbers".into()));
        }
    }
    if nums.len() != 4 || nums[2] < 1e-6 || nums[3] < 1e-6 {
        return Err(SvgError::Bad("invalid or degenerate viewBox".into()));
    }
    Ok([nums[0], nums[1], nums[2], nums[3]])
}

/// Parses an SVG 1.1 document into an [`officina_diagram::Diagram`] and structured [`Loaded`] report.
pub fn read(data: &[u8]) -> Result<(Diagram, Loaded), SvgError> {
    let root = parse_svg_xml(data)?;
    if root.local != "svg" {
        return Err(SvgError::Bad(format!(
            "expected <svg> root element, found <{}>",
            root.local
        )));
    }

    let vb_opt = root.attr("viewBox").map(parse_viewbox).transpose()?;
    let w_in_opt = root
        .attr("width")
        .map(|s| parse_length_in(s, 1.0 / 96.0))
        .transpose()
        .map_err(SvgError::Bad)?
        .flatten();
    let h_in_opt = root
        .attr("height")
        .map(|s| parse_length_in(s, 1.0 / 96.0))
        .transpose()
        .map_err(SvgError::Bad)?
        .flatten();

    if w_in_opt.is_some_and(|v| v < 1e-6) || h_in_opt.is_some_and(|v| v < 1e-6) {
        return Err(SvgError::Bad("SVG width/height must be positive".into()));
    }

    let (page_w_in, page_h_in, vb) = match (w_in_opt, h_in_opt, vb_opt) {
        (Some(w), Some(h), Some(v)) => (w, h, v),
        (Some(w), Some(h), None) => (w, h, [0.0, 0.0, w * 96.0, h * 96.0]),
        (Some(w), None, Some(v)) => (w, w * v[3] / v[2], v),
        (None, Some(h), Some(v)) => (h * v[2] / v[3], h, v),
        (None, None, Some(v)) => (v[2] / 96.0, v[3] / 96.0, v),
        (Some(w), None, None) => (w, 150.0 / 96.0, [0.0, 0.0, w * 96.0, 150.0]),
        (None, Some(h), None) => (300.0 / 96.0, h, [0.0, 0.0, 300.0, h * 96.0]),
        (None, None, None) => (300.0 / 96.0, 150.0 / 96.0, [0.0, 0.0, 300.0, 150.0]),
    };

    let page_w_in = check_coord(page_w_in, "page width").map_err(SvgError::Bad)?.clamp(0.1, 10_000.0);
    let page_h_in = check_coord(page_h_in, "page height").map_err(SvgError::Bad)?.clamp(0.1, 10_000.0);
    let sx = check_coord(page_w_in / vb[2], "viewBox scale x").map_err(SvgError::Bad)?;
    let sy = check_coord(page_h_in / vb[3], "viewBox scale y").map_err(SvgError::Bad)?;
    let user_unit_in = check_coord((sx + sy) * 0.5, "user unit").map_err(SvgError::Bad)?;
    let tx = check_coord(-vb[0] * sx, "viewBox tx").map_err(SvgError::Bad)?;
    let ty = check_coord(page_h_in + vb[1] * sy, "viewBox ty").map_err(SvgError::Bad)?;
    let user_to_page_in: Affine2D = [sx, 0.0, 0.0, -sy, tx, ty];

    let mut doc = Diagram::new();
    if let Some(page) = doc.pages.first_mut() {
        page.name = "SVG".into();
        page.width_in = page_w_in;
        page.height_in = page_h_in;
    }

    let mut conv = SvgConverter {
        doc,
        report: Report::default(),
        id_map: HashMap::new(),
        gradients: HashMap::new(),
        markers: HashMap::new(),
        vb,
        page_w_in,
        user_unit_in,
        user_to_page_in,
        expanded_nodes: 0,
        use_stack: Vec::new(),
        shapes_added: 0,
    };

    conv.index_tree(&root, 0)?;
    let base_style = InheritedStyle::default();
    conv.walk(&root, &IDENTITY, &base_style, 0, 0)?;

    let loaded = Loaded {
        report: conv.report,
        pages: conv.doc.pages.len() as u64,
        shapes: conv.shapes_added as u64,
        expanded_nodes: conv.expanded_nodes as u64,
    };
    Ok((conv.doc, loaded))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_shapes_gradients_paths_text_and_transforms() {
        let svg = br##"<?xml version="1.0" encoding="UTF-8"?>
<svg xmlns="http://www.w3.org/2000/svg" width="720pt" height="360pt" viewBox="0 0 720 360">
  <title>Test Diagram</title>
  <defs>
    <linearGradient id="g1" x1="0%" y1="0%" x2="100%" y2="0%">
      <stop offset="0%" stop-color="#ff0000"/>
      <stop offset="100%" stop-color="#0000ff"/>
    </linearGradient>
    <radialGradient id="g2" cx="50%" cy="50%" r="50%">
      <stop offset="0%" stop-color="#ffffff"/>
      <stop offset="100%" stop-color="#000000"/>
    </radialGradient>
    <marker id="arrow-end"><path d="M0 0 L10 5 L0 10 Z"/></marker>
    <g id="badge"><circle cx="10" cy="10" r="8" fill="#16a34a"/></g>
  </defs>
  <g transform="translate(72, 72)" opacity="0.8">
    <rect id="box1" x="0" y="0" width="144" height="72" rx="8" fill="url(#g1)" stroke="#111827" stroke-width="2" stroke-dasharray="4,2"/>
    <ellipse cx="240" cy="36" rx="36" ry="24" fill="url(#g2)"/>
    <line x1="0" y1="100" x2="144" y2="100" stroke="#2563eb" stroke-width="1.5" marker-end="url(#arrow-end)"/>
    <polyline points="0,120 36,140 72,120" fill="none" stroke="red"/>
    <polygon points="100,120 140,120 120,150" fill="gold"/>
    <path d="M200 100 L240 100 H260 V120 C260 130 250 140 240 140 S220 130 210 140 Q200 145 190 130 T170 130 A20 10 0 0 1 200 100 Z" fill="rgba(37,99,235,0.5)" stroke="#000"/>
    <text x="10" y="40" font-family="IBM Plex Sans" font-size="14" font-weight="bold" fill="#111827">Hello <tspan font-style="italic">SVG</tspan></text>
    <use href="#badge" x="300" y="10"/>
  </g>
</svg>"##;
        let (doc, loaded) = read(svg).unwrap();
        assert_eq!(doc.title, "Test Diagram");
        assert!((doc.pages[0].width_in - 10.0).abs() < 1e-3);
        assert!((doc.pages[0].height_in - 5.0).abs() < 1e-3);
        assert_eq!(loaded.shapes, 8);
        let box1 = doc.pages[0].shapes.iter().find(|s| s.name == "box1").unwrap();
        assert!(matches!(box1.style.fill, Some(Fill::Linear { .. })));
        assert!((box1.xform.width - 2.0).abs() < 1e-3);
        assert!((box1.xform.height - 1.0).abs() < 1e-3);
    }

    #[test]
    fn refuses_dtd_billion_laughs_and_strips_active_content() {
        let dtd = br#"<!DOCTYPE svg [<!ENTITY x "y">]><svg xmlns="http://www.w3.org/2000/svg"/>"#;
        assert!(read(dtd).is_err());

        // SVG <use> billion laughs (10^5 expanded nodes).
        let mut bomb = String::from(r#"<svg xmlns="http://www.w3.org/2000/svg"><defs><g id="g0"><rect width="1" height="1"/></g>"#);
        for level in 1..=5 {
            bomb.push_str(&format!(r#"<g id="g{level}">"#));
            for _ in 0..10 {
                bomb.push_str(&format!(r##"<use href="#g{}"/>"##, level - 1));
            }
            bomb.push_str("</g>");
        }
        bomb.push_str(r##"</defs><use href="#g5"/></svg>"##);
        assert!(read(bomb.as_bytes()).is_err());

        // Active / external content stripped & reported.
        let hostile = br#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="100" height="100" onload="alert(1)">
            <script>alert(1)</script>
            <foreignObject width="50" height="50"><div>hi</div></foreignObject>
            <filter id="f1"><feGaussianBlur stdDeviation="5"/></filter>
            <image xlink:href="https://evil.example/a.png" width="10" height="10"/>
            <use xlink:href="https://evil.example/x.svg#a"/>
            <rect width="10" height="10" filter="url(#f1)" fill="red"/>
        </svg>"#;
        let (doc, loaded) = read(hostile).unwrap();
        assert_eq!(doc.pages[0].shapes.len(), 1);
        let lines = loaded.report.lines();
        assert!(lines.iter().any(|l| l.contains("<script>")));
        assert!(lines.iter().any(|l| l.contains("<foreignObject>")));
        assert!(lines.iter().any(|l| l.contains("<filter>")));
        assert!(lines.iter().any(|l| l.contains("external")));
    }

    #[test]
    fn rejects_nan_and_huge_coords() {
        let nan_svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><rect x="NaN" y="0" width="10" height="10"/></svg>"#;
        assert!(read(nan_svg).is_err());
        let huge_svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><path d="M0 0 L1e308 0"/></svg>"#;
        assert!(read(huge_svg).is_err());
    }
}
