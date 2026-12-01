//! In-process `.odiagram` embedding support for `officina-text`
//! (`docs/spec/officina-diagram.md` §7.2, §9 D6; Officina D3).
//!
//! Because `officina-diagram` depends on `officina-text` for rich shape text,
//! `officina-text` cannot depend directly on `officina-diagram`. Mirroring
//! [`crate::picture`], apps (`atrium-write`) and PDF export (`officina-pdf`)
//! install a process-wide [`DiagramRenderer`] backed by `officina-diagram`.
//!
//! Structural validation (container magic, `DocKind::Diagram`, CRC-32, bounds,
//! and target page existence) always runs in-process on `officina-core`, even
//! before a renderer is installed; when a renderer is installed, full model
//! validation (`officina_diagram::native::LazyDiagram`) also runs before any
//! payload enters a document.

use std::fmt;
use std::sync::{Arc, OnceLock};

use officina_core::container::{ContainerError, ContainerReader, DocKind, Limits};

use crate::layout::Fonts;
use crate::model::{Dash, PathCmd};
use crate::paint::Item;

/// Maximum embedded diagrams stored in one Write document.
pub const MAX_DIAGRAMS: usize = 4_096;
/// Maximum size in bytes of a single embedded `.odiagram` payload (matches
/// `native::MAX_IMAGE_BYTES` so every `DIAGRAM` chunk stays inside container limits).
pub const MAX_DIAGRAM_BYTES: u64 = 48 << 20;
/// Maximum chunks permitted inside an embedded `.odiagram` container.
const MAX_DIAGRAM_CHUNKS: u64 = 16_384;

const CHUNK_DOC_META: u16 = 1;
const CHUNK_PAGE: u16 = 3;

/// Why an embedded `.odiagram` payload was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagramError {
    Empty,
    TooLarge,
    Container(String),
    WrongKind(DocKind),
    MissingMeta,
    PageOutOfBounds { page_index: u32, page_count: usize },
    Invalid(String),
}

impl fmt::Display for DiagramError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DiagramError::Empty => write!(f, "empty diagram payload"),
            DiagramError::TooLarge => write!(f, "diagram payload exceeds limit"),
            DiagramError::Container(e) => write!(f, "invalid diagram container: {e}"),
            DiagramError::WrongKind(k) => write!(f, "expected DocKind::Diagram, got {k:?}"),
            DiagramError::MissingMeta => write!(f, "diagram missing DOC_META chunk"),
            DiagramError::PageOutOfBounds { page_index, page_count } => {
                write!(f, "diagram page index {page_index} out of bounds ({page_count} pages)")
            }
            DiagramError::Invalid(e) => write!(f, "invalid diagram: {e}"),
        }
    }
}

impl std::error::Error for DiagramError {}

impl From<ContainerError> for DiagramError {
    fn from(e: ContainerError) -> Self {
        DiagramError::Container(e.to_string())
    }
}

/// Validated embedded `.odiagram` container bytes and the 0-based page index
/// rendered inside the Write document frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagramData {
    bytes: Arc<[u8]>,
    page_index: u32,
}

impl DiagramData {
    /// Validates `bytes` as a bounded `.odiagram` container (`DocKind::Diagram`)
    /// containing `page_index`, verifying chunk CRCs and (when a [`DiagramRenderer`]
    /// is installed) running full `officina-diagram` schema validation.
    pub fn new(bytes: impl Into<Arc<[u8]>>, page_index: u32) -> Result<DiagramData, DiagramError> {
        let bytes: Arc<[u8]> = bytes.into();
        if bytes.is_empty() {
            return Err(DiagramError::Empty);
        }
        if bytes.len() as u64 > MAX_DIAGRAM_BYTES {
            return Err(DiagramError::TooLarge);
        }
        let limits = Limits {
            max_chunk: (MAX_DIAGRAM_BYTES as u32).saturating_add(4096),
            max_chunks: MAX_DIAGRAM_CHUNKS,
        };
        let reader = ContainerReader::open(&bytes, limits)?;
        if reader.kind != DocKind::Diagram {
            return Err(DiagramError::WrongKind(reader.kind));
        }

        let mut meta_chunk = None;
        let mut page_chunks = Vec::new();
        for (idx, entry) in reader.entries().iter().enumerate() {
            match entry.kind {
                CHUNK_DOC_META => {
                    if meta_chunk.is_none() {
                        meta_chunk = Some(idx);
                    }
                }
                CHUNK_PAGE => page_chunks.push(idx),
                _ => {}
            }
        }
        let Some(meta_idx) = meta_chunk else {
            return Err(DiagramError::MissingMeta);
        };
        // Verify DOC_META chunk CRC.
        let _ = reader.chunk(meta_idx)?;
        let Some(&page_chunk_idx) = page_chunks.get(page_index as usize) else {
            return Err(DiagramError::PageOutOfBounds {
                page_index,
                page_count: page_chunks.len(),
            });
        };
        // Verify target PAGE chunk CRC.
        let _ = reader.chunk(page_chunk_idx)?;

        // When the full diagram engine is installed in-process, validate the
        // decoded metadata and target page against every `officina-diagram` ceiling.
        if let Some(r) = renderer() {
            r.validate(&bytes, page_index).map_err(DiagramError::Invalid)?;
        }

        Ok(DiagramData { bytes, page_index })
    }

    /// Raw validated `.odiagram` container bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Shared handle to the raw validated `.odiagram` bytes.
    pub fn bytes_arc(&self) -> Arc<[u8]> {
        Arc::clone(&self.bytes)
    }

    /// 0-based page index within the embedded `.odiagram` document.
    pub fn page_index(&self) -> u32 {
        self.page_index
    }
}

/// Process-wide vector renderer for embedded `.odiagram` payloads, installed
/// by `atrium-write` and `officina-pdf`.
pub trait DiagramRenderer: Send + Sync {
    /// Validates `.odiagram` `bytes` and `page_index` with the full diagram engine.
    fn validate(&self, bytes: &[u8], page_index: u32) -> Result<(), String>;

    /// Renders `page_index` of `bytes` into `out` as [`Item`] primitives mapped
    /// into the frame `(x, y, w, h)` in layout units (top-left Y-down).
    #[allow(clippy::too_many_arguments)]
    fn paint(
        &self,
        bytes: &[u8],
        page_index: u32,
        x: i64,
        y: i64,
        w: i64,
        h: i64,
        fonts: &dyn Fonts,
        out: &mut Vec<Item>,
    );
}

static RENDERER: OnceLock<Box<dyn DiagramRenderer>> = OnceLock::new();

/// Installs `r` as the process-wide embedded diagram renderer.
/// Returns `false` if one was already installed.
pub fn install(r: Box<dyn DiagramRenderer>) -> bool {
    RENDERER.set(r).is_ok()
}

/// Returns the installed diagram renderer, if any.
pub fn renderer() -> Option<&'static dyn DiagramRenderer> {
    RENDERER.get().map(|b| b.as_ref())
}

/// Emits a subtle framed vector placeholder when no diagram renderer is
/// installed or a diagram fails to render. Never panics.
pub fn paint_placeholder(out: &mut Vec<Item>, x: i64, y: i64, w: i64, h: i64) {
    if w <= 0 || h <= 0 {
        return;
    }
    let cmds = vec![
        PathCmd::Move(x, y),
        PathCmd::Line(x + w, y),
        PathCmd::Line(x + w, y + h),
        PathCmd::Line(x, y + h),
        PathCmd::Close,
    ];
    out.push(Item::Path {
        cmds,
        fill: Some(0xF5F7FA),
        line: Some((0x9AA5B1, crate::LU / 2, Dash::Dash)),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use officina_core::container::ContainerWriter;
    use officina_core::history::Op;

    fn minimal_odiagram(pages: usize) -> Vec<u8> {
        let mut cw = ContainerWriter::new(Vec::new(), DocKind::Diagram).unwrap();
        cw.add(CHUNK_DOC_META, b"meta").unwrap();
        for i in 0..pages {
            cw.add(CHUNK_PAGE, format!("page-{i}").as_bytes()).unwrap();
        }
        cw.finish().unwrap()
    }

    #[test]
    fn validates_container_kind_crc_and_page_bounds() {
        let ok = minimal_odiagram(2);
        let d0 = DiagramData::new(ok.clone(), 0).unwrap();
        assert_eq!(d0.page_index(), 0);
        assert_eq!(d0.bytes(), ok.as_slice());
        assert!(DiagramData::new(ok.clone(), 1).is_ok());

        // Page index out of bounds
        assert!(matches!(
            DiagramData::new(ok.clone(), 2),
            Err(DiagramError::PageOutOfBounds { page_index: 2, page_count: 2 })
        ));
        // Empty payload
        assert_eq!(DiagramData::new(Vec::new(), 0), Err(DiagramError::Empty));
        // Corrupt magic / truncated bytes
        assert!(DiagramData::new(b"not-officina".to_vec(), 0).is_err());
        // Corrupt CRC inside payload
        let mut bad_crc = ok.clone();
        bad_crc[28] ^= 0xFF;
        assert!(DiagramData::new(bad_crc, 0).is_err());
        // Wrong DocKind (Write instead of Diagram)
        let mut cw = ContainerWriter::new(Vec::new(), DocKind::Write).unwrap();
        cw.add(CHUNK_DOC_META, b"m").unwrap();
        cw.add(CHUNK_PAGE, b"p").unwrap();
        let wrong = cw.finish().unwrap();
        assert_eq!(DiagramData::new(wrong, 0), Err(DiagramError::WrongKind(DocKind::Write)));
        // Missing DOC_META
        let mut cw = ContainerWriter::new(Vec::new(), DocKind::Diagram).unwrap();
        cw.add(CHUNK_PAGE, b"p").unwrap();
        let no_meta = cw.finish().unwrap();
        assert_eq!(DiagramData::new(no_meta, 0), Err(DiagramError::MissingMeta));
    }

    #[test]
    fn owrite_round_trips_inline_and_floating_diagrams_and_rejects_bad_refs() {
        use crate::layout::{LayoutCache, PinnedFonts};
        use crate::lists::Numbering;
        use crate::model::{CharAttrs, DiagramRef, Float, TextDoc, Wrap, OBJECT_CHAR};
        use crate::native::{decode_op, encode_op, load, save_to_vec};
        use crate::ops::TextOp;
        use crate::paginate::Paginator;
        use crate::paint::paint_page;

        let raw = minimal_odiagram(2);
        let mut doc = TextDoc::new();
        let inline_ref = doc.embed_diagram(raw.clone(), 0, 2880, 1440, None).unwrap();
        let float_ref = doc
            .embed_diagram(
                raw.clone(),
                1,
                2160,
                1440,
                Some(Float { wrap: Wrap::Square, ..Float::default() }),
            )
            .unwrap();
        let a_inline = doc.attrs.intern(CharAttrs {
            diagram: Some(inline_ref),
            alt: Some("System Architecture".into()),
            ..Default::default()
        });
        let a_float = doc.attrs.intern(CharAttrs { diagram: Some(float_ref), ..Default::default() });
        doc.push_para(&format!("Before {OBJECT_CHAR} after"), 0, vec![(0, 0), (7, a_inline), (10, 0)]);
        doc.push_para(&format!("{OBJECT_CHAR} Floating paragraph"), 0, vec![(0, a_float), (3, 0)]);

        // Round-trip through .owrite native codec
        let saved = save_to_vec(&doc, &[]);
        let loaded = load(&saved).unwrap().doc;
        assert_eq!(loaded.diagrams.get(inline_ref.id).unwrap().page_index(), 0);
        assert_eq!(loaded.diagrams.get(inline_ref.id).unwrap().bytes(), raw.as_slice());
        assert_eq!(loaded.diagrams.get(float_ref.id).unwrap().page_index(), 1);
        assert_eq!(loaded.diagram_anchor(inline_ref.id), Some(1));
        assert_eq!(loaded.diagram_anchor(float_ref.id), Some(2));

        // Layout, paginate, and paint produce vector Path items (placeholder when no renderer installed)
        let fonts = PinnedFonts::new().unwrap();
        let mut cache = LayoutCache::default();
        let mut pager = Paginator::new(&loaded);
        while !pager.run(&loaded, &mut cache, &fonts, 16) {}
        let pages = pager.pages();
        assert!(!pages.is_empty());
        assert!(pages[0].floats.iter().any(|f| f.diagram));
        let numbering = Numbering::build(&loaded);
        let items = paint_page(&loaded, pages, 0, pager.width(), &mut cache, &fonts, &numbering, "1");
        assert!(items.iter().any(|it| matches!(it, Item::Path { .. })));

        // SetDiagram undo/redo + op wire round-trip
        let data = DiagramData::new(raw, 0).unwrap();
        let op = TextOp::SetDiagram { id: 5, diagram: Some(data.clone()) };
        let enc = encode_op(&op);
        let dec = decode_op(&enc, loaded.attrs.len(), loaded.styles.styles.len()).unwrap();
        assert_eq!(dec, op);
        let mut d2 = loaded.clone();
        let inv = op.apply(&mut d2);
        assert_eq!(d2.diagrams.get(5).unwrap().as_ref(), &data);
        let _ = inv.apply(&mut d2);
        assert!(d2.diagrams.get(5).is_none());

        // Dangling diagram ref in .owrite is refused cleanly
        let mut bad = TextDoc::new();
        let bad_attr = bad.attrs.intern(CharAttrs {
            diagram: Some(DiagramRef { id: 99, width: 720, height: 720, float: None }),
            ..Default::default()
        });
        bad.push_para(&OBJECT_CHAR.to_string(), 0, vec![(0, bad_attr)]);
        let bad_bytes = save_to_vec(&bad, &[]);
        assert!(load(&bad_bytes).is_err());
    }
}
