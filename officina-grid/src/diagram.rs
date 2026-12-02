//! In-process `.odiagram` embedding support for `officina-grid`
//! (`docs/spec/officina-diagram.md` §7.2, §9 D6; Officina D3).
//!
//! Mirrors `officina-text/src/diagram.rs` so `officina-grid` stays strictly free
//! of circular dependencies and XML/image parsers. Structural container checks
//! (magic, `DocKind::Diagram`, CRC-32, byte/chunk ceilings, and target
//! `page_index` existence) always run in-process via `officina-core`; apps
//! (`atrium-sheets`) install a process-wide [`DiagramValidator`] backed by
//! `officina-diagram` so full schema validation also runs before any payload
//! enters a workbook.

use std::fmt;
use std::sync::{Arc, OnceLock};

use officina_core::container::{ContainerError, ContainerReader, DocKind, Limits};
use officina_core::wire::{Reader, WireError, Writer};

use crate::addr::{MAX_COLS, MAX_ROWS};
use crate::book::Workbook;
use crate::charts::{Anchor, MAX_ALT};

/// Maximum embedded diagrams stored in one workbook.
pub const MAX_DIAGRAMS: usize = 256;
/// Maximum size in bytes of a single embedded `.odiagram` payload (matches
/// `officina_text::diagram::MAX_DIAGRAM_BYTES`, staying strictly inside the
/// 64 MiB container chunk ceiling with header headroom).
pub const MAX_DIAGRAM_BYTES: u64 = 48 << 20;
/// Maximum total bytes across all embedded diagrams in one workbook (leaves
/// room for anchors, alt text, and framing in a single journal record).
pub const MAX_DIAGRAM_TOTAL: usize = (64 << 20) - (MAX_DIAGRAMS * 64);
/// Maximum chunks permitted inside an embedded `.odiagram` container.
const MAX_DIAGRAM_CHUNKS: u64 = 16_384;

const CHUNK_DOC_META: u16 = 1;
const CHUNK_PAGE: u16 = 3;

const DIAGRAM_ALT_FLAG: u8 = 1 << 0;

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

/// Process-wide full-schema validator for embedded `.odiagram` payloads,
/// installed by `atrium-sheets` backed by `officina-diagram`.
pub trait DiagramValidator: Send + Sync {
    /// Validates `.odiagram` `bytes` and `page_index` with the full diagram engine.
    fn validate(&self, bytes: &[u8], page_index: u32) -> Result<(), String>;
}

static VALIDATOR: OnceLock<Box<dyn DiagramValidator>> = OnceLock::new();

/// Installs `v` as the process-wide embedded diagram validator.
/// Returns `false` if one was already installed.
pub fn install_validator(v: Box<dyn DiagramValidator>) -> bool {
    VALIDATOR.set(v).is_ok()
}

/// Returns the installed diagram validator, if any.
pub fn validator() -> Option<&'static dyn DiagramValidator> {
    VALIDATOR.get().map(|b| b.as_ref())
}

/// Validated embedded `.odiagram` container bytes and the 0-based page index
/// rendered inside the sheet anchor box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagramData {
    bytes: Arc<[u8]>,
    page_index: u32,
}

impl DiagramData {
    /// Validates `bytes` as a bounded `.odiagram` container (`DocKind::Diagram`)
    /// containing `page_index`, verifying chunk CRCs and (when a
    /// [`DiagramValidator`] is installed) running full `officina-diagram`
    /// schema validation.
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

        if let Some(v) = validator() {
            v.validate(&bytes, page_index).map_err(DiagramError::Invalid)?;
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

/// An embedded vector `.odiagram` drawing anchored to a sheet cell range,
/// matching [`crate::charts::Picture`] and [`crate::charts::Chart`].
#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddedDiagram {
    pub anchor: Anchor,
    pub data: DiagramData,
    /// Alt Text: what the diagram shows, for a screen reader (see
    /// [`crate::charts::clean_alt`]).
    pub alt: Option<Arc<str>>,
}

impl EmbeddedDiagram {
    fn extra_bytes(&self) -> usize {
        self.alt.as_ref().map_or(0, |alt| alt.len().saturating_add(2))
    }

    pub(crate) fn encode(&self, w: &mut Writer) {
        let alt = self.alt.as_deref().filter(|a| !a.is_empty());
        let flags = if alt.is_some() { DIAGRAM_ALT_FLAG } else { 0 };
        w.u8(flags);
        w.u16(self.anchor.sheet);
        for (row, col, x, y) in [self.anchor.from, self.anchor.to] {
            w.u32(row);
            w.u32(col);
            w.f64(f64::from(x));
            w.f64(f64::from(y));
        }
        w.u32(self.data.page_index());
        if let Some(alt) = alt {
            w.str(alt);
        }
        w.bytes(self.data.bytes());
    }

    pub(crate) fn decode(r: &mut Reader, limit: usize) -> Result<Self, WireError> {
        let flags = r.u8()?;
        if flags & !DIAGRAM_ALT_FLAG != 0 {
            return Err(WireError::Invalid("diagram flags"));
        }
        let sheet = r.u16()?;
        let mut corner = || -> Result<_, WireError> {
            let row = r.u32()?;
            let col = r.u32()?;
            let x = r.f64()?;
            let y = r.f64()?;
            if row >= MAX_ROWS
                || col >= MAX_COLS
                || !x.is_finite()
                || !y.is_finite()
                || !(0.0..=1e6).contains(&x)
                || !(0.0..=1e6).contains(&y)
            {
                return Err(WireError::Invalid("diagram anchor"));
            }
            Ok((row, col, x as f32, y as f32))
        };
        let anchor = Anchor { sheet, from: corner()?, to: corner()? };
        let page_index = r.u32()?;
        let alt = if flags & DIAGRAM_ALT_FLAG != 0 {
            let a = r.str("alt text", MAX_ALT as u64)?;
            if a.is_empty() || a.chars().any(|c| c.is_control() && c != '\n') {
                return Err(WireError::Invalid("alt text"));
            }
            Some(Arc::from(a))
        } else {
            None
        };
        let max_bytes = limit.min(MAX_DIAGRAM_BYTES as usize) as u64;
        let raw = r.bytes("diagram", max_bytes)?;
        let data = DiagramData::new(raw, page_index)
            .map_err(|_| WireError::Invalid("diagram payload"))?;
        Ok(Self { anchor, data, alt })
    }
}

impl Workbook {
    /// Embedded `.odiagram` diagrams in this workbook.
    pub fn diagrams(&self) -> &[EmbeddedDiagram] {
        &self.diagrams
    }

    /// Whether there is room for another embedded diagram of `size` bytes.
    pub fn can_add_diagram(&self, size: usize) -> bool {
        size > 0 && self.has_diagram_room(size, 0)
    }

    fn has_diagram_room(&self, size: usize, extra: usize) -> bool {
        self.diagrams.len() < MAX_DIAGRAMS
            && (size as u64) <= MAX_DIAGRAM_BYTES
            && self
                .diagrams
                .iter()
                .map(|d| d.data.bytes().len().saturating_add(d.extra_bytes()))
                .sum::<usize>()
                <= MAX_DIAGRAM_TOTAL.saturating_sub(size.saturating_add(extra))
    }

    /// Validates that `diagram` fits workbook ceilings and references a valid
    /// sheet, anchor, and alt text without mutating the workbook.
    pub fn validate_diagram(&self, diagram: &EmbeddedDiagram) -> Result<(), &'static str> {
        let a = diagram.anchor;
        if diagram.alt.as_ref().is_some_and(|alt| {
            alt.is_empty()
                || alt.len() > MAX_ALT
                || alt.chars().any(|c| c.is_control() && c != '\n')
        }) || !self.has_diagram_room(diagram.data.bytes().len(), diagram.extra_bytes())
            || a.sheet as usize >= self.sheet_count()
            || [a.from, a.to].iter().any(|&(r, c, x, y)| {
                r >= MAX_ROWS
                    || c >= MAX_COLS
                    || !x.is_finite()
                    || !y.is_finite()
                    || !(0.0..=1e6).contains(&x)
                    || !(0.0..=1e6).contains(&y)
            })
        {
            return Err("invalid diagram or workbook diagram limits exceeded");
        }
        Ok(())
    }

    /// Adds a validated embedded diagram anchored to an existing sheet.
    pub fn add_diagram(&mut self, diagram: EmbeddedDiagram) -> Result<usize, &'static str> {
        self.validate_diagram(&diagram)?;
        self.diagrams.push(diagram);
        Ok(self.diagrams.len() - 1)
    }

    /// Removes the embedded diagram at `index`, if present.
    pub fn remove_diagram(&mut self, index: usize) -> Option<EmbeddedDiagram> {
        (index < self.diagrams.len()).then(|| self.diagrams.remove(index))
    }

    /// Swaps in `diagrams` atomically (rolling back if any entry fails validation)
    /// and returns the previous list.
    pub(crate) fn replace_diagrams(
        &mut self,
        diagrams: Vec<EmbeddedDiagram>,
    ) -> Vec<EmbeddedDiagram> {
        let old = std::mem::take(&mut self.diagrams);
        for diagram in diagrams {
            if self.add_diagram(diagram).is_err() {
                self.diagrams.clone_from(&old);
                return old;
            }
        }
        old
    }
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

        assert!(matches!(
            DiagramData::new(ok.clone(), 2),
            Err(DiagramError::PageOutOfBounds { page_index: 2, page_count: 2 })
        ));
        assert_eq!(DiagramData::new(Vec::new(), 0), Err(DiagramError::Empty));
        assert!(DiagramData::new(b"not-officina".to_vec(), 0).is_err());

        let mut bad_crc = ok.clone();
        bad_crc[28] ^= 0xFF;
        assert!(DiagramData::new(bad_crc, 0).is_err());

        let mut cw = ContainerWriter::new(Vec::new(), DocKind::Sheets).unwrap();
        cw.add(CHUNK_DOC_META, b"m").unwrap();
        cw.add(CHUNK_PAGE, b"p").unwrap();
        let wrong = cw.finish().unwrap();
        assert_eq!(DiagramData::new(wrong, 0), Err(DiagramError::WrongKind(DocKind::Sheets)));

        let mut cw = ContainerWriter::new(Vec::new(), DocKind::Diagram).unwrap();
        cw.add(CHUNK_PAGE, b"p").unwrap();
        let no_meta = cw.finish().unwrap();
        assert_eq!(DiagramData::new(no_meta, 0), Err(DiagramError::MissingMeta));
    }

    #[test]
    fn osheets_round_trips_diagrams_and_undo_redo_op_wire() {
        use crate::native::{load, save_to_vec};
        use crate::ops::GridOp;

        let raw = minimal_odiagram(2);
        let mut wb = Workbook::new();
        wb.add_sheet("Sheet1").unwrap();
        wb.add_sheet("Sheet2").unwrap();

        let anchor = Anchor {
            sheet: 0,
            from: (2, 1, 4.0, 2.0),
            to: (12, 6, 12.0, 8.0),
        };
        let d = EmbeddedDiagram {
            anchor,
            data: DiagramData::new(raw.clone(), 1).unwrap(),
            alt: Some("Service architecture".into()),
        };

        // Undoable GridOp::Diagrams + wire round-trip
        let op = GridOp::Diagrams(vec![d.clone()]);
        let wire = op.encode();
        let decoded = GridOp::decode(&wire).unwrap();
        assert_eq!(decoded, op);

        let inv = decoded.apply(&mut wb);
        assert_eq!(wb.diagrams(), &[d.clone()]);

        // Round-trip through .osheets native container
        let saved = save_to_vec(&wb);
        let loaded = load(&saved).unwrap();
        assert_eq!(loaded.diagrams(), &[d.clone()]);
        assert_eq!(loaded.diagrams()[0].data.page_index(), 1);
        assert_eq!(loaded.diagrams()[0].data.bytes(), raw.as_slice());
        assert_eq!(loaded.diagrams()[0].alt.as_deref(), Some("Service architecture"));

        // Truncated wire bytes never panic
        for n in 0..wire.len() {
            assert!(GridOp::decode(&wire[..n]).is_err());
        }

        // Undo removes the diagram cleanly, redo restores it
        let redo = inv.apply(&mut wb);
        assert!(wb.diagrams().is_empty());
        let _ = redo.apply(&mut wb);
        assert_eq!(wb.diagrams(), &[d]);

        // Deleting Sheet1 removes its anchored diagram cleanly and undoes back
        let del = crate::sheetops::delete_sheet_op(&wb, 0).unwrap();
        let del_inv = GridOp::decode(&del.encode()).unwrap().apply(&mut wb);
        assert!(wb.diagrams().is_empty());
        let _ = GridOp::decode(&del_inv.encode()).unwrap().apply(&mut wb);
        assert_eq!(wb.diagrams().len(), 1);
        assert_eq!(wb.diagrams()[0].anchor, anchor);
    }

    #[test]
    fn corrupt_diagram_chunk_in_osheets_is_refused() {
        use crate::native::{load, save_to_vec};

        let raw = minimal_odiagram(1);
        let mut wb = Workbook::new();
        wb.add_sheet("S").unwrap();
        let d = EmbeddedDiagram {
            anchor: Anchor { sheet: 0, from: (0, 0, 0.0, 0.0), to: (5, 4, 0.0, 0.0) },
            data: DiagramData::new(raw, 0).unwrap(),
            alt: None,
        };
        wb.add_diagram(d).unwrap();
        let mut saved = save_to_vec(&wb);
        // Flip a byte inside the saved file to corrupt the container/diagram payload
        if let Some(pos) = saved.windows(8).rposition(|w| w == b"OFFICINA") {
            if pos > 0 && pos + 20 < saved.len() {
                saved[pos + 20] ^= 0xFF;
            }
        }
        assert!(load(&saved).is_err());
    }
}
