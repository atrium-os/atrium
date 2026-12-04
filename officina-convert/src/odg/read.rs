//! Hardened OpenDocument Drawing (`.odg`, ODF 1.3) reader (`docs/spec/officina-diagram.md` §4.1, §4.3, §9 D5).
//!
//! Runs exclusively under `feature = "read"` inside the sandboxed
//! `officina-convert` worker. Enforces every hostile-input ceiling in §4.3,
//! refuses XML DTDs (`Event::DocType`), rejects `NaN`/`Inf` and out-of-range
//! coordinates, validates picture paths against traversal, normalizes TIFF
//! pictures to PNG via `raster.rs`, and emits structured `Report` fidelity notes.

use std::collections::{HashMap, HashSet};
use std::fmt;

use officina_diagram::geom::{apply, shape_to_parent, IDENTITY};
use officina_diagram::hyperlinks::is_safe_external_url;
use officina_diagram::model::*;
use officina_diagram::units::{MM_PER_IN, PT_PER_IN};

use super::MIME_ODG;
use crate::odp::read::preset_of;
use crate::raster;
use crate::report::{Kind, Report};
use crate::svg::path::{
    check_coord, check_finite, cmds_to_geom_section, parse_color, parse_path_d, parse_points,
    transform_cmds, NumCursor, SvgCmd,
};
use crate::vsdx::starts_with_bullet;
use crate::xml::{self, El, Node};
use crate::zip::{Archive, ZipError};

/// Maximum uncompressed byte size of a single XML part inside an `.odg` package.
pub const MAX_XML_BYTES: u64 = 64 << 20;
/// Maximum uncompressed byte size of the `mimetype` entry.
const MAX_MIMETYPE_BYTES: u64 = 1024;
/// Wire-compatible text limits matching `officina-diagram/src/native.rs`.
const MAX_TEXT_RUNS: usize = 65_536;
const MAX_TEXT_STYLES: usize = 4_096;
/// Maximum valid ODF glue-point index accepted on `<draw:connector>`.
const MAX_GLUE_POINT: u32 = 4_096;

#[derive(Debug)]
pub enum OdgError {
    Zip(ZipError),
    Xml(String),
    Bad(String),
    Limit(String),
}

impl fmt::Display for OdgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OdgError::Zip(e) => write!(f, "{e}"),
            OdgError::Xml(e) => write!(f, "damaged ODG XML: {e}"),
            OdgError::Bad(e) => write!(f, "not an ODG drawing this can read: {e}"),
            OdgError::Limit(e) => write!(f, "ODG limit exceeded: {e}"),
        }
    }
}

impl std::error::Error for OdgError {}

impl From<ZipError> for OdgError {
    fn from(e: ZipError) -> Self {
        OdgError::Zip(e)
    }
}

/// Statistics and structured fidelity report returned alongside a read `.odg` diagram.
#[derive(Debug, Default)]
pub struct Loaded {
    pub report: Report,
    pub pages: u64,
    pub shapes: u64,
    pub media: u64,
}

fn read_xml_part(a: &Archive<'_>, name: &str) -> Result<Option<El>, OdgError> {
    let Some(e) = a.find(name) else {
        return Ok(None);
    };
    if e.size > MAX_XML_BYTES {
        return Err(OdgError::Limit(format!(
            "{name} exceeds {} MiB XML limit",
            MAX_XML_BYTES >> 20
        )));
    }
    let bytes = a.read(e)?;
    xml::parse(&bytes)
        .map(Some)
        .map_err(|err| OdgError::Xml(format!("{name}: {err}")))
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

/// Parses an ODF length (`cm`, `mm`, `in`, `pt`, `pc`, `px`, `twip`) into inches.
/// Rejects `NaN`, `Inf`, and out-of-range coordinates.
fn odf_len_in(s: &str) -> Result<f64, OdgError> {
    let s = s.trim();
    if s.is_empty() {
        return Err(OdgError::Bad("empty length".into()));
    }
    let split = s
        .find(|c: char| c.is_ascii_alphabetic() || c == '%')
        .unwrap_or(s.len());
    let num = s[..split].trim();
    let unit = s[split..].trim().to_ascii_lowercase();
    let v: f64 = num
        .parse::<f64>()
        .map_err(|_| OdgError::Bad(format!("invalid ODF length '{s}'")))?;
    let v = check_coord(v, "ODF length").map_err(OdgError::Bad)?;
    let factor = match unit.as_str() {
        "in" => 1.0,
        "cm" => 10.0 / MM_PER_IN,
        "mm" => 1.0 / MM_PER_IN,
        "pt" => 1.0 / PT_PER_IN,
        "pc" => 12.0 / PT_PER_IN,
        "px" | "" => 1.0 / 96.0,
        "twip" => 1.0 / 1440.0,
        _ => return Err(OdgError::Bad(format!("unsupported ODF length unit '{unit}'"))),
    };
    check_coord(v * factor, "ODF length in inches").map_err(OdgError::Bad)
}

fn opt_len_in(e: &El, attr: &str) -> Result<Option<f64>, OdgError> {
    e.attr(attr).map(odf_len_in).transpose()
}

fn odf_pct(s: &str) -> Result<f64, OdgError> {
    let v = s
        .trim()
        .strip_suffix('%')
        .ok_or_else(|| OdgError::Bad(format!("expected percent '{s}'")))?
        .trim()
        .parse::<f64>()
        .map_err(|_| OdgError::Bad(format!("invalid percent '{s}'")))?;
    check_finite(v, "percent").map_err(OdgError::Bad)
}

fn odf_angle_deg(s: &str) -> Result<f64, OdgError> {
    let t = s.trim();
    let deg = if let Some(d) = t.strip_suffix("deg") {
        d.trim().parse::<f64>()
    } else if let Some(r) = t.strip_suffix("rad") {
        r.trim().parse::<f64>().map(f64::to_degrees)
    } else if let Some(g) = t.strip_suffix("grad") {
        g.trim().parse::<f64>().map(|x| x * 0.9)
    } else {
        // Bare integer/number in ODF draw:angle is tenths of a degree.
        t.parse::<f64>().map(|x| x / 10.0)
    }
    .map_err(|_| OdgError::Bad(format!("invalid angle '{s}'")))?;
    check_finite(deg, "angle").map_err(OdgError::Bad)
}

/// Parses an ODF `draw:transform` into `(cx_odf_in, cy_odf_in, angle_rad_ccw)` for a `(w_in, h_in)` box.
fn parse_odf_box(e: &El) -> Result<(f64, f64, f64, f64, f64), OdgError> {
    let x = opt_len_in(e, "svg:x")?.unwrap_or(0.0);
    let y = opt_len_in(e, "svg:y")?.unwrap_or(0.0);
    let w = opt_len_in(e, "svg:width")?.unwrap_or(0.0);
    let h = opt_len_in(e, "svg:height")?.unwrap_or(0.0);
    if w < 0.0 || h < 0.0 {
        return Err(OdgError::Bad("negative shape width or height".into()));
    }
    let Some(tf) = e.attr("draw:transform") else {
        return Ok((x + w * 0.5, y + h * 0.5, w, h, 0.0));
    };

    let mut angle_rad = 0.0f64;
    let mut tx = x;
    let mut ty = y;
    let mut rest = tf.trim();
    let mut ops = 0usize;
    while !rest.is_empty() {
        ops += 1;
        if ops > 32 {
            return Err(OdgError::Bad("too many operations in draw:transform".into()));
        }
        let Some(open) = rest.find('(') else { break };
        let after = &rest[open + 1..];
        let Some(close) = after.find(')') else {
            return Err(OdgError::Bad("unclosed draw:transform".into()));
        };
        let name = rest[..open]
            .trim()
            .trim_start_matches(',')
            .trim()
            .to_ascii_lowercase();
        let args: Vec<&str> = after[..close]
            .split(|c: char| c.is_ascii_whitespace() || c == ',')
            .filter(|s| !s.is_empty())
            .collect();
        rest = after[close + 1..].trim();
        match name.as_str() {
            "rotate" => {
                if let Some(a) = args.first() {
                    let v = a
                        .parse::<f64>()
                        .map_err(|_| OdgError::Bad(format!("invalid rotate angle '{a}'")))?;
                    let v = check_coord(v, "rotate angle").map_err(OdgError::Bad)?;
                    angle_rad = check_coord(angle_rad + v, "rotate angle sum").map_err(OdgError::Bad)?;
                }
            }
            "translate" => {
                if let Some(ax) = args.first() {
                    tx = odf_len_in(ax)?;
                }
                if let Some(ay) = args.get(1) {
                    ty = odf_len_in(ay)?;
                }
            }
            "matrix" if args.len() == 6 => {
                let mut nums = [0.0f64; 6];
                for (i, a) in args.iter().enumerate() {
                    let v = a
                        .parse::<f64>()
                        .map_err(|_| OdgError::Bad(format!("invalid matrix arg '{a}'")))?;
                    nums[i] = check_coord(v, "matrix arg").map_err(OdgError::Bad)?;
                }
                angle_rad = (-nums[1]).atan2(nums[0]);
                tx = nums[4] / 96.0;
                ty = nums[5] / 96.0;
            }
            _ => {}
        }
    }
    // ODF rotates CCW by `angle_rad` about top-left (0,0), then translates to (tx, ty).
    let (sa, ca) = angle_rad.sin_cos();
    let rx = (w * 0.5) * ca + (h * 0.5) * sa;
    let ry = -(w * 0.5) * sa + (h * 0.5) * ca;
    let cx = check_coord(tx + rx, "box cx").map_err(OdgError::Bad)?;
    let cy = check_coord(ty + ry, "box cy").map_err(OdgError::Bad)?;
    Ok((cx, cy, w, h, angle_rad))
}

/// All styles indexed from `styles.xml` and `content.xml`.
#[derive(Default)]
struct Styles<'a> {
    by: HashMap<(String, String), &'a El>,
    defaults: HashMap<String, &'a El>,
    named: HashMap<(String, String), &'a El>,
    list_styles: HashMap<String, &'a El>,
    page_layouts: HashMap<String, &'a El>,
    fonts: HashMap<String, String>,
}

impl<'a> Styles<'a> {
    fn add_container(&mut self, container: Option<&'a El>) {
        let Some(c) = container else { return };
        for e in c.els() {
            match e.name.as_str() {
                "style:style" => {
                    if let (Some(f), Some(n)) = (e.attr("style:family"), e.attr("style:name")) {
                        self.by.insert((f.to_string(), n.to_string()), e);
                    }
                }
                "style:default-style" => {
                    if let Some(f) = e.attr("style:family") {
                        self.defaults.insert(f.to_string(), e);
                    }
                }
                "text:list-style" => {
                    if let Some(n) = e.attr("style:name") {
                        self.list_styles.insert(n.to_string(), e);
                    }
                }
                "draw:gradient" | "draw:fill-image" | "draw:stroke-dash" | "draw:marker"
                | "draw:hatch" => {
                    if let Some(n) = e.attr("draw:name") {
                        self.named.insert((e.name.clone(), n.to_string()), e);
                    }
                }
                "style:page-layout" => {
                    if let Some(n) = e.attr("style:name") {
                        self.page_layouts.insert(n.to_string(), e);
                    }
                }
                _ => {}
            }
        }
    }

    fn list_bullet_for(&self, list_style_name: Option<&str>, level: usize) -> String {
        let level_s = level.max(1).to_string();
        if let Some(ls) = list_style_name.and_then(|n| self.list_styles.get(n).copied()) {
            let exact = ls.els().find(|c| {
                c.name == "text:list-level-style-bullet"
                    && c.attr("text:level") == Some(level_s.as_str())
            });
            let chosen = exact.or_else(|| ls.els().find(|c| c.name == "text:list-level-style-bullet"));
            if let Some(ch) = chosen
                .and_then(|el| el.attr("text:bullet-char"))
                .and_then(|s| s.chars().next())
                .filter(|c| !c.is_control() && !c.is_whitespace())
            {
                return ch.to_string();
            }
        }
        "\u{2022}".to_string()
    }

    fn chain_without_default(&self, family: &str, name: Option<&str>, report: &mut Report) -> Vec<&'a El> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut cur = name.map(str::to_string);
        while let Some(n) = cur {
            if out.len() >= MAX_INHERIT_DEPTH || !seen.insert(n.clone()) {
                report.note_at(
                    Kind::Approximate,
                    "cyclic or overly deep ODG style inheritance broken",
                    || n.clone(),
                );
                break;
            }
            let Some(&el) = self.by.get(&(family.to_string(), n)) else {
                break;
            };
            out.push(el);
            cur = el.attr("style:parent-style-name").map(str::to_string);
        }
        out
    }

    fn add_fonts(&mut self, decls: Option<&'a El>) {
        let Some(d) = decls else { return };
        for f in d.children("style:font-face") {
            if let (Some(n), Some(fam)) = (f.attr("style:name"), f.attr("svg:font-family")) {
                self.fonts
                    .insert(n.to_string(), fam.trim_matches(['\'', '"']).to_string());
            }
        }
    }

    /// Resolves style inheritance chain (`style` -> parents -> family default), cycle-guarded to `MAX_INHERIT_DEPTH`.
    fn chain(&self, family: &str, name: Option<&str>, report: &mut Report) -> Vec<&'a El> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut cur = name.map(str::to_string);
        while let Some(n) = cur {
            if out.len() >= MAX_INHERIT_DEPTH || !seen.insert(n.clone()) {
                report.note_at(
                    Kind::Approximate,
                    "cyclic or overly deep ODG style inheritance broken",
                    || n.clone(),
                );
                break;
            }
            let Some(&el) = self.by.get(&(family.to_string(), n)) else {
                break;
            };
            out.push(el);
            cur = el.attr("style:parent-style-name").map(str::to_string);
        }
        if let Some(&def) = self.defaults.get(family) {
            out.push(def);
        }
        out
    }

    fn page_size_in(&self, layout_name: Option<&str>) -> Result<(f64, f64), OdgError> {
        let layout = layout_name
            .and_then(|n| self.page_layouts.get(n).copied())
            .or_else(|| self.page_layouts.values().next().copied());
        let Some(pl) = layout else {
            return Ok((11.0, 8.5));
        };
        let Some(props) = pl.child("style:page-layout-properties") else {
            return Ok((11.0, 8.5));
        };
        let w = opt_len_in(props, "fo:page-width")?
            .filter(|v| *v > 0.0)
            .unwrap_or(11.0);
        let h = opt_len_in(props, "fo:page-height")?
            .filter(|v| *v > 0.0)
            .unwrap_or(8.5);
        Ok((w.clamp(0.1, 10_000.0), h.clamp(0.1, 10_000.0)))
    }
}

fn chain_attr<'a>(chain: &[&'a El], section: &str, attr: &str) -> Option<&'a str> {
    chain
        .iter()
        .find_map(|e| e.child(section).and_then(|s| s.attr(attr)))
}

struct PendingConnect {
    connector_id: ShapeId,
    is_begin: bool,
    target_xml_id: String,
    glue_point: Option<u32>,
}

struct OdgReader<'a> {
    archive: &'a Archive<'a>,
    styles: Styles<'a>,
    doc: Diagram,
    report: Report,
    media_cache: HashMap<String, Option<MediaId>>,
    layer_templates: Vec<Layer>,
    total_shapes: u64,
}

impl<'a> OdgReader<'a> {
    fn load_media(&mut self, href: &str) -> Option<MediaId> {
        let href = href.strip_prefix("vnd.sun.star.Package:").unwrap_or(href);
        let target = href.trim_start_matches("./").to_string();
        if target.contains("://") || !crate::opc::path_ok(&target) {
            self.report.note_at(
                Kind::Dropped,
                "linked or invalid-path ODG picture refused",
                || truncate_str(href, 64),
            );
            return None;
        }
        if let Some(&cached) = self.media_cache.get(&target) {
            return cached;
        }
        let Some(entry) = self.archive.find(&target) else {
            self.report.note_at(
                Kind::Dropped,
                "ODG picture referenced but missing from archive",
                || truncate_str(&target, 64),
            );
            self.media_cache.insert(target, None);
            return None;
        };
        if entry.size > MAX_MEDIA_BYTES as u64 {
            self.report.note_at(
                Kind::Dropped,
                "ODG picture exceeds 16 MiB media limit",
                || truncate_str(&target, 64),
            );
            self.media_cache.insert(target, None);
            return None;
        }
        let Ok(raw) = self.archive.read(entry) else {
            self.report.note_at(
                Kind::Dropped,
                "damaged ODG picture entry dropped",
                || truncate_str(&target, 64),
            );
            self.media_cache.insert(target, None);
            return None;
        };
        let is_tiff = raw.starts_with(b"II*\0") || raw.starts_with(b"MM\0*");
        let Some((bytes, w, h)) = raster::normalize(raw) else {
            self.report.note_at(
                Kind::Dropped,
                "unsupported or oversized ODG picture dropped",
                || truncate_str(&target, 64),
            );
            self.media_cache.insert(target, None);
            return None;
        };
        let mime = if is_tiff || bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            "image/png"
        } else if bytes.starts_with(&[0xFF, 0xD8]) {
            "image/jpeg"
        } else if bytes.starts_with(b"GIF8") {
            "image/gif"
        } else if raster::is_svg(&bytes) {
            "image/svg+xml"
        } else {
            "application/octet-stream"
        };
        let id = match self.doc.add_media(mime, bytes, w, h) {
            Ok(id) => Some(id),
            Err(_) => {
                self.report
                    .note(Kind::Dropped, "ODG media budget exceeded; picture dropped");
                None
            }
        };
        self.media_cache.insert(target, id);
        id
    }

    fn resolve_fill(&mut self, chain: &[&'a El]) -> Result<Option<Fill>, OdgError> {
        let g = |k: &str| chain_attr(chain, "style:graphic-properties", k);
        let Some(kind) = g("draw:fill") else {
            return Ok(None);
        };
        match kind {
            "none" => Ok(Some(Fill::None)),
            "solid" => {
                let mut c = g("draw:fill-color")
                    .and_then(parse_color)
                    .unwrap_or(rgb(0xFF, 0xFF, 0xFF));
                if let Some(op_s) = g("draw:opacity") {
                    if let Ok(p) = odf_pct(op_s) {
                        let a = ((p.clamp(0.0, 100.0) / 100.0) * 255.0).round() as u32;
                        c = (c & 0xFFFF_FF00) | a;
                    }
                }
                Ok(Some(Fill::Solid(Color::Rgba(c))))
            }
            "gradient" => {
                let Some(gname) = g("draw:fill-gradient-name") else {
                    return Ok(Some(Fill::None));
                };
                let Some(&ge) = self
                    .styles
                    .named
                    .get(&("draw:gradient".to_string(), gname.to_string()))
                else {
                    return Ok(Some(Fill::None));
                };
                let style = ge.attr("draw:style").unwrap_or("linear");
                let start_c = ge
                    .attr("draw:start-color")
                    .and_then(parse_color)
                    .unwrap_or(rgb(0, 0, 0));
                let end_c = ge
                    .attr("draw:end-color")
                    .and_then(parse_color)
                    .unwrap_or(rgb(255, 255, 255));
                let mut raw_stops: Vec<(f32, Rgba)> = Vec::new();
                for s in ge.children("loext:gradient-stop").take(64) {
                    if let (Some(off_s), Some(col_s)) =
                        (s.attr("svg:offset"), s.attr("loext:color-value"))
                    {
                        if let (Ok(off), Some(col)) = (off_s.trim().parse::<f64>(), parse_color(col_s))
                        {
                            if off.is_finite() {
                                raw_stops.push((off.clamp(0.0, 1.0) as f32, col));
                            }
                        }
                    }
                }
                if raw_stops.len() < 2 {
                    raw_stops = vec![(0.0, start_c), (1.0, end_c)];
                }
                match style {
                    "linear" | "axial" => {
                        let odf_deg = ge
                            .attr("draw:angle")
                            .map(odf_angle_deg)
                            .transpose()?
                            .unwrap_or(0.0);
                        let visio_deg = (odf_deg - 90.0).rem_euclid(360.0);
                        let stops = if style == "axial" {
                            let s0 = raw_stops[0].1;
                            let s1 = raw_stops.last().map_or(s0, |x| x.1);
                            vec![
                                GradientStop { pos: 0.0, color: Color::Rgba(s1) },
                                GradientStop { pos: 0.5, color: Color::Rgba(s0) },
                                GradientStop { pos: 1.0, color: Color::Rgba(s1) },
                            ]
                        } else {
                            raw_stops
                                .into_iter()
                                .map(|(pos, c)| GradientStop { pos, color: Color::Rgba(c) })
                                .collect()
                        };
                        Ok(Some(Fill::Linear { stops, angle_deg: visio_deg }))
                    }
                    _ => {
                        if style != "radial" {
                            self.report.note(
                                Kind::Approximate,
                                "ODG square/rectangular/elliptical gradient imported as radial",
                            );
                        }
                        let cx = ge
                            .attr("draw:cx")
                            .and_then(|s| odf_pct(s).ok())
                            .map_or(0.5, |p| (p / 100.0).clamp(0.0, 1.0));
                        let cy_odf = ge
                            .attr("draw:cy")
                            .and_then(|s| odf_pct(s).ok())
                            .map_or(0.5, |p| (p / 100.0).clamp(0.0, 1.0));
                        // ODF radial start-color is outside, end-color is center.
                        let mut stops: Vec<GradientStop> = raw_stops
                            .into_iter()
                            .rev()
                            .map(|(p, c)| GradientStop {
                                pos: (1.0 - p).clamp(0.0, 1.0),
                                color: Color::Rgba(c),
                            })
                            .collect();
                        stops.sort_by(|a, b| a.pos.total_cmp(&b.pos));
                        Ok(Some(Fill::Radial {
                            stops,
                            cx,
                            cy: 1.0 - cy_odf,
                            radius: 0.5,
                        }))
                    }
                }
            }
            "hatch" => {
                let h_el = g("draw:fill-hatch-name").and_then(|n| {
                    self.styles
                        .named
                        .get(&("draw:hatch".to_string(), n.to_string()))
                        .copied()
                });
                let fg = h_el
                    .and_then(|h| h.attr("draw:color"))
                    .and_then(parse_color)
                    .unwrap_or(rgb(0, 0, 0));
                let bg = if g("draw:fill-hatch-solid") == Some("true") {
                    g("draw:fill-color")
                        .and_then(parse_color)
                        .map(Color::Rgba)
                } else {
                    None
                };
                let spacing_in = h_el
                    .and_then(|h| h.attr("draw:distance"))
                    .and_then(|s| odf_len_in(s).ok())
                    .unwrap_or(0.1)
                    .clamp(0.02, 2.0);
                let hstyle = h_el.and_then(|h| h.attr("draw:style")).unwrap_or("single");
                let rot = h_el
                    .and_then(|h| h.attr("draw:rotation"))
                    .and_then(|s| odf_angle_deg(s).ok())
                    .unwrap_or(0.0)
                    .rem_euclid(180.0);
                let pattern = match hstyle {
                    "double" | "triple" => {
                        if (rot - 45.0).abs() < 22.5 || (rot - 135.0).abs() < 22.5 {
                            HatchPattern::CrossDiag
                        } else {
                            HatchPattern::Cross
                        }
                    }
                    _ => {
                        if (rot - 90.0).abs() < 22.5 {
                            HatchPattern::Vertical
                        } else if (rot - 45.0).abs() < 22.5 {
                            HatchPattern::Diag45
                        } else if (rot - 135.0).abs() < 22.5 {
                            HatchPattern::Diag135
                        } else {
                            HatchPattern::Horizontal
                        }
                    }
                };
                Ok(Some(Fill::Hatch {
                    pattern,
                    fg: Color::Rgba(fg),
                    bg,
                    spacing_in,
                }))
            }
            "bitmap" => {
                let img = g("draw:fill-image-name")
                    .and_then(|n| {
                        self.styles
                            .named
                            .get(&("draw:fill-image".to_string(), n.to_string()))
                            .copied()
                    })
                    .and_then(|e| e.attr("xlink:href"))
                    .and_then(|href| self.load_media(href));
                Ok(Some(match img {
                    Some(media) => Fill::Picture { media, crop: [0.0; 4] },
                    None => Fill::None,
                }))
            }
            _ => Ok(None),
        }
    }

    fn resolve_stroke(&mut self, chain: &[&'a El]) -> Result<Option<Stroke>, OdgError> {
        let g = |k: &str| chain_attr(chain, "style:graphic-properties", k);
        let Some(kind) = g("draw:stroke") else {
            return Ok(None);
        };
        if kind == "none" {
            return Ok(Some(Stroke::none()));
        }
        let mut col = g("svg:stroke-color")
            .and_then(parse_color)
            .unwrap_or(rgb(0, 0, 0));
        if let Some(op_s) = g("svg:stroke-opacity") {
            if let Ok(p) = odf_pct(op_s) {
                let a = ((p.clamp(0.0, 100.0) / 100.0) * 255.0).round() as u32;
                col = (col & 0xFFFF_FF00) | a;
            }
        }
        let width_pt = match g("svg:stroke-width") {
            Some(s) => (odf_len_in(s)?.max(0.0) * PT_PER_IN).clamp(0.0, 1_000.0),
            None => 0.75,
        };
        let width_pt = if width_pt == 0.0 { 0.75 } else { width_pt };
        let cap = match g("svg:stroke-linecap") {
            Some("round") => LineCap::Round,
            Some("square") => LineCap::Square,
            _ => LineCap::Butt,
        };
        let join = match g("draw:stroke-linejoin").or_else(|| g("svg:stroke-linejoin")) {
            Some("round") => LineJoin::Round,
            Some("bevel") => LineJoin::Bevel,
            _ => LineJoin::Miter,
        };
        let dash = if kind == "dash" {
            self.resolve_dash(g("draw:stroke-dash"), width_pt)
        } else {
            DashPattern::Solid
        };
        let begin_arrow = g("draw:marker-start").map_or(0, marker_name_to_arrow);
        let end_arrow = g("draw:marker-end").map_or(0, marker_name_to_arrow);
        Ok(Some(Stroke {
            color: Some(Color::Rgba(col)),
            width_pt,
            cap,
            join,
            miter_limit: 4.0,
            dash,
            begin_arrow,
            end_arrow,
            begin_arrow_size: 2,
            end_arrow_size: 2,
            rounding_in: 0.0,
        }))
    }

    fn resolve_dash(&self, name: Option<&str>, width_pt: f64) -> DashPattern {
        let Some(name) = name else {
            return DashPattern::Dash;
        };
        if let Some(&d) = self
            .styles
            .named
            .get(&("draw:stroke-dash".to_string(), name.to_string()))
        {
            let n1 = d.attr("draw:dots1").and_then(|v| v.parse::<u32>().ok()).unwrap_or(1);
            let n2 = d.attr("draw:dots2").and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
            let parse_dlen = |k: &str| -> Option<f64> {
                let s = d.attr(k)?;
                if let Ok(p) = odf_pct(s) {
                    Some((p / 100.0) * width_pt.max(0.75))
                } else {
                    odf_len_in(s).ok().map(|v| v * PT_PER_IN)
                }
            };
            let l1 = parse_dlen("draw:dots1-length").unwrap_or(width_pt * 4.0);
            let l2 = parse_dlen("draw:dots2-length").unwrap_or(0.0);
            let unit = width_pt.max(0.75);
            if n1 > 0 && n2 >= 2 {
                return DashPattern::DashDotDot;
            }
            if n1 > 0 && n2 == 1 {
                return DashPattern::DashDot;
            }
            if l1.max(l2) <= unit * 1.5 {
                return DashPattern::Dot;
            }
            if l1.max(l2) >= unit * 6.0 {
                return DashPattern::LongDash;
            }
            return DashPattern::Dash;
        }
        let lower = name.to_ascii_lowercase();
        if lower.contains("dot") && lower.contains("dash") {
            DashPattern::DashDot
        } else if lower.contains("dot") {
            DashPattern::Dot
        } else if lower.contains("long") {
            DashPattern::LongDash
        } else {
            DashPattern::Dash
        }
    }

    fn resolve_shape_style(&mut self, e: &El) -> Result<ShapeStyle, OdgError> {
        let chain = self
            .styles
            .chain("graphic", e.attr("draw:style-name"), &mut self.report);
        let fill = self.resolve_fill(&chain)?;
        let stroke = self.resolve_stroke(&chain)?;
        let g = |k: &str| chain_attr(&chain, "style:graphic-properties", k);

        let shadow = if g("draw:shadow") == Some("visible") {
            let color = Color::Rgba(
                g("draw:shadow-color")
                    .and_then(parse_color)
                    .unwrap_or(rgb(0, 0, 0)),
            );
            let ox = g("draw:shadow-offset-x")
                .and_then(|s| odf_len_in(s).ok())
                .unwrap_or(0.05);
            let oy = -g("draw:shadow-offset-y")
                .and_then(|s| odf_len_in(s).ok())
                .unwrap_or(0.05);
            let op = g("draw:shadow-opacity")
                .and_then(|s| odf_pct(s).ok())
                .map_or(0.4, |p| (p / 100.0).clamp(0.0, 1.0) as f32);
            Some(Shadow {
                color,
                offset_x_in: ox,
                offset_y_in: oy,
                blur_pt: 0.0,
                opacity: op,
            })
        } else {
            None
        };

        let opacity = g("draw:opacity")
            .and_then(|s| odf_pct(s).ok())
            .map(|p| (p / 100.0).clamp(0.0, 1.0) as f32)
            .filter(|&o| o < 0.999);

        let all_pad = g("fo:padding").and_then(|s| odf_len_in(s).ok());
        let pl = g("fo:padding-left").and_then(|s| odf_len_in(s).ok()).or(all_pad);
        let pt = g("fo:padding-top").and_then(|s| odf_len_in(s).ok()).or(all_pad);
        let pr = g("fo:padding-right").and_then(|s| odf_len_in(s).ok()).or(all_pad);
        let pb = g("fo:padding-bottom").and_then(|s| odf_len_in(s).ok()).or(all_pad);
        let text_margin_in = if pl.is_some() || pt.is_some() || pr.is_some() || pb.is_some() {
            Some([
                pl.unwrap_or(0.05).clamp(0.0, 10.0),
                pt.unwrap_or(0.05).clamp(0.0, 10.0),
                pr.unwrap_or(0.05).clamp(0.0, 10.0),
                pb.unwrap_or(0.05).clamp(0.0, 10.0),
            ])
        } else {
            None
        };

        let v_align = match g("draw:textarea-vertical-align") {
            Some("top") => Some(VAlign::Top),
            Some("middle") => Some(VAlign::Middle),
            Some("bottom") => Some(VAlign::Bottom),
            _ => None,
        };

        Ok(ShapeStyle {
            fill,
            stroke,
            shadow,
            opacity,
            text_bkgnd: None,
            text_margin_in,
            v_align,
            ..Default::default()
        })
    }

    fn read_char_style(&mut self, chain: &[&'a El], ix: u32) -> CharStyle {
        let mut cs = CharStyle { ix, ..Default::default() };
        for el in chain.iter().rev() {
            let Some(tp) = el.child("style:text-properties") else {
                continue;
            };
            if let Some(fn_name) = tp.attr("style:font-name") {
                let fam = self
                    .styles
                    .fonts
                    .get(fn_name)
                    .cloned()
                    .unwrap_or_else(|| fn_name.to_string());
                if !fam.is_empty() {
                    cs.font = truncate_str(&fam, MAX_NAME_BYTES);
                }
            } else if let Some(fam) = tp.attr("fo:font-family") {
                let cleaned = fam.trim_matches(['\'', '"']).trim();
                if !cleaned.is_empty() {
                    cs.font = truncate_str(cleaned, MAX_NAME_BYTES);
                }
            }
            if let Some(sz) = tp.attr("fo:font-size").and_then(|s| odf_len_in(s).ok()) {
                if sz > 0.0 {
                    cs.size_pt = (sz * PT_PER_IN).clamp(1.0, 1_000.0);
                }
            }
            if let Some(c) = tp.attr("fo:color").and_then(parse_color) {
                cs.color = Color::Rgba(c);
            }
            if let Some(fw) = tp.attr("fo:font-weight") {
                cs.bold = fw == "bold" || fw.parse::<u32>().is_ok_and(|w| w >= 600);
            }
            if let Some(fs) = tp.attr("fo:font-style") {
                cs.italic = fs == "italic" || fs == "oblique";
            }
            if let Some(u) = tp.attr("style:text-underline-style") {
                cs.underline = u != "none";
            }
            if let Some(st) = tp.attr("style:text-line-through-style") {
                cs.strike = st != "none";
            }
        }
        cs
    }

    fn read_para_style(&mut self, chain: &[&'a El], ix: u32) -> ParaStyle {
        let mut ps = ParaStyle { ix, ..Default::default() };
        for el in chain.iter().rev() {
            let Some(pp) = el.child("style:paragraph-properties") else {
                continue;
            };
            if let Some(al) = pp.attr("fo:text-align") {
                ps.align = match al {
                    "start" | "left" => HAlign::Left,
                    "center" => HAlign::Center,
                    "end" | "right" => HAlign::Right,
                    "justify" => HAlign::Justify,
                    _ => ps.align,
                };
            }
            if let Some(mt) = pp.attr("fo:margin-top").and_then(|s| odf_len_in(s).ok()) {
                ps.space_before_pt = (mt * PT_PER_IN).clamp(0.0, 500.0);
            }
            if let Some(mb) = pp.attr("fo:margin-bottom").and_then(|s| odf_len_in(s).ok()) {
                ps.space_after_pt = (mb * PT_PER_IN).clamp(0.0, 500.0);
            }
            if let Some(lh) = pp.attr("fo:line-height").and_then(|s| odf_pct(s).ok()) {
                ps.line_spacing = (lh / 100.0).clamp(0.5, 5.0);
            }
            if let Some(ml) = pp.attr("fo:margin-left").and_then(|s| odf_len_in(s).ok()) {
                ps.indent_left_in = ml.clamp(-100.0, 100.0);
            }
            if let Some(mr) = pp.attr("fo:margin-right").and_then(|s| odf_len_in(s).ok()) {
                ps.indent_right_in = mr.clamp(-100.0, 100.0);
            }
            if let Some(ti) = pp.attr("fo:text-indent").and_then(|s| odf_len_in(s).ok()) {
                ps.indent_first_in = ti.clamp(-100.0, 100.0);
            }
        }
        ps
    }

    fn read_shape_text(&mut self, container: &El, graphic_style: Option<&str>) -> Result<ShapeText, OdgError> {
        let mut runs = Vec::new();
        let mut char_styles = Vec::new();
        let mut para_styles = Vec::new();
        let mut total_bytes = 0usize;
        let mut p_idx = 0usize;

        let base_chain = self.styles.chain("graphic", graphic_style, &mut self.report);
        self.collect_text_blocks(
            container,
            &base_chain,
            None,
            0,
            &mut p_idx,
            &mut runs,
            &mut char_styles,
            &mut para_styles,
            &mut total_bytes,
            0,
        )?;

        if runs.is_empty() {
            return Ok(ShapeText::default());
        }
        Ok(ShapeText {
            runs,
            char_styles,
            para_styles,
            tabs: Vec::new(),
            fields: Vec::new(),
            xform: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_text_blocks(
        &mut self,
        container: &El,
        base_chain: &[&'a El],
        inherited_list_style: Option<&str>,
        list_level: usize,
        p_idx: &mut usize,
        runs: &mut Vec<TextRun>,
        char_styles: &mut Vec<CharStyle>,
        para_styles: &mut Vec<ParaStyle>,
        total_bytes: &mut usize,
        depth: usize,
    ) -> Result<(), OdgError> {
        if depth > 16 {
            self.report.note(
                Kind::Dropped,
                "ODG text list/section nesting beyond 16 levels truncated",
            );
            return Ok(());
        }
        for child in container.els() {
            match child.name.as_str() {
                "text:p" | "text:h" => {
                    self.read_text_para(
                        child,
                        base_chain,
                        None,
                        0,
                        p_idx,
                        runs,
                        char_styles,
                        para_styles,
                        total_bytes,
                    )?;
                }
                "text:list" => {
                    self.collect_list_element(
                        child,
                        base_chain,
                        inherited_list_style,
                        list_level,
                        p_idx,
                        runs,
                        char_styles,
                        para_styles,
                        total_bytes,
                        depth,
                    )?;
                }
                "text:section" => {
                    self.collect_text_blocks(
                        child,
                        base_chain,
                        inherited_list_style,
                        list_level,
                        p_idx,
                        runs,
                        char_styles,
                        para_styles,
                        total_bytes,
                        depth + 1,
                    )?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_list_element(
        &mut self,
        list_el: &El,
        base_chain: &[&'a El],
        inherited_list_style: Option<&str>,
        list_level: usize,
        p_idx: &mut usize,
        runs: &mut Vec<TextRun>,
        char_styles: &mut Vec<CharStyle>,
        para_styles: &mut Vec<ParaStyle>,
        total_bytes: &mut usize,
        depth: usize,
    ) -> Result<(), OdgError> {
        if depth > 16 {
            self.report.note(
                Kind::Dropped,
                "ODG text list/section nesting beyond 16 levels truncated",
            );
            return Ok(());
        }
        let ls_name = list_el.attr("text:style-name").or(inherited_list_style);
        let next_level = list_level.saturating_add(1);
        for item in list_el.els() {
            let is_header = match item.name.as_str() {
                "text:list-item" => false,
                "text:list-header" => true,
                _ => continue,
            };
            let item_ls = item.attr("text:style-override").or(ls_name);
            let mut first_para_in_item = true;
            for sub in item.els() {
                match sub.name.as_str() {
                    "text:p" | "text:h" => {
                        let bullet = if !is_header && first_para_in_item {
                            Some(self.styles.list_bullet_for(item_ls, next_level))
                        } else {
                            None
                        };
                        first_para_in_item = false;
                        self.read_text_para(
                            sub,
                            base_chain,
                            bullet.as_deref(),
                            next_level,
                            p_idx,
                            runs,
                            char_styles,
                            para_styles,
                            total_bytes,
                        )?;
                    }
                    "text:list" => {
                        self.collect_list_element(
                            sub,
                            base_chain,
                            item_ls,
                            next_level,
                            p_idx,
                            runs,
                            char_styles,
                            para_styles,
                            total_bytes,
                            depth + 1,
                        )?;
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn read_text_para(
        &mut self,
        child: &El,
        base_chain: &[&'a El],
        bullet: Option<&str>,
        list_level: usize,
        p_idx: &mut usize,
        runs: &mut Vec<TextRun>,
        char_styles: &mut Vec<CharStyle>,
        para_styles: &mut Vec<ParaStyle>,
        total_bytes: &mut usize,
    ) -> Result<(), OdgError> {
        if *p_idx > 0 {
            *total_bytes = total_bytes.saturating_add(1);
            if *total_bytes > MAX_TEXT_PER_SHAPE {
                return Err(OdgError::Limit("ODG shape text exceeds MAX_TEXT_PER_SHAPE".into()));
            }
            if runs.len() >= MAX_TEXT_RUNS {
                return Err(OdgError::Limit("ODG shape text runs exceed wire limit".into()));
            }
            let prev_char = runs.last().map_or(0, |r: &TextRun| r.char_ix);
            let prev_para = runs.last().map_or(0, |r: &TextRun| r.para_ix);
            runs.push(TextRun {
                text: "\n".into(),
                char_ix: prev_char,
                para_ix: prev_para,
                field_ix: None,
            });
        }
        let mut p_chain = self
            .styles
            .chain_without_default("paragraph", child.attr("text:style-name"), &mut self.report);
        p_chain.extend_from_slice(base_chain);
        if let Some(&def) = self.styles.defaults.get("paragraph") {
            p_chain.push(def);
        }
        let mut p_cand = self.read_para_style(&p_chain, 0);
        if bullet.is_some() && p_cand.indent_left_in == 0.0 && list_level > 0 {
            p_cand.indent_left_in = (0.25 * list_level as f64).min(4.0);
        }
        let para_ix = intern_para_style(para_styles, p_cand, &mut self.report);
        let c_cand = self.read_char_style(&p_chain, 0);
        let base_char_ix = intern_char_style(char_styles, c_cand, &mut self.report);

        let run_start = runs.len();
        self.collect_text_nodes(
            child,
            &p_chain,
            para_ix,
            base_char_ix,
            runs,
            char_styles,
            total_bytes,
            0,
        )?;
        if let Some(marker) = bullet {
            if let Some(first_run) = runs[run_start..].iter_mut().find(|r| !r.text.is_empty()) {
                if !starts_with_bullet(&first_run.text, marker) {
                    let add_len = marker.len().saturating_add(1);
                    if total_bytes.saturating_add(add_len) <= MAX_TEXT_PER_SHAPE {
                        *total_bytes = total_bytes.saturating_add(add_len);
                        first_run.text = format!("{marker} {}", first_run.text);
                    }
                }
            }
        }
        *p_idx += 1;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_text_nodes(
        &mut self,
        el: &El,
        p_chain: &[&'a El],
        para_ix: u32,
        cur_char_ix: u32,
        runs: &mut Vec<TextRun>,
        char_styles: &mut Vec<CharStyle>,
        total_bytes: &mut usize,
        depth: usize,
    ) -> Result<(), OdgError> {
        if depth > 32 {
            return Ok(());
        }
        for node in &el.kids {
            match node {
                Node::Text(t) => {
                    if t.is_empty() {
                        continue;
                    }
                    *total_bytes = total_bytes.saturating_add(t.len());
                    if *total_bytes > MAX_TEXT_PER_SHAPE {
                        return Err(OdgError::Limit("ODG shape text exceeds MAX_TEXT_PER_SHAPE".into()));
                    }
                    if runs.len() >= MAX_TEXT_RUNS {
                        return Err(OdgError::Limit("ODG shape text runs exceed wire limit".into()));
                    }
                    runs.push(TextRun {
                        text: t.clone(),
                        char_ix: cur_char_ix,
                        para_ix,
                        field_ix: None,
                    });
                }
                Node::El(k) => match k.name.as_str() {
                    "text:span" | "text:a" => {
                        if k.name == "text:a" {
                            if let Some(raw) = k.attr("xlink:href") {
                                let trimmed = raw.trim();
                                if !trimmed.is_empty() && !is_safe_external_url(trimmed) {
                                    self.report.note(
                                        Kind::Inert,
                                        "disallowed ODG hyperlink scheme removed",
                                    );
                                }
                            }
                        }
                        let mut c_chain = self
                            .styles
                            .chain_without_default("text", k.attr("text:style-name"), &mut self.report);
                        c_chain.extend_from_slice(p_chain);
                        if let Some(&def) = self.styles.defaults.get("text") {
                            c_chain.push(def);
                        }
                        let c_cand = self.read_char_style(&c_chain, 0);
                        let cix = intern_char_style(char_styles, c_cand, &mut self.report);
                        self.collect_text_nodes(
                            k,
                            &c_chain,
                            para_ix,
                            cix,
                            runs,
                            char_styles,
                            total_bytes,
                            depth + 1,
                        )?;
                    }
                    "text:s" => {
                        let n = k
                            .attr("text:c")
                            .and_then(|v| v.parse::<usize>().ok())
                            .unwrap_or(1)
                            .min(1024);
                        *total_bytes = total_bytes.saturating_add(n);
                        if *total_bytes > MAX_TEXT_PER_SHAPE {
                            return Err(OdgError::Limit("ODG shape text exceeds MAX_TEXT_PER_SHAPE".into()));
                        }
                        if runs.len() >= MAX_TEXT_RUNS {
                            return Err(OdgError::Limit("ODG shape text runs exceed wire limit".into()));
                        }
                        runs.push(TextRun {
                            text: " ".repeat(n),
                            char_ix: cur_char_ix,
                            para_ix,
                            field_ix: None,
                        });
                    }
                    "text:tab" => {
                        *total_bytes = total_bytes.saturating_add(1);
                        if *total_bytes > MAX_TEXT_PER_SHAPE {
                            return Err(OdgError::Limit("ODG shape text exceeds MAX_TEXT_PER_SHAPE".into()));
                        }
                        if runs.len() >= MAX_TEXT_RUNS {
                            return Err(OdgError::Limit("ODG shape text runs exceed wire limit".into()));
                        }
                        runs.push(TextRun {
                            text: "\t".into(),
                            char_ix: cur_char_ix,
                            para_ix,
                            field_ix: None,
                        });
                    }
                    "text:line-break" => {
                        *total_bytes = total_bytes.saturating_add(1);
                        if *total_bytes > MAX_TEXT_PER_SHAPE {
                            return Err(OdgError::Limit("ODG shape text exceeds MAX_TEXT_PER_SHAPE".into()));
                        }
                        if runs.len() >= MAX_TEXT_RUNS {
                            return Err(OdgError::Limit("ODG shape text runs exceed wire limit".into()));
                        }
                        runs.push(TextRun {
                            text: "\n".into(),
                            char_ix: cur_char_ix,
                            para_ix,
                            field_ix: None,
                        });
                    }
                    _ => {
                        self.collect_text_nodes(
                            k,
                            p_chain,
                            para_ix,
                            cur_char_ix,
                            runs,
                            char_styles,
                            total_bytes,
                            depth + 1,
                        )?;
                    }
                },
            }
        }
        Ok(())
    }

    fn read_glue_points(&self, e: &El, w_in: f64, h_in: f64) -> Vec<ConnectionPoint> {
        let mut pts = default_box_ports(w_in, h_in);
        for gp in e.children("draw:glue-point").take(64) {
            let gid = gp
                .attr("draw:id")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(pts.len() as u32);
            let parse_rel = |k: &str, size: f64| -> f64 {
                let Some(v) = gp.attr(k) else {
                    return size * 0.5;
                };
                if let Ok(p) = odf_pct(v) {
                    size * (0.5 + (p / 100.0).clamp(-1.0, 1.0))
                } else if let Ok(l) = odf_len_in(v) {
                    size * 0.5 + l
                } else {
                    size * 0.5
                }
            };
            let gx = parse_rel("svg:x", w_in);
            let gy_odf = parse_rel("svg:y", h_in);
            let gy = h_in - gy_odf;
            let (dx, dy) = match gp.attr("draw:escape-direction") {
                Some("up") => (0.0, 1.0),
                Some("down") => (0.0, -1.0),
                Some("left") => (-1.0, 0.0),
                Some("right") => (1.0, 0.0),
                _ => (0.0, 0.0),
            };
            let ix = gid.saturating_sub(4);
            pts.push(ConnectionPoint {
                ix: Some(ix.max(pts.len() as u32)),
                name: None,
                x: gx,
                y: gy,
                dir_x: dx,
                dir_y: dy,
                kind: 2,
                del: false,
            });
        }
        pts
    }

    #[allow(clippy::too_many_arguments)]
    fn read_element(
        &mut self,
        e: &El,
        page: &mut Page,
        xml_id_map: &mut HashMap<String, ShapeId>,
        pending_connects: &mut Vec<PendingConnect>,
        inherited_link: Option<&str>,
        depth: usize,
    ) -> Result<Vec<ShapeId>, OdgError> {
        if depth > MAX_GROUP_DEPTH {
            return Err(OdgError::Limit(format!(
                "ODG group nesting depth exceeds {MAX_GROUP_DEPTH}"
            )));
        }
        if page.shapes.len() >= MAX_SHAPES_PER_PAGE {
            return Err(OdgError::Limit("ODG page exceeds MAX_SHAPES_PER_PAGE".into()));
        }

        // Hyperlink wrapper `<draw:a>`: strictly allowlist `https://`, `http://`,
        // and `mailto:`, neutralizing any other scheme with a fixed path-free
        // `Kind::Inert` note and zero URL leakage.
        if e.name == "draw:a" {
            let child_link = match e.attr("xlink:href") {
                Some(raw) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        inherited_link
                    } else if is_safe_external_url(trimmed) {
                        Some(trimmed)
                    } else {
                        self.report
                            .note(Kind::Inert, "disallowed ODG hyperlink scheme removed");
                        None
                    }
                }
                None => inherited_link,
            };
            let mut ids = Vec::new();
            for child in e.els() {
                ids.extend(self.read_element(
                    child,
                    page,
                    xml_id_map,
                    pending_connects,
                    child_link,
                    depth + 1,
                )?);
            }
            return Ok(ids);
        }

        // Group `<draw:g>`.
        if e.name == "draw:g" {
            if depth >= MAX_GROUP_DEPTH {
                return Err(OdgError::Limit(format!(
                    "ODG group nesting depth exceeds {MAX_GROUP_DEPTH}"
                )));
            }
            let mut child_ids = Vec::new();
            for child in e.els() {
                child_ids.extend(self.read_element(
                    child,
                    page,
                    xml_id_map,
                    pending_connects,
                    None,
                    depth + 1,
                )?);
            }
            if child_ids.is_empty() {
                return Ok(Vec::new());
            }
            // Compute enclosing page-space bounding box of children (including
            // rotated 2D shapes and 1D connectors).
            let mut x0 = f64::INFINITY;
            let mut y0 = f64::INFINITY;
            let mut x1 = f64::NEG_INFINITY;
            let mut y1 = f64::NEG_INFINITY;
            for &cid in &child_ids {
                if let Some(ch) = page.shape(cid) {
                    if let Some(ref l) = ch.line_1d {
                        x0 = x0.min(l.begin_x.min(l.end_x));
                        y0 = y0.min(l.begin_y.min(l.end_y));
                        x1 = x1.max(l.begin_x.max(l.end_x));
                        y1 = y1.max(l.begin_y.max(l.end_y));
                    } else if ch.xform.angle.abs() > 1e-6 {
                        let xf = shape_to_parent(&ch.xform);
                        let w = ch.xform.width.abs();
                        let h = ch.xform.height.abs();
                        for (lx, ly) in [(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)] {
                            let (px, py) = apply(&xf, lx, ly);
                            if px.is_finite() && py.is_finite() {
                                x0 = x0.min(px);
                                y0 = y0.min(py);
                                x1 = x1.max(px);
                                y1 = y1.max(py);
                            }
                        }
                    } else {
                        let cx0 = ch.xform.pin_x - ch.xform.loc_pin_x;
                        let cy0 = ch.xform.pin_y - ch.xform.loc_pin_y;
                        x0 = x0.min(cx0);
                        y0 = y0.min(cy0);
                        x1 = x1.max(cx0 + ch.xform.width.abs());
                        y1 = y1.max(cy0 + ch.xform.height.abs());
                    }
                }
            }
            if !x0.is_finite() || !y0.is_finite() {
                (x0, y0, x1, y1) = (0.0, 0.0, 1.0, 1.0);
            }
            let gw = (x1 - x0).max(1e-3);
            let gh = (y1 - y0).max(1e-3);
            // Shift children into group-local `(0..gw, 0..gh)` coordinates and detach from `top_level`.
            for &cid in &child_ids {
                if let Some(ch) = page.shape_mut(cid) {
                    ch.xform.pin_x -= x0;
                    ch.xform.pin_y -= y0;
                    if let Some(ref mut l) = ch.line_1d {
                        l.begin_x -= x0;
                        l.begin_y -= y0;
                        l.end_x -= x0;
                        l.end_y -= y0;
                    }
                }
                page.top_level.retain(|&tid| tid != cid);
            }

            let gid = self.doc.alloc_id();
            let mut grp = Shape::new_rect(gid, x0, y0, gw, gh);
            grp.kind = ShapeKind::Group;
            grp.geoms.clear();
            grp.style = ShapeStyle::default();
            grp.children = child_ids;
            if let Some(n) = element_name(e) {
                grp.name = n;
            }
            attach_layer(&mut grp, page, e.attr("draw:layer"));
            attach_hyperlink(&mut grp, inherited_link);
            register_xml_id(e, gid, xml_id_map);
            page.add_shape(grp);
            self.total_shapes += 1;
            return Ok(vec![gid]);
        }

        let page_h = page.height_in;
        let shape_opt = match e.name.as_str() {
            "draw:rect" => Some(self.read_rect(e, page_h)?),
            "draw:ellipse" | "draw:circle" => Some(self.read_ellipse(e, page_h)?),
            "draw:line" => Some(self.read_line(e, page_h)?),
            "draw:polyline" | "draw:polygon" => self.read_poly(e, page_h)?,
            "draw:path" => self.read_path(e, page_h)?,
            "draw:custom-shape" => Some(self.read_custom_shape(e, page_h)?),
            "draw:connector" => Some(self.read_connector(e, page_h, pending_connects)?),
            "draw:frame" => self.read_frame(e, page_h)?,
            _ => None,
        };

        let Some(mut sh) = shape_opt else {
            return Ok(Vec::new());
        };
        if let Some(n) = element_name(e) {
            sh.name = n;
        }
        attach_layer(&mut sh, page, e.attr("draw:layer"));
        attach_hyperlink(&mut sh, inherited_link);
        let sid = sh.id;
        register_xml_id(e, sid, xml_id_map);
        page.add_shape(sh);
        self.total_shapes += 1;
        Ok(vec![sid])
    }

    fn read_rect(&mut self, e: &El, page_h: f64) -> Result<Shape, OdgError> {
        let (cx_odf, cy_odf, w, h, angle) = parse_odf_box(e)?;
        let id = self.doc.alloc_id();
        let mut sh = Shape::new_rect(id, cx_odf - w * 0.5, page_h - (cy_odf + h * 0.5), w, h);
        sh.xform.angle = angle;
        sh.style = self.resolve_shape_style(e)?;
        let corner = opt_len_in(e, "draw:corner-radius")?
            .or(opt_len_in(e, "svg:rx")?)
            .unwrap_or(0.0)
            .max(0.0);
        if corner > 0.0 {
            let st = sh.style.stroke.get_or_insert_with(Stroke::default);
            st.rounding_in = corner;
        }
        sh.connection_points = self.read_glue_points(e, w, h);
        sh.text = self.read_shape_text(e, e.attr("draw:style-name"))?;
        Ok(sh)
    }

    fn read_ellipse(&mut self, e: &El, page_h: f64) -> Result<Shape, OdgError> {
        let (cx_odf, cy_odf, w, h, angle) = if e.attr("svg:width").is_some() || e.attr("svg:height").is_some() {
            parse_odf_box(e)?
        } else {
            let cx = opt_len_in(e, "svg:cx")?.unwrap_or(0.0);
            let cy = opt_len_in(e, "svg:cy")?.unwrap_or(0.0);
            let rx = opt_len_in(e, "svg:rx")?
                .or(opt_len_in(e, "svg:r")?)
                .unwrap_or(0.5);
            let ry = opt_len_in(e, "svg:ry")?
                .or(opt_len_in(e, "svg:r")?)
                .unwrap_or(rx);
            if rx < 0.0 || ry < 0.0 {
                return Err(OdgError::Bad("negative ellipse radius".into()));
            }
            (cx, cy, rx * 2.0, ry * 2.0, 0.0)
        };
        let id = self.doc.alloc_id();
        let mut sh = Shape::new_rect(id, cx_odf - w * 0.5, page_h - (cy_odf + h * 0.5), w, h);
        sh.xform.angle = angle;
        sh.geoms = vec![GeomSection::unit_ellipse(w, h)];
        sh.style = self.resolve_shape_style(e)?;
        sh.connection_points = self.read_glue_points(e, w, h);
        sh.text = self.read_shape_text(e, e.attr("draw:style-name"))?;
        Ok(sh)
    }

    fn read_line(&mut self, e: &El, page_h: f64) -> Result<Shape, OdgError> {
        let x1 = opt_len_in(e, "svg:x1")?.unwrap_or(0.0);
        let y1 = page_h - opt_len_in(e, "svg:y1")?.unwrap_or(0.0);
        let x2 = opt_len_in(e, "svg:x2")?.unwrap_or(1.0);
        let y2 = page_h - opt_len_in(e, "svg:y2")?.unwrap_or(0.0);
        let id = self.doc.alloc_id();
        let mut sh = Shape::new_connector(id, x1, y1, x2, y2);
        if let Some(ref mut l) = sh.line_1d {
            l.obj_type = 0;
            l.route_style = 2;
            l.route_ext = 1;
        }
        let mut st = self.resolve_shape_style(e)?;
        st.fill = Some(Fill::None);
        sh.style = st;
        sh.text = self.read_shape_text(e, e.attr("draw:style-name"))?;
        Ok(sh)
    }

    fn read_poly(&mut self, e: &El, page_h: f64) -> Result<Option<Shape>, OdgError> {
        let Some(pts_s) = e.attr("draw:points") else {
            return Ok(None);
        };
        let pts = parse_points(pts_s, MAX_GEOM_ROWS).map_err(OdgError::Bad)?;
        if pts.len() < 2 {
            return Ok(None);
        }
        let mut cmds = Vec::with_capacity(pts.len() + 1);
        cmds.push(SvgCmd::MoveTo(pts[0].0, pts[0].1));
        for &(x, y) in &pts[1..] {
            cmds.push(SvgCmd::LineTo(x, y));
        }
        let closed = e.name == "draw:polygon";
        if closed {
            cmds.push(SvgCmd::Close);
        }
        self.build_svg_cmds_shape(e, &cmds, page_h, !closed)
    }

    fn read_path(&mut self, e: &El, page_h: f64) -> Result<Option<Shape>, OdgError> {
        let Some(d) = e.attr("svg:d") else {
            return Ok(None);
        };
        let cmds = parse_path_d(d, MAX_GEOM_ROWS).map_err(OdgError::Bad)?;
        if cmds.is_empty() {
            return Ok(None);
        }
        self.build_svg_cmds_shape(e, &cmds, page_h, false)
    }

    fn build_svg_cmds_shape(
        &mut self,
        e: &El,
        cmds: &[SvgCmd],
        page_h: f64,
        prefer_open: bool,
    ) -> Result<Option<Shape>, OdgError> {
        let (cx_odf, cy_odf, w_box, h_box, angle) = parse_odf_box(e)?;
        let vb = parse_odf_viewbox(e.attr("svg:viewBox"), cmds)?;
        let bw = if w_box > 1e-6 { w_box } else { (vb[2] / 1000.0).max(1e-3) };
        let bh = if h_box > 1e-6 { h_box } else { (vb[3] / 1000.0).max(1e-3) };
        let sx = check_coord(bw / vb[2], "viewBox scale x").map_err(OdgError::Bad)?;
        let sy = check_coord(bh / vb[3], "viewBox scale y").map_err(OdgError::Bad)?;
        let tx = check_coord(-vb[0] * sx, "viewBox tx").map_err(OdgError::Bad)?;
        let ty = check_coord(bh + vb[1] * sy, "viewBox ty").map_err(OdgError::Bad)?;

        // Map viewBox coords (Y-down) into shape-local Visio bottom-left inches (0..bw, 0..bh).
        let vb_to_local = [sx, 0.0, 0.0, -sy, tx, ty];
        let (local_cmds, _) = transform_cmds(cmds, &vb_to_local).map_err(OdgError::Bad)?;
        let style = self.resolve_shape_style(e)?;
        let no_fill = prefer_open && matches!(style.fill, Some(Fill::None) | None);
        let no_line = style
            .stroke
            .as_ref()
            .is_some_and(|s| s.color.is_none() || s.width_pt <= 0.0);
        let geom = cmds_to_geom_section(&local_cmds, 0.0, 0.0, bw, bh, no_fill, no_line);

        let id = self.doc.alloc_id();
        let x_left = cx_odf - bw * 0.5;
        let y_bottom = page_h - (cy_odf + bh * 0.5);
        let mut sh = Shape::new_rect(id, x_left, y_bottom, bw, bh);
        sh.xform.angle = angle;
        sh.geoms = vec![geom];
        sh.style = style;
        sh.connection_points = self.read_glue_points(e, bw, bh);
        sh.text = self.read_shape_text(e, e.attr("draw:style-name"))?;
        Ok(Some(sh))
    }

    fn read_custom_shape(&mut self, e: &El, page_h: f64) -> Result<Shape, OdgError> {
        let (cx_odf, cy_odf, w, h, angle) = parse_odf_box(e)?;
        let id = self.doc.alloc_id();
        let mut sh = Shape::new_rect(id, cx_odf - w * 0.5, page_h - (cy_odf + h * 0.5), w, h);
        sh.xform.angle = angle;
        sh.style = self.resolve_shape_style(e)?;
        sh.connection_points = self.read_glue_points(e, w, h);
        sh.text = self.read_shape_text(e, e.attr("draw:style-name"))?;

        if let Some(eg) = e.child("draw:enhanced-geometry") {
            let ty = eg.attr("draw:type").unwrap_or("");
            if let Some(preset) = ty
                .strip_prefix("ooxml-")
                .filter(|p| !p.is_empty() && *p != "non-primitive")
                .or_else(|| preset_of(ty))
            {
                let mut adj = Vec::new();
                if let Some(ms) = eg.attr("draw:modifiers") {
                    for (i, tok) in ms.split_whitespace().take(16).enumerate() {
                        if let Ok(v) = tok.parse::<f64>() {
                            if v.is_finite() {
                                adj.push((format!("adj{}", i + 1), v.round() as i64));
                            }
                        }
                    }
                }
                sh.geoms = vec![GeomSection {
                    ix: 0,
                    rows: vec![GeomRow::Preset { name: preset.to_string(), adj }],
                    ..Default::default()
                }];
            } else if let Some(ep) = eg.attr("draw:enhanced-path") {
                // Parse direct M/L/C/Q/Z subset of ODF enhanced-path cleanly.
                let cleaned = ep
                    .replace(" N", " ")
                    .replace(" F", " ")
                    .replace(" S", " ");
                if let Ok(cmds) = parse_path_d(&cleaned, MAX_GEOM_ROWS) {
                    if !cmds.is_empty() {
                        if let Ok(vb) = parse_odf_viewbox(eg.attr("svg:viewBox"), &cmds) {
                            if let (Ok(sx), Ok(sy)) = (
                                check_coord(w / vb[2], "custom-shape sx"),
                                check_coord(h / vb[3], "custom-shape sy"),
                            ) {
                                if let (Ok(tx), Ok(ty)) = (
                                    check_coord(-vb[0] * sx, "custom-shape tx"),
                                    check_coord(h + vb[1] * sy, "custom-shape ty"),
                                ) {
                                    let xf = [sx, 0.0, 0.0, -sy, tx, ty];
                                    if let Ok((local_cmds, _)) = transform_cmds(&cmds, &xf) {
                                        sh.geoms = vec![cmds_to_geom_section(
                                            &local_cmds,
                                            0.0,
                                            0.0,
                                            w.max(1e-3),
                                            h.max(1e-3),
                                            false,
                                            false,
                                        )];
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(sh)
    }

    fn read_connector(
        &mut self,
        e: &El,
        page_h: f64,
        pending_connects: &mut Vec<PendingConnect>,
    ) -> Result<Shape, OdgError> {
        let x1 = opt_len_in(e, "svg:x1")?.unwrap_or(0.0);
        let y1 = page_h - opt_len_in(e, "svg:y1")?.unwrap_or(0.0);
        let x2 = opt_len_in(e, "svg:x2")?.unwrap_or(1.0);
        let y2 = page_h - opt_len_in(e, "svg:y2")?.unwrap_or(0.0);

        let id = self.doc.alloc_id();
        let mut sh = Shape::new_connector(id, x1, y1, x2, y2);
        let (route_style, route_ext) = match e.attr("draw:type").unwrap_or("standard") {
            "line" => (2, 1),
            "curve" => (1, 2),
            "lines" => (1, 1),
            _ => (1, 1),
        };
        if let Some(ref mut l) = sh.line_1d {
            l.obj_type = 2;
            l.route_style = route_style;
            l.route_ext = route_ext;
        }
        let mut st = self.resolve_shape_style(e)?;
        st.fill = Some(Fill::None);
        sh.style = st;
        sh.text = self.read_shape_text(e, e.attr("draw:style-name"))?;

        // If `svg:d` is present on `<draw:connector>`, preserve its routed path in local coordinates.
        if let Some(d) = e.attr("svg:d") {
            let cmds = parse_path_d(d, MAX_GEOM_ROWS).map_err(OdgError::Bad)?;
            if !cmds.is_empty() {
                let vb = parse_odf_viewbox(e.attr("svg:viewBox"), &cmds)?;
                let (min_x, max_x) = (x1.min(x2), x1.max(x2));
                let (min_y, max_y) = (y1.min(y2), y1.max(y2));
                let w_in = opt_len_in(e, "svg:width")?
                    .filter(|v| *v > 1e-6)
                    .unwrap_or_else(|| (max_x - min_x).max(vb[2] / 1000.0).max(1e-3));
                let h_in = opt_len_in(e, "svg:height")?
                    .filter(|v| *v > 1e-6)
                    .unwrap_or_else(|| (max_y - min_y).max(vb[3] / 1000.0).max(1e-3));
                let ox = opt_len_in(e, "svg:x")?.unwrap_or(min_x);
                let oy = opt_len_in(e, "svg:y")?
                    .map(|top| page_h - (top + h_in))
                    .unwrap_or(min_y);
                let sx = check_coord(w_in / vb[2], "connector sx").map_err(OdgError::Bad)?;
                let sy = check_coord(h_in / vb[3], "connector sy").map_err(OdgError::Bad)?;
                let tx = check_coord(-vb[0] * sx, "connector tx").map_err(OdgError::Bad)?;
                let ty = check_coord(h_in + vb[1] * sy, "connector ty").map_err(OdgError::Bad)?;
                let xf = [sx, 0.0, 0.0, -sy, tx, ty];
                let (local_cmds, _) = transform_cmds(&cmds, &xf).map_err(OdgError::Bad)?;
                sh.xform = Xform2D::rect(ox, oy, w_in, h_in);
                sh.geoms = vec![cmds_to_geom_section(
                    &local_cmds,
                    0.0,
                    0.0,
                    w_in,
                    h_in,
                    true,
                    false,
                )];
            }
        }

        if let Some(start_id) = e.attr("draw:start-shape").filter(|s| !s.is_empty()) {
            let gp = e
                .attr("draw:start-glue-point")
                .and_then(|v| v.parse::<u32>().ok());
            pending_connects.push(PendingConnect {
                connector_id: id,
                is_begin: true,
                target_xml_id: start_id.to_string(),
                glue_point: gp,
            });
        }
        if let Some(end_id) = e.attr("draw:end-shape").filter(|s| !s.is_empty()) {
            let gp = e
                .attr("draw:end-glue-point")
                .and_then(|v| v.parse::<u32>().ok());
            pending_connects.push(PendingConnect {
                connector_id: id,
                is_begin: false,
                target_xml_id: end_id.to_string(),
                glue_point: gp,
            });
        }
        Ok(sh)
    }

    fn read_frame(&mut self, e: &El, page_h: f64) -> Result<Option<Shape>, OdgError> {
        let (cx_odf, cy_odf, w, h, angle) = parse_odf_box(e)?;
        let x_left = cx_odf - w * 0.5;
        let y_bottom = page_h - (cy_odf + h * 0.5);

        if let Some(img) = e.child("draw:image") {
            let media = img
                .attr("xlink:href")
                .and_then(|href| self.load_media(href));
            let id = self.doc.alloc_id();
            let mut sh = Shape::new_rect(id, x_left, y_bottom, w.max(0.1), h.max(0.1));
            sh.xform.angle = angle;
            sh.kind = ShapeKind::Foreign { media };
            sh.style = self.resolve_shape_style(e)?;
            if sh.style.fill.is_none() {
                sh.style.fill = Some(Fill::None);
            }
            if sh.style.stroke.is_none() {
                sh.style.stroke = Some(Stroke::none());
            }
            return Ok(Some(sh));
        }

        if let Some(tb) = e.child("draw:text-box") {
            let id = self.doc.alloc_id();
            let mut sh = Shape::new_rect(id, x_left, y_bottom, w.max(0.1), h.max(0.1));
            sh.xform.angle = angle;
            sh.style = self.resolve_shape_style(e)?;
            if sh.style.fill.is_none() {
                sh.style.fill = Some(Fill::None);
            }
            if sh.style.stroke.is_none() {
                sh.style.stroke = Some(Stroke::none());
            }
            sh.text = self.read_shape_text(tb, e.attr("draw:style-name"))?;
            return Ok(Some(sh));
        }

        if e.child("draw:object").is_some() || e.child("draw:object-ole").is_some() {
            self.report
                .note(Kind::Inert, "ODG embedded OLE/object frame kept inert/dropped");
        }
        Ok(None)
    }

    fn read_layer_set(&mut self, master_styles: Option<&El>) -> Result<(), OdgError> {
        let Some(ls) = master_styles.and_then(|m| m.child("draw:layer-set")) else {
            return Ok(());
        };
        parse_layer_set_into(ls, &mut self.layer_templates)
    }

    fn read_page_shapes(&mut self, container: &El, page: &mut Page) -> Result<(), OdgError> {
        // Also accept page-local `<draw:layer-set>` elements per ODF 1.3 §10.2.2.
        if let Some(ls) = container.child("draw:layer-set") {
            parse_layer_set_into(ls, &mut page.layers)?;
        }
        let mut xml_id_map: HashMap<String, ShapeId> = HashMap::new();
        let mut pending_connects: Vec<PendingConnect> = Vec::new();
        for child in container.els() {
            if child.name == "draw:layer-set" {
                continue;
            }
            self.read_element(child, page, &mut xml_id_map, &mut pending_connects, None, 0)?;
        }
        for pc in pending_connects {
            if page.connects.len() >= MAX_CONNECTS {
                return Err(OdgError::Limit("ODG page exceeds MAX_CONNECTS".into()));
            }
            if let Some(&target_sid) = xml_id_map.get(&pc.target_xml_id) {
                let (from_cell, from_part) = if pc.is_begin {
                    ("BeginX".to_string(), FROM_PART_BEGIN)
                } else {
                    ("EndX".to_string(), FROM_PART_END)
                };
                let (to_cell, to_part) = match pc.glue_point {
                    Some(gp) if gp <= MAX_GLUE_POINT => {
                        if let Ok(gp_i32) = i32::try_from(gp) {
                            (
                                format!("Connections.X{}", gp.saturating_add(1)),
                                TO_PART_CONNECTION_BASE.saturating_add(gp_i32),
                            )
                        } else {
                            ("PinX".to_string(), TO_PART_WHOLE_SHAPE)
                        }
                    }
                    Some(_) => {
                        self.report.note(
                            Kind::Approximate,
                            "out-of-range ODG connector glue-point mapped to whole shape",
                        );
                        ("PinX".to_string(), TO_PART_WHOLE_SHAPE)
                    }
                    None => ("PinX".to_string(), TO_PART_WHOLE_SHAPE),
                };
                page.connects.push(Connect {
                    from_sheet: pc.connector_id,
                    from_cell,
                    from_part,
                    to_sheet: target_sid,
                    to_cell,
                    to_part,
                });
            }
        }
        Ok(())
    }
}

fn parse_layer_set_into(ls: &El, layers: &mut Vec<Layer>) -> Result<(), OdgError> {
    for l in ls.children("draw:layer") {
        let Some(name) = l.attr("draw:name").filter(|s| !s.is_empty()) else {
            continue;
        };
        let trunc = truncate_str(name, MAX_NAME_BYTES);
        let disp = l.attr("draw:display").unwrap_or("always");
        let visible = matches!(disp, "always" | "screen");
        let print = matches!(disp, "always" | "printer");
        let lock = l.attr("draw:protected") == Some("true");
        if let Some(existing) = layers.iter_mut().find(|x| x.name == trunc) {
            existing.visible = visible;
            existing.print = print;
            existing.lock = lock;
            continue;
        }
        if layers.len() >= MAX_LAYERS {
            return Err(OdgError::Limit("ODG exceeds MAX_LAYERS".into()));
        }
        let id = layers.len() as LayerId;
        layers.push(Layer {
            id,
            name: trunc,
            color: None,
            visible,
            print,
            active: id == 0,
            lock,
            snap: true,
            glue: true,
        });
    }
    Ok(())
}

fn element_name(e: &El) -> Option<String> {
    if let Some(n) = e.attr("draw:name").filter(|s| !s.is_empty()) {
        return Some(truncate_str(n, MAX_NAME_BYTES));
    }
    e.child("svg:title")
        .map(El::text)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| truncate_str(&s, MAX_NAME_BYTES))
}

fn attach_layer(sh: &mut Shape, page: &mut Page, layer_name: Option<&str>) {
    let Some(name) = layer_name.filter(|s| !s.is_empty()) else {
        return;
    };
    let trunc = truncate_str(name, MAX_NAME_BYTES);
    if let Some(l) = page.layers.iter().find(|l| l.name == trunc) {
        sh.layer_members = vec![l.id];
    } else if page.layers.len() < MAX_LAYERS {
        let id = page.layers.len() as LayerId;
        page.layers.push(Layer {
            id,
            name: trunc,
            color: None,
            visible: true,
            print: true,
            active: id == 0,
            lock: false,
            snap: true,
            glue: true,
        });
        sh.layer_members = vec![id];
    }
}

fn attach_hyperlink(sh: &mut Shape, href: Option<&str>) {
    let Some(addr) = href.map(str::trim).filter(|s| is_safe_external_url(s)) else {
        return;
    };
    sh.hyperlinks.push(Hyperlink {
        name: "Link1".into(),
        description: String::new(),
        address: addr.to_string(),
        sub_address: String::new(),
        new_window: true,
    });
}

fn register_xml_id(e: &El, sid: ShapeId, map: &mut HashMap<String, ShapeId>) {
    for k in ["draw:id", "xml:id", "draw:name"] {
        if let Some(v) = e.attr(k).filter(|s| !s.is_empty()) {
            map.entry(v.to_string()).or_insert(sid);
        }
    }
}

fn parse_odf_viewbox(vb_attr: Option<&str>, cmds: &[SvgCmd]) -> Result<[f64; 4], OdgError> {
    if let Some(s) = vb_attr {
        let mut cur = NumCursor::new(s);
        let mut nums = Vec::with_capacity(4);
        while let Some(v) = cur.next_number().map_err(OdgError::Bad)? {
            nums.push(check_coord(v, "viewBox").map_err(OdgError::Bad)?);
            if nums.len() > 4 {
                return Err(OdgError::Bad("viewBox has > 4 numbers".into()));
            }
        }
        if nums.len() == 4 {
            if nums[2] < 1e-6 || nums[3] < 1e-6 {
                return Err(OdgError::Bad("degenerate viewBox".into()));
            }
            return Ok([nums[0], nums[1], nums[2], nums[3]]);
        }
    }
    let (_, bb) = transform_cmds(cmds, &IDENTITY).map_err(OdgError::Bad)?;
    if let Some([x0, y0, x1, y1]) = bb {
        Ok([x0, y0, (x1 - x0).max(1.0), (y1 - y0).max(1.0)])
    } else {
        Ok([0.0, 0.0, 1000.0, 1000.0])
    }
}

fn intern_char_style(list: &mut Vec<CharStyle>, cand: CharStyle, report: &mut Report) -> u32 {
    if let Some(existing) = list.iter().find(|c| {
        c.font == cand.font
            && (c.size_pt - cand.size_pt).abs() < 1e-6
            && c.color == cand.color
            && c.bold == cand.bold
            && c.italic == cand.italic
            && c.underline == cand.underline
            && c.strike == cand.strike
    }) {
        return existing.ix;
    }
    if list.len() < MAX_TEXT_STYLES {
        let ix = list.len() as u32;
        list.push(CharStyle { ix, ..cand });
        ix
    } else {
        report.note(
            Kind::Approximate,
            "ODG text character styles beyond 4,096 reused",
        );
        list.last().map_or(0, |c| c.ix)
    }
}

fn intern_para_style(list: &mut Vec<ParaStyle>, cand: ParaStyle, report: &mut Report) -> u32 {
    if let Some(existing) = list.iter().find(|p| {
        p.align == cand.align
            && (p.space_before_pt - cand.space_before_pt).abs() < 1e-6
            && (p.space_after_pt - cand.space_after_pt).abs() < 1e-6
            && (p.line_spacing - cand.line_spacing).abs() < 1e-6
    }) {
        return existing.ix;
    }
    if list.len() < MAX_TEXT_STYLES {
        let ix = list.len() as u32;
        list.push(ParaStyle { ix, ..cand });
        ix
    } else {
        report.note(
            Kind::Approximate,
            "ODG paragraph styles beyond 4,096 reused",
        );
        list.last().map_or(0, |p| p.ix)
    }
}

fn marker_name_to_arrow(name: &str) -> u8 {
    let n = name.to_ascii_lowercase().replace("_20_", " ");
    if n.contains("circle") || n.contains("oval") {
        10
    } else if n.contains("diamond") || n.contains("square 45") {
        11
    } else if n.contains("concave") || n.contains("stealth") {
        5
    } else if n.contains("line") || n.contains("open") {
        1
    } else if n.is_empty() {
        0
    } else {
        4
    }
}

/// Reads an ODF 1.3 Drawing (`.odg`) package into an [`officina_diagram::Diagram`] and [`Loaded`] report.
pub fn read(data: &[u8]) -> Result<(Diagram, Loaded), OdgError> {
    let archive = Archive::open(data)?;

    let mut report = Report::default();
    if let Some(mt_entry) = archive.find("mimetype") {
        if mt_entry.size > MAX_MIMETYPE_BYTES {
            return Err(OdgError::Limit("ODG mimetype exceeds 1024-byte limit".into()));
        }
        let mt_bytes = archive.read(mt_entry)?;
        let mt = String::from_utf8_lossy(&mt_bytes);
        let mt_trim = mt.trim();
        if !mt_trim.is_empty() && mt_trim != MIME_ODG && !mt_trim.contains("opendocument.graphics") {
            report.note_at(
                Kind::Approximate,
                "unexpected ODF mimetype opened as drawing",
                || truncate_str(mt_trim, 64),
            );
        }
    }

    let content = read_xml_part(&archive, "content.xml")?
        .ok_or_else(|| OdgError::Bad("missing content.xml".into()))?;
    let styles_doc = read_xml_part(&archive, "styles.xml")?;
    let meta_doc = read_xml_part(&archive, "meta.xml")?;

    let mut styles = Styles::default();
    if let Some(ref sd) = styles_doc {
        styles.add_fonts(sd.child("office:font-face-decls"));
        styles.add_container(sd.child("office:styles"));
        styles.add_container(sd.child("office:automatic-styles"));
    }
    styles.add_fonts(content.child("office:font-face-decls"));
    styles.add_container(content.child("office:automatic-styles"));

    let mut doc = Diagram::new();
    doc.pages.clear();
    if let Some(title) = meta_doc
        .as_ref()
        .and_then(|m| m.child("office:meta"))
        .and_then(|m| m.child("dc:title"))
        .map(El::text)
    {
        let t = title.trim();
        if !t.is_empty() {
            doc.title = truncate_str(t, MAX_NAME_BYTES);
        }
    }

    let mut reader = OdgReader {
        archive: &archive,
        styles,
        doc,
        report,
        media_cache: HashMap::new(),
        layer_templates: Vec::new(),
        total_shapes: 0,
    };

    let master_styles = styles_doc
        .as_ref()
        .and_then(|sd| sd.child("office:master-styles"));
    reader.read_layer_set(master_styles)?;

    // Index `<style:master-page>` page-layout mappings and import non-empty master pages as background pages.
    let mut mp_layout: HashMap<String, String> = HashMap::new();
    let mut mp_bg_page: HashMap<String, PageId> = HashMap::new();
    if let Some(ms) = master_styles {
        for mp in ms.children("style:master-page") {
            let Some(mname) = mp.attr("style:name") else {
                continue;
            };
            if let Some(pl) = mp.attr("style:page-layout-name") {
                mp_layout.insert(mname.to_string(), pl.to_string());
            }
            if mp.els().next().is_some() {
                if reader.doc.pages.len() >= MAX_PAGES {
                    return Err(OdgError::Limit("ODG exceeds MAX_PAGES".into()));
                }
                let (w_in, h_in) = reader.styles.page_size_in(mp.attr("style:page-layout-name"))?;
                let bid = reader.doc.alloc_id();
                let mut bg = Page::new(
                    bid,
                    truncate_str(mp.attr("style:display-name").unwrap_or(mname), MAX_NAME_BYTES),
                );
                bg.width_in = w_in;
                bg.height_in = h_in;
                bg.is_background = true;
                bg.layers = reader.layer_templates.clone();
                reader.read_page_shapes(mp, &mut bg)?;
                reader.doc.pages.push(bg);
                mp_bg_page.insert(mname.to_string(), bid);
            }
        }
    }

    let drawing = content
        .child("office:body")
        .and_then(|b| b.child("office:drawing"))
        .ok_or_else(|| OdgError::Bad("content.xml missing <office:body>/<office:drawing>".into()))?;

    let mut fg_count = 0usize;
    for (idx, p_el) in drawing.children("draw:page").enumerate() {
        if reader.doc.pages.len() >= MAX_PAGES {
            return Err(OdgError::Limit("ODG exceeds MAX_PAGES".into()));
        }
        let mp_name = p_el.attr("draw:master-page-name");
        let layout_name = mp_name.and_then(|n| mp_layout.get(n).map(String::as_str));
        let (w_in, h_in) = reader.styles.page_size_in(layout_name)?;
        let pid = reader.doc.alloc_id();
        let pname = p_el
            .attr("draw:name")
            .filter(|s| !s.is_empty())
            .map(|s| truncate_str(s, MAX_NAME_BYTES))
            .unwrap_or_else(|| format!("Page-{}", idx + 1));
        let mut page = Page::new(pid, pname);
        page.width_in = w_in;
        page.height_in = h_in;
        page.layers = reader.layer_templates.clone();
        page.back_page = mp_name.and_then(|n| mp_bg_page.get(n).copied());
        reader.read_page_shapes(p_el, &mut page)?;
        reader.doc.pages.push(page);
        fg_count += 1;
    }

    if fg_count == 0 {
        let pid = reader.doc.alloc_id();
        reader.doc.pages.push(Page::new(pid, "Page-1"));
    }

    // Place foreground pages ahead of background pages so page[0] is the primary drawing page.
    reader.doc.pages.sort_by_key(|p| p.is_background);

    let loaded = Loaded {
        report: reader.report,
        pages: reader.doc.pages.len() as u64,
        shapes: reader.total_shapes,
        media: reader.doc.media.len() as u64,
    };
    Ok((reader.doc, loaded))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::odg;

    #[test]
    fn round_trips_rich_odg_diagram() {
        let mut doc = Diagram::new();
        doc.title = "ODG Roundtrip".into();
        let mut page = Page::new(1, "Flow");
        page.width_in = 12.0;
        page.height_in = 8.0;
        page.layers.push(Layer {
            id: 0,
            name: "Nodes".into(),
            visible: true,
            print: true,
            lock: false,
            ..Default::default()
        });

        let mut r1 = Shape::new_rect(10, 1.0, 4.0, 2.5, 1.25);
        r1.name = "Start".into();
        r1.layer_members = vec![0];
        r1.style.fill = Some(Fill::Linear {
            stops: vec![
                GradientStop { pos: 0.0, color: Color::rgb(0x25, 0x63, 0xEB) },
                GradientStop { pos: 1.0, color: Color::rgb(0x93, 0xC5, 0xFD) },
            ],
            angle_deg: 0.0,
        });
        r1.style.stroke = Some(Stroke {
            color: Some(Color::rgb(0x1E, 0x3A, 0x8A)),
            width_pt: 2.0,
            dash: DashPattern::Dash,
            rounding_in: 0.15,
            ..Default::default()
        });
        r1.text = ShapeText::plain("Start Box");

        let mut r2 = Shape::new_rect(11, 6.0, 4.0, 2.0, 1.25);
        r2.name = "End".into();
        r2.geoms = vec![GeomSection::unit_ellipse(2.0, 1.25)];
        r2.style.fill = Some(Fill::Solid(Color::rgb(0x16, 0xA3, 0x4A)));
        r2.text = ShapeText::plain("Done");

        let mut conn = Shape::new_connector(12, 3.5, 4.625, 6.0, 4.625);
        conn.style.stroke = Some(Stroke {
            color: Some(Color::rgb(0x11, 0x18, 0x27)),
            width_pt: 1.5,
            end_arrow: 4,
            ..Default::default()
        });

        page.add_shape(r1);
        page.add_shape(r2);
        page.add_shape(conn);
        page.connects.push(Connect {
            from_sheet: 12,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: 10,
            to_cell: "Connections.X2".into(),
            to_part: TO_PART_CONNECTION_BASE + 1,
        });
        page.connects.push(Connect {
            from_sheet: 12,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: 11,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        doc.pages = vec![page];

        let bytes = odg::write(&doc, Vec::new()).unwrap();
        // Verify mimetype is stored uncompressed first in ZIP.
        let arch = Archive::open(&bytes).unwrap();
        assert_eq!(arch.entries[0].name, "mimetype");
        assert_eq!(arch.read(&arch.entries[0]).unwrap(), MIME_ODG.as_bytes());

        let (rt, loaded) = odg::read(&bytes).unwrap();
        assert_eq!(rt.title, "ODG Roundtrip");
        assert_eq!(loaded.pages, 1);
        assert_eq!(loaded.shapes, 3);
        let p = &rt.pages[0];
        assert!((p.width_in - 12.0).abs() < 1e-2);
        assert!((p.height_in - 8.0).abs() < 1e-2);
        assert_eq!(p.connects.len(), 2);
        let s1 = p.shapes.iter().find(|s| s.name == "Start").unwrap();
        assert_eq!(s1.text.plain_string(), "Start Box");
        assert!((s1.xform.width - 2.5).abs() < 1e-2);
        assert!((s1.xform.height - 1.25).abs() < 1e-2);
        assert!(matches!(s1.style.fill, Some(Fill::Linear { .. })));
    }

    #[test]
    fn writer_zip_mimetype_uncompressed_first_and_manifest_complete() {
        let mut doc = Diagram::new();
        doc.title = "ZIP Spec Check".into();
        doc.comment_authors.push(CommentAuthor {
            id: 1,
            name: "Alice <Author>".into(),
            initials: "AA".into(),
        });
        let png_1x1: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
            0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00,
            0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
            0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
            0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let mid = doc.add_media("image/png", png_1x1.to_vec(), 1, 1).unwrap();
        let mut img = Shape::new_rect(10, 1.0, 1.0, 2.0, 2.0);
        img.name = "Logo".into();
        img.kind = ShapeKind::Foreign { media: Some(mid) };
        doc.pages[0].add_shape(img);

        let bytes = odg::write_bytes(&doc).unwrap();
        // Raw ZIP local file header check per ODF 1.3 §3.3:
        // method == 0, extra_len == 0, name == "mimetype", body == MIME_ODG at offset 38.
        assert_eq!(&bytes[0..4], b"PK\x03\x04");
        assert_eq!(u16::from_le_bytes([bytes[8], bytes[9]]), 0);
        assert_eq!(u16::from_le_bytes([bytes[26], bytes[27]]), 8);
        assert_eq!(u16::from_le_bytes([bytes[28], bytes[29]]), 0);
        assert_eq!(&bytes[30..38], b"mimetype");
        assert_eq!(&bytes[38..38 + MIME_ODG.len()], MIME_ODG.as_bytes());

        let arch = Archive::open(&bytes).unwrap();
        assert_eq!(arch.entries[0].name, "mimetype");
        assert_eq!(arch.entries[0].compressed, MIME_ODG.len() as u64);
        assert_eq!(arch.entries[0].size, MIME_ODG.len() as u64);

        let manifest = String::from_utf8(arch.read_name("META-INF/manifest.xml").unwrap().unwrap()).unwrap();
        assert!(manifest.contains(r#"manifest:full-path="/""#));
        assert!(manifest.contains(r#"manifest:full-path="content.xml""#));
        assert!(manifest.contains(r#"manifest:full-path="styles.xml""#));
        assert!(manifest.contains(r#"manifest:full-path="meta.xml""#));
        assert!(manifest.contains(&format!("Pictures/media{mid}.png")));

        let meta = String::from_utf8(arch.read_name("meta.xml").unwrap().unwrap()).unwrap();
        assert!(meta.contains("<dc:title>ZIP Spec Check</dc:title>"));
        assert!(meta.contains("<dc:creator>Alice &lt;Author&gt;</dc:creator>"));
    }

    #[test]
    fn hostile_hyperlinks_refused_in_reader_and_writer_with_zero_leak() {
        let mut z = crate::zip::ZipWriter::new(Vec::new());
        z.add_stored("mimetype", MIME_ODG.as_bytes()).unwrap();
        let content = br#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0" xmlns:xlink="http://www.w3.org/1999/xlink">
  <office:body><office:drawing><draw:page draw:name="Links">
    <draw:a xlink:type="simple" xlink:href="javascript:alert(1)">
      <draw:rect draw:name="EvilJs" svg:x="1cm" svg:y="1cm" svg:width="2cm" svg:height="1cm"><text:p>JS</text:p></draw:rect>
    </draw:a>
    <draw:a xlink:type="simple" xlink:href="file:///etc/passwd">
      <draw:rect draw:name="EvilFile" svg:x="4cm" svg:y="1cm" svg:width="2cm" svg:height="1cm"><text:p>File</text:p></draw:rect>
    </draw:a>
    <draw:a xlink:type="simple" xlink:href="data:text/html,&lt;script&gt;pwn()&lt;/script&gt;">
      <draw:rect draw:name="EvilData" svg:x="7cm" svg:y="1cm" svg:width="2cm" svg:height="1cm"><text:p>Data</text:p></draw:rect>
    </draw:a>
    <draw:a xlink:type="simple" xlink:href="https://atrium.example/docs">
      <draw:rect draw:name="SafeHttps" svg:x="1cm" svg:y="3cm" svg:width="2cm" svg:height="1cm">
        <text:p><text:a xlink:href="javascript:inline_xss()">Docs</text:a></text:p>
      </draw:rect>
    </draw:a>
  </draw:page></office:drawing></office:body>
</office:document-content>"#;
        z.add("content.xml", content).unwrap();
        let pkg = z.finish().unwrap();

        let (doc, loaded) = odg::read(&pkg).unwrap();
        let p = &doc.pages[0];
        for evil_name in ["EvilJs", "EvilFile", "EvilData"] {
            let sh = p.shapes.iter().find(|s| s.name == evil_name).unwrap();
            assert!(sh.hyperlinks.is_empty(), "{evil_name} retained hyperlink: {:?}", sh.hyperlinks);
        }
        let safe = p.shapes.iter().find(|s| s.name == "SafeHttps").unwrap();
        assert_eq!(safe.hyperlinks.len(), 1);
        assert_eq!(safe.hyperlinks[0].address, "https://atrium.example/docs");

        let lines = loaded.report.lines();
        assert!(lines.iter().any(|l| l.starts_with("inert\t4\t") && l.contains("disallowed ODG hyperlink scheme removed")), "{lines:?}");
        for forbidden in ["javascript:", "alert(1)", "file://", "/etc/passwd", "data:text/html", "pwn()", "inline_xss"] {
            assert!(!lines.iter().any(|l| l.contains(forbidden)), "leaked {forbidden} in {lines:?}");
        }

        // Writer must also refuse hostile links and emit only safe allowlisted schemes.
        let mut out_doc = Diagram::new();
        let mut s = Shape::new_rect(10, 1.0, 1.0, 2.0, 1.0);
        s.name = "MixedLinks".into();
        s.hyperlinks.push(Hyperlink {
            name: "Bad1".into(),
            description: String::new(),
            address: "javascript:alert(99)".into(),
            sub_address: String::new(),
            new_window: true,
        });
        s.hyperlinks.push(Hyperlink {
            name: "Bad2".into(),
            description: String::new(),
            address: "file:///etc/shadow".into(),
            sub_address: String::new(),
            new_window: true,
        });
        s.hyperlinks.push(Hyperlink {
            name: "Good".into(),
            description: String::new(),
            address: "mailto:ops@atrium.example".into(),
            sub_address: String::new(),
            new_window: true,
        });
        out_doc.pages[0].add_shape(s);
        let odg_bytes = odg::write_bytes(&out_doc).unwrap();
        let arch = Archive::open(&odg_bytes).unwrap();
        let xml = String::from_utf8(arch.read_name("content.xml").unwrap().unwrap()).unwrap();
        assert!(!xml.contains("javascript:"));
        assert!(!xml.contains("file://"));
        assert!(!xml.contains("/etc/shadow"));
        assert!(xml.contains(r#"xlink:href="mailto:ops@atrium.example""#));
    }

    #[test]
    fn writer_sanitizes_extreme_floats_and_xml_injection_and_enforces_size_limit() {
        let mut doc = Diagram::new();
        doc.title = "Title ]]> <script>alert(1)</script>\x00\x07".into();
        let mut p = Page::new(1, "Page ]]> <tag>\x1b");
        p.width_in = f64::NAN;
        p.height_in = 1e303;
        p.layers.push(Layer {
            id: 0,
            name: "Layer & <bad> ]]>".into(),
            visible: true,
            print: true,
            ..Default::default()
        });
        let mut s = Shape::new_rect(10, f64::NAN, f64::INFINITY, 1e303, f64::NEG_INFINITY);
        s.xform.angle = f64::NAN;
        s.xform.loc_pin_x = 1e303;
        s.xform.loc_pin_y = f64::NEG_INFINITY;
        s.name = "Box ]]> <script>x</script>\x00".into();
        s.layer_members = vec![0];
        s.style.fill = Some(Fill::Linear {
            stops: vec![
                GradientStop { pos: f32::NAN, color: Color::rgb(10, 20, 30) },
                GradientStop { pos: f32::INFINITY, color: Color::rgb(40, 50, 60) },
            ],
            angle_deg: f64::INFINITY,
        });
        s.style.stroke = Some(Stroke {
            color: Some(Color::rgb(0, 0, 0)),
            width_pt: 1e303,
            rounding_in: f64::NAN,
            ..Default::default()
        });
        s.style.shadow = Some(Shadow {
            color: Color::rgb(0, 0, 0),
            offset_x_in: f64::NAN,
            offset_y_in: 1e303,
            blur_pt: f64::INFINITY,
            opacity: f32::NAN,
        });
        s.text = ShapeText::plain("Body ]]> <script>evil()</script>\x00\x0b");
        p.add_shape(s);
        doc.pages = vec![p];

        let bytes = odg::write_bytes(&doc).unwrap();
        let arch = Archive::open(&bytes).unwrap();
        for part in ["content.xml", "styles.xml", "meta.xml", "META-INF/manifest.xml"] {
            let xml = String::from_utf8(arch.read_name(part).unwrap().unwrap()).unwrap();
            assert!(!xml.contains("NaN"), "{part} contained NaN: {xml}");
            assert!(!xml.contains("infcm") && !xml.contains("infpt") && !xml.contains("Inf"), "{part} contained Inf: {xml}");
            assert!(!xml.contains("]]>"), "{part} contained raw ]]>");
            assert!(!xml.contains("<script>"), "{part} contained raw <script>");
            assert!(!xml.bytes().any(|b| b == 0 || b == 7 || b == 0x0b || b == 0x1b), "{part} contained control byte");
        }
        // Must parse back cleanly through odg::read.
        let (rt, _) = odg::read(&bytes).unwrap();
        assert_eq!(rt.pages.len(), 1);
        assert_eq!(rt.pages[0].shapes.len(), 1);
        let rs = &rt.pages[0].shapes[0];
        assert!(rs.xform.pin_x.is_finite() && rs.xform.pin_y.is_finite());
        assert!(rs.xform.width.is_finite() && rs.xform.height.is_finite());
        assert!(rs.xform.angle.is_finite());

        // Enforce MAX_ODG_EXPORT_BYTES (32 MiB) when embedded media exceeds limit.
        let mut big = Diagram::new();
        let m1 = big.add_media("image/png", vec![0xAA; 16 << 20], 100, 100).unwrap();
        let m2 = big.add_media("image/png", vec![0xBB; 16 << 20], 100, 100).unwrap();
        let m3 = big.add_media("image/png", vec![0xCC; 1 << 20], 100, 100).unwrap();
        for (i, mid) in [m1, m2, m3].into_iter().enumerate() {
            let mut sh = Shape::new_rect(10 + i as u32, 1.0, 1.0, 2.0, 2.0);
            sh.kind = ShapeKind::Foreign { media: Some(mid) };
            big.pages[0].add_shape(sh);
        }
        assert!(odg::write_bytes(&big).is_err());
    }

    #[test]
    fn odg_rich_spans_and_bullet_lists_roundtrip() {
        let styles_xml = r##"<?xml version="1.0" encoding="UTF-8"?>
<office:document-styles xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
  xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
  xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
  xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0"
  office:version="1.3">
  <office:styles>
    <text:list-style style:name="Bullets1">
      <text:list-level-style-bullet text:level="1" text:bullet-char="•"/>
    </text:list-style>
  </office:styles>
  <office:automatic-styles>
    <style:page-layout style:name="PM1">
      <style:page-layout-properties fo:page-width="20cm" fo:page-height="15cm"/>
    </style:page-layout>
  </office:automatic-styles>
  <office:master-styles>
    <style:master-page style:name="Default" style:page-layout-name="PM1"/>
  </office:master-styles>
</office:document-styles>"##;
        let content_xml = r##"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
  xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
  xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
  xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0"
  xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0"
  xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0"
  office:version="1.3">
  <office:automatic-styles>
    <style:style style:name="P_left" style:family="paragraph">
      <style:paragraph-properties fo:text-align="start"/>
    </style:style>
    <style:style style:name="T_bold_red" style:family="text">
      <style:text-properties fo:font-weight="bold" fo:color="#cc0000" fo:font-size="13pt"/>
    </style:style>
    <style:style style:name="T_italic_blue" style:family="text">
      <style:text-properties fo:font-style="italic" fo:color="#0044cc" fo:font-size="11pt"/>
    </style:style>
  </office:automatic-styles>
  <office:body><office:drawing>
    <draw:page draw:name="P1" draw:master-page-name="Default">
      <draw:rect draw:name="Checklist" svg:x="2cm" svg:y="2cm" svg:width="10cm" svg:height="6cm">
        <text:p text:style-name="P_left"><text:span text:style-name="T_bold_red">Overview</text:span></text:p>
        <text:list text:style-name="Bullets1">
          <text:list-item>
            <text:p text:style-name="P_left"><text:span text:style-name="T_bold_red">RedBold </text:span><text:span text:style-name="T_italic_blue">BlueItalic</text:span></text:p>
          </text:list-item>
          <text:list-item>
            <text:p text:style-name="P_left"><text:span text:style-name="T_italic_blue">SecondItem</text:span></text:p>
          </text:list-item>
        </text:list>
      </draw:rect>
    </draw:page>
  </office:drawing></office:body>
</office:document-content>"##;

        let mut zw = crate::zip::ZipWriter::new(Vec::new());
        zw.add_stored("mimetype", MIME_ODG.as_bytes()).unwrap();
        zw.add("styles.xml", styles_xml.as_bytes()).unwrap();
        zw.add("content.xml", content_xml.as_bytes()).unwrap();
        let bytes = zw.finish().unwrap();

        let (doc, _) = odg::read(&bytes).expect("read odg rich spans + list");
        let sh = &doc.pages[0].shapes[0];
        assert_eq!(sh.text.plain_string(), "Overview\n• RedBold BlueItalic\n• SecondItem");
        assert!(sh.text.char_styles.iter().any(|c| c.bold && c.color == Color::rgb(0xCC, 0x00, 0x00)));
        assert!(sh.text.char_styles.iter().any(|c| c.italic && c.color == Color::rgb(0x00, 0x44, 0xCC)));

        // Write back to ODG and verify <text:list> + <text:span> round-trip cleanly.
        let rt_bytes = odg::write_bytes(&doc).expect("write odg rt");
        let arch = Archive::open(&rt_bytes).unwrap();
        let rt_xml = String::from_utf8(arch.read_name("content.xml").unwrap().unwrap()).unwrap();
        assert!(rt_xml.contains("<text:list "), "missing <text:list> on write: {rt_xml}");
        assert!(rt_xml.contains("<text:list-item>"), "missing <text:list-item> on write");

        let (rt_doc, _) = odg::read(&rt_bytes).expect("read odg rt");
        let rt_sh = &rt_doc.pages[0].shapes[0];
        assert_eq!(rt_sh.text.plain_string(), "Overview\n• RedBold BlueItalic\n• SecondItem");
        assert!(rt_sh.text.char_styles.iter().any(|c| c.bold && c.color == Color::rgb(0xCC, 0x00, 0x00)));
        assert!(rt_sh.text.char_styles.iter().any(|c| c.italic && c.color == Color::rgb(0x00, 0x44, 0xCC)));

        // Control/newline bullet-char (`&#10;`) must fall back to '•' rather than injecting newlines.
        let ctrl_styles = styles_xml.replace(r#"text:bullet-char="•""#, r#"text:bullet-char="&#10;""#);
        let mut zw2 = crate::zip::ZipWriter::new(Vec::new());
        zw2.add_stored("mimetype", MIME_ODG.as_bytes()).unwrap();
        zw2.add("styles.xml", ctrl_styles.as_bytes()).unwrap();
        zw2.add("content.xml", content_xml.as_bytes()).unwrap();
        let (ctrl_doc, _) = odg::read(&zw2.finish().unwrap()).expect("read ctrl bullet odg");
        assert_eq!(
            ctrl_doc.pages[0].shapes[0].text.plain_string(),
            "Overview\n• RedBold BlueItalic\n• SecondItem"
        );
    }
}
