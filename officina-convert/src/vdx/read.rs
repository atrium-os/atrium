//! Hardened Visio 2003–2010 XML Drawing (`.vdx`, DatadiagramML) reader
//! (docs/spec/officina-diagram.md §4.1, §4.3).
//!
//! Runs exclusively under `feature = "read"` inside the sandboxed
//! `officina-convert` worker. Enforces every §4.3 hostile-input ceiling before
//! allocation:
//! - `MAX_VDX_BYTES = 64 MiB` input cap
//! - `quick_xml::NsReader` local-name matching for Visio 2003 (`2003/core`) and
//!   2011 (`2011/1/core`) namespaces, refusing all `Event::DocType` declarations
//! - `MAX_PAGES`, `MAX_MASTERS`, `MAX_STYLESHEETS`, `MAX_SHAPES_PER_PAGE`,
//!   `MAX_GROUP_DEPTH`, `MAX_INHERIT_DEPTH` cycle guards (StyleSheets & BackPages)
//! - Strict `NaN`/`Inf` rejection and overflow-safe unit scaling
//! - Bounded base64 `<ForeignData>` decoding (exact decoded size checked BEFORE
//!   allocating, capped at `MAX_MEDIA_BYTES = 16 MiB`), normalized via
//!   `raster::normalize`, and dropped on failure — never stored raw.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use officina_diagram::model::*;
use officina_diagram::shapesheet::{parse_nurbs_formula, parse_polyline_formula};
use officina_diagram::units::{Unit, PT_PER_IN};
use quick_xml::events::{BytesStart, Event};
use quick_xml::name::ResolveResult;
use quick_xml::NsReader;

use super::{NS_VISIO_2003, NS_VISIO_2011, NS_VISIO_2011_ALT};
use crate::raster;
use crate::report::{Kind, Report};
use crate::vsdx::read::{
    alloc_unique_shape_id, apply_control_waypoints, apply_para_bullets, apply_style_cells,
    cell_as_string, infer_connects_from_formulas, inherit_master_properties, is_non_finite_token,
    merge_master_geom_rows, parse_color_cell_with_theme, parse_hex_rgb, push_bounded,
    quick_style_slot, resolve_text_style_ix, resolve_theme_font, sniff_mime, truncate_str,
    ColorRole,
};
use crate::vsdx::visio_bullet_str;
use crate::xml;

/// Maximum input `.vdx` file size accepted (`64 MiB`).
pub const MAX_VDX_BYTES: usize = 64 << 20;
/// Maximum total decoded XML text bytes retained across the document.
const MAX_PART_TEXT: usize = 64 << 20;
/// Maximum non-whitespace base64 chars that can decode to `<= MAX_MEDIA_BYTES` (16 MiB).
const MAX_FOREIGN_B64_CHARS: usize = (MAX_MEDIA_BYTES.div_ceil(3)) * 4;
/// Maximum raw bytes (including whitespace/newlines) buffered inside one `<ForeignData>`.
const MAX_FOREIGN_RAW_BYTES: usize = 24 << 20;
/// Maximum palette / face-name entries accepted.
const MAX_PALETTE: usize = 4_096;
/// Maximum attributes accepted on a single XML element.
const MAX_ATTRS: usize = 256;
/// Wire-compatible text run limit matching `officina-diagram/src/native.rs`.
const MAX_TEXT_RUNS: usize = 65_536;

#[derive(Debug)]
pub enum VdxError {
    Xml(String),
    Bad(String),
    Limit(String),
}

impl fmt::Display for VdxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VdxError::Xml(e) => write!(f, "damaged VDX XML: {e}"),
            VdxError::Bad(e) => write!(f, "not a VDX drawing this can read: {e}"),
            VdxError::Limit(e) => write!(f, "VDX limit exceeded: {e}"),
        }
    }
}

impl std::error::Error for VdxError {}

/// Statistics and structured fidelity report returned alongside a read diagram.
#[derive(Debug, Default)]
pub struct Loaded {
    pub report: Report,
    pub pages: u64,
    pub shapes: u64,
    pub masters: u64,
    pub media: u64,
}

// ── Bounded Namespace-Aware XML Tree (`quick_xml::NsReader`) ─────────────────

#[derive(Debug, Clone)]
struct VdxAttr {
    local: String,
    val: String,
}

#[derive(Debug, Clone, Default)]
struct VdxEl {
    local: String,
    ns: Option<String>,
    attrs: Vec<VdxAttr>,
    kids: Vec<VdxNode>,
    /// Set when `<ForeignData>` base64 exceeds `MAX_MEDIA_BYTES` during streaming;
    /// buffered text is discarded immediately to avoid memory blowup.
    oversized_foreign: bool,
    foreign_non_ws: usize,
    foreign_raw_bytes: usize,
}

#[derive(Debug, Clone)]
enum VdxNode {
    El(VdxEl),
    Text(String),
}

impl VdxEl {
    fn attr(&self, local_name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| a.local == local_name)
            .map(|a| a.val.as_str())
    }

    fn els(&self) -> impl Iterator<Item = &VdxEl> {
        self.kids.iter().filter_map(|n| match n {
            VdxNode::El(e) => Some(e),
            VdxNode::Text(_) => None,
        })
    }

    fn child(&self, local_name: &str) -> Option<&VdxEl> {
        self.els().find(|e| e.local == local_name)
    }

    fn children<'a>(&'a self, local_name: &'a str) -> impl Iterator<Item = &'a VdxEl> + 'a {
        self.els().filter(move |e| e.local == local_name)
    }

    fn text_bounded(&self, cap: usize) -> String {
        let mut s = String::new();
        self.text_into(&mut s, cap);
        s
    }

    fn text_into(&self, s: &mut String, cap: usize) {
        for k in &self.kids {
            if s.len() >= cap {
                break;
            }
            match k {
                VdxNode::Text(t) => push_bounded(s, t, cap),
                VdxNode::El(e) => e.text_into(s, cap),
            }
        }
    }
}

fn parse_start(e: &BytesStart<'_>, ns: ResolveResult<'_>) -> Result<VdxEl, VdxError> {
    let local = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
    let ns_str = match ns {
        ResolveResult::Bound(b) => Some(String::from_utf8_lossy(b.as_ref()).into_owned()),
        ResolveResult::Unbound | ResolveResult::Unknown(_) => None,
    };
    let mut attrs = Vec::new();
    for a in e.attributes() {
        let a = a.map_err(|err| VdxError::Xml(err.to_string()))?;
        if attrs.len() >= MAX_ATTRS {
            return Err(VdxError::Limit(format!("too many attributes on <{local}>")));
        }
        let a_local = String::from_utf8_lossy(a.key.local_name().as_ref()).into_owned();
        let val = a
            .unescape_value()
            .map_err(|err| VdxError::Xml(err.to_string()))?
            .into_owned();
        attrs.push(VdxAttr { local: a_local, val });
    }
    Ok(VdxEl {
        local,
        ns: ns_str,
        attrs,
        kids: Vec::new(),
        oversized_foreign: false,
        foreign_non_ws: 0,
        foreign_raw_bytes: 0,
    })
}

fn parse_vdx_xml(data: &[u8]) -> Result<VdxEl, VdxError> {
    if data.len() > MAX_VDX_BYTES {
        return Err(VdxError::Limit(format!(
            "VDX input exceeds {} MiB limit",
            MAX_VDX_BYTES >> 20
        )));
    }
    let mut r = NsReader::from_reader(data);
    r.config_mut().trim_text(false);
    let mut stack: Vec<VdxEl> = vec![VdxEl { local: "#document".into(), ..Default::default() }];
    let mut count = 0usize;
    let mut text_bytes = 0usize;
    let mut buf = Vec::new();

    loop {
        let (ns, ev) = r
            .read_resolved_event_into(&mut buf)
            .map_err(|e| VdxError::Xml(e.to_string()))?;
        match ev {
            Event::DocType(_) => {
                return Err(VdxError::Xml("DOCTYPE is not permitted in VDX".into()));
            }
            Event::Start(e) => {
                count += 1;
                if count > xml::MAX_ELEMENTS || stack.len() > xml::MAX_DEPTH {
                    return Err(VdxError::Limit("VDX exceeds XML element/depth limit".into()));
                }
                stack.push(parse_start(&e, ns)?);
            }
            Event::Empty(e) => {
                count += 1;
                if count > xml::MAX_ELEMENTS {
                    return Err(VdxError::Limit("VDX exceeds XML element limit".into()));
                }
                let el = parse_start(&e, ns)?;
                let parent = stack
                    .last_mut()
                    .ok_or_else(|| VdxError::Xml("malformed XML stack".into()))?;
                parent.kids.push(VdxNode::El(el));
            }
            Event::End(_) => {
                if stack.len() < 2 {
                    return Err(VdxError::Xml("unbalanced end tag".into()));
                }
                let el = stack
                    .pop()
                    .ok_or_else(|| VdxError::Xml("unbalanced end tag".into()))?;
                let parent = stack
                    .last_mut()
                    .ok_or_else(|| VdxError::Xml("unbalanced end tag".into()))?;
                parent.kids.push(VdxNode::El(el));
            }
            Event::Text(t) => {
                // Discard inert `<VBProjectData>` body text immediately during streaming so
                // embedded VBA base64 blobs never consume DOM memory or text budget.
                if stack.iter().any(|el| el.local == "VBProjectData") {
                    buf.clear();
                    continue;
                }
                let s = t.unescape().map_err(|e| VdxError::Xml(e.to_string()))?;
                if stack.len() > 1 {
                    if let Some(parent) = stack.last_mut() {
                        if parent.local == "ForeignData" {
                            append_foreign_text(parent, &s);
                        } else {
                            text_bytes = text_bytes.saturating_add(s.len());
                            if text_bytes > MAX_PART_TEXT {
                                return Err(VdxError::Limit("VDX text content exceeds limit".into()));
                            }
                            parent.kids.push(VdxNode::Text(s.into_owned()));
                        }
                    }
                }
            }
            Event::CData(t) => {
                if stack.iter().any(|el| el.local == "VBProjectData") {
                    buf.clear();
                    continue;
                }
                let raw = t.into_inner();
                let s = String::from_utf8_lossy(&raw);
                if stack.len() > 1 {
                    if let Some(parent) = stack.last_mut() {
                        if parent.local == "ForeignData" {
                            append_foreign_text(parent, &s);
                        } else {
                            text_bytes = text_bytes.saturating_add(s.len());
                            if text_bytes > MAX_PART_TEXT {
                                return Err(VdxError::Limit("VDX CDATA content exceeds limit".into()));
                            }
                            parent.kids.push(VdxNode::Text(s.into_owned()));
                        }
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }

    if stack.len() != 1 {
        return Err(VdxError::Xml("unclosed XML element".into()));
    }
    let doc = stack
        .pop()
        .ok_or_else(|| VdxError::Xml("empty XML".into()))?;
    doc.kids
        .into_iter()
        .find_map(|n| match n {
            VdxNode::El(e) => Some(e),
            VdxNode::Text(_) => None,
        })
        .ok_or_else(|| VdxError::Xml("no root element".into()))
}

/// Bounds `<ForeignData>` base64 buffering during streaming so an oversized
/// inline image never causes a >16 MiB decoded allocation.
fn append_foreign_text(parent: &mut VdxEl, s: &str) {
    if parent.oversized_foreign {
        return;
    }
    let non_ws = s.bytes().filter(|b| !b.is_ascii_whitespace()).count();
    parent.foreign_non_ws = parent.foreign_non_ws.saturating_add(non_ws);
    parent.foreign_raw_bytes = parent.foreign_raw_bytes.saturating_add(s.len());
    if parent.foreign_non_ws > MAX_FOREIGN_B64_CHARS
        || parent.foreign_raw_bytes > MAX_FOREIGN_RAW_BYTES
    {
        parent.oversized_foreign = true;
        parent.kids.clear();
        return;
    }
    parent.kids.push(VdxNode::Text(s.to_string()));
}

fn check_vdx_root(root: &VdxEl) -> Result<(), VdxError> {
    if root.local != "VisioDocument" {
        return Err(VdxError::Bad(format!(
            "expected <VisioDocument> root element, got <{}>",
            root.local
        )));
    }
    if let Some(ns) = &root.ns {
        if ns != NS_VISIO_2003
            && ns != NS_VISIO_2011
            && ns != NS_VISIO_2011_ALT
            && ns != crate::vsdx::NS_VISIO_2012
        {
            return Err(VdxError::Bad(format!("unexpected VDX XML namespace: {ns}")));
        }
    }
    Ok(())
}

// ── Public Entry Point ───────────────────────────────────────────────────────

/// Reads a Visio 2003–2010 XML Drawing (`.vdx`, DatadiagramML) into a [`Diagram`].
pub fn read(data: &[u8]) -> Result<(Diagram, Loaded), VdxError> {
    let root = parse_vdx_xml(data)?;
    check_vdx_root(&root)?;
    let mut ctx = VdxReader::new();
    ctx.parse_document(&root)?;
    Ok((ctx.doc, ctx.loaded))
}

// ── VDX Reader State ─────────────────────────────────────────────────────────

struct VdxReader {
    doc: Diagram,
    loaded: Loaded,
    face_by_id: HashMap<u32, String>,
    media_total_bytes: usize,
}

impl VdxReader {
    fn new() -> Self {
        let mut doc = Diagram::new();
        doc.pages.clear();
        doc.next_id = 1;
        VdxReader {
            doc,
            loaded: Loaded::default(),
            face_by_id: HashMap::new(),
            media_total_bytes: 0,
        }
    }

    fn parse_document(&mut self, root: &VdxEl) -> Result<(), VdxError> {
        // `<DocumentProperties>` -> `<Title>`
        if let Some(props) = root.child("DocumentProperties") {
            if let Some(title_el) = props.child("Title") {
                let title = title_el.text_bounded(MAX_NAME_BYTES).trim().to_string();
                if !title.is_empty() {
                    self.doc.title = truncate_str(&title, MAX_NAME_BYTES);
                }
            }
        }

        // `<DocumentSettings>`
        if let Some(settings) = root.child("DocumentSettings") {
            for attr in &settings.attrs {
                if self.doc.doc_cells.len() >= MAX_OPAQUE_CELLS_PER_SHAPE {
                    self.loaded
                        .report
                        .note(Kind::Dropped, "DocumentSettings attributes beyond limit");
                    break;
                }
                let key = format!("DocumentSettings.{}", truncate_str(&attr.local, 128));
                self.doc
                    .doc_cells
                    .entry(key)
                    .or_insert_with(|| Cell::str(truncate_str(&attr.val, MAX_NAME_BYTES)));
            }
        }

        // `<Colors>`
        if let Some(colors) = root.child("Colors") {
            let mut entries: Vec<(usize, u32)> = Vec::new();
            for ce in colors.children("ColorEntry") {
                if entries.len() >= MAX_PALETTE {
                    return Err(VdxError::Limit("Colors palette exceeds limit".into()));
                }
                let Some(ix) = ce.attr("IX").and_then(|s| s.parse::<usize>().ok()) else {
                    continue;
                };
                if ix >= MAX_PALETTE {
                    continue;
                }
                if let Some(rgb) = ce.attr("RGB").and_then(parse_hex_rgb) {
                    entries.push((ix, rgb));
                }
            }
            if !entries.is_empty() {
                let max_ix = entries.iter().map(|(ix, _)| *ix).max().unwrap_or(0);
                if self.doc.palette.len() <= max_ix {
                    self.doc.palette.resize(max_ix + 1, 0x000000);
                }
                for (ix, rgb) in entries {
                    if let Some(slot) = self.doc.palette.get_mut(ix) {
                        *slot = rgb;
                    }
                }
            }
        }

        // `<FaceNames>`
        if let Some(faces) = root.child("FaceNames") {
            self.doc.face_names.clear();
            for f in faces.children("FaceName") {
                if self.doc.face_names.len() >= MAX_PALETTE {
                    return Err(VdxError::Limit("FaceNames exceeds limit".into()));
                }
                let id = f.attr("ID").and_then(|s| s.parse::<u32>().ok());
                let name = f
                    .attr("Name")
                    .or_else(|| f.attr("NameU"))
                    .unwrap_or("")
                    .trim();
                if name.is_empty() {
                    continue;
                }
                let name = truncate_str(name, MAX_NAME_BYTES);
                if let Some(id) = id {
                    self.face_by_id.insert(id, name.clone());
                }
                self.doc.face_names.push(name);
            }
        }

        // `<StyleSheets>`
        if let Some(sheets) = root.child("StyleSheets") {
            for ss_el in sheets.children("StyleSheet") {
                if self.doc.style_sheets.len() >= MAX_STYLESHEETS {
                    return Err(VdxError::Limit("exceeds MAX_STYLESHEETS".into()));
                }
                let ss = self.parse_stylesheet(ss_el)?;
                self.doc.style_sheets.push(ss);
            }
            self.guard_stylesheet_cycles();
        }

        // `<DocumentSheet>`
        if let Some(ds) = root.child("DocumentSheet") {
            for child in ds.els() {
                if self.doc.doc_cells.len() >= MAX_OPAQUE_CELLS_PER_SHAPE {
                    self.loaded
                        .report
                        .note(Kind::Dropped, "DocumentSheet cells beyond limit");
                    break;
                }
                if child.local == "User" {
                    if let Some(uname) = child.attr("NameU").or_else(|| child.attr("Name")) {
                        if let Some(val_el) = child.child("Value") {
                            let c = parse_vdx_cell(val_el, "Value", &mut self.loaded.report)?;
                            let key = truncate_str(&format!("User.{uname}"), MAX_NAME_BYTES);
                            self.doc.doc_cells.insert(key, c);
                        }
                    }
                } else if child.els().next().is_none() {
                    let name = truncate_str(&child.local, MAX_NAME_BYTES);
                    let c = parse_vdx_cell(child, &name, &mut self.loaded.report)?;
                    self.doc.doc_cells.insert(name, c);
                }
            }
        }

        // Report inert active content (spec §3 #3: never execute or silently drop).
        if root.child("VBProjectData").is_some() {
            self.loaded.report.note(
                Kind::Inert,
                "VBA macros in VDX (<VBProjectData>; dropped and never executed)",
            );
        }
        if root.child("DataConnections").is_some() || root.child("DataRecordSets").is_some() {
            self.loaded.report.note(
                Kind::Inert,
                "external data connections/recordsets in VDX (kept inert; cached values remain editable)",
            );
        }

        // `<Masters>`
        if let Some(masters_el) = root.child("Masters") {
            self.parse_masters(masters_el)?;
        }

        // `<Pages>`
        if let Some(pages_el) = root.child("Pages") {
            self.parse_pages(pages_el)?;
        }

        // Recompute `next_id` strictly above all observed IDs.
        let mut max_id = 1u32;
        for p in &self.doc.pages {
            max_id = max_id.max(p.id);
            for s in &p.shapes {
                max_id = max_id.max(s.id);
            }
        }
        for m in &self.doc.masters {
            max_id = max_id.max(m.id);
        }
        for media in &self.doc.media {
            max_id = max_id.max(media.id);
        }
        self.doc.next_id = max_id.saturating_add(1);

        self.loaded.pages = self.doc.pages.len() as u64;
        self.loaded.masters = self.doc.masters.len() as u64;
        self.loaded.media = self.doc.media.len() as u64;
        Ok(())
    }

    fn parse_stylesheet(&mut self, el: &VdxEl) -> Result<StyleSheet, VdxError> {
        let id = el.attr("ID").and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        let name = truncate_str(
            el.attr("Name").or_else(|| el.attr("NameU")).unwrap_or(""),
            MAX_NAME_BYTES,
        );
        let line_style = el.attr("LineStyle").and_then(|s| s.parse::<u32>().ok());
        let fill_style = el.attr("FillStyle").and_then(|s| s.parse::<u32>().ok());
        let text_style = el.attr("TextStyle").and_then(|s| s.parse::<u32>().ok());

        let mut cells = BTreeMap::new();
        for section in el.els() {
            match section.local.as_str() {
                "Line" | "Fill" | "TextBlock" | "Misc" | "Layout" | "ShapeLayout" => {
                    for cell_el in section.els() {
                        if cells.len() >= MAX_OPAQUE_CELLS_PER_SHAPE {
                            self.loaded
                                .report
                                .note(Kind::Dropped, "StyleSheet cells beyond limit");
                            break;
                        }
                        let cname = truncate_str(&cell_el.local, MAX_NAME_BYTES);
                        let c = parse_vdx_cell(cell_el, &cname, &mut self.loaded.report)?;
                        cells.insert(cname, c);
                    }
                }
                _ => {}
            }
        }
        let mut style = ShapeStyle {
            line_style,
            fill_style,
            text_style,
            ..Default::default()
        };
        apply_style_cells(&cells, &self.doc.theme, &mut style);
        Ok(StyleSheet { id, name, line_style, fill_style, text_style, style, cells })
    }

    /// Detects and breaks cycles / excessive inheritance depth (`> MAX_INHERIT_DEPTH`)
    /// independently across `LineStyle`, `FillStyle`, and `TextStyle`.
    fn guard_stylesheet_cycles(&mut self) {
        let by_id: HashMap<StyleId, (Option<StyleId>, Option<StyleId>, Option<StyleId>)> = self
            .doc
            .style_sheets
            .iter()
            .map(|ss| (ss.id, (ss.line_style, ss.fill_style, ss.text_style)))
            .collect();

        let mut bad_line = Vec::new();
        let mut bad_fill = Vec::new();
        let mut bad_text = Vec::new();

        for ss in &self.doc.style_sheets {
            for channel in 0..3 {
                let mut cur = match channel {
                    0 => ss.line_style,
                    1 => ss.fill_style,
                    _ => ss.text_style,
                };
                let mut seen = HashSet::new();
                seen.insert(ss.id);
                let mut steps = 0usize;
                while let Some(next_id) = cur {
                    steps += 1;
                    if !seen.insert(next_id) || steps > MAX_INHERIT_DEPTH {
                        match channel {
                            0 => bad_line.push(ss.id),
                            1 => bad_fill.push(ss.id),
                            _ => bad_text.push(ss.id),
                        }
                        break;
                    }
                    cur = by_id.get(&next_id).and_then(|t| match channel {
                        0 => t.0,
                        1 => t.1,
                        _ => t.2,
                    });
                }
            }
        }

        for ss in &mut self.doc.style_sheets {
            if bad_line.contains(&ss.id) {
                ss.line_style = None;
                ss.style.line_style = None;
                self.loaded.report.note_at(
                    Kind::Approximate,
                    "cyclic or deep StyleSheet LineStyle chain broken",
                    || format!("StyleSheet {}", ss.id),
                );
            }
            if bad_fill.contains(&ss.id) {
                ss.fill_style = None;
                ss.style.fill_style = None;
                self.loaded.report.note_at(
                    Kind::Approximate,
                    "cyclic or deep StyleSheet FillStyle chain broken",
                    || format!("StyleSheet {}", ss.id),
                );
            }
            if bad_text.contains(&ss.id) {
                ss.text_style = None;
                ss.style.text_style = None;
                self.loaded.report.note_at(
                    Kind::Approximate,
                    "cyclic or deep StyleSheet TextStyle chain broken",
                    || format!("StyleSheet {}", ss.id),
                );
            }
        }
    }

    fn parse_masters(&mut self, masters_el: &VdxEl) -> Result<(), VdxError> {
        for m_el in masters_el.children("Master") {
            if self.doc.masters.len() >= MAX_MASTERS {
                return Err(VdxError::Limit("exceeds MAX_MASTERS".into()));
            }
            let id = m_el.attr("ID").and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
            let name = truncate_str(
                m_el.attr("Name").or_else(|| m_el.attr("NameU")).unwrap_or(""),
                MAX_NAME_BYTES,
            );
            let prompt = truncate_str(m_el.attr("Prompt").unwrap_or(""), MAX_NAME_BYTES);
            let unique_id = truncate_str(m_el.attr("UniqueID").unwrap_or(""), MAX_NAME_BYTES);
            let master_type = match m_el.attr("MasterType").unwrap_or("1") {
                "2" | "DataGraphic" => MasterType::DataGraphic,
                "3" | "Theme" => MasterType::Theme,
                _ => MasterType::Normal,
            };

            let mut shapes = Vec::new();
            let mut root_shapes = Vec::new();
            let mut used_ids = HashSet::new();
            let mut next_fallback_id = 1u32;
            let mut shape_count = 0usize;

            if let Some(shapes_el) = m_el.child("Shapes") {
                for sh_el in shapes_el.children("Shape") {
                    let sid = self.parse_shape_tree(
                        sh_el,
                        &mut shapes,
                        &mut used_ids,
                        &mut next_fallback_id,
                        &mut shape_count,
                        MAX_MASTERS,
                        0,
                        None,
                    )?;
                    root_shapes.push(sid);
                }
            }
            shapes.sort_by_key(|s| s.id);
            self.doc.masters.push(Master {
                id,
                name,
                prompt,
                unique_id,
                master_type,
                shapes,
                root_shapes,
                icon_png: None,
            });
        }
        Ok(())
    }

    fn parse_pages(&mut self, pages_el: &VdxEl) -> Result<(), VdxError> {
        for page_el in pages_el.children("Page") {
            if self.doc.pages.len() >= MAX_PAGES {
                return Err(VdxError::Limit("exceeds MAX_PAGES".into()));
            }
            let id = page_el.attr("ID").and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
            let name = truncate_str(
                page_el.attr("Name").or_else(|| page_el.attr("NameU")).unwrap_or("Page"),
                MAX_NAME_BYTES,
            );
            let mut page = Page::new(id, name);
            page.is_background = matches!(
                page_el.attr("Background"),
                Some("1") | Some("true") | Some("True")
            );
            page.back_page = page_el.attr("BackPage").and_then(|s| s.parse::<u32>().ok());

            if let Some(ps_el) = page_el.child("PageSheet") {
                self.parse_page_sheet(ps_el, &mut page)?;
            }

            let mut used_ids = HashSet::new();
            let mut next_fallback_id = 1u32;
            let mut shape_count = 0usize;
            if let Some(shapes_el) = page_el.child("Shapes") {
                for sh_el in shapes_el.children("Shape") {
                    let sid = self.parse_shape_tree(
                        sh_el,
                        &mut page.shapes,
                        &mut used_ids,
                        &mut next_fallback_id,
                        &mut shape_count,
                        MAX_SHAPES_PER_PAGE,
                        0,
                        None,
                    )?;
                    page.top_level.push(sid);
                }
            }

            if let Some(connects_el) = page_el.child("Connects") {
                for c_el in connects_el.children("Connect") {
                    if page.connects.len() >= MAX_CONNECTS {
                        return Err(VdxError::Limit("exceeds MAX_CONNECTS".into()));
                    }
                    let Some(from_sheet) =
                        c_el.attr("FromSheet").and_then(|s| s.parse::<u32>().ok())
                    else {
                        continue;
                    };
                    let Some(to_sheet) = c_el.attr("ToSheet").and_then(|s| s.parse::<u32>().ok())
                    else {
                        continue;
                    };
                    let from_cell = truncate_str(c_el.attr("FromCell").unwrap_or(""), MAX_NAME_BYTES);
                    let to_cell = truncate_str(c_el.attr("ToCell").unwrap_or(""), MAX_NAME_BYTES);
                    let from_part = c_el
                        .attr("FromPart")
                        .and_then(|s| s.parse::<i32>().ok())
                        .unwrap_or(0);
                    let to_part = c_el
                        .attr("ToPart")
                        .and_then(|s| s.parse::<i32>().ok())
                        .unwrap_or(0);
                    page.connects.push(Connect {
                        from_sheet,
                        from_cell,
                        from_part,
                        to_sheet,
                        to_cell,
                        to_part,
                    });
                }
            }

            page.shapes.sort_by_key(|s| s.id);
            infer_connects_from_formulas(&mut page);
            self.loaded.shapes = self.loaded.shapes.saturating_add(page.shapes.len() as u64);
            self.doc.pages.push(page);
        }

        self.guard_backpage_cycles();
        Ok(())
    }

    fn guard_backpage_cycles(&mut self) {
        let by_id: HashMap<PageId, Option<PageId>> =
            self.doc.pages.iter().map(|p| (p.id, p.back_page)).collect();
        let mut to_clear = Vec::new();

        for p in &self.doc.pages {
            let mut cur = p.back_page;
            let mut seen = HashSet::new();
            seen.insert(p.id);
            let mut steps = 0usize;
            while let Some(bp) = cur {
                steps += 1;
                if !seen.insert(bp) || steps > MAX_INHERIT_DEPTH {
                    to_clear.push(p.id);
                    break;
                }
                cur = by_id.get(&bp).copied().flatten();
            }
        }

        for p in &mut self.doc.pages {
            if to_clear.contains(&p.id) {
                p.back_page = None;
                self.loaded.report.note_at(
                    Kind::Approximate,
                    "cyclic or deep BackPage chain broken",
                    || format!("Page {} ({})", p.id, p.name),
                );
            }
        }
    }

    fn parse_page_sheet(&mut self, ps_el: &VdxEl, page: &mut Page) -> Result<(), VdxError> {
        for sec in ps_el.els() {
            match sec.local.as_str() {
                "PageProps" | "PageLayout" | "RulerGrid" => {
                    for cell_el in sec.els() {
                        if page.cells.len() >= MAX_OPAQUE_CELLS_PER_SHAPE {
                            self.loaded
                                .report
                                .note(Kind::Dropped, "PageSheet cells beyond limit");
                            break;
                        }
                        let name = truncate_str(&cell_el.local, MAX_NAME_BYTES);
                        let cell = parse_vdx_cell(cell_el, &name, &mut self.loaded.report)?;
                        apply_page_cell(&name, &cell, page);
                        page.cells.insert(name, cell);
                    }
                }
                "Layer" => {
                    if page.layers.len() >= MAX_LAYERS {
                        return Err(VdxError::Limit("exceeds MAX_LAYERS".into()));
                    }
                    let id = sec
                        .attr("IX")
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(page.layers.len() as u32);
                    let mut layer = Layer { id, ..Default::default() };
                    for c_el in sec.els() {
                        let cn = c_el.local.as_str();
                        let c = parse_vdx_cell(c_el, cn, &mut self.loaded.report)?;
                        match cn {
                            "Name" => {
                                layer.name = truncate_str(&cell_as_string(&c), MAX_NAME_BYTES);
                            }
                            "Color" => {
                                let raw = cell_as_string(&c);
                                if raw.trim() == "255" {
                                    layer.color = None;
                                } else if let Some(rgb) = parse_hex_rgb(&raw) {
                                    layer.color = Some(rgb);
                                } else if let Ok(idx) = raw.trim().parse::<usize>() {
                                    layer.color = self.doc.palette.get(idx).copied();
                                }
                            }
                            "Visible" => layer.visible = c.val.as_bool(),
                            "Print" => layer.print = c.val.as_bool(),
                            "Active" => layer.active = c.val.as_bool(),
                            "Lock" => layer.lock = c.val.as_bool(),
                            "Snap" => layer.snap = c.val.as_bool(),
                            "Glue" => layer.glue = c.val.as_bool(),
                            _ => {}
                        }
                    }
                    page.layers.push(layer);
                }
                _ => {}
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_shape_tree(
        &mut self,
        el: &VdxEl,
        out_shapes: &mut Vec<Shape>,
        used_ids: &mut HashSet<ShapeId>,
        next_fallback_id: &mut u32,
        shape_count: &mut usize,
        max_shapes: usize,
        depth: usize,
        inherited_master: Option<MasterId>,
    ) -> Result<ShapeId, VdxError> {
        if depth > MAX_GROUP_DEPTH {
            return Err(VdxError::Limit("exceeds MAX_GROUP_DEPTH".into()));
        }
        *shape_count += 1;
        if *shape_count > max_shapes {
            return Err(VdxError::Limit("exceeds shape count limit".into()));
        }

        let raw_id = el
            .attr("ID")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(*shape_count as u32);
        let id = alloc_unique_shape_id(raw_id, used_ids, next_fallback_id);

        let default_name = format!("Shape.{id}");
        let name = truncate_str(
            el.attr("Name")
                .or_else(|| el.attr("NameU"))
                .unwrap_or(&default_name),
            MAX_NAME_BYTES,
        );
        let master_id = el.attr("Master").and_then(|s| s.parse::<u32>().ok());
        let master_shape_id = el.attr("MasterShape").and_then(|s| s.parse::<u32>().ok());
        let enclosing_master = master_id.or(inherited_master);

        let kind = match el.attr("Type").unwrap_or("Shape") {
            "Group" => ShapeKind::Group,
            "Guide" => ShapeKind::Guide,
            "Foreign" => ShapeKind::Foreign { media: None },
            _ => ShapeKind::Shape,
        };

        let mut shape = Shape {
            id,
            name,
            master_id,
            master_shape_id,
            kind,
            is_1d: false,
            xform: Xform2D::default(),
            line_1d: None,
            geoms: Vec::new(),
            style: ShapeStyle {
                line_style: el.attr("LineStyle").and_then(|s| s.parse::<u32>().ok()),
                fill_style: el.attr("FillStyle").and_then(|s| s.parse::<u32>().ok()),
                text_style: el.attr("TextStyle").and_then(|s| s.parse::<u32>().ok()),
                ..Default::default()
            },
            text: ShapeText::default(),
            connection_points: Vec::new(),
            controls: Vec::new(),
            layer_members: Vec::new(),
            properties: Vec::new(),
            hyperlinks: Vec::new(),
            structure: Structure::default(),
            data_graphic: None,
            children: Vec::new(),
            cells: BTreeMap::new(),
            opaque_cells: BTreeMap::new(),
            opaque_sections: Vec::new(),
        };

        // Inherit base xform & 1D defaults from the referenced master shape when available.
        if let Some(m_id) = enclosing_master {
            if let Some(m) = self.doc.master(m_id) {
                let target = match master_shape_id {
                    Some(msid) => m.find_shape(msid),
                    None => m.root_shape(),
                };
                if let Some(ms) = target {
                    shape.xform = ms.xform;
                    shape.is_1d = ms.is_1d;
                    shape.line_1d = ms.line_1d;
                }
            }
        }

        let mut has_1d_cell = false;
        let mut explicit_xf: u8 = 0;
        let mut line1d = shape.line_1d.unwrap_or_default();
        let mut txt_xf: Option<TextTransform> = None;
        let mut user_rows: BTreeMap<String, Cell> = BTreeMap::new();
        let mut char_els: Vec<&VdxEl> = Vec::new();
        let mut text_els: Vec<&VdxEl> = Vec::new();
        let mut para_bullets: HashMap<u32, String> = HashMap::new();
        let mut del_prop_names: HashSet<String> = HashSet::new();
        let mut child_shapes_els: Vec<&VdxEl> = Vec::new();

        for sec in el.els() {
            match sec.local.as_str() {
                "XForm" => {
                    for c_el in sec.els() {
                        let cname = truncate_str(&c_el.local, MAX_NAME_BYTES);
                        let cell = parse_vdx_cell(c_el, &cname, &mut self.loaded.report)?;
                        if cell.val.as_f64().is_some() {
                            match cname.as_str() {
                                "PinX" => explicit_xf |= 1 << 0,
                                "PinY" => explicit_xf |= 1 << 1,
                                "LocPinX" => explicit_xf |= 1 << 2,
                                "LocPinY" => explicit_xf |= 1 << 3,
                                "Width" => explicit_xf |= 1 << 4,
                                "Height" => explicit_xf |= 1 << 5,
                                "Angle" => explicit_xf |= 1 << 6,
                                _ => {}
                            }
                        }
                        match cname.as_str() {
                            "PinX" => if let Some(v) = cell.val.as_f64() { shape.xform.pin_x = v; },
                            "PinY" => if let Some(v) = cell.val.as_f64() { shape.xform.pin_y = v; },
                            "LocPinX" => if let Some(v) = cell.val.as_f64() { shape.xform.loc_pin_x = v; },
                            "LocPinY" => if let Some(v) = cell.val.as_f64() { shape.xform.loc_pin_y = v; },
                            "Width" => if let Some(v) = cell.val.as_f64() { shape.xform.width = v; },
                            "Height" => if let Some(v) = cell.val.as_f64() { shape.xform.height = v; },
                            "Angle" => if let Some(v) = cell.val.as_f64() { shape.xform.angle = v; },
                            "FlipX" => if !matches!(cell.val, CellVal::Empty) { shape.xform.flip_x = cell.val.as_bool(); },
                            "FlipY" => if !matches!(cell.val, CellVal::Empty) { shape.xform.flip_y = cell.val.as_bool(); },
                            _ => {}
                        }
                        insert_shape_cell(&mut shape, cname, cell, &mut self.loaded.report);
                    }
                }
                "XForm1D" => {
                    for c_el in sec.els() {
                        let cname = truncate_str(&c_el.local, MAX_NAME_BYTES);
                        let cell = parse_vdx_cell(c_el, &cname, &mut self.loaded.report)?;
                        match cname.as_str() {
                            "BeginX" => if let Some(v) = cell.val.as_f64() { line1d.begin_x = v; has_1d_cell = true; },
                            "BeginY" => if let Some(v) = cell.val.as_f64() { line1d.begin_y = v; has_1d_cell = true; },
                            "EndX" => if let Some(v) = cell.val.as_f64() { line1d.end_x = v; has_1d_cell = true; },
                            "EndY" => if let Some(v) = cell.val.as_f64() { line1d.end_y = v; has_1d_cell = true; },
                            _ => {}
                        }
                        insert_shape_cell(&mut shape, cname, cell, &mut self.loaded.report);
                    }
                }
                "Line" | "Fill" | "TextBlock" | "Foreign" | "Event" => {
                    for c_el in sec.els() {
                        let mut cname = truncate_str(&c_el.local, MAX_NAME_BYTES);
                        // DatadiagramML aliases `ShapeShdwOffsetX/Y` -> `ShdwOffsetX/Y`.
                        if cname == "ShapeShdwOffsetX" {
                            cname = "ShdwOffsetX".into();
                        } else if cname == "ShapeShdwOffsetY" {
                            cname = "ShdwOffsetY".into();
                        }
                        let cell = parse_vdx_cell(c_el, &cname, &mut self.loaded.report)?;
                        insert_shape_cell(&mut shape, cname, cell, &mut self.loaded.report);
                    }
                }
                "Misc" | "Layout" | "ShapeLayout" => {
                    for c_el in sec.els() {
                        let cname = truncate_str(&c_el.local, MAX_NAME_BYTES);
                        let cell = parse_vdx_cell(c_el, &cname, &mut self.loaded.report)?;
                        match cname.as_str() {
                            "ObjType" => if let Some(v) = cell.val.as_f64() { line1d.obj_type = v.round().clamp(0.0, 255.0) as u8; },
                            "ShapeRouteStyle" => if let Some(v) = cell.val.as_f64() { line1d.route_style = v.round().clamp(0.0, 255.0) as u8; },
                            "ConLineRouteExt" => if let Some(v) = cell.val.as_f64() { line1d.route_ext = v.round().clamp(0.0, 255.0) as u8; },
                            "LineJumpCode" => if let Some(v) = cell.val.as_f64() { line1d.line_jump_code = Some(v.round().clamp(0.0, 255.0) as u8); },
                            "ShapeSplit" => if !matches!(cell.val, CellVal::Empty) { line1d.shape_split = cell.val.as_bool(); },
                            "ShapeSplittable" => if !matches!(cell.val, CellVal::Empty) { line1d.shape_splittable = cell.val.as_bool(); },
                            _ => {}
                        }
                        insert_shape_cell(&mut shape, cname, cell, &mut self.loaded.report);
                    }
                }
                "TextXForm" => {
                    let default_txt = TextTransform {
                        pin_x: shape.xform.width * 0.5,
                        pin_y: shape.xform.height * 0.5,
                        loc_pin_x: shape.xform.width * 0.5,
                        loc_pin_y: shape.xform.height * 0.5,
                        width: shape.xform.width,
                        height: shape.xform.height,
                        angle: 0.0,
                    };
                    for c_el in sec.els() {
                        let cname = truncate_str(&c_el.local, MAX_NAME_BYTES);
                        let cell = parse_vdx_cell(c_el, &cname, &mut self.loaded.report)?;
                        match cname.as_str() {
                            "TxtPinX" => if let Some(v) = cell.val.as_f64() { txt_xf.get_or_insert(default_txt).pin_x = v; },
                            "TxtPinY" => if let Some(v) = cell.val.as_f64() { txt_xf.get_or_insert(default_txt).pin_y = v; },
                            "TxtLocPinX" => if let Some(v) = cell.val.as_f64() { txt_xf.get_or_insert(default_txt).loc_pin_x = v; },
                            "TxtLocPinY" => if let Some(v) = cell.val.as_f64() { txt_xf.get_or_insert(default_txt).loc_pin_y = v; },
                            "TxtWidth" => if let Some(v) = cell.val.as_f64() { txt_xf.get_or_insert(default_txt).width = v; },
                            "TxtHeight" => if let Some(v) = cell.val.as_f64() { txt_xf.get_or_insert(default_txt).height = v; },
                            "TxtAngle" => if let Some(v) = cell.val.as_f64() { txt_xf.get_or_insert(default_txt).angle = v; },
                            _ => {}
                        }
                        insert_shape_cell(&mut shape, cname, cell, &mut self.loaded.report);
                    }
                }
                "LayerMem" => {
                    if let Some(lm_el) = sec.child("LayerMember") {
                        let cell = parse_vdx_cell(lm_el, "LayerMember", &mut self.loaded.report)?;
                        let s = cell_as_string(&cell);
                        shape.layer_members.clear();
                        for tok in s.split(';') {
                            if let Ok(lid) = tok.trim().parse::<u32>() {
                                if shape.layer_members.len() < MAX_LAYERS
                                    && !shape.layer_members.contains(&lid)
                                {
                                    shape.layer_members.push(lid);
                                }
                            }
                        }
                        insert_shape_cell(&mut shape, "LayerMember".into(), cell, &mut self.loaded.report);
                    }
                }
                "Char" => {
                    // Defer until shape.cells is populated so QuickStyleFontColor is visible.
                    char_els.push(sec);
                }
                "Para" => {
                    self.parse_para_el(sec, &mut shape.text.para_styles, &mut para_bullets)?;
                }
                "Tabs" => {
                    self.parse_tabs_el(sec, &mut shape.text.tabs)?;
                }
                "Field" => {
                    self.parse_field_el(sec, &mut shape.text.fields)?;
                }
                "Geom" => {
                    if shape.geoms.len() >= MAX_GEOM_SECTIONS {
                        return Err(VdxError::Limit("exceeds MAX_GEOM_SECTIONS".into()));
                    }
                    let gs = self.parse_geom_el(
                        sec,
                        shape.geoms.len() as u32,
                        enclosing_master,
                        master_shape_id,
                    )?;
                    shape.geoms.push(gs);
                }
                "Connection" => {
                    self.parse_connection_el(sec, &mut shape.connection_points)?;
                }
                "Control" => {
                    self.parse_control_el(sec, &mut shape.controls)?;
                }
                "Prop" => {
                    self.parse_prop_el(
                        sec,
                        &mut shape.properties,
                        &mut shape.cells,
                        &mut del_prop_names,
                    )?;
                }
                "User" => {
                    let Some(uname) = sec.attr("NameU").or_else(|| sec.attr("Name")) else {
                        continue;
                    };
                    let uname = truncate_str(uname, MAX_NAME_BYTES.saturating_sub(5));
                    if matches!(sec.attr("Del"), Some("1") | Some("true")) {
                        if user_rows.len() < MAX_PROPS_PER_SHAPE {
                            user_rows.insert(uname, Cell { del: true, ..Cell::str("") });
                        }
                        continue;
                    }
                    if user_rows.len() >= MAX_PROPS_PER_SHAPE {
                        return Err(VdxError::Limit("User rows exceed MAX_PROPS_PER_SHAPE".into()));
                    }
                    if let Some(val_el) = sec.child("Value") {
                        let c = parse_vdx_cell(val_el, "Value", &mut self.loaded.report)?;
                        user_rows.insert(uname, c);
                    }
                }
                "Hyperlink" => {
                    self.parse_hyperlink_el(sec, &mut shape.hyperlinks)?;
                }
                "ForeignData" => {
                    if let Some(mid) = self.parse_foreign_data(sec)? {
                        shape.kind = ShapeKind::Foreign { media: Some(mid) };
                    }
                }
                "Text" => {
                    text_els.push(sec);
                }
                "Shapes" => {
                    child_shapes_els.push(sec);
                }
                _ => {}
            }
        }

        // Apply parsed User rows (structure kind, DataGraphic, User.* cells).
        apply_user_rows(user_rows, &mut shape, &mut self.loaded.report);

        // Inherit non-deleted Master properties without resurrecting `Del="1"` rows.
        if let Some(m_id) = enclosing_master {
            if let Some(m) = self.doc.master(m_id) {
                let target = match master_shape_id {
                    Some(msid) => m.find_shape(msid),
                    None => m.root_shape(),
                };
                if let Some(ms) = target {
                    inherit_master_properties(
                        ms,
                        &mut shape,
                        false,
                        &del_prop_names,
                        &mut self.loaded.report,
                    );
                }
            }
        }

        // Parse deferred `<Char>` and `<Text>` elements now that shape.cells and styles are complete.
        for cel in char_els {
            self.parse_char_el(cel, &shape.cells, &mut shape.text.char_styles)?;
        }
        for tel in text_els {
            parse_text_el(
                tel,
                &mut shape.text,
                enclosing_master.is_some(),
                &mut self.loaded.report,
            )?;
        }
        if !para_bullets.is_empty() && !shape.text.runs.is_empty() {
            apply_para_bullets(&mut shape.text, &para_bullets, &mut self.loaded.report);
        }

        // 1D transform derivation matching `[MS-VSDX]`.
        if has_1d_cell {
            shape.is_1d = true;
            shape.line_1d = Some(line1d);
            let dx = line1d.end_x - line1d.begin_x;
            let dy = line1d.end_y - line1d.begin_y;
            let len = dx.hypot(dy);
            if dx.is_finite() && dy.is_finite() && len.is_finite() {
                if (explicit_xf & (1 << 4)) == 0 {
                    shape.xform.width = len;
                }
                if (explicit_xf & (1 << 5)) == 0 {
                    shape.xform.height = 0.0;
                }
                if (explicit_xf & (1 << 6)) == 0 {
                    shape.xform.angle = if len > 1e-12 { dy.atan2(dx) } else { 0.0 };
                }
                if (explicit_xf & (1 << 2)) == 0 {
                    shape.xform.loc_pin_x = shape.xform.width * 0.5;
                }
                if (explicit_xf & (1 << 3)) == 0 {
                    shape.xform.loc_pin_y = shape.xform.height * 0.5;
                }
                if (explicit_xf & (1 << 0)) == 0 {
                    let mid_x = line1d.begin_x + dx * 0.5;
                    if mid_x.is_finite() {
                        shape.xform.pin_x = mid_x;
                    }
                }
                if (explicit_xf & (1 << 1)) == 0 {
                    let mid_y = line1d.begin_y + dy * 0.5;
                    if mid_y.is_finite() {
                        shape.xform.pin_y = mid_y;
                    }
                }
            }
        } else if shape.line_1d.is_some() {
            shape.line_1d = Some(line1d);
        }

        if let Some(tx) = txt_xf {
            if tx.is_finite() {
                shape.text.xform = Some(tx);
            }
        }

        apply_style_cells(&shape.cells, &self.doc.theme, &mut shape.style);
        apply_control_waypoints(&mut shape, &mut self.loaded.report);

        // Synthesize implicit straight 1D line geometry when a standalone 1D connector omits `<Geom>`.
        if has_1d_cell && shape.geoms.is_empty() && enclosing_master.is_none() && shape.xform.width > 1e-9 {
            shape.geoms.push(GeomSection {
                ix: 0,
                no_fill: true,
                rows: vec![
                    GeomRow::MoveTo { x: 0.0, y: 0.0 },
                    GeomRow::LineTo { x: shape.xform.width, y: 0.0 },
                ],
                ..Default::default()
            });
        }

        // Parse nested child `<Shapes>` (Group).
        for children_el in child_shapes_els {
            for child_el in children_el.children("Shape") {
                let cid = self.parse_shape_tree(
                    child_el,
                    out_shapes,
                    used_ids,
                    next_fallback_id,
                    shape_count,
                    max_shapes,
                    depth + 1,
                    enclosing_master,
                )?;
                shape.children.push(cid);
            }
        }

        out_shapes.push(shape);
        Ok(id)
    }

    fn parse_geom_el(
        &mut self,
        el: &VdxEl,
        default_ix: u32,
        enclosing_master: Option<MasterId>,
        master_shape_id: Option<ShapeId>,
    ) -> Result<GeomSection, VdxError> {
        let ix = el
            .attr("IX")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(default_ix);
        let del = matches!(el.attr("Del"), Some("1") | Some("true"));
        let mut gs = GeomSection { ix, del, ..Default::default() };
        let mut explicit_flags: u8 = 0;

        let mut in_spline = false;
        let mut indexed_rows: Vec<(u32, GeomRow)> = Vec::new();
        let mut del_row_ixs: HashSet<u32> = HashSet::new();
        let mut next_auto_ix: u32 = 1;
        for child in el.els() {
            match child.local.as_str() {
                "NoFill" => {
                    let c = parse_vdx_cell(child, "NoFill", &mut self.loaded.report)?;
                    if !c.del {
                        gs.no_fill = c.val.as_bool();
                        explicit_flags |= 1 << 0;
                    }
                }
                "NoLine" => {
                    let c = parse_vdx_cell(child, "NoLine", &mut self.loaded.report)?;
                    if !c.del {
                        gs.no_line = c.val.as_bool();
                        explicit_flags |= 1 << 1;
                    }
                }
                "NoShow" => {
                    let c = parse_vdx_cell(child, "NoShow", &mut self.loaded.report)?;
                    if !c.del {
                        gs.no_show = c.val.as_bool();
                        explicit_flags |= 1 << 2;
                    }
                }
                "NoSnap" => {
                    let c = parse_vdx_cell(child, "NoSnap", &mut self.loaded.report)?;
                    if !c.del {
                        gs.no_snap = c.val.as_bool();
                        explicit_flags |= 1 << 3;
                    }
                }
                "NoQuickDrag" => {
                    let c = parse_vdx_cell(child, "NoQuickDrag", &mut self.loaded.report)?;
                    if !c.del {
                        gs.no_quick_drag = c.val.as_bool();
                        explicit_flags |= 1 << 4;
                    }
                }
                row_type => {
                    if indexed_rows.len().saturating_add(del_row_ixs.len()) >= MAX_GEOM_ROWS {
                        return Err(VdxError::Limit("exceeds MAX_GEOM_ROWS".into()));
                    }
                    let row_ix = child
                        .attr("IX")
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(next_auto_ix);
                    next_auto_ix = row_ix.saturating_add(1).max(next_auto_ix.saturating_add(1));
                    if matches!(child.attr("Del"), Some("1") | Some("true")) {
                        del_row_ixs.insert(row_ix);
                        continue;
                    }
                    let mut cells: HashMap<String, Cell> = HashMap::new();
                    for c_el in child.els() {
                        let cn = truncate_str(&c_el.local, MAX_NAME_BYTES);
                        let c = parse_vdx_cell(c_el, &cn, &mut self.loaded.report)?;
                        cells.insert(cn, c);
                    }
                    let get_f = |k: &str| -> Result<f64, VdxError> {
                        match cells.get(k) {
                            Some(c) => c.val.as_f64().ok_or_else(|| {
                                VdxError::Bad(format!("non-numeric/non-finite geometry cell {k}"))
                            }),
                            None => Ok(0.0),
                        }
                    };
                    let row = match row_type {
                        "MoveTo" => {
                            in_spline = false;
                            GeomRow::MoveTo { x: get_f("X")?, y: get_f("Y")? }
                        }
                        "LineTo" => {
                            in_spline = false;
                            GeomRow::LineTo { x: get_f("X")?, y: get_f("Y")? }
                        }
                        "RelMoveTo" => {
                            in_spline = false;
                            GeomRow::RelMoveTo { x: get_f("X")?, y: get_f("Y")? }
                        }
                        "RelLineTo" => {
                            in_spline = false;
                            GeomRow::RelLineTo { x: get_f("X")?, y: get_f("Y")? }
                        }
                        "ArcTo" => {
                            in_spline = false;
                            GeomRow::ArcTo { x: get_f("X")?, y: get_f("Y")?, a: get_f("A")? }
                        }
                        "EllipticalArcTo" => {
                            in_spline = false;
                            GeomRow::EllipticalArcTo {
                                x: get_f("X")?,
                                y: get_f("Y")?,
                                a: get_f("A")?,
                                b: get_f("B")?,
                                c: get_f("C")?,
                                d: get_f("D")?,
                            }
                        }
                        "RelEllipticalArcTo" => {
                            in_spline = false;
                            GeomRow::RelEllipticalArcTo {
                                x: get_f("X")?,
                                y: get_f("Y")?,
                                a: get_f("A")?,
                                b: get_f("B")?,
                                c: get_f("C")?,
                                d: get_f("D")?,
                            }
                        }
                        "Ellipse" => {
                            in_spline = false;
                            GeomRow::Ellipse {
                                x: get_f("X")?,
                                y: get_f("Y")?,
                                a: get_f("A")?,
                                b: get_f("B")?,
                                c: get_f("C")?,
                                d: get_f("D")?,
                            }
                        }
                        "RelCubBezTo" => {
                            in_spline = false;
                            GeomRow::RelCubBezTo {
                                x: get_f("X")?,
                                y: get_f("Y")?,
                                a: get_f("A")?,
                                b: get_f("B")?,
                                c: get_f("C")?,
                                d: get_f("D")?,
                            }
                        }
                        "RelQuadBezTo" => {
                            in_spline = false;
                            GeomRow::RelQuadBezTo {
                                x: get_f("X")?,
                                y: get_f("Y")?,
                                a: get_f("A")?,
                                b: get_f("B")?,
                            }
                        }
                        "PolylineTo" => {
                            in_spline = false;
                            let x = get_f("X")?;
                            let y = get_f("Y")?;
                            let f = cells
                                .get("A")
                                .and_then(|c| c.formula.as_deref().or_else(|| c.val.as_str()))
                                .ok_or_else(|| {
                                    VdxError::Bad("PolylineTo missing POLYLINE(...) formula on cell A".into())
                                })?;
                            let (x_rel, y_rel, pts) = parse_polyline_formula(f)
                                .ok_or_else(|| VdxError::Bad("malformed POLYLINE(...) formula".into()))?;
                            GeomRow::PolylineTo { x, y, x_rel, y_rel, pts }
                        }
                        "NURBSTo" => {
                            in_spline = false;
                            let x = get_f("X")?;
                            let y = get_f("Y")?;
                            let a_cell = get_f("A")?;
                            let b = get_f("B")?;
                            let c = get_f("C")?;
                            let d = get_f("D")?;
                            if b <= 0.0 || d <= 0.0 {
                                return Err(VdxError::Bad("NURBSTo weight must be positive".into()));
                            }
                            let f = cells
                                .get("E")
                                .and_then(|c| c.formula.as_deref().or_else(|| c.val.as_str()))
                                .ok_or_else(|| {
                                    VdxError::Bad("NURBSTo missing NURBS(...) formula on cell E".into())
                                })?;
                            let (knot_last, degree, x_rel, y_rel, pts) = parse_nurbs_formula(f)
                                .ok_or_else(|| {
                                    VdxError::Bad("malformed NURBS(...) formula or degree out of 1..=25".into())
                                })?;
                            let a = if a_cell == 0.0 && knot_last != 0.0 { knot_last } else { a_cell };
                            let mut prev_k = c;
                            for p in &pts {
                                if p.knot < prev_k {
                                    return Err(VdxError::Bad(
                                        "NURBSTo knot vector is not non-decreasing".into(),
                                    ));
                                }
                                prev_k = p.knot;
                            }
                            if a < prev_k {
                                return Err(VdxError::Bad(
                                    "NURBSTo final knot precedes interior knot".into(),
                                ));
                            }
                            GeomRow::NurbsTo { x, y, a, b, c, d, degree, x_rel, y_rel, pts }
                        }
                        "SplineStart" => {
                            let deg_f = get_f("D")?;
                            if !(1.0..=25.0).contains(&deg_f) {
                                return Err(VdxError::Bad("SplineStart degree out of 1..=25".into()));
                            }
                            in_spline = true;
                            GeomRow::SplineStart {
                                x: get_f("X")?,
                                y: get_f("Y")?,
                                a: get_f("A")?,
                                b: get_f("B")?,
                                c: get_f("C")?,
                                d: deg_f.round() as u8,
                            }
                        }
                        "SplineKnot" => {
                            if !in_spline {
                                self.loaded.report.note(
                                    Kind::Approximate,
                                    "orphan SplineKnot row without SplineStart ignored",
                                );
                                continue;
                            }
                            GeomRow::SplineKnot {
                                x: get_f("X")?,
                                y: get_f("Y")?,
                                a: get_f("A")?,
                            }
                        }
                        "InfiniteLine" => {
                            in_spline = false;
                            GeomRow::InfiniteLine {
                                x: get_f("X")?,
                                y: get_f("Y")?,
                                a: get_f("A")?,
                                b: get_f("B")?,
                            }
                        }
                        other => {
                            self.loaded.report.note_at(
                                Kind::Approximate,
                                "unrecognized VDX Geom row type",
                                || other.to_string(),
                            );
                            continue;
                        }
                    };
                    indexed_rows.push((row_ix, row));
                }
            }
        }
        if !gs.del {
            let master_geom = enclosing_master
                .and_then(|mid| self.doc.master(mid))
                .and_then(|m| match master_shape_id {
                    Some(msid) => m.find_shape(msid),
                    None => m.root_shape(),
                })
                .and_then(|ms| ms.geoms.iter().find(|g| !g.del && g.ix == ix));
            merge_master_geom_rows(&mut gs, master_geom, explicit_flags, indexed_rows, &del_row_ixs);
        } else {
            gs.rows = indexed_rows.into_iter().map(|(_, r)| r).collect();
        }
        Ok(gs)
    }

    fn parse_char_el(
        &mut self,
        el: &VdxEl,
        shape_cells: &BTreeMap<String, Cell>,
        out: &mut Vec<CharStyle>,
    ) -> Result<(), VdxError> {
        if matches!(el.attr("Del"), Some("1") | Some("true")) {
            return Ok(());
        }
        if out.len() >= MAX_PROPS_PER_SHAPE {
            self.loaded
                .report
                .note(Kind::Dropped, "Character style rows beyond limit");
            return Ok(());
        }
        let ix = el
            .attr("IX")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(out.len() as u32);
        let mut cs = CharStyle { ix, ..Default::default() };
        if !self.doc.theme.minor_font.is_empty() {
            cs.font = self.doc.theme.minor_font.clone();
        }
        let quick_font = quick_style_slot(shape_cells, ColorRole::Font);
        for c_el in el.els() {
            let cn = c_el.local.as_str();
            let c = parse_vdx_cell(c_el, cn, &mut self.loaded.report)?;
            if c.del {
                continue;
            }
            match cn {
                "Font" => {
                    if let Some(tf) = resolve_theme_font(&c, &self.doc.theme) {
                        cs.font = tf;
                    } else if let Some(fid) = c.val.as_f64() {
                        let id = fid.round().max(0.0) as u32;
                        if let Some(fname) = self.face_by_id.get(&id) {
                            cs.font = fname.clone();
                        }
                    } else if let Some(s) = c.val.as_str() {
                        if !s.is_empty() {
                            cs.font = truncate_str(s, MAX_NAME_BYTES);
                        }
                    }
                }
                "Size" => {
                    if let Some(v) = c.val.as_f64().filter(|v| *v > 0.0) {
                        cs.size_pt = (v.clamp(0.0, 1_000.0) * PT_PER_IN).clamp(1.0, 1_000.0);
                    }
                }
                "Color" => {
                    if let Some(col) =
                        parse_color_cell_with_theme(&c, ColorRole::Font, &self.doc.theme, quick_font)
                    {
                        cs.color = col;
                    }
                }
                "Style" => {
                    if let Some(v) = c.val.as_f64() {
                        let bits = v.round().max(0.0) as u32;
                        cs.bold = (bits & 1) != 0;
                        cs.italic = (bits & 2) != 0;
                        cs.underline = (bits & 4) != 0;
                    }
                }
                "Strikethru" => cs.strike = c.val.as_bool(),
                _ => {}
            }
        }
        if let Some(existing) = out.iter_mut().find(|c| c.ix == ix) {
            *existing = cs;
        } else {
            out.push(cs);
        }
        Ok(())
    }

    fn parse_para_el(
        &mut self,
        el: &VdxEl,
        out: &mut Vec<ParaStyle>,
        bullets: &mut HashMap<u32, String>,
    ) -> Result<(), VdxError> {
        if matches!(el.attr("Del"), Some("1") | Some("true")) {
            return Ok(());
        }
        if out.len() >= MAX_PROPS_PER_SHAPE {
            self.loaded
                .report
                .note(Kind::Dropped, "Paragraph style rows beyond limit");
            return Ok(());
        }
        let ix = el
            .attr("IX")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(out.len() as u32);
        let mut ps = ParaStyle { ix, ..Default::default() };
        let mut bullet_code = 0u32;
        let mut bullet_str: Option<String> = None;
        for c_el in el.els() {
            let cn = c_el.local.as_str();
            let c = parse_vdx_cell(c_el, cn, &mut self.loaded.report)?;
            if c.del {
                continue;
            }
            match cn {
                "HorzAlign" => {
                    if let Some(v) = c.val.as_f64() {
                        if let Some(h) = HAlign::from_u8(v.round().clamp(0.0, 3.0) as u8) {
                            ps.align = h;
                        }
                    }
                }
                "IndFirst" => if let Some(v) = c.val.as_f64() { ps.indent_first_in = v; },
                "IndLeft" => if let Some(v) = c.val.as_f64() { ps.indent_left_in = v; },
                "IndRight" => if let Some(v) = c.val.as_f64() { ps.indent_right_in = v; },
                "SpBefore" => if let Some(v) = c.val.as_f64() { ps.space_before_pt = v.clamp(0.0, 10_000.0) * PT_PER_IN; },
                "SpAfter" => if let Some(v) = c.val.as_f64() { ps.space_after_pt = v.clamp(0.0, 10_000.0) * PT_PER_IN; },
                "SpLine" => if let Some(v) = c.val.as_f64() { ps.line_spacing = v.abs().clamp(0.5, 10.0); },
                "Bullet" => {
                    if let Some(v) = c.val.as_f64() {
                        bullet_code = v.round().clamp(0.0, 100.0) as u32;
                    }
                }
                "BulletStr" => {
                    let s = cell_as_string(&c);
                    if !s.trim().is_empty() {
                        bullet_str = Some(truncate_str(s.trim(), 16));
                    }
                }
                _ => {}
            }
        }
        if let Some(marker) = visio_bullet_str(bullet_code, bullet_str.as_deref()) {
            bullets.insert(ix, marker);
        } else {
            bullets.remove(&ix);
        }
        if let Some(existing) = out.iter_mut().find(|p| p.ix == ix) {
            *existing = ps;
        } else {
            out.push(ps);
        }
        Ok(())
    }

    fn parse_tabs_el(&mut self, el: &VdxEl, out: &mut Vec<TabStop>) -> Result<(), VdxError> {
        let mut pos_by_idx: BTreeMap<u32, f64> = BTreeMap::new();
        let mut align_by_idx: BTreeMap<u32, HAlign> = BTreeMap::new();
        for child in el.els() {
            if child.local == "Tab" {
                if out.len() >= 64 {
                    self.loaded
                        .report
                        .note(Kind::Dropped, "Tab stops beyond 64 limit");
                    break;
                }
                let mut pos_in = None;
                let mut align = HAlign::Left;
                for tc in child.els() {
                    let c = parse_vdx_cell(tc, &tc.local, &mut self.loaded.report)?;
                    match tc.local.as_str() {
                        "Position" => pos_in = c.val.as_f64(),
                        "Alignment" => {
                            if let Some(v) = c.val.as_f64() {
                                if let Some(a) = HAlign::from_u8(v.round().clamp(0.0, 3.0) as u8) {
                                    align = a;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(p) = pos_in {
                    out.push(TabStop { pos_in: p, align });
                }
            } else if let Some(idx_s) = child.local.strip_prefix("Position") {
                let c = parse_vdx_cell(child, &child.local, &mut self.loaded.report)?;
                if let (Ok(idx), Some(v)) = (idx_s.parse::<u32>(), c.val.as_f64()) {
                    pos_by_idx.insert(idx, v);
                }
            } else if let Some(idx_s) = child.local.strip_prefix("Alignment") {
                let c = parse_vdx_cell(child, &child.local, &mut self.loaded.report)?;
                if let (Ok(idx), Some(v)) = (idx_s.parse::<u32>(), c.val.as_f64()) {
                    if let Some(a) = HAlign::from_u8(v.round().clamp(0.0, 3.0) as u8) {
                        align_by_idx.insert(idx, a);
                    }
                }
            }
        }
        for (idx, pos_in) in pos_by_idx {
            if out.len() >= 64 {
                self.loaded
                    .report
                    .note(Kind::Dropped, "Tab stops beyond 64 limit");
                break;
            }
            let align = align_by_idx.get(&idx).copied().unwrap_or(HAlign::Left);
            out.push(TabStop { pos_in, align });
        }
        Ok(())
    }

    fn parse_field_el(&mut self, el: &VdxEl, out: &mut Vec<TextField>) -> Result<(), VdxError> {
        if out.len() >= MAX_FIELDS_PER_SHAPE {
            return Err(VdxError::Limit("exceeds MAX_FIELDS_PER_SHAPE".into()));
        }
        let ix = el
            .attr("IX")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(out.len() as u32);
        let mut formula = String::new();
        let mut format = String::new();
        let mut cached = String::new();
        for c_el in el.els() {
            let cn = c_el.local.as_str();
            let c = parse_vdx_cell(c_el, cn, &mut self.loaded.report)?;
            match cn {
                "Value" => {
                    cached = truncate_str(&cell_as_string(&c), MAX_NAME_BYTES);
                    if let Some(f) = c.formula {
                        formula = f;
                    }
                }
                "Format" => format = truncate_str(&cell_as_string(&c), MAX_NAME_BYTES),
                _ => {}
            }
        }
        out.push(TextField { ix, formula, format, cached });
        Ok(())
    }

    fn parse_connection_el(
        &mut self,
        el: &VdxEl,
        out: &mut Vec<ConnectionPoint>,
    ) -> Result<(), VdxError> {
        if out.len() >= MAX_PROPS_PER_SHAPE {
            return Err(VdxError::Limit("Connection points exceed limit".into()));
        }
        let name = el
            .attr("NameU")
            .or_else(|| el.attr("Name"))
            .map(|s| truncate_str(s, MAX_NAME_BYTES));
        let ix = if name.is_some() {
            None
        } else {
            el.attr("IX")
                .and_then(|s| s.parse::<u32>().ok())
                .or(Some(out.len() as u32))
        };
        let del = matches!(el.attr("Del"), Some("1") | Some("true"));
        let mut cp = ConnectionPoint {
            ix,
            name,
            x: 0.0,
            y: 0.0,
            dir_x: 0.0,
            dir_y: 0.0,
            kind: 2,
            del,
        };
        for c_el in el.els() {
            let cn = c_el.local.as_str();
            let c = parse_vdx_cell(c_el, cn, &mut self.loaded.report)?;
            match cn {
                "X" => if let Some(v) = c.val.as_f64() { cp.x = v; },
                "Y" => if let Some(v) = c.val.as_f64() { cp.y = v; },
                "DirX" => if let Some(v) = c.val.as_f64() { cp.dir_x = v; },
                "DirY" => if let Some(v) = c.val.as_f64() { cp.dir_y = v; },
                "Type" => if let Some(v) = c.val.as_f64() { cp.kind = v.round().clamp(0.0, 2.0) as u8; },
                _ => {}
            }
        }
        out.push(cp);
        Ok(())
    }

    fn parse_control_el(
        &mut self,
        el: &VdxEl,
        out: &mut Vec<ControlHandle>,
    ) -> Result<(), VdxError> {
        if out.len() >= 256 {
            return Err(VdxError::Limit("Controls exceed 256 limit".into()));
        }
        if matches!(el.attr("Del"), Some("1") | Some("true")) {
            return Ok(());
        }
        let fallback = match el.attr("IX") {
            Some(ix) => format!("Row_{ix}"),
            None => format!("Row_{}", out.len() + 1),
        };
        let name = truncate_str(
            el.attr("NameU")
                .or_else(|| el.attr("Name"))
                .unwrap_or(&fallback),
            MAX_NAME_BYTES,
        );
        let mut ch = ControlHandle {
            name,
            x: 0.0,
            y: 0.0,
            x_dyn: 0.0,
            y_dyn: 0.0,
            prompt: String::new(),
        };
        for c_el in el.els() {
            let cn = c_el.local.as_str();
            let c = parse_vdx_cell(c_el, cn, &mut self.loaded.report)?;
            match cn {
                "X" => if let Some(v) = c.val.as_f64() { ch.x = v; },
                "Y" => if let Some(v) = c.val.as_f64() { ch.y = v; },
                "XDyn" => if let Some(v) = c.val.as_f64() { ch.x_dyn = v; },
                "YDyn" => if let Some(v) = c.val.as_f64() { ch.y_dyn = v; },
                "Prompt" | "Tip" => ch.prompt = truncate_str(&cell_as_string(&c), MAX_NAME_BYTES),
                _ => {}
            }
        }
        out.push(ch);
        Ok(())
    }

    fn parse_prop_el(
        &mut self,
        el: &VdxEl,
        out: &mut Vec<ShapeProperty>,
        cells: &mut BTreeMap<String, Cell>,
        del_names: &mut HashSet<String>,
    ) -> Result<(), VdxError> {
        if out.len().saturating_add(del_names.len()) >= MAX_PROPS_PER_SHAPE {
            return Err(VdxError::Limit("exceeds MAX_PROPS_PER_SHAPE".into()));
        }
        let raw_name = el.attr("NameU").or_else(|| el.attr("Name"));
        if matches!(el.attr("Del"), Some("1") | Some("true")) {
            if let Some(rn) = raw_name {
                let clean = truncate_str(rn, MAX_NAME_BYTES.saturating_sub(5));
                if !clean.is_empty() {
                    del_names.insert(clean.to_ascii_lowercase());
                    let key = truncate_str(&format!("Prop.{clean}"), MAX_NAME_BYTES);
                    if cells.len() < MAX_OPAQUE_CELLS_PER_SHAPE {
                        cells.insert(key, Cell { del: true, ..Cell::str("") });
                    }
                }
            }
            return Ok(());
        }
        let fallback = format!("Row_{}", out.len() + 1);
        let name = truncate_str(raw_name.unwrap_or(&fallback), MAX_NAME_BYTES);
        let mut prop = ShapeProperty { name, ..Default::default() };
        for c_el in el.els() {
            let cn = c_el.local.as_str();
            let c = parse_vdx_cell(c_el, cn, &mut self.loaded.report)?;
            if c.del {
                continue;
            }
            match cn {
                "Label" => prop.label = truncate_str(&cell_as_string(&c), MAX_NAME_BYTES),
                "Prompt" => prop.prompt = truncate_str(&cell_as_string(&c), MAX_NAME_BYTES),
                "Type" => {
                    if let Some(v) = c.val.as_f64() {
                        if let Some(pt) = PropType::from_u8(v.round().clamp(0.0, 7.0) as u8) {
                            prop.prop_type = pt;
                        }
                    }
                }
                "Format" => prop.format = truncate_str(&cell_as_string(&c), MAX_NAME_BYTES),
                "Value" => prop.value = truncate_str(&cell_as_string(&c), MAX_NAME_BYTES),
                "SortKey" => prop.sort_key = truncate_str(&cell_as_string(&c), MAX_NAME_BYTES),
                "Invisible" => prop.invisible = c.val.as_bool(),
                "Ask" => prop.ask = c.val.as_bool(),
                _ => {}
            }
        }
        del_names.remove(&prop.name.to_ascii_lowercase());
        let prop_key = format!("Prop.{}", prop.name);
        cells.retain(|k, c| !(c.del && k.eq_ignore_ascii_case(&prop_key)));
        if let Some(existing) = out.iter_mut().find(|p| p.name.eq_ignore_ascii_case(&prop.name)) {
            *existing = prop;
        } else {
            out.push(prop);
        }
        Ok(())
    }

    fn parse_hyperlink_el(&mut self, el: &VdxEl, out: &mut Vec<Hyperlink>) -> Result<(), VdxError> {
        if out.len() >= 256 {
            return Err(VdxError::Limit("Hyperlinks exceed 256 limit".into()));
        }
        if matches!(el.attr("Del"), Some("1") | Some("true")) {
            return Ok(());
        }
        let fallback = format!("Row_{}", out.len() + 1);
        let name = truncate_str(
            el.attr("NameU")
                .or_else(|| el.attr("Name"))
                .unwrap_or(&fallback),
            MAX_NAME_BYTES,
        );
        let mut link = Hyperlink { name, ..Default::default() };
        for c_el in el.els() {
            let cn = c_el.local.as_str();
            let c = parse_vdx_cell(c_el, cn, &mut self.loaded.report)?;
            match cn {
                "Description" => link.description = truncate_str(&cell_as_string(&c), MAX_NAME_BYTES),
                "Address" => link.address = truncate_str(&cell_as_string(&c), MAX_NAME_BYTES),
                "SubAddress" => link.sub_address = truncate_str(&cell_as_string(&c), MAX_NAME_BYTES),
                "NewWindow" => link.new_window = c.val.as_bool(),
                _ => {}
            }
        }
        out.push(link);
        Ok(())
    }

    /// Decodes bounded base64 `<ForeignData>`, normalizes via `raster::normalize`,
    /// and drops any oversized, corrupt, or unsupported payload (never stored raw).
    fn parse_foreign_data(&mut self, el: &VdxEl) -> Result<Option<MediaId>, VdxError> {
        if let Some(ft) = el.attr("ForeignType") {
            if ft.eq_ignore_ascii_case("Object") {
                self.loaded.report.note(
                    Kind::Inert,
                    "embedded OLE object in VDX (dropped; never activated)",
                );
                return Ok(None);
            }
        }
        if el.oversized_foreign {
            self.loaded
                .report
                .note(Kind::Dropped, "inline ForeignData exceeds 16 MiB limit");
            return Ok(None);
        }
        if self.doc.media.len() >= MAX_MEDIA_ITEMS {
            self.loaded
                .report
                .note(Kind::Dropped, "embedded media exceeds MAX_MEDIA_ITEMS");
            return Ok(None);
        }
        let remaining_budget = MAX_MEDIA_TOTAL.saturating_sub(self.media_total_bytes);
        let max_decode = MAX_MEDIA_BYTES.min(remaining_budget);

        let decoded = match decode_base64_nodes(&el.kids, max_decode) {
            Ok(bytes) if !bytes.is_empty() => bytes,
            Ok(_) => return Ok(None),
            Err(Base64Err::TooLarge) => {
                self.loaded
                    .report
                    .note(Kind::Dropped, "inline ForeignData exceeds 16 MiB media budget");
                return Ok(None);
            }
            Err(Base64Err::Invalid) => {
                self.loaded
                    .report
                    .note(Kind::Dropped, "malformed base64 in inline ForeignData");
                return Ok(None);
            }
        };

        let Some((bytes, w, h)) = raster::normalize(decoded) else {
            self.loaded.report.note(
                Kind::Dropped,
                "unsupported, corrupt, or oversized inline ForeignData image",
            );
            return Ok(None);
        };
        if bytes.len() > MAX_MEDIA_BYTES
            || self.media_total_bytes.saturating_add(bytes.len()) > MAX_MEDIA_TOTAL
        {
            self.loaded
                .report
                .note(Kind::Dropped, "normalized inline media exceeds budget");
            return Ok(None);
        }
        let mime = truncate_str(sniff_mime(&bytes, None), MAX_NAME_BYTES);
        self.media_total_bytes = self.media_total_bytes.saturating_add(bytes.len());
        let id = (self.doc.media.len() as u32) + 1;
        self.doc.media.push(MediaItem {
            id,
            mime,
            bytes,
            natural_w: w,
            natural_h: h,
        });
        Ok(Some(id))
    }
}

// ── Cell, Page, User, Text & Base64 Helpers ──────────────────────────────────

fn insert_shape_cell(shape: &mut Shape, name: String, cell: Cell, rep: &mut Report) {
    if shape.cells.len() < MAX_OPAQUE_CELLS_PER_SHAPE {
        shape.cells.insert(name, cell);
    } else {
        rep.note(Kind::Dropped, "ShapeSheet cells beyond per-shape limit");
    }
}

fn parse_vdx_cell(el: &VdxEl, name: &str, rep: &mut Report) -> Result<Cell, VdxError> {
    let unit = el
        .attr("Unit")
        .or_else(|| el.attr("U"))
        .and_then(Unit::parse)
        .unwrap_or(Unit::Num);
    let formula = match el.attr("F") {
        Some(f) => {
            if f.len() > MAX_FORMULA_BYTES {
                return Err(VdxError::Limit(format!(
                    "formula on cell {name} exceeds {MAX_FORMULA_BYTES} bytes"
                )));
            }
            Some(f.to_string())
        }
        None => None,
    };
    let err = el
        .attr("Err")
        .or_else(|| el.attr("E"))
        .map(|s| truncate_str(s, MAX_NAME_BYTES));
    let del = matches!(el.attr("Del"), Some("1") | Some("true"));

    let raw_full = el.text_bounded(MAX_FORMULA_BYTES + 1);
    let val = if raw_full.is_empty() {
        CellVal::Empty
    } else {
        let trimmed = raw_full.trim();
        if unit != Unit::Str && is_non_finite_token(trimmed) {
            return Err(VdxError::Bad(format!(
                "non-finite value '{trimmed}' on cell {name}"
            )));
        }
        if unit == Unit::Str {
            if raw_full.len() > MAX_FORMULA_BYTES {
                rep.note_at(
                    Kind::Dropped,
                    "VDX cell string value truncated to 4096-byte wire limit",
                    || name.to_string(),
                );
            }
            CellVal::Str(truncate_str(&raw_full, MAX_FORMULA_BYTES))
        } else if unit == Unit::Bool
            && matches!(trimmed, "0" | "1" | "false" | "FALSE" | "False" | "true" | "TRUE" | "True")
        {
            CellVal::Bool(matches!(trimmed, "1" | "true" | "TRUE" | "True"))
        } else if let Ok(n) = trimmed.parse::<f64>() {
            if !n.is_finite() {
                return Err(VdxError::Bad(format!(
                    "non-finite numeric value on cell {name}"
                )));
            }
            CellVal::Num(n)
        } else {
            if raw_full.len() > MAX_FORMULA_BYTES {
                rep.note_at(
                    Kind::Dropped,
                    "VDX cell string value truncated to 4096-byte wire limit",
                    || name.to_string(),
                );
            }
            CellVal::Str(truncate_str(&raw_full, MAX_FORMULA_BYTES))
        }
    };

    Ok(Cell { val, unit, formula, del, err })
}

fn apply_page_cell(name: &str, cell: &Cell, page: &mut Page) {
    match name {
        "PageWidth" => {
            if let Some(v) = cell.val.as_f64().filter(|v| *v > 0.0) {
                page.width_in = v;
                if cell.unit != Unit::Num {
                    page.unit = cell.unit;
                }
            }
        }
        "PageHeight" => {
            if let Some(v) = cell.val.as_f64().filter(|v| *v > 0.0) {
                page.height_in = v;
            }
        }
        "PageScale" => {
            if let Some(v) = cell.val.as_f64().filter(|v| *v > 0.0) {
                page.page_scale = v;
            }
        }
        "DrawingScale" => {
            if let Some(v) = cell.val.as_f64().filter(|v| *v > 0.0) {
                page.drawing_scale = v;
            }
        }
        "XGridSpacing" => {
            if let Some(v) = cell.val.as_f64().filter(|v| *v > 0.0) {
                page.grid_spacing_in = v;
            }
        }
        "RouteStyle" | "PageRouteStyle" => {
            if let Some(v) = cell.val.as_f64() {
                page.routing.route_style = v.round().clamp(0.0, 255.0) as u8;
            }
        }
        "ConLineRouteExt" => {
            if let Some(v) = cell.val.as_f64() {
                page.routing.route_ext = v.round().clamp(0.0, 255.0) as u8;
            }
        }
        "LineJumpCode" => {
            if let Some(v) = cell.val.as_f64() {
                page.routing.line_jump_code = v.round().clamp(0.0, 255.0) as u8;
            }
        }
        "LineJumpStyle" => {
            if let Some(v) = cell.val.as_f64() {
                page.routing.line_jump_style = v.round().clamp(0.0, 255.0) as u8;
            }
        }
        "LineJumpFactorX" => {
            if let Some(v) = cell.val.as_f64() {
                page.routing.line_jump_factor_x = v;
            }
        }
        "LineJumpFactorY" => {
            if let Some(v) = cell.val.as_f64() {
                page.routing.line_jump_factor_y = v;
            }
        }
        "AvenueSizeX" => {
            if let Some(v) = cell.val.as_f64().filter(|v| *v >= 0.0) {
                page.routing.avenue_size_x = v;
            }
        }
        "AvenueSizeY" => {
            if let Some(v) = cell.val.as_f64().filter(|v| *v >= 0.0) {
                page.routing.avenue_size_y = v;
            }
        }
        "AutoSize" | "PageAutoSize" | "ResizePage" => {
            page.auto_expand = cell.val.as_bool();
        }
        _ => {}
    }
}

fn apply_user_rows(user_rows: BTreeMap<String, Cell>, shape: &mut Shape, rep: &mut Report) {
    if let Some(st) = user_rows.get("msvStructureType").map(cell_as_string) {
        match st.trim() {
            "Container" => {
                let margin_in = user_rows
                    .get("msvSDContainerMargin")
                    .and_then(|c| c.val.as_f64())
                    .unwrap_or(0.25);
                let lock_membership = user_rows
                    .get("msvSDContainerLocked")
                    .is_some_and(|c| c.val.as_bool());
                shape.structure.kind = StructureKind::Container { margin_in, lock_membership };
            }
            "List" => {
                let dir = user_rows
                    .get("msvSDListDirection")
                    .and_then(|c| c.val.as_f64())
                    .map(|v| v.round() as i32)
                    .unwrap_or(0);
                let spacing_in = user_rows
                    .get("msvSDListSpacing")
                    .and_then(|c| c.val.as_f64())
                    .unwrap_or(0.125);
                shape.structure.kind = StructureKind::List { horizontal: dir == 0 || dir == 1, spacing_in };
            }
            "Swimlane" => {
                let dir = user_rows
                    .get("msvSDListDirection")
                    .and_then(|c| c.val.as_f64())
                    .map(|v| v.round() as i32)
                    .unwrap_or(0);
                let header_in = user_rows
                    .get("msvSDHeadingHeight")
                    .and_then(|c| c.val.as_f64())
                    .unwrap_or(0.5);
                shape.structure.kind = StructureKind::Swimlane { horizontal: dir == 0 || dir == 1, header_in };
            }
            "Callout" => {
                let target = shape.structure.members.first().copied();
                shape.structure.kind = StructureKind::Callout { target };
            }
            _ => {}
        }
    }
    if let Some(dg_cell) = user_rows.get("visDGMaster") {
        if let Some(v) = dg_cell.val.as_f64() {
            let mid = v.round().max(0.0) as u32;
            if mid > 0 {
                shape.data_graphic = Some(DataGraphic { master_id: Some(mid), rules: Vec::new() });
            }
        }
    }
    for (k, c) in user_rows {
        let key = truncate_str(&format!("User.{k}"), MAX_NAME_BYTES);
        insert_shape_cell(shape, key, c, rep);
    }
}

fn parse_text_el(
    el: &VdxEl,
    text: &mut ShapeText,
    has_master: bool,
    rep: &mut Report,
) -> Result<(), VdxError> {
    let char_ixs: Vec<u32> = text.char_styles.iter().map(|c| c.ix).collect();
    let para_ixs: Vec<u32> = text.para_styles.iter().map(|p| p.ix).collect();
    let mut cur_cp = char_ixs.first().copied().unwrap_or(0);
    let mut cur_pp = para_ixs.first().copied().unwrap_or(0);
    let mut total_bytes: usize = text.runs.iter().map(|r| r.text.len()).sum();

    for node in &el.kids {
        match node {
            VdxNode::Text(t) => {
                if t.is_empty() {
                    continue;
                }
                if text.runs.len() >= MAX_TEXT_RUNS {
                    return Err(VdxError::Limit("text runs exceed 65536 limit".into()));
                }
                total_bytes = total_bytes.saturating_add(t.len());
                if total_bytes > MAX_TEXT_PER_SHAPE {
                    return Err(VdxError::Limit("exceeds MAX_TEXT_PER_SHAPE".into()));
                }
                text.runs.push(TextRun {
                    text: t.clone(),
                    char_ix: cur_cp,
                    para_ix: cur_pp,
                    field_ix: None,
                });
            }
            VdxNode::El(child) => match child.local.as_str() {
                "cp" => {
                    if let Some(ix) = child.attr("IX").and_then(|s| s.parse::<u32>().ok()) {
                        cur_cp = resolve_text_style_ix(ix, &char_ixs, has_master, rep);
                    }
                }
                "pp" => {
                    if let Some(ix) = child.attr("IX").and_then(|s| s.parse::<u32>().ok()) {
                        cur_pp = resolve_text_style_ix(ix, &para_ixs, has_master, rep);
                    }
                }
                "tp" => {}
                "fld" => {
                    if text.runs.len() >= MAX_TEXT_RUNS {
                        return Err(VdxError::Limit("text runs exceed 65536 limit".into()));
                    }
                    let fix = child
                        .attr("IX")
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(0);
                    let ftext = child.text_bounded(MAX_TEXT_PER_SHAPE + 1);
                    total_bytes = total_bytes.saturating_add(ftext.len());
                    if total_bytes > MAX_TEXT_PER_SHAPE {
                        return Err(VdxError::Limit("exceeds MAX_TEXT_PER_SHAPE".into()));
                    }
                    text.runs.push(TextRun {
                        text: ftext,
                        char_ix: cur_cp,
                        para_ix: cur_pp,
                        field_ix: Some(fix),
                    });
                }
                _ => {}
            },
        }
    }
    Ok(())
}

// ── Bounded Clean-Room Base64 Decoder ────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Base64Err {
    TooLarge,
    Invalid,
}

#[inline]
fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Validates and decodes base64 across text nodes, verifying the exact decoded
/// byte count `<= max_bytes` **before** allocating any output buffer.
fn decode_base64_nodes(nodes: &[VdxNode], max_bytes: usize) -> Result<Vec<u8>, Base64Err> {
    // Pass 1: count symbols and validate characters & padding with zero allocation.
    let mut non_ws = 0usize;
    let mut pad = 0usize;
    let mut saw_pad = false;
    for node in nodes {
        let VdxNode::Text(s) = node else {
            continue;
        };
        for &b in s.as_bytes() {
            if b.is_ascii_whitespace() {
                continue;
            }
            if b == b'=' {
                saw_pad = true;
                pad += 1;
                if pad > 2 {
                    return Err(Base64Err::Invalid);
                }
                non_ws += 1;
            } else {
                if saw_pad || b64_val(b).is_none() {
                    return Err(Base64Err::Invalid);
                }
                non_ws += 1;
            }
            // Early exit before finishing pass 1 if already guaranteed over limit.
            if (non_ws / 4).saturating_mul(3) > max_bytes.saturating_add(3) {
                return Err(Base64Err::TooLarge);
            }
        }
    }

    if non_ws == 0 {
        return Ok(Vec::new());
    }
    let rem = non_ws % 4;
    if rem == 1 || (pad > 0 && rem != 0) {
        return Err(Base64Err::Invalid);
    }
    let decoded_len = if rem == 0 {
        (non_ws / 4).saturating_mul(3).saturating_sub(pad)
    } else {
        (non_ws / 4).saturating_mul(3).saturating_add(rem - 1)
    };
    if decoded_len > max_bytes {
        return Err(Base64Err::TooLarge);
    }

    // Pass 2: decode into exact-sized buffer.
    let mut out = Vec::with_capacity(decoded_len);
    let mut q = [0u8; 4];
    let mut qi = 0usize;
    let mut pad_in_q = 0usize;

    for node in nodes {
        let VdxNode::Text(s) = node else {
            continue;
        };
        for &b in s.as_bytes() {
            if b.is_ascii_whitespace() {
                continue;
            }
            if b == b'=' {
                q[qi] = 0;
                pad_in_q += 1;
            } else if let Some(v) = b64_val(b) {
                q[qi] = v;
            } else {
                return Err(Base64Err::Invalid);
            }
            qi += 1;
            if qi == 4 {
                out.push((q[0] << 2) | (q[1] >> 4));
                if pad_in_q < 2 {
                    out.push((q[1] << 4) | (q[2] >> 2));
                }
                if pad_in_q < 1 {
                    out.push((q[2] << 6) | q[3]);
                }
                qi = 0;
                pad_in_q = 0;
            }
        }
    }
    if qi == 2 {
        out.push((q[0] << 2) | (q[1] >> 4));
    } else if qi == 3 {
        out.push((q[0] << 2) | (q[1] >> 4));
        out.push((q[1] << 4) | (q[2] >> 2));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use officina_diagram::native::{read_diagram, write_diagram};

    const PNG_1X1_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR42mP8z8AAAAMBAQAY3Y2wAAAAAElFTkSuQmCC";

    #[test]
    fn vdx_reads_multipage_flowchart_with_media_layers_props_and_connects() {
        let xml = format!(
            r##"<?xml version="1.0" encoding="utf-8"?>
<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core">
  <DocumentProperties><Title>Legacy Architecture VDX</Title></DocumentProperties>
  <Colors>
    <ColorEntry IX="0" RGB="#000000"/>
    <ColorEntry IX="1" RGB="#FFFFFF"/>
    <ColorEntry IX="2" RGB="#2563EB"/>
  </Colors>
  <FaceNames>
    <FaceName ID="1" Name="IBM Plex Sans"/>
    <FaceName ID="2" Name="IBM Plex Mono"/>
  </FaceNames>
  <StyleSheets>
    <StyleSheet ID="1" Name="Base">
      <Line><LineColor>#1E293B</LineColor><LineWeight Unit="PT">0.020833333333333332</LineWeight></Line>
      <Fill><FillForegnd>#EFF6FF</FillForegnd><FillPattern>1</FillPattern></Fill>
    </StyleSheet>
  </StyleSheets>
  <Masters>
    <Master ID="5" Name="BoxMaster" UniqueID="{{5}}">
      <Shapes>
        <Shape ID="1" Type="Shape">
          <XForm><Width>2</Width><Height>1</Height></XForm>
        </Shape>
      </Shapes>
    </Master>
  </Masters>
  <Pages>
    <Page ID="1" Name="Flow" BackPage="2">
      <PageSheet>
        <PageProps><PageWidth>11</PageWidth><PageHeight>8.5</PageHeight></PageProps>
        <PageLayout><RouteStyle>1</RouteStyle><LineJumpCode>1</LineJumpCode></PageLayout>
        <Layer IX="0"><Name>Nodes</Name><Color>#2563EB</Color><Visible>1</Visible><Print>1</Print><Active>1</Active><Lock>0</Lock><Snap>1</Snap><Glue>1</Glue></Layer>
      </PageSheet>
      <Shapes>
        <Shape ID="1" Name="Start" Type="Shape" Master="5" FillStyle="1" LineStyle="1">
          <XForm><PinX>2.5</PinX><PinY>5</PinY><Width>2</Width><Height>1</Height><LocPinX>1</LocPinX><LocPinY>0.5</LocPinY></XForm>
          <Line><LineColor>#1D4ED8</LineColor><LineWeight>0.02</LineWeight></Line>
          <Fill><FillForegnd>#DBEAFE</FillForegnd><FillPattern>1</FillPattern></Fill>
          <TextXForm><TxtPinX>1</TxtPinX><TxtPinY>0.5</TxtPinY><TxtWidth>2</TxtWidth><TxtHeight>1</TxtHeight><TxtLocPinX>1</TxtLocPinX><TxtLocPinY>0.5</TxtLocPinY><TxtAngle>0</TxtAngle></TextXForm>
          <TextBlock><VerticalAlign>1</VerticalAlign><TextBkgnd>0</TextBkgnd></TextBlock>
          <LayerMem><LayerMember>0</LayerMember></LayerMem>
          <Char IX="0"><Font>1</Font><Size>0.16666666666666666</Size><Color>#111827</Color><Style>1</Style></Char>
          <Para IX="0"><HorzAlign>1</HorzAlign></Para>
          <Tabs IX="0"><Tab IX="0"><Position>0.5</Position><Alignment>0</Alignment></Tab></Tabs>
          <Field IX="0"><Value F="PAGENUMBER()">1</Value></Field>
          <Geom IX="0">
            <NoFill>0</NoFill><NoLine>0</NoLine>
            <MoveTo IX="1"><X>0</X><Y>0</Y></MoveTo>
            <LineTo IX="2"><X>2</X><Y>0</Y></LineTo>
            <ArcTo IX="3"><X>2</X><Y>1</Y><A>0.1</A></ArcTo>
            <LineTo IX="4"><X>0</X><Y>1</Y></LineTo>
            <LineTo IX="5"><X>0</X><Y>0</Y></LineTo>
          </Geom>
          <Connection IX="0"><X>2</X><Y>0.5</Y><DirX>1</DirX><DirY>0</DirY><Type>2</Type></Connection>
          <Prop NameU="Owner"><Label>Owner</Label><Value>Core</Value><Type>0</Type></Prop>
          <User NameU="tier"><Value>edge</Value></User>
          <Hyperlink NameU="Docs"><Description>Spec</Description><Address>https://example.org</Address><NewWindow>1</NewWindow></Hyperlink>
          <Text><cp IX="0"/><pp IX="0"/>Ingest <fld IX="0">1</fld></Text>
        </Shape>
        <Shape ID="2" Name="Logo" Type="Foreign">
          <XForm><PinX>7</PinX><PinY>5</PinY><Width>1</Width><Height>1</Height><LocPinX>0.5</LocPinX><LocPinY>0.5</LocPinY></XForm>
          <ForeignData ForeignType="Bitmap" CompressionType="PNG">{PNG_1X1_B64}</ForeignData>
        </Shape>
        <Shape ID="3" Name="Link" Type="Shape">
          <XForm1D><BeginX>3.5</BeginX><BeginY>5</BeginY><EndX>6.5</EndX><EndY>5</EndY></XForm1D>
          <Line><EndArrow>4</EndArrow></Line>
          <Misc><ObjType>2</ObjType></Misc>
        </Shape>
      </Shapes>
      <Connects>
        <Connect FromSheet="3" FromCell="BeginX" FromPart="9" ToSheet="1" ToCell="Connections.X1" ToPart="100"/>
        <Connect FromSheet="3" FromCell="EndX" FromPart="12" ToSheet="2" ToCell="PinX" ToPart="3"/>
      </Connects>
    </Page>
    <Page ID="2" Name="Watermark" Background="1">
      <PageSheet><PageProps><PageWidth>11</PageWidth><PageHeight>8.5</PageHeight></PageProps></PageSheet>
      <Shapes>
        <Shape ID="10" Name="Frame"><XForm><PinX>5.5</PinX><PinY>4.25</PinY><Width>10</Width><Height>7.5</Height><LocPinX>5</LocPinX><LocPinY>3.75</LocPinY></XForm></Shape>
      </Shapes>
    </Page>
  </Pages>
</VisioDocument>"##
        );

        let (doc, loaded) = read(xml.as_bytes()).expect("read vdx");
        assert_eq!(doc.title, "Legacy Architecture VDX");
        assert_eq!(loaded.pages, 2);
        assert_eq!(loaded.masters, 1);
        assert_eq!(loaded.media, 1);
        assert_eq!(doc.media[0].mime, "image/png");
        assert_eq!((doc.media[0].natural_w, doc.media[0].natural_h), (1, 1));

        let p1 = doc.page(1).expect("page 1");
        assert_eq!(p1.back_page, Some(2));
        assert_eq!(p1.layers.len(), 1);
        assert_eq!(p1.connects.len(), 2);

        let s1 = p1.shape(1).expect("shape 1");
        assert_eq!(s1.text.plain_string(), "Ingest 1");
        assert_eq!(s1.text.char_styles[0].font, "IBM Plex Sans");
        assert!(s1.text.char_styles[0].bold);
        assert_eq!(s1.text.tabs.len(), 1);
        assert_eq!(s1.properties.len(), 1);
        assert_eq!(s1.properties[0].value, "Core");
        assert_eq!(s1.hyperlinks.len(), 1);
        assert_eq!(s1.layer_members, vec![0]);
        assert_eq!(s1.geoms[0].rows.len(), 5);

        let s2 = p1.shape(2).expect("shape 2");
        assert_eq!(s2.kind, ShapeKind::Foreign { media: Some(1) });

        let s3 = p1.shape(3).expect("shape 3");
        assert!(s3.is_1d);
        assert_eq!(s3.geoms.len(), 1);

        // Native `.odiagram` round-trip succeeds cleanly.
        let native = write_diagram(&doc, None).expect("write .odiagram");
        let rt = read_diagram(&native).expect("read .odiagram");
        assert_eq!(rt.pages.len(), 2);
        assert_eq!(rt.media.len(), 1);
    }

    #[test]
    fn vdx_refuses_dtd_nan_degree99_and_drops_corrupt_or_oversized_foreign_data() {
        // DTD refused
        let dtd = br#"<?xml version="1.0"?><!DOCTYPE VisioDocument [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"/>"#;
        assert!(matches!(read(dtd), Err(VdxError::Xml(_))));

        // NaN refused
        let nan = br#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><Pages><Page ID="1"><Shapes><Shape ID="1"><XForm><PinX>NaN</PinX></XForm></Shape></Shapes></Page></Pages></VisioDocument>"#;
        assert!(read(nan).is_err());

        // Degree-99 NURBS refused
        let nurbs99 = br#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><Pages><Page ID="1"><Shapes><Shape ID="1"><Geom IX="0"><MoveTo><X>0</X><Y>0</Y></MoveTo><NURBSTo><X>1</X><Y>1</Y><A>1</A><B>1</B><C>0</C><D>1</D><E F="NURBS(1,99,0,0,0.5,0.5,0.5,1)">0</E></NURBSTo></Geom></Shape></Shapes></Page></Pages></VisioDocument>"#;
        assert!(read(nurbs99).is_err());

        // Corrupt TIFF inside ForeignData is dropped (never stored raw in doc.media).
        // "II*\0BADTIFF!" -> base64 "SUkqAEJBRFRJRkYh"
        let bad_tiff = br#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><Pages><Page ID="1"><Shapes><Shape ID="1" Type="Foreign"><ForeignData ForeignType="Bitmap" CompressionType="TIFF">SUkqAEJBRFRJRkYh</ForeignData></Shape></Shapes></Page></Pages></VisioDocument>"#;
        let (doc, loaded) = read(bad_tiff).expect("corrupt tiff safely dropped");
        assert!(doc.media.is_empty(), "corrupt TIFF must never be stored raw");
        assert!(loaded.report.lines().iter().any(|l| l.starts_with("dropped\t")));

        // Oversized base64 (>16 MiB decoded) dropped BEFORE decoding.
        let mut big = String::from(r#"<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core"><Pages><Page ID="1"><Shapes><Shape ID="1" Type="Foreign"><ForeignData ForeignType="Bitmap">"#);
        big.push_str(&"AAAA".repeat(5_600_000)); // ~16.8 MiB decoded
        big.push_str("</ForeignData></Shape></Shapes></Page></Pages></VisioDocument>");
        let (doc2, loaded2) = read(big.as_bytes()).expect("oversized foreign data safely dropped");
        assert!(doc2.media.is_empty());
        assert!(loaded2.report.lines().iter().any(|l| l.starts_with("dropped\t")));
    }
}
