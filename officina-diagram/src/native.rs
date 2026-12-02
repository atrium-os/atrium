//! Native `.odiagram` (`DocKind::Diagram = 4`) and `.ostencil` (`DocKind::Stencil = 5`)
//! binary container reader/writer (`docs/spec/officina-diagram.md` §4.1, §4.3).
//!
//! Every count, byte length, float finiteness, and OPC path is validated before
//! allocating; hostile or corrupt inputs always return `Err(NativeError)`, never panic.

use std::collections::BTreeMap;
use std::fmt;

use officina_core::container::{ContainerError, ContainerReader, ContainerWriter, DocKind, Limits};
use officina_core::wire::{Reader, WireError, Writer};

use crate::model::*;
use crate::units::Unit;

pub const CHUNK_DOC_META: u16 = 1;
pub const CHUNK_MASTERS: u16 = 2;
pub const CHUNK_PAGE: u16 = 3;
pub const CHUNK_MEDIA: u16 = 4;
pub const CHUNK_PREVIEW: u16 = 5;
pub const CHUNK_OPAQUE_VSDX: u16 = 6;
pub const CHUNK_COMMENTS: u16 = 8;
pub const CHUNK_GUIDES: u16 = 9;

const FORMAT_VERSION: u16 = 1;

#[derive(Debug)]
pub enum NativeError {
    Container(ContainerError),
    Wire(WireError),
    WrongKind { expected: DocKind, got: DocKind },
    Limit(&'static str),
    Invalid(&'static str),
}

impl fmt::Display for NativeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NativeError::Container(e) => write!(f, "container: {e}"),
            NativeError::Wire(e) => write!(f, "wire: {e}"),
            NativeError::WrongKind { expected, got } => write!(f, "wrong document kind: expected {expected:?}, got {got:?}"),
            NativeError::Limit(what) => write!(f, "limit exceeded: {what}"),
            NativeError::Invalid(what) => write!(f, "invalid data: {what}"),
        }
    }
}

impl std::error::Error for NativeError {}

impl From<ContainerError> for NativeError {
    fn from(e: ContainerError) -> Self {
        NativeError::Container(e)
    }
}

impl From<WireError> for NativeError {
    fn from(e: WireError) -> Self {
        NativeError::Wire(e)
    }
}

// ── Public Diagram & Stencil Container APIs ──────────────────────────────────

/// Serializes `doc` into an `.odiagram` Officina container (`DocKind::Diagram = 4`),
/// with optional pre-rendered PNG preview thumbnail (`CHUNK_PREVIEW`).
pub fn write_diagram(doc: &Diagram, preview_png: Option<&[u8]>) -> Result<Vec<u8>, NativeError> {
    if doc.pages.len() > MAX_PAGES {
        return Err(NativeError::Limit("pages"));
    }
    if doc.masters.len() > MAX_MASTERS {
        return Err(NativeError::Limit("masters"));
    }
    if doc.style_sheets.len() > MAX_STYLESHEETS {
        return Err(NativeError::Limit("style_sheets"));
    }
    if doc.media.len() > MAX_MEDIA_ITEMS {
        return Err(NativeError::Limit("media_items"));
    }

    let mut cw = ContainerWriter::new(Vec::new(), DocKind::Diagram)
        .map_err(|e| NativeError::Container(ContainerError::Io(e)))?;

    // 1. DOC_META
    let mut w = Writer::new();
    w.u16(FORMAT_VERSION);
    w.str(&doc.title);
    write_theme(&mut w, &doc.theme);
    w.var(doc.palette.len() as u64);
    for &c in &doc.palette {
        w.u32(c);
    }
    w.var(doc.face_names.len() as u64);
    for name in &doc.face_names {
        w.str(name);
    }
    w.var(doc.style_sheets.len() as u64);
    for ss in &doc.style_sheets {
        write_stylesheet(&mut w, ss);
    }
    write_cell_map(&mut w, &doc.doc_cells);
    w.u32(doc.next_id);
    cw.add(CHUNK_DOC_META, &w.into_bytes())
        .map_err(|e| NativeError::Container(ContainerError::Io(e)))?;

    // 2. MASTERS
    let mut mw = Writer::new();
    mw.u16(FORMAT_VERSION);
    mw.var(doc.masters.len() as u64);
    for m in &doc.masters {
        write_master(&mut mw, m);
    }
    cw.add(CHUNK_MASTERS, &mw.into_bytes())
        .map_err(|e| NativeError::Container(ContainerError::Io(e)))?;

    // 3. PAGE (one chunk per page for lazy loading)
    for p in &doc.pages {
        let mut pw = Writer::new();
        pw.u16(FORMAT_VERSION);
        write_page(&mut pw, p);
        cw.add(CHUNK_PAGE, &pw.into_bytes())
            .map_err(|e| NativeError::Container(ContainerError::Io(e)))?;
    }

    // 4. MEDIA (one chunk per media item)
    let mut media_total = 0usize;
    for item in &doc.media {
        if item.bytes.len() > MAX_MEDIA_BYTES {
            return Err(NativeError::Limit("media item bytes"));
        }
        media_total = media_total.saturating_add(item.bytes.len());
        if media_total > MAX_MEDIA_TOTAL {
            return Err(NativeError::Limit("media total bytes"));
        }
        let mut iw = Writer::new();
        iw.u32(item.id);
        iw.str(&item.mime);
        iw.u32(item.natural_w);
        iw.u32(item.natural_h);
        iw.bytes(&item.bytes);
        cw.add(CHUNK_MEDIA, &iw.into_bytes())
            .map_err(|e| NativeError::Container(ContainerError::Io(e)))?;
    }

    // 5. Optional PREVIEW PNG
    if let Some(png) = preview_png {
        if png.len() > MAX_MEDIA_BYTES {
            return Err(NativeError::Limit("preview png"));
        }
        cw.add(CHUNK_PREVIEW, png)
            .map_err(|e| NativeError::Container(ContainerError::Io(e)))?;
    }

    // 6. OPAQUE_VSDX (one chunk per inert OPC part)
    let mut opaque_total = 0usize;
    for part in &doc.opaque_parts {
        if !opc_path_ok(&part.path) {
            return Err(NativeError::Invalid("opaque part path"));
        }
        if part.data.len() > MAX_OPAQUE_PART_BYTES {
            return Err(NativeError::Limit("opaque part bytes"));
        }
        opaque_total = opaque_total.saturating_add(part.data.len());
        if opaque_total > MAX_OPAQUE_TOTAL_BYTES {
            return Err(NativeError::Limit("opaque total bytes"));
        }
        let mut ow = Writer::new();
        ow.str(&part.path);
        ow.str(&part.content_type);
        ow.bytes(&part.data);
        cw.add(CHUNK_OPAQUE_VSDX, &ow.into_bytes())
            .map_err(|e| NativeError::Container(ContainerError::Io(e)))?;
    }

    // 7. Optional COMMENTS (chunk tag 8; omitted when empty for full backwards compatibility)
    if !doc.comment_authors.is_empty() || !doc.comments.is_empty() {
        if doc.comment_authors.len() > MAX_COMMENT_AUTHORS {
            return Err(NativeError::Limit("comment_authors"));
        }
        for a in &doc.comment_authors {
            if a.name.len() > MAX_NAME_BYTES || a.initials.len() > MAX_NAME_BYTES {
                return Err(NativeError::Limit("comment_author_name"));
            }
        }
        let mut per_page: BTreeMap<PageId, usize> = BTreeMap::new();
        for c in &doc.comments {
            if !c.x_in.is_finite() || !c.y_in.is_finite() {
                return Err(NativeError::Invalid("non-finite comment coordinate"));
            }
            if c.text.len() > MAX_COMMENT_BYTES {
                return Err(NativeError::Limit("comment_bytes"));
            }
            if c.date_iso.len() > MAX_NAME_BYTES {
                return Err(NativeError::Limit("comment_date"));
            }
            let cnt = per_page.entry(c.page_id).or_insert(0);
            *cnt += 1;
            if *cnt > MAX_COMMENTS_PER_PAGE {
                return Err(NativeError::Limit("comments_per_page"));
            }
        }
        let mut cmw = Writer::new();
        cmw.u16(FORMAT_VERSION);
        cmw.var(doc.comment_authors.len() as u64);
        for a in &doc.comment_authors {
            write_comment_author(&mut cmw, a);
        }
        cmw.var(doc.comments.len() as u64);
        for c in &doc.comments {
            write_comment_entry(&mut cmw, c);
        }
        cw.add(CHUNK_COMMENTS, &cmw.into_bytes())
            .map_err(|e| NativeError::Container(ContainerError::Io(e)))?;
    }

    // 8. Optional GUIDES (chunk tag 9; omitted when all pages have empty guides)
    let pages_with_guides: Vec<&Page> = doc.pages.iter().filter(|p| !p.guides.is_empty()).collect();
    if !pages_with_guides.is_empty() {
        for p in &pages_with_guides {
            if p.guides.len() > MAX_GUIDES_PER_PAGE {
                return Err(NativeError::Limit("guides_per_page"));
            }
            for g in &p.guides {
                if !g.pos_in.is_finite() {
                    return Err(NativeError::Invalid("non-finite guide position"));
                }
            }
        }
        let mut gw = Writer::new();
        gw.u16(FORMAT_VERSION);
        gw.var(pages_with_guides.len() as u64);
        for p in &pages_with_guides {
            gw.u32(p.id);
            gw.var(p.guides.len() as u64);
            for g in &p.guides {
                write_guide(&mut gw, g);
            }
        }
        cw.add(CHUNK_GUIDES, &gw.into_bytes())
            .map_err(|e| NativeError::Container(ContainerError::Io(e)))?;
    }

    cw.finish().map_err(|e| NativeError::Container(ContainerError::Io(e)))
}

/// Reads an `.odiagram` container eagerly, enforcing every §4.3 ceiling.
pub fn read_diagram(bytes: &[u8]) -> Result<Diagram, NativeError> {
    LazyDiagram::open(bytes.to_vec())?.into_diagram()
}

/// Reads only the optional embedded preview PNG thumbnail without decoding pages.
pub fn read_preview(bytes: &[u8]) -> Result<Option<Vec<u8>>, NativeError> {
    let reader = ContainerReader::open(bytes, container_limits())?;
    if reader.kind != DocKind::Diagram {
        return Err(NativeError::WrongKind { expected: DocKind::Diagram, got: reader.kind });
    }
    for (idx, e) in reader.entries().iter().enumerate() {
        if e.kind == CHUNK_PREVIEW {
            let payload = reader.chunk(idx)?;
            if payload.len() > MAX_MEDIA_BYTES {
                return Err(NativeError::Limit("preview png"));
            }
            return Ok(Some(payload.to_vec()));
        }
    }
    Ok(None)
}

/// Lazy `.odiagram` reader that parses `DOC_META` + `MASTERS` upfront and decodes
/// individual `PAGE` chunks on demand via `ContainerReader` chunk offsets.
pub struct LazyDiagram {
    raw: Vec<u8>,
    doc: Diagram,
    page_chunk_indices: Vec<usize>,
    loaded_pages: Vec<Option<Page>>,
    page_guides: BTreeMap<PageId, Vec<Guide>>,
}

impl LazyDiagram {
    pub fn open(raw: Vec<u8>) -> Result<Self, NativeError> {
        let reader = ContainerReader::open(&raw, container_limits())?;
        if reader.kind != DocKind::Diagram {
            return Err(NativeError::WrongKind { expected: DocKind::Diagram, got: reader.kind });
        }

        let mut doc = Diagram::new();
        doc.pages.clear();
        let mut saw_meta = false;
        let mut saw_comments = false;
        let mut saw_guides = false;
        let mut page_chunk_indices = Vec::new();
        let mut page_guides: BTreeMap<PageId, Vec<Guide>> = BTreeMap::new();
        let mut media_total = 0usize;
        let mut opaque_total = 0usize;

        for (idx, e) in reader.entries().iter().enumerate() {
            match e.kind {
                CHUNK_DOC_META => {
                    let payload = reader.chunk(idx)?;
                    let mut r = Reader::new(payload);
                    let ver = r.u16()?;
                    if ver != FORMAT_VERSION {
                        return Err(NativeError::Invalid("unsupported diagram format version"));
                    }
                    doc.title = r.str("title", MAX_NAME_BYTES as u64)?.into();
                    doc.theme = read_theme(&mut r)?;
                    let pal_n = r.count("palette", 4_096, 4)?;
                    let mut palette = Vec::with_capacity(pal_n);
                    for _ in 0..pal_n {
                        palette.push(r.u32()?);
                    }
                    doc.palette = palette;
                    let fn_n = r.count("face_names", 4_096, 1)?;
                    let mut face_names = Vec::with_capacity(fn_n);
                    for _ in 0..fn_n {
                        face_names.push(r.str("face_name", MAX_NAME_BYTES as u64)?.into());
                    }
                    doc.face_names = face_names;
                    let ss_n = r.count("style_sheets", MAX_STYLESHEETS as u64, 4)?;
                    let mut style_sheets = Vec::with_capacity(ss_n);
                    for _ in 0..ss_n {
                        style_sheets.push(read_stylesheet(&mut r)?);
                    }
                    doc.style_sheets = style_sheets;
                    doc.doc_cells = read_cell_map(&mut r, MAX_OPAQUE_CELLS_PER_SHAPE)?;
                    doc.next_id = r.u32()?;
                    saw_meta = true;
                }
                CHUNK_MASTERS => {
                    let payload = reader.chunk(idx)?;
                    let mut r = Reader::new(payload);
                    let ver = r.u16()?;
                    if ver != FORMAT_VERSION {
                        return Err(NativeError::Invalid("unsupported masters format version"));
                    }
                    let mn = r.count("masters", MAX_MASTERS as u64, 4)?;
                    let mut masters = Vec::with_capacity(mn);
                    for _ in 0..mn {
                        masters.push(read_master(&mut r)?);
                    }
                    doc.masters = masters;
                }
                CHUNK_PAGE => {
                    if page_chunk_indices.len() >= MAX_PAGES {
                        return Err(NativeError::Limit("pages"));
                    }
                    page_chunk_indices.push(idx);
                }
                CHUNK_MEDIA => {
                    if doc.media.len() >= MAX_MEDIA_ITEMS {
                        return Err(NativeError::Limit("media_items"));
                    }
                    let payload = reader.chunk(idx)?;
                    let mut r = Reader::new(payload);
                    let id = r.u32()?;
                    let mime = r.str("mime", MAX_NAME_BYTES as u64)?.into();
                    let natural_w = r.u32()?;
                    let natural_h = r.u32()?;
                    let data = r.bytes("media", MAX_MEDIA_BYTES as u64)?;
                    media_total = media_total.saturating_add(data.len());
                    if media_total > MAX_MEDIA_TOTAL {
                        return Err(NativeError::Limit("media_total"));
                    }
                    doc.media.push(MediaItem { id, mime, bytes: data.to_vec(), natural_w, natural_h });
                }
                CHUNK_OPAQUE_VSDX => {
                    let payload = reader.chunk(idx)?;
                    let mut r = Reader::new(payload);
                    let path = r.str("opaque_path", MAX_NAME_BYTES as u64)?;
                    if !opc_path_ok(path) {
                        return Err(NativeError::Invalid("opaque part path"));
                    }
                    let content_type = r.str("opaque_ct", MAX_NAME_BYTES as u64)?.into();
                    let data = r.bytes("opaque_data", MAX_OPAQUE_PART_BYTES as u64)?;
                    opaque_total = opaque_total.saturating_add(data.len());
                    if opaque_total > MAX_OPAQUE_TOTAL_BYTES {
                        return Err(NativeError::Limit("opaque_total"));
                    }
                    doc.opaque_parts.push(OpaquePart { path: path.into(), content_type, data: data.to_vec() });
                }
                CHUNK_COMMENTS => {
                    if saw_comments {
                        return Err(NativeError::Invalid("duplicate CHUNK_COMMENTS"));
                    }
                    saw_comments = true;
                    let payload = reader.chunk(idx)?;
                    let mut r = Reader::new(payload);
                    let ver = r.u16()?;
                    if ver != FORMAT_VERSION {
                        return Err(NativeError::Invalid("unsupported comments format version"));
                    }
                    let an = r.count("comment_authors", MAX_COMMENT_AUTHORS as u64, 6)?;
                    let mut authors = Vec::with_capacity(an);
                    for _ in 0..an {
                        authors.push(read_comment_author(&mut r)?);
                    }
                    let max_total = (MAX_PAGES as u64).saturating_mul(MAX_COMMENTS_PER_PAGE as u64);
                    let cn = r.count("comments", max_total, 32)?;
                    let mut comments = Vec::with_capacity(cn);
                    let mut per_page: BTreeMap<PageId, usize> = BTreeMap::new();
                    for _ in 0..cn {
                        let entry = read_comment_entry(&mut r)?;
                        let cnt = per_page.entry(entry.page_id).or_insert(0);
                        *cnt += 1;
                        if *cnt > MAX_COMMENTS_PER_PAGE {
                            return Err(NativeError::Limit("comments_per_page"));
                        }
                        comments.push(entry);
                    }
                    doc.comment_authors = authors;
                    doc.comments = comments;
                }
                CHUNK_GUIDES => {
                    if saw_guides {
                        return Err(NativeError::Invalid("duplicate CHUNK_GUIDES"));
                    }
                    saw_guides = true;
                    let payload = reader.chunk(idx)?;
                    let mut r = Reader::new(payload);
                    let ver = r.u16()?;
                    if ver != FORMAT_VERSION {
                        return Err(NativeError::Invalid("unsupported guides format version"));
                    }
                    let pn = r.count("guide_pages", MAX_PAGES as u64, 5)?;
                    for _ in 0..pn {
                        let page_id = r.u32()?;
                        if page_guides.contains_key(&page_id) {
                            return Err(NativeError::Invalid("duplicate page_id in CHUNK_GUIDES"));
                        }
                        let gn = r.count("guides", MAX_GUIDES_PER_PAGE as u64, 13)?;
                        let mut guides = Vec::with_capacity(gn);
                        for _ in 0..gn {
                            guides.push(read_guide(&mut r)?);
                        }
                        page_guides.insert(page_id, guides);
                    }
                }
                CHUNK_PREVIEW => {}
                _ => {
                    // Forward-compatible: ignore unknown chunk kinds (CRC already validated by container if read).
                }
            }
        }
        if !saw_meta {
            return Err(NativeError::Invalid("missing DOC_META chunk"));
        }
        let loaded_pages = vec![None; page_chunk_indices.len()];
        Ok(LazyDiagram { raw, doc, page_chunk_indices, loaded_pages, page_guides })
    }

    pub fn page_count(&self) -> usize {
        self.page_chunk_indices.len()
    }

    pub fn metadata(&self) -> &Diagram {
        &self.doc
    }

    pub fn load_page(&mut self, page_idx: usize) -> Result<&Page, NativeError> {
        if page_idx >= self.page_chunk_indices.len() {
            return Err(NativeError::Invalid("page index out of bounds"));
        }
        if self.loaded_pages[page_idx].is_none() {
            let reader = ContainerReader::open(&self.raw, container_limits())?;
            let chunk_idx = self.page_chunk_indices[page_idx];
            let payload = reader.chunk(chunk_idx)?;
            let mut r = Reader::new(payload);
            let ver = r.u16()?;
            if ver != FORMAT_VERSION {
                return Err(NativeError::Invalid("unsupported page format version"));
            }
            let mut page = read_page(&mut r)?;
            if let Some(guides) = self.page_guides.get(&page.id) {
                page.guides = guides.clone();
            }
            self.loaded_pages[page_idx] = Some(page);
        }
        self.loaded_pages[page_idx]
            .as_ref()
            .ok_or(NativeError::Invalid("page failed to load"))
    }

    pub fn into_diagram(mut self) -> Result<Diagram, NativeError> {
        for i in 0..self.page_chunk_indices.len() {
            let _ = self.load_page(i)?;
        }
        self.doc.pages = self.loaded_pages.into_iter().flatten().collect();
        Ok(self.doc)
    }
}

/// Writes a standalone `.ostencil` container (`DocKind::Stencil = 5`).
pub fn write_stencil(stencil: &Stencil) -> Result<Vec<u8>, NativeError> {
    if stencil.masters.len() > MAX_MASTERS {
        return Err(NativeError::Limit("masters"));
    }
    if stencil.media.len() > MAX_MEDIA_ITEMS {
        return Err(NativeError::Limit("media_items"));
    }
    let mut cw = ContainerWriter::new(Vec::new(), DocKind::Stencil)
        .map_err(|e| NativeError::Container(ContainerError::Io(e)))?;

    let mut w = Writer::new();
    w.u16(FORMAT_VERSION);
    w.str(&stencil.name);
    write_theme(&mut w, &stencil.theme);
    cw.add(CHUNK_DOC_META, &w.into_bytes())
        .map_err(|e| NativeError::Container(ContainerError::Io(e)))?;

    let mut mw = Writer::new();
    mw.u16(FORMAT_VERSION);
    mw.var(stencil.masters.len() as u64);
    for m in &stencil.masters {
        write_master(&mut mw, m);
    }
    cw.add(CHUNK_MASTERS, &mw.into_bytes())
        .map_err(|e| NativeError::Container(ContainerError::Io(e)))?;

    let mut media_total = 0usize;
    for item in &stencil.media {
        if item.bytes.len() > MAX_MEDIA_BYTES {
            return Err(NativeError::Limit("media item bytes"));
        }
        media_total = media_total.saturating_add(item.bytes.len());
        if media_total > MAX_MEDIA_TOTAL {
            return Err(NativeError::Limit("media total bytes"));
        }
        let mut iw = Writer::new();
        iw.u32(item.id);
        iw.str(&item.mime);
        iw.u32(item.natural_w);
        iw.u32(item.natural_h);
        iw.bytes(&item.bytes);
        cw.add(CHUNK_MEDIA, &iw.into_bytes())
            .map_err(|e| NativeError::Container(ContainerError::Io(e)))?;
    }

    cw.finish().map_err(|e| NativeError::Container(ContainerError::Io(e)))
}

/// Reads a standalone `.ostencil` container (`DocKind::Stencil = 5`).
pub fn read_stencil(bytes: &[u8]) -> Result<Stencil, NativeError> {
    let reader = ContainerReader::open(bytes, container_limits())?;
    if reader.kind != DocKind::Stencil {
        return Err(NativeError::WrongKind { expected: DocKind::Stencil, got: reader.kind });
    }
    let mut stencil = Stencil::default();
    let mut saw_meta = false;
    let mut media_total = 0usize;
    for (idx, e) in reader.entries().iter().enumerate() {
        match e.kind {
            CHUNK_DOC_META => {
                let payload = reader.chunk(idx)?;
                let mut r = Reader::new(payload);
                let ver = r.u16()?;
                if ver != FORMAT_VERSION {
                    return Err(NativeError::Invalid("unsupported stencil format version"));
                }
                stencil.name = r.str("stencil_name", MAX_NAME_BYTES as u64)?.into();
                stencil.theme = read_theme(&mut r)?;
                saw_meta = true;
            }
            CHUNK_MASTERS => {
                let payload = reader.chunk(idx)?;
                let mut r = Reader::new(payload);
                let ver = r.u16()?;
                if ver != FORMAT_VERSION {
                    return Err(NativeError::Invalid("unsupported stencil masters version"));
                }
                let mn = r.count("masters", MAX_MASTERS as u64, 4)?;
                for _ in 0..mn {
                    stencil.masters.push(read_master(&mut r)?);
                }
            }
            CHUNK_MEDIA => {
                if stencil.media.len() >= MAX_MEDIA_ITEMS {
                    return Err(NativeError::Limit("media_items"));
                }
                let payload = reader.chunk(idx)?;
                let mut r = Reader::new(payload);
                let id = r.u32()?;
                let mime = r.str("mime", MAX_NAME_BYTES as u64)?.into();
                let natural_w = r.u32()?;
                let natural_h = r.u32()?;
                let data = r.bytes("media", MAX_MEDIA_BYTES as u64)?;
                media_total = media_total.saturating_add(data.len());
                if media_total > MAX_MEDIA_TOTAL {
                    return Err(NativeError::Limit("media_total"));
                }
                stencil.media.push(MediaItem { id, mime, bytes: data.to_vec(), natural_w, natural_h });
            }
            _ => {}
        }
    }
    if !saw_meta {
        return Err(NativeError::Invalid("missing DOC_META in stencil"));
    }
    Ok(stencil)
}

fn container_limits() -> Limits {
    Limits { max_chunk: (MAX_OPAQUE_PART_BYTES + 4096) as u32, max_chunks: 16_384 }
}

// ── Bounded Primitive Helpers (shared with journal.rs) ───────────────────────

pub(crate) fn read_f64(r: &mut Reader<'_>) -> Result<f64, WireError> {
    let v = r.f64()?;
    if !v.is_finite() {
        return Err(WireError::Invalid("non-finite f64"));
    }
    Ok(v)
}

pub(crate) fn write_f32(w: &mut Writer, v: f32) {
    w.u32(v.to_bits());
}

pub(crate) fn read_f32(r: &mut Reader<'_>) -> Result<f32, WireError> {
    let v = f32::from_bits(r.u32()?);
    if !v.is_finite() {
        return Err(WireError::Invalid("non-finite f32"));
    }
    Ok(v)
}

pub(crate) fn write_bool(w: &mut Writer, v: bool) {
    w.u8(u8::from(v));
}

pub(crate) fn read_bool(r: &mut Reader<'_>) -> Result<bool, WireError> {
    match r.u8()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(WireError::Invalid("bool")),
    }
}

pub(crate) fn write_opt_u32(w: &mut Writer, v: Option<u32>) {
    match v {
        None => w.u8(0),
        Some(x) => {
            w.u8(1);
            w.u32(x);
        }
    }
}

pub(crate) fn read_opt_u32(r: &mut Reader<'_>) -> Result<Option<u32>, WireError> {
    match r.u8()? {
        0 => Ok(None),
        1 => Ok(Some(r.u32()?)),
        _ => Err(WireError::Invalid("opt_u32")),
    }
}

pub(crate) fn write_opt_str(w: &mut Writer, v: Option<&str>) {
    match v {
        None => w.u8(0),
        Some(s) => {
            w.u8(1);
            w.str(s);
        }
    }
}

pub(crate) fn read_opt_str(r: &mut Reader<'_>, what: &'static str, max: u64) -> Result<Option<String>, WireError> {
    match r.u8()? {
        0 => Ok(None),
        1 => Ok(Some(r.str(what, max)?.into())),
        _ => Err(WireError::Invalid("opt_str")),
    }
}

fn write_color(w: &mut Writer, c: Color) {
    match c {
        Color::Rgba(v) => {
            w.u8(0);
            w.u32(v);
        }
        Color::ThemeSlot { slot, tint, shade, alpha } => {
            w.u8(1);
            w.u8(slot);
            w.ivar(tint as i64);
            w.ivar(shade as i64);
            w.u8(alpha);
        }
        Color::PaletteIndex(idx) => {
            w.u8(2);
            w.u16(idx);
        }
    }
}

fn read_color(r: &mut Reader<'_>) -> Result<Color, WireError> {
    match r.u8()? {
        0 => Ok(Color::Rgba(r.u32()?)),
        1 => {
            let slot = r.u8()?;
            let tint = i32::try_from(r.ivar()?).map_err(|_| WireError::Invalid("tint"))?;
            let shade = i32::try_from(r.ivar()?).map_err(|_| WireError::Invalid("shade"))?;
            let alpha = r.u8()?;
            Ok(Color::ThemeSlot { slot, tint, shade, alpha })
        }
        2 => Ok(Color::PaletteIndex(r.u16()?)),
        _ => Err(WireError::Invalid("color")),
    }
}

pub(crate) fn write_theme(w: &mut Writer, t: &Theme) {
    w.str(&t.name);
    for c in t.colors {
        w.u32(c);
    }
    w.str(&t.major_font);
    w.str(&t.minor_font);
}

pub(crate) fn read_theme(r: &mut Reader<'_>) -> Result<Theme, WireError> {
    let name = r.str("theme.name", MAX_NAME_BYTES as u64)?.into();
    let mut colors = [0u32; 12];
    for c in &mut colors {
        *c = r.u32()?;
    }
    let major_font = r.str("theme.major_font", MAX_NAME_BYTES as u64)?.into();
    let minor_font = r.str("theme.minor_font", MAX_NAME_BYTES as u64)?.into();
    Ok(Theme { name, colors, major_font, minor_font })
}

pub(crate) fn write_cell(w: &mut Writer, c: &Cell) {
    match &c.val {
        CellVal::Empty => w.u8(0),
        CellVal::Num(v) => {
            w.u8(1);
            w.f64(*v);
        }
        CellVal::Str(s) => {
            w.u8(2);
            w.str(s);
        }
        CellVal::Bool(b) => {
            w.u8(3);
            write_bool(w, *b);
        }
    }
    w.u8(c.unit as u8);
    write_opt_str(w, c.formula.as_deref());
    write_bool(w, c.del);
    write_opt_str(w, c.err.as_deref());
}

pub(crate) fn read_cell(r: &mut Reader<'_>) -> Result<Cell, WireError> {
    let val = match r.u8()? {
        0 => CellVal::Empty,
        1 => CellVal::Num(read_f64(r)?),
        2 => CellVal::Str(r.str("cell.str", MAX_FORMULA_BYTES as u64)?.into()),
        3 => CellVal::Bool(read_bool(r)?),
        _ => return Err(WireError::Invalid("cell_val")),
    };
    let unit = Unit::from_u8(r.u8()?).ok_or(WireError::Invalid("unit"))?;
    let formula = read_opt_str(r, "cell.formula", MAX_FORMULA_BYTES as u64)?;
    let del = read_bool(r)?;
    let err = read_opt_str(r, "cell.err", MAX_NAME_BYTES as u64)?;
    Ok(Cell { val, unit, formula, del, err })
}

fn write_cell_map(w: &mut Writer, map: &BTreeMap<String, Cell>) {
    w.var(map.len() as u64);
    for (k, v) in map {
        w.str(k);
        write_cell(w, v);
    }
}

fn read_cell_map(r: &mut Reader<'_>, max_entries: usize) -> Result<BTreeMap<String, Cell>, WireError> {
    let n = r.count("cell_map", max_entries as u64, 3)?;
    let mut map = BTreeMap::new();
    for _ in 0..n {
        let k = r.str("cell_key", MAX_NAME_BYTES as u64)?.into();
        let v = read_cell(r)?;
        map.insert(k, v);
    }
    Ok(map)
}

pub(crate) fn write_xform(w: &mut Writer, x: &Xform2D) {
    w.f64(x.pin_x);
    w.f64(x.pin_y);
    w.f64(x.loc_pin_x);
    w.f64(x.loc_pin_y);
    w.f64(x.width);
    w.f64(x.height);
    w.f64(x.angle);
    write_bool(w, x.flip_x);
    write_bool(w, x.flip_y);
}

pub(crate) fn read_xform(r: &mut Reader<'_>) -> Result<Xform2D, WireError> {
    Ok(Xform2D {
        pin_x: read_f64(r)?,
        pin_y: read_f64(r)?,
        loc_pin_x: read_f64(r)?,
        loc_pin_y: read_f64(r)?,
        width: read_f64(r)?,
        height: read_f64(r)?,
        angle: read_f64(r)?,
        flip_x: read_bool(r)?,
        flip_y: read_bool(r)?,
    })
}

pub(crate) fn write_line1d(w: &mut Writer, l: &Line1D) {
    w.f64(l.begin_x);
    w.f64(l.begin_y);
    w.f64(l.end_x);
    w.f64(l.end_y);
    w.u8(l.obj_type);
    w.u8(l.route_style);
    w.u8(l.route_ext);
    match l.line_jump_code {
        None => w.u8(0),
        Some(v) => {
            w.u8(1);
            w.u8(v);
        }
    }
    write_bool(w, l.shape_split);
    write_bool(w, l.shape_splittable);
}

pub(crate) fn read_line1d(r: &mut Reader<'_>) -> Result<Line1D, WireError> {
    let begin_x = read_f64(r)?;
    let begin_y = read_f64(r)?;
    let end_x = read_f64(r)?;
    let end_y = read_f64(r)?;
    let obj_type = r.u8()?;
    let route_style = r.u8()?;
    let route_ext = r.u8()?;
    let line_jump_code = match r.u8()? {
        0 => None,
        1 => Some(r.u8()?),
        _ => return Err(WireError::Invalid("line_jump_code")),
    };
    let shape_split = read_bool(r)?;
    let shape_splittable = read_bool(r)?;
    Ok(Line1D {
        begin_x,
        begin_y,
        end_x,
        end_y,
        obj_type,
        route_style,
        route_ext,
        line_jump_code,
        shape_split,
        shape_splittable,
    })
}

fn write_geom_section(w: &mut Writer, sec: &GeomSection) {
    w.u32(sec.ix);
    let flags = u8::from(sec.no_fill)
        | (u8::from(sec.no_line) << 1)
        | (u8::from(sec.no_show) << 2)
        | (u8::from(sec.no_snap) << 3)
        | (u8::from(sec.no_quick_drag) << 4)
        | (u8::from(sec.del) << 5);
    w.u8(flags);
    w.var(sec.rows.len() as u64);
    for row in &sec.rows {
        match row {
            GeomRow::MoveTo { x, y } => {
                w.u8(0);
                w.f64(*x);
                w.f64(*y);
            }
            GeomRow::LineTo { x, y } => {
                w.u8(1);
                w.f64(*x);
                w.f64(*y);
            }
            GeomRow::RelMoveTo { x, y } => {
                w.u8(2);
                w.f64(*x);
                w.f64(*y);
            }
            GeomRow::RelLineTo { x, y } => {
                w.u8(3);
                w.f64(*x);
                w.f64(*y);
            }
            GeomRow::ArcTo { x, y, a } => {
                w.u8(4);
                w.f64(*x);
                w.f64(*y);
                w.f64(*a);
            }
            GeomRow::EllipticalArcTo { x, y, a, b, c, d } => {
                w.u8(5);
                w.f64(*x);
                w.f64(*y);
                w.f64(*a);
                w.f64(*b);
                w.f64(*c);
                w.f64(*d);
            }
            GeomRow::RelEllipticalArcTo { x, y, a, b, c, d } => {
                w.u8(6);
                w.f64(*x);
                w.f64(*y);
                w.f64(*a);
                w.f64(*b);
                w.f64(*c);
                w.f64(*d);
            }
            GeomRow::Ellipse { x, y, a, b, c, d } => {
                w.u8(7);
                w.f64(*x);
                w.f64(*y);
                w.f64(*a);
                w.f64(*b);
                w.f64(*c);
                w.f64(*d);
            }
            GeomRow::RelCubBezTo { x, y, a, b, c, d } => {
                w.u8(8);
                w.f64(*x);
                w.f64(*y);
                w.f64(*a);
                w.f64(*b);
                w.f64(*c);
                w.f64(*d);
            }
            GeomRow::RelQuadBezTo { x, y, a, b } => {
                w.u8(9);
                w.f64(*x);
                w.f64(*y);
                w.f64(*a);
                w.f64(*b);
            }
            GeomRow::PolylineTo { x, y, x_rel, y_rel, pts } => {
                w.u8(10);
                w.f64(*x);
                w.f64(*y);
                write_bool(w, *x_rel);
                write_bool(w, *y_rel);
                w.var(pts.len() as u64);
                for &(px, py) in pts {
                    w.f64(px);
                    w.f64(py);
                }
            }
            GeomRow::NurbsTo { x, y, a, b, c, d, degree, x_rel, y_rel, pts } => {
                w.u8(11);
                w.f64(*x);
                w.f64(*y);
                w.f64(*a);
                w.f64(*b);
                w.f64(*c);
                w.f64(*d);
                w.u8(*degree);
                write_bool(w, *x_rel);
                write_bool(w, *y_rel);
                w.var(pts.len() as u64);
                for p in pts {
                    w.f64(p.x);
                    w.f64(p.y);
                    w.f64(p.knot);
                    w.f64(p.weight);
                }
            }
            GeomRow::SplineStart { x, y, a, b, c, d } => {
                w.u8(12);
                w.f64(*x);
                w.f64(*y);
                w.f64(*a);
                w.f64(*b);
                w.f64(*c);
                w.u8(*d);
            }
            GeomRow::SplineKnot { x, y, a } => {
                w.u8(13);
                w.f64(*x);
                w.f64(*y);
                w.f64(*a);
            }
            GeomRow::InfiniteLine { x, y, a, b } => {
                w.u8(14);
                w.f64(*x);
                w.f64(*y);
                w.f64(*a);
                w.f64(*b);
            }
            GeomRow::Preset { name, adj } => {
                w.u8(15);
                w.str(name);
                w.var(adj.len() as u64);
                for (k, v) in adj {
                    w.str(k);
                    w.ivar(*v);
                }
            }
        }
    }
}

fn read_geom_section(r: &mut Reader<'_>) -> Result<GeomSection, WireError> {
    let ix = r.u32()?;
    let flags = r.u8()?;
    let n = r.count("geom_rows", MAX_GEOM_ROWS as u64, 1)?;
    let mut rows = Vec::with_capacity(n);
    for _ in 0..n {
        let row = match r.u8()? {
            0 => GeomRow::MoveTo { x: read_f64(r)?, y: read_f64(r)? },
            1 => GeomRow::LineTo { x: read_f64(r)?, y: read_f64(r)? },
            2 => GeomRow::RelMoveTo { x: read_f64(r)?, y: read_f64(r)? },
            3 => GeomRow::RelLineTo { x: read_f64(r)?, y: read_f64(r)? },
            4 => GeomRow::ArcTo { x: read_f64(r)?, y: read_f64(r)?, a: read_f64(r)? },
            5 => GeomRow::EllipticalArcTo {
                x: read_f64(r)?,
                y: read_f64(r)?,
                a: read_f64(r)?,
                b: read_f64(r)?,
                c: read_f64(r)?,
                d: read_f64(r)?,
            },
            6 => GeomRow::RelEllipticalArcTo {
                x: read_f64(r)?,
                y: read_f64(r)?,
                a: read_f64(r)?,
                b: read_f64(r)?,
                c: read_f64(r)?,
                d: read_f64(r)?,
            },
            7 => GeomRow::Ellipse {
                x: read_f64(r)?,
                y: read_f64(r)?,
                a: read_f64(r)?,
                b: read_f64(r)?,
                c: read_f64(r)?,
                d: read_f64(r)?,
            },
            8 => GeomRow::RelCubBezTo {
                x: read_f64(r)?,
                y: read_f64(r)?,
                a: read_f64(r)?,
                b: read_f64(r)?,
                c: read_f64(r)?,
                d: read_f64(r)?,
            },
            9 => GeomRow::RelQuadBezTo {
                x: read_f64(r)?,
                y: read_f64(r)?,
                a: read_f64(r)?,
                b: read_f64(r)?,
            },
            10 => {
                let x = read_f64(r)?;
                let y = read_f64(r)?;
                let x_rel = read_bool(r)?;
                let y_rel = read_bool(r)?;
                let pn = r.count("polyline_pts", MAX_CTRL_PTS as u64, 16)?;
                let mut pts = Vec::with_capacity(pn);
                for _ in 0..pn {
                    pts.push((read_f64(r)?, read_f64(r)?));
                }
                GeomRow::PolylineTo { x, y, x_rel, y_rel, pts }
            }
            11 => {
                let x = read_f64(r)?;
                let y = read_f64(r)?;
                let a = read_f64(r)?;
                let b = read_f64(r)?;
                let c = read_f64(r)?;
                let d = read_f64(r)?;
                let degree = r.u8()?;
                let x_rel = read_bool(r)?;
                let y_rel = read_bool(r)?;
                let pn = r.count("nurbs_pts", MAX_CTRL_PTS as u64, 32)?;
                let mut pts = Vec::with_capacity(pn);
                for _ in 0..pn {
                    pts.push(NurbsPoint {
                        x: read_f64(r)?,
                        y: read_f64(r)?,
                        knot: read_f64(r)?,
                        weight: read_f64(r)?,
                    });
                }
                GeomRow::NurbsTo { x, y, a, b, c, d, degree, x_rel, y_rel, pts }
            }
            12 => GeomRow::SplineStart {
                x: read_f64(r)?,
                y: read_f64(r)?,
                a: read_f64(r)?,
                b: read_f64(r)?,
                c: read_f64(r)?,
                d: r.u8()?,
            },
            13 => GeomRow::SplineKnot { x: read_f64(r)?, y: read_f64(r)?, a: read_f64(r)? },
            14 => GeomRow::InfiniteLine { x: read_f64(r)?, y: read_f64(r)?, a: read_f64(r)?, b: read_f64(r)? },
            15 => {
                let name = r.str("preset.name", MAX_NAME_BYTES as u64)?.into();
                let an = r.count("preset.adj", 64, 2)?;
                let mut adj = Vec::with_capacity(an);
                for _ in 0..an {
                    let k = r.str("preset.adj_key", MAX_NAME_BYTES as u64)?.into();
                    let v = r.ivar()?;
                    adj.push((k, v));
                }
                GeomRow::Preset { name, adj }
            }
            _ => return Err(WireError::Invalid("geom_row")),
        };
        rows.push(row);
    }
    Ok(GeomSection {
        ix,
        no_fill: (flags & 1) != 0,
        no_line: (flags & 2) != 0,
        no_show: (flags & 4) != 0,
        no_snap: (flags & 8) != 0,
        no_quick_drag: (flags & 16) != 0,
        del: (flags & 32) != 0,
        rows,
    })
}

fn write_fill(w: &mut Writer, f: &Fill) {
    match f {
        Fill::None => w.u8(0),
        Fill::Solid(c) => {
            w.u8(1);
            write_color(w, *c);
        }
        Fill::Linear { stops, angle_deg } => {
            w.u8(2);
            w.f64(*angle_deg);
            w.var(stops.len() as u64);
            for s in stops {
                write_f32(w, s.pos);
                write_color(w, s.color);
            }
        }
        Fill::Radial { stops, cx, cy, radius } => {
            w.u8(3);
            w.f64(*cx);
            w.f64(*cy);
            w.f64(*radius);
            w.var(stops.len() as u64);
            for s in stops {
                write_f32(w, s.pos);
                write_color(w, s.color);
            }
        }
        Fill::Hatch { pattern, fg, bg, spacing_in } => {
            w.u8(4);
            w.u8(*pattern as u8);
            write_color(w, *fg);
            match bg {
                None => w.u8(0),
                Some(c) => {
                    w.u8(1);
                    write_color(w, *c);
                }
            }
            w.f64(*spacing_in);
        }
        Fill::Picture { media, crop } => {
            w.u8(5);
            w.u32(*media);
            for v in crop {
                w.f64(*v);
            }
        }
    }
}

fn read_fill(r: &mut Reader<'_>) -> Result<Fill, WireError> {
    match r.u8()? {
        0 => Ok(Fill::None),
        1 => Ok(Fill::Solid(read_color(r)?)),
        2 => {
            let angle_deg = read_f64(r)?;
            let n = r.count("gradient_stops", 256, 5)?;
            let mut stops = Vec::with_capacity(n);
            for _ in 0..n {
                stops.push(GradientStop { pos: read_f32(r)?, color: read_color(r)? });
            }
            Ok(Fill::Linear { stops, angle_deg })
        }
        3 => {
            let cx = read_f64(r)?;
            let cy = read_f64(r)?;
            let radius = read_f64(r)?;
            let n = r.count("gradient_stops", 256, 5)?;
            let mut stops = Vec::with_capacity(n);
            for _ in 0..n {
                stops.push(GradientStop { pos: read_f32(r)?, color: read_color(r)? });
            }
            Ok(Fill::Radial { stops, cx, cy, radius })
        }
        4 => {
            let pattern = HatchPattern::from_u8(r.u8()?).ok_or(WireError::Invalid("hatch"))?;
            let fg = read_color(r)?;
            let bg = match r.u8()? {
                0 => None,
                1 => Some(read_color(r)?),
                _ => return Err(WireError::Invalid("hatch_bg")),
            };
            let spacing_in = read_f64(r)?;
            Ok(Fill::Hatch { pattern, fg, bg, spacing_in })
        }
        5 => {
            let media = r.u32()?;
            let crop = [read_f64(r)?, read_f64(r)?, read_f64(r)?, read_f64(r)?];
            Ok(Fill::Picture { media, crop })
        }
        _ => Err(WireError::Invalid("fill")),
    }
}

fn write_stroke(w: &mut Writer, s: &Stroke) {
    match s.color {
        None => w.u8(0),
        Some(c) => {
            w.u8(1);
            write_color(w, c);
        }
    }
    w.f64(s.width_pt);
    w.u8(s.cap as u8);
    w.u8(s.join as u8);
    w.f64(s.miter_limit);
    match &s.dash {
        DashPattern::Solid => w.u8(0),
        DashPattern::Dash => w.u8(1),
        DashPattern::Dot => w.u8(2),
        DashPattern::DashDot => w.u8(3),
        DashPattern::DashDotDot => w.u8(4),
        DashPattern::LongDash => w.u8(5),
        DashPattern::Custom(lens, phase) => {
            w.u8(6);
            w.f64(*phase);
            w.var(lens.len() as u64);
            for &v in lens {
                w.f64(v);
            }
        }
    }
    w.u8(s.begin_arrow);
    w.u8(s.end_arrow);
    w.u8(s.begin_arrow_size);
    w.u8(s.end_arrow_size);
    w.f64(s.rounding_in);
}

fn read_stroke(r: &mut Reader<'_>) -> Result<Stroke, WireError> {
    let color = match r.u8()? {
        0 => None,
        1 => Some(read_color(r)?),
        _ => return Err(WireError::Invalid("stroke_color")),
    };
    let width_pt = read_f64(r)?;
    let cap = LineCap::from_u8(r.u8()?).ok_or(WireError::Invalid("line_cap"))?;
    let join = LineJoin::from_u8(r.u8()?).ok_or(WireError::Invalid("line_join"))?;
    let miter_limit = read_f64(r)?;
    let dash = match r.u8()? {
        0 => DashPattern::Solid,
        1 => DashPattern::Dash,
        2 => DashPattern::Dot,
        3 => DashPattern::DashDot,
        4 => DashPattern::DashDotDot,
        5 => DashPattern::LongDash,
        6 => {
            let phase = read_f64(r)?;
            let n = r.count("dash_custom", 64, 8)?;
            let mut lens = Vec::with_capacity(n);
            for _ in 0..n {
                lens.push(read_f64(r)?);
            }
            DashPattern::Custom(lens, phase)
        }
        _ => return Err(WireError::Invalid("dash")),
    };
    let begin_arrow = r.u8()?;
    let end_arrow = r.u8()?;
    let begin_arrow_size = r.u8()?;
    let end_arrow_size = r.u8()?;
    let rounding_in = read_f64(r)?;
    Ok(Stroke {
        color,
        width_pt,
        cap,
        join,
        miter_limit,
        dash,
        begin_arrow,
        end_arrow,
        begin_arrow_size,
        end_arrow_size,
        rounding_in,
    })
}

pub(crate) fn write_shape_style(w: &mut Writer, st: &ShapeStyle) {
    match &st.fill {
        None => w.u8(0),
        Some(f) => {
            w.u8(1);
            write_fill(w, f);
        }
    }
    match &st.stroke {
        None => w.u8(0),
        Some(s) => {
            w.u8(1);
            write_stroke(w, s);
        }
    }
    match &st.shadow {
        None => w.u8(0),
        Some(sh) => {
            w.u8(1);
            write_color(w, sh.color);
            w.f64(sh.offset_x_in);
            w.f64(sh.offset_y_in);
            w.f64(sh.blur_pt);
            write_f32(w, sh.opacity);
        }
    }
    match st.opacity {
        None => w.u8(0),
        Some(op) => {
            w.u8(1);
            write_f32(w, op);
        }
    }
    match st.text_bkgnd {
        None => w.u8(0),
        Some(c) => {
            w.u8(1);
            write_color(w, c);
        }
    }
    match st.text_margin_in {
        None => w.u8(0),
        Some(m) => {
            w.u8(1);
            for v in m {
                w.f64(v);
            }
        }
    }
    match st.v_align {
        None => w.u8(0),
        Some(va) => {
            w.u8(1);
            w.u8(va as u8);
        }
    }
    write_opt_u32(w, st.line_style);
    write_opt_u32(w, st.fill_style);
    write_opt_u32(w, st.text_style);
}

pub(crate) fn read_shape_style(r: &mut Reader<'_>) -> Result<ShapeStyle, WireError> {
    let fill = match r.u8()? {
        0 => None,
        1 => Some(read_fill(r)?),
        _ => return Err(WireError::Invalid("opt_fill")),
    };
    let stroke = match r.u8()? {
        0 => None,
        1 => Some(read_stroke(r)?),
        _ => return Err(WireError::Invalid("opt_stroke")),
    };
    let shadow = match r.u8()? {
        0 => None,
        1 => Some(Shadow {
            color: read_color(r)?,
            offset_x_in: read_f64(r)?,
            offset_y_in: read_f64(r)?,
            blur_pt: read_f64(r)?,
            opacity: read_f32(r)?,
        }),
        _ => return Err(WireError::Invalid("opt_shadow")),
    };
    let opacity = match r.u8()? {
        0 => None,
        1 => Some(read_f32(r)?),
        _ => return Err(WireError::Invalid("opt_opacity")),
    };
    let text_bkgnd = match r.u8()? {
        0 => None,
        1 => Some(read_color(r)?),
        _ => return Err(WireError::Invalid("opt_text_bkgnd")),
    };
    let text_margin_in = match r.u8()? {
        0 => None,
        1 => Some([read_f64(r)?, read_f64(r)?, read_f64(r)?, read_f64(r)?]),
        _ => return Err(WireError::Invalid("opt_text_margin")),
    };
    let v_align = match r.u8()? {
        0 => None,
        1 => Some(VAlign::from_u8(r.u8()?).ok_or(WireError::Invalid("valign"))?),
        _ => return Err(WireError::Invalid("opt_valign")),
    };
    let line_style = read_opt_u32(r)?;
    let fill_style = read_opt_u32(r)?;
    let text_style = read_opt_u32(r)?;
    Ok(ShapeStyle {
        fill,
        stroke,
        shadow,
        opacity,
        text_bkgnd,
        text_margin_in,
        v_align,
        line_style,
        fill_style,
        text_style,
    })
}

pub(crate) fn write_shape_text(w: &mut Writer, t: &ShapeText) {
    w.var(t.runs.len() as u64);
    for run in &t.runs {
        w.str(&run.text);
        w.u32(run.char_ix);
        w.u32(run.para_ix);
        write_opt_u32(w, run.field_ix);
    }
    w.var(t.char_styles.len() as u64);
    for cs in &t.char_styles {
        w.u32(cs.ix);
        w.str(&cs.font);
        w.f64(cs.size_pt);
        write_color(w, cs.color);
        let f = u8::from(cs.bold)
            | (u8::from(cs.italic) << 1)
            | (u8::from(cs.underline) << 2)
            | (u8::from(cs.strike) << 3);
        w.u8(f);
    }
    w.var(t.para_styles.len() as u64);
    for ps in &t.para_styles {
        w.u32(ps.ix);
        w.u8(ps.align as u8);
        w.f64(ps.indent_first_in);
        w.f64(ps.indent_left_in);
        w.f64(ps.indent_right_in);
        w.f64(ps.space_before_pt);
        w.f64(ps.space_after_pt);
        w.f64(ps.line_spacing);
    }
    w.var(t.tabs.len() as u64);
    for tab in &t.tabs {
        w.f64(tab.pos_in);
        w.u8(tab.align as u8);
    }
    w.var(t.fields.len() as u64);
    for fld in &t.fields {
        w.u32(fld.ix);
        w.str(&fld.formula);
        w.str(&fld.format);
        w.str(&fld.cached);
    }
    match &t.xform {
        None => w.u8(0),
        Some(xf) => {
            w.u8(1);
            w.f64(xf.pin_x);
            w.f64(xf.pin_y);
            w.f64(xf.loc_pin_x);
            w.f64(xf.loc_pin_y);
            w.f64(xf.width);
            w.f64(xf.height);
            w.f64(xf.angle);
        }
    }
}

pub(crate) fn read_shape_text(r: &mut Reader<'_>) -> Result<ShapeText, WireError> {
    let rn = r.count("text_runs", 65_536, 10)?;
    let mut runs = Vec::with_capacity(rn);
    let mut total_text = 0usize;
    for _ in 0..rn {
        let text = r.str("run.text", MAX_TEXT_PER_SHAPE as u64)?;
        total_text = total_text.saturating_add(text.len());
        if total_text > MAX_TEXT_PER_SHAPE {
            return Err(WireError::TooLong {
                what: "shape text",
                len: total_text as u64,
                max: MAX_TEXT_PER_SHAPE as u64,
            });
        }
        runs.push(TextRun {
            text: text.into(),
            char_ix: r.u32()?,
            para_ix: r.u32()?,
            field_ix: read_opt_u32(r)?,
        });
    }
    let cn = r.count("char_styles", 4_096, 14)?;
    let mut char_styles = Vec::with_capacity(cn);
    for _ in 0..cn {
        let ix = r.u32()?;
        let font = r.str("char.font", MAX_NAME_BYTES as u64)?.into();
        let size_pt = read_f64(r)?;
        let color = read_color(r)?;
        let f = r.u8()?;
        char_styles.push(CharStyle {
            ix,
            font,
            size_pt,
            color,
            bold: (f & 1) != 0,
            italic: (f & 2) != 0,
            underline: (f & 4) != 0,
            strike: (f & 8) != 0,
        });
    }
    let pn = r.count("para_styles", 4_096, 53)?;
    let mut para_styles = Vec::with_capacity(pn);
    for _ in 0..pn {
        para_styles.push(ParaStyle {
            ix: r.u32()?,
            align: HAlign::from_u8(r.u8()?).ok_or(WireError::Invalid("halign"))?,
            indent_first_in: read_f64(r)?,
            indent_left_in: read_f64(r)?,
            indent_right_in: read_f64(r)?,
            space_before_pt: read_f64(r)?,
            space_after_pt: read_f64(r)?,
            line_spacing: read_f64(r)?,
        });
    }
    let tn = r.count("tabs", 256, 9)?;
    let mut tabs = Vec::with_capacity(tn);
    for _ in 0..tn {
        tabs.push(TabStop {
            pos_in: read_f64(r)?,
            align: HAlign::from_u8(r.u8()?).ok_or(WireError::Invalid("tab_align"))?,
        });
    }
    let fn_n = r.count("fields", MAX_FIELDS_PER_SHAPE as u64, 7)?;
    let mut fields = Vec::with_capacity(fn_n);
    for _ in 0..fn_n {
        fields.push(TextField {
            ix: r.u32()?,
            formula: r.str("field.formula", MAX_FORMULA_BYTES as u64)?.into(),
            format: r.str("field.format", MAX_NAME_BYTES as u64)?.into(),
            cached: r.str("field.cached", MAX_TEXT_PER_SHAPE as u64)?.into(),
        });
    }
    let xform = match r.u8()? {
        0 => None,
        1 => Some(TextTransform {
            pin_x: read_f64(r)?,
            pin_y: read_f64(r)?,
            loc_pin_x: read_f64(r)?,
            loc_pin_y: read_f64(r)?,
            width: read_f64(r)?,
            height: read_f64(r)?,
            angle: read_f64(r)?,
        }),
        _ => return Err(WireError::Invalid("text_xform")),
    };
    Ok(ShapeText { runs, char_styles, para_styles, tabs, fields, xform })
}

fn write_opaque_section(w: &mut Writer, s: &OpaqueSection) {
    w.str(&s.name);
    write_opt_u32(w, s.ix);
    w.var(s.rows.len() as u64);
    for row in &s.rows {
        write_opt_u32(w, row.ix);
        write_opt_str(w, row.name.as_deref());
        write_opt_str(w, row.row_type.as_deref());
        write_bool(w, row.del);
        write_cell_map(w, &row.cells);
    }
}

fn read_opaque_section(r: &mut Reader<'_>, budget: &mut usize) -> Result<OpaqueSection, WireError> {
    let start = r.pos();
    let name = r.str("opaque_sec.name", MAX_NAME_BYTES as u64)?.into();
    let ix = read_opt_u32(r)?;
    let rn = r.count("opaque_rows", MAX_OPAQUE_CELLS_PER_SHAPE as u64, 5)?;
    let mut rows = Vec::with_capacity(rn);
    for _ in 0..rn {
        let row = OpaqueRow {
            ix: read_opt_u32(r)?,
            name: read_opt_str(r, "opaque_row.name", MAX_NAME_BYTES as u64)?,
            row_type: read_opt_str(r, "opaque_row.type", MAX_NAME_BYTES as u64)?,
            del: read_bool(r)?,
            cells: read_cell_map(r, MAX_OPAQUE_CELLS_PER_SHAPE)?,
        };
        rows.push(row);
    }
    let used = r.pos().saturating_sub(start);
    if used > *budget {
        return Err(WireError::TooLong {
            what: "opaque shape bytes",
            len: used as u64,
            max: MAX_OPAQUE_BYTES_PER_SHAPE as u64,
        });
    }
    *budget -= used;
    Ok(OpaqueSection { name, ix, rows })
}

pub(crate) fn write_shape(w: &mut Writer, s: &Shape) {
    w.u32(s.id);
    w.str(&s.name);
    write_opt_u32(w, s.master_id);
    write_opt_u32(w, s.master_shape_id);
    match s.kind {
        ShapeKind::Shape => w.u8(0),
        ShapeKind::Group => w.u8(1),
        ShapeKind::Guide => w.u8(2),
        ShapeKind::Foreign { media } => {
            w.u8(3);
            write_opt_u32(w, media);
        }
    }
    write_bool(w, s.is_1d);
    write_xform(w, &s.xform);
    match &s.line_1d {
        None => w.u8(0),
        Some(l) => {
            w.u8(1);
            write_line1d(w, l);
        }
    }
    w.var(s.geoms.len() as u64);
    for g in &s.geoms {
        write_geom_section(w, g);
    }
    write_shape_style(w, &s.style);
    write_shape_text(w, &s.text);

    w.var(s.connection_points.len() as u64);
    for cp in &s.connection_points {
        write_opt_u32(w, cp.ix);
        write_opt_str(w, cp.name.as_deref());
        w.f64(cp.x);
        w.f64(cp.y);
        w.f64(cp.dir_x);
        w.f64(cp.dir_y);
        w.u8(cp.kind);
        write_bool(w, cp.del);
    }
    w.var(s.controls.len() as u64);
    for ch in &s.controls {
        w.str(&ch.name);
        w.f64(ch.x);
        w.f64(ch.y);
        w.f64(ch.x_dyn);
        w.f64(ch.y_dyn);
        w.str(&ch.prompt);
    }
    w.var(s.layer_members.len() as u64);
    for &l in &s.layer_members {
        w.u32(l);
    }
    w.var(s.properties.len() as u64);
    for p in &s.properties {
        w.str(&p.name);
        w.str(&p.label);
        w.str(&p.prompt);
        w.u8(p.prop_type as u8);
        w.str(&p.format);
        w.str(&p.value);
        w.str(&p.sort_key);
        write_bool(w, p.invisible);
        write_bool(w, p.ask);
    }
    w.var(s.hyperlinks.len() as u64);
    for h in &s.hyperlinks {
        w.str(&h.name);
        w.str(&h.description);
        w.str(&h.address);
        w.str(&h.sub_address);
        write_bool(w, h.new_window);
    }
    match s.structure.kind {
        StructureKind::None => w.u8(0),
        StructureKind::Container { margin_in, lock_membership } => {
            w.u8(1);
            w.f64(margin_in);
            write_bool(w, lock_membership);
        }
        StructureKind::List { horizontal, spacing_in } => {
            w.u8(2);
            write_bool(w, horizontal);
            w.f64(spacing_in);
        }
        StructureKind::Swimlane { horizontal, header_in } => {
            w.u8(3);
            write_bool(w, horizontal);
            w.f64(header_in);
        }
        StructureKind::Callout { target } => {
            w.u8(4);
            write_opt_u32(w, target);
        }
    }
    w.var(s.structure.members.len() as u64);
    for &m in &s.structure.members {
        w.u32(m);
    }
    write_opt_str(w, s.structure.relationships.as_deref());

    match &s.data_graphic {
        None => w.u8(0),
        Some(dg) => {
            w.u8(1);
            write_opt_u32(w, dg.master_id);
            w.var(dg.rules.len() as u64);
            for rule in &dg.rules {
                match rule {
                    DataGraphicRule::ColorByValue { prop, rules } => {
                        w.u8(0);
                        w.str(prop);
                        w.var(rules.len() as u64);
                        for (v, c) in rules {
                            w.str(v);
                            write_color(w, *c);
                        }
                    }
                    DataGraphicRule::TextCallout { prop, label } => {
                        w.u8(1);
                        w.str(prop);
                        w.str(label);
                    }
                    DataGraphicRule::DataBar { prop, min, max, color } => {
                        w.u8(2);
                        w.str(prop);
                        w.f64(*min);
                        w.f64(*max);
                        write_color(w, *color);
                    }
                    DataGraphicRule::IconSet { prop, thresholds } => {
                        w.u8(3);
                        w.str(prop);
                        w.var(thresholds.len() as u64);
                        for &t in thresholds {
                            w.f64(t);
                        }
                    }
                }
            }
        }
    }

    w.var(s.children.len() as u64);
    for &cid in &s.children {
        w.u32(cid);
    }
    write_cell_map(w, &s.cells);
    write_cell_map(w, &s.opaque_cells);
    w.var(s.opaque_sections.len() as u64);
    for sec in &s.opaque_sections {
        write_opaque_section(w, sec);
    }
}

pub(crate) fn read_shape(r: &mut Reader<'_>) -> Result<Shape, WireError> {
    let mut page_budget = MAX_OPAQUE_XML_TOTAL;
    read_shape_budgeted(r, &mut page_budget)
}

fn read_shape_budgeted(r: &mut Reader<'_>, page_opaque_budget: &mut usize) -> Result<Shape, WireError> {
    let id = r.u32()?;
    let name = r.str("shape.name", MAX_NAME_BYTES as u64)?.into();
    let master_id = read_opt_u32(r)?;
    let master_shape_id = read_opt_u32(r)?;
    let kind = match r.u8()? {
        0 => ShapeKind::Shape,
        1 => ShapeKind::Group,
        2 => ShapeKind::Guide,
        3 => ShapeKind::Foreign { media: read_opt_u32(r)? },
        _ => return Err(WireError::Invalid("shape_kind")),
    };
    let is_1d = read_bool(r)?;
    let xform = read_xform(r)?;
    let line_1d = match r.u8()? {
        0 => None,
        1 => Some(read_line1d(r)?),
        _ => return Err(WireError::Invalid("opt_line1d")),
    };
    let gn = r.count("geoms", MAX_GEOM_SECTIONS as u64, 6)?;
    let mut geoms = Vec::with_capacity(gn);
    for _ in 0..gn {
        geoms.push(read_geom_section(r)?);
    }
    let style = read_shape_style(r)?;
    let text = read_shape_text(r)?;

    let cpn = r.count("connection_points", 1_024, 34)?;
    let mut connection_points = Vec::with_capacity(cpn);
    for _ in 0..cpn {
        connection_points.push(ConnectionPoint {
            ix: read_opt_u32(r)?,
            name: read_opt_str(r, "cp.name", MAX_NAME_BYTES as u64)?,
            x: read_f64(r)?,
            y: read_f64(r)?,
            dir_x: read_f64(r)?,
            dir_y: read_f64(r)?,
            kind: r.u8()?,
            del: read_bool(r)?,
        });
    }
    let chn = r.count("controls", 256, 34)?;
    let mut controls = Vec::with_capacity(chn);
    for _ in 0..chn {
        controls.push(ControlHandle {
            name: r.str("ctrl.name", MAX_NAME_BYTES as u64)?.into(),
            x: read_f64(r)?,
            y: read_f64(r)?,
            x_dyn: read_f64(r)?,
            y_dyn: read_f64(r)?,
            prompt: r.str("ctrl.prompt", MAX_NAME_BYTES as u64)?.into(),
        });
    }
    let ln = r.count("layer_members", MAX_LAYERS as u64, 4)?;
    let mut layer_members = Vec::with_capacity(ln);
    for _ in 0..ln {
        layer_members.push(r.u32()?);
    }
    let prn = r.count("properties", MAX_PROPS_PER_SHAPE as u64, 9)?;
    let mut properties = Vec::with_capacity(prn);
    for _ in 0..prn {
        properties.push(ShapeProperty {
            name: r.str("prop.name", MAX_NAME_BYTES as u64)?.into(),
            label: r.str("prop.label", MAX_NAME_BYTES as u64)?.into(),
            prompt: r.str("prop.prompt", MAX_NAME_BYTES as u64)?.into(),
            prop_type: PropType::from_u8(r.u8()?).ok_or(WireError::Invalid("prop_type"))?,
            format: r.str("prop.format", MAX_NAME_BYTES as u64)?.into(),
            value: r.str("prop.value", MAX_FORMULA_BYTES as u64)?.into(),
            sort_key: r.str("prop.sort_key", MAX_NAME_BYTES as u64)?.into(),
            invisible: read_bool(r)?,
            ask: read_bool(r)?,
        });
    }
    let hn = r.count("hyperlinks", 256, 5)?;
    let mut hyperlinks = Vec::with_capacity(hn);
    for _ in 0..hn {
        hyperlinks.push(Hyperlink {
            name: r.str("hl.name", MAX_NAME_BYTES as u64)?.into(),
            description: r.str("hl.desc", MAX_NAME_BYTES as u64)?.into(),
            address: r.str("hl.addr", MAX_FORMULA_BYTES as u64)?.into(),
            sub_address: r.str("hl.sub", MAX_NAME_BYTES as u64)?.into(),
            new_window: read_bool(r)?,
        });
    }
    let skind = match r.u8()? {
        0 => StructureKind::None,
        1 => StructureKind::Container { margin_in: read_f64(r)?, lock_membership: read_bool(r)? },
        2 => StructureKind::List { horizontal: read_bool(r)?, spacing_in: read_f64(r)? },
        3 => StructureKind::Swimlane { horizontal: read_bool(r)?, header_in: read_f64(r)? },
        4 => StructureKind::Callout { target: read_opt_u32(r)? },
        _ => return Err(WireError::Invalid("structure_kind")),
    };
    let mn = r.count("structure_members", MAX_SHAPES_PER_PAGE as u64, 4)?;
    let mut members = Vec::with_capacity(mn);
    for _ in 0..mn {
        members.push(r.u32()?);
    }
    let relationships = read_opt_str(r, "structure.rel", MAX_FORMULA_BYTES as u64)?;
    let structure = Structure { kind: skind, members, relationships };

    let data_graphic = match r.u8()? {
        0 => None,
        1 => {
            let master_id = read_opt_u32(r)?;
            let rn = r.count("dg_rules", 128, 2)?;
            let mut rules = Vec::with_capacity(rn);
            for _ in 0..rn {
                let rule = match r.u8()? {
                    0 => {
                        let prop = r.str("dg.prop", MAX_NAME_BYTES as u64)?.into();
                        let kn = r.count("dg.cbv", 128, 2)?;
                        let mut kv = Vec::with_capacity(kn);
                        for _ in 0..kn {
                            kv.push((r.str("dg.val", MAX_NAME_BYTES as u64)?.into(), read_color(r)?));
                        }
                        DataGraphicRule::ColorByValue { prop, rules: kv }
                    }
                    1 => DataGraphicRule::TextCallout {
                        prop: r.str("dg.prop", MAX_NAME_BYTES as u64)?.into(),
                        label: r.str("dg.label", MAX_NAME_BYTES as u64)?.into(),
                    },
                    2 => DataGraphicRule::DataBar {
                        prop: r.str("dg.prop", MAX_NAME_BYTES as u64)?.into(),
                        min: read_f64(r)?,
                        max: read_f64(r)?,
                        color: read_color(r)?,
                    },
                    3 => {
                        let prop = r.str("dg.prop", MAX_NAME_BYTES as u64)?.into();
                        let tn = r.count("dg.thresh", 64, 8)?;
                        let mut thresholds = Vec::with_capacity(tn);
                        for _ in 0..tn {
                            thresholds.push(read_f64(r)?);
                        }
                        DataGraphicRule::IconSet { prop, thresholds }
                    }
                    _ => return Err(WireError::Invalid("dg_rule")),
                };
                rules.push(rule);
            }
            Some(DataGraphic { master_id, rules })
        }
        _ => return Err(WireError::Invalid("opt_dg")),
    };

    let child_n = r.count("children", MAX_SHAPES_PER_PAGE as u64, 4)?;
    let mut children = Vec::with_capacity(child_n);
    for _ in 0..child_n {
        children.push(r.u32()?);
    }
    let cells = read_cell_map(r, MAX_OPAQUE_CELLS_PER_SHAPE)?;
    let opaque_start = r.pos();
    let opaque_cells = read_cell_map(r, MAX_OPAQUE_CELLS_PER_SHAPE)?;
    let opaque_cells_bytes = r.pos().saturating_sub(opaque_start);
    if opaque_cells_bytes > MAX_OPAQUE_BYTES_PER_SHAPE {
        return Err(WireError::TooLong {
            what: "opaque shape bytes",
            len: opaque_cells_bytes as u64,
            max: MAX_OPAQUE_BYTES_PER_SHAPE as u64,
        });
    }
    let osn = r.count("opaque_sections", 128, 3)?;
    let mut opaque_sections = Vec::with_capacity(osn);
    let mut shape_budget = MAX_OPAQUE_BYTES_PER_SHAPE - opaque_cells_bytes;
    for _ in 0..osn {
        opaque_sections.push(read_opaque_section(r, &mut shape_budget)?);
    }
    let total_shape_opaque = r.pos().saturating_sub(opaque_start);
    if total_shape_opaque > *page_opaque_budget {
        return Err(WireError::TooLong {
            what: "opaque xml total",
            len: total_shape_opaque as u64,
            max: MAX_OPAQUE_XML_TOTAL as u64,
        });
    }
    *page_opaque_budget -= total_shape_opaque;
    Ok(Shape {
        id,
        name,
        master_id,
        master_shape_id,
        kind,
        is_1d,
        xform,
        line_1d,
        geoms,
        style,
        text,
        connection_points,
        controls,
        layer_members,
        properties,
        hyperlinks,
        structure,
        data_graphic,
        children,
        cells,
        opaque_cells,
        opaque_sections,
    })
}

pub(crate) fn write_connect(w: &mut Writer, c: &Connect) {
    w.u32(c.from_sheet);
    w.str(&c.from_cell);
    w.ivar(c.from_part as i64);
    w.u32(c.to_sheet);
    w.str(&c.to_cell);
    w.ivar(c.to_part as i64);
}

pub(crate) fn read_connect(r: &mut Reader<'_>) -> Result<Connect, WireError> {
    Ok(Connect {
        from_sheet: r.u32()?,
        from_cell: r.str("connect.from", MAX_NAME_BYTES as u64)?.into(),
        from_part: i32::try_from(r.ivar()?).map_err(|_| WireError::Invalid("from_part"))?,
        to_sheet: r.u32()?,
        to_cell: r.str("connect.to", MAX_NAME_BYTES as u64)?.into(),
        to_part: i32::try_from(r.ivar()?).map_err(|_| WireError::Invalid("to_part"))?,
    })
}

pub(crate) fn write_layer(w: &mut Writer, l: &Layer) {
    w.u32(l.id);
    w.str(&l.name);
    write_opt_u32(w, l.color);
    let f = u8::from(l.visible)
        | (u8::from(l.print) << 1)
        | (u8::from(l.active) << 2)
        | (u8::from(l.lock) << 3)
        | (u8::from(l.snap) << 4)
        | (u8::from(l.glue) << 5);
    w.u8(f);
}

pub(crate) fn read_layer(r: &mut Reader<'_>) -> Result<Layer, WireError> {
    let id = r.u32()?;
    let name = r.str("layer.name", MAX_NAME_BYTES as u64)?.into();
    let color = read_opt_u32(r)?;
    let f = r.u8()?;
    Ok(Layer {
        id,
        name,
        color,
        visible: (f & 1) != 0,
        print: (f & 2) != 0,
        active: (f & 4) != 0,
        lock: (f & 8) != 0,
        snap: (f & 16) != 0,
        glue: (f & 32) != 0,
    })
}

pub(crate) fn write_page_routing(w: &mut Writer, pr: &PageRouting) {
    w.u8(pr.route_style);
    w.u8(pr.route_ext);
    w.u8(pr.line_jump_code);
    w.u8(pr.line_jump_style);
    w.f64(pr.line_jump_factor_x);
    w.f64(pr.line_jump_factor_y);
    w.f64(pr.avenue_size_x);
    w.f64(pr.avenue_size_y);
}

pub(crate) fn read_page_routing(r: &mut Reader<'_>) -> Result<PageRouting, WireError> {
    Ok(PageRouting {
        route_style: r.u8()?,
        route_ext: r.u8()?,
        line_jump_code: r.u8()?,
        line_jump_style: r.u8()?,
        line_jump_factor_x: read_f64(r)?,
        line_jump_factor_y: read_f64(r)?,
        avenue_size_x: read_f64(r)?,
        avenue_size_y: read_f64(r)?,
    })
}

pub(crate) fn write_page(w: &mut Writer, p: &Page) {
    w.u32(p.id);
    w.str(&p.name);
    w.f64(p.width_in);
    w.f64(p.height_in);
    w.f64(p.page_scale);
    w.f64(p.drawing_scale);
    w.u8(p.unit as u8);
    write_bool(w, p.is_background);
    write_opt_u32(w, p.back_page);
    write_bool(w, p.auto_expand);
    w.f64(p.grid_spacing_in);
    write_page_routing(w, &p.routing);
    w.var(p.layers.len() as u64);
    for l in &p.layers {
        write_layer(w, l);
    }
    w.var(p.shapes.len() as u64);
    for s in &p.shapes {
        write_shape(w, s);
    }
    w.var(p.top_level.len() as u64);
    for &id in &p.top_level {
        w.u32(id);
    }
    w.var(p.connects.len() as u64);
    for c in &p.connects {
        write_connect(w, c);
    }
    write_cell_map(w, &p.cells);
    w.var(p.opaque_sections.len() as u64);
    for sec in &p.opaque_sections {
        write_opaque_section(w, sec);
    }
}

pub(crate) fn read_page(r: &mut Reader<'_>) -> Result<Page, WireError> {
    let id = r.u32()?;
    let name = r.str("page.name", MAX_NAME_BYTES as u64)?.into();
    let width_in = read_f64(r)?;
    let height_in = read_f64(r)?;
    let page_scale = read_f64(r)?;
    let drawing_scale = read_f64(r)?;
    let unit = Unit::from_u8(r.u8()?).ok_or(WireError::Invalid("page.unit"))?;
    let is_background = read_bool(r)?;
    let back_page = read_opt_u32(r)?;
    let auto_expand = read_bool(r)?;
    let grid_spacing_in = read_f64(r)?;
    let routing = read_page_routing(r)?;
    let ln = r.count("layers", MAX_LAYERS as u64, 6)?;
    let mut layers = Vec::with_capacity(ln);
    for _ in 0..ln {
        layers.push(read_layer(r)?);
    }
    let sn = r.count("shapes", MAX_SHAPES_PER_PAGE as u64, 32)?;
    let mut shapes = Vec::with_capacity(sn);
    let mut page_opaque_budget = MAX_OPAQUE_XML_TOTAL;
    for _ in 0..sn {
        shapes.push(read_shape_budgeted(r, &mut page_opaque_budget)?);
    }
    // Maintain canonical sorted unique ShapeId order so binary_search_by_key always holds.
    shapes.sort_by_key(|s| s.id);
    if shapes.windows(2).any(|w| w[0].id == w[1].id) {
        return Err(WireError::Invalid("duplicate shape_id"));
    }
    let tn = r.count("top_level", MAX_SHAPES_PER_PAGE as u64, 4)?;
    let mut top_level = Vec::with_capacity(tn);
    for _ in 0..tn {
        top_level.push(r.u32()?);
    }
    let cn = r.count("connects", MAX_CONNECTS as u64, 10)?;
    let mut connects = Vec::with_capacity(cn);
    for _ in 0..cn {
        connects.push(read_connect(r)?);
    }
    let cells = read_cell_map(r, MAX_OPAQUE_CELLS_PER_SHAPE)?;
    let osn = r.count("page.opaque_sections", 128, 3)?;
    let mut opaque_sections = Vec::with_capacity(osn);
    let mut budget = MAX_OPAQUE_BYTES_PER_SHAPE.min(page_opaque_budget);
    for _ in 0..osn {
        opaque_sections.push(read_opaque_section(r, &mut budget)?);
    }
    Ok(Page {
        id,
        name,
        width_in,
        height_in,
        page_scale,
        drawing_scale,
        unit,
        is_background,
        back_page,
        auto_expand,
        grid_spacing_in,
        routing,
        layers,
        shapes,
        top_level,
        connects,
        guides: Vec::new(),
        cells,
        opaque_sections,
    })
}

fn write_stylesheet(w: &mut Writer, ss: &StyleSheet) {
    w.u32(ss.id);
    w.str(&ss.name);
    write_opt_u32(w, ss.line_style);
    write_opt_u32(w, ss.fill_style);
    write_opt_u32(w, ss.text_style);
    write_shape_style(w, &ss.style);
    write_cell_map(w, &ss.cells);
}

fn read_stylesheet(r: &mut Reader<'_>) -> Result<StyleSheet, WireError> {
    Ok(StyleSheet {
        id: r.u32()?,
        name: r.str("ss.name", MAX_NAME_BYTES as u64)?.into(),
        line_style: read_opt_u32(r)?,
        fill_style: read_opt_u32(r)?,
        text_style: read_opt_u32(r)?,
        style: read_shape_style(r)?,
        cells: read_cell_map(r, MAX_OPAQUE_CELLS_PER_SHAPE)?,
    })
}

pub(crate) fn write_master(w: &mut Writer, m: &Master) {
    w.u32(m.id);
    w.str(&m.name);
    w.str(&m.prompt);
    w.str(&m.unique_id);
    w.u8(m.master_type as u8);
    w.var(m.shapes.len() as u64);
    for s in &m.shapes {
        write_shape(w, s);
    }
    w.var(m.root_shapes.len() as u64);
    for &id in &m.root_shapes {
        w.u32(id);
    }
    match &m.icon_png {
        None => w.u8(0),
        Some(png) => {
            w.u8(1);
            w.bytes(png);
        }
    }
}

pub(crate) fn read_master(r: &mut Reader<'_>) -> Result<Master, WireError> {
    let id = r.u32()?;
    let name = r.str("master.name", MAX_NAME_BYTES as u64)?.into();
    let prompt = r.str("master.prompt", MAX_NAME_BYTES as u64)?.into();
    let unique_id = r.str("master.uid", MAX_NAME_BYTES as u64)?.into();
    let master_type = MasterType::from_u8(r.u8()?).ok_or(WireError::Invalid("master_type"))?;
    let sn = r.count("master.shapes", 4_096, 32)?;
    let mut shapes = Vec::with_capacity(sn);
    for _ in 0..sn {
        shapes.push(read_shape(r)?);
    }
    let rn = r.count("master.roots", 4_096, 4)?;
    let mut root_shapes = Vec::with_capacity(rn);
    for _ in 0..rn {
        root_shapes.push(r.u32()?);
    }
    let icon_png = match r.u8()? {
        0 => None,
        1 => Some(r.bytes("master.icon", MAX_MEDIA_BYTES as u64)?.to_vec()),
        _ => return Err(WireError::Invalid("master.icon")),
    };
    Ok(Master { id, name, prompt, unique_id, master_type, shapes, root_shapes, icon_png })
}

pub(crate) fn write_comment_author(w: &mut Writer, a: &CommentAuthor) {
    w.u32(a.id);
    w.str(&a.name);
    w.str(&a.initials);
}

pub(crate) fn read_comment_author(r: &mut Reader<'_>) -> Result<CommentAuthor, WireError> {
    let id = r.u32()?;
    let name = r.str("comment_author.name", MAX_NAME_BYTES as u64)?.into();
    let initials = r.str("comment_author.initials", MAX_NAME_BYTES as u64)?.into();
    Ok(CommentAuthor { id, name, initials })
}

pub(crate) fn write_comment_entry(w: &mut Writer, c: &CommentEntry) {
    w.u32(c.id);
    w.u32(c.page_id);
    write_opt_u32(w, c.shape_id);
    w.u32(c.author_id);
    w.f64(c.x_in);
    w.f64(c.y_in);
    w.str(&c.date_iso);
    w.str(&c.text);
    write_bool(w, c.resolved);
}

pub(crate) fn read_comment_entry(r: &mut Reader<'_>) -> Result<CommentEntry, WireError> {
    let id = r.u32()?;
    let page_id = r.u32()?;
    let shape_id = read_opt_u32(r)?;
    let author_id = r.u32()?;
    let x_in = read_f64(r)?;
    let y_in = read_f64(r)?;
    let date_iso = r.str("comment.date_iso", MAX_NAME_BYTES as u64)?.into();
    let text = r.str("comment.text", MAX_COMMENT_BYTES as u64)?.into();
    let resolved = read_bool(r)?;
    Ok(CommentEntry {
        id,
        page_id,
        shape_id,
        author_id,
        x_in,
        y_in,
        date_iso,
        text,
        resolved,
    })
}

pub(crate) fn write_guide(w: &mut Writer, g: &Guide) {
    w.u32(g.id);
    w.u8(g.axis as u8);
    w.f64(g.pos_in);
}

pub(crate) fn read_guide(r: &mut Reader<'_>) -> Result<Guide, WireError> {
    let id = r.u32()?;
    let axis = GuideAxis::from_u8(r.u8()?).ok_or(WireError::Invalid("guide_axis"))?;
    let pos_in = read_f64(r)?;
    Ok(Guide { id, axis, pos_in })
}
