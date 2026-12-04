//! `[MS-VSDX]` writer (`.vsdx`, `.vssx`, `.vstx`, `.vsdm`, `.vssm`, `.vstm`).
//!
//! Runs in-process over a validated `officina_diagram::Diagram` or `Stencil`
//! using `ZipWriter` + `xml::esc` with **zero** XML or image parser
//! dependencies (compiles cleanly with `--no-default-features`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{self, Write};

use officina_diagram::geom::{self, PathStep};
use officina_diagram::model::*;
use officina_diagram::units::{Unit, PT_PER_IN};

use super::*;
use crate::opc;
use crate::xml::esc;
use crate::zip::ZipWriter;

const XML_HEAD: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n";

/// Writes `doc` as a `.vsdx` package (or `.vsdm` if you use [`write_kind`]).
pub fn write<W: Write>(doc: &Diagram, out: W) -> io::Result<W> {
    write_kind(doc, VsdxKind::Vsdx, out)
}

/// Writes `doc` as a Visio OPC package of the requested [`VsdxKind`].
///
/// When `kind.is_macro_enabled()` is `true`, preserved inert VBA parts in
/// `doc.opaque_parts` are re-emitted byte-for-byte with proper relationships
/// and `[Content_Types].xml` entries. When `false`, VBA parts are omitted.
pub fn write_kind<W: Write>(doc: &Diagram, kind: VsdxKind, out: W) -> io::Result<W> {
    let mut w = PkgWriter::new(doc, kind);
    w.emit_diagram(out)
}

/// Writes `stencil` as a `.vssx` stencil package.
pub fn write_stencil<W: Write>(stencil: &Stencil, out: W) -> io::Result<W> {
    write_stencil_kind(stencil, VsdxKind::Vssx, out)
}

/// Writes `stencil` as a Visio stencil package (`.vssx` or `.vssm`).
pub fn write_stencil_kind<W: Write>(stencil: &Stencil, kind: VsdxKind, out: W) -> io::Result<W> {
    let doc = Diagram {
        title: stencil.name.clone(),
        theme: stencil.theme.clone(),
        palette: default_visio_palette(),
        face_names: vec![stencil.theme.major_font.clone(), stencil.theme.minor_font.clone()],
        style_sheets: Vec::new(),
        masters: stencil.masters.clone(),
        pages: Vec::new(),
        media: stencil.media.clone(),
        opaque_parts: Vec::new(),
        doc_cells: BTreeMap::new(),
        next_id: 1,
        comment_authors: Vec::new(),
        comments: Vec::new(),
    };
    let mut w = PkgWriter::new(&doc, kind);
    w.emit_diagram(out)
}

#[derive(Default)]
struct RelsBuilder {
    items: Vec<(String, String, String, bool)>,
}

impl RelsBuilder {
    fn add(&mut self, rel_type: &str, target: &str) -> String {
        if let Some((id, _, _, _)) = self.items.iter().find(|(_, rt, t, ext)| !*ext && rt == rel_type && t == target) {
            return id.clone();
        }
        let id = format!("rId{}", self.items.len() + 1);
        self.items.push((id.clone(), rel_type.into(), target.into(), false));
        id
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn to_xml(&self) -> String {
        let mut s = format!("{XML_HEAD}<Relationships xmlns=\"{NS_PKG_REL}\">");
        for (id, rt, target, ext) in &self.items {
            let mode = if *ext { " TargetMode=\"External\"" } else { "" };
            let _ = write!(
                s,
                "<Relationship Id=\"{}\" Type=\"{}\" Target=\"{}\"{mode}/>",
                esc(id),
                esc(rt),
                esc(target)
            );
        }
        s.push_str("</Relationships>");
        s
    }
}

struct PkgWriter<'d> {
    doc: &'d Diagram,
    kind: VsdxKind,
    faces: Vec<String>,
    face_index: HashMap<String, usize>,
    media_paths: HashMap<MediaId, String>,
    media_files: Vec<(String, &'d [u8])>,
    media_exts: BTreeSet<&'static str>,
    overrides: Vec<(String, String)>,
    written_paths: HashSet<String>,
}

impl<'d> PkgWriter<'d> {
    fn new(doc: &'d Diagram, kind: VsdxKind) -> Self {
        let mut faces = Vec::new();
        let mut face_index = HashMap::new();
        let mut push_face = |name: &str| {
            if !name.is_empty() && !face_index.contains_key(name) {
                let id = faces.len() + 1;
                faces.push(name.to_string());
                face_index.insert(name.to_string(), id);
            }
        };
        for f in &doc.face_names {
            push_face(f);
        }
        push_face(&doc.theme.major_font);
        push_face(&doc.theme.minor_font);
        for p in &doc.pages {
            for s in &p.shapes {
                for cs in &s.text.char_styles {
                    push_face(&cs.font);
                }
            }
        }
        for m in &doc.masters {
            for s in &m.shapes {
                for cs in &s.text.char_styles {
                    push_face(&cs.font);
                }
            }
        }
        drop(push_face);
        if faces.is_empty() {
            faces.push("IBM Plex Sans".to_string());
            face_index.insert("IBM Plex Sans".to_string(), 1);
        }
        PkgWriter {
            doc,
            kind,
            faces,
            face_index,
            media_paths: HashMap::new(),
            media_files: Vec::new(),
            media_exts: BTreeSet::new(),
            overrides: Vec::new(),
            written_paths: HashSet::new(),
        }
    }

    fn face_id(&self, name: &str) -> usize {
        self.face_index.get(name).copied().unwrap_or(1)
    }

    fn register_media(&mut self, id: MediaId) -> Option<String> {
        if let Some(p) = self.media_paths.get(&id) {
            return Some(p.clone());
        }
        let item = self.doc.media(id)?;
        let ext = ext_of_mime(&item.mime);
        let path = format!("visio/media/media{}.{ext}", self.media_files.len() + 1);
        self.media_exts.insert(ext);
        self.media_files.push((path.clone(), &item.bytes));
        self.media_paths.insert(id, path.clone());
        Some(path)
    }

    fn add_part<W: Write>(&mut self, zw: &mut ZipWriter<W>, path: &str, data: &[u8]) -> io::Result<()> {
        self.written_paths.insert(path.to_ascii_lowercase());
        zw.add(path, data)
    }

    fn emit_diagram<W: Write>(&mut self, out: W) -> io::Result<W> {
        let mut zw = ZipWriter::new(out);

        // Collect validated opaque parts eligible for re-emission.
        let mut opaque_to_emit: Vec<&OpaquePart> = Vec::new();
        for part in &self.doc.opaque_parts {
            if !opc::path_ok(&part.path) {
                continue;
            }
            if !self.kind.is_macro_enabled() && is_vba_part(&part.path, &part.content_type) {
                continue;
            }
            opaque_to_emit.push(part);
        }

        // Package root relationships (`_rels/.rels`).
        let mut pkg_rels = RelsBuilder::default();
        pkg_rels.add(REL_DOCUMENT, "visio/document.xml");
        pkg_rels.add(REL_CORE_PROPS, "docProps/core.xml");
        for part in &opaque_to_emit {
            let lower = part.path.to_ascii_lowercase();
            if lower == "docprops/app.xml" {
                pkg_rels.add(
                    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/extended-properties",
                    &part.path,
                );
            } else if lower == "docprops/custom.xml" {
                pkg_rels.add(
                    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/custom-properties",
                    &part.path,
                );
            }
        }
        self.add_part(&mut zw, "_rels/.rels", pkg_rels.to_xml().as_bytes())?;

        // Core properties (`docProps/core.xml`).
        let core_xml = format!(
            "{XML_HEAD}<cp:coreProperties xmlns:cp=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\"><dc:title>{}</dc:title></cp:coreProperties>",
            esc(&self.doc.title)
        );
        self.add_part(&mut zw, "docProps/core.xml", core_xml.as_bytes())?;
        self.overrides.push(("/docProps/core.xml".into(), CT_CORE_PROPS.into()));

        // Document relationships (`visio/_rels/document.xml.rels`).
        let mut doc_rels = RelsBuilder::default();

        // Theme (`visio/theme/theme1.xml`) whenever the document carries palette colors or fonts.
        if has_theme_content(&self.doc.theme) {
            let theme_xml = build_theme_xml(&self.doc.theme);
            self.add_part(&mut zw, "visio/theme/theme1.xml", theme_xml.as_bytes())?;
            self.overrides.push(("/visio/theme/theme1.xml".into(), CT_THEME.into()));
            doc_rels.add(REL_THEME, "theme/theme1.xml");
        }

        // Masters (`visio/masters/masters.xml` + `masterN.xml`).
        if !self.doc.masters.is_empty() {
            doc_rels.add(REL_MASTERS, "masters/masters.xml");
            self.emit_masters(&mut zw)?;
        }

        // Pages (`visio/pages/pages.xml` + `pageN.xml`).
        if !self.doc.pages.is_empty() || !self.kind.is_stencil() {
            doc_rels.add(REL_PAGES, "pages/pages.xml");
            self.emit_pages(&mut zw)?;
        }

        // Review comments (`visio/comments.xml`) when structured authors or comments exist.
        if !self.doc.comment_authors.is_empty() || !self.doc.comments.is_empty() {
            let comments_xml = self.build_comments_xml();
            self.add_part(&mut zw, "visio/comments.xml", comments_xml.as_bytes())?;
            self.overrides
                .push(("/visio/comments.xml".into(), CT_COMMENTS.into()));
            doc_rels.add(REL_COMMENTS, "comments.xml");
        }

        // Wire document-level relationships for preserved inert parts.
        for part in &opaque_to_emit {
            let lower = part.path.to_ascii_lowercase();
            if self.written_paths.contains(&lower) {
                continue;
            }
            if let Some(rel_target) = part.path.strip_prefix("visio/") {
                if lower.ends_with("vbaproject.bin") || part.content_type.eq_ignore_ascii_case(CT_VBA) {
                    doc_rels.add(REL_VBA, rel_target);
                } else if lower == "visio/windows.xml" {
                    doc_rels.add(REL_WINDOWS, rel_target);
                } else if lower == "visio/comments.xml" {
                    doc_rels.add(REL_COMMENTS, rel_target);
                } else if lower == "visio/data/connections.xml" {
                    doc_rels.add(REL_CONNECTIONS, rel_target);
                } else if lower == "visio/data/recordsets.xml" {
                    doc_rels.add(REL_RECORDSETS, rel_target);
                }
            }
        }

        // Main `visio/document.xml`.
        let doc_xml = self.build_document_xml();
        self.add_part(&mut zw, "visio/document.xml", doc_xml.as_bytes())?;
        self.overrides
            .push(("/visio/document.xml".into(), self.kind.main_content_type().into()));
        self.add_part(&mut zw, "visio/_rels/document.xml.rels", doc_rels.to_xml().as_bytes())?;

        // Media files (`visio/media/*`).
        let media_files: Vec<(String, &'d [u8])> = self.media_files.clone();
        for (path, bytes) in media_files {
            self.add_part(&mut zw, &path, bytes)?;
        }

        // Preserved inert opaque parts (byte-for-byte, never clobbering generated parts).
        let mut need_bin_default = false;
        for part in &opaque_to_emit {
            let lower = part.path.to_ascii_lowercase();
            if self.written_paths.contains(&lower) {
                continue;
            }
            self.add_part(&mut zw, &part.path, &part.data)?;
            if lower.ends_with(".bin") {
                need_bin_default = true;
            }
            if !part.content_type.is_empty() && !lower.ends_with(".rels") {
                self.overrides.push((format!("/{}", part.path), part.content_type.clone()));
            }
        }

        // `[Content_Types].xml`.
        let ct_xml = self.build_content_types_xml(need_bin_default);
        zw.add("[Content_Types].xml", ct_xml.as_bytes())?;

        zw.finish()
    }

    fn build_content_types_xml(&self, need_bin_default: bool) -> String {
        let mut s = format!(
            "{XML_HEAD}<Types xmlns=\"{NS_CT}\">\
             <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
             <Default Extension=\"xml\" ContentType=\"application/xml\"/>"
        );
        if need_bin_default {
            s.push_str("<Default Extension=\"bin\" ContentType=\"application/octet-stream\"/>");
        }
        for ext in &self.media_exts {
            if *ext != "xml" && *ext != "rels" && *ext != "bin" {
                let _ = write!(
                    s,
                    "<Default Extension=\"{ext}\" ContentType=\"{}\"/>",
                    mime_of_ext(ext)
                );
            }
        }
        for (part, ct) in &self.overrides {
            let _ = write!(s, "<Override PartName=\"{}\" ContentType=\"{}\"/>", esc(part), esc(ct));
        }
        s.push_str("</Types>");
        s
    }

    fn build_document_xml(&self) -> String {
        let mut s = format!(
            "{XML_HEAD}<VisioDocument xmlns=\"{NS_VISIO_2012}\" xmlns:r=\"{NS_REL}\" xml:space=\"preserve\">"
        );
        // DocumentSettings
        s.push_str("<DocumentSettings/>");

        // Colors
        if !self.doc.palette.is_empty() {
            s.push_str("<Colors>");
            for (ix, &rgb) in self.doc.palette.iter().enumerate() {
                let _ = write!(s, "<ColorEntry IX=\"{ix}\" RGB=\"#{:06X}\"/>", rgb & 0xFF_FFFF);
            }
            s.push_str("</Colors>");
        }

        // FaceNames
        if !self.faces.is_empty() {
            s.push_str("<FaceNames>");
            for (i, name) in self.faces.iter().enumerate() {
                let id = i + 1;
                let _ = write!(s, "<FaceName ID=\"{id}\" Name=\"{}\" NameU=\"{}\"/>", esc(name), esc(name));
            }
            s.push_str("</FaceNames>");
        }

        // StyleSheets
        if !self.doc.style_sheets.is_empty() {
            s.push_str("<StyleSheets>");
            for ss in &self.doc.style_sheets {
                let _ = write!(s, "<StyleSheet ID=\"{}\" Name=\"{}\" NameU=\"{}\"", ss.id, esc(&ss.name), esc(&ss.name));
                if let Some(id) = ss.line_style {
                    let _ = write!(s, " LineStyle=\"{id}\"");
                }
                if let Some(id) = ss.fill_style {
                    let _ = write!(s, " FillStyle=\"{id}\"");
                }
                if let Some(id) = ss.text_style {
                    let _ = write!(s, " TextStyle=\"{id}\"");
                }
                s.push('>');
                let mut emitted = HashSet::new();
                self.emit_style_cells(&ss.style, &ss.cells, &mut emitted, &mut s);
                for (name, cell) in &ss.cells {
                    if !emitted.contains(name.as_str()) {
                        emit_cell(name, cell, &mut s);
                    }
                }
                s.push_str("</StyleSheet>");
            }
            s.push_str("</StyleSheets>");
        }

        // DocumentSheet
        s.push_str("<DocumentSheet NameU=\"TheDoc\">");
        for (name, cell) in &self.doc.doc_cells {
            emit_cell(name, cell, &mut s);
        }
        s.push_str("</DocumentSheet>");
        s.push_str("</VisioDocument>");
        s
    }

    fn build_comments_xml(&self) -> String {
        let mut s = format!(
            "{XML_HEAD}<Comments xmlns=\"{NS_VISIO_2012}\" xml:space=\"preserve\">"
        );
        if !self.doc.comment_authors.is_empty() {
            s.push_str("<Authors>");
            for a in self.doc.comment_authors.iter().take(MAX_COMMENT_AUTHORS) {
                let name = truncate_utf8(&a.name, MAX_NAME_BYTES);
                let initials = truncate_utf8(&a.initials, MAX_NAME_BYTES);
                let _ = write!(
                    s,
                    "<AuthorEntry ID=\"{}\" Name=\"{}\" Initials=\"{}\"/>",
                    a.id,
                    esc(name),
                    esc(initials),
                );
            }
            s.push_str("</Authors>");
        }
        if !self.doc.comments.is_empty() {
            s.push_str("<CommentList>");
            let max_total = MAX_PAGES.saturating_mul(MAX_COMMENTS_PER_PAGE);
            let mut total_emitted = 0usize;
            let mut per_page: HashMap<PageId, usize> = HashMap::new();
            for c in &self.doc.comments {
                if total_emitted >= max_total {
                    break;
                }
                let cnt = per_page.entry(c.page_id).or_insert(0);
                if *cnt >= MAX_COMMENTS_PER_PAGE {
                    continue;
                }
                *cnt += 1;
                total_emitted += 1;
                let x = if c.x_in.is_finite() { c.x_in } else { 0.0 };
                let y = if c.y_in.is_finite() { c.y_in } else { 0.0 };
                let _ = write!(
                    s,
                    "<CommentEntry ID=\"{}\" AuthorID=\"{}\" PageID=\"{}\"",
                    c.id, c.author_id, c.page_id,
                );
                if let Some(sid) = c.shape_id {
                    let _ = write!(s, " ShapeID=\"{sid}\"");
                }
                if !c.date_iso.is_empty() {
                    let date = truncate_utf8(&c.date_iso, MAX_NAME_BYTES);
                    let _ = write!(s, " CreateDate=\"{}\"", esc(date));
                }
                let done = if c.resolved { 1 } else { 0 };
                let text = truncate_utf8(&c.text, MAX_COMMENT_BYTES);
                let _ = write!(
                    s,
                    " Done=\"{done}\" X=\"{x}\" Y=\"{y}\">{}</CommentEntry>",
                    esc(text),
                );
            }
            s.push_str("</CommentList>");
        }
        s.push_str("</Comments>");
        s
    }

    fn emit_masters<W: Write>(&mut self, zw: &mut ZipWriter<W>) -> io::Result<()> {
        let mut masters_xml = format!(
            "{XML_HEAD}<Masters xmlns=\"{NS_VISIO_2012}\" xmlns:r=\"{NS_REL}\" xml:space=\"preserve\">"
        );
        let mut masters_rels = RelsBuilder::default();
        for (idx, m) in self.doc.masters.iter().enumerate() {
            let num = idx + 1;
            let file = format!("master{num}.xml");
            let full_path = format!("visio/masters/{file}");
            let rid = masters_rels.add(REL_MASTER, &file);
            let mtype = match m.master_type {
                MasterType::Normal => 1,
                MasterType::DataGraphic => 2,
                MasterType::Theme => 3,
            };
            let _ = write!(
                masters_xml,
                "<Master ID=\"{}\" Name=\"{}\" NameU=\"{}\" MasterType=\"{mtype}\"",
                m.id,
                esc(&m.name),
                esc(&m.name)
            );
            if !m.unique_id.is_empty() {
                let _ = write!(masters_xml, " UniqueID=\"{}\"", esc(&m.unique_id));
            }
            if !m.prompt.is_empty() {
                let _ = write!(masters_xml, " Prompt=\"{}\"", esc(&m.prompt));
            }
            let _ = write!(masters_xml, "><PageSheet/><Rel r:id=\"{rid}\"/></Master>");

            let mut m_rels = RelsBuilder::default();
            let mut body = format!(
                "{XML_HEAD}<MasterContents xmlns=\"{NS_VISIO_2012}\" xmlns:r=\"{NS_REL}\" xml:space=\"preserve\">"
            );
            if !m.shapes.is_empty() {
                body.push_str("<Shapes>");
                let member_rels = collect_member_relationships(&m.shapes);
                let roots: Vec<ShapeId> = if m.root_shapes.is_empty() {
                    m.shapes.iter().map(|sh| sh.id).collect()
                } else {
                    m.root_shapes.clone()
                };
                for rid_s in roots {
                    if let Some(sh) = m.find_shape(rid_s) {
                        self.emit_shape(sh, &m.shapes, &member_rels, &mut m_rels, &mut body, 0);
                    }
                }
                body.push_str("</Shapes>");
            }
            body.push_str("</MasterContents>");
            self.add_part(zw, &full_path, body.as_bytes())?;
            self.overrides.push((format!("/{full_path}"), CT_MASTER.into()));
            if !m_rels.is_empty() {
                self.add_part(zw, &opc::rels_path(&full_path), m_rels.to_xml().as_bytes())?;
            }
        }
        masters_xml.push_str("</Masters>");
        self.add_part(zw, "visio/masters/masters.xml", masters_xml.as_bytes())?;
        self.overrides.push(("/visio/masters/masters.xml".into(), CT_MASTERS.into()));
        self.add_part(zw, "visio/masters/_rels/masters.xml.rels", masters_rels.to_xml().as_bytes())?;
        Ok(())
    }

    fn emit_pages<W: Write>(&mut self, zw: &mut ZipWriter<W>) -> io::Result<()> {
        let mut pages_xml = format!(
            "{XML_HEAD}<Pages xmlns=\"{NS_VISIO_2012}\" xmlns:r=\"{NS_REL}\" xml:space=\"preserve\">"
        );
        let mut pages_rels = RelsBuilder::default();
        for (idx, p) in self.doc.pages.iter().enumerate() {
            let num = idx + 1;
            let file = format!("page{num}.xml");
            let full_path = format!("visio/pages/{file}");
            let rid = pages_rels.add(REL_PAGE, &file);
            let _ = write!(pages_xml, "<Page ID=\"{}\" Name=\"{}\" NameU=\"{}\"", p.id, esc(&p.name), esc(&p.name));
            if p.is_background {
                pages_xml.push_str(" Background=\"1\"");
            }
            if let Some(bp) = p.back_page {
                let _ = write!(pages_xml, " BackPage=\"{bp}\"");
            }
            pages_xml.push('>');
            self.emit_page_sheet(p, &mut pages_xml);
            let _ = write!(pages_xml, "<Rel r:id=\"{rid}\"/></Page>");

            let mut p_rels = RelsBuilder::default();
            let mut body = format!(
                "{XML_HEAD}<PageContents xmlns=\"{NS_VISIO_2012}\" xmlns:r=\"{NS_REL}\" xml:space=\"preserve\">"
            );
            if !p.shapes.is_empty() || !p.guides.is_empty() {
                body.push_str("<Shapes>");
                let member_rels = collect_member_relationships(&p.shapes);
                let roots: Vec<ShapeId> = if p.top_level.is_empty() {
                    p.shapes.iter().map(|sh| sh.id).collect()
                } else {
                    p.top_level.clone()
                };
                for sid in roots {
                    if let Some(sh) = p.shape(sid) {
                        self.emit_shape(sh, &p.shapes, &member_rels, &mut p_rels, &mut body, 0);
                    }
                }
                self.emit_page_guides(p, &mut body);
                body.push_str("</Shapes>");
            }
            if !p.connects.is_empty() {
                body.push_str("<Connects>");
                for c in &p.connects {
                    let _ = write!(
                        body,
                        "<Connect FromSheet=\"{}\" FromCell=\"{}\" FromPart=\"{}\" ToSheet=\"{}\" ToCell=\"{}\" ToPart=\"{}\"/>",
                        c.from_sheet,
                        esc(&c.from_cell),
                        c.from_part,
                        c.to_sheet,
                        esc(&c.to_cell),
                        c.to_part
                    );
                }
                body.push_str("</Connects>");
            }
            body.push_str("</PageContents>");
            self.add_part(zw, &full_path, body.as_bytes())?;
            self.overrides.push((format!("/{full_path}"), CT_PAGE.into()));
            if !p_rels.is_empty() {
                self.add_part(zw, &opc::rels_path(&full_path), p_rels.to_xml().as_bytes())?;
            }
        }
        pages_xml.push_str("</Pages>");
        self.add_part(zw, "visio/pages/pages.xml", pages_xml.as_bytes())?;
        self.overrides.push(("/visio/pages/pages.xml".into(), CT_PAGES.into()));
        self.add_part(zw, "visio/pages/_rels/pages.xml.rels", pages_rels.to_xml().as_bytes())?;
        Ok(())
    }

    fn emit_page_sheet(&self, p: &Page, out: &mut String) {
        out.push_str("<PageSheet NameU=\"ThePage\">");
        let mut emitted = HashSet::new();
        let mut emit_num = |name: &'static str, v: f64, default_u: Unit, out: &mut String| {
            emitted.insert(name);
            emit_num_with_preserved(name, v, default_u, p.cells.get(name), out);
        };
        emit_num("PageWidth", p.width_in, p.unit, out);
        emit_num("PageHeight", p.height_in, p.unit, out);
        emit_num("PageScale", p.page_scale, p.unit, out);
        emit_num("DrawingScale", p.drawing_scale, p.unit, out);
        emit_num("XGridSpacing", p.grid_spacing_in, p.unit, out);
        emit_num("YGridSpacing", p.grid_spacing_in, p.unit, out);
        emit_num("RouteStyle", p.routing.route_style as f64, Unit::Num, out);
        emit_num("ConLineRouteExt", p.routing.route_ext as f64, Unit::Num, out);
        emit_num("LineJumpCode", p.routing.line_jump_code as f64, Unit::Num, out);
        emit_num("LineJumpStyle", p.routing.line_jump_style as f64, Unit::Num, out);
        emit_num("LineJumpFactorX", p.routing.line_jump_factor_x, Unit::Num, out);
        emit_num("LineJumpFactorY", p.routing.line_jump_factor_y, Unit::Num, out);
        emit_num("AvenueSizeX", p.routing.avenue_size_x, Unit::In, out);
        emit_num("AvenueSizeY", p.routing.avenue_size_y, Unit::In, out);
        emit_num("AutoSize", if p.auto_expand { 1.0 } else { 0.0 }, Unit::Bool, out);

        for (name, cell) in &p.cells {
            if !emitted.contains(name.as_str()) {
                emit_cell(name, cell, out);
            }
        }

        if !p.layers.is_empty() {
            out.push_str("<Section N=\"Layer\">");
            for l in &p.layers {
                let _ = write!(out, "<Row IX=\"{}\">", l.id);
                emit_str_cell("Name", &l.name, out);
                if let Some(rgb) = l.color {
                    let _ = write!(out, "<Cell N=\"Color\" V=\"#{:06X}\"/>", rgb & 0xFF_FFFF);
                } else {
                    out.push_str("<Cell N=\"Color\" V=\"255\"/>");
                }
                emit_bool_cell("Visible", l.visible, out);
                emit_bool_cell("Print", l.print, out);
                emit_bool_cell("Active", l.active, out);
                emit_bool_cell("Lock", l.lock, out);
                emit_bool_cell("Snap", l.snap, out);
                emit_bool_cell("Glue", l.glue, out);
                out.push_str("</Row>");
            }
            out.push_str("</Section>");
        }

        for sec in &p.opaque_sections {
            emit_opaque_section(sec, out);
        }
        out.push_str("</PageSheet>");
    }

    fn emit_page_guides(&self, p: &Page, out: &mut String) {
        if p.guides.is_empty() {
            return;
        }
        let mut used_ids: HashSet<u32> = p.shapes.iter().map(|s| s.id).collect();
        let mut next_id = p
            .shapes
            .iter()
            .map(|s| s.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1)
            .max(1);
        let pw = if p.width_in.is_finite() && p.width_in > 0.0 {
            p.width_in
        } else {
            11.0
        };
        let ph = if p.height_in.is_finite() && p.height_in > 0.0 {
            p.height_in
        } else {
            8.5
        };

        for g in p.guides.iter().take(MAX_GUIDES_PER_PAGE) {
            if !g.is_finite() {
                continue;
            }
            let sid = if g.id != 0 && !used_ids.contains(&g.id) {
                g.id
            } else {
                while next_id == 0 || used_ids.contains(&next_id) {
                    next_id = next_id.wrapping_add(1);
                    if next_id == 0 {
                        next_id = 1;
                    }
                }
                let allocated = next_id;
                next_id = next_id.wrapping_add(1);
                allocated
            };
            used_ids.insert(sid);

            let (pin_x, pin_y, width, angle, begin_x, begin_y, end_x, end_y) = match g.axis {
                GuideAxis::Horizontal => (pw * 0.5, g.pos_in, pw, 0.0, 0.0, g.pos_in, pw, g.pos_in),
                GuideAxis::Vertical => (
                    g.pos_in,
                    ph * 0.5,
                    ph,
                    std::f64::consts::FRAC_PI_2,
                    g.pos_in,
                    0.0,
                    g.pos_in,
                    ph,
                ),
            };

            let _ = write!(
                out,
                "<Shape ID=\"{sid}\" Type=\"Guide\" Name=\"Guide.{sid}\" NameU=\"Guide.{sid}\">\
                 <Cell N=\"PinX\" V=\"{}\" U=\"IN\"/>\
                 <Cell N=\"PinY\" V=\"{}\" U=\"IN\"/>\
                 <Cell N=\"Width\" V=\"{}\" U=\"IN\"/>\
                 <Cell N=\"Height\" V=\"0\" U=\"IN\"/>\
                 <Cell N=\"Angle\" V=\"{}\" U=\"RAD\"/>\
                 <Cell N=\"BeginX\" V=\"{}\" U=\"IN\"/>\
                 <Cell N=\"BeginY\" V=\"{}\" U=\"IN\"/>\
                 <Cell N=\"EndX\" V=\"{}\" U=\"IN\"/>\
                 <Cell N=\"EndY\" V=\"{}\" U=\"IN\"/>\
                 <Cell N=\"ObjType\" V=\"4\" U=\"NUM\"/>\
                 <Section N=\"Geometry\" IX=\"0\"><Cell N=\"NoFill\" V=\"1\"/>\
                 <Row T=\"InfiniteLine\" IX=\"1\"><Cell N=\"X\" V=\"0\"/><Cell N=\"Y\" V=\"0\"/><Cell N=\"A\" V=\"1\"/><Cell N=\"B\" V=\"0\"/></Row>\
                 </Section></Shape>",
                fmt_f64(pin_x),
                fmt_f64(pin_y),
                fmt_f64(width),
                fmt_f64(angle),
                fmt_f64(begin_x),
                fmt_f64(begin_y),
                fmt_f64(end_x),
                fmt_f64(end_y),
            );
        }
    }

    fn emit_shape(
        &mut self,
        s: &Shape,
        pool: &[Shape],
        member_rels: &HashMap<ShapeId, String>,
        rels: &mut RelsBuilder,
        out: &mut String,
        depth: usize,
    ) {
        if depth > MAX_GROUP_DEPTH {
            return;
        }
        let kind_str = match s.kind {
            ShapeKind::Shape => "Shape",
            ShapeKind::Group => "Group",
            ShapeKind::Guide => "Guide",
            ShapeKind::Foreign { .. } => "Foreign",
        };
        let _ = write!(
            out,
            "<Shape ID=\"{}\" Type=\"{kind_str}\" Name=\"{}\" NameU=\"{}\"",
            s.id,
            esc(&s.name),
            esc(&s.name)
        );
        if let Some(mid) = s.master_id {
            let _ = write!(out, " Master=\"{mid}\"");
        }
        if let Some(msid) = s.master_shape_id {
            let _ = write!(out, " MasterShape=\"{msid}\"");
        }
        if let Some(ls) = s.style.line_style {
            let _ = write!(out, " LineStyle=\"{ls}\"");
        }
        if let Some(fs) = s.style.fill_style {
            let _ = write!(out, " FillStyle=\"{fs}\"");
        }
        if let Some(ts) = s.style.text_style {
            let _ = write!(out, " TextStyle=\"{ts}\"");
        }
        out.push('>');

        // Direct `<Cell>` children (single-row ShapeSheet sections).
        let mut emitted: HashSet<&'static str> = HashSet::new();
        let mut emit_num = |name: &'static str, v: f64, u: Unit, out: &mut String| {
            emitted.insert(name);
            emit_num_with_preserved(name, v, u, s.cells.get(name), out);
        };

        emit_num("PinX", s.xform.pin_x, Unit::In, out);
        emit_num("PinY", s.xform.pin_y, Unit::In, out);
        emit_num("Width", s.xform.width, Unit::In, out);
        emit_num("Height", s.xform.height, Unit::In, out);
        emit_num("LocPinX", s.xform.loc_pin_x, Unit::In, out);
        emit_num("LocPinY", s.xform.loc_pin_y, Unit::In, out);
        emit_num("Angle", s.xform.angle, Unit::Rad, out);
        emit_num("FlipX", if s.xform.flip_x { 1.0 } else { 0.0 }, Unit::Bool, out);
        emit_num("FlipY", if s.xform.flip_y { 1.0 } else { 0.0 }, Unit::Bool, out);

        if let Some(l1) = &s.line_1d {
            emit_num("BeginX", l1.begin_x, Unit::In, out);
            emit_num("BeginY", l1.begin_y, Unit::In, out);
            emit_num("EndX", l1.end_x, Unit::In, out);
            emit_num("EndY", l1.end_y, Unit::In, out);
            emit_num("ObjType", l1.obj_type as f64, Unit::Num, out);
            if l1.route_style != 0 {
                emit_num("ShapeRouteStyle", l1.route_style as f64, Unit::Num, out);
            }
            if l1.route_ext != 0 {
                emit_num("ConLineRouteExt", l1.route_ext as f64, Unit::Num, out);
            }
            if let Some(ljc) = l1.line_jump_code {
                emit_num("LineJumpCode", ljc as f64, Unit::Num, out);
            }
            if l1.shape_split {
                emit_num("ShapeSplit", 1.0, Unit::Bool, out);
            }
            if !l1.shape_splittable {
                emit_num("ShapeSplittable", 0.0, Unit::Bool, out);
            }
        }

        if let Some(tx) = &s.text.xform {
            emit_num("TxtPinX", tx.pin_x, Unit::In, out);
            emit_num("TxtPinY", tx.pin_y, Unit::In, out);
            emit_num("TxtWidth", tx.width, Unit::In, out);
            emit_num("TxtHeight", tx.height, Unit::In, out);
            emit_num("TxtLocPinX", tx.loc_pin_x, Unit::In, out);
            emit_num("TxtLocPinY", tx.loc_pin_y, Unit::In, out);
            emit_num("TxtAngle", tx.angle, Unit::Rad, out);
        }

        self.emit_style_cells(&s.style, &s.cells, &mut emitted, out);

        if !s.layer_members.is_empty() {
            emitted.insert("LayerMember");
            let joined: Vec<String> = s.layer_members.iter().map(|id| id.to_string()).collect();
            emit_str_cell("LayerMember", &joined.join(";"), out);
        }
        if let Some(rel) = &s.structure.relationships {
            emitted.insert("Relationships");
            emit_str_cell("Relationships", rel, out);
        } else if let Some(rel) = synthesize_shape_relationship(s, member_rels) {
            emitted.insert("Relationships");
            emit_str_cell("Relationships", &rel, out);
        }
        if let Some(dg) = &s.data_graphic {
            if let Some(mid) = dg.master_id {
                emitted.insert("DataGraphic");
                let _ = write!(out, "<Cell N=\"DataGraphic\" V=\"{mid}\"/>");
            }
        }

        // Remaining preserved ShapeSheet cells (skip `User.*` -> `<Section N="User">`
        // and `Prop.*` deletion tombstones -> `<Section N="Property">`).
        let mut user_extra: Vec<(&str, &Cell)> = Vec::new();
        let mut del_props: Vec<&str> = Vec::new();
        for (name, cell) in &s.cells {
            if let Some(uname) = name.strip_prefix("User.") {
                user_extra.push((uname, cell));
                continue;
            }
            if let Some(pname) = name.strip_prefix("Prop.") {
                if cell.del {
                    del_props.push(pname);
                }
                continue;
            }
            if !emitted.contains(name.as_str()) {
                emit_cell(name, cell, out);
            }
        }

        // Unmodeled direct opaque cells.
        for (name, cell) in &s.opaque_cells {
            if !emitted.contains(name.as_str()) && !s.cells.contains_key(name) {
                emit_cell(name, cell, out);
            }
        }

        // Prepare bullet-aware paragraph styles and text runs for Visio `<Section N="Paragraph">` + `<Text>`.
        let prepared_text = prepare_text_for_vsdx(&s.text);

        // Multi-row `<Section>` elements.
        self.emit_fill_gradient_section(&s.style.fill, out);
        self.emit_geom_sections(s, out);
        self.emit_character_section(&s.text.char_styles, out);
        match &prepared_text {
            Some((para_styles, para_bullets, _)) => {
                self.emit_paragraph_section_with_bullets(para_styles, para_bullets, out);
            }
            None => {
                self.emit_paragraph_section(&s.text.para_styles, out);
            }
        }
        self.emit_tabs_section(&s.text.tabs, out);
        self.emit_field_section(&s.text.fields, out);
        self.emit_connection_section(&s.connection_points, out);
        self.emit_control_section(&s.controls, out);
        self.emit_property_section(&s.properties, &del_props, out);
        self.emit_hyperlink_section(&s.hyperlinks, out);
        self.emit_user_section(&s.structure, s.data_graphic.as_ref(), &user_extra, out);

        for sec in &s.opaque_sections {
            emit_opaque_section(sec, out);
        }

        // Foreign media (`<ForeignData>`).
        if let ShapeKind::Foreign { media: Some(mid) } = s.kind {
            if let Some(media_path) = self.register_media(mid) {
                let rel_target = format!("../{}", media_path.trim_start_matches("visio/"));
                let rid = rels.add(REL_IMAGE, &rel_target);
                let _ = write!(out, "<ForeignData ForeignType=\"Bitmap\"><Rel r:id=\"{rid}\"/></ForeignData>");
            }
        }

        // `<Text>` mixed content.
        if !s.text.is_empty() {
            match &prepared_text {
                Some((_, _, runs)) => emit_shape_text_runs(runs, &s.text.fields, out),
                None => emit_shape_text(&s.text, out),
            }
        }

        // Group child `<Shapes>`.
        if !s.children.is_empty() {
            out.push_str("<Shapes>");
            for &cid in &s.children {
                if let Some(child) = pool.iter().find(|c| c.id == cid) {
                    self.emit_shape(child, pool, member_rels, rels, out, depth + 1);
                }
            }
            out.push_str("</Shapes>");
        }

        out.push_str("</Shape>");
    }

    fn emit_style_cells(
        &self,
        style: &ShapeStyle,
        cells: &BTreeMap<String, Cell>,
        emitted: &mut HashSet<&'static str>,
        out: &mut String,
    ) {
        if let Some(fill) = &style.fill {
            match fill {
                Fill::None => {
                    emitted.insert("FillPattern");
                    emit_num_with_preserved("FillPattern", 0.0, Unit::Num, cells.get("FillPattern"), out);
                }
                Fill::Solid(c) => {
                    emitted.insert("FillPattern");
                    emitted.insert("FillForegnd");
                    emit_num_with_preserved("FillPattern", 1.0, Unit::Num, cells.get("FillPattern"), out);
                    self.emit_color_cell("FillForegnd", *c, cells.get("FillForegnd"), out);
                    if let Some(a) = color_alpha_frac(*c) {
                        if a < 0.999 {
                            emitted.insert("FillForegndTrans");
                            emit_num_with_preserved("FillForegndTrans", 1.0 - a, Unit::Pct, cells.get("FillForegndTrans"), out);
                        }
                    }
                }
                Fill::Linear { angle_deg, .. } => {
                    emitted.insert("FillPattern");
                    emitted.insert("FillGradientEnabled");
                    emitted.insert("FillGradientAngle");
                    emitted.insert("FillGradientDir");
                    emit_num_with_preserved("FillPattern", 1.0, Unit::Num, cells.get("FillPattern"), out);
                    emit_num_with_preserved("FillGradientEnabled", 1.0, Unit::Bool, cells.get("FillGradientEnabled"), out);
                    emit_num_with_preserved("FillGradientDir", 0.0, Unit::Num, cells.get("FillGradientDir"), out);
                    emit_num_with_preserved(
                        "FillGradientAngle",
                        angle_deg.to_radians(),
                        Unit::Deg,
                        cells.get("FillGradientAngle"),
                        out,
                    );
                }
                Fill::Radial { .. } => {
                    emitted.insert("FillPattern");
                    emitted.insert("FillGradientEnabled");
                    emitted.insert("FillGradientDir");
                    emit_num_with_preserved("FillPattern", 1.0, Unit::Num, cells.get("FillPattern"), out);
                    emit_num_with_preserved("FillGradientEnabled", 1.0, Unit::Bool, cells.get("FillGradientEnabled"), out);
                    emit_num_with_preserved("FillGradientDir", 4.0, Unit::Num, cells.get("FillGradientDir"), out);
                }
                Fill::Hatch { pattern, fg, bg, .. } => {
                    emitted.insert("FillPattern");
                    emitted.insert("FillForegnd");
                    let pat_id = match pattern {
                        HatchPattern::Horizontal => 2.0,
                        HatchPattern::Vertical => 3.0,
                        HatchPattern::Diag45 => 4.0,
                        HatchPattern::Diag135 => 5.0,
                        HatchPattern::Cross => 6.0,
                        HatchPattern::CrossDiag => 7.0,
                    };
                    emit_num_with_preserved("FillPattern", pat_id, Unit::Num, cells.get("FillPattern"), out);
                    self.emit_color_cell("FillForegnd", *fg, cells.get("FillForegnd"), out);
                    if let Some(b) = bg {
                        emitted.insert("FillBkgnd");
                        self.emit_color_cell("FillBkgnd", *b, cells.get("FillBkgnd"), out);
                    }
                }
                Fill::Picture { .. } => {
                    emitted.insert("FillPattern");
                    emit_num_with_preserved("FillPattern", 1.0, Unit::Num, cells.get("FillPattern"), out);
                }
            }
        }

        if let Some(st) = &style.stroke {
            emitted.insert("LinePattern");
            emitted.insert("LineWeight");
            emitted.insert("LineCap");
            if let Some(c) = st.color {
                emitted.insert("LineColor");
                self.emit_color_cell("LineColor", c, cells.get("LineColor"), out);
                if let Some(a) = color_alpha_frac(c) {
                    if a < 0.999 {
                        emitted.insert("LineColorTrans");
                        emit_num_with_preserved("LineColorTrans", 1.0 - a, Unit::Pct, cells.get("LineColorTrans"), out);
                    }
                }
                let pat = match &st.dash {
                    DashPattern::Solid => 1.0,
                    DashPattern::Dash => 2.0,
                    DashPattern::Dot => 3.0,
                    DashPattern::DashDot => 4.0,
                    DashPattern::DashDotDot => 5.0,
                    DashPattern::LongDash => 9.0,
                    DashPattern::Custom(_, _) => 2.0,
                };
                emit_num_with_preserved("LinePattern", pat, Unit::Num, cells.get("LinePattern"), out);
            } else {
                emit_num_with_preserved("LinePattern", 0.0, Unit::Num, cells.get("LinePattern"), out);
            }
            emit_num_with_preserved("LineWeight", st.width_pt / PT_PER_IN, Unit::Pt, cells.get("LineWeight"), out);
            // [MS-VSDX] LineCap: 0 = Round, 1 = Square, 2 = Extended/Butt.
            let cap_v = match st.cap {
                LineCap::Round => 0.0,
                LineCap::Square => 1.0,
                LineCap::Butt => 2.0,
            };
            emit_num_with_preserved("LineCap", cap_v, Unit::Num, cells.get("LineCap"), out);
            if st.rounding_in > 0.0 {
                emitted.insert("Rounding");
                emit_num_with_preserved("Rounding", st.rounding_in, Unit::In, cells.get("Rounding"), out);
            }
            if st.begin_arrow != 0 {
                emitted.insert("BeginArrow");
                emit_num_with_preserved("BeginArrow", st.begin_arrow as f64, Unit::Num, cells.get("BeginArrow"), out);
            }
            if st.end_arrow != 0 {
                emitted.insert("EndArrow");
                emit_num_with_preserved("EndArrow", st.end_arrow as f64, Unit::Num, cells.get("EndArrow"), out);
            }
            if st.begin_arrow != 0 || st.begin_arrow_size != 2 {
                emitted.insert("BeginArrowSize");
                emit_num_with_preserved(
                    "BeginArrowSize",
                    st.begin_arrow_size as f64,
                    Unit::Num,
                    cells.get("BeginArrowSize"),
                    out,
                );
            }
            if st.end_arrow != 0 || st.end_arrow_size != 2 {
                emitted.insert("EndArrowSize");
                emit_num_with_preserved(
                    "EndArrowSize",
                    st.end_arrow_size as f64,
                    Unit::Num,
                    cells.get("EndArrowSize"),
                    out,
                );
            }
        }

        if let Some(sh) = &style.shadow {
            emitted.insert("ShdwPattern");
            emitted.insert("ShdwForegnd");
            emitted.insert("ShdwOffsetX");
            emitted.insert("ShdwOffsetY");
            emit_num_with_preserved("ShdwPattern", 1.0, Unit::Num, cells.get("ShdwPattern"), out);
            self.emit_color_cell("ShdwForegnd", sh.color, cells.get("ShdwForegnd"), out);
            emit_num_with_preserved("ShdwOffsetX", sh.offset_x_in, Unit::In, cells.get("ShdwOffsetX"), out);
            emit_num_with_preserved("ShdwOffsetY", sh.offset_y_in, Unit::In, cells.get("ShdwOffsetY"), out);
        }

        if let Some(tb) = style.text_bkgnd {
            emitted.insert("TextBkgnd");
            match tb {
                Color::PaletteIndex(idx) => {
                    // [MS-VSDX] TextBkgnd: 0 = transparent, 1.. = palette index + 1.
                    let v = (idx as u32).saturating_add(1);
                    let _ = write!(out, "<Cell N=\"TextBkgnd\" V=\"{v}\"");
                    if let Some(c) = cells.get("TextBkgnd") {
                        if let Some(f) = &c.formula {
                            let _ = write!(out, " F=\"{}\"", esc(f));
                        }
                        if c.del {
                            out.push_str(" Del=\"1\"");
                        }
                    }
                    out.push_str("/>");
                }
                other => self.emit_color_cell("TextBkgnd", other, cells.get("TextBkgnd"), out),
            }
        }
        if let Some(m) = style.text_margin_in {
            emitted.insert("LeftMargin");
            emitted.insert("TopMargin");
            emitted.insert("RightMargin");
            emitted.insert("BottomMargin");
            emit_num_with_preserved("LeftMargin", m[0], Unit::In, cells.get("LeftMargin"), out);
            emit_num_with_preserved("TopMargin", m[1], Unit::In, cells.get("TopMargin"), out);
            emit_num_with_preserved("RightMargin", m[2], Unit::In, cells.get("RightMargin"), out);
            emit_num_with_preserved("BottomMargin", m[3], Unit::In, cells.get("BottomMargin"), out);
        }
        if let Some(va) = style.v_align {
            emitted.insert("VerticalAlign");
            emit_num_with_preserved("VerticalAlign", va as u8 as f64, Unit::Num, cells.get("VerticalAlign"), out);
        }
    }

    fn emit_fill_gradient_section(&self, fill: &Option<Fill>, out: &mut String) {
        let stops = match fill {
            Some(Fill::Linear { stops, .. }) | Some(Fill::Radial { stops, .. }) if !stops.is_empty() => stops,
            _ => return,
        };
        out.push_str("<Section N=\"FillGradient\">");
        for (ix, st) in stops.iter().enumerate() {
            let _ = write!(out, "<Row IX=\"{ix}\">");
            self.emit_color_cell("GradientStopColor", st.color, None, out);
            let _ = write!(out, "<Cell N=\"GradientStopPosition\" V=\"{}\"/>", fmt_f64(st.pos as f64));
            if let Some(a) = color_alpha_frac(st.color) {
                if a < 0.999 {
                    let _ = write!(out, "<Cell N=\"GradientStopColorTrans\" V=\"{}\"/>", fmt_f64(1.0 - a));
                }
            }
            out.push_str("</Row>");
        }
        out.push_str("</Section>");
    }

    fn emit_geom_sections(&self, s: &Shape, out: &mut String) {
        for g in &s.geoms {
            let _ = write!(out, "<Section N=\"Geometry\" IX=\"{}\"", g.ix);
            if g.del {
                out.push_str(" Del=\"1\"");
            }
            out.push('>');
            emit_bool_cell("NoFill", g.no_fill, out);
            emit_bool_cell("NoLine", g.no_line, out);
            emit_bool_cell("NoShow", g.no_show, out);
            emit_bool_cell("NoSnap", g.no_snap, out);
            emit_bool_cell("NoQuickDrag", g.no_quick_drag, out);

            let mut row_ix = 1usize;
            for row in &g.rows {
                match row {
                    GeomRow::MoveTo { x, y } => {
                        let _ = write!(
                            out,
                            "<Row T=\"MoveTo\" IX=\"{row_ix}\"><Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/></Row>",
                            fmt_f64(*x),
                            fmt_f64(*y)
                        );
                        row_ix += 1;
                    }
                    GeomRow::LineTo { x, y } => {
                        let _ = write!(
                            out,
                            "<Row T=\"LineTo\" IX=\"{row_ix}\"><Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/></Row>",
                            fmt_f64(*x),
                            fmt_f64(*y)
                        );
                        row_ix += 1;
                    }
                    GeomRow::RelMoveTo { x, y } => {
                        let _ = write!(
                            out,
                            "<Row T=\"RelMoveTo\" IX=\"{row_ix}\"><Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/></Row>",
                            fmt_f64(*x),
                            fmt_f64(*y)
                        );
                        row_ix += 1;
                    }
                    GeomRow::RelLineTo { x, y } => {
                        let _ = write!(
                            out,
                            "<Row T=\"RelLineTo\" IX=\"{row_ix}\"><Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/></Row>",
                            fmt_f64(*x),
                            fmt_f64(*y)
                        );
                        row_ix += 1;
                    }
                    GeomRow::ArcTo { x, y, a } => {
                        let _ = write!(
                            out,
                            "<Row T=\"ArcTo\" IX=\"{row_ix}\"><Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/><Cell N=\"A\" V=\"{}\"/></Row>",
                            fmt_f64(*x),
                            fmt_f64(*y),
                            fmt_f64(*a)
                        );
                        row_ix += 1;
                    }
                    GeomRow::EllipticalArcTo { x, y, a, b, c, d } => {
                        let _ = write!(
                            out,
                            "<Row T=\"EllipticalArcTo\" IX=\"{row_ix}\">\
                             <Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/>\
                             <Cell N=\"A\" V=\"{}\"/><Cell N=\"B\" V=\"{}\"/>\
                             <Cell N=\"C\" V=\"{}\"/><Cell N=\"D\" V=\"{}\"/></Row>",
                            fmt_f64(*x),
                            fmt_f64(*y),
                            fmt_f64(*a),
                            fmt_f64(*b),
                            fmt_f64(*c),
                            fmt_f64(*d)
                        );
                        row_ix += 1;
                    }
                    GeomRow::RelEllipticalArcTo { x, y, a, b, c, d } => {
                        let _ = write!(
                            out,
                            "<Row T=\"RelEllipticalArcTo\" IX=\"{row_ix}\">\
                             <Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/>\
                             <Cell N=\"A\" V=\"{}\"/><Cell N=\"B\" V=\"{}\"/>\
                             <Cell N=\"C\" V=\"{}\"/><Cell N=\"D\" V=\"{}\"/></Row>",
                            fmt_f64(*x),
                            fmt_f64(*y),
                            fmt_f64(*a),
                            fmt_f64(*b),
                            fmt_f64(*c),
                            fmt_f64(*d)
                        );
                        row_ix += 1;
                    }
                    GeomRow::Ellipse { x, y, a, b, c, d } => {
                        let _ = write!(
                            out,
                            "<Row T=\"Ellipse\" IX=\"{row_ix}\">\
                             <Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/>\
                             <Cell N=\"A\" V=\"{}\"/><Cell N=\"B\" V=\"{}\"/>\
                             <Cell N=\"C\" V=\"{}\"/><Cell N=\"D\" V=\"{}\"/></Row>",
                            fmt_f64(*x),
                            fmt_f64(*y),
                            fmt_f64(*a),
                            fmt_f64(*b),
                            fmt_f64(*c),
                            fmt_f64(*d)
                        );
                        row_ix += 1;
                    }
                    GeomRow::RelCubBezTo { x, y, a, b, c, d } => {
                        let _ = write!(
                            out,
                            "<Row T=\"RelCubBezTo\" IX=\"{row_ix}\">\
                             <Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/>\
                             <Cell N=\"A\" V=\"{}\"/><Cell N=\"B\" V=\"{}\"/>\
                             <Cell N=\"C\" V=\"{}\"/><Cell N=\"D\" V=\"{}\"/></Row>",
                            fmt_f64(*x),
                            fmt_f64(*y),
                            fmt_f64(*a),
                            fmt_f64(*b),
                            fmt_f64(*c),
                            fmt_f64(*d)
                        );
                        row_ix += 1;
                    }
                    GeomRow::RelQuadBezTo { x, y, a, b } => {
                        let _ = write!(
                            out,
                            "<Row T=\"RelQuadBezTo\" IX=\"{row_ix}\">\
                             <Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/>\
                             <Cell N=\"A\" V=\"{}\"/><Cell N=\"B\" V=\"{}\"/></Row>",
                            fmt_f64(*x),
                            fmt_f64(*y),
                            fmt_f64(*a),
                            fmt_f64(*b)
                        );
                        row_ix += 1;
                    }
                    GeomRow::PolylineTo { x, y, x_rel, y_rel, pts } => {
                        let mut formula = format!(
                            "POLYLINE({},{})",
                            if *x_rel { 0 } else { 1 },
                            if *y_rel { 0 } else { 1 }
                        );
                        if !pts.is_empty() {
                            formula.pop(); // remove trailing ')'
                            for (px, py) in pts {
                                let _ = write!(formula, ",{},{}", fmt_f64(*px), fmt_f64(*py));
                            }
                            formula.push(')');
                        }
                        let _ = write!(
                            out,
                            "<Row T=\"PolylineTo\" IX=\"{row_ix}\">\
                             <Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/>\
                             <Cell N=\"A\" V=\"0\" F=\"{}\"/></Row>",
                            fmt_f64(*x),
                            fmt_f64(*y),
                            esc(&formula)
                        );
                        row_ix += 1;
                    }
                    GeomRow::NurbsTo { x, y, a, b, c, d, degree, x_rel, y_rel, pts } => {
                        let safe_deg = (*degree).clamp(1, 25);
                        let safe_b = if b.is_finite() && *b > 0.0 { *b } else { 1.0 };
                        let safe_d = if d.is_finite() && *d > 0.0 { *d } else { 1.0 };
                        let mut formula = format!(
                            "NURBS({},{},{},{}",
                            fmt_f64(*a),
                            safe_deg,
                            if *x_rel { 0 } else { 1 },
                            if *y_rel { 0 } else { 1 }
                        );
                        for p in pts {
                            let safe_w = if p.weight.is_finite() && p.weight > 0.0 { p.weight } else { 1.0 };
                            let _ = write!(
                                formula,
                                ",{},{},{},{}",
                                fmt_f64(p.x),
                                fmt_f64(p.y),
                                fmt_f64(p.knot),
                                fmt_f64(safe_w)
                            );
                        }
                        formula.push(')');
                        let _ = write!(
                            out,
                            "<Row T=\"NURBSTo\" IX=\"{row_ix}\">\
                             <Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/>\
                             <Cell N=\"A\" V=\"{}\"/><Cell N=\"B\" V=\"{}\"/>\
                             <Cell N=\"C\" V=\"{}\"/><Cell N=\"D\" V=\"{}\"/>\
                             <Cell N=\"E\" V=\"0\" F=\"{}\"/></Row>",
                            fmt_f64(*x),
                            fmt_f64(*y),
                            fmt_f64(*a),
                            fmt_f64(safe_b),
                            fmt_f64(*c),
                            fmt_f64(safe_d),
                            esc(&formula)
                        );
                        row_ix += 1;
                    }
                    GeomRow::SplineStart { x, y, a, b, c, d } => {
                        let safe_d = (*d).clamp(1, 25);
                        let _ = write!(
                            out,
                            "<Row T=\"SplineStart\" IX=\"{row_ix}\">\
                             <Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/>\
                             <Cell N=\"A\" V=\"{}\"/><Cell N=\"B\" V=\"{}\"/>\
                             <Cell N=\"C\" V=\"{}\"/><Cell N=\"D\" V=\"{safe_d}\"/></Row>",
                            fmt_f64(*x),
                            fmt_f64(*y),
                            fmt_f64(*a),
                            fmt_f64(*b),
                            fmt_f64(*c)
                        );
                        row_ix += 1;
                    }
                    GeomRow::SplineKnot { x, y, a } => {
                        let _ = write!(
                            out,
                            "<Row T=\"SplineKnot\" IX=\"{row_ix}\">\
                             <Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/><Cell N=\"A\" V=\"{}\"/></Row>",
                            fmt_f64(*x),
                            fmt_f64(*y),
                            fmt_f64(*a)
                        );
                        row_ix += 1;
                    }
                    GeomRow::InfiniteLine { x, y, a, b } => {
                        let _ = write!(
                            out,
                            "<Row T=\"InfiniteLine\" IX=\"{row_ix}\">\
                             <Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/>\
                             <Cell N=\"A\" V=\"{}\"/><Cell N=\"B\" V=\"{}\"/></Row>",
                            fmt_f64(*x),
                            fmt_f64(*y),
                            fmt_f64(*a),
                            fmt_f64(*b)
                        );
                        row_ix += 1;
                    }
                    GeomRow::Preset { .. } => {
                        // Lower OOXML preset into Visio-native MoveTo/LineTo/RelCubBezTo rows.
                        let tmp = GeomSection {
                            ix: g.ix,
                            rows: vec![row.clone()],
                            ..Default::default()
                        };
                        let mut budget = MAX_SHAPE_SEGMENTS;
                        let paths = geom::lower_section(&tmp, s.xform.width, s.xform.height, &mut budget);
                        let inv_w = if s.xform.width.abs() > 1e-9 { 1.0 / s.xform.width } else { 1.0 };
                        let inv_h = if s.xform.height.abs() > 1e-9 { 1.0 / s.xform.height } else { 1.0 };
                        for vp in paths {
                            let mut sub_start = (0.0, 0.0);
                            for step in vp.steps {
                                match step {
                                    PathStep::MoveTo(x, y) => {
                                        sub_start = (x, y);
                                        let _ = write!(
                                            out,
                                            "<Row T=\"MoveTo\" IX=\"{row_ix}\"><Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/></Row>",
                                            fmt_f64(x),
                                            fmt_f64(y)
                                        );
                                        row_ix += 1;
                                    }
                                    PathStep::LineTo(x, y) => {
                                        let _ = write!(
                                            out,
                                            "<Row T=\"LineTo\" IX=\"{row_ix}\"><Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/></Row>",
                                            fmt_f64(x),
                                            fmt_f64(y)
                                        );
                                        row_ix += 1;
                                    }
                                    PathStep::CubicTo(x1, y1, x2, y2, x, y) => {
                                        let _ = write!(
                                            out,
                                            "<Row T=\"RelCubBezTo\" IX=\"{row_ix}\">\
                                             <Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/>\
                                             <Cell N=\"A\" V=\"{}\"/><Cell N=\"B\" V=\"{}\"/>\
                                             <Cell N=\"C\" V=\"{}\"/><Cell N=\"D\" V=\"{}\"/></Row>",
                                            fmt_f64(x * inv_w),
                                            fmt_f64(y * inv_h),
                                            fmt_f64(x1 * inv_w),
                                            fmt_f64(y1 * inv_h),
                                            fmt_f64(x2 * inv_w),
                                            fmt_f64(y2 * inv_h)
                                        );
                                        row_ix += 1;
                                    }
                                    PathStep::Close => {
                                        let _ = write!(
                                            out,
                                            "<Row T=\"LineTo\" IX=\"{row_ix}\"><Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/></Row>",
                                            fmt_f64(sub_start.0),
                                            fmt_f64(sub_start.1)
                                        );
                                        row_ix += 1;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            out.push_str("</Section>");
        }
    }

    fn emit_character_section(&self, styles: &[CharStyle], out: &mut String) {
        if styles.is_empty() {
            return;
        }
        out.push_str("<Section N=\"Character\">");
        for cs in styles {
            let _ = write!(out, "<Row IX=\"{}\">", cs.ix);
            let _ = write!(out, "<Cell N=\"Font\" V=\"{}\"/>", self.face_id(&cs.font));
            let _ = write!(out, "<Cell N=\"Size\" V=\"{}\" U=\"PT\"/>", fmt_f64(cs.size_pt / PT_PER_IN));
            self.emit_color_cell("Color", cs.color, None, out);
            let mut bits = 0u32;
            if cs.bold {
                bits |= 1;
            }
            if cs.italic {
                bits |= 2;
            }
            if cs.underline {
                bits |= 4;
            }
            let _ = write!(out, "<Cell N=\"Style\" V=\"{bits}\"/>");
            if cs.strike {
                out.push_str("<Cell N=\"Strikethru\" V=\"1\"/>");
            }
            out.push_str("</Row>");
        }
        out.push_str("</Section>");
    }

    fn emit_paragraph_section(&self, styles: &[ParaStyle], out: &mut String) {
        self.emit_paragraph_section_with_bullets(styles, &HashMap::new(), out);
    }

    fn emit_paragraph_section_with_bullets(
        &self,
        styles: &[ParaStyle],
        bullets: &HashMap<u32, char>,
        out: &mut String,
    ) {
        if styles.is_empty() {
            return;
        }
        out.push_str("<Section N=\"Paragraph\">");
        for ps in styles {
            let _ = write!(out, "<Row IX=\"{}\">", ps.ix);
            let _ = write!(out, "<Cell N=\"HorzAlign\" V=\"{}\"/>", ps.align as u8);
            let _ = write!(out, "<Cell N=\"IndFirst\" V=\"{}\"/>", fmt_f64(ps.indent_first_in));
            let _ = write!(out, "<Cell N=\"IndLeft\" V=\"{}\"/>", fmt_f64(ps.indent_left_in));
            let _ = write!(out, "<Cell N=\"IndRight\" V=\"{}\"/>", fmt_f64(ps.indent_right_in));
            let _ = write!(out, "<Cell N=\"SpBefore\" V=\"{}\" U=\"PT\"/>", fmt_f64(ps.space_before_pt / PT_PER_IN));
            let _ = write!(out, "<Cell N=\"SpAfter\" V=\"{}\" U=\"PT\"/>", fmt_f64(ps.space_after_pt / PT_PER_IN));
            let _ = write!(out, "<Cell N=\"SpLine\" V=\"{}\"/>", fmt_f64(-ps.line_spacing));
            if let Some(&bch) = bullets.get(&ps.ix) {
                let code = bullet_char_to_visio_code(bch);
                let _ = write!(out, "<Cell N=\"Bullet\" V=\"{code}\"/>");
                let mut bbuf = [0u8; 4];
                let bs = bch.encode_utf8(&mut bbuf);
                emit_str_cell("BulletStr", bs, out);
            }
            out.push_str("</Row>");
        }
        out.push_str("</Section>");
    }

    fn emit_tabs_section(&self, tabs: &[TabStop], out: &mut String) {
        if tabs.is_empty() {
            return;
        }
        out.push_str("<Section N=\"Tabs\"><Row IX=\"0\">");
        for (i, t) in tabs.iter().enumerate() {
            let idx = i + 1;
            let _ = write!(
                out,
                "<Cell N=\"Position{idx}\" V=\"{}\"/><Cell N=\"Alignment{idx}\" V=\"{}\"/>",
                fmt_f64(t.pos_in),
                t.align as u8
            );
        }
        out.push_str("</Row></Section>");
    }

    fn emit_field_section(&self, fields: &[TextField], out: &mut String) {
        if fields.is_empty() {
            return;
        }
        out.push_str("<Section N=\"Field\">");
        for f in fields {
            let _ = write!(out, "<Row IX=\"{}\">", f.ix);
            let _ = write!(out, "<Cell N=\"Value\" V=\"{}\" U=\"STR\"", esc(&f.cached));
            if !f.formula.is_empty() {
                let _ = write!(out, " F=\"{}\"", esc(&f.formula));
            }
            out.push_str("/>");
            if !f.format.is_empty() {
                emit_str_cell("Format", &f.format, out);
            }
            out.push_str("</Row>");
        }
        out.push_str("</Section>");
    }

    fn emit_connection_section(&self, cps: &[ConnectionPoint], out: &mut String) {
        if cps.is_empty() {
            return;
        }
        out.push_str("<Section N=\"Connection\">");
        for (fallback_ix, cp) in cps.iter().enumerate() {
            out.push_str("<Row");
            // In [MS-VSDX], Connection Row has IX OR N (mutually exclusive).
            if let Some(name) = &cp.name {
                let _ = write!(out, " N=\"{}\"", esc(name));
            } else {
                let ix = cp.ix.unwrap_or(fallback_ix as u32);
                let _ = write!(out, " IX=\"{ix}\"");
            }
            if cp.del {
                out.push_str(" Del=\"1\"");
            }
            let _ = write!(
                out,
                "><Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/>\
                 <Cell N=\"DirX\" V=\"{}\"/><Cell N=\"DirY\" V=\"{}\"/>\
                 <Cell N=\"Type\" V=\"{}\"/></Row>",
                fmt_f64(cp.x),
                fmt_f64(cp.y),
                fmt_f64(cp.dir_x),
                fmt_f64(cp.dir_y),
                cp.kind
            );
        }
        out.push_str("</Section>");
    }

    fn emit_control_section(&self, controls: &[ControlHandle], out: &mut String) {
        if controls.is_empty() {
            return;
        }
        out.push_str("<Section N=\"Control\">");
        for ch in controls {
            let _ = write!(
                out,
                "<Row N=\"{}\"><Cell N=\"X\" V=\"{}\"/><Cell N=\"Y\" V=\"{}\"/>\
                 <Cell N=\"XDyn\" V=\"{}\"/><Cell N=\"YDyn\" V=\"{}\"/>",
                esc(&ch.name),
                fmt_f64(ch.x),
                fmt_f64(ch.y),
                fmt_f64(ch.x_dyn),
                fmt_f64(ch.y_dyn)
            );
            if !ch.prompt.is_empty() {
                emit_str_cell("Prompt", &ch.prompt, out);
            }
            out.push_str("</Row>");
        }
        out.push_str("</Section>");
    }

    fn emit_property_section(&self, props: &[ShapeProperty], del_props: &[&str], out: &mut String) {
        if props.is_empty() && del_props.is_empty() {
            return;
        }
        out.push_str("<Section N=\"Property\">");
        for p in props {
            let _ = write!(out, "<Row N=\"{}\">", esc(&p.name));
            emit_str_cell("Value", &p.value, out);
            if !p.label.is_empty() {
                emit_str_cell("Label", &p.label, out);
            }
            if !p.prompt.is_empty() {
                emit_str_cell("Prompt", &p.prompt, out);
            }
            let _ = write!(out, "<Cell N=\"Type\" V=\"{}\"/>", p.prop_type as u8);
            if !p.format.is_empty() {
                emit_str_cell("Format", &p.format, out);
            }
            if !p.sort_key.is_empty() {
                emit_str_cell("SortKey", &p.sort_key, out);
            }
            if p.invisible {
                emit_bool_cell("Invisible", true, out);
            }
            if p.ask {
                emit_bool_cell("Ask", true, out);
            }
            out.push_str("</Row>");
        }
        for &dname in del_props {
            if !props.iter().any(|p| p.name.eq_ignore_ascii_case(dname)) {
                let _ = write!(out, "<Row N=\"{}\" Del=\"1\"/>", esc(dname));
            }
        }
        out.push_str("</Section>");
    }

    fn emit_hyperlink_section(&self, links: &[Hyperlink], out: &mut String) {
        if links.is_empty() {
            return;
        }
        out.push_str("<Section N=\"Hyperlink\">");
        for (idx, h) in links.iter().enumerate() {
            let fallback;
            let row_name = if h.name.trim().is_empty() {
                fallback = format!("Row_{}", idx + 1);
                fallback.as_str()
            } else {
                h.name.as_str()
            };
            let _ = write!(out, "<Row N=\"{}\">", esc(row_name));
            if !h.description.is_empty() {
                emit_str_cell("Description", &h.description, out);
            }
            emit_str_cell("Address", &h.address, out);
            if !h.sub_address.is_empty() {
                emit_str_cell("SubAddress", &h.sub_address, out);
            }
            if h.new_window {
                emit_bool_cell("NewWindow", true, out);
            }
            out.push_str("</Row>");
        }
        out.push_str("</Section>");
    }

    fn emit_user_section(
        &self,
        structure: &Structure,
        data_graphic: Option<&DataGraphic>,
        extra: &[(&str, &Cell)],
        out: &mut String,
    ) {
        let has_struct = !matches!(structure.kind, StructureKind::None);
        let dg_encoded = data_graphic
            .filter(|dg| !dg.rules.is_empty())
            .map(encode_atrium_data_graphic)
            .filter(|s| !s.is_empty());
        if !has_struct && dg_encoded.is_none() && extra.is_empty() {
            return;
        }
        let mut emitted: HashSet<&str> = HashSet::new();
        out.push_str("<Section N=\"User\">");
        match structure.kind {
            StructureKind::None => {}
            StructureKind::Container { margin_in, lock_membership } => {
                emitted.insert("msvStructureType");
                emitted.insert("msvSDContainerMargin");
                emitted.insert("msvSDContainerLocked");
                out.push_str("<Row N=\"msvStructureType\"><Cell N=\"Value\" V=\"Container\" U=\"STR\"/></Row>");
                let _ = write!(
                    out,
                    "<Row N=\"msvSDContainerMargin\"><Cell N=\"Value\" V=\"{}\" U=\"IN\"/></Row>",
                    fmt_f64(margin_in)
                );
                let _ = write!(
                    out,
                    "<Row N=\"msvSDContainerLocked\"><Cell N=\"Value\" V=\"{}\"/></Row>",
                    u8::from(lock_membership)
                );
            }
            StructureKind::List { horizontal, spacing_in } => {
                emitted.insert("msvStructureType");
                emitted.insert("msvSDListDirection");
                emitted.insert("msvSDListSpacing");
                out.push_str("<Row N=\"msvStructureType\"><Cell N=\"Value\" V=\"List\" U=\"STR\"/></Row>");
                let _ = write!(
                    out,
                    "<Row N=\"msvSDListDirection\"><Cell N=\"Value\" V=\"{}\"/></Row>",
                    if horizontal { 0 } else { 2 }
                );
                let _ = write!(
                    out,
                    "<Row N=\"msvSDListSpacing\"><Cell N=\"Value\" V=\"{}\" U=\"IN\"/></Row>",
                    fmt_f64(spacing_in)
                );
            }
            StructureKind::Swimlane { horizontal, header_in } => {
                emitted.insert("msvStructureType");
                emitted.insert("msvSDListDirection");
                emitted.insert("msvSDHeadingHeight");
                out.push_str("<Row N=\"msvStructureType\"><Cell N=\"Value\" V=\"Swimlane\" U=\"STR\"/></Row>");
                let _ = write!(
                    out,
                    "<Row N=\"msvSDListDirection\"><Cell N=\"Value\" V=\"{}\"/></Row>",
                    if horizontal { 0 } else { 2 }
                );
                let _ = write!(
                    out,
                    "<Row N=\"msvSDHeadingHeight\"><Cell N=\"Value\" V=\"{}\" U=\"IN\"/></Row>",
                    fmt_f64(header_in)
                );
            }
            StructureKind::Callout { .. } => {
                emitted.insert("msvStructureType");
                out.push_str("<Row N=\"msvStructureType\"><Cell N=\"Value\" V=\"Callout\" U=\"STR\"/></Row>");
            }
        }
        if let Some(ref encoded) = dg_encoded {
            emitted.insert(USER_ATRIUM_DATA_GRAPHIC);
            let _ = write!(
                out,
                "<Row N=\"{USER_ATRIUM_DATA_GRAPHIC}\"><Cell N=\"Value\" V=\"{}\" U=\"STR\"/></Row>",
                esc(encoded)
            );
        }
        for &(name, cell) in extra {
            if !emitted.contains(name) {
                if cell.del {
                    let _ = write!(out, "<Row N=\"{}\" Del=\"1\"/>", esc(name));
                } else {
                    let _ = write!(out, "<Row N=\"{}\">", esc(name));
                    emit_cell("Value", cell, out);
                    out.push_str("</Row>");
                }
            }
        }
        out.push_str("</Section>");
    }

    fn emit_color_cell(&self, name: &str, color: Color, preserved: Option<&Cell>, out: &mut String) {
        let val_str = match color {
            Color::Rgba(c) => format!("#{:06X}", (c >> 8) & 0xFF_FFFF),
            Color::PaletteIndex(idx) => idx.to_string(),
            Color::ThemeSlot { .. } => {
                let resolved = color.resolve(&self.doc.theme, &self.doc.palette);
                format!("#{:06X}", (resolved >> 8) & 0xFF_FFFF)
            }
        };
        let _ = write!(out, "<Cell N=\"{}\" V=\"{}\"", esc(name), esc(&val_str));
        if let Some(f) = preserved.and_then(|c| c.formula.as_deref()) {
            let _ = write!(out, " F=\"{}\"", esc(f));
        } else if let Color::ThemeSlot { slot, tint, shade, .. } = color {
            let mut expr = format!("THEMEVAL(\"AccentColor\",{slot})");
            if tint > 0 {
                let frac = 1.0 - (tint.clamp(0, 100_000) as f64 / 100_000.0);
                expr = format!("TINT({expr},{})", fmt_f64(frac));
            }
            if shade > 0 {
                let frac = 1.0 - (shade.clamp(0, 100_000) as f64 / 100_000.0);
                expr = format!("SHADE({expr},{})", fmt_f64(frac));
            }
            let _ = write!(out, " F=\"{}\"", esc(&expr));
        }
        out.push_str("/>");
    }
}

/// Splits `ShapeText` into Visio paragraph styles + bullet markers + stripped runs
/// when any paragraph carries a bullet prefix (`"• "`, `"◦ "`, etc.). Returns `None`
/// on the fast path when no bullets are present so non-bulleted shapes emit untouched.
fn prepare_text_for_vsdx(
    text: &ShapeText,
) -> Option<(Vec<ParaStyle>, HashMap<u32, char>, Vec<TextRun>)> {
    if text.runs.is_empty() {
        return None;
    }
    let has_bullet = text.runs.iter().any(|r| {
        r.field_ix.is_none()
            && r.text
                .split('\n')
                .any(|seg| strip_bullet_prefix(seg).is_some())
    });
    if !has_bullet {
        return None;
    }

    // Group runs into logical paragraphs split on `\n`.
    struct LogicalPara {
        orig_para_ix: u32,
        runs: Vec<TextRun>,
        trailing_nl: bool,
    }
    let mut paras: Vec<LogicalPara> = Vec::new();
    let mut cur_runs: Vec<TextRun> = Vec::new();
    let mut cur_para_ix = text.runs.first().map_or(0, |r| r.para_ix);

    for r in &text.runs {
        if cur_runs.is_empty() {
            cur_para_ix = r.para_ix;
        }
        if r.field_ix.is_some() {
            cur_runs.push(r.clone());
            continue;
        }
        let mut iter = r.text.split('\n').peekable();
        let mut first = true;
        while let Some(seg) = iter.next() {
            if !first {
                paras.push(LogicalPara {
                    orig_para_ix: cur_para_ix,
                    runs: std::mem::take(&mut cur_runs),
                    trailing_nl: true,
                });
                cur_para_ix = r.para_ix;
            }
            first = false;
            if !seg.is_empty() {
                cur_runs.push(TextRun {
                    text: seg.to_string(),
                    char_ix: r.char_ix,
                    para_ix: r.para_ix,
                    field_ix: None,
                });
            }
        }
    }
    if !cur_runs.is_empty() || paras.is_empty() {
        paras.push(LogicalPara {
            orig_para_ix: cur_para_ix,
            runs: cur_runs,
            trailing_nl: false,
        });
    }

    // Detect and strip leading bullet markers per paragraph.
    let mut para_styles: Vec<ParaStyle> = if text.para_styles.is_empty() {
        vec![ParaStyle::default()]
    } else {
        text.para_styles.clone()
    };
    let mut next_ix = para_styles
        .iter()
        .map(|p| p.ix)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    let mut bullets: HashMap<u32, char> = HashMap::new();
    // Map `(orig_para_ix, bullet_opt)` -> assigned `para_ix`.
    let mut assigned: HashMap<(u32, Option<char>), u32> = HashMap::new();
    let mut used_orig: HashSet<u32> = HashSet::new();
    let mut out_runs: Vec<TextRun> = Vec::with_capacity(text.runs.len());
    let mut any_stripped = false;

    for mut p in paras {
        let mut b_char: Option<char> = None;
        if let Some(first_run) = p.runs.first_mut() {
            if first_run.field_ix.is_none() {
                if let Some((ch, rest)) = strip_bullet_prefix(&first_run.text) {
                    b_char = Some(ch);
                    any_stripped = true;
                    first_run.text = rest.to_string();
                }
            }
        }
        p.runs.retain(|r| r.field_ix.is_some() || !r.text.is_empty());

        let key = (p.orig_para_ix, b_char);
        let eff_para_ix = if let Some(&ix) = assigned.get(&key) {
            ix
        } else {
            let base = para_styles
                .iter()
                .find(|ps| ps.ix == p.orig_para_ix)
                .cloned()
                .unwrap_or(ParaStyle { ix: p.orig_para_ix, ..Default::default() });
            let ix = if used_orig.insert(p.orig_para_ix) {
                if !para_styles.iter().any(|ps| ps.ix == p.orig_para_ix) {
                    para_styles.push(base);
                }
                p.orig_para_ix
            } else {
                let new_ix = next_ix;
                next_ix = next_ix.saturating_add(1);
                para_styles.push(ParaStyle { ix: new_ix, ..base });
                new_ix
            };
            if let Some(ch) = b_char {
                bullets.insert(ix, ch);
            }
            assigned.insert(key, ix);
            ix
        };

        let last_idx = p.runs.len().saturating_sub(1);
        if p.runs.is_empty() && p.trailing_nl {
            out_runs.push(TextRun {
                text: "\n".into(),
                char_ix: text.char_styles.first().map_or(0, |c| c.ix),
                para_ix: eff_para_ix,
                field_ix: None,
            });
        } else {
            for (idx, mut r) in p.runs.into_iter().enumerate() {
                r.para_ix = eff_para_ix;
                if idx == last_idx && p.trailing_nl && r.field_ix.is_none() {
                    r.text.push('\n');
                }
                out_runs.push(r);
                if idx == last_idx && p.trailing_nl && out_runs.last().is_some_and(|lr| lr.field_ix.is_some()) {
                    out_runs.push(TextRun {
                        text: "\n".into(),
                        char_ix: out_runs.last().map_or(0, |lr| lr.char_ix),
                        para_ix: eff_para_ix,
                        field_ix: None,
                    });
                }
            }
        }
    }

    if !any_stripped {
        return None;
    }
    Some((para_styles, bullets, out_runs))
}

fn emit_shape_text(text: &ShapeText, out: &mut String) {
    emit_shape_text_runs(&text.runs, &text.fields, out);
}

fn emit_shape_text_runs(runs: &[TextRun], fields: &[TextField], out: &mut String) {
    out.push_str("<Text>");
    let mut cur_cp: Option<u32> = None;
    let mut cur_pp: Option<u32> = None;
    for r in runs {
        if cur_pp != Some(r.para_ix) {
            let _ = write!(out, "<pp IX=\"{}\"/>", r.para_ix);
            cur_pp = Some(r.para_ix);
        }
        if cur_cp != Some(r.char_ix) {
            let _ = write!(out, "<cp IX=\"{}\"/>", r.char_ix);
            cur_cp = Some(r.char_ix);
        }
        if let Some(fix) = r.field_ix {
            let display = if !r.text.is_empty() {
                r.text.as_str()
            } else {
                fields
                    .iter()
                    .find(|f| f.ix == fix)
                    .map(|f| f.cached.as_str())
                    .unwrap_or("")
            };
            let _ = write!(out, "<fld IX=\"{fix}\">{}</fld>", esc(display));
        } else {
            out.push_str(&esc(&r.text));
        }
    }
    out.push_str("</Text>");
}

fn emit_opaque_section(sec: &OpaqueSection, out: &mut String) {
    let _ = write!(out, "<Section N=\"{}\"", esc(&sec.name));
    if let Some(ix) = sec.ix {
        let _ = write!(out, " IX=\"{ix}\"");
    }
    out.push('>');
    for row in &sec.rows {
        out.push_str("<Row");
        if let Some(rt) = &row.row_type {
            let _ = write!(out, " T=\"{}\"", esc(rt));
        }
        if let Some(n) = &row.name {
            let _ = write!(out, " N=\"{}\"", esc(n));
        } else if let Some(ix) = row.ix {
            let _ = write!(out, " IX=\"{ix}\"");
        }
        if row.del {
            out.push_str(" Del=\"1\"");
        }
        out.push('>');
        for (name, cell) in &row.cells {
            emit_cell(name, cell, out);
        }
        out.push_str("</Row>");
    }
    out.push_str("</Section>");
}

fn emit_num_with_preserved(name: &str, v: f64, default_u: Unit, preserved: Option<&Cell>, out: &mut String) {
    let _ = write!(out, "<Cell N=\"{}\" V=\"{}\"", esc(name), fmt_f64(v));
    if let Some(c) = preserved {
        if c.unit != Unit::Num {
            let _ = write!(out, " U=\"{}\"", c.unit.as_vsdx());
        }
        if let Some(f) = &c.formula {
            let _ = write!(out, " F=\"{}\"", esc(f));
        }
        if let Some(e) = &c.err {
            let _ = write!(out, " E=\"{}\"", esc(e));
        }
        if c.del {
            out.push_str(" Del=\"1\"");
        }
    } else if default_u != Unit::Num && default_u != Unit::In {
        let _ = write!(out, " U=\"{}\"", default_u.as_vsdx());
    }
    out.push_str("/>");
}

fn emit_cell(name: &str, cell: &Cell, out: &mut String) {
    let _ = write!(out, "<Cell N=\"{}\"", esc(name));
    match &cell.val {
        CellVal::Empty => {}
        CellVal::Num(v) => {
            let _ = write!(out, " V=\"{}\"", fmt_f64(*v));
        }
        CellVal::Str(s) => {
            let _ = write!(out, " V=\"{}\"", esc(s));
        }
        CellVal::Bool(b) => {
            let _ = write!(out, " V=\"{}\"", u8::from(*b));
        }
    }
    if cell.unit != Unit::Num {
        let _ = write!(out, " U=\"{}\"", cell.unit.as_vsdx());
    }
    if let Some(f) = &cell.formula {
        let _ = write!(out, " F=\"{}\"", esc(f));
    }
    if let Some(e) = &cell.err {
        let _ = write!(out, " E=\"{}\"", esc(e));
    }
    if cell.del {
        out.push_str(" Del=\"1\"");
    }
    out.push_str("/>");
}

fn emit_str_cell(name: &str, v: &str, out: &mut String) {
    let _ = write!(out, "<Cell N=\"{}\" V=\"{}\" U=\"STR\"/>", esc(name), esc(v));
}

fn emit_bool_cell(name: &str, v: bool, out: &mut String) {
    let _ = write!(out, "<Cell N=\"{}\" V=\"{}\"/>", esc(name), u8::from(v));
}

fn color_alpha_frac(color: Color) -> Option<f64> {
    match color {
        Color::Rgba(rgba) => Some((rgba & 0xFF) as f64 / 255.0),
        Color::ThemeSlot { alpha, .. } => Some(alpha as f64 / 255.0),
        Color::PaletteIndex(_) => None,
    }
}

fn has_theme_content(theme: &Theme) -> bool {
    !theme.name.trim().is_empty()
        || !theme.major_font.trim().is_empty()
        || !theme.minor_font.trim().is_empty()
        || theme.colors.iter().any(|&c| c != 0)
}

/// Pre-computes Visio-canonical member -> container `DEPENDSON` formulas for every
/// member listed in any `Container` (`1`), `List` (`4`), or `Swimlane` (`4`) on a page.
fn collect_member_relationships(pool: &[Shape]) -> HashMap<ShapeId, String> {
    let mut map: HashMap<ShapeId, String> = HashMap::new();
    for container in pool {
        let role = match container.structure.kind {
            StructureKind::Container { .. } => 1,
            StructureKind::List { .. } | StructureKind::Swimlane { .. } => 4,
            StructureKind::None | StructureKind::Callout { .. } => continue,
        };
        for &mid in &container.structure.members {
            if mid != container.id {
                map.entry(mid).or_insert_with(|| {
                    format!("SUM(DEPENDSON({role},Sheet.{}!SheetRef()))", container.id)
                });
            }
        }
    }
    map
}

fn synthesize_shape_relationship(
    shape: &Shape,
    member_rels: &HashMap<ShapeId, String>,
) -> Option<String> {
    if let StructureKind::Callout { target: Some(tid) } = shape.structure.kind {
        if tid != shape.id {
            return Some(format!("SUM(DEPENDSON(2,Sheet.{tid}!SheetRef()))"));
        }
    }
    member_rels.get(&shape.id).cloned()
}

/// Percent-encodes a token for `User.AtriumDataGraphic` (`%`, `;`, `|`, `,`, `=`, `:`,
/// and ASCII control bytes `< 0x20` are encoded as `%XX`) so arbitrary UTF-8 strings
/// round-trip losslessly with zero external parser dependencies.
fn push_dg_token(out: &mut String, raw: &str) {
    for ch in raw.chars() {
        if (ch as u32) < 0x20 || matches!(ch, '%' | ';' | '|' | ',' | '=' | ':') {
            let _ = write!(out, "%{:02X}", ch as u32);
        } else {
            out.push(ch);
        }
    }
}

fn push_dg_color(out: &mut String, color: Color) {
    match color {
        Color::Rgba(v) => {
            let _ = write!(out, "r:{v:08X}");
        }
        Color::ThemeSlot { slot, tint, shade, alpha } => {
            let _ = write!(out, "t:{slot}:{tint}:{shade}:{alpha}");
        }
        Color::PaletteIndex(idx) => {
            let _ = write!(out, "p:{idx}");
        }
    }
}

/// Encodes `dg.rules` into a compact, zero-dependency `User.AtriumDataGraphic` value
/// strictly bounded to [`MAX_FORMULA_BYTES`] (`4096` bytes) for lossless `.vsdx` round-trip.
fn encode_atrium_data_graphic(dg: &DataGraphic) -> String {
    if dg.rules.is_empty() {
        return String::new();
    }
    let mut out = String::from("v1");
    let mut written = 0usize;
    for rule in dg.rules.iter().take(128) {
        let mut rec = String::new();
        match rule {
            DataGraphicRule::ColorByValue { prop, rules } => {
                rec.push_str("cbv|");
                push_dg_token(&mut rec, prop);
                rec.push('|');
                for (idx, (val, col)) in rules.iter().take(128).enumerate() {
                    if idx > 0 {
                        rec.push(',');
                    }
                    push_dg_token(&mut rec, val);
                    rec.push('=');
                    push_dg_color(&mut rec, *col);
                }
            }
            DataGraphicRule::TextCallout { prop, label } => {
                rec.push_str("txt|");
                push_dg_token(&mut rec, prop);
                rec.push('|');
                push_dg_token(&mut rec, label);
            }
            DataGraphicRule::DataBar { prop, min, max, color } => {
                if !min.is_finite() || !max.is_finite() {
                    continue;
                }
                rec.push_str("bar|");
                push_dg_token(&mut rec, prop);
                let _ = write!(rec, "|{}|{}|", fmt_f64(*min), fmt_f64(*max));
                push_dg_color(&mut rec, *color);
            }
            DataGraphicRule::IconSet { prop, thresholds } => {
                rec.push_str("ico|");
                push_dg_token(&mut rec, prop);
                rec.push('|');
                let mut first = true;
                for &t in thresholds.iter().take(64) {
                    if !t.is_finite() {
                        continue;
                    }
                    if !first {
                        rec.push(',');
                    }
                    first = false;
                    rec.push_str(&fmt_f64(t));
                }
            }
        }
        if out.len().saturating_add(1).saturating_add(rec.len()) > MAX_FORMULA_BYTES {
            break;
        }
        out.push(';');
        out.push_str(&rec);
        written += 1;
    }
    if written == 0 {
        String::new()
    } else {
        out
    }
}

fn fmt_f64(v: f64) -> String {
    if !v.is_finite() {
        return "0".into();
    }
    if v == 0.0 {
        return "0".into();
    }
    format!("{v}")
}

fn build_theme_xml(theme: &Theme) -> String {
    const SLOTS: [&str; 12] = [
        "dk1", "lt1", "dk2", "lt2", "accent1", "accent2", "accent3", "accent4", "accent5", "accent6", "hlink",
        "folHlink",
    ];
    let theme_name = if theme.name.trim().is_empty() {
        "Atrium"
    } else {
        theme.name.as_str()
    };
    let mut s = format!(
        "{XML_HEAD}<a:theme xmlns:a=\"{NS_DRAWINGML}\" name=\"{}\"><a:themeElements><a:clrScheme name=\"{}\">",
        esc(theme_name),
        esc(theme_name)
    );
    for (slot, &rgb) in SLOTS.iter().zip(theme.colors.iter()) {
        let _ = write!(s, "<a:{slot}><a:srgbClr val=\"{:06X}\"/></a:{slot}>", rgb & 0xFF_FFFF);
    }
    let _ = write!(
        s,
        "</a:clrScheme><a:fontScheme name=\"{}\">\
         <a:majorFont><a:latin typeface=\"{}\"/><a:ea typeface=\"\"/><a:cs typeface=\"\"/></a:majorFont>\
         <a:minorFont><a:latin typeface=\"{}\"/><a:ea typeface=\"\"/><a:cs typeface=\"\"/></a:minorFont>\
         </a:fontScheme><a:fmtScheme name=\"Atrium\"><a:fillStyleLst/><a:lnStyleLst/><a:effectStyleLst/><a:bgFillStyleLst/></a:fmtScheme>\
         </a:themeElements></a:theme>",
        esc(theme_name),
        esc(&theme.major_font),
        esc(&theme.minor_font)
    );
    s
}

fn ext_of_mime(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpeg",
        "image/gif" => "gif",
        "image/svg+xml" => "svg",
        "image/webp" => "webp",
        "image/bmp" => "bmp",
        "image/x-emf" | "image/emf" => "emf",
        "image/x-wmf" | "image/wmf" => "wmf",
        _ => "bin",
    }
}

fn mime_of_ext(ext: &str) -> &'static str {
    match ext {
        "png" => "image/png",
        "jpeg" | "jpg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "emf" => "image/x-emf",
        "wmf" => "image/x-wmf",
        _ => "application/octet-stream",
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
