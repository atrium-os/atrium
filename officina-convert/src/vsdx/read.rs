//! Hardened `[MS-VSDX]` reader (`.vsdx`, `.vssx`, `.vstx`, `.vsdm`, `.vssm`, `.vstm`).
//!
//! Runs exclusively under `feature = "read"` inside the sandboxed
//! `officina-convert` worker. Enforces every hostile-input ceiling in
//! `docs/spec/officina-diagram.md` §4.3 before allocation, uses
//! `quick_xml::NsReader` accepting both Visio 2012 (`2012/main`) and baseline
//! 2011 (`2011/1/core`) namespaces via local names, refuses all XML DTDs,
//! validates every OPC relationship target against path traversal, normalizes
//! TIFF media to PNG via `raster.rs`, and preserves untouched formulas,
//! unmodeled XML bags, and inert OPC parts (`.vsdm` VBA, OLE embeddings,
//! external data) with structured fidelity reporting.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use officina_diagram::containers::{
    parse_depends_on_refs, DEPENDSON_CALLOUT_TARGET, DEPENDSON_CONTAINED_BY, DEPENDSON_LIST_MEMBER,
};
use officina_diagram::model::*;
use officina_diagram::shapesheet::{parse_nurbs_formula, parse_polyline_formula};
use officina_diagram::units::{Unit, PT_PER_IN};
use quick_xml::events::{BytesStart, Event};
use quick_xml::name::ResolveResult;
use quick_xml::NsReader;

use super::*;
use crate::opc::{self, ContentTypes, OpcError, Rel};
use crate::raster;
use crate::report::{Kind, Report};
use crate::xml;
use crate::zip::{Archive, ZipError};

/// Maximum uncompressed byte size of a single XML part inside a Visio package.
pub const MAX_XML_BYTES: u64 = 64 << 20;
/// Maximum uncompressed byte size of a DrawingML theme part (`visio/theme/themeN.xml`).
pub const MAX_THEME_BYTES: u64 = 4 << 20;
/// Maximum uncompressed byte size of `visio/comments.xml`.
pub const MAX_COMMENTS_BYTES: u64 = 8 << 20;
/// Maximum total decoded text bytes inside a single XML part.
const MAX_PART_TEXT: usize = 64 << 20;
/// Maximum palette / face-name entries accepted from `document.xml`.
const MAX_PALETTE: usize = 4_096;
/// Maximum attributes accepted on a single XML element.
const MAX_ATTRS: usize = 256;

#[derive(Debug)]
pub enum VsdxError {
    Zip(ZipError),
    Xml(String),
    Bad(String),
    Limit(String),
}

impl fmt::Display for VsdxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VsdxError::Zip(e) => write!(f, "{e}"),
            VsdxError::Xml(e) => write!(f, "damaged Visio XML: {e}"),
            VsdxError::Bad(e) => write!(f, "not a Visio package this can read: {e}"),
            VsdxError::Limit(e) => write!(f, "Visio limit exceeded: {e}"),
        }
    }
}

impl std::error::Error for VsdxError {}

impl From<ZipError> for VsdxError {
    fn from(e: ZipError) -> Self {
        VsdxError::Zip(e)
    }
}

impl From<OpcError> for VsdxError {
    fn from(e: OpcError) -> Self {
        match e {
            OpcError::Zip(z) => VsdxError::Zip(z),
            OpcError::Xml(s) => VsdxError::Xml(s),
            OpcError::Bad(s) => VsdxError::Bad(s),
        }
    }
}

/// Statistics and structured fidelity report returned alongside a read diagram or stencil.
#[derive(Debug, Default)]
pub struct Loaded {
    pub report: Report,
    pub kind: Option<VsdxKind>,
    pub pages: u64,
    pub shapes: u64,
    pub masters: u64,
    pub media: u64,
}

// ── Namespace-aware bounded XML tree (`quick_xml::NsReader`) ─────────────────

#[derive(Debug, Clone)]
struct NsAttr {
    local: String,
    raw: String,
    val: String,
}

#[derive(Debug, Clone, Default)]
struct NsEl {
    local: String,
    ns: Option<String>,
    attrs: Vec<NsAttr>,
    kids: Vec<NsNode>,
}

#[derive(Debug, Clone)]
enum NsNode {
    El(NsEl),
    Text(String),
}

impl NsEl {
    fn attr(&self, local_name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| a.local == local_name)
            .map(|a| a.val.as_str())
    }

    fn rel_id(&self) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| a.raw == "r:id" || a.local == "id")
            .map(|a| a.val.as_str())
    }

    fn els(&self) -> impl Iterator<Item = &NsEl> {
        self.kids.iter().filter_map(|n| match n {
            NsNode::El(e) => Some(e),
            NsNode::Text(_) => None,
        })
    }

    fn child(&self, local_name: &str) -> Option<&NsEl> {
        self.els().find(|e| e.local == local_name)
    }

    fn children<'a>(&'a self, local_name: &'a str) -> impl Iterator<Item = &'a NsEl> + 'a {
        self.els().filter(move |e| e.local == local_name)
    }

    fn text(&self) -> String {
        let mut s = String::new();
        self.text_into(&mut s, MAX_TEXT_PER_SHAPE);
        s
    }

    fn text_into(&self, s: &mut String, cap: usize) {
        for k in &self.kids {
            if s.len() >= cap {
                break;
            }
            match k {
                NsNode::Text(t) => push_bounded(s, t, cap),
                NsNode::El(e) => e.text_into(s, cap),
            }
        }
    }
}

pub(crate) fn push_bounded(out: &mut String, s: &str, cap: usize) {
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

pub(crate) fn truncate_str(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn parse_ns_start(e: &BytesStart<'_>, ns: ResolveResult<'_>, part: &str) -> Result<NsEl, VsdxError> {
    let local = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
    let ns_str = match ns {
        ResolveResult::Bound(b) => Some(String::from_utf8_lossy(b.as_ref()).into_owned()),
        ResolveResult::Unbound => None,
        ResolveResult::Unknown(_) => None,
    };
    let mut attrs = Vec::new();
    for a in e.attributes() {
        let a = a.map_err(|err| VsdxError::Xml(format!("{part}: {err}")))?;
        if attrs.len() >= MAX_ATTRS {
            return Err(VsdxError::Limit(format!("{part}: too many attributes on <{local}>")));
        }
        let raw = String::from_utf8_lossy(a.key.as_ref()).into_owned();
        let a_local = String::from_utf8_lossy(a.key.local_name().as_ref()).into_owned();
        let val = a
            .unescape_value()
            .map_err(|err| VsdxError::Xml(format!("{part}: {err}")))?
            .into_owned();
        attrs.push(NsAttr { local: a_local, raw, val });
    }
    Ok(NsEl { local, ns: ns_str, attrs, kids: Vec::new() })
}

fn parse_xml_part(data: &[u8], part: &str) -> Result<NsEl, VsdxError> {
    let mut r = NsReader::from_reader(data);
    r.config_mut().trim_text(false);
    let mut stack: Vec<NsEl> = vec![NsEl { local: "#document".into(), ..Default::default() }];
    let mut count = 0usize;
    let mut text_bytes = 0usize;
    let mut buf = Vec::new();

    loop {
        let (ns, ev) = r
            .read_resolved_event_into(&mut buf)
            .map_err(|e| VsdxError::Xml(format!("{part}: {e}")))?;
        match ev {
            Event::DocType(_) => {
                return Err(VsdxError::Xml(format!("{part}: DOCTYPE is not permitted")));
            }
            Event::Start(e) => {
                count += 1;
                if count > xml::MAX_ELEMENTS || stack.len() > xml::MAX_DEPTH {
                    return Err(VsdxError::Limit(format!("{part}: XML exceeds element/depth limit")));
                }
                stack.push(parse_ns_start(&e, ns, part)?);
            }
            Event::Empty(e) => {
                count += 1;
                if count > xml::MAX_ELEMENTS {
                    return Err(VsdxError::Limit(format!("{part}: XML exceeds element limit")));
                }
                let el = parse_ns_start(&e, ns, part)?;
                let parent = stack
                    .last_mut()
                    .ok_or_else(|| VsdxError::Xml(format!("{part}: malformed XML stack")))?;
                parent.kids.push(NsNode::El(el));
            }
            Event::End(_) => {
                if stack.len() < 2 {
                    return Err(VsdxError::Xml(format!("{part}: unbalanced end tag")));
                }
                let el = stack
                    .pop()
                    .ok_or_else(|| VsdxError::Xml(format!("{part}: unbalanced end tag")))?;
                let parent = stack
                    .last_mut()
                    .ok_or_else(|| VsdxError::Xml(format!("{part}: unbalanced end tag")))?;
                parent.kids.push(NsNode::El(el));
            }
            Event::Text(t) => {
                let s = t
                    .unescape()
                    .map_err(|e| VsdxError::Xml(format!("{part}: {e}")))?;
                text_bytes = text_bytes.saturating_add(s.len());
                if text_bytes > MAX_PART_TEXT {
                    return Err(VsdxError::Limit(format!("{part}: XML text exceeds limit")));
                }
                if stack.len() > 1 {
                    if let Some(parent) = stack.last_mut() {
                        parent.kids.push(NsNode::Text(s.into_owned()));
                    }
                }
            }
            Event::CData(t) => {
                let raw = t.into_inner();
                text_bytes = text_bytes.saturating_add(raw.len());
                if text_bytes > MAX_PART_TEXT {
                    return Err(VsdxError::Limit(format!("{part}: XML CDATA exceeds limit")));
                }
                if stack.len() > 1 {
                    if let Some(parent) = stack.last_mut() {
                        parent.kids.push(NsNode::Text(String::from_utf8_lossy(&raw).into_owned()));
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }

    if stack.len() != 1 {
        return Err(VsdxError::Xml(format!("{part}: unclosed XML element")));
    }
    let doc = stack
        .pop()
        .ok_or_else(|| VsdxError::Xml(format!("{part}: empty XML")))?;
    doc.kids
        .into_iter()
        .find_map(|n| match n {
            NsNode::El(e) => Some(e),
            NsNode::Text(_) => None,
        })
        .ok_or_else(|| VsdxError::Xml(format!("{part}: no root element")))
}

fn read_xml_part(z: &Archive, name: &str) -> Result<Option<NsEl>, VsdxError> {
    read_xml_part_bounded(z, name, MAX_XML_BYTES)
}

fn read_xml_part_bounded(z: &Archive, name: &str, max_bytes: u64) -> Result<Option<NsEl>, VsdxError> {
    let Some(entry) = z.find(name) else {
        return Ok(None);
    };
    if entry.size > max_bytes {
        return Err(VsdxError::Limit(format!(
            "{name} exceeds {} MiB XML limit",
            max_bytes >> 20
        )));
    }
    let bytes = z.read(entry)?;
    parse_xml_part(&bytes, name).map(Some)
}

/// Strictly resolves an internal OPC target relative to `part`, rejecting
/// path traversal (`..` escaping above package root), backslashes, or control chars.
fn resolve_target_strict(part: &str, target: &str) -> Result<String, VsdxError> {
    if target.is_empty() || target.len() > opc::MAX_PART_PATH {
        return Err(VsdxError::Bad("invalid OPC relationship target length".into()));
    }
    if target.chars().any(|c| c.is_control() || c == '\\') {
        return Err(VsdxError::Bad("invalid characters in OPC relationship target".into()));
    }
    let mut parts: Vec<&str> = if target.starts_with('/') {
        Vec::new()
    } else {
        let dir = part.rsplit_once('/').map_or("", |(d, _)| d);
        dir.split('/').filter(|s| !s.is_empty()).collect()
    };
    for seg in target.split('/') {
        match seg {
            ".." => {
                if parts.pop().is_none() {
                    return Err(VsdxError::Bad(format!(
                        "OPC path traversal in relationship target: {target}"
                    )));
                }
            }
            "." | "" => {}
            s => parts.push(s),
        }
    }
    let resolved = parts.join("/");
    if !opc::path_ok(&resolved) {
        return Err(VsdxError::Bad(format!("invalid resolved OPC path: {resolved}")));
    }
    Ok(resolved)
}

/// Reads `.rels` for `part` enforcing `MAX_OPC_XML_BYTES`, `MAX_RELS`, DTD refusal,
/// and strict path-traversal rejection on every internal target.
fn read_rels_strict(z: &Archive, part: &str) -> Result<Vec<Rel>, VsdxError> {
    let rpath = opc::rels_path(part);
    let Some(entry) = z.find(&rpath) else {
        return Ok(Vec::new());
    };
    if entry.size > opc::MAX_OPC_XML_BYTES {
        return Err(VsdxError::Limit(format!(
            "{rpath} exceeds {} MiB limit",
            opc::MAX_OPC_XML_BYTES >> 20
        )));
    }
    let data = z.read(entry)?;
    let root = parse_xml_part(&data, &rpath)?;
    let mut out = Vec::new();
    for el in root.children("Relationship") {
        if out.len() >= opc::MAX_RELS {
            return Err(VsdxError::Limit(format!(
                "{rpath}: exceeds {} relationships",
                opc::MAX_RELS
            )));
        }
        let (Some(id), Some(raw_target)) = (el.attr("Id"), el.attr("Target")) else {
            continue;
        };
        let kind = el.attr("Type").unwrap_or("").to_string();
        let external = el
            .attr("TargetMode")
            .is_some_and(|m| m.eq_ignore_ascii_case("External"));
        let target = if external {
            raw_target.to_string()
        } else {
            resolve_target_strict(part, raw_target)?
        };
        out.push(Rel { id: id.to_string(), kind, target, external });
    }
    Ok(out)
}

fn check_visio_ns(el: &NsEl, part: &str) -> Result<(), VsdxError> {
    if let Some(ns) = &el.ns {
        if ns != NS_VISIO_2012 && ns != NS_VISIO_2011 {
            return Err(VsdxError::Bad(format!(
                "{part}: unexpected XML namespace {ns}"
            )));
        }
    }
    Ok(())
}

fn parse_comment_coord(
    el: &NsEl,
    primary: &str,
    fallback: &str,
    part: &str,
) -> Result<f64, VsdxError> {
    let Some(raw) = el
        .attr(primary)
        .or_else(|| el.attr(fallback))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(0.0);
    };
    let val = raw.parse::<f64>().map_err(|_| {
        VsdxError::Bad(format!("{part}: invalid comment coordinate {primary}={raw:?}"))
    })?;
    if !val.is_finite() {
        return Err(VsdxError::Bad(format!(
            "{part}: non-finite comment coordinate {primary}={raw:?}"
        )));
    }
    Ok(val)
}

// ── Public entry points ──────────────────────────────────────────────────────

/// Reads a `.vsdx`, `.vstx`, `.vsdm`, or `.vstm` Visio OPC package into a [`Diagram`].
pub fn read(data: &[u8]) -> Result<(Diagram, Loaded), VsdxError> {
    let z = Archive::open(data)?;
    let mut ctx = ReaderCtx::new(&z)?;
    ctx.parse_all()?;
    Ok((ctx.doc, ctx.loaded))
}

/// Reads a `.vssx` or `.vssm` Visio stencil package into a [`Stencil`].
pub fn read_stencil(data: &[u8]) -> Result<(Stencil, Loaded), VsdxError> {
    let (doc, loaded) = read(data)?;
    let stencil = Stencil {
        name: doc.title,
        theme: doc.theme,
        masters: doc.masters,
        media: doc.media,
    };
    Ok((stencil, loaded))
}

// ── Package reader state ─────────────────────────────────────────────────────

struct ReaderCtx<'a> {
    z: &'a Archive<'a>,
    ct: ContentTypes,
    doc: Diagram,
    loaded: Loaded,
    face_by_id: HashMap<u32, String>,
    media_by_path: HashMap<String, MediaId>,
    media_total_bytes: usize,
    opaque_xml_total_bytes: usize,
    consumed_parts: HashSet<String>,
    consumed_rels: HashSet<String>,
}

impl<'a> ReaderCtx<'a> {
    fn new(z: &'a Archive<'a>) -> Result<Self, VsdxError> {
        let ct = opc::read_content_types(z)?;
        let mut doc = Diagram::new();
        doc.pages.clear();
        doc.next_id = 1;
        Ok(ReaderCtx {
            z,
            ct,
            doc,
            loaded: Loaded::default(),
            face_by_id: HashMap::new(),
            media_by_path: HashMap::new(),
            media_total_bytes: 0,
            opaque_xml_total_bytes: 0,
            consumed_parts: HashSet::new(),
            consumed_rels: HashSet::new(),
        })
    }

    fn mark_consumed(&mut self, part: &str) {
        self.consumed_parts.insert(part.to_ascii_lowercase());
    }

    fn mark_rels_consumed(&mut self, part: &str) {
        self.consumed_rels.insert(opc::rels_path(part).to_ascii_lowercase());
    }

    fn parse_all(&mut self) -> Result<(), VsdxError> {
        self.mark_consumed("[Content_Types].xml");
        self.mark_rels_consumed("");
        let root_rels = read_rels_strict(self.z, "")?;

        // Core properties (`docProps/core.xml`) for document title.
        if let Some(core_rel) = root_rels
            .iter()
            .find(|r| !r.external && r.short_kind().eq_ignore_ascii_case("core-properties"))
        {
            if let Some(core) = read_xml_part(self.z, &core_rel.target)? {
                self.mark_consumed(&core_rel.target);
                if let Some(t) = core.child("title") {
                    let title = t.text().trim().to_string();
                    if !title.is_empty() {
                        self.doc.title = truncate_str(&title, MAX_NAME_BYTES);
                    }
                }
            }
        }

        // Main document part (`visio/document.xml`).
        let doc_path = root_rels
            .iter()
            .find(|r| {
                !r.external
                    && (r.kind == REL_DOCUMENT
                        || r.short_kind().eq_ignore_ascii_case("document")
                        || r.short_kind().eq_ignore_ascii_case("officeDocument"))
            })
            .map(|r| r.target.clone())
            .unwrap_or_else(|| "visio/document.xml".to_string());

        let doc_ct = self.ct.media_type(&doc_path).unwrap_or(CT_DRAWING).to_string();
        self.loaded.kind = Some(VsdxKind::from_content_type(&doc_ct));

        let doc_root = read_xml_part(self.z, &doc_path)?
            .ok_or_else(|| VsdxError::Bad(format!("missing main Visio document part: {doc_path}")))?;
        check_visio_ns(&doc_root, &doc_path)?;
        self.mark_consumed(&doc_path);
        self.mark_rels_consumed(&doc_path);

        let doc_rels = read_rels_strict(self.z, &doc_path)?;

        // Parse theme (`visio/theme/themeN.xml`) BEFORE document.xml StyleSheets/Masters/Pages
        // so THEMEVAL / THEMEGUARD color and font references resolve against the true DrawingML palette.
        if let Some(theme_rel) = doc_rels
            .iter()
            .find(|r| !r.external && (r.kind == REL_THEME || r.short_kind().eq_ignore_ascii_case("theme")))
        {
            if let Some(theme_el) = read_xml_part_bounded(self.z, &theme_rel.target, MAX_THEME_BYTES)? {
                self.mark_consumed(&theme_rel.target);
                parse_theme(&theme_el, &mut self.doc.theme);
            }
        }

        // Parse document.xml internals (Colors, FaceNames, StyleSheets, DocumentSheet, DocumentSettings).
        self.parse_document_xml(&doc_root)?;

        // Parse masters (`visio/masters/masters.xml` + `masterN.xml`).
        if let Some(masters_rel) = doc_rels
            .iter()
            .find(|r| !r.external && r.short_kind().eq_ignore_ascii_case("masters"))
        {
            self.parse_masters(&masters_rel.target)?;
        }

        // Parse pages (`visio/pages/pages.xml` + `pageN.xml`).
        if let Some(pages_rel) = doc_rels
            .iter()
            .find(|r| !r.external && r.short_kind().eq_ignore_ascii_case("pages"))
        {
            self.parse_pages(&pages_rel.target)?;
        }

        // Parse `[MS-VSDX]` review comments (`visio/comments.xml`) losslessly into
        // `Diagram::{comment_authors, comments}` with DTD refusal and strict ceilings.
        if let Some(comments_rel) = doc_rels
            .iter()
            .find(|r| !r.external && (r.kind == REL_COMMENTS || r.short_kind().eq_ignore_ascii_case("comments")))
        {
            self.parse_comments(&comments_rel.target)?;
        }

        // Collect all remaining inert OPC parts (VBA, OLE embeddings, external data, windows.xml, unknown parts).
        self.collect_inert_parts()?;

        // Update `next_id` strictly above all observed IDs.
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
        for a in &self.doc.comment_authors {
            max_id = max_id.max(a.id);
        }
        for c in &self.doc.comments {
            max_id = max_id.max(c.id);
        }
        self.doc.next_id = max_id.saturating_add(1);

        self.loaded.pages = self.doc.pages.len() as u64;
        self.loaded.masters = self.doc.masters.len() as u64;
        self.loaded.media = self.doc.media.len() as u64;
        Ok(())
    }

    fn parse_comments(&mut self, part_path: &str) -> Result<(), VsdxError> {
        let Some(root) = read_xml_part_bounded(self.z, part_path, MAX_COMMENTS_BYTES)? else {
            return Ok(());
        };
        check_visio_ns(&root, part_path)?;
        self.mark_consumed(part_path);

        let mut seen_authors: HashSet<u32> = HashSet::new();
        for authors_el in root.children("Authors") {
            for ae in authors_el.children("AuthorEntry") {
                if self.doc.comment_authors.len() >= MAX_COMMENT_AUTHORS {
                    return Err(VsdxError::Limit(format!(
                        "{part_path}: exceeds MAX_COMMENT_AUTHORS ({MAX_COMMENT_AUTHORS})"
                    )));
                }
                let Some(id) = ae.attr("ID").and_then(|s| s.trim().parse::<u32>().ok()) else {
                    continue;
                };
                if !seen_authors.insert(id) {
                    continue;
                }
                let name = truncate_str(ae.attr("Name").unwrap_or(""), MAX_NAME_BYTES);
                let initials = truncate_str(ae.attr("Initials").unwrap_or(""), MAX_NAME_BYTES);
                self.doc
                    .comment_authors
                    .push(CommentAuthor { id, name, initials });
            }
        }

        let max_total_comments = MAX_PAGES.saturating_mul(MAX_COMMENTS_PER_PAGE);
        let default_page_id = self.doc.pages.first().map(|p| p.id).unwrap_or(1);
        let mut per_page_count: HashMap<PageId, usize> = HashMap::new();
        let mut seen_comment_ids: HashSet<u32> = HashSet::new();
        let mut next_comment_id: u32 = 1;

        let entries = root
            .children("CommentList")
            .flat_map(|cl| cl.children("CommentEntry"))
            .chain(root.children("CommentEntry"));

        for ce in entries {
            if self.doc.comments.len() >= max_total_comments {
                return Err(VsdxError::Limit(format!(
                    "{part_path}: exceeds total comments limit ({max_total_comments})"
                )));
            }

            let page_id = match ce.attr("PageID").map(str::trim).filter(|s| !s.is_empty()) {
                Some(raw) => raw.parse::<PageId>().map_err(|_| {
                    VsdxError::Bad(format!("{part_path}: invalid comment PageID {raw:?}"))
                })?,
                None => default_page_id,
            };

            let cnt = per_page_count.entry(page_id).or_insert(0);
            if *cnt >= MAX_COMMENTS_PER_PAGE {
                return Err(VsdxError::Limit(format!(
                    "{part_path}: page {page_id} exceeds MAX_COMMENTS_PER_PAGE ({MAX_COMMENTS_PER_PAGE})"
                )));
            }
            *cnt += 1;

            let shape_id = match ce.attr("ShapeID").map(str::trim).filter(|s| !s.is_empty()) {
                None => None,
                Some(raw) => {
                    let sid = raw.parse::<ShapeId>().map_err(|_| {
                        VsdxError::Bad(format!("{part_path}: invalid comment ShapeID {raw:?}"))
                    })?;
                    (sid > 0).then_some(sid)
                }
            };

            let author_id = match ce.attr("AuthorID").map(str::trim).filter(|s| !s.is_empty()) {
                Some(raw) => raw.parse::<u32>().map_err(|_| {
                    VsdxError::Bad(format!("{part_path}: invalid comment AuthorID {raw:?}"))
                })?,
                None => 0,
            };
            if !seen_authors.contains(&author_id) {
                self.loaded
                    .report
                    .note(Kind::Approximate, "comment references unknown author ID");
            }

            let x_in = parse_comment_coord(ce, "X", "PinX", part_path)?;
            let y_in = parse_comment_coord(ce, "Y", "PinY", part_path)?;

            let text = ce.text();
            if text.len() > MAX_COMMENT_BYTES {
                return Err(VsdxError::Limit(format!(
                    "{part_path}: comment text exceeds MAX_COMMENT_BYTES ({MAX_COMMENT_BYTES})"
                )));
            }

            let date_raw = ce
                .attr("CreateDate")
                .or_else(|| ce.attr("EditDate"))
                .or_else(|| ce.attr("Date"))
                .unwrap_or("");
            let date_iso = truncate_str(date_raw.trim(), MAX_NAME_BYTES);

            let resolved = ce
                .attr("Done")
                .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));

            let id = match ce
                .attr("ID")
                .and_then(|s| s.trim().parse::<u32>().ok())
                .filter(|&cid| cid > 0 && !seen_comment_ids.contains(&cid))
            {
                Some(cid) => cid,
                None => {
                    while seen_comment_ids.contains(&next_comment_id) {
                        next_comment_id = next_comment_id.saturating_add(1);
                    }
                    let allocated = next_comment_id;
                    next_comment_id = next_comment_id.saturating_add(1);
                    allocated
                }
            };
            seen_comment_ids.insert(id);

            self.doc.comments.push(CommentEntry {
                id,
                page_id,
                shape_id,
                author_id,
                x_in,
                y_in,
                date_iso,
                text,
                resolved,
            });
        }

        Ok(())
    }

    fn parse_document_xml(&mut self, root: &NsEl) -> Result<(), VsdxError> {
        // `<Colors>`
        if let Some(colors) = root.child("Colors") {
            let mut entries: Vec<(usize, u32)> = Vec::new();
            for ce in colors.children("ColorEntry") {
                if entries.len() >= MAX_PALETTE {
                    return Err(VsdxError::Limit("Colors palette exceeds limit".into()));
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
                    return Err(VsdxError::Limit("FaceNames exceeds limit".into()));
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
                    return Err(VsdxError::Limit("exceeds MAX_STYLESHEETS".into()));
                }
                let ss = self.parse_stylesheet(ss_el)?;
                self.doc.style_sheets.push(ss);
            }
            self.guard_stylesheet_cycles();
        }

        // `<DocumentSheet>`
        if let Some(ds) = root.child("DocumentSheet") {
            for cell_el in ds.children("Cell") {
                if self.doc.doc_cells.len() >= MAX_OPAQUE_CELLS_PER_SHAPE {
                    self.loaded
                        .report
                        .note(Kind::Dropped, "DocumentSheet cells beyond limit");
                    break;
                }
                if let Some((name, cell)) = parse_cell(cell_el, &mut self.loaded.report)? {
                    self.doc.doc_cells.insert(name, cell);
                }
            }
        }

        // `<DocumentSettings>` defaults preserved in doc_cells if present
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

        Ok(())
    }

    fn parse_stylesheet(&mut self, el: &NsEl) -> Result<StyleSheet, VsdxError> {
        let id = el.attr("ID").and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        let name = truncate_str(
            el.attr("Name").or_else(|| el.attr("NameU")).unwrap_or(""),
            MAX_NAME_BYTES,
        );
        let line_style = el.attr("LineStyle").and_then(|s| s.parse::<u32>().ok());
        let fill_style = el.attr("FillStyle").and_then(|s| s.parse::<u32>().ok());
        let text_style = el.attr("TextStyle").and_then(|s| s.parse::<u32>().ok());

        let mut cells = BTreeMap::new();
        for cell_el in el.children("Cell") {
            if cells.len() >= MAX_OPAQUE_CELLS_PER_SHAPE {
                self.loaded
                    .report
                    .note(Kind::Dropped, "StyleSheet cells beyond limit");
                break;
            }
            if let Some((k, c)) = parse_cell(cell_el, &mut self.loaded.report)? {
                cells.insert(k, c);
            }
        }
        let mut style = ShapeStyle {
            line_style,
            fill_style,
            text_style,
            ..Default::default()
        };
        apply_style_cells(&cells, &self.doc.theme, &mut style);
        if let Some(grad_sec) = el.children("Section").find(|s| s.attr("N") == Some("FillGradient")) {
            apply_fill_gradient_section(
                grad_sec,
                &cells,
                &self.doc.theme,
                &mut style,
                &mut self.loaded.report,
            )?;
        }

        Ok(StyleSheet { id, name, line_style, fill_style, text_style, style, cells })
    }

    /// Detects and breaks cycles / excessive inheritance depth (`> MAX_INHERIT_DEPTH`)
    /// independently across the three StyleSheet channels (`LineStyle`, `FillStyle`, `TextStyle`).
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
                self.loaded
                    .report
                    .note_at(Kind::Approximate, "cyclic or deep StyleSheet LineStyle chain broken", || {
                        format!("StyleSheet {}", ss.id)
                    });
            }
            if bad_fill.contains(&ss.id) {
                ss.fill_style = None;
                ss.style.fill_style = None;
                self.loaded
                    .report
                    .note_at(Kind::Approximate, "cyclic or deep StyleSheet FillStyle chain broken", || {
                        format!("StyleSheet {}", ss.id)
                    });
            }
            if bad_text.contains(&ss.id) {
                ss.text_style = None;
                ss.style.text_style = None;
                self.loaded
                    .report
                    .note_at(Kind::Approximate, "cyclic or deep StyleSheet TextStyle chain broken", || {
                        format!("StyleSheet {}", ss.id)
                    });
            }
        }
    }

    fn parse_masters(&mut self, masters_path: &str) -> Result<(), VsdxError> {
        let Some(root) = read_xml_part(self.z, masters_path)? else {
            return Ok(());
        };
        check_visio_ns(&root, masters_path)?;
        self.mark_consumed(masters_path);
        self.mark_rels_consumed(masters_path);

        let m_rels = read_rels_strict(self.z, masters_path)?;
        let rel_map: HashMap<&str, &Rel> = m_rels.iter().map(|r| (r.id.as_str(), r)).collect();

        for child in root.els() {
            match child.local.as_str() {
                "Master" => {
                    if self.doc.masters.len() >= MAX_MASTERS {
                        return Err(VsdxError::Limit("exceeds MAX_MASTERS".into()));
                    }
                    let id = child.attr("ID").and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
                    let name = truncate_str(
                        child.attr("Name").or_else(|| child.attr("NameU")).unwrap_or(""),
                        MAX_NAME_BYTES,
                    );
                    let prompt = truncate_str(child.attr("Prompt").unwrap_or(""), MAX_NAME_BYTES);
                    let unique_id = truncate_str(child.attr("UniqueID").unwrap_or(""), MAX_NAME_BYTES);
                    let master_type = match child.attr("MasterType").unwrap_or("1") {
                        "2" | "DataGraphic" => MasterType::DataGraphic,
                        "3" | "Theme" => MasterType::Theme,
                        _ => MasterType::Normal,
                    };

                    let mut shapes = Vec::new();
                    let mut root_shapes = Vec::new();
                    let mut used_ids = HashSet::new();
                    let mut next_fallback_id = 1u32;

                    if let Some(rel_el) = child.child("Rel") {
                        if let Some(rid) = rel_el.rel_id() {
                            if let Some(rel) = rel_map.get(rid) {
                                if !rel.external {
                                    if let Some(mc_el) = read_xml_part(self.z, &rel.target)? {
                                        check_visio_ns(&mc_el, &rel.target)?;
                                        self.mark_consumed(&rel.target);
                                        self.mark_rels_consumed(&rel.target);
                                        let part_rels = read_rels_strict(self.z, &rel.target)?;
                                        if let Some(shapes_el) = mc_el.child("Shapes") {
                                            let mut shape_count = 0usize;
                                            for sh_el in shapes_el.children("Shape") {
                                                let sid = self.parse_shape_tree(
                                                    sh_el,
                                                    &part_rels,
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
                                    }
                                }
                            }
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
                "MasterShortcut" => {
                    let name = child.attr("Name").or_else(|| child.attr("NameU")).unwrap_or("shortcut");
                    self.loaded.report.note_at(
                        Kind::Approximate,
                        "MasterShortcut referencing external stencil",
                        || name.to_string(),
                    );
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn parse_pages(&mut self, pages_path: &str) -> Result<(), VsdxError> {
        let Some(root) = read_xml_part(self.z, pages_path)? else {
            return Ok(());
        };
        check_visio_ns(&root, pages_path)?;
        self.mark_consumed(pages_path);
        self.mark_rels_consumed(pages_path);

        let p_rels = read_rels_strict(self.z, pages_path)?;
        let rel_map: HashMap<&str, &Rel> = p_rels.iter().map(|r| (r.id.as_str(), r)).collect();

        for page_el in root.children("Page") {
            if self.doc.pages.len() >= MAX_PAGES {
                return Err(VsdxError::Limit("exceeds MAX_PAGES".into()));
            }
            let id = page_el.attr("ID").and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
            let name = truncate_str(
                page_el.attr("Name").or_else(|| page_el.attr("NameU")).unwrap_or("Page"),
                MAX_NAME_BYTES,
            );
            let mut page = Page::new(id, name);
            page.is_background = matches!(page_el.attr("Background"), Some("1") | Some("true") | Some("True"));
            page.back_page = page_el.attr("BackPage").and_then(|s| s.parse::<u32>().ok());

            if let Some(ps_el) = page_el.child("PageSheet") {
                self.parse_page_sheet(ps_el, &mut page)?;
            }

            if let Some(rel_el) = page_el.child("Rel") {
                if let Some(rid) = rel_el.rel_id() {
                    if let Some(rel) = rel_map.get(rid) {
                        if !rel.external {
                            self.parse_page_contents(&rel.target, &mut page)?;
                        }
                    }
                }
            }

            page.shapes.sort_by_key(|s| s.id);
            resolve_structure_relationships(&mut page);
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
                self.loaded
                    .report
                    .note_at(Kind::Approximate, "cyclic or deep BackPage chain broken", || {
                        format!("Page {} ({})", p.id, p.name)
                    });
            }
        }
    }

    fn parse_page_sheet(&mut self, el: &NsEl, page: &mut Page) -> Result<(), VsdxError> {
        for cell_el in el.children("Cell") {
            if page.cells.len() >= MAX_OPAQUE_CELLS_PER_SHAPE {
                self.loaded
                    .report
                    .note(Kind::Dropped, "PageSheet cells beyond limit");
                break;
            }
            let Some((name, cell)) = parse_cell(cell_el, &mut self.loaded.report)? else {
                continue;
            };
            match name.as_str() {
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
                "AutoSize" | "PageAutoSize" => {
                    page.auto_expand = cell.val.as_bool();
                }
                _ => {}
            }
            page.cells.insert(name, cell);
        }

        let mut page_opaque_bytes = 0usize;
        for sec_el in el.children("Section") {
            let sec_name = sec_el.attr("N").unwrap_or("");
            if sec_name == "Layer" {
                for row_el in sec_el.children("Row") {
                    if page.layers.len() >= MAX_LAYERS {
                        return Err(VsdxError::Limit("exceeds MAX_LAYERS".into()));
                    }
                    let id = row_el
                        .attr("IX")
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(page.layers.len() as u32);
                    let mut layer = Layer { id, ..Default::default() };
                    for c_el in row_el.children("Cell") {
                        let Some((cn, c)) = parse_cell(c_el, &mut self.loaded.report)? else {
                            continue;
                        };
                        match cn.as_str() {
                            "Name" => {
                                layer.name = truncate_str(&cell_as_string(&c), MAX_NAME_BYTES);
                            }
                            "Color" => {
                                let raw = cell_as_string(&c);
                                // 255 in Visio means "no layer color override".
                                if raw.trim() == "255" {
                                    layer.color = None;
                                } else if let Some(rgb) = parse_hex_rgb(&raw) {
                                    layer.color = Some(rgb);
                                } else if let Some(idx) = raw.trim().parse::<usize>().ok() {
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
            } else if page.opaque_sections.len() < 128 {
                if let Some(sec) = self.parse_opaque_section(sec_el, &mut page_opaque_bytes)? {
                    page.opaque_sections.push(sec);
                }
            } else {
                self.loaded
                    .report
                    .note(Kind::Dropped, "PageSheet opaque sections beyond limit");
            }
        }
        Ok(())
    }

    fn parse_page_contents(&mut self, page_path: &str, page: &mut Page) -> Result<(), VsdxError> {
        let Some(root) = read_xml_part(self.z, page_path)? else {
            return Ok(());
        };
        check_visio_ns(&root, page_path)?;
        self.mark_consumed(page_path);
        self.mark_rels_consumed(page_path);

        let part_rels = read_rels_strict(self.z, page_path)?;

        let mut used_ids = HashSet::new();
        let mut next_fallback_id = 1u32;
        let mut used_guide_ids = HashSet::new();
        let mut next_guide_id = 1u32;
        let mut shape_count = 0usize;
        if let Some(shapes_el) = root.child("Shapes") {
            for sh_el in shapes_el.children("Shape") {
                if sh_el.attr("Type") == Some("Guide") {
                    self.parse_guide_shape(
                        sh_el,
                        page,
                        &mut used_guide_ids,
                        &mut next_guide_id,
                    )?;
                    continue;
                }
                let sid = self.parse_shape_tree(
                    sh_el,
                    &part_rels,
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

        if let Some(connects_el) = root.child("Connects") {
            for c_el in connects_el.children("Connect") {
                if page.connects.len() >= MAX_CONNECTS {
                    return Err(VsdxError::Limit("exceeds MAX_CONNECTS".into()));
                }
                let Some(from_sheet) = c_el.attr("FromSheet").and_then(|s| s.parse::<u32>().ok()) else {
                    continue;
                };
                let Some(to_sheet) = c_el.attr("ToSheet").and_then(|s| s.parse::<u32>().ok()) else {
                    continue;
                };
                let from_cell = truncate_str(c_el.attr("FromCell").unwrap_or(""), MAX_NAME_BYTES);
                let to_cell = truncate_str(c_el.attr("ToCell").unwrap_or(""), MAX_NAME_BYTES);
                let from_part = c_el.attr("FromPart").and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
                let to_part = c_el.attr("ToPart").and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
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
        Ok(())
    }

    /// Parses a top-level `[MS-VSDX]` `<Shape Type="Guide">` into `page.guides`
    /// without adding it as a visible 2D/1D shape.
    fn parse_guide_shape(
        &mut self,
        el: &NsEl,
        page: &mut Page,
        used_guide_ids: &mut HashSet<u32>,
        next_guide_id: &mut u32,
    ) -> Result<(), VsdxError> {
        if page.guides.len() >= MAX_GUIDES_PER_PAGE {
            return Err(VsdxError::Limit("exceeds MAX_GUIDES_PER_PAGE".into()));
        }

        let raw_id = el.attr("ID").and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        let mut pin_x: Option<f64> = None;
        let mut pin_y: Option<f64> = None;
        let mut begin_x: Option<f64> = None;
        let mut begin_y: Option<f64> = None;
        let mut end_x: Option<f64> = None;
        let mut end_y: Option<f64> = None;
        let mut angle: Option<(f64, Unit)> = None;

        for cell_el in el.children("Cell") {
            let Some((cname, cell)) = parse_cell(cell_el, &mut self.loaded.report)? else {
                continue;
            };
            let parse_coord = |c: &Cell, label: &str| -> Result<Option<f64>, VsdxError> {
                match &c.val {
                    CellVal::Empty => Ok(None),
                    _ => match c.val.as_f64() {
                        Some(v) if v.is_finite() => Ok(Some(v)),
                        _ => Err(VsdxError::Bad(format!(
                            "invalid or non-finite {label} on Guide shape"
                        ))),
                    },
                }
            };
            match cname.as_str() {
                "PinX" => pin_x = parse_coord(&cell, "PinX")?,
                "PinY" => pin_y = parse_coord(&cell, "PinY")?,
                "BeginX" => begin_x = parse_coord(&cell, "BeginX")?,
                "BeginY" => begin_y = parse_coord(&cell, "BeginY")?,
                "EndX" => end_x = parse_coord(&cell, "EndX")?,
                "EndY" => end_y = parse_coord(&cell, "EndY")?,
                "Angle" => {
                    if let Some(v) = parse_coord(&cell, "Angle")? {
                        angle = Some((v, cell.unit));
                    }
                }
                _ => {}
            }
        }

        // Optional `<Section N="Geometry">` `<Row T="InfiniteLine">` fallback.
        let mut inf_line: Option<(f64, f64, f64, f64)> = None;
        for sec_el in el.children("Section") {
            if sec_el.attr("N") == Some("Geometry") {
                for row_el in sec_el.children("Row") {
                    if row_el.attr("T") == Some("InfiniteLine") {
                        let (mut rx, mut ry, mut ra, mut rb) = (None, None, None, None);
                        for cell_el in row_el.children("Cell") {
                            if let Some((cn, cell)) = parse_cell(cell_el, &mut self.loaded.report)? {
                                match cn.as_str() {
                                    "X" => rx = cell.val.as_f64(),
                                    "Y" => ry = cell.val.as_f64(),
                                    "A" => ra = cell.val.as_f64(),
                                    "B" => rb = cell.val.as_f64(),
                                    _ => {}
                                }
                            }
                        }
                        if let (Some(x), Some(y), Some(a), Some(b)) = (rx, ry, ra, rb) {
                            inf_line = Some((x, y, a, b));
                        }
                    }
                }
            }
        }

        // Determine orientation and position:
        // 1. Begin/End segment (`BeginX==EndX` -> Vertical, `BeginY==EndY` -> Horizontal).
        // 2. `Angle` (`|sin(a)| > |cos(a)|` -> Vertical, else Horizontal).
        // 3. `InfiniteLine` direction vector.
        // 4. `PinX` / `PinY` fallback.
        let resolved: Option<(GuideAxis, f64)> =
            if let (Some(bx), Some(by), Some(ex), Some(ey)) = (begin_x, begin_y, end_x, end_y) {
                let dx = (ex - bx).abs();
                let dy = (ey - by).abs();
                if dx <= 1e-6 && dy > 1e-6 {
                    Some((GuideAxis::Vertical, pin_x.unwrap_or(bx)))
                } else if dy <= 1e-6 && dx > 1e-6 {
                    Some((GuideAxis::Horizontal, pin_y.unwrap_or(by)))
                } else if dy > dx + 1e-6 {
                    Some((GuideAxis::Vertical, pin_x.unwrap_or((bx + ex) * 0.5)))
                } else if dx > dy + 1e-6 {
                    Some((GuideAxis::Horizontal, pin_y.unwrap_or((by + ey) * 0.5)))
                } else {
                    None
                }
            } else {
                None
            };

        let resolved = resolved.or_else(|| {
            let (raw_a, unit) = angle?;
            let rad = if unit == Unit::Deg && raw_a.abs() > std::f64::consts::TAU {
                raw_a.to_radians()
            } else {
                raw_a
            };
            if rad.sin().abs() > rad.cos().abs() {
                pin_x.or(begin_x).or(end_x).map(|x| (GuideAxis::Vertical, x))
            } else {
                pin_y.or(begin_y).or(end_y).map(|y| (GuideAxis::Horizontal, y))
            }
        });

        let resolved = resolved.or_else(|| {
            let (x, y, a, b) = inf_line?;
            let dx = (a - x).abs();
            let dy = (b - y).abs();
            if dx <= 1e-6 && dy > 1e-6 {
                Some((GuideAxis::Vertical, pin_x.unwrap_or(x)))
            } else if dy <= 1e-6 && dx > 1e-6 {
                Some((GuideAxis::Horizontal, pin_y.unwrap_or(y)))
            } else {
                None
            }
        });

        let resolved = resolved.or_else(|| {
            if let (Some(x), None) = (pin_x, pin_y) {
                Some((GuideAxis::Vertical, x))
            } else if let Some(y) = pin_y {
                Some((GuideAxis::Horizontal, y))
            } else {
                pin_x.map(|x| (GuideAxis::Vertical, x))
            }
        });

        let Some((axis, pos_in)) = resolved else {
            self.loaded
                .report
                .note(Kind::Dropped, "Guide shape without coordinates skipped");
            return Ok(());
        };
        if !pos_in.is_finite() {
            return Err(VsdxError::Bad("non-finite Guide coordinate".into()));
        }

        let id = alloc_unique_shape_id(raw_id, used_guide_ids, next_guide_id);
        page.guides.push(Guide { id, axis, pos_in });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_shape_tree(
        &mut self,
        el: &NsEl,
        part_rels: &[Rel],
        out_shapes: &mut Vec<Shape>,
        used_ids: &mut HashSet<ShapeId>,
        next_fallback_id: &mut u32,
        shape_count: &mut usize,
        max_shapes: usize,
        depth: usize,
        inherited_master: Option<MasterId>,
    ) -> Result<ShapeId, VsdxError> {
        if depth > MAX_GROUP_DEPTH {
            return Err(VsdxError::Limit("exceeds MAX_GROUP_DEPTH".into()));
        }
        *shape_count += 1;
        if *shape_count > max_shapes {
            return Err(VsdxError::Limit("exceeds shape count limit".into()));
        }

        let raw_id = el
            .attr("ID")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(*shape_count as u32);
        // Ensure unique ShapeId per page/master in amortized O(N) via monotonic cursor
        // (native.rs requires sorted unique ShapeIds; skips 0 and wraps past u32::MAX).
        let id = alloc_unique_shape_id(raw_id, used_ids, next_fallback_id);

        let name = truncate_str(
            el.attr("Name")
                .or_else(|| el.attr("NameU"))
                .unwrap_or(&format!("Shape.{id}")),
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

        // Direct `<Cell>` children (single-row ShapeSheet sections).
        let mut shape_opaque_bytes = 0usize;
        let mut has_1d_cell = false;
        let mut explicit_xf: u8 = 0; // bits 0..6: PinX, PinY, LocPinX, LocPinY, Width, Height, Angle
        let mut line1d = shape.line_1d.unwrap_or_default();
        let mut txt_xf: Option<TextTransform> = None;

        for cell_el in el.children("Cell") {
            let Some((cname, cell)) = parse_cell(cell_el, &mut self.loaded.report)? else {
                continue;
            };
            if is_modeled_direct_cell(&cname) {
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
                apply_direct_cell(
                    &cname,
                    &cell,
                    &mut shape,
                    &mut line1d,
                    &mut has_1d_cell,
                    &mut txt_xf,
                );
                if shape.cells.len() < MAX_OPAQUE_CELLS_PER_SHAPE {
                    shape.cells.insert(cname, cell);
                } else {
                    self.loaded
                        .report
                        .note(Kind::Dropped, "ShapeSheet cells beyond per-shape limit");
                }
            } else {
                // Unmodeled direct cell -> bounded per-shape opaque bag.
                let cost = estimate_cell_wire_bytes(&cname, &cell);
                if shape.opaque_cells.len() >= MAX_OPAQUE_CELLS_PER_SHAPE
                    || shape_opaque_bytes.saturating_add(cost) > MAX_OPAQUE_BYTES_PER_SHAPE
                    || self.opaque_xml_total_bytes.saturating_add(cost) > MAX_OPAQUE_XML_TOTAL
                {
                    self.loaded
                        .report
                        .note(Kind::Dropped, "unmodeled ShapeSheet cells exceeding opaque XML budget");
                } else {
                    shape_opaque_bytes += cost;
                    self.opaque_xml_total_bytes += cost;
                    shape.opaque_cells.insert(cname, cell);
                }
            }
        }

        if has_1d_cell {
            shape.is_1d = true;
            shape.line_1d = Some(line1d);
            // `[MS-VSDX]` 1D transform derivation: when a 1D connector specifies BeginX/Y & EndX/Y
            // without explicit PinX/Y, LocPinX/Y, Width, Height, or Angle cells, derive the missing
            // transform cells from the 1D endpoints so local `(0,0)..(Width,0)` maps to `Begin..End`.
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
            // Preserve local routing/jump overrides applied to a master-inherited 1D shape.
            shape.line_1d = Some(line1d);
        }
        if let Some(tx) = txt_xf {
            if tx.is_finite() {
                shape.text.xform = Some(tx);
            }
        }
        apply_style_cells(&shape.cells, &self.doc.theme, &mut shape.style);

        // Multi-row `<Section>` children.
        let mut para_bullets: HashMap<u32, String> = HashMap::new();
        let mut del_all_props = false;
        let mut del_prop_names: HashSet<String> = HashSet::new();
        for sec_el in el.children("Section") {
            let sec_name = sec_el.attr("N").unwrap_or("");
            match sec_name {
                "Geometry" => {
                    if shape.geoms.len() >= MAX_GEOM_SECTIONS {
                        return Err(VsdxError::Limit("exceeds MAX_GEOM_SECTIONS".into()));
                    }
                    let gs = self.parse_geom_section(
                        sec_el,
                        shape.geoms.len() as u32,
                        enclosing_master,
                        master_shape_id,
                    )?;
                    shape.geoms.push(gs);
                }
                "FillGradient" => {
                    apply_fill_gradient_section(
                        sec_el,
                        &shape.cells,
                        &self.doc.theme,
                        &mut shape.style,
                        &mut self.loaded.report,
                    )?;
                }
                "Character" => {
                    self.parse_character_section(sec_el, &shape.cells, &mut shape.text.char_styles)?;
                }
                "Paragraph" => {
                    parse_paragraph_section(
                        sec_el,
                        &mut shape.text.para_styles,
                        &mut para_bullets,
                        &mut self.loaded.report,
                    )?;
                }
                "Tabs" => {
                    parse_tabs_section(sec_el, &mut shape.text.tabs, &mut self.loaded.report)?;
                }
                "Field" => {
                    parse_field_section(sec_el, &mut shape.text.fields, &mut self.loaded.report)?;
                }
                "Connection" => {
                    parse_connection_section(sec_el, &mut shape.connection_points, &mut self.loaded.report)?;
                }
                "Control" => {
                    parse_control_section(sec_el, &mut shape.controls, &mut self.loaded.report)?;
                }
                "Property" => {
                    parse_property_section(
                        sec_el,
                        &mut shape.properties,
                        &mut shape.cells,
                        &mut del_all_props,
                        &mut del_prop_names,
                        &mut self.loaded.report,
                    )?;
                }
                "Hyperlink" => {
                    parse_hyperlink_section(sec_el, &mut shape.hyperlinks, &mut self.loaded.report)?;
                }
                "User" => {
                    parse_user_section(sec_el, &mut shape, &mut self.loaded.report)?;
                }
                _ => {
                    if shape.opaque_sections.len() >= 128 {
                        self.loaded
                            .report
                            .note(Kind::Dropped, "unmodeled ShapeSheet sections beyond 128 limit");
                    } else if let Some(sec) = self.parse_opaque_section(sec_el, &mut shape_opaque_bytes)? {
                        shape.opaque_sections.push(sec);
                    }
                }
            }
        }

        // Inherit non-deleted Shape Data properties from the referenced Master shape without
        // resurrecting rows or sections explicitly marked `Del="1"`.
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
                        del_all_props,
                        &del_prop_names,
                        &mut self.loaded.report,
                    );
                }
            }
        }

        // Convert 1D connector `<Section N="Control">` waypoint handles into manual waypoints
        // without clobbering explicit `User.AtriumManualWaypoints` or untouched `F`/`U` cells.
        apply_control_waypoints(&mut shape, &mut self.loaded.report);

        // Synthesize implicit straight 1D line geometry when a standalone 1D connector omits `<Section N="Geometry">`.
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

        // `<ForeignData>` media attachment.
        if let Some(fd_el) = el.child("ForeignData") {
            if let Some(rel_el) = fd_el.child("Rel") {
                if let Some(rid) = rel_el.rel_id() {
                    if let Some(rel) = part_rels.iter().find(|r| r.id == rid && !r.external) {
                        if let Some(mid) = self.load_media(&rel.target)? {
                            shape.kind = ShapeKind::Foreign { media: Some(mid) };
                        }
                    }
                }
            }
        }

        // `<Text>` mixed content (`<cp>`, `<pp>`, `<tp>`, `<fld>`).
        if let Some(text_el) = el.child("Text") {
            parse_text_element(
                text_el,
                &mut shape.text,
                enclosing_master.is_some(),
                &mut self.loaded.report,
            )?;
        }
        if !para_bullets.is_empty() && !shape.text.runs.is_empty() {
            apply_para_bullets(&mut shape.text, &para_bullets, &mut self.loaded.report);
        }
        // When a shape carries text and `QuickStyleFontColor` without an explicit `<Section N="Character">`,
        // synthesize a default CharStyle with the resolved QuickStyle font color while keeping raw cells intact.
        if shape.text.char_styles.is_empty() && !shape.text.is_empty() {
            if let Some(slot) = quick_style_slot(&shape.cells, ColorRole::Font) {
                let rgb = self.doc.theme.colors.get(slot).copied().unwrap_or(0x000000);
                let mut cs = CharStyle { ix: 0, color: Color::Rgba((rgb << 8) | 0xFF), ..Default::default() };
                if !self.doc.theme.minor_font.is_empty() {
                    cs.font = self.doc.theme.minor_font.clone();
                }
                shape.text.char_styles.push(cs);
            }
        }

        // Nested child `<Shapes>` (Group).
        if let Some(children_el) = el.child("Shapes") {
            for child_el in children_el.children("Shape") {
                let cid = self.parse_shape_tree(
                    child_el,
                    part_rels,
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

    fn parse_geom_section(
        &mut self,
        el: &NsEl,
        default_ix: u32,
        enclosing_master: Option<MasterId>,
        master_shape_id: Option<ShapeId>,
    ) -> Result<GeomSection, VsdxError> {
        let ix = el
            .attr("IX")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(default_ix);
        let del = matches!(el.attr("Del"), Some("1") | Some("true"));
        let mut gs = GeomSection { ix, del, ..Default::default() };
        let mut explicit_flags: u8 = 0;

        for c_el in el.children("Cell") {
            let Some((name, c)) = parse_cell(c_el, &mut self.loaded.report)? else {
                continue;
            };
            if c.del {
                continue;
            }
            match name.as_str() {
                "NoFill" => {
                    gs.no_fill = c.val.as_bool();
                    explicit_flags |= 1 << 0;
                }
                "NoLine" => {
                    gs.no_line = c.val.as_bool();
                    explicit_flags |= 1 << 1;
                }
                "NoShow" => {
                    gs.no_show = c.val.as_bool();
                    explicit_flags |= 1 << 2;
                }
                "NoSnap" => {
                    gs.no_snap = c.val.as_bool();
                    explicit_flags |= 1 << 3;
                }
                "NoQuickDrag" => {
                    gs.no_quick_drag = c.val.as_bool();
                    explicit_flags |= 1 << 4;
                }
                _ => {}
            }
        }

        let mut in_spline = false;
        let mut indexed_rows: Vec<(u32, GeomRow)> = Vec::new();
        let mut del_row_ixs: HashSet<u32> = HashSet::new();
        let mut next_auto_ix: u32 = 1;
        for row_el in el.children("Row") {
            if indexed_rows.len().saturating_add(del_row_ixs.len()) >= MAX_GEOM_ROWS {
                return Err(VsdxError::Limit("exceeds MAX_GEOM_ROWS".into()));
            }
            let row_ix = row_el
                .attr("IX")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(next_auto_ix);
            next_auto_ix = row_ix.saturating_add(1).max(next_auto_ix.saturating_add(1));
            if matches!(row_el.attr("Del"), Some("1") | Some("true")) {
                del_row_ixs.insert(row_ix);
                continue;
            }
            let row_type = row_el.attr("T").unwrap_or("");
            let mut cells: HashMap<String, Cell> = HashMap::new();
            for c_el in row_el.children("Cell") {
                if let Some((n, c)) = parse_cell(c_el, &mut self.loaded.report)? {
                    cells.insert(n, c);
                }
            }
            let get_f = |k: &str| -> Result<f64, VsdxError> {
                match cells.get(k) {
                    Some(c) => c
                        .val
                        .as_f64()
                        .ok_or_else(|| VsdxError::Bad(format!("non-numeric/non-finite geometry cell {k}"))),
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
                    // Mandatory F-attribute parsing on cell A (§5.2, §5.3).
                    let f = cells
                        .get("A")
                        .and_then(|c| c.formula.as_deref())
                        .ok_or_else(|| VsdxError::Bad("PolylineTo missing POLYLINE(...) formula on cell A".into()))?;
                    let (x_rel, y_rel, pts) = parse_polyline_formula(f)
                        .ok_or_else(|| VsdxError::Bad("malformed POLYLINE(...) formula".into()))?;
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
                        return Err(VsdxError::Bad("NURBSTo weight must be positive".into()));
                    }
                    // Mandatory F-attribute parsing on cell E (§5.2, §5.3).
                    let f = cells
                        .get("E")
                        .and_then(|c| c.formula.as_deref())
                        .ok_or_else(|| VsdxError::Bad("NURBSTo missing NURBS(...) formula on cell E".into()))?;
                    let (knot_last, degree, x_rel, y_rel, pts) = parse_nurbs_formula(f)
                        .ok_or_else(|| VsdxError::Bad("malformed NURBS(...) formula or degree out of 1..=25".into()))?;
                    let a = if a_cell == 0.0 && knot_last != 0.0 { knot_last } else { a_cell };
                    // Verify non-decreasing knot vector across implicit start, interior, implicit end.
                    let mut prev_k = c;
                    for p in &pts {
                        if p.knot < prev_k {
                            return Err(VsdxError::Bad("NURBSTo knot vector is not non-decreasing".into()));
                        }
                        prev_k = p.knot;
                    }
                    if a < prev_k {
                        return Err(VsdxError::Bad("NURBSTo final knot precedes interior knot".into()));
                    }
                    GeomRow::NurbsTo { x, y, a, b, c, d, degree, x_rel, y_rel, pts }
                }
                "SplineStart" => {
                    let deg_f = get_f("D")?;
                    if !(1.0..=25.0).contains(&deg_f) {
                        return Err(VsdxError::Bad("SplineStart degree out of 1..=25".into()));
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
                        self.loaded
                            .report
                            .note(Kind::Approximate, "orphan SplineKnot row without SplineStart ignored");
                        continue;
                    }
                    GeomRow::SplineKnot { x: get_f("X")?, y: get_f("Y")?, a: get_f("A")? }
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
                    self.loaded
                        .report
                        .note_at(Kind::Approximate, "unrecognized Geometry row type", || other.to_string());
                    continue;
                }
            };
            indexed_rows.push((row_ix, row));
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

    fn parse_character_section(
        &mut self,
        el: &NsEl,
        shape_cells: &BTreeMap<String, Cell>,
        out: &mut Vec<CharStyle>,
    ) -> Result<(), VsdxError> {
        let quick_font = quick_style_slot(shape_cells, ColorRole::Font);
        for row_el in el.children("Row") {
            if matches!(row_el.attr("Del"), Some("1") | Some("true")) {
                continue;
            }
            if out.len() >= MAX_PROPS_PER_SHAPE {
                self.loaded
                    .report
                    .note(Kind::Dropped, "Character style rows beyond limit");
                break;
            }
            let ix = row_el
                .attr("IX")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(out.len() as u32);
            let mut cs = CharStyle { ix, ..Default::default() };
            if !self.doc.theme.minor_font.is_empty() {
                cs.font = self.doc.theme.minor_font.clone();
            }
            if let Some(slot) = quick_font {
                let rgb = self.doc.theme.colors.get(slot).copied().unwrap_or(0x000000);
                cs.color = Color::Rgba((rgb << 8) | 0xFF);
            }
            for c_el in row_el.children("Cell") {
                let Some((n, c)) = parse_cell(c_el, &mut self.loaded.report)? else {
                    continue;
                };
                if c.del {
                    continue;
                }
                match n.as_str() {
                    "Font" => {
                        if let Some(theme_font) = resolve_theme_font(&c, &self.doc.theme) {
                            cs.font = theme_font;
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
                        if let Some(col) = resolve_role_color_with_quickstyle(
                            Some(&c),
                            ColorRole::Font,
                            &self.doc.theme,
                            quick_font,
                            None,
                        ) {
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
        }
        Ok(())
    }

    fn parse_opaque_section(
        &mut self,
        el: &NsEl,
        shape_bytes: &mut usize,
    ) -> Result<Option<OpaqueSection>, VsdxError> {
        let name = truncate_str(el.attr("N").unwrap_or(""), MAX_NAME_BYTES);
        let ix = el.attr("IX").and_then(|s| s.parse::<u32>().ok());
        let mut sec_cost = 32usize.saturating_add(name.len());
        if shape_bytes.saturating_add(sec_cost) > MAX_OPAQUE_BYTES_PER_SHAPE
            || self.opaque_xml_total_bytes.saturating_add(sec_cost) > MAX_OPAQUE_XML_TOTAL
        {
            self.loaded
                .report
                .note(Kind::Dropped, "unmodeled ShapeSheet section exceeding opaque XML budget");
            return Ok(None);
        }
        let mut rows = Vec::new();
        for row_el in el.children("Row") {
            if rows.len() >= MAX_OPAQUE_CELLS_PER_SHAPE {
                self.loaded
                    .report
                    .note(Kind::Dropped, "unmodeled section rows beyond opaque limit");
                break;
            }
            let r_ix = row_el.attr("IX").and_then(|s| s.parse::<u32>().ok());
            let r_name = row_el.attr("N").map(|s| truncate_str(s, MAX_NAME_BYTES));
            let r_type = row_el.attr("T").map(|s| truncate_str(s, MAX_NAME_BYTES));
            let del = matches!(row_el.attr("Del"), Some("1") | Some("true"));
            let mut row_cost = 24usize
                .saturating_add(r_name.as_ref().map_or(0, String::len))
                .saturating_add(r_type.as_ref().map_or(0, String::len));
            // Enforce per-shape and document opaque budgets on every row (even cell-less rows).
            if shape_bytes.saturating_add(sec_cost).saturating_add(row_cost) > MAX_OPAQUE_BYTES_PER_SHAPE
                || self.opaque_xml_total_bytes.saturating_add(sec_cost).saturating_add(row_cost)
                    > MAX_OPAQUE_XML_TOTAL
            {
                self.loaded
                    .report
                    .note(Kind::Dropped, "unmodeled ShapeSheet XML exceeding opaque budget");
                return Ok(None);
            }
            let mut cells = BTreeMap::new();
            for c_el in row_el.children("Cell") {
                if cells.len() >= MAX_OPAQUE_CELLS_PER_SHAPE {
                    self.loaded
                        .report
                        .note(Kind::Dropped, "unmodeled row cells beyond opaque limit");
                    break;
                }
                let Some((cn, c)) = parse_cell(c_el, &mut self.loaded.report)? else {
                    continue;
                };
                let c_cost = estimate_cell_wire_bytes(&cn, &c);
                if shape_bytes
                    .saturating_add(sec_cost)
                    .saturating_add(row_cost)
                    .saturating_add(c_cost)
                    > MAX_OPAQUE_BYTES_PER_SHAPE
                    || self
                        .opaque_xml_total_bytes
                        .saturating_add(sec_cost)
                        .saturating_add(row_cost)
                        .saturating_add(c_cost)
                        > MAX_OPAQUE_XML_TOTAL
                {
                    self.loaded
                        .report
                        .note(Kind::Dropped, "unmodeled ShapeSheet XML exceeding opaque budget");
                    return Ok(None);
                }
                row_cost = row_cost.saturating_add(c_cost);
                cells.insert(cn, c);
            }
            sec_cost = sec_cost.saturating_add(row_cost);
            rows.push(OpaqueRow { ix: r_ix, name: r_name, row_type: r_type, del, cells });
        }
        *shape_bytes = shape_bytes.saturating_add(sec_cost);
        self.opaque_xml_total_bytes = self.opaque_xml_total_bytes.saturating_add(sec_cost);
        Ok(Some(OpaqueSection { name, ix, rows }))
    }

    fn load_media(&mut self, path: &str) -> Result<Option<MediaId>, VsdxError> {
        let lower = path.to_ascii_lowercase();
        if let Some(&id) = self.media_by_path.get(&lower) {
            return Ok(Some(id));
        }
        let Some(entry) = self.z.find(path) else {
            self.loaded
                .report
                .note_at(Kind::Dropped, "missing referenced media part", || path.to_string());
            return Ok(None);
        };
        if entry.size > MAX_MEDIA_BYTES as u64 {
            self.loaded.report.note_at(
                Kind::Dropped,
                "embedded media exceeds 16 MiB limit",
                || path.to_string(),
            );
            return Ok(None);
        }
        if self.doc.media.len() >= MAX_MEDIA_ITEMS {
            self.loaded
                .report
                .note(Kind::Dropped, "embedded media exceeds MAX_MEDIA_ITEMS");
            return Ok(None);
        }
        let raw = self.z.read(entry)?;
        self.mark_consumed(path);

        let Some((bytes, w, h)) = raster::normalize(raw) else {
            self.loaded.report.note_at(
                Kind::Dropped,
                "unsupported or oversized embedded image",
                || path.to_string(),
            );
            return Ok(None);
        };
        if bytes.len() > MAX_MEDIA_BYTES
            || self.media_total_bytes.saturating_add(bytes.len()) > MAX_MEDIA_TOTAL
        {
            self.loaded.report.note_at(
                Kind::Dropped,
                "embedded media exceeds total media budget",
                || path.to_string(),
            );
            return Ok(None);
        }
        let mime = truncate_str(sniff_mime(&bytes, self.ct.media_type(path)), MAX_NAME_BYTES);
        self.media_total_bytes += bytes.len();
        let id = (self.doc.media.len() as u32) + 1;
        self.doc.media.push(MediaItem {
            id,
            mime,
            bytes,
            natural_w: w,
            natural_h: h,
        });
        self.media_by_path.insert(lower, id);
        Ok(Some(id))
    }

    fn collect_inert_parts(&mut self) -> Result<(), VsdxError> {
        let mut opaque_total = 0usize;
        for entry in &self.z.entries {
            if entry.name.ends_with('/') {
                continue;
            }
            let lower = entry.name.to_ascii_lowercase();
            if self.consumed_parts.contains(&lower) || self.consumed_rels.contains(&lower) {
                continue;
            }
            if !opc::path_ok(&entry.name) {
                self.loaded.report.note_at(
                    Kind::Dropped,
                    "OPC part with invalid/traversal path dropped",
                    || entry.name.clone(),
                );
                continue;
            }

            let ct = truncate_str(
                self.ct
                    .media_type(&entry.name)
                    .unwrap_or("application/octet-stream"),
                MAX_NAME_BYTES,
            );

            // Classify inert active content for structured reporting (§3, §4.3).
            if is_vba_part(&entry.name, &ct) {
                self.loaded.report.note_at(
                    Kind::Inert,
                    "VBA macros (kept inert for .vsdm round-trip; never executed)",
                    || entry.name.clone(),
                );
            } else if lower.starts_with("visio/embeddings/") {
                self.loaded.report.note_at(
                    Kind::Inert,
                    "embedded OLE objects (kept inert; never activated)",
                    || entry.name.clone(),
                );
            } else if lower.starts_with("visio/data/") {
                self.loaded.report.note_at(
                    Kind::Inert,
                    "external data connections (kept inert; cached values remain editable)",
                    || entry.name.clone(),
                );
            }

            if entry.size > MAX_OPAQUE_PART_BYTES as u64 {
                self.loaded.report.note_at(
                    Kind::Dropped,
                    "inert OPC part exceeds 64 MiB per-part limit",
                    || entry.name.clone(),
                );
                continue;
            }
            let size_usize = entry.size as usize;
            if opaque_total.saturating_add(size_usize) > MAX_OPAQUE_TOTAL_BYTES {
                self.loaded.report.note_at(
                    Kind::Dropped,
                    "inert OPC parts exceed 256 MiB total budget",
                    || entry.name.clone(),
                );
                continue;
            }
            let data = self.z.read(entry)?;
            opaque_total = opaque_total.saturating_add(data.len());
            self.doc.opaque_parts.push(OpaquePart {
                path: entry.name.clone(),
                content_type: ct,
                data,
            });
        }
        Ok(())
    }
}

// ── Cell, Style, Section & Text helpers ──────────────────────────────────────

fn parse_cell(el: &NsEl, rep: &mut Report) -> Result<Option<(String, Cell)>, VsdxError> {
    let Some(raw_name) = el.attr("N") else {
        return Ok(None);
    };
    let name = truncate_str(raw_name, MAX_NAME_BYTES);
    let unit = el
        .attr("U")
        .and_then(Unit::parse)
        .unwrap_or(Unit::Num);
    let formula = match el.attr("F") {
        Some(f) => {
            if f.len() > MAX_FORMULA_BYTES {
                return Err(VsdxError::Limit(format!(
                    "formula on cell {name} exceeds {MAX_FORMULA_BYTES} bytes"
                )));
            }
            Some(f.to_string())
        }
        None => None,
    };
    let err = el.attr("E").map(|s| truncate_str(s, MAX_NAME_BYTES));
    let del = matches!(el.attr("Del"), Some("1") | Some("true"));

    let val = match el.attr("V") {
        None | Some("") => CellVal::Empty,
        Some(v) => parse_cell_val(v, unit, &name, rep)?,
    };

    Ok(Some((name, Cell { val, unit, formula, del, err })))
}

fn parse_cell_val(raw: &str, unit: Unit, name: &str, rep: &mut Report) -> Result<CellVal, VsdxError> {
    let trimmed = raw.trim();
    // Always reject explicit non-finite IEEE tokens in numeric contexts.
    if unit != Unit::Str && is_non_finite_token(trimmed) {
        return Err(VsdxError::Bad(format!("non-finite value '{trimmed}' on cell {name}")));
    }
    if unit == Unit::Str {
        if raw.len() > MAX_FORMULA_BYTES {
            rep.note_at(Kind::Dropped, "cell string value truncated to 4096-byte wire limit", || {
                name.to_string()
            });
        }
        return Ok(CellVal::Str(truncate_str(raw, MAX_FORMULA_BYTES)));
    }
    if unit == Unit::Bool {
        if matches!(trimmed, "0" | "false" | "FALSE" | "False") {
            return Ok(CellVal::Bool(false));
        }
        if matches!(trimmed, "1" | "true" | "TRUE" | "True") {
            return Ok(CellVal::Bool(true));
        }
    }
    if let Ok(n) = trimmed.parse::<f64>() {
        if !n.is_finite() {
            return Err(VsdxError::Bad(format!("non-finite numeric value on cell {name}")));
        }
        return Ok(CellVal::Num(n));
    }
    if raw.len() > MAX_FORMULA_BYTES {
        rep.note_at(Kind::Dropped, "cell string value truncated to 4096-byte wire limit", || {
            name.to_string()
        });
    }
    Ok(CellVal::Str(truncate_str(raw, MAX_FORMULA_BYTES)))
}

pub(crate) fn is_non_finite_token(s: &str) -> bool {
    matches!(
        s.to_ascii_lowercase().as_str(),
        "nan" | "+nan" | "-nan" | "inf" | "+inf" | "-inf" | "infinity" | "+infinity" | "-infinity"
    )
}

pub(crate) fn cell_as_string(c: &Cell) -> String {
    match &c.val {
        CellVal::Empty => String::new(),
        CellVal::Str(s) => s.clone(),
        CellVal::Num(v) => format!("{v}"),
        CellVal::Bool(b) => if *b { "1" } else { "0" }.into(),
    }
}

pub(crate) fn estimate_cell_wire_bytes(name: &str, c: &Cell) -> usize {
    let vlen = match &c.val {
        CellVal::Empty => 1,
        CellVal::Num(_) => 9,
        CellVal::Bool(_) => 2,
        CellVal::Str(s) => 4 + s.len(),
    };
    let flen = c.formula.as_ref().map_or(1, |f| 4 + f.len());
    let elen = c.err.as_ref().map_or(1, |e| 4 + e.len());
    16usize
        .saturating_add(name.len())
        .saturating_add(vlen)
        .saturating_add(flen)
        .saturating_add(elen)
}

fn is_modeled_direct_cell(name: &str) -> bool {
    matches!(
        name,
        "PinX"
            | "PinY"
            | "LocPinX"
            | "LocPinY"
            | "Width"
            | "Height"
            | "Angle"
            | "FlipX"
            | "FlipY"
            | "BeginX"
            | "BeginY"
            | "EndX"
            | "EndY"
            | "ObjType"
            | "ShapeRouteStyle"
            | "ConLineRouteExt"
            | "LineJumpCode"
            | "ShapeSplit"
            | "ShapeSplittable"
            | "TxtPinX"
            | "TxtPinY"
            | "TxtLocPinX"
            | "TxtLocPinY"
            | "TxtWidth"
            | "TxtHeight"
            | "TxtAngle"
            | "FillForegnd"
            | "FillBkgnd"
            | "FillPattern"
            | "FillForegndTrans"
            | "FillBkgndTrans"
            | "FillGradientEnabled"
            | "FillGradientDir"
            | "FillGradientAngle"
            | "ShdwForegnd"
            | "ShdwForegndTrans"
            | "ShdwBkgnd"
            | "ShdwPattern"
            | "ShdwOffsetX"
            | "ShdwOffsetY"
            | "LineColor"
            | "LineWeight"
            | "LinePattern"
            | "LineCap"
            | "LineColorTrans"
            | "Rounding"
            | "BeginArrow"
            | "EndArrow"
            | "BeginArrowSize"
            | "EndArrowSize"
            | "TextBkgnd"
            | "TextBkgndTrans"
            | "VerticalAlign"
            | "LeftMargin"
            | "TopMargin"
            | "RightMargin"
            | "BottomMargin"
            | "LayerMember"
            | "Relationships"
            | "DataGraphic"
            | "ImgOffsetX"
            | "ImgOffsetY"
            | "ImgWidth"
            | "ImgHeight"
            | "LockMoveX"
            | "LockMoveY"
            | "LockWidth"
            | "LockHeight"
            | "LockRotate"
            | "LockDelete"
            | "LockTextEdit"
            | "GlueType"
            | "WalkPreference"
            | "BegTrigger"
            | "EndTrigger"
            | "QuickStyleLineColor"
            | "QuickStyleFillColor"
            | "QuickStyleFontColor"
            | "QuickStyleShadowColor"
            | "QuickStyleFillMatrix"
            | "QuickStyleLineMatrix"
            | "QuickStyleFontMatrix"
            | "QuickStyleEffectsMatrix"
            | "QuickStyleVariation"
    )
}

fn apply_direct_cell(
    name: &str,
    cell: &Cell,
    shape: &mut Shape,
    line1d: &mut Line1D,
    has_1d: &mut bool,
    txt_xf: &mut Option<TextTransform>,
) {
    if cell.del {
        return;
    }
    let default_txt = TextTransform {
        pin_x: shape.xform.width * 0.5,
        pin_y: shape.xform.height * 0.5,
        loc_pin_x: shape.xform.width * 0.5,
        loc_pin_y: shape.xform.height * 0.5,
        width: shape.xform.width,
        height: shape.xform.height,
        angle: 0.0,
    };

    match name {
        "PinX" => if let Some(v) = cell.val.as_f64() { shape.xform.pin_x = v; },
        "PinY" => if let Some(v) = cell.val.as_f64() { shape.xform.pin_y = v; },
        "LocPinX" => if let Some(v) = cell.val.as_f64() { shape.xform.loc_pin_x = v; },
        "LocPinY" => if let Some(v) = cell.val.as_f64() { shape.xform.loc_pin_y = v; },
        "Width" => if let Some(v) = cell.val.as_f64() { shape.xform.width = v; },
        "Height" => if let Some(v) = cell.val.as_f64() { shape.xform.height = v; },
        "Angle" => if let Some(v) = cell.val.as_f64() { shape.xform.angle = v; },
        "FlipX" => if !matches!(cell.val, CellVal::Empty) { shape.xform.flip_x = cell.val.as_bool(); },
        "FlipY" => if !matches!(cell.val, CellVal::Empty) { shape.xform.flip_y = cell.val.as_bool(); },
        "BeginX" => if let Some(v) = cell.val.as_f64() { line1d.begin_x = v; *has_1d = true; },
        "BeginY" => if let Some(v) = cell.val.as_f64() { line1d.begin_y = v; *has_1d = true; },
        "EndX" => if let Some(v) = cell.val.as_f64() { line1d.end_x = v; *has_1d = true; },
        "EndY" => if let Some(v) = cell.val.as_f64() { line1d.end_y = v; *has_1d = true; },
        "ObjType" => if let Some(v) = cell.val.as_f64() { line1d.obj_type = v.round().clamp(0.0, 255.0) as u8; },
        "ShapeRouteStyle" => if let Some(v) = cell.val.as_f64() { line1d.route_style = v.round().clamp(0.0, 255.0) as u8; },
        "ConLineRouteExt" => if let Some(v) = cell.val.as_f64() { line1d.route_ext = v.round().clamp(0.0, 255.0) as u8; },
        "LineJumpCode" => if let Some(v) = cell.val.as_f64() { line1d.line_jump_code = Some(v.round().clamp(0.0, 255.0) as u8); },
        "ShapeSplit" => if !matches!(cell.val, CellVal::Empty) { line1d.shape_split = cell.val.as_bool(); },
        "ShapeSplittable" => if !matches!(cell.val, CellVal::Empty) { line1d.shape_splittable = cell.val.as_bool(); },
        "TxtPinX" => if let Some(v) = cell.val.as_f64() { txt_xf.get_or_insert(default_txt).pin_x = v; },
        "TxtPinY" => if let Some(v) = cell.val.as_f64() { txt_xf.get_or_insert(default_txt).pin_y = v; },
        "TxtLocPinX" => if let Some(v) = cell.val.as_f64() { txt_xf.get_or_insert(default_txt).loc_pin_x = v; },
        "TxtLocPinY" => if let Some(v) = cell.val.as_f64() { txt_xf.get_or_insert(default_txt).loc_pin_y = v; },
        "TxtWidth" => if let Some(v) = cell.val.as_f64() { txt_xf.get_or_insert(default_txt).width = v; },
        "TxtHeight" => if let Some(v) = cell.val.as_f64() { txt_xf.get_or_insert(default_txt).height = v; },
        "TxtAngle" => if let Some(v) = cell.val.as_f64() { txt_xf.get_or_insert(default_txt).angle = v; },
        "LayerMember" => {
            let s = cell_as_string(cell);
            shape.layer_members.clear();
            for tok in s.split(';') {
                if let Ok(lid) = tok.trim().parse::<u32>() {
                    if shape.layer_members.len() < MAX_LAYERS && !shape.layer_members.contains(&lid) {
                        shape.layer_members.push(lid);
                    }
                }
            }
        }
        "Relationships" => {
            let s = truncate_str(&cell_as_string(cell), MAX_FORMULA_BYTES);
            if !s.is_empty() {
                shape.structure.relationships = Some(s);
            }
        }
        "DataGraphic" => {
            if let Some(v) = cell.val.as_f64() {
                let mid = v.round().max(0.0) as u32;
                if mid > 0 {
                    let dg = shape.data_graphic.get_or_insert_with(DataGraphic::default);
                    dg.master_id = Some(mid);
                }
            }
        }
        _ => {}
    }
}

fn is_container_kind(kind: &StructureKind) -> bool {
    matches!(
        kind,
        StructureKind::Container { .. }
            | StructureKind::List { .. }
            | StructureKind::Swimlane { .. }
    )
}

/// Returns `true` if `candidate` already has `node` as an ancestor in `structure.members`
/// (prevents cyclic container hierarchies on hostile or bidirectional `Relationships`).
fn container_would_cycle(page: &Page, container_id: ShapeId, member_id: ShapeId) -> bool {
    if container_id == member_id {
        return true;
    }
    let mut stack = vec![member_id];
    let mut seen = HashSet::new();
    seen.insert(member_id);
    while let Some(cur) = stack.pop() {
        if seen.len() > MAX_GROUP_DEPTH * 8 {
            return true;
        }
        if let Some(s) = page.shape(cur) {
            for &child in &s.structure.members {
                if child == container_id {
                    return true;
                }
                if seen.insert(child) {
                    stack.push(child);
                }
            }
        }
    }
    false
}

/// Resolves Visio `[MS-VSDX]` `Relationships` (`SUM(DEPENDSON(role, Sheet.N!SheetRef()))`)
/// across `page`:
/// - `DEPENDSON(1|4, Sheet.<container>)` on a member adds the member to `<container>.structure.members`
///   (matching `officina_diagram::containers::sync_structure_from_cells` and `drawio/write.rs`),
/// - `DEPENDSON(2, Sheet.<target>)` on a callout sets `Callout { target: Some(<target>) }`,
/// - Legacy container-side `Relationships` pointing to a non-container leaf falls back cleanly.
fn resolve_structure_relationships(page: &mut Page) {
    let mut edges: Vec<(ShapeId, i32, ShapeId)> = Vec::new();
    for s in &page.shapes {
        let rel = s
            .structure
            .relationships
            .as_deref()
            .or_else(|| s.cells.get("Relationships").and_then(|c| c.formula.as_deref()))
            .or_else(|| s.cells.get("Relationships").and_then(|c| c.val.as_str()));
        let Some(rel_str) = rel else {
            continue;
        };
        for (code, target_id) in parse_depends_on_refs(rel_str) {
            if target_id != s.id {
                edges.push((s.id, code, target_id));
            }
        }
    }

    for (src_id, code, target_id) in edges {
        let src_kind = page.shape(src_id).map(|s| s.structure.kind.clone());
        let tgt_kind = page.shape(target_id).map(|s| s.structure.kind.clone());
        let (Some(src_k), Some(tgt_k)) = (src_kind, tgt_kind) else {
            continue;
        };

        if code == DEPENDSON_CALLOUT_TARGET || matches!(src_k, StructureKind::Callout { .. }) {
            if let Some(src) = page.shape_mut(src_id) {
                if matches!(src.structure.kind, StructureKind::Callout { .. } | StructureKind::None) {
                    src.structure.kind = StructureKind::Callout { target: Some(target_id) };
                }
            }
        } else if code == DEPENDSON_CONTAINED_BY || code == DEPENDSON_LIST_MEMBER {
            if is_container_kind(&tgt_k) {
                // Canonical Visio `[MS-VSDX]`: member -> container.
                if !container_would_cycle(page, target_id, src_id) {
                    if let Some(container) = page.shape_mut(target_id) {
                        if !container.structure.members.contains(&src_id)
                            && container.structure.members.len() < MAX_SHAPES_PER_PAGE
                        {
                            container.structure.members.push(src_id);
                        }
                    }
                }
            } else if is_container_kind(&src_k) && !container_would_cycle(page, src_id, target_id) {
                // Legacy fallback: container-side `Relationships` pointing at a non-container leaf.
                if let Some(container) = page.shape_mut(src_id) {
                    if !container.structure.members.contains(&target_id)
                        && container.structure.members.len() < MAX_SHAPES_PER_PAGE
                    {
                        container.structure.members.push(target_id);
                    }
                }
            }
        }
    }
}

pub(crate) fn apply_style_cells(cells: &BTreeMap<String, Cell>, theme: &Theme, style: &mut ShapeStyle) {
    let quick_fill = quick_style_slot(cells, ColorRole::Fill);
    let quick_line = quick_style_slot(cells, ColorRole::Line);
    let quick_shadow = quick_style_slot(cells, ColorRole::Shadow);
    let quick_fill_matrix = quick_style_matrix(cells, ColorRole::Fill);
    let quick_line_matrix = quick_style_matrix(cells, ColorRole::Line);

    // Fill
    let fill_pat = cells.get("FillPattern").and_then(|c| c.val.as_f64()).map(|v| v.round() as i32);
    let fill_fg = resolve_role_color_with_quickstyle(
        cells.get("FillForegnd"),
        ColorRole::Fill,
        theme,
        quick_fill,
        quick_fill_matrix,
    );
    let fill_bg = cells
        .get("FillBkgnd")
        .and_then(|c| parse_color_cell_with_theme(c, ColorRole::Background, theme, None));
    let fill_trans = cells.get("FillForegndTrans").and_then(|c| c.val.as_f64());

    if fill_pat.is_some() || fill_fg.is_some() {
        let mut fg = fill_fg.unwrap_or(Color::rgb(0xFF, 0xFF, 0xFF));
        if let (Color::Rgba(c), Some(t)) = (fg, fill_trans) {
            let a = ((1.0 - t.clamp(0.0, 1.0)) * 255.0).round() as u8;
            fg = Color::Rgba((c & 0xFFFF_FF00) | a as u32);
        }
        style.fill = Some(match fill_pat.unwrap_or(1) {
            0 => Fill::None,
            1 => Fill::Solid(fg),
            2 => Fill::Hatch { pattern: HatchPattern::Horizontal, fg, bg: fill_bg, spacing_in: 0.125 },
            3 => Fill::Hatch { pattern: HatchPattern::Vertical, fg, bg: fill_bg, spacing_in: 0.125 },
            4 => Fill::Hatch { pattern: HatchPattern::Diag45, fg, bg: fill_bg, spacing_in: 0.125 },
            5 => Fill::Hatch { pattern: HatchPattern::Diag135, fg, bg: fill_bg, spacing_in: 0.125 },
            6 => Fill::Hatch { pattern: HatchPattern::Cross, fg, bg: fill_bg, spacing_in: 0.125 },
            7 => Fill::Hatch { pattern: HatchPattern::CrossDiag, fg, bg: fill_bg, spacing_in: 0.125 },
            _ => Fill::Solid(fg),
        });
    }

    // Stroke
    let has_stroke = [
        "LineColor",
        "LineWeight",
        "LinePattern",
        "LineCap",
        "Rounding",
        "BeginArrow",
        "EndArrow",
        "BeginArrowSize",
        "EndArrowSize",
        "QuickStyleLineColor",
    ]
    .iter()
    .any(|k| cells.contains_key(*k))
        || quick_line_matrix.is_some_and(|m| m > 0);

    if has_stroke {
        let mut st = style.stroke.clone().unwrap_or_default();
        if let Some(mut c) = resolve_role_color_with_quickstyle(
            cells.get("LineColor"),
            ColorRole::Line,
            theme,
            quick_line,
            quick_line_matrix,
        ) {
            if let (Color::Rgba(rgba), Some(t)) = (c, cells.get("LineColorTrans").and_then(|c| c.val.as_f64())) {
                let a = ((1.0 - t.clamp(0.0, 1.0)) * 255.0).round() as u8;
                c = Color::Rgba((rgba & 0xFFFF_FF00) | a as u32);
            }
            st.color = Some(c);
        }
        if let Some(pat) = cells.get("LinePattern").and_then(|c| c.val.as_f64()).map(|v| v.round() as i32) {
            match pat {
                0 => st.color = None,
                1 => st.dash = DashPattern::Solid,
                2 | 10 => st.dash = DashPattern::Dash,
                3 | 23 => st.dash = DashPattern::Dot,
                4 | 11 => st.dash = DashPattern::DashDot,
                5 | 12 => st.dash = DashPattern::DashDotDot,
                9 | 16 => st.dash = DashPattern::LongDash,
                _ => st.dash = DashPattern::Dash,
            }
        }
        if let Some(w_in) = cells.get("LineWeight").and_then(|c| c.val.as_f64()) {
            st.width_pt = w_in.clamp(0.0, 10_000.0) * PT_PER_IN;
        }
        if let Some(cap) = cells.get("LineCap").and_then(|c| c.val.as_f64()).map(|v| v.round() as i32) {
            st.cap = match cap {
                0 => LineCap::Round,
                1 => LineCap::Square,
                _ => LineCap::Butt,
            };
        }
        if let Some(r) = cells.get("Rounding").and_then(|c| c.val.as_f64()) {
            st.rounding_in = r.max(0.0);
        }
        if let Some(a) = cells.get("BeginArrow").and_then(|c| c.val.as_f64()) {
            st.begin_arrow = a.round().clamp(0.0, 45.0) as u8;
        }
        if let Some(a) = cells.get("EndArrow").and_then(|c| c.val.as_f64()) {
            st.end_arrow = a.round().clamp(0.0, 45.0) as u8;
        }
        if let Some(a) = cells.get("BeginArrowSize").and_then(|c| c.val.as_f64()) {
            st.begin_arrow_size = a.round().clamp(0.0, 6.0) as u8;
        }
        if let Some(a) = cells.get("EndArrowSize").and_then(|c| c.val.as_f64()) {
            st.end_arrow_size = a.round().clamp(0.0, 6.0) as u8;
        }
        style.stroke = Some(st);
    }

    // Shadow
    if let Some(pat) = cells.get("ShdwPattern").and_then(|c| c.val.as_f64()).map(|v| v.round() as i32) {
        if pat > 0 {
            let mut color = resolve_role_color_with_quickstyle(
                cells.get("ShdwForegnd"),
                ColorRole::Shadow,
                theme,
                quick_shadow,
                None,
            )
            .unwrap_or(Color::rgba_zero_alpha_fallback());
            if let (Color::Rgba(c), Some(t)) = (color, cells.get("ShdwForegndTrans").and_then(|c| c.val.as_f64())) {
                let a = ((1.0 - t.clamp(0.0, 1.0)) * 255.0).round() as u8;
                color = Color::Rgba((c & 0xFFFF_FF00) | a as u32);
            }
            let offset_x_in = cells.get("ShdwOffsetX").and_then(|c| c.val.as_f64()).unwrap_or(0.05);
            let offset_y_in = cells.get("ShdwOffsetY").and_then(|c| c.val.as_f64()).unwrap_or(-0.05);
            style.shadow = Some(Shadow { color, offset_x_in, offset_y_in, blur_pt: 2.0, opacity: 0.35 });
        }
    }

    // Text block formatting ([MS-VSDX]: TextBkgnd = 0 is transparent, 1.. = palette index + 1)
    if let Some(tb_cell) = cells.get("TextBkgnd") {
        style.text_bkgnd = parse_text_bkgnd(tb_cell, theme);
    }
    if ["LeftMargin", "TopMargin", "RightMargin", "BottomMargin"]
        .iter()
        .any(|k| cells.contains_key(*k))
    {
        let mut m = style.text_margin_in.unwrap_or([0.0556; 4]);
        if let Some(v) = cells.get("LeftMargin").and_then(|c| c.val.as_f64()) { m[0] = v; }
        if let Some(v) = cells.get("TopMargin").and_then(|c| c.val.as_f64()) { m[1] = v; }
        if let Some(v) = cells.get("RightMargin").and_then(|c| c.val.as_f64()) { m[2] = v; }
        if let Some(v) = cells.get("BottomMargin").and_then(|c| c.val.as_f64()) { m[3] = v; }
        style.text_margin_in = Some(m);
    }
    if let Some(va) = cells.get("VerticalAlign").and_then(|c| c.val.as_f64()) {
        style.v_align = VAlign::from_u8(va.round().clamp(0.0, 2.0) as u8);
    }
}

trait ColorFallback {
    fn rgba_zero_alpha_fallback() -> Self;
}
impl ColorFallback for Color {
    fn rgba_zero_alpha_fallback() -> Self {
        Color::Rgba(rgba(0, 0, 0, 0x60))
    }
}

fn apply_fill_gradient_section(
    sec_el: &NsEl,
    cells: &BTreeMap<String, Cell>,
    theme: &Theme,
    style: &mut ShapeStyle,
    rep: &mut Report,
) -> Result<(), VsdxError> {
    let quick_fill = quick_style_slot(cells, ColorRole::Fill);
    let enabled = cells
        .get("FillGradientEnabled")
        .is_none_or(|c| c.val.as_bool());
    if !enabled {
        return Ok(());
    }
    let mut stops = Vec::new();
    for row_el in sec_el.children("Row") {
        if stops.len() >= 64 {
            rep.note(Kind::Dropped, "FillGradient stops beyond 64 limit");
            break;
        }
        let mut col = Color::rgb(0xFF, 0xFF, 0xFF);
        let mut pos = 0.0f32;
        let mut trans = 0.0f64;
        for c_el in row_el.children("Cell") {
            let Some((n, c)) = parse_cell(c_el, rep)? else {
                continue;
            };
            match n.as_str() {
                "GradientStopColor" => {
                    if let Some(parsed) =
                        parse_color_cell_with_theme(&c, ColorRole::Fill, theme, quick_fill)
                    {
                        col = parsed;
                    }
                }
                "GradientStopPosition" => {
                    if let Some(v) = c.val.as_f64() {
                        pos = v.clamp(0.0, 1.0) as f32;
                    }
                }
                "GradientStopColorTrans" => {
                    if let Some(v) = c.val.as_f64() {
                        trans = v.clamp(0.0, 1.0);
                    }
                }
                _ => {}
            }
        }
        if let Color::Rgba(rgba_v) = col {
            if trans > 0.0 {
                let a = ((1.0 - trans) * 255.0).round() as u8;
                col = Color::Rgba((rgba_v & 0xFFFF_FF00) | a as u32);
            }
        }
        stops.push(GradientStop { pos, color: col });
    }
    if stops.len() >= 2 {
        let dir = cells
            .get("FillGradientDir")
            .and_then(|c| c.val.as_f64())
            .map(|v| v.round() as i32)
            .unwrap_or(0);
        if dir >= 4 {
            style.fill = Some(Fill::Radial { stops, cx: 0.5, cy: 0.5, radius: 0.5 });
        } else {
            let angle_rad = cells
                .get("FillGradientAngle")
                .and_then(|c| c.val.as_f64())
                .unwrap_or(0.0);
            let deg = angle_rad.to_degrees();
            let angle_deg = if deg.is_finite() { deg.rem_euclid(360.0) } else { 0.0 };
            style.fill = Some(Fill::Linear { stops, angle_deg });
        }
    }
    Ok(())
}

fn parse_paragraph_section(
    el: &NsEl,
    out: &mut Vec<ParaStyle>,
    bullets: &mut HashMap<u32, String>,
    rep: &mut Report,
) -> Result<(), VsdxError> {
    for row_el in el.children("Row") {
        if matches!(row_el.attr("Del"), Some("1") | Some("true")) {
            continue;
        }
        if out.len() >= MAX_PROPS_PER_SHAPE {
            rep.note(Kind::Dropped, "Paragraph style rows beyond limit");
            break;
        }
        let ix = row_el
            .attr("IX")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(out.len() as u32);
        let mut ps = ParaStyle { ix, ..Default::default() };
        let mut bullet_code = 0u32;
        let mut bullet_str: Option<String> = None;
        for c_el in row_el.children("Cell") {
            let Some((n, c)) = parse_cell(c_el, rep)? else {
                continue;
            };
            if c.del {
                continue;
            }
            match n.as_str() {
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
    }
    Ok(())
}

fn parse_tabs_section(el: &NsEl, out: &mut Vec<TabStop>, rep: &mut Report) -> Result<(), VsdxError> {
    for row_el in el.children("Row") {
        if matches!(row_el.attr("Del"), Some("1") | Some("true")) {
            continue;
        }
        let mut pos_by_idx: BTreeMap<u32, f64> = BTreeMap::new();
        let mut align_by_idx: BTreeMap<u32, HAlign> = BTreeMap::new();
        for c_el in row_el.children("Cell") {
            let Some((n, c)) = parse_cell(c_el, rep)? else {
                continue;
            };
            if let Some(idx_s) = n.strip_prefix("Position") {
                if let (Ok(idx), Some(v)) = (idx_s.parse::<u32>(), c.val.as_f64()) {
                    pos_by_idx.insert(idx, v);
                }
            } else if let Some(idx_s) = n.strip_prefix("Alignment") {
                if let (Ok(idx), Some(v)) = (idx_s.parse::<u32>(), c.val.as_f64()) {
                    if let Some(a) = HAlign::from_u8(v.round().clamp(0.0, 3.0) as u8) {
                        align_by_idx.insert(idx, a);
                    }
                }
            }
        }
        for (idx, pos_in) in pos_by_idx {
            if out.len() >= 64 {
                rep.note(Kind::Dropped, "Tab stops beyond 64 limit");
                break;
            }
            let align = align_by_idx.get(&idx).copied().unwrap_or(HAlign::Left);
            out.push(TabStop { pos_in, align });
        }
    }
    Ok(())
}

fn parse_field_section(el: &NsEl, out: &mut Vec<TextField>, rep: &mut Report) -> Result<(), VsdxError> {
    for row_el in el.children("Row") {
        if out.len() >= MAX_FIELDS_PER_SHAPE {
            return Err(VsdxError::Limit("exceeds MAX_FIELDS_PER_SHAPE".into()));
        }
        if matches!(row_el.attr("Del"), Some("1") | Some("true")) {
            continue;
        }
        let ix = row_el
            .attr("IX")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(out.len() as u32);
        let mut formula = String::new();
        let mut format = String::new();
        let mut cached = String::new();
        for c_el in row_el.children("Cell") {
            let Some((n, c)) = parse_cell(c_el, rep)? else {
                continue;
            };
            match n.as_str() {
                "Value" => {
                    cached = truncate_str(&cell_as_string(&c), MAX_FORMULA_BYTES);
                    if let Some(f) = c.formula {
                        formula = f;
                    }
                }
                "Format" => format = truncate_str(&cell_as_string(&c), MAX_NAME_BYTES),
                _ => {}
            }
        }
        out.push(TextField { ix, formula, format, cached });
    }
    guard_cyclic_field_formulas(out, rep);
    Ok(())
}

/// Extracts all intra-shape field index references (`Fields.Value[N]`, `Field.Value[N]`,
/// `Fields[N]`, `Field[N]`, `Field.N`) from a Visio `<Section N="Field">` formula.
fn extract_field_refs(formula: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let bytes = formula.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i + 5 < len && out.len() < MAX_FIELDS_PER_SHAPE {
        if bytes[i..i + 5].eq_ignore_ascii_case(b"Field") {
            let mut j = i + 5;
            if j < len && bytes[j].eq_ignore_ascii_case(&b's') {
                j += 1;
            }
            // Optional `.Value` / `.Format` member before `[N]` or `.N`
            if j < len && bytes[j] == b'.' {
                j += 1;
                while j < len && bytes[j].is_ascii_alphabetic() {
                    j += 1;
                }
            }
            if j < len && (bytes[j] == b'[' || bytes[j] == b'.') {
                let open = bytes[j];
                j += 1;
                let d_start = j;
                while j < len && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                let ok_close = if open == b'[' {
                    j < len && bytes[j] == b']'
                } else {
                    true
                };
                if j > d_start && ok_close {
                    if let Ok(ix) = formula[d_start..j].parse::<u32>() {
                        if !out.contains(&ix) {
                            out.push(ix);
                        }
                    }
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Detects and breaks direct or indirect cycles among `<Section N="Field">` formulas
/// on a single shape, clearing the cyclic `formula` while preserving `cached` text.
fn guard_cyclic_field_formulas(fields: &mut [TextField], rep: &mut Report) {
    if fields.is_empty() {
        return;
    }
    let deps_by_ix: HashMap<u32, Vec<u32>> = fields
        .iter()
        .map(|f| (f.ix, extract_field_refs(&f.formula)))
        .collect();
    let mut cyclic_ixs: HashSet<u32> = HashSet::new();

    for f in fields.iter() {
        if f.formula.is_empty() {
            continue;
        }
        // Bounded DFS from `f.ix` to detect whether `f.ix` reaches itself or exceeds depth.
        let mut stack: Vec<(u32, usize)> = Vec::new();
        let mut seen: HashSet<u32> = HashSet::new();
        if let Some(first_deps) = deps_by_ix.get(&f.ix) {
            for &d in first_deps {
                stack.push((d, 1));
            }
        }
        while let Some((cur, depth)) = stack.pop() {
            if cur == f.ix || depth > MAX_FORMULA_DEPTH {
                cyclic_ixs.insert(f.ix);
                break;
            }
            if !seen.insert(cur) {
                continue;
            }
            if let Some(nexts) = deps_by_ix.get(&cur) {
                for &n in nexts {
                    stack.push((n, depth + 1));
                }
            }
        }
    }

    if !cyclic_ixs.is_empty() {
        for f in fields.iter_mut() {
            if cyclic_ixs.contains(&f.ix) {
                f.formula.clear();
            }
        }
        rep.note(Kind::Approximate, "cyclic Field formula broken");
    }
}

fn parse_connection_section(el: &NsEl, out: &mut Vec<ConnectionPoint>, rep: &mut Report) -> Result<(), VsdxError> {
    for row_el in el.children("Row") {
        if out.len() >= MAX_PROPS_PER_SHAPE {
            return Err(VsdxError::Limit("Connection points exceed limit".into()));
        }
        // In [MS-VSDX], Connection Row has IX OR N (mutually exclusive).
        let name = row_el.attr("N").map(|s| truncate_str(s, MAX_NAME_BYTES));
        let ix = if name.is_some() {
            None
        } else {
            row_el
                .attr("IX")
                .and_then(|s| s.parse::<u32>().ok())
                .or(Some(out.len() as u32))
        };
        let del = matches!(row_el.attr("Del"), Some("1") | Some("true"));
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
        for c_el in row_el.children("Cell") {
            let Some((n, c)) = parse_cell(c_el, rep)? else {
                continue;
            };
            match n.as_str() {
                "X" => if let Some(v) = c.val.as_f64() { cp.x = v; },
                "Y" => if let Some(v) = c.val.as_f64() { cp.y = v; },
                "DirX" => if let Some(v) = c.val.as_f64() { cp.dir_x = v; },
                "DirY" => if let Some(v) = c.val.as_f64() { cp.dir_y = v; },
                "Type" => if let Some(v) = c.val.as_f64() { cp.kind = v.round().clamp(0.0, 2.0) as u8; },
                _ => {}
            }
        }
        out.push(cp);
    }
    Ok(())
}

fn parse_control_section(el: &NsEl, out: &mut Vec<ControlHandle>, rep: &mut Report) -> Result<(), VsdxError> {
    for row_el in el.children("Row") {
        if out.len() >= 256 {
            return Err(VsdxError::Limit("Controls exceed 256 limit".into()));
        }
        if matches!(row_el.attr("Del"), Some("1") | Some("true")) {
            continue;
        }
        let fallback_name = match row_el.attr("IX") {
            Some(ix) => format!("Row_{ix}"),
            None => format!("Row_{}", out.len() + 1),
        };
        let name = truncate_str(row_el.attr("N").unwrap_or(&fallback_name), MAX_NAME_BYTES);
        let mut ch = ControlHandle { name, x: 0.0, y: 0.0, x_dyn: 0.0, y_dyn: 0.0, prompt: String::new() };
        for c_el in row_el.children("Cell") {
            let Some((n, c)) = parse_cell(c_el, rep)? else {
                continue;
            };
            match n.as_str() {
                "X" => if let Some(v) = c.val.as_f64() { ch.x = v; },
                "Y" => if let Some(v) = c.val.as_f64() { ch.y = v; },
                "XDyn" => if let Some(v) = c.val.as_f64() { ch.x_dyn = v; },
                "YDyn" => if let Some(v) = c.val.as_f64() { ch.y_dyn = v; },
                "Prompt" | "Tip" => ch.prompt = truncate_str(&cell_as_string(&c), MAX_NAME_BYTES),
                _ => {}
            }
        }
        out.push(ch);
    }
    Ok(())
}

fn parse_property_section(
    el: &NsEl,
    out: &mut Vec<ShapeProperty>,
    cells: &mut BTreeMap<String, Cell>,
    del_all: &mut bool,
    del_names: &mut HashSet<String>,
    rep: &mut Report,
) -> Result<(), VsdxError> {
    if matches!(el.attr("Del"), Some("1") | Some("true")) {
        *del_all = true;
        return Ok(());
    }
    for row_el in el.children("Row") {
        if out.len().saturating_add(del_names.len()) >= MAX_PROPS_PER_SHAPE {
            return Err(VsdxError::Limit("exceeds MAX_PROPS_PER_SHAPE".into()));
        }
        let raw_name = row_el.attr("N");
        if matches!(row_el.attr("Del"), Some("1") | Some("true")) {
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
            continue;
        }
        let name = truncate_str(
            raw_name.unwrap_or(&format!("Row_{}", out.len() + 1)),
            MAX_NAME_BYTES,
        );
        let mut prop = ShapeProperty { name, ..Default::default() };
        for c_el in row_el.children("Cell") {
            let Some((n, c)) = parse_cell(c_el, rep)? else {
                continue;
            };
            if c.del {
                continue;
            }
            match n.as_str() {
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
                "Value" => prop.value = truncate_str(&cell_as_string(&c), MAX_FORMULA_BYTES),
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
    }
    Ok(())
}

fn is_safe_visio_hyperlink(uri: &str) -> bool {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return true;
    }
    let compact: String = trimmed
        .chars()
        .filter(|c| !c.is_ascii_control() && !c.is_ascii_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    !(compact.starts_with("javascript:")
        || compact.starts_with("vbscript:")
        || compact.starts_with("data:"))
}

fn parse_hyperlink_section(el: &NsEl, out: &mut Vec<Hyperlink>, rep: &mut Report) -> Result<(), VsdxError> {
    for row_el in el.children("Row") {
        if out.len() >= 256 {
            return Err(VsdxError::Limit("Hyperlinks exceed 256 limit".into()));
        }
        if matches!(row_el.attr("Del"), Some("1") | Some("true")) {
            continue;
        }
        let name = truncate_str(
            row_el.attr("N").unwrap_or(&format!("Row_{}", out.len() + 1)),
            MAX_NAME_BYTES,
        );
        let mut link = Hyperlink { name, ..Default::default() };
        for c_el in row_el.children("Cell") {
            let Some((n, c)) = parse_cell(c_el, rep)? else {
                continue;
            };
            match n.as_str() {
                "Description" => link.description = truncate_str(&cell_as_string(&c), MAX_NAME_BYTES),
                "Address" => {
                    let raw = cell_as_string(&c);
                    if raw.len() > MAX_FORMULA_BYTES {
                        rep.note(
                            Kind::Dropped,
                            "oversized Visio hyperlink address truncated to MAX_FORMULA_BYTES",
                        );
                    }
                    link.address = truncate_str(&raw, MAX_FORMULA_BYTES);
                }
                "SubAddress" => link.sub_address = truncate_str(&cell_as_string(&c), MAX_NAME_BYTES),
                "NewWindow" => link.new_window = c.val.as_bool(),
                _ => {}
            }
        }
        if !is_safe_visio_hyperlink(&link.address) {
            rep.note(Kind::Inert, "unsafe hyperlink scheme removed from Visio shape");
            continue;
        }
        out.push(link);
    }
    Ok(())
}

fn parse_user_section(el: &NsEl, shape: &mut Shape, rep: &mut Report) -> Result<(), VsdxError> {
    let mut user_rows: BTreeMap<String, Cell> = BTreeMap::new();
    for row_el in el.children("Row") {
        if user_rows.len() >= MAX_PROPS_PER_SHAPE {
            return Err(VsdxError::Limit("User rows exceed MAX_PROPS_PER_SHAPE".into()));
        }
        let Some(rname) = row_el.attr("N") else {
            continue;
        };
        let rname = truncate_str(rname, MAX_NAME_BYTES.saturating_sub(5));
        if matches!(row_el.attr("Del"), Some("1") | Some("true")) {
            user_rows.insert(rname, Cell { del: true, ..Cell::str("") });
            continue;
        }
        for c_el in row_el.children("Cell") {
            let Some((cn, c)) = parse_cell(c_el, rep)? else {
                continue;
            };
            if cn == "Value" {
                user_rows.insert(rname.clone(), c);
            }
        }
    }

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
                let dg = shape.data_graphic.get_or_insert_with(DataGraphic::default);
                dg.master_id = Some(mid);
            }
        }
    }

    if let Some(dg_cell) = user_rows.remove(USER_ATRIUM_DATA_GRAPHIC) {
        let raw = cell_as_string(&dg_cell);
        if !raw.trim().is_empty() {
            parse_atrium_data_graphic(&raw, &mut shape.data_graphic, rep);
        }
    }

    for (k, c) in user_rows {
        let key = truncate_str(&format!("User.{k}"), MAX_NAME_BYTES);
        if shape.cells.len() < MAX_OPAQUE_CELLS_PER_SHAPE {
            shape.cells.insert(key, c);
        } else {
            rep.note(Kind::Dropped, "User cells beyond per-shape limit");
        }
    }
    Ok(())
}

fn hex_nibble_dg(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_dg_token(raw: &str, max_bytes: usize) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len().min(MAX_FORMULA_BYTES));
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_nibble_dg(bytes[i + 1])?;
            let lo = hex_nibble_dg(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    let s = String::from_utf8(out).ok()?;
    Some(truncate_str(&s, max_bytes))
}

fn decode_dg_color(raw: &str) -> Option<Color> {
    let mut parts = raw.trim().split(':');
    let tag = parts.next()?;
    match tag {
        "r" => {
            let hex = parts.next()?;
            if parts.next().is_some() || hex.len() != 8 || !hex.is_ascii() {
                return None;
            }
            let v = u32::from_str_radix(hex, 16).ok()?;
            Some(Color::Rgba(v))
        }
        "t" => {
            let slot = parts.next()?.parse::<u8>().ok()?;
            let tint = parts.next()?.parse::<i32>().ok()?;
            let shade = parts.next()?.parse::<i32>().ok()?;
            let alpha = parts.next()?.parse::<u8>().ok()?;
            if parts.next().is_some() || slot >= 12 {
                return None;
            }
            Some(Color::ThemeSlot { slot, tint, shade, alpha })
        }
        "p" => {
            let idx = parts.next()?.parse::<u16>().ok()?;
            if parts.next().is_some() {
                return None;
            }
            Some(Color::PaletteIndex(idx))
        }
        _ => None,
    }
}

/// Strictly bounded parser for `User.AtriumDataGraphic` (`v1;<rule>;...`).
/// Rejects malformed headers, non-finite numbers, invalid colors, invalid UTF-8 escapes,
/// and excessive rule/entry counts with `Kind::Dropped` without ever panicking.
fn parse_atrium_data_graphic(raw: &str, target: &mut Option<DataGraphic>, rep: &mut Report) {
    const MAX_DG_RULES: usize = 128;
    const MAX_DG_CBV_ENTRIES: usize = 128;
    const MAX_DG_THRESHOLDS: usize = 64;

    if raw.len() > MAX_FORMULA_BYTES {
        rep.note(Kind::Dropped, "oversized User.AtriumDataGraphic ignored");
        return;
    }
    let mut records = raw.split(';');
    let Some(header) = records.next() else {
        return;
    };
    if header.trim() != "v1" {
        rep.note(Kind::Dropped, "malformed User.AtriumDataGraphic header ignored");
        return;
    }

    let mut rules: Vec<DataGraphicRule> = Vec::new();
    let mut malformed = 0u64;
    let mut overflowed = false;

    for rec in records {
        if rec.is_empty() {
            continue;
        }
        if rules.len() >= MAX_DG_RULES {
            overflowed = true;
            break;
        }
        let fields: Vec<&str> = rec.split('|').collect();
        let parsed = match fields.as_slice() {
            ["cbv", prop_raw, entries_raw] => {
                decode_dg_token(prop_raw, MAX_NAME_BYTES).and_then(|prop| {
                    let mut pairs = Vec::new();
                    if !entries_raw.is_empty() {
                        for entry in entries_raw.split(',') {
                            if pairs.len() >= MAX_DG_CBV_ENTRIES {
                                overflowed = true;
                                break;
                            }
                            let (k_raw, c_raw) = entry.split_once('=')?;
                            let k = decode_dg_token(k_raw, MAX_NAME_BYTES)?;
                            let col = decode_dg_color(c_raw)?;
                            pairs.push((k, col));
                        }
                    }
                    Some(DataGraphicRule::ColorByValue { prop, rules: pairs })
                })
            }
            ["txt", prop_raw, label_raw] => {
                decode_dg_token(prop_raw, MAX_NAME_BYTES).and_then(|prop| {
                    let label = decode_dg_token(label_raw, MAX_NAME_BYTES)?;
                    Some(DataGraphicRule::TextCallout { prop, label })
                })
            }
            ["bar", prop_raw, min_raw, max_raw, col_raw] => {
                decode_dg_token(prop_raw, MAX_NAME_BYTES).and_then(|prop| {
                    let min = min_raw.trim().parse::<f64>().ok().filter(|v| v.is_finite())?;
                    let max = max_raw.trim().parse::<f64>().ok().filter(|v| v.is_finite())?;
                    let color = decode_dg_color(col_raw)?;
                    Some(DataGraphicRule::DataBar { prop, min, max, color })
                })
            }
            ["ico", prop_raw, thresh_raw] => {
                decode_dg_token(prop_raw, MAX_NAME_BYTES).and_then(|prop| {
                    let mut thresholds = Vec::new();
                    if !thresh_raw.is_empty() {
                        for tok in thresh_raw.split(',') {
                            if thresholds.len() >= MAX_DG_THRESHOLDS {
                                overflowed = true;
                                break;
                            }
                            let v = tok.trim().parse::<f64>().ok().filter(|v| v.is_finite())?;
                            thresholds.push(v);
                        }
                    }
                    Some(DataGraphicRule::IconSet { prop, thresholds })
                })
            }
            _ => None,
        };

        if let Some(rule) = parsed {
            rules.push(rule);
        } else {
            malformed += 1;
        }
    }

    if malformed > 0 {
        rep.note_n(
            Kind::Dropped,
            "malformed User.AtriumDataGraphic rule dropped",
            malformed,
        );
    }
    if overflowed {
        rep.note(
            Kind::Dropped,
            "User.AtriumDataGraphic rules truncated to wire limit",
        );
    }
    if !rules.is_empty() {
        let dg = target.get_or_insert_with(DataGraphic::default);
        dg.rules = rules;
    }
}

/// Merges a local Visio `<Section N="Geometry">` (with 1-based row `IX`s and optional
/// `Del="1"` row deletions) against its matching `Master` geometry section so deleted rows
/// stay deleted while inherited non-deleted rows survive sparse master overrides.
pub(crate) fn merge_master_geom_rows(
    gs: &mut GeomSection,
    master_geom: Option<&GeomSection>,
    explicit_flags: u8,
    indexed_rows: Vec<(u32, GeomRow)>,
    del_row_ixs: &HashSet<u32>,
) {
    let has_leading_anchor = indexed_rows.first().is_some_and(|(_, r)| {
        matches!(
            r,
            GeomRow::MoveTo { .. }
                | GeomRow::RelMoveTo { .. }
                | GeomRow::Ellipse { .. }
                | GeomRow::Preset { .. }
        )
    });
    let need_master_merge = master_geom.is_some()
        && (!del_row_ixs.is_empty() || (indexed_rows.is_empty() || !has_leading_anchor));

    if let Some(mg) = master_geom.filter(|_| need_master_merge) {
        if (explicit_flags & (1 << 0)) == 0 {
            gs.no_fill = mg.no_fill;
        }
        if (explicit_flags & (1 << 1)) == 0 {
            gs.no_line = mg.no_line;
        }
        if (explicit_flags & (1 << 2)) == 0 {
            gs.no_show = mg.no_show;
        }
        if (explicit_flags & (1 << 3)) == 0 {
            gs.no_snap = mg.no_snap;
        }
        if (explicit_flags & (1 << 4)) == 0 {
            gs.no_quick_drag = mg.no_quick_drag;
        }
        let mut by_ix: BTreeMap<u32, GeomRow> = BTreeMap::new();
        for (idx, row) in mg.rows.iter().enumerate() {
            let m_ix = (idx as u32).saturating_add(1);
            if !del_row_ixs.contains(&m_ix) {
                by_ix.insert(m_ix, row.clone());
            }
        }
        for (r_ix, row) in indexed_rows {
            if !del_row_ixs.contains(&r_ix) {
                by_ix.insert(r_ix, row);
            }
        }
        gs.rows = by_ix.into_values().take(MAX_GEOM_ROWS).collect();
        if gs.rows.is_empty() && !del_row_ixs.is_empty() {
            gs.del = true;
        }
    } else {
        gs.rows = indexed_rows.into_iter().map(|(_, r)| r).collect();
    }
}

/// Inherits non-deleted `ShapeProperty` entries from `master_shape` into `shape`, honoring
/// section-level (`del_all`) and row-level (`del_names`) `Del="1"` tombstones so deleted
/// properties are never resurrected by master inheritance.
pub(crate) fn inherit_master_properties(
    master_shape: &Shape,
    shape: &mut Shape,
    del_all: bool,
    del_names: &HashSet<String>,
    rep: &mut Report,
) {
    if master_shape.properties.is_empty() {
        return;
    }
    if del_all {
        for mp in &master_shape.properties {
            let clean = truncate_str(&mp.name, MAX_NAME_BYTES.saturating_sub(5));
            if !clean.is_empty() && shape.cells.len() < MAX_OPAQUE_CELLS_PER_SHAPE {
                let key = truncate_str(&format!("Prop.{clean}"), MAX_NAME_BYTES);
                shape
                    .cells
                    .entry(key)
                    .or_insert_with(|| Cell { del: true, ..Cell::str("") });
            }
        }
        return;
    }
    for mp in &master_shape.properties {
        let lower = mp.name.to_ascii_lowercase();
        if del_names.contains(&lower) {
            continue;
        }
        if let Some(local) = shape
            .properties
            .iter_mut()
            .find(|p| p.name.eq_ignore_ascii_case(&mp.name))
        {
            if local.label.is_empty() {
                local.label = mp.label.clone();
            }
            if local.prompt.is_empty() {
                local.prompt = mp.prompt.clone();
            }
            if local.format.is_empty() {
                local.format = mp.format.clone();
            }
            if local.sort_key.is_empty() {
                local.sort_key = mp.sort_key.clone();
            }
        } else if shape.properties.len() < MAX_PROPS_PER_SHAPE {
            shape.properties.push(mp.clone());
        } else {
            rep.note(Kind::Dropped, "inherited Master properties beyond per-shape limit");
            break;
        }
    }
}

/// Resolves a Visio `<cp IX>` / `<pp IX>` index against the shape's parsed style rows,
/// defaulting out-of-range hostile indices without panicking.
pub(crate) fn resolve_text_style_ix(
    raw_ix: u32,
    defined_ixs: &[u32],
    has_master: bool,
    rep: &mut Report,
) -> u32 {
    let fallback = defined_ixs.first().copied().unwrap_or(0);
    if raw_ix >= MAX_PROPS_PER_SHAPE as u32 {
        rep.note(Kind::Approximate, "out-of-range Character/Paragraph IX in Visio text defaulted");
        return fallback;
    }
    if !has_master && !defined_ixs.is_empty() && !defined_ixs.contains(&raw_ix) {
        rep.note(Kind::Approximate, "undefined Character/Paragraph IX in Visio text defaulted");
        return fallback;
    }
    raw_ix
}

/// Applies Visio `<Section N="Paragraph">` `Bullet` / `BulletStr` markers to each
/// paragraph's leading run without duplicating existing bullet prefixes.
pub(crate) fn apply_para_bullets(
    text: &mut ShapeText,
    para_bullets: &HashMap<u32, String>,
    rep: &mut Report,
) {
    const MAX_TEXT_RUNS: usize = 65_536;
    if para_bullets.is_empty() || text.runs.is_empty() {
        return;
    }
    let orig_len = text.runs.len();
    let mut extra_runs = 0usize;
    let mut total_bytes: usize = text.runs.iter().map(|r| r.text.len()).sum();
    let mut out_runs: Vec<TextRun> = Vec::with_capacity(orig_len);
    let mut at_para_start = true;

    for r in text.runs.drain(..) {
        if r.field_ix.is_some() {
            if at_para_start {
                if let Some(marker) = para_bullets.get(&r.para_ix) {
                    if !starts_with_bullet(&r.text, marker) {
                        let prefix = format!("{marker} ");
                        if total_bytes.saturating_add(prefix.len()) <= MAX_TEXT_PER_SHAPE
                            && orig_len.saturating_add(extra_runs) < MAX_TEXT_RUNS
                        {
                            total_bytes = total_bytes.saturating_add(prefix.len());
                            extra_runs = extra_runs.saturating_add(1);
                            out_runs.push(TextRun {
                                text: prefix,
                                char_ix: r.char_ix,
                                para_ix: r.para_ix,
                                field_ix: None,
                            });
                        } else {
                            rep.note(Kind::Dropped, "bullet marker omitted (text limit reached)");
                        }
                    }
                }
                at_para_start = false;
            }
            out_runs.push(r);
            continue;
        }

        let marker_opt = para_bullets.get(&r.para_ix);
        if marker_opt.is_none() && !r.text.contains('\n') {
            if !r.text.is_empty() {
                at_para_start = false;
            }
            out_runs.push(r);
            continue;
        }

        let mut rebuilt = String::with_capacity(r.text.len());
        let mut first_seg = true;
        for seg in r.text.split('\n') {
            if !first_seg {
                rebuilt.push('\n');
                at_para_start = true;
            }
            first_seg = false;
            if at_para_start && !seg.is_empty() {
                if let Some(marker) = marker_opt {
                    if !starts_with_bullet(seg, marker) {
                        let add_len = marker.len().saturating_add(1);
                        if total_bytes.saturating_add(add_len) <= MAX_TEXT_PER_SHAPE {
                            rebuilt.push_str(marker);
                            rebuilt.push(' ');
                            total_bytes = total_bytes.saturating_add(add_len);
                        } else {
                            rep.note(Kind::Dropped, "bullet marker omitted (text limit reached)");
                        }
                    }
                }
                at_para_start = false;
            }
            rebuilt.push_str(seg);
        }
        out_runs.push(TextRun {
            text: rebuilt,
            char_ix: r.char_ix,
            para_ix: r.para_ix,
            field_ix: None,
        });
    }

    text.runs = out_runs;
}

fn parse_text_element(
    el: &NsEl,
    text: &mut ShapeText,
    has_master: bool,
    rep: &mut Report,
) -> Result<(), VsdxError> {
    const MAX_TEXT_RUNS: usize = 65_536;
    let char_ixs: Vec<u32> = text.char_styles.iter().map(|c| c.ix).collect();
    let para_ixs: Vec<u32> = text.para_styles.iter().map(|p| p.ix).collect();
    let mut cur_cp = char_ixs.first().copied().unwrap_or(0);
    let mut cur_pp = para_ixs.first().copied().unwrap_or(0);
    let mut total_bytes: usize = text.runs.iter().map(|r| r.text.len()).sum();

    for node in &el.kids {
        match node {
            NsNode::Text(t) => {
                if t.is_empty() {
                    continue;
                }
                if text.runs.len() >= MAX_TEXT_RUNS {
                    return Err(VsdxError::Limit("text runs exceed 65536 limit".into()));
                }
                total_bytes = total_bytes.saturating_add(t.len());
                if total_bytes > MAX_TEXT_PER_SHAPE {
                    return Err(VsdxError::Limit("exceeds MAX_TEXT_PER_SHAPE".into()));
                }
                text.runs.push(TextRun {
                    text: t.clone(),
                    char_ix: cur_cp,
                    para_ix: cur_pp,
                    field_ix: None,
                });
            }
            NsNode::El(child) => match child.local.as_str() {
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
                "tp" => {
                    // Tab paragraph marker: accepted without breaking run ordering.
                }
                "fld" => {
                    if text.runs.len() >= MAX_TEXT_RUNS {
                        return Err(VsdxError::Limit("text runs exceed 65536 limit".into()));
                    }
                    let fix = child.attr("IX").and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
                    let ftext = child.text();
                    total_bytes = total_bytes.saturating_add(ftext.len());
                    if total_bytes > MAX_TEXT_PER_SHAPE {
                        return Err(VsdxError::Limit("exceeds MAX_TEXT_PER_SHAPE".into()));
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

fn parse_theme(root: &NsEl, theme: &mut Theme) {
    if let Some(name) = root.attr("name") {
        if !name.is_empty() {
            theme.name = truncate_str(name, MAX_NAME_BYTES);
        }
    }
    let Some(elems) = root.child("themeElements") else {
        return;
    };
    if let Some(clr) = elems.child("clrScheme") {
        if theme.name.is_empty() || theme.name == "Atrium" {
            if let Some(cname) = clr.attr("name") {
                if !cname.is_empty() {
                    theme.name = truncate_str(cname, MAX_NAME_BYTES);
                }
            }
        }
        const SLOTS: [&str; 12] = [
            "dk1", "lt1", "dk2", "lt2", "accent1", "accent2", "accent3", "accent4", "accent5", "accent6", "hlink",
            "folHlink",
        ];
        for (i, slot) in SLOTS.iter().enumerate() {
            if let Some(s_el) = clr.child(slot) {
                let (base_rgb, mod_el) = if let Some(srgb) = s_el.child("srgbClr") {
                    (srgb.attr("val").and_then(parse_hex_rgb), Some(srgb))
                } else if let Some(sys) = s_el.child("sysClr") {
                    let rgb = sys
                        .attr("lastClr")
                        .and_then(parse_hex_rgb)
                        .or_else(|| sys.attr("val").and_then(sys_clr_fallback));
                    (rgb, Some(sys))
                } else {
                    (None, None)
                };
                if let Some(mut rgb) = base_rgb {
                    if let Some(mel) = mod_el {
                        rgb = apply_dml_color_mods(rgb, mel);
                    }
                    theme.colors[i] = rgb;
                }
            }
        }
    }
    if let Some(fs) = elems.child("fontScheme") {
        if let Some(tf) = extract_theme_typeface(fs.child("majorFont")) {
            theme.major_font = truncate_str(tf, MAX_NAME_BYTES);
        }
        if let Some(tf) = extract_theme_typeface(fs.child("minorFont")) {
            theme.minor_font = truncate_str(tf, MAX_NAME_BYTES);
        }
    }
}

fn sys_clr_fallback(val: &str) -> Option<u32> {
    match val {
        "windowText" | "btnText" | "captionText" | "menuText" | "infoText" => Some(0x000000),
        "window" | "highlightText" | "btnHighlight" => Some(0xFFFFFF),
        "btnFace" | "menu" => Some(0xF0F0F0),
        "highlight" => Some(0x0078D7),
        "grayText" | "btnShadow" => Some(0x808080),
        _ => None,
    }
}

fn apply_dml_color_mods(rgb: u32, el: &NsEl) -> u32 {
    let mut r = ((rgb >> 16) & 0xFF) as f64;
    let mut g = ((rgb >> 8) & 0xFF) as f64;
    let mut b = (rgb & 0xFF) as f64;
    for child in el.els() {
        let Some(v) = child.attr("val").and_then(|s| s.trim().parse::<f64>().ok()) else {
            continue;
        };
        if !v.is_finite() {
            continue;
        }
        let f = (v / 100_000.0).clamp(-2.0, 2.0);
        match child.local.as_str() {
            "tint" => {
                let t = f.clamp(0.0, 1.0);
                r = r * t + 255.0 * (1.0 - t);
                g = g * t + 255.0 * (1.0 - t);
                b = b * t + 255.0 * (1.0 - t);
            }
            "shade" => {
                let s = f.clamp(0.0, 1.0);
                r *= s;
                g *= s;
                b *= s;
            }
            "lumMod" => {
                let m = f.clamp(0.0, 2.0);
                r *= m;
                g *= m;
                b *= m;
            }
            "lumOff" => {
                let off = f * 255.0;
                r += off;
                g += off;
                b += off;
            }
            _ => {}
        }
    }
    let rr = r.round().clamp(0.0, 255.0) as u32;
    let gg = g.round().clamp(0.0, 255.0) as u32;
    let bb = b.round().clamp(0.0, 255.0) as u32;
    (rr << 16) | (gg << 8) | bb
}

fn extract_theme_typeface(font_el: Option<&NsEl>) -> Option<&str> {
    let el = font_el?;
    for tag in ["latin", "ea", "cs"] {
        if let Some(tf) = el.child(tag).and_then(|c| c.attr("typeface")) {
            let trimmed = tf.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('+') {
                return Some(trimmed);
            }
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColorRole {
    Fill,
    Line,
    Font,
    Background,
    Shadow,
}

pub(crate) fn quick_style_slot(cells: &BTreeMap<String, Cell>, role: ColorRole) -> Option<usize> {
    let key = match role {
        ColorRole::Fill => "QuickStyleFillColor",
        ColorRole::Line => "QuickStyleLineColor",
        ColorRole::Font => "QuickStyleFontColor",
        ColorRole::Shadow => "QuickStyleShadowColor",
        ColorRole::Background => return None,
    };
    let v = cells.get(key)?.val.as_f64()?;
    if !v.is_finite() || !(-1000.0..=1000.0).contains(&v) {
        return None;
    }
    quick_style_index_to_slot(v.round() as i32)
}

fn quick_style_index_to_slot(n: i32) -> Option<usize> {
    match n {
        0 => Some(0),                              // Theme dark1 (dk1)
        1..=6 => Some((n + 3) as usize),           // Accent1..Accent6 -> slots 4..=9
        7 => Some(1),                              // Theme light1 (lt1 / background)
        100 => Some(4),                            // Theme variant primary -> accent1
        101 => Some(0),                            // Variant dk1
        102 => Some(1),                            // Variant lt1
        103 => Some(2),                            // Variant dk2
        104 => Some(3),                            // Variant lt2
        105 => Some(5),                            // Variant accent2
        106 => Some(6),                            // Variant accent3
        200..=205 => Some((n - 200 + 4) as usize), // Accent1..Accent6
        _ => None,
    }
}

fn quick_style_matrix(cells: &BTreeMap<String, Cell>, role: ColorRole) -> Option<i32> {
    let key = match role {
        ColorRole::Fill => "QuickStyleFillMatrix",
        ColorRole::Line => "QuickStyleLineMatrix",
        ColorRole::Font => "QuickStyleFontMatrix",
        _ => return None,
    };
    let v = cells.get(key)?.val.as_f64()?;
    if !v.is_finite() || !(0.0..=1000.0).contains(&v) {
        return None;
    }
    let m = v.round() as i32;
    matches!(m, 1..=6 | 100..=103).then_some(m)
}

/// Applies Visio 2013+ QuickStyle fill/line matrix luminance (tint/shade) adjustments
/// to a theme-resolved RGBA color.
fn apply_quick_style_matrix_mod(col: Color, role: ColorRole, matrix: Option<i32>) -> Color {
    let Some(m) = matrix else {
        return col;
    };
    match role {
        ColorRole::Fill => match m {
            0 | 1 | 100 => col,
            2 => apply_tint_rgba(col, 0.25),
            3 => apply_tint_rgba(col, 0.60),
            4 => apply_tint_rgba(col, 0.85),
            5 => apply_shade_rgba(col, 0.25),
            6 => apply_shade_rgba(col, 0.50),
            101 => apply_tint_rgba(col, 0.40),
            102 => apply_tint_rgba(col, 0.75),
            103 => apply_shade_rgba(col, 0.30),
            _ => col,
        },
        ColorRole::Line => match m {
            0 | 1 | 100 => col,
            2 => apply_shade_rgba(col, 0.15),
            3 => apply_shade_rgba(col, 0.30),
            4 => apply_shade_rgba(col, 0.45),
            5 => apply_tint_rgba(col, 0.25),
            6 => apply_tint_rgba(col, 0.55),
            101 => apply_shade_rgba(col, 0.20),
            102 => apply_shade_rgba(col, 0.40),
            103 => apply_tint_rgba(col, 0.35),
            _ => col,
        },
        _ => col,
    }
}

fn is_cell_inherited_formula(cell: &Cell) -> bool {
    cell.formula
        .as_deref()
        .is_some_and(|f| f.trim().eq_ignore_ascii_case("Inh"))
}

fn formula_has_explicit_lum_mod(cell: &Cell) -> bool {
    cell.formula.as_deref().is_some_and(|f| {
        let u = f.to_ascii_uppercase();
        u.contains("TINT(")
            || u.contains("SHADE(")
            || u.contains("MSOTINT(")
            || u.contains("MSOSHADE(")
    })
}

fn resolve_role_color_with_quickstyle(
    cell: Option<&Cell>,
    role: ColorRole,
    theme: &Theme,
    quick_slot: Option<usize>,
    matrix: Option<i32>,
) -> Option<Color> {
    match cell {
        Some(c) => {
            let is_theme_fn = c.formula.as_deref().is_some_and(has_theme_color_fn);
            let is_inh = is_cell_inherited_formula(c);
            if is_theme_fn {
                let mut col = parse_color_cell_with_theme(c, role, theme, quick_slot)?;
                if !formula_has_explicit_lum_mod(c) {
                    col = apply_quick_style_matrix_mod(col, role, matrix);
                }
                Some(col)
            } else if is_inh && (quick_slot.is_some() || matrix.is_some_and(|m| m > 0)) {
                let slot = default_role_slot(role, quick_slot);
                let rgb = theme.colors.get(slot).copied().unwrap_or(0x000000);
                let base = Color::Rgba((rgb << 8) | 0xFF);
                Some(apply_quick_style_matrix_mod(base, role, matrix))
            } else {
                parse_color_cell_with_theme(c, role, theme, quick_slot)
            }
        }
        None => {
            if quick_slot.is_some() || matrix.is_some_and(|m| m > 0) {
                let slot = default_role_slot(role, quick_slot);
                let rgb = theme.colors.get(slot).copied().unwrap_or(0x000000);
                let base = Color::Rgba((rgb << 8) | 0xFF);
                Some(apply_quick_style_matrix_mod(base, role, matrix))
            } else {
                None
            }
        }
    }
}

pub(crate) fn resolve_theme_font(cell: &Cell, theme: &Theme) -> Option<String> {
    let check = |s: &str| -> Option<String> {
        let upper = s.to_ascii_uppercase();
        if !upper.contains("THEMEVAL") && !upper.contains("THEMEGUARD") {
            return None;
        }
        if upper.contains("MAJORFONT") || upper.contains("HEADING") {
            (!theme.major_font.is_empty()).then(|| theme.major_font.clone())
        } else if upper.contains("FONT") {
            (!theme.minor_font.is_empty()).then(|| theme.minor_font.clone())
        } else {
            None
        }
    };
    if let Some(f) = cell.formula.as_deref() {
        if let Some(font) = check(f) {
            return Some(font);
        }
    }
    if let Some(v) = cell.val.as_str() {
        if let Some(font) = check(v) {
            return Some(font);
        }
    }
    None
}

pub(crate) fn parse_hex_rgb(s: &str) -> Option<u32> {
    let s = s.trim().trim_start_matches('#');
    if !s.is_ascii() {
        return None;
    }
    if s.len() == 6 {
        u32::from_str_radix(s, 16).ok()
    } else if s.len() == 8 {
        s.get(2..).and_then(|hex| u32::from_str_radix(hex, 16).ok())
    } else {
        None
    }
}

/// Parses `[MS-VSDX]` `TextBkgnd`: `0` = transparent (`None`), `1..` = palette index `n - 1`,
/// or explicit `#RRGGBB` / `RGB(...)` / `THEMEVAL(...)` / `THEMEGUARD(...)`.
pub(crate) fn parse_text_bkgnd(cell: &Cell, theme: &Theme) -> Option<Color> {
    if let Some(f) = cell.formula.as_deref() {
        if has_theme_color_fn(f) {
            if let Some(col) = eval_color_expr(f, ColorRole::Background, theme, None, 0) {
                return Some(col);
            }
        }
    }
    match &cell.val {
        CellVal::Num(n) if n.is_finite() => {
            let idx = n.round();
            if idx <= 0.0 {
                None
            } else if idx <= (u16::MAX as f64) + 1.0 {
                Some(Color::PaletteIndex((idx as u32 - 1) as u16))
            } else {
                None
            }
        }
        CellVal::Str(s) => {
            let t = s.trim();
            if let Ok(n) = t.parse::<u32>() {
                return (n > 0 && n <= (u16::MAX as u32) + 1)
                    .then(|| Color::PaletteIndex((n - 1) as u16));
            }
            parse_color_cell_with_theme(cell, ColorRole::Background, theme, None)
        }
        _ => None,
    }
}

fn has_theme_color_fn(s: &str) -> bool {
    let u = s.to_ascii_uppercase();
    u.contains("THEMEVAL") || u.contains("THEMEGUARD")
}

pub(crate) fn parse_color_cell_with_theme(
    cell: &Cell,
    role: ColorRole,
    theme: &Theme,
    quick_slot: Option<usize>,
) -> Option<Color> {
    // Resolve `THEMEVAL(...)` / `THEMEGUARD(...)` formulas against the parsed DrawingML theme
    // so theme-styled shapes receive their true RGB palette color instead of fallback black/white.
    if let Some(f) = cell.formula.as_deref() {
        if has_theme_color_fn(f) {
            if let Some(col) = eval_color_expr(f, role, theme, quick_slot, 0) {
                return Some(col);
            }
        }
    }
    match &cell.val {
        CellVal::Num(n) if n.is_finite() && *n >= 0.0 && *n <= u16::MAX as f64 => {
            Some(Color::PaletteIndex(n.round() as u16))
        }
        CellVal::Str(s) => {
            let t = s.trim();
            if let Some(rgb) = parse_hex_rgb(t) {
                return Some(Color::Rgba((rgb << 8) | 0xFF));
            }
            if let Ok(idx) = t.parse::<u16>() {
                return Some(Color::PaletteIndex(idx));
            }
            eval_color_expr(t, role, theme, quick_slot, 0)
        }
        _ => None,
    }
}

fn eval_color_expr(
    raw: &str,
    role: ColorRole,
    theme: &Theme,
    quick_slot: Option<usize>,
    depth: usize,
) -> Option<Color> {
    if depth > 16 {
        return None;
    }
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(rgb) = parse_hex_rgb(t) {
        return Some(Color::Rgba((rgb << 8) | 0xFF));
    }
    if let Some(inner) = strip_fn(t, "THEMEGUARD").or_else(|| strip_fn(t, "GUARD")) {
        return eval_color_expr(inner, role, theme, quick_slot, depth + 1);
    }
    if let Some(inner) = strip_fn(t, "THEMEVAL") {
        let args = split_top_args(inner);
        let key = args
            .first()
            .map(|a| a.trim().trim_matches('"').trim_matches('\''))
            .unwrap_or("");
        let slot = if key.is_empty() {
            Some(default_role_slot(role, quick_slot))
        } else {
            theme_key_to_slot(key, role, quick_slot, args.get(1).copied())
        };
        if let Some(s) = slot {
            let rgb = theme.colors.get(s).copied().unwrap_or(0x000000);
            return Some(Color::Rgba((rgb << 8) | 0xFF));
        }
        if let Some(fallback_arg) = args.get(1) {
            if let Some(col) = eval_color_expr(fallback_arg, role, theme, quick_slot, depth + 1) {
                return Some(col);
            }
            if let Ok(s) = fallback_arg.trim().parse::<usize>() {
                if s < theme.colors.len() {
                    return Some(Color::Rgba((theme.colors[s] << 8) | 0xFF));
                }
            }
        }
        return None;
    }
    if let Some(inner) = strip_fn(t, "TINT").or_else(|| strip_fn(t, "MSOTINT")) {
        let args = split_top_args(inner);
        if args.len() >= 2 {
            let base = eval_color_expr(args[0], role, theme, quick_slot, depth + 1)?;
            let amt = parse_tint_shade_amount(args[1])?;
            return Some(apply_tint_rgba(base, amt));
        }
    }
    if let Some(inner) = strip_fn(t, "SHADE").or_else(|| strip_fn(t, "MSOSHADE")) {
        let args = split_top_args(inner);
        if args.len() >= 2 {
            let base = eval_color_expr(args[0], role, theme, quick_slot, depth + 1)?;
            let amt = parse_tint_shade_amount(args[1])?;
            return Some(apply_shade_rgba(base, amt));
        }
    }
    if let Some(inner) = strip_fn(t, "RGB") {
        let parts: Vec<u8> = split_top_args(inner)
            .into_iter()
            .filter_map(|p| p.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .map(|v| v.round().clamp(0.0, 255.0) as u8)
            .collect();
        if parts.len() == 3 {
            return Some(Color::rgb(parts[0], parts[1], parts[2]));
        }
    }
    if let Some(inner) = strip_fn(t, "RGBA") {
        let parts: Vec<u8> = split_top_args(inner)
            .into_iter()
            .filter_map(|p| p.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .map(|v| v.round().clamp(0.0, 255.0) as u8)
            .collect();
        if parts.len() == 4 {
            return Some(Color::Rgba(rgba(parts[0], parts[1], parts[2], parts[3])));
        }
    }
    if let Some(inner) = strip_fn(t, "HSL") {
        let parts: Vec<f64> = split_top_args(inner)
            .into_iter()
            .filter_map(|p| p.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .collect();
        if parts.len() == 3 {
            return Some(visio_hsl_to_rgb(parts[0], parts[1], parts[2]));
        }
    }
    None
}

fn default_role_slot(role: ColorRole, quick_slot: Option<usize>) -> usize {
    match role {
        ColorRole::Fill => quick_slot.unwrap_or(4),
        ColorRole::Line => quick_slot.unwrap_or(2),
        ColorRole::Font => quick_slot.unwrap_or(0),
        ColorRole::Background => 1,
        ColorRole::Shadow => quick_slot.unwrap_or(0),
    }
}

fn theme_key_to_slot(
    key: &str,
    role: ColorRole,
    quick_slot: Option<usize>,
    second_arg: Option<&str>,
) -> Option<usize> {
    let lower = key.trim().to_ascii_lowercase();
    match lower.as_str() {
        "fillcolor" | "fillcolor2" | "fillforegnd" => Some(quick_slot.unwrap_or(4)),
        "linecolor" | "linecolor2" => Some(quick_slot.unwrap_or(2)),
        "fontcolor" | "textcolor" => Some(quick_slot.unwrap_or(0)),
        "backgroundcolor" | "bgcolor" | "fillbkgnd" => Some(1),
        "shadowcolor" => Some(quick_slot.unwrap_or(0)),
        "accentcolor1" | "accent1" => Some(4),
        "accentcolor2" | "accent2" => Some(5),
        "accentcolor3" | "accent3" => Some(6),
        "accentcolor4" | "accent4" => Some(7),
        "accentcolor5" | "accent5" => Some(8),
        "accentcolor6" | "accent6" => Some(9),
        "darkcolor1" | "dark1" | "dk1" => Some(0),
        "lightcolor1" | "light1" | "lt1" => Some(1),
        "darkcolor2" | "dark2" | "dk2" => Some(2),
        "lightcolor2" | "light2" | "lt2" => Some(3),
        "hyperlink" | "hlink" => Some(10),
        "followedhyperlink" | "folhlink" => Some(11),
        "accentcolor" => {
            if let Some(arg) = second_arg.and_then(|a| a.trim().parse::<usize>().ok()) {
                Some(arg.min(11))
            } else {
                Some(default_role_slot(role, quick_slot))
            }
        }
        other => other.parse::<usize>().ok().filter(|&n| n < 12),
    }
}

fn parse_tint_shade_amount(s: &str) -> Option<f64> {
    let trimmed = s.trim().trim_end_matches('%');
    let v = trimmed.parse::<f64>().ok()?;
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    Some(if v <= 1.0 && !s.contains('%') {
        v
    } else if v <= 100.0 {
        v / 100.0
    } else {
        (v / 240.0).clamp(0.0, 1.0)
    })
}

fn apply_tint_rgba(col: Color, frac: f64) -> Color {
    let Color::Rgba(v) = col else { return col };
    let r = ((v >> 24) & 0xFF) as f64;
    let g = ((v >> 16) & 0xFF) as f64;
    let b = ((v >> 8) & 0xFF) as f64;
    let a = (v & 0xFF) as u8;
    let t = frac.clamp(0.0, 1.0);
    Color::Rgba(rgba(
        (r + (255.0 - r) * t).round().clamp(0.0, 255.0) as u8,
        (g + (255.0 - g) * t).round().clamp(0.0, 255.0) as u8,
        (b + (255.0 - b) * t).round().clamp(0.0, 255.0) as u8,
        a,
    ))
}

fn apply_shade_rgba(col: Color, frac: f64) -> Color {
    let Color::Rgba(v) = col else { return col };
    let r = ((v >> 24) & 0xFF) as f64;
    let g = ((v >> 16) & 0xFF) as f64;
    let b = ((v >> 8) & 0xFF) as f64;
    let a = (v & 0xFF) as u8;
    let s = 1.0 - frac.clamp(0.0, 1.0);
    Color::Rgba(rgba(
        (r * s).round().clamp(0.0, 255.0) as u8,
        (g * s).round().clamp(0.0, 255.0) as u8,
        (b * s).round().clamp(0.0, 255.0) as u8,
        a,
    ))
}

fn visio_hsl_to_rgb(h: f64, s: f64, l: f64) -> Color {
    let h = (h / 255.0).rem_euclid(1.0);
    let s = (s / 240.0).clamp(0.0, 1.0);
    let l = (l / 240.0).clamp(0.0, 1.0);
    let hue2rgb = |p: f64, q: f64, mut t: f64| {
        if t < 0.0 { t += 1.0; }
        if t > 1.0 { t -= 1.0; }
        if t < 1.0 / 6.0 { return p + (q - p) * 6.0 * t; }
        if t < 0.5 { return q; }
        if t < 2.0 / 3.0 { return p + (q - p) * (2.0 / 3.0 - t) * 6.0; }
        p
    };
    let (r, g, b) = if s == 0.0 {
        (l, l, l)
    } else {
        let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
        let p = 2.0 * l - q;
        (hue2rgb(p, q, h + 1.0 / 3.0), hue2rgb(p, q, h), hue2rgb(p, q, h - 1.0 / 3.0))
    };
    Color::rgb(
        (r * 255.0).round().clamp(0.0, 255.0) as u8,
        (g * 255.0).round().clamp(0.0, 255.0) as u8,
        (b * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

fn split_top_args(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut start = 0usize;
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'"' => in_str = !in_str,
            b'(' if !in_str => depth += 1,
            b')' if !in_str => depth = depth.saturating_sub(1),
            b',' if !in_str && depth == 0 => {
                out.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = s[start..].trim();
    if !tail.is_empty() || !out.is_empty() {
        out.push(tail);
    }
    out
}

fn strip_fn<'a>(s: &'a str, name: &str) -> Option<&'a str> {
    let open = s.find('(')?;
    if s[..open].trim().eq_ignore_ascii_case(name) && s.ends_with(')') {
        Some(&s[open + 1..s.len() - 1])
    } else {
        None
    }
}

/// Allocates a unique `ShapeId` in amortized O(1) using a monotonic fallback cursor
/// so pathological inputs with tens of thousands of duplicate `ID="1"` shapes never
/// degrade into O(N^2) probing.
pub(crate) fn alloc_unique_shape_id(
    raw_id: ShapeId,
    used_ids: &mut HashSet<ShapeId>,
    next_fallback_id: &mut u32,
) -> ShapeId {
    if used_ids.insert(raw_id) {
        return raw_id;
    }
    if *next_fallback_id == 0 {
        *next_fallback_id = 1;
    }
    while !used_ids.insert(*next_fallback_id) {
        *next_fallback_id = next_fallback_id.wrapping_add(1);
        if *next_fallback_id == 0 {
            *next_fallback_id = 1;
        }
    }
    let allocated = *next_fallback_id;
    *next_fallback_id = next_fallback_id.wrapping_add(1);
    if *next_fallback_id == 0 {
        *next_fallback_id = 1;
    }
    allocated
}

/// Converts Visio 1D connector `<Section N="Control">` waypoint handles into page-space
/// manual waypoints (`User.AtriumManualWaypoints`), skipping `TextPosition` handles and
/// preserving untouched ShapeSheet cells and `shape.controls`.
///
/// Enforces `MAX_OPAQUE_CELLS_PER_SHAPE` and `MAX_FORMULA_BYTES` wire caps so hostile
/// extreme coordinates or full cell maps never produce unwritable `.odiagram` cells.
pub(crate) fn apply_control_waypoints(shape: &mut Shape, rep: &mut Report) {
    const MAX_WAYPOINT_ABS_IN: f64 = 1e9;
    if !shape.is_1d || shape.controls.is_empty() {
        return;
    }
    if shape.cells.contains_key(officina_diagram::routing::MANUAL_WAYPOINTS_CELL) {
        return;
    }
    if shape.cells.len() >= MAX_OPAQUE_CELLS_PER_SHAPE {
        rep.note(
            Kind::Dropped,
            "Control waypoints omitted (shape cell limit reached)",
        );
        return;
    }
    let Some(line) = shape.line_1d else {
        return;
    };
    let xf = officina_diagram::geom::shape_to_parent(&shape.xform);
    let mut waypoints = Vec::new();
    let mut formatted_bytes = 0usize;
    for ch in &shape.controls {
        if ch.name.eq_ignore_ascii_case("TextPosition") {
            continue;
        }
        let (lx, ly) = if ch.x == 0.0 && ch.y == 0.0 && (ch.x_dyn != 0.0 || ch.y_dyn != 0.0) {
            (ch.x_dyn, ch.y_dyn)
        } else {
            (ch.x, ch.y)
        };
        let (px, py) = officina_diagram::geom::apply(&xf, lx, ly);
        if !px.is_finite()
            || !py.is_finite()
            || px.abs() > MAX_WAYPOINT_ABS_IN
            || py.abs() > MAX_WAYPOINT_ABS_IN
        {
            continue;
        }
        let near_begin = (px - line.begin_x).hypot(py - line.begin_y) < 1e-5;
        let near_end = (px - line.end_x).hypot(py - line.end_y) < 1e-5;
        if !near_begin && !near_end && waypoints.len() < 64 {
            let entry_len = format!("{px:.6},{py:.6}").len();
            let sep = usize::from(!waypoints.is_empty());
            if formatted_bytes.saturating_add(sep).saturating_add(entry_len) > MAX_FORMULA_BYTES {
                rep.note(
                    Kind::Dropped,
                    "Control waypoints truncated to 4096-byte wire limit",
                );
                break;
            }
            formatted_bytes = formatted_bytes.saturating_add(sep).saturating_add(entry_len);
            waypoints.push((px, py));
        }
    }
    if !waypoints.is_empty() {
        officina_diagram::routing::set_manual_waypoints(shape, &waypoints);
    }
}

/// Synthesizes missing `<Connect>` entries on `page` from Visio 1D connector formulas
/// (`_WALKGLUE`, `PAR(PNT(...))`, `BEGTRIGGER`, `ENDTRIGGER`, `_XFTRIGGER`) without
/// modifying any shape's original `F`/`U` cell attributes.
///
/// Assumes `page.shapes` is sorted by `Shape::id`.
pub(crate) fn infer_connects_from_formulas(page: &mut Page) {
    let mut existing: HashSet<(ShapeId, i32)> = page
        .connects
        .iter()
        .map(|c| (c.from_sheet, c.from_part))
        .collect();
    let mut added: Vec<Connect> = Vec::new();

    for shape in &page.shapes {
        if !shape.is_1d {
            continue;
        }
        if page.connects.len().saturating_add(added.len()) >= MAX_CONNECTS {
            break;
        }
        for &(from_part, x_cell, y_cell, trig_cell) in &[
            (FROM_PART_BEGIN, "BeginX", "BeginY", "BegTrigger"),
            (FROM_PART_END, "EndX", "EndY", "EndTrigger"),
        ] {
            if page.connects.len().saturating_add(added.len()) >= MAX_CONNECTS {
                break;
            }
            if existing.contains(&(shape.id, from_part)) {
                continue;
            }
            let x_f = shape.cells.get(x_cell).and_then(|c| c.formula.as_deref());
            let y_f = shape.cells.get(y_cell).and_then(|c| c.formula.as_deref());
            let t_f = shape.cells.get(trig_cell).and_then(|c| c.formula.as_deref());

            let inferred = infer_endpoint_connect(page, shape.id, from_part, x_cell, x_f, y_f, t_f);
            if let Some(conn) = inferred {
                existing.insert((shape.id, from_part));
                added.push(conn);
            }
        }
    }
    page.connects.extend(added);
}

fn infer_endpoint_connect(
    page: &Page,
    from_sheet: ShapeId,
    from_part: i32,
    from_cell: &str,
    x_f: Option<&str>,
    y_f: Option<&str>,
    trig_f: Option<&str>,
) -> Option<Connect> {
    // 1. Direct `PAR(PNT(Sheet.N!Connections.X1,...))` or `Sheet.N!Connections...` on BeginX/EndX (or BeginY/EndY).
    for formula in [x_f, y_f].into_iter().flatten() {
        if let Some((to_sheet, cell_ref)) = parse_sheet_cell_ref(formula) {
            let Ok(idx) = page.shapes.binary_search_by_key(&to_sheet, |s| s.id) else {
                continue;
            };
            let target = &page.shapes[idx];
            if let Some((to_cell, to_part)) = classify_target_cell_ref(target, cell_ref) {
                return Some(Connect {
                    from_sheet,
                    from_cell: from_cell.into(),
                    from_part,
                    to_sheet,
                    to_cell,
                    to_part,
                });
            }
        }
    }

    // 2. Dynamic glue via `_WALKGLUE(...)` and/or `BegTrigger`/`EndTrigger` (`_XFTRIGGER(Sheet.N!EventXFMod)` / `BEGTRIGGER(Sheet.N!...)`).
    let has_walkglue = [x_f, y_f]
        .into_iter()
        .flatten()
        .any(|f| {
            let u = f.to_ascii_uppercase();
            u.contains("_WALKGLUE") || u.contains("BEGTRIGGER") || u.contains("ENDTRIGGER")
        });
    if let Some(tf) = trig_f {
        if let Some((to_sheet, cell_ref)) = parse_sheet_cell_ref(tf) {
            if let Ok(idx) = page.shapes.binary_search_by_key(&to_sheet, |s| s.id) {
                let target = &page.shapes[idx];
                let (to_cell, to_part) = classify_target_cell_ref(target, cell_ref)
                    .unwrap_or_else(|| ("PinX".into(), TO_PART_WHOLE_SHAPE));
                return Some(Connect {
                    from_sheet,
                    from_cell: from_cell.into(),
                    from_part,
                    to_sheet,
                    to_cell,
                    to_part,
                });
            }
        }
    }
    if has_walkglue {
        for formula in [x_f, y_f].into_iter().flatten() {
            if let Some((to_sheet, _)) = parse_sheet_cell_ref(formula) {
                if page.shapes.binary_search_by_key(&to_sheet, |s| s.id).is_ok() {
                    return Some(Connect {
                        from_sheet,
                        from_cell: from_cell.into(),
                        from_part,
                        to_sheet,
                        to_cell: "PinX".into(),
                        to_part: TO_PART_WHOLE_SHAPE,
                    });
                }
            }
        }
    }
    None
}

/// Extracts the first `Sheet.<id>!<cell_ref>` reference from a Visio formula string.
fn parse_sheet_cell_ref(formula: &str) -> Option<(ShapeId, &str)> {
    let bytes = formula.as_bytes();
    let mut i = 0usize;
    while i + 6 < bytes.len() {
        if bytes[i..i + 6].eq_ignore_ascii_case(b"Sheet.") {
            let start = i + 6;
            let mut end = start;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end > start && end < bytes.len() && bytes[end] == b'!' {
                if let Ok(sid) = formula[start..end].parse::<u32>() {
                    let c_start = end + 1;
                    let mut c_end = c_start;
                    while c_end < bytes.len() {
                        let b = bytes[c_end];
                        if b.is_ascii_alphanumeric() || b == b'_' || b == b'.' {
                            c_end += 1;
                        } else {
                            break;
                        }
                    }
                    if c_end > c_start {
                        return Some((sid, &formula[c_start..c_end]));
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn classify_target_cell_ref(target: &Shape, cell_ref: &str) -> Option<(String, i32)> {
    let lower = cell_ref.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("connections.") {
        // Indexed connection point: `Connections.X1` / `Connections.Y1` / `Connections.X0`
        if let Some(num_s) = rest.strip_prefix('x').or_else(|| rest.strip_prefix('y')) {
            if let Ok(n) = num_s.parse::<u32>() {
                // Match target shape's actual connection point IX (handles both 0-based and 1-based Visio indices).
                let idx = if target.connection_points.iter().any(|cp| !cp.del && cp.ix == Some(n)) {
                    n
                } else if n >= 1
                    && target
                        .connection_points
                        .iter()
                        .any(|cp| !cp.del && cp.ix == Some(n - 1))
                {
                    n - 1
                } else {
                    n.saturating_sub(1)
                };
                let to_part = TO_PART_CONNECTION_BASE.saturating_add(idx.min(i32::MAX as u32) as i32);
                return Some((truncate_str(cell_ref, MAX_NAME_BYTES), to_part));
            }
        }
        // Named connection point: `Connections.<name>.X` or `Connections.<name>`
        let raw_rest = cell_ref.get("Connections.".len()..).unwrap_or("");
        let cp_name = raw_rest
            .strip_suffix(".X")
            .or_else(|| raw_rest.strip_suffix(".Y"))
            .or_else(|| raw_rest.strip_suffix(".x"))
            .or_else(|| raw_rest.strip_suffix(".y"))
            .unwrap_or(raw_rest);
        if let Some((pos, cp)) = target
            .connection_points
            .iter()
            .enumerate()
            .find(|(_, cp)| !cp.del && cp.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(cp_name)))
        {
            let idx = cp.ix.unwrap_or(pos as u32);
            let to_part = TO_PART_CONNECTION_BASE.saturating_add(idx.min(i32::MAX as u32) as i32);
            return Some((truncate_str(cell_ref, MAX_NAME_BYTES), to_part));
        }
        return Some((truncate_str(cell_ref, MAX_NAME_BYTES), TO_PART_WHOLE_SHAPE));
    }
    if matches!(
        lower.as_str(),
        "pinx" | "piny" | "eventxfmod" | "width" | "height" | "alignleft" | "alignright" | "aligntop" | "alignbottom"
    ) {
        return Some(("PinX".into(), TO_PART_WHOLE_SHAPE));
    }
    None
}

pub(crate) fn sniff_mime<'a>(bytes: &[u8], fallback: Option<&'a str>) -> &'a str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else if bytes.starts_with(b"BM") {
        "image/bmp"
    } else if raster::is_svg(bytes) {
        "image/svg+xml"
    } else {
        fallback.unwrap_or("application/octet-stream")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vsdx::write::{write, write_kind, write_stencil};
    use crate::zip::ZipWriter;
    use officina_diagram::native::{read_diagram, read_stencil as read_native_stencil, write_diagram, write_stencil as write_native_stencil};

    #[test]
    fn round_trip_vsdx_preserves_formulas_geometry_layers_connects_text_and_props() {
        let mut doc = Diagram::new();
        doc.title = "Architecture Diagram".into();
        doc.theme.name = "CustomTheme".into();
        doc.theme.colors[4] = 0x112233;
        doc.theme.major_font = "Inter".into();
        doc.style_sheets.push(StyleSheet {
            id: 1,
            name: "BaseStyle".into(),
            line_style: None,
            fill_style: None,
            text_style: None,
            style: ShapeStyle {
                fill: Some(Fill::Solid(Color::rgb(0xEE, 0xF2, 0xFF))),
                stroke: Some(Stroke { width_pt: 1.5, ..Default::default() }),
                ..Default::default()
            },
            cells: BTreeMap::new(),
        });

        // Master with a group + child subshape.
        let mut m_group = Shape::new_rect(1, 0.0, 0.0, 2.0, 1.0);
        m_group.kind = ShapeKind::Group;
        m_group.children = vec![2];
        let m_child = Shape::new_rect(2, 0.1, 0.1, 1.8, 0.8);
        doc.masters.push(Master {
            id: 10,
            name: "ServerNode".into(),
            prompt: "App Server".into(),
            unique_id: "{00000000-0000-0000-0000-000000000010}".into(),
            master_type: MasterType::Normal,
            shapes: vec![m_group, m_child],
            root_shapes: vec![1],
            icon_png: None,
        });

        // Background page + Foreground page.
        let mut bg = Page::new(2, "TitleBlock");
        bg.is_background = true;
        bg.add_shape(Shape::new_rect(100, 0.5, 0.5, 10.0, 7.5));

        let mut page = Page::new(1, "System");
        page.width_in = 14.0;
        page.height_in = 10.0;
        page.back_page = Some(2);
        page.layers.push(Layer { id: 0, name: "Nodes".into(), color: Some(0x2563EB), ..Default::default() });
        page.layers.push(Layer { id: 1, name: "Links".into(), visible: true, lock: true, ..Default::default() });

        let mut s1 = Shape::new_rect(1, 1.0, 5.0, 2.0, 1.2);
        s1.name = "Gateway".into();
        s1.master_id = Some(10);
        s1.style.fill_style = Some(1);
        s1.layer_members = vec![0];
        s1.cells.insert("Width".into(), Cell::formula(2.0, Unit::In, "GUARD(2 in)"));
        s1.cells.insert("User.customTag".into(), Cell::str("edge-tier"));
        s1.opaque_cells.insert("CustomOpaqueCell".into(), Cell::str("preserve-me"));
        s1.opaque_sections.push(OpaqueSection {
            name: "CustomSec".into(),
            ix: None,
            rows: vec![OpaqueRow {
                ix: Some(0),
                name: None,
                row_type: None,
                del: false,
                cells: BTreeMap::from([("Foo".into(), Cell::str("Bar"))]),
            }],
        });
        s1.properties.push(ShapeProperty {
            name: "Owner".into(),
            label: "Team Owner".into(),
            prop_type: PropType::String,
            value: "Platform".into(),
            ..Default::default()
        });
        s1.hyperlinks.push(Hyperlink {
            name: "Docs".into(),
            description: "Runbook".into(),
            address: "https://example.org/runbook".into(),
            new_window: true,
            ..Default::default()
        });
        s1.text = ShapeText {
            runs: vec![
                TextRun { text: "API ".into(), char_ix: 0, para_ix: 0, field_ix: None },
                TextRun { text: "Gateway".into(), char_ix: 1, para_ix: 0, field_ix: None },
                TextRun { text: "1".into(), char_ix: 1, para_ix: 0, field_ix: Some(0) },
            ],
            char_styles: vec![
                CharStyle { ix: 0, font: "Inter".into(), size_pt: 12.0, bold: true, ..Default::default() },
                CharStyle { ix: 1, font: "Inter".into(), size_pt: 10.0, italic: true, ..Default::default() },
            ],
            para_styles: vec![ParaStyle { ix: 0, align: HAlign::Center, ..Default::default() }],
            tabs: vec![TabStop { pos_in: 1.0, align: HAlign::Left }],
            fields: vec![TextField { ix: 0, formula: "PAGENUMBER()".into(), format: "".into(), cached: "1".into() }],
            xform: Some(TextTransform { pin_x: 1.0, pin_y: 0.6, loc_pin_x: 1.0, loc_pin_y: 0.6, width: 2.0, height: 1.2, angle: 0.0 }),
        };
        // Add NURBS + Polyline + Arc + Ellipse geometry section.
        s1.geoms.push(GeomSection {
            ix: 1,
            no_fill: true,
            rows: vec![
                GeomRow::MoveTo { x: 0.0, y: 0.0 },
                GeomRow::ArcTo { x: 1.0, y: 0.0, a: 0.25 },
                GeomRow::PolylineTo { x: 2.0, y: 0.0, x_rel: true, y_rel: true, pts: vec![(0.5, 0.25), (0.75, 0.5)] },
                GeomRow::NurbsTo {
                    x: 2.0,
                    y: 1.0,
                    a: 1.0,
                    b: 1.0,
                    c: 0.0,
                    d: 1.0,
                    degree: 3,
                    x_rel: false,
                    y_rel: false,
                    pts: vec![
                        NurbsPoint { x: 1.5, y: 0.5, knot: 0.3, weight: 1.0 },
                        NurbsPoint { x: 1.8, y: 0.8, knot: 0.6, weight: 1.0 },
                    ],
                },
                GeomRow::InfiniteLine { x: 0.0, y: 0.0, a: 1.0, b: 1.0 },
            ],
            ..Default::default()
        });

        let s2 = Shape::new_rect(2, 6.0, 5.0, 2.0, 1.2);
        let mut conn = Shape::new_connector(3, 3.0, 5.6, 6.0, 5.6);
        conn.layer_members = vec![1];
        page.add_shape(s1);
        page.add_shape(s2);
        page.add_shape(conn);
        page.connects.push(Connect {
            from_sheet: 3,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: 1,
            to_cell: "Connections.X1".into(),
            to_part: TO_PART_CONNECTION_BASE + 1,
        });
        page.connects.push(Connect {
            from_sheet: 3,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: 2,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });

        doc.pages = vec![page, bg];

        let vsdx_bytes = write(&doc, Vec::new()).expect("write vsdx");
        let (rt, loaded) = read(&vsdx_bytes).expect("read vsdx");
        assert_eq!(rt.title, "Architecture Diagram");
        assert_eq!(rt.theme.colors[4], 0x112233);
        assert_eq!(rt.pages.len(), 2);
        assert_eq!(rt.masters.len(), 1);
        assert_eq!(loaded.pages, 2);

        let p1 = rt.page(1).expect("page 1");
        assert_eq!(p1.back_page, Some(2));
        assert_eq!(p1.layers.len(), 2);
        assert_eq!(p1.connects.len(), 2);
        let sh1 = p1.shape(1).expect("shape 1");
        assert_eq!(sh1.cells.get("Width").and_then(|c| c.formula.as_deref()), Some("GUARD(2 in)"));
        assert_eq!(sh1.opaque_cells.get("CustomOpaqueCell").and_then(|c| c.val.as_str()), Some("preserve-me"));
        assert_eq!(sh1.opaque_sections.len(), 1);
        assert_eq!(sh1.properties.len(), 1);
        assert_eq!(sh1.properties[0].value, "Platform");
        assert_eq!(sh1.hyperlinks.len(), 1);
        assert_eq!(sh1.text.plain_string(), "API Gateway1");
        assert_eq!(sh1.geoms.len(), 2);
        assert!(matches!(sh1.geoms[1].rows[2], GeomRow::PolylineTo { .. }));
        assert!(matches!(sh1.geoms[1].rows[3], GeomRow::NurbsTo { degree: 3, .. }));

        // Verify .odiagram native serialization succeeds on the converted doc.
        let native_bytes = write_diagram(&rt, None).expect("write .odiagram");
        let native_rt = read_diagram(&native_bytes).expect("read .odiagram");
        assert_eq!(native_rt.pages.len(), 2);
    }

    #[test]
    fn vsdm_preserves_inert_vba_byte_for_byte_and_reports_inert() {
        let mut doc = Diagram::new();
        let vba_payload = b"FAKE-VBA-PROJECT-BINARY-0123456789ABCDEF".to_vec();
        doc.opaque_parts.push(OpaquePart {
            path: "visio/vbaProject.bin".into(),
            content_type: CT_VBA.into(),
            data: vba_payload.clone(),
        });
        doc.opaque_parts.push(OpaquePart {
            path: "visio/embeddings/oleObject1.bin".into(),
            content_type: "application/vnd.openxmlformats-officedocument.oleObject".into(),
            data: b"OLE-BYTES".to_vec(),
        });
        doc.opaque_parts.push(OpaquePart {
            path: "visio/data/connections.xml".into(),
            content_type: "application/vnd.ms-visio.connections+xml".into(),
            data: b"<DataConnections/>".to_vec(),
        });

        let vsdm_bytes = write_kind(&doc, VsdxKind::Vsdm, Vec::new()).expect("write vsdm");
        let (rt, loaded) = read(&vsdm_bytes).expect("read vsdm");
        assert_eq!(loaded.kind, Some(VsdxKind::Vsdm));
        let vba = rt
            .opaque_parts
            .iter()
            .find(|p| p.path == "visio/vbaProject.bin")
            .expect("vba preserved");
        assert_eq!(vba.data, vba_payload);
        let lines = loaded.report.lines();
        assert!(lines.iter().any(|l| l.starts_with("inert\t") && l.contains("VBA")));
        assert!(lines.iter().any(|l| l.starts_with("inert\t") && l.contains("OLE")));
        assert!(lines.iter().any(|l| l.starts_with("inert\t") && l.contains("data")));

        // Saving as plain .vsdx strips VBA while keeping non-VBA inert parts.
        let vsdx_bytes = write_kind(&rt, VsdxKind::Vsdx, Vec::new()).expect("write vsdx");
        let (plain, _) = read(&vsdx_bytes).expect("read plain vsdx");
        assert!(!plain.opaque_parts.iter().any(|p| p.path.ends_with("vbaProject.bin")));
        assert!(plain.opaque_parts.iter().any(|p| p.path == "visio/embeddings/oleObject1.bin"));
    }

    #[test]
    fn vssx_stencil_round_trip() {
        let mut stencil = Stencil {
            name: "Network Pack".into(),
            theme: Theme::default(),
            masters: vec![Master {
                id: 1,
                name: "Router".into(),
                prompt: "Core Router".into(),
                unique_id: "{1}".into(),
                master_type: MasterType::Normal,
                shapes: vec![Shape::new_rect(1, 0.0, 0.0, 1.0, 1.0)],
                root_shapes: vec![1],
                icon_png: None,
            }],
            media: Vec::new(),
        };
        let bytes = write_stencil(&stencil, Vec::new()).expect("write vssx");
        let (rt, loaded) = read_stencil(&bytes).expect("read vssx");
        assert_eq!(loaded.kind, Some(VsdxKind::Vssx));
        assert_eq!(rt.name, "Network Pack");
        assert_eq!(rt.masters.len(), 1);
        assert_eq!(rt.masters[0].name, "Router");

        let ost = write_native_stencil(&rt).expect("write .ostencil");
        let ost_rt = read_native_stencil(&ost).expect("read .ostencil");
        assert_eq!(ost_rt.masters.len(), 1);
        stencil.masters.clear();
    }

    #[test]
    fn accepts_visio_2011_core_namespace_and_normalizes_tiff() {
        // Minimal 2x1 RGB TIFF.
        let tiff = {
            let mut b = b"II*\0".to_vec();
            b.extend(8u32.to_le_bytes());
            let entries: [(u16, u16, u32, u32); 9] = [
                (256, 3, 1, 2), (257, 3, 1, 1), (258, 3, 1, 8), (259, 3, 1, 1),
                (262, 3, 1, 2), (273, 4, 1, 0), (277, 3, 1, 3), (278, 3, 1, 1), (279, 4, 1, 6),
            ];
            let data_at = 8 + 2 + entries.len() as u32 * 12 + 4;
            b.extend((entries.len() as u16).to_le_bytes());
            for (tag, ty, n, v) in entries {
                b.extend(tag.to_le_bytes());
                b.extend(ty.to_le_bytes());
                b.extend(n.to_le_bytes());
                let v = if tag == 273 { data_at } else { v };
                if ty == 3 {
                    b.extend((v as u16).to_le_bytes());
                    b.extend([0, 0]);
                } else {
                    b.extend(v.to_le_bytes());
                }
            }
            b.extend(0u32.to_le_bytes());
            b.extend([255, 0, 0, 0, 255, 0]);
            b
        };

        let mut zw = ZipWriter::new(Vec::new());
        zw.add(
            "[Content_Types].xml",
            br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="tif" ContentType="image/tiff"/></Types>"#,
        ).unwrap();
        zw.add(
            "_rels/.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#,
        ).unwrap();
        zw.add(
            "visio/document.xml",
            br#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2011/1/core"/>"#,
        ).unwrap();
        zw.add(
            "visio/_rels/document.xml.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/></Relationships>"#,
        ).unwrap();
        zw.add(
            "visio/pages/pages.xml",
            br#"<?xml version="1.0"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2011/1/core" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="1" Name="P1"><PageSheet><Cell N="PageWidth" V="8.5"/><Cell N="PageHeight" V="11"/></PageSheet><Rel r:id="rId1"/></Page></Pages>"#,
        ).unwrap();
        zw.add(
            "visio/pages/_rels/pages.xml.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#,
        ).unwrap();
        zw.add(
            "visio/pages/page1.xml",
            br#"<?xml version="1.0"?><PageContents xmlns="http://schemas.microsoft.com/office/visio/2011/1/core" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Shapes><Shape ID="1" Type="Foreign"><Cell N="PinX" V="2"/><Cell N="PinY" V="2"/><Cell N="Width" V="1"/><Cell N="Height" V="1"/><ForeignData><Rel r:id="rId1"/></ForeignData></Shape></Shapes></PageContents>"#,
        ).unwrap();
        zw.add(
            "visio/pages/_rels/page1.xml.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/img1.tif"/></Relationships>"#,
        ).unwrap();
        zw.add("visio/media/img1.tif", &tiff).unwrap();
        let bytes = zw.finish().unwrap();

        let (doc, _) = read(&bytes).expect("read 2011 core + tiff");
        assert_eq!(doc.media.len(), 1);
        assert_eq!(doc.media[0].mime, "image/png");
        assert!(doc.media[0].bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!((doc.media[0].natural_w, doc.media[0].natural_h), (2, 1));
    }

    #[test]
    fn refuses_dtd_path_traversal_nan_and_breaks_cycles() {
        // 1. Path traversal in _rels/.rels
        let mut zw = ZipWriter::new(Vec::new());
        zw.add(
            "_rels/.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="../../etc/passwd"/></Relationships>"#,
        ).unwrap();
        let b = zw.finish().unwrap();
        assert!(read(&b).is_err());

        // 2. DTD in document.xml
        let mut zw = ZipWriter::new(Vec::new());
        zw.add(
            "_rels/.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#,
        ).unwrap();
        zw.add(
            "visio/document.xml",
            br#"<?xml version="1.0"?><!DOCTYPE x [<!ENTITY a "b">]><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#,
        ).unwrap();
        let b = zw.finish().unwrap();
        assert!(matches!(read(&b), Err(VsdxError::Xml(_))));

        // 3. Cyclic StyleSheets & cyclic BackPages broken cleanly with Report notes.
        let mut zw = ZipWriter::new(Vec::new());
        zw.add(
            "_rels/.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#,
        ).unwrap();
        zw.add(
            "visio/document.xml",
            br#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"><StyleSheets><StyleSheet ID="1" LineStyle="2" FillStyle="2" TextStyle="2"/><StyleSheet ID="2" LineStyle="1" FillStyle="1" TextStyle="1"/></StyleSheets></VisioDocument>"#,
        ).unwrap();
        zw.add(
            "visio/_rels/document.xml.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/></Relationships>"#,
        ).unwrap();
        zw.add(
            "visio/pages/pages.xml",
            br#"<?xml version="1.0"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Page ID="1" Name="A" Background="1" BackPage="2"/><Page ID="2" Name="B" Background="1" BackPage="1"/></Pages>"#,
        ).unwrap();
        let b = zw.finish().unwrap();
        let (doc, loaded) = read(&b).expect("cycles broken cleanly");
        assert!(doc.style_sheets.iter().all(|s| s.line_style.is_none()));
        assert!(doc.pages.iter().all(|p| p.back_page.is_none()));
        let lines = loaded.report.lines();
        assert!(lines.iter().any(|l| l.contains("StyleSheet")));
        assert!(lines.iter().any(|l| l.contains("BackPage")));
    }

    #[test]
    fn vsdx_1d_connector_without_explicit_pin_derives_xform_and_draws_arrow() {
        use officina_diagram::draw::{draw_page, DrawItem, DrawOptions};
        use officina_diagram::geom::PathStep;
        use officina_text::layout::FixedFonts;

        let mut zw = ZipWriter::new(Vec::new());
        zw.add(
            "_rels/.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#,
        ).unwrap();
        zw.add(
            "visio/document.xml",
            br#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#,
        ).unwrap();
        zw.add(
            "visio/_rels/document.xml.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/></Relationships>"#,
        ).unwrap();
        zw.add(
            "visio/pages/pages.xml",
            br#"<?xml version="1.0"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="0" Name="P1"><PageSheet><Cell N="PageWidth" V="11"/><Cell N="PageHeight" V="8.5"/></PageSheet><Rel r:id="rId1"/></Page></Pages>"#,
        ).unwrap();
        zw.add(
            "visio/pages/_rels/pages.xml.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#,
        ).unwrap();
        zw.add(
            "visio/pages/page1.xml",
            br#"<?xml version="1.0"?><PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes>
                <Shape ID="1" Name="A" Type="Shape">
                    <Cell N="PinX" V="3"/><Cell N="PinY" V="5"/><Cell N="Width" V="2.2"/><Cell N="Height" V="1.1"/>
                    <Cell N="LocPinX" V="1.1"/><Cell N="LocPinY" V="0.55"/>
                    <Section N="Geometry" IX="0"><Row T="RelMoveTo" IX="1"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row><Row T="RelLineTo" IX="2"><Cell N="X" V="1"/><Cell N="Y" V="0"/></Row><Row T="RelLineTo" IX="3"><Cell N="X" V="1"/><Cell N="Y" V="1"/></Row><Row T="RelLineTo" IX="4"><Cell N="X" V="0"/><Cell N="Y" V="1"/></Row><Row T="RelLineTo" IX="5"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row></Section>
                </Shape>
                <Shape ID="2" Name="B" Type="Shape">
                    <Cell N="PinX" V="7.5"/><Cell N="PinY" V="5"/><Cell N="Width" V="2.2"/><Cell N="Height" V="1.1"/>
                    <Cell N="LocPinX" V="1.1"/><Cell N="LocPinY" V="0.55"/>
                    <Section N="Geometry" IX="0"><Row T="RelMoveTo" IX="1"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row><Row T="RelLineTo" IX="2"><Cell N="X" V="1"/><Cell N="Y" V="0"/></Row><Row T="RelLineTo" IX="3"><Cell N="X" V="1"/><Cell N="Y" V="1"/></Row><Row T="RelLineTo" IX="4"><Cell N="X" V="0"/><Cell N="Y" V="1"/></Row><Row T="RelLineTo" IX="5"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row></Section>
                </Shape>
                <Shape ID="3" Name="Link" Type="Shape">
                    <Cell N="BeginX" V="4.1"/><Cell N="BeginY" V="5"/><Cell N="EndX" V="6.4"/><Cell N="EndY" V="5"/>
                    <Cell N="ObjType" V="2"/><Cell N="EndArrow" V="4"/><Cell N="LineWeight" V="0.025"/>
                    <Section N="Geometry" IX="0"><Cell N="NoFill" V="1"/><Row T="MoveTo" IX="1"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row><Row T="LineTo" IX="2"><Cell N="X" V="2.3"/><Cell N="Y" V="0"/></Row></Section>
                </Shape>
                <Shape ID="4" Name="ImplicitLink" Type="Shape">
                    <Cell N="BeginX" V="4.1"/><Cell N="BeginY" V="4"/><Cell N="EndX" V="6.4"/><Cell N="EndY" V="4"/>
                    <Cell N="ObjType" V="2"/><Cell N="EndArrow" V="4"/>
                </Shape>
            </Shapes></PageContents>"#,
        ).unwrap();
        let bytes = zw.finish().unwrap();

        let (doc, _) = read(&bytes).expect("read 1D connector vsdx");
        let link = doc.pages[0].shape(3).expect("shape 3");
        assert!(link.is_1d);
        assert!((link.xform.pin_x - 5.25).abs() < 1e-9);
        assert!((link.xform.pin_y - 5.0).abs() < 1e-9);
        assert!((link.xform.width - 2.3).abs() < 1e-9);
        assert!((link.xform.loc_pin_x - 1.15).abs() < 1e-9);
        assert!(link.xform.loc_pin_y.abs() < 1e-9);

        let implicit = doc.pages[0].shape(4).expect("shape 4");
        assert_eq!(implicit.geoms.len(), 1, "implicit 1D geometry synthesized");

        let items = draw_page(&doc, 0, &FixedFonts, &DrawOptions::default());
        let target_y_pt = (8.5 - 5.0) * 72.0; // 252.0 pt
        let link_paths: Vec<_> = items
            .iter()
            .filter_map(|it| match it {
                DrawItem::Path { shape_id: Some(3), steps, fill, stroke, .. } => Some((steps, fill, stroke)),
                _ => None,
            })
            .collect();
        // Expect stroked shaft + filled EndArrow triangle for shape 3.
        let has_shaft = link_paths.iter().any(|(steps, _, stroke)| {
            stroke.is_some()
                && steps.iter().any(|st| matches!(*st, PathStep::MoveTo(x, y) if (x - 4.1 * 72.0).abs() < 1.0 && (y - target_y_pt).abs() < 1.0))
        });
        let has_arrow = link_paths.iter().any(|(steps, fill, _)| {
            fill.is_some()
                && steps.iter().any(|st| matches!(*st, PathStep::MoveTo(x, y) | PathStep::LineTo(x, y) if (x - 6.4 * 72.0).abs() < 1.0 && (y - target_y_pt).abs() < 1.0))
        });
        assert!(has_shaft, "shape 3 connector shaft must span from box A right edge (x=4.1 in)");
        assert!(has_arrow, "shape 3 connector arrowhead must reach box B left edge (x=6.4 in)");
    }

    #[test]
    fn vsdx_drawingml_theme_resolves_themeval_themeguard_and_fonts() {
        let mut zw = ZipWriter::new(Vec::new());
        zw.add(
            "_rels/.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#,
        ).unwrap();
        zw.add(
            "visio/document.xml",
            br#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"><StyleSheets><StyleSheet ID="1" Name="ThemedStyle"><Cell N="FillForegnd" V="0" F="THEMEGUARD(THEMEVAL(&quot;AccentColor2&quot;))"/><Cell N="LineColor" V="0" F="THEMEVAL(&quot;LineColor&quot;,0)"/></StyleSheet></StyleSheets></VisioDocument>"#,
        ).unwrap();
        zw.add(
            "visio/_rels/document.xml.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="theme/theme1.xml"/><Relationship Id="rId2" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/></Relationships>"#,
        ).unwrap();
        zw.add(
            "visio/theme/theme1.xml",
            br#"<?xml version="1.0"?><a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="CustomPalette"><a:themeElements><a:clrScheme name="CustomPalette"><a:dk1><a:srgbClr val="112233"/></a:dk1><a:lt1><a:srgbClr val="FAFBFD"/></a:lt1><a:dk2><a:srgbClr val="334455"/></a:dk2><a:lt2><a:srgbClr val="E5E7EB"/></a:lt2><a:accent1><a:srgbClr val="1D4ED8"/></a:accent1><a:accent2><a:srgbClr val="DC2626"/></a:accent2><a:accent3><a:srgbClr val="059669"/></a:accent3><a:accent4><a:srgbClr val="D97706"/></a:accent4><a:accent5><a:srgbClr val="7C3AED"/></a:accent5><a:accent6><a:srgbClr val="0891B2"/></a:accent6><a:hlink><a:srgbClr val="2563EB"/></a:hlink><a:folHlink><a:srgbClr val="9333EA"/></a:folHlink></a:clrScheme><a:fontScheme name="CustomFonts"><a:majorFont><a:latin typeface="Space Grotesk"/></a:majorFont><a:minorFont><a:latin typeface="IBM Plex Sans"/></a:minorFont></a:fontScheme></a:themeElements></a:theme>"#,
        ).unwrap();
        zw.add(
            "visio/pages/pages.xml",
            br#"<?xml version="1.0"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="1" Name="P1"><Rel r:id="rId1"/></Page></Pages>"#,
        ).unwrap();
        zw.add(
            "visio/pages/_rels/pages.xml.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#,
        ).unwrap();
        zw.add(
            "visio/pages/page1.xml",
            br##"<?xml version="1.0"?><PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes>
                <Shape ID="1" Name="FillLineFont">
                    <Cell N="FillPattern" V="1"/>
                    <Cell N="FillForegnd" V="0" F="THEMEGUARD(THEMEVAL(&quot;FillColor&quot;,0))"/>
                    <Cell N="FillBkgnd" V="1" F="THEMEVAL(&quot;BackgroundColor&quot;)"/>
                    <Cell N="LineColor" V="0" F="THEMEVAL(&quot;LineColor&quot;,0)"/>
                    <Section N="Character"><Row IX="0"><Cell N="Font" V="0" F="THEMEVAL(&quot;MajorFont&quot;)"/><Cell N="Color" V="0" F="THEMEGUARD(THEMEVAL(&quot;FontColor&quot;))"/></Row></Section>
                    <Text>Themed</Text>
                </Shape>
                <Shape ID="2" Name="Accent4Shape">
                    <Cell N="FillPattern" V="1"/>
                    <Cell N="FillForegnd" V="#000000" F="THEMEVAL(&quot;AccentColor4&quot;)"/>
                    <Cell N="LineColor" V="#000000" F="THEMEGUARD(THEMEVAL(&quot;AccentColor6&quot;))"/>
                </Shape>
            </Shapes></PageContents>"##,
        ).unwrap();
        let bytes = zw.finish().unwrap();

        let (doc, _) = read(&bytes).expect("read themed vsdx");
        assert_eq!(doc.theme.name, "CustomPalette");
        assert_eq!(doc.theme.major_font, "Space Grotesk");
        assert_eq!(doc.theme.minor_font, "IBM Plex Sans");
        // StyleSheet parsed AFTER theme must also resolve AccentColor2 -> 0xDC2626.
        let ss1 = doc.style_sheet(1).expect("ss 1");
        assert_eq!(ss1.style.fill, Some(Fill::Solid(Color::rgb(0xDC, 0x26, 0x26))));
        assert_eq!(ss1.style.stroke.as_ref().and_then(|s| s.color), Some(Color::rgb(0x33, 0x44, 0x55)));

        let s1 = doc.pages[0].shape(1).expect("shape 1");
        assert_eq!(s1.style.fill, Some(Fill::Solid(Color::rgb(0x1D, 0x4E, 0xD8))));
        assert_eq!(s1.style.stroke.as_ref().and_then(|s| s.color), Some(Color::rgb(0x33, 0x44, 0x55)));
        assert_eq!(s1.text.char_styles[0].color, Color::rgb(0x11, 0x22, 0x33));
        assert_eq!(s1.text.char_styles[0].font, "Space Grotesk");
        // Original formula preserved verbatim on cell.
        assert_eq!(
            s1.cells.get("FillForegnd").and_then(|c| c.formula.as_deref()),
            Some("THEMEGUARD(THEMEVAL(\"FillColor\",0))")
        );

        let s2 = doc.pages[0].shape(2).expect("shape 2");
        assert_eq!(s2.style.fill, Some(Fill::Solid(Color::rgb(0xD9, 0x77, 0x06))));
        assert_eq!(s2.style.stroke.as_ref().and_then(|s| s.color), Some(Color::rgb(0x08, 0x91, 0xB2)));
    }

    #[test]
    fn vsdx_connector_walkglue_par_pnt_and_control_waypoints() {
        let mut zw = ZipWriter::new(Vec::new());
        zw.add(
            "_rels/.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#,
        ).unwrap();
        zw.add(
            "visio/document.xml",
            br#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#,
        ).unwrap();
        zw.add(
            "visio/_rels/document.xml.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/></Relationships>"#,
        ).unwrap();
        zw.add(
            "visio/pages/pages.xml",
            br#"<?xml version="1.0"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="1" Name="P1"><Rel r:id="rId1"/></Page></Pages>"#,
        ).unwrap();
        zw.add(
            "visio/pages/_rels/pages.xml.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#,
        ).unwrap();
        zw.add(
            "visio/pages/page1.xml",
            br#"<?xml version="1.0"?><PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes>
                <Shape ID="1" Name="A"><Cell N="PinX" V="2"/><Cell N="PinY" V="5"/><Cell N="Width" V="2"/><Cell N="Height" V="1"/>
                    <Section N="Connection"><Row IX="0"><Cell N="X" V="2"/><Cell N="Y" V="0.5"/></Row></Section>
                </Shape>
                <Shape ID="2" Name="B"><Cell N="PinX" V="8"/><Cell N="PinY" V="5"/><Cell N="Width" V="2"/><Cell N="Height" V="1"/></Shape>
                <Shape ID="3" Name="DynConn">
                    <Cell N="BeginX" V="3" U="IN" F="PAR(PNT(Sheet.1!Connections.X1,Sheet.1!Connections.Y1))"/>
                    <Cell N="BeginY" V="5" U="IN" F="PAR(PNT(Sheet.1!Connections.X1,Sheet.1!Connections.Y1))"/>
                    <Cell N="EndX" V="7" U="IN" F="_WALKGLUE(EndTrigger,BegTrigger,WalkPreference)"/>
                    <Cell N="EndY" V="5" U="IN" F="_WALKGLUE(EndTrigger,BegTrigger,WalkPreference)"/>
                    <Cell N="EndTrigger" V="2" F="_XFTRIGGER(Sheet.2!EventXFMod)"/>
                    <Cell N="ObjType" V="2"/>
                    <Section N="Control">
                        <Row N="TextPosition"><Cell N="X" V="2"/><Cell N="Y" V="0.2"/></Row>
                        <Row N="Waypoint1"><Cell N="X" V="2.0"/><Cell N="Y" V="1.5"/></Row>
                    </Section>
                </Shape>
            </Shapes></PageContents>"#,
        ).unwrap();
        let bytes = zw.finish().unwrap();

        let (doc, _) = read(&bytes).expect("read connector formulas");
        let p = &doc.pages[0];
        // Both static PAR(PNT(...)) Begin connect and dynamic _WALKGLUE+EndTrigger End connect inferred!
        let begin_c = p.connects.iter().find(|c| c.from_sheet == 3 && c.from_part == FROM_PART_BEGIN).expect("begin connect");
        assert_eq!(begin_c.to_sheet, 1);
        assert_eq!(begin_c.to_part, TO_PART_CONNECTION_BASE); // IX=0 on shape 1
        let end_c = p.connects.iter().find(|c| c.from_sheet == 3 && c.from_part == FROM_PART_END).expect("end connect");
        assert_eq!(end_c.to_sheet, 2);
        assert_eq!(end_c.to_part, TO_PART_WHOLE_SHAPE);

        let conn = p.shape(3).expect("connector 3");
        // Waypoint1 (local (2.0, 1.5) from Begin=(3,5), horizontal len=4 -> page (5.0, 6.5)) captured; TextPosition skipped.
        let wps = officina_diagram::routing::manual_waypoints(conn);
        assert_eq!(wps.len(), 1);
        assert!((wps[0].0 - 5.0).abs() < 1e-4 && (wps[0].1 - 6.5).abs() < 1e-4, "wps={wps:?}");
        // Untouched F/U preserved on round-trip!
        let rt_bytes = write(&doc, Vec::new()).expect("write vsdx");
        let (rt, _) = read(&rt_bytes).expect("read rt vsdx");
        let rt_conn = rt.pages[0].shape(3).expect("rt conn 3");
        assert_eq!(
            rt_conn.cells.get("BeginX").and_then(|c| c.formula.as_deref()),
            Some("PAR(PNT(Sheet.1!Connections.X1,Sheet.1!Connections.Y1))")
        );
        assert_eq!(
            rt_conn.cells.get("EndX").and_then(|c| c.formula.as_deref()),
            Some("_WALKGLUE(EndTrigger,BegTrigger,WalkPreference)")
        );
        assert_eq!(
            rt_conn.cells.get("EndTrigger").and_then(|c| c.formula.as_deref()),
            Some("_XFTRIGGER(Sheet.2!EventXFMod)")
        );
    }

    #[test]
    fn vsdx_quickstyle_theme_matrix_resolves_indices_variants_and_preserves_cells() {
        let mut zw = ZipWriter::new(Vec::new());
        zw.add(
            "_rels/.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#,
        ).unwrap();
        zw.add(
            "visio/document.xml",
            br#"<?xml version="1.0"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#,
        ).unwrap();
        zw.add(
            "visio/_rels/document.xml.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="theme/theme1.xml"/><Relationship Id="rId2" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/></Relationships>"#,
        ).unwrap();
        // Custom DrawingML clrScheme:
        // dk1=102030, lt1=F0F2F4, dk2=203040, lt2=D0D4D8,
        // accent1=2060C0, accent2=C04020, accent3=20A060, accent4=C08000, accent5=8040C0, accent6=0080A0
        zw.add(
            "visio/theme/theme1.xml",
            br#"<?xml version="1.0"?><a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="MatrixTheme"><a:themeElements><a:clrScheme name="MatrixTheme"><a:dk1><a:srgbClr val="102030"/></a:dk1><a:lt1><a:srgbClr val="F0F2F4"/></a:lt1><a:dk2><a:srgbClr val="203040"/></a:dk2><a:lt2><a:srgbClr val="D0D4D8"/></a:lt2><a:accent1><a:srgbClr val="2060C0"/></a:accent1><a:accent2><a:srgbClr val="C04020"/></a:accent2><a:accent3><a:srgbClr val="20A060"/></a:accent3><a:accent4><a:srgbClr val="C08000"/></a:accent4><a:accent5><a:srgbClr val="8040C0"/></a:accent5><a:accent6><a:srgbClr val="0080A0"/></a:accent6><a:hlink><a:srgbClr val="0000FF"/></a:hlink><a:folHlink><a:srgbClr val="800080"/></a:folHlink></a:clrScheme></a:themeElements></a:theme>"#,
        ).unwrap();
        zw.add(
            "visio/pages/pages.xml",
            br#"<?xml version="1.0"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="1" Name="P1"><Rel r:id="rId1"/></Page></Pages>"#,
        ).unwrap();
        zw.add(
            "visio/pages/_rels/pages.xml.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#,
        ).unwrap();
        zw.add(
            "visio/pages/page1.xml",
            br##"<?xml version="1.0"?><PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes>
                <Shape ID="1" Name="MatrixTinted">
                    <Cell N="QuickStyleFillColor" V="2"/>
                    <Cell N="QuickStyleFillMatrix" V="3"/>
                    <Cell N="QuickStyleLineColor" V="1"/>
                    <Cell N="QuickStyleLineMatrix" V="3"/>
                    <Cell N="QuickStyleFontColor" V="101"/>
                    <Cell N="QuickStyleShadowColor" V="103"/>
                    <Cell N="FillPattern" V="1"/>
                    <Cell N="FillForegnd" V="0" F="THEMEGUARD(THEMEVAL(&quot;FillColor&quot;))"/>
                    <Cell N="LineColor" V="0" F="THEMEGUARD(THEMEVAL(&quot;LineColor&quot;))"/>
                    <Cell N="ShdwPattern" V="1"/>
                    <Cell N="ShdwForegnd" V="0" F="THEMEVAL(&quot;ShadowColor&quot;)"/>
                    <Text>Matrix</Text>
                </Shape>
                <Shape ID="2" Name="QuickStyleInherited">
                    <Cell N="QuickStyleFillColor" V="106"/>
                    <Cell N="QuickStyleFillMatrix" V="5"/>
                    <Cell N="QuickStyleLineColor" V="0"/>
                    <Cell N="QuickStyleFontColor" V="7"/>
                    <Cell N="FillForegnd" V="#000000" F="Inh"/>
                    <Section N="Character"><Row IX="0"><Cell N="Color" V="0" F="Inh"/></Row></Section>
                    <Text>Inherited</Text>
                </Shape>
                <Shape ID="3" Name="ExplicitOverridesQuickStyle">
                    <Cell N="QuickStyleFillColor" V="2"/>
                    <Cell N="QuickStyleFillMatrix" V="4"/>
                    <Cell N="FillPattern" V="1"/>
                    <Cell N="FillForegnd" V="#112233"/>
                    <Cell N="LineColor" V="#445566"/>
                </Shape>
            </Shapes></PageContents>"##,
        ).unwrap();
        let bytes = zw.finish().unwrap();

        let (doc, _) = read(&bytes).expect("read quickstyle vsdx");
        // Shape 1:
        // QuickStyleFillColor=2 -> accent2 (0xC04020), QuickStyleFillMatrix=3 -> tint 0.60:
        // r = 192 + (255-192)*0.6 = 229.8 -> 230 (0xE6)
        // g = 64 + (255-64)*0.6 = 178.6 -> 179 (0xB3)
        // b = 32 + (255-32)*0.6 = 165.8 -> 166 (0xA6)
        let s1 = doc.pages[0].shape(1).expect("shape 1");
        assert_eq!(s1.style.fill, Some(Fill::Solid(Color::rgb(230, 179, 166))));
        // QuickStyleLineColor=1 -> accent1 (0x2060C0), QuickStyleLineMatrix=3 -> shade 0.30 (factor 0.70):
        // r = 32*0.7=22, g = 96*0.7=67, b = 192*0.7=134
        assert_eq!(s1.style.stroke.as_ref().and_then(|s| s.color), Some(Color::rgb(22, 67, 134)));
        // QuickStyleFontColor=101 -> dk1 (0x102030)
        assert_eq!(s1.text.char_styles[0].color, Color::rgb(0x10, 0x20, 0x30));
        // QuickStyleShadowColor=103 -> dk2 (0x203040)
        assert_eq!(s1.style.shadow.map(|sh| sh.color), Some(Color::rgb(0x20, 0x30, 0x40)));
        // Raw QuickStyle cells preserved verbatim!
        assert_eq!(s1.cells.get("QuickStyleFillMatrix").and_then(|c| c.val.as_f64()), Some(3.0));
        assert_eq!(s1.cells.get("QuickStyleShadowColor").and_then(|c| c.val.as_f64()), Some(103.0));

        // Shape 2:
        // QuickStyleFillColor=106 -> accent3 (0x20A060), QuickStyleFillMatrix=5 -> shade 0.25 (factor 0.75):
        // r = 32*0.75=24, g = 160*0.75=120, b = 96*0.75=72
        let s2 = doc.pages[0].shape(2).expect("shape 2");
        assert_eq!(s2.style.fill, Some(Fill::Solid(Color::rgb(24, 120, 72))));
        // QuickStyleLineColor=0 -> dk1 (0x102030)
        assert_eq!(s2.style.stroke.as_ref().and_then(|s| s.color), Some(Color::rgb(0x10, 0x20, 0x30)));
        // QuickStyleFontColor=7 -> lt1 (0xF0F2F4)
        assert_eq!(s2.text.char_styles[0].color, Color::rgb(0xF0, 0xF2, 0xF4));

        // Shape 3: explicit RGB overrides QuickStyle.
        let s3 = doc.pages[0].shape(3).expect("shape 3");
        assert_eq!(s3.style.fill, Some(Fill::Solid(Color::rgb(0x11, 0x22, 0x33))));
        assert_eq!(s3.style.stroke.as_ref().and_then(|s| s.color), Some(Color::rgb(0x44, 0x55, 0x66)));

        // Round-trip .vsdx preserves raw QuickStyle cells and THEMEGUARD formulas verbatim!
        let rt_bytes = write(&doc, Vec::new()).expect("write rt vsdx");
        let (rt, _) = read(&rt_bytes).expect("read rt vsdx");
        let rt_s1 = rt.pages[0].shape(1).expect("rt shape 1");
        assert_eq!(rt_s1.cells.get("QuickStyleFillColor").and_then(|c| c.val.as_f64()), Some(2.0));
        assert_eq!(rt_s1.cells.get("QuickStyleFillMatrix").and_then(|c| c.val.as_f64()), Some(3.0));
        assert_eq!(rt_s1.cells.get("QuickStyleLineMatrix").and_then(|c| c.val.as_f64()), Some(3.0));
        assert_eq!(
            rt_s1.cells.get("FillForegnd").and_then(|c| c.formula.as_deref()),
            Some("THEMEGUARD(THEMEVAL(\"FillColor\"))")
        );
    }

    #[test]
    fn guide_shapes_round_trip_and_hostile_bounds() {
        // 1. Model -> .vsdx -> Model lossless round-trip for horizontal & vertical guides.
        let mut doc = Diagram::new();
        let mut page = Page::new(1, "Guides");
        page.width_in = 11.0;
        page.height_in = 8.5;
        let box_s = Shape::new_rect(1, 2.0, 2.0, 2.0, 1.0);
        page.add_shape(box_s);
        page.guides.push(Guide { id: 10, axis: GuideAxis::Horizontal, pos_in: 4.25 });
        page.guides.push(Guide { id: 11, axis: GuideAxis::Vertical, pos_in: 3.5 });
        page.guides.push(Guide { id: 1, axis: GuideAxis::Horizontal, pos_in: 1.75 }); // collides with shape ID 1 -> auto-reassigned on write
        doc.pages = vec![page];

        let vsdx_bytes = write(&doc, Vec::new()).expect("write vsdx with guides");
        let (rt, _) = read(&vsdx_bytes).expect("read vsdx with guides");
        assert_eq!(rt.pages[0].shapes.len(), 1, "guides must not double-emit as visible shapes");
        assert_eq!(rt.pages[0].top_level.len(), 1);
        assert_eq!(rt.pages[0].guides.len(), 3);
        assert_eq!(rt.pages[0].guides[0].axis, GuideAxis::Horizontal);
        assert!((rt.pages[0].guides[0].pos_in - 4.25).abs() < 1e-6);
        assert_eq!(rt.pages[0].guides[1].axis, GuideAxis::Vertical);
        assert!((rt.pages[0].guides[1].pos_in - 3.5).abs() < 1e-6);
        assert_eq!(rt.pages[0].guides[2].axis, GuideAxis::Horizontal);
        assert!((rt.pages[0].guides[2].pos_in - 1.75).abs() < 1e-6);

        // 2. Angle-only + PinX/PinY-only Guide shapes (as emitted by Visio).
        let build_pkg = |shapes_xml: &str| -> Vec<u8> {
            let mut zw = crate::zip::ZipWriter::new(Vec::new());
            zw.add_stored(
                "[Content_Types].xml",
                br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/visio/document.xml" ContentType="application/vnd.ms-visio.drawing.main+xml"/><Override PartName="/visio/pages/pages.xml" ContentType="application/vnd.ms-visio.pages+xml"/><Override PartName="/visio/pages/page1.xml" ContentType="application/vnd.ms-visio.page+xml"/></Types>"#,
            ).unwrap();
            zw.add_stored(
                "_rels/.rels",
                br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#,
            ).unwrap();
            zw.add_stored(
                "visio/document.xml",
                br#"<?xml version="1.0" encoding="UTF-8"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#,
            ).unwrap();
            zw.add_stored(
                "visio/_rels/document.xml.rels",
                br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/></Relationships>"#,
            ).unwrap();
            zw.add_stored(
                "visio/pages/pages.xml",
                br#"<?xml version="1.0" encoding="UTF-8"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="1" Name="P1"><Rel r:id="rId1"/></Page></Pages>"#,
            ).unwrap();
            zw.add_stored(
                "visio/pages/_rels/pages.xml.rels",
                br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#,
            ).unwrap();
            let page_xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes>{shapes_xml}</Shapes></PageContents>"#
            );
            zw.add_stored("visio/pages/page1.xml", page_xml.as_bytes()).unwrap();
            zw.finish().unwrap()
        };

        let visio_guides = build_pkg(
            r#"<Shape ID="5" Type="Guide"><Cell N="PinX" V="2.75" U="IN"/><Cell N="PinY" V="4.0" U="IN"/><Cell N="Angle" V="1.5707963267948966" U="RAD"/></Shape>
               <Shape ID="6" Type="Guide"><Cell N="PinX" V="5.0" U="IN"/><Cell N="PinY" V="6.25" U="IN"/><Cell N="Angle" V="0" U="RAD"/></Shape>"#,
        );
        let (parsed, _) = read(&visio_guides).expect("read angle-based guides");
        assert!(parsed.pages[0].shapes.is_empty());
        assert_eq!(parsed.pages[0].guides.len(), 2);
        assert_eq!(parsed.pages[0].guides[0], Guide { id: 5, axis: GuideAxis::Vertical, pos_in: 2.75 });
        assert_eq!(parsed.pages[0].guides[1], Guide { id: 6, axis: GuideAxis::Horizontal, pos_in: 6.25 });

        // 3. Hostile NaN / Inf guide coordinates rejected cleanly.
        let nan_pkg = build_pkg(
            r#"<Shape ID="1" Type="Guide"><Cell N="PinX" V="NaN" U="IN"/><Cell N="Angle" V="1.5707963267948966"/></Shape>"#,
        );
        assert!(read(&nan_pkg).is_err(), "NaN guide coordinate must be rejected");

        let inf_pkg = build_pkg(
            r#"<Shape ID="1" Type="Guide"><Cell N="BeginX" V="0"/><Cell N="BeginY" V="Inf"/><Cell N="EndX" V="11"/><Cell N="EndY" V="Inf"/></Shape>"#,
        );
        assert!(read(&inf_pkg).is_err(), "Inf guide coordinate must be rejected");

        // 4. Hostile > MAX_GUIDES_PER_PAGE bomb rejected cleanly.
        let mut bomb = String::new();
        for i in 1..=(MAX_GUIDES_PER_PAGE + 1) {
            bomb.push_str(&format!(
                r#"<Shape ID="{i}" Type="Guide"><Cell N="PinY" V="1.0"/><Cell N="Angle" V="0"/></Shape>"#
            ));
        }
        let bomb_pkg = build_pkg(&bomb);
        assert!(matches!(read(&bomb_pkg), Err(VsdxError::Limit(_))), "> MAX_GUIDES_PER_PAGE must be rejected");
    }

    #[test]
    fn vsdx_rich_text_bullets_and_hostile_cp_pp_indices() {
        let mut doc = Diagram::new();
        let mut s = Shape::new_rect(1, 2.0, 3.0, 4.0, 2.0);
        s.name = "RichBullets".into();
        s.text = ShapeText {
            runs: vec![
                TextRun { text: "Summary\n".into(), char_ix: 0, para_ix: 0, field_ix: None },
                TextRun { text: "• Bold ".into(), char_ix: 1, para_ix: 1, field_ix: None },
                TextRun { text: "Italic\n".into(), char_ix: 2, para_ix: 1, field_ix: None },
                TextRun { text: "• Underlined".into(), char_ix: 3, para_ix: 1, field_ix: None },
            ],
            char_styles: vec![
                CharStyle { ix: 0, font: "Inter".into(), size_pt: 14.0, color: Color::rgb(0x11, 0x22, 0x33), bold: true, ..Default::default() },
                CharStyle { ix: 1, font: "Inter".into(), size_pt: 11.0, color: Color::rgb(0xCC, 0x00, 0x00), bold: true, ..Default::default() },
                CharStyle { ix: 2, font: "Inter".into(), size_pt: 11.0, color: Color::rgb(0x00, 0x44, 0xCC), italic: true, ..Default::default() },
                CharStyle { ix: 3, font: "Inter".into(), size_pt: 10.0, color: Color::rgb(0x00, 0x66, 0x22), underline: true, ..Default::default() },
            ],
            para_styles: vec![
                ParaStyle { ix: 0, align: HAlign::Center, ..Default::default() },
                ParaStyle { ix: 1, align: HAlign::Left, indent_left_in: 0.25, ..Default::default() },
            ],
            tabs: Vec::new(),
            fields: Vec::new(),
            xform: None,
        };
        doc.pages[0].add_shape(s);

        let b1 = write(&doc, Vec::new()).expect("write vsdx 1");
        let arch1 = Archive::open(&b1).expect("open zip 1");
        let p1_xml = String::from_utf8(arch1.read_name("visio/pages/page1.xml").unwrap().unwrap()).unwrap();
        assert!(p1_xml.contains(r#"<Cell N="Bullet" V="1"/>"#), "missing Bullet cell: {p1_xml}");

        let (rt1, _) = read(&b1).expect("read vsdx 1");
        let rs1 = rt1.pages[0].shape(1).expect("shape 1");
        assert_eq!(rs1.text.plain_string(), "Summary\n• Bold Italic\n• Underlined");
        assert_eq!(rs1.text.char_styles.len(), 4);
        assert!(rs1.text.char_styles[1].bold);
        assert!(rs1.text.char_styles[2].italic);
        assert!(rs1.text.char_styles[3].underline);
        assert_eq!(rs1.text.char_styles[1].color, Color::rgb(0xCC, 0x00, 0x00));
        assert_eq!(rs1.text.para_styles[0].align, HAlign::Center);
        assert_eq!(rs1.text.para_styles[1].align, HAlign::Left);

        let b2 = write(&rt1, Vec::new()).expect("write vsdx 2");
        let (rt2, _) = read(&b2).expect("read vsdx 2");
        let rs2 = rt2.pages[0].shape(1).expect("shape 1 rt2");
        assert_eq!(rs2.text.plain_string(), "Summary\n• Bold Italic\n• Underlined");

        // Hostile out-of-range <cp IX="999999"/> and <pp IX="999999"/> must not panic.
        let mut zw = ZipWriter::new(Vec::new());
        zw.add_stored("[Content_Types].xml", br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/></Types>"#).unwrap();
        zw.add_stored("_rels/.rels", br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#).unwrap();
        zw.add_stored("visio/document.xml", br#"<?xml version="1.0" encoding="UTF-8"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#).unwrap();
        zw.add_stored("visio/_rels/document.xml.rels", br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/></Relationships>"#).unwrap();
        zw.add_stored("visio/pages/pages.xml", br#"<?xml version="1.0" encoding="UTF-8"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="1" Name="P1"><Rel r:id="rId1"/></Page></Pages>"#).unwrap();
        zw.add_stored("visio/pages/_rels/pages.xml.rels", br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#).unwrap();
        zw.add_stored("visio/pages/page1.xml", br#"<?xml version="1.0" encoding="UTF-8"?><PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1"><Section N="Character"><Row IX="0"><Cell N="Style" V="1"/></Row></Section><Section N="Paragraph"><Row IX="0"><Cell N="HorzAlign" V="0"/></Row></Section><Text><pp IX="999999"/><cp IX="999999"/>SafeFallback</Text></Shape></Shapes></PageContents>"#).unwrap();
        let hostile = zw.finish().unwrap();
        let (hdoc, hloaded) = read(&hostile).expect("hostile cp/pp must not fail or panic");
        let hs = hdoc.pages[0].shape(1).expect("hostile shape");
        assert_eq!(hs.text.plain_string(), "SafeFallback");
        assert_eq!(hs.text.runs[0].char_ix, 0);
        assert_eq!(hs.text.runs[0].para_ix, 0);
        assert!(hloaded.report.lines().iter().any(|l| l.starts_with("approximate\t")));
    }

    #[test]
    fn vsdx_master_del_overrides_never_resurrect_geometry_or_properties() {
        let mut zw = ZipWriter::new(Vec::new());
        zw.add_stored("[Content_Types].xml", br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/></Types>"#).unwrap();
        zw.add_stored("_rels/.rels", br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#).unwrap();
        zw.add_stored("visio/document.xml", br#"<?xml version="1.0" encoding="UTF-8"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#).unwrap();
        zw.add_stored("visio/_rels/document.xml.rels", br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/masters" Target="masters/masters.xml"/><Relationship Id="rId2" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/></Relationships>"#).unwrap();
        zw.add_stored("visio/masters/masters.xml", br#"<?xml version="1.0" encoding="UTF-8"?><Masters xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Master ID="1" Name="Card"><Rel r:id="rId1"/></Master></Masters>"#).unwrap();
        zw.add_stored("visio/masters/_rels/masters.xml.rels", br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/master" Target="master1.xml"/></Relationships>"#).unwrap();
        zw.add_stored("visio/masters/master1.xml", br#"<?xml version="1.0" encoding="UTF-8"?><MasterContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1" Name="CardRoot"><Cell N="Width" V="2"/><Cell N="Height" V="1"/><Section N="Geometry" IX="0"><Row T="MoveTo" IX="1"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row><Row T="LineTo" IX="2"><Cell N="X" V="2"/><Cell N="Y" V="0"/></Row><Row T="LineTo" IX="3"><Cell N="X" V="2"/><Cell N="Y" V="1"/></Row><Row T="LineTo" IX="4"><Cell N="X" V="0"/><Cell N="Y" V="1"/></Row><Row T="LineTo" IX="5"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row></Section><Section N="Property"><Row N="Foo"><Cell N="Value" V="FromMaster" U="STR"/></Row><Row N="Keep"><Cell N="Value" V="KeptValue" U="STR"/></Row></Section><Section N="User"><Row N="MasterTag"><Cell N="Value" V="secret" U="STR"/></Row></Section></Shape></Shapes></MasterContents>"#).unwrap();
        zw.add_stored("visio/pages/pages.xml", br#"<?xml version="1.0" encoding="UTF-8"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="1" Name="P1"><Rel r:id="rId1"/></Page></Pages>"#).unwrap();
        zw.add_stored("visio/pages/_rels/pages.xml.rels", br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#).unwrap();
        zw.add_stored("visio/pages/page1.xml", br#"<?xml version="1.0" encoding="UTF-8"?><PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="10" Master="1" Name="DelSec"><Section N="Geometry" IX="0" Del="1"/><Section N="Property"><Row N="Foo" Del="1"/></Section><Section N="User"><Row N="MasterTag" Del="1"/></Section></Shape><Shape ID="11" Master="1" Name="DelRow"><Section N="Geometry" IX="0"><Row T="LineTo" IX="3" Del="1"/></Section></Shape></Shapes></PageContents>"#).unwrap();
        let pkg = zw.finish().unwrap();

        let (doc, _) = read(&pkg).expect("read master del pkg");
        let s10 = doc.pages[0].shape(10).expect("shape 10");
        assert!(officina_diagram::shapesheet::resolve_geoms(&doc, s10, None).is_empty(), "Del=1 Geometry section resurrected");
        assert!(!s10.properties.iter().any(|p| p.name == "Foo"), "Del=1 Property Foo resurrected");
        assert!(s10.properties.iter().any(|p| p.name == "Keep" && p.value == "KeptValue"), "non-deleted Master prop Keep missing");
        assert!(officina_diagram::shapesheet::resolve_cell(&doc, s10, "Prop.Foo", None).is_none());
        assert!(officina_diagram::shapesheet::resolve_cell(&doc, s10, "User.MasterTag", None).is_none());

        let s11 = doc.pages[0].shape(11).expect("shape 11");
        let g11 = officina_diagram::shapesheet::resolve_geoms(&doc, s11, None);
        assert_eq!(g11.len(), 1);
        assert_eq!(g11[0].rows.len(), 4, "Row IX=3 Del=1 should leave 4 of 5 master rows");

        // Round-trip through vsdx::write -> vsdx::read must preserve all Del=1 tombstones!
        let rt_bytes = write(&doc, Vec::new()).expect("write rt");
        let (rt, _) = read(&rt_bytes).expect("read rt");
        let rs10 = rt.pages[0].shape(10).expect("rt shape 10");
        assert!(officina_diagram::shapesheet::resolve_geoms(&rt, rs10, None).is_empty());
        assert!(!rs10.properties.iter().any(|p| p.name == "Foo"));
        assert!(rs10.properties.iter().any(|p| p.name == "Keep"));
        assert!(officina_diagram::shapesheet::resolve_cell(&rt, rs10, "User.MasterTag", None).is_none());
    }

    #[test]
    fn verifier_w12_regressions_del_bombs_run_cap_bullet_ctrl_and_prop_redef() {
        // 1. Hostile Del="1" property row bomb (> MAX_PROPS_PER_SHAPE) rejected cleanly.
        let mut prop_bomb = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?><PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1"><Section N="Property">"#,
        );
        for i in 0..=(MAX_PROPS_PER_SHAPE) {
            prop_bomb.push_str(&format!(r#"<Row N="P{i}" Del="1"/>"#));
        }
        prop_bomb.push_str("</Section></Shape></Shapes></PageContents>");
        let mut zw = ZipWriter::new(Vec::new());
        zw.add_stored("[Content_Types].xml", br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/></Types>"#).unwrap();
        zw.add_stored("_rels/.rels", br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#).unwrap();
        zw.add_stored("visio/document.xml", br#"<?xml version="1.0" encoding="UTF-8"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#).unwrap();
        zw.add_stored("visio/_rels/document.xml.rels", br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/></Relationships>"#).unwrap();
        zw.add_stored("visio/pages/pages.xml", br#"<?xml version="1.0" encoding="UTF-8"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="1" Name="P1"><Rel r:id="rId1"/></Page></Pages>"#).unwrap();
        zw.add_stored("visio/pages/_rels/pages.xml.rels", br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#).unwrap();
        zw.add_stored("visio/pages/page1.xml", prop_bomb.as_bytes()).unwrap();
        assert!(matches!(read(&zw.finish().unwrap()), Err(VsdxError::Limit(_))));

        // 2. `apply_para_bullets` never exceeds MAX_TEXT_RUNS (65,536) even when starting with a field run.
        let mut st = ShapeText::default();
        st.runs.push(TextRun { text: "F".into(), char_ix: 0, para_ix: 0, field_ix: Some(0) });
        for _ in 1..65_536 {
            st.runs.push(TextRun { text: "x".into(), char_ix: 0, para_ix: 0, field_ix: None });
        }
        let mut rep = Report::default();
        let bullets = HashMap::from([(0u32, "\u{2022}".to_string())]);
        apply_para_bullets(&mut st, &bullets, &mut rep);
        assert_eq!(st.runs.len(), 65_536);
        assert!(rep.lines().iter().any(|l| l.starts_with("dropped\t")));

        // 3. Control/newline custom bullet char falls back cleanly to Visio bullet code.
        assert_eq!(visio_bullet_str(1, Some("\x07")).as_deref(), Some("\u{2022}"));
        assert_eq!(visio_bullet_str(2, Some("\n")).as_deref(), Some("\u{25E6}"));

        // 4. Re-defining a previously Del="1" property clears the stale Prop.<name> tombstone.
        let redef_page = br#"<?xml version="1.0" encoding="UTF-8"?><PageContents xmlns="http://schemas.microsoft.com/office/visio/2012/main"><Shapes><Shape ID="1"><Section N="Property"><Row N="Foo" Del="1"/><Row N="Foo"><Cell N="Value" V="Restored" U="STR"/></Row></Section></Shape></Shapes></PageContents>"#;
        let mut zw2 = ZipWriter::new(Vec::new());
        zw2.add_stored("[Content_Types].xml", br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/></Types>"#).unwrap();
        zw2.add_stored("_rels/.rels", br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/></Relationships>"#).unwrap();
        zw2.add_stored("visio/document.xml", br#"<?xml version="1.0" encoding="UTF-8"?><VisioDocument xmlns="http://schemas.microsoft.com/office/visio/2012/main"/>"#).unwrap();
        zw2.add_stored("visio/_rels/document.xml.rels", br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/></Relationships>"#).unwrap();
        zw2.add_stored("visio/pages/pages.xml", br#"<?xml version="1.0" encoding="UTF-8"?><Pages xmlns="http://schemas.microsoft.com/office/visio/2012/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><Page ID="1" Name="P1"><Rel r:id="rId1"/></Page></Pages>"#).unwrap();
        zw2.add_stored("visio/pages/_rels/pages.xml.rels", br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/></Relationships>"#).unwrap();
        zw2.add_stored("visio/pages/page1.xml", redef_page).unwrap();
        let (rdoc, _) = read(&zw2.finish().unwrap()).expect("read redef");
        let rs = rdoc.pages[0].shape(1).expect("shape 1");
        assert!(rs.properties.iter().any(|p| p.name == "Foo" && p.value == "Restored"));
        assert!(!rs.cells.contains_key("Prop.Foo"), "stale Prop.Foo tombstone must be cleared");
    }
}
